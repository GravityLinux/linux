// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Per-VM 3D render scratch cache parameterized by [`crate::hw::ScratchSpec`]:
//! - `PerScene`: M1/M2 per-scene tilemap/heapmeta/aux_fb buffers
//! - `Compact`: Apple9/10 fixed deflake/aux_fb/status + 8-slot rotating tilemap LRU cache

use kernel::prelude::*;

use crate::{
    fw::{
        proto::layout,
        render::RenderGeometry, //
    },
    hw::{
        regs::uat,
        ScratchSpec, //
    },
    mmu::Vm,
};

const MAX_CACHED_GEOMETRIES: usize = 32;
/// Per-VM cap on cached render scratch (tilemap ring + TPC) bytes.
const MAX_CACHED_SCRATCH_BYTES: usize = 64 << 20;
/// Initial physical scratch ring depth mapped per geometry; grows lazily
/// (`4 -> 8 -> 16 -> 32 -> 64`) in-place inside its reserved VA span on demand.
const INITIAL_SCRATCH_SLOTS: usize = 4;

#[inline]
fn free_scratch_va(vm: &Vm<'_>, use_kernel_va: bool, va: u64, span: u64) {
    if use_kernel_va {
        vm.free_kernel_va(va, span);
    } else {
        vm.free_compact_va(va, span);
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct GeometryKey {
    tiles_x: u64,
    tiles_y: u64,
    utile_width: u32,
    utile_height: u32,
    layers: u32,
}

struct CachedGeometry {
    key: GeometryKey,
    ring_va: u64,
    ring_span: u64,
    ring_mapped_bytes: usize,
    tpc_va: u64,
    tpc_span: u64,
    tpc_mapped_bytes: usize,
    tpc_stride: usize,
    mapped_slots: usize,
    max_slots: usize,
    scratch_stride: usize,
    cluster_tilemaps_offset: usize,
    cluster_meta_offset: usize,
    cluster_meta_size: usize,
    cluster_layermeta_offset: usize,
    cluster_layermeta_size: usize,
    heap_offset: usize,
    tpc_size_reg: u64,
    sequence: u64,
    in_use_mask: u64,
    dirty_mask: u64,
    last_used: u64,
}

/// Active per-render scratch & deflake/status VA binding returned by [`RenderScratchCache::acquire`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct ScratchBinding {
    pub(crate) ring_va: u64,
    pub(crate) slot_idx: u8,
    pub(crate) tilemap_va: u64,
    pub(crate) tilemap_c1_va: u64,
    pub(crate) heapmeta_va: u64,
    pub(crate) layermeta_va: u64,
    pub(crate) tpc_va: u64,
    pub(crate) tpc_size_reg: u64,
    pub(crate) deflake_1_va: u64,
    pub(crate) deflake_2_va: u64,
    pub(crate) deflake_3_va: u64,
    pub(crate) ta_status_va: u64,
    pub(crate) fr_status_va: u64,
    pub(crate) aux_fb_va: u64,
    pub(crate) cluster_buf_va: u64,
    pub(crate) cluster_layermeta_va: u64,
}

/// Per-VM render scratch buffer owner and geometry LRU cache.
pub(crate) struct RenderScratchCache {
    spec: ScratchSpec,
    /// The shrinker may drop the backing of cached geometries while the VM is idle.
    evictable: bool,
    deflake_1_va: u64,
    deflake_2_va: u64,
    deflake_3_va: u64,
    ta_status_va: u64,
    fr_status_va: u64,
    aux_fb_va: u64,
    entries: KVec<CachedGeometry>,
    tick: u64,
}

impl RenderScratchCache {
    /// Allocate and initialize fixed render scratch buffers driven solely by `spec`.
    ///
    /// `evictable` lets the shrinker drop the backing of cached geometries
    /// while the VM is idle; the fixed buffers allocated here stay pinned.
    pub(crate) fn create(vm: &Vm<'_>, spec: ScratchSpec, evictable: bool) -> Result<Self> {
        let page = uat::PAGE_SIZE;
        match spec {
            ScratchSpec::PerScene { aux_fb_size, .. } => {
                let aux_aligned = (aux_fb_size + page - 1) & !(page - 1);
                let aux_fb_va = vm.alloc_kernel_va(aux_aligned as u64, page as u64)?;
                vm.alloc_and_map_render_region(aux_fb_va, aux_aligned, None)?;
                let preempt_size = 2 * page;
                let preempt_va = vm.alloc_kernel_va(preempt_size as u64, page as u64)?;
                vm.alloc_and_map_render_region(preempt_va, preempt_size, None)?;
                Ok(Self {
                    spec,
                    evictable,
                    deflake_1_va: preempt_va,
                    deflake_2_va: preempt_va + 0x4000,
                    deflake_3_va: preempt_va + 0x6000,
                    ta_status_va: 0,
                    fr_status_va: 0,
                    aux_fb_va,
                    entries: KVec::new(),
                    tick: 0,
                })
            }
            ScratchSpec::Compact(c) => {
                vm.alloc_and_map_render_region(c.deflake_va, c.deflake_size, None)?;
                if c.maps_status_in_scratch {
                    vm.alloc_and_map_render_region(c.ta_status_va, page, None)?;
                    vm.alloc_and_map_render_region(c.fr_status_va, page, None)?;
                }
                if let Some((off, desc_lo, desc_hi)) = c.aux_fb_seed {
                    use crate::fw::{initdata::AuxFbHeader, WireStruct};
                    let mut aux_init = KVVec::new();
                    aux_init.extend_with(c.aux_fb_size, 0, GFP_KERNEL)?;
                    let hdr = AuxFbHeader::wire_from_bytes_mut(&mut aux_init[off..])
                        .map_err(|_| EINVAL)?;
                    hdr.descriptor_lo = desc_lo.into();
                    hdr.descriptor_hi = desc_hi.into();
                    vm.alloc_and_map_render_region(c.aux_fb_va, c.aux_fb_size, Some(&aux_init))?;
                } else {
                    vm.alloc_and_map_render_region(c.aux_fb_va, c.aux_fb_size, None)?;
                }
                Ok(Self {
                    spec,
                    evictable,
                    deflake_1_va: c.deflake_va + c.deflake_offsets[0],
                    deflake_2_va: c.deflake_va + c.deflake_offsets[1],
                    deflake_3_va: c.deflake_va + c.deflake_offsets[2],
                    ta_status_va: c.ta_status_va,
                    fr_status_va: c.fr_status_va,
                    aux_fb_va: c.aux_fb_va,
                    entries: KVec::new(),
                    tick: 0,
                })
            }
        }
    }

    /// Look up or allocate the rotating tilemap ring + persistent TPC buffer for `geom`.
    pub(crate) fn acquire(&mut self, vm: &Vm<'_>, geom: &RenderGeometry) -> Result<ScratchBinding> {
        let (tpc_mult, layered_heap_off, layermeta_after, cluster_splits, cluster_meta_sz) =
            match self.spec {
                ScratchSpec::PerScene { .. } => (1u64, 0u64, 0u64, 0usize, 0usize),
                ScratchSpec::Compact(c) => (
                    c.tpc_multiplier,
                    c.layered_heapmeta_offset,
                    c.layered_layermeta_after_heapmeta,
                    c.cluster_tilemap_splits,
                    c.cluster_meta_size,
                ),
            };
        let key = GeometryKey {
            tiles_x: geom.tiles_x,
            tiles_y: geom.tiles_y,
            utile_width: geom.utile_width,
            utile_height: geom.utile_height,
            layers: geom.layers,
        };
        self.tick = self.tick.wrapping_add(1);
        let now = self.tick;

        let use_kernel_va = matches!(self.spec, ScratchSpec::PerScene { .. });
        let page = uat::PAGE_SIZE;

        let idx = if let Some(pos) = self.entries.iter().position(|e| e.key == key) {
            pos
        } else {
            if self.entries.len() >= MAX_CACHED_GEOMETRIES {
                if let Some((evict_idx, _)) = self
                    .entries
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.in_use_mask == 0)
                    .min_by_key(|(_, e)| e.last_used)
                {
                    if let Ok(old) = self.entries.remove(evict_idx) {
                        let _ =
                            vm.unmap_and_free_render_region(old.ring_va, old.ring_mapped_bytes);
                        let _ = vm.unmap_and_free_render_region(old.tpc_va, old.tpc_mapped_bytes);
                        free_scratch_va(vm, use_kernel_va, old.ring_va, old.ring_span);
                        free_scratch_va(vm, use_kernel_va, old.tpc_va, old.tpc_span);
                    }
                }
            }

            let tpc_size_reg = (geom.tpc_bytes as u64)
                .checked_mul(tpc_mult)
                .ok_or(ENOMEM)?;
            let tpc_bytes_aligned =
                ((tpc_size_reg as usize).checked_add(0xfff).ok_or(ENOMEM)?) & !0xfff;
            let (
                cluster_tilemaps_offset,
                cluster_meta_offset,
                cluster_meta_size,
                cluster_layermeta_offset,
                cluster_layermeta_size,
                tpc_raw_bytes,
            ) = if cluster_splits > 0 {
                let ctmp_bytes = (geom
                    .tilemap_bytes
                    .checked_mul(cluster_splits)
                    .ok_or(ENOMEM)?
                    .checked_add(0xfff)
                    .ok_or(ENOMEM)?)
                    & !0xfff;
                let cm_off = tpc_bytes_aligned.checked_add(ctmp_bytes).ok_or(ENOMEM)?;
                let cm_sz = (cluster_meta_sz.checked_add(0xfff).ok_or(ENOMEM)?) & !0xfff;
                let clm_off = cm_off.checked_add(cm_sz).ok_or(ENOMEM)?;
                let clm_sz = if geom.layers > 1 {
                    let per_split = usize::try_from(layered_heap_off.max(0x100))
                        .map_err(|_| ENOMEM)?;
                    (per_split
                        .checked_mul(cluster_splits)
                        .ok_or(ENOMEM)?
                        .checked_add(0xfff)
                        .ok_or(ENOMEM)?)
                        & !0xfff
                } else {
                    0
                };
                let tot = clm_off.checked_add(clm_sz).ok_or(ENOMEM)?;
                (tpc_bytes_aligned, cm_off, cm_sz, clm_off, clm_sz, tot)
            } else {
                (0, 0, 0, 0, 0, tpc_size_reg as usize)
            };
            let tpc_stride = (tpc_raw_bytes.checked_add(page - 1).ok_or(ENOMEM)?) & !(page - 1);
            const TARGET_SCRATCH_RING_BYTES: usize = 32 * 1024 * 1024;
            const MAX_SCRATCH_BYTES_PER_GEOM: usize = 128 * 1024 * 1024;
            let extra_meta = if geom.layers > 1 {
                if layermeta_after != 0 {
                    usize::try_from(layermeta_after.saturating_sub(0x200) + 0x100)
                        .map_err(|_| ENOMEM)?
                } else {
                    usize::try_from(layered_heap_off).map_err(|_| ENOMEM)?
                }
            } else {
                0
            };
            let (heap_offset, base_stride) = (geom.heap_offset, geom.scratch_stride);
            let scratch_stride = base_stride
                .checked_add(extra_meta)
                .and_then(|s| s.checked_add(0x1ff))
                .map(|s| s & !0x1ff)
                .ok_or(ENOMEM)?;
            let per_slot_bytes = scratch_stride.saturating_add(tpc_stride).max(page);
            let max_fit = (TARGET_SCRATCH_RING_BYTES / per_slot_bytes).max(1);
            let max_slots = max_fit.min(layout::RENDER_SCRATCH_SLOTS);
            let max_ring_raw = scratch_stride.checked_mul(max_slots).ok_or(ENOMEM)?;
            let max_ring_bytes = (max_ring_raw + page - 1) & !(page - 1);
            let max_tpc_bytes = tpc_stride.checked_mul(max_slots).ok_or(ENOMEM)?;
            if max_ring_bytes.saturating_add(max_tpc_bytes) > MAX_SCRATCH_BYTES_PER_GEOM {
                return Err(ENOMEM);
            }

            // Reserve VA for `max_slots` upfront (zero physical RAM), but only
            // back `INITIAL_SCRATCH_SLOTS` pages initially and grow in-place.
            let mapped_slots = INITIAL_SCRATCH_SLOTS.min(max_slots);
            let ring_mapped_raw = scratch_stride.checked_mul(mapped_slots).ok_or(ENOMEM)?;
            let ring_mapped_bytes = (ring_mapped_raw + page - 1) & !(page - 1);
            let tpc_mapped_bytes = tpc_stride.checked_mul(mapped_slots).ok_or(ENOMEM)?;

            let ring_span = (max_ring_bytes as u64) + (page as u64);
            let tpc_span = (max_tpc_bytes as u64) + (page as u64);
            self.entries.reserve(1, GFP_KERNEL)?;

            let ring_va = if use_kernel_va {
                vm.alloc_kernel_va(ring_span, page as u64)?
            } else {
                vm.alloc_compact_va(ring_span, page as u64)?
            };
            let tpc_va = match if use_kernel_va {
                vm.alloc_kernel_va(tpc_span, page as u64)
            } else {
                vm.alloc_compact_va(tpc_span, page as u64)
            } {
                Ok(v) => v,
                Err(e) => {
                    free_scratch_va(vm, use_kernel_va, ring_va, ring_span);
                    return Err(e);
                }
            };
            let evictable = self.evictable;
            if let Err(e) =
                vm.alloc_and_map_zeroed_render_region(ring_va, ring_mapped_bytes, evictable)
            {
                free_scratch_va(vm, use_kernel_va, ring_va, ring_span);
                free_scratch_va(vm, use_kernel_va, tpc_va, tpc_span);
                return Err(e);
            }
            if let Err(e) =
                vm.alloc_and_map_zeroed_render_region(tpc_va, tpc_mapped_bytes, evictable)
            {
                let _ = vm.unmap_and_free_render_region(ring_va, ring_mapped_bytes);
                free_scratch_va(vm, use_kernel_va, ring_va, ring_span);
                free_scratch_va(vm, use_kernel_va, tpc_va, tpc_span);
                return Err(e);
            }

            let _ = self.entries.push_within_capacity(CachedGeometry {
                key,
                ring_va,
                ring_span,
                ring_mapped_bytes,
                tpc_va,
                tpc_span,
                tpc_mapped_bytes,
                tpc_stride,
                mapped_slots,
                max_slots,
                scratch_stride,
                cluster_tilemaps_offset,
                cluster_meta_offset,
                cluster_meta_size,
                cluster_layermeta_offset,
                cluster_layermeta_size,
                heap_offset,
                tpc_size_reg,
                sequence: 0,
                in_use_mask: 0,
                dirty_mask: 0,
                last_used: now,
            });
            self.entries.len() - 1
        };

        let entry = &mut self.entries[idx];
        entry.last_used = now;

        let mut nslots = entry.mapped_slots;
        let start = (entry.sequence as usize) % nslots;
        let mut chosen = None;
        for off in 0..nslots {
            let cand = (start + off) % nslots;
            if (entry.in_use_mask & (1u64 << cand)) == 0 {
                chosen = Some(cand);
                break;
            }
        }
        if chosen.is_none() && entry.mapped_slots < entry.max_slots {
            let new_slots = (entry.mapped_slots * 2).min(entry.max_slots);
            let new_ring_raw = entry.scratch_stride.checked_mul(new_slots).ok_or(ENOMEM)?;
            let new_ring_bytes = (new_ring_raw + page - 1) & !(page - 1);
            let new_tpc_bytes = entry.tpc_stride.checked_mul(new_slots).ok_or(ENOMEM)?;
            if new_ring_bytes > entry.ring_mapped_bytes {
                vm.extend_render_region(entry.ring_va, entry.ring_mapped_bytes, new_ring_bytes)?;
                entry.ring_mapped_bytes = new_ring_bytes;
            }
            if new_tpc_bytes > entry.tpc_mapped_bytes {
                vm.extend_render_region(entry.tpc_va, entry.tpc_mapped_bytes, new_tpc_bytes)?;
                entry.tpc_mapped_bytes = new_tpc_bytes;
            }
            let first_new = entry.mapped_slots;
            entry.mapped_slots = new_slots;
            nslots = new_slots;
            chosen = Some(first_new);
        }
        let Some(slot) = chosen else {
            return Err(EAGAIN);
        };
        let slot_bit = 1u64 << slot;
        let tilemap_va = entry.ring_va + (slot * entry.scratch_stride) as u64;
        let tpc_slot_va = entry.tpc_va + (slot * entry.tpc_stride) as u64;
        if (entry.dirty_mask & slot_bit) != 0 {
            let meta_len = entry.scratch_stride.saturating_sub(entry.heap_offset);
            if meta_len > 0 {
                vm.zero_kernel_region(tilemap_va + entry.heap_offset as u64, meta_len)?;
            }
            let cmeta_zero = entry.cluster_meta_size + entry.cluster_layermeta_size;
            if cmeta_zero > 0 {
                vm.zero_kernel_region(tpc_slot_va + entry.cluster_meta_offset as u64, cmeta_zero)?;
            }
        }
        entry.in_use_mask |= slot_bit;
        entry.dirty_mask |= slot_bit;
        entry.sequence = ((slot + 1) % nslots) as u64;

        let base_meta_va = tilemap_va + (entry.heap_offset as u64);
        let (heapmeta_va, layermeta_va) = if geom.layers > 1 && layermeta_after != 0 {
            (base_meta_va, base_meta_va + layermeta_after)
        } else if geom.layers > 1 && layered_heap_off != 0 {
            (base_meta_va + layered_heap_off, base_meta_va)
        } else {
            (base_meta_va, base_meta_va)
        };

        let tilemap_c1_va = if entry.cluster_tilemaps_offset != 0 {
            tpc_slot_va + (entry.cluster_tilemaps_offset as u64)
        } else {
            0
        };
        let cluster_buf_va = if entry.cluster_meta_size != 0 {
            tpc_slot_va + (entry.cluster_meta_offset as u64)
        } else {
            0
        };
        let cluster_layermeta_va = if entry.cluster_layermeta_size != 0 {
            tpc_slot_va + (entry.cluster_layermeta_offset as u64)
        } else {
            0
        };
        let binding = ScratchBinding {
            ring_va: entry.ring_va,
            slot_idx: slot as u8,
            tilemap_va,
            tilemap_c1_va,
            heapmeta_va,
            layermeta_va,
            tpc_va: tpc_slot_va,
            tpc_size_reg: entry.tpc_size_reg,
            deflake_1_va: self.deflake_1_va,
            deflake_2_va: self.deflake_2_va,
            deflake_3_va: self.deflake_3_va,
            ta_status_va: self.ta_status_va,
            fr_status_va: self.fr_status_va,
            aux_fb_va: self.aux_fb_va,
            cluster_buf_va,
            cluster_layermeta_va,
        };
        // The slot just acquired keeps its own geometry out of the trim.
        self.reclaim_idle(vm);
        Ok(binding)
    }

    /// Release a previously acquired scratch slot back to its geometry ring.
    pub(crate) fn release(&mut self, ring_va: u64, slot_idx: u8) {
        if ring_va == 0 || usize::from(slot_idx) >= layout::RENDER_SCRATCH_SLOTS {
            return;
        }
        if let Some(entry) = self.entries.iter_mut().find(|e| e.ring_va == ring_va) {
            entry.in_use_mask &= !(1u64 << slot_idx);
        }
    }

    /// Evict least-recently-used idle geometries until the cached tilemap/TPC
    /// bytes fit [`MAX_CACHED_SCRATCH_BYTES`]. Runs after every acquire and when
    /// the VM drains to idle, so the working set stays warm across frames.
    pub(crate) fn reclaim_idle(&mut self, vm: &Vm<'_>) {
        let use_kernel_va = matches!(self.spec, ScratchSpec::PerScene { .. });
        let mut cached: usize = self
            .entries
            .iter()
            .map(|e| e.ring_mapped_bytes + e.tpc_mapped_bytes)
            .sum();
        while cached > MAX_CACHED_SCRATCH_BYTES {
            let Some((evict_idx, _)) = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.in_use_mask == 0)
                .min_by_key(|(_, e)| e.last_used)
            else {
                break;
            };
            let Ok(old) = self.entries.remove(evict_idx) else {
                break;
            };
            cached -= old.ring_mapped_bytes + old.tpc_mapped_bytes;
            let _ = vm.unmap_and_free_render_region(old.ring_va, old.ring_mapped_bytes);
            let _ = vm.unmap_and_free_render_region(old.tpc_va, old.tpc_mapped_bytes);
            free_scratch_va(vm, use_kernel_va, old.ring_va, old.ring_span);
            free_scratch_va(vm, use_kernel_va, old.tpc_va, old.tpc_span);
        }
    }
}
