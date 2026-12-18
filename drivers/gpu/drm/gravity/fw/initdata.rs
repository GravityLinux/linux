// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Stateless boot `InitData` wire codecs (`InitRoot`, `MainConfig`,
//! `InitData`, `MmioRegionEntry`, `HardwareRegionEntry`, `RegionC`,
//! `PrimaryStatus`, and boot handoff records).
//!
//! Cross-chip wire structures (`MainConfig` across `G16G`..`G17G` and
//! `InitData` across `G13`..`G14X`) are generated from single field tables
//! via [`wire_struct_variants!`].

#![expect(dead_code)]

use crate::{
    fw::{
        proto::{
            handoff,
            ChannelIndex, //
        },
        FwPtr,
        Le32,
        Le64,
        WireError,
        WireStruct, //
    },
    hw::{
        regs::uat,
        BootProfile, //
    },
};

/// Host-side ASC firmware coprocessor role (primary ASC0 vs secondary ASC1 on
/// dual-ASC chips such as `G17P`/`G17G`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum FirmwareRole {
    Primary,
    Secondary,
}

/// Firmware wire version signature verified on macOS 26.6.2 (`G16C`/`G17P`).
pub(crate) const INITDATA_VERSION_26_6: [u16; 4] = [0x04c0, 0x0396, 0xa322, 0x0c8a];

/// Pack four little-endian 16-bit version words into the 8-byte `InitRoot` header.
pub(crate) const fn encode_version_words(words: [u16; 4]) -> [u8; 8] {
    let mut bytes = [0u8; 8];
    let mut i = 0;
    while i < 4 {
        let w = words[i].to_le_bytes();
        bytes[i * 2] = w[0];
        bytes[i * 2 + 1] = w[1];
        i += 1;
    }
    bytes
}

/// Descriptor for one level of the 3-level 16 KiB Apple UAT page table (`0x20` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct UatLevelEntry {
    pub(crate) entry_size: u8,
    pub(crate) granule_bits: u8,
    pub(crate) granule_bits_2: u8,
    pub(crate) index_shift: u8,
    pub(crate) entries: [u8; 2],
    pub(crate) table_size: [u8; 2],
    pub(crate) level_flags: [u8; 8],
    pub(crate) physical_mask: [u8; 8],
    pub(crate) index_mask: [u8; 8],
}

impl UatLevelEntry {
    /// Construct a 16 KiB UAT level descriptor with an explicit output-address width (`oas`).
    pub(crate) const fn for_level_oas(index_shift: u8, entries: u16, oas: u32) -> Self {
        let phys_mask = ((1u64 << oas) - 1) & !uat::PAGE_OFFSET_MASK;
        Self {
            entry_size: 8,
            granule_bits: uat::PAGE_SHIFT as u8,
            granule_bits_2: uat::PAGE_SHIFT as u8,
            index_shift,
            entries: entries.to_le_bytes(),
            table_size: (uat::PAGE_SIZE as u16).to_le_bytes(),
            level_flags: 1u64.to_le_bytes(),
            physical_mask: phys_mask.to_le_bytes(),
            index_mask: (((entries as u64) - 1) << index_shift).to_le_bytes(),
        }
    }

    /// Construct a standard 42-bit 16 KiB UAT level descriptor.
    pub(crate) const fn for_level(index_shift: u8, entries: u16) -> Self {
        Self {
            entry_size: 8,
            granule_bits: uat::PAGE_SHIFT as u8,
            granule_bits_2: uat::PAGE_SHIFT as u8,
            index_shift,
            entries: entries.to_le_bytes(),
            table_size: (uat::PAGE_SIZE as u16).to_le_bytes(),
            level_flags: 1u64.to_le_bytes(),
            physical_mask: uat::PTE_ADDR_MASK.to_le_bytes(),
            index_mask: (((entries as u64) - 1) << index_shift).to_le_bytes(),
        }
    }

    /// Standard 3-level 16 KiB UAT geometry (L0=64 @ 36, L1=2048 @ 25, L2=2048 @ 14).
    pub(crate) const fn standard_levels() -> [Self; 3] {
        [
            Self::for_level(uat::L0_SHIFT as u8, uat::MAX_CONTEXTS as u16),
            Self::for_level(uat::L1_SHIFT as u8, uat::ENTRIES_PER_TABLE as u16),
            Self::for_level(uat::L2_SHIFT as u8, uat::ENTRIES_PER_TABLE as u16),
        ]
    }
}

// M1/M2 (`13.5.0`) top-level `InitData` root record (`0xbc` bytes), generated
// across `G13` and `G14X` with per-subgeneration `ver_info` signatures.
wire_struct_variants! {
    variants: [
        InitDataG13 => G13 {
            size: 0xbc,
            offsets: [
                unk_buf == 0x08,
                runtime_pointers == 0x18,
                uat_page_size == 0x30,
                uat_level_info == 0x34,
                host_mapped_fw_allocations == 0xa8,
            ],
        },
        InitDataG14X => G14X {
            size: 0xbc,
            offsets: [
                unk_buf == 0x08,
                runtime_pointers == 0x18,
                uat_page_size == 0x30,
                uat_level_info == 0x34,
                host_mapped_fw_allocations == 0xa8,
            ],
        },
    ];
    fields: {
        [G13] pub(crate) ver_info: [u8; 8] = encode_version_words([0x6ba0, 0x1f28, 0x0601, 0x00b0]),
        [G14X] pub(crate) ver_info: [u8; 8] = encode_version_words([0xb390, 0x70f8, 0x0601, 0x00b0]),
        pub(crate) unk_buf: [u8; 8] = [0; 8],
        pub(crate) unk_8: [u8; 4] = [0; 4],
        pub(crate) unk_c: [u8; 4] = [0; 4],
        pub(crate) runtime_pointers: [u8; 8] = [0; 8],
        pub(crate) globals: [u8; 8] = [0; 8],
        pub(crate) fw_status: [u8; 8] = [0; 8],
        pub(crate) uat_page_size: [u8; 2] = (uat::PAGE_SIZE as u16).to_le_bytes(),
        pub(crate) uat_page_bits: u8 = uat::PAGE_SHIFT as u8,
        pub(crate) uat_num_levels: u8 = 3,
        pub(crate) uat_level_info: [UatLevelEntry; 3] = [
            UatLevelEntry::for_level_oas(36, 8, 40),
            UatLevelEntry::for_level_oas(25, 2048, 40),
            UatLevelEntry::for_level_oas(14, 2048, 40),
        ],
        pub(crate) pad_0: [u8; 0x14] = [0; 0x14],
        pub(crate) host_mapped_fw_allocations: [u8; 4] = 1u32.to_le_bytes(),
        pub(crate) unk_ac: [u8; 4] = [0; 4],
        pub(crate) unk_b0: [u8; 4] = [0; 4],
        pub(crate) unk_b4: [u8; 4] = [0; 4],
        pub(crate) unk_b8: [u8; 4] = [0; 4],
    }
}

macro_rules! impl_initdata_g13_g14 {
    ($($ty:ident),+) => {
        $(
            impl $ty {
                pub(crate) fn new(
                    oas: u32,
                    unk_buf_va: u64,
                    runtime_pointers_va: u64,
                    globals_va: u64,
                    fw_status_va: u64,
                ) -> Self {
                    Self {
                        unk_buf: unk_buf_va.to_le_bytes(),
                        runtime_pointers: runtime_pointers_va.to_le_bytes(),
                        globals: globals_va.to_le_bytes(),
                        fw_status: fw_status_va.to_le_bytes(),
                        uat_level_info: [
                            UatLevelEntry::for_level_oas(36, 8, oas),
                            UatLevelEntry::for_level_oas(25, 2048, oas),
                            UatLevelEntry::for_level_oas(14, 2048, oas),
                        ],
                        ..Self::default()
                    }
                }
            }
        )+
    };
}

impl_initdata_g13_g14!(InitDataG13, InitDataG14X);

/// Unified `InitRoot` wire staging record shared across single-ASC (`G16G`/
/// `G16S`/`G16C`) and dual-ASC (`G17P`/`G17G`) chips.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct InitRoot {
    pub(crate) version: [u8; 8],
    pub(crate) region_a: [u8; 8],
    pub(crate) reserved_10: [u8; 8],
    pub(crate) main_config: [u8; 8],
    pub(crate) region_c: [u8; 8],
    pub(crate) role_kind: [u8; 4],
    pub(crate) root_flags: [u8; 4],
    pub(crate) granule: [u8; 2],
    pub(crate) granule_bits: u8,
    pub(crate) level_count: u8,
    pub(crate) levels: [UatLevelEntry; 3],
    pub(crate) pad_94: [u8; 0x14],
    pub(crate) status_a: [u8; 8],
    pub(crate) status_b: [u8; 8],
    pub(crate) extra_0: [u8; 8],
    pub(crate) extra_1: [u8; 8],
}

impl Default for InitRoot {
    fn default() -> Self {
        Self {
            version: encode_version_words(INITDATA_VERSION_26_6),
            region_a: [0; 8],
            reserved_10: [0; 8],
            main_config: [0; 8],
            region_c: [0; 8],
            role_kind: 0u32.to_le_bytes(),
            root_flags: 1u32.to_le_bytes(),
            granule: (uat::PAGE_SIZE as u16).to_le_bytes(),
            granule_bits: uat::PAGE_SHIFT as u8,
            level_count: 3,
            levels: UatLevelEntry::standard_levels(),
            pad_94: [0; 0x14],
            status_a: [0; 8],
            status_b: [0; 8],
            extra_0: [0; 8],
            extra_1: [0; 8],
        }
    }
}

impl InitRoot {
    /// Wire size without `extra_0`/`extra_1` (`0xb8`, dual-ASC primary).
    pub(crate) const BASE_SIZE: usize = core::mem::offset_of!(Self, extra_0);
    /// Full wire size including `extra_0`/`extra_1` (`0xc8`, single-ASC and dual-ASC secondary).
    pub(crate) const FULL_SIZE: usize = core::mem::size_of::<Self>();

    /// Construct a default `InitRoot` tagged for `role` (`0` = primary, `1` = secondary).
    pub(crate) fn for_role(role: FirmwareRole) -> Self {
        let role_kind = match role {
            FirmwareRole::Primary => 0u32,
            FirmwareRole::Secondary => 1u32,
        };
        Self {
            role_kind: role_kind.to_le_bytes(),
            ..Self::default()
        }
    }

    /// View this host-owned staging record as raw little-endian wire bytes,
    /// sliced to `0xc8` bytes when `include_extras` is `true` or `0xb8` bytes
    /// when `false`.
    pub(crate) fn as_bytes(&self, include_extras: bool) -> &[u8] {
        let len = if include_extras {
            Self::FULL_SIZE
        } else {
            Self::BASE_SIZE
        };
        // SAFETY: All fields are initialized byte arrays or byte-aligned
        // `UatLevelEntry` records (`align == 1`, zero implicit padding).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), len) }
    }
}

/// One outer channel entry inside `MainConfig` (`0x20` bytes: 3 state pointers
/// + ring base pointer).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct ChannelEntry {
    /// `[read_state, done_state, producer_state]` firmware VAs.
    pub(crate) states: [[u8; 8]; 3],
    /// Outer ring buffer firmware VA.
    pub(crate) ring: [u8; 8],
}

impl ChannelEntry {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) const fn new(states: [u64; 3], ring: u64) -> Self {
        Self {
            states: [
                states[0].to_le_bytes(),
                states[1].to_le_bytes(),
                states[2].to_le_bytes(),
            ],
            ring: ring.to_le_bytes(),
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE) }
    }
}

/// Region descriptor triple embedded in dual-ASC `MainConfig` (`0x10` bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct RegionTriple {
    pub(crate) address: [u8; 8],
    pub(crate) value: [u8; 4],
    pub(crate) kind: [u8; 4],
}

// Per-chip M4 / A18 Pro / M5 `MainConfig` wire staging records:
// - `MainConfigG16G`: `0x500` B (`auxiliary: 5` @ `+0x24c`, `regions: 6` @ `+0x2c8`, `unaligned_ptr` @ `+0x469`).
// - `MainConfigG16C`: `0x500` B (`auxiliary: 6` @ `+0x24c`, `regions: 6` @ `+0x2d0`, `unaligned_ptr` @ `+0x471`; shared by `G16S`/`G16C`).
// - `MainConfigG17P`: `0x600` B (`auxiliary: 5` @ `+0x254`, `regions: 3` [`RegionTriple`]s @ `+0x2d0`, `unaligned_ptr` @ `+0x471`).
// - `MainConfigG17G`: `0x600` B (`auxiliary: 5` @ `+0x254`, `regions: 3` [`RegionTriple`]s @ `+0x2d0`, `unaligned_ptr` @ `+0x481`).
wire_struct_variants! {
    variants: [
        MainConfigG16G => G16G {
            size: 0x500,
            offsets: [
                channels == 0x20,
                auxiliary == 0x24c,
                regions == 0x2c8,
                kind == 0x2f8,
                byte_mask == 0x3d8,
                unaligned_ptr == 0x469,
                interval == 0x4c0,
            ],
        },
        MainConfigG16C => G16C {
            size: 0x500,
            offsets: [
                channels == 0x20,
                auxiliary == 0x24c,
                regions == 0x2d0,
                kind == 0x300,
                byte_mask == 0x3e0,
                unaligned_ptr == 0x471,
                interval == 0x4c0,
            ],
        },
        MainConfigG17P => G17P {
            size: 0x600,
            offsets: [
                channels == 0x20,
                auxiliary == 0x254,
                regions == 0x2d0,
                kind == 0x300,
                byte_mask == 0x3e0,
                unaligned_ptr == 0x471,
                interval == 0x4c0,
            ],
        },
        MainConfigG17G => G17G {
            size: 0x600,
            offsets: [
                channels == 0x20,
                auxiliary == 0x254,
                regions == 0x2d0,
                kind == 0x300,
                byte_mask == 0x3e0,
                unaligned_ptr == 0x481,
                interval == 0x4c0,
            ],
        },
    ];
    fields: {
        pub(crate) hwdata: [u8; 8] = [0; 8],
        pub(crate) repeated_0: [u8; 8] = [0; 8],
        pub(crate) repeated_1: [u8; 8] = [0; 8],
        pub(crate) pad_18: [u8; 8] = [0; 8],
        pub(crate) channels: [ChannelEntry; ChannelIndex::COUNT] =
            [ChannelEntry::default(); ChannelIndex::COUNT],
        [G16G, G16C] pub(crate) pad_240: [u8; 0x0c] = [0; 0x0c],
        [G17P, G17G] pub(crate) pad_240: [u8; 0x14] = [0; 0x14],
        [G16G, G17P, G17G] pub(crate) auxiliary: [[u8; 8]; 5] = [[0; 8]; 5],
        [G16C] pub(crate) auxiliary: [[u8; 8]; 6] = [[0; 8]; 6],
        pub(crate) pad_aux_tail: [u8; 0x54] = [0; 0x54],
        [G16G, G16C] pub(crate) regions: [[u8; 8]; 6] = [[0; 8]; 6],
        [G17P, G17G] pub(crate) regions: [RegionTriple; 3] = [RegionTriple::default(); 3],
        [G16G, G16C] pub(crate) kind: [u8; 4] = 4u32.to_le_bytes(),
        [G17P, G17G] pub(crate) kind: [u8; 4] = 0u32.to_le_bytes(),
        pub(crate) pad_kind_tail: [u8; 0xdc] = [0; 0xdc],
        pub(crate) byte_mask: [u8; 4] = 0xffu32.to_le_bytes(),
        [G16G, G16C, G17P] pub(crate) pad_mask_tail: [u8; 0x8d] = [0; 0x8d],
        [G17G] pub(crate) pad_mask_tail: [u8; 0x9d] = [0; 0x9d],
        /// Unaligned 64-bit pointer (`+0x469` on G16G, `+0x471` on G16S/G16C/G17P, `+0x481` on G17G).
        pub(crate) unaligned_ptr: [u8; 8] = [0; 8],
        [G16G] pub(crate) pad_ptr_tail: [u8; 0x4f] = [0; 0x4f],
        [G16C, G17P] pub(crate) pad_ptr_tail: [u8; 0x47] = [0; 0x47],
        [G17G] pub(crate) pad_ptr_tail: [u8; 0x37] = [0; 0x37],
        [G16G, G16C, G17P] pub(crate) interval: [u8; 4] = 0x16u32.to_le_bytes(),
        [G17G] pub(crate) interval: [u8; 4] = 0x15u32.to_le_bytes(),
        [G16G, G16C] pub(crate) pad_4c4: [u8; 0x3c] = [0; 0x3c],
        [G17P, G17G] pub(crate) pad_4c4: [u8; 0x13c] = [0; 0x13c],
    }
}

impl MainConfigG17P {
    /// Construct a default dual-ASC `MainConfig` for the primary or secondary ASC.
    pub(crate) fn for_role(role: FirmwareRole) -> Self {
        match role {
            FirmwareRole::Primary => Self::default(),
            FirmwareRole::Secondary => Self {
                kind: 4u32.to_le_bytes(),
                byte_mask: 0u32.to_le_bytes(),
                interval: 0x2au32.to_le_bytes(),
                ..Self::default()
            },
        }
    }
}

impl MainConfigG17G {
    /// Construct a default dual-ASC `MainConfig` for the primary or secondary ASC.
    pub(crate) fn for_role(role: FirmwareRole) -> Self {
        match role {
            FirmwareRole::Primary => Self::default(),
            FirmwareRole::Secondary => Self {
                kind: 0x0cu32.to_le_bytes(),
                byte_mask: 0u32.to_le_bytes(),
                interval: 0x2au32.to_le_bytes(),
                ..Self::default()
            },
        }
    }
}

/// One firmware MMIO aperture table entry inside `HwData` (`0x28` bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct MmioRegionEntry {
    pub(crate) physical: [u8; 8],
    pub(crate) fw_va: [u8; 8],
    pub(crate) size: [u8; 4],
    pub(crate) stride: [u8; 4],
    pub(crate) sgx_relative: [u8; 8],
    pub(crate) flags: [u8; 4],
    pub(crate) pad_24: [u8; 4],
}

impl MmioRegionEntry {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) const fn new(
        physical: u64,
        fw_va: u64,
        size: u32,
        stride: u32,
        sgx_relative: u64,
        flags: u32,
    ) -> Self {
        Self {
            physical: physical.to_le_bytes(),
            fw_va: fw_va.to_le_bytes(),
            size: size.to_le_bytes(),
            stride: stride.to_le_bytes(),
            sgx_relative: sgx_relative.to_le_bytes(),
            flags: flags.to_le_bytes(),
            pad_24: [0; 4],
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE) }
    }
}

/// Hardware region summary entry inside `HwData` (`0x40` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct HardwareRegionEntry {
    pub(crate) lead: [u8; 4],
    pub(crate) low_offset: [u8; 4],
    pub(crate) low_tag: [u8; 4],
    pub(crate) high_va: [u8; 8],
    pub(crate) count: [u8; 4],
    pub(crate) stride: [u8; 4],
    pub(crate) trail: [u8; 4],
    pub(crate) pad_20: [u8; 0x20],
}

/// Default `low_tag` selector (`0x70`) identifying the `0x70_xxxx_xxxx` GPU low VA band.
pub(crate) const HARDWARE_REGION_LOW_TAG: u32 = 0x70;

impl Default for HardwareRegionEntry {
    fn default() -> Self {
        Self {
            lead: [0; 4],
            low_offset: [0; 4],
            low_tag: HARDWARE_REGION_LOW_TAG.to_le_bytes(),
            high_va: [0; 8],
            count: [0; 4],
            stride: [0; 4],
            trail: [0; 4],
            pad_20: [0; 0x20],
        }
    }
}

impl HardwareRegionEntry {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE) }
    }
}

/// Offset of the board peak power limit (mW) inside `RegionC`.
pub(crate) const REGION_C_POWER_LIMIT_OFFSET: usize = 0x0084;

/// Offsets of the `fwctl` state and ring pointers inside `PrimaryStatus`.
pub(crate) const PRIMARY_STATUS_FWCTL_STATE_OFFSET: usize = 0x48e0;
pub(crate) const PRIMARY_STATUS_FWCTL_RING_OFFSET: usize = 0x48e8;
/// Offsets of the fast-die0 thermal limit/release thresholds (centi-deg C) inside `PrimaryStatus`.
pub(crate) const PRIMARY_STATUS_FAST_DIE0_LIMIT_OFFSET: usize = 0xe508;
pub(crate) const PRIMARY_STATUS_FAST_DIE0_RELEASE_OFFSET: usize = 0xe50c;
/// Offset of the board peak power limit (mW) inside `PrimaryStatus`.
pub(crate) const PRIMARY_STATUS_POWER_LIMIT_OFFSET: usize = 0xe56c;

/// Populate a `RegionC` staging buffer in-place from a chip's [`BootProfile`]
/// and optional board-specific DT power limit (mW).
/// Typed `RegionC` dynamic fields (`power_limit_mw` at `+0x0084`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct RegionCDynamic {
    pub(crate) pad_0000: [u8; REGION_C_POWER_LIMIT_OFFSET],
    pub(crate) power_limit_mw: Le32,
}
unsafe impl WireStruct for RegionCDynamic {}

/// Typed `PrimaryStatus` dynamic fields (`fwctl_state`/`fwctl_ring` at `+0x48e0`,
/// `fast_die0_limit`/`fast_die0_release` at `+0xe508`, `power_limit_mw` at `+0xe56c`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct PrimaryStatusDynamic {
    pub(crate) pad_0000: [u8; PRIMARY_STATUS_FWCTL_STATE_OFFSET],
    pub(crate) fwctl_state: FwPtr<u8>,
    pub(crate) fwctl_ring: FwPtr<u8>,
    pub(crate) pad_48f0: [u8; PRIMARY_STATUS_FAST_DIE0_LIMIT_OFFSET - PRIMARY_STATUS_FWCTL_RING_OFFSET - 8],
    pub(crate) fast_die0_limit: Le32,
    pub(crate) fast_die0_release: Le32,
    pub(crate) pad_e510: [u8; PRIMARY_STATUS_POWER_LIMIT_OFFSET - PRIMARY_STATUS_FAST_DIE0_RELEASE_OFFSET - 4],
    pub(crate) power_limit_mw: Le32,
}
unsafe impl WireStruct for PrimaryStatusDynamic {}

const _: () = {
    assert!(core::mem::offset_of!(RegionCDynamic, power_limit_mw) == REGION_C_POWER_LIMIT_OFFSET);
    assert!(core::mem::offset_of!(PrimaryStatusDynamic, fwctl_state) == PRIMARY_STATUS_FWCTL_STATE_OFFSET);
    assert!(core::mem::offset_of!(PrimaryStatusDynamic, fwctl_ring) == PRIMARY_STATUS_FWCTL_RING_OFFSET);
    assert!(core::mem::offset_of!(PrimaryStatusDynamic, fast_die0_limit) == PRIMARY_STATUS_FAST_DIE0_LIMIT_OFFSET);
    assert!(core::mem::offset_of!(PrimaryStatusDynamic, fast_die0_release) == PRIMARY_STATUS_FAST_DIE0_RELEASE_OFFSET);
    assert!(core::mem::offset_of!(PrimaryStatusDynamic, power_limit_mw) == PRIMARY_STATUS_POWER_LIMIT_OFFSET);
};

pub(crate) fn write_region_c(
    out: &mut [u8],
    profile: &BootProfile,
    max_power_mw: Option<u32>,
) -> Result<(), WireError> {
    if out.len() != profile.region_c_size || out.len() < RegionCDynamic::WIRE_SIZE {
        return Err(WireError::InvalidSize);
    }
    out.fill(0);
    for &(off, val) in profile.region_c_defaults {
        if off + 4 > out.len() {
            return Err(WireError::Overflow);
        }
        out[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }
    let limit = max_power_mw.unwrap_or(profile.default_max_power_mw);
    if limit != 0 {
        RegionCDynamic::wire_from_bytes_mut(out)?.power_limit_mw = limit.into();
    }
    Ok(())
}

/// Populate a `PrimaryStatus` (`0xeb00` bytes) staging buffer in-place from a
/// chip's [`BootProfile`], `fwctl` state/ring VAs, and optional DT power/thermal overrides.
pub(crate) fn write_primary_status(
    out: &mut [u8],
    profile: &BootProfile,
    fwctl_state_va: u64,
    fwctl_ring_va: u64,
    max_power_mw: Option<u32>,
    fast_die0_release_temp: Option<u32>,
) -> Result<(), WireError> {
    if out.len() != profile.primary_status_size || out.len() < PrimaryStatusDynamic::WIRE_SIZE {
        return Err(WireError::InvalidSize);
    }
    out.fill(0);
    for &(off, val) in profile.primary_status_defaults {
        if off + 4 > out.len() {
            return Err(WireError::Overflow);
        }
        out[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }
    let ps = PrimaryStatusDynamic::wire_from_bytes_mut(out)?;
    ps.fwctl_state = FwPtr::from_va(fwctl_state_va);
    ps.fwctl_ring = FwPtr::from_va(fwctl_ring_va);
    ps.fast_die0_limit = profile.fast_die0_limit_temp.saturating_mul(100).into();
    ps.fast_die0_release = fast_die0_release_temp
        .unwrap_or(profile.fast_die0_release_temp)
        .saturating_mul(100)
        .into();
    let limit = max_power_mw.unwrap_or(profile.default_max_power_mw);
    if limit != 0 {
        ps.power_limit_mw = limit.into();
    }
    Ok(())
}

/// 16-byte (`0x10`) compact firmware handoff header (`host_magic`, `context`, `flag`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct HandoffHeader {
    pub(crate) host_magic: Le64,
    pub(crate) context_value: Le32,
    pub(crate) flag: u8,
    pub(crate) pad_0d: [u8; 3],
}

// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/byte arrays.
unsafe impl WireStruct for HandoffHeader {}

/// 1608-byte (`0x648`) Apple9/10 cold-boot handoff header (`handoff_base`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct G17ColdHandoffHeader {
    pub(crate) host_magic: Le64,
    pub(crate) pad_08: [u8; 0x10],
    pub(crate) context_value: Le32,
    pub(crate) pad_1c: [u8; 0x61c],
    pub(crate) flag: u8,
    pub(crate) pad_639: [u8; 7],
    pub(crate) clear_word: Le64,
}

// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/byte arrays.
unsafe impl WireStruct for G17ColdHandoffHeader {}

/// `G16` `status_b + 0x4018` topology header (`topology`, `packed_mask`, `mode`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct StatusBTopologyG16 {
    pub(crate) topology: Le64,
    pub(crate) packed_mask: Le64,
    pub(crate) pad_10: [u8; 0x88],
    pub(crate) mode: Le64,
}
unsafe impl WireStruct for StatusBTopologyG16 {}

/// `G16` `status_b + 0x48e0` maintenance pointer pair.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct StatusBMaintPointersG16 {
    pub(crate) maint_a: FwPtr<u8>,
    pub(crate) maint_b: FwPtr<u8>,
}
unsafe impl WireStruct for StatusBMaintPointersG16 {}

/// `G17G` `status_a` control header (`+0x00..+0x18`).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct G17gStatusAHeader {
    pub(crate) state: Le32,
    pub(crate) enable: Le32,
    pub(crate) pad_08: [u8; 8],
    pub(crate) flag_10: Le32,
    pub(crate) flag_14: Le32,
}
unsafe impl WireStruct for G17gStatusAHeader {}

/// 256-byte (`0x100`) `G17G` address-table entry pointing at a scheduler slot.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct G17gAddressTableEntry {
    pub(crate) scheduler_slot: FwPtr<u32>,
    pub(crate) pad_08: [u8; 0xf8],
}
unsafe impl WireStruct for G17gAddressTableEntry {}

/// 24-byte (`0x18`) `G16G` `status_a` boot-handshake header (`state`, `enable`,
/// firmware-written `ready` flag at `+0x14`).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct G16gStatusAHeader {
    pub(crate) state: Le32,
    pub(crate) enable: Le32,
    pub(crate) pad_08: [u8; 0x0c],
    pub(crate) ready: Le32,
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/byte arrays.
unsafe impl WireStruct for G16gStatusAHeader {}

/// `G16G` runtime pointer & enable block at `0xffff_fc20_0003_4f88`.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct G16gRuntimePointers {
    pub(crate) ring_a: FwPtr<u8>,
    pub(crate) ring_b: FwPtr<u8>,
    pub(crate) pad_10: [u8; 0x3c],
    pub(crate) enable: Le32,
}
unsafe impl WireStruct for G16gRuntimePointers {}

/// `G16G` opening boot-barrier status pair at `0xffff_fc20_0003_f190`.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct G16gBootBarrierStatus {
    pub(crate) slot_a: Le32,
    pub(crate) pad_04: [u8; 4],
    pub(crate) slot_b: Le32,
}
unsafe impl WireStruct for G16gBootBarrierStatus {}

/// `G13`/`G14` `GpuGlobalStatsFrag` current-stamp sentinel fields.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct FragStatsCurStamp {
    pub(crate) cur_stamp_id: Le32,
    pub(crate) pad_04: [u8; 0x14],
    pub(crate) unk_id: Le32,
}
unsafe impl WireStruct for FragStatsCurStamp {}

/// 8-byte auxiliary framebuffer descriptor seed written into `aux_fb` on `G16G`/`G17P`/`G17G`.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct AuxFbHeader {
    pub(crate) descriptor_lo: Le32,
    pub(crate) descriptor_hi: Le32,
}
unsafe impl WireStruct for AuxFbHeader {}

/// 12-byte (`0x0c`) M1/M2 TVB `BlockControl` header (`total`, `wptr`, `reserved`).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct TvbBlockControlHeader {
    pub(crate) total: Le32,
    pub(crate) wptr: Le32,
    pub(crate) reserved: Le32,
}
unsafe impl WireStruct for TvbBlockControlHeader {}

/// 36-byte (`0x24`) M1/M2 TVB `Stats` header (`reset` at `+0x20`).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct TvbStatsHeader {
    pub(crate) pad_00: [u8; 0x20],
    pub(crate) reset: Le32,
}
unsafe impl WireStruct for TvbStatsHeader {}

/// 16-byte (`0x10`) UAT TTBAT context entry (`ttb0`, `ttb1`).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct TtbatEntry {
    pub(crate) ttb0: Le64,
    pub(crate) ttb1: Le64,
}
unsafe impl WireStruct for TtbatEntry {}

/// 8-byte (`0x08`) firmware status control header (`state`, `enable`).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct StatusControlHeader {
    pub(crate) state: Le32,
    pub(crate) enable: Le32,
}
unsafe impl WireStruct for StatusControlHeader {}

/// 64-byte (`0x40`) dual-ASC (`G17P`/`G17G`) firmware channel control block.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct ChannelControl {
    pub(crate) mode: Le64,
    pub(crate) pad_08: [u8; 0x18],
    pub(crate) flags: Le64,
    pub(crate) pad_28: [u8; 0x08],
    pub(crate) mask: Le64,
    pub(crate) pad_38: [u8; 0x08],
}
unsafe impl WireStruct for ChannelControl {}

impl ChannelControl {
    pub(crate) const fn default_g17() -> Self {
        Self {
            mode: Le64::new(0x0000_0100_0000_ffff),
            pad_08: [0; 0x18],
            flags: Le64::new(0x0002_0000_0000_0000),
            pad_28: [0; 0x08],
            mask: Le64::new(0x0000_0000_ff00_0000),
            pad_38: [0; 0x08],
        }
    }
}

/// 160-byte (`0xa0`) M5 (`G17G`) boot resource descriptor block.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct G17gResourceDescriptor {
    pub(crate) pad_00: [u8; 0x20],
    pub(crate) index: FwPtr<u8>,
    pub(crate) scratch: FwPtr<u8>,
    pub(crate) size_30: Le32,
    pub(crate) stride_34: Le32,
    pub(crate) limit_38: Le32,
    pub(crate) count_3c: Le32,
    pub(crate) pad_40: [u8; 4],
    pub(crate) ids: FwPtr<u8>,
    pub(crate) status: FwPtr<u8>,
    pub(crate) tag_54: Le32,
    pub(crate) span_58: Le32,
    pub(crate) pad_5c: [u8; 8],
    pub(crate) flags: FwPtr<u8>,
    pub(crate) pad_6c: [u8; 0x10],
    pub(crate) cap_7c: Le32,
    pub(crate) cap_80: Le32,
    pub(crate) relative: Le32,
    pub(crate) pad_88: [u8; 0x18],
}
unsafe impl WireStruct for G17gResourceDescriptor {}

impl G17gResourceDescriptor {
    pub(crate) const fn new(
        index: u64,
        scratch: u64,
        ids: u64,
        status: u64,
        flags: u64,
        relative: u32,
    ) -> Self {
        Self {
            pad_00: [0; 0x20],
            index: FwPtr::from_va(index),
            scratch: FwPtr::from_va(scratch),
            size_30: Le32::new(0x1_8000),
            stride_34: Le32::new(0x30),
            limit_38: Le32::new(0x5cd),
            count_3c: Le32::new(0x3),
            pad_40: [0; 4],
            ids: FwPtr::from_va(ids),
            status: FwPtr::from_va(status),
            tag_54: Le32::new(0x2f),
            span_58: Le32::new(0x8_0000),
            pad_5c: [0; 8],
            flags: FwPtr::from_va(flags),
            pad_6c: [0; 0x10],
            cap_7c: Le32::new(0x5cd0),
            cap_80: Le32::new(0x1ef0),
            relative: Le32::new(relative),
            pad_88: [0; 0x18],
        }
    }
}

/// 64-byte (`0x40`) `G17P` boot control-job entry.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct ControlJobEntry {
    pub(crate) header: Le64,
    pub(crate) secondary: Le64,
    pub(crate) pad_10: [u8; 0x20],
    pub(crate) descriptor: FwPtr<u8>,
    pub(crate) queue: FwPtr<u8>,
}
unsafe impl WireStruct for ControlJobEntry {}

impl ControlJobEntry {
    pub(crate) const fn new(header: u64, secondary: u64, descriptor: u64, queue: u64) -> Self {
        Self {
            header: Le64::new(header),
            secondary: Le64::new(secondary),
            pad_10: [0; 0x20],
            descriptor: FwPtr::from_va(descriptor),
            queue: FwPtr::from_va(queue),
        }
    }
}

/// 64-byte (`0x40`) `G16` firmware resume-table entry.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct ResumeTableEntry {
    pub(crate) target: FwPtr<u8>,
    pub(crate) pad_08: [u8; 0x38],
}
unsafe impl WireStruct for ResumeTableEntry {}

impl ResumeTableEntry {
    pub(crate) const fn new(target: u64) -> Self {
        Self {
            target: FwPtr::from_va(target),
            pad_08: [0; 0x38],
        }
    }
}

/// 896-byte (`0x380`) `G17P` boot context descriptor block.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct G17pBootCtxBlock {
    pub(crate) pad_000: [u8; 0x200],
    pub(crate) config_200: Le64,
    pub(crate) pad_208: [u8; 0x18],
    pub(crate) mask_220: Le64,
    pub(crate) flag_228: Le64,
    pub(crate) aperture_230: Le64,
    pub(crate) pad_238: [u8; 0x118],
    pub(crate) slots_350: [Le64; 4],
    pub(crate) pad_370: [u8; 0x08],
    pub(crate) active_mask_378: Le64,
}
unsafe impl WireStruct for G17pBootCtxBlock {}

/// 16-byte (`0x10`) `G13`/`G14` firmware status header (`fwctl_state`, `fwctl_ring`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct FwStatusHeader {
    pub(crate) fwctl_state: FwPtr<u8>,
    pub(crate) fwctl_ring: FwPtr<u8>,
}
unsafe impl WireStruct for FwStatusHeader {}

/// 64-byte (`0x40`) `G13`/`G14` `DeviceControl` Initialize message.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct DevCtrlInitMsg {
    pub(crate) opcode: Le32,
    pub(crate) pad_04: [u8; 0x3c],
}
unsafe impl WireStruct for DevCtrlInitMsg {}

/// 36-byte (`0x24`) `G13`/`G14` `DeviceControl` ring state header.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct DevCtrlState {
    pub(crate) pad_00: [u8; 0x20],
    pub(crate) write_ptr: Le32,
}
unsafe impl WireStruct for DevCtrlState {}

const _: () = {
    assert!(core::mem::size_of::<HandoffHeader>() == 0x10);
    assert!(core::mem::offset_of!(HandoffHeader, host_magic) == handoff::HOST_MAGIC_OFFSET);
    assert!(core::mem::offset_of!(HandoffHeader, context_value) == handoff::CONTEXT_OFFSET);
    assert!(core::mem::offset_of!(HandoffHeader, flag) == handoff::FLAG_OFFSET);
    assert!(core::mem::size_of::<G17ColdHandoffHeader>() == 0x648);
    assert!(core::mem::offset_of!(G17ColdHandoffHeader, host_magic) == 0x00);
    assert!(core::mem::offset_of!(G17ColdHandoffHeader, context_value) == 0x18);
    assert!(core::mem::offset_of!(G17ColdHandoffHeader, flag) == 0x638);
    assert!(core::mem::offset_of!(G17ColdHandoffHeader, clear_word) == 0x640);
    assert!(core::mem::offset_of!(StatusBTopologyG16, packed_mask) == 0x08);
    assert!(core::mem::offset_of!(StatusBTopologyG16, mode) == 0x98);
    assert!(core::mem::size_of::<StatusBMaintPointersG16>() == 0x10);
    assert!(core::mem::offset_of!(G17gStatusAHeader, enable) == 0x04);
    assert!(core::mem::offset_of!(G17gStatusAHeader, flag_10) == 0x10);
    assert!(core::mem::offset_of!(G17gStatusAHeader, flag_14) == 0x14);
    assert!(core::mem::size_of::<G17gAddressTableEntry>() == 0x100);
    assert!(core::mem::size_of::<G16gStatusAHeader>() == 0x18);
    assert!(core::mem::offset_of!(G16gStatusAHeader, enable) == 0x04);
    assert!(core::mem::offset_of!(G16gStatusAHeader, ready) == 0x14);
    assert!(core::mem::offset_of!(G16gRuntimePointers, ring_b) == 0x08);
    assert!(core::mem::offset_of!(G16gRuntimePointers, enable) == 0x4c);
    assert!(core::mem::offset_of!(G16gBootBarrierStatus, slot_b) == 0x08);
    assert!(core::mem::offset_of!(FragStatsCurStamp, unk_id) == 0x18);
    assert!(core::mem::size_of::<AuxFbHeader>() == 0x08);
    assert!(core::mem::size_of::<TvbBlockControlHeader>() == 0x0c);
    assert!(core::mem::offset_of!(TvbStatsHeader, reset) == 0x20);
    assert!(core::mem::size_of::<TtbatEntry>() == 0x10);
    assert!(core::mem::size_of::<StatusControlHeader>() == 0x08);
    assert!(core::mem::size_of::<ChannelControl>() == 0x40);
    assert!(core::mem::offset_of!(ChannelControl, flags) == 0x20);
    assert!(core::mem::offset_of!(ChannelControl, mask) == 0x30);
    assert!(core::mem::size_of::<G17gResourceDescriptor>() == 0xa0);
    assert!(core::mem::offset_of!(G17gResourceDescriptor, index) == 0x20);
    assert!(core::mem::offset_of!(G17gResourceDescriptor, size_30) == 0x30);
    assert!(core::mem::offset_of!(G17gResourceDescriptor, ids) == 0x44);
    assert!(core::mem::offset_of!(G17gResourceDescriptor, status) == 0x4c);
    assert!(core::mem::offset_of!(G17gResourceDescriptor, tag_54) == 0x54);
    assert!(core::mem::offset_of!(G17gResourceDescriptor, flags) == 0x64);
    assert!(core::mem::offset_of!(G17gResourceDescriptor, cap_7c) == 0x7c);
    assert!(core::mem::offset_of!(G17gResourceDescriptor, relative) == 0x84);
    assert!(core::mem::size_of::<ControlJobEntry>() == 0x40);
    assert!(core::mem::offset_of!(ControlJobEntry, descriptor) == 0x30);
    assert!(core::mem::offset_of!(ControlJobEntry, queue) == 0x38);
    assert!(core::mem::size_of::<ResumeTableEntry>() == 0x40);
    assert!(core::mem::size_of::<G17pBootCtxBlock>() == 0x380);
    assert!(core::mem::offset_of!(G17pBootCtxBlock, config_200) == 0x200);
    assert!(core::mem::offset_of!(G17pBootCtxBlock, mask_220) == 0x220);
    assert!(core::mem::offset_of!(G17pBootCtxBlock, slots_350) == 0x350);
    assert!(core::mem::offset_of!(G17pBootCtxBlock, active_mask_378) == 0x378);
    assert!(core::mem::size_of::<FwStatusHeader>() == 0x10);
    assert!(core::mem::size_of::<DevCtrlInitMsg>() == 0x40);
    assert!(core::mem::offset_of!(DevCtrlState, write_ptr) == 0x20);
};

/// Populate the firmware handoff page header (`host_magic`, `context`, `flag`).
pub(crate) fn write_handoff_header(
    out: &mut [u8],
    host_magic: u64,
    context_value: u32,
) -> Result<(), WireError> {
    let hdr = HandoffHeader::wire_from_bytes_mut(out)?;
    hdr.host_magic = host_magic.into();
    hdr.context_value = context_value.into();
    hdr.flag = handoff::FLAG_READY;
    Ok(())
}

const _: () = {
    assert!(core::mem::align_of::<InitRoot>() == 1);
    assert!(InitRoot::BASE_SIZE == 0xb8);
    assert!(InitRoot::FULL_SIZE == 0xc8);
    assert!(core::mem::offset_of!(InitRoot, version) == 0x00);
    assert!(core::mem::offset_of!(InitRoot, region_a) == 0x08);
    assert!(core::mem::offset_of!(InitRoot, main_config) == 0x18);
    assert!(core::mem::offset_of!(InitRoot, region_c) == 0x20);
    assert!(core::mem::offset_of!(InitRoot, role_kind) == 0x28);
    assert!(core::mem::offset_of!(InitRoot, granule) == 0x30);
    assert!(core::mem::offset_of!(InitRoot, levels) == 0x34);
    assert!(core::mem::offset_of!(InitRoot, status_a) == 0xa8);
    assert!(core::mem::offset_of!(InitRoot, status_b) == 0xb0);
    assert!(core::mem::offset_of!(InitRoot, extra_0) == 0xb8);
    assert!(core::mem::offset_of!(InitRoot, extra_1) == 0xc0);

    assert!(core::mem::size_of::<UatLevelEntry>() == 0x20);
    assert!(core::mem::align_of::<UatLevelEntry>() == 1);
    assert!(core::mem::offset_of!(UatLevelEntry, entry_size) == 0x00);
    assert!(core::mem::offset_of!(UatLevelEntry, index_shift) == 0x03);
    assert!(core::mem::offset_of!(UatLevelEntry, entries) == 0x04);
    assert!(core::mem::offset_of!(UatLevelEntry, physical_mask) == 0x10);
    assert!(core::mem::offset_of!(UatLevelEntry, index_mask) == 0x18);

    assert!(ChannelEntry::SIZE == 0x20);
    assert!(MmioRegionEntry::SIZE == 0x28);
    assert!(HardwareRegionEntry::SIZE == 0x40);
};
