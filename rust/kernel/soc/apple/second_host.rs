// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared Apple Silicon protected-host / second-host mailbox framing.
//!
//! Used on T8140 (A18 Pro / MacBook Neo) by both AOP (`aop_second_host`) and
//! DCP (`neo_display_host`) to run the secondary RTKit management handshake
//! and Endpoint-48 (`0x30`) 1024-byte protected DMA request/reply queues.

use crate::prelude::*;
use crate::soc::apple::afk::{Le32, Le64};
use core::mem::size_of;

/// Protected-host application endpoint number (`0x30`).
pub const PROTECTED_EP: u8 = 0x30;

/// Fixed size of each protected-host DMA queue (RX and TX).
pub const PROTECTED_QUEUE_BYTES: usize = 1024;

/// Shift converting byte DVA into 16-byte wire units (`wire << 4 == dva`).
pub const PROTECTED_ADDRESS_SHIFT: u32 = 4;

/// Mask of the 36-bit low offset encoded on the wire.
pub const PROTECTED_WIRE_OFFSET_MASK: u64 = (1u64 << 36) - 1;

/// RTKit protocol version negotiated on the secondary AP host link.
pub const PROTOCOL_VERSION: u16 = 12;

/// Secondary-link management message type shift (bits 59..52).
pub const MGMT_TYPE_SHIFT: u32 = 52;

/// Secondary-link management opcodes.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub enum MgmtType {
    /// FW -> Host hello.
    Hello = 1,
    /// Host -> FW hello reply.
    HelloReply = 2,
    /// Endpoint bitmap advertisement / reply.
    EndpointMap = 8,
    /// AP power state transition.
    ApPower = 0xb,
}

/// Secondary-link AP power state values.
pub mod ap_power {
    /// AP entering idle / retained sleep.
    pub const IDLE: u16 = 0x201;
    /// Native wake transition.
    pub const NATIVE_WAKE: u16 = 0x220;
    /// Power-on acknowledgement.
    pub const ON_ACK: u16 = 0x20;
}

/// Encodes a secondary-link management message word.
#[inline]
pub const fn encode_mgmt(ty: MgmtType, payload: u64) -> u64 {
    ((ty as u64) << MGMT_TYPE_SHIFT) | (payload & ((1u64 << MGMT_TYPE_SHIFT) - 1))
}

/// Wire opcode in bits 63..48 of an Endpoint-48 protected-host message.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum ProtectedMessage {
    /// FW -> Host: request RX/TX queue allocation of `queue_bytes`.
    InitQueues {
        /// Requested queue size in bytes (must equal `PROTECTED_QUEUE_BYTES`).
        queue_bytes: u64,
    },
    /// FW -> Host: process queued request of `len` bytes from RX queue.
    Request {
        /// Request payload length in bytes.
        len: u64,
    },
    /// FW -> Host: final acknowledgement of a previously sent TX reply.
    ReplyAck {
        /// Acknowledgement payload word.
        payload: u64,
    },
}

/// Protected queue role when publishing DMA addresses back to firmware.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u16)]
pub enum QueuePublishKind {
    /// Publish host RX queue DVA (`0x5041`).
    Rx = 0x5041,
    /// Publish host TX queue DVA (`0x5001`).
    Tx = 0x5001,
}

impl ProtectedMessage {
    /// Decodes a raw 64-bit Endpoint-48 message received from firmware.
    pub fn decode(word: u64) -> Result<Self> {
        let ty = (word >> 48) as u16;
        let payload = word & 0x0000_ffff_ffff_ffff;
        match ty {
            0x1200 => Ok(Self::InitQueues {
                queue_bytes: payload,
            }),
            0x3000 => Ok(Self::Request { len: payload }),
            0x3100 => Ok(Self::ReplyAck { payload }),
            _ => Err(EOPNOTSUPP),
        }
    }

    /// Encodes the queue-init acknowledgement (`0x1200 << 48`).
    #[inline]
    pub const fn encode_init_ack() -> u64 {
        0x1200u64 << 48
    }

    /// Validates that `dva` falls within `vm_base` and is 16-byte aligned, then
    /// encodes the queue-publish word (`kind << 48 | (dva >> 4)`).
    pub fn encode_queue_publish(kind: QueuePublishKind, dva: u64, vm_base: u64) -> Result<u64> {
        if (dva & !PROTECTED_WIRE_OFFSET_MASK) != vm_base {
            return Err(ERANGE);
        }
        if (dva & ((1u64 << PROTECTED_ADDRESS_SHIFT) - 1)) != 0 {
            return Err(EINVAL);
        }
        Ok(((kind as u64) << 48) | (dva >> PROTECTED_ADDRESS_SHIFT))
    }

    /// Encodes a TX reply notification word (`0x3000 << 48 | reply_len`).
    #[inline]
    pub const fn encode_reply(reply_len: u64) -> u64 {
        (0x3000u64 << 48) | (reply_len & 0x0000_ffff_ffff_ffff)
    }
}

/// 12-byte request header written by firmware into the protected RX queue.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct ProtectedCallHeader {
    /// 64-bit hashed method selector.
    pub selector: Le64,
    /// Leading 32-bit argument word.
    pub arg: Le32,
}

const _: () = assert!(size_of::<ProtectedCallHeader>() == 12);
