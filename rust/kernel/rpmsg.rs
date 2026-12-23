// SPDX-License-Identifier: GPL-2.0-or-later

//! RPMSG character-device host abstractions.
//!
//! Provides a safe wrapper around `rpmsg_chrdev_eptdev_create()` and
//! `rpmsg_chrdev_eptdev_destroy()` so Rust transport drivers can expose
//! dynamically discovered endpoints as `/dev/rpmsg*` character devices.

use core::{
    cell::UnsafeCell,
    marker::PhantomPinned,
    mem::MaybeUninit,
    pin::Pin,
    ptr,
    slice, //
};

use crate::{
    bindings,
    device,
    error::to_result,
    ffi::{
        c_int,
        c_void, //
    },
    prelude::*,
    sync::{
        aref::ARef,
        Arc, //
    }, //
};

/// Handle used by a transport driver to deliver inbound packets to `rpmsg_char`.
///
/// The handle is valid for the lifetime of the corresponding `EndpointOps`
/// instance (between `create()` and `Drop`).
pub struct RxSender {
    rpdev: *mut bindings::rpmsg_device,
    cb: bindings::rpmsg_rx_cb_t,
    priv_: *mut c_void,
    addr: u32,
}

// SAFETY: `rpmsg_char`'s `rpmsg_ept_cb` synchronizes internally with a spinlock
// and only reads the provided payload slice into a newly allocated `sk_buff`.
unsafe impl Send for RxSender {}
// SAFETY: Same as `Send`; concurrent deliveries serialize on `eptdev->queue_lock`.
unsafe impl Sync for RxSender {}

impl RxSender {
    /// Deliver an inbound packet to userspace readers on `/dev/rpmsg*`.
    pub fn deliver(&self, data: &[u8]) {
        let Some(cb) = self.cb else {
            return;
        };
        let Ok(len) = c_int::try_from(data.len()) else {
            return;
        };
        // SAFETY: `rpdev` and `priv_` remain valid while the endpoint is alive
        // (`rpmsg_char` destroys the endpoint before tearing down `eptdev`),
        // and `rpmsg_ept_cb` only reads `len` bytes from `data`.
        unsafe {
            cb(
                self.rpdev,
                data.as_ptr().cast_mut().cast(),
                len,
                self.priv_,
                self.addr,
            );
        }
    }
}

/// Operations implemented by an open `/dev/rpmsg*` endpoint instance.
pub trait EndpointOps: Send + Sync + Sized + 'static {
    /// Shared transport host context passed to `create()`.
    type Context: Send + Sync + 'static;

    /// Called when userspace opens `/dev/rpmsg*` for `(src, dst)`.
    fn create(ctx: &Arc<Self::Context>, src: u32, dst: u32, rx: RxSender) -> Result<Arc<Self>>;

    /// Called when userspace writes a message to `/dev/rpmsg*`.
    fn send(&self, data: &[u8], atomic: bool) -> Result;

    /// Return the maximum message size accepted by `send()`.
    fn mtu(&self) -> Result<usize>;
}

#[repr(C)]
struct RustEndpoint<T: EndpointOps> {
    raw: bindings::rpmsg_endpoint,
    inner: Arc<T>,
}

/// Host controller that registers `/dev/rpmsg*` character devices for a transport.
#[repr(C)]
pub struct ChrdevHost<T: EndpointOps> {
    rpdev: UnsafeCell<bindings::rpmsg_device>,
    parent: ARef<device::Device>,
    ctx: Arc<T::Context>,
    _pin: PhantomPinned,
}

// SAFETY: `ChrdevHost` is pinned in memory and only accessed via synchronized
// `rpmsg_char` callbacks and its `Arc<T::Context>`.
unsafe impl<T: EndpointOps> Send for ChrdevHost<T> {}
// SAFETY: All interior mutation goes through `rpmsg_char` / `T::Context`.
unsafe impl<T: EndpointOps> Sync for ChrdevHost<T> {}

impl<T: EndpointOps> ChrdevHost<T> {
    const DEVICE_OPS: bindings::rpmsg_device_ops = bindings::rpmsg_device_ops {
        create_channel: None,
        release_channel: None,
        create_ept: Some(Self::create_ept_cb),
        announce_create: None,
        announce_destroy: None,
    };

    const ENDPOINT_OPS: bindings::rpmsg_endpoint_ops = bindings::rpmsg_endpoint_ops {
        destroy_ept: Some(Self::destroy_ept_cb),
        send: Some(Self::send_cb),
        sendto: Some(Self::sendto_cb),
        trysend: Some(Self::trysend_cb),
        trysendto: Some(Self::trysendto_cb),
        poll: None,
        set_flow_control: None,
        get_mtu: Some(Self::get_mtu_cb),
    };

    /// Allocate a pinned `ChrdevHost` parented to `parent`.
    pub fn new(parent: ARef<device::Device>, ctx: Arc<T::Context>) -> Result<Pin<KBox<Self>>> {
        // SAFETY: `rpmsg_device` is zero-initialized and populated below.
        let mut rpdev: bindings::rpmsg_device = unsafe { MaybeUninit::zeroed().assume_init() };
        rpdev.ops = &Self::DEVICE_OPS;
        rpdev.dev.parent = parent.as_raw();

        let boxed = KBox::new(
            Self {
                rpdev: UnsafeCell::new(rpdev),
                parent,
                ctx,
                _pin: PhantomPinned,
            },
            GFP_KERNEL,
        )?;
        Ok(Pin::from(boxed))
    }

    /// Expose a `/dev/rpmsg*` character device with the given channel name and addresses.
    pub fn create_eptdev(self: Pin<&Self>, name: &str, src: u32, dst: u32) -> Result {
        // SAFETY: `rpmsg_channel_info` is a plain C struct.
        let mut chinfo: bindings::rpmsg_channel_info =
            unsafe { MaybeUninit::zeroed().assume_init() };
        let bytes = name.as_bytes();
        let copy_len = bytes.len().min(chinfo.name.len().saturating_sub(1));
        for (dst_b, &src_b) in chinfo.name[..copy_len].iter_mut().zip(&bytes[..copy_len]) {
            *dst_b = src_b as crate::ffi::c_char;
        }
        chinfo.src = src;
        chinfo.dst = dst;

        // SAFETY: `self` is pinned, `rpdev` is valid for the lifetime of `self`,
        // and `Drop` destroys all child `rpmsg_eptdev` instances before freeing `self`.
        to_result(unsafe {
            bindings::rpmsg_chrdev_eptdev_create(self.rpdev.get(), self.parent.as_raw(), chinfo)
        })
    }

    extern "C" fn create_ept_cb(
        rpdev: *mut bindings::rpmsg_device,
        cb: bindings::rpmsg_rx_cb_t,
        priv_: *mut c_void,
        chinfo: bindings::rpmsg_channel_info,
    ) -> *mut bindings::rpmsg_endpoint {
        // SAFETY: `rpdev` is the first field of `ChrdevHost<T>` (`#[repr(C)]`).
        let host = unsafe { &*rpdev.cast::<Self>() };

        let rx = RxSender {
            rpdev,
            cb,
            priv_,
            addr: chinfo.src,
        };

        let inner = match T::create(&host.ctx, chinfo.src, chinfo.dst, rx) {
            Ok(inner) => inner,
            Err(_) => return ptr::null_mut(),
        };

        // SAFETY: `rpmsg_endpoint` is zero-initialized and populated below.
        let mut raw: bindings::rpmsg_endpoint = unsafe { MaybeUninit::zeroed().assume_init() };
        raw.rpdev = rpdev;
        raw.refcount.refcount.refs.counter = 1;
        raw.cb = cb;
        raw.priv_ = priv_;
        raw.ops = &Self::ENDPOINT_OPS;
        raw.addr = chinfo.src;

        let Ok(mut ep) = KBox::new(RustEndpoint { raw, inner }, GFP_KERNEL) else {
            return ptr::null_mut();
        };

        // SAFETY: Static lock class key initialized once and never moved.
        static CB_LOCK_KEY: crate::sync::LockClassKey =
            unsafe { crate::sync::LockClassKey::new_static() };
        // SAFETY: Initialize `cb_lock` in place with the static lock class key.
        unsafe {
            bindings::__mutex_init(
                &raw mut ep.raw.cb_lock,
                c"rpmsg_ept_cb_lock".as_ptr().cast(),
                CB_LOCK_KEY.as_ptr(),
            );
        }

        let ep_ptr = KBox::into_raw(ep);
        // SAFETY: `raw` is the first field of `RustEndpoint<T>` (`#[repr(C)]`).
        ep_ptr.cast::<bindings::rpmsg_endpoint>()
    }

    extern "C" fn destroy_ept_cb(ept: *mut bindings::rpmsg_endpoint) {
        if ept.is_null() {
            return;
        }
        // SAFETY: `ept` was created by `create_ept_cb` via `KBox::into_raw`.
        unsafe {
            drop(KBox::from_raw(ept.cast::<RustEndpoint<T>>()));
        }
    }

    fn send_common(
        ept: *mut bindings::rpmsg_endpoint,
        data: *const c_void,
        len: c_int,
        atomic: bool,
    ) -> c_int {
        if ept.is_null() || data.is_null() || len < 0 {
            return EINVAL.to_errno();
        }
        // SAFETY: `ept` is a valid `RustEndpoint<T>` while open in `rpmsg_char`,
        // and `data` points to `len` readable bytes.
        let ep = unsafe { &*ept.cast::<RustEndpoint<T>>() };
        let bytes = unsafe { slice::from_raw_parts(data.cast::<u8>(), len as usize) };

        match ep.inner.send(bytes, atomic) {
            Ok(()) => 0,
            Err(e) => e.to_errno(),
        }
    }

    extern "C" fn send_cb(
        ept: *mut bindings::rpmsg_endpoint,
        data: *const c_void,
        len: c_int,
    ) -> c_int {
        Self::send_common(ept, data, len, false)
    }

    extern "C" fn sendto_cb(
        ept: *mut bindings::rpmsg_endpoint,
        data: *const c_void,
        len: c_int,
        _dst: u32,
    ) -> c_int {
        Self::send_common(ept, data, len, false)
    }

    extern "C" fn trysend_cb(
        ept: *mut bindings::rpmsg_endpoint,
        data: *const c_void,
        len: c_int,
    ) -> c_int {
        Self::send_common(ept, data, len, true)
    }

    extern "C" fn trysendto_cb(
        ept: *mut bindings::rpmsg_endpoint,
        data: *const c_void,
        len: c_int,
        _dst: u32,
    ) -> c_int {
        Self::send_common(ept, data, len, true)
    }

    extern "C" fn get_mtu_cb(ept: *mut bindings::rpmsg_endpoint) -> isize {
        if ept.is_null() {
            return EINVAL.to_errno() as isize;
        }
        // SAFETY: `ept` is a valid `RustEndpoint<T>` while open in `rpmsg_char`.
        let ep = unsafe { &*ept.cast::<RustEndpoint<T>>() };
        match ep.inner.mtu() {
            Ok(mtu) => mtu as isize,
            Err(e) => e.to_errno() as isize,
        }
    }
}

impl<T: EndpointOps> Drop for ChrdevHost<T> {
    fn drop(&mut self) {
        // SAFETY: Tears down all child `rpmsg_eptdev` devices created under
        // `self.parent`, invoking `destroy_ept_cb` on any open endpoints before
        // `self.rpdev` is freed.
        unsafe {
            bindings::device_for_each_child(
                self.parent.as_raw(),
                ptr::null_mut(),
                Some(bindings::rpmsg_chrdev_eptdev_destroy),
            );
        }
    }
}
