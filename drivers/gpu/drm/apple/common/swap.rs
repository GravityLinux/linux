// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared swap-ID, completion-timestamp, and swap-ack sequence tracking.

/// Tracks swap progress and completion timestamps across all DCP backends.
#[derive(Copy, Clone, Default, Debug)]
pub struct SwapTracker {
    /// Most recently completed swap ID reported by firmware.
    pub last_swap_id: u32,
    /// Last swap ID whose completion callback ACK has been queued.
    pub acked_swap_id: u32,
    /// Monotonic counter incremented after each swap-complete ACK is queued.
    pub ack_sequence: u64,
    /// Most recent firmware presentation timestamp (`timestamps[0]` in 26.6+).
    pub last_timestamp: u64,
    /// Whether the boot framebuffer surfaces have been cleared at least once.
    pub surfaces_cleared: bool,
}

impl SwapTracker {
    /// Creates a fresh swap tracker.
    pub const fn new() -> Self {
        Self {
            last_swap_id: 0,
            acked_swap_id: 0,
            ack_sequence: 0,
            last_timestamp: 0,
            surfaces_cleared: false,
        }
    }

    /// Records a swap completion reported by firmware.
    #[inline]
    pub fn record_complete(&mut self, swap_id: u32, timestamp: Option<u64>) {
        self.last_swap_id = swap_id;
        if let Some(ts) = timestamp {
            if ts != 0 {
                self.last_timestamp = ts;
            }
        }
    }

    /// Publishes swap-ack visibility strictly after the mailbox ACK is queued
    /// (required on Neo `t8140` so modesets cannot overtake clear-frame completion).
    #[inline]
    pub fn mark_ack_queued(&mut self) {
        self.acked_swap_id = self.last_swap_id;
        self.ack_sequence = self.ack_sequence.wrapping_add(1);
    }
}
