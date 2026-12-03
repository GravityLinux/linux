// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Unified submission transport layer isolating the two Apple AGX firmware
//! submission models:
//! - [`scheduled_compute`] & [`scheduled_render`]: Scheduled `WorkRecord` +
//!   hardware `EventGrid` (`G16S`/`G16C`/`G17P`/`G17G`), driven 100% by
//!   [`crate::hw::ScheduledProfile`] and [`crate::hw::ScheduledCodec`].
//! - [`microseq`]: Unified Microsequence bytecode + `WaitBarrier`/`InitBM` +
//!   wrapping 32-bit stamps (`G13`/`G14` M1/M2 & `G16G` Base M4), driven by
//!   [`crate::hw::MicroseqProfile`].

pub(crate) mod microseq;
pub(crate) mod scheduled_compute;
pub(crate) mod scheduled_render;

use kernel::prelude::*;

use crate::{
    boot::FirmwareSession,
    fw::{
        proto::{
            layout,
            Stage, //
        },
        queue::QueueParameters,
        work::GridDependency, //
    }, //
};

pub(crate) use microseq::{
    poll_microseq_flight,
    stage_and_kick_microseq_compute,
    stage_and_kick_microseq_render,
    MicroseqComputeKickInput,
    MicroseqQueueStorage,
    MicroseqRenderKickInput, //
};
pub(crate) use scheduled_compute::{
    ensure_vm_operand_pool,
    poll_compute_flight_no_rx,
    stage_and_kick_compute,
    ComputeKickInput,
    ComputeWorkSlot,
    QueueStorage, //
};
pub(crate) use scheduled_render::{
    ensure_vm_render_pools,
    poll_render_flight_no_rx,
    stage_and_kick_render,
    RenderKickInput,
    RenderQueueStorage,
    RenderWorkSlot, //
};

/// Cross-stage dependency token shared across both submission backends.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum DepToken {
    /// Hardware event-grid `(grid, milestone)` dependency (Scheduled chips).
    Grid(GridDependency),
    /// Firmware stamp `(fw_stamp_va, value, event_slot, stage)` barrier (Microsequence chips).
    Stamp {
        fw_stamp_va: u64,
        value: u32,
        event_slot: u32,
        stage: Stage,
        has_fw_user_ts: bool,
    },
}

impl DepToken {
    /// Extract a [`GridDependency`] if this token belongs to the Scheduled backend.
    #[inline]
    pub(crate) const fn as_grid(self) -> Option<GridDependency> {
        match self {
            Self::Grid(g) => Some(g),
            Self::Stamp { .. } => None,
        }
    }
}

/// Default `ctx0` low-VA alias base for the 64 GiB dynamic descriptor arena.
const DEFAULT_CTX0_ALIAS_BASE: u64 = 0x70_0000_0000;

/// Translate a firmware VA inside the 64 GiB dynamic descriptor arena into its
/// matching `ctx0` low-VA alias (`alias_base + (fw_va - FW_DESCRIPTOR_WINDOW_BASE)`).
#[inline]
pub(crate) fn fw_va_to_ctx0_alias(fw: &FirmwareSession, fw_va: u64) -> Result<u64> {
    let alias_base = fw.chip().uat.ctx0_alias_base.unwrap_or(DEFAULT_CTX0_ALIAS_BASE);
    let delta = fw_va
        .checked_sub(layout::FW_DESCRIPTOR_WINDOW_BASE)
        .ok_or(EINVAL)?;
    if delta >= layout::FW_DESCRIPTOR_WINDOW_SIZE {
        return Err(EINVAL);
    }
    alias_base.checked_add(delta).ok_or(EINVAL)
}

/// Encode and write a scheduled `QueueRecord` at `queue_va` via the chip's [`crate::hw::ScheduledCodec`].
pub(crate) fn write_queue_record_for_abi(
    fw: &mut FirmwareSession,
    queue_va: u64,
    qparams: QueueParameters,
) -> Result {
    let prof = fw.chip().scheduled_profile().ok_or(EINVAL)?;
    let mut buf = [0u8; 0xb0];
    let len = (prof.codec.encode_queue_record)(qparams, &mut buf).map_err(|_| EINVAL)?;
    fw.write_fw_bytes(queue_va, &buf[..len])
}

/// Encode and write a scheduled `QueuePointers` record at `pointers_va` via the chip's [`crate::hw::ScheduledCodec`].
pub(crate) fn write_queue_pointers_for_abi(
    fw: &mut FirmwareSession,
    pointers_va: u64,
) -> Result {
    let prof = fw.chip().scheduled_profile().ok_or(EINVAL)?;
    let mut buf = [0u8; 0x80];
    let len = (prof.codec.encode_queue_pointers)(&mut buf).map_err(|_| EINVAL)?;
    fw.write_fw_bytes(pointers_va, &buf[..len])
}
