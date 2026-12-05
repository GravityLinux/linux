// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Apple M5 (`t8142`) DCP backend — pinned to macOS 27.3.0 firmware ABI.
//!
//! Key M5 27.3 protocol differences from M4 26.6.2:
//! - Extended `SwapRecord` (`0x6e0` bytes: +8B prefix before `presents_surface`,
//!   +0x192B middle before `has_completion` at `0x6c1`)
//! - `SwapSubmitReq` (`0x1d30` bytes; `surf` @ `0x6e0`, `surf_iova` @ `0xf90`)
//! - Compact 20-byte `AllocateBufferResp` (omits legacy `paddr` word)
//! - Compact 20-byte `D003` `rt_bandwidth` returning scratch address only (no doorbell)
//! - Zero-padded `BoolArg` / `SetPowerStateReq` / `SwapStartReq` (no `0xaa` fill)
//! - Startup opens client (`A451`) BEFORE `start_signal` (`A400`), with deferred
//!   open reply until `D120` and nested boot/property callbacks complete
//! - Renumbered methods (`A027`, `A400`, `A451`, `A456`, `A457`, `A464`, `A534`, `A535`)

#![allow(missing_docs)]

use core::mem::{offset_of, size_of};

use crate::common::modes::{nits_to_binary64, BINARY64_ONE};
use crate::hw::wire_common::*;
use crate::iface::{AudioLinkModel, BacklightModel, PowerTransition};
use crate::iomfb_method;
use crate::iomfb_rpc::RpcQuirks;
use crate::wire::{Le32, Le64, WireRead, WireWrite};

/// Required firmware version string for M5 (`t8142`) DCP.
pub const M5_REQUIRED_FW_VERSION: &[u8] = b"27.3.0";

/// Private untrusted wire layouts for M5 (`t8142`) 27.3.0 firmware.
pub(crate) mod wire {
    use super::*;

    /// M5 `D451` `allocate_buffer` response (20 bytes; omits legacy `paddr`).
    #[derive(Copy, Clone, Default)]
    #[repr(C)]
    pub(crate) struct AllocateBufferResp {
        pub(crate) dva: Le64,
        pub(crate) dva_size: Le64,
        pub(crate) mem_desc_id: Le32,
    }
    const _: () = assert!(size_of::<AllocateBufferResp>() == 20);
    const _: () = assert!(offset_of!(AllocateBufferResp, dva_size) == 8);
    const _: () = assert!(offset_of!(AllocateBufferResp, mem_desc_id) == 16);
    unsafe impl WireWrite for AllocateBufferResp {}

    /// M5 `dcp_swap` record (`0x6e0` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub(crate) struct SwapRecord {
        pub(crate) ts1: Le64,
        pub(crate) ts2: Le64,
        pub(crate) unk_10: Le64,
        pub(crate) unk_18: Le64,
        pub(crate) ts64_unk: Le64,
        pub(crate) unk_28: Le64,
        pub(crate) ts3: Le64,
        pub(crate) unk_38: Le64,
        pub(crate) flags1: Le64,
        pub(crate) flags2: Le64,
        pub(crate) unk_v14_7: [u8; 0x88],
        pub(crate) swap_id: Le32,
        pub(crate) surf_ids: [Le32; SWAP_SURFACES],
        pub(crate) src_rect: [RectWire; SWAP_SURFACES],
        pub(crate) surf_flags: [Le32; SWAP_SURFACES],
        pub(crate) surf_unk: [Le32; SWAP_SURFACES],
        pub(crate) dst_rect: [RectWire; SWAP_SURFACES],
        pub(crate) swap_enabled: Le32,
        pub(crate) swap_completed: Le32,
        pub(crate) bg_color: Le32,
        pub(crate) unk_110: [u8; 0x30],
        pub(crate) active_region_en: [Le32; SWAP_SURFACES],
        pub(crate) active_regions: [RectWire; SWAP_SURFACES],
        pub(crate) unk_190: [u8; 0x138],
        pub(crate) unk_2c8: Le32,
        pub(crate) unk_2cc: [u8; 0x60],
        pub(crate) bl_update: Le32,
        pub(crate) bl_flags: [u8; 6],
        pub(crate) bl_nits: Le64,
        pub(crate) unk_366: [u8; 0x10],
        pub(crate) bl_limit_nits: Le64,
        pub(crate) bl_scale: Le64,
        pub(crate) unk_386: [u8; 0xb],
        pub(crate) unk_391: [u8; 0x55],
        pub(crate) bl_scale_inverse: Le64,
        pub(crate) unk_3ee: [u8; 0xea],
        pub(crate) unk_14_7_2: [u8; 0x30],
        pub(crate) unk_flags: Le32,
        pub(crate) unk_flags2: Le32,
        pub(crate) reserved_m5_prefix: [u8; 8],
        pub(crate) unk_26_6: [u8; 0x16],
        pub(crate) presents_surface: u8,
        pub(crate) reserved_m5_middle: [u8; 0x282],
        pub(crate) has_completion: u8,
        pub(crate) reserved_m5_tail: [u8; 0x1e],
    }

    const _: () = assert!(size_of::<SwapRecord>() == 0x830);
    const _: () = assert!(offset_of!(SwapRecord, swap_id) == 0xd8);
    const _: () = assert!(offset_of!(SwapRecord, src_rect) == 0xec);
    const _: () = assert!(offset_of!(SwapRecord, dst_rect) == 0x14c);
    const _: () = assert!(offset_of!(SwapRecord, bl_update) == 0x3b4);
    const _: () = assert!(offset_of!(SwapRecord, bl_nits) == 0x3be);
    const _: () = assert!(offset_of!(SwapRecord, bl_limit_nits) == 0x3d6);
    const _: () = assert!(offset_of!(SwapRecord, bl_scale) == 0x3de);
    const _: () = assert!(offset_of!(SwapRecord, bl_scale_inverse) == 0x446);
    const _: () = assert!(offset_of!(SwapRecord, presents_surface) == 0x58e);
    const _: () = assert!(offset_of!(SwapRecord, has_completion) == 0x811);

    /// M5 `dcp_swap_submit_req` (`0x1d30` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub(crate) struct SwapSubmitReq {
        pub(crate) swap: SwapRecord,
        pub(crate) surf: [SurfaceModern; SWAP_SURFACES],
        pub(crate) surf_iova: [Le64; SWAP_SURFACES],
        pub(crate) unk_u64_a: [Le64; SWAP_SURFACES],
        pub(crate) surf2: [SurfaceModern; 6],
        pub(crate) surf2_iova: [Le64; 6],
        pub(crate) unk_bool: u8,
        pub(crate) unk_double: Le64,
        pub(crate) unk_u64: Le64,
        pub(crate) unk_bool2: u8,
        pub(crate) clear: Le32,
        pub(crate) unk_u32_ptr: Le32,
        pub(crate) swap_null: u8,
        pub(crate) surf_null: [u8; SWAP_SURFACES],
        pub(crate) surf2_null: [u8; 6],
        pub(crate) unk_out_bool_null: u8,
        pub(crate) unk_u32_ptr_null: u8,
        pub(crate) unk_u32_out_null: u8,
    }

    const _: () = assert!(size_of::<SwapSubmitReq>() == 0x1e80);
    const _: () = assert!(offset_of!(SwapSubmitReq, surf) == 0x830);
    const _: () = assert!(offset_of!(SwapSubmitReq, surf_iova) == 0x10e0);
    unsafe impl WireWrite for SwapSubmitReq {}

    impl SwapRecord {
        /// Encodes M5 full linear-nits brightness configuration.
        pub(crate) fn set_brightness(&mut self, nits: u32, maximum: u32) {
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

    /// Zero-padded boolean argument for M5 27.3.
    #[derive(Copy, Clone, Default)]
    #[repr(C)]
    pub(crate) struct BoolArgM5 {
        pub(crate) value: u8,
        pub(crate) padding: [u8; 3],
    }
    const _: () = assert!(size_of::<BoolArgM5>() == 4);
    unsafe impl WireWrite for BoolArgM5 {}
    unsafe impl WireRead for BoolArgM5 {}

    impl BoolArgM5 {
        #[inline]
        pub(crate) const fn new(val: bool) -> Self {
            Self {
                value: if val { 1 } else { 0 },
                padding: [0; 3],
            }
        }
    }
}

/// Human-readable catalog of outbound M5 (`t8142`) 27.3 IOMFB C++ RPC methods.
pub(crate) mod methods {
    use super::*;

    iomfb_method!(pub(crate) struct LateInitSignal, tag = b"A000", name = "IOMFB::late_init_signal", req = (), resp = ());
    iomfb_method!(pub(crate) struct SetupVideoLimits, tag = b"A027", name = "IOMFB::setup_video_limits", req = (), resp = ());
    iomfb_method!(pub(crate) struct UpdateNotifyClients, tag = b"A033", name = "IOMFB::update_notify_clients", req = [u8; 108] [108], resp = ());
    iomfb_method!(pub(crate) struct PmuServiceMatched, tag = b"A136", name = "IOMFB::pmu_service_matched", req = (), resp = ());
    iomfb_method!(pub(crate) struct BacklightServiceMatched, tag = b"A137", name = "IOMFB::backlight_service_matched", req = (), resp = ());
    iomfb_method!(pub(crate) struct GetModeInfo, tag = b"A364", name = "IOMFB::get_mode_info", req = GetModeInfoReqV26 [0x7c], resp = GetModeInfoRespV26 [0x74]);
    iomfb_method!(pub(crate) struct SetCreateDfb, tag = b"A390", name = "IOMFB::set_create_dfb", req = wire::BoolArgM5 [4], resp = ());
    iomfb_method!(pub(crate) struct SetTemperatureHint, tag = b"A391", name = "IOMFB::vi_set_temperature_hint", req = Le32 [4], resp = ());
    iomfb_method!(pub(crate) struct StartSignal, tag = b"A400", name = "IOMFB::start_signal", req = (), resp = ());
    iomfb_method!(pub(crate) struct FirstClientOpen, tag = b"A451", name = "IOMFB::first_client_open", req = (), resp = Le32 [4]);
    iomfb_method!(pub(crate) struct SwapStart, tag = b"A456", name = "IOMFB::swap_start", req = SwapStartReqV26 [0x10], resp = SwapStartRespV26 [0x8]);
    iomfb_method!(pub(crate) struct SwapSubmit, tag = b"A457", name = "IOMFB::swap_submit", req = wire::SwapSubmitReq [0x1e80], resp = SwapSubmitRespV26 [0xc]);
    iomfb_method!(pub(crate) struct SetDisplayDevice, tag = b"A461", name = "IOMFB::set_display_device", req = Le32 [4], resp = Le32 [4]);
    iomfb_method!(pub(crate) struct IsMainDisplay, tag = b"A462", name = "IOMFB::is_main_display", req = (), resp = Le32 [4]);
    iomfb_method!(pub(crate) struct SetDigitalOutMode, tag = b"A463", name = "IOMFB::set_digital_out_mode", req = SetDigitalOutModeReq [8], resp = Le32 [4]);
    iomfb_method!(pub(crate) struct PrepareWake, tag = b"A464", name = "IOMFB::prepare_wake", req = [u8; 8] [8], resp = Le64 [8]);
    iomfb_method!(pub(crate) struct SetMatrix, tag = b"A473", name = "IOMFB::set_matrix", req = SetMatrixReq [0x50], resp = Le32 [4]);
    iomfb_method!(pub(crate) struct GetColorRemapMode, tag = b"A477", name = "IOMFB::get_color_remap_mode", req = GetColorRemapModeReq [8], resp = GetColorRemapModeResp [8]);
    iomfb_method!(pub(crate) struct SetParameter, tag = b"A500", name = "IOMFB::set_parameter_dcp", req = SetParameterReq [0x28], resp = Le32 [4]);
    iomfb_method!(pub(crate) struct CreateDefaultFb, tag = b"A504", name = "IOMFB::create_default_fb", req = (), resp = ());
    iomfb_method!(pub(crate) struct EnableVideoPowerSavings, tag = b"A508", name = "IOMFB::enable_disable_video_power_savings", req = wire::BoolArgM5 [4], resp = Le32 [4]);
    iomfb_method!(pub(crate) struct SetDisplayRefreshProperties, tag = b"A526", name = "IOMFB::set_display_refresh_properties", req = [u8; 0x34] [0x34], resp = Le32 [4]);
    iomfb_method!(pub(crate) struct FlushSupportsPower, tag = b"A529", name = "IOMFB::flush_supports_power", req = wire::BoolArgM5 [4], resp = Le32 [4]);
    iomfb_method!(pub(crate) struct SetPowerState, tag = b"A535", name = "IOMFB::set_power_state", req = SetPowerStateReqV26 [0x10], resp = SetPowerStateResp [8]);
    iomfb_method!(pub(crate) struct FinishWake, tag = b"A536", name = "IOMFB::finish_wake", req = (), resp = Le32 [4]);
}

/// Builds an M5 27.3 zero-padded `set_power_state` request.
pub fn build_power_state_req(state: u64, transition: PowerTransition) -> SetPowerStateReqV26 {
    let mut req = SetPowerStateReqV26 {
        state: Le64::new(state),
        flags: [0; 4],
        result_is_null: 0,
        padding: [0; 3],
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

/// Static M5 (`t8142`) 27.3 chip policy metadata.
pub const M5_RPC_QUIRKS: RpcQuirks = RpcQuirks::STANDARD;
pub const M5_BACKLIGHT_MODEL: BacklightModel = BacklightModel::LinearNitsWithPlanes;
pub const M5_AUDIO_LINK_MODEL: AudioLinkModel = AudioLinkModel::Stateless;
pub const M5_FIRST_CLIENT_BEFORE_START: bool = true;
