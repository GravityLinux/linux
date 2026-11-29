// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Per-client persistent GPU submission queues (`DRM_IOCTL_ASAHI_QUEUE_CREATE`
//! / `DRM_IOCTL_ASAHI_QUEUE_DESTROY`) supporting both Scheduled
//! (`G16S`/`G16C`/`G17P`/`G17G`) and Microsequence (`G13`/`G14`/`G16G`) chips.

use kernel::{
    device::{
        Bound,
        Device, //
    },
    dma_fence::Fence,
    drm::sched,
    prelude::*,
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
    sched::GravityJob,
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

/// Map UAPI `drm_asahi_priority` to `drm_gpu_scheduler` [`sched::Priority`].
pub(crate) fn uapi_priority_to_sched(uapi_prio: u32) -> Result<sched::Priority> {
    match uapi_prio {
        uapi::drm_asahi_priority_DRM_ASAHI_PRIORITY_LOW => Ok(sched::Priority::Low),
        uapi::drm_asahi_priority_DRM_ASAHI_PRIORITY_MEDIUM => Ok(sched::Priority::Normal),
        uapi::drm_asahi_priority_DRM_ASAHI_PRIORITY_HIGH => Ok(sched::Priority::High),
        uapi::drm_asahi_priority_DRM_ASAHI_PRIORITY_REALTIME => Ok(sched::Priority::Kernel),
        _ => Err(EINVAL),
    }
}

/// Lazily initialized paired TA + FR render lane belonging to a Scheduled [`Queue`].
pub(crate) struct RenderLaneState {
    pub(crate) ta_grid: u8,
    pub(crate) fr_grid: u8,
    pub(crate) ta_channel_idx: usize,
    pub(crate) fr_channel_idx: usize,
    pub(crate) storage: RenderQueueStorage,
    pub(crate) free_slots: KVec<usize>,
    pub(crate) next_slot_id: usize,
    pub(crate) ordinal: u32,
    pub(crate) ta_inner_write: u32,
    pub(crate) fr_inner_write: u32,
    pub(crate) first_on_queue: bool,
    pub(crate) sksm_bound: bool,
}

impl RenderLaneState {
    /// Acquire a reusable render work slot (`0..MAX_INFLIGHT_PER_LANE`).
    pub(crate) fn acquire_slot(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
    ) -> Result<(usize, RenderWorkSlot)> {
        const MAX_RENDER_INFLIGHT: usize = 4;
        if !self.free_slots.is_empty() && self.next_slot_id >= MAX_RENDER_INFLIGHT {
            let idx = self.free_slots.remove(0).map_err(|_| EBUSY)?;
            let slot = self.storage.slots[idx];
            return Ok((idx, slot));
        }
        if self.next_slot_id < MAX_RENDER_INFLIGHT {
            let idx = self.next_slot_id;
            let slot = self.storage.get_or_alloc_slot(dev, slots, fw, idx)?;
            self.next_slot_id += 1;
            return Ok((idx, slot));
        }
        if !self.free_slots.is_empty() {
            let idx = self.free_slots.remove(0).map_err(|_| EBUSY)?;
            let slot = self.storage.slots[idx];
            return Ok((idx, slot));
        }
        Err(EBUSY)
    }

    /// Return a quiescent render work slot index to the free list.
    pub(crate) fn release_slot(&mut self, idx: usize) {
        let _ = self.free_slots.push(idx, GFP_KERNEL);
    }
}

/// Scheduled-backend mutable queue state (`G16S`/`G16C`/`G17P`/`G17G`).
pub(crate) struct ScheduledQueueState {
    pub(crate) storage: QueueStorage,
    pub(crate) free_slots: KVec<usize>,
    pub(crate) next_slot_id: usize,
    pub(crate) ordinal: u32,
    pub(crate) inner_write: u32,
    pub(crate) first_on_queue: bool,
    pub(crate) sksm_bound: bool,
    pub(crate) render: Option<RenderLaneState>,
}

impl ScheduledQueueState {
    pub(crate) fn acquire_slot(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        fw: &mut FirmwareSession,
    ) -> Result<(usize, ComputeWorkSlot)> {
        const MAX_COMPUTE_INFLIGHT: usize = 4;
        if !self.free_slots.is_empty() && self.next_slot_id >= MAX_COMPUTE_INFLIGHT {
            let idx = self.free_slots.remove(0).map_err(|_| EBUSY)?;
            let slot = self.storage.slots[idx];
            return Ok((idx, slot));
        }
        if self.next_slot_id < MAX_COMPUTE_INFLIGHT {
            let idx = self.next_slot_id;
            let slot = self.storage.get_or_alloc_slot(dev, slots, vm, fw, idx)?;
            self.next_slot_id += 1;
            return Ok((idx, slot));
        }
        if !self.free_slots.is_empty() {
            let idx = self.free_slots.remove(0).map_err(|_| EBUSY)?;
            let slot = self.storage.slots[idx];
            return Ok((idx, slot));
        }
        Err(EBUSY)
    }

    pub(crate) fn release_slot(&mut self, idx: usize) {
        let _ = self.free_slots.push(idx, GFP_KERNEL);
    }

    /// Lazily initialize the paired TA + FR render lane driven by
    /// `chip.scheduled_profile().grid_alloc`.
    pub(crate) fn ensure_render_lane(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        priority: QueuePriority,
    ) -> Result<&mut RenderLaneState> {
        if self.render.is_none() {
            let grid_alloc = fw.chip().scheduled_profile().ok_or(EINVAL)?.grid_alloc;
            let (ta_grid, fr_grid, init_ordinal) = {
                let mut grids = slots.grids().lock();
                let mut skipped: KVec<u8> = KVec::new();
                let mut chosen = None;
                while let Ok((g0, g1)) = grids.alloc_pair() {
                    let reserved = g0 < 32 && ((grid_alloc.render_reserved_mask >> g0) & 1) != 0;
                    if g0 < grid_alloc.render_max_grid && (g0 & 1) == 0 && !reserved {
                        let ord = grids.milestone(g0).max(grids.milestone(g1));
                        chosen = Some((g0, g1, ord));
                        break;
                    }
                    let _ = skipped.push(g0, GFP_KERNEL);
                    let _ = skipped.push(g1, GFP_KERNEL);
                    if g0 >= grid_alloc.render_max_grid {
                        break;
                    }
                }
                for g in skipped {
                    let _ = grids.release_single(g);
                }
                chosen.ok_or(ENOSPC)?
            };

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

            self.render = Some(RenderLaneState {
                ta_grid,
                fr_grid,
                ta_channel_idx: ChannelIndex::for_work(priority, Stage::Tiling),
                fr_channel_idx: ChannelIndex::for_work(priority, Stage::Fragment),
                storage,
                free_slots: KVec::new(),
                next_slot_id: 0,
                ordinal: init_ordinal,
                ta_inner_write: 0,
                fr_inner_write: 0,
                first_on_queue: true,
                sksm_bound: false,
            });
        }
        self.render.as_mut().ok_or(EINVAL)
    }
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
    pub(crate) closed: bool,
}

/// Persistent GPU submission queue owned by [`crate::mmu::MmuManager`] for
/// the registration lifetime `'drm`.
#[pin_data(PinnedDrop)]
pub(crate) struct Queue<'drm> {
    id: u32,
    vm: Arc<Vm<'drm>>,
    slots: Arc<MmuSlots>,
    priority: QueuePriority,
    channel_idx: usize,
    usc_exec_base: u64,
    uuid: u16,
    event_grid: u8,
    #[pin]
    entity: Mutex<Option<sched::Entity<GravityJob<'drm>>>>,
    #[pin]
    inner: Mutex<QueueInner>,
}

impl<'drm> Queue<'drm> {
    /// Create a new persistent GPU queue bound to `vm` and backed by a
    /// `drm_gpu_scheduler` [`sched::Entity`].
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        dev: &Device<Bound>,
        id: u32,
        vm: Arc<Vm<'drm>>,
        slots: Arc<MmuSlots>,
        scheduler: &sched::Scheduler<GravityJob<'drm>>,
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
        let sched_priority = uapi_priority_to_sched(uapi_priority)?;
        let entity = sched::Entity::new(scheduler, sched_priority)?;
        let channel_idx = ChannelIndex::for_work(priority, Stage::Compute);

        let (event_grid, init_ordinal) = match chip.submission {
            SubmissionModel::Scheduled => {
                let min_grid = chip
                    .scheduled_profile()
                    .ok_or(EINVAL)?
                    .grid_alloc
                    .compute_min_grid;
                let mut grids = slots.grids().lock();
                let g = grids.alloc_contiguous(1, min_grid)?;
                (g, grids.milestone(g))
            }
            SubmissionModel::Microsequence => {
                let min_grid = chip.microseq_profile().ok_or(EINVAL)?.first_event_slot as u8;
                let mut grids = slots.grids().lock();
                let g = grids.alloc_contiguous(3, min_grid)?;
                (g, 0)
            }
        };
        let uuid = 0x200u16.wrapping_add(u16::from(event_grid));

        let backend = match chip.submission {
            SubmissionModel::Scheduled => {
                let storage = match QueueStorage::create(dev, &slots, &vm, fw, priority, uuid) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = slots.grids().lock().release_single(event_grid);
                        return Err(e);
                    }
                };
                QueueBackend::Scheduled(ScheduledQueueState {
                    storage,
                    free_slots: KVec::new(),
                    next_slot_id: 0,
                    ordinal: init_ordinal,
                    inner_write: 0,
                    first_on_queue: true,
                    sksm_bound: false,
                    render: None,
                })
            }
            SubmissionModel::Microsequence => {
                let storage = match MicroseqQueueStorage::create(
                    dev,
                    &slots,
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

        let inner = QueueInner {
            backend,
            last_compute_dep: None,
            last_render_dep: None,
            closed: false,
        };

        Arc::pin_init(
            try_pin_init!(Self {
                id,
                vm,
                slots,
                priority,
                channel_idx,
                usc_exec_base,
                uuid,
                event_grid,
                entity <- new_mutex!(Some(entity)),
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
    pub(crate) const fn uuid(&self) -> u16 {
        self.uuid
    }

    #[inline]
    pub(crate) const fn event_grid(&self) -> u8 {
        self.event_grid
    }

    #[inline]
    pub(crate) fn lock_inner(
        &self,
    ) -> kernel::sync::lock::Guard<'_, QueueInner, kernel::sync::lock::mutex::MutexBackend> {
        self.inner.lock()
    }

    /// Enqueue a [`GravityJob`] onto this queue's `drm_gpu_scheduler` entity,
    /// synchronizing implicit `dma_resv` fences on all shared/PRIME BOs via
    /// `drm_exec`, attaching all `in_fences` as async dependencies, and
    /// installing `s_fence->finished` onto every shared `dma_resv` and `out_sync`.
    pub(crate) fn submit_job(
        &self,
        job: GravityJob<'drm>,
        shared_bos: KVec<(ARef<Bo>, bool)>,
        in_fences: KVec<Fence>,
        out_syncs: KVec<OutSync>,
    ) -> Result {
        // Lock all shared BO `dma_resv` objects via `drm_exec` before taking
        // `entity` lock so implicit sync across concurrent submits is atomic
        // and deadlock-free.
        let exec_guard = DrmExecGuard::prepare_shared_bos(&shared_bos)?;
        let resv_dep = match &exec_guard {
            Some(g) => g.collect_implicit_dep_fence(&shared_bos)?,
            None => None,
        };

        let mut ent_guard = self.entity.lock();
        let entity = (*ent_guard).as_mut().ok_or(ENOENT)?;
        let mut pending = entity.new_job(1, job)?;
        if let Some(fence) = resv_dep {
            pending.add_dependency(fence)?;
        }
        for fence in in_fences {
            pending.add_dependency(fence)?;
        }
        let mut armed = pending.arm();
        let finished = armed.fences().finished();
        if let Some(ref g) = exec_guard {
            g.attach_finished_fence(&shared_bos, &finished);
        }
        for out in out_syncs {
            out.install_fence(&finished);
        }
        armed.push();
        Ok(())
    }

    /// Mark the queue closed and tear down its `drm_gpu_scheduler` entity so
    /// no new submissions can start and any unscheduled jobs are flushed.
    pub(crate) fn close(&self) {
        self.inner.lock().closed = true;
        let entity = self.entity.lock().take();
        drop(entity);
    }
}

#[pinned_drop]
impl PinnedDrop for Queue<'_> {
    fn drop(self: Pin<&mut Self>) {
        let entity = self.entity.lock().take();
        drop(entity);

        let inner = self.inner.lock();
        let (is_microseq, cl_ordinal, render_release) = {
            let mut fw = self.slots.firmware().lock();
            match &inner.backend {
                QueueBackend::Scheduled(s) => {
                    s.storage.release_fw(&self.slots, &mut fw);
                    let r_rel = s.render.as_ref().map(|r| {
                        r.storage.release_fw(&self.slots, &mut fw);
                        (r.ta_grid, r.ordinal)
                    });
                    (false, s.ordinal, r_rel)
                }
                QueueBackend::Microsequence(ms) => {
                    ms.release_fw(&self.slots, &mut fw);
                    (true, 0, None)
                }
            }
        };
        drop(inner);

        let mut grids = self.slots.grids().lock();
        if let Some((ta_grid, r_ordinal)) = render_release {
            grids.record_milestone(ta_grid, r_ordinal);
            grids.record_milestone(ta_grid + 1, r_ordinal);
            let _ = grids.release_pair(ta_grid);
        }
        if is_microseq {
            let _ = grids.release_contiguous(self.event_grid, 3);
        } else {
            grids.record_milestone(self.event_grid, cl_ordinal);
            let _ = grids.release_single(self.event_grid);
        }
    }
}
