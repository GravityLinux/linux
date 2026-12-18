// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Hardware configuration, 19-slot firmware MMIO table, cold-boot descriptor
//! builders, and Apple9 microsequence wire codec for Base Apple M4
//! (`T8132` / `G16G`, macOS `26.6.2`).

use crate::{
    channel::ChannelDesc,
    fw::{
        initdata::{
            encode_version_words,
            ChannelEntry,
            InitRoot,
            MainConfigG16G, //
        },
        microseq::{
            MicroseqBarrierParams,
            MicroseqComputeParams,
            MicroseqInitBmParams,
            MicroseqOuterSlotParams,
            MicroseqQueueParams,
            MicroseqRenderParams, //
        },
        proto::{
            layout,
            QueuePriority, //
        },
        FwPtr,
        Le16,
        Le32,
        Le64,
        WireStruct,
        queue::{
            OuterRingSlot,
            QueueContextG16G,
            QueueParameters,
            QueuePointersG16G,
            QueueRecordG16G, //
        },
        render::TVB_CONTEXT_BASE,
        softfp::SoftF32,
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
        FaultRegLayout,
        GpuGen,
        GpuVariant,
        MicroseqCodec,
        MicroseqFlavor,
        MicroseqOpcodes,
        MicroseqProfile,
        MmioAccess,
        MmioApertureSpec,
        MmioKind,
        NativeMeshSpec,
        OperandPoolSpec,
        OperandStageSpec,
        PowerSpec,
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

/// Physical base address of the SGX register aperture on `T8132`.
pub(crate) const SGX_PHYS_BASE: u64 = 0x3_0000_0000;
/// Physical base address of the MCC bank on `T8132`.
pub(crate) const MCC_PHYS_BASE: u64 = 0x2_201c_4000;
/// `G16G` firmware `TIMESTAMP_BASE` aperture (64 MiB, firmware writes ns directly).
pub(crate) const TIMESTAMP_BASE_VA: u64 = 0xffff_fc21_8140_0000;
/// `G16G` `InitRoot` / `MainConfig` / `HwData` layout constants.
pub(crate) const ROOT_ADDRESS: u64 = layout::FW_VA_BASE + 0x0010_0000;
pub(crate) const ROOT_SIZE: usize = 0xc8;
pub(crate) const BUNDLE_OFFSET: u64 = 0xc04d_8000;
pub(crate) const BUNDLE_ADDRESS: u64 = layout::FW_VA_BASE + BUNDLE_OFFSET;
pub(crate) const BUNDLE_SIZE: usize = 0x2_0000;
pub(crate) const MAIN_OFFSET: usize = 0x1_da40;
pub(crate) const MAIN_SIZE: usize = 0x500;
pub(crate) const EXTRA0_OFFSET: u64 = 0x0003_eb00;
pub(crate) const EXTRA0_SIZE: usize = 0x680;
pub(crate) const PB_TABLE_OFFSET: u64 = 0x0012_8000;
pub(crate) const CONTROL_DATA_VA: u64 = layout::FW_VA_BASE + 0xc052_8000;
pub(crate) const CONTROL_AUX_VA: u64 = layout::FW_VA_BASE + 0x0014_8000;
pub(crate) const OPERAND_TABLE_VA: u64 = 0x70_0040_8000;

/// Base firmware VA for `G16G` MMIO register windows (`0xffff_fc21_8020_0000..8100_0000`).
pub(crate) const REGISTER_VA_BASE: u64 = 0xffff_fc21_8020_0000;
pub(crate) const REGISTER_VA_LIMIT: u64 = 0xffff_fc21_8100_0000;

/// Outer work TX ring offsets inside the `0x20000`-byte `G16G` bundle (`ch 0..12`).
pub(crate) const WORK_RING_OFFSETS: [usize; 12] = [
    0x10240, 0x16240, 0x1c240, 0x0ea40, 0x14a40, 0x1aa40, 0x0d240, 0x13240, 0x19240, 0x0ba40,
    0x11a40, 0x17a40,
];
/// SGX cursor `(cons_off, prod_off)` relative to `0xd64000` / `0xd60000` for work channels `0..12`.
pub(crate) const WORK_STATES: [(usize, usize); 12] = [
    (0x00, 0x00),
    (0x40, 0x20),
    (0x80, 0x40),
    (0x10, 0x08),
    (0x50, 0x28),
    (0x90, 0x48),
    (0x20, 0x10),
    (0x60, 0x30),
    (0xa0, 0x50),
    (0x30, 0x18),
    (0x70, 0x38),
    (0xb0, 0x58),
];
/// Outer control TX ring offset inside the `G16G` bundle (`ch 12`).
pub(crate) const CONTROL_RING_OFFSET: usize = 0x1df00;

/// Firmware-private heaps allocated during `G16G` cold boot.
pub(crate) const FIRMWARE_HEAPS: [(u64, usize); 18] = [
    (0xffff_fc20_c002_0000, 0x8c000),
    (0xffff_fc20_c00b_0000, 0xc0000),
    (0xffff_fc20_c017_8000, 0x94000),
    (0xffff_fc20_c021_0000, 0x84000),
    (0xffff_fc20_c029_8000, 0xac000),
    (0xffff_fc20_c034_8000, 0x4000),
    (0xffff_fc20_c035_0000, 0x4000),
    (0xffff_fc20_c035_8000, 0x8000),
    (0xffff_fc20_c036_8000, 0x8000),
    (0xffff_fc20_c037_8000, 0xc000),
    (0xffff_fc20_c038_8000, 0x34000),
    (0xffff_fc20_c03c_0000, 0xc4000),
    (0xffff_fc20_c048_8000, 0x34000),
    (0xffff_fc20_c04c_0000, 0x10000),
    (0xffff_fc20_c051_0000, 0x4000),
    (0xffff_fc20_c053_0000, 0x4000),
    (0xffff_fc20_c05e_8000, 0x4000),
    (0xffff_fc20_c05e_c000, 0x4000),
];

/// Shared single pages allocated during `G16G` cold boot.
pub(crate) const SHARED_PAGES: [u64; 13] = [
    0xffff_fc20_0011_0000,
    0xffff_fc20_0011_8000,
    0xffff_fc20_0012_0000,
    0xffff_fc20_0012_8000,
    0xffff_fc20_0013_0000,
    0xffff_fc20_0015_0000,
    0xffff_fc20_0014_0000,
    0xffff_fc20_001b_0000,
    0xffff_fc20_001c_0000,
    0xffff_fc20_001c_4000,
    0xffff_fc20_001c_8000,
    0xffff_fc20_001c_c000,
    0xffff_fc20_c052_4000,
];

/// Return the [`ChannelDesc`] for one of the 17 `G16G` firmware channels.
pub(crate) fn channel_desc(bundle_va: u64, idx: usize) -> ChannelDesc {
    if idx < 12 {
        let cons = 0xffff_fc20_0002_8000 + WORK_STATES[idx].0 as u64;
        let prod = 0xffff_fc20_0002_0000 + WORK_STATES[idx].1 as u64;
        return ChannelDesc {
            states: [cons, cons + 8, prod],
            ring: bundle_va + WORK_RING_OFFSETS[idx] as u64,
        };
    }
    match idx {
        12 => ChannelDesc {
            states: [
                0xffff_fc20_0002_80c0,
                0xffff_fc20_0002_80c8,
                0xffff_fc20_0002_0060,
            ],
            ring: bundle_va + CONTROL_RING_OFFSET as u64,
        },
        13 => ChannelDesc {
            states: [
                0xffff_fc20_0003_f1c0,
                0xffff_fc20_0003_f440,
                0xffff_fc20_0003_f200,
            ],
            ring: 0xffff_fc20_0004_3c40,
        },
        14 => ChannelDesc {
            states: [
                0xffff_fc20_0003_f3c0,
                0xffff_fc20_000e_5c40,
                0xffff_fc20_0003_f400,
            ],
            ring: 0xffff_fc20_000e_ec40,
        },
        15 => ChannelDesc {
            states: [0xffff_fc20_0006_c440, 0, 0],
            ring: 0,
        },
        _ => ChannelDesc {
            states: [0; 3],
            ring: 0,
        },
    }
}

/// Encode the `0xc8`-byte Base M4 (`G16G`) `RootPointers` record via [`InitRoot`].
pub(crate) fn encode_root_pointers_g16g() -> [u8; ROOT_SIZE] {
    let root = InitRoot {
        version: encode_version_words([0x04b8, 0x8392, 0xc357, 0x0c89]),
        region_a: 0xffff_fc20_0010_8000u64.to_le_bytes(),
        main_config: (BUNDLE_ADDRESS + MAIN_OFFSET as u64).to_le_bytes(),
        region_c: 0xffff_fc20_000f_8000u64.to_le_bytes(),
        status_a: 0xffff_fc20_0003_f180u64.to_le_bytes(),
        status_b: 0xffff_fc20_0003_0000u64.to_le_bytes(),
        extra_0: (layout::FW_VA_BASE + EXTRA0_OFFSET).to_le_bytes(),
        extra_1: 0xffff_fc20_000f_3440u64.to_le_bytes(),
        ..InitRoot::default()
    };
    let mut out = [0u8; ROOT_SIZE];
    out.copy_from_slice(root.as_bytes(true));
    out
}

/// Encode the `0x500`-byte Base M4 (`G16G`) `MainConfig` record placed at `BUNDLE + 0x1da40`.
pub(crate) fn encode_main_config_g16g(bundle_va: u64) -> [u8; MAIN_SIZE] {
    let repeated = bundle_va + 0xb980;
    let mut mc = MainConfigG16G {
        hwdata: bundle_va.to_le_bytes(),
        repeated_0: repeated.to_le_bytes(),
        repeated_1: repeated.to_le_bytes(),
        pad_18: 0xffff_fc20_0002_0068u64.to_le_bytes(),
        auxiliary: [
            0u64.to_le_bytes(),
            (bundle_va + 0x2680).to_le_bytes(),
            (bundle_va + 0x32c0).to_le_bytes(),
            (bundle_va + 0x4540).to_le_bytes(),
            (bundle_va + 0xb900).to_le_bytes(),
        ],
        regions: [
            0xffff_fc20_c051_8000u64.to_le_bytes(),
            0x70_0027_8000u64.to_le_bytes(),
            0xffff_fc20_0012_8000u64.to_le_bytes(),
            0x70_0028_0000u64.to_le_bytes(),
            0xffff_fc20_0013_0000u64.to_le_bytes(),
            0u64.to_le_bytes(),
        ],
        unaligned_ptr: (bundle_va + 0x5380).to_le_bytes(),
        ..MainConfigG16G::default()
    };
    for i in 0..mc.channels.len() {
        let ch = channel_desc(bundle_va, i);
        mc.channels[i] = ChannelEntry::new(ch.states, ch.ring);
    }
    let mut out = [0u8; MAIN_SIZE];
    out.copy_from_slice(mc.as_bytes());
    out
}

/// Opening FList descriptor at `CONTROL_DATA_VA` admitted by control opcode `0x20`.
pub(crate) fn encode_opening_flist() -> [u8; 0x80] {
    let mut out = [0u8; 0x80];
    if let Ok(fl) = OpeningFlistG16G::wire_init_in_slice(&mut out) {
        fl.flags = 1u32.into();
        fl.directory = FwPtr::from_va(0x70_0000_0000);
        fl.dir_entries = ((0x40_0000u32) / 8).into();
        fl.enable = 1u32.into();
        fl.operand_table = FwPtr::from_va(OPERAND_TABLE_VA);
        fl.control_aux = FwPtr::from_va(CONTROL_AUX_VA);
    }
    out
}

/// Opening control ring pair (`0x16` + `0x20`) published after firmware consumes slot 0.
pub(crate) fn encode_opening_control() -> [u8; 0x80] {
    let mut out = [0u8; 0x80];
    if let Ok(cp) = OpeningControlPairG16G::wire_init_in_slice(&mut out) {
        cp.opcode_0 = 0x16u32.into();
        cp.opcode_1 = 0x20u32.into();
        cp.version = 1u32.into();
        cp.mask = 0x3fu32.into();
        cp.control_data = FwPtr::from_va(CONTROL_DATA_VA);
        cp.operand_table_a = FwPtr::from_va(OPERAND_TABLE_VA);
        cp.operand_table_b = FwPtr::from_va(OPERAND_TABLE_VA);
        cp.buffer_slots = (20u32 * 8).into();
        cp.enable = 1u32.into();
    }
    out
}

/// Address of 4 KiB opening operand page `index` within 20 guarded 2 MiB buffers.
#[inline]
pub(crate) const fn opening_operand_page(index: usize) -> u64 {
    0x70_0042_0000 + (index / 512) as u64 * 0x20_8000 + (index % 512) as u64 * 0x1000
}

/// 19-slot `T8132` (`G16G`) firmware MMIO aperture table.
pub(crate) const MMIO_APERTURES: [MmioApertureSpec; 19] = [
    MmioApertureSpec {
        slot: 0,
        name: "sw-irq",
        phys_base: 0,
        fixed_va: 0,
        size: 0x4000,
        elem_stride: 0x4000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::SoftwareInterrupt,
    },
    MmioApertureSpec {
        slot: 3,
        name: "mcc",
        phys_base: MCC_PHYS_BASE,
        fixed_va: 0,
        size: 0x1_8000,
        elem_stride: 0x1_8000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::StridedMcc { stride_shift: 25 },
    },
    MmioApertureSpec {
        slot: 9,
        name: "ptd-update",
        phys_base: 0x3_803d_0000,
        fixed_va: 0,
        size: 0x1000,
        elem_stride: 0x1000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 10,
        name: "ptd-read",
        phys_base: 0x3_803c_0000,
        fixed_va: 0,
        size: 0x2000,
        elem_stride: 0x2000,
        sgx_relative: 0,
        access: MmioAccess::ReadOnly,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 12,
        name: "pmgr-aux",
        phys_base: 0x5_0165_c000,
        fixed_va: 0,
        size: 0x4000,
        elem_stride: 0x4000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 14,
        name: "pmgr-ro",
        phys_base: 0x3_8028_0000,
        fixed_va: 0,
        size: 0x8000,
        elem_stride: 0x8000,
        sgx_relative: 0,
        access: MmioAccess::ReadOnly,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 15,
        name: "soc-ro",
        phys_base: 0x3_8c84_0000,
        fixed_va: 0,
        size: 0x2_4000,
        elem_stride: 0x2_4000,
        sgx_relative: 0,
        access: MmioAccess::ReadOnly,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 17,
        name: "sgx-0",
        phys_base: SGX_PHYS_BASE,
        fixed_va: 0,
        size: 0x2_0000,
        elem_stride: 0x2_0000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 22,
        name: "sgx-pwr",
        phys_base: SGX_PHYS_BASE + 0x100_0000,
        fixed_va: 0,
        size: 0x8000,
        elem_stride: 0x8000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 26,
        name: "sgx-id",
        phys_base: SGX_PHYS_BASE + 0xd0_4000,
        fixed_va: 0,
        size: 0x8000,
        elem_stride: 0x8000,
        sgx_relative: 0xd0_4000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 27,
        name: "sgx-d0d",
        phys_base: SGX_PHYS_BASE + 0xd0_d000,
        fixed_va: 0,
        size: 0x1000,
        elem_stride: 0x1000,
        sgx_relative: 0xd0_d000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 28,
        name: "sgx-d58",
        phys_base: SGX_PHYS_BASE + 0xd5_8000,
        fixed_va: 0,
        size: 0x8000,
        elem_stride: 0x8000,
        sgx_relative: 0xd5_8000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 29,
        name: "sgx-d10",
        phys_base: SGX_PHYS_BASE + 0xd1_0000,
        fixed_va: 0,
        size: 0x4000,
        elem_stride: 0x4000,
        sgx_relative: 0xd1_0000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 31,
        name: "sgx-d40",
        phys_base: SGX_PHYS_BASE + 0xd4_0000,
        fixed_va: 0,
        size: 0x4000,
        elem_stride: 0x4000,
        sgx_relative: 0xd4_0000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 32,
        name: "sgx-cursors",
        phys_base: SGX_PHYS_BASE + 0xd6_0000,
        fixed_va: 0,
        size: 0x8000,
        elem_stride: 0x8000,
        sgx_relative: 0xd6_0000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 36,
        name: "sgx-mtr-thermal",
        phys_base: SGX_PHYS_BASE + 0xe0_0000,
        fixed_va: 0,
        size: 0x4000,
        elem_stride: 0x4000,
        sgx_relative: 0xe0_0000,
        access: MmioAccess::ReadOnly,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 39,
        name: "sgx-e08",
        phys_base: SGX_PHYS_BASE + 0xe0_8000,
        fixed_va: 0,
        size: 0x8000,
        elem_stride: 0x8000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 40,
        name: "sgx-e1c",
        phys_base: SGX_PHYS_BASE + 0xe1_c000,
        fixed_va: 0,
        size: 0x4000,
        elem_stride: 0x4000,
        sgx_relative: 0xe1_c000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 41,
        name: "sgx-e1f",
        phys_base: SGX_PHYS_BASE + 0xe1_f800,
        fixed_va: 0,
        size: 0x4000,
        elem_stride: 0x4000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
];

/// Complete `RegionC` calibration defaults for Base M4 (`T8132` / `G16G`).
pub(crate) const REGION_C_DEFAULTS: &[(usize, u32)] = &[
    (0x0024, 4096),
    (0x0030, 1), // IDLE_ENABLE
    (0x0054, (40u32 << 16) | 0xffff),
    (0x0058, 0xffff),
    (0x0078, 1),
    (0x0088, 1000),
    (0x008c, 1000),
    (0x0098, 1000),
    (0x07ec, 1),
    (0x07f0, 1),
    (0x0998, 256),
    (0x099c, 256),
    (0x09a0, 256),
    (0x09a4, 1),
    (0x09bc, 40), // CLOCK_GATED_OFF_DELAY_MS
    (0x09c8, 64),
    (0x09cc, 64),
    (0x09d0, 2),
    (0x0e28, 3), // fault_control = soft faults
    (0x0e2c, 1),
];

/// Base M4 (`G16G`) RTKit doorbell map (TA+FR share doorbell `0`, CL uses `2`).
pub(crate) const DOORBELLS_G16G: DoorbellMap = DoorbellMap {
    work_kick_opcode: 0x0083,
    share_ta_fr_doorbell: true,
    control_kick_msg: 0x0083_0000_0000_0010,
    wakeup_kick_msg: None,
    fwctl_kick_msg: None,
    enable_proc_msg: Some(0x0084_0000_0000_0011),
    start_ctrl_msg: None,
};

// ============================================================================
// Base M4 (`T8132` / `G16G`) Apple9 microsequence wire codec
// ============================================================================

/// 12-byte register write entry (`reg`, `val`) inside `G16G` work items.
#[derive(Copy, Clone, Default)]
#[repr(C)]
struct RegWriteEntry {
    reg: Le32,
    val: Le64,
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`.
unsafe impl WireStruct for RegWriteEntry {}

/// 76-byte (`0x4c`) timestamp microsequence opcode block inside `G16G` microsequences.
#[derive(Copy, Clone)]
#[repr(C)]
struct TimestampOpG16G {
    opcode: Le32,
    flag_ptr: FwPtr<u8>,
    start_ptr: FwPtr<u8>,
    update_ptr: FwPtr<u8>,
    queue: FwPtr<u8>,
    user_ts: FwPtr<u8>,
    meta_ptr: FwPtr<u8>,
    cmd_ptr: FwPtr<u8>,
    pad_3c: [u8; 8],
    uuid: Le32,
    pad_48: [u8; 4],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for TimestampOpG16G {}

/// `G16G` opening FList descriptor (`0x80` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
struct OpeningFlistG16G {
    flags: Le32,
    pad_4: [u8; 0x10],
    directory: FwPtr<u8>,
    dir_entries: Le32,
    pad_20: [u8; 0x8],
    enable: Le32,
    pad_2c: [u8; 0x4],
    operand_table: FwPtr<u8>,
    pad_38: [u8; 0x14],
    control_aux: FwPtr<u8>,
    pad_54: [u8; 0x2c],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for OpeningFlistG16G {}

/// `G16G` opening control ring pair (`0x80` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
struct OpeningControlPairG16G {
    opcode_0: Le32,
    pad_4: [u8; 0x3c],
    opcode_1: Le32,
    version: Le32,
    mask: Le32,
    pad_4c: [u8; 0x8],
    control_data: FwPtr<u8>,
    operand_table_a: FwPtr<u8>,
    operand_table_b: FwPtr<u8>,
    buffer_slots: Le32,
    pad_70: [u8; 0x4],
    enable: Le32,
    pad_78: [u8; 0x8],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for OpeningControlPairG16G {}

/// `G16G` microsequence queue notifier (`0x100` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct NotifierG16G {
    pub(crate) threshold: FwPtr<u8>,
    pub(crate) event_gen: Le32,
    pub(crate) count: Le32,
    pub(crate) scheduler_enable: Le32,
    pub(crate) fw_links_14: [u8; 0x10],
    pub(crate) asid: Le32,
    pub(crate) fw_links_28: [u8; 0x6c],
    pub(crate) active_links: Le32,
    pub(crate) fw_links_98: [u8; 0x68],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for NotifierG16G {}

impl NotifierG16G {
    /// Update only host-owned header fields (`+0x00..+0x14` and `+0x24`),
    /// preserving firmware-owned retained notifier list links (`+0x14..+0x24`,
    /// `+0x28..+0x100`).
    pub(crate) fn write_header(&mut self, threshold_va: u64, event_gen: u32, asid: u32) {
        self.threshold = FwPtr::from_va(threshold_va);
        self.event_gen = event_gen.into();
        // `+0x0c` is firmware's completed-work counter and MUST start at 0;
        // the expected target count lives in `threshold_va`.
        self.count = 0u32.into();
        self.scheduler_enable = 0x50u32.into();
        self.asid = asid.into();
    }
}

/// `G16G` microsequence barrier work item (`0x40` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
struct BarrierG16G {
    opcode: Le32,
    wait_stamp_a: FwPtr<u8>,
    wait_stamp_b: FwPtr<u8>,
    wait_value: Le32,
    pad_18: [u8; 0x8],
    wait_event_slot: Le32,
    stamp_self: Le32,
    uuid: Le32,
    pad_2c: [u8; 0x4],
    external: Le32,
    pad_34: [u8; 0xc],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for BarrierG16G {}

/// `G16G` microsequence InitBM work item (`0x40` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
struct InitBmG16G {
    opcode: Le32,
    asid: Le32,
    pb_slot: Le32,
    pad_c: [u8; 0x4],
    block_count: Le32,
    manager: FwPtr<u8>,
    stamp_value: Le32,
    pad_20: [u8; 0x20],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for InitBmG16G {}

/// `G16G` 12-byte CDM trampoline stream.
#[derive(Copy, Clone)]
#[repr(C)]
struct CdmTrampolineG16G {
    header: Le32,
    stream_hi: Le32,
    stream_lo: Le32,
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for CdmTrampolineG16G {}

/// `G16G` compute work item (`0x8c0` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
struct ComputeWorkG16G {
    opcode: Le32,
    counter: Le64,
    asid: Le32,
    notifier: FwPtr<u8>,
    pad_18: [u8; 0x8],
    registers: [RegWriteEntry; 28],
    pad_170: [u8; 0x5b0],
    register_alias: FwPtr<u8>,
    register_counts: Le32,
    pad_72c: [u8; 0x34],
    microseq: FwPtr<u8>,
    microseq_size: Le32,
    pad_76c: [u8; 0x2c],
    save_area: FwPtr<u8>,
    cdm_end_m4: FwPtr<u8>,
    pad_7a8: [u8; 0x20],
    dispatch_cfg: Le32,
    dispatch_enable: Le32,
    pad_7d0: [u8; 0x10],
    identity_hi: Le32,
    pad_7e4: [u8; 0x4],
    sampler_heap: FwPtr<u8>,
    sampler_count: Le32,
    sampler_count_plus1: Le32,
    pad_7f8: [u8; 0x8],
    driver_stamp: FwPtr<u8>,
    fw_stamp: FwPtr<u8>,
    stamp_value: Le32,
    event_slot: Le32,
    pad_818: [u8; 0x4],
    submit_flag: Le32,
    identity_lo: Le32,
    pad_824: [u8; 0x4],
    ordinal: Le32,
    pad_82c: [u8; 0x8],
    ts_start: FwPtr<u8>,
    ts_end: FwPtr<u8>,
    user_ts_start: FwPtr<u8>,
    user_ts_end: FwPtr<u8>,
    pad_854: [u8; 0x16],
    support: FwPtr<u8>,
    tail_flag_872: u8,
    pad_873: [u8; 0x1],
    tail_cfg_874: Le32,
    pad_878: [u8; 0x4],
    tail_cfg_87c: Le32,
    pad_880: [u8; 0x3],
    tail_zero_883: Le64,
    tail_flag_88b: u8,
    pad_88c: [u8; 0x34],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for ComputeWorkG16G {}

/// `G16G` compute microsequence program (`0x300` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
struct ComputeMicroseqG16G {
    start_op: Le32,
    pad_4: [u8; 0x10],
    regs_ptr: FwPtr<u8>,
    stats: FwPtr<u8>,
    queue: FwPtr<u8>,
    asid: Le32,
    start_flag: Le32,
    event_generation: Le32,
    pad_38: [u8; 0xc],
    cmd_info: FwPtr<u8>,
    pad_4c: [u8; 0x4],
    uuid: Le32,
    pad_54: [u8; 0x10c],
    support: FwPtr<u8>,
    pad_168: [u8; 0x10],
    marker: FwPtr<u8>,
    pad_180: [u8; 0x8],
    scratch_0: FwPtr<u8>,
    scratch_1: FwPtr<u8>,
    scratch_2: FwPtr<u8>,
    scratch_3: FwPtr<u8>,
    work_tail_a: FwPtr<u8>,
    counter_lo: Le32,
    pad_1b4: [u8; 0x4],
    event_slot: Le32,
    ts_start: TimestampOpG16G,
    ts_mid_flag: Le32,
    ts_end: TimestampOpG16G,
    fin_op: Le32,
    fin_stats: FwPtr<u8>,
    fin_queue: FwPtr<u8>,
    fin_asid: Le32,
    fin_cmd_info: FwPtr<u8>,
    pad_278: [u8; 0x4],
    fin_uuid: Le32,
    pad_280: [u8; 0x4],
    fw_stamp: FwPtr<u8>,
    stamp_value: Le32,
    pad_290: [u8; 0x24],
    self_support_ptr: FwPtr<u8>,
    restart_offset: Le32,
    pad_2c0: [u8; 0x1],
    fin_work_tail_a: FwPtr<u8>,
    fin_work_tail_b: FwPtr<u8>,
    pad_2d1: [u8; 0x3],
    retire_op: Le32,
    pad_2d8: [u8; 0x28],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for ComputeMicroseqG16G {}

/// `G16G` tiling (TA) work item (`0x940` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
struct TilingWorkG16G {
    opcode: Le32,
    ta_counter: Le64,
    asid: Le32,
    notifier: FwPtr<u8>,
    pb_slot: Le64,
    manager: FwPtr<u8>,
    scene: FwPtr<u8>,
    empty_buffer: FwPtr<u8>,
    pad_38: [u8; 0x8],
    registers: [RegWriteEntry; 75],
    pad_3c4: [u8; 0x37c],
    register_alias: FwPtr<u8>,
    register_count: Le16,
    register_bytes: Le16,
    pad_74c: [u8; 0x14],
    tpc: FwPtr<u8>,
    tpc_size: Le64,
    microseq: FwPtr<u8>,
    microseq_size: Le32,
    fr_event_slot: Le32,
    fr_stamp: Le32,
    pad_784: [u8; 0x24],
    deflake_1_off: Le64,
    pad_7b0: [u8; 0x90],
    lifecycle_hi: Le64,
    sentinel_848: Le32,
    sampler_heap: FwPtr<u8>,
    sampler_count: Le32,
    sampler_count_plus1: Le32,
    pad_85c: [u8; 0x8],
    flag_864: u8,
    pad_865: [u8; 0x7],
    flag_86c: Le32,
    pad_870: [u8; 0x8],
    driver_stamp: FwPtr<u8>,
    fw_stamp: FwPtr<u8>,
    ta_stamp: Le32,
    ta_event_slot: Le32,
    pad_890: [u8; 0x8],
    ta_uuid: Le32,
    pad_89c: [u8; 0x4],
    layers_m1: Le64,
    pad_8a8: [u8; 0x20],
    ta_ts_start: FwPtr<u8>,
    ta_ts_end: FwPtr<u8>,
    user_ts_vtx_start: FwPtr<u8>,
    user_ts_vtx_end: FwPtr<u8>,
    pad_8e8: [u8; 0x17],
    tagged_support: Le64,
    pad_907: [u8; 0x1],
    tail_flags_908: Le64,
    tagged_shared_tail: Le64,
    pad_918: [u8; 0x28],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for TilingWorkG16G {}

/// `G16G` tiling (TA) microsequence program (`0x300` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
struct TilingMicroseqG16G {
    start_op: Le32,
    pad_4: [u8; 0x10],
    regs_ptr: FwPtr<u8>,
    manager: FwPtr<u8>,
    scene: FwPtr<u8>,
    ta_stats: FwPtr<u8>,
    queue: FwPtr<u8>,
    work_85c: FwPtr<u8>,
    asid: Le32,
    ta_counter_lo: Le32,
    pad_4c: [u8; 0x4],
    pb_slot: Le64,
    pad_58: [u8; 0xc],
    work_784: FwPtr<u8>,
    work_8a8: FwPtr<u8>,
    pad_74: [u8; 0x8],
    ta_uuid: Le32,
    pad_80: [u8; 0x110],
    support: FwPtr<u8>,
    pad_198: [u8; 0x10],
    ta_status_page: FwPtr<u8>,
    pad_1b0: [u8; 0x8],
    start_flag: Le64,
    ta_event_slot: Le32,
    pad_1c4: [u8; 0x8],
    ts_start: TimestampOpG16G,
    ts_mid_flag: Le32,
    ts_end: TimestampOpG16G,
    fin_op: Le32,
    fin_scene: FwPtr<u8>,
    fin_manager: FwPtr<u8>,
    fin_ta_stats: FwPtr<u8>,
    fin_queue: FwPtr<u8>,
    fin_work_85c: FwPtr<u8>,
    fin_asid: Le32,
    pad_298: [u8; 0x4],
    fin_work_784: FwPtr<u8>,
    pad_2a4: [u8; 0x4],
    fin_ta_uuid: Le32,
    pad_2ac: [u8; 0x4],
    ta_fw_stamp: FwPtr<u8>,
    ta_stamp: Le32,
    pad_2bc: [u8; 0x24],
    self_support_ptr: FwPtr<u8>,
    restart_offset: Le32,
    pad_2ec: [u8; 0x1],
    work_918: FwPtr<u8>,
    tail_flag_2f5: u8,
    pad_2f6: [u8; 0x6],
    retire_op: Le32,
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for TilingMicroseqG16G {}

/// `G16G` fragment (FR) work item (`0xcc0` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
struct FragmentWorkG16G {
    opcode: Le32,
    fr_counter: Le64,
    asid: Le32,
    pad_10: [u8; 0x4],
    microseq: FwPtr<u8>,
    microseq_size: Le32,
    notifier: FwPtr<u8>,
    manager: FwPtr<u8>,
    scene: FwPtr<u8>,
    empty_buffer: FwPtr<u8>,
    tilemap: FwPtr<u8>,
    ppp_multisamplectl: Le64,
    samples: Le32,
    macro_size: Le32,
    pad_58: [u8; 0x10],
    merge_x: Le32,
    merge_y: Le32,
    pad_70: [u8; 0x8],
    total_tiles: Le64,
    registers: [RegWriteEntry; 91],
    pad_4c4: [u8; 0x1bc],
    aux_const_0: Le64,
    aux_const_1: Le64,
    aux_const_2: Le64,
    aux_const_3: Le64,
    pad_6a0: [u8; 0xe0],
    register_alias: FwPtr<u8>,
    register_count: Le16,
    register_bytes: Le16,
    pad_78c: [u8; 0x14],
    isp_dbias_base: FwPtr<u8>,
    pad_7a8: [u8; 0x8],
    isp_scissor_base: FwPtr<u8>,
    pad_7b8: [u8; 0x8],
    isp_oclqry_base: FwPtr<u8>,
    pad_7c8: [u8; 0x130],
    load_bind: Le64,
    load_pipe: Le64,
    pad_908: [u8; 0x20],
    partial_load_bind: Le64,
    partial_load_pipe: Le64,
    zls_ctrl: Le64,
    zls_flags_940: Le32,
    pad_944: [u8; 0x4],
    depth_base_0: FwPtr<u8>,
    depth_stride: Le64,
    depth_comp_stride: Le64,
    depth_base_1: FwPtr<u8>,
    depth_base_2: FwPtr<u8>,
    depth_comp_base: FwPtr<u8>,
    stencil_base_0: FwPtr<u8>,
    stencil_stride: Le64,
    stencil_comp_stride: Le64,
    stencil_base_1: FwPtr<u8>,
    stencil_base_2: FwPtr<u8>,
    stencil_comp_base: FwPtr<u8>,
    pad_9a8: [u8; 0x10],
    tib_enc: Le32,
    pad_9bc: [u8; 0x4],
    aux_fb_flags: Le64,
    dimensions: Le64,
    aux_fb_pages: Le64,
    tile_config: Le64,
    pad_9e0: [u8; 0x14],
    store_bind: Le32,
    pad_9f8: [u8; 0x4],
    store_pipe: Le64,
    pad_a04: [u8; 0x10],
    partial_store_bind: Le32,
    pad_a18: [u8; 0x4],
    partial_store_pipe: Le64,
    pad_a24: [u8; 0x4],
    isp_bgobjdepth: Le32,
    isp_bgobjvals: Le32,
    sample_size: Le64,
    pad_a38: [u8; 0x18],
    isp_zls_pixels: Le64,
    pad_a58: [u8; 0x130],
    lifecycle_hi: Le64,
    sentinel_b90: Le32,
    sampler_heap: FwPtr<u8>,
    sampler_count: Le32,
    sampler_count_plus1: Le32,
    process_empty_tiles: Le32,
    flag_ba8: Le32,
    is_msaa: Le32,
    pad_bb0: [u8; 0x10],
    driver_stamp: FwPtr<u8>,
    fw_stamp: FwPtr<u8>,
    fr_stamp: Le32,
    fr_event_slot: Le32,
    pad_bd8: [u8; 0x4],
    submit_flag: Le32,
    fr_uuid: Le32,
    pad_be4: [u8; 0x4],
    layers_m1: Le64,
    pad_bf0: [u8; 0x20],
    fr_ts_start: FwPtr<u8>,
    fr_ts_end: FwPtr<u8>,
    user_ts_frag_start: FwPtr<u8>,
    user_ts_frag_end: FwPtr<u8>,
    pad_c30: [u8; 0x17],
    tagged_support: Le64,
    pad_c4f: [u8; 0x1],
    tail_flags_c50: Le64,
    tagged_shared_tail: Le64,
    pad_c60: [u8; 0x20],
    tail_const_c80: Le64,
    pad_c88: [u8; 0x38],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for FragmentWorkG16G {}

/// `G16G` fragment (FR) microsequence program (`0x380` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
struct FragmentMicroseqG16G {
    start_op: Le32,
    pad_4: [u8; 0x10],
    regs_ptr: FwPtr<u8>,
    scene: FwPtr<u8>,
    fr_stats: FwPtr<u8>,
    work_b70: FwPtr<u8>,
    scene_54: FwPtr<u8>,
    work_bb0: FwPtr<u8>,
    work_bb4: FwPtr<u8>,
    queue: FwPtr<u8>,
    work: FwPtr<u8>,
    asid: Le32,
    ta_counter_lo: Le32,
    pad_64: [u8; 0x4],
    pb_slot: Le64,
    pad_70: [u8; 0xc],
    work_a58: FwPtr<u8>,
    work_bf0: FwPtr<u8>,
    pad_8c: [u8; 0x14],
    fr_uuid: Le32,
    pad_a4: [u8; 0x10c],
    support: FwPtr<u8>,
    pad_1b8: [u8; 0x10],
    fr_status_page: FwPtr<u8>,
    pad_1d0: [u8; 0x10],
    fr_event_slot: Le32,
    start_flag: Le32,
    pad_1e8: [u8; 0x4],
    ts_start: TimestampOpG16G,
    ts_mid_flag: Le32,
    ts_end: TimestampOpG16G,
    fin_op: Le32,
    fin_fr_uuid: Le32,
    pad_290: [u8; 0x4],
    fr_fw_stamp: FwPtr<u8>,
    fr_stamp: Le32,
    pad_2a0: [u8; 0x4],
    fin_scene: FwPtr<u8>,
    fin_manager: FwPtr<u8>,
    fin_flag_2b4: Le32,
    fin_fr_stats: FwPtr<u8>,
    fin_work_bb0: FwPtr<u8>,
    fin_work_bb4: FwPtr<u8>,
    fin_work_b70: FwPtr<u8>,
    fin_queue: FwPtr<u8>,
    fin_work: FwPtr<u8>,
    fin_asid: Le32,
    fin_work_a58: FwPtr<u8>,
    pad_2f4: [u8; 0x2c],
    self_support_ptr: FwPtr<u8>,
    restart_offset: Le32,
    pad_32c: [u8; 0x1],
    work_c60: FwPtr<u8>,
    tail_tag_335: Le64,
    pad_33d: [u8; 0x7],
    retire_op: Le32,
    pad_348: [u8; 0x38],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for FragmentMicroseqG16G {}

const _: () = {
    assert!(core::mem::size_of::<RegWriteEntry>() == 12);
    assert!(core::mem::size_of::<TimestampOpG16G>() == 0x4c);
    assert!(core::mem::offset_of!(TimestampOpG16G, flag_ptr) == 0x04);
    assert!(core::mem::offset_of!(TimestampOpG16G, start_ptr) == 0x0c);
    assert!(core::mem::offset_of!(TimestampOpG16G, update_ptr) == 0x14);
    assert!(core::mem::offset_of!(TimestampOpG16G, queue) == 0x1c);
    assert!(core::mem::offset_of!(TimestampOpG16G, user_ts) == 0x24);
    assert!(core::mem::offset_of!(TimestampOpG16G, meta_ptr) == 0x2c);
    assert!(core::mem::offset_of!(TimestampOpG16G, cmd_ptr) == 0x34);
    assert!(core::mem::offset_of!(TimestampOpG16G, uuid) == 0x44);
    assert!(core::mem::size_of::<OpeningFlistG16G>() == 0x80);
    assert!(core::mem::offset_of!(OpeningFlistG16G, flags) == 0x0);
    assert!(core::mem::offset_of!(OpeningFlistG16G, directory) == 0x14);
    assert!(core::mem::offset_of!(OpeningFlistG16G, dir_entries) == 0x1c);
    assert!(core::mem::offset_of!(OpeningFlistG16G, enable) == 0x28);
    assert!(core::mem::offset_of!(OpeningFlistG16G, operand_table) == 0x30);
    assert!(core::mem::offset_of!(OpeningFlistG16G, control_aux) == 0x4c);
    assert!(core::mem::size_of::<OpeningControlPairG16G>() == 0x80);
    assert!(core::mem::offset_of!(OpeningControlPairG16G, opcode_0) == 0x0);
    assert!(core::mem::offset_of!(OpeningControlPairG16G, opcode_1) == 0x40);
    assert!(core::mem::offset_of!(OpeningControlPairG16G, version) == 0x44);
    assert!(core::mem::offset_of!(OpeningControlPairG16G, mask) == 0x48);
    assert!(core::mem::offset_of!(OpeningControlPairG16G, control_data) == 0x54);
    assert!(core::mem::offset_of!(OpeningControlPairG16G, operand_table_a) == 0x5c);
    assert!(core::mem::offset_of!(OpeningControlPairG16G, operand_table_b) == 0x64);
    assert!(core::mem::offset_of!(OpeningControlPairG16G, buffer_slots) == 0x6c);
    assert!(core::mem::offset_of!(OpeningControlPairG16G, enable) == 0x74);
    assert!(core::mem::size_of::<NotifierG16G>() == 0x100);
    assert!(core::mem::offset_of!(NotifierG16G, threshold) == 0x0);
    assert!(core::mem::offset_of!(NotifierG16G, event_gen) == 0x8);
    assert!(core::mem::offset_of!(NotifierG16G, count) == 0xc);
    assert!(core::mem::offset_of!(NotifierG16G, scheduler_enable) == 0x10);
    assert!(core::mem::offset_of!(NotifierG16G, asid) == 0x24);
    assert!(core::mem::offset_of!(NotifierG16G, active_links) == 0x94);
    assert!(core::mem::size_of::<BarrierG16G>() == 0x40);
    assert!(core::mem::offset_of!(BarrierG16G, opcode) == 0x0);
    assert!(core::mem::offset_of!(BarrierG16G, wait_stamp_a) == 0x4);
    assert!(core::mem::offset_of!(BarrierG16G, wait_stamp_b) == 0xc);
    assert!(core::mem::offset_of!(BarrierG16G, wait_value) == 0x14);
    assert!(core::mem::offset_of!(BarrierG16G, wait_event_slot) == 0x20);
    assert!(core::mem::offset_of!(BarrierG16G, stamp_self) == 0x24);
    assert!(core::mem::offset_of!(BarrierG16G, uuid) == 0x28);
    assert!(core::mem::offset_of!(BarrierG16G, external) == 0x30);
    assert!(core::mem::size_of::<InitBmG16G>() == 0x40);
    assert!(core::mem::offset_of!(InitBmG16G, opcode) == 0x0);
    assert!(core::mem::offset_of!(InitBmG16G, asid) == 0x4);
    assert!(core::mem::offset_of!(InitBmG16G, pb_slot) == 0x8);
    assert!(core::mem::offset_of!(InitBmG16G, block_count) == 0x10);
    assert!(core::mem::offset_of!(InitBmG16G, manager) == 0x14);
    assert!(core::mem::offset_of!(InitBmG16G, stamp_value) == 0x1c);
    assert!(core::mem::size_of::<CdmTrampolineG16G>() == 0xc);
    assert!(core::mem::offset_of!(CdmTrampolineG16G, header) == 0x0);
    assert!(core::mem::offset_of!(CdmTrampolineG16G, stream_hi) == 0x4);
    assert!(core::mem::offset_of!(CdmTrampolineG16G, stream_lo) == 0x8);
    assert!(core::mem::size_of::<ComputeWorkG16G>() == 0x8c0);
    assert!(core::mem::offset_of!(ComputeWorkG16G, opcode) == 0x0);
    assert!(core::mem::offset_of!(ComputeWorkG16G, counter) == 0x4);
    assert!(core::mem::offset_of!(ComputeWorkG16G, asid) == 0xc);
    assert!(core::mem::offset_of!(ComputeWorkG16G, notifier) == 0x10);
    assert!(core::mem::offset_of!(ComputeWorkG16G, registers) == 0x20);
    assert!(core::mem::offset_of!(ComputeWorkG16G, register_alias) == 0x720);
    assert!(core::mem::offset_of!(ComputeWorkG16G, register_counts) == 0x728);
    assert!(core::mem::offset_of!(ComputeWorkG16G, microseq) == 0x760);
    assert!(core::mem::offset_of!(ComputeWorkG16G, microseq_size) == 0x768);
    assert!(core::mem::offset_of!(ComputeWorkG16G, save_area) == 0x798);
    assert!(core::mem::offset_of!(ComputeWorkG16G, cdm_end_m4) == 0x7a0);
    assert!(core::mem::offset_of!(ComputeWorkG16G, dispatch_cfg) == 0x7c8);
    assert!(core::mem::offset_of!(ComputeWorkG16G, dispatch_enable) == 0x7cc);
    assert!(core::mem::offset_of!(ComputeWorkG16G, identity_hi) == 0x7e0);
    assert!(core::mem::offset_of!(ComputeWorkG16G, sampler_heap) == 0x7e8);
    assert!(core::mem::offset_of!(ComputeWorkG16G, sampler_count) == 0x7f0);
    assert!(core::mem::offset_of!(ComputeWorkG16G, sampler_count_plus1) == 0x7f4);
    assert!(core::mem::offset_of!(ComputeWorkG16G, driver_stamp) == 0x800);
    assert!(core::mem::offset_of!(ComputeWorkG16G, fw_stamp) == 0x808);
    assert!(core::mem::offset_of!(ComputeWorkG16G, stamp_value) == 0x810);
    assert!(core::mem::offset_of!(ComputeWorkG16G, event_slot) == 0x814);
    assert!(core::mem::offset_of!(ComputeWorkG16G, submit_flag) == 0x81c);
    assert!(core::mem::offset_of!(ComputeWorkG16G, identity_lo) == 0x820);
    assert!(core::mem::offset_of!(ComputeWorkG16G, ordinal) == 0x828);
    assert!(core::mem::offset_of!(ComputeWorkG16G, ts_start) == 0x834);
    assert!(core::mem::offset_of!(ComputeWorkG16G, ts_end) == 0x83c);
    assert!(core::mem::offset_of!(ComputeWorkG16G, support) == 0x86a);
    assert!(core::mem::offset_of!(ComputeWorkG16G, tail_flag_872) == 0x872);
    assert!(core::mem::offset_of!(ComputeWorkG16G, tail_cfg_874) == 0x874);
    assert!(core::mem::offset_of!(ComputeWorkG16G, tail_cfg_87c) == 0x87c);
    assert!(core::mem::offset_of!(ComputeWorkG16G, tail_zero_883) == 0x883);
    assert!(core::mem::offset_of!(ComputeWorkG16G, tail_flag_88b) == 0x88b);
    assert!(core::mem::size_of::<ComputeMicroseqG16G>() == 0x300);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, start_op) == 0x0);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, regs_ptr) == 0x14);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, stats) == 0x1c);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, queue) == 0x24);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, asid) == 0x2c);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, start_flag) == 0x30);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, event_generation) == 0x34);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, cmd_info) == 0x44);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, uuid) == 0x50);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, support) == 0x160);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, marker) == 0x178);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, scratch_0) == 0x188);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, scratch_1) == 0x190);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, scratch_2) == 0x198);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, scratch_3) == 0x1a0);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, work_tail_a) == 0x1a8);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, counter_lo) == 0x1b0);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, event_slot) == 0x1b8);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, ts_start) == 0x1bc);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, ts_mid_flag) == 0x208);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, ts_end) == 0x20c);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, fin_op) == 0x258);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, fin_stats) == 0x25c);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, fin_queue) == 0x264);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, fin_asid) == 0x26c);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, fin_cmd_info) == 0x270);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, fin_uuid) == 0x27c);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, fw_stamp) == 0x284);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, stamp_value) == 0x28c);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, self_support_ptr) == 0x2b4);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, restart_offset) == 0x2bc);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, fin_work_tail_a) == 0x2c1);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, fin_work_tail_b) == 0x2c9);
    assert!(core::mem::offset_of!(ComputeMicroseqG16G, retire_op) == 0x2d4);
    assert!(core::mem::size_of::<TilingWorkG16G>() == 0x940);
    assert!(core::mem::offset_of!(TilingWorkG16G, opcode) == 0x0);
    assert!(core::mem::offset_of!(TilingWorkG16G, ta_counter) == 0x4);
    assert!(core::mem::offset_of!(TilingWorkG16G, asid) == 0xc);
    assert!(core::mem::offset_of!(TilingWorkG16G, notifier) == 0x10);
    assert!(core::mem::offset_of!(TilingWorkG16G, pb_slot) == 0x18);
    assert!(core::mem::offset_of!(TilingWorkG16G, manager) == 0x20);
    assert!(core::mem::offset_of!(TilingWorkG16G, scene) == 0x28);
    assert!(core::mem::offset_of!(TilingWorkG16G, empty_buffer) == 0x30);
    assert!(core::mem::offset_of!(TilingWorkG16G, registers) == 0x40);
    assert!(core::mem::offset_of!(TilingWorkG16G, register_alias) == 0x740);
    assert!(core::mem::offset_of!(TilingWorkG16G, register_count) == 0x748);
    assert!(core::mem::offset_of!(TilingWorkG16G, register_bytes) == 0x74a);
    assert!(core::mem::offset_of!(TilingWorkG16G, tpc) == 0x760);
    assert!(core::mem::offset_of!(TilingWorkG16G, tpc_size) == 0x768);
    assert!(core::mem::offset_of!(TilingWorkG16G, microseq) == 0x770);
    assert!(core::mem::offset_of!(TilingWorkG16G, microseq_size) == 0x778);
    assert!(core::mem::offset_of!(TilingWorkG16G, fr_event_slot) == 0x77c);
    assert!(core::mem::offset_of!(TilingWorkG16G, fr_stamp) == 0x780);
    assert!(core::mem::offset_of!(TilingWorkG16G, deflake_1_off) == 0x7a8);
    assert!(core::mem::offset_of!(TilingWorkG16G, lifecycle_hi) == 0x840);
    assert!(core::mem::offset_of!(TilingWorkG16G, sentinel_848) == 0x848);
    assert!(core::mem::offset_of!(TilingWorkG16G, sampler_heap) == 0x84c);
    assert!(core::mem::offset_of!(TilingWorkG16G, sampler_count) == 0x854);
    assert!(core::mem::offset_of!(TilingWorkG16G, sampler_count_plus1) == 0x858);
    assert!(core::mem::offset_of!(TilingWorkG16G, flag_864) == 0x864);
    assert!(core::mem::offset_of!(TilingWorkG16G, driver_stamp) == 0x878);
    assert!(core::mem::offset_of!(TilingWorkG16G, fw_stamp) == 0x880);
    assert!(core::mem::offset_of!(TilingWorkG16G, ta_stamp) == 0x888);
    assert!(core::mem::offset_of!(TilingWorkG16G, ta_event_slot) == 0x88c);
    assert!(core::mem::offset_of!(TilingWorkG16G, ta_uuid) == 0x898);
    assert!(core::mem::offset_of!(TilingWorkG16G, layers_m1) == 0x8a0);
    assert!(core::mem::offset_of!(TilingWorkG16G, ta_ts_start) == 0x8c8);
    assert!(core::mem::offset_of!(TilingWorkG16G, ta_ts_end) == 0x8d0);
    assert!(core::mem::offset_of!(TilingWorkG16G, user_ts_vtx_start) == 0x8d8);
    assert!(core::mem::offset_of!(TilingWorkG16G, user_ts_vtx_end) == 0x8e0);
    assert!(core::mem::offset_of!(TilingWorkG16G, tagged_support) == 0x8ff);
    assert!(core::mem::offset_of!(TilingWorkG16G, tail_flags_908) == 0x908);
    assert!(core::mem::offset_of!(TilingWorkG16G, tagged_shared_tail) == 0x910);
    assert!(core::mem::size_of::<TilingMicroseqG16G>() == 0x300);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, start_op) == 0x0);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, regs_ptr) == 0x14);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, manager) == 0x1c);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, scene) == 0x24);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, ta_stats) == 0x2c);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, queue) == 0x34);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, work_85c) == 0x3c);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, asid) == 0x44);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, ta_counter_lo) == 0x48);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, pb_slot) == 0x50);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, work_784) == 0x64);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, work_8a8) == 0x6c);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, ta_uuid) == 0x7c);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, support) == 0x190);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, ta_status_page) == 0x1a8);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, start_flag) == 0x1b8);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, ta_event_slot) == 0x1c0);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, ts_start) == 0x1cc);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, ts_mid_flag) == 0x218);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, ts_end) == 0x21c);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, fin_op) == 0x268);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, fin_scene) == 0x26c);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, fin_manager) == 0x274);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, fin_ta_stats) == 0x27c);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, fin_queue) == 0x284);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, fin_work_85c) == 0x28c);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, fin_asid) == 0x294);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, fin_work_784) == 0x29c);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, fin_ta_uuid) == 0x2a8);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, ta_fw_stamp) == 0x2b0);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, ta_stamp) == 0x2b8);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, self_support_ptr) == 0x2e0);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, restart_offset) == 0x2e8);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, work_918) == 0x2ed);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, tail_flag_2f5) == 0x2f5);
    assert!(core::mem::offset_of!(TilingMicroseqG16G, retire_op) == 0x2fc);
    assert!(core::mem::size_of::<FragmentWorkG16G>() == 0xcc0);
    assert!(core::mem::offset_of!(FragmentWorkG16G, opcode) == 0x0);
    assert!(core::mem::offset_of!(FragmentWorkG16G, fr_counter) == 0x4);
    assert!(core::mem::offset_of!(FragmentWorkG16G, asid) == 0xc);
    assert!(core::mem::offset_of!(FragmentWorkG16G, microseq) == 0x14);
    assert!(core::mem::offset_of!(FragmentWorkG16G, microseq_size) == 0x1c);
    assert!(core::mem::offset_of!(FragmentWorkG16G, notifier) == 0x20);
    assert!(core::mem::offset_of!(FragmentWorkG16G, manager) == 0x28);
    assert!(core::mem::offset_of!(FragmentWorkG16G, scene) == 0x30);
    assert!(core::mem::offset_of!(FragmentWorkG16G, empty_buffer) == 0x38);
    assert!(core::mem::offset_of!(FragmentWorkG16G, tilemap) == 0x40);
    assert!(core::mem::offset_of!(FragmentWorkG16G, ppp_multisamplectl) == 0x48);
    assert!(core::mem::offset_of!(FragmentWorkG16G, samples) == 0x50);
    assert!(core::mem::offset_of!(FragmentWorkG16G, macro_size) == 0x54);
    assert!(core::mem::offset_of!(FragmentWorkG16G, merge_x) == 0x68);
    assert!(core::mem::offset_of!(FragmentWorkG16G, merge_y) == 0x6c);
    assert!(core::mem::offset_of!(FragmentWorkG16G, total_tiles) == 0x78);
    assert!(core::mem::offset_of!(FragmentWorkG16G, registers) == 0x80);
    assert!(core::mem::offset_of!(FragmentWorkG16G, aux_const_0) == 0x680);
    assert!(core::mem::offset_of!(FragmentWorkG16G, aux_const_1) == 0x688);
    assert!(core::mem::offset_of!(FragmentWorkG16G, aux_const_2) == 0x690);
    assert!(core::mem::offset_of!(FragmentWorkG16G, aux_const_3) == 0x698);
    assert!(core::mem::offset_of!(FragmentWorkG16G, register_alias) == 0x780);
    assert!(core::mem::offset_of!(FragmentWorkG16G, register_count) == 0x788);
    assert!(core::mem::offset_of!(FragmentWorkG16G, register_bytes) == 0x78a);
    assert!(core::mem::offset_of!(FragmentWorkG16G, isp_dbias_base) == 0x7a0);
    assert!(core::mem::offset_of!(FragmentWorkG16G, isp_scissor_base) == 0x7b0);
    assert!(core::mem::offset_of!(FragmentWorkG16G, isp_oclqry_base) == 0x7c0);
    assert!(core::mem::offset_of!(FragmentWorkG16G, load_bind) == 0x8f8);
    assert!(core::mem::offset_of!(FragmentWorkG16G, load_pipe) == 0x900);
    assert!(core::mem::offset_of!(FragmentWorkG16G, partial_load_bind) == 0x928);
    assert!(core::mem::offset_of!(FragmentWorkG16G, partial_load_pipe) == 0x930);
    assert!(core::mem::offset_of!(FragmentWorkG16G, zls_ctrl) == 0x938);
    assert!(core::mem::offset_of!(FragmentWorkG16G, zls_flags_940) == 0x940);
    assert!(core::mem::offset_of!(FragmentWorkG16G, depth_base_0) == 0x948);
    assert!(core::mem::offset_of!(FragmentWorkG16G, depth_stride) == 0x950);
    assert!(core::mem::offset_of!(FragmentWorkG16G, depth_comp_stride) == 0x958);
    assert!(core::mem::offset_of!(FragmentWorkG16G, depth_base_1) == 0x960);
    assert!(core::mem::offset_of!(FragmentWorkG16G, depth_base_2) == 0x968);
    assert!(core::mem::offset_of!(FragmentWorkG16G, depth_comp_base) == 0x970);
    assert!(core::mem::offset_of!(FragmentWorkG16G, stencil_base_0) == 0x978);
    assert!(core::mem::offset_of!(FragmentWorkG16G, stencil_stride) == 0x980);
    assert!(core::mem::offset_of!(FragmentWorkG16G, stencil_comp_stride) == 0x988);
    assert!(core::mem::offset_of!(FragmentWorkG16G, stencil_base_1) == 0x990);
    assert!(core::mem::offset_of!(FragmentWorkG16G, stencil_base_2) == 0x998);
    assert!(core::mem::offset_of!(FragmentWorkG16G, stencil_comp_base) == 0x9a0);
    assert!(core::mem::offset_of!(FragmentWorkG16G, tib_enc) == 0x9b8);
    assert!(core::mem::offset_of!(FragmentWorkG16G, aux_fb_flags) == 0x9c0);
    assert!(core::mem::offset_of!(FragmentWorkG16G, dimensions) == 0x9c8);
    assert!(core::mem::offset_of!(FragmentWorkG16G, aux_fb_pages) == 0x9d0);
    assert!(core::mem::offset_of!(FragmentWorkG16G, tile_config) == 0x9d8);
    assert!(core::mem::offset_of!(FragmentWorkG16G, store_bind) == 0x9f4);
    assert!(core::mem::offset_of!(FragmentWorkG16G, store_pipe) == 0x9fc);
    assert!(core::mem::offset_of!(FragmentWorkG16G, partial_store_bind) == 0xa14);
    assert!(core::mem::offset_of!(FragmentWorkG16G, partial_store_pipe) == 0xa1c);
    assert!(core::mem::offset_of!(FragmentWorkG16G, isp_bgobjdepth) == 0xa28);
    assert!(core::mem::offset_of!(FragmentWorkG16G, isp_bgobjvals) == 0xa2c);
    assert!(core::mem::offset_of!(FragmentWorkG16G, sample_size) == 0xa30);
    assert!(core::mem::offset_of!(FragmentWorkG16G, isp_zls_pixels) == 0xa50);
    assert!(core::mem::offset_of!(FragmentWorkG16G, lifecycle_hi) == 0xb88);
    assert!(core::mem::offset_of!(FragmentWorkG16G, sentinel_b90) == 0xb90);
    assert!(core::mem::offset_of!(FragmentWorkG16G, sampler_heap) == 0xb94);
    assert!(core::mem::offset_of!(FragmentWorkG16G, sampler_count) == 0xb9c);
    assert!(core::mem::offset_of!(FragmentWorkG16G, sampler_count_plus1) == 0xba0);
    assert!(core::mem::offset_of!(FragmentWorkG16G, process_empty_tiles) == 0xba4);
    assert!(core::mem::offset_of!(FragmentWorkG16G, flag_ba8) == 0xba8);
    assert!(core::mem::offset_of!(FragmentWorkG16G, is_msaa) == 0xbac);
    assert!(core::mem::offset_of!(FragmentWorkG16G, driver_stamp) == 0xbc0);
    assert!(core::mem::offset_of!(FragmentWorkG16G, fw_stamp) == 0xbc8);
    assert!(core::mem::offset_of!(FragmentWorkG16G, fr_stamp) == 0xbd0);
    assert!(core::mem::offset_of!(FragmentWorkG16G, fr_event_slot) == 0xbd4);
    assert!(core::mem::offset_of!(FragmentWorkG16G, submit_flag) == 0xbdc);
    assert!(core::mem::offset_of!(FragmentWorkG16G, fr_uuid) == 0xbe0);
    assert!(core::mem::offset_of!(FragmentWorkG16G, layers_m1) == 0xbe8);
    assert!(core::mem::offset_of!(FragmentWorkG16G, fr_ts_start) == 0xc10);
    assert!(core::mem::offset_of!(FragmentWorkG16G, fr_ts_end) == 0xc18);
    assert!(core::mem::offset_of!(FragmentWorkG16G, user_ts_frag_start) == 0xc20);
    assert!(core::mem::offset_of!(FragmentWorkG16G, user_ts_frag_end) == 0xc28);
    assert!(core::mem::offset_of!(FragmentWorkG16G, tagged_support) == 0xc47);
    assert!(core::mem::offset_of!(FragmentWorkG16G, tail_flags_c50) == 0xc50);
    assert!(core::mem::offset_of!(FragmentWorkG16G, tagged_shared_tail) == 0xc58);
    assert!(core::mem::offset_of!(FragmentWorkG16G, tail_const_c80) == 0xc80);
    assert!(core::mem::size_of::<FragmentMicroseqG16G>() == 0x380);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, start_op) == 0x0);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, regs_ptr) == 0x14);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, scene) == 0x1c);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fr_stats) == 0x24);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, work_b70) == 0x2c);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, scene_54) == 0x34);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, work_bb0) == 0x3c);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, work_bb4) == 0x44);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, queue) == 0x4c);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, work) == 0x54);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, asid) == 0x5c);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, ta_counter_lo) == 0x60);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, pb_slot) == 0x68);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, work_a58) == 0x7c);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, work_bf0) == 0x84);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fr_uuid) == 0xa0);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, support) == 0x1b0);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fr_status_page) == 0x1c8);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fr_event_slot) == 0x1e0);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, start_flag) == 0x1e4);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, ts_start) == 0x1ec);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, ts_mid_flag) == 0x238);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, ts_end) == 0x23c);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_op) == 0x288);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_fr_uuid) == 0x28c);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fr_fw_stamp) == 0x294);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fr_stamp) == 0x29c);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_scene) == 0x2a4);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_manager) == 0x2ac);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_flag_2b4) == 0x2b4);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_fr_stats) == 0x2b8);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_work_bb0) == 0x2c0);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_work_bb4) == 0x2c8);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_work_b70) == 0x2d0);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_queue) == 0x2d8);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_work) == 0x2e0);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_asid) == 0x2e8);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, fin_work_a58) == 0x2ec);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, self_support_ptr) == 0x320);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, restart_offset) == 0x328);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, work_c60) == 0x32d);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, tail_tag_335) == 0x335);
    assert!(core::mem::offset_of!(FragmentMicroseqG16G, retire_op) == 0x344);
};

#[inline]
fn tagged_page_g16g(address: u64) -> u64 {
    (1u64 << 56) | (address >> 8)
}

fn encode_queue_info_g16g(p: &MicroseqQueueParams, out: &mut [u8]) -> Result<usize, WireError> {
    let priority = QueuePriority::from_raw(p.priority).ok_or(WireError::Invalid)?;
    let mut rec = QueueRecordG16G::new_with_private(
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
    if p.is_compute {
        rec.priority = 0u32.to_le_bytes();
        rec.weight_class = 1u32.to_le_bytes();
    }
    let src = rec.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

fn encode_ring_state_g16g(
    capacity: u32,
    write: u32,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let ptrs = QueuePointersG16G::with_capacity_and_write(capacity, write);
    let src = ptrs.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

fn encode_context_g16g(out: &mut [u8]) -> Result<usize, WireError> {
    let ctx = QueueContextG16G::default();
    let src = ctx.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

fn encode_notifier_g16g(
    threshold_va: u64,
    event_gen: u32,
    _count: u32,
    asid: u32,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let n = NotifierG16G::wire_init_in_slice(out)?;
    n.write_header(threshold_va, event_gen, asid);
    Ok(NotifierG16G::WIRE_SIZE)
}

fn encode_outer_slot_g16g(p: &MicroseqOuterSlotParams, out: &mut [u8]) -> Result<usize, WireError> {
    let slot = OuterRingSlot::new(
        p.tag,
        p.queue_va,
        p.head,
        (p.event_slot & 0xff) as u8,
        p.is_first,
        p.stage,
    );
    let src = slot.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

fn encode_barrier_g16g(p: &MicroseqBarrierParams, out: &mut [u8]) -> Result<usize, WireError> {
    let b = BarrierG16G::wire_init_in_slice(out)?;
    b.opcode = 4u32.into();
    b.wait_stamp_a = FwPtr::from_va(p.wait_stamp_va);
    b.wait_stamp_b = FwPtr::from_va(p.wait_stamp_va);
    b.wait_value = p.wait_value.into();
    b.wait_event_slot = p.wait_event_slot.into();
    b.stamp_self = p.stamp_self.into();
    b.uuid = p.uuid.into();
    // Leave `external` (`dependency_kind`) at 0 on G16G for normal work,
    // but set `external = 1` when waiting on firmware-written user timestamps
    // so follow-up GPU reads (e.g. `vkCmdCopyQueryPoolResults`) observe them.
    if p.wait_fw_ts {
        b.external = 1u32.into();
    }
    Ok(BarrierG16G::WIRE_SIZE)
}

fn encode_init_bm_g16g(p: &MicroseqInitBmParams, out: &mut [u8]) -> Result<usize, WireError> {
    let bm = InitBmG16G::wire_init_in_slice(out)?;
    bm.opcode = 6u32.into();
    bm.asid = p.asid.into();
    bm.pb_slot = p.pb_slot.into();
    bm.block_count = p.block_count.into();
    bm.manager = FwPtr::from_va(p.manager_va);
    bm.stamp_value = p.stamp_value.into();
    Ok(InitBmG16G::WIRE_SIZE)
}

fn encode_cdm_trampoline_g16g(stream_va: u64, out: &mut [u8; 12]) {
    if let Ok(t) = CdmTrampolineG16G::wire_init_in_slice(out) {
        t.header = 0x600f_ffffu32.into();
        t.stream_hi = (0x2000_0000 | ((stream_va >> 32) as u32)).into();
        t.stream_lo = (stream_va as u32).into();
    }
}

fn encode_compute_work_g16g(
    p: &MicroseqComputeParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    if out.len() < 0x8c0 {
        return Err(WireError::InvalidSize);
    }
    let cdm = p.cmd.cdm_ctrl_stream_base;
    let cdm_end = p.cmd.cdm_ctrl_stream_end;
    if cdm == 0 || (cdm & 3) != 0 || cdm_end <= cdm || (cdm_end & 3) != 0 {
        return Err(WireError::Invalid);
    }
    let w = ComputeWorkG16G::wire_init_in_slice(out)?;
    w.opcode = 3u32.into();
    w.counter = p.counter.into();
    w.asid = p.asid.into();
    w.notifier = FwPtr::from_va(p.notifier_va);

    let reg_identity = (u64::from(p.asid) << 32) | 1;
    let identity = (u64::from(p.asid) << 32) | u64::from(p.uuid);
    let registers: [(u32, u64); 24] = [
        (0x1a510, p.save_area_va),
        (0x1a420, p.cdm_entry_va.unwrap_or(cdm)),
        (0x1a4d0, p.save_area_va + 0x1480),
        (0x1a4d8, p.save_area_va + 0x1488),
        (0x1a4e0, p.save_area_va + 0x1490),
        (0x1a4e8, p.save_area_va + 0x1498),
        (0x1a440, 0x1_5402_4201),
        (0x1a458, 0x10c0_8ae0),
        (0x101d9, 0x1c),
        (0x1a089, 0),
        (0x1a091, 0),
        (0x1a059, 0),
        (0x1a061, 0),
        (0x1a0b9, 0),
        (0x1a0c1, 0),
        (0x101d1, 0),
        (0x0d479, 0),
        (0x1a0e9, 8),
        (0x107a1, 0x00ff_0000),
        (0x0a599, 0x0200_0040_0020),
        (0x0d411, 0x0000_0002_0000_0001),
        (0x1a540, reg_identity),
        (0x014a9, reg_identity),
        (0x0a351, reg_identity),
    ];
    for (dst, &(reg, val)) in w.registers.iter_mut().zip(registers.iter()) {
        dst.reg = reg.into();
        dst.val = val.into();
    }

    let sampler_count = p.cmd.sampler_count;
    let sampler_heap = if sampler_count == 0 {
        0xffff_ffffu64
    } else {
        p.cmd.sampler_heap
    };
    w.register_alias = FwPtr::from_va(p.register_alias_va);
    w.register_counts = ((registers.len() as u32) | (((registers.len() * 12) as u32) << 16)).into();
    w.microseq = FwPtr::from_va(p.microseq_va);
    w.microseq_size = 0x300u32.into();
    w.save_area = FwPtr::from_va(p.save_area_va);
    w.cdm_end_m4 = FwPtr::from_va(cdm_end - 4);
    w.dispatch_cfg = 0x5402_4201u32.into();
    w.dispatch_enable = 1u32.into();
    w.identity_hi = ((identity >> 32) as u32).into();
    w.sampler_heap = FwPtr::from_va(sampler_heap);
    w.sampler_count = sampler_count.into();
    w.sampler_count_plus1 = (if sampler_count == 0 { 0 } else { sampler_count + 1 }).into();
    w.driver_stamp = FwPtr::from_va(p.driver_stamp_va);
    w.fw_stamp = FwPtr::from_va(p.fw_stamp_va);
    w.stamp_value = p.stamp_value.into();
    w.event_slot = p.event_slot.into();
    w.submit_flag = 1u32.into();
    w.identity_lo = (identity as u32).into();
    w.ordinal = p.ordinal.into();
    w.ts_start = FwPtr::from_va(p.ts_start_va);
    w.ts_end = FwPtr::from_va(p.ts_end_va);
    w.user_ts_start = FwPtr::from_va(p.user_ts_start_va);
    w.user_ts_end = FwPtr::from_va(p.user_ts_end_va);
    w.support = FwPtr::from_va(p.support_va);
    w.tail_flag_872 = 1;
    w.tail_cfg_874 = 0x21b00u32.into();
    w.tail_cfg_87c = 0x11700u32.into();
    w.tail_zero_883 = 0u64.into();
    w.tail_flag_88b = 1;
    Ok(ComputeWorkG16G::WIRE_SIZE)
}

fn encode_compute_microseq_g16g(
    p: &MicroseqComputeParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let ms = ComputeMicroseqG16G::wire_init_in_slice(out)?;
    ms.start_op = 0x0bu32.into();
    ms.regs_ptr = FwPtr::from_va(p.work_va + 0x20);
    ms.stats = FwPtr::from_va(p.stats_va);
    ms.queue = FwPtr::from_va(p.queue_va);
    ms.asid = p.asid.into();
    ms.start_flag = 1u32.into();
    ms.event_generation = p.event_generation.into();
    ms.cmd_info = FwPtr::from_va(p.work_va + 0x76c);
    ms.uuid = p.uuid.into();
    ms.support = FwPtr::from_va(p.support_va);
    ms.marker = FwPtr::from_va(p.marker_va);
    ms.scratch_0 = FwPtr::from_va(p.scratch_va);
    ms.scratch_1 = FwPtr::from_va(p.scratch_va + 0xf400);
    ms.scratch_2 = FwPtr::from_va(p.scratch_va + 0x1e800);
    ms.scratch_3 = FwPtr::from_va(p.scratch_va + 0x1f000);
    ms.work_tail_a = FwPtr::from_va(p.work_va + 0x8ac);
    ms.counter_lo = (p.counter as u32).into();
    ms.event_slot = p.event_slot.into();

    let user_ts = if p.user_ts_start_va != 0 || p.user_ts_end_va != 0 {
        p.work_va + 0x844
    } else {
        0
    };
    ms.ts_start.opcode = 0x8000_0003u32.into();
    ms.ts_start.flag_ptr = FwPtr::from_va(p.work_va + 0x82c);
    ms.ts_start.start_ptr = FwPtr::from_va(p.work_va + 0x834);
    ms.ts_start.update_ptr = FwPtr::from_va(p.work_va + 0x834);
    ms.ts_start.queue = FwPtr::from_va(p.queue_va);
    ms.ts_start.user_ts = FwPtr::from_va(user_ts);
    ms.ts_start.meta_ptr = FwPtr::from_va(p.work_va + 0x89c);
    ms.ts_start.cmd_ptr = FwPtr::from_va(p.work_va + 0x7dc);
    ms.ts_start.uuid = p.uuid.into();
    ms.ts_mid_flag = 1u32.into();

    ms.ts_end.opcode = 3u32.into();
    ms.ts_end.flag_ptr = FwPtr::from_va(p.work_va + 0x82c);
    ms.ts_end.start_ptr = FwPtr::from_va(p.work_va + 0x834);
    ms.ts_end.update_ptr = FwPtr::from_va(p.work_va + 0x83c);
    ms.ts_end.queue = FwPtr::from_va(p.queue_va);
    ms.ts_end.user_ts = FwPtr::from_va(user_ts);
    ms.ts_end.meta_ptr = FwPtr::from_va(p.work_va + 0x89c);
    ms.ts_end.cmd_ptr = FwPtr::from_va(p.work_va + 0x7dc);
    ms.ts_end.uuid = p.uuid.into();

    ms.fin_op = 0x0cu32.into();
    ms.fin_stats = FwPtr::from_va(p.stats_va);
    ms.fin_queue = FwPtr::from_va(p.queue_va);
    ms.fin_asid = p.asid.into();
    ms.fin_cmd_info = FwPtr::from_va(p.work_va + 0x76c);
    ms.fin_uuid = p.uuid.into();
    ms.fw_stamp = FwPtr::from_va(p.fw_stamp_va);
    ms.stamp_value = p.stamp_value.into();
    ms.self_support_ptr = FwPtr::from_va(p.microseq_va + 0x160);
    ms.restart_offset = ((-0x258i32) as u32).into();
    ms.fin_work_tail_a = FwPtr::from_va(p.work_va + 0x8ac);
    ms.fin_work_tail_b = FwPtr::from_va(p.work_va + 0x88c);
    ms.retire_op = 0x4000_0002u32.into();
    Ok(ComputeMicroseqG16G::WIRE_SIZE)
}

struct G16gGeom {
    tiles_x: u64,
    tiles_y: u64,
    size1: u64,
    size2: u64,
    size3: u64,
    x_blocks: u64,
    y_blocks: u64,
    screen: u64,
    pixels: u64,
    macro_size: u64,
    utile_config: u64,
    tib_blocks: u64,
}

fn g16g_render_geom(cmd: &kernel::uapi::drm_asahi_cmd_render) -> Result<G16gGeom, WireError> {
    let w = u64::from(cmd.width_px);
    let h = u64::from(cmd.height_px);
    let uw = u64::from(cmd.utile_width_px);
    let uh = u64::from(cmd.utile_height_px);
    let samples = u64::from(cmd.samples);
    if w == 0 || h == 0 || !matches!((uw, uh), (32, 32) | (32, 16) | (16, 16)) {
        return Err(WireError::Invalid);
    }
    let tx = w.div_ceil(32);
    let ty = h.div_ceil(32);
    let mx = (tx.div_ceil(4) + 3) & !3;
    let my = (ty.div_ceil(4) + 3) & !3;
    let ux = 32 / uw;
    let uy = 32 / uh;
    let sample_code = match samples {
        1 => 0u64,
        2 => 1,
        4 => 2,
        _ => return Err(WireError::Invalid),
    };
    let utile_config = ((uw / 16) << 12) | ((uh / 16) << 14) | sample_code;
    let sample_size = u64::from(cmd.sample_size_B);
    let tib_bytes = (uw * uh * samples * sample_size).div_ceil(2048);
    Ok(G16gGeom {
        tiles_x: tx,
        tiles_y: ty,
        size1: (5 * mx * my * ux * uy).div_ceil(4),
        size2: mx * my,
        size3: 2 * mx * my * ux * uy,
        x_blocks: 3 * mx | ((2 * mx) << 9) | (mx << 18),
        y_blocks: 3 * my | ((2 * my) << 9) | (my << 18),
        screen: ((ty - 1) << 12) | (tx - 1),
        pixels: (w - 1) | ((h - 1) << 16),
        macro_size: (my * uy) | ((mx * ux) << 16),
        utile_config,
        tib_blocks: tib_bytes,
    })
}

fn g16g_tib_encoding(tib_blocks: u64, samples: u64) -> u64 {
    let blocks = tib_blocks & 0x3f;
    if samples <= 1 {
        blocks
    } else {
        let banks = if tib_blocks > 64 {
            4
        } else if tib_blocks > 32 {
            2
        } else {
            1
        };
        ((samples * banks) << 16) | blocks
    }
}

fn encode_tiling_work_g16g(
    p: &MicroseqRenderParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    if out.len() < 0x940 {
        return Err(WireError::InvalidSize);
    }
    let c = p.cmd;
    let g = g16g_render_geom(c)?;
    let layers = u64::from(c.layers).max(1);
    let ta_off = |va: u64| -> Result<u64, WireError> {
        let off = va.checked_sub(TVB_CONTEXT_BASE).ok_or(WireError::Invalid)?;
        if off > u64::from(u32::MAX) {
            return Err(WireError::Overflow);
        }
        Ok(off)
    };
    let tilemap = ta_off(p.tilemap_va)?;
    let heapmeta = ta_off(p.heapmeta_va)?;
    let layermeta = ta_off(if p.layermeta_va != 0 {
        p.layermeta_va
    } else {
        p.heapmeta_va
    })?;
    let tpc = ta_off(p.tpc_va)?;
    let d1 = ta_off(p.deflake_1_va)?;
    let d2 = ta_off(p.deflake_2_va)?;
    let d3 = ta_off(p.deflake_3_va)?;
    let enc = ta_off(c.vdm_ctrl_stream_base)?;

    let target_layers = if layers > 1 {
        0xe000u64 | (layers - 1)
    } else {
        0x8000u64
    };
    let record_index = 0x8_0001u64 + p.scene_slot * 4;
    let ta_lifecycle = (u64::from(p.asid) << 32) | u64::from(p.ta_uuid);
    let ta_work_stamp = u64::from(p.ta_stamp);
    let is_mesh = p.mesh_payload_va.is_some();
    let ta_gate = if is_mesh {
        0x00ec_0040_0020u64
    } else {
        0x00a9_0040_0020u64
    };

    let regs: [(u32, u64); 65] = [
        (0x01748, 1),
        (0x10141, 512),
        (0x1c039, tilemap),
        (0x1c9c8, tilemap),
        (0x1c0a1, tpc),
        (0x1c031, heapmeta | (1u64 << 63)),
        (0x1c9c0, heapmeta | (1u64 << 63)),
        (0x1c051, 0x003a_0012_006b_0003),
        (0x1c061, 1),
        (0x10149, g.utile_config),
        (0x10139, c.ppp_multisamplectl),
        (0x10111, d1),
        (0x1c9b0, d1),
        (0x10119, d2),
        (0x1c9b8, d2),
        (0x1c958, 1),
        (0x1c950, d3 | (1u64 << 50)),
        (0x1c930, 0),
        (0x1c880, enc),
        (0x1c079, layermeta),
        (0x1c9d8, layermeta),
        (0x10151, 0),
        (0x1c199, 0),
        (0x1c1a1, 0),
        (0x1c1a9, 0),
        (0x1c1b1, 0),
        (0x1c1b9, 0),
        (0x1c8f8, 0x8860),
        (0x1c0b1, g.size1),
        (0x1c850, g.size1),
        (0x10131, 0x88),
        (0x10121, u64::from(c.ppp_ctrl)),
        (0x10129, g.pixels),
        (0x101b9, g.screen),
        (0x1c069, g.x_blocks),
        (0x1c071, g.y_blocks),
        (0x1c081, g.size2),
        (0x1c0a9, g.size3),
        (0x10171, 256),
        (0x10169, target_layers),
        (0x0a309, 0),
        (0x1c8e0, u64::MAX),
        (0x1c8e8, u64::MAX),
        (0x1c898, 0),
        (0x101e1, 28),
        (0x1c9e8, target_layers & 0x4fff),
        (0x1a099, 0),
        (0x1a0a1, 0),
        (0x1a069, 0),
        (0x1a071, 0),
        (0x1a0c9, 0),
        (0x1a0d1, 0),
        (0x101c9, 0),
        (0x0d471, 0),
        (0x1a0f1, 8),
        (0x10799, 0x00ff_0000),
        (0x1c830, u64::from(p.pb_slot)),
        (0x1ca30, p.cycle),
        (0x16c39, p.cycle),
        (0x1c910, record_index),
        (0x0a5a1, ta_gate),
        (0x0d419, 0x0000_0002_0000_0001),
        (0x1ca10, ta_lifecycle),
        (0x014a1, ta_lifecycle),
        (0x0a349, ta_lifecycle),
    ];
    // 6-entry stamp/status/launch trailer appended past `register_count` (`65`).
    let trailer: [(u32, u64); 6] = [
        (0x10209, ta_work_stamp),
        (0x1c9f0, ta_work_stamp),
        (0x14320, ta_work_stamp),
        (0x14308, 4),
        (0x14318, p.ta_status_va | 1),
        (0x01740, 1),
    ];

    let w = TilingWorkG16G::wire_init_in_slice(out)?;
    w.opcode = 0u32.into();
    w.ta_counter = p.ta_counter.into();
    w.asid = p.asid.into();
    w.notifier = FwPtr::from_va(p.notifier_va);
    w.pb_slot = u64::from(p.pb_slot).into();
    w.manager = FwPtr::from_va(p.manager_va);
    w.scene = FwPtr::from_va(p.scene_va);
    w.empty_buffer = FwPtr::from_va(p.empty_buffer_va);
    let reg_count: u16 = if let Some(payload_va) = p.mesh_payload_va {
        // Extended native-mesh TA list inserts `(0x1ca48, (2 << 56) | payload)`
        // after index 55 (`0x10799`) and drops the duplicate `0x10209` stamp.
        let mut idx = 0usize;
        for &(reg, val) in &regs[..56] {
            w.registers[idx].reg = reg.into();
            w.registers[idx].val = val.into();
            idx += 1;
        }
        w.registers[idx].reg = 0x1ca48u32.into();
        w.registers[idx].val = ((2u64 << 56) | payload_va).into();
        idx += 1;
        for &(reg, val) in regs[56..].iter().chain(&trailer[1..]) {
            w.registers[idx].reg = reg.into();
            w.registers[idx].val = val.into();
            idx += 1;
        }
        66
    } else {
        for (dst, &(reg, val)) in w.registers.iter_mut().zip(regs.iter().chain(trailer.iter())) {
            dst.reg = reg.into();
            dst.val = val.into();
        }
        regs.len() as u16
    };
    w.register_alias = FwPtr::from_va(p.ta_register_alias_va);
    w.register_count = reg_count.into();
    w.register_bytes = (reg_count * 12).into();
    w.tpc = FwPtr::from_va(p.tpc_va);
    w.tpc_size = ((g.size3 << 6) * layers).into();
    w.microseq = FwPtr::from_va(p.ta_microseq_va);
    w.microseq_size = 0x300u32.into();
    w.fr_event_slot = p.fr_event_slot.into();
    w.fr_stamp = p.fr_stamp.into();
    w.deflake_1_off = d1.into();
    w.lifecycle_hi = (ta_lifecycle >> 32).into();
    w.sentinel_848 = u32::MAX.into();
    let sc = u32::from(c.sampler_count);
    w.sampler_heap = FwPtr::from_va(c.sampler_heap);
    w.sampler_count = sc.into();
    w.sampler_count_plus1 = (if sc == 0 { 0 } else { sc + 1 }).into();
    w.flag_864 = 1;
    w.flag_86c = u32::from(is_mesh).into();
    w.driver_stamp = FwPtr::from_va(p.ta_driver_stamp_va);
    w.fw_stamp = FwPtr::from_va(p.ta_fw_stamp_va);
    w.ta_stamp = p.ta_stamp.into();
    w.ta_event_slot = p.ta_event_slot.into();
    w.ta_uuid = p.ta_uuid.into();
    w.layers_m1 = (layers - 1).into();
    w.ta_ts_start = FwPtr::from_va(p.ta_ts_start_va);
    w.ta_ts_end = FwPtr::from_va(p.ta_ts_end_va);
    w.user_ts_vtx_start = FwPtr::from_va(p.user_ts_vtx_start_va);
    w.user_ts_vtx_end = FwPtr::from_va(p.user_ts_vtx_end_va);
    w.tagged_support = tagged_page_g16g(p.support_va).into();
    let ta_size = if is_mesh { 0x13300u64 } else { 0xdaa0u64 };
    w.tail_flags_908 = (ta_size | if layers > 1 { 1u64 << 62 } else { 0 }).into();
    w.tagged_shared_tail = tagged_page_g16g(p.shared_tail_ta_va).into();
    Ok(TilingWorkG16G::WIRE_SIZE)
}

fn encode_tiling_microseq_g16g(
    p: &MicroseqRenderParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let ms = TilingMicroseqG16G::wire_init_in_slice(out)?;
    let work = p.ta_work_va;
    let queue = p.ta_queue_va;
    let user_ts = if p.user_ts_vtx_start_va != 0 || p.user_ts_vtx_end_va != 0 {
        work + 0x8d8
    } else {
        0
    };
    ms.start_op = 5u32.into();
    ms.regs_ptr = FwPtr::from_va(work + 0x40);
    ms.manager = FwPtr::from_va(p.manager_va);
    ms.scene = FwPtr::from_va(p.scene_va);
    ms.ta_stats = FwPtr::from_va(p.ta_stats_va);
    ms.queue = FwPtr::from_va(queue);
    ms.work_85c = FwPtr::from_va(work + 0x85c);
    ms.asid = p.asid.into();
    ms.ta_counter_lo = (p.ta_counter as u32).into();
    ms.pb_slot = u64::from(p.pb_slot).into();
    ms.work_784 = FwPtr::from_va(work + 0x784);
    ms.work_8a8 = FwPtr::from_va(work + 0x8a8);
    ms.ta_uuid = p.ta_uuid.into();
    ms.support = FwPtr::from_va(p.support_va);
    ms.ta_status_page = FwPtr::from_va(p.ta_status_va & !uat::PAGE_OFFSET_MASK);
    ms.start_flag = 1u64.into();
    ms.ta_event_slot = p.ta_event_slot.into();

    ms.ts_start.opcode = 0x8000_0003u32.into();
    ms.ts_start.flag_ptr = FwPtr::from_va(work + 0x8c0);
    ms.ts_start.start_ptr = FwPtr::from_va(work + 0x8c8);
    ms.ts_start.update_ptr = FwPtr::from_va(work + 0x8c8);
    ms.ts_start.queue = FwPtr::from_va(queue);
    ms.ts_start.user_ts = FwPtr::from_va(user_ts);
    ms.ts_start.meta_ptr = FwPtr::from_va(work + 0x928);
    ms.ts_start.cmd_ptr = FwPtr::from_va(work + 0x83c);
    ms.ts_start.uuid = p.ta_uuid.into();
    ms.ts_mid_flag = 1u32.into();

    ms.ts_end.opcode = 3u32.into();
    ms.ts_end.flag_ptr = FwPtr::from_va(work + 0x8c0);
    ms.ts_end.start_ptr = FwPtr::from_va(work + 0x8c8);
    ms.ts_end.update_ptr = FwPtr::from_va(work + 0x8d0);
    ms.ts_end.queue = FwPtr::from_va(queue);
    ms.ts_end.user_ts = FwPtr::from_va(user_ts);
    ms.ts_end.meta_ptr = FwPtr::from_va(work + 0x928);
    ms.ts_end.cmd_ptr = FwPtr::from_va(work + 0x83c);
    ms.ts_end.uuid = p.ta_uuid.into();

    ms.fin_op = 6u32.into();
    ms.fin_scene = FwPtr::from_va(p.scene_va);
    ms.fin_manager = FwPtr::from_va(p.manager_va);
    ms.fin_ta_stats = FwPtr::from_va(p.ta_stats_va);
    ms.fin_queue = FwPtr::from_va(queue);
    ms.fin_work_85c = FwPtr::from_va(work + 0x85c);
    ms.fin_asid = p.asid.into();
    ms.fin_work_784 = FwPtr::from_va(work + 0x784);
    ms.fin_ta_uuid = p.ta_uuid.into();
    ms.ta_fw_stamp = FwPtr::from_va(p.ta_fw_stamp_va);
    ms.ta_stamp = p.ta_stamp.into();
    ms.self_support_ptr = FwPtr::from_va(p.ta_microseq_va + 0x190);
    ms.restart_offset = ((-0x268i32) as u32).into();
    ms.work_918 = FwPtr::from_va(work + 0x918);
    ms.tail_flag_2f5 = 1;
    ms.retire_op = 0x4000_0002u32.into();
    Ok(TilingMicroseqG16G::WIRE_SIZE)
}

fn encode_fragment_work_g16g(
    p: &MicroseqRenderParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    if out.len() < 0xcc0 {
        return Err(WireError::InvalidSize);
    }
    let c = p.cmd;
    let g = g16g_render_geom(c)?;
    let layers = u64::from(c.layers).max(1);
    let samples = u64::from(c.samples).max(1);
    let tib_enc = g16g_tib_encoding(g.tib_blocks, samples);
    let layermeta = if p.layermeta_va != 0 {
        p.layermeta_va
    } else {
        p.heapmeta_va
    };
    let merge_x = if c.isp_merge_upper_x != 0 {
        u64::from(c.isp_merge_upper_x)
    } else {
        u64::from(
            (SoftF32::from_bits(0x3fdd_b3d9) / SoftF32::from_u32(u32::from(c.width_px))).to_bits(),
        )
    };
    let merge_y = if c.isp_merge_upper_y != 0 {
        u64::from(c.isp_merge_upper_y)
    } else {
        u64::from(
            (SoftF32::from_bits(0x3fdd_b3d9) / SoftF32::from_u32(u32::from(c.height_px))).to_bits(),
        )
    };
    let tile_state = 0x3_717fu64
        | ((g.tiles_x - 1) << 44)
        | ((g.tiles_y - 1) << 53)
        | 0x20_0000_0000
        | if layers > 1 { 0x1_0000_0000 } else { 0 }
        | ((g.utile_config & 0xf000) << 28);
    let pipeline_va = |usc: u32| -> u64 {
        if usc == 0 {
            0
        } else {
            p.usc_exec_base + u64::from(usc)
        }
    };
    let load_pipe = pipeline_va(c.bg.usc);
    let load_bind = if c.bg.usc == 0 {
        0
    } else {
        0xffff_8000_0000_0000 | u64::from(c.bg.rsrc_spec)
    };
    let store_pipe = pipeline_va(c.eot.usc);
    let store_bind = u64::from(c.eot.rsrc_spec);
    let partial_load_pipe = pipeline_va(c.partial_bg.usc);
    let partial_load_bind = if c.partial_bg.usc == 0 {
        0
    } else {
        0xffff_8000_0000_0000 | u64::from(c.partial_bg.rsrc_spec)
    };
    let partial_store_pipe = pipeline_va(c.partial_eot.usc);
    let partial_store_bind = u64::from(c.partial_eot.rsrc_spec);
    let fr_lifecycle = (u64::from(p.asid) << 32) | u64::from(p.fr_uuid);
    let fr_work_stamp = u64::from(p.fr_stamp);
    let stencil_clear = u64::from(c.isp_bgobjvals) | 0x300;
    let proc_empty =
        (c.flags & kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_PROCESS_EMPTY_TILES) != 0;
    let dbias_is_int = if (c.flags
        & kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_DBIAS_IS_INT)
        != 0
    {
        1u64 << 18
    } else {
        0u64
    };
    let tile_config = 0x280u64
        | u64::from(layers > 1)
        | if proc_empty { 0x1_0000 } else { 0 };
    let few_primitives = u64::from(
        (c.flags & kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_FEW_PRIMITIVES) != 0,
    );
    let aux_fb_flags = 0xc000u64 | dbias_is_int | few_primitives;
    let aux_fb_pages = 0x10_0000u64;

    let regs: [(u32, u64); 81] = [
        (0x01739, 1),
        (0x10009, g.utile_config),
        (0x15379, store_bind),
        (0x15381, store_pipe),
        (0x15369, load_bind),
        (0x15371, load_pipe),
        (0x15131, merge_x),
        (0x15139, merge_y),
        (0x100a1, 0),
        (0x15069, 0),
        (0x15071, 0),
        (0x16058, 0),
        (0x10019, c.ppp_multisamplectl),
        (0x100b1, g.macro_size),
        (0x16030, g.macro_size),
        (0x100d9, g.screen),
        (0x0a301, 0),
        (0x10791, 0x00ff_0200),
        (0x16098, p.heapmeta_va),
        (0x15109, c.isp_scissor_base),
        (0x15101, c.isp_dbias_base),
        (0x15021, aux_fb_flags),
        (0x15211, (u64::from(c.height_px) << 32) | u64::from(c.width_px)),
        (0x15049, aux_fb_pages),
        (0x10051, tib_enc),
        (0x15321, u64::from(c.isp_zls_pixels)),
        (0x15301, u64::from(c.isp_bgobjdepth)),
        (0x15309, stencil_clear),
        (0x15311, c.isp_oclqry_base),
        (0x15319, c.zls_ctrl),
        (0x15349, 0x0404_0404),
        (0x15351, 0),
        (0x15329, c.depth.base),
        (0x15331, c.depth.base),
        (0x15339, c.stencil.base),
        (0x15341, c.stencil.base),
        (0x15231, 0),
        (0x15221, 0),
        (0x15239, 0),
        (0x15229, 0),
        (0x15401, u64::from(c.depth.stride)),
        (0x15421, u64::from(c.depth.stride)),
        (0x15409, u64::from(c.stencil.stride)),
        (0x15429, u64::from(c.stencil.stride)),
        (0x153c1, c.depth.comp_base),
        (0x15411, u64::from(c.depth.comp_stride)),
        (0x153c9, c.depth.comp_base),
        (0x15431, u64::from(c.depth.comp_stride)),
        (0x153d1, c.stencil.comp_base),
        (0x15419, u64::from(c.stencil.comp_stride)),
        (0x153d9, c.stencil.comp_base),
        (0x15439, u64::from(c.stencil.comp_stride)),
        (0x16429, p.tilemap_va),
        (0x16060, layermeta),
        (0x16431, (4 * g.size1) << 24),
        (0x10039, tile_config),
        (0x16020, 0),
        (0x16451, 0),
        (0x15359, 0),
        (0x100b8, 0x8860),
        (0x16461, p.aux_fb_va),
        (0x16090, p.aux_fb_va),
        (0x101e9, 28),
        (0x160a8, 0),
        (0x16068, tile_state),
        (0x1a0a9, 0),
        (0x1a0b1, 0),
        (0x1a079, 0),
        (0x1a081, 0),
        (0x1a0d9, 0),
        (0x1a0e1, 0),
        (0x101c1, 0),
        (0x0d469, 0),
        (0x1a0f9, 8),
        (0x0a5a9, 0x00d5_0040_0020),
        (0x0d429, 0x0000_0002_0000_0001),
        (0x160e0, fr_lifecycle),
        (0x01499, fr_lifecycle),
        (0x0a341, fr_lifecycle),
        (0x1c838, u64::from(p.pb_slot)),
        (0x1ca28, p.cycle),
    ];
    // 6-entry stamp/status/launch trailer appended past `register_count` (`81`);
    // Apple9 fragment launch issues `(0x01731, 1)` twice at the trailer tail.
    let trailer: [(u32, u64); 6] = [
        (0x10211, fr_work_stamp),
        (0x10420, fr_work_stamp),
        (0x14048, 4),
        (0x14080, p.fr_status_va | 1),
        (0x01731, 1),
        (0x01731, 1),
    ];

    let w = FragmentWorkG16G::wire_init_in_slice(out)?;
    w.opcode = 1u32.into();
    w.fr_counter = p.fr_counter.into();
    w.asid = p.asid.into();
    w.microseq = FwPtr::from_va(p.fr_microseq_va);
    w.microseq_size = 0x380u32.into();
    w.notifier = FwPtr::from_va(p.notifier_va);
    w.manager = FwPtr::from_va(p.manager_va);
    w.scene = FwPtr::from_va(p.scene_va);
    w.empty_buffer = FwPtr::from_va(p.empty_buffer_va);
    w.tilemap = FwPtr::from_va(p.tilemap_va);
    w.ppp_multisamplectl = c.ppp_multisamplectl.into();
    w.samples = (samples as u32).into();
    w.macro_size = (g.macro_size as u32).into();
    w.merge_x = (merge_x as u32).into();
    w.merge_y = (merge_y as u32).into();
    w.total_tiles = (g.tiles_x * g.tiles_y).into();
    for (dst, &(reg, val)) in w.registers.iter_mut().zip(regs.iter().chain(trailer.iter())) {
        dst.reg = reg.into();
        dst.val = val.into();
    }
    w.aux_const_0 = 0x008c_0200_01dd_dc00u64.into();
    w.aux_const_1 = 0x0000_0a00_01de_1800u64.into();
    w.aux_const_2 = 0x008c_0202_0002_9800u64.into();
    w.aux_const_3 = 0x0000_2202_0003_9520u64.into();
    let reg_count = regs.len() as u16;
    w.register_alias = FwPtr::from_va(p.fr_register_alias_va);
    w.register_count = reg_count.into();
    w.register_bytes = (reg_count * 12).into();
    w.isp_dbias_base = FwPtr::from_va(c.isp_dbias_base);
    w.isp_scissor_base = FwPtr::from_va(c.isp_scissor_base);
    w.isp_oclqry_base = FwPtr::from_va(c.isp_oclqry_base);
    w.load_bind = load_bind.into();
    w.load_pipe = load_pipe.into();
    w.partial_load_bind = partial_load_bind.into();
    w.partial_load_pipe = partial_load_pipe.into();
    w.zls_ctrl = c.zls_ctrl.into();
    w.zls_flags_940 = 0x0404_0404u32.into();
    w.depth_base_0 = FwPtr::from_va(c.depth.base);
    w.depth_stride = u64::from(c.depth.stride).into();
    w.depth_comp_stride = u64::from(c.depth.comp_stride).into();
    w.depth_base_1 = FwPtr::from_va(c.depth.base);
    w.depth_base_2 = FwPtr::from_va(c.depth.base);
    w.depth_comp_base = FwPtr::from_va(c.depth.comp_base);
    w.stencil_base_0 = FwPtr::from_va(c.stencil.base);
    w.stencil_stride = u64::from(c.stencil.stride).into();
    w.stencil_comp_stride = u64::from(c.stencil.comp_stride).into();
    w.stencil_base_1 = FwPtr::from_va(c.stencil.base);
    w.stencil_base_2 = FwPtr::from_va(c.stencil.base);
    w.stencil_comp_base = FwPtr::from_va(c.stencil.comp_base);
    w.tib_enc = (tib_enc as u32).into();
    w.aux_fb_flags = aux_fb_flags.into();
    w.dimensions = ((u64::from(c.height_px) << 32) | u64::from(c.width_px)).into();
    w.aux_fb_pages = aux_fb_pages.into();
    w.tile_config = tile_config.into();
    w.store_bind = (store_bind as u32).into();
    w.store_pipe = store_pipe.into();
    w.partial_store_bind = (partial_store_bind as u32).into();
    w.partial_store_pipe = partial_store_pipe.into();
    w.isp_bgobjdepth = c.isp_bgobjdepth.into();
    w.isp_bgobjvals = ((c.isp_bgobjvals & 0xff) | 0x300).into();
    w.sample_size = u64::from(c.sample_size_B).into();
    w.isp_zls_pixels = u64::from(c.isp_zls_pixels).into();
    w.lifecycle_hi = (fr_lifecycle >> 32).into();
    w.sentinel_b90 = u32::MAX.into();
    let sc = u32::from(c.sampler_count);
    w.sampler_heap = FwPtr::from_va(c.sampler_heap);
    w.sampler_count = sc.into();
    w.sampler_count_plus1 = (if sc == 0 { 0 } else { sc + 1 }).into();
    w.process_empty_tiles = u32::from(proc_empty).into();
    w.flag_ba8 = 1u32.into();
    w.is_msaa = u32::from(samples > 1).into();
    w.driver_stamp = FwPtr::from_va(p.fr_driver_stamp_va);
    w.fw_stamp = FwPtr::from_va(p.fr_fw_stamp_va);
    w.fr_stamp = p.fr_stamp.into();
    w.fr_event_slot = p.fr_event_slot.into();
    w.submit_flag = 1u32.into();
    w.fr_uuid = p.fr_uuid.into();
    w.layers_m1 = (layers - 1).into();
    w.fr_ts_start = FwPtr::from_va(p.fr_ts_start_va);
    w.fr_ts_end = FwPtr::from_va(p.fr_ts_end_va);
    w.user_ts_frag_start = FwPtr::from_va(p.user_ts_frag_start_va);
    w.user_ts_frag_end = FwPtr::from_va(p.user_ts_frag_end_va);
    w.tagged_support = tagged_page_g16g(p.support_va).into();
    w.tail_flags_c50 = (0x113a0 | if layers > 1 { 1u64 << 62 } else { 0 }).into();
    w.tagged_shared_tail = tagged_page_g16g(p.shared_tail_fr_va).into();
    w.tail_const_c80 = 0x1_0000_0000u64.into();
    Ok(FragmentWorkG16G::WIRE_SIZE)
}

fn encode_fragment_microseq_g16g(
    p: &MicroseqRenderParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let ms = FragmentMicroseqG16G::wire_init_in_slice(out)?;
    let work = p.fr_work_va;
    let queue = p.fr_queue_va;
    let user_ts = if p.user_ts_frag_start_va != 0 || p.user_ts_frag_end_va != 0 {
        work + 0xc20
    } else {
        0
    };
    ms.start_op = 7u32.into();
    ms.regs_ptr = FwPtr::from_va(work + 0x80);
    ms.scene = FwPtr::from_va(p.scene_va);
    ms.fr_stats = FwPtr::from_va(p.fr_stats_va);
    ms.work_b70 = FwPtr::from_va(work + 0xb70);
    ms.scene_54 = FwPtr::from_va(p.scene_va + 0x54);
    ms.work_bb0 = FwPtr::from_va(work + 0xbb0);
    ms.work_bb4 = FwPtr::from_va(work + 0xbb4);
    ms.queue = FwPtr::from_va(queue);
    ms.work = FwPtr::from_va(work);
    ms.asid = p.asid.into();
    ms.ta_counter_lo = (p.ta_counter as u32).into();
    ms.pb_slot = u64::from(p.pb_slot).into();
    ms.work_a58 = FwPtr::from_va(work + 0xa58);
    ms.work_bf0 = FwPtr::from_va(work + 0xbf0);
    ms.fr_uuid = p.fr_uuid.into();
    ms.support = FwPtr::from_va(p.support_va);
    ms.fr_status_page = FwPtr::from_va(p.fr_status_va & !uat::PAGE_OFFSET_MASK);
    ms.fr_event_slot = p.fr_event_slot.into();
    ms.start_flag = 1u32.into();

    ms.ts_start.opcode = 0x8000_0003u32.into();
    ms.ts_start.flag_ptr = FwPtr::from_va(work + 0xc08);
    ms.ts_start.start_ptr = FwPtr::from_va(work + 0xc10);
    ms.ts_start.update_ptr = FwPtr::from_va(work + 0xc10);
    ms.ts_start.queue = FwPtr::from_va(queue);
    ms.ts_start.user_ts = FwPtr::from_va(user_ts);
    ms.ts_start.meta_ptr = FwPtr::from_va(work + 0xc70);
    ms.ts_start.cmd_ptr = FwPtr::from_va(work + 0xb84);
    ms.ts_start.uuid = p.fr_uuid.into();
    ms.ts_mid_flag = 1u32.into();

    ms.ts_end.opcode = 3u32.into();
    ms.ts_end.flag_ptr = FwPtr::from_va(work + 0xc08);
    ms.ts_end.start_ptr = FwPtr::from_va(work + 0xc10);
    ms.ts_end.update_ptr = FwPtr::from_va(work + 0xc18);
    ms.ts_end.queue = FwPtr::from_va(queue);
    ms.ts_end.user_ts = FwPtr::from_va(user_ts);
    ms.ts_end.meta_ptr = FwPtr::from_va(work + 0xc70);
    ms.ts_end.cmd_ptr = FwPtr::from_va(work + 0xb84);
    ms.ts_end.uuid = p.fr_uuid.into();

    ms.fin_op = 8u32.into();
    ms.fin_fr_uuid = p.fr_uuid.into();
    ms.fr_fw_stamp = FwPtr::from_va(p.fr_fw_stamp_va);
    ms.fr_stamp = p.fr_stamp.into();
    ms.fin_scene = FwPtr::from_va(p.scene_va);
    ms.fin_manager = FwPtr::from_va(p.manager_va);
    ms.fin_flag_2b4 = 1u32.into();
    ms.fin_fr_stats = FwPtr::from_va(p.fr_stats_va);
    ms.fin_work_bb0 = FwPtr::from_va(work + 0xbb0);
    ms.fin_work_bb4 = FwPtr::from_va(work + 0xbb4);
    ms.fin_work_b70 = FwPtr::from_va(work + 0xb70);
    ms.fin_queue = FwPtr::from_va(queue);
    ms.fin_work = FwPtr::from_va(work);
    ms.fin_asid = p.asid.into();
    ms.fin_work_a58 = FwPtr::from_va(work + 0xa58);
    ms.self_support_ptr = FwPtr::from_va(p.fr_microseq_va + 0x1b0);
    ms.restart_offset = ((-0x288i32) as u32).into();
    ms.work_c60 = FwPtr::from_va(work + 0xc60);
    ms.tail_tag_335 = 0x0000_1101_0000_0001u64.into();
    ms.retire_op = 0x4000_0002u32.into();
    Ok(FragmentMicroseqG16G::WIRE_SIZE)
}

fn write_notifier_header_g16g(
    threshold_va: u64,
    event_gen: u32,
    asid: u32,
    out: &mut [u8],
) -> Result<(), WireError> {
    NotifierG16G::wire_from_bytes_mut(out)?.write_header(threshold_va, event_gen, asid);
    Ok(())
}

pub(crate) const CODEC_G16G: MicroseqCodec = MicroseqCodec {
    ring_capacity: 0x500,
    outer_slot_size: 0x18,
    encode_queue_info: encode_queue_info_g16g,
    encode_ring_state: encode_ring_state_g16g,
    encode_context: encode_context_g16g,
    notifier_size: NotifierG16G::WIRE_SIZE,
    encode_notifier: encode_notifier_g16g,
    write_notifier_header: Some(write_notifier_header_g16g),
    encode_outer_slot: encode_outer_slot_g16g,
    encode_barrier: encode_barrier_g16g,
    encode_init_bm: encode_init_bm_g16g,
    encode_cdm_trampoline: Some(encode_cdm_trampoline_g16g),
    encode_compute_work: encode_compute_work_g16g,
    encode_compute_microseq: encode_compute_microseq_g16g,
    encode_tiling_work: encode_tiling_work_g16g,
    encode_tiling_microseq: encode_tiling_microseq_g16g,
    encode_fragment_work: encode_fragment_work_g16g,
    encode_fragment_microseq: encode_fragment_microseq_g16g,
};

/// Apple9 Base M4 (`G16G`) microsequence profile (`0x05..0x0c`, no `WaitForIdle`, 32 triplets).
pub(crate) const MICROSEQ_PROFILE_G16G: MicroseqProfile = MicroseqProfile {
    flavor: MicroseqFlavor::Apple9G16G,
    codec: CODEC_G16G,
    opcodes: MicroseqOpcodes {
        start_vertex: 0x05,
        finalize_vertex: 0x06,
        start_fragment: 0x07,
        finalize_fragment: 0x08,
        start_compute: 0x0b,
        finalize_compute: 0x0c,
        wait_for_idle: None,
        timestamp_start: 0x8000_0003,
        timestamp_end: 0x0000_0003,
        retire_stamp: 0x4000_0002,
    },
    uses_sgx_mmio_cursors: true,
    first_event_slot: 32,
    max_event_slots: 128,
    dual_alias_work_slots: true,
    has_cdm_trampoline: true,
    has_attachments: false,
    cdm_save_size: 0x2000,
    tiling_control: 0,
    has_fw_user_timestamp_ops: true,
    // Per-cluster `0x1ca48` free-list DRAM aperture: 256 KiB (`0x4_0000`) per
    // geometry cluster x 2 clusters on T8132 = 512 KiB (`0x8_0000`).
    native_mesh: Some(NativeMeshSpec {
        payload_size: 0x8_0000,
        payload_align: 0x4000,
        flist_resource_class: 2,
        flist_page_scale: 4,
        use_compact_va: false,
    }),
    close_context_opcode: Some(crate::fw::proto::ControlOpcode::CloseContext),
    uses_asc_cached_slots: true,
    notifier_active_links_offset: Some(core::mem::offset_of!(NotifierG16G, active_links) as u64),
    batches_render_notifiers: true,
    bumps_operand_aux: true,
    tracks_tvb_submissions: true,
};

pub(crate) const OPERAND_SPEC_G16G: OperandPoolSpec = OperandPoolSpec::DirectFList {
    slot_start: 3,
    slot_end: 59,
    // 16 x 2 MiB buffers per stage: 8,192 4 KiB pages, a power of two that
    // evenly divides the 524,288-entry directory.
    compute: OperandStageSpec {
        alloc_buffers: 16,
        initial_registered: 16,
        buffer_size: 0x20_0000,
        buffer_stride: 0x20_8000,
        directory_size: 0x40_0000,
        table_flag: 1u64 << 61,
        fixed_vm_offset: None,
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
        fixed_vm_offset: None,
        needs_ctrl_registration: false,
        repeat_directory: true,
    },
};

pub(crate) const TVB_SPEC_G16G: TvbSpec = TvbSpec::Compact(CompactTvbSpec {
    max_pb_slots: 0,
    block_size: 0x2_0000,
    block_stride: 0x2_8000,
    page_size: 0x8000,
    pages_per_block: 4,
    init_blocks: 11,
    max_blocks: 6579,
    page_list_size: 0x1_c000,
    block_list_size: 0x1_0000,
    gpu_page_list_va: TVB_CONTEXT_BASE + 0x0025_8000,
    gpu_aux_va: TVB_CONTEXT_BASE + 0x0024_8000,
    gpu_aux_size: uat::PAGE_SIZE,
    gpu_scene_base_va: TVB_CONTEXT_BASE + 0x0024_0000,
    gpu_scene_base_size: uat::PAGE_SIZE,
    gpu_scene_slots_va: TVB_CONTEXT_BASE + 0x08_0000,
    scene_slot_stride: 4,
    initial_block_id: 0x11,
    scene_table_slots: 80,
    cycle_base: 0x24_0000,
    cycle_stride: 0x30,
    scene_slot0_separate: false,
    pool_a_entries: 0,
    ta_status_low_va: 0,
    fr_status_low_va: 0,
    reserve_pages: 0x2244,
    block_id_skip_6: false,
    growth_mode: TvbGrowthMode::Geometric3x,
    first_grow_maint: false,
    reply_clears_context_word: false,
    reply_echoes_halt_count: true,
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
    scene_cycle_period: 0,
    seed_scene_active: true,
});

pub(crate) const SCRATCH_SPEC_G16G: ScratchSpec = ScratchSpec::Compact(CompactScratchSpec {
    deflake_va: TVB_CONTEXT_BASE + 0x06_8000,
    deflake_size: 0x1_0000,
    deflake_offsets: [0x560, 0x60, 0],
    aux_fb_va: TVB_CONTEXT_BASE + 0x4d_0000,
    aux_fb_size: uat::PAGE_SIZE,
    aux_fb_seed: Some((0x600, 0x6000_0000, 0x35b)),
    ta_status_va: TVB_CONTEXT_BASE + 0x07_8000,
    fr_status_va: TVB_CONTEXT_BASE + 0x49_0000,
    maps_status_in_scratch: true,
    tpc_multiplier: 1,
    layered_heapmeta_offset: 0x100,
    layered_layermeta_after_heapmeta: 0,
    uses_upper_root: false,
    cluster_tilemap_splits: 0,
    cluster_meta_size: 0,
});

pub(crate) const BOOT_PROFILE_G16G: BootProfile = BootProfile {
    abi: ChipAbi::G16G,
    clusters: 1,
    sgx_phys_base: SGX_PHYS_BASE,
    cdm_save_aux_offsets: [0x1480, 0x1488, 0x1490, 0x1498],
    operand_state_offsets: [0x1_2800, 0x1_3000, 0x0_9405, 0x1_2400, 0x5, 0x0_9000],
    operand_state_bytes: 0x1_8000,
    operand_buffer_size: 0x20_0000,
    operand_buffer_stride: 0x20_8000,
    operand_initial_buffers: 20,
    default_max_power_mw: 18_000,
    fast_die0_limit_temp: 110,
    fast_die0_release_temp: 80,
    firmware_sw_interrupt: Some(0x3_8101_4048),
    default_active_mcc_mask: 0x3,
    default_sample_period_ms: 8,
    default_sample_period_aic_clks: 200_000,
    default_gpc_enabled: true,
    region_c_size: 0x4000,
    primary_status_size: 0x4000,
    region_c_defaults: REGION_C_DEFAULTS,
    primary_status_defaults: &[],
    power_spec: PowerSpec::PmpActivityVoteOnly,
    default_max_pstate: 10,
    opp_promote_group5_row6: false,
    default_core_mask: None,
    g16_hwdata: None,
};

const COMPAT_G16G: &[[u32; 3]] = &[[26, 6, 2]];

/// Base Apple M4 (`T8132` / `G16G`) static configuration.
pub(crate) const CHIP_T8132_G16G: ChipConfig = ChipConfig {
    name: "Apple M4 (G16G)",
    chip_id: 0x8132,
    gpu_gen: GpuGen::G16,
    gpu_variant: GpuVariant::G,
    abi: ChipAbi::G16G,
    expected_hw_gen: 0x0a,
    expected_hw_variant: 0x02,
    num_ascs: 1,
    submission: SubmissionModel::Microsequence,
    sgx_mmio_large: true,
    needs_l2_region: true,
    needs_firmware_region: true,
    fault_reg_layout: FaultRegLayout::AscPrivate,
    core_mask_layout: CoreMaskLayout::PackedG14X,
    uses_asc_private_fw_pages: true,
    supports_soft_faults: true,
    supports_shader_helpers: false,
    evictable_backing: true,
    extra_render_flags: 0,
    accepted_fw_compats: COMPAT_G16G,
    uat: UatConfig {
        ias: 42,
        oas: 42,
        vm_start: uat::PAGE_SIZE as u64,
        vm_end: (1u64 << 42) - 2 * (uat::PAGE_SIZE as u64),
        vm_kernel_min_size: 0x5000_0000, // 1.25 GiB (fits full 6579 TVB blocks)
        fw_arena_base: 0xffff_fc22_0000_0000,
        fw_arena_size: 20u64 << 30,
        dummy_unk_page_va: None,
        // Reserve `[0x70_0000_0000, 0x77_0000_0000)` for `ctx0_alias_base` work
        // aliases (`0x71_3ffe_8000..0x76_3ffe_8000`) below `TVB_CONTEXT_BASE`.
        reserved_user_va: Some((0x70_0000_0000, 0x07_0000_0000)),
        vdm_va_window: Some((TVB_CONTEXT_BASE, TVB_CONTEXT_BASE + (1u64 << 32))),
        reserved_boot_asids: 3,
        upper_root: UpperRootPolicy::None,
        usc_base: UscBasePolicy::Fixed(layout::USC_EXEC_BASE),
        needs_handoff_dekker: false,
        ctx0_alias_base: Some(0x70_0000_0000),
        compact_dynamic_size: 0x0300_0000,
        has_compact_high_overflow: true,
        secondary_l0_mirror: false,
    },
    doorbells: DOORBELLS_G16G,
    timestamp: TimestampSpec::FirmwareAperture {
        base_va: TIMESTAMP_BASE_VA,
        size: 0x0400_0000,
        align_required: 8,
    },
    operand_pool: OPERAND_SPEC_G16G,
    tvb: TVB_SPEC_G16G,
    scratch: SCRATCH_SPEC_G16G,
    scheduled: None,
    microseq: Some(&MICROSEQ_PROFILE_G16G),
    boot_profile: &BOOT_PROFILE_G16G,
    alternate_variants: &[],
};
