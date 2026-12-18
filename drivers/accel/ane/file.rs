// SPDX-License-Identifier: GPL-2.0
// Copyright 2026 The Gravity Linux Contributors

use crate::{
    driver::{AneDevice, AneDrmDriver, RegistrationData},
    gem::{AneObject, MAX_BO_SIZE},
    job::{BufferRange, Job, Pending},
    program::{Program, MAX_BINDINGS, MAX_TEXT_BYTES},
};
use core::{
    mem::{size_of_val, MaybeUninit},
    sync::atomic::AtomicU32,
};
use kernel::{
    dma_fence::FenceChain,
    drm::{
        self,
        gem::BaseObject,
        sched::{Entity, Priority},
        syncobj::SyncObj,
        Registered,
    },
    new_mutex,
    prelude::*,
    sync::{Arc, Mutex},
    uaccess::{UserPtr, UserSlice, UserSliceReader},
    uapi,
};

const MAX_SYNCS: usize = 32;

struct State {
    entity: Option<Entity<Job>>,
    next_program: u32,
    programs: KVec<(u32, Program)>,
}

#[pin_data]
pub(crate) struct File {
    #[pin]
    state: Mutex<State>,
    pending: Arc<AtomicU32>,
}

impl drm::file::DriverFile for File {
    type Driver = AneDrmDriver;

    fn open(_dev: &AneDevice<Registered>) -> Result<Pin<KBox<Self>>> {
        let pending = Arc::new(AtomicU32::new(0), GFP_KERNEL)?;
        KBox::pin_init(
            pin_init!(Self {
                state <- new_mutex!(State {
                    entity: None,
                    next_program: 1,
                    programs: KVec::new(),
                }),
                pending,
            }),
            GFP_KERNEL,
        )
        .map_err(Into::into)
    }

    fn as_raw(&self) -> *mut kernel::bindings::drm_file {
        core::ptr::null_mut()
    }
}

impl File {
    pub(crate) fn get_info(
        _dev: &AneDevice<Registered>,
        data: &RegistrationData<'_>,
        req: &mut uapi::drm_ane_get_info,
        _file: &drm::File<Self>,
    ) -> Result<u32> {
        if req.flags != 0
            || req.reserved != 0
            || req.reserved_topology != 0
            || req.reserved2 != [0; 2]
        {
            return Err(EINVAL);
        }
        req.chip_id = data.hardware.chip_id;
        req.binding_count = data.hardware.bindings;
        req.features = if data.firmware.is_some() {
            req.binding_count = MAX_BINDINGS as u32;
            u64::from(uapi::DRM_ANE_FEATURE_SUBMIT)
        } else {
            0
        };
        req.max_bo_size = MAX_BO_SIZE;
        req.num_dies = data.hardware.num_dies;
        req.num_engines_total = data.hardware.num_engines_total;
        req.num_cores_total = data.hardware.num_cores_total;
        Ok(0)
    }

    pub(crate) fn bo_create(
        dev: &AneDevice<Registered>,
        _data: &RegistrationData<'_>,
        req: &mut uapi::drm_ane_bo_create,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        if req.flags != 0 || req.handle != 0 {
            return Err(EINVAL);
        }
        let object = AneObject::allocate(dev, req.size)?;
        req.size = object.size().try_into()?;
        req.handle = object.create_handle(file)?;
        Ok(0)
    }

    pub(crate) fn bo_mmap_offset(
        _dev: &AneDevice<Registered>,
        _data: &RegistrationData<'_>,
        req: &mut uapi::drm_ane_bo_mmap_offset,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        if req.flags != 0 {
            return Err(EINVAL);
        }
        let object = <drm::gem::shmem::Object<AneObject>>::lookup_handle(file, req.handle)?;
        req.offset = object.create_mmap_offset()?;
        Ok(0)
    }
    pub(crate) fn program_upload(
        _dev: &AneDevice<Registered>,
        data: &RegistrationData<'_>,
        req: &mut uapi::drm_ane_program_upload,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        if req.flags != 0 || req.handle != 0 || req.reserved != 0 {
            return Err(EINVAL);
        }
        if data.firmware.is_none() {
            return Err(EOPNOTSUPP);
        }
        let size = usize::try_from(req.size)?;
        if size == 0 || size > MAX_TEXT_BYTES {
            return Err(EINVAL);
        }
        let mut text = [0; MAX_TEXT_BYTES];
        UserSlice::new(UserPtr::from_addr(req.data.try_into()?), size)
            .reader()
            .read_slice(&mut text[..size])?;
        let program = Program::validate(&text[..size])?;
        let inner = file.inner();
        let mut state = inner.state.lock();
        if state.programs.len() >= 256 {
            return Err(ENOSPC);
        }
        let handle = state.next_program;
        let next = handle.checked_add(1).ok_or(ENOSPC)?;
        state.programs.push((handle, program), GFP_KERNEL)?;
        state.next_program = next;
        req.handle = handle;
        Ok(0)
    }

    pub(crate) fn program_destroy(
        _dev: &AneDevice<Registered>,
        _data: &RegistrationData<'_>,
        req: &mut uapi::drm_ane_program_destroy,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        if req.flags != 0 {
            return Err(EINVAL);
        }
        let inner = file.inner();
        let mut state = inner.state.lock();
        let index = state
            .programs
            .iter()
            .position(|entry| entry.0 == req.handle)
            .ok_or(ENOENT)?;
        state.programs.remove(index).map_err(|_| ENOENT)?;
        Ok(0)
    }

    pub(crate) fn submit(
        dev: &AneDevice<Registered>,
        data: &RegistrationData<'_>,
        req: &mut uapi::drm_ane_submit,
        file: &drm::File<Self>,
    ) -> Result<u32> {
        let in_count = req.in_sync_count as usize;
        let out_count = req.out_sync_count as usize;
        let binding_count = req.binding_count as usize;
        if req.flags != 0
            || !(1..=MAX_BINDINGS).contains(&binding_count)
            || in_count > MAX_SYNCS
            || !(1..=MAX_SYNCS).contains(&out_count)
        {
            return Err(EINVAL);
        }

        // Snapshot and validate the sync descriptors before looking up any
        // resources or reserving a job. Use the same snapshot for fence lookup.
        let mut syncs = [uapi::drm_ane_sync {
            handle: 0,
            flags: 0,
            point: 0,
        }; 2 * MAX_SYNCS];
        let (in_syncs, out_syncs) = syncs[..in_count + out_count].split_at_mut(in_count);
        read_syncs(req.in_syncs, in_syncs)?;
        read_syncs(req.out_syncs, out_syncs)?;

        let scheduler = data.scheduler.as_ref().ok_or(EOPNOTSUPP)?;
        let inner = file.inner();
        let pending = Pending::new(&inner.pending)?;
        let mut reader = UserSlice::new(
            UserPtr::from_addr(req.bindings.try_into()?),
            binding_count * size_of::<uapi::drm_ane_binding>(),
        )
        .reader();
        let mut descriptors =
            KVec::<uapi::drm_ane_binding>::with_capacity(binding_count, GFP_KERNEL)?;
        for _ in 0..binding_count {
            // SAFETY: This UAPI struct contains only fixed-width integers.
            descriptors.push(unsafe { read_record(&mut reader) }?, GFP_KERNEL)?;
        }
        let program = inner
            .state
            .lock()
            .programs
            .iter()
            .find(|p| p.0 == req.program)
            .ok_or(ENOENT)?
            .1;
        let resources = program.resources();
        if resources.len() != binding_count {
            return Err(EINVAL);
        }
        let mut bindings = KVec::with_capacity(binding_count, GFP_KERNEL)?;
        for resource in resources {
            let descriptor = descriptors
                .iter()
                .find(|binding| binding.resource == resource.id)
                .ok_or(EINVAL)?;
            if descriptor.length != resource.size as u64 {
                return Err(EINVAL);
            }
            bindings.push(
                map_range(file, descriptor.handle, descriptor.offset, resource.size)?,
                GFP_KERNEL,
            )?;
        }
        let completion = map_range(
            file,
            req.result_handle,
            req.result_offset,
            size_of::<uapi::drm_ane_result>(),
        )?;
        if bindings.iter().any(|binding| completion.overlaps(binding)) {
            return Err(EINVAL);
        }

        let mut dependencies = KVec::with_capacity(in_count, GFP_KERNEL)?;
        for sync in in_syncs {
            dependencies.push(
                SyncObj::find_fence(file, sync.handle, sync.point)?,
                GFP_KERNEL,
            )?;
        }
        let mut signals = KVec::with_capacity(out_count, GFP_KERNEL)?;
        for sync in out_syncs {
            if signals
                .iter()
                .any(|(handle, _, _, _)| *handle == sync.handle)
            {
                return Err(EINVAL);
            }
            let obj = SyncObj::lookup_handle(file, sync.handle)?;
            let chain = if sync.point != 0 {
                Some(FenceChain::new()?)
            } else {
                None
            };
            signals.push((sync.handle, sync.point, obj, chain), GFP_KERNEL)?;
        }

        let mut state = inner.state.lock();
        if state.entity.is_none() {
            state.entity = Some(Entity::new(scheduler, Priority::Normal)?);
        }
        let mut job = state.entity.as_mut().ok_or(ENODEV)?.new_job(
            1,
            Job {
                dev: (&**dev).into(),
                program,
                bindings,
                completion,
                dependencies,
                _pending: pending,
            },
        )?;
        // The scheduler owns dependency references. Keep separate references
        // in the job to propagate dependency errors into the result record.
        for index in 0..job.dependencies.len() {
            let fence = job.dependencies[index].clone();
            job.add_dependency(fence)?;
        }
        let mut job = job.arm();
        let finished = job.fences().finished();
        for (_, point, obj, chain) in signals {
            if let Some(chain) = chain {
                obj.add_point(chain, &finished, point);
            } else {
                obj.replace_fence(Some(&finished));
            }
        }
        job.push();
        Ok(0)
    }
}

fn map_range(
    file: &drm::File<File>,
    handle: u32,
    offset: u64,
    length: usize,
) -> Result<BufferRange> {
    let offset = usize::try_from(offset)?;
    let object = <drm::gem::shmem::Object<AneObject>>::lookup_handle(file, handle)?;
    if offset % 8 != 0
        || offset
            .checked_add(length)
            .is_none_or(|end| end > object.size())
    {
        return Err(EINVAL);
    }
    Ok(BufferRange {
        map: object.owned_vmap()?,
        offset,
        length,
    })
}

fn read_syncs(ptr: u64, syncs: &mut [uapi::drm_ane_sync]) -> Result {
    if syncs.is_empty() && ptr != 0 {
        return Err(EINVAL);
    }
    let mut reader =
        UserSlice::new(UserPtr::from_addr(ptr.try_into()?), size_of_val(syncs)).reader();
    for sync in syncs {
        // SAFETY: This UAPI struct contains only fixed-width integers.
        *sync = unsafe { read_record(&mut reader) }?;
        if sync.flags != 0 || sync.handle == 0 {
            return Err(EINVAL);
        }
    }
    Ok(())
}

/// Copy a bindgen record containing only integers from userspace.
///
/// SAFETY: All bit patterns of the chosen type must be valid.
unsafe fn read_record<T>(reader: &mut UserSliceReader) -> Result<T> {
    let mut value = MaybeUninit::<T>::uninit();
    // SAFETY: The slice covers the whole writable allocation and its
    // elements allow uninitialized bytes.
    let buffer = unsafe {
        core::slice::from_raw_parts_mut(
            value.as_mut_ptr().cast::<MaybeUninit<u8>>(),
            size_of::<T>(),
        )
    };
    reader.read_raw(buffer)?;
    // SAFETY: The copy initialized every byte and the caller guarantees
    // that all input bit patterns are valid.
    Ok(unsafe { value.assume_init() })
}
