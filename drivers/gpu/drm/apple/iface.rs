// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Option-2 DCP subsystem interface: narrow, typed traits per Linux subsystem.
//!
//! Each chip backend in `hw/` implements the subset of traits applicable to a
//! given DT instance and returns a [`DcpDevice`] handle bundle. Linux
//! subsystems only hold the exact `Arc<dyn SubTrait>` they consume and never
//! inspect wire structs, firmware method tags, or chip internals.

use kernel::prelude::*;
use kernel::sync::Arc;

/// Physical connector type exposed to DRM.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
#[repr(u32)]
pub enum ConnectorType {
    /// External DisplayPort / USB-C DP alt-mode (`DRM_MODE_CONNECTOR_DisplayPort`).
    DisplayPort = 10,
    /// External HDMI (`DRM_MODE_CONNECTOR_HDMIA`).
    HdmiA = 11,
    /// Internal eDP laptop/AiO panel (`DRM_MODE_CONNECTOR_eDP`).
    Edp = 14,
}

/// Display-only capabilities exposed by [`DcpDisplay`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub struct DisplayCaps {
    /// Connector type for DRM registration.
    pub connector_type: ConnectorType,
    /// Maximum hardware planes (`SWAP_SURFACES`).
    pub max_planes: u8,
    /// Supports 10-bit `L10R` pixel format (false on 12.x).
    pub supports_l10r: bool,
    /// Supports modern plane surface IDs / compression records.
    pub modern_formats: bool,
    /// Supports interchange tiled format.
    pub supports_interchange: bool,
    /// Panel supports Variable Refresh Rate (ProMotion).
    pub supports_vrr: bool,
    /// Supports pipe CRC capture.
    pub supports_crc: bool,
    /// Internal panel physical dimensions in millimeters, if present.
    pub panel_size_mm: Option<(u32, u32)>,
    /// Internal panel has mini-LED backlight.
    pub has_mini_led: bool,
}

/// Backlight control model for an internal panel.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum BacklightModel {
    /// Legacy 12.3-14.7 iDAC lookup-table encoding.
    LegacyDac,
    /// 26.6 M4 IEEE-754 binary64 nits encoding.
    Binary64Nits,
    /// 26.6 T8140 (A18 Pro) linear nits + limit/scale/inverse-scale fields;
    /// brightness swaps require active planes attached to the atomic commit.
    LinearNitsWithPlanes,
}

/// ALSA PCM lifecycle model exposed by [`DcpAudio`].
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum AudioLinkModel {
    /// M1/M2: `prepare()` before trigger, `start_link()` at trigger, `unprepare()` on `hw_free`.
    Stateless,
    /// M4 (T8132 26.6): start SIO DMA before `prepare()` + `start_link()`,
    /// retain the link across `hw_free()`, and constrain future clients to the
    /// retained format and channel count.
    RetainedPreDma,
}

/// Display power transition kind passed to firmware `set_power_state`.
#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum PowerTransition {
    /// Normal active/idle transition.
    None,
    /// Display-off transition while engine stays alive.
    DisplayOff,
    /// Restartable sleep transition.
    RestartableSleep,
    /// Full shutdown transition.
    Shutdown,
}

/// Firmware `IOMFBDisplayRefresh` timing limits in 24 MHz native ticks.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub struct RefreshIntervals {
    /// Minimum refresh interval (highest refresh rate).
    pub minimum: u64,
    /// Maximum refresh interval (lowest refresh rate).
    pub maximum: u64,
    /// Refresh cadence step / lead time.
    pub step: u64,
}

impl RefreshIntervals {
    /// Returns `true` if the intervals describe a valid VRR range.
    #[inline]
    pub const fn is_valid_vrr(&self) -> bool {
        self.minimum != 0 && self.maximum > self.minimum && self.step != 0
    }
}

/// 2D display rectangle in pixels.
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub struct Rect {
    /// Left X coordinate.
    pub x: u32,
    /// Top Y coordinate.
    pub y: u32,
    /// Width in pixels.
    pub w: u32,
    /// Height in pixels.
    pub h: u32,
}

/// Canonical mode selection passed to [`DcpDisplay::modeset`].
#[derive(Copy, Clone, Default, Eq, PartialEq, Debug)]
pub struct ModeSelection {
    /// Firmware timing mode ID.
    pub timing_mode_id: u32,
    /// Firmware color mode ID.
    pub color_mode_id: u32,
    /// Optional bootstrap color mode ID (for 26.6 two-step modeset).
    pub bootstrap_color_mode_id: Option<u32>,
    /// Whether this timing mode is VRR-capable.
    pub mode_vrr: bool,
    /// Whether userspace requested VRR on this commit.
    pub vrr_requested: bool,
    /// Minimum VRR interval / rate metadata.
    pub min_vrr: u32,
    /// Maximum VRR interval / rate metadata.
    pub max_vrr: u32,
}

/// Semantic display events pushed from DCP backends to the DRM layer.
pub trait DisplayEvents: Send + Sync {
    /// Display hotplug state changed.
    fn on_hotplug(&self, connected: bool);
    /// Swap completed / vblank tick arrived.
    fn on_swap_complete(&self, swap_id: u32, timestamp_ns: u64);
    /// Backlight service became available.
    fn on_backlight_ready(&self);
}

/// Core display backend trait consumed by DRM/KMS.
pub trait DcpDisplay: Send + Sync {
    /// Returns current per-instance capabilities.
    fn caps(&self) -> DisplayCaps;
    /// Powers display pipeline on.
    fn power_on(&self) -> Result;
    /// Powers display pipeline off.
    fn power_off(&self) -> Result;
    /// Programs timing and color mode.
    fn modeset(&self, mode: &ModeSelection) -> Result;
    /// Enables or disables CRC reporting.
    fn set_crc(&self, enabled: bool) -> Result;
    /// Shuts down IOMFB cleanly.
    fn shutdown(&self);
}

/// Backlight backend trait consumed by the Linux backlight driver.
pub trait DcpBacklight: Send + Sync {
    /// Returns the backlight encoding/commit model for this panel.
    fn model(&self) -> BacklightModel;
    /// Returns maximum panel brightness in nits.
    fn max_nits(&self) -> u32;
    /// Returns current brightness (requested or firmware actual telemetry).
    fn get_nits(&self) -> u32;
    /// Stages a new requested brightness level.
    fn set_nits(&self, nits: u32) -> Result;
}

/// DisplayPort / HDMI audio backend trait consumed by ALSA (`audio.c`).
pub trait DcpAudio: Send + Sync {
    /// Returns the ALSA link lifecycle policy for this chip.
    fn link_model(&self) -> AudioLinkModel;
    /// Prepares the AV audio service with a 24-byte sound cookie.
    fn prepare(&self, cookie: &[u8; 24]) -> Result;
    /// Starts the audio link.
    fn start_link(&self, cookie: &[u8; 24]) -> Result;
    /// Stops the audio link.
    fn stop_link(&self) -> Result;
    /// Unprepares the audio link.
    fn unprepare(&self) -> Result;
    /// Closes AV binding around DPA power transitions (no-op on older chips).
    fn close_for_power_transition(&self) -> Result {
        Ok(())
    }
    /// Reopens AV binding after DPA power transitions (no-op on older chips).
    fn open_after_power_transition(&self) -> Result {
        Ok(())
    }
}

/// DisplayPort TX / Type-C link backend trait consumed by `typec.c` / connector.
pub trait DcpDptx: Send + Sync {
    /// Connects external DP port `port`.
    fn connect(&self, port: u32) -> Result;
    /// Disconnects external DP port `port`.
    fn disconnect(&self, port: u32) -> Result;
    /// Updates HPD state on `port`.
    fn set_hpd(&self, port: u32, asserted: bool) -> Result;
    /// Signals a short HPD IRQ pulse on `port`.
    fn hpd_irq(&self, port: u32) -> Result;
    /// Releases display ownership on `port`.
    fn release(&self, port: u32) -> Result;
}

/// Option-2 handle bundle returned by each chip's probe function.
///
/// All `Some(...)` handles share the same underlying `Arc<ChipDcp>` allocation.
pub struct DcpDevice {
    /// Core display interface (always present).
    pub display: Arc<dyn DcpDisplay>,
    /// Internal panel backlight interface, if present.
    pub backlight: Option<Arc<dyn DcpBacklight>>,
    /// External DP/HDMI audio interface, if supported.
    pub audio: Option<Arc<dyn DcpAudio>>,
    /// External DPTX / Type-C link interface, if present.
    pub dptx: Option<Arc<dyn DcpDptx>>,
}
