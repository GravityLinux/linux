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
        new_spinlock_irq,
        Arc,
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
        UpperRootPolicy, //
    },
    mem::{
        dsb_sy,
        tlbi_vmalle1os,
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
    },
    ScheduledG17 {
        render_ordinal: u32,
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

    fn shmem_map(
        data: <Self::Data as ForeignOwnable>::Borrowed<'_>,
        address: usize,
        size: usize,
    ) -> Result<Self::Buffer> {
        let addr_u64 = address as u64;
        let offset = addr_u64
            .checked_sub(data.firmware_region.base)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or(EINVAL)?;
        let region_size = usize::try_from(data.firmware_region.size).map_err(|_| EINVAL)?;
        if size == 0 || offset.checked_add(size).is_none_or(|e| e > region_size) {
            return Err(EINVAL);
        }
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
    compute_aux_counter: u32,
    pending_work_reports: KVec<RxReport>,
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
        match chip.abi {
            ChipAbi::G13G
            | ChipAbi::G13S
            | ChipAbi::G13C
            | ChipAbi::G13D
            | ChipAbi::G14G
            | ChipAbi::G14S
            | ChipAbi::G14C
            | ChipAbi::G14D => g13_g14::boot_g13_g14(pdev, chip, dt, hw_id, sgx_io, asc_primary),
            ChipAbi::G16G => g16g::boot_g16g(pdev, chip, dt, hw_id, sgx_io, asc_primary),
            ChipAbi::G16S | ChipAbi::G16C => {
                g16_sched::boot_g16_sched(pdev, chip, dt, hw_id, sgx_io, asc_primary)
            }
            ChipAbi::G17P => g17_dual::boot_g17p(
                pdev,
                chip,
                dt,
                hw_id,
                sgx_io,
                asc_primary,
                asc_secondary.ok_or(ENODEV)?,
            ),
            ChipAbi::G17G => g17_dual::boot_g17g(
                pdev,
                chip,
                dt,
                hw_id,
                sgx_io,
                asc_primary,
                asc_secondary.ok_or(ENODEV)?,
            ),
        }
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
    /// backing DMA chunks allocated for it, and shoot down GPU TLBs.
    pub(crate) fn unmap_and_free_fw(&mut self, va: u64, len: usize) {
        if va == 0 || len == 0 {
            return;
        }
        let (Some(mem), Some(pt)) = (self.mem.as_mut(), self.pt.as_ref()) else {
            return;
        };
        if let Ok(pas) = pt.unmap_fw_range(mem, va, len) {
            tlbi_vmalle1os();
            for pa in pas {
                mem.free_dma(pa);
            }
        }
    }

    /// Unmap firmware high-VA pages without issuing a TLBI yet.
    pub(crate) fn unmap_fw_deferred(&mut self, va: u64, len: usize, out_pas: &mut KVec<u64>) {
        if va == 0 || len == 0 {
            return;
        }
        let (Some(mem), Some(pt)) = (self.mem.as_mut(), self.pt.as_ref()) else {
            return;
        };
        if let Ok(pas) = pt.unmap_fw_range(mem, va, len) {
            for pa in pas {
                let _ = out_pas.push(pa, GFP_KERNEL);
            }
        }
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

    /// Issue one firmware-space TLB invalidation and free deferred DMA pages.
    pub(crate) fn finish_fw_unmap_batch(&mut self, pas: KVec<u64>) {
        tlbi_vmalle1os();
        if let Some(mem) = self.mem.as_mut() {
            for pa in pas {
                mem.free_dma(pa);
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
        if !force_update
            && idx < self.installed_user_roots.len()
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

    /// Borrow a firmware-mapped `#[repr(C)]` [`crate::fw::WireStruct`] immutably
    /// so callers can read typed fields directly (`obj.some_field`).
    pub(crate) fn fw_ref<T: crate::fw::WireStruct>(
        &self,
        ptr: crate::fw::FwPtr<T>,
    ) -> Result<FwRef<'_, T>> {
        let pa = self.translate_fw_contiguous(ptr.va(), T::WIRE_SIZE)?;
        let mem = self.mem.as_ref().ok_or(ENODEV)?;
        let raw = mem.phys_ptr(pa, T::WIRE_SIZE)?;
        crate::mem::dmb_oshld();
        Ok(FwRef {
            // SAFETY: `T: WireStruct` (`align == 1`), `translate_fw_contiguous` + `phys_ptr` validated bounds.
            value: unsafe { &*raw.cast::<T>() },
        })
    }

    /// Borrow a firmware-mapped `#[repr(C)]` [`crate::fw::WireStruct`] mutably
    /// so callers can assign typed fields directly (`obj.some_field = val.into()`).
    pub(crate) fn fw_mut<T: crate::fw::WireStruct>(
        &mut self,
        ptr: crate::fw::FwPtr<T>,
    ) -> Result<FwRefMut<'_, T>> {
        let pa = self.translate_fw_contiguous(ptr.va(), T::WIRE_SIZE)?;
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let raw = mem.phys_mut_ptr(pa, T::WIRE_SIZE)?;
        crate::mem::dmb_oshld();
        Ok(FwRefMut {
            // SAFETY: `T: WireStruct` (`align == 1`), `translate_fw_contiguous` + `phys_mut_ptr` validated bounds.
            value: unsafe { &mut *raw.cast::<T>() },
        })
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
                if matches!(self.state, BootState::ScheduledG17 { .. }) {
                    if global_ordinal >= 1 {
                        g17_dual::send_lifetime_tick(self, global_ordinal)?;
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
            BootState::ScheduledG17 { render_ordinal } => {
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
        let (pages_per_buf, tag_bit, table_va) = match format {
            OperandBankFormat::G16PolicyTable => (
                2048u32,
                0x4000_0000_0000_0000u64,
                layout::FW_VA_BASE + g16_sched::POLICY_TABLE_OFFSET,
            ),
            OperandBankFormat::G17PBankTable => {
                (256u32, 1u64 << 59, layout::FW_VA_BASE + 0x015e_8000)
            }
        };
        let pages = buffers.checked_mul(pages_per_buf).ok_or(EINVAL)?;
        let va = table_va + u64::from(bank) * (crate::fw::render::OperandBankEntry::SIZE as u64);
        if let Ok(pa) = self.translate_fw(va) {
            if let Some(mem) = self.mem.as_ref() {
                let _ = mem.invalidate_phys(pa & !63, 64);
            }
        }
        *self.fw_mut(crate::fw::FwPtr::<crate::fw::render::OperandBankEntry>::from_va(va))? =
            crate::fw::render::OperandBankEntry::new(tag_bit, directory_va, pages);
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
        let ctrl = self.control;
        let target = {
            let mem = self.mem.as_mut().ok_or(ENODEV)?;
            let pt = self.pt.as_ref().ok_or(ENODEV)?;
            ctrl.publish_with_sgx(mem, pt, sgx_io, record)?
        };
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
        let start = Instant::<Monotonic>::now();
        loop {
            if self.has_crashed() {
                return Err(EIO);
            }
            let retired = {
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
                        let _ = buffered.push(report, GFP_KERNEL);
                    }
                    Ok(true)
                };
                self.rx.drain(mem, pt, None, Some(&mut defer))?;
                ctrl.is_retired_with_sgx(mem, pt, sgx_io, target)?
            };
            if retired {
                return Ok(());
            }
            if start.elapsed().as_millis() >= BOOT_TIMEOUT_MS {
                return Err(ETIMEDOUT);
            }
            fsleep(Delta::from_micros(200));
        }
    }

    /// Retire a firmware queue context (`CloseContext`, `0x14`) on scheduled-family
    /// chips if firmware has attached it (`context_va[0..2] != [0xff, 0xff]`).
    ///
    /// Returns `true` if the context was never attached or was cleanly closed so
    /// the caller may unmap the page containing `context_va`; returns `false` if
    /// firmware is gone/crashed or rejected the close.
    pub(crate) fn close_queue_context(&mut self, context_va: u64) -> bool {
        if self.chip.scheduled_profile().is_none() {
            return true;
        }
        if self.has_crashed() || self.mem.is_none() {
            return false;
        }
        let mut fw_prefix = [u8::MAX; 2];
        if self.read_fw_bytes(context_va, &mut fw_prefix).is_err() {
            return false;
        }
        if fw_prefix[0] == u8::MAX || fw_prefix[1] == u8::MAX {
            return true;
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

    /// Take any RX work reports (`TvbGrowth`/`Oom`/`Timeout`) buffered while a
    /// synchronous control-channel operation was polling RX.
    pub(crate) fn take_pending_work_reports(&mut self) -> KVec<RxReport> {
        core::mem::take(&mut self.pending_work_reports)
    }

    /// Push one outer work TX entry and return its monotonic 64-bit cumulative
    /// producer sequence (immune to 8-bit ring wraparound under heavy load).
    pub(crate) fn push_work_tx(&mut self, ch_idx: usize, slot: &OuterRingSlot) -> Result<u64> {
        let _ = self.push_work_tx_with_sgx(ch_idx, None, slot.as_bytes())?;
        Ok(self.outer_prod_total[ch_idx])
    }

    /// Push one raw outer work TX entry onto channel `ch_idx` (`0..12`), using
    /// `sgx_io` when the channel is SGX MMIO cursor-backed (`G16G`).
    pub(crate) fn push_work_tx_with_sgx(
        &mut self,
        ch_idx: usize,
        sgx_io: Option<&SgxIoMem<'_>>,
        entry: &[u8],
    ) -> Result<u8> {
        let ch = *self.work_tx.get(ch_idx).ok_or(EINVAL)?;
        let mem = self.mem.as_mut().ok_or(ENODEV)?;
        let pt = self.pt.as_ref().ok_or(ENODEV)?;
        let prod = ch.push_entry_with_sgx(mem, pt, sgx_io, entry)?;
        self.outer_prod_total[ch_idx] = self.outer_prod_total[ch_idx].wrapping_add(1);
        Ok(prod as u8)
    }

    /// Advance and return cumulative 64-bit `(read_total, done_total)` for
    /// outer work TX channel `ch_idx` so >128 concurrent submits never wrap.
    pub(crate) fn work_tx_totals(&mut self, ch_idx: usize) -> Result<(u64, u64)> {
        let cur = self.work_tx_cursors_with_sgx(ch_idx, None)?;
        let r = (cur.read & 0xff) as u8;
        let d = (cur.done & 0xff) as u8;
        let dr = u64::from(r.wrapping_sub(self.outer_last_read[ch_idx]));
        let dd = u64::from(d.wrapping_sub(self.outer_last_done[ch_idx]));
        self.outer_last_read[ch_idx] = r;
        self.outer_last_done[ch_idx] = d;
        self.outer_read_total[ch_idx] = self.outer_read_total[ch_idx].wrapping_add(dr);
        self.outer_done_total[ch_idx] = self.outer_done_total[ch_idx].wrapping_add(dd);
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
                        let _ = buffered.push(report, GFP_KERNEL);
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

    pub(super) fn make_empty_session(
        chip: &'static ChipConfig,
        dual_asc: bool,
        hwdata_bundle_va: u64,
        pb_table_va: u64,
        state: BootState,
    ) -> Result<KBox<Self>> {
        let empty = ChannelDesc::default();
        let work_tx =
            [OuterTxChannel::new(empty, layout::OUTER_TX_ENTRY_SIZE); ChannelIndex::WORK_TX_COUNT];
        let rx = if dual_asc {
            RxDrainer::new_dual(PeerRxChannels::default(), PeerRxChannels::default())
        } else {
            RxDrainer::new_single(empty, empty, &[])
        };
        let notify_hub = AscNotifyHub::new()?;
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
                compute_aux_counter: 1,
                pending_work_reports: KVec::new(),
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


/// Immutable typed borrow of a firmware-mapped `#[repr(C)]` structure (`Deref<Target = T>`).
pub(crate) struct FwRef<'a, T: crate::fw::WireStruct> {
    value: &'a T,
}

impl<T: crate::fw::WireStruct> core::ops::Deref for FwRef<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        self.value
    }
}

/// Mutable typed borrow of a firmware-mapped `#[repr(C)]` structure (`DerefMut<Target = T>`),
/// enabling direct field updates (`obj.field = value.into()`).
pub(crate) struct FwRefMut<'a, T: crate::fw::WireStruct> {
    value: &'a mut T,
}

impl<T: crate::fw::WireStruct> core::ops::Deref for FwRefMut<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        self.value
    }
}

impl<T: crate::fw::WireStruct> core::ops::DerefMut for FwRefMut<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        self.value
    }
}

/// Typed handle to a firmware-allocated object of type `T` residing in the
/// shared firmware UAT arena (`ctx0`), pairing its [`crate::fw::FwPtr<T>`]
/// with its page-aligned mapped span for direct typed field mutation.
#[derive(Copy, Clone, Debug)]
#[allow(dead_code)]
pub(crate) struct FwObject<T: crate::fw::WireStruct> {
    ptr: crate::fw::FwPtr<T>,
    mapped_size: usize,
}

#[allow(dead_code)]
impl<T: crate::fw::WireStruct> FwObject<T> {
    pub(crate) fn alloc(
        dev: &Device<Bound>,
        slots: &crate::mmu::MmuSlots,
        fw: &mut FirmwareSession,
        pte_flags: u64,
    ) -> Result<Self> {
        let page = uat::PAGE_SIZE;
        let mapped_size = ((T::WIRE_SIZE + page - 1) & !(page - 1)).max(page);
        let va = slots.alloc_fw_va(mapped_size as u64, page as u64)?;
        if let Err(e) = fw.alloc_and_map_fw(dev, va, mapped_size, pte_flags) {
            let _ = slots.free_fw_va(va, mapped_size as u64);
            return Err(e);
        }
        Ok(Self {
            ptr: crate::fw::FwPtr::from_va(va),
            mapped_size,
        })
    }

    #[inline]
    pub(crate) const fn from_va(va: u64, mapped_size: usize) -> Self {
        Self {
            ptr: crate::fw::FwPtr::from_va(va),
            mapped_size,
        }
    }

    #[inline]
    pub(crate) const fn ptr(&self) -> crate::fw::FwPtr<T> {
        self.ptr
    }

    #[inline]
    pub(crate) const fn va(&self) -> u64 {
        self.ptr.va()
    }

    #[inline]
    pub(crate) fn get<'a>(&self, fw: &'a FirmwareSession) -> Result<FwRef<'a, T>> {
        fw.fw_ref(self.ptr)
    }

    #[inline]
    pub(crate) fn get_mut<'a>(&self, fw: &'a mut FirmwareSession) -> Result<FwRefMut<'a, T>> {
        fw.fw_mut(self.ptr)
    }

    pub(crate) fn release(&self, slots: &crate::mmu::MmuSlots, fw: &mut FirmwareSession) {
        if !self.ptr.is_null() {
            fw.unmap_and_free_fw(self.ptr.va(), self.mapped_size);
            let _ = slots.free_fw_va(self.ptr.va(), self.mapped_size as u64);
        }
    }
}
