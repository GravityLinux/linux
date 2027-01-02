// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Per-chip `Axxx` method tables and `Dxxx` callback dispatch tables for the
//! Rust IOMFB engine (`M1V12_3`, `M1V13_5`, `M1V14_7`, `M4`/`M4Max`, `A18Pro`,
//! and `M5` 27.3.0).

#![allow(missing_docs)]

use core::ffi::{c_char, c_int};
use kernel::prelude::*;

use crate::hw::a18_pro;
use crate::hw::m1::wire as m1_wire;
use crate::hw::m4;
use crate::hw::m5;
use crate::hw::wire_common::*;
use crate::hw::ChipProfile;
use crate::iomfb_engine::{Continuation, IomfbEngine};
use crate::iomfb_host::*;
use crate::iomfb_rpc::{
    const_cb_false, const_cb_nop, const_cb_true, const_cb_zero, raw_cb, CallbackAction,
    CallbackEntry,
};
use crate::wire::{Le32, Le64, WireRead, WireWrite};

/// Metadata for one outbound IOMFB `Axxx` method call.
#[derive(Copy, Clone)]
pub struct MethodSpec {
    pub tag: [u8; 4],
    pub name: &'static str,
    pub c_name: &'static [u8],
}

const fn m(tag: &[u8; 4], name: &'static str, c_name: &'static [u8]) -> MethodSpec {
    MethodSpec {
        tag: *tag,
        name,
        c_name,
    }
}

/// Complete per-chip table of outbound IOMFB `Axxx` methods.
pub struct MethodTable {
    pub late_init_signal: MethodSpec,
    pub setup_video_limits: MethodSpec,
    pub pmu_service_matched: MethodSpec,
    pub backlight_service_matched: MethodSpec,
    pub set_create_dfb: MethodSpec,
    pub vi_set_temperature_hint: MethodSpec,
    pub start_signal: MethodSpec,
    pub swap_start: MethodSpec,
    pub swap_submit: MethodSpec,
    pub set_display_device: MethodSpec,
    pub is_main_display: MethodSpec,
    pub set_digital_out_mode: Option<MethodSpec>,
    pub set_matrix: MethodSpec,
    pub get_color_remap_mode: MethodSpec,
    pub set_parameter_dcp: MethodSpec,
    pub create_default_fb: MethodSpec,
    pub enable_video_power_savings: MethodSpec,
    pub first_client_open: MethodSpec,
    pub last_client_close: Option<MethodSpec>,
    pub set_display_refresh_properties: MethodSpec,
    pub flush_supports_power: MethodSpec,
    pub abort_swaps: Option<MethodSpec>,
    pub set_power_state: MethodSpec,
    pub update_dfb: Option<MethodSpec>,
    pub prepare_wake: Option<MethodSpec>,
    pub finish_wake: Option<MethodSpec>,
    pub get_mode_info: Option<MethodSpec>,
    pub update_notify_clients: Option<MethodSpec>,
}

static METHODS_V12_3: MethodTable = MethodTable {
    late_init_signal: m(b"A000", "IOMFB::late_init_signal", b"dcpep_late_init_signal\0"),
    setup_video_limits: m(b"A029", "IOMFB::setup_video_limits", b"dcpep_setup_video_limits\0"),
    pmu_service_matched: m(b"A131", "IOMFB::pmu_service_matched", b"iomfbep_a131_pmu_service_matched\0"),
    backlight_service_matched: m(b"A132", "IOMFB::backlight_service_matched", b"iomfbep_a132_backlight_service_matched\0"),
    set_create_dfb: m(b"A357", "IOMFB::set_create_dfb", b"dcpep_set_create_dfb\0"),
    vi_set_temperature_hint: m(b"A358", "IOMFB::vi_set_temperature_hint", b"iomfbep_a358_vi_set_temperature_hint\0"),
    start_signal: m(b"A401", "IOMFB::start_signal", b"dcpep_start_signal\0"),
    swap_start: m(b"A407", "IOMFB::swap_start", b"dcpep_swap_start\0"),
    swap_submit: m(b"A408", "IOMFB::swap_submit", b"dcpep_swap_submit\0"),
    set_display_device: m(b"A410", "IOMFB::set_display_device", b"dcpep_set_display_device\0"),
    is_main_display: m(b"A411", "IOMFB::is_main_display", b"dcpep_is_main_display\0"),
    set_digital_out_mode: Some(m(b"A412", "IOMFB::set_digital_out_mode", b"dcpep_set_digital_out_mode\0")),
    set_matrix: m(b"A422", "IOMFB::set_matrix", b"iomfbep_set_matrix\0"),
    get_color_remap_mode: m(b"A426", "IOMFB::get_color_remap_mode", b"iomfbep_get_color_remap_mode\0"),
    set_parameter_dcp: m(b"A439", "IOMFB::set_parameter_dcp", b"dcpep_set_parameter_dcp\0"),
    create_default_fb: m(b"A443", "IOMFB::create_default_fb", b"dcpep_create_default_fb\0"),
    enable_video_power_savings: m(b"A447", "IOMFB::enable_disable_video_power_savings", b"dcpep_enable_disable_video_power_savings\0"),
    first_client_open: m(b"A454", "IOMFB::first_client_open", b"dcpep_first_client_open\0"),
    last_client_close: Some(m(b"A455", "IOMFB::last_client_close", b"iomfbep_last_client_close\0")),
    set_display_refresh_properties: m(b"A460", "IOMFB::set_display_refresh_properties", b"dcpep_set_display_refresh_properties\0"),
    flush_supports_power: m(b"A463", "IOMFB::flush_supports_power", b"dcpep_flush_supports_power\0"),
    abort_swaps: Some(m(b"A464", "IOMFB::abort_swaps_dcp", b"iomfbep_abort_swaps_dcp\0")),
    set_power_state: m(b"A468", "IOMFB::set_power_state", b"dcpep_set_power_state\0"),
    update_dfb: None,
    prepare_wake: None,
    finish_wake: None,
    get_mode_info: None,
    update_notify_clients: None,
};

static METHODS_V13_5: MethodTable = MethodTable {
    late_init_signal: m(b"A000", "IOMFB::late_init_signal", b"dcpep_late_init_signal\0"),
    setup_video_limits: m(b"A029", "IOMFB::setup_video_limits", b"dcpep_setup_video_limits\0"),
    pmu_service_matched: m(b"A131", "IOMFB::pmu_service_matched", b"iomfbep_a131_pmu_service_matched\0"),
    backlight_service_matched: m(b"A132", "IOMFB::backlight_service_matched", b"iomfbep_a132_backlight_service_matched\0"),
    set_create_dfb: m(b"A373", "IOMFB::set_create_dfb", b"dcpep_set_create_dfb\0"),
    vi_set_temperature_hint: m(b"A374", "IOMFB::vi_set_temperature_hint", b"iomfbep_a358_vi_set_temperature_hint\0"),
    start_signal: m(b"A401", "IOMFB::start_signal", b"dcpep_start_signal\0"),
    swap_start: m(b"A407", "IOMFB::swap_start", b"dcpep_swap_start\0"),
    swap_submit: m(b"A408", "IOMFB::swap_submit", b"dcpep_swap_submit\0"),
    set_display_device: m(b"A410", "IOMFB::set_display_device", b"dcpep_set_display_device\0"),
    is_main_display: m(b"A411", "IOMFB::is_main_display", b"dcpep_is_main_display\0"),
    set_digital_out_mode: Some(m(b"A412", "IOMFB::set_digital_out_mode", b"dcpep_set_digital_out_mode\0")),
    set_matrix: m(b"A422", "IOMFB::set_matrix", b"iomfbep_set_matrix\0"),
    get_color_remap_mode: m(b"A426", "IOMFB::get_color_remap_mode", b"iomfbep_get_color_remap_mode\0"),
    set_parameter_dcp: m(b"A441", "IOMFB::set_parameter_dcp", b"dcpep_set_parameter_dcp\0"),
    create_default_fb: m(b"A445", "IOMFB::create_default_fb", b"dcpep_create_default_fb\0"),
    enable_video_power_savings: m(b"A449", "IOMFB::enable_disable_video_power_savings", b"dcpep_enable_disable_video_power_savings\0"),
    first_client_open: m(b"A456", "IOMFB::first_client_open", b"dcpep_first_client_open\0"),
    last_client_close: Some(m(b"A457", "IOMFB::last_client_close", b"iomfbep_last_client_close\0")),
    set_display_refresh_properties: m(b"A463", "IOMFB::set_display_refresh_properties", b"dcpep_set_display_refresh_properties\0"),
    flush_supports_power: m(b"A466", "IOMFB::flush_supports_power", b"dcpep_flush_supports_power\0"),
    abort_swaps: Some(m(b"A467", "IOMFB::abort_swaps_dcp", b"iomfbep_abort_swaps_dcp\0")),
    set_power_state: m(b"A472", "IOMFB::set_power_state", b"dcpep_set_power_state\0"),
    update_dfb: None,
    prepare_wake: None,
    finish_wake: None,
    get_mode_info: None,
    update_notify_clients: None,
};

static METHODS_V14_7: MethodTable = MethodTable {
    late_init_signal: m(b"A000", "IOMFB::late_init_signal", b"dcpep_late_init_signal\0"),
    setup_video_limits: m(b"A029", "IOMFB::setup_video_limits", b"dcpep_setup_video_limits\0"),
    pmu_service_matched: m(b"A131", "IOMFB::pmu_service_matched", b"iomfbep_a131_pmu_service_matched\0"),
    backlight_service_matched: m(b"A132", "IOMFB::backlight_service_matched", b"iomfbep_a132_backlight_service_matched\0"),
    set_create_dfb: m(b"A377", "IOMFB::set_create_dfb", b"dcpep_set_create_dfb\0"),
    vi_set_temperature_hint: m(b"A378", "IOMFB::vi_set_temperature_hint", b"iomfbep_a358_vi_set_temperature_hint\0"),
    start_signal: m(b"A401", "IOMFB::start_signal", b"dcpep_start_signal\0"),
    swap_start: m(b"A406", "IOMFB::swap_start", b"dcpep_swap_start\0"),
    swap_submit: m(b"A407", "IOMFB::swap_submit", b"dcpep_swap_submit\0"),
    set_display_device: m(b"A409", "IOMFB::set_display_device", b"dcpep_set_display_device\0"),
    is_main_display: m(b"A410", "IOMFB::is_main_display", b"dcpep_is_main_display\0"),
    set_digital_out_mode: Some(m(b"A411", "IOMFB::set_digital_out_mode", b"dcpep_set_digital_out_mode\0")),
    set_matrix: m(b"A421", "IOMFB::set_matrix", b"iomfbep_set_matrix\0"),
    get_color_remap_mode: m(b"A425", "IOMFB::get_color_remap_mode", b"iomfbep_get_color_remap_mode\0"),
    set_parameter_dcp: m(b"A440", "IOMFB::set_parameter_dcp", b"dcpep_set_parameter_dcp\0"),
    create_default_fb: m(b"A444", "IOMFB::create_default_fb", b"dcpep_create_default_fb\0"),
    enable_video_power_savings: m(b"A448", "IOMFB::enable_disable_video_power_savings", b"dcpep_enable_disable_video_power_savings\0"),
    first_client_open: m(b"A455", "IOMFB::first_client_open", b"dcpep_first_client_open\0"),
    last_client_close: Some(m(b"A456", "IOMFB::last_client_close", b"iomfbep_last_client_close\0")),
    set_display_refresh_properties: m(b"A463", "IOMFB::set_display_refresh_properties", b"dcpep_set_display_refresh_properties\0"),
    flush_supports_power: m(b"A466", "IOMFB::flush_supports_power", b"dcpep_flush_supports_power\0"),
    abort_swaps: Some(m(b"A467", "IOMFB::abort_swaps_dcp", b"iomfbep_abort_swaps_dcp\0")),
    set_power_state: m(b"A472", "IOMFB::set_power_state", b"dcpep_set_power_state\0"),
    update_dfb: None,
    prepare_wake: None,
    finish_wake: None,
    get_mode_info: None,
    update_notify_clients: None,
};

static METHODS_M4_V26_6: MethodTable = MethodTable {
    late_init_signal: m(b"A000", "IOMFB::late_init_signal", b"dcpep_late_init_signal\0"),
    setup_video_limits: m(b"A029", "IOMFB::setup_video_limits", b"dcpep_setup_video_limits\0"),
    pmu_service_matched: m(b"A131", "IOMFB::pmu_service_matched", b"iomfbep_a131_pmu_service_matched\0"),
    backlight_service_matched: m(b"A132", "IOMFB::backlight_service_matched", b"iomfbep_a132_backlight_service_matched\0"),
    set_create_dfb: m(b"A385", "IOMFB::set_create_dfb", b"dcpep_set_create_dfb\0"),
    vi_set_temperature_hint: m(b"A386", "IOMFB::vi_set_temperature_hint", b"iomfbep_a358_vi_set_temperature_hint\0"),
    start_signal: m(b"A401", "IOMFB::start_signal", b"dcpep_start_signal\0"),
    swap_start: m(b"A406", "IOMFB::swap_start", b"dcpep_swap_start\0"),
    swap_submit: m(b"A407", "IOMFB::swap_submit", b"dcpep_swap_submit\0"),
    set_display_device: m(b"A411", "IOMFB::set_display_device", b"dcpep_set_display_device\0"),
    is_main_display: m(b"A412", "IOMFB::is_main_display", b"dcpep_is_main_display\0"),
    set_digital_out_mode: Some(m(b"A413", "IOMFB::set_digital_out_mode", b"dcpep_set_digital_out_mode\0")),
    set_matrix: m(b"A423", "IOMFB::set_matrix", b"iomfbep_set_matrix\0"),
    get_color_remap_mode: m(b"A427", "IOMFB::get_color_remap_mode", b"iomfbep_get_color_remap_mode\0"),
    set_parameter_dcp: m(b"A442", "IOMFB::set_parameter_dcp", b"dcpep_set_parameter_dcp\0"),
    create_default_fb: m(b"A446", "IOMFB::create_default_fb", b"dcpep_create_default_fb\0"),
    enable_video_power_savings: m(b"A450", "IOMFB::enable_disable_video_power_savings", b"dcpep_enable_disable_video_power_savings\0"),
    first_client_open: m(b"A457", "IOMFB::first_client_open", b"dcpep_first_client_open\0"),
    last_client_close: Some(m(b"A458", "IOMFB::last_client_close", b"iomfbep_last_client_close\0")),
    set_display_refresh_properties: m(b"A465", "IOMFB::set_display_refresh_properties", b"dcpep_set_display_refresh_properties\0"),
    flush_supports_power: m(b"A468", "IOMFB::flush_supports_power", b"dcpep_flush_supports_power\0"),
    abort_swaps: Some(m(b"A469", "IOMFB::abort_swaps_dcp", b"iomfbep_abort_swaps_dcp\0")),
    set_power_state: m(b"A473", "IOMFB::set_power_state", b"dcpep_set_power_state\0"),
    update_dfb: None,
    prepare_wake: Some(m(b"A414", "IOMFB::prepare_wake", b"dcpep_prepare_wake\0")),
    finish_wake: Some(m(b"A474", "IOMFB::finish_wake", b"dcpep_finish_wake\0")),
    get_mode_info: Some(m(b"A364", "IOMFB::get_mode_info", b"dcpep_get_mode_info\0")),
    update_notify_clients: Some(m(b"A035", "IOMFB::update_notify_clients", b"dcpep_update_notify_clients\0")),
};

static METHODS_A18_PRO_V26_6: MethodTable = MethodTable {
    late_init_signal: m(b"A000", "IOMFB::late_init_signal", b"dcpep_late_init_signal\0"),
    setup_video_limits: m(b"A025", "IOMFB::setup_video_limits", b"dcpep_setup_video_limits\0"),
    pmu_service_matched: m(b"A131", "IOMFB::pmu_service_matched", b"iomfbep_a131_pmu_service_matched\0"),
    backlight_service_matched: m(b"A132", "IOMFB::backlight_service_matched", b"iomfbep_a132_backlight_service_matched\0"),
    set_create_dfb: m(b"A385", "IOMFB::set_create_dfb", b"dcpep_set_create_dfb\0"),
    vi_set_temperature_hint: m(b"A386", "IOMFB::vi_set_temperature_hint", b"iomfbep_a358_vi_set_temperature_hint\0"),
    start_signal: m(b"A401", "IOMFB::start_signal", b"dcpep_start_signal\0"),
    swap_start: m(b"A406", "IOMFB::swap_start", b"dcpep_swap_start\0"),
    swap_submit: m(b"A408", "IOMFB::swap_submit", b"dcpep_swap_submit\0"),
    set_display_device: m(b"A411", "IOMFB::set_display_device", b"dcpep_set_display_device\0"),
    is_main_display: m(b"A412", "IOMFB::is_main_display", b"dcpep_is_main_display\0"),
    set_digital_out_mode: Some(m(b"A413", "IOMFB::set_digital_out_mode", b"dcpep_set_digital_out_mode\0")),
    set_matrix: m(b"A423", "IOMFB::set_matrix", b"iomfbep_set_matrix\0"),
    get_color_remap_mode: m(b"A427", "IOMFB::get_color_remap_mode", b"iomfbep_get_color_remap_mode\0"),
    set_parameter_dcp: m(b"A442", "IOMFB::set_parameter_dcp", b"dcpep_set_parameter_dcp\0"),
    create_default_fb: m(b"A446", "IOMFB::create_default_fb", b"dcpep_create_default_fb\0"),
    enable_video_power_savings: m(b"A450", "IOMFB::enable_disable_video_power_savings", b"dcpep_enable_disable_video_power_savings\0"),
    first_client_open: m(b"A457", "IOMFB::first_client_open", b"dcpep_first_client_open\0"),
    last_client_close: Some(m(b"A458", "IOMFB::last_client_close", b"iomfbep_last_client_close\0")),
    set_display_refresh_properties: m(b"A465", "IOMFB::set_display_refresh_properties", b"dcpep_set_display_refresh_properties\0"),
    flush_supports_power: m(b"A468", "IOMFB::flush_supports_power", b"dcpep_flush_supports_power\0"),
    abort_swaps: Some(m(b"A469", "IOMFB::abort_swaps_dcp", b"iomfbep_abort_swaps_dcp\0")),
    set_power_state: m(b"A473", "IOMFB::set_power_state", b"dcpep_set_power_state\0"),
    update_dfb: Some(m(b"A472", "IOMFB::update_dfb", b"iomfbep_update_dfb\0")),
    prepare_wake: Some(m(b"A414", "IOMFB::prepare_wake", b"dcpep_prepare_wake\0")),
    finish_wake: Some(m(b"A474", "IOMFB::finish_wake", b"dcpep_finish_wake\0")),
    get_mode_info: Some(m(b"A364", "IOMFB::get_mode_info", b"dcpep_get_mode_info\0")),
    update_notify_clients: Some(m(b"A031", "IOMFB::update_notify_clients", b"dcpep_update_notify_clients\0")),
};

static METHODS_M5_V27_3: MethodTable = MethodTable {
    late_init_signal: m(b"A000", "IOMFB::late_init_signal", b"dcpep_late_init_signal\0"),
    setup_video_limits: m(b"A027", "IOMFB::setup_video_limits", b"dcpep_setup_video_limits\0"),
    pmu_service_matched: m(b"A136", "IOMFB::pmu_service_matched", b"iomfbep_a131_pmu_service_matched\0"),
    backlight_service_matched: m(b"A137", "IOMFB::backlight_service_matched", b"iomfbep_a132_backlight_service_matched\0"),
    set_create_dfb: m(b"A390", "IOMFB::set_create_dfb", b"dcpep_set_create_dfb\0"),
    vi_set_temperature_hint: m(b"A391", "IOMFB::vi_set_temperature_hint", b"iomfbep_a358_vi_set_temperature_hint\0"),
    start_signal: m(b"A400", "IOMFB::start_signal", b"dcpep_start_signal\0"),
    swap_start: m(b"A456", "IOMFB::swap_start", b"dcpep_swap_start\0"),
    swap_submit: m(b"A457", "IOMFB::swap_submit", b"dcpep_swap_submit\0"),
    set_display_device: m(b"A461", "IOMFB::set_display_device", b"dcpep_set_display_device\0"),
    is_main_display: m(b"A462", "IOMFB::is_main_display", b"dcpep_is_main_display\0"),
    set_digital_out_mode: Some(m(b"A463", "IOMFB::set_digital_out_mode", b"dcpep_set_digital_out_mode\0")),
    set_matrix: m(b"A473", "IOMFB::set_matrix", b"iomfbep_set_matrix\0"),
    get_color_remap_mode: m(b"A477", "IOMFB::get_color_remap_mode", b"iomfbep_get_color_remap_mode\0"),
    set_parameter_dcp: m(b"A500", "IOMFB::set_parameter_dcp", b"dcpep_set_parameter_dcp\0"),
    create_default_fb: m(b"A504", "IOMFB::create_default_fb", b"dcpep_create_default_fb\0"),
    enable_video_power_savings: m(b"A508", "IOMFB::enable_disable_video_power_savings", b"dcpep_enable_disable_video_power_savings\0"),
    first_client_open: m(b"A451", "IOMFB::first_client_open", b"dcpep_first_client_open\0"),
    last_client_close: None,
    set_display_refresh_properties: m(b"A526", "IOMFB::set_display_refresh_properties", b"dcpep_set_display_refresh_properties\0"),
    flush_supports_power: m(b"A529", "IOMFB::flush_supports_power", b"dcpep_flush_supports_power\0"),
    abort_swaps: None,
    set_power_state: m(b"A535", "IOMFB::set_power_state", b"dcpep_set_power_state\0"),
    update_dfb: None,
    prepare_wake: Some(m(b"A464", "IOMFB::prepare_wake", b"dcpep_prepare_wake\0")),
    finish_wake: Some(m(b"A536", "IOMFB::finish_wake", b"dcpep_finish_wake\0")),
    get_mode_info: Some(m(b"A364", "IOMFB::get_mode_info", b"dcpep_get_mode_info\0")),
    update_notify_clients: Some(m(b"A033", "IOMFB::update_notify_clients", b"dcpep_update_notify_clients\0")),
};

pub const fn methods_for_chip(chip: ChipProfile) -> &'static MethodTable {
    match chip {
        ChipProfile::M1V12_3 => &METHODS_V12_3,
        ChipProfile::M1V13_5 => &METHODS_V13_5,
        ChipProfile::M1V14_7 => &METHODS_V14_7,
        ChipProfile::M4 | ChipProfile::M4Max => &METHODS_M4_V26_6,
        ChipProfile::A18Pro => &METHODS_A18_PRO_V26_6,
        ChipProfile::M5 => &METHODS_M5_V27_3,
    }
}

// ---- Shared zero-trust callback implementations ----

#[inline]
fn trace_cb(eng: &IomfbEngine, tag: u16, c_name: &'static [u8]) {
    unsafe { dcp_host_trace_cb(eng.host, tag as c_int, c_name.as_ptr().cast::<c_char>()) };
}

fn cb_rt_bandwidth_legacy(eng: &mut IomfbEngine, tag: u16, _in: &[u8], out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_rt_bandwidth\0");
    let mut bw = HostBwInfo::default();
    unsafe { dcp_host_get_bw_info(eng.host, &mut bw) };
    let mut resp = RtBandwidthLegacy::default();
    if !bw.disabled && bw.has_scratch {
        resp.reg_scratch = Le64::new(bw.scratch_addr);
    }
    if !bw.disabled && bw.has_doorbell {
        resp.reg_doorbell = Le64::new(bw.doorbell_addr);
        resp.doorbell_bit = Le32::new(bw.doorbell_bit);
        resp.padding[3] = Le32::new(0x4);
    }
    resp.write_to_slice(out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_rt_bandwidth_t8140(eng: &mut IomfbEngine, tag: u16, _in: &[u8], out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"rt_bandwidth_t8140\0");
    let mut bw = HostBwInfo::default();
    unsafe { dcp_host_get_bw_info(eng.host, &mut bw) };
    let mut resp = RtBandwidthCompact::default();
    if !bw.disabled {
        resp.scratch = Le64::new(bw.scratch_addr);
        resp.doorbell = Le64::new(bw.doorbell_addr);
    }
    resp.write_to_slice(out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_rt_bandwidth_m5(eng: &mut IomfbEngine, tag: u16, _in: &[u8], out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"rt_bandwidth_t8142\0");
    let mut bw = HostBwInfo::default();
    unsafe { dcp_host_get_bw_info(eng.host, &mut bw) };
    let mut resp = RtBandwidthCompact::default();
    if !bw.disabled {
        resp.scratch = Le64::new(bw.scratch_addr);
    }
    resp.write_to_slice(out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_set_frame_sync_legacy(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_set_frame_sync_props\0");
    let _req = SetFrameSyncPropsReqLegacy::read_from_slice(raw_in)?;
    if raw_out.len() != 28 {
        return Err(EPROTO);
    }
    raw_out.fill(0);
    Ok(CallbackAction::AckNow)
}

fn cb_set_frame_sync_v26(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_set_frame_sync_props\0");
    let req = SetFrameSyncPropsReqV26::read_from_slice(raw_in)?;
    let mut resp = m4::handle_set_frame_sync_props(req);
    if matches!(eng.chip, ChipProfile::A18Pro) {
        for idx in [65usize, 66, 68, 73, 74, 75, 76] {
            resp.props[idx] = 0;
        }
    }
    resp.write_to_slice(raw_out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_passthrough_dict_v26(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_passthrough_dict\0");
    let req = DictPassthroughReqV26::read_from_slice(raw_in)?;
    let resp = m4::handle_passthrough_dict(req);
    resp.write_to_slice(raw_out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_set_property_dict_m4(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_set_property_dict_v26_6\0");
    let req = DictPassthroughReqV26::read_from_slice(raw_in)?;
    if let Some(iv) = m4::parse_property_dict_refresh(&req) {
        unsafe { dcp_host_set_refresh_intervals(eng.host, iv.minimum, iv.maximum, iv.step) };
    }
    if let Some(b) = raw_out.first_mut() {
        *b = 1;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_match_pmu_service(eng: &mut IomfbEngine, tag: u16, _in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"iomfbep_cb_match_pmu_service\0");
    eng.push_raw(
        false,
        eng.methods.vi_set_temperature_hint,
        &[],
        4,
        Continuation::AckCbOnFinish {
            write_true_to_parent: false,
        },
    );
    Ok(CallbackAction::DeferAck)
}

fn cb_match_pmu_service_2(eng: &mut IomfbEngine, tag: u16, _in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"iomfbep_cb_match_pmu_service_2\0");
    eng.push_raw(
        false,
        eng.methods.pmu_service_matched,
        &[],
        4,
        Continuation::AckCbOnFinish {
            write_true_to_parent: true,
        },
    );
    Ok(CallbackAction::DeferAck)
}

fn cb_match_backlight_service(eng: &mut IomfbEngine, tag: u16, _in: &[u8], out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"iomfbep_cb_match_backlight_service\0");
    if !eng.host_state().has_panel {
        if let Some(b) = out.first_mut() {
            *b = 1;
        }
        return Ok(CallbackAction::AckNow);
    }
    eng.push_raw(
        false,
        eng.methods.backlight_service_matched,
        &[],
        4,
        Continuation::AckCbOnFinish {
            write_true_to_parent: true,
        },
    );
    Ok(CallbackAction::DeferAck)
}

fn cb_boot_1(eng: &mut IomfbEngine, tag: u16, _in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_boot_1\0");
    eng.push_raw(false, eng.methods.set_create_dfb, &[], 0, Continuation::Boot1_5);
    Ok(CallbackAction::DeferAck)
}

fn cb_native_boot_capability_t8140(eng: &mut IomfbEngine, tag: u16, _in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"native_boot_capability_query\0");
    let m_cap = MethodSpec {
        tag: *b"A033",
        name: "IOMFB::native_early_boot_capability",
        c_name: b"native_early_boot_capability\0",
    };
    eng.push_raw(
        false,
        m_cap,
        &[],
        4,
        Continuation::AckCbOnFinish {
            write_true_to_parent: true,
        },
    );
    Ok(CallbackAction::DeferAck)
}

fn cb_create_default_fb_t8140(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"create_default_fb_with_metadata\0");
    if raw_in.len() != 8 || raw_out.is_empty() {
        return Err(EPROTO);
    }
    if !eng.host_state().has_panel {
        raw_out[0] = 1;
        return Ok(CallbackAction::AckNow);
    }
    let w = u32::from_le_bytes([raw_in[0], raw_in[1], raw_in[2], raw_in[3]]);
    let h = u32::from_le_bytes([raw_in[4], raw_in[5], raw_in[6], raw_in[7]]);
    if w == 0 || h == 0 || w > 0xffff || h > 0xffff {
        raw_out[0] = 0;
        return Ok(CallbackAction::AckNow);
    }
    let tiles_x = (w as u64).div_ceil(16);
    let tiles_y = (h as u64).div_ceil(16);
    let meta_x = (w.next_power_of_two() as u64).div_ceil(16);
    let meta_y = (h.next_power_of_two() as u64).div_ceil(16);
    let data_bytes = tiles_x * tiles_y * 16 * 16 * 4;
    let meta_bytes = (meta_x * meta_y * 8).div_ceil(16) * 16;
    let total_size = (data_bytes + meta_bytes).div_ceil(16384) * 16384;
    if total_size > u32::MAX as u64 {
        raw_out[0] = 0;
        return Ok(CallbackAction::AckNow);
    }
    let surf_id = unsafe { dcp_host_primary_plane_id(eng.host) };
    if surf_id == 0 {
        raw_out[0] = 0;
        return Ok(CallbackAction::AckNow);
    }
    // Build 560-byte `neo_dfb_update_req` (`SurfaceModern` 556B + `surface_null` 1B + pad 3B)
    let mut update = [0u8; 560];
    update[2] = 1; // is_premultiplied
    update[11..15].copy_from_slice(&0x4247_5241u32.to_le_bytes()); // DCP_FORMAT_BGRA ('A','R','G','B')
    update[25..27].copy_from_slice(&1u16.to_le_bytes()); // pix_size
    update[27] = 1; // pel_w
    update[28] = 1; // pel_h
    update[41..45].copy_from_slice(&(total_size as u32).to_le_bytes()); // buf_size
    update[53..57].copy_from_slice(&surf_id.to_le_bytes()); // surface_id
    update[81..89].copy_from_slice(&1u64.to_le_bytes()); // has_comp
    update[329..337].copy_from_slice(&1u64.to_le_bytes()); // has_planes
    if let Some(m_upd) = eng.methods.update_dfb {
        eng.push_raw(false, m_upd, &update, 4, Continuation::NeoDfbUpdated);
        Ok(CallbackAction::DeferAck)
    } else {
        raw_out[0] = 0;
        Ok(CallbackAction::AckNow)
    }
}

const K_IO_RETURN_UNSUPPORTED: u32 = 0xe000_02c7;

fn cb_request_disp_clock(
    eng: &mut IomfbEngine,
    tag: u16,
    _in: &[u8],
    out: &mut [u8],
) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_request_disp_clock\0");
    if out.len() >= 4 {
        Le32::new(K_IO_RETURN_UNSUPPORTED).write_to_slice(&mut out[..4])?;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_create_backlight_service(eng: &mut IomfbEngine, tag: u16, _in: &[u8], out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_create_backlight_service\0");
    if let Some(b) = out.first_mut() {
        *b = if eng.host_state().has_panel { 1 } else { 0 };
    }
    Ok(CallbackAction::AckNow)
}

fn cb_get_tiling_state(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_get_tiling_state\0");
    let _req = GetTilingStateReq::read_from_slice(raw_in)?;
    let resp = GetTilingStateResp {
        value: Le32::new(0),
        ret: Le32::new(1),
    };
    resp.write_to_slice(raw_out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_read_edt_data_legacy(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_read_edt_data\0");
    let req = ReadEdtDataReq::read_from_slice(raw_in)?;
    let mut resp = m1_wire::ReadEdtDataRespLegacy::default();
    resp.value[0] = req.value[0];
    resp.ret = 0;
    resp.write_to_slice(raw_out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_read_edt_data_v26(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_read_edt_data\0");
    let req = ReadEdtDataReq::read_from_slice(raw_in)?;
    let mut resp = ReadEdtDataRespV26::default();
    resp.value[0] = req.value[0];
    resp.ret = 0;
    resp.write_to_slice(raw_out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_prop_start(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_prop_start\0");
    let len = Le32::read_from_slice(raw_in)?.get();
    let ok = unsafe { dcp_host_prop_start(eng.host, len) };
    if let Some(b) = raw_out.first_mut() {
        *b = ok;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_prop_chunk(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_prop_chunk\0");
    let req = PropChunkReq::read_from_slice(raw_in)?;
    let len = req.length.get();
    if (len as usize) > req.data.len() {
        if let Some(b) = raw_out.first_mut() {
            *b = 0;
        }
        return Ok(CallbackAction::AckNow);
    }
    let ok = unsafe { dcp_host_prop_chunk(eng.host, req.data.as_ptr(), req.offset.get(), len) };
    if let Some(b) = raw_out.first_mut() {
        *b = ok;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_prop_end(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_prop_end\0");
    let mut req = PropEndReq::read_from_slice(raw_in)?;
    req.key[0x3f] = 0; // force NUL termination against untrusted firmware
    let ok = unsafe { dcp_host_prop_end(eng.host, req.key.as_ptr().cast::<c_char>()) };
    if let Some(b) = raw_out.first_mut() {
        *b = ok;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_allocate_bandwidth(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_allocate_bandwidth\0");
    if raw_in.len() < 16 || raw_out.len() != 20 {
        return Err(EPROTO);
    }
    raw_out[0..8].copy_from_slice(&raw_in[0..8]);
    raw_out[8..16].copy_from_slice(&raw_in[8..16]);
    raw_out[16..20].copy_from_slice(&1u32.to_le_bytes());
    Ok(CallbackAction::AckNow)
}

fn cb_map_piodma(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_map_piodma\0");
    let req = MapBufReq::read_from_slice(raw_in)?;
    let mut dva = 0u64;
    let ret = unsafe { dcp_host_map_piodma(eng.host, req.buffer.get(), &mut dva) };
    if eng.chip.is_v26_6_plus() {
        let resp = MapBufRespV26 {
            buffer: Le32::new(req.buffer.get() as u32),
            dva: Le64::new(dva),
            ret: Le32::new(ret),
        };
        resp.write_to_slice(raw_out)?;
    } else {
        let resp = MapBufRespLegacy {
            vaddr: Le64::new(0),
            dva: Le64::new(dva),
            ret: Le32::new(ret),
        };
        resp.write_to_slice(raw_out)?;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_unmap_piodma_legacy(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_unmap_piodma\0");
    let req = UnmapPiodmaReqLegacy::read_from_slice(raw_in)?;
    unsafe { dcp_host_unmap_piodma(eng.host, req.buffer.get(), req.dva.get()) };
    Ok(CallbackAction::AckNow)
}

fn cb_unmap_piodma_v26(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_unmap_piodma\0");
    let req = UnmapPiodmaReqV26::read_from_slice(raw_in)?;
    unsafe { dcp_host_unmap_piodma(eng.host, req.buffer.get(), req.dva.get()) };
    Ok(CallbackAction::AckNow)
}

fn cb_get_time(eng: &mut IomfbEngine, tag: u16, _in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_get_time\0");
    let ms = unsafe { dcp_host_get_time_ms() };
    Le64::new(ms).write_to_slice(raw_out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_pr_publish(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"iomfb_cb_pr_publish\0");
    let prop = IomfbPropertyWire::read_from_slice(raw_in)?;
    let id = prop.id.get();
    let val = prop.value.get();
    match eng.chip {
        ChipProfile::A18Pro if id == 19 => {
            unsafe { dcp_host_publish_nits(eng.host, val, false, true) };
        }
        ChipProfile::M1V12_3 | ChipProfile::M1V13_5 if id == 15 => {
            unsafe { dcp_host_publish_nits(eng.host, val, true, false) };
        }
        ChipProfile::M1V14_7 if id == 19 => {
            unsafe { dcp_host_publish_nits(eng.host, val, true, false) };
        }
        _ => {}
    }
    Ok(CallbackAction::AckNow)
}

fn cb_provider_property_t8140(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"get_provider_property_from_dt\0");
    let req = a18_pro::wire::ProviderPropertyReq::read_from_slice(raw_in)?;
    let mut resp = a18_pro::wire::ProviderPropertyResp::default();
    if let Some((_key, cap)) = a18_pro::validate_provider_property_req(&req) {
        let len = unsafe {
            dcp_host_read_provider_prop(
                eng.host,
                req.key.as_ptr().cast::<c_char>(),
                resp.value.as_mut_ptr(),
                cap as u32,
            )
        };
        resp.length = Le32::new(len);
    }
    resp.write_to_slice(raw_out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_get_uint_prop(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_get_uint_prop\0");
    let req = ObjPropIntReq::read_from_slice(raw_in)?;
    let mut resp = GetUintPropResp::default();
    let nul = req.key.iter().position(|&b| b == 0).unwrap_or(req.key.len());
    if eng.host_state().has_mini_led && &req.obj == b"SUMP" && &req.key[..nul] == b"Temperature" {
        resp.value = Le64::new(3029);
        resp.ret = 1;
    }
    resp.write_to_slice(raw_out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_get_frequency(eng: &mut IomfbEngine, tag: u16, _in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_get_frequency\0");
    let rate = unsafe { dcp_host_get_clk_rate(eng.host) };
    Le64::new(rate).write_to_slice(raw_out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_map_reg(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_map_reg\0");
    if matches!(eng.chip, ChipProfile::M1V12_3) {
        let req = m1_wire::MapRegReqV12::read_from_slice(raw_in)?;
        let (mut dva, mut addr, mut len) = (0u64, 0u64, 0u64);
        let ret = unsafe {
            dcp_host_map_reg(eng.host, req.index.get(), false, false, &mut dva, &mut addr, &mut len)
        };
        let resp = m1_wire::MapRegRespV12 {
            addr: Le64::new(addr),
            length: Le64::new(len),
            ret: Le32::new(ret),
        };
        resp.write_to_slice(raw_out)?;
    } else {
        let req = MapRegReqModern::read_from_slice(raw_in)?;
        let (mut dva, mut addr, mut len) = (0u64, 0u64, 0u64);
        let direct_pa = eng.chip.is_v26_6_plus();
        let ret = unsafe {
            dcp_host_map_reg(eng.host, req.index.get(), direct_pa, true, &mut dva, &mut addr, &mut len)
        };
        let resp = MapRegRespModern {
            dva: Le64::new(dva),
            addr: Le64::new(addr),
            length: Le64::new(len),
            ret: Le32::new(ret),
        };
        resp.write_to_slice(raw_out)?;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_sr_set_property_int(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"iomfbep_cb_sr_set_property_int\0");
    let req = ObjPropIntReq::read_from_slice(raw_in)?;
    let nul = req.key.iter().position(|&b| b == 0).unwrap_or(req.key.len());
    if &req.obj == b"FMOI" && &req.key[..nul] == b"Brightness_Scale" && req.value_null == 0 {
        unsafe { dcp_host_set_brightness_scale(eng.host, req.value.get() as i32) };
    }
    if let Some(b) = raw_out.first_mut() {
        *b = 1;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_allocate_buffer(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_allocate_buffer\0");
    let req = AllocateBufferReq::read_from_slice(raw_in)?;
    let (mut dva, mut dva_size, mut id) = (0u64, 0u64, 0u32);
    unsafe { dcp_host_alloc_buffer(eng.host, req.size.get(), &mut dva, &mut dva_size, &mut id) };
    if matches!(eng.chip, ChipProfile::M5) {
        let resp = m5::wire::AllocateBufferResp {
            dva: Le64::new(dva),
            dva_size: Le64::new(dva_size),
            mem_desc_id: Le32::new(id),
        };
        resp.write_to_slice(raw_out)?;
    } else {
        let resp = AllocateBufferResp {
            paddr: Le64::new(0),
            dva: Le64::new(dva),
            dva_size: Le64::new(dva_size),
            mem_desc_id: Le32::new(id),
        };
        resp.write_to_slice(raw_out)?;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_map_physical(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_map_physical\0");
    let req = MapPhysicalReq::read_from_slice(raw_in)?;
    let (mut dva, mut dva_size, mut id) = (0u64, 0u64, 0u32);
    unsafe {
        dcp_host_map_physical(eng.host, req.paddr.get(), req.size.get(), &mut dva, &mut dva_size, &mut id)
    };
    let resp = MapPhysicalResp {
        dva: Le64::new(dva),
        dva_size: Le64::new(dva_size),
        mem_desc_id: Le32::new(id),
    };
    resp.write_to_slice(raw_out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_release_mem_desc(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_release_mem_desc\0");
    let id = Le32::read_from_slice(raw_in)?.get();
    let ok = unsafe { dcp_host_release_mem_desc(eng.host, id) };
    if let Some(b) = raw_out.first_mut() {
        *b = ok;
    }
    Ok(CallbackAction::AckNow)
}

fn cb_scanout_clock_t8140(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"power_up_scanout_dart_clock\0");
    if raw_in.is_empty() || raw_out.len() < 4 {
        return Err(EPROTO);
    }
    let ret = a18_pro::handle_scanout_clock(raw_in[0]);
    raw_out[0..4].copy_from_slice(&ret.to_le_bytes());
    Ok(CallbackAction::AckNow)
}

fn cb_power_up_dart_u64(eng: &mut IomfbEngine, tag: u16, _in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"power_up_dart_u64\0");
    if raw_out.len() < 8 {
        return Err(EPROTO);
    }
    raw_out[0..8].fill(0);
    Ok(CallbackAction::AckNow)
}

fn cb_hotplug_legacy(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_hotplug\0");
    let connected = Le64::read_from_slice(raw_in)?.get();
    unsafe { dcp_host_on_hotplug(eng.host, connected) };
    Ok(CallbackAction::AckNow)
}

fn cb_hotplug_v26(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], raw_out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_hotplug\0");
    let req = HotplugReqV26::read_from_slice(raw_in)?;
    let connected = req.connected.get();
    unsafe { dcp_host_on_hotplug(eng.host, connected) };
    let mut resp = HotplugRespV26 { opaque: [0; 0x4c] };
    if connected != 0 {
        resp.opaque[0x47..0x4b].fill(0xff);
    }
    resp.write_to_slice(raw_out)?;
    Ok(CallbackAction::AckNow)
}

fn cb_hotplug_t8140(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"hotplug_notification_preserve_output\0");
    if raw_in.len() < 8 {
        return Err(EPROTO);
    }
    let connected = u64::from_le_bytes([
        raw_in[0], raw_in[1], raw_in[2], raw_in[3], raw_in[4], raw_in[5], raw_in[6], raw_in[7],
    ]);
    unsafe { dcp_host_on_hotplug(eng.host, connected) };
    Ok(CallbackAction::AckNow)
}

fn cb_swap_complete(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_swap_complete\0");
    if eng.chip.is_v26_6_plus() {
        let resp = SwapCompleteV26::read_from_slice(raw_in)?;
        let ts: [u64; 5] = [
            resp.timestamps[0].get(),
            resp.timestamps[1].get(),
            resp.timestamps[2].get(),
            resp.timestamps[3].get(),
            resp.timestamps[4].get(),
        ];
        let opaque_ts = u64::from_le_bytes([
            resp.opaque[0x1a],
            resp.opaque[0x1b],
            resp.opaque[0x1c],
            resp.opaque[0x1d],
            resp.opaque[0x1e],
            resp.opaque[0x1f],
            resp.opaque[0x20],
            resp.opaque[0x21],
        ]);
        unsafe {
            dcp_host_on_swap_complete(
                eng.host,
                resp.swap_id.get(),
                true,
                resp.opaque[0],
                opaque_ts,
                ts.as_ptr(),
                matches!(eng.chip, ChipProfile::A18Pro),
            );
        }
    } else {
        let swap_id = if matches!(eng.chip, ChipProfile::M1V12_3) {
            m1_wire::SwapCompleteV12::read_from_slice(raw_in)?.swap_id.get()
        } else {
            m1_wire::SwapCompleteV13::read_from_slice(raw_in)?.swap_id.get()
        };
        let ts = [0u64; 5];
        unsafe {
            dcp_host_on_swap_complete(eng.host, swap_id, false, 0, 0, ts.as_ptr(), false);
        }
    }
    Ok(CallbackAction::AckNow)
}

fn cb_swap_complete_intent(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_swap_complete_intent_gated\0");
    if eng.chip.is_v26_6_plus() {
        let info = SwapCompleteIntentV26::read_from_slice(raw_in)?;
        unsafe {
            dcp_host_trace_swap_intent(eng.host, info.swap_id.get(), info.width.get(), info.height.get());
        }
    } else {
        let info = m1_wire::SwapCompleteIntentLegacy::read_from_slice(raw_in)?;
        unsafe {
            dcp_host_trace_swap_intent(eng.host, info.swap_id.get(), info.width.get(), info.height.get());
        }
    }
    Ok(CallbackAction::AckNow)
}

fn cb_abort_swap_ap_gated(eng: &mut IomfbEngine, tag: u16, raw_in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"dcpep_cb_abort_swap_ap_gated\0");
    let swap_id = Le32::read_from_slice(raw_in)?.get();
    unsafe { dcp_host_trace_abort_swap(eng.host, swap_id) };
    Ok(CallbackAction::AckNow)
}

fn cb_enable_backlight_msg(eng: &mut IomfbEngine, tag: u16, _in: &[u8], _out: &mut [u8]) -> Result<CallbackAction> {
    trace_cb(eng, tag, b"iomfbep_cb_enable_backlight_message_ap_gated\0");
    unsafe { dcp_host_mark_brightness_update(eng.host, true) };
    Ok(CallbackAction::AckNow)
}

// ---- Per-chip static Dxxx callback dispatch tables ----

static CB_V12_3: &[CallbackEntry<IomfbEngine>] = &[
    const_cb_true(0, "IOMFB_AP::did_boot_signal"),
    const_cb_true(1, "IOMFB_AP::did_power_on_signal"),
    const_cb_nop(2, "IOMFB_AP::will_power_off_signal"),
    raw_cb(3, "IOMFB_AP::rt_bandwidth", cb_rt_bandwidth_legacy),
    raw_cb(100, "IOMFB_AP::match_pmu_service", cb_match_pmu_service),
    const_cb_zero(101, "IOMFB_AP::get_display_default_stride"),
    const_cb_nop(102, "IOMFB_AP::set_number_property"),
    const_cb_nop(103, "IOMFB_AP::set_boolean_property"),
    const_cb_nop(106, "IOMFB_AP::remove_property"),
    const_cb_true(107, "IOMFB_AP::create_provider_service"),
    const_cb_true(108, "IOMFB_AP::create_product_service"),
    const_cb_true(109, "IOMFB_AP::create_pmu_service"),
    const_cb_true(110, "IOMFB_AP::create_iomfb_service"),
    raw_cb(111, "IOMFB_AP::create_backlight_service", cb_create_backlight_service),
    raw_cb(116, "IOMFB_AP::boot_1", cb_boot_1),
    const_cb_false(117, "IOMFB_AP::is_dark_boot"),
    const_cb_false(118, "IOMFB_AP::is_waking_from_hibernate"),
    raw_cb(120, "IOMFB_AP::read_edt_data", cb_read_edt_data_legacy),
    raw_cb(122, "IOMFB_AP::prop_start", cb_prop_start),
    raw_cb(123, "IOMFB_AP::prop_chunk", cb_prop_chunk),
    raw_cb(124, "IOMFB_AP::prop_end", cb_prop_end),
    raw_cb(201, "IOMFB_AP::map_piodma", cb_map_piodma),
    raw_cb(202, "IOMFB_AP::unmap_piodma", cb_unmap_piodma_legacy),
    raw_cb(206, "IOMFB_AP::match_pmu_service_2", cb_match_pmu_service_2),
    raw_cb(207, "IOMFB_AP::match_backlight_service", cb_match_backlight_service),
    raw_cb(208, "IOMFB_AP::get_time", cb_get_time),
    const_cb_nop(211, "IOMFB_AP::update_backlight_factor_prop"),
    raw_cb(300, "IOMFB_AP::pr_publish", cb_pr_publish),
    raw_cb(401, "IOMFB_AP::get_uint_prop", cb_get_uint_prop),
    const_cb_nop(404, "IOMFB_AP::sr_set_uint_prop"),
    const_cb_nop(406, "IOMFB_AP::set_fx_prop"),
    raw_cb(408, "IOMFB_AP::get_frequency", cb_get_frequency),
    raw_cb(411, "IOMFB_AP::map_reg", cb_map_reg),
    const_cb_true(413, "IOMFB_AP::sr_set_property_dict"),
    raw_cb(414, "IOMFB_AP::sr_set_property_int", cb_sr_set_property_int),
    const_cb_true(415, "IOMFB_AP::sr_set_property_bool"),
    raw_cb(451, "IOMFB_AP::allocate_buffer", cb_allocate_buffer),
    raw_cb(452, "IOMFB_AP::map_physical", cb_map_physical),
    raw_cb(456, "IOMFB_AP::release_mem_desc", cb_release_mem_desc),
    const_cb_true(552, "IOMFB_AP::set_property_dict_0"),
    const_cb_true(561, "IOMFB_AP::set_property_dict"),
    const_cb_true(563, "IOMFB_AP::set_property_int"),
    const_cb_true(565, "IOMFB_AP::set_property_bool"),
    const_cb_true(567, "IOMFB_AP::set_property_str"),
    const_cb_zero(574, "IOMFB_AP::power_up_dart"),
    raw_cb(576, "IOMFB_AP::hotplug", cb_hotplug_legacy),
    const_cb_nop(577, "IOMFB_AP::powerstate_notify"),
    const_cb_true(582, "IOMFB_AP::create_default_fb_surface"),
    const_cb_nop(584, "IOMFB_AP::clear_default_surface"),
    const_cb_nop(588, "IOMFB_AP::resize_default_fb_surface_gated"),
    raw_cb(589, "IOMFB_AP::swap_complete", cb_swap_complete),
    raw_cb(591, "IOMFB_AP::swap_complete_intent_gated", cb_swap_complete_intent),
    raw_cb(592, "IOMFB_AP::abort_swap_ap_gated", cb_abort_swap_ap_gated),
    raw_cb(593, "IOMFB_AP::enable_backlight_message_ap_gated", cb_enable_backlight_msg),
    const_cb_nop(594, "IOMFB_AP::setSystemConsoleMode"),
    const_cb_false(596, "IOMFB_AP::isDFBAllocated"),
    const_cb_false(597, "IOMFB_AP::preserveContents"),
    const_cb_nop(598, "IOMFB_AP::find_swap_function_gated"),
];

static CB_V13_5: &[CallbackEntry<IomfbEngine>] = &[
    const_cb_true(0, "IOMFB_AP::did_boot_signal"),
    const_cb_true(1, "IOMFB_AP::did_power_on_signal"),
    const_cb_nop(2, "IOMFB_AP::will_power_off_signal"),
    raw_cb(3, "IOMFB_AP::rt_bandwidth", cb_rt_bandwidth_legacy),
    raw_cb(6, "IOMFB_AP::set_frame_sync_props", cb_set_frame_sync_legacy),
    raw_cb(100, "IOMFB_AP::match_pmu_service", cb_match_pmu_service),
    const_cb_zero(101, "IOMFB_AP::get_display_default_stride"),
    const_cb_nop(102, "IOMFB_AP::set_number_property"),
    const_cb_nop(103, "IOMFB_AP::trigger_user_cal_loader"),
    const_cb_nop(104, "IOMFB_AP::set_boolean_property"),
    const_cb_nop(107, "IOMFB_AP::remove_property"),
    const_cb_true(108, "IOMFB_AP::create_provider_service"),
    const_cb_true(109, "IOMFB_AP::create_product_service"),
    const_cb_true(110, "IOMFB_AP::create_pmu_service"),
    const_cb_true(111, "IOMFB_AP::create_iomfb_service"),
    raw_cb(112, "IOMFB_AP::create_backlight_service", cb_create_backlight_service),
    const_cb_true(113, "IOMFB_AP::create_nvram_service"),
    raw_cb(114, "IOMFB_AP::get_tiling_state", cb_get_tiling_state),
    const_cb_false(115, "IOMFB_AP::set_tiling_state"),
    raw_cb(120, "IOMFB_AP::boot_1", cb_boot_1),
    const_cb_false(121, "IOMFB_AP::is_dark_boot"),
    const_cb_false(122, "IOMFB_AP::is_waking_from_hibernate"),
    raw_cb(124, "IOMFB_AP::read_edt_data", cb_read_edt_data_legacy),
    raw_cb(126, "IOMFB_AP::prop_start", cb_prop_start),
    raw_cb(127, "IOMFB_AP::prop_chunk", cb_prop_chunk),
    raw_cb(128, "IOMFB_AP::prop_end", cb_prop_end),
    raw_cb(129, "IOMFB_AP::allocate_bandwidth", cb_allocate_bandwidth),
    raw_cb(201, "IOMFB_AP::map_piodma", cb_map_piodma),
    raw_cb(202, "IOMFB_AP::unmap_piodma", cb_unmap_piodma_legacy),
    raw_cb(206, "IOMFB_AP::match_pmu_service_2", cb_match_pmu_service_2),
    raw_cb(207, "IOMFB_AP::match_backlight_service", cb_match_backlight_service),
    const_cb_nop(208, "IOMFB_AP::update_backlight_factor_prop"),
    raw_cb(209, "IOMFB_AP::get_time", cb_get_time),
    raw_cb(300, "IOMFB_AP::pr_publish", cb_pr_publish),
    raw_cb(401, "IOMFB_AP::get_uint_prop", cb_get_uint_prop),
    const_cb_nop(404, "IOMFB_AP::sr_set_uint_prop"),
    const_cb_nop(406, "IOMFB_AP::set_fx_prop"),
    raw_cb(408, "IOMFB_AP::get_frequency", cb_get_frequency),
    raw_cb(411, "IOMFB_AP::map_reg", cb_map_reg),
    const_cb_true(413, "IOMFB_AP::sr_set_property_dict"),
    raw_cb(414, "IOMFB_AP::sr_set_property_int", cb_sr_set_property_int),
    const_cb_true(415, "IOMFB_AP::sr_set_property_bool"),
    raw_cb(451, "IOMFB_AP::allocate_buffer", cb_allocate_buffer),
    raw_cb(452, "IOMFB_AP::map_physical", cb_map_physical),
    raw_cb(454, "IOMFB_AP::release_mem_desc", cb_release_mem_desc),
    const_cb_true(552, "IOMFB_AP::set_property_dict_0"),
    const_cb_true(561, "IOMFB_AP::set_property_dict"),
    const_cb_true(563, "IOMFB_AP::set_property_int"),
    const_cb_true(565, "IOMFB_AP::set_property_bool"),
    const_cb_true(567, "IOMFB_AP::set_property_str"),
    const_cb_zero(574, "IOMFB_AP::power_up_dart"),
    raw_cb(576, "IOMFB_AP::hotplug", cb_hotplug_legacy),
    const_cb_nop(577, "IOMFB_AP::powerstate_notify"),
    const_cb_true(582, "IOMFB_AP::create_default_fb_surface"),
    const_cb_nop(584, "IOMFB_AP::clear_default_surface"),
    const_cb_nop(588, "IOMFB_AP::resize_default_fb_surface_gated"),
    raw_cb(589, "IOMFB_AP::swap_complete", cb_swap_complete),
    raw_cb(591, "IOMFB_AP::swap_complete_intent_gated", cb_swap_complete_intent),
    raw_cb(592, "IOMFB_AP::abort_swap_ap_gated", cb_abort_swap_ap_gated),
    raw_cb(593, "IOMFB_AP::enable_backlight_message_ap_gated", cb_enable_backlight_msg),
    const_cb_nop(594, "IOMFB_AP::setSystemConsoleMode"),
    const_cb_false(596, "IOMFB_AP::isDFBAllocated"),
    const_cb_false(597, "IOMFB_AP::preserveContents"),
    const_cb_nop(598, "IOMFB_AP::find_swap_function_gated"),
];

static CB_V14_7: &[CallbackEntry<IomfbEngine>] = &[
    const_cb_true(0, "IOMFB_AP::did_boot_signal"),
    const_cb_true(1, "IOMFB_AP::did_power_on_signal"),
    const_cb_nop(2, "IOMFB_AP::will_power_off_signal"),
    raw_cb(3, "IOMFB_AP::rt_bandwidth", cb_rt_bandwidth_legacy),
    const_cb_nop(6, "IOMFB_AP::set_frame_sync_props"),
    raw_cb(100, "IOMFB_AP::match_pmu_service", cb_match_pmu_service),
    const_cb_zero(101, "IOMFB_AP::get_display_default_stride"),
    const_cb_nop(102, "IOMFB_AP::set_number_property"),
    const_cb_nop(103, "IOMFB_AP::trigger_user_cal_loader"),
    const_cb_nop(104, "IOMFB_AP::set_boolean_property"),
    const_cb_nop(107, "IOMFB_AP::remove_property"),
    const_cb_true(108, "IOMFB_AP::create_provider_service"),
    const_cb_true(109, "IOMFB_AP::create_product_service"),
    const_cb_true(110, "IOMFB_AP::create_pmu_service"),
    const_cb_true(111, "IOMFB_AP::create_iomfb_service"),
    raw_cb(112, "IOMFB_AP::create_backlight_service", cb_create_backlight_service),
    const_cb_true(113, "IOMFB_AP::create_nvram_service"),
    raw_cb(121, "IOMFB_AP::boot_1", cb_boot_1),
    const_cb_false(122, "IOMFB_AP::is_dark_boot"),
    const_cb_false(123, "IOMFB_AP::is_waking_from_hibernate"),
    raw_cb(125, "IOMFB_AP::read_edt_data", cb_read_edt_data_legacy),
    raw_cb(127, "IOMFB_AP::prop_start", cb_prop_start),
    raw_cb(128, "IOMFB_AP::prop_chunk", cb_prop_chunk),
    raw_cb(129, "IOMFB_AP::prop_end", cb_prop_end),
    raw_cb(201, "IOMFB_AP::map_piodma", cb_map_piodma),
    raw_cb(202, "IOMFB_AP::unmap_piodma", cb_unmap_piodma_legacy),
    raw_cb(206, "IOMFB_AP::match_pmu_service_2", cb_match_pmu_service_2),
    raw_cb(207, "IOMFB_AP::match_backlight_service", cb_match_backlight_service),
    const_cb_nop(208, "IOMFB_AP::update_backlight_factor_prop"),
    raw_cb(209, "IOMFB_AP::get_time", cb_get_time),
    raw_cb(300, "IOMFB_AP::pr_publish", cb_pr_publish),
    raw_cb(401, "IOMFB_AP::get_uint_prop", cb_get_uint_prop),
    const_cb_nop(404, "IOMFB_AP::sr_set_uint_prop"),
    const_cb_nop(406, "IOMFB_AP::set_fx_prop"),
    raw_cb(408, "IOMFB_AP::get_frequency", cb_get_frequency),
    raw_cb(411, "IOMFB_AP::map_reg", cb_map_reg),
    const_cb_true(413, "IOMFB_AP::sr_set_property_dict"),
    raw_cb(414, "IOMFB_AP::sr_set_property_int", cb_sr_set_property_int),
    const_cb_true(415, "IOMFB_AP::sr_set_property_bool"),
    raw_cb(451, "IOMFB_AP::allocate_buffer", cb_allocate_buffer),
    raw_cb(452, "IOMFB_AP::map_physical", cb_map_physical),
    raw_cb(454, "IOMFB_AP::release_mem_desc", cb_release_mem_desc),
    const_cb_true(552, "IOMFB_AP::set_property_dict_0"),
    const_cb_true(561, "IOMFB_AP::set_property_dict"),
    const_cb_true(563, "IOMFB_AP::set_property_int"),
    const_cb_true(565, "IOMFB_AP::set_property_bool"),
    const_cb_true(567, "IOMFB_AP::set_property_str"),
    const_cb_zero(574, "IOMFB_AP::power_up_dart"),
    raw_cb(576, "IOMFB_AP::hotplug", cb_hotplug_legacy),
    const_cb_nop(577, "IOMFB_AP::powerstate_notify"),
    const_cb_true(582, "IOMFB_AP::create_default_fb_surface"),
    const_cb_nop(584, "IOMFB_AP::clear_default_surface"),
    const_cb_nop(588, "IOMFB_AP::resize_default_fb_surface_gated"),
    raw_cb(589, "IOMFB_AP::swap_complete", cb_swap_complete),
    raw_cb(591, "IOMFB_AP::swap_complete_intent_gated", cb_swap_complete_intent),
    raw_cb(592, "IOMFB_AP::abort_swap_ap_gated", cb_abort_swap_ap_gated),
    raw_cb(593, "IOMFB_AP::enable_backlight_message_ap_gated", cb_enable_backlight_msg),
    const_cb_nop(594, "IOMFB_AP::setSystemConsoleMode"),
    const_cb_false(596, "IOMFB_AP::isDFBAllocated"),
    const_cb_false(597, "IOMFB_AP::preserveContents"),
    const_cb_nop(598, "IOMFB_AP::find_swap_function_gated"),
];

static CB_M4_V26_6: &[CallbackEntry<IomfbEngine>] = &[
    const_cb_true(0, "IOMFB_AP::did_boot_signal"),
    const_cb_true(1, "IOMFB_AP::did_power_on_signal"),
    const_cb_nop(2, "IOMFB_AP::will_power_off_signal"),
    raw_cb(3, "IOMFB_AP::rt_bandwidth", cb_rt_bandwidth_legacy),
    raw_cb(6, "IOMFB_AP::set_frame_sync_props", cb_set_frame_sync_v26),
    raw_cb(100, "IOMFB_AP::match_pmu_service", cb_match_pmu_service),
    const_cb_zero(101, "IOMFB_AP::get_display_default_stride"),
    const_cb_nop(102, "IOMFB_AP::set_number_property"),
    const_cb_nop(104, "IOMFB_AP::set_boolean_property"),
    const_cb_nop(107, "IOMFB_AP::remove_property"),
    const_cb_true(108, "IOMFB_AP::create_provider_service"),
    const_cb_true(109, "IOMFB_AP::create_product_service"),
    const_cb_true(110, "IOMFB_AP::create_pmu_service"),
    const_cb_true(111, "IOMFB_AP::create_iomfb_service"),
    raw_cb(112, "IOMFB_AP::create_backlight_service", cb_create_backlight_service),
    const_cb_true(113, "IOMFB_AP::create_nvram_service"),
    raw_cb(114, "IOMFB_AP::passthrough_stats_dict", cb_passthrough_dict_v26),
    raw_cb(115, "IOMFB_AP::get_tiling_state", cb_get_tiling_state),
    raw_cb(121, "IOMFB_AP::boot_1", cb_boot_1),
    const_cb_false(122, "IOMFB_AP::is_dark_boot"),
    const_cb_false(123, "IOMFB_AP::is_waking_from_hibernate"),
    raw_cb(125, "IOMFB_AP::read_edt_data", cb_read_edt_data_v26),
    raw_cb(127, "IOMFB_AP::prop_start", cb_prop_start),
    raw_cb(128, "IOMFB_AP::prop_chunk", cb_prop_chunk),
    raw_cb(129, "IOMFB_AP::prop_end", cb_prop_end),
    const_cb_zero(134, "IOMFB_AP::unk_134"),
    raw_cb(201, "IOMFB_AP::map_piodma", cb_map_piodma),
    raw_cb(202, "IOMFB_AP::unmap_piodma", cb_unmap_piodma_v26),
    raw_cb(206, "IOMFB_AP::match_pmu_service_2", cb_match_pmu_service_2),
    raw_cb(207, "IOMFB_AP::match_backlight_service", cb_match_backlight_service),
    const_cb_nop(208, "IOMFB_AP::update_backlight_factor_prop"),
    raw_cb(209, "IOMFB_AP::get_time", cb_get_time),
    raw_cb(300, "IOMFB_AP::pr_publish", cb_pr_publish),
    const_cb_nop(400, "IOMFB_AP::unk_400"),
    raw_cb(401, "IOMFB_AP::get_uint_prop", cb_get_uint_prop),
    const_cb_nop(406, "IOMFB_AP::set_fx_prop"),
    raw_cb(408, "IOMFB_AP::get_frequency", cb_get_frequency),
    raw_cb(411, "IOMFB_AP::map_reg", cb_map_reg),
    const_cb_true(413, "IOMFB_AP::sr_set_property_dict"),
    raw_cb(414, "IOMFB_AP::sr_set_property_int", cb_sr_set_property_int),
    const_cb_true(415, "IOMFB_AP::sr_set_property_bool"),
    raw_cb(451, "IOMFB_AP::allocate_buffer", cb_allocate_buffer),
    raw_cb(454, "IOMFB_AP::release_mem_desc", cb_release_mem_desc),
    const_cb_true(552, "IOMFB_AP::set_property_dict_0"),
    raw_cb(561, "IOMFB_AP::set_property_dict", cb_set_property_dict_m4),
    const_cb_true(563, "IOMFB_AP::set_property_int"),
    const_cb_true(565, "IOMFB_AP::set_property_bool"),
    const_cb_true(567, "IOMFB_AP::set_property_str"),
    const_cb_zero(572, "IOMFB_AP::start_stop_event"),
    raw_cb(575, "IOMFB_AP::hotplug", cb_hotplug_v26),
    const_cb_nop(576, "IOMFB_AP::powerstate_notify"),
    const_cb_nop(581, "IOMFB_AP::unk_581"),
    const_cb_true(582, "IOMFB_AP::create_default_fb_surface"),
    raw_cb(590, "IOMFB_AP::swap_complete", cb_swap_complete),
    raw_cb(592, "IOMFB_AP::swap_complete_intent_gated", cb_swap_complete_intent),
    const_cb_nop(594, "IOMFB_AP::display_reenable_notify"),
    const_cb_nop(595, "IOMFB_AP::unk_595"),
    const_cb_nop(598, "IOMFB_AP::unk_598"),
    const_cb_nop(599, "IOMFB_AP::unk_599"),
];

static CB_A18_PRO_V26_6: &[CallbackEntry<IomfbEngine>] = &[
    raw_cb(0, "IOMFB_AP::native_boot_capability", cb_native_boot_capability_t8140),
    const_cb_true(1, "IOMFB_AP::did_power_on_signal"),
    const_cb_nop(2, "IOMFB_AP::will_power_off_signal"),
    raw_cb(3, "IOMFB_AP::rt_bandwidth_t8140", cb_rt_bandwidth_t8140),
    raw_cb(6, "IOMFB_AP::set_frame_sync_props", cb_set_frame_sync_v26),
    raw_cb(100, "IOMFB_AP::match_pmu_service", cb_match_pmu_service),
    const_cb_zero(101, "IOMFB_AP::get_display_default_stride"),
    const_cb_nop(102, "IOMFB_AP::set_number_property"),
    const_cb_nop(104, "IOMFB_AP::set_boolean_property"),
    const_cb_nop(107, "IOMFB_AP::remove_property"),
    const_cb_true(108, "IOMFB_AP::create_provider_service"),
    const_cb_true(109, "IOMFB_AP::create_product_service"),
    const_cb_true(110, "IOMFB_AP::create_pmu_service"),
    const_cb_true(111, "IOMFB_AP::create_iomfb_service"),
    raw_cb(112, "IOMFB_AP::create_backlight_service", cb_create_backlight_service),
    const_cb_true(113, "IOMFB_AP::create_nvram_service"),
    raw_cb(114, "IOMFB_AP::passthrough_stats_dict", cb_passthrough_dict_v26),
    raw_cb(115, "IOMFB_AP::get_tiling_state", cb_get_tiling_state),
    raw_cb(121, "IOMFB_AP::boot_1", cb_boot_1),
    const_cb_false(122, "IOMFB_AP::is_dark_boot"),
    const_cb_false(123, "IOMFB_AP::is_waking_from_hibernate"),
    raw_cb(125, "IOMFB_AP::read_edt_data", cb_read_edt_data_v26),
    raw_cb(127, "IOMFB_AP::prop_start", cb_prop_start),
    raw_cb(128, "IOMFB_AP::prop_chunk", cb_prop_chunk),
    raw_cb(129, "IOMFB_AP::prop_end", cb_prop_end),
    const_cb_zero(134, "IOMFB_AP::unk_134"),
    raw_cb(201, "IOMFB_AP::map_piodma", cb_map_piodma),
    raw_cb(206, "IOMFB_AP::match_pmu_service_2", cb_match_pmu_service_2),
    raw_cb(207, "IOMFB_AP::match_backlight_service", cb_match_backlight_service),
    const_cb_nop(208, "IOMFB_AP::update_backlight_factor_prop"),
    raw_cb(209, "IOMFB_AP::get_time", cb_get_time),
    raw_cb(300, "IOMFB_AP::pr_publish", cb_pr_publish),
    raw_cb(400, "IOMFB_AP::get_provider_property_from_dt", cb_provider_property_t8140),
    raw_cb(401, "IOMFB_AP::get_uint_prop", cb_get_uint_prop),
    const_cb_nop(406, "IOMFB_AP::set_fx_prop"),
    raw_cb(408, "IOMFB_AP::get_frequency", cb_get_frequency),
    raw_cb(411, "IOMFB_AP::map_reg", cb_map_reg),
    const_cb_true(413, "IOMFB_AP::sr_set_property_dict"),
    raw_cb(414, "IOMFB_AP::sr_set_property_int", cb_sr_set_property_int),
    const_cb_true(415, "IOMFB_AP::sr_set_property_bool"),
    raw_cb(451, "IOMFB_AP::allocate_buffer", cb_allocate_buffer),
    const_cb_true(552, "IOMFB_AP::set_property_dict_0"),
    const_cb_true(561, "IOMFB_AP::set_property_dict"),
    const_cb_true(563, "IOMFB_AP::set_property_int"),
    const_cb_true(565, "IOMFB_AP::set_property_bool"),
    const_cb_true(567, "IOMFB_AP::set_property_str"),
    raw_cb(572, "IOMFB_AP::power_up_scanout_dart_clock", cb_scanout_clock_t8140),
    raw_cb(574, "IOMFB_AP::power_up_dart_t8140", cb_power_up_dart_u64),
    raw_cb(575, "IOMFB_AP::hotplug_t8140", cb_hotplug_t8140),
    const_cb_nop(576, "IOMFB_AP::powerstate_notify"),
    const_cb_nop(581, "IOMFB_AP::unk_581"),
    raw_cb(582, "IOMFB_AP::create_default_fb_t8140", cb_create_default_fb_t8140),
    raw_cb(590, "IOMFB_AP::swap_complete", cb_swap_complete),
    raw_cb(592, "IOMFB_AP::swap_complete_intent_gated", cb_swap_complete_intent),
    const_cb_nop(594, "IOMFB_AP::display_reenable_notify"),
    const_cb_nop(595, "IOMFB_AP::unk_595"),
    const_cb_nop(598, "IOMFB_AP::unk_598"),
    const_cb_nop(599, "IOMFB_AP::unk_599"),
];

static CB_M5_V27_3: &[CallbackEntry<IomfbEngine>] = &[
    const_cb_true(0, "IOMFB_AP::did_boot_signal"),
    const_cb_true(1, "IOMFB_AP::did_power_on_signal"),
    const_cb_nop(2, "IOMFB_AP::will_power_off_signal"),
    raw_cb(3, "IOMFB_AP::rt_bandwidth_t8142", cb_rt_bandwidth_m5),
    const_cb_nop(4, "IOMFB_AP::mcc_replay_report"),
    const_cb_nop(5, "IOMFB_AP::mcc_bics_report"),
    raw_cb(6, "IOMFB_AP::set_frame_sync_props", cb_set_frame_sync_v26),
    raw_cb(7, "IOMFB_AP::request_disp_clock", cb_request_disp_clock),
    const_cb_nop(8, "IOMFB_AP::power_trace_enable"),
    raw_cb(100, "IOMFB_AP::match_pmu_service", cb_match_pmu_service),
    const_cb_zero(101, "IOMFB_AP::get_display_default_stride"),
    const_cb_nop(102, "IOMFB_AP::set_number_property"),
    const_cb_nop(104, "IOMFB_AP::set_boolean_property"),
    const_cb_nop(106, "IOMFB_AP::remove_property"),
    const_cb_true(107, "IOMFB_AP::create_provider_service"),
    const_cb_true(108, "IOMFB_AP::create_product_service"),
    const_cb_false(109, "IOMFB_AP::create_pmu_service"),
    const_cb_true(110, "IOMFB_AP::create_iomfb_service"),
    raw_cb(111, "IOMFB_AP::create_backlight_service", cb_create_backlight_service),
    const_cb_false(112, "IOMFB_AP::create_nvram_service"),
    raw_cb(113, "IOMFB_AP::passthrough_stats_dict", cb_passthrough_dict_v26),
    raw_cb(114, "IOMFB_AP::get_tiling_state", cb_get_tiling_state),
    const_cb_nop(116, "IOMFB_AP::unk_116"),
    raw_cb(120, "IOMFB_AP::boot_1", cb_boot_1),
    const_cb_false(121, "IOMFB_AP::is_dark_boot"),
    const_cb_false(122, "IOMFB_AP::is_waking_from_hibernate"),
    raw_cb(124, "IOMFB_AP::read_edt_data", cb_read_edt_data_v26),
    raw_cb(126, "IOMFB_AP::prop_start", cb_prop_start),
    raw_cb(127, "IOMFB_AP::prop_chunk", cb_prop_chunk),
    raw_cb(128, "IOMFB_AP::prop_end", cb_prop_end),
    const_cb_nop(130, "IOMFB_AP::unk_130"),
    const_cb_zero(133, "IOMFB_AP::unk_133"),
    raw_cb(201, "IOMFB_AP::map_piodma", cb_map_piodma),
    raw_cb(202, "IOMFB_AP::unmap_piodma", cb_unmap_piodma_v26),
    const_cb_true(204, "IOMFB_AP::unk_204"),
    raw_cb(206, "IOMFB_AP::match_pmu_service_2", cb_match_pmu_service_2),
    raw_cb(207, "IOMFB_AP::match_backlight_service", cb_match_backlight_service),
    const_cb_nop(208, "IOMFB_AP::update_backlight_factor_prop"),
    raw_cb(209, "IOMFB_AP::get_time", cb_get_time),
    raw_cb(300, "IOMFB_AP::pr_publish", cb_pr_publish),
    const_cb_nop(400, "IOMFB_AP::unk_400"),
    raw_cb(401, "IOMFB_AP::get_uint_prop", cb_get_uint_prop),
    const_cb_nop(405, "IOMFB_AP::unk_405"),
    const_cb_nop(406, "IOMFB_AP::set_fx_prop"),
    raw_cb(408, "IOMFB_AP::get_frequency", cb_get_frequency),
    const_cb_true(413, "IOMFB_AP::sr_set_property_dict"),
    raw_cb(414, "IOMFB_AP::sr_set_property_int", cb_sr_set_property_int),
    const_cb_true(415, "IOMFB_AP::sr_set_property_bool"),
    raw_cb(451, "IOMFB_AP::allocate_buffer", cb_allocate_buffer),
    raw_cb(454, "IOMFB_AP::release_mem_desc", cb_release_mem_desc),
    const_cb_true(552, "IOMFB_AP::set_property_dict_0"),
    raw_cb(561, "IOMFB_AP::set_property_dict", cb_set_property_dict_m4),
    const_cb_true(563, "IOMFB_AP::set_property_int"),
    const_cb_true(565, "IOMFB_AP::set_property_bool"),
    const_cb_true(567, "IOMFB_AP::set_property_str"),
    const_cb_true(569, "IOMFB_AP::remove_property"),
    const_cb_zero(572, "IOMFB_AP::start_stop_event"),
    raw_cb(574, "IOMFB_AP::power_up_dart_t8142", cb_power_up_dart_u64),
    raw_cb(575, "IOMFB_AP::hotplug", cb_hotplug_v26),
    const_cb_nop(576, "IOMFB_AP::power_path_notify"),
    const_cb_true(579, "IOMFB_AP::unk_579"),
    const_cb_nop(580, "IOMFB_AP::unk_580"),
    const_cb_nop(582, "IOMFB_AP::swap_associated_notify"),
    const_cb_true(586, "IOMFB_AP::unk_586"),
    raw_cb(594, "IOMFB_AP::swap_complete", cb_swap_complete),
    raw_cb(596, "IOMFB_AP::swap_complete_intent_gated", cb_swap_complete_intent),
    const_cb_nop(598, "IOMFB_AP::display_reenable_notify"),
    const_cb_nop(603, "IOMFB_AP::unk_603"),
];

pub const fn register_chip_callbacks(chip: ChipProfile) -> &'static [CallbackEntry<IomfbEngine>] {
    match chip {
        ChipProfile::M1V12_3 => CB_V12_3,
        ChipProfile::M1V13_5 => CB_V13_5,
        ChipProfile::M1V14_7 => CB_V14_7,
        ChipProfile::M4 | ChipProfile::M4Max => CB_M4_V26_6,
        ChipProfile::A18Pro => CB_A18_PRO_V26_6,
        ChipProfile::M5 => CB_M5_V27_3,
    }
}
