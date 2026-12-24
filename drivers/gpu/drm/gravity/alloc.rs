// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Pure-Rust coalescing virtual address range allocator (`VaAllocator`) and
//! RAII lease handle (`VaLease`) backing both the 64 GiB dynamic firmware
//! descriptor window (`FW_DESCRIPTOR_WINDOW_BASE`) and per-VM private driver
//! kernel-VA ranges (`kernel_start..kernel_end`).

#![expect(dead_code)]

use kernel::prelude::*;

use crate::hw::regs::uat;

/// Insert `val` at `idx` in `vec`, shifting trailing elements right.
#[inline]
fn kvec_insert<T>(vec: &mut KVec<T>, idx: usize, val: T) -> Result {
    vec.push(val, GFP_KERNEL)?;
    vec[idx..].rotate_right(1);
    Ok(())
}

/// Search direction when carving a virtual address range out of a free hole.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum AllocOrder {
    /// Allocate from the lowest-address fitting hole (default).
    LowFirst,
    /// Allocate from the highest-address fitting hole.
    HighFirst,
}

/// Contiguous free VA interval `[start, start + size)`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct FreeHole {
    start: u64,
    size: u64,
}

impl FreeHole {
    #[inline]
    const fn end(self) -> u64 {
        self.start + self.size
    }
}

/// Coalescing free-interval virtual address allocator over `[base, base + size)`.
///
/// Invariants:
/// - `holes` is sorted strictly ascending by `start`.
/// - Adjacent holes are always coalesced (`holes[i].end() < holes[i + 1].start`).
/// - All allocations and frees are multiples of [`uat::PAGE_SIZE`] (`16 KiB`).
pub(crate) struct VaAllocator {
    base: u64,
    size: u64,
    allocated_bytes: u64,
    active_allocs: usize,
    holes: KVec<FreeHole>,
}

impl VaAllocator {
    /// Create a new allocator covering `[base, base + size)`.
    pub(crate) fn new(base: u64, size: u64) -> Result<Self> {
        let mask = uat::PAGE_OFFSET_MASK;
        if size == 0 || (base & mask) != 0 || (size & mask) != 0 || base.checked_add(size).is_none()
        {
            return Err(EINVAL);
        }
        let mut holes = KVec::new();
        holes.push(FreeHole { start: base, size }, GFP_KERNEL)?;
        Ok(Self {
            base,
            size,
            allocated_bytes: 0,
            active_allocs: 0,
            holes,
        })
    }

    /// Start address of the managed VA window.
    #[inline]
    pub(crate) const fn base(&self) -> u64 {
        self.base
    }

    /// Total byte span of the managed VA window.
    #[inline]
    pub(crate) const fn total_size(&self) -> u64 {
        self.size
    }

    /// Currently allocated bytes across all live ranges.
    #[inline]
    pub(crate) const fn allocated_bytes(&self) -> u64 {
        self.allocated_bytes
    }

    /// Remaining free bytes across all holes.
    #[inline]
    pub(crate) const fn free_bytes(&self) -> u64 {
        self.size - self.allocated_bytes
    }

    /// Number of coalesced free intervals (diagnostic metric).
    #[inline]
    pub(crate) fn hole_count(&self) -> usize {
        self.holes.len()
    }

    /// Allocate a `size`-byte VA range aligned to `align` (power of two, `>= 16 KiB`).
    pub(crate) fn alloc(&mut self, size: u64, align: u64, order: AllocOrder) -> Result<u64> {
        let page = uat::PAGE_SIZE as u64;
        if size == 0
            || (size & uat::PAGE_OFFSET_MASK) != 0
            || align < page
            || !align.is_power_of_two()
        {
            return Err(EINVAL);
        }

        let found = match order {
            AllocOrder::LowFirst => self.find_low(size, align),
            AllocOrder::HighFirst => self.find_high(size, align),
        };
        let (idx, alloc_start) = found.ok_or(ENOSPC)?;
        // Pre-reserve enough hole slots so every future `free()` is strictly
        // infallible (`k` active allocations can create at most `k + 1` holes).
        let needed_cap = self.active_allocs.saturating_add(2);
        if self.holes.capacity() < needed_cap {
            self.holes
                .reserve(needed_cap - self.holes.len(), GFP_KERNEL)?;
        }
        let alloc_end = alloc_start + size;
        let hole = self.holes[idx];

        let left_size = alloc_start - hole.start;
        let right_size = hole.end() - alloc_end;

        match (left_size > 0, right_size > 0) {
            (false, false) => {
                let _ = self.holes.remove(idx);
            }
            (true, false) => {
                self.holes[idx] = FreeHole {
                    start: hole.start,
                    size: left_size,
                };
            }
            (false, true) => {
                self.holes[idx] = FreeHole {
                    start: alloc_end,
                    size: right_size,
                };
            }
            (true, true) => {
                self.holes[idx] = FreeHole {
                    start: hole.start,
                    size: left_size,
                };
                kvec_insert(
                    &mut self.holes,
                    idx + 1,
                    FreeHole {
                        start: alloc_end,
                        size: right_size,
                    },
                )?;
            }
        }

        self.allocated_bytes += size;
        self.active_allocs += 1;
        Ok(alloc_start)
    }

    /// Reserve an exact `[start, start + size)` range if completely free.
    pub(crate) fn alloc_fixed(&mut self, start: u64, size: u64) -> Result {
        let mask = uat::PAGE_OFFSET_MASK;
        let end = start.checked_add(size).ok_or(EINVAL)?;
        if size == 0
            || (start & mask) != 0
            || (size & mask) != 0
            || start < self.base
            || end > self.base + self.size
        {
            return Err(EINVAL);
        }

        let idx = self
            .holes
            .iter()
            .position(|h| h.start <= start && end <= h.end())
            .ok_or(EBUSY)?;
        let needed_cap = self.active_allocs.saturating_add(2);
        if self.holes.capacity() < needed_cap {
            self.holes
                .reserve(needed_cap - self.holes.len(), GFP_KERNEL)?;
        }
        let hole = self.holes[idx];
        let left_size = start - hole.start;
        let right_size = hole.end() - end;

        match (left_size > 0, right_size > 0) {
            (false, false) => {
                let _ = self.holes.remove(idx);
            }
            (true, false) => {
                self.holes[idx] = FreeHole {
                    start: hole.start,
                    size: left_size,
                };
            }
            (false, true) => {
                self.holes[idx] = FreeHole {
                    start: end,
                    size: right_size,
                };
            }
            (true, true) => {
                self.holes[idx] = FreeHole {
                    start: hole.start,
                    size: left_size,
                };
                kvec_insert(
                    &mut self.holes,
                    idx + 1,
                    FreeHole {
                        start: end,
                        size: right_size,
                    },
                )?;
            }
        }

        self.allocated_bytes += size;
        self.active_allocs += 1;
        Ok(())
    }

    /// Return `[start, start + size)` to the free list, coalescing neighbors.
    pub(crate) fn free(&mut self, start: u64, size: u64) -> Result {
        let mask = uat::PAGE_OFFSET_MASK;
        let end = start.checked_add(size).ok_or(EINVAL)?;
        if size == 0
            || (start & mask) != 0
            || (size & mask) != 0
            || start < self.base
            || end > self.base + self.size
            || size > self.allocated_bytes
        {
            return Err(EINVAL);
        }

        let insert_idx = self.holes.partition_point(|h| h.start < start);

        // Reject double-free overlapping an existing free hole.
        if insert_idx > 0 && self.holes[insert_idx - 1].end() > start {
            return Err(EINVAL);
        }
        if insert_idx < self.holes.len() && end > self.holes[insert_idx].start {
            return Err(EINVAL);
        }

        let merge_prev = insert_idx > 0 && self.holes[insert_idx - 1].end() == start;
        let merge_next = insert_idx < self.holes.len() && end == self.holes[insert_idx].start;

        match (merge_prev, merge_next) {
            (true, true) => {
                let next_size = self.holes[insert_idx].size;
                self.holes[insert_idx - 1].size += size + next_size;
                let _ = self.holes.remove(insert_idx);
            }
            (true, false) => {
                self.holes[insert_idx - 1].size += size;
            }
            (false, true) => {
                self.holes[insert_idx].start = start;
                self.holes[insert_idx].size += size;
            }
            (false, false) => {
                kvec_insert(&mut self.holes, insert_idx, FreeHole { start, size })?;
            }
        }

        self.allocated_bytes -= size;
        self.active_allocs = self.active_allocs.saturating_sub(1);
        Ok(())
    }

    fn find_low(&self, size: u64, align: u64) -> Option<(usize, u64)> {
        let align_mask = align - 1;
        for (idx, hole) in self.holes.iter().enumerate() {
            let aligned = hole.start.checked_add(align_mask)? & !align_mask;
            if aligned.checked_add(size).is_some_and(|e| e <= hole.end()) {
                return Some((idx, aligned));
            }
        }
        None
    }

    fn find_high(&self, size: u64, align: u64) -> Option<(usize, u64)> {
        let align_mask = align - 1;
        for (idx, hole) in self.holes.iter().enumerate().rev() {
            let Some(max_start) = hole.end().checked_sub(size) else {
                continue;
            };
            let aligned = max_start & !align_mask;
            if aligned >= hole.start {
                return Some((idx, aligned));
            }
        }
        None
    }
}
