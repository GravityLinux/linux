// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Hardware configuration, macOS `27.3` boot tables, and dual-ASC direct
//! scheduled profile for Apple M5 (`T8142` / `G17G`).

#![expect(dead_code)]

use crate::{
    fw::{
        compute::{
            validate_compute_params,
            ComputeDescriptor,
            ComputeDescriptorParams,
            ComputeProgram,
            ComputeProgramParams,
            RegisterWrite,
            CDM_CONTROL_COMMIT,
            CDM_CONTROL_START,
            CDM_PREEMPT_WATERMARK_DEFAULT,
            CDM_SCHED_CONFIG_DEFAULT,
            CDM_THREADGROUP_CTRL_DEFAULT,
            COMPUTE_CACHE_CONFIG_DEFAULT,
            COMPUTE_DISPATCH_FLAGS_DEFAULT,
            COMPUTE_PIPELINE_MODE_COMMIT,
            MAX_COMPUTE_PROGRAM_REGS, //
        },
        proto::{
            layout,
            Stage, //
        },
        render::{
            compact_offset,
            encode_register_array,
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
            TVB_CONTEXT_BASE, //
        },
        work::{
            encode_register_locator,
            ComputeScheduler,
            GridDependency,
            RenderRecordParams,
            ScheduledComputeRecordParams,
            WorkRecord,
            WORK_RECORD_RETIRE_WRAPPED, //
        },
        WireError, //
    },
    hw::{
        g17p,
        regs::{
            gpu_reg,
            uat, //
        },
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
        ComputeWrapperMode,
        OperandBankFormat,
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
        TvbGrowthMode,
        TvbSpec,
        UatConfig,
        UpperRootPolicy,
        UscBasePolicy, //
    },
};

/// M5 (`T8142` / `G17G`) firmware boot layout tables (channels, MMIO windows,
/// default OPP ladder, boot RAM/alias maps, and per-page calibration seeds).
pub(crate) mod boot_tables {
    use crate::{
        channel::ChannelDesc,
        fw::{
            put_u32,
            put_u64, //
        },
    };

    const fn ch(states: [u64; 3], ring: u64) -> ChannelDesc {
        ChannelDesc { states, ring }
    }
    const EMPTY: ChannelDesc = ch([0; 3], 0);
    const fn work_ch(state: u64, ring: u64) -> ChannelDesc {
        ch([state, state + 0x10, state + 0x20], ring)
    }

    pub(crate) const PRIMARY_CHANNELS: [ChannelDesc; 17] = [
        work_ch(0xffff_fc20_0002_00c0, 0xffff_fc20_c079_96c0),
        work_ch(0xffff_fc20_0002_01c0, 0xffff_fc20_c079_f6c0),
        work_ch(0xffff_fc20_0002_02c0, 0xffff_fc20_c07a_56c0),
        work_ch(0xffff_fc20_0002_0080, 0xffff_fc20_c079_7ec0),
        work_ch(0xffff_fc20_0002_0180, 0xffff_fc20_c079_dec0),
        work_ch(0xffff_fc20_0002_0280, 0xffff_fc20_c07a_3ec0),
        work_ch(0xffff_fc20_0002_0040, 0xffff_fc20_c079_66c0),
        work_ch(0xffff_fc20_0002_0140, 0xffff_fc20_c079_c6c0),
        work_ch(0xffff_fc20_0002_0240, 0xffff_fc20_c07a_26c0),
        work_ch(0xffff_fc20_0002_0000, 0xffff_fc20_c079_4ec0),
        work_ch(0xffff_fc20_0002_0100, 0xffff_fc20_c079_aec0),
        work_ch(0xffff_fc20_0002_0200, 0xffff_fc20_c07a_0ec0),
        work_ch(0xffff_fc20_0002_0300, 0xffff_fc20_c07a_7380),
        ch(
            [0xffff_fc20_0002_f1c0, 0xffff_fc20_0002_f440, 0xffff_fc20_0002_f200],
            0xffff_fc20_0003_3c40,
        ),
        ch(
            [0xffff_fc20_0002_f3c0, 0xffff_fc20_000d_5c40, 0xffff_fc20_0002_f400],
            0xffff_fc20_000d_ec40,
        ),
        ch([0xffff_fc20_0005_c440, 0, 0], 0),
        EMPTY,
    ];

    pub(crate) const SECONDARY_CHANNELS: [ChannelDesc; 17] = [
        EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY, EMPTY,
        work_ch(0xffff_fc20_0019_7700, 0xffff_fc20_c07a_b840),
        ch(
            [0xffff_fc20_000e_3480, 0xffff_fc20_000e_3700, 0xffff_fc20_000e_34c0],
            0xffff_fc20_000e_7f00,
        ),
        ch(
            [0xffff_fc20_000e_3680, 0xffff_fc20_0018_9f00, 0xffff_fc20_000e_36c0],
            0xffff_fc20_0019_2f00,
        ),
        ch([0xffff_fc20_0011_0700, 0, 0], 0),
        EMPTY,
    ];

    /// `(slot, phys_addr, fw_va, mapped_size, elem_stride, sgx_relative, access_mode)`.
    pub(crate) const REGISTER_WINDOWS: &[(usize, u64, u64, u32, u32, u64, u32)] = &[
        (0, 0x3_8101_4000, 0xffff_fc21_8000_0000, 0x4000, 0x4000, 0, 2),
        (3, 0x2_2010_4000, 0xffff_fc21_8000_8000, 0x1_8000, 0x1_8000, 0, 2),
        (8, 0x3_a135_0000, 0xffff_fc21_8002_8000, 0x4000, 0x4000, 0, 2),
        (9, 0x3_803d_0000, 0xffff_fc21_8003_0000, 0x4000, 0x4000, 0, 2),
        (10, 0x3_803c_0000, 0xffff_fc21_8003_8000, 0x4000, 0x4000, 0, 0),
        (12, 0x4_2165_c000, 0xffff_fc21_8004_0000, 0x4000, 0x4000, 0, 2),
        (14, 0x3_8028_0000, 0xffff_fc21_8004_8000, 0x8000, 0x8000, 0, 0),
        (15, 0x3_8c84_0000, 0xffff_fc21_8005_8000, 0x2_4000, 0x2_4000, 0, 2),
        (17, 0x5_8000_0000, 0xffff_fc21_8008_0000, 0x2_1400, 0x2_1400, 0, 2),
        (22, 0x5_8100_0000, 0xffff_fc21_800a_8000, 0x8000, 0x8000, 0, 2),
        (24, 0x5_80ec_0000, 0xffff_fc21_800b_8000, 0x1_0000, 0x1_0000, 0, 2),
        (31, 0x5_80d0_4000, 0xffff_fc21_800d_0000, 0x8000, 0x8000, 0xd0_4000, 2),
        (32, 0x5_80d0_d000, 0xffff_fc21_800e_1000, 0x1000, 0x1000, 0xd0_d000, 2),
        (33, 0x5_80d5_0000, 0xffff_fc21_800e_8000, 0x1_0000, 0x1_0000, 0xd5_0000, 2),
        (34, 0x5_80d1_0000, 0xffff_fc21_8010_0000, 0x4000, 0x4000, 0xd1_0000, 2),
        (36, 0x5_80d4_0000, 0xffff_fc21_8010_8000, 0x4000, 0x4000, 0xd4_0000, 2),
        (37, 0x5_80d6_0000, 0xffff_fc21_8011_0000, 0x8000, 0x8000, 0xd6_0000, 2),
        (40, 0x5_80e0_0000, 0xffff_fc21_8012_0000, 0x4000, 0x4000, 0xe0_0000, 2),
        (44, 0x5_80e0_8000, 0xffff_fc21_8012_8000, 0x1_0000, 0x8000, 0, 2),
        (46, 0x5_80e3_3800, 0xffff_fc21_8014_3800, 0x4000, 0x4000, 0, 2),
        (47, 0x5_80e3_5000, 0xffff_fc21_8015_1000, 0x4000, 0x4000, 0, 2),
        (56, 0x5_8001_4400, 0xffff_fc21_8016_0400, 0x400, 0x400, 0x1_4400, 0),
    ];

    pub(crate) const REGISTER_RESERVED_RW_SLOTS: &[usize] = &[
        2, 5, 6, 7, 25, 26, 27, 35, 38, 39, 42, 43, 45, 48, 52, 53, 54, 55, 58,
    ];

    pub(crate) const PSTATES: usize = 13;
    pub(crate) const DEFAULT_FREQ_MHZ: [u32; PSTATES] = [
        0, 338, 486, 636, 796, 888, 988, 1084, 1182, 1278, 1374, 1470, 1578,
    ];
    pub(crate) const DEFAULT_CORE_MV: [u32; PSTATES] = [
        125, 625, 650, 680, 705, 735, 755, 795, 835, 865, 890, 945, 1010,
    ];
    pub(crate) const DEFAULT_MEMORY_MV: [u32; PSTATES] = [
        770, 770, 770, 770, 770, 770, 770, 795, 835, 865, 890, 945, 1010,
    ];
    pub(crate) const DEFAULT_REL_A: [u32; PSTATES] = [
        0, 0x41b4_4397, 0x41ec_9152, 0x4219_0d85, 0x4240_4b32, 0x4262_ee42, 0x4282_173c,
        0x429b_d98f, 0x42a5_58b6, 0x42ab_4981, 0x42b0_3cd5, 0x42bb_20f3, 0x42c8_0000,
    ];
    pub(crate) const DEFAULT_REL_B: [u32; PSTATES] = [
        0, 0x413e_f7be, 0x41c0_4210, 0x4213_bdf0, 0x4231_6b5b, 0x4251_ad6c, 0x4270_a529,
        0x4288_2108, 0x4297_9ce7, 0x42a7_18c6, 0x42b6_94a5, 0x42c8_0000, 0,
    ];

    /// Static policy words inside `G17G` `HwData` (`0x3ef4` bytes).
    #[rustfmt::skip]
    pub(crate) const HWDATA_POLICY_U32: &[(usize, u32)] = &[
        (0x0fa8, 0x8000), (0x0fb0, 0x8142), (0x0fb4, 2), (0x0fc0, 1), (0x0fc4, 1),
        (0x0fd8, 1), (0x0fdc, 1), (0x0fe4, 1), (0x0fec, 24_000), (0x0ff0, 1),
        (0x0ff4, 8), (0x0ffc, 1), (0x1000, 1), (0x1004, 1), (0x1020, 0x1f),
        (0x1040, 0x0780_0004), (0x1044, 12), (0x1050, 1), (0x1054, 1), (0x1068, 0x31),
        (0x1088, 1), (0x10a4, 10), (0x10a8, 1), (0x10d4, 0x17), (0x10d8, 5),
        (0x10dc, 10), (0x10e0, 12),
        (0x2660, 4), (0x2664, 6), (0x2668, 3), (0x266c, 7), (0x2670, 7),
        (0x2684, 8), (0x268c, 1), (0x26a8, 0x18_0000),
        (0x2710, 1), (0x2714, 150), (0x2718, 5000), (0x2724, 1), (0x272c, 1),
        (0x27e0, 1), (0x27e4, 1), (0x280c, 1000), (0x2814, 1),
        (0x283c, 0x1_0000), (0x2840, 0x1_0000), (0x3ed8, u32::MAX), (0x3ef0, u32::MAX),
    ];

    /// Firmware VA of the random auxiliary token inside `AUXILIARY_PAGE`.
    pub(crate) const AUXILIARY_TOKEN_VA: u64 = 0xffff_fc20_c079_3fac;

    pub(crate) const SHARED_EXEC: u64 = 0x0080_0000_0000_044b;
    pub(crate) const SHARED_UXN: u64 = 0x00c0_0000_0000_044b;
    pub(crate) const NORMAL_UXN: u64 = 0x00c0_0000_0000_0443;
    pub(crate) const ALIAS_EXEC: u64 = 0x0080_0000_0000_0c8b;
    pub(crate) const ALIAS_UXN: u64 = 0x00c0_0000_0000_0c8b;

    #[rustfmt::skip]
    pub(crate) const BOOT_RAM: &[(u64, usize, u64)] = &[
        (0xffff_fc20_0002_0000, 94, SHARED_UXN),
        (0xffff_fc20_001a_0000, 1, SHARED_EXEC), (0xffff_fc20_001a_8000, 1, SHARED_EXEC),
        (0xffff_fc20_001b_0000, 1, SHARED_EXEC), (0xffff_fc20_001b_8000, 1, SHARED_EXEC),
        (0xffff_fc20_001c_0000, 1, SHARED_UXN), (0xffff_fc20_001c_8000, 1, SHARED_UXN),
        (0xffff_fc20_001d_0000, 1, SHARED_UXN), (0xffff_fc20_015d_8000, 1, SHARED_EXEC),
        (0xffff_fc20_015e_0000, 1, SHARED_UXN), (0xffff_fc20_015e_8000, 1, SHARED_UXN),
        (0xffff_fc20_015f_0000, 1, SHARED_UXN),
        (0xffff_fc20_c001_8000, 37, NORMAL_UXN), (0xffff_fc20_c00b_0000, 129, NORMAL_UXN),
        (0xffff_fc20_c02b_8000, 38, NORMAL_UXN), (0xffff_fc20_c035_8000, 61, NORMAL_UXN),
        (0xffff_fc20_c045_0000, 85, NORMAL_UXN), (0xffff_fc20_c05a_8000, 1, NORMAL_UXN),
        (0xffff_fc20_c05b_0000, 1, NORMAL_UXN), (0xffff_fc20_c05b_8000, 2, NORMAL_UXN),
        (0xffff_fc20_c05c_8000, 3, NORMAL_UXN), (0xffff_fc20_c05d_8000, 3, NORMAL_UXN),
        (0xffff_fc20_c05e_8000, 4, NORMAL_UXN), (0xffff_fc20_c060_0000, 7, NORMAL_UXN),
        (0xffff_fc20_c062_0000, 1, NORMAL_UXN), (0xffff_fc20_c062_8000, 1, NORMAL_UXN),
        (0xffff_fc20_c063_0000, 13, NORMAL_UXN), (0xffff_fc20_c066_8000, 50, NORMAL_UXN),
        (0xffff_fc20_c073_8000, 13, NORMAL_UXN), (0xffff_fc20_c077_0000, 4, NORMAL_UXN),
        (0xffff_fc20_c078_8000, 10, NORMAL_UXN), (0xffff_fc20_c07b_8000, 1, NORMAL_UXN),
        (0xffff_fc20_c07c_8000, 3, NORMAL_UXN), (0xffff_fc20_c07d_8000, 1, NORMAL_UXN),
        (0xffff_fc20_c07e_8000, 2, NORMAL_UXN), (0xffff_fc20_c07f_8000, 2, NORMAL_UXN),
        (0xffff_fc20_c080_0000, 2, NORMAL_UXN), (0xffff_fc20_c080_8000, 2, NORMAL_UXN),
        (0xffff_fc20_c081_0000, 2, NORMAL_UXN), (0xffff_fc20_c082_0000, 2, NORMAL_UXN),
        (0xffff_fc20_c082_8000, 2, NORMAL_UXN), (0xffff_fc20_c083_0000, 2, NORMAL_UXN),
        (0xffff_fc20_c083_8000, 2, NORMAL_UXN), (0xffff_fc20_c084_8000, 2, NORMAL_UXN),
        (0xffff_fc20_c085_0000, 2, NORMAL_UXN), (0xffff_fc20_c085_8000, 2, NORMAL_UXN),
        (0xffff_fc20_c086_0000, 2, NORMAL_UXN), (0xffff_fc20_c087_0000, 2, NORMAL_UXN),
        (0xffff_fc20_c088_0000, 8, NORMAL_UXN),
    ];

    #[rustfmt::skip]
    pub(crate) const BOOT_ALIASES: &[(u64, u64, usize, u64)] = &[
        (0x72_0000_0000, 0xffff_fc20_c001_8000, 37, ALIAS_EXEC),
        (0x72_0009_8000, 0xffff_fc20_c00b_0000, 129, ALIAS_EXEC),
        (0x72_002a_0000, 0xffff_fc20_c02b_8000, 38, ALIAS_EXEC),
        (0x72_0034_0000, 0xffff_fc20_c035_8000, 61, ALIAS_EXEC),
        (0x72_0183_8000, 0xffff_fc20_015e_8000, 1, ALIAS_UXN),
        (0x72_0184_0000, 0xffff_fc20_015f_0000, 1, ALIAS_UXN),
        (0x72_0184_8000, 0xffff_fc20_c07f_8000, 8, ALIAS_UXN),
        (0x72_0187_0000, 0xffff_fc20_c082_0000, 8, ALIAS_UXN),
        (0x72_0189_8000, 0xffff_fc20_c084_8000, 8, ALIAS_UXN),
        (0x72_018c_0000, 0xffff_fc20_c088_0000, 8, ALIAS_UXN),
    ];

    /// Compact descriptor for one seeded firmware boot page.
    pub(crate) struct BootPageSeed {
        pub(crate) va: u64,
        pub(crate) size: usize,
        pub(crate) u32s: &'static [(usize, u32)],
        pub(crate) u64s: &'static [(usize, u64)],
        pub(crate) fill_scale_102: Option<(usize, usize)>,
        pub(crate) fill_i16_max: Option<(usize, usize)>,
    }

    #[rustfmt::skip]
    pub(crate) const BOOT_PAGE_SEEDS: &[BootPageSeed] = &[
        // Primary status fwctl channel pointers (0xffff_fc20_0002_4000).
        BootPageSeed {
            va: 0xffff_fc20_0002_4000,
            size: 0x0e10,
            u32s: &[],
            u64s: &[(0x0e00, 0xffff_fc20_001c_0000), (0x0e08, 0xffff_fc20_001c_0040)],
            fill_scale_102: None,
            fill_i16_max: None,
        },
        // Primary power/thermal policy block (0xffff_fc20_0002_c000).
        BootPageSeed {
            va: 0xffff_fc20_0002_c000,
            size: 0x3158,
            u32s: &[
                (0x0c54, 6), (0x0c64, 1), (0x2a54, 1), (0x2a5c, 1),
                (0x2a90, 0x1f), (0x2a94, 0x3e0a_3d71), (0x2a98, 0x401a_e148), (0x2a9c, 40), (0x2aa0, 1),
                (0x2b48, 11_000), (0x2b4c, 8000), (0x2b58, 0x4198_0000), (0x2b5c, 0x3d0f_5c28),
                (0x2b70, 9900), (0x2b74, 200), (0x2b88, 0x42c8_0000), (0x2b8c, 0x43c8_0000), (0x2b90, 200),
                (0x2ba8, 1), (0x2bac, 24_240), (0x2bb0, 0x3e80_0000), (0x2bb4, 0x3f99_999a), (0x2bd8, 14),
                (0x2c40, 1), (0x2c48, 1), (0x2c4c, 2), (0x2c50, 1), (0x2c54, 1), (0x2c58, 1), (0x2c5c, 1),
                (0x3020, 1), (0x3024, 700), (0x3028, 10), (0x302c, 3500), (0x3030, 1000), (0x3034, 3000), (0x3038, 5000),
                (0x306c, 1), (0x3070, 4), (0x307c, 8000), (0x3080, 200), (0x3084, 4000), (0x3088, 300),
                (0x308c, 2000), (0x3090, 300), (0x3094, 1000), (0x3098, 300),
                (0x30a0, 1), (0x30a4, 0x4170_0000), (0x30a8, 0x40a0_0000), (0x30ac, 32), (0x30b0, 1200), (0x30c0, 1100),
                (0x3114, 200_000), (0x311c, 8), (0x3124, 2), (0x314c, 1),
            ],
            u64s: &[(0x2a60, 0xffff_fc20_0002_f14c), (0x3150, 0xffff_fc20_0002_ea5c)],
            fill_scale_102: None,
            fill_i16_max: None,
        },
        // Secondary status calibration page (0xffff_fc20_0019_4000).
        BootPageSeed {
            va: 0xffff_fc20_0019_4000,
            size: 0x3794,
            u32s: &[
                (0x3750, 2), (0x3754, 1), (0x376c, 1), (0x3770, 1),
                (0x3780, 1), (0x378c, 1), (0x3790, 6250),
            ],
            u64s: &[],
            fill_scale_102: None,
            fill_i16_max: None,
        },
        // RegionC global configuration page (0xffff_fc20_001a_0000).
        BootPageSeed {
            va: 0xffff_fc20_001a_0000,
            size: 0x0e78,
            u32s: &[
                (0x0024, 3000), (0x0030, 1), (0x0034, 1), (0x0038, 1), (0x0040, 120),
                (0x0058, 0x0028_ffff), (0x005c, 0xffff), (0x0060, 0x1_0000), (0x0064, 0x1_0000),
                (0x0068, 0x78_0000), (0x006c, 0x1_0000), (0x0078, 0x1_0000),
                (0x007c, 0x3_0000), (0x0080, 0x1_0000), (0x0090, 1),
                (0x009c, 24_240), (0x00a0, 1200), (0x00a4, 1200), (0x00b0, 1200),
                (0x07dc, 1250), (0x07e0, 0x3f80_0000), (0x07e4, 0x3f4c_cccd), (0x07e8, 0x3e4c_cccd),
                (0x07ec, 0x3f66_6666), (0x07f0, 0x3dcc_cccd), (0x07f4, 0x3e80_0000), (0x07f8, 0x3f33_3333),
                (0x07fc, 0x3f66_6666), (0x0800, 6), (0x0804, 1), (0x0808, 1), (0x080c, 100), (0x0810, 100),
                (0x09b0, 40), (0x09b4, 10), (0x09b8, 250), (0x09bc, 1), (0x09c0, 0x333),
                (0x09d0, 2), (0x09d4, 40), (0x09d8, 5), (0x09e0, 40), (0x09e4, 50), (0x09e8, 1), (0x09f0, 50),
                (0x0e20, 250), (0x0e34, 0x100), (0x0e70, 0x300), (0x0e74, 0x100),
            ],
            u64s: &[],
            fill_scale_102: None,
            fill_i16_max: None,
        },
        // Power controller lower page (0xffff_fc20_c078_c000).
        BootPageSeed {
            va: 0xffff_fc20_c078_c000,
            size: 0x3fd8,
            u32s: &[
                (0x1384, 200_000), (0x1388, 200_000), (0x1390, 4), (0x1394, 0x3f80_0000),
                (0x13ac, 1), (0x13b0, 1), (0x13c0, 100), (0x13c4, 1), (0x13c8, 1200), (0x13d0, 100),
                (0x13e0, 4), (0x13e4, 0x3f80_0000), (0x13ec, 1), (0x13f0, 1),
                (0x1400, 100), (0x1404, 1), (0x1408, 1200), (0x1410, 100),
                (0x141c, 1), (0x1420, 1), (0x1424, 1), (0x1428, 1),
                (0x1d48, 625), (0x1d54, 0x3f7f_2e9f), (0x1d5c, 0x3b51_6154), (0x1d64, 0x3ca5_9586),
                (0x1d70, 0x46bd_6000), (0x1d74, 0x40a9_0fe4), (0x1d7c, 0xbd4a_c5b4),
                (0x1d80, 40), (0x1d84, 1200), (0x1d88, 1200), (0x1d94, 24_240), (0x1dc8, 1200),
                (0x1e00, 8), (0x1e0c, 0x3f00_0000), (0x1e14, 0x3f00_0000), (0x1e1c, 0x3f99_999a),
                (0x1e28, 0x4780_0000), (0x1e2c, 0x3e80_0000), (0x1e38, 40), (0x1e3c, 1200),
                (0x1e4c, 24_240), (0x1e58, 16), (0x1e60, 384_000),
                (0x1eb8, 75), (0x1ec0, 90), (0x1ec4, 50), (0x1ec8, 6), (0x1ecc, 1), (0x1ed0, 6), (0x1ed4, 1),
                (0x1edc, 0x3f4c_cccd), (0x1ee0, 0x3f7e_b852), (0x1ee4, 0x3e4c_cccd), (0x1ee8, 0x3ba3_d70a),
                (0x1eec, 0x3f14_4b3c), (0x1ef0, 0x3f14_4b3c), (0x1ef8, 0x42be_0000),
                (0x1efc, 0x4029_eb85), (0x1f00, 0x4029_eb85), (0x1f04, 0x4139_435e),
                (0x1f08, 100), (0x1f0c, 1200), (0x1f10, 100), (0x1f1c, 74), (0x1f24, 1), (0x1f50, 100),
                (0x1f70, 0x401), (0x1f74, 0x6400), (0x1f7c, 0x1f_4000), (0x1f80, 0xc800),
                (0x1f84, 0xfa000), (0x1f88, 0x1_2c00), (0x1f8c, 0x7_d000), (0x1f90, 0x1_2c00),
                (0x1f94, 0x3_e800), (0x1f98, 0x1_2c00), (0x1f9c, 0x100), (0x1ff4, 1),
                (0x3628, 0x4780_0000), (0x362c, 0x42c8_0000), (0x3630, 0x4496_0000), (0x3634, 1578),
                (0x3648, 100), (0x3650, 0x42c8_0000), (0x3654, 1200), (0x365c, 0x3f4c_cccd), (0x3660, 0x3e4c_cccd),
                (0x36a0, 0xdcdc_fbfa), (0x36a8, 8000), (0x36b0, 4), (0x36c4, 0x3f80_0000),
                (0x36cc, 0x3d0f_5c28), (0x36d8, 0x4780_0000), (0x36dc, 0x4198_0000),
                (0x36e8, 40), (0x36ec, 1200), (0x36f0, 1200), (0x36fc, 11_000), (0x3730, 1200),
                (0x3948, 2), (0x394c, 0x4200_0006),
                (0x3b60, 0xb852_0000), (0x3b64, 0x3f7e), (0x3b68, 0xd70a_0000), (0x3b6c, 0x3ba3),
                (0x3b74, 0x43c8), (0x3b80, 0x4780), (0x3b84, 0x42c8), (0x3b8c, 0x0384_bac8),
                (0x3b90, 0x04b0_0000), (0x3b94, 0x03e8_0000), (0x3b9c, 0x8000_0000), (0x3ba0, 0x26ac_453b),
                (0x3bd4, 0x04b0_0000), (0x3bf0, 0x00c8_0000), (0x3ca8, 1200), (0x3cbc, 1),
                (0x3d08, 0x0001_0001), (0x3d0c, 0x2_0000), (0x3d24, 0x023f_0000), (0x3d28, 0x1_0000),
                (0x3d2c, 0x1_0000), (0x3d44, 0x0240_0000), (0x3d48, 0x1_0000), (0x3d4c, 0x1_0000),
                (0x3d64, 0x0241_0000), (0x3e10, 0x64_0000), (0x3e18, 1),
                (0x3e20, 24_240), (0x3e24, 24_240), (0x3e28, 24_240),
                (0x3e38, 0x3f80_0000), (0x3e3c, 4), (0x3e40, 8), (0x3e44, 192_000),
                (0x3f14, 124), (0x3f20, 0x3f77_bdef), (0x3f28, 0x3d04_2108), (0x3f30, 0x3e0a_3d71),
                (0x3f3c, 0x4780_0000), (0x3f40, 0x401a_e148), (0x3f4c, 40), (0x3f50, 1200), (0x3f54, 1200),
                (0x3f5c, 0x46bd_6000), (0x3f60, 24_240), (0x3f6c, 248), (0x3f74, 5_952_000),
                (0x3f94, 1200), (0x3fd4, 1),
            ],
            u64s: &[],
            fill_scale_102: Some((0x1450, PSTATES)),
            fill_i16_max: Some((0x3027, 16 * 32)),
        },
        // Power controller upper / auxiliary page (0xffff_fc20_c079_0000).
        BootPageSeed {
            va: 0xffff_fc20_c079_0000,
            size: 0x3ffc,
            u32s: &[
                (0x00a4, 50), (0x00a8, 1), (0x00b0, 0x3f63_8e39), (0x00b4, 0x3f2a_aaab),
                (0x00b8, 0x3de3_8e39), (0x00bc, 0x3eaa_aaab), (0x00c0, 0xbecc_cccd), (0x00c4, 0xbf4c_cccd),
                (0x00cc, 0x4780_0000), (0x00d0, 0xc0a0_0000), (0x00d4, 0xc0a0_0000),
                (0x00dc, 100), (0x00e0, 1200), (0x00e4, 100), (0x00ec, 0x45fa_0000), (0x00f0, 1400),
                (0x00f8, 14), (0x00fc, 72), (0x0100, 24), (0x0104, 1_728_000), (0x010c, 576_000),
                (0x0118, 0x4780_0000), (0x0140, 8000), (0x0144, 4), (0x0148, 2500), (0x014c, 600),
                (0x0150, 2), (0x0154, 4), (0x0158, 50), (0x0188, 0x4780_0000), (0x0198, 40), (0x019c, 1200),
                (0x0268, 1), (0x026c, 1), (0x0288, 10), (0x029c, 3500), (0x02a0, 1000), (0x02a4, 3000), (0x02a8, 5000),
                (0x034c, 1200), (0x0350, 1200), (0x0354, 700), (0x0358, 32), (0x0360, 1),
                (0x037c, 4), (0x0388, 0x3f78_0000), (0x0390, 0x3d00_0000), (0x0398, 0x40a0_0000),
                (0x03a4, 0x4780_0000), (0x03a8, 0x4170_0000), (0x03b4, 1100), (0x03b8, 1200), (0x03bc, 1200),
                (0x03c8, 1200), (0x03fc, 1200), (0x0444, 0x42c8_0000), (0x0458, 0xdcdc_fbfa),
                (0x0460, 125), (0x0464, 1), (0x10d0, 0xdcdc_fbfb), (0x10d8, 1),
                (0x30dc, 0x41c8_0000), (0x30e0, 0x41c8_0000),
                (0x3878, u32::from_be_bytes(*b"g0TR")), (0x38b8, 1),
                (0x38f8, u32::from_be_bytes(*b"RCFL")), (0x38fc, u32::from_be_bytes(*b"GXFL")),
                (0x3908, u32::from_be_bytes(*b"GXLP")), (0x3918, 1), (0x3ff8, 1),
            ],
            u64s: &[(0x10c8, 0xffff_fc20_0019_77c0), (0x3870, 0xffff_fc20_c07b_8000)],
            fill_scale_102: None,
            fill_i16_max: None,
        },
        // Auxiliary DVFS ceiling limits (0xffff_fc20_c079_4000).
        BootPageSeed {
            va: 0xffff_fc20_c079_4000,
            size: 0x0134,
            u32s: &[
                (0x0004, 0x4334_0000), // 180.0f
                (0x0044, 0x450b_8000), // 2232.0f
                (0x0084, 0x432a_0000), // 170.0f
                (0x0130, 6250),
            ],
            u64s: &[],
            fill_scale_102: None,
            fill_i16_max: None,
        },
        // Auxiliary sensor descriptor page (0xffff_fc20_c07b_8000).
        BootPageSeed {
            va: 0xffff_fc20_c07b_8000,
            size: 0x000c,
            u32s: &[(0x0000, u32::from_be_bytes(*b"g0TR")), (0x0004, 0x001d_0001), (0x0008, 0x1401)],
            u64s: &[],
            fill_scale_102: None,
            fill_i16_max: None,
        },
    ];

    /// Materialize one [`BootPageSeed`] into caller-owned zeroed staging buffer `out`.
    pub(crate) fn encode_boot_page(seed: &BootPageSeed, out: &mut [u8]) {
        out[..seed.size].fill(0);
        if let Some((off, count)) = seed.fill_scale_102 {
            for i in 0..count {
                put_u32(out, off + i * 4, 0x3f82_8f5c);
            }
        }
        if let Some((off, count)) = seed.fill_i16_max {
            for i in 0..count {
                out[off + i * 2] = 0xff;
                out[off + i * 2 + 1] = 0x7f;
            }
        }
        for &(off, val) in seed.u32s {
            put_u32(out, off, val);
        }
        for &(off, val) in seed.u64s {
            put_u64(out, off, val);
        }
    }
}

/// Default SGX physical MMIO base address on `T8142` (verified via DT `reg`).
pub(crate) const SGX_PHYS_BASE: u64 = 0x5_8000_0000;

/// M5 (`G17G`) `ctx0` alias base (`0x72_0000_0000`, vs `0x70_0000_0000` on G16/G17P).
pub(crate) const CTX0_ALIAS_BASE: u64 = 0x72_0000_0000;

/// Reserved single page immediately above the 4 GiB USC heap for kernel-owned
/// M5 native CDM STOP drain commands (excluded from userspace VA allocations).
pub(crate) const RESERVED_DRAIN_PAGE_VA: u64 = 0x101_0000_0000;

/// Device-wide boot compute operand ring VA (`FW_VA_BASE + 0x015f_0000`).
pub(crate) const BOOT_COMPUTE_OPERAND_RING_VA: u64 = layout::FW_VA_BASE + 0x015f_0000;

/// M5 (`G17G`) macOS `27.3` `InitRoot` / `MainConfig` / `HwData` layout constants.
pub(crate) mod init_layout {
    pub(crate) const INITDATA_VERSION_27_3: [u32; 4] = [0x04c0, 0x83a4, 0x6339, 0x0c8b];
    pub(crate) const ROOT_PRIMARY_OFFSET: usize = 0x1a_8000;
    pub(crate) const ROOT_SECONDARY_OFFSET: usize = 0x1b_0000;
    pub(crate) const REGION_A_OFFSET: usize = 0x1b_8000;
    pub(crate) const REGION_C_OFFSET: usize = 0x1a_0000;
    pub(crate) const STATUS_A_PRIMARY_OFFSET: usize = 0x2_f180;
    pub(crate) const STATUS_A_SECONDARY_OFFSET: usize = 0xe_3440;
    pub(crate) const STATUS_B_OFFSET: usize = 0x2_0340;
    pub(crate) const HWDATA_OFFSET: u64 = 0xc078_8000;
    pub(crate) const MAIN_PRIMARY_OFFSET: usize = 0x1_eec0;
    pub(crate) const MAIN_SECONDARY_OFFSET: usize = 0x2_3380;
    pub(crate) const HWDATA_SIZE: usize = 0x3ef4;
    pub(crate) const MMIO_TABLE_SLOTS: usize = 59;
}

/// M5 (`G17G`) scheduled direct profile (macOS `27.3`, 2-stage boot, upper-root render, drains).
pub(crate) const SCHEDULED_PROFILE_G17G: ScheduledProfile = ScheduledProfile {
    codec: CODEC_G17G,
    native_mesh: Some(crate::hw::NativeMeshSpec {
        payload_size: 0x8_0000,
        payload_align: 0x2_0000,
        flist_resource_class: 0,
        flist_page_scale: 0,
        use_compact_va: false,
    }),
    compute_unit_flags: crate::fw::compute::COMPUTE_FLAG_NEURAL | crate::fw::compute::COMPUTE_FLAG_RT,
    kick_mode: ScheduledKickMode::PlainDoorbell,
    framing: ScheduledFraming::DirectWithEventSignal,
    completion_mode: ScheduledCompletionMode::DirectRingAndTimestampEcho,
    grid_alloc: GridAllocSpec {
        render_max_grid: 32,
        // Grid 0 is not usable for render events on M5 (native render layouts start at 1).
        render_reserved_mask: (1u32 << 0) | (1u32 << 4),
        compute_min_grid: 32,
        // The compute work record encodes the receiver as `(grid - 32) & 0x3f`, so only 64
        // compute grids are distinguishable.
        compute_max_grid: 96,
        pb_slot_per_render_pair: false,
        render_extra_grids: (0, 0),
    },
    save_span: 0x0800_0000,
    save_stride: 0x8_0000,
    save_size: 0x7_8000,
    save_slot_count: 256,
    robustness_extra_page: true,
    compute_state_span: 0x2_0000,
    fixed_save_area_offset: Some(0x1000_0000),
    compute_support_control: 0xb100_0001,
    compute_support_flags: 0x101,
    compute_support_kind: 0x66,
    compute_support_phase: 2,
    compute_dispatch_uses_slot_va: true,
    compute_queue_sub_from_ordinal: true,
    compute_identity_base: 0x0000_00c8_0100_00d1,
    compute_identity_step: 0x0000_0002_0000_001f,
    compute_gate_zero: true,
    render_timeout_word: 0xffff,
    render_fr_primary_trim: 2,
    render_work_record_ready: false,
    render_uses_global_ordinal: false,
    render_scheduler_hint: 0,
    render_ta_ts_end_separate: true,
    render_fw_user_timestamps: true,
    render_ctrl_waits_rx: false,
    drain_control_before_render: true,
    render_needs_drain: false,
    close_context_opcode: None,
    slot_pool_depth: 64,
    render_lane_reuse_ignores_priority: true,
    compute_event_grid_bias: 32,
    compute_support_mirrors_active_counter: true,
    compute_wrapper_mode: ComputeWrapperMode::DirectIncrementingOrdinal,
    merge_work_record_on_wrap_reuse: false,
};

/// M5 (`G17G`) operand pool specification: shared device-wide compute ring (`11 × 2 MiB`)
/// + per-VM `ttb1` render FList (`18 × 2 MiB`).
pub(crate) const OPERAND_SPEC_G17G: OperandPoolSpec =
    OperandPoolSpec::SharedComputeAndUpperRender {
        bank_format: OperandBankFormat::G17GBankTable,
        reserved_boot_banks: 2,
        compute: OperandStageSpec {
            alloc_buffers: 64,
            initial_registered: 64,
            buffer_size: 0x20_0000,
            buffer_stride: 0x20_8000,
            directory_size: 0x40_0000,
            table_flag: 2u64 << 60,
            fixed_vm_offset: Some(0),
            needs_ctrl_registration: false,
            repeat_directory: true,
        },
        render: OperandStageSpec {
            alloc_buffers: 16,
            initial_registered: 16,
            buffer_size: 0x20_0000,
            buffer_stride: 0x20_8000,
            directory_size: 0x40_0000,
            table_flag: 1u64 << 61,
            fixed_vm_offset: Some(0x01aa_0000),
            needs_ctrl_registration: false,
            repeat_directory: true,
        },
    };

/// M5 (`G17G`) 512 KiB TVB blocks in `ttb1`, Pool A = 36, OOM opaque cookie echo.
pub(crate) const TVB_SPEC_G17G: TvbSpec = TvbSpec::Compact(CompactTvbSpec {
    max_pb_slots: 0,
    block_size: 0x8_0000,
    block_stride: 0x8_8000,
    page_size: 0x8000,
    pages_per_block: 16,
    init_blocks: 3,
    max_blocks: 0x05cd,
    page_list_size: 0x1_8000,
    block_list_size: 0x8000,
    gpu_page_list_va: TVB_CONTEXT_BASE + 0x24_0000,
    gpu_aux_va: TVB_CONTEXT_BASE + 0x23_0000,
    gpu_aux_size: 2 * uat::PAGE_SIZE,
    gpu_scene_base_va: TVB_CONTEXT_BASE + 0x22_8000,
    gpu_scene_base_size: 2 * uat::PAGE_SIZE,
    gpu_scene_slots_va: TVB_CONTEXT_BASE + 0x08_8000,
    scene_slot_stride: 0x40,
    initial_block_id: 0x12,
    scene_table_slots: 79,
    cycle_base: 0x22_8000,
    cycle_stride: 0x40,
    scene_slot0_separate: true,
    pool_a_entries: 36,
    ta_status_low_va: TVB_CONTEXT_BASE + 0x08_0000,
    fr_status_low_va: TVB_CONTEXT_BASE + 0x26_0000,
    reserve_pages: 0x1ef0,
    block_id_skip_6: false,
    growth_mode: TvbGrowthMode::FixedStep(10),
    first_grow_maint: false,
    reply_clears_context_word: true,
    reply_echoes_halt_count: false,
    reply_waits_rx: false,
    wait_manager_convergence: false,
    uses_upper_root: true,
    oom_echoes_cookie: true,
    extra_status_low_vas: &[TVB_CONTEXT_BASE + 0x07_8000],
    status_in_primary_root: true,
    extra_control_regions: &[
        (TVB_CONTEXT_BASE + 0x00_4000, 3 * uat::PAGE_SIZE),
        (TVB_CONTEXT_BASE + 0x01_c000, uat::PAGE_SIZE),
        (TVB_CONTEXT_BASE + 0x26_8000, 7 * uat::PAGE_SIZE),
    ],
    scene_record1_word: 1u64 << 32,
    pool_a_hdr_word: 0x50,
    seed_pool_a_ready: true,
    scene_cycle_period: 36,
    seed_scene_active: false,
});

/// M5 (`G17G`) render scratch specification in `ttb1` (3-page deflake + 2-page `aux_fb`).
pub(crate) const SCRATCH_SPEC_G17G: ScratchSpec = ScratchSpec::Compact(CompactScratchSpec {
    deflake_va: TVB_CONTEXT_BASE + 0x29_0000,
    deflake_size: 3 * uat::PAGE_SIZE,
    deflake_offsets: [0x340, 0x40, 0],
    aux_fb_va: TVB_CONTEXT_BASE + 0x29_c000,
    aux_fb_size: 2 * uat::PAGE_SIZE,
    aux_fb_seed: Some((0x480, 0x6000_0000, 0x35b)),
    ta_status_va: TVB_CONTEXT_BASE + 0x08_0000,
    fr_status_va: TVB_CONTEXT_BASE + 0x26_0000,
    maps_status_in_scratch: false,
    tpc_multiplier: 1,
    layered_heapmeta_offset: 0,
    layered_layermeta_after_heapmeta: 0x200,
    uses_upper_root: true,
    cluster_tilemap_splits: 0,
    cluster_meta_size: 0,
});

pub(crate) const DOORBELLS_G17G: DoorbellMap = DoorbellMap {
    work_kick_opcode: 0x0083,
    share_ta_fr_doorbell: false,
    control_kick_msg: 0x0083_0000_0000_0010,
    wakeup_kick_msg: None,
    fwctl_kick_msg: None,
    enable_proc_msg: Some(0x0084_0000_0000_0011),
    start_ctrl_msg: Some(0x0089_0000_0000_0000),
};

/// Boot profile for M5 (`T8142` / `G17G`).
pub(crate) const BOOT_PROFILE_G17G: BootProfile = BootProfile {
    abi: ChipAbi::G17G,
    clusters: 1,
    sgx_phys_base: SGX_PHYS_BASE,
    cdm_save_aux_offsets: [0x1480, 0x1488, 0x1490, 0x1498],
    operand_state_offsets: [0x1_e800, 0x1_f000, 0x0_f405, 0x1_e400, 0x5, 0x0_f000],
    operand_state_bytes: 0x2_0000,
    operand_buffer_size: 0x20_0000,
    operand_buffer_stride: 0x20_8000,
    operand_initial_buffers: 64,
    default_max_power_mw: 0, // Must be supplied by board DT `apple,max-power-milliwatt`.
    fast_die0_limit_temp: 110,
    fast_die0_release_temp: 80,
    firmware_sw_interrupt: None,
    default_active_mcc_mask: 0,
    default_sample_period_ms: 16,
    default_sample_period_aic_clks: 384_000,
    default_gpc_enabled: true,
    region_c_size: 0x1000,
    primary_status_size: g17p::init_layout::PRIMARY_STATUS_SIZE,
    region_c_defaults: g17p::REGION_C_DEFAULTS,
    primary_status_defaults: g17p::PRIMARY_STATUS_DEFAULTS,
    power_spec: PowerSpec::HostDvfsAndPmpPtd(DvfsPmpProfile {
        hwdata_controller_offset: 0x5380,
        hwdata_scale_offset: 0x5f04,
        hwdata_target_offsets: [0x5f08, 0x5f10, 0x5f50],
        telemetry_ps_offset: 0x5380 + 0x2c,
        telemetry_aux_offset: 0x5380 + 0x9c,
        pmp_power_report_bit: 12,
        pmp_dvfs_slot: 2,
        ptd_ps_req_index: 39,
        ptd_ps_ack_index: 47,
        ptd_dvfs_index: 55,
        ptd_read_base: 0x3_803c_0000,
        ptd_update_base: 0x3_803d_0000,
        dcs_base: 0x2_2010_4000,
    }),
    default_max_pstate: (boot_tables::PSTATES - 1) as u32,
    opp_promote_group5_row6: false,
    default_core_mask: None,
    g16_hwdata: None,
};

const COMPAT_G17G: &[[u32; 3]] = &[[27, 3, 0], [27, 2, 98]];

/// Apple M5 (`T8142` / `G17G`) static configuration.
pub(crate) const CHIP_T8142_G17G: ChipConfig = ChipConfig {
    name: "Apple M5 (G17G)",
    chip_id: 0x8142,
    gpu_gen: GpuGen::G17,
    gpu_variant: GpuVariant::G,
    abi: ChipAbi::G17G,
    expected_hw_gen: 0x0b,
    expected_hw_variant: 0x02,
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
    accepted_fw_compats: COMPAT_G17G,
    uat: UatConfig {
        ias: 42,
        oas: 42,
        vm_start: uat::PAGE_SIZE as u64,
        vm_end: (1u64 << 42) - 2 * (uat::PAGE_SIZE as u64),
        vm_kernel_min_size: 0x4000_0000, // 1 GiB
        fw_arena_base: 0xffff_fc22_0000_0000,
        fw_arena_size: 58u64 << 30,
        dummy_unk_page_va: None,
        reserved_user_va: Some((RESERVED_DRAIN_PAGE_VA, uat::PAGE_SIZE as u64)),
        vdm_va_window: Some((TVB_CONTEXT_BASE, TVB_CONTEXT_BASE + (1u64 << 32))),
        reserved_boot_asids: 3,
        upper_root: UpperRootPolicy::PerVmUpperTable {
            full_va_bit: 42,
            rel_va_bit: 39,
        },
        usc_base: UscBasePolicy::Fixed(layout::USC_EXEC_BASE),
        needs_handoff_dekker: false,
        ctx0_alias_base: Some(CTX0_ALIAS_BASE),
        compact_dynamic_size: 0x0700_0000,
        has_compact_high_overflow: true,
        secondary_l0_mirror: true,
    },
    doorbells: DOORBELLS_G17G,
    timestamp: TimestampSpec::HostTickWriteback {
        tick_hz: 24_000_000,
    },
    operand_pool: OPERAND_SPEC_G17G,
    tvb: TVB_SPEC_G17G,
    scratch: SCRATCH_SPEC_G17G,
    scheduled: Some(&SCHEDULED_PROFILE_G17G),
    microseq: None,
    boot_profile: &BOOT_PROFILE_G17G,
    alternate_variants: &[],
};

// ============================================================================
// M5 (`T8142` / `G17G`) wire codec (macOS 27.3 ABI)
// ============================================================================

/// M5 (`G17G`) unaligned 100-byte (`0x64`) operand support descriptor encoder.
///
/// Stores `directory` at unaligned `+0x14` with `0x0008_0000_0000_0000 | (dir >> 32)`
/// at `+0x18`, MiB counts shifted `<< 40` at `+0x20`/`+0x28`, `table` at `+0x30`,
/// `cursor` at `+0x48`, and `state` at `+0x4c`.
pub(crate) fn write_g17g_operand_support(
    out: &mut [u8; 0x64],
    directory: u64,
    table: u64,
    state: u64,
    resource_mib: u32,
    cursor: u32,
    kind: u32,
) -> Result<(), WireError> {
    let rec = crate::fw::render::OperandSupport::for_g17g(
        1,
        0,
        kind,
        2,
        0,
        directory,
        table,
        state,
        resource_mib,
        cursor,
    )?;
    out.copy_from_slice(rec.as_bytes());
    Ok(())
}

fn build_compute_program_g17g(
    profile: &BootProfile,
    p: &ComputeProgramParams,
) -> Result<ComputeProgram, WireError> {
    let (save_aux, op, ctx_tag) = validate_compute_params(profile, p, true)?;
    let registers: [RegisterWrite; 44] = [
        (gpu_reg::CDM_SAVE_AREA_BASE, p.save_area_va),
        (gpu_reg::CDM_CTRL_STREAM_BASE, p.cdm_stream_va),
        (gpu_reg::CDM_SAVE_AUX_0, save_aux[0]),
        (gpu_reg::CDM_SAVE_AUX_1, save_aux[1]),
        (gpu_reg::CDM_SAVE_AUX_2, save_aux[2]),
        (gpu_reg::CDM_SAVE_AUX_3, save_aux[3]),
        (gpu_reg::USC_EXEC_BASE_COMPUTE, p.usc_exec_base.unwrap_or(0)),
        (gpu_reg::COMPUTE_HELPER_BINARY, p.helper_binary_va),
        (gpu_reg::COMPUTE_HELPER_DATA, p.helper_data_va),
        (gpu_reg::COMPUTE_HELPER_CONFIG, p.helper_config),
        (gpu_reg::CDM_CONTROL, CDM_CONTROL_START),
        (gpu_reg::CDM_TILE_CTRL, 0x54b),
        (
            gpu_reg::COMPUTE_DISPATCH_FLAGS,
            COMPUTE_DISPATCH_FLAGS_DEFAULT,
        ),
        (gpu_reg::COMPUTE_PIPELINE_MODE, 0x00f5_0040_0020),
        (gpu_reg::CDM_SCHED_CONFIG, CDM_SCHED_CONFIG_DEFAULT),
        (gpu_reg::COMPUTE_CACHE_CONFIG, COMPUTE_CACHE_CONFIG_DEFAULT),
        (gpu_reg::CDM_AUX_0, 0),
        (gpu_reg::CDM_AUX_1, 0),
        (gpu_reg::CDM_AUX_2, 0),
        (gpu_reg::CDM_AUX_3, 0),
        (gpu_reg::CDM_AUX_4, 0),
        (gpu_reg::CDM_AUX_5, 0),
        (gpu_reg::CDM_CACHE_CTRL, 0),
        (gpu_reg::CDM_MEM_CTRL, 0),
        (gpu_reg::CDM_THREADGROUP_CTRL, CDM_THREADGROUP_CTRL_DEFAULT),
        (gpu_reg::CDM_AUX_6, 0),
        (
            gpu_reg::CDM_PREEMPT_WATERMARK,
            CDM_PREEMPT_WATERMARK_DEFAULT,
        ),
        (gpu_reg::DISPATCH_IDENTITY_CDM, p.dispatch_identity),
        (gpu_reg::DISPATCH_IDENTITY_USC, p.dispatch_identity),
        (gpu_reg::DISPATCH_IDENTITY_SCHED, p.dispatch_identity),
        (gpu_reg::CDM_BARRIER, 0),
        (gpu_reg::CONTEXT_WORK_TAG_0, ctx_tag),
        (gpu_reg::CONTEXT_WORK_TAG_1, ctx_tag),
        (gpu_reg::COMPUTE_EXECUTION_GATE, p.execution_gate),
        (gpu_reg::COMPUTE_ROBUSTNESS_BUF, p.robustness_buf_va | 1),
        (gpu_reg::OPERAND_STATE_A, op[0]),
        (gpu_reg::OPERAND_STATE_B, op[1]),
        (gpu_reg::OPERAND_RING_0, op[2]),
        (gpu_reg::OPERAND_RING_1, op[3]),
        (gpu_reg::OPERAND_RING_2, op[4]),
        (gpu_reg::OPERAND_RING_3, op[5]),
        (gpu_reg::CDM_BARRIER, 0),
        (gpu_reg::CDM_CONTROL, CDM_CONTROL_COMMIT),
        (gpu_reg::COMPUTE_PIPELINE_MODE, COMPUTE_PIPELINE_MODE_COMMIT),
    ];
    let mut out = [(0u32, 0u64); MAX_COMPUTE_PROGRAM_REGS];
    if !p.neural_unit && p.rt.is_none() {
        out[..registers.len()].copy_from_slice(&registers);
        return Ok(ComputeProgram::from_parts(out, registers.len()));
    }
    let mut n = 0;
    if p.rt.is_some() {
        out[n] = (RT_UNIT_ENABLE_FRONT, 1);
        n += 1;
    }
    if p.neural_unit {
        out[n] = (NEURAL_UNIT_ENABLE_FRONT, 1);
        n += 1;
    }
    for &(reg, mut value) in registers.iter() {
        if let Some(rt) = p.rt {
            let slots_s = if rt.rt_slots_param != 0 {
                u64::from(rt.rt_slots_param & 0xff)
            } else {
                0x60
            };
            match reg {
                gpu_reg::CDM_TILE_CTRL => value |= RT_TILE_CTRL_BIT,
                gpu_reg::CDM_MEM_CTRL => value = u64::from(rt.rt_mem_ctrl),
                gpu_reg::CDM_THREADGROUP_CTRL => {
                    value = if rt.ray_record_param != 0 {
                        u64::from(rt.ray_record_param)
                    } else {
                        CDM_THREADGROUP_CTRL_DEFAULT
                    };
                }
                gpu_reg::CDM_AUX_6 => value = u64::from(rt.rt_mem_bytes),
                gpu_reg::CDM_CACHE_CTRL => value = u64::from(rt.rt_mem_pages_ctrl),
                gpu_reg::CDM_AUX_2 => value = rt.table_base,
                gpu_reg::CDM_AUX_3 => value = u64::from(rt.table_prefix_ctrl),
                gpu_reg::CDM_AUX_0 => {
                    value = if rt.table_lib_base != 0 {
                        (8u64 << 48) | (rt.table_lib_base & 0x0000_ffff_ffff_ffff)
                    } else {
                        0
                    };
                }
                gpu_reg::CDM_AUX_1 => value = u64::from(rt.table_lib_ctrl),
                gpu_reg::CDM_AUX_4 => value = rt.default_stub,
                gpu_reg::CDM_AUX_5 => value = u64::from(rt.default_attr) << 32,
                gpu_reg::CDM_PREEMPT_WATERMARK => {
                    value = RT_UNIT_WATERMARK_BIT | (slots_s << 16);
                }
                _ => {}
            }
        }
        if p.neural_unit && reg == gpu_reg::CDM_PREEMPT_WATERMARK {
            value |= NEURAL_UNIT_WATERMARK_BIT;
        }
        out[n] = (reg, value);
        n += 1;
        if reg == gpu_reg::OPERAND_STATE_B {
            if p.rt.is_some() {
                out[n] = (RT_UNIT_ENABLE_OPERAND, 1);
                n += 1;
            }
            if p.neural_unit {
                out[n] = (NEURAL_UNIT_ENABLE_OPERAND, 1);
                n += 1;
            }
        }
    }
    Ok(ComputeProgram::from_parts(out, n))
}

/// G17G ray-tracing unit enable written first in the compute register list.
const RT_UNIT_ENABLE_FRONT: u32 = 0x17e1;
/// G17G ray-tracing unit enable written right after `OPERAND_STATE_B`.
const RT_UNIT_ENABLE_OPERAND: u32 = 0x17d9;
/// G17G ray-tracing unit bit in `CDM_PREEMPT_WATERMARK`.
const RT_UNIT_WATERMARK_BIT: u64 = 1 << 24;
/// G17G ray-tracing unit enable bit in `CDM_TILE_CTRL` (`0x0d4a1`).
const RT_TILE_CTRL_BIT: u64 = 1 << 18;
/// G17G neural-accelerator unit enable written first in the compute register list.
const NEURAL_UNIT_ENABLE_FRONT: u32 = 0x17f1;
/// G17G neural-accelerator unit enable written right after `OPERAND_STATE_B`.
const NEURAL_UNIT_ENABLE_OPERAND: u32 = 0x17e9;
/// G17G neural-accelerator unit bit in `CDM_PREEMPT_WATERMARK`.
const NEURAL_UNIT_WATERMARK_BIT: u64 = 1 << 25;

fn encode_compute_descriptor_g17g(
    out: &mut [u8],
    p: &ComputeDescriptorParams,
    registers: &[RegisterWrite],
) -> Result<(), WireError> {
    let raw = ComputeDescriptor::encode_common(out, p, registers, true, false, true)?;
    let n = registers.len() as u16;
    raw.counts = [n - 3, n - 1, n - 1, n].map(u16::to_le_bytes);
    raw.primary_count = u32::from(n).to_le_bytes();
    raw.secondary_count = 4u32.to_le_bytes();
    raw.ordinal = (p.sequence as u32).to_le_bytes();
    raw.ordinal_hi = ((p.sequence >> 32) as u32).to_le_bytes();
    raw.support_opcode = 0u16.to_le_bytes();
    raw.support_control = 0xb100_0001u32.to_le_bytes();
    raw.support_flags = 0u32.to_le_bytes();
    raw.support_g17g_flag = [0x80];
    raw.support_kind = 0x66u16.to_le_bytes();
    raw.support_phase = [2];
    raw.support_g17g_tail = [4];
    Ok(())
}

fn encode_compute_work_record_g17g(
    p: &ScheduledComputeRecordParams<'_>,
) -> Result<WorkRecord, WireError> {
    WorkRecord::encode_direct_compute(p, 41, WORK_RECORD_RETIRE_WRAPPED, true)
}

fn encode_render_work_record_g17g(
    p: &RenderRecordParams<'_>,
    pb_slot: u16,
    extra_deps: &[GridDependency],
) -> Result<WorkRecord, WireError> {
    let mut rec = WorkRecord::for_render_with_deps(p, pb_slot, extra_deps)?;
    let is_fragment = matches!(p.stage, Stage::Fragment);
    let locators: &[(u32, u16)] = if is_fragment {
        &[(0xa0, 0x5b), (0x7c0, 0x11), (0xee0, 0x18), (0x1600, 0x0c)]
    } else {
        &[(0x60, 0x53)]
    };
    rec.arrays = [[0; 8]; 4];
    for (slot, &(off, words)) in rec.arrays.iter_mut().zip(locators) {
        let loc = encode_register_locator(p.descriptor_va, off, words)? | (1u64 << 28);
        *slot = loc.to_le_bytes();
    }
    let dep_mask = u32::from_le_bytes([
        rec.dependency_header[0],
        rec.dependency_header[1],
        rec.dependency_header[2],
        rec.dependency_header[3],
    ]);
    let total_deps = dep_mask.count_ones() as usize;
    rec.word_180 = ((1u64 << (2 * total_deps)) / 3).to_le_bytes();
    Ok(rec)
}

fn encode_tib_config_g17g(g: &RenderGeometry) -> u64 {
    g.tib_blocks
}

fn encode_compute_operand_support_g17g(
    _asid: u32,
    _operand_bank: u32,
    directory_va: u64,
    table_va: u64,
    aux_va: u64,
    num_buffers: u32,
    buf_size: usize,
    _dir_size: usize,
) -> Result<EncodedOperandSupport, WireError> {
    let rec = crate::fw::render::OperandSupport::for_g17g(
        1,
        0,
        2,
        2,
        1,
        directory_va,
        table_va,
        aux_va,
        num_buffers * ((buf_size >> 20) as u32),
        num_buffers * 8,
    )?;
    EncodedOperandSupport::from_slice(rec.as_bytes())
}

fn encode_render_operand_support_g17g(
    operand_bank: u32,
    directory_va: u64,
    table_va: u64,
    aux_va: u64,
    allocated_buffers: u32,
    _initial_registered: u32,
) -> Result<EncodedOperandSupport, WireError> {
    let upper = uat::G17G_UPPER_ROOT_BIT;
    let rec = crate::fw::render::OperandSupport::for_g17g(
        2,
        operand_bank,
        2,
        3,
        0,
        upper | directory_va,
        upper | table_va,
        aux_va,
        allocated_buffers * 2,
        allocated_buffers * 8,
    )?;
    EncodedOperandSupport::from_slice(rec.as_bytes())
}

fn build_tiling_program_g17g(p: &TilingProgramParams) -> Result<TilingProgram, WireError> {
    let rel = uat::G17G_REL_UPPER_ROOT_BIT;
    let upper = uat::G17G_UPPER_ROOT_BIT;
    let tilemap_off = compact_offset(p.tilemap_va)? | rel;
    let tpc_off = compact_offset(p.tpc_va)? | rel;
    let heapmeta_off = compact_offset(p.heapmeta_va)? | rel;
    let layermeta_off = compact_offset(p.layermeta_va)? | rel;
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
    let aux_stride = 0x200u64;
    let ta_misc = 0x10c0_8860u64 | if p.geom.samples > 1 { 0x80 } else { 0 };
    let cycle = p.cycle | rel;
    let record_index = p.record_index | rel;

    let mut regs = [(0u32, 0u64); MAX_TILING_PROGRAM_REGS];
    let primary: [RegisterWrite; 77] = [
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
        (0x1c079, layermeta_off),
        (0x1c9d8, layermeta_off),
        (0x10151, 0),
        (0x1c199, 0),
        (0x1c1a1, 0),
        (0x1c1a9, 0),
        (0x1c1b1, 0),
        (0x1c1b9, 0),
        (gpu_reg::TA_TILE_CTRL, 0x4_054b),
        (0x0d419, 0x0000_0002_0000_0001),
        (0x0a5a1, 0x0106_0040_0020),
        (0x1c8f8, ta_misc),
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
        (0x1ca50, p.geom.screen),
        (0x1ca58, p.geom.utile_config),
        (0x1ca60, aux_stride),
        (0x1ca70, p.geom.x_blocks),
        (0x1ca78, p.geom.y_blocks),
        (0x1ca68, p.geom.size2),
        (0x10171, 0x100),
        (0x10169, target_layers),
        (0x1c8e0, u64::MAX),
        (0x1c8e8, u64::MAX),
        (0x1c898, 0x700),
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
        (gpu_reg::TA_AUX_6, 0),
        (0x10799, 0xff_0000),
        (0x1c830, u64::from(p.pb_slot)),
        (0x1ca30, cycle),
        (0x16c39, cycle),
        (0x1c910, record_index),
        (0x1ca10, p.ta_lifecycle),
        (0x014a1, p.ta_lifecycle),
        (0x0a349, p.ta_lifecycle),
        (gpu_reg::TA_BARRIER, 0),
    ];
    let mut len = 0;
    for &(reg, value) in primary.iter() {
        let value = match (reg, p.mesh_payload_va) {
            (gpu_reg::TA_TILE_CTRL, Some(_)) => value | MESH_TA_TILE_CTRL_BIT,
            _ => value,
        };
        regs[len] = (reg, value);
        len += 1;
    }

    let secondary: [RegisterWrite; 9] = [
        (0x10209, p.work_stamp),
        (0x1c9f0, p.work_stamp),
        (0x14320, p.work_stamp),
        (0x14308, p.completion_control),
        (0x14318, upper | p.ta_status_va | 1),
        (0x01740, 1),
        (gpu_reg::TA_BARRIER, 0),
        (0x1c880, d1),
        (0x1c898, 0x701),
    ];
    Ok(TilingProgram::from_parts(regs, len, secondary, 9))
}

/// `TA_TILE_CTRL` bit set for renders whose VDM stream contains native mesh draws.
const MESH_TA_TILE_CTRL_BIT: u64 = 0x40_0000;

fn build_fragment_programs_g17g(p: &FragmentProgramParams) -> FragmentPrograms {
    let upper = uat::G17G_UPPER_ROOT_BIT;
    let rel = uat::G17G_REL_UPPER_ROOT_BIT;
    let g = &p.geom;
    let stencil_clear = u64::from(p.isp_bgobjvals) | 0x300;
    let tile_state = 0x3_717fu64
        | (u64::from(g.utile_width / 16) << 36)
        | (2u64 << 38)
        | (u64::from(g.utile_height / 16) << 40)
        | ((g.tiles_x - 1) << 42)
        | ((g.tiles_y - 1) << 52)
        | if g.layers > 1 { 0x1_0000_0000 } else { 0 };
    let fr_tile_ctrl = 0x4_054bu64
        | ((g.tib_blocks * 2048 / 65536 + 1) << 24)
        | if g.samples > 1 { 1u64 << 32 } else { 0 };

    let heapmeta_u = upper | p.heapmeta_va.saturating_sub(TVB_CONTEXT_BASE);
    let tilemap_u = upper | p.tilemap_va.saturating_sub(TVB_CONTEXT_BASE);
    let layermeta_u = upper | p.layermeta_va.saturating_sub(TVB_CONTEXT_BASE);

    let mut primary = [(0u32, 0u64); MAX_FRAGMENT_PROGRAM_REGS];
    let list: [RegisterWrite; 93] = [
        (0x01739, 0x1),
        (0x10009, g.utile_config),
        (0x15379, p.store_pipeline_bind),
        (0x15381, p.store_pipeline),
        (gpu_reg::FR_STORE_PIPELINE_BIND_B, p.store_pipeline_bind),
        (gpu_reg::FR_STORE_PIPELINE_B, p.store_pipeline),
        (0x15369, p.load_pipeline_bind),
        (0x15371, p.load_pipeline),
        (0x15131, u64::from(p.merge_upper_x)),
        (0x15139, u64::from(p.merge_upper_y)),
        (0x100a1, 0),
        (0x15069, 0),
        (0x15071, 0),
        (0x16058, 0),
        (0x10019, p.ppp_multisamplectl),
        (gpu_reg::FR_MACRO_SIZE_G17G, g.macro_size),
        (0x16030, g.macro_size),
        (gpu_reg::FR_SCREEN_G17G, g.screen),
        (0x10791, 0x2000_00ff_0200),
        (0x16098, heapmeta_u),
        // M5 (`G17G`) reads scissor/depth-bias bases from `FragmentAttachments`
        // rather than FR primary registers `0x15109`/`0x15101`.
        (0x15021, p.aux_fb_flags | 0x10_0000),
        (
            0x15211,
            (u64::from(g.height_px) << 32) | u64::from(g.width_px),
        ),
        (0x15049, AUX_FB_PAGE_COUNT_DEFAULT),
        (0x10051, g.tib_blocks),
        (gpu_reg::FR_TILE_CTRL, fr_tile_ctrl),
        (0x0d429, 0x0000_0002_0000_0001),
        (0x0a5a9, 0x00e3_0040_0020),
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
        (0x16429, tilemap_u),
        (0x16060, layermeta_u),
        (0x16431, (4 * g.size1) << 24),
        (0x10039, p.tile_config),
        (0x16020, 0),
        (0x10069, p.usc_exec_base),
        (0x11821, p.helper_binary_va),
        (0x11829, p.helper_data_va),
        (0x11f79, p.helper_config),
        (0x16451, 0),
        (0x15359, 0),
        (gpu_reg::FR_MISC_CTRL_G17G, 0x8860),
        (0x16461, upper | p.aux_fb_va),
        (0x16090, upper | p.aux_fb_va),
        (0x101e9, 0x1c),
        (0x16068, tile_state),
        (0x1a0a9, 0),
        (0x1a0b1, 0),
        (0x1a079, 0),
        (0x1a081, 0),
        (0x1a0d9, 0),
        (0x1a0e1, 0),
        (0x101c1, 0),
        (0x0d469, 0),
        (0x1a0f9, 0x8),
        (gpu_reg::FR_AUX_6, 0),
        (0x160e0, p.fr_lifecycle),
        (0x01499, p.fr_lifecycle),
        (0x0a341, p.fr_lifecycle),
        (0x1c838, u64::from(p.pb_slot)),
        (0x1ca28, p.cycle | rel),
        (gpu_reg::FR_BARRIER, 0),
        (0x10211, p.work_stamp),
        (0x10420, p.work_stamp),
        (0x14048, p.completion_control),
        (0x14080, upper | p.fr_status_va | 1),
        (0x01731, 0x1),
        (gpu_reg::FR_BARRIER, 0),
        (0x16020, 0x1),
    ];
    primary[..list.len()].copy_from_slice(&list);

    let partial_store: [RegisterWrite; MAX_PARTIAL_STORE_REGS] = [
        (0x15379, p.partial_store_pipeline_bind),
        (0x15381, p.partial_store_pipeline),
        (gpu_reg::FR_STORE_PIPELINE_BIND_B, p.partial_store_pipeline_bind),
        (gpu_reg::FR_STORE_PIPELINE_B, p.partial_store_pipeline),
        (0x10039, p.tile_config | 0x20_0000),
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
    ];

    let partial_resume: [RegisterWrite; MAX_PARTIAL_RESUME_REGS] = [
        (0x15379, p.partial_store_pipeline_bind),
        (0x15381, p.partial_store_pipeline),
        (gpu_reg::FR_STORE_PIPELINE_BIND_B, p.partial_store_pipeline_bind),
        (gpu_reg::FR_STORE_PIPELINE_B, p.partial_store_pipeline),
        (0x15369, p.partial_load_pipeline_bind),
        (0x15371, p.partial_load_pipeline),
        (0x10039, (p.tile_config & 0xffff) | 0x20_0000),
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
    ];

    let partial_load: [RegisterWrite; MAX_PARTIAL_LOAD_REGS] = [
        (0x15369, p.partial_load_pipeline_bind),
        (0x15371, p.partial_load_pipeline),
        (0x10039, (p.tile_config & 0xffff) | 0x20_0000),
        (0x15309, stencil_clear),
        (gpu_reg::FR_STORE_PIPELINE_BIND_B, p.partial_store_pipeline_bind),
        (gpu_reg::FR_STORE_PIPELINE_B, p.partial_store_pipeline),
        (0x15329, p.depth.base),
        (0x153c1, p.depth.comp_base),
        (0x15339, p.stencil.base),
        (0x153d1, p.stencil.comp_base),
        (0x15319, p.zls_ctrl),
        (0x15349, 0x0404_0404),
    ];

    FragmentPrograms::from_parts(
        primary,
        list.len(),
        partial_store,
        17,
        partial_resume,
        24,
        partial_load,
        12,
    )
}

fn encode_tiling_descriptor_g17g(
    out: &mut [u8],
    p: &TilingDescriptorParams,
    program: &TilingProgram,
) -> Result<(), WireError> {
    let raw = TilingDescriptor::encode_common(out, p, program.as_slice())?;
    let n = program.as_slice().len() as u16;
    // Keep `raw.header.pool_slot = p.pb_slot` from `encode_common`: each slot has
    // its own upper-root PB window entry at `0x015e_8000`.
    raw.header.counts = [n + 6, n + 9, n + 9].map(u16::to_le_bytes);
    raw.header.work_index = p.work_index.to_le_bytes();
    raw.header.work_index_hi = 0u32.to_le_bytes();
    raw.primary.count = u32::from(n + 9).to_le_bytes();
    encode_register_array(&mut raw.primary.entries[(n as usize) * 12..], program.secondary());
    raw.meta.tpc =
        (uat::G17G_UPPER_ROOT_BIT | p.tpc_va.saturating_sub(TVB_CONTEXT_BASE)).to_le_bytes();
    raw.meta.g17g_flag = [7];
    raw.tail.next_work = [(p.stamp >> 8) as u8, 0, 0, 0];
    raw.tail.uuid = (p.ta_lifecycle as u32).to_le_bytes();
    raw.tail.queue_ordinal = [p.item_milestone as u8, 0, 0, 0];
    raw.tail.support_opcode = [0];
    let support_aux: u64 = if p.vertex_store_flag {
        0x8d80_0001
    } else {
        0x9080_0001
    };
    raw.tail.support_aux = support_aux.to_le_bytes();
    raw.tail.tail_flags = [2];
    raw.tail.g17g_tail_flag = [4];
    Ok(())
}

fn encode_fragment_descriptor_g17g(
    out: &mut [u8],
    p: &FragmentDescriptorParams,
    progs: &FragmentPrograms,
) -> Result<(), WireError> {
    let tib = encode_tib_config_g17g(&p.prog.geom);
    let raw = FragmentDescriptor::encode_common(out, p, progs, tib, false)?;
    let n = progs.primary().len() as u16;
    raw.header.multisample_control = p.prog.ppp_multisamplectl.to_le_bytes();
    raw.header.samples = u32::from(p.prog.geom.samples).to_le_bytes();
    let tilemap = u64::from_le_bytes(raw.header.tilemap);
    if tilemap >= TVB_CONTEXT_BASE {
        raw.header.tilemap =
            (uat::G17G_UPPER_ROOT_BIT | (tilemap - TVB_CONTEXT_BASE)).to_le_bytes();
    }
    raw.header.counts = [n - 2, n, n].map(u16::to_le_bytes);
    raw.header.primary_words = (n + 1).to_le_bytes();
    raw.primary.count = u32::from(n + 1).to_le_bytes();
    raw.partial_store.count = (progs.partial_store().len() as u32).to_le_bytes();
    raw.partial_resume.count = (progs.partial_resume().len() as u32).to_le_bytes();
    raw.partial_load.count = (progs.partial_load().len() as u32).to_le_bytes();
    encode_register_array(&mut raw.primary.entries[(n as usize) * 12..], &[(0x16068, 0x4_0000)]);
    raw.tail.sync_grow = [u8::from(!p.process_empty_tiles)];
    raw.tail.fragment_flags = 1u32.to_le_bytes();
    raw.tail.stage_flag = 0u32.to_le_bytes();
    raw.tail.uuid = (p.prog.fr_lifecycle as u32).to_le_bytes();
    raw.tail.support_opcode = [0];
    raw.tail.support_aux = 0x8700u32.to_le_bytes();
    raw.tail.tail_flags = [2];
    raw.tail.g17g_tail_flag = [4];
    raw.tail.enable_2208 = [0];
    raw.tail.enable_220c = [0];
    raw.tail.g17g_enable_220f = [1];
    raw.tail.g17g_enable_2213 = [1];
    raw.tail.tail_aux = 0u32.to_le_bytes();
    Ok(())
}

fn encode_queue_record_g17g(
    p: crate::fw::queue::QueueParameters,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let rec = crate::fw::queue::QueueRecordG17G::new(p);
    let src = rec.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

fn encode_queue_pointers_g17g(out: &mut [u8]) -> Result<usize, WireError> {
    let ptrs = crate::fw::queue::QueuePointersG17G::default();
    let src = ptrs.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

fn encode_compute_scheduler_g17g(
    slot_va: u64,
    work_id: u32,
    _phase: u32,
    _job_list_va: u64,
    _node_id: u64,
    _completion_kind: u64,
) -> ComputeScheduler {
    ComputeScheduler::minimal(slot_va, work_id)
}

pub(crate) const CODEC_G17G: ScheduledCodec = ScheduledCodec {
    supports_4x_32x32_utile: true,
    block_bits: 10,
    encode_queue_record: encode_queue_record_g17g,
    encode_queue_pointers: encode_queue_pointers_g17g,
    build_compute_program: build_compute_program_g17g,
    encode_compute_descriptor: encode_compute_descriptor_g17g,
    encode_compute_work_record: encode_compute_work_record_g17g,
    encode_render_work_record: encode_render_work_record_g17g,
    encode_compute_scheduler: encode_compute_scheduler_g17g,
    encode_tib_config: encode_tib_config_g17g,
    encode_compute_operand_support: encode_compute_operand_support_g17g,
    encode_render_operand_support: encode_render_operand_support_g17g,
    build_tiling_program: build_tiling_program_g17g,
    build_fragment_programs: build_fragment_programs_g17g,
    encode_tiling_descriptor: encode_tiling_descriptor_g17g,
    encode_fragment_descriptor: encode_fragment_descriptor_g17g,
};
