// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Stateless work scheduling wire types (`WorkWrapper`, `WorkRecord`,
//! hardware register-locator encoding, and `ComputeScheduler`).
//!
//! Per-chip work-record encoding policies live in each chip module (`hw/`) and
//! are dispatched through [`crate::hw::ScheduledCodec`].

#![expect(dead_code)]

use crate::{
    fw::{
        proto::{
            layout,
            Stage,
            WorkOpcode, //
        },
        WireError, //
    },
    hw::regs::uat,
};

/// Default hardware watchdog timeout value encoded in `WorkRecord` (`4000`).
pub(crate) const WORK_RECORD_DEFAULT_TIMEOUT: u16 = 0x0fa0;
/// `WorkRecord` header valid flag (`bit 60`).
pub(crate) const WORK_RECORD_HEADER_VALID: u64 = 1u64 << 60;
/// `WorkRecord` ready flag written at `+0x144` (`bit 30`).
pub(crate) const WORK_RECORD_READY_FLAG: u32 = 0x4000_0000;
/// `WorkRecord` default hardware execution-unit mask at `+0x178` (54 bits).
pub(crate) const WORK_RECORD_DEFAULT_MASK: u64 = 0x003f_ffff_ffff_ffff;
/// `WorkRecord` default compute control word (`0x0804`).
pub(crate) const WORK_RECORD_CTRL_COMPUTE: u16 = 0x0804;
/// `WorkRecord` base control word for multi-queue compute dependencies (`0x0800`).
pub(crate) const WORK_RECORD_CTRL_COMPUTE_DEP_BASE: u16 = 0x0800;
/// Base tiling (`TA`) `WorkRecord` control word (`0x0c00 | pb_slot`).
pub(crate) const WORK_RECORD_CTRL_TILING_BASE: u16 = 0x0c00;
/// Base fragment (`FR`) `WorkRecord` control word (`0x1800 | pb_slot`).
pub(crate) const WORK_RECORD_CTRL_FRAGMENT_BASE: u16 = 0x1800;
/// `WorkRecord` default tiling (TA) control word (`0x0c04`).
pub(crate) const WORK_RECORD_CTRL_TILING: u16 = 0x0c04;
/// `WorkRecord` default fragment (FR) control word (`0x1804`).
pub(crate) const WORK_RECORD_CTRL_FRAGMENT: u16 = 0x1804;
/// `WorkRecord` default retire control value (`8` in direct mode, `2` in wrapped mode).
pub(crate) const WORK_RECORD_RETIRE_COMPUTE: u64 = 8;
/// `WorkRecord` retire control value for wrapped/SKSM compute (`2`).
pub(crate) const WORK_RECORD_RETIRE_WRAPPED: u64 = 2;
/// `ComputeScheduler` node-ID tag bit (`bit 25`).
pub(crate) const COMPUTE_SCHEDULER_NODE_TAG: u64 = 0x0200_0000;

/// Encode a 64-bit hardware register-array locator for `WorkRecord::arrays`
/// relative to the 64 GiB [`layout::FW_DESCRIPTOR_WINDOW_BASE`] arena.
///
/// Format: `(reg_count * 8) << 40 | (3 << 32) | (1 << 31) | ((va - window_base) >> 5)`.
/// The 31-bit `/ 32` offset gives exact 64 GiB reach for dynamic descriptors.
pub(crate) fn encode_register_locator(
    descriptor_va: u64,
    array_offset: u32,
    reg_count: u16,
) -> Result<u64, WireError> {
    let addr = descriptor_va
        .checked_add(u64::from(array_offset))
        .ok_or(WireError::Overflow)?;
    let delta = addr
        .checked_sub(layout::FW_DESCRIPTOR_WINDOW_BASE)
        .ok_or(WireError::Invalid)?;
    if (delta & 31) != 0 || (delta >> 5) >= (1u64 << 31) || !(1..128).contains(&reg_count) {
        return Err(WireError::Invalid);
    }
    Ok((u64::from(reg_count) * 8) << 40 | (3u64 << 32) | (1u64 << 31) | (delta >> 5))
}

/// Encode a 64-bit register-array locator from a low GPU VA (used on `G17P`
/// direct-mode `WorkRecord` slots where descriptors are addressed directly in
/// the `0x70_xxxx_xxxx`..`0x7f_xxxx_xxxx` low VA band).
///
/// Format: `((reg_count * 8) << 40) | ((desc_low_va + array_offset) >> 5)`.
/// For example, `34` primary registers yields `0x0001_1000_0000_0000 | (addr >> 5)`
/// and `4` secondary registers yields `0x0000_2000_0000_0000 | (addr >> 5)`.
pub(crate) fn encode_low_va_register_locator(
    desc_low_va: u64,
    array_offset: u32,
    reg_count: u16,
) -> Result<u64, WireError> {
    let addr = desc_low_va
        .checked_add(u64::from(array_offset))
        .ok_or(WireError::Overflow)?;
    if (addr & 31) != 0 || (addr >> 5) >= (1u64 << 40) || !(1..128).contains(&reg_count) {
        return Err(WireError::Invalid);
    }
    Ok(((u64::from(reg_count) * 8) << 40) | (addr >> 5))
}

/// 64-byte (`0x40`) wrapped-mode end-of-submission marker (`WorkOpcode::EndMarker` = `0x10`),
/// placed in the inner ring immediately after [`WorkWrapper`] on `G16S`/`G16C`.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct EndMarker {
    pub(crate) opcode: [u8; 4],
    pub(crate) grid_and_item_low: [u8; 4],
    pub(crate) item_high_and_tag: [u8; 8],
    pub(crate) pad_10: [u8; 0x30],
}

impl EndMarker {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    /// Encode a wrapped-mode [`EndMarker`] for `(event_grid, item_ordinal)`.
    pub(crate) fn new(event_grid: u16, item_ordinal: u32) -> Result<Self, WireError> {
        if usize::from(event_grid) >= layout::MAX_EVENT_GRIDS
            || item_ordinal >= layout::MAX_WORK_GENERATION
        {
            return Err(WireError::Invalid);
        }
        let next = item_ordinal + 1;
        let low = ((next & 0xffff) << 16) | u32::from(event_grid);
        let high = 0x00fe_0000_0000_0000u64 | u64::from(next >> 16);
        Ok(Self {
            opcode: (WorkOpcode::EndMarker as u32).to_le_bytes(),
            grid_and_item_low: low.to_le_bytes(),
            item_high_and_tag: high.to_le_bytes(),
            pad_10: [0; 0x30],
        })
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE) }
    }
}

/// Common parameters for encoding a [`WorkWrapper`] (`0xc0` bytes, opcode `0x0f`).
#[derive(Copy, Clone, Debug)]
pub(crate) struct WorkWrapperParams {
    pub(crate) scratch_low_va: u64,
    pub(crate) scratch_high_va: u64,
    pub(crate) support_va: u64,
    pub(crate) queue_control_va: u64,
    pub(crate) event_grid: u16,
    pub(crate) item_index: u16,
    pub(crate) ordinal: u16,
    pub(crate) asid: u16,
    pub(crate) support_id: u16,
    pub(crate) uuid: u16,
    pub(crate) scheduler_id: u16,
    pub(crate) scheduler_hint: u16,
    pub(crate) first_on_queue: bool,
    /// Firmware scheduling policy tags (`+0x52`, `+0x5e`, `+0x62`).
    pub(crate) sched_tag_52: u16,
    pub(crate) sched_tag_5e: u16,
    pub(crate) sched_tag_62: u16,
}

/// Additional render-stage parameters for [`WorkWrapper::for_render`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct RenderWrapperParams {
    pub(crate) common: WorkWrapperParams,
    pub(crate) stage: Stage,
    pub(crate) buffer_manager_va: u64,
    pub(crate) lifecycle_id: u16,
    pub(crate) namespace_id: u16,
    pub(crate) item_id: u32,
    pub(crate) item_control: u16,
}

/// Per-submission scheduling & context wrapper (`0xc0` bytes, opcode `0x0f`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct WorkWrapper {
    pub(crate) opcode: [u8; 4],
    pub(crate) pad_04: [u8; 4],
    pub(crate) scratch_low: [u8; 8],
    pub(crate) scratch_high: [u8; 8],
    pub(crate) event_grid: [u8; 2],
    pub(crate) first_on_queue: [u8; 2],
    pub(crate) pad_1c: [u8; 2],
    pub(crate) scheduler_id: [u8; 2],
    pub(crate) pad_20: [u8; 2],
    pub(crate) stage_kind: [u8; 2],
    pub(crate) pad_24: [u8; 2],
    pub(crate) render_control: [u8; 2],
    pub(crate) pad_28: [u8; 2],
    pub(crate) item: [u8; 4],
    pub(crate) item_shifted: [u8; 2],
    pub(crate) pad_30: [u8; 2],
    pub(crate) asid: [u8; 2],
    pub(crate) pad_34: [u8; 2],
    pub(crate) support: [u8; 8],
    pub(crate) ordinal: [u8; 2],
    pub(crate) pad_40: [u8; 6],
    pub(crate) scheduler_hint: [u8; 2],
    pub(crate) pad_48: [u8; 2],
    pub(crate) queue_control: [u8; 8],
    pub(crate) sched_tag_52: [u8; 2],
    pub(crate) pad_54: [u8; 2],
    pub(crate) support_id: [u8; 2],
    pub(crate) pad_58: [u8; 2],
    pub(crate) uuid: [u8; 2],
    pub(crate) pad_5c: [u8; 2],
    pub(crate) sched_tag_5e: [u8; 2],
    pub(crate) pad_60: [u8; 2],
    pub(crate) sched_tag_62: [u8; 2],
    pub(crate) pad_64: [u8; 2],
    pub(crate) version_flag: [u8; 2],
    pub(crate) pad_68: [u8; 6],
    pub(crate) buffer_manager: [u8; 8],
    pub(crate) lifecycle: [u8; 2],
    pub(crate) lifecycle_sentinel: [u8; 6],
    pub(crate) namespace: [u8; 2],
    pub(crate) namespace_sentinel: [u8; 2],
    pub(crate) next_event_grid: [u8; 2],
    pub(crate) next_grid_sentinel: [u8; 2],
    pub(crate) pad_86: [u8; 0x3a],
}

impl Default for WorkWrapper {
    fn default() -> Self {
        // SAFETY: Every field is a byte array (`align == 1`), so all-zero is valid.
        let mut raw: Self = unsafe { core::mem::zeroed() };
        raw.opcode = (WorkOpcode::WorkWrapper as u32).to_le_bytes();
        raw.stage_kind = (Stage::Compute as u16).to_le_bytes();
        raw.version_flag = 1u16.to_le_bytes();
        raw.lifecycle = [0xff; 2];
        raw.lifecycle_sentinel = [0xff; 6];
        raw.namespace = [0xff; 2];
        raw.namespace_sentinel = [0xff; 2];
        raw.next_event_grid = [0xff; 2];
        raw.next_grid_sentinel = [0xff; 2];
        raw
    }
}

impl WorkWrapper {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    /// Encode a compute [`WorkWrapper`] after validating ASID, grid, and VAs.
    pub(crate) fn for_compute(p: &WorkWrapperParams) -> Result<Self, WireError> {
        if !(uat::FIRST_USER_ASID..=uat::LAST_USER_ASID).contains(&p.asid)
            || usize::from(p.event_grid) >= layout::MAX_EVENT_GRIDS
            || [
                p.scratch_low_va,
                p.scratch_high_va,
                p.support_va,
                p.queue_control_va,
            ]
            .contains(&0)
        {
            return Err(WireError::Invalid);
        }
        Ok(Self {
            scratch_low: p.scratch_low_va.to_le_bytes(),
            scratch_high: p.scratch_high_va.to_le_bytes(),
            support: p.support_va.to_le_bytes(),
            queue_control: p.queue_control_va.to_le_bytes(),
            event_grid: p.event_grid.to_le_bytes(),
            item: u32::from(p.item_index).to_le_bytes(),
            item_shifted: p.item_index.wrapping_shl(8).to_le_bytes(),
            ordinal: p.ordinal.to_le_bytes(),
            asid: p.asid.to_le_bytes(),
            support_id: p.support_id.to_le_bytes(),
            uuid: p.uuid.to_le_bytes(),
            scheduler_id: p.scheduler_id.to_le_bytes(),
            scheduler_hint: p.scheduler_hint.to_le_bytes(),
            first_on_queue: u16::from(p.first_on_queue).to_le_bytes(),
            sched_tag_52: p.sched_tag_52.to_le_bytes(),
            sched_tag_5e: p.sched_tag_5e.to_le_bytes(),
            sched_tag_62: p.sched_tag_62.to_le_bytes(),
            ..Self::default()
        })
    }

    /// Encode a tiling (`Stage::Tiling`) or fragment (`Stage::Fragment`) [`WorkWrapper`].
    pub(crate) fn for_render(p: &RenderWrapperParams) -> Result<Self, WireError> {
        if matches!(p.stage, Stage::Compute) {
            return Err(WireError::Invalid);
        }
        let mut raw = Self::for_compute(&p.common)?;
        raw.stage_kind = (p.stage as u16).to_le_bytes();
        raw.render_control = 1u16.to_le_bytes();
        raw.item = p.item_id.to_le_bytes();
        raw.item_shifted = p.item_control.to_le_bytes();
        if matches!(p.stage, Stage::Tiling) {
            if usize::from(p.common.event_grid) + 1 >= layout::MAX_EVENT_GRIDS {
                return Err(WireError::Invalid);
            }
            raw.buffer_manager = p.buffer_manager_va.to_le_bytes();
            raw.lifecycle = p.lifecycle_id.to_le_bytes();
            raw.lifecycle_sentinel = [0; 6];
            raw.namespace = p.namespace_id.to_le_bytes();
            raw.namespace_sentinel = [0; 2];
            raw.next_event_grid = (p.common.event_grid + 1).to_le_bytes();
            raw.next_grid_sentinel = [0; 2];
        }
        Ok(raw)
    }

    /// Override the 32-bit work-record cursor (`+0x2a`) and clear `+0x2e`
    /// (`item_shifted`) for G17 wrapped-priority rings where cursors exceed 255.
    pub(crate) fn with_cursor(mut self, cursor: u32) -> Self {
        self.item = cursor.to_le_bytes();
        self.item_shifted = [0; 2];
        self
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE) }
    }
}

/// Hardware event-grid wait dependency `(grid, milestone)`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct GridDependency {
    pub(crate) grid: u8,
    pub(crate) milestone: u32,
}

impl GridDependency {
    /// Encode as the 64-bit `WorkRecord` wait entry: `(grid << 40) | milestone`.
    pub(crate) fn encode(self) -> Result<u64, WireError> {
        if usize::from(self.grid) >= layout::MAX_EVENT_GRIDS
            || self.milestone > layout::MAX_WORK_GENERATION
        {
            return Err(WireError::Invalid);
        }
        Ok((u64::from(self.grid) << 40) | u64::from(self.milestone))
    }
}

/// Parameters for encoding a compute [`WorkRecord`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct ComputeRecordParams {
    pub(crate) descriptor_va: u64,
    pub(crate) queue_va: u64,
    pub(crate) event_grid: u8,
    pub(crate) item_milestone: u32,
    pub(crate) primary_reg_count: u16,
    pub(crate) timeout: u16,
    pub(crate) ready: bool,
    pub(crate) control: u16,
    pub(crate) retire_control: u64,
    /// When `true`, encode register locators from a low GPU VA (`G17P` direct mode);
    /// when `false`, encode relative to `FW_DESCRIPTOR_WINDOW_BASE` (`G16C` wrapped mode).
    pub(crate) low_va_locators: bool,
}

impl Default for ComputeRecordParams {
    fn default() -> Self {
        Self {
            descriptor_va: 0,
            queue_va: 0,
            event_grid: 0,
            item_milestone: 0,
            primary_reg_count: 40,
            timeout: WORK_RECORD_DEFAULT_TIMEOUT,
            ready: true,
            control: WORK_RECORD_CTRL_COMPUTE,
            retire_control: WORK_RECORD_RETIRE_COMPUTE,
            low_va_locators: false,
        }
    }
}

/// Parameters for encoding a render (`Tiling` or `Fragment`) [`WorkRecord`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct RenderRecordParams<'a> {
    pub(crate) descriptor_va: u64,
    pub(crate) queue_va: u64,
    pub(crate) event_grid: u8,
    pub(crate) item_milestone: u32,
    pub(crate) stage: Stage,
    pub(crate) timeout: u16,
    pub(crate) ready: bool,
    /// `(offset_in_descriptor, register_count)` pairs (1..=4 arrays).
    pub(crate) register_arrays: &'a [(u32, u16)],
    pub(crate) extra_wait: Option<GridDependency>,
}

/// Unified parameters for ABI-dispatched scheduled compute [`WorkRecord`] encoding.
#[derive(Copy, Clone, Debug)]
pub(crate) struct ScheduledComputeRecordParams<'a> {
    pub(crate) descriptor_va: u64,
    pub(crate) desc_low_va: u64,
    pub(crate) queue_va: u64,
    pub(crate) event_grid: u8,
    pub(crate) receiver_slot: u8,
    pub(crate) operand_bank: u16,
    pub(crate) item_milestone: u32,
    pub(crate) primary_reg_count: u16,
    pub(crate) extra_deps: &'a [GridDependency],
}

/// 512-byte (`0x200`) hardware scheduling `WorkRecord` residing in the
/// per-queue 256-slot circular scratch array.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct WorkRecord {
    pub(crate) header: [u8; 8],
    pub(crate) render_meta: [u8; 8],
    pub(crate) descriptor: [u8; 8],
    pub(crate) queue: [u8; 8],
    pub(crate) dependency_header: [u8; 8],
    /// Up to [`layout::MAX_WORK_DEPS`] (`4`) hardware `(grid, milestone)` waits.
    pub(crate) waits: [[u8; 8]; layout::MAX_WORK_DEPS],
    pub(crate) dependency_tail: [u8; 0xe8],
    pub(crate) control_130: [u8; 8],
    pub(crate) retire_control: [u8; 8],
    pub(crate) pad_140: [u8; 4],
    pub(crate) ready: [u8; 4],
    pub(crate) pad_148: [u8; 8],
    /// Up to 4 hardware register-array locators.
    pub(crate) arrays: [[u8; 8]; 4],
    pub(crate) pad_170: [u8; 8],
    pub(crate) execution_mask: [u8; 8],
    pub(crate) word_180: [u8; 8],
    pub(crate) pad_188: [u8; 0x78],
}

impl Default for WorkRecord {
    fn default() -> Self {
        // SAFETY: Every field is a byte array (`align == 1`), so all-zero is valid.
        let mut raw: Self = unsafe { core::mem::zeroed() };
        raw.header = WORK_RECORD_HEADER_VALID.to_le_bytes();
        raw.dependency_header = ((u64::from(WORK_RECORD_DEFAULT_TIMEOUT) << 48)
            | (u64::from(WORK_RECORD_CTRL_COMPUTE) << 32)
            | 1)
        .to_le_bytes();
        raw.retire_control = WORK_RECORD_RETIRE_COMPUTE.to_le_bytes();
        raw.ready = WORK_RECORD_READY_FLAG.to_le_bytes();
        raw.execution_mask = WORK_RECORD_DEFAULT_MASK.to_le_bytes();
        raw
    }
}

impl WorkRecord {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    /// Encode a single-queue compute [`WorkRecord`] waiting on its own previous
    /// milestone `(p.event_grid, p.item_milestone)`.
    pub(crate) fn for_compute(p: &ComputeRecordParams) -> Result<Self, WireError> {
        let self_dep = GridDependency {
            grid: p.event_grid,
            milestone: p.item_milestone,
        };
        Self::for_compute_with_deps(p, p.control, &[self_dep])
    }

    /// Encode a compute [`WorkRecord`] with 1..=4 ordered cross-queue hardware
    /// dependencies (`deps` must include `(p.event_grid, p.item_milestone)` and
    /// be strictly sorted by ascending `grid`).
    pub(crate) fn for_compute_with_deps(
        p: &ComputeRecordParams,
        control: u16,
        deps: &[GridDependency],
    ) -> Result<Self, WireError> {
        if usize::from(p.event_grid) >= layout::MAX_EVENT_GRIDS
            || p.item_milestone >= layout::MAX_WORK_GENERATION
            || p.queue_va == 0
            || deps.is_empty()
            || deps.len() > layout::MAX_WORK_DEPS
        {
            return Err(WireError::Invalid);
        }

        let mut has_self = false;
        let mut waits = [[0u8; 8]; layout::MAX_WORK_DEPS];
        for (idx, dep) in deps.iter().enumerate() {
            if idx > 0 && deps[idx - 1].grid >= dep.grid {
                return Err(WireError::Invalid);
            }
            if dep.grid == p.event_grid && dep.milestone == p.item_milestone {
                has_self = true;
            }
            waits[idx] = dep.encode()?.to_le_bytes();
        }
        if !has_self {
            return Err(WireError::Invalid);
        }

        let locator = if p.low_va_locators {
            encode_low_va_register_locator
        } else {
            encode_register_locator
        };

        let mut arrays = [[0u8; 8]; 4];
        arrays[0] = locator(p.descriptor_va, 0x40, p.primary_reg_count)?.to_le_bytes();
        arrays[1] = locator(p.descriptor_va, 0x760, 4)?.to_le_bytes();

        let dep_mask = (1u64 << deps.len()) - 1;
        let next_milestone = u64::from(p.item_milestone) + 1;
        Ok(Self {
            header: (WORK_RECORD_HEADER_VALID
                | (u64::from(p.event_grid) << 42)
                | (next_milestone * 4))
                .to_le_bytes(),
            descriptor: p.descriptor_va.to_le_bytes(),
            queue: p.queue_va.to_le_bytes(),
            dependency_header: ((u64::from(p.timeout) << 48)
                | (u64::from(control) << 32)
                | dep_mask)
                .to_le_bytes(),
            waits,
            retire_control: p.retire_control.to_le_bytes(),
            ready: if p.ready {
                WORK_RECORD_READY_FLAG.to_le_bytes()
            } else {
                [0; 4]
            },
            arrays,
            ..Self::default()
        })
    }

    /// Encode a tiling (`Stage::Tiling`) or fragment (`Stage::Fragment`) [`WorkRecord`]
    /// with explicit `pb_slot` (`0..15`) and up to 4 deduplicated grid dependencies
    /// (with the receiver's own grid rotated to the final dependency slot).
    pub(crate) fn for_render_with_deps(
        p: &RenderRecordParams<'_>,
        pb_slot: u16,
        extra_deps: &[GridDependency],
    ) -> Result<Self, WireError> {
        let is_fragment = match p.stage {
            Stage::Tiling => false,
            Stage::Fragment => true,
            Stage::Compute => return Err(WireError::Invalid),
        };
        if usize::from(p.event_grid) >= layout::MAX_EVENT_GRIDS
            || p.item_milestone >= layout::MAX_WORK_GENERATION
            || p.queue_va == 0
            || (is_fragment && p.event_grid == 0)
            || p.register_arrays.is_empty()
            || p.register_arrays.len() > 4
            || pb_slot >= 0x400
        {
            return Err(WireError::Invalid);
        }

        let mut arrays = [[0u8; 8]; 4];
        for (i, &(off, count)) in p.register_arrays.iter().enumerate() {
            arrays[i] = encode_register_locator(p.descriptor_va, off, count)?.to_le_bytes();
        }

        let control = (if is_fragment {
            WORK_RECORD_CTRL_FRAGMENT_BASE
        } else {
            WORK_RECORD_CTRL_TILING_BASE
        }) | pb_slot;

        // Collect internal + external dependencies, deduplicating by grid (max milestone),
        // and place the receiver's own grid wait in the LAST slot as required by firmware.
        let own_grid = p.event_grid;
        let mut own_milestone = p.item_milestone;
        let mut others = [GridDependency {
            grid: 0,
            milestone: 0,
        }; layout::MAX_WORK_DEPS];
        let mut other_count = 0usize;

        let mut add_dep = |dep: GridDependency| -> Result<(), WireError> {
            if usize::from(dep.grid) >= layout::MAX_EVENT_GRIDS
                || dep.milestone >= layout::MAX_WORK_GENERATION
            {
                return Err(WireError::Invalid);
            }
            if dep.grid == own_grid {
                if dep.milestone > own_milestone {
                    own_milestone = dep.milestone;
                }
                return Ok(());
            }
            for slot in others[..other_count].iter_mut() {
                if slot.grid == dep.grid {
                    if dep.milestone > slot.milestone {
                        slot.milestone = dep.milestone;
                    }
                    return Ok(());
                }
            }
            if other_count + 1 >= layout::MAX_WORK_DEPS {
                return Err(WireError::Invalid);
            }
            others[other_count] = dep;
            other_count += 1;
            Ok(())
        };

        // Fragment always depends on its paired TA completion (`ta_grid = fr_grid - 1`, `milestone + 1`).
        if is_fragment {
            add_dep(GridDependency {
                grid: p.event_grid - 1,
                milestone: p.item_milestone + 1,
            })?;
        }
        if let Some(ext) = p.extra_wait {
            add_dep(ext)?;
        }
        for &dep in extra_deps {
            add_dep(dep)?;
        }

        let total_deps = other_count + 1;
        let dep_mask = (1u64 << total_deps) - 1;
        let mut waits = [[0u8; 8]; layout::MAX_WORK_DEPS];
        for i in 0..other_count {
            waits[i] = others[i].encode()?.to_le_bytes();
        }
        waits[other_count] = GridDependency {
            grid: own_grid,
            milestone: own_milestone,
        }
        .encode()?
        .to_le_bytes();

        Ok(Self {
            header: (WORK_RECORD_HEADER_VALID
                | (u64::from(p.event_grid) << 42)
                | ((u64::from(p.item_milestone) + 1) * 4))
                .to_le_bytes(),
            descriptor: p.descriptor_va.to_le_bytes(),
            queue: p.queue_va.to_le_bytes(),
            dependency_header: ((u64::from(p.timeout) << 48)
                | (u64::from(control) << 32)
                | dep_mask)
                .to_le_bytes(),
            waits,
            retire_control: [0; 8],
            ready: if p.ready {
                WORK_RECORD_READY_FLAG.to_le_bytes()
            } else {
                [0; 4]
            },
            arrays,
            ..Self::default()
        })
    }

    /// Encode a wrapped-mode (`G16S`/`G16C`) render [`WorkRecord`] with all
    /// deduplicated wait dependencies sorted by ascending `grid`.
    pub(crate) fn for_render_wrapped_with_deps(
        p: &RenderRecordParams<'_>,
        pb_slot: u16,
        extra_deps: &[GridDependency],
    ) -> Result<Self, WireError> {
        let mut rec = Self::for_render_with_deps(p, pb_slot, extra_deps)?;
        let dep_hdr = u64::from_le_bytes(rec.dependency_header);
        let dep_count = (dep_hdr as u32).count_ones() as usize;
        if dep_count > 1 && dep_count <= layout::MAX_WORK_DEPS {
            let mut entries = [0u64; layout::MAX_WORK_DEPS];
            for i in 0..dep_count {
                entries[i] = u64::from_le_bytes(rec.waits[i]);
            }
            for i in 1..dep_count {
                let key = entries[i];
                let key_grid = key >> 40;
                let mut j = i;
                while j > 0 && (entries[j - 1] >> 40) > key_grid {
                    entries[j] = entries[j - 1];
                    j -= 1;
                }
                entries[j] = key;
            }
            for i in 0..dep_count {
                rec.waits[i] = entries[i].to_le_bytes();
            }
        }
        Ok(rec)
    }

    /// Encode a tiling (`Stage::Tiling`) or fragment (`Stage::Fragment`) [`WorkRecord`]
    /// using the default PB slot `4`.
    pub(crate) fn for_render(p: &RenderRecordParams<'_>) -> Result<Self, WireError> {
        Self::for_render_with_deps(p, 4, &[])
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE) }
    }
}

/// 256-byte (`0x100`) compute scheduler control record linked from
/// `ComputeDescriptor::scheduler`.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct ComputeScheduler {
    pub(crate) slot_va: [u8; 8],
    pub(crate) work_id: [u8; 4],
    pub(crate) phase: [u8; 4],
    pub(crate) control: [u8; 4],
    pub(crate) pad_14: [u8; 0x10],
    pub(crate) active: [u8; 4],
    pub(crate) pad_28: [u8; 0x78],
    pub(crate) job_list: [u8; 8],
    pub(crate) node: [u8; 8],
    pub(crate) previous_node: [u8; 8],
    pub(crate) pad_b8: [u8; 8],
    pub(crate) completion_kind: [u8; 8],
    pub(crate) pad_c8: [u8; 0x38],
}

impl Default for ComputeScheduler {
    fn default() -> Self {
        // SAFETY: Every field is a byte array (`align == 1`).
        let mut raw: Self = unsafe { core::mem::zeroed() };
        raw.control = layout::COMPUTE_SCHEDULER_ENABLE.to_le_bytes();
        raw
    }
}

impl ComputeScheduler {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    /// Encode a minimal [`ComputeScheduler`] (`slot_va`, `work_id`, `control = 0x50`).
    pub(crate) fn minimal(slot_va: u64, work_id: u32) -> Self {
        Self {
            slot_va: slot_va.to_le_bytes(),
            work_id: work_id.to_le_bytes(),
            ..Self::default()
        }
    }

    /// Encode a direct-mode [`ComputeScheduler`] record with phase, job list,
    /// node linkage, and completion kind.
    pub(crate) fn direct(
        slot_va: u64,
        work_id: u32,
        phase: u32,
        job_list_va: u64,
        node_id: u64,
        completion_kind: u64,
    ) -> Self {
        let mut raw = Self {
            slot_va: slot_va.to_le_bytes(),
            work_id: work_id.to_le_bytes(),
            phase: phase.to_le_bytes(),
            active: u32::from(phase != 0).to_le_bytes(),
            job_list: job_list_va.to_le_bytes(),
            ..Self::default()
        };
        if node_id != 0 {
            raw.node = (COMPUTE_SCHEDULER_NODE_TAG | node_id).to_le_bytes();
            raw.previous_node = (COMPUTE_SCHEDULER_NODE_TAG | (node_id - 1)).to_le_bytes();
            raw.completion_kind = 1u64.to_le_bytes();
        }
        if completion_kind != 0 {
            raw.completion_kind = completion_kind.to_le_bytes();
        }
        raw
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE) }
    }
}

impl WorkRecord {
    /// Encode a wrapped-mode scheduled compute [`WorkRecord`] with ascending
    /// sorted dependencies and window-relative register locators.
    pub(crate) fn encode_wrapped_compute(
        p: &ScheduledComputeRecordParams<'_>,
    ) -> Result<Self, WireError> {
        let mut all_deps = [GridDependency {
            grid: 0,
            milestone: 0,
        }; layout::MAX_WORK_DEPS];
        all_deps[0] = GridDependency {
            grid: p.event_grid,
            milestone: p.item_milestone,
        };
        let mut count = 1usize;
        for &dep in p.extra_deps {
            if let Some(existing) = all_deps[..count].iter_mut().find(|d| d.grid == dep.grid) {
                if dep.milestone > existing.milestone {
                    existing.milestone = dep.milestone;
                }
            } else {
                if count >= layout::MAX_WORK_DEPS {
                    return Err(WireError::Invalid);
                }
                all_deps[count] = dep;
                count += 1;
            }
        }
        for i in 1..count {
            let key = all_deps[i];
            let mut j = i;
            while j > 0 && all_deps[j - 1].grid > key.grid {
                all_deps[j] = all_deps[j - 1];
                j -= 1;
            }
            all_deps[j] = key;
        }
        let control = WORK_RECORD_CTRL_COMPUTE_DEP_BASE | p.operand_bank;
        Self::for_compute_with_deps(
            &ComputeRecordParams {
                descriptor_va: p.descriptor_va,
                queue_va: p.queue_va,
                event_grid: p.event_grid,
                item_milestone: p.item_milestone,
                primary_reg_count: p.primary_reg_count,
                timeout: WORK_RECORD_DEFAULT_TIMEOUT,
                ready: true,
                control,
                retire_control: WORK_RECORD_RETIRE_WRAPPED,
                low_va_locators: false,
            },
            control,
            &all_deps[..count],
        )
    }

    /// Encode a direct-mode scheduled compute [`WorkRecord`] with low-VA
    /// register locators, configurable primary register count, retire control,
    /// and optional dependency-parity word (`+0x180`).
    pub(crate) fn encode_direct_compute(
        p: &ScheduledComputeRecordParams<'_>,
        primary_reg_count: u16,
        retire_control: u64,
        with_parity_word: bool,
    ) -> Result<Self, WireError> {
        if usize::from(p.event_grid) >= layout::MAX_EVENT_GRIDS
            || p.item_milestone >= layout::MAX_WORK_GENERATION
            || p.descriptor_va == 0
            || p.desc_low_va == 0
            || p.queue_va == 0
        {
            return Err(WireError::Invalid);
        }
        let mut arrays = [[0u8; 8]; 4];
        arrays[0] =
            encode_low_va_register_locator(p.desc_low_va, 0x40, primary_reg_count)?.to_le_bytes();
        arrays[1] = encode_low_va_register_locator(p.desc_low_va, 0x760, 4)?.to_le_bytes();

        let mut own_milestone = p.item_milestone;
        let mut others = [GridDependency {
            grid: 0,
            milestone: 0,
        }; layout::MAX_WORK_DEPS];
        let mut other_count = 0usize;
        for &dep in p.extra_deps {
            if usize::from(dep.grid) >= layout::MAX_EVENT_GRIDS
                || dep.milestone > layout::MAX_WORK_GENERATION
            {
                return Err(WireError::Invalid);
            }
            if dep.grid == p.event_grid {
                if dep.milestone > own_milestone {
                    own_milestone = dep.milestone;
                }
                continue;
            }
            let mut found = false;
            for slot in others[..other_count].iter_mut() {
                if slot.grid == dep.grid {
                    if dep.milestone > slot.milestone {
                        slot.milestone = dep.milestone;
                    }
                    found = true;
                    break;
                }
            }
            if !found {
                if other_count + 1 >= layout::MAX_WORK_DEPS {
                    return Err(WireError::Invalid);
                }
                others[other_count] = dep;
                other_count += 1;
            }
        }

        let total_deps = other_count + 1;
        let dep_mask = (1u64 << total_deps) - 1;
        let dep_header =
            0xffff_0800_0000_0000u64 | (u64::from(p.receiver_slot) << 32) | dep_mask;
        let mut waits = [[0u8; 8]; layout::MAX_WORK_DEPS];
        for i in 0..other_count {
            waits[i] = others[i].encode()?.to_le_bytes();
        }
        waits[other_count] = GridDependency {
            grid: p.event_grid,
            milestone: own_milestone,
        }
        .encode()?
        .to_le_bytes();

        let word_180 = if with_parity_word {
            (1u64 << (2 * total_deps)) / 3
        } else {
            0
        };
        let next_milestone = u64::from(p.item_milestone) + 1;
        Ok(Self {
            header: (WORK_RECORD_HEADER_VALID
                | (u64::from(p.event_grid) << 42)
                | (next_milestone * 4))
                .to_le_bytes(),
            descriptor: p.descriptor_va.to_le_bytes(),
            queue: p.queue_va.to_le_bytes(),
            dependency_header: dep_header.to_le_bytes(),
            waits,
            retire_control: retire_control.to_le_bytes(),
            ready: [0; 4],
            arrays,
            word_180: word_180.to_le_bytes(),
            ..Self::default()
        })
    }
}

// Compile-time layout assertions.
const _: () = {
    assert!(WorkWrapper::SIZE == 0xc0);
    assert!(core::mem::align_of::<WorkWrapper>() == 1);
    assert!(core::mem::offset_of!(WorkWrapper, opcode) == 0x00);
    assert!(core::mem::offset_of!(WorkWrapper, scratch_low) == 0x08);
    assert!(core::mem::offset_of!(WorkWrapper, scratch_high) == 0x10);
    assert!(core::mem::offset_of!(WorkWrapper, event_grid) == 0x18);
    assert!(core::mem::offset_of!(WorkWrapper, stage_kind) == 0x22);
    assert!(core::mem::offset_of!(WorkWrapper, item) == 0x2a);
    assert!(core::mem::offset_of!(WorkWrapper, asid) == 0x32);
    assert!(core::mem::offset_of!(WorkWrapper, support) == 0x36);
    assert!(core::mem::offset_of!(WorkWrapper, queue_control) == 0x4a);
    assert!(core::mem::offset_of!(WorkWrapper, buffer_manager) == 0x6e);
    assert!(core::mem::offset_of!(WorkWrapper, next_event_grid) == 0x82);

    assert!(WorkRecord::SIZE == layout::WORK_RECORD_SIZE);
    assert!(core::mem::align_of::<WorkRecord>() == 1);
    assert!(core::mem::offset_of!(WorkRecord, header) == 0x00);
    assert!(core::mem::offset_of!(WorkRecord, descriptor) == 0x10);
    assert!(core::mem::offset_of!(WorkRecord, queue) == 0x18);
    assert!(core::mem::offset_of!(WorkRecord, dependency_header) == 0x20);
    assert!(core::mem::offset_of!(WorkRecord, waits) == 0x28);
    assert!(core::mem::offset_of!(WorkRecord, control_130) == 0x130);
    assert!(core::mem::offset_of!(WorkRecord, retire_control) == 0x138);
    assert!(core::mem::offset_of!(WorkRecord, ready) == 0x144);
    assert!(core::mem::offset_of!(WorkRecord, arrays) == 0x150);
    assert!(core::mem::offset_of!(WorkRecord, execution_mask) == 0x178);

    assert!(ComputeScheduler::SIZE == 0x100);
    assert!(core::mem::align_of::<ComputeScheduler>() == 1);
    assert!(core::mem::offset_of!(ComputeScheduler, slot_va) == 0x00);
    assert!(core::mem::offset_of!(ComputeScheduler, control) == 0x10);
    assert!(core::mem::offset_of!(ComputeScheduler, active) == 0x24);
    assert!(core::mem::offset_of!(ComputeScheduler, job_list) == 0xa0);
    assert!(core::mem::offset_of!(ComputeScheduler, completion_kind) == 0xc0);
};

// SAFETY: `WorkRecord` is `#[repr(C)]`, `align == 1`, plain byte arrays.
unsafe impl crate::fw::WireStruct for WorkRecord {}

impl WorkRecord {
    /// Merge updated fields from `next` into an already-retired `WorkRecord`
    /// slot on 256-slot circular wrap reuse, preserving firmware-owned runtime
    /// words without raw byte-slice indexing.
    pub(crate) fn merge_wrapped_from(
        &mut self,
        next: &Self,
        is_direct: bool,
        is_compute: bool,
        is_fragment: bool,
    ) {
        self.header = next.header;
        self.descriptor = next.descriptor;
        self.queue = next.queue;
        self.dependency_header = next.dependency_header;
        self.arrays[0] = next.arrays[0];
        self.execution_mask = next.execution_mask;

        if is_direct {
            self.waits[0] = next.waits[0];
            if is_compute {
                self.arrays[1] = next.arrays[1];
                self.word_180 = next.word_180;
            } else if is_fragment {
                self.render_meta = next.render_meta;
                self.waits[1] = next.waits[1];
                self.arrays[1] = next.arrays[1];
                self.arrays[2] = next.arrays[2];
                self.arrays[3] = next.arrays[3];
            }
        } else {
            self.control_130 = next.control_130;
            self.retire_control = next.retire_control;
            self.ready = next.ready;
            if is_compute {
                self.waits[0] = next.waits[0];
                self.arrays[1] = next.arrays[1];
            } else if is_fragment {
                self.render_meta = next.render_meta;
                self.arrays[1] = next.arrays[1];
                self.arrays[2] = next.arrays[2];
                self.arrays[3] = next.arrays[3];
            }
        }

        let dep_mask = u32::from_le_bytes([
            next.dependency_header[0],
            next.dependency_header[1],
            next.dependency_header[2],
            next.dependency_header[3],
        ]);
        let dep_slots = if dep_mask == 0 {
            0usize
        } else {
            (32 - dep_mask.leading_zeros()) as usize
        };
        let n = dep_slots.min(layout::MAX_WORK_DEPS);
        self.waits[..n].copy_from_slice(&next.waits[..n]);
    }
}
