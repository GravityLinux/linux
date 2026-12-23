// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Per-client persistent GPU submission queues (`DRM_IOCTL_ASAHI_QUEUE_CREATE`
//! / `DRM_IOCTL_ASAHI_QUEUE_DESTROY`) supporting both Scheduled
//! (`G16S`/`G16C`/`G17P`/`G17G`) and Microsequence (`G13`/`G14`/`G16G`) chips.

use core::ops::Deref;
use core::sync::atomic::{
    AtomicBool,
    AtomicU32,
    Ordering, //
};

use kernel::{
    device::{
        Bound,
        Device, //
    },
    dma_buf::Fence,
    drm::JobQueue,
    prelude::*,
    str::CString,
    sync::{
        aref::ARef,
        new_mutex,
        Arc,
        Mutex, //
    },
    uapi, //
};

use crate::{
    boot::FirmwareSession,
    driver::SgxIoMem,
    fw::proto::{
        ChannelIndex,
        QueuePriority,
        Stage, //
    },
    gem::Bo,
    hw::{
        regs::uat,
        SubmissionModel,
        UscBasePolicy, //
    },
    mmu::{
        MmuSlots,
        Vm, //
    },
    power::PowerController,
    sched::{
        GravityExecShared,
        GravityJob,
        GravityJqOps,
        PendingJobTable, //
    },
    sync::{
        DrmExecGuard,
        OutSync, //
    },
    transport::{
        ComputeWorkSlot,
        DepToken,
        MicroseqQueueStorage,
        QueueStorage,
        RenderQueueStorage,
        RenderWorkSlot, //
    }, //
};

/// Map UAPI `drm_asahi_priority` to firmware [`QueuePriority`].
pub(crate) fn uapi_priority_to_fw(uapi_prio: u32) -> Result<QueuePriority> {
    match uapi_prio {
        uapi::drm_asahi_priority_DRM_ASAHI_PRIORITY_LOW => Ok(QueuePriority::Normal),
        uapi::drm_asahi_priority_DRM_ASAHI_PRIORITY_MEDIUM => Ok(QueuePriority::Normal),
        uapi::drm_asahi_priority_DRM_ASAHI_PRIORITY_HIGH => Ok(QueuePriority::High),
        uapi::drm_asahi_priority_DRM_ASAHI_PRIORITY_REALTIME => {
            // SAFETY: `capable()` is safe to call from syscall/ioctl context.
            if !unsafe { kernel::bindings::capable(kernel::bindings::CAP_SYS_NICE as i32) } {
                return Err(EPERM);
            }
            Ok(QueuePriority::Realtime)
        }
        _ => Err(EINVAL),
    }
}

/// Pooled hardware compute lane multiplexed across arbitrary Scheduled [`Queue`]s.
pub(crate) struct ComputeLaneState {
    pub(crate) bound_asid: u16,
    pub(crate) last_support_va: u64,
    pub(crate) event_grid: u8,
    pub(crate) uuid: u16,
    #[expect(dead_code)]
    pub(crate) priority: QueuePriority,
    pub(crate) storage: QueueStorage,
    pub(crate) free_slots: KVec<usize>,
    pub(crate) next_slot_id: usize,
    pub(crate) in_flight: usize,
    pub(crate) ordinal: u32,
    pub(crate) local_submits: u32,
    pub(crate) inner_write: u32,
    pub(crate) first_on_queue: bool,
    pub(crate) sksm_bound: bool,
    pub(crate) opening_in_flight: bool,
    pub(crate) owner_queue_id: Option<u32>,
    pub(crate) last_used: u64,
}

impl ComputeLaneState {
    /// Acquire a reusable compute work slot with FIFO cool-down rotation
    /// (up to 4 concurrently in flight across `prof.slot_pool_depth` slots).
    pub(crate) fn acquire_slot(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
    ) -> Result<(usize, ComputeWorkSlot)> {
        const MAX_COMPUTE_INFLIGHT: usize = 4;
        let slot_pool = fw
            .chip()
            .scheduled_profile()
            .map_or(8, |p| p.slot_pool_depth);
        if self.opening_in_flight || self.in_flight >= MAX_COMPUTE_INFLIGHT {
            return Err(EBUSY);
        }
        if self.next_slot_id < slot_pool {
            let idx = self.next_slot_id;
            let slot = self.storage.get_or_alloc_slot(dev, slots, fw, idx)?;
            self.next_slot_id += 1;
            self.in_flight += 1;
            if self.first_on_queue {
                self.opening_in_flight = true;
            }
            return Ok((idx, slot));
        }
        if !self.free_slots.is_empty() {
            let idx = self.free_slots.remove(0).map_err(|_| EBUSY)?;
            let slot = self.storage.slots[idx];
            self.in_flight += 1;
            if self.first_on_queue {
                self.opening_in_flight = true;
            }
            return Ok((idx, slot));
        }
        Err(EBUSY)
    }

    pub(crate) fn release_slot(&mut self, idx: usize) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.opening_in_flight = false;
        let _ = self.free_slots.push_within_capacity(idx);
    }
}

/// Pooled hardware paired TA + FR render lane multiplexed across arbitrary Scheduled [`Queue`]s.
pub(crate) struct RenderLaneState {
    pub(crate) ta_grid: u8,
    pub(crate) fr_grid: u8,
    pub(crate) priority: QueuePriority,
    pub(crate) storage: RenderQueueStorage,
    pub(crate) free_slots: KVec<usize>,
    pub(crate) next_slot_id: usize,
    pub(crate) in_flight: usize,
    pub(crate) ordinal: u32,
    pub(crate) local_submits: u32,
    pub(crate) ta_inner_write: u32,
    pub(crate) fr_inner_write: u32,
    pub(crate) first_on_queue: bool,
    pub(crate) sksm_bound: bool,
    pub(crate) opening_in_flight: bool,
    pub(crate) owner_queue_id: Option<u32>,
    pub(crate) last_used: u64,
}

impl RenderLaneState {
    /// Acquire a reusable render work slot with FIFO cool-down rotation
    /// (up to 4 concurrently in flight across `prof.slot_pool_depth` slots).
    pub(crate) fn acquire_slot(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
    ) -> Result<(usize, RenderWorkSlot)> {
        const MAX_RENDER_INFLIGHT: usize = 4;
        let slot_pool = fw
            .chip()
            .scheduled_profile()
            .map_or(8, |p| p.slot_pool_depth);
        if self.opening_in_flight || self.in_flight >= MAX_RENDER_INFLIGHT {
            return Err(EBUSY);
        }
        if self.next_slot_id < slot_pool {
            let idx = self.next_slot_id;
            let slot = self.storage.get_or_alloc_slot(dev, slots, fw, idx)?;
            self.next_slot_id += 1;
            self.in_flight += 1;
            if self.first_on_queue {
                self.opening_in_flight = true;
            }
            return Ok((idx, slot));
        }
        if !self.free_slots.is_empty() {
            let idx = self.free_slots.remove(0).map_err(|_| EBUSY)?;
            let slot = self.storage.slots[idx];
            self.in_flight += 1;
            if self.first_on_queue {
                self.opening_in_flight = true;
            }
            return Ok((idx, slot));
        }
        Err(EBUSY)
    }

    /// Return a quiescent render work slot index to the back of the FIFO ring.
    pub(crate) fn release_slot(&mut self, idx: usize) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.opening_in_flight = false;
        let _ = self.free_slots.push_within_capacity(idx);
    }
}

/// Device-wide sticky-LRU pool of hardware Scheduled compute & render lanes.
///
/// Decouples userspace [`Queue`] lifetime from finite hardware event grids
/// (`64` compute grids, `30` render grid pairs on `G17G`), allowing arbitrary
/// numbers of concurrent clients (64+) with zero `ENOSPC` errors and zero
/// firmware `QueueContext` leaks across client teardown churn.
pub(crate) struct ScheduledLanePool {
    pub(crate) compute: KVec<ComputeLaneState>,
    pub(crate) render: KVec<RenderLaneState>,
    pub(crate) total_compute_in_flight: usize,
    pub(crate) total_render_in_flight: usize,
    pub(crate) rt_in_flight: usize,
    pub(crate) rt_draining: bool,
    pub(crate) rt_yield_once: bool,
    clock: u64,
}

impl ScheduledLanePool {
    pub(crate) const fn new() -> Self {
        Self {
            compute: KVec::new(),
            render: KVec::new(),
            total_compute_in_flight: 0,
            total_render_in_flight: 0,
            rt_in_flight: 0,
            rt_draining: false,
            rt_yield_once: false,
            clock: 0,
        }
    }

    #[inline]
    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    /// Acquire or create the hardware compute lane bound 1:1 to hardware `asid`.
    ///
    /// Because direct-mode compute (`G17G`/`G17P`) binds `WorkWrapper.asid` on
    /// `first_on_queue` and there are 64 compute event grids for at most 63 user
    /// ASIDs (`60` on `G17G`), pairing each hardware ASID 1:1 with one compute
    /// lane guarantees a lane never changes `asid` across its lifetime while
    /// supporting unlimited concurrent userspace compute queues via ASID LRU.
    pub(crate) fn acquire_compute_lane(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        asid: u16,
        queue_id: u32,
        priority: QueuePriority,
        hint: &mut Option<usize>,
    ) -> Result<(usize, &mut ComputeLaneState)> {
        let now = self.tick();
        let chip = fw.chip();
        let prof = chip.scheduled_profile().ok_or(EINVAL)?;

        // 1. Fast path: hint matches our ASID.
        if let Some(idx) = *hint {
            if self.compute.get(idx).is_some_and(|l| l.bound_asid == asid) {
                let lane = &mut self.compute[idx];
                lane.owner_queue_id = Some(queue_id);
                lane.last_used = now;
                return Ok((idx, lane));
            }
        }

        // 2. Look up the dedicated compute lane already bound to `asid`.
        if let Some(idx) = self.compute.iter().position(|l| l.bound_asid == asid) {
            let lane = &mut self.compute[idx];
            lane.owner_queue_id = Some(queue_id);
            lane.last_used = now;
            *hint = Some(idx);
            return Ok((idx, lane));
        }

        // 3. Allocate a new compute lane permanently bound to `asid`.
        let ga = prof.grid_alloc;
        let (event_grid, init_ordinal) = {
            let mut grids = slots.grids().lock();
            let g = grids.alloc_single_in_range(
                ga.compute_min_grid,
                ga.compute_max_grid,
                ga.render_reserved_mask,
            )?;
            (g, grids.milestone(g))
        };
        let uuid = 0x200u16.wrapping_add(u16::from(event_grid));
        let storage = match QueueStorage::create(dev, slots, fw, priority, uuid) {
            Ok(s) => s,
            Err(e) => {
                let _ = slots.grids().lock().release_single(event_grid);
                return Err(e);
            }
        };
        let free_slots = match KVec::with_capacity(prof.slot_pool_depth, GFP_KERNEL) {
            Ok(v) => v,
            Err(e) => {
                let _ = storage.release_fw(slots, fw);
                let _ = slots.grids().lock().release_single(event_grid);
                return Err(e.into());
            }
        };
        let lane = ComputeLaneState {
            bound_asid: asid,
            last_support_va: 0,
            event_grid,
            uuid,
            priority,
            storage,
            free_slots,
            next_slot_id: 0,
            in_flight: 0,
            ordinal: init_ordinal,
            local_submits: 0,
            inner_write: 0,
            first_on_queue: true,
            sksm_bound: false,
            opening_in_flight: false,
            owner_queue_id: Some(queue_id),
            last_used: now,
        };
        self.compute.push(lane, GFP_KERNEL)?;
        let idx = self.compute.len() - 1;
        *hint = Some(idx);
        Ok((idx, &mut self.compute[idx]))
    }

    /// Acquire or reuse a hardware render lane for `queue_id`.
    /// Returns `EBUSY` only when every hardware render lane is simultaneously in flight.
    pub(crate) fn acquire_render_lane(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        queue_id: u32,
        priority: QueuePriority,
        hint: &mut Option<usize>,
    ) -> Result<(usize, &mut RenderLaneState)> {
        let now = self.tick();
        let chip = fw.chip();
        let prof = chip.scheduled_profile().ok_or(EINVAL)?;
        let ignore_prio = prof.render_lane_reuse_ignores_priority;

        // 1. Sticky fast path: queue still owns its last render lane.
        if let Some(idx) = *hint {
            if self
                .render
                .get(idx)
                .is_some_and(|l| l.owner_queue_id == Some(queue_id))
            {
                let lane = &mut self.render[idx];
                lane.last_used = now;
                return Ok((idx, lane));
            }
        }

        // 2. Reuse an unowned idle render lane.
        let free_idx = {
            let grids = slots.grids().lock();
            self.render
                .iter()
                .enumerate()
                .filter(|(_, l)| {
                    l.owner_queue_id.is_none()
                        && l.in_flight == 0
                        && (ignore_prio || l.priority == priority)
                        && grids.is_unpinned(l.ta_grid)
                        && grids.is_unpinned(l.fr_grid)
                })
                .min_by_key(|(_, l)| l.last_used)
                .map(|(i, _)| i)
        };
        if let Some(idx) = free_idx {
            let lane = &mut self.render[idx];
            lane.owner_queue_id = Some(queue_id);
            lane.last_used = now;
            *hint = Some(idx);
            return Ok((idx, lane));
        }

        // 3. Allocate a new hardware render lane if grid pairs remain.
        let ga = prof.grid_alloc;
        let alloc_res = {
            let mut grids = slots.grids().lock();
            grids.alloc_render_pair(&ga).map(|(g0, g1)| {
                let ord = grids.milestone(g0).max(grids.milestone(g1));
                (g0, g1, ord)
            })
        };
        if let Ok((ta_grid, fr_grid, init_ordinal)) = alloc_res {
            let ta_uuid = 0x300u16.wrapping_add(u16::from(ta_grid));
            let fr_uuid = 0x300u16.wrapping_add(u16::from(fr_grid));
            let storage =
                match RenderQueueStorage::create(dev, slots, fw, priority, ta_uuid, fr_uuid) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = slots.grids().lock().release_pair(ta_grid);
                        return Err(e);
                    }
                };
            let free_slots = match KVec::with_capacity(prof.slot_pool_depth, GFP_KERNEL) {
                Ok(v) => v,
                Err(e) => {
                    let _ = storage.release_fw(slots, fw);
                    let _ = slots.grids().lock().release_pair(ta_grid);
                    return Err(e.into());
                }
            };
            let lane = RenderLaneState {
                ta_grid,
                fr_grid,
                priority,
                storage,
                free_slots,
                next_slot_id: 0,
                in_flight: 0,
                ordinal: init_ordinal,
                local_submits: 0,
                ta_inner_write: 0,
                fr_inner_write: 0,
                first_on_queue: true,
                sksm_bound: false,
                opening_in_flight: false,
                owner_queue_id: Some(queue_id),
                last_used: now,
            };
            if let Err(e) = self.render.push(lane, GFP_KERNEL) {
                return Err(e.into());
            }
            let idx = self.render.len() - 1;
            *hint = Some(idx);
            return Ok((idx, &mut self.render[idx]));
        }

        // 4. Steal the LRU idle hardware render lane from an inactive queue.
        let victim = {
            let grids = slots.grids().lock();
            self.render
                .iter()
                .enumerate()
                .filter(|(_, l)| {
                    l.in_flight == 0
                        && (ignore_prio || l.priority == priority)
                        && grids.is_unpinned(l.ta_grid)
                        && grids.is_unpinned(l.fr_grid)
                })
                .min_by_key(|(_, l)| l.last_used)
                .map(|(i, _)| i)
        };
        if let Some(idx) = victim {
            let lane = &mut self.render[idx];
            lane.owner_queue_id = Some(queue_id);
            lane.last_used = now;
            *hint = Some(idx);
            return Ok((idx, lane));
        }

        Err(EBUSY)
    }

    pub(crate) fn release_compute_slot(&mut self, lane_idx: usize, slot_idx: usize, is_rt: bool) {
        if let Some(lane) = self.compute.get_mut(lane_idx) {
            lane.release_slot(slot_idx);
        }
        self.total_compute_in_flight = self.total_compute_in_flight.saturating_sub(1);
        if is_rt {
            self.rt_in_flight = self.rt_in_flight.saturating_sub(1);
            if self.rt_in_flight == 0 {
                self.rt_yield_once = true;
            }
        }
    }

    pub(crate) fn release_compute_inflight_only(&mut self, is_rt: bool) {
        self.total_compute_in_flight = self.total_compute_in_flight.saturating_sub(1);
        if is_rt {
            self.rt_in_flight = self.rt_in_flight.saturating_sub(1);
        }
    }

    pub(crate) fn release_render_slot(&mut self, lane_idx: usize, slot_idx: usize) {
        if let Some(lane) = self.render.get_mut(lane_idx) {
            lane.release_slot(slot_idx);
        }
        self.total_render_in_flight = self.total_render_in_flight.saturating_sub(1);
    }

    pub(crate) fn release_render_inflight_only(&mut self) {
        self.total_render_in_flight = self.total_render_in_flight.saturating_sub(1);
    }

    /// Clear ownership affinity when a userspace [`Queue`] drops so its idle
    /// lanes are preferred for reuse before stealing from live queues.
    pub(crate) fn detach_queue(&mut self, queue_id: u32) {
        for l in self.compute.iter_mut() {
            if l.owner_queue_id == Some(queue_id) {
                l.owner_queue_id = None;
            }
        }
        for l in self.render.iter_mut() {
            if l.owner_queue_id == Some(queue_id) {
                l.owner_queue_id = None;
            }
        }
    }

    /// Tear down all pooled hardware lanes during driver unbind while firmware is live.
    pub(crate) fn release_all(&mut self, slots: &MmuSlots, fw: &mut FirmwareSession) {
        let mut compute = core::mem::take(&mut self.compute);
        let mut render = core::mem::take(&mut self.render);
        let mut grids = slots.grids().lock();
        for lane in compute.drain(..) {
            let _ = lane.storage.release_fw(slots, fw);
            grids.record_milestone(lane.event_grid, lane.ordinal);
            let _ = grids.release_single(lane.event_grid);
        }
        for lane in render.drain(..) {
            let _ = lane.storage.release_fw(slots, fw);
            grids.record_milestone(lane.ta_grid, lane.ordinal);
            grids.record_milestone(lane.fr_grid, lane.ordinal);
            let _ = grids.release_pair(lane.ta_grid);
        }
    }
}

/// Lightweight Scheduled-backend per-queue affinity state (`G16S`/`G16C`/`G17P`/`G17G`).
pub(crate) struct ScheduledQueueState {
    pub(crate) compute_lane_idx: Option<usize>,
    pub(crate) render_lane_idx: Option<usize>,
}

/// Active submission transport backend owned by a [`Queue`].
pub(crate) enum QueueBackend {
    Scheduled(ScheduledQueueState),
    Microsequence(MicroseqQueueStorage),
}

pub(crate) struct QueueInner {
    pub(crate) backend: QueueBackend,
    pub(crate) last_compute_dep: Option<DepToken>,
    pub(crate) last_render_dep: Option<DepToken>,
    pub(crate) killed: bool,
}

/// Persistent GPU submission queue owned by [`crate::mmu::MmuManager`] for
/// the registration lifetime `'drm`.
#[pin_data(PinnedDrop)]
pub(crate) struct Queue<'drm> {
    id: u32,
    vm: Arc<Vm<'drm>>,
    slots: Arc<MmuSlots>,
    sgx: Arc<SgxIoMem<'drm>>,
    power: Arc<PowerController>,
    priority: QueuePriority,
    channel_idx: usize,
    usc_exec_base: u64,
    uuid: u16,
    event_grid: u8,
    closed: AtomicBool,
    /// Separate refcounted counter of live async jobs (`GravityJob`, `ActiveJob`,
    /// `QuarantinedJob`) holding a [`QueueJobRef`]. Dropped AFTER the job's
    /// `Arc<Queue>` drops so `sweep_retiring_queues()` never drops the final
    /// `Arc<Queue>` from `RunWorker` or `poll_active_jobs`.
    live_job_refs: Arc<AtomicU32>,
    /// Serializes `submit_job()` against `close()`/`kill()` so no job can be
    /// inserted into `jq.waiting_jobs` after `jq.kill()` drains it.
    #[pin]
    submit_lock: Mutex<()>,
    /// Per-queue table holding boxed [`GravityJob`] payloads between `submit()`
    /// and `run_job()` so `JobQueueOps::JobDataType = u64` (`!needs_drop`).
    pending: Arc<PendingJobTable<'drm>>,
    /// Per-queue Rust [`JobQueue`] managing explicit `in_sync` dependencies,
    /// credit flow control (`capacity = 64`), and per-queue timeline `DriverFence`s.
    jq: Pin<KBox<JobQueue<GravityJqOps<'drm>>>>,
    #[pin]
    inner: Mutex<QueueInner>,
}

impl<'drm> Queue<'drm> {
    /// Create a new persistent GPU queue bound to `vm` and backed by a
    /// [`drm::JobQueue`].
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        dev: &Device<Bound>,
        id: u32,
        vm: Arc<Vm<'drm>>,
        slots: Arc<MmuSlots>,
        exec: Arc<GravityExecShared<'drm>>,
        fw: &mut FirmwareSession,
        uapi_priority: u32,
        usc_exec_base: u64,
    ) -> Result<Arc<Self>> {
        let chip = fw.chip();
        match chip.uat.usc_base {
            UscBasePolicy::Fixed(expected) => {
                if usc_exec_base != expected {
                    return Err(EINVAL);
                }
            }
            UscBasePolicy::AnyUserAligned => {
                if (usc_exec_base & uat::PAGE_OFFSET_MASK) != 0
                    || usc_exec_base < chip.uat.vm_start
                    || usc_exec_base >= chip.uat.vm_end
                {
                    return Err(EINVAL);
                }
            }
        }
        let priority = uapi_priority_to_fw(uapi_priority)?;
        let driver_name = CString::try_from_fmt(fmt!("gravity"))?;
        let timeline_name = CString::try_from_fmt(fmt!("agx-q{}", id))?;
        let sgx = exec.sgx().clone();
        let power = vm.power().clone();
        let pending = PendingJobTable::new()?;
        let jq = KBox::pin_init(
            JobQueue::new(
                driver_name,
                timeline_name,
                64,
                GravityJqOps::new(exec, pending.clone()),
            ),
            GFP_KERNEL,
        )?;
        let channel_idx = ChannelIndex::for_work(priority, Stage::Compute);

        let event_grid = match chip.submission {
            SubmissionModel::Scheduled => 0u8,
            SubmissionModel::Microsequence => {
                let min_grid = chip.microseq_profile().ok_or(EINVAL)?.first_event_slot as u8;
                let mut grids = slots.grids().lock();
                grids.alloc_contiguous(3, min_grid)?
            }
        };
        let uuid = 0x200u16.wrapping_add(u16::from(event_grid));

        let backend = match chip.submission {
            SubmissionModel::Scheduled => {
                QueueBackend::Scheduled(ScheduledQueueState {
                    compute_lane_idx: None,
                    render_lane_idx: None,
                })
            }
            SubmissionModel::Microsequence => {
                let storage = match MicroseqQueueStorage::create(
                    dev,
                    &slots,
                    &vm,
                    fw,
                    priority,
                    uuid,
                    u32::from(event_grid),
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = slots.grids().lock().release_contiguous(event_grid, 3);
                        return Err(e);
                    }
                };
                QueueBackend::Microsequence(storage)
            }
        };

        let live_job_refs = Arc::new(AtomicU32::new(0), GFP_KERNEL)?;
        let inner = QueueInner {
            backend,
            last_compute_dep: None,
            last_render_dep: None,
            killed: false,
        };

        Arc::pin_init(
            try_pin_init!(Self {
                id,
                vm,
                slots,
                sgx,
                power,
                priority,
                channel_idx,
                usc_exec_base,
                uuid,
                event_grid,
                closed: AtomicBool::new(false),
                live_job_refs,
                submit_lock <- new_mutex!(()),
                pending,
                jq,
                inner <- new_mutex!(inner),
            }),
            GFP_KERNEL,
        )
    }

    #[inline]
    pub(crate) const fn id(&self) -> u32 {
        self.id
    }

    #[inline]
    pub(crate) fn vm(&self) -> &Arc<Vm<'drm>> {
        &self.vm
    }

    #[inline]
    pub(crate) const fn priority(&self) -> QueuePriority {
        self.priority
    }

    #[inline]
    pub(crate) const fn channel_idx(&self) -> usize {
        self.channel_idx
    }

    #[inline]
    pub(crate) const fn usc_exec_base(&self) -> u64 {
        self.usc_exec_base
    }

    #[inline]
    #[expect(dead_code)]
    pub(crate) const fn uuid(&self) -> u16 {
        self.uuid
    }

    #[inline]
    pub(crate) const fn event_grid(&self) -> u8 {
        self.event_grid
    }

    /// Signal completion of all running jobs up to `seqno` on this queue's
    /// [`JobQueue`] with `status` (`Ok(())` or an error code).
    #[inline]
    pub(crate) fn complete_job(&self, seqno: u64, status: Result) {
        self.jq.complete_jobs_up_to_seqno_with_status(seqno, status);
    }

    #[inline]
    pub(crate) fn lock_inner(
        &self,
    ) -> kernel::sync::lock::Guard<'_, QueueInner, kernel::sync::lock::mutex::MutexBackend> {
        self.inner.lock()
    }

    /// Enqueue a [`GravityJob`] onto this queue's [`JobQueue`], attaching all
    /// cross-queue explicit `in_fences` as async dependencies and installing
    /// the job's completion [`Fence`] onto every `out_sync` (plus
    /// `DMA_RESV_USAGE_BOOKKEEP` on mapped PRIME `dma_buf` BOs for lifetime
    /// tracking without implicit cross-process read/write stalls).
    pub(crate) fn submit_job(
        &self,
        job: GravityJob<'drm>,
        dmabuf_bos: &[(ARef<Bo>, bool)],
        in_fences: KVec<ARef<Fence>>,
        out_syncs: KVec<OutSync>,
    ) -> Result {
        // Allocate `job_box` before acquiring `submit_lock` and `dma_resv` so
        // any early error path drops `exec_guard` and `_sub_guard` BEFORE
        // `job_box` (whose `VmWorkGuard` may drop retired `PinnedSGTable`s and
        // take `dma_resv_lock`).
        let job_box = KBox::new(job, GFP_KERNEL)?;
        self.pending.reserve_one()?;
        let token = self.pending.alloc_token();

        let _sub_guard = self.submit_lock.lock();
        if self.closed.load(Ordering::Acquire) {
            return Err(ENOENT);
        }
        let mut exec_guard = DrmExecGuard::prepare_dmabuf_bos(dmabuf_bos)?;
        let own_ctx = self.jq.id();
        let mut jq_job = self.jq.new_job(1, token)?;
        for fence in in_fences {
            // Same-queue jobs are already strictly ordered in FIFO order on
            // `self.jq` and chained via hardware EventGrid / stamp barriers:
            // skip same-context dependencies so back-to-back submits pipeline
            // freely (matching `drm_sched` same-entity optimization).
            if fence.context() != own_ctx {
                jq_job.add_dependency(&fence)?;
            }
        }
        self.pending.insert(token, job_box);
        // Attach the armed fence to locked PRIME `dma_buf` BOs and drop
        // `exec_guard` BEFORE `run_job()` executes so `dma_resv_lock` is never
        // held across scheduler/firmware/VM locks.
        let finished = jq_job.submit_with(|fence| {
            if let Some(g) = exec_guard.take() {
                g.attach_bookkeep_fence(dmabuf_bos, fence);
                drop(g);
            }
        });
        drop(_sub_guard);

        for out in out_syncs {
            out.install_fence(&finished);
        }
        Ok(())
    }

    /// Mark this queue closed so no new submissions can enter while any
    /// already-submitted jobs finish cleanly through [`JobQueue`].
    pub(crate) fn close(&self) {
        let _sub_guard = self.submit_lock.lock();
        self.closed.store(true, Ordering::Release);
    }

    /// Mark the queue killed and immediately cancel any queued waiting jobs
    /// (used from `reap_work` and driver unbind so a dead process with an
    /// unsignaled `in_fence` can never wedge closed-file reaping).
    pub(crate) fn kill(&self) {
        let leftover = {
            let _sub_guard = self.submit_lock.lock();
            self.closed.store(true, Ordering::Release);
            self.inner.lock().killed = true;
            self.jq.kill();
            self.pending.take_all()
        };
        // Drop canceled jobs outside `submit_lock` so any `VmWorkGuard` drop
        // taking `dma_resv_lock` preserves `submit_lock -> dma_resv_lock` order.
        drop(leftover);
    }

    /// Acquire an RAII [`QueueJobRef`] keeping this queue pinned out of
    /// `MmuManager::sweep_retiring_queues()` until the job drops its `Arc<Queue>`.
    pub(crate) fn acquire_job_ref(queue: &Arc<Self>) -> QueueJobRef<'drm> {
        queue.live_job_refs.fetch_add(1, Ordering::SeqCst);
        QueueJobRef {
            queue: queue.clone(),
            _guard: QueueJobCounterGuard(queue.live_job_refs.clone()),
        }
    }

    /// Clear cached Scheduled-lane indices and dependency tokens before S2R
    /// firmware teardown so the next post-resume submission lazily allocates
    /// fresh firmware lanes in the new [`FirmwareSession`].
    #[cfg(CONFIG_PM_SLEEP)]
    pub(crate) fn reset_scheduled_for_s2r(&self) {
        let mut inner = self.inner.lock();
        if let QueueBackend::Scheduled(ref mut s) = inner.backend {
            s.compute_lane_idx = None;
            s.render_lane_idx = None;
        }
        inner.last_compute_dep = None;
        inner.last_render_dep = None;
    }

    /// Returns `true` while any `GravityJob`, `ActiveJob`, or `QuarantinedJob`
    /// still holds a [`QueueJobRef`] or `JobQueue` still has pending/running jobs.
    #[inline]
    pub(crate) fn has_live_job_refs(&self) -> bool {
        self.live_job_refs.load(Ordering::SeqCst) != 0 || self.jq.has_pending_jobs()
    }
}

struct QueueJobCounterGuard(Arc<AtomicU32>);

impl Drop for QueueJobCounterGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// RAII handle to a [`Queue`] held by async scheduler/execution jobs
/// (`GravityJob`, `ActiveJob`, `QuarantinedJob`).
///
/// Field declaration order is load-bearing: `queue` drops BEFORE `_guard`
/// decrements `live_job_refs`, guaranteeing `MmuManager::sweep_retiring_queues`
/// keeps a ref until after our `Arc<Queue>` is gone so `Queue::drop`
/// (`JobQueue::drop`) never runs inside `RunWorker` or `poll_active_jobs`.
pub(crate) struct QueueJobRef<'drm> {
    queue: Arc<Queue<'drm>>,
    _guard: QueueJobCounterGuard,
}

impl<'drm> QueueJobRef<'drm> {
    #[inline]
    pub(crate) fn clone_arc(&self) -> Arc<Queue<'drm>> {
        self.queue.clone()
    }
}

impl<'drm> Clone for QueueJobRef<'drm> {
    fn clone(&self) -> Self {
        self._guard.0.fetch_add(1, Ordering::SeqCst);
        Self {
            queue: self.queue.clone(),
            _guard: QueueJobCounterGuard(self._guard.0.clone()),
        }
    }
}

impl<'drm> Deref for QueueJobRef<'drm> {
    type Target = Queue<'drm>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.queue
    }
}

#[pinned_drop]
impl PinnedDrop for Queue<'_> {
    fn drop(self: Pin<&mut Self>) {
        // Keep runtime PM active across firmware context close and ASC cache
        // flush regardless of which concurrent ioctl drops the final
        // `Arc<Queue>`.
        let _pm = self.power.runtime_get().ok();
        self.closed.store(true, Ordering::Release);
        self.jq.kill();
        self.pending.drain_all();

        let inner = self.inner.lock();
        let (is_microseq, ms_closed) = {
            let mut fw = self.slots.firmware().lock();
            fw.reap_deferred_releases(&self.slots);
            match &inner.backend {
                QueueBackend::Scheduled(_) => {
                    self.slots.lane_pool().lock().detach_queue(self.id);
                    (false, false)
                }
                QueueBackend::Microsequence(ms) => {
                    let closed = ms.release_fw(&self.slots, &self.vm, &mut fw, Some(&*self.sgx));
                    (true, closed)
                }
            }
        };
        if ms_closed {
            if let QueueBackend::Microsequence(ms) = &inner.backend {
                ms.release_vm(&self.vm);
            }
        }
        drop(inner);
        if is_microseq {
            let mut grids = self.slots.grids().lock();
            let _ = grids.release_contiguous(self.event_grid, 3);
        }
    }
}
