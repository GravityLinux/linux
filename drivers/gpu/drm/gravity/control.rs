// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Serialized host-to-firmware Control Channel (`ChannelIndex::Control`,
//! 64-byte TX entries) with bounded retirement checks and RX draining.

use kernel::prelude::*;

use crate::{
    channel::{
        ChannelDesc,
        OuterTxChannel,
        RingCursors, //
    },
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
}

impl ControlChannel {
    /// Wrap a decoded [`ChannelDesc`] for `ChannelIndex::Control`.
    pub(crate) const fn new(desc: ChannelDesc) -> Self {
        Self {
            tx: OuterTxChannel::new(desc, layout::CONTROL_ENTRY_SIZE),
        }
    }

    #[inline]
    pub(crate) const fn desc(&self) -> ChannelDesc {
        self.tx.desc()
    }

    /// Read the current `[read, done, producer]` cursors on the control ring.
    pub(crate) fn cursors(
        &self,
        mem: &FirmwareMemory,
        pt: &FirmwarePageTables,
    ) -> Result<RingCursors> {
        self.tx.read_cursors(mem, pt)
    }

    /// Returns `true` when both firmware cursors and producer have converged to `target`.
    pub(crate) fn is_retired(
        &self,
        mem: &FirmwareMemory,
        pt: &FirmwarePageTables,
        target: u32,
    ) -> Result<bool> {
        let c = self.cursors(mem, pt)?;
        Ok(c.read == target && c.done == target && c.producer == target)
    }

    /// Publish one 64-byte control message and return the new producer cursor.
    pub(crate) fn publish(
        &self,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
        record: &[u8; layout::CONTROL_ENTRY_SIZE],
    ) -> Result<u32> {
        self.tx.push_entry(mem, pt, record)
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
