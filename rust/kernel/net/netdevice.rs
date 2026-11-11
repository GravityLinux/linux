// SPDX-License-Identifier: GPL-2.0-only

//! Scoped network-device operations for packet and link handling.
//!
//! This does not register devices or select their control-callback locking.
//! It neither assumes RTNL serialization nor opts cfg80211 into netdev instance
//! locking. Registration, wiphy locks and callback lifetime remain with the owner.

use super::skbuff::{DropReason, SkBuff};
use crate::{bindings, prelude::*, types::Opaque};

/// Result of passing an owned packet to the receive backlog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiveResult {
    /// The networking core accepted ownership for receive processing.
    Accepted,
    /// The networking core consumed and dropped the packet.
    Dropped,
}

/// A registered network device borrowed from its registration owner.
///
/// # Invariants
///
/// The C device remains allocated and registered for every Rust borrow. Its
/// queues are initialized and receive work is synchronized against teardown.
/// A shared reference implies no exclusive access to driver-private state.
#[repr(transparent)]
pub struct Device(Opaque<bindings::net_device>);

// SAFETY: Carrier/queue operations provide their own synchronization. Receive
// takes packet ownership and relies on the registered-device lifetime.
unsafe impl Sync for Device {}

impl Device {
    /// Borrows a C-registered device within its owner's active scope.
    ///
    /// # Safety
    ///
    /// `raw` must satisfy the type invariants for the entire returned lifetime.
    /// An allocation reference alone is insufficient: the caller must prevent
    /// unregister until the borrow ends and synchronize receive work with stop.
    /// This acquires neither RTNL nor a wiphy lock.
    pub unsafe fn from_raw<'a>(raw: *mut bindings::net_device) -> &'a Self {
        // SAFETY: Device is transparent and the caller guarantees validity.
        unsafe { &*raw.cast() }
    }

    pub(crate) fn as_raw(&self) -> *mut bindings::net_device {
        self.0.get()
    }

    /// Marks the link as available; does not open the device or authorize keys.
    pub fn carrier_on(&self) {
        // SAFETY: The registered device is live for this borrow.
        unsafe { bindings::netif_carrier_on(self.as_raw()) };
    }

    /// Marks the link as unavailable.
    pub fn carrier_off(&self) {
        // SAFETY: The registered device is live for this borrow.
        unsafe { bindings::netif_carrier_off(self.as_raw()) };
    }

    /// Stops queue zero without waiting for an in-flight transmit callback.
    pub fn stop_queue(&self) {
        // SAFETY: The registered device has initialized transmit queues.
        unsafe { bindings::netif_stop_queue(self.as_raw()) };
    }

    /// Wakes queue zero when descriptor space becomes available.
    pub fn wake_queue(&self) {
        // SAFETY: The registered device has initialized transmit queues.
        unsafe { bindings::netif_wake_queue(self.as_raw()) };
    }

    /// Checks and classifies an owned Ethernet packet before enqueueing it.
    ///
    /// On success the caller retains packet ownership. On error this consumes
    /// and drops the packet.
    pub(crate) fn prepare_ethernet(&self, packet: SkBuff) -> Result<SkBuff> {
        let skb = packet.skb_header();
        // SAFETY: The exclusively owned header is stable; Linux guarantees
        // data_len <= len, irrespective of payload sharing.
        let linear = unsafe { (*skb).len - (*skb).data_len };
        if linear < bindings::ETH_HLEN {
            packet.drop_with_reason(DropReason::TOO_SMALL);
            return Err(EINVAL);
        }
        // Ethernet address helpers require at least u16 alignment even though
        // packet byte slices and an arbitrary reserved headroom need not have it.
        // SAFETY: The exclusively owned header has a valid linear data pointer.
        let data = unsafe { (*skb).data };
        if !data.addr().is_multiple_of(core::mem::align_of::<u16>()) {
            packet.drop_with_reason(DropReason::NOT_SPECIFIED);
            return Err(EINVAL);
        }
        // SAFETY: The packet has a complete, aligned Ethernet header.
        unsafe {
            let protocol = bindings::eth_type_trans(skb, self.as_raw());
            bindings::skb_set_protocol(skb, protocol);
        }
        Ok(packet)
    }

    /// Classifies Ethernet and transfers the packet to the receive backlog.
    /// This consumes the packet, including on error.
    pub fn receive_ethernet(&self, packet: SkBuff) -> Result<ReceiveResult> {
        let packet = self.prepare_ethernet(packet)?;
        // SAFETY: The packet is classified and the device remains registered.
        let result = unsafe { bindings::netif_rx(packet.into_raw()) };
        Ok(if result == bindings::NET_RX_SUCCESS as i32 {
            ReceiveResult::Accepted
        } else {
            ReceiveResult::Dropped
        })
    }
}
