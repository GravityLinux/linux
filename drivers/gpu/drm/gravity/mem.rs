// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Checked coherent DMA memory buffers, ARM64 cache-maintenance and TLB
//! invalidation helpers, and hardware timebase reads.

#![expect(dead_code)]

use core::ptr::NonNull;

use kernel::{
    bindings,
    device::{
        Bound,
        Device, //
    },
    dma::Coherent,
    io::{
        IoSysMap,
        Region,
        SysMem, //
    },
    prelude::*, //
};

use crate::{
    dt::{
        MemoryRegion,
        ReservedRegions, //
    },
    hw::regs::uat, //
};

/// Apple Silicon L1D / Point-of-Coherency cacheline size (64 bytes).
pub(crate) const DCACHE_LINE_SIZE: usize = 64;

/// Default Apple Silicon ARM architectural timer frequency (24 MHz).
const DEFAULT_TIMEBASE_HZ: u64 = 24_000_000;

/// Full system data synchronization barrier (`dsb sy`).
#[inline]
pub(crate) fn dsb_sy() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `dsb sy` is a pure memory-ordering barrier with no side effects
    // on Rust memory invariants.
    unsafe {
        core::arch::asm!("dsb sy", options(nostack, preserves_flags));
    }
}

/// Outer-shareable store-ordering barrier (`dmb oshst`) for coherent DMA publication.
#[inline]
pub(crate) fn dmb_oshst() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `dmb oshst` is a pure memory-ordering barrier.
    unsafe {
        core::arch::asm!("dmb oshst", options(nostack, preserves_flags));
    }
}

/// Outer-shareable load-ordering barrier (`dmb oshld`) for coherent DMA observation.
#[inline]
pub(crate) fn dmb_oshld() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: `dmb oshld` is a pure memory-ordering barrier.
    unsafe {
        core::arch::asm!("dmb oshld", options(nostack, preserves_flags));
    }
}

/// Broadcast inner-shareable EL1 TLB invalidation (`tlbi vmalle1os`) bracketed
/// by `dsb sy` and `isb` so the GPU UAT observes updated TTBAT / boot tables.
#[inline]
pub(crate) fn tlbi_vmalle1os() {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Architectural TLB maintenance instruction; preserves all GPRs
    // and Rust memory invariants. Encoded directly as `.inst 0xd508811f` so
    // it assembles cleanly under baseline ARMv8-A target flags.
    unsafe {
        core::arch::asm!(
            "dsb sy",
            ".inst 0xd508811f",
            "dsb sy",
            "isb",
            options(nostack, preserves_flags)
        );
    }
}

/// Broadcast outer-shareable ASID-targeted TLB invalidation (`tlbi aside1os, x0`)
/// bracketed by `dsb sy` and `isb` so the GPU UAT drops stale `nG = 1` user-VM
/// translations for `asid` (`1..=63`) on live unmap/remap or `TTBAT` update.
#[inline]
pub(crate) fn tlbi_aside1os(asid: u16) {
    #[cfg(target_arch = "aarch64")]
    // SAFETY: Architectural `TLBI ASIDE1OS, X0` (`FEAT_TLBIOS`, present on
    // Apple Silicon M4/A18/M5) takes `(asid << 48)` in `x0` and preserves all
    // Rust memory invariants.
    unsafe {
        let arg = u64::from(asid) << 48;
        core::arch::asm!(
            "dsb sy",
            ".inst 0xd5088140",
            "dsb sy",
            "isb",
            in("x0") arg,
            options(nostack, preserves_flags)
        );
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = asid;
}

/// Broadcast outer-shareable VA+ASID TLB invalidation (`tlbi vae1os, x0`) over
/// `[va, va + len)` in 16 KiB UAT page steps, falling back to ASID-scoped
/// `tlbi aside1os` for large ranges. Never issues system-wide `tlbi vmalle1os`.
#[inline]
pub(crate) fn tlbi_va_range(asid: u16, va: u64, len: u64) {
    #[cfg(target_arch = "aarch64")]
    {
        let page = uat::PAGE_SIZE as u64;
        let pages = len / page;
        if pages == 0 {
            return;
        }
        if pages <= 64 {
            let asid_bits = u64::from(asid) << 48;
            let mut cur = va & !uat::PAGE_OFFSET_MASK;
            let end = cur.saturating_add(pages * page);
            // SAFETY: Architectural `TLBI VAE1OS, X0` (`op1=0, CRn=8, CRm=1, op2=1, Rt=0`).
            unsafe {
                core::arch::asm!("dsb sy", options(nostack, preserves_flags));
                while cur < end {
                    let arg = asid_bits | ((cur >> 12) & 0x0000_0fff_ffff_fffc);
                    core::arch::asm!(
                        ".inst 0xd5088120",
                        in("x0") arg,
                        options(nostack, preserves_flags)
                    );
                    cur += page;
                }
                core::arch::asm!("dsb sy", "isb", options(nostack, preserves_flags));
            }
        } else {
            tlbi_aside1os(asid);
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = (asid, va, len);
}

/// Clean CPU data cache to Point of Coherency (`dc cvac`) over `[ptr, ptr + len)`
/// followed by a full system `dsb sy`.
///
/// # Safety
///
/// `[ptr, ptr + len)` must point to a valid mapped kernel virtual memory range.
#[inline]
pub(crate) unsafe fn clean_dcache_range(ptr: *const u8, len: usize) {
    if len == 0 {
        return;
    }
    #[cfg(target_arch = "aarch64")]
    {
        let start = (ptr as usize) & !(DCACHE_LINE_SIZE - 1);
        let end = (ptr as usize).saturating_add(len);
        let mut addr = start;
        while addr < end {
            // SAFETY: Caller guarantees `[ptr, ptr + len)` is mapped kernel RAM;
            // `dc cvac` only cleans cachelines to PoC.
            unsafe {
                core::arch::asm!("dc cvac, {0}", in(reg) addr, options(nostack, preserves_flags));
            }
            addr += DCACHE_LINE_SIZE;
        }
        dsb_sy();
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = ptr;
}

/// Clean and invalidate CPU data cache (`dc civac`) over `[ptr, ptr + len)`
/// followed by `dsb sy`.
///
/// # Safety
///
/// `[ptr, ptr + len)` must point to a valid mapped kernel virtual memory range.
#[inline]
pub(crate) unsafe fn clean_invalidate_dcache_range(ptr: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    #[cfg(target_arch = "aarch64")]
    {
        let start = (ptr as usize) & !(DCACHE_LINE_SIZE - 1);
        let end = (ptr as usize).saturating_add(len);
        let mut addr = start;
        while addr < end {
            // SAFETY: Caller guarantees `[ptr, ptr + len)` is mapped kernel RAM.
            unsafe {
                core::arch::asm!("dc civac, {0}", in(reg) addr, options(nostack, preserves_flags));
            }
            addr += DCACHE_LINE_SIZE;
        }
        dsb_sy();
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = ptr;
}

/// Invalidate CPU data cache (`dc ivac`) over `[ptr, ptr + len)` followed by
/// `dsb sy`, ensuring subsequent CPU reads observe device-written data.
///
/// # Safety
///
/// `[ptr, ptr + len)` must be mapped, cacheline-aligned kernel RAM exclusively
/// owned for readback (no dirty CPU writes to preserve).
#[inline]
pub(crate) unsafe fn invalidate_dcache_range(ptr: *mut u8, len: usize) {
    if len == 0 {
        return;
    }
    #[cfg(target_arch = "aarch64")]
    {
        let start = (ptr as usize) & !(DCACHE_LINE_SIZE - 1);
        let end = (ptr as usize).saturating_add(len);
        let mut addr = start;
        while addr < end {
            // SAFETY: Caller guarantees exclusive cacheline-aligned range.
            unsafe {
                core::arch::asm!("dc ivac, {0}", in(reg) addr, options(nostack, preserves_flags));
            }
            addr += DCACHE_LINE_SIZE;
        }
        dsb_sy();
    }
    #[cfg(not(target_arch = "aarch64"))]
    let _ = ptr;
}

/// Read the ARM64 virtual counter (`cntvct_el0`).
#[inline]
pub(crate) fn read_cntvct_el0() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let val: u64;
        // SAFETY: `cntvct_el0` is a read-only architectural counter register.
        unsafe {
            core::arch::asm!("mrs {0}, cntvct_el0", out(reg) val, options(nomem, nostack, preserves_flags));
        }
        val
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        0
    }
}

/// Read the ARM64 counter frequency (`cntfrq_el0`), falling back to 24 MHz.
#[inline]
pub(crate) fn read_cntfrq_el0() -> u64 {
    #[cfg(target_arch = "aarch64")]
    {
        let val: u64;
        // SAFETY: `cntfrq_el0` is a read-only architectural system register.
        unsafe {
            core::arch::asm!("mrs {0}, cntfrq_el0", out(reg) val, options(nomem, nostack, preserves_flags));
        }
        if val != 0 {
            val
        } else {
            DEFAULT_TIMEBASE_HZ
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        DEFAULT_TIMEBASE_HZ
    }
}

/// Current GPU/SoC hardware timestamp in nanoseconds (`1 GHz` UAPI timebase).
///
/// Uses pure 64-bit quotient/remainder arithmetic (`rem < freq`, so
/// `rem * 1_000_000_000` fits in `u64` for any sub-18 GHz counter) to avoid
/// emitting a 128-bit `__udivti3` libcall in the kernel.
#[inline]
pub(crate) fn gpu_timestamp_ns() -> u64 {
    let ticks = read_cntvct_el0();
    let freq = read_cntfrq_el0();
    let secs = ticks / freq;
    let rem = ticks % freq;
    secs.saturating_mul(1_000_000_000)
        .saturating_add((rem.saturating_mul(1_000_000_000)) / freq)
}

/// Checked coherent DMA byte buffer allocated for firmware or driver metadata.
pub(crate) struct DmaBuffer {
    inner: Coherent<[u8]>,
}

impl DmaBuffer {
    /// Allocate a zero-initialized coherent DMA buffer of `size` bytes
    /// (must be non-zero and 16 KiB UAT page-aligned).
    pub(crate) fn new_zeroed(dev: &Device<Bound>, size: usize) -> Result<Self> {
        if size == 0 || (size & (uat::PAGE_SIZE - 1)) != 0 {
            return Err(EINVAL);
        }
        let inner = Coherent::<u8>::zeroed_slice(dev, size, GFP_KERNEL)?;
        // SAFETY: `inner` owns `size` mapped bytes starting at `as_ptr()`.
        unsafe { clean_dcache_range(inner.as_ptr().cast(), size) };
        Ok(Self { inner })
    }

    /// Physical / DMA base address of this buffer.
    #[inline]
    pub(crate) fn dma_addr(&self) -> u64 {
        self.inner.dma_address() as u64
    }

    /// Byte length of this buffer.
    #[inline]
    pub(crate) fn size(&self) -> usize {
        self.inner.len()
    }

    /// Write `src` at `offset` into coherent DMA memory.
    pub(crate) fn write_bytes(&mut self, offset: usize, src: &[u8]) -> Result {
        let end = offset.checked_add(src.len()).ok_or(EINVAL)?;
        if end > self.size() {
            return Err(EINVAL);
        }
        let dst = self.inner.as_mut_ptr().cast::<u8>();
        // SAFETY: `offset + src.len() <= self.size()` and `&mut self` guarantees
        // exclusive CPU write access while staging.
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), dst.add(offset), src.len());
        }
        Ok(())
    }

    /// Read bytes starting at `offset` into `dst` (bounds-checked).
    pub(crate) fn read_bytes(&self, offset: usize, dst: &mut [u8]) -> Result {
        let end = offset.checked_add(dst.len()).ok_or(EINVAL)?;
        if end > self.size() {
            return Err(EINVAL);
        }
        let src = self.inner.as_ptr().cast::<u8>();
        // SAFETY: `offset + dst.len() <= self.size()` is checked above.
        unsafe {
            core::ptr::copy_nonoverlapping(src.add(offset), dst.as_mut_ptr(), dst.len());
        }
        Ok(())
    }

    /// Write one little-endian `u64` at `offset` and clean its cacheline.
    pub(crate) fn write_u64_le(&mut self, offset: usize, val: u64) -> Result {
        self.write_bytes(offset, &val.to_le_bytes())
    }

    /// Read one little-endian `u64` from `offset`.
    pub(crate) fn read_u64_le(&self, offset: usize) -> Result<u64> {
        let mut raw = [0u8; 8];
        self.read_bytes(offset, &mut raw)?;
        Ok(u64::from_le_bytes(raw))
    }

    /// Zero `[offset, offset + len)` in coherent DMA memory.
    pub(crate) fn zero_range(&mut self, offset: usize, len: usize) -> Result {
        let end = offset.checked_add(len).ok_or(EINVAL)?;
        if end > self.size() {
            return Err(EINVAL);
        }
        let dst = self.inner.as_mut_ptr().cast::<u8>();
        // SAFETY: `offset + len <= self.size()` and `&mut self` is exclusive.
        unsafe {
            core::ptr::write_bytes(dst.add(offset), 0, len);
        }
        Ok(())
    }

    /// Clean and invalidate `[offset, offset + len)` (`dc civac + dsb sy`).
    pub(crate) fn clean_invalidate_range(&self, offset: usize, len: usize) -> Result {
        let end = offset.checked_add(len).ok_or(EINVAL)?;
        if end > self.size() {
            return Err(EINVAL);
        }
        let base = self.inner.as_ptr().cast::<u8>() as *mut u8;
        // SAFETY: `[offset, end)` lies within this owned DMA buffer.
        unsafe { clean_invalidate_dcache_range(base.add(offset), len) };
        Ok(())
    }

    /// Invalidate `[offset, offset + len)` (`dc ivac + dsb sy`) before reading
    /// firmware-written words.
    pub(crate) fn invalidate_range(&self, offset: usize, len: usize) -> Result {
        let end = offset.checked_add(len).ok_or(EINVAL)?;
        if end > self.size() {
            return Err(EINVAL);
        }
        let base = self.inner.as_ptr().cast::<u8>() as *mut u8;
        // SAFETY: `[offset, end)` lies within this owned DMA buffer.
        unsafe { invalidate_dcache_range(base.add(offset), len) };
        Ok(())
    }

    /// Read one firmware-updated little-endian `u32` from coherent DMA memory.
    pub(crate) fn read_fw_u32(&self, offset: usize) -> Result<u32> {
        let end = offset.checked_add(4).ok_or(EINVAL)?;
        if end > self.size() || (offset & 3) != 0 {
            return Err(EINVAL);
        }
        let ptr = self.inner.as_ptr().cast::<u8>();
        // SAFETY: Bounds and 4-byte alignment verified above.
        let val = u32::from_le(unsafe {
            core::ptr::read_volatile(ptr.add(offset).cast::<u32>())
        });
        dmb_oshld();
        Ok(val)
    }

    /// Read one firmware-updated little-endian `u64` from coherent DMA memory.
    pub(crate) fn read_fw_u64(&self, offset: usize) -> Result<u64> {
        let end = offset.checked_add(8).ok_or(EINVAL)?;
        if end > self.size() || (offset & 7) != 0 {
            return Err(EINVAL);
        }
        let ptr = self.inner.as_ptr().cast::<u8>();
        // SAFETY: Bounds and 8-byte alignment verified above.
        let val = u64::from_le(unsafe {
            core::ptr::read_volatile(ptr.add(offset).cast::<u64>())
        });
        dmb_oshld();
        Ok(val)
    }

    /// Write one little-endian `u32` into coherent DMA memory.
    pub(crate) fn write_fw_u32(&mut self, offset: usize, val: u32) -> Result {
        let end = offset.checked_add(4).ok_or(EINVAL)?;
        if end > self.size() || (offset & 3) != 0 {
            return Err(EINVAL);
        }
        let ptr = self.inner.as_mut_ptr().cast::<u8>();
        // SAFETY: Bounds and 4-byte alignment verified above.
        unsafe {
            core::ptr::write_volatile(ptr.add(offset).cast::<u32>(), val.to_le());
        }
        Ok(())
    }

    /// Write one little-endian `u64` into coherent DMA memory.
    pub(crate) fn write_fw_u64(&mut self, offset: usize, val: u64) -> Result {
        let end = offset.checked_add(8).ok_or(EINVAL)?;
        if end > self.size() || (offset & 7) != 0 {
            return Err(EINVAL);
        }
        let ptr = self.inner.as_mut_ptr().cast::<u8>();
        // SAFETY: Bounds and 8-byte alignment verified above.
        unsafe {
            core::ptr::write_volatile(ptr.add(offset).cast::<u64>(), val.to_le());
        }
        Ok(())
    }
}

/// CPU write-back mapping of a bootloader-reserved GPU physical RAM carveout
/// (`ttbs`, `pagetables`, `l2`, `handoff`, `firmware`, `firmware-secondary`).
pub(crate) struct ReservedMem {
    phys_base: u64,
    ptr: NonNull<u8>,
    size: usize,
}

// SAFETY: `ReservedMem` owns an exclusive `memremap` virtual mapping whose
// lifetime matches `Self`; concurrent synchronization is enforced by `&mut self`
// or caller mutexes.
unsafe impl Send for ReservedMem {}
// SAFETY: Shared references only perform bounds-checked reads or explicit
// cache-maintenance instructions on mapped RAM.
unsafe impl Sync for ReservedMem {}

impl ReservedMem {
    /// Remap a validated bootloader-reserved memory region using `MEMREMAP_WB`.
    pub(crate) fn map(region: MemoryRegion) -> Result<Self> {
        let size = usize::try_from(region.size).map_err(|_| EINVAL)?;
        if size == 0 || (region.base & uat::PAGE_OFFSET_MASK) != 0 {
            return Err(EINVAL);
        }
        // SAFETY: `region` is a validated reserved-memory carveout from DT;
        // `MEMREMAP_WB` maps reserved RAM without MMIO side effects.
        let raw = unsafe {
            bindings::memremap(
                region.base as bindings::resource_size_t,
                size,
                bindings::MEMREMAP_WB as usize,
            )
        };
        let ptr = NonNull::new(raw.cast::<u8>()).ok_or(ENOMEM)?;
        Ok(Self {
            phys_base: region.base,
            ptr,
            size,
        })
    }

    #[inline]
    pub(crate) fn phys_base(&self) -> u64 {
        self.phys_base
    }

    #[inline]
    pub(crate) fn size(&self) -> usize {
        self.size
    }

    #[inline]
    pub(crate) fn contains(&self, phys: u64, len: usize) -> Option<usize> {
        let off = phys.checked_sub(self.phys_base)?;
        let off_usize = usize::try_from(off).ok()?;
        let end = off_usize.checked_add(len)?;
        (end <= self.size).then_some(off_usize)
    }

    pub(crate) fn read_bytes(&self, offset: usize, dst: &mut [u8]) -> Result {
        let end = offset.checked_add(dst.len()).ok_or(EINVAL)?;
        if end > self.size {
            return Err(EINVAL);
        }
        dmb_oshld();
        // SAFETY: `[offset, end)` lies within the live `memremap` region.
        unsafe {
            core::ptr::copy_nonoverlapping(
                self.ptr.as_ptr().add(offset),
                dst.as_mut_ptr(),
                dst.len(),
            );
        }
        Ok(())
    }

    pub(crate) fn write_bytes(&mut self, offset: usize, src: &[u8]) -> Result {
        let end = offset.checked_add(src.len()).ok_or(EINVAL)?;
        if end > self.size {
            return Err(EINVAL);
        }
        // SAFETY: `[offset, end)` lies within the live `memremap` region.
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), self.ptr.as_ptr().add(offset), src.len());
        }
        Ok(())
    }

    pub(crate) fn zero_range(&mut self, offset: usize, len: usize) -> Result {
        let end = offset.checked_add(len).ok_or(EINVAL)?;
        if end > self.size {
            return Err(EINVAL);
        }
        // SAFETY: `[offset, end)` lies within the live `memremap` region.
        unsafe {
            core::ptr::write_bytes(self.ptr.as_ptr().add(offset), 0, len);
        }
        Ok(())
    }

    pub(crate) fn clean_invalidate_range(&self, offset: usize, len: usize) -> Result {
        let end = offset.checked_add(len).ok_or(EINVAL)?;
        if end > self.size {
            return Err(EINVAL);
        }
        // SAFETY: `[offset, end)` lies within the live `memremap` region.
        unsafe { clean_invalidate_dcache_range(self.ptr.as_ptr().add(offset), len) };
        Ok(())
    }

    pub(crate) fn invalidate_range(&self, offset: usize, len: usize) -> Result {
        let end = offset.checked_add(len).ok_or(EINVAL)?;
        if end > self.size {
            return Err(EINVAL);
        }
        // SAFETY: `[offset, end)` lies within the live `memremap` region.
        unsafe { invalidate_dcache_range(self.ptr.as_ptr().add(offset), len) };
        Ok(())
    }

    pub(crate) fn read_u32_le(&self, offset: usize) -> Result<u32> {
        let end = offset.checked_add(4).ok_or(EINVAL)?;
        if end > self.size || (offset & 3) != 0 {
            return Err(EINVAL);
        }
        // SAFETY: Bounds and 4-byte alignment verified above.
        let val = u32::from_le(unsafe {
            core::ptr::read_volatile(self.ptr.as_ptr().add(offset).cast::<u32>())
        });
        dmb_oshld();
        Ok(val)
    }

    pub(crate) fn read_u64_le(&self, offset: usize) -> Result<u64> {
        let end = offset.checked_add(8).ok_or(EINVAL)?;
        if end > self.size || (offset & 7) != 0 {
            return Err(EINVAL);
        }
        // SAFETY: Bounds and 8-byte alignment verified above.
        let val = u64::from_le(unsafe {
            core::ptr::read_volatile(self.ptr.as_ptr().add(offset).cast::<u64>())
        });
        dmb_oshld();
        Ok(val)
    }

    pub(crate) fn write_u32_le(&mut self, offset: usize, val: u32) -> Result {
        let end = offset.checked_add(4).ok_or(EINVAL)?;
        if end > self.size || (offset & 3) != 0 {
            return Err(EINVAL);
        }
        // SAFETY: Bounds and 4-byte alignment verified above.
        unsafe {
            core::ptr::write_volatile(self.ptr.as_ptr().add(offset).cast::<u32>(), val.to_le());
        }
        Ok(())
    }

    pub(crate) fn write_u64_le(&mut self, offset: usize, val: u64) -> Result {
        let end = offset.checked_add(8).ok_or(EINVAL)?;
        if end > self.size || (offset & 7) != 0 {
            return Err(EINVAL);
        }
        // SAFETY: Bounds and 8-byte alignment verified above.
        unsafe {
            core::ptr::write_volatile(self.ptr.as_ptr().add(offset).cast::<u64>(), val.to_le());
        }
        Ok(())
    }

    /// Borrow a sub-range as a kernel [`IoSysMap`] (used for RTKit crashlog buffers).
    pub(crate) fn as_iosys_map(
        &mut self,
        offset: usize,
        len: usize,
    ) -> Result<IoSysMap<'_, Region>> {
        let end = offset.checked_add(len).ok_or(EINVAL)?;
        if end > self.size {
            return Err(EINVAL);
        }
        // SAFETY: `[offset, end)` lies within this live `memremap` RAM mapping.
        let base = unsafe { self.ptr.as_ptr().add(offset) };
        let region = Region::ptr_try_from_raw_parts_mut(base, len)?;
        // SAFETY: `self` owns the mapped RAM range for the duration of `'_`.
        Ok(IoSysMap::Sys(unsafe { SysMem::new(region) }))
    }
}

impl Drop for ReservedMem {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` was returned by `bindings::memremap`.
        unsafe { bindings::memunmap(self.ptr.as_ptr().cast()) };
    }
}

/// Direct CPU pointer into coherent DMA or `MEMREMAP_WB` firmware RAM,
/// bypassing 3-level firmware UAT page-table walks and `FirmwareMemory::locate`
/// binary searches on hot polling and ring-cursor paths.
///
/// Valid only while the owning firmware mapping has not been unmapped/freed
/// (e.g. session-lifetime outer channels or active in-flight work slots).
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct CachedFwPtr {
    ptr: Option<NonNull<u8>>,
}

// SAFETY: Points strictly into `FirmwareSession`-owned coherent DMA or
// `MEMREMAP_WB` RAM; all accesses are synchronized by the session lock.
unsafe impl Send for CachedFwPtr {}
// SAFETY: Shared references only perform volatile reads synchronized by the
// session lock.
unsafe impl Sync for CachedFwPtr {}

impl CachedFwPtr {
    /// Empty uncached pointer (always falls back to full firmware VA translation).
    #[inline]
    pub(crate) const fn empty() -> Self {
        Self { ptr: None }
    }

    /// Wrap a validated direct CPU pointer into firmware RAM.
    #[inline]
    pub(crate) fn from_raw(ptr: *mut u8) -> Self {
        Self {
            ptr: NonNull::new(ptr),
        }
    }

    /// Resolve a 4-byte-aligned firmware `u32` pointer directly from `(mem, pt)`.
    #[inline]
    pub(crate) fn resolve_u32(
        mem: &FirmwareMemory,
        pt: &crate::pgtable::FirmwarePageTables,
        va: u64,
    ) -> Self {
        if va == 0 || (va & 3) != 0 {
            return Self::default();
        }
        let Ok(pa) = pt.translate_fw(mem, va) else {
            return Self::default();
        };
        match mem.phys_ptr(pa, 4) {
            Ok(p) => Self::from_raw(p.cast_mut()),
            Err(_) => Self::default(),
        }
    }

    /// Read a little-endian `u32` directly via volatile load if cached.
    #[inline]
    pub(crate) fn read_u32_fast(&self) -> Option<u32> {
        let p = self.ptr?;
        // SAFETY: Constructor verified 4-byte alignment and bounds in live
        // coherent DMA / `MEMREMAP_WB` firmware memory.
        let val = u32::from_le(unsafe { core::ptr::read_volatile(p.as_ptr().cast::<u32>()) });
        dmb_oshld();
        Some(val)
    }

    /// Read a little-endian `u64` directly via volatile load if cached.
    #[inline]
    pub(crate) fn read_u64_fast(&self) -> Option<u64> {
        let p = self.ptr?;
        // SAFETY: Constructor verified 8-byte alignment and bounds in live
        // coherent DMA / `MEMREMAP_WB` firmware memory.
        let val = u64::from_le(unsafe { core::ptr::read_volatile(p.as_ptr().cast::<u64>()) });
        dmb_oshld();
        Some(val)
    }

    /// Write a little-endian `u32` directly via volatile store if cached.
    #[inline]
    pub(crate) fn write_u32_fast(&self, val: u32) -> bool {
        let Some(p) = self.ptr else {
            return false;
        };
        // SAFETY: Constructor verified 4-byte alignment and bounds in live
        // coherent DMA / `MEMREMAP_WB` firmware memory; caller holds session lock.
        unsafe { core::ptr::write_volatile(p.as_ptr().cast::<u32>(), val.to_le()) };
        true
    }

    /// Copy `dst.len()` contiguous bytes directly if cached.
    #[inline]
    pub(crate) fn read_bytes_fast(&self, dst: &mut [u8]) -> bool {
        let Some(p) = self.ptr else {
            return false;
        };
        dmb_oshld();
        // SAFETY: Constructor verified `dst.len()` contiguous bytes in live
        // coherent DMA / `MEMREMAP_WB` firmware memory.
        unsafe {
            core::ptr::copy_nonoverlapping(p.as_ptr(), dst.as_mut_ptr(), dst.len());
        }
        true
    }
}

/// Session-owned firmware backing store unifying bootloader-reserved carveouts
/// (`ttbs`, `pagetables`, `l2`, `handoff`) and driver-allocated coherent DMA
/// pages so every firmware physical address is bounds-checked and cache-safe.
pub(crate) struct FirmwareMemory {
    ttbs: ReservedMem,
    pagetables: ReservedMem,
    l2: Option<ReservedMem>,
    handoff: ReservedMem,
    allocs: KVec<DmaBuffer>,
}

enum PhysTarget<'a> {
    Reserved(&'a ReservedMem, usize),
    Dma(&'a DmaBuffer, usize),
}

enum PhysTargetMut<'a> {
    Reserved(&'a mut ReservedMem, usize),
    Dma(&'a mut DmaBuffer, usize),
}

impl FirmwareMemory {
    /// Map the bootloader-reserved UAT/handoff regions (`l2` is optional on M1/M2).
    pub(crate) fn new(regions: &ReservedRegions) -> Result<Self> {
        let l2 = if regions.l2.size > 0 {
            Some(ReservedMem::map(regions.l2)?)
        } else {
            None
        };
        Ok(Self {
            ttbs: ReservedMem::map(regions.ttbs)?,
            pagetables: ReservedMem::map(regions.pagetables)?,
            l2,
            handoff: ReservedMem::map(regions.handoff)?,
            allocs: KVec::new(),
        })
    }

    #[inline]
    pub(crate) fn ttbs_base(&self) -> u64 {
        self.ttbs.phys_base()
    }

    #[inline]
    pub(crate) fn pagetables_base(&self) -> u64 {
        self.pagetables.phys_base()
    }

    #[inline]
    pub(crate) fn l2_base(&self) -> u64 {
        self.l2.as_ref().map_or(0, ReservedMem::phys_base)
    }

    #[inline]
    pub(crate) fn handoff_base(&self) -> u64 {
        self.handoff.phys_base()
    }

    /// Returns `true` if `phys` is a 16 KiB page inside the bootloader-reserved
    /// `"pagetables"` or `"l2"` carveouts.
    #[inline]
    pub(crate) fn is_boot_table(&self, phys: u64) -> bool {
        (phys & uat::PAGE_OFFSET_MASK) == 0
            && (self.pagetables.contains(phys, uat::PAGE_SIZE).is_some()
                || self
                    .l2
                    .as_ref()
                    .is_some_and(|l2| l2.contains(phys, uat::PAGE_SIZE).is_some()))
    }

    /// Allocate a zero-initialized, 16 KiB-aligned coherent DMA block and return
    /// its physical base address.
    pub(crate) fn alloc_dma(&mut self, dev: &Device<Bound>, size: usize) -> Result<u64> {
        let buf = DmaBuffer::new_zeroed(dev, size)?;
        let phys = buf.dma_addr();
        if (phys & uat::PAGE_OFFSET_MASK) != 0 || (phys & !uat::PTE_ADDR_MASK) != 0 {
            return Err(EIO);
        }
        self.allocs.push(buf, GFP_KERNEL)?;
        let mut i = self.allocs.len() - 1;
        while i > 0 && self.allocs[i - 1].dma_addr() > phys {
            self.allocs.swap(i - 1, i);
            i -= 1;
        }
        Ok(phys)
    }

    /// Free a previously allocated coherent DMA block by its base physical address.
    pub(crate) fn free_dma(&mut self, phys: u64) {
        let idx = self.allocs.partition_point(|a| a.dma_addr() < phys);
        if idx < self.allocs.len() && self.allocs[idx].dma_addr() == phys {
            let _ = self.allocs.remove(idx);
        }
    }

    fn locate(&self, phys: u64, len: usize) -> Result<PhysTarget<'_>> {
        if let Some(off) = self.ttbs.contains(phys, len) {
            return Ok(PhysTarget::Reserved(&self.ttbs, off));
        }
        if let Some(off) = self.pagetables.contains(phys, len) {
            return Ok(PhysTarget::Reserved(&self.pagetables, off));
        }
        if let Some(ref l2) = self.l2 {
            if let Some(off) = l2.contains(phys, len) {
                return Ok(PhysTarget::Reserved(l2, off));
            }
        }
        if let Some(off) = self.handoff.contains(phys, len) {
            return Ok(PhysTarget::Reserved(&self.handoff, off));
        }
        let idx = self.allocs.partition_point(|a| a.dma_addr() <= phys);
        if idx > 0 {
            let a = &self.allocs[idx - 1];
            if let Some(off) = phys.checked_sub(a.dma_addr()) {
                if let Ok(off_u) = usize::try_from(off) {
                    if off_u.checked_add(len).is_some_and(|e| e <= a.size()) {
                        return Ok(PhysTarget::Dma(a, off_u));
                    }
                }
            }
        }
        Err(EFAULT)
    }

    fn locate_mut(&mut self, phys: u64, len: usize) -> Result<PhysTargetMut<'_>> {
        if let Some(off) = self.ttbs.contains(phys, len) {
            return Ok(PhysTargetMut::Reserved(&mut self.ttbs, off));
        }
        if let Some(off) = self.pagetables.contains(phys, len) {
            return Ok(PhysTargetMut::Reserved(&mut self.pagetables, off));
        }
        if let Some(ref mut l2) = self.l2 {
            if let Some(off) = l2.contains(phys, len) {
                return Ok(PhysTargetMut::Reserved(l2, off));
            }
        }
        if let Some(off) = self.handoff.contains(phys, len) {
            return Ok(PhysTargetMut::Reserved(&mut self.handoff, off));
        }
        let idx = self.allocs.partition_point(|a| a.dma_addr() <= phys);
        if idx > 0 {
            let a = &mut self.allocs[idx - 1];
            if let Some(off) = phys.checked_sub(a.dma_addr()) {
                if let Ok(off_u) = usize::try_from(off) {
                    if off_u.checked_add(len).is_some_and(|e| e <= a.size()) {
                        return Ok(PhysTargetMut::Dma(a, off_u));
                    }
                }
            }
        }
        Err(EFAULT)
    }

    pub(crate) fn read_phys_bytes(&self, phys: u64, dst: &mut [u8]) -> Result {
        match self.locate(phys, dst.len())? {
            PhysTarget::Reserved(r, off) => r.read_bytes(off, dst),
            PhysTarget::Dma(a, off) => {
                dmb_oshld();
                a.read_bytes(off, dst)
            }
        }
    }

    pub(crate) fn write_phys_bytes(&mut self, phys: u64, src: &[u8]) -> Result {
        match self.locate_mut(phys, src.len())? {
            PhysTargetMut::Reserved(r, off) => r.write_bytes(off, src),
            PhysTargetMut::Dma(a, off) => a.write_bytes(off, src),
        }
    }

    pub(crate) fn read_phys_u32(&self, phys: u64) -> Result<u32> {
        match self.locate(phys, 4)? {
            PhysTarget::Reserved(r, off) => r.read_u32_le(off),
            PhysTarget::Dma(a, off) => a.read_fw_u32(off),
        }
    }

    pub(crate) fn read_phys_u64(&self, phys: u64) -> Result<u64> {
        match self.locate(phys, 8)? {
            PhysTarget::Reserved(r, off) => r.read_u64_le(off),
            PhysTarget::Dma(a, off) => a.read_fw_u64(off),
        }
    }

    pub(crate) fn write_phys_u32(&mut self, phys: u64, val: u32) -> Result {
        match self.locate_mut(phys, 4)? {
            PhysTargetMut::Reserved(r, off) => r.write_u32_le(off, val),
            PhysTargetMut::Dma(a, off) => a.write_fw_u32(off, val),
        }
    }

    pub(crate) fn write_phys_u64(&mut self, phys: u64, val: u64) -> Result {
        match self.locate_mut(phys, 8)? {
            PhysTargetMut::Reserved(r, off) => r.write_u64_le(off, val),
            PhysTargetMut::Dma(a, off) => a.write_fw_u64(off, val),
        }
    }

    /// Write a 64-bit UAT page-table / TTBAT descriptor and clean its cacheline
    /// to PoC so hardware table walkers observe it immediately.
    pub(crate) fn write_pte_u64(&mut self, phys: u64, val: u64) -> Result {
        self.write_phys_u64(phys, val)?;
        self.clean_phys(phys, 8)
    }

    pub(crate) fn zero_phys(&mut self, phys: u64, len: usize) -> Result {
        match self.locate_mut(phys, len)? {
            PhysTargetMut::Reserved(r, off) => r.zero_range(off, len),
            PhysTargetMut::Dma(a, off) => a.zero_range(off, len),
        }
    }

    /// Return a direct read-only CPU pointer to `len` contiguous bytes at `phys`.
    pub(crate) fn phys_ptr(&self, phys: u64, len: usize) -> Result<*const u8> {
        match self.locate(phys, len)? {
            PhysTarget::Reserved(r, off) => {
                // SAFETY: `locate` verified `off + len <= r.size`.
                Ok(unsafe { r.ptr.as_ptr().add(off) })
            }
            PhysTarget::Dma(a, off) => {
                // SAFETY: `locate` verified `off + len <= a.size()`.
                Ok(unsafe { a.inner.as_ptr().cast::<u8>().add(off) })
            }
        }
    }

    /// Return a direct mutable CPU pointer to `len` contiguous bytes at `phys`.
    pub(crate) fn phys_mut_ptr(&mut self, phys: u64, len: usize) -> Result<*mut u8> {
        match self.locate_mut(phys, len)? {
            PhysTargetMut::Reserved(r, off) => {
                // SAFETY: `locate_mut` verified `off + len <= r.size`.
                Ok(unsafe { r.ptr.as_ptr().add(off) })
            }
            PhysTargetMut::Dma(a, off) => {
                // SAFETY: `locate_mut` verified `off + len <= a.size()`.
                Ok(unsafe { a.inner.as_mut_ptr().cast::<u8>().add(off) })
            }
        }
    }

    /// Borrow a typed `#[repr(C)]` [`crate::fw::WireStruct`] directly at `phys`.
    pub(crate) fn phys_struct_mut<T: crate::fw::WireStruct>(
        &mut self,
        phys: u64,
    ) -> Result<&mut T> {
        let ptr = self.phys_mut_ptr(phys, T::WIRE_SIZE)?;
        // SAFETY: `T: WireStruct` has `align == 1`, all bit patterns valid, and
        // `&mut self` guarantees exclusive CPU access for the lifetime of the borrow.
        Ok(unsafe { &mut *ptr.cast::<T>() })
    }

    pub(crate) fn clean_phys(&self, phys: u64, len: usize) -> Result {
        match self.locate(phys, len)? {
            PhysTarget::Reserved(r, off) => r.clean_invalidate_range(off, len),
            PhysTarget::Dma(a, off) => a.clean_invalidate_range(off, len),
        }
    }

    pub(crate) fn invalidate_phys(&self, phys: u64, len: usize) -> Result {
        match self.locate(phys, len)? {
            PhysTarget::Reserved(r, off) => r.invalidate_range(off, len),
            PhysTarget::Dma(a, off) => a.invalidate_range(off, len),
        }
    }
}
