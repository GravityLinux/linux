// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Serialized host-to-firmware Control Channel (`ChannelIndex::Control`,
//! 64-byte TX entries) with bounded retirement checks and RX draining.

use kernel::prelude::*;

use crate::{
    channel::{
        ChannelDesc,
        CursorBacking,
        OuterTxChannel,
        RingCursors, //
    },
    driver::SgxIoMem,
    fw::{
        control::EngineMaintenanceMsg,
        proto::{
            layout,
            Stage, //
        }, //
    },
    mem::FirmwareMemory,
    pgtable::FirmwarePageTables, //
};

/// Serialized control-channel (`ChannelIndex::Control`) ring controller.
#[derive(Copy, Clone, Debug)]
pub(crate) struct ControlChannel {
    tx: OuterTxChannel,
    ring_va: u64,
}

impl ControlChannel {
    /// Wrap a decoded [`ChannelDesc`] for `ChannelIndex::Control`.
    pub(crate) const fn ring_va(&self) -> u64 {
        self.ring_va
    }

    pub(crate) const fn new(desc: ChannelDesc) -> Self {
        Self {
            tx: OuterTxChannel::new(desc, layout::CONTROL_ENTRY_SIZE),
            ring_va: desc.ring,
        }
    }

    /// Wrap a decoded [`ChannelDesc`] with an explicit cursor backing (e.g. SGX MMIO on `G16G`).
    pub(crate) const fn with_backing(desc: ChannelDesc, backing: CursorBacking) -> Self {
        Self {
            tx: OuterTxChannel::with_backing(desc, backing, layout::CONTROL_ENTRY_SIZE),
            ring_va: desc.ring,
        }
    }

    #[inline]
    pub(crate) const fn desc(&self) -> ChannelDesc {
        self.tx.desc()
    }

    /// Resolve and cache direct CPU pointers for RAM-backed control-ring cursors.
    pub(crate) fn cache_ptrs(&mut self, mem: &FirmwareMemory, pt: &FirmwarePageTables) {
        self.tx.cache_ptrs(mem, pt);
    }

    /// Read the current `[read, done, producer]` cursors on the control ring.
    pub(crate) fn cursors(
        &self,
        mem: &FirmwareMemory,
        pt: &FirmwarePageTables,
    ) -> Result<RingCursors> {
        self.cursors_with_sgx(mem, pt, None)
    }

    /// Read control-ring cursors using optional SGX MMIO backing.
    pub(crate) fn cursors_with_sgx(
        &self,
        mem: &FirmwareMemory,
        pt: &FirmwarePageTables,
        sgx_io: Option<&SgxIoMem<'_>>,
    ) -> Result<RingCursors> {
        self.tx.read_cursors_with_sgx(mem, pt, sgx_io)
    }

    /// Returns `true` when both firmware cursors and producer have converged to `target`.
    pub(crate) fn is_retired(
        &self,
        mem: &FirmwareMemory,
        pt: &FirmwarePageTables,
        target: u32,
    ) -> Result<bool> {
        self.is_retired_with_sgx(mem, pt, None, target)
    }

    /// Returns `true` when control-ring cursors (with optional SGX MMIO backing) converged.
    pub(crate) fn is_retired_with_sgx(
        &self,
        mem: &FirmwareMemory,
        pt: &FirmwarePageTables,
        sgx_io: Option<&SgxIoMem<'_>>,
        target: u32,
    ) -> Result<bool> {
        let c = self.cursors_with_sgx(mem, pt, sgx_io)?;
        Ok(c.read == target && c.done == target && c.producer == target)
    }

    /// Publish one 64-byte control message and return the new producer cursor.
    pub(crate) fn publish(
        &self,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
        record: &[u8; layout::CONTROL_ENTRY_SIZE],
    ) -> Result<u32> {
        self.publish_with_sgx(mem, pt, None, record)
    }

    /// Publish one 64-byte control message using optional SGX MMIO cursor backing.
    pub(crate) fn publish_with_sgx(
        &self,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
        sgx_io: Option<&SgxIoMem<'_>>,
        record: &[u8; layout::CONTROL_ENTRY_SIZE],
    ) -> Result<u32> {
        self.tx.push_entry_with_sgx(mem, pt, sgx_io, record)
    }

    /// Publish one 64-byte control message using optional SGX MMIO cursor backing,
    /// returning `(next_producer, cursors_before)`.
    pub(crate) fn publish_with_cursors(
        &self,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
        sgx_io: Option<&SgxIoMem<'_>>,
        record: &[u8; layout::CONTROL_ENTRY_SIZE],
    ) -> Result<(u32, RingCursors)> {
        self.tx.push_entry_with_cursors(mem, pt, sgx_io, record)
    }

    /// Publish the 6 opening `EngineMaintenance` (`0x1b`) synchronization
    /// commands (3 stages × phases `1..=2`) required during `G16S`/`G16C` boot.
    pub(crate) fn publish_opening_maintenance(
        &self,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
    ) -> Result<u32> {
        let mut batch = [[0u8; layout::CONTROL_ENTRY_SIZE]; 6];
        let stages = [Stage::Tiling, Stage::Fragment, Stage::Compute];
        let mut idx = 0usize;
        for stage in stages {
            for phase in 1..=2u32 {
                let msg = EngineMaintenanceMsg::new(stage, phase).map_err(|_| EINVAL)?;
                batch[idx] = *msg.as_bytes();
                idx += 1;
            }
        }
        self.tx.push_batch(mem, pt, &batch)
    }
}
