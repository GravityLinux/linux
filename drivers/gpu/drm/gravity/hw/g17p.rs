// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Hardware configuration, named MMIO aperture tables, and dual-ASC firmware
//! boot defaults for Apple A18 Pro / MacBook Neo (`T8140` / `G17P`).

use crate::{
    fw::{
        compute::{
            build_standard_compute_program,
            ComputeDescriptor,
            ComputeDescriptorParams,
            ComputeProgram,
            ComputeProgramParams,
            RegisterWrite, //
        },
        proto::layout,
        render::{
            compact_offset,
            EncodedOperandSupport,
            FragmentDescriptor,
            FragmentDescriptorParams,
            FragmentProgramParams,
            FragmentPrograms,
            RenderGeometry,
            TilingDescriptor,
            TilingDescriptorParams,
            TilingProgram,
            TilingProgramParams,
            AUX_FB_PAGE_COUNT_DEFAULT,
            MAX_FRAGMENT_PROGRAM_REGS,
            MAX_PARTIAL_LOAD_REGS,
            MAX_PARTIAL_RESUME_REGS,
            MAX_PARTIAL_STORE_REGS,
            MAX_TILING_PROGRAM_REGS,
            TVB_BLOCK_SIZE,
            TVB_BLOCK_STRIDE,
            TVB_CONTEXT_BASE,
            TVB_PAGES_PER_BLOCK,
            TVB_PAGE_SIZE, //
        },
        work::{
            ComputeScheduler,
            ScheduledComputeRecordParams,
            WorkRecord,
            WORK_RECORD_RETIRE_COMPUTE, //
        },
        WireError, //
    },
    hw::{
        regs::uat,
        BootProfile,
        ChipAbi,
        ChipConfig,
        CompactScratchSpec,
        CompactTvbSpec,
        CoreMaskLayout,
        DoorbellMap,
        DvfsPmpProfile,
        FaultRegLayout,
        GpuGen,
        GpuVariant,
        GridAllocSpec,
        MmioAccess,
        MmioApertureSpec,
        MmioKind,
        OperandBankFormat,
        OperandPoolSpec,
        OperandStageSpec,
        PowerSpec,
        ScheduledCodec,
        ComputeWrapperMode,
        ScheduledCompletionMode,
        ScheduledFraming,
        ScheduledKickMode,
        ScheduledProfile,
        ScratchSpec,
        SubmissionModel,
        TimestampSpec,
        TvbGrowthMode,
        TvbSpec,
        UatConfig,
        UpperRootPolicy,
        UscBasePolicy, //
    },
};

/// Physical base address of the SGX register aperture on `T8140`.
pub(crate) const SGX_PHYS_BASE: u64 = 0x4_8000_0000;

/// Physical base address of the MCC bank on `T8140`.
pub(crate) const MCC_PHYS_BASE: u64 = 0x2_2010_4000;

/// Fixed firmware VA base of the `G17P` MMIO aperture window.
pub(crate) const FW_MMIO_VA_BASE: u64 = 0xffff_fc21_8000_0000;

/// Dual-ASC firmware `InitData` cluster layout offsets (relative to shared /
/// private firmware bases on `G17P`, macOS 26.6.2 ABI).
pub(crate) mod init_layout {
    /// Offset between primary and secondary `InitRoot` inside the root cluster.
    pub(crate) const SECONDARY_ROOT_DELTA: usize = 0x8000;
    /// Offset of the `InitRoot` page inside the firmware root aperture.
    pub(crate) const ROOT_OFFSET: usize = 0x1a_8000;
    /// Offset of the `HwData` bundle relative to `FW_VA_BASE`.
    pub(crate) const HWDATA_OFFSET: u64 = 0xc078_8000;
    /// Offset of the firmware-control (`fwctl`) ring block.
    pub(crate) const FWCTL_OFFSET: usize = 0x1c_0000;
    /// Private cluster base offset and total size.
    pub(crate) const PRIVATE_CLUSTER_OFFSET: usize = 0x2_0000;
    pub(crate) const PRIVATE_CLUSTER_SIZE: usize = 0x17_8000;
    /// Shared cluster size.
    pub(crate) const SHARED_CLUSTER_SIZE: usize = 0x2_8000;
    /// Primary and secondary `MainConfig` offsets inside the shared cluster.
    pub(crate) const PRIMARY_MAIN_OFFSET: usize = 0x1_e5c0;
    pub(crate) const SECONDARY_MAIN_OFFSET: usize = 0x2_2a80;
    /// Primary and secondary `status_a` offsets.
    pub(crate) const PRIMARY_STATUS_A_OFFSET: usize = 0x2_ee40;
    pub(crate) const SECONDARY_STATUS_A_OFFSET: usize = 0xe_3100;
    /// `status_b` offset and `PrimaryStatus` size.
    pub(crate) const STATUS_B_OFFSET: usize = 0x340;
    pub(crate) const PRIMARY_STATUS_SIZE: usize = 0xeb00;
    /// Primary and secondary work-channel state bases.
    pub(crate) const PRIMARY_WORK_STATE_OFFSET: usize = 0x2_0000;
    pub(crate) const SECONDARY_WORK_STATE_OFFSET: usize = 0x19_70c0;
    /// Outer TX ring byte stride (`256 * 0x18 = 0x1800`).
    pub(crate) const RING_STRIDE: usize = 0x1800;
    /// Offsets of the 13 TX channel state blocks (`12 work + 1 control`).
    pub(crate) const WORK_STATE_OFFSETS: [usize; 13] = [
        0x0c0, 0x1c0, 0x2c0, 0x080, 0x180, 0x280, 0x040, 0x140, 0x240, 0x000, 0x100, 0x200, 0x300,
    ];
    /// Offsets of the 12 outer work TX rings (`4 priorities x 3 stages`).
    pub(crate) const WORK_RING_OFFSETS: [usize; 12] = [
        0x1_0dc0, 0x1_6dc0, 0x1_cdc0, 0x0_f5c0, 0x1_55c0, 0x1_b5c0, 0x0_ddc0, 0x1_3dc0, 0x1_9dc0,
        0x0_c5c0, 0x1_25c0, 0x1_85c0,
    ];
    /// Auxiliary object offsets inside `MainConfigG17P`.
    pub(crate) const MAIN_AUX_OFFSETS: [usize; 5] = [0x2740, 0x3380, 0x4400, 0xbc80, 0xbd00];
    /// Region offsets referenced from `HwData`.
    pub(crate) const HWDATA_REGION_OFFSETS: [usize; 2] = [0x4_8000, 0x7_0000];
    /// Extra object offsets referenced from the secondary `InitRoot`.
    pub(crate) const SECONDARY_ROOT_EXTRA_OFFSETS: [usize; 2] = [0x2_e780, 0x19_7400];
}

/// Number of active firmware MMIO apertures on `G17P`.
pub(crate) const MMIO_APERTURE_COUNT: usize = 18;

/// Named firmware MMIO apertures for A18 Pro / MacBook Neo (`T8140` / `G17P`).
pub(crate) const MMIO_APERTURES: [MmioApertureSpec; MMIO_APERTURE_COUNT] = [
    MmioApertureSpec {
        slot: 0,
        name: "sw-irq",
        phys_base: 0x3_0101_4000,
        fixed_va: FW_MMIO_VA_BASE,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 3,
        name: "mcc",
        phys_base: MCC_PHYS_BASE,
        fixed_va: FW_MMIO_VA_BASE + 0x0_8000,
        size: 0x1_8000,
        elem_stride: 0x1_8000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 9,
        name: "ptd-update",
        phys_base: 0x3_003d_0000,
        fixed_va: FW_MMIO_VA_BASE + 0x2_8000,
        size: 0x1000,
        elem_stride: 0x1000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 10,
        name: "ptd-read",
        phys_base: 0x3_003c_0000,
        fixed_va: FW_MMIO_VA_BASE + 0x3_0000,
        size: 0x2000,
        elem_stride: 0x2000,
        sgx_relative: 0,
        access: MmioAccess::ReadOnly,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 12,
        name: "pmgr-aux",
        phys_base: 0x4_0165_c000,
        fixed_va: FW_MMIO_VA_BASE + 0x3_8000,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 14,
        name: "pmgr-ro",
        phys_base: 0x3_0028_0000,
        fixed_va: FW_MMIO_VA_BASE + 0x4_0000,
        size: 0x8000,
        elem_stride: 0x8000,
        sgx_relative: 0,
        access: MmioAccess::ReadOnly,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 17,
        name: "sgx-core",
        phys_base: SGX_PHYS_BASE,
        fixed_va: FW_MMIO_VA_BASE + 0x5_0000,
        size: 0x2_1400,
        elem_stride: 0x2_1400,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 22,
        name: "sgx-power",
        phys_base: SGX_PHYS_BASE + 0x0100_0000,
        fixed_va: FW_MMIO_VA_BASE + 0x7_8000,
        size: 0x8000,
        elem_stride: 0x8000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 26,
        name: "sgx-id",
        phys_base: SGX_PHYS_BASE + 0x00d0_4000,
        fixed_va: FW_MMIO_VA_BASE + 0x8_8000,
        size: 0x8000,
        elem_stride: 0x8000,
        sgx_relative: 0x00d0_4000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 27,
        name: "sgx-id-aux",
        phys_base: SGX_PHYS_BASE + 0x00d0_d000,
        fixed_va: FW_MMIO_VA_BASE + 0x9_9000,
        size: 0x1000,
        elem_stride: 0x1000,
        sgx_relative: 0x00d0_d000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 28,
        name: "sgx-perf",
        phys_base: SGX_PHYS_BASE + 0x00d5_8000,
        fixed_va: FW_MMIO_VA_BASE + 0xa_0000,
        size: 0x8000,
        elem_stride: 0x8000,
        sgx_relative: 0x00d5_8000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 29,
        name: "sgx-ctrl-a",
        phys_base: SGX_PHYS_BASE + 0x00d1_0000,
        fixed_va: FW_MMIO_VA_BASE + 0xb_0000,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0x00d1_0000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 31,
        name: "sgx-ctrl-b",
        phys_base: SGX_PHYS_BASE + 0x00d4_0000,
        fixed_va: FW_MMIO_VA_BASE + 0xb_8000,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0x00d4_0000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 32,
        name: "sgx-hw-status",
        phys_base: SGX_PHYS_BASE + 0x00d6_0000,
        fixed_va: FW_MMIO_VA_BASE + 0xc_0000,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0x00d6_0000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 35,
        name: "sgx-clk-a",
        phys_base: SGX_PHYS_BASE + 0x00e0_0000,
        fixed_va: FW_MMIO_VA_BASE + 0xc_8000,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0x00e0_0000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 39,
        name: "sgx-clk-c",
        phys_base: SGX_PHYS_BASE + 0x00e0_8000,
        fixed_va: FW_MMIO_VA_BASE + 0xd_0000,
        size: 0x8000,
        elem_stride: 0x8000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 40,
        name: "sgx-clk-d",
        phys_base: SGX_PHYS_BASE + 0x00e1_c000,
        fixed_va: FW_MMIO_VA_BASE + 0xe_0000,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0x00e1_c000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 41,
        name: "sgx-clk-e",
        phys_base: SGX_PHYS_BASE + 0x00e1_f800,
        fixed_va: FW_MMIO_VA_BASE + 0xe_b800,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
];

/// Unused `G17P` MMIO table slots whose `flags` field is still marked
/// [`MmioAccess::ReadWrite`] (`2`) in firmware `HwData`.
pub(crate) const FLAGGED_UNUSED_MMIO_SLOTS: &[usize] = &[
    2, 5, 6, 7, 8, 30, 33, 34, 37, 38, 42, 43, 46, 47, 48, 49, 52,
];

/// Firmware-mandated `RegionC` (`0x1000` bytes) baseline calibration words for
/// A18 Pro / MacBook Neo (`T8140` / `G17P`, macOS 26.6.2 ABI).
pub(crate) const REGION_C_DEFAULTS: &[(usize, u32)] = &[
    (0x0024, 0x0000_0bb8), // 3000 ms watchdog baseline
    (0x0030, 0x0000_0001),
    (0x0034, 0x0000_0001),
    (0x003c, 0x0000_0078), // 120 Hz pacing reference
    (0x0054, 0x0028_ffff),
    (0x0058, 0x0000_ffff),
    (0x005c, 0x0001_0000),
    (0x0060, 0x0001_0000),
    (0x0064, 0x0003_0000),
    (0x0068, 0x0001_0000),
    (0x0078, 0x0000_0001),
    (0x0084, 0x0000_254e), // 9550 mW default power limit
    (0x0088, 0x0000_03e8), // 1000
    (0x008c, 0x0000_03e8),
    (0x0098, 0x0000_03e8),
    // Thermal / power governor filter coefficients (IEEE-754 f32 bit patterns)
    (0x07c4, 0x0000_07d0), // 2000
    (0x07c8, 0x3f80_0000), // 1.0f
    (0x07cc, 0x3f4c_cccd), // 0.8f
    (0x07d0, 0x3e4c_cccd), // 0.2f
    (0x07d4, 0x3f66_6666), // 0.9f
    (0x07d8, 0x3dcc_cccd), // 0.1f
    (0x07dc, 0x3e80_0000), // 0.25f
    (0x07e0, 0x3f19_999a), // 0.6f
    (0x07e4, 0x3f66_6666), // 0.9f
    (0x07e8, 0x0000_0006),
    (0x07ec, 0x0000_0001),
    (0x07f0, 0x0000_0001),
    (0x07f4, 0x0000_0064), // 100
    (0x07f8, 0x0000_0064), // 100
    // Idle & residency policy thresholds (250 ms progress watchdog across 3D/TA/CL)
    (0x0998, 0x0000_00fa),
    (0x099c, 0x0000_00fa),
    (0x09a0, 0x0000_00fa),
    (0x09a4, 0x0000_0001),
    (0x09b8, 0x0009_27c0), // 600000
    (0x09bc, 0x0009_27c0), // 600000
    (0x09c0, 0x0000_0005),
    (0x09c8, 0x0000_0028),
    (0x09cc, 0x0000_0032),
    (0x09d0, 0x0000_0001),
    // Queue & ring watermark defaults
    (0x0e1c, 0x0000_0100),
    (0x0e38, 0x0000_0300),
    (0x0e3c, 0x0000_0100),
    (0x0e50, 0x0000_0100),
];

/// Firmware-mandated `PrimaryStatus` (`0xeb00` bytes) baseline calibration words
/// for A18 Pro / MacBook Neo (`T8140` / `G17P`, macOS 26.6.2 ABI).
pub(crate) const PRIMARY_STATUS_DEFAULTS: &[(usize, u32)] = &[
    (0x0004, 0x0000_0001),
    (0xe434, 0x0000_0001),
    (0xe450, 0x0000_000f),
    (0xe454, 0x3f00_0000), // 0.5f
    (0xe458, 0x4088_0000), // 4.25f
    (0xe45c, 0x0000_0028),
    (0xe460, 0x0000_0001),
    (0xe508, 0x0000_2af8), // 11000
    (0xe50c, 0x0000_1f40), // 8000
    (0xe518, 0x41a2_b852), // 20.34f
    (0xe51c, 0x4116_0419), // 9.376f
    (0xe530, 0x0000_26ac), // 9900
    (0xe534, 0x0000_00c8), // 200
    (0xe548, 0x42c8_0000), // 100.0f
    (0xe54c, 0x43c8_0000), // 400.0f
    (0xe550, 0x0000_00c8), // 200
    (0xe568, 0x0000_0001),
    (0xe56c, 0x0000_254e), // 9550 mW default power limit
    (0xe570, 0x3f00_0000), // 0.5f
    (0xe574, 0x40cc_cccd), // 6.4f
    (0xe58c, 0x0000_0001),
    (0xe600, 0x0000_0001),
    (0xe604, 0x0000_0001),
    (0xe608, 0x0000_0004),
    (0xe60c, 0x0000_0001),
    (0xe610, 0x0000_0001),
    (0xe614, 0x0000_0001),
    (0xe618, 0x0000_0001),
    (0xe924, 0x0000_0001),
    (0xe928, 0x0000_01f4), // 500
    (0xe92c, 0x0000_0006),
    (0xe930, 0x0000_30d4), // 12500
    (0xe934, 0x0000_30d4),
    (0xe938, 0x0000_30d4),
    (0xe93c, 0x0000_30d4),
    (0xe940, 0x0000_30d4),
    (0xe944, 0x0000_30d4),
    (0xe948, 0x0000_0fa0), // 4000
    (0xe95c, 0x0000_30d4),
    (0xe960, 0x0000_30d4),
    (0xe964, 0x0000_30d4),
    (0xe968, 0x0000_30d4),
    (0xe96c, 0x0000_30d4),
    (0xe970, 0x0000_0001),
    (0xe9cc, 0x0000_0006),
    (0xe9d0, 0x0000_0dac), // 3500
    (0xe9d4, 0x0000_03e8), // 1000
    (0xe9d8, 0x0000_0bb8), // 3000
    (0xe9dc, 0x0000_0064), // 100
    (0xea0c, 0x0000_0001),
    (0xea10, 0x0000_0004),
    (0xea1c, 0x0000_1f40), // 8000
    (0xea20, 0x0000_00c8), // 200
    (0xea24, 0x0000_0fa0), // 4000
    (0xea28, 0x0000_00c8), // 200
    (0xea2c, 0x0000_07d0), // 2000
    (0xea30, 0x0000_00c8), // 200
];

pub(crate) const DOORBELLS_G17P: DoorbellMap = DoorbellMap {
    work_kick_opcode: 0x0083,
    share_ta_fr_doorbell: false,
    control_kick_msg: 0x0083_0000_0000_0010,
    wakeup_kick_msg: None,
    fwctl_kick_msg: None,
    enable_proc_msg: Some(0x0084_0000_0000_0011),
    start_ctrl_msg: Some(0x0089_0000_0000_0000),
};

pub(crate) const SCHEDULED_PROFILE_G17P: ScheduledProfile = ScheduledProfile {
    codec: CODEC_G17P,
    native_mesh: None,
    compute_unit_flags: 0,
    kick_mode: ScheduledKickMode::PlainDoorbell,
    framing: ScheduledFraming::DirectWithEventSignal,
    completion_mode: ScheduledCompletionMode::DirectRingAndStatus,
    grid_alloc: GridAllocSpec {
        render_max_grid: 64,
        render_reserved_mask: 1u32 << 4,
        compute_min_grid: 64,
        compute_max_grid: 128,
        pb_slot_per_render_pair: false,
        render_extra_grids: (0, 0),
    },
    save_span: 0x44_0000,
    save_stride: 0x8_0000,
    save_size: 0x7_8000,
    save_slot_count: 8,
    robustness_extra_page: true,
    compute_state_span: 0x1_8000,
    fixed_save_area_offset: None,
    compute_support_control: 0xe0a0_0001,
    compute_support_flags: 0,
    compute_support_kind: 0x9f,
    compute_support_phase: 1,
    compute_dispatch_uses_slot_va: true,
    compute_queue_sub_from_ordinal: true,
    compute_identity_base: 0x0200_0208_0300_0247,
    compute_identity_step: 0x0000_0002_0000_0001,
    compute_gate_zero: false,
    render_timeout_word: 0xffff,
    render_fr_primary_trim: 3,
    render_work_record_ready: false,
    render_uses_global_ordinal: true,
    render_scheduler_hint: 0,
    render_ta_ts_end_separate: true,
    render_fw_user_timestamps: false,
    render_ctrl_waits_rx: false,
    drain_control_before_render: false,
    render_needs_drain: false,
    close_context_opcode: Some(crate::fw::proto::ControlOpcode::CloseContext),
    slot_pool_depth: 8,
    render_lane_reuse_ignores_priority: false,
    compute_event_grid_bias: 0,
    compute_support_mirrors_active_counter: false,
    compute_wrapper_mode: ComputeWrapperMode::DirectFixedOrdinal,
    merge_work_record_on_wrap_reuse: true,
};

pub(crate) const OPERAND_SPEC_G17P: OperandPoolSpec = OperandPoolSpec::BankedFList {
    bank_format: OperandBankFormat::G17PBankTable,
    reserved_boot_banks: 2,
    // Power-of-2 buffer counts so total 4 KiB pages (16*256 = 2^12 compute,
    // 32*256 = 2^13 render) exactly divide the 2^18-entry (2 MiB) directory.
    compute: OperandStageSpec {
        alloc_buffers: 16,
        initial_registered: 16,
        buffer_size: 0x10_0000,
        buffer_stride: 0x10_8000,
        directory_size: 0x20_0000,
        table_flag: 1u64 << 60,
        fixed_vm_offset: Some(0),
        needs_ctrl_registration: false,
        repeat_directory: true,
    },
    render: OperandStageSpec {
        alloc_buffers: 32,
        initial_registered: 32,
        buffer_size: 0x10_0000,
        buffer_stride: 0x10_8000,
        directory_size: 0x20_0000,
        table_flag: 1u64 << 60,
        fixed_vm_offset: Some(0x0200_0000),
        needs_ctrl_registration: false,
        repeat_directory: true,
    },
};

pub(crate) const TVB_SPEC_G17P: TvbSpec = TvbSpec::Compact(CompactTvbSpec {
    max_pb_slots: 0,
    block_size: TVB_BLOCK_SIZE as u64,
    block_stride: TVB_BLOCK_STRIDE,
    page_size: TVB_PAGE_SIZE,
    pages_per_block: TVB_PAGES_PER_BLOCK,
    init_blocks: 32,
    max_blocks: 0x0c18,
    page_list_size: 0x1_0000,
    block_list_size: 0x8000,
    gpu_page_list_va: TVB_CONTEXT_BASE + 0x19_0000,
    gpu_aux_va: TVB_CONTEXT_BASE + 0x18_0000,
    gpu_aux_size: 2 * uat::PAGE_SIZE,
    gpu_scene_base_va: TVB_CONTEXT_BASE + 0x17_8000,
    gpu_scene_base_size: uat::PAGE_SIZE,
    gpu_scene_slots_va: TVB_CONTEXT_BASE + 0x08_0000,
    scene_slot_stride: 4,
    initial_block_id: 0x11,
    scene_table_slots: 79,
    cycle_base: 0x17_8000,
    cycle_stride: 0x20,
    scene_slot0_separate: true,
    pool_a_entries: 35,
    ta_status_low_va: TVB_CONTEXT_BASE + 0x07_8000,
    fr_status_low_va: TVB_CONTEXT_BASE + 0x1a_8000,
    reserve_pages: 0x1020,
    block_id_skip_6: true,
    growth_mode: TvbGrowthMode::FixedStep(10),
    first_grow_maint: false,
    reply_clears_context_word: true,
    reply_echoes_halt_count: false,
    reply_waits_rx: false,
    wait_manager_convergence: false,
    uses_upper_root: false,
    oom_echoes_cookie: false,
    extra_status_low_vas: &[],
    status_in_primary_root: false,
    extra_control_regions: &[],
    scene_record1_word: 0,
    pool_a_hdr_word: 0,
    seed_pool_a_ready: false,
    scene_cycle_period: 36,
    seed_scene_active: false,
});

pub(crate) const SCRATCH_SPEC_G17P: ScratchSpec = ScratchSpec::Compact(CompactScratchSpec {
    deflake_va: TVB_CONTEXT_BASE + 0x07_0000,
    deflake_size: uat::PAGE_SIZE,
    deflake_offsets: [0x2a0, 0x20, 0],
    aux_fb_va: TVB_CONTEXT_BASE + 0x07_4000,
    aux_fb_size: uat::PAGE_SIZE,
    aux_fb_seed: Some((0x480, 0x6000_0000, 0x35b)),
    ta_status_va: TVB_CONTEXT_BASE + 0x07_8000,
    fr_status_va: TVB_CONTEXT_BASE + 0x1a_8000,
    maps_status_in_scratch: false,
    tpc_multiplier: 1,
    layered_heapmeta_offset: 0,
    layered_layermeta_after_heapmeta: 0,
    uses_upper_root: false,
    cluster_tilemap_splits: 0,
    cluster_meta_size: 0,
});

/// Boot & DVFS/PMP profile for A18 Pro / MacBook Neo (`T8140` / `G17P`).
pub(crate) const BOOT_PROFILE_G17P: BootProfile = BootProfile {
    abi: ChipAbi::G17P,
    clusters: 1,
    sgx_phys_base: SGX_PHYS_BASE,
    cdm_save_aux_offsets: [0x1480, 0x1488, 0x1490, 0x1498],
    operand_state_offsets: [0x1_2800, 0x1_3000, 0x0_9405, 0x1_2400, 0x5, 0x0_9000],
    operand_state_bytes: 0x1_8000,
    operand_buffer_size: 0x40_0000,
    operand_buffer_stride: 0x40_8000,
    operand_initial_buffers: 14,
    default_max_power_mw: 9_550,
    fast_die0_limit_temp: 110,
    fast_die0_release_temp: 80,
    firmware_sw_interrupt: Some(0x3_0101_4048),
    default_active_mcc_mask: 0,
    default_sample_period_ms: 16,
    default_sample_period_aic_clks: 384_000,
    default_gpc_enabled: true,
    region_c_size: 0x1000,
    primary_status_size: init_layout::PRIMARY_STATUS_SIZE,
    region_c_defaults: REGION_C_DEFAULTS,
    primary_status_defaults: PRIMARY_STATUS_DEFAULTS,
    power_spec: PowerSpec::HostDvfsAndPmpPtd(DvfsPmpProfile {
        hwdata_controller_offset: 0x5240,
        hwdata_scale_offset: 0x5db4,
        hwdata_target_offsets: [0x5db8, 0x5dc0, 0x5e00],
        telemetry_ps_offset: 0x5240 + 0x2c,
        telemetry_aux_offset: 0x5240 + 0x9c,
        pmp_power_report_bit: 9,
        pmp_dvfs_slot: 2,
        ptd_ps_req_index: 392,
        ptd_ps_ack_index: 396,
        ptd_dvfs_index: 400,
        ptd_read_base: 0x3_003c_0000,
        ptd_update_base: 0x3_003d_0000,
        dcs_base: 0x2_2040_0000,
    }),
    default_max_pstate: 10,
    opp_promote_group5_row6: false,
    default_core_mask: Some(0x3d),
    g16_hwdata: None,
};

const COMPAT_G17P: &[[u32; 3]] = &[[26, 6, 2]];

/// A18 Pro / MacBook Neo (`T8140` / `G17P`) static configuration.
pub(crate) const CHIP_T8140_G17P: ChipConfig = ChipConfig {
    name: "Apple A18 Pro / Neo (G17P)",
    chip_id: 0x8140,
    gpu_gen: GpuGen::G17,
    gpu_variant: GpuVariant::P,
    abi: ChipAbi::G17P,
    expected_hw_gen: 0x0a,
    expected_hw_variant: 0x00,
    num_ascs: 2,
    submission: SubmissionModel::Scheduled,
    sgx_mmio_large: true,
    needs_l2_region: true,
    needs_firmware_region: true,
    fault_reg_layout: FaultRegLayout::AscPrivate,
    core_mask_layout: CoreMaskLayout::PackedG14X,
    uses_asc_private_fw_pages: false,
    supports_soft_faults: false,
    supports_shader_helpers: true,
    evictable_backing: false,
    extra_render_flags: kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_VERTEX_SCRATCH
        | kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NO_VERTEX_CLUSTERING,
    accepted_fw_compats: COMPAT_G17P,
    uat: UatConfig {
        ias: 42,
        oas: 42,
        vm_start: uat::PAGE_SIZE as u64,
        vm_end: (1u64 << 42) - 2 * (uat::PAGE_SIZE as u64),
        vm_kernel_min_size: 0x4000_0000,
        fw_arena_base: 0xffff_fc22_0000_0000,
        fw_arena_size: 58u64 << 30,
        dummy_unk_page_va: None,
        reserved_user_va: None,
        vdm_va_window: Some((TVB_CONTEXT_BASE, TVB_CONTEXT_BASE + (1u64 << 32))),
        reserved_boot_asids: 3,
        upper_root: UpperRootPolicy::None,
        usc_base: UscBasePolicy::Fixed(layout::USC_EXEC_BASE),
        needs_handoff_dekker: false,
        ctx0_alias_base: Some(0x70_0000_0000),
        compact_dynamic_size: 0x0300_0000,
        has_compact_high_overflow: true,
        secondary_l0_mirror: true,
    },
    doorbells: DOORBELLS_G17P,
    timestamp: TimestampSpec::HostTickWriteback {
        tick_hz: 24_000_000,
    },
    operand_pool: OPERAND_SPEC_G17P,
    tvb: TVB_SPEC_G17P,
    scratch: SCRATCH_SPEC_G17P,
    scheduled: Some(&SCHEDULED_PROFILE_G17P),
    microseq: None,
    boot_profile: &BOOT_PROFILE_G17P,
    alternate_variants: &[],
};

// ============================================================================
// A18 Pro / MacBook Neo (`G17P`) wire codec
// ============================================================================

fn build_compute_program_g17p(
    profile: &BootProfile,
    p: &ComputeProgramParams,
) -> Result<ComputeProgram, WireError> {
    build_standard_compute_program(profile, p, true)
}

fn encode_compute_descriptor_g17p(
    out: &mut [u8],
    p: &ComputeDescriptorParams,
    registers: &[RegisterWrite],
) -> Result<(), WireError> {
    let raw = ComputeDescriptor::encode_common(out, p, registers, true, false, true)?;
    let n = registers.len() as u16;
    raw.counts = [n - 2, n - 1, n - 1, n].map(u16::to_le_bytes);
    Ok(())
}

fn encode_compute_work_record_g17p(
    p: &ScheduledComputeRecordParams<'_>,
) -> Result<WorkRecord, WireError> {
    WorkRecord::encode_direct_compute(p, p.primary_reg_count, WORK_RECORD_RETIRE_COMPUTE, false)
}

fn encode_tib_config_g17p(g: &RenderGeometry) -> u64 {
    let blocks = g.tib_blocks & 0x3f;
    let samples = u64::from(g.samples);
    if samples <= 1 {
        return blocks;
    }
    let banks = if g.tib_blocks > 64 {
        4
    } else if g.tib_blocks > 32 {
        2
    } else {
        1
    };
    ((samples * banks) << 16) | blocks
}

fn encode_compute_operand_support_g17p(
    asid: u32,
    operand_bank: u32,
    directory_va: u64,
    table_va: u64,
    aux_va: u64,
    num_buffers: u32,
    buf_size: usize,
    dir_size: usize,
) -> Result<EncodedOperandSupport, WireError> {
    let rec = crate::fw::render::OperandSupport::for_banked_compute(
        asid,
        operand_bank,
        directory_va,
        table_va,
        aux_va,
        num_buffers,
        buf_size,
        dir_size,
    );
    EncodedOperandSupport::from_slice(rec.as_bytes())
}

fn encode_render_operand_support_g17p(
    operand_bank: u32,
    directory_va: u64,
    table_va: u64,
    aux_va: u64,
    allocated_buffers: u32,
    _initial_registered: u32,
) -> Result<EncodedOperandSupport, WireError> {
    let rec = crate::fw::render::OperandSupportG17PRender::new(
        6,
        operand_bank,
        directory_va,
        table_va,
        aux_va,
        allocated_buffers * 256,
        allocated_buffers,
    );
    EncodedOperandSupport::from_slice(rec.as_bytes())
}

fn build_tiling_program_g17p(p: &TilingProgramParams) -> Result<TilingProgram, WireError> {
    let tilemap_off = compact_offset(p.tilemap_va)?;
    let tpc_off = compact_offset(p.tpc_va)?;
    let heapmeta_off = compact_offset(p.heapmeta_va)?;
    let layermeta_off = compact_offset(p.layermeta_va)?;
    let d1 = compact_offset(p.deflake_1_va)?;
    let d2 = compact_offset(p.deflake_2_va)?;
    let d3 = compact_offset(p.deflake_3_va)?;
    let enc_off = compact_offset(p.vdm_ctrl_stream_va)?;

    let target_layers = if p.geom.layers > 1 {
        0xe000u64 | u64::from(p.geom.layers - 1)
    } else {
        0x8000u64
    };
    let layer_mask = if p.geom.layers > 1 {
        0x4000u64 | u64::from(p.geom.layers - 1)
    } else {
        0
    };

    let mut regs = [(0u32, 0u64); MAX_TILING_PROGRAM_REGS];
    let list: [RegisterWrite; 78] = [
        (0x01748, 0x1),
        (0x10141, 0x200),
        (0x1c039, tilemap_off),
        (0x1c9c8, tilemap_off),
        (0x1c0a1, tpc_off),
        (0x1c031, heapmeta_off | (1u64 << 63)),
        (0x1c9c0, heapmeta_off | (1u64 << 63)),
        (0x1c051, 0x003a_0012_006b_0003),
        (0x1c061, 0x1),
        (0x10149, p.geom.utile_config),
        (0x10139, p.ppp_multisamplectl),
        (0x10111, d1),
        (0x1c9b0, d1),
        (0x10119, d2),
        (0x1c9b8, d2),
        (0x1c958, 0x1),
        (0x1c950, d3 | (1u64 << 50)),
        (0x1c930, 0x0),
        (0x1c880, enc_off),
        (0x1c890, p.tiling_control),
        (0x1c079, layermeta_off),
        (0x1c9d8, layermeta_off),
        (0x10151, 0),
        (0x1c199, 0),
        (0x1c1a1, 0),
        (0x1c1a9, 0),
        (0x1c1b1, 0),
        (0x1c1b9, 0),
        (0x1c8f8, 0x8860),
        (0x10061, p.usc_exec_base),
        (0x11801, p.helper_binary_va),
        (0x11809, p.helper_data_va),
        (0x11f71, p.helper_config),
        (0x1c0b1, p.geom.size1),
        (0x1c850, p.geom.size1),
        (0x10131, 0x88),
        (0x10121, u64::from(p.ppp_ctrl)),
        (0x10129, p.geom.pixels),
        (0x101b9, p.geom.screen),
        (0x1c069, p.geom.x_blocks),
        (0x1c071, p.geom.y_blocks),
        (0x1c081, p.geom.size2),
        (0x1c0a9, p.geom.size3),
        (0x10171, 0x100),
        (0x10169, target_layers),
        (0x0a309, 0),
        (0x1c8e0, u64::MAX),
        (0x1c8e8, u64::MAX),
        (0x1c898, 0),
        (0x101e1, 0x1c),
        (0x1c9e8, layer_mask),
        (0x1a099, 0),
        (0x1a0a1, 0),
        (0x1a069, 0),
        (0x1a071, 0),
        (0x1a0c9, 0),
        (0x1a0d1, 0),
        (0x101c9, 0),
        (0x0d471, 0),
        (0x1a0f1, 0x8),
        (0x10799, 0xff_0000),
        (0x1c830, u64::from(p.pb_slot)),
        (0x1ca30, p.cycle),
        (0x16c39, p.cycle),
        (0x1c910, p.record_index),
        (0x0a5a1, p.ta_gate),
        (0x0d419, 0x0000_0002_0000_0001),
        (0x1ca10, p.ta_lifecycle),
        (0x014a1, p.ta_lifecycle),
        (0x0a349, p.ta_lifecycle),
        (0x10209, p.work_stamp),
        (0x1c9f0, p.work_stamp),
        (0x14320, p.work_stamp),
        (0x14308, p.completion_control),
        (0x14318, p.ta_status_va | 1),
        (0x01740, 0x1),
        (0x1c880, d1),
        (0x1c898, 0x1),
    ];
    regs[..list.len()].copy_from_slice(&list);
    Ok(TilingProgram::from_parts(regs, list.len(), [(0, 0); 9], 0))
}

fn build_fragment_programs_g17p(p: &FragmentProgramParams) -> FragmentPrograms {
    let tib_encoding = encode_tib_config_g17p(&p.geom);
    let stencil_clear = u64::from(p.isp_bgobjvals) | 0x300;

    let mut primary = [(0u32, 0u64); MAX_FRAGMENT_PROGRAM_REGS];
    let list: [RegisterWrite; 93] = [
        (0x01739, 0x1),
        (0x10009, p.geom.utile_config),
        (0x15379, p.store_pipeline_bind),
        (0x15381, p.store_pipeline),
        (0x15369, p.load_pipeline_bind),
        (0x15371, p.load_pipeline),
        (0x15131, u64::from(p.merge_upper_x)),
        (0x15139, u64::from(p.merge_upper_y)),
        (0x100a1, 0),
        (0x15069, 0),
        (0x15071, 0),
        (0x16058, 0),
        (0x10019, p.ppp_multisamplectl),
        (0x100b1, p.geom.macro_size),
        (0x16030, p.geom.macro_size),
        (0x100d9, p.geom.screen),
        (0x0a301, 0),
        (0x10791, 0xff_0200),
        (0x16098, p.heapmeta_va),
        (0x15109, p.isp_scissor_base),
        (0x15101, p.isp_dbias_base),
        (0x15021, p.aux_fb_flags),
        (
            0x15211,
            (u64::from(p.geom.height_px) << 32) | u64::from(p.geom.width_px),
        ),
        (0x15049, AUX_FB_PAGE_COUNT_DEFAULT),
        (0x10051, tib_encoding),
        (0x15321, u64::from(p.isp_zls_pixels)),
        (0x15301, u64::from(p.isp_bgobjdepth)),
        (0x15309, stencil_clear),
        (0x15311, p.isp_oclqry_base),
        (0x15319, p.zls_ctrl),
        (0x15349, 0x0404_0404),
        (0x15351, 0),
        (0x15329, p.depth.base),
        (0x15331, p.depth.base),
        (0x15339, p.stencil.base),
        (0x15341, p.stencil.base),
        (0x15231, 0),
        (0x15221, 0),
        (0x15239, 0),
        (0x15229, 0),
        (0x15401, u64::from(p.depth.stride)),
        (0x15421, u64::from(p.depth.stride)),
        (0x15409, u64::from(p.stencil.stride)),
        (0x15429, u64::from(p.stencil.stride)),
        (0x153c1, p.depth.comp_base),
        (0x15411, u64::from(p.depth.comp_stride)),
        (0x153c9, p.depth.comp_base),
        (0x15431, u64::from(p.depth.comp_stride)),
        (0x153d1, p.stencil.comp_base),
        (0x15419, u64::from(p.stencil.comp_stride)),
        (0x153d9, p.stencil.comp_base),
        (0x15439, u64::from(p.stencil.comp_stride)),
        (0x16429, p.tilemap_va),
        (0x16060, p.layermeta_va),
        (0x16431, (4 * p.geom.size1) << 24),
        (0x10039, p.tile_config),
        (0x16020, 0),
        (0x10069, p.usc_exec_base),
        (0x11821, p.helper_binary_va),
        (0x11829, p.helper_data_va),
        (0x11f79, p.helper_config),
        (0x16451, 0),
        (0x15359, 0),
        (0x100b8, 0x8860),
        (0x16461, p.aux_fb_va),
        (0x16090, p.aux_fb_va),
        (0x101e9, 0x1c),
        (0x160a8, 0),
        (0x16068, p.geom.tile_state_base),
        (0x1a0a9, 0),
        (0x1a0b1, 0),
        (0x1a079, 0),
        (0x1a081, 0),
        (0x1a0d9, 0),
        (0x1a0e1, 0),
        (0x101c1, 0),
        (0x0d469, 0),
        (0x1a0f9, 0x8),
        (0x0a5a9, p.fr_gate),
        (0x0d429, 0x0000_0002_0000_0001),
        (0x160e0, p.fr_lifecycle),
        (0x01499, p.fr_lifecycle),
        (0x0a341, p.fr_lifecycle),
        (0x1c838, u64::from(p.pb_slot)),
        (0x1ca28, p.cycle),
        (0x10211, p.work_stamp),
        (0x10420, p.work_stamp),
        (0x14048, p.completion_control),
        (0x14080, p.fr_status_va | 1),
        (0x01731, 0x1),
        (0x16020, 0x1),
        (0x16020, 0x0),
        (0x16068, 0x4_0000),
    ];
    primary[..list.len()].copy_from_slice(&list);

    let mut partial_store = [(0u32, 0u64); MAX_PARTIAL_STORE_REGS];
    partial_store[..16].copy_from_slice(&[
        (0x15379, p.partial_store_pipeline_bind),
        (0x15381, p.partial_store_pipeline),
        (0x10039, p.tile_config),
        (0x15359, 0x20),
        (0x15331, p.depth.base),
        (0x153c9, p.depth.comp_base),
        (0x15341, p.stencil.base),
        (0x153d9, p.stencil.comp_base),
        (0x15421, u64::from(p.depth.stride)),
        (0x15431, u64::from(p.depth.comp_stride)),
        (0x15429, u64::from(p.stencil.stride)),
        (0x15439, u64::from(p.stencil.comp_stride)),
        (0x15221, 0),
        (0x15229, 0),
        (0x15319, p.zls_ctrl),
        (0x15349, 0x0404_0404),
    ]);

    let mut partial_resume = [(0u32, 0u64); MAX_PARTIAL_RESUME_REGS];
    partial_resume[..23].copy_from_slice(&[
        (0x15379, p.partial_store_pipeline_bind),
        (0x15381, p.partial_store_pipeline),
        (0x15369, p.partial_load_pipeline_bind),
        (0x15371, p.partial_load_pipeline),
        (0x10039, p.tile_config & 0xffff),
        (0x15359, 0x20),
        (0x15331, p.depth.base),
        (0x153c9, p.depth.comp_base),
        (0x15341, p.stencil.base),
        (0x153d9, p.stencil.comp_base),
        (0x15421, u64::from(p.depth.stride)),
        (0x15431, u64::from(p.depth.comp_stride)),
        (0x15429, u64::from(p.stencil.stride)),
        (0x15439, u64::from(p.stencil.comp_stride)),
        (0x15221, 0),
        (0x15229, 0),
        (0x15309, stencil_clear),
        (0x15329, p.depth.base),
        (0x153c1, p.depth.comp_base),
        (0x15339, p.stencil.base),
        (0x153d1, p.stencil.comp_base),
        (0x15319, p.zls_ctrl),
        (0x15349, 0x0404_0404),
    ]);

    let mut partial_load = [(0u32, 0u64); MAX_PARTIAL_LOAD_REGS];
    partial_load[..10].copy_from_slice(&[
        (0x15369, p.partial_load_pipeline_bind),
        (0x15371, p.partial_load_pipeline),
        (0x10039, p.tile_config & 0xffff),
        (0x15309, stencil_clear),
        (0x15329, p.depth.base),
        (0x153c1, p.depth.comp_base),
        (0x15339, p.stencil.base),
        (0x153d1, p.stencil.comp_base),
        (0x15319, p.zls_ctrl),
        (0x15349, 0x0404_0404),
    ]);

    FragmentPrograms::from_parts(
        primary,
        list.len(),
        partial_store,
        16,
        partial_resume,
        23,
        partial_load,
        10,
    )
}

fn encode_tiling_descriptor_g17p(
    out: &mut [u8],
    p: &TilingDescriptorParams,
    program: &TilingProgram,
) -> Result<(), WireError> {
    let raw = TilingDescriptor::encode_common(out, p, program.as_slice())?;
    raw.tail.uuid = (p.ta_lifecycle as u32).to_le_bytes();
    raw.tail.support_opcode = [0x44];
    Ok(())
}

fn encode_fragment_descriptor_g17p(
    out: &mut [u8],
    p: &FragmentDescriptorParams,
    progs: &FragmentPrograms,
) -> Result<(), WireError> {
    let tib = encode_tib_config_g17p(&p.prog.geom);
    let raw = FragmentDescriptor::encode_common(out, p, progs, tib, true)?;
    let n = progs.primary().len() as u16;
    raw.header.counts = [n - 3, n - 2, n - 2].map(u16::to_le_bytes);
    raw.header.primary_words = n.to_le_bytes();
    raw.tail.sync_grow = [u8::from(!p.process_empty_tiles)];
    raw.tail.fragment_flags = 1u32.to_le_bytes();
    raw.tail.stage_flag = u32::from(!p.is_first_opening).to_le_bytes();
    raw.tail.uuid = (p.prog.fr_lifecycle as u32).to_le_bytes();
    raw.tail.support_opcode = [0x53];
    raw.tail.support_aux = if p.is_first_opening {
        0x0000_a210u32
    } else {
        0u32
    }
    .to_le_bytes();
    raw.tail.enable_2208 = [1];
    raw.tail.enable_220c = [1];
    raw.tail.tail_aux = if !p.is_first_opening { 0x100u32 } else { 0u32 }.to_le_bytes();
    Ok(())
}

fn encode_queue_record_g17p(
    p: crate::fw::queue::QueueParameters,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let rec = crate::fw::queue::QueueRecordG17P::new(p);
    let src = rec.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

fn encode_queue_pointers_g17p(out: &mut [u8]) -> Result<usize, WireError> {
    let ptrs = crate::fw::queue::QueuePointersG17P::default();
    let src = ptrs.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

pub(crate) const CODEC_G17P: ScheduledCodec = ScheduledCodec {
    supports_4x_32x32_utile: true,
    block_bits: 9,
    encode_queue_record: encode_queue_record_g17p,
    encode_queue_pointers: encode_queue_pointers_g17p,
    build_compute_program: build_compute_program_g17p,
    encode_compute_descriptor: encode_compute_descriptor_g17p,
    encode_compute_work_record: encode_compute_work_record_g17p,
    encode_render_work_record: WorkRecord::for_render_with_deps,
    encode_compute_scheduler: ComputeScheduler::direct,
    encode_tib_config: encode_tib_config_g17p,
    encode_compute_operand_support: encode_compute_operand_support_g17p,
    encode_render_operand_support: encode_render_operand_support_g17p,
    build_tiling_program: build_tiling_program_g17p,
    build_fragment_programs: build_fragment_programs_g17p,
    encode_tiling_descriptor: encode_tiling_descriptor_g17p,
    encode_fragment_descriptor: encode_fragment_descriptor_g17p,
};
