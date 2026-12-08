// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Per-open DRM file private state and UAPI ioctl handlers
//! (`GET_PARAMS`, `GET_TIME`, `VM_CREATE`, `VM_DESTROY`, `VM_BIND`,
//! `GEM_CREATE`, `GEM_MMAP_OFFSET`, `GEM_BIND_OBJECT`,
//! `QUEUE_CREATE`, `QUEUE_DESTROY`, `SUBMIT`).

use core::sync::atomic::{
    AtomicU32,
    AtomicU64,
    Ordering, //
};

use kernel::{
    drm::{
        self,
        gem::{
            shmem,
            BaseObject, //
        }, //
    },
    prelude::*,
    sync::{
        aref::ARef,
        new_mutex,
        Arc,
        Mutex, //
    },
    uaccess::{
        UserPtr,
        UserSlice, //
    },
    uapi, //
};

use crate::{
    boot::TimestampAlias,
    driver::{
        GravityDrmDevice,
        GravityDrmDriver,
        GravityRegistrationData, //
    },
    flight::BoundTimestamp,
    gem::{
        self,
        Bo,
        BoData, //
    },
    mem,
    mmu::{
        Vm,
        ALLOWED_BIND_FLAGS, //
    },
    queue::Queue,
    sched::{
        enqueue_submit_batch,
        parse_submit_cmdbuf,
        parse_submit_syncs, //
    }, //
};

/// Maximum number of bind operations accepted in one `DRM_IOCTL_ASAHI_VM_BIND`.
const MAX_BINDS_PER_IOCTL: u32 = 4096;
/// Maximum number of bound timestamp objects per open DRM file.
const MAX_BOUND_OBJECTS_PER_FILE: usize = 512;

/// Maximum commands per submission reported in `drm_asahi_params_global`.
pub(crate) const MAX_COMMANDS_PER_SUBMISSION: u32 = 64;

/// Maximum attachments per command reported in `drm_asahi_params_global`.
pub(crate) const MAX_ATTACHMENTS: u32 = 16;

/// Command timestamp timebase frequency reported in `drm_asahi_params_global` (`1 GHz`).
const COMMAND_TIMESTAMP_FREQ_HZ: u64 = 1_000_000_000;

/// Monotonic client file identifier counter scoping registration-owned VMs and queues.
static NEXT_FILE_ID: AtomicU64 = AtomicU64::new(1);

/// Special driver-bound GEM object (e.g. timestamp buffer) owned by a DRM file,
/// caching its kernel `vmap` (and optional firmware-aperture mapping) so
/// completion writeback never calls `vmap`/`vunmap`.
struct BoundObject {
    handle: u32,
    vmap: Arc<shmem::VMapOwned<BoData, 0>>,
    fw_alias: Option<Arc<TimestampAlias>>,
    offset: u64,
    range: u64,
}

/// Per-client DRM file state.
///
/// Device-bound [`Vm`] and [`Queue`] instances live inside
/// [`GravityRegistrationData::mmu`] scoped by `file_id` so their
/// `IoPageTable<'drm, AppleUat>` handles are strictly bound to the device's
/// `'drm` registration lifetime.
#[pin_data(PinnedDrop)]
pub(crate) struct GravityFile {
    file_id: u64,
    drm_dev: ARef<GravityDrmDevice>,
    #[pin]
    bound_objects: Mutex<KVec<BoundObject>>,
    next_object_handle: AtomicU32,
}

impl GravityFile {
    #[inline]
    pub(crate) fn file_id(&self) -> u64 {
        self.file_id
    }

    #[inline]
    pub(crate) fn drm_dev(&self) -> &GravityDrmDevice {
        &self.drm_dev
    }

    /// Resolve a `DRM_IOCTL_ASAHI_GEM_BIND_OBJECT` timestamp handle + offset
    /// into a validated [`BoundTimestamp`].
    pub(crate) fn resolve_timestamp(&self, handle: u32, offset: u32) -> Result<BoundTimestamp> {
        if (offset & 7) != 0 {
            return Err(EINVAL);
        }
        let objs = self.bound_objects.lock();
        let obj = objs.iter().find(|o| o.handle == handle).ok_or(ENOENT)?;
        let off_u64 = u64::from(offset);
        let end = off_u64.checked_add(8).ok_or(EINVAL)?;
        if end > obj.range {
            return Err(EINVAL);
        }
        let byte_offset = obj.offset.checked_add(off_u64).ok_or(EINVAL)?;
        let fw_va = obj
            .fw_alias
            .as_ref()
            .and_then(|alias| alias.va_for_offset(byte_offset));
        Ok(BoundTimestamp {
            vmap: obj.vmap.clone(),
            byte_offset,
            fw_va,
            fw_alias: obj.fw_alias.clone(),
        })
    }

    /// `DRM_IOCTL_ASAHI_GET_PARAMS` (`0`) — return live chip, cluster, clock,
    /// and VM geometry parameters.
    pub(crate) fn get_params(
        _dev: &drm::Device<GravityDrmDriver, drm::Registered>,
        reg_data: &GravityRegistrationData<'_>,
        data: &mut uapi::drm_asahi_get_params,
        _file: &drm::File<Self>,
    ) -> Result<u32> {
        if data.param_group != 0 || data.pad != 0 || data.size == 0 {
            return Err(EINVAL);
        }

        let chip = reg_data.chip;
        let hw_id = &reg_data.hw_id;
        let dt = &reg_data.dt;

        let num_dies = u32::from(hw_id.num_dies).max(1);
        let num_clusters = if hw_id.clusters_per_die > 0 {
            u32::from(hw_id.clusters_per_die) * num_dies
        } else {
            u32::from(chip.boot_profile.clusters)
        };
        let num_cores_per_cluster = u32::from(hw_id.cores_per_cluster).max(1);
        let max_freq_khz = u32::try_from(dt.max_freq_mhz().checked_mul(1000).ok_or(EINVAL)?)
            .map_err(|_| EINVAL)?;

        let mut core_masks = [0u64; uapi::DRM_ASAHI_MAX_CLUSTERS as usize];
        let default_cluster_mask = if num_cores_per_cluster >= 64 {
            u64::MAX
        } else {
            (1u64 << num_cores_per_cluster) - 1
        };
        let count = (num_clusters as usize).min(core_masks.len());
        if count == 1 {
            core_masks[0] = match dt.power.core_mask {
                Some(mask) if mask != 0 => u64::from(mask),
                _ if hw_id.core_masks[0] != 0 => u64::from(hw_id.core_masks[0]),
                _ => default_cluster_mask,
            };
        } else {
            for i in 0..count {
                let hw_m = hw_id.core_masks.get(i).copied().unwrap_or(0);
                core_masks[i] = if hw_m != 0 {
                    u64::from(hw_m)
                } else {
                    default_cluster_mask
                };
            }
        }

        // SAFETY: `drm_asahi_params_global` is a plain C UAPI POD struct; zero
        // initialization guarantees all padding bytes are zeroed.
        let mut params: uapi::drm_asahi_params_global = unsafe { core::mem::zeroed() };
        params.features = u64::from(uapi::drm_asahi_feature_DRM_ASAHI_FEATURE_FRAGMENT_BARRIER)
            | u64::from(uapi::drm_asahi_feature_DRM_ASAHI_FEATURE_FEW_PRIMITIVES)
            | u64::from(uapi::drm_asahi_feature_DRM_ASAHI_FEATURE_FRAGMENT_STORES);
        if chip
            .scheduled_profile()
            .is_some_and(|p| p.native_mesh.is_some())
            || chip
                .microseq_profile()
                .is_some_and(|p| p.native_mesh.is_some())
        {
            params.features |= u64::from(uapi::drm_asahi_feature_DRM_ASAHI_FEATURE_NATIVE_MESH);
        }
        if chip
            .scheduled_profile()
            .is_some_and(|p| (p.compute_unit_flags & crate::fw::compute::COMPUTE_FLAG_RT) != 0)
        {
            params.features |= u64::from(uapi::drm_asahi_feature_DRM_ASAHI_FEATURE_HW_RT);
        }
        if chip.abi == crate::hw::ChipAbi::G16G {
            params.features |= u64::from(uapi::drm_asahi_feature_DRM_ASAHI_FEATURE_SOFT_FAULTS);
        }
        params.gpu_generation = chip.gpu_gen.number();
        params.gpu_variant = chip.gpu_variant.ascii();
        params.gpu_revision = (hw_id.id_version >> 8) & 0xff;
        params.chip_id = chip.chip_id;
        params.num_dies = num_dies;
        params.num_clusters_total = num_clusters;
        params.num_cores_per_cluster = num_cores_per_cluster;
        params.max_frequency_khz = max_freq_khz;
        params.core_masks = core_masks;
        params.vm_start = chip.uat.vm_start;
        params.vm_end = chip.uat.vm_end;
        params.vm_kernel_min_size = chip.uat.vm_kernel_min_size;
        params.max_commands_per_submission = MAX_COMMANDS_PER_SUBMISSION;
        params.max_attachments = MAX_ATTACHMENTS;
        params.command_timestamp_frequency_hz = COMMAND_TIMESTAMP_FREQ_HZ;

        let struct_size = core::mem::size_of::<uapi::drm_asahi_params_global>();
        let user_size = usize::try_from(data.size).map_err(|_| EINVAL)?;
        if user_size > 4096 {
            return Err(EINVAL);
        }
        let copy_len = user_size.min(struct_size);
        let user_addr = usize::try_from(data.pointer).map_err(|_| EFAULT)?;

        // SAFETY: `params` is fully initialized (zeroed + assigned fields).
        let bytes = unsafe {
            core::slice::from_raw_parts(core::ptr::from_ref(&params).cast::<u8>(), struct_size)
        };
        let mut writer = UserSlice::new(UserPtr::from_addr(user_addr), user_size).writer();
        writer.write_slice(&bytes[..copy_len])?;
        if user_size > copy_len {
            let zeros = [0u8; 64];
            let mut rem = user_size - copy_len;
            while rem > 0 {
                let chunk = rem.min(zeros.len());
                writer.write_slice(&zeros[..chunk])?;
                rem -= chunk;
            }
        }

        Ok(0)
    }

    /// `DRM_IOCTL_ASAHI_GET_TIME` (`1`) — return live GPU/SoC timestamp in ns.
    pub(crate) fn get_time(
        _dev: &drm::Device<GravityDrmDriver, drm::Registered>,
        _reg_data: &GravityRegistrationData<'_>,
        data: &mut uapi::drm_asahi_get_time,
        _file: &drm::File<Self>,
    ) -> Result<u32> {
        if data.flags != 0 {
            return Err(EINVAL);
        }
        data.gpu_timestamp = mem::gpu_timestamp_ns();
        Ok(0)
    }

    /// `DRM_IOCTL_ASAHI_VM_CREATE` (`2`) — create a live per-client UAT VM.
    pub(crate) fn vm_create<'drm>(
        dev: &drm::Device<GravityDrmDriver, drm::Registered>,
        reg_data: &GravityRegistrationData<'drm>,
        data: &mut uapi::drm_asahi_vm_create,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        if data.pad != 0 {
            return Err(EINVAL);
        }
        reg_data.reap_closed_files(dev);
        let vm = Vm::new(
            reg_data.pdev.as_ref(),
            reg_data.mmu.slots().clone(),
            reg_data.sgx.clone(),
            reg_data.power.clone(),
            reg_data.chip.uat,
            data.kernel_start,
            data.kernel_end,
        )?;
        let vm_id = vm.id();
        reg_data.mmu.register_vm(file.inner().file_id, vm)?;
        data.vm_id = vm_id;
        Ok(0)
    }

    /// `DRM_IOCTL_ASAHI_VM_DESTROY` (`3`) — tear down a VM and release its ASID.
    pub(crate) fn vm_destroy(
        dev: &drm::Device<GravityDrmDriver, drm::Registered>,
        reg_data: &GravityRegistrationData<'_>,
        data: &mut uapi::drm_asahi_vm_destroy,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        if data.pad != 0 {
            return Err(EINVAL);
        }
        reg_data.reap_closed_files(dev);
        let removed = reg_data.mmu.remove_vm(file.inner().file_id, data.vm_id)?;
        // Defer TTBAT clear, pool release, and page-table teardown to `Vm::drop`
        // so teardown only executes atomically under `firmware.lock()` (with
        // runtime PM held by `Vm::drop`) once the final `Arc<Vm>` reference drops.
        drop(removed);
        Ok(0)
    }

    /// `DRM_IOCTL_ASAHI_VM_BIND` (`4`) — live-bind or unbind GEM BOs in a VM.
    pub(crate) fn vm_bind(
        _dev: &drm::Device<GravityDrmDriver, drm::Registered>,
        reg_data: &GravityRegistrationData<'_>,
        data: &mut uapi::drm_asahi_vm_bind,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        const OP_SIZE: usize = core::mem::size_of::<uapi::drm_asahi_gem_bind_op>();

        if data.pad != 0 || data.num_binds > MAX_BINDS_PER_IOCTL {
            return Err(EINVAL);
        }
        let vm = reg_data.mmu.find_vm(file.inner().file_id, data.vm_id)?;
        if data.num_binds == 0 {
            return Ok(0);
        }

        let stride = data.stride as usize;
        if stride < OP_SIZE || stride > 256 {
            return Err(EINVAL);
        }
        let total_bytes = (data.num_binds as usize)
            .checked_mul(stride)
            .ok_or(EINVAL)?;
        let user_addr = usize::try_from(data.userptr).map_err(|_| EFAULT)?;
        let mut reader = UserSlice::new(UserPtr::from_addr(user_addr), total_bytes).reader();

        let dev = reg_data.pdev.as_ref();
        let mut raw_op = [0u8; OP_SIZE];
        let mut extra_pad = [0u8; 256];
        let extra_len = stride - OP_SIZE;

        let mut tlb_batch = crate::mmu::VmTlbBatch::new();
        let res: Result = (|| {
            for _ in 0..data.num_binds {
                reader.read_slice(&mut raw_op)?;
                if extra_len > 0 {
                    reader.read_slice(&mut extra_pad[..extra_len])?;
                    if extra_pad[..extra_len].iter().any(|&b| b != 0) {
                        return Err(EINVAL);
                    }
                }
                // SAFETY: `raw_op` has exact size `OP_SIZE` of plain POD UAPI struct.
                let op: uapi::drm_asahi_gem_bind_op =
                    unsafe { core::ptr::read_unaligned(raw_op.as_ptr().cast()) };

                if (op.flags & !ALLOWED_BIND_FLAGS) != 0 {
                    return Err(EINVAL);
                }

                let is_unbind = (op.flags & uapi::drm_asahi_bind_flags_DRM_ASAHI_BIND_UNBIND) != 0;
                if is_unbind {
                    if op.flags != uapi::drm_asahi_bind_flags_DRM_ASAHI_BIND_UNBIND
                        || op.handle != 0
                        || op.offset != 0
                    {
                        return Err(EINVAL);
                    }
                    vm.unbind_range(op.addr, op.range, Some(&mut tlb_batch))?;
                } else {
                    let bo = Bo::lookup_handle(file, op.handle)?;
                    vm.bind_bo(
                        dev,
                        op.addr,
                        op.range,
                        bo,
                        op.offset,
                        op.flags,
                        Some(&mut tlb_batch),
                    )?;
                }
            }
            Ok(())
        })();
        tlb_batch.flush(&vm);
        res?;

        Ok(0)
    }

    /// `DRM_IOCTL_ASAHI_GEM_CREATE` (`5`) — create a 16 KiB-aligned shmem BO.
    pub(crate) fn gem_create(
        dev: &drm::Device<GravityDrmDriver, drm::Registered>,
        reg_data: &GravityRegistrationData<'_>,
        data: &mut uapi::drm_asahi_gem_create,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        if data.pad != 0 {
            return Err(EINVAL);
        }
        let is_private = (data.flags & uapi::drm_asahi_gem_flags_DRM_ASAHI_GEM_VM_PRIVATE) != 0;
        let (_vm_pin, private_vm_id) = if is_private {
            let vm = reg_data.mmu.find_vm(file.inner().file_id, data.vm_id)?;
            (Some(vm), Some(data.vm_id))
        } else {
            if data.vm_id != 0 {
                return Err(EINVAL);
            }
            (None, None)
        };

        let bo = gem::create_bo(dev, data.size, data.flags, private_vm_id)?;
        data.handle = bo.create_handle(file)?;
        Ok(0)
    }

    /// `DRM_IOCTL_ASAHI_GEM_MMAP_OFFSET` (`6`) — return fake `mmap()` offset.
    pub(crate) fn gem_mmap_offset(
        _dev: &drm::Device<GravityDrmDriver, drm::Registered>,
        _reg_data: &GravityRegistrationData<'_>,
        data: &mut uapi::drm_asahi_gem_mmap_offset,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        if data.flags != 0 {
            return Err(EINVAL);
        }
        let bo = Bo::lookup_handle(file, data.handle)?;
        data.offset = bo.create_mmap_offset()?;
        Ok(0)
    }

    /// `DRM_IOCTL_ASAHI_GEM_BIND_OBJECT` (`7`) — bind/unbind a timestamp BO.
    pub(crate) fn gem_bind_object(
        _dev: &drm::Device<GravityDrmDriver, drm::Registered>,
        reg_data: &GravityRegistrationData<'_>,
        data: &mut uapi::drm_asahi_gem_bind_object,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        if data.pad != 0 || data.vm_id != 0 {
            return Err(EINVAL);
        }

        match data.op {
            uapi::drm_asahi_bind_object_op_DRM_ASAHI_BIND_OBJECT_OP_BIND => {
                if data.flags
                    != uapi::drm_asahi_bind_object_flags_DRM_ASAHI_BIND_OBJECT_USAGE_TIMESTAMPS
                    || data.object_handle != 0
                    || data.range == 0
                    || (data.offset & 7) != 0
                    || (data.range & 7) != 0
                {
                    return Err(EINVAL);
                }
                let bo = Bo::lookup_handle(file, data.handle)?;
                let end = data.offset.checked_add(data.range).ok_or(EINVAL)?;
                if end > (bo.size() as u64) {
                    return Err(EINVAL);
                }
                let fw_alias = if matches!(
                    reg_data.chip.timestamp,
                    crate::hw::TimestampSpec::FirmwareAperture { .. }
                ) {
                    let mut fw = reg_data.firmware.lock();
                    fw.map_timestamp_bo(
                        reg_data.pdev.as_ref(),
                        bo.clone(),
                        data.offset,
                        data.range,
                    )?
                } else {
                    None
                };
                let inner = file.inner();
                let mut objs = inner.bound_objects.lock();
                if objs.len() >= MAX_BOUND_OBJECTS_PER_FILE {
                    return Err(ENOSPC);
                }
                let vmap = Arc::new(bo.owned_vmap::<0>()?, GFP_KERNEL)?;
                let mut handle = 0u32;
                for _ in 0..=MAX_BOUND_OBJECTS_PER_FILE {
                    let cand = inner
                        .next_object_handle
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                            let next = cur.wrapping_add(1);
                            Some(if next == 0 { 1 } else { next })
                        })
                        .unwrap_or(0);
                    if cand != 0 && !objs.iter().any(|o| o.handle == cand) {
                        handle = cand;
                        break;
                    }
                }
                if handle == 0 {
                    return Err(ENOSPC);
                }
                objs.push(
                    BoundObject {
                        handle,
                        vmap,
                        fw_alias,
                        offset: data.offset,
                        range: data.range,
                    },
                    GFP_KERNEL,
                )?;
                data.object_handle = handle;
                Ok(0)
            }
            uapi::drm_asahi_bind_object_op_DRM_ASAHI_BIND_OBJECT_OP_UNBIND => {
                if data.flags != 0 || data.handle != 0 || data.offset != 0 || data.range != 0 {
                    return Err(EINVAL);
                }
                let inner = file.inner();
                let mut objs = inner.bound_objects.lock();
                let idx = objs
                    .iter()
                    .position(|o| o.handle == data.object_handle)
                    .ok_or(ENOENT)?;
                let _ = objs.remove(idx);
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }

    /// `DRM_IOCTL_ASAHI_QUEUE_CREATE` (`8`) — create a persistent GPU queue.
    pub(crate) fn queue_create<'drm>(
        dev: &drm::Device<GravityDrmDriver, drm::Registered>,
        reg_data: &GravityRegistrationData<'drm>,
        data: &mut uapi::drm_asahi_queue_create,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        if data.flags != 0 {
            return Err(EINVAL);
        }
        reg_data.reap_closed_files(dev);
        let file_id = file.inner().file_id;
        reg_data.mmu.check_queue_quota(file_id, reg_data.chip)?;
        let vm = reg_data.mmu.find_vm(file_id, data.vm_id)?;
        let queue_id = reg_data.mmu.slots().alloc_queue_id()?;

        let _pm_guard = reg_data.power.runtime_get()?;
        let mut fw = reg_data.firmware.lock();
        fw.reap_deferred_releases(reg_data.mmu.slots());
        let queue = Queue::new(
            reg_data.pdev.as_ref(),
            queue_id,
            vm,
            reg_data.mmu.slots().clone(),
            reg_data.exec.clone(),
            &mut fw,
            data.priority,
            data.usc_exec_base,
        )?;
        drop(fw);

        reg_data
            .mmu
            .register_queue(file_id, reg_data.chip, queue)?;
        data.queue_id = queue_id;
        Ok(0)
    }

    /// `DRM_IOCTL_ASAHI_QUEUE_DESTROY` (`9`) — close and destroy a GPU queue.
    pub(crate) fn queue_destroy(
        dev: &drm::Device<GravityDrmDriver, drm::Registered>,
        reg_data: &GravityRegistrationData<'_>,
        data: &mut uapi::drm_asahi_queue_destroy,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        if data.pad != 0 {
            return Err(EINVAL);
        }
        reg_data.reap_closed_files(dev);
        let removed = reg_data
            .mmu
            .remove_queue(file.inner().file_id, data.queue_id)?;
        removed.close();
        reg_data.retire_and_sweep_queue(dev, removed);
        Ok(0)
    }

    /// `DRM_IOCTL_ASAHI_SUBMIT` (`10`) — enqueue GPU commands onto `drm_gpu_scheduler`.
    pub(crate) fn submit(
        _dev: &drm::Device<GravityDrmDriver, drm::Registered>,
        reg_data: &GravityRegistrationData<'_>,
        data: &mut uapi::drm_asahi_submit,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        if data.flags != 0 || data.pad != 0 {
            return Err(EINVAL);
        }
        let inner = file.inner();
        let queue = reg_data.mmu.find_queue(inner.file_id, data.queue_id)?;

        let (in_fences, out_syncs) = parse_submit_syncs(
            file,
            data.syncs,
            data.in_sync_count,
            data.out_sync_count,
        )?;
        let cmds = parse_submit_cmdbuf(
            &inner,
            queue.vm(),
            reg_data.chip,
            data.cmdbuf,
            data.cmdbuf_size,
        )?;

        enqueue_submit_batch(&reg_data.exec, &queue, in_fences, out_syncs, cmds)?;
        Ok(0)
    }
}

#[pinned_drop]
impl PinnedDrop for GravityFile {
    fn drop(self: Pin<&mut Self>) {
        self.drm_dev.record_closed_file(self.file_id);
    }
}

impl drm::file::DriverFile for GravityFile {
    type Driver = GravityDrmDriver;

    fn open(dev: &drm::Device<GravityDrmDriver, drm::Registered>) -> Result<Pin<KBox<Self>>> {
        dev.reserve_open_file()?;
        let file_id = NEXT_FILE_ID.fetch_add(1, Ordering::Relaxed);
        let res = KBox::try_pin_init(
            try_pin_init!(Self {
                file_id,
                drm_dev: ARef::from(&**dev),
                bound_objects <- new_mutex!(KVec::new()),
                next_object_handle: AtomicU32::new(1),
            }),
            GFP_KERNEL,
        );
        if res.is_err() {
            dev.cancel_open_file();
        }
        res
    }

    fn as_raw(&self) -> *mut kernel::bindings::drm_file {
        core::ptr::null_mut()
    }

    const HAS_SHOW_FDINFO: bool = true;

    fn show_fdinfo(&self, file: &drm::File<Self>, printer: &mut drm::file::Printer) {
        printer.gem_memory_stats(file);
        let mut pool_bytes = 0u64;
        if let Some(guard) = self.drm_dev.registration_guard() {
            guard.registration_data_with(|data| {
                pool_bytes = data.mmu.file_kernel_pool_bytes(self.file_id);
            });
        }
        let stats = drm::file::MemoryStats {
            private: pool_bytes,
            resident: pool_bytes,
            ..Default::default()
        };
        printer.memory_stats(&stats, true, c"kernel-pool");
    }
}
