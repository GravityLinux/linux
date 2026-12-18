// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Data-driven Scheduled 3D render submission transport (`G16S`/`G16C`/`G17P`/`G17G`).
//!
//! All per-generation differences are driven strictly by [`crate::hw::ScheduledProfile`],
//! [`crate::hw::CompactTvbSpec`], [`crate::hw::ScheduledCodec`], and
//! [`crate::boot::FwLifecycleHook`] — zero chip-name checks or `direct_mode` branches.

use kernel::{
    device::{
        Bound,
        Device, //
    },
    prelude::*,
    sync::{
        new_mutex,
        Arc,
        Mutex, //
    },
    uapi, //
};

use crate::{
    boot::{
        FirmwareSession,
        FwLifecycleHook, //
    },
    channel::sksm_kick_render,
    driver::SgxIoMem,
    flight::{
        ring_reached,
        stamp_reached,
        BoundTimestamp,
        ComputeFlight,
        RenderFlight, //
    },
    fw::{
        proto::{
            layout,
            QueuePriority,
            RtkitEndpoint,
            Stage, //
        },
        queue::{
            EventSignalItem,
            JobListHeader,
            OuterRingSlot,
            QueueContext,
            QueueParameters,
            POINTER_DONE_OFFSET,
            POINTER_READ_OFFSET,
            POINTER_WRITE_OFFSET, //
        },
        render::{
            compact_offset,
            EventControl,
            FragmentDescriptor,
            FragmentDescriptorParams,
            FragmentProgramParams,
            RenderGeometry,
            SceneRecord,
            TilingDescriptor,
            TilingDescriptorParams,
            TilingProgramParams,
            TvbBlockControl,
            ZlsBufferParams,
            TVB_CONTEXT_BASE, //
        },
        FwPtr,
        work::{
            EndMarker,
            GridDependency,
            RenderRecordParams,
            RenderWrapperParams,
            WorkRecord,
            WorkWrapper,
            WorkWrapperParams, //
        }, //
    },
    hw::{
        regs::uat,
        ScheduledCompletionMode,
        ScheduledFraming,
        ScheduledKickMode,
        TvbSpec, //
    },
    mem::dsb_sy,
    mmu::{
        MmuSlots,
        Vm, //
    },
    pool::VmRenderPools,
    transport::{
        fw_va_to_ctx0_alias,
        write_queue_pointers_for_abi,
        write_queue_record_for_abi, //
    }, //
};

/// Size of one reusable firmware 3D render work slot (`7 × 16 KiB = 112 KiB`).
const RENDER_WORK_SLOT_SIZE: u64 = 7 * (uat::PAGE_SIZE as u64);
const RENDER_WORK_SLOT_STRIDE: u64 = 8 * (uat::PAGE_SIZE as u64);

const SLOT_EVENT_CTRL_OFFSET: u64 = 0x0200;
const SLOT_TA_DESC_OFFSET: u64 = 0x2940;
const SLOT_TA_PRELUDE_OFFSET: u64 = 0x4000;
const SLOT_TA_END_ITEM_OFFSET: u64 = 0x40c0;
const SLOT_FR_PAGE_OFFSET: u64 = 0x8000;
const SLOT_FR_DESC_OFFSET: u64 = 0x9b40;
const SLOT_FR_PRELUDE_OFFSET: u64 = 0xc000;
const SLOT_FR_END_ITEM_OFFSET: u64 = 0xc0c0;
const SLOT_TA_TAIL_OFFSET: u64 = 0x1_0000;
const SLOT_FR_TAIL_OFFSET: u64 = 0x1_4000;
const SLOT_TA_STAMP_OFFSET: u64 = 0x1_8000;
const SLOT_FR_STAMP_OFFSET: u64 = 0x1_8040;
const SLOT_TA_TS_START_OFFSET: u64 = 0x1_8100;
const SLOT_TA_TS_END_OFFSET: u64 = 0x1_8108;
const SLOT_FR_TS_START_OFFSET: u64 = 0x1_8110;
const SLOT_FR_TS_END_OFFSET: u64 = 0x1_8118;
const SLOT_TA_USER_TS_OFFSET: u64 = 0x1_8120;
const SLOT_FR_USER_TS_OFFSET: u64 = 0x1_8130;
const SLOT_EVENT_COUNTER_OFFSET: u64 = 0x1_8200;

/// Offsets inside the persistent TA/FR control pages (`16 KiB` each).
const QUEUE_FIRMWARE_STAMP_OFFSET: u64 = 0x1040;
const QUEUE_JOB_LIST_OFFSET: u64 = 0x1100;
const QUEUE_CONTEXT_OFFSET: u64 = 0x1200;

/// Size of one 256-slot `WorkRecord` circular scratch array (`128 KiB`).
const WORK_SCRATCH_ARRAY_SIZE: usize = layout::WORK_RECORD_SLOTS * layout::WORK_RECORD_SIZE;

/// One reusable 7-page firmware 3D render work slot allocated from `MmuSlots`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct RenderWorkSlot {
    pub(crate) base_va: u64,
    pub(crate) ta_desc_alias_va: u64,
    pub(crate) fr_desc_alias_va: u64,
}

impl RenderWorkSlot {
    /// Allocate and map a new 7-page render work slot in firmware VA + `ctx0`.
    pub(crate) fn allocate(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
    ) -> Result<Self> {
        let base_va = slots.alloc_fw_va(RENDER_WORK_SLOT_STRIDE, uat::PAGE_SIZE as u64)?;
        let ta_page_alias = fw_va_to_ctx0_alias(fw, base_va)?;
        let fr_page_alias = fw_va_to_ctx0_alias(fw, base_va + SLOT_FR_PAGE_OFFSET)?;
        let page = uat::PAGE_SIZE;

        fw.alloc_and_map_fw(
            dev,
            base_va,
            RENDER_WORK_SLOT_SIZE as usize,
            uat::PTE_FW_SHARED_RW,
        )?;
        fw.alias_fw_to_ctx0(
            dev,
            ta_page_alias,
            base_va,
            page,
            uat::PTE_GPU_SHARED_RO_EXEC,
        )?;
        fw.alias_fw_to_ctx0(
            dev,
            fr_page_alias,
            base_va + SLOT_FR_PAGE_OFFSET,
            page,
            uat::PTE_GPU_SHARED_RO_EXEC,
        )?;

        Ok(Self {
            base_va,
            ta_desc_alias_va: ta_page_alias + SLOT_TA_DESC_OFFSET,
            fr_desc_alias_va: fr_page_alias + (SLOT_FR_DESC_OFFSET - SLOT_FR_PAGE_OFFSET),
        })
    }
}

/// Persistent firmware storage for one paired TA + FR render queue lane.
pub(crate) struct RenderQueueStorage {
    pub(crate) ta_queue_va: u64,
    pub(crate) ta_pointers_va: u64,
    pub(crate) ta_ring_va: u64,
    pub(crate) ta_scratch_high_va: u64,
    pub(crate) ta_scratch_low_va: u64,
    pub(crate) fr_queue_va: u64,
    pub(crate) fr_pointers_va: u64,
    pub(crate) fr_ring_va: u64,
    pub(crate) fr_scratch_high_va: u64,
    pub(crate) fr_scratch_low_va: u64,
    pub(crate) context_va: u64,
    pub(crate) slots: KVec<RenderWorkSlot>,
    pub(crate) ta_stage: KVVec<u8>,
    pub(crate) fr_stage: KVVec<u8>,
}

impl RenderQueueStorage {
    /// Allocate and initialize paired TA and FR firmware queue records, rings,
    /// pointers, and `ctx0`-aliased 128 KiB `WorkRecord` scratch arrays.
    pub(crate) fn create(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        priority: QueuePriority,
        ta_uuid: u16,
        fr_uuid: u16,
    ) -> Result<Self> {
        let page = uat::PAGE_SIZE;
        let ta_queue_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let ta_pointers_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let ta_ring_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let ta_scratch_high_va = slots.alloc_fw_va(WORK_SCRATCH_ARRAY_SIZE as u64, page as u64)?;
        let ta_scratch_low_va = fw_va_to_ctx0_alias(fw, ta_scratch_high_va)?;

        let fr_queue_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let fr_pointers_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let fr_ring_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let fr_scratch_high_va = slots.alloc_fw_va(WORK_SCRATCH_ARRAY_SIZE as u64, page as u64)?;
        let fr_scratch_low_va = fw_va_to_ctx0_alias(fw, fr_scratch_high_va)?;

        for va in [
            ta_queue_va,
            ta_pointers_va,
            ta_ring_va,
            fr_queue_va,
            fr_pointers_va,
            fr_ring_va,
        ] {
            fw.alloc_and_map_fw(dev, va, page, uat::PTE_FW_SHARED_RW)?;
        }
        for (high, low) in [
            (ta_scratch_high_va, ta_scratch_low_va),
            (fr_scratch_high_va, fr_scratch_low_va),
        ] {
            fw.alloc_and_map_fw(dev, high, WORK_SCRATCH_ARRAY_SIZE, uat::PTE_FW_SHARED_RW)?;
            fw.alias_fw_to_ctx0(
                dev,
                low,
                high,
                WORK_SCRATCH_ARRAY_SIZE,
                uat::PTE_GPU_SHARED_RO_EXEC,
            )?;
        }

        let job_list_va = ta_queue_va + QUEUE_JOB_LIST_OFFSET;
        let context_va = ta_queue_va + QUEUE_CONTEXT_OFFSET;

        let jl = JobListHeader::new(job_list_va);
        fw.write_fw_bytes(job_list_va, jl.as_bytes())?;
        let qctx = QueueContext::default();
        fw.write_fw_bytes(context_va, qctx.as_bytes())?;

        write_queue_pointers_for_abi(fw, ta_pointers_va)?;
        write_queue_pointers_for_abi(fw, fr_pointers_va)?;

        for (q_va, ptrs_va, ring_va, uuid) in [
            (ta_queue_va, ta_pointers_va, ta_ring_va, ta_uuid),
            (fr_queue_va, fr_pointers_va, fr_ring_va, fr_uuid),
        ] {
            write_queue_record_for_abi(
                fw,
                q_va,
                QueueParameters {
                    pointers_va: ptrs_va,
                    ring_va,
                    job_list_va,
                    context_va,
                    uuid: u32::from(uuid),
                    priority,
                    aux_flags: 0,
                },
            )?;
        }

        let mut ta_stage = KVVec::new();
        ta_stage.extend_with(TilingDescriptor::SIZE, 0, GFP_KERNEL)?;
        let mut fr_stage = KVVec::new();
        fr_stage.extend_with(FragmentDescriptor::SIZE, 0, GFP_KERNEL)?;

        dsb_sy();
        Ok(Self {
            ta_queue_va,
            ta_pointers_va,
            ta_ring_va,
            ta_scratch_high_va,
            ta_scratch_low_va,
            fr_queue_va,
            fr_pointers_va,
            fr_ring_va,
            fr_scratch_high_va,
            fr_scratch_low_va,
            context_va,
            slots: KVec::new(),
            ta_stage,
            fr_stage,
        })
    }

    /// Ensure at least `slot_idx + 1` reusable render work slots are allocated.
    pub(crate) fn get_or_alloc_slot(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        slot_idx: usize,
    ) -> Result<RenderWorkSlot> {
        while self.slots.len() <= slot_idx {
            let slot = RenderWorkSlot::allocate(dev, slots, fw)?;
            self.slots.push(slot, GFP_KERNEL)?;
        }
        Ok(self.slots[slot_idx])
    }

    /// Unmap and reclaim all firmware DMA pages, `ctx0` aliases, and `fw_arena`
    /// VAs owned by this paired TA + FR render lane and its work slots.
    pub(crate) fn release_fw(&self, slots: &MmuSlots, fw: &mut FirmwareSession) -> bool {
        let page = uat::PAGE_SIZE;
        if !fw.close_queue_context(self.context_va) {
            // On chips without `CloseContext` (e.g. `G17G`), retain only the
            // tiny queue/pointers/ring/context headers and schedule deferred
            // reclamation (1000 ms) of the multi-MiB work slots & scratch arrays.
            if !fw.has_crashed()
                && fw
                    .chip()
                    .scheduled_profile()
                    .is_some_and(|p| p.close_context_opcode.is_none())
            {
                let mut fw_unmaps = KVec::new();
                let mut ctx0_unmaps = KVec::new();
                let mut free_vas = KVec::new();
                for slot in self.slots.iter() {
                    let _ = ctx0_unmaps
                        .push((slot.ta_desc_alias_va - SLOT_TA_DESC_OFFSET, page), GFP_KERNEL);
                    let _ = ctx0_unmaps.push(
                        (
                            slot.fr_desc_alias_va - (SLOT_FR_DESC_OFFSET - SLOT_FR_PAGE_OFFSET),
                            page,
                        ),
                        GFP_KERNEL,
                    );
                    let _ = fw_unmaps
                        .push((slot.base_va, RENDER_WORK_SLOT_SIZE as usize), GFP_KERNEL);
                    let _ = free_vas.push((slot.base_va, RENDER_WORK_SLOT_STRIDE), GFP_KERNEL);
                }
                for (high, low) in [
                    (self.ta_scratch_high_va, self.ta_scratch_low_va),
                    (self.fr_scratch_high_va, self.fr_scratch_low_va),
                ] {
                    let _ = ctx0_unmaps.push((low, WORK_SCRATCH_ARRAY_SIZE), GFP_KERNEL);
                    let _ = fw_unmaps.push((high, WORK_SCRATCH_ARRAY_SIZE), GFP_KERNEL);
                    let _ = free_vas.push((high, WORK_SCRATCH_ARRAY_SIZE as u64), GFP_KERNEL);
                }
                fw.schedule_deferred_release(1_000, fw_unmaps, ctx0_unmaps, free_vas);
            }
            return false;
        }
        let mut batch = crate::boot::FwUnmapBatch::new();
        for slot in self.slots.iter() {
            fw.unmap_ctx0_alias_deferred(slot.ta_desc_alias_va - SLOT_TA_DESC_OFFSET, page);
            fw.unmap_ctx0_alias_deferred(
                slot.fr_desc_alias_va - (SLOT_FR_DESC_OFFSET - SLOT_FR_PAGE_OFFSET),
                page,
            );
            fw.unmap_fw_deferred(slot.base_va, RENDER_WORK_SLOT_SIZE as usize, &mut batch);
            let _ = slots.free_fw_va(slot.base_va, RENDER_WORK_SLOT_STRIDE);
        }
        for (high, low) in [
            (self.ta_scratch_high_va, self.ta_scratch_low_va),
            (self.fr_scratch_high_va, self.fr_scratch_low_va),
        ] {
            fw.unmap_ctx0_alias_deferred(low, WORK_SCRATCH_ARRAY_SIZE);
            fw.unmap_fw_deferred(high, WORK_SCRATCH_ARRAY_SIZE, &mut batch);
            let _ = slots.free_fw_va(high, WORK_SCRATCH_ARRAY_SIZE as u64);
        }
        for va in [
            self.ta_queue_va,
            self.ta_pointers_va,
            self.ta_ring_va,
            self.fr_queue_va,
            self.fr_pointers_va,
            self.fr_ring_va,
        ] {
            fw.unmap_fw_deferred(va, page, &mut batch);
            let _ = slots.free_fw_va(va, page as u64);
        }
        fw.finish_fw_unmap_batch(&mut batch);
        true
    }
}

/// Ensure the per-VM shared 3D render pools (`RenderOperandPool`, `TvbPool`,
/// `RenderScratchCache`) are initialized, returning a shared handle usable by
/// multiple concurrent render flights on the same VM.
pub(crate) fn ensure_vm_render_pools(
    dev: &Device<Bound>,
    slots: &MmuSlots,
    vm: &Vm<'_>,
    asid: u16,
    fw: &mut FirmwareSession,
) -> Result<Arc<Mutex<VmRenderPools>>> {
    if let Some(existing) = vm.render_pools() {
        let mut guard = existing.lock();
        guard.operand.bind_asid(asid);
        guard.ensure_tvb_for_asid(dev, slots, vm, asid, fw)?;
        drop(guard);
        return Ok(existing);
    }
    let pools = VmRenderPools::create(dev, slots, vm, asid, fw)?;
    let shared = Arc::pin_init(new_mutex!(pools), GFP_KERNEL)?;
    Ok(vm.set_render_pools(shared))
}

/// Inputs required to stage and kick one 3D render command (`TA` + `FR`).
pub(crate) struct RenderKickInput<'a, 'drm> {
    pub(crate) vm: &'a Vm<'drm>,
    pub(crate) pools: &'a mut VmRenderPools,
    pub(crate) cmd: &'a uapi::drm_asahi_cmd_render,
    pub(crate) fragment_attachment_count: u32,
    pub(crate) asid: u16,
    pub(crate) priority: QueuePriority,
    pub(crate) ta_channel_idx: usize,
    pub(crate) fr_channel_idx: usize,
    pub(crate) ta_grid: u8,
    pub(crate) fr_grid: u8,
    pub(crate) usc_exec_base: u64,
    pub(crate) storage: &'a mut RenderQueueStorage,
    pub(crate) lane_idx: usize,
    pub(crate) slot: RenderWorkSlot,
    pub(crate) slot_idx: usize,
    pub(crate) ordinal: u32,
    pub(crate) wrap_reuse: bool,
    pub(crate) ta_inner_write: u32,
    pub(crate) fr_inner_write: u32,
    pub(crate) first_on_queue: bool,
    pub(crate) sksm_bound: bool,
    pub(crate) ta_extra_deps: &'a [GridDependency],
    pub(crate) fr_extra_deps: &'a [GridDependency],
    pub(crate) user_ts_vtx_start: Option<BoundTimestamp>,
    pub(crate) user_ts_vtx_end: Option<BoundTimestamp>,
    pub(crate) user_ts_frag_start: Option<BoundTimestamp>,
    pub(crate) user_ts_frag_end: Option<BoundTimestamp>,
    /// Object payload region for `DRM_ASAHI_RENDER_NATIVE_MESH` renders.
    pub(crate) mesh_payload_va: Option<u64>,
    pub(crate) mesh_payload_slot: Option<u16>,
}

/// Outcome of staging and kicking one 3D render command.
pub(crate) struct RenderKickResult {
    pub(crate) flight: RenderFlight,
    pub(crate) new_ta_inner_write: u32,
    pub(crate) new_fr_inner_write: u32,
}

/// Preserve firmware-owned runtime bytes when reusing a 512-byte `WorkRecord`
/// slot after this queue storage wraps (`local_submits >= 256`).
fn write_work_record_with_wrap(
    fw: &mut FirmwareSession,
    rec_va: u64,
    rec: &WorkRecord,
    wrap_reuse: bool,
    is_fragment: bool,
    framing: ScheduledFraming,
    merge_on_wrap_reuse: bool,
) -> Result {
    if wrap_reuse && merge_on_wrap_reuse {
        fw.fw_mut::<WorkRecord>(rec_va)?.merge_wrapped_from(
            rec,
            matches!(framing, ScheduledFraming::DirectWithEventSignal),
            false,
            is_fragment,
        );
    } else {
        *fw.fw_mut(rec_va)? = *rec;
    }
    Ok(())
}

/// Stage paired TA + FR render descriptors, programs, wrappers, and work records,
/// invoke lifecycle hooks, publish FR then TA, and kick hardware according to
/// `chip.scheduled_profile()`.
pub(crate) fn stage_and_kick_render(
    fw: &mut FirmwareSession,
    sgx_io: &SgxIoMem<'_>,
    input: RenderKickInput<'_, '_>,
) -> Result<RenderKickResult> {
    let chip = fw.chip();
    let prof = chip.scheduled_profile().ok_or(EINVAL)?;
    if !matches!(chip.tvb, TvbSpec::Compact(_)) {
        return Err(EINVAL);
    }
    let cmd = input.cmd;

    // 1. Validate framebuffer/tile geometry and acquire rotating scratch slot.
    let geom = RenderGeometry::compute(
        prof.codec.supports_4x_32x32_utile,
        prof.codec.block_bits,
        cmd.width_px,
        cmd.height_px,
        cmd.layers,
        cmd.samples,
        cmd.utile_width_px,
        cmd.utile_height_px,
        cmd.sample_size_B,
    )
    .map_err(|_| EINVAL)?;

    if fw.work_tx_available(input.fr_channel_idx)? == 0
        || fw.work_tx_available(input.ta_channel_idx)? == 0
    {
        return Err(EBUSY);
    }
    let tvb_spec = match chip.tvb {
        TvbSpec::Compact(c) => c,
        TvbSpec::BufferManager { .. } => return Err(EINVAL),
    };
    let scratch = input.pools.acquire_scratch(input.vm, &geom)?;
    let mut input = input;
    let scene_idx = match input.pools.tvb_mut()?.acquire_scene_slot(tvb_spec.scene_table_slots) {
        Ok(idx) => idx,
        Err(e) => {
            input.pools.release_scratch(scratch.ring_va, scratch.slot_idx);
            return Err(e);
        }
    };
    let pool_a_idx = if tvb_spec.pool_a_entries > 0 {
        match input.pools.tvb_mut()?.acquire_pool_a_slot(tvb_spec.pool_a_entries) {
            Ok(idx) => Some(idx),
            Err(e) => {
                if let Ok(tvb) = input.pools.tvb_mut() {
                    tvb.release_scene_slot(scene_idx);
                }
                input.pools.release_scratch(scratch.ring_va, scratch.slot_idx);
                return Err(e);
            }
        }
    } else {
        None
    };
    let res = stage_and_kick_render_with_scratch(
        fw,
        sgx_io,
        &mut input,
        geom,
        scratch,
        scene_idx,
        pool_a_idx,
    );
    if res.is_err() {
        if let Ok(tvb) = input.pools.tvb_mut() {
            if let Some(pidx) = pool_a_idx {
                tvb.release_pool_a_slot(pidx);
            }
            tvb.release_scene_slot(scene_idx);
        }
        input.pools.release_scratch(scratch.ring_va, scratch.slot_idx);
    }
    res
}

fn stage_and_kick_render_with_scratch(
    fw: &mut FirmwareSession,
    sgx_io: &SgxIoMem<'_>,
    input: &mut RenderKickInput<'_, '_>,
    geom: RenderGeometry,
    scratch: crate::pool::scratch::ScratchBinding,
    scene_idx: usize,
    pool_a_idx: Option<usize>,
) -> Result<RenderKickResult> {
    let chip = fw.chip();
    let prof = chip.scheduled_profile().ok_or(EINVAL)?;
    let tvb_spec = match chip.tvb {
        TvbSpec::Compact(c) => c,
        TvbSpec::BufferManager { .. } => return Err(EINVAL),
    };
    let cmd = input.cmd;
    let (
        tvb_ordinal,
        pb_slot,
        manager_va,
        empty_scene_va,
        tvb_scenes_va,
        tvb_pool_a_va,
        tvb_pool_a_slots_va,
        tvb_ta_status_fw_va,
        tvb_fr_status_fw_va,
        tvb_block_control_va,
        tvb_counter_va,
    ) = {
        let tvb = input.pools.tvb_mut()?;
        (
            tvb.next_tvb_ordinal(),
            tvb.pb_slot,
            tvb.manager_va,
            tvb.empty_scene_va,
            tvb.scenes_va,
            tvb.pool_a_va,
            tvb.pool_a_slots_va,
            tvb.ta_status_fw_va,
            tvb.fr_status_fw_va,
            tvb.block_control_va,
            tvb.counter_va,
        )
    };
    let support_va = input.pools.operand.support_va;
    let aux_va = input.pools.operand.aux_va;
    let aux_ordinal = if matches!(chip.operand_pool, crate::hw::OperandPoolSpec::DeviceSharedUnified { .. }) {
        fw.next_render_aux_ordinal()
    } else {
        input.pools.operand.next_aux_ordinal()
    };

    // Generation-agnostic cold first-render activation hook.
    fw.lifecycle_hook(FwLifecycleHook::BeforeFirstRender)?;

    let ordinal = input.ordinal;
    let stamp = (ordinal.wrapping_add(1)).wrapping_shl(8);
    let prev_stamp = stamp.wrapping_sub(0x100);
    let global_ordinal = fw.next_render_ordinal();
    let is_first_opening = prof.render_uses_global_ordinal && global_ordinal == 0;

    let scene_slot = if tvb_spec.scene_slot0_separate || tvb_spec.scene_table_slots < 80 {
        scene_idx + 1
    } else {
        (scene_idx + 1) % tvb_spec.scene_table_slots
    };
    let scene_va = tvb_scenes_va + (scene_slot as u64) * 0x80;
    let cycle = if tvb_spec.scene_slot0_separate {
        let phase = scene_idx % 36;
        if phase == 35 {
            tvb_spec.cycle_base
        } else {
            tvb_spec.cycle_base + tvb_spec.cycle_stride + (phase as u64) * tvb_spec.cycle_stride
        }
    } else {
        tvb_spec.cycle_base + ((scene_slot % 36) as u64) * tvb_spec.cycle_stride
    };
    let render_flist_select = u64::from(input.pools.operand.operand_bank);
    let record_index = (tvb_spec.gpu_scene_slots_va - TVB_CONTEXT_BASE)
        + 1
        + (scene_slot as u64) * tvb_spec.scene_slot_stride;

    let slot_base = input.slot.base_va;
    let ta_desc_va = slot_base + SLOT_TA_DESC_OFFSET;
    let ta_prelude_va = slot_base + SLOT_TA_PRELUDE_OFFSET;
    let ta_end_va = slot_base + SLOT_TA_END_ITEM_OFFSET;
    let fr_desc_va = slot_base + SLOT_FR_DESC_OFFSET;
    let fr_prelude_va = slot_base + SLOT_FR_PRELUDE_OFFSET;
    let fr_end_va = slot_base + SLOT_FR_END_ITEM_OFFSET;
    let ta_driver_stamp_va = slot_base + SLOT_TA_STAMP_OFFSET;
    let fr_driver_stamp_va = slot_base + SLOT_FR_STAMP_OFFSET;
    let ta_ts_start_va = slot_base + SLOT_TA_TS_START_OFFSET;
    let ta_ts_end_va = if prof.render_ta_ts_end_separate {
        slot_base + SLOT_TA_TS_END_OFFSET
    } else {
        0
    };
    let fr_ts_start_va = slot_base + SLOT_FR_TS_START_OFFSET;
    let fr_ts_end_va = slot_base + SLOT_FR_TS_END_OFFSET;
    let (ta_user_ts, fr_user_ts) = if prof.render_fw_user_timestamps {
        (
            slot_base + SLOT_TA_USER_TS_OFFSET,
            slot_base + SLOT_FR_USER_TS_OFFSET,
        )
    } else {
        (0, 0)
    };
    let event_counter_va = slot_base + SLOT_EVENT_COUNTER_OFFSET;

    let (event_control_va, ta_status_low_va, fr_status_low_va, ta_shared_tail_va, fr_shared_tail_va) =
        if let Some(pidx) = pool_a_idx {
            let ec_va = tvb_pool_a_va + ((pidx + 1) as u64) * 0x100;
            let status_off = u64::from(tvb_ordinal & 0xff) * 0x40;
            (
                ec_va,
                scratch.ta_status_va + status_off,
                scratch.fr_status_va + status_off,
                tvb_ta_status_fw_va + status_off,
                tvb_fr_status_fw_va + status_off,
            )
        } else {
            let status_off = u64::from(tvb_ordinal & 0x3f) * 0x40;
            (
                slot_base + SLOT_EVENT_CTRL_OFFSET,
                scratch.ta_status_va + status_off,
                scratch.fr_status_va + status_off,
                slot_base + SLOT_TA_TAIL_OFFSET,
                slot_base + SLOT_FR_TAIL_OFFSET,
            )
        };

    let render_node = ordinal + ordinal / 2;
    let (ta_gate, fr_gate, ta_lifecycle, fr_lifecycle, work_stamp) = match prof.framing {
        ScheduledFraming::DirectWithEventSignal => {
            let ws = (u64::from(input.asid) << 8) | u64::from(render_node & 0xff);
            if is_first_opening {
                (
                    0xe9_0040_0020u64,
                    0xed_0040_0020u64,
                    0xc4_0100_00e8u64,
                    0xc4_0100_00e7u64,
                    ws,
                )
            } else {
                (0xfe_0040_0020u64, 0x146_0040_0020u64, 0u64, 0u64, ws)
            }
        }
        ScheduledFraming::WrappedWithEndMarker => {
            let asid_bits = u64::from(input.asid) << 24;
            let ta_lc =
                ((0xbc_0100_00e1u64 + u64::from(ordinal) * 2) & !(0xffu64 << 24)) | asid_bits;
            let fr_lc =
                ((0xbc_0100_00e0u64 + u64::from(ordinal) * 2) & !(0xffu64 << 24)) | asid_bits;
            let ws = (u64::from(input.asid) << 8) | u64::from(ordinal & 0xff);
            (0x7f_0040_0020u64, 0xa0_0040_0020u64, ta_lc, fr_lc, ws)
        }
    };

    let process_empty_tiles =
        (cmd.flags & uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_PROCESS_EMPTY_TILES) != 0;
    let fragment_stores =
        (cmd.flags & uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_FRAGMENT_STORES) != 0;
    let dbias_is_int = if (cmd.flags
        & uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_DBIAS_IS_INT)
        != 0
    {
        1u64 << 18
    } else {
        0u64
    };
    let tile_config = 0x280u64
        | u64::from(geom.layers > 1)
        | if process_empty_tiles { 0x1_0000 } else { 0 };
    let _ = input.fragment_attachment_count;
    let few_primitives =
        u64::from((cmd.flags & uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_FEW_PRIMITIVES) != 0);
    let aux_fb_flags = 0xc000u64 | dbias_is_int | few_primitives;
    let tiling_control = if (cmd.flags
        & uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NO_VERTEX_CLUSTERING)
        != 0
    {
        0u64
    } else {
        1u64
    };

    // 2. Build TA and FR (+ 3 partial-render) hardware register programs via chip's ScheduledCodec.
    let ta_prog = (prof.codec.build_tiling_program)(&TilingProgramParams {
            geom,
            tilemap_va: scratch.tilemap_va,
            tpc_va: scratch.tpc_va,
            heapmeta_va: scratch.heapmeta_va,
            layermeta_va: scratch.layermeta_va,
            deflake_1_va: scratch.deflake_1_va,
            deflake_2_va: scratch.deflake_2_va,
            deflake_3_va: scratch.deflake_3_va,
            vdm_ctrl_stream_va: cmd.vdm_ctrl_stream_base,
            ppp_ctrl: cmd.ppp_ctrl,
            ppp_multisamplectl: cmd.ppp_multisamplectl,
            usc_exec_base: input.usc_exec_base,
            helper_binary_va: if cmd.vertex_helper.binary == 0 {
                0
            } else {
                input.usc_exec_base + u64::from(cmd.vertex_helper.binary)
            },
            helper_data_va: cmd.vertex_helper.data,
            helper_config: u64::from(cmd.vertex_helper.cfg),
            pb_slot,
            cycle,
            record_index,
            ta_gate,
            ta_lifecycle,
            work_stamp,
            completion_control: render_flist_select,
            ta_status_va: ta_status_low_va,
            tiling_control,
            few_primitives: few_primitives != 0,
            tilemap_c1_va: scratch.tilemap_c1_va,
            cluster_buf_va: scratch.cluster_buf_va,
            cluster_layermeta_va: scratch.cluster_layermeta_va,
            mesh_payload_va: input.mesh_payload_va,
        },
    )
    .map_err(|_| EINVAL)?;

    let expand_usc = |off: u32| -> u64 {
        if off == 0 {
            0
        } else {
            input.usc_exec_base + u64::from(off)
        }
    };
    let fr_prog_params = FragmentProgramParams {
        geom,
        store_pipeline_bind: u64::from(cmd.eot.rsrc_spec),
        store_pipeline: expand_usc(cmd.eot.usc),
        load_pipeline_bind: if cmd.bg.usc == 0 {
            0
        } else {
            0xffff_8000_0000_0000u64 | u64::from(cmd.bg.rsrc_spec)
        },
        load_pipeline: expand_usc(cmd.bg.usc),
        partial_store_pipeline_bind: u64::from(cmd.partial_eot.rsrc_spec),
        partial_store_pipeline: expand_usc(cmd.partial_eot.usc),
        partial_load_pipeline_bind: if cmd.partial_bg.usc == 0 {
            0
        } else {
            0xffff_8000_0000_0000u64 | u64::from(cmd.partial_bg.rsrc_spec)
        },
        partial_load_pipeline: expand_usc(cmd.partial_bg.usc),
        merge_upper_x: cmd.isp_merge_upper_x,
        merge_upper_y: cmd.isp_merge_upper_y,
        ppp_multisamplectl: cmd.ppp_multisamplectl,
        heapmeta_va: scratch.heapmeta_va,
        layermeta_va: scratch.layermeta_va,
        tilemap_va: scratch.tilemap_va,
        aux_fb_va: scratch.aux_fb_va,
        aux_fb_flags,
        tile_config,
        isp_scissor_base: cmd.isp_scissor_base,
        isp_dbias_base: cmd.isp_dbias_base,
        isp_oclqry_base: cmd.isp_oclqry_base,
        isp_zls_pixels: cmd.isp_zls_pixels,
        isp_bgobjdepth: cmd.isp_bgobjdepth,
        isp_bgobjvals: cmd.isp_bgobjvals,
        zls_ctrl: cmd.zls_ctrl,
        depth: ZlsBufferParams {
            base: cmd.depth.base,
            comp_base: cmd.depth.comp_base,
            stride: cmd.depth.stride,
            comp_stride: cmd.depth.comp_stride,
        },
        stencil: ZlsBufferParams {
            base: cmd.stencil.base,
            comp_base: cmd.stencil.comp_base,
            stride: cmd.stencil.stride,
            comp_stride: cmd.stencil.comp_stride,
        },
        usc_exec_base: input.usc_exec_base,
        helper_binary_va: expand_usc(cmd.fragment_helper.binary),
        helper_data_va: cmd.fragment_helper.data,
        helper_config: u64::from(cmd.fragment_helper.cfg),
        pb_slot,
        cycle,
        fr_gate,
        fr_lifecycle,
        work_stamp,
        completion_control: render_flist_select,
        fr_status_va: fr_status_low_va,
    };
    let fr_progs = (prof.codec.build_fragment_programs)(&fr_prog_params);

    // 3. Encode TilingDescriptor (`0x9c0`) and FragmentDescriptor (`0x2240`) via chip's ScheduledCodec.
    let deflake_1_off = compact_offset(scratch.deflake_1_va).map_err(|_| EINVAL)? as u32;
    let uuid_ord = match prof.framing {
        ScheduledFraming::DirectWithEventSignal => ordinal,
        ScheduledFraming::WrappedWithEndMarker => global_ordinal,
    };
    let ta_uuid = ((0x0100_00e1u32.wrapping_add(uuid_ord.wrapping_mul(2))) & 0x00ff_ffff)
        | (u32::from(input.asid) << 24);
    let fr_uuid = ((0x0100_00e0u32.wrapping_add(uuid_ord.wrapping_mul(2))) & 0x00ff_ffff)
        | (u32::from(input.asid) << 24);
    let ta_support_aux = match prof.framing {
        ScheduledFraming::DirectWithEventSignal => {
            if is_first_opening {
                0x91d0_0001u64
            } else {
                1u64
            }
        }
        ScheduledFraming::WrappedWithEndMarker => 0x0000_0003_0580_0001u64,
    };

    (prof.codec.encode_tiling_descriptor)(
        &mut input.storage.ta_stage,
        &TilingDescriptorParams {
            counter: u64::from(ordinal) * 2 + 1,
            asid: u32::from(input.asid),
            event_control_va,
            pb_slot,
            manager_va,
            scene_va,
            empty_scene_va,
            work_index: render_node,
            descriptor_alias_va: input.slot.ta_desc_alias_va,
            tpc_va: scratch.tpc_va,
            tpc_size: scratch.tpc_size_reg,
            fragment_event_grid: u32::from(input.fr_grid),
            stamp,
            item_milestone: ordinal,
            deflake_1_off,
            ta_lifecycle,
            sampler_array_va: cmd.sampler_heap,
            sampler_count: u32::from(cmd.sampler_count),
            request_growth: true,
            vertex_store_flag: input.mesh_payload_va.is_some(),
            driver_stamp_va: ta_driver_stamp_va,
            firmware_stamp_va: input.storage.ta_queue_va + QUEUE_FIRMWARE_STAMP_OFFSET,
            event_grid: u32::from(input.ta_grid),
            uuid: ta_uuid,
            ts_start_va: ta_ts_start_va,
            ts_end_va: ta_ts_end_va,
            user_ts_start_va: ta_user_ts,
            user_ts_end_va: if ta_user_ts != 0 { ta_user_ts + 8 } else { 0 },
            support_va,
            support_aux: ta_support_aux,
            shared_tail_va: ta_shared_tail_va,
        },
        &ta_prog,
    )
    .map_err(|_| EINVAL)?;

    let fr_work_index = match prof.framing {
        ScheduledFraming::DirectWithEventSignal => ordinal + 1,
        ScheduledFraming::WrappedWithEndMarker => (ordinal + 1) & 0xff,
    };
    (prof.codec.encode_fragment_descriptor)(
        &mut input.storage.fr_stage,
        &FragmentDescriptorParams {
            prog: fr_prog_params,
            counter: u64::from(ordinal) * 2,
            asid: u32::from(input.asid),
            event_control_va,
            manager_va,
            scene_va,
            empty_scene_va,
            work_index: fr_work_index,
            descriptor_alias_va: input.slot.fr_desc_alias_va,
            sample_size_b: u32::from(cmd.sample_size_B),
            process_empty_tiles,
            fragment_store_flag: fragment_stores,
            sampler_array_va: cmd.sampler_heap,
            sampler_count: u32::from(cmd.sampler_count),
            driver_stamp_va: fr_driver_stamp_va,
            firmware_stamp_va: input.storage.fr_queue_va + QUEUE_FIRMWARE_STAMP_OFFSET,
            stamp,
            event_grid: u32::from(input.fr_grid),
            item_milestone: ordinal,
            uuid: fr_uuid,
            descriptor_ordinal: ordinal,
            ts_start_va: fr_ts_start_va,
            ts_end_va: fr_ts_end_va,
            user_ts_start_va: fr_user_ts,
            user_ts_end_va: if fr_user_ts != 0 { fr_user_ts + 8 } else { 0 },
            support_va,
            shared_tail_va: fr_shared_tail_va,
            is_first_opening,
        },
        &fr_progs,
    )
    .map_err(|_| EINVAL)?;

    // 4. Prepare per-submission stamps, timestamps, event control, and Pool A/B state.
    fw.write_fw_u64(ta_ts_start_va, 0)?;
    fw.write_fw_u64(slot_base + SLOT_TA_TS_END_OFFSET, 0)?;
    fw.write_fw_u64(fr_ts_start_va, 0)?;
    fw.write_fw_u64(fr_ts_end_va, 0)?;


    if let Some(pidx) = pool_a_idx {
        let pool_a_slot_va = tvb_pool_a_slots_va + 4 + (pidx as u64) * 4;
        let pool_a_reused = fw.fw_ref::<EventControl>(event_control_va)?.pool_a_reused.get() != 0;
        let pool_a_cur = fw.read_fw_u32(pool_a_slot_va)?;
        let phase_base = if pool_a_reused { pool_a_cur } else { 0 };

        let evt: &mut EventControl = fw.fw_mut(event_control_va)?;
        evt.render_node = render_node.into();
        evt.enable = layout::COMPUTE_SCHEDULER_ENABLE.into();
        fw.fw_mut::<SceneRecord>(scene_va)?.active = 1u32.into();
        fw.fw_mut::<TvbBlockControl>(tvb_block_control_va)?.enable = 1u32.into();
        fw.write_fw_u32(pool_a_slot_va, phase_base)?;

        fw.write_fw_bytes(fr_desc_va, &input.storage.fr_stage)?;
        fw.write_fw_u32(pool_a_slot_va, phase_base.wrapping_add(1))?;
        fw.write_fw_u32(aux_va, aux_ordinal.wrapping_mul(2).wrapping_add(1))?;
        fw.write_fw_bytes(fr_shared_tail_va, &[0u8; 0x40])?;
        fw.write_fw_u32(tvb_counter_va, tvb_ordinal.wrapping_add(1))?;

        fw.write_fw_bytes(ta_desc_va, &input.storage.ta_stage)?;
        fw.write_fw_u32(pool_a_slot_va, phase_base.wrapping_add(2))?;
        fw.write_fw_u32(aux_va, aux_ordinal.wrapping_mul(2).wrapping_add(2))?;
        fw.write_fw_bytes(ta_shared_tail_va, &[0u8; 0x40])?;

        fw.write_fw_u32(ta_driver_stamp_va, prev_stamp)?;
        fw.write_fw_u32(fr_driver_stamp_va, prev_stamp)?;
        // Never transiently clobber `manager_va + 0x0c` (`pb_slot`) with u32::MAX
        // while concurrent renders may be executing on this ParameterManager.
        fw.write_fw_u32(manager_va, tvb_ordinal)?;
    } else {
        fw.write_fw_bytes(ta_desc_va, &input.storage.ta_stage)?;
        fw.write_fw_bytes(fr_desc_va, &input.storage.fr_stage)?;
        let evt: &mut EventControl = fw.fw_mut(event_control_va)?;
        *evt = EventControl::default();
        evt.counter = FwPtr::from_va(event_counter_va);
        evt.enable = layout::COMPUTE_SCHEDULER_ENABLE.into();
        fw.write_fw_u32(event_counter_va, 2)?;
        fw.write_fw_u32(aux_va, aux_ordinal.wrapping_add(1).wrapping_mul(2))?;
        fw.write_fw_u32(ta_driver_stamp_va, prev_stamp)?;
        fw.write_fw_u32(fr_driver_stamp_va, prev_stamp)?;
    }

    // 5. Encode TA and FR WorkWrappers + EndMarkers / EventSignalItems.
    let (
        wrap_item_idx,
        wrap_support_id,
        wrap_sched_id,
        wrap_tag_5e,
        wrap_item_id,
        wrap_ta_uuid,
        wrap_fr_uuid,
        wrap_first_on_queue,
        wrap_tag_52_62,
        wrap_lifecycle_id,
    ) = match prof.framing {
        ScheduledFraming::DirectWithEventSignal => (
            (ordinal & 0xff) as u16,
            input.asid,
            if is_first_opening { 2u16 } else { 0u16 },
            if is_first_opening { 2u16 } else { input.asid },
            ordinal & 0xff,
            (ta_uuid & 0xffff) as u16,
            (fr_uuid & 0xffff) as u16,
            input.first_on_queue,
            u16::from(ordinal == 0),
            (ordinal & 0xffff) as u16,
        ),
        ScheduledFraming::WrappedWithEndMarker => {
            if matches!(
                prof.compute_wrapper_mode,
                crate::hw::ComputeWrapperMode::WrappedG17Priority
            ) {
                (
                    0u16,
                    0u16,
                    2u16,
                    3u16.saturating_sub(input.priority as u16),
                    ordinal,
                    0x300u16.wrapping_add(u16::from(input.ta_grid)),
                    0x300u16.wrapping_add(u16::from(input.fr_grid)),
                    input.first_on_queue,
                    1u16,
                    input.asid.checked_sub(1).ok_or(EINVAL)?,
                )
            } else {
                (
                    0u16,
                    input.asid.checked_sub(1).ok_or(EINVAL)?,
                    input.priority as u16,
                    input.priority as u16,
                    ordinal,
                    0x300u16.wrapping_add(u16::from(input.ta_grid)),
                    0x300u16.wrapping_add(u16::from(input.fr_grid)),
                    input.first_on_queue,
                    u16::from(input.first_on_queue),
                    (global_ordinal & 0xffff) as u16,
                )
            }
        }
    };
    let wrap_ordinal = if matches!(
        prof.compute_wrapper_mode,
        crate::hw::ComputeWrapperMode::WrappedG17Priority
    ) {
        (ordinal.wrapping_add(1) & 0xffff) as u16
    } else {
        (ordinal & 0xffff) as u16
    };

    let ta_wrapper = WorkWrapper::for_render(&RenderWrapperParams {
        common: WorkWrapperParams {
            scratch_low_va: input.storage.ta_scratch_low_va,
            scratch_high_va: input.storage.ta_scratch_high_va,
            support_va,
            queue_control_va: input.storage.context_va,
            event_grid: u16::from(input.ta_grid),
            item_index: wrap_item_idx,
            ordinal: wrap_ordinal,
            asid: input.asid,
            support_id: wrap_support_id,
            uuid: wrap_ta_uuid,
            scheduler_id: wrap_sched_id,
            scheduler_hint: prof.render_scheduler_hint,
            first_on_queue: wrap_first_on_queue,
            sched_tag_52: wrap_tag_52_62,
            sched_tag_5e: wrap_tag_5e,
            sched_tag_62: wrap_tag_52_62,
        },
        stage: Stage::Tiling,
        buffer_manager_va: manager_va,
        lifecycle_id: wrap_lifecycle_id,
        namespace_id: pb_slot as u16,
        item_id: wrap_item_id,
        item_control: if matches!(
            prof.compute_wrapper_mode,
            crate::hw::ComputeWrapperMode::WrappedG17Priority
        ) {
            0
        } else {
            ((ordinal & 0xff) as u16) << 8
        },
    })
    .map_err(|_| EINVAL)?;

    let fr_wrapper = WorkWrapper::for_render(&RenderWrapperParams {
        common: WorkWrapperParams {
            scratch_low_va: input.storage.fr_scratch_low_va,
            scratch_high_va: input.storage.fr_scratch_high_va,
            support_va,
            queue_control_va: input.storage.context_va,
            event_grid: u16::from(input.fr_grid),
            item_index: wrap_item_idx,
            ordinal: wrap_ordinal,
            asid: input.asid,
            support_id: wrap_support_id,
            uuid: wrap_fr_uuid,
            scheduler_id: wrap_sched_id,
            scheduler_hint: prof.render_scheduler_hint,
            first_on_queue: wrap_first_on_queue,
            sched_tag_52: wrap_tag_52_62,
            sched_tag_5e: wrap_tag_5e,
            sched_tag_62: wrap_tag_52_62,
        },
        stage: Stage::Fragment,
        buffer_manager_va: 0,
        lifecycle_id: 0,
        namespace_id: 0,
        item_id: wrap_item_id,
        item_control: if matches!(
            prof.compute_wrapper_mode,
            crate::hw::ComputeWrapperMode::WrappedG17Priority
        ) {
            0
        } else {
            ((ordinal & 0xff) as u16) << 8
        },
    })
    .map_err(|_| EINVAL)?;

    fw.write_fw_bytes(ta_prelude_va, ta_wrapper.as_bytes())?;
    fw.write_fw_bytes(fr_prelude_va, fr_wrapper.as_bytes())?;

    match prof.framing {
        ScheduledFraming::DirectWithEventSignal => {
            let counter_low = if is_first_opening { 2u8 } else { 0u8 };
            let ta_evt = EventSignalItem::new(
                ordinal + 1,
                u16::from(input.ta_grid),
                Stage::Tiling,
                counter_low,
            )
            .map_err(|_| EINVAL)?;
            let fr_evt = EventSignalItem::new(
                ordinal + 1,
                u16::from(input.fr_grid),
                Stage::Fragment,
                counter_low,
            )
            .map_err(|_| EINVAL)?;
            fw.write_fw_bytes(ta_end_va, ta_evt.as_bytes())?;
            fw.write_fw_bytes(fr_end_va, fr_evt.as_bytes())?;
            const TAIL_ZERO_LEN: usize = 0x400 - EventSignalItem::SIZE;
            static ZEROS: [u8; TAIL_ZERO_LEN] = [0u8; TAIL_ZERO_LEN];
            fw.write_fw_bytes(ta_end_va + EventSignalItem::SIZE as u64, &ZEROS)?;
            fw.write_fw_bytes(fr_end_va + EventSignalItem::SIZE as u64, &ZEROS)?;
        }
        ScheduledFraming::WrappedWithEndMarker => {
            let ta_end = EndMarker::new(u16::from(input.ta_grid), ordinal).map_err(|_| EINVAL)?;
            let fr_end = EndMarker::new(u16::from(input.fr_grid), ordinal).map_err(|_| EINVAL)?;
            fw.write_fw_bytes(ta_end_va, ta_end.as_bytes())?;
            fw.write_fw_bytes(fr_end_va, fr_end.as_bytes())?;
        }
    }

    // 6. Write TA and FR 512-byte WorkRecords into their circular scratch arrays.
    let rec_slot_off = u64::from((ordinal + 1) & 255) * (layout::WORK_RECORD_SIZE as u64);
    let ta_rec_va = input.storage.ta_scratch_high_va + rec_slot_off;
    let fr_rec_va = input.storage.fr_scratch_high_va + rec_slot_off;

    let ta_reg_count = (ta_prog.as_slice().len() - 2) as u16;
    let fr_primary_count = (fr_progs.primary().len() as u16) - prof.render_fr_primary_trim;

    let ta_rec = (prof.codec.encode_render_work_record)(
        &RenderRecordParams {
            descriptor_va: ta_desc_va,
            queue_va: input.storage.ta_queue_va,
            event_grid: input.ta_grid,
            item_milestone: ordinal,
            stage: Stage::Tiling,
            timeout: prof.render_timeout_word,
            ready: prof.render_work_record_ready,
            register_arrays: &[(0x0060, ta_reg_count)],
            extra_wait: None,
        },
        pb_slot as u16,
        input.ta_extra_deps,
    )
    .map_err(|_| EINVAL)?;

    let fr_rec = (prof.codec.encode_render_work_record)(
        &RenderRecordParams {
            descriptor_va: fr_desc_va,
            queue_va: input.storage.fr_queue_va,
            event_grid: input.fr_grid,
            item_milestone: ordinal,
            stage: Stage::Fragment,
            timeout: prof.render_timeout_word,
            ready: prof.render_work_record_ready,
            register_arrays: &[
                (0x00a0, fr_primary_count),
                (0x07c0, fr_progs.partial_store().len() as u16),
                (0x0ee0, fr_progs.partial_resume().len() as u16),
                (0x1600, fr_progs.partial_load().len() as u16),
            ],
            extra_wait: None,
        },
        pb_slot as u16,
        input.fr_extra_deps,
    )
    .map_err(|_| EINVAL)?;

    write_work_record_with_wrap(
        fw,
        ta_rec_va,
        &ta_rec,
        input.wrap_reuse,
        false,
        prof.framing,
        prof.merge_work_record_on_wrap_reuse,
    )?;
    write_work_record_with_wrap(
        fw,
        fr_rec_va,
        &fr_rec,
        input.wrap_reuse,
        true,
        prof.framing,
        prof.merge_work_record_on_wrap_reuse,
    )?;

    // 7. Push inner ring pointers for FR and TA.
    let cap = layout::INNER_RING_CAPACITY;
    let (fr_items, fr_count): ([u64; 3], u32) = match prof.framing {
        ScheduledFraming::DirectWithEventSignal => ([fr_desc_va, fr_prelude_va, fr_end_va], 3),
        ScheduledFraming::WrappedWithEndMarker => ([fr_prelude_va, fr_end_va, 0], 2),
    };
    let (ta_items, ta_count): ([u64; 3], u32) = match prof.framing {
        ScheduledFraming::DirectWithEventSignal => ([ta_desc_va, ta_prelude_va, ta_end_va], 3),
        ScheduledFraming::WrappedWithEndMarker => ([ta_prelude_va, ta_end_va, 0], 2),
    };

    for i in 0..fr_count {
        let idx = (input.fr_inner_write + i) % cap;
        fw.write_fw_u64(
            input.storage.fr_ring_va + u64::from(idx) * 8,
            fr_items[i as usize],
        )?;
    }
    for i in 0..ta_count {
        let idx = (input.ta_inner_write + i) % cap;
        fw.write_fw_u64(
            input.storage.ta_ring_va + u64::from(idx) * 8,
            ta_items[i as usize],
        )?;
    }
    let new_fr_inner_write = (input.fr_inner_write + fr_count) % cap;
    let new_ta_inner_write = (input.ta_inner_write + ta_count) % cap;

    // 8. Kick hardware: FR BEFORE TA.
    // Ensure all descriptor, wrapper, end-marker, WorkRecord, and inner-ring
    // writes are globally visible before arming/starting SKSM via MMIO.
    dsb_sy();
    if let ScheduledKickMode::SksmAndDoorbell(ref sksm) = prof.kick_mode {
        sksm_kick_render(
            sgx_io,
            sksm,
            u32::from(input.fr_grid),
            input.storage.fr_scratch_low_va,
            u32::from(input.ta_grid),
            input.storage.ta_scratch_low_va,
            input.sksm_bound,
        )?;
    }

    fw.write_fw_u32(
        input.storage.fr_pointers_va + POINTER_WRITE_OFFSET,
        new_fr_inner_write,
    )?;
    fw.write_fw_u32(
        input.storage.ta_pointers_va + POINTER_WRITE_OFFSET,
        new_ta_inner_write,
    )?;
    dsb_sy();

    let fr_outer = OuterRingSlot::new(
        0,
        input.storage.fr_queue_va,
        new_fr_inner_write as u16,
        input.fr_grid,
        input.first_on_queue,
        Stage::Fragment,
    );
    let ta_outer = OuterRingSlot::new(
        0,
        input.storage.ta_queue_va,
        new_ta_inner_write as u16,
        input.ta_grid,
        input.first_on_queue,
        Stage::Tiling,
    );

    if prof.drain_control_before_render {
        fw.wait_control_drained()?;
    }
    let fr_outer_total = fw.push_work_tx(input.fr_channel_idx, &fr_outer)?;
    let ta_outer_total = fw.push_work_tx(input.ta_channel_idx, &ta_outer)?;
    dsb_sy();

    match prof.kick_mode {
        ScheduledKickMode::PlainDoorbell => {
            fw.ring_work_doorbell(input.priority, Stage::Tiling)?;
        }
        ScheduledKickMode::SksmAndDoorbell(ref sksm) => {
            fw.ring_work_doorbell(input.priority, Stage::Fragment)?;
            fw.ring_work_doorbell(input.priority, Stage::Tiling)?;
            if sksm.send_control_kick {
                fw.send_rtkit(
                    0,
                    RtkitEndpoint::Doorbell as u8,
                    chip.doorbells.control_kick_msg,
                )?;
            }
        }
    }

    let event_counter_va = event_control_va + 0x0c;
    let flight = RenderFlight {
        lane_idx: input.lane_idx,
        slot_idx: input.slot_idx,
        ta_channel_idx: input.ta_channel_idx,
        fr_channel_idx: input.fr_channel_idx,
        ta_pointers_va: input.storage.ta_pointers_va,
        fr_pointers_va: input.storage.fr_pointers_va,
        ta_driver_stamp_va,
        fr_driver_stamp_va,
        event_counter_va,
        target_stamp: stamp,
        ta_status_fw_va: ta_shared_tail_va,
        fr_status_fw_va: fr_shared_tail_va,
        ta_ts_start_va,
        ta_ts_end_va,
        fr_ts_start_va,
        fr_ts_end_va,
        ptr_ta_done: fw.cache_fw_u32(input.storage.ta_pointers_va + POINTER_DONE_OFFSET),
        ptr_ta_read: fw.cache_fw_u32(input.storage.ta_pointers_va + POINTER_READ_OFFSET),
        ptr_fr_done: fw.cache_fw_u32(input.storage.fr_pointers_va + POINTER_DONE_OFFSET),
        ptr_fr_read: fw.cache_fw_u32(input.storage.fr_pointers_va + POINTER_READ_OFFSET),
        ptr_ta_driver_stamp: fw.cache_fw_u32(ta_driver_stamp_va),
        ptr_fr_driver_stamp: fw.cache_fw_u32(fr_driver_stamp_va),
        ptr_event_counter: fw.cache_fw_u32(event_counter_va),
        ptr_ta_status: fw.cache_fw_bytes(ta_shared_tail_va, 0x40),
        ptr_fr_status: fw.cache_fw_bytes(fr_shared_tail_va, 0x40),
        ptr_ta_ts_start: fw.cache_fw_u64(ta_ts_start_va),
        ptr_ta_ts_end: fw.cache_fw_u64(ta_ts_end_va),
        ptr_fr_ts_start: fw.cache_fw_u64(fr_ts_start_va),
        ptr_fr_ts_end: fw.cache_fw_u64(fr_ts_end_va),
        ta_inner_target_head: new_ta_inner_write,
        fr_inner_target_head: new_fr_inner_write,
        ta_outer_target_total: ta_outer_total,
        fr_outer_target_total: fr_outer_total,
        completion_mode: prof.completion_mode,
        is_first_opening,
        global_ordinal,
        user_ts_vtx_start: input.user_ts_vtx_start.clone(),
        user_ts_vtx_end: input.user_ts_vtx_end.clone(),
        user_ts_frag_start: input.user_ts_frag_start.clone(),
        user_ts_frag_end: input.user_ts_frag_end.clone(),
        completed: false,
        quiescent: false,
        near_complete: false,
        oom_reported: false,
        scratch_ring_va: scratch.ring_va,
        scratch_slot_idx: scratch.slot_idx,
        tvb_scene_idx: Some(scene_idx as u8),
        tvb_pool_a_idx: pool_a_idx.map(|i| i as u8),
        mesh_payload_slot: input.mesh_payload_slot,
        event_grid_ta: input.ta_grid,
        event_grid_fr: input.fr_grid,
    };

    Ok(RenderKickResult {
        flight,
        new_ta_inner_write,
        new_fr_inner_write,
    })
}

fn status_record_nonzero(
    fw: &FirmwareSession,
    ptr: crate::mem::CachedFwPtr,
    va: u64,
) -> Result<bool> {
    let mut raw = [0u8; 0x40];
    fw.read_cached_bytes(ptr, va, &mut raw)?;
    Ok(raw.iter().any(|&b| b != 0))
}

/// Poll one [`RenderFlight`] assuming the caller already drained RX once for
/// this wakeup pass and routed any `TvbGrowth`/`TvbOutOfMemory` reports.
pub(crate) fn poll_render_flight_no_rx(
    fw: &mut FirmwareSession,
    flight: &mut RenderFlight,
) -> Result<bool> {
    if flight.quiescent {
        return Ok(true);
    }
    if fw.has_crashed() {
        return Err(EIO);
    }

    let ta_done =
        fw.read_cached_u32(flight.ptr_ta_done, flight.ta_pointers_va + POINTER_DONE_OFFSET)?;
    let ta_read =
        fw.read_cached_u32(flight.ptr_ta_read, flight.ta_pointers_va + POINTER_READ_OFFSET)?;
    let fr_done =
        fw.read_cached_u32(flight.ptr_fr_done, flight.fr_pointers_va + POINTER_DONE_OFFSET)?;
    let fr_read =
        fw.read_cached_u32(flight.ptr_fr_read, flight.fr_pointers_va + POINTER_READ_OFFSET)?;
    let (ta_outer_read_total, ta_outer_done_total) = fw.work_tx_totals(flight.ta_channel_idx)?;
    let (fr_outer_read_total, fr_outer_done_total) = fw.work_tx_totals(flight.fr_channel_idx)?;

    let ta_inner_done = ring_reached(
        ta_done,
        flight.ta_inner_target_head,
        layout::INNER_RING_CAPACITY,
    );
    let ta_inner_read = ring_reached(
        ta_read,
        flight.ta_inner_target_head,
        layout::INNER_RING_CAPACITY,
    );
    let fr_inner_done = ring_reached(
        fr_done,
        flight.fr_inner_target_head,
        layout::INNER_RING_CAPACITY,
    );
    let fr_inner_read = ring_reached(
        fr_read,
        flight.fr_inner_target_head,
        layout::INNER_RING_CAPACITY,
    );
    let ta_outer_done = ta_outer_done_total >= flight.ta_outer_target_total;
    let ta_outer_read = ta_outer_read_total >= flight.ta_outer_target_total;
    let fr_outer_done = fr_outer_done_total >= flight.fr_outer_target_total;
    let fr_outer_read = fr_outer_read_total >= flight.fr_outer_target_total;

    flight.near_complete = matches!(
        flight.completion_mode,
        ScheduledCompletionMode::DirectRingAndStatus
            | ScheduledCompletionMode::DirectRingAndTimestampEcho
    ) && fr_inner_done;

    if !flight.completed {
        let done_now = match flight.completion_mode {
            ScheduledCompletionMode::DirectRingAndStatus => {
                let ta_drv =
                    fw.read_cached_u32(flight.ptr_ta_driver_stamp, flight.ta_driver_stamp_va)?;
                let fr_drv =
                    fw.read_cached_u32(flight.ptr_fr_driver_stamp, flight.fr_driver_stamp_va)?;
                ta_inner_done
                    && fr_inner_done
                    && ta_outer_done
                    && ta_outer_read
                    && fr_outer_done
                    && fr_outer_read
                    && (flight.oom_reported
                        || (stamp_reached(ta_drv, flight.target_stamp)
                            && stamp_reached(fr_drv, flight.target_stamp)
                            && status_record_nonzero(fw, flight.ptr_ta_status, flight.ta_status_fw_va)?
                            && status_record_nonzero(
                                fw,
                                flight.ptr_fr_status,
                                flight.fr_status_fw_va,
                            )?))
            }
            ScheduledCompletionMode::DirectRingAndTimestampEcho => {
                let ta_drv =
                    fw.read_cached_u32(flight.ptr_ta_driver_stamp, flight.ta_driver_stamp_va)?;
                let fr_drv =
                    fw.read_cached_u32(flight.ptr_fr_driver_stamp, flight.fr_driver_stamp_va)?;
                let ta_ts_start =
                    fw.read_cached_u64(flight.ptr_ta_ts_start, flight.ta_ts_start_va)?;
                let fr_ts_start =
                    fw.read_cached_u64(flight.ptr_fr_ts_start, flight.fr_ts_start_va)?;
                let fr_ts_end =
                    fw.read_cached_u64(flight.ptr_fr_ts_end, flight.fr_ts_end_va)?;
                let ta_done_ok = ta_ts_start != 0
                    || status_record_nonzero(fw, flight.ptr_ta_status, flight.ta_status_fw_va)?;
                let fr_done_ok = (fr_ts_start != 0 && fr_ts_start <= fr_ts_end)
                    || status_record_nonzero(fw, flight.ptr_fr_status, flight.fr_status_fw_va)?;
                ta_inner_done
                    && fr_inner_done
                    && ta_outer_done
                    && ta_outer_read
                    && fr_outer_done
                    && fr_outer_read
                    && (flight.oom_reported
                        || (stamp_reached(ta_drv, flight.target_stamp)
                            && stamp_reached(fr_drv, flight.target_stamp)
                            && ta_done_ok
                            && fr_done_ok))
            }
            ScheduledCompletionMode::DriverStampAndPhase => {
                if flight.oom_reported {
                    ta_inner_done
                        && fr_inner_done
                        && ta_outer_done
                        && ta_outer_read
                        && fr_outer_done
                        && fr_outer_read
                } else {
                    let ta_drv = fw
                        .read_cached_u32(flight.ptr_ta_driver_stamp, flight.ta_driver_stamp_va)?;
                    let fr_drv = fw
                        .read_cached_u32(flight.ptr_fr_driver_stamp, flight.fr_driver_stamp_va)?;
                    let ev_cnt =
                        fw.read_cached_u32(flight.ptr_event_counter, flight.event_counter_va)?;
                    stamp_reached(ta_drv, flight.target_stamp)
                        && stamp_reached(fr_drv, flight.target_stamp)
                        && stamp_reached(ev_cnt, 2)
                }
            }
        };

        if done_now {
            flight.completed = true;
            let ta_start = fw.read_cached_u64(flight.ptr_ta_ts_start, flight.ta_ts_start_va)?;
            let ta_end = if flight.ta_ts_end_va != 0 {
                fw.read_cached_u64(flight.ptr_ta_ts_end, flight.ta_ts_end_va)?
            } else {
                ta_start
            };
            let fr_start = fw.read_cached_u64(flight.ptr_fr_ts_start, flight.fr_ts_start_va)?;
            let fr_end = fw.read_cached_u64(flight.ptr_fr_ts_end, flight.fr_ts_end_va)?;

            if let Some(ref ts) = flight.user_ts_vtx_start {
                ts.write_u64(ComputeFlight::resolve_user_timestamp_ns(ta_start))?;
            }
            if let Some(ref ts) = flight.user_ts_vtx_end {
                ts.write_u64(ComputeFlight::resolve_user_timestamp_ns(ta_end))?;
            }
            if let Some(ref ts) = flight.user_ts_frag_start {
                ts.write_u64(ComputeFlight::resolve_user_timestamp_ns(fr_start))?;
            }
            if let Some(ref ts) = flight.user_ts_frag_end {
                ts.write_u64(ComputeFlight::resolve_user_timestamp_ns(fr_end))?;
            }
        }
    }

    if flight.completed
        && ta_inner_done
        && ta_inner_read
        && fr_inner_done
        && fr_inner_read
        && ta_outer_done
        && ta_outer_read
        && fr_outer_done
        && fr_outer_read
    {
        fw.lifecycle_hook(FwLifecycleHook::AfterRenderQuiesce {
            is_first_opening: flight.is_first_opening,
            global_ordinal: flight.global_ordinal,
        })?;
        flight.quiescent = true;
    }

    Ok(flight.quiescent)
}
