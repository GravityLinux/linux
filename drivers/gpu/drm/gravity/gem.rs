// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! GEM buffer objects built directly on [`kernel::drm::gem::shmem`].

use kernel::{
    drm::gem::{
        self,
        shmem,
        BaseObject, //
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

    fn export(obj: &Bo, flags: u32) -> Result<gem::DmaBuf<Bo>> {
        if obj.private_vm_id().is_some() {
            return Err(EPERM);
        }
        obj.prime_export(flags)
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
