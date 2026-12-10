// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Per-VM 3D render shader operand pool (`FList`) parameterized cleanly by
//! [`crate::hw::OperandPoolSpec`] across all 5 Apple AGX families:
//! - `None` (M1/M2 `G13`/`G14`)
//! - `DirectFList` (Base M4 `G16G`)
//! - `BankedFList` (`G16S`/`G16C` with `0x20` ctrl handshake, `G17P` direct bank init)
//! - `SharedComputeAndUpperRender` (M5 `G17G`)

use kernel::{
    device::{
        Bound,
        Device, //
    },
    prelude::*, //
};

use crate::{
    boot::FirmwareSession,
    fw::{
        control::OperandPoolRequest,
        put_u64,
        render::{
            OperandSupportDirectFList,
            OPERAND_TABLE_SIZE, //
        },
        FwPtr, //
    },
    hw::{
        regs::uat,
        OperandBankFormat,
        OperandPoolSpec,
        OperandStageSpec, //
    },
    mmu::{
        MmuSlots,
        Vm, //
    }, //
};

/// Per-VM render operand pool metadata.
#[derive(Copy, Clone, Debug)]
pub(crate) struct RenderOperandPool {
    #[expect(dead_code)]
    pub(crate) directory_va: u64,
    #[expect(dead_code)]
    pub(crate) table_va: u64,
    pub(crate) support_va: u64,
    pub(crate) aux_va: u64,
    #[expect(dead_code)]
    pub(crate) num_buffers: u32,
    pub(crate) operand_bank: u32,
    pub(crate) owns_operand_bank: bool,
    pub(crate) last_asid: u16,
}

impl RenderOperandPool {
    /// Allocate and register a per-VM render operand pool according to `fw.chip().operand_pool`.
    pub(crate) fn create(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        asid: u16,
        fw: &mut FirmwareSession,
    ) -> Result<Self> {
        let (stage_spec, bank_fmt, direct_slot_range, upper_render): (
            OperandStageSpec,
            Option<OperandBankFormat>,
            Option<(u32, u32)>,
            bool,
        ) = match fw.chip().operand_pool {
            OperandPoolSpec::None => {
                return Ok(Self {
                    directory_va: 0,
                    table_va: 0,
                    support_va: 0,
                    aux_va: 0,
                    num_buffers: 0,
                    operand_bank: 0,
                    owns_operand_bank: false,
                    last_asid: asid,
                });
            }
            OperandPoolSpec::DirectFList {
                slot_start,
                slot_end,
                render,
                ..
            } => (render, None, Some((slot_start, slot_end)), false),
            OperandPoolSpec::BankedFList {
                bank_format,
                render,
                ..
            } => (render, Some(bank_format), None, false),
            OperandPoolSpec::SharedComputeAndUpperRender { render, .. } => {
                (render, Some(OperandBankFormat::G17GBankTable), None, true)
            }
        };

        let page = uat::PAGE_SIZE;
        let num_bufs = stage_spec.alloc_buffers;
        let buf_size = stage_spec.buffer_size;
        let buf_stride = stage_spec.buffer_stride;
        let dir_size = stage_spec.directory_size;
        let table_size = OPERAND_TABLE_SIZE as usize;
        let pages_per_buf = buf_size / 0x1000;

        let (directory_va, table_va, first_buf_va) = if upper_render {
            // Upper-root render operand layout (`ttb1`): fixed ctx0-band VAs addressed
            // with the upper-root selection bit (`1 << 42`).
            let base = fw.chip().uat.ctx0_alias_base.ok_or(EINVAL)?
                + stage_spec.fixed_vm_offset.unwrap_or(0);
            let dir = base;
            let tbl = dir + (dir_size as u64) + 0x8000;
            let bufs = tbl + 0x1_8000;
            (dir, tbl, bufs)
        } else {
            let total_span = (dir_size as u64)
                + (table_size as u64)
                + u64::from(num_bufs) * buf_stride;
            let dir = match stage_spec.fixed_vm_offset {
                Some(off) => vm.alloc_kernel_va_fixed(off, total_span)?,
                None => vm.alloc_kernel_va(total_span, dir_size as u64)?,
            };
            let tbl = dir + (dir_size as u64);
            let bufs = tbl + (table_size as u64);
            (dir, tbl, bufs)
        };

        let dir_populated_bytes =
            ((num_bufs as usize) * pages_per_buf * 8 + (page - 1)) & !(page - 1);
        let mut dir_bytes = KVVec::new();
        dir_bytes.extend_with(dir_populated_bytes, 0, GFP_KERNEL)?;

        let mut table_bytes = KVVec::new();
        table_bytes.extend_with(page, 0, GFP_KERNEL)?;

        let va_root_bit = if upper_render {
            uat::G17G_UPPER_ROOT_BIT
        } else {
            0
        };
        for i in 0..(num_bufs as usize) {
            let buf_va = va_root_bit | (first_buf_va + (i as u64) * buf_stride);
            let ent = crate::fw::render::OperandTableEntry::new(buf_va | stage_spec.table_flag);
            table_bytes[i * 0x40..i * 0x40 + 0x40]
                .copy_from_slice(crate::fw::WireStruct::wire_as_bytes(&ent));
            for pg in 0..pages_per_buf {
                let entry_off = (i * pages_per_buf + pg) * 8;
                put_u64(&mut dir_bytes, entry_off, buf_va + (pg as u64) * 0x1000);
            }
        }

        let is_banked_flist = !upper_render && bank_fmt.is_some();
        let uses_bank_table = bank_fmt.is_some();
        let total_4k_pages = num_bufs * (pages_per_buf as u32);
        if upper_render {
            if stage_spec.repeat_directory {
                vm.alloc_and_map_upper_region_tiled(directory_va, dir_size, &dir_bytes, true, false)?;
            } else {
                vm.alloc_and_map_upper_region(directory_va, dir_size, Some(&dir_bytes), true, false)?;
            }
            vm.alloc_and_map_upper_region(table_va, page, Some(&table_bytes), true, false)?;
            for i in 0..(num_bufs as usize) {
                let buf_va = first_buf_va + (i as u64) * buf_stride;
                vm.alloc_and_map_upper_region(buf_va, buf_size, None, true, false)?;
            }
            // Immutable VDM Stream Terminate (`0xc000_0000`) immediately below `table_va`
            // for parameter-buffer drains.
            let mut empty_vdm = [0u8; 4];
            empty_vdm.copy_from_slice(&0xc000_0000u32.to_le_bytes());
            vm.alloc_and_map_upper_region(
                table_va - (page as u64),
                page,
                Some(&empty_vdm),
                false,
                true,
            )?;
        } else {
            if is_banked_flist {
                vm.alloc_and_map_kernel_region_tiled(dev, directory_va, dir_size, &dir_bytes)?;
            } else {
                vm.alloc_and_map_kernel_region(dev, directory_va, dir_size, Some(&dir_bytes))?;
            }
            vm.alloc_and_map_kernel_region(dev, table_va, table_size, Some(&table_bytes))?;
            for i in 0..(num_bufs as usize) {
                let buf_va = first_buf_va + (i as u64) * buf_stride;
                vm.alloc_and_map_kernel_region(dev, buf_va, buf_size, None)?;
            }
        }

        let (operand_bank, owns_operand_bank, direct_flist_slot, bank_already_live) =
            if let Some((slot_start, slot_end)) = direct_slot_range {
                let max_slots = slot_end.saturating_sub(slot_start);
                let bank = slots.operand_banks().lock().alloc_below(max_slots)?;
                (bank, true, Some(slot_start + bank), false)
            } else if uses_bank_table {
                let (bank, reused) =
                    slots.alloc_operand_bank_tagged(directory_va, total_4k_pages)?;
                (bank, true, None, reused)
            } else {
                (slots.operand_banks().lock().alloc()?, true, None, false)
            };

        let support_va = match slots.alloc_fw_va(page as u64, page as u64) {
            Ok(va) => va,
            Err(e) => {
                if owns_operand_bank {
                    let _ = slots.operand_banks().lock().free(operand_bank);
                }
                return Err(e);
            }
        };
        let aux_va = match slots.alloc_fw_va(page as u64, page as u64) {
            Ok(va) => va,
            Err(e) => {
                let _ = slots.free_fw_va(support_va, page as u64);
                if owns_operand_bank {
                    let _ = slots.operand_banks().lock().free(operand_bank);
                }
                return Err(e);
            }
        };
        let cleanup = |slots: &MmuSlots, fw: &mut FirmwareSession| {
            fw.unmap_and_free_fw(support_va, page);
            fw.unmap_and_free_fw(aux_va, page);
            let _ = slots.free_fw_va(support_va, page as u64);
            let _ = slots.free_fw_va(aux_va, page as u64);
            if owns_operand_bank {
                let _ = slots.operand_banks().lock().free(operand_bank);
            }
        };
        if let Err(e) = fw.alloc_and_map_fw(dev, support_va, page, uat::PTE_FW_SHARED_RW) {
            cleanup(slots, fw);
            return Err(e);
        }
        if let Err(e) = fw.alloc_and_map_fw(dev, aux_va, page, uat::PTE_FW_SHARED_RW) {
            cleanup(slots, fw);
            return Err(e);
        }
        if upper_render {
            if let Err(e) = fw.write_fw_u64(aux_va, 2) {
                cleanup(slots, fw);
                return Err(e);
            }
        }

        if let Some(flist_slot) = direct_flist_slot {
            let total_4k_pages = num_bufs * (pages_per_buf as u32);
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
            sup.table = table_va.into();
            sup.entries_bytes = (num_bufs * 8).into();
            sup.auxiliary = FwPtr::from_va(aux_va);
            if let Err(e) = fw.write_fw_u32(aux_va, 0) {
                cleanup(slots, fw);
                return Err(e);
            }
            return Ok(Self {
                directory_va,
                table_va,
                support_va,
                aux_va,
                num_buffers: num_bufs,
                operand_bank,
                owns_operand_bank,
                last_asid: asid,
            });
        }

        if uses_bank_table && !bank_already_live {
            let Some(bank_format) = bank_fmt else {
                cleanup(slots, fw);
                return Err(EINVAL);
            };
            if let Err(e) = fw.init_operand_bank(
                bank_format,
                operand_bank,
                directory_va,
                stage_spec.initial_registered,
            ) {
                cleanup(slots, fw);
                return Err(e);
            }
        }

        let Some(prof) = fw.chip().scheduled_profile() else {
            cleanup(slots, fw);
            return Err(EINVAL);
        };
        let support_registered = if bank_already_live {
            num_bufs
        } else {
            stage_spec.initial_registered
        };
        let support_bytes = match (prof.codec.encode_render_operand_support)(
            operand_bank,
            directory_va,
            table_va,
            aux_va,
            num_bufs,
            support_registered,
        ) {
            Ok(b) => b,
            Err(_) => {
                cleanup(slots, fw);
                return Err(EINVAL);
            }
        };
        if let Err(e) = fw.write_fw_bytes(support_va, &support_bytes) {
            cleanup(slots, fw);
            return Err(e);
        }

        if !bank_already_live
            && stage_spec.needs_ctrl_registration
            && num_bufs > stage_spec.initial_registered
        {
            let added = num_bufs - stage_spec.initial_registered;
            let (req, expected) = match OperandPoolRequest::prepare(
                u32::from(asid),
                support_va,
                table_va,
                stage_spec.initial_registered,
                added,
                operand_bank,
                0,
            ) {
                Ok(pair) => pair,
                Err(_) => {
                    cleanup(slots, fw);
                    return Err(EINVAL);
                }
            };
            if let Err(e) = fw.register_operand_pool_sync(&req, &expected) {
                cleanup(slots, fw);
                return Err(e);
            }
        }
        if uses_bank_table && !bank_already_live {
            slots.mark_operand_bank_tag(operand_bank, directory_va, total_4k_pages);
        }

        Ok(Self {
            directory_va,
            table_va,
            support_va,
            aux_va,
            num_buffers: num_bufs,
            operand_bank,
            owns_operand_bank,
            last_asid: asid,
        })
    }

    /// Record the VM's current active ASID.
    pub(crate) fn bind_asid(&mut self, asid: u16) {
        self.last_asid = asid;
    }

    /// Release the hardware operand bank lease and reclaim firmware support/aux
    /// DMA backing + `fw_arena` VAs when the owning VM drops.
    pub(crate) fn release(&self, slots: &MmuSlots, fw: &mut FirmwareSession) {
        if self.support_va != 0 {
            fw.unmap_and_free_fw(self.support_va, uat::PAGE_SIZE);
            let _ = slots.free_fw_va(self.support_va, uat::PAGE_SIZE as u64);
        }
        if self.aux_va != 0 {
            fw.unmap_and_free_fw(self.aux_va, uat::PAGE_SIZE);
            let _ = slots.free_fw_va(self.aux_va, uat::PAGE_SIZE as u64);
        }
        if self.owns_operand_bank {
            let _ = slots.operand_banks().lock().free(self.operand_bank);
        }
    }
}
