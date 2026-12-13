// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! In-flight GPU work tracking, hardware-to-userspace timestamp writeback,
//! and 3-part completion / quiescence / retirement accounting across both
//! Scheduled (`G16S`/`G16C`/`G17P`/`G17G`) and Microsequence (`G13`/`G14`/`G16G`)
//! backends.

use kernel::{
    drm::gem::{
        shmem,
        BaseObject, //
    },
    io::{
        Io,
        IoBase, //
    },
    prelude::*,
    sync::{
        aref::ARef,
        Arc, //
    }, //
};

use crate::{
    boot::TimestampAlias,
    gem::{
        Bo,
        BoData, //
    },
    hw::ScheduledCompletionMode,
    mem::CachedFwPtr, //
};

/// One userspace timestamp destination resolved from a `DRM_IOCTL_ASAHI_GEM_BIND_OBJECT`
/// timestamp handle + byte offset, backed by a persistent kernel `vmap` (and an
/// optional direct firmware-aperture alias on `TimestampSpec::FirmwareAperture`
/// chips so firmware writes timestamps without stalling the pipeline).
#[derive(Clone)]
pub(crate) struct BoundTimestamp {
    pub(crate) vmap: Arc<shmem::VMapOwned<BoData, 0>>,
    pub(crate) byte_offset: u64,
    pub(crate) fw_va: Option<u64>,
    pub(crate) fw_alias: Option<Arc<TimestampAlias>>,
}

impl BoundTimestamp {
    /// Write a 64-bit hardware timestamp into the cached shmem BO mapping at `byte_offset`.
    pub(crate) fn write_u64(&self, value: u64) -> Result {
        let off = usize::try_from(self.byte_offset).map_err(|_| EINVAL)?;
        let end = off.checked_add(8).ok_or(EINVAL)?;
        if end > self.vmap.owner().size() {
            return Err(EINVAL);
        }
        self.vmap.as_view().try_write(off, value)?;
        // Ensure timestamp store is visible to coherent GPU shaders (e.g.
        // vkCmdCopyQueryPoolResults) and userspace before kicking follow-up work.
        crate::mem::dsb_sy();
        Ok(())
    }
}

/// Wrapping 32-bit hardware stamp comparison (`current >= target` modulo `2^32`).
#[inline]
pub(crate) const fn stamp_reached(current: u32, target: u32) -> bool {
    current.wrapping_sub(target) < 0x8000_0000
}

/// Wrapping ring-cursor comparison (`current >= target` modulo `capacity`).
#[inline]
pub(crate) const fn ring_reached(current: u32, target: u32, capacity: u32) -> bool {
    if current >= capacity || target >= capacity || capacity < 2 {
        return false;
    }
    let delta = if current >= target {
        current - target
    } else {
        capacity - target + current
    };
    delta < (capacity / 2)
}

/// One active in-flight scheduled compute submission tracked from kick through
/// full hardware completion and ring/channel quiescence.
pub(crate) struct ComputeFlight {
    /// Index of the pooled hardware compute lane in [`crate::queue::ScheduledLanePool`].
    pub(crate) lane_idx: usize,
    /// Hardware compute event grid executing this flight.
    pub(crate) event_grid: u8,
    /// Per-VM compute preemption save slot index released on retirement.
    pub(crate) save_slot_idx: Option<u8>,
    /// True when this dispatch holds exclusive access to the hardware RT unit.
    pub(crate) is_rt: bool,
    /// Index of the reusable firmware [`crate::transport::ComputeWorkSlot`] in the lane.
    pub(crate) slot_idx: usize,
    /// Outer work TX channel index (`0..12`).
    pub(crate) channel_idx: usize,
    /// Firmware VA of the queue's `QueuePointers` block.
    pub(crate) pointers_va: u64,
    /// Firmware VA of the queue's `QueueRecord` (`+0x1c` = `queue_limit` on `G17G`).
    pub(crate) queue_va: u64,
    /// Firmware VA of this work's `ComputeDescriptor`.
    #[expect(dead_code)]
    pub(crate) desc_va: u64,
    /// Firmware VA of this work's `ComputeScheduler` (`+0x0c` increments to `1`).
    pub(crate) scheduler_va: u64,
    /// Firmware VA of this work's `driver_stamp` word.
    pub(crate) driver_stamp_va: u64,
    /// Expected completion stamp value (`((ordinal + 1) << 8)`).
    pub(crate) target_stamp: u32,
    /// Firmware VA of hardware start/end timestamp words (`status_vas[0..2]`).
    pub(crate) ts_start_va: u64,
    pub(crate) ts_end_va: u64,
    /// Direct CPU pointers into firmware RAM cached at kick time to avoid
    /// per-poll 3-level firmware UAT walks.
    pub(crate) ptr_done: CachedFwPtr,
    pub(crate) ptr_read: CachedFwPtr,
    pub(crate) ptr_queue_limit: CachedFwPtr,
    pub(crate) ptr_sched_phase: CachedFwPtr,
    pub(crate) ptr_driver_stamp: CachedFwPtr,
    pub(crate) ptr_ts_start: CachedFwPtr,
    pub(crate) ptr_ts_end: CachedFwPtr,
    #[expect(dead_code)]
    pub(crate) ptr_desc_echo: CachedFwPtr,
    /// Target inner ring head (`0..INNER_RING_CAPACITY`).
    pub(crate) inner_target_head: u32,
    /// Target outer TX channel producer (`0..256`).
    pub(crate) outer_target_total: u64,
    /// Data-driven completion detection strategy from [`crate::hw::ScheduledProfile`].
    pub(crate) completion_mode: ScheduledCompletionMode,
    /// Optional user timestamp BO targets written back upon completion.
    pub(crate) user_ts_start: Option<BoundTimestamp>,
    pub(crate) user_ts_end: Option<BoundTimestamp>,
    /// Strong BO references pinning all VM user mappings until retirement.
    pub(crate) _pinned_bos: Arc<KVec<ARef<Bo>>>,
    /// Set once hardware execution completed (stamps/ring reached).
    pub(crate) completed: bool,
    /// Set once both inner ring and outer TX channel have retired this flight.
    pub(crate) quiescent: bool,
    /// Set once firmware has started retiring this flight (inner or outer done).
    pub(crate) near_complete: bool,
}

impl ComputeFlight {
    /// Convert a raw 24 MHz GPU hardware tick counter to nanoseconds
    /// (`ticks * 1_000_000_000 / 24_000_000 = ticks * 125 / 3`, pure `u64` math).
    #[inline]
    pub(crate) const fn ticks_to_ns(ticks: u64) -> u64 {
        let q = ticks / 3;
        let r = ticks % 3;
        q.saturating_mul(125).saturating_add((r * 125) / 3)
    }

    /// Convert a raw 24 MHz GPU hardware tick counter to nanoseconds for
    /// userspace query writeback, falling back to live `CNTVCT_EL0` ns when
    /// firmware omits a writeback (`0`, e.g. empty compute stream or OOM) or
    /// produces an out-of-range value, so userspace never observes `0` or
    /// `u64::MAX` (`LIBAGX_QUERY_UNAVAILABLE`).
    #[inline]
    pub(crate) fn resolve_user_timestamp_ns(ticks: u64) -> u64 {
        if ticks == 0 || ticks >= (1u64 << 56) {
            return crate::mem::gpu_timestamp_ns();
        }
        let ns = Self::ticks_to_ns(ticks);
        if ns == 0 || ns == u64::MAX {
            crate::mem::gpu_timestamp_ns()
        } else {
            ns
        }
    }
}

/// One active in-flight scheduled 3D render submission (paired TA + FR stages).
pub(crate) struct RenderFlight {
    /// Index of the pooled hardware render lane in [`crate::queue::ScheduledLanePool`].
    pub(crate) lane_idx: usize,
    /// Index of the reusable firmware [`crate::transport::RenderWorkSlot`].
    pub(crate) slot_idx: usize,
    /// Outer work TX channel indices for TA (`stage=0`) and FR (`stage=1`).
    pub(crate) ta_channel_idx: usize,
    pub(crate) fr_channel_idx: usize,
    /// Firmware VAs of TA and FR `QueuePointers` blocks.
    pub(crate) ta_pointers_va: u64,
    pub(crate) fr_pointers_va: u64,
    /// Firmware VAs of TA/FR `driver_stamp` and event-counter words.
    pub(crate) ta_driver_stamp_va: u64,
    pub(crate) fr_driver_stamp_va: u64,
    pub(crate) event_counter_va: u64,
    /// Expected completion stamp (`((ordinal + 1) << 8)`).
    pub(crate) target_stamp: u32,
    /// Firmware VAs of `0x40`-byte TA/FR status records.
    pub(crate) ta_status_fw_va: u64,
    pub(crate) fr_status_fw_va: u64,
    /// Firmware VAs of hardware start/end timestamp words for TA and FR.
    pub(crate) ta_ts_start_va: u64,
    pub(crate) ta_ts_end_va: u64,
    pub(crate) fr_ts_start_va: u64,
    pub(crate) fr_ts_end_va: u64,
    /// Direct CPU pointers into firmware RAM cached at kick time to avoid
    /// per-poll 3-level firmware UAT walks.
    pub(crate) ptr_ta_done: CachedFwPtr,
    pub(crate) ptr_ta_read: CachedFwPtr,
    pub(crate) ptr_fr_done: CachedFwPtr,
    pub(crate) ptr_fr_read: CachedFwPtr,
    pub(crate) ptr_ta_driver_stamp: CachedFwPtr,
    pub(crate) ptr_fr_driver_stamp: CachedFwPtr,
    pub(crate) ptr_event_counter: CachedFwPtr,
    pub(crate) ptr_ta_status: CachedFwPtr,
    pub(crate) ptr_fr_status: CachedFwPtr,
    pub(crate) ptr_ta_ts_start: CachedFwPtr,
    pub(crate) ptr_ta_ts_end: CachedFwPtr,
    pub(crate) ptr_fr_ts_start: CachedFwPtr,
    pub(crate) ptr_fr_ts_end: CachedFwPtr,
    /// Target inner ring heads (`0..INNER_RING_CAPACITY`).
    pub(crate) ta_inner_target_head: u32,
    pub(crate) fr_inner_target_head: u32,
    /// Target outer TX channel producers (`0..256`).
    pub(crate) ta_outer_target_total: u64,
    pub(crate) fr_outer_target_total: u64,
    /// Data-driven completion detection strategy from [`crate::hw::ScheduledProfile`].
    pub(crate) completion_mode: ScheduledCompletionMode,
    /// `true` for the very first opening render on chips tracking global render ordinal.
    pub(crate) is_first_opening: bool,
    /// Monotonic global render ordinal for post-retirement lifetime ticks (`G17P`/`G17G`).
    pub(crate) global_ordinal: u32,
    /// Optional user timestamp BO targets written back upon completion.
    pub(crate) user_ts_vtx_start: Option<BoundTimestamp>,
    pub(crate) user_ts_vtx_end: Option<BoundTimestamp>,
    pub(crate) user_ts_frag_start: Option<BoundTimestamp>,
    pub(crate) user_ts_frag_end: Option<BoundTimestamp>,
    /// Strong BO references pinning all VM user mappings until retirement.
    pub(crate) _pinned_bos: Arc<KVec<ARef<Bo>>>,
    /// Set once hardware TA + FR execution completed.
    pub(crate) completed: bool,
    /// Set once both TA & FR inner rings and outer TX channels have retired.
    pub(crate) quiescent: bool,
    /// Set once firmware has started retiring FR (inner or outer done).
    pub(crate) near_complete: bool,
    /// Set if firmware reported `RxReport::TvbOutOfMemory` for this flight.
    pub(crate) oom_reported: bool,
    /// Scratch geometry ring VA and rotating slot index to release on retirement.
    pub(crate) scratch_ring_va: u64,
    pub(crate) scratch_slot_idx: u8,
    /// Compact TVB scene index (`0..80`) and Pool-A index (`0..36`) to release on retirement.
    pub(crate) tvb_scene_idx: Option<u8>,
    pub(crate) tvb_pool_a_idx: Option<u8>,
    /// Leased native-mesh `0x1ca48` payload slot to release on retirement.
    pub(crate) mesh_payload_slot: Option<u16>,
    /// TA and FR hardware EventGrids for matching OOM reports.
    pub(crate) event_grid_ta: u8,
    pub(crate) event_grid_fr: u8,
}

/// One active in-flight microsequence submission (`G13`/`G14` M1/M2 or `G16G` Base M4).
pub(crate) struct MicroseqFlight {
    /// Index of the reusable firmware [`crate::transport::MicroseqWorkSlot`] in the queue.
    pub(crate) work_slot_idx: usize,
    #[expect(dead_code)]
    pub(crate) fw_stamp_va: u64,
    pub(crate) driver_stamp_va: u64,
    pub(crate) secondary_driver_stamp_va: u64,
    pub(crate) secondary_target_stamp: u32,
    pub(crate) notifier_va: u64,
    pub(crate) target_stamp: u32,
    pub(crate) ts_start_va: u64,
    pub(crate) ts_end_va: u64,
    pub(crate) ts_secondary_start_va: u64,
    pub(crate) ts_secondary_end_va: u64,
    /// Direct CPU pointers into firmware RAM cached at kick time.
    pub(crate) ptr_driver_stamp: CachedFwPtr,
    pub(crate) ptr_secondary_driver_stamp: CachedFwPtr,
    pub(crate) ptr_notifier_active_links: CachedFwPtr,
    pub(crate) ptr_ts_start: CachedFwPtr,
    pub(crate) ptr_ts_end: CachedFwPtr,
    pub(crate) ptr_ts_secondary_start: CachedFwPtr,
    pub(crate) ptr_ts_secondary_end: CachedFwPtr,
    pub(crate) user_ts_start: Option<BoundTimestamp>,
    pub(crate) user_ts_end: Option<BoundTimestamp>,
    pub(crate) user_ts_secondary_start: Option<BoundTimestamp>,
    pub(crate) user_ts_secondary_end: Option<BoundTimestamp>,
    /// Pinned firmware timestamp-aperture mappings held until flight retirement.
    pub(crate) _ts_aliases: [Option<Arc<TimestampAlias>>; 4],
    pub(crate) _pinned_bos: Arc<KVec<ARef<Bo>>>,
    pub(crate) completed: bool,
    pub(crate) quiescent: bool,
    pub(crate) scratch_ring_va: u64,
    pub(crate) scratch_slot_idx: u8,
    /// Compact TVB scene index (`0..80`) to release on retirement (`G16G`).
    pub(crate) tvb_scene_idx: Option<u8>,
    /// Leased native-mesh `0x1ca48` payload slot to release on retirement (`G16G`).
    pub(crate) mesh_payload_slot: Option<u16>,
    /// `true` for 3D render flights, `false` for compute flights (split lane caps).
    pub(crate) is_render: bool,
    /// `true` if this flight staged the VM's one-time `InitBM` prelude.
    pub(crate) is_init_bm: bool,
}
