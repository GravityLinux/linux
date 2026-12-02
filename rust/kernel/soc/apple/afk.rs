// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared Apple Firmware Kit (AFK) and EPIC transport primitives.
//!
//! Used by Apple Silicon coprocessor drivers such as AOP and DCP to communicate
//! over RTKit ring-buffer endpoints using either legacy EPIC or compact EPIC
//! framing. All wire types use byte-aligned little-endian fields and explicit
//! bounds validation so firmware-supplied headers cannot trigger unaligned
//! access, out-of-bounds ring indexing, or integer overflow.

use crate::prelude::*;
use core::mem::size_of;

/// Byte-aligned (`align == 1`) little-endian `u16` wire field.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
#[repr(transparent)]
pub struct Le16([u8; 2]);

impl Le16 {
    /// Creates a little-endian wire `u16`.
    #[inline]
    pub const fn new(v: u16) -> Self {
        Self(v.to_le_bytes())
    }

    /// Reads the native `u16` value.
    #[inline]
    pub const fn get(self) -> u16 {
        u16::from_le_bytes(self.0)
    }
}

/// Byte-aligned (`align == 1`) little-endian `u32` wire field.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
#[repr(transparent)]
pub struct Le32([u8; 4]);

impl Le32 {
    /// Creates a little-endian wire `u32`.
    #[inline]
    pub const fn new(v: u32) -> Self {
        Self(v.to_le_bytes())
    }

    /// Reads the native `u32` value.
    #[inline]
    pub const fn get(self) -> u32 {
        u32::from_le_bytes(self.0)
    }
}

/// Byte-aligned (`align == 1`) little-endian `u64` wire field.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
#[repr(transparent)]
pub struct Le64([u8; 8]);

impl Le64 {
    /// Creates a little-endian wire `u64`.
    #[inline]
    pub const fn new(v: u64) -> Self {
        Self(v.to_le_bytes())
    }

    /// Reads the native `u64` value.
    #[inline]
    pub const fn get(self) -> u64 {
        u64::from_le_bytes(self.0)
    }
}

/// Log2 of the AFK ring-buffer block alignment (64 bytes).
pub const BLOCK_SHIFT: u32 = 6;

/// AFK ring-buffer block alignment in bytes.
pub const BLOCK_SIZE: usize = 1 << BLOCK_SHIFT;

/// Maximum AFK logical channels per endpoint.
pub const MAX_CHANNELS: usize = 16;

/// Queue-entry magic (`" POI"`, little-endian) used by DCP and AOP.
pub const QE_MAGIC_POI: u32 = 0x2050_4f49;

/// Alternate queue-entry magic (`" POA"`, little-endian) used by AOP.
pub const QE_MAGIC_POA: u32 = 0x2041_4f50;

/// Magic value embedded in standard EPIC service call headers (`"xcpi"`).
pub const EPIC_SERVICE_CALL_MAGIC: u32 = 0x6970_6378;

/// Maximum bytes of logical payload carried per compact EPIC fragment.
pub const COMPACT_FRAGMENT_SIZE: usize = 1028;

/// Maximum reassembled compact EPIC message size (1 MiB).
pub const COMPACT_MESSAGE_MAX: usize = 1024 * 1024;

/// RTKit ring-buffer endpoint (RBEP) message opcodes in bits 63..48.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u16)]
pub enum RbepOpcode {
    /// Host -> FW: initialize AFK endpoint.
    Init = 0x80,
    /// FW -> Host: endpoint receive notification.
    Recv = 0x85,
    /// FW -> Host: endpoint start acknowledged.
    StartAck = 0x86,
    /// FW -> Host: request DMA ring buffer allocation.
    GetBuf = 0x89,
    /// FW -> Host: initialize TX ring geometry.
    InitTx = 0x8a,
    /// FW -> Host: initialize RX ring geometry.
    InitRx = 0x8b,
    /// FW -> Host: optional auxiliary init message (no-op).
    InitUnk = 0x8c,
    /// Host -> FW: acknowledge init.
    InitAck = 0xa0,
    /// Host -> FW: reply with allocated DMA buffer DVA.
    GetBufAck = 0xa1,
    /// Host -> FW: advance TX ring write pointer.
    Send = 0xa2,
    /// Host -> FW: start ring transport after TX/RX init.
    Start = 0xa3,
    /// FW -> Host: TX ring space is now available.
    SpaceAvailable = 0xa7,
    /// Host/FW: request wakeup when ring space becomes available.
    WaitForSpace = 0xa8,
    /// Host -> FW: shut down AFK endpoint.
    Shutdown = 0xc0,
    /// FW -> Host: shutdown acknowledged.
    ShutdownAck = 0xc1,
}

impl RbepOpcode {
    /// Parses a raw 16-bit RBEP opcode from a firmware mailbox message.
    pub const fn from_raw(raw: u16) -> Option<Self> {
        match raw {
            0x80 => Some(Self::Init),
            0x85 => Some(Self::Recv),
            0x86 => Some(Self::StartAck),
            0x89 => Some(Self::GetBuf),
            0x8a => Some(Self::InitTx),
            0x8b => Some(Self::InitRx),
            0x8c => Some(Self::InitUnk),
            0xa0 => Some(Self::InitAck),
            0xa1 => Some(Self::GetBufAck),
            0xa2 => Some(Self::Send),
            0xa3 => Some(Self::Start),
            0xa7 => Some(Self::SpaceAvailable),
            0xa8 => Some(Self::WaitForSpace),
            0xc0 => Some(Self::Shutdown),
            0xc1 => Some(Self::ShutdownAck),
            _ => None,
        }
    }

    /// Encodes an RBEP opcode with a 48-bit payload into a 64-bit RTKit message.
    #[inline]
    pub const fn encode(self, payload: u64) -> u64 {
        ((self as u64) << 48) | (payload & 0x0000_ffff_ffff_ffff)
    }
}

/// Decoded RBEP message received from an AFK coprocessor endpoint.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum RbepMessage {
    /// Endpoint init notification.
    Init,
    /// Buffer allocation request (`size` in bytes, `tag`).
    GetBuf {
        /// Requested coherent DMA buffer size in bytes.
        size: usize,
        /// Firmware tag echoed back on ring init.
        tag: u16,
    },
    /// TX ring geometry message.
    InitTx {
        /// Byte offset within the endpoint DMA buffer.
        offset: usize,
        /// Total byte size of the ring region.
        size: usize,
        /// Buffer tag that must match `GetBuf`.
        tag: u16,
    },
    /// RX ring geometry message.
    InitRx {
        /// Byte offset within the endpoint DMA buffer.
        offset: usize,
        /// Total byte size of the ring region.
        size: usize,
        /// Buffer tag that must match `GetBuf`.
        tag: u16,
    },
    /// Ignored auxiliary init notification.
    InitUnk,
    /// Start acknowledgement.
    StartAck,
    /// Shutdown acknowledgement.
    ShutdownAck,
    /// RX ring has data available.
    Recv,
    /// TX ring space available notification.
    SpaceAvailable,
    /// Firmware requested space-available wakeup.
    WaitForSpace,
}

impl RbepMessage {
    /// Parses a raw 64-bit RTKit message on an AFK endpoint.
    pub fn decode(raw: u64) -> Result<Self> {
        let opc = RbepOpcode::from_raw((raw >> 48) as u16).ok_or(EPROTO)?;
        match opc {
            RbepOpcode::Init => Ok(Self::Init),
            RbepOpcode::GetBuf => {
                let blocks = ((raw >> 16) & 0xffff) as usize;
                let size = blocks.checked_shl(BLOCK_SHIFT).ok_or(EINVAL)?;
                let tag = (raw & 0xffff) as u16;
                Ok(Self::GetBuf { size, tag })
            }
            RbepOpcode::InitTx | RbepOpcode::InitRx => {
                let off_blocks = ((raw >> 32) & 0xffff) as usize;
                let size_blocks = ((raw >> 16) & 0xffff) as usize;
                let offset = off_blocks.checked_shl(BLOCK_SHIFT).ok_or(EINVAL)?;
                let size = size_blocks.checked_shl(BLOCK_SHIFT).ok_or(EINVAL)?;
                let tag = (raw & 0xffff) as u16;
                if opc == RbepOpcode::InitTx {
                    Ok(Self::InitTx { offset, size, tag })
                } else {
                    Ok(Self::InitRx { offset, size, tag })
                }
            }
            RbepOpcode::InitUnk => Ok(Self::InitUnk),
            RbepOpcode::StartAck => Ok(Self::StartAck),
            RbepOpcode::ShutdownAck => Ok(Self::ShutdownAck),
            RbepOpcode::Recv => Ok(Self::Recv),
            RbepOpcode::SpaceAvailable => Ok(Self::SpaceAvailable),
            RbepOpcode::WaitForSpace => Ok(Self::WaitForSpace),
            _ => Err(EPROTO),
        }
    }

    /// Encodes `RBEP_GETBUF_ACK` with a 48-bit DVA.
    #[inline]
    pub const fn encode_getbuf_ack(dva: u64) -> u64 {
        RbepOpcode::GetBufAck.encode(dva)
    }

    /// Encodes `RBEP_SEND` with a 32-bit write pointer.
    #[inline]
    pub const fn encode_send(wptr: u32) -> u64 {
        RbepOpcode::Send.encode(wptr as u64)
    }
}

/// Validated offsets for a single AFK ring buffer inside an endpoint DMA buffer.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct RingLayout {
    /// Byte offset of the `RingHeader`.
    pub hdr_offset: usize,
    /// Byte offset of the 32-bit read pointer.
    pub rptr_offset: usize,
    /// Byte offset of the 32-bit write pointer.
    pub wptr_offset: usize,
    /// Byte offset of the circular data area.
    pub data_offset: usize,
    /// Size of the circular data area in bytes.
    pub data_size: usize,
    /// Block stride between header/rptr/wptr/data sections.
    pub block_size: usize,
}

impl RingLayout {
    /// Validates firmware-provided ring geometry against `buf_size` and the
    /// ring header's `bufsz` field.
    pub fn validate(
        total_buf_size: usize,
        base: usize,
        region_size: usize,
        hdr_bufsz: u32,
    ) -> Result<Self> {
        if base >= total_buf_size {
            return Err(EINVAL);
        }
        let end = base.checked_add(region_size).ok_or(EINVAL)?;
        if end > total_buf_size {
            return Err(EINVAL);
        }

        let data_size = hdr_bufsz as usize;
        if data_size == 0 || data_size > region_size {
            return Err(EINVAL);
        }

        let meta_size = region_size - data_size;
        if meta_size % 3 != 0 {
            return Err(EINVAL);
        }

        let block_size = meta_size / 3;
        if block_size < size_of::<RingHeader>() || (block_size % BLOCK_SIZE) != 0 {
            return Err(EINVAL);
        }

        let rptr_offset = base.checked_add(block_size).ok_or(EINVAL)?;
        let wptr_offset = rptr_offset.checked_add(block_size).ok_or(EINVAL)?;
        let data_offset = wptr_offset.checked_add(block_size).ok_or(EINVAL)?;

        Ok(Self {
            hdr_offset: base,
            rptr_offset,
            wptr_offset,
            data_offset,
            data_size,
            block_size,
        })
    }

    /// Computes aligned queue-entry footprint in the ring buffer.
    pub fn aligned_entry_size(&self, payload_len: usize) -> Result<usize> {
        let total = size_of::<QeHeader>()
            .checked_add(payload_len)
            .ok_or(EMSGSIZE)?;
        let rem = total % self.block_size;
        if rem == 0 {
            Ok(total)
        } else {
            total.checked_add(self.block_size - rem).ok_or(EMSGSIZE)
        }
    }
}

/// AFK ring-buffer header at the start of a TX or RX ring region.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct RingHeader {
    /// Size of the ring data buffer in bytes.
    pub bufsz: Le32,
    /// Reserved/unknown word.
    pub unk: Le32,
}

const _: () = assert!(size_of::<RingHeader>() == 8);

/// AFK queue-entry header preceding every packet in the ring.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct QeHeader {
    /// Magic (`QE_MAGIC_POI` or `QE_MAGIC_POA`).
    pub magic: Le32,
    /// Payload size in bytes following this header.
    pub size: Le32,
    /// Logical EPIC channel number.
    pub channel: Le32,
    /// EPIC packet type.
    pub ty: Le32,
}

const _: () = assert!(size_of::<QeHeader>() == 16);

/// Legacy EPIC packet header (version 2).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct LegacyEpicHdr {
    /// Protocol version (2).
    pub version: u8,
    /// Monotonic sequence number.
    pub seq: Le16,
    /// Padding byte.
    pub pad: u8,
    /// Unknown/flags word.
    pub unk: Le32,
    /// Firmware timestamp.
    pub timestamp: Le64,
}

const _: () = assert!(size_of::<LegacyEpicHdr>() == 16);

/// Legacy EPIC sub-header (version 4).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct LegacyEpicSubHdr {
    /// Payload length.
    pub length: Le32,
    /// Sub-header version (4).
    pub version: u8,
    /// EPIC category (`EpicCategory`).
    pub category: u8,
    /// EPIC subtype (`EpicSubtype`).
    pub ty: Le16,
    /// Timestamp.
    pub timestamp: Le64,
    /// Command tag.
    pub tag: Le16,
    /// Unknown field.
    pub unk: Le16,
    /// Inline length.
    pub inline_len: Le32,
}

const _: () = assert!(size_of::<LegacyEpicSubHdr>() == 24);

/// Legacy EPIC command descriptor payload.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct LegacyEpicCmd {
    /// Return code.
    pub retcode: Le32,
    /// DMA receive buffer address.
    pub rxbuf: Le64,
    /// DMA transmit buffer address.
    pub txbuf: Le64,
    /// Receive buffer length.
    pub rxlen: Le32,
    /// Transmit buffer length.
    pub txlen: Le32,
    /// Receive cookie.
    pub rxcookie: u8,
    /// Transmit cookie.
    pub txcookie: u8,
}

const _: () = assert!(size_of::<LegacyEpicCmd>() == 30);

/// Standard EPIC service-call envelope (64 bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub struct EpicServiceCall {
    /// Leading padding.
    pub pad0: [u8; 2],
    /// Command group ID.
    pub group: Le16,
    /// Command index within group.
    pub command: Le32,
    /// Payload length following this header.
    pub data_len: Le32,
    /// Must equal `EPIC_SERVICE_CALL_MAGIC`.
    pub magic: Le32,
    /// Trailing padding.
    pub pad1: [u8; 48],
}

const _: () = assert!(size_of::<EpicServiceCall>() == 64);

impl Default for EpicServiceCall {
    fn default() -> Self {
        Self {
            pad0: [0; 2],
            group: Le16::new(0),
            command: Le32::new(0),
            data_len: Le32::new(0),
            magic: Le32::new(EPIC_SERVICE_CALL_MAGIC),
            pad1: [0; 48],
        }
    }
}

/// Compact EPIC fragment header (16 bytes; first 8 bytes repeat on every fragment).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct CompactEpicHdr {
    /// Endpoint fragment sequence number (wraps 255 -> 0).
    pub seq: u8,
    /// Flags byte.
    pub flags: u8,
    /// Compact interface ID.
    pub intf_id: Le16,
    /// Total logical message length in bytes (starting from `timestamp`).
    pub length: Le32,
    /// Timestamp (only present in the first fragment).
    pub timestamp: Le64,
}

const _: () = assert!(size_of::<CompactEpicHdr>() == 16);

/// Compact EPIC sub-header following the 8-byte timestamp.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct CompactEpicSubHdr {
    /// Subtype byte.
    pub ty: u8,
    /// Category byte.
    pub category: u8,
    /// Unknown byte.
    pub unk: u8,
    /// Flags byte.
    pub flags: u8,
    /// Reserved word.
    pub reserved: Le32,
}

const _: () = assert!(size_of::<CompactEpicSubHdr>() == 8);

/// Compact EPIC command/reply descriptor preceding service payloads.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct CompactEpicDesc {
    /// Request tag / completion status.
    pub status: Le32,
    /// Payload length in bytes.
    pub length: Le32,
}

const _: () = assert!(size_of::<CompactEpicDesc>() == 8);

/// Legacy EPIC packet types.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u32)]
pub enum EpicType {
    /// Unsolicited notification.
    Notify = 0,
    /// Command request.
    Command = 3,
    /// Command reply.
    Reply = 4,
    /// Notification acknowledgement.
    NotifyAck = 8,
}

/// EPIC message categories.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u8)]
pub enum EpicCategory {
    /// Asynchronous report.
    Report = 0x00,
    /// Notification.
    Notify = 0x10,
    /// Reply.
    Reply = 0x20,
    /// Command.
    Command = 0x30,
}

/// Standard EPIC subtypes.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u16)]
pub enum EpicSubtype {
    /// Generic notify.
    Notify = 0x14,
    /// Service announcement.
    Announce = 0x30,
    /// Service teardown.
    Teardown = 0x32,
    /// Standard service call / report.
    StdService = 0xc0,
}

/// Progress result of feeding one fragment into [`CompactFragmentState`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum FragmentProgress {
    /// More fragments are still required to complete the logical message.
    Collecting,
    /// The final fragment arrived; the reassembled message is ready.
    Complete,
}

/// Reassembly validator for compact EPIC fragmented messages.
///
/// Mirrors the wire rules of `drivers/gpu/drm/apple/afk-fragment.h`:
/// validates before allocating or copying, rejects interleaved or truncated
/// sequences, and wraps `next_seq` modulo 256.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub struct CompactFragmentState {
    total: u32,
    received: u32,
    intf_id: u16,
    next_seq: u8,
}

impl CompactFragmentState {
    /// Creates an idle fragment reassembly state.
    pub const fn new() -> Self {
        Self {
            total: 0,
            received: 0,
            intf_id: 0,
            next_seq: 0,
        }
    }

    /// Resets reassembly state after completion or error.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Returns how many bytes have been accepted so far.
    #[inline]
    pub const fn received(&self) -> u32 {
        self.received
    }

    /// Returns the total logical message size for the active transfer.
    #[inline]
    pub const fn total(&self) -> u32 {
        self.total
    }

    /// Validates an incoming compact fragment header and advances state.
    pub fn accept(
        &mut self,
        intf_id: u16,
        seq: u8,
        total: u32,
        size: u32,
    ) -> Result<FragmentProgress> {
        if total < 16 || (total as usize) > COMPACT_MESSAGE_MAX || size == 0 || size > total {
            return Err(EMSGSIZE);
        }
        if self.received != 0
            && (self.total != total || self.intf_id != intf_id || self.next_seq != seq)
        {
            return Err(EPROTO);
        }
        if size > total - self.received {
            return Err(EMSGSIZE);
        }

        self.total = total;
        self.intf_id = intf_id;
        self.next_seq = seq.wrapping_add(1);
        self.received += size;
        if self.received == total {
            Ok(FragmentProgress::Complete)
        } else {
            Ok(FragmentProgress::Collecting)
        }
    }
}
