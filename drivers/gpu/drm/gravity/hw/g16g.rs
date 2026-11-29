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
        put_u16,
        put_u32,
        put_u64,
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
    for (off, val) in [(0usize, 1u32), (0x1c, 0x40_0000 / 8), (0x28, 1)] {
        put_u32(&mut out, off, val);
    }
    put_u64(&mut out, 0x14, 0x70_0000_0000);
    put_u64(&mut out, 0x30, OPERAND_TABLE_VA);
    put_u64(&mut out, 0x4c, CONTROL_AUX_VA);
    out
}

/// Opening control ring pair (`0x16` + `0x20`) published after firmware consumes slot 0.
pub(crate) fn encode_opening_control() -> [u8; 0x80] {
    let mut out = [0u8; 0x80];
    put_u32(&mut out, 0, 0x16);
    let rec = &mut out[0x40..];
    for (off, val) in [(0usize, 0x20u32), (4, 1), (8, 0x3f), (0x2c, 20 * 8), (0x34, 1)] {
        put_u32(rec, off, val);
    }
    put_u64(rec, 0x14, CONTROL_DATA_VA);
    put_u64(rec, 0x1c, OPERAND_TABLE_VA);
    put_u64(rec, 0x24, OPERAND_TABLE_VA);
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
    (0x0998, 32),
    (0x099c, 8),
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

#[inline]
fn tagged_page_g16g(address: u64) -> u64 {
    (1u64 << 56) | (address >> 8)
}

fn encode_queue_info_g16g(p: &MicroseqQueueParams, out: &mut [u8]) -> Result<usize, WireError> {
    let priority = QueuePriority::from_raw(p.priority).ok_or(WireError::Invalid)?;
    let rec = QueueRecordG16G::new_with_private(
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
    count: u32,
    asid: u32,
    out: &mut [u8],
) -> Result<usize, WireError> {
    if out.len() < 0x100 {
        return Err(WireError::InvalidSize);
    }
    out[..0x100].fill(0);
    put_u64(out, 0x00, threshold_va);
    put_u32(out, 0x08, event_gen);
    put_u32(out, 0x0c, count);
    put_u32(out, 0x10, 0x50);
    put_u32(out, 0x24, asid);
    Ok(0x100)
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
    if out.len() < 0x40 {
        return Err(WireError::InvalidSize);
    }
    out[..0x40].fill(0);
    put_u32(out, 0x00, 4);
    put_u64(out, 0x04, p.wait_stamp_va);
    put_u64(out, 0x0c, p.wait_stamp_va);
    put_u32(out, 0x14, p.wait_value);
    put_u32(out, 0x20, p.wait_event_slot);
    put_u32(out, 0x24, p.stamp_self);
    put_u32(out, 0x28, p.uuid);
    if p.external {
        put_u32(out, 0x30, 1);
    }
    Ok(0x40)
}

fn encode_init_bm_g16g(p: &MicroseqInitBmParams, out: &mut [u8]) -> Result<usize, WireError> {
    if out.len() < 0x40 {
        return Err(WireError::InvalidSize);
    }
    out[..0x40].fill(0);
    put_u32(out, 0x00, 6);
    put_u32(out, 0x04, p.asid);
    put_u32(out, 0x08, p.pb_slot);
    put_u32(out, 0x10, p.block_count);
    put_u64(out, 0x14, p.manager_va);
    put_u32(out, 0x1c, p.stamp_value);
    Ok(0x40)
}

fn encode_cdm_trampoline_g16g(stream_va: u64, out: &mut [u8; 12]) {
    put_u32(out, 0, 0x600f_ffff);
    put_u32(out, 4, 0x2000_0000 | ((stream_va >> 32) as u32));
    put_u32(out, 8, stream_va as u32);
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
    out[..0x8c0].fill(0);
    put_u32(out, 0x00, 3);
    put_u64(out, 0x04, p.counter);
    put_u32(out, 0x0c, p.asid);
    put_u64(out, 0x10, p.notifier_va);

    let reg_identity = (1u64 << 32) + 1;
    let identity = (1u64 << 32) | u64::from(p.uuid);
    let helper_bin = if p.cmd.helper.binary == 0 {
        0
    } else {
        p.usc_exec_base + u64::from(p.cmd.helper.binary)
    };
    let registers: [(u32, u64); 28] = [
        (0x1a510, p.save_area_va),
        (0x1a420, p.cdm_entry_va.unwrap_or(cdm)),
        (0x1a4d0, p.save_area_va + 0x1480),
        (0x1a4d8, p.save_area_va + 0x1488),
        (0x1a4e0, p.save_area_va + 0x1490),
        (0x1a4e8, p.save_area_va + 0x1498),
        (0x10061, p.usc_exec_base),
        (0x11801, helper_bin),
        (0x11809, p.cmd.helper.data),
        (0x11f71, u64::from(p.cmd.helper.cfg)),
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
    for (idx, &(reg, val)) in registers.iter().enumerate() {
        put_u32(out, 0x20 + idx * 12, reg);
        put_u64(out, 0x24 + idx * 12, val);
    }

    let sampler_count = p.cmd.sampler_count;
    let sampler_heap = if sampler_count == 0 {
        0xffff_ffffu64
    } else {
        p.cmd.sampler_heap
    };
    for (off, val) in [
        (0x720usize, p.register_alias_va),
        (0x760, p.microseq_va),
        (0x798, p.save_area_va),
        (0x7a0, cdm_end - 4),
        (0x7e8, sampler_heap),
        (0x800, p.driver_stamp_va),
        (0x808, p.fw_stamp_va),
        (0x834, p.ts_start_va),
        (0x83c, p.ts_end_va),
        (0x86a, p.support_va),
        (0x883, 0),
    ] {
        put_u64(out, off, val);
    }
    for (off, val) in [
        (0x728usize, (registers.len() as u32) | (((registers.len() * 12) as u32) << 16)),
        (0x768, 0x300),
        (0x7c8, 0x5402_4201),
        (0x7cc, 1),
        (0x7e0, (identity >> 32) as u32),
        (0x7f0, sampler_count),
        (0x7f4, if sampler_count == 0 { 0 } else { sampler_count + 1 }),
        (0x810, p.stamp_value),
        (0x814, p.event_slot),
        (0x81c, 1),
        (0x820, identity as u32),
        (0x828, p.ordinal),
        (0x874, 0x21b00),
        (0x87c, 0x11700),
    ] {
        put_u32(out, off, val);
    }
    out[0x872] = 1;
    out[0x88b] = 1;
    Ok(0x8c0)
}

fn encode_compute_microseq_g16g(
    p: &MicroseqComputeParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    if out.len() < 0x300 {
        return Err(WireError::InvalidSize);
    }
    out[..0x300].fill(0);
    for (off, val) in [
        (0x00usize, 0x0bu32),
        (0x2c, p.asid),
        (0x30, 1),
        (0x34, p.event_generation),
        (0x50, p.uuid),
        (0x1b0, p.counter as u32),
        (0x1b8, p.event_slot),
        (0x208, 1),
        (0x258, 0x0c),
        (0x26c, p.asid),
        (0x27c, p.uuid),
        (0x28c, p.stamp_value),
        (0x2bc, (-0x258i32) as u32),
        (0x2d4, 0x4000_0002),
    ] {
        put_u32(out, off, val);
    }
    for (off, val) in [
        (0x14usize, p.work_va + 0x20),
        (0x1c, p.stats_va),
        (0x24, p.queue_va),
        (0x44, p.work_va + 0x76c),
        (0x160, p.support_va),
        (0x178, p.marker_va),
        (0x188, p.scratch_va),
        (0x190, p.scratch_va + 0xf400),
        (0x198, p.scratch_va + 0x1e800),
        (0x1a0, p.scratch_va + 0x1f000),
        (0x1a8, p.work_va + 0x8ac),
        (0x25c, p.stats_va),
        (0x264, p.queue_va),
        (0x270, p.work_va + 0x76c),
        (0x284, p.fw_stamp_va),
        (0x2b4, p.microseq_va + 0x160),
        (0x2c1, p.work_va + 0x8ac),
        (0x2c9, p.work_va + 0x88c),
    ] {
        put_u64(out, off, val);
    }
    for (base, opcode, update) in [(0x1bcusize, 0x8000_0003u32, 0x834u64), (0x20c, 3, 0x83c)] {
        put_u32(out, base, opcode);
        for (off, val) in [
            (4usize, p.work_va + 0x82c),
            (12, p.work_va + 0x834),
            (20, p.work_va + update),
            (28, p.queue_va),
            (44, p.work_va + 0x89c),
            (52, p.work_va + 0x7dc),
        ] {
            put_u64(out, base + off, val);
        }
        put_u32(out, base + 68, p.uuid);
    }
    Ok(0x300)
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
    let utile_code = match (uw, uh) {
        (32, 32) => 0u64,
        (32, 16) => 1,
        _ => 2,
    };
    let utile_config = (utile_code << 12) | (samples << 8) | 0x40;
    let sample_size = u64::from(cmd.sample_size_B).max(4);
    let tib_bytes = (uw * uh * samples * sample_size).div_ceil(2048).max(1);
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
    let ta_lifecycle = (1u64 << 32) | u64::from(p.ta_uuid);
    let ta_work_stamp = u64::from(p.ta_stamp);
    let vtx_helper_bin = if c.vertex_helper.binary == 0 {
        0
    } else {
        p.usc_exec_base + u64::from(c.vertex_helper.binary)
    };

    let regs: [(u32, u64); 75] = [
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
        (0x10061, p.usc_exec_base),
        (0x11801, vtx_helper_bin),
        (0x11809, c.vertex_helper.data),
        (0x11f71, u64::from(c.vertex_helper.cfg)),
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
        (0x0a5a1, 0x0002_0000_0040_0020),
        (0x0d419, 0x0000_0002_0000_0001),
        (0x1ca10, ta_lifecycle),
        (0x014a1, ta_lifecycle),
        (0x0a349, ta_lifecycle),
        (0x10209, ta_work_stamp),
        (0x1c9f0, ta_work_stamp),
        (0x14320, ta_work_stamp),
        (0x14308, 0x0001_0000_0000_0000),
        (0x14318, p.ta_status_va | 1),
        (0x01740, 1),
    ];

    out[..0x940].fill(0);
    put_u32(out, 0x00, 0);
    put_u64(out, 0x04, p.ta_counter);
    put_u32(out, 0x0c, p.asid);
    put_u64(out, 0x10, p.notifier_va);
    put_u64(out, 0x18, u64::from(p.pb_slot));
    put_u64(out, 0x20, p.manager_va);
    put_u64(out, 0x28, p.scene_va);
    put_u64(out, 0x30, p.empty_buffer_va);
    for (i, &(reg, val)) in regs.iter().enumerate() {
        put_u32(out, 0x40 + i * 12, reg);
        put_u64(out, 0x44 + i * 12, val);
    }
    put_u64(out, 0x740, p.ta_register_alias_va);
    put_u16(out, 0x748, regs.len() as u16);
    put_u16(out, 0x74a, (regs.len() * 12) as u16);
    put_u64(out, 0x760, p.tpc_va);
    put_u64(out, 0x768, (g.size3 << 6) * layers);
    put_u64(out, 0x770, p.ta_microseq_va);
    put_u32(out, 0x778, 0x300);
    put_u32(out, 0x77c, p.fr_event_slot);
    put_u32(out, 0x780, p.fr_stamp);
    put_u64(out, 0x7a8, d1);
    put_u64(out, 0x840, ta_lifecycle >> 32);
    put_u32(out, 0x848, u32::MAX);
    let sc = u32::from(c.sampler_count);
    put_u64(out, 0x84c, c.sampler_heap);
    put_u32(out, 0x854, sc);
    put_u32(out, 0x858, if sc == 0 { 0 } else { sc + 1 });
    put_u64(out, 0x878, p.ta_driver_stamp_va);
    put_u64(out, 0x880, p.ta_fw_stamp_va);
    put_u32(out, 0x888, p.ta_stamp);
    put_u32(out, 0x88c, p.ta_event_slot);
    put_u32(out, 0x898, p.ta_uuid);
    put_u64(out, 0x8a0, layers - 1);
    put_u64(out, 0x8c8, p.ta_ts_start_va);
    put_u64(out, 0x8d8, p.user_ts_vtx_start_va);
    put_u64(out, 0x8e0, p.user_ts_vtx_end_va);
    put_u64(out, 0x8ff, tagged_page_g16g(p.support_va));
    put_u64(
        out,
        0x908,
        0xdaa0 | if layers > 1 { 1u64 << 62 } else { 0 },
    );
    put_u64(out, 0x910, tagged_page_g16g(p.shared_tail_ta_va));
    Ok(0x940)
}

fn encode_tiling_microseq_g16g(
    p: &MicroseqRenderParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    if out.len() < 0x300 {
        return Err(WireError::InvalidSize);
    }
    out[..0x300].fill(0);
    let work = p.ta_work_va;
    let queue = p.ta_queue_va;
    let user_ts = if p.user_ts_vtx_start_va != 0 || p.user_ts_vtx_end_va != 0 {
        work + 0x8d8
    } else {
        0
    };
    put_u32(out, 0x00, 5);
    for (off, val) in [
        (0x14usize, work + 0x40),
        (0x1c, p.manager_va),
        (0x24, p.scene_va),
        (0x2c, p.ta_stats_va),
        (0x34, queue),
        (0x3c, work + 0x85c),
    ] {
        put_u64(out, off, val);
    }
    put_u32(out, 0x44, p.asid);
    put_u32(out, 0x48, p.ta_counter as u32);
    put_u64(out, 0x50, u64::from(p.pb_slot));
    put_u64(out, 0x64, work + 0x784);
    put_u64(out, 0x6c, work + 0x8a8);
    put_u32(out, 0x7c, p.ta_uuid);
    put_u64(out, 0x190, p.support_va);
    put_u64(out, 0x1a8, p.ta_status_va & !uat::PAGE_OFFSET_MASK);
    put_u64(out, 0x1b8, 1);
    put_u32(out, 0x1c0, p.ta_event_slot);
    put_u32(out, 0x1cc, 0x8000_0003);
    for (off, val) in [
        (0x1d0usize, work + 0x8c0),
        (0x1d8, work + 0x8c8),
        (0x1e0, work + 0x8c8),
        (0x1e8, queue),
        (0x1f0, user_ts),
        (0x1f8, work + 0x928),
        (0x200, work + 0x83c),
    ] {
        put_u64(out, off, val);
    }
    put_u32(out, 0x210, p.ta_uuid);
    put_u32(out, 0x218, 1);
    put_u32(out, 0x21c, 3);
    for (off, val) in [
        (0x220usize, work + 0x8c0),
        (0x228, work + 0x8c8),
        (0x230, work + 0x8d0),
        (0x238, queue),
        (0x240, user_ts),
        (0x248, work + 0x928),
        (0x250, work + 0x83c),
    ] {
        put_u64(out, off, val);
    }
    put_u32(out, 0x260, p.ta_uuid);
    put_u32(out, 0x268, 6);
    for (off, val) in [
        (0x26cusize, p.scene_va),
        (0x274, p.manager_va),
        (0x27c, p.ta_stats_va),
        (0x284, queue),
        (0x28c, work + 0x85c),
    ] {
        put_u64(out, off, val);
    }
    put_u32(out, 0x294, p.asid);
    put_u64(out, 0x29c, work + 0x784);
    put_u32(out, 0x2a8, p.ta_uuid);
    put_u64(out, 0x2b0, p.ta_fw_stamp_va);
    put_u32(out, 0x2b8, p.ta_stamp);
    put_u64(out, 0x2e0, p.ta_microseq_va + 0x190);
    put_u32(out, 0x2e8, (-0x268i32) as u32);
    put_u64(out, 0x2ed, work + 0x918);
    put_u64(out, 0x2f5, 0x0200_0000_0000_0001);
    put_u32(out, 0x2fc, 0x4000_0002);
    Ok(0x300)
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
    let load_pipe = u64::from(c.bg.usc);
    let load_bind = u64::from(c.bg.rsrc_spec);
    let store_pipe = u64::from(c.eot.usc);
    let store_bind = u64::from(c.eot.rsrc_spec);
    let partial_load_pipe = u64::from(c.partial_bg.usc);
    let partial_load_bind = u64::from(c.partial_bg.rsrc_spec);
    let partial_store_pipe = u64::from(c.partial_eot.usc);
    let partial_store_bind = u64::from(c.partial_eot.rsrc_spec);
    let fr_lifecycle = (1u64 << 32) | u64::from(p.fr_uuid);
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
    let aux_fb_flags = 0xc000u64 | dbias_is_int;
    let aux_fb_pages = 0x4000u64;
    let frag_helper_bin = if c.fragment_helper.binary == 0 {
        0
    } else {
        p.usc_exec_base + u64::from(c.fragment_helper.binary)
    };

    let regs: [(u32, u64); 91] = [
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
        (0x10069, p.usc_exec_base),
        (0x11821, frag_helper_bin),
        (0x11829, c.fragment_helper.data),
        (0x11f79, u64::from(c.fragment_helper.cfg)),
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
        (0x0a5a9, 0x0002_0000_0040_0020),
        (0x0d429, 0x0000_0002_0000_0001),
        (0x160e0, fr_lifecycle),
        (0x01499, fr_lifecycle),
        (0x0a341, fr_lifecycle),
        (0x1c838, u64::from(p.pb_slot)),
        (0x1ca28, p.cycle),
        (0x10211, fr_work_stamp),
        (0x10420, fr_work_stamp),
        (0x14048, 0x0001_0000_0000_0000),
        (0x14080, p.fr_status_va | 1),
        (0x01731, 1),
        (0x01731, 1),
    ];

    out[..0xcc0].fill(0);
    put_u32(out, 0x00, 1);
    put_u64(out, 0x04, p.fr_counter);
    put_u32(out, 0x0c, p.asid);
    put_u64(out, 0x14, p.fr_microseq_va);
    put_u32(out, 0x1c, 0x380);
    put_u64(out, 0x20, p.notifier_va);
    put_u64(out, 0x28, p.manager_va);
    put_u64(out, 0x30, p.scene_va);
    put_u64(out, 0x38, p.empty_buffer_va);
    put_u64(out, 0x40, p.tilemap_va);
    put_u64(out, 0x48, c.ppp_multisamplectl);
    put_u32(out, 0x50, samples as u32);
    put_u32(out, 0x54, g.macro_size as u32);
    put_u32(out, 0x68, merge_x as u32);
    put_u32(out, 0x6c, merge_y as u32);
    put_u64(out, 0x78, g.tiles_x * g.tiles_y);
    for (i, &(reg, val)) in regs.iter().enumerate() {
        put_u32(out, 0x80 + i * 12, reg);
        put_u64(out, 0x84 + i * 12, val);
    }
    put_u64(out, 0x680, 0x008c_0200_01dd_dc00);
    put_u64(out, 0x688, 0x0000_0a00_01de_1800);
    put_u64(out, 0x690, 0x008c_0202_0002_9800);
    put_u64(out, 0x698, 0x0000_2202_0003_9520);
    put_u64(out, 0x780, p.fr_register_alias_va);
    put_u16(out, 0x788, regs.len() as u16);
    put_u16(out, 0x78a, (regs.len() * 12) as u16);
    put_u64(out, 0x7a0, c.isp_dbias_base);
    put_u64(out, 0x7b0, c.isp_scissor_base);
    put_u64(out, 0x7c0, c.isp_oclqry_base);
    put_u64(out, 0x8f8, load_bind);
    put_u64(out, 0x900, load_pipe);
    put_u64(out, 0x928, partial_load_bind);
    put_u64(out, 0x930, partial_load_pipe);
    put_u64(out, 0x938, c.zls_ctrl);
    put_u32(out, 0x940, 0x0404_0404);
    put_u64(out, 0x948, c.depth.base);
    put_u64(out, 0x950, u64::from(c.depth.stride));
    put_u64(out, 0x958, u64::from(c.depth.comp_stride));
    put_u64(out, 0x960, c.depth.base);
    put_u64(out, 0x968, c.depth.base);
    put_u64(out, 0x970, c.depth.comp_base);
    put_u64(out, 0x978, c.stencil.base);
    put_u64(out, 0x980, u64::from(c.stencil.stride));
    put_u64(out, 0x988, u64::from(c.stencil.comp_stride));
    put_u64(out, 0x990, c.stencil.base);
    put_u64(out, 0x998, c.stencil.base);
    put_u64(out, 0x9a0, c.stencil.comp_base);
    put_u32(out, 0x9b8, tib_enc as u32);
    put_u64(out, 0x9c0, aux_fb_flags);
    put_u64(out, 0x9c8, (u64::from(c.height_px) << 32) | u64::from(c.width_px));
    put_u64(out, 0x9d0, aux_fb_pages);
    put_u64(out, 0x9d8, tile_config);
    put_u32(out, 0x9f4, store_bind as u32);
    put_u64(out, 0x9f8, (store_pipe & 0xffff_ffff) << 32);
    put_u64(out, 0x9fc, store_pipe);
    put_u32(out, 0xa14, partial_store_bind as u32);
    put_u64(out, 0xa18, (partial_store_pipe & 0xffff_ffff) << 32);
    put_u64(out, 0xa1c, partial_store_pipe);
    put_u32(out, 0xa28, c.isp_bgobjdepth);
    put_u32(out, 0xa2c, (c.isp_bgobjvals & 0xff) | 0x300);
    put_u64(out, 0xa30, u64::from(c.sample_size_B));
    put_u64(out, 0xa50, u64::from(c.isp_zls_pixels));
    put_u64(out, 0xb88, fr_lifecycle >> 32);
    put_u32(out, 0xb90, u32::MAX);
    let sc = u32::from(c.sampler_count);
    put_u64(out, 0xb94, c.sampler_heap);
    put_u32(out, 0xb9c, sc);
    put_u32(out, 0xba0, if sc == 0 { 0 } else { sc + 1 });
    put_u32(out, 0xba4, u32::from(proc_empty));
    put_u32(out, 0xba8, 1);
    put_u32(out, 0xbac, u32::from(samples > 1));
    put_u64(out, 0xbc0, p.fr_driver_stamp_va);
    put_u64(out, 0xbc8, p.fr_fw_stamp_va);
    put_u32(out, 0xbd0, p.fr_stamp);
    put_u32(out, 0xbd4, p.fr_event_slot);
    put_u32(out, 0xbdc, 1);
    put_u32(out, 0xbe0, p.fr_uuid);
    put_u64(out, 0xbe8, layers - 1);
    put_u64(out, 0xc10, p.fr_ts_start_va);
    put_u64(out, 0xc18, p.fr_ts_end_va);
    put_u64(out, 0xc20, p.user_ts_frag_start_va);
    put_u64(out, 0xc28, p.user_ts_frag_end_va);
    put_u64(out, 0xc47, tagged_page_g16g(p.support_va));
    put_u64(
        out,
        0xc50,
        0x113a0 | if layers > 1 { 1u64 << 62 } else { 0 },
    );
    put_u64(out, 0xc58, tagged_page_g16g(p.shared_tail_fr_va));
    put_u64(out, 0xc80, 0x1_0000_0000);
    Ok(0xcc0)
}

fn encode_fragment_microseq_g16g(
    p: &MicroseqRenderParams<'_>,
    out: &mut [u8],
) -> Result<usize, WireError> {
    if out.len() < 0x380 {
        return Err(WireError::InvalidSize);
    }
    out[..0x380].fill(0);
    let work = p.fr_work_va;
    let queue = p.fr_queue_va;
    let user_ts = if p.user_ts_frag_start_va != 0 || p.user_ts_frag_end_va != 0 {
        work + 0xc20
    } else {
        0
    };
    put_u32(out, 0x00, 7);
    for (off, val) in [
        (0x14usize, work + 0x80),
        (0x1c, p.scene_va),
        (0x24, p.fr_stats_va),
        (0x2c, work + 0xb70),
        (0x34, p.scene_va + 0x54),
        (0x3c, work + 0xbb0),
        (0x44, work + 0xbb4),
        (0x4c, queue),
        (0x54, work),
    ] {
        put_u64(out, off, val);
    }
    put_u32(out, 0x5c, p.asid);
    put_u32(out, 0x60, p.ta_counter as u32);
    put_u64(out, 0x68, u64::from(p.pb_slot));
    put_u64(out, 0x7c, work + 0xa58);
    put_u64(out, 0x84, work + 0xbf0);
    put_u32(out, 0xa0, p.fr_uuid);
    put_u64(out, 0x1b0, p.support_va);
    put_u64(out, 0x1c8, p.fr_status_va & !uat::PAGE_OFFSET_MASK);
    put_u32(out, 0x1e0, p.fr_event_slot);
    put_u32(out, 0x1e4, 1);
    put_u32(out, 0x1ec, 0x8000_0003);
    for (off, val) in [
        (0x1f0usize, work + 0xc08),
        (0x1f8, work + 0xc10),
        (0x200, work + 0xc10),
        (0x208, queue),
        (0x210, user_ts),
        (0x218, work + 0xc70),
        (0x220, work + 0xb84),
    ] {
        put_u64(out, off, val);
    }
    put_u32(out, 0x230, p.fr_uuid);
    put_u32(out, 0x238, 1);
    put_u32(out, 0x23c, 3);
    for (off, val) in [
        (0x240usize, work + 0xc08),
        (0x248, work + 0xc10),
        (0x250, work + 0xc18),
        (0x258, queue),
        (0x260, user_ts),
        (0x268, work + 0xc70),
        (0x270, work + 0xb84),
    ] {
        put_u64(out, off, val);
    }
    put_u32(out, 0x280, p.fr_uuid);
    put_u32(out, 0x288, 8);
    put_u32(out, 0x28c, p.fr_uuid);
    put_u64(out, 0x294, p.fr_fw_stamp_va);
    put_u32(out, 0x29c, p.fr_stamp);
    for (off, val) in [
        (0x2a4usize, p.scene_va),
        (0x2ac, p.manager_va),
        (0x2b4, 1),
        (0x2b8, p.fr_stats_va),
        (0x2c0, work + 0xbb0),
        (0x2c8, work + 0xbb4),
        (0x2d0, work + 0xb70),
        (0x2d8, queue),
        (0x2e0, work),
    ] {
        put_u64(out, off, val);
    }
    put_u32(out, 0x2e8, p.asid);
    put_u64(out, 0x2ec, work + 0xa58);
    put_u64(out, 0x320, p.fr_microseq_va + 0x1b0);
    put_u32(out, 0x328, (-0x288i32) as u32);
    put_u64(out, 0x32d, work + 0xc60);
    put_u64(out, 0x335, 0x0000_1101_0000_0001);
    put_u32(out, 0x344, 0x4000_0002);
    Ok(0x380)
}

pub(crate) const CODEC_G16G: MicroseqCodec = MicroseqCodec {
    ring_capacity: 0x500,
    outer_slot_size: 0x18,
    encode_queue_info: encode_queue_info_g16g,
    encode_ring_state: encode_ring_state_g16g,
    encode_context: encode_context_g16g,
    encode_notifier: encode_notifier_g16g,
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
};

pub(crate) const OPERAND_SPEC_G16G: OperandPoolSpec = OperandPoolSpec::DirectFList {
    slot_start: 3,
    slot_end: 59,
    compute: OperandStageSpec {
        alloc_buffers: 20,
        initial_registered: 20,
        buffer_size: 0x20_0000,
        buffer_stride: 0x20_8000,
        directory_size: 0x40_0000,
        table_flag: 1u64 << 63,
        fixed_vm_offset: None,
        needs_ctrl_registration: false,
    },
    render: OperandStageSpec {
        alloc_buffers: 20,
        initial_registered: 20,
        buffer_size: 0x20_0000,
        buffer_stride: 0x20_8000,
        directory_size: 0x40_0000,
        table_flag: 1u64 << 63,
        fixed_vm_offset: None,
        needs_ctrl_registration: false,
    },
};

pub(crate) const TVB_SPEC_G16G: TvbSpec = TvbSpec::Compact(CompactTvbSpec {
    block_size: 0x2_0000,
    block_stride: 0x2_8000,
    page_size: 0x8000,
    pages_per_block: 4,
    init_blocks: 11,
    max_blocks: 6579,
    page_list_size: 0x2_0000,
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
    reserve_pages: 0x1020,
    block_id_skip_6: false,
    growth_mode: TvbGrowthMode::Geometric3x,
    first_grow_maint: false,
    reply_clears_context_word: false,
    reply_echoes_halt_count: true,
    reply_waits_rx: false,
    wait_manager_convergence: false,
    uses_upper_root: false,
    oom_echoes_cookie: false,
});

pub(crate) const SCRATCH_SPEC_G16G: ScratchSpec = ScratchSpec::Compact(CompactScratchSpec {
    deflake_va: TVB_CONTEXT_BASE + 0x06_8000,
    deflake_size: 0x1_0000,
    deflake_offsets: [0x560, 0x60, 0],
    aux_fb_va: TVB_CONTEXT_BASE + 0x4d_0000,
    aux_fb_size: uat::PAGE_SIZE,
    aux_fb_init: &[(0x600, 0x6000_0000), (0x604, 0x35b)],
    ta_status_va: TVB_CONTEXT_BASE + 0x07_8000,
    fr_status_va: TVB_CONTEXT_BASE + 0x49_0000,
    maps_status_in_scratch: true,
    tpc_multiplier: 1,
    layered_heapmeta_offset: 0,
    uses_upper_root: false,
});

pub(crate) const BOOT_PROFILE_G16G: BootProfile = BootProfile {
    abi: ChipAbi::G16G,
    clusters: 1,
    sgx_phys_base: SGX_PHYS_BASE,
    cdm_save_aux_offsets: [0x1480, 0x1488, 0x1490, 0x1498],
    operand_state_offsets: [0x1_2800, 0x1_3000, 0x0_9405, 0x1_2400, 0x5, 0x0_9000],
    operand_state_bytes: 0x1_8000,
    deflake_sizes: [0x60, 0x560],
    operand_buffer_size: 0x20_0000,
    operand_buffer_stride: 0x20_8000,
    operand_initial_buffers: 20,
    default_max_power_mw: 18_000,
    fast_die0_release_temp: 80,
    region_c_size: 0x4000,
    primary_status_size: 0x4000,
    region_c_defaults: REGION_C_DEFAULTS,
    primary_status_defaults: &[],
    hwdata_u32_overrides: &[],
    power_u32_overrides: &[],
    power_u64_overrides: &[],
    power_spec: PowerSpec::PmpActivityVoteOnly,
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
    needs_private_vm_prop: true,
    fault_reg_layout: FaultRegLayout::SplitG14X,
    core_mask_layout: CoreMaskLayout::PackedG14X,
    accepted_fw_compats: COMPAT_G16G,
    uat: UatConfig {
        ias: 42,
        oas: 42,
        vm_start: uat::PAGE_SIZE as u64,
        vm_end: (1u64 << 42) - 2 * (uat::PAGE_SIZE as u64),
        vm_kernel_min_size: 0x5000_0000, // 1.25 GiB (fits full 6579 TVB blocks)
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
        has_compact_high_overflow: false,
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
};
