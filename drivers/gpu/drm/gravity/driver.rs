// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Platform driver probe/unbind and DRM device registration for Gravity.

use core::marker::PhantomPinned;
use core::sync::atomic::{
    AtomicU32,
    Ordering, //
};

use crate::power::PowerController;

use kernel::{
    bindings,
    device::{
        Bound,
        Core,
        DeviceContext, //
    },
    dma::{
        Device as DmaDevice,
        DmaMask, //
    },
    drm::{
        self,
        ioctl, //
    },
    io::Io,
    of,
    platform,
    prelude::*,
    sync::{
        aref::ARef,
        new_mutex,
        new_spinlock_irq,
        Arc,
        Mutex,
        SpinLockIrq, //
    },
    types::Opaque, //
};

use crate::{
    boot::FirmwareSession,
    dt::DeviceTreeConfig,
    file::GravityFile,
    gem::Bo,
    hw::{
        self,
        regs::{
            ASC_MMIO_SIZE,
            SGX_MMIO_SIZE,
            SGX_MMIO_SIZE_16M, //
        },
        ChipConfig,
        HardwareId, //
    },
    mmu::{
        MmuManager,
        MmuSlots, //
    },
    pool::shrinker::PoolShrinker,
    sched::GravityExecShared, //
};

/// Mapped `"sgx"` MMIO bank for Apple AGX GPUs (runtime-sized to `16 MiB` on
/// `G13`/`G14` M1/M2 and `16 MiB + 64 KiB` on Apple9/10 `G16+`).
pub(crate) type SgxIoMem<'a> = kernel::io::mem::IoMem<'a>;

/// Mapped `"asc"` / `"asc-secondary"` MMIO bank.
pub(crate) type AscIoMem<'a> = kernel::io::mem::IoMem<'a, ASC_MMIO_SIZE>;

/// DRM driver marker type.
pub(crate) struct GravityDrmDriver;

/// Convenience alias for the Gravity DRM device type.
pub(crate) type GravityDrmDevice<Ctx = drm::Normal> = drm::Device<GravityDrmDriver, Ctx>;

/// Platform driver marker type.
pub(crate) struct GravityPlatformDriver;

/// Driver-private data owned by the bound platform device.
///
/// The DRM [`drm::Registration`] is held inside a `Mutex<Option<...>>` and
/// explicitly dropped from [`platform::Driver::unbind`] *before* `devres_release_all()`
/// tears down DMA mappings and MMIO resources.
#[pin_data]
pub(crate) struct GravityPlatformData<'bound> {
    #[pin]
    reg: Mutex<Option<drm::Registration<'bound, GravityDrmDriver>>>,
}

struct ClosedFilesState {
    open_count: usize,
    ids: KVec<u64>,
}

/// Long-lived DRM device data shared across open files so closed client file
/// IDs are recorded on `postclose` without allocating (strictly OOM-safe) and
/// immediately reaped via `reap_work` without waiting for another ioctl.
#[pin_data]
pub(crate) struct GravityDriverData {
    #[pin]
    closed_files: Mutex<ClosedFilesState>,
    #[pin]
    reap_hook: SpinLockIrq<Option<*mut bindings::work_struct>>,
    retiring_queues_pending: AtomicU32,
}

// SAFETY: `reap_hook` is synchronized by `SpinLockIrq` and cleared before
// `cancel_work_sync` in `GravityRegistrationData::drop`.
unsafe impl Send for GravityDriverData {}
unsafe impl Sync for GravityDriverData {}

impl GravityDriverData {
    fn new() -> impl PinInit<Self, Error> {
        try_pin_init!(Self {
            closed_files <- new_mutex!(ClosedFilesState {
                open_count: 0,
                ids: KVec::new(),
            }),
            reap_hook <- new_spinlock_irq!(None, "gravity_reap_hook"),
            retiring_queues_pending: AtomicU32::new(0),
        })
    }

    /// Pre-reserve capacity for one newly opened DRM file so `postclose`
    /// (`record_closed_file`) can never fail under OOM.
    pub(crate) fn reserve_open_file(&self) -> Result {
        let mut st = self.closed_files.lock();
        let needed = st.ids.len().saturating_add(st.open_count).saturating_add(1);
        let cur_len = st.ids.len();
        if st.ids.capacity() < needed {
            st.ids.reserve(needed - cur_len, GFP_KERNEL)?;
        }
        st.open_count += 1;
        Ok(())
    }

    /// Roll back a pre-reserved open-file slot if `GravityFile::open` fails
    /// before constructing the `GravityFile`.
    pub(crate) fn cancel_open_file(&self) {
        let mut st = self.closed_files.lock();
        st.open_count = st.open_count.saturating_sub(1);
    }

    /// Register the pinned `work_struct` that immediately reaps closed files.
    ///
    /// # Safety
    /// `work` must stay valid and pinned until [`Self::unregister_reap_work`] returns.
    unsafe fn register_reap_work(&self, work: *mut bindings::work_struct) {
        *self.reap_hook.lock() = Some(work);
    }

    fn unregister_reap_work(&self) {
        *self.reap_hook.lock() = None;
    }

    /// Queue `reap_work` on `system_dfl_wq` to sweep closed files and retiring queues.
    pub(crate) fn schedule_reap(&self) {
        let hook = self.reap_hook.lock();
        if let Some(work) = *hook {
            // SAFETY: `work` is pinned and valid while registered under `reap_hook`.
            unsafe {
                bindings::queue_work_on(
                    bindings::wq_misc_consts_WORK_CPU_UNBOUND as core::ffi::c_int,
                    bindings::system_dfl_wq,
                    work,
                );
            }
        }
    }

    pub(crate) fn record_closed_file(&self, file_id: u64) {
        {
            let mut st = self.closed_files.lock();
            st.open_count = st.open_count.saturating_sub(1);
            // Capacity was pre-reserved in `reserve_open_file()` during `open()`.
            if st.ids.push(file_id, GFP_KERNEL).is_err() {
                pr_warn!("gravity: OOM recording closed file_id={}\n", file_id);
            }
        }
        self.schedule_reap();
    }

    pub(crate) fn note_retiring_queue(&self) {
        self.retiring_queues_pending.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn clear_retiring_queues(&self, count: u32) {
        self.retiring_queues_pending
            .fetch_sub(count, Ordering::SeqCst);
    }

    /// Queue `reap_work` if any retired queues are waiting for their final
    /// `Arc<Queue>` reference to drain. Paired with [`Self::note_retiring_queue`]
    /// via `SeqCst` ordering so no retired queue can be stranded.
    pub(crate) fn schedule_reap_if_retiring(&self) {
        if self.retiring_queues_pending.load(Ordering::SeqCst) != 0 {
            self.schedule_reap();
        }
    }

    pub(crate) fn pop_closed_file(&self) -> Option<u64> {
        self.closed_files.lock().ids.pop()
    }
}

/// Device state owned by the active DRM [`drm::Registration`].
///
/// [`PinnedDrop::drop`] stops the async file-reaper, kills all per-queue
/// `drm::JobQueue` instances, stops the IRQ completion worker, and drains all
/// remaining queues/VMs *before* `power` shuts down, `firmware` stops RTKit,
/// and MMIO unmaps.
#[pin_data(PinnedDrop)]
pub(crate) struct GravityRegistrationData<'drm> {
    pub(crate) exec: Arc<GravityExecShared<'drm>>,
    pub(crate) firmware: Arc<Mutex<KBox<FirmwareSession>>>,
    pub(crate) pdev: &'drm platform::Device<Bound>,
    pub(crate) chip: &'static ChipConfig,
    pub(crate) dt: DeviceTreeConfig,
    pub(crate) hw_id: HardwareId,
    pub(crate) sgx: Arc<SgxIoMem<'drm>>,
    pub(crate) asc_primary: Arc<AscIoMem<'drm>>,
    pub(crate) asc_secondary: Option<Arc<AscIoMem<'drm>>>,
    /// Cold-boot snapshot of firmware `__DATA` and bootloader `pagetables`
    /// carveouts so S2R resume can restore a clean initial state before cold-booting
    /// the ASCs again.
    fw_data_backup: KVVec<(crate::dt::MemoryRegion, KVVec<u8>)>,
    /// Points at `mmu`; declared before it so that it is unregistered first.
    pool_shrinker: PoolShrinker,
    #[pin]
    pub(crate) mmu: MmuManager<'drm>,
    /// Keeps `drm_device` alive until after `mmu` drops every remaining VM and BO.
    pub(crate) power: Arc<PowerController>,
    _drm_dev: ARef<GravityDrmDevice>,
    #[pin]
    reap_work: Opaque<bindings::work_struct>,
    #[pin]
    _pin: PhantomPinned,
}

// SAFETY: Every field is `Send`/`Sync` or synchronized under `Mutex`, and
// `reap_work` is only touched through the kernel workqueue API while pinned
// and cancelled synchronously in `PinnedDrop::drop`.
unsafe impl Send for GravityRegistrationData<'_> {}
unsafe impl Sync for GravityRegistrationData<'_> {}

impl<'drm> GravityRegistrationData<'drm> {
    unsafe extern "C" fn reap_work_cb(work: *mut bindings::work_struct) {
        let opaque_ptr: *const Opaque<bindings::work_struct> = work.cast();
        // SAFETY: `opaque_ptr` points to `reap_work` inside a pinned
        // `GravityRegistrationData`, valid until `cancel_work_sync` in `drop`.
        let reg_ptr: *const Self = unsafe { kernel::container_of!(opaque_ptr, Self, reap_work) };
        let reg = unsafe { &*reg_ptr };
        reg.reap_closed_files(&reg._drm_dev);
    }

    /// Park a closed queue for off-scheduler teardown and immediately sweep any
    /// retired queues whose `GravityJob` / `ActiveJob` refs have all dropped.
    pub(crate) fn retire_and_sweep_queue(
        &self,
        driver_data: &GravityDriverData,
        queue: Arc<crate::queue::Queue<'drm>>,
    ) {
        let _pm = self.power.runtime_get().ok();
        self.mmu.retire_queue(driver_data, queue);
        self.mmu.sweep_retiring_queues(driver_data);
    }

    /// Tear down queues and VMs belonging to DRM client files closed without
    /// explicit `QUEUE_DESTROY` / `VM_DESTROY`, and sweep any previously
    /// retired queues whose `drm_gpu_scheduler` jobs have finished freeing.
    pub(crate) fn reap_closed_files(&self, driver_data: &GravityDriverData) {
        let mut _pm = None;
        while let Some(file_id) = driver_data.pop_closed_file() {
            if _pm.is_none() {
                _pm = self.power.runtime_get().ok();
            }
            while let Some(queue) = self.mmu.pop_file_queue(file_id) {
                queue.kill();
                self.mmu.retire_queue(driver_data, queue);
            }
            while let Some(vm) = self.mmu.pop_file_vm(file_id) {
                // `Vm::drop` clears `TTBAT[asid]`, releases FW DMA/VAs, and unmaps.
                drop(vm);
            }
        }
        if driver_data.retiring_queues_pending.load(Ordering::SeqCst) != 0 {
            if _pm.is_none() {
                _pm = self.power.runtime_get().ok();
            }
            self.mmu.sweep_retiring_queues(driver_data);
        }
    }
}

kernel::of_device_table!(
    OF_TABLE,
    <GravityPlatformDriver as platform::Driver>::IdInfo,
    [
        // M1 / M2 (G13 / G14)
        (of::DeviceId::new(c"apple,agx-t8103"), &hw::CHIP_T8103_G13G),
        (of::DeviceId::new(c"apple,agx-t6000"), &hw::CHIP_T6000_G13S),
        (of::DeviceId::new(c"apple,agx-t6001"), &hw::CHIP_T6001_G13C),
        (of::DeviceId::new(c"apple,agx-t6002"), &hw::CHIP_T6002_G13D),
        (of::DeviceId::new(c"apple,agx-t8112"), &hw::CHIP_T8112_G14G),
        (of::DeviceId::new(c"apple,agx-t6020"), &hw::CHIP_T6020_G14S),
        (of::DeviceId::new(c"apple,agx-t6021"), &hw::CHIP_T6021_G14C),
        (of::DeviceId::new(c"apple,agx-t6022"), &hw::CHIP_T6022_G14D),
        // Base M4 (G16G)
        (of::DeviceId::new(c"apple,agx-t8132"), &hw::CHIP_T8132_G16G),
        // M4 Pro / Max (G16S / G16C)
        (of::DeviceId::new(c"apple,agx-t6040"), &hw::CHIP_T6040_G16S),
        (of::DeviceId::new(c"apple,agx-t6041"), &hw::CHIP_T6041_G16C),
        // A18 Pro / MacBook Neo (G17P), M5 (G17G), & M5 Pro / Max (G17S / G17C)
        (of::DeviceId::new(c"apple,agx-t8140"), &hw::CHIP_T8140_G17P),
        (of::DeviceId::new(c"apple,agx-t8142"), &hw::CHIP_T8142_G17G),
        (of::DeviceId::new(c"apple,agx-t6050"), &hw::CHIP_T6050_G17S),
        (of::DeviceId::new(c"apple,agx-t6051"), &hw::CHIP_T6050_G17C),
    ]
);

impl GravityPlatformDriver {
    fn probe_inner<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        id_info: Option<&'bound &'static ChipConfig>,
    ) -> Result<drm::Registration<'bound, GravityDrmDriver>> {
        let chip = *id_info.ok_or(ENODEV)?;
        let dev = pdev.as_ref();

        // Set DMA mask according to the chip's UAT output address size (40 or 42 bits).
        // SAFETY: Called once during `probe()` before any DMA allocation or mapping.
        unsafe {
            if chip.uat.oas <= 40 {
                pdev.dma_set_mask_and_coherent(DmaMask::new::<40>())?;
            } else {
                pdev.dma_set_mask_and_coherent(DmaMask::new::<42>())?;
            }
        }

        let dt = DeviceTreeConfig::parse(dev, chip)?;
        let fw_compat = [
            dt.firmware_compat.major,
            dt.firmware_compat.minor,
            dt.firmware_compat.patch,
        ];
        if !chip.accepts_fw_compat(fw_compat) {
            let req = chip.primary_fw_compat();
            dev_err!(
                dev,
                "{}: unsupported firmware compat {}.{}.{} (expected {}.{}.{})\n",
                chip.name,
                fw_compat[0],
                fw_compat[1],
                fw_compat[2],
                req[0],
                req[1],
                req[2],
            );
            return Err(EINVAL);
        }

        let sgx_req = pdev.io_request_by_name(c"sgx").ok_or_else(|| {
            dev_err!(dev, "missing 'sgx' MMIO resource\n");
            ENODEV
        })?;
        let sgx_map = sgx_req.iomap()?;
        let min_sgx = if chip.sgx_mmio_large {
            SGX_MMIO_SIZE
        } else {
            SGX_MMIO_SIZE_16M
        };
        if sgx_map.size() < min_sgx {
            dev_err!(
                dev,
                "'sgx' MMIO resource too small ({:#x} < {:#x})\n",
                sgx_map.size(),
                min_sgx,
            );
            return Err(EINVAL);
        }
        let sgx = Arc::new(sgx_map, GFP_KERNEL)?;

        let asc_req = pdev.io_request_by_name(c"asc").ok_or_else(|| {
            dev_err!(dev, "missing 'asc' MMIO resource\n");
            ENODEV
        })?;
        let asc_primary = Arc::new(asc_req.iomap_sized::<ASC_MMIO_SIZE>()?, GFP_KERNEL)?;

        let asc_secondary = if chip.is_dual_asc() {
            let sec_req = pdev.io_request_by_name(c"asc-secondary").ok_or_else(|| {
                dev_err!(
                    dev,
                    "missing 'asc-secondary' MMIO resource on dual-ASC GPU\n"
                );
                ENODEV
            })?;
            Some(Arc::new(
                sec_req.iomap_sized::<ASC_MMIO_SIZE>()?,
                GFP_KERNEL,
            )?)
        } else {
            None
        };

        let hw_id = HardwareId::read_from_mmio(&sgx, chip);
        let chip = if hw_id.matches_chip(chip) {
            chip
        } else if let Some(&alt) = chip
            .alternate_variants
            .iter()
            .find(|c| hw_id.matches_chip(c))
        {
            alt
        } else {
            dev_err!(
                dev,
                "GPU hardware ID mismatch for {}: ID_VERSION={:#010x} (gen={:#x} variant={:#x}, expected gen={:#x} variant={:#x})\n",
                chip.name,
                hw_id.id_version,
                hw_id.hw_gen,
                hw_id.hw_variant,
                chip.expected_hw_gen,
                chip.expected_hw_variant,
            );
            return Err(ENODEV);
        };

        dev_info!(
            dev,
            "{} {:?} detected (ID_VERSION={:#010x} COUNTS={:#x}/{:#x} CLUSTERS={:#x}, ASCs={}, fw-compat={}.{}.{}, OPPs={} max={}MHz)\n",
            chip.name,
            hw_id.revision,
            hw_id.id_version,
            hw_id.id_counts_1,
            hw_id.id_counts_2,
            hw_id.id_clusters,
            chip.num_ascs,
            dt.firmware_compat.major,
            dt.firmware_compat.minor,
            dt.firmware_compat.patch,
            dt.core_opps.len(),
            dt.max_freq_mhz(),
        );

        let mut fw_data_backup = KVVec::new();
        for region in [
            Some(dt.regions.firmware),
            dt.regions.firmware_secondary,
            Some(dt.regions.pagetables),
        ]
        .into_iter()
        .flatten()
        {
            let rm = crate::mem::ReservedMem::map(region)?;
            let sz = rm.size();
            rm.invalidate_range(0, sz)?;
            let mut buf = KVVec::new();
            buf.extend_with(sz, 0u8, GFP_KERNEL)?;
            rm.read_bytes(0, &mut buf)?;
            fw_data_backup.push((region, buf), GFP_KERNEL)?;
        }

        let firmware = FirmwareSession::boot(
            pdev,
            chip,
            &dt,
            &hw_id,
            &sgx,
            &asc_primary,
            asc_secondary.as_deref(),
        )?;

        let notify_hub = firmware.notify_hub();
        let firmware = Arc::pin_init(new_mutex!(firmware), GFP_KERNEL)?;
        let slots = MmuSlots::new(chip, firmware.clone())?;
        let power = PowerController::new(pdev.into(), chip, dt.core_opps.len(), firmware.clone())?;
        let unreg_dev =
            drm::UnregisteredDevice::<GravityDrmDriver>::new(pdev, GravityDriverData::new())?;
        let drm_dev = ARef::from(&*unreg_dev);
        let exec = GravityExecShared::new(
            pdev,
            chip,
            sgx.clone(),
            firmware.clone(),
            power.clone(),
            slots.clone(),
            notify_hub,
            drm_dev.clone(),
        )?;
        let reap_key = kernel::static_lock_class!();
        let pool_shrinker = PoolShrinker::new()?;

        let reg_data = pin_init!(GravityRegistrationData {
            exec,
            firmware,
            pdev,
            chip,
            dt,
            hw_id,
            sgx,
            asc_primary,
            asc_secondary,
            fw_data_backup,
            pool_shrinker,
            mmu <- MmuManager::new(slots),
            power,
            _drm_dev: drm_dev.clone(),
            reap_work <- Opaque::ffi_init(|slot: *mut bindings::work_struct| {
                // SAFETY: `slot` is pinned inside `GravityRegistrationData` and
                // unregistered + flushed in `PinnedDrop::drop`.
                unsafe {
                    bindings::init_work_with_key(
                        slot,
                        Some(GravityRegistrationData::reap_work_cb),
                        false,
                        c"gravity_reap_files".as_char_ptr(),
                        reap_key.as_ptr(),
                    );
                }
            }),
            _pin: PhantomPinned,
        });

        // SAFETY: `reg` is stored inside `GravityPlatformData` and dropped in
        // `platform::Driver::unbind` before `devres_release_all()`; it is never
        // leaked or forgotten.
        let reg = unsafe { drm::Registration::new(dev, unreg_dev, reg_data, 0) }?;
        if let Some(guard) = reg.device().registration_guard() {
            let dev_ref = reg.device();
            guard.registration_data_with(|data| {
                // SAFETY: `data` is pinned for the lifetime of `reg`, and
                // `GravityRegistrationData::drop` unregisters + cancels `reap_work`.
                unsafe {
                    dev_ref.register_reap_work(data.reap_work.get());
                }
                // SAFETY: `data.mmu` is pinned, and `pool_shrinker` is declared
                // before it, so the shrinker is freed before `mmu` drops.
                unsafe { data.pool_shrinker.register(&data.mmu) };
                data.power.enable_runtime_pm();
            });
        }
        Ok(reg)
    }
}

impl platform::Driver for GravityPlatformDriver {
    type IdInfo = &'static ChipConfig;
    type Data<'bound> = GravityPlatformData<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&OF_TABLE);

    #[cfg(CONFIG_PM_SLEEP)]
    const HAS_PM: bool = true;

    #[cfg(CONFIG_PM_SLEEP)]
    fn suspend<'bound>(
        _pdev: &'bound platform::Device<Core<'_>>,
        this: Pin<&Self::Data<'bound>>,
    ) -> Result {
        let reg_guard = this.reg.lock();
        if let Some(ref reg) = *reg_guard {
            if let Some(guard) = reg.device().registration_guard() {
                guard.registration_data_with(|data| {
                    for _ in 0..100 {
                        if !data.mmu.any_vm_in_flight() && !data.exec.has_active_jobs() {
                            break;
                        }
                        kernel::time::delay::fsleep(kernel::time::Delta::from_millis(5));
                    }
                    data.exec.pause_for_s2r();
                    data.power.stop_work();
                    let _pm = data.power.runtime_get().ok();
                    let mut fw = data.firmware.lock();
                    data.mmu.suspend_fw_resources(&mut fw, Some(&*data.sgx));
                    data.power.shutdown(Some(&mut fw));
                    fw.suspend_s2r(&data.asc_primary, data.asc_secondary.as_deref());
                });
            }
        }
        Ok(())
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn resume<'bound>(
        _pdev: &'bound platform::Device<Core<'_>>,
        this: Pin<&Self::Data<'bound>>,
    ) -> Result {
        let reg_guard = this.reg.lock();
        let mut res = Ok(());
        if let Some(ref reg) = *reg_guard {
            if let Some(guard) = reg.device().registration_guard() {
                guard.registration_data_with(|data| {
                    let _pm = data.power.runtime_get().ok();
                    let mut fw = data.firmware.lock();
                    for (region, bytes) in data.fw_data_backup.iter() {
                        if let Ok(mut rm) = crate::mem::ReservedMem::map(*region) {
                            let _ = rm.write_bytes(0, bytes);
                            let _ = rm.clean_invalidate_range(0, bytes.len());
                        }
                    }
                    crate::mem::tlbi_vmalle1os();
                    crate::mem::dsb_sy();
                    let hub = fw.notify_hub();
                    match FirmwareSession::boot_with_hub(
                        data.pdev,
                        data.chip,
                        &data.dt,
                        &data.hw_id,
                        &data.sgx,
                        &data.asc_primary,
                        data.asc_secondary.as_deref(),
                        Some(hub),
                    ) {
                        Ok(new_fw) => {
                            *fw = new_fw;
                            drop(fw);
                            data.power.resume_after_s2r();
                            data.exec.resume_after_s2r();
                        }
                        Err(e) => {
                            res = Err(e);
                        }
                    }
                });
            }
        }
        res
    }

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        id_info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound {
        try_pin_init!(GravityPlatformData {
            reg <- new_mutex!(Some(Self::probe_inner(pdev, id_info)?)),
        })
    }

    fn unbind<'bound>(_pdev: &'bound platform::Device<Core<'_>>, this: Pin<&Self::Data<'bound>>) {
        let reg = this.reg.lock().take();
        drop(reg);
    }
}

#[vtable]
impl drm::Driver for GravityDrmDriver {
    type Data = GravityDriverData;
    type RegistrationData<'a> = GravityRegistrationData<'a>;
    type Object = Bo;
    type File = GravityFile;
    type ParentDevice<Ctx: DeviceContext> = platform::Device<Ctx>;

    const INFO: drm::DriverInfo = drm::DriverInfo {
        major: 0,
        minor: 1,
        patchlevel: 0,
        name: c"asahi",
        desc: c"Apple AGX GPU (Gravity)",
    };

    const FEAT_RENDER: bool = true;
    const FEAT_SYNCOBJ: bool = true;
    const FEAT_SYNCOBJ_TIMELINE: bool = true;

    kernel::declare_drm_ioctls! {
        (ASAHI_GET_PARAMS, drm_asahi_get_params, ioctl::RENDER_ALLOW, GravityFile::get_params),
        (ASAHI_GET_TIME, drm_asahi_get_time, ioctl::AUTH | ioctl::RENDER_ALLOW, GravityFile::get_time),
        (ASAHI_VM_CREATE, drm_asahi_vm_create, ioctl::AUTH | ioctl::RENDER_ALLOW, GravityFile::vm_create),
        (ASAHI_VM_DESTROY, drm_asahi_vm_destroy, ioctl::AUTH | ioctl::RENDER_ALLOW, GravityFile::vm_destroy),
        (ASAHI_VM_BIND, drm_asahi_vm_bind, ioctl::AUTH | ioctl::RENDER_ALLOW, GravityFile::vm_bind),
        (ASAHI_GEM_CREATE, drm_asahi_gem_create, ioctl::AUTH | ioctl::RENDER_ALLOW, GravityFile::gem_create),
        (ASAHI_GEM_MMAP_OFFSET, drm_asahi_gem_mmap_offset, ioctl::AUTH | ioctl::RENDER_ALLOW, GravityFile::gem_mmap_offset),
        (ASAHI_GEM_BIND_OBJECT, drm_asahi_gem_bind_object, ioctl::AUTH | ioctl::RENDER_ALLOW, GravityFile::gem_bind_object),
        (ASAHI_QUEUE_CREATE, drm_asahi_queue_create, ioctl::AUTH | ioctl::RENDER_ALLOW, GravityFile::queue_create),
        (ASAHI_QUEUE_DESTROY, drm_asahi_queue_destroy, ioctl::AUTH | ioctl::RENDER_ALLOW, GravityFile::queue_destroy),
        (ASAHI_SUBMIT, drm_asahi_submit, ioctl::AUTH | ioctl::RENDER_ALLOW, GravityFile::submit),
    }
}

#[pinned_drop]
impl PinnedDrop for GravityRegistrationData<'_> {
    fn drop(self: Pin<&mut Self>) {
        // 1. Stop immediate closed-file reaper before tearing down MMU.
        self._drm_dev.unregister_reap_work();
        // SAFETY: `reap_work` is pinned and unregistered from `_drm_dev`.
        unsafe {
            bindings::cancel_work_sync(self.reap_work.get());
        }

        // 2. Kill every queue's `drm::JobQueue` (parking its worker and
        //    canceling queued jobs), then stop the IRQ completion engine and
        //    cancel any remaining in-flight hardware work.
        self.mmu.close_all_queues();
        self.exec.stop();

        // 3. Drain all remaining queues/VMs while `firmware` is still live so
        //    every DMA allocation and `TTBAT` slot is cleanly released.
        {
            let _pm = self.power.runtime_get().ok();
            self.mmu.drain_all_resources();
        }

        // 4. Cancel power idle_work off-lock, ensure runtime PM is active and
        //    disabled before RTKit teardown, release cached firmware PBState
        //    metadata, and shut down power/DVFS before RTKit stops.
        self.power.stop_work();
        self.power.disable_runtime_pm();
        let mut fw = self.firmware.lock();
        self.mmu.slots().release_lane_pool(&mut fw);
        self.mmu.slots().release_cached_tvbs(&mut fw, Some(&*self.sgx));
        self.mmu.slots().release_cached_render_operands(&mut fw);
        self.power.shutdown(Some(&mut fw));
    }
}
