// SPDX-License-Identifier: GPL-2.0

//! Rust support related to IOMMU.

pub mod pgtable;

/// Map a read/write MMIO range into a bound device's current IOMMU domain.
///
/// # Safety
///
/// The caller must ensure that the physical range is valid for device MMIO,
/// the IOVA range is unused, and the device retains this domain while the
/// mapping is in use. The caller must arrange unmapping before reusing it.
pub unsafe fn map_device_mmio(
    dev: &crate::device::Device<crate::device::Bound>,
    iova: usize,
    paddr: u64,
    size: usize,
    flags: crate::alloc::Flags,
) -> crate::error::Result {
    // SAFETY: dev is a live, bound device. The domain pointer is used only
    // during this call; its mapping lifetime is the caller's responsibility.
    let domain = unsafe { crate::bindings::iommu_get_domain_for_dev(dev.as_raw()) };
    if domain.is_null() {
        return Err(crate::error::code::ENODEV);
    }
    // SAFETY: The caller guarantees valid physical/IOVA ranges and domain
    // lifetime. The protection bits intentionally describe device MMIO.
    crate::error::to_result(unsafe {
        crate::bindings::iommu_map(
            domain,
            iova,
            paddr,
            size,
            (crate::bindings::IOMMU_READ | crate::bindings::IOMMU_WRITE |
             crate::bindings::IOMMU_MMIO) as i32,
            flags.as_raw(),
        )
    })
}


/// Check that the DMA allocator excludes the entire requested IOVA range.
#[cfg(CONFIG_IOMMU_API)]
pub fn has_reserved_iova(
    dev: &crate::device::Device<crate::device::Bound>,
    start: u64,
    size: usize,
) -> bool {
    use crate::bindings;

    let Some(end) = start.checked_add(size as u64) else {
        return false;
    };
    let mut head = bindings::list_head {
        next: core::ptr::null_mut(),
        prev: core::ptr::null_mut(),
    };
    let list = &raw mut head;
    // SAFETY: The list stays at this address until all its entries are freed.
    // The device stays bound throughout the provider calls.
    unsafe {
        (*list).next = list;
        (*list).prev = list;
        bindings::iommu_get_resv_regions(dev.as_raw(), list);
        let mut entry = (*list).next;
        let mut found = false;
        while entry != list {
            // The IOMMU core populates the list with iommu_resv_region entries.
            let region = &*crate::container_of!(entry, bindings::iommu_resv_region, list);
            if region.type_ == bindings::iommu_resv_type_IOMMU_RESV_RESERVED
                && region.start <= start
                && region.start.checked_add(region.length as u64).is_some_and(|last| last >= end)
            {
                found = true;
                break;
            }
            entry = (*entry).next;
        }
        bindings::iommu_put_resv_regions(dev.as_raw(), list);
        found
    }
}

/// A fixed IOVA alias for a coherent DMA allocation.
///
/// The alias is removed before the allocation's original DMA mapping.
#[cfg(CONFIG_IOMMU_API)]
pub struct CoherentAlias<'a> {
    dev: &'a crate::device::Device<crate::device::Bound>,
    iova: usize,
    mapped: usize,
    memory: crate::dma::Coherent<[u64]>,
}

#[cfg(CONFIG_IOMMU_API)]
impl<'a> CoherentAlias<'a> {
    /// Create a zeroed, device-readable coherent allocation with a fixed alias.
    ///
    /// # Safety
    ///
    /// The caller must exclusively own the destination IOVA range in the DMA
    /// domain. The device must stop accessing the alias before it is dropped.
    pub unsafe fn new(
        dev: &'a crate::device::Device<crate::device::Bound>,
        iova: usize,
        size: usize,
        writable: bool,
    ) -> crate::error::Result<Self> {
        use crate::{bindings, error::to_result, page::PAGE_SIZE, prelude::*};

        if size == 0 || size % PAGE_SIZE != 0 || iova % PAGE_SIZE != 0 {
            return Err(EINVAL);
        }
        iova.checked_add(size).ok_or(EOVERFLOW)?;
        let memory = crate::dma::Coherent::zeroed_slice(dev, size / 8, GFP_KERNEL)?;
        // SAFETY: The device is bound for the lifetime of the alias.
        let domain = unsafe { bindings::iommu_get_domain_for_dev(dev.as_raw()) };
        if domain.is_null() {
            return Err(ENODEV);
        }
        let mut alias = Self {
            dev,
            iova,
            mapped: 0,
            memory,
        };
        let prot = bindings::IOMMU_READ
            | bindings::IOMMU_CACHE
            | if writable { bindings::IOMMU_WRITE } else { 0 };
        for offset in (0..size).step_by(PAGE_SIZE) {
            // SAFETY: The original DMA mapping is owned by memory and spans
            // every offset visited by this loop.
            let physical = unsafe {
                bindings::iommu_iova_to_phys(domain, alias.memory.dma_address() + offset as u64)
            };
            if physical == 0 {
                return Err(EFAULT);
            }
            // SAFETY: The caller owns the fixed IOVA and the backing page is
            // kept mapped until after the alias's Drop implementation.
            to_result(unsafe {
                bindings::iommu_map(
                    domain,
                    iova + offset,
                    physical,
                    PAGE_SIZE,
                    prot as i32,
                    bindings::GFP_KERNEL,
                )
            })?;
            alias.mapped += PAGE_SIZE;
        }
        Ok(alias)
    }

    /// Translate an IOVA from the device's default DMA domain.
    pub fn translate(dev: &crate::device::Device<crate::device::Bound>, iova: u64) -> Option<u64> {
        use crate::bindings;
        // SAFETY: The domain remains attached while the device is bound.
        let domain = unsafe { bindings::iommu_get_domain_for_dev(dev.as_raw()) };
        if domain.is_null() {
            return None;
        }
        // SAFETY: The domain is live and the lookup does not modify it.
        let addr = unsafe { bindings::iommu_iova_to_phys(domain, iova) };
        (addr != 0).then_some(addr)
    }

    /// Base address of the alias.
    pub fn iova(&self) -> usize {
        self.iova
    }

    /// Size of the backing allocation.
    pub fn size(&self) -> usize {
        self.memory.size()
    }

    /// CPU pointer to the coherent memory. The caller must synchronize DMA.
    pub fn as_ptr(&self) -> *mut u64 {
        self.memory.as_mut_ptr().cast()
    }
}

#[cfg(CONFIG_IOMMU_API)]
impl Drop for CoherentAlias<'_> {
    fn drop(&mut self) {
        use crate::bindings;
        if self.mapped != 0 {
            // SAFETY: dev is still bound and this alias owns exactly this
            // range. The caller has stopped DMA to it.
            unsafe {
                let domain = bindings::iommu_get_domain_for_dev(self.dev.as_raw());
                bindings::iommu_unmap(domain, self.iova, self.mapped);
            }
        }
    }
}

/// Opaque snapshot of an IOMMU-mapped reserved RAM region.
///
/// This is intended for platform firmware that modifies its own data segment.
#[cfg(CONFIG_IOMMU_API)]
pub struct ReservedSnapshot<'a> {
    backing: core::ptr::NonNull<u8>,
    contents: crate::alloc::VVec<u8>,
    dev: &'a crate::device::Device<crate::device::Bound>,
}

#[cfg(CONFIG_IOMMU_API)]
impl<'a> ReservedSnapshot<'a> {
    /// Snapshot a contiguous IOMMU-mapped region.
    ///
    /// # Safety
    ///
    /// The IOVA range must identify exclusively owned, reserved device RAM.
    /// The device must be stopped during the snapshot and any restore.
    pub unsafe fn new(
        dev: &'a crate::device::Device<crate::device::Bound>,
        iova: u64,
        size: usize,
    ) -> crate::error::Result<Self> {
        use crate::{bindings, error::from_err_ptr, page::PAGE_SIZE, prelude::*};
        use core::ptr::{copy_nonoverlapping, NonNull};

        if size == 0 || size % PAGE_SIZE != 0 || iova % PAGE_SIZE as u64 != 0 {
            return Err(EINVAL);
        }
        iova.checked_add(size as u64).ok_or(EOVERFLOW)?;
        let physical = CoherentAlias::translate(dev, iova).ok_or(ENOENT)?;
        for offset in (0..size).step_by(PAGE_SIZE) {
            let offset = offset as u64;
            if CoherentAlias::translate(dev, iova + offset) != physical.checked_add(offset) {
                return Err(EINVAL);
            }
        }
        let mut contents = VVec::new();
        contents.resize(size, 0, GFP_KERNEL)?;

        // SAFETY: The device is bound and the caller owns this reserved RAM.
        let backing = from_err_ptr(unsafe {
            bindings::devm_memremap(dev.as_raw(), physical, size, bindings::MEMREMAP_WC as _)
        })?;
        let backing = NonNull::new(backing.cast::<u8>()).ok_or(ENOMEM)?;
        // SAFETY: Both ranges are disjoint and valid for size bytes. The
        // caller's device is stopped for the duration of the snapshot.
        unsafe { copy_nonoverlapping(backing.as_ptr(), contents.as_mut_ptr(), size) };
        Ok(Self {
            backing,
            contents,
            dev,
        })
    }

    /// Restore the captured bytes to the firmware data segment.
    ///
    /// # Safety
    ///
    /// The caller must have stopped all device access to the backing memory.
    pub unsafe fn restore(&mut self) {
        // SAFETY: The retained reserved mapping spans contents.len() bytes.
        // The caller guarantees the device is stopped until the copy completes.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.contents.as_ptr(),
                self.backing.as_ptr(),
                self.contents.len(),
            )
        };
        crate::sync::barrier::dma_mb(crate::sync::barrier::Write);
    }
}

#[cfg(CONFIG_IOMMU_API)]
impl Drop for ReservedSnapshot<'_> {
    fn drop(&mut self) {
        // SAFETY: This mapping was made for this bound device.
        unsafe { crate::bindings::devm_memunmap(self.dev.as_raw(), self.backing.as_ptr().cast()) };
    }
}

// SAFETY: Access to the private snapshot and device mapping requires &mut self.
#[cfg(CONFIG_IOMMU_API)]
unsafe impl Send for ReservedSnapshot<'_> {}

/// Read the fault counter of the device's attached Apple DART streams.
#[cfg(CONFIG_APPLE_DART)]
pub fn apple_dart_fault_count(
    dev: &crate::device::Device<crate::device::Bound>,
) -> crate::error::Result<u64> {
    let mut count = 0;
    // SAFETY: dev stays bound while inspecting the attached provider and count
    // points to one writable u64. The C function checks the provider type.
    crate::error::to_result(unsafe {
        crate::bindings::apple_dart_fault_count(dev.as_raw(), &mut count)
    })?;
    Ok(count)
}
