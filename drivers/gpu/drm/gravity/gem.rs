// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! GEM buffer objects built directly on [`kernel::drm::gem::shmem`].

use core::sync::atomic::{
    AtomicU64,
    Ordering, //
};

use kernel::{
    drm::{
        self,
        gem::{
            self,
            shmem,
            BaseObject,
            IntoGEMObject, //
        }, //
    },
    prelude::*,
    sync::aref::ARef,
    uapi, //
};

use crate::{
    driver::{
        GravityDrmDevice,
        GravityDrmDriver, //
    },
    hw::regs::uat, //
};

/// Allowed `DRM_ASAHI_GEM_CREATE` flag bits.
pub(crate) const ALLOWED_GEM_FLAGS: u32 = uapi::drm_asahi_gem_flags_DRM_ASAHI_GEM_WRITEBACK
    | uapi::drm_asahi_gem_flags_DRM_ASAHI_GEM_VM_PRIVATE;

/// Driver-private metadata attached to each Gravity GEM buffer object.
#[pin_data]
pub(crate) struct BoData {
    flags: u32,
    private_vm_id: Option<u32>,
}

impl BoData {
    /// Raw creation flags from `DRM_IOCTL_ASAHI_GEM_CREATE`.
    #[inline]
    #[expect(dead_code)]
    pub(crate) fn flags(&self) -> u32 {
        self.flags
    }

    /// Owning VM ID when created with `DRM_ASAHI_GEM_VM_PRIVATE`.
    #[inline]
    pub(crate) fn private_vm_id(&self) -> Option<u32> {
        self.private_vm_id
    }
}

/// Creation arguments for [`BoData`].
pub(crate) struct BoCreateArgs {
    pub(crate) flags: u32,
    pub(crate) private_vm_id: Option<u32>,
}

#[vtable]
impl gem::DriverObject for BoData {
    type Driver = GravityDrmDriver;
    type Args = BoCreateArgs;

    fn new(_dev: &GravityDrmDevice, _size: usize, args: BoCreateArgs) -> impl PinInit<Self, Error> {
        try_pin_init!(Self {
            flags: args.flags,
            private_vm_id: args.private_vm_id,
        })
    }

    fn create_imported(_dev: &GravityDrmDevice, _size: usize) -> impl PinInit<Self, Error> {
        try_pin_init!(Self {
            flags: 0,
            private_vm_id: None,
        })
    }

    fn close(obj: &Bo, file: &drm::File<crate::file::GravityFile>) {
        let inner = file.inner();
        if let Some(guard) = inner.drm_dev().registration_guard() {
            guard.registration_data_with(|data| {
                let _ = data.mmu.unbind_bo_for_file(inner.file_id(), obj);
            });
        };
    }

    fn export(obj: &Bo, flags: u32) -> Result<gem::DmaBuf<Bo>> {
        if obj.private_vm_id().is_some() {
            return Err(EPERM);
        }
        let dmabuf = obj.prime_export(flags)?;
        EXPORT_GEN.fetch_add(1, Ordering::Release);
        Ok(dmabuf)
    }
}

/// Gravity GEM buffer object backed by DRM shmem helpers.
pub(crate) type Bo = shmem::Object<BoData>;

/// Allocate a new 16 KiB-aligned shmem GEM buffer object.
pub(crate) fn create_bo(
    dev: &GravityDrmDevice,
    size: u64,
    flags: u32,
    private_vm_id: Option<u32>,
) -> Result<ARef<Bo>> {
    if size == 0 || (flags & !ALLOWED_GEM_FLAGS) != 0 {
        return Err(EINVAL);
    }
    let page = uat::PAGE_SIZE as u64;
    let aligned = size.checked_add(page - 1).ok_or(EINVAL)? & !uat::PAGE_OFFSET_MASK;
    let aligned_usize = usize::try_from(aligned).map_err(|_| EINVAL)?;
    // ARM64 coherent UAT maps user BOs as SHARED WB; drm_gem_shmem does not flush
    // freshly-zeroed WB shmem pages for WC mmaps on ARM64, causing stale cache snoops.
    let map_wc = false;

    shmem::Object::new(
        dev,
        aligned_usize,
        shmem::ObjectConfig {
            map_wc,
            parent_resv_obj: None,
        },
        BoCreateArgs {
            flags,
            private_vm_id,
        },
    )
}

/// Monotonic counter bumped whenever any Gravity GEM BO is exported via PRIME
/// `dma_buf`, allowing per-VM cached `dmabuf_bos` lists to refresh lazily in O(1).
static EXPORT_GEN: AtomicU64 = AtomicU64::new(1);

#[inline]
pub(crate) fn export_generation() -> u64 {
    EXPORT_GEN.load(Ordering::Acquire)
}

/// Returns `true` if `bo` is backed by or exported as a PRIME `dma_buf`
/// (the only BOs whose `dma_resv` can be observed by `apple-drm` scanout or
/// another DRM process).
#[inline]
pub(crate) fn is_dmabuf_bo(bo: &Bo) -> bool {
    if bo.private_vm_id().is_some() {
        return false;
    }
    // SAFETY: `bo.as_raw()` is a live `drm_gem_object`.
    let raw = bo.as_raw();
    unsafe { !(*raw).dma_buf.is_null() || !(*raw).import_attach.is_null() }
}
