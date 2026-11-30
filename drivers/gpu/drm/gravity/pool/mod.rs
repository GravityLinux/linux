// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Per-VM 3D render memory pools:
//! - [`operand::RenderOperandPool`]: shader operand pool (`OperandPoolSpec`)
//! - [`tvb::TvbPool`]: Parameter Buffer / TVB manager (`TvbSpec`)
//! - [`scratch::RenderScratchCache`]: render scratch + rotating tilemap/TPC cache (`ScratchSpec`)

pub(crate) mod operand;
pub(crate) mod scratch;
pub(crate) mod tvb;

use kernel::{
    device::{
        Bound,
        Device, //
    },
    prelude::*, //
};

use crate::{
    boot::FirmwareSession,
    fw::render::RenderGeometry,
    mmu::{
        MmuSlots,
        Vm, //
    }, //
};

use self::{
    operand::RenderOperandPool,
    scratch::{
        RenderScratchCache,
        ScratchBinding, //
    },
    tvb::TvbPool,
};

/// Bundle of all lazily initialized per-VM 3D render pools.
pub(crate) struct VmRenderPools {
    pub(crate) operand: RenderOperandPool,
    pub(crate) tvb: TvbPool,
    pub(crate) scratch: RenderScratchCache,
}

impl VmRenderPools {
    /// Lazily allocate and initialize render operand, TVB/PB, and fixed scratch
    /// pools for `vm` on its first 3D render submission.
    pub(crate) fn create(
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        asid: u16,
        fw: &mut FirmwareSession,
    ) -> Result<Self> {
        let operand = RenderOperandPool::create(dev, slots, vm, asid, fw)?;
        let mut tvb = match TvbPool::create(dev, slots, vm, asid, fw) {
            Ok(t) => t,
            Err(e) => {
                operand.release(slots, fw);
                return Err(e);
            }
        };
        let scratch = match RenderScratchCache::create(vm, fw.chip().scratch) {
            Ok(s) => s,
            Err(e) => {
                tvb.release(slots, fw);
                operand.release(slots, fw);
                return Err(e);
            }
        };
        Ok(Self {
            operand,
            tvb,
            scratch,
        })
    }

    /// Release hardware PB slot, operand bank leases, and all firmware DMA +
    /// `fw_arena` allocations when the owning VM drops.
    pub(crate) fn release(&mut self, slots: &MmuSlots, fw: &mut FirmwareSession) {
        self.tvb.release(slots, fw);
        self.operand.release(slots, fw);
    }

    /// Obtain the rotating tilemap/heapmeta/layermeta/TPC binding for `geom`.
    pub(crate) fn acquire_scratch(
        &mut self,
        vm: &Vm<'_>,
        geom: &RenderGeometry,
    ) -> Result<ScratchBinding> {
        self.scratch.acquire(vm, geom)
    }

    /// Release an acquired rotating scratch slot once its render flight retires.
    pub(crate) fn release_scratch(&mut self, ring_va: u64, slot_idx: u8) {
        self.scratch.release(ring_va, slot_idx);
    }
}
