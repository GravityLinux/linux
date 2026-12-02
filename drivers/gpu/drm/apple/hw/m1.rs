// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Apple M1 / M2 (`t8103`, `t600x`, `t8112`, `t602x`) DCP backends.
//!
//! Covers the legacy macOS 12.3, 13.5, and 14.7 firmware ABIs with explicit
//! byte-aligned wire structs and method tables—replacing `iomfb_v12_3.c`,
//! `iomfb_v13_3.c`, and `iomfb_v14_7.c`.

#![allow(missing_docs)]

use core::mem::size_of;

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

    /// 12.3 `struct dcp_swap_v12_3` (`0x320` bytes).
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
    const _: () = assert!(size_of::<SwapRecordV12>() == 0x320);
}

/// Static M1/M2 chip policy helpers.
impl M1Abi {
    /// Returns the IOMFB transport quirks (standard for all M1/M2).
    pub const fn rpc_quirks(self) -> RpcQuirks {
        RpcQuirks::STANDARD
    }

    /// Returns the backlight model (legacy iDAC LUT for 12.3-14.7).
    pub const fn backlight_model(self) -> BacklightModel {
        BacklightModel::LegacyDac
    }

    /// Returns the ALSA audio link model (stateless for M1/M2).
    pub const fn audio_link_model(self) -> AudioLinkModel {
        AudioLinkModel::Stateless
    }

    /// Returns whether 10-bit `L10R` pixel format is supported.
    pub const fn supports_l10r(self) -> bool {
        !matches!(self, Self::V12_3)
    }

    /// Returns the AV audio command table if audio is supported on this ABI.
    pub const fn audio_cmds(self) -> Option<AudioCmdTable> {
        match self {
            Self::V12_3 => Some(AUDIO_CMDS_V12_3),
            Self::V13_5 => Some(AUDIO_CMDS_V13_5),
            Self::V14_7 => None,
        }
    }
}
