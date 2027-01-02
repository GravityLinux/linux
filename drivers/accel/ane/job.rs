// SPDX-License-Identifier: GPL-2.0
// Copyright 2026 The Gravity Linux Contributors

use core::sync::atomic::{AtomicU32, Ordering};
use kernel::{
    dma_fence::{Fence, RawDmaFence},
    drm::{gem::shmem::VMapOwned, sched},
    io::Io,
    prelude::*,
    sync::{aref::ARef, Arc},
    uapi,
};

use crate::{
    driver::{AneDevice, RuntimePmGuard},
    firmware::Tensor,
    gem::AneObject,
    program::Program,
};

pub(crate) struct BufferRange {
    pub(crate) map: VMapOwned<AneObject>,
    pub(crate) offset: usize,
    pub(crate) length: usize,
}

impl BufferRange {
    pub(crate) fn overlaps(&self, other: &Self) -> bool {
        core::ptr::eq(self.map.owner(), other.map.owner())
            && self.offset < other.offset + other.length
            && other.offset < self.offset + self.length
    }
}

impl Tensor for BufferRange {
    fn read(&self, word: usize) -> Result<u64> {
        self.map.try_read64(self.offset + word * 8)
    }

    fn write(&self, word: usize, value: u64) -> Result {
        self.map.try_write64(value, self.offset + word * 8)
    }
}

pub(crate) struct Job {
    pub(crate) dev: ARef<AneDevice>,
    pub(crate) program: Program,
    pub(crate) bindings: KVec<BufferRange>,
    pub(crate) completion: BufferRange,
    pub(crate) dependencies: KVec<Fence>,
    pub(crate) _pending: Pending,
}

pub(crate) struct Pending(Arc<AtomicU32>);

impl Pending {
    pub(crate) fn new(counter: &Arc<AtomicU32>) -> Result<Self> {
        const MAX_JOBS: u32 = 256;
        counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                (count < MAX_JOBS).then_some(count + 1)
            })
            .map_err(|_| EAGAIN)?;
        Ok(Self(counter.clone()))
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Job {
    fn run_hardware(&self) -> Result<Option<u64>> {
        for dependency in self.dependencies.iter() {
            let status = dependency.status();
            if status < 0 {
                return Err(Error::from_errno(status));
            }
        }
        // SAFETY: Only an ioctl on a registered device creates a Job. Its
        // DRM device ref remains valid after unplug; the guard handles unbind.
        let registered =
            unsafe { self.dev.registration_guard_assuming_registered() }.ok_or(ENODEV)?;
        registered.registration_data_with(|data| {
            let firmware = data.firmware.as_ref().ok_or(ENODEV)?;
            let _pm = RuntimePmGuard::get(data.dev)?;
            let mut fw = firmware.lock();
            fw.execute(self.program, &self.bindings)
        })
    }

    fn publish(&self, result: Result<Option<u64>>) {
        let (status, flags, elapsed_ns) = match result {
            Ok(Some(elapsed)) => (0, uapi::DRM_ANE_RESULT_TIMING_VALID, elapsed),
            Ok(None) => (0, 0, 0),
            Err(err) => (err.to_errno(), 0, 0),
        };
        let map = &self.completion.map;
        let base = self.completion.offset;
        // The submit ioctl validates all these fields are in the mapped GEM
        // range. The scheduler signals the fence only after this method returns.
        let _ = map.try_write32(
            status as u32,
            base + core::mem::offset_of!(uapi::drm_ane_result, status),
        );
        let _ = map.try_write32(
            flags,
            base + core::mem::offset_of!(uapi::drm_ane_result, flags),
        );
        let _ = map.try_write64(
            elapsed_ns,
            base + core::mem::offset_of!(uapi::drm_ane_result, elapsed_ns),
        );
        let reserved = base + core::mem::offset_of!(uapi::drm_ane_result, reserved);
        let _ = map.try_write64(0, reserved);
        let _ = map.try_write64(0, reserved + 8);
    }
}

impl sched::JobImpl for Job {
    fn run(job: &mut sched::Job<Self>) -> Result<Option<Fence>> {
        let result = job.run_hardware();
        job.publish(result);
        result.map(|_| None)
    }

    fn timed_out(job: &mut sched::Job<Self>) -> sched::Status {
        // run() waits for the firmware with a bounded deadline and recovers
        // the engine before returning. No parent fence remains to time out.
        job.publish(Err(ETIMEDOUT));
        sched::Status::NoDevice
    }

    fn cancel(job: &mut sched::Job<Self>) {
        job.publish(Err(ECANCELED));
    }
}
