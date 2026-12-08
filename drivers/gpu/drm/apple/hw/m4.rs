// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Apple M4 / M4 Pro / M4 Max (`t8132`, `t6040`, `t6041`) DCP backend.
//!
//! Pinned to macOS 26.6.2 firmware ABI:
//! - 10-surface (`surf[4]` + `surf2[6]`) `SwapSubmitReq` (`0x1bd8` bytes)
//! - IEEE-754 binary64 nits brightness (`bl_nits` at `0x35e`)
//! - `D006` 84/80-byte `set_frame_sync_props` (clearing flags at offsets 73..75)
//! - `D114` 4 KiB serialized statistics dictionary passthrough
//! - `D561` `IOMFBDisplayRefresh` compact-dict VRR refresh interval parser
//! - `D202` 24-byte `unmap_piodma` with 32-bit `mapped_buffer`
//! - `A414` (`prepare_wake`) / `A474` (`finish_wake`) / `A500` (`retained_dcp_power`)
//! - DT-parameterized hardware topology (`t8132` DPTX on `0x2a` with engine
//!   retirement vs `t6041-dcpext` DPTX on `0x2c`)
//! - `AudioLinkModel::RetainedPreDma` on T8132 external audio

#![allow(missing_docs)]

use core::mem::{offset_of, size_of};

use crate::common::av::{AudioCmdTable, AUDIO_CMDS_V13_5};
use crate::common::modes::nits_to_binary64;
use crate::common::parser::parse_refresh_intervals;
use crate::hw::wire_common::*;
use crate::iface::{AudioLinkModel, BacklightModel, PowerTransition, RefreshIntervals};
use crate::iomfb_method;
use crate::iomfb_rpc::RpcQuirks;
use crate::wire::{Le32, Le64, WireWrite};

/// Hardware topology differences within the M4 silicon family (`t8132` / `t6040` / `t6041`).
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct M4Topology {
    /// RTKit endpoint carrying `dcpdptx-port-epic` (`0x2a` on `t8132`, `0x2c` on `t6041-dcpext`).
    pub dptx_endpoint: u8,
    /// Number of DPTX ports exposed by this engine (`0` for internal panel, `2` for external).
    pub num_dptx_ports: u8,
    /// T8132-specific HPD reply quirk (firmware always replies `1` for both HPD states).
    pub hpd_reply_always_one: bool,
    /// T8132 compact AFK TX ring drain between fragments.
    pub drain_compact_fragments: bool,
    /// Engine supports unused-engine retirement policy.
    pub supports_retirement: bool,
    /// ALSA link lifecycle model (`RetainedPreDma` on T8132).
    pub audio_link_model: AudioLinkModel,
}

impl M4Topology {
    /// M4 (`t8132`) primary / external display engine topology.
    pub const T8132_EXT: Self = Self {
        dptx_endpoint: 0x2a,
        num_dptx_ports: 2,
        hpd_reply_always_one: true,
        drain_compact_fragments: true,
        supports_retirement: true,
        audio_link_model: AudioLinkModel::RetainedPreDma,
    };

    /// M4 (`t8132`) internal panel display engine topology.
    pub const T8132_PANEL: Self = Self {
        dptx_endpoint: 0x2a,
        num_dptx_ports: 0,
        hpd_reply_always_one: true,
        drain_compact_fragments: true,
        supports_retirement: true,
        audio_link_model: AudioLinkModel::Stateless,
    };

    /// M4 Max (`t6041`) external display engine topology (`dcpdptx-port-epic` on `0x2c`).
    pub const T6041_EXT: Self = Self {
        dptx_endpoint: 0x2c,
        num_dptx_ports: 2,
        hpd_reply_always_one: false,
        drain_compact_fragments: false,
        supports_retirement: false,
        audio_link_model: AudioLinkModel::Stateless,
    };

    /// M4 Max (`t6041`) internal panel topology.
    pub const T6041_PANEL: Self = Self {
        dptx_endpoint: 0x2a,
        num_dptx_ports: 0,
        hpd_reply_always_one: false,
        drain_compact_fragments: false,
        supports_retirement: false,
        audio_link_model: AudioLinkModel::Stateless,
    };
}

/// Private untrusted wire layouts for M4 26.6.2 firmware.
pub mod wire {
    use super::*;

    /// M4 26.6 `struct dcp_swap_v26_6_0` (`0x588` bytes).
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
        pub unk_2f3: [u8; 0x2b],
        pub unk_320: [u8; 0x13f],
        pub unk_14_7_2: [u8; 0x30],
        pub unk_flags: Le32,
        pub unk_flags2: Le32,
        pub unk_26_6: [u8; 0x16],
        pub presents_surface: u8,
        pub unk_26_6_17: [u8; 0x51],
        pub has_completion: u8,
        pub unk_26_6_69: [u8; 0x17],
    }

    const _: () = assert!(size_of::<SwapRecord>() == 0x588);
    const _: () = assert!(offset_of!(SwapRecord, ts1) == 0x0);
    const _: () = assert!(offset_of!(SwapRecord, ts2) == 0x8);
    const _: () = assert!(offset_of!(SwapRecord, ts64_unk) == 0x20);
    const _: () = assert!(offset_of!(SwapRecord, ts3) == 0x30);
    const _: () = assert!(offset_of!(SwapRecord, flags1) == 0x40);
    const _: () = assert!(offset_of!(SwapRecord, flags2) == 0x48);
    const _: () = assert!(offset_of!(SwapRecord, surf_flags) == 0xec);
    const _: () = assert!(offset_of!(SwapRecord, bl_update) == 0x354);
    const _: () = assert!(offset_of!(SwapRecord, bl_flags) == 0x358);
    const _: () = assert!(offset_of!(SwapRecord, bl_nits) == 0x35e);

    /// M4 26.6 `struct dcp_swap_submit_req_v26_6_0` (`0x1bd8` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct SwapSubmitReq {
        pub swap: SwapRecord,
        pub surf: [SurfaceModern; SWAP_SURFACES],
        pub surf_iova: [Le64; SWAP_SURFACES],
        pub unk_u64_a: [Le64; SWAP_SURFACES],
        pub surf2: [SurfaceModern; 6],
        pub surf2_iova: [Le64; 6],
        pub unk_bool: u8,
        pub unk_double: Le64,
        pub unk_u64: Le64,
        pub unk_bool2: u8,
        pub clear: Le32,
        pub unk_u32_ptr: Le32,
        pub swap_null: u8,
        pub surf_null: [u8; SWAP_SURFACES],
        pub surf2_null: [u8; 6],
        pub unk_out_bool_null: u8,
        pub unk_u32_ptr_null: u8,
        pub unk_u32_out_null: u8,
    }

    const _: () = assert!(size_of::<SwapSubmitReq>() == 0x1bd8);
    unsafe impl WireWrite for SwapSubmitReq {}

    impl SwapRecord {
        /// Encodes M4 binary64 nits brightness update into this swap record.
        pub fn set_brightness(&mut self, nits: u32) {
            self.bl_update = Le32::new(1);
            self.bl_flags[1] = 1;
            self.bl_nits = Le64::new(nits_to_binary64(nits));
        }
    }
}

/// Human-readable catalog of outbound M4 26.6.2 IOMFB C++ RPC methods.
pub mod methods {
    use super::*;

    iomfb_method!(pub struct LateInitSignal, tag = b"A000", name = "IOMFB::late_init_signal", req = (), resp = ());
    iomfb_method!(pub struct SetupVideoLimits, tag = b"A029", name = "IOMFB::setup_video_limits", req = (), resp = ());
    iomfb_method!(pub struct UpdateNotifyClients, tag = b"A035", name = "IOMFB::update_notify_clients", req = [u8; 108] [108], resp = ());
    iomfb_method!(pub struct PmuServiceMatched, tag = b"A131", name = "IOMFB::pmu_service_matched", req = (), resp = ());
    iomfb_method!(pub struct BacklightServiceMatched, tag = b"A132", name = "IOMFB::backlight_service_matched", req = (), resp = ());
    iomfb_method!(pub struct SetCreateDfb, tag = b"A385", name = "IOMFB::set_create_dfb", req = BoolArgV26 [4], resp = ());
    iomfb_method!(pub struct SetTemperatureHint, tag = b"A386", name = "IOMFB::vi_set_temperature_hint", req = Le32 [4], resp = ());
    iomfb_method!(pub struct StartSignal, tag = b"A401", name = "IOMFB::start_signal", req = (), resp = ());
    iomfb_method!(pub struct SwapStart, tag = b"A406", name = "IOMFB::swap_start", req = SwapStartReqV26 [0x10], resp = SwapStartRespV26 [0x8]);
    iomfb_method!(pub struct SwapSubmit, tag = b"A407", name = "IOMFB::swap_submit", req = wire::SwapSubmitReq [0x1bd8], resp = SwapSubmitRespV26 [0xc]);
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
    iomfb_method!(pub struct SetPowerState, tag = b"A473", name = "IOMFB::set_power_state", req = SetPowerStateReqV26 [0x10], resp = SetPowerStateResp [8]);
    iomfb_method!(pub struct FinishWake, tag = b"A474", name = "IOMFB::finish_wake", req = (), resp = Le32 [4]);
    iomfb_method!(pub struct GetModeInfo, tag = b"A364", name = "IOMFB::get_mode_info", req = GetModeInfoReqV26 [0x7c], resp = GetModeInfoRespV26 [0x74]);
    iomfb_method!(pub struct RetainedDcpPower, tag = b"A500", name = "IOMFB::retained_dcp_power", req = [u8; 4] [4], resp = ());
}

/// Builds an M4 26.6 `set_power_state` wire request matching `dcp_power_state_req()`.
pub fn build_power_state_req(state: u64, transition: PowerTransition) -> SetPowerStateReqV26 {
    let mut req = SetPowerStateReqV26 {
        state: Le64::new(state),
        flags: [0; 4],
        result_is_null: 0,
        padding: [0xaa, 0xaa, 0xaa],
    };
    match transition {
        PowerTransition::RestartableSleep => {
            req.flags[0] = 1;
            req.flags[3] = 1;
            req.result_is_null = 1;
        }
        PowerTransition::Shutdown => {
            req.flags[1] = 1;
            req.result_is_null = 1;
        }
        PowerTransition::None | PowerTransition::DisplayOff => {}
    }
    req
}

/// Handles M4 26.6 `D006` `set_frame_sync_props`: copies 80 request bytes and
/// clears the three flag bytes at offsets `73..76`.
pub fn handle_set_frame_sync_props(req: SetFrameSyncPropsReqV26) -> SetFrameSyncPropsRespV26 {
    let mut resp = SetFrameSyncPropsRespV26 { props: req.props };
    resp.props[73] = 0;
    resp.props[74] = 0;
    resp.props[75] = 0;
    resp
}

/// Handles M4 26.6 `D114` statistics dictionary passthrough: echoes the entire
/// 4 KiB serialized value byte-for-byte while returning `ret = 0` (`false`).
pub fn handle_passthrough_dict(req: DictPassthroughReqV26) -> DictPassthroughRespV26 {
    let mut resp = DictPassthroughRespV26 {
        value: [0; 0x1000],
        ret: 0,
        padding: [0; 3],
    };
    if req.value_null == 0 {
        resp.value = req.value;
    }
    resp
}

/// Handles M4 26.6 `D561` `set_property_dict`, extracting `IOMFBDisplayRefresh`
/// intervals if present.
pub fn parse_property_dict_refresh(req: &DictPassthroughReqV26) -> Option<RefreshIntervals> {
    if req.value_null != 0 {
        return None;
    }
    let key_nul = req.key.iter().position(|&b| b == 0).unwrap_or(req.key.len());
    if &req.key[..key_nul] != b"IOMFBDisplayRefresh" {
        return None;
    }
    parse_refresh_intervals(&req.value)
}

/// Static M4 chip policy metadata.
pub const M4_RPC_QUIRKS: RpcQuirks = RpcQuirks::STANDARD;
pub const M4_BACKLIGHT_MODEL: BacklightModel = BacklightModel::Binary64Nits;
pub const M4_AUDIO_CMDS: AudioCmdTable = AUDIO_CMDS_V13_5;
