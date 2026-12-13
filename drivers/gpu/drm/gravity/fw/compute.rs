// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Shared compute wire types (`ComputeDescriptor`, `ComputeProgram`,
//! `RegisterWrite`) and chip-agnostic validation / descriptor encoding
//! building blocks.
//!
//! Per-chip register sequences and descriptor field quirks live in each chip's
//! own module (`hw/g16c.rs`, `hw/g17p.rs`, `hw/g17g.rs`) and are dispatched
//! through [`crate::hw::ScheduledCodec`].

use crate::{
    fw::{
        proto::{
            layout,
            WorkOpcode, //
        },
        WireError, //
    },
    hw::{
        regs::{
            gpu_reg,
            uat, //
        },
        BootProfile, //
    },
};

/// Single `(gpu_register_id, value)` pair encoded in a descriptor register array.
pub(crate) type RegisterWrite = (u32, u64);

/// Offset of the primary compute register array inside [`ComputeDescriptor`].
pub(crate) const COMPUTE_PRIMARY_ARRAY_OFFSET: u64 = 0x0040;
/// Offset of the secondary (4-entry operand mirror) register array inside [`ComputeDescriptor`].
pub(crate) const COMPUTE_SECONDARY_ARRAY_OFFSET: u64 = 0x0760;

/// Initial `CDM_CONTROL` word programmed at the start of a compute register list.
pub(crate) const CDM_CONTROL_START: u64 = 0x0000_0001_5402_4201;
/// Final `CDM_CONTROL` word programmed at the end of a compute register list.
pub(crate) const CDM_CONTROL_COMMIT: u64 = 0x0000_0001_5402_4209;
/// Default `CDM_SCHED_CONFIG` word.
pub(crate) const CDM_SCHED_CONFIG_DEFAULT: u64 = 0x10c0_8860;
/// Default `COMPUTE_CACHE_CONFIG` word.
pub(crate) const COMPUTE_CACHE_CONFIG_DEFAULT: u64 = 0x1c;
/// Default `CDM_THREADGROUP_CTRL` word.
pub(crate) const CDM_THREADGROUP_CTRL_DEFAULT: u64 = 0x8;
/// Default `CDM_PREEMPT_WATERMARK` word.
pub(crate) const CDM_PREEMPT_WATERMARK_DEFAULT: u64 = 0x00ff_0000;
/// Default `COMPUTE_DISPATCH_FLAGS` value (`0x2_0000_0001`).
pub(crate) const COMPUTE_DISPATCH_FLAGS_DEFAULT: u64 = 0x0002_0000_0001;
/// Default `COMPUTE_PIPELINE_MODE` initial (`0x132_0040_0020`) and commit (`0x60_0040_0020`) values.
pub(crate) const COMPUTE_PIPELINE_MODE_INITIAL: u64 = 0x0132_0040_0020;
pub(crate) const COMPUTE_PIPELINE_MODE_COMMIT: u64 = 0x0060_0040_0020;
/// Default `ComputeDescriptor::support_opcode` written at `+0xfb0` (`0x1a`).
pub(crate) const COMPUTE_SUPPORT_OPCODE: u16 = 0x1a;
/// Encoded 4-register count word for the secondary register array (`((4 * 12) << 16) | 4`).
pub(crate) const SECONDARY_REG_COUNT_WORD: u32 = ((4 * 12) << 16) | 4;

/// Logical inputs for building a compute hardware register program.
#[derive(Copy, Clone, Debug)]
pub(crate) struct ComputeProgramParams {
    pub(crate) save_area_va: u64,
    pub(crate) cdm_stream_va: u64,
    pub(crate) dispatch_identity: u64,
    pub(crate) asid: u32,
    pub(crate) work_ordinal: u32,
    pub(crate) robustness_buf_va: u64,
    pub(crate) operand_state_va: u64,
    pub(crate) usc_exec_base: Option<u64>,
    pub(crate) helper_binary_va: u64,
    pub(crate) helper_data_va: u64,
    pub(crate) helper_config: u64,
    pub(crate) execution_gate: u64,
    pub(crate) pipeline_mode: u64,
    /// Enable the neural-accelerator (matrix) unit for this command's dispatches.
    pub(crate) neural_unit: bool,
    /// Optional Apple10 (G17G) hardware ray-tracing unit configuration.
    pub(crate) rt: Option<ComputeRtParams>,
}

/// Per-dispatch hardware ray-tracing configuration for Apple10 (`G17G`).
#[derive(Copy, Clone, Debug)]
pub(crate) struct ComputeRtParams {
    pub(crate) table_base: u64,
    pub(crate) table_lib_base: u64,
    pub(crate) default_stub: u64,
    pub(crate) table_prefix_ctrl: u32,
    pub(crate) table_lib_ctrl: u32,
    pub(crate) default_attr: u32,
    pub(crate) ray_record_param: u32,
    pub(crate) rt_mem_bytes: u32,
    pub(crate) rt_mem_pages_ctrl: u32,
    pub(crate) rt_slots_param: u32,
    pub(crate) rt_mem_ctrl: u32,
}

/// `DRM_ASAHI_COMPUTE_NEURAL`: the command's shaders use the matrix (MMA) instructions.
pub(crate) const COMPUTE_FLAG_NEURAL: u32 = 1 << 0;
/// `DRM_ASAHI_COMPUTE_RT`: the command's shaders use the hardware ray-tracing unit.
pub(crate) const COMPUTE_FLAG_RT: u32 = 1 << 1;

/// Maximum entries in a [`ComputeProgram`] (`36`/`40` on G16/G17P, up to `48` on G17G).
pub(crate) const MAX_COMPUTE_PROGRAM_REGS: usize = 48;

/// Fixed-capacity compute register program (`36`, `40`, or `44` entries).
#[derive(Copy, Clone)]
pub(crate) struct ComputeProgram {
    registers: [RegisterWrite; MAX_COMPUTE_PROGRAM_REGS],
    count: usize,
}

impl ComputeProgram {
    /// Construct a validated [`ComputeProgram`] from pre-built register writes.
    #[inline]
    pub(crate) const fn from_parts(
        registers: [RegisterWrite; MAX_COMPUTE_PROGRAM_REGS],
        count: usize,
    ) -> Self {
        Self { registers, count }
    }

    /// Valid register slice (`36`, `40`, or `44` entries).
    #[inline]
    pub(crate) fn as_slice(&self) -> &[RegisterWrite] {
        &self.registers[..self.count]
    }
}

/// Validate [`ComputeProgramParams`] and derive the chip-profiled save-aux VAs,
/// operand-state registers, and hardware context/work tag.
pub(crate) fn validate_compute_params(
    profile: &BootProfile,
    p: &ComputeProgramParams,
    require_usc_base: bool,
) -> Result<([u64; 4], [u64; 6], u64), WireError> {
    if p.usc_exec_base
        .is_some_and(|base| base != layout::USC_EXEC_BASE)
    {
        return Err(WireError::UnsupportedExecBase);
    }
    if require_usc_base && p.usc_exec_base.is_none() {
        return Err(WireError::UnsupportedExecBase);
    }
    if !(u32::from(uat::FIRST_USER_ASID)..=u32::from(uat::LAST_USER_ASID)).contains(&p.asid)
        || p.work_ordinal > 255
        || p.cdm_stream_va == 0
        || (p.cdm_stream_va & 3) != 0
        || p.save_area_va == 0
        || (p.save_area_va & 0x3fff) != 0
        || p.robustness_buf_va == 0
        || (p.robustness_buf_va & 0x3f) != 0
        || p.operand_state_va == 0
        || (p.operand_state_va & 0x3fff) != 0
        || (p.helper_binary_va & 3) != 0
        || (p.helper_data_va & 3) != 0
    {
        return Err(WireError::Invalid);
    }

    let mut save_aux = [0u64; 4];
    for (dst, &off) in save_aux.iter_mut().zip(&profile.cdm_save_aux_offsets) {
        *dst = p.save_area_va.checked_add(off).ok_or(WireError::Overflow)?;
    }
    let mut op = [0u64; 6];
    for (dst, &off) in op.iter_mut().zip(&profile.operand_state_offsets) {
        *dst = p
            .operand_state_va
            .checked_add(off)
            .ok_or(WireError::Overflow)?;
    }
    let ctx_tag = (u64::from(p.asid) << 8) | u64::from(p.work_ordinal);
    Ok((save_aux, op, ctx_tag))
}

/// Build the standard 36- or 40-register compute program shared by `G16S`/`G16C`
/// and `G17P`.
pub(crate) fn build_standard_compute_program(
    profile: &BootProfile,
    p: &ComputeProgramParams,
    require_usc_base: bool,
) -> Result<ComputeProgram, WireError> {
    let (save_aux, op, ctx_tag) = validate_compute_params(profile, p, require_usc_base)?;
    let mut registers = [(0u32, 0u64); MAX_COMPUTE_PROGRAM_REGS];
    let base: [RegisterWrite; 40] = [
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
        (
            gpu_reg::CDM_PREEMPT_WATERMARK,
            CDM_PREEMPT_WATERMARK_DEFAULT,
        ),
        (gpu_reg::COMPUTE_PIPELINE_MODE, p.pipeline_mode),
        (
            gpu_reg::COMPUTE_DISPATCH_FLAGS,
            COMPUTE_DISPATCH_FLAGS_DEFAULT,
        ),
        (gpu_reg::DISPATCH_IDENTITY_CDM, p.dispatch_identity),
        (gpu_reg::DISPATCH_IDENTITY_USC, p.dispatch_identity),
        (gpu_reg::DISPATCH_IDENTITY_SCHED, p.dispatch_identity),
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
        (gpu_reg::CDM_CONTROL, CDM_CONTROL_COMMIT),
        (gpu_reg::COMPUTE_PIPELINE_MODE, COMPUTE_PIPELINE_MODE_COMMIT),
    ];
    registers[..40].copy_from_slice(&base);

    let count = if !require_usc_base && p.usc_exec_base.is_none() {
        registers.copy_within(10..40, 6);
        registers[36..].fill((0, 0));
        36
    } else {
        40
    };
    Ok(ComputeProgram::from_parts(registers, count))
}

/// Logical inputs for encoding a 4 KiB [`ComputeDescriptor`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct ComputeDescriptorParams {
    pub(crate) save_area_va: u64,
    pub(crate) cdm_stream_va: u64,
    pub(crate) dispatch_identity: u64,
    pub(crate) sequence: u64,
    pub(crate) asid: u32,
    pub(crate) scheduler_va: u64,
    pub(crate) descriptor_alias_va: u64,
    pub(crate) cdm_terminator_va: u64,
    pub(crate) sampler_array_va: u64,
    pub(crate) sampler_count: u32,
    pub(crate) dispatch_addrs: [u64; 2],
    pub(crate) event_grid: u32,
    pub(crate) queue_submission: u32,
    pub(crate) queue_ordinal: u32,
    pub(crate) submission_index: u32,
    pub(crate) work_ordinal: u32,
    pub(crate) status_vas: [u64; 2],
    pub(crate) timestamp_vas: [u64; 2],
    pub(crate) support_va: u64,
    pub(crate) support_control: u32,
    pub(crate) support_flags: u32,
    pub(crate) support_kind: u16,
    pub(crate) support_phase: u8,
    pub(crate) zero_page_va: u64,
}

/// 4 KiB (`0x1000`) `WorkOpcode::RunCompute` descriptor wire layout.
///
/// Every field is an initialized byte array (`align == 1`), so casting a
/// caller-owned 4 KiB heap staging slice to `&mut Self` is sound and avoids
/// placing 4 KiB on the kernel stack.
#[repr(C)]
pub(crate) struct ComputeDescriptor {
    pub(crate) opcode: [u8; 4],
    pub(crate) sequence: [u8; 8],
    pub(crate) asid: [u8; 4],
    pub(crate) scheduler: [u8; 8],
    pub(crate) counts: [[u8; 2]; 4],
    pub(crate) pad_0020: [u8; 0x20],
    pub(crate) primary: [[u8; 12]; 128],
    pub(crate) pad_0640: [u8; 0x100],
    pub(crate) primary_address: [u8; 8],
    pub(crate) primary_count: [u8; 4],
    pub(crate) pad_074c: [u8; 0x14],
    pub(crate) secondary: [[u8; 12]; 128],
    pub(crate) pad_0d60: [u8; 0x100],
    pub(crate) secondary_address: [u8; 8],
    pub(crate) secondary_count: [u8; 4],
    pub(crate) pad_0e6c: [u8; 0x6c],
    pub(crate) save_area: [u8; 8],
    pub(crate) terminator: [u8; 8],
    pub(crate) pad_0ee8: [u8; 0x20],
    pub(crate) control: [u8; 8],
    pub(crate) pad_0f10: [u8; 0x10],
    pub(crate) identity_high: [u8; 4],
    pub(crate) pad_0f24: [u8; 4],
    pub(crate) sentinel: [u8; 4],
    pub(crate) sampler_array: [u8; 8],
    pub(crate) sampler_count: [u8; 4],
    pub(crate) sampler_limit: [u8; 4],
    pub(crate) pad_0f3c: [u8; 4],
    pub(crate) dispatch: [[u8; 8]; 2],
    pub(crate) queue_submission: [u8; 4],
    pub(crate) event_grid: [u8; 4],
    pub(crate) queue_ordinal: [u8; 4],
    pub(crate) pad_0f5c: [u8; 4],
    pub(crate) submission_index: [u8; 4],
    pub(crate) pad_0f64: [u8; 4],
    pub(crate) identity_low: [u8; 8],
    pub(crate) ordinal: [u8; 4],
    pub(crate) ordinal_hi: [u8; 4],
    pub(crate) pad_0f78: [u8; 4],
    pub(crate) status: [[u8; 8]; 2],
    pub(crate) timestamps: [[u8; 8]; 2],
    pub(crate) pad_0f9c: [u8; 0x14],
    pub(crate) support_opcode: [u8; 2],
    pub(crate) support: [u8; 8],
    pub(crate) support_control: [u8; 4],
    pub(crate) support_flags: [u8; 4],
    pub(crate) pad_0fc2: [u8; 2],
    pub(crate) support_g17g_flag: [u8; 1],
    pub(crate) support_kind: [u8; 2],
    pub(crate) pad_0fc7: [u8; 1],
    pub(crate) ordinal_overlap: [u8; 3],
    pub(crate) zero_page: [u8; 8],
    pub(crate) support_phase: [u8; 1],
    pub(crate) pad_0fd4: [u8; 6],
    pub(crate) support_g17g_tail: [u8; 1],
    pub(crate) pad_0fdb: [u8; 0x25],
}

fn find_reg(registers: &[RegisterWrite], reg_num: u32, reverse: bool) -> Result<u64, WireError> {
    if reverse {
        registers
            .iter()
            .rev()
            .find(|&&(n, _)| n == reg_num)
            .map(|&(_, v)| v)
            .ok_or(WireError::MissingRegister)
    } else {
        registers
            .iter()
            .find(|&&(n, _)| n == reg_num)
            .map(|&(_, v)| v)
            .ok_or(WireError::MissingRegister)
    }
}

impl ComputeDescriptor {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    /// Validate parameters, zero-fill `out`, and populate every field common to
    /// all scheduled compute descriptors. Chip-specific codecs in `hw/` finish
    /// the generation-specific counts and tail fields on the returned handle.
    pub(crate) fn encode_common<'a>(
        out: &'a mut [u8],
        p: &ComputeDescriptorParams,
        registers: &[RegisterWrite],
        require_nonzero_queue_sub: bool,
        reverse_lookup: bool,
        header_from_regs: bool,
    ) -> Result<&'a mut Self, WireError> {
        if ![Self::SIZE, uat::PAGE_SIZE].contains(&out.len()) {
            return Err(WireError::InvalidSize);
        }
        if registers.len() < 2
            || registers.len() > 128
            || p.submission_index == 0
            || p.queue_submission > 0x00ff_ffff
            || (require_nonzero_queue_sub && p.queue_submission == 0)
            || p.sampler_count == u32::MAX
            || (p.sampler_array_va == 0) != (p.sampler_count == 0)
            || (p.sampler_array_va & 7) != 0
            || !(u32::from(uat::FIRST_USER_ASID)..=u32::from(uat::LAST_USER_ASID)).contains(&p.asid)
            || p.scheduler_va == 0
            || p.descriptor_alias_va == 0
            || (p.descriptor_alias_va & 7) != 0
            || (p.event_grid as usize) >= layout::MAX_EVENT_GRIDS
        {
            return Err(WireError::Invalid);
        }

        let secondary: [RegisterWrite; 4] = [
            (
                gpu_reg::OPERAND_RING_0,
                find_reg(registers, gpu_reg::OPERAND_RING_2, reverse_lookup)?,
            ),
            (
                gpu_reg::OPERAND_RING_1,
                find_reg(registers, gpu_reg::OPERAND_RING_3, reverse_lookup)?,
            ),
            (
                gpu_reg::OPERAND_RING_2,
                find_reg(registers, gpu_reg::OPERAND_RING_0, reverse_lookup)?,
            ),
            (
                gpu_reg::OPERAND_RING_3,
                find_reg(registers, gpu_reg::OPERAND_RING_1, reverse_lookup)?,
            ),
        ];

        let (save_area, cdm, identity, control) = if header_from_regs {
            (
                find_reg(registers, gpu_reg::CDM_SAVE_AREA_BASE, reverse_lookup)?,
                find_reg(registers, gpu_reg::CDM_CTRL_STREAM_BASE, reverse_lookup)?,
                find_reg(registers, gpu_reg::DISPATCH_IDENTITY_CDM, reverse_lookup)?,
                find_reg(registers, gpu_reg::CDM_CONTROL, reverse_lookup)?,
            )
        } else {
            (
                p.save_area_va,
                p.cdm_stream_va,
                p.dispatch_identity,
                CDM_CONTROL_START,
            )
        };

        if p.cdm_terminator_va < cdm || cdm == 0 || ((cdm | p.cdm_terminator_va) & 3) != 0 {
            return Err(WireError::Invalid);
        }

        let primary_addr = p
            .descriptor_alias_va
            .checked_add(COMPUTE_PRIMARY_ARRAY_OFFSET)
            .ok_or(WireError::Overflow)?;
        let secondary_addr = p
            .descriptor_alias_va
            .checked_add(COMPUTE_SECONDARY_ARRAY_OFFSET)
            .ok_or(WireError::Overflow)?;

        out.fill(0);
        // SAFETY: `out.len() >= Self::SIZE`, `Self` is `#[repr(C)]` with
        // exclusively byte-array fields (`align == 1`), all bytes are zeroed
        // above, and the mutable borrow is exclusive to this CPU staging buffer.
        let raw = unsafe { &mut *out.as_mut_ptr().cast::<Self>() };

        raw.opcode = (WorkOpcode::RunCompute as u32).to_le_bytes();
        raw.sequence = p.sequence.to_le_bytes();
        raw.asid = p.asid.to_le_bytes();
        raw.scheduler = p.scheduler_va.to_le_bytes();

        for (slot, &(reg, val)) in raw.primary.iter_mut().zip(registers) {
            slot[..4].copy_from_slice(&reg.to_le_bytes());
            slot[4..].copy_from_slice(&val.to_le_bytes());
        }
        for (slot, (reg, val)) in raw.secondary.iter_mut().zip(secondary) {
            slot[..4].copy_from_slice(&reg.to_le_bytes());
            slot[4..].copy_from_slice(&val.to_le_bytes());
        }

        let reg_len = registers.len() as u32;
        raw.primary_address = primary_addr.to_le_bytes();
        raw.primary_count = (((reg_len * 12) << 16) | reg_len).to_le_bytes();
        raw.secondary_address = secondary_addr.to_le_bytes();
        raw.secondary_count = SECONDARY_REG_COUNT_WORD.to_le_bytes();

        raw.save_area = save_area.to_le_bytes();
        raw.terminator = p.cdm_terminator_va.to_le_bytes();
        raw.control = control.to_le_bytes();
        raw.identity_high = ((identity >> 32) as u32).to_le_bytes();
        raw.sentinel = u32::MAX.to_le_bytes();
        raw.sampler_array = p.sampler_array_va.to_le_bytes();
        raw.sampler_count = p.sampler_count.to_le_bytes();
        raw.sampler_limit = if p.sampler_count == 0 {
            0u32
        } else {
            p.sampler_count + 1
        }
        .to_le_bytes();
        raw.dispatch = p.dispatch_addrs.map(u64::to_le_bytes);
        raw.queue_submission = (p.queue_submission << 8).to_le_bytes();
        raw.event_grid = p.event_grid.to_le_bytes();
        raw.queue_ordinal = p.queue_ordinal.to_le_bytes();
        raw.submission_index = p.submission_index.to_le_bytes();
        raw.identity_low = (identity & 0xffff_ffff).to_le_bytes();
        raw.ordinal = p.work_ordinal.to_le_bytes();
        raw.status = p.status_vas.map(u64::to_le_bytes);
        raw.timestamps = p.timestamp_vas.map(u64::to_le_bytes);
        raw.support_opcode = COMPUTE_SUPPORT_OPCODE.to_le_bytes();
        raw.support = p.support_va.to_le_bytes();
        raw.support_control = p.support_control.to_le_bytes();
        raw.support_flags = p.support_flags.to_le_bytes();
        raw.support_kind = p.support_kind.to_le_bytes();
        raw.ordinal_overlap = [0; 3];
        raw.zero_page = p.zero_page_va.to_le_bytes();
        raw.support_phase = [p.support_phase];
        Ok(raw)
    }
}

// Compile-time layout assertions.
const _: () = {
    assert!(ComputeDescriptor::SIZE == 0x1000);
    assert!(core::mem::align_of::<ComputeDescriptor>() == 1);
    assert!(core::mem::offset_of!(ComputeDescriptor, opcode) == 0x0000);
    assert!(core::mem::offset_of!(ComputeDescriptor, sequence) == 0x0004);
    assert!(core::mem::offset_of!(ComputeDescriptor, asid) == 0x000c);
    assert!(core::mem::offset_of!(ComputeDescriptor, scheduler) == 0x0010);
    assert!(core::mem::offset_of!(ComputeDescriptor, counts) == 0x0018);
    assert!(core::mem::offset_of!(ComputeDescriptor, primary) == 0x0040);
    assert!(core::mem::offset_of!(ComputeDescriptor, primary_address) == 0x0740);
    assert!(core::mem::offset_of!(ComputeDescriptor, primary_count) == 0x0748);
    assert!(core::mem::offset_of!(ComputeDescriptor, secondary) == 0x0760);
    assert!(core::mem::offset_of!(ComputeDescriptor, secondary_address) == 0x0e60);
    assert!(core::mem::offset_of!(ComputeDescriptor, secondary_count) == 0x0e68);
    assert!(core::mem::offset_of!(ComputeDescriptor, save_area) == 0x0ed8);
    assert!(core::mem::offset_of!(ComputeDescriptor, terminator) == 0x0ee0);
    assert!(core::mem::offset_of!(ComputeDescriptor, control) == 0x0f08);
    assert!(core::mem::offset_of!(ComputeDescriptor, identity_high) == 0x0f20);
    assert!(core::mem::offset_of!(ComputeDescriptor, sentinel) == 0x0f28);
    assert!(core::mem::offset_of!(ComputeDescriptor, sampler_array) == 0x0f2c);
    assert!(core::mem::offset_of!(ComputeDescriptor, dispatch) == 0x0f40);
    assert!(core::mem::offset_of!(ComputeDescriptor, queue_submission) == 0x0f50);
    assert!(core::mem::offset_of!(ComputeDescriptor, submission_index) == 0x0f60);
    assert!(core::mem::offset_of!(ComputeDescriptor, identity_low) == 0x0f68);
    assert!(core::mem::offset_of!(ComputeDescriptor, status) == 0x0f7c);
    assert!(core::mem::offset_of!(ComputeDescriptor, timestamps) == 0x0f8c);
    assert!(core::mem::offset_of!(ComputeDescriptor, support_opcode) == 0x0fb0);
    assert!(core::mem::offset_of!(ComputeDescriptor, support_kind) == 0x0fc5);
    assert!(core::mem::offset_of!(ComputeDescriptor, ordinal_overlap) == 0x0fc8);
    assert!(core::mem::offset_of!(ComputeDescriptor, zero_page) == 0x0fcb);
    assert!(core::mem::offset_of!(ComputeDescriptor, support_phase) == 0x0fd3);
};

const _: () = {
    assert!(core::mem::offset_of!(ComputeDescriptor, ordinal_hi) == 0xf74);
    assert!(core::mem::offset_of!(ComputeDescriptor, support_g17g_flag) == 0xfc4);
    assert!(core::mem::offset_of!(ComputeDescriptor, support_g17g_tail) == 0xfda);
};
