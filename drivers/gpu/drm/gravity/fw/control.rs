// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Stateless control-channel (`ChannelIndex::Control`, 64-byte TX) and
//! event-report (`ChannelIndex::EventRx`, 72-byte RX) wire codecs.
//!
//! Every command opcode and report kind uses the named enums in
//! [`crate::fw::proto`] (`ControlOpcode`, `RxReportKind`).

#![expect(dead_code)]

use crate::{
    fw::{
        get_u32,
        get_u64,
        initdata::FirmwareRole,
        proto::{
            layout,
            ControlOpcode,
            RxReportKind,
            Stage, //
        },
        WireError, //
    },
    hw::regs::uat,
};

/// Default mask word written at `+0x08` in [`OperandPoolRequest`] (`0x3f`).
pub(crate) const OPERAND_REQUEST_MASK: u32 = 0x3f;
/// Base flags word written at `+0x08` in [`CloseContextMsg`] (`0x0400_0002`).
pub(crate) const CLOSE_CONTEXT_BASE_FLAGS: u32 = 0x0400_0002;
/// Minimum firmware VA for context/queue pointers validated in control replies.
pub(crate) const MIN_FW_CONTROL_VA: u64 = 0xffff_fc00_0000_0000;

/// 64-byte opening handshake message sent on [`ChannelIndex::Control`] at boot.
///
/// Uses [`ControlOpcode::OpeningPrimary`] (`0x16`) on ASC0 and
/// [`ControlOpcode::OpeningSecondary`] (`0x2a`) on ASC1 (dual-ASC chips).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct OpeningMsg {
    pub(crate) opcode: [u8; 4],
    pub(crate) pad: [u8; 0x3c],
}

impl OpeningMsg {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) const fn from_opcode(op: ControlOpcode) -> Self {
        Self {
            opcode: (op as u32).to_le_bytes(),
            pad: [0; 0x3c],
        }
    }

    pub(crate) const fn for_role(role: FirmwareRole) -> Self {
        let op = match role {
            FirmwareRole::Primary => ControlOpcode::OpeningPrimary,
            FirmwareRole::Secondary => ControlOpcode::OpeningSecondary,
        };
        Self::from_opcode(op)
    }

    pub(crate) fn as_bytes(&self) -> &[u8; layout::CONTROL_ENTRY_SIZE] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { &*core::ptr::from_ref(self).cast() }
    }
}

/// 64-byte [`ControlOpcode::RegisterOperandPool`] (`0x20`) control command.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct OperandPoolRequest {
    pub(crate) opcode: [u8; 4],
    pub(crate) asid: [u8; 4],
    pub(crate) mask: [u8; 4],
    pub(crate) tag: [u8; 4],
    pub(crate) pad_10: [u8; 4],
    pub(crate) support_va: [u8; 8],
    pub(crate) table_va: [u8; 8],
    pub(crate) previous_end_va: [u8; 8],
    pub(crate) added_bytes: [u8; 4],
    pub(crate) bank_id: [u8; 4],
    pub(crate) enabled: [u8; 4],
    pub(crate) pad_38: [u8; 8],
}

impl OperandPoolRequest {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    /// Prepare a validated `0x20` operand-pool registration request along with
    /// the expected [`OperandPoolReceipt`] fields to match on `EventRx`.
    pub(crate) fn prepare(
        asid: u32,
        support_va: u64,
        table_va: u64,
        previous_buffers: u32,
        added_buffers: u32,
        bank_id: u32,
        tag: u32,
    ) -> Result<(Self, ExpectedOperandReceipt), WireError> {
        if !(u32::from(uat::FIRST_USER_ASID)..=u32::from(uat::LAST_USER_ASID)).contains(&asid)
            || added_buffers == 0
            || added_buffers >= (1u32 << 29)
            || (bank_id as usize) >= layout::MAX_OPERAND_BANKS
        {
            return Err(WireError::Invalid);
        }
        let previous_end_va = table_va
            .checked_add(u64::from(previous_buffers) * 0x40)
            .ok_or(WireError::Overflow)?;
        let added_bytes = added_buffers * 8;

        let req = Self {
            opcode: (ControlOpcode::RegisterOperandPool as u32).to_le_bytes(),
            asid: asid.to_le_bytes(),
            mask: OPERAND_REQUEST_MASK.to_le_bytes(),
            tag: tag.to_le_bytes(),
            pad_10: [0; 4],
            support_va: support_va.to_le_bytes(),
            table_va: table_va.to_le_bytes(),
            previous_end_va: previous_end_va.to_le_bytes(),
            added_bytes: added_bytes.to_le_bytes(),
            bank_id: bank_id.to_le_bytes(),
            enabled: 1u32.to_le_bytes(),
            pad_38: [0; 8],
        };
        let expected = ExpectedOperandReceipt {
            asid,
            bank_id,
            support_va,
            table_va,
            previous_end_va,
            added_bytes,
        };
        Ok((req, expected))
    }

    pub(crate) fn as_bytes(&self) -> &[u8; layout::CONTROL_ENTRY_SIZE] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { &*core::ptr::from_ref(self).cast() }
    }
}

/// Expected fields matched against an incoming [`RxReport::OperandPoolReceipt`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExpectedOperandReceipt {
    pub(crate) asid: u32,
    pub(crate) bank_id: u32,
    pub(crate) support_va: u64,
    pub(crate) table_va: u64,
    pub(crate) previous_end_va: u64,
    pub(crate) added_bytes: u32,
}

impl ExpectedOperandReceipt {
    /// Returns `true` when `receipt` matches this pending registration.
    pub(crate) fn matches(&self, receipt: &OperandPoolReceipt) -> bool {
        receipt.asid == self.asid
            && receipt.bank_id == self.bank_id
            && receipt.support_va == self.support_va
            && receipt.table_va == self.table_va
            && receipt.previous_end_va == self.previous_end_va
            && receipt.added_bytes == self.added_bytes
    }
}

/// 64-byte [`ControlOpcode::TvbGrowthReply`] (`0x08`) granting additional TVB blocks.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct TvbGrowthReply {
    pub(crate) opcode: [u8; 4],
    pub(crate) success: [u8; 4],
    pub(crate) pb_slot: [u8; 4],
    pub(crate) asid: [u8; 4],
    pub(crate) token: [u8; 4],
    pub(crate) context_word: [u8; 4],
    pub(crate) halt_count: [u8; 8],
    pub(crate) pad_20: [u8; 32],
}

impl TvbGrowthReply {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) fn new(req: &TvbGrowthRequest, success: bool) -> Self {
        Self::new_with_halt(req, success, false)
    }

    pub(crate) fn new_with_halt(
        req: &TvbGrowthRequest,
        success: bool,
        echo_halt_count: bool,
    ) -> Self {
        Self {
            opcode: (ControlOpcode::TvbGrowthReply as u32).to_le_bytes(),
            success: u32::from(success).to_le_bytes(),
            pb_slot: req.pb_slot.to_le_bytes(),
            asid: req.asid.to_le_bytes(),
            token: req.token.to_le_bytes(),
            context_word: req.context_word.to_le_bytes(),
            halt_count: if echo_halt_count {
                req.halt_count.to_le_bytes()
            } else {
                [0; 8]
            },
            pad_20: [0; 32],
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8; layout::CONTROL_ENTRY_SIZE] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { &*core::ptr::from_ref(self).cast() }
    }
}

/// 64-byte [`ControlOpcode::TvbOomReply`] (`0x09`) acknowledging a TVB OOM report.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct TvbOomReply {
    pub(crate) opcode: [u8; 4],
    pub(crate) success: [u8; 4],
    pub(crate) queue_va: [u8; 8],
    pub(crate) stamp: [u8; 4],
    pub(crate) pad_14: [u8; 4],
    pub(crate) cookie: [u8; 8],
    pub(crate) pad_20: [u8; 32],
}

impl TvbOomReply {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) fn new(asid: u32, queue_va: u64, stamp: u32) -> Result<Self, WireError> {
        Self::new_with_cookie(asid, queue_va, stamp, None)
    }

    pub(crate) fn new_with_cookie(
        asid: u32,
        queue_va: u64,
        stamp: u32,
        cookie: Option<u64>,
    ) -> Result<Self, WireError> {
        if !(u32::from(uat::FIRST_USER_ASID)..=u32::from(uat::LAST_USER_ASID)).contains(&asid)
            || queue_va < MIN_FW_CONTROL_VA
            || (queue_va & 7) != 0
        {
            return Err(WireError::Invalid);
        }
        Ok(Self {
            opcode: (ControlOpcode::TvbOomReply as u32).to_le_bytes(),
            success: 1u32.to_le_bytes(),
            queue_va: queue_va.to_le_bytes(),
            stamp: stamp.to_le_bytes(),
            pad_14: [0; 4],
            cookie: cookie.unwrap_or(0).to_le_bytes(),
            pad_20: [0; 32],
        })
    }

    pub(crate) fn as_bytes(&self) -> &[u8; layout::CONTROL_ENTRY_SIZE] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { &*core::ptr::from_ref(self).cast() }
    }
}

/// 64-byte [`ControlOpcode::CloseContext`] (`0x14`) command retiring a firmware context.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct CloseContextMsg {
    pub(crate) opcode: [u8; 4],
    pub(crate) reserved_04: [u8; 4],
    pub(crate) indices_flags: [u8; 4],
    pub(crate) context_va: [u8; 8],
    pub(crate) reserved_14: [u8; 0x2c],
}

impl CloseContextMsg {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) fn new(context_va: u64, fw_prefix: [u8; 2]) -> Result<Self, WireError> {
        if context_va < MIN_FW_CONTROL_VA
            || (context_va & 0x0f) != 0
            || fw_prefix[0] == u8::MAX
            || fw_prefix[1] == u8::MAX
        {
            return Err(WireError::Invalid);
        }
        let flags = CLOSE_CONTEXT_BASE_FLAGS
            | (u32::from(fw_prefix[0]) << 8)
            | (u32::from(fw_prefix[1]) << 16);
        Ok(Self {
            opcode: (ControlOpcode::CloseContext as u32).to_le_bytes(),
            reserved_04: [0; 4],
            indices_flags: flags.to_le_bytes(),
            context_va: context_va.to_le_bytes(),
            reserved_14: [0; 0x2c],
        })
    }

    pub(crate) fn new_raw(context_va: u64, fields: [u8; 4]) -> Result<Self, WireError> {
        if context_va < MIN_FW_CONTROL_VA
            || (context_va & 0x0f) != 0
            || fields[1] == u8::MAX
            || fields[2] == u8::MAX
        {
            return Err(WireError::Invalid);
        }
        Ok(Self {
            opcode: (ControlOpcode::CloseContext as u32).to_le_bytes(),
            reserved_04: [0; 4],
            indices_flags: fields,
            context_va: context_va.to_le_bytes(),
            reserved_14: [0; 0x2c],
        })
    }

    /// Construct a contextless `CloseContext` (`0x14`, `ctx_0 = 0xff, ctx_1 = 0xff`,
    /// `context_va = 0`) message that flushes the ASC data cache without retiring
    /// any live GPU context.
    pub(crate) const fn cache_flush() -> Self {
        Self {
            opcode: (ControlOpcode::CloseContext as u32).to_le_bytes(),
            reserved_04: [0; 4],
            indices_flags: [0, u8::MAX, u8::MAX, 0],
            context_va: [0; 8],
            reserved_14: [0; 0x2c],
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8; layout::CONTROL_ENTRY_SIZE] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { &*core::ptr::from_ref(self).cast() }
    }
}

/// 64-byte [`ControlOpcode::EngineMaintenance`] (`0x1b`) synchronization command.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct EngineMaintenanceMsg {
    pub(crate) opcode: [u8; 4],
    pub(crate) stage: [u8; 4],
    pub(crate) phase: [u8; 4],
    pub(crate) reserved: [u8; 0x34],
}

impl EngineMaintenanceMsg {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) fn new(stage: Stage, phase: u32) -> Result<Self, WireError> {
        if !(1..=2).contains(&phase) {
            return Err(WireError::Invalid);
        }
        Ok(Self {
            opcode: (ControlOpcode::EngineMaintenance as u32).to_le_bytes(),
            stage: (stage as u32).to_le_bytes(),
            phase: phase.to_le_bytes(),
            reserved: [0; 0x34],
        })
    }

    pub(crate) fn as_bytes(&self) -> &[u8; layout::CONTROL_ENTRY_SIZE] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { &*core::ptr::from_ref(self).cast() }
    }
}

/// 64-byte [`ControlOpcode::LifetimeTick`] (`0x2e`) housekeeping command.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct LifetimeTickMsg {
    pub(crate) opcode: [u8; 4],
    pub(crate) sequence: [u8; 4],
    pub(crate) reserved: [u8; 0x38],
}

impl LifetimeTickMsg {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) const fn new(sequence: u32) -> Self {
        Self {
            opcode: (ControlOpcode::LifetimeTick as u32).to_le_bytes(),
            sequence: sequence.to_le_bytes(),
            reserved: [0; 0x38],
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8; layout::CONTROL_ENTRY_SIZE] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { &*core::ptr::from_ref(self).cast() }
    }
}

/// Decoded [`RxReportKind::TvbGrowthRequest`] (`kind = 6`) payload.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct TvbGrowthRequest {
    pub(crate) asid: u32,
    pub(crate) pb_slot: u32,
    pub(crate) token: u32,
    pub(crate) context_word: u32,
    pub(crate) halt_count: u64,
}

impl TvbGrowthRequest {
    /// Build a matching [`TvbGrowthReply`] (`0x08`) for this request.
    pub(crate) fn build_reply(&self, success: bool) -> TvbGrowthReply {
        TvbGrowthReply::new(self, success)
    }
}

/// Decoded [`RxReportKind::TvbOutOfMemory`] (`kind = 7`) payload.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct TvbOomReport {
    pub(crate) status: u32,
    pub(crate) event_grid: u32,
    pub(crate) stamp: u32,
    pub(crate) asid: u32,
    pub(crate) cookie: u64,
    pub(crate) descriptor_va: u64,
    pub(crate) manager_va: u64,
    pub(crate) queue_va: u64,
}

impl TvbOomReport {
    /// Build a matching [`TvbOomReply`] (`0x09`) for this report.
    pub(crate) fn build_reply(&self) -> Result<TvbOomReply, WireError> {
        TvbOomReply::new(self.asid, self.queue_va, self.stamp)
    }

    /// Build a matching [`TvbOomReply`] (`0x09`) echoing the opaque cookie when requested.
    pub(crate) fn build_reply_for_spec(&self, echo_cookie: bool) -> Result<TvbOomReply, WireError> {
        TvbOomReply::new_with_cookie(
            self.asid,
            self.queue_va,
            self.stamp,
            echo_cookie.then_some(self.cookie),
        )
    }
}

/// Decoded [`RxReportKind::OperandPoolReceipt`] (`kind = 13`) payload.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct OperandPoolReceipt {
    pub(crate) asid: u32,
    pub(crate) bank_id: u32,
    pub(crate) support_va: u64,
    pub(crate) table_va: u64,
    pub(crate) previous_end_va: u64,
    pub(crate) added_bytes: u32,
}

/// Decoded 72-byte (`0x48`) firmware-to-host report from [`ChannelIndex::EventRx`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum RxReport {
    /// Non-blocking completion / progress hint (`kind = 1`).
    Progress {
        word_04: u32,
        word_08: u32,
        word_0c: u32,
    },
    /// Fatal GPU timeout / hang notification (`kind = 4`).
    Timeout {
        asid: u32,
        event_grid: u32,
        stamp: u32,
    },
    /// Mid-render Parameter Buffer growth request (`kind = 6`).
    TvbGrowth(TvbGrowthRequest),
    /// Mid-render Parameter Buffer out-of-memory notification (`kind = 7`).
    TvbOutOfMemory(TvbOomReport),
    /// Receipt acknowledging a `0x20` operand-pool registration (`kind = 13`).
    OperandPoolReceipt(OperandPoolReceipt),
    /// Unrecognized report kind preserved for diagnostics.
    Unknown(u32),
}

impl RxReport {
    /// Decode one 72-byte (`0x48`) entry read from [`ChannelIndex::EventRx`].
    pub(crate) fn decode(raw: &[u8; layout::RX_REPORT_ENTRY_SIZE]) -> Result<Self, WireError> {
        let raw_kind = get_u32(raw, 0x00);
        match RxReportKind::from_raw(raw_kind) {
            Some(RxReportKind::Progress) => Ok(Self::Progress {
                word_04: get_u32(raw, 0x04),
                word_08: get_u32(raw, 0x08),
                word_0c: get_u32(raw, 0x0c),
            }),
            Some(RxReportKind::Timeout) => Ok(Self::Timeout {
                asid: get_u32(raw, 0x04),
                event_grid: get_u32(raw, 0x0c),
                stamp: get_u32(raw, 0x10),
            }),
            Some(RxReportKind::TvbGrowthRequest) => {
                let asid = get_u32(raw, 0x04);
                let pb_slot = get_u32(raw, 0x08);
                if !(u32::from(uat::FIRST_USER_ASID)..=u32::from(uat::LAST_USER_ASID))
                    .contains(&asid)
                    || (pb_slot as usize) >= layout::MAX_PB_SLOTS
                {
                    return Err(WireError::Invalid);
                }
                Ok(Self::TvbGrowth(TvbGrowthRequest {
                    asid,
                    pb_slot,
                    token: get_u32(raw, 0x0c),
                    context_word: get_u32(raw, 0x10),
                    halt_count: get_u64(raw, 0x14),
                }))
            }
            Some(RxReportKind::TvbOutOfMemory) => {
                let reserved = get_u32(raw, 0x04);
                let status = get_u32(raw, 0x08);
                let asid = get_u32(raw, 0x18);
                if reserved != 0
                    || status != 1
                    || !(u32::from(uat::FIRST_USER_ASID)..=u32::from(uat::LAST_USER_ASID))
                        .contains(&asid)
                {
                    return Err(WireError::Invalid);
                }
                Ok(Self::TvbOutOfMemory(TvbOomReport {
                    status,
                    event_grid: get_u32(raw, 0x0c),
                    stamp: get_u32(raw, 0x10),
                    asid,
                    cookie: get_u64(raw, 0x20),
                    descriptor_va: get_u64(raw, 0x28),
                    manager_va: get_u64(raw, 0x30),
                    queue_va: get_u64(raw, 0x38),
                }))
            }
            Some(RxReportKind::OperandPoolReceipt) => {
                Ok(Self::OperandPoolReceipt(OperandPoolReceipt {
                    asid: get_u32(raw, 0x04),
                    bank_id: get_u32(raw, 0x08),
                    support_va: get_u64(raw, 0x0c),
                    table_va: get_u64(raw, 0x14),
                    previous_end_va: get_u64(raw, 0x1c),
                    added_bytes: get_u32(raw, 0x24),
                }))
            }
            None => Ok(Self::Unknown(raw_kind)),
        }
    }
}

// Compile-time layout assertions.
const _: () = {
    assert!(OpeningMsg::SIZE == layout::CONTROL_ENTRY_SIZE);
    assert!(OperandPoolRequest::SIZE == layout::CONTROL_ENTRY_SIZE);
    assert!(core::mem::offset_of!(OperandPoolRequest, support_va) == 0x14);
    assert!(core::mem::offset_of!(OperandPoolRequest, table_va) == 0x1c);
    assert!(core::mem::offset_of!(OperandPoolRequest, previous_end_va) == 0x24);
    assert!(core::mem::offset_of!(OperandPoolRequest, added_bytes) == 0x2c);
    assert!(core::mem::offset_of!(OperandPoolRequest, bank_id) == 0x30);
    assert!(core::mem::offset_of!(OperandPoolRequest, enabled) == 0x34);

    assert!(TvbGrowthReply::SIZE == layout::CONTROL_ENTRY_SIZE);
    assert!(core::mem::offset_of!(TvbGrowthReply, pb_slot) == 0x08);
    assert!(core::mem::offset_of!(TvbGrowthReply, asid) == 0x0c);
    assert!(core::mem::offset_of!(TvbGrowthReply, token) == 0x10);
    assert!(core::mem::offset_of!(TvbGrowthReply, context_word) == 0x14);

    assert!(TvbOomReply::SIZE == layout::CONTROL_ENTRY_SIZE);
    assert!(core::mem::offset_of!(TvbOomReply, queue_va) == 0x08);
    assert!(core::mem::offset_of!(TvbOomReply, stamp) == 0x10);

    assert!(CloseContextMsg::SIZE == layout::CONTROL_ENTRY_SIZE);
    assert!(core::mem::offset_of!(CloseContextMsg, indices_flags) == 0x08);
    assert!(core::mem::offset_of!(CloseContextMsg, context_va) == 0x0c);

    assert!(EngineMaintenanceMsg::SIZE == layout::CONTROL_ENTRY_SIZE);
    assert!(LifetimeTickMsg::SIZE == layout::CONTROL_ENTRY_SIZE);
};
