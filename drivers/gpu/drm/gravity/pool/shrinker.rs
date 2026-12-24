// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Memory shrinker for the backing pages of idle VMs' evictable kernel pools.
//!
//! The policy lives in [`MmuManager::shrink_count`] and
//! [`MmuManager::shrink_scan`]; this is the `struct shrinker` registration.

use core::ptr::NonNull;

use kernel::{
    bindings,
    ffi::c_ulong,
    prelude::*, //
};

use crate::mmu::MmuManager;

/// A `struct shrinker`, unregistered and freed on drop.
pub(crate) struct PoolShrinker(NonNull<bindings::shrinker>);

// SAFETY: The shrinker core serializes access to the `struct shrinker`; this
// handle is only used to register and free it.
unsafe impl Send for PoolShrinker {}
// SAFETY: As above.
unsafe impl Sync for PoolShrinker {}

impl PoolShrinker {
    /// Allocate the shrinker without registering it.
    pub(crate) fn new() -> Result<Self> {
        // SAFETY: `shrinker_alloc` takes a flags word and a NUL-terminated
        // format string without conversions, and returns NULL on failure.
        let ptr = unsafe { bindings::shrinker_alloc(0, c"drm-gravity-pool".as_char_ptr()) };
        Ok(Self(NonNull::new(ptr).ok_or(ENOMEM)?))
    }

    /// Start reclaiming from `mmu`. Call once.
    ///
    /// # Safety
    ///
    /// `mmu` must not move and must outlive `self`.
    pub(crate) unsafe fn register(&self, mmu: &MmuManager<'_>) {
        let shrinker = self.0.as_ptr();
        // SAFETY: `shrinker` came from `shrinker_alloc` and is not registered
        // yet, so nothing else accesses it.
        unsafe {
            (*shrinker).count_objects = Some(Self::count);
            (*shrinker).scan_objects = Some(Self::scan);
            (*shrinker).private_data = core::ptr::from_ref(mmu).cast_mut().cast();
            bindings::shrinker_register(shrinker);
        }
    }

    unsafe extern "C" fn count(
        shrinker: *mut bindings::shrinker,
        _sc: *mut bindings::shrink_control,
    ) -> c_ulong {
        // SAFETY: `private_data` is the `MmuManager` passed to `register`,
        // which outlives the registered shrinker.
        let mmu = unsafe { &*(*shrinker).private_data.cast::<MmuManager<'_>>() };
        mmu.shrink_count() as c_ulong
    }

    unsafe extern "C" fn scan(
        shrinker: *mut bindings::shrinker,
        sc: *mut bindings::shrink_control,
    ) -> c_ulong {
        // SAFETY: As in `count`; `sc` is valid for the duration of the call.
        let (mmu, nr_to_scan) = unsafe {
            (
                &*(*shrinker).private_data.cast::<MmuManager<'_>>(),
                (*sc).nr_to_scan,
            )
        };
        match mmu.shrink_scan(nr_to_scan as u64) {
            // `SHRINK_STOP`: nothing could be freed (all VMs busy or locks contended).
            0 => c_ulong::MAX,
            freed => freed as c_ulong,
        }
    }
}

impl Drop for PoolShrinker {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from `shrinker_alloc`. `shrinker_free` handles
        // both the registered and the unregistered state and waits for running
        // callbacks before it returns.
        unsafe { bindings::shrinker_free(self.0.as_ptr()) };
    }
}
