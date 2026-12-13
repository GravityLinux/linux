// SPDX-License-Identifier: GPL-2.0-only

//! Owned network packet headers and bounded access to non-linear packet data.
//!
//! C header: [`include/linux/skbuff.h`](srctree/include/linux/skbuff.h).

use crate::{alloc::Flags, bindings, error::to_result, prelude::*};
use core::{mem::ManuallyDrop, ptr::NonNull};

/// A reason reported to the networking packet-drop tracepoints.
#[derive(Clone, Copy)]
pub struct DropReason(bindings::skb_drop_reason);

impl DropReason {
    /// No more specific drop reason is available.
    pub const NOT_SPECIFIED: Self = Self(bindings::skb_drop_reason_SKB_DROP_REASON_NOT_SPECIFIED);
    /// The device cannot currently transmit the packet.
    pub const DEVICE_NOT_READY: Self = Self(bindings::skb_drop_reason_SKB_DROP_REASON_DEV_READY);
    /// The device's transmit ring has no available descriptors.
    pub const FULL_RING: Self = Self(bindings::skb_drop_reason_SKB_DROP_REASON_FULL_RING);
    /// The packet is shorter than required by its protocol.
    pub const TOO_SMALL: Self = Self(bindings::skb_drop_reason_SKB_DROP_REASON_PKT_TOO_SMALL);
}

/// One owned reference to a network packet, including exclusive header access.
///
/// This does not imply that the packet's data allocation is unshared or linear.
/// Use [`Self::copy_bits`] to read data without either assumption. No mutable
/// packet-data slice or header-cloning operation is exposed.
///
/// # Invariants
///
/// `skb` owns a live, unqueued `sk_buff` header with no other header reference.
/// Its data and fragments are valid according to the sk_buff ownership rules;
/// no other user changes their contents while this object can read them.
pub struct SkBuff {
    skb: NonNull<bindings::sk_buff>,
}

// SAFETY: Exclusive header ownership can move between threads. Networking
// permits consuming/freeing an skb in either process or interrupt context.
unsafe impl Send for SkBuff {}

impl SkBuff {
    pub(crate) fn skb_header(&self) -> *mut bindings::sk_buff {
        self.skb.as_ptr()
    }

    /// Takes ownership of an existing packet header.
    ///
    /// # Safety
    ///
    /// `skb` must satisfy the type invariants. The caller transfers its sole
    /// header reference and must not subsequently access or free the header.
    /// Shared payloads must obey the usual immutable-clone/COW discipline.
    pub unsafe fn from_raw(skb: *mut bindings::sk_buff) -> Self {
        Self {
            // SAFETY: A live header pointer is non-null by the caller's contract.
            skb: unsafe { NonNull::new_unchecked(skb) },
        }
    }

    /// Allocates an unshared, linear packet containing `data` after `headroom`.
    ///
    /// Requests above `i32::MAX` are rejected before the C allocator's unsigned
    /// alignment/header additions can wrap. Packet-copy offsets are also signed.
    pub fn from_bytes(data: &[u8], headroom: usize, flags: Flags) -> Result<Self> {
        let size = data.len().checked_add(headroom).ok_or(EOVERFLOW)?;
        if size > i32::MAX as usize {
            return Err(EMSGSIZE);
        }
        let size = u32::try_from(size)?;
        let headroom = u32::try_from(headroom)?;
        let length = u32::try_from(data.len())?;
        // SAFETY: Allocation takes only an integer size and allocation flags.
        let raw = unsafe { bindings::alloc_skb(size, flags.as_raw()) };
        let skb = NonNull::new(raw).ok_or(ENOMEM)?;
        // SAFETY: This fresh empty allocation is unshared and has room for
        // exactly `headroom + data.len()` bytes; data is readable for that length.
        unsafe {
            bindings::skb_reserve(raw, headroom);
            bindings::skb_put_data(raw, data.as_ptr().cast(), length);
        }
        Ok(Self { skb })
    }

    /// Returns the total packet length, including fragments.
    pub fn len(&self) -> usize {
        // SAFETY: The exclusively owned header is valid and stable.
        unsafe { (*self.skb.as_ptr()).len as usize }
    }

    /// Returns whether the packet contains no data.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Copies a checked range, including data stored in fragments.
    ///
    /// Device-memory fragments may be unreadable by the CPU. The C helper
    /// checks that case and returns `EFAULT`; a valid range does not imply
    /// CPU-readable backing memory or a linear packet.
    pub fn copy_bits(&self, offset: usize, destination: &mut [u8]) -> Result {
        if offset > self.len() || destination.len() > self.len() - offset {
            return Err(EINVAL);
        }
        if destination.is_empty() {
            return Ok(());
        }
        let offset = i32::try_from(offset)?;
        let length = i32::try_from(destination.len())?;
        // SAFETY: The source range is within this valid packet. The destination
        // is writable for length bytes and cannot alias the packet's data.
        to_result(unsafe {
            bindings::skb_copy_bits(
                self.skb.as_ptr(),
                offset,
                destination.as_mut_ptr().cast(),
                length,
            )
        })
    }

    /// Transfers this packet reference to a C networking consumer.
    #[must_use]
    pub fn into_raw(self) -> *mut bindings::sk_buff {
        ManuallyDrop::new(self).skb.as_ptr()
    }

    /// Releases a successfully processed packet without recording a drop.
    pub fn consume(self) {
        // SAFETY: into_raw transfers the live reference exactly once.
        unsafe { bindings::dev_consume_skb_any(self.into_raw()) };
    }

    /// Drops the packet and reports `reason` to the networking tracepoints.
    pub fn drop_with_reason(self, reason: DropReason) {
        // SAFETY: into_raw transfers the live reference exactly once.
        unsafe { bindings::dev_kfree_skb_any_reason(self.into_raw(), reason.0) };
    }
}

impl Drop for SkBuff {
    fn drop(&mut self) {
        // SAFETY: This is the remaining owned header reference. Payload clone
        // references, if any, are independently accounted for by networking.
        unsafe {
            bindings::dev_kfree_skb_any_reason(self.skb.as_ptr(), DropReason::NOT_SPECIFIED.0)
        };
    }
}

#[macros::kunit_tests(rust_skbuff)]
mod tests {
    use super::*;

    #[test]
    fn allocation_limits_are_checked_before_c_alignment() {
        assert!(matches!(
            SkBuff::from_bytes(&[0], usize::MAX, GFP_KERNEL),
            Err(EOVERFLOW)
        ));
        assert!(matches!(
            SkBuff::from_bytes(&[], i32::MAX as usize + 1, GFP_KERNEL),
            Err(EMSGSIZE)
        ));
    }

    #[test]
    fn copy_ranges_exclude_headroom_and_never_overrun() {
        let packet = SkBuff::from_bytes(&[0x11, 0x22, 0x33, 0x44], 17, GFP_KERNEL).unwrap();
        assert_eq!(packet.len(), 4);
        let mut middle = [0; 2];
        packet.copy_bits(1, &mut middle).unwrap();
        assert_eq!(middle, [0x22, 0x33]);
        assert_eq!(packet.copy_bits(4, &mut middle), Err(EINVAL));
        assert_eq!(packet.copy_bits(usize::MAX, &mut middle), Err(EINVAL));
        assert_eq!(packet.copy_bits(4, &mut []), Ok(()));
        packet.consume();
    }

    #[test]
    fn sole_header_survives_c_ownership_roundtrip() {
        let packet = SkBuff::from_bytes(&[0x5a; 14], 2, GFP_KERNEL).unwrap();
        let raw = packet.into_raw();
        // SAFETY: into_raw transferred the sole unqueued header reference;
        // no C code modified or freed it before this transfer back.
        let packet = unsafe { SkBuff::from_raw(raw) };
        let mut frame = [0; 14];
        packet.copy_bits(0, &mut frame).unwrap();
        assert_eq!(frame, [0x5a; 14]);
        packet.drop_with_reason(DropReason::DEVICE_NOT_READY);
    }
}
