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

/// Lazily initialized paired TA + FR render lane belonging to a Scheduled [`Queue`].
pub(crate) struct RenderLaneState {
    pub(crate) ta_grid: u8,
    pub(crate) fr_grid: u8,
    pub(crate) ta_channel_idx: usize,
    pub(crate) fr_channel_idx: usize,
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

/// Scheduled-backend mutable queue state (`G16S`/`G16C`/`G17P`/`G17G`).
pub(crate) struct ScheduledQueueState {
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
    pub(crate) render: Option<RenderLaneState>,
}

impl ScheduledQueueState {
    /// Acquire a reusable compute work slot with FIFO cool-down rotation
    /// (up to 4 concurrently in flight across `prof.slot_pool_depth` slots).
    pub(crate) fn acquire_slot(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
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
            let slot = self.storage.get_or_alloc_slot(dev, slots, vm, fw, idx)?;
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

    /// Lazily initialize the paired TA + FR render lane driven by
    /// `chip.scheduled_profile().grid_alloc`.
    pub(crate) fn ensure_render_lane(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        asid: u16,
        fw: &mut FirmwareSession,
        priority: QueuePriority,
    ) -> Result<&mut RenderLaneState> {
        if self.render.is_none() {
            let chip = fw.chip();
            let grid_alloc = chip.scheduled_profile().ok_or(EINVAL)?.grid_alloc;
            let (ta_grid, fr_grid, init_ordinal) = {
                let pinned = if grid_alloc.pb_slot_per_render_pair {
                    let count = grid_alloc.render_pair_count();
                    let slot = vm.render_pb_slot_or_alloc(
                        asid,
                        chip.uat.reserved_boot_asids,
                        count,
                    )?;
                    grid_alloc.render_pair_for_slot(slot)
                } else {
                    None
                };
                let mut grids = slots.grids().lock();
                let (g0, g1) = match pinned.map(|g| grids.alloc_render_pair_at(g)) {
                    Some(Ok(pair)) => pair,
                    _ => grids.alloc_pair_below(
                        grid_alloc.render_max_grid,
                        grid_alloc.render_reserved_mask,
                    )?,
                };
                let ord = grids.milestone(g0).max(grids.milestone(g1));
                (g0, g1, ord)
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

            let slot_pool = fw
                .chip()
                .scheduled_profile()
                .map_or(8, |p| p.slot_pool_depth);
            self.render = Some(RenderLaneState {
                ta_grid,
                fr_grid,
                ta_channel_idx: ChannelIndex::for_work(priority, Stage::Tiling),
                fr_channel_idx: ChannelIndex::for_work(priority, Stage::Fragment),
                storage,
                free_slots: KVec::with_capacity(slot_pool, GFP_KERNEL)?,
                next_slot_id: 0,
                in_flight: 0,
                ordinal: init_ordinal,
                local_submits: 0,
                ta_inner_write: 0,
                fr_inner_write: 0,
                first_on_queue: true,
                sksm_bound: false,
                opening_in_flight: false,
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

        let (event_grid, init_ordinal) = match chip.submission {
            SubmissionModel::Scheduled => {
                let ga = chip.scheduled_profile().ok_or(EINVAL)?.grid_alloc;
                let mut grids = slots.grids().lock();
                let g = grids.alloc_single_in_range(
                    ga.compute_min_grid,
                    ga.compute_max_grid,
                    ga.render_reserved_mask,
                )?;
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
                let slot_pool = chip.scheduled_profile().map_or(8, |p| p.slot_pool_depth);
                QueueBackend::Scheduled(ScheduledQueueState {
                    storage,
                    free_slots: KVec::with_capacity(slot_pool, GFP_KERNEL)?,
                    next_slot_id: 0,
                    in_flight: 0,
                    ordinal: init_ordinal,
                    local_submits: 0,
                    inner_write: 0,
                    first_on_queue: true,
                    sksm_bound: false,
                    opening_in_flight: false,
                    render: None,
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
        let (is_microseq, cl_closed, cl_ordinal, render_release, sched_prof) = {
            let mut fw = self.slots.firmware().lock();
            fw.reap_deferred_releases(&self.slots);
            let prof = fw.chip().scheduled_profile();
            match &inner.backend {
                QueueBackend::Scheduled(s) => {
                    let closed = s.storage.release_fw(&self.slots, &mut fw);
                    let r_rel = s.render.as_ref().map(|r| {
                        let _ = r.storage.release_fw(&self.slots, &mut fw);
                        (r.ta_grid, r.ordinal)
                    });
                    (false, closed, s.ordinal, r_rel, prof)
                }
                QueueBackend::Microsequence(ms) => {
                    let closed = ms.release_fw(&self.slots, &self.vm, &mut fw, Some(&*self.sgx));
                    (true, closed, 0, None, None)
                }
            }
        };
        if cl_closed {
            match (&inner.backend, sched_prof) {
                (QueueBackend::Scheduled(s), Some(prof)) => {
                    s.storage.release_vm(&self.vm, prof);
                }
                (QueueBackend::Microsequence(ms), _) => {
                    ms.release_vm(&self.vm);
                }
                _ => {}
            }
        }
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
