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
    pub(crate) tvb: Option<TvbPool>,
    pub(crate) scratch: RenderScratchCache,
    /// Native-mesh object payload regions, one per render queue (keyed by TA grid).
    pub(crate) mesh_payloads: KVec<(u8, u64)>,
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
        let mut operand = RenderOperandPool::create(dev, slots, vm, asid, fw)?;
        let mut tvb = match TvbPool::create(dev, slots, vm, asid, fw) {
            Ok(t) => t,
            Err(e) => {
                operand.unmap_upper_render(vm, fw);
                operand.release(slots, fw);
                return Err(e);
            }
        };
        let scratch = match RenderScratchCache::create(vm, fw.chip().scratch) {
            Ok(s) => s,
            Err(e) => {
                tvb.detach_from_vm(vm, slots, fw, Some(vm.sgx()));
                operand.unmap_upper_render(vm, fw);
                operand.release(slots, fw);
                return Err(e);
            }
        };
        Ok(Self {
            operand,
            tvb: Some(tvb),
            scratch,
            mesh_payloads: KVec::new(),
        })
    }

    /// Borrow the active [`TvbPool`] (returns `EINVAL` if detached).
    #[inline]
    pub(crate) fn tvb(&self) -> Result<&TvbPool> {
        self.tvb.as_ref().ok_or(EINVAL)
    }

    /// Mutably borrow the active [`TvbPool`] (returns `EINVAL` if detached).
    #[inline]
    pub(crate) fn tvb_mut(&mut self) -> Result<&mut TvbPool> {
        self.tvb.as_mut().ok_or(EINVAL)
    }

    /// Detach a compact TVB pool on ASID eviction so another VM inheriting `asid`
    /// can cleanly reattach the cached firmware `PBState[pb_slot]`.
    pub(crate) fn detach_compact_tvb(
        &mut self,
        vm: &Vm<'_>,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        sgx_io: Option<&crate::driver::SgxIoMem<'_>>,
    ) {
        self.operand.detach_for_asid(slots);
        if matches!(fw.chip().tvb, crate::hw::TvbSpec::Compact(_)) {
            if let Some(mut tvb) = self.tvb.take() {
                tvb.detach_from_vm(vm, slots, fw, sgx_io);
            }
        }
    }

    /// Ensure this VM has a [`TvbPool`] bound to `asid`, detaching any stale
    /// compact TVB bound to an evicted ASID and reattaching/creating one for `asid`.
    pub(crate) fn ensure_tvb_for_asid(
        &mut self,
        dev: &Device<Bound>,
        slots: &MmuSlots,
        vm: &Vm<'_>,
        asid: u16,
        fw: &mut FirmwareSession,
    ) -> Result {
        self.operand.attach_for_asid(dev, slots, asid, fw)?;
        if let Some(ref tvb) = self.tvb {
            if !matches!(fw.chip().tvb, crate::hw::TvbSpec::Compact(_)) || tvb.bound_asid == asid {
                return Ok(());
            }
            if let Some(mut old) = self.tvb.take() {
                old.detach_from_vm(vm, slots, fw, Some(vm.sgx()));
            }
        }
        self.tvb = Some(TvbPool::create(dev, slots, vm, asid, fw)?);
        Ok(())
    }

    /// Release hardware PB slot, operand bank leases, and all firmware DMA +
    /// `fw_arena` allocations when the owning VM drops.
    pub(crate) fn release(
        &mut self,
        slots: &MmuSlots,
        fw: &mut FirmwareSession,
        sgx_io: Option<&crate::driver::SgxIoMem<'_>>,
    ) {
        if let Some(mut tvb) = self.tvb.take() {
            tvb.release(slots, fw, sgx_io);
        }
        self.operand.release(slots, fw);
    }

    /// Object payload region for the render queue owning `ta_grid`, mapped zeroed
    /// into `vm`'s kernel window on first use and kept for the VM's lifetime.
    pub(crate) fn mesh_payload_va(
        &mut self,
        dev: &Device<Bound>,
        vm: &Vm<'_>,
        ta_grid: u8,
        spec: crate::hw::NativeMeshSpec,
    ) -> Result<u64> {
        if let Some(&(_, va)) = self.mesh_payloads.iter().find(|(g, _)| *g == ta_grid) {
            return Ok(va);
        }
        let va = vm.alloc_kernel_va(spec.payload_size as u64, spec.payload_align)?;
        vm.alloc_and_map_kernel_region(dev, va, spec.payload_size, None)?;
        self.mesh_payloads.push((ta_grid, va), GFP_KERNEL)?;
        Ok(va)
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
