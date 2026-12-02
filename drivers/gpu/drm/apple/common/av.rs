// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared AV / HDMI-DP audio command tables.

/// Firmware-specific EPIC command indices on `AV_ENDPOINT` (`0x29`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct AudioCmdTable {
    /// Open AV audio service.
    pub open: u32,
    /// Close AV audio service.
    pub close: u32,
    /// Prepare audio stream with cookie.
    pub prepare: u32,
    /// Unprepare audio stream.
    pub unprepare: u32,
    /// Start audio link.
    pub start_link: u32,
    /// Stop audio link.
    pub stop_link: u32,
    /// Fetch SAD/audio elements OSSerialize blob.
    pub get_elements: u32,
    /// Fetch product attributes OSSerialize blob.
    pub get_product_attrs: u32,
}

/// Command table for M1 12.3 firmware (matches `av.c` `dcp_av_audio_cmds_v12_3`).
pub const AUDIO_CMDS_V12_3: AudioCmdTable = AudioCmdTable {
    open: 6,
    close: 7,
    prepare: 8,
    start_link: 9,
    stop_link: 12,
    unprepare: 13,
    get_elements: 18,
    get_product_attrs: 20,
};

/// Command table for 13.5+ and 26.6 M4 firmware (matches `av.c` `dcp_av_audio_cmds_v13_5`).
pub const AUDIO_CMDS_V13_5: AudioCmdTable = AudioCmdTable {
    open: 4,
    close: 5,
    prepare: 6,
    start_link: 7,
    stop_link: 10,
    unprepare: 11,
    get_elements: 16,
    get_product_attrs: 18,
};
