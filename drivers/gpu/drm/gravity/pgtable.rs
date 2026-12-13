// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! 16 KiB 3-level Apple ARM64/UAT page-table support.
//!
//! Geometry (`42`-bit low VA space, `0..4 TiB`):
//! - Level 0: `64` entries (`bits 41:36`, `64 GiB` each)
//! - Level 1: `2048` entries (`bits 35:25`, `32 MiB` each)
//! - Level 2: `2048` entries (`bits 24:14`, `16 KiB` leaf pages)
//!
//! Per-VM userspace page tables (`UatPageTable`) delegate allocation, mapping,
//! unmapping, and translation to the kernel IOMMU `APPLE_UAT` `io-pgtable`
//! backend (`kernel::iommu::pgtable::IoPageTable<'drm, AppleUat>`).
//! Bootloader-inherited firmware high-VA tables and `TTBAT` programming are
//! handled by [`FirmwarePageTables`].

#![expect(dead_code)]

use kernel::{
    device::{
        Bound,
        Device, //
    },
    io::PhysAddr,
    iommu::pgtable::{
        prot,
        quirks,
        AppleUat,
        Config,
        IoPageTable, //
    },
    prelude::*, //
};

use crate::{
    fw::proto::layout,
    hw::regs::uat,
    mem::{
        tlbi_aside1os,
        tlbi_vmalle1os,
        FirmwareMemory, //
    }, //
};

/// Maximum valid low-band UAT virtual address (`4 TiB = 1 << 42`).
pub(crate) const UAT_LOW_VA_LIMIT: u64 = 1u64 << 42;

/// Number of L0 entries covering the 42-bit user low-VA address space (`64`).
pub(crate) const UAT_L0_ENTRIES: usize = uat::MAX_CONTEXTS;

/// Pure-Rust UAT index decomposition for a 16 KiB-aligned low virtual address.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct UatIndices {
    pub(crate) l0: usize,
    pub(crate) l1: usize,
    pub(crate) l2: usize,
}

impl UatIndices {
    /// Decompose a 16 KiB-aligned low VA (`< 4 TiB`) into `(l0, l1, l2)` indices.
    #[inline]
    pub(crate) const fn from_va(va: u64) -> Option<Self> {
        if va >= UAT_LOW_VA_LIMIT || (va & uat::PAGE_OFFSET_MASK) != 0 {
            return None;
        }
        let entry_mask = (uat::ENTRIES_PER_TABLE - 1) as u64;
        Some(Self {
            l0: ((va >> uat::L0_SHIFT) & ((UAT_L0_ENTRIES - 1) as u64)) as usize,
            l1: ((va >> uat::L1_SHIFT) & entry_mask) as usize,
            l2: ((va >> uat::L2_SHIFT) & entry_mask) as usize,
        })
    }
}

/// Construct coherent userspace GPU `IOMMU_*` protection flags from
/// `(read, write)` permissions for `IoPageTable<'_, AppleUat>`.
///
/// The `APPLE_UAT` `io-pgtable` backend encodes:
/// - `prot::READ | prot::CACHE | prot::WRITE` -> `PTE_GPU_SHARED_RW`
/// - `prot::READ | prot::CACHE` -> `PTE_GPU_SHARED_RO_EXEC`
#[inline]
pub(crate) const fn user_leaf_iommu_prot(read: bool, write: bool) -> Option<u32> {
    if !read && !write {
        return None;
    }
    let mut flags = prot::READ | prot::CACHE;
    if write {
        flags |= prot::WRITE;
    }
    Some(flags)
}

/// Construct coherent privileged (firmware/GPU-engine only, inaccessible to user
/// shaders) `IOMMU_*` protection flags for per-VM kernel-managed structures.
#[inline]
pub(crate) const fn priv_leaf_iommu_prot(read: bool, write: bool) -> Option<u32> {
    if !read && !write {
        return None;
    }
    let mut flags = kernel::bindings::IOMMU_PRIV | prot::READ | prot::CACHE;
    if write {
        flags |= prot::WRITE;
    }
    Some(flags)
}

/// Encode a 64-bit branch (L0/L1 table) PTE pointing at `child_phys`.
#[inline]
pub(crate) const fn encode_branch_pte(child_phys: u64) -> u64 {
    (child_phys & uat::PTE_ADDR_MASK) | uat::PTE_BRANCH
}

/// Encode a 64-bit leaf (L2 page) PTE mapping `phys` with `flags`.
#[inline]
pub(crate) const fn encode_leaf_pte(phys: u64, flags: u64) -> u64 {
    (phys & uat::PTE_ADDR_MASK) | flags
}

/// Live 3-level 16 KiB Apple UAT page table for a single GPU address space,
/// backed by `drivers/iommu/io-pgtable-apple-uat.c`.
///
/// Supports direct live additive mappings (`0 -> valid`) and live unmaps
/// without ever snapshot-cloning the page-table hierarchy.
pub(crate) struct UatPageTable<'drm> {
    inner: IoPageTable<'drm, AppleUat>,
    mapped_pages: u64,
}

impl<'drm> UatPageTable<'drm> {
    /// Allocate a fresh empty UAT page table with its 16 KiB L0 root page,
    /// parameterized by `ias` (39 or 42) and `oas` (40 or 42).
    pub(crate) fn new(dev: &'drm Device<Bound>, ias: u32, oas: u32) -> Result<Self> {
        let inner = IoPageTable::new(
            dev,
            Config {
                quirks: quirks::NO_WARN,
                pgsize_bitmap: uat::PAGE_SIZE,
                ias,
                oas,
                coherent_walk: true,
            },
        )?;
        Ok(Self {
            inner,
            mapped_pages: 0,
        })
    }

    /// Physical address of the root L0 page table (for `TTBAT[asid].ttb0`).
    #[inline]
    pub(crate) fn root_phys(&self) -> u64 {
        // SAFETY: `Vm` drains all in-flight GPU work and releases its `TTBAT`
        // ASID slot before `UatPageTable` is dropped.
        unsafe { self.inner.ttbr() }
    }

    /// Current number of valid mapped 16 KiB leaf pages in this address space.
    #[inline]
    pub(crate) const fn mapped_pages(&self) -> u64 {
        self.mapped_pages
    }

    /// Map a physically contiguous range `[va, va + len) -> [phys, phys + len)`
    /// into the IOMMU `APPLE_UAT` page table.
    pub(crate) fn map_range(
        &mut self,
        va: u64,
        mut phys: u64,
        mut len: u64,
        iommu_prot: u32,
    ) -> Result {
        let page = uat::PAGE_SIZE as u64;
        if len == 0
            || (va & uat::PAGE_OFFSET_MASK) != 0
            || (phys & uat::PAGE_OFFSET_MASK) != 0
            || (len & uat::PAGE_OFFSET_MASK) != 0
            || va.checked_add(len).is_none_or(|e| e > UAT_LOW_VA_LIMIT)
            || phys
                .checked_add(len - page)
                .is_none_or(|last| (last & !uat::PTE_ADDR_MASK) != 0)
        {
            return Err(EINVAL);
        }

        let orig_va = va;
        let mut cur_va = va;
        let mut total_mapped = 0u64;

        while len > 0 {
            let pgcount = usize::try_from(len / page).map_err(|_| EINVAL)?;
            let iova = usize::try_from(cur_va).map_err(|_| EINVAL)?;
            let paddr = phys as PhysAddr;
            // SAFETY: Caller holds `&mut self` (VM mutex), overlapping prior
            // mappings were detached before mapping, and mapped pages stay
            // pinned for the lifetime of the mapping.
            let (mapped, res) = unsafe {
                self.inner.map_pages(
                    iova,
                    paddr,
                    uat::PAGE_SIZE,
                    pgcount,
                    iommu_prot,
                    GFP_KERNEL,
                )
            };
            let mapped_u64 = mapped as u64;
            if mapped_u64 > 0 {
                total_mapped += mapped_u64;
                self.mapped_pages += mapped_u64 / page;
            }
            if let Err(e) = res {
                if total_mapped > 0 {
                    let _ = self.unmap_range(orig_va, total_mapped);
                }
                return Err(e);
            }
            if mapped_u64 == 0 {
                if total_mapped > 0 {
                    let _ = self.unmap_range(orig_va, total_mapped);
                }
                return Err(EIO);
            }
            cur_va += mapped_u64;
            phys += mapped_u64;
            len -= mapped_u64;
        }
        Ok(())
    }

    /// Repeatedly map one physical 16 KiB page `phys` across `[va, va + len)`
    /// (for `DRM_ASAHI_BIND_SINGLE_PAGE`).
    pub(crate) fn map_single_page(
        &mut self,
        va: u64,
        phys: u64,
        mut len: u64,
        iommu_prot: u32,
    ) -> Result {
        let page = uat::PAGE_SIZE as u64;
        if len == 0
            || (va & uat::PAGE_OFFSET_MASK) != 0
            || (phys & uat::PAGE_OFFSET_MASK) != 0
            || (phys & !uat::PTE_ADDR_MASK) != 0
            || (len & uat::PAGE_OFFSET_MASK) != 0
            || va.checked_add(len).is_none_or(|e| e > UAT_LOW_VA_LIMIT)
        {
            return Err(EINVAL);
        }

        let orig_va = va;
        let mut cur_va = va;
        let mut total_mapped = 0u64;
        let paddr = phys as PhysAddr;

        while len > 0 {
            let iova = usize::try_from(cur_va).map_err(|_| EINVAL)?;
            // SAFETY: Caller holds `&mut self` (VM mutex), overlapping prior
            // mappings were detached, and `phys` stays pinned while mapped.
            let (mapped, res) = unsafe {
                self.inner
                    .map_pages(iova, paddr, uat::PAGE_SIZE, 1, iommu_prot, GFP_KERNEL)
            };
            let mapped_u64 = mapped as u64;
            if mapped_u64 > 0 {
                total_mapped += mapped_u64;
                self.mapped_pages += mapped_u64 / page;
            }
            if let Err(e) = res {
                if total_mapped > 0 {
                    let _ = self.unmap_range(orig_va, total_mapped);
                }
                return Err(e);
            }
            if mapped_u64 != page {
                if total_mapped > 0 {
                    let _ = self.unmap_range(orig_va, total_mapped);
                }
                return Err(EIO);
            }
            cur_va += page;
            len -= page;
        }
        Ok(())
    }

    /// Clear all valid leaf PTEs in `[va, va + len)` (skipping any unmapped
    /// holes) and return the number of previously valid leaf pages cleared.
    pub(crate) fn unmap_range(&mut self, mut va: u64, mut len: u64) -> Result<u64> {
        let page = uat::PAGE_SIZE as u64;
        if len == 0
            || (va & uat::PAGE_OFFSET_MASK) != 0
            || (len & uat::PAGE_OFFSET_MASK) != 0
            || va.checked_add(len).is_none_or(|e| e > UAT_LOW_VA_LIMIT)
        {
            return Err(EINVAL);
        }

        let mut cleared = 0u64;
        while len > 0 {
            let pgcount = usize::try_from(len / page).map_err(|_| EINVAL)?;
            let iova = usize::try_from(va).map_err(|_| EINVAL)?;
            // SAFETY: Caller holds `&mut self` (VM mutex); `APPLE_UAT` was
            // configured with `NO_WARN` and cleanly stops at unmapped entries.
            let unmapped = unsafe { self.inner.unmap_pages(iova, uat::PAGE_SIZE, pgcount) } as u64;
            if unmapped > 0 {
                let pages = unmapped / page;
                cleared += pages;
                self.mapped_pages = self.mapped_pages.saturating_sub(pages);
                va += unmapped;
                len -= unmapped;
            } else {
                va += page;
                len -= page;
            }
        }
        Ok(cleared)
    }

    /// Translate `va` through the IOMMU `APPLE_UAT` page table, returning its
    /// physical address if mapped.
    pub(crate) fn translate(&self, va: u64) -> Option<u64> {
        if va >= UAT_LOW_VA_LIMIT {
            return None;
        }
        let iova = usize::try_from(va).ok()?;
        self.inner.iova_to_phys(iova).map(|pa| pa as u64)
    }
}

/// Pure-Rust UAT index decomposition for a 16 KiB-aligned high firmware VA
/// (`0xffff_fc00_0000_0000 ..`).
impl UatIndices {
    /// Decompose a 16 KiB-aligned firmware high VA into `(l0, l1, l2)` indices
    /// parameterized by the chip's UAT input address width (`ias`: `39` or `42`).
    #[inline]
    pub(crate) const fn from_fw_va_ias(va: u64, ias: u32) -> Option<Self> {
        let low_mask = (1u64 << ias) - 1;
        let high_base = !low_mask;
        if va < high_base || (va & uat::PAGE_OFFSET_MASK) != 0 {
            return None;
        }
        Self::from_va(va & low_mask)
    }

    /// Decompose a 16 KiB-aligned 42-bit firmware high VA (`>= 0xffff_fc00_0000_0000`).
    #[inline]
    pub(crate) const fn from_fw_va(va: u64) -> Option<Self> {
        Self::from_fw_va_ias(va, 42)
    }
}

/// Snapshot of one bootloader-owned UAT page table saved prior to mutation so
/// cold boot failure or clean unbind can restore the original boot tree.
struct SavedBootTable {
    phys: u64,
    level: usize,
    bytes: KVVec<u8>,
}

/// Kernel/firmware UAT address-space manager owning:
/// - the bootloader-inherited firmware high-VA root (`pagetables.base`),
/// - optional dual-ASC secondary L0 mirror (`pagetables.base + 0x40000`),
/// - context-0 and context-1 low-VA roots (and per-context empty high roots),
/// - `TTBAT` slot installation and teardown restoration.
const FW_TLB_ENTRIES: usize = 512;

struct FwTlb {
    va: [core::sync::atomic::AtomicU64; FW_TLB_ENTRIES],
    pa: [core::sync::atomic::AtomicU64; FW_TLB_ENTRIES],
}

impl FwTlb {
    fn new_boxed() -> Result<KBox<Self>> {
        let mut tlb = KBox::new_uninit(GFP_KERNEL)?;
        // SAFETY: AtomicU64 has the exact same layout as u64, and all-zero
        // is a valid initial state (va = 0 means empty TLB slot).
        unsafe {
            core::ptr::write_bytes(tlb.as_mut_ptr(), 0, 1);
            Ok(tlb.assume_init())
        }
    }

    #[inline]
    fn slot(page_va: u64) -> usize {
        ((page_va >> uat::PAGE_SHIFT) as usize) & (FW_TLB_ENTRIES - 1)
    }

    #[inline]
    fn lookup(&self, page_va: u64) -> Option<u64> {
        let idx = Self::slot(page_va);
        if self.va[idx].load(core::sync::atomic::Ordering::Relaxed) == page_va && page_va != 0 {
            Some(self.pa[idx].load(core::sync::atomic::Ordering::Relaxed))
        } else {
            None
        }
    }

    #[inline]
    fn insert(&self, page_va: u64, page_pa: u64) {
        if page_va != 0 {
            let idx = Self::slot(page_va);
            self.pa[idx].store(page_pa, core::sync::atomic::Ordering::Relaxed);
            self.va[idx].store(page_va, core::sync::atomic::Ordering::Relaxed);
        }
    }

    #[inline]
    fn invalidate_page(&self, page_va: u64) {
        let idx = Self::slot(page_va);
        if self.va[idx].load(core::sync::atomic::Ordering::Relaxed) == page_va {
            self.va[idx].store(0, core::sync::atomic::Ordering::Relaxed);
        }
    }
}

pub(crate) struct FirmwarePageTables {
    fw_ias: u32,
    secondary_l0_mirror: bool,
    fw_root: u64,
    empty_upper_root: u64,
    ctx_low_roots: [u64; 2],
    ctx_high_roots: [u64; 2],
    saved_boot_tables: KVec<SavedBootTable>,
    fw_tlb: KBox<FwTlb>,
}

impl FirmwarePageTables {
    /// Prepare cold firmware page tables before releasing ASC coprocessors.
    ///
    /// Allocates clean low/high roots for context slots `0` and `1` and adopts
    /// existing bootloader-populated page tables inside `pagetables` / `l2` so
    /// firmware executable mappings survive and can be restored on teardown.
    pub(crate) fn new(
        dev: &Device<Bound>,
        mem: &mut FirmwareMemory,
        fw_ias: u32,
        secondary_l0_mirror: bool,
    ) -> Result<Self> {
        let fw_root = mem.pagetables_base();
        let empty_upper_root = mem.alloc_dma(dev, uat::PAGE_SIZE)?;
        let ctx_low_roots = [
            mem.alloc_dma(dev, uat::PAGE_SIZE)?,
            mem.alloc_dma(dev, uat::PAGE_SIZE)?,
        ];
        let ctx_high_roots = [
            mem.alloc_dma(dev, uat::PAGE_SIZE)?,
            mem.alloc_dma(dev, uat::PAGE_SIZE)?,
        ];

        let mut pt = Self {
            fw_ias,
            secondary_l0_mirror,
            fw_root,
            empty_upper_root,
            ctx_low_roots,
            ctx_high_roots,
            saved_boot_tables: KVec::new(),
            fw_tlb: FwTlb::new_boxed()?,
        };
        pt.adopt_boot_tables(mem)?;
        Ok(pt)
    }

    /// Prepare M5 (`G17G`) cold firmware page tables using 5 host-owned Linux
    /// roots (`fw_root`, `ctx_low[0..2]`, `ctx_high[0..2]`) and borrowing ONLY
    /// the bootloader-reserved `"l2"` page as `fw_root[L0=2]`.
    pub(crate) fn new_g17g(dev: &Device<Bound>, mem: &mut FirmwareMemory) -> Result<Self> {
        let fw_root = mem.alloc_dma(dev, uat::PAGE_SIZE)?;
        let empty_upper_root = mem.alloc_dma(dev, uat::PAGE_SIZE)?;
        let ctx_low_roots = [
            mem.alloc_dma(dev, uat::PAGE_SIZE)?,
            mem.alloc_dma(dev, uat::PAGE_SIZE)?,
        ];
        let ctx_high_roots = [
            mem.alloc_dma(dev, uat::PAGE_SIZE)?,
            mem.alloc_dma(dev, uat::PAGE_SIZE)?,
        ];
        let mut pt = Self {
            fw_ias: 42,
            secondary_l0_mirror: false,
            fw_root,
            empty_upper_root,
            ctx_low_roots,
            ctx_high_roots,
            saved_boot_tables: KVec::new(),
            fw_tlb: FwTlb::new_boxed()?,
        };
        let shared_l2 = mem.l2_base();
        pt.snapshot_table_once(mem, shared_l2, 1)?;
        mem.zero_phys(shared_l2, uat::PAGE_SIZE)?;
        mem.clean_phys(shared_l2, uat::PAGE_SIZE)?;
        mem.write_pte_u64(fw_root + 2 * 8, encode_branch_pte(shared_l2))?;
        mem.clean_phys(fw_root, uat::PAGE_SIZE)?;
        Ok(pt)
    }

    /// Validate that both M5 (`G17G`) ASC firmware roots in `"pagetables"` link
    /// `L0[2]` to the borrowed `"l2"` page and that `TTBAT[0]` matches slot 0.
    pub(crate) fn validate_g17g_roots(&self, mem: &FirmwareMemory) -> Result {
        let expected_l2 = mem.l2_base();
        let pt_base = mem.pagetables_base();
        for root in [pt_base, pt_base + layout::SECONDARY_L0_OFFSET] {
            let link = root + 2 * 8;
            mem.clean_phys(link, 8)?;
            let val = mem.read_phys_u64(link)?;
            if (val & uat::PTE_BRANCH) != uat::PTE_BRANCH
                || (val & uat::PTE_ADDR_MASK) != expected_l2
            {
                return Err(EIO);
            }
        }
        let ttbs = mem.ttbs_base();
        mem.clean_phys(ttbs, 16)?;
        let t0 = mem.read_phys_u64(ttbs)?;
        let t1 = mem.read_phys_u64(ttbs + 8)?;
        if t0 != (self.ctx_low_roots[0] | uat::TTBAT_VALID)
            || t1 != (self.ctx_high_roots[0] | uat::TTBAT_VALID)
        {
            return Err(EIO);
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn fw_root(&self) -> u64 {
        self.fw_root
    }

    #[inline]
    pub(crate) fn ctx_low_root(&self, slot: usize) -> Result<u64> {
        self.ctx_low_roots.get(slot).copied().ok_or(EINVAL)
    }

    /// Snapshot all bootloader-populated tables reachable from `fw_root` so
    /// newly connected RTKit L2 tables are tracked and restorable.
    pub(crate) fn adopt_boot_tables(&mut self, mem: &FirmwareMemory) -> Result {
        let mut ancestors = [0u64; 3];
        self.adopt_table_recursive(mem, self.fw_root, 0, &mut ancestors)?;
        if self.secondary_l0_mirror {
            let sec_root = self
                .fw_root
                .checked_add(layout::SECONDARY_L0_OFFSET)
                .ok_or(EINVAL)?;
            if mem.is_boot_table(sec_root) {
                self.snapshot_table_once(mem, sec_root, 0)?;
            }
        }
        Ok(())
    }

    fn snapshot_table_once(&mut self, mem: &FirmwareMemory, phys: u64, level: usize) -> Result {
        if let Some(existing) = self.saved_boot_tables.iter().find(|t| t.phys == phys) {
            if existing.level != level {
                return Err(EINVAL);
            }
            return Ok(());
        }
        mem.invalidate_phys(phys, uat::PAGE_SIZE)?;
        let mut bytes = KVVec::new();
        bytes.extend_with(uat::PAGE_SIZE, 0, GFP_KERNEL)?;
        mem.read_phys_bytes(phys, &mut bytes)?;
        self.saved_boot_tables
            .push(SavedBootTable { phys, level, bytes }, GFP_KERNEL)?;
        Ok(())
    }

    fn adopt_table_recursive(
        &mut self,
        mem: &FirmwareMemory,
        table: u64,
        level: usize,
        ancestors: &mut [u64; 3],
    ) -> Result {
        if !mem.is_boot_table(table) || ancestors[..level].contains(&table) {
            return Err(EINVAL);
        }
        self.snapshot_table_once(mem, table, level)?;
        ancestors[level] = table;
        if level < 2 {
            let count = if level == 0 {
                UAT_L0_ENTRIES
            } else {
                uat::ENTRIES_PER_TABLE
            };
            for idx in 0..count {
                let entry = mem.read_phys_u64(table + (idx as u64) * 8)?;
                if entry == 0 {
                    continue;
                }
                if (entry & uat::PTE_BRANCH) != uat::PTE_BRANCH {
                    return Err(EINVAL);
                }
                let child = entry & uat::PTE_ADDR_MASK;
                if mem.is_boot_table(child) {
                    self.adopt_table_recursive(mem, child, level + 1, ancestors)?;
                }
            }
        }
        Ok(())
    }

    /// Clear upper entries `L0[3..64]` of the primary firmware root on dual-ASC
    /// cold boot while preserving bootloader-mapped firmware entries `L0[0..3]`.
    pub(crate) fn clear_upper_fw_l0(&self, mem: &mut FirmwareMemory) -> Result {
        for idx in 3..UAT_L0_ENTRIES {
            mem.write_pte_u64(self.fw_root + (idx as u64) * 8, 0)?;
        }
        mem.clean_phys(self.fw_root, uat::PAGE_SIZE)
    }

    /// Mirror primary firmware `L0[2..64]` into the secondary ASC L0 page table
    /// (`pagetables.base + 0x40000`) when configured by `UatConfig::secondary_l0_mirror`.
    pub(crate) fn mirror_secondary_l0(&self, mem: &mut FirmwareMemory) -> Result {
        if !self.secondary_l0_mirror {
            return Ok(());
        }
        let sec_root = self
            .fw_root
            .checked_add(layout::SECONDARY_L0_OFFSET)
            .ok_or(EINVAL)?;
        for idx in 2..UAT_L0_ENTRIES {
            let entry = mem.read_phys_u64(self.fw_root + (idx as u64) * 8)?;
            if entry != 0 {
                mem.write_pte_u64(sec_root + (idx as u64) * 8, entry)?;
            }
        }
        mem.clean_phys(self.fw_root, uat::PAGE_SIZE)?;
        mem.clean_phys(sec_root, uat::PAGE_SIZE)
    }

    fn walk_or_alloc_l2(
        &self,
        dev: &Device<Bound>,
        mem: &mut FirmwareMemory,
        root: u64,
        idx: UatIndices,
    ) -> Result<u64> {
        let l0_slot = root + (idx.l0 as u64) * 8;
        let e0 = mem.read_phys_u64(l0_slot)?;
        let l1 = if (e0 & uat::PTE_BRANCH) == uat::PTE_BRANCH {
            e0 & uat::PTE_ADDR_MASK
        } else {
            let new_l1 = mem.alloc_dma(dev, uat::PAGE_SIZE)?;
            let pte = encode_branch_pte(new_l1);
            mem.write_pte_u64(l0_slot, pte)?;
            // On dual-ASC chips, mirror newly populated upper firmware L0 slots
            // into the secondary ASC L0 immediately (at most once per 64 GiB slot)
            // instead of re-mirroring on every ring push.
            if root == self.fw_root && self.secondary_l0_mirror && idx.l0 >= 2 {
                if let Some(sec_root) = self.fw_root.checked_add(layout::SECONDARY_L0_OFFSET) {
                    mem.write_pte_u64(sec_root + (idx.l0 as u64) * 8, pte)?;
                }
            }
            new_l1
        };

        let l1_slot = l1 + (idx.l1 as u64) * 8;
        let e1 = mem.read_phys_u64(l1_slot)?;
        let l2 = if (e1 & uat::PTE_BRANCH) == uat::PTE_BRANCH {
            e1 & uat::PTE_ADDR_MASK
        } else {
            let new_l2 = mem.alloc_dma(dev, uat::PAGE_SIZE)?;
            mem.write_pte_u64(l1_slot, encode_branch_pte(new_l2))?;
            new_l2
        };
        Ok(l2)
    }

    fn lookup_pte(mem: &FirmwareMemory, root: u64, idx: UatIndices) -> Result<Option<u64>> {
        let e0 = mem.read_phys_u64(root + (idx.l0 as u64) * 8)?;
        if (e0 & uat::PTE_BRANCH) != uat::PTE_BRANCH {
            return Ok(None);
        }
        let e1 = mem.read_phys_u64((e0 & uat::PTE_ADDR_MASK) + (idx.l1 as u64) * 8)?;
        if (e1 & uat::PTE_BRANCH) != uat::PTE_BRANCH {
            return Ok(None);
        }
        let e2 = mem.read_phys_u64((e1 & uat::PTE_ADDR_MASK) + (idx.l2 as u64) * 8)?;
        if (e2 & uat::PTE_VALID) == 0 {
            return Ok(None);
        }
        Ok(Some(e2))
    }

    /// Map a contiguous physical range `[phys, phys + len)` into the firmware
    /// high-VA address space (`fw_root`).
    pub(crate) fn map_fw_range(
        &self,
        dev: &Device<Bound>,
        mem: &mut FirmwareMemory,
        mut va: u64,
        mut phys: u64,
        mut len: usize,
        pte_flags: u64,
        overwrite: bool,
    ) -> Result {
        let page = uat::PAGE_SIZE;
        if len == 0
            || (va & uat::PAGE_OFFSET_MASK) != 0
            || (phys & uat::PAGE_OFFSET_MASK) != 0
            || (len & (page - 1)) != 0
        {
            return Err(EINVAL);
        }
        while len > 0 {
            let idx = UatIndices::from_fw_va_ias(va, self.fw_ias).ok_or(EINVAL)?;
            let l2 = self.walk_or_alloc_l2(dev, mem, self.fw_root, idx)?;
            let slot = l2 + (idx.l2 as u64) * 8;
            if !overwrite && (mem.read_phys_u64(slot)? & uat::PTE_VALID) != 0 {
                return Err(EBUSY);
            }
            mem.write_pte_u64(slot, encode_leaf_pte(phys, pte_flags))?;
            self.fw_tlb.insert(va, phys);
            va += page as u64;
            phys += page as u64;
            len -= page;
        }
        Ok(())
    }

    /// Ensure `[va, va + len)` is backed by zeroed DMA pages in the firmware
    /// high-VA address space, skipping pages already mapped.
    pub(crate) fn ensure_fw_mapped(
        &self,
        dev: &Device<Bound>,
        mem: &mut FirmwareMemory,
        va: u64,
        len: usize,
        pte_flags: u64,
    ) -> Result {
        let page = uat::PAGE_SIZE as u64;
        if len == 0 || (va & uat::PAGE_OFFSET_MASK) != 0 || (len & (uat::PAGE_SIZE - 1)) != 0 {
            return Err(EINVAL);
        }
        let mut cur = va;
        let end = va.checked_add(len as u64).ok_or(EINVAL)?;
        while cur < end {
            let idx = UatIndices::from_fw_va_ias(cur, self.fw_ias).ok_or(EINVAL)?;
            if Self::lookup_pte(mem, self.fw_root, idx)?.is_none() {
                let pa = mem.alloc_dma(dev, uat::PAGE_SIZE)?;
                let l2 = self.walk_or_alloc_l2(dev, mem, self.fw_root, idx)?;
                mem.write_pte_u64(l2 + (idx.l2 as u64) * 8, encode_leaf_pte(pa, pte_flags))?;
                self.fw_tlb.insert(cur, pa);
            }
            cur += page;
        }
        Ok(())
    }

    /// Map a contiguous physical range into context slot `slot` (`0` or `1`)
    /// low-VA space.
    pub(crate) fn map_ctx_range(
        &self,
        dev: &Device<Bound>,
        mem: &mut FirmwareMemory,
        slot: usize,
        mut va: u64,
        mut phys: u64,
        mut len: usize,
        pte_flags: u64,
        overwrite: bool,
    ) -> Result {
        let root = self.ctx_low_root(slot)?;
        let page = uat::PAGE_SIZE;
        if len == 0
            || (va & uat::PAGE_OFFSET_MASK) != 0
            || (phys & uat::PAGE_OFFSET_MASK) != 0
            || (len & (page - 1)) != 0
        {
            return Err(EINVAL);
        }
        while len > 0 {
            let idx = UatIndices::from_va(va).ok_or(EINVAL)?;
            let l2 = self.walk_or_alloc_l2(dev, mem, root, idx)?;
            let pte_slot = l2 + (idx.l2 as u64) * 8;
            if !overwrite && (mem.read_phys_u64(pte_slot)? & uat::PTE_VALID) != 0 {
                return Err(EBUSY);
            }
            mem.write_pte_u64(pte_slot, encode_leaf_pte(phys, pte_flags))?;
            va += page as u64;
            phys += page as u64;
            len -= page;
        }
        Ok(())
    }

    /// Ensure `[va, va + len)` is backed by zeroed DMA pages in context `slot`
    /// low-VA space, skipping already-mapped pages.
    pub(crate) fn ensure_ctx_mapped(
        &self,
        dev: &Device<Bound>,
        mem: &mut FirmwareMemory,
        slot: usize,
        va: u64,
        len: usize,
        pte_flags: u64,
    ) -> Result {
        let root = self.ctx_low_root(slot)?;
        let page = uat::PAGE_SIZE as u64;
        if len == 0 || (va & uat::PAGE_OFFSET_MASK) != 0 || (len & (uat::PAGE_SIZE - 1)) != 0 {
            return Err(EINVAL);
        }
        let mut cur = va;
        let end = va.checked_add(len as u64).ok_or(EINVAL)?;
        while cur < end {
            let idx = UatIndices::from_va(cur).ok_or(EINVAL)?;
            if Self::lookup_pte(mem, root, idx)?.is_none() {
                let pa = mem.alloc_dma(dev, uat::PAGE_SIZE)?;
                let l2 = self.walk_or_alloc_l2(dev, mem, root, idx)?;
                mem.write_pte_u64(l2 + (idx.l2 as u64) * 8, encode_leaf_pte(pa, pte_flags))?;
            }
            cur += page;
        }
        Ok(())
    }

    /// Alias already-mapped firmware high pages `[high_va, high_va + len)` into
    /// context `slot` low VA `[low_va, low_va + len)`.
    pub(crate) fn alias_fw_to_ctx(
        &self,
        dev: &Device<Bound>,
        mem: &mut FirmwareMemory,
        slot: usize,
        low_va: u64,
        high_va: u64,
        len: usize,
        pte_flags: u64,
    ) -> Result {
        let page = uat::PAGE_SIZE;
        if len == 0
            || (low_va & uat::PAGE_OFFSET_MASK) != 0
            || (high_va & uat::PAGE_OFFSET_MASK) != 0
            || (len & (page - 1)) != 0
        {
            return Err(EINVAL);
        }
        for off in (0..len).step_by(page) {
            let phys = self.translate_fw(mem, high_va + off as u64)?;
            self.map_ctx_range(
                dev,
                mem,
                slot,
                low_va + off as u64,
                phys,
                page,
                pte_flags,
                true,
            )?;
        }
        Ok(())
    }

    /// Translate any byte address inside firmware high-VA space to physical PA.
    pub(crate) fn translate_fw(&self, mem: &FirmwareMemory, va: u64) -> Result<u64> {
        let page_va = va & !uat::PAGE_OFFSET_MASK;
        if let Some(page_pa) = self.fw_tlb.lookup(page_va) {
            return Ok(page_pa + (va & uat::PAGE_OFFSET_MASK));
        }
        let idx = UatIndices::from_fw_va_ias(page_va, self.fw_ias).ok_or(EINVAL)?;
        let pte = Self::lookup_pte(mem, self.fw_root, idx)?.ok_or(EFAULT)?;
        let page_pa = pte & uat::PTE_ADDR_MASK;
        self.fw_tlb.insert(page_va, page_pa);
        Ok(page_pa + (va & uat::PAGE_OFFSET_MASK))
    }

    /// Translate any byte address inside context `slot` low-VA space to PA.
    pub(crate) fn translate_ctx(&self, mem: &FirmwareMemory, slot: usize, va: u64) -> Result<u64> {
        let root = self.ctx_low_root(slot)?;
        let page_va = va & !uat::PAGE_OFFSET_MASK;
        let idx = UatIndices::from_va(page_va).ok_or(EINVAL)?;
        let pte = Self::lookup_pte(mem, root, idx)?.ok_or(EFAULT)?;
        Ok((pte & uat::PTE_ADDR_MASK) + (va & uat::PAGE_OFFSET_MASK))
    }

    /// Read a firmware-updated `u32` at firmware high VA `va`.
    pub(crate) fn read_fw_u32(&self, mem: &FirmwareMemory, va: u64) -> Result<u32> {
        let pa = self.translate_fw(mem, va)?;
        mem.read_phys_u32(pa)
    }

    /// Read a firmware-updated `u64` at firmware high VA `va`.
    pub(crate) fn read_fw_u64(&self, mem: &FirmwareMemory, va: u64) -> Result<u64> {
        let pa = self.translate_fw(mem, va)?;
        mem.read_phys_u64(pa)
    }

    /// Write a `u32` at firmware high VA `va` and clean/invalidate its line.
    pub(crate) fn write_fw_u32(&self, mem: &mut FirmwareMemory, va: u64, val: u32) -> Result {
        let pa = self.translate_fw(mem, va)?;
        mem.write_phys_u32(pa, val)
    }

    /// Write a `u64` at firmware high VA `va` and clean/invalidate its line.
    pub(crate) fn write_fw_u64(&self, mem: &mut FirmwareMemory, va: u64, val: u64) -> Result {
        let pa = self.translate_fw(mem, va)?;
        mem.write_phys_u64(pa, val)
    }

    /// Write an arbitrary byte slice into firmware high-VA memory, splitting
    /// cleanly across 16 KiB page boundaries.
    pub(crate) fn write_fw_bytes(&self, mem: &mut FirmwareMemory, va: u64, src: &[u8]) -> Result {
        let mut off = 0usize;
        while off < src.len() {
            let cur = va.checked_add(off as u64).ok_or(EINVAL)?;
            let page_rem = uat::PAGE_SIZE - ((cur as usize) & (uat::PAGE_SIZE - 1));
            let chunk = page_rem.min(src.len() - off);
            let pa = self.translate_fw(mem, cur)?;
            mem.write_phys_bytes(pa, &src[off..off + chunk])?;
            off += chunk;
        }
        Ok(())
    }

    /// Read an arbitrary byte slice from firmware high-VA memory across pages.
    pub(crate) fn read_fw_bytes(&self, mem: &FirmwareMemory, va: u64, dst: &mut [u8]) -> Result {
        let mut off = 0usize;
        while off < dst.len() {
            let cur = va.checked_add(off as u64).ok_or(EINVAL)?;
            let page_rem = uat::PAGE_SIZE - ((cur as usize) & (uat::PAGE_SIZE - 1));
            let chunk = page_rem.min(dst.len() - off);
            let pa = self.translate_fw(mem, cur)?;
            mem.read_phys_bytes(pa, &mut dst[off..off + chunk])?;
            off += chunk;
        }
        Ok(())
    }

    /// Write an arbitrary byte slice into context `slot` low-VA memory.
    pub(crate) fn write_ctx_bytes(
        &self,
        mem: &mut FirmwareMemory,
        slot: usize,
        va: u64,
        src: &[u8],
    ) -> Result {
        let mut off = 0usize;
        while off < src.len() {
            let cur = va.checked_add(off as u64).ok_or(EINVAL)?;
            let page_rem = uat::PAGE_SIZE - ((cur as usize) & (uat::PAGE_SIZE - 1));
            let chunk = page_rem.min(src.len() - off);
            let pa = self.translate_ctx(mem, slot, cur)?;
            mem.write_phys_bytes(pa, &src[off..off + chunk])?;
            off += chunk;
        }
        Ok(())
    }

    /// Install a boot context slot (`0` or `1`) in the hardware `TTBAT` using
    /// the clean invalid -> TLBI -> valid roots sequence.
    pub(crate) fn publish_boot_context(&self, mem: &mut FirmwareMemory, slot: usize) -> Result {
        if slot >= 2 {
            return Err(EINVAL);
        }
        let at = mem
            .ttbs_base()
            .checked_add((slot as u64) * (uat::TTBAT_ENTRY_SIZE as u64))
            .ok_or(EINVAL)?;
        mem.write_pte_u64(at, 0)?;
        mem.write_pte_u64(at + 8, 0)?;
        tlbi_vmalle1os();
        let tag = ((slot as u64) << uat::TTBAT_ASID_SHIFT) | uat::TTBAT_VALID;
        mem.write_pte_u64(at, (self.ctx_low_roots[slot] & uat::PTE_ADDR_MASK) | tag)?;
        mem.write_pte_u64(
            at + 8,
            (self.ctx_high_roots[slot] & uat::PTE_ADDR_MASK) | tag,
        )?;
        tlbi_vmalle1os();
        Ok(())
    }

    /// Install a boot context slot (`0` or `1`) in `TTBAT` using `self.fw_root`
    /// as `ttb1` (used by M1/M2 where context 0 shares the firmware high root).
    pub(crate) fn publish_boot_context_fw_high(
        &self,
        mem: &mut FirmwareMemory,
        slot: usize,
    ) -> Result {
        if slot >= 2 {
            return Err(EINVAL);
        }
        let at = mem
            .ttbs_base()
            .checked_add((slot as u64) * (uat::TTBAT_ENTRY_SIZE as u64))
            .ok_or(EINVAL)?;
        mem.write_pte_u64(at, 0)?;
        mem.write_pte_u64(at + 8, 0)?;
        tlbi_vmalle1os();
        let tag = ((slot as u64) << uat::TTBAT_ASID_SHIFT) | uat::TTBAT_VALID;
        mem.write_pte_u64(at, (self.ctx_low_roots[slot] & uat::PTE_ADDR_MASK) | tag)?;
        mem.write_pte_u64(at + 8, (self.fw_root & uat::PTE_ADDR_MASK) | tag)?;
        tlbi_vmalle1os();
        Ok(())
    }

    /// Physical address of the shared firmware L0 root table (`TTBR1`).
    #[inline]
    pub(crate) fn fw_root_phys(&self) -> u64 {
        self.fw_root
    }

    /// Unmap `[va, va + size)` from the firmware high root (`fw_root`) without
    /// heap allocation, invalidating the software `FwTlb` and invoking
    /// `on_unmapped(pa)` for each cleared leaf page so callers can reclaim DMA
    /// blocks infallibly.
    pub(crate) fn unmap_fw_range_with(
        &self,
        mem: &mut FirmwareMemory,
        va: u64,
        size: usize,
        mut on_unmapped: impl FnMut(&mut FirmwareMemory, u64),
    ) -> Result {
        if size == 0 || (va & uat::PAGE_OFFSET_MASK) != 0 || (size & (uat::PAGE_SIZE - 1)) != 0 {
            return Err(EINVAL);
        }
        let mut off = 0usize;
        while off < size {
            let cur_va = va.checked_add(off as u64).ok_or(EINVAL)?;
            let idx = UatIndices::from_fw_va_ias(cur_va, self.fw_ias).ok_or(EINVAL)?;
            let e0 = mem.read_phys_u64(self.fw_root + (idx.l0 as u64) * 8)?;
            if (e0 & uat::PTE_BRANCH) == uat::PTE_BRANCH {
                let e1 = mem.read_phys_u64((e0 & uat::PTE_ADDR_MASK) + (idx.l1 as u64) * 8)?;
                if (e1 & uat::PTE_BRANCH) == uat::PTE_BRANCH {
                    let l2_slot = (e1 & uat::PTE_ADDR_MASK) + (idx.l2 as u64) * 8;
                    let e2 = mem.read_phys_u64(l2_slot)?;
                    if (e2 & uat::PTE_VALID) != 0 {
                        let pa = e2 & uat::PTE_ADDR_MASK;
                        mem.write_pte_u64(l2_slot, 0)?;
                        on_unmapped(mem, pa);
                    }
                }
            }
            self.fw_tlb.invalidate_page(cur_va);
            off += uat::PAGE_SIZE;
        }
        Ok(())
    }

    /// Unmap `[va, va + size)` from context `slot`'s low page table (`ctx_low_roots[slot]`).
    pub(crate) fn unmap_ctx_range(
        &self,
        mem: &mut FirmwareMemory,
        slot: usize,
        va: u64,
        size: usize,
    ) -> Result {
        if slot >= 2
            || size == 0
            || (va & uat::PAGE_OFFSET_MASK) != 0
            || (size & (uat::PAGE_SIZE - 1)) != 0
        {
            return Err(EINVAL);
        }
        let root = self.ctx_low_roots[slot];
        let mut off = 0usize;
        while off < size {
            let cur_va = va.checked_add(off as u64).ok_or(EINVAL)?;
            let idx = UatIndices::from_va(cur_va).ok_or(EINVAL)?;
            let e0 = mem.read_phys_u64(root + (idx.l0 as u64) * 8)?;
            if (e0 & uat::PTE_BRANCH) == uat::PTE_BRANCH {
                let e1 = mem.read_phys_u64((e0 & uat::PTE_ADDR_MASK) + (idx.l1 as u64) * 8)?;
                if (e1 & uat::PTE_BRANCH) == uat::PTE_BRANCH {
                    let l2_slot = (e1 & uat::PTE_ADDR_MASK) + (idx.l2 as u64) * 8;
                    let e2 = mem.read_phys_u64(l2_slot)?;
                    if (e2 & uat::PTE_VALID) != 0 {
                        mem.write_pte_u64(l2_slot, 0)?;
                    }
                }
            }
            off += uat::PAGE_SIZE;
        }
        Ok(())
    }

    /// Install a userspace VM (`asid` in `1..=63`) in `TTBAT[asid]` using the
    /// clean invalid -> `TLBI` -> valid sequence. When `user_ttbr1_pa` is `None`,
    /// reuses the shared zeroed `empty_upper_root` page for `TTBR1`.
    pub(crate) fn install_user_context(
        &self,
        _dev: &Device<Bound>,
        mem: &mut FirmwareMemory,
        asid: u16,
        user_ttbr0_pa: u64,
        user_ttbr1_pa: Option<u64>,
    ) -> Result {
        if !(uat::FIRST_USER_ASID..=uat::LAST_USER_ASID).contains(&asid)
            || (user_ttbr0_pa & uat::PAGE_OFFSET_MASK) != 0
        {
            return Err(EINVAL);
        }
        let upper_pa = match user_ttbr1_pa {
            Some(pa) => {
                if (pa & uat::PAGE_OFFSET_MASK) != 0 {
                    return Err(EINVAL);
                }
                pa
            }
            None => self.empty_upper_root,
        };
        let at = mem
            .ttbs_base()
            .checked_add((asid as u64) * (uat::TTBAT_ENTRY_SIZE as u64))
            .ok_or(EINVAL)?;
        // Clear valid bits & flush TLB before programming new roots.
        let prev0 = mem.read_phys_u64(at)?;
        let prev1 = mem.read_phys_u64(at + 8)?;
        mem.write_pte_u64(at, prev0 & !uat::TTBAT_VALID)?;
        mem.write_pte_u64(at + 8, prev1 & !uat::TTBAT_VALID)?;
        let _ = prev0;
        crate::mem::tlbi_vmalle1os();

        let tag = ((asid as u64) << uat::TTBAT_ASID_SHIFT) | uat::TTBAT_VALID;
        mem.write_pte_u64(at, (user_ttbr0_pa & uat::PTE_ADDR_MASK) | tag)?;
        mem.write_pte_u64(at + 8, (upper_pa & uat::PTE_ADDR_MASK) | tag)?;
        tlbi_aside1os(asid);
        Ok(())
    }

    /// Invalidate and clear a userspace VM slot (`1..=63`) in `TTBAT[asid]`.
    pub(crate) fn clear_user_context(&self, mem: &mut FirmwareMemory, asid: u16) -> Result {
        if !(uat::FIRST_USER_ASID..=uat::LAST_USER_ASID).contains(&asid) {
            return Err(EINVAL);
        }
        let at = mem
            .ttbs_base()
            .checked_add((asid as u64) * (uat::TTBAT_ENTRY_SIZE as u64))
            .ok_or(EINVAL)?;
        mem.write_pte_u64(at, 0)?;
        mem.write_pte_u64(at + 8, 0)?;
        crate::mem::tlbi_vmalle1os();
        Ok(())
    }

    /// Clear `TTBAT` slots and restore all saved bootloader page tables after
    /// RTKit has cleanly shut down.
    pub(crate) fn teardown_restore(&self, mem: &mut FirmwareMemory) -> Result {
        mem.zero_phys(mem.ttbs_base(), uat::MAX_CONTEXTS * uat::TTBAT_ENTRY_SIZE)?;
        tlbi_vmalle1os();
        for saved in self.saved_boot_tables.iter() {
            mem.write_phys_bytes(saved.phys, &saved.bytes)?;
        }
        tlbi_vmalle1os();
        Ok(())
    }
}
