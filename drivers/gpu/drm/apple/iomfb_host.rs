// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Host-side Linux kernel operations invoked by the Rust IOMFB engine.
//!
//! All DRM/KMS struct inspection, DMA/IOMMU allocation, completion waits,
//! device-tree property reads, and ftrace tracepoints live behind this narrow
//! `extern "C"` boundary implemented in the thin C host shim (`iomfb.c`).

#![allow(missing_docs)]

use core::ffi::{c_char, c_int, c_void};

use crate::hw::wire_common::{DCP_SURFACE_BASE_SIZE, SWAP_SURFACES};

/// Snapshot of host-side DCP state queried by Rust protocol state machines.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct HostState {
    pub index: u32,
    pub connector_type: u32,
    pub notch_height: u32,
    pub nr_modes: u32,
    pub brightness_nits: i32,
    pub brightness_actual_nits: i32,
    pub brightness_dac: u32,
    pub brightness_max: u32,
    pub brightness_scale: i32,
    pub brightness_requested_bl_dev: i32,
    pub refresh_min: u64,
    pub refresh_max: u64,
    pub refresh_step: u64,
    pub last_fw_present_ticks: u64,
    pub has_panel: bool,
    pub has_mini_led: bool,
    pub is_t8132: bool,
    pub main_display: bool,
    pub valid_mode: bool,
    pub vrr_active: bool,
    pub during_modeset: bool,
    pub use_timestamps: bool,
    pub brightness_update: bool,
    pub brightness_initialized: bool,
    pub brightness_has_bl_dev: bool,
    pub retirement_retained_display: bool,
    pub retirement_logically_off: bool,
    pub crc_enabled: bool,
    pub disable_rt_bandwidth: bool,
    pub connector_connected: bool,
}

/// Bandwidth scratch/doorbell MMIO registers resolved from DT by host C code.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct HostBwInfo {
    pub disabled: bool,
    pub has_scratch: bool,
    pub has_doorbell: bool,
    pub scratch_addr: u64,
    pub doorbell_addr: u64,
    pub doorbell_bit: u32,
}

/// Per-plane state extracted from a DRM atomic commit by the C host shim.
#[derive(Copy, Clone)]
#[repr(C)]
pub struct FlushPlaneSnap {
    pub present: bool,
    pub visible: bool,
    pub modern: bool,
    pub surf_idx: u8,
    pub plane_id: u32,
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub dst_x: u32,
    pub dst_y: u32,
    pub dst_w: u32,
    pub dst_h: u32,
    pub iova: u64,
    pub raw_surface: [u8; DCP_SURFACE_BASE_SIZE],
}

/// Complete DRM atomic flush snapshot passed from C `dcp_flush` into Rust.
#[derive(Copy, Clone)]
#[repr(C)]
pub struct FlushSnapshot {
    pub planes: [FlushPlaneSnap; SWAP_SURFACES],
    pub color_mgmt_changed: bool,
    pub has_ctm: bool,
    pub ctm_matrix: [u64; 9],
    pub crtc_enable: bool,
    pub crtc_active: bool,
    pub planes_changed: bool,
    pub vrr_requested: bool,
}

/// Mode selection snapshot passed from C `dcp_crtc_atomic_modeset` into Rust.
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub struct ModesetSnap {
    pub color_mode_id: u32,
    pub timing_mode_id: u32,
    pub bootstrap_color_mode_id: u32,
    pub has_bootstrap: bool,
    pub mode_vrr: bool,
}


const _: () = assert!(core::mem::size_of::<HostState>() == 88);
const _: () = assert!(core::mem::size_of::<HostBwInfo>() == 32);
const _: () = assert!(core::mem::size_of::<FlushPlaneSnap>() == 560);
const _: () = assert!(core::mem::size_of::<FlushSnapshot>() == 2328);
const _: () = assert!(core::mem::size_of::<ModesetSnap>() == 16);

extern "C" {
    pub fn dcp_host_send_rtkit(dcp: *mut c_void, message: u64);
    pub fn dcp_host_dma_rmb();
    pub fn dcp_host_dma_wmb();

    pub fn dcp_host_get_state(dcp: *mut c_void, out: *mut HostState);
    pub fn dcp_host_get_bw_info(dcp: *mut c_void, out: *mut HostBwInfo);
    pub fn dcp_host_get_clk_rate(dcp: *mut c_void) -> u64;
    pub fn dcp_host_get_time_ms() -> u64;
    pub fn dcp_host_read_fw_time() -> u64;
    pub fn dcp_host_msleep(ms: u32);

    pub fn dcp_host_wait_new() -> *mut c_void;
    pub fn dcp_host_wait_get(cookie: *mut c_void);
    pub fn dcp_host_wait_put(cookie: *mut c_void);
    pub fn dcp_host_wait_complete(cookie: *mut c_void, err: c_int, val: u32);
    pub fn dcp_host_wait_timeout(cookie: *mut c_void, timeout_ms: u32, val_out: *mut u32) -> c_int;

    pub fn dcp_host_swap_ack_seq(dcp: *mut c_void) -> u64;
    pub fn dcp_host_swap_ack_publish(dcp: *mut c_void, swap_id: u32);
    pub fn dcp_host_swap_ack_wait(
        dcp: *mut c_void,
        prev_seq: u64,
        swap_id: u32,
        timeout_ms: u32,
    ) -> bool;

    pub fn dcp_host_alloc_buffer(
        dcp: *mut c_void,
        size: u64,
        dva_out: *mut u64,
        dva_size_out: *mut u64,
        id_out: *mut u32,
    );
    pub fn dcp_host_release_mem_desc(dcp: *mut c_void, id: u32) -> u8;
    pub fn dcp_host_map_piodma(dcp: *mut c_void, buf_id: u64, dva_out: *mut u64) -> u32;
    pub fn dcp_host_unmap_piodma(dcp: *mut c_void, buf_id: u64, dva: u64);
    pub fn dcp_host_map_physical(
        dcp: *mut c_void,
        paddr: u64,
        size: u64,
        dva_out: *mut u64,
        dva_size_out: *mut u64,
        id_out: *mut u32,
    );
    pub fn dcp_host_map_reg(
        dcp: *mut c_void,
        index: u32,
        direct_pa: bool,
        need_dva: bool,
        dva_out: *mut u64,
        addr_out: *mut u64,
        len_out: *mut u64,
    ) -> u32;

    pub fn dcp_host_read_provider_prop(
        dcp: *mut c_void,
        key: *const c_char,
        out_buf: *mut u8,
        cap: u32,
    ) -> u32;

    pub fn dcp_host_prop_start(dcp: *mut c_void, len: u32) -> u8;
    pub fn dcp_host_prop_chunk(dcp: *mut c_void, data: *const u8, offset: u32, len: u32) -> u8;
    pub fn dcp_host_prop_end(dcp: *mut c_void, key: *const c_char) -> u8;

    pub fn dcp_host_get_panel_dims(dcp: *mut c_void, w_out: *mut u32, h_out: *mut u32) -> bool;
    pub fn dcp_host_primary_plane_id(dcp: *mut c_void) -> u32;

    pub fn dcp_host_set_refresh_intervals(dcp: *mut c_void, min_iv: u64, max_iv: u64, step: u64);
    pub fn dcp_host_set_brightness_scale(dcp: *mut c_void, scale: i32);
    pub fn dcp_host_publish_nits(dcp: *mut c_void, raw_prop: u32, schedule_register: bool, cap_max: bool);
    pub fn dcp_host_mark_brightness_update(dcp: *mut c_void, schedule_wq: bool);
    pub fn dcp_host_clear_brightness_update(dcp: *mut c_void, mark_initialized: bool);

    pub fn dcp_host_on_started(dcp: *mut c_void, main_display: bool, init_m5_brightness: bool, schedule_bl_v26: bool);
    pub fn dcp_host_on_hotplug(dcp: *mut c_void, connected: u64);
    pub fn dcp_host_on_swap_complete(
        dcp: *mut c_void,
        swap_id: u32,
        is_v26_6: bool,
        opaque0: u8,
        opaque_ts: u64,
        timestamps: *const u64,
        check_neo_blank: bool,
    );
    pub fn dcp_host_on_swap_submitted(dcp: *mut c_void, ret_status: u32, is_clear: bool);
    pub fn dcp_host_schedule_vblank(dcp: *mut c_void);
    pub fn dcp_host_crtc_vblank(dcp: *mut c_void);
    pub fn dcp_host_set_crashed(dcp: *mut c_void);
    pub fn dcp_host_set_mode_flags(
        dcp: *mut c_void,
        during_modeset: i32,
        valid_mode: i32,
        vrr_active: i32,
        clear_present_ticks: bool,
        use_timestamps: i32,
    );
    pub fn dcp_host_set_modeset_blank(dcp: *mut c_void, swap_id: u32, valid: bool);

    pub fn dcp_host_trace_push(
        dcp: *mut c_void,
        tag: *const c_char,
        name: *const c_char,
        ctx: u32,
        offset: u16,
        depth: u8,
    );
    pub fn dcp_host_trace_cb(dcp: *mut c_void, tag: c_int, name: *const c_char);
    pub fn dcp_host_trace_swap_submit(dcp: *mut c_void, swap_id: u32);
    pub fn dcp_host_trace_swap_intent(dcp: *mut c_void, swap_id: u32, w: u32, h: u32);
    pub fn dcp_host_trace_abort_swap(dcp: *mut c_void, swap_id: u32);
    pub fn dcp_host_log_rpc_err(dcp: *mut c_void, kind: u32, ctx: u32, tag: i32, a: u32, b: u32);
}
