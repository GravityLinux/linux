// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Static hardware profiles, per-SoC firmware configuration tables, and
//! pinned `13.5.0` microsequence wire codecs for Apple Silicon M1 & M2 GPUs
//! (`G13G`/`S`/`C`/`D` on `T8103`/`T600x` and `G14G`/`S`/`C`/`D` on
//! `T8112`/`T602x`).

use kernel::uapi;

use crate::{
    fw::{
        microseq::{
            MicroseqAttachment,
            MicroseqBarrierParams,
            MicroseqComputeParams,
            MicroseqInitBmParams,
            MicroseqOuterSlotParams,
            MicroseqQueueParams,
            MicroseqRenderParams,
            PipeMsgG13,
            PipeMsgG14,
            MICROSEQ_MAX_ATTACHMENTS, //
        },
        proto::{
            QueuePriority,
            Stage, //
        },
        queue::{
            QueueContextG13,
            QueueParameters,
            QueuePointersG13,
            QueueRecordG13,
            QueueRecordG14X, //
        },
        render::RenderGeometry,
        softfp::SoftF32,
        WireError, //
    },
    hw::{
        regs::uat,
        BootProfile,
        ChipAbi,
        ChipConfig,
        CoreMaskLayout,
        DoorbellMap,
        FaultRegLayout,
        GpuGen,
        GpuVariant,
        MicroseqCodec,
        MicroseqFlavor,
        MicroseqOpcodes,
        MicroseqProfile,
        OperandPoolSpec,
        PowerSpec,
        ScratchSpec,
        SubmissionModel,
        TimestampSpec,
        TvbSpec,
        UatConfig,
        UpperRootPolicy,
        UscBasePolicy, //
    },
};

/// Pinned firmware compatibility tuple (`13.5.0`) for all M1/M2 GPUs.
const COMPAT_G13_G14: &[[u32; 3]] = &[[13, 5, 0]];
const COMPAT_G13: &[[u32; 3]] = COMPAT_G13_G14;
const COMPAT_G14G: &[[u32; 3]] = COMPAT_G13_G14;
const COMPAT_G14X: &[[u32; 3]] = COMPAT_G13_G14;

/// M1/M2 RTKit doorbell map (`0x10` = KickFW wakeup, `0x11` = DeviceControl, `0x84` = FwCtl).
pub(crate) const DOORBELLS_G13_G14: DoorbellMap = DoorbellMap {
    work_kick_opcode: 0x0083,
    share_ta_fr_doorbell: false,
    control_kick_msg: 0x0083_0000_0000_0011,
    wakeup_kick_msg: Some(0x0083_0000_0000_0010),
    fwctl_kick_msg: Some(0x0084_0000_0000_0000),
    enable_proc_msg: None,
    start_ctrl_msg: None,
};

/// M1/M2 firmware timestamp aperture (`0xffff_ffae_1000_0000`, 64 MiB).
pub(crate) const TIMESTAMP_G13_G14: TimestampSpec = TimestampSpec::FirmwareAperture {
    base_va: 0xffff_ffae_1000_0000,
    size: 0x0400_0000,
    align_required: uat::PAGE_SIZE as u64,
};

/// M1/M2 BufferManager TVB pool specification (`127` PB slots, 128 KiB blocks in kernel VA).
pub(crate) const TVB_SPEC_G13_G14: TvbSpec = TvbSpec::BufferManager {
    max_slots: 127,
    block_size: 0x2_0000,
    init_blocks: 8,
    growth_step: 10,
};

/// Fixed shared BufferManager control page VAs (`13.5.0`).
pub(crate) const BUFMGR_CTL_LOW_VA: u64 = 0x20_0000_0000;
pub(crate) const BUFMGR_CTL_HIGH_VA: u64 = 0xffff_ffae_ffff_0000;

/// Unmapped/dummy VA programmed into `HwDataB.unk_30` on `13.5.0`.
pub(crate) const IOVA_UNK_PAGE: u64 = (1u64 << 39) - 2 * (uat::PAGE_SIZE as u64);

/// Firmware-ABI GPU core IDs (`HwDataB.gpu_core_id`).
pub(crate) const GPU_CORE_G13G: u32 = 11;
pub(crate) const GPU_CORE_G13S: u32 = 12;
pub(crate) const GPU_CORE_G13C: u32 = 13;
pub(crate) const GPU_CORE_G14G: u32 = 15;
pub(crate) const GPU_CORE_G14S: u32 = 16;
pub(crate) const GPU_CORE_G14C: u32 = 17;
pub(crate) const GPU_CORE_G14D: u32 = 18;

// ============================================================================
// Per-SoC `13.5.0` InitData / MMIO / Power tables
// ============================================================================

/// One firmware MMIO mapping entry in `HwDataB.io_mappings`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct G13IoMappingSpec {
    pub(crate) base: u64,
    pub(crate) per_die: bool,
    pub(crate) count: usize,
    pub(crate) range_size: usize,
    pub(crate) stride: u64,
    pub(crate) writable: bool,
}

impl G13IoMappingSpec {
    const fn new(
        base: u64,
        per_die: bool,
        count: usize,
        range_size: usize,
        stride: u64,
        writable: bool,
    ) -> Self {
        Self {
            base,
            per_die,
            count,
            range_size,
            stride,
            writable,
        }
    }
}

/// G14 power/frequency curve table parameters for `HwDataShared2.g14`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct G14CurvesConfig {
    pub(crate) t1_coef: u32,
    pub(crate) t2: &'static [i16],
    pub(crate) t3_coefs: &'static [u32],
    pub(crate) t3_scales: &'static [u32],
}

/// Complete static SoC configuration used by `boot/g13_g14.rs` to populate
/// `InitData`, `HwDataA`, `HwDataB`, `Globals`, and firmware MMIO mappings.
#[derive(Copy, Clone, Debug)]
pub(crate) struct G13G14SocConfig {
    pub(crate) chip_id: u32,
    pub(crate) gpu_core_id: u32,
    pub(crate) is_g14: bool,
    pub(crate) is_g14x: bool,
    pub(crate) base_clock_hz: u32,
    pub(crate) num_dies: u32,
    pub(crate) max_num_clusters: u32,
    pub(crate) max_num_cores: u32,
    pub(crate) max_num_frags: u32,
    pub(crate) preempt1_size: usize,
    pub(crate) preempt2_size: usize,
    pub(crate) preempt3_size: usize,
    pub(crate) compute_preempt1_size: usize,
    pub(crate) tiling_control: u32,
    pub(crate) da_unk_87c: i32,
    pub(crate) da_unk_8cc: u32,
    pub(crate) da_unk_e24: u32,
    pub(crate) db_unk_454: u32,
    pub(crate) db_unk_4e0: u64,
    pub(crate) db_unk_534: u32,
    pub(crate) db_unk_b30: u32,
    pub(crate) shared1_tab: &'static [i32],
    pub(crate) shared1_a4: u32,
    pub(crate) shared2_tab: &'static [i32],
    pub(crate) shared2_unk_508: u32,
    pub(crate) shared2_curves: Option<G14CurvesConfig>,
    pub(crate) shared3_unk: u32,
    pub(crate) shared3_tab: &'static [u32],
    pub(crate) idle_off_standby_timer_default: u32,
    pub(crate) unk_hws2_4: Option<[SoftF32; 8]>,
    pub(crate) unk_hws2_24: u32,
    pub(crate) global_unk_54: u16,
    pub(crate) sram_k: SoftF32,
    pub(crate) unk_coef_a: &'static [&'static [SoftF32]],
    pub(crate) unk_coef_b: &'static [&'static [SoftF32]],
    pub(crate) global_tab: Option<&'static [u8]>,
    pub(crate) fast_sensor_mask: [u64; 2],
    pub(crate) fast_sensor_mask_alt: [u64; 2],
    pub(crate) io_mappings: &'static [Option<G13IoMappingSpec>],
    pub(crate) sram_base: Option<u64>,
    pub(crate) sram_size: Option<usize>,
    pub(crate) default_max_power_mw: u32,
}

const F_ZERO: SoftF32 = SoftF32::from_bits(0x0000_0000);
const F_SRAM_K: SoftF32 = SoftF32::from_bits(0x3f82_8f5c); // 1.02f
const F_5_3: SoftF32 = SoftF32::from_bits(0x40a9_999a); // 5.3f
const F_6_9: SoftF32 = SoftF32::from_bits(0x40dc_cccd); // 6.9f
const F_8_0: SoftF32 = SoftF32::from_bits(0x4100_0000); // 8.0f
const F_8_2: SoftF32 = SoftF32::from_bits(0x4103_3333); // 8.2f
const F_9_0: SoftF32 = SoftF32::from_bits(0x4110_0000); // 9.0f
const F_9_799: SoftF32 = SoftF32::from_bits(0x411c_c8b4); // 9.799f
const F_9_819: SoftF32 = SoftF32::from_bits(0x411d_1aa0); // 9.819f
const F_9_826: SoftF32 = SoftF32::from_bits(0x411d_374c); // 9.826f
const F_9_838: SoftF32 = SoftF32::from_bits(0x411d_6873); // 9.838f
const F_13_0: SoftF32 = SoftF32::from_bits(0x4150_0000); // 13.0f

const HWS2_4_T6022: [SoftF32; 8] = [
    SoftF32::from_bits(0x3f80_0000), // 1.0
    SoftF32::from_bits(0x3f4c_cccd), // 0.8
    SoftF32::from_bits(0x3e4c_cccd), // 0.2
    SoftF32::from_bits(0x3f66_6666), // 0.9
    SoftF32::from_bits(0x3dcc_cccd), // 0.1
    SoftF32::from_bits(0x3e80_0000), // 0.25
    SoftF32::from_bits(0x3f00_0000), // 0.5
    SoftF32::from_bits(0x3f66_6666), // 0.9
];

const HWS2_4_T6021: [SoftF32; 8] = [
    SoftF32::from_bits(0x3f80_0000), // 1.0
    SoftF32::from_bits(0x3f4c_cccd), // 0.8
    SoftF32::from_bits(0x3e4c_cccd), // 0.2
    SoftF32::from_bits(0x3f66_6666), // 0.9
    SoftF32::from_bits(0x3dcc_cccd), // 0.1
    SoftF32::from_bits(0x3e80_0000), // 0.25
    SoftF32::from_bits(0x3f33_3333), // 0.7
    SoftF32::from_bits(0x3f66_6666), // 0.9
];

const SHARED1_ALL_FFFF: &[i32] = &[0xffff; 16];

const T8103_IOMAPS: [Option<G13IoMappingSpec>; 20] = [
    Some(G13IoMappingSpec::new(0x2_04d0_0000, false, 1, 0x1c000, 0, true)),
    Some(G13IoMappingSpec::new(0x2_0e10_0000, false, 1, 0x4000, 0, false)),
    Some(G13IoMappingSpec::new(0x2_3b10_4000, false, 1, 0x4000, 0, true)),
    Some(G13IoMappingSpec::new(0x2_0400_0000, false, 1, 0x20000, 0, true)),
    None,
    None,
    None,
    Some(G13IoMappingSpec::new(0x2_3b2e_8000, false, 1, 0x1000, 0, false)),
    Some(G13IoMappingSpec::new(0x2_3bc0_0000, false, 1, 0x1000, 0, true)),
    Some(G13IoMappingSpec::new(0x2_04d8_0000, false, 1, 0x5000, 0, true)),
    Some(G13IoMappingSpec::new(0x2_04d6_1000, false, 1, 0x1000, 0, true)),
    Some(G13IoMappingSpec::new(0x2_0000_0000, false, 1, 0xd6400, 0, true)),
    None,
    Some(G13IoMappingSpec::new(0x2_3b73_8000, false, 1, 0x1000, 0, true)),
    None,
    None,
    None,
    None,
    None,
    None,
];

const T8112_IOMAPS: [Option<G13IoMappingSpec>; 20] = [
    Some(G13IoMappingSpec::new(0x2_04d0_0000, false, 1, 0x14000, 0, true)),
    Some(G13IoMappingSpec::new(0x2_0e10_0000, false, 1, 0x4000, 0, false)),
    Some(G13IoMappingSpec::new(0x2_3b0c_4000, false, 1, 0x4000, 0, true)),
    Some(G13IoMappingSpec::new(0x2_0400_0000, false, 1, 0x20000, 0, true)),
    None,
    None,
    None,
    Some(G13IoMappingSpec::new(0x2_3b2c_0000, false, 1, 0x1000, 0, false)),
    None,
    Some(G13IoMappingSpec::new(0x2_04d8_0000, false, 1, 0x8000, 0, true)),
    Some(G13IoMappingSpec::new(0x2_04d6_1000, false, 1, 0x1000, 0, true)),
    Some(G13IoMappingSpec::new(0x2_0000_0000, false, 1, 0xd6400, 0, true)),
    None,
    None,
    None,
    None,
    Some(G13IoMappingSpec::new(0x2_04e0_0000, false, 1, 0x10000, 0, true)),
    Some(G13IoMappingSpec::new(0x2_7d05_0000, false, 1, 0x4000, 0, true)),
    Some(G13IoMappingSpec::new(0x2_3b3d_0000, false, 1, 0x1000, 0, true)),
    Some(G13IoMappingSpec::new(0x2_3b3c_0000, false, 1, 0x1000, 0, false)),
];

const fn t600x_iomaps(mcc_count: usize, has_die1: bool) -> [Option<G13IoMappingSpec>; 20] {
    [
        Some(G13IoMappingSpec::new(0x4_04d0_0000, false, 1, 0x1c000, 0, true)),
        Some(G13IoMappingSpec::new(0x2_0e10_0000, false, 1, 0x4000, 0, false)),
        Some(G13IoMappingSpec::new(0x2_8e10_4000, false, 1, 0x4000, 0, true)),
        Some(G13IoMappingSpec::new(0x4_0400_0000, false, 1, 0x20000, 0, true)),
        None,
        None,
        None,
        Some(G13IoMappingSpec::new(0x2_8e49_4000, true, 1, 0x4000, 0, false)),
        None,
        Some(G13IoMappingSpec::new(0x4_04d8_0000, false, 1, 0x8000, 0, true)),
        Some(G13IoMappingSpec::new(0x2_04d6_1000, false, 1, 0x1000, 0, true)),
        Some(G13IoMappingSpec::new(
            0x2_0000_0000,
            true,
            mcc_count,
            0xd8000,
            0x100_0000,
            true,
        )),
        None,
        None,
        Some(G13IoMappingSpec::new(0x2_643c_4000, false, 1, 0x1000, 0, true)),
        if has_die1 {
            Some(G13IoMappingSpec::new(0x22_643c_4000, false, 1, 0x1000, 0, true))
        } else {
            None
        },
        None,
        None,
        Some(G13IoMappingSpec::new(0x2_8e3d_0000, false, 1, 0x1000, 0, true)),
        Some(G13IoMappingSpec::new(0x2_8e3c_0000, false, 1, 0x2000, 0, false)),
    ]
}

const fn t602x_iomaps(chip_id: u32, mcc_count: usize) -> [Option<G13IoMappingSpec>; 24] {
    [
        Some(G13IoMappingSpec::new(0x4_04d0_0000, false, 1, 0x144000, 0, true)),
        Some(G13IoMappingSpec::new(0x2_0e10_0000, false, 1, 0x4000, 0, false)),
        Some(G13IoMappingSpec::new(0x2_8e10_6000, false, 1, 0x4000, 0, true)),
        Some(G13IoMappingSpec::new(0x4_0400_0000, false, 1, 0x20000, 0, true)),
        None,
        None,
        None,
        Some(match chip_id {
            0x6020 => G13IoMappingSpec::new(0x2_8e46_0000, true, 1, 0x4000, 0, false),
            _ => G13IoMappingSpec::new(0x2_8e47_8000, true, 1, 0x4000, 0, false),
        }),
        None,
        Some(G13IoMappingSpec::new(0x4_04e0_8000, false, 1, 0x8000, 0, true)),
        None,
        Some(G13IoMappingSpec::new(
            0x2_0000_0000,
            true,
            mcc_count,
            0xd8000,
            0x100_0000,
            true,
        )),
        Some(G13IoMappingSpec::new(0x2_8e11_8000, false, 1, 0x4000, 0, false)),
        None,
        None,
        None,
        None,
        None,
        Some(G13IoMappingSpec::new(0x2_8e3d_0000, false, 1, 0x4000, 0, true)),
        Some(G13IoMappingSpec::new(0x2_8e3c_0000, false, 1, 0x4000, 0, false)),
        Some(G13IoMappingSpec::new(0x2_8e3d_8000, false, 1, 0x4000, 0, true)),
        Some(G13IoMappingSpec::new(0x4_04ea_c000, true, 1, 0x4000, 0, true)),
        None,
        None,
    ]
}

const T6000_IOMAPS: [Option<G13IoMappingSpec>; 20] = t600x_iomaps(4, false);
const T6001_IOMAPS: [Option<G13IoMappingSpec>; 20] = t600x_iomaps(8, false);
const T6002_IOMAPS: [Option<G13IoMappingSpec>; 20] = t600x_iomaps(8, true);
const T6020_IOMAPS: [Option<G13IoMappingSpec>; 24] = t602x_iomaps(0x6020, 4);
const T6021_IOMAPS: [Option<G13IoMappingSpec>; 24] = t602x_iomaps(0x6021, 8);
const T6022_IOMAPS: [Option<G13IoMappingSpec>; 24] = t602x_iomaps(0x6022, 8);

const T600X_COEF_A: &[&[SoftF32]] = &[
    &[F_9_838],
    &[F_9_819],
    &[F_9_826],
    &[F_9_799],
    &[F_9_799],
    &[F_9_826],
    &[F_9_819],
    &[F_9_838],
];
const T600X_COEF_B: &[&[SoftF32]] = &[
    &[F_13_0],
    &[F_13_0],
    &[F_13_0],
    &[F_13_0],
    &[F_13_0],
    &[F_13_0],
    &[F_13_0],
    &[F_13_0],
];

const T8112_COEF_AB: &[&[SoftF32]] = &[&[
    F_ZERO, F_ZERO, F_ZERO, F_ZERO, F_5_3, F_ZERO, F_5_3, F_5_3,
]];

const T602X_COEF_A: &[&[SoftF32]] = &[
    &[F_ZERO, F_8_2, F_ZERO, F_6_9, F_6_9],
    &[F_ZERO, F_ZERO, F_ZERO, F_6_9, F_6_9],
    &[F_ZERO, F_8_2, F_ZERO, F_6_9, F_ZERO],
    &[F_ZERO, F_ZERO, F_ZERO, F_6_9, F_ZERO],
    &[F_ZERO, F_ZERO, F_ZERO, F_6_9, F_ZERO],
    &[F_ZERO, F_8_2, F_ZERO, F_6_9, F_ZERO],
    &[F_ZERO, F_ZERO, F_ZERO, F_6_9, F_6_9],
    &[F_ZERO, F_8_2, F_ZERO, F_6_9, F_6_9],
];
const T602X_COEF_B: &[&[SoftF32]] = &[
    &[F_ZERO, F_9_0, F_ZERO, F_8_0, F_8_0],
    &[F_ZERO, F_ZERO, F_ZERO, F_8_0, F_8_0],
    &[F_ZERO, F_9_0, F_ZERO, F_8_0, F_ZERO],
    &[F_ZERO, F_ZERO, F_ZERO, F_8_0, F_ZERO],
    &[F_ZERO, F_ZERO, F_ZERO, F_8_0, F_ZERO],
    &[F_ZERO, F_9_0, F_ZERO, F_8_0, F_ZERO],
    &[F_ZERO, F_ZERO, F_ZERO, F_8_0, F_8_0],
    &[F_ZERO, F_9_0, F_ZERO, F_8_0, F_8_0],
];

const T600X_GLOBAL_TAB: &[u8] = &[
    0, 1, 2, 1, 1, 90, 75, 1, 1, 1, 2, 90, 75, 1, 1, 1, 1, 90, 75, 1, 1,
];
const T602X_GLOBAL_TAB: &[u8] = &[
    0, 2, 2, 1, 1, 90, 75, 1, 1, 1, 2, 90, 75, 1, 1, 1, 2, 90, 75, 1, 1, 1, 1, 90, 75, 1, 1,
];

const SOC_T8103: G13G14SocConfig = G13G14SocConfig {
    chip_id: 0x8103,
    gpu_core_id: GPU_CORE_G13G,
    is_g14: false,
    is_g14x: false,
    base_clock_hz: 24_000_000,
    num_dies: 1,
    max_num_clusters: 1,
    max_num_cores: 8,
    max_num_frags: 8,
    preempt1_size: 0x540,
    preempt2_size: 0x280,
    preempt3_size: 0x20,
    compute_preempt1_size: 0x7f80,
    tiling_control: 0xa041,
    da_unk_87c: -220,
    da_unk_8cc: 9880,
    da_unk_e24: 112,
    db_unk_454: 1,
    db_unk_4e0: 0,
    db_unk_534: 0,
    db_unk_b30: 0,
    shared1_tab: &[
        -1, 0x7282, 0x50ea, 0x370a, 0x25be, 0x1c1f, 0x16fb, -1, -1, -1, -1, -1, -1, -1, -1, -1,
    ],
    shared1_a4: 0xffff,
    shared2_tab: &[0x800, 0x1555, -1, -1, -1, -1, -1, -1, 0, 0],
    shared2_unk_508: 0x00c0_0007,
    shared2_curves: None,
    shared3_unk: 0,
    shared3_tab: &[],
    idle_off_standby_timer_default: 0,
    unk_hws2_4: None,
    unk_hws2_24: 0,
    global_unk_54: 0xffff,
    sram_k: F_SRAM_K,
    unk_coef_a: &[],
    unk_coef_b: &[],
    global_tab: None,
    fast_sensor_mask: [0x12, 0],
    fast_sensor_mask_alt: [0x12, 0],
    io_mappings: &T8103_IOMAPS,
    sram_base: None,
    sram_size: None,
    default_max_power_mw: 10_200,
};

const SOC_T6002: G13G14SocConfig = G13G14SocConfig {
    chip_id: 0x6002,
    gpu_core_id: GPU_CORE_G13C,
    is_g14: false,
    is_g14x: false,
    base_clock_hz: 24_000_000,
    num_dies: 2,
    max_num_clusters: 8,
    max_num_cores: 8,
    max_num_frags: 8,
    preempt1_size: 0x540,
    preempt2_size: 0x280,
    preempt3_size: 0x20,
    compute_preempt1_size: 0x3bd00,
    tiling_control: 0xa540,
    da_unk_87c: 900,
    da_unk_8cc: 11_000,
    da_unk_e24: 125,
    db_unk_454: 1,
    db_unk_4e0: 4,
    db_unk_534: 1,
    db_unk_b30: 0,
    shared1_tab: SHARED1_ALL_FFFF,
    shared1_a4: 0xffff,
    shared2_tab: &[-1, -1, -1, -1, 0x2aa, 0xaaa, -1, -1, 0, 0],
    shared2_unk_508: 0x0cc0_0001,
    shared2_curves: None,
    shared3_unk: 0,
    shared3_tab: &[],
    idle_off_standby_timer_default: 0,
    unk_hws2_4: None,
    unk_hws2_24: 0,
    global_unk_54: 0xffff,
    sram_k: F_SRAM_K,
    unk_coef_a: T600X_COEF_A,
    unk_coef_b: T600X_COEF_B,
    global_tab: Some(T600X_GLOBAL_TAB),
    fast_sensor_mask: [0x8080_8080_8080_8080, 0],
    fast_sensor_mask_alt: [0x9090_9090_9090_9090, 0],
    io_mappings: &T6002_IOMAPS,
    sram_base: None,
    sram_size: None,
    default_max_power_mw: 96_000,
};

const SOC_T6001: G13G14SocConfig = G13G14SocConfig {
    chip_id: 0x6001,
    gpu_core_id: GPU_CORE_G13C,
    num_dies: 1,
    max_num_clusters: 4,
    fast_sensor_mask: [0x8080_8080, 0],
    fast_sensor_mask_alt: [0x9090_9090, 0],
    io_mappings: &T6001_IOMAPS,
    default_max_power_mw: 48_000,
    ..SOC_T6002
};

const SOC_T6000: G13G14SocConfig = G13G14SocConfig {
    chip_id: 0x6000,
    gpu_core_id: GPU_CORE_G13S,
    max_num_clusters: 2,
    fast_sensor_mask: [0x8080, 0],
    fast_sensor_mask_alt: [0x9090, 0],
    io_mappings: &T6000_IOMAPS,
    default_max_power_mw: 23_000,
    ..SOC_T6001
};

const SOC_T8112: G13G14SocConfig = G13G14SocConfig {
    chip_id: 0x8112,
    gpu_core_id: GPU_CORE_G14G,
    is_g14: true,
    is_g14x: false,
    base_clock_hz: 24_000_000,
    num_dies: 1,
    max_num_clusters: 1,
    max_num_cores: 10,
    max_num_frags: 10,
    preempt1_size: 0x540,
    preempt2_size: 0x280,
    preempt3_size: 0x20,
    compute_preempt1_size: 0x10000,
    tiling_control: 0xa041,
    da_unk_87c: 900,
    da_unk_8cc: 11_000,
    da_unk_e24: 125,
    db_unk_454: 1,
    db_unk_4e0: 4,
    db_unk_534: 0,
    db_unk_b30: 1,
    shared1_tab: SHARED1_ALL_FFFF,
    shared1_a4: 0,
    shared2_tab: &[-1, -1, -1, -1, -1, -1, -1, -1, 0xaa5aa, 0],
    shared2_unk_508: 0x00c0_0000,
    shared2_curves: Some(G14CurvesConfig {
        t1_coef: 7200,
        t2: &[
            0xf07, 0x4c0, 0x6c0, 0x8c0, 0xac0, 0xc40, 0xdc0, 0xec0, 0xf80,
        ],
        t3_coefs: &[0, 20, 28, 36, 44, 50, 56, 60, 63],
        t3_scales: &[9, 3209, 10_400],
    }),
    shared3_unk: 5,
    shared3_tab: &[
        10_700, 10_700, 10_700, 10_700, 10_700, 6_000, 1_000, 1_000, 1_000, 10_700, 10_700, 10_700,
        10_700, 10_700, 10_700, 10_700,
    ],
    idle_off_standby_timer_default: 0,
    unk_hws2_4: None,
    unk_hws2_24: 0,
    global_unk_54: 0xffff,
    sram_k: F_SRAM_K,
    unk_coef_a: T8112_COEF_AB,
    unk_coef_b: T8112_COEF_AB,
    global_tab: None,
    fast_sensor_mask: [0x6800, 0],
    fast_sensor_mask_alt: [0x6800, 0],
    io_mappings: &T8112_IOMAPS,
    sram_base: None,
    sram_size: None,
    default_max_power_mw: 14_000,
};

const SOC_T6022: G13G14SocConfig = G13G14SocConfig {
    chip_id: 0x6022,
    gpu_core_id: GPU_CORE_G14D,
    is_g14: true,
    is_g14x: true,
    base_clock_hz: 24_000_000,
    num_dies: 2,
    max_num_clusters: 8,
    max_num_cores: 10,
    max_num_frags: 10,
    preempt1_size: 0x540,
    preempt2_size: 0x280,
    preempt3_size: 0x40,
    compute_preempt1_size: 0x25980 * 2,
    tiling_control: 0x180340,
    da_unk_87c: 500,
    da_unk_8cc: 11_000,
    da_unk_e24: 125,
    db_unk_454: 1,
    db_unk_4e0: 4,
    db_unk_534: 0,
    db_unk_b30: 0,
    shared1_tab: SHARED1_ALL_FFFF,
    shared1_a4: 0,
    shared2_tab: &[0x800, 0x1555, -1, -1, -1, -1, -1, -1, 0xaaaaa, 0],
    shared2_unk_508: 0x00c0_0007,
    shared2_curves: Some(G14CurvesConfig {
        t1_coef: 11_000,
        t2: &[
            0xf07, 0x4c0, 0x680, 0x8c0, 0xa80, 0xc40, 0xd80, 0xec0, 0xf40,
        ],
        t3_coefs: &[0, 20, 27, 36, 43, 50, 55, 60, 62],
        t3_scales: &[9, 3209, 10_400],
    }),
    shared3_unk: 8,
    shared3_tab: &[
        125, 125, 125, 125, 125, 125, 125, 125, 7500, 125, 125, 125, 125, 125, 125, 125,
    ],
    idle_off_standby_timer_default: 700,
    unk_hws2_4: Some(HWS2_4_T6022),
    unk_hws2_24: 6,
    global_unk_54: 4000,
    sram_k: F_SRAM_K,
    unk_coef_a: T602X_COEF_A,
    unk_coef_b: T602X_COEF_B,
    global_tab: Some(T602X_GLOBAL_TAB),
    fast_sensor_mask: [0x0400_0500_0c00_0d00, 0x0d00_0c00_0500_0400],
    fast_sensor_mask_alt: [0x1400_1500_1d00_1d00, 0x1d00_1c00_1500_1400],
    io_mappings: &T6022_IOMAPS,
    sram_base: Some(0x4_04d6_0000),
    sram_size: Some(0x2_0000),
    default_max_power_mw: 116_000,
};

const SOC_T6021: G13G14SocConfig = G13G14SocConfig {
    chip_id: 0x6021,
    gpu_core_id: GPU_CORE_G14C,
    num_dies: 1,
    max_num_clusters: 4,
    compute_preempt1_size: 0x25980,
    unk_hws2_4: Some(HWS2_4_T6021),
    fast_sensor_mask: [0x0400_0500_0c00_0d00, 0],
    fast_sensor_mask_alt: [0x1400_1500_1d00_1d00, 0],
    io_mappings: &T6021_IOMAPS,
    default_max_power_mw: 58_000,
    ..SOC_T6022
};

const SOC_T6020: G13G14SocConfig = G13G14SocConfig {
    chip_id: 0x6020,
    gpu_core_id: GPU_CORE_G14S,
    db_unk_454: 0,
    max_num_clusters: 2,
    fast_sensor_mask: [0x0c00_0d00, 0],
    fast_sensor_mask_alt: [0x1d00_1d00, 0],
    io_mappings: &T6020_IOMAPS,
    default_max_power_mw: 28_000,
    ..SOC_T6021
};

/// Look up the static `13.5.0` SoC configuration for a supported M1/M2 chip ID.
pub(crate) fn soc_config_for_chip(chip_id: u32) -> Option<&'static G13G14SocConfig> {
    match chip_id {
        0x8103 => Some(&SOC_T8103),
        0x6000 => Some(&SOC_T6000),
        0x6001 => Some(&SOC_T6001),
        0x6002 => Some(&SOC_T6002),
        0x8112 => Some(&SOC_T8112),
        0x6020 => Some(&SOC_T6020),
        0x6021 => Some(&SOC_T6021),
        0x6022 => Some(&SOC_T6022),
        _ => None,
    }
}

// ============================================================================
// Exact `13.5.0` `#[repr(C)]` cursor writer (align-aware for `u16`/`u32`,
// unaligned for `U64`/`U32`/`GpuPointer`/`Pad`).
// ============================================================================

struct WireCursor<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> WireCursor<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn pos(&self) -> usize {
        self.pos
    }

    #[inline]
    fn align(&mut self, a: usize) -> Result<(), WireError> {
        let next = (self.pos + a - 1) & !(a - 1);
        if next > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..next].fill(0);
        self.pos = next;
        Ok(())
    }

    #[inline]
    fn pad(&mut self, n: usize) -> Result<(), WireError> {
        let next = self.pos.checked_add(n).ok_or(WireError::InvalidSize)?;
        if next > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..next].fill(0);
        self.pos = next;
        Ok(())
    }

    #[inline]
    fn u8(&mut self, v: u8) -> Result<(), WireError> {
        if self.pos + 1 > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos] = v;
        self.pos += 1;
        Ok(())
    }

    #[inline]
    fn u16(&mut self, v: u16) -> Result<(), WireError> {
        self.align(2)?;
        if self.pos + 2 > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..self.pos + 2].copy_from_slice(&v.to_le_bytes());
        self.pos += 2;
        Ok(())
    }

    #[inline]
    fn u32(&mut self, v: u32) -> Result<(), WireError> {
        self.align(4)?;
        if self.pos + 4 > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..self.pos + 4].copy_from_slice(&v.to_le_bytes());
        self.pos += 4;
        Ok(())
    }

    #[inline]
    fn i32(&mut self, v: i32) -> Result<(), WireError> {
        self.u32(v as u32)
    }

    /// Write an unaligned (`align == 1`) 32-bit word (`U32`).
    #[inline]
    fn u32_packed(&mut self, v: u32) -> Result<(), WireError> {
        if self.pos + 4 > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..self.pos + 4].copy_from_slice(&v.to_le_bytes());
        self.pos += 4;
        Ok(())
    }

    /// Write an unaligned (`align == 1`) 64-bit word (`U64` / `GpuPointer` / `GpuWeakPointer`).
    #[inline]
    fn u64_packed(&mut self, v: u64) -> Result<(), WireError> {
        if self.pos + 8 > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..self.pos + 8].copy_from_slice(&v.to_le_bytes());
        self.pos += 8;
        Ok(())
    }

    #[inline]
    fn finish(mut self, struct_align: usize) -> Result<usize, WireError> {
        self.align(struct_align)?;
        Ok(self.pos)
    }
}

// ============================================================================
// Shared `13.5.0` microsequence sub-encoders
// ============================================================================

/// Sub-generation selector passed internally across `CODEC_G13`, `CODEC_G14G`, `CODEC_G14X`.
#[derive(Copy, Clone, Eq, PartialEq)]
enum G13Variant {
    G13,
    G14G,
    G14X,
}

impl G13Variant {
    #[inline]
    const fn is_g14(self) -> bool {
        !matches!(self, Self::G13)
    }

    #[inline]
    const fn is_g14x(self) -> bool {
        matches!(self, Self::G14X)
    }
}

const NOTIFIER_UNK_BUF_OFFSET: u64 = 0xa8;
const PIPE_VERTEX: u32 = 1 << 0;
const PIPE_FRAGMENT: u32 = 1 << 8;
const PIPE_COMPUTE: u32 = 1 << 15;

const OP_WAIT_FOR_IDLE: u32 = 0x01;
const OP_WAIT_FOR_IDLE2: u32 = 0x02;
const OP_RETIRE_STAMP: u32 = 0x4000_0018;
const OP_START_VERTEX: u32 = 0x22;
const OP_FINALIZE_VERTEX: u32 = 0x23;
const OP_START_FRAGMENT: u32 = 0x24;
const OP_FINALIZE_FRAGMENT: u32 = 0x25;
const OP_START_COMPUTE: u32 = 0x29;
const OP_FINALIZE_COMPUTE: u32 = 0x2a;

const F32_1E_NEG20_BITS: u32 = 0x1e3c_e508; // 1e-20f

/// Encode `13.5.0` `QueueInfo` (`0xb8` B on `G13`/`G14G`) via [`QueueRecordG13`].
fn encode_queue_info_g13(p: &MicroseqQueueParams, out: &mut [u8]) -> Result<usize, WireError> {
    let priority = QueuePriority::from_raw(p.priority.min(3)).unwrap_or(QueuePriority::Background);
    let rec = QueueRecordG13::new_with_private(
        QueueParameters {
            pointers_va: p.pointers_va,
            ring_va: p.ring_va,
            job_list_va: p.jobs_va,
            context_va: p.context_va,
            uuid: p.uuid,
            priority,
            aux_flags: 0,
        },
        p.private_va,
    );
    let src = rec.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

/// Encode `13.5.0` `QueueInfo` (`0xb0` B on `G14X`) via [`QueueRecordG14X`].
fn encode_queue_info_g14x(p: &MicroseqQueueParams, out: &mut [u8]) -> Result<usize, WireError> {
    let priority = QueuePriority::from_raw(p.priority.min(3)).unwrap_or(QueuePriority::Background);
    let rec = QueueRecordG14X::new_with_private(
        QueueParameters {
            pointers_va: p.pointers_va,
            ring_va: p.ring_va,
            job_list_va: p.jobs_va,
            context_va: p.context_va,
            uuid: p.uuid,
            priority,
            aux_flags: 0,
        },
        p.private_va,
    );
    let src = rec.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

/// Encode `13.5.0` `RingState` (`0x70` B) via [`QueuePointersG13`].
fn encode_ring_state_g13(capacity: u32, wptr: u32, out: &mut [u8]) -> Result<usize, WireError> {
    let ptrs = QueuePointersG13::with_capacity_and_write(capacity, wptr);
    let src = ptrs.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

/// Encode `13.5.0` `GpuContextData` (`0x40` B) via [`QueueContextG13`].
fn encode_context_g13(out: &mut [u8]) -> Result<usize, WireError> {
    let ctx = QueueContextG13::default();
    let src = ctx.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

/// Encode `13.5.0` `Notifier` (`0xb0` B, `state.unk_buf = [0xff; 8]` at `+0xa8`).
fn encode_notifier_g13(
    threshold_va: u64,
    generation: u32,
    cur_count: u32,
    asid: u32,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let mut w = WireCursor::new(out);
    w.u64_packed(threshold_va)?; // threshold (+0x00)
    w.u32(generation)?; // generation (+0x08)
    w.u32(cur_count)?; // cur_count (+0x0c)
    w.u32(0x50)?; // unk_10 (+0x10)
    // NotifierState (+0x14):
    w.u32(0)?; // unk_14 (+0x14)
    w.u64_packed(0)?; // unk_18 (+0x18)
    w.u32(0)?; // unk_20 (+0x20)
    w.u32(asid)?; // vm_slot (+0x24)
    w.u32(0)?; // has_vtx (+0x28)
    w.pad(32)?; // pstamp_vtx (+0x2c)
    w.u32(0)?; // has_frag (+0x4c)
    w.pad(32)?; // pstamp_frag (+0x50)
    w.u32(0)?; // has_comp (+0x70)
    w.pad(32)?; // pstamp_comp (+0x74)
    w.u32(0)?; // in_list (+0x94)
    w.pad(16)?; // list_head (+0x98)
    // unk_buf (+0xa8, 8 bytes initialized to 0xff)
    for _ in 0..8 {
        w.u8(0xff)?;
    }
    w.finish(4)
}

/// Encode `13.5.0` `RunWorkQueueMsg` (`PipeMsgG13`: `0x30` B).
fn encode_outer_slot_g13(p: &MicroseqOuterSlotParams, out: &mut [u8]) -> Result<usize, WireError> {
    let pipe_type: u32 = match p.stage {
        Stage::Tiling => 0,
        Stage::Fragment => 1,
        Stage::Compute => 2,
    };
    let msg = PipeMsgG13::new(pipe_type, p.queue_va, u32::from(p.head), p.event_slot, p.is_first);
    let src = msg.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

/// Encode `13.5.0` `RunWorkQueueMsg` (`PipeMsgG14`: `0x40` B).
fn encode_outer_slot_g14(p: &MicroseqOuterSlotParams, out: &mut [u8]) -> Result<usize, WireError> {
    let pipe_type: u32 = match p.stage {
        Stage::Tiling => 0,
        Stage::Fragment => 1,
        Stage::Compute => 2,
    };
    let msg = PipeMsgG14::new(pipe_type, p.queue_va, u32::from(p.head), p.event_slot, p.is_first);
    let src = msg.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

/// Encode `13.5.0` `Barrier` (`0x40` B, `CommandType::Barrier = 4`).
fn encode_barrier_g13(p: &MicroseqBarrierParams, out: &mut [u8]) -> Result<usize, WireError> {
    let mut w = WireCursor::new(out);
    w.u32(4)?; // CommandType::Barrier
    w.u64_packed(p.wait_stamp_va)?; // wait_stamp
    w.u32(p.wait_value)?; // wait_value
    w.u32(p.wait_event_slot)?; // wait_slot
    w.u32(p.stamp_self)?; // stamp_self
    w.u32(p.uuid)?; // uuid
    w.u32(u32::from(p.external))?; // external_barrier
    w.u32(p.internal_barrier_type)?; // internal_barrier_type
    w.pad(0x1c)?; // padding
    w.finish(4)
}

/// Encode `13.5.0` `InitBuffer` (`0x20` B, `CommandType::InitBuffer = 6`).
fn encode_init_bm_g13(p: &MicroseqInitBmParams, out: &mut [u8]) -> Result<usize, WireError> {
    let mut w = WireCursor::new(out);
    w.u32(6)?; // CommandType::InitBuffer
    w.u32(p.asid)?; // vm_slot
    w.u32(p.pb_slot)?; // buffer_slot
    w.u32(0)?; // unk_c
    w.u32(p.block_count)?; // block_count
    w.u64_packed(p.manager_va)?; // buffer
    w.u32(p.stamp_value)?; // stamp_value
    w.finish(4)
}

/// Write a `13.5.0` `Attachments` array (`16 * 16 B + 4 B count = 0x104` B).
fn write_attachments(w: &mut WireCursor<'_>, atts: &[MicroseqAttachment]) -> Result<(), WireError> {
    let count = atts.len().min(MICROSEQ_MAX_ATTACHMENTS);
    for att in atts.iter().take(count) {
        w.u64_packed(att.pointer)?;
        w.u32(att.size)?;
        w.u16(att.order)?;
        w.u16(att.flags)?;
    }
    for _ in count..MICROSEQ_MAX_ATTACHMENTS {
        w.pad(16)?;
    }
    w.u32(count as u32)?;
    Ok(())
}

/// Write a `13.5.0` `RegisterArray` (`128 * 12 B + 0x100 pad + addr + count + len + unk_pad = 0x710` B).
fn write_register_array(
    w: &mut WireCursor<'_>,
    self_va: u64,
    regs: &[(u32, u64)],
) -> Result<(), WireError> {
    w.align(4)?;
    if regs.len() > 128 {
        return Err(WireError::Invalid);
    }
    for &(reg, val) in regs {
        w.u32(reg)?;
        w.u64_packed(val)?;
    }
    w.pad((128 - regs.len()) * 12)?;
    w.pad(0x100)?;
    w.u64_packed(self_va)?;
    w.u16(regs.len() as u16)?;
    w.u16((regs.len() * 12) as u16)?;
    w.u32(0)?;
    Ok(())
}

fn write_encoder_params(
    w: &mut WireCursor<'_>,
    sampler_heap: u64,
    sampler_count: u32,
) -> Result<(), WireError> {
    w.u32(0)?; // unk_8
    w.u32(0)?; // sync_grow
    w.u32(0)?; // unk_10
    w.u32(0)?; // encoder_id
    w.u32(0)?; // unk_18
    w.u32(0xffff_ffff)?; // unk_mask
    w.u64_packed(sampler_heap)?; // sampler_array
    w.u32(sampler_count)?; // sampler_count
    w.u32(sampler_count + 1)?; // sampler_max
    Ok(())
}

#[expect(clippy::too_many_arguments)]
fn write_job_meta(
    w: &mut WireCursor<'_>,
    driver_stamp_va: u64,
    fw_stamp_va: u64,
    stamp_value: u32,
    event_slot: u32,
    uuid: u32,
    event_seq: u32,
) -> Result<(), WireError> {
    w.u16(0)?; // unk_0
    w.u8(0)?; // unk_2
    w.u8(0)?; // no_preemption
    w.u64_packed(driver_stamp_va)?; // stamp
    w.u64_packed(fw_stamp_va)?; // fw_stamp
    w.u32(stamp_value)?; // stamp_value
    w.u32(event_slot)?; // stamp_slot
    w.u32(0)?; // evctl_index
    w.u32(0)?; // flush_stamps
    w.u32(uuid)?; // uuid
    w.u32(event_seq)?; // event_seq
    Ok(())
}

// ============================================================================
// Compute work + microsequence encoders (`13.5.0`)
// ============================================================================

/// Precomputed internal field offsets inside `13.5.0` `RunCompute`.
struct ComputeWorkOffsets {
    unk_pointee: u64,
    job_params1_or_regs: u64,
    job_params2: u64,
    unk_flag: u64,
}

fn compute_work_offsets(var: G13Variant) -> ComputeWorkOffsets {
    // tag(4@0) + counter(8@4) + unk_4(4@12) + vm_slot(4@16) + notifier(8@20) + unk_pointee(4@28=0x1c)
    let unk_pointee = 0x1c;
    if var.is_g14x() {
        // registers(0x710@0x20) + pad1(0x20@0x730) + microseq(8@0x750) + ms_size(4@0x758)
        // -> job_params2 @ 0x75c (size 0x5c -> 0x7b8)
        // -> encoder_params(0x28@0x7b8 -> 0x7e0)
        // -> meta(0x2c@0x7e0 -> 0x80c)
        // -> command_time(8@0x80c) + ts(16@0x814) + user_ts(16@0x824)
        // -> client_seq(1@0x834) + pad3(3@0x835) + unk_2d4(4@0x838) + unk_2d8(1@0x83c)
        // -> ctx_store_req(8@0x83d) + ctx_store_compl(8@0x845) + unk_2e9(0x14@0x84d)
        // -> unk_flag(4@0x861, packed U32)
        ComputeWorkOffsets {
            unk_pointee,
            job_params1_or_regs: 0x20,
            job_params2: 0x75c,
            unk_flag: 0x861,
        }
    } else {
        // pad0(0x50@0x20) + job_params1(0x160@0x70) + pad1(0x20@0x1d0) + microseq(8@0x1f0) + ms_size(4@0x1f8)
        // -> job_params2 @ 0x1fc (size 0x5c -> 0x258)
        // -> encoder_params(0x28@0x258 -> 0x280)
        // -> meta(0x2c@0x280 -> 0x2ac)
        // -> command_time(8@0x2ac) + ts(16@0x2b4) + user_ts(16@0x2c4)
        // -> client_seq(1@0x2d4) + pad3(3@0x2d5) + unk_2d4(4@0x2d8) + unk_2d8(1@0x2dc)
        // -> ctx_store_req(8@0x2dd) + ctx_store_compl(8@0x2e5) + unk_2e9(0x14@0x2ed)
        // -> unk_flag(4@0x301, packed U32)
        ComputeWorkOffsets {
            unk_pointee,
            job_params1_or_regs: 0x70,
            job_params2: 0x1fc,
            unk_flag: 0x301,
        }
    }
}

fn encode_compute_work_v(
    var: G13Variant,
    p: &MicroseqComputeParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let preempt2_off: u64 = if var.is_g14x() { 0x4b300 } else { 0x3bd00 };
    let preempt3_off = preempt2_off + 8;
    let preempt4_off = preempt3_off + 8;
    let preempt5_off = preempt4_off + 8;
    let ms_len = compute_microseq_len(var);

    let mut w = WireCursor::new(out);
    w.u32(3)?; // CommandType::RunCompute
    w.u64_packed(p.counter)?; // counter (V >= V13_0B4)
    w.u32(0)?; // unk_4
    w.u32(p.asid)?; // vm_slot
    w.u64_packed(p.notifier_va)?; // notifier
    w.u32(0)?; // unk_pointee (+0x1c)

    if var.is_g14x() {
        let regs_va = p.work_va + w.pos() as u64;
        let regs: [(u32, u64); 12] = [
            (0x1a510, p.save_area_va),
            (0x1a420, p.cmd.cdm_ctrl_stream_base),
            (0x1a4d0, p.save_area_va + preempt2_off),
            (0x1a4d8, p.save_area_va + preempt3_off),
            (0x1a4e0, p.save_area_va + preempt4_off),
            (0x1a4e8, p.save_area_va + preempt5_off),
            (0x10071, p.usc_exec_base),
            (0x11841, u64::from(p.cmd.helper.binary)),
            (0x11849, p.cmd.helper.data),
            (0x11f81, u64::from(p.cmd.helper.cfg)),
            (0x1a440, 0x24201),
            (0x12091, 0),
        ];
        write_register_array(&mut w, regs_va, &regs)?;
    } else {
        w.pad(0x50)?; // __pad0
        // JobParameters1 (0x160 B):
        w.u64_packed(p.save_area_va)?; // preempt_buf1
        w.u64_packed(p.cmd.cdm_ctrl_stream_base)?; // cdm_ctrl_stream_base
        w.u64_packed(p.save_area_va + preempt2_off)?; // preempt_buf2
        w.u64_packed(p.save_area_va + preempt3_off)?; // preempt_buf3
        w.u64_packed(p.save_area_va + preempt4_off)?; // preempt_buf4
        w.u64_packed(p.save_area_va + preempt5_off)?; // preempt_buf5
        w.u64_packed(p.usc_exec_base)?; // usc_exec_base_cp
        w.u64_packed(0x8c60)?; // unk_38
        w.u32(p.cmd.helper.binary)?; // helper_program
        w.u32(0)?; // unk_44
        w.u64_packed(p.cmd.helper.data)?; // helper_arg
        w.u32(p.cmd.helper.cfg)?; // helper_cfg
        w.u32(0)?; // unk_54
        w.u32(1)?; // unk_58
        w.u32(0)?; // unk_5c
        w.u32(0)?; // iogpu_unk_40
        w.pad(0xfc)?; // __pad
    }

    w.pad(0x20)?; // __pad1
    w.u64_packed(p.microseq_va)?; // microsequence
    w.u32(ms_len as u32)?; // microsequence_size

    // JobParameters2 (V >= V13_0B4):
    w.u32(0)?; // unk_0_0
    w.pad(0x24)?; // unk_0
    w.u64_packed(p.save_area_va)?; // preempt_buf1
    w.u64_packed(p.cmd.cdm_ctrl_stream_end)?; // cdm_ctrl_stream_end
    w.pad(0x20)?; // unk_34
    w.u32(if var.is_g14x() { 0x24201 } else { 0 })?; // unk_g14x
    w.u32(0)?; // unk_58

    write_encoder_params(&mut w, p.cmd.sampler_heap, u32::from(p.cmd.sampler_count))?;
    write_job_meta(
        &mut w,
        p.driver_stamp_va,
        p.fw_stamp_va,
        p.stamp_value,
        p.event_slot,
        p.uuid,
        p.ordinal,
    )?;

    w.u64_packed(0)?; // command_time
    w.u64_packed(p.ts_start_va)?; // timestamp_pointers.start_addr
    w.u64_packed(p.ts_end_va)?; // timestamp_pointers.end_addr
    w.u64_packed(p.user_ts_start_va)?; // user_timestamp_pointers.start_addr
    w.u64_packed(p.user_ts_end_va)?; // user_timestamp_pointers.end_addr
    w.u8((p.ordinal & 0xff) as u8)?; // client_sequence
    w.pad(3)?; // pad_2d1
    w.u32(0)?; // unk_2d4
    w.u8(0)?; // unk_2d8
    w.u64_packed(0)?; // context_store_req
    w.u64_packed(0)?; // context_store_compl
    w.pad(0x14)?; // unk_2e9
    w.u32_packed(0)?; // unk_flag
    w.pad(0x10)?; // unk_pad
    w.finish(4)
}

fn compute_microseq_len(var: G13Variant) -> usize {
    // StartCompute + WaitForIdle(4) + FinalizeCompute + RetireStamp(4)
    let start_len = if var.is_g14x() { 0x178 } else { 0x170 };
    let fin_len = 0x84;
    start_len + 4 + fin_len + 4
}

fn encode_compute_microseq_v(
    var: G13Variant,
    p: &MicroseqComputeParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let offs = compute_work_offsets(var);
    let mut w = WireCursor::new(out);

    // 1. StartCompute
    w.u32(OP_START_COMPUTE)?;
    w.u64_packed(p.work_va + offs.unk_pointee)?; // unk_pointer
    if var.is_g14x() {
        w.u64_packed(0)?; // job_params1: None
        w.u64_packed(p.work_va + offs.job_params1_or_regs)?; // registers
    } else {
        w.u64_packed(p.work_va + offs.job_params1_or_regs)?; // job_params1: Some
    }
    w.u64_packed(p.stats_va)?; // stats
    w.u64_packed(p.queue_va)?; // work_queue
    w.u32(p.asid)?; // vm_slot
    w.u32(1)?; // unk_28
    w.u32(p.event_generation)?; // event_generation
    w.u64_packed(u64::from(p.ordinal))?; // event_seq
    w.u32(0)?; // unk_38
    w.u64_packed(p.work_va + offs.job_params2)?; // job_params2
    w.u32(0)?; // unk_44
    w.u32(p.uuid)?; // uuid
    write_attachments(&mut w, p.attachments)?;
    w.u32(0)?; // padding
    w.u64_packed(p.work_va + offs.unk_flag)?; // unk_flag
    w.u64_packed(p.counter)?; // counter
    w.u64_packed(p.notifier_va + NOTIFIER_UNK_BUF_OFFSET)?; // notifier_buf
    w.align(4)?;

    // 2. WaitForIdle / WaitForIdle2
    if var.is_g14x() {
        w.u32(OP_WAIT_FOR_IDLE2)?;
    } else {
        w.u32(OP_WAIT_FOR_IDLE | (PIPE_COMPUTE << 8))?;
    }

    // 3. FinalizeCompute
    let restart_off = -(w.pos() as i32);
    w.u32(OP_FINALIZE_COMPUTE)?;
    w.u64_packed(p.stats_va)?; // stats
    w.u64_packed(p.queue_va)?; // work_queue
    w.u32(p.asid)?; // vm_slot
    w.u64_packed(p.work_va + offs.job_params2)?; // job_params2
    w.u32(0)?; // unk_24
    w.u32(p.uuid)?; // uuid
    w.u64_packed(p.fw_stamp_va)?; // fw_stamp
    w.u32(p.stamp_value)?; // stamp_value
    w.u32(0)?; // unk_38
    w.u32(0)?; // unk_3c
    w.u32(0)?; // unk_40
    w.u32(0)?; // unk_44
    w.u32(0)?; // unk_48
    w.u32(0)?; // unk_4c
    w.u32(0)?; // unk_50
    w.u32(0)?; // unk_54
    w.u32(0)?; // unk_58
    w.i32(restart_off)?; // restart_branch_offset
    w.u32(u32::from(!p.attachments.is_empty()))?; // has_attachments
    w.pad(0x0d)?; // unk_64
    w.u64_packed(p.work_va + offs.unk_flag)?; // unk_flag
    w.pad(0x07)?; // unk_79
    w.align(4)?;

    // 4. RetireStamp
    w.u32(OP_RETIRE_STAMP)?;
    w.finish(4)
}

// ============================================================================
// Tiling (Vertex) work + microsequence encoders (`13.5.0`)
// ============================================================================

struct VertexWorkOffsets {
    job_params1_or_regs: u64,
    tiling_params: u64,
    unk_pointee: u64,
    unk_buf_0: u64,
}

fn vertex_work_offsets(var: G13Variant) -> VertexWorkOffsets {
    // Common header:
    // tag(4@0) + counter(8@4) + vm_slot(4@12) + unk_8(4@16) + notifier(8@20)
    // + buffer_slot(4@28) + unk_1c(4@32) + buffer(8@36) + scene(8@44)
    // + unk_buffer_buf(8@52) + unk_34(4@60) -> 0x40
    if var.is_g14x() {
        // registers(0x710@0x40 -> 0x750)
        // + tpc(8@0x750) + tpc_size(8@0x758) + microseq(8@0x760) + ms_size(4@0x768)
        // + frag_slot(4@0x76c) + frag_val(4@0x770) + unk_pointee(4@0x774) + unk_pad(4@0x778)
        // + job_params2(0xa8@0x77c -> 0x824)
        // + encoder_params(0x28@0x824 -> 0x84c)
        // + 5*u32(0x14@0x84c -> 0x860)
        // + meta(0x2c@0x860 -> 0x88c)
        // + unk_after_meta(4@0x88c)
        // -> unk_buf_0 @ 0x890
        VertexWorkOffsets {
            job_params1_or_regs: 0x40,
            tiling_params: 0,
            unk_pointee: 0x774,
            unk_buf_0: 0x890,
        }
    } else {
        // job_params1(0x384@0x40 -> 0x3c4) + tiling_params(0xa0@0x3c4 -> 0x464)
        // + tpc(8@0x464) + tpc_size(8@0x46c) + microseq(8@0x474) + ms_size(4@0x47c)
        // + frag_slot(4@0x480) + frag_val(4@0x484) + unk_pointee(4@0x488) + unk_pad(4@0x48c)
        // + job_params2(0xa8@0x490 -> 0x538)
        // + encoder_params(0x28@0x538 -> 0x560)
        // + 5*u32(0x14@0x560 -> 0x574)
        // + meta(0x2c@0x574 -> 0x5a0)
        // + unk_after_meta(4@0x5a0)
        // -> unk_buf_0 @ 0x5a4
        VertexWorkOffsets {
            job_params1_or_regs: 0x40,
            tiling_params: 0x3c4,
            unk_pointee: 0x488,
            unk_buf_0: 0x5a4,
        }
    }
}

fn vertex_microseq_len(var: G13Variant) -> usize {
    let start_len = if var.is_g14x() { 0x198 } else { 0x190 };
    let fin_len = 0x88;
    start_len + 4 + fin_len + 4
}

fn encode_tiling_work_v(
    var: G13Variant,
    p: &MicroseqRenderParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let geom = RenderGeometry::from_cmd(p.cmd, false, 9)?;
    let cmd = p.cmd;
    let ms_len = vertex_microseq_len(var);
    let rgn_size = geom.size1 as u32;
    let te_screen = geom.screen as u32;
    let te_mtile1 = geom.x_blocks as u32;
    let te_mtile2 = geom.y_blocks as u32;
    let tiles_per_mtile = geom.size2 as u32;
    let tpc_stride = geom.size3 as u32;
    let unk_24: u32 = 0x100 | if cmd.layers > 1 { 0x400 } else { 0 };
    let unk_28: u32 = if cmd.layers > 1 {
        0x8000 | u32::from(cmd.layers - 1)
    } else {
        0
    };
    let utile_config = geom.utile_config as u32;
    let tiling_control = p.tiling_control | 1; // single-cluster (no clustering)
    let tiling_control_2: u64 = if var.is_g14x() { 4 } else { 0 };
    let iogpu_unk54: u64 = 0x003a_0012_006b_0003;
    let iogpu_unk56: u64 = 1;
    let vtx_unk_f0: u64 = 0x1c;
    let vtx_unk_118: u64 = 0x1c;

    let mut w = WireCursor::new(out);
    w.u32(0)?; // CommandType::RunVertex
    w.u64_packed(p.ta_counter)?; // counter
    w.u32(p.asid)?; // vm_slot
    w.u32(0)?; // unk_8
    w.u64_packed(p.notifier_va)?; // notifier
    w.u32(p.pb_slot)?; // buffer_slot
    w.u32(0)?; // unk_1c
    w.u64_packed(p.manager_va)?; // buffer
    w.u64_packed(p.scene_va)?; // scene
    w.u64_packed(p.empty_buffer_va)?; // unk_buffer_buf
    w.u32(0)?; // unk_34

    if var.is_g14x() {
        let regs_va = p.ta_work_va + w.pos() as u64;
        let heapmeta_hi = p.heapmeta_va | 0x8000_0000_0000_0000;
        let preempt3_hi = p.deflake_3_va | 0x0004_0000_0000_0000;
        let regs: [(u32, u64); 51] = [
            (0x10141, 0x200),
            (0x1c039, p.tilemap_va),
            (0x1c9c8, p.tilemap_va),
            (0x1c041, 0),
            (0x1c9d0, 0),
            (0x1c0a1, p.tpc_va),
            (0x1c031, heapmeta_hi),
            (0x1c9c0, heapmeta_hi),
            (0x1c051, iogpu_unk54),
            (0x1c061, iogpu_unk56),
            (0x10149, u64::from(utile_config)),
            (0x10139, cmd.ppp_multisamplectl),
            (0x10111, p.deflake_1_va),
            (0x1c9b0, p.deflake_1_va),
            (0x10119, p.deflake_2_va),
            (0x1c9b8, p.deflake_2_va),
            (0x1c958, 1),
            (0x1c950, preempt3_hi),
            (0x1c930, 0),
            (0x1c880, cmd.vdm_ctrl_stream_base),
            (0x1c898, 0),
            (0x1c948, 0),
            (0x1c888, 0),
            (0x1c890, u64::from(tiling_control)),
            (0x1c918, tiling_control_2),
            (0x1c079, p.layermeta_va),
            (0x1c9d8, p.layermeta_va),
            (0x1c089, 0),
            (0x1c9e0, 0),
            (0x16c41, 0),
            (0x1ca40, 0),
            (0x1c9a8, vtx_unk_f0),
            (0x1c920, 0),
            (0x10151, 0),
            (0x1c199, 0),
            (0x1c1a1, 0),
            (0x1c1a9, 0),
            (0x1c1b1, 0),
            (0x1c1b9, 0),
            (0x10061, p.usc_exec_base),
            (0x11801, u64::from(cmd.vertex_helper.binary)),
            (0x11809, cmd.vertex_helper.data),
            (0x11f71, u64::from(cmd.vertex_helper.cfg)),
            (0x1c0b1, u64::from(rgn_size)),
            (0x1c850, u64::from(rgn_size)),
            (0x10131, 0),
            (0x10121, u64::from(cmd.ppp_ctrl)),
            (0x10129, geom.pixels),
            (0x101b9, u64::from(te_screen)),
            (0x1c069, u64::from(te_mtile1)),
            (0x1c071, u64::from(te_mtile2)),
        ];
        // Append remaining 6 registers (total 57).
        let mut all_regs = [(0u32, 0u64); 57];
        all_regs[..51].copy_from_slice(&regs);
        all_regs[51] = (0x1c081, u64::from(tiles_per_mtile));
        all_regs[52] = (0x1c0a9, u64::from(tpc_stride));
        all_regs[53] = (0x10171, u64::from(unk_24));
        all_regs[54] = (0x10169, u64::from(unk_28));
        all_regs[55] = (0x12099, vtx_unk_118);
        all_regs[56] = (0x1c9e8, u64::from(unk_28 & 0x4fff));
        write_register_array(&mut w, regs_va, &all_regs)?;
    } else {
        // vertex::raw::JobParameters1 (0x384 B on both G13 and G14G):
        w.u64_packed(0x200)?; // unk_0
        w.u32(F32_1E_NEG20_BITS)?; // unk_8
        w.u32(F32_1E_NEG20_BITS)?; // unk_c
        w.u64_packed(p.tilemap_va)?; // tvb_tilemap
        if !var.is_g14() {
            w.u64_packed(0)?; // tvb_cluster_tilemaps
        }
        w.u64_packed(p.tpc_va)?; // tpc
        w.u64_packed(p.heapmeta_va | 0x8000_0000_0000_0000)?; // tvb_heapmeta
        w.u64_packed(iogpu_unk54)?; // iogpu_unk_54
        w.u64_packed(iogpu_unk56)?; // iogpu_unk_56
        if !var.is_g14() {
            w.u64_packed(0)?; // tvb_cluster_meta1
        }
        w.u32(utile_config)?; // utile_config
        w.u32(0)?; // unk_4c
        w.u64_packed(cmd.ppp_multisamplectl)?; // ppp_multisamplectl
        w.u64_packed(p.layermeta_va)?; // tvb_layermeta
        if !var.is_g14() {
            w.u64_packed(0)?; // tvb_cluster_layermeta
            w.u32(p.core_mask as u32)?; // core_mask[0]
            w.u32((p.core_mask >> 32) as u32)?; // core_mask[1]
        }
        w.u64_packed(p.deflake_1_va)?; // preempt_buf1
        w.u64_packed(p.deflake_2_va)?; // preempt_buf2
        w.u64_packed(1)?; // unk_80
        w.u64_packed(p.deflake_3_va | 0x0004_0000_0000_0000)?; // preempt_buf3
        w.u64_packed(cmd.vdm_ctrl_stream_base)?; // vdm_ctrl_stream_base
        if !var.is_g14() {
            w.u64_packed(0)?; // tvb_cluster_meta2
            w.u64_packed(0)?; // tvb_cluster_meta3
            w.u32(tiling_control)?; // tiling_control
            w.u32(tiling_control_2 as u32)?; // unk_ac
        }
        w.pad(6 * 8)?; // unk_b0
        w.u64_packed(p.usc_exec_base)?; // usc_exec_base_ta
        if !var.is_g14() {
            w.u64_packed(0)?; // tvb_cluster_meta4
            w.u64_packed(vtx_unk_f0)?; // unk_f0
        }
        w.u64_packed(0x8c60)?; // unk_f8
        w.u32(cmd.vertex_helper.binary)?; // helper_program
        w.u32(0)?; // unk_104
        w.u64_packed(cmd.vertex_helper.data)?; // helper_arg
        w.u64_packed(0)?; // unk_110
        w.u32(vtx_unk_118 as u32)?; // unk_118
        if var.is_g14() {
            w.pad(8 * 9 + 0x268)?;
        } else {
            w.pad(0x268)?;
        }
        w.align(4)?;

        // TilingParameters (0xa0 B):
        w.u32(rgn_size)?; // rgn_size
        w.u32(0)?; // unk_4
        w.u32(cmd.ppp_ctrl)?; // ppp_ctrl
        w.u16((cmd.width_px - 1) as u16)?; // x_max
        w.u16((cmd.height_px - 1) as u16)?; // y_max
        w.u32(te_screen)?; // te_screen
        w.u32(te_mtile1)?; // te_mtile1
        w.u32(te_mtile2)?; // te_mtile2
        w.u32(tiles_per_mtile)?; // tiles_per_mtile
        w.u32(tpc_stride)?; // tpc_stride
        w.u32(unk_24)?; // unk_24
        w.u32(unk_28)?; // unk_28
        w.u32(cmd.vertex_helper.cfg)?; // helper_cfg
        w.pad(0x70)?; // __pad
    }

    w.u64_packed(p.tpc_va)?; // tpc
    w.u64_packed(p.tpc_size)?; // tpc_size
    w.u64_packed(p.ta_microseq_va)?; // microsequence
    w.u32(ms_len as u32)?; // microsequence_size
    w.u32(p.fr_event_slot)?; // fragment_stamp_slot
    w.u32(p.fr_stamp)?; // fragment_stamp_value
    w.u32(0)?; // unk_pointee
    w.u32(0)?; // unk_pad

    // vertex::raw::JobParameters2 (0xa8 B):
    w.pad(16)?; // unk_480
    w.u64_packed(0)?; // unk_498
    w.u32(0)?; // unk_4a0
    w.u64_packed(p.deflake_1_va)?; // preempt_buf1
    w.u32(0)?; // unk_4ac
    w.u64_packed(0)?; // unk_4b0
    w.u32(0)?; // unk_4b8
    w.u64_packed(0)?; // unk_4bc
    w.pad(0x48)?; // unk_4c4_padding
    w.u32(0)?; // unk_50c
    w.u64_packed(0)?; // unk_510
    w.u64_packed(0)?; // unk_518
    w.u64_packed(0)?; // unk_520

    write_encoder_params(&mut w, cmd.sampler_heap, u32::from(cmd.sampler_count))?;
    w.u32(0)?; // unk_55c
    w.u32(0)?; // unk_560
    w.u32(0)?; // sync_grow
    w.u32(0)?; // unk_568
    let vtx_scratch =
        (cmd.flags & uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_VERTEX_SCRATCH as u32) != 0;
    w.u32(u32::from(vtx_scratch))?; // uses_scratch

    write_job_meta(
        &mut w,
        p.ta_driver_stamp_va,
        p.ta_fw_stamp_va,
        p.ta_stamp,
        p.ta_event_slot,
        p.ta_uuid,
        p.ta_event_gen,
    )?;

    w.u32(0)?; // unk_after_meta
    w.u64_packed(0)?; // unk_buf_0
    w.u64_packed(0)?; // unk_buf_8
    w.u64_packed(0)?; // unk_buf_10
    w.u64_packed(0)?; // command_time
    w.u64_packed(p.ta_ts_start_va)?; // timestamp_pointers.start_addr
    w.u64_packed(p.ta_ts_end_va)?; // timestamp_pointers.end_addr
    w.u64_packed(p.user_ts_vtx_start_va)?; // user_timestamp_pointers.start_addr
    w.u64_packed(p.user_ts_vtx_end_va)?; // user_timestamp_pointers.end_addr
    w.u8((p.ta_event_gen & 0xff) as u8)?; // client_sequence
    w.pad(3)?; // pad_5d5
    w.u32(0)?; // unk_5d8
    w.u8(0)?; // unk_5dc
    w.u64_packed(0)?; // unk_ts
    w.pad(0x1b)?; // unk_5dd_8
    w.finish(4)
}

fn encode_tiling_microseq_v(
    var: G13Variant,
    p: &MicroseqRenderParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let offs = vertex_work_offsets(var);
    let mut w = WireCursor::new(out);

    // 1. StartVertex
    w.u32(OP_START_VERTEX)?;
    if var.is_g14x() {
        w.u64_packed(0)?; // tiling_params: None
        w.u64_packed(0)?; // job_params1: None
        w.u64_packed(p.ta_work_va + offs.job_params1_or_regs)?; // registers
    } else {
        w.u64_packed(p.ta_work_va + offs.tiling_params)?; // tiling_params
        w.u64_packed(p.ta_work_va + offs.job_params1_or_regs)?; // job_params1
    }
    w.u64_packed(p.manager_va)?; // buffer
    w.u64_packed(p.scene_va)?; // scene
    w.u64_packed(p.ta_stats_va)?; // stats
    w.u64_packed(p.ta_queue_va)?; // work_queue
    w.u32(p.asid)?; // vm_slot
    w.u32(1)?; // unk_38
    w.u32(p.ta_event_gen)?; // event_generation
    w.u32(p.pb_slot)?; // buffer_slot
    w.u32(0)?; // unk_44
    w.u64_packed(u64::from(p.ta_event_gen))?; // event_seq
    w.u32(0)?; // unk_50
    w.u64_packed(p.ta_work_va + offs.unk_pointee)?; // unk_pointer
    w.u64_packed(p.ta_work_va + offs.unk_buf_0)?; // unk_job_buf
    w.u32(0)?; // unk_64
    w.u32(0)?; // unk_68
    w.u32(p.ta_uuid)?; // uuid
    write_attachments(&mut w, p.vtx_attachments)?;
    w.u32(0)?; // padding
    w.u64_packed(p.ta_counter)?; // counter
    w.u64_packed(p.notifier_va + NOTIFIER_UNK_BUF_OFFSET)?; // notifier_buf
    w.u32(1)?; // unk_178 = !clustering
    w.align(4)?;

    // 2. WaitForIdle / WaitForIdle2
    if var.is_g14x() {
        w.u32(OP_WAIT_FOR_IDLE2)?;
    } else {
        w.u32(OP_WAIT_FOR_IDLE | (PIPE_VERTEX << 8))?;
    }

    // 3. FinalizeVertex
    let restart_off = -(w.pos() as i32);
    w.u32(OP_FINALIZE_VERTEX)?;
    w.u64_packed(p.scene_va)?; // scene
    w.u64_packed(p.manager_va)?; // buffer
    w.u64_packed(p.ta_stats_va)?; // stats
    w.u64_packed(p.ta_queue_va)?; // work_queue
    w.u32(p.asid)?; // vm_slot
    w.u32(0)?; // unk_28
    w.u64_packed(p.ta_work_va + offs.unk_pointee)?; // unk_pointer
    w.u32(0)?; // unk_34
    w.u32(p.ta_uuid)?; // uuid
    w.u64_packed(p.ta_fw_stamp_va)?; // fw_stamp
    w.u32(p.ta_stamp)?; // stamp_value
    w.u64_packed(0)?; // unk_48
    w.u32(0)?; // unk_50
    w.u32(0)?; // unk_54
    w.u64_packed(0)?; // unk_58
    w.u32(0)?; // unk_60
    w.u32(0)?; // unk_64
    w.u32(0)?; // unk_68
    w.i32(restart_off)?; // restart_branch_offset
    w.u32(u32::from(!p.vtx_attachments.is_empty()))?; // has_attachments
    w.pad(0x10)?; // unk_74
    w.align(4)?;

    // 4. RetireStamp
    w.u32(OP_RETIRE_STAMP)?;
    w.finish(4)
}

// ============================================================================
// Fragment work + microsequence encoders (`13.5.0`)
// ============================================================================

struct FragmentWorkOffsets {
    job_params1_or_regs: u64,
    job_params2: u64,
    unk_758_flag: u64,
    busy_flag: u64,
    tvb_overflow_count: u64,
    unk_pointee: u64,
    unk_buf_0: u64,
}

fn fragment_work_offsets(var: G13Variant) -> FragmentWorkOffsets {
    // Common header before job_params1 / registers:
    // tag(4@0) + counter(8@4) + vm_slot(4@12) + unk_8(4@16) + microseq(8@20) + ms_size(4@28)
    // + notifier(8@32) + buffer(8@40) + scene(8@48) + unk_buffer_buf(8@56) + tvb_tilemap(8@64)
    // + ppp_multisamplectl(8@72) + samples(4@80) + mtile_y(2@84) + mtile_x(2@86)
    // + unk_50(8@88) + unk_58(8@96) + merge_x(4@104) + merge_y(4@108)
    // + unk_68(8@112) + tile_count(8@120) -> 0x80 (128 bytes!)
    // Wait: let's verify!
    // 0+4=4, +8=12, +4=16, +4=20, +8=28, +4=32, +8=40, +8=48, +8=56, +8=64, +8=72, +8=80,
    // +4=84, +2=86, +2=88, +8=96, +8=104, +4=108, +4=112, +8=120, +8=128 = 0x80!
    // JobParameters3 size on V >= V13_0B4:
    // 16 + 16 + 8 + 8 + 37*8(296) + 16 + 32 + 16 + 8 + 8 + 12*8(96) + 16 + 8 + 24(AuxFBInfo) + 8 + 8 + 32 + 32 + 16 + 24 + 8 = 696 = 0x2b8!
    let jp3_size: u64 = 0x2b8;
    if var.is_g14x() {
        // registers(0x710 @ 0x80 -> 0x790) + jp3(0x2b8 -> 0xa48)
        let jp3_end = 0x80 + 0x710 + jp3_size; // 0xa48
        let unk_758_flag = jp3_end; // 0xa48
        let busy_flag = unk_758_flag + 8 + 0x110; // 0xb60
        let tvb_overflow_count = busy_flag + 4; // 0xb64
        // + unk_878(4@0xb68) + encoder_params(0x28@0xb6c -> 0xb94)
        // + proc_empty(4@0xb94) + no_clear(4@0xb98) + msaa_zs(4@0xb9c)
        let unk_pointee = busy_flag + 12 + 0x28 + 12; // 0xba0
        // + unk_v13_3(4@0xba4) + meta(0x2c@0xba8 -> 0xbd4) + unk_after_meta(4@0xbd4)
        let unk_buf_0 = unk_pointee + 8 + 0x2c + 4; // 0xbd8
        FragmentWorkOffsets {
            job_params1_or_regs: 0x80,
            job_params2: 0,
            unk_758_flag,
            busy_flag,
            tvb_overflow_count,
            unk_pointee,
            unk_buf_0,
        }
    } else {
        // JobParameters1 on V >= V13_0B4 (both G13 and G14G are identically 0x348 bytes!):
        // G13: 4+4+16+8+8+8+24+8+8+8 + 32 + 96 + 8+8+8+8+8+8 + 48 + 8+8+4+4+8+8+8 + 0x1d8 = 0x170 + 0x1d8 = 0x348
        // G14: 0x170 + 16 + 32 + 0x1a8 = 0x348!
        // JobParameters2: 0xf0 bytes!
        let jp1_size: u64 = 0x348;
        let jp2_size: u64 = 0xf0;
        let jp2_off = 0x80 + jp1_size; // 0x3c8
        let jp3_end = jp2_off + jp2_size + jp3_size; // 0x770
        let unk_758_flag = jp3_end;
        let busy_flag = unk_758_flag + 8 + 0x110;
        let tvb_overflow_count = busy_flag + 4;
        let unk_pointee = busy_flag + 12 + 0x28 + 12;
        let unk_buf_0 = unk_pointee + 8 + 0x2c + 4;
        FragmentWorkOffsets {
            job_params1_or_regs: 0x80,
            job_params2: jp2_off,
            unk_758_flag,
            busy_flag,
            tvb_overflow_count,
            unk_pointee,
            unk_buf_0,
        }
    }
}

fn fragment_microseq_len(var: G13Variant) -> usize {
    let start_len = if var.is_g14x() { 0x1d8 } else { 0x1d0 };
    let fin_len = 0xc0;
    start_len + 4 + fin_len + 4
}

fn write_aux_fb_info(w: &mut WireCursor<'_>, isp_ctl: u32, width: u32, height: u32) -> Result<(), WireError> {
    w.u32(isp_ctl)?;
    w.u32(0)?;
    w.u32(width)?;
    w.u32(height)?;
    w.u64_packed(0x10_0000)?; // unk3 (V >= V13_0B4)
    Ok(())
}

fn write_eot_program(w: &mut WireCursor<'_>, rsrc_spec: u32, address: u32) -> Result<(), WireError> {
    w.u64_packed(0)?;
    w.u32(0)?;
    w.u32(rsrc_spec)?;
    w.u32(0)?;
    w.u32(address)?;
    w.u32(0)?;
    w.u32(0)?;
    Ok(())
}

fn encode_fragment_work_v(
    var: G13Variant,
    p: &MicroseqRenderParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let geom = RenderGeometry::from_cmd(p.cmd, false, 9)?;
    let cmd = p.cmd;
    let ms_len = fragment_microseq_len(var);

    let mut tile_config: u64 = 0x280;
    if cmd.layers > 1 {
        tile_config |= 1;
    }
    let proc_empty =
        (cmd.flags & uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_PROCESS_EMPTY_TILES as u32) != 0;
    if proc_empty {
        tile_config |= 0x1_0000;
    }

    let utile_config = geom.utile_config as u32;
    let blocks_per_utile = geom.tib_blocks as u32;
    let g14_unk: u64 = if var.is_g14() { 0x0404_0404 } else { 0 };
    let frg_unk_140: u64 = 0x8c60;
    let frg_unk_158: u64 = 0x1c;
    let load_bgobjvals: u64 = if var.is_g14() {
        u64::from(cmd.isp_bgobjvals)
    } else {
        u64::from(cmd.isp_bgobjvals) | 0x400
    };
    let few_primitives = u32::from(
        (cmd.flags & uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_FEW_PRIMITIVES as u32) != 0,
    );
    let isp_ctl: u32 = 0xc000
        | (cmd.flags & uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_DBIAS_IS_INT as u32)
        | few_primitives;
    let mtile_stride_dwords: u64 = (4 * geom.size1) << 24;
    let tiles_per_mtile_x = (((geom.tiles_x + 3) / 4 + 3) & !3) as u16;
    let tiles_per_mtile_y = (((geom.tiles_y + 3) / 4 + 3) & !3) as u16;
    let utiles_per_mtile_x = (geom.macro_size >> 16) as u16;
    let utiles_per_mtile_y = (geom.macro_size & 0xffff) as u16;
    let tile_counts: u32 = geom.screen as u32;

    let mut w = WireCursor::new(out);
    w.u32(1)?; // CommandType::RunFragment
    w.u64_packed(p.fr_counter)?; // counter
    w.u32(p.asid)?; // vm_slot
    w.u32(0)?; // unk_8
    w.u64_packed(p.fr_microseq_va)?; // microsequence
    w.u32(ms_len as u32)?; // microsequence_size
    w.u64_packed(p.notifier_va)?; // notifier
    w.u64_packed(p.manager_va)?; // buffer
    w.u64_packed(p.scene_va)?; // scene
    w.u64_packed(p.empty_buffer_va)?; // unk_buffer_buf
    w.u64_packed(p.tilemap_va)?; // tvb_tilemap
    w.u64_packed(cmd.ppp_multisamplectl)?; // ppp_multisamplectl
    w.u32(u32::from(cmd.samples))?; // samples
    w.u16(tiles_per_mtile_y)?; // tiles_per_mtile_y
    w.u16(tiles_per_mtile_x)?; // tiles_per_mtile_x
    w.u64_packed(0)?; // unk_50
    w.u64_packed(0)?; // unk_58
    w.u32(cmd.isp_merge_upper_x)?; // isp_merge_upper_x
    w.u32(cmd.isp_merge_upper_y)?; // isp_merge_upper_y
    w.u64_packed(0)?; // unk_68
    w.u64_packed(geom.tiles_x * geom.tiles_y)?; // tile_count

    if var.is_g14x() {
        let regs_va = p.fr_work_va + w.pos() as u64;
        let frg_tilecfg = 0x0000_0000_0003_6011u64
            | ((geom.tiles_x - 1) << 44)
            | ((geom.tiles_y - 1) << 53)
            | 0x20_0000_0000
            | if cmd.layers > 1 { 0x1_0000_0000 } else { 0 }
            | ((u64::from(utile_config) & 0xf000) << 28);
        let isp_mtile_size = u64::from(utiles_per_mtile_y) | (u64::from(utiles_per_mtile_x) << 16);
        let regs: [(u32, u64); 65] = [
            (0x01739, 1),
            (0x10009, u64::from(utile_config)),
            (0x15379, u64::from(cmd.eot.rsrc_spec)),
            (0x15381, u64::from(cmd.eot.usc)),
            (0x15369, u64::from(cmd.bg.rsrc_spec)),
            (0x15371, u64::from(cmd.bg.usc)),
            (0x15131, u64::from(cmd.isp_merge_upper_x)),
            (0x15139, u64::from(cmd.isp_merge_upper_y)),
            (0x100a1, 0),
            (0x15069, 0),
            (0x15071, 0),
            (0x16058, 0),
            (0x10019, cmd.ppp_multisamplectl),
            (0x100b1, isp_mtile_size),
            (0x16030, isp_mtile_size),
            (0x100d9, u64::from(tile_counts)),
            (0x16098, p.heapmeta_va),
            (0x15109, cmd.isp_scissor_base),
            (0x15101, cmd.isp_dbias_base),
            (0x15021, u64::from(isp_ctl)),
            (0x15211, (u64::from(cmd.height_px) << 32) | u64::from(cmd.width_px)),
            (0x15049, 0x10_0000),
            (0x10051, u64::from(blocks_per_utile)),
            (0x15321, u64::from(cmd.isp_zls_pixels)),
            (0x15301, u64::from(cmd.isp_bgobjdepth)),
            (0x15309, load_bgobjvals),
            (0x15311, cmd.isp_oclqry_base),
            (0x15319, cmd.zls_ctrl),
            (0x15349, g14_unk),
            (0x15351, 0),
            (0x15329, cmd.depth.base),
            (0x15331, cmd.depth.base),
            (0x15339, cmd.stencil.base),
            (0x15341, cmd.stencil.base),
            (0x15231, 0),
            (0x15221, 0),
            (0x15239, 0),
            (0x15229, 0),
            (0x15401, u64::from(cmd.depth.stride)),
            (0x15421, u64::from(cmd.depth.stride)),
            (0x15409, u64::from(cmd.stencil.stride)),
            (0x15429, u64::from(cmd.stencil.stride)),
            (0x153c1, cmd.depth.comp_base),
            (0x15411, u64::from(cmd.depth.comp_stride)),
            (0x153c9, cmd.depth.comp_base),
            (0x15431, u64::from(cmd.depth.comp_stride)),
            (0x153d1, cmd.stencil.comp_base),
            (0x15419, u64::from(cmd.stencil.comp_stride)),
            (0x153d9, cmd.stencil.comp_base),
            (0x15439, u64::from(cmd.stencil.comp_stride)),
            (0x16429, p.tilemap_va),
            (0x16060, p.layermeta_va),
            (0x16431, mtile_stride_dwords),
            (0x10039, tile_config),
            (0x16451, 0),
            (0x11821, u64::from(cmd.fragment_helper.binary)),
            (0x11829, cmd.fragment_helper.data),
            (0x11f79, u64::from(cmd.fragment_helper.cfg)),
            (0x15359, 0),
            (0x10069, p.usc_exec_base),
            (0x16020, 0),
            (0x16461, p.aux_fb_va),
            (0x16090, p.aux_fb_va),
            (0x120a1, frg_unk_158),
            (0x160a8, 0),
        ];
        let mut all_regs = [(0u32, 0u64); 67];
        all_regs[..65].copy_from_slice(&regs);
        all_regs[65] = (0x16068, frg_tilecfg);
        all_regs[66] = (0x160b8, 0);
        write_register_array(&mut w, regs_va, &all_regs)?;
    } else {
        // fragment::raw::JobParameters1 (0x348 B):
        w.u32(utile_config)?; // utile_config
        w.u32(0)?; // unk_4
        w.u64_packed(u64::from(cmd.bg.rsrc_spec))?; // bg.rsrc_spec
        w.u64_packed(u64::from(cmd.bg.usc))?; // bg.address
        w.u64_packed(cmd.ppp_multisamplectl)?; // ppp_multisamplectl
        w.u64_packed(cmd.isp_scissor_base)?; // isp_scissor_base
        w.u64_packed(cmd.isp_dbias_base)?; // isp_dbias_base
        write_aux_fb_info(&mut w, isp_ctl, u32::from(cmd.width_px), u32::from(cmd.height_px))?;
        w.u64_packed(u64::from(cmd.isp_zls_pixels))?; // isp_zls_pixels
        w.u64_packed(cmd.isp_oclqry_base)?; // isp_oclqry_base
        w.u64_packed(cmd.zls_ctrl)?; // zls_ctrl
        if var.is_g14() {
            w.u64_packed(g14_unk)?; // unk_58_g14_0
            w.u64_packed(0)?; // unk_58_g14_8
        }
        w.u64_packed(cmd.depth.base)?; // z_load
        w.u64_packed(cmd.depth.base)?; // z_store
        w.u64_packed(cmd.stencil.base)?; // s_load
        w.u64_packed(cmd.stencil.base)?; // s_store
        if var.is_g14() {
            w.pad(0x20)?; // unk_68_g14_0
        }
        w.u64_packed(u64::from(cmd.depth.stride))?; // z_load_stride
        w.u64_packed(u64::from(cmd.depth.stride))?; // z_store_stride
        w.u64_packed(u64::from(cmd.stencil.stride))?; // s_load_stride
        w.u64_packed(u64::from(cmd.stencil.stride))?; // s_store_stride
        w.u64_packed(cmd.depth.comp_base)?; // z_load_comp
        w.u64_packed(u64::from(cmd.depth.comp_stride))?; // z_load_comp_stride
        w.u64_packed(cmd.depth.comp_base)?; // z_store_comp
        w.u64_packed(u64::from(cmd.depth.comp_stride))?; // z_store_comp_stride
        w.u64_packed(cmd.stencil.comp_base)?; // s_load_comp
        w.u64_packed(u64::from(cmd.stencil.comp_stride))?; // s_load_comp_stride
        w.u64_packed(cmd.stencil.comp_base)?; // s_store_comp
        w.u64_packed(u64::from(cmd.stencil.comp_stride))?; // s_store_comp_stride
        w.u64_packed(p.tilemap_va)?; // tvb_tilemap
        w.u64_packed(p.layermeta_va)?; // tvb_layermeta
        w.u64_packed(mtile_stride_dwords)?; // mtile_stride_dwords
        w.u64_packed(p.heapmeta_va)?; // tvb_heapmeta
        w.u64_packed(tile_config)?; // tile_config
        w.u64_packed(p.aux_fb_va)?; // aux_fb
        w.pad(6 * 8)?; // unk_108
        w.u64_packed(p.usc_exec_base)?; // usc_exec_base_isp
        w.u64_packed(frg_unk_140)?; // unk_140
        w.u32(cmd.fragment_helper.binary)?; // helper_program
        w.u32(0)?; // unk_14c
        w.u64_packed(cmd.fragment_helper.data)?; // helper_arg
        w.u64_packed(frg_unk_158)?; // unk_158
        w.u64_packed(0)?; // unk_160
        if var.is_g14() {
            w.pad(0x1a8)?;
        } else {
            w.pad(0x1d8)?;
        }
        w.align(4)?;

        // fragment::raw::JobParameters2 (0xf0 B):
        w.u32(cmd.eot.rsrc_spec)?; // eot_rsrc_spec
        w.u32(cmd.eot.usc)?; // eot_usc
        w.u32(0)?; // unk_8
        w.u32(0)?; // unk_c
        w.u32(cmd.isp_merge_upper_x)?; // isp_merge_upper_x
        w.u32(cmd.isp_merge_upper_y)?; // isp_merge_upper_y
        w.u64_packed(0)?; // unk_18
        w.u16(utiles_per_mtile_y)?; // utiles_per_mtile_y
        w.u16(utiles_per_mtile_x)?; // utiles_per_mtile_x
        w.u32(0)?; // unk_24
        w.u32(tile_counts)?; // tile_counts
        w.u32(blocks_per_utile)?; // tib_blocks
        w.u32(cmd.isp_bgobjdepth)?; // isp_bgobjdepth
        w.u32(load_bgobjvals as u32)?; // isp_bgobjvals
        w.u32(0)?; // unk_38
        w.u32(1)?; // unk_3c
        w.u32(cmd.fragment_helper.cfg)?; // helper_cfg
        w.pad(0xac)?; // __pad
    }

    // fragment::raw::JobParameters3 (0x2b8 B on V >= V13_0B4):
    w.u64_packed(cmd.isp_dbias_base)?; // isp_dbias_base.ptr
    w.u64_packed(0)?;
    w.u64_packed(cmd.isp_scissor_base)?; // isp_scissor_base.ptr
    w.u64_packed(0)?;
    w.u64_packed(cmd.isp_oclqry_base)?; // isp_oclqry_base
    w.u64_packed(0)?; // unk_118
    w.pad(0x25 * 8)?; // unk_120
    w.u64_packed(u64::from(cmd.partial_bg.rsrc_spec))?; // unk_partial_bg
    w.u64_packed(u64::from(cmd.partial_bg.usc))?;
    w.pad(4 * 8)?; // unk_258..unk_270
    w.u64_packed(u64::from(cmd.partial_bg.rsrc_spec))?; // partial_bg
    w.u64_packed(u64::from(cmd.partial_bg.usc))?;
    w.u64_packed(cmd.zls_ctrl)?; // zls_ctrl
    w.u64_packed(g14_unk)?; // unk_290
    w.u64_packed(cmd.depth.base)?; // z_load
    w.u64_packed(u64::from(cmd.depth.stride))?; // z_partial_stride
    w.u64_packed(u64::from(cmd.depth.comp_stride))?; // z_partial_comp_stride
    w.u64_packed(cmd.depth.base)?; // z_store
    w.u64_packed(cmd.depth.base)?; // z_partial
    w.u64_packed(cmd.depth.comp_base)?; // z_partial_comp
    w.u64_packed(cmd.stencil.base)?; // s_load
    w.u64_packed(u64::from(cmd.stencil.stride))?; // s_partial_stride
    w.u64_packed(u64::from(cmd.stencil.comp_stride))?; // s_partial_comp_stride
    w.u64_packed(cmd.stencil.base)?; // s_store
    w.u64_packed(cmd.stencil.base)?; // s_partial
    w.u64_packed(cmd.stencil.comp_base)?; // s_partial_comp
    w.pad(2 * 8)?; // unk_2f8
    w.u32(blocks_per_utile)?; // tib_blocks
    w.u32(0)?; // unk_30c
    write_aux_fb_info(&mut w, isp_ctl, u32::from(cmd.width_px), u32::from(cmd.height_px))?;
    w.u64_packed(tile_config)?; // tile_config
    w.pad(8)?; // unk_328_padding
    write_eot_program(&mut w, cmd.partial_eot.rsrc_spec, cmd.partial_eot.usc)?; // unk_partial_eot
    write_eot_program(&mut w, cmd.partial_eot.rsrc_spec, cmd.partial_eot.usc)?; // partial_eot
    w.u32(cmd.isp_bgobjdepth)?; // isp_bgobjdepth
    w.u32(cmd.isp_bgobjvals)?; // isp_bgobjvals
    w.u32(u32::from(cmd.sample_size_B))?; // sample_size
    w.u32(0)?; // unk_37c
    w.u64_packed(0)?; // unk_380
    w.u64_packed(0)?; // unk_388
    w.u64_packed(0)?; // unk_390_0 (V >= V13_0B4)
    w.u64_packed(u64::from(cmd.isp_zls_pixels))?; // isp_zls_pixels

    w.u32(0)?; // unk_758_flag
    w.u32(0)?; // unk_75c_flag
    w.pad(0x110)?; // unk_buf
    w.u32(0)?; // busy_flag
    w.u32(0)?; // tvb_overflow_count
    w.u32(0)?; // unk_878

    write_encoder_params(&mut w, cmd.sampler_heap, u32::from(cmd.sampler_count))?;
    w.u32(u32::from(proc_empty))?; // process_empty_tiles
    w.u32(1)?; // no_clear_pipeline_textures
    w.u32(0)?; // msaa_zs
    w.u32(0)?; // unk_pointee
    w.u32(0)?; // unk_v13_3

    write_job_meta(
        &mut w,
        p.fr_driver_stamp_va,
        p.fr_fw_stamp_va,
        p.fr_stamp,
        p.fr_event_slot,
        p.fr_uuid,
        p.fr_event_gen,
    )?;

    w.u32(0)?; // unk_after_meta
    w.u64_packed(0)?; // unk_buf_0
    w.u64_packed(0)?; // unk_buf_8
    w.u64_packed(if var.is_g14x() { 0 } else { 1 })?; // unk_buf_10
    w.u64_packed(0)?; // command_time
    w.u64_packed(p.fr_ts_start_va)?; // timestamp_pointers.start_addr
    w.u64_packed(p.fr_ts_end_va)?; // timestamp_pointers.end_addr
    w.u64_packed(p.user_ts_frag_start_va)?; // user_timestamp_pointers.start_addr
    w.u64_packed(p.user_ts_frag_end_va)?; // user_timestamp_pointers.end_addr
    w.u8((p.fr_event_gen & 0xff) as u8)?; // client_sequence
    w.pad(3)?; // pad_925
    w.u32(0)?; // unk_928
    w.u8(0)?; // unk_92c
    w.u64_packed(0)?; // unk_ts
    w.pad(0x1b)?; // unk_92d_8
    w.finish(4)
}

fn encode_fragment_microseq_v(
    var: G13Variant,
    p: &MicroseqRenderParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let offs = fragment_work_offsets(var);
    let mut w = WireCursor::new(out);

    // 1. StartFragment
    w.u32(OP_START_FRAGMENT)?;
    if var.is_g14x() {
        w.u64_packed(0)?; // job_params2: None
        w.u64_packed(0)?; // job_params1: None
        w.u64_packed(p.fr_work_va + offs.job_params1_or_regs)?; // registers
    } else {
        w.u64_packed(p.fr_work_va + offs.job_params2)?; // job_params2
        w.u64_packed(p.fr_work_va + offs.job_params1_or_regs)?; // job_params1
    }
    w.u64_packed(p.scene_va)?; // scene
    w.u64_packed(p.fr_stats_va)?; // stats
    w.u64_packed(p.fr_work_va + offs.busy_flag)?; // busy_flag
    w.u64_packed(p.fr_work_va + offs.tvb_overflow_count)?; // tvb_overflow_count
    w.u64_packed(p.fr_work_va + offs.unk_pointee)?; // unk_pointer
    w.u64_packed(p.fr_queue_va)?; // work_queue
    w.u64_packed(p.fr_work_va)?; // work_item
    w.u32(p.asid)?; // vm_slot
    w.u32(1)?; // unk_50
    w.u32(p.fr_event_gen)?; // event_generation
    w.u32(p.pb_slot)?; // buffer_slot
    w.u32(0)?; // sync_grow
    w.u64_packed(u64::from(p.fr_event_gen))?; // event_seq
    w.u32(0)?; // unk_68
    w.u64_packed(p.fr_work_va + offs.unk_758_flag)?; // unk_758_flag
    w.u64_packed(p.fr_work_va + offs.unk_buf_0)?; // unk_job_buf
    w.u64_packed(0)?; // unk_7c_0 (V >= V13_3)
    w.u32(0)?; // unk_7c
    w.u32(0)?; // unk_80
    w.u32(0)?; // unk_84
    w.u32(p.fr_uuid)?; // uuid
    write_attachments(&mut w, p.frag_attachments)?;
    w.u32(0)?; // padding
    w.u64_packed(p.fr_counter)?; // counter
    w.u64_packed(p.notifier_va + NOTIFIER_UNK_BUF_OFFSET)?; // notifier_buf
    w.align(4)?;

    // 2. WaitForIdle / WaitForIdle2
    if var.is_g14x() {
        w.u32(OP_WAIT_FOR_IDLE2)?;
    } else {
        w.u32(OP_WAIT_FOR_IDLE | (PIPE_FRAGMENT << 8))?;
    }

    // 3. FinalizeFragment
    let restart_off = -(w.pos() as i32);
    w.u32(OP_FINALIZE_FRAGMENT)?;
    w.u32(p.fr_uuid)?; // uuid
    w.u32(0)?; // unk_8
    w.u64_packed(p.fr_fw_stamp_va)?; // fw_stamp
    w.u32(p.fr_stamp)?; // stamp_value
    w.u32(0)?; // unk_18
    w.u64_packed(p.scene_va)?; // scene
    w.u64_packed(p.manager_va)?; // buffer
    w.u64_packed(0)?; // unk_2c
    w.u64_packed(p.fr_stats_va)?; // stats
    w.u64_packed(p.fr_work_va + offs.unk_pointee)?; // unk_pointer
    w.u64_packed(p.fr_work_va + offs.busy_flag)?; // busy_flag
    w.u64_packed(p.fr_queue_va)?; // work_queue
    w.u64_packed(p.fr_work_va)?; // work_item
    w.u32(p.asid)?; // vm_slot
    w.u32(0)?; // unk_60
    w.u64_packed(p.fr_work_va + offs.unk_758_flag)?; // unk_758_flag
    w.u64_packed(0)?; // unk_6c_0 (V >= V13_3)
    w.u64_packed(0)?; // unk_6c
    w.u64_packed(0)?; // unk_74
    w.u64_packed(0)?; // unk_7c
    w.u64_packed(0)?; // unk_84
    w.u64_packed(0)?; // unk_8c
    w.i32(restart_off)?; // restart_branch_offset
    w.u32(u32::from(!p.frag_attachments.is_empty()))?; // has_attachments
    w.pad(0x10)?; // unk_9c
    w.align(4)?;

    // 4. RetireStamp
    w.u32(OP_RETIRE_STAMP)?;
    w.finish(4)
}

// ============================================================================
// Concrete `MicroseqCodec` tables for `G13`, `G14G`, and `G14X` (`13.5.0`)
// ============================================================================

fn encode_compute_work_g13(p: &MicroseqComputeParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_compute_work_v(G13Variant::G13, p, out)
}
fn encode_compute_work_g14x(p: &MicroseqComputeParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_compute_work_v(G13Variant::G14X, p, out)
}
fn encode_compute_ms_g13(p: &MicroseqComputeParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_compute_microseq_v(G13Variant::G13, p, out)
}
fn encode_compute_ms_g14x(p: &MicroseqComputeParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_compute_microseq_v(G13Variant::G14X, p, out)
}
fn encode_tiling_work_g13(p: &MicroseqRenderParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_tiling_work_v(G13Variant::G13, p, out)
}
fn encode_tiling_work_g14g(p: &MicroseqRenderParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_tiling_work_v(G13Variant::G14G, p, out)
}
fn encode_tiling_work_g14x(p: &MicroseqRenderParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_tiling_work_v(G13Variant::G14X, p, out)
}
fn encode_tiling_ms_g13(p: &MicroseqRenderParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_tiling_microseq_v(G13Variant::G13, p, out)
}
fn encode_tiling_ms_g14x(p: &MicroseqRenderParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_tiling_microseq_v(G13Variant::G14X, p, out)
}
fn encode_fragment_work_g13(p: &MicroseqRenderParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_fragment_work_v(G13Variant::G13, p, out)
}
fn encode_fragment_work_g14g(p: &MicroseqRenderParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_fragment_work_v(G13Variant::G14G, p, out)
}
fn encode_fragment_work_g14x(p: &MicroseqRenderParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_fragment_work_v(G13Variant::G14X, p, out)
}
fn encode_fragment_ms_g13(p: &MicroseqRenderParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_fragment_microseq_v(G13Variant::G13, p, out)
}
fn encode_fragment_ms_g14x(p: &MicroseqRenderParams<'_>, out: &mut [u8]) -> Result<usize, WireError> {
    encode_fragment_microseq_v(G13Variant::G14X, p, out)
}

pub(crate) const CODEC_G13: MicroseqCodec = MicroseqCodec {
    ring_capacity: 128,
    outer_slot_size: 0x30,
    encode_queue_info: encode_queue_info_g13,
    encode_ring_state: encode_ring_state_g13,
    encode_context: encode_context_g13,
    notifier_size: 0xb0,
    encode_notifier: encode_notifier_g13,
    write_notifier_header: None,
    encode_outer_slot: encode_outer_slot_g13,
    encode_barrier: encode_barrier_g13,
    encode_init_bm: encode_init_bm_g13,
    encode_cdm_trampoline: None,
    encode_compute_work: encode_compute_work_g13,
    encode_compute_microseq: encode_compute_ms_g13,
    encode_tiling_work: encode_tiling_work_g13,
    encode_tiling_microseq: encode_tiling_ms_g13,
    encode_fragment_work: encode_fragment_work_g13,
    encode_fragment_microseq: encode_fragment_ms_g13,
};

pub(crate) const CODEC_G14G: MicroseqCodec = MicroseqCodec {
    ring_capacity: 128,
    outer_slot_size: 0x40,
    encode_queue_info: encode_queue_info_g13,
    encode_ring_state: encode_ring_state_g13,
    encode_context: encode_context_g13,
    notifier_size: 0xb0,
    encode_notifier: encode_notifier_g13,
    write_notifier_header: None,
    encode_outer_slot: encode_outer_slot_g14,
    encode_barrier: encode_barrier_g13,
    encode_init_bm: encode_init_bm_g13,
    encode_cdm_trampoline: None,
    encode_compute_work: encode_compute_work_g13,
    encode_compute_microseq: encode_compute_ms_g13,
    encode_tiling_work: encode_tiling_work_g14g,
    encode_tiling_microseq: encode_tiling_ms_g13,
    encode_fragment_work: encode_fragment_work_g14g,
    encode_fragment_microseq: encode_fragment_ms_g13,
};

pub(crate) const CODEC_G14X: MicroseqCodec = MicroseqCodec {
    ring_capacity: 128,
    outer_slot_size: 0x40,
    encode_queue_info: encode_queue_info_g14x,
    encode_ring_state: encode_ring_state_g13,
    encode_context: encode_context_g13,
    notifier_size: 0xb0,
    encode_notifier: encode_notifier_g13,
    write_notifier_header: None,
    encode_outer_slot: encode_outer_slot_g14,
    encode_barrier: encode_barrier_g13,
    encode_init_bm: encode_init_bm_g13,
    encode_cdm_trampoline: None,
    encode_compute_work: encode_compute_work_g14x,
    encode_compute_microseq: encode_compute_ms_g14x,
    encode_tiling_work: encode_tiling_work_g14x,
    encode_tiling_microseq: encode_tiling_ms_g14x,
    encode_fragment_work: encode_fragment_work_g14x,
    encode_fragment_microseq: encode_fragment_ms_g14x,
};

const OPCODES_G13_G14G: MicroseqOpcodes = MicroseqOpcodes {
    start_vertex: OP_START_VERTEX,
    finalize_vertex: OP_FINALIZE_VERTEX,
    start_fragment: OP_START_FRAGMENT,
    finalize_fragment: OP_FINALIZE_FRAGMENT,
    start_compute: OP_START_COMPUTE,
    finalize_compute: OP_FINALIZE_COMPUTE,
    wait_for_idle: Some(OP_WAIT_FOR_IDLE),
    timestamp_start: 0x8000_0019,
    timestamp_end: 0x0000_0019,
    retire_stamp: OP_RETIRE_STAMP,
};

const OPCODES_G14X: MicroseqOpcodes = MicroseqOpcodes {
    wait_for_idle: Some(OP_WAIT_FOR_IDLE2),
    ..OPCODES_G13_G14G
};

pub(crate) const MICROSEQ_PROFILE_G13G: MicroseqProfile = MicroseqProfile {
    flavor: MicroseqFlavor::G13G14,
    codec: CODEC_G13,
    opcodes: OPCODES_G13_G14G,
    uses_sgx_mmio_cursors: false,
    first_event_slot: 0,
    max_event_slots: 128,
    dual_alias_work_slots: false,
    has_cdm_trampoline: false,
    has_attachments: true,
    cdm_save_size: 0x4_0000,
    tiling_control: 0xa041,
    has_fw_user_timestamp_ops: false,
    native_mesh: None,
    close_context_opcode: None,
    uses_asc_cached_slots: false,
    notifier_active_links_offset: None,
    batches_render_notifiers: false,
    bumps_operand_aux: false,
    tracks_tvb_submissions: false,
};

pub(crate) const MICROSEQ_PROFILE_G13X: MicroseqProfile = MicroseqProfile {
    tiling_control: 0xa540,
    ..MICROSEQ_PROFILE_G13G
};

pub(crate) const MICROSEQ_PROFILE_G14G: MicroseqProfile = MicroseqProfile {
    codec: CODEC_G14G,
    tiling_control: 0xa041,
    ..MICROSEQ_PROFILE_G13G
};

pub(crate) const MICROSEQ_PROFILE_G14X: MicroseqProfile = MicroseqProfile {
    flavor: MicroseqFlavor::G13G14,
    codec: CODEC_G14X,
    opcodes: OPCODES_G14X,
    uses_sgx_mmio_cursors: false,
    first_event_slot: 0,
    max_event_slots: 128,
    dual_alias_work_slots: false,
    has_cdm_trampoline: false,
    has_attachments: true,
    cdm_save_size: 0x6_0000,
    tiling_control: 0x180340,
    has_fw_user_timestamp_ops: false,
    native_mesh: None,
    close_context_opcode: None,
    uses_asc_cached_slots: false,
    notifier_active_links_offset: None,
    batches_render_notifiers: false,
    bumps_operand_aux: false,
    tracks_tvb_submissions: false,
};

// ============================================================================
// Static `ChipConfig` & `BootProfile` catalog for all 8 M1/M2 SoCs
// ============================================================================

const fn make_g13_g14_uat(oas: u32, upper_root: UpperRootPolicy) -> UatConfig {
    let vm_end = (1u64 << 39) - 2 * (uat::PAGE_SIZE as u64);
    UatConfig {
        ias: 39,
        oas,
        vm_start: uat::PAGE_SIZE as u64,
        vm_end,
        vm_kernel_min_size: 0x2000_0000, // 512 MiB
        fw_arena_base: 0xffff_ffa2_0000_0000,
        fw_arena_size: 40u64 << 30,
        dummy_unk_page_va: Some(vm_end),
        reserved_user_va: None,
        vdm_va_window: None,
        reserved_boot_asids: 0,
        upper_root,
        usc_base: UscBasePolicy::AnyUserAligned,
        needs_handoff_dekker: true,
        ctx0_alias_base: None,
        compact_dynamic_size: 0,
        has_compact_high_overflow: false,
        secondary_l0_mirror: false,
    }
}

const fn make_g13_g14_boot(abi: ChipAbi, clusters: u8, max_power_mw: u32) -> BootProfile {
    BootProfile {
        abi,
        clusters,
        sgx_phys_base: 0,
        cdm_save_aux_offsets: [0; 4],
        operand_state_offsets: [0; 6],
        operand_state_bytes: 0,
        operand_buffer_size: 0,
        operand_buffer_stride: 0,
        operand_initial_buffers: 0,
        default_max_power_mw: max_power_mw,
        fast_die0_limit_temp: 110,
        fast_die0_release_temp: 80,
        firmware_sw_interrupt: None,
        default_active_mcc_mask: 0,
        default_sample_period_ms: 1,
        default_sample_period_aic_clks: 24_000,
        default_gpc_enabled: false,
        region_c_size: 0,
        primary_status_size: 0,
        region_c_defaults: &[],
        primary_status_defaults: &[],
        power_spec: PowerSpec::FirmwareAutonomous,
        default_max_pstate: 10,
        opp_promote_group5_row6: false,
        default_core_mask: None,
        g16_hwdata: None,
    }
}

pub(crate) const BOOT_PROFILE_G13G: BootProfile = make_g13_g14_boot(ChipAbi::G13G, 1, 10_200);
pub(crate) const BOOT_PROFILE_G13S: BootProfile = make_g13_g14_boot(ChipAbi::G13S, 2, 23_000);
pub(crate) const BOOT_PROFILE_G13C: BootProfile = make_g13_g14_boot(ChipAbi::G13C, 4, 48_000);
pub(crate) const BOOT_PROFILE_G13D: BootProfile = make_g13_g14_boot(ChipAbi::G13D, 8, 96_000);
pub(crate) const BOOT_PROFILE_G14G: BootProfile = make_g13_g14_boot(ChipAbi::G14G, 1, 14_000);
pub(crate) const BOOT_PROFILE_G14S: BootProfile = make_g13_g14_boot(ChipAbi::G14S, 2, 28_000);
pub(crate) const BOOT_PROFILE_G14C: BootProfile = make_g13_g14_boot(ChipAbi::G14C, 4, 58_000);
pub(crate) const BOOT_PROFILE_G14D: BootProfile = make_g13_g14_boot(ChipAbi::G14D, 8, 116_000);

macro_rules! g13_g14_chip {
    (
        $const_name:ident, $name:literal, $chip_id:expr, $gen:expr, $var:expr, $abi:expr,
        $hw_gen:expr, $hw_var:expr, $oas:expr, $upper:expr, $fault:expr, $cmask:expr,
        $compat:expr, $has_ctrl_word:expr, $profile:expr, $boot:expr
    ) => {
        pub(crate) const $const_name: ChipConfig = ChipConfig {
            name: $name,
            chip_id: $chip_id,
            gpu_gen: $gen,
            gpu_variant: $var,
            abi: $abi,
            expected_hw_gen: $hw_gen,
            expected_hw_variant: $hw_var,
            num_ascs: 1,
            submission: SubmissionModel::Microsequence,
            sgx_mmio_large: false,
            needs_l2_region: false,
            needs_firmware_region: false,
            fault_reg_layout: $fault,
            core_mask_layout: $cmask,
            uses_asc_private_fw_pages: false,
            supports_soft_faults: false,
            supports_shader_helpers: true,
            evictable_backing: false,
            extra_render_flags: kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_VERTEX_SCRATCH
                | kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NO_VERTEX_CLUSTERING,
            accepted_fw_compats: $compat,
            uat: make_g13_g14_uat($oas, $upper),
            doorbells: DOORBELLS_G13_G14,
            timestamp: TIMESTAMP_G13_G14,
            operand_pool: OperandPoolSpec::None,
            tvb: TVB_SPEC_G13_G14,
            scratch: ScratchSpec::PerScene {
                aux_fb_size: 0x8000,
                has_control_word: $has_ctrl_word,
            },
            scheduled: None,
            microseq: Some(&$profile),
            boot_profile: &$boot,
            alternate_variants: &[],
        };
    };
}

g13_g14_chip!(
    CHIP_T8103_G13G, "Apple M1 (G13G)", 0x8103, GpuGen::G13, GpuVariant::G, ChipAbi::G13G,
    4, 2, 40, UpperRootPolicy::None, FaultRegLayout::Single64, CoreMaskLayout::DualWord,
    COMPAT_G13, false, MICROSEQ_PROFILE_G13G, BOOT_PROFILE_G13G
);
g13_g14_chip!(
    CHIP_T6000_G13S, "Apple M1 Pro (G13S)", 0x6000, GpuGen::G13, GpuVariant::S, ChipAbi::G13S,
    4, 3, 42, UpperRootPolicy::None, FaultRegLayout::Single64, CoreMaskLayout::DualWord,
    COMPAT_G13, false, MICROSEQ_PROFILE_G13X, BOOT_PROFILE_G13S
);
g13_g14_chip!(
    CHIP_T6001_G13C, "Apple M1 Max (G13C)", 0x6001, GpuGen::G13, GpuVariant::C, ChipAbi::G13C,
    4, 4, 42, UpperRootPolicy::None, FaultRegLayout::Single64, CoreMaskLayout::DualWord,
    COMPAT_G13, false, MICROSEQ_PROFILE_G13X, BOOT_PROFILE_G13C
);
g13_g14_chip!(
    CHIP_T6002_G13D, "Apple M1 Ultra (G13D)", 0x6002, GpuGen::G13, GpuVariant::D, ChipAbi::G13D,
    4, 4, 42, UpperRootPolicy::None, FaultRegLayout::Single64, CoreMaskLayout::DualWord,
    COMPAT_G13, false, MICROSEQ_PROFILE_G13X, BOOT_PROFILE_G13D
);
g13_g14_chip!(
    CHIP_T8112_G14G, "Apple M2 (G14G)", 0x8112, GpuGen::G14, GpuVariant::G, ChipAbi::G14G,
    5, 2, 40, UpperRootPolicy::None, FaultRegLayout::Single64, CoreMaskLayout::DualWord,
    COMPAT_G14G, false, MICROSEQ_PROFILE_G14G, BOOT_PROFILE_G14G
);
g13_g14_chip!(
    CHIP_T6020_G14S, "Apple M2 Pro (G14S)", 0x6020, GpuGen::G14, GpuVariant::S, ChipAbi::G14S,
    6, 3, 42, UpperRootPolicy::SharedKernelRoot, FaultRegLayout::SplitG14X, CoreMaskLayout::PackedG14X,
    COMPAT_G14X, true, MICROSEQ_PROFILE_G14X, BOOT_PROFILE_G14S
);
g13_g14_chip!(
    CHIP_T6021_G14C, "Apple M2 Max (G14C)", 0x6021, GpuGen::G14, GpuVariant::C, ChipAbi::G14C,
    6, 4, 42, UpperRootPolicy::SharedKernelRoot, FaultRegLayout::SplitG14X, CoreMaskLayout::PackedG14X,
    COMPAT_G14X, true, MICROSEQ_PROFILE_G14X, BOOT_PROFILE_G14C
);
g13_g14_chip!(
    CHIP_T6022_G14D, "Apple M2 Ultra (G14D)", 0x6022, GpuGen::G14, GpuVariant::D, ChipAbi::G14D,
    6, 4, 42, UpperRootPolicy::SharedKernelRoot, FaultRegLayout::SplitG14X, CoreMaskLayout::PackedG14X,
    COMPAT_G14X, true, MICROSEQ_PROFILE_G14X, BOOT_PROFILE_G14D
);
