// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Hardware configuration, named MMIO aperture tables, and firmware boot
//! defaults for Apple M4 Pro (`T6040` / `G16S`) and M4 Max (`T6041` / `G16C`).

#![expect(dead_code)]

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
        initdata::MmioRegionEntry,
        proto::layout,
        render::{
            compact_offset,
            encode_tib_config_quantum,
            EncodedOperandSupport,
            FragmentDescriptor,
            FragmentDescriptorParams,
            FragmentProgramParams,
            FragmentPrograms,
            OperandSupport,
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
            OPERAND_DIRECTORY_SIZE,
            TVB_BLOCK_SIZE,
            TVB_BLOCK_STRIDE,
            TVB_CONTEXT_BASE,
            TVB_PAGES_PER_BLOCK,
            TVB_PAGE_SIZE, //
        },
        work::{
            ComputeScheduler,
            WorkRecord, //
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
        G16HwDataSpec,
        GpuGen,
        GpuVariant,
        GridAllocSpec,
        MmioAccess,
        MmioApertureSpec,
        MmioKind,
        MmioUatMapping,
        NativeMeshSpec,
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

/// Physical base address of the SGX register aperture on `T6040`/`T6041`.
pub(crate) const SGX_PHYS_BASE: u64 = 0x2_8800_0000;

/// Physical base address of the first Memory Controller Channel (MCC) bank.
pub(crate) const MCC_PHYS_BASE: u64 = 0x2_201c_4000;

/// Size of each per-channel MCC firmware register window (96 KiB).
pub(crate) const MCC_WINDOW_SIZE: u64 = 0x1_8000;

/// Bit shift per MCC channel index (`32 MiB` physical stride between MCCs).
pub(crate) const MCC_STRIDE_SHIFT: u32 = 25;

/// Base firmware VA where `G16C` MMIO apertures are packed with 16 KiB guard pages.
pub(crate) const FW_MMIO_VA_BASE: u64 = 0xffff_fc21_8020_0000;

/// Exclusive upper bound of the `G16C` firmware MMIO VA aperture.
pub(crate) const FW_MMIO_VA_LIMIT: u64 = 0xffff_fc21_8100_0000;

/// Separate shared-NC alias VA of `SGX + 0xd60000` (hardware status mirror).
pub(crate) const HW_STATUS_ALIAS_VA: u64 = 0xffff_fc21_8100_c000;

/// SGX-relative offset and size of the hardware status aperture aliased at
/// [`HW_STATUS_ALIAS_VA`].
pub(crate) const HW_STATUS_SGX_OFFSET: u64 = 0x00d6_0000;
pub(crate) const HW_STATUS_SIZE: u64 = 0x2_0000;

/// Number of firmware MMIO table entries configured on `G16C`.
pub(crate) const MMIO_APERTURE_COUNT: usize = 25;

/// Maximum UAT mappings generated when resolving all `G16C`/`G16S` MMIO
/// apertures (including strided MCC banks, 4 strided SGX banks, and the shared
/// status alias).
pub(crate) const MAX_MMIO_MAPPINGS: usize = 60;

/// Per-VM queue aperture bounds on `G16C`.
pub(crate) const QUEUE_VA_START: u64 = 0xffff_fc22_0800_0000;
pub(crate) const QUEUE_VA_END: u64 = 0xffff_fc22_0f00_0000;
pub(crate) const QUEUE_LANE_STRIDE: u64 = 0x2_c000;

/// Session-wide engine scratch array base VA (4 × 128 KiB arrays).
pub(crate) const ENGINE_SCRATCH_VA_BASE: u64 = 0xffff_fc22_0600_0000;
pub(crate) const ENGINE_SCRATCH_SIZE: usize = 0x2_0000;
pub(crate) const ENGINE_SCRATCH_COUNT: usize = 4;

/// Low-VA offset base for queue/engine scratch aliases in context 0.
pub(crate) const SCRATCH_LOW_VA_BASE: u64 = 0x74_0000_0000;
pub(crate) const SCRATCH_HIGH_VA_ORIGIN: u64 = 0xffff_fc22_0000_0000;

/// Named firmware MMIO apertures for M4 Max (`T6041` / `G16C`).
///
/// Entries with [`MmioKind::SoftwareInterrupt`] and [`MmioKind::StridedMcc`]
/// are parameterized from the bootloader-supplied DT properties
/// `apple,firmware-sw-interrupt` and `apple,active-mcc-mask`.
pub(crate) const MMIO_APERTURES: [MmioApertureSpec; MMIO_APERTURE_COUNT] = [
    MmioApertureSpec {
        slot: 0,
        name: "sw-irq",
        phys_base: 0,
        fixed_va: 0,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::SoftwareInterrupt,
    },
    MmioApertureSpec {
        slot: 3,
        name: "mcc",
        phys_base: MCC_PHYS_BASE,
        fixed_va: 0,
        size: MCC_WINDOW_SIZE,
        elem_stride: MCC_WINDOW_SIZE,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::StridedMcc {
            stride_shift: MCC_STRIDE_SHIFT,
        },
    },
    MmioApertureSpec {
        slot: 4,
        name: "aic-ext",
        phys_base: 0x5_0244_c000,
        fixed_va: 0,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0,
        access: MmioAccess::ReadOnly,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 9,
        name: "ptd-update",
        phys_base: 0x5_003d_0000,
        fixed_va: 0,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 10,
        name: "ptd-read",
        phys_base: 0x5_003c_0000,
        fixed_va: 0,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0,
        access: MmioAccess::ReadOnly,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 11,
        name: "ptd-aux",
        phys_base: 0x5_003d_8000,
        fixed_va: 0,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 12,
        name: "pmgr-aux",
        phys_base: 0x4_8565_c000,
        fixed_va: 0,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 14,
        name: "pmgr-ro",
        phys_base: 0x5_0040_0000,
        fixed_va: 0,
        size: 0x1_0000,
        elem_stride: 0x1_0000,
        sgx_relative: 0,
        access: MmioAccess::ReadOnly,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 15,
        name: "soc-ro",
        phys_base: 0x5_0cdc_0000,
        fixed_va: 0,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0,
        access: MmioAccess::ReadOnly,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 17,
        name: "sgx-core",
        phys_base: SGX_PHYS_BASE,
        fixed_va: 0,
        size: 0x2_1400,
        elem_stride: 0x2_1400,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    // NOTE: These 4 strided SGX register banks (+0x0300_0000, +0x0320_0000,
    // +0x0340_0000, +0x0360_0000) are NOT GPU shader clusters and do not scale
    // with `BootProfile::clusters`. Both T6040/G16S (2 shader clusters) and
    // T6041/G16C (4 shader clusters) expose all 4 banks inside `/arm-io/sgx`
    // and firmware accesses beyond the shader-cluster count during init.
    MmioApertureSpec {
        slot: 20,
        name: "sgx-banks",
        phys_base: SGX_PHYS_BASE + 0x0300_0000,
        fixed_va: 0,
        size: 0x10_0000,
        elem_stride: 0x4_0000,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::StridedBanks {
            count: 4,
            phys_stride: 0x20_0000,
        },
    },
    MmioApertureSpec {
        slot: 22,
        name: "sgx-power",
        phys_base: SGX_PHYS_BASE + 0x0100_0000,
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
        phys_base: SGX_PHYS_BASE + 0x00d0_4000,
        fixed_va: 0,
        size: 0x8000,
        elem_stride: 0x8000,
        sgx_relative: 0x00d0_4000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 28,
        name: "sgx-perf",
        phys_base: SGX_PHYS_BASE + 0x00d5_8000,
        fixed_va: 0,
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
        fixed_va: 0,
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
        fixed_va: 0,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0x00d4_0000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 32,
        name: "sgx-hw-status",
        phys_base: SGX_PHYS_BASE + HW_STATUS_SGX_OFFSET,
        fixed_va: 0,
        size: HW_STATUS_SIZE,
        elem_stride: HW_STATUS_SIZE,
        sgx_relative: HW_STATUS_SGX_OFFSET,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 33,
        name: "sgx-ctrl-c",
        phys_base: SGX_PHYS_BASE + 0x00d4_4000,
        fixed_va: 0,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0x00d4_4000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 34,
        name: "sgx-ctrl-d",
        phys_base: SGX_PHYS_BASE + 0x00d4_c000,
        fixed_va: 0,
        size: 0x200,
        elem_stride: 0x200,
        sgx_relative: 0x00d4_c000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 35,
        name: "sgx-clk-a",
        phys_base: SGX_PHYS_BASE + 0x00e0_0000,
        fixed_va: 0,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0x00e0_0000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 37,
        name: "sgx-clk-b",
        phys_base: SGX_PHYS_BASE + 0x00e4_0000,
        fixed_va: 0,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0x00e4_0000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 39,
        name: "sgx-clk-c",
        phys_base: SGX_PHYS_BASE + 0x00e0_8000,
        fixed_va: 0,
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
        fixed_va: 0,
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
        fixed_va: 0,
        size: uat::PAGE_SIZE as u64,
        elem_stride: uat::PAGE_SIZE as u64,
        sgx_relative: 0,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
    MmioApertureSpec {
        slot: 43,
        name: "sgx-clk-f",
        phys_base: SGX_PHYS_BASE + 0x00e6_0000,
        fixed_va: 0,
        size: 0x58,
        elem_stride: 0x58,
        sgx_relative: 0x00e6_0000,
        access: MmioAccess::ReadWrite,
        kind: MmioKind::Flat,
    },
];

/// Resolved `G16C` firmware MMIO table entries and UAT page-table mappings.
pub(crate) struct ResolvedMmioPlan {
    pub(crate) entries: [(usize, MmioRegionEntry); MMIO_APERTURE_COUNT],
    pub(crate) mappings: [MmioUatMapping; MAX_MMIO_MAPPINGS],
    pub(crate) mapping_count: usize,
}

impl ResolvedMmioPlan {
    /// Populate the resolved `G16C` MMIO plan directly into caller storage
    /// (avoiding stack allocation of the mapping array).
    pub(crate) fn populate_into(
        &mut self,
        sw_interrupt_phys: u64,
        active_mcc_mask: u32,
    ) -> Result<(), WireError> {
        let page = uat::PAGE_SIZE as u64;
        if !(page..(1u64 << 48)).contains(&sw_interrupt_phys) || active_mcc_mask == 0 {
            return Err(WireError::Invalid);
        }

        self.mapping_count = 0;
        let mut va_cursor = FW_MMIO_VA_BASE;

        for (idx, spec) in MMIO_APERTURES.iter().enumerate() {
            let (phys, total_size) = match spec.kind {
                MmioKind::SoftwareInterrupt => {
                    (sw_interrupt_phys & !uat::PAGE_OFFSET_MASK, spec.size)
                }
                MmioKind::StridedMcc { stride_shift } => {
                    let first_mcc = spec.phys_base
                        + ((active_mcc_mask.trailing_zeros() as u64) << stride_shift);
                    let total = (active_mcc_mask.count_ones() as u64) * spec.elem_stride;
                    (first_mcc, total)
                }
                MmioKind::StridedBanks { count, .. } => {
                    (spec.phys_base, u64::from(count) * spec.elem_stride)
                }
                MmioKind::Flat => (spec.phys_base, spec.size),
            };

            let page_off = phys & uat::PAGE_OFFSET_MASK;
            let fw_va = va_cursor + page_off;

            self.entries[idx] = (
                spec.slot,
                MmioRegionEntry::new(
                    phys,
                    fw_va,
                    total_size as u32,
                    spec.elem_stride as u32,
                    spec.sgx_relative,
                    spec.access as u32,
                ),
            );

            let pte_flags = spec.access.pte_flags();
            match spec.kind {
                MmioKind::StridedMcc { stride_shift } => {
                    let mut bank = 0u64;
                    for bit in 0..32u32 {
                        if active_mcc_mask & (1u32 << bit) != 0 {
                            self.push_mapping(
                                fw_va + bank * spec.elem_stride,
                                spec.phys_base + ((bit as u64) << stride_shift),
                                spec.elem_stride,
                                pte_flags,
                            )?;
                            bank += 1;
                        }
                    }
                }
                MmioKind::StridedBanks { count, phys_stride } => {
                    for bank in 0..u64::from(count) {
                        self.push_mapping(
                            fw_va + bank * spec.elem_stride,
                            phys + bank * phys_stride,
                            spec.elem_stride,
                            pte_flags,
                        )?;
                    }
                }
                MmioKind::Flat | MmioKind::SoftwareInterrupt => {
                    let aligned_size = (page_off + total_size + page - 1) & !uat::PAGE_OFFSET_MASK;
                    self.push_mapping(va_cursor, phys - page_off, aligned_size, pte_flags)?;
                }
            }

            let advance = ((page_off + total_size + page - 1) & !uat::PAGE_OFFSET_MASK) + page;
            va_cursor += advance;
        }

        if va_cursor > FW_MMIO_VA_LIMIT {
            return Err(WireError::Overflow);
        }

        // Hardware status is also aliased as shared-NC at HW_STATUS_ALIAS_VA.
        self.push_mapping(
            HW_STATUS_ALIAS_VA,
            SGX_PHYS_BASE + HW_STATUS_SGX_OFFSET,
            HW_STATUS_SIZE,
            uat::PTE_FW_SHARED_RW,
        )?;

        Ok(())
    }

    fn push_mapping(
        &mut self,
        fw_va: u64,
        phys_addr: u64,
        size: u64,
        pte_flags: u64,
    ) -> Result<(), WireError> {
        let slot = self
            .mappings
            .get_mut(self.mapping_count)
            .ok_or(WireError::InvalidSize)?;
        *slot = MmioUatMapping {
            fw_va,
            phys_addr,
            size: usize::try_from(size).map_err(|_| WireError::Overflow)?,
            pte_flags,
        };
        self.mapping_count += 1;
        Ok(())
    }

    /// Slice of resolved UAT mappings.
    pub(crate) fn mappings(&self) -> &[MmioUatMapping] {
        &self.mappings[..self.mapping_count]
    }
}

/// Firmware-mandated `RegionC` (`0x4000` bytes) baseline calibration words for
/// M4 Pro/Max (`G16S`/`G16C`, macOS 26.6.2 ABI).
///
/// The board power limit at `+0x84` is overlaid from DT `apple,max-power-milliwatt`.
pub(crate) const REGION_C_DEFAULTS: &[(usize, u32)] = &[
    // Watchdog & scheduler pacing baseline
    (0x0024, 0x0000_0bb8), // 3000 ms watchdog baseline
    (0x0030, 0x0000_0001),
    (0x0034, 0x0000_0001),
    (0x003c, 0x0000_0078), // 120 Hz pacing reference
    (0x0054, 0x0028_0fa0),
    (0x0058, 0x0000_ffff),
    (0x005c, 0x0001_0000),
    (0x0060, 0x0001_0000),
    (0x0064, 0x0003_0000),
    (0x0068, 0x0001_0000),
    (0x0078, 0x0000_0001),
    (0x0088, 0x0000_03e8), // 1000 scale reference
    (0x008c, 0x0000_03e8),
    (0x0098, 0x0000_03e8),
    // Thermal / power governor filter coefficients (IEEE-754 f32 bit patterns)
    (0x07c4, 0x0000_05dc), // 1500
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
    (0x09b8, 0x0000_0002),
    (0x09bc, 0x0000_0028),
    (0x09c0, 0x0000_0005),
    (0x09c8, 0x0000_0028),
    (0x09cc, 0x0000_0032),
    (0x09d0, 0x0000_0001),
    (0x09e0, 0x0000_0001),
    (0x09e4, 0x0102_0200),
    (0x09e8, 0x010a_2801),
    (0x09ec, 0x2802_0101),
    (0x09f0, 0x0101_010a),
    (0x09f4, 0x010a_2802),
    (0x09f8, 0x2801_0101),
    (0x09fc, 0x0001_010a),
    // Queue & ring watermark defaults
    (0x0e1c, 0x0000_0100),
    (0x0e38, 0x0000_0300),
    (0x0e3c, 0x0000_0100),
];

/// Firmware-mandated `PrimaryStatus` (`0xeb00` bytes) baseline calibration words
/// for M4 Pro/Max (`G16S`/`G16C`, macOS 26.6.2 ABI).
pub(crate) const PRIMARY_STATUS_DEFAULTS: &[(usize, u32)] = &[
    (0x0004, 0x0000_0001),
    (0xe434, 0x0000_0001),
    (0xe450, 0x0000_001f),
    (0xe454, 0x3cf5_c290), // 0.03f
    (0xe458, 0x3f19_999a), // 0.6f
    (0xe45c, 0x0000_0028),
    (0xe460, 0x0000_0001),
    (0xe508, 0x0000_2af8), // 11000
    (0xe50c, 0x0000_1f40), // 8000
    (0xe518, 0x4208_0000), // 34.0f
    (0xe51c, 0x40ba_aaaa), // 5.833333f
    (0xe530, 0x0000_26ac), // 9900
    (0xe534, 0x0000_00c8), // 200
    (0xe548, 0x42c8_0000), // 100.0f
    (0xe54c, 0x43c8_0000), // 400.0f
    (0xe550, 0x0000_00c8), // 200
    (0xe568, 0x0000_0001),
    (0xe56c, 0x0002_0457), // 132183 mW default power budget (G16C)
    (0xe570, 0x3e99_999a), // 0.3f
    (0xe574, 0x3e0b_4396), // 0.136f
    (0xea44, 0x4170_0000), // 15.0f
    (0xea48, 0x40a0_0000), // 5.0f
    (0xea4c, 0x0000_0020), // 32
    (0xea50, 0x0000_03e8), // 1000
    (0xea60, 0x0000_0384), // 900
];

/// Default fast-die0 thermal limit and release temperatures (deg C).
pub(crate) const FAST_DIE0_LIMIT_TEMP_G16C: u32 = 110;
pub(crate) const FAST_DIE0_LIMIT_TEMP_G16S: u32 = 101;
pub(crate) const FAST_DIE0_RELEASE_TEMP_G16C: u32 = 80;
pub(crate) const FAST_DIE0_RELEASE_TEMP_G16S: u32 = 96;

/// Auxiliary `G16S`/`G16C` firmware telemetry credit cursors (relative to `FW_VA_BASE`).
pub(crate) const AUX_CREDIT_OFFSETS: &[u64] = &[
    0x3f400, 0x3f200, 0x3f230, 0x3f260, 0x3f290, 0x3f2c0, 0x3f2f0,
];

pub(crate) const DOORBELLS_G16_SCHED: DoorbellMap = DoorbellMap {
    work_kick_opcode: 0x0083,
    share_ta_fr_doorbell: false,
    control_kick_msg: 0x0083_0000_0000_0010,
    wakeup_kick_msg: None,
    fwctl_kick_msg: None,
    enable_proc_msg: Some(0x0084_0000_0000_0011),
    start_ctrl_msg: Some(0x0089_0000_0000_0000),
};

pub(crate) const SCHEDULED_PROFILE_G16: ScheduledProfile = ScheduledProfile {
    codec: CODEC_G16_SCHED,
    native_mesh: None,
    compute_unit_flags: 0,
    kick_mode: ScheduledKickMode::SksmAndDoorbell(crate::hw::SksmSpec {
        selector_base: crate::hw::regs::sgx::SKSM_SELECTOR_BASE,
        selector_grid_shift: crate::hw::regs::sgx::SKSM_SELECTOR_GRID_SHIFT,
        start_value: Some(crate::hw::regs::sgx::SKSM_START_VALUE),
        send_control_kick: true,
        resume_only_after_bind: true,
    }),
    framing: ScheduledFraming::WrappedWithEndMarker,
    completion_mode: ScheduledCompletionMode::DriverStampAndPhase,
    grid_alloc: GridAllocSpec {
        render_max_grid: 64,
        render_reserved_mask: 0,
        compute_min_grid: 64,
        compute_max_grid: 128,
        pb_slot_per_render_pair: false,
        render_extra_grids: (0, 0),
    },
    save_span: 0x48_0000,
    save_stride: 0x1_0000,
    save_size: 0xc000,
    save_slot_count: 64,
    robustness_extra_page: false,
    compute_state_span: 0x8_0000,
    fixed_save_area_offset: None,
    compute_support_control: 0x6c00_0001,
    compute_support_flags: 6,
    compute_support_kind: 0x45f,
    compute_support_phase: 1,
    compute_dispatch_uses_slot_va: false,
    compute_queue_sub_from_ordinal: false,
    compute_identity_base: 0,
    compute_identity_step: 0,
    compute_gate_zero: false,
    render_timeout_word: 0x0fa0,
    render_fr_primary_trim: 4,
    render_work_record_ready: true,
    render_uses_global_ordinal: false,
    render_scheduler_hint: 2,
    render_ta_ts_end_separate: false,
    render_fw_user_timestamps: false,
    render_ctrl_waits_rx: true,
    drain_control_before_render: false,
    render_needs_drain: true,
    close_context_opcode: Some(crate::fw::proto::ControlOpcode::CloseContext),
    slot_pool_depth: 8,
    render_lane_reuse_ignores_priority: false,
    compute_event_grid_bias: 0,
    compute_support_mirrors_active_counter: false,
    compute_wrapper_mode: ComputeWrapperMode::WrappedNamespaceAndPriority,
    merge_work_record_on_wrap_reuse: true,
};

pub(crate) const SCHEDULED_PROFILE_G16S: ScheduledProfile = ScheduledProfile {
    native_mesh: Some(NativeMeshSpec {
        // 2 geometry clusters x 256 KiB per cluster = 512 KiB object payload aperture.
        payload_size: 0x8_0000,
        payload_align: 0x2_0000,
        flist_resource_class: 0,
        flist_page_scale: 0,
        use_compact_va: false,
    }),
    ..SCHEDULED_PROFILE_G16
};

pub(crate) const SCHEDULED_PROFILE_G16C: ScheduledProfile = ScheduledProfile {
    native_mesh: Some(NativeMeshSpec {
        // 4 geometry clusters x 256 KiB per cluster = 1 MiB object payload aperture.
        payload_size: 0x10_0000,
        payload_align: 0x2_0000,
        flist_resource_class: 0,
        flist_page_scale: 0,
        use_compact_va: false,
    }),
    ..SCHEDULED_PROFILE_G16
};

pub(crate) const OPERAND_SPEC_G16: OperandPoolSpec = OperandPoolSpec::BankedFList {
    bank_format: OperandBankFormat::G16PolicyTable,
    reserved_boot_banks: 1,
    // Power-of-2 buffer counts so total 4 KiB pages (16*2048 = 2^15 compute,
    // 32*2048 = 2^16 render) exactly divide the 2^21-entry (16 MiB) directory.
    // Tiling the directory with these pages keeps every hardware-cached FList
    // ring cursor an exact bijection across VM bank reuse and ring wraparound.
    compute: OperandStageSpec {
        alloc_buffers: 16,
        initial_registered: 16,
        buffer_size: 0x80_0000,
        buffer_stride: 0x80_8000,
        directory_size: OPERAND_DIRECTORY_SIZE as usize,
        table_flag: 1u64 << 63,
        fixed_vm_offset: None,
        needs_ctrl_registration: false,
        repeat_directory: true,
    },
    render: OperandStageSpec {
        alloc_buffers: 32,
        initial_registered: 27,
        buffer_size: 0x80_0000,
        buffer_stride: 0x80_8000,
        directory_size: OPERAND_DIRECTORY_SIZE as usize,
        table_flag: 1u64 << 63,
        fixed_vm_offset: None,
        needs_ctrl_registration: true,
        repeat_directory: true,
    },
};

pub(crate) const TVB_SPEC_G16: TvbSpec = TvbSpec::Compact(CompactTvbSpec {
    max_pb_slots: 0,
    block_size: TVB_BLOCK_SIZE as u64,
    block_stride: TVB_BLOCK_STRIDE,
    page_size: TVB_PAGE_SIZE,
    pages_per_block: TVB_PAGES_PER_BLOCK,
    init_blocks: 23,
    max_blocks: 19_737,
    page_list_size: 0x5_0000,
    block_list_size: 0x2_8000,
    gpu_page_list_va: TVB_CONTEXT_BASE + 0x43_8000,
    gpu_aux_va: TVB_CONTEXT_BASE + 0x42_8000,
    gpu_aux_size: uat::PAGE_SIZE,
    gpu_scene_base_va: TVB_CONTEXT_BASE + 0x42_0000,
    gpu_scene_base_size: uat::PAGE_SIZE,
    gpu_scene_slots_va: TVB_CONTEXT_BASE + 0x08_0000,
    scene_slot_stride: 4,
    initial_block_id: 0x11,
    scene_table_slots: 79,
    cycle_base: 0x42_0000,
    cycle_stride: 0x70,
    scene_slot0_separate: false,
    pool_a_entries: 0,
    ta_status_low_va: 0,
    fr_status_low_va: 0,
    reserve_pages: 6579 * TVB_PAGES_PER_BLOCK,
    block_id_skip_6: false,
    growth_mode: TvbGrowthMode::FixedStep(32),
    first_grow_maint: true,
    reply_clears_context_word: false,
    reply_echoes_halt_count: false,
    reply_waits_rx: true,
    wait_manager_convergence: true,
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

pub(crate) const SCRATCH_SPEC_G16S: ScratchSpec = ScratchSpec::Compact(CompactScratchSpec {
    deflake_va: TVB_CONTEXT_BASE + 0x06_8000,
    deflake_size: 0x1_0000,
    deflake_offsets: [0x820, 0xa0, 0],
    aux_fb_va: TVB_CONTEXT_BASE + 0x4d_0000,
    aux_fb_size: uat::PAGE_SIZE,
    aux_fb_seed: None,
    ta_status_va: TVB_CONTEXT_BASE + 0x07_8000,
    fr_status_va: TVB_CONTEXT_BASE + 0x49_0000,
    maps_status_in_scratch: true,
    tpc_multiplier: 2,
    layered_heapmeta_offset: 0x100,
    layered_layermeta_after_heapmeta: 0,
    uses_upper_root: false,
    cluster_tilemap_splits: 0,
    cluster_meta_size: 0,
});

pub(crate) const SCRATCH_SPEC_G16: ScratchSpec = ScratchSpec::Compact(CompactScratchSpec {
    deflake_va: TVB_CONTEXT_BASE + 0x06_8000,
    deflake_size: 0x1_0000,
    deflake_offsets: [0xda0, 0x120, 0],
    aux_fb_va: TVB_CONTEXT_BASE + 0x4d_0000,
    aux_fb_size: uat::PAGE_SIZE,
    aux_fb_seed: None,
    ta_status_va: TVB_CONTEXT_BASE + 0x07_8000,
    fr_status_va: TVB_CONTEXT_BASE + 0x49_0000,
    maps_status_in_scratch: true,
    tpc_multiplier: 4,
    layered_heapmeta_offset: 0x100,
    layered_layermeta_after_heapmeta: 0,
    uses_upper_root: false,
    cluster_tilemap_splits: 0,
    cluster_meta_size: 0,
});

const UAT_CONFIG_G16_SCHED: UatConfig = UatConfig {
    ias: 42,
    oas: 42,
    vm_start: uat::PAGE_SIZE as u64,
    vm_end: (1u64 << 42) - 2 * (uat::PAGE_SIZE as u64),
    vm_kernel_min_size: 0x8000_0000, // 2 GiB (triples usable TVB blocks within Mesa 2.93 GiB cap)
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
    secondary_l0_mirror: false,
};

const COMPAT_G16_SCHED: &[[u32; 3]] = &[[26, 6, 2]];

const G16_HWDATA_G16C: G16HwDataSpec = G16HwDataSpec {
    core_count: 40,
    cluster_mask: 0xff,
    policy_fb8: 0x1d,
    sensor_g2tr: u32::from_be_bytes(*b"g2TR"),
    sensor_g3tr: u32::from_be_bytes(*b"g3TR"),
    sensor_cluster_mask: 0x0f,
    sensor_mask: 0x2a22_2aa2_2a22_2aa2,
};

const G16_HWDATA_G16S: G16HwDataSpec = G16HwDataSpec {
    core_count: 20,
    cluster_mask: 0x0f,
    policy_fb8: 0x1c,
    sensor_g2tr: 0,
    sensor_g3tr: 0,
    sensor_cluster_mask: 3,
    sensor_mask: 0x2a22_2aa2,
};

/// Boot & DVFS/PMP profile for M4 Max (`T6041` / `G16C`, 4 clusters / 40 cores).
pub(crate) const BOOT_PROFILE_G16C: BootProfile = BootProfile {
    abi: ChipAbi::G16C,
    clusters: 4,
    sgx_phys_base: SGX_PHYS_BASE,
    cdm_save_aux_offsets: [0x2980, 0x2988, 0x2990, 0x2998],
    operand_state_offsets: [0x7_8800, 0x7_a800, 0x3_c405, 0x7_8400, 0x5, 0x3_c000],
    operand_state_bytes: 0x7_c000,
    operand_buffer_size: 0x80_0000,
    operand_buffer_stride: 0x80_8000,
    operand_initial_buffers: 20,
    default_max_power_mw: 132_183,
    fast_die0_limit_temp: FAST_DIE0_LIMIT_TEMP_G16C,
    fast_die0_release_temp: FAST_DIE0_RELEASE_TEMP_G16C,
    firmware_sw_interrupt: Some(0x5_0241_4084),
    default_active_mcc_mask: 0xff,
    default_sample_period_ms: 8,
    default_sample_period_aic_clks: 200_000,
    default_gpc_enabled: true,
    region_c_size: 0x4000,
    primary_status_size: 0xeb00,
    region_c_defaults: REGION_C_DEFAULTS,
    primary_status_defaults: PRIMARY_STATUS_DEFAULTS,
    power_spec: PowerSpec::HostDvfsAndPmpPtd(DvfsPmpProfile {
        hwdata_controller_offset: 0x5db4,
        hwdata_scale_offset: 0x5db4,
        hwdata_target_offsets: [0x5db8, 0x5dc0, 0x5e00],
        telemetry_ps_offset: 0x526c,
        telemetry_aux_offset: 0x5270,
        pmp_power_report_bit: 13,
        pmp_dvfs_slot: 3,
        ptd_ps_req_index: 480,
        ptd_ps_ack_index: 488,
        ptd_dvfs_index: 496,
        ptd_read_base: 0x5_003c_0000,
        ptd_update_base: 0x5_003d_0000,
        dcs_base: 0x2_2020_0000,
    }),
    default_max_pstate: 10,
    opp_promote_group5_row6: true,
    default_core_mask: None,
    g16_hwdata: Some(G16_HWDATA_G16C),
};

/// Boot & DVFS/PMP profile for M4 Pro (`T6040` / `G16S`, 2 clusters / 20 cores).
pub(crate) const BOOT_PROFILE_G16S: BootProfile = BootProfile {
    abi: ChipAbi::G16S,
    clusters: 2,
    sgx_phys_base: SGX_PHYS_BASE,
    cdm_save_aux_offsets: [0x1480, 0x1488, 0x1490, 0x1498],
    operand_state_offsets: [0x3_c800, 0x3_d800, 0x1_e405, 0x3_c400, 0x5, 0x1_e000],
    operand_state_bytes: 0x4_4000,
    operand_buffer_size: 0x80_0000,
    operand_buffer_stride: 0x80_8000,
    operand_initial_buffers: 20,
    default_max_power_mw: 68_444,
    fast_die0_limit_temp: FAST_DIE0_LIMIT_TEMP_G16S,
    fast_die0_release_temp: FAST_DIE0_RELEASE_TEMP_G16S,
    firmware_sw_interrupt: Some(0x5_0241_4084),
    default_active_mcc_mask: 0x0f,
    default_sample_period_ms: 8,
    default_sample_period_aic_clks: 200_000,
    default_gpc_enabled: true,
    region_c_size: 0x4000,
    primary_status_size: 0xeb00,
    region_c_defaults: REGION_C_DEFAULTS,
    primary_status_defaults: PRIMARY_STATUS_DEFAULTS,
    power_spec: PowerSpec::HostDvfsAndPmpPtd(DvfsPmpProfile {
        hwdata_controller_offset: 0x5db4,
        hwdata_scale_offset: 0x5db4,
        hwdata_target_offsets: [0x5db8, 0x5dc0, 0x5e00],
        telemetry_ps_offset: 0x526c,
        telemetry_aux_offset: 0x5270,
        pmp_power_report_bit: 13,
        pmp_dvfs_slot: 3,
        ptd_ps_req_index: 480,
        ptd_ps_ack_index: 488,
        ptd_dvfs_index: 496,
        ptd_read_base: 0x5_003c_0000,
        ptd_update_base: 0x5_003d_0000,
        dcs_base: 0x2_2020_0000,
    }),
    default_max_pstate: 10,
    opp_promote_group5_row6: true,
    default_core_mask: None,
    g16_hwdata: Some(G16_HWDATA_G16S),
};

/// M4 Pro (`T6040` / `G16S`) static configuration.
pub(crate) const CHIP_T6040_G16S: ChipConfig = ChipConfig {
    name: "Apple M4 Pro (G16S)",
    chip_id: 0x6040,
    gpu_gen: GpuGen::G16,
    gpu_variant: GpuVariant::S,
    abi: ChipAbi::G16S,
    expected_hw_gen: 0x0a,
    expected_hw_variant: 0x03,
    num_ascs: 1,
    submission: SubmissionModel::Scheduled,
    sgx_mmio_large: true,
    needs_l2_region: true,
    needs_firmware_region: true,
    fault_reg_layout: FaultRegLayout::SplitG14X,
    core_mask_layout: CoreMaskLayout::PackedG14X,
    uses_asc_private_fw_pages: false,
    supports_soft_faults: false,
    supports_shader_helpers: true,
    evictable_backing: true,
    extra_render_flags: kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_VERTEX_SCRATCH
        | kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NO_VERTEX_CLUSTERING,
    accepted_fw_compats: COMPAT_G16_SCHED,
    uat: UAT_CONFIG_G16_SCHED,
    doorbells: DOORBELLS_G16_SCHED,
    timestamp: TimestampSpec::HostTickWriteback {
        tick_hz: 24_000_000,
    },
    operand_pool: OPERAND_SPEC_G16,
    tvb: TVB_SPEC_G16,
    scratch: SCRATCH_SPEC_G16S,
    scheduled: Some(&SCHEDULED_PROFILE_G16S),
    microseq: None,
    boot_profile: &BOOT_PROFILE_G16S,
    alternate_variants: &[],
};

/// M4 Max (`T6041` / `G16C`) static configuration.
pub(crate) const CHIP_T6041_G16C: ChipConfig = ChipConfig {
    name: "Apple M4 Max (G16C)",
    chip_id: 0x6041,
    gpu_gen: GpuGen::G16,
    gpu_variant: GpuVariant::C,
    abi: ChipAbi::G16C,
    expected_hw_gen: 0x0a,
    expected_hw_variant: 0x04,
    num_ascs: 1,
    submission: SubmissionModel::Scheduled,
    sgx_mmio_large: true,
    needs_l2_region: true,
    needs_firmware_region: true,
    fault_reg_layout: FaultRegLayout::SplitG14X,
    core_mask_layout: CoreMaskLayout::PackedG14X,
    uses_asc_private_fw_pages: false,
    supports_soft_faults: false,
    supports_shader_helpers: true,
    evictable_backing: true,
    extra_render_flags: kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_VERTEX_SCRATCH
        | kernel::uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NO_VERTEX_CLUSTERING,
    accepted_fw_compats: COMPAT_G16_SCHED,
    uat: UAT_CONFIG_G16_SCHED,
    doorbells: DOORBELLS_G16_SCHED,
    timestamp: TimestampSpec::HostTickWriteback {
        tick_hz: 24_000_000,
    },
    operand_pool: OPERAND_SPEC_G16,
    tvb: TVB_SPEC_G16,
    scratch: SCRATCH_SPEC_G16,
    scheduled: Some(&SCHEDULED_PROFILE_G16C),
    microseq: None,
    boot_profile: &BOOT_PROFILE_G16C,
    alternate_variants: &[],
};

// ============================================================================
// M4 Pro / Max (`G16S` / `G16C`) wire codec
// ============================================================================

fn build_compute_program_g16(
    profile: &BootProfile,
    p: &ComputeProgramParams,
) -> Result<ComputeProgram, WireError> {
    build_standard_compute_program(profile, p, false)
}

fn encode_compute_descriptor_g16(
    out: &mut [u8],
    p: &ComputeDescriptorParams,
    registers: &[RegisterWrite],
) -> Result<(), WireError> {
    let raw = ComputeDescriptor::encode_common(out, p, registers, false, true, false)?;
    let n = registers.len() as u16;
    raw.counts = [n - 2, n - 1, n - 1, n].map(u16::to_le_bytes);
    Ok(())
}

fn encode_compute_scheduler_g16(
    slot_va: u64,
    work_id: u32,
    _phase: u32,
    _job_list_va: u64,
    _node_id: u64,
    _completion_kind: u64,
) -> ComputeScheduler {
    ComputeScheduler::minimal(slot_va, work_id)
}

fn encode_tib_config_g16(g: &RenderGeometry) -> u64 {
    encode_tib_config_quantum(
        g.tib_blocks,
        u64::from(g.samples),
        u64::from(g.utile_width),
        u64::from(g.utile_height),
    )
}

fn encode_compute_operand_support_g16(
    _asid: u32,
    operand_bank: u32,
    directory_va: u64,
    table_va: u64,
    aux_va: u64,
    num_buffers: u32,
    buf_size: usize,
    dir_size: usize,
) -> Result<EncodedOperandSupport, WireError> {
    let rec = OperandSupport::for_banked_compute(
        1,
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

fn encode_render_operand_support_g16(
    operand_bank: u32,
    directory_va: u64,
    table_va: u64,
    aux_va: u64,
    allocated_buffers: u32,
    initial_registered: u32,
) -> Result<EncodedOperandSupport, WireError> {
    let rec = OperandSupport::for_render(
        directory_va,
        table_va,
        aux_va,
        allocated_buffers,
        initial_registered,
        initial_registered,
        operand_bank,
    )?;
    EncodedOperandSupport::from_slice(rec.as_bytes())
}

fn build_tiling_program_g16(p: &TilingProgramParams) -> Result<TilingProgram, WireError> {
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

    let list: [RegisterWrite; 87] = [
        (0x10141, 0x200),
        (0x1c039, tilemap_off),
        (0x1c9c8, tilemap_off),
        (0x1c041, 0),
        (0x1c9d0, 0),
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
        (0x1c948, 0),
        (0x1c888, 0),
        (0x1c890, p.tiling_control),
        (0x1c918, 0),
        (0x1c079, layermeta_off),
        (0x1c9d8, layermeta_off),
        (0x1c089, 0),
        (0x1c9e0, 0),
        (0x16c41, 0),
        (0x1ca40, 0),
        (0x1c9a8, 0x5c),
        (0x1c920, 0),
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
        (0x1c9e8, target_layers & 0x4fff),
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
        (0x1c880, d1),
        (0x1c898, 0x1),
    ];
    let mut regs = [(0u32, 0u64); MAX_TILING_PROGRAM_REGS];
    let mut n = 0usize;
    for &(reg, val) in list.iter() {
        if reg == 0x1c830 {
            if let Some(mesh_va) = p.mesh_payload_va {
                regs[n] = (0x1ca48, (2u64 << 56) | mesh_va);
                n += 1;
            }
        }
        regs[n] = (reg, val);
        n += 1;
    }
    Ok(TilingProgram::from_parts(regs, n, [(0, 0); 9], 0))
}

fn build_fragment_programs_g16(p: &FragmentProgramParams) -> FragmentPrograms {
    let tib_encoding = encode_tib_config_g16(&p.geom);
    let stencil_clear = u64::from(p.isp_bgobjvals) | 0x300;
    let partial_depth_flags = p.zls_ctrl | ((p.zls_ctrl & (3u64 << 18)) >> 4);
    let tile_state_reg = (p.geom.tile_state_base & !0x1_ffff) | 0x1_6011;

    let list: [RegisterWrite; 95] = [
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
        (0x16068, tile_state_reg),
        (0x160b8, 0),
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
        (0x160a8, 0x20),
        (0x16068, 0x4_0000),
    ];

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
        (0x15319, partial_depth_flags),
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
        (0x15319, partial_depth_flags),
        (0x15349, 0x0404_0404),
    ]);

    let mut primary = [(0u32, 0u64); MAX_FRAGMENT_PROGRAM_REGS];
    primary[..list.len()].copy_from_slice(&list);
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

fn encode_tiling_descriptor_g16(
    out: &mut [u8],
    p: &TilingDescriptorParams,
    program: &TilingProgram,
) -> Result<(), WireError> {
    let raw = TilingDescriptor::encode_common(out, p, program.as_slice())?;
    raw.tail.support_opcode = [0x4f];
    Ok(())
}

fn encode_fragment_descriptor_g16(
    out: &mut [u8],
    p: &FragmentDescriptorParams,
    progs: &FragmentPrograms,
) -> Result<(), WireError> {
    let tib = encode_tib_config_g16(&p.prog.geom);
    let raw = FragmentDescriptor::encode_common(out, p, progs, tib, true)?;
    let n = progs.primary().len() as u16;
    raw.header.counts = [n - 4, n - 3, n - 3].map(u16::to_le_bytes);
    raw.header.primary_words = n.to_le_bytes();
    raw.tail.sync_grow = [0];
    raw.tail.fragment_flags = 0u32.to_le_bytes();
    raw.tail.stage_flag = 0u32.to_le_bytes();
    raw.tail.support_opcode = [0x54];
    raw.tail.support_aux = 0x0003_be00u32.to_le_bytes();
    raw.tail.enable_2208 = [1];
    raw.tail.enable_220c = [1];
    raw.tail.tail_aux = 0u32.to_le_bytes();
    Ok(())
}

fn encode_queue_record_g16(
    p: crate::fw::queue::QueueParameters,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let rec = crate::fw::queue::QueueRecordG16C::new(p);
    let src = rec.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

fn encode_queue_pointers_g16(out: &mut [u8]) -> Result<usize, WireError> {
    let ptrs = crate::fw::queue::QueuePointersG16C::default();
    let src = ptrs.as_bytes();
    if out.len() < src.len() {
        return Err(WireError::InvalidSize);
    }
    out[..src.len()].copy_from_slice(src);
    Ok(src.len())
}

pub(crate) const CODEC_G16_SCHED: ScheduledCodec = ScheduledCodec {
    supports_4x_32x32_utile: false,
    block_bits: 9,
    encode_queue_record: encode_queue_record_g16,
    encode_queue_pointers: encode_queue_pointers_g16,
    build_compute_program: build_compute_program_g16,
    encode_compute_descriptor: encode_compute_descriptor_g16,
    encode_compute_work_record: WorkRecord::encode_wrapped_compute,
    encode_render_work_record: WorkRecord::for_render_wrapped_with_deps,
    encode_compute_scheduler: encode_compute_scheduler_g16,
    encode_tib_config: encode_tib_config_g16,
    encode_compute_operand_support: encode_compute_operand_support_g16,
    encode_render_operand_support: encode_render_operand_support_g16,
    build_tiling_program: build_tiling_program_g16,
    build_fragment_programs: build_fragment_programs_g16,
    encode_tiling_descriptor: encode_tiling_descriptor_g16,
    encode_fragment_descriptor: encode_fragment_descriptor_g16,
};
