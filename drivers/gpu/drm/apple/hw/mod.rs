// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Per-chip DCP hardware/firmware backends.
//!
//! Each supported Apple Silicon generation has a self-contained module holding
//! its private wire structs, compile-time layout assertions, human-readable
//! `Axxx` method catalog, `Dxxx` callback table, and chip policy metadata.
//! M5 (`t8142`) targets macOS 27.3.0 only (27.2 is dropped).

pub mod a18_pro;
pub mod m1;
pub mod m4;
pub mod m5;
pub mod wire_common;

use crate::common::av::AudioCmdTable;
use crate::iface::{AudioLinkModel, BacklightModel};
use crate::iomfb_rpc::RpcQuirks;

/// Selected chip/profile identity for a bound DCP platform device.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u32)]
pub enum ChipProfile {
    /// M1/M2 12.3 ABI.
    M1V12_3 = 1,
    /// M1/M2 13.5 ABI.
    M1V13_5 = 2,
    /// M1/M2 14.7 ABI.
    M1V14_7 = 3,
    /// M4 / M4 Pro (`t8132`, `t6040`) 26.6.2 ABI.
    M4 = 4,
    /// M4 Max (`t6041`) 26.6.2 ABI.
    M4Max = 5,
    /// A18 Pro / MacBook Neo (`t8140`) 26.6.2 ABI.
    A18Pro = 6,
    /// M5 (`t8142`) 27.3.0 ABI.
    M5 = 7,
}

impl ChipProfile {
    /// Parses a raw C enum value into a validated [`ChipProfile`].
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            1 => Some(Self::M1V12_3),
            2 => Some(Self::M1V13_5),
            3 => Some(Self::M1V14_7),
            4 => Some(Self::M4),
            5 => Some(Self::M4Max),
            6 => Some(Self::A18Pro),
            7 => Some(Self::M5),
            _ => None,
        }
    }

    /// Returns the IOMFB RPC quirks for this chip profile.
    pub const fn rpc_quirks(self) -> RpcQuirks {
        match self {
            Self::A18Pro => a18_pro::A18_PRO_RPC_QUIRKS,
            Self::M4 | Self::M4Max => m4::M4_RPC_QUIRKS,
            Self::M5 => m5::M5_RPC_QUIRKS,
            Self::M1V12_3 | Self::M1V13_5 | Self::M1V14_7 => RpcQuirks::STANDARD,
        }
    }

    /// Returns the backlight encoding/commit model for this chip profile.
    pub const fn backlight_model(self) -> BacklightModel {
        match self {
            Self::M1V12_3 | Self::M1V13_5 | Self::M1V14_7 => BacklightModel::LegacyDac,
            Self::M4 | Self::M4Max => m4::M4_BACKLIGHT_MODEL,
            Self::A18Pro => a18_pro::A18_PRO_BACKLIGHT_MODEL,
            Self::M5 => m5::M5_BACKLIGHT_MODEL,
        }
    }

    /// Returns the ALSA link lifecycle policy for this chip profile.
    pub const fn audio_link_model(self) -> AudioLinkModel {
        match self {
            Self::M4 => AudioLinkModel::RetainedPreDma,
            Self::M4Max | Self::A18Pro | Self::M5 | Self::M1V12_3 | Self::M1V13_5 | Self::M1V14_7 => {
                AudioLinkModel::Stateless
            }
        }
    }

    /// Returns the AV audio command table if supported on this chip profile.
    pub const fn audio_cmds(self) -> Option<AudioCmdTable> {
        match self {
            Self::M1V12_3 => m1::M1Abi::V12_3.audio_cmds(),
            Self::M1V13_5 => m1::M1Abi::V13_5.audio_cmds(),
            Self::M1V14_7 => m1::M1Abi::V14_7.audio_cmds(),
            Self::M4 | Self::M4Max => Some(m4::M4_AUDIO_CMDS),
            Self::A18Pro | Self::M5 => None,
        }
    }

    /// Returns whether 10-bit `L10R` pixel format is supported.
    pub const fn supports_l10r(self) -> bool {
        !matches!(self, Self::M1V12_3)
    }

    /// Returns whether the chip uses the 26.6+ binary64 brightness / wake protocol.
    pub const fn is_v26_6_plus(self) -> bool {
        matches!(self, Self::M4 | Self::M4Max | Self::A18Pro | Self::M5)
    }

    /// Returns whether brightness commits must attach active planes.
    pub const fn brightness_needs_active_planes(self) -> bool {
        matches!(self.backlight_model(), BacklightModel::LinearNitsWithPlanes)
    }

    /// Returns whether `get_brightness` should prefer firmware `actual_nits`.
    pub const fn brightness_prefers_actual_nits(self) -> bool {
        matches!(self.backlight_model(), BacklightModel::LinearNitsWithPlanes)
    }
}
