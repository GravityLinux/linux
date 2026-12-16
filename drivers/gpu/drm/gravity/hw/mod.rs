// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Chip catalog, hardware identification, and static per-SoC configuration
//! spanning all five Apple Silicon AGX families:
//! - M1/M2 (`G13`/`G14`: `t8103`, `t600x`, `t8112`, `t602x`)
//! - Base M4 (`G16G`: `t8132`)
//! - M4 Pro/Max (`G16S`/`G16C`: `t6040`, `t6041`)
//! - A18 Pro / MacBook Neo (`G17P`: `t8140`)
//! - M5 (`G17G`: `t8142`)

#![expect(dead_code)]

use kernel::io::Io;

use crate::driver::SgxIoMem;

pub(crate) mod g13_g14;
pub(crate) mod g16c;
pub(crate) mod g16g;
pub(crate) mod g17g;
pub(crate) mod g17p;
pub(crate) mod g17c;
pub(crate) mod g17s;
pub(crate) mod regs;

/// Apple AGX GPU architecture generation.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum GpuGen {
    G13,
    G14,
    G15,
    G16,
    G17,
}

impl GpuGen {
    /// Numeric architecture generation reported in `drm_asahi_params_global`.
    #[inline]
    pub(crate) const fn number(self) -> u32 {
        match self {
            Self::G13 => 13,
            Self::G14 => 14,
            Self::G15 => 15,
            Self::G16 => 16,
            Self::G17 => 17,
        }
    }
}

/// Apple AGX GPU SKU variant letter.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum GpuVariant {
    /// Phone / Neo die (e.g. A18 Pro `G17P`).
    P,
    /// Base SoC die (e.g. M1 `G13G`, M2 `G14G`, M4 `G16G`, M5 `G17G`).
    G,
    /// Pro SoC die (e.g. M1 Pro `G13S`, M2 Pro `G14S`, M4 Pro `G16S`).
    S,
    /// Max SoC die (e.g. M1 Max `G13C`, M2 Max `G14C`, M4 Max `G16C`).
    C,
    /// Ultra / dual-die SoC (e.g. M1 Ultra `G13D`, M2 Ultra `G14D`).
    D,
}

impl GpuVariant {
    /// ASCII variant letter reported in `drm_asahi_params_global`.
    #[inline]
    pub(crate) const fn ascii(self) -> u32 {
        match self {
            Self::P => b'P' as u32,
            Self::G => b'G' as u32,
            Self::S => b'S' as u32,
            Self::C => b'C' as u32,
            Self::D => b'D' as u32,
        }
    }
}

/// Firmware wire-ABI family selector used by stateless encoders in [`crate::fw`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum ChipAbi {
    /// M1 Base (`T8103` / `G13G`) M1/M2 microsequence ABI.
    G13G,
    /// M1 Pro (`T6000` / `G13S`) M1/M2 microsequence ABI.
    G13S,
    /// M1 Max (`T6001` / `G13C`) M1/M2 microsequence ABI.
    G13C,
    /// M1 Ultra (`T6002` / `G13D`) M1/M2 microsequence ABI.
    G13D,
    /// M2 Base (`T8112` / `G14G`) M1/M2 microsequence ABI.
    G14G,
    /// M2 Pro (`T6020` / `G14S`) M1/M2 microsequence ABI (`G14X` register lists).
    G14S,
    /// M2 Max (`T6021` / `G14C`) M1/M2 microsequence ABI (`G14X` register lists).
    G14C,
    /// M2 Ultra (`T6022` / `G14D`) M1/M2 microsequence ABI (`G14X` register lists).
    G14D,
    /// Base M4 (`T8132` / `G16G`) Apple9 microsequence ABI.
    G16G,
    /// M4 Pro (`T6040` / `G16S`) single-ASC wrapped scheduled ABI.
    G16S,
    /// M4 Max (`T6041` / `G16C`) single-ASC wrapped scheduled ABI.
    G16C,
    /// A18 Pro / MacBook Neo (`T8140` / `G17P`) dual-ASC direct scheduled ABI.
    G17P,
    /// M5 (`T8142` / `G17G`) dual-ASC direct scheduled ABI (macOS `27.3`).
    G17G,
    /// M5 Pro (`T6050` / `G17S`) dual-ASC wrapped SKSM scheduled ABI (macOS `27.3`).
    G17S,
    /// M5 Max (`T6050` / `G17C`, 100% UNTESTED) dual-ASC wrapped SKSM scheduled ABI (macOS `27.3`).
    G17C,
}

impl ChipAbi {
    /// Returns `true` for M1/M2 (`G13`/`G14`) ABIs.
    #[inline]
    pub(crate) const fn is_g13_g14(self) -> bool {
        matches!(
            self,
            Self::G13G
                | Self::G13S
                | Self::G13C
                | Self::G13D
                | Self::G14G
                | Self::G14S
                | Self::G14C
                | Self::G14D
        )
    }

    /// Returns `true` for scheduled-family ABIs (`G16S`/`G16C`/`G17P`/`G17G`/`G17S`).
    #[inline]
    pub(crate) const fn is_scheduled(self) -> bool {
        matches!(
            self,
            Self::G16S | Self::G16C | Self::G17P | Self::G17G | Self::G17S | Self::G17C
        )
    }
}

/// Silicon stepping decoded from `SGX_ID_VERSION[15:8]`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum GpuRevision {
    A0,
    A1,
    B0,
    B1,
    C0,
    C1,
    Unknown(u8),
}

impl GpuRevision {
    pub(crate) const fn from_raw(raw: u8) -> Self {
        match raw {
            0x00 => Self::A0,
            0x01 => Self::A1,
            0x10 => Self::B0,
            0x11 => Self::B1,
            0x20 => Self::C0,
            0x21 => Self::C1,
            other => Self::Unknown(other),
        }
    }
}

/// Firmware submission transport model used by a chip generation.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum SubmissionModel {
    /// Scheduled `WorkRecord` + hardware `EventGrid` (`G16S`/`G16C`/`G17P`/`G17G`).
    Scheduled,
    /// Per-work MicroSequence + `WaitBarrier`/`InitBM` + wrapping 32-bit stamps
    /// (`G13`/`G14` and `G16G` Base M4).
    Microsequence,
}

/// How `TTBAT[asid].ttb1` (upper root) is populated for user VMs.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum UpperRootPolicy {
    /// `TTBAT[asid].ttb1 = 0` (`G13`, `G14G`, `G16G`, `G16S`/`G16C`, `G17P`).
    None,
    /// `TTBAT[asid].ttb1 = shared kernel_ttb1` (`G14S`/`G14C`/`G14D`).
    SharedKernelRoot,
    /// Per-VM upper `UatPageTable` addressed via `full_va_bit` / `rel_va_bit` (`G17G`).
    PerVmUpperTable { full_va_bit: u8, rel_va_bit: u8 },
}

/// Validation policy for `DRM_IOCTL_ASAHI_QUEUE_CREATE::usc_exec_base`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum UscBasePolicy {
    /// M1/M2: any page-aligned base inside the user VM range.
    AnyUserAligned,
    /// Apple9/10 (`G16`/`G17`): fixed aperture (`1 << 40`).
    Fixed(u64),
}

/// UAT MMU fault register layout.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum FaultRegLayout {
    /// Single 32-bit `0x17030` (`G13`/`G14G`).
    Single64,
    /// Split 32-bit-readable `0xd8c0..0xd8cc` (`G14X`/`G16S`/`G16C`).
    SplitG14X,
    /// UAT fault registers are ASC-private (`G16G`/`G17P`/`G17G`); AP MMIO reads trigger SError.
    AscPrivate,
}

impl FaultRegLayout {
    /// Read `(fault_info, fault_addr)` from SGX MMIO, or `None` when UAT fault
    /// registers are ASC-private and unreadable from the AP.
    pub(crate) fn read_uat_fault(self, sgx: &crate::driver::SgxIoMem<'_>) -> Option<(u64, u64)> {
        use regs::sgx;
        match self {
            Self::Single64 => {
                let info = sgx
                    .try_read(sgx::UAT_FAULT_INFO_64)
                    .map_or(0u32, |r| r.into_raw());
                Some((u64::from(info), 0))
            }
            Self::SplitG14X => {
                let info_lo = sgx
                    .try_read(sgx::UAT_FAULT_INFO_LO)
                    .map_or(0u32, |r| r.into_raw());
                let info_hi = sgx
                    .try_read(sgx::UAT_FAULT_INFO_HI)
                    .map_or(0u32, |r| r.into_raw());
                let info = (u64::from(info_hi) << 32) | u64::from(info_lo);
                let addr = if info != 0 {
                    let addr_lo = sgx
                        .try_read(sgx::UAT_FAULT_ADDR_LO)
                        .map_or(0u32, |r| r.into_raw());
                    let addr_hi = sgx
                        .try_read(sgx::UAT_FAULT_ADDR_HI)
                        .map_or(0u32, |r| r.into_raw());
                    (u64::from(addr_hi) << 32) | u64::from(addr_lo)
                } else {
                    0
                };
                Some((info, addr))
            }
            Self::AscPrivate => None,
        }
    }
}

/// SGX shader core fuse mask register layout.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum CoreMaskLayout {
    /// `CORE_MASK_0`/`CORE_MASK_1` (`0xd01500`/`0xd01514`) + `ID_CLUSTERS[19:12]`.
    DualWord,
    /// Packed `0xe01500..` + `ID_COUNTS_1`.
    PackedG14X,
}

/// Per-chip UAT / VM address-space geometry (zero chip-name checks in `mmu.rs`/`pgtable.rs`).
#[derive(Copy, Clone, Debug)]
pub(crate) struct UatConfig {
    pub(crate) ias: u32,
    pub(crate) oas: u32,
    pub(crate) vm_start: u64,
    pub(crate) vm_end: u64,
    pub(crate) vm_kernel_min_size: u64,
    pub(crate) fw_arena_base: u64,
    pub(crate) fw_arena_size: u64,
    pub(crate) dummy_unk_page_va: Option<u64>,
    pub(crate) reserved_user_va: Option<(u64, u64)>,
    pub(crate) vdm_va_window: Option<(u64, u64)>,
    pub(crate) reserved_boot_asids: u16,
    pub(crate) upper_root: UpperRootPolicy,
    pub(crate) usc_base: UscBasePolicy,
    pub(crate) needs_handoff_dekker: bool,
    pub(crate) ctx0_alias_base: Option<u64>,
    pub(crate) compact_dynamic_size: u64,
    pub(crate) has_compact_high_overflow: bool,
    pub(crate) secondary_l0_mirror: bool,
}

/// Per-chip RTKit doorbell encoding table.
#[derive(Copy, Clone, Debug)]
pub(crate) struct DoorbellMap {
    pub(crate) work_kick_opcode: u16,
    pub(crate) share_ta_fr_doorbell: bool,
    pub(crate) control_kick_msg: u64,
    pub(crate) wakeup_kick_msg: Option<u64>,
    pub(crate) fwctl_kick_msg: Option<u64>,
    pub(crate) enable_proc_msg: Option<u64>,
    pub(crate) start_ctrl_msg: Option<u64>,
}

/// Timestamp delivery mechanism for `DRM_IOCTL_ASAHI_GEM_BIND_OBJECT`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum TimestampSpec {
    /// Firmware writes nanoseconds directly into a 64 MiB firmware VA aperture (`M1/M2`, `G16G`).
    FirmwareAperture {
        base_va: u64,
        size: u64,
        align_required: u64,
    },
    /// Firmware writes 24 MHz ticks to slot pages; host converts to ns (`G16S`/`G16C`/`G17P`/`G17G`).
    HostTickWriteback { tick_hz: u64 },
}

/// Per-generation SKSM indirect MMIO selector encoding parameters.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct SksmSpec {
    pub(crate) selector_base: u64,
    pub(crate) selector_grid_shift: u32,
    pub(crate) start_value: Option<u32>,
    pub(crate) send_control_kick: bool,
    /// Only issue SKSM resume (skipping re-bind/re-arm) once a grid is already bound.
    pub(crate) resume_only_after_bind: bool,
}

/// Hardware kick framing used by the Scheduled submission backend.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum ScheduledKickMode {
    /// SKSM indirect MMIO bind/arm/resume + RTKit doorbell (`G16S`/`G16C`/`G17S`).
    SksmAndDoorbell(SksmSpec),
    /// Plain RTKit doorbell only (`G17P`/`G17G`).
    PlainDoorbell,
}

/// Inner-ring framing used by the Scheduled submission backend.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum ScheduledFraming {
    /// Every command emits `[WorkWrapper(0x0f), EndMarker(0x10)]` (`G16S`/`G16C`).
    WrappedWithEndMarker,
    /// First command on queue emits `WorkWrapper`, subsequent emit direct `Run*` + `EventSignal(0x0e)` (`G17P`/`G17G`).
    DirectWithEventSignal,
}

/// Header-tuple encoding for `WorkWrapper` on scheduled chips.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum ComputeWrapperMode {
    /// `G16S`/`G16C`: `(ordinal & 0xff, ordinal & 0xffff, asid - 1, priority)`.
    WrappedNamespaceAndPriority,
    /// `G17S`: 1-based ordinal, `scheduler_id = 2`, `sched_tag_52/62 = 1`, `sched_tag_5e = priority`.
    WrappedG17Priority,
    /// `G17P`: `(ordinal & 0xff, 0x29, 2, 2)`.
    DirectFixedOrdinal,
    /// `G17G`: `(0, (ordinal % 0xffff) + 1, 0, 2)`.
    DirectIncrementingOrdinal,
}

/// Completion detection strategy in the Scheduled submission backend.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum ScheduledCompletionMode {
    /// Check `driver_stamp` (+ `event_counter >= 2` on render, `phase >= 1` on compute).
    DriverStampAndPhase,
    /// Check `inner_done && outer_done && outer_read` + `dispatch_a`/`status_record_nonzero`.
    DirectRingAndStatus,
    /// Check `inner_done && inner_read && queue_limit && outer_read && outer_done` +
    /// non-zero hardware timestamps echoed into `ComputeDescriptor + 0xf2c..0xf3c` (`G17G`).
    DirectRingAndTimestampEcho,
}

/// Event-grid allocation window & firmware-reserved bitmask for Scheduled queues.
#[derive(Copy, Clone, Debug)]
pub(crate) struct GridAllocSpec {
    pub(crate) render_max_grid: u8,
    pub(crate) render_reserved_mask: u32,
    pub(crate) compute_min_grid: u8,
    pub(crate) compute_max_grid: u8,
    /// Each VM owns one PB slot and its render lane always uses the grid pair mapped to
    /// that slot ([`Self::render_pair_for_slot`]).
    pub(crate) pb_slot_per_render_pair: bool,
    /// Additional render grid range `[start, end)` (even `start`) beyond `render_max_grid`,
    /// used for pairs tied to PB slots; `(0, 0)` for none.
    pub(crate) render_extra_grids: (u8, u8),
}

impl GridAllocSpec {
    fn render_pair_valid(&self, ta_grid: usize) -> bool {
        let lim = crate::fw::proto::layout::MAX_EVENT_GRIDS;
        let max = usize::from(self.render_max_grid).min(lim - 1) & !1;
        let (xs, xe) = (
            usize::from(self.render_extra_grids.0),
            usize::from(self.render_extra_grids.1).min(lim),
        );
        ta_grid % 2 == 0
            && ((ta_grid < max
                && !(ta_grid < 32 && ((self.render_reserved_mask >> ta_grid) & 1) != 0))
                || (ta_grid >= xs && ta_grid + 1 < xe))
    }

    fn render_grid_scan_end(&self) -> usize {
        usize::from(self.render_max_grid).max(usize::from(self.render_extra_grids.1))
    }

    /// Number of usable render grid pairs.
    pub(crate) fn render_pair_count(&self) -> u32 {
        (0..self.render_grid_scan_end())
            .filter(|&g| self.render_pair_valid(g))
            .count() as u32
    }

    /// TA grid of the `slot`-th usable render grid pair.
    pub(crate) fn render_pair_for_slot(&self, slot: u32) -> Option<u8> {
        (0..self.render_grid_scan_end())
            .filter(|&g| self.render_pair_valid(g))
            .nth(slot as usize)
            .map(|g| g as u8)
    }
}

use crate::fw::{
    compute::{
        ComputeDescriptorParams,
        ComputeProgram,
        ComputeProgramParams,
        RegisterWrite, //
    },
    microseq::{
        MicroseqBarrierParams,
        MicroseqComputeParams,
        MicroseqInitBmParams,
        MicroseqOuterSlotParams,
        MicroseqQueueParams,
        MicroseqRenderParams, //
    },
    queue::QueueParameters,
    render::{
        EncodedOperandSupport,
        FragmentDescriptorParams,
        FragmentProgramParams,
        FragmentPrograms,
        RenderGeometry,
        TilingDescriptorParams,
        TilingProgram,
        TilingProgramParams, //
    },
    work::{
        ComputeScheduler,
        GridDependency,
        RenderRecordParams,
        ScheduledComputeRecordParams,
        WorkRecord, //
    },
    WireError, //
};

/// Per-chip stateless wire codec table owned by each chip module (`hw/g16c.rs`,
/// `hw/g17p.rs`, `hw/g17g.rs`) and attached to [`ScheduledProfile`].
///
/// Keeping generation-specific register programs, descriptor field layouts, and
/// work-record encodings here keeps all shared `fw/` and `transport/` modules
/// completely free of chip-specific branches.
#[derive(Copy, Clone)]
pub(crate) struct ScheduledCodec {
    pub(crate) supports_4x_32x32_utile: bool,
    pub(crate) block_bits: u32,
    pub(crate) encode_queue_record: fn(QueueParameters, &mut [u8]) -> Result<usize, WireError>,
    pub(crate) encode_queue_pointers: fn(&mut [u8]) -> Result<usize, WireError>,
    pub(crate) build_compute_program:
        fn(&BootProfile, &ComputeProgramParams) -> Result<ComputeProgram, WireError>,
    pub(crate) encode_compute_descriptor:
        fn(&mut [u8], &ComputeDescriptorParams, &[RegisterWrite]) -> Result<(), WireError>,
    pub(crate) encode_compute_work_record:
        fn(&ScheduledComputeRecordParams<'_>) -> Result<WorkRecord, WireError>,
    pub(crate) encode_render_work_record:
        fn(&RenderRecordParams<'_>, u16, &[GridDependency]) -> Result<WorkRecord, WireError>,
    pub(crate) encode_compute_scheduler:
        fn(u64, u32, u32, u64, u64, u64) -> ComputeScheduler,
    pub(crate) encode_tib_config: fn(&RenderGeometry) -> u64,
    pub(crate) encode_compute_operand_support:
        fn(u32, u32, u64, u64, u64, u32, usize, usize) -> Result<EncodedOperandSupport, WireError>,
    pub(crate) encode_render_operand_support:
        fn(u32, u64, u64, u64, u32, u32) -> Result<EncodedOperandSupport, WireError>,
    pub(crate) build_tiling_program: fn(&TilingProgramParams) -> Result<TilingProgram, WireError>,
    pub(crate) build_fragment_programs: fn(&FragmentProgramParams) -> FragmentPrograms,
    pub(crate) encode_tiling_descriptor:
        fn(&mut [u8], &TilingDescriptorParams, &TilingProgram) -> Result<(), WireError>,
    pub(crate) encode_fragment_descriptor:
        fn(&mut [u8], &FragmentDescriptorParams, &FragmentPrograms) -> Result<(), WireError>,
}

impl core::fmt::Debug for ScheduledCodec {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ScheduledCodec")
            .field("supports_4x_32x32_utile", &self.supports_4x_32x32_utile)
            .field("block_bits", &self.block_bits)
            .finish()
    }
}

/// Native object/mesh rendering: per-render-queue object payload region.
#[derive(Copy, Clone, Debug)]
pub(crate) struct NativeMeshSpec {
    pub(crate) payload_size: usize,
    pub(crate) payload_align: u64,
    /// `OperandSupportDirectFList::resource_class` (`+0x10`) on `DirectFList` chips.
    pub(crate) flist_resource_class: u32,
    /// `OperandSupportDirectFList::page_scale` (`+0x40`) on `DirectFList` chips.
    pub(crate) flist_page_scale: u32,
    /// Allocate mesh payload inside the compact render aperture (`TVB_CONTEXT_BASE`)
    /// rather than the high kernel VA window (required on 2-cluster `G17S` `0x1ca48`).
    pub(crate) use_compact_va: bool,
}

/// Complete data-driven profile for the Scheduled submission backend (`G16S`/`G16C`/`G17P`/`G17G`).
/// Eliminates scattered `if direct_mode` / `if is_g17` checks in `transport/`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct ScheduledProfile {
    pub(crate) codec: ScheduledCodec,
    /// Native mesh support (`DRM_ASAHI_FEATURE_NATIVE_MESH`), `None` = unsupported.
    pub(crate) native_mesh: Option<NativeMeshSpec>,
    /// `drm_asahi_cmd_compute::flags` bits this chip accepts (per-dispatch unit enables).
    pub(crate) compute_unit_flags: u32,
    pub(crate) kick_mode: ScheduledKickMode,
    pub(crate) framing: ScheduledFraming,
    pub(crate) completion_mode: ScheduledCompletionMode,
    pub(crate) grid_alloc: GridAllocSpec,
    pub(crate) save_span: u64,
    pub(crate) save_stride: u64,
    pub(crate) save_size: usize,
    pub(crate) save_slot_count: usize,
    pub(crate) robustness_extra_page: bool,
    pub(crate) compute_state_span: u64,
    pub(crate) fixed_save_area_offset: Option<u64>,
    pub(crate) compute_support_control: u32,
    pub(crate) compute_support_flags: u32,
    pub(crate) compute_support_kind: u16,
    pub(crate) compute_support_phase: u8,
    pub(crate) compute_dispatch_uses_slot_va: bool,
    pub(crate) compute_queue_sub_from_ordinal: bool,
    pub(crate) compute_identity_base: u64,
    pub(crate) compute_identity_step: u64,
    pub(crate) compute_gate_zero: bool,
    pub(crate) render_timeout_word: u16,
    pub(crate) render_fr_primary_trim: u16,
    pub(crate) render_work_record_ready: bool,
    pub(crate) render_uses_global_ordinal: bool,
    pub(crate) render_scheduler_hint: u16,
    pub(crate) render_ta_ts_end_separate: bool,
    /// Firmware dereferences render user-timestamp words unconditionally; point them
    /// at per-slot scratch when userspace requested none.
    pub(crate) render_fw_user_timestamps: bool,
    pub(crate) render_ctrl_waits_rx: bool,
    /// True on macOS 27.3 (`G17G`) where pending control-ring commands (such as
    /// `RegisterOperandPool` / `LifetimeTick`) must be consumed by firmware
    /// before subsequent render work or ticks are published.
    pub(crate) drain_control_before_render: bool,
    pub(crate) render_needs_drain: bool,
    /// Control opcode of `CloseContext`, or `None` if firmware cannot retire a queue context.
    pub(crate) close_context_opcode: Option<crate::fw::proto::ControlOpcode>,
    /// Rotating work-slot pool depth per scheduled compute/render lane (`8` on
    /// `G16S`/`G16C`/`G17P`, `64` on `G17G` to match hardware slot cool-down).
    pub(crate) slot_pool_depth: usize,
    /// Reuse or steal idle render lanes regardless of `QueuePriority`.
    pub(crate) render_lane_reuse_ignores_priority: bool,
    /// Bias subtracted from `event_grid` (masked to `& 0x3f`) when encoding compute
    /// descriptors and `receiver_slot` (`0` = identity).
    pub(crate) compute_event_grid_bias: u8,
    /// Mirror the monotonic compute `aux` counter into `support_va + 0x00` and
    /// `support_va + 0x40` (`<< 32`) on each compute submission.
    pub(crate) compute_support_mirrors_active_counter: bool,
    /// `WorkWrapper::for_compute` header-tuple encoding convention.
    pub(crate) compute_wrapper_mode: ComputeWrapperMode,
    /// Merge firmware-owned bytes via `WorkRecord::merge_wrapped_from` when reusing
    /// a wrapped ring slot instead of overwriting the full 512-byte record.
    pub(crate) merge_work_record_on_wrap_reuse: bool,
}

impl ScheduledProfile {
    #[inline]
    pub(crate) const fn encode_compute_grid(&self, event_grid: u16) -> u8 {
        if self.compute_event_grid_bias != 0 {
            (event_grid.wrapping_sub(self.compute_event_grid_bias as u16) & 0x3f) as u8
        } else {
            event_grid as u8
        }
    }
}

/// Microsequence backend flavor (shared by M1/M2 and Base M4 `G16G`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum MicroseqFlavor {
    /// M1/M2 (`G13`/`G14`): opcodes `0x22..0x2a`, `WaitForIdle`, 128-slot `EventManager`.
    G13G14,
    /// Apple9 Base M4 (`G16G`): opcodes `0x05..0x0c`, no `WaitForIdle`, 32 triplets `32..128`.
    Apple9G16G,
}

/// Microsequence bytecode opcode table parameterized per generation.
#[derive(Copy, Clone, Debug)]
pub(crate) struct MicroseqOpcodes {
    pub(crate) start_vertex: u32,
    pub(crate) finalize_vertex: u32,
    pub(crate) start_fragment: u32,
    pub(crate) finalize_fragment: u32,
    pub(crate) start_compute: u32,
    pub(crate) finalize_compute: u32,
    pub(crate) wait_for_idle: Option<u32>,
    pub(crate) timestamp_start: u32,
    pub(crate) timestamp_end: u32,
    pub(crate) retire_stamp: u32,
}

/// Per-chip stateless wire codec table owned by each microsequence chip module
/// (`hw/g16g.rs`, `hw/g13_g14.rs`) and attached to [`MicroseqProfile`].
#[derive(Copy, Clone)]
pub(crate) struct MicroseqCodec {
    pub(crate) ring_capacity: u32,
    pub(crate) outer_slot_size: usize,
    pub(crate) encode_queue_info: fn(&MicroseqQueueParams, &mut [u8]) -> Result<usize, WireError>,
    pub(crate) encode_ring_state: fn(u32, u32, &mut [u8]) -> Result<usize, WireError>,
    pub(crate) encode_context: fn(&mut [u8]) -> Result<usize, WireError>,
    pub(crate) notifier_size: usize,
    pub(crate) encode_notifier: fn(u64, u32, u32, u32, &mut [u8]) -> Result<usize, WireError>,
    /// Optional in-place notifier header updater (`(threshold_va, event_gen, asid, buf)`)
    /// preserving firmware-owned link fields across reuses.
    pub(crate) write_notifier_header:
        Option<fn(u64, u32, u32, &mut [u8]) -> Result<(), WireError>>,
    pub(crate) encode_outer_slot:
        fn(&MicroseqOuterSlotParams, &mut [u8]) -> Result<usize, WireError>,
    pub(crate) encode_barrier: fn(&MicroseqBarrierParams, &mut [u8]) -> Result<usize, WireError>,
    pub(crate) encode_init_bm: fn(&MicroseqInitBmParams, &mut [u8]) -> Result<usize, WireError>,
    pub(crate) encode_cdm_trampoline: Option<fn(u64, &mut [u8; 12])>,
    pub(crate) encode_compute_work:
        fn(&MicroseqComputeParams<'_>, &mut [u8]) -> Result<usize, WireError>,
    pub(crate) encode_compute_microseq:
        fn(&MicroseqComputeParams<'_>, &mut [u8]) -> Result<usize, WireError>,
    pub(crate) encode_tiling_work:
        fn(&MicroseqRenderParams<'_>, &mut [u8]) -> Result<usize, WireError>,
    pub(crate) encode_tiling_microseq:
        fn(&MicroseqRenderParams<'_>, &mut [u8]) -> Result<usize, WireError>,
    pub(crate) encode_fragment_work:
        fn(&MicroseqRenderParams<'_>, &mut [u8]) -> Result<usize, WireError>,
    pub(crate) encode_fragment_microseq:
        fn(&MicroseqRenderParams<'_>, &mut [u8]) -> Result<usize, WireError>,
}

impl core::fmt::Debug for MicroseqCodec {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("MicroseqCodec")
            .field("ring_capacity", &self.ring_capacity)
            .field("outer_slot_size", &self.outer_slot_size)
            .finish()
    }
}

/// Complete data-driven profile for the unified Microsequence submission backend.
#[derive(Copy, Clone, Debug)]
pub(crate) struct MicroseqProfile {
    pub(crate) flavor: MicroseqFlavor,
    pub(crate) codec: MicroseqCodec,
    pub(crate) opcodes: MicroseqOpcodes,
    pub(crate) uses_sgx_mmio_cursors: bool,
    pub(crate) first_event_slot: u32,
    pub(crate) max_event_slots: u32,
    pub(crate) dual_alias_work_slots: bool,
    pub(crate) has_cdm_trampoline: bool,
    pub(crate) has_attachments: bool,
    pub(crate) cdm_save_size: usize,
    pub(crate) tiling_control: u32,
    /// `true` when microsequences emit firmware `OP_TIMESTAMP` user-timestamp
    /// writes directly into `TimestampSpec::FirmwareAperture`.
    pub(crate) has_fw_user_timestamp_ops: bool,
    /// Native object/mesh shader payload spec when supported on this chip.
    pub(crate) native_mesh: Option<NativeMeshSpec>,
    /// Control-channel opcode used to close attached microsequence queue contexts, if any.
    pub(crate) close_context_opcode: Option<crate::fw::proto::ControlOpcode>,
    /// Split work slots into ASC-cached private pages and uncached host-shared pages.
    pub(crate) uses_asc_cached_slots: bool,
    /// Byte offset of firmware's `active_links` u32 inside a microsequence notifier when
    /// flight quiescence must wait for firmware to unlink the notifier.
    pub(crate) notifier_active_links_offset: Option<u64>,
    /// Batch consecutive render submissions onto a single shared notifier before flush.
    pub(crate) batches_render_notifiers: bool,
    /// Increment the operand pool `aux_va` counter on compute/render submission.
    pub(crate) bumps_operand_aux: bool,
    /// Increment the compact TVB submission counter on render submission.
    pub(crate) tracks_tvb_submissions: bool,
}

/// Shader operand pool (`FList`) hardware entry format.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum OperandBankFormat {
    /// `G16S`/`G16C`: `0x4000_0000_0000_0000 | (dir_va >> 7)` at `0x0155_0000 + bank * 32`.
    G16PolicyTable,
    /// `G17P`: `(1 << 59) | (dir_va >> 7)` at `0x015e_8000 + bank * 32`, `pages = bufs * 256`.
    G17PBankTable,
    /// `G17G`: `((1 << 42) | dir_va) >> 7` at `0x015f_0000 + bank * 32`, `pages = bufs * 512`, cap `0x80000`.
    G17GBankTable,
}

/// Per-stage operand pool sizing parameters.
#[derive(Copy, Clone, Debug)]
pub(crate) struct OperandStageSpec {
    pub(crate) alloc_buffers: u32,
    pub(crate) initial_registered: u32,
    pub(crate) buffer_size: usize,
    pub(crate) buffer_stride: u64,
    pub(crate) directory_size: usize,
    pub(crate) table_flag: u64,
    /// `Some(offset)` allocates at `kernel_start + offset`; `None` uses dynamic `alloc_kernel_va`.
    pub(crate) fixed_vm_offset: Option<u64>,
    pub(crate) needs_ctrl_registration: bool,
    /// Tile every directory entry across the full directory span so any live
    /// hardware ring cursor maps bijectively onto the VM's unique pages.
    pub(crate) repeat_directory: bool,
}

/// Shader operand pool (`FList`) backend selection & parameters.
#[derive(Copy, Clone, Debug)]
pub(crate) enum OperandPoolSpec {
    /// M1/M2 (`G13`/`G14`): hardware has no FList operand pool.
    None,
    /// Base M4 (`G16G`): direct slots `3..59` in `support + 0x08`, zero runtime `0x20` ctrl.
    DirectFList {
        slot_start: u32,
        slot_end: u32,
        compute: OperandStageSpec,
        render: OperandStageSpec,
    },
    /// M4 Pro/Max (`G16S`/`G16C`) and Neo (`G17P`): leased hardware bank `0..512`.
    BankedFList {
        bank_format: OperandBankFormat,
        reserved_boot_banks: u32,
        compute: OperandStageSpec,
        render: OperandStageSpec,
    },
    /// M5 (`G17G`): device-wide shared compute ring + per-VM `ttb1` render FList.
    SharedComputeAndUpperRender {
        bank_format: OperandBankFormat,
        reserved_boot_banks: u32,
        compute: OperandStageSpec,
        render: OperandStageSpec,
    },
    /// M5 Pro (`G17S`): single device-wide unified operand pool shared across both
    /// compute and render and mapped at identical `ttb0` VAs in every VM.
    DeviceSharedUnified {
        global_bank_va: u64,
        pool_base_va: u64,
        state_size: usize,
        stage: OperandStageSpec,
    },
}

impl OperandPoolSpec {
    #[inline]
    pub(crate) const fn reserved_boot_banks(&self) -> u32 {
        match *self {
            Self::None | Self::DirectFList { .. } | Self::DeviceSharedUnified { .. } => 0,
            Self::BankedFList {
                reserved_boot_banks,
                ..
            }
            | Self::SharedComputeAndUpperRender {
                reserved_boot_banks,
                ..
            } => reserved_boot_banks,
        }
    }
}

/// TVB mid-render growth strategy.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum TvbGrowthMode {
    /// Fixed block increment (e.g. `+10` blocks on `G16S`/`G16C`/`G17P`/`G17G`).
    FixedStep(u32),
    /// 3× geometric expansion with backoff (`G16G`).
    Geometric3x,
}

/// Compact-aperture ParameterManager / TVB sizing & protocol parameters (`G16`/`G17`).
#[derive(Copy, Clone, Debug)]
pub(crate) struct CompactTvbSpec {
    /// Maximum hardware PB slots usable concurrently (`0` = default 128).
    pub(crate) max_pb_slots: u32,
    pub(crate) block_size: u64,
    pub(crate) block_stride: u64,
    pub(crate) page_size: u64,
    pub(crate) pages_per_block: u32,
    pub(crate) init_blocks: u32,
    pub(crate) max_blocks: u32,
    pub(crate) page_list_size: usize,
    pub(crate) block_list_size: usize,
    pub(crate) gpu_page_list_va: u64,
    pub(crate) gpu_aux_va: u64,
    pub(crate) gpu_aux_size: usize,
    pub(crate) gpu_scene_base_va: u64,
    pub(crate) gpu_scene_base_size: usize,
    pub(crate) gpu_scene_slots_va: u64,
    pub(crate) scene_slot_stride: u64,
    pub(crate) initial_block_id: u32,
    pub(crate) scene_table_slots: usize,
    pub(crate) cycle_base: u64,
    pub(crate) cycle_stride: u64,
    pub(crate) scene_slot0_separate: bool,
    pub(crate) pool_a_entries: usize,
    pub(crate) ta_status_low_va: u64,
    pub(crate) fr_status_low_va: u64,
    pub(crate) reserve_pages: u32,
    pub(crate) block_id_skip_6: bool,
    pub(crate) growth_mode: TvbGrowthMode,
    pub(crate) first_grow_maint: bool,
    pub(crate) reply_clears_context_word: bool,
    pub(crate) reply_echoes_halt_count: bool,
    pub(crate) reply_waits_rx: bool,
    pub(crate) wait_manager_convergence: bool,
    pub(crate) uses_upper_root: bool,
    pub(crate) oom_echoes_cookie: bool,
    pub(crate) extra_status_low_vas: &'static [u64],
    pub(crate) status_in_primary_root: bool,
    pub(crate) extra_control_regions: &'static [(u64, usize)],
    pub(crate) scene_record1_word: u64,
    pub(crate) pool_a_hdr_word: u64,
    pub(crate) seed_pool_a_ready: bool,
    /// Modular wrap period for compact scene cycle addresses when `!scene_slot0_separate`
    /// (`0` = unwrapped linear indexing).
    pub(crate) scene_cycle_period: usize,
    /// Pre-seed `SceneRecord::active = 1` when initializing compact TVB scene records.
    pub(crate) seed_scene_active: bool,
}

/// TVB / Parameter Buffer pool selection.
#[derive(Copy, Clone, Debug)]
pub(crate) enum TvbSpec {
    /// M1/M2 (`G13`/`G14`): 127 PB slots, arbitrary-VA 128 KiB blocks in `ualloc`.
    BufferManager {
        max_slots: u32,
        block_size: u64,
        init_blocks: u32,
        growth_step: u32,
    },
    /// Apple9/10 (`G16`/`G17`): compact-aperture ParameterManager + SceneRecord table.
    Compact(CompactTvbSpec),
}

/// Compact rotating render scratch cache specification (`G16`/`G17`).
#[derive(Copy, Clone, Debug)]
pub(crate) struct CompactScratchSpec {
    pub(crate) deflake_va: u64,
    pub(crate) deflake_size: usize,
    /// `[deflake_1_off, deflake_2_off, deflake_3_off]` relative to `deflake_va`.
    pub(crate) deflake_offsets: [u64; 3],
    pub(crate) aux_fb_va: u64,
    pub(crate) aux_fb_size: usize,
    pub(crate) aux_fb_seed: Option<(usize, u32, u32)>,
    pub(crate) ta_status_va: u64,
    pub(crate) fr_status_va: u64,
    pub(crate) maps_status_in_scratch: bool,
    pub(crate) tpc_multiplier: u64,
    pub(crate) layered_heapmeta_offset: u64,
    pub(crate) layered_layermeta_after_heapmeta: u64,
    pub(crate) uses_upper_root: bool,
    /// Per-cluster tilemap split count (`0` for single-cluster; `64` on 2-cluster `G17S`).
    /// When non-zero, each scratch slot allocates `cluster_tilemap_splits * tilemap_bytes`
    /// (4 KiB aligned) for `0x1c041`/`0x1c9d0` (`tvb_cluster_tilemaps`), plus per-slot
    /// `cluster_meta_size` bytes for `0x1c948`/`0x1c888`/`0x16c41`/`0x1c920`.
    pub(crate) cluster_tilemap_splits: usize,
    /// Per-slot multi-cluster tiling metadata bytes (`0` on single-cluster; `0x4000` on `G17S`).
    pub(crate) cluster_meta_size: usize,
}

/// Render scratch pool selection.
#[derive(Copy, Clone, Debug)]
pub(crate) enum ScratchSpec {
    /// M1/M2 (`G13`/`G14`): per-scene buffers + multi-cluster `ClusterBuffers`.
    PerScene {
        aux_fb_size: usize,
        has_control_word: bool,
    },
    /// Apple9/10 (`G16`/`G17`): fixed deflake/aux_fb/status + 8-slot rotating tilemap LRU.
    Compact(CompactScratchSpec),
}

/// Firmware MMIO aperture access permission flag encoded in `MmioRegionEntry`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub(crate) enum MmioAccess {
    ReadOnly = 0,
    ReadWrite = 2,
}

impl MmioAccess {
    #[inline]
    pub(crate) const fn pte_flags(self) -> u64 {
        match self {
            Self::ReadOnly => regs::uat::PTE_FW_DEVICE_RO,
            Self::ReadWrite => regs::uat::PTE_FW_DEVICE_RW,
        }
    }
}

/// Physical layout geometry of a firmware-mapped MMIO aperture.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum MmioKind {
    Flat,
    SoftwareInterrupt,
    StridedMcc { stride_shift: u32 },
    /// Fixed number of strided MMIO register banks packed contiguously in
    /// firmware VA space. `count` is the hardware register-bank count and does
    /// not scale with GPU shader cluster count.
    StridedBanks { count: u32, phys_stride: u64 },
}

/// Declarative specification for one firmware MMIO table slot in `HwData`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct MmioApertureSpec {
    pub(crate) slot: usize,
    pub(crate) name: &'static str,
    pub(crate) phys_base: u64,
    pub(crate) fixed_va: u64,
    pub(crate) size: u64,
    pub(crate) elem_stride: u64,
    pub(crate) sgx_relative: u64,
    pub(crate) access: MmioAccess,
    pub(crate) kind: MmioKind,
}

/// Resolved UAT page-table mapping emitted by a chip's MMIO layout builder.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct MmioUatMapping {
    pub(crate) fw_va: u64,
    pub(crate) phys_addr: u64,
    pub(crate) size: usize,
    pub(crate) pte_flags: u64,
}

/// Per-chip DVFS controller and PMP DRAM-bandwidth policy coordinates.
#[derive(Copy, Clone, Debug)]
pub(crate) struct DvfsPmpProfile {
    pub(crate) hwdata_controller_offset: usize,
    pub(crate) hwdata_scale_offset: usize,
    pub(crate) hwdata_target_offsets: [usize; 3],
    /// Telemetry offsets relative to `hwdata_bundle_va` (`(actual_pstate, aux_or_mhz)`).
    pub(crate) telemetry_ps_offset: usize,
    pub(crate) telemetry_aux_offset: usize,
    pub(crate) pmp_power_report_bit: u32,
    pub(crate) pmp_dvfs_slot: u32,
    pub(crate) ptd_ps_req_index: u32,
    pub(crate) ptd_ps_ack_index: u32,
    pub(crate) ptd_dvfs_index: u32,
    pub(crate) ptd_read_base: u64,
    pub(crate) ptd_update_base: u64,
    pub(crate) dcs_base: u64,
}

/// Power management / DVFS backend selection.
#[derive(Copy, Clone, Debug)]
pub(crate) enum PowerSpec {
    /// M1/M2: firmware runs DVFS autonomously; host bumps `Globals.pending_submissions`.
    FirmwareAutonomous,
    /// Base M4 (`G16G`): firmware PID + `extra_0`; host votes `apple_pmp_cpu_vote_gpu_activity`.
    PmpActivityVoteOnly,
    /// M4 Pro/Max, Neo, M5: host `HwData` DVFS target/scale + PMP PTD MMIO + DCS scaling.
    HostDvfsAndPmpPtd(DvfsPmpProfile),
}

/// Static per-variant `HardwareData` and `PowerController` parameters for `G16S`/`G16C`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct G16HwDataSpec {
    pub(crate) core_count: u32,
    pub(crate) cluster_mask: u32,
    pub(crate) policy_fb8: u32,
    pub(crate) sensor_g2tr: u32,
    pub(crate) sensor_g3tr: u32,
    pub(crate) sensor_cluster_mask: u32,
    pub(crate) sensor_mask: u64,
}

/// Per-chip compute, operand-pool, and boot-data parameters shared by `fw/`
/// codecs and runtime bringup.
#[derive(Copy, Clone, Debug)]
pub(crate) struct BootProfile {
    pub(crate) abi: ChipAbi,
    pub(crate) clusters: u8,
    pub(crate) sgx_phys_base: u64,
    pub(crate) cdm_save_aux_offsets: [u64; 4],
    pub(crate) operand_state_offsets: [u64; 6],
    pub(crate) operand_state_bytes: u64,
    pub(crate) operand_buffer_size: u64,
    pub(crate) operand_buffer_stride: u64,
    pub(crate) operand_initial_buffers: u32,
    pub(crate) default_max_power_mw: u32,
    pub(crate) fast_die0_limit_temp: u32,
    pub(crate) fast_die0_release_temp: u32,
    pub(crate) firmware_sw_interrupt: Option<u64>,
    pub(crate) default_active_mcc_mask: u32,
    pub(crate) default_sample_period_ms: u32,
    pub(crate) default_sample_period_aic_clks: u32,
    pub(crate) default_gpc_enabled: bool,
    pub(crate) region_c_size: usize,
    pub(crate) primary_status_size: usize,
    pub(crate) region_c_defaults: &'static [(usize, u32)],
    pub(crate) primary_status_defaults: &'static [(usize, u32)],
    pub(crate) power_spec: PowerSpec,
    /// Fallback maximum P-state index when the device tree exposes `<= 1` OPP.
    pub(crate) default_max_pstate: u32,
    /// Promote OPP ladder group 5 branch B from row 5 to row 6 when active (`G16S`/`G16C`).
    pub(crate) opp_promote_group5_row6: bool,
    /// Fallback hardware core mask when neither DT nor `CORE_MASK_0` fuse provides one.
    pub(crate) default_core_mask: Option<u32>,
    /// Variant-specific `G16S`/`G16C` `HardwareData` / `PowerController` parameters.
    pub(crate) g16_hwdata: Option<G16HwDataSpec>,
}

/// Static per-SoC descriptor attached to each `OF_ID_TABLE` entry.
#[derive(Copy, Clone, Debug)]
pub(crate) struct ChipConfig {
    pub(crate) name: &'static str,
    pub(crate) chip_id: u32,
    pub(crate) gpu_gen: GpuGen,
    pub(crate) gpu_variant: GpuVariant,
    pub(crate) abi: ChipAbi,
    pub(crate) expected_hw_gen: u8,
    pub(crate) expected_hw_variant: u8,
    pub(crate) num_ascs: u8,
    pub(crate) submission: SubmissionModel,
    pub(crate) sgx_mmio_large: bool,
    pub(crate) needs_l2_region: bool,
    pub(crate) needs_firmware_region: bool,
    pub(crate) fault_reg_layout: FaultRegLayout,
    pub(crate) core_mask_layout: CoreMaskLayout,
    /// Map ASC-private firmware structures (`queue_va`, compact TVB tables, etc.)
    /// with `PTE_FW_PRIVATE_RW` and flush the ASC data cache before unmapping.
    pub(crate) uses_asc_private_fw_pages: bool,
    /// Advertise `DRM_ASAHI_FEATURE_SOFT_FAULTS` in `GET_PARAMS`.
    pub(crate) supports_soft_faults: bool,
    /// Accept shader helper programs on compute/render commands (`false` -> `EOPNOTSUPP`).
    pub(crate) supports_shader_helpers: bool,
    /// Operand data buffers, cached render scratch (tilemap rings, TPC), and
    /// idle native-mesh payloads are only accessed while a job of the VM is in
    /// flight and carry no state across idle periods, so the shrinker may drop
    /// their backing pages while the VM is idle (directories and descriptor
    /// tables stay pinned). Defaults to `false` (pinned) until verified per chip.
    pub(crate) evictable_backing: bool,
    /// Extra `DRM_ASAHI_RENDER_*` UAPI command flags supported beyond the common baseline.
    pub(crate) extra_render_flags: u32,
    pub(crate) accepted_fw_compats: &'static [[u32; 3]],
    pub(crate) uat: UatConfig,
    pub(crate) doorbells: DoorbellMap,
    pub(crate) timestamp: TimestampSpec,
    pub(crate) operand_pool: OperandPoolSpec,
    pub(crate) tvb: TvbSpec,
    pub(crate) scratch: ScratchSpec,
    pub(crate) scheduled: Option<&'static ScheduledProfile>,
    pub(crate) microseq: Option<&'static MicroseqProfile>,
    pub(crate) boot_profile: &'static BootProfile,
    /// Alternate chip variants sharing the same DT compatible (resolved via `HardwareId`).
    pub(crate) alternate_variants: &'static [&'static ChipConfig],
}

impl ChipConfig {
    #[inline]
    pub(crate) const fn is_dual_asc(&self) -> bool {
        self.num_ascs > 1
    }

    #[inline]
    pub(crate) const fn fw_private_pte_flags(&self) -> u64 {
        if self.uses_asc_private_fw_pages {
            regs::uat::PTE_FW_PRIVATE_RW
        } else {
            regs::uat::PTE_FW_SHARED_RW
        }
    }

    #[inline]
    pub(crate) const fn primary_fw_compat(&self) -> [u32; 3] {
        self.accepted_fw_compats[0]
    }

    #[inline]
    pub(crate) const fn accepts_fw_compat(&self, compat: [u32; 3]) -> bool {
        let mut i = 0;
        while i < self.accepted_fw_compats.len() {
            let req = self.accepted_fw_compats[i];
            if compat[0] == req[0] && compat[1] == req[1] && (req[2] == 0 || compat[2] == req[2]) {
                return true;
            }
            i += 1;
        }
        false
    }

    #[inline]
    pub(crate) fn scheduled_profile(&self) -> Option<&'static ScheduledProfile> {
        self.scheduled
    }

    #[inline]
    pub(crate) fn microseq_profile(&self) -> Option<&'static MicroseqProfile> {
        self.microseq
    }

    #[inline]
    pub(crate) const fn native_mesh(&self) -> Option<NativeMeshSpec> {
        if let Some(p) = self.scheduled {
            if p.native_mesh.is_some() {
                return p.native_mesh;
            }
        }
        if let Some(p) = self.microseq {
            return p.native_mesh;
        }
        None
    }
}

/// Live hardware identification read from the SGX ID register block during
/// platform probe.
#[derive(Copy, Clone, Debug)]
pub(crate) struct HardwareId {
    pub(crate) id_version: u32,
    pub(crate) id_counts_1: u32,
    pub(crate) id_counts_2: u32,
    pub(crate) id_features_1: u32,
    pub(crate) id_clusters: u32,
    pub(crate) hw_gen: u8,
    pub(crate) hw_variant: u8,
    pub(crate) raw_revision: u8,
    pub(crate) revision: GpuRevision,
    pub(crate) cores_per_cluster: u8,
    pub(crate) clusters_per_die: u8,
    pub(crate) num_dies: u8,
    pub(crate) core_masks: [u32; 8],
    /// Raw 64-bit active-core fuse mask (`0xe01500..0xe01507` on G14X+, `CORE_MASK_0..1` on DualWord).
    pub(crate) raw_core_mask_lo: u64,
}

impl HardwareId {
    /// Read the SGX hardware identification block and live per-cluster core fuse masks.
    pub(crate) fn read_from_mmio(sgx: &SgxIoMem<'_>, chip: &ChipConfig) -> Self {
        let ver = sgx
            .try_read(regs::sgx::ID_VERSION)
            .unwrap_or_else(|_| regs::sgx::ID_VERSION::from_raw(0));
        let counts_1 = sgx
            .try_read(regs::sgx::ID_COUNTS_1)
            .unwrap_or_else(|_| regs::sgx::ID_COUNTS_1::from_raw(0));
        let counts_2 = sgx
            .try_read(regs::sgx::ID_COUNTS_2)
            .unwrap_or_else(|_| regs::sgx::ID_COUNTS_2::from_raw(0));
        let features_1 = sgx
            .try_read(regs::sgx::ID_FEATURES_1)
            .unwrap_or_else(|_| regs::sgx::ID_FEATURES_1::from_raw(0));
        let clusters = sgx
            .try_read(regs::sgx::ID_CLUSTERS)
            .unwrap_or_else(|_| regs::sgx::ID_CLUSTERS::from_raw(0));

        let cores_per_cluster = counts_1.cores_per_cluster().get() as u8;
        let (clusters_per_die, num_dies) = match chip.core_mask_layout {
            CoreMaskLayout::DualWord => {
                let total = clusters.cluster_count().get().max(1) as u8;
                let dies = counts_1.num_dies().get().max(1) as u8;
                (total / dies, dies)
            }
            CoreMaskLayout::PackedG14X => (
                counts_1.clusters_per_die().get().max(1) as u8,
                counts_1.num_dies().get().max(1) as u8,
            ),
        };

        let mut core_masks = [0u32; 8];
        let raw_core_mask_lo: u64;
        let total_clusters = (usize::from(clusters_per_die) * usize::from(num_dies)).min(8);
        match chip.core_mask_layout {
            CoreMaskLayout::DualWord => {
                let m0 = sgx
                    .try_read(regs::sgx::CORE_MASK_0)
                    .map_or(0u32, |r| r.mask().get());
                let m1 = sgx
                    .try_read(regs::sgx::CORE_MASK_1)
                    .map_or(0u32, |r| r.mask().get());
                let combined = u64::from(m0) | (u64::from(m1) << 32);
                raw_core_mask_lo = combined;
                let per_cluster = usize::from(cores_per_cluster).max(1);
                let mask_bits = if per_cluster >= 32 {
                    u32::MAX
                } else {
                    (1u32 << per_cluster) - 1
                };
                for (i, slot) in core_masks.iter_mut().enumerate().take(total_clusters) {
                    let shift = i * per_cluster;
                    *slot = if shift < 64 {
                        ((combined >> shift) as u32) & mask_bits
                    } else {
                        0
                    };
                }
            }
            CoreMaskLayout::PackedG14X => {
                // Read raw 32-bit fuse mask words at `0xe01500 + i*4` if within range.
                let w0 = sgx.try_read32(regs::sgx::CORE_MASKS_G14X_BASE).unwrap_or(0);
                let w1 = sgx
                    .try_read32(regs::sgx::CORE_MASKS_G14X_BASE + 4)
                    .unwrap_or(0);
                let w2 = sgx
                    .try_read32(regs::sgx::CORE_MASKS_G14X_BASE + 8)
                    .unwrap_or(0);
                let per_cluster = usize::from(cores_per_cluster).max(1);
                let mask_bits = if per_cluster >= 32 {
                    u32::MAX
                } else {
                    (1u32 << per_cluster) - 1
                };
                raw_core_mask_lo = u64::from(w0) | (u64::from(w1) << 32);
                let words = [w0, w1, w2];
                for (i, slot) in core_masks.iter_mut().enumerate().take(total_clusters) {
                    let bit = i * per_cluster;
                    let wi = bit / 32;
                    let bo = bit % 32;
                    let lo = words.get(wi).copied().unwrap_or(0) >> bo;
                    let hi = if bo != 0 {
                        words.get(wi + 1).copied().unwrap_or(0) << (32 - bo)
                    } else {
                        0
                    };
                    let val = (lo | hi) & mask_bits;
                    *slot = if val != 0 { val } else { mask_bits };
                }
            }
        }

        Self {
            id_version: ver.into_raw(),
            id_counts_1: counts_1.into_raw(),
            id_counts_2: counts_2.into_raw(),
            id_features_1: features_1.into_raw(),
            id_clusters: clusters.into_raw(),
            hw_gen: ver.generation().get() as u8,
            hw_variant: ver.variant().get() as u8,
            raw_revision: ver.revision().get() as u8,
            revision: GpuRevision::from_raw(ver.revision().get() as u8),
            cores_per_cluster,
            clusters_per_die,
            num_dies,
            core_masks,
            raw_core_mask_lo,
        }
    }

    pub(crate) fn matches_chip(&self, chip: &ChipConfig) -> bool {
        self.hw_gen == chip.expected_hw_gen && self.hw_variant == chip.expected_hw_variant
    }
}

pub(crate) use g13_g14::{
    CHIP_T6000_G13S,
    CHIP_T6001_G13C,
    CHIP_T6002_G13D,
    CHIP_T6020_G14S,
    CHIP_T6021_G14C,
    CHIP_T6022_G14D,
    CHIP_T8103_G13G,
    CHIP_T8112_G14G, //
};
pub(crate) use g16c::{
    CHIP_T6040_G16S,
    CHIP_T6041_G16C, //
};
pub(crate) use g16g::CHIP_T8132_G16G;
pub(crate) use g17g::CHIP_T8142_G17G;
pub(crate) use g17p::CHIP_T8140_G17P;
pub(crate) use g17c::CHIP_T6050_G17C;
pub(crate) use g17s::CHIP_T6050_G17S;
