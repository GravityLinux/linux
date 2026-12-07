// SPDX-License-Identifier: GPL-2.0-only

//! cfg80211 completion reporting with explicit request and BSS ownership.
//!
//! Registration and callback locking remain with the C frontend. No callback
//! receives exclusive driver state merely because cfg80211 invoked it.

use super::netdevice;
use crate::{alloc::Flags, bindings, prelude::*, types::Opaque};
use core::{marker::PhantomData, mem::ManuallyDrop, ptr::NonNull};

/// A registered wiphy borrowed from its registration owner.
#[repr(transparent)]
pub struct Wiphy(Opaque<bindings::wiphy>);

impl Wiphy {
    /// Borrows a registered wiphy for the caller's active scope.
    ///
    /// # Safety
    ///
    /// `raw` must remain allocated and registered for the returned lifetime;
    /// the owner must synchronize callbacks against teardown. This acquires no
    /// wiphy, RTNL or netdev instance lock and grants no driver-data access.
    pub unsafe fn from_raw<'a>(raw: *mut bindings::wiphy) -> &'a Self {
        // SAFETY: The transparent wrapper and lifetime follow the contract.
        unsafe { &*raw.cast() }
    }

    fn as_raw(&self) -> *mut bindings::wiphy {
        self.0.get()
    }
}

/// An owned BSS reference tied to the wiphy that must release it.
pub struct Bss<'a> {
    raw: NonNull<bindings::cfg80211_bss>,
    wiphy: &'a Wiphy,
}

impl<'a> Bss<'a> {
    /// Takes one reference obtained from cfg80211_get_bss/inform_bss.
    ///
    /// # Safety
    ///
    /// `raw` must be a live BSS reference for `wiphy`. The caller transfers
    /// that reference and must neither release nor transfer it again.
    pub unsafe fn from_raw(wiphy: &'a Wiphy, raw: *mut bindings::cfg80211_bss) -> Self {
        Self {
            // SAFETY: A live BSS reference is non-null.
            raw: unsafe { NonNull::new_unchecked(raw) },
            wiphy,
        }
    }

    fn into_raw(self) -> *mut bindings::cfg80211_bss {
        ManuallyDrop::new(self).raw.as_ptr()
    }
}

impl Drop for Bss<'_> {
    fn drop(&mut self) {
        // SAFETY: This object owns one live BSS reference from this wiphy.
        unsafe { bindings::cfg80211_put_bss(self.wiphy.as_raw(), self.raw.as_ptr()) };
    }
}

/// Exactly one scan completion obligation within a registered wiphy scope.
///
/// The asynchronous owner must remove the request from its state under its
/// state lock BEFORE transferring it here. This is not a second owner beside
/// a C timeout or unregister handler. Dropping an unfinished token aborts it.
pub struct ScanRequest<'a> {
    raw: NonNull<bindings::cfg80211_scan_request>,
    _scope: PhantomData<&'a Wiphy>,
}

impl<'a> ScanRequest<'a> {
    /// Takes the sole completion obligation from the registration owner.
    ///
    /// # Safety
    ///
    /// `raw` must be an accepted, outstanding scan on `wiphy`. All other paths
    /// must already have relinquished completion ownership under the frontend's
    /// lock. The caller guarantees the registration lives for the token's scope.
    pub unsafe fn from_raw(_wiphy: &'a Wiphy, raw: *mut bindings::cfg80211_scan_request) -> Self {
        Self {
            // SAFETY: An outstanding request is non-null and valid.
            raw: unsafe { NonNull::new_unchecked(raw) },
            _scope: PhantomData,
        }
    }

    /// Completes this request, consuming the completion obligation.
    pub fn complete(self, aborted: bool) {
        let raw = ManuallyDrop::new(self).raw.as_ptr();
        let mut info = bindings::cfg80211_scan_info {
            aborted,
            ..Default::default()
        };
        // SAFETY: This token owns the sole completion obligation. cfg80211
        // copies info during the call and releases the request afterwards.
        unsafe { bindings::cfg80211_scan_done(raw, &mut info) };
    }
}

impl Drop for ScanRequest<'_> {
    fn drop(&mut self) {
        let mut info = bindings::cfg80211_scan_info {
            aborted: true,
            ..Default::default()
        };
        // SAFETY: The outstanding completion obligation has not been transferred.
        unsafe { bindings::cfg80211_scan_done(self.raw.as_ptr(), &mut info) };
    }
}

/// A wireless interface borrowed from a live registered netdev.
pub struct Interface<'a> {
    device: &'a netdevice::Device,
    wiphy: &'a Wiphy,
}

impl<'a> Interface<'a> {
    /// Obtains wireless metadata without implying any callback lock ownership.
    pub fn from_device(device: &'a netdevice::Device) -> Result<Self> {
        // SAFETY: Registration keeps the netdev's wireless metadata valid.
        let wdev = unsafe { (*device.as_raw()).ieee80211_ptr };
        if wdev.is_null() {
            return Err(ENODEV);
        }
        // SAFETY: A registered wireless netdev has a live wireless_dev/wiphy.
        let raw = unsafe { (*wdev).wiphy };
        if raw.is_null() {
            return Err(ENODEV);
        }
        Ok(Self {
            device,
            // SAFETY: Wireless metadata lives for the registered netdev borrow.
            wiphy: unsafe { Wiphy::from_raw(raw) },
        })
    }

    /// Reports a connection result, transferring any held BSS reference.
    ///
    /// IEs are borrowed only during this call; cfg80211 makes its own copy.
    pub fn connect_result(
        &self,
        bssid: Option<&[u8; 6]>,
        bss: Option<Bss<'_>>,
        request_ie: &[u8],
        response_ie: &[u8],
        status: u16,
        flags: Flags,
    ) -> Result {
        if bss
            .as_ref()
            .is_some_and(|bss| !core::ptr::eq(bss.wiphy, self.wiphy))
        {
            return Err(EINVAL);
        }
        let bss = bss.map_or(core::ptr::null_mut(), Bss::into_raw);
        let bssid = bssid.map_or(core::ptr::null(), |address| address.as_ptr());
        let request_ie_ptr = if request_ie.is_empty() {
            core::ptr::null()
        } else {
            request_ie.as_ptr()
        };
        let response_ie_ptr = if response_ie.is_empty() {
            core::ptr::null()
        } else {
            response_ie.as_ptr()
        };
        // SAFETY: The registered interface is live, byte slices are bounded,
        // empty slices pass NULL, and the optional BSS reference is transferred once.
        unsafe {
            bindings::cfg80211_connect_bss(
                self.device.as_raw(),
                bssid,
                bss,
                request_ie_ptr,
                request_ie.len(),
                response_ie_ptr,
                response_ie.len(),
                status,
                flags.as_raw(),
            )
        };
        Ok(())
    }

    /// Reports disconnection, retaining neither the IE buffer nor its pointers.
    pub fn disconnected(&self, reason: u16, ie: &[u8], locally_generated: bool, flags: Flags) {
        let ie_ptr = if ie.is_empty() {
            core::ptr::null()
        } else {
            ie.as_ptr()
        };
        // SAFETY: The registered wireless interface and IE buffer (or NULL when empty) are valid.
        unsafe {
            bindings::cfg80211_disconnected(
                self.device.as_raw(),
                reason,
                ie_ptr,
                ie.len(),
                locally_generated,
                flags.as_raw(),
            )
        };
    }

    /// Reports that firmware has authorized the controlled port for this peer.
    pub fn port_authorized(&self, bssid: &[u8; 6], flags: Flags) {
        // SAFETY: The registered wireless interface and fixed MAC address are valid.
        unsafe {
            bindings::cfg80211_port_authorized(
                self.device.as_raw(),
                bssid.as_ptr(),
                core::ptr::null(),
                0,
                flags.as_raw(),
            )
        };
    }
}
