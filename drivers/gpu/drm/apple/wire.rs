// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Untrusted firmware wire primitives and typed IOMFB RPC descriptors.
//!
//! All wire structs live inside per-chip `hw::<chip>::wire` modules and contain
//! only byte-aligned little-endian primitives (`u8`, `[u8; N]`, `Le16`, `Le32`,
//! `Le64`). Never put raw pointers, Rust `bool`, or Rust `enum` directly inside
//! a wire struct read from firmware.

use core::mem::size_of;
use core::ptr;
use kernel::prelude::*;
pub use kernel::soc::apple::afk::{Le16, Le32, Le64};

/// Marker trait for packed/byte-aligned wire types safe to copy from untrusted
/// firmware memory (any bit pattern is valid, no padding UB, no interior
/// mutability).
///
/// # Safety
/// Every possible byte sequence of length `size_of::<Self>()` must represent a
/// valid value of `Self`, and `Self` must be `Copy`.
pub unsafe trait WireRead: Copy + Sized {
    /// Copies `Self` out of a byte slice in a single pass.
    ///
    /// Returns `Err(EPROTO)` if `bytes.len() != size_of::<Self>()`.
    #[inline]
    fn read_from_slice(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != size_of::<Self>() {
            return Err(EPROTO);
        }
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `bytes.len() == size_of::<Self>()`, both pointers are valid
        // for `size_of::<Self>()` bytes, and any bit pattern is valid for `Self`.
        unsafe {
            ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                out.as_mut_ptr().cast::<u8>(),
                size_of::<Self>(),
            );
            Ok(out.assume_init())
        }
    }
}

/// Marker trait for wire types safe to serialize as raw bytes to firmware shmem.
///
/// # Safety
/// Every byte within `size_of::<Self>()` must be initialized (no uninitialized
/// padding bytes).
pub unsafe trait WireWrite: Copy + Sized {
    /// Copies `self` into `dst`. Returns `Err(EPROTO)` if lengths do not match.
    #[inline]
    fn write_to_slice(&self, dst: &mut [u8]) -> Result<()> {
        if dst.len() != size_of::<Self>() {
            return Err(EPROTO);
        }
        // SAFETY: `dst.len() == size_of::<Self>()` and all bytes of `Self` are
        // initialized per the `WireWrite` safety contract.
        unsafe {
            ptr::copy_nonoverlapping(
                (self as *const Self).cast::<u8>(),
                dst.as_mut_ptr(),
                size_of::<Self>(),
            );
        }
        Ok(())
    }
}

unsafe impl WireRead for () {}
unsafe impl WireWrite for () {}
unsafe impl WireRead for u8 {}
unsafe impl WireWrite for u8 {}
unsafe impl WireRead for Le16 {}
unsafe impl WireWrite for Le16 {}
unsafe impl WireRead for Le32 {}
unsafe impl WireWrite for Le32 {}
unsafe impl WireRead for Le64 {}
unsafe impl WireWrite for Le64 {}
unsafe impl<const N: usize> WireRead for [u8; N] {}
unsafe impl<const N: usize> WireWrite for [u8; N] {}

/// Typed outbound IOMFB RPC method (`Axxx`) with human-readable C++ name.
pub trait IomfbMethod {
    /// Four-byte ASCII tag in human order (e.g. `*b"A407"`).
    const TAG: [u8; 4];
    /// Human-readable C++ method name for call-stack tracing.
    const NAME: &'static str;
    /// Request payload serialized to DCP shared memory.
    type Req: WireWrite;
    /// Response payload deserialized from DCP shared memory.
    type Resp: WireRead;
}

/// Declares a typed [`IomfbMethod`] with compile-time request/response size
/// assertions.
#[macro_export]
macro_rules! iomfb_method {
    (
        $vis:vis struct $ty:ident,
        tag = $tag:expr,
        name = $name:expr,
        req = $req:ty $([$req_sz:expr])?,
        resp = $resp:ty $([$resp_sz:expr])? $(,)?
    ) => {
        $vis struct $ty;

        $(const _: () = assert!(core::mem::size_of::<$req>() == $req_sz);)?
        $(const _: () = assert!(core::mem::size_of::<$resp>() == $resp_sz);)?

        impl $crate::wire::IomfbMethod for $ty {
            const TAG: [u8; 4] = *$tag;
            const NAME: &'static str = $name;
            type Req = $req;
            type Resp = $resp;
        }
    };
}

/// Reverses a 4-byte ASCII tag to/from DCP wire fourcc byte order.
#[inline]
pub const fn reverse_tag(tag: [u8; 4]) -> [u8; 4] {
    [tag[3], tag[2], tag[1], tag[0]]
}

/// Parses a wire-order IOMFB callback tag (e.g. `b"254D"` for `"D452"`) into
/// its numeric index `0..=999`. Returns `None` if malformed.
#[inline]
pub fn parse_cb_tag(wire_tag: [u8; 4]) -> Option<u16> {
    if wire_tag[3] != b'D' {
        return None;
    }
    let d2 = wire_tag[2].checked_sub(b'0')?;
    let d1 = wire_tag[1].checked_sub(b'0')?;
    let d0 = wire_tag[0].checked_sub(b'0')?;
    if d2 > 9 || d1 > 9 || d0 > 9 {
        return None;
    }
    Some((d2 as u16) * 100 + (d1 as u16) * 10 + (d0 as u16))
}

/// Opaque client identity token sent to firmware in 26.6+ `swap_start` and
/// `abort_swaps` calls without exposing real kernel virtual addresses.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct ClientToken(u64);

impl ClientToken {
    /// Constructs a deterministic non-zero opaque token for DCP instance `index`.
    #[inline]
    pub const fn for_instance(index: u32) -> Self {
        Self(0x0000_0001_0000_0001u64.wrapping_add(index as u64))
    }

    /// Returns the raw token value for wire serialization.
    #[inline]
    pub const fn raw(self) -> u64 {
        self.0
    }
}
