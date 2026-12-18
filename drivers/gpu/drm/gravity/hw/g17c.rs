// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Hardware configuration, macOS `27.3` boot deltas, and dual-ASC wrapped SKSM
//! scheduled profile for Apple M5 Max (`T6050` / `G17C`, 4 clusters / 40 cores).
//!
//! # WARNING: 100% UNTESTED ON REAL HARDWARE
//!
//! This module was derived strictly from the clean-room M5 Pro (`G17S`) ->
//! M5 Max (`G17C`) delta specification and has **never been booted or tested on
//! real M5 Max silicon**. Do not assume it works without hardware verification.

use crate::{
    fw::{
        proto::layout,
        render::{
            EncodedOperandSupport,
            TilingProgram,
            TilingProgramParams,
            TVB_CONTEXT_BASE, //
        },
        WireError, //
    },
    hw::{
        g17p,
        g17s,
        regs::uat,
        BootProfile,
        ChipAbi,
        ChipConfig,
        CompactScratchSpec,
        ComputeWrapperMode,
        CoreMaskLayout,
        DvfsPmpProfile,
        FaultRegLayout,
        GpuGen,
        GpuVariant,
        NativeMeshSpec,
        OperandPoolSpec,
        OperandStageSpec,
        PowerSpec,
        ScheduledCodec,
        ScheduledCompletionMode,
        ScheduledFraming,
        ScheduledKickMode,
        ScheduledProfile,
        ScratchSpec,
        SubmissionModel,
        TimestampSpec,
        UatConfig,
        UpperRootPolicy,
        UscBasePolicy, //
    },
};

/// M5 Max (`G17C`) hardware core ID written to `hwdata + 0x10d4`.
pub(crate) const G17C_CORE_ID: u32 = 0x19;

/// M5 Max (`G17C`) maximum shader core count (`4` clusters × `10` cores).
pub(crate) const G17C_MAX_CORES: u32 = 40;

/// M5 Max (`G17C`) default full 8-MCC bitmask (`0xff`; binned SKUs use `0x3f` / `0xf3`).
pub(crate) const G17C_DEFAULT_ACTIVE_MCC_MASK: u32 = 0xff;

/// M5 Max (`G17C`) power-controller tunable at `hwdata + 0x9ca8` and `status_a_aux + 0x608`
/// (`3000` on `G17S` -> `2000` on `G17C`).
pub(crate) const G17C_POWER_CTRL_TUNABLE: u32 = 2000;

/// Conservative default 4-cluster GPU power budget in mW when DT `apple,max-power-milliwatt`
/// is absent.
pub(crate) const G17C_DEFAULT_MAX_POWER_MW: u32 = 160_000;

/// Reserved user VA window covering two `G17C` 8 MiB × 32-buffer unified operand banks
/// (`2 × 272 MiB = 544 MiB`, rounded up to `576 MiB`).
pub(crate) const SHARED_OPERAND_RESERVED_SIZE_G17C: u64 = 0x2400_0000;

/// Physical address of MCache (`PIO Slot 3`) bank `bit` (`0..8`) from `active-mcc-bit-vector`.
#[inline]
pub(crate) const fn g17c_mcc_bank_pa(bit: u32) -> u64 {
    0x22_2000_0000 + (((bit & 0x3f) as u64) << 25) + 0x10_4000
}

/// All 4 AFR (`PIO Slot 20`) physical register banks on M5 Max (`G17C`, `0x4_0000` each).
pub(crate) const G17C_AFR_BANKS_PA: [u64; 4] = [
    0x23_0300_0000,
    0x23_0320_0000,
    0x23_0340_0000,
    0x23_0360_0000,
];

/// Base physical address of the 4 contiguous per-cluster DVFM (`PIO Slot 24`) banks
/// (`0x23_00ec_0000..0x23_00ef_ffff`, 4 × 64 KiB = `0x4_0000`).
pub(crate) const G17C_DVFM_BASE_PA: u64 = 0x23_00ec_0000;

/// Nominal 4-cluster per-cluster GPU leakage defaults (`hwdata + 0x17560..+0x1756f`, IEEE-754 f32
/// bits; halved per-cluster multiplier vs `G17S` per Section 8.2 of the G17S->G17C delta spec).
pub(crate) const G17C_DEFAULT_GPU_LEAKAGE_F32: [u32; 4] = [
    0x445b_8000, // 878.0f
    0x4466_4000, // 921.0f
    0x445b_8000, // 878.0f
    0x4466_4000, // 921.0f
];

/// Nominal 4-cluster per-cluster SRAM leakage defaults (`hwdata + 0x175e0..+0x175ef`, IEEE-754 f32
/// bits; `sram_raw / 4.0` vs `/ 2.0` on `G17S`).
pub(crate) const G17C_DEFAULT_SRAM_LEAKAGE_F32: [u32; 4] = [
    0x429e_0000, // 79.0f
    0x429e_0000, // 79.0f
    0x429e_0000, // 79.0f
    0x429e_0000, // 79.0f
];

/// M5 Max (`G17C`) AFR / clock-scaling dynamic power estimation constants (stored as exact
/// IEEE-754 bit patterns so kernel arm64 code never touches hardware FP registers):
/// dynamic scaling factor `21.7`, per-state current cap `38,600 mA`, GPU cluster dynamic
/// coefficient `20.15`, per-cluster current cap `48,500 mA`.
#[expect(dead_code)]
pub(crate) const G17C_AFR_POWER_SCALE_F64_BITS: u64 = 0x4035_b333_3333_3333; // 21.7
#[expect(dead_code)]
pub(crate) const G17C_AFR_CURRENT_CAP_MA: u32 = 38_600;
#[expect(dead_code)]
pub(crate) const G17C_CLUSTER_POWER_COEFF_F64_BITS: u64 = 0x4034_2666_6666_6666; // 20.15
#[expect(dead_code)]
pub(crate) const G17C_CLUSTER_CURRENT_CAP_MA: u32 = 48_500;

/// Exact M5 Max (`G17C`) GPU rail voltage/temperature leakage polynomial table
/// (8 rows × 11 columns `c[0]..c[10]`, stored as exact IEEE-754 binary64 bit patterns).
/// Row selection picks the first row `r` in `0..7` where `c[0] > base_leakage`, or row `7`
/// (`c[0] = -1.0`). Kept ready for live silicon fuse calibration (`0x23_8837_4000`).
#[expect(dead_code)]
#[rustfmt::skip]
pub(crate) const G17C_GPU_LEAKAGE_POLY: [[u64; 11]; 8] = [
    // Row 0 (threshold 1623.2018)
    [0x40995ccea4a8c155, 0x403555c05a66437d, 0x3fc7023c383203d9, 0x3fd2e212e730f09a, 0x3fce15dddea9f5cc, 0x3ff6bd6f2c6786ef, 0x3feab4d9c4e8d847, 0x3ff1bbe77e2487a6, 0x4050b9e630a3ffd4, 0x3ff0671a6c8711d3, 0x3fb1200b1d819bde],
    // Row 1 (threshold 2033.619)
    [0x409fc679db22d0e5, 0x40357e48b7b3694d, 0x3fc58667134af14a, 0x3fcee7547c152555, 0x3fd912f1bacfb692, 0x3fee554e25ab92e0, 0x3feb8f58be285e5d, 0x3ff0ccccd90a06cc, 0x4050f03252c599fe, 0x3ff067f4b8fc5d43, 0x3fc190076c2f882e],
    // Row 2 (threshold 2469.9445)
    [0x40a34be395810625, 0x403562cbd47cb265, 0x3fc2bdd26e7810bc, 0x3fd064e2344e024a, 0x3fda1b968133df5f, 0x3fe614a6d96c361a, 0x3feb865287a308d1, 0x3ff0ccccf6dc1859, 0x404fb825c7c09cbb, 0x3ff06129dc51b0bf, 0x3fc66e10902607af],
    // Row 3 (threshold 2654.3708)
    [0x40a4bcbdd97f62b7, 0x40352c08a879c902, 0x3fbff0f4739f1ea3, 0x3fd45d412f5f19bd, 0x3fe0a98717e6af53, 0x3fd9945f4f769501, 0x3feba1ca26b2059b, 0x3ff0cccce077df60, 0x40502021d821bcdd, 0x3ff062e07c0a4034, 0x3fc5d18286404e61],
    // Row 4 (threshold 2863.7098)
    [0x40a65f6b6ae7d567, 0x403551d6142a1c21, 0x3fc17d45ad0207c4, 0x3fd0e3e3c3c7aed7, 0x3fddabcb8a86b3e9, 0x3fe22b209ee8329d, 0x3feba9453781c6be, 0x3ff0ccccd2b67e36, 0x404f3a6759aa81b0, 0x3ff05fa1a98ccf55, 0x3fc6ec5d2abefeff],
    // Row 5 (threshold 3345.5255)
    [0x40aa230d0e560419, 0x40353e4a49d4aa7e, 0x3fbb6cb4c6751f1d, 0x3fda74edd59c404d, 0x3fe3b2038aaebff7, 0x3fc975cbe3cd4180, 0x3feb90ce167a3d2e, 0x3ff4ca6e2c90e524, 0x404b6a14e209bf99, 0x3ff04fd276ae7a4a, 0x3fc6887fc8c1d032],
    // Row 6 (threshold 4205.5775)
    [0x40b06d93d70a3d71, 0x40350444dad1d9b5, 0x3fb43221dcc514e9, 0x3fdc0a6b7b0f9c62, 0x3fe8311f83b81e88, 0x3fba5bf4755e72ad, 0x3febaafa597c58b2, 0x3ff26e6904493cea, 0x403130dad8ce721e, 0x3ff104cfc5005105, 0x3fc8d02f1f8279d6],
    // Row 7 (threshold -1.0)
    [0xbff0000000000000, 0x4034dd29d56a870f, 0x3fb0830e083a305f, 0x3fdfad556ff1b05b, 0x3feb6201c4414ef2, 0x3fb61e606c2c80f3, 0x3fec19712e701792, 0x3ff0cccccf61dee4, 0x405f6d35b4d98a9a, 0x3ff044c55710c438, 0x3fb64a7f9a9a50bb],
];

/// Exact M5 Max (`G17C`) AFR rail voltage/temperature leakage polynomial table
/// (8 rows × 11 columns `c[0]..c[10]`, stored as exact IEEE-754 binary64 bit patterns).
#[expect(dead_code)]
#[rustfmt::skip]
pub(crate) const G17C_AFR_LEAKAGE_POLY: [[u64; 11]; 8] = [
    // Row 0 (threshold 791.578)
    [0x4088bc9fbe76c8b4, 0x40354915cf50ed6e, 0x3fc7702443abbd69, 0x3fd0790ebcec7919, 0x3fd49fe85fe86c01, 0x3ff6c2b8f9b5401f, 0x3feab4a34f279939, 0x3ff1b6ffe67ded2f, 0x4051966a9cb85538, 0x3ff0677b74d0a98f, 0x3f9d3a6a2ad2cf4d],
    // Row 1 (threshold 911.847)
    [0x408c7ec6a7ef9db2, 0x403564fefbf45316, 0x3fc619228376b012, 0x3fcc9c5a468ba89c, 0x3fdbbfbd19c6e429, 0x3ff0b982c6317f4e, 0x3feb6f807fd6eb68, 0x3ff0ccccdd4a480f, 0x405170614b205895, 0x3ff06b1d83f408d8, 0x3fbf333957fe5329],
    // Row 2 (threshold 1133.235)
    [0x4091b4f0a3d70a3d, 0x40353ec032442e04, 0x3fc3f67449e1d473, 0x3fcb158e86dbb497, 0x3fdb20fcead18c55, 0x3fee414f99557f92, 0x3feb938611b420dd, 0x3ff0ccccde865051, 0x40506c5abe10d78d, 0x3ff064b96316e9f9, 0x3fc3db7447c80e41],
    // Row 3 (threshold 1269.591)
    [0x4093d65d2f1a9fbe, 0x40351ee511ccaa5e, 0x3fc2061a8c40480c, 0x3fcc851c8a3251b2, 0x3fde5d87b6ddf39d, 0x3fe847804c4b57dd, 0x3feba46f6afe6675, 0x3ff0ccccd5bc6536, 0x405035af2396d3ef, 0x3ff063618838d778, 0x3fc5f705115c33bf],
    // Row 4 (threshold 1389.427)
    [0x4095b5b53f7ced91, 0x40354474d51ff89e, 0x3fc0d4275c06a16d, 0x3fce3ba7bbe61ce7, 0x3fe1e8c2b3a4b466, 0x3fe1187f44d51830, 0x3feba37bf1505e4e, 0x3ff0ccccd0c9397a, 0x40505fe9db8f2dda, 0x3ff064707c3308b1, 0x3fc5f362b61ba477],
    // Row 5 (threshold 1622.186)
    [0x409958be76c8b439, 0x4035349fa7507ebc, 0x3fc0461a74482c6d, 0x3fd1c30f820bc7a2, 0x3fe384ea03f45761, 0x3fde9127aa2dfec2, 0x3febc20eeadcfbc1, 0x3ff0ccccd027b85a, 0x4050f762a13d1a66, 0x3ff0682f2801a876, 0x3fc1a11edf93bfc5],
    // Row 6 (threshold 2180.421)
    [0x40a108d78d4fdf3b, 0x4034fc74dfe9c1bb, 0x3fb509e9681e71c7, 0x3fd6cf640f4ccd99, 0x3fe9ccb7e10fd50d, 0x3fc800c8d45a2583, 0x3febe6189bb01f5f, 0x3ff0ccccd2026d6e, 0x4051e68bd4fa2cf6, 0x3ff06e01b0d341bb, 0x3fbfb9706f301ceb],
    // Row 7 (threshold -1.0)
    [0xbff0000000000000, 0x4034d31ae8dbcdd7, 0x3fb031ac2c82d145, 0x3fe045dc6bc7e04c, 0x3feddf3f58e8ae65, 0x3fbd0730a721c9f0, 0x3fec407d90db1105, 0x3ff27eeeae3d0880, 0x4049c05c02d62512, 0x3ff05ea99357daba, 0x3fc16868c68c9ae3],
];

/// M5 Max (`G17C`, 100% UNTESTED) scheduled wrapped SKSM profile
/// (macOS `27.3`, 4-cluster, native mesh 1 MiB + RT + neural, `0x8_0000` compute state).
pub(crate) const SCHEDULED_PROFILE_G17C: ScheduledProfile = ScheduledProfile {
    codec: CODEC_G17C,
    native_mesh: Some(NativeMeshSpec {
        payload_size: 0x10_0000,
        payload_align: 0x2_0000,
        flist_resource_class: 0,
        flist_page_scale: 0,
        use_compact_va: false,
    }),
    compute_unit_flags: crate::fw::compute::COMPUTE_FLAG_NEURAL
        | crate::fw::compute::COMPUTE_FLAG_RT,
    kick_mode: ScheduledKickMode::SksmAndDoorbell(g17s::SKSM_SPEC_G17S),
    framing: ScheduledFraming::WrappedWithEndMarker,
    completion_mode: ScheduledCompletionMode::DriverStampAndPhase,
    grid_alloc: g17s::SCHEDULED_PROFILE_G17S.grid_alloc,
    save_span: 0x0208_0000,
    save_stride: 0x8_0000,
    save_size: 0x7_0000,
    save_slot_count: 64,
    robustness_extra_page: false,
    compute_state_span: 0x8_0000,
    fixed_save_area_offset: None,
    compute_support_control: 0x8200_0001,
    compute_support_flags: 0x04,
    compute_support_kind: 0,
    compute_support_phase: 0x04,
    compute_dispatch_uses_slot_va: false,
    compute_queue_sub_from_ordinal: false,
    compute_identity_base: 0,
    compute_identity_step: 0,
    compute_gate_zero: false,
    render_timeout_word: 0xffff,
    render_fr_primary_trim: 4,
    render_work_record_ready: true,
    render_uses_global_ordinal: false,
    render_scheduler_hint: 0,
    render_ta_ts_end_separate: true,
    render_fw_user_timestamps: true,
    render_ctrl_waits_rx: true,
    drain_control_before_render: false,
    render_needs_drain: false,
    close_context_opcode: None,
    slot_pool_depth: 24,
    render_lane_reuse_ignores_priority: true,
    compute_event_grid_bias: 0,
    compute_support_mirrors_active_counter: false,
    compute_wrapper_mode: ComputeWrapperMode::WrappedG17Priority,
    merge_work_record_on_wrap_reuse: false,
};

/// M5 Max (`G17C`, 100% UNTESTED) unified device-wide 4-cluster operand pool
/// (`32 × 8 MiB` per bank, `0x8_0000` compute state span).
pub(crate) const OPERAND_SPEC_G17C: OperandPoolSpec = OperandPoolSpec::DeviceSharedUnified {
    global_bank_va: g17s::GLOBAL_OPERAND_BANK_VA,
    pool_base_va: g17s::SHARED_OPERAND_BASE_VA,
    state_size: 0x8_0000,
    stage: OperandStageSpec {
        alloc_buffers: 32,
        initial_registered: 32,
        buffer_size: 0x80_0000,
        buffer_stride: 0x80_8000,
        directory_size: 0x80_0000,
        table_flag: 0,
        fixed_vm_offset: None,
        needs_ctrl_registration: false,
        repeat_directory: true,
    },
};

/// M5 Max (`G17C`, 100% UNTESTED) 4-cluster render scratch specification
/// (`tpc_multiplier = 4`, `cluster_tilemap_splits = 64`, `cluster_meta_size = 0x8000`).
pub(crate) const SCRATCH_SPEC_G17C: ScratchSpec = ScratchSpec::Compact(CompactScratchSpec {
    deflake_va: TVB_CONTEXT_BASE + 0x36_c000,
    deflake_size: 3 * uat::PAGE_SIZE,
    deflake_offsets: [0x980, 0xc0, 0],
    aux_fb_va: TVB_CONTEXT_BASE + 0x2f_0000,
    aux_fb_size: 2 * uat::PAGE_SIZE,
    aux_fb_seed: Some((0xb80, 0x6000_0000, 0x75b)),
    ta_status_va: TVB_CONTEXT_BASE + 0x07_8000,
    fr_status_va: TVB_CONTEXT_BASE + 0x07_c000,
    maps_status_in_scratch: true,
    tpc_multiplier: 4,
    layered_heapmeta_offset: 0x100,
    layered_layermeta_after_heapmeta: 0,
    uses_upper_root: false,
    cluster_tilemap_splits: 64,
    cluster_meta_size: 0x8000,
});

/// Boot & DVFS/PMP profile for Apple M5 Max (`T6050` / `G17C`, 4 clusters / 40 cores,
/// 100% UNTESTED on real hardware).
pub(crate) const BOOT_PROFILE_G17C: BootProfile = BootProfile {
    abi: ChipAbi::G17C,
    clusters: 4,
    sgx_phys_base: g17s::SGX_PHYS_BASE,
    cdm_save_aux_offsets: [0x1b80, 0x1b88, 0x1b90, 0x1b98],
    operand_state_offsets: [0x7_8800, 0x7_a800, 0x3_c405, 0x7_8400, 0x5, 0x3_c000],
    operand_state_bytes: 0x8_0000,
    operand_buffer_size: 0x80_0000,
    operand_buffer_stride: 0x80_8000,
    operand_initial_buffers: 32,
    default_max_power_mw: G17C_DEFAULT_MAX_POWER_MW,
    fast_die0_limit_temp: 110,
    fast_die0_release_temp: 80,
    firmware_sw_interrupt: Some(0x2_8041_4084),
    default_active_mcc_mask: G17C_DEFAULT_ACTIVE_MCC_MASK,
    default_sample_period_ms: 8,
    default_sample_period_aic_clks: 200_000,
    default_gpc_enabled: true,
    region_c_size: 0x4000,
    primary_status_size: g17p::init_layout::PRIMARY_STATUS_SIZE,
    region_c_defaults: &[],
    primary_status_defaults: &[],
    power_spec: PowerSpec::HostDvfsAndPmpPtd(DvfsPmpProfile {
        hwdata_controller_offset: 0x5380,
        hwdata_scale_offset: 0x5f08,
        hwdata_target_offsets: [0x5f0c, 0x5f14, 0x5f54],
        telemetry_ps_offset: 0x5380 + 0x2c,
        telemetry_aux_offset: 0x5380 + 0x9c,
        pmp_power_report_bit: 15,
        pmp_dvfs_slot: 3,
        ptd_ps_req_index: 480,
        ptd_ps_ack_index: 488,
        ptd_dvfs_index: 496,
        ptd_read_base: 0x2_8424_0000,
        ptd_update_base: 0x2_8425_0000,
        dcs_base: 0x22_2010_4000,
    }),
    default_max_pstate: (g17s::boot_tables::PSTATES - 1) as u32,
    opp_promote_group5_row6: false,
    default_core_mask: None,
    g16_hwdata: None,
};

const COMPAT_G17C: &[[u32; 3]] = &[[27, 3, 0]];

/// Apple M5 Max (`T6050` / `G17C`) static configuration.
///
/// **100% UNTESTED on real M5 Max hardware.**
pub(crate) const CHIP_T6050_G17C: ChipConfig = ChipConfig {
    name: "Apple M5 Max (G17C)",
    chip_id: 0x6050,
    gpu_gen: GpuGen::G17,
    gpu_variant: GpuVariant::C,
    abi: ChipAbi::G17C,
    expected_hw_gen: 0x0b,
    expected_hw_variant: 0x04,
    num_ascs: 2,
    submission: SubmissionModel::Scheduled,
    sgx_mmio_large: true,
    needs_l2_region: true,
    needs_firmware_region: true,
    fault_reg_layout: FaultRegLayout::SplitG14X,
    core_mask_layout: CoreMaskLayout::PackedG14X,
    uses_asc_private_fw_pages: false,
    supports_soft_faults: false,
    supports_shader_helpers: true,
    evictable_backing: false,
    extra_render_flags: kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_VERTEX_SCRATCH
        | kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NO_VERTEX_CLUSTERING,
    accepted_fw_compats: COMPAT_G17C,
    uat: UatConfig {
        ias: 42,
        oas: 42,
        vm_start: uat::PAGE_SIZE as u64,
        vm_end: (1u64 << 42) - 2 * (uat::PAGE_SIZE as u64),
        vm_kernel_min_size: 0x4000_0000, // 1 GiB
        fw_arena_base: 0xffff_fc22_0000_0000,
        fw_arena_size: 58u64 << 30,
        dummy_unk_page_va: None,
        reserved_user_va: Some((g17s::SHARED_OPERAND_BASE_VA, SHARED_OPERAND_RESERVED_SIZE_G17C)),
        vdm_va_window: Some((TVB_CONTEXT_BASE, TVB_CONTEXT_BASE + (1u64 << 32))),
        reserved_boot_asids: 3,
        upper_root: UpperRootPolicy::None,
        usc_base: UscBasePolicy::Fixed(layout::USC_EXEC_BASE),
        needs_handoff_dekker: false,
        ctx0_alias_base: Some(g17s::CTX0_ALIAS_BASE),
        compact_dynamic_size: 0x0700_0000,
        has_compact_high_overflow: true,
        secondary_l0_mirror: true,
    },
    doorbells: g17s::DOORBELLS_G17S,
    timestamp: TimestampSpec::HostTickWriteback {
        tick_hz: 24_000_000,
    },
    operand_pool: OPERAND_SPEC_G17C,
    tvb: g17s::TVB_SPEC_G17S,
    scratch: SCRATCH_SPEC_G17C,
    scheduled: Some(&SCHEDULED_PROFILE_G17C),
    microseq: None,
    boot_profile: &BOOT_PROFILE_G17C,
    alternate_variants: &[],
};

fn encode_compute_operand_support_g17c(
    _asid: u32,
    _operand_bank: u32,
    directory_va: u64,
    table_va: u64,
    aux_va: u64,
    num_buffers: u32,
    _buf_size: usize,
    _dir_size: usize,
) -> Result<EncodedOperandSupport, WireError> {
    g17s::encode_operand_support_g17x(false, 4, 0x800, directory_va, table_va, aux_va, num_buffers)
}

fn encode_render_operand_support_g17c(
    _operand_bank: u32,
    directory_va: u64,
    table_va: u64,
    aux_va: u64,
    allocated_buffers: u32,
    _initial_registered: u32,
) -> Result<EncodedOperandSupport, WireError> {
    g17s::encode_operand_support_g17x(true, 4, 0x800, directory_va, table_va, aux_va, allocated_buffers)
}

/// Build the 4-cluster M5 Max (`G17C`) tiling register program:
/// - `0x1c890 = 0x28_0540` (vs `0x20_0440` on 2-cluster `G17S`; `0x1c918 = 0x4` unchanged)
/// - `0x1c948` at `+0x0000` (size `0x1280`), `0x1c888` at `+0x1280` (size `0x1700`),
///   `0x16c41`/`0x1ca40` at `+0x2980`, `0x1c920` at `+0x4000` inside `cluster_meta_size = 0x8000`.
fn build_tiling_program_g17c(p: &TilingProgramParams) -> Result<TilingProgram, WireError> {
    g17s::build_tiling_program_g17x(p, 0x28_0540, 0x1280, 0x2980, 0x4000)
}

pub(crate) const CODEC_G17C: ScheduledCodec = ScheduledCodec {
    supports_4x_32x32_utile: true,
    block_bits: 10,
    encode_queue_record: g17s::encode_queue_record_g17s,
    encode_queue_pointers: g17s::encode_queue_pointers_g17s,
    build_compute_program: g17s::build_compute_program_g17s,
    encode_compute_descriptor: g17s::encode_compute_descriptor_g17s,
    encode_compute_work_record: g17s::encode_compute_work_record_g17s,
    encode_render_work_record: g17s::encode_render_work_record_g17s,
    encode_compute_scheduler: g17s::encode_compute_scheduler_g17s,
    encode_tib_config: g17s::encode_tib_config_g17s,
    encode_compute_operand_support: encode_compute_operand_support_g17c,
    encode_render_operand_support: encode_render_operand_support_g17c,
    build_tiling_program: build_tiling_program_g17c,
    build_fragment_programs: g17s::build_fragment_programs_g17s,
    encode_tiling_descriptor: g17s::encode_tiling_descriptor_g17s,
    encode_fragment_descriptor: g17s::encode_fragment_descriptor_g17s,
};
