// SPDX-License-Identifier: GPL-2.0-only

//! Packet delivery within an active NAPI poll callback.
//!
//! Registration, scheduling and enable/disable remain with the registration
//! owner. This borrow cannot outlive that owner's current poll invocation.

use super::{netdevice::Device, skbuff::SkBuff};
use crate::{bindings, prelude::*};
use core::{marker::PhantomData, ptr::NonNull};

/// Exclusive access to GRO during a positive-budget NAPI poll callback.
///
/// # Invariants
///
/// The NAPI instance is alive and executing its poll callback with a positive
/// RX budget. No other object accesses its GRO state until this borrow ends.
/// The owner has not called `napi_complete_done()` for this invocation.
pub struct Poll<'a> {
    raw: NonNull<bindings::napi_struct>,
    _scope: PhantomData<&'a mut bindings::napi_struct>,
}

impl Poll<'_> {
    /// Borrows the currently executing NAPI poll callback.
    ///
    /// # Safety
    ///
    /// `raw` must satisfy the invariants for the returned lifetime, which must
    /// end before completing or returning from the poll. Merely retaining a
    /// registered NAPI instance does not establish this exclusive poll context.
    pub unsafe fn from_raw<'a>(raw: *mut bindings::napi_struct) -> Poll<'a> {
        Poll {
            // SAFETY: An executing, live NAPI instance is non-null.
            raw: unsafe { NonNull::new_unchecked(raw) },
            _scope: PhantomData,
        }
    }

    /// Classifies Ethernet and transfers a packet to generic receive offload.
    ///
    /// The device must remain registered through this call. The networking core
    /// consumes the packet on success; parsing errors also consume the packet.
    pub fn receive_ethernet(&mut self, device: &Device, packet: SkBuff) -> Result {
        // SAFETY: `self.raw` is a live NAPI instance for the duration of this borrow.
        if unsafe { (*self.raw.as_ptr()).dev } != device.as_raw() {
            return Err(EINVAL);
        }
        let packet = device.prepare_ethernet(packet)?;
        // SAFETY: This borrow uniquely accesses active, positive-budget GRO.
        // The prepared packet has an Ethernet protocol and transfers ownership.
        unsafe { bindings::napi_gro_receive(self.raw.as_ptr(), packet.into_raw()) };
        Ok(())
    }
}
