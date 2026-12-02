// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Zero-trust DCP memory descriptor table and display-register allowlist.
//!
//! Firmware never receives real kernel virtual addresses. Every allocation or
//! register mapping is tracked behind an opaque [`MemDescId`] (`0..128`) and
//! every physical-mapping request from firmware is bounds-checked against the
//! DT-declared display register windows using overflow-safe arithmetic.

use kernel::prelude::*;

/// Maximum concurrent DCP memory descriptors (matches `DCP_MAX_MAPPINGS`).
pub const MAX_MAPPINGS: usize = 128;

/// Maximum DT display register windows (matches `MAX_DISP_REGISTERS`).
pub const MAX_DISP_REGISTERS: usize = 7;

/// Page alignment expected by the display IOMMU (`SZ_16K`).
pub const IOMMU_PAGE_SIZE: u64 = 16 * 1024;

/// Opaque memory descriptor token handed to firmware.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct MemDescId(pub u32);

/// Allowed physical register window populated from device tree.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub struct PhysRange {
    /// Inclusive physical start address.
    pub start: u64,
    /// Inclusive physical end address (`resource->end`).
    pub end: u64,
}

impl PhysRange {
    /// Returns the inclusive byte length (`end - start + 1`).
    #[inline]
    pub const fn len(self) -> u64 {
        self.end.saturating_sub(self.start).saturating_add(1)
    }

    /// Returns `true` if `[req_start, req_end]` is completely inside this window.
    #[inline]
    pub const fn contains_range(self, req_start: u64, req_end: u64) -> bool {
        req_start <= req_end && req_start >= self.start && req_end <= self.end
    }
}

/// Kind of resource owned by an occupied [`MemTable`] slot.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum MemEntryKind {
    /// Coherent DMA buffer allocated via `D451` (`allocate_buffer`).
    DmaBuffer {
        /// DVA assigned by the display DART.
        dva: u64,
        /// Requested size aligned to 4 KiB.
        logical_size: u64,
        /// Actual 16 KiB-aligned allocation size.
        mapped_size: u64,
        /// Whether currently mapped into the PIODMA IOMMU domain.
        piodma_mapped: bool,
    },
    /// Physical register mapping allocated via `D452` (`map_physical`).
    PhysReg {
        /// Physical base address (validated against DT allowlist).
        paddr: u64,
        /// DVA returned by `dma_map_resource`.
        dva: u64,
        /// Mapped byte length aligned to 4 KiB.
        size: u64,
    },
}

/// Zero-trust slot table and display-register allowlist shared by all chips.
pub struct MemTable {
    slots: [Option<MemEntryKind>; MAX_MAPPINGS],
    disp_regs: [Option<PhysRange>; MAX_DISP_REGISTERS],
    nr_disp_regs: usize,
}

impl MemTable {
    /// Creates an empty memory descriptor table.
    pub const fn new() -> Self {
        Self {
            slots: [None; MAX_MAPPINGS],
            disp_regs: [None; MAX_DISP_REGISTERS],
            nr_disp_regs: 0,
        }
    }

    /// Registers a DT-declared display register window in the physical allowlist.
    pub fn push_disp_reg(&mut self, range: PhysRange) -> Result<()> {
        if self.nr_disp_regs >= MAX_DISP_REGISTERS || range.start > range.end {
            return Err(EINVAL);
        }
        self.disp_regs[self.nr_disp_regs] = Some(range);
        self.nr_disp_regs += 1;
        Ok(())
    }

    /// Looks up a DT-declared display register window by index (`D411` `map_reg`).
    pub fn get_disp_reg(&self, index: u32) -> Result<PhysRange> {
        let idx = usize::try_from(index).map_err(|_| EINVAL)?;
        if idx >= self.nr_disp_regs {
            return Err(EINVAL);
        }
        self.disp_regs[idx].ok_or(EINVAL)
    }

    /// Validates that `[paddr, paddr + aligned_size - 1]` falls strictly inside
    /// an allowed DT display register window, using overflow-checked arithmetic.
    pub fn validate_physical_mapping(&self, paddr: u64, raw_size: u64) -> Result<u64> {
        if raw_size == 0 {
            return Err(EINVAL);
        }
        let aligned = raw_size.checked_next_multiple_of(4096).ok_or(EINVAL)?;
        let end = paddr
            .checked_add(aligned)
            .and_then(|v| v.checked_sub(1))
            .ok_or(EINVAL)?;

        for slot in &self.disp_regs[..self.nr_disp_regs] {
            if let Some(range) = slot {
                if range.contains_range(paddr, end) {
                    return Ok(aligned);
                }
            }
        }
        Err(EACCES)
    }

    /// Reserves the lowest free [`MemDescId`] slot and stores `entry`.
    pub fn insert(&mut self, entry: MemEntryKind) -> Result<MemDescId> {
        for (i, slot) in self.slots.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = Some(entry);
                return Ok(MemDescId(i as u32));
            }
        }
        Err(ENOSPC)
    }

    /// Validates a firmware-supplied `buffer` ID for PIODMA mapping (`D201`).
    pub fn validate_piodma_map(&self, raw_id: u64) -> Result<(MemDescId, u64, u64)> {
        let idx = usize::try_from(raw_id).map_err(|_| EINVAL)?;
        let entry = self.slots.get(idx).and_then(|s| *s).ok_or(EINVAL)?;
        match entry {
            MemEntryKind::DmaBuffer {
                dva, mapped_size, ..
            } => Ok((MemDescId(idx as u32), dva, mapped_size)),
            MemEntryKind::PhysReg { .. } => Err(EINVAL),
        }
    }

    /// Validates a firmware-supplied `(buffer, dva)` pair for PIODMA unmap (`D202`).
    pub fn validate_piodma_unmap(&self, raw_id: u64, expected_dva: u64) -> Result<(MemDescId, u64)> {
        let idx = usize::try_from(raw_id).map_err(|_| EINVAL)?;
        let entry = self.slots.get(idx).and_then(|s| *s).ok_or(EINVAL)?;
        match entry {
            MemEntryKind::DmaBuffer {
                dva, mapped_size, ..
            } => {
                if dva != expected_dva {
                    return Err(EINVAL);
                }
                Ok((MemDescId(idx as u32), mapped_size))
            }
            MemEntryKind::PhysReg { .. } => Err(EINVAL),
        }
    }

    /// Releases a firmware-supplied `mem_desc_id` (`D454`/`D456`), guarding
    /// against out-of-range IDs and double-frees.
    pub fn release(&mut self, raw_id: u32) -> Result<MemEntryKind> {
        let idx = usize::try_from(raw_id).map_err(|_| EINVAL)?;
        let slot = self.slots.get_mut(idx).ok_or(EINVAL)?;
        slot.take().ok_or(ENOENT)
    }
}
