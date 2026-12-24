// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Per-VM 3D render memory pools:
//! - [`operand::RenderOperandPool`]: shader operand pool (`OperandPoolSpec`)
//! - [`tvb::TvbPool`]: Parameter Buffer / TVB manager (`TvbSpec`)
//! - [`scratch::RenderScratchCache`]: render scratch + rotating tilemap/TPC cache (`ScratchSpec`)

pub(crate) mod operand;
pub(crate) mod scratch;
pub(crate) mod shrinker;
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

/// One lazily allocated per-flight native-mesh `0x1ca48` payload aperture.
struct MeshPayloadSlot {
    va: u64,
    in_use: bool,
}

/// Bundle of all lazily initialized per-VM 3D render pools.
pub(crate) struct VmRenderPools {
    pub(crate) operand: RenderOperandPool,
    pub(crate) tvb: Option<TvbPool>,
    pub(crate) scratch: RenderScratchCache,
    /// Per-in-flight leased native-mesh `0x1ca48` object payload apertures.
    mesh_payloads: KVec<MeshPayloadSlot>,
    /// [`crate::hw::ChipConfig::evictable_backing`]: the shrinker may drop the
    /// backing of cached scratch and mesh payloads while the VM is idle.
    evictable_backing: bool,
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
        let evictable_backing = fw.chip().evictable_backing;
        let scratch = match RenderScratchCache::create(vm, fw.chip().scratch, evictable_backing) {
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
            evictable_backing,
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

    /// Exclusively lease a per-flight native-mesh `0x1ca48` payload aperture
    /// inside `vm`'s kernel window. Fresh slots are allocated zeroed
    /// (`__GFP_ZERO`) for cross-VM isolation and reused within the same VM once
    /// both TA and fragment stages of the prior flight have retired.
    pub(crate) fn acquire_mesh_payload(
        &mut self,
        dev: &Device<Bound>,
        vm: &Vm<'_>,
        spec: crate::hw::NativeMeshSpec,
    ) -> Result<(u16, u64)> {
        if let Some((idx, slot)) = self
            .mesh_payloads
            .iter_mut()
            .enumerate()
            .find(|(_, s)| !s.in_use)
        {
            slot.in_use = true;
            return Ok((idx as u16, slot.va));
        }
        let idx = u16::try_from(self.mesh_payloads.len()).map_err(|_| ENOMEM)?;
        self.mesh_payloads.reserve(1, GFP_KERNEL)?;
        let va = if spec.use_compact_va {
            let v = vm.alloc_compact_va(spec.payload_size as u64, spec.payload_align)?;
            if let Err(e) =
                vm.alloc_and_map_zeroed_render_region(v, spec.payload_size, self.evictable_backing)
            {
                vm.free_compact_va(v, spec.payload_size as u64);
                return Err(e);
            }
            v
        } else {
            let v = vm.alloc_kernel_va(spec.payload_size as u64, spec.payload_align)?;
            if let Err(e) = vm.alloc_and_map_zeroed_kernel_region(
                dev,
                v,
                spec.payload_size,
                self.evictable_backing,
            ) {
                vm.free_kernel_va(v, spec.payload_size as u64);
                return Err(e);
            }
            v
        };
        let _ = self
            .mesh_payloads
            .push_within_capacity(MeshPayloadSlot { va, in_use: true });
        Ok((idx, va))
    }

    /// Release a previously leased per-flight native-mesh payload slot back to
    /// the VM's idle reuse pool once its render flight retires or rolls back.
    pub(crate) fn release_mesh_payload(&mut self, slot_idx: u16) {
        if let Some(slot) = self.mesh_payloads.get_mut(usize::from(slot_idx)) {
            slot.in_use = false;
        }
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
