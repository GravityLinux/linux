// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Independent firmware numeric namespace allocators:
//! - [`AsidAllocator`]: sticky LRU hardware ASIDs (`1..=63` in `TTBAT`)
//! - [`EventGridAllocator`]: hardware event grids (`0..128`, 1 per compute
//!   queue, 2 adjacent `[G, G+1]` per render queue, plus cross-queue consumer pins)
//! - [`PbSlotAllocator`]: dynamic Parameter Buffer slots (`0..1024`)
//! - [`OperandBankAllocator`]: dynamic shader operand bank IDs (`0..512`)

#![expect(dead_code)]

use kernel::prelude::*;

use crate::{
    fw::proto::layout,
    hw::regs::uat, //
};

/// Number of user ASID slots (`1..=63`, slot `0` is reserved for firmware).
pub(crate) const USER_ASID_COUNT: usize = (uat::LAST_USER_ASID - uat::FIRST_USER_ASID + 1) as usize;

/// Result of acquiring a sticky ASID slot for a VM.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct AsidAcquire {
    /// Hardware ASID assigned to this VM (`1..=63`).
    pub(crate) asid: u16,
    /// `true` if `TTBAT[asid]` must be programmed (fresh slot or evicted owner).
    pub(crate) needs_ttbat_update: bool,
    /// Previous VM ID evicted from `asid` (requires `TTBAT` clear + targeted ASID `TLBI`).
    pub(crate) evicted_vm: Option<u32>,
}

#[derive(Copy, Clone, Default)]
struct AsidSlot {
    owner_vm: Option<u32>,
    pin_count: u32,
    last_used: u64,
}

/// Sticky-LRU allocator for hardware UAT ASIDs (`1..=63`).
///
/// With `<= 63` active VMs, each VM retains its ASID across idle periods with
/// zero eviction churn. When `> 63` VMs compete, only unpinned (`pin_count == 0`)
/// slots are eligible for LRU eviction.
pub(crate) struct AsidAllocator {
    slots: [AsidSlot; USER_ASID_COUNT],
    clock: u64,
}

impl AsidAllocator {
    /// Construct an empty ASID allocator with all `63` user slots free.
    pub(crate) const fn new() -> Self {
        Self {
            slots: [AsidSlot {
                owner_vm: None,
                pin_count: 0,
                last_used: 0,
            }; USER_ASID_COUNT],
            clock: 0,
        }
    }

    #[inline]
    fn idx_to_asid(idx: usize) -> u16 {
        uat::FIRST_USER_ASID + (idx as u16)
    }

    #[inline]
    fn asid_to_idx(asid: u16) -> Option<usize> {
        if (uat::FIRST_USER_ASID..=uat::LAST_USER_ASID).contains(&asid) {
            Some((asid - uat::FIRST_USER_ASID) as usize)
        } else {
            None
        }
    }

    /// Permanently reserve a boot-owned ASID slot (e.g. ASID `1` on dual-ASC
    /// `G17P`, which holds boot context `ctx1` in `TTBAT[1]`).
    pub(crate) fn reserve_boot_asid(&mut self, asid: u16) -> Result {
        let idx = Self::asid_to_idx(asid).ok_or(EINVAL)?;
        self.slots[idx] = AsidSlot {
            owner_vm: Some(0),
            pin_count: 1,
            last_used: u64::MAX,
        };
        Ok(())
    }

    /// Return the currently resident ASID for `vm_id`, if any (without pinning).
    pub(crate) fn lookup(&self, vm_id: u32) -> Option<u16> {
        self.slots
            .iter()
            .position(|s| s.owner_vm == Some(vm_id))
            .map(Self::idx_to_asid)
    }

    /// Acquire (or reuse) an ASID for `vm_id` and increment its active pin count.
    ///
    /// Returns `EBUSY` only if all 63 user ASIDs are simultaneously pinned by
    /// in-flight GPU work from other VMs.
    pub(crate) fn pin_for_vm(&mut self, vm_id: u32) -> Result<AsidAcquire> {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;

        // Fast path: VM is already sticky-resident in TTBAT.
        if let Some(idx) = self.slots.iter().position(|s| s.owner_vm == Some(vm_id)) {
            let slot = &mut self.slots[idx];
            slot.pin_count = slot.pin_count.checked_add(1).ok_or(EOVERFLOW)?;
            slot.last_used = tick;
            return Ok(AsidAcquire {
                asid: Self::idx_to_asid(idx),
                needs_ttbat_update: false,
                evicted_vm: None,
            });
        }

        // Next: take the lowest free slot so sequential processes reuse the
        // same hardware ASID and its cached firmware PBState binding.
        for idx in 0..USER_ASID_COUNT {
            if self.slots[idx].owner_vm.is_none() {
                self.slots[idx] = AsidSlot {
                    owner_vm: Some(vm_id),
                    pin_count: 1,
                    last_used: tick,
                };
                return Ok(AsidAcquire {
                    asid: Self::idx_to_asid(idx),
                    needs_ttbat_update: true,
                    evicted_vm: None,
                });
            }
        }

        // Slow path: evict the least-recently-used unpinned slot.
        let mut victim: Option<(usize, u64)> = None;
        for (idx, slot) in self.slots.iter().enumerate() {
            if slot.pin_count == 0 && victim.is_none_or(|(_, best_tick)| slot.last_used < best_tick)
            {
                victim = Some((idx, slot.last_used));
            }
        }
        let (idx, _) = victim.ok_or(EBUSY)?;
        let evicted = self.slots[idx].owner_vm;
        self.slots[idx] = AsidSlot {
            owner_vm: Some(vm_id),
            pin_count: 1,
            last_used: tick,
        };
        Ok(AsidAcquire {
            asid: Self::idx_to_asid(idx),
            needs_ttbat_update: true,
            evicted_vm: evicted,
        })
    }

    /// Decrement the active pin count for `(asid, vm_id)` while leaving the
    /// slot sticky-resident for future submissions.
    pub(crate) fn unpin(&mut self, asid: u16, vm_id: u32) -> Result {
        let idx = Self::asid_to_idx(asid).ok_or(EINVAL)?;
        let slot = &mut self.slots[idx];
        if slot.owner_vm != Some(vm_id) || slot.pin_count == 0 {
            return Err(EINVAL);
        }
        slot.pin_count -= 1;
        Ok(())
    }

    /// Release a VM's sticky ASID slot on VM destruction (returns the freed
    /// ASID if it was resident so caller can clear `TTBAT` + issue `TLBI`).
    pub(crate) fn release_vm(&mut self, vm_id: u32) -> Result<Option<u16>> {
        let Some(idx) = self.slots.iter().position(|s| s.owner_vm == Some(vm_id)) else {
            return Ok(None);
        };
        if self.slots[idx].pin_count != 0 {
            return Err(EBUSY);
        }
        self.slots[idx] = AsidSlot::default();
        Ok(Some(Self::idx_to_asid(idx)))
    }
}

#[derive(Copy, Clone, Default)]
struct GridState {
    leased: bool,
    consumer_pins: u32,
    /// Last retired hardware milestone on this event grid (monotonic across queue reuse).
    milestone: u32,
    /// `EventGridAllocator::release_seq` when this grid's last render pair was released.
    released_seq: u64,
}

/// Allocator for the 128 hardware event grids (`0..128`).
///
/// - Compute queues lease 1 grid `[G]`.
/// - Render queues lease 2 adjacent grids `[G, G+1]` (TA=`G`, FR=`G+1`).
/// - Cross-queue downstream consumers pin a grid via [`Self::pin_consumer`],
///   preventing reassignment until all downstream `WorkRecord`s retire.
pub(crate) struct EventGridAllocator {
    grids: [GridState; layout::MAX_EVENT_GRIDS],
    next_single: usize,
    next_pair: usize,
    release_seq: u64,
}

impl EventGridAllocator {
    pub(crate) const fn new() -> Self {
        Self {
            grids: [GridState {
                leased: false,
                consumer_pins: 0,
                milestone: 0,
                released_seq: 0,
            }; layout::MAX_EVENT_GRIDS],
            next_single: 0,
            next_pair: 0,
            release_seq: 0,
        }
    }

    /// Current monotonic hardware milestone for `grid`.
    #[inline]
    pub(crate) fn milestone(&self, grid: u8) -> u32 {
        self.grids
            .get(usize::from(grid))
            .map_or(0, |g| g.milestone)
    }

    /// Record the highest retired hardware milestone for `grid` before releasing it.
    #[inline]
    pub(crate) fn record_milestone(&mut self, grid: u8, milestone: u32) {
        if let Some(g) = self.grids.get_mut(usize::from(grid)) {
            if milestone > g.milestone {
                g.milestone = milestone;
            }
        }
    }

    /// Lease one idle, unpinned event grid for a compute queue (round-robin).
    pub(crate) fn alloc_single(&mut self) -> Result<u8> {
        let cap = layout::MAX_EVENT_GRIDS;
        for step in 0..cap {
            let idx = (self.next_single + step) % cap;
            let g = &mut self.grids[idx];
            if !g.leased && g.consumer_pins == 0 {
                g.leased = true;
                self.next_single = (idx + 1) % cap;
                return Ok(idx as u8);
            }
        }
        Err(ENOSPC)
    }

    /// Lease two adjacent even-aligned idle, unpinned event grids `[G, G+1]`
    /// strictly below `max_grid` (skipping bits set in `reserved_mask`), wrapping
    /// round-robin within `0..max_grid`.
    /// Allocate a single free event grid, preferring `[min_grid, max_grid)` and
    /// falling back to `[0, min_grid)` (skipping any grid in a reserved pair).
    pub(crate) fn alloc_single_in_range(
        &mut self,
        min_grid: u8,
        max_grid: u8,
        reserved_mask: u32,
    ) -> Result<u8> {
        let lo = usize::from(min_grid);
        let hi = usize::from(max_grid).min(layout::MAX_EVENT_GRIDS);
        if lo >= hi {
            return Err(EINVAL);
        }
        let is_reserved = |cand: usize| {
            let pair_base = cand & !1usize;
            pair_base < 32 && ((reserved_mask >> pair_base) & 1) != 0
        };
        let span = hi - lo;
        let start = if self.next_single >= lo && self.next_single < hi {
            self.next_single - lo
        } else {
            0
        };
        for off in 0..span {
            let cand = lo + ((start + off) % span);
            if !is_reserved(cand) && !self.grids[cand].leased && self.grids[cand].consumer_pins == 0
            {
                self.grids[cand].leased = true;
                self.next_single = lo + ((start + off + 1) % span);
                return Ok(cand as u8);
            }
        }
        Err(ENOSPC)
    }

    /// Lease the render grid pair `[ta_grid, ta_grid + 1]` if both grids are idle and unpinned.
    pub(crate) fn alloc_render_pair_at(&mut self, ta_grid: u8) -> Result<(u8, u8)> {
        let idx = usize::from(ta_grid);
        if idx + 1 >= layout::MAX_EVENT_GRIDS
            || self.grids[idx].leased
            || self.grids[idx].consumer_pins != 0
            || self.grids[idx + 1].leased
            || self.grids[idx + 1].consumer_pins != 0
        {
            return Err(EBUSY);
        }
        self.grids[idx].leased = true;
        self.grids[idx + 1].leased = true;
        Ok((ta_grid, ta_grid + 1))
    }

    /// Lease an idle, unpinned render grid pair from all valid ranges in `spec`
    /// (`0..render_max_grid` skipping `render_reserved_mask` plus `render_extra_grids`).
    pub(crate) fn alloc_render_pair(&mut self, spec: &crate::hw::GridAllocSpec) -> Result<(u8, u8)> {
        let count = spec.render_pair_count();
        let idx = (0..count)
            .filter_map(|slot| spec.render_pair_for_slot(slot).map(usize::from))
            .filter(|&idx| {
                idx + 1 < layout::MAX_EVENT_GRIDS
                    && !self.grids[idx].leased
                    && self.grids[idx].consumer_pins == 0
                    && !self.grids[idx + 1].leased
                    && self.grids[idx + 1].consumer_pins == 0
            })
            .min_by_key(|&idx| self.grids[idx].released_seq)
            .ok_or(ENOSPC)?;
        self.grids[idx].leased = true;
        self.grids[idx + 1].leased = true;
        Ok((idx as u8, (idx + 1) as u8))
    }

    /// Returns `true` if `grid` has zero downstream cross-queue consumer pins.
    #[inline]
    pub(crate) fn is_unpinned(&self, grid: u8) -> bool {
        self.grids
            .get(usize::from(grid))
            .is_some_and(|g| g.consumer_pins == 0)
    }

    pub(crate) fn alloc_pair_below(
        &mut self,
        max_grid: u8,
        reserved_mask: u32,
    ) -> Result<(u8, u8)> {
        let limit = usize::from(max_grid).min(layout::MAX_EVENT_GRIDS) & !1usize;
        if limit < 2 {
            return Err(ENOSPC);
        }
        let idx = (0..limit / 2)
            .map(|p| p * 2)
            .filter(|&idx| {
                let reserved = idx < 32 && ((reserved_mask >> idx) & 1) != 0;
                !reserved
                    && !self.grids[idx].leased
                    && self.grids[idx].consumer_pins == 0
                    && !self.grids[idx + 1].leased
                    && self.grids[idx + 1].consumer_pins == 0
            })
            .min_by_key(|&idx| self.grids[idx].released_seq)
            .ok_or(ENOSPC)?;
        self.grids[idx].leased = true;
        self.grids[idx + 1].leased = true;
        self.next_pair = (idx + 2) % limit;
        Ok((idx as u8, (idx + 1) as u8))
    }

    /// Lease two adjacent idle, unpinned event grids `[G, G+1]` for a render queue (round-robin).
    pub(crate) fn alloc_pair(&mut self) -> Result<(u8, u8)> {
        let cap = layout::MAX_EVENT_GRIDS - 1;
        for step in 0..cap {
            let idx = (self.next_pair + step) % cap;
            if !self.grids[idx].leased
                && self.grids[idx].consumer_pins == 0
                && !self.grids[idx + 1].leased
                && self.grids[idx + 1].consumer_pins == 0
            {
                self.grids[idx].leased = true;
                self.grids[idx + 1].leased = true;
                self.next_pair = (idx + 2) % cap;
                return Ok((idx as u8, (idx + 1) as u8));
            }
        }
        Err(ENOSPC)
    }

    /// Allocate `count` contiguous free & unpinned event grids starting at or
    /// above `min_grid` in round-robin order to avoid immediate grid churn.
    pub(crate) fn alloc_contiguous(&mut self, count: u8, min_grid: u8) -> Result<u8> {
        let n = usize::from(count);
        let start = usize::from(min_grid);
        if n == 0 || start + n > layout::MAX_EVENT_GRIDS {
            return Err(EINVAL);
        }
        let span = layout::MAX_EVENT_GRIDS - n - start + 1;
        let cursor = if self.next_single >= start && self.next_single < start + span {
            self.next_single - start
        } else {
            0
        };
        for step in 0..span {
            let base = start + ((cursor + step) % span);
            if self.grids[base..base + n]
                .iter()
                .all(|g| !g.leased && g.consumer_pins == 0)
            {
                for g in &mut self.grids[base..base + n] {
                    g.leased = true;
                }
                self.next_single = start + ((base - start + n) % span);
                return Ok(base as u8);
            }
        }
        Err(ENOSPC)
    }

    /// Release `count` contiguous leased event grids starting at `base`.
    pub(crate) fn release_contiguous(&mut self, base: u8, count: u8) -> Result {
        let b = usize::from(base);
        let n = usize::from(count);
        if n == 0 || b + n > layout::MAX_EVENT_GRIDS {
            return Err(EINVAL);
        }
        for g in &mut self.grids[b..b + n] {
            g.leased = false;
        }
        Ok(())
    }

    /// Release a single event grid back to the pool (may still remain blocked
    /// from reuse until `consumer_pins == 0`).
    pub(crate) fn release_single(&mut self, grid: u8) -> Result {
        let g = self.grids.get_mut(usize::from(grid)).ok_or(EINVAL)?;
        if !g.leased {
            return Err(EINVAL);
        }
        g.leased = false;
        Ok(())
    }

    /// Release a render pair `[G, G+1]`.
    pub(crate) fn release_pair(&mut self, ta_grid: u8) -> Result {
        if usize::from(ta_grid) + 1 >= layout::MAX_EVENT_GRIDS {
            return Err(EINVAL);
        }
        if !self.grids[usize::from(ta_grid)].leased || !self.grids[usize::from(ta_grid) + 1].leased
        {
            return Err(EINVAL);
        }
        self.grids[usize::from(ta_grid)].leased = false;
        self.grids[usize::from(ta_grid) + 1].leased = false;
        self.release_seq = self.release_seq.wrapping_add(1);
        self.grids[usize::from(ta_grid)].released_seq = self.release_seq;
        self.grids[usize::from(ta_grid) + 1].released_seq = self.release_seq;
        Ok(())
    }

    /// Record a downstream cross-queue consumer dependency on `grid`.
    pub(crate) fn pin_consumer(&mut self, grid: u8) -> Result {
        let g = self.grids.get_mut(usize::from(grid)).ok_or(EINVAL)?;
        g.consumer_pins = g.consumer_pins.checked_add(1).ok_or(EOVERFLOW)?;
        Ok(())
    }

    /// Drop a downstream cross-queue consumer dependency on `grid`.
    pub(crate) fn unpin_consumer(&mut self, grid: u8) -> Result {
        let g = self.grids.get_mut(usize::from(grid)).ok_or(EINVAL)?;
        if g.consumer_pins == 0 {
            return Err(EINVAL);
        }
        g.consumer_pins -= 1;
        Ok(())
    }

    /// Number of currently free & unpinned grids.
    pub(crate) fn available_count(&self) -> usize {
        self.grids
            .iter()
            .filter(|g| !g.leased && g.consumer_pins == 0)
            .count()
    }
}

/// Fixed-capacity bitmap allocator for numeric firmware slot tables.
pub(crate) struct BitmapSlotAllocator<const WORDS: usize> {
    bits: [u64; WORDS],
    limit: usize,
    used: usize,
}

impl<const WORDS: usize> BitmapSlotAllocator<WORDS> {
    /// Construct an empty bitmap allocator over `0..limit` (`limit <= WORDS * 64`).
    pub(crate) const fn new(limit: usize) -> Self {
        assert!(limit <= WORDS * 64);
        Self {
            bits: [0u64; WORDS],
            limit,
            used: 0,
        }
    }

    /// Allocate the lowest free slot index.
    pub(crate) fn alloc(&mut self) -> Result<u32> {
        self.alloc_below(self.limit as u32)
    }

    /// Allocate the lowest free slot index strictly below `max_slot`.
    pub(crate) fn alloc_below(&mut self, max_slot: u32) -> Result<u32> {
        self.alloc_below_from(0, max_slot)
    }

    /// Allocate the lowest free slot index in `min_slot..max_slot`.
    pub(crate) fn alloc_below_from(&mut self, min_slot: u32, max_slot: u32) -> Result<u32> {
        let cap = self.limit.min(max_slot as usize);
        let start = min_slot as usize;
        if start >= cap {
            return Err(ENOSPC);
        }
        for slot in start..cap {
            let word = &mut self.bits[slot / 64];
            let mask = 1u64 << (slot % 64);
            if (*word & mask) == 0 {
                *word |= mask;
                self.used += 1;
                return Ok(slot as u32);
            }
        }
        Err(ENOSPC)
    }

    /// Allocate a specific `slot` index if currently free.
    pub(crate) fn alloc_exact(&mut self, slot: u32) -> Result {
        let idx = slot as usize;
        if idx >= self.limit {
            return Err(EINVAL);
        }
        let word = &mut self.bits[idx / 64];
        let mask = 1u64 << (idx % 64);
        if (*word & mask) != 0 {
            return Err(EBUSY);
        }
        *word |= mask;
        self.used += 1;
        Ok(())
    }

    /// Release a previously allocated slot index.
    pub(crate) fn free(&mut self, slot: u32) -> Result {
        let idx = slot as usize;
        if idx >= self.limit {
            return Err(EINVAL);
        }
        let word = &mut self.bits[idx / 64];
        let mask = 1u64 << (idx % 64);
        if (*word & mask) == 0 {
            return Err(EINVAL);
        }
        *word &= !mask;
        self.used -= 1;
        Ok(())
    }

    /// Number of currently allocated slots.
    #[inline]
    pub(crate) const fn used_count(&self) -> usize {
        self.used
    }
}

/// Dynamic Parameter Buffer slot allocator (`0..1024`, 16 × 64-bit words).
pub(crate) type PbSlotAllocator = BitmapSlotAllocator<{ layout::MAX_PB_SLOTS / 64 }>;

/// Dynamic shader operand bank allocator (`0..512`, 8 × 64-bit words).
pub(crate) type OperandBankAllocator = BitmapSlotAllocator<{ layout::MAX_OPERAND_BANKS / 64 }>;
