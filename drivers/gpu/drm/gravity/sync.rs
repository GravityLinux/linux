// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! DRM sync-object, explicit `dma_fence`, and targeted PRIME `dma_buf`
//! `dma_resv` synchronization helpers for `DRM_IOCTL_ASAHI_SUBMIT`.
//!
//! Only BOs genuinely exported or imported via PRIME `dma_buf` participate in
//! `dma_resv` synchronization (never internal `VM_PRIVATE` or unexported BOs),
//! and fences from the submitting queue's own `drm_sched` entity context are
//! skipped so same-queue frames pipeline freely while `apple-drm` scanout and
//! cross-process Wayland surfaces stay 100% synchronized.

use kernel::{
    bindings,
    dma_fence::{
        Fence,
        FenceChain,
        FenceObject,
        FenceOps,
        RawDmaFence, //
    },
    drm::{
        self,
        gem::IntoGEMObject,
        syncobj::SyncObj, //
    },
    prelude::*,
    sync::aref::ARef,
    types::Opaque,
    uapi, //
};

use crate::{
    file::GravityFile,
    gem::Bo, //
};

/// Maximum number of sync items accepted in one `DRM_IOCTL_ASAHI_SUBMIT`.
pub(crate) const MAX_SYNCS_PER_SUBMIT: u32 = 1024;

/// Driver-specific hardware completion fence payload implementing [`FenceOps`].
pub(crate) struct GravityHwFence;

#[vtable]
impl FenceOps for GravityHwFence {
    fn get_driver_name<'a>(self: &'a FenceObject<Self>) -> &'a CStr {
        c"gravity"
    }

    fn get_timeline_name<'a>(self: &'a FenceObject<Self>) -> &'a CStr {
        c"agx"
    }
}

/// Pre-validated outgoing `drm_syncobj` target and optional pre-allocated
/// [`FenceChain`] node for timeline syncobjs.
pub(crate) struct OutSync {
    syncobj: SyncObj,
    chain: Option<FenceChain>,
    timeline_point: Option<u64>,
}

impl OutSync {
    pub(crate) fn prepare(
        file: &drm::File<GravityFile>,
        item: &uapi::drm_asahi_sync,
    ) -> Result<Self> {
        let timeline_point = match item.sync_type {
            uapi::drm_asahi_sync_type_DRM_ASAHI_SYNC_SYNCOBJ => {
                if item.timeline_value != 0 {
                    return Err(EINVAL);
                }
                None
            }
            uapi::drm_asahi_sync_type_DRM_ASAHI_SYNC_TIMELINE_SYNCOBJ => {
                if item.timeline_value == 0 {
                    return Err(EINVAL);
                }
                Some(item.timeline_value)
            }
            _ => return Err(EINVAL),
        };

        let syncobj = SyncObj::lookup_handle(file, item.handle)?;
        let chain = if timeline_point.is_some() {
            Some(FenceChain::new()?)
        } else {
            None
        };

        Ok(Self {
            syncobj,
            chain,
            timeline_point,
        })
    }

    pub(crate) fn install_fence(self, fence: &Fence) {
        match (self.timeline_point, self.chain) {
            (None, _) => self.syncobj.replace_fence(Some(fence)),
            (Some(point), Some(chain)) => self.syncobj.add_point(chain, fence, point),
            (Some(_), None) => {}
        }
    }
}

/// Resolve an incoming `drm_asahi_sync` dependency to an optional [`Fence`]
/// (`None` if the syncobj or timeline point is already signaled).
pub(crate) fn lookup_in_sync(
    file: &drm::File<GravityFile>,
    item: &uapi::drm_asahi_sync,
) -> Result<Option<Fence>> {
    let point = match item.sync_type {
        uapi::drm_asahi_sync_type_DRM_ASAHI_SYNC_SYNCOBJ => {
            if item.timeline_value != 0 {
                return Err(EINVAL);
            }
            0u64
        }
        uapi::drm_asahi_sync_type_DRM_ASAHI_SYNC_TIMELINE_SYNCOBJ => item.timeline_value,
        _ => return Err(EINVAL),
    };

    let syncobj = SyncObj::lookup_handle(file, item.handle)?;
    let Some(fence) = syncobj.fence_get() else {
        return Ok(None);
    };
    if point == 0 {
        Ok(Some(fence))
    } else {
        fence.chain_find_seqno(point)
    }
}

/// RAII wrapper around `struct drm_exec` locking ONLY PRIME `dma_buf` BOs.
pub(crate) struct DrmExecGuard {
    exec: KBox<Opaque<bindings::drm_exec>>,
}

impl DrmExecGuard {
    pub(crate) fn prepare_dmabuf_bos(dmabuf_bos: &[(ARef<Bo>, bool)]) -> Result<Option<Self>> {
        if dmabuf_bos.is_empty() {
            return Ok(None);
        }
        let exec = KBox::new(Opaque::zeroed(), GFP_KERNEL)?;
        unsafe {
            bindings::drm_exec_init(
                exec.get(),
                bindings::DRM_EXEC_INTERRUPTIBLE_WAIT,
                dmabuf_bos.len() as core::ffi::c_uint,
            );
        }
        let guard = Self { exec };
        while unsafe { bindings::drm_exec_cleanup(guard.exec.get()) } {
            for (bo, _) in dmabuf_bos.iter() {
                let rc = unsafe {
                    bindings::drm_exec_prepare_obj(guard.exec.get(), bo.as_raw(), 1)
                };
                if rc == -(bindings::EDEADLK as i32) {
                    break;
                }
                if rc != 0 {
                    return Err(Error::from_errno(rc));
                }
            }
        }
        Ok(Some(guard))
    }

    /// Attach `finished` to every locked PRIME `dma_buf` BO's `dma_resv` using
    /// `DMA_RESV_USAGE_BOOKKEEP` for BO lifetime tracking without imposing
    /// implicit VM-wide read/write stalls on compositors or sibling queues
    /// (explicit sync uses `drm_syncobj` and `DMA_BUF_IOCTL_IMPORT_SYNC_FILE`).
    pub(crate) fn attach_bookkeep_fence(&self, dmabuf_bos: &[(ARef<Bo>, bool)], finished: &Fence) {
        for (bo, _) in dmabuf_bos.iter() {
            // SAFETY: `(*bo.as_raw()).resv` is locked with 1 reserved slot by `self`.
            unsafe {
                bindings::dma_resv_add_fence(
                    (*bo.as_raw()).resv,
                    finished.raw(),
                    bindings::dma_resv_usage_DMA_RESV_USAGE_BOOKKEEP,
                );
            }
        }
    }
}

impl Drop for DrmExecGuard {
    fn drop(&mut self) {
        unsafe { bindings::drm_exec_fini(self.exec.get()) };
    }
}
