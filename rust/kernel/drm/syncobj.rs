// SPDX-License-Identifier: GPL-2.0 OR MIT

//! DRM Sync Objects
//!
//! C header: [`include/drm/drm_syncobj.h`](../../../../include/drm/drm_syncobj.h)

use crate::{
    bindings,
    dma_buf::dma_fence as dma_buf_fence,
    dma_fence::*,
    drm,
    error::Result,
    prelude::*,
    sync::aref::ARef, //
};

/// A DRM Sync Object
///
/// # Invariants
/// ptr is a valid pointer to a drm_syncobj and we own a reference to it.
pub struct SyncObj {
    ptr: *mut bindings::drm_syncobj,
}

impl SyncObj {
    /// Looks up a sync object by its handle for a given `File`.
    pub fn lookup_handle<T: drm::file::DriverFile>(
        file: &drm::File<T>,
        handle: u32,
    ) -> Result<SyncObj> {
        // SAFETY: The arguments are all valid per the type invariants.
        let ptr = unsafe { bindings::drm_syncobj_find(file.as_raw() as *mut _, handle) };

        if ptr.is_null() {
            Err(ENOENT)
        } else {
            Ok(SyncObj { ptr })
        }
    }

    /// Resolve a binary fence or an existing point on a timeline.
    pub fn find_fence<T: drm::file::DriverFile>(
        file: &drm::File<T>,
        handle: u32,
        point: u64,
    ) -> Result<Fence> {
        let mut fence = core::ptr::null_mut();
        // SAFETY: The file and output pointer are valid. With flags zero this
        // lookup does not wait for userspace to make the point available.
        crate::error::to_result(unsafe {
            bindings::drm_syncobj_find_fence(file.as_raw(), handle, point, 0, &mut fence)
        })?;
        // SAFETY: A successful lookup returns one owned fence reference.
        Ok(unsafe { Fence::from_raw(fence) })
    }

    /// Returns the DMA fence associated with this sync object, if any.
    pub fn fence_get(&self) -> Option<Fence> {
        // SAFETY: self.ptr is always valid
        let fence = unsafe { bindings::drm_syncobj_fence_get(self.ptr) };
        if fence.is_null() {
            None
        } else {
            // SAFETY: The pointer is non-NULL and drm_syncobj_fence_get acquired an
            // additional reference.
            Some(unsafe { Fence::from_raw(fence) })
        }
    }

    /// Replaces the DMA fence with a new one, or removes it if fence is None.
    pub fn replace_fence(&self, fence: Option<&Fence>) {
        // SAFETY: All arguments should be valid per the respective type invariants.
        unsafe {
            bindings::drm_syncobj_replace_fence(
                self.ptr,
                fence.map_or(core::ptr::null_mut(), |a| a.raw()),
            )
        };
    }

    /// Adds a new timeline point to the syncobj.
    pub fn add_point(&self, chain: FenceChain, fence: &Fence, point: u64) {
        // SAFETY: All arguments should be valid per the respective type invariants.
        // This takes over the FenceChain ownership.
        unsafe { bindings::drm_syncobj_add_point(self.ptr, chain.into_raw(), fence.raw(), point) };
    }

    /// Return the current [`dma_buf_fence::Fence`] attached to this syncobj, if any.
    pub fn dma_fence_get(&self) -> Option<ARef<dma_buf_fence::Fence>> {
        // SAFETY: `self.ptr` is valid per type invariants.
        let fence = unsafe { bindings::drm_syncobj_fence_get(self.ptr) };
        if fence.is_null() {
            None
        } else {
            // SAFETY: `drm_syncobj_fence_get` returns an owned reference.
            Some(unsafe { ARef::from_raw(core::ptr::NonNull::new_unchecked(fence.cast())) })
        }
    }

    /// Resolve a binary fence or an existing timeline point as a [`dma_buf_fence::Fence`].
    pub fn find_dma_fence<T: drm::file::DriverFile>(
        file: &drm::File<T>,
        handle: u32,
        point: u64,
    ) -> Result<ARef<dma_buf_fence::Fence>> {
        let mut fence = core::ptr::null_mut();
        // SAFETY: The file and output pointer are valid. With flags zero this
        // lookup does not wait for userspace to make the point available.
        crate::error::to_result(unsafe {
            bindings::drm_syncobj_find_fence(file.as_raw(), handle, point, 0, &mut fence)
        })?;
        // SAFETY: `drm_syncobj_find_fence` returns one owned reference on success.
        Ok(unsafe { ARef::from_raw(core::ptr::NonNull::new_unchecked(fence.cast())) })
    }

    /// Replace the syncobj's fence with a [`dma_buf_fence::Fence`] (or clear if `None`).
    pub fn replace_dma_fence(&self, fence: Option<&dma_buf_fence::Fence>) {
        // SAFETY: `self.ptr` and `fence` are valid per type invariants.
        unsafe {
            bindings::drm_syncobj_replace_fence(
                self.ptr,
                fence.map_or(core::ptr::null_mut(), |f| f.as_raw()),
            )
        };
    }

    /// Add a new timeline point backed by a [`dma_buf_fence::Fence`].
    pub fn add_dma_point(&self, chain: FenceChain, fence: &dma_buf_fence::Fence, point: u64) {
        // SAFETY: `self.ptr`, `chain`, and `fence` are valid per type invariants.
        unsafe {
            bindings::drm_syncobj_add_point(self.ptr, chain.into_raw(), fence.as_raw(), point)
        };
    }
}

impl Drop for SyncObj {
    fn drop(&mut self) {
        // SAFETY: We own a reference to this syncobj.
        unsafe { bindings::drm_syncobj_put(self.ptr) };
    }
}

impl Clone for SyncObj {
    fn clone(&self) -> Self {
        // SAFETY: `ptr` is valid per the type invariant and we own a reference to it.
        unsafe { bindings::drm_syncobj_get(self.ptr) };
        SyncObj { ptr: self.ptr }
    }
}

// SAFETY: drm_syncobj operations are internally locked.
unsafe impl Sync for SyncObj {}
// SAFETY: drm_syncobj operations are internally locked.
unsafe impl Send for SyncObj {}
