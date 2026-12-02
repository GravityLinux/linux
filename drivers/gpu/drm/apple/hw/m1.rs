// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Apple M1 / M2 (`t8103`, `t600x`, `t8112`, `t602x`) DCP backends.
//!
//! Covers the legacy macOS 12.3, 13.5, and 14.7 firmware ABIs with explicit
//! byte-aligned wire structs and compile-time size/offset assertions matching
//! `pahole` output of the reference C layouts—replacing `iomfb_v12_3.c`,
//! `iomfb_v13_3.c`, and `iomfb_v14_7.c`.

#![allow(missing_docs)]

use core::mem::{offset_of, size_of};

use crate::common::av::{AudioCmdTable, AUDIO_CMDS_V12_3, AUDIO_CMDS_V13_5};
use crate::hw::wire_common::*;
use crate::iface::{AudioLinkModel, BacklightModel};
use crate::iomfb_rpc::RpcQuirks;
use crate::wire::{Le16, Le32, Le64, WireRead, WireWrite};

/// Legacy M1/M2 firmware revision pinned by board DT `apple,firmware-compat`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum M1Abi {
    /// macOS 12.3 (no L10R, 7B surface padding, 4-surface submit).
    V12_3,
    /// macOS 13.5 (47B surface padding, 4+5 surface submit).
    V13_5,
    /// macOS 14.7 (extended 0x48/0x40/0x30 swap fields + 0x234/0x1e9 submit padding).
    V14_7,
}

/// Private wire structures for legacy M1/M2 firmware ABIs.
pub mod wire {
    use super::*;

    /// Legacy `swap_start` request (24 bytes).
    #[derive(Copy, Clone, Default)]
    #[repr(C)]
    pub struct SwapStartReq {
        pub swap_id: Le32,
        pub client: IoUserClient,
        pub swap_id_null: u8,
        pub client_null: u8,
        pub padding: [u8; 2],
    }
    const _: () = assert!(size_of::<SwapStartReq>() == 24);
    unsafe impl WireWrite for SwapStartReq {}

    /// Legacy `swap_start` response (24 bytes).
    #[derive(Copy, Clone, Default)]
    #[repr(C)]
    pub struct SwapStartResp {
        pub swap_id: Le32,
        pub client: IoUserClient,
        pub ret: Le32,
    }
    const _: () = assert!(size_of::<SwapStartResp>() == 24);
    unsafe impl WireRead for SwapStartResp {}

    /// Legacy `D411` `map_reg` request (12.3: 16 bytes without `unk_u64_null`).
    #[derive(Copy, Clone, Default)]
    #[repr(C)]
    pub struct MapRegReqV12 {
        pub obj: [u8; 4],
        pub index: Le32,
        pub flags: Le32,
        pub addr_null: u8,
        pub length_null: u8,
        pub padding: [u8; 2],
    }
    const _: () = assert!(size_of::<MapRegReqV12>() == 16);
    unsafe impl WireRead for MapRegReqV12 {}

    /// Legacy `D411` `map_reg` response (12.3: 20 bytes without `dva`).
    #[derive(Copy, Clone, Default)]
    #[repr(C)]
    pub struct MapRegRespV12 {
        pub addr: Le64,
        pub length: Le64,
        pub ret: Le32,
    }
    const _: () = assert!(size_of::<MapRegRespV12>() == 20);
    unsafe impl WireWrite for MapRegRespV12 {}

    /// Legacy `D120`/`D124`/`D125` `read_edt_data` response (33 bytes).
    #[derive(Copy, Clone, Default)]
    #[repr(C)]
    pub struct ReadEdtDataRespLegacy {
        pub value: [Le32; 8],
        pub ret: u8,
    }
    const _: () = assert!(size_of::<ReadEdtDataRespLegacy>() == 33);
    unsafe impl WireWrite for ReadEdtDataRespLegacy {}

    /// Legacy `D591` `swap_complete_intent_gated` request (17 bytes).
    #[derive(Copy, Clone, Default)]
    #[repr(C)]
    pub struct SwapCompleteIntentLegacy {
        pub swap_id: Le32,
        pub unk_bool: u8,
        pub unk_int: Le32,
        pub width: Le32,
        pub height: Le32,
    }
    const _: () = assert!(size_of::<SwapCompleteIntentLegacy>() == 17);
    unsafe impl WireRead for SwapCompleteIntentLegacy {}

    /// 12.3 `dcp_swap_submit_resp` (8 bytes).
    #[derive(Copy, Clone, Default)]
    #[repr(C)]
    pub struct SwapSubmitRespV12 {
        pub unk_out_bool: u8,
        pub ret: Le32,
        pub padding: [u8; 3],
    }
    const _: () = assert!(size_of::<SwapSubmitRespV12>() == 8);
    unsafe impl WireRead for SwapSubmitRespV12 {}

    /// 12.3 `dc_swap_complete_resp` (1750 bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct SwapCompleteV12 {
        pub swap_id: Le32,
        pub unk_bool: u8,
        pub swap_data: Le64,
        pub swap_info: [u8; 0x6c4],
        pub unk_int: Le32,
        pub swap_info_null: u8,
    }
    const _: () = assert!(size_of::<SwapCompleteV12>() == 1750);
    unsafe impl WireRead for SwapCompleteV12 {}

    /// 13.5 / 14.7 `dc_swap_complete_resp` (1751 bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct SwapCompleteV13 {
        pub swap_id: Le32,
        pub unk_bool: u8,
        pub swap_data: Le64,
        pub swap_info: [u8; 0x6c5],
        pub unk_int: Le32,
        pub swap_info_null: u8,
    }
    const _: () = assert!(size_of::<SwapCompleteV13>() == 1751);
    unsafe impl WireRead for SwapCompleteV13 {}

    /// 12.3 `struct dcp_swap_v12_3` (`800` / `0x320` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct SwapRecordV12 {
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
        pub unk_2cc: [u8; 0x14],
        pub unk_2e0: Le32,
        pub unk_2e2: Le16,
        pub bl_unk: Le64,
        pub bl_value: Le32,
        pub bl_power: u8,
        pub unk_2f3: [u8; 0x2d],
    }
    const _: () = assert!(size_of::<SwapRecordV12>() == 800);
    const _: () = assert!(offset_of!(SwapRecordV12, swap_id) == 80);
    const _: () = assert!(offset_of!(SwapRecordV12, bl_unk) == 742);
    const _: () = assert!(offset_of!(SwapRecordV12, bl_value) == 750);
    const _: () = assert!(offset_of!(SwapRecordV12, bl_power) == 754);

    /// 12.3 `struct dcp_swap_submit_req_v12_3` (`2916` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct SwapSubmitReqV12 {
        pub swap: SwapRecordV12,
        pub surf: [SurfaceV12; SWAP_SURFACES],
        pub surf_iova: [Le64; SWAP_SURFACES],
        pub unk_bool: u8,
        pub unk_double: Le64,
        pub clear: Le32,
        pub swap_null: u8,
        pub surf_null: [u8; SWAP_SURFACES],
        pub unk_out_bool_null: u8,
        pub padding: [u8; 1],
    }
    const _: () = assert!(size_of::<SwapSubmitReqV12>() == 2916);
    const _: () = assert!(offset_of!(SwapSubmitReqV12, surf_iova) == 2864);
    const _: () = assert!(offset_of!(SwapSubmitReqV12, clear) == 2905);
    const _: () = assert!(offset_of!(SwapSubmitReqV12, surf_null) == 2910);
    unsafe impl WireWrite for SwapSubmitReqV12 {}

    /// 13.5 `struct dcp_swap_v13_3` (`1128` / `0x468` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct SwapRecordV13 {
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
        pub unk_2cc: [u8; 0x14],
        pub unk_2e0: Le32,
        pub unk_2e2: [u8; 3],
        pub bl_unk: Le64,
        pub bl_value: Le32,
        pub bl_power: u8,
        pub unk_2f3: [u8; 0x2d],
        pub unk_320: [u8; 0x13f],
        pub unk_flags: Le32,
        pub unk_flags2: Le32,
    }
    const _: () = assert!(size_of::<SwapRecordV13>() == 1128);
    const _: () = assert!(offset_of!(SwapRecordV13, swap_id) == 80);
    const _: () = assert!(offset_of!(SwapRecordV13, bl_unk) == 743);
    const _: () = assert!(offset_of!(SwapRecordV13, bl_value) == 751);
    const _: () = assert!(offset_of!(SwapRecordV13, bl_power) == 755);

    /// 13.5 `struct dcp_swap_submit_req_v13_3` (`6276` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct SwapSubmitReqV13 {
        pub swap: SwapRecordV13,
        pub surf: [SurfaceModern; SWAP_SURFACES],
        pub surf_iova: [Le64; SWAP_SURFACES],
        pub unk_u64_a: [Le64; SWAP_SURFACES],
        pub surf2: [SurfaceModern; 5],
        pub surf2_iova: [Le64; 5],
        pub unk_bool: u8,
        pub unk_double: Le64,
        pub unk_u64: Le64,
        pub unk_bool2: u8,
        pub clear: Le32,
        pub unk_u32_ptr: Le32,
        pub swap_null: u8,
        pub surf_null: [u8; SWAP_SURFACES],
        pub surf2_null: [u8; 5],
        pub unk_out_bool_null: u8,
        pub unk_u32_ptr_null: u8,
        pub unk_u32_out_null: u8,
        pub padding: [u8; 1],
    }
    const _: () = assert!(size_of::<SwapSubmitReqV13>() == 6276);
    const _: () = assert!(offset_of!(SwapSubmitReqV13, surf_iova) == 3352);
    const _: () = assert!(offset_of!(SwapSubmitReqV13, clear) == 6254);
    const _: () = assert!(offset_of!(SwapSubmitReqV13, surf_null) == 6263);
    const _: () = assert!(offset_of!(SwapSubmitReqV13, surf2_null) == 6267);
    unsafe impl WireWrite for SwapSubmitReqV13 {}

    /// 14.7 `struct dcp_swap_v14_7_0` (`1288` / `0x508` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct SwapRecordV14 {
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
        pub unk_2e2: [u8; 3],
        pub bl_unk: Le32,
        pub bl_value: Le32,
        pub bl_power: u8,
        pub unk_2f3: [u8; 0x2d],
        pub unk_320: [u8; 0x13f],
        pub unk_14_7_2: [u8; 0x30],
        pub unk_flags: Le32,
        pub unk_flags2: Le32,
    }
    const _: () = assert!(size_of::<SwapRecordV14>() == 1288);
    const _: () = assert!(offset_of!(SwapRecordV14, swap_id) == 152);
    const _: () = assert!(offset_of!(SwapRecordV14, bl_update) == 852);
    const _: () = assert!(offset_of!(SwapRecordV14, bl_unk) == 859);
    const _: () = assert!(offset_of!(SwapRecordV14, bl_value) == 863);
    const _: () = assert!(offset_of!(SwapRecordV14, bl_power) == 867);

    /// 14.7 `struct dcp_swap_submit_req_v14_7_0` (`7564` bytes).
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct SwapSubmitReqV14 {
        pub swap: SwapRecordV14,
        pub surf: [SurfaceModern; SWAP_SURFACES],
        pub surf_iova: [Le64; SWAP_SURFACES],
        pub unk_u64_a: [Le64; SWAP_SURFACES],
        pub surf2: [SurfaceModern; 5],
        pub surf2_iova: [Le64; 5],
        pub unk_bool: u8,
        pub unk_double: Le64,
        pub unk_u64: Le64,
        pub unk_bool2: u8,
        pub clear: Le32,
        pub unk_u32_ptr: Le32,
        pub padding_before_surface_null: [u8; 0x234],
        pub swap_null: u8,
        pub surf_null: [u8; SWAP_SURFACES],
        pub surf2_null: [u8; 5],
        pub unk_out_bool_null: u8,
        pub unk_u32_ptr_null: u8,
        pub unk_u32_out_null: u8,
        pub padding: [u8; 1],
        pub padding_14_7: [u8; 0x1e9],
        pub unk_14_7_zero: [u8; 0x46],
        pub unk_14_7_u32: Le32,
        pub unk_bool_tail: u8,
    }
    const _: () = assert!(size_of::<SwapSubmitReqV14>() == 7564);
    const _: () = assert!(offset_of!(SwapSubmitReqV14, surf_iova) == 3512);
    const _: () = assert!(offset_of!(SwapSubmitReqV14, clear) == 6414);
    const _: () = assert!(offset_of!(SwapSubmitReqV14, surf_null) == 6987);
    const _: () = assert!(offset_of!(SwapSubmitReqV14, surf2_null) == 6991);
    unsafe impl WireWrite for SwapSubmitReqV14 {}
}

/// Static M1/M2 chip policy helpers.
impl M1Abi {
    pub const fn rpc_quirks(self) -> RpcQuirks {
        RpcQuirks::STANDARD
    }

    pub const fn backlight_model(self) -> BacklightModel {
        BacklightModel::LegacyDac
    }

    pub const fn audio_link_model(self) -> AudioLinkModel {
        AudioLinkModel::Stateless
    }

    pub const fn supports_l10r(self) -> bool {
        !matches!(self, Self::V12_3)
    }

    pub const fn audio_cmds(self) -> Option<AudioCmdTable> {
        match self {
            Self::V12_3 => Some(AUDIO_CMDS_V12_3),
            Self::V13_5 => Some(AUDIO_CMDS_V13_5),
            Self::V14_7 => None,
        }
    }
}
