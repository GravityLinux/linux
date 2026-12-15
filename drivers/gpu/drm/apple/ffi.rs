// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Thin C FFI bridge exposing the Rust DCP core, per-chip `hw/` backends,
//! `common/` helpers, and shared `kernel::soc::apple` transports to the
//! Linux DRM/Backlight/ALSA/Type-C C subsystem wrappers.

#![allow(missing_docs)]

use core::ffi::{c_char, c_int, c_void};
use core::slice;

use kernel::soc::apple::afk::{CompactFragmentState, FragmentProgress, RingLayout};
use kernel::soc::apple::second_host::{ProtectedMessage, QueuePublishKind};

use crate::common::dptx::parse_neo_drive_request;
use crate::common::mem::{MemTable, PhysRange};
use crate::common::modes::{dac_from_nits, fixed_presentation_deadline, nits_to_binary64};
use crate::common::parser::parse_refresh_intervals;
use crate::hw::a18_pro::{
    self, handle_scanout_clock, validate_provider_property_req,
    wire::ProviderPropertyReq,
};
use crate::hw::m4::{handle_passthrough_dict, handle_set_frame_sync_props};
use crate::hw::wire_common::{
    DictPassthroughReqV26, SetFrameSyncPropsReqV26,
};
use crate::hw::ChipProfile;
use crate::iface::{AudioLinkModel, BacklightModel, RefreshIntervals};
use crate::iomfb_rpc::{validate_rx_packet, ContextId, SHMEM_SIZE};
use crate::wire::{ClientToken, WireRead, WireWrite};

/// C-compatible validated IOMFB RX packet bounds returned by
/// `dcp_rs_iomfb_validate_rx`.
#[repr(C)]
pub struct DcpRsValidatedPkt {
    pub cb_tag: i32,
    pub in_offset: u32,
    pub in_len: u32,
    pub out_offset: u32,
    pub out_len: u32,
    pub next_region_offset: u16,
}

/// C-compatible physical register range entry.
#[repr(C)]
pub struct DcpRsPhysRange {
    pub start: u64,
    pub end: u64,
}

/// C-compatible AV audio command table.
#[repr(C)]
pub struct DcpRsAudioCmds {
    pub open: u32,
    pub close: u32,
    pub prepare: u32,
    pub unprepare: u32,
    pub start_link: u32,
    pub stop_link: u32,
    pub get_elements: u32,
    pub get_product_attrs: u32,
}

/// C-compatible mirror of `struct afk_fragment_state`.
#[repr(C)]
pub struct DcpRsAfkFragState {
    pub total: u32,
    pub received: u32,
    pub intf_id: u16,
    pub next_seq: u8,
}

/// Helper to read a NUL-terminated C string safely with bounded length.
unsafe fn cstr_bytes<'a>(ptr: *const c_char, max_len: usize) -> Option<&'a [u8]> {
    if ptr.is_null() {
        return None;
    }
    // SAFETY: Caller guarantees `ptr` is valid up to NUL or `max_len`.
    let raw = unsafe { slice::from_raw_parts(ptr.cast::<u8>(), max_len) };
    let len = raw.iter().position(|&b| b == 0).unwrap_or(max_len);
    Some(&raw[..len])
}

/// Returns `true` if `compat` names a modern SoC with explicit firmware pinning
/// (M4/M4 Max `26.6.2`, A18 Pro `26.6.2`, M5 `27.3.0`).
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_is_soc_compat(compat: *const c_char) -> bool {
    let Some(compat) = (unsafe { cstr_bytes(compat, 64) }) else {
        return false;
    };
    matches!(
        compat,
        b"apple,t6050-dcp"
            | b"apple,t6050-dcpext"
            | b"apple,t8142-dcp"
            | b"apple,t8142-dcpext"
            | b"apple,t8140-dcp"
            | b"apple,t8140-dcpext"
            | b"apple,t8132-dcp"
            | b"apple,t8132-dcpext"
            | b"apple,t6041-dcp"
            | b"apple,t6041-dcpext"
    )
}

/// Maps DT compatible + firmware version strings to [`ChipProfile`] (0 = unknown).
/// M5 (`apple,t8142-dcp`) requires `"27.3.0"` (27.2 is dropped).
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_select_chip(
    compat: *const c_char,
    fw_ver: *const c_char,
    fw_compat: *const c_char,
) -> u32 {
    // SAFETY: Bounded read of DT property strings.
    let compat = match unsafe { cstr_bytes(compat, 64) } {
        Some(b) => b,
        None => return 0,
    };
    let fw_ver = unsafe { cstr_bytes(fw_ver, 32) }.unwrap_or(b"");
    let fw_compat = unsafe { cstr_bytes(fw_compat, 32) }.unwrap_or(b"");

    match compat {
        b"apple,t6050-dcp" | b"apple,t6050-dcpext" | b"apple,t8142-dcp" | b"apple,t8142-dcpext" => {
            // m1n1 encodes macOS 27.3 beta (V27_3B1) as `{27, 2, 98, 1}` ("27.2.98.1").
            if fw_ver == b"27.3.0" || fw_ver.starts_with(b"27.2.98.") {
                ChipProfile::M5 as u32
            } else {
                0
            }
        }
        b"apple,t8140-dcp" | b"apple,t8140-dcpext" => {
            if fw_ver == b"26.6.2" {
                ChipProfile::A18Pro as u32
            } else {
                0
            }
        }
        b"apple,t8132-dcp" | b"apple,t8132-dcpext" => {
            if fw_ver == b"26.6.2" {
                ChipProfile::M4 as u32
            } else {
                0
            }
        }
        b"apple,t6041-dcp" | b"apple,t6041-dcpext" => {
            if fw_ver == b"26.6.2" {
                ChipProfile::M4Max as u32
            } else {
                0
            }
        }
        _ => match fw_compat {
            b"12.3.0" => ChipProfile::M1V12_3 as u32,
            b"13.3.0" if fw_ver == b"13.5.0" => ChipProfile::M1V13_5 as u32,
            b"13.5.0" => ChipProfile::M1V13_5 as u32,
            b"14.7.0" if fw_ver == b"14.7.0" => ChipProfile::M1V14_7 as u32,
            _ => 0,
        },
    }
}

/// Returns the backlight model for `chip` (`0=LegacyDac, 1=Binary64Nits, 2=LinearNitsWithPlanes`).
#[no_mangle]
pub extern "C" fn dcp_rs_backlight_model(chip: u32) -> u32 {
    match ChipProfile::from_raw(chip).map(ChipProfile::backlight_model) {
        Some(BacklightModel::LegacyDac) | None => 0,
        Some(BacklightModel::Binary64Nits) => 1,
        Some(BacklightModel::LinearNitsWithPlanes) => 2,
    }
}

/// Computes legacy iDAC brightness value from nits.
#[no_mangle]
pub extern "C" fn dcp_rs_backlight_calc_dac(nits: c_int) -> u32 {
    dac_from_nits(nits)
}

/// Encodes integer nits to IEEE-754 binary64 bits without FP registers.
#[no_mangle]
pub extern "C" fn dcp_rs_nits_to_binary64(nits: u32) -> u64 {
    nits_to_binary64(nits)
}

/// Returns the ALSA link model (`0=Stateless, 1=RetainedPreDma`).
#[no_mangle]
pub extern "C" fn dcp_rs_audio_link_model(chip: u32) -> u32 {
    match ChipProfile::from_raw(chip).map(ChipProfile::audio_link_model) {
        Some(AudioLinkModel::RetainedPreDma) => 1,
        _ => 0,
    }
}

/// Populates the AV audio command table for `chip`; returns `false` if unsupported.
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_audio_cmds(chip: u32, out: *mut DcpRsAudioCmds) -> bool {
    let Some(cmds) = ChipProfile::from_raw(chip).and_then(ChipProfile::audio_cmds) else {
        return false;
    };
    if out.is_null() {
        return true;
    }
    // SAFETY: Caller passed a valid non-null output struct pointer.
    unsafe {
        *out = DcpRsAudioCmds {
            open: cmds.open,
            close: cmds.close,
            prepare: cmds.prepare,
            unprepare: cmds.unprepare,
            start_link: cmds.start_link,
            stop_link: cmds.stop_link,
            get_elements: cmds.get_elements,
            get_product_attrs: cmds.get_product_attrs,
        };
    }
    true
}

/// Returns whether `chip` supports 10-bit `L10R` pixel format.
#[no_mangle]
pub extern "C" fn dcp_rs_supports_l10r(chip: u32) -> bool {
    ChipProfile::from_raw(chip)
        .map(ChipProfile::supports_l10r)
        .unwrap_or(false)
}

/// Returns whether `chip` uses the 26.6+ protocol family.
#[no_mangle]
pub extern "C" fn dcp_rs_is_v26_6_plus(chip: u32) -> bool {
    ChipProfile::from_raw(chip)
        .map(ChipProfile::is_v26_6_plus)
        .unwrap_or(false)
}

/// Returns a deterministic opaque non-pointer client identity token for DCP.
#[no_mangle]
pub extern "C" fn dcp_rs_client_token(instance_index: u32) -> u64 {
    ClientToken::for_instance(instance_index).raw()
}

/// Returns whether `chip` must preserve output bytes before invoking `tag`.
#[no_mangle]
pub extern "C" fn dcp_rs_iomfb_preserves_out(chip: u32, tag: u16) -> bool {
    ChipProfile::from_raw(chip)
        .map(|c| c.rpc_quirks().preserves_output(tag))
        .unwrap_or(false)
}

/// Returns whether `chip` resolves ACK outputs from saved TX stack pointers.
#[no_mangle]
pub extern "C" fn dcp_rs_iomfb_ack_uses_saved_output(chip: u32) -> bool {
    ChipProfile::from_raw(chip)
        .map(|c| c.rpc_quirks().ack_uses_saved_output_ptr)
        .unwrap_or(false)
}

/// Zero-trust IOMFB RX packet validator: checks region bounds, header lengths,
/// and alignment inside `SHMEM_SIZE` before any callback or ACK dereferences shmem.
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_validate_rx(
    shmem: *const c_void,
    ctx_raw: u32,
    offset: u16,
    length: u32,
    out: *mut DcpRsValidatedPkt,
) -> c_int {
    if shmem.is_null() || out.is_null() {
        return -22; // -EINVAL
    }
    let Some(ctx) = ContextId::from_raw(ctx_raw as u8) else {
        return -71; // -EPROTO
    };
    // SAFETY: `shmem` points to the 1 MiB IOMFB coherent shared memory buffer.
    let buf = unsafe { slice::from_raw_parts(shmem.cast::<u8>(), SHMEM_SIZE) };
    match validate_rx_packet(buf, ctx, offset, length) {
        Ok(pkt) => {
            // SAFETY: `out` is a valid non-null output pointer.
            unsafe {
                *out = DcpRsValidatedPkt {
                    cb_tag: pkt.cb_tag.map(|t| t as i32).unwrap_or(-1),
                    in_offset: pkt.in_offset as u32,
                    in_len: pkt.in_len as u32,
                    out_offset: pkt.out_offset as u32,
                    out_len: pkt.out_len as u32,
                    next_region_offset: pkt.next_region_offset,
                };
            }
            0
        }
        Err(e) => e.to_errno(),
    }
}

/// Zero-trust compact OSObject dictionary parser for `IOMFBDisplayRefresh`.
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_parse_refresh_intervals(
    data: *const u8,
    len: usize,
    min_out: *mut u64,
    max_out: *mut u64,
    step_out: *mut u64,
) -> bool {
    if data.is_null() || min_out.is_null() || max_out.is_null() || step_out.is_null() {
        return false;
    }
    // SAFETY: Caller passes a valid readable byte slice of length `len`.
    let bytes = unsafe { slice::from_raw_parts(data, len) };
    match parse_refresh_intervals(bytes) {
        Some(iv) => {
            // SAFETY: Output pointers verified non-null above.
            unsafe {
                *min_out = iv.minimum;
                *max_out = iv.maximum;
                *step_out = iv.step;
            }
            true
        }
        None => false,
    }
}

/// Computes fixed-rate presentation deadline when VRR is active but not requested.
#[no_mangle]
pub extern "C" fn dcp_rs_fixed_presentation_deadline(
    minimum: u64,
    maximum: u64,
    step: u64,
    last_ts: u64,
    ready: u64,
) -> u64 {
    let iv = RefreshIntervals {
        minimum,
        maximum,
        step,
    };
    fixed_presentation_deadline(iv, last_ts, ready)
}

/// Overflow-safe display-register physical-range validator (`D452` `map_physical`).
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_validate_phys_range(
    regs: *const DcpRsPhysRange,
    nr_regs: usize,
    paddr: u64,
    raw_size: u64,
    aligned_out: *mut u64,
) -> c_int {
    if regs.is_null() || aligned_out.is_null() {
        return -22;
    }
    let mut table = MemTable::new();
    // SAFETY: Caller provides `nr_regs` valid entries.
    let slice = unsafe { slice::from_raw_parts(regs, nr_regs) };
    for r in slice {
        if table
            .push_disp_reg(PhysRange {
                start: r.start,
                end: r.end,
            })
            .is_err()
        {
            break;
        }
    }
    match table.validate_physical_mapping(paddr, raw_size) {
        Ok(aligned) => {
            // SAFETY: Non-null verified above.
            unsafe { *aligned_out = aligned };
            0
        }
        Err(e) => e.to_errno(),
    }
}

/// Zero-trust 26.6 `D006` `set_frame_sync_props` copy-once handler.
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_handle_set_frame_sync_v26(
    in_buf: *const c_void,
    in_len: usize,
    out_buf: *mut c_void,
    out_len: usize,
) -> c_int {
    if in_buf.is_null() || out_buf.is_null() {
        return -22;
    }
    // SAFETY: Caller passes valid shmem slices of lengths `in_len` and `out_len`.
    let raw_in = unsafe { slice::from_raw_parts(in_buf.cast::<u8>(), in_len) };
    let raw_out = unsafe { slice::from_raw_parts_mut(out_buf.cast::<u8>(), out_len) };
    let req = match SetFrameSyncPropsReqV26::read_from_slice(raw_in) {
        Ok(r) => r,
        Err(e) => return e.to_errno(),
    };
    let resp = handle_set_frame_sync_props(req);
    match resp.write_to_slice(raw_out) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

/// Zero-trust 26.6 `D114` 4 KiB dictionary passthrough copy-once handler.
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_handle_passthrough_dict_v26(
    in_buf: *const c_void,
    in_len: usize,
    out_buf: *mut c_void,
    out_len: usize,
) -> c_int {
    if in_buf.is_null() || out_buf.is_null() {
        return -22;
    }
    // SAFETY: Caller passes valid shmem slices of lengths `in_len` and `out_len`.
    let raw_in = unsafe { slice::from_raw_parts(in_buf.cast::<u8>(), in_len) };
    let raw_out = unsafe { slice::from_raw_parts_mut(out_buf.cast::<u8>(), out_len) };
    let req = match DictPassthroughReqV26::read_from_slice(raw_in) {
        Ok(r) => r,
        Err(e) => return e.to_errno(),
    };
    let resp = handle_passthrough_dict(req);
    match resp.write_to_slice(raw_out) {
        Ok(()) => 0,
        Err(e) => e.to_errno(),
    }
}

/// Zero-trust Neo `D400` provider-property request validator.
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_validate_neo_provider_prop(
    in_buf: *const c_void,
    in_len: usize,
    cap_out: *mut u32,
) -> bool {
    if in_buf.is_null() || cap_out.is_null() {
        return false;
    }
    // SAFETY: Caller provides valid input buffer of `in_len` bytes.
    let raw_in = unsafe { slice::from_raw_parts(in_buf.cast::<u8>(), in_len) };
    let Ok(req) = ProviderPropertyReq::read_from_slice(raw_in) else {
        return false;
    };
    match validate_provider_property_req(&req) {
        Some((_key, cap)) => {
            // SAFETY: `cap_out` is non-null.
            unsafe { *cap_out = cap as u32 };
            true
        }
        None => false,
    }
}

/// Validates Neo `D572` scanout clock enable value (`enable <= 1`).
#[no_mangle]
pub extern "C" fn dcp_rs_neo_scanout_clock(enable: u8) -> c_int {
    handle_scanout_clock(enable)
}

/// Zero-trust Neo DPTX group-1 drive-settings request parser.
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_parse_neo_drive(
    idx: u32,
    data: *const c_void,
    data_len: usize,
    lanes_out: *mut u32,
    entries_out: *mut u32,
) -> c_int {
    if data.is_null() || lanes_out.is_null() || entries_out.is_null() {
        return -22;
    }
    // SAFETY: Caller passes valid buffer of `data_len` bytes and 12 u32 entries.
    let raw = unsafe { slice::from_raw_parts(data.cast::<u8>(), data_len) };
    match parse_neo_drive_request(idx, raw) {
        Ok(parsed) => {
            // SAFETY: Output pointers verified non-null; `entries_out` holds 4*3 u32s.
            unsafe {
                *lanes_out = parsed.lanes as u32;
                let dst = slice::from_raw_parts_mut(entries_out, 12);
                for lane in 0..4 {
                    dst[lane * 3] = parsed.entries[lane][0];
                    dst[lane * 3 + 1] = parsed.entries[lane][1];
                    dst[lane * 3 + 2] = parsed.entries[lane][2];
                }
            }
            0
        }
        Err(e) => e.to_errno(),
    }
}

/// Validates AFK ring-buffer geometry via shared `kernel::soc::apple::afk::RingLayout`.
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_afk_validate_ring(
    total_buf_size: usize,
    base: usize,
    region_size: usize,
    hdr_bufsz: u32,
    block_size_out: *mut usize,
) -> c_int {
    if block_size_out.is_null() {
        return -22;
    }
    match RingLayout::validate(total_buf_size, base, region_size, hdr_bufsz) {
        Ok(layout) => {
            // SAFETY: Non-null verified above.
            unsafe { *block_size_out = layout.block_size };
            0
        }
        Err(e) => e.to_errno(),
    }
}

/// Validates one compact EPIC fragment via shared `kernel::soc::apple::afk::CompactFragmentState`.
/// Returns `1` on completion, `0` while collecting, or negative errno on error.
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_afk_fragment_accept(
    state: *mut DcpRsAfkFragState,
    intf_id: u16,
    seq: u8,
    total: u32,
    size: u32,
) -> c_int {
    if state.is_null() {
        return -22;
    }
    // SAFETY: Caller passes valid mutable pointer to fragment state.
    let st = unsafe { &mut *state };
    let mut rust_state = CompactFragmentState::new();
    // Reconstruct active state if already collecting
    if st.received != 0 {
        // Feed synthetic prior state via direct helper below
        let prev_seq = st.next_seq.wrapping_sub(1);
        if rust_state.accept(st.intf_id, prev_seq, st.total, st.received).is_err() {
            return -71; // -EPROTO
        }
    }
    match rust_state.accept(intf_id, seq, total, size) {
        Ok(progress) => {
            st.total = rust_state.total();
            st.received = rust_state.received();
            st.intf_id = intf_id;
            st.next_seq = seq.wrapping_add(1);
            match progress {
                FragmentProgress::Complete => 1,
                FragmentProgress::Collecting => 0,
            }
        }
        Err(e) => e.to_errno(),
    }
}

/// Validates and encodes a protected-host Endpoint-48 queue address via shared
/// `kernel::soc::apple::second_host::ProtectedMessage`.
#[no_mangle]
pub unsafe extern "C" fn dcp_rs_second_host_encode_queue(
    is_rx: bool,
    dva: u64,
    vm_base: u64,
    word_out: *mut u64,
) -> c_int {
    if word_out.is_null() {
        return -22;
    }
    let kind = if is_rx {
        QueuePublishKind::Rx
    } else {
        QueuePublishKind::Tx
    };
    match ProtectedMessage::encode_queue_publish(kind, dva, vm_base) {
        Ok(word) => {
            // SAFETY: Non-null verified above.
            unsafe { *word_out = word };
            0
        }
        Err(e) => e.to_errno(),
    }
}

/// Exposes A18 Pro (`t8140`) DPTX release group (`8`) vs standard (`0`).
#[no_mangle]
pub extern "C" fn dcp_rs_dptx_release_group(chip: u32) -> u16 {
    if matches!(ChipProfile::from_raw(chip), Some(ChipProfile::A18Pro)) {
        a18_pro::A18_PRO_DPTX_RELEASE_GROUP
    } else {
        0
    }
}
