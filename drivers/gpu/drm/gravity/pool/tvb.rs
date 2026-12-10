// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Per-VM Parameter Buffer / Tiled Vertex Buffer (TVB) pool parameterized by
//! [`crate::hw::TvbSpec`] across M1/M2 (`BufferManager`) and
//! Apple9/10 (`CompactParameterManager`: `G16G`, `G16S`/`G16C`, `G17P`, `G17G`).

use kernel::{
    device::{
        Bound,
        Device, //
    },
    prelude::*,
    time::{
        delay::fsleep,
        Delta,
        Instant,
        Monotonic, //
    }, //
};

use crate::{
    boot::{
        FirmwareSession,
        FwLifecycleHook, //
    },
    fw::{
        control::{
            TvbGrowthReply,
            TvbGrowthRequest, //
        },
        initdata::{
            TvbBlockControlHeader,
            TvbStatsHeader, //
        },
        microseq::{
            BufferInfoG13,
            BufferInfoG14X,
            BufferSceneG13,
            BufferSceneG14X, //
        },
        put_u32,
        put_u64,
        render::{
            ParameterBufferParams,
            ParameterDescriptor,
            ParameterManager,
            ParameterManagerGeometry,
            SceneRecord,
            TvbBlockControl,
            TVB_CONTEXT_BASE, //
        }, //
    },
    hw::{
        regs::uat,
        CompactTvbSpec,
        TvbGrowthMode,
        TvbSpec, //
    },
    mem::dsb_sy,
    mmu::{
        MmuSlots,
        Vm, //
    }, //
};

/// Maximum hardware PB slots usable concurrently on compact-aperture chips.
///
/// While `PB_TABLE` spans 16 KiB (`1024 × 16 B`), Apple9/10 firmware's internal
/// `PBState` table holds 128 entries (`0..128`); indexing past slot 127 panics
/// the primary ASC.
pub(crate) const MAX_ACTIVE_PB_SLOTS: u32 = 128;
/// Relative TVB block/page ID flag selecting the per-VM upper translation root (`ttb1`).
const TVB_UPPER_ROOT_ID_TAG: u32 = 1u32 << 24;
/// `G17G` firmware upper-root PB window (`16` bytes per PB slot at `0x015e_8000`).
const PB_WINDOW_VA: u64 = crate::fw::proto::layout::FW_VA_BASE + 0x015e_8000;
/// Timeout waiting for firmware to converge `ParameterManager` after `TvbGrowthReply`.
const TVB_GROWTH_TIMEOUT_MS: i64 = 5_000;

/// Persistent kernel-owned `TTBR1` physical backing pages for one upper-root
/// compact TVB region (`gpu_aux`, `gpu_scene_base`, `extra_control_regions`, or
/// a 512 KiB TVB block). Preserved intact across ASID eviction/reattachment so
/// live firmware `PBState[pb_slot]` never observes zeroed control state.
pub(crate) struct PersistentUpperRegion {
    pub(crate) va: u64,
    pub(crate) pages: KVVec<crate::mmu::KernelPage>,
    pub(crate) phys: KVVec<u64>,
}

impl PersistentUpperRegion {
    fn alloc(va: u64, size: usize) -> Result<Self> {
        let num_pages = size / uat::PAGE_SIZE;
        let mut pages: KVVec<crate::mmu::KernelPage> = KVVec::with_capacity(num_pages, GFP_KERNEL)?;
        let mut phys: KVVec<u64> = KVVec::with_capacity(num_pages, GFP_KERNEL)?;
        for _ in 0..num_pages {
            let pg = crate::mmu::KernelPage::alloc_zeroed()?;
            let pa = pg.phys();
            pages.push(pg, GFP_KERNEL)?;
            phys.push(pa, GFP_KERNEL)?;
        }
        Ok(Self { va, pages, phys })
    }

    #[inline]
    fn size_bytes(&self) -> usize {
        self.pages.len() * uat::PAGE_SIZE
    }
}

/// Retired compact-aperture firmware `PBState` metadata cached per `pb_slot` in
/// [`MmuSlots`].
///
/// Apple9/10 firmware binds `PBState[pb_slot]` to `manager_va` and asserts
/// `PBState must be unbind, before being rebound to different PB state` if a
/// slot is rebound to a newly allocated `ParameterManager`. Retaining only the
/// small (~560–624 KiB) firmware-VA metadata per active slot while allocating
/// and freeing all per-VM backing pages (`KernelPage`s) fresh on every VM
/// avoids both firmware assertions and unbounded memory growth.
pub(crate) struct CachedCompactTvb {
    pub(crate) pb_slot: u32,
    pub(crate) bound_asid: u16,
    pub(crate) blocks: u32,
    pub(crate) max_blocks: u32,
    pub(crate) manager_va: u64,
    pub(crate) page_list_va: u64,
    pub(crate) block_list_va: u64,
    pub(crate) block_control_va: u64,
    pub(crate) counter_va: u64,
    pub(crate) scenes_va: u64,
    pub(crate) empty_scene_va: u64,
    pub(crate) scene_list_va: u64,
    pub(crate) pool_a_va: u64,
    pub(crate) pool_a_slots_va: u64,
    pub(crate) ta_status_fw_va: u64,
    pub(crate) fr_status_fw_va: u64,
    pub(crate) extra_status_fw_vas: KVec<u64>,
    pub(crate) upper_regions: KVec<PersistentUpperRegion>,
    pub(crate) fw_allocs: KVec<(u64, usize)>,
    pub(crate) block_ids: KVec<u32>,
    pub(crate) initialized: bool,
    pub(crate) submissions: u32,
    pub(crate) first_grow_maint_sent: bool,
    pub(crate) next_ordinal: u32,
}

impl CachedCompactTvb {
    /// Flush ASC's private D-cache (on `G16G`) and reclaim all cached firmware
    /// DMA pages and `fw_arena` VAs.
    pub(crate) fn release_fw(
        &self,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        sgx_io: Option<&crate::driver::SgxIoMem<'_>>,
    ) {
        release_fw_allocs(slots, fw, sgx_io, &self.fw_allocs, true);
    }

    /// Unmap and reclaim all cached firmware DMA pages and `fw_arena` VAs
    /// after the caller has already performed a batched ASC cache flush.
    pub(crate) fn release_fw_after_flush(&self, slots: &MmuSlots, fw: &mut FirmwareSession) {
        release_fw_allocs(slots, fw, None, &self.fw_allocs, false);
    }
}

fn release_fw_allocs(
    slots: &MmuSlots,
    fw: &mut FirmwareSession,
    sgx_io: Option<&crate::driver::SgxIoMem<'_>>,
    fw_allocs: &[(u64, usize)],
    flush_asc: bool,
) {
    if fw_allocs.is_empty() {
        return;
    }
    if flush_asc
        && fw.chip().abi == crate::hw::ChipAbi::G16G
        && fw.flush_fw_cache_with_sgx(sgx_io).is_err()
    {
        // Do not unmap or return `PTE_FW_PRIVATE_RW` pages to the allocator
        // while ASC may still hold dirty cache lines for them; `FirmwareSession::drop`
        // reclaims all `FirmwareMemory` after RTKit stops.
        return;
    }
    let mut batch = crate::boot::FwUnmapBatch::new();
    for &(va, sz) in fw_allocs {
        fw.unmap_fw_deferred(va, sz, &mut batch);
        let _ = slots.free_fw_va(va, sz as u64);
    }
    fw.finish_fw_unmap_batch(&mut batch);
}

/// Per-VM Parameter Buffer / TVB state.
pub(crate) struct TvbPool {
    spec: TvbSpec,
    pub(crate) pb_slot: u32,
    pub(crate) bound_asid: u16,
    pub(crate) owns_pb_slot: bool,
    pub(crate) blocks: u32,
    pub(crate) max_blocks: u32,
    pub(crate) manager_va: u64,
    pub(crate) page_list_va: u64,
    pub(crate) block_list_va: u64,
    pub(crate) block_control_va: u64,
    pub(crate) counter_va: u64,
    pub(crate) scenes_va: u64,
    pub(crate) empty_scene_va: u64,
    pub(crate) scene_list_va: u64,
    pub(crate) pool_a_va: u64,
    pub(crate) pool_a_slots_va: u64,
    pub(crate) ta_status_fw_va: u64,
    pub(crate) fr_status_fw_va: u64,
    extra_status_fw_vas: KVec<u64>,
    upper_regions: KVec<PersistentUpperRegion>,
    /// Firmware `(va, size)` ranges owned by this pool, reclaimed or cached on VM drop.
    fw_allocs: KVec<(u64, usize)>,
    /// Raw compact TVB block IDs currently registered in `block_list_va`.
    block_ids: KVec<u32>,
    pub(crate) initialized: bool,
    /// `true` while an `InitBM` command for this VM's TVB pool is in flight on
    /// firmware so sibling queues on the same VM defer `RunVertex` until `InitBM`
    /// retires.
    pub(crate) init_in_flight: bool,
    pub(crate) submissions: u32,
    first_grow_maint_sent: bool,
    next_ordinal: u32,
    /// In-use bitmask covering up to 128 compact TVB scene slots (`0..80`).
    scene_in_use: [u64; 2],
    /// In-use bitmask covering up to 64 Pool-A EventControl slots (`0..36`).
    pool_a_in_use: u64,
    pool_a_cursor: usize,
}

impl TvbPool {
    /// Allocate a PB slot, firmware PB structures (or reattach a cached
    /// firmware-bound `PBState`), aliased VM page-list/scene-list, and fresh
    /// per-VM TVB backing blocks driven entirely by `fw.chip().tvb`.
    pub(crate) fn create(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        asid: u16,
        fw: &mut FirmwareSession,
    ) -> Result<Self> {
        let spec = fw.chip().tvb;
        match spec {
            TvbSpec::BufferManager {
                max_slots,
                block_size,
                init_blocks,
                ..
            } => {
                let pb_slot = slots.pb_slots().lock().alloc_below(max_slots)?;
                let res = Self::create_buffer_manager(
                    dev,
                    slots,
                    vm,
                    fw,
                    spec,
                    pb_slot,
                    asid,
                    block_size,
                    init_blocks,
                );
                if res.is_err() {
                    let _ = slots.pb_slots().lock().free(pb_slot);
                }
                res
            }
            TvbSpec::Compact(compact) => {
                if fw
                    .chip()
                    .scheduled_profile()
                    .is_some_and(|p| p.grid_alloc.pb_slot_per_render_pair)
                {
                    let max_slots = if compact.max_pb_slots > 0 {
                        compact.max_pb_slots
                    } else {
                        MAX_ACTIVE_PB_SLOTS
                    };
                    let pb_slot = vm.render_pb_slot_or_alloc(
                        asid,
                        fw.chip().uat.reserved_boot_asids,
                        max_slots,
                    )?;
                    if let Some(cached) = slots.take_cached_tvb(pb_slot) {
                        if cached.bound_asid == asid {
                            match Self::reattach_compact(vm, fw, spec, &compact, cached) {
                                Ok(mut pool) => {
                                    pool.owns_pb_slot = false;
                                    return Ok(pool);
                                }
                                Err((cached, err)) => {
                                    if let Some(evicted) = slots.put_cached_tvb(cached) {
                                        evicted.release_fw(slots, fw, Some(vm.sgx()));
                                    }
                                    return Err(err);
                                }
                            }
                        } else {
                            if let Some(evicted) = slots.put_cached_tvb(cached) {
                                evicted.release_fw(slots, fw, Some(vm.sgx()));
                            }
                            return Err(EBUSY);
                        }
                    }
                    let mut pool = Self::create_compact(
                        dev, slots, vm, fw, spec, &compact, pb_slot, asid,
                    )?;
                    pool.owns_pb_slot = false;
                    return Ok(pool);
                }
                // Firmware binds `PBState[pb_slot]` to `(asid, manager_va)`, so
                // pair each hardware user ASID `1..=63` 1:1 with `pb_slot = asid`.
                let primary_slot = u32::from(asid);
                if primary_slot > 0
                    && primary_slot < MAX_ACTIVE_PB_SLOTS
                    && slots.pb_slots().lock().alloc_exact(primary_slot).is_ok()
                {
                    if let Some(cached) = slots.take_cached_tvb(primary_slot) {
                        if cached.bound_asid == asid {
                            match Self::reattach_compact(vm, fw, spec, &compact, cached) {
                                Ok(pool) => return Ok(pool),
                                Err((cached, err)) => {
                                    if let Some(evicted) = slots.put_cached_tvb(cached) {
                                        evicted.release_fw(slots, fw, Some(vm.sgx()));
                                    }
                                    let _ = slots.pb_slots().lock().free(primary_slot);
                                    if err != ENOSPC && err != EBUSY {
                                        return Err(err);
                                    }
                                }
                            }
                        } else {
                            if let Some(evicted) = slots.put_cached_tvb(cached) {
                                evicted.release_fw(slots, fw, Some(vm.sgx()));
                            }
                            let _ = slots.pb_slots().lock().free(primary_slot);
                        }
                    } else {
                        let res = Self::create_compact(
                            dev,
                            slots,
                            vm,
                            fw,
                            spec,
                            &compact,
                            primary_slot,
                            asid,
                        );
                        if res.is_err() {
                            let _ = slots.pb_slots().lock().free(primary_slot);
                        }
                        return res;
                    }
                }

                // Overflow path (e.g. >63 live VMs or a grown primary slot whose
                // dynamic VA range cannot fit in this VM): search slots 64..128,
                // reusing only entries bound to the same `asid` or brand-new slots.
                let mut min_slot = 64u32;
                loop {
                    let pb_slot = slots
                        .pb_slots()
                        .lock()
                        .alloc_below_from(min_slot, MAX_ACTIVE_PB_SLOTS)?;
                    if let Some(cached) = slots.take_cached_tvb(pb_slot) {
                        if cached.bound_asid != asid {
                            if let Some(evicted) = slots.put_cached_tvb(cached) {
                                evicted.release_fw(slots, fw, Some(vm.sgx()));
                            }
                            let _ = slots.pb_slots().lock().free(pb_slot);
                            if pb_slot + 1 < MAX_ACTIVE_PB_SLOTS {
                                min_slot = pb_slot + 1;
                                continue;
                            }
                            return Err(ENOSPC);
                        }
                        match Self::reattach_compact(vm, fw, spec, &compact, cached) {
                            Ok(pool) => return Ok(pool),
                            Err((cached, err)) => {
                                if let Some(evicted) = slots.put_cached_tvb(cached) {
                                    evicted.release_fw(slots, fw, Some(vm.sgx()));
                                }
                                let _ = slots.pb_slots().lock().free(pb_slot);
                                if (err == ENOSPC || err == EBUSY)
                                    && pb_slot + 1 < MAX_ACTIVE_PB_SLOTS
                                {
                                    min_slot = pb_slot + 1;
                                    continue;
                                }
                                return Err(err);
                            }
                        }
                    }
                    let res =
                        Self::create_compact(dev, slots, vm, fw, spec, &compact, pb_slot, asid);
                    if res.is_err() {
                        let _ = slots.pb_slots().lock().free(pb_slot);
                    }
                    return res;
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn create_buffer_manager(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        fw: &mut FirmwareSession,
        spec: TvbSpec,
        pb_slot: u32,
        asid: u16,
        block_size: u64,
        init_blocks: u32,
    ) -> Result<Self> {
        let page = uat::PAGE_SIZE;
        let has_control_word = matches!(
            fw.chip().scratch,
            crate::hw::ScratchSpec::PerScene {
                has_control_word: true,
                ..
            }
        );
        const PAGES_PER_BLOCK: u32 = 4;
        const MAX_BLOCKS: u32 = 4096;
        const MAX_BLOCKS_NOMEMLESS: u32 = MAX_BLOCKS / 3;
        let max_pages = MAX_BLOCKS * PAGES_PER_BLOCK;
        let max_pages_nomemless = MAX_BLOCKS_NOMEMLESS * PAGES_PER_BLOCK;
        let page_list_bytes = (((max_pages as usize) * 4) + page - 1) & !(page - 1);
        let block_list_bytes = (((MAX_BLOCKS as usize) * 8) + page - 1) & !(page - 1);

        let manager_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let block_control_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let counter_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let stats_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let kernel_buf_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let scenes_va = slots.alloc_fw_va(4 * (page as u64), page as u64)?;

        let mut fw_allocs = KVec::new();
        for (va, sz, flags) in [
            (manager_va, page, uat::PTE_FW_PRIVATE_RW),
            (block_control_va, page, uat::PTE_FW_SHARED_RW),
            (counter_va, page, uat::PTE_FW_SHARED_RW),
            (stats_va, page, uat::PTE_FW_SHARED_RW),
            (kernel_buf_va, page, uat::PTE_FW_SHARED_RW),
            (scenes_va, 4 * page, uat::PTE_FW_SHARED_RW),
        ] {
            fw.alloc_and_map_fw(dev, va, sz, flags)?;
            fw_allocs.push((va, sz), GFP_KERNEL)?;
        }

        // Allocate `page_list`, `block_list`, and per-scene `user_buffer` (+ `control_word` on G14X)
        // in the VM's kernel VA space.
        let page_list_va = vm.alloc_kernel_va(page_list_bytes as u64, page as u64)?;
        vm.alloc_and_map_kernel_region(dev, page_list_va, page_list_bytes, None)?;
        let block_list_va = vm.alloc_kernel_va(block_list_bytes as u64, page as u64)?;
        vm.alloc_and_map_kernel_region(dev, block_list_va, block_list_bytes, None)?;

        let user_buf_va = vm.alloc_kernel_va(page as u64, page as u64)?;
        vm.alloc_and_map_kernel_region(dev, user_buf_va, page, None)?;
        let ctrl_word_va = if has_control_word {
            let va = vm.alloc_kernel_va(page as u64, page as u64)?;
            vm.alloc_and_map_kernel_region(dev, va, page, None)?;
            va
        } else {
            0
        };

        // Allocate initial 128 KiB TVB blocks in VM kernel VA space and seed `block_list` + `page_list`.
        let mut blist_init = KVVec::new();
        blist_init.extend_with((init_blocks as usize) * 8, 0u8, GFP_KERNEL)?;
        let mut plist_init = KVVec::new();
        plist_init.extend_with((init_blocks * PAGES_PER_BLOCK) as usize * 4, 0u8, GFP_KERNEL)?;
        for i in 0..init_blocks {
            let block_va = vm.alloc_kernel_va(block_size, 0x8000)?;
            vm.alloc_and_map_kernel_region(dev, block_va, block_size as usize, None)?;
            let page_num = (block_va >> 15) as u32;
            put_u32(&mut blist_init, (i as usize) * 8, page_num);
            for pg in 0..PAGES_PER_BLOCK {
                let idx = (i * PAGES_PER_BLOCK + pg) as usize;
                put_u32(&mut plist_init, idx * 4, page_num + pg);
            }
        }
        vm.write_kernel_bytes(block_list_va, &blist_init)?;
        vm.write_kernel_bytes(page_list_va, &plist_init)?;

        // Seed BlockControl (`total`, `wptr`), Counter, and Stats (`reset = 1`).
        let ctrl: &mut TvbBlockControlHeader = fw.fw_mut(block_control_va)?;
        ctrl.total = init_blocks.into();
        ctrl.wptr = init_blocks.into();
        ctrl.reserved = 0u32.into();
        fw.write_fw_u32(counter_va, 1)?;
        fw.fw_mut::<TvbStatsHeader>(stats_va)?.reset = 1u32.into();

        // Encode `BufferInfo` into `manager_va` and 80 `BufferScene` slots (stride `0x80`).
        let mut scene_rec = [0u8; 0x80];
        if has_control_word {
            let info = BufferInfoG14X::new(
                page_list_va,
                block_list_va,
                block_control_va,
                counter_va,
                block_size as u32,
                init_blocks,
                init_blocks * PAGES_PER_BLOCK,
                MAX_BLOCKS,
                max_pages,
                max_pages_nomemless,
            );
            fw.write_fw_bytes(manager_va, info.as_bytes())?;
            let scene = BufferSceneG14X::new(ctrl_word_va, user_buf_va, stats_va);
            scene_rec[..scene.as_bytes().len()].copy_from_slice(scene.as_bytes());
        } else {
            let info = BufferInfoG13::new(
                page_list_va,
                block_list_va,
                block_control_va,
                counter_va,
                block_size as u32,
                init_blocks,
                init_blocks * PAGES_PER_BLOCK,
                MAX_BLOCKS,
                max_pages,
                max_pages_nomemless,
            );
            fw.write_fw_bytes(manager_va, info.as_bytes())?;
            let scene = BufferSceneG13::new(user_buf_va, stats_va);
            scene_rec[..scene.as_bytes().len()].copy_from_slice(scene.as_bytes());
        }
        for slot in 0..80u64 {
            fw.write_fw_bytes(scenes_va + slot * 0x80, &scene_rec)?;
        }
        dsb_sy();

        Ok(Self {
            spec,
            pb_slot,
            bound_asid: asid,
            owns_pb_slot: true,
            blocks: init_blocks,
            max_blocks: MAX_BLOCKS,
            manager_va,
            page_list_va: 0,
            block_list_va,
            block_control_va,
            counter_va,
            scenes_va,
            empty_scene_va: kernel_buf_va,
            scene_list_va: 0,
            pool_a_va: 0,
            pool_a_slots_va: 0,
            ta_status_fw_va: 0,
            fr_status_fw_va: 0,
            extra_status_fw_vas: KVec::new(),
            upper_regions: KVec::new(),
            fw_allocs,
            block_ids: KVec::new(),
            initialized: false,
            init_in_flight: false,
            submissions: 0,
            first_grow_maint_sent: false,
            next_ordinal: 0,
            scene_in_use: [0; 2],
            pool_a_in_use: 0,
            pool_a_cursor: 0,
        })
    }

    /// Reattach a previously retired firmware-bound `PBState` to a fresh VM.
    ///
    /// Firmware-owned `ParameterManager`, `page_list`, `block_list`,
    /// `block_control`, `counter`, `scenes`, `scene_list`, and `PB_TABLE[pb_slot]`
    /// are preserved verbatim while every per-VM backing page (`gpu_aux`,
    /// `gpu_scene_base`, and all TVB blocks) is allocated fresh and zeroed.
    fn reattach_compact(
        vm: &Vm<'_>,
        fw: &FirmwareSession,
        spec: TvbSpec,
        c: &CompactTvbSpec,
        cached: CachedCompactTvb,
    ) -> core::result::Result<Self, (CachedCompactTvb, Error)> {
        let page = uat::PAGE_SIZE;

        // Reserve any dynamically grown block VAs first so a VM whose layout
        // cannot host this slot's grown blocks cleanly falls back to another slot.
        // Note: chips with `init_blocks < fixed_cap` (G16G: 11, G17G: 3) allocate
        // grown blocks from `alloc_compact_va()` starting at `idx = init_blocks`,
        // so test the block VA directly rather than `idx >= fixed_cap`.
        let mut reserved_dyn: KVec<u64> = KVec::new();
        for &block_id in cached.block_ids.iter() {
            let block_va = TVB_CONTEXT_BASE + u64::from(block_id) * c.page_size;
            if block_va >= crate::mmu::COMPACT_DYNAMIC_BASE {
                if let Err(e) = vm.alloc_compact_va_fixed(block_va, c.block_stride) {
                    for &va in reserved_dyn.iter() {
                        vm.free_compact_va(va, c.block_stride);
                    }
                    return Err((cached, e));
                }
                if let Err(e) = reserved_dyn.push(block_va, GFP_KERNEL) {
                    vm.free_compact_va(block_va, c.block_stride);
                    for &va in reserved_dyn.iter() {
                        vm.free_compact_va(va, c.block_stride);
                    }
                    return Err((cached, e.into()));
                }
            }
        }

        let map_res: Result = (|| {
            alias_fw_pages_to_vm(
                fw,
                vm,
                cached.page_list_va,
                c.gpu_page_list_va,
                c.page_list_size,
                true,
            )?;
            alias_fw_pages_to_vm(fw, vm, cached.scene_list_va, c.gpu_scene_slots_va, page, true)?;
            if c.pool_a_entries > 0 {
                alias_fw_pages_to_vm(fw, vm, cached.ta_status_fw_va, c.ta_status_low_va, page, true)?;
                alias_fw_pages_to_vm(fw, vm, cached.fr_status_fw_va, c.fr_status_low_va, page, true)?;
                if c.status_in_primary_root {
                    for (fw_va, vm_va) in [
                        (cached.ta_status_fw_va, c.ta_status_low_va),
                        (cached.fr_status_fw_va, c.fr_status_low_va),
                    ] {
                        vm.map_existing_kernel_pages(vm_va, &[fw.translate_fw(fw_va)?], true)?;
                    }
                }
                for (idx, &va) in c.extra_status_low_vas.iter().enumerate() {
                    if let Some(&st_fw) = cached.extra_status_fw_vas.get(idx) {
                        let pa = fw.translate_fw(st_fw)?;
                        vm.map_existing_render_pages(va, &[pa], true)?;
                        if c.status_in_primary_root {
                            vm.map_existing_kernel_pages(va, &[pa], true)?;
                        }
                    } else {
                        vm.alloc_and_map_render_region(va, page, None)?;
                    }
                }
            }

            if c.uses_upper_root && !cached.upper_regions.is_empty() {
                for reg in cached.upper_regions.iter() {
                    vm.map_existing_render_pages(reg.va, &reg.phys, true)?;
                }
            } else {
                vm.alloc_and_map_render_region(c.gpu_aux_va, c.gpu_aux_size, None)?;
                vm.alloc_and_map_render_region(c.gpu_scene_base_va, c.gpu_scene_base_size, None)?;
                for &(va, sz) in c.extra_control_regions {
                    vm.alloc_and_map_render_region(va, sz, None)?;
                }

                for &block_id in cached.block_ids.iter() {
                    let block_va = TVB_CONTEXT_BASE + u64::from(block_id) * c.page_size;
                    vm.alloc_and_map_render_region(block_va, c.block_size as usize, None)?;
                }
            }
            dsb_sy();
            Ok(())
        })();

        if let Err(e) = map_res {
            vm.unmap_existing_render_pages(c.gpu_page_list_va, c.page_list_size);
            vm.unmap_existing_render_pages(c.gpu_scene_slots_va, page);
            if c.pool_a_entries > 0 {
                vm.unmap_existing_render_pages(c.ta_status_low_va, page);
                vm.unmap_existing_render_pages(c.fr_status_low_va, page);
                if c.status_in_primary_root {
                    vm.unmap_existing_kernel_pages(c.ta_status_low_va, page);
                    vm.unmap_existing_kernel_pages(c.fr_status_low_va, page);
                }
                for (idx, &va) in c.extra_status_low_vas.iter().enumerate() {
                    if cached.extra_status_fw_vas.get(idx).is_some() {
                        vm.unmap_existing_render_pages(va, page);
                        if c.status_in_primary_root {
                            vm.unmap_existing_kernel_pages(va, page);
                        }
                    } else {
                        let _ = vm.unmap_and_free_render_region(va, page);
                    }
                }
            }
            if c.uses_upper_root && !cached.upper_regions.is_empty() {
                for reg in cached.upper_regions.iter() {
                    vm.unmap_existing_render_pages(reg.va, reg.size_bytes());
                }
            } else {
                let _ = vm.unmap_and_free_render_region(c.gpu_aux_va, c.gpu_aux_size);
                let _ = vm.unmap_and_free_render_region(c.gpu_scene_base_va, c.gpu_scene_base_size);
                for &(va, sz) in c.extra_control_regions {
                    let _ = vm.unmap_and_free_render_region(va, sz);
                }
                for &block_id in cached.block_ids.iter() {
                    let block_va = TVB_CONTEXT_BASE + u64::from(block_id) * c.page_size;
                    let _ = vm.unmap_and_free_render_region(block_va, c.block_size as usize);
                }
            }
            for &va in reserved_dyn.iter() {
                vm.free_compact_va(va, c.block_stride);
            }
            return Err((cached, e));
        }

        Ok(Self {
            spec,
            pb_slot: cached.pb_slot,
            bound_asid: cached.bound_asid,
            owns_pb_slot: true,
            blocks: cached.blocks,
            max_blocks: cached.max_blocks,
            manager_va: cached.manager_va,
            page_list_va: cached.page_list_va,
            block_list_va: cached.block_list_va,
            block_control_va: cached.block_control_va,
            counter_va: cached.counter_va,
            scenes_va: cached.scenes_va,
            empty_scene_va: cached.empty_scene_va,
            scene_list_va: cached.scene_list_va,
            pool_a_va: cached.pool_a_va,
            pool_a_slots_va: cached.pool_a_slots_va,
            ta_status_fw_va: cached.ta_status_fw_va,
            fr_status_fw_va: cached.fr_status_fw_va,
            extra_status_fw_vas: cached.extra_status_fw_vas,
            upper_regions: cached.upper_regions,
            fw_allocs: cached.fw_allocs,
            block_ids: cached.block_ids,
            initialized: cached.initialized,
            init_in_flight: false,
            submissions: cached.submissions,
            first_grow_maint_sent: cached.first_grow_maint_sent,
            next_ordinal: cached.next_ordinal,
            scene_in_use: [0; 2],
            pool_a_in_use: 0,
            pool_a_cursor: 0,
        })
    }

    #[expect(clippy::too_many_arguments)]
    fn create_compact(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        fw: &mut FirmwareSession,
        spec: TvbSpec,
        c: &CompactTvbSpec,
        pb_slot: u32,
        asid: u16,
    ) -> Result<Self> {
        let mut fw_allocs = KVec::new();
        let res = Self::create_compact_inner(
            dev,
            slots,
            vm,
            fw,
            spec,
            c,
            pb_slot,
            asid,
            &mut fw_allocs,
        );
        if res.is_err() {
            // Never handed to ASC firmware; no ASC cache flush required.
            release_fw_allocs(slots, fw, None, &fw_allocs, false);
        }
        res
    }

    #[expect(clippy::too_many_arguments)]
    fn create_compact_inner(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        fw: &mut FirmwareSession,
        spec: TvbSpec,
        c: &CompactTvbSpec,
        pb_slot: u32,
        asid: u16,
        fw_allocs: &mut KVec<(u64, usize)>,
    ) -> Result<Self> {
        let page = uat::PAGE_SIZE;
        let init_blocks = c.init_blocks;

        let asc_priv_flags = if fw.chip().abi == crate::hw::ChipAbi::G16G {
            uat::PTE_FW_PRIVATE_RW
        } else {
            uat::PTE_FW_SHARED_RW
        };
        let alloc_fw_region = |fw: &mut FirmwareSession,
                               fw_allocs: &mut KVec<(u64, usize)>,
                               sz: usize,
                               flags: u64|
         -> Result<u64> {
            let va = slots.alloc_fw_va(sz as u64, page as u64)?;
            if let Err(e) = fw.alloc_and_map_fw(dev, va, sz, flags) {
                let _ = slots.free_fw_va(va, sz as u64);
                return Err(e);
            }
            if let Err(e) = fw_allocs.push((va, sz), GFP_KERNEL) {
                fw.unmap_and_free_fw(va, sz);
                let _ = slots.free_fw_va(va, sz as u64);
                return Err(e.into());
            }
            Ok(va)
        };

        // On G16G (`wait_manager_convergence == false`, microsequence render),
        // `manager_va` and `scenes_va` are written once here and mutated solely
        // by ASC firmware across TA/FR ops (`CachedCompactTvb::release_fw`
        // flushes the ASC data cache before unmapping). Keep `page_list_va` /
        // `scene_list_va` (written by GPU unit `0xe0`) and `block_list_va` /
        // `block_control_va` / `counter_va` (updated by host) uncached.
        let manager_va = alloc_fw_region(fw, fw_allocs, page, asc_priv_flags)?;
        let page_list_va = alloc_fw_region(fw, fw_allocs, c.page_list_size, uat::PTE_FW_SHARED_RW)?;
        let block_list_va =
            alloc_fw_region(fw, fw_allocs, c.block_list_size, uat::PTE_FW_SHARED_RW)?;
        let block_control_va = alloc_fw_region(fw, fw_allocs, page, uat::PTE_FW_SHARED_RW)?;
        let counter_va = alloc_fw_region(fw, fw_allocs, page, uat::PTE_FW_SHARED_RW)?;
        let scenes_va = alloc_fw_region(fw, fw_allocs, page, asc_priv_flags)?;
        let empty_scene_va = scenes_va + 0x2800;
        let scene_list_va = alloc_fw_region(fw, fw_allocs, page, uat::PTE_FW_SHARED_RW)?;

        // Hardware TVB Parameter Manager (UAT unit 0xe0) writes `gpu_page_list_va`
        // through the VM UAT context during tiling/fragment execution, so it must
        // remain writable in the VM render aperture.
        alias_fw_pages_to_vm(
            fw,
            vm,
            page_list_va,
            c.gpu_page_list_va,
            c.page_list_size,
            true,
        )?;
        alias_fw_pages_to_vm(fw, vm, scene_list_va, c.gpu_scene_slots_va, page, true)?;

        let mut upper_regions: KVec<PersistentUpperRegion> = KVec::new();
        if c.uses_upper_root {
            for &(va, sz) in &[
                (c.gpu_aux_va, c.gpu_aux_size),
                (c.gpu_scene_base_va, c.gpu_scene_base_size),
            ] {
                let reg = PersistentUpperRegion::alloc(va, sz)?;
                vm.map_existing_render_pages(reg.va, &reg.phys, true)?;
                upper_regions.push(reg, GFP_KERNEL)?;
            }
            for &(va, sz) in c.extra_control_regions {
                let reg = PersistentUpperRegion::alloc(va, sz)?;
                vm.map_existing_render_pages(reg.va, &reg.phys, true)?;
                upper_regions.push(reg, GFP_KERNEL)?;
            }
        } else {
            vm.alloc_and_map_render_region(c.gpu_aux_va, c.gpu_aux_size, None)?;
            vm.alloc_and_map_render_region(c.gpu_scene_base_va, c.gpu_scene_base_size, None)?;
            for &(va, sz) in c.extra_control_regions {
                vm.alloc_and_map_render_region(va, sz, None)?;
            }
        }

        let mut page_list_buf = KVVec::new();
        page_list_buf.extend_with((init_blocks * c.pages_per_block * 4) as usize, 0, GFP_KERNEL)?;
        let mut block_list_buf = KVVec::new();
        block_list_buf.extend_with((init_blocks * 8) as usize, 0, GFP_KERNEL)?;
        let mut block_ids = KVec::with_capacity(init_blocks as usize, GFP_KERNEL)?;
        let id_root_tag = if c.uses_upper_root {
            TVB_UPPER_ROOT_ID_TAG
        } else {
            0
        };

        let fixed_cap: u32 = if c.block_id_skip_6 { 32 } else { 23 };
        for i in 0..init_blocks {
            let (block_va, block_id) = if i < fixed_cap {
                let bid = if c.block_id_skip_6 && i >= 6 {
                    0x3c + (i - 6) * (c.pages_per_block + 1)
                } else {
                    c.initial_block_id + i * (c.pages_per_block + 1)
                };
                (TVB_CONTEXT_BASE + u64::from(bid) * c.page_size, bid)
            } else {
                let va = vm.alloc_compact_tvb_va(c.block_stride, c.page_size)?;
                let bid = ((va - TVB_CONTEXT_BASE) / c.page_size) as u32;
                (va, bid)
            };
            if c.uses_upper_root {
                let reg = PersistentUpperRegion::alloc(block_va, c.block_size as usize)?;
                vm.map_existing_render_pages(reg.va, &reg.phys, true)?;
                upper_regions.push(reg, GFP_KERNEL)?;
            } else {
                vm.alloc_and_map_render_region(block_va, c.block_size as usize, None)?;
            }
            block_ids.push(block_id, GFP_KERNEL)?;
            let wire_id = block_id | id_root_tag;
            put_u64(&mut block_list_buf, (i as usize) * 8, u64::from(wire_id));
            for pg in 0..c.pages_per_block {
                let idx = (i * c.pages_per_block + pg) as usize;
                put_u32(&mut page_list_buf, idx * 4, wire_id + pg);
            }
        }
        fw.write_fw_bytes(page_list_va, &page_list_buf)?;
        fw.write_fw_bytes(block_list_va, &block_list_buf)?;

        *fw.fw_mut(block_control_va)? = TvbBlockControl::new(init_blocks);
        fw.write_fw_u32(counter_va, 1)?;

        let mut scenes_buf = KVVec::new();
        scenes_buf.extend_with(page, 0, GFP_KERNEL)?;
        let upper_slot_bit = if c.uses_upper_root {
            uat::G17G_UPPER_ROOT_BIT
        } else {
            0
        };
        let upper_rel_bit = if c.uses_upper_root {
            uat::G17G_REL_UPPER_ROOT_BIT
        } else {
            0
        };
        if c.scene_slot0_separate {
            let slot0 = SceneRecord::new(
                upper_slot_bit | c.gpu_scene_slots_va,
                scene_list_va,
                upper_rel_bit | c.cycle_base,
                block_control_va + 0x40,
            );
            scenes_buf[..SceneRecord::SIZE].copy_from_slice(slot0.as_bytes());
            for i in 0..c.scene_table_slots {
                let phase = i % 36;
                let compact_scene = if phase == 35 {
                    c.cycle_base
                } else {
                    c.cycle_base + c.cycle_stride + (phase as u64) * c.cycle_stride
                };
                let rec = SceneRecord::new(
                    upper_slot_bit
                        | (c.gpu_scene_slots_va + ((i as u64) + 1) * c.scene_slot_stride),
                    scene_list_va + ((i as u64) + 1) * c.scene_slot_stride,
                    upper_rel_bit | compact_scene,
                    block_control_va + 0x40,
                );
                let off = (i + 1) * SceneRecord::SIZE;
                scenes_buf[off..off + SceneRecord::SIZE].copy_from_slice(rec.as_bytes());
            }
        } else {
            let is_g16g = fw.chip().abi == crate::hw::ChipAbi::G16G;
            for i in 0..=c.scene_table_slots.min(79) {
                let compact_scene = if is_g16g {
                    c.cycle_base + (i as u64) * c.cycle_stride
                } else {
                    c.cycle_base + ((i % 36) as u64) * c.cycle_stride
                };
                let mut rec = SceneRecord::new(
                    upper_slot_bit | (c.gpu_scene_slots_va + (i as u64) * c.scene_slot_stride),
                    scene_list_va + (i as u64) * c.scene_slot_stride,
                    upper_rel_bit | compact_scene,
                    block_control_va + 0x40,
                );
                if is_g16g {
                    rec.active = 1u32.into();
                }
                let off = i * SceneRecord::SIZE;
                scenes_buf[off..off + SceneRecord::SIZE].copy_from_slice(rec.as_bytes());
            }
        }
        if c.scene_record1_word != 0 {
            put_u64(&mut scenes_buf, SceneRecord::SIZE + 0x48, c.scene_record1_word);
        }
        fw.write_fw_bytes(scenes_va, &scenes_buf)?;

        let mut mgr_buf = KVVec::new();
        mgr_buf.extend_with(ParameterManager::SIZE, 0, GFP_KERNEL)?;
        let geom = ParameterManagerGeometry::from_spec(c);
        ParameterManager::encode_with_geometry(
            &mut mgr_buf,
            &ParameterBufferParams {
                slot: pb_slot,
                blocks: init_blocks,
                page_list_va,
                block_list_va,
                block_control_va,
                counter_va,
            },
            &geom,
        )
        .map_err(|_| EINVAL)?;
        if c.uses_upper_root {
            let gpu_aux_off = (c.gpu_aux_va - TVB_CONTEXT_BASE) | uat::G17G_REL_UPPER_ROOT_BIT;
            ParameterManager::set_upper_root_va(
                &mut mgr_buf,
                uat::G17G_UPPER_ROOT_BIT | c.gpu_page_list_va,
                gpu_aux_off,
            )
            .map_err(|_| EINVAL)?;
        }
        fw.write_fw_bytes(manager_va, &mgr_buf)?;

        if c.uses_upper_root {
            // Upper-root (ttb1) page lists register in the firmware's upper-root PB
            // window, one 16-byte entry per PB slot at 0x015e_8000.
            let entry = PB_WINDOW_VA + u64::from(pb_slot) * 16;
            let window = (1u64 << 63)
                | (u64::from(init_blocks * c.pages_per_block) << 32)
                | ((c.gpu_page_list_va - TVB_CONTEXT_BASE) >> 4);
            fw.write_fw_u64(entry, window)?;
            fw.write_fw_u64(entry + 8, 0)?;
        } else {
            let pb_desc = ParameterDescriptor::new_with_upper(
                c.gpu_page_list_va,
                init_blocks * c.pages_per_block,
                false,
            )
            .map_err(|_| EINVAL)?;
            fw.write_pb_table_entry(pb_slot, &pb_desc)?;
        }

        let mut extra_status_fw_vas = KVec::new();
        let (pool_a_va, pool_a_slots_va, ta_status_fw_va, fr_status_fw_va) =
            if c.pool_a_entries > 0 {
                let pa_va = alloc_fw_region(fw, fw_allocs, page, uat::PTE_FW_SHARED_RW)?;
                let pa_slots_va = alloc_fw_region(fw, fw_allocs, page, uat::PTE_FW_SHARED_RW)?;
                let ta_st_va = alloc_fw_region(fw, fw_allocs, page, uat::PTE_FW_SHARED_RW)?;
                let fr_st_va = alloc_fw_region(fw, fw_allocs, page, uat::PTE_FW_SHARED_RW)?;

                use crate::fw::{render::PoolADirectoryEntry, WireStruct};
                let mut pa_buf = KVVec::new();
                pa_buf.extend_with(page, 0, GFP_KERNEL)?;
                let e0 = PoolADirectoryEntry::new(pa_slots_va);
                pa_buf[..PoolADirectoryEntry::WIRE_SIZE].copy_from_slice(e0.wire_as_bytes());
                for i in 0..c.pool_a_entries {
                    let e = PoolADirectoryEntry::new(pa_slots_va + 4 + (i as u64) * 4);
                    let off = (i + 1) * PoolADirectoryEntry::WIRE_SIZE;
                    pa_buf[off..off + PoolADirectoryEntry::WIRE_SIZE]
                        .copy_from_slice(e.wire_as_bytes());
                }
                if c.pool_a_hdr_word != 0 {
                    put_u64(&mut pa_buf, 0x110, c.pool_a_hdr_word);
                }
                fw.write_fw_bytes(pa_va, &pa_buf)?;
                if c.seed_pool_a_ready {
                    fw.write_fw_u64(pa_slots_va, u64::from(init_blocks) << 32)?;
                }

                alias_fw_pages_to_vm(fw, vm, ta_st_va, c.ta_status_low_va, page, true)?;
                alias_fw_pages_to_vm(fw, vm, fr_st_va, c.fr_status_low_va, page, true)?;
                if c.status_in_primary_root {
                    for (fw_va, vm_va) in
                        [(ta_st_va, c.ta_status_low_va), (fr_st_va, c.fr_status_low_va)]
                    {
                        vm.map_existing_kernel_pages(vm_va, &[fw.translate_fw(fw_va)?], true)?;
                    }
                }
                for &va in c.extra_status_low_vas {
                    let st = alloc_fw_region(fw, fw_allocs, page, uat::PTE_FW_SHARED_RW)?;
                    let pa = fw.translate_fw(st)?;
                    vm.map_existing_render_pages(va, &[pa], true)?;
                    if c.status_in_primary_root {
                        vm.map_existing_kernel_pages(va, &[pa], true)?;
                    }
                    extra_status_fw_vas.push(st, GFP_KERNEL)?;
                }

                (pa_va, pa_slots_va, ta_st_va, fr_st_va)
            } else {
                (0, 0, 0, 0)
            };

        dsb_sy();
        Ok(Self {
            spec,
            pb_slot,
            bound_asid: asid,
            owns_pb_slot: true,
            blocks: init_blocks,
            max_blocks: c.max_blocks,
            manager_va,
            page_list_va,
            block_list_va,
            block_control_va,
            counter_va,
            scenes_va,
            empty_scene_va,
            scene_list_va,
            pool_a_va,
            pool_a_slots_va,
            ta_status_fw_va,
            fr_status_fw_va,
            extra_status_fw_vas,
            upper_regions,
            fw_allocs: core::mem::take(fw_allocs),
            block_ids,
            initialized: false,
            init_in_flight: false,
            submissions: 0,
            first_grow_maint_sent: false,
            next_ordinal: 0,
            scene_in_use: [0; 2],
            pool_a_in_use: 0,
            pool_a_cursor: 0,
        })
    }

    /// Monotonically advance `counter_va` for each submitted G16G render.
    pub(crate) fn increment_submissions(&mut self, fw: &mut FirmwareSession) -> Result {
        let next = self.submissions.wrapping_add(1);
        fw.write_fw_u32(self.counter_va, next)?;
        self.submissions = next;
        Ok(())
    }

    /// Allocate a monotonically increasing per-VM TVB/scene/status ordinal so
    /// concurrent render queues on the same VM never collide on status offsets.
    #[inline]
    pub(crate) fn next_tvb_ordinal(&mut self) -> u32 {
        let ord = self.next_ordinal;
        self.next_ordinal = self.next_ordinal.wrapping_add(1);
        ord
    }

    /// Acquire a free compact TVB scene index in `0..max_slots` (up to 128),
    /// returning `EAGAIN` if every scene slot is currently occupied in flight.
    pub(crate) fn acquire_scene_slot(&mut self, max_slots: usize) -> Result<usize> {
        let limit = max_slots.min(128);
        if limit == 0 {
            return Err(EINVAL);
        }
        let start = (self.next_ordinal as usize) % limit;
        for off in 0..limit {
            let cand = (start + off) % limit;
            let word = cand / 64;
            let bit = 1u64 << (cand % 64);
            if (self.scene_in_use[word] & bit) == 0 {
                self.scene_in_use[word] |= bit;
                return Ok(cand);
            }
        }
        Err(EAGAIN)
    }

    /// Release a previously acquired scene index back to the in-use bitmask.
    #[inline]
    pub(crate) fn release_scene_slot(&mut self, idx: usize) {
        if idx < 128 {
            self.scene_in_use[idx / 64] &= !(1u64 << (idx % 64));
        }
    }

    /// Acquire a free Pool-A `EventControl` slot in `0..max_entries` (all 36
    /// slots, not even-only), returning `EAGAIN` if all entries are in flight.
    pub(crate) fn acquire_pool_a_slot(&mut self, max_entries: usize) -> Result<usize> {
        let limit = max_entries.min(64);
        if limit == 0 {
            return Err(EINVAL);
        }
        let start = self.pool_a_cursor % limit;
        for off in 0..limit {
            let cand = (start + off) % limit;
            let bit = 1u64 << cand;
            if (self.pool_a_in_use & bit) == 0 {
                self.pool_a_in_use |= bit;
                self.pool_a_cursor = (cand + 1) % limit;
                return Ok(cand);
            }
        }
        Err(EAGAIN)
    }

    /// Release a previously acquired Pool-A slot index back to the bitmask.
    #[inline]
    pub(crate) fn release_pool_a_slot(&mut self, idx: usize) {
        if idx < 64 {
            self.pool_a_in_use &= !(1u64 << idx);
        }
    }

    /// Release PB slot and either cache compact firmware `PBState` metadata for
    /// future VM reuse or reclaim all `BufferManager` firmware DMA pages + VAs.
    pub(crate) fn release(
        &mut self,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        sgx_io: Option<&crate::driver::SgxIoMem<'_>>,
    ) {
        if matches!(self.spec, TvbSpec::Compact(_)) && !self.fw_allocs.is_empty() {
            let cached = CachedCompactTvb {
                pb_slot: self.pb_slot,
                bound_asid: self.bound_asid,
                blocks: self.blocks,
                max_blocks: self.max_blocks,
                manager_va: self.manager_va,
                page_list_va: self.page_list_va,
                block_list_va: self.block_list_va,
                block_control_va: self.block_control_va,
                counter_va: self.counter_va,
                scenes_va: self.scenes_va,
                empty_scene_va: self.empty_scene_va,
                scene_list_va: self.scene_list_va,
                pool_a_va: self.pool_a_va,
                pool_a_slots_va: self.pool_a_slots_va,
                ta_status_fw_va: self.ta_status_fw_va,
                fr_status_fw_va: self.fr_status_fw_va,
                extra_status_fw_vas: core::mem::take(&mut self.extra_status_fw_vas),
                upper_regions: core::mem::take(&mut self.upper_regions),
                fw_allocs: core::mem::take(&mut self.fw_allocs),
                block_ids: core::mem::take(&mut self.block_ids),
                initialized: self.initialized,
                submissions: self.submissions,
                first_grow_maint_sent: self.first_grow_maint_sent,
                next_ordinal: self.next_ordinal,
            };
            if let Some(evicted) = slots.put_cached_tvb(cached) {
                evicted.release_fw(slots, fw, sgx_io);
            }
            if self.owns_pb_slot {
                self.owns_pb_slot = false;
                let _ = slots.pb_slots().lock().free(self.pb_slot);
            }
            return;
        }
        release_fw_allocs(slots, fw, sgx_io, &self.fw_allocs, true);
        self.fw_allocs.clear();
        if self.owns_pb_slot {
            self.owns_pb_slot = false;
            let _ = slots.pb_slots().lock().free(self.pb_slot);
        }
    }

    /// Detach a compact TVB pool from an idle VM whose hardware ASID is being
    /// evicted, unmapping all TVB pages from `vm`, returning dynamic compact
    /// VAs, caching firmware `PBState` metadata for `(pb_slot, bound_asid)`,
    /// and releasing `pb_slot` so the incoming ASID owner can reattach it.
    pub(crate) fn detach_from_vm(
        &mut self,
        vm: &Vm<'_>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        sgx_io: Option<&crate::driver::SgxIoMem<'_>>,
    ) {
        if let TvbSpec::Compact(c) = self.spec {
            let page = uat::PAGE_SIZE;
            vm.unmap_existing_render_pages(c.gpu_page_list_va, c.page_list_size);
            vm.unmap_existing_render_pages(c.gpu_scene_slots_va, page);
            if c.pool_a_entries > 0 {
                vm.unmap_existing_render_pages(c.ta_status_low_va, page);
                vm.unmap_existing_render_pages(c.fr_status_low_va, page);
                if c.status_in_primary_root {
                    vm.unmap_existing_kernel_pages(c.ta_status_low_va, page);
                    vm.unmap_existing_kernel_pages(c.fr_status_low_va, page);
                }
                for (idx, &va) in c.extra_status_low_vas.iter().enumerate() {
                    if self.extra_status_fw_vas.get(idx).is_some() {
                        vm.unmap_existing_render_pages(va, page);
                        if c.status_in_primary_root {
                            vm.unmap_existing_kernel_pages(va, page);
                        }
                    } else {
                        let _ = vm.unmap_and_free_render_region(va, page);
                    }
                }
            }
            if c.uses_upper_root && !self.upper_regions.is_empty() {
                for reg in self.upper_regions.iter() {
                    vm.unmap_existing_render_pages(reg.va, reg.size_bytes());
                }
                for &block_id in self.block_ids.iter() {
                    let block_va = TVB_CONTEXT_BASE + u64::from(block_id) * c.page_size;
                    if block_va >= crate::mmu::COMPACT_DYNAMIC_BASE {
                        vm.free_compact_va(block_va, c.block_stride);
                    }
                }
            } else {
                let _ = vm.unmap_and_free_render_region(c.gpu_aux_va, c.gpu_aux_size);
                let _ = vm.unmap_and_free_render_region(c.gpu_scene_base_va, c.gpu_scene_base_size);
                for &(va, sz) in c.extra_control_regions {
                    let _ = vm.unmap_and_free_render_region(va, sz);
                }
                for &block_id in self.block_ids.iter() {
                    let block_va = TVB_CONTEXT_BASE + u64::from(block_id) * c.page_size;
                    let _ = vm.unmap_and_free_render_region(block_va, c.block_size as usize);
                    if block_va >= crate::mmu::COMPACT_DYNAMIC_BASE {
                        vm.free_compact_va(block_va, c.block_stride);
                    }
                }
            }
            dsb_sy();
        }
        self.release(slots, fw, sgx_io);
        if let Some(slot) = vm.clear_render_pb_slot() {
            let _ = slots.pb_slots().lock().free(slot);
        }
    }

    /// Service a live mid-render [`TvbGrowthRequest`] according to `self.spec`.
    #[expect(dead_code)]
    pub(crate) fn grow_mid_render(
        &mut self,
        vm: &Vm<'_>,
        asid: u16,
        fw: &mut FirmwareSession,
        req: &TvbGrowthRequest,
    ) -> Result<bool> {
        self.grow_mid_render_with_sgx(vm, asid, fw, None, req)
    }

    /// Service a live mid-render [`TvbGrowthRequest`] with optional SGX MMIO
    /// control-channel backing.
    pub(crate) fn grow_mid_render_with_sgx(
        &mut self,
        vm: &Vm<'_>,
        asid: u16,
        fw: &mut FirmwareSession,
        sgx_io: Option<&crate::driver::SgxIoMem<'_>>,
        req: &TvbGrowthRequest,
    ) -> Result<bool> {
        if req.asid != u32::from(asid) || req.pb_slot != self.pb_slot {
            return Ok(false);
        }

        let TvbSpec::Compact(c) = self.spec else {
            return Ok(true);
        };

        if c.first_grow_maint && !self.first_grow_maint_sent {
            fw.lifecycle_hook(FwLifecycleHook::BeforeTvbFirstGrow)?;
            self.first_grow_maint_sent = true;
        }

        let old_blocks = self.blocks;
        // Cap strictly below `self.max_blocks` and within the allocated
        // `block_list` / `page_list` capacities: compact firmware wraps its
        // `block_list` cursor at `max_blocks` (`i == max_blocks -> 0`) before
        // checking `i != new_total`, so growing to `new_total == max_blocks`
        // loops infinitely past `page_list_va`.
        let list_cap = ((c.block_list_size / 8) as u32)
            .min((c.page_list_size / (4 * c.pages_per_block as usize)) as u32);
        let growth_cap = self.max_blocks.saturating_sub(1).min(list_cap);
        let target_blocks = match c.growth_mode {
            TvbGrowthMode::FixedStep(step) => old_blocks.saturating_add(step).min(growth_cap),
            TvbGrowthMode::Geometric3x => old_blocks.saturating_mul(3).min(growth_cap),
        };
        let additional = target_blocks.saturating_sub(old_blocks);

        let mut granted = 0u32;
        if additional > 0 {
            let _ = self.block_ids.reserve(additional as usize, GFP_KERNEL);
            let mut new_ids = KVec::new();
            let mut new_raw_ids = KVec::new();
            for _ in 0..additional {
                let Ok(block_va) = vm.alloc_compact_tvb_va(c.block_stride, c.page_size) else {
                    break;
                };
                if c.uses_upper_root {
                    let Ok(reg) = PersistentUpperRegion::alloc(block_va, c.block_size as usize) else {
                        vm.free_compact_va(block_va, c.block_stride);
                        break;
                    };
                    if vm.map_existing_render_pages(reg.va, &reg.phys, true).is_err() {
                        vm.free_compact_va(block_va, c.block_stride);
                        break;
                    }
                    if self.upper_regions.push(reg, GFP_KERNEL).is_err() {
                        vm.unmap_existing_render_pages(block_va, c.block_size as usize);
                        vm.free_compact_va(block_va, c.block_stride);
                        break;
                    }
                } else if vm
                    .alloc_and_map_render_region(block_va, c.block_size as usize, None)
                    .is_err()
                {
                    vm.free_compact_va(block_va, c.block_stride);
                    break;
                }
                let id_root_tag = if c.uses_upper_root {
                    TVB_UPPER_ROOT_ID_TAG
                } else {
                    0
                };
                let raw_id = ((block_va - TVB_CONTEXT_BASE) / c.page_size) as u32;
                let block_id = raw_id | id_root_tag;
                if new_ids.push(block_id, GFP_KERNEL).is_err()
                    || new_raw_ids.push(raw_id, GFP_KERNEL).is_err()
                {
                    if c.uses_upper_root {
                        vm.unmap_existing_render_pages(block_va, c.block_size as usize);
                        let _ = self.upper_regions.pop();
                    } else {
                        let _ = vm.unmap_and_free_render_region(block_va, c.block_size as usize);
                    }
                    vm.free_compact_va(block_va, c.block_stride);
                    break;
                }
                granted += 1;
            }
            if granted > 0 {
                crate::mem::tlbi_aside1os(asid);
                let mut append_bytes = KVVec::new();
                append_bytes.extend_with((granted as usize) * 8, 0, GFP_KERNEL)?;
                for (i, &bid) in new_ids.iter().enumerate() {
                    put_u64(&mut append_bytes, i * 8, u64::from(bid));
                }
                fw.write_fw_bytes(
                    self.block_list_va + u64::from(old_blocks) * 8,
                    &append_bytes,
                )?;
                dsb_sy();
                let new_total = old_blocks + granted;
                fw.write_fw_u64(
                    self.block_control_va,
                    u64::from(new_total) | (u64::from(new_total) << 32),
                )?;
                dsb_sy();
                self.blocks = new_total;
                for &raw_id in new_raw_ids.iter() {
                    let _ = self.block_ids.push(raw_id, GFP_KERNEL);
                }
            }
        }
        let success = granted > 0;
        let mut reply_req = *req;
        if c.reply_clears_context_word {
            reply_req.context_word = 0;
        }
        if !success {
            pr_warn!(
                "gravity: TVB grow exhausted asid={} pb={} blocks={} tok={}\n",
                asid,
                self.pb_slot,
                self.blocks,
                req.token
            );
        } else {
            pr_debug!(
                "gravity: TVB grow asid={} pb={} {}->{} (granted={}) tok={}\n",
                asid,
                self.pb_slot,
                old_blocks,
                self.blocks,
                granted,
                req.token
            );
        }
        let reply = TvbGrowthReply::new_with_halt(&reply_req, success, c.reply_echoes_halt_count);
        fw.send_control_sync_with_sgx(sgx_io, reply.as_bytes(), c.reply_waits_rx)?;

        if c.wait_manager_convergence && success {
            let expected_blocks = self.blocks;
            let expected_pages = expected_blocks * c.pages_per_block;
            let start = Instant::<Monotonic>::now();
            loop {
                let fw_pages = fw.read_fw_u32(self.manager_va + 0x34)?;
                let fw_blocks = fw.read_fw_u32(self.manager_va + 0x3c)?;
                if fw_pages == expected_pages && fw_blocks == expected_blocks {
                    break;
                }
                if start.elapsed().as_millis() >= TVB_GROWTH_TIMEOUT_MS {
                    return Err(ETIMEDOUT);
                }
                fsleep(Delta::from_micros(100));
            }
        }
        Ok(true)
    }
}

fn alias_fw_pages_to_vm(
    fw: &FirmwareSession,
    vm: &Vm<'_>,
    fw_va: u64,
    vm_va: u64,
    len: usize,
    writable: bool,
) -> Result {
    let page = uat::PAGE_SIZE;
    let count = len / page;
    let mut phys = KVVec::with_capacity(count, GFP_KERNEL)?;
    for i in 0..count {
        let pa = fw.translate_fw(fw_va + (i * page) as u64)?;
        phys.push(pa, GFP_KERNEL)?;
    }
    vm.map_existing_render_pages(vm_va, &phys, writable)
}
