// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Cross-generation GPU power/DVFS and PMP DRAM-bandwidth controller
//! parameterized via [`crate::hw::PowerSpec`] with zero chip-name branches:
//! - [`PowerSpec::FirmwareAutonomous`]: M1/M2 (firmware-autonomous DVFS)
//! - [`PowerSpec::PmpActivityVoteOnly`]: Base M4 (`G16G`, PMP activity vote only)
//! - [`PowerSpec::HostDvfsAndPmpPtd`]: M4 Pro/Max, Neo, M5 (`HwData` floor + PMP PTD + DCS)

use core::ffi::c_void;

use kernel::{
    bindings,
    prelude::*,
    sync::{
        new_mutex,
        Arc,
        Mutex, //
    },
    time::{
        delay::udelay,
        Delta,
        Instant,
        Monotonic, //
    },
    workqueue::{
        self,
        impl_has_delayed_work,
        new_delayed_work,
        DelayedWork,
        WorkItem, //
    }, //
};

use crate::{
    boot::FirmwareSession,
    fw::softfp::SoftF32,
    hw::{
        ChipConfig,
        DvfsPmpProfile,
        PowerSpec, //
    }, //
};

const PMP_DVFS_TAG_BIT61: u64 = 1u64 << 61;
const IDLE_RELEASE_MS: i64 = 450;
const PMP_KEEPALIVE_MS: u32 = 2;
const BUSY_WINDOW_MS: i64 = 120;
const BOOST_SUBMIT_THRESHOLD: u32 = 2;
const PSTATE_IDLE: u32 = 1;
const PSTATE_MAX: u32 = 10;

struct PtdIo {
    read_base: *mut c_void,
    update_base: *mut c_void,
    dcs_base: *mut c_void,
}

// SAFETY: MMIO pointers are only accessed under `PowerController::state` mutex.
unsafe impl Send for PtdIo {}

impl PtdIo {
    fn map(prof: &DvfsPmpProfile) -> Option<Self> {
        if prof.ptd_read_base == 0 || prof.ptd_update_base == 0 || prof.dcs_base == 0 {
            return None;
        }
        // SAFETY: Validated chip PTD read/update and DCS MMIO bases.
        unsafe {
            let read_base = bindings::ioremap(prof.ptd_read_base as bindings::phys_addr_t, 0x4000);
            if read_base.is_null() {
                return None;
            }
            let update_base =
                bindings::ioremap(prof.ptd_update_base as bindings::phys_addr_t, 0x4000);
            if update_base.is_null() {
                bindings::iounmap(read_base);
                return None;
            }
            let dcs_base = bindings::ioremap(prof.dcs_base as bindings::phys_addr_t, 0x1000);
            if dcs_base.is_null() {
                bindings::iounmap(update_base);
                bindings::iounmap(read_base);
                return None;
            }
            Some(Self {
                read_base,
                update_base,
                dcs_base,
            })
        }
    }

    #[inline]
    fn pmp_ready(&self) -> bool {
        // SAFETY: `read_base + 0x10` is within the 0x4000-byte PTD read bank.
        unsafe { (bindings::readq(self.read_base.cast::<u8>().add(0x10).cast()) & 1) != 0 }
    }

    #[inline]
    fn read_ptd(&self, index: u32) -> u64 {
        let off = (index as usize) * 16;
        // SAFETY: PTD read entries have 16-byte stride within 0x4000 bytes.
        unsafe { bindings::readq(self.read_base.cast::<u8>().add(off).cast()) }
    }

    #[inline]
    fn write_ptd(&self, index: u32, val: u64) {
        let off = (index as usize) * 8;
        // SAFETY: PTD update entries have 8-byte stride within 0x4000 bytes.
        unsafe {
            bindings::writeq(val, self.update_base.cast::<u8>().add(off).cast());
        }
    }

    #[inline]
    fn read_dcs_state(&self) -> u32 {
        // SAFETY: DCS state register is at `+0x1c` within the 0x1000-byte DCS bank.
        unsafe { bindings::readl(self.dcs_base.cast::<u8>().add(0x1c).cast()) }
    }
}

impl Drop for PtdIo {
    fn drop(&mut self) {
        // SAFETY: All three pointers were mapped in `PtdIo::map`.
        unsafe {
            bindings::iounmap(self.dcs_base);
            bindings::iounmap(self.update_base);
            bindings::iounmap(self.read_base);
        }
    }
}

struct PowerState {
    io: Option<PtdIo>,
    boosted: bool,
    steady_logged: bool,
    we_asserted_ps_req: bool,
    target_pstate: u32,
    boost_start: Instant<Monotonic>,
    last_pmp_refresh: Instant<Monotonic>,
    window_start: Instant<Monotonic>,
    window_submits: u32,
    last_submit: Instant<Monotonic>,
    stopped: bool,
}

#[pin_data]
pub(crate) struct PowerController {
    chip: &'static ChipConfig,
    spec: PowerSpec,
    firmware: Arc<Mutex<KBox<FirmwareSession>>>,
    #[pin]
    state: Mutex<PowerState>,
    #[pin]
    idle_work: DelayedWork<PowerController>,
}

impl_has_delayed_work! {
    impl HasDelayedWork<Self> for PowerController { self.idle_work }
}

impl WorkItem for PowerController {
    type Pointer = Arc<Self>;

    fn run(this: Arc<Self>) {
        let PowerSpec::HostDvfsAndPmpPtd(prof) = this.spec else {
            // Activity-vote-only idle release path (`G16G`).
            let mut st = this.state.lock();
            if st.stopped || !st.boosted {
                return;
            }
            let idle_ms = st.last_submit.elapsed().as_millis();
            if idle_ms < IDLE_RELEASE_MS {
                let rem_ms = (IDLE_RELEASE_MS - idle_ms).clamp(1, 50) as u32;
                drop(st);
                let _ = workqueue::system_highpri()
                    .enqueue_delayed(this, kernel::time::msecs_to_jiffies(rem_ms));
                return;
            }
            st.boosted = false;
            if matches!(this.spec, PowerSpec::PmpActivityVoteOnly) {
                unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(0) };
            }
            return;
        };

        // Fast path: keep PTD DVFS slot locked without contending on `firmware` mutex.
        {
            let mut st = this.state.lock();
            if st.stopped || !st.boosted {
                return;
            }
            let idle_ms = st.last_submit.elapsed().as_millis();
            if idle_ms < IDLE_RELEASE_MS {
                let target_ps = st.target_pstate;
                let mut asserted = false;
                if let Some(ref io) = st.io {
                    if io.pmp_ready() {
                        let bit = 1u64 << prof.pmp_power_report_bit;
                        let cur_req = io.read_ptd(prof.ptd_ps_req_index);
                        if (cur_req & bit) == 0 {
                            io.write_ptd(prof.ptd_ps_req_index, cur_req | bit);
                            asserted = true;
                        }
                        let dvfs_idx = prof.ptd_dvfs_index + prof.pmp_dvfs_slot;
                        let dvfs_val = PMP_DVFS_TAG_BIT61 | u64::from(target_ps);
                        io.write_ptd(dvfs_idx, dvfs_val);
                    }
                }
                if asserted {
                    st.we_asserted_ps_req = true;
                }
                let rem_ms =
                    (IDLE_RELEASE_MS - idle_ms).clamp(1, i64::from(PMP_KEEPALIVE_MS)) as u32;
                drop(st);
                let jiffies = kernel::time::msecs_to_jiffies(rem_ms);
                let _ = workqueue::system_highpri().enqueue_delayed(this, jiffies);
                return;
            }
        }

        // Idle release path: acquire `firmware` before `state` (strict lock ordering).
        let mut fw = this.firmware.lock();
        let mut st = this.state.lock();
        if st.stopped || !st.boosted {
            return;
        }
        let idle_ms = st.last_submit.elapsed().as_millis();
        if idle_ms < IDLE_RELEASE_MS {
            let rem_ms = (IDLE_RELEASE_MS - idle_ms).clamp(1, i64::from(PMP_KEEPALIVE_MS)) as u32;
            drop(st);
            drop(fw);
            let jiffies = kernel::time::msecs_to_jiffies(rem_ms);
            let _ = workqueue::system_highpri().enqueue_delayed(this, jiffies);
            return;
        }
        if !fw.has_crashed() && st.target_pstate != PSTATE_IDLE {
            let _ = apply_hwdata_pstate(&prof, &mut fw, PSTATE_IDLE);
        }
        this.release_pmp_locked(&prof, &mut st);
    }
}

impl PowerController {
    pub(crate) fn new(
        chip: &'static ChipConfig,
        firmware: Arc<Mutex<KBox<FirmwareSession>>>,
    ) -> Result<Arc<Self>> {
        let spec = chip.boot_profile.power_spec;
        let io = match spec {
            PowerSpec::HostDvfsAndPmpPtd(ref prof) => PtdIo::map(prof),
            PowerSpec::FirmwareAutonomous | PowerSpec::PmpActivityVoteOnly => None,
        };
        let now = Instant::<Monotonic>::now();
        Arc::pin_init(
            try_pin_init!(PowerController {
                chip,
                spec,
                firmware,
                state <- new_mutex!(PowerState {
                    io,
                    boosted: false,
                    steady_logged: false,
                    we_asserted_ps_req: false,
                    target_pstate: PSTATE_IDLE,
                    boost_start: now,
                    last_pmp_refresh: now,
                    window_start: now,
                    window_submits: 0,
                    last_submit: now,
                    stopped: false,
                }),
                idle_work <- new_delayed_work!("gravity_dvfs_idle"),
            }),
            GFP_KERNEL,
        )
    }

    /// Record GPU activity and apply the chip's power/DVFS policy.
    pub(crate) fn on_submit(self: &Arc<Self>, fw: &mut FirmwareSession) {
        match self.spec {
            PowerSpec::FirmwareAutonomous => {}
            PowerSpec::PmpActivityVoteOnly => {
                let mut st = self.state.lock();
                if st.stopped {
                    return;
                }
                st.last_submit = Instant::<Monotonic>::now();
                if !st.boosted {
                    st.boosted = true;
                    unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(1) };
                    drop(st);
                    let _ = workqueue::system_highpri()
                        .enqueue_delayed(self.clone(), kernel::time::msecs_to_jiffies(50));
                }
            }
            PowerSpec::HostDvfsAndPmpPtd(prof) => {
                self.on_submit_ptd(&prof, fw);
            }
        }
    }

    fn on_submit_ptd(self: &Arc<Self>, prof: &DvfsPmpProfile, fw: &mut FirmwareSession) {
        let mut st = self.state.lock();
        if st.stopped {
            return;
        }
        let now = Instant::<Monotonic>::now();
        st.last_submit = now;
        if st.window_start.elapsed().as_millis() >= BUSY_WINDOW_MS {
            st.window_start = now;
            st.window_submits = 1;
        } else {
            st.window_submits = st.window_submits.saturating_add(1);
        }

        let want_boost = st.boosted || st.window_submits >= BOOST_SUBMIT_THRESHOLD;
        let want_pstate = if want_boost { PSTATE_MAX } else { PSTATE_IDLE };

        if want_pstate != st.target_pstate {
            if apply_hwdata_pstate(prof, fw, want_pstate).is_ok() {
                st.target_pstate = want_pstate;
            }
        }

        if want_boost && !st.boosted {
            st.boost_start = now;
            st.last_pmp_refresh = now;
            st.steady_logged = false;
            self.boost_pmp_locked(prof, &mut st, fw, want_pstate);
            drop(st);
            let jiffies = kernel::time::msecs_to_jiffies(PMP_KEEPALIVE_MS);
            let _ = workqueue::system_highpri().enqueue_delayed(self.clone(), jiffies);
        } else if want_boost {
            unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(1) };
            let target_ps = st.target_pstate;
            let mut asserted = false;
            let mut refreshed = false;
            if let Some(ref io) = st.io {
                if io.pmp_ready() {
                    let dvfs_idx = prof.ptd_dvfs_index + prof.pmp_dvfs_slot;
                    let dvfs_val = PMP_DVFS_TAG_BIT61 | u64::from(target_ps);
                    let need_refresh = io.read_ptd(dvfs_idx) != dvfs_val
                        || st.last_pmp_refresh.elapsed().as_millis() >= i64::from(PMP_KEEPALIVE_MS);
                    if need_refresh {
                        let bit = 1u64 << prof.pmp_power_report_bit;
                        let cur_req = io.read_ptd(prof.ptd_ps_req_index);
                        if (cur_req & bit) == 0 {
                            io.write_ptd(prof.ptd_ps_req_index, cur_req | bit);
                            asserted = true;
                        }
                        io.write_ptd(dvfs_idx, dvfs_val);
                        refreshed = true;
                    }
                }
            }
            if refreshed {
                st.last_pmp_refresh = now;
            }
            if asserted {
                st.we_asserted_ps_req = true;
            }
            if !st.steady_logged && st.boost_start.elapsed().as_millis() >= 250 {
                st.steady_logged = true;
                let (dcs_now, ps_req, ps_ack, dvfs_rb, state0) =
                    st.io.as_ref().map_or((0, 0, 0, 0, 0), |io| {
                        let dvfs_idx = prof.ptd_dvfs_index + prof.pmp_dvfs_slot;
                        (
                            io.read_dcs_state(),
                            io.read_ptd(prof.ptd_ps_req_index),
                            io.read_ptd(prof.ptd_ps_ack_index),
                            io.read_ptd(dvfs_idx),
                            io.read_ptd(prof.ptd_dvfs_index + 8),
                        )
                    });
                let (fw_ps, fw_aux) = read_fw_dvfs_telemetry(prof, fw);
                let tgt_rb = {
                    let b = fw.hwdata_bundle_va();
                    let off = prof.hwdata_target_offsets[0] as u64;
                    if b != 0 && off != 0 {
                        fw.read_fw_u32(b + off).unwrap_or(0)
                    } else {
                        0
                    }
                };
                if fw_ps < st.target_pstate {
                    let _ = apply_hwdata_pstate(prof, fw, st.target_pstate);
                }
                pr_info!(
                    "gravity: {} DVFS/PMP steady pstate={} (fw_ps={} fw_aux={:#x} tgt_rb={}) dcs={} state0={:#x} req={:#x} ack={:#x} slot={:#x}\n",
                    self.chip.name,
                    st.target_pstate,
                    fw_ps,
                    fw_aux,
                    tgt_rb,
                    dcs_now,
                    state0,
                    ps_req,
                    ps_ack,
                    dvfs_rb,
                );
            }
        }
    }

    /// Release PMP bandwidth vote & restore GPU base pstate on driver teardown.
    pub(crate) fn shutdown(&self, fw: Option<&mut FirmwareSession>) {
        let mut st = self.state.lock();
        st.stopped = true;
        match self.spec {
            PowerSpec::FirmwareAutonomous => {}
            PowerSpec::PmpActivityVoteOnly => {
                if st.boosted {
                    st.boosted = false;
                    unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(0) };
                }
            }
            PowerSpec::HostDvfsAndPmpPtd(prof) => {
                if let Some(fw) = fw {
                    let _ = apply_hwdata_pstate(&prof, fw, PSTATE_IDLE);
                }
                st.target_pstate = PSTATE_IDLE;
                self.release_pmp_locked(&prof, &mut st);
            }
        }
    }

    fn boost_pmp_locked(
        &self,
        prof: &DvfsPmpProfile,
        st: &mut PowerState,
        fw: &FirmwareSession,
        pstate: u32,
    ) {
        unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(1) };
        let Some(ref io) = st.io else {
            st.boosted = true;
            return;
        };
        if !io.pmp_ready() {
            st.boosted = true;
            return;
        }

        let dcs_before = io.read_dcs_state();
        let bit = 1u64 << prof.pmp_power_report_bit;
        let cur_req = io.read_ptd(prof.ptd_ps_req_index);
        if (cur_req & bit) == 0 {
            io.write_ptd(prof.ptd_ps_req_index, cur_req | bit);
            st.we_asserted_ps_req = true;
            for _ in 0..200 {
                if (io.read_ptd(prof.ptd_ps_ack_index) & bit) != 0 {
                    break;
                }
                udelay(Delta::from_micros(50));
            }
        }

        let dvfs_idx = prof.ptd_dvfs_index + prof.pmp_dvfs_slot;
        let dvfs_val = PMP_DVFS_TAG_BIT61 | u64::from(pstate);
        io.write_ptd(dvfs_idx, dvfs_val);
        udelay(Delta::from_micros(200));

        let dcs_after = io.read_dcs_state();
        let (fw_ps, fw_aux) = read_fw_dvfs_telemetry(prof, fw);
        pr_info!(
            "gravity: {} DVFS/PMP boost pstate={} (fw_ps={} fw_aux={:#x}) dcs={}->{} dvfs_slot={:#x}\n",
            self.chip.name,
            pstate,
            fw_ps,
            fw_aux,
            dcs_before,
            dcs_after,
            dvfs_val,
        );
        st.boosted = true;
    }

    fn release_pmp_locked(&self, prof: &DvfsPmpProfile, st: &mut PowerState) {
        unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(0) };
        if !st.boosted {
            return;
        }
        st.boosted = false;
        st.target_pstate = PSTATE_IDLE;
        if let Some(ref io) = st.io {
            if io.pmp_ready() {
                let dvfs_idx = prof.ptd_dvfs_index + prof.pmp_dvfs_slot;
                io.write_ptd(dvfs_idx, PMP_DVFS_TAG_BIT61);
                if st.we_asserted_ps_req {
                    let bit = 1u64 << prof.pmp_power_report_bit;
                    let cur_req = io.read_ptd(prof.ptd_ps_req_index);
                    io.write_ptd(prof.ptd_ps_req_index, cur_req & !bit);
                    st.we_asserted_ps_req = false;
                }
                udelay(Delta::from_micros(200));
                let dcs_now = io.read_dcs_state();
                pr_info!(
                    "gravity: {} DVFS/PMP idle release dcs={}\n",
                    self.chip.name,
                    dcs_now,
                );
            }
        }
    }
}

/// Update live GPU firmware `HwData` DVFS base/target pstate inputs.
fn apply_hwdata_pstate(prof: &DvfsPmpProfile, fw: &mut FirmwareSession, pstate: u32) -> Result {
    let bundle_va = fw.hwdata_bundle_va();
    if bundle_va == 0 {
        return Ok(());
    }
    let scaled = pstate.clamp(PSTATE_IDLE, PSTATE_MAX) * 100;
    if prof.hwdata_scale_offset != 0 {
        let scale = SoftF32::from_u32(1000u32.saturating_sub(scaled)) / SoftF32::from_u32(95);
        fw.write_fw_u32(bundle_va + prof.hwdata_scale_offset as u64, scale.to_bits())?;
        for &off in &prof.hwdata_target_offsets {
            if off != 0 {
                fw.write_fw_u32(bundle_va + off as u64, scaled)?;
            }
        }
    }
    Ok(())
}

/// Read live firmware DVFS telemetry `(actual_pstate, aux_or_mhz_bits)` using
/// data-driven offsets from [`DvfsPmpProfile`].
fn read_fw_dvfs_telemetry(prof: &DvfsPmpProfile, fw: &FirmwareSession) -> (u32, u32) {
    let bundle_va = fw.hwdata_bundle_va();
    if bundle_va == 0 || prof.telemetry_ps_offset == 0 {
        return (0, 0);
    }
    let ps = fw
        .read_fw_u32(bundle_va + prof.telemetry_ps_offset as u64)
        .unwrap_or(0);
    let aux = if prof.telemetry_aux_offset != 0 {
        fw.read_fw_u32(bundle_va + prof.telemetry_aux_offset as u64)
            .unwrap_or(0)
    } else {
        0
    };
    (ps, aux)
}
