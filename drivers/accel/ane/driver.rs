// SPDX-License-Identifier: GPL-2.0
// Copyright 2026 The Gravity Linux Contributors

use kernel::{
    device::{Core, DeviceContext},
    dma::{Device as _, DmaMask},
    drm::{self, ioctl, sched::Scheduler},
    new_mutex, of, platform,
    pm::DomainAttachments as Domains,
    prelude::*,
    sync::{aref::ARef, Arc, Mutex},
};

use crate::{file::File, firmware::Firmware, gem::AneObject, job::Job};

pub(crate) struct AneDrmDriver;
pub(crate) struct AnePlatformDriver;
pub(crate) type AneDevice<C = drm::Normal> = drm::Device<AneDrmDriver, C>;

pub(crate) struct Hardware {
    pub(crate) chip_id: u32,
    // M1's binding count is established by Eileen's driver. M5 is unknown.
    pub(crate) bindings: u32,
    pub(crate) num_dies: u32,
    pub(crate) num_engines_total: u32,
    pub(crate) num_cores_total: u32,
    // Witnessed local controls, not the M1 task-manager register interface.
    local_access_offsets: Option<&'static [usize]>,
    pwgate_regs: Option<(u64, u64)>,
    gpio_base: usize,
    pub(crate) data_offset: usize,
}

const T8103: Hardware = Hardware {
    chip_id: 0x8103,
    pwgate_regs: None,
    gpio_base: 0x1880028,
    bindings: 32,
    num_dies: 1,
    num_engines_total: 1,
    num_cores_total: 16,
    local_access_offsets: None,
    data_offset: 0,
};
const T6000: Hardware = Hardware {
    chip_id: 0x6000,
    pwgate_regs: None,
    gpio_base: 0x1880028,
    bindings: 32,
    num_dies: 1,
    num_engines_total: 1,
    num_cores_total: 16,
    local_access_offsets: None,
    data_offset: 0,
};
const T6041: Hardware = Hardware {
    chip_id: 0x6041,
    pwgate_regs: Some((0x5_022a_1a9c, 0x5_0228_c008)),
    gpio_base: 0x1880020,
    bindings: 0,
    num_dies: 1,
    num_engines_total: 1,
    num_cores_total: 16,
    local_access_offsets: Some(&[0x18a4000, 0x18a4008]),
    data_offset: 0xc0000,
};
const T8140: Hardware = Hardware {
    chip_id: 0x8140,
    pwgate_regs: None,
    gpio_base: 0x1880020,
    bindings: 0,
    num_dies: 1,
    num_engines_total: 1,
    num_cores_total: 16,
    local_access_offsets: Some(&[0x18a4000, 0x18a4008]),
    data_offset: 0xc0000,
};
const T8142: Hardware = Hardware {
    chip_id: 0x8142,
    pwgate_regs: None,
    gpio_base: 0x1880028,
    bindings: 0,
    num_dies: 1,
    num_engines_total: 1,
    num_cores_total: 16,
    local_access_offsets: Some(&[0x18a4000, 0x18a4008]),
    data_offset: 0xec000,
};
const T6050: Hardware = Hardware {
    chip_id: 0x6050,
    pwgate_regs: None,
    gpio_base: 0x1880028,
    bindings: 0,
    num_dies: 1,
    num_engines_total: 1,
    num_cores_total: 16,
    local_access_offsets: Some(&[0x18a4000, 0x18a4008]),
    data_offset: 0xc0000,
};

pub(crate) struct RegistrationData<'bound> {
    pub(crate) hardware: &'static Hardware,
    pub(crate) firmware: Option<Arc<Mutex<Firmware<'bound>>>>,
    pub(crate) scheduler: Option<Scheduler<Job>>,
}

pub(crate) struct Ane<'bound> {
    #[cfg(CONFIG_PM_SLEEP)]
    firmware: Option<Arc<Mutex<Firmware<'bound>>>>,
    _drm: ARef<AneDevice>,
    _registration: drm::Registration<'bound, AneDrmDriver>,
}

kernel::of_device_table!(
    OF_TABLE,
    <AnePlatformDriver as platform::Driver>::IdInfo,
    [
        (of::DeviceId::new(c"apple,t8103-ane"), &T8103),
        (of::DeviceId::new(c"apple,t6000-ane"), &T6000),
        (of::DeviceId::new(c"apple,t6041-ane"), &T6041),
        (of::DeviceId::new(c"apple,t8140-ane"), &T8140),
        (of::DeviceId::new(c"apple,t8142-ane"), &T8142),
        (of::DeviceId::new(c"apple,t6050-ane"), &T6050),
    ]
);

impl platform::Driver for AnePlatformDriver {
    type IdInfo = &'static Hardware;
    type Data<'bound> = Ane<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&OF_TABLE);
    #[cfg(CONFIG_PM_SLEEP)]
    const HAS_PM: bool = true;

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound {
        let hardware = *info.ok_or(ENODEV)?;
        let (firmware, scheduler) = if let Some(offsets) = hardware.local_access_offsets {
            let power = Domains::attach(pdev.as_ref())?;
            let mmio = pdev.io_request_by_name(c"engine").ok_or(ENODEV)?.iomap()?;
            // SAFETY: Probe owns the device; no DMA allocations exist yet.
            unsafe { pdev.dma_set_mask_and_coherent(DmaMask::new::<42>())? };
            let irq = pdev.irq_by_name(c"ipc")?;
            match Firmware::start(pdev.as_ref(), mmio, irq, power, offsets, hardware.gpio_base, hardware.data_offset, hardware.pwgate_regs) {
                Ok(fw) => {
                    dev_info!(
                        pdev.as_ref(),
                        "ANE firmware IPC ready, timer {} Hz\n",
                        fw.clock_hz
                    );
                    let scheduler = Scheduler::new(pdev.as_ref(), 4, 1, 0, 10000, c"apple-ane")?;
                    (
                        Some(Arc::pin_init(new_mutex!(fw), GFP_KERNEL)?),
                        Some(scheduler),
                    )
                }
                Err(ENOENT) => {
                    dev_info!(pdev.as_ref(), "ANE firmware mappings unavailable\n");
                    (None, None)
                }
                Err(err) => return Err(err),
            }
        } else {
            (None, None)
        };
        #[cfg(CONFIG_PM_SLEEP)]
        let pm_firmware = firmware.clone();
        let drm = drm::UnregisteredDevice::<AneDrmDriver>::new(pdev, Ok(()))?;
        // SAFETY: The registration is owned by the bus driver data and dropped
        // on unbind. No references to the registration data can outlive it.
        let registration = unsafe {
            drm::Registration::new(
                pdev.as_ref(),
                drm,
                Ok::<_, Error>(RegistrationData {
                    hardware,
                    firmware,
                    scheduler,
                }),
                0,
            )?
        };
        dev_info!(
            pdev.as_ref(),
            "ANE {:#x}: accelerator registered\n",
            hardware.chip_id
        );
        Ok(Ane {
            #[cfg(CONFIG_PM_SLEEP)]
            firmware: pm_firmware,
            _drm: registration.device().into(),
            _registration: registration,
        })
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn prepare<'bound>(
        _pdev: &'bound platform::Device<Core<'_>>,
        this: Pin<&Self::Data<'bound>>,
    ) -> Result {
        if let Some(ref fw) = this.firmware {
            if !Domains::is_s2idle() {
                fw.lock().prepare_for_s2r()?;
            }
        }
        Ok(())
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn suspend<'bound>(
        _pdev: &'bound platform::Device<Core<'_>>,
        this: Pin<&Self::Data<'bound>>,
    ) -> Result {
        if let Some(ref fw) = this.firmware {
            if Domains::is_s2idle() {
                fw.lock().retain_for_s2idle();
            }
        }
        Ok(())
    }

    #[cfg(CONFIG_PM_SLEEP)]
    fn complete<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        this: Pin<&Self::Data<'bound>>,
    ) {
        if let Some(ref fw) = this.firmware {
            if let Err(err) = fw.lock().complete_from_s2r() {
                dev_err!(pdev.as_ref(), "ANE S2R resume failed: {:?}\n", err);
            }
        }
    }
}

#[vtable]
impl drm::Driver for AneDrmDriver {
    type Data = ();
    type RegistrationData<'a> = RegistrationData<'a>;
    type File = File;
    type Object = drm::gem::shmem::Object<AneObject>;
    type ParentDevice<C: DeviceContext> = platform::Device<C>;

    const INFO: drm::DriverInfo = drm::DriverInfo {
        major: 0,
        minor: 0,
        patchlevel: 0,
        name: c"apple-ane",
        desc: c"Apple Neural Engine",
    };
    const FEAT_ACCEL: bool = true;
    const FEAT_SYNCOBJ: bool = true;
    const FEAT_SYNCOBJ_TIMELINE: bool = true;

    kernel::declare_drm_ioctls! {
        (ANE_GET_INFO, drm_ane_get_info, ioctl::RENDER_ALLOW, File::get_info),
        (ANE_BO_CREATE, drm_ane_bo_create, ioctl::RENDER_ALLOW, File::bo_create),
        (ANE_BO_MMAP_OFFSET, drm_ane_bo_mmap_offset, ioctl::RENDER_ALLOW, File::bo_mmap_offset),
        (ANE_PROGRAM_UPLOAD, drm_ane_program_upload, ioctl::RENDER_ALLOW, File::program_upload),
        (ANE_PROGRAM_DESTROY, drm_ane_program_destroy, ioctl::RENDER_ALLOW, File::program_destroy),
        (ANE_SUBMIT, drm_ane_submit, ioctl::RENDER_ALLOW, File::submit),
    }
}
