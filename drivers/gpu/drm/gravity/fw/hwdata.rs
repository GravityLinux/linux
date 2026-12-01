// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Stateless firmware `HardwareData` (`0x3db4` bytes) and `PowerController`
//! (`0x63d4` bytes) wire encoders for `G16S`/`G16C` (M4 Pro/Max) and `G17P`
//! (A18 Pro / MacBook Neo).
//!
//! All encoders write directly into caller-owned heap staging slices so no
//! multi-kilobyte firmware records are placed on the kernel stack.

use crate::{
    dt::DeviceTreeConfig,
    fw::{
        initdata::{
            HardwareRegionEntry,
            MmioRegionEntry, //
        },
        FwPtr,
        Le16,
        Le32,
        Le64,
        softfp::SoftF32,
        WireError,
        WireStruct, //
    },
    hw::{
        g16g,
        g17g,
        g17p,
        ChipAbi,
        ChipConfig,
        HardwareId,
        MmioAccess, //
    },
};

/// Byte size of the common scheduled-family `HardwareData` record.
pub(crate) const HWDATA_SIZE: usize = 0x3db4;
/// Offset of `PowerController` inside the `G16S`/`G16C` firmware bundle.
pub(crate) const G16_POWER_OFFSET: usize = 0x5240;
/// Byte size of the `G16S`/`G16C` `PowerController` block.
pub(crate) const G16_POWER_SIZE: usize = 0x63d4;

/// 16-state GPU clock & core/memory voltage table (`0x840` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct ClockTable {
    pub(crate) freqs_mhz: [Le32; 16],
    pub(crate) core_mv: [[Le32; 16]; 16],
    pub(crate) mem_mv: [[Le32; 16]; 16],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for ClockTable {}

/// Firmware transport channel count, flag groups, and unassigned slot array (`0x56` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct TransportDefaultsBlock {
    pub(crate) channel_count: Le16,
    pub(crate) flag_group_0: [Le32; 4],
    pub(crate) flag_group_1: [Le32; 4],
    pub(crate) pad_22: [u8; 0x4],
    pub(crate) unassigned: [Le32; 12],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for TransportDefaultsBlock {}

/// Shared `G16S`/`G16C`/`G16G`/`G17P` `HardwareData` prefix (`0x0000..0x2544`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct HwDataG16Prefix {
    pub(crate) chip_id_hdr: Le32,
    pub(crate) pad_4: [u8; 0x4],
    pub(crate) core_count: Le32,
    pub(crate) core_count_copy: Le32,
    pub(crate) pad_10: [u8; 0x18],
    pub(crate) timestamp_va: FwPtr<u8>,
    pub(crate) pad_30: [u8; 0x610],
    pub(crate) mmio_table: [MmioRegionEntry; 53],
    pub(crate) hardware_status: FwPtr<u8>,
    pub(crate) chip_id: Le32,
    pub(crate) rev_major: Le32,
    pub(crate) rev_minor: Le32,
    pub(crate) pad_e9c: [u8; 0x4],
    pub(crate) gpc_enabled: Le32,
    pub(crate) policy_ea4: Le32,
    pub(crate) pad_ea8: [u8; 0x10],
    pub(crate) policy_eb8: Le32,
    pub(crate) pad_ebc: [u8; 0x4],
    pub(crate) policy_ec0: Le32,
    pub(crate) pad_ec4: [u8; 0x4],
    pub(crate) policy_ec8: Le32,
    pub(crate) pad_ecc: [u8; 0x4],
    pub(crate) timer_khz: Le32,
    pub(crate) policy_ed4: Le32,
    pub(crate) period_ms: Le32,
    pub(crate) pad_edc: [u8; 0x4],
    pub(crate) policy_ee0: Le32,
    pub(crate) policy_ee4: Le32,
    pub(crate) policy_ee8: Le32,
    pub(crate) pad_eec: [u8; 0x18],
    pub(crate) policy_f04: Le32,
    pub(crate) pad_f08: [u8; 0x1c],
    pub(crate) policy_f24: Le32,
    pub(crate) policy_f28: Le32,
    pub(crate) pad_f2c: [u8; 0x8],
    pub(crate) policy_f34: Le32,
    pub(crate) policy_f38: Le32,
    pub(crate) pad_f3c: [u8; 0x10],
    pub(crate) policy_f4c: Le32,
    pub(crate) pad_f50: [u8; 0x1c],
    pub(crate) policy_f6c: Le32,
    pub(crate) pad_f70: [u8; 0x18],
    pub(crate) policy_f88: Le32,
    pub(crate) policy_f8c: Le32,
    pub(crate) pad_f90: [u8; 0x1c],
    pub(crate) policy_fac: Le32,
    pub(crate) pad_fb0: [u8; 0x8],
    pub(crate) policy_fb8: Le32,
    pub(crate) policy_fbc: Le32,
    pub(crate) policy_fc0: Le32,
    pub(crate) max_pstate_a: Le32,
    pub(crate) table_a: ClockTable,
    pub(crate) freq_b_copy: [Le32; 16],
    pub(crate) scale_102: [Le32; 16],
    pub(crate) pad_1888: [u8; 0x40],
    pub(crate) rel_a: [Le32; 16],
    pub(crate) rel_b: [Le32; 16],
    pub(crate) pad_1948: [u8; 0x80],
    pub(crate) index_a: [Le32; 16],
    pub(crate) index_b: [Le32; 16],
    pub(crate) pad_1a48: [u8; 0x148],
    pub(crate) cs_max_a: Le32,
    pub(crate) cs_max_b: Le32,
    pub(crate) cs_freq_mhz: [Le32; 16],
    pub(crate) cs_core_mv: [Le64; 16],
    pub(crate) cs_mem_mv: [Le64; 16],
    pub(crate) max_pstate_b: Le32,
    pub(crate) table_b: ClockTable,
    pub(crate) pad_251c: [u8; 0x28],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for HwDataG16Prefix {}

/// `G16S`/`G16C` `HardwareData` tail (`0x2544..0x3db4`, `0x1870` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct HwDataG16CTail {
    pub(crate) policy_2544: Le32,
    pub(crate) policy_2548: Le32,
    pub(crate) policy_254c: Le32,
    pub(crate) policy_2550: Le32,
    pub(crate) policy_2554: Le32,
    pub(crate) pad_14: [u8; 0x18],
    pub(crate) core_count_mirror: Le32,
    pub(crate) pad_30: [u8; 0x4],
    pub(crate) policy_2578: Le32,
    pub(crate) pad_38: [u8; 0x1a],
    pub(crate) transport: TransportDefaultsBlock,
    pub(crate) pad_a8: [u8; 0x8],
    pub(crate) policy_25f4: Le32,
    pub(crate) pad_b4: [u8; 0x4],
    pub(crate) policy_25fc: Le32,
    pub(crate) pad_bc: [u8; 0x10],
    pub(crate) policy_2610: Le32,
    pub(crate) policy_2614: Le32,
    pub(crate) pad_d4: [u8; 0x4],
    pub(crate) regions: [HardwareRegionEntry; 2],
    pub(crate) pad_158: [u8; 0x1c],
    pub(crate) computed_va: FwPtr<u8>,
    pub(crate) policy_26c0: Le32,
    pub(crate) policy_26c4: Le32,
    pub(crate) pad_184: [u8; 0x2c],
    pub(crate) policy_26f4: Le32,
    pub(crate) pad_1b4: [u8; 0x16a0],
    pub(crate) sentinel_3d98: Le32,
    pub(crate) pad_1858: [u8; 0x14],
    pub(crate) sentinel_3db0: Le32,
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for HwDataG16CTail {}

/// `G16G`/`G17P` `HardwareData` tail (`0x2544..0x3db4`, `0x1870` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct HwDataCompactTail {
    pub(crate) pad_0: [u8; 0x4a],
    pub(crate) transport: TransportDefaultsBlock,
    pub(crate) pad_a0: [u8; 0x10],
    pub(crate) policy_25f4: Le32,
    pub(crate) pad_b4: [u8; 0x8],
    pub(crate) policy_2600: Le32,
    pub(crate) policy_2604: Le32,
    pub(crate) policy_2608: Le32,
    pub(crate) pad_c8: [u8; 0x4],
    pub(crate) regions: [HardwareRegionEntry; 2],
    pub(crate) pad_14c: [u8; 0x1724],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for HwDataCompactTail {}

/// 32-byte (`0x20`) `G17G` alias region descriptor.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct G17gAliasRegionEntry {
    pub(crate) lead: Le32,
    pub(crate) low_offset: Le32,
    pub(crate) low_tag: Le32,
    pub(crate) high_va: FwPtr<u8>,
    pub(crate) count: Le32,
    pub(crate) stride: Le32,
    pub(crate) index: Le32,
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for G17gAliasRegionEntry {}

/// Apple M5 (`G17G`) `HardwareData` (`0x3ef4` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct HwDataG17G {
    pub(crate) pad_0: [u8; 0x28],
    pub(crate) timestamp_va: FwPtr<u8>,
    pub(crate) pad_30: [u8; 0x610],
    pub(crate) mmio_table: [MmioRegionEntry; 59],
    pub(crate) pad_f78: [u8; 0x16c],
    pub(crate) freqs_mhz: [Le32; 13],
    pub(crate) pad_1118: [u8; 0xc],
    pub(crate) core_mv: [[Le32; 16]; 13],
    pub(crate) pad_1464: [u8; 0xc0],
    pub(crate) mem_mv: [[Le32; 16]; 13],
    pub(crate) pad_1864: [u8; 0x100],
    pub(crate) scale_102: [Le32; 13],
    pub(crate) pad_1998: [u8; 0x4c],
    pub(crate) rel_a: [Le32; 13],
    pub(crate) pad_1a18: [u8; 0x10],
    pub(crate) rel_b: [Le32; 13],
    pub(crate) pad_1a5c: [u8; 0x88],
    pub(crate) indices: [Le32; 16],
    pub(crate) pad_1b24: [u8; 0xb8c],
    pub(crate) transport_flags: [Le32; 8],
    pub(crate) unassigned_channels: [Le32; 12],
    pub(crate) pad_2700: [u8; 0x34],
    pub(crate) alias_regions: [G17gAliasRegionEntry; 4],
    pub(crate) pad_27b4: [u8; 0x1c],
    pub(crate) status_ptrs: [FwPtr<u8>; 2],
    pub(crate) pad_27e0: [u8; 0x1714],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for HwDataG17G {}

/// Live DVFS pstate slope/base/target/active controls (`0x50` bytes at `PowerControllerG16 + 0xb74`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct DvfsPstateControls {
    pub(crate) slope_scale: Le32,
    pub(crate) base_pstate: Le32,
    pub(crate) max_pstate: Le32,
    pub(crate) target_pstate: Le32,
    pub(crate) pad_10: [u8; 0x8],
    pub(crate) target_util: Le32,
    pub(crate) pad_1c: [u8; 0x4],
    pub(crate) flag_20: Le32,
    pub(crate) pad_24: [u8; 0x28],
    pub(crate) active_pstate: Le32,
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for DvfsPstateControls {}

/// Apple9 `PowerController` (`0x63d8` bytes at `bundle + 0x5240` on `G16S`/`G16C`, `bundle + 0x5380` on `G16G`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct PowerControllerG16 {
    pub(crate) pad_0: [u8; 0x4],
    pub(crate) period_clocks_a: Le32,
    pub(crate) period_clocks_b: Le32,
    pub(crate) pad_c: [u8; 0x4],
    pub(crate) perf_hdr0_count: Le32,
    pub(crate) perf_hdr0_one: Le32,
    pub(crate) pad_18: [u8; 0x14],
    pub(crate) perf_hdr0_flag_a: Le32,
    pub(crate) perf_hdr0_flag_b: Le32,
    pub(crate) pad_34: [u8; 0x8],
    pub(crate) perf_range0_min_idx: Le32,
    pub(crate) perf_range0_base: Le32,
    pub(crate) perf_range0_max_idx: Le32,
    pub(crate) perf_range0_max: Le32,
    pub(crate) pad_4c: [u8; 0x4],
    pub(crate) perf_hdr0_scale: Le32,
    pub(crate) pad_54: [u8; 0xc],
    pub(crate) perf_hdr1_count: Le32,
    pub(crate) perf_hdr1_one: Le32,
    pub(crate) pad_68: [u8; 0x4],
    pub(crate) perf_hdr1_flag_a: Le32,
    pub(crate) perf_hdr1_flag_b: Le32,
    pub(crate) pad_74: [u8; 0x8],
    pub(crate) perf_range1_min_idx: Le32,
    pub(crate) perf_range1_base: Le32,
    pub(crate) perf_range1_max_idx: Le32,
    pub(crate) perf_range1_max: Le32,
    pub(crate) pad_8c: [u8; 0x4],
    pub(crate) perf_hdr1_scale: Le32,
    pub(crate) pad_94: [u8; 0x2c],
    pub(crate) scale_102: [Le32; 16],
    pub(crate) pad_100: [u8; 0x8b8],
    pub(crate) pid_period_ref: Le32,
    pub(crate) pad_9bc: [u8; 0x8],
    pub(crate) pid_alpha: Le32,
    pub(crate) pad_9c8: [u8; 0x4],
    pub(crate) pid_inv: Le32,
    pub(crate) pad_9d0: [u8; 0x4],
    pub(crate) pid_ki: Le32,
    pub(crate) pad_9d8: [u8; 0x4],
    pub(crate) pid_kd: Le32,
    pub(crate) pid_max_power_f: Le32,
    pub(crate) pid_kp: Le32,
    pub(crate) pad_9e8: [u8; 0x4],
    pub(crate) pid_slope: Le32,
    pub(crate) pid_duty: Le32,
    pub(crate) pid_max_a: Le32,
    pub(crate) pid_max_b: Le32,
    pub(crate) pad_9fc: [u8; 0x8],
    pub(crate) pid_max_power_mw: Le32,
    pub(crate) pad_a08: [u8; 0x30],
    pub(crate) pid_max_c: Le32,
    pub(crate) pad_a3c: [u8; 0x34],
    pub(crate) ppm_count_x4: Le32,
    pub(crate) pad_a74: [u8; 0x8],
    pub(crate) ppm_alpha: Le32,
    pub(crate) pad_a80: [u8; 0x4],
    pub(crate) ppm_inv: Le32,
    pub(crate) pad_a88: [u8; 0x4],
    pub(crate) ppm_ki: Le32,
    pub(crate) pad_a90: [u8; 0x4],
    pub(crate) ppm_kd: Le32,
    pub(crate) ppm_scale_65536: Le32,
    pub(crate) ppm_kp: Le32,
    pub(crate) pad_aa0: [u8; 0x8],
    pub(crate) ppm_duty: Le32,
    pub(crate) ppm_max_scaled: Le32,
    pub(crate) pad_ab0: [u8; 0xc],
    pub(crate) ppm_max_power_mw: Le32,
    pub(crate) pad_ac0: [u8; 0x8],
    pub(crate) ppm_duration_ms: Le32,
    pub(crate) pad_acc: [u8; 0x4],
    pub(crate) ppm_clocks: Le64,
    pub(crate) pad_ad8: [u8; 0x50],
    pub(crate) perf_target: Le32,
    pub(crate) pad_b2c: [u8; 0x4],
    pub(crate) perf_boost: Le32,
    pub(crate) perf_cfg_b34: Le32,
    pub(crate) perf_cfg_b38: Le32,
    pub(crate) pad_b3c: [u8; 0x4],
    pub(crate) perf_cfg_b40: Le32,
    pub(crate) perf_cfg_b44: Le32,
    pub(crate) perf_cfg_b48: Le32,
    pub(crate) perf_p1_alpha: Le32,
    pub(crate) perf_p2_alpha: Le32,
    pub(crate) perf_p1_inv: Le32,
    pub(crate) perf_p2_inv: Le32,
    pub(crate) perf_ki_a: Le32,
    pub(crate) perf_ki_b: Le32,
    pub(crate) perf_kd: Le32,
    pub(crate) perf_f95: Le32,
    pub(crate) perf_kp_a: Le32,
    pub(crate) perf_kp_b: Le32,
    pub(crate) dvfs: DvfsPstateControls,
    pub(crate) pad_bc4: [u8; 0x102b],
    pub(crate) power_halfwords: [Le16; 512],
    pub(crate) pad_1fef: [u8; 0x201],
    pub(crate) freq_scale_65536: Le32,
    pub(crate) freq_duty_f: Le32,
    pub(crate) freq_max_scaled_f: Le32,
    pub(crate) freq_max_mhz: Le32,
    pub(crate) pad_2200: [u8; 0x10],
    pub(crate) freq_duty: Le32,
    pub(crate) pad_2214: [u8; 0x4],
    pub(crate) freq_f100: Le32,
    pub(crate) freq_max_scaled: Le32,
    pub(crate) pad_2220: [u8; 0x4],
    pub(crate) freq_a5: Le32,
    pub(crate) freq_inv5: Le32,
    pub(crate) pad_222c: [u8; 0x3c],
    pub(crate) fast_die_sensor_mask: Le64,
    pub(crate) fast_die_release: Le32,
    pub(crate) pad_2274: [u8; 0x4],
    pub(crate) fast_die_count: Le32,
    pub(crate) pad_227c: [u8; 0x10],
    pub(crate) fast_die_one: Le32,
    pub(crate) pad_2290: [u8; 0x4],
    pub(crate) fast_die_ki: Le32,
    pub(crate) pad_2298: [u8; 0x8],
    pub(crate) fast_die_scale_65536: Le32,
    pub(crate) fast_die_kp: Le32,
    pub(crate) pad_22a8: [u8; 0x8],
    pub(crate) fast_die_duty: Le32,
    pub(crate) fast_die_max_a: Le32,
    pub(crate) fast_die_max_b: Le32,
    pub(crate) fast_die_zero: Le32,
    pub(crate) pad_22c0: [u8; 0x4],
    pub(crate) fast_die_limit: Le32,
    pub(crate) pad_22c8: [u8; 0x30],
    pub(crate) fast_die_max_c: Le32,
    pub(crate) pad_22fc: [u8; 0x21c],
    pub(crate) turbo_clear_bytes: [u8; 2],
    pub(crate) pad_251a: [u8; 0x210],
    pub(crate) turbo_a200: Le32,
    pub(crate) pad_272e: [u8; 0x4],
    pub(crate) turbo_inv200: Le32,
    pub(crate) pad_2736: [u8; 0x4],
    pub(crate) turbo_kp: Le32,
    pub(crate) pad_273e: [u8; 0x8],
    pub(crate) turbo_scale_65536: Le32,
    pub(crate) turbo_ki: Le32,
    pub(crate) pad_274e: [u8; 0x4],
    pub(crate) turbo_neg_slope: Le32,
    pub(crate) turbo_min_scaled: Le32,
    pub(crate) turbo_max_a: Le32,
    pub(crate) turbo_max_b: Le32,
    pub(crate) pad_2762: [u8; 0x4],
    pub(crate) turbo_ref_f: Le32,
    pub(crate) turbo_limit: Le32,
    pub(crate) pad_276e: [u8; 0x4],
    pub(crate) turbo_delta: Le32,
    pub(crate) pad_2776: [u8; 0x28],
    pub(crate) turbo_max_c: Le32,
    pub(crate) pad_27a2: [u8; 0x18],
    pub(crate) turbo_release: Le32,
    pub(crate) pad_27be: [u8; 0x14],
    pub(crate) turbo_cfg_27d2: Le32,
    pub(crate) turbo_f64: Le32,
    pub(crate) turbo_tail_65536: Le32,
    pub(crate) pad_27de: [u8; 0x92],
    pub(crate) avg_hdr_max_scaled: Le32,
    pub(crate) pad_2874: [u8; 0x4c],
    pub(crate) avg_enable: Le32,
    pub(crate) pad_28c4: [u8; 0x4],
    pub(crate) avg_max_power_a: Le32,
    pub(crate) avg_max_power_b: Le32,
    pub(crate) avg_max_power_c: Le32,
    pub(crate) pad_28d4: [u8; 0x8],
    pub(crate) avg_tgt_alpha: Le32,
    pub(crate) avg_tgt_inv: Le32,
    pub(crate) avg_tgt_count_x4: Le32,
    pub(crate) avg_tgt_duration_ms: Le32,
    pub(crate) avg_tgt_clocks: Le64,
    pub(crate) pad_28f4: [u8; 0xc8],
    pub(crate) avg_count_x4: Le32,
    pub(crate) pad_29c0: [u8; 0x8],
    pub(crate) avg_alpha: Le32,
    pub(crate) pad_29cc: [u8; 0x4],
    pub(crate) avg_inv: Le32,
    pub(crate) pad_29d4: [u8; 0x4],
    pub(crate) avg_ki: Le32,
    pub(crate) pad_29dc: [u8; 0x8],
    pub(crate) avg_scale_65536: Le32,
    pub(crate) avg_kp: Le32,
    pub(crate) pad_29ec: [u8; 0x8],
    pub(crate) avg_duty: Le32,
    pub(crate) avg_max_a: Le32,
    pub(crate) avg_max_b: Le32,
    pub(crate) pad_2a00: [u8; 0x4],
    pub(crate) avg_max_power_f: Le32,
    pub(crate) avg_max_power_mw: Le32,
    pub(crate) pad_2a0c: [u8; 0x8],
    pub(crate) avg_duration_ms: Le32,
    pub(crate) pad_2a18: [u8; 0x4],
    pub(crate) avg_clocks: Le64,
    pub(crate) pad_2a24: [u8; 0x18],
    pub(crate) avg_max_c: Le32,
    pub(crate) pad_2a40: [u8; 0x10c],
    pub(crate) se_cfg_a: Le32,
    pub(crate) se_cfg_b: Le32,
    pub(crate) pad_2b54: [u8; 0x4],
    pub(crate) se1_alpha: Le32,
    pub(crate) se2_alpha: Le32,
    pub(crate) se1_inv: Le32,
    pub(crate) se2_inv: Le32,
    pub(crate) se1_ki: Le32,
    pub(crate) se2_ki: Le32,
    pub(crate) pad_2b70: [u8; 0x4],
    pub(crate) se_scale_65536: Le32,
    pub(crate) se1_kp: Le32,
    pub(crate) se2_kp: Le32,
    pub(crate) pad_2b80: [u8; 0x4],
    pub(crate) se_base_ref: Le32,
    pub(crate) se_max_scaled: Le32,
    pub(crate) se_base_scaled: Le32,
    pub(crate) pad_2b90: [u8; 0x4],
    pub(crate) se_micros_f: Le32,
    pub(crate) se_cfg_2b98: Le32,
    pub(crate) pad_2b9c: [u8; 0x8],
    pub(crate) se1_duration_ms: Le32,
    pub(crate) se2_duration_ms: Le32,
    pub(crate) se1_clocks: Le64,
    pub(crate) se2_clocks: Le64,
    pub(crate) pad_2bbc: [u8; 0x4],
    pub(crate) se_tail_65536: Le32,
    pub(crate) pad_2bc4: [u8; 0x24],
    pub(crate) se_micros: Le32,
    pub(crate) se_window_ticks: Le32,
    pub(crate) se_cfg_2bf0: Le32,
    pub(crate) se_cfg_2bf4: Le32,
    pub(crate) se_cfg_2bf8: Le32,
    pub(crate) se_cfg_2bfc: Le32,
    pub(crate) se_cfg_2c00: Le32,
    pub(crate) pad_2c04: [u8; 0x2c],
    pub(crate) se_end_65536: Le32,
    pub(crate) pad_2c34: [u8; 0xc],
    pub(crate) se_end_duty: Le32,
    pub(crate) se_end_max_scaled: Le32,
    pub(crate) pad_2c48: [u8; 0x1e4],
    pub(crate) ceil_count: Le32,
    pub(crate) pad_2e30: [u8; 0x8],
    pub(crate) ceil_a32: Le32,
    pub(crate) pad_2e3c: [u8; 0x4],
    pub(crate) ceil_inv32: Le32,
    pub(crate) pad_2e44: [u8; 0x4],
    pub(crate) ceil_kp: Le32,
    pub(crate) pad_2e4c: [u8; 0x8],
    pub(crate) ceil_scale_65536: Le32,
    pub(crate) ceil_ki: Le32,
    pub(crate) pad_2e5c: [u8; 0x8],
    pub(crate) ceil_min_scaled: Le32,
    pub(crate) ceil_max_a: Le32,
    pub(crate) ceil_max_b: Le32,
    pub(crate) pad_2e70: [u8; 0x8],
    pub(crate) ceil_max_c: Le32,
    pub(crate) pad_2e7c: [u8; 0x30],
    pub(crate) ceil_max_d: Le32,
    pub(crate) pad_2eb0: [u8; 0x3c],
    pub(crate) ceil_ref_100: Le32,
    pub(crate) pad_2ef0: [u8; 0x18],
    pub(crate) ceil_sensor_mask: Le64,
    pub(crate) ceil_ref_125: Le32,
    pub(crate) ceil_enable: Le32,
    pub(crate) pad_2f18: [u8; 0xc38],
    pub(crate) thermal_context: FwPtr<u8>,
    pub(crate) thermal_sensor_mask: Le64,
    pub(crate) thermal_enable: Le32,
    pub(crate) pad_3b64: [u8; 0x2000],
    pub(crate) aux_f5: Le32,
    pub(crate) pad_5b68: [u8; 0x7b0],
    pub(crate) auxiliary: FwPtr<u8>,
    pub(crate) sensor_g0tr: Le32,
    pub(crate) sensor_g1tr: Le32,
    pub(crate) sensor_g2tr: Le32,
    pub(crate) sensor_g3tr: Le32,
    pub(crate) pad_6330: [u8; 0x30],
    pub(crate) sensor_cluster_mask: Le32,
    pub(crate) pad_6364: [u8; 0x4],
    pub(crate) sensor_r0tr: Le32,
    pub(crate) pad_636c: [u8; 0x4],
    pub(crate) sensor_enable: Le32,
    pub(crate) pad_6374: [u8; 0x14],
    pub(crate) sensor_g0t0: Le32,
    pub(crate) sensor_g0t1: Le32,
    pub(crate) sensor_g0eb: Le32,
    pub(crate) sensor_g0el: Le32,
    pub(crate) pad_6398: [u8; 0x3c],
    pub(crate) magic_or_entropy: Le32,
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for PowerControllerG16 {}

/// Base M4 (`G16G`) `extra_0` power & thermal policy (`0x680` bytes).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct Extra0G16G {
    pub(crate) pad_0: [u8; 0x10],
    pub(crate) avg_count: Le32,
    pub(crate) avg_ki: Le32,
    pub(crate) avg_kp: Le32,
    pub(crate) avg_duty: Le32,
    pub(crate) avg_enable: Le32,
    pub(crate) pad_24: [u8; 0xa4],
    pub(crate) fast_die_limit: Le32,
    pub(crate) fast_die_release: Le32,
    pub(crate) pad_d0: [u8; 0x8],
    pub(crate) fast_die_kp: Le32,
    pub(crate) fast_die_ki: Le32,
    pub(crate) pad_e0: [u8; 0x10],
    pub(crate) turbo_limit: Le32,
    pub(crate) turbo_release: Le32,
    pub(crate) pad_f8: [u8; 0x10],
    pub(crate) turbo_ki: Le32,
    pub(crate) turbo_kp: Le32,
    pub(crate) pid_period_ref: Le32,
    pub(crate) pad_114: [u8; 0x14],
    pub(crate) ppm_enable: Le32,
    pub(crate) ppm_max_power: Le32,
    pub(crate) ppm_kp: Le32,
    pub(crate) ppm_headroom_f: Le32,
    pub(crate) pad_138: [u8; 0x4cc],
    pub(crate) ceil_ki: Le32,
    pub(crate) ceil_kp: Le32,
    pub(crate) ceil_window: Le32,
    pub(crate) ceil_max: Le32,
    pub(crate) pad_614: [u8; 0xc],
    pub(crate) ceil_min: Le32,
    pub(crate) pad_624: [u8; 0x5c],
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for Extra0G16G {}

/// `G17P` bundle secondary-ASC control-state pointer (`+0x8ed8`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct BundleG17PExt {
    pub(crate) sec_ctrl_state: FwPtr<u8>,
}
// SAFETY: `#[repr(C)]`, `align == 1`, plain `Le*`/`FwPtr`/byte arrays.
unsafe impl WireStruct for BundleG17PExt {}

const _: () = {
    assert!(core::mem::size_of::<ClockTable>() == 0x840);
    assert!(core::mem::offset_of!(ClockTable, freqs_mhz) == 0x0);
    assert!(core::mem::offset_of!(ClockTable, core_mv) == 0x40);
    assert!(core::mem::offset_of!(ClockTable, mem_mv) == 0x440);
    assert!(core::mem::size_of::<TransportDefaultsBlock>() == 0x56);
    assert!(core::mem::offset_of!(TransportDefaultsBlock, channel_count) == 0x0);
    assert!(core::mem::offset_of!(TransportDefaultsBlock, flag_group_0) == 0x2);
    assert!(core::mem::offset_of!(TransportDefaultsBlock, flag_group_1) == 0x12);
    assert!(core::mem::offset_of!(TransportDefaultsBlock, unassigned) == 0x26);
    assert!(core::mem::size_of::<HwDataG16Prefix>() == 0x2544);
    assert!(core::mem::offset_of!(HwDataG16Prefix, chip_id_hdr) == 0x0);
    assert!(core::mem::offset_of!(HwDataG16Prefix, core_count) == 0x8);
    assert!(core::mem::offset_of!(HwDataG16Prefix, core_count_copy) == 0xc);
    assert!(core::mem::offset_of!(HwDataG16Prefix, timestamp_va) == 0x28);
    assert!(core::mem::offset_of!(HwDataG16Prefix, mmio_table) == 0x640);
    assert!(core::mem::offset_of!(HwDataG16Prefix, hardware_status) == 0xe88);
    assert!(core::mem::offset_of!(HwDataG16Prefix, chip_id) == 0xe90);
    assert!(core::mem::offset_of!(HwDataG16Prefix, rev_major) == 0xe94);
    assert!(core::mem::offset_of!(HwDataG16Prefix, rev_minor) == 0xe98);
    assert!(core::mem::offset_of!(HwDataG16Prefix, gpc_enabled) == 0xea0);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_ea4) == 0xea4);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_eb8) == 0xeb8);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_ec0) == 0xec0);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_ec8) == 0xec8);
    assert!(core::mem::offset_of!(HwDataG16Prefix, timer_khz) == 0xed0);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_ed4) == 0xed4);
    assert!(core::mem::offset_of!(HwDataG16Prefix, period_ms) == 0xed8);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_ee0) == 0xee0);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_ee4) == 0xee4);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_ee8) == 0xee8);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_f04) == 0xf04);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_f24) == 0xf24);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_f28) == 0xf28);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_f34) == 0xf34);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_f38) == 0xf38);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_f4c) == 0xf4c);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_f6c) == 0xf6c);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_f88) == 0xf88);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_f8c) == 0xf8c);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_fac) == 0xfac);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_fb8) == 0xfb8);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_fbc) == 0xfbc);
    assert!(core::mem::offset_of!(HwDataG16Prefix, policy_fc0) == 0xfc0);
    assert!(core::mem::offset_of!(HwDataG16Prefix, max_pstate_a) == 0xfc4);
    assert!(core::mem::offset_of!(HwDataG16Prefix, table_a) == 0xfc8);
    assert!(core::mem::offset_of!(HwDataG16Prefix, freq_b_copy) == 0x1808);
    assert!(core::mem::offset_of!(HwDataG16Prefix, scale_102) == 0x1848);
    assert!(core::mem::offset_of!(HwDataG16Prefix, rel_a) == 0x18c8);
    assert!(core::mem::offset_of!(HwDataG16Prefix, rel_b) == 0x1908);
    assert!(core::mem::offset_of!(HwDataG16Prefix, index_a) == 0x19c8);
    assert!(core::mem::offset_of!(HwDataG16Prefix, index_b) == 0x1a08);
    assert!(core::mem::offset_of!(HwDataG16Prefix, cs_max_a) == 0x1b90);
    assert!(core::mem::offset_of!(HwDataG16Prefix, cs_max_b) == 0x1b94);
    assert!(core::mem::offset_of!(HwDataG16Prefix, cs_freq_mhz) == 0x1b98);
    assert!(core::mem::offset_of!(HwDataG16Prefix, cs_core_mv) == 0x1bd8);
    assert!(core::mem::offset_of!(HwDataG16Prefix, cs_mem_mv) == 0x1c58);
    assert!(core::mem::offset_of!(HwDataG16Prefix, max_pstate_b) == 0x1cd8);
    assert!(core::mem::offset_of!(HwDataG16Prefix, table_b) == 0x1cdc);
    assert!(core::mem::size_of::<HwDataG16CTail>() == 0x1870);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_2544) == 0x0);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_2548) == 0x4);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_254c) == 0x8);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_2550) == 0xc);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_2554) == 0x10);
    assert!(core::mem::offset_of!(HwDataG16CTail, core_count_mirror) == 0x2c);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_2578) == 0x34);
    assert!(core::mem::offset_of!(HwDataG16CTail, transport) == 0x52);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_25f4) == 0xb0);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_25fc) == 0xb8);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_2610) == 0xcc);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_2614) == 0xd0);
    assert!(core::mem::offset_of!(HwDataG16CTail, regions) == 0xd8);
    assert!(core::mem::offset_of!(HwDataG16CTail, computed_va) == 0x174);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_26c0) == 0x17c);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_26c4) == 0x180);
    assert!(core::mem::offset_of!(HwDataG16CTail, policy_26f4) == 0x1b0);
    assert!(core::mem::offset_of!(HwDataG16CTail, sentinel_3d98) == 0x1854);
    assert!(core::mem::offset_of!(HwDataG16CTail, sentinel_3db0) == 0x186c);
    assert!(core::mem::size_of::<HwDataCompactTail>() == 0x1870);
    assert!(core::mem::offset_of!(HwDataCompactTail, transport) == 0x4a);
    assert!(core::mem::offset_of!(HwDataCompactTail, policy_25f4) == 0xb0);
    assert!(core::mem::offset_of!(HwDataCompactTail, policy_2600) == 0xbc);
    assert!(core::mem::offset_of!(HwDataCompactTail, policy_2604) == 0xc0);
    assert!(core::mem::offset_of!(HwDataCompactTail, policy_2608) == 0xc4);
    assert!(core::mem::offset_of!(HwDataCompactTail, regions) == 0xcc);
    assert!(core::mem::size_of::<G17gAliasRegionEntry>() == 0x20);
    assert!(core::mem::offset_of!(G17gAliasRegionEntry, lead) == 0x0);
    assert!(core::mem::offset_of!(G17gAliasRegionEntry, low_offset) == 0x4);
    assert!(core::mem::offset_of!(G17gAliasRegionEntry, low_tag) == 0x8);
    assert!(core::mem::offset_of!(G17gAliasRegionEntry, high_va) == 0xc);
    assert!(core::mem::offset_of!(G17gAliasRegionEntry, count) == 0x14);
    assert!(core::mem::offset_of!(G17gAliasRegionEntry, stride) == 0x18);
    assert!(core::mem::offset_of!(G17gAliasRegionEntry, index) == 0x1c);
    assert!(core::mem::size_of::<HwDataG17G>() == 0x3ef4);
    assert!(core::mem::offset_of!(HwDataG17G, timestamp_va) == 0x28);
    assert!(core::mem::offset_of!(HwDataG17G, mmio_table) == 0x640);
    assert!(core::mem::offset_of!(HwDataG17G, freqs_mhz) == 0x10e4);
    assert!(core::mem::offset_of!(HwDataG17G, core_mv) == 0x1124);
    assert!(core::mem::offset_of!(HwDataG17G, mem_mv) == 0x1524);
    assert!(core::mem::offset_of!(HwDataG17G, scale_102) == 0x1964);
    assert!(core::mem::offset_of!(HwDataG17G, rel_a) == 0x19e4);
    assert!(core::mem::offset_of!(HwDataG17G, rel_b) == 0x1a28);
    assert!(core::mem::offset_of!(HwDataG17G, indices) == 0x1ae4);
    assert!(core::mem::offset_of!(HwDataG17G, transport_flags) == 0x26b0);
    assert!(core::mem::offset_of!(HwDataG17G, unassigned_channels) == 0x26d0);
    assert!(core::mem::offset_of!(HwDataG17G, alias_regions) == 0x2734);
    assert!(core::mem::offset_of!(HwDataG17G, status_ptrs) == 0x27d0);
    assert!(core::mem::size_of::<DvfsPstateControls>() == 0x50);
    assert!(core::mem::offset_of!(DvfsPstateControls, slope_scale) == 0x0);
    assert!(core::mem::offset_of!(DvfsPstateControls, base_pstate) == 0x4);
    assert!(core::mem::offset_of!(DvfsPstateControls, max_pstate) == 0x8);
    assert!(core::mem::offset_of!(DvfsPstateControls, target_pstate) == 0xc);
    assert!(core::mem::offset_of!(DvfsPstateControls, target_util) == 0x18);
    assert!(core::mem::offset_of!(DvfsPstateControls, flag_20) == 0x20);
    assert!(core::mem::offset_of!(DvfsPstateControls, active_pstate) == 0x4c);
    assert!(core::mem::size_of::<PowerControllerG16>() == 0x63d8);
    assert!(core::mem::offset_of!(PowerControllerG16, period_clocks_a) == 0x4);
    assert!(core::mem::offset_of!(PowerControllerG16, period_clocks_b) == 0x8);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_hdr0_count) == 0x10);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_hdr0_one) == 0x14);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_hdr0_flag_a) == 0x2c);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_hdr0_flag_b) == 0x30);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_range0_min_idx) == 0x3c);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_range0_base) == 0x40);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_range0_max_idx) == 0x44);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_range0_max) == 0x48);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_hdr0_scale) == 0x50);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_hdr1_count) == 0x60);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_hdr1_one) == 0x64);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_hdr1_flag_a) == 0x6c);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_hdr1_flag_b) == 0x70);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_range1_min_idx) == 0x7c);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_range1_base) == 0x80);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_range1_max_idx) == 0x84);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_range1_max) == 0x88);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_hdr1_scale) == 0x90);
    assert!(core::mem::offset_of!(PowerControllerG16, scale_102) == 0xc0);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_period_ref) == 0x9b8);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_alpha) == 0x9c4);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_inv) == 0x9cc);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_ki) == 0x9d4);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_kd) == 0x9dc);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_max_power_f) == 0x9e0);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_kp) == 0x9e4);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_slope) == 0x9ec);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_duty) == 0x9f0);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_max_a) == 0x9f4);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_max_b) == 0x9f8);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_max_power_mw) == 0xa04);
    assert!(core::mem::offset_of!(PowerControllerG16, pid_max_c) == 0xa38);
    assert!(core::mem::offset_of!(PowerControllerG16, ppm_count_x4) == 0xa70);
    assert!(core::mem::offset_of!(PowerControllerG16, ppm_alpha) == 0xa7c);
    assert!(core::mem::offset_of!(PowerControllerG16, ppm_inv) == 0xa84);
    assert!(core::mem::offset_of!(PowerControllerG16, ppm_ki) == 0xa8c);
    assert!(core::mem::offset_of!(PowerControllerG16, ppm_kd) == 0xa94);
    assert!(core::mem::offset_of!(PowerControllerG16, ppm_scale_65536) == 0xa98);
    assert!(core::mem::offset_of!(PowerControllerG16, ppm_kp) == 0xa9c);
    assert!(core::mem::offset_of!(PowerControllerG16, ppm_duty) == 0xaa8);
    assert!(core::mem::offset_of!(PowerControllerG16, ppm_max_scaled) == 0xaac);
    assert!(core::mem::offset_of!(PowerControllerG16, ppm_max_power_mw) == 0xabc);
    assert!(core::mem::offset_of!(PowerControllerG16, ppm_duration_ms) == 0xac8);
    assert!(core::mem::offset_of!(PowerControllerG16, ppm_clocks) == 0xad0);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_target) == 0xb28);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_boost) == 0xb30);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_cfg_b34) == 0xb34);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_cfg_b38) == 0xb38);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_cfg_b40) == 0xb40);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_cfg_b44) == 0xb44);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_cfg_b48) == 0xb48);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_p1_alpha) == 0xb4c);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_p2_alpha) == 0xb50);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_p1_inv) == 0xb54);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_p2_inv) == 0xb58);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_ki_a) == 0xb5c);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_ki_b) == 0xb60);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_kd) == 0xb64);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_f95) == 0xb68);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_kp_a) == 0xb6c);
    assert!(core::mem::offset_of!(PowerControllerG16, perf_kp_b) == 0xb70);
    assert!(core::mem::offset_of!(PowerControllerG16, dvfs) == 0xb74);
    assert!(core::mem::offset_of!(PowerControllerG16, power_halfwords) == 0x1bef);
    assert!(core::mem::offset_of!(PowerControllerG16, freq_scale_65536) == 0x21f0);
    assert!(core::mem::offset_of!(PowerControllerG16, freq_duty_f) == 0x21f4);
    assert!(core::mem::offset_of!(PowerControllerG16, freq_max_scaled_f) == 0x21f8);
    assert!(core::mem::offset_of!(PowerControllerG16, freq_max_mhz) == 0x21fc);
    assert!(core::mem::offset_of!(PowerControllerG16, freq_duty) == 0x2210);
    assert!(core::mem::offset_of!(PowerControllerG16, freq_f100) == 0x2218);
    assert!(core::mem::offset_of!(PowerControllerG16, freq_max_scaled) == 0x221c);
    assert!(core::mem::offset_of!(PowerControllerG16, freq_a5) == 0x2224);
    assert!(core::mem::offset_of!(PowerControllerG16, freq_inv5) == 0x2228);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_sensor_mask) == 0x2268);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_release) == 0x2270);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_count) == 0x2278);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_one) == 0x228c);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_ki) == 0x2294);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_scale_65536) == 0x22a0);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_kp) == 0x22a4);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_duty) == 0x22b0);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_max_a) == 0x22b4);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_max_b) == 0x22b8);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_zero) == 0x22bc);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_limit) == 0x22c4);
    assert!(core::mem::offset_of!(PowerControllerG16, fast_die_max_c) == 0x22f8);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_clear_bytes) == 0x2518);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_a200) == 0x272a);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_inv200) == 0x2732);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_kp) == 0x273a);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_scale_65536) == 0x2746);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_ki) == 0x274a);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_neg_slope) == 0x2752);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_min_scaled) == 0x2756);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_max_a) == 0x275a);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_max_b) == 0x275e);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_ref_f) == 0x2766);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_limit) == 0x276a);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_delta) == 0x2772);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_max_c) == 0x279e);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_release) == 0x27ba);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_cfg_27d2) == 0x27d2);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_f64) == 0x27d6);
    assert!(core::mem::offset_of!(PowerControllerG16, turbo_tail_65536) == 0x27da);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_hdr_max_scaled) == 0x2870);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_enable) == 0x28c0);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_max_power_a) == 0x28c8);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_max_power_b) == 0x28cc);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_max_power_c) == 0x28d0);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_tgt_alpha) == 0x28dc);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_tgt_inv) == 0x28e0);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_tgt_count_x4) == 0x28e4);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_tgt_duration_ms) == 0x28e8);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_tgt_clocks) == 0x28ec);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_count_x4) == 0x29bc);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_alpha) == 0x29c8);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_inv) == 0x29d0);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_ki) == 0x29d8);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_scale_65536) == 0x29e4);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_kp) == 0x29e8);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_duty) == 0x29f4);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_max_a) == 0x29f8);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_max_b) == 0x29fc);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_max_power_f) == 0x2a04);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_max_power_mw) == 0x2a08);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_duration_ms) == 0x2a14);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_clocks) == 0x2a1c);
    assert!(core::mem::offset_of!(PowerControllerG16, avg_max_c) == 0x2a3c);
    assert!(core::mem::offset_of!(PowerControllerG16, se_cfg_a) == 0x2b4c);
    assert!(core::mem::offset_of!(PowerControllerG16, se_cfg_b) == 0x2b50);
    assert!(core::mem::offset_of!(PowerControllerG16, se1_alpha) == 0x2b58);
    assert!(core::mem::offset_of!(PowerControllerG16, se2_alpha) == 0x2b5c);
    assert!(core::mem::offset_of!(PowerControllerG16, se1_inv) == 0x2b60);
    assert!(core::mem::offset_of!(PowerControllerG16, se2_inv) == 0x2b64);
    assert!(core::mem::offset_of!(PowerControllerG16, se1_ki) == 0x2b68);
    assert!(core::mem::offset_of!(PowerControllerG16, se2_ki) == 0x2b6c);
    assert!(core::mem::offset_of!(PowerControllerG16, se_scale_65536) == 0x2b74);
    assert!(core::mem::offset_of!(PowerControllerG16, se1_kp) == 0x2b78);
    assert!(core::mem::offset_of!(PowerControllerG16, se2_kp) == 0x2b7c);
    assert!(core::mem::offset_of!(PowerControllerG16, se_base_ref) == 0x2b84);
    assert!(core::mem::offset_of!(PowerControllerG16, se_max_scaled) == 0x2b88);
    assert!(core::mem::offset_of!(PowerControllerG16, se_base_scaled) == 0x2b8c);
    assert!(core::mem::offset_of!(PowerControllerG16, se_micros_f) == 0x2b94);
    assert!(core::mem::offset_of!(PowerControllerG16, se_cfg_2b98) == 0x2b98);
    assert!(core::mem::offset_of!(PowerControllerG16, se1_duration_ms) == 0x2ba4);
    assert!(core::mem::offset_of!(PowerControllerG16, se2_duration_ms) == 0x2ba8);
    assert!(core::mem::offset_of!(PowerControllerG16, se1_clocks) == 0x2bac);
    assert!(core::mem::offset_of!(PowerControllerG16, se2_clocks) == 0x2bb4);
    assert!(core::mem::offset_of!(PowerControllerG16, se_tail_65536) == 0x2bc0);
    assert!(core::mem::offset_of!(PowerControllerG16, se_micros) == 0x2be8);
    assert!(core::mem::offset_of!(PowerControllerG16, se_window_ticks) == 0x2bec);
    assert!(core::mem::offset_of!(PowerControllerG16, se_cfg_2bf0) == 0x2bf0);
    assert!(core::mem::offset_of!(PowerControllerG16, se_cfg_2bf4) == 0x2bf4);
    assert!(core::mem::offset_of!(PowerControllerG16, se_cfg_2bf8) == 0x2bf8);
    assert!(core::mem::offset_of!(PowerControllerG16, se_cfg_2bfc) == 0x2bfc);
    assert!(core::mem::offset_of!(PowerControllerG16, se_cfg_2c00) == 0x2c00);
    assert!(core::mem::offset_of!(PowerControllerG16, se_end_65536) == 0x2c30);
    assert!(core::mem::offset_of!(PowerControllerG16, se_end_duty) == 0x2c40);
    assert!(core::mem::offset_of!(PowerControllerG16, se_end_max_scaled) == 0x2c44);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_count) == 0x2e2c);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_a32) == 0x2e38);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_inv32) == 0x2e40);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_kp) == 0x2e48);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_scale_65536) == 0x2e54);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_ki) == 0x2e58);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_min_scaled) == 0x2e64);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_max_a) == 0x2e68);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_max_b) == 0x2e6c);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_max_c) == 0x2e78);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_max_d) == 0x2eac);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_ref_100) == 0x2eec);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_sensor_mask) == 0x2f08);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_ref_125) == 0x2f10);
    assert!(core::mem::offset_of!(PowerControllerG16, ceil_enable) == 0x2f14);
    assert!(core::mem::offset_of!(PowerControllerG16, thermal_context) == 0x3b50);
    assert!(core::mem::offset_of!(PowerControllerG16, thermal_sensor_mask) == 0x3b58);
    assert!(core::mem::offset_of!(PowerControllerG16, thermal_enable) == 0x3b60);
    assert!(core::mem::offset_of!(PowerControllerG16, aux_f5) == 0x5b64);
    assert!(core::mem::offset_of!(PowerControllerG16, auxiliary) == 0x6318);
    assert!(core::mem::offset_of!(PowerControllerG16, sensor_g0tr) == 0x6320);
    assert!(core::mem::offset_of!(PowerControllerG16, sensor_g1tr) == 0x6324);
    assert!(core::mem::offset_of!(PowerControllerG16, sensor_g2tr) == 0x6328);
    assert!(core::mem::offset_of!(PowerControllerG16, sensor_g3tr) == 0x632c);
    assert!(core::mem::offset_of!(PowerControllerG16, sensor_cluster_mask) == 0x6360);
    assert!(core::mem::offset_of!(PowerControllerG16, sensor_r0tr) == 0x6368);
    assert!(core::mem::offset_of!(PowerControllerG16, sensor_enable) == 0x6370);
    assert!(core::mem::offset_of!(PowerControllerG16, sensor_g0t0) == 0x6388);
    assert!(core::mem::offset_of!(PowerControllerG16, sensor_g0t1) == 0x638c);
    assert!(core::mem::offset_of!(PowerControllerG16, sensor_g0eb) == 0x6390);
    assert!(core::mem::offset_of!(PowerControllerG16, sensor_g0el) == 0x6394);
    assert!(core::mem::offset_of!(PowerControllerG16, magic_or_entropy) == 0x63d4);
    assert!(core::mem::size_of::<Extra0G16G>() == 0x680);
    assert!(core::mem::offset_of!(Extra0G16G, avg_count) == 0x10);
    assert!(core::mem::offset_of!(Extra0G16G, avg_ki) == 0x14);
    assert!(core::mem::offset_of!(Extra0G16G, avg_kp) == 0x18);
    assert!(core::mem::offset_of!(Extra0G16G, avg_duty) == 0x1c);
    assert!(core::mem::offset_of!(Extra0G16G, avg_enable) == 0x20);
    assert!(core::mem::offset_of!(Extra0G16G, fast_die_limit) == 0xc8);
    assert!(core::mem::offset_of!(Extra0G16G, fast_die_release) == 0xcc);
    assert!(core::mem::offset_of!(Extra0G16G, fast_die_kp) == 0xd8);
    assert!(core::mem::offset_of!(Extra0G16G, fast_die_ki) == 0xdc);
    assert!(core::mem::offset_of!(Extra0G16G, turbo_limit) == 0xf0);
    assert!(core::mem::offset_of!(Extra0G16G, turbo_release) == 0xf4);
    assert!(core::mem::offset_of!(Extra0G16G, turbo_ki) == 0x108);
    assert!(core::mem::offset_of!(Extra0G16G, turbo_kp) == 0x10c);
    assert!(core::mem::offset_of!(Extra0G16G, pid_period_ref) == 0x110);
    assert!(core::mem::offset_of!(Extra0G16G, ppm_enable) == 0x128);
    assert!(core::mem::offset_of!(Extra0G16G, ppm_max_power) == 0x12c);
    assert!(core::mem::offset_of!(Extra0G16G, ppm_kp) == 0x130);
    assert!(core::mem::offset_of!(Extra0G16G, ppm_headroom_f) == 0x134);
    assert!(core::mem::offset_of!(Extra0G16G, ceil_ki) == 0x604);
    assert!(core::mem::offset_of!(Extra0G16G, ceil_kp) == 0x608);
    assert!(core::mem::offset_of!(Extra0G16G, ceil_window) == 0x60c);
    assert!(core::mem::offset_of!(Extra0G16G, ceil_max) == 0x610);
    assert!(core::mem::offset_of!(Extra0G16G, ceil_min) == 0x620);
    assert!(core::mem::size_of::<BundleG17PExt>() == 0x8);
    assert!(core::mem::offset_of!(BundleG17PExt, sec_ctrl_state) == 0x0);
};


/// Common `HardwareData` prefix bytes shared by `G16S`, `G16C`, and `G17P`.
const COMMON_PREFIX: &[(usize, &[u8])] = &[
    (0x004, &[0x6f, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0xff]),
    (
        0x014,
        &[
            0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x80,
            0xff, 0xff, 0xff, 0x02, 0x00, 0x00,
        ],
    ),
    (0x0e0, &[0x08, 0x20]),
    (0x0ea, &[0x08, 0x20]),
    (
        0x0f4,
        &[
            0x08, 0x20, 0x00, 0x00, 0xcb, 0x24, 0x00, 0x00, 0xfa, 0x2c, 0x8a, 0xc9, 0xcb, 0x24,
            0xf6, 0xf4, 0x17, 0xe9, 0x77, 0x18, 0xcb, 0x24, 0xd9, 0x38, 0x00, 0x00, 0xab, 0xbd,
        ],
    ),
    (
        0x2d9,
        &[
            0x20, 0xf8, 0xff, 0xdb, 0x2c, 0x2d, 0xd3, 0x00, 0x20, 0x00, 0xf5, 0x26, 0xe9, 0xda,
            0x21, 0x00, 0x20, 0xb6, 0x38, 0x08, 0x00, 0x42, 0xc7,
        ],
    ),
    (0x3e0, &[0xe0, 0x7f]),
    (0x3ea, &[0xe0, 0x7f]),
    (0x3f4, &[0xe0, 0x7f, 0x00, 0x00, 0x00, 0x80]),
    (0x403, &[0x80]),
    (0x40d, &[0x80]),
    (
        0x5d8,
        &[
            0x45, 0x26, 0x23, 0x4b, 0x98, 0x0e, 0x00, 0x00, 0x5f, 0xea, 0xa2, 0xd5, 0xff, 0x3f,
            0x00, 0x40, 0x00, 0x40, 0x5e, 0xca, 0xa2, 0xf5, 0x00, 0x40,
        ],
    ),
];

/// Unused `G16S`/`G16C` MMIO table slots whose `flags` word is still marked
/// [`MmioAccess::ReadWrite`] (`2`).
const G16_UNMAPPED_MMIO_SLOTS: &[usize] = &[2, 5, 6, 7, 8, 27, 30, 38, 42, 46, 47, 48, 49, 52];

/// Static baseline policy bytes inside `HardwareData` on `G17P` (A18 Pro / Neo).
const G17P_HWDATA_OVERLAYS: &[(usize, &[u8])] = &[
    (0x0028, &[0x00, 0x00, 0x40, 0x81, 0x21, 0xfc, 0xff, 0xff]),
    (
        0x0e94,
        &[
            0x01, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
            0x00, 0x00, 0x01,
        ],
    ),
    (
        0x0eb8,
        &[
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xc0, 0x5d, 0x00, 0x00,
            0x01, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00,
            0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
        ],
    ),
    (0x0f04, &[0x1f]),
    (0x0f24, &[0x04]),
    (0x0f34, &[0x01, 0x00, 0x00, 0x00, 0x01]),
    (0x0f4c, &[0x31]),
    (0x0f6c, &[0x01]),
    (0x0f88, &[0x06, 0x00, 0x00, 0x00, 0x01]),
    (0x0fac, &[0x01]),
    (
        0x0fb8,
        &[
            0x1e, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x0a,
        ],
    ),
    (0x1cd8, &[0x0a]),
    (
        0x2544,
        &[
            0x04, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x07, 0x00,
            0x00, 0x00, 0x07,
        ],
    ),
    (
        0x2568,
        &[0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01],
    ),
    (
        0x26ad,
        &[
            0x80, 0x5d, 0x01, 0x20, 0xfc, 0xff, 0xff, 0x01, 0x00, 0x00, 0x00, 0x01,
        ],
    ),
    (0x26e8, &[0x01]),
    (0x3d98, &[0xff, 0xff, 0xff, 0xff]),
    (0x3db0, &[0xff, 0xff, 0xff, 0xff]),
];

/// IEEE-754 `1.02f` scale factor (`0x3f82_8f5c`) populated across 11 pstates.
const SCALE_1_02_BITS: u32 = 0x3f82_8f5c;

/// Hardware-calibrated firmware bundle overlay words for `G17P` (A18 Pro / Neo,
/// macOS 26.6.2 ABI) written into the `0x28000`-byte shared bundle.
#[rustfmt::skip]
pub(crate) const G17P_BUNDLE_OVERLAYS: &[(usize, &[u8])] = &[
    (0x80ac, &[0x6]),
    (0x80b8, &[0x1]),
    (0x8177, &[0xac, 0xd]),
    (0x817b, &[0xe8, 0x3]),
    (0x817f, &[0xb8, 0xb]),
    (0x8183, &[0xe8, 0x3]),
    (0x8187, &[0xe8, 0x3]),
    (0x818b, &[0x64]),
    (0x818f, &[0x20]),
    (0x81b4, &[0x4]),
    (0x81c2, &[0x78, 0x3f]),
    (0x81cb, &[0x3d]),
    (0x81d2, &[0xa0, 0x40]),
    (0x81de, &[0x80, 0x47]),
    (0x81e2, &[0x70, 0x41]),
    (0x81ec, &[0x84, 0x3]),
    (0x81f0, &[0xe8, 0x3]),
    (0x81f4, &[0xe8, 0x3]),
    (0x8200, &[0xe8, 0x3]),
    (0x8234, &[0xe8, 0x3]),
    (0x8274, &[0x64]),
    (0x8290, &[0x2a, 0x8]),
    (0x8298, &[0x7d]),
    (0x829c, &[0x1]),
    (0x8ee0, &[0xae, 0x18]),
    (0x8ee8, &[0x1]),
    (0xaeec, &[0xcd, 0xcc, 0xc8, 0x41, 0xcd, 0xcc, 0xc8, 0x41]),
    (0xb5e4, &[0x1]),
    (0xb5e8, &[0xf4, 0x1]),
    (0xb5ec, &[0x6]),
    (0xb5f0, &[0xd4, 0x30]),
    (0xb5f4, &[0xd4, 0x30]),
    (0xb5f8, &[0xd4, 0x30]),
    (0xb5fc, &[0xd4, 0x30]),
    (0xb600, &[0xd4, 0x30]),
    (0xb604, &[0xd4, 0x30]),
    (0xb608, &[0xa0, 0xf]),
    (0xb61c, &[0xd4, 0x30]),
    (0xb620, &[0xd4, 0x30]),
    (0xb624, &[0xd4, 0x30]),
    (0xb628, &[0xd4, 0x30]),
    (0xb62c, &[0xd4, 0x30]),
    (0xb630, &[0x1]),
    (0xb7a8, &[0x1]),
    (0xb7b4, &[0xcd, 0xcc, 0x4c, 0x42]),
    (0xb7f5, &[0x80, 0x6, 0x44]),
    (0xb834, &[0x9a, 0x99, 0xc9, 0x41]),
    (0xb8e0, &[0x6a, 0x18]),
    (0x3d98, &[0xff, 0xff, 0xff, 0xff]),
    (0x3db0, &[0xff, 0xff, 0xff, 0xff]),
    (0x3d98, &[0xff, 0xff, 0xff, 0xff]),
    (0x3db0, &[0xff, 0xff, 0xff, 0xff]),
    (0x5245, &[0xdc, 0x5, 0x0, 0x0, 0xdc, 0x5, 0x0, 0x0, 0x0, 0x0, 0x0, 0x4, 0x0, 0x0, 0x0, 0x0, 0x0, 0x80, 0x3f]),
    (0x526c, &[0x1, 0x0, 0x0, 0x0, 0x1]),
    (0x5280, &[0x64, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x64]),
    (0x52a0, &[0x4, 0x0, 0x0, 0x0, 0x0, 0x0, 0x80, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x1]),
    (0x52c0, &[0x64, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x64]),
    (0x5300, &[0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f]),
    (0x5bf8, &[0x71, 0x2]),
    (0x5c04, &[0x9f, 0x2e, 0x7f, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x54, 0x61, 0x51, 0x3b, 0x0, 0x0, 0x0, 0x0, 0x86, 0x95, 0xa5, 0x3c]),
    (0x5c21, &[0x38, 0x15, 0x46, 0xdb, 0xf, 0xa9, 0x40, 0x0, 0x0, 0x0, 0x0, 0x44, 0x73, 0xd6, 0xbd, 0x28, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0xe8, 0x3]),
    (0x5c44, &[0x4e, 0x25]),
    (0x5c78, &[0xe8, 0x3]),
    (0x5cb0, &[0x4]),
    (0x5cc6, &[0x80, 0x3f, 0x0, 0x0, 0x0, 0x0, 0xcd, 0xcc, 0xcc, 0x40]),
    (0x5cda, &[0x80, 0x47, 0x0, 0x0, 0x0, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x28, 0x0, 0x0, 0x0, 0xe8, 0x3]),
    (0x5cfc, &[0x4e, 0x25]),
    (0x5d08, &[0x10, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xdc, 0x5]),
    (0x5d68, &[0x5c, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x64, 0x0, 0x0, 0x0, 0x22, 0x0, 0x0, 0x0, 0x6, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x6, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xcd, 0xcc, 0x4c, 0x3f, 0xb6, 0xf3, 0x7d, 0x3f, 0xcd, 0xcc, 0x4c, 0x3e, 0x6f, 0x12, 0x3, 0x3c, 0xd8, 0xd4, 0x69, 0x3f, 0xd8, 0xd4, 0x69, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xbe, 0x42, 0xc3, 0xf5, 0x64, 0x40, 0xc3, 0xf5, 0x64, 0x40, 0x36, 0x94, 0x17, 0x41, 0x64, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0x64]),
    (0x5dcc, &[0x5c]),
    (0x5e00, &[0x64]),
    (0x5e20, &[0x1, 0x4, 0x0, 0x0, 0x0, 0x64, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x40, 0x1f, 0x0, 0x0, 0xc8, 0x0, 0x0, 0x0, 0xa0, 0xf, 0x0, 0x0, 0xc8, 0x0, 0x0, 0x0, 0xd0, 0x7, 0x0, 0x0, 0xc8, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0xc8, 0x0, 0x0, 0x0, 0x1]),
    (0x5ea4, &[0x1]),
    (0x5ed0, &[0x1]),
    (0x6ed7, &[0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f]),
    (0x74da, &[0x80, 0x47, 0x0, 0x0, 0x20, 0x42, 0x0, 0x0, 0x7a, 0x44, 0xbe, 0x5]),
    (0x74f8, &[0x28]),
    (0x7502, &[0xc8, 0x42, 0xe8, 0x3, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xcd, 0xcc, 0x4c, 0x3f, 0xcd, 0xcc, 0x4c, 0x3e]),
    (0x7550, &[0x2a, 0x8, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x40, 0x1f, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x4]),
    (0x7576, &[0x80, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x19, 0x4, 0x16, 0x41]),
    (0x758a, &[0x80, 0x47, 0x52, 0xb8, 0xa2, 0x41, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x28, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0xe8, 0x3]),
    (0x75ac, &[0xf8, 0x2a]),
    (0x75e0, &[0xe8, 0x3]),
    (0x77fc, &[0x6, 0x0, 0x0, 0x42]),
    (0x7a12, &[0x52, 0xb8, 0x7e, 0x3f, 0x0, 0x0, 0x0, 0x0, 0xa, 0xd7, 0xa3, 0x3b, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xc8, 0x43]),
    (0x7a30, &[0x80, 0x47, 0x0, 0x0, 0xc8, 0x42, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xc8, 0xba, 0x84, 0x3, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x80, 0x3b, 0x45, 0xac, 0x26]),
    (0x7a86, &[0xe8, 0x3]),
    (0x7aa2, &[0xc8]),
    (0x7b58, &[0xe8, 0x3]),
    (0x7b6c, &[0x1]),
    (0x7ba0, &[0x1, 0x1, 0x0, 0x0, 0x0, 0x4]),
    (0x7bbd, &[0x3f, 0x2, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x1]),
    (0x7bdd, &[0x40, 0x2, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x1]),
    (0x7bfd, &[0x41, 0x2]),
    (0x7c48, &[0x1, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x4e, 0x25, 0x0, 0x0, 0x4e, 0x25, 0x0, 0x0, 0x4e, 0x25]),
    (0x7c6a, &[0x80, 0x3f, 0x4, 0x0, 0x0, 0x0, 0x10, 0x0, 0x0, 0x0, 0x0, 0xdc, 0x5]),
    (0x7d44, &[0x3c]),
    (0x7d50, &[0xef, 0xee, 0x6e, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x89, 0x88, 0x88, 0x3d, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x3f]),
    (0x7d6e, &[0x80, 0x47, 0x0, 0x0, 0x88, 0x40, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x28, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x38, 0x15, 0x46, 0x4e, 0x25]),
    (0x7d9c, &[0xf0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xe4, 0x57]),
    (0x7dc4, &[0xe8, 0x3]),
    (0x7e04, &[0x1]),
    (0x7ed4, &[0x32, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x39, 0x8e, 0x63, 0x3f, 0xab, 0xaa, 0x2a, 0x3f, 0x39, 0x8e, 0xe3, 0x3d, 0xab, 0xaa, 0xaa, 0x3e, 0xcd, 0xcc, 0x4c, 0xbf, 0xcd, 0xcc, 0x4c, 0xbf, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x80, 0x47, 0x0, 0x0, 0xa0, 0xc0, 0x0, 0x0, 0xa0, 0xc0, 0x0, 0x0, 0x0, 0x0, 0x64, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0x64]),
    (0x7f1e, &[0x7a, 0x46, 0x78, 0x5]),
    (0x7f2c, &[0x90, 0x0, 0x0, 0x0, 0x30, 0x0, 0x0, 0x0, 0x0, 0xbc, 0x34, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x94, 0x11]),
    (0x7f4a, &[0x80, 0x47]),
    (0x7f70, &[0x80, 0x3e, 0x0, 0x0, 0x2, 0x0, 0x0, 0x0, 0xc4, 0x9, 0x0, 0x0, 0xd, 0x2, 0x0, 0x0, 0x2, 0x0, 0x0, 0x0, 0x4, 0x0, 0x0, 0x0, 0x32]),
    (0x7fba, &[0x80, 0x47]),
    (0x7fc8, &[0x28, 0x0, 0x0, 0x0, 0xe8, 0x3]),
    (0xd245, &[0xdc, 0x5, 0x0, 0x0, 0xdc, 0x5, 0x0, 0x0, 0x0, 0x0, 0x0, 0x4, 0x0, 0x0, 0x0, 0x0, 0x0, 0x80, 0x3f]),
    (0xd26c, &[0x1, 0x0, 0x0, 0x0, 0x1]),
    (0xd280, &[0x64, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x64]),
    (0xd2a0, &[0x4, 0x0, 0x0, 0x0, 0x0, 0x0, 0x80, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x1]),
    (0xd2c0, &[0x64, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x64]),
    (0xd300, &[0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f]),
    (0xdbf8, &[0x71, 0x2]),
    (0xdc04, &[0x9f, 0x2e, 0x7f, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x54, 0x61, 0x51, 0x3b, 0x0, 0x0, 0x0, 0x0, 0x86, 0x95, 0xa5, 0x3c]),
    (0xdc21, &[0x38, 0x15, 0x46, 0xdb, 0xf, 0xa9, 0x40, 0x0, 0x0, 0x0, 0x0, 0x44, 0x73, 0xd6, 0xbd, 0x28, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0xe8, 0x3]),
    (0xdc44, &[0x4e, 0x25]),
    (0xdc78, &[0xe8, 0x3]),
    (0xdcb0, &[0x4]),
    (0xdcc6, &[0x80, 0x3f, 0x0, 0x0, 0x0, 0x0, 0xcd, 0xcc, 0xcc, 0x40]),
    (0xdcda, &[0x80, 0x47, 0x0, 0x0, 0x0, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x28, 0x0, 0x0, 0x0, 0xe8, 0x3]),
    (0xdcfc, &[0x4e, 0x25]),
    (0xdd08, &[0x10, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xdc, 0x5]),
    (0xdd68, &[0x5c, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x64, 0x0, 0x0, 0x0, 0x22, 0x0, 0x0, 0x0, 0x6, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x6, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xcd, 0xcc, 0x4c, 0x3f, 0xb6, 0xf3, 0x7d, 0x3f, 0xcd, 0xcc, 0x4c, 0x3e, 0x6f, 0x12, 0x3, 0x3c, 0xd8, 0xd4, 0x69, 0x3f, 0xd8, 0xd4, 0x69, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xbe, 0x42, 0xc3, 0xf5, 0x64, 0x40, 0xc3, 0xf5, 0x64, 0x40, 0x36, 0x94, 0x17, 0x41, 0x64, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0x64]),
    (0xddcc, &[0x5c]),
    (0xde00, &[0x64]),
    (0xde20, &[0x1, 0x4, 0x0, 0x0, 0x0, 0x64, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x40, 0x1f, 0x0, 0x0, 0xc8, 0x0, 0x0, 0x0, 0xa0, 0xf, 0x0, 0x0, 0xc8, 0x0, 0x0, 0x0, 0xd0, 0x7, 0x0, 0x0, 0xc8, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0xc8, 0x0, 0x0, 0x0, 0x1]),
    (0xdea4, &[0x1]),
    (0xded0, &[0x1]),
    (0xeed7, &[0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff]),
    (0xd245, &[0xdc, 0x5, 0x0, 0x0, 0xdc, 0x5, 0x0, 0x0, 0x0, 0x0, 0x0, 0x4, 0x0, 0x0, 0x0, 0x0, 0x0, 0x80, 0x3f]),
    (0xd26c, &[0x1, 0x0, 0x0, 0x0, 0x1]),
    (0xd280, &[0x64, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x64]),
    (0xd2a0, &[0x4, 0x0, 0x0, 0x0, 0x0, 0x0, 0x80, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x1]),
    (0xd2c0, &[0x64, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x64]),
    (0xd300, &[0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f, 0x5c, 0x8f, 0x82, 0x3f]),
    (0xdbf8, &[0x71, 0x2]),
    (0xdc04, &[0x9f, 0x2e, 0x7f, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x54, 0x61, 0x51, 0x3b, 0x0, 0x0, 0x0, 0x0, 0x86, 0x95, 0xa5, 0x3c]),
    (0xdc21, &[0x38, 0x15, 0x46, 0xdb, 0xf, 0xa9, 0x40, 0x0, 0x0, 0x0, 0x0, 0x44, 0x73, 0xd6, 0xbd, 0x28, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0xe8, 0x3]),
    (0xdc44, &[0x4e, 0x25]),
    (0xdc78, &[0xe8, 0x3]),
    (0xdcb0, &[0x4]),
    (0xdcc6, &[0x80, 0x3f, 0x0, 0x0, 0x0, 0x0, 0xcd, 0xcc, 0xcc, 0x40]),
    (0xdcda, &[0x80, 0x47, 0x0, 0x0, 0x0, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x28, 0x0, 0x0, 0x0, 0xe8, 0x3]),
    (0xdcfc, &[0x4e, 0x25]),
    (0xdd08, &[0x10, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xdc, 0x5]),
    (0xdd68, &[0x5c, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x64, 0x0, 0x0, 0x0, 0x22, 0x0, 0x0, 0x0, 0x6, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x6, 0x0, 0x0, 0x0, 0x1, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xcd, 0xcc, 0x4c, 0x3f, 0xb6, 0xf3, 0x7d, 0x3f, 0xcd, 0xcc, 0x4c, 0x3e, 0x6f, 0x12, 0x3, 0x3c, 0xd8, 0xd4, 0x69, 0x3f, 0xd8, 0xd4, 0x69, 0x3f, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0xbe, 0x42, 0xc3, 0xf5, 0x64, 0x40, 0xc3, 0xf5, 0x64, 0x40, 0x36, 0x94, 0x17, 0x41, 0x64, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0x64]),
    (0xddcc, &[0x5c]),
    (0xde00, &[0x64]),
    (0xde20, &[0x1, 0x4, 0x0, 0x0, 0x0, 0x64, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x0, 0x40, 0x1f, 0x0, 0x0, 0xc8, 0x0, 0x0, 0x0, 0xa0, 0xf, 0x0, 0x0, 0xc8, 0x0, 0x0, 0x0, 0xd0, 0x7, 0x0, 0x0, 0xc8, 0x0, 0x0, 0x0, 0xe8, 0x3, 0x0, 0x0, 0xc8, 0x0, 0x0, 0x0, 0x1]),
    (0xdea4, &[0x1]),
    (0xded0, &[0x1]),
    (0xeed7, &[0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff, 0x7f, 0xff]),
];

fn apply_byte_runs(out: &mut [u8], runs: &[(usize, &[u8])]) -> Result<(), WireError> {
    for &(off, bytes) in runs {
        let end = off.checked_add(bytes.len()).ok_or(WireError::Overflow)?;
        if end > out.len() {
            return Err(WireError::InvalidSize);
        }
        out[off..end].copy_from_slice(bytes);
    }
    Ok(())
}

fn fill_clock_table(
    tbl: &mut ClockTable,
    freqs_mhz: &[u32; 11],
    columns: usize,
    voltage: impl Fn(usize, usize) -> (u32, u32),
) {
    tbl.freqs_mhz.fill(0u32.into());
    for row in &mut tbl.core_mv {
        row.fill(0u32.into());
    }
    for row in &mut tbl.mem_mv[..11] {
        row.fill(0u32.into());
    }
    for state in 0..11 {
        tbl.freqs_mhz[state] = freqs_mhz[state].into();
        for col in 0..columns {
            let (core_mv, mem_mv) = voltage(state, col);
            tbl.core_mv[state][col] = core_mv.into();
            tbl.mem_mv[state][col] = mem_mv.into();
        }
    }
}

/// Extract the 11-entry core OPP ladder `(freq_a, freq_b, core_mv, mem_mv,
/// cluster_core, cluster_mem, index_a, index_b, rel_a, rel_b)` from DT.
struct OppLadder {
    freq_a: [u32; 11],
    freq_b: [u32; 11],
    core_mv: [u32; 11],
    mem_mv: [u32; 11],
    cluster_core: [[u32; 4]; 11],
    cluster_mem: [[u32; 4]; 11],
    index_a: [u32; 11],
    index_b: [u32; 11],
    rel_a: [u32; 11],
    rel_b: [u32; 11],
}

impl OppLadder {
    fn from_dt(dt: &DeviceTreeConfig, chip: &ChipConfig) -> Result<Self, WireError> {
        let clusters = usize::from(chip.boot_profile.clusters);
        if dt.core_opps.len() != 11 || clusters == 0 || clusters > 4 {
            return Err(WireError::Invalid);
        }
        let mut out = Self {
            freq_a: [0; 11],
            freq_b: [0; 11],
            core_mv: [0; 11],
            mem_mv: [0; 11],
            cluster_core: [[0; 4]; 11],
            cluster_mem: [[0; 4]; 11],
            index_a: [0; 11],
            index_b: [0; 11],
            rel_a: [0; 11],
            rel_b: [0; 11],
        };
        for (i, opp) in dt.core_opps.iter().enumerate() {
            out.freq_a[i] =
                u32::try_from(opp.freq_hz / 1_000_000).map_err(|_| WireError::Overflow)?;
            out.freq_b[i] = u32::try_from(opp.alternate_freq_hz.unwrap_or(opp.freq_hz) / 1_000_000)
                .map_err(|_| WireError::Overflow)?;
            if let Some(idx) = opp.perf_index {
                out.index_a[i] = idx[0];
                out.index_b[i] = idx[1];
            } else {
                out.index_a[i] = i as u32;
                out.index_b[i] = i as u32;
            }
            if let Some(rel) = opp.relative_power {
                out.rel_a[i] = rel[0];
                out.rel_b[i] = rel[1];
            }
            for c in 0..clusters {
                let cv = opp
                    .core_microvolts
                    .get(c)
                    .or_else(|| opp.core_microvolts.first())
                    .copied()
                    .ok_or(WireError::Invalid)?;
                let mv = opp
                    .sram_microvolts
                    .get(c)
                    .or_else(|| opp.sram_microvolts.first())
                    .copied()
                    .unwrap_or(cv);
                out.cluster_core[i][c] = cv / 1000;
                out.cluster_mem[i][c] = mv / 1000;
            }
            out.core_mv[i] = out.cluster_core[i][0];
            out.mem_mv[i] = out.cluster_mem[i][0];
        }
        // Qualified T604x (M4 Pro/Max) active ladder: group 5 uses row 6 on both branches.
        if matches!(chip.abi, ChipAbi::G16S | ChipAbi::G16C)
            && out.index_a[5] == 6
            && out.index_b[5] == 5
        {
            out.freq_b[5] = out.freq_a[5];
            out.index_b[5] = out.index_a[5];
        }
        Ok(out)
    }
}

/// Encode the `0x3db4`-byte `HardwareData` prefix for `G16S` (M4 Pro) or
/// `G16C` (M4 Max) directly into the caller's heap bundle slice.
pub(crate) fn encode_hwdata_g16(
    out: &mut [u8],
    chip: &ChipConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    mmio_entries: &[(usize, MmioRegionEntry)],
    hardware_status_va: u64,
    computed_va: u64,
    timestamp_va: u64,
    regions: &[HardwareRegionEntry; 2],
) -> Result<(), WireError> {
    if out.len() < HWDATA_SIZE || dt.cs_opps.is_empty() || dt.cs_opps.len() > 16 {
        return Err(WireError::Invalid);
    }
    let clusters = usize::from(chip.boot_profile.clusters);
    let ladder = OppLadder::from_dt(dt, chip)?;

    out[..HWDATA_SIZE].fill(0);
    apply_byte_runs(out, COMMON_PREFIX)?;

    let (head_bytes, tail_bytes) = out[..HWDATA_SIZE].split_at_mut(0x2544);
    let hw = HwDataG16Prefix::wire_from_bytes_mut(head_bytes)?;
    let tail = HwDataG16CTail::wire_from_bytes_mut(tail_bytes)?;

    // Static G16C baseline policy words
    hw.chip_id = 0x6041u32.into();
    hw.policy_ea4 = 1u32.into();
    hw.policy_eb8 = 1u32.into();
    hw.policy_ec0 = 1u32.into();
    hw.policy_ec8 = 1u32.into();
    hw.timer_khz = 24_000u32.into();
    hw.policy_ed4 = 1u32.into();
    hw.policy_ee0 = 1u32.into();
    hw.policy_ee4 = 1u32.into();
    hw.policy_ee8 = 1u32.into();
    hw.policy_f04 = 0x1fu32.into();
    hw.policy_f24 = 0x0700_2004u32.into();
    hw.policy_f28 = 6u32.into();
    hw.policy_f34 = 1u32.into();
    hw.policy_f38 = 1u32.into();
    hw.policy_f4c = 0x31u32.into();
    hw.policy_f6c = 1u32.into();
    hw.policy_f88 = 40u32.into();
    hw.policy_f8c = 0xffu32.into();
    hw.policy_fac = 1u32.into();
    hw.policy_fb8 = 0x1du32.into();
    hw.policy_fbc = 4u32.into();
    hw.policy_fc0 = 40u32.into();
    hw.max_pstate_a = 10u32.into();
    hw.max_pstate_b = 10u32.into();

    tail.policy_2544 = 5u32.into();
    tail.policy_2548 = 6u32.into();
    tail.policy_254c = 3u32.into();
    tail.policy_2550 = 7u32.into();
    tail.policy_2554 = 7u32.into();
    tail.core_count_mirror = 40u32.into();
    tail.policy_2578 = 1u32.into();
    tail.policy_25f4 = 2u32.into();
    tail.policy_25fc = 1u32.into();
    tail.policy_2610 = 1u32.into();
    tail.policy_2614 = 1u32.into();
    tail.policy_26c0 = 1u32.into();
    tail.policy_26c4 = 1u32.into();
    tail.policy_26f4 = 1u32.into();
    tail.sentinel_3d98 = u32::MAX.into();
    tail.sentinel_3db0 = u32::MAX.into();

    // G16S (M4 Pro, 20-core) typed overrides
    if chip.abi == crate::hw::ChipAbi::G16S {
        hw.chip_id_hdr = 0x6040u32.into();
        hw.core_count = 20u32.into();
        hw.core_count_copy = 20u32.into();
        hw.policy_f8c = 0x000fu32.into();
        hw.policy_fb8 = 0x001cu32.into();
        tail.core_count_mirror = 20u32.into();
    }

    // Static transport defaults (2 x [0, 1, 1, 1], channel_count = 46, 12 x u32::MAX)
    tail.transport.channel_count = 46u16.into();
    tail.transport.flag_group_0 = [0u32.into(), 1u32.into(), 1u32.into(), 1u32.into()];
    tail.transport.flag_group_1 = [0u32.into(), 1u32.into(), 1u32.into(), 1u32.into()];
    tail.transport.unassigned.fill(u32::MAX.into());

    // Mark unused MMIO table slots as RW (matching firmware expectations)
    for &slot in G16_UNMAPPED_MMIO_SLOTS {
        hw.mmio_table[slot].flags = (MmioAccess::ReadWrite as u32).to_le_bytes();
    }
    for &(slot, entry) in mmio_entries {
        if slot >= hw.mmio_table.len() {
            return Err(WireError::Invalid);
        }
        hw.mmio_table[slot] = entry;
    }

    let rev = dt
        .power
        .chip_revision
        .unwrap_or_else(|| u32::from(hw_id.raw_revision));
    let period_ms = dt
        .power
        .power_sample_period_ms
        .unwrap_or(chip.boot_profile.default_sample_period_ms);
    hw.timestamp_va = FwPtr::from_va(timestamp_va);
    hw.hardware_status = FwPtr::from_va(hardware_status_va);
    hw.rev_major = (rev >> 4).into();
    hw.rev_minor = (rev & 7).into();
    hw.gpc_enabled = u32::from(dt.power.gpc_enabled).into();
    hw.period_ms = period_ms.into();
    tail.computed_va = FwPtr::from_va(computed_va);

    let voltage = |state: usize, col: usize| {
        if col < clusters {
            (
                ladder.cluster_core[state][col],
                ladder.cluster_mem[state][col],
            )
        } else {
            (ladder.core_mv[state], ladder.mem_mv[state])
        }
    };
    fill_clock_table(&mut hw.table_a, &ladder.freq_a, 16, voltage);
    fill_clock_table(&mut hw.table_b, &ladder.freq_b, 4, voltage);

    const G16C_DEFAULT_REL_A: [u32; 11] = [0, 9, 18, 24, 29, 38, 48, 60, 68, 79, 100];
    const G16C_DEFAULT_REL_B: [u32; 11] = [0, 0, 22, 36, 47, 57, 68, 78, 84, 91, 100];
    let has_dt_rel = ladder.rel_a.iter().any(|&v| v != 0);
    for i in 0..11 {
        hw.freq_b_copy[i] = ladder.freq_b[i].into();
        hw.scale_102[i] = SCALE_1_02_BITS.into();
        hw.rel_a[i] = (if has_dt_rel {
            ladder.rel_a[i]
        } else {
            G16C_DEFAULT_REL_A[i]
        })
        .into();
        hw.rel_b[i] = (if has_dt_rel {
            ladder.rel_b[i]
        } else {
            G16C_DEFAULT_REL_B[i]
        })
        .into();
        hw.index_a[i] = ladder.index_a[i].into();
        hw.index_b[i] = ladder.index_b[i].into();
    }

    let cs_min_sram_uv = dt.power.csafr_min_sram_uv.unwrap_or(0);
    let cs_max = (dt.cs_opps.len() - 1) as u32;
    hw.cs_max_a = cs_max.into();
    hw.cs_max_b = cs_max.into();
    for (i, cs) in dt.cs_opps.iter().enumerate() {
        let mhz = u32::try_from(cs.freq_hz / 1_000_000).map_err(|_| WireError::Overflow)?;
        let core_mv = u64::from(cs.microvolts / 1000);
        let mem_mv = u64::from(cs.microvolts.max(cs_min_sram_uv) / 1000);
        hw.cs_freq_mhz[i] = mhz.into();
        hw.cs_core_mv[i] = core_mv.into();
        hw.cs_mem_mv[i] = mem_mv.into();
    }

    tail.regions = *regions;
    Ok(())
}

fn filter_coeffs(count: u32) -> Result<(SoftF32, SoftF32), WireError> {
    if count == 0 {
        return Err(WireError::Invalid);
    }
    let c = SoftF32::from_u32(count);
    Ok(((c - SoftF32::ONE) / c, SoftF32::ONE / c))
}

struct FilterParams {
    alpha: SoftF32,
    inv: SoftF32,
    count_x4: u32,
    duration_ms: u32,
    clocks: u64,
}

fn compute_filter(
    count: u32,
    period_ms: u32,
    override_ms: Option<u32>,
) -> Result<FilterParams, WireError> {
    let (alpha, inv) = filter_coeffs(count)?;
    let count_x4 = count.checked_mul(4).ok_or(WireError::Overflow)?;
    let duration_ms = count.checked_mul(period_ms).ok_or(WireError::Overflow)?;
    let clocks = u64::from(duration_ms.checked_mul(24_000).ok_or(WireError::Overflow)?);
    Ok(FilterParams {
        alpha,
        inv,
        count_x4,
        duration_ms: override_ms.unwrap_or(duration_ms),
        clocks,
    })
}

fn f32_bits(val: SoftF32) -> Result<u32, WireError> {
    if !val.is_finite() {
        return Err(WireError::Invalid);
    }
    Ok(val.to_bits())
}

fn f32_le(val: SoftF32) -> Result<Le32, WireError> {
    Ok(f32_bits(val)?.into())
}

/// Encode the `0x63d4`-byte `PowerController` block at `G16_POWER_OFFSET`
/// (`0x5240`) inside the `G16S`/`G16C` firmware bundle.
pub(crate) fn encode_power_controller_g16(
    out: &mut [u8],
    chip: &ChipConfig,
    dt: &DeviceTreeConfig,
    thermal_context_va: u64,
    auxiliary_va: u64,
) -> Result<(), WireError> {
    if out.len() < G16_POWER_SIZE {
        return Err(WireError::InvalidSize);
    }
    let period_ms = dt
        .power
        .power_sample_period_ms
        .unwrap_or(chip.boot_profile.default_sample_period_ms);
    let period_clocks = dt
        .power
        .power_sample_period_aic_clks
        .unwrap_or(chip.boot_profile.default_sample_period_aic_clks);
    let max_power_mw = dt
        .power
        .max_power_mw
        .unwrap_or(chip.boot_profile.default_max_power_mw);
    let max_freq_mhz = u32::try_from(dt.max_freq_mhz()).map_err(|_| WireError::Overflow)?;
    if period_ms == 0 || max_power_mw == 0 {
        return Err(WireError::Invalid);
    }

    let pc = PowerControllerG16::wire_init_in_slice(out)?;

    // Static G16C power-controller calibration baseline
    pc.perf_hdr0_count = 4u32.into();
    pc.perf_hdr0_one = 0x3f80_0000u32.into(); // 1.0f
    pc.perf_hdr0_flag_a = 1u32.into();
    pc.perf_hdr0_flag_b = 1u32.into();
    pc.perf_range0_min_idx = 0u32.into();
    pc.perf_range0_max_idx = 1u32.into();
    pc.perf_hdr0_scale = 100u32.into();
    pc.perf_hdr1_count = 4u32.into();
    pc.perf_hdr1_one = 0x3f80_0000u32.into();
    pc.perf_hdr1_flag_a = 1u32.into();
    pc.perf_hdr1_flag_b = 1u32.into();
    pc.perf_range1_min_idx = 0u32.into();
    pc.perf_range1_max_idx = 1u32.into();
    pc.perf_hdr1_scale = 100u32.into();
    pc.pid_period_ref = 625u32.into();
    pc.ppm_scale_65536 = 0x4780_0000u32.into(); // 65536.0f
    pc.perf_cfg_b40 = 6u32.into();
    pc.perf_cfg_b44 = 1u32.into();
    pc.perf_f95 = 0x42be_0000u32.into(); // 95.0f
    pc.freq_scale_65536 = 0x4780_0000u32.into();
    pc.freq_f100 = 0x42c8_0000u32.into(); // 100.0f
    pc.fast_die_count = 4u32.into();
    pc.fast_die_one = 0x3f80_0000u32.into();
    pc.fast_die_scale_65536 = 0x4780_0000u32.into();
    pc.fast_die_limit = 11_000u32.into();
    pc.turbo_kp = 0x43c8_0000u32.into(); // 400.0f
    pc.turbo_scale_65536 = 0x4780_0000u32.into();
    pc.turbo_ki = 0x42c8_0000u32.into(); // 100.0f
    pc.turbo_neg_slope = 0xbac8_0000u32.into(); // -100.0f / 65536.0f
    pc.turbo_min_scaled = 900u32.into();
    pc.turbo_max_a = 1000u32.into();
    pc.turbo_max_b = 1000u32.into();
    pc.turbo_ref_f = 0x453b_8000u32.into(); // 3000.0f
    pc.turbo_limit = 9900u32.into();
    pc.turbo_max_c = 1000u32.into();
    pc.turbo_release = 200u32.into();
    pc.avg_enable = 1u32.into();
    pc.avg_scale_65536 = 0x4780_0000u32.into();
    pc.se_cfg_a = 50u32.into();
    pc.se_cfg_b = 1u32.into();
    pc.se_scale_65536 = 0x4780_0000u32.into();
    pc.se_base_ref = 100u32.into();
    pc.se_cfg_2b98 = 1400u32.into();
    pc.se_tail_65536 = 0x4780_0000u32.into();
    pc.se_end_65536 = 0x4780_0000u32.into();
    pc.ceil_count = 4u32.into();
    pc.ceil_kp = 0x40a0_0000u32.into(); // 5.0f
    pc.ceil_scale_65536 = 0x4780_0000u32.into();
    pc.ceil_ki = 0x4170_0000u32.into(); // 15.0f
    pc.ceil_ref_100 = 100u32.into();
    pc.ceil_ref_125 = 125u32.into();
    pc.ceil_enable = 1u32.into();
    pc.thermal_enable = 1u32.into();
    pc.aux_f5 = 0x40a0_0000u32.into(); // 5.0f
    pc.sensor_g0tr = u32::from_be_bytes(*b"g0TR").into();
    pc.sensor_g1tr = u32::from_be_bytes(*b"g1TR").into();
    pc.sensor_g2tr = u32::from_be_bytes(*b"g2TR").into();
    pc.sensor_g3tr = u32::from_be_bytes(*b"g3TR").into();
    pc.sensor_cluster_mask = 0x0fu32.into();
    pc.sensor_r0tr = u32::from_be_bytes(*b"r0TR").into();
    pc.sensor_enable = 1u32.into();

    pc.fast_die_sensor_mask = 0x2a22_2aa2_2a22_2aa2u64.into();
    pc.ceil_sensor_mask = 0x2a22_2aa2_2a22_2aa2u64.into();
    pc.thermal_sensor_mask = 0x2a22_2aa2_2a22_2aa2u64.into();

    for i in 0..11 {
        pc.scale_102[i] = SCALE_1_02_BITS.into();
    }
    pc.power_halfwords.fill(0x7fffu16.into());

    // G16S (M4 Pro) typed power/sensor overrides
    if chip.abi == crate::hw::ChipAbi::G16S {
        pc.fast_die_limit = 10_100u32.into();
        pc.sensor_g2tr = 0u32.into();
        pc.sensor_g3tr = 0u32.into();
        pc.sensor_cluster_mask = 3u32.into();
        pc.fast_die_sensor_mask = 0x2a22_2aa2u64.into();
        pc.ceil_sensor_mask = 0x2a22_2aa2u64.into();
        pc.thermal_sensor_mask = 0x2a22_2aa2u64.into();
    }

    let max_scaled = 1000u32; // 100 * (11 - 1)
    let duty = 40u32;
    let base_scaled = 100u32; // perf_base_pstate = 1
    let utilization = dt.power.perf_tgt_utilization.unwrap_or(80);
    let target = utilization;
    let boost = 85u32;
    let maximum_f = SoftF32::from_u32(max_power_mw);
    let dt_sec = SoftF32::from_u32(period_ms) / SoftF32::from_u32(1000);
    let micros = period_ms.checked_mul(1000).ok_or(WireError::Overflow)?;

    pc.period_clocks_a = period_clocks.into();
    pc.period_clocks_b = period_clocks.into();

    // Primary power PID loop
    let (a, inv) = filter_coeffs(313)?;
    pc.pid_alpha = f32_le(a)?;
    pc.pid_inv = f32_le(inv)?;
    pc.pid_ki = 0x3ca5_9631u32.into(); // 0.0202129f
    pc.pid_kd = 0u32.into();
    pc.pid_max_power_f = f32_le(maximum_f)?;
    pc.pid_kp = 0x40a9_0fdfu32.into(); // 5.2831855f
    pc.pid_slope = f32_le(-SoftF32::from_u32(max_scaled) / maximum_f)?;
    pc.pid_duty = duty.into();
    pc.pid_max_a = max_scaled.into();
    pc.pid_max_b = max_scaled.into();
    pc.pid_max_c = max_scaled.into();
    pc.pid_max_power_mw = max_power_mw.into();
    pc.avg_max_power_a = max_power_mw.into();
    pc.avg_max_power_b = max_power_mw.into();
    pc.avg_max_power_c = max_power_mw.into();

    pc.se_end_duty = duty.into();
    pc.se_end_max_scaled = max_scaled.into();
    pc.freq_duty_f = f32_le(SoftF32::from_u32(duty))?;
    pc.freq_max_scaled_f = f32_le(SoftF32::from_u32(max_scaled))?;
    pc.freq_max_mhz = max_freq_mhz.into();
    pc.freq_duty = duty.into();
    pc.freq_max_scaled = max_scaled.into();
    pc.avg_hdr_max_scaled = max_scaled.into();
    let (a5, inv5) = filter_coeffs(5)?;
    pc.freq_a5 = f32_le(a5)?;
    pc.freq_inv5 = f32_le(inv5)?;

    // PPM loop
    let ppm = compute_filter((16 / period_ms).max(1), period_ms, Some(16))?;
    pc.ppm_alpha = f32_le(ppm.alpha)?;
    pc.ppm_inv = f32_le(ppm.inv)?;
    pc.ppm_ki = f32_le(dt_sec * SoftF32::from_bits(0x4188_0000))?; // 17.0f * dt
    pc.ppm_kd = 0u32.into();
    pc.ppm_kp = 0x3e99_999au32.into(); // 0.3f
    pc.ppm_count_x4 = ppm.count_x4.into();
    pc.ppm_duty = duty.into();
    pc.ppm_max_scaled = max_scaled.into();
    pc.ppm_max_power_mw = max_power_mw.into();
    pc.ppm_duration_ms = ppm.duration_ms.into();
    pc.ppm_clocks = ppm.clocks.into();

    // Performance / DVFS loop
    pc.perf_range0_base = base_scaled.into();
    pc.perf_range0_max = max_scaled.into();
    pc.perf_range1_base = base_scaled.into();
    pc.perf_range1_max = max_scaled.into();
    let (p1a, p1i) = filter_coeffs(5)?;
    let (p2a, p2i) = filter_coeffs(200)?;
    pc.perf_p1_alpha = f32_le(p1a)?;
    pc.perf_p2_alpha = f32_le(p2a)?;
    pc.perf_p1_inv = f32_le(p1i)?;
    pc.perf_p2_inv = f32_le(p2i)?;
    pc.perf_ki_a = 0x3f64_c986u32.into(); // 0.8937f
    pc.perf_ki_b = 0x3f64_c986u32.into();
    pc.perf_kd = 0u32.into();
    pc.perf_kp_a = 0x403e_a7efu32.into(); // 2.979f
    pc.perf_kp_b = 0x403e_a7efu32.into();
    pc.dvfs.slope_scale = f32_le(SoftF32::from_u32(max_scaled - base_scaled) / SoftF32::from_u32(95))?;
    pc.perf_target = target.into();
    pc.perf_boost = boost.into();
    pc.perf_cfg_b34 = 50u32.into();
    pc.perf_cfg_b38 = 6u32.into();
    pc.perf_cfg_b48 = 0u32.into();
    pc.dvfs.base_pstate = base_scaled.into();
    pc.dvfs.max_pstate = max_scaled.into();
    pc.dvfs.target_pstate = base_scaled.into();
    pc.dvfs.target_util = target.into();
    pc.dvfs.flag_20 = 0u32.into();
    pc.dvfs.active_pstate = base_scaled.into();

    // SE / utilization-engagement loop
    let se1 = compute_filter(9, period_ms, None)?;
    let se2 = compute_filter(3, period_ms, None)?;
    let neg50_dt = f32_le(SoftF32::from_bits(0xc248_0000) * dt_sec)?; // -50.0f * dt
    pc.se1_alpha = f32_le(se1.alpha)?;
    pc.se2_alpha = f32_le(se2.alpha)?;
    pc.se1_inv = f32_le(se1.inv)?;
    pc.se2_inv = f32_le(se2.inv)?;
    pc.se1_ki = neg50_dt;
    pc.se2_ki = neg50_dt;
    pc.se1_kp = 0xc0a0_0000u32.into(); // -5.0f
    pc.se2_kp = 0xc0a0_0000u32.into();
    pc.se_micros_f = f32_le(SoftF32::from_u32(micros))?;
    pc.se_max_scaled = max_scaled.into();
    pc.se_base_scaled = base_scaled.into();
    pc.se1_duration_ms = se1.duration_ms.into();
    pc.se2_duration_ms = se2.duration_ms.into();
    pc.se_micros = micros.into();
    pc.se_window_ticks = ((33 + period_ms / 2) / period_ms).into();
    pc.se_cfg_2bf0 = 2500u32.into();
    pc.se_cfg_2bf4 = 600u32.into();
    pc.se_cfg_2bf8 = 2u32.into();
    pc.se_cfg_2bfc = 4u32.into();
    pc.se_cfg_2c00 = 50u32.into();
    pc.se1_clocks = se1.clocks.into();
    pc.se2_clocks = se2.clocks.into();

    // Average power loop
    let avg_tgt = compute_filter(1, period_ms, None)?;
    pc.avg_tgt_alpha = f32_le(avg_tgt.alpha)?;
    pc.avg_tgt_inv = f32_le(avg_tgt.inv)?;
    pc.avg_tgt_count_x4 = avg_tgt.count_x4.into();
    pc.avg_tgt_duration_ms = avg_tgt.duration_ms.into();
    pc.avg_tgt_clocks = avg_tgt.clocks.into();
    pc.avg_ki = f32_le(SoftF32::from_bits(0x4070_0000) * dt_sec)?; // 3.75f * dt
    pc.avg_kp = 0x3f19_999au32.into(); // 0.6f
    pc.avg_max_power_f = f32_le(maximum_f)?;
    pc.avg_duty = duty.into();
    pc.avg_max_a = max_scaled.into();
    pc.avg_max_b = max_scaled.into();
    pc.avg_max_power_mw = max_power_mw.into();
    pc.avg_max_c = max_scaled.into();
    let avg = compute_filter((248 / period_ms).max(1), period_ms, None)?;
    pc.avg_count_x4 = avg.count_x4.into();
    pc.avg_duration_ms = avg.duration_ms.into();
    pc.avg_alpha = f32_le(avg.alpha)?;
    pc.avg_inv = f32_le(avg.inv)?;
    pc.avg_clocks = avg.clocks.into();

    // Fast-die0 thermal loop
    let fast_dt =
        SoftF32::from_u32(period_clocks) / SoftF32::from_u32(24_000) / SoftF32::from_u32(1000);
    let release = dt
        .power
        .fast_die0_release_temp
        .unwrap_or(chip.boot_profile.fast_die0_release_temp);
    pc.fast_die_release = release.saturating_mul(100).into();
    pc.fast_die_duty = duty.into();
    pc.fast_die_max_a = max_scaled.into();
    pc.fast_die_max_b = max_scaled.into();
    pc.fast_die_zero = 0u32.into();
    pc.fast_die_max_c = max_scaled.into();
    pc.fast_die_ki = f32_le(SoftF32::from_bits(0x442f_0000) * fast_dt)?; // 700.0f * fast_dt
    pc.fast_die_kp = 0x4208_0000u32.into(); // 34.0f

    // Turbo & auxiliary smoothing loops
    let (a200, inv200) = filter_coeffs(200)?;
    pc.turbo_clear_bytes = [0, 0];
    pc.turbo_a200 = f32_le(a200)?;
    pc.turbo_inv200 = f32_le(inv200)?;

    let (a32, inv32) = filter_coeffs(32)?;
    pc.ceil_a32 = f32_le(a32)?;
    pc.ceil_inv32 = f32_le(inv32)?;
    pc.ceil_min_scaled = (max_scaled - 100).into();
    pc.ceil_max_a = max_scaled.into();
    pc.ceil_max_b = max_scaled.into();
    pc.ceil_max_c = max_scaled.into();
    pc.ceil_max_d = max_scaled.into();

    // Relocatable pointers
    pc.thermal_context = FwPtr::from_va(thermal_context_va);
    pc.auxiliary = FwPtr::from_va(auxiliary_va);
    Ok(())
}

/// Encode the `G17P` (A18 Pro / MacBook Neo) `HardwareData` + bundle overlays
/// directly into the `0x28000`-byte shared bundle heap slice.
pub(crate) fn encode_bundle_g17p(
    out: &mut [u8],
    chip: &ChipConfig,
    dt: &DeviceTreeConfig,
    regions: &[HardwareRegionEntry; 2],
) -> Result<(), WireError> {
    if out.len() < g17p::init_layout::SHARED_CLUSTER_SIZE {
        return Err(WireError::InvalidSize);
    }
    let ladder = OppLadder::from_dt(dt, chip)?;

    out[..g17p::init_layout::SHARED_CLUSTER_SIZE].fill(0);
    apply_byte_runs(out, COMMON_PREFIX)?;
    apply_byte_runs(out, G17P_HWDATA_OVERLAYS)?;

    {
        let (head_bytes, tail_bytes) = out[..HWDATA_SIZE].split_at_mut(0x2544);
        let hw = HwDataG16Prefix::wire_from_bytes_mut(head_bytes)?;
        let tail = HwDataCompactTail::wire_from_bytes_mut(tail_bytes)?;

        // Transport defaults
        tail.transport.channel_count = 12u16.into();
        tail.transport.flag_group_0 = [0u32.into(), 1u32.into(), 1u32.into(), 1u32.into()];
        tail.transport.flag_group_1 = [0u32.into(), 1u32.into(), 1u32.into(), 1u32.into()];
        tail.transport.unassigned.fill(u32::MAX.into());
        tail.policy_25f4 = 1u32.into();
        tail.policy_2600 = 1u32.into();
        tail.policy_2608 = 1u32.into();

        // Chip ID + fixed 18 MMIO entries + flagged unused slots
        hw.chip_id = chip.chip_id.into();
        for &slot in g17p::FLAGGED_UNUSED_MMIO_SLOTS {
            hw.mmio_table[slot].flags = (MmioAccess::ReadWrite as u32).to_le_bytes();
        }
        for spec in &g17p::MMIO_APERTURES {
            hw.mmio_table[spec.slot] = MmioRegionEntry::new(
                spec.phys_base,
                spec.fixed_va,
                spec.size as u32,
                spec.elem_stride as u32,
                spec.sgx_relative,
                spec.access as u32,
            );
        }

        // OPP clock/voltage tables (scalar repeated across 16 / 1 columns)
        fill_clock_table(&mut hw.table_a, &ladder.freq_a, 16, |s, _| {
            (ladder.core_mv[s], ladder.mem_mv[s])
        });
        fill_clock_table(&mut hw.table_b, &ladder.freq_b, 1, |s, _| {
            (ladder.core_mv[s], ladder.mem_mv[s])
        });
        const G17P_DEFAULT_REL_A: [u32; 11] =
            [0x0, 0x10, 0x17, 0x1e, 0x2b, 0x39, 0x4a, 0x55, 0x5a, 0x5c, 0x64];
        const G17P_DEFAULT_REL_B: [u32; 11] =
            [0x0, 0x0, 0xd, 0x18, 0x28, 0x34, 0x3f, 0x49, 0x53, 0x58, 0x64];
        let has_dt_rel = ladder.rel_a.iter().any(|&v| v != 0);
        for i in 0..11 {
            hw.freq_b_copy[i] = ladder.freq_b[i].into();
            hw.scale_102[i] = SCALE_1_02_BITS.into();
            hw.rel_a[i] = (if has_dt_rel {
                ladder.rel_a[i]
            } else {
                G17P_DEFAULT_REL_A[i]
            })
            .into();
            hw.rel_b[i] = (if has_dt_rel {
                ladder.rel_b[i]
            } else {
                G17P_DEFAULT_REL_B[i]
            })
            .into();
            hw.index_a[i] = ladder.index_a[i].into();
            hw.index_b[i] = ladder.index_b[i].into();
        }

        // Hardware region summary records at 0x2610
        tail.regions = *regions;
    }

    // Apply G17P bundle power/calibration overlays
    apply_byte_runs(out, G17P_BUNDLE_OVERLAYS)?;
    // Zero the 12 outer work TX rings
    for &off in &g17p::init_layout::WORK_RING_OFFSETS {
        out[off..off + g17p::init_layout::RING_STRIDE].fill(0);
    }
    Ok(())
}

/// Encode the `0x3ef4`-byte `G17G` (Apple M5) `HardwareData` record, reusing
/// [`COMMON_PREFIX`] and populating the 59-slot MMIO table, 13-state OPP
/// clock/voltage ladder (from DT OPPs when present, falling back to `g17g::boot_tables`),
/// policy defaults, and the 4 `0x72` alias regions.
pub(crate) fn encode_hwdata_g17g(
    out: &mut [u8],
    dt: &DeviceTreeConfig,
    alias_regions: &[(u64, u32); 4],
    status_ptrs: [u64; 2],
) -> Result<(), WireError> {
    use g17g::boot_tables as bt;
    let size = g17g::init_layout::HWDATA_SIZE;
    if out.len() < size {
        return Err(WireError::InvalidSize);
    }
    out[..size].fill(0);
    apply_byte_runs(out, COMMON_PREFIX)?;

    // Policy words.
    for &(off, val) in bt::HWDATA_POLICY_U32 {
        out[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    let hw = HwDataG17G::wire_from_bytes_mut(&mut out[..size])?;
    hw.timestamp_va = FwPtr::from_va(0xffff_fc21_8140_0000);

    // 59-slot firmware MMIO table at 0x0640.
    for &slot in bt::REGISTER_RESERVED_RW_SLOTS {
        hw.mmio_table[slot].flags = (MmioAccess::ReadWrite as u32).to_le_bytes();
    }
    for &(slot, phys, va, sz, stride, rel, mode) in bt::REGISTER_WINDOWS {
        hw.mmio_table[slot] = MmioRegionEntry::new(phys, va, sz, stride, rel, mode);
    }

    // 13-state frequency & core/memory voltage ladder (prefer DT when 13 states present).
    let mut freqs = bt::DEFAULT_FREQ_MHZ;
    let mut core_mv = bt::DEFAULT_CORE_MV;
    let mut mem_mv = bt::DEFAULT_MEMORY_MV;
    if dt.core_opps.len() == bt::PSTATES {
        for (i, opp) in dt.core_opps.iter().enumerate() {
            freqs[i] = u32::try_from(opp.freq_hz / 1_000_000).map_err(|_| WireError::Overflow)?;
            if let Some(&cv) = opp.core_microvolts.first() {
                core_mv[i] = cv / 1000;
            }
            if let Some(&mv) = opp.sram_microvolts.first() {
                mem_mv[i] = mv / 1000;
            }
        }
    }
    for s in 0..bt::PSTATES {
        hw.freqs_mhz[s] = freqs[s].into();
        hw.core_mv[s].fill(core_mv[s].into());
        hw.mem_mv[s].fill(mem_mv[s].into());
        hw.scale_102[s] = SCALE_1_02_BITS.into();
        hw.rel_a[s] = bt::DEFAULT_REL_A[s].into();
        hw.rel_b[s] = bt::DEFAULT_REL_B[s].into();
    }
    for i in 0..16u32 {
        hw.indices[i as usize] = i.into();
    }

    // Transport flag groups + 12 unassigned channel words.
    hw.transport_flags = [
        1u32.into(),
        1u32.into(),
        1u32.into(),
        0u32.into(),
        1u32.into(),
        1u32.into(),
        1u32.into(),
        0u32.into(),
    ];
    hw.unassigned_channels.fill(u32::MAX.into());

    // Four 0x20-byte alias region records at 0x2734 + status pointers at 0x27d0/0x27d8.
    for (idx, &(va, low_off)) in alias_regions.iter().enumerate() {
        let a = &mut hw.alias_regions[idx];
        a.lead = (if idx == 0 { 0x100u32 } else { 0 }).into();
        a.low_offset = low_off.into();
        a.low_tag = 0x72u32.into();
        a.high_va = FwPtr::from_va(va);
        a.count = 0x800u32.into();
        a.stride = 0x40u32.into();
        a.index = (idx as u32).into();
    }
    hw.status_ptrs = [FwPtr::from_va(status_ptrs[0]), FwPtr::from_va(status_ptrs[1])];
    Ok(())
}

/// Encode the `0x680`-byte Base M4 (`G16G`) `extra_0` policy object directly
/// from the already-built `0x20000`-byte firmware bundle so power and thermal
/// limits stay guaranteed consistent with the bundle's controllers.
pub(crate) fn encode_extra0_g16g(
    bundle: &[u8],
    out: &mut [u8],
) -> Result<(u32, u32, u32), WireError> {
    if out.len() < g16g::EXTRA0_SIZE || bundle.len() < g16g::BUNDLE_SIZE {
        return Err(WireError::InvalidSize);
    }
    let pc = PowerControllerG16::wire_from_bytes(&bundle[0x5380..])?;
    let e0 = Extra0G16G::wire_init_in_slice(out)?;

    // Average-power controller
    e0.avg_count = (pc.avg_count_x4.get() / 4).into();
    e0.avg_ki = pc.avg_ki;
    e0.avg_kp = pc.avg_kp;
    e0.avg_duty = pc.avg_duty;
    e0.avg_enable = 1u32.into();
    // Fast-die thermal controller
    let limit = pc.fast_die_limit.get();
    let release = pc.fast_die_release.get();
    e0.fast_die_limit = limit.into();
    e0.fast_die_release = release.into();
    e0.fast_die_kp = pc.fast_die_kp;
    e0.fast_die_ki = pc.fast_die_ki;
    // Turbo controller
    e0.turbo_limit = pc.turbo_limit;
    e0.turbo_release = pc.turbo_release;
    e0.turbo_ki = pc.turbo_ki;
    e0.turbo_kp = pc.turbo_kp;
    e0.pid_period_ref = pc.pid_period_ref;
    // Power-performance (PPM) controller
    let max_power = pc.ppm_max_power_mw.get();
    e0.ppm_enable = 1u32.into();
    e0.ppm_max_power = max_power.into();
    e0.ppm_kp = pc.ppm_kp;
    e0.ppm_headroom_f = 0x3f99_999au32.into(); // 1.2f
    // Secondary ceiling controller
    e0.ceil_ki = pc.ceil_ki;
    e0.ceil_kp = pc.ceil_kp;
    e0.ceil_window = 32u32.into();
    e0.ceil_max = pc.ceil_max_a;
    e0.ceil_min = pc.ceil_min_scaled;

    if !(5000..=12500).contains(&limit) || !(3000..limit).contains(&release) {
        return Err(WireError::Invalid);
    }
    if !(1..=80_000).contains(&max_power) {
        return Err(WireError::Invalid);
    }
    Ok((limit, release, max_power))
}

/// Effective GPU power limit (mW) for Base M4 (`T8132` / `G16G`), using any DT
/// override or deriving the desktop (11-OPP) vs laptop (10-OPP) board budget.
pub(crate) fn g16g_effective_max_power_mw(chip: &ChipConfig, dt: &DeviceTreeConfig) -> u32 {
    if let Some(mw) = dt.power.max_power_mw {
        return mw;
    }
    match dt.core_opps.len() {
        11 => 37_237,
        10 => 26_250,
        _ => chip.boot_profile.default_max_power_mw,
    }
}

/// Encode the complete `0x20000`-byte Base M4 (`T8132` / `G16G`) firmware bundle:
/// `HwData` (`0x3db4` B), `MainConfig` (`0x500` B at `+0x1da40`), all power/thermal
/// controllers (`0x5380..0xb758`), and 4CC sensor keys.
pub(crate) fn encode_bundle_g16g(
    out: &mut [u8],
    chip: &ChipConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    mmio_entries: &[(usize, MmioRegionEntry)],
    entropy: u32,
) -> Result<(), WireError> {
    if out.len() < g16g::BUNDLE_SIZE {
        return Err(WireError::InvalidSize);
    }
    out[..g16g::BUNDLE_SIZE].fill(0);

    let states = dt.core_opps.len().clamp(2, 16);
    let max_pstate = (states - 1) as u32;
    let mut max_freq_mhz = 1398u32;
    let rev = dt
        .power
        .chip_revision
        .unwrap_or_else(|| u32::from(hw_id.raw_revision));
    let period_clocks = dt.power.power_sample_period_aic_clks.unwrap_or_else(|| {
        dt.power.power_sample_period_ms.map_or(
            chip.boot_profile.default_sample_period_aic_clks,
            |ms| ms.saturating_mul(24_000),
        )
    });
    let period_ms = dt
        .power
        .power_sample_period_ms
        .unwrap_or_else(|| (period_clocks / 24_000).max(1));
    let max_power = g16g_effective_max_power_mw(chip, dt);

    {
        let (head_bytes, tail_bytes) = out[..HWDATA_SIZE].split_at_mut(0x2544);
        let hw = HwDataG16Prefix::wire_from_bytes_mut(head_bytes)?;
        let tail = HwDataCompactTail::wire_from_bytes_mut(tail_bytes)?;

        hw.timestamp_va = FwPtr::from_va(g16g::TIMESTAMP_BASE_VA);
        for &(slot, entry) in mmio_entries {
            if slot >= hw.mmio_table.len() {
                return Err(WireError::Invalid);
            }
            hw.mmio_table[slot] = entry;
        }

        const G16G_11_REL_A: [u32; 11] = [0, 8, 14, 21, 27, 36, 44, 54, 60, 79, 100];
        const G16G_11_REL_B: [u32; 11] = [0, 0, 0, 0, 16, 33, 47, 61, 69, 86, 100];
        const G16G_10_REL_A: [u32; 10] = [0, 12, 22, 31, 42, 55, 69, 82, 92, 100];
        const G16G_10_REL_B: [u32; 10] = [0, 0, 24, 40, 52, 63, 73, 83, 88, 100];
        let has_dt_rel = dt
            .core_opps
            .iter()
            .any(|o| o.relative_power.is_some_and(|r| r[0] != 0 || r[1] != 0));

        if dt.core_opps.len() >= 2 && dt.core_opps.len() <= 16 {
            for (s, opp) in dt.core_opps.iter().enumerate() {
                let fa = u32::try_from(opp.freq_hz / 1_000_000).map_err(|_| WireError::Overflow)?;
                let fb =
                    u32::try_from(opp.alternate_freq_hz.unwrap_or(opp.freq_hz) / 1_000_000)
                        .map_err(|_| WireError::Overflow)?;
                let cv = opp.core_microvolts.first().copied().unwrap_or(0) / 1000;
                let mv = opp.sram_microvolts.first().copied().unwrap_or(cv * 1000) / 1000;
                let rel = if has_dt_rel {
                    opp.relative_power.unwrap_or([0, 0])
                } else if states == 11 {
                    [G16G_11_REL_A[s], G16G_11_REL_B[s]]
                } else if states == 10 {
                    [G16G_10_REL_A[s], G16G_10_REL_B[s]]
                } else {
                    [0, 0]
                };
                let idx = opp.perf_index.unwrap_or([s as u32, s as u32]);
                hw.table_a.freqs_mhz[s] = fa.into();
                hw.table_b.freqs_mhz[s] = fb.into();
                hw.table_a.core_mv[s].fill(cv.into());
                hw.table_a.mem_mv[s].fill(mv.into());
                hw.table_b.core_mv[s][0] = cv.into();
                hw.table_b.mem_mv[s][0] = mv.into();
                hw.freq_b_copy[s] = fb.into();
                hw.scale_102[s] = SCALE_1_02_BITS.into();
                hw.rel_a[s] = rel[0].into();
                hw.rel_b[s] = rel[1].into();
                hw.index_a[s] = idx[0].into();
                hw.index_b[s] = idx[1].into();
                max_freq_mhz = max_freq_mhz.max(fa);
            }
        }

        hw.chip_id = chip.chip_id.into();
        hw.rev_major = (rev >> 4).into();
        hw.rev_minor = (rev & 7).into();
        hw.gpc_enabled = u32::from(dt.power.gpc_enabled).into();
        hw.policy_eb8 = 1u32.into();
        hw.policy_ec8 = 1u32.into();
        hw.timer_khz = 24_000u32.into();
        hw.period_ms = period_ms.into();
        hw.policy_ee0 = 1u32.into();
        hw.policy_ee4 = 1u32.into();
        hw.policy_ee8 = 1u32.into();
        hw.max_pstate_a = max_pstate.into();
        hw.max_pstate_b = max_pstate.into();

        tail.transport.channel_count = 22u16.into();
        tail.transport.flag_group_0 = [0u32.into(), 1u32.into(), 1u32.into(), 1u32.into()];
        tail.transport.flag_group_1 = [0u32.into(), 1u32.into(), 1u32.into(), 1u32.into()];
        tail.transport.unassigned.fill(u32::MAX.into());
        tail.policy_2604 = 1u32.into();
    }

    // MainConfig at BUNDLE + 0x1da40.
    let main = g16g::encode_main_config_g16g(g16g::BUNDLE_ADDRESS);
    out[g16g::MAIN_OFFSET..g16g::MAIN_OFFSET + main.len()].copy_from_slice(&main);

    // Power & thermal controllers (0x5380..0xb758).
    let pc = PowerControllerG16::wire_from_bytes_mut(&mut out[0x5380..])?;
    pc.thermal_context = FwPtr::from_va(0xffff_fc20_000f_3440 + 0x80);
    // Complete T8132 GPU metrology thermal sensor mask for MTR alarm handling.
    let mtr_sensor_mask = (1u64 << 0)
        | (1 << 3)
        | (1 << 4)
        | (1 << 5)
        | (1 << 6)
        | (1 << 8)
        | (1 << 9)
        | (1 << 11)
        | (1 << 13)
        | (1 << 14);
    pc.thermal_sensor_mask = mtr_sensor_mask.into();
    pc.auxiliary = FwPtr::from_va(0xffff_fc20_c050_0000);
    pc.magic_or_entropy = entropy.into();

    let max_scaled = 100 * max_pstate;
    let duty = 40u32.min(max_scaled);
    let base_pstate = dt
        .power
        .perf_base_pstate
        .unwrap_or(1)
        .clamp(1, max_pstate.max(1));
    let base_scaled = 100 * base_pstate;
    let maximum_f = SoftF32::from_u32(max_power);
    let f65536 = SoftF32::from_bits(0x4780_0000);
    let f100 = SoftF32::from_bits(0x42c8_0000);
    let f1000 = SoftF32::from_bits(0x447a_0000);
    let f95 = SoftF32::from_bits(0x42be_0000);
    let dt_s = SoftF32::from_u32(period_ms) / f1000;
    let micros = period_ms.saturating_mul(1000);

    pc.power_halfwords.fill(0x7fffu16.into());
    pc.period_clocks_a = period_clocks.into();
    pc.period_clocks_b = period_clocks.into();
    pc.pid_period_ref = 625u32.into();
    for i in 0..states {
        pc.scale_102[i] = SCALE_1_02_BITS.into();
    }

    let (a, inv) = filter_coeffs(313)?;
    pc.pid_alpha = f32_le(a)?;
    pc.pid_inv = f32_le(inv)?;
    pc.pid_ki = f32_le(SoftF32::from_bits(0x3ca5_9586))?; // 0.0202129
    pc.pid_kd = f32_le(SoftF32::ZERO)?;
    pc.pid_max_power_f = f32_le(maximum_f)?;
    pc.pid_kp = f32_le(SoftF32::from_bits(0x40a9_0fe4))?; // 5.2831855
    pc.pid_slope = f32_le(-SoftF32::from_u32(max_scaled) / maximum_f)?;
    pc.pid_duty = duty.into();
    pc.pid_max_a = max_scaled.into();
    pc.pid_max_b = max_scaled.into();
    pc.pid_max_c = max_scaled.into();
    pc.pid_max_power_mw = max_power.into();
    pc.avg_max_power_a = max_power.into();
    pc.avg_max_power_b = max_power.into();
    pc.avg_max_power_c = max_power.into();

    pc.se_end_65536 = f32_le(f65536)?;
    pc.se_end_duty = duty.into();
    pc.se_end_max_scaled = max_scaled.into();
    pc.freq_scale_65536 = f32_le(f65536)?;
    pc.freq_duty_f = f32_le(SoftF32::from_u32(duty))?;
    pc.freq_max_scaled_f = f32_le(SoftF32::from_u32(max_scaled))?;
    pc.freq_f100 = f32_le(f100)?;
    pc.freq_max_mhz = max_freq_mhz.into();
    pc.freq_duty = duty.into();
    pc.freq_max_scaled = max_scaled.into();
    pc.avg_hdr_max_scaled = max_scaled.into();
    let (a5, inv5) = filter_coeffs(5)?;
    pc.freq_a5 = f32_le(a5)?;
    pc.freq_inv5 = f32_le(inv5)?;

    // PPM controller
    let ppm_cnt = (16 / period_ms).max(1);
    let (pa, pinv) = filter_coeffs(ppm_cnt)?;
    pc.ppm_alpha = f32_le(pa)?;
    pc.ppm_inv = f32_le(pinv)?;
    pc.ppm_ki = f32_le(dt_s * SoftF32::from_u32(150))?;
    pc.ppm_scale_65536 = f32_le(f65536)?;
    pc.ppm_kp = f32_le(SoftF32::from_bits(0x3e80_0000))?; // 0.25f
    pc.ppm_count_x4 = (ppm_cnt * 4).into();
    pc.ppm_duty = duty.into();
    pc.ppm_max_scaled = max_scaled.into();
    pc.ppm_max_power_mw = max_power.into();
    pc.ppm_duration_ms = (ppm_cnt * period_ms).into();
    pc.ppm_clocks = u64::from(ppm_cnt * period_ms * 24_000).into();

    // Perf controller
    let target = dt.power.perf_tgt_utilization.unwrap_or(85).min(100);
    pc.perf_hdr0_count = 4u32.into();
    pc.perf_hdr0_one = f32_le(SoftF32::ONE)?;
    pc.perf_hdr1_count = 4u32.into();
    pc.perf_hdr1_one = f32_le(SoftF32::ONE)?;
    pc.perf_hdr0_flag_a = 1u32.into();
    pc.perf_hdr0_flag_b = 1u32.into();
    pc.perf_hdr1_flag_a = 1u32.into();
    pc.perf_hdr1_flag_b = 1u32.into();
    pc.perf_hdr0_scale = 100u32.into();
    pc.perf_hdr1_scale = 100u32.into();
    pc.perf_range0_min_idx = 0u32.into();
    pc.perf_range0_base = base_scaled.into();
    pc.perf_range0_max_idx = 1u32.into();
    pc.perf_range0_max = max_scaled.into();
    pc.perf_range1_min_idx = 0u32.into();
    pc.perf_range1_base = base_scaled.into();
    pc.perf_range1_max_idx = 1u32.into();
    pc.perf_range1_max = max_scaled.into();

    let (p2a, p2inv) = filter_coeffs(200)?;
    pc.perf_p1_alpha = f32_le(a5)?;
    pc.perf_p2_alpha = f32_le(p2a)?;
    pc.perf_p1_inv = f32_le(inv5)?;
    pc.perf_p2_inv = f32_le(p2inv)?;
    pc.perf_ki_a = f32_le(SoftF32::from_bits(0x3f4c_28f6))?; // 0.7975f
    pc.perf_ki_b = f32_le(SoftF32::from_bits(0x3f4c_28f6))?;
    pc.perf_f95 = f32_le(f95)?;
    pc.perf_kp_a = f32_le(SoftF32::from_bits(0x40ac_cccd))?; // 5.4f
    pc.perf_kp_b = f32_le(SoftF32::from_bits(0x40ac_cccd))?;
    pc.dvfs.slope_scale = f32_le(SoftF32::from_u32(max_scaled.saturating_sub(base_scaled)) / f95)?;
    pc.perf_target = target.into();
    pc.perf_boost = 95u32.into();
    pc.perf_cfg_b34 = 50u32.into();
    pc.perf_cfg_b38 = 6u32.into();
    pc.perf_cfg_b40 = 6u32.into();
    pc.perf_cfg_b44 = 1u32.into();
    pc.dvfs.base_pstate = base_scaled.into();
    pc.dvfs.max_pstate = max_scaled.into();
    pc.dvfs.target_pstate = base_scaled.into();
    pc.dvfs.target_util = target.into();
    pc.dvfs.active_pstate = base_scaled.into();

    // SE controller
    let (se1a, se1inv) = filter_coeffs(9)?;
    let (se2a, se2inv) = filter_coeffs(3)?;
    pc.se1_alpha = f32_le(se1a)?;
    pc.se2_alpha = f32_le(se2a)?;
    pc.se1_inv = f32_le(se1inv)?;
    pc.se2_inv = f32_le(se2inv)?;
    pc.se1_ki = f32_le(SoftF32::from_bits(0xc248_0000) * dt_s)?; // -50.0f
    pc.se2_ki = f32_le(SoftF32::from_bits(0xc2c8_0000) * dt_s)?; // -100.0f
    pc.se_scale_65536 = f32_le(f65536)?;
    pc.se1_kp = f32_le(SoftF32::from_bits(0xc0a0_0000))?; // -5.0f
    pc.se2_kp = f32_le(SoftF32::from_bits(0xc0a0_0000))?;
    pc.se_tail_65536 = f32_le(f65536)?;
    pc.se_micros_f = f32_le(SoftF32::from_u32(micros))?;
    pc.se_base_ref = 100u32.into();
    pc.se_max_scaled = max_scaled.into();
    pc.se_base_scaled = base_scaled.into();
    pc.se1_duration_ms = (9 * period_ms).into();
    pc.se2_duration_ms = (3 * period_ms).into();
    pc.se_micros = micros.into();
    pc.se_cfg_a = 50u32.into();
    pc.se_cfg_b = 1u32.into();
    pc.se_cfg_2b98 = 1400u32.into();
    pc.se_window_ticks = ((33 + period_ms / 2) / period_ms).into();
    pc.se_cfg_2bf0 = 2500u32.into();
    pc.se_cfg_2bf4 = 600u32.into();
    pc.se_cfg_2bf8 = 2u32.into();
    pc.se_cfg_2bfc = 4u32.into();
    pc.se_cfg_2c00 = 50u32.into();
    pc.se1_clocks = u64::from(9 * period_ms * 24_000).into();
    pc.se2_clocks = u64::from(3 * period_ms * 24_000).into();

    // Average-power controller
    let (a1, inv1) = filter_coeffs(1)?;
    pc.avg_tgt_alpha = f32_le(a1)?;
    pc.avg_tgt_inv = f32_le(inv1)?;
    pc.avg_tgt_count_x4 = 4u32.into();
    pc.avg_tgt_duration_ms = period_ms.into();
    pc.avg_tgt_clocks = u64::from(period_ms * 24_000).into();
    pc.avg_ki = f32_le(SoftF32::from_bits(0x4187_0000) * dt_s)?; // 16.875f
    pc.avg_scale_65536 = f32_le(f65536)?;
    pc.avg_kp = f32_le(SoftF32::from_bits(0x401a_e148))?; // 2.42f
    pc.avg_max_power_f = f32_le(maximum_f)?;
    pc.avg_duty = duty.into();
    pc.avg_max_a = max_scaled.into();
    pc.avg_max_b = max_scaled.into();
    pc.avg_max_power_mw = max_power.into();
    pc.avg_max_c = max_scaled.into();
    let avg_cnt = (248 / period_ms).max(1);
    let (aa, ainv) = filter_coeffs(avg_cnt)?;
    pc.avg_count_x4 = (avg_cnt * 4).into();
    pc.avg_duration_ms = (avg_cnt * period_ms).into();
    pc.avg_alpha = f32_le(aa)?;
    pc.avg_inv = f32_le(ainv)?;
    pc.avg_clocks = u64::from(avg_cnt * period_ms * 24_000).into();

    // Fast-die thermal controller
    let fast_dt = SoftF32::from_u32(period_clocks) / SoftF32::from_u32(24_000) / f1000;
    let release_c = dt
        .power
        .fast_die0_release_temp
        .unwrap_or(chip.boot_profile.fast_die0_release_temp)
        .clamp(40, 105);
    let release_001c = release_c * 100;
    let limit_001c = 11_000u32;
    pc.fast_die_sensor_mask =
        ((1u64 << 3) | (1 << 4) | (1 << 6) | (1 << 8) | (1 << 11) | (1 << 13) | (1 << 14)).into();
    pc.fast_die_release = release_001c.into();
    pc.fast_die_count = 4u32.into();
    pc.fast_die_duty = duty.into();
    pc.fast_die_max_a = max_scaled.into();
    pc.fast_die_max_b = max_scaled.into();
    pc.fast_die_limit = limit_001c.into();
    pc.fast_die_max_c = max_scaled.into();
    pc.fast_die_one = f32_le(SoftF32::ONE)?;
    pc.fast_die_ki = f32_le(SoftF32::from_u32(200) * fast_dt)?;
    pc.fast_die_scale_65536 = f32_le(f65536)?;
    pc.fast_die_kp = f32_le(SoftF32::from_u32(120))?;

    // Turbo controller
    let turbo_input = dt.power.turbo_controller_input;
    let turbo_mode = turbo_input.unwrap_or(2);
    let (turbo_kp, turbo_ki, turbo_target, turbo_delta, turbo_threshold) = if turbo_mode == 0 {
        (
            SoftF32::from_u32(300),
            SoftF32::from_bits(0x3fa6_6666), // 1.3f
            9600u32,
            300u32,
            0u32,
        )
    } else {
        (
            SoftF32::from_u32(250),
            SoftF32::from_bits(0x3f93_3333), // 1.15f
            if turbo_mode == 1 { 0u32 } else { 10_150u32 },
            0u32,
            700u32,
        )
    };
    pc.turbo_clear_bytes = [u8::from(turbo_input.is_some()), u8::from(turbo_mode == 1)];
    pc.turbo_a200 = f32_le(p2a)?;
    pc.turbo_inv200 = f32_le(p2inv)?;
    pc.turbo_kp = f32_le(turbo_ki)?;
    pc.turbo_scale_65536 = f32_le(f65536)?;
    pc.turbo_ki = f32_le(turbo_kp)?;
    pc.turbo_neg_slope = f32_le(-f100 / f65536)?;
    pc.turbo_ref_f = f32_le(SoftF32::from_u32(3000))?;
    pc.turbo_f64 = f32_le(SoftF32::from_u32(64))?;
    pc.turbo_tail_65536 = f32_le(f65536)?;
    pc.turbo_min_scaled = 900u32.into();
    pc.turbo_max_a = 1000u32.into();
    pc.turbo_max_b = 1000u32.into();
    pc.turbo_limit = turbo_target.into();
    pc.turbo_delta = turbo_delta.into();
    pc.turbo_max_c = 1000u32.into();
    pc.turbo_release = 200u32.into();
    pc.turbo_cfg_27d2 = turbo_threshold.into();

    // Secondary ceiling controller + 4CC sensor keys
    let (a32, inv32) = filter_coeffs(32)?;
    pc.ceil_a32 = f32_le(a32)?;
    pc.ceil_inv32 = f32_le(inv32)?;
    pc.ceil_kp = f32_le(SoftF32::from_u32(5))?;
    pc.ceil_scale_65536 = f32_le(f65536)?;
    pc.ceil_ki = f32_le(SoftF32::from_u32(15))?;
    pc.ceil_count = 4u32.into();
    pc.ceil_min_scaled = max_scaled.saturating_sub(100).into();
    pc.ceil_max_a = max_scaled.into();
    pc.ceil_max_b = max_scaled.into();
    pc.ceil_max_c = max_scaled.into();
    pc.ceil_max_d = max_scaled.into();
    pc.sensor_g0tr = u32::from_be_bytes(*b"g0TR").into();
    pc.sensor_g0t0 = u32::from_be_bytes(*b"g0t0").into();
    pc.sensor_g0t1 = u32::from_be_bytes(*b"g0t1").into();
    pc.sensor_g0eb = u32::from_be_bytes(*b"g0EB").into();
    pc.sensor_g0el = u32::from_be_bytes(*b"g0EL").into();
    Ok(())
}
