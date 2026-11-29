// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Stateless firmware wire protocol constants and byte-level codecs for
//! scheduled-family Apple AGX GPUs (`G16S`/`G16C`/`G17P`/`G17G`).
//!
//! Design invariants:
//! - Every wire record uses explicit little-endian byte-array fields (`align == 1`),
//!   guaranteeing zero implicit padding and eliminating packed-reference UB.
//! - Every wire record carries compile-time `size_of!` and `offset_of!` assertions.
//! - Large wire images (`RegionC`, `PrimaryStatus`, `ComputeDescriptor`,
//!   `TilingDescriptor`, `FragmentDescriptor`, `ParameterManager`) encode
//!   directly into caller-owned heap staging slices so kernel stack frames stay
//!   well below `CONFIG_FRAME_WARN`.
//! - None of these codecs borrow live firmware-mutated DMA memory.

#[macro_use]
mod wire;

pub(crate) mod compute;
pub(crate) mod control;
pub(crate) mod hwdata;
pub(crate) mod initdata;
pub(crate) mod microseq;
pub(crate) mod proto;
pub(crate) mod queue;
pub(crate) mod render;
pub(crate) mod softfp;
pub(crate) mod work;

/// Errors returned by stateless wire encoders and decoders.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum WireError {
    /// An input parameter violates hardware or firmware ABI constraints.
    Invalid,
    /// An address or counter arithmetic operation overflowed its wire field.
    Overflow,
    /// Caller-provided staging buffer does not match the required wire size.
    InvalidSize,
    /// A required GPU register write was absent from a descriptor program.
    MissingRegister,
    /// `USC_EXEC_BASE` does not match the required `1 << 40` aperture.
    UnsupportedExecBase,
    /// Ring buffer has no free slot available for the requested publication.
    RingFull,
}

/// Write a little-endian `u16` at `offset` in a staging byte slice.
#[inline]
pub(crate) fn put_u16(buf: &mut [u8], offset: usize, val: u16) {
    buf[offset..offset + 2].copy_from_slice(&val.to_le_bytes());
}

/// Write a little-endian `u32` at `offset` in a staging byte slice.
#[inline]
pub(crate) fn put_u32(buf: &mut [u8], offset: usize, val: u32) {
    buf[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

/// Write a little-endian `u64` at `offset` in a staging byte slice.
#[inline]
pub(crate) fn put_u64(buf: &mut [u8], offset: usize, val: u64) {
    buf[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
}

/// Read a little-endian `u32` from `offset` in a staging byte slice.
#[inline]
pub(crate) fn get_u32(buf: &[u8], offset: usize) -> u32 {
    let mut tmp = [0u8; 4];
    tmp.copy_from_slice(&buf[offset..offset + 4]);
    u32::from_le_bytes(tmp)
}

/// Read a little-endian `u64` from `offset` in a staging byte slice.
#[inline]
pub(crate) fn get_u64(buf: &[u8], offset: usize) -> u64 {
    let mut tmp = [0u8; 8];
    tmp.copy_from_slice(&buf[offset..offset + 8]);
    u64::from_le_bytes(tmp)
}
