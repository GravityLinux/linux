// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Cold GPU firmware bringup, RTKit management, and clean teardown across all
//! five Apple AGX families:
//! - [`g13_g14`]: M1/M2 (`G13`/`G14`, pinned `13.5.0`)
//! - [`g16g`]: Base M4 (`G16G`, Apple9 microsequence)
//! - [`g16_sched`]: M4 Pro/Max (`G16S`/`G16C`, single-ASC wrapped scheduled)
//! - [`g17_dual`]: A18 Pro / MacBook Neo (`G17P`) and M5 (`G17G`, dual-ASC direct scheduled)

#![expect(dead_code)]

mod g13_g14;
mod g16_sched;
mod g16g;
mod g17_dual;

use core::{
    marker::PhantomPinned,
    ptr,
    sync::atomic::{
        AtomicBool,
        AtomicU64,
        Ordering, //
    },
};

use kernel::{
    bindings,
    device::{
        Bound,
        Device, //
    },
    io::{
        IoSysMap,
        Region, //
    },
    platform,
    prelude::*,
    soc::apple::rtkit,
    sync::{
        aref::ARef,
        new_spinlock,
        new_spinlock_irq,
        Arc,
        SpinLock,
        SpinLockIrq, //
    },
    task::{
        TASK_NORMAL,
        TASK_UNINTERRUPTIBLE, //
    },
    time::{
        delay::fsleep,
        Delta,
        Instant,
        Monotonic, //
    },
    types::{
        ForeignOwnable,
        Opaque, //
    },
};

use crate::{
    channel::{
        ChannelDesc,
        OuterTxChannel,
        RingCursors, //
    },
    control::ControlChannel,
    driver::{
        AscIoMem,
        SgxIoMem, //
    },
    dt::{
        DeviceTreeConfig,
        MemoryRegion, //
    },
    fw::{
        control::{
            CloseContextMsg,
            ExpectedOperandReceipt,
            OperandPoolRequest,
            RxReport, //
        },
        initdata::FirmwareRole,
        proto::{
            encode_control_kick,
            encode_enable_processing,
            encode_work_kick,
            layout,
            ChannelIndex,
            FwReplyOpcode,
            QueuePriority,
            RtkitEndpoint,
            Stage, //
        },
        queue::OuterRingSlot,
        render::ParameterDescriptor, //
    },
    hw::{
        regs::uat,
        ChipAbi,
        ChipConfig,
        HardwareId,
        OperandBankFormat,
        TimestampSpec,
        UpperRootPolicy, //
    },
    mem::{
        dsb_sy,
        tlbi_vmalle1os,
        CachedFwPtr,
        FirmwareMemory,
        ReservedMem, //
    },
    pgtable::FirmwarePageTables,
    rx::{
        PeerRxChannels,
        RxDrainStats,
        RxDrainer, //
    }, //
};

/// Host-to-firmware handoff magic written at `handoff + 0x00` during cold boot.
pub(super) const HANDOFF_COLD_MAGIC: u64 = 0x4b1d_0000_0000_0002;
/// Handoff sentinel offset `+0x18` (`u32::MAX`) and clear word `+0x640`.
pub(super) const HANDOFF_SENTINEL_OFFSET: u64 = 0x18;
pub(super) const HANDOFF_CLEAR_OFFSET: u64 = 0x640;

/// Boot-time polling timeout for firmware `InitData` ACK and opening control
/// retirement (10 seconds).
pub(super) const BOOT_TIMEOUT_MS: i64 = 10_000;

/// Zero-allocation stack-resident batch of unmapped firmware DMA page addresses
/// flushed together behind one `tlbi_vmalle1os()` shootdown.
pub(crate) struct FwUnmapBatch {
    pas: [u64; 64],
    len: usize,
}

impl FwUnmapBatch {
    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            pas: [0u64; 64],
            len: 0,
        }
    }

    #[inline]
    fn push_or_flush(&mut self, mem: &mut FirmwareMemory, pa: u64) {
        if self.len == self.pas.len() {
            self.flush_with_mem(mem);
        }
        self.pas[self.len] = pa;
        self.len += 1;
    }

    #[inline]
    fn flush_with_mem(&mut self, mem: &mut FirmwareMemory) {
        if self.len == 0 {
            return;
        }
        tlbi_vmalle1os();
        for &pa in &self.pas[..self.len] {
            mem.free_dma(pa);
        }
        self.len = 0;
    }
}

/// Generation-agnostic firmware lifecycle hooks invoked by shared `pool/` and
/// `transport/` codepaths without branching on chip names.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum FwLifecycleHook {
    /// Invoked once before the first 3D render submission on this session.
    BeforeFirstRender,
    /// Invoked before the first mid-render TVB growth when `CompactTvbSpec::first_grow_maint` is set.
    BeforeTvbFirstGrow,
    /// Invoked after a 3D render flight reaches full TA+FR ring/channel quiescence.
    AfterRenderQuiesce {
        is_first_opening: bool,
        global_ordinal: u32,
    },
}

/// Per-family runtime boot state hidden inside [`FirmwareSession`].
pub(super) enum BootState {
    G13G14,
    MicroseqG16G,
    ScheduledG16 {
        policy_directory: Option<u64>,
        render_activated: bool,
        render_ordinal: u32,
    },
    ScheduledG17 {
        render_ordinal: u32,
        lifetime_tick_seq: u32,
    },
}

/// Crashlog buffer wrapper implementing [`rtkit::Buffer`] over the ASC's own
/// bootloader-reserved `"firmware"` / `"firmware-secondary"` carveout.
pub(super) struct CrashlogBuffer {
    mem: ReservedMem,
    offset: usize,
    size: usize,
    iova: usize,
}

impl rtkit::Buffer for CrashlogBuffer {
    fn iova(&self) -> Result<usize> {
        Ok(self.iova)
    }

    fn buf(&mut self) -> Result<IoSysMap<'_, Region>> {
        self.mem.as_iosys_map(self.offset, self.size)
    }
}

/// Shared IRQ-to-scheduler wakeup hub signalled directly from
/// [`AscRtkitOps::recv_message_early`] on every ASC `Notify` interrupt.
#[pin_data]
pub(crate) struct AscNotifyHub {
    seq: AtomicU64,
    #[pin]
    wq: Opaque<bindings::wait_queue_head>,
    #[pin]
    completion_dwork: SpinLockIrq<Option<*mut bindings::delayed_work>>,
    #[pin]
    _pin: PhantomPinned,
}

// SAFETY: `wait_queue_head` is internally spinlock-synchronized, `completion_dwork`
// is guarded by an IRQ-disabling `SpinLockIrq` and cleared before teardown, and
// both `__wake_up` and `mod_delayed_work_on` are hard-IRQ safe.
unsafe impl Send for AscNotifyHub {}
unsafe impl Sync for AscNotifyHub {}

impl AscNotifyHub {
    pub(super) fn new() -> Result<Arc<Self>> {
        let key = kernel::static_lock_class!();
        Arc::pin_init(
            pin_init!(Self {
                seq: AtomicU64::new(0),
                wq <- Opaque::ffi_init(|slot| {
                    // SAFETY: `slot` is valid for the pinned lifetime of `AscNotifyHub`
                    // and both name and lock class key are `'static`.
                    unsafe {
                        bindings::__init_waitqueue_head(
                            slot,
                            c"gravity_asc_notify".as_char_ptr(),
                            key.as_ptr(),
                        );
                    }
                }),
                completion_dwork <- new_spinlock_irq!(None, "gravity_notify_hook"),
                _pin: PhantomPinned,
            }),
            GFP_KERNEL,
        )
    }

    /// Register a pinned `delayed_work` to be kicked at zero delay from hard IRQ
    /// context on every ASC `Notify` or crash event.
    ///
    /// # Safety
    ///
    /// `dwork` must remain valid and pinned until [`Self::unregister_completion_work`]
    /// returns.
    pub(crate) unsafe fn register_completion_work(&self, dwork: *mut bindings::delayed_work) {
        *self.completion_dwork.lock() = Some(dwork);
    }

    /// Unregister the completion `delayed_work` so no subsequent IRQ can enqueue it.
    pub(crate) fn unregister_completion_work(&self) {
        *self.completion_dwork.lock() = None;
    }

    #[inline]
    pub(super) fn signal(&self) {
        self.seq.fetch_add(1, Ordering::Release);
        // SAFETY: `wq` was initialized in `AscNotifyHub::new` and stays pinned.
        unsafe {
            bindings::__wake_up(self.wq.get(), TASK_NORMAL, 0, ptr::null_mut());
        }
        let guard = self.completion_dwork.lock();
        if let Some(dwork) = *guard {
            // SAFETY: `dwork` is valid while registered under `completion_dwork`
            // (unregistered before `cancel_delayed_work_sync` in teardown), and
            // `mod_delayed_work_on` is safe from hard IRQ context.
            unsafe {
                bindings::mod_delayed_work_on(
                    bindings::wq_misc_consts_WORK_CPU_UNBOUND as core::ffi::c_int,
                    bindings::system_highpri_wq,
                    dwork,
                    0,
                );
            }
        }
    }

    #[inline]
    pub(super) fn seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    pub(super) fn wait_timeout_ns(
        &self,
        seen_seq: u64,
        timeout_ns: i64,
        crashed: impl Fn() -> bool,
    ) -> bool {
        if self.seq() != seen_seq || crashed() {
            return true;
        }
        let wait = Opaque::<bindings::wait_queue_entry>::uninit();
        // SAFETY: `wait` is stack-allocated for the duration of this call.
        unsafe { bindings::init_wait(wait.get()) };
        // SAFETY: `self.wq` is pinned/initialized and `wait` is initialized.
        unsafe {
            bindings::prepare_to_wait(self.wq.get(), wait.get(), TASK_UNINTERRUPTIBLE);
        }
        if self.seq() == seen_seq && !crashed() {
            let mut expires: bindings::ktime_t = timeout_ns;
            // SAFETY: Thread state is `TASK_UNINTERRUPTIBLE` on `self.wq`, so any
            // concurrent `signal()` sets `TASK_RUNNING` before we sleep.
            unsafe {
                bindings::schedule_hrtimeout_range(
                    &mut expires,
                    10_000,
                    bindings::hrtimer_mode_HRTIMER_MODE_REL,
                );
            }
        }
        // SAFETY: Matches `prepare_to_wait` above.
        unsafe { bindings::finish_wait(self.wq.get(), wait.get()) };
        self.seq() != seen_seq || crashed()
    }
}

/// Shared callback state attached to one [`rtkit::RtKit`] ASC instance.
pub(super) struct AscPeerData {
    pub(super) dev: ARef<platform::Device>,
    pub(super) role: FirmwareRole,
    pub(super) name: &'static CStr,
    pub(super) firmware_region: MemoryRegion,
    pub(super) crashed: AtomicBool,
    pub(super) acknowledged: AtomicBool,
    pub(super) last_message: AtomicU64,
    pub(super) notify_count: AtomicU64,
    pub(super) notify_hub: Arc<AscNotifyHub>,
}

pub(super) struct AscRtkitOps;

#[vtable]
impl rtkit::Operations for AscRtkitOps {
    const QUIRKS: rtkit::Quirks = rtkit::Quirks::EARLY_CRASHLOG;

    type Data = Arc<AscPeerData>;
    type Buffer = CrashlogBuffer;

    fn crashed(data: <Self::Data as ForeignOwnable>::Borrowed<'_>, crashlog: Option<&[u8]>) {
        data.crashed.store(true, Ordering::Release);
        data.notify_hub.signal();
        dev_err!(
            data.dev.as_ref(),
            "gravity: {} ASC crashed (crashlog {} bytes)\n",
            data.name,
            crashlog.map_or(0, |b| b.len())
        );
    }

    fn recv_message_early(
        data: <Self::Data as ForeignOwnable>::Borrowed<'_>,
        endpoint: u8,
        message: u64,
    ) -> bool {
        if endpoint == RtkitEndpoint::Firmware as u8
            && matches!(FwReplyOpcode::from_msg(message), Some(FwReplyOpcode::Notify))
        {
            data.last_message.store(message, Ordering::Release);
            data.notify_count.fetch_add(1, Ordering::Relaxed);
            data.notify_hub.signal();
            return true;
        }
        false
    }

    fn shmem_alloc(
        data: <Self::Data as ForeignOwnable>::Borrowed<'_>,
        size: usize,
    ) -> Result<Self::Buffer> {
        dev_warn!(
            data.dev.as_ref(),
            "gravity: {} unexpected RTKit shmem_alloc request size={:#x}\n",
            data.name,
            size
        );
        Err(EINVAL)
    }

    fn shmem_map(
        data: <Self::Data as ForeignOwnable>::Borrowed<'_>,
        address: usize,
        size: usize,
    ) -> Result<Self::Buffer> {
        let addr_u64 = address as u64;
        let region_size = usize::try_from(data.firmware_region.size).map_err(|_| EINVAL)?;
        let offset = match addr_u64
            .checked_sub(data.firmware_region.base)
            .and_then(|v| usize::try_from(v).ok())
        {
            Some(off) if size > 0 && off.checked_add(size).is_some_and(|e| e <= region_size) => off,
            _ => {
                dev_warn!(
                    data.dev.as_ref(),
                    "gravity: {} RTKit shmem_map out of range: addr={:#x} size={:#x} region={:#x}+{:#x}\n",
                    data.name,
                    address,
                    size,
                    data.firmware_region.base,
                    data.firmware_region.size
                );
                return Err(EINVAL);
            }
        };
        let mem = ReservedMem::map(data.firmware_region)?;
        dev_info!(
            data.dev.as_ref(),
            "gravity: {} mapped RTKit shmem {:#x}+{:#x}\n",
            data.name,
            address,
            size
        );
        Ok(CrashlogBuffer {
            mem,
            offset,
            size,
            iova: address,
        })
    }

    fn recv_message(
        data: <Self::Data as ForeignOwnable>::Borrowed<'_>,
        endpoint: u8,
        message: u64,
    ) {
        data.last_message.store(message, Ordering::Release);
        if endpoint == RtkitEndpoint::Firmware as u8 {
            match FwReplyOpcode::from_msg(message) {
                Some(FwReplyOpcode::InitDataAck) => {
                    data.acknowledged.store(true, Ordering::Release);
                    data.notify_hub.signal();
                    dev_info!(
                        data.dev.as_ref(),
                        "gravity: {} received InitDataAck ({:#018x})\n",
                        data.name,
                        message
                    );
                    return;
                }
                Some(FwReplyOpcode::Notify) => {
                    let n = data.notify_count.fetch_add(1, Ordering::Relaxed) + 1;
                    if n <= 4 || n.is_power_of_two() {
                        dev_dbg!(
                            data.dev.as_ref(),
                            "gravity: {} notify #{} ({:#018x})\n",
                            data.name,
                            n,
                            message
                        );
                    }
                    return;
                }
                None => {}
            }
        }
        dev_info!(
            data.dev.as_ref(),
            "gravity: {} ep {:#x} msg {:#018x}\n",
            data.name,
            endpoint,
            message
        );
    }
}

/// One managed ASC coprocessor (`primary` on all chips, plus `secondary` on
/// dual-ASC `G17P`/`G17G`).
pub(super) struct AscPeer {
    pub(super) rtkit: Pin<KBox<rtkit::RtKit<AscRtkitOps>>>,
    pub(super) data: Arc<AscPeerData>,
    pub(super) started: bool,
}

/// Retired firmware timestamp-aperture mapping awaiting PTE unmap + TLBI.
struct RetiredTsMapping {
    va: u64,
    len: usize,
    _sgt_pin: Option<kernel::drm::gem::shmem::PinnedSGTable<crate::gem::BoData>>,
    _bo: Option<ARef<crate::gem::Bo>>,
}

/// Deferred firmware DMA/VA release entry (e.g. `G17G` destroyed queue work
/// slots & scratch arrays, which lack a synchronous `CloseContext` opcode and
/// are reclaimed after a 1000 ms safety cooldown).
struct DeferredFwRelease {
    scheduled_at: Instant<Monotonic>,
    delay_ms: i64,
    fw_unmaps: KVec<(u64, usize)>,
    ctx0_unmaps: KVec<(u64, usize)>,
    free_vas: KVec<(u64, u64)>,
}

/// Lock-leaf retirement queue fed by [`TimestampAlias::drop`] without taking
/// the [`FirmwareSession`] mutex.
#[pin_data]
pub(crate) struct TimestampRetireQueue {
    #[pin]
    entries: SpinLock<KVec<RetiredTsMapping>>,
}

impl TimestampRetireQueue {
    fn new() -> Result<Arc<Self>> {
        Arc::pin_init(
            pin_init!(Self {
                entries <- new_spinlock!(KVec::new()),
            }),
            GFP_KERNEL,
        )
        .map_err(Into::into)
    }
}

/// Live mapping of a userspace timestamp BO into the firmware timestamp
/// aperture (`TimestampSpec::FirmwareAperture`).
///
/// Cloning the `Arc<TimestampAlias>` onto in-flight GPU work guarantees the
/// firmware PTEs and backing shmem BO stay pinned until both `OP_UNBIND` and
/// every referencing flight have retired.
pub(crate) struct TimestampAlias {
    fw_base_va: u64,
    page_off: u64,
    map_len: usize,
    sgt_pin: Option<kernel::drm::gem::shmem::PinnedSGTable<crate::gem::BoData>>,
    bo: Option<ARef<crate::gem::Bo>>,
    retire_queue: Arc<TimestampRetireQueue>,
}

impl TimestampAlias {
    /// Resolve the firmware high VA for an 8-byte timestamp at `bo_offset`.
    #[inline]
    pub(crate) fn va_for_offset(&self, bo_offset: u64) -> Option<u64> {
        let rel = bo_offset.checked_sub(self.page_off)?;
        let end = rel.checked_add(8)?;
        if end <= (self.map_len as u64) {
            self.fw_base_va.checked_add(rel)
        } else {
            None
        }
    }
}

impl Drop for TimestampAlias {
    fn drop(&mut self) {
        let mut q = self.retire_queue.entries.lock();
        // Capacity is pre-reserved at allocation time; `push_within_capacity`
        // never allocates and never sleeps.
        let _ = q.push_within_capacity(RetiredTsMapping {
            va: self.fw_base_va,
            len: self.map_len,
            _sgt_pin: self.sgt_pin.take(),
            _bo: self.bo.take(),
        });
    }
}

/// First-fit virtual address allocator for `TimestampSpec::FirmwareAperture`.
struct TimestampAperture {
    base_va: u64,
    size: u64,
    align: u64,
    allocated: KVec<(u64, u64)>,
}

impl TimestampAperture {
    fn from_spec(spec: TimestampSpec) -> Self {
        match spec {
            TimestampSpec::FirmwareAperture {
                base_va,
                size,
                align_required,
            } => Self {
                base_va,
                size,
                align: align_required.max(uat::PAGE_SIZE as u64),
                allocated: KVec::new(),
            },
            TimestampSpec::HostTickWriteback { .. } => Self {
                base_va: 0,
                size: 0,
                align: uat::PAGE_SIZE as u64,
                allocated: KVec::new(),
            },
        }
    }

    fn alloc(&mut self, len: u64) -> Result<u64> {
        if self.size == 0 || len == 0 || len > self.size {
            return Err(ENOSPC);
        }
        let end_limit = self.base_va.checked_add(self.size).ok_or(ENOSPC)?;
        let align_mask = self.align - 1;
        let mut cand = (self.base_va + align_mask) & !align_mask;
        let mut insert_idx = self.allocated.len();
        for (i, &(r_va, r_len)) in self.allocated.iter().enumerate() {
            if cand.checked_add(len).is_some_and(|e| e <= r_va) {
                insert_idx = i;
                break;
            }
            let next = r_va.saturating_add(r_len);
            if next > cand {
                cand = (next + align_mask) & !align_mask;
            }
        }
        if cand.checked_add(len).is_none_or(|e| e > end_limit) {
            return Err(ENOSPC);
        }
        self.allocated.push((cand, len), GFP_KERNEL)?;
        let mut i = self.allocated.len() - 1;
        while i > insert_idx {
            self.allocated.swap(i - 1, i);
            i -= 1;
        }
        Ok(cand)
    }

    fn free(&mut self, va: u64) {
        if let Some(idx) = self.allocated.iter().position(|&(r_va, _)| r_va == va) {
            let _ = self.allocated.remove(idx);
        }
    }
}

/// Live GPU firmware session owning RTKit coprocessor peer(s), firmware UAT
/// page tables, backing DMA memory, outer TX channels, serialized control
/// channel, and non-blocking RX drainer.
pub(crate) struct FirmwareSession {
    pub(super) chip: &'static ChipConfig,
    pub(super) notify_hub: Arc<AscNotifyHub>,
    pub(super) peers: KVec<AscPeer>,
    pub(super) mem: Option<FirmwareMemory>,
    pub(super) pt: Option<FirmwarePageTables>,
    pub(super) work_tx: [OuterTxChannel; ChannelIndex::WORK_TX_COUNT],
    pub(super) control: ControlChannel,
    pub(super) control_secondary: Option<ControlChannel>,
    pub(super) rx: RxDrainer,
    pub(super) hwdata_bundle_va: u64,
    pub(super) pb_table_va: u64,
    pub(super) stage_stats_va: [u64; 3],
    pub(super) core_mask: u64,
    pub(super) state: BootState,
    installed_user_roots: [(u64, u64); 64],
    outer_prod_total: [u64; ChannelIndex::WORK_TX_COUNT],
    outer_read_total: [u64; ChannelIndex::WORK_TX_COUNT],
    outer_done_total: [u64; ChannelIndex::WORK_TX_COUNT],
    outer_last_read: [u8; ChannelIndex::WORK_TX_COUNT],
    outer_last_done: [u8; ChannelIndex::WORK_TX_COUNT],
    control_totals_init: bool,
    control_last_read: u8,
    control_last_done: u8,
    control_last_prod: u8,
    control_read_total: u64,
    control_done_total: u64,
    control_prod_total: u64,
    compute_aux_counter: u32,
    render_aux_counter: u32,
    pending_work_reports: KVec<RxReport>,
    ts_aperture: TimestampAperture,
    ts_retire_queue: Arc<TimestampRetireQueue>,
    deferred_releases: KVec<DeferredFwRelease>,
}

impl FirmwareSession {
    /// Cold-boot the GPU firmware for `chip`, complete the `InitData` ACK and
    /// opening control handshake, drain initial RX reports/credits, and return
    /// a live [`FirmwareSession`].
    pub(crate) fn boot(
        pdev: &platform::Device<Bound>,
        chip: &'static ChipConfig,
        dt: &DeviceTreeConfig,
        hw_id: &HardwareId,
        sgx_io: &SgxIoMem<'_>,
        asc_primary: &AscIoMem<'_>,
        asc_secondary: Option<&AscIoMem<'_>>,
    ) -> Result<KBox<Self>> {
        Self::boot_with_hub(pdev, chip, dt, hw_id, sgx_io, asc_primary, asc_secondary, None)
    }

    pub(crate) fn boot_with_hub(
        pdev: &platform::Device<Bound>,
        chip: &'static ChipConfig,
        dt: &DeviceTreeConfig,
        hw_id: &HardwareId,
        sgx_io: &SgxIoMem<'_>,
        asc_primary: &AscIoMem<'_>,
        asc_secondary: Option<&AscIoMem<'_>>,
        notify_hub: Option<Arc<AscNotifyHub>>,
    ) -> Result<KBox<Self>> {
        let mut session = match chip.abi {
            ChipAbi::G13G
            | ChipAbi::G13S
            | ChipAbi::G13C
            | ChipAbi::G13D
            | ChipAbi::G14G
            | ChipAbi::G14S
            | ChipAbi::G14C
            | ChipAbi::G14D => g13_g14::boot_g13_g14(pdev, chip, dt, hw_id, sgx_io, asc_primary)?,
            ChipAbi::G16G => g16g::boot_g16g(pdev, chip, dt, hw_id, sgx_io, asc_primary)?,
            ChipAbi::G16S | ChipAbi::G16C => {
                g16_sched::boot_g16_sched(pdev, chip, dt, hw_id, sgx_io, asc_primary)?
            }
            ChipAbi::G17P => g17_dual::boot_g17p(
                pdev,
                chip,
                dt,
                hw_id,
                sgx_io,
                asc_primary,
                asc_secondary.ok_or(ENODEV)?,
            )?,
            ChipAbi::G17G => g17_dual::boot_g17g_with_hub(
                pdev,
                chip,
                dt,
                hw_id,
                sgx_io,
                asc_primary,
                asc_secondary.ok_or(ENODEV)?,
                notify_hub,
            )?,
            ChipAbi::G17S => g17_dual::boot_g17s(
                pdev,
                chip,
                dt,
                hw_id,
                sgx_io,
                asc_primary,
                asc_secondary.ok_or(ENODEV)?,
            )?,
            ChipAbi::G17C => g17_dual::boot_g17c(
                pdev,
                chip,
                dt,
                hw_id,
                sgx_io,
                asc_primary,
                asc_secondary.ok_or(ENODEV)?,
            )?,
        };
        session.cache_channel_ptrs();
        Ok(session)
    }

    /// Cache direct CPU pointers for all session-lifetime TX/control/RX cursors.
    fn cache_channel_ptrs(&mut self) {
        let (Some(mem), Some(pt)) = (self.mem.as_ref(), self.pt.as_ref()) else {
            return;
        };
        for ch in self.work_tx.iter_mut() {
            ch.cache_ptrs(mem, pt);
        }
        self.control.cache_ptrs(mem, pt);
        if let Some(ref mut ctrl2) = self.control_secondary {
            ctrl2.cache_ptrs(mem, pt);
        }
        self.rx.cache_ptrs(mem, pt);
    }

    /// Cache a direct CPU pointer to `len` contiguous firmware-RAM bytes at `va`.
    pub(crate) fn cache_fw_bytes(&self, va: u64, len: usize) -> CachedFwPtr {
        if va == 0 || len == 0 {
            return CachedFwPtr::empty();
        }
        let Ok(pa) = self.translate_fw_contiguous(va, len) else {
            return CachedFwPtr::empty();
        };
        let Some(mem) = self.mem.as_ref() else {
            return CachedFwPtr::empty();
        };
        match mem.phys_ptr(pa, len) {
            Ok(p) => CachedFwPtr::from_raw(p.cast_mut()),
            Err(_) => CachedFwPtr::empty(),
        }
    }

    /// Cache a direct CPU pointer to a 4-byte-aligned firmware `u32` word at `va`.
    #[inline]
    pub(crate) fn cache_fw_u32(&self, va: u64) -> CachedFwPtr {
        if va == 0 || (va & 3) != 0 {
            return CachedFwPtr::empty();
        }
        self.cache_fw_bytes(va, 4)
    }

    /// Cache a direct CPU pointer to an 8-byte-aligned firmware `u64` word at `va`.
    #[inline]
    pub(crate) fn cache_fw_u64(&self, va: u64) -> CachedFwPtr {
        if va == 0 || (va & 7) != 0 {
            return CachedFwPtr::empty();
        }
        self.cache_fw_bytes(va, 8)
    }

    /// Read a firmware `u32` via a cached direct pointer, falling back to `va`.
    #[inline]
    pub(crate) fn read_cached_u32(&self, ptr: CachedFwPtr, fallback_va: u64) -> Result<u32> {
        match ptr.read_u32_fast() {
            Some(v) => Ok(v),
            None => self.read_fw_u32(fallback_va),
        }
    }

    /// Read a firmware `u64` via a cached direct pointer, falling back to `va`.
    #[inline]
    pub(crate) fn read_cached_u64(&self, ptr: CachedFwPtr, fallback_va: u64) -> Result<u64> {
        match ptr.read_u64_fast() {
            Some(v) => Ok(v),
            None => self.read_fw_u64(fallback_va),
        }
    }

    /// Read contiguous bytes via a cached direct pointer, falling back to `va`.
    #[inline]
    pub(crate) fn read_cached_bytes(
        &self,
        ptr: CachedFwPtr,
        fallback_va: u64,
        dst: &mut [u8],
    ) -> Result {
        if ptr.read_bytes_fast(dst) {
            Ok(())
        } else {
            self.read_fw_bytes(fallback_va, dst)
        }
    }

    /// Unmap and reclaim any dropped [`TimestampAlias`] firmware mappings.
    pub(crate) fn reap_retired_timestamps(&mut self) {
        let drained = {
            let mut q = self.ts_retire_queue.entries.lock();
            if q.is_empty() {
                return;
            }
            let cap = q.capacity();
            let mut empty = KVec::new();
            let _ = empty.reserve(cap, GFP_NOWAIT);
            core::mem::replace(&mut *q, empty)
        };
        let mut unmapped_any = false;
        if let (Some(mem), Some(pt)) = (self.mem.as_mut(), self.pt.as_ref()) {
            for item in drained.iter() {
                let _ = pt.unmap_fw_range_with(mem, item.va, item.len, |_, _| {});
                self.ts_aperture.free(item.va);
                unmapped_any = true;
            }
        }
        if unmapped_any {
            tlbi_vmalle1os();
        }
        drop(drained);
    }

    /// Map `[offset, offset + range)` of a userspace timestamp BO directly into
    /// the firmware timestamp aperture (`TimestampSpec::FirmwareAperture`).
    ///
    /// Returns `Ok(None)` on chips using `HostTickWriteback` or if the 64 MiB
    /// aperture is temporarily full (caller falls back to host `vmap` writeback).
    pub(crate) fn map_timestamp_bo(
        &mut self,
        dev: &Device<Bound>,
        bo: ARef<crate::gem::Bo>,
        offset: u64,
        range: u64,
    ) -> Result<Option<Arc<TimestampAlias>>> {
        if !matches!(self.chip.timestamp, TimestampSpec::FirmwareAperture { .. }) {
            return Ok(None);
        }
        self.reap_retired_timestamps();

        let page_mask = uat::PAGE_OFFSET_MASK;
        let page_off = offset & !page_mask;
        let end = offset.checked_add(range).ok_or(EINVAL)?;
        let page_end = end
            .checked_add(page_mask)
            .ok_or(EINVAL)?
            & !page_mask;
        let map_len_u64 = page_end.checked_sub(page_off).ok_or(EINVAL)?;
        let map_len = usize::try_from(map_len_u64).map_err(|_| EINVAL)?;
        if map_len == 0 {
            return Err(EINVAL);
        }

        // Pre-reserve a retirement slot BEFORE mapping so `TimestampAlias::drop`
        // can never fail under OOM.
        {
            let mut q = self.ts_retire_queue.entries.lock();
            let needed = self.ts_aperture.allocated.len().saturating_add(1);
            if q.capacity() < needed {
                let extra = needed - q.len();
                q.reserve(extra, GFP_KERNEL)?;
            }
        }

        let fw_base_va = match self.ts_aperture.alloc(map_len_u64) {
            Ok(va) => va,
            Err(_) => return Ok(None),
        };

        let sgt_pin = match bo.pin_sg_table(dev) {
            Ok(p) => p,
            Err(e) => {
                self.ts_aperture.free(fw_base_va);
                return Err(e);
            }
        };
        let sgt = match sgt_pin.as_sg_table(dev) {
            Ok(s) => s,
            Err(e) => {
                self.ts_aperture.free(fw_base_va);
                return Err(e);
            }
        };

        let mut mapped_bytes = 0usize;
        let map_res: Result = (|| {
            let mem = self.mem.as_mut().ok_or(ENODEV)?;
            let pt = self.pt.as_ref().ok_or(ENODEV)?;
            let mut skip = page_off;
            let mut remaining = map_len_u64;
            let mut cur_va = fw_base_va;
            for entry in sgt.iter() {
                if remaining == 0 {
                    break;
                }
                let seg_len = entry.dma_len() as u64;
                let seg_addr = entry.dma_address() as u64;
                if (seg_addr & page_mask) != 0 || (seg_len & page_mask) != 0 {
                    return Err(EIO);
                }
                if skip >= seg_len {
                    skip -= seg_len;
                    continue;
                }
                let take_u64 = (seg_len - skip).min(remaining);
                let take = usize::try_from(take_u64).map_err(|_| EINVAL)?;
                let phys = seg_addr.checked_add(skip).ok_or(EIO)?;
                pt.map_fw_range(dev, mem, cur_va, phys, take, uat::PTE_FW_SHARED_RW, false)?;
                cur_va += take_u64;
                mapped_bytes += take;
                remaining -= take_u64;
                skip = 0;
            }
            if remaining != 0 {
                return Err(EINVAL);
            }
            dsb_sy();
            Ok(())
        })();

        if let Err(e) = map_res {
            if mapped_bytes > 0 {
                if let (Some(mem), Some(pt)) = (self.mem.as_mut(), self.pt.as_ref()) {
                    let _ = pt.unmap_fw_range_with(mem, fw_base_va, mapped_bytes, |_, _| {});
                    tlbi_vmalle1os();
                }
            }
            self.ts_aperture.free(fw_base_va);
            return Err(e);
        }

        let alias = Arc::new(
            TimestampAlias {
                fw_base_va,
                page_off,
                map_len,
                sgt_pin: Some(sgt_pin),
                bo: Some(bo),
                retire_queue: self.ts_retire_queue.clone(),
            },
            GFP_KERNEL,
        )?;
        Ok(Some(alias))
    }

    /// Schedule firmware pages and `ctx0` aliases (e.g. `G17G` destroyed queue
    /// work slots and scratch arrays) to be unmapped and reclaimed after
    /// `delay_ms` milliseconds of safety cooldown.
    pub(crate) fn schedule_deferred_release(
        &mut self,
        delay_ms: i64,
        fw_unmaps: KVec<(u64, usize)>,
        ctx0_unmaps: KVec<(u64, usize)>,
        free_vas: KVec<(u64, u64)>,
    ) {
        if fw_unmaps.is_empty() && ctx0_unmaps.is_empty() && free_vas.is_empty() {
            return;
        }
        let scheduled_at = Instant::<Monotonic>::now();
        let _ = self.deferred_releases.push(
            DeferredFwRelease {
                scheduled_at,
                delay_ms,
                fw_unmaps,
                ctx0_unmaps,
                free_vas,
            },
            GFP_KERNEL,
        );
    }

    /// Reclaim any [`DeferredFwRelease`] entries whose cooldown has expired.
    pub(crate) fn reap_deferred_releases(&mut self, slots: &crate::mmu::MmuSlots) {
        if self.deferred_releases.is_empty() || self.has_crashed() {
            return;
        }
        let mut ready: KVec<DeferredFwRelease> = KVec::new();
        let mut i = 0usize;
        while i < self.deferred_releases.len() {
            if self.deferred_releases[i].scheduled_at.elapsed().as_millis()
                >= self.deferred_releases[i].delay_ms
            {
                if let Ok(item) = self.deferred_releases.remove(i) {
                    let _ = ready.push(item, GFP_NOWAIT);
                }
            } else {
                i += 1;
            }
        }
        if ready.is_empty() {
            return;
        }
        let mut batch = FwUnmapBatch::new();
        for item in ready.iter() {
            for &(low_va, len) in item.ctx0_unmaps.iter() {
                self.unmap_ctx0_alias_deferred(low_va, len);
            }
            for &(va, len) in item.fw_unmaps.iter() {
                self.unmap_fw_deferred(va, len, &mut batch);
            }
            for &(va, span) in item.free_vas.iter() {
                let _ = slots.free_fw_va(va, span);
            }
        }
        self.finish_fw_unmap_batch(&mut batch);
    }

    /// Chip configuration for this live firmware session.
    #[inline]
    pub(crate) fn chip(&self) -> &'static ChipConfig {
        self.chip
    }

    #[inline]
    pub(crate) fn hwdata_bundle_va(&self) -> u64 {
        self.hwdata_bundle_va
    }

    #[inline]
    pub(crate) fn stage_stats_va(&self, stage: Stage) -> u64 {
        match stage {
            Stage::Tiling => self.stage_stats_va[0],
            Stage::Fragment => self.stage_stats_va[1],
            Stage::Compute => self.stage_stats_va[2],
        }
    }

    #[inline]
    pub(crate) fn core_mask(&self) -> u64 {
        self.core_mask
    }

    /// Perform one non-blocking RX drain + mandatory credit return pass.
    pub(crate) fn drain_rx(&mut self) -> Result<RxDrainStats> {
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        self.rx.drain(mem, pt, None, None)
    }

    /// Returns `true` if any active ASC peer has reported a firmware crash.
    pub(crate) fn has_crashed(&self) -> bool {
        self.peers
            .iter()
            .any(|p| p.data.crashed.load(Ordering::Acquire))
    }

    /// Mark firmware faulted/unresponsive (e.g. after a GPU job timeout) so no
    /// further work is submitted and hung memory/ASIDs remain quarantined.
    pub(crate) fn mark_crashed(&self) {
        for p in self.peers.iter() {
            p.data.crashed.store(true, Ordering::Release);
        }
        self.notify_hub.signal();
    }

    /// Clone the shared IRQ wakeup hub for registering async completion work.
    #[inline]
    pub(crate) fn notify_hub(&self) -> Arc<AscNotifyHub> {
        self.notify_hub.clone()
    }

    /// Snapshot the monotonic ASC `Notify` interrupt sequence counter.
    #[inline]
    pub(crate) fn notify_seq(&self) -> u64 {
        self.notify_hub.seq()
    }

    /// Sleep until any ASC fires a new `Notify` IRQ (sequence advances past
    /// `seen_seq`), crashes, or `timeout_ns` elapses.
    #[inline]
    pub(crate) fn wait_for_notify(&self, seen_seq: u64, timeout_ns: i64) -> bool {
        self.notify_hub
            .wait_timeout_ns(seen_seq, timeout_ns, || self.has_crashed())
    }

    /// Send a raw message on `endpoint` to peer `peer_idx` (`0` = primary).
    pub(crate) fn send_rtkit(&mut self, peer_idx: usize, endpoint: u8, message: u64) -> Result {
        dsb_sy();
        self.peers
            .get_mut(peer_idx)
            .ok_or(EINVAL)?
            .rtkit
            .as_mut()
            .send_message(endpoint, message)
    }

    /// Access the primary serialized control channel.
    #[inline]
    pub(crate) fn control(&self) -> ControlChannel {
        self.control
    }

    /// Access an outer work TX channel (`0..12`).
    #[inline]
    pub(crate) fn work_tx(&self, idx: usize) -> Result<OuterTxChannel> {
        self.work_tx.get(idx).copied().ok_or(EINVAL)
    }

    /// Allocate zeroed coherent DMA pages and map them into firmware high VA
    /// `[va, va + len)`, mirroring `L0[2..64]` to ASC1 on dual-ASC chips.
    pub(crate) fn alloc_and_map_fw(
        &mut self,
        dev: &Device<Bound>,
        va: u64,
        len: usize,
        pte_flags: u64,
    ) -> Result {
        if len == 0 || (va & uat::PAGE_OFFSET_MASK) != 0 || (len & (uat::PAGE_SIZE - 1)) != 0 {
            return Err(EINVAL);
        }
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        const MAX_CHUNK: usize = uat::PAGE_SIZE;
        let mut off = 0usize;
        while off < len {
            let chunk = (len - off).min(MAX_CHUNK);
            let pa = mem.alloc_dma(dev, chunk)?;
            pt.map_fw_range(dev, mem, va + off as u64, pa, chunk, pte_flags, false)?;
            off += chunk;
        }
        dsb_sy();
        Ok(())
    }

    /// Alias already-mapped firmware high pages `[high_va, high_va + len)` into
    /// context `0` low VA `[low_va, low_va + len)` and invalidate GPU TLBs.
    pub(crate) fn alias_fw_to_ctx0(
        &mut self,
        dev: &Device<Bound>,
        low_va: u64,
        high_va: u64,
        len: usize,
        pte_flags: u64,
    ) -> Result {
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        pt.alias_fw_to_ctx(dev, mem, 0, low_va, high_va, len, pte_flags)?;
        tlbi_vmalle1os();
        Ok(())
    }

    /// Unmap `[va, va + len)` from the firmware high page table, reclaim all
    /// backing DMA chunks allocated for it, and shoot down GPU TLBs without
    /// performing any heap allocation (strictly OOM-safe).
    pub(crate) fn unmap_and_free_fw(&mut self, va: u64, len: usize) {
        if va == 0 || len == 0 {
            return;
        }
        let mut batch = FwUnmapBatch::new();
        self.unmap_fw_deferred(va, len, &mut batch);
        self.finish_fw_unmap_batch(&mut batch);
    }

    /// Unmap firmware high-VA pages without heap allocation, flushing the
    /// stack-resident DMA reclaim batch whenever it fills.
    pub(crate) fn unmap_fw_deferred(&mut self, va: u64, len: usize, batch: &mut FwUnmapBatch) {
        if va == 0 || len == 0 {
            return;
        }
        let (Some(mem), Some(pt)) = (self.mem.as_mut(), self.pt.as_ref()) else {
            return;
        };
        let _ = pt.unmap_fw_range_with(mem, va, len, |m, pa| {
            batch.push_or_flush(m, pa);
        });
    }

    /// Unmap a `ctx0` low-VA alias without issuing a TLBI yet.
    pub(crate) fn unmap_ctx0_alias_deferred(&mut self, low_va: u64, len: usize) {
        if low_va == 0 || len == 0 {
            return;
        }
        let (Some(mem), Some(pt)) = (self.mem.as_mut(), self.pt.as_ref()) else {
            return;
        };
        let _ = pt.unmap_ctx_range(mem, 0, low_va, len);
    }

    /// Issue one firmware-space TLB invalidation and free any remaining
    /// deferred DMA pages in `batch`.
    pub(crate) fn finish_fw_unmap_batch(&mut self, batch: &mut FwUnmapBatch) {
        if let Some(mem) = self.mem.as_mut() {
            if batch.len > 0 {
                batch.flush_with_mem(mem);
            } else {
                tlbi_vmalle1os();
            }
        }
    }

    /// Unmap a `ctx0` low-VA alias `[low_va, low_va + len)` and shoot down GPU TLBs.
    pub(crate) fn unmap_ctx0_alias(&mut self, low_va: u64, len: usize) {
        if low_va == 0 || len == 0 {
            return;
        }
        let (Some(mem), Some(pt)) = (self.mem.as_mut(), self.pt.as_ref()) else {
            return;
        };
        if pt.unmap_ctx_range(mem, 0, low_va, len).is_ok() {
            tlbi_vmalle1os();
        }
    }

    /// Read raw `(ttb0, ttb1)` words from `TTBAT[slot]` for fault diagnostics.
    pub(crate) fn read_ttbat_entry(&self, slot: u16) -> Result<(u64, u64)> {
        if usize::from(slot) >= uat::MAX_CONTEXTS {
            return Err(EINVAL);
        }
        let mem = self.mem.as_ref().ok_or(ENODEV)?;
        let at = mem.ttbs_base() + u64::from(slot) * (uat::TTBAT_ENTRY_SIZE as u64);
        Ok((mem.read_phys_u64(at)?, mem.read_phys_u64(at + 8)?))
    }

    /// Install a user VM's L0 page-table root(s) into `TTBAT[asid]` according to
    /// `chip.uat.upper_root`.
    pub(crate) fn ensure_user_context(
        &mut self,
        dev: &Device<Bound>,
        asid: u16,
        user_ttbr0_pa: u64,
        vm_upper_ttbr1_pa: Option<u64>,
        force_update: bool,
    ) -> Result {
        let resolved_ttbr1 = match self.chip.uat.upper_root {
            UpperRootPolicy::None => None,
            UpperRootPolicy::SharedKernelRoot => {
                let pt = self.pt.as_ref().ok_or(ENODEV)?;
                Some(pt.fw_root_phys())
            }
            UpperRootPolicy::PerVmUpperTable { .. } => vm_upper_ttbr1_pa,
        };
        let key = (user_ttbr0_pa, resolved_ttbr1.unwrap_or(0));
        let idx = usize::from(asid);
        let _ = force_update;
        if idx < self.installed_user_roots.len()
            && self.installed_user_roots[idx] == key
            && user_ttbr0_pa != 0
        {
            return Ok(());
        }
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        pt.install_user_context(dev, mem, asid, user_ttbr0_pa, resolved_ttbr1)?;
        if idx < self.installed_user_roots.len() {
            self.installed_user_roots[idx] = key;
        }
        Ok(())
    }

    /// Drain pending `G16S`/`G16C` hardware TVB and operand-pool writebacks
    /// via `EngineMaintenance` (`0x1b`) before tearing down a VM's `TTBAT[asid]`
    /// entry so asynchronous writebacks never fault against a cleared root.
    pub(crate) fn quiesce_before_asid_clear(&mut self) {
        if self.has_crashed() {
            return;
        }
        if matches!(self.state, BootState::ScheduledG16 { .. }) {
            let _ = g16_sched::send_maintenance_6(self);
        } else if matches!(self.state, BootState::ScheduledG17 { .. }) {
            let _ = self.wait_control_drained();
        }
    }

    /// Clear a user VM's slot in `TTBAT[asid]` and issue TLB invalidation.
    pub(crate) fn clear_user_context(&mut self, asid: u16) -> Result {
        let idx = usize::from(asid);
        if idx < self.installed_user_roots.len() {
            self.installed_user_roots[idx] = (0, 0);
        }
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        pt.clear_user_context(mem, asid)
    }

    /// Read a firmware-visible `u32` at firmware high VA `va`.
    pub(crate) fn read_fw_u32(&self, va: u64) -> Result<u32> {
        let mem = self.mem.as_ref().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        pt.read_fw_u32(mem, va)
    }

    /// Read a firmware-visible `u64` at firmware high VA `va`.
    pub(crate) fn read_fw_u64(&self, va: u64) -> Result<u64> {
        let mem = self.mem.as_ref().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        pt.read_fw_u64(mem, va)
    }

    /// Write a `u32` at firmware high VA `va`.
    pub(crate) fn write_fw_u32(&mut self, va: u64, val: u32) -> Result {
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        pt.write_fw_u32(mem, va, val)
    }

    /// Write a `u64` at firmware high VA `va`.
    pub(crate) fn write_fw_u64(&mut self, va: u64, val: u64) -> Result {
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        pt.write_fw_u64(mem, va, val)
    }

    /// Write a byte slice into firmware high VA `va`.
    /// Verify that `[va, va + len)` maps to a physically contiguous range in firmware RAM
    /// and return its starting physical address.
    fn translate_fw_contiguous(&self, va: u64, len: usize) -> Result<u64> {
        let pa0 = self.translate_fw(va)?;
        if len == 0 {
            return Ok(pa0);
        }
        let page_mask = (uat::PAGE_SIZE as u64) - 1;
        let first_page = va & !page_mask;
        let last_va = va.checked_add((len - 1) as u64).ok_or(EINVAL)?;
        let last_page = last_va & !page_mask;
        if last_page != first_page {
            let mut cur_va = first_page + (uat::PAGE_SIZE as u64);
            let mut expected_pa = (pa0 & !page_mask) + (uat::PAGE_SIZE as u64);
            while cur_va <= last_page {
                if self.translate_fw(cur_va)? != expected_pa {
                    return Err(EINVAL);
                }
                cur_va += uat::PAGE_SIZE as u64;
                expected_pa += uat::PAGE_SIZE as u64;
            }
        }
        Ok(pa0)
    }

    /// Borrow a firmware-mapped `#[repr(C)]` [`crate::fw::WireStruct`] at `va` immutably.
    pub(crate) fn fw_ref<T: crate::fw::WireStruct>(&self, va: u64) -> Result<&T> {
        let pa = self.translate_fw_contiguous(va, T::WIRE_SIZE)?;
        let mem = self.mem.as_ref().ok_or(ENODEV)?;
        let raw = mem.phys_ptr(pa, T::WIRE_SIZE)?;
        crate::mem::dmb_oshld();
        // SAFETY: `T: WireStruct` (`align == 1`), `translate_fw_contiguous` + `phys_ptr` validated bounds.
        Ok(unsafe { &*raw.cast::<T>() })
    }

    /// Borrow a firmware-mapped `#[repr(C)]` [`crate::fw::WireStruct`] at `va` mutably.
    pub(crate) fn fw_mut<T: crate::fw::WireStruct>(&mut self, va: u64) -> Result<&mut T> {
        let pa = self.translate_fw_contiguous(va, T::WIRE_SIZE)?;
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let raw = mem.phys_mut_ptr(pa, T::WIRE_SIZE)?;
        crate::mem::dmb_oshld();
        // SAFETY: `T: WireStruct` (`align == 1`), `translate_fw_contiguous` + `phys_mut_ptr` validated bounds.
        Ok(unsafe { &mut *raw.cast::<T>() })
    }

    /// Borrow a contiguous firmware-mapped byte slice at `va` mutably.
    pub(crate) fn fw_bytes_mut(&mut self, va: u64, len: usize) -> Result<&mut [u8]> {
        let pa = self.translate_fw_contiguous(va, len)?;
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let raw = mem.phys_mut_ptr(pa, len)?;
        crate::mem::dmb_oshld();
        // SAFETY: `translate_fw_contiguous` + `phys_mut_ptr` validated `[raw, raw + len)` in bounds.
        Ok(unsafe { core::slice::from_raw_parts_mut(raw, len) })
    }

    pub(crate) fn write_fw_bytes(&mut self, va: u64, src: &[u8]) -> Result {
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        pt.write_fw_bytes(mem, va, src)
    }

    /// Read a byte slice from firmware high VA `va`.
    pub(crate) fn read_fw_bytes(&self, va: u64, dst: &mut [u8]) -> Result {
        let mem = self.mem.as_ref().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        pt.read_fw_bytes(mem, va, dst)
    }

    /// Translate a firmware high VA to its underlying physical address.
    pub(crate) fn translate_fw(&self, va: u64) -> Result<u64> {
        let mem = self.mem.as_ref().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        pt.translate_fw(mem, va)
    }

    /// Wait until firmware has consumed every published control message on
    /// profiles that require strict control-to-render ordering (`G17G` / macOS 27.3).
    pub(crate) fn wait_control_drained(&mut self) -> Result {
        if !self
            .chip
            .scheduled_profile()
            .is_some_and(|p| p.drain_control_before_render)
        {
            return Ok(());
        }
        let ctrl = self.control;
        let start = Instant::<Monotonic>::now();
        let mut polls = 0u32;
        loop {
            if self.has_crashed() {
                return Err(EIO);
            }
            let (drained, c_read, c_prod) = {
                let mem = self.mem.as_mut().ok_or(ENODEV)?;
                let pt = self.pt.as_ref().ok_or(ENODEV)?;
                let c = ctrl.cursors(mem, pt)?;
                if c.read == c.producer {
                    (true, c.read, c.producer)
                } else {
                    // Drain EventRx/TraceRx/AuxRx so firmware never blocks on full
                    // RX rings while we hold `firmware.lock()` waiting for control.
                    let buffered = &mut self.pending_work_reports;
                    let mut saw_timeout = false;
                    let mut defer = |report: RxReport| -> Result<bool> {
                        if matches!(report, RxReport::Timeout { .. }) {
                            saw_timeout = true;
                        }
                        if matches!(
                            report,
                            RxReport::TvbGrowth(_)
                                | RxReport::TvbOutOfMemory(_)
                                | RxReport::Timeout { .. }
                        ) {
                            if buffered.push(report, GFP_KERNEL).is_err() {
                                return Ok(false);
                            }
                        }
                        Ok(true)
                    };
                    let _ = self.rx.drain(mem, pt, None, Some(&mut defer));
                    if saw_timeout {
                        self.notify_hub.signal();
                        return Err(ETIMEDOUT);
                    }
                    let c2 = ctrl.cursors(mem, pt)?;
                    (c2.read == c2.producer, c2.read, c2.producer)
                }
            };
            if drained {
                if !self.pending_work_reports.is_empty() {
                    self.notify_hub.signal();
                }
                return Ok(());
            }
            if polls == 120 || (polls > 120 && polls % 4000 == 0) {
                if let Some(enable_msg) = self.chip.doorbells.enable_proc_msg {
                    let _ = self.send_rtkit(0, RtkitEndpoint::Doorbell as u8, enable_msg);
                }
                let _ = self.send_rtkit(
                    0,
                    RtkitEndpoint::Doorbell as u8,
                    self.chip.doorbells.control_kick_msg,
                );
            }
            if start.elapsed().as_millis() >= 1000 {
                let mut hdr = [0u32; 4];
                if let (Some(mem), Some(pt)) = (self.mem.as_ref(), self.pt.as_ref()) {
                    let slot_va = ctrl.ring_va() + u64::from(c_read & 0xff) * (layout::CONTROL_ENTRY_SIZE as u64);
                    for i in 0..4 {
                        hdr[i] = pt.read_fw_u32(mem, slot_va + (i as u64) * 4).unwrap_or(0);
                    }
                }
                pr_err!(
                    "gravity: control ring did not drain before render kick (read={} prod={} w=[{:#x},{:#x},{:#x},{:#x}])\n",
                    c_read,
                    c_prod,
                    hdr[0],
                    hdr[1],
                    hdr[2],
                    hdr[3],
                );
                return Err(ETIMEDOUT);
            }
            if polls < 100 {
                core::hint::spin_loop();
            } else {
                fsleep(Delta::from_micros(50));
            }
            polls = polls.saturating_add(1);
        }
    }

    /// Dispatch a generation-specific firmware lifecycle hook cleanly through
    /// the session's active [`BootState`].
    pub(crate) fn lifecycle_hook(&mut self, hook: FwLifecycleHook) -> Result {
        match hook {
            FwLifecycleHook::BeforeFirstRender => {
                if matches!(self.state, BootState::ScheduledG16 { .. }) {
                    g16_sched::activate_render_status(self)?;
                }
                Ok(())
            }
            FwLifecycleHook::BeforeTvbFirstGrow => {
                if matches!(self.state, BootState::ScheduledG16 { .. }) {
                    g16_sched::send_maintenance_6(self)?;
                }
                Ok(())
            }
            FwLifecycleHook::AfterRenderQuiesce {
                is_first_opening,
                global_ordinal,
            } => {
                if let BootState::ScheduledG17 {
                    ref mut lifetime_tick_seq,
                    ..
                } = self.state
                {
                    let tick_seq = if !is_first_opening && global_ordinal >= 1 {
                        *lifetime_tick_seq = lifetime_tick_seq.wrapping_add(1).max(1);
                        Some(*lifetime_tick_seq)
                    } else {
                        None
                    };
                    if let Some(seq) = tick_seq {
                        g17_dual::send_lifetime_tick(self, seq)?;
                    }
                    let count = if is_first_opening { 2 } else { 1 };
                    for _ in 0..count {
                        self.send_rtkit(
                            0,
                            RtkitEndpoint::Doorbell as u8,
                            encode_enable_processing(),
                        )?;
                    }
                }
                Ok(())
            }
        }
    }

    /// Return and advance the monotonic global render ordinal (`0` on the very
    /// first 3D render after firmware boot, `1, 2, ...` thereafter) on families
    /// that track a global render ordinal.
    pub(crate) fn next_render_ordinal(&mut self) -> u32 {
        match &mut self.state {
            BootState::ScheduledG16 { render_ordinal, .. }
            | BootState::ScheduledG17 { render_ordinal, .. } => {
                let cur = *render_ordinal;
                *render_ordinal = cur.wrapping_add(1);
                cur
            }
            _ => 0,
        }
    }

    /// Write a 16-byte [`ParameterDescriptor`] into the hardware Parameter Buffer table.
    pub(crate) fn write_pb_table_entry(
        &mut self,
        slot: u32,
        desc: &ParameterDescriptor,
    ) -> Result {
        if (slot as usize) >= layout::MAX_PB_SLOTS || self.pb_table_va == 0 {
            return Err(EINVAL);
        }
        let va = self.pb_table_va + u64::from(slot) * 16;
        self.write_fw_bytes(va, desc.as_bytes())?;
        dsb_sy();
        Ok(())
    }

    /// Initialize one hardware operand dispatch bank (`0..512`, 32 B stride)
    /// according to `format`.
    pub(crate) fn init_operand_bank(
        &mut self,
        format: OperandBankFormat,
        bank: u32,
        directory_va: u64,
        buffers: u32,
    ) -> Result {
        if (bank as usize) >= layout::MAX_OPERAND_BANKS {
            return Err(EINVAL);
        }
        let (pages_per_buf, tag_bit, table_va, is_g17g) = match format {
            OperandBankFormat::G16PolicyTable => (
                2048u32,
                0x4000_0000_0000_0000u64,
                layout::FW_VA_BASE + g16_sched::POLICY_TABLE_OFFSET,
                false,
            ),
            OperandBankFormat::G17PBankTable => {
                (256u32, 1u64 << 59, layout::FW_VA_BASE + 0x015e_8000, false)
            }
            OperandBankFormat::G17GBankTable => {
                (512u32, 0u64, layout::FW_VA_BASE + 0x015f_0000, true)
            }
        };
        let pages = buffers.checked_mul(pages_per_buf).ok_or(EINVAL)?;
        let va = table_va + u64::from(bank) * (crate::fw::render::OperandBankEntry::SIZE as u64);
        let entry_pa = self.translate_fw(va).ok();
        // Two 32-byte OperandBankEntry slots share each 64-byte cache line:
        // never use destructive `dc ivac` (`invalidate_phys`) here, which would
        // discard a dirty sibling bank entry in the same cache line.
        if let Some(pa) = entry_pa {
            if let Some(mem) = self.mem.as_ref() {
                let _ = mem.clean_phys(pa & !63, 64);
            }
        }
        if is_g17g {
            let mut raw = [0u8; 32];
            let w0 = (uat::G17G_UPPER_ROOT_BIT | directory_va) >> 7;
            let w1 = u64::from(pages) << 32;
            let w2 = 0x0008_0000_0000_0000u64 | u64::from(pages);
            raw[0..8].copy_from_slice(&w0.to_le_bytes());
            raw[8..16].copy_from_slice(&w1.to_le_bytes());
            raw[16..24].copy_from_slice(&w2.to_le_bytes());
            self.write_fw_bytes(va, &raw)?;
        } else {
            *self.fw_mut(va)? =
                crate::fw::render::OperandBankEntry::new(tag_bit, directory_va, pages);
        }
        if let Some(pa) = entry_pa {
            if let Some(mem) = self.mem.as_ref() {
                let _ = mem.clean_phys(pa & !63, 64);
            }
        }
        dsb_sy();
        if let BootState::ScheduledG16 {
            ref mut policy_directory,
            ..
        } = self.state
        {
            *policy_directory = Some(directory_va);
        }
        Ok(())
    }

    /// Drain pending RX reports across all active ASCs, invoking `handler` for
    /// mid-render [`RxReport::TvbGrowth`] and [`RxReport::TvbOutOfMemory`] events.
    pub(crate) fn drain_rx_with_handler(
        &mut self,
        handler: &mut dyn FnMut(RxReport) -> Result<bool>,
    ) -> Result<RxDrainStats> {
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        self.rx.drain(mem, pt, None, Some(handler))
    }

    #[inline]
    fn record_control_cursors(&mut self, cur: RingCursors) {
        let r = (cur.read & 0xff) as u8;
        let d = (cur.done & 0xff) as u8;
        let p = (cur.producer & 0xff) as u8;
        if !self.control_totals_init {
            self.control_totals_init = true;
            self.control_last_read = r;
            self.control_last_done = d;
            self.control_last_prod = p;
            let in_flight_r = u64::from(p.wrapping_sub(r));
            let in_flight_d = u64::from(p.wrapping_sub(d));
            let base = in_flight_r.max(in_flight_d);
            self.control_prod_total = base;
            self.control_read_total = base - in_flight_r;
            self.control_done_total = base - in_flight_d;
            return;
        }
        let dr = u64::from(r.wrapping_sub(self.control_last_read));
        let dd = u64::from(d.wrapping_sub(self.control_last_done));
        let dp = u64::from(p.wrapping_sub(self.control_last_prod));
        self.control_last_read = r;
        self.control_last_done = d;
        self.control_last_prod = p;
        self.control_read_total = self.control_read_total.wrapping_add(dr);
        self.control_done_total = self.control_done_total.wrapping_add(dd);
        self.control_prod_total = self.control_prod_total.wrapping_add(dp);
    }

    /// Publish one 64-byte control message with optional SGX MMIO cursor backing
    /// and return its monotonic 64-bit cumulative producer sequence without waiting.
    pub(crate) fn publish_control_with_sgx(
        &mut self,
        sgx_io: Option<&SgxIoMem<'_>>,
        record: &[u8; layout::CONTROL_ENTRY_SIZE],
        kick_control: bool,
    ) -> Result<u64> {
        let ctrl = self.control;
        let (next, cur_before) = {
            let mem = self.mem.as_mut().ok_or(ENODEV)?;
            let pt = self.pt.as_ref().ok_or(ENODEV)?;
            ctrl.publish_with_cursors(mem, pt, sgx_io, record)?
        };
        self.record_control_cursors(cur_before);
        self.control_last_prod = (next & 0xff) as u8;
        self.control_prod_total = self.control_prod_total.wrapping_add(1);
        let target = self.control_prod_total;
        if let Some(enable_msg) = self.chip.doorbells.enable_proc_msg {
            self.send_rtkit(0, RtkitEndpoint::Doorbell as u8, enable_msg)?;
        }
        if kick_control {
            self.send_rtkit(
                0,
                RtkitEndpoint::Doorbell as u8,
                self.chip.doorbells.control_kick_msg,
            )?;
        }
        Ok(target)
    }

    /// Non-blocking single poll checking whether control-ring sequence `target`
    /// has retired (read & done >= `target`), draining RX and preserving any
    /// work reports for the outer scheduler poll loop.
    pub(crate) fn poll_control_retired_with_sgx(
        &mut self,
        sgx_io: Option<&SgxIoMem<'_>>,
        target: u64,
    ) -> Result<bool> {
        if self.has_crashed() {
            return Err(EIO);
        }
        if self.control_totals_init
            && self.control_read_total >= target
            && self.control_done_total >= target
        {
            return Ok(true);
        }
        let ctrl = self.control;
        let cur = {
            let mem = self.mem.as_mut().ok_or(ENODEV)?;
            let pt = self.pt.as_ref().ok_or(ENODEV)?;
            let buffered = &mut self.pending_work_reports;
            let mut defer = |report: RxReport| -> Result<bool> {
                if matches!(
                    report,
                    RxReport::TvbGrowth(_)
                        | RxReport::TvbOutOfMemory(_)
                        | RxReport::Timeout { .. }
                ) {
                    if buffered.push(report, GFP_KERNEL).is_err() {
                        return Ok(false);
                    }
                }
                Ok(true)
            };
            self.rx.drain(mem, pt, None, Some(&mut defer))?;
            ctrl.cursors_with_sgx(mem, pt, sgx_io)?
        };
        self.record_control_cursors(cur);
        if !self.pending_work_reports.is_empty() {
            self.notify_hub.signal();
        }
        Ok(self.control_read_total >= target && self.control_done_total >= target)
    }

    /// Wait synchronously until a previously published control-ring sequence
    /// `target` retires.
    pub(crate) fn wait_control_retired_with_sgx(
        &mut self,
        sgx_io: Option<&SgxIoMem<'_>>,
        target: u64,
    ) -> Result {
        let start = Instant::<Monotonic>::now();
        let mut fast_polls = 0u32;
        loop {
            if self.poll_control_retired_with_sgx(sgx_io, target)? {
                return Ok(());
            }
            if start.elapsed().as_millis() >= BOOT_TIMEOUT_MS {
                return Err(ETIMEDOUT);
            }
            if fast_polls < 32 {
                fast_polls += 1;
                fsleep(Delta::from_micros(2));
            } else {
                fsleep(Delta::from_micros(200));
            }
        }
    }

    /// Publish one 64-byte control message and wait synchronously for control-ring
    /// retirement while preserving any pending RX work events for the outer poll loop.
    pub(crate) fn send_control_sync(
        &mut self,
        record: &[u8; layout::CONTROL_ENTRY_SIZE],
        kick_control: bool,
    ) -> Result {
        self.send_control_sync_with_sgx(None, record, kick_control)
    }

    /// Publish one 64-byte control message with optional SGX MMIO cursor backing
    /// and wait synchronously for control-ring retirement.
    pub(crate) fn send_control_sync_with_sgx(
        &mut self,
        sgx_io: Option<&SgxIoMem<'_>>,
        record: &[u8; layout::CONTROL_ENTRY_SIZE],
        kick_control: bool,
    ) -> Result {
        let target = self.publish_control_with_sgx(sgx_io, record, kick_control)?;
        self.wait_control_retired_with_sgx(sgx_io, target)
    }

    /// Publish an asynchronous ASC data-cache flush (`CloseContext` cache-flush)
    /// without spinning or sleeping, returning the monotonic control-ring target
    /// sequence (or `Ok(None)` when the chip does not use ASC-private FW pages).
    pub(crate) fn publish_fw_cache_flush_async_with_sgx(
        &mut self,
        sgx_io: Option<&SgxIoMem<'_>>,
    ) -> Result<Option<u64>> {
        if !self.chip.uses_asc_private_fw_pages {
            return Ok(None);
        }
        if self.mem.is_none() || sgx_io.is_none() || self.has_crashed() {
            return Err(EIO);
        }
        let msg = CloseContextMsg::cache_flush();
        let target = self.publish_control_with_sgx(sgx_io, msg.as_bytes(), false)?;
        Ok(Some(target))
    }

    /// Flush the ASC data cache on `G16G` via a contextless `CloseContext`
    /// (`0x14`, `[0, 0xff, 0xff, 0]`, `context_va = 0`) control transaction
    /// before reusing or unmapping `PTE_FW_PRIVATE_RW` firmware mappings.
    pub(crate) fn flush_fw_cache_with_sgx(
        &mut self,
        sgx_io: Option<&SgxIoMem<'_>>,
    ) -> Result {
        if let Some(target) = self.publish_fw_cache_flush_async_with_sgx(sgx_io)? {
            self.wait_control_retired_with_sgx(sgx_io, target)?;
        }
        Ok(())
    }

    /// Retire a firmware queue context (`CloseContext`, `0x14`) on scheduled-family
    /// chips or base M4 (`G16G`) if firmware has attached it (`context_va[0..2] != [0xff, 0xff]`).
    ///
    /// Returns `true` if the context was never attached or was cleanly closed so
    /// the caller may unmap the page containing `context_va`; returns `false` if
    /// firmware is gone/crashed or rejected the close.
    pub(crate) fn close_queue_context(&mut self, context_va: u64) -> bool {
        self.close_queue_context_with_sgx(context_va, None)
    }

    pub(crate) fn close_queue_context_with_sgx(
        &mut self,
        context_va: u64,
        sgx_io: Option<&SgxIoMem<'_>>,
    ) -> bool {
        if let Some(mprof) = self.chip.microseq_profile() {
            if mprof.close_context_opcode.is_none() {
                return true;
            }
            if self.mem.is_none() || sgx_io.is_none() {
                return false;
            }
            let mut ctx = [0u8; 0x40];
            if self.read_fw_bytes(context_va, &mut ctx).is_err() {
                return false;
            }
            if ctx[0] == u8::MAX || ctx[1] == u8::MAX {
                return true;
            }
            if self.has_crashed() {
                return false;
            }
            let fields = [ctx[0x26], ctx[0], ctx[1], ctx[4]];
            let Ok(msg) = CloseContextMsg::new_raw(context_va, fields) else {
                return false;
            };
            return match self.send_control_sync_with_sgx(sgx_io, msg.as_bytes(), false) {
                Ok(()) => true,
                Err(e) => {
                    pr_warn!(
                        "gravity: G16G CloseContext(0x{:x}, {:?}) failed ({:?}); retaining queue context page\n",
                        context_va,
                        fields,
                        e
                    );
                    false
                }
            };
        }
        let Some(prof) = self.chip.scheduled_profile() else {
            return true;
        };
        if prof.close_context_opcode.is_none() {
            return false;
        }
        if self.mem.is_none() {
            return false;
        }
        let mut fw_prefix = [u8::MAX; 2];
        if self.read_fw_bytes(context_va, &mut fw_prefix).is_err() {
            return false;
        }
        if fw_prefix[0] == u8::MAX || fw_prefix[1] == u8::MAX {
            return true;
        }
        if self.has_crashed() {
            return false;
        }
        let Ok(msg) = CloseContextMsg::new(context_va, fw_prefix) else {
            return false;
        };
        match self.send_control_sync(msg.as_bytes(), true) {
            Ok(()) => true,
            Err(e) => {
                pr_warn!(
                    "gravity: CloseContext(0x{:x}, [{}, {}]) failed ({:?}); retaining queue context page\n",
                    context_va,
                    fw_prefix[0],
                    fw_prefix[1],
                    e
                );
                false
            }
        }
    }

    /// Ring a stage work doorbell on primary ASC ep `0x21` honoring `chip.doorbells`.
    pub(crate) fn ring_work_doorbell(&mut self, priority: QueuePriority, stage: Stage) -> Result {
        let effective_stage = if self.chip.doorbells.share_ta_fr_doorbell && stage == Stage::Fragment
        {
            Stage::Tiling
        } else {
            stage
        };
        self.send_rtkit(
            0,
            RtkitEndpoint::Doorbell as u8,
            encode_work_kick(priority, effective_stage),
        )
    }

    /// Push one outer work TX entry onto channel `ch_idx` (`0..12`).
    #[inline]
    pub(crate) fn next_compute_aux_counter(&mut self) -> u32 {
        self.compute_aux_counter = self.compute_aux_counter.wrapping_add(1).max(1);
        self.compute_aux_counter
    }

    #[inline]
    pub(crate) fn next_render_aux_ordinal(&mut self) -> u32 {
        let ord = self.render_aux_counter;
        self.render_aux_counter = ord.wrapping_add(1).max(1);
        ord
    }

    /// Take any RX work reports (`TvbGrowth`/`Oom`/`Timeout`) buffered while a
    /// synchronous control-channel operation was polling RX.
    pub(crate) fn take_pending_work_reports(&mut self) -> KVec<RxReport> {
        let replacement = KVec::with_capacity(128, GFP_KERNEL).unwrap_or_else(|_| KVec::new());
        core::mem::replace(&mut self.pending_work_reports, replacement)
    }

    pub(crate) fn requeue_pending_work_report(&mut self, report: RxReport) {
        let _ = self.pending_work_reports.push(report, GFP_KERNEL);
    }

    /// Push one outer work TX entry and return its monotonic 64-bit cumulative
    /// producer sequence (immune to 8-bit ring wraparound under heavy load).
    pub(crate) fn push_work_tx(&mut self, ch_idx: usize, slot: &OuterRingSlot) -> Result<u64> {
        let _ = self.push_work_tx_with_sgx(ch_idx, None, slot.as_bytes())?;
        Ok(self.outer_prod_total[ch_idx])
    }

    /// Push one raw outer work TX entry onto channel `ch_idx` (`0..12`), using
    /// `sgx_io` when the channel is SGX MMIO cursor-backed (`G16G`).
    #[inline]
    fn record_work_tx_cursors(&mut self, ch_idx: usize, cur: RingCursors) {
        let r = (cur.read & 0xff) as u8;
        let d = (cur.done & 0xff) as u8;
        let dr = u64::from(r.wrapping_sub(self.outer_last_read[ch_idx]));
        let dd = u64::from(d.wrapping_sub(self.outer_last_done[ch_idx]));
        self.outer_last_read[ch_idx] = r;
        self.outer_last_done[ch_idx] = d;
        self.outer_read_total[ch_idx] = self.outer_read_total[ch_idx].wrapping_add(dr);
        self.outer_done_total[ch_idx] = self.outer_done_total[ch_idx].wrapping_add(dd);
    }

    /// Return currently available free slots on outer work TX channel `ch_idx`.
    pub(crate) fn work_tx_available(&self, ch_idx: usize) -> Result<u32> {
        Ok(self.work_tx_cursors(ch_idx)?.available())
    }

    pub(crate) fn push_work_tx_with_sgx(
        &mut self,
        ch_idx: usize,
        sgx_io: Option<&SgxIoMem<'_>>,
        entry: &[u8],
    ) -> Result<u8> {
        let ch = *self.work_tx.get(ch_idx).ok_or(EINVAL)?;
        let (prod, cur) = {
            let mem = self.mem.as_mut().ok_or(ENODEV)?;
            let pt = self.pt.as_ref().ok_or(ENODEV)?;
            ch.push_entry_with_cursors(mem, pt, sgx_io, entry)?
        };
        // Update 64-bit read/done totals on every push so bursts of >=256
        // outer pushes without an intervening poll can never miss an 8-bit wrap.
        self.record_work_tx_cursors(ch_idx, cur);
        self.outer_prod_total[ch_idx] = self.outer_prod_total[ch_idx].wrapping_add(1);
        Ok(prod as u8)
    }

    /// Advance and return cumulative 64-bit `(read_total, done_total)` for
    /// outer work TX channel `ch_idx` so >128 concurrent submits never wrap.
    pub(crate) fn work_tx_totals(&mut self, ch_idx: usize) -> Result<(u64, u64)> {
        let cur = self.work_tx_cursors_with_sgx(ch_idx, None)?;
        self.record_work_tx_cursors(ch_idx, cur);
        Ok((self.outer_read_total[ch_idx], self.outer_done_total[ch_idx]))
    }

    /// Read live `[read, done, producer]` cursors of outer work TX channel `ch_idx`.
    pub(crate) fn work_tx_cursors(&self, ch_idx: usize) -> Result<RingCursors> {
        self.work_tx_cursors_with_sgx(ch_idx, None)
    }

    /// Read live cursors of outer work TX channel `ch_idx` with optional SGX MMIO backing.
    pub(crate) fn work_tx_cursors_with_sgx(
        &self,
        ch_idx: usize,
        sgx_io: Option<&SgxIoMem<'_>>,
    ) -> Result<RingCursors> {
        let ch = *self.work_tx.get(ch_idx).ok_or(EINVAL)?;
        let mem = self.mem.as_ref().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        ch.read_cursors_with_sgx(mem, pt, sgx_io)
    }

    /// Publish a `ControlOpcode::RegisterOperandPool` (`0x20`) command on the
    /// primary control channel and wait synchronously for both control-channel
    /// retirement and the matching `RxReport::OperandPoolReceipt` (kind 13).
    pub(crate) fn register_operand_pool_sync(
        &mut self,
        req: &OperandPoolRequest,
        expected: &ExpectedOperandReceipt,
    ) -> Result {
        let ctrl = self.control;
        let target = {
            let mem = self.mem.as_mut().ok_or(ENODEV)?;
            let pt = self.pt.as_ref().ok_or(ENODEV)?;
            ctrl.publish(mem, pt, req.as_bytes())?
        };
        self.send_rtkit(0, RtkitEndpoint::Doorbell as u8, encode_enable_processing())?;
        self.send_rtkit(0, RtkitEndpoint::Doorbell as u8, encode_control_kick())?;

        let mut matched = false;
        let start = Instant::<Monotonic>::now();
        loop {
            if self.has_crashed() {
                return Err(EIO);
            }
            let retired = {
                let mem = self.mem.as_mut().ok_or(ENODEV)?;
                let pt = self.pt.as_ref().ok_or(ENODEV)?;
                let receipt_opt = if matched {
                    None
                } else {
                    Some((expected, &mut matched))
                };
                let buffered = &mut self.pending_work_reports;
                let mut defer_work = |report: RxReport| -> Result<bool> {
                    if matches!(
                        report,
                        RxReport::TvbGrowth(_)
                            | RxReport::TvbOutOfMemory(_)
                            | RxReport::Timeout { .. }
                    ) {
                        if buffered.push(report, GFP_KERNEL).is_err() {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                };
                self.rx.drain(mem, pt, receipt_opt, Some(&mut defer_work))?;
                ctrl.is_retired(mem, pt, target)?
            };
            if retired && matched {
                return Ok(());
            }
            if start.elapsed().as_millis() >= BOOT_TIMEOUT_MS {
                return Err(ETIMEDOUT);
            }
            fsleep(Delta::from_micros(500));
        }
    }

    pub(super) fn write_cold_handoff(mem: &mut FirmwareMemory) -> Result {
        let h = mem.handoff_base();
        {
            let hdr = mem.phys_struct_mut::<crate::fw::initdata::G17ColdHandoffHeader>(h)?;
            hdr.host_magic = HANDOFF_COLD_MAGIC.into();
            hdr.context_value = u32::MAX.into();
            hdr.clear_word = 0u64.into();
        }
        mem.clean_phys(h, uat::PAGE_SIZE)
    }

    pub(crate) fn suspend_s2r(
        &mut self,
        asc_primary: &AscIoMem<'_>,
        asc_secondary: Option<&AscIoMem<'_>>,
    ) {
        let mut all_stopped = true;
        for peer in self.peers.iter_mut().rev() {
            if !peer.started {
                continue;
            }
            if !peer.data.crashed.load(Ordering::Acquire) {
                if let Err(err) = peer.rtkit.as_mut().shutdown() {
                    all_stopped = false;
                    dev_err!(
                        peer.data.dev.as_ref(),
                        "gravity: s2r {} {} RTKit shutdown failed ({:?})\n",
                        self.chip.name,
                        peer.data.name,
                        err
                    );
                }
            }
            peer.started = false;
        }
        use kernel::io::Io as _;
        let ctrl = asc_primary.read(crate::hw::regs::asc::CPU_CONTROL);
        asc_primary.write_reg(ctrl.with_run(false));
        if let Some(sec) = asc_secondary {
            let sctrl = sec.read(crate::hw::regs::asc::CPU_CONTROL);
            sec.write_reg(sctrl.with_run(false));
        }
        crate::mem::dsb_sy();
        self.peers.clear();
        if all_stopped {
            self.reap_retired_timestamps();
            if let (Some(pt), Some(mut mem)) = (self.pt.take(), self.mem.take()) {
                if let Err(err) = pt.teardown_restore(&mut mem) {
                    pr_err!(
                        "gravity: s2r {} page-table restore failed ({:?})\n",
                        self.chip.name,
                        err
                    );
                    core::mem::forget(mem);
                }
            }
        }
    }

    pub(super) fn make_empty_session(
        chip: &'static ChipConfig,
        dual_asc: bool,
        hwdata_bundle_va: u64,
        pb_table_va: u64,
        state: BootState,
    ) -> Result<KBox<Self>> {
        Self::make_empty_session_with_hub(chip, dual_asc, hwdata_bundle_va, pb_table_va, state, None)
    }

    pub(super) fn make_empty_session_with_hub(
        chip: &'static ChipConfig,
        dual_asc: bool,
        hwdata_bundle_va: u64,
        pb_table_va: u64,
        state: BootState,
        existing_hub: Option<Arc<AscNotifyHub>>,
    ) -> Result<KBox<Self>> {
        let empty = ChannelDesc::default();
        let work_tx =
            [OuterTxChannel::new(empty, layout::OUTER_TX_ENTRY_SIZE); ChannelIndex::WORK_TX_COUNT];
        let rx = if dual_asc {
            RxDrainer::new_dual(PeerRxChannels::default(), PeerRxChannels::default())
        } else {
            RxDrainer::new_single(empty, empty, &[])
        };
        let notify_hub = match existing_hub {
            Some(hub) => hub,
            None => AscNotifyHub::new()?,
        };
        let ts_retire_queue = TimestampRetireQueue::new()?;
        let ts_aperture = TimestampAperture::from_spec(chip.timestamp);
        KBox::new(
            Self {
                chip,
                notify_hub,
                peers: KVec::new(),
                mem: None,
                pt: None,
                work_tx,
                control: ControlChannel::new(empty),
                control_secondary: None,
                rx,
                hwdata_bundle_va,
                pb_table_va,
                stage_stats_va: [0; 3],
                core_mask: 0,
                state,
                installed_user_roots: [(0, 0); 64],
                outer_prod_total: [0; ChannelIndex::WORK_TX_COUNT],
                outer_read_total: [0; ChannelIndex::WORK_TX_COUNT],
                outer_done_total: [0; ChannelIndex::WORK_TX_COUNT],
                outer_last_read: [0; ChannelIndex::WORK_TX_COUNT],
                outer_last_done: [0; ChannelIndex::WORK_TX_COUNT],
                control_totals_init: false,
                control_last_read: 0,
                control_last_done: 0,
                control_last_prod: 0,
                control_read_total: 0,
                control_done_total: 0,
                control_prod_total: 0,
                compute_aux_counter: 1,
                render_aux_counter: 1,
                pending_work_reports: KVec::with_capacity(128, GFP_KERNEL)?,
                ts_aperture,
                ts_retire_queue,
                deferred_releases: KVec::new(),
            },
            GFP_KERNEL,
        )
        .map_err(Into::into)
    }

    pub(super) fn wait_condition(
        &mut self,
        predicate: impl Fn(&FirmwareMemory, &FirmwarePageTables) -> Result<bool>,
    ) -> Result {
        let start = Instant::<Monotonic>::now();
        loop {
            if self.has_crashed() {
                return Err(EIO);
            }
            let mem = self.mem.as_mut().ok_or(EINVAL)?;
            let pt = self.pt.as_ref().ok_or(EINVAL)?;
            self.rx.drain(mem, pt, None, None)?;
            if predicate(mem, pt)? {
                return Ok(());
            }
            if start.elapsed().as_millis() >= BOOT_TIMEOUT_MS {
                return Err(ETIMEDOUT);
            }
            fsleep(Delta::from_micros(200));
        }
    }
}

impl Drop for FirmwareSession {
    fn drop(&mut self) {
        let mut all_stopped = true;
        for peer in self.peers.iter_mut().rev() {
            if !peer.started {
                continue;
            }
            match peer.rtkit.as_mut().shutdown() {
                Ok(()) => {
                    dev_info!(
                        peer.data.dev.as_ref(),
                        "gravity: {} {} RTKit shutdown clean\n",
                        self.chip.name,
                        peer.data.name
                    );
                }
                Err(err) => {
                    all_stopped = false;
                    dev_err!(
                        peer.data.dev.as_ref(),
                        "gravity: {} {} RTKit shutdown failed ({:?}); retaining firmware memory\n",
                        self.chip.name,
                        peer.data.name,
                        err
                    );
                }
            }
        }

        if all_stopped {
            self.reap_retired_timestamps();
            if let (Some(pt), Some(mut mem)) = (self.pt.take(), self.mem.take()) {
                if let Err(err) = pt.teardown_restore(&mut mem) {
                    pr_err!(
                        "gravity: {} boot page-table restore failed ({:?}); retaining memory\n",
                        self.chip.name,
                        err
                    );
                    core::mem::forget(mem);
                }
            }
        } else if let Some(mem) = self.mem.take() {
            // Firmware may still DMA if shutdown failed; retain DMA allocations safely.
            core::mem::forget(mem);
        }
    }
}

