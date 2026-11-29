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

use core::marker::PhantomPinned;
use core::sync::atomic::{
    AtomicI32,
    AtomicUsize,
    Ordering, //
};

use kernel::{
    bindings,
    dma_fence::{
        Fence,
        FenceChain,
        FenceContexts,
        FenceObject,
        FenceOps,
        RawDmaFence,
        UniqueFence, //
    },
    drm::{
        self,
        gem::IntoGEMObject,
        syncobj::SyncObj, //
    },
    prelude::*,
    sync::{
        aref::ARef,
        new_mutex,
        new_spinlock_irq,
        Arc,
        Mutex,
        SpinLockIrq, //
    },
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

/// Cross-process PRIME `dma_resv` dependency aggregator (only allocated when
/// an actual foreign unsignaled `dma_buf` fence is present).
#[pin_data]
struct ResvMultiBridge {
    remaining: AtomicUsize,
    first_err: AtomicI32,
    #[pin]
    proxy: Mutex<Option<UniqueFence<GravityHwFence>>>,
    #[pin]
    self_ref: SpinLockIrq<Option<Arc<Self>>>,
    #[pin]
    signal_work: Opaque<bindings::work_struct>,
    #[pin]
    _pin: PhantomPinned,
}

unsafe impl Send for ResvMultiBridge {}
unsafe impl Sync for ResvMultiBridge {}

struct ResvCbNode {
    cb: bindings::dma_fence_cb,
    raw: *mut bindings::dma_fence,
    bridge: Arc<ResvMultiBridge>,
}

impl ResvMultiBridge {
    fn queue_signal(&self) {
        unsafe {
            bindings::queue_work_on(
                bindings::wq_misc_consts_WORK_CPU_UNBOUND as core::ffi::c_int,
                bindings::system_highpri_wq,
                self.signal_work.get(),
            );
        }
    }

    fn record_error(&self, err: i32) {
        if err < 0 {
            let _ = self.first_err.compare_exchange(
                0,
                err,
                Ordering::AcqRel,
                Ordering::Relaxed,
            );
        }
    }

    unsafe extern "C" fn fence_cb(
        fence: *mut bindings::dma_fence,
        cb: *mut bindings::dma_fence_cb,
    ) {
        let ptr: *mut ResvCbNode = unsafe { kernel::container_of!(cb, ResvCbNode, cb) };
        let node = unsafe { KBox::from_raw(ptr) };
        let err = unsafe { (*fence).error };
        node.bridge.record_error(err);
        unsafe { bindings::dma_fence_put(node.raw) };
        if node.bridge.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            node.bridge.queue_signal();
        }
    }

    unsafe extern "C" fn signal_work_cb(work: *mut bindings::work_struct) {
        let opaque_ptr: *const Opaque<bindings::work_struct> = work.cast();
        let bridge_ptr: *const Self =
            unsafe { kernel::container_of!(opaque_ptr, Self, signal_work) };
        let bridge = unsafe { &*bridge_ptr };
        let held_self = bridge.self_ref.lock().take();
        if let Some(proxy) = bridge.proxy.lock().take() {
            let err = bridge.first_err.load(Ordering::Acquire);
            if err < 0 {
                proxy.set_error(Error::from_errno(err));
            }
            proxy.signal();
        }
        drop(held_self);
    }

    unsafe fn combine(raw_fences: KVec<*mut bindings::dma_fence>) -> Result<Fence> {
        let count = raw_fences.len();
        let fence_key = kernel::static_lock_class!();
        let work_key = kernel::static_lock_class!();
        let ctx = match FenceContexts::new(1, c"gravity_resv_dep", fence_key) {
            Ok(c) => c,
            Err(e) => {
                for raw in raw_fences {
                    unsafe { bindings::dma_fence_put(raw) };
                }
                return Err(e);
            }
        };
        let proxy = match ctx.new_fence(0, GravityHwFence) {
            Ok(p) => p,
            Err(e) => {
                for raw in raw_fences {
                    unsafe { bindings::dma_fence_put(raw) };
                }
                return Err(e);
            }
        };
        let ret_fence = Fence::from_fence(&proxy);

        let bridge = match Arc::pin_init(
            try_pin_init!(Self {
                remaining: AtomicUsize::new(count),
                first_err: AtomicI32::new(0),
                proxy <- new_mutex!(Some(proxy)),
                self_ref <- new_spinlock_irq!(None, "gravity_resv_bridge"),
                signal_work <- Opaque::ffi_init(|slot: *mut bindings::work_struct| {
                    unsafe {
                        bindings::init_work_with_key(
                            slot,
                            Some(Self::signal_work_cb),
                            false,
                            c"gravity_resv_sig".as_char_ptr(),
                            work_key.as_ptr(),
                        );
                    }
                }),
                _pin: PhantomPinned,
            }),
            GFP_KERNEL,
        ) {
            Ok(b) => b,
            Err(e) => {
                for raw in raw_fences {
                    unsafe { bindings::dma_fence_put(raw) };
                }
                return Err(e);
            }
        };

        let mut nodes: KVec<KBox<ResvCbNode>> = match KVec::with_capacity(count, GFP_KERNEL) {
            Ok(v) => v,
            Err(e) => {
                for raw in raw_fences {
                    unsafe { bindings::dma_fence_put(raw) };
                }
                return Err(e.into());
            }
        };
        for &raw in raw_fences.iter() {
            let node = match KBox::new(
                ResvCbNode {
                    cb: unsafe { core::mem::zeroed() },
                    raw,
                    bridge: bridge.clone(),
                },
                GFP_KERNEL,
            ) {
                Ok(n) => n,
                Err(e) => {
                    drop(nodes);
                    for r in raw_fences {
                        unsafe { bindings::dma_fence_put(r) };
                    }
                    return Err(e.into());
                }
            };
            let _ = nodes.push(node, GFP_KERNEL);
        }

        *bridge.self_ref.lock() = Some(bridge.clone());

        for node in nodes {
            let raw = node.raw;
            let ptr = KBox::into_raw(node);
            let rc = unsafe {
                bindings::dma_fence_add_callback(
                    raw,
                    core::ptr::addr_of_mut!((*ptr).cb),
                    Some(Self::fence_cb),
                )
            };
            if rc != 0 {
                let node = unsafe { KBox::from_raw(ptr) };
                let err = unsafe { (*raw).error };
                if err < 0 {
                    node.bridge.record_error(err);
                } else if rc != -(bindings::ENOENT as i32) {
                    node.bridge.record_error(rc);
                }
                unsafe { bindings::dma_fence_put(raw) };
                if node.bridge.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                    node.bridge.queue_signal();
                }
            }
        }

        Ok(ret_fence)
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

    /// Collect unsignaled cross-queue / cross-process `dma_resv` fences from
    /// locked PRIME `dma_buf` BOs, skipping fences belonging to `own_sched_ctx`
    /// so same-queue frames pipeline freely without self-serialization.
    pub(crate) fn collect_foreign_dep_fence(
        &self,
        dmabuf_bos: &[(ARef<Bo>, bool)],
        own_sched_ctx: u64,
    ) -> Result<Option<Fence>> {
        let mut unsignaled: KVec<*mut bindings::dma_fence> = KVec::new();
        for (bo, writable) in dmabuf_bos.iter() {
            let wait_usage = if *writable {
                bindings::dma_resv_usage_DMA_RESV_USAGE_READ
            } else {
                bindings::dma_resv_usage_DMA_RESV_USAGE_WRITE
            };
            let mut cursor = bindings::dma_resv_iter::default();
            // SAFETY: `(*bo.as_raw()).resv` is locked by `self`.
            cursor.obj = unsafe { (*bo.as_raw()).resv };
            cursor.usage = wait_usage;
            let mut f = unsafe { bindings::dma_resv_iter_first(&mut cursor) };
            while !f.is_null() {
                let is_self = own_sched_ctx != 0 && unsafe { (*f).context } == own_sched_ctx;
                if !is_self
                    && !unsafe { bindings::dma_fence_is_signaled(f) }
                    && !unsignaled.iter().any(|&p| p == f)
                {
                    unsafe { bindings::dma_fence_get(f) };
                    if let Err(e) = unsignaled.push(f, GFP_KERNEL) {
                        unsafe { bindings::dma_fence_put(f) };
                        for r in unsignaled {
                            unsafe { bindings::dma_fence_put(r) };
                        }
                        return Err(e.into());
                    }
                }
                f = unsafe { bindings::dma_resv_iter_next(&mut cursor) };
            }
        }
        if unsignaled.is_empty() {
            return Ok(None);
        }
        // SAFETY: Every pointer in `unsignaled` carries 1 owned `dma_fence` reference.
        Ok(Some(unsafe { ResvMultiBridge::combine(unsignaled)? }))
    }

    /// Attach `finished` to every locked PRIME `dma_buf` BO's `dma_resv` so
    /// `apple-drm` (`drm_gem_plane_helper_prepare_fb`) and Wayland compositors
    /// wait for GPU completion before scanning out or compositing.
    pub(crate) fn attach_finished_fence(&self, dmabuf_bos: &[(ARef<Bo>, bool)], finished: &Fence) {
        for (bo, writable) in dmabuf_bos.iter() {
            let usage = if *writable {
                bindings::dma_resv_usage_DMA_RESV_USAGE_WRITE
            } else {
                bindings::dma_resv_usage_DMA_RESV_USAGE_READ
            };
            unsafe {
                bindings::dma_resv_add_fence((*bo.as_raw()).resv, finished.raw(), usage);
            }
        }
    }
}

impl Drop for DrmExecGuard {
    fn drop(&mut self) {
        unsafe { bindings::drm_exec_fini(self.exec.get()) };
    }
}
