// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Apple A18 Pro / MacBook Neo (`t8140`) DCP backend.
//!
//! Pinned to macOS 26.6.2 firmware ABI:
//! - 4-surface `SwapSubmitReq` (`0xe9c` bytes; omits M4's `surf2[6]` array)
//! - Extended linear-nits brightness (`bl_limit_nits` @ `0x376`, `bl_scale` @ `0x37e`,
//!   `bl_scale_inverse` @ `0x3e6`); brightness swaps require active planes
//! - Compact 20-byte `D003` `rt_bandwidth`
//! - `D400` 76/3076-byte DT `apple,provider-properties` (`"VORP"` validated)
//! - `D572` scanout clock (`enable <= 1`), `D574` 8-byte zero, `D575` preserve-out
//! - `D582` real default framebuffer creation + `A472` `update_dfb`
//! - `A352` `NormalModeActive` property, `A476`/`A478` panel preflight, `A500` `panel_prepare_idle`
//! - `RpcQuirks::T8140` (ACK uses saved TX output pointer; `D575` output preserved)
//! - Protected-host Endpoint `0x30` via `kernel::soc::apple::second_host`
//! - External DPTX on `0x2c` (1 port, release group 8, HBR/HBR2 max, 32B+12B/lane drive settings)

#![allow(missing_docs)]

use core::mem::{offset_of, size_of};

use crate::common::modes::{nits_to_binary64, BINARY64_ONE};
use crate::hw::wire_common::*;
use crate::iface::{AudioLinkModel, BacklightModel};
use crate::iomfb_method;
use crate::iomfb_rpc::RpcQuirks;
use crate::wire::{Le32, Le64, WireRead, WireWrite};

/// Neo runtime property 112 (`NormalModeActive`) applied via `A352`.
pub const PROPERTY_NORMAL_MODE_ACTIVE: u32 = 112;

/// Protected-host display selectors carried over `second_host::PROTECTED_EP` (`0x30`).
pub const PROTECTED_DISPLAY_STATE_METHOD: u64 = 0xf570_8ca1_2609_e19c;
pub const PROTECTED_DISPLAY_RESTART_METHOD: u64 = 0xd08a_e938_7df1_f2dd;

/// Private untrusted wire layouts for A18 Pro (`t8140`) 26.6.2 firmware.
pub mod wire {
    use super::*;

    /// T8140 26.6 `struct dcp_swap_v26_6_t8140` (`0x588` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct SwapRecord {
        pub ts1: Le64,
        pub ts2: Le64,
        pub unk_10: Le64,
        pub unk_18: Le64,
        pub ts64_unk: Le64,
        pub unk_28: Le64,
        pub ts3: Le64,
        pub unk_38: Le64,
        pub flags1: Le64,
        pub flags2: Le64,
        pub unk_v14_7: [u8; 0x48],
        pub swap_id: Le32,
        pub surf_ids: [Le32; SWAP_SURFACES],
        pub src_rect: [RectWire; SWAP_SURFACES],
        pub surf_flags: [Le32; SWAP_SURFACES],
        pub surf_unk: [Le32; SWAP_SURFACES],
        pub dst_rect: [RectWire; SWAP_SURFACES],
        pub swap_enabled: Le32,
        pub swap_completed: Le32,
        pub bg_color: Le32,
        pub unk_110: [u8; 0x30],
        pub active_region_en: [Le32; SWAP_SURFACES],
        pub active_regions: [RectWire; SWAP_SURFACES],
        pub unk_190: [u8; 0x138],
        pub unk_2c8: Le32,
        pub unk_2cc: [u8; 0x40],
        pub bl_update: Le32,
        pub bl_flags: [u8; 6],
        pub bl_nits: Le64,
        pub unk_366: [u8; 0x10],
        pub bl_limit_nits: Le64,
        pub bl_scale: Le64,
        pub unk_386: [u8; 0xb],
        pub unk_391: [u8; 0x55],
        pub bl_scale_inverse: Le64,
        pub unk_3ee: [u8; 0xea],
        pub unk_14_7_2: [u8; 0x30],
        pub unk_26_6: [u8; 0x16],
        pub presents_surface: u8,
        pub unk_26_6_17: [u8; 0x51],
        pub has_completion: u8,
        pub unk_26_6_69: [u8; 0x17],
    }

    const _: () = assert!(size_of::<SwapRecord>() == 0x588);
    const _: () = assert!(offset_of!(SwapRecord, bl_update) == 0x354);
    const _: () = assert!(offset_of!(SwapRecord, bl_flags) == 0x358);
    const _: () = assert!(offset_of!(SwapRecord, bl_nits) == 0x35e);
    const _: () = assert!(offset_of!(SwapRecord, bl_limit_nits) == 0x376);
    const _: () = assert!(offset_of!(SwapRecord, bl_scale) == 0x37e);
    const _: () = assert!(offset_of!(SwapRecord, bl_scale_inverse) == 0x3e6);

    /// T8140 26.6 4-surface `struct dcp_swap_submit_req_v26_6_t8140` (`0xe9c` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct SwapSubmitReq {
        pub swap: SwapRecord,
        pub surf: [SurfaceModern; SWAP_SURFACES],
        pub surf_iova: [Le64; SWAP_SURFACES],
        pub unk_u64_a: [Le64; SWAP_SURFACES],
        pub unk_bool: u8,
        pub unk_double: Le64,
        pub unk_u64: Le64,
        pub unk_bool2: u8,
        pub clear: Le32,
        pub unk_u32_ptr: Le32,
        pub swap_null: u8,
        pub surf_null: [u8; SWAP_SURFACES],
        pub unk_out_bool_null: u8,
        pub unk_u32_ptr_null: u8,
        pub unk_u32_out_null: u8,
        pub padding_t8140: [u8; 2],
    }

    const _: () = assert!(size_of::<SwapSubmitReq>() == 0xe9c);
    const _: () = assert!(offset_of!(SwapSubmitReq, surf_iova) == 0xe38);
    unsafe impl WireWrite for SwapSubmitReq {}

    impl SwapRecord {
        /// Encodes Neo's full linear-nits brightness configuration including
        /// `bl_limit_nits`, `bl_scale = 1.0`, and `bl_scale_inverse = 1.0`.
        pub fn set_brightness(&mut self, nits: u32, maximum: u32) {
            self.bl_update = Le32::new(1);
            self.bl_flags[1] = 1;
            if maximum != 0 {
                self.bl_flags[2] = 1;
                self.bl_flags[4] = 1;
                self.bl_limit_nits = Le64::new(nits_to_binary64(maximum));
                self.bl_scale = Le64::new(BINARY64_ONE);
                self.bl_scale_inverse = Le64::new(BINARY64_ONE);
            }
            self.bl_nits = Le64::new(nits_to_binary64(nits));
        }
    }

    /// `A352` Neo `NormalModeActive` property request (8 bytes).
    #[derive(Copy, Clone, Default)]
    #[repr(C)]
    pub struct ModePropertyReq {
        pub property: Le32,
        pub value: Le32,
    }
    const _: () = assert!(size_of::<ModePropertyReq>() == 8);
    unsafe impl WireWrite for ModePropertyReq {}

    /// `D400` Neo provider-property request (76 bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct ProviderPropertyReq {
        pub object: [u8; 4],
        pub key: [u8; 64],
        pub capacity: Le32,
        pub value_null: u8,
        pub length_null: u8,
        pub padding: [u8; 2],
    }
    const _: () = assert!(size_of::<ProviderPropertyReq>() == 76);
    unsafe impl WireRead for ProviderPropertyReq {}

    /// `D400` Neo provider-property reply (3076 bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct ProviderPropertyResp {
        pub value: [u8; 3072],
        pub length: Le32,
    }
    const _: () = assert!(size_of::<ProviderPropertyResp>() == 3076);
    unsafe impl WireWrite for ProviderPropertyResp {}

    impl Default for ProviderPropertyResp {
        fn default() -> Self {
            Self {
                value: [0; 3072],
                length: Le32::new(0),
            }
        }
    }
}

/// Human-readable catalog of outbound A18 Pro (`t8140`) 26.6.2 IOMFB C++ RPC methods.
pub mod methods {
    use super::*;

    iomfb_method!(pub struct LateInitSignal, tag = b"A000", name = "IOMFB::late_init_signal", req = (), resp = ());
    iomfb_method!(pub struct SetupVideoLimits, tag = b"A025", name = "IOMFB::setup_video_limits", req = (), resp = ());
    iomfb_method!(pub struct UpdateNotifyClients, tag = b"A031", name = "IOMFB::update_notify_clients", req = [u8; 108] [108], resp = ());
    iomfb_method!(pub struct PmuServiceMatched, tag = b"A131", name = "IOMFB::pmu_service_matched", req = (), resp = ());
    iomfb_method!(pub struct BacklightServiceMatched, tag = b"A132", name = "IOMFB::backlight_service_matched", req = (), resp = ());
    iomfb_method!(pub struct ApplyNormalModeProperty, tag = b"A352", name = "IOMFB::apply_normal_mode_property", req = wire::ModePropertyReq [8], resp = Le32 [4]);
    iomfb_method!(pub struct SetCreateDfb, tag = b"A385", name = "IOMFB::set_create_dfb", req = BoolArgV26 [4], resp = ());
    iomfb_method!(pub struct SetTemperatureHint, tag = b"A386", name = "IOMFB::vi_set_temperature_hint", req = Le32 [4], resp = ());
    iomfb_method!(pub struct StartSignal, tag = b"A401", name = "IOMFB::start_signal", req = (), resp = ());
    iomfb_method!(pub struct SwapStart, tag = b"A406", name = "IOMFB::swap_start", req = SwapStartReqV26 [0x10], resp = SwapStartRespV26 [0x8]);
    iomfb_method!(pub struct SwapSubmit, tag = b"A408", name = "IOMFB::swap_submit", req = wire::SwapSubmitReq [0xe9c], resp = SwapSubmitRespV26 [0xc]);
    iomfb_method!(pub struct SetDisplayDevice, tag = b"A411", name = "IOMFB::set_display_device", req = Le32 [4], resp = Le32 [4]);
    iomfb_method!(pub struct IsMainDisplay, tag = b"A412", name = "IOMFB::is_main_display", req = (), resp = Le32 [4]);
    iomfb_method!(pub struct SetDigitalOutMode, tag = b"A413", name = "IOMFB::set_digital_out_mode", req = SetDigitalOutModeReq [8], resp = Le32 [4]);
    iomfb_method!(pub struct PrepareWake, tag = b"A414", name = "IOMFB::prepare_wake", req = [u8; 8] [8], resp = Le64 [8]);
    iomfb_method!(pub struct SetMatrix, tag = b"A423", name = "IOMFB::set_matrix", req = SetMatrixReq [0x50], resp = Le32 [4]);
    iomfb_method!(pub struct GetColorRemapMode, tag = b"A427", name = "IOMFB::get_color_remap_mode", req = GetColorRemapModeReq [8], resp = GetColorRemapModeResp [8]);
    iomfb_method!(pub struct SetParameter, tag = b"A442", name = "IOMFB::set_parameter_dcp", req = SetParameterReq [0x28], resp = Le32 [4]);
    iomfb_method!(pub struct CreateDefaultFb, tag = b"A446", name = "IOMFB::create_default_fb", req = (), resp = ());
    iomfb_method!(pub struct EnableVideoPowerSavings, tag = b"A450", name = "IOMFB::enable_disable_video_power_savings", req = BoolArgV26 [4], resp = Le32 [4]);
    iomfb_method!(pub struct FirstClientOpen, tag = b"A457", name = "IOMFB::first_client_open", req = (), resp = Le32 [4]);
    iomfb_method!(pub struct LastClientClose, tag = b"A458", name = "IOMFB::last_client_close", req = LastClientCloseReq [4], resp = Le32 [4]);
    iomfb_method!(pub struct SetDisplayRefreshProperties, tag = b"A465", name = "IOMFB::set_display_refresh_properties", req = [u8; 0x34] [0x34], resp = Le32 [4]);
    iomfb_method!(pub struct FlushSupportsPower, tag = b"A468", name = "IOMFB::flush_supports_power", req = BoolArgV26 [4], resp = Le32 [4]);
    iomfb_method!(pub struct AbortSwaps, tag = b"A469", name = "IOMFB::abort_swaps_dcp", req = AbortSwapsReqV26 [8], resp = Le32 [4]);
    iomfb_method!(pub struct UpdateDfb, tag = b"A472", name = "IOMFB::update_dfb", req = [u8; 0x10] [0x10], resp = Le32 [4]);
    iomfb_method!(pub struct SetPowerState, tag = b"A473", name = "IOMFB::set_power_state", req = SetPowerStateReqV26 [0x10], resp = SetPowerStateResp [8]);
    iomfb_method!(pub struct FinishWake, tag = b"A474", name = "IOMFB::finish_wake", req = (), resp = Le32 [4]);
    iomfb_method!(pub struct GetModeInfo, tag = b"A364", name = "IOMFB::get_mode_info", req = GetModeInfoReqV26 [0x7c], resp = GetModeInfoRespV26 [0x74]);
    iomfb_method!(pub struct PanelPreflightWrite, tag = b"A476", name = "IOMFB::panel_preflight_write", req = [u8; 4] [4], resp = Le32 [4]);
    iomfb_method!(pub struct PanelPreflightStatus, tag = b"A478", name = "IOMFB::panel_preflight_status", req = (), resp = Le32 [4]);
    iomfb_method!(pub struct PanelPrepareIdle, tag = b"A500", name = "IOMFB::panel_prepare_idle", req = [u8; 4] [4], resp = ());
}

/// Validates a Neo `D400` provider-property request before DT lookup.
/// Returns `Some(key_slice_without_nul)` only when object == `"VORP"`, key is
/// NUL-terminated, capacity <= 3072, and both output pointers are non-null.
pub fn validate_provider_property_req(req: &wire::ProviderPropertyReq) -> Option<(&[u8], usize)> {
    if &req.object != b"VORP" || req.value_null != 0 || req.length_null != 0 {
        return None;
    }
    let cap = req.capacity.get() as usize;
    if cap > 3072 {
        return None;
    }
    let nul_pos = req.key.iter().position(|&b| b == 0)?;
    Some((&req.key[..nul_pos], cap))
}

/// Validates Neo `D572` `power_up_scanout_dart_clock` (`enable <= 1`).
#[inline]
pub const fn handle_scanout_clock(enable: u8) -> i32 {
    if enable <= 1 {
        0
    } else {
        -22 // -EINVAL
    }
}

/// Static A18 Pro (`t8140`) chip policy metadata.
pub const A18_PRO_RPC_QUIRKS: RpcQuirks = RpcQuirks::T8140;
pub const A18_PRO_BACKLIGHT_MODEL: BacklightModel = BacklightModel::LinearNitsWithPlanes;
pub const A18_PRO_AUDIO_LINK_MODEL: AudioLinkModel = AudioLinkModel::Stateless;
pub const A18_PRO_DPTX_ENDPOINT: u8 = 0x2c;
pub const A18_PRO_DPTX_RELEASE_GROUP: u16 = 8;
