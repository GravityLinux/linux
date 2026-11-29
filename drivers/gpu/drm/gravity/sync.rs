// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! DRM sync-object and `dma_fence` helpers for asynchronous `drm_gpu_scheduler`
//! submission (`DRM_IOCTL_ASAHI_SUBMIT`).
//!
//! Uses `kernel::drm::syncobj::SyncObj` and `kernel::dma_fence` directly to:
//! - resolve binary (`DRM_ASAHI_SYNC_SYNCOBJ`) and timeline
//!   (`DRM_ASAHI_SYNC_TIMELINE_SYNCOBJ`) incoming dependency [`Fence`]s,
//! - pre-validate and attach outgoing [`Fence`]s (from `drm_sched`'s
//!   `s_fence->finished`) to binary or timeline syncobjs, and
//! - back hardware completion fences with [`GravityHwFence`].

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
    /// Look up and validate an out-sync before arming a `drm_sched` job so
    /// invalid handles or allocation failures abort cleanly with no side effects.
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

    /// Install the armed `drm_sched` finished [`Fence`] onto this outgoing syncobj.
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

/// Multi-fence implicit `dma_resv` dependency aggregator.
///
/// Combines any number of unsignaled `dma_resv` fences from shared/PRIME BOs
/// into a single `Fence` allocated on its own globally unique `dma_fence`
/// context (preventing `drm_sched_job_add_dependency` context deduplication
/// and preserving same-context monotonic signaling order). When the final
/// upstream `dma_fence` signals, completion is deferred to `system_highpri_wq`
/// so `proxy.signal()` never nests inside an upstream `dma_fence->lock`.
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

// SAFETY: Every field is atomic or synchronized under `Mutex`/`SpinLockIrq`,
// and `signal_work` stays pinned via `self_ref` until `signal_work_cb` finishes.
unsafe impl Send for ResvMultiBridge {}
unsafe impl Sync for ResvMultiBridge {}

struct ResvCbNode {
    cb: bindings::dma_fence_cb,
    raw: *mut bindings::dma_fence,
    bridge: Arc<ResvMultiBridge>,
}

impl ResvMultiBridge {
    fn queue_signal(&self) {
        // SAFETY: `self.signal_work` is initialized and kept pinned by `self.self_ref`
        // until `signal_work_cb` completes and drops `self_ref`.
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
        // SAFETY: `cb` was registered from a leaked `KBox<ResvCbNode>` and fires once.
        let ptr: *mut ResvCbNode = unsafe { kernel::container_of!(cb, ResvCbNode, cb) };
        let node = unsafe { KBox::from_raw(ptr) };
        // SAFETY: `fence` is valid during callback invocation.
        let err = unsafe { (*fence).error };
        node.bridge.record_error(err);
        // SAFETY: `node.raw` holds the single owned reference from `dma_resv_get_singleton`.
        unsafe { bindings::dma_fence_put(node.raw) };
        if node.bridge.remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            node.bridge.queue_signal();
        }
    }

    unsafe extern "C" fn signal_work_cb(work: *mut bindings::work_struct) {
        let opaque_ptr: *const Opaque<bindings::work_struct> = work.cast();
        // SAFETY: `work` is the pinned `signal_work` field of `Self`, kept alive
        // by `self_ref` until we take it at the end of this function.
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

    /// Consume `raw_fences` (each carrying 1 owned `dma_fence` reference) and
    /// return a single combined [`Fence`] on a globally unique context.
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
                    // SAFETY: `slot` is pinned inside `Arc<Self>` and kept alive by `self_ref`.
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

        // Pre-allocate every callback node BEFORE registering any callback so
        // mid-loop OOM is impossible.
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
                    // SAFETY: `dma_fence_cb` is initialized by `dma_fence_add_callback`.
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

        // Pin `bridge` alive until `signal_work_cb` finishes.
        *bridge.self_ref.lock() = Some(bridge.clone());

        for node in nodes {
            let raw = node.raw;
            let ptr = KBox::into_raw(node);
            // SAFETY: `raw` and `(*ptr).cb` are valid; `fence_cb` reclaims `ptr` on 0.
            let rc = unsafe {
                bindings::dma_fence_add_callback(
                    raw,
                    core::ptr::addr_of_mut!((*ptr).cb),
                    Some(Self::fence_cb),
                )
            };
            if rc != 0 {
                // Already signaled (`-ENOENT`) or error: reclaim `ptr` and decrement.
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

/// RAII wrapper around `struct drm_exec` holding `dma_resv` locks and 1 reserved
/// fence slot on every shared GEM BO mapped in a submitting VM.
pub(crate) struct DrmExecGuard {
    exec: KBox<Opaque<bindings::drm_exec>>,
}

impl DrmExecGuard {
    /// Lock every BO in `shared_bos` with deadlock-free `ww_mutex` contention
    /// resolution and reserve 1 `dma_resv` fence slot on each.
    pub(crate) fn prepare_shared_bos(shared_bos: &[(ARef<Bo>, bool)]) -> Result<Option<Self>> {
        if shared_bos.is_empty() {
            return Ok(None);
        }
        let exec = KBox::new(Opaque::zeroed(), GFP_KERNEL)?;
        // SAFETY: `exec` is heap-allocated and valid until `drm_exec_fini` in `Drop`.
        unsafe {
            bindings::drm_exec_init(
                exec.get(),
                bindings::DRM_EXEC_INTERRUPTIBLE_WAIT,
                shared_bos.len() as core::ffi::c_uint,
            );
        }
        let guard = Self { exec };
        // Mirrors Linux's `drm_exec_until_all_locked(&exec)` loop.
        while unsafe { bindings::drm_exec_cleanup(guard.exec.get()) } {
            for (bo, _) in shared_bos.iter() {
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

    /// Collect all unsignaled implicit `dma_resv` dependency fences from every
    /// locked shared BO into a single unique-context [`Fence`] (or `None` when
    /// every shared BO is already signaled).
    pub(crate) fn collect_implicit_dep_fence(
        &self,
        shared_bos: &[(ARef<Bo>, bool)],
    ) -> Result<Option<Fence>> {
        let mut unsignaled: KVec<*mut bindings::dma_fence> = KVec::new();
        for (bo, writable) in shared_bos.iter() {
            let wait_usage = if *writable {
                bindings::dma_resv_usage_DMA_RESV_USAGE_READ
            } else {
                bindings::dma_resv_usage_DMA_RESV_USAGE_WRITE
            };
            let mut raw_fence: *mut bindings::dma_fence = core::ptr::null_mut();
            // SAFETY: `(*bo.as_raw()).resv` is locked by `self` and `raw_fence` is valid out-ptr.
            let rc = unsafe {
                bindings::dma_resv_get_singleton((*bo.as_raw()).resv, wait_usage, &mut raw_fence)
            };
            if rc != 0 {
                for r in unsignaled {
                    unsafe { bindings::dma_fence_put(r) };
                }
                return Err(Error::from_errno(rc));
            }
            if raw_fence.is_null() {
                continue;
            }
            if unsafe { bindings::dma_fence_is_signaled(raw_fence) } {
                unsafe { bindings::dma_fence_put(raw_fence) };
                continue;
            }
            if let Err(e) = unsignaled.push(raw_fence, GFP_KERNEL) {
                unsafe { bindings::dma_fence_put(raw_fence) };
                for r in unsignaled {
                    unsafe { bindings::dma_fence_put(r) };
                }
                return Err(e.into());
            }
        }
        if unsignaled.is_empty() {
            return Ok(None);
        }
        // SAFETY: Every pointer in `unsignaled` carries 1 owned `dma_fence` reference.
        Ok(Some(unsafe { ResvMultiBridge::combine(unsignaled)? }))
    }

    /// Attach `finished` to every locked shared BO's `dma_resv` using the
    /// pre-reserved fence slots.
    pub(crate) fn attach_finished_fence(&self, shared_bos: &[(ARef<Bo>, bool)], finished: &Fence) {
        for (bo, writable) in shared_bos.iter() {
            let usage = if *writable {
                bindings::dma_resv_usage_DMA_RESV_USAGE_WRITE
            } else {
                bindings::dma_resv_usage_DMA_RESV_USAGE_READ
            };
            // SAFETY: `(*bo.as_raw()).resv` is locked with 1 reserved slot by `prepare_shared_bos`,
            // and `finished.raw()` is a valid `dma_fence`.
            unsafe {
                bindings::dma_resv_add_fence((*bo.as_raw()).resv, finished.raw(), usage);
            }
        }
    }
}

impl Drop for DrmExecGuard {
    fn drop(&mut self) {
        // SAFETY: `self.exec` was initialized with `drm_exec_init` and is finalized once here.
        unsafe { bindings::drm_exec_fini(self.exec.get()) };
    }
}
