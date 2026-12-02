// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Shared display timing, VRR deadline, and brightness conversion helpers.

use crate::iface::RefreshIntervals;

/// Encodes an integer `nits` value into IEEE-754 binary64 bits without using
/// kernel floating-point registers. Matches `dcp_nits_binary64()` bit-for-bit.
#[inline]
pub const fn nits_to_binary64(nits: u32) -> u64 {
    if nits == 0 {
        return 0;
    }
    let exponent = 31 - nits.leading_zeros();
    let exp_bits = ((exponent as u64) + 1023) << 52;
    let mantissa = ((nits as u64) << (52 - exponent)) & ((1u64 << 52) - 1);
    exp_bits | mantissa
}

/// Binary64 bit representation of `1.0` used for `bl_scale` / `bl_scale_inverse`.
pub const BINARY64_ONE: u64 = 0x3ff0_0000_0000_0000;

/// Computes the fixed-rate presentation deadline when VRR mode is active on the
/// panel but userspace did not request VRR for this commit.
/// Matches `dcp_fixed_presentation_deadline()` in `iomfb_template.c`.
pub fn fixed_presentation_deadline(
    intervals: RefreshIntervals,
    last_ts: u64,
    ready: u64,
) -> u64 {
    let period = intervals.minimum;
    let lead = intervals.step;
    if last_ts == 0 || period == 0 || last_ts > ready || ready - last_ts > intervals.maximum {
        return ready;
    }

    let delta = ready.saturating_add(lead).saturating_sub(last_ts);
    let count = delta.div_ceil(period).max(1);
    let margin = (period / 1000).max(1);
    last_ts
        .saturating_add(count.saturating_mul(period))
        .saturating_sub(margin)
}

/// Computes `IOMFBDisplayRefresh` `min_interval` for `set_display_refresh_properties`.
#[inline]
pub const fn refresh_max_interval(
    intervals: RefreshIntervals,
    mode_vrr: bool,
) -> Option<(u64, u64)> {
    if !intervals.is_valid_vrr() {
        return None;
    }
    let max_interval = if mode_vrr {
        intervals.maximum
    } else {
        intervals.minimum
    };
    Some((intervals.minimum, max_interval))
}

const MIN_BRIGHTNESS_PART1: i32 = 2;
const MAX_BRIGHTNESS_PART1: i32 = 99;
const MIN_BRIGHTNESS_PART2: i32 = 103;
const MAX_BRIGHTNESS_PART2: i32 = 510;
const SCALE_FACTOR: u32 = 1 << 10;

/// Legacy 12.3-14.7 lookup table for 2..99 nits (matches `dcp_backlight.c`).
static BRIGHTNESS_PART1: [u32; 128] = [
    0x0000000, 0x0810038, 0x0f000bd, 0x143011c, 0x1850165, 0x1bc01a1, 0x1eb01d4, 0x2140200,
    0x2380227, 0x2590249, 0x2770269, 0x2930285, 0x2ac02a0, 0x2c402b8, 0x2d902cf, 0x2ee02e4,
    0x30102f8, 0x314030b, 0x325031c, 0x335032d, 0x345033d, 0x354034d, 0x362035b, 0x3700369,
    0x37d0377, 0x38a0384, 0x3960390, 0x3a2039c, 0x3ad03a7, 0x3b803b3, 0x3c303bd, 0x3cd03c8,
    0x3d703d2, 0x3e103dc, 0x3ea03e5, 0x3f303ef, 0x3fc03f8, 0x4050400, 0x40d0409, 0x4150411,
    0x41d0419, 0x4250421, 0x42d0429, 0x4340431, 0x43c0438, 0x443043f, 0x44a0446, 0x451044d,
    0x4570454, 0x45e045b, 0x4640461, 0x46b0468, 0x471046e, 0x4770474, 0x47d047a, 0x4830480,
    0x4890486, 0x48e048b, 0x4940491, 0x4990497, 0x49f049c, 0x4a404a1, 0x4a904a7, 0x4ae04ac,
    0x4b304b1, 0x4b804b6, 0x4bd04bb, 0x4c204c0, 0x4c704c5, 0x4cc04c9, 0x4d004ce, 0x4d504d3,
    0x4d904d7, 0x4de04dc, 0x4e204e0, 0x4e704e4, 0x4eb04e9, 0x4ef04ed, 0x4f304f1, 0x4f704f5,
    0x4fb04f9, 0x4ff04fd, 0x5030501, 0x5070505, 0x50b0509, 0x50f050d, 0x5130511, 0x5160515,
    0x51a0518, 0x51e051c, 0x5210520, 0x5250523, 0x5290527, 0x52c052a, 0x52f052e, 0x5330531,
    0x5360535, 0x53a0538, 0x53d053b, 0x540053f, 0x5440542, 0x5470545, 0x54a0548, 0x54d054c,
    0x550054f, 0x5530552, 0x5560555, 0x5590558, 0x55c055b, 0x55f055e, 0x5620561, 0x5650564,
    0x5680567, 0x56b056a, 0x56e056d, 0x571056f, 0x5740572, 0x5760575, 0x5790578, 0x57c057b,
    0x57f057d, 0x5810580, 0x5840583, 0x5870585, 0x5890588, 0x58c058b, 0x58f058d, 0x58f058d,
];

static BRIGHTNESS_PART12: [u32; 2] = [0x58f058d, 0x59d058f];

/// Legacy 12.3-14.7 lookup table for 103..510 nits (matches `dcp_backlight.c`).
static BRIGHTNESS_PART2: [u32; 64] = [
    0x59d058f, 0x5b805ab, 0x5d105c5, 0x5e805dd, 0x5fe05f3, 0x6120608, 0x625061c, 0x637062e,
    0x6480640, 0x6580650, 0x6680660, 0x677066f, 0x685067e, 0x693068c, 0x6a00699, 0x6ac06a6,
    0x6b806b2, 0x6c406be, 0x6cf06ca, 0x6da06d5, 0x6e506df, 0x6ef06ea, 0x6f906f4, 0x70206fe,
    0x70c0707, 0x7150710, 0x71e0719, 0x7260722, 0x72f072a, 0x7370733, 0x73f073b, 0x7470743,
    0x74e074a, 0x7560752, 0x75d0759, 0x7640760, 0x76b0768, 0x772076e, 0x7780775, 0x77f077c,
    0x7850782, 0x78c0789, 0x792078f, 0x7980795, 0x79e079b, 0x7a407a1, 0x7aa07a7, 0x7af07ac,
    0x7b507b2, 0x7ba07b8, 0x7c007bd, 0x7c507c2, 0x7ca07c8, 0x7cf07cd, 0x7d407d2, 0x7d907d7,
    0x7de07dc, 0x7e307e1, 0x7e807e5, 0x7ec07ea, 0x7f107ef, 0x7f607f3, 0x7fa07f8, 0x7fe07fc,
];

fn interpolate(val: i32, min: i32, max: i32, tbl: &[u32]) -> u32 {
    let interpolated = ((tbl.len() - 1) as u32) * (((val - min) as u32) * SCALE_FACTOR)
        / ((max - min) as u32);
    let index = (interpolated / SCALE_FACTOR) as usize;
    if index + 1 >= tbl.len() {
        return tbl[tbl.len() / 2];
    }
    let frac = (interpolated & (SCALE_FACTOR - 1)) as u64;
    let low = tbl[index] as u64;
    let high = tbl[index + 1] as u64;
    (((frac * high) + (((SCALE_FACTOR as u64) - frac) * low)) / (SCALE_FACTOR as u64)) as u32
}

/// Converts nits to legacy iDAC value matching `calculate_dac()` in `dcp_backlight.c`.
pub fn dac_from_nits(val: i32) -> u32 {
    if val <= MIN_BRIGHTNESS_PART1 {
        16 * BRIGHTNESS_PART1[0]
    } else if val == MAX_BRIGHTNESS_PART1 {
        16 * BRIGHTNESS_PART1[126]
    } else if val == MIN_BRIGHTNESS_PART2 {
        16 * BRIGHTNESS_PART2[0]
    } else if val >= MAX_BRIGHTNESS_PART2 {
        BRIGHTNESS_PART2[BRIGHTNESS_PART2.len() - 1]
    } else if val < MAX_BRIGHTNESS_PART1 {
        16 * interpolate(val, MIN_BRIGHTNESS_PART1, MAX_BRIGHTNESS_PART1, &BRIGHTNESS_PART1[..127])
    } else if val > MIN_BRIGHTNESS_PART2 {
        16 * interpolate(val, MIN_BRIGHTNESS_PART2, MAX_BRIGHTNESS_PART2, &BRIGHTNESS_PART2)
    } else {
        16 * interpolate(val, MAX_BRIGHTNESS_PART1, MIN_BRIGHTNESS_PART2, &BRIGHTNESS_PART12)
    }
}
