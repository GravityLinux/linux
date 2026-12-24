// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Shared 3D render wire types, descriptor substructs, and geometry
//! calculators for Apple AGX GPUs.
//!
//! Both `TilingDescriptor` (`0x9c0` bytes) and `FragmentDescriptor` (`0x2240`
//! bytes) are decomposed into logical `#[repr(C)]` (`align == 1`) hardware
//! substructs with compile-time size and offset assertions:
//! - [`RegisterProgramSlot`] (`0x720` B) — reused 5× across TA & FR programs
//! - [`RenderSamplerBlock`] (`0x1c` B) — reused across TA & FR sampler headers
//! - [`RenderTimestampBlock`] (`0x20` B) — reused across TA & FR timestamps
//! - [`ZlsAttachment`] (`0x30` B) — reused for depth and stencil ZLS bindings
//! - [`TilingHeader`], [`TilingMeta`], [`TilingCompletionTail`]
//! - [`FragmentHeader`], [`FragmentAttachments`], [`FragmentCompletionTail`]
//!
//! All large descriptors encode directly into caller-owned heap slices so the
//! kernel stack never holds multi-kilobyte staging buffers. Per-chip register
//! sequences and descriptor wire quirks live in each chip module (`hw/`) and
//! are dispatched through [`crate::hw::ScheduledCodec`].

use crate::{
    fw::{
        compute::RegisterWrite,
        FwPtr,
        Le32,
        Le64,
        WireStruct,
        proto::{
            layout,
            WorkOpcode, //
        },
        WireError, //
    },
    hw::{
        regs::uat,
        CompactTvbSpec, //
    },
};

/// Size of one Parameter Buffer block (128 KiB = 4 × 32 KiB TVB pages).
pub(crate) const TVB_BLOCK_SIZE: u32 = 0x2_0000;
/// Stride between consecutive TVB blocks in the compact VA aperture (`128 KiB + 32 KiB` guard).
pub(crate) const TVB_BLOCK_STRIDE: u64 = 0x2_8000;
/// Size of one hardware TVB page (`32 KiB`).
pub(crate) const TVB_PAGE_SIZE: u64 = 0x8000;
/// Number of 32 KiB pages per 128 KiB TVB block.
pub(crate) const TVB_PAGES_PER_BLOCK: u32 = 4;
/// Standard user VM compact render-context low-VA base (`64 GiB`).
pub(crate) const TVB_CONTEXT_BASE: u64 = 0x10_0000_0000;
/// Compact 4 GiB render-context ceiling (`68 GiB`).
pub(crate) const TVB_CONTEXT_LIMIT: u64 = TVB_CONTEXT_BASE + (1u64 << 32);
/// Low-VA upper bound for Parameter Buffer page-list descriptors (`128 GiB`).
pub(crate) const TVB_PAGE_LIST_VA_LIMIT: u64 = 0x20_0000_0000;

/// Size of the per-VM operand pool directory (`16 MiB` default).
pub(crate) const OPERAND_DIRECTORY_SIZE: u64 = 0x100_0000;
/// Size of the per-VM operand pool table (`64 KiB`).
pub(crate) const OPERAND_TABLE_SIZE: u64 = 0x1_0000;
/// Number of 4 KiB hardware operand pages per 8 MiB backing buffer.
pub(crate) const OPERAND_PAGES_PER_BUFFER: u32 = 2048;

/// Default auxiliary framebuffer page count programmed into FR register `0x15049`.
pub(crate) const AUX_FB_PAGE_COUNT_DEFAULT: u64 = 0x10_0000;

/// Maximum length of a Tiling (`TA`) primary register program (`87` on G16C, `73` on G17P/G17G, `93` on G17S).
pub(crate) const MAX_TILING_PROGRAM_REGS: usize = 100;
/// Maximum length of a Tiling (`TA`) secondary register program (`9` on G17G).
pub(crate) const MAX_TILING_SECONDARY_REGS: usize = 9;
/// Maximum length of a Fragment (`FR`) primary register program (`95` on G16C, `89` on G17P/G17G, `96` on G17S).
pub(crate) const MAX_FRAGMENT_PROGRAM_REGS: usize = 96;
/// Maximum lengths of the three partial-render fragment programs (`16/23/10` on G16C/G17P, `17/24/12` on G17G).
pub(crate) const MAX_PARTIAL_STORE_REGS: usize = 17;
pub(crate) const MAX_PARTIAL_RESUME_REGS: usize = 24;
pub(crate) const MAX_PARTIAL_LOAD_REGS: usize = 12;

/// `OperandSupport::kind` selector for compute vs render operand pools.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub(crate) enum OperandPoolKind {
    Compute = 2,
    RenderBankedCompact = 3,
    Render = 4,
}

/// Variable-length encoded [`OperandSupport`] wire bytes (`0x64` or `0x70` bytes)
/// held inline without heap allocation.
#[derive(Copy, Clone)]
pub(crate) struct EncodedOperandSupport {
    buf: [u8; 0x80],
    len: usize,
}

impl EncodedOperandSupport {
    /// Construct an inline [`EncodedOperandSupport`] from a `<= 0x80`-byte slice.
    pub(crate) fn from_slice(src: &[u8]) -> Result<Self, WireError> {
        if src.len() > 0x80 {
            return Err(WireError::InvalidSize);
        }
        let mut buf = [0u8; 0x80];
        buf[..src.len()].copy_from_slice(src);
        Ok(Self {
            buf,
            len: src.len(),
        })
    }
}

impl core::ops::Deref for EncodedOperandSupport {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

/// 256-byte (`0x100`) DirectFList (`G16G`) per-VM shader operand pool support descriptor.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct OperandSupportDirectFList {
    pub(crate) slot_hi: Le64,
    pub(crate) slot: Le32,
    pub(crate) pad_0c: [u8; 0x04],
    pub(crate) resource_class: Le32,
    pub(crate) directory: Le64,
    pub(crate) dir_capacity: Le32,
    pub(crate) pad_20: [u8; 0x04],
    pub(crate) registered_pages: Le32,
    pub(crate) pad_28: [u8; 0x04],
    pub(crate) total_pages: Le32,
    pub(crate) table: Le64,
    pub(crate) pad_38: [u8; 0x08],
    pub(crate) page_scale: Le32,
    pub(crate) pad_44: [u8; 0x04],
    pub(crate) entries_bytes: Le32,
    pub(crate) auxiliary: FwPtr<Le32>,
    pub(crate) pad_54: [u8; 0xac],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for OperandSupportDirectFList {}

impl Default for OperandSupportDirectFList {
    fn default() -> Self {
        // SAFETY: `WireStruct` guarantees all-zero is a valid representation.
        unsafe { core::mem::zeroed() }
    }
}

/// 100-byte (`0x64`) per-VM shader operand pool (`FList`) descriptor shared
/// across concurrent compute and render queues in a VM.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct OperandSupport {
    pub(crate) header: [u8; 4],
    pub(crate) pad_04: [u8; 4],
    pub(crate) active: [u8; 4],
    pub(crate) pad_0c: [u8; 4],
    pub(crate) resource_class: [u8; 4],
    pub(crate) directory: [u8; 8],
    pub(crate) capacity: [u8; 4],
    pub(crate) pad_20: [u8; 4],
    pub(crate) registered_pages: [u8; 4],
    pub(crate) notify: [u8; 4],
    pub(crate) available_pages: [u8; 4],
    pub(crate) table: [u8; 8],
    pub(crate) pad_38: [u8; 8],
    pub(crate) page_scale: [u8; 4],
    pub(crate) pad_44: [u8; 4],
    pub(crate) entries: [u8; 4],
    pub(crate) auxiliary: [u8; 8],
    pub(crate) pad_54: [u8; 8],
    pub(crate) compute_flag: [u8; 4],
    pub(crate) kind: [u8; 4],
}

impl Default for OperandSupport {
    fn default() -> Self {
        // SAFETY: All fields are byte arrays (`align == 1`).
        let mut raw: Self = unsafe { core::mem::zeroed() };
        raw.header = 1u32.to_le_bytes();
        raw.resource_class = 2u32.to_le_bytes();
        raw.capacity = ((OPERAND_DIRECTORY_SIZE / 8) as u32).to_le_bytes();
        raw.page_scale = 4u32.to_le_bytes();
        raw.compute_flag = 1u32.to_le_bytes();
        raw.kind = (OperandPoolKind::Compute as u32).to_le_bytes();
        raw
    }
}

impl OperandSupport {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    /// Construct a compute operand-pool descriptor for `buffer_count` backing buffers.
    pub(crate) fn for_compute(
        directory_va: u64,
        table_va: u64,
        auxiliary_va: u64,
        buffer_count: u32,
    ) -> Result<Self, WireError> {
        let page_mask = uat::PAGE_OFFSET_MASK;
        if buffer_count == 0
            || buffer_count > 1024
            || [directory_va, table_va, auxiliary_va].contains(&0)
            || ((directory_va | table_va | auxiliary_va) & page_mask) != 0
            || directory_va
                .checked_add(OPERAND_DIRECTORY_SIZE)
                .is_none_or(|end| end > (1u64 << 42))
            || table_va
                .checked_add(OPERAND_TABLE_SIZE)
                .is_none_or(|end| end > (1u64 << 42))
        {
            return Err(WireError::Invalid);
        }
        let pages = buffer_count * OPERAND_PAGES_PER_BUFFER;
        Ok(Self {
            directory: directory_va.to_le_bytes(),
            table: table_va.to_le_bytes(),
            auxiliary: auxiliary_va.to_le_bytes(),
            registered_pages: pages.to_le_bytes(),
            available_pages: pages.to_le_bytes(),
            entries: (buffer_count * 8).to_le_bytes(),
            ..Self::default()
        })
    }

    /// Construct a `G16S`/`G16C` render operand-pool descriptor (`kind = Render`).
    pub(crate) fn for_render(
        directory_va: u64,
        table_va: u64,
        auxiliary_va: u64,
        allocated_buffers: u32,
        registered_buffers: u32,
        entry_buffers: u32,
        operand_bank: u32,
    ) -> Result<Self, WireError> {
        if registered_buffers > entry_buffers || entry_buffers > allocated_buffers {
            return Err(WireError::Invalid);
        }
        let mut raw = Self::for_compute(directory_va, table_va, auxiliary_va, allocated_buffers)?;
        let reg_pages = (registered_buffers * OPERAND_PAGES_PER_BUFFER).to_le_bytes();
        raw.active = operand_bank.to_le_bytes();
        raw.registered_pages = reg_pages;
        raw.available_pages = reg_pages;
        raw.entries = (entry_buffers * 8).to_le_bytes();
        raw.compute_flag = [0; 4];
        raw.kind = (OperandPoolKind::Render as u32).to_le_bytes();
        Ok(raw)
    }

    /// Construct a banked compute operand-pool descriptor (`G16S`/`G16C`, `G17P`, `G16G`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_banked_compute(
        header: u32,
        operand_bank: u32,
        directory_va: u64,
        table_va: u64,
        auxiliary_va: u64,
        num_buffers: u32,
        buf_size: usize,
        dir_size: usize,
    ) -> Self {
        let total_4k_pages = num_buffers * ((buf_size / 0x1000) as u32);
        let mut raw = Self::default();
        raw.header = header.to_le_bytes();
        raw.active = operand_bank.to_le_bytes();
        raw.resource_class = 2u32.to_le_bytes();
        raw.directory = directory_va.to_le_bytes();
        raw.capacity = ((dir_size / 8) as u32).to_le_bytes();
        raw.registered_pages = total_4k_pages.to_le_bytes();
        raw.available_pages = total_4k_pages.to_le_bytes();
        raw.table = table_va.to_le_bytes();
        raw.page_scale = 4u32.to_le_bytes();
        raw.entries = (num_buffers * 8).to_le_bytes();
        raw.auxiliary = auxiliary_va.to_le_bytes();
        raw.compute_flag = 1u32.to_le_bytes();
        raw.kind = (OperandPoolKind::Compute as u32).to_le_bytes();
        raw
    }

    /// Construct an M5 (`G17G`) 100-byte (`0x64`) operand-support descriptor.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn for_g17g(
        header: u32,
        active: u32,
        resource_class: u32,
        kind: u32,
        compute_flag: u32,
        directory_va: u64,
        table_va: u64,
        auxiliary_va: u64,
        resource_mib: u32,
        cursor: u32,
    ) -> Result<Self, WireError> {
        if directory_va >= (1u64 << 43)
            || table_va >= (1u64 << 43)
            || resource_mib >= (1u32 << 24)
        {
            return Err(WireError::Invalid);
        }
        let pages = resource_mib << 8;
        // SAFETY: All fields are byte arrays (`align == 1`).
        let mut raw: Self = unsafe { core::mem::zeroed() };
        raw.header = header.to_le_bytes();
        raw.active = active.to_le_bytes();
        raw.resource_class = resource_class.to_le_bytes();
        raw.directory = directory_va.to_le_bytes();
        raw.capacity = 0x0008_0000u32.to_le_bytes();
        raw.registered_pages = pages.to_le_bytes();
        raw.available_pages = pages.to_le_bytes();
        raw.table = table_va.to_le_bytes();
        raw.entries = cursor.to_le_bytes();
        raw.auxiliary = auxiliary_va.to_le_bytes();
        raw.compute_flag = compute_flag.to_le_bytes();
        raw.kind = kind.to_le_bytes();
        Ok(raw)
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.wire_as_bytes()
    }
}

// SAFETY: `OperandSupport` is `#[repr(C)]`, `align == 1`, plain byte arrays.
unsafe impl WireStruct for OperandSupport {}

/// 112-byte (`0x70`) `G17P` render operand-support descriptor (`OperandSupport` + 12 B tail).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct OperandSupportG17PRender {
    pub(crate) base: OperandSupport,
    pub(crate) pad_64: [u8; 0x0c],
}

// SAFETY: `OperandSupportG17PRender` is `#[repr(C)]`, `align == 1`, plain byte arrays.
unsafe impl WireStruct for OperandSupportG17PRender {}

impl OperandSupportG17PRender {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        header: u32,
        operand_bank: u32,
        directory_va: u64,
        table_va: u64,
        auxiliary_va: u64,
        pages: u32,
        entry_buffers: u32,
    ) -> Self {
        // SAFETY: All fields are byte arrays (`align == 1`).
        let mut base: OperandSupport = unsafe { core::mem::zeroed() };
        base.header = header.to_le_bytes();
        base.active = operand_bank.to_le_bytes();
        base.resource_class = 2u32.to_le_bytes();
        base.directory = directory_va.to_le_bytes();
        base.capacity = 0x0004_0000u32.to_le_bytes();
        base.registered_pages = pages.to_le_bytes();
        base.available_pages = pages.to_le_bytes();
        base.table = table_va.to_le_bytes();
        base.page_scale = 4u32.to_le_bytes();
        base.entries = (entry_buffers * 8).to_le_bytes();
        base.auxiliary = auxiliary_va.to_le_bytes();
        base.kind = (OperandPoolKind::RenderBankedCompact as u32).to_le_bytes();
        Self {
            base,
            pad_64: [0; 0x0c],
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.wire_as_bytes()
    }
}

/// 32-byte (`0x20`) hardware operand dispatch bank table entry (`0..512`).
/// 64-byte (`0x40`) operand buffer table entry (`tagged_base_va` at `+0x00`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct OperandTableEntry {
    pub(crate) tagged_base: Le64,
    pub(crate) pad_08: [u8; 0x38],
}

// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le64` and byte array.
unsafe impl WireStruct for OperandTableEntry {}

impl OperandTableEntry {
    pub(crate) const fn new(tagged_base: u64) -> Self {
        Self {
            tagged_base: Le64::new(tagged_base),
            pad_08: [0; 0x38],
        }
    }
}

#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct OperandBankEntry {
    pub(crate) tagged_directory: Le64,
    pub(crate) reserved_08: Le32,
    pub(crate) page_limit_x2: Le32,
    pub(crate) page_limit: Le32,
    pub(crate) pad_14: [u8; 12],
}

// SAFETY: `OperandBankEntry` is `#[repr(C)]`, `align == 1`, `Le32`/`Le64`/byte arrays.
unsafe impl WireStruct for OperandBankEntry {}

impl OperandBankEntry {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) const fn new(tag_bit: u64, directory_va: u64, pages: u32) -> Self {
        Self {
            tagged_directory: Le64::new(tag_bit | (directory_va >> 7)),
            reserved_08: Le32::new(0),
            page_limit_x2: Le32::new(pages << 1),
            page_limit: Le32::new(pages),
            pad_14: [0; 12],
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        self.wire_as_bytes()
    }
}

/// 40-byte (`0x28`) per-render event control block (`event_control_va`).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct EventControl {
    pub(crate) counter: FwPtr<u32>,
    pub(crate) render_node: Le32,
    pub(crate) pool_a_reused: Le32,
    pub(crate) enable: Le32,
    pub(crate) pad_14: [u8; 0x14],
}

// SAFETY: `EventControl` is `#[repr(C)]`, `align == 1`, `FwPtr`/`Le32`/byte arrays.
unsafe impl WireStruct for EventControl {}

impl EventControl {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();
}

/// 104-byte (`0x68`) Parameter Buffer block-control block (`block_control_va`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct TvbBlockControl {
    pub(crate) blocks: Le32,
    pub(crate) blocks_mirror: Le32,
    pub(crate) pad_08: [u8; 0x58],
    pub(crate) enable: Le32,
    pub(crate) pad_64: [u8; 4],
}

// SAFETY: `TvbBlockControl` is `#[repr(C)]`, `align == 1`, `Le32`/byte arrays.
unsafe impl WireStruct for TvbBlockControl {}

impl TvbBlockControl {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) const fn new(blocks: u32) -> Self {
        Self {
            blocks: Le32::new(blocks),
            blocks_mirror: Le32::new(blocks),
            pad_08: [0; 0x58],
            enable: Le32::new(1),
            pad_64: [0; 4],
        }
    }
}

/// 256-byte (`0x100`) Pool A directory entry (`slot_ptr` + reserved padding).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct PoolADirectoryEntry {
    pub(crate) slot_ptr: FwPtr<u32>,
    pub(crate) pad_08: [u8; 0xf8],
}

// SAFETY: `PoolADirectoryEntry` is `#[repr(C)]`, `align == 1`, `FwPtr`/byte arrays.
unsafe impl WireStruct for PoolADirectoryEntry {}

impl PoolADirectoryEntry {
    pub(crate) const fn new(va: u64) -> Self {
        Self {
            slot_ptr: FwPtr::from_va(va),
            pad_08: [0; 0xf8],
        }
    }
}

/// Logical inputs for encoding a 16 KiB [`ParameterManager`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct ParameterBufferParams {
    /// Dynamic PB slot index in `regions[2]` (`0..MAX_PB_SLOTS`).
    pub(crate) slot: u32,
    /// Currently allocated TVB block count (`1..=max_blocks`).
    pub(crate) blocks: u32,
    pub(crate) page_list_va: u64,
    pub(crate) block_list_va: u64,
    pub(crate) block_control_va: u64,
    pub(crate) counter_va: u64,
}

/// Data-driven Parameter Buffer geometry derived from [`CompactTvbSpec`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct ParameterManagerGeometry {
    pub(crate) gpu_page_list_va: u64,
    pub(crate) gpu_auxiliary_va: u64,
    pub(crate) page_list_size: u32,
    pub(crate) max_blocks: u32,
    pub(crate) reserve_pages: u32,
    pub(crate) block_size: u32,
    pub(crate) pages_per_block: u32,
}

impl ParameterManagerGeometry {
    /// Construct [`ParameterManagerGeometry`] directly from a chip's [`CompactTvbSpec`].
    pub(crate) const fn from_spec(c: &CompactTvbSpec) -> Self {
        Self {
            gpu_page_list_va: c.gpu_page_list_va,
            gpu_auxiliary_va: c.gpu_aux_va,
            page_list_size: c.page_list_size as u32,
            max_blocks: c.max_blocks,
            reserve_pages: c.reserve_pages,
            block_size: c.block_size as u32,
            pages_per_block: c.pages_per_block,
        }
    }
}

/// 16 KiB (`0x4000`) Parameter Buffer / TVB manager record.
#[repr(C)]
pub(crate) struct ParameterManager {
    pub(crate) pad_0000: [u8; 0x0c],
    pub(crate) slot: [u8; 4],
    pub(crate) pad_0010: [u8; 0x10],
    pub(crate) page_list: [u8; 8],
    pub(crate) gpu_page_list_off: [u8; 4],
    pub(crate) entry_stride: [u8; 4],
    pub(crate) page_list_size: [u8; 4],
    pub(crate) pages: [u8; 4],
    pub(crate) max_blocks: [u8; 4],
    pub(crate) blocks: [u8; 4],
    pub(crate) pad_0040: [u8; 4],
    pub(crate) block_list: [u8; 8],
    pub(crate) block_control: [u8; 8],
    pub(crate) last_page: [u8; 4],
    pub(crate) block_size: [u8; 4],
    pub(crate) pad_005c: [u8; 8],
    pub(crate) counter: [u8; 8],
    pub(crate) pad_006c: [u8; 0x10],
    pub(crate) max_pages: [u8; 4],
    pub(crate) reserve_pages: [u8; 4],
    pub(crate) gpu_auxiliary_off: [u8; 4],
    pub(crate) gpu_auxiliary_hi: [u8; 4],
    pub(crate) pad_008c: [u8; 0x3f74],
}

// SAFETY: `ParameterManager` is `#[repr(C)]`, `align == 1`, plain byte arrays.
unsafe impl WireStruct for ParameterManager {}

impl ParameterManager {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    /// Encode a 16 KiB [`ParameterManager`] with explicit [`ParameterManagerGeometry`].
    pub(crate) fn encode_with_geometry(
        out: &mut [u8],
        p: &ParameterBufferParams,
        geom: &ParameterManagerGeometry,
    ) -> Result<(), WireError> {
        if out.len() != Self::SIZE {
            return Err(WireError::InvalidSize);
        }
        if (p.slot as usize) >= layout::MAX_PB_SLOTS
            || p.blocks == 0
            || p.blocks > geom.max_blocks
            || geom.gpu_page_list_va < TVB_CONTEXT_BASE
            || geom.gpu_auxiliary_va < TVB_CONTEXT_BASE
            || [
                p.page_list_va,
                p.block_list_va,
                p.block_control_va,
                p.counter_va,
            ]
            .contains(&0)
        {
            return Err(WireError::Invalid);
        }

        out.fill(0);
        // SAFETY: `out.len() == Self::SIZE`, `Self` is `#[repr(C)]` with `align == 1`
        // byte arrays only, and `out` is exclusive CPU staging.
        let raw = unsafe { &mut *out.as_mut_ptr().cast::<Self>() };

        let pages = p.blocks * geom.pages_per_block;
        let gpu_pl_off = u32::try_from(geom.gpu_page_list_va - TVB_CONTEXT_BASE)
            .map_err(|_| WireError::Invalid)?;
        let gpu_aux_off = u32::try_from(geom.gpu_auxiliary_va - TVB_CONTEXT_BASE)
            .map_err(|_| WireError::Invalid)?;

        raw.slot = p.slot.to_le_bytes();
        raw.page_list = p.page_list_va.to_le_bytes();
        raw.gpu_page_list_off = gpu_pl_off.to_le_bytes();
        raw.entry_stride = 0x10u32.to_le_bytes();
        raw.page_list_size = geom.page_list_size.to_le_bytes();
        raw.pages = pages.to_le_bytes();
        raw.max_blocks = geom.max_blocks.to_le_bytes();
        raw.blocks = p.blocks.to_le_bytes();
        raw.block_list = p.block_list_va.to_le_bytes();
        raw.block_control = p.block_control_va.to_le_bytes();
        raw.last_page = (pages - 1).to_le_bytes();
        raw.block_size = geom.block_size.to_le_bytes();
        raw.counter = p.counter_va.to_le_bytes();
        raw.max_pages = (geom.max_blocks * geom.pages_per_block).to_le_bytes();
        raw.reserve_pages = geom.reserve_pages.to_le_bytes();
        raw.gpu_auxiliary_off = gpu_aux_off.to_le_bytes();
        Ok(())
    }

    /// Write 64-bit upper-root (`G17G`) page-list and relative auxiliary VAs into
    /// a staged [`ParameterManager`] buffer using typed struct fields.
    pub(crate) fn set_upper_root_va(
        out: &mut [u8],
        gpu_page_list_va: u64,
        gpu_aux_off: u64,
    ) -> Result<(), WireError> {
        let raw = Self::wire_from_bytes_mut(out)?;
        raw.gpu_page_list_off = (gpu_page_list_va as u32).to_le_bytes();
        raw.entry_stride = ((gpu_page_list_va >> 32) as u32).to_le_bytes();
        raw.gpu_auxiliary_off = (gpu_aux_off as u32).to_le_bytes();
        raw.gpu_auxiliary_hi = ((gpu_aux_off >> 32) as u32).to_le_bytes();
        Ok(())
    }
}

/// 16-byte Parameter Buffer table descriptor written into `regions[2][slot]`.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct ParameterDescriptor {
    pub(crate) page_list_shifted: [u8; 4],
    pub(crate) page_count: [u8; 4],
    pub(crate) pad_08: [u8; 8],
}

impl ParameterDescriptor {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    /// Encode a 16-byte PB table entry for `(gpu_page_list_va, page_count)`,
    /// setting bit 31 of `page_count` when the page list lives in `ttb1`.
    pub(crate) fn new_with_upper(
        gpu_page_list_va: u64,
        page_count: u32,
        uses_upper_root: bool,
    ) -> Result<Self, WireError> {
        if !(TVB_CONTEXT_BASE..TVB_PAGE_LIST_VA_LIMIT).contains(&gpu_page_list_va)
            || (gpu_page_list_va & 0x7f) != 0
            || page_count == 0
            || page_count >= (1u32 << 22)
        {
            return Err(WireError::Invalid);
        }
        let count_word = if uses_upper_root {
            page_count | (1u32 << 31)
        } else {
            page_count
        };
        Ok(Self {
            page_list_shifted: (((gpu_page_list_va >> 4) as u32) & 0xffff_fff8).to_le_bytes(),
            page_count: count_word.to_le_bytes(),
            pad_08: [0; 8],
        })
    }

    pub(crate) fn as_bytes(&self) -> &[u8; 16] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { &*core::ptr::from_ref(self).cast::<[u8; 16]>() }
    }
}

/// 128-byte (`0x80`) per-in-flight render scene record (checked out from the
/// per-VM 79-slot Pool B scene table).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct SceneRecord {
    pub(crate) low_slot: [u8; 8],
    pub(crate) firmware_slot: [u8; 8],
    pub(crate) pad_10: [u8; 0x18],
    pub(crate) compact_scene: [u8; 8],
    pub(crate) pad_30: [u8; 0x10],
    pub(crate) control: [u8; 8],
    pub(crate) pad_48: [u8; 4],
    pub(crate) active: Le32,
    pub(crate) pad_50: [u8; 0x30],
}

// SAFETY: `SceneRecord` is `#[repr(C)]`, `align == 1`, `Le32`/byte arrays.
unsafe impl WireStruct for SceneRecord {}

impl Default for SceneRecord {
    fn default() -> Self {
        // SAFETY: All fields are byte arrays (`align == 1`).
        unsafe { core::mem::zeroed() }
    }
}

impl SceneRecord {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) fn new(
        low_slot_va: u64,
        firmware_slot_va: u64,
        compact_scene_va: u64,
        control: u64,
    ) -> Self {
        Self {
            low_slot: low_slot_va.to_le_bytes(),
            firmware_slot: firmware_slot_va.to_le_bytes(),
            compact_scene: compact_scene_va.to_le_bytes(),
            control: control.to_le_bytes(),
            ..Self::default()
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE) }
    }
}

/// Derived hardware tile/macrotile/scratch geometry for one 3D render pass.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct RenderGeometry {
    pub(crate) width_px: u32,
    pub(crate) height_px: u32,
    pub(crate) layers: u32,
    pub(crate) samples: u32,
    pub(crate) utile_width: u32,
    pub(crate) utile_height: u32,
    pub(crate) tiles_x: u64,
    pub(crate) tiles_y: u64,
    pub(crate) size1: u64,
    pub(crate) size2: u64,
    pub(crate) size3: u64,
    pub(crate) x_blocks: u64,
    pub(crate) y_blocks: u64,
    pub(crate) screen: u64,
    pub(crate) pixels: u64,
    pub(crate) macro_size: u64,
    pub(crate) utile_config: u64,
    pub(crate) tib_blocks: u64,
    pub(crate) tile_state_base: u64,
    pub(crate) tilemap_bytes: usize,
    pub(crate) heap_offset: usize,
    pub(crate) scratch_stride: usize,
    pub(crate) tpc_bytes: usize,
}

impl RenderGeometry {
    /// Derive [`RenderGeometry`] directly from a userspace `drm_asahi_cmd_render`.
    pub(crate) fn from_cmd(
        cmd: &kernel::uapi::drm_asahi_cmd_render,
        supports_4x_32x32: bool,
        block_bits: u32,
    ) -> Result<Self, WireError> {
        Self::compute(
            supports_4x_32x32,
            block_bits,
            cmd.width_px,
            cmd.height_px,
            cmd.layers,
            cmd.samples,
            cmd.utile_width_px,
            cmd.utile_height_px,
            cmd.sample_size_B,
        )
    }

    /// Validate UAPI framebuffer/tilebuffer parameters and derive all TA/FR
    /// hardware geometry registers and scratch/TPC sizes.
    #[expect(clippy::too_many_arguments)]
    pub(crate) fn compute(
        supports_4x_32x32: bool,
        block_bits: u32,
        width_px: u16,
        height_px: u16,
        layers: u16,
        samples: u8,
        utile_width_px: u8,
        utile_height_px: u8,
        sample_size_b: u8,
    ) -> Result<Self, WireError> {
        let w = u64::from(width_px);
        let h = u64::from(height_px);
        let l = u64::from(layers);
        let s = u64::from(samples);
        let uw = u64::from(utile_width_px);
        let uh = u64::from(utile_height_px);
        let sb = u64::from(sample_size_b);

        if !(1..=16384).contains(&w) || !(1..=16384).contains(&h) || !(1..=2048).contains(&l) {
            return Err(WireError::Invalid);
        }
        if !matches!((uw, uh), (32, 32) | (32, 16) | (16, 16)) {
            return Err(WireError::Invalid);
        }
        let sample_bits = match s {
            1 => 0u64,
            2 => 1u64,
            4 => 2u64,
            _ => return Err(WireError::Invalid),
        };
        if !supports_4x_32x32 && s == 4 && (uw, uh) == (32, 32) {
            return Err(WireError::Invalid);
        }
        let utile_bytes = sb * uw * uh * s;
        let tib_blocks = utile_bytes.div_ceil(2048).max(1);
        if tib_blocks > 128 {
            return Err(WireError::Invalid);
        }
        let utile_config = ((uw / 16) << 12) | ((uh / 16) << 14) | sample_bits;

        let tx = (w + 31) / 32;
        let ty = (h + 31) / 32;
        let ux = 32 / uw;
        let uy = 32 / uh;
        let mx = ((tx + 3) / 4 + 3) & !3;
        let my = ((ty + 3) / 4 + 3) & !3;

        let size1 = (5 * mx * my * ux * uy + 3) / 4;
        let size2 = mx * my;
        let size3 = 2 * mx * my * ux * uy;
        let x_blocks = (3 * mx) | ((2 * mx) << block_bits) | (mx << (2 * block_bits));
        let y_blocks = (3 * my) | ((2 * my) << block_bits) | (my << (2 * block_bits));
        let screen = ((ty - 1) << 12) | (tx - 1);
        let pixels = (w - 1) | ((h - 1) << 16);
        let macro_size = (my * uy) | ((mx * ux) << 16);

        let tile_state_base = 0x3_717fu64
            | ((tx - 1) << 44)
            | ((ty - 1) << 53)
            | 0x20_0000_0000
            | if l > 1 { 0x1_0000_0000 } else { 0 }
            | ((utile_config & 0xf000) << 28);

        let tilemap_bytes = usize::try_from(
            size1
                .checked_mul(64)
                .and_then(|v| v.checked_mul(l))
                .ok_or(WireError::Overflow)?,
        )
        .map_err(|_| WireError::Overflow)?;
        let heap_offset = (tilemap_bytes + 0xfff) & !0xfff;
        let scratch_stride = heap_offset.checked_add(0x200).ok_or(WireError::Overflow)?;
        let tpc_bytes = usize::try_from(
            size3
                .checked_mul(64)
                .and_then(|v| v.checked_mul(l))
                .ok_or(WireError::Overflow)?,
        )
        .map_err(|_| WireError::Overflow)?;

        Ok(Self {
            width_px: width_px as u32,
            height_px: height_px as u32,
            layers: layers as u32,
            samples: samples as u32,
            utile_width: utile_width_px as u32,
            utile_height: utile_height_px as u32,
            tiles_x: tx,
            tiles_y: ty,
            size1,
            size2,
            size3,
            x_blocks,
            y_blocks,
            screen,
            pixels,
            macro_size,
            utile_config,
            tib_blocks,
            tile_state_base,
            tilemap_bytes,
            heap_offset,
            scratch_stride,
            tpc_bytes,
        })
    }
}

/// Quantum/group Tile Image Block (TIB) register encoding (`G13`/`G14`/`G16`).
pub(crate) fn encode_tib_config_quantum(
    tib_blocks: u64,
    samples: u64,
    utile_width: u64,
    utile_height: u64,
) -> u64 {
    let blocks = tib_blocks & 0x3f;
    if samples <= 1 {
        return blocks;
    }
    let quantum = ((utile_width * utile_height * samples * samples + 2047) / 2048).max(1);
    let groups = ((tib_blocks * samples + 32 * quantum - 1) / (32 * quantum))
        .max(1)
        .next_power_of_two();
    ((quantum * groups) << 16) | blocks
}

/// Convert a compact low GPU VA inside `[TVB_CONTEXT_BASE, TVB_CONTEXT_LIMIT)`
/// into its 32-bit compact hardware offset (`va - 0x10_0000_0000`).
#[inline]
pub(crate) fn compact_offset(va: u64) -> Result<u64, WireError> {
    let off = va.checked_sub(TVB_CONTEXT_BASE).ok_or(WireError::Invalid)?;
    if off > u64::from(u32::MAX) {
        return Err(WireError::Invalid);
    }
    Ok(off)
}

/// Encode a register-array header word `((len * 12) << 16) | len`.
pub(crate) fn encode_register_array_count(
    program: &[RegisterWrite],
    byte_capacity: usize,
) -> Result<u32, WireError> {
    let n = program.len();
    if n == 0 || n > 128 || n * 12 > byte_capacity {
        return Err(WireError::Invalid);
    }
    Ok((((n as u32) * 12) << 16) | (n as u32))
}

/// Copy a slice of `(reg, val)` pairs into a descriptor's 12-byte-strided array.
pub(crate) fn encode_register_array(out: &mut [u8], program: &[RegisterWrite]) {
    for (slot, &(reg, val)) in out.chunks_exact_mut(12).zip(program) {
        slot[..4].copy_from_slice(&reg.to_le_bytes());
        slot[4..].copy_from_slice(&val.to_le_bytes());
    }
}

/// Inputs for building a Tiling (`TA`) primary register program.
#[derive(Copy, Clone, Debug)]
pub(crate) struct TilingProgramParams {
    pub(crate) geom: RenderGeometry,
    pub(crate) tilemap_va: u64,
    pub(crate) tpc_va: u64,
    pub(crate) heapmeta_va: u64,
    pub(crate) layermeta_va: u64,
    pub(crate) deflake_1_va: u64,
    pub(crate) deflake_2_va: u64,
    pub(crate) deflake_3_va: u64,
    pub(crate) vdm_ctrl_stream_va: u64,
    pub(crate) ppp_ctrl: u32,
    pub(crate) ppp_multisamplectl: u64,
    pub(crate) usc_exec_base: u64,
    pub(crate) helper_binary_va: u64,
    pub(crate) helper_data_va: u64,
    pub(crate) helper_config: u64,
    pub(crate) pb_slot: u32,
    pub(crate) cycle: u64,
    pub(crate) record_index: u64,
    pub(crate) ta_gate: u64,
    pub(crate) ta_lifecycle: u64,
    pub(crate) work_stamp: u64,
    pub(crate) completion_control: u64,
    pub(crate) ta_status_va: u64,
    pub(crate) tiling_control: u64,
    /// True when `DRM_ASAHI_RENDER_FEW_PRIMITIVES` (`0x15021 |= 1`) is set.
    pub(crate) few_primitives: bool,
    /// Optional cluster-1 secondary tilemap VA (2-cluster vertex clustering).
    pub(crate) tilemap_c1_va: u64,
    /// Optional 2-cluster tiling scratch buffer base VA (`0` when unused).
    pub(crate) cluster_buf_va: u64,
    /// Optional 2-cluster layered metadata VA (`0` when single-layer or single-cluster).
    pub(crate) cluster_layermeta_va: u64,
    /// Object payload region for `DRM_ASAHI_RENDER_NATIVE_MESH` renders.
    pub(crate) mesh_payload_va: Option<u64>,
}

/// Fixed-capacity Tiling (`TA`) register program (`87` regs on G16C; `73` on G17P; `73 + 9` on G17G).
pub(crate) struct TilingProgram {
    regs: [RegisterWrite; MAX_TILING_PROGRAM_REGS],
    len: usize,
    secondary: [RegisterWrite; MAX_TILING_SECONDARY_REGS],
    secondary_len: usize,
}

impl TilingProgram {
    #[inline]
    pub(crate) const fn from_parts(
        regs: [RegisterWrite; MAX_TILING_PROGRAM_REGS],
        len: usize,
        secondary: [RegisterWrite; MAX_TILING_SECONDARY_REGS],
        secondary_len: usize,
    ) -> Self {
        Self {
            regs,
            len,
            secondary,
            secondary_len,
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[RegisterWrite] {
        &self.regs[..self.len]
    }

    #[inline]
    pub(crate) fn secondary(&self) -> &[RegisterWrite] {
        &self.secondary[..self.secondary_len]
    }
}

/// Depth or stencil ZLS buffer parameters passed into FR and partial-render programs.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct ZlsBufferParams {
    pub(crate) base: u64,
    pub(crate) comp_base: u64,
    pub(crate) stride: u32,
    pub(crate) comp_stride: u32,
}

/// Inputs for building Fragment (`FR`) primary + partial-render register programs.
#[derive(Copy, Clone, Debug)]
pub(crate) struct FragmentProgramParams {
    pub(crate) geom: RenderGeometry,
    pub(crate) store_pipeline_bind: u64,
    pub(crate) store_pipeline: u64,
    pub(crate) load_pipeline_bind: u64,
    pub(crate) load_pipeline: u64,
    pub(crate) partial_store_pipeline_bind: u64,
    pub(crate) partial_store_pipeline: u64,
    pub(crate) partial_load_pipeline_bind: u64,
    pub(crate) partial_load_pipeline: u64,
    pub(crate) merge_upper_x: u32,
    pub(crate) merge_upper_y: u32,
    pub(crate) ppp_multisamplectl: u64,
    pub(crate) heapmeta_va: u64,
    pub(crate) layermeta_va: u64,
    pub(crate) tilemap_va: u64,
    pub(crate) aux_fb_va: u64,
    pub(crate) aux_fb_flags: u64,
    pub(crate) tile_config: u64,
    pub(crate) isp_scissor_base: u64,
    pub(crate) isp_dbias_base: u64,
    pub(crate) isp_oclqry_base: u64,
    pub(crate) isp_zls_pixels: u32,
    pub(crate) isp_bgobjdepth: u32,
    pub(crate) isp_bgobjvals: u32,
    pub(crate) zls_ctrl: u64,
    pub(crate) depth: ZlsBufferParams,
    pub(crate) stencil: ZlsBufferParams,
    pub(crate) usc_exec_base: u64,
    pub(crate) helper_binary_va: u64,
    pub(crate) helper_data_va: u64,
    pub(crate) helper_config: u64,
    pub(crate) pb_slot: u32,
    pub(crate) cycle: u64,
    pub(crate) fr_gate: u64,
    pub(crate) fr_lifecycle: u64,
    pub(crate) work_stamp: u64,
    pub(crate) completion_control: u64,
    pub(crate) fr_status_va: u64,
}

/// Fixed-capacity Fragment (`FR`) primary + partial-render register programs.
pub(crate) struct FragmentPrograms {
    primary: [RegisterWrite; MAX_FRAGMENT_PROGRAM_REGS],
    primary_len: usize,
    partial_store: [RegisterWrite; MAX_PARTIAL_STORE_REGS],
    partial_store_len: usize,
    partial_resume: [RegisterWrite; MAX_PARTIAL_RESUME_REGS],
    partial_resume_len: usize,
    partial_load: [RegisterWrite; MAX_PARTIAL_LOAD_REGS],
    partial_load_len: usize,
}

impl FragmentPrograms {
    #[expect(clippy::too_many_arguments)]
    #[inline]
    pub(crate) const fn from_parts(
        primary: [RegisterWrite; MAX_FRAGMENT_PROGRAM_REGS],
        primary_len: usize,
        partial_store: [RegisterWrite; MAX_PARTIAL_STORE_REGS],
        partial_store_len: usize,
        partial_resume: [RegisterWrite; MAX_PARTIAL_RESUME_REGS],
        partial_resume_len: usize,
        partial_load: [RegisterWrite; MAX_PARTIAL_LOAD_REGS],
        partial_load_len: usize,
    ) -> Self {
        Self {
            primary,
            primary_len,
            partial_store,
            partial_store_len,
            partial_resume,
            partial_resume_len,
            partial_load,
            partial_load_len,
        }
    }

    #[inline]
    pub(crate) fn primary(&self) -> &[RegisterWrite] {
        &self.primary[..self.primary_len]
    }

    #[inline]
    pub(crate) fn partial_store(&self) -> &[RegisterWrite] {
        &self.partial_store[..self.partial_store_len]
    }

    #[inline]
    pub(crate) fn partial_resume(&self) -> &[RegisterWrite] {
        &self.partial_resume[..self.partial_resume_len]
    }

    #[inline]
    pub(crate) fn partial_load(&self) -> &[RegisterWrite] {
        &self.partial_load[..self.partial_load_len]
    }
}

// ============================================================================
// Reusable hardware descriptor substructs (`#[repr(C)]`, `align == 1`)
// ============================================================================

/// `0x720`-byte embedded register-write array slot reused 5× across
/// [`TilingDescriptor`] (`primary`) and [`FragmentDescriptor`] (`primary`,
/// `partial_store`, `partial_resume`, `partial_load`).
#[repr(C)]
pub(crate) struct RegisterProgramSlot {
    pub(crate) entries: [u8; 0x700],
    pub(crate) address: [u8; 0x08],
    pub(crate) count: [u8; 0x04],
    pub(crate) pad_70c: [u8; 0x14],
}

impl RegisterProgramSlot {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    /// Populate this register program slot with `program` and its `ctx0` alias VA.
    pub(crate) fn encode(
        &mut self,
        program: &[RegisterWrite],
        entries_alias_va: u64,
        byte_capacity: usize,
    ) -> Result<(), WireError> {
        let count_word = encode_register_array_count(program, byte_capacity)?;
        encode_register_array(&mut self.entries[..byte_capacity], program);
        self.address = entries_alias_va.to_le_bytes();
        self.count = count_word.to_le_bytes();
        Ok(())
    }
}

/// `0x1c`-byte sampler heap & lifecycle-high header reused in both
/// [`TilingDescriptor`] (`+0x86e`) and [`FragmentDescriptor`] (`+0x2108`).
#[repr(C)]
pub(crate) struct RenderSamplerBlock {
    pub(crate) lifecycle_high: [u8; 0x08],
    pub(crate) sentinel: [u8; 0x04],
    pub(crate) array: [u8; 0x08],
    pub(crate) count: [u8; 0x04],
    pub(crate) limit: [u8; 0x04],
}

impl RenderSamplerBlock {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) fn encode(&mut self, lifecycle_high: u64, sampler_array: u64, sampler_count: u32) {
        self.lifecycle_high = lifecycle_high.to_le_bytes();
        self.sentinel = u32::MAX.to_le_bytes();
        self.array = sampler_array.to_le_bytes();
        self.count = sampler_count.to_le_bytes();
        self.limit = if sampler_count == 0 {
            0u32
        } else {
            sampler_count + 1
        }
        .to_le_bytes();
    }
}

/// `0x20`-byte internal + user hardware timestamp pointers reused in both
/// [`TilingDescriptor`] (`+0x8fe`) and [`FragmentDescriptor`] (`+0x2198`).
#[repr(C)]
pub(crate) struct RenderTimestampBlock {
    pub(crate) fw_start: [u8; 0x08],
    pub(crate) fw_end: [u8; 0x08],
    pub(crate) user_start: [u8; 0x08],
    pub(crate) user_end: [u8; 0x08],
}

impl RenderTimestampBlock {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) fn encode(&mut self, fw_start: u64, fw_end: u64, user_start: u64, user_end: u64) {
        self.fw_start = fw_start.to_le_bytes();
        self.fw_end = fw_end.to_le_bytes();
        self.user_start = user_start.to_le_bytes();
        self.user_end = user_end.to_le_bytes();
    }
}

/// `0x30`-byte Depth or Stencil ZLS attachment descriptor embedded inside
/// [`FragmentAttachments`].
#[repr(C)]
pub(crate) struct ZlsAttachment {
    pub(crate) buffer: [u8; 0x08],
    pub(crate) stride: [u8; 0x08],
    pub(crate) aux_stride: [u8; 0x08],
    pub(crate) buffer_repeat: [u8; 0x08],
    pub(crate) buffer_repeat2: [u8; 0x08],
    pub(crate) aux_buffer: [u8; 0x08],
}

impl ZlsAttachment {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) fn encode(&mut self, z: &ZlsBufferParams) {
        let base = z.base.to_le_bytes();
        self.buffer = base;
        self.stride = u64::from(z.stride).to_le_bytes();
        self.aux_stride = u64::from(z.comp_stride).to_le_bytes();
        self.buffer_repeat = base;
        self.buffer_repeat2 = base;
        self.aux_buffer = z.comp_base.to_le_bytes();
    }
}

// ============================================================================
// TilingDescriptor (`0x9c0` bytes) and its logical substructs
// ============================================================================

/// `0x60`-byte [`TilingDescriptor`] header (`0x000..0x060`).
#[repr(C)]
pub(crate) struct TilingHeader {
    pub(crate) opcode: [u8; 0x04],
    pub(crate) counter: [u8; 0x08],
    pub(crate) asid: [u8; 0x04],
    pub(crate) event_control: [u8; 0x08],
    pub(crate) pool_slot: [u8; 0x04],
    pub(crate) pad_001c: [u8; 0x04],
    pub(crate) manager: [u8; 0x08],
    pub(crate) scene: [u8; 0x08],
    pub(crate) empty_scene: [u8; 0x08],
    pub(crate) counts: [[u8; 2]; 3],
    pub(crate) pad_003e: [u8; 0x0a],
    pub(crate) work_index: [u8; 0x04],
    pub(crate) work_index_hi: [u8; 0x04],
    pub(crate) pad_0050: [u8; 0x10],
}

/// `0xee`-byte [`TilingDescriptor`] TPC / fragment-handoff / deflake metadata (`0x780..0x86e`).
#[repr(C)]
pub(crate) struct TilingMeta {
    pub(crate) tpc: [u8; 0x08],
    pub(crate) tpc_size: [u8; 0x08],
    pub(crate) pad_010: [u8; 0x0c],
    pub(crate) fragment_event: [u8; 0x04],
    pub(crate) fragment_stamp: [u8; 0x04],
    pub(crate) pad_024: [u8; 0x04],
    pub(crate) next_item: [u8; 0x04],
    pub(crate) pad_02c: [u8; 0x04],
    pub(crate) submission_tag: [u8; 0x04],
    pub(crate) pad_034: [u8; 0x22],
    pub(crate) deflake: [u8; 0x04],
    pub(crate) pad_05a: [u8; 0x85],
    pub(crate) g17g_flag: [u8; 0x01],
    pub(crate) pad_0e0: [u8; 0x0e],
}

/// `0x136`-byte [`TilingDescriptor`] stamps, timestamps, operand-support & tail (`0x88a..0x9c0`).
#[repr(C)]
pub(crate) struct TilingCompletionTail {
    pub(crate) pad_000: [u8; 0x08],
    pub(crate) request_growth: [u8; 0x01],
    pub(crate) pad_009: [u8; 0x07],
    pub(crate) vertex_store_flag: [u8; 0x01],
    pub(crate) pad_011: [u8; 0x0b],
    pub(crate) driver_stamp: [u8; 0x08],
    pub(crate) firmware_stamp: [u8; 0x08],
    pub(crate) stamp: [u8; 0x04],
    pub(crate) event_grid: [u8; 0x04],
    pub(crate) pad_034: [u8; 0x04],
    pub(crate) stage_flag: [u8; 0x04],
    pub(crate) next_work: [u8; 0x04],
    pub(crate) secondary_stamp: [u8; 0x04],
    pub(crate) uuid: [u8; 0x04],
    pub(crate) descriptor_ordinal: [u8; 0x04],
    pub(crate) queue_ordinal: [u8; 0x04],
    pub(crate) pad_050: [u8; 0x24],
    pub(crate) timestamps: RenderTimestampBlock,
    pub(crate) pad_094: [u8; 0x14],
    pub(crate) support_opcode: [u8; 0x01],
    pub(crate) pad_0a9: [u8; 0x01],
    pub(crate) support: [u8; 0x08],
    pub(crate) support_aux: [u8; 0x08],
    pub(crate) pad_0ba: [u8; 0x01],
    pub(crate) shared_tail: [u8; 0x08],
    pub(crate) tail_flags: [u8; 0x01],
    pub(crate) pad_0c4: [u8; 0x06],
    pub(crate) g17g_tail_flag: [u8; 0x01],
    pub(crate) pad_0cb: [u8; 0x6b],
}

/// `0x9c0`-byte Vertex / Tiling Accelerator (TA) descriptor (`WorkOpcode::RunTiling`).
#[repr(C)]
pub(crate) struct TilingDescriptor {
    pub(crate) header: TilingHeader,
    pub(crate) primary: RegisterProgramSlot,
    pub(crate) meta: TilingMeta,
    pub(crate) samplers: RenderSamplerBlock,
    pub(crate) tail: TilingCompletionTail,
}

/// Logical inputs for [`TilingDescriptor::encode_into`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct TilingDescriptorParams {
    pub(crate) counter: u64,
    pub(crate) asid: u32,
    pub(crate) event_control_va: u64,
    pub(crate) pb_slot: u32,
    pub(crate) manager_va: u64,
    pub(crate) scene_va: u64,
    pub(crate) empty_scene_va: u64,
    pub(crate) work_index: u32,
    pub(crate) descriptor_alias_va: u64,
    pub(crate) tpc_va: u64,
    pub(crate) tpc_size: u64,
    pub(crate) fragment_event_grid: u32,
    pub(crate) stamp: u32,
    pub(crate) item_milestone: u32,
    pub(crate) deflake_1_off: u32,
    pub(crate) ta_lifecycle: u64,
    pub(crate) sampler_array_va: u64,
    pub(crate) sampler_count: u32,
    pub(crate) request_growth: bool,
    pub(crate) vertex_store_flag: bool,
    pub(crate) driver_stamp_va: u64,
    pub(crate) firmware_stamp_va: u64,
    pub(crate) event_grid: u32,
    pub(crate) uuid: u32,
    pub(crate) ts_start_va: u64,
    pub(crate) ts_end_va: u64,
    pub(crate) user_ts_start_va: u64,
    pub(crate) user_ts_end_va: u64,
    pub(crate) support_va: u64,
    pub(crate) support_aux: u64,
    pub(crate) shared_tail_va: u64,
}

impl TilingDescriptor {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    /// Zero-initialize a caller-owned heap staging slice (`0x9c0` bytes) and
    /// stamp the fixed `WorkOpcode::RunTiling` header and sampler sentinel.
    pub(crate) fn init_in_place(out: &mut [u8]) -> Result<&mut Self, WireError> {
        if out.len() != Self::SIZE {
            return Err(WireError::InvalidSize);
        }
        out.fill(0);
        // SAFETY: `out.len() == Self::SIZE`, `align == 1`, all bytes initialized.
        let raw = unsafe { &mut *out.as_mut_ptr().cast::<Self>() };
        raw.header.opcode = (WorkOpcode::RunTiling as u32).to_le_bytes();
        raw.samplers.sentinel = u32::MAX.to_le_bytes();
        Ok(raw)
    }

    /// Encode all common `0x9c0`-byte [`TilingDescriptor`] fields into `out`
    /// and return a mutable handle for chip-specific tail/count finalization.
    pub(crate) fn encode_common<'a>(
        out: &'a mut [u8],
        p: &TilingDescriptorParams,
        program: &[RegisterWrite],
    ) -> Result<&'a mut Self, WireError> {
        let raw = Self::init_in_place(out)?;
        let n = u16::try_from(program.len()).map_err(|_| WireError::Invalid)?;
        if n < 3 {
            return Err(WireError::Invalid);
        }

        raw.header.counter = p.counter.to_le_bytes();
        raw.header.asid = p.asid.to_le_bytes();
        raw.header.event_control = p.event_control_va.to_le_bytes();
        raw.header.pool_slot = p.pb_slot.to_le_bytes();
        raw.header.manager = p.manager_va.to_le_bytes();
        raw.header.scene = p.scene_va.to_le_bytes();
        raw.header.empty_scene = p.empty_scene_va.to_le_bytes();
        raw.header.counts = [n - 2, n, n].map(u16::to_le_bytes);
        raw.header.work_index = p.work_index.to_le_bytes();

        raw.primary
            .encode(program, p.descriptor_alias_va + 0x60, 0x700)?;

        let next = p.item_milestone + 1;
        raw.meta.tpc = p.tpc_va.to_le_bytes();
        raw.meta.tpc_size = p.tpc_size.to_le_bytes();
        raw.meta.fragment_event = p.fragment_event_grid.to_le_bytes();
        raw.meta.fragment_stamp = p.stamp.to_le_bytes();
        raw.meta.next_item = next.to_le_bytes();
        raw.meta.submission_tag = (next & 0xff).wrapping_mul(0x101).to_le_bytes();
        raw.meta.deflake = p.deflake_1_off.to_le_bytes();

        raw.samplers
            .encode(p.ta_lifecycle >> 32, p.sampler_array_va, p.sampler_count);

        raw.tail.request_growth = [u8::from(p.request_growth)];
        raw.tail.vertex_store_flag = [u8::from(p.vertex_store_flag)];
        raw.tail.driver_stamp = p.driver_stamp_va.to_le_bytes();
        raw.tail.firmware_stamp = p.firmware_stamp_va.to_le_bytes();
        raw.tail.stamp = p.stamp.to_le_bytes();
        raw.tail.event_grid = p.event_grid.to_le_bytes();
        raw.tail.stage_flag = 0u32.to_le_bytes();
        raw.tail.next_work = next.to_le_bytes();
        raw.tail.secondary_stamp = (p.stamp & 0xffff).to_le_bytes();
        raw.tail.uuid = p.uuid.to_le_bytes();
        raw.tail.descriptor_ordinal = 0u32.to_le_bytes();
        raw.tail.queue_ordinal = p.item_milestone.to_le_bytes();
        raw.tail.timestamps.encode(
            p.ts_start_va,
            p.ts_end_va,
            p.user_ts_start_va,
            p.user_ts_end_va,
        );
        raw.tail.support = p.support_va.to_le_bytes();
        raw.tail.support_aux = p.support_aux.to_le_bytes();
        raw.tail.shared_tail = p.shared_tail_va.to_le_bytes();
        raw.tail.tail_flags = [1];
        Ok(raw)
    }
}

// ============================================================================
// FragmentDescriptor (`0x2240` bytes) and its logical substructs
// ============================================================================

/// `0xa0`-byte [`FragmentDescriptor`] header (`0x000..0x0a0`).
#[repr(C)]
pub(crate) struct FragmentHeader {
    pub(crate) opcode: [u8; 0x04],
    pub(crate) counter: [u8; 0x08],
    pub(crate) asid: [u8; 0x04],
    pub(crate) pad_0010: [u8; 0x10],
    pub(crate) event_control: [u8; 0x08],
    pub(crate) manager: [u8; 0x08],
    pub(crate) scene: [u8; 0x08],
    pub(crate) empty_scene: [u8; 0x08],
    pub(crate) tilemap: [u8; 0x08],
    pub(crate) multisample_control: [u8; 0x08],
    pub(crate) samples: [u8; 0x04],
    pub(crate) macro_size: [u8; 0x04],
    pub(crate) pad_0058: [u8; 0x10],
    pub(crate) merge_upper_x: [u8; 0x04],
    pub(crate) merge_upper_y: [u8; 0x04],
    pub(crate) pad_0070: [u8; 0x08],
    pub(crate) tiles: [u8; 0x08],
    pub(crate) counts: [[u8; 2]; 3],
    pub(crate) pad_0086: [u8; 0x02],
    pub(crate) primary_words: [u8; 0x02],
    pub(crate) pad_008a: [u8; 0x06],
    pub(crate) work_index: [u8; 0x04],
    pub(crate) pad_0094: [u8; 0x0c],
}

/// `0x3dc`-byte [`FragmentDescriptor`] ISP/ZLS/BG/EOT structural mirror (`0x1d20..0x20fc`).
#[repr(C)]
pub(crate) struct FragmentAttachments {
    pub(crate) depth_bias_array: [u8; 0x08],
    pub(crate) pad_008: [u8; 0x08],
    pub(crate) scissor_array: [u8; 0x08],
    pub(crate) pad_018: [u8; 0x08],
    pub(crate) occlusion_query_base: [u8; 0x08],
    pub(crate) pad_028: [u8; 0x130],
    pub(crate) load_pipeline_bind: [u8; 0x08],
    pub(crate) load_pipeline: [u8; 0x08],
    pub(crate) pad_168: [u8; 0x20],
    pub(crate) partial_load_pipeline_bind: [u8; 0x08],
    pub(crate) partial_load_pipeline: [u8; 0x08],
    pub(crate) depth_flags: [u8; 0x08],
    pub(crate) depth_control: [u8; 0x04],
    pub(crate) pad_1a4: [u8; 0x04],
    pub(crate) depth: ZlsAttachment,
    pub(crate) stencil: ZlsAttachment,
    pub(crate) pad_208: [u8; 0x10],
    pub(crate) tib_encoding: [u8; 0x08],
    pub(crate) aux_fb_flags: [u8; 0x08],
    pub(crate) width: [u8; 0x04],
    pub(crate) height: [u8; 0x04],
    pub(crate) aux_fb_page_count: [u8; 0x08],
    pub(crate) tile_config: [u8; 0x08],
    pub(crate) pad_240: [u8; 0x18],
    pub(crate) store_pipeline_bind: [u8; 0x04],
    pub(crate) store_pipeline: [u8; 0x08],
    pub(crate) pad_264: [u8; 0x14],
    pub(crate) partial_store_pipeline_bind: [u8; 0x04],
    pub(crate) partial_store_pipeline: [u8; 0x08],
    pub(crate) pad_284: [u8; 0x04],
    pub(crate) depth_clear_value_bits: [u8; 0x04],
    pub(crate) stencil_clear: [u8; 0x04],
    pub(crate) sample_size: [u8; 0x04],
    pub(crate) pad_294: [u8; 0x1c],
    pub(crate) depth_dimensions: [u8; 0x08],
    pub(crate) pad_2b8: [u8; 0x124],
}

/// `0x144`-byte [`FragmentDescriptor`] sampler, stamps, timestamps & tail (`0x20fc..0x2240`).
#[repr(C)]
pub(crate) struct FragmentCompletionTail {
    pub(crate) fragment_store_flag: [u8; 0x01],
    pub(crate) pad_001: [u8; 0x03],
    pub(crate) sync_grow: [u8; 0x01],
    pub(crate) pad_005: [u8; 0x07],
    pub(crate) samplers: RenderSamplerBlock,
    pub(crate) process_empty_tiles: [u8; 0x01],
    pub(crate) pad_029: [u8; 0x03],
    pub(crate) fragment_flags: [u8; 0x04],
    pub(crate) multisample: [u8; 0x04],
    pub(crate) pad_034: [u8; 0x10],
    pub(crate) driver_stamp: [u8; 0x08],
    pub(crate) firmware_stamp: [u8; 0x08],
    pub(crate) stamp: [u8; 0x04],
    pub(crate) event_grid: [u8; 0x04],
    pub(crate) pad_05c: [u8; 0x04],
    pub(crate) stage_flag: [u8; 0x04],
    pub(crate) next_work: [u8; 0x04],
    pub(crate) secondary_stamp: [u8; 0x04],
    pub(crate) uuid: [u8; 0x04],
    pub(crate) pad_070: [u8; 0x04],
    pub(crate) descriptor_ordinal: [u8; 0x04],
    pub(crate) pad_078: [u8; 0x24],
    pub(crate) timestamps: RenderTimestampBlock,
    pub(crate) pad_0bc: [u8; 0x14],
    pub(crate) support_opcode: [u8; 0x01],
    pub(crate) pad_0d1: [u8; 0x01],
    pub(crate) support: [u8; 0x08],
    pub(crate) support_enable: [u8; 0x01],
    pub(crate) pad_0db: [u8; 0x01],
    pub(crate) support_aux: [u8; 0x04],
    pub(crate) pad_0e0: [u8; 0x03],
    pub(crate) shared_tail: [u8; 0x08],
    pub(crate) tail_flags: [u8; 0x01],
    pub(crate) pad_0ec: [u8; 0x06],
    pub(crate) g17g_tail_flag: [u8; 0x01],
    pub(crate) pad_0f3: [u8; 0x19],
    pub(crate) enable_2208: [u8; 0x01],
    pub(crate) pad_10d: [u8; 0x03],
    pub(crate) enable_220c: [u8; 0x01],
    pub(crate) pad_111: [u8; 0x02],
    pub(crate) g17g_enable_220f: [u8; 0x01],
    pub(crate) pad_114: [u8; 0x03],
    pub(crate) g17g_enable_2213: [u8; 0x01],
    pub(crate) pad_118: [u8; 0x18],
    pub(crate) tail_aux: [u8; 0x04],
    pub(crate) pad_134: [u8; 0x10],
}

/// `0x2240`-byte Fragment / 3D Rasterizer descriptor (`WorkOpcode::RunFragment`).
#[repr(C)]
pub(crate) struct FragmentDescriptor {
    pub(crate) header: FragmentHeader,
    pub(crate) primary: RegisterProgramSlot,
    pub(crate) partial_store: RegisterProgramSlot,
    pub(crate) partial_resume: RegisterProgramSlot,
    pub(crate) partial_load: RegisterProgramSlot,
    pub(crate) attachments: FragmentAttachments,
    pub(crate) tail: FragmentCompletionTail,
}

/// Logical inputs for [`FragmentDescriptor::encode_into`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct FragmentDescriptorParams {
    pub(crate) prog: FragmentProgramParams,
    pub(crate) counter: u64,
    pub(crate) asid: u32,
    pub(crate) event_control_va: u64,
    pub(crate) manager_va: u64,
    pub(crate) scene_va: u64,
    pub(crate) empty_scene_va: u64,
    pub(crate) work_index: u32,
    pub(crate) descriptor_alias_va: u64,
    pub(crate) sample_size_b: u32,
    pub(crate) process_empty_tiles: bool,
    pub(crate) fragment_store_flag: bool,
    pub(crate) sampler_array_va: u64,
    pub(crate) sampler_count: u32,
    pub(crate) driver_stamp_va: u64,
    pub(crate) firmware_stamp_va: u64,
    pub(crate) stamp: u32,
    pub(crate) event_grid: u32,
    pub(crate) item_milestone: u32,
    pub(crate) uuid: u32,
    pub(crate) descriptor_ordinal: u32,
    pub(crate) ts_start_va: u64,
    pub(crate) ts_end_va: u64,
    pub(crate) user_ts_start_va: u64,
    pub(crate) user_ts_end_va: u64,
    pub(crate) support_va: u64,
    pub(crate) shared_tail_va: u64,
    pub(crate) is_first_opening: bool,
}

impl FragmentDescriptor {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    /// Zero-initialize a caller-owned heap staging slice (`0x2240` bytes) and
    /// stamp the fixed `WorkOpcode::RunFragment` header and sampler sentinel.
    pub(crate) fn init_in_place(out: &mut [u8]) -> Result<&mut Self, WireError> {
        if out.len() != Self::SIZE {
            return Err(WireError::InvalidSize);
        }
        out.fill(0);
        // SAFETY: `out.len() == Self::SIZE`, `align == 1`, all bytes initialized.
        let raw = unsafe { &mut *out.as_mut_ptr().cast::<Self>() };
        raw.header.opcode = (WorkOpcode::RunFragment as u32).to_le_bytes();
        raw.tail.samplers.sentinel = u32::MAX.to_le_bytes();
        Ok(raw)
    }

    /// Encode all common `0x2240`-byte [`FragmentDescriptor`] fields into `out`
    /// and return a mutable handle for chip-specific tail/count finalization.
    pub(crate) fn encode_common<'a>(
        out: &'a mut [u8],
        p: &FragmentDescriptorParams,
        progs: &FragmentPrograms,
        tib_encoding: u64,
        write_zls_mirrors: bool,
    ) -> Result<&'a mut Self, WireError> {
        let raw = Self::init_in_place(out)?;
        let fp = &p.prog;
        let g = &fp.geom;
        let n = u16::try_from(progs.primary().len()).map_err(|_| WireError::Invalid)?;
        if n < 5 {
            return Err(WireError::Invalid);
        }

        raw.header.counter = p.counter.to_le_bytes();
        raw.header.asid = p.asid.to_le_bytes();
        raw.header.event_control = p.event_control_va.to_le_bytes();
        raw.header.manager = p.manager_va.to_le_bytes();
        raw.header.scene = p.scene_va.to_le_bytes();
        raw.header.empty_scene = p.empty_scene_va.to_le_bytes();
        raw.header.tilemap = fp.tilemap_va.to_le_bytes();
        raw.header.multisample_control = fp.ppp_multisamplectl.to_le_bytes();
        raw.header.samples = g.samples.to_le_bytes();
        raw.header.macro_size = (g.macro_size as u32).to_le_bytes();
        raw.header.merge_upper_x = fp.merge_upper_x.to_le_bytes();
        raw.header.merge_upper_y = fp.merge_upper_y.to_le_bytes();
        raw.header.tiles = (g.tiles_x * g.tiles_y).to_le_bytes();
        raw.header.work_index = p.work_index.to_le_bytes();

        raw.primary
            .encode(progs.primary(), p.descriptor_alias_va + 0x00a0, 0x700)?;
        raw.partial_store
            .encode(progs.partial_store(), p.descriptor_alias_va + 0x07c0, 0x700)?;
        raw.partial_resume
            .encode(progs.partial_resume(), p.descriptor_alias_va + 0x0ee0, 0x700)?;
        raw.partial_load
            .encode(progs.partial_load(), p.descriptor_alias_va + 0x1600, 0x100)?;

        raw.attachments.depth_bias_array = fp.isp_dbias_base.to_le_bytes();
        raw.attachments.scissor_array = fp.isp_scissor_base.to_le_bytes();
        raw.attachments.occlusion_query_base = fp.isp_oclqry_base.to_le_bytes();
        raw.attachments.load_pipeline_bind = fp.load_pipeline_bind.to_le_bytes();
        raw.attachments.load_pipeline = fp.load_pipeline.to_le_bytes();
        raw.attachments.partial_load_pipeline_bind = fp.partial_load_pipeline_bind.to_le_bytes();
        raw.attachments.partial_load_pipeline = fp.partial_load_pipeline.to_le_bytes();
        raw.attachments.depth_control = 0x0404_0404u32.to_le_bytes();
        if write_zls_mirrors {
            raw.attachments.depth_flags = fp.zls_ctrl.to_le_bytes();
            raw.attachments.depth.encode(&fp.depth);
            raw.attachments.stencil.encode(&fp.stencil);
            raw.attachments.tib_encoding = tib_encoding.to_le_bytes();
            raw.attachments.depth_dimensions = u64::from(fp.isp_zls_pixels).to_le_bytes();
            raw.tail.multisample = u32::from(g.samples > 1).to_le_bytes();
        }
        raw.attachments.aux_fb_flags = fp.aux_fb_flags.to_le_bytes();
        raw.attachments.width = g.width_px.to_le_bytes();
        raw.attachments.height = g.height_px.to_le_bytes();
        raw.attachments.aux_fb_page_count = AUX_FB_PAGE_COUNT_DEFAULT.to_le_bytes();
        raw.attachments.tile_config = fp.tile_config.to_le_bytes();
        raw.attachments.store_pipeline_bind = (fp.store_pipeline_bind as u32).to_le_bytes();
        raw.attachments.store_pipeline = fp.store_pipeline.to_le_bytes();
        raw.attachments.partial_store_pipeline_bind =
            (fp.partial_store_pipeline_bind as u32).to_le_bytes();
        raw.attachments.partial_store_pipeline = fp.partial_store_pipeline.to_le_bytes();
        raw.attachments.depth_clear_value_bits = fp.isp_bgobjdepth.to_le_bytes();
        let stencil_clear = fp.isp_bgobjvals | 0x300;
        raw.attachments.stencil_clear = stencil_clear.to_le_bytes();
        let sample_size = if p.sample_size_b != 0 {
            p.sample_size_b
        } else {
            (g.tib_blocks * 2) as u32
        };
        raw.attachments.sample_size = sample_size.to_le_bytes();

        raw.tail.fragment_store_flag = [u8::from(p.fragment_store_flag)];
        raw.tail
            .samplers
            .encode(fp.fr_lifecycle >> 32, p.sampler_array_va, p.sampler_count);
        raw.tail.process_empty_tiles = [u8::from(p.process_empty_tiles)];
        raw.tail.driver_stamp = p.driver_stamp_va.to_le_bytes();
        raw.tail.firmware_stamp = p.firmware_stamp_va.to_le_bytes();
        raw.tail.stamp = p.stamp.to_le_bytes();
        raw.tail.event_grid = p.event_grid.to_le_bytes();
        raw.tail.next_work = (p.item_milestone + 1).to_le_bytes();
        raw.tail.secondary_stamp = (p.stamp & 0xffff).to_le_bytes();
        raw.tail.uuid = p.uuid.to_le_bytes();
        raw.tail.descriptor_ordinal = p.descriptor_ordinal.to_le_bytes();
        raw.tail.timestamps.encode(
            p.ts_start_va,
            p.ts_end_va,
            p.user_ts_start_va,
            p.user_ts_end_va,
        );
        raw.tail.support = p.support_va.to_le_bytes();
        raw.tail.support_enable = [1];
        raw.tail.shared_tail = p.shared_tail_va.to_le_bytes();
        raw.tail.tail_flags = [1];
        Ok(raw)
    }
}

// Compile-time wire-layout assertions guaranteeing substruct decomposition
// preserves every single firmware ABI offset to the byte.
const _: () = {
    assert!(OperandSupport::SIZE == 0x64);
    assert!(core::mem::align_of::<OperandSupport>() == 1);
    assert!(core::mem::offset_of!(OperandSupport, resource_class) == 0x10);
    assert!(core::mem::offset_of!(OperandSupport, directory) == 0x14);
    assert!(core::mem::offset_of!(OperandSupport, registered_pages) == 0x24);
    assert!(core::mem::offset_of!(OperandSupport, table) == 0x30);
    assert!(core::mem::offset_of!(OperandSupport, entries) == 0x48);
    assert!(core::mem::offset_of!(OperandSupport, auxiliary) == 0x4c);
    assert!(core::mem::offset_of!(OperandSupport, kind) == 0x60);

    assert!(ParameterManager::SIZE == uat::PAGE_SIZE);
    assert!(core::mem::align_of::<ParameterManager>() == 1);
    assert!(core::mem::offset_of!(ParameterManager, slot) == 0x0c);
    assert!(core::mem::offset_of!(ParameterManager, page_list) == 0x20);
    assert!(core::mem::offset_of!(ParameterManager, blocks) == 0x3c);
    assert!(core::mem::offset_of!(ParameterManager, block_list) == 0x44);
    assert!(core::mem::offset_of!(ParameterManager, block_control) == 0x4c);
    assert!(core::mem::offset_of!(ParameterManager, counter) == 0x64);
    assert!(core::mem::offset_of!(ParameterManager, gpu_auxiliary_off) == 0x84);

    assert!(ParameterDescriptor::SIZE == 0x10);
    assert!(SceneRecord::SIZE == 0x80);
    assert!(core::mem::offset_of!(SceneRecord, compact_scene) == 0x28);
    assert!(core::mem::offset_of!(SceneRecord, control) == 0x40);

    assert!(RegisterProgramSlot::SIZE == 0x720);
    assert!(RenderSamplerBlock::SIZE == 0x1c);
    assert!(RenderTimestampBlock::SIZE == 0x20);
    assert!(ZlsAttachment::SIZE == 0x30);

    assert!(TilingDescriptor::SIZE == 0x9c0);
    assert!(core::mem::align_of::<TilingDescriptor>() == 1);
    assert!(core::mem::offset_of!(TilingDescriptor, primary) == 0x0060);
    assert!(core::mem::offset_of!(TilingDescriptor, primary.address) == 0x0760);
    assert!(core::mem::offset_of!(TilingDescriptor, primary.count) == 0x0768);
    assert!(core::mem::offset_of!(TilingDescriptor, meta) == 0x0780);
    assert!(core::mem::offset_of!(TilingDescriptor, meta.tpc) == 0x0780);
    assert!(core::mem::offset_of!(TilingDescriptor, meta.deflake) == 0x07d6);
    assert!(core::mem::offset_of!(TilingDescriptor, samplers) == 0x086e);
    assert!(core::mem::offset_of!(TilingDescriptor, tail) == 0x088a);
    assert!(core::mem::offset_of!(TilingDescriptor, tail.driver_stamp) == 0x08a6);
    assert!(core::mem::offset_of!(TilingDescriptor, tail.timestamps) == 0x08fe);
    assert!(core::mem::offset_of!(TilingDescriptor, tail.support_opcode) == 0x0932);
    assert!(core::mem::offset_of!(TilingDescriptor, tail.shared_tail) == 0x0945);

    assert!(FragmentDescriptor::SIZE == 0x2240);
    assert!(core::mem::align_of::<FragmentDescriptor>() == 1);
    assert!(core::mem::offset_of!(FragmentDescriptor, header.asid) == 0x000c);
    assert!(core::mem::offset_of!(FragmentDescriptor, header.manager) == 0x0028);
    assert!(core::mem::offset_of!(FragmentDescriptor, primary) == 0x00a0);
    assert!(core::mem::offset_of!(FragmentDescriptor, partial_store) == 0x07c0);
    assert!(core::mem::offset_of!(FragmentDescriptor, partial_resume) == 0x0ee0);
    assert!(core::mem::offset_of!(FragmentDescriptor, partial_load) == 0x1600);
    assert!(core::mem::offset_of!(FragmentDescriptor, attachments) == 0x1d20);
    assert!(core::mem::offset_of!(FragmentDescriptor, attachments.depth) == 0x1ec8);
    assert!(core::mem::offset_of!(FragmentDescriptor, attachments.stencil) == 0x1ef8);
    assert!(core::mem::offset_of!(FragmentDescriptor, attachments.depth_dimensions) == 0x1fd0);
    assert!(core::mem::offset_of!(FragmentDescriptor, tail) == 0x20fc);
    assert!(core::mem::offset_of!(FragmentDescriptor, tail.samplers) == 0x2108);
    assert!(core::mem::offset_of!(FragmentDescriptor, tail.driver_stamp) == 0x2140);
    assert!(core::mem::offset_of!(FragmentDescriptor, tail.stamp) == 0x2150);
    assert!(core::mem::offset_of!(FragmentDescriptor, tail.event_grid) == 0x2154);
    assert!(core::mem::offset_of!(FragmentDescriptor, tail.timestamps) == 0x2198);
    assert!(core::mem::offset_of!(FragmentDescriptor, tail.support_opcode) == 0x21cc);
    assert!(core::mem::offset_of!(FragmentDescriptor, tail.enable_2208) == 0x2208);
    assert!(core::mem::offset_of!(FragmentDescriptor, tail.tail_aux) == 0x222c);
};

const _: () = {
    assert!(OperandBankEntry::SIZE == 0x20);
    assert!(core::mem::offset_of!(OperandBankEntry, page_limit_x2) == 0x0c);
    assert!(core::mem::offset_of!(OperandBankEntry, page_limit) == 0x10);
    assert!(OperandSupportG17PRender::SIZE == 0x70);
    assert!(core::mem::size_of::<OperandSupportDirectFList>() == 0x100);
    assert!(core::mem::offset_of!(OperandSupportDirectFList, slot_hi) == 0x00);
    assert!(core::mem::offset_of!(OperandSupportDirectFList, slot) == 0x08);
    assert!(core::mem::offset_of!(OperandSupportDirectFList, resource_class) == 0x10);
    assert!(core::mem::offset_of!(OperandSupportDirectFList, directory) == 0x14);
    assert!(core::mem::offset_of!(OperandSupportDirectFList, dir_capacity) == 0x1c);
    assert!(core::mem::offset_of!(OperandSupportDirectFList, registered_pages) == 0x24);
    assert!(core::mem::offset_of!(OperandSupportDirectFList, total_pages) == 0x2c);
    assert!(core::mem::offset_of!(OperandSupportDirectFList, table) == 0x30);
    assert!(core::mem::offset_of!(OperandSupportDirectFList, page_scale) == 0x40);
    assert!(core::mem::offset_of!(OperandSupportDirectFList, entries_bytes) == 0x48);
    assert!(core::mem::offset_of!(OperandSupportDirectFList, auxiliary) == 0x4c);
    assert!(EventControl::SIZE == 0x28);
    assert!(core::mem::offset_of!(EventControl, render_node) == 0x08);
    assert!(core::mem::offset_of!(EventControl, pool_a_reused) == 0x0c);
    assert!(core::mem::offset_of!(EventControl, enable) == 0x10);
    assert!(TvbBlockControl::SIZE == 0x68);
    assert!(core::mem::offset_of!(TvbBlockControl, enable) == 0x60);
    assert!(core::mem::offset_of!(SceneRecord, active) == 0x4c);
    assert!(core::mem::offset_of!(ParameterManager, gpu_page_list_off) == 0x28);
    assert!(core::mem::offset_of!(ParameterManager, entry_stride) == 0x2c);
    assert!(core::mem::offset_of!(ParameterManager, gpu_auxiliary_off) == 0x84);
    assert!(core::mem::offset_of!(ParameterManager, gpu_auxiliary_hi) == 0x88);
    assert!(core::mem::offset_of!(TilingHeader, work_index_hi) == 0x4c);
    assert!(core::mem::offset_of!(TilingDescriptor, meta) + core::mem::offset_of!(TilingMeta, g17g_flag) == 0x85f);
    assert!(core::mem::offset_of!(TilingDescriptor, tail) + core::mem::offset_of!(TilingCompletionTail, g17g_tail_flag) == 0x954);
    assert!(core::mem::offset_of!(FragmentDescriptor, tail) + core::mem::offset_of!(FragmentCompletionTail, g17g_tail_flag) == 0x21ee);
    assert!(core::mem::offset_of!(FragmentDescriptor, tail) + core::mem::offset_of!(FragmentCompletionTail, g17g_enable_220f) == 0x220f);
    assert!(core::mem::offset_of!(FragmentDescriptor, tail) + core::mem::offset_of!(FragmentCompletionTail, g17g_enable_2213) == 0x2213);
};
