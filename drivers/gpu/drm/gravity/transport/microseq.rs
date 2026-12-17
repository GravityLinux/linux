// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Unified Microsequence submission transport serving BOTH M1/M2
//! (`G13`/`G14`, pinned `13.5.0`) and Base M4 (`G16G`), parameterized
//! purely by [`crate::hw::MicroseqProfile`] and [`crate::hw::MicroseqCodec`].

use kernel::{
    device::{
        Bound,
        Device, //
    },
    prelude::*,
    sync::Arc,
    time::{
        delay::fsleep,
        Delta,
        Instant,
        Monotonic, //
    },
    uapi, //
};

use crate::{
    boot::FirmwareSession,
    driver::SgxIoMem,
    flight::{
        stamp_reached,
        BoundTimestamp,
        ComputeFlight,
        MicroseqFlight, //
    },
    fw::{
        microseq::{
            encode_notifier_list,
            MicroseqAttachment,
            MicroseqBarrierParams,
            MicroseqComputeParams,
            MicroseqInitBmParams,
            MicroseqOuterSlotParams,
            MicroseqQueueParams,
            MicroseqRenderParams,
            MICROSEQ_MAX_BARRIER_BYTES,
            MICROSEQ_MAX_COMPUTE_WORK_BYTES,
            MICROSEQ_MAX_CONTEXT_BYTES,
            MICROSEQ_MAX_FRAGMENT_WORK_BYTES,
            MICROSEQ_MAX_INIT_BM_BYTES,
            MICROSEQ_MAX_NOTIFIER_BYTES,
            MICROSEQ_MAX_OUTER_SLOT_BYTES,
            MICROSEQ_MAX_POINTERS_BYTES,
            MICROSEQ_MAX_PROGRAM_BYTES,
            MICROSEQ_MAX_QUEUE_BYTES,
            MICROSEQ_MAX_TILING_WORK_BYTES, //
        },
        proto::{
            QueuePriority,
            Stage, //
        },
        queue::QueuePointersG16G,
        render::RenderGeometry, //
    },
    hw::regs::uat,
    mem::{
        dsb_sy,
        CachedFwPtr, //
    },
    mmu::{
        MmuSlots,
        Vm,
        VmOperandPool, //
    },
    pool::VmRenderPools,
    transport::{
        fw_va_to_ctx0_alias,
        DepToken, //
    }, //
};

/// One persistent microsequence inner-ring lane (compute, tiling, or fragment).
#[derive(Copy, Clone)]
pub(crate) struct MicroseqLane {
    pub(crate) queue_va: u64,
    pub(crate) pointers_va: u64,
    pub(crate) ring_va: u64,
    pub(crate) fw_stamp_va: u64,
    pub(crate) driver_stamp_va: u64,
    pub(crate) event_slot: u32,
    pub(crate) ring_capacity: u32,
    pub(crate) write_idx: u32,
    pub(crate) counter: u64,
    pub(crate) stamp_value: u32,
    pub(crate) ordinal: u32,
    pub(crate) last_had_fw_user_ts: bool,
}

impl MicroseqLane {
    #[expect(clippy::too_many_arguments)]
    fn create(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        priority: QueuePriority,
        uuid: u32,
        event_slot: u32,
        jobs_va: u64,
        context_va: u64,
        is_compute: bool,
    ) -> Result<Self> {
        let prof = fw.chip().microseq_profile().ok_or(EINVAL)?;
        let codec = prof.codec;
        let page = uat::PAGE_SIZE;
        let ring_bytes =
            ((codec.ring_capacity as usize) * 8 + page - 1) & !(page - 1);

        let queue_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let pointers_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let ring_va = slots.alloc_fw_va(ring_bytes as u64, page as u64)?;
        let stamp_va = slots.alloc_fw_va(page as u64, page as u64)?;

        let queue_flags = fw.chip().fw_private_pte_flags();
        // On G16G, map `queue_va` (immutable `QueueInfoG16G` + ASC-private state at
        // `+0x100`) as ASC-cached (`PTE_FW_PRIVATE_RW`), flushed via `devctrl`
        // `flush_fw_cache_with_sgx` in `release_fw()` before unmapping. Keep
        // host-shared `pointers_va`, `ring_va`, and `stamp_va` uncached.
        for (va, sz, flags) in [
            (queue_va, page, queue_flags),
            (pointers_va, page, uat::PTE_FW_SHARED_RW),
            (ring_va, ring_bytes, uat::PTE_FW_SHARED_RW),
            (stamp_va, page, uat::PTE_FW_SHARED_RW),
        ] {
            fw.alloc_and_map_fw(dev, va, sz, flags)?;
        }

        let mut qbuf = [0u8; MICROSEQ_MAX_QUEUE_BYTES];
        let mut pbuf = [0u8; MICROSEQ_MAX_POINTERS_BYTES];

        let qlen = (codec.encode_queue_info)(
            &MicroseqQueueParams {
                pointers_va,
                ring_va,
                jobs_va,
                private_va: queue_va + 0x100,
                context_va,
                uuid,
                priority: priority as u32,
                is_compute,
            },
            &mut qbuf,
        )
        .map_err(|_| EINVAL)?;
        let plen = (codec.encode_ring_state)(codec.ring_capacity, 0, &mut pbuf)
            .map_err(|_| EINVAL)?;

        fw.write_fw_bytes(queue_va, &qbuf[..qlen])?;
        fw.write_fw_bytes(pointers_va, &pbuf[..plen])?;

        Ok(Self {
            queue_va,
            pointers_va,
            ring_va,
            fw_stamp_va: stamp_va,
            driver_stamp_va: stamp_va + 0x80,
            event_slot,
            ring_capacity: codec.ring_capacity,
            write_idx: 0,
            counter: 0,
            stamp_value: 0,
            ordinal: 0,
            last_had_fw_user_ts: false,
        })
    }

    fn push_inner_item(&mut self, fw: &mut FirmwareSession, item_va: u64) -> Result<u32> {
        let idx = self.write_idx % self.ring_capacity;
        fw.write_fw_u64(self.ring_va + u64::from(idx) * 8, item_va)?;
        self.write_idx = (self.write_idx + 1) % self.ring_capacity;
        Ok(self.write_idx)
    }

    fn commit_inner_head(&self, fw: &mut FirmwareSession) -> Result {
        fw.fw_mut::<QueuePointersG16G>(self.pointers_va)?.write = self.write_idx.to_le_bytes();
        Ok(())
    }
}

/// Number of decoupled `0x100`-byte notifier slots per queue (`64 * 0x100 == 16 KiB`).
const NOTIFIER_POOL_SLOTS: usize = 64;
const NOTIFIER_SLOT_STRIDE: usize = 0x100;
const NOTIFIER_THRESHOLD_STRIDE: usize = 8;
/// Bounded wait for firmware to unlink any remaining notifiers during teardown.
const NOTIFIER_UNLINK_TIMEOUT_MS: i64 = 500;
/// Stride in bytes per work slot in the per-queue shared fallback host-timestamp page
/// (`4 * u64`: TA start/end + FR start/end, or CL start/end).
const HOST_TS_SLOT_STRIDE: usize = 32;

/// One slot in [`MicroseqNotifierPool`].
struct MicroseqNotifierSlot {
    notifier_va: u64,
    threshold_va: u64,
    ptr_active_links: CachedFwPtr,
    active_flights: u32,
}

/// Decoupled per-queue shared notifier + threshold pool used on microsequence
/// profiles that expose `active_links` (`prof.notifier_active_links_offset.is_some()`).
///
/// Decoupling the notifier from [`MicroseqWorkSlot`] lets individual flights
/// retire their work, TVB scene, and scratch slots immediately upon stamp
/// completion while keeping each notifier slot pinned until both
/// `active_flights == 0` and firmware's `active_links == 0` (with zero ASC
/// cache flush needed because both pages are mapped `PTE_FW_SHARED_RW`).
pub(crate) struct MicroseqNotifierPool {
    notifiers_va: u64,
    thresholds_va: u64,
    active_links_offset: u64,
    slots: KVec<MicroseqNotifierSlot>,
    next_cursor: usize,
}

impl MicroseqNotifierPool {
    fn create(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        active_links_offset: u64,
        notifier_size: usize,
    ) -> Result<Self> {
        let page = uat::PAGE_SIZE;
        if notifier_size > NOTIFIER_SLOT_STRIDE
            || NOTIFIER_POOL_SLOTS * NOTIFIER_SLOT_STRIDE > page
            || NOTIFIER_POOL_SLOTS * NOTIFIER_THRESHOLD_STRIDE > page
        {
            return Err(EINVAL);
        }
        let notifiers_va = slots.alloc_fw_va(page as u64, page as u64)?;
        if let Err(e) = fw.alloc_and_map_fw(dev, notifiers_va, page, uat::PTE_FW_SHARED_RW) {
            let _ = slots.free_fw_va(notifiers_va, page as u64);
            return Err(e);
        }
        let thresholds_va = match slots.alloc_fw_va(page as u64, page as u64) {
            Ok(va) => va,
            Err(e) => {
                fw.unmap_and_free_fw(notifiers_va, page);
                let _ = slots.free_fw_va(notifiers_va, page as u64);
                return Err(e);
            }
        };
        if let Err(e) = fw.alloc_and_map_fw(dev, thresholds_va, page, uat::PTE_FW_SHARED_RW) {
            let _ = slots.free_fw_va(thresholds_va, page as u64);
            fw.unmap_and_free_fw(notifiers_va, page);
            let _ = slots.free_fw_va(notifiers_va, page as u64);
            return Err(e);
        }
        let mut pool_slots = match KVec::with_capacity(NOTIFIER_POOL_SLOTS, GFP_KERNEL) {
            Ok(v) => v,
            Err(e) => {
                fw.unmap_and_free_fw(thresholds_va, page);
                let _ = slots.free_fw_va(thresholds_va, page as u64);
                fw.unmap_and_free_fw(notifiers_va, page);
                let _ = slots.free_fw_va(notifiers_va, page as u64);
                return Err(e.into());
            }
        };
        for i in 0..NOTIFIER_POOL_SLOTS {
            let notifier_va = notifiers_va + (i * NOTIFIER_SLOT_STRIDE) as u64;
            let threshold_va = thresholds_va + (i * NOTIFIER_THRESHOLD_STRIDE) as u64;
            let ptr_active_links = fw.cache_fw_u32(notifier_va + active_links_offset);
            let _ = pool_slots.push_within_capacity(MicroseqNotifierSlot {
                notifier_va,
                threshold_va,
                ptr_active_links,
                active_flights: 0,
            });
        }
        Ok(Self {
            notifiers_va,
            thresholds_va,
            active_links_offset,
            slots: pool_slots,
            next_cursor: 0,
        })
    }

    /// Acquire a free notifier slot with `active_flights == 0 && active_links == 0`
    /// in round-robin order, marking `active_flights = 1`.
    fn acquire(&mut self, fw: &FirmwareSession) -> Result<(u16, u64, u64)> {
        let n = self.slots.len();
        for step in 0..n {
            let idx = (self.next_cursor + step) % n;
            let slot = &mut self.slots[idx];
            if slot.active_flights != 0 {
                continue;
            }
            let active_links = match slot.ptr_active_links.read_u32_fast() {
                Some(v) => v,
                None => fw.read_fw_u32(slot.notifier_va + self.active_links_offset)?,
            };
            if active_links == 0 {
                slot.active_flights = 1;
                self.next_cursor = (idx + 1) % n;
                return Ok((idx as u16, slot.notifier_va, slot.threshold_va));
            }
        }
        Err(EBUSY)
    }

    #[inline]
    fn add_flight(&mut self, slot_idx: u16) {
        if let Some(slot) = self.slots.get_mut(usize::from(slot_idx)) {
            slot.active_flights = slot.active_flights.saturating_add(1);
        }
    }

    #[inline]
    fn release_flight(&mut self, slot_idx: u16) {
        if let Some(slot) = self.slots.get_mut(usize::from(slot_idx)) {
            slot.active_flights = slot.active_flights.saturating_sub(1);
        }
    }

    fn all_unlinked(&self, fw: &FirmwareSession) -> Result<bool> {
        for slot in self.slots.iter() {
            let active_links = match slot.ptr_active_links.read_u32_fast() {
                Some(v) => v,
                None => fw.read_fw_u32(slot.notifier_va + self.active_links_offset)?,
            };
            if active_links != 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn wait_all_unlinked(&self, fw: &FirmwareSession) -> bool {
        let start = Instant::<Monotonic>::now();
        let mut fast_polls = 0u32;
        loop {
            if fw.has_crashed() {
                return false;
            }
            match self.all_unlinked(fw) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => return false,
            }
            if start.elapsed().as_millis() >= NOTIFIER_UNLINK_TIMEOUT_MS {
                return false;
            }
            if fast_polls < 50 {
                fast_polls += 1;
                fsleep(Delta::from_micros(10));
            } else {
                fsleep(Delta::from_micros(200));
            }
        }
    }

    fn unmap_deferred(
        &self,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        batch: &mut crate::boot::FwUnmapBatch,
    ) {
        let page = uat::PAGE_SIZE;
        for va in [self.notifiers_va, self.thresholds_va] {
            fw.unmap_fw_deferred(va, page, batch);
            let _ = slots.free_fw_va(va, page as u64);
        }
    }
}

/// Firmware VA span of one [`MicroseqWorkSlot`]: 4 pages (`64 KiB`) on uncached
/// queues and on ASC-cached queues with a decoupled [`MicroseqNotifierPool`];
/// 5 pages (`80 KiB`) only when an ASC-cached queue embeds a shared notifier page.
#[inline]
const fn work_slot_span(asc_cached: bool, has_notifier_pool: bool) -> usize {
    if asc_cached && !has_notifier_pool {
        5 * uat::PAGE_SIZE
    } else {
        4 * uat::PAGE_SIZE
    }
}

/// One reusable 4-page (or 5-page without decoupled notifier pool) firmware
/// work/microseq/barrier/timestamp staging slot.
#[derive(Copy, Clone)]
pub(crate) struct MicroseqWorkSlot {
    pub(crate) work_va: u64,
    pub(crate) work_alias_va: u64,
}

impl MicroseqWorkSlot {
    fn allocate(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        fw: &mut FirmwareSession,
        dual_alias: bool,
        asc_cached: bool,
        has_notifier_pool: bool,
    ) -> Result<Self> {
        let page = uat::PAGE_SIZE;
        let alias_span = 3 * page;
        let work_span = work_slot_span(asc_cached, has_notifier_pool);
        let work_va = slots.alloc_fw_va(work_span as u64, page as u64)?;
        if asc_cached && has_notifier_pool {
            // Decoupled notifier + fallback host-timestamp pages live outside
            // the work slot, so all 4 slot pages (TA/FR/CL work + microseq on
            // pages 0..3 and non-aliased ASC-only barriers/InitBM/timestamps on
            // page 3) are uniformly `PTE_FW_PRIVATE_RW`.
            if let Err(e) = fw.alloc_and_map_fw(dev, work_va, work_span, uat::PTE_FW_PRIVATE_RW) {
                let _ = slots.free_fw_va(work_va, work_span as u64);
                return Err(e);
            }
        } else if !asc_cached {
            if let Err(e) = fw.alloc_and_map_fw(dev, work_va, work_span, uat::PTE_FW_SHARED_RW) {
                let _ = slots.free_fw_va(work_va, work_span as u64);
                return Err(e);
            }
        } else {
            let shared_off = alias_span;
            let extra_priv_off = alias_span + page;
            if let Err(e) = fw.alloc_and_map_fw(dev, work_va, alias_span, uat::PTE_FW_PRIVATE_RW) {
                let _ = slots.free_fw_va(work_va, work_span as u64);
                return Err(e);
            }
            if let Err(e) = fw.alloc_and_map_fw(
                dev,
                work_va + shared_off as u64,
                page,
                uat::PTE_FW_SHARED_RW,
            ) {
                fw.unmap_and_free_fw(work_va, alias_span);
                let _ = slots.free_fw_va(work_va, work_span as u64);
                return Err(e);
            }
            if let Err(e) = fw.alloc_and_map_fw(
                dev,
                work_va + extra_priv_off as u64,
                page,
                uat::PTE_FW_PRIVATE_RW,
            ) {
                fw.unmap_and_free_fw(work_va, alias_span + page);
                let _ = slots.free_fw_va(work_va, work_span as u64);
                return Err(e);
            }
        }
        let work_alias_va = if dual_alias {
            // Only alias pages 0..3 (TA/FR/CL work descriptors read by the GPU
            // register loader) RO into `ctx0`/user VM; never expose page 3+
            // (barriers, InitBM, timestamps, or embedded notifiers with FW VAs).
            match fw_va_to_ctx0_alias(fw, work_va) {
                Ok(alias) => {
                    if let Err(e) = fw.alias_fw_to_ctx0(
                        dev,
                        alias,
                        work_va,
                        alias_span,
                        uat::PTE_GPU_SHARED_RO_EXEC,
                    ) {
                        fw.unmap_and_free_fw(work_va, work_span);
                        let _ = slots.free_fw_va(work_va, work_span as u64);
                        return Err(e);
                    }
                    let mut phys = [0u64; 3];
                    for (i, slot) in phys.iter_mut().enumerate() {
                        match fw.translate_fw(work_va + (i * page) as u64) {
                            Ok(pa) => *slot = pa,
                            Err(e) => {
                                fw.unmap_ctx0_alias(alias, alias_span);
                                fw.unmap_and_free_fw(work_va, work_span);
                                let _ = slots.free_fw_va(work_va, work_span as u64);
                                return Err(e);
                            }
                        }
                    }
                    if let Err(e) = vm.map_fw_alias_pages(alias, &phys) {
                        fw.unmap_ctx0_alias(alias, alias_span);
                        fw.unmap_and_free_fw(work_va, work_span);
                        let _ = slots.free_fw_va(work_va, work_span as u64);
                        return Err(e);
                    }
                    alias
                }
                Err(e) => {
                    fw.unmap_and_free_fw(work_va, work_span);
                    let _ = slots.free_fw_va(work_va, work_span as u64);
                    return Err(e);
                }
            }
        } else {
            work_va
        };
        Ok(Self {
            work_va,
            work_alias_va,
        })
    }
}

/// Shared per-batch render notifier state (`threshold = 2 * count`) spanning
/// consecutive renders staged before a single [`MicroseqQueueStorage::flush_staged`].
#[derive(Copy, Clone)]
struct StagedRenderNotifier {
    notifier_slot_idx: Option<u16>,
    notifier_va: u64,
    threshold_va: u64,
    count: u32,
    asid: u32,
}

/// Persistent firmware queue state for one microsequence client queue, owning
/// dedicated compute, tiling, and fragment inner-ring lanes plus a rotating
/// cool-down pool of per-flight work VA slots sized to hardware ring limits.
pub(crate) struct MicroseqQueueStorage {
    pub(crate) cl: MicroseqLane,
    pub(crate) ta: MicroseqLane,
    pub(crate) fr: MicroseqLane,
    pub(crate) shared_jobs_va: u64,
    pub(crate) shared_context_va: u64,
    pub(crate) notifier_pool: Option<MicroseqNotifierPool>,
    pub(crate) host_ts_va: u64,
    pub(crate) host_ts_size: usize,
    pub(crate) work_slots: KVec<MicroseqWorkSlot>,
    pub(crate) clean_slots: KVec<usize>,
    pub(crate) flushing_slots: KVec<usize>,
    pub(crate) dirty_slots: KVec<usize>,
    pub(crate) flushing_target: Option<u64>,
    pub(crate) next_slot_id: usize,
    pub(crate) cl_in_flight: usize,
    pub(crate) rd_in_flight: usize,
    pub(crate) max_cl_inflight: usize,
    pub(crate) max_rd_inflight: usize,
    pub(crate) slot_pool: usize,
    pub(crate) dual_alias_work_slots: bool,
    pub(crate) asc_cached_slots: bool,
    pub(crate) shared_tail_ta_va: u64,
    pub(crate) shared_tail_fr_va: u64,
    pub(crate) cl_save_va: u64,
    pub(crate) cl_save_size: usize,
    pub(crate) cl_scratch_va: u64,
    pub(crate) cl_marker_va: u64,
    pub(crate) cl_trampoline_va: u64,
    pub(crate) cl_trampoline_size: usize,
    pub(crate) cl_vm_scratch_init: bool,
    pub(crate) base_uuid: u32,
    pub(crate) work_stage: KVVec<u8>,
    pub(crate) ms_stage: KVVec<u8>,
    pub(crate) pending_fr: Option<(usize, bool)>,
    pub(crate) pending_ta: Option<(usize, bool)>,
    pub(crate) pending_cl: Option<(usize, bool)>,
    ever_submitted: bool,
    staged_render_notifier: Option<StagedRenderNotifier>,
}

impl MicroseqQueueStorage {
    pub(crate) fn create(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        fw: &mut FirmwareSession,
        priority: QueuePriority,
        uuid: u16,
        event_slot: u32,
    ) -> Result<Self> {
        let prof = fw.chip().microseq_profile().ok_or(EINVAL)?;
        let codec = prof.codec;
        let page = uat::PAGE_SIZE;
        let base_uuid = u32::from(uuid);
        let ta_slot = event_slot;
        let fr_slot = (event_slot + 1) % prof.max_event_slots;
        let cl_slot = (event_slot + 2) % prof.max_event_slots;

        let asc_cached_slots = prof.uses_asc_cached_slots;
        let queue_priv_flags = fw.chip().fw_private_pte_flags();

        // One shared notifier list (`jobs_va`) and GPU context (`context_va`) per
        // public queue, shared across its compute, tiling, and fragment lanes so
        // paired TA/FR works link and unlink their shared notifier consistently.
        // Written once here and mutated solely by ASC firmware (`release_fw`
        // closes `shared_context_va` and flushes ASC's data cache before unmap).
        let shared_jobs_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let shared_context_va = slots.alloc_fw_va(page as u64, page as u64)?;
        fw.alloc_and_map_fw(dev, shared_jobs_va, page, queue_priv_flags)?;
        fw.alloc_and_map_fw(dev, shared_context_va, page, queue_priv_flags)?;
        let mut cbuf = [0u8; MICROSEQ_MAX_CONTEXT_BYTES];
        let mut jbuf = [0u8; 0x18];
        let clen = (codec.encode_context)(&mut cbuf).map_err(|_| EINVAL)?;
        let jlen = encode_notifier_list(shared_jobs_va, &mut jbuf).map_err(|_| EINVAL)?;
        fw.write_fw_bytes(shared_context_va, &cbuf[..clen])?;
        fw.write_fw_bytes(shared_jobs_va, &jbuf[..jlen])?;

        let cl = MicroseqLane::create(
            dev,
            slots,
            fw,
            priority,
            base_uuid,
            cl_slot,
            shared_jobs_va,
            shared_context_va,
            true,
        )?;
        let ta = MicroseqLane::create(
            dev,
            slots,
            fw,
            priority,
            base_uuid.wrapping_add(1),
            ta_slot,
            shared_jobs_va,
            shared_context_va,
            false,
        )?;
        let fr = MicroseqLane::create(
            dev,
            slots,
            fw,
            priority,
            base_uuid.wrapping_add(2),
            fr_slot,
            shared_jobs_va,
            shared_context_va,
            false,
        )?;

        // Hardware ring holds `ring_capacity` items (up to 3-4 items per render
        // and 1-3 per compute); scale render/compute in-flight limits and slot
        // pool to ring capacity (42/32/82 on 128-entry rings; 256/256/384 on
        // 1280-entry rings), allocating work slots lazily.
        let max_cl_inflight = ((prof.codec.ring_capacity / 3) as usize).clamp(1, 256);
        let max_rd_inflight = ((prof.codec.ring_capacity / 4) as usize).clamp(1, 256);
        let slot_pool = (max_cl_inflight + max_rd_inflight + 8).min(384);
        let notifier_pool = match prof.notifier_active_links_offset {
            Some(off) => Some(MicroseqNotifierPool::create(
                dev,
                slots,
                fw,
                off,
                codec.notifier_size,
            )?),
            None => None,
        };
        let has_notifier_pool = notifier_pool.is_some();
        let (host_ts_va, host_ts_size) = if asc_cached_slots && has_notifier_pool {
            let sz = (slot_pool * HOST_TS_SLOT_STRIDE + page - 1) & !(page - 1);
            let va = slots.alloc_fw_va(sz as u64, page as u64)?;
            if let Err(e) = fw.alloc_and_map_fw(dev, va, sz, uat::PTE_FW_SHARED_RW) {
                let _ = slots.free_fw_va(va, sz as u64);
                if let Some(ref pool) = notifier_pool {
                    let mut batch = crate::boot::FwUnmapBatch::new();
                    pool.unmap_deferred(slots, fw, &mut batch);
                    fw.finish_fw_unmap_batch(&mut batch);
                }
                return Err(e);
            }
            (va, sz)
        } else {
            (0, 0)
        };
        let mut work_slots = KVec::with_capacity(slot_pool, GFP_KERNEL)?;
        let slot0 = MicroseqWorkSlot::allocate(
            dev,
            slots,
            vm,
            fw,
            prof.dual_alias_work_slots,
            asc_cached_slots,
            has_notifier_pool,
        )?;
        work_slots.push(slot0, GFP_KERNEL)?;
        let mut clean_slots = KVec::with_capacity(slot_pool, GFP_KERNEL)?;
        clean_slots.push(0usize, GFP_KERNEL)?;
        let cached_cap = if asc_cached_slots { slot_pool } else { 0 };
        let flushing_slots = KVec::with_capacity(cached_cap, GFP_KERNEL)?;
        let dirty_slots = KVec::with_capacity(cached_cap, GFP_KERNEL)?;

        let shared_tail_ta_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let shared_tail_fr_va = slots.alloc_fw_va(page as u64, page as u64)?;
        fw.alloc_and_map_fw(dev, shared_tail_ta_va, page, uat::PTE_FW_SHARED_RW)?;
        fw.alloc_and_map_fw(dev, shared_tail_fr_va, page, uat::PTE_FW_SHARED_RW)?;

        let max_work = MICROSEQ_MAX_COMPUTE_WORK_BYTES
            .max(MICROSEQ_MAX_TILING_WORK_BYTES)
            .max(MICROSEQ_MAX_FRAGMENT_WORK_BYTES);
        let mut work_stage = KVVec::new();
        work_stage.extend_with(max_work, 0u8, GFP_KERNEL)?;
        let mut ms_stage = KVVec::new();
        ms_stage.extend_with(MICROSEQ_MAX_PROGRAM_BYTES, 0u8, GFP_KERNEL)?;
        dsb_sy();

        Ok(Self {
            cl,
            ta,
            fr,
            shared_jobs_va,
            shared_context_va,
            notifier_pool,
            host_ts_va,
            host_ts_size,
            work_slots,
            clean_slots,
            flushing_slots,
            dirty_slots,
            flushing_target: None,
            next_slot_id: 1,
            cl_in_flight: 0,
            rd_in_flight: 0,
            max_cl_inflight,
            max_rd_inflight,
            slot_pool,
            dual_alias_work_slots: prof.dual_alias_work_slots,
            asc_cached_slots,
            shared_tail_ta_va,
            shared_tail_fr_va,
            cl_save_va: 0,
            cl_save_size: 0,
            cl_scratch_va: 0,
            cl_marker_va: 0,
            cl_trampoline_va: 0,
            cl_trampoline_size: 0,
            cl_vm_scratch_init: false,
            base_uuid,
            work_stage,
            ms_stage,
            pending_fr: None,
            pending_ta: None,
            pending_cl: None,
            ever_submitted: false,
            staged_render_notifier: None,
        })
    }

    /// Return whether any lane has staged inner-ring items awaiting publication.
    #[inline]
    pub(crate) fn has_pending_flush(&self) -> bool {
        self.pending_fr.is_some() || self.pending_ta.is_some() || self.pending_cl.is_some()
    }

    /// Commit any staged inner-ring heads, push one coalesced outer TX slot per
    /// active lane (FR before TA, then CL), and ring each touched doorbell once.
    pub(crate) fn flush_staged(
        &mut self,
        fw: &mut FirmwareSession,
        sgx_io: &SgxIoMem<'_>,
        priority: QueuePriority,
    ) -> Result {
        if self.pending_fr.is_none() && self.pending_ta.is_none() && self.pending_cl.is_none() {
            return Ok(());
        }
        let prof = fw.chip().microseq_profile().ok_or(EINVAL)?;
        let codec = prof.codec;
        let sgx_opt = prof.uses_sgx_mmio_cursors.then_some(sgx_io);

        // Preflight outer TX space for every active lane before committing
        // inner heads so a full channel returns `EBUSY` cleanly.
        let active_chs = [
            self.pending_fr.map(|(ch, _)| ch),
            self.pending_ta.map(|(ch, _)| ch),
            self.pending_cl.map(|(ch, _)| ch),
        ];
        for (i, ch_opt) in active_chs.iter().enumerate() {
            let Some(ch) = *ch_opt else {
                continue;
            };
            if active_chs[..i].iter().any(|prev| *prev == Some(ch)) {
                continue;
            }
            let need = active_chs.iter().filter(|c| **c == Some(ch)).count() as u32;
            if fw.work_tx_cursors_with_sgx(ch, sgx_opt)?.available() < need {
                return Err(EBUSY);
            }
        }

        dsb_sy();
        if self.pending_fr.is_some() {
            self.fr.commit_inner_head(fw)?;
        }
        if self.pending_ta.is_some() {
            self.ta.commit_inner_head(fw)?;
        }
        if self.pending_cl.is_some() {
            self.cl.commit_inner_head(fw)?;
        }
        // Once inner heads are visible to firmware, close the current shared
        // render-notifier batch so later renders start a fresh notifier.
        if self.pending_ta.is_some() || self.pending_fr.is_some() {
            self.staged_render_notifier = None;
        }
        dsb_sy();

        let mut obuf = [0u8; MICROSEQ_MAX_OUTER_SLOT_BYTES];
        let mut pushed_fr = false;
        let mut pushed_ta = false;
        let mut pushed_cl = false;
        let mut first_err: Option<Error> = None;

        if let Some((fr_ch, is_first)) = self.pending_fr {
            match (codec.encode_outer_slot)(
                &MicroseqOuterSlotParams {
                    stage: Stage::Fragment,
                    queue_va: self.fr.queue_va,
                    head: self.fr.write_idx as u16,
                    event_slot: self.fr.event_slot,
                    is_first,
                    tag: self.fr.counter,
                },
                &mut obuf,
            )
            .map_err(|_| EINVAL)
            .and_then(|fr_olen| fw.push_work_tx_with_sgx(fr_ch, sgx_opt, &obuf[..fr_olen]))
            {
                Ok(_) => {
                    self.pending_fr = None;
                    pushed_fr = true;
                }
                Err(e) => first_err = Some(e),
            }
        }
        if first_err.is_none() {
            if let Some((ta_ch, is_first)) = self.pending_ta {
                match (codec.encode_outer_slot)(
                    &MicroseqOuterSlotParams {
                        stage: Stage::Tiling,
                        queue_va: self.ta.queue_va,
                        head: self.ta.write_idx as u16,
                        event_slot: self.ta.event_slot,
                        is_first,
                        tag: self.ta.counter,
                    },
                    &mut obuf,
                )
                .map_err(|_| EINVAL)
                .and_then(|ta_olen| fw.push_work_tx_with_sgx(ta_ch, sgx_opt, &obuf[..ta_olen]))
                {
                    Ok(_) => {
                        self.pending_ta = None;
                        pushed_ta = true;
                    }
                    Err(e) => first_err = Some(e),
                }
            }
        }
        if first_err.is_none() {
            if let Some((cl_ch, is_first)) = self.pending_cl {
                match (codec.encode_outer_slot)(
                    &MicroseqOuterSlotParams {
                        stage: Stage::Compute,
                        queue_va: self.cl.queue_va,
                        head: self.cl.write_idx as u16,
                        event_slot: self.cl.event_slot,
                        is_first,
                        tag: self.cl.counter,
                    },
                    &mut obuf,
                )
                .map_err(|_| EINVAL)
                .and_then(|cl_olen| fw.push_work_tx_with_sgx(cl_ch, sgx_opt, &obuf[..cl_olen]))
                {
                    Ok(_) => {
                        self.pending_cl = None;
                        pushed_cl = true;
                    }
                    Err(e) => first_err = Some(e),
                }
            }
        }

        // Always ring doorbells for any lanes already pushed to outer TX, even
        // if a subsequent lane failed.
        if pushed_fr || pushed_ta || pushed_cl {
            self.ever_submitted = true;
        }
        if pushed_ta || (pushed_fr && fw.chip().doorbells.share_ta_fr_doorbell) {
            if let Err(e) = fw.ring_work_doorbell(priority, Stage::Tiling) {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        if pushed_fr && !fw.chip().doorbells.share_ta_fr_doorbell {
            if let Err(e) = fw.ring_work_doorbell(priority, Stage::Fragment) {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        if pushed_cl {
            if let Err(e) = fw.ring_work_doorbell(priority, Stage::Compute) {
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(())
    }

    /// Non-blocking poll of any in-flight asynchronous ASC data-cache flush;
    /// promotes `flushing_slots` into `clean_slots` once retired on the control ring.
    pub(crate) fn poll_async_flush(
        &mut self,
        fw: &mut FirmwareSession,
        sgx_io: &SgxIoMem<'_>,
    ) -> Result<bool> {
        let Some(target) = self.flushing_target else {
            return Ok(false);
        };
        if fw.poll_control_retired_with_sgx(Some(sgx_io), target)? {
            while let Some(idx) = self.flushing_slots.pop() {
                let _ = self.clean_slots.push_within_capacity(idx);
            }
            self.flushing_target = None;
            return Ok(true);
        }
        Ok(false)
    }

    fn start_async_flush(
        &mut self,
        fw: &mut FirmwareSession,
        sgx_io: &SgxIoMem<'_>,
    ) -> Result<bool> {
        if !self.asc_cached_slots || self.flushing_target.is_some() || self.dirty_slots.is_empty() {
            return Ok(false);
        }
        match fw.publish_fw_cache_flush_async_with_sgx(Some(sgx_io)) {
            Ok(Some(target)) => {
                while let Some(idx) = self.dirty_slots.pop() {
                    let _ = self.flushing_slots.push_within_capacity(idx);
                }
                self.flushing_target = Some(target);
                Ok(true)
            }
            Ok(None) => {
                while let Some(idx) = self.dirty_slots.pop() {
                    let _ = self.clean_slots.push_within_capacity(idx);
                }
                Ok(false)
            }
            Err(e) if e == EBUSY => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Proactively start an asynchronous ASC cache flush while clean/unallocated
    /// reserve slots remain, so `acquire_work_slot()` never stalls waiting on
    /// control-ring retirement in steady state.
    pub(crate) fn maybe_start_async_flush(
        &mut self,
        fw: &mut FirmwareSession,
        sgx_io: &SgxIoMem<'_>,
    ) -> Result {
        if !self.asc_cached_slots || self.flushing_target.is_some() || self.dirty_slots.is_empty() {
            return Ok(());
        }
        let available_clean =
            self.clean_slots.len() + self.slot_pool.saturating_sub(self.next_slot_id);
        let should_flush = self.dirty_slots.len() >= self.slot_pool / 2
            || (available_clean <= self.slot_pool / 4
                && self.dirty_slots.len() >= (self.slot_pool / 8).max(1));
        if should_flush {
            let _ = self.start_async_flush(fw, sgx_io)?;
        }
        Ok(())
    }

    /// Acquire a reusable per-flight work VA slot with non-blocking 3-bucket
    /// ASC cache-flush rotation (`clean_slots` / `flushing_slots` / `dirty_slots`)
    /// and independent render vs compute in-flight caps.
    /// When `exclusive` is true (first `InitBM` render), requires zero in-flight
    /// work across both lanes.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn acquire_work_slot(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        fw: &mut FirmwareSession,
        sgx_io: &SgxIoMem<'_>,
        is_render: bool,
        exclusive: bool,
    ) -> Result<(usize, MicroseqWorkSlot)> {
        let lane_full = if is_render {
            self.rd_in_flight >= self.max_rd_inflight
        } else {
            self.cl_in_flight >= self.max_cl_inflight
        };
        if lane_full || (exclusive && (self.cl_in_flight != 0 || self.rd_in_flight != 0)) {
            return Err(EBUSY);
        }
        let inc = |s: &mut Self| {
            if is_render {
                s.rd_in_flight += 1;
            } else {
                s.cl_in_flight += 1;
            }
        };
        // Pop LIFO on ASC-cached queues (the 3-bucket dirty/flushing/clean
        // rotation already provides full-batch cool-down) and FIFO on uncached
        // queues to preserve cool-down spacing without `active_links`.
        let pop_clean = |clean: &mut KVec<usize>, asc_cached: bool| -> Option<usize> {
            if asc_cached {
                clean.pop()
            } else {
                clean.remove(0).ok()
            }
        };
        if self.asc_cached_slots {
            let _ = self.poll_async_flush(fw, sgx_io)?;
        }
        if let Some(idx) = pop_clean(&mut self.clean_slots, self.asc_cached_slots) {
            let slot = self.work_slots[idx];
            inc(self);
            if self.asc_cached_slots {
                let _ = self.maybe_start_async_flush(fw, sgx_io);
            }
            return Ok((idx, slot));
        }
        if self.next_slot_id < self.slot_pool {
            let slot = MicroseqWorkSlot::allocate(
                dev,
                slots,
                vm,
                fw,
                self.dual_alias_work_slots,
                self.asc_cached_slots,
                self.notifier_pool.is_some(),
            )?;
            let idx = self.work_slots.len();
            self.work_slots.push(slot, GFP_KERNEL)?;
            self.next_slot_id += 1;
            inc(self);
            if self.asc_cached_slots {
                let _ = self.maybe_start_async_flush(fw, sgx_io);
            }
            return Ok((idx, slot));
        }
        let in_flight = self.cl_in_flight + self.rd_in_flight;
        if self.asc_cached_slots {
            if let Some(target) = self.flushing_target {
                if in_flight == 0 {
                    // No GPU flight is active to deliver a completion IRQ;
                    // finish waiting on the already-published flush directly.
                    fw.wait_control_retired_with_sgx(Some(sgx_io), target)?;
                    while let Some(idx) = self.flushing_slots.pop() {
                        let _ = self.clean_slots.push_within_capacity(idx);
                    }
                    self.flushing_target = None;
                } else {
                    return Err(EBUSY);
                }
            } else if !self.dirty_slots.is_empty() {
                if in_flight == 0 {
                    fw.flush_fw_cache_with_sgx(Some(sgx_io))?;
                    while let Some(idx) = self.dirty_slots.pop() {
                        let _ = self.clean_slots.push_within_capacity(idx);
                    }
                } else {
                    let _ = self.start_async_flush(fw, sgx_io)?;
                    return Err(EBUSY);
                }
            }
        } else if !self.dirty_slots.is_empty() {
            while let Some(idx) = self.dirty_slots.pop() {
                let _ = self.clean_slots.push_within_capacity(idx);
            }
        }
        if let Some(idx) = pop_clean(&mut self.clean_slots, self.asc_cached_slots) {
            let slot = self.work_slots[idx];
            inc(self);
            if self.asc_cached_slots {
                let _ = self.maybe_start_async_flush(fw, sgx_io);
            }
            return Ok((idx, slot));
        }
        Err(EBUSY)
    }

    #[inline]
    fn release_notifier_flight(&mut self, notifier_slot_idx: Option<u16>) {
        if let (Some(pool), Some(slot_idx)) = (&mut self.notifier_pool, notifier_slot_idx) {
            pool.release_flight(slot_idx);
        }
    }

    /// Return a retired microsequence work VA slot to the dirty/clean pool and
    /// drop the flight's reference on its decoupled notifier slot (if any).
    pub(crate) fn release_work_slot(
        &mut self,
        idx: usize,
        is_render: bool,
        notifier_slot_idx: Option<u16>,
    ) {
        self.release_notifier_flight(notifier_slot_idx);
        if is_render {
            self.rd_in_flight = self.rd_in_flight.saturating_sub(1);
        } else {
            self.cl_in_flight = self.cl_in_flight.saturating_sub(1);
        }
        if self.asc_cached_slots {
            let _ = self.dirty_slots.push_within_capacity(idx);
        } else {
            let _ = self.clean_slots.push_within_capacity(idx);
        }
    }

    /// Return an unused (never submitted to ASC) work VA slot directly to `clean_slots`.
    pub(crate) fn release_work_slot_unused(&mut self, idx: usize, is_render: bool) {
        if is_render {
            self.rd_in_flight = self.rd_in_flight.saturating_sub(1);
        } else {
            self.cl_in_flight = self.cl_in_flight.saturating_sub(1);
        }
        let _ = self.clean_slots.push_within_capacity(idx);
    }

    /// Unmap and reclaim all firmware DMA pages, `ctx0` aliases, and `fw_arena`
    /// VAs owned by this microsequence queue.
    pub(crate) fn release_fw(
        &self,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        fw: &mut FirmwareSession,
        sgx_io: Option<&crate::driver::SgxIoMem<'_>>,
    ) -> bool {
        if self.ever_submitted {
            if fw.has_crashed() {
                return false;
            }
            if let Some(ref pool) = self.notifier_pool {
                if !pool.wait_all_unlinked(fw) {
                    return false;
                }
            }
            // `shared_context_va` is mapped `PTE_FW_PRIVATE_RW` on ASC-cached
            // queues, so flush ASC's private D-cache to DRAM *before* host
            // reads firmware's written context indices inside
            // `close_queue_context_with_sgx`, and flush again *after* closing
            // so no dirty lines remain in any queue/slot page before unmap.
            if self.asc_cached_slots && fw.flush_fw_cache_with_sgx(sgx_io).is_err() {
                return false;
            }
            if !fw.close_queue_context_with_sgx(self.shared_context_va, sgx_io) {
                return false;
            }
            if self.asc_cached_slots && fw.flush_fw_cache_with_sgx(sgx_io).is_err() {
                return false;
            }
        }
        let page = uat::PAGE_SIZE;
        let alias_span = 3 * page;
        let work_span = work_slot_span(self.asc_cached_slots, self.notifier_pool.is_some());
        let mut batch = crate::boot::FwUnmapBatch::new();
        for slot in self.work_slots.iter() {
            if slot.work_alias_va != slot.work_va {
                vm.unmap_fw_alias_pages(slot.work_alias_va, alias_span as u64);
                fw.unmap_ctx0_alias_deferred(slot.work_alias_va, alias_span);
            }
            fw.unmap_fw_deferred(slot.work_va, work_span, &mut batch);
            let _ = slots.free_fw_va(slot.work_va, work_span as u64);
        }
        if let Some(ref pool) = self.notifier_pool {
            pool.unmap_deferred(slots, fw, &mut batch);
        }
        if self.host_ts_va != 0 && self.host_ts_size != 0 {
            fw.unmap_fw_deferred(self.host_ts_va, self.host_ts_size, &mut batch);
            let _ = slots.free_fw_va(self.host_ts_va, self.host_ts_size as u64);
        }
        for va in [
            self.shared_tail_ta_va,
            self.shared_tail_fr_va,
            self.shared_jobs_va,
            self.shared_context_va,
        ] {
            fw.unmap_fw_deferred(va, page, &mut batch);
            let _ = slots.free_fw_va(va, page as u64);
        }
        for lane in [&self.cl, &self.ta, &self.fr] {
            for (va, sz) in [
                (lane.queue_va, page),
                (lane.pointers_va, page),
                (
                    lane.ring_va,
                    (lane.ring_capacity as usize * 8 + page - 1) & !(page - 1),
                ),
                (lane.fw_stamp_va, page),
            ] {
                fw.unmap_fw_deferred(va, sz, &mut batch);
                let _ = slots.free_fw_va(va, sz as u64);
            }
        }
        fw.finish_fw_unmap_batch(&mut batch);
        true
    }

    /// Unmap and release per-queue compute scratch regions inside `vm`.
    pub(crate) fn release_vm(&self, vm: &Vm<'_>) {
        if !self.cl_vm_scratch_init {
            return;
        }
        let page = uat::PAGE_SIZE;
        let scratch_sz = 0x2_0000usize;
        if self.cl_save_va != 0 && self.cl_save_size != 0 {
            vm.unmap_and_free_kernel_region(self.cl_save_va, self.cl_save_size);
            vm.free_kernel_va(self.cl_save_va, self.cl_save_size as u64);
        }
        if self.cl_scratch_va != 0 {
            vm.unmap_and_free_kernel_region(self.cl_scratch_va, scratch_sz);
            vm.free_kernel_va(self.cl_scratch_va, scratch_sz as u64);
        }
        if self.cl_marker_va != 0 {
            vm.unmap_and_free_kernel_region(self.cl_marker_va, page);
            vm.free_kernel_va(self.cl_marker_va, page as u64);
        }
        if self.cl_trampoline_va != 0 && self.cl_trampoline_size != 0 {
            vm.unmap_and_free_kernel_region(self.cl_trampoline_va, self.cl_trampoline_size);
            vm.free_kernel_va(self.cl_trampoline_va, self.cl_trampoline_size as u64);
        }
    }

    fn ensure_compute_vm_scratch(
        &mut self,
        dev: &Device<Bound>,
        vm: &Vm<'_>,
        fw: &FirmwareSession,
    ) -> Result {
        if self.cl_vm_scratch_init {
            return Ok(());
        }
        let prof = fw.chip().microseq_profile().ok_or(EINVAL)?;
        let page = uat::PAGE_SIZE;
        let save_sz = (prof.cdm_save_size + page - 1) & !(page - 1);
        let save_va = vm.alloc_kernel_va(save_sz as u64, page as u64)?;
        vm.alloc_and_map_kernel_region(dev, save_va, save_sz, None)?;

        let scratch_sz = 0x2_0000usize;
        let scratch_va = vm.alloc_kernel_va(scratch_sz as u64, page as u64)?;
        vm.alloc_and_map_kernel_region(dev, scratch_va, scratch_sz, None)?;

        let marker_va = vm.alloc_kernel_va(page as u64, page as u64)?;
        vm.alloc_and_map_kernel_region(dev, marker_va, page, None)?;

        let (trampoline_va, trampoline_sz) = if prof.has_cdm_trampoline {
            let sz = (self.slot_pool * 0x40 + page - 1) & !(page - 1);
            let va = vm.alloc_kernel_va(sz as u64, page as u64)?;
            vm.alloc_and_map_kernel_region(dev, va, sz, None)?;
            (va, sz)
        } else {
            (0, 0)
        };

        self.cl_save_va = save_va;
        self.cl_save_size = save_sz;
        self.cl_scratch_va = scratch_va;
        self.cl_marker_va = marker_va;
        self.cl_trampoline_va = trampoline_va;
        self.cl_trampoline_size = trampoline_sz;
        self.cl_vm_scratch_init = true;
        Ok(())
    }
}

/// Input bundle for staging one compute command on the Microsequence backend.
pub(crate) struct MicroseqComputeKickInput<'a, 'drm> {
    pub(crate) dev: &'a Device<Bound>,
    pub(crate) vm: &'a Vm<'drm>,
    pub(crate) compute_pool: Option<VmOperandPool>,
    pub(crate) cmd: &'a uapi::drm_asahi_cmd_compute,
    pub(crate) attachments: &'a [MicroseqAttachment],
    pub(crate) asid: u16,
    pub(crate) channel_idx: usize,
    pub(crate) usc_exec_base: u64,
    pub(crate) deps: &'a [DepToken],
    pub(crate) user_ts_start: Option<BoundTimestamp>,
    pub(crate) user_ts_end: Option<BoundTimestamp>,
    pub(crate) work_slot: MicroseqWorkSlot,
    pub(crate) work_slot_idx: usize,
}

/// Input bundle for staging one 3D render command on the Microsequence backend.
pub(crate) struct MicroseqRenderKickInput<'a, 'drm> {
    pub(crate) vm: &'a Vm<'drm>,
    pub(crate) pools: &'a mut VmRenderPools,
    pub(crate) cmd: &'a uapi::drm_asahi_cmd_render,
    pub(crate) vtx_attachments: &'a [MicroseqAttachment],
    pub(crate) frag_attachments: &'a [MicroseqAttachment],
    pub(crate) asid: u16,
    pub(crate) ta_channel_idx: usize,
    pub(crate) fr_channel_idx: usize,
    pub(crate) usc_exec_base: u64,
    pub(crate) ta_deps: &'a [DepToken],
    pub(crate) fr_deps: &'a [DepToken],
    pub(crate) user_ts_vtx_start: Option<BoundTimestamp>,
    pub(crate) user_ts_vtx_end: Option<BoundTimestamp>,
    pub(crate) user_ts_frag_start: Option<BoundTimestamp>,
    pub(crate) user_ts_frag_end: Option<BoundTimestamp>,
    pub(crate) work_slot: MicroseqWorkSlot,
    pub(crate) work_slot_idx: usize,
    pub(crate) mesh_payload_va: Option<u64>,
    pub(crate) mesh_payload_slot: Option<u16>,
}

/// Stage one compute command onto the Microsequence inner ring; the caller
/// must invoke [`MicroseqQueueStorage::flush_staged`] to commit and ring the
/// doorbell.
pub(crate) fn stage_and_kick_microseq_compute(
    fw: &mut FirmwareSession,
    storage: &mut MicroseqQueueStorage,
    input: MicroseqComputeKickInput<'_, '_>,
) -> Result<(MicroseqFlight, DepToken)> {
    let prof = fw.chip().microseq_profile().ok_or(EINVAL)?;
    let codec = prof.codec;
    storage.ensure_compute_vm_scratch(input.dev, input.vm, fw)?;

    let split_ts = |ts: Option<BoundTimestamp>,
                    direct: bool|
     -> (u64, Option<BoundTimestamp>, Option<Arc<crate::boot::TimestampAlias>>) {
        match ts {
            Some(b) if direct => {
                if let Some(va) = b.fw_va {
                    (va, None, b.fw_alias)
                } else {
                    (0, Some(b), None)
                }
            }
            other => (0, other, None),
        }
    };
    let (user_ts_start_va, host_ts_start, alias_ts_start) =
        split_ts(input.user_ts_start, prof.has_fw_user_timestamp_ops);
    let (user_ts_end_va, host_ts_end, alias_ts_end) =
        split_ts(input.user_ts_end, prof.has_fw_user_timestamp_ops);

    let base_va = input.work_slot.work_va;
    let work_va = base_va + 0x8000;
    let alias_va = input.work_slot.work_alias_va + 0x8000;
    let microseq_va = work_va + 0x1000;
    let has_notifier_pool = storage.notifier_pool.is_some();
    let priv_item_page = if storage.asc_cached_slots && !has_notifier_pool {
        base_va + 0x10000
    } else {
        base_va + 0xc000
    };
    let host_ts_base = if storage.host_ts_va != 0 {
        storage.host_ts_va + (input.work_slot_idx as u64) * (HOST_TS_SLOT_STRIDE as u64)
    } else {
        base_va + 0xc200
    };
    let ts_start_va = if host_ts_start.is_some() {
        host_ts_base
    } else {
        priv_item_page + 0x200
    };
    let ts_end_va = if host_ts_end.is_some() {
        host_ts_base + 8
    } else {
        priv_item_page + 0x208
    };
    let barrier_base_va = priv_item_page + 0x800;

    let (notifier_slot_idx, notifier_va, threshold_va) =
        if let Some(ref mut pool) = storage.notifier_pool {
            let (idx, nva, tva) = pool.acquire(fw)?;
            (Some(idx), nva, tva)
        } else {
            (None, base_va + 0xc000, priv_item_page + 0x100)
        };

    let orig_cl_write = storage.cl.write_idx;
    let stage_res = (|| -> Result<(MicroseqFlight, DepToken)> {
        let next_stamp = storage.cl.stamp_value.wrapping_add(0x100);
        let next_counter = storage.cl.counter.wrapping_add(1);
        let ordinal = storage.cl.ordinal.wrapping_add(1);
        let uuid = storage.base_uuid.wrapping_add(ordinal);

        // 1. Stage external WaitBarrier items for any cross-lane upstream Stamp
        //    dependencies (same-lane CL->CL dependencies execute in strict inner-ring
        //    FIFO order and are elided unless the preceding CL wrote firmware user
        //    timestamps that the follow-up compute shader may read).
        let mut cl_items = [0u64; 4];
        let mut cl_n = 0usize;
        let mut bar_off = 0u64;
        let mut bbuf = [0u8; MICROSEQ_MAX_BARRIER_BYTES];
        let mut waited_self_ts = false;
        for dep in input.deps {
            if let DepToken::Stamp {
                fw_stamp_va,
                value,
                event_slot,
                has_fw_user_ts,
                ..
            } = *dep
            {
                if fw_stamp_va == storage.cl.fw_stamp_va {
                    if !has_fw_user_ts {
                        continue;
                    }
                    if value == storage.cl.stamp_value {
                        waited_self_ts = true;
                    }
                }
                let blen = (codec.encode_barrier)(
                    &MicroseqBarrierParams {
                        wait_stamp_va: fw_stamp_va,
                        wait_value: value,
                        wait_event_slot: event_slot,
                        stamp_self: next_stamp,
                        uuid,
                        external: true,
                        wait_fw_ts: has_fw_user_ts,
                        internal_barrier_type: 0,
                    },
                    &mut bbuf,
                )
                .map_err(|_| EINVAL)?;
                let bva = barrier_base_va + bar_off;
                fw.write_fw_bytes(bva, &bbuf[..blen])?;
                cl_items[cl_n] = bva;
                cl_n += 1;
                bar_off += 0x40;
            }
        }
        if storage.cl.last_had_fw_user_ts && storage.cl.stamp_value != 0 && !waited_self_ts {
            let blen = (codec.encode_barrier)(
                &MicroseqBarrierParams {
                    wait_stamp_va: storage.cl.fw_stamp_va,
                    wait_value: storage.cl.stamp_value,
                    wait_event_slot: storage.cl.event_slot,
                    stamp_self: next_stamp,
                    uuid,
                    external: true,
                    wait_fw_ts: true,
                    internal_barrier_type: 0,
                },
                &mut bbuf,
            )
            .map_err(|_| EINVAL)?;
            let bva = barrier_base_va + bar_off;
            fw.write_fw_bytes(bva, &bbuf[..blen])?;
            cl_items[cl_n] = bva;
            cl_n += 1;
        }

        // 2. Write optional CDM cache-drain trampoline into VM kernel carveout.
        let cdm_entry_va = if let Some(encode_tramp) = codec.encode_cdm_trampoline {
            let mut tramp = [0u8; 12];
            encode_tramp(input.cmd.cdm_ctrl_stream_base, &mut tramp);
            let tramp_va = storage.cl_trampoline_va + (input.work_slot_idx as u64) * 0x40;
            input.vm.write_kernel_bytes(tramp_va, &tramp)?;
            Some(tramp_va)
        } else {
            None
        };

        // 3. Encode Notifier + Threshold + Compute Work + Microsequence program.
        fw.write_fw_u64(threshold_va, 1)?;
        if let Some(write_hdr) = codec.write_notifier_header {
            let buf = fw.fw_bytes_mut(notifier_va, codec.notifier_size)?;
            write_hdr(
                threshold_va,
                next_counter as u32,
                u32::from(input.asid),
                buf,
            )
            .map_err(|_| EINVAL)?;
        } else {
            let mut nbuf = [0u8; MICROSEQ_MAX_NOTIFIER_BYTES];
            let nlen = (codec.encode_notifier)(
                threshold_va,
                next_counter as u32,
                1,
                u32::from(input.asid),
                &mut nbuf,
            )
            .map_err(|_| EINVAL)?;
            fw.write_fw_bytes(notifier_va, &nbuf[..nlen])?;
        }
        fw.write_fw_u64(ts_start_va, 0)?;
        fw.write_fw_u64(ts_end_va, 0)?;

        let params = MicroseqComputeParams {
            cmd: input.cmd,
            usc_exec_base: input.usc_exec_base,
            asid: u32::from(input.asid),
            counter: next_counter,
            ordinal,
            uuid,
            event_slot: storage.cl.event_slot,
            event_generation: next_counter as u32,
            stamp_value: next_stamp,
            work_va,
            register_alias_va: alias_va + 0x20,
            microseq_va,
            queue_va: storage.cl.queue_va,
            stats_va: fw.stage_stats_va(Stage::Compute),
            notifier_va,
            support_va: input.compute_pool.map_or(0, |p| p.support_va),
            driver_stamp_va: storage.cl.driver_stamp_va,
            fw_stamp_va: storage.cl.fw_stamp_va,
            ts_start_va,
            ts_end_va,
            user_ts_start_va,
            user_ts_end_va,
            save_area_va: storage.cl_save_va,
            scratch_va: storage.cl_scratch_va,
            marker_va: storage.cl_marker_va,
            cdm_entry_va,
            attachments: input.attachments,
        };

        storage.work_stage[..MICROSEQ_MAX_COMPUTE_WORK_BYTES].fill(0);
        let wlen = (codec.encode_compute_work)(
            &params,
            &mut storage.work_stage[..MICROSEQ_MAX_COMPUTE_WORK_BYTES],
        )
        .map_err(|_| EINVAL)?;
        storage.ms_stage[..MICROSEQ_MAX_PROGRAM_BYTES].fill(0);
        let mlen = (codec.encode_compute_microseq)(
            &params,
            &mut storage.ms_stage[..MICROSEQ_MAX_PROGRAM_BYTES],
        )
        .map_err(|_| EINVAL)?;

        fw.write_fw_bytes(work_va, &storage.work_stage[..wlen])?;
        fw.write_fw_bytes(microseq_va, &storage.ms_stage[..mlen])?;
        if let Some(pool) = input.compute_pool {
            if prof.bumps_operand_aux {
                let next = fw.read_fw_u32(pool.aux_va)?.wrapping_add(1);
                fw.write_fw_u32(pool.aux_va, next)?;
            }
        }
        for &bva in &cl_items[..cl_n] {
            let _ = storage.cl.push_inner_item(fw, bva)?;
        }
        let _ = storage.cl.push_inner_item(fw, work_va)?;

        let has_fw_user_ts = user_ts_start_va != 0 || user_ts_end_va != 0;
        let is_first = storage.cl.stamp_value == 0;
        storage.cl.stamp_value = next_stamp;
        storage.cl.counter = next_counter;
        storage.cl.ordinal = ordinal;
        storage.cl.last_had_fw_user_ts = has_fw_user_ts;
        storage.pending_cl = Some((
            input.channel_idx,
            storage.pending_cl.map_or(is_first, |(_, f)| f || is_first),
        ));

        let token = DepToken::Stamp {
            fw_stamp_va: storage.cl.fw_stamp_va,
            value: next_stamp,
            event_slot: storage.cl.event_slot,
            stage: Stage::Compute,
            has_fw_user_ts,
        };
        let ptr_notifier_active_links = if notifier_slot_idx.is_some() {
            CachedFwPtr::empty()
        } else {
            match (prof.notifier_active_links_offset, notifier_va) {
                (Some(off), va) if va != 0 => fw.cache_fw_u32(va + off),
                _ => CachedFwPtr::empty(),
            }
        };
        let flight = MicroseqFlight {
            work_slot_idx: input.work_slot_idx,
            notifier_slot_idx,
            fw_stamp_va: storage.cl.fw_stamp_va,
            driver_stamp_va: storage.cl.driver_stamp_va,
            secondary_driver_stamp_va: 0,
            secondary_target_stamp: 0,
            notifier_va,
            target_stamp: next_stamp,
            ts_start_va,
            ts_end_va,
            ts_secondary_start_va: 0,
            ts_secondary_end_va: 0,
            ptr_driver_stamp: fw.cache_fw_u32(storage.cl.driver_stamp_va),
            ptr_secondary_driver_stamp: CachedFwPtr::empty(),
            ptr_notifier_active_links,
            ptr_ts_start: if host_ts_start.is_some() {
                fw.cache_fw_u64(ts_start_va)
            } else {
                CachedFwPtr::empty()
            },
            ptr_ts_end: if host_ts_end.is_some() {
                fw.cache_fw_u64(ts_end_va)
            } else {
                CachedFwPtr::empty()
            },
            ptr_ts_secondary_start: CachedFwPtr::empty(),
            ptr_ts_secondary_end: CachedFwPtr::empty(),
            user_ts_start: host_ts_start,
            user_ts_end: host_ts_end,
            user_ts_secondary_start: None,
            user_ts_secondary_end: None,
            _ts_aliases: [alias_ts_start, alias_ts_end, None, None],
            completed: false,
            quiescent: false,
            scratch_ring_va: 0,
            scratch_slot_idx: 0,
            tvb_scene_idx: None,
            mesh_payload_slot: None,
            is_render: false,
            is_init_bm: false,
        };
        Ok((flight, token))
    })();

    if stage_res.is_err() {
        storage.cl.write_idx = orig_cl_write;
        storage.release_notifier_flight(notifier_slot_idx);
    }
    stage_res
}

/// Stage one 3D render command (`InitBM` once + `RunVertex` + TA->FR barrier
/// + `RunFragment`) onto the Microsequence inner rings; the caller must invoke
/// [`MicroseqQueueStorage::flush_staged`] to commit and ring the doorbell.
pub(crate) fn stage_and_kick_microseq_render(
    fw: &mut FirmwareSession,
    storage: &mut MicroseqQueueStorage,
    input: MicroseqRenderKickInput<'_, '_>,
) -> Result<(MicroseqFlight, DepToken)> {
    let prof = fw.chip().microseq_profile().ok_or(EINVAL)?;
    let codec = prof.codec;
    let geom = RenderGeometry::from_cmd(input.cmd, false, 9).map_err(|_| EINVAL)?;
    let scratch = input.pools.scratch.acquire(input.vm, &geom)?;
    let tracked_scene_idx = if input.pools.tvb()?.scenes_va != 0 {
        match input.pools.tvb_mut()?.acquire_scene_slot(80) {
            Ok(idx) => Some(idx),
            Err(e) => {
                input
                    .pools
                    .scratch
                    .release(scratch.ring_va, scratch.slot_idx);
                return Err(e);
            }
        }
    } else {
        None
    };
    let orig_ta_write = storage.ta.write_idx;
    let orig_fr_write = storage.fr.write_idx;
    let mut acquired_notifier: Option<u16> = None;

    let stage_res = (|| -> Result<(MicroseqFlight, DepToken)> {
        let split_ts = |ts: Option<BoundTimestamp>,
                        direct: bool|
         -> (
            u64,
            Option<BoundTimestamp>,
            Option<Arc<crate::boot::TimestampAlias>>,
        ) {
            match ts {
                Some(b) if direct => {
                    if let Some(va) = b.fw_va {
                        (va, None, b.fw_alias)
                    } else {
                        (0, Some(b), None)
                    }
                }
                other => (0, other, None),
            }
        };
        let (user_ts_vtx_start_va, host_ts_vtx_start, alias_vtx_start) =
            split_ts(input.user_ts_vtx_start, prof.has_fw_user_timestamp_ops);
        let (user_ts_vtx_end_va, host_ts_vtx_end, alias_vtx_end) =
            split_ts(input.user_ts_vtx_end, prof.has_fw_user_timestamp_ops);
        let (user_ts_frag_start_va, host_ts_frag_start, alias_frag_start) =
            split_ts(input.user_ts_frag_start, prof.has_fw_user_timestamp_ops);
        let (user_ts_frag_end_va, host_ts_frag_end, alias_frag_end) =
            split_ts(input.user_ts_frag_end, prof.has_fw_user_timestamp_ops);

        let base_va = input.work_slot.work_va;
        let base_alias_va = input.work_slot.work_alias_va;
        let ta_work_va = base_va;
        let ta_alias_va = base_alias_va;
        let fr_work_va = base_va + 0x4000;
        let fr_alias_va = base_alias_va + 0x4000;
        let ta_ms_va = base_va + 0x1000;
        let fr_ms_va = base_va + 0x5000;
        let has_notifier_pool = storage.notifier_pool.is_some();
        let priv_item_page = if storage.asc_cached_slots && !has_notifier_pool {
            base_va + 0x10000
        } else {
            base_va + 0xc000
        };
        let item_base_va = if storage.asc_cached_slots {
            priv_item_page + 0x1000
        } else {
            priv_item_page + 0x800
        };
        let host_ts_base = if storage.host_ts_va != 0 {
            storage.host_ts_va + (input.work_slot_idx as u64) * (HOST_TS_SLOT_STRIDE as u64)
        } else {
            base_va + 0xc600
        };
        let ts_ta_start_va = if host_ts_vtx_start.is_some() {
            host_ts_base
        } else {
            priv_item_page + 0x600
        };
        let ts_ta_end_va = if host_ts_vtx_end.is_some() {
            host_ts_base + 8
        } else {
            priv_item_page + 0x608
        };
        let ts_fr_start_va = if host_ts_frag_start.is_some() {
            host_ts_base + 16
        } else {
            priv_item_page + 0x610
        };
        let ts_fr_end_va = if host_ts_frag_end.is_some() {
            host_ts_base + 24
        } else {
            priv_item_page + 0x618
        };

        let next_ta_stamp = storage.ta.stamp_value.wrapping_add(0x100);
        let next_fr_stamp = storage.fr.stamp_value.wrapping_add(0x100);
        let next_ta_cnt = storage.ta.counter.wrapping_add(1);
        let next_fr_cnt = storage.fr.counter.wrapping_add(1);
        let ta_ord = storage.ta.ordinal.wrapping_add(1);
        let fr_ord = storage.fr.ordinal.wrapping_add(1);
        let ta_uuid = storage.base_uuid.wrapping_add(ta_ord * 2);
        let fr_uuid = ta_uuid.wrapping_add(1);

        let mut ta_items = [0u64; 4];
        let mut ta_n = 0usize;
        let mut fr_items = [0u64; 4];
        let mut fr_n = 0usize;
        let mut item_off = 0u64;
        {
            let tvb = input.pools.tvb()?;
            if !tvb.initialized && tvb.init_in_flight {
                return Err(EBUSY);
            }
        }
        let need_init_bm = !input.pools.tvb()?.initialized;

        // 1. Stage InitBuffer / tiling_prelude once per VM TVB pool.
        if need_init_bm {
            let tvb = input.pools.tvb()?;
            let mut ibuf = [0u8; MICROSEQ_MAX_INIT_BM_BYTES];
            let ilen = (codec.encode_init_bm)(
                &MicroseqInitBmParams {
                    asid: u32::from(input.asid),
                    pb_slot: tvb.pb_slot,
                    block_count: tvb.blocks,
                    manager_va: tvb.manager_va,
                    stamp_value: next_ta_stamp,
                },
                &mut ibuf,
            )
            .map_err(|_| EINVAL)?;
            let iva = item_base_va + item_off;
            fw.write_fw_bytes(iva, &ibuf[..ilen])?;
            ta_items[ta_n] = iva;
            ta_n += 1;
            item_off += 0x40;
        }

        // 2. Stage external WaitBarrier items on TA and FR for cross-lane upstream
        //    Stamp deps (same-lane TA->TA and FR->FR execute in strict inner-ring
        //    FIFO order and are elided unless waiting on firmware user timestamps).
        let mut bbuf = [0u8; MICROSEQ_MAX_BARRIER_BYTES];
        for dep in input.ta_deps {
            if let DepToken::Stamp {
                fw_stamp_va,
                value,
                event_slot,
                has_fw_user_ts,
                ..
            } = *dep
            {
                if fw_stamp_va == storage.ta.fw_stamp_va && !has_fw_user_ts {
                    continue;
                }
                let blen = (codec.encode_barrier)(
                    &MicroseqBarrierParams {
                        wait_stamp_va: fw_stamp_va,
                        wait_value: value,
                        wait_event_slot: event_slot,
                        stamp_self: next_ta_stamp,
                        uuid: ta_uuid,
                        external: true,
                        wait_fw_ts: has_fw_user_ts,
                        internal_barrier_type: 0,
                    },
                    &mut bbuf,
                )
                .map_err(|_| EINVAL)?;
                let bva = item_base_va + item_off;
                fw.write_fw_bytes(bva, &bbuf[..blen])?;
                ta_items[ta_n] = bva;
                ta_n += 1;
                item_off += 0x40;
            }
        }
        for dep in input.fr_deps {
            if let DepToken::Stamp {
                fw_stamp_va,
                value,
                event_slot,
                has_fw_user_ts,
                ..
            } = *dep
            {
                if fw_stamp_va == storage.fr.fw_stamp_va && !has_fw_user_ts {
                    continue;
                }
                let blen = (codec.encode_barrier)(
                    &MicroseqBarrierParams {
                        wait_stamp_va: fw_stamp_va,
                        wait_value: value,
                        wait_event_slot: event_slot,
                        stamp_self: next_fr_stamp,
                        uuid: fr_uuid,
                        external: true,
                        wait_fw_ts: has_fw_user_ts,
                        internal_barrier_type: 0,
                    },
                    &mut bbuf,
                )
                .map_err(|_| EINVAL)?;
                let bva = item_base_va + item_off;
                fw.write_fw_bytes(bva, &bbuf[..blen])?;
                fr_items[fr_n] = bva;
                fr_n += 1;
                item_off += 0x40;
            }
        }

        // 3. Stage internal TA -> FR WaitBarrier on FR lane before RunFragment.
        let fr_pre_len = (codec.encode_barrier)(
            &MicroseqBarrierParams {
                wait_stamp_va: storage.ta.fw_stamp_va,
                wait_value: next_ta_stamp,
                wait_event_slot: storage.ta.event_slot,
                stamp_self: next_fr_stamp,
                uuid: fr_uuid,
                external: false,
                wait_fw_ts: false,
                internal_barrier_type: 0,
            },
            &mut bbuf,
        )
        .map_err(|_| EINVAL)?;
        let fr_pre_va = item_base_va + item_off;
        fw.write_fw_bytes(fr_pre_va, &bbuf[..fr_pre_len])?;
        fr_items[fr_n] = fr_pre_va;
        fr_n += 1;

        // 4. Select shared per-batch render Notifier (threshold = 2 * N across
        //    consecutive renders staged before `flush_staged()`, keeping
        //    `InitBM` solo). When a decoupled `MicroseqNotifierPool` is active,
        //    each batch borrows one pool slot so individual renders can retire
        //    their work/TVB/scratch slots immediately on stamp completion.
        let batch_notifiers = prof.batches_render_notifiers;
        let joined_staged = if batch_notifiers && !need_init_bm {
            storage
                .staged_render_notifier
                .filter(|sn| sn.asid == u32::from(input.asid))
        } else {
            None
        };
        let (eff_notifier_slot_idx, eff_notifier_va, eff_threshold_va, batch_count) =
            if let Some(sn) = joined_staged {
                (
                    sn.notifier_slot_idx,
                    sn.notifier_va,
                    sn.threshold_va,
                    sn.count.saturating_add(1),
                )
            } else if let Some(ref mut pool) = storage.notifier_pool {
                let (idx, nva, tva) = pool.acquire(fw)?;
                acquired_notifier = Some(idx);
                (Some(idx), nva, tva, 1u32)
            } else {
                (None, base_va + 0xc400, priv_item_page + 0x500, 1u32)
            };
        if codec.write_notifier_header.is_none() {
            fw.write_fw_u64(eff_threshold_va, 2)?;
            let mut nbuf = [0u8; MICROSEQ_MAX_NOTIFIER_BYTES];
            let nlen = (codec.encode_notifier)(
                eff_threshold_va,
                next_ta_cnt as u32,
                2,
                u32::from(input.asid),
                &mut nbuf,
            )
            .map_err(|_| EINVAL)?;
            fw.write_fw_bytes(eff_notifier_va, &nbuf[..nlen])?;
        }
        fw.write_fw_u64(ts_ta_start_va, 0)?;
        fw.write_fw_u64(ts_ta_end_va, 0)?;
        fw.write_fw_u64(ts_fr_start_va, 0)?;
        fw.write_fw_u64(ts_fr_end_va, 0)?;

        let scene_slot = match tracked_scene_idx {
            Some(idx) => {
                let _ = input.pools.tvb_mut()?.next_tvb_ordinal();
                idx as u64
            }
            None => u64::from(input.pools.tvb_mut()?.next_tvb_ordinal() % 80),
        };
        let (tvb_pb_slot, tvb_manager_va, tvb_empty_scene_va, scene_va) = {
            let tvb = input.pools.tvb()?;
            let sva = if tvb.scenes_va != 0 {
                tvb.scenes_va + scene_slot * 0x80
            } else {
                tvb.manager_va
            };
            (tvb.pb_slot, tvb.manager_va, tvb.empty_scene_va, sva)
        };
        let cycle = 0x24_0000 + scene_slot * 0x30;

        let params = MicroseqRenderParams {
            cmd: input.cmd,
            usc_exec_base: input.usc_exec_base,
            asid: u32::from(input.asid),
            ta_counter: next_ta_cnt,
            fr_counter: next_fr_cnt,
            ta_uuid,
            fr_uuid,
            ta_event_slot: storage.ta.event_slot,
            fr_event_slot: storage.fr.event_slot,
            ta_event_gen: next_ta_cnt as u32,
            fr_event_gen: next_fr_cnt as u32,
            ta_stamp: next_ta_stamp,
            fr_stamp: next_fr_stamp,
            ta_work_va,
            ta_register_alias_va: ta_alias_va + 0x40,
            ta_microseq_va: ta_ms_va,
            ta_queue_va: storage.ta.queue_va,
            ta_stats_va: fw.stage_stats_va(Stage::Tiling),
            fr_work_va,
            fr_register_alias_va: fr_alias_va + 0x80,
            fr_microseq_va: fr_ms_va,
            fr_queue_va: storage.fr.queue_va,
            fr_stats_va: fw.stage_stats_va(Stage::Fragment),
            notifier_va: eff_notifier_va,
            support_va: input.pools.operand.support_va,
            shared_tail_ta_va: storage.shared_tail_ta_va,
            shared_tail_fr_va: storage.shared_tail_fr_va,
            ta_driver_stamp_va: storage.ta.driver_stamp_va,
            ta_fw_stamp_va: storage.ta.fw_stamp_va,
            fr_driver_stamp_va: storage.fr.driver_stamp_va,
            fr_fw_stamp_va: storage.fr.fw_stamp_va,
            ta_ts_start_va: ts_ta_start_va,
            ta_ts_end_va: ts_ta_end_va,
            fr_ts_start_va: ts_fr_start_va,
            fr_ts_end_va: ts_fr_end_va,
            user_ts_vtx_start_va,
            user_ts_vtx_end_va,
            user_ts_frag_start_va,
            user_ts_frag_end_va,
            pb_slot: tvb_pb_slot,
            manager_va: tvb_manager_va,
            scene_va,
            empty_buffer_va: tvb_empty_scene_va,
            scene_slot,
            cycle,
            tilemap_va: scratch.tilemap_va,
            heapmeta_va: scratch.heapmeta_va,
            layermeta_va: scratch.layermeta_va,
            tpc_va: scratch.tpc_va,
            tpc_size: scratch.tpc_size_reg,
            deflake_1_va: scratch.deflake_1_va,
            deflake_2_va: scratch.deflake_2_va,
            deflake_3_va: scratch.deflake_3_va,
            ta_status_va: scratch.ta_status_va,
            fr_status_va: scratch.fr_status_va,
            aux_fb_va: scratch.aux_fb_va,
            vtx_attachments: input.vtx_attachments,
            frag_attachments: input.frag_attachments,
            core_mask: fw.core_mask(),
            tiling_control: prof.tiling_control,
            mesh_payload_va: input.mesh_payload_va,
        };

        storage.work_stage[..MICROSEQ_MAX_TILING_WORK_BYTES].fill(0);
        let ta_wlen = (codec.encode_tiling_work)(
            &params,
            &mut storage.work_stage[..MICROSEQ_MAX_TILING_WORK_BYTES],
        )
        .map_err(|_| EINVAL)?;
        storage.ms_stage[..MICROSEQ_MAX_PROGRAM_BYTES].fill(0);
        let ta_mlen = (codec.encode_tiling_microseq)(
            &params,
            &mut storage.ms_stage[..MICROSEQ_MAX_PROGRAM_BYTES],
        )
        .map_err(|_| EINVAL)?;
        fw.write_fw_bytes(ta_work_va, &storage.work_stage[..ta_wlen])?;
        fw.write_fw_bytes(ta_ms_va, &storage.ms_stage[..ta_mlen])?;

        storage.work_stage[..MICROSEQ_MAX_FRAGMENT_WORK_BYTES].fill(0);
        let fr_wlen = (codec.encode_fragment_work)(
            &params,
            &mut storage.work_stage[..MICROSEQ_MAX_FRAGMENT_WORK_BYTES],
        )
        .map_err(|_| EINVAL)?;
        storage.ms_stage[..MICROSEQ_MAX_PROGRAM_BYTES].fill(0);
        let fr_mlen = (codec.encode_fragment_microseq)(
            &params,
            &mut storage.ms_stage[..MICROSEQ_MAX_PROGRAM_BYTES],
        )
        .map_err(|_| EINVAL)?;
        fw.write_fw_bytes(fr_work_va, &storage.work_stage[..fr_wlen])?;
        fw.write_fw_bytes(fr_ms_va, &storage.ms_stage[..fr_mlen])?;

        for &iva in &ta_items[..ta_n] {
            let _ = storage.ta.push_inner_item(fw, iva)?;
        }
        let _ = storage.ta.push_inner_item(fw, ta_work_va)?;
        for &iva in &fr_items[..fr_n] {
            let _ = storage.fr.push_inner_item(fw, iva)?;
        }
        let _ = storage.fr.push_inner_item(fw, fr_work_va)?;

        if let Some(write_hdr) = codec.write_notifier_header {
            fw.write_fw_u64(eff_threshold_va, u64::from(batch_count) * 2)?;
            let buf = fw.fw_bytes_mut(eff_notifier_va, codec.notifier_size)?;
            write_hdr(eff_threshold_va, next_fr_stamp, u32::from(input.asid), buf)
                .map_err(|_| EINVAL)?;
        }
        if prof.bumps_operand_aux {
            let next = fw.read_fw_u32(input.pools.operand.aux_va)?.wrapping_add(2);
            fw.write_fw_u32(input.pools.operand.aux_va, next)?;
        }
        if prof.tracks_tvb_submissions {
            input.pools.tvb_mut()?.increment_submissions(fw)?;
        }

        if joined_staged.is_some() {
            if let (Some(pool), Some(sidx)) = (&mut storage.notifier_pool, eff_notifier_slot_idx) {
                pool.add_flight(sidx);
            }
        }
        if batch_notifiers && !need_init_bm {
            storage.staged_render_notifier = Some(StagedRenderNotifier {
                notifier_slot_idx: eff_notifier_slot_idx,
                notifier_va: eff_notifier_va,
                threshold_va: eff_threshold_va,
                count: batch_count,
                asid: u32::from(input.asid),
            });
        } else {
            storage.staged_render_notifier = None;
        }
        if need_init_bm {
            input.pools.tvb_mut()?.init_in_flight = true;
        }

        let ta_first = storage.ta.stamp_value == 0;
        let fr_first = storage.fr.stamp_value == 0;
        storage.ta.stamp_value = next_ta_stamp;
        storage.ta.counter = next_ta_cnt;
        storage.ta.ordinal = ta_ord;
        storage.fr.stamp_value = next_fr_stamp;
        storage.fr.counter = next_fr_cnt;
        storage.fr.ordinal = fr_ord;
        storage.pending_fr = Some((
            input.fr_channel_idx,
            storage.pending_fr.map_or(fr_first, |(_, f)| f || fr_first),
        ));
        storage.pending_ta = Some((
            input.ta_channel_idx,
            storage.pending_ta.map_or(ta_first, |(_, f)| f || ta_first),
        ));

        let has_fw_user_ts = user_ts_vtx_start_va != 0
            || user_ts_vtx_end_va != 0
            || user_ts_frag_start_va != 0
            || user_ts_frag_end_va != 0;
        let token = DepToken::Stamp {
            fw_stamp_va: storage.fr.fw_stamp_va,
            value: next_fr_stamp,
            event_slot: storage.fr.event_slot,
            stage: Stage::Fragment,
            has_fw_user_ts,
        };
        let ptr_notifier_active_links = if eff_notifier_slot_idx.is_some() {
            CachedFwPtr::empty()
        } else {
            match (prof.notifier_active_links_offset, eff_notifier_va) {
                (Some(off), va) if va != 0 => fw.cache_fw_u32(va + off),
                _ => CachedFwPtr::empty(),
            }
        };
        let flight = MicroseqFlight {
            work_slot_idx: input.work_slot_idx,
            notifier_slot_idx: eff_notifier_slot_idx,
            fw_stamp_va: storage.fr.fw_stamp_va,
            driver_stamp_va: storage.fr.driver_stamp_va,
            secondary_driver_stamp_va: storage.ta.driver_stamp_va,
            secondary_target_stamp: next_ta_stamp,
            notifier_va: eff_notifier_va,
            target_stamp: next_fr_stamp,
            ts_start_va: ts_ta_start_va,
            ts_end_va: ts_ta_end_va,
            ts_secondary_start_va: ts_fr_start_va,
            ts_secondary_end_va: ts_fr_end_va,
            ptr_driver_stamp: fw.cache_fw_u32(storage.fr.driver_stamp_va),
            ptr_secondary_driver_stamp: fw.cache_fw_u32(storage.ta.driver_stamp_va),
            ptr_notifier_active_links,
            ptr_ts_start: if host_ts_vtx_start.is_some() {
                fw.cache_fw_u64(ts_ta_start_va)
            } else {
                CachedFwPtr::empty()
            },
            ptr_ts_end: if host_ts_vtx_end.is_some() {
                fw.cache_fw_u64(ts_ta_end_va)
            } else {
                CachedFwPtr::empty()
            },
            ptr_ts_secondary_start: if host_ts_frag_start.is_some() {
                fw.cache_fw_u64(ts_fr_start_va)
            } else {
                CachedFwPtr::empty()
            },
            ptr_ts_secondary_end: if host_ts_frag_end.is_some() {
                fw.cache_fw_u64(ts_fr_end_va)
            } else {
                CachedFwPtr::empty()
            },
            user_ts_start: host_ts_vtx_start,
            user_ts_end: host_ts_vtx_end,
            user_ts_secondary_start: host_ts_frag_start,
            user_ts_secondary_end: host_ts_frag_end,
            _ts_aliases: [
                alias_vtx_start,
                alias_vtx_end,
                alias_frag_start,
                alias_frag_end,
            ],
            completed: false,
            quiescent: false,
            scratch_ring_va: scratch.ring_va,
            scratch_slot_idx: scratch.slot_idx,
            tvb_scene_idx: tracked_scene_idx.map(|i| i as u8),
            mesh_payload_slot: input.mesh_payload_slot,
            is_render: true,
            is_init_bm: need_init_bm,
        };
        Ok((flight, token))
    })();

    if stage_res.is_err() {
        storage.ta.write_idx = orig_ta_write;
        storage.fr.write_idx = orig_fr_write;
        storage.release_notifier_flight(acquired_notifier);
        if let Some(sidx) = tracked_scene_idx {
            if let Ok(tvb) = input.pools.tvb_mut() {
                tvb.release_scene_slot(sidx);
            }
        }
        input
            .pools
            .scratch
            .release(scratch.ring_va, scratch.slot_idx);
    }
    stage_res
}

/// Poll one [`MicroseqFlight`] for firmware stamp retirement and write back
/// any requested userspace start/end timestamps converted to 1 GHz ns.
/// The caller must drain the firmware RX ring before polling flights.
pub(crate) fn poll_microseq_flight(
    fw: &mut FirmwareSession,
    flight: &mut MicroseqFlight,
) -> Result<bool> {
    if flight.quiescent {
        return Ok(true);
    }
    if fw.has_crashed() {
        return Err(EIO);
    }

    let cur = fw.read_cached_u32(flight.ptr_driver_stamp, flight.driver_stamp_va)?;
    let secondary_done = if flight.secondary_driver_stamp_va != 0 {
        stamp_reached(
            fw.read_cached_u32(
                flight.ptr_secondary_driver_stamp,
                flight.secondary_driver_stamp_va,
            )?,
            flight.secondary_target_stamp,
        )
    } else {
        true
    };
    if stamp_reached(cur, flight.target_stamp) && secondary_done {
        if !flight.completed {
            for (dst, ptr, va) in [
                (&flight.user_ts_start, flight.ptr_ts_start, flight.ts_start_va),
                (&flight.user_ts_end, flight.ptr_ts_end, flight.ts_end_va),
                (
                    &flight.user_ts_secondary_start,
                    flight.ptr_ts_secondary_start,
                    flight.ts_secondary_start_va,
                ),
                (
                    &flight.user_ts_secondary_end,
                    flight.ptr_ts_secondary_end,
                    flight.ts_secondary_end_va,
                ),
            ] {
                if let Some(ts) = dst {
                    if va != 0 {
                        let raw = fw.read_cached_u64(ptr, va)?;
                        ts.write_u64(ComputeFlight::resolve_user_timestamp_ns(raw))?;
                    }
                }
            }
            flight.completed = true;
        }
        // When the flight uses a decoupled `MicroseqNotifierPool` slot, notifier
        // lifetime is tracked independently (`active_flights == 0 && active_links == 0`),
        // so the flight and its work/TVB/scratch slots retire immediately on stamp
        // completion without waiting for firmware to unlink the notifier.
        let unlinked = if flight.notifier_slot_idx.is_some() {
            true
        } else {
            let active_links_off = fw
                .chip()
                .microseq_profile()
                .and_then(|p| p.notifier_active_links_offset);
            match (active_links_off, flight.notifier_va) {
                (Some(off), va) if va != 0 => {
                    let active_links = match flight.ptr_notifier_active_links.read_u32_fast() {
                        Some(v) => v,
                        None => fw.read_fw_u32(va + off)?,
                    };
                    active_links == 0
                }
                _ => true,
            }
        };
        if unlinked {
            flight.quiescent = true;
        }
    }
    Ok(flight.quiescent)
}
