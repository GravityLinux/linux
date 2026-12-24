// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared DisplayPort TX (DPTX) helpers and zero-trust Neo drive-settings codec.

use kernel::prelude::*;

/// Standard DisplayPort link rates encoded as multiples of 270 Mbps.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u32)]
pub enum LinkRate {
    /// 1.62 Gbps (RBR).
    Rbr = 0x06,
    /// 2.70 Gbps (HBR).
    Hbr = 0x0a,
    /// 5.40 Gbps (HBR2).
    Hbr2 = 0x14,
    /// 8.10 Gbps (HBR3).
    Hbr3 = 0x1e,
}

impl LinkRate {
    /// Parses a raw firmware link-rate value.
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0x06 => Some(Self::Rbr),
            0x0a => Some(Self::Hbr),
            0x14 => Some(Self::Hbr2),
            0x1e => Some(Self::Hbr3),
            _ => None,
        }
    }

    /// Returns link rate in Mbps (`raw * 270`).
    #[inline]
    pub const fn mbps(self) -> u32 {
        (self as u32) * 270
    }
}

/// Validated per-lane voltage swing / pre-emphasis setting decoded from Neo
/// 26.6 DPTX group-1 commands 3 and 4.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub struct NeoDriveSettings {
    /// Active lane count (`1`, `2`, or `4`).
    pub lanes: u8,
    /// Per-lane `(reserved_zero, voltage_swing, pre_emphasis)` triples.
    pub entries: [[u32; 3]; 4],
}

/// Validates an untrusted Neo DPTX group-1 `set_drive_settings` (`idx == 3`) or
/// `get_drive_settings` (`idx == 4`) request envelope (32-byte header +
/// `lanes * 12` bytes of triples). Matches `dptxport_call_neo_drive()`.
pub fn parse_neo_drive_request(idx: u32, data: &[u8]) -> Result<NeoDriveSettings> {
    if (idx != 3 && idx != 4) || data.len() < 32 {
        return Err(EINVAL);
    }

    let read_u32 = |word_idx: usize| -> u32 {
        let o = word_idx * 4;
        u32::from_le_bytes([data[o], data[o + 1], data[o + 2], data[o + 3]])
    };

    let lanes = read_u32(if idx == 3 { 4 } else { 0 });
    if lanes == 0 || lanes == 3 || lanes > 4 {
        return Err(EINVAL);
    }

    let expected_size = 32 + (lanes as usize) * 12;
    if data.len() != expected_size {
        return Err(EINVAL);
    }

    let mut out = NeoDriveSettings {
        lanes: lanes as u8,
        entries: [[0; 3]; 4],
    };

    if idx == 3 {
        for lane in 0..(lanes as usize) {
            let base_word = 8 + lane * 3;
            let w0 = read_u32(base_word);
            let swing = read_u32(base_word + 1);
            let pre = read_u32(base_word + 2);
            // Word 0 was only observed as zero; refuse unknown values.
            if w0 != 0 || swing > 3 || pre > 3 || swing + pre > 3 {
                return Err(EINVAL);
            }
            out.entries[lane] = [w0, swing, pre];
        }
    }

    Ok(out)
}
