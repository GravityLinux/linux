// SPDX-License-Identifier: GPL-2.0-only

//! Audited boundary between the C registration owner and generic Rust APIs.
//!
//! The C frontend retains registration, IRQ/work lifetime and state_lock. These
//! calls borrow live objects synchronously; they never retain a raw C pointer.

use core::{ptr, slice};
use kernel::{
    bindings, device,
    io::{io_project, Io},
    net::{cfg80211, napi, netdevice, skbuff::SkBuff},
    pci,
    prelude::*,
};

/// Driver-private snapshot, updated by C under the datapath lock.
/// The capacity is a software policy, not a firmware table limit.
#[repr(C)]
struct ReceiveFilter {
    addresses: [[u8; 6]; 64],
    count: u32,
    all: bool,
}

/// # Safety
/// C retains registration and holds its datapath lock through this call.
/// The frame range, filter snapshot, and out_skb slot are valid until return.
/// Returns zero with a live sk_buff in `*out_skb`, one on a filter miss, or a
/// negative errno.
#[no_mangle]
unsafe extern "C" fn centauri_linux_build_rx(
    frame: *const u8,
    bytes: usize,
    filter: *const ReceiveFilter,
    out_skb: *mut *mut bindings::sk_buff,
) -> i32 {
    let build = || -> Result<Option<SkBuff>> {
        if frame.is_null() || filter.is_null() || out_skb.is_null() || !(14..=2048).contains(&bytes)
        {
            return Err(EINVAL);
        }
        // SAFETY: The C caller owns this bounded frame range for the call.
        let frame = unsafe { slice::from_raw_parts(frame, bytes) };
        // SAFETY: C pins this snapshot under the datapath lock.
        let filter = unsafe { &*filter };
        let addresses = filter
            .addresses
            .get(..filter.count as usize)
            .ok_or(EINVAL)?;
        if frame[0] & 1 != 0
            && frame[..6] != [0xff; 6]
            && !filter.all
            && !addresses.iter().any(|address| address[..] == frame[..6])
        {
            return Ok(None);
        }
        // Two-byte headroom aligns the IP payload following the Ethernet header.
        Ok(Some(SkBuff::from_bytes(frame, 2, GFP_ATOMIC)?))
    };
    match build() {
        Ok(Some(packet)) => {
            // SAFETY: `out_skb` was validated non-null and is writable by C.
            unsafe { ptr::write(out_skb, packet.into_raw()) };
            0
        }
        Ok(None) => 1,
        Err(error) => error.to_errno(),
    }
}

/// # Safety
/// C retains registration and an active positive-budget NAPI poll (without
/// holding any driver spinlock). Ownership of `skb` is transferred into GRO.
#[no_mangle]
unsafe extern "C" fn centauri_linux_gro_deliver(
    device: *mut bindings::net_device,
    napi: *mut bindings::napi_struct,
    skb: *mut bindings::sk_buff,
) -> i32 {
    if skb.is_null() {
        return EINVAL.to_errno();
    }
    // SAFETY: Ownership of `skb` is transferred to this call; on validation
    // error, dropping `packet` frees it cleanly.
    let packet = unsafe { SkBuff::from_raw(skb) };
    if device.is_null() || napi.is_null() {
        return EINVAL.to_errno();
    }
    // SAFETY: The C caller owns registration through the active NAPI poll.
    let device = unsafe { netdevice::Device::from_raw(device) };
    // SAFETY: C invokes this only within its positive-budget NAPI poll.
    let mut poll = unsafe { napi::Poll::from_raw(napi) };
    poll.receive_ethernet(device, packet)
        .map_or_else(|error| error.to_errno(), |()| 0)
}

/// # Safety
/// The registered interface is held through this call. C has already removed
/// request from its state under state_lock and cancelled its timeout. This
/// transfers the SOLE scan-completion obligation, including on error paths.
#[no_mangle]
unsafe extern "C" fn centauri_linux_scan_done(
    wiphy: *mut bindings::wiphy,
    request: *mut bindings::cfg80211_scan_request,
    aborted: bool,
) {
    // SAFETY: Registration is live for the duration of this completion callback.
    let wiphy = unsafe { cfg80211::Wiphy::from_raw(wiphy) };
    // SAFETY: C transfers exclusive ownership of the completed scan request.
    let request = unsafe { cfg80211::ScanRequest::from_raw(wiphy, request) };
    request.complete(aborted);
}

/// # Safety
/// The interface and wiphy remain registered under C's state_lock. Any BSS
/// reference is transferred out of the C slot before this call. A non-null
/// BSSID has six bytes; each nonempty IE range is valid through return.
#[no_mangle]
unsafe extern "C" fn centauri_linux_connect_result(
    device: *mut bindings::net_device,
    wiphy: *mut bindings::wiphy,
    bssid: *const u8,
    bss: *mut bindings::cfg80211_bss,
    request_ie: *const u8,
    request_bytes: usize,
    status: u16,
) -> i32 {
    if device.is_null() || wiphy.is_null() || (request_bytes != 0 && request_ie.is_null()) {
        return EINVAL.to_errno();
    }
    // SAFETY: C retains the live registered netdevice throughout this callback.
    let device = unsafe { netdevice::Device::from_raw(device) };
    // SAFETY: C retains the live registered wiphy throughout this callback.
    let wiphy = unsafe { cfg80211::Wiphy::from_raw(wiphy) };
    let bss = if bss.is_null() {
        None
    } else {
        // SAFETY: C transfers one owned cfg80211_bss reference belonging to `wiphy`.
        Some(unsafe { cfg80211::Bss::from_raw(wiphy, bss) })
    };
    let bssid = if bssid.is_null() {
        None
    } else {
        // SAFETY: Non-null `bssid` points to 6 initialized MAC address bytes.
        Some(unsafe { &*bssid.cast::<[u8; 6]>() })
    };
    let request_ie = if request_bytes == 0 {
        &[]
    } else {
        // SAFETY: `request_ie` is non-null and valid for `request_bytes` bytes.
        unsafe { slice::from_raw_parts(request_ie, request_bytes) }
    };
    cfg80211::Interface::from_device(device)
        .and_then(|interface| {
            interface.connect_result(bssid, bss, request_ie, &[], status, GFP_KERNEL)
        })
        .map_or_else(|error| error.to_errno(), |()| 0)
}

/// # Safety
/// C retains the registered wireless interface and holds its state_lock.
#[no_mangle]
unsafe extern "C" fn centauri_linux_disconnected(
    device: *mut bindings::net_device,
    reason: u16,
    locally_generated: bool,
) {
    // SAFETY: The C owner retains the active registration through this call.
    let device = unsafe { netdevice::Device::from_raw(device) };
    if let Ok(interface) = cfg80211::Interface::from_device(device) {
        interface.disconnected(reason, &[], locally_generated, GFP_KERNEL);
    }
    device.carrier_off();
}

/// # Safety
/// C holds state_lock and registration; bssid points at six initialized bytes.
/// Firmware authorization and data-queue creation have already succeeded.
#[no_mangle]
unsafe extern "C" fn centauri_linux_link_ready(
    device: *mut bindings::net_device,
    bssid: *const u8,
) {
    // SAFETY: The registration and fixed address are held by C for this call.
    let device = unsafe { netdevice::Device::from_raw(device) };
    if let Ok(interface) = cfg80211::Interface::from_device(device) {
        // SAFETY: Non-null `bssid` points to 6 initialized MAC address bytes.
        let bssid = unsafe { &*bssid.cast::<[u8; 6]>() };
        interface.port_authorized(bssid, GFP_KERNEL);
        device.carrier_on();
        device.wake_queue();
    }
}

/// # Safety
/// C retains its OWN bound PCI function and serializes configuration/state
/// access. This must not be used to invent a bound scope for an unbound peer.
/// value points at one initialized, writable u32 for this call.
#[no_mangle]
unsafe extern "C" fn centauri_linux_config(
    device: *mut bindings::device,
    offset: u16,
    value: *mut u32,
    write: bool,
) -> i32 {
    let access = || -> Result {
        if device.is_null() || value.is_null() || offset & 3 != 0 {
            return Err(EINVAL);
        }
        // SAFETY: C owns this function's bound scope through the call.
        let device = unsafe { device::Device::<device::Normal>::from_raw(device).as_bound() };
        let device: &pci::Device<device::Bound> = device.try_into()?;
        let view = device.config_space_extended()?;
        let words: pci::ConfigSpace<'_, [u32; 1024]> = view.try_cast()?;
        let register: pci::ConfigSpace<'_, u32> =
            io_project!(words, [try: usize::from(offset >> 2)]);
        if write {
            // SAFETY: C supplied a live initialized value slot.
            register.write_config(unsafe { ptr::read(value) })
        } else {
            // SAFETY: C supplied a live writable value slot.
            unsafe { ptr::write(value, register.read_config()?) };
            Ok(())
        }
    };
    access().map_or_else(|error| error.to_errno(), |()| 0)
}
