// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Data-driven Scheduled compute submission transport (`G16S`/`G16C`/`G17P`/`G17G`).
//!
//! All per-generation behavior is selected purely from [`crate::hw::ScheduledProfile`],
//! [`crate::hw::OperandPoolSpec`], and [`crate::hw::ScheduledCodec`] — zero
//! chip-name checks or `direct_mode` / `is_g17` branches.

use kernel::{
    device::{
        Bound,
        Device, //
    },
    prelude::*,
    uapi, //
};

use crate::{
    boot::FirmwareSession,
    channel::sksm_kick_compute,
    driver::SgxIoMem,
    flight::{
        ring_reached,
        stamp_reached,
        BoundTimestamp,
        ComputeFlight, //
    },
    fw::{
        compute::{
            ComputeDescriptor,
            ComputeDescriptorParams,
            ComputeProgramParams,
            COMPUTE_PIPELINE_MODE_INITIAL, //
        },
        proto::{
            layout,
            QueuePriority,
            RtkitEndpoint,
            Stage, //
        },
        put_u64,
        queue::{
            EventSignalItem,
            JobListHeader,
            OuterRingSlot,
            QueueContext,
            QueueParameters,
            POINTER_DONE_OFFSET,
            POINTER_READ_OFFSET,
            POINTER_WRITE_OFFSET, //
        },
        render::{
            OperandSupportDirectFList,
            OPERAND_TABLE_SIZE, //
        },
        work::{
            EndMarker,
            GridDependency,
            ScheduledComputeRecordParams,
            WorkRecord,
            WorkWrapper,
            WorkWrapperParams, //
        },
        FwPtr, //
    },
    hw::{
        regs::uat,
        OperandPoolSpec,
        ComputeWrapperMode,
        ScheduledCompletionMode,
        ScheduledFraming,
        ScheduledKickMode, //
    },
    mem::dsb_sy,
    mmu::{
        MmuSlots,
        SharedComputeBacking,
        Vm,
        VmOperandPool, //
    },
    transport::{
        fw_va_to_ctx0_alias,
        write_queue_pointers_for_abi,
        write_queue_record_for_abi, //
    }, //
};

/// Size of one reusable firmware compute work slot (`5 × 16 KiB = 80 KiB`).
pub(crate) const COMPUTE_WORK_SLOT_SIZE: u64 = 5 * (uat::PAGE_SIZE as u64);

const SLOT_DESC_OFFSET: u64 = 0x0000;
const SLOT_PRELUDE_OFFSET: u64 = 0x4000;
const SLOT_END_ITEM_OFFSET: u64 = 0x40c0;
const SLOT_SCHEDULER_OFFSET: u64 = 0x8000;
const SLOT_SHARED_OFFSET: u64 = 0xc000;
const SLOT_DRIVER_STAMP_OFFSET: u64 = 0xc100;
const SLOT_TS_START_OFFSET: u64 = 0xc120;
const SLOT_TS_END_OFFSET: u64 = 0xc128;
const SLOT_SCHED_SLOT_OFFSET: u64 = 0xc140;
const SLOT_DISPATCH_A_OFFSET: u64 = 0xc148;
const SLOT_DISPATCH_B_OFFSET: u64 = 0xc150;
const SLOT_ZERO_PAGE_OFFSET: u64 = 0x1_0000;

/// Offsets inside the persistent per-queue control page (`queue_va`, `16 KiB`).
const QUEUE_FIRMWARE_STAMP_OFFSET: u64 = 0x1040;
const QUEUE_JOB_LIST_OFFSET: u64 = 0x1100;
const QUEUE_CONTEXT_OFFSET: u64 = 0x1200;

/// Size of the per-queue 256-slot `WorkRecord` circular scratch array (`128 KiB`).
const WORK_SCRATCH_ARRAY_SIZE: usize = layout::WORK_RECORD_SLOTS * layout::WORK_RECORD_SIZE;
/// Guard gap separating VM kernel operand regions (`32 KiB`).
const OPERAND_GUARD_GAP: u64 = 2 * (uat::PAGE_SIZE as u64);

/// One reusable 5-page firmware compute work slot allocated from `MmuSlots`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct ComputeWorkSlot {
    pub(crate) base_va: u64,
    pub(crate) desc_alias_va: u64,
}

impl ComputeWorkSlot {
    /// Allocate and map a new 5-page compute work slot in firmware VA + `ctx0`.
    pub(crate) fn allocate(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
    ) -> Result<Self> {
        let base_va = slots.alloc_fw_va(COMPUTE_WORK_SLOT_SIZE, uat::PAGE_SIZE as u64)?;
        let desc_alias_va = fw_va_to_ctx0_alias(fw, base_va)?;
        let page = uat::PAGE_SIZE;

        fw.alloc_and_map_fw(dev, base_va + SLOT_DESC_OFFSET, page, uat::PTE_FW_SHARED_RW)?;
        fw.alloc_and_map_fw(
            dev,
            base_va + SLOT_PRELUDE_OFFSET,
            page,
            uat::PTE_FW_SHARED_RW,
        )?;
        fw.alloc_and_map_fw(
            dev,
            base_va + SLOT_SCHEDULER_OFFSET,
            page,
            uat::PTE_FW_SHARED_RW,
        )?;
        fw.alloc_and_map_fw(
            dev,
            base_va + SLOT_SHARED_OFFSET,
            page,
            uat::PTE_FW_SHARED_RW,
        )?;
        fw.alloc_and_map_fw(
            dev,
            base_va + SLOT_ZERO_PAGE_OFFSET,
            page,
            uat::PTE_FW_SHARED_RW,
        )?;

        fw.alias_fw_to_ctx0(
            dev,
            desc_alias_va,
            base_va,
            page,
            uat::PTE_GPU_SHARED_RO_EXEC,
        )?;

        Ok(Self {
            base_va,
            desc_alias_va,
        })
    }
}

/// Persistent firmware & VM-kernel storage owned by one Scheduled compute lane.
pub(crate) struct QueueStorage {
    pub(crate) queue_va: u64,
    pub(crate) pointers_va: u64,
    pub(crate) ring_va: u64,
    pub(crate) scratch_high_va: u64,
    pub(crate) scratch_low_va: u64,
    pub(crate) slots: KVec<ComputeWorkSlot>,
    pub(crate) desc_stage: KVVec<u8>,
}

impl QueueStorage {
    /// Allocate and initialize persistent VM-independent firmware compute lane
    /// structures (queue record, pointers, inner ring, and 128 KiB WorkRecord array).
    pub(crate) fn create(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        priority: QueuePriority,
        uuid: u16,
    ) -> Result<Self> {
        let page = uat::PAGE_SIZE;
        let queue_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let pointers_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let ring_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let scratch_high_va = slots.alloc_fw_va(WORK_SCRATCH_ARRAY_SIZE as u64, page as u64)?;
        let scratch_low_va = fw_va_to_ctx0_alias(fw, scratch_high_va)?;

        fw.alloc_and_map_fw(dev, queue_va, page, uat::PTE_FW_SHARED_RW)?;
        fw.alloc_and_map_fw(dev, pointers_va, page, uat::PTE_FW_SHARED_RW)?;
        fw.alloc_and_map_fw(dev, ring_va, page, uat::PTE_FW_SHARED_RW)?;
        fw.alloc_and_map_fw(
            dev,
            scratch_high_va,
            WORK_SCRATCH_ARRAY_SIZE,
            uat::PTE_FW_SHARED_RW,
        )?;
        fw.alias_fw_to_ctx0(
            dev,
            scratch_low_va,
            scratch_high_va,
            WORK_SCRATCH_ARRAY_SIZE,
            uat::PTE_GPU_SHARED_RO_EXEC,
        )?;

        let job_list_va = queue_va + QUEUE_JOB_LIST_OFFSET;
        let context_va = queue_va + QUEUE_CONTEXT_OFFSET;

        let jl = JobListHeader::new(job_list_va);
        fw.write_fw_bytes(job_list_va, jl.as_bytes())?;
        let qctx = QueueContext::default();
        fw.write_fw_bytes(context_va, qctx.as_bytes())?;
        write_queue_pointers_for_abi(fw, pointers_va)?;

        write_queue_record_for_abi(
            fw,
            queue_va,
            QueueParameters {
                pointers_va,
                ring_va,
                job_list_va,
                context_va,
                uuid: u32::from(uuid),
                priority,
                aux_flags: 0,
            },
        )?;

        let mut desc_stage = KVVec::new();
        desc_stage.extend_with(ComputeDescriptor::SIZE, 0, GFP_KERNEL)?;

        dsb_sy();
        Ok(Self {
            queue_va,
            pointers_va,
            ring_va,
            scratch_high_va,
            scratch_low_va,
            slots: KVec::new(),
            desc_stage,
        })
    }

    /// Ensure at least `slot_idx + 1` reusable firmware work slots are allocated.
    pub(crate) fn get_or_alloc_slot(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        slot_idx: usize,
    ) -> Result<ComputeWorkSlot> {
        while self.slots.len() <= slot_idx {
            let slot = ComputeWorkSlot::allocate(dev, slots, fw)?;
            self.slots.push(slot, GFP_KERNEL)?;
        }
        Ok(self.slots[slot_idx])
    }

    /// Unmap and reclaim all firmware DMA pages, `ctx0` aliases, and `fw_arena`
    /// VAs owned by this queue and its work slots.
    pub(crate) fn release_fw(&self, slots: &MmuSlots, fw: &mut FirmwareSession) -> bool {
        let page = uat::PAGE_SIZE;
        if !fw.close_queue_context(self.queue_va + QUEUE_CONTEXT_OFFSET) {
            // On chips without `CloseContext` (e.g. `G17G`), retain only the
            // tiny queue/pointers/ring header and schedule deferred reclamation
            // (1000 ms) of the multi-MiB work-slot pool and scratch array once
            // all flights have quiesced.
            if !fw.has_crashed()
                && fw
                    .chip()
                    .scheduled_profile()
                    .is_some_and(|p| p.close_context_opcode.is_none())
            {
                let mut fw_unmaps = KVec::new();
                let mut ctx0_unmaps = KVec::new();
                let mut free_vas = KVec::new();
                for slot in self.slots.iter() {
                    let _ = ctx0_unmaps.push((slot.desc_alias_va, page), GFP_KERNEL);
                    for off in [
                        SLOT_DESC_OFFSET,
                        SLOT_PRELUDE_OFFSET,
                        SLOT_SCHEDULER_OFFSET,
                        SLOT_SHARED_OFFSET,
                        SLOT_ZERO_PAGE_OFFSET,
                    ] {
                        let _ = fw_unmaps.push((slot.base_va + off, page), GFP_KERNEL);
                    }
                    let _ = free_vas.push((slot.base_va, COMPUTE_WORK_SLOT_SIZE), GFP_KERNEL);
                }
                let _ = ctx0_unmaps.push((self.scratch_low_va, WORK_SCRATCH_ARRAY_SIZE), GFP_KERNEL);
                let _ = fw_unmaps.push((self.scratch_high_va, WORK_SCRATCH_ARRAY_SIZE), GFP_KERNEL);
                let _ = free_vas.push(
                    (self.scratch_high_va, WORK_SCRATCH_ARRAY_SIZE as u64),
                    GFP_KERNEL,
                );
                fw.schedule_deferred_release(1_000, fw_unmaps, ctx0_unmaps, free_vas);
            }
            return false;
        }
        let mut batch = crate::boot::FwUnmapBatch::new();
        for slot in self.slots.iter() {
            fw.unmap_ctx0_alias_deferred(slot.desc_alias_va, page);
            for off in [
                SLOT_DESC_OFFSET,
                SLOT_PRELUDE_OFFSET,
                SLOT_SCHEDULER_OFFSET,
                SLOT_SHARED_OFFSET,
                SLOT_ZERO_PAGE_OFFSET,
            ] {
                fw.unmap_fw_deferred(slot.base_va + off, page, &mut batch);
            }
            let _ = slots.free_fw_va(slot.base_va, COMPUTE_WORK_SLOT_SIZE);
        }
        fw.unmap_ctx0_alias_deferred(self.scratch_low_va, WORK_SCRATCH_ARRAY_SIZE);
        fw.unmap_fw_deferred(self.scratch_high_va, WORK_SCRATCH_ARRAY_SIZE, &mut batch);
        let _ = slots.free_fw_va(self.scratch_high_va, WORK_SCRATCH_ARRAY_SIZE as u64);
        for va in [self.queue_va, self.pointers_va, self.ring_va] {
            fw.unmap_fw_deferred(va, page, &mut batch);
            let _ = slots.free_fw_va(va, page as u64);
        }
        fw.finish_fw_unmap_batch(&mut batch);
        true
    }

    // VM-private compute save areas live in `Vm::compute_scratch` and are
    // reclaimed automatically when the owning `Vm` drops.
}

/// Build the 1-page read-only native CDM STOP drain payload mapped at
/// `reserved_user_va` on chips that require a compute retirement drain.
fn build_cdm_stop_drain_page(drain_va: u64) -> Result<KVVec<u8>> {
    const LAUNCH_OFFSET: usize = 0x400;
    const CODE_OFFSET: usize = 0x800;
    let launch = drain_va + LAUNCH_OFFSET as u64;
    let code = drain_va + CODE_OFFSET as u64;
    let packets: [u32; 14] = [
        0,
        0x0100_0000,
        (launch >> 6) as u32,
        0x4000_0000 | (launch >> 40) as u32,
        1,
        1,
        1,
        32,
        1,
        1,
        0x6000_0160,
        0x600f_ffff,
        0x4000_0000,
        0,
    ];
    let mut page = KVVec::new();
    page.extend_with(uat::PAGE_SIZE, 0, GFP_KERNEL)?;
    for (dst, word) in page[..56].chunks_exact_mut(4).zip(packets) {
        dst.copy_from_slice(&word.to_le_bytes());
    }
    let mut program = [0u8; 19];
    program[..8].copy_from_slice(&[7, 0, 0, 0x0c, 0, 0, 0, 0]);
    program[8..12].copy_from_slice(&[(code as u8) | 7, (code >> 8) as u8, 0x40, 0x0e]);
    program[14..18].copy_from_slice(&((code >> 16) as u32).to_le_bytes());
    program[18] = 0x0e;
    page[LAUNCH_OFFSET..LAUNCH_OFFSET + program.len()].copy_from_slice(&program);
    page[CODE_OFFSET..CODE_OFFSET + 4].copy_from_slice(&[0x0e, 0, 0, 0]);
    Ok(page)
}

/// Lazily allocate and initialize a VM's compute operand pool (`FList`) inside
/// `[vm.kernel_start, vm.kernel_end)` driven strictly by `chip.operand_pool`.
pub(crate) fn ensure_vm_operand_pool(
    dev: &Device<Bound>,
    slots: &MmuSlots,
    vm: &Vm<'_>,
    asid: u16,
    fw: &mut FirmwareSession,
) -> Result<VmOperandPool> {
    if let Some(pool) = vm.operand_pool() {
        return Ok(pool);
    }

    let chip = fw.chip();
    let (stage_spec, bank_format) = match chip.operand_pool {
        OperandPoolSpec::BankedFList {
            bank_format,
            compute,
            ..
        } => (compute, bank_format),
        OperandPoolSpec::DirectFList {
            slot_start,
            slot_end,
            compute,
            ..
        } => {
            // Base M4 (`G16G`) direct FList compute operand pool in `[kernel_start, kernel_end)`.
            let page = uat::PAGE_SIZE;
            let num_buffers = compute.alloc_buffers;
            let buf_size = compute.buffer_size;
            let buf_stride = compute.buffer_stride;
            let dir_size = compute.directory_size;
            let state_size = chip.boot_profile.operand_state_bytes as usize;
            let state_span = (state_size as u64 + 0x1_ffff) & !0x1_ffff;
            let table_size = OPERAND_TABLE_SIZE as usize;

            let total_span = (dir_size as u64)
                + OPERAND_GUARD_GAP
                + (table_size as u64)
                + OPERAND_GUARD_GAP
                + state_span
                + u64::from(num_buffers) * buf_stride;

            let directory_va = vm.alloc_kernel_va(total_span, dir_size as u64)?;
            let table_va = directory_va + (dir_size as u64) + OPERAND_GUARD_GAP;
            let state_va = table_va + (table_size as u64) + OPERAND_GUARD_GAP;
            let first_buf_va = state_va + state_span;

            let pages_per_buf = buf_size / 0x1000;
            let dir_populated_bytes =
                ((num_buffers as usize) * pages_per_buf * 8 + (page - 1)) & !(page - 1);
            let mut dir_bytes = KVVec::new();
            dir_bytes.extend_with(dir_populated_bytes, 0, GFP_KERNEL)?;

            let mut table_bytes = KVVec::new();
            table_bytes.extend_with(page, 0, GFP_KERNEL)?;

            for i in 0..(num_buffers as usize) {
                let buf_va = first_buf_va + (i as u64) * buf_stride;
                let ent = crate::fw::render::OperandTableEntry::new(buf_va | compute.table_flag); table_bytes[i * 0x40..i * 0x40 + 0x40].copy_from_slice(crate::fw::WireStruct::wire_as_bytes(&ent));
                for pg in 0..pages_per_buf {
                    let entry_off = (i * pages_per_buf + pg) * 8;
                    put_u64(&mut dir_bytes, entry_off, buf_va + (pg as u64) * 0x1000);
                }
            }

            if compute.repeat_directory {
                vm.alloc_and_map_kernel_region_tiled(dev, directory_va, dir_size, &dir_bytes)?;
            } else {
                vm.alloc_and_map_kernel_region(dev, directory_va, dir_size, Some(&dir_bytes))?;
            }
            vm.alloc_and_map_kernel_region(dev, table_va, table_size, Some(&table_bytes))?;
            vm.alloc_and_map_kernel_region(dev, state_va, state_size, None)?;
            for i in 0..(num_buffers as usize) {
                let buf_va = first_buf_va + (i as u64) * buf_stride;
                vm.alloc_and_map_zeroed_kernel_region(
                    dev,
                    buf_va,
                    buf_size,
                    chip.evictable_backing,
                )?;
            }

            let max_slots = slot_end.saturating_sub(slot_start);
            let bank = slots.operand_banks().lock().alloc_below(max_slots)?;
            let flist_slot = slot_start + bank;
            let support_va = match slots.alloc_fw_va(page as u64, page as u64) {
                Ok(va) => va,
                Err(e) => {
                    let _ = slots.operand_banks().lock().free(bank);
                    return Err(e);
                }
            };
            let aux_va = match slots.alloc_fw_va(page as u64, page as u64) {
                Ok(va) => va,
                Err(e) => {
                    let _ = slots.free_fw_va(support_va, page as u64);
                    let _ = slots.operand_banks().lock().free(bank);
                    return Err(e);
                }
            };
            let cleanup = |slots: &MmuSlots, fw: &mut FirmwareSession| {
                fw.unmap_and_free_fw(support_va, page);
                fw.unmap_and_free_fw(aux_va, page);
                let _ = slots.free_fw_va(support_va, page as u64);
                let _ = slots.free_fw_va(aux_va, page as u64);
                let _ = slots.operand_banks().lock().free(bank);
            };
            if let Err(e) = fw.alloc_and_map_fw(dev, support_va, page, uat::PTE_FW_SHARED_RW) {
                cleanup(slots, fw);
                return Err(e);
            }
            if let Err(e) = fw.alloc_and_map_fw(dev, aux_va, page, uat::PTE_FW_SHARED_RW) {
                cleanup(slots, fw);
                return Err(e);
            }
            let total_4k_pages = num_buffers * ((buf_size / 0x1000) as u32);
            let dir_cap = (dir_size / 8) as u32;
            let sup: &mut OperandSupportDirectFList = match fw.fw_mut(support_va) {
                Ok(sup) => sup,
                Err(e) => {
                    cleanup(slots, fw);
                    return Err(e);
                }
            };
            *sup = OperandSupportDirectFList::default();
            sup.slot_hi = u64::from(flist_slot).into();
            sup.slot = flist_slot.into();
            sup.directory = directory_va.into();
            sup.dir_capacity = dir_cap.into();
            sup.registered_pages = (total_4k_pages % dir_cap).into();
            sup.total_pages = total_4k_pages.into();
            sup.auxiliary = FwPtr::from_va(aux_va);
            if let Err(e) = fw.write_fw_u32(aux_va, 0) {
                cleanup(slots, fw);
                return Err(e);
            }

            let pool = VmOperandPool {
                directory_va,
                table_va,
                state_va,
                support_va,
                aux_va,
                num_buffers,
                operand_bank: bank,
                owns_operand_bank: true,
                owns_support_pages: true,
                registered_asid: Some(asid),
            };
            vm.set_operand_pool(pool);
            return Ok(pool);
        }
        OperandPoolSpec::SharedComputeAndUpperRender { compute, .. } => {
            let prof = chip.scheduled_profile().ok_or(EINVAL)?;
            let page = uat::PAGE_SIZE;
            let num_buffers = compute.alloc_buffers;
            let buf_size = compute.buffer_size;
            let buf_stride = compute.buffer_stride;
            let dir_size = compute.directory_size;
            let state_span = prof.compute_state_span;
            let table_size = OPERAND_TABLE_SIZE as usize;

            let total_span = (dir_size as u64)
                + OPERAND_GUARD_GAP
                + (table_size as u64)
                + OPERAND_GUARD_GAP
                + state_span
                + u64::from(num_buffers) * buf_stride;

            let mut shared_guard = slots.shared_compute().lock();
            let created_here = shared_guard.is_none();
            if created_here {
                let directory_va = match compute.fixed_vm_offset {
                    Some(off) => vm.alloc_kernel_va_fixed(off, total_span)?,
                    None => vm.alloc_kernel_va(total_span, dir_size as u64)?,
                };
                let table_va = directory_va + (dir_size as u64) + 0x8000;
                let state_va = directory_va + (dir_size as u64) + 0x2_0000;
                let first_buf_va = directory_va + (dir_size as u64) + 0x4_8000;

                let pages_per_buf = buf_size / 0x1000;
                let dir_populated_bytes =
                    ((num_buffers as usize) * pages_per_buf * 8 + (page - 1)) & !(page - 1);
                let mut dir_bytes = KVVec::new();
                dir_bytes.extend_with(dir_populated_bytes, 0, GFP_KERNEL)?;

                let mut table_bytes = KVVec::new();
                table_bytes.extend_with(page, 0, GFP_KERNEL)?;

                for i in 0..(num_buffers as usize) {
                    let buf_va = first_buf_va + (i as u64) * buf_stride;
                    let ent = crate::fw::render::OperandTableEntry::new(buf_va | compute.table_flag); table_bytes[i * 0x40..i * 0x40 + 0x40].copy_from_slice(crate::fw::WireStruct::wire_as_bytes(&ent));
                    for pg in 0..pages_per_buf {
                        let entry_off = (i * pages_per_buf + pg) * 8;
                        put_u64(&mut dir_bytes, entry_off, buf_va + (pg as u64) * 0x1000);
                    }
                }

                let mut pages_store = KVec::new();
                let mut spans = KVec::new();
                let dir_phys = if compute.repeat_directory {
                    SharedComputeBacking::alloc_span_tiled(&mut pages_store, dir_size, &dir_bytes)?
                } else {
                    SharedComputeBacking::alloc_span(
                        &mut pages_store,
                        dir_size,
                        Some(&dir_bytes),
                    )?
                };
                let tbl_phys = SharedComputeBacking::alloc_span(
                    &mut pages_store,
                    table_size,
                    Some(&table_bytes),
                )?;

                let mut upper_aliases = KVec::new();
                if let Some(ctx0_base) = chip.uat.ctx0_alias_base {
                    let mut dir_copy = KVVec::with_capacity(dir_phys.len(), GFP_KERNEL)?;
                    dir_copy.extend_from_slice(&dir_phys, GFP_KERNEL)?;
                    let mut tbl_copy = KVVec::with_capacity(1, GFP_KERNEL)?;
                    tbl_copy.push(tbl_phys[0], GFP_KERNEL)?;
                    upper_aliases.push((ctx0_base, dir_copy), GFP_KERNEL)?;
                    upper_aliases.push((ctx0_base + (dir_size as u64) + 0x8000, tbl_copy), GFP_KERNEL)?;
                }

                // Only share the invariant VA directory/table metadata; each VM
                // allocates its own private physical pages for `state_va` and
                // compute scratch buffers (`buf_va`) below to prevent cross-VM leaks.
                spans.push((directory_va, dir_phys, false), GFP_KERNEL)?;
                spans.push((table_va, tbl_phys, false), GFP_KERNEL)?;
                if let Some((drain_va, _)) = chip.uat.reserved_user_va {
                    let drain_img = build_cdm_stop_drain_page(drain_va)?;
                    let dp = SharedComputeBacking::alloc_span(
                        &mut pages_store,
                        page,
                        Some(&drain_img),
                    )?;
                    spans.push((drain_va, dp, false), GFP_KERNEL)?;
                }

                let support_va = slots.alloc_fw_va(page as u64, page as u64)?;
                let aux_va = slots.alloc_fw_va(page as u64, page as u64)?;
                fw.alloc_and_map_fw(dev, support_va, page, uat::PTE_FW_SHARED_RW)?;
                fw.alloc_and_map_fw(dev, aux_va, page, uat::PTE_FW_SHARED_RW)?;

                let support = (prof.codec.encode_compute_operand_support)(
                    u32::from(asid),
                    0,
                    directory_va,
                    table_va,
                    aux_va,
                    num_buffers,
                    buf_size,
                    dir_size,
                )
                .map_err(|_| EINVAL)?;
                fw.write_fw_bytes(support_va, &support)?;
                fw.write_fw_u32(aux_va, 1)?;

                *shared_guard = Some(SharedComputeBacking::new(
                    directory_va,
                    table_va,
                    state_va,
                    support_va,
                    aux_va,
                    num_buffers,
                    spans,
                    upper_aliases,
                    pages_store,
                ));
            }

            let backing = shared_guard.as_ref().ok_or(ENOMEM)?;
            // Verify the shared device-wide compute operand VA range fits inside
            // this VM's kernel window and reserve it so no subsequent allocation collides.
            if backing.directory_va < vm.kernel_start()
                || backing
                    .directory_va
                    .checked_add(total_span)
                    .is_none_or(|end| end > vm.kernel_end())
            {
                return Err(EINVAL);
            }
            if !created_here {
                vm.alloc_kernel_va_at(backing.directory_va, total_span)?;
            }
            for (va, phys, writable) in backing.spans.iter() {
                vm.map_existing_kernel_pages(*va, phys, *writable)?;
            }
            // Allocate private per-VM compute state & scratch backing pages at the invariant VAs.
            let state_size = chip.boot_profile.operand_state_bytes as usize;
            vm.alloc_and_map_kernel_region(dev, backing.state_va, state_size, None)?;
            let first_buf_va = backing.directory_va + (dir_size as u64) + 0x4_8000;
            for i in 0..(num_buffers as usize) {
                let buf_va = first_buf_va + (i as u64) * buf_stride;
                vm.alloc_and_map_kernel_region(dev, buf_va, buf_size, None)?;
            }
            for (va, phys) in backing.upper_aliases.iter() {
                vm.map_existing_upper_pages(*va, phys, true)?;
            }
            let pool = VmOperandPool {
                directory_va: backing.directory_va,
                table_va: backing.table_va,
                state_va: backing.state_va,
                support_va: backing.support_va,
                aux_va: backing.aux_va,
                num_buffers: backing.num_buffers,
                operand_bank: 0,
                owns_operand_bank: false,
                owns_support_pages: false,
                registered_asid: Some(asid),
            };
            drop(shared_guard);
            vm.set_operand_pool(pool);
            return Ok(pool);
        }
        OperandPoolSpec::DeviceSharedUnified { .. } => {
            let backing = ensure_device_shared_operand_backing(dev, slots, vm, asid, fw)?;
            let pool = VmOperandPool {
                directory_va: backing.directory_va,
                table_va: backing.table_va,
                state_va: backing.state_va,
                support_va: backing.support_va,
                aux_va: backing.aux_va,
                num_buffers: backing.num_buffers,
                operand_bank: 1,
                owns_operand_bank: false,
                owns_support_pages: false,
                registered_asid: Some(asid),
            };
            vm.set_operand_pool(pool);
            return Ok(pool);
        }
        OperandPoolSpec::None => return Err(EINVAL),
    };

    let prof = chip.scheduled_profile().ok_or(EINVAL)?;
    let page = uat::PAGE_SIZE;
    let num_buffers = stage_spec.alloc_buffers;
    let buf_size = stage_spec.buffer_size;
    let buf_stride = stage_spec.buffer_stride;
    let dir_size = stage_spec.directory_size;
    let state_size = chip.boot_profile.operand_state_bytes as usize;
    let state_span = prof.compute_state_span;
    let table_size = OPERAND_TABLE_SIZE as usize;

    let total_span = (dir_size as u64)
        + OPERAND_GUARD_GAP
        + (table_size as u64)
        + OPERAND_GUARD_GAP
        + state_span
        + u64::from(num_buffers) * buf_stride;

    let directory_va = match stage_spec.fixed_vm_offset {
        Some(off) => vm.alloc_kernel_va_fixed(off, total_span)?,
        None => vm.alloc_kernel_va(total_span, dir_size as u64)?,
    };
    let table_va = directory_va + (dir_size as u64) + OPERAND_GUARD_GAP;
    let state_va = table_va + (table_size as u64) + OPERAND_GUARD_GAP;
    let first_buf_va = state_va + state_span;

    let pages_per_buf = buf_size / 0x1000;
    let dir_populated_bytes =
        ((num_buffers as usize) * pages_per_buf * 8 + (page - 1)) & !(page - 1);
    let mut dir_bytes = KVVec::new();
    dir_bytes.extend_with(dir_populated_bytes, 0, GFP_KERNEL)?;

    let mut table_bytes = KVVec::new();
    table_bytes.extend_with(page, 0, GFP_KERNEL)?;

    for i in 0..(num_buffers as usize) {
        let buf_va = first_buf_va + (i as u64) * buf_stride;
        let ent = crate::fw::render::OperandTableEntry::new(buf_va | stage_spec.table_flag);
        table_bytes[i * 0x40..i * 0x40 + 0x40]
            .copy_from_slice(crate::fw::WireStruct::wire_as_bytes(&ent));
        for pg in 0..pages_per_buf {
            let entry_off = (i * pages_per_buf + pg) * 8;
            put_u64(&mut dir_bytes, entry_off, buf_va + (pg as u64) * 0x1000);
        }
    }

    vm.alloc_and_map_kernel_region_tiled(dev, directory_va, dir_size, &dir_bytes)?;
    vm.alloc_and_map_kernel_region(dev, table_va, table_size, Some(&table_bytes))?;
    vm.alloc_and_map_kernel_region(dev, state_va, state_size, None)?;
    for i in 0..(num_buffers as usize) {
        let buf_va = first_buf_va + (i as u64) * buf_stride;
        vm.alloc_and_map_zeroed_kernel_region(dev, buf_va, buf_size, chip.evictable_backing)?;
    }

    let total_4k_pages = num_buffers * (pages_per_buf as u32);
    let (operand_bank, bank_already_live) =
        slots.alloc_operand_bank_tagged(directory_va, total_4k_pages)?;
    let owns_operand_bank = true;
    let support_va = match slots.alloc_fw_va(page as u64, page as u64) {
        Ok(va) => va,
        Err(e) => {
            let _ = slots.operand_banks().lock().free(operand_bank);
            return Err(e);
        }
    };
    let aux_va = match slots.alloc_fw_va(page as u64, page as u64) {
        Ok(va) => va,
        Err(e) => {
            let _ = slots.free_fw_va(support_va, page as u64);
            let _ = slots.operand_banks().lock().free(operand_bank);
            return Err(e);
        }
    };
    let cleanup = |slots: &MmuSlots, fw: &mut FirmwareSession| {
        fw.unmap_and_free_fw(support_va, page);
        fw.unmap_and_free_fw(aux_va, page);
        let _ = slots.free_fw_va(support_va, page as u64);
        let _ = slots.free_fw_va(aux_va, page as u64);
        let _ = slots.operand_banks().lock().free(operand_bank);
    };
    if let Err(e) = fw.alloc_and_map_fw(dev, support_va, page, uat::PTE_FW_SHARED_RW) {
        cleanup(slots, fw);
        return Err(e);
    }
    if let Err(e) = fw.alloc_and_map_fw(dev, aux_va, page, uat::PTE_FW_SHARED_RW) {
        cleanup(slots, fw);
        return Err(e);
    }

    let support = match (prof.codec.encode_compute_operand_support)(
        u32::from(asid),
        operand_bank,
        directory_va,
        table_va,
        aux_va,
        num_buffers,
        buf_size,
        dir_size,
    ) {
        Ok(s) => s,
        Err(_) => {
            cleanup(slots, fw);
            return Err(EINVAL);
        }
    };
    if let Err(e) = fw.write_fw_bytes(support_va, &support) {
        cleanup(slots, fw);
        return Err(e);
    }
    if let Err(e) = fw.write_fw_u32(aux_va, 1) {
        cleanup(slots, fw);
        return Err(e);
    }

    if !bank_already_live {
        if let Err(e) = fw.init_operand_bank(bank_format, operand_bank, directory_va, num_buffers) {
            cleanup(slots, fw);
            return Err(e);
        }
        slots.mark_operand_bank_tag(operand_bank, directory_va, total_4k_pages);
    }

    let pool = VmOperandPool {
        directory_va,
        table_va,
        state_va,
        support_va,
        aux_va,
        num_buffers,
        operand_bank,
        owns_operand_bank,
        owns_support_pages: true,
        registered_asid: Some(asid),
    };
    vm.set_operand_pool(pool);
    Ok(pool)
}

/// Inputs required to stage and kick one compute command on a persistent queue.
pub(crate) struct ComputeKickInput<'a, 'drm> {
    pub(crate) vm: &'a Vm<'drm>,
    pub(crate) cmd: &'a uapi::drm_asahi_cmd_compute,
    pub(crate) asid: u16,
    pub(crate) priority: QueuePriority,
    pub(crate) channel_idx: usize,
    pub(crate) uuid: u16,
    pub(crate) event_grid: u16,
    pub(crate) usc_exec_base: u64,
    pub(crate) pool: VmOperandPool,
    pub(crate) storage: &'a mut QueueStorage,
    pub(crate) lane_idx: usize,
    pub(crate) save_slot_idx: Option<u8>,
    pub(crate) slot_save_area_va: u64,
    pub(crate) slot_robustness_va: u64,
    pub(crate) slot: ComputeWorkSlot,
    pub(crate) slot_idx: usize,
    pub(crate) ordinal: u32,
    pub(crate) wrap_reuse: bool,
    pub(crate) inner_write: u32,
    pub(crate) first_on_queue: bool,
    pub(crate) emit_wrapper: bool,
    pub(crate) sksm_bound: bool,
    pub(crate) user_ts_start: Option<BoundTimestamp>,
    pub(crate) user_ts_end: Option<BoundTimestamp>,
    pub(crate) extra_deps: &'a [GridDependency],
}

/// Outcome of staging and kicking one compute command.
pub(crate) struct ComputeKickResult {
    pub(crate) flight: ComputeFlight,
    pub(crate) new_inner_write: u32,
}

/// Stage one compute work item into `input.slot` and `input.storage`, publish
/// its inner ring entries + outer TX notice, and kick hardware according to
/// `chip.scheduled_profile()`.
pub(crate) fn stage_and_kick_compute(
    fw: &mut FirmwareSession,
    sgx_io: &SgxIoMem<'_>,
    input: ComputeKickInput<'_, '_>,
) -> Result<ComputeKickResult> {
    let chip = fw.chip();
    let prof = chip.scheduled_profile().ok_or(EINVAL)?;
    let slot_base = input.slot.base_va;
    let desc_va = slot_base + SLOT_DESC_OFFSET;
    let prelude_va = slot_base + SLOT_PRELUDE_OFFSET;
    let end_item_va = slot_base + SLOT_END_ITEM_OFFSET;
    let sched_va = slot_base + SLOT_SCHEDULER_OFFSET;
    let driver_stamp_va = slot_base + SLOT_DRIVER_STAMP_OFFSET;
    let ts_start_va = slot_base + SLOT_TS_START_OFFSET;
    let ts_end_va = slot_base + SLOT_TS_END_OFFSET;
    let sched_slot_va = slot_base + SLOT_SCHED_SLOT_OFFSET;
    let dispatch_a_va = slot_base + SLOT_DISPATCH_A_OFFSET;
    let dispatch_b_va = slot_base + SLOT_DISPATCH_B_OFFSET;
    let zero_page_va = slot_base + SLOT_ZERO_PAGE_OFFSET;

    let ordinal = input.ordinal;
    let stamp = (ordinal.wrapping_add(1)).wrapping_shl(8);
    let prev_stamp = stamp.wrapping_sub(0x100);
    let dispatch_identity = match prof.framing {
        ScheduledFraming::DirectWithEventSignal => prof
            .compute_identity_base
            .wrapping_add(u64::from(ordinal).wrapping_mul(prof.compute_identity_step)),
        ScheduledFraming::WrappedWithEndMarker => {
            (u64::from(input.uuid) << 32) | 0xc0 | u64::from(input.asid)
        }
    };

    if fw.work_tx_available(input.channel_idx)? == 0 {
        return Err(EBUSY);
    }
    let slot_save_area_va = input.slot_save_area_va;
    let slot_robustness_va = input.slot_robustness_va;

    // Preemption save areas are zeroed at initial allocation and written by HW
    // only on preemption; only the 64-byte robustness record needs per-dispatch zeroing.
    input.vm.zero_kernel_region(slot_robustness_va, 64)?;

    // 1. Build compute register program via chip's ScheduledCodec.
    let prog = (prof.codec.build_compute_program)(
        chip.boot_profile,
        &ComputeProgramParams {
            save_area_va: slot_save_area_va,
            cdm_stream_va: input.cmd.cdm_ctrl_stream_base,
            dispatch_identity,
            asid: u32::from(input.asid),
            work_ordinal: ordinal & 0xff,
            robustness_buf_va: slot_robustness_va,
            operand_state_va: input.pool.state_va,
            usc_exec_base: Some(input.usc_exec_base),
            helper_binary_va: if input.cmd.helper.binary == 0 {
                0
            } else {
                input.usc_exec_base + u64::from(input.cmd.helper.binary)
            },
            helper_data_va: input.cmd.helper.data,
            helper_config: u64::from(input.cmd.helper.cfg),
            execution_gate: if prof.compute_gate_zero {
                0
            } else {
                u64::from(input.pool.operand_bank)
            },
            pipeline_mode: COMPUTE_PIPELINE_MODE_INITIAL,
            neural_unit: (input.cmd.flags & crate::fw::compute::COMPUTE_FLAG_NEURAL) != 0,
            rt: if (input.cmd.flags & crate::fw::compute::COMPUTE_FLAG_RT) != 0 {
                Some(crate::fw::compute::ComputeRtParams {
                    table_base: input.cmd.rt.table_base,
                    table_lib_base: input.cmd.rt.table_lib_base,
                    default_stub: input.cmd.rt.default_stub,
                    table_prefix_ctrl: input.cmd.rt.table_prefix_ctrl,
                    table_lib_ctrl: input.cmd.rt.table_lib_ctrl,
                    default_attr: input.cmd.rt.default_attr,
                    ray_record_param: input.cmd.rt.ray_record_param,
                    rt_mem_bytes: input.cmd.rt.rt_mem_bytes,
                    rt_mem_pages_ctrl: input.cmd.rt.rt_mem_pages_ctrl,
                    rt_slots_param: input.cmd.rt.rt_slots_param,
                    rt_mem_ctrl: input.cmd.rt.rt_mem_ctrl,
                })
            } else {
                None
            },
        },
    )
    .map_err(|_| EINVAL)?;

    // 2. Encode 4 KiB ComputeDescriptor in persistent per-queue staging buffer (zero alloc).
    let desc_buf = &mut input.storage.desc_stage;
    let dispatch_addrs = if prof.compute_dispatch_uses_slot_va {
        [dispatch_a_va, dispatch_b_va]
    } else {
        [
            driver_stamp_va,
            input.storage.queue_va + QUEUE_FIRMWARE_STAMP_OFFSET,
        ]
    };
    (prof.codec.encode_compute_descriptor)(
        desc_buf,
        &ComputeDescriptorParams {
            save_area_va: slot_save_area_va,
            cdm_stream_va: input.cmd.cdm_ctrl_stream_base,
            dispatch_identity,
            sequence: u64::from(ordinal),
            asid: u32::from(input.asid),
            scheduler_va: sched_va,
            descriptor_alias_va: input.slot.desc_alias_va,
            cdm_terminator_va: input.cmd.cdm_ctrl_stream_end.checked_sub(4).ok_or(EINVAL)?,
            sampler_array_va: input.cmd.sampler_heap,
            sampler_count: input.cmd.sampler_count,
            dispatch_addrs,
            event_grid: u32::from(prof.encode_compute_grid(input.event_grid)),
            queue_submission: if prof.compute_queue_sub_from_ordinal {
                ordinal + 1
            } else {
                stamp >> 8
            },
            queue_ordinal: 0,
            submission_index: ordinal + 1,
            work_ordinal: ordinal,
            status_vas: [ts_start_va, ts_end_va],
            timestamp_vas: [0, 0],
            support_va: input.pool.support_va,
            support_control: prof.compute_support_control,
            support_flags: prof.compute_support_flags,
            support_kind: prof.compute_support_kind,
            support_phase: prof.compute_support_phase,
            zero_page_va,
        },
        prog.as_slice(),
    )
    .map_err(|_| EINVAL)?;
    fw.write_fw_bytes(desc_va, desc_buf)?;

    // 3. Write ComputeScheduler via chip codec (binds `job_list` on direct-mode chips) & clear status/timestamps.
    let sched = (prof.codec.encode_compute_scheduler)(
        sched_slot_va,
        ordinal,
        0,
        input.storage.queue_va + QUEUE_JOB_LIST_OFFSET,
        0,
        0,
    );
    fw.write_fw_bytes(sched_va, sched.as_bytes())?;
    fw.write_fw_u32(sched_slot_va, 1)?;
    fw.write_fw_u64(ts_start_va, 0)?;
    fw.write_fw_u64(ts_end_va, 0)?;
    fw.write_fw_bytes(zero_page_va, &[0u8; 0x40])?;
    if prof.compute_dispatch_uses_slot_va {
        let aux_seq = fw.next_compute_aux_counter();
        fw.write_fw_u32(input.pool.aux_va, aux_seq)?;
        if prof.compute_support_mirrors_active_counter {
            let active64 = u64::from(aux_seq);
            fw.write_fw_u64(input.pool.support_va, active64)?;
            fw.write_fw_u64(input.pool.support_va + 0x40, active64 << 32)?;
        }
        fw.write_fw_u64(dispatch_a_va, 0)?;
        fw.write_fw_u64(dispatch_b_va, 0)?;
    } else {
        fw.write_fw_u32(driver_stamp_va, prev_stamp)?;
    }

    // 4. Write WorkWrapper (`0xc0`) + terminal item (`EndMarker` or `EventSignalItem`).
    let wrapped_namespace = input.asid.checked_sub(1).ok_or(EINVAL)?;
    let emit_wrapper = matches!(prof.framing, ScheduledFraming::WrappedWithEndMarker)
        || input.first_on_queue
        || input.emit_wrapper;
    if emit_wrapper {
        let (wrap_item_index, wrap_ordinal, wrap_support_id, wrap_sched_id) =
            match prof.compute_wrapper_mode {
                ComputeWrapperMode::DirectIncrementingOrdinal => {
                    (0u16, ((ordinal % 0xffff) + 1) as u16, 0u16, 2u16)
                }
                ComputeWrapperMode::DirectFixedOrdinal => {
                    ((ordinal & 0xff) as u16, 0x29u16, 2u16, 2u16)
                }
                ComputeWrapperMode::WrappedNamespaceAndPriority => (
                    (ordinal & 0xff) as u16,
                    (ordinal & 0xffff) as u16,
                    wrapped_namespace,
                    input.priority as u16,
                ),
                ComputeWrapperMode::WrappedG17Priority => (
                    (ordinal & 0xff) as u16,
                    (ordinal.wrapping_add(1) & 0xffff) as u16,
                    0u16,
                    2u16,
                ),
            };
        let (tag_52, tag_5e, tag_62) = match prof.compute_wrapper_mode {
            ComputeWrapperMode::WrappedG17Priority => (1u16, 3u16.saturating_sub(input.priority as u16), 1u16),
            _ => (
                u16::from(input.first_on_queue),
                2u16,
                u16::from(input.first_on_queue),
            ),
        };
        let mut wrapper = WorkWrapper::for_compute(&WorkWrapperParams {
            scratch_low_va: input.storage.scratch_low_va,
            scratch_high_va: input.storage.scratch_high_va,
            support_va: input.pool.support_va,
            queue_control_va: input.storage.queue_va + QUEUE_CONTEXT_OFFSET,
            event_grid: input.event_grid,
            item_index: wrap_item_index,
            ordinal: wrap_ordinal,
            asid: input.asid,
            support_id: wrap_support_id,
            uuid: input.uuid,
            scheduler_id: wrap_sched_id,
            scheduler_hint: 0,
            first_on_queue: input.first_on_queue,
            sched_tag_52: tag_52,
            sched_tag_5e: tag_5e,
            sched_tag_62: tag_62,
        })
        .map_err(|_| EINVAL)?;
        if matches!(prof.compute_wrapper_mode, ComputeWrapperMode::WrappedG17Priority) {
            wrapper = wrapper.with_cursor(ordinal);
        }
        fw.write_fw_bytes(prelude_va, wrapper.as_bytes())?;
    }

    match prof.framing {
        ScheduledFraming::DirectWithEventSignal => {
            let evt = EventSignalItem::new(ordinal + 1, input.event_grid, Stage::Compute, 2)
                .map_err(|_| EINVAL)?;
            fw.write_fw_bytes(end_item_va, evt.as_bytes())?;
            const EVENT_TAIL_ZERO: [u8; 0x400 - EventSignalItem::SIZE] =
                [0u8; 0x400 - EventSignalItem::SIZE];
            fw.write_fw_bytes(end_item_va + EventSignalItem::SIZE as u64, &EVENT_TAIL_ZERO)?;
        }
        ScheduledFraming::WrappedWithEndMarker => {
            let end_mark = EndMarker::new(input.event_grid, ordinal).map_err(|_| EINVAL)?;
            fw.write_fw_bytes(end_item_va, end_mark.as_bytes())?;
        }
    }

    // 5. Write 512-byte WorkRecord via chip's ScheduledCodec.
    let rec_va = input.storage.scratch_high_va
        + u64::from((ordinal + 1) & 255) * (layout::WORK_RECORD_SIZE as u64);
    let rec = (prof.codec.encode_compute_work_record)(&ScheduledComputeRecordParams {
        descriptor_va: desc_va,
        desc_low_va: input.slot.desc_alias_va,
        queue_va: input.storage.queue_va,
        event_grid: input.event_grid as u8,
        receiver_slot: prof.encode_compute_grid(input.event_grid),
        operand_bank: match prof.framing {
            ScheduledFraming::DirectWithEventSignal => input.pool.operand_bank as u16,
            ScheduledFraming::WrappedWithEndMarker => wrapped_namespace,
        },
        item_milestone: ordinal,
        primary_reg_count: (prog.as_slice().len() - 2) as u16,
        extra_deps: input.extra_deps,
    })
    .map_err(|_| EINVAL)?;

    if input.wrap_reuse && prof.merge_work_record_on_wrap_reuse {
        fw.fw_mut::<WorkRecord>(rec_va)?.merge_wrapped_from(
            &rec,
            matches!(prof.framing, ScheduledFraming::DirectWithEventSignal),
            true,
            false,
        );
    } else {
        *fw.fw_mut(rec_va)? = rec;
    }

    // 6. Push inner ring pointers & advance QueuePointers::write.
    let cap = layout::INNER_RING_CAPACITY;
    let (items, item_count): ([u64; 3], u32) = match prof.framing {
        ScheduledFraming::DirectWithEventSignal => {
            if input.first_on_queue || input.emit_wrapper {
                ([desc_va, prelude_va, end_item_va], 3)
            } else {
                ([desc_va, end_item_va, 0], 2)
            }
        }
        ScheduledFraming::WrappedWithEndMarker => ([prelude_va, end_item_va, 0], 2),
    };
    for i in 0..item_count {
        let ring_slot = (input.inner_write + i) % cap;
        fw.write_fw_u64(
            input.storage.ring_va + u64::from(ring_slot) * 8,
            items[i as usize],
        )?;
    }
    let new_inner_write = (input.inner_write + item_count) % cap;

    // 7. Kick hardware according to `prof.kick_mode`.
    // Ensure all descriptor, wrapper, end-marker, WorkRecord, and inner-ring
    // writes are globally visible before arming/starting SKSM via MMIO.
    dsb_sy();
    if let ScheduledKickMode::SksmAndDoorbell(ref sksm) = prof.kick_mode {
        sksm_kick_compute(
            sgx_io,
            sksm,
            u32::from(input.event_grid),
            input.storage.scratch_low_va,
            input.sksm_bound,
        )?;
    }

    fw.write_fw_u32(
        input.storage.pointers_va + POINTER_WRITE_OFFSET,
        new_inner_write,
    )?;
    dsb_sy();

    let outer_slot = OuterRingSlot::new(
        0,
        input.storage.queue_va,
        new_inner_write as u16,
        input.event_grid as u8,
        input.first_on_queue,
        Stage::Compute,
    );
    let outer_total = fw.push_work_tx(input.channel_idx, &outer_slot)?;
    dsb_sy();

    fw.ring_work_doorbell(input.priority, Stage::Compute)?;
    if let ScheduledKickMode::SksmAndDoorbell(ref sksm) = prof.kick_mode {
        if sksm.send_control_kick {
            fw.send_rtkit(
                0,
                RtkitEndpoint::Doorbell as u8,
                chip.doorbells.control_kick_msg,
            )?;
        }
    }

    let flight = ComputeFlight {
        lane_idx: input.lane_idx,
        event_grid: input.event_grid as u8,
        save_slot_idx: input.save_slot_idx,
        is_rt: (input.cmd.flags & crate::fw::compute::COMPUTE_FLAG_RT) != 0,
        slot_idx: input.slot_idx,
        channel_idx: input.channel_idx,
        pointers_va: input.storage.pointers_va,
        queue_va: input.storage.queue_va,
        desc_va,
        scheduler_va: sched_va,
        driver_stamp_va,
        target_stamp: stamp,
        ts_start_va,
        ts_end_va,
        ptr_done: fw.cache_fw_u32(input.storage.pointers_va + POINTER_DONE_OFFSET),
        ptr_read: fw.cache_fw_u32(input.storage.pointers_va + POINTER_READ_OFFSET),
        ptr_queue_limit: fw.cache_fw_u32(input.storage.queue_va + 0x1c),
        ptr_sched_phase: fw.cache_fw_u32(sched_va + 0x0c),
        ptr_driver_stamp: fw.cache_fw_u32(driver_stamp_va),
        ptr_ts_start: fw.cache_fw_u64(ts_start_va),
        ptr_ts_end: fw.cache_fw_u64(ts_end_va),
        ptr_desc_echo: fw.cache_fw_bytes(desc_va + 0xf2c, 16),
        inner_target_head: new_inner_write,
        outer_target_total: outer_total,
        completion_mode: prof.completion_mode,
        user_ts_start: input.user_ts_start,
        user_ts_end: input.user_ts_end,
        completed: false,
        quiescent: false,
        near_complete: false,
    };

    Ok(ComputeKickResult {
        flight,
        new_inner_write,
    })
}

/// Poll a [`ComputeFlight`] assuming the caller already drained RX once for
/// this wakeup pass.
pub(crate) fn poll_compute_flight_no_rx(
    fw: &mut FirmwareSession,
    flight: &mut ComputeFlight,
) -> Result<bool> {
    if flight.quiescent {
        return Ok(true);
    }
    if fw.has_crashed() {
        return Err(EIO);
    }

    let q_done = fw.read_cached_u32(flight.ptr_done, flight.pointers_va + POINTER_DONE_OFFSET)?;
    let q_read = fw.read_cached_u32(flight.ptr_read, flight.pointers_va + POINTER_READ_OFFSET)?;
    let (outer_read_total, outer_done_total) = fw.work_tx_totals(flight.channel_idx)?;

    let inner_done = ring_reached(
        q_done,
        flight.inner_target_head,
        layout::INNER_RING_CAPACITY,
    );
    let inner_read = ring_reached(
        q_read,
        flight.inner_target_head,
        layout::INNER_RING_CAPACITY,
    );
    let outer_done = outer_done_total >= flight.outer_target_total;
    let outer_read = outer_read_total >= flight.outer_target_total;

    flight.near_complete = matches!(
        flight.completion_mode,
        ScheduledCompletionMode::DirectRingAndStatus
            | ScheduledCompletionMode::DirectRingAndTimestampEcho
    ) && inner_done;

    if !flight.completed {
        let done_now = match flight.completion_mode {
            ScheduledCompletionMode::DirectRingAndStatus => {
                let phase = fw.read_cached_u32(flight.ptr_sched_phase, flight.scheduler_va + 0x0c)?;
                inner_done && outer_read && outer_done && phase >= 1
            }
            ScheduledCompletionMode::DirectRingAndTimestampEcho => {
                let q_limit = fw.read_cached_u32(flight.ptr_queue_limit, flight.queue_va + 0x1c)?;
                let limit_done = ring_reached(
                    q_limit,
                    flight.inner_target_head,
                    layout::INNER_RING_CAPACITY,
                );
                let phase = fw.read_cached_u32(flight.ptr_sched_phase, flight.scheduler_va + 0x0c)?;
                let start = fw.read_cached_u64(flight.ptr_ts_start, flight.ts_start_va)?;
                let end = fw.read_cached_u64(flight.ptr_ts_end, flight.ts_end_va)?;
                inner_done
                    && inner_read
                    && limit_done
                    && outer_read
                    && outer_done
                    && phase >= 1
                    && start != 0
                    && start <= end
            }
            ScheduledCompletionMode::DriverStampAndPhase => {
                let drv = fw.read_cached_u32(flight.ptr_driver_stamp, flight.driver_stamp_va)?;
                let phase = fw.read_cached_u32(flight.ptr_sched_phase, flight.scheduler_va + 0x0c)?;
                stamp_reached(drv, flight.target_stamp) && phase >= 1
            }
        };

        if done_now {
            flight.completed = true;
            if let Some(ref ts) = flight.user_ts_start {
                let raw_ticks = fw.read_cached_u64(flight.ptr_ts_start, flight.ts_start_va)?;
                ts.write_u64(ComputeFlight::resolve_user_timestamp_ns(raw_ticks))?;
            }
            if let Some(ref ts) = flight.user_ts_end {
                let raw_ticks = fw.read_cached_u64(flight.ptr_ts_end, flight.ts_end_va)?;
                ts.write_u64(ComputeFlight::resolve_user_timestamp_ns(raw_ticks))?;
            }
        }
    }

    if flight.completed && inner_done && inner_read && outer_done && outer_read {
        flight.quiescent = true;
    }

    Ok(flight.quiescent)
}

/// Snapshot of the device-wide unified operand pool handles returned by
/// [`ensure_device_shared_operand_backing`].
#[derive(Copy, Clone, Debug)]
pub(crate) struct DeviceSharedOperandHandles {
    pub(crate) directory_va: u64,
    pub(crate) table_va: u64,
    pub(crate) state_va: u64,
    pub(crate) support_va: u64,
    pub(crate) aux_va: u64,
    pub(crate) render_directory_va: u64,
    pub(crate) render_table_va: u64,
    pub(crate) render_support_va: u64,
    pub(crate) render_aux_va: u64,
    pub(crate) num_buffers: u32,
}

/// Lazily allocate the single device-wide unified operand pool (`OperandPoolSpec::DeviceSharedUnified`),
/// initialize its global firmware bank header once, and map its identical physical pages
/// into `vm`'s `ttb0` at `pool_base_va`.
pub(crate) fn ensure_device_shared_operand_backing(
    dev: &Device<Bound>,
    slots: &MmuSlots,
    vm: &Vm<'_>,
    asid: u16,
    fw: &mut FirmwareSession,
) -> Result<DeviceSharedOperandHandles> {
    let chip = fw.chip();
    let prof = chip.scheduled_profile().ok_or(EINVAL)?;
    let OperandPoolSpec::DeviceSharedUnified {
        global_bank_va,
        pool_base_va,
        state_size,
        stage,
    } = chip.operand_pool
    else {
        return Err(EINVAL);
    };

    let page = uat::PAGE_SIZE;
    let num_buffers = stage.alloc_buffers;
    let buf_size = stage.buffer_size;
    let buf_stride = stage.buffer_stride;
    let dir_size = stage.directory_size;
    let table_size = page;

    let mut shared_guard = slots.shared_compute().lock();
    if shared_guard.is_none() {
        let pages_per_buf = buf_size / 0x1000;
        let dir_populated_bytes =
            ((num_buffers as usize) * pages_per_buf * 8 + (page - 1)) & !(page - 1);
        // Place the first operand buffer past the state region plus a 32 KiB guard
        // (`+0x5_8000` for `0x4_0000` state on G17S; `+0x9_8000` for `0x8_0000` on G17C).
        let state_offset = (dir_size as u64) + 0x1_0000;
        let first_buf_offset = state_offset + (state_size as u64) + 0x8000;
        let bank_stride = (first_buf_offset
            + (num_buffers as u64) * buf_stride
            + 0x00ff_ffff)
            & !0x00ff_ffff;

        let mut pages_store = KVec::new();
        let mut spans = KVec::new();

        let alloc_bank = |base_va: u64,
                          with_state: bool,
                          pages_store: &mut KVec<KVVec<crate::mmu::KernelPage>>,
                          spans: &mut KVec<(u64, KVVec<u64>, bool)>|
         -> Result<(u64, u64, u64)> {
            let dir_va = base_va;
            let tbl_va = base_va + (dir_size as u64) + 0x8000;
            let st_va = base_va + state_offset;
            let first_buf = base_va + first_buf_offset;

            let mut dir_bytes = KVVec::new();
            dir_bytes.extend_with(dir_populated_bytes, 0, GFP_KERNEL)?;
            let mut tbl_bytes = KVVec::new();
            tbl_bytes.extend_with(page, 0, GFP_KERNEL)?;

            for i in 0..(num_buffers as usize) {
                let buf_va = first_buf + (i as u64) * buf_stride;
                put_u64(&mut tbl_bytes, i * 8, buf_va | stage.table_flag);
                for pg in 0..pages_per_buf {
                    let entry_off = (i * pages_per_buf + pg) * 8;
                    put_u64(&mut dir_bytes, entry_off, buf_va + (pg as u64) * 0x1000);
                }
            }

            let dir_phys = if stage.repeat_directory {
                SharedComputeBacking::alloc_span_tiled(pages_store, dir_size, &dir_bytes)?
            } else {
                SharedComputeBacking::alloc_span(pages_store, dir_size, Some(&dir_bytes))?
            };
            let tbl_phys =
                SharedComputeBacking::alloc_span(pages_store, table_size, Some(&tbl_bytes))?;
            spans.push((dir_va, dir_phys, true), GFP_KERNEL)?;
            spans.push((tbl_va, tbl_phys, true), GFP_KERNEL)?;
            if with_state {
                let st_phys = SharedComputeBacking::alloc_span(pages_store, state_size, None)?;
                spans.push((st_va, st_phys, true), GFP_KERNEL)?;
            }
            for i in 0..(num_buffers as usize) {
                let buf_va = first_buf + (i as u64) * buf_stride;
                let bphys = SharedComputeBacking::alloc_span(pages_store, buf_size, None)?;
                spans.push((buf_va, bphys, true), GFP_KERNEL)?;
            }
            Ok((dir_va, tbl_va, if with_state { st_va } else { 0 }))
        };

        // Allocate completely disjoint operand pools for Bank 0 (render) and Bank 1 (compute)
        // so concurrent render and compute submissions never alias the same free-list ring or pages.
        let (rn_dir_va, rn_tbl_va, _) =
            alloc_bank(pool_base_va, false, &mut pages_store, &mut spans)?;
        let (cp_dir_va, cp_tbl_va, cp_state_va) =
            alloc_bank(pool_base_va + bank_stride, true, &mut pages_store, &mut spans)?;

        let cp_support_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let cp_aux_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let rn_support_va = slots.alloc_fw_va(page as u64, page as u64)?;
        let rn_aux_va = slots.alloc_fw_va(page as u64, page as u64)?;
        for va in [cp_support_va, cp_aux_va, rn_support_va, rn_aux_va] {
            fw.alloc_and_map_fw(dev, va, page, uat::PTE_FW_SHARED_RW)?;
        }

        let cp_sup = (prof.codec.encode_compute_operand_support)(
            u32::from(asid),
            1,
            cp_dir_va,
            cp_tbl_va,
            cp_aux_va,
            num_buffers,
            buf_size,
            dir_size,
        )
        .map_err(|_| EINVAL)?;
        let rn_sup = (prof.codec.encode_render_operand_support)(
            0,
            rn_dir_va,
            rn_tbl_va,
            rn_aux_va,
            num_buffers,
            num_buffers,
        )
        .map_err(|_| EINVAL)?;
        fw.write_fw_bytes(cp_support_va, &cp_sup)?;
        fw.write_fw_bytes(rn_support_va, &rn_sup)?;
        fw.write_fw_u32(cp_aux_va, 1)?;
        fw.write_fw_u32(rn_aux_va, 2)?;

        // Seed GlobalBank[0] (render) at `+0x00` and GlobalBank[1] (compute) at `+0x40`.
        let total_4k_pages = num_buffers * (pages_per_buf as u32);
        let encode_global_bank = |dir_va: u64, tbl_va: u64| -> [u8; 0x40] {
            let mut b = [0u8; 0x40];
            crate::fw::put_u32(&mut b, 0x00, (dir_va >> 7) as u32);
            crate::fw::put_u32(&mut b, 0x0c, total_4k_pages);
            crate::fw::put_u32(&mut b, 0x10, total_4k_pages);
            crate::fw::put_u32(&mut b, 0x14, 0x0010_0000);
            crate::fw::put_u32(&mut b, 0x20, (tbl_va >> 6) as u32);
            crate::fw::put_u32(&mut b, 0x24, 0x0040_0000 | ((tbl_va >> 38) as u32));
            crate::fw::put_u32(&mut b, 0x28, num_buffers);
            crate::fw::put_u32(&mut b, 0x38, num_buffers);
            b
        };
        let rn_bank = encode_global_bank(rn_dir_va, rn_tbl_va);
        let cp_bank = encode_global_bank(cp_dir_va, cp_tbl_va);
        fw.write_fw_bytes(global_bank_va, &rn_bank)?;
        fw.write_fw_bytes(global_bank_va + 0x40, &cp_bank)?;
        dsb_sy();

        *shared_guard = Some(
            SharedComputeBacking::new(
                cp_dir_va,
                cp_tbl_va,
                cp_state_va,
                cp_support_va,
                cp_aux_va,
                num_buffers,
                spans,
                KVec::new(),
                pages_store,
            )
            .with_render_bank(rn_dir_va, rn_tbl_va, rn_support_va, rn_aux_va),
        );
    }

    let backing = shared_guard.as_ref().ok_or(ENOMEM)?;
    if vm.claim_device_shared_operand_map() {
        for (va, phys, writable) in backing.spans.iter() {
            vm.map_existing_kernel_pages(*va, phys, *writable)?;
        }
    }
    Ok(DeviceSharedOperandHandles {
        directory_va: backing.directory_va,
        table_va: backing.table_va,
        state_va: backing.state_va,
        support_va: backing.support_va,
        aux_va: backing.aux_va,
        render_directory_va: backing.render_directory_va,
        render_table_va: backing.render_table_va,
        render_support_va: backing.render_support_va,
        render_aux_va: backing.render_aux_va,
        num_buffers: backing.num_buffers,
    })
}
