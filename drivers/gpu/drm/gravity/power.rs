// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Cross-generation GPU power/DVFS and PMP DRAM-bandwidth controller
//! parameterized via [`crate::hw::PowerSpec`] with zero chip-name branches:
//! - [`PowerSpec::FirmwareAutonomous`]: M1/M2 (firmware-autonomous DVFS)
//! - [`PowerSpec::PmpActivityVoteOnly`]: Base M4 (`G16G`, PMP activity vote only)
//! - [`PowerSpec::HostDvfsAndPmpPtd`]: M4 Pro/Max, Neo, M5 (`HwData` floor + PMP PTD + DCS)

use core::ffi::c_void;
use core::sync::atomic::{
    AtomicBool,
    AtomicU32,
    AtomicU64,
    Ordering, //
};

use kernel::{
    bindings,
    error::to_result,
    platform,
    prelude::*,
    sync::{
        aref::ARef,
        new_mutex,
        Arc,
        Mutex, //
    },
    time::{
        delay::fsleep,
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
    fw::{
        hwdata::DvfsPstateControls,
        softfp::SoftF32, //
    },
    hw::{
        ChipConfig,
        DvfsPmpProfile,
        PowerSpec, //
    }, //
};

const PMP_DVFS_TAG_BIT61: u64 = 1u64 << 61;
const IDLE_RELEASE_MS: i64 = 120;
const PMP_KEEPALIVE_MS: u32 = 25;
const BOOST_BURST_WINDOW_NS: u64 = 120_000_000;
const BOOST_SUBMIT_THRESHOLD: u32 = 2;
const RPM_AUTOSUSPEND_DELAY_MS: i32 = 50;
const PSTATE_IDLE: u32 = 1;

/// RAII runtime-PM reference for the GPU platform device.
///
/// While held, `pmp-gfx` (and its parent genpd hierarchy) stays active; on drop
/// the last-busy timestamp is updated and autosuspend is armed.
pub(crate) struct RuntimePmGuard {
    dev: Option<ARef<platform::Device>>,
}

impl Drop for RuntimePmGuard {
    fn drop(&mut self) {
        if let Some(ref pdev) = self.dev {
            let raw = pdev.as_ref().as_raw();
            // SAFETY: Matches the `pm_runtime_resume_and_get` taken in `runtime_get`.
            unsafe {
                bindings::pm_runtime_mark_last_busy(raw);
                let _ = bindings::pm_runtime_put_autosuspend(raw);
            }
        }
    }
}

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
    initial_pmp_idle_retries: u8,
    boost_rpm: Option<RuntimePmGuard>,
    target_pstate: u32,
    boost_start: Instant<Monotonic>,
    last_pmp_refresh: Instant<Monotonic>,
    stopped: bool,
}

#[pin_data]
pub(crate) struct PowerController {
    pdev: ARef<platform::Device>,
    chip: &'static ChipConfig,
    spec: PowerSpec,
    max_pstate: u32,
    firmware: Arc<Mutex<KBox<FirmwareSession>>>,
    rpm_enabled: AtomicBool,
    boosted_fast: AtomicBool,
    boost_pending: AtomicBool,
    last_submit_ns: AtomicU64,
    burst_start_ns: AtomicU64,
    submit_count: AtomicU32,
    #[pin]
    state: Mutex<PowerState>,
    #[pin]
    idle_work: DelayedWork<PowerController>,
}

impl_has_delayed_work! {
    impl HasDelayedWork<Self> for PowerController { self.idle_work }
}

enum PowerStep {
    Done,
    RescheduleMs(u32),
    Continue,
}

impl PowerController {
    #[inline]
    fn idle_ms_since_submit(&self) -> i64 {
        let now_ns = crate::mem::gpu_timestamp_ns();
        let last_ns = self.last_submit_ns.load(Ordering::Relaxed);
        (now_ns.saturating_sub(last_ns) / 1_000_000) as i64
    }

    fn run_vote_only(&self) -> Option<u32> {
        let mut st = self.state.lock();
        if st.stopped {
            return None;
        }
        let idle_ms = self.idle_ms_since_submit();
        if self.boost_pending.swap(false, Ordering::AcqRel)
            && !st.boosted
            && idle_ms < IDLE_RELEASE_MS
        {
            st.boosted = true;
            self.boosted_fast.store(true, Ordering::Release);
            if matches!(self.spec, PowerSpec::PmpActivityVoteOnly) {
                unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(1) };
            }
            return Some(50);
        }
        if !st.boosted {
            return None;
        }
        if idle_ms < IDLE_RELEASE_MS {
            return Some((IDLE_RELEASE_MS - idle_ms).clamp(1, 50) as u32);
        }
        st.boosted = false;
        self.boosted_fast.store(false, Ordering::Release);
        self.submit_count.store(0, Ordering::Relaxed);
        if matches!(self.spec, PowerSpec::PmpActivityVoteOnly) {
            unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(0) };
        }
        None
    }

    fn run_host_dvfs(&self, prof: &DvfsPmpProfile) -> Option<u32> {
        if let Some(retry_ms) = self.try_initial_pmp_idle(prof) {
            if !self.boost_pending.load(Ordering::Acquire) {
                return Some(retry_ms);
            }
        }
        match self.try_async_boost(prof) {
            PowerStep::Done => return None,
            PowerStep::RescheduleMs(ms) => return Some(ms),
            PowerStep::Continue => {}
        }
        match self.try_keepalive(prof) {
            PowerStep::Done => return None,
            PowerStep::RescheduleMs(ms) => return Some(ms),
            PowerStep::Continue => {}
        }
        self.release_idle(prof)
    }

    fn try_initial_pmp_idle(&self, prof: &DvfsPmpProfile) -> Option<u32> {
        let mut st = self.state.lock();
        if st.stopped || st.boosted || st.initial_pmp_idle_retries == 0 {
            return None;
        }
        if let Some(ref io) = st.io {
            if io.pmp_ready() {
                let dvfs_idx = prof.ptd_dvfs_index + prof.pmp_dvfs_slot;
                io.write_ptd(dvfs_idx, PMP_DVFS_TAG_BIT61);
                st.initial_pmp_idle_retries = 0;
                return None;
            }
            st.initial_pmp_idle_retries -= 1;
            if st.initial_pmp_idle_retries > 0 {
                return Some(500);
            }
        } else {
            st.initial_pmp_idle_retries = 0;
        }
        None
    }

    /// Async boost path: runs off the submit hot path (never blocks submitters).
    fn try_async_boost(&self, prof: &DvfsPmpProfile) -> PowerStep {
        if !self.boost_pending.swap(false, Ordering::AcqRel) {
            return PowerStep::Continue;
        }
        if self.idle_ms_since_submit() >= IDLE_RELEASE_MS {
            return PowerStep::Continue;
        }
        let Some(need_hwdata) = self.activate_boost_pmp(prof) else {
            return PowerStep::Done;
        };
        if need_hwdata {
            self.apply_boost_hwdata(prof);
        }
        PowerStep::RescheduleMs(PMP_KEEPALIVE_MS)
    }

    fn activate_boost_pmp(&self, prof: &DvfsPmpProfile) -> Option<bool> {
        let mut st = self.state.lock();
        if st.stopped {
            return None;
        }
        if st.boosted {
            return Some(false);
        }
        let now = Instant::<Monotonic>::now();
        st.boost_start = now;
        st.last_pmp_refresh = now;
        st.steady_logged = false;
        self.boost_pmp_locked(prof, &mut st, self.max_pstate);
        self.boosted_fast.store(true, Ordering::Release);
        Some(st.target_pstate != self.max_pstate)
    }

    fn apply_boost_hwdata(&self, prof: &DvfsPmpProfile) {
        let mut fw = self.firmware.lock();
        let mut st = self.state.lock();
        if !st.stopped && !fw.has_crashed() {
            if apply_hwdata_pstate(prof, &mut fw, self.max_pstate, self.max_pstate).is_ok() {
                st.target_pstate = self.max_pstate;
            }
        }
    }

    /// Fast keepalive path: keep PTD DVFS slot locked without contending on `firmware` mutex.
    fn try_keepalive(&self, prof: &DvfsPmpProfile) -> PowerStep {
        let mut st = self.state.lock();
        if st.stopped || !st.boosted {
            return PowerStep::Done;
        }
        let idle_ms = self.idle_ms_since_submit();
        if idle_ms >= IDLE_RELEASE_MS {
            return PowerStep::Continue;
        }
        unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(1) };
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
        st.last_pmp_refresh = Instant::<Monotonic>::now();
        let rem_ms = (IDLE_RELEASE_MS - idle_ms).clamp(1, i64::from(PMP_KEEPALIVE_MS)) as u32;
        PowerStep::RescheduleMs(rem_ms)
    }

    /// Idle release path: acquire `firmware` before `state` (strict lock ordering).
    fn release_idle(&self, prof: &DvfsPmpProfile) -> Option<u32> {
        let mut fw = self.firmware.lock();
        let mut st = self.state.lock();
        if st.stopped || !st.boosted {
            return None;
        }
        let idle_ms = self.idle_ms_since_submit();
        if idle_ms < IDLE_RELEASE_MS {
            return Some((IDLE_RELEASE_MS - idle_ms).clamp(1, i64::from(PMP_KEEPALIVE_MS)) as u32);
        }
        if !fw.has_crashed() && st.target_pstate != PSTATE_IDLE {
            let _ = apply_hwdata_pstate(prof, &mut fw, PSTATE_IDLE, self.max_pstate);
        }
        self.boosted_fast.store(false, Ordering::Release);
        self.submit_count.store(0, Ordering::Relaxed);
        self.release_pmp_locked(prof, &mut st);
        None
    }
}

impl WorkItem for PowerController {
    type Pointer = Arc<Self>;

    fn run(this: Arc<Self>) {
        let reschedule_ms = match this.spec {
            PowerSpec::HostDvfsAndPmpPtd(prof) => this.run_host_dvfs(&prof),
            _ => this.run_vote_only(),
        };
        if let Some(delay_ms) = reschedule_ms {
            let jiffies = kernel::time::msecs_to_jiffies(delay_ms);
            let _ = workqueue::system_highpri().enqueue_delayed(this, jiffies);
        }
    }
}

impl PowerController {
    pub(crate) fn new(
        pdev: ARef<platform::Device>,
        chip: &'static ChipConfig,
        opp_count: usize,
        firmware: Arc<Mutex<KBox<FirmwareSession>>>,
    ) -> Result<Arc<Self>> {
        let spec = chip.boot_profile.power_spec;
        let max_pstate = if opp_count > 1 {
            (opp_count - 1) as u32
        } else {
            chip.boot_profile.default_max_pstate
        };
        let io = match spec {
            PowerSpec::HostDvfsAndPmpPtd(ref prof) => PtdIo::map(prof),
            PowerSpec::FirmwareAutonomous | PowerSpec::PmpActivityVoteOnly => None,
        };
        let now = Instant::<Monotonic>::now();
        Arc::pin_init(
            try_pin_init!(PowerController {
                pdev,
                chip,
                spec,
                max_pstate,
                firmware,
                rpm_enabled: AtomicBool::new(false),
                boosted_fast: AtomicBool::new(false),
                boost_pending: AtomicBool::new(false),
                last_submit_ns: AtomicU64::new(0),
                burst_start_ns: AtomicU64::new(0),
                submit_count: AtomicU32::new(0),
                state <- new_mutex!(PowerState {
                    io,
                    boosted: false,
                    steady_logged: false,
                    we_asserted_ps_req: false,
                    initial_pmp_idle_retries: 0,
                    boost_rpm: None,
                    target_pstate: PSTATE_IDLE,
                    boost_start: now,
                    last_pmp_refresh: now,
                    stopped: false,
                }),
                idle_work <- new_delayed_work!("gravity_dvfs_idle"),
            }),
            GFP_KERNEL,
        )
    }

    /// Program the GPU DVFS/PMP idle floor once after cold firmware boot so
    /// boot-time pstates do not linger before the first workload burst.
    fn apply_initial_idle(self: &Arc<Self>) {
        match self.spec {
            PowerSpec::FirmwareAutonomous => {}
            PowerSpec::PmpActivityVoteOnly => {
                unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(0) };
            }
            PowerSpec::HostDvfsAndPmpPtd(prof) => {
                let mut fw = self.firmware.lock();
                let mut st = self.state.lock();
                if !st.stopped && !fw.has_crashed() {
                    let _ = apply_hwdata_pstate(&prof, &mut fw, PSTATE_IDLE, self.max_pstate);
                }
                st.target_pstate = PSTATE_IDLE;
                unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(0) };
                let mut need_retry = false;
                if let Some(ref io) = st.io {
                    if io.pmp_ready() {
                        let dvfs_idx = prof.ptd_dvfs_index + prof.pmp_dvfs_slot;
                        io.write_ptd(dvfs_idx, PMP_DVFS_TAG_BIT61);
                    } else {
                        st.initial_pmp_idle_retries = 12;
                        need_retry = true;
                    }
                }
                drop(st);
                drop(fw);
                if need_retry {
                    let jiffies = kernel::time::msecs_to_jiffies(500);
                    let _ = workqueue::system_highpri().enqueue_delayed(self.clone(), jiffies);
                }
            }
        }
    }

    /// Enable Linux runtime PM autosuspend on the GPU platform device so its
    /// attached power domain (`pmp-gfx`) powers down automatically when idle.
    pub(crate) fn enable_runtime_pm(self: &Arc<Self>) {
        if self.rpm_enabled.swap(true, Ordering::AcqRel) {
            return;
        }
        self.apply_initial_idle();
        let raw = self.pdev.as_ref().as_raw();
        // SAFETY: `self.pdev` is bound and active after cold firmware boot;
        // `get_noresume` pairs with `put_autosuspend` so `usage_count` stays balanced.
        unsafe {
            bindings::pm_runtime_get_noresume(raw);
            let _ = bindings::pm_runtime_set_active(raw);
            bindings::pm_runtime_set_autosuspend_delay(raw, RPM_AUTOSUSPEND_DELAY_MS);
            bindings::pm_runtime_use_autosuspend(raw);
            bindings::pm_runtime_enable(raw);
            bindings::pm_runtime_mark_last_busy(raw);
            let _ = bindings::pm_runtime_put_autosuspend(raw);
        }
    }

    /// Ensure the GPU power domain is active and disable runtime PM before teardown.
    pub(crate) fn disable_runtime_pm(&self) {
        if !self.rpm_enabled.swap(false, Ordering::AcqRel) {
            return;
        }
        let raw = self.pdev.as_ref().as_raw();
        // SAFETY: Matches `enable_runtime_pm`; brings the device active before
        // disabling runtime PM so `FirmwareSession::drop` can shut down RTKit safely.
        unsafe {
            let _ = bindings::pm_runtime_resume_and_get(raw);
            bindings::pm_runtime_dont_use_autosuspend(raw);
            bindings::pm_runtime_disable(raw);
            bindings::pm_runtime_put_noidle(raw);
        }
    }

    /// Resume the GPU platform device and return an RAII guard that arms
    /// runtime-PM autosuspend when dropped.
    pub(crate) fn runtime_get(&self) -> Result<RuntimePmGuard> {
        if !self.rpm_enabled.load(Ordering::Acquire) {
            return Ok(RuntimePmGuard { dev: None });
        }
        let raw = self.pdev.as_ref().as_raw();
        // SAFETY: `self.pdev` is valid for the lifetime of `PowerController`.
        to_result(unsafe { bindings::pm_runtime_resume_and_get(raw) })?;
        Ok(RuntimePmGuard {
            dev: Some(self.pdev.clone()),
        })
    }

    /// Record GPU activity lock-free on the submission hot path; async boost,
    /// keepalive, and idle release run on `system_highpri()`.
    pub(crate) fn on_submit(self: &Arc<Self>) {
        if matches!(self.spec, PowerSpec::FirmwareAutonomous) {
            return;
        }
        let now_ns = crate::mem::gpu_timestamp_ns();
        self.last_submit_ns.store(now_ns, Ordering::Relaxed);
        if self.boosted_fast.load(Ordering::Acquire) {
            return;
        }
        let threshold = match self.spec {
            PowerSpec::PmpActivityVoteOnly => 1,
            PowerSpec::HostDvfsAndPmpPtd(_) => BOOST_SUBMIT_THRESHOLD,
            PowerSpec::FirmwareAutonomous => return,
        };
        let burst_start = self.burst_start_ns.load(Ordering::Relaxed);
        let cnt = if burst_start == 0
            || now_ns.saturating_sub(burst_start) > BOOST_BURST_WINDOW_NS
        {
            self.burst_start_ns.store(now_ns, Ordering::Relaxed);
            self.submit_count.store(1, Ordering::Relaxed);
            1
        } else {
            self.submit_count
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1)
        };
        if cnt >= threshold && !self.boost_pending.swap(true, Ordering::AcqRel) {
            let _ = workqueue::system_highpri().enqueue_delayed(self.clone(), 0);
        }
    }

    /// Synchronously stop and cancel `idle_work` BEFORE acquiring `firmware.lock()`.
    pub(crate) fn stop_work(&self) {
        self.state.lock().stopped = true;
        // SAFETY: `self.idle_work` is initialized and pinned inside `Arc<Self>`,
        // and no lock taken by `PowerController::run` is held here.
        unsafe {
            let work = <Self as kernel::workqueue::HasWork<Self>>::raw_get_work(
                core::ptr::from_ref(self) as *mut Self,
            )
            .cast::<bindings::work_struct>();
            let dwork = kernel::container_of!(work, bindings::delayed_work, work);
            bindings::cancel_delayed_work_sync(dwork);
        }
    }

    /// Re-enable power/DVFS management after system S2R resume.
    pub(crate) fn resume_after_s2r(self: &Arc<Self>) {
        self.boosted_fast.store(false, Ordering::Release);
        self.boost_pending.store(false, Ordering::Release);
        self.submit_count.store(0, Ordering::Relaxed);
        self.burst_start_ns.store(0, Ordering::Relaxed);
        self.state.lock().stopped = false;
        self.apply_initial_idle();
    }

    /// Release PMP bandwidth vote & restore GPU base pstate on driver teardown.
    pub(crate) fn shutdown(&self, fw: Option<&mut FirmwareSession>) {
        let mut st = self.state.lock();
        st.stopped = true;
        self.boosted_fast.store(false, Ordering::Release);
        self.boost_pending.store(false, Ordering::Release);
        self.submit_count.store(0, Ordering::Relaxed);
        self.burst_start_ns.store(0, Ordering::Relaxed);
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
                    let _ = apply_hwdata_pstate(&prof, fw, PSTATE_IDLE, self.max_pstate);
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
        pstate: u32,
    ) {
        if st.boost_rpm.is_none() {
            if let Ok(guard) = self.runtime_get() {
                st.boost_rpm = Some(guard);
            }
        }
        unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(1) };
        let Some(ref io) = st.io else {
            st.boosted = true;
            return;
        };
        if !io.pmp_ready() {
            st.boosted = true;
            return;
        }

        let bit = 1u64 << prof.pmp_power_report_bit;
        let cur_req = io.read_ptd(prof.ptd_ps_req_index);
        if (cur_req & bit) == 0 {
            io.write_ptd(prof.ptd_ps_req_index, cur_req | bit);
            st.we_asserted_ps_req = true;
            for _ in 0..200 {
                if (io.read_ptd(prof.ptd_ps_ack_index) & bit) != 0 {
                    break;
                }
                fsleep(Delta::from_micros(50));
            }
        }

        let dvfs_idx = prof.ptd_dvfs_index + prof.pmp_dvfs_slot;
        let dvfs_val = PMP_DVFS_TAG_BIT61 | u64::from(pstate);
        io.write_ptd(dvfs_idx, dvfs_val);
        st.boosted = true;
    }

    fn release_pmp_locked(&self, prof: &DvfsPmpProfile, st: &mut PowerState) {
        unsafe { bindings::apple_pmp_cpu_vote_gpu_activity(0) };
        if !st.boosted {
            st.boost_rpm = None;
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
            }
        }
        st.boost_rpm = None;
    }
}

/// Update live GPU firmware `HwData` DVFS base/target pstate inputs.
fn apply_hwdata_pstate(
    prof: &DvfsPmpProfile,
    fw: &mut FirmwareSession,
    pstate: u32,
    max_pstate: u32,
) -> Result {
    let bundle_va = fw.hwdata_bundle_va();
    if bundle_va == 0 {
        return Ok(());
    }
    let scaled = pstate.clamp(PSTATE_IDLE, max_pstate) * 100;
    if prof.hwdata_scale_offset != 0 {
        let max_scaled = max_pstate.saturating_mul(100);
        let scale = SoftF32::from_u32(max_scaled.saturating_sub(scaled)) / SoftF32::from_u32(95);
        let ctl: &mut DvfsPstateControls =
            fw.fw_mut(bundle_va + prof.hwdata_scale_offset as u64)?;
        ctl.slope_scale = scale.to_bits().into();
        ctl.base_pstate = scaled.into();
        ctl.target_pstate = scaled.into();
        ctl.active_pstate = scaled.into();
    }
    Ok(())
}

