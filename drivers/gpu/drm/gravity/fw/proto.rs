// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Named firmware protocol constants, opcodes, channel layouts, and limits.
//!
//! This module exists to keep the entire AGX firmware protocol readable and
//! self-documenting for upstream reviewers: every RTKit endpoint, doorbell
//! command ID, work-ring opcode, control-channel command, RX report kind, and
//! hardware ring/namespace limit is given a clear symbolic name.

#![expect(dead_code)]

/// RTKit application endpoints exposed by the GPU ASC coprocessor(s).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum RtkitEndpoint {
    /// Firmware initialization & async event notification endpoint.
    Firmware = 0x20,
    /// Host-to-firmware channel doorbell & control-start endpoint.
    Doorbell = 0x21,
}

/// Message types sent by the host on [`RtkitEndpoint::Firmware`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u16)]
pub(crate) enum FwHostOpcode {
    /// Publish the root `InitData` virtual address to start firmware init.
    ///
    /// Wire encoding: `(0x0081 << 48) | (root_va & INITDATA_VA_MASK)`.
    PublishInitData = 0x0081,
}

/// Mask of the 44-bit firmware VA payload carried in [`FwHostOpcode::PublishInitData`].
pub(crate) const INITDATA_VA_MASK: u64 = (1u64 << 44) - 1;

/// Build the 64-bit RTKit message to publish the root `InitData` VA on
/// [`RtkitEndpoint::Firmware`].
#[inline]
pub(crate) const fn encode_publish_initdata(root_va: u64) -> u64 {
    ((FwHostOpcode::PublishInitData as u64) << 48) | (root_va & INITDATA_VA_MASK)
}

/// Message types received from firmware on [`RtkitEndpoint::Firmware`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u16)]
pub(crate) enum FwReplyOpcode {
    /// Firmware acknowledged the published `InitData` graph and is ready for
    /// control-channel startup.
    InitDataAck = 0x0009,
    /// Asynchronous notification indicating one or more RX rings have new
    /// reports or completion updates ready to drain.
    Notify = 0x0042,
}

impl FwReplyOpcode {
    /// Decode the 16-bit reply opcode from a raw 64-bit RTKit message.
    #[inline]
    pub(crate) const fn from_msg(msg: u64) -> Option<Self> {
        match ((msg >> 48) & 0xffff) as u16 {
            0x0009 => Some(Self::InitDataAck),
            0x0042 => Some(Self::Notify),
            _ => None,
        }
    }
}

/// GPU pipeline execution stage (3 stages per priority level).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Stage {
    /// Vertex / Tiling Accelerator (TA) stage.
    Tiling = 0,
    /// Fragment / 3D Rasterizer (FR) stage.
    Fragment = 1,
    /// Compute Data Master (CL / CDM) stage.
    Compute = 2,
}

/// Outer TX channel scheduling priority level (`0..=3`, 4 priority bands).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum QueuePriority {
    /// Highest / real-time priority band.
    Realtime = 0,
    /// High priority band.
    High = 1,
    /// Normal / default priority band (used by ordinary compute & render).
    Normal = 2,
    /// Background / low priority band.
    Background = 3,
}

impl QueuePriority {
    /// Decode a raw numeric priority level (`0..=3`).
    #[inline]
    pub(crate) const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Realtime),
            1 => Some(Self::High),
            2 => Some(Self::Normal),
            3 => Some(Self::Background),
            _ => None,
        }
    }
}

/// Outer firmware ring channel index (`0..17`).
///
/// Channels `0..12` are the 12 work-submission TX rings (`4 priorities x 3
/// stages`), channel `12` is the serialized host-to-firmware control TX ring,
/// and channels `13..16` are firmware-to-host RX/telemetry rings.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(usize)]
pub(crate) enum ChannelIndex {
    TilingRealtime = 0,
    FragmentRealtime = 1,
    ComputeRealtime = 2,
    TilingHigh = 3,
    FragmentHigh = 4,
    ComputeHigh = 5,
    TilingNormal = 6,
    FragmentNormal = 7,
    ComputeNormal = 8,
    TilingBackground = 9,
    FragmentBackground = 10,
    ComputeBackground = 11,
    /// Serialized host-to-firmware control channel.
    Control = 12,
    /// Primary firmware-to-host event/report RX ring (progress, growth, OOM,
    /// operand-pool receipts, fatal timeouts).
    EventRx = 13,
    /// Secondary firmware-to-host trace/telemetry RX ring (credits must be
    /// returned promptly to avoid firmware TX stalls).
    TraceRx = 14,
    /// Firmware fault/statistics ring slot.
    FaultStats = 15,
    /// Reserved / unused channel table slot.
    Reserved = 16,
}

impl ChannelIndex {
    /// Total number of channel entries in `MainConfig`.
    pub(crate) const COUNT: usize = 17;

    /// Number of work-submission TX channels (`4 priorities x 3 stages`).
    pub(crate) const WORK_TX_COUNT: usize = 12;

    /// Compute the work TX channel index for a `(priority, stage)` pair.
    #[inline]
    pub(crate) const fn for_work(priority: QueuePriority, stage: Stage) -> usize {
        (priority as usize) * 3 + (stage as usize)
    }
}

/// Doorbell message opcodes sent by the host on [`RtkitEndpoint::Doorbell`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u16)]
pub(crate) enum DoorbellOpcode {
    /// Kick a work TX ring or the control TX ring after advancing its producer.
    KickChannel = 0x0083,
    /// Activate/configure the control channel during cold boot.
    ConfigureChannel = 0x0084,
    /// Signal firmware to start control-channel processing (sent to primary
    /// and secondary ASCs after `InitDataAck`).
    StartControl = 0x0089,
}

/// Payload ID for kicking [`ChannelIndex::Control`] via [`DoorbellOpcode::KickChannel`].
pub(crate) const DOORBELL_CONTROL_KICK_ID: u64 = 0x10;

/// Payload ID written with [`DoorbellOpcode::ConfigureChannel`] after startup
/// status configuration to enable command processing.
pub(crate) const DOORBELL_ENABLE_PROCESSING_ID: u64 = 0x11;

/// Encode a doorbell kick message for a work TX channel `(priority, stage)`.
///
/// Wire encoding: `(0x0083 << 48) | ((priority << 2) | stage)`.
/// For example, `(QueuePriority::Normal, Stage::Compute)` encodes to
/// `0x0083_0000_0000_000a`.
#[inline]
pub(crate) const fn encode_work_kick(priority: QueuePriority, stage: Stage) -> u64 {
    ((DoorbellOpcode::KickChannel as u64) << 48) | (((priority as u64) << 2) | (stage as u64))
}

/// Encode a doorbell kick message for [`ChannelIndex::Control`].
#[inline]
pub(crate) const fn encode_control_kick() -> u64 {
    ((DoorbellOpcode::KickChannel as u64) << 48) | DOORBELL_CONTROL_KICK_ID
}

/// Encode the [`DoorbellOpcode::StartControl`] boot message.
#[inline]
pub(crate) const fn encode_start_control() -> u64 {
    (DoorbellOpcode::StartControl as u64) << 48
}

/// Encode the [`DoorbellOpcode::ConfigureChannel`] boot enable message.
#[inline]
pub(crate) const fn encode_enable_processing() -> u64 {
    ((DoorbellOpcode::ConfigureChannel as u64) << 48) | DOORBELL_ENABLE_PROCESSING_ID
}

/// Opcodes for items placed in a per-queue inner work ring.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub(crate) enum WorkOpcode {
    /// Vertex / Tiling Accelerator (TA) descriptor.
    RunTiling = 0x00,
    /// Fragment / 3D Rasterizer (FR) descriptor.
    RunFragment = 0x01,
    /// Compute Data Master (CDM) descriptor.
    RunCompute = 0x03,
    /// Cross-queue / intra-queue stamp wait barrier.
    WaitBarrier = 0x04,
    /// Direct-mode completion event signal (used on `G17P`/`G17G`).
    EventSignal = 0x0e,
    /// Per-work scheduling & context wrapper (`WorkWrapper`, `0xc0` bytes).
    WorkWrapper = 0x0f,
    /// Wrapped-mode end-of-submission marker (used on `G16S`/`G16C`).
    EndMarker = 0x10,
}

/// Opcodes for serialized host-to-firmware commands on [`ChannelIndex::Control`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub(crate) enum ControlOpcode {
    /// Reply granting additional Parameter Buffer / TVB blocks after
    /// [`RxReportKind::TvbGrowthRequest`].
    TvbGrowthReply = 0x08,
    /// Reply acknowledging Parameter Buffer OOM after
    /// [`RxReportKind::TvbOutOfMemory`].
    TvbOomReply = 0x09,
    /// Close and retire a firmware UAT context / ASID slot cleanly.
    CloseContext = 0x14,
    /// Opening handshake message posted on the primary ASC control ring at boot
    /// on macOS 27.3 `G17S` (M5 Pro).
    OpeningPrimaryG17S = 0x15,
    /// Opening handshake message posted on the primary ASC control ring at boot.
    OpeningPrimary = 0x16,
    /// Per-engine maintenance / post-cleanup synchronization message.
    EngineMaintenance = 0x1b,
    /// Register or expand a per-VM shader operand pool (`FList`).
    RegisterOperandPool = 0x20,
    /// Opening handshake message posted on the secondary ASC control ring at
    /// boot (dual-ASC chips: `G17P`, `G17G`).
    OpeningSecondary = 0x2a,
    /// Periodic firmware lifetime / housekeeping tick.
    LifetimeTick = 0x2e,
}

/// Report kinds emitted by firmware on [`ChannelIndex::EventRx`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub(crate) enum RxReportKind {
    /// Non-blocking completion / progress hint for a submitted work item.
    Progress = 1,
    /// Fatal GPU hang / command timeout report.
    Timeout = 4,
    /// Mid-render request to allocate and bind additional TVB/PB blocks.
    TvbGrowthRequest = 6,
    /// Mid-render Parameter Buffer out-of-memory notification.
    TvbOutOfMemory = 7,
    /// Receipt acknowledging a [`ControlOpcode::RegisterOperandPool`] request.
    OperandPoolReceipt = 13,
}

impl RxReportKind {
    /// Decode a raw 32-bit report kind from an RX ring entry header.
    #[inline]
    pub(crate) const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            1 => Some(Self::Progress),
            4 => Some(Self::Timeout),
            6 => Some(Self::TvbGrowthRequest),
            7 => Some(Self::TvbOutOfMemory),
            13 => Some(Self::OperandPoolReceipt),
            _ => None,
        }
    }
}

/// Firmware address-space layout and ring/pool geometry constants shared across
/// scheduled-family Apple AGX GPUs (`G16S`/`G16C`/`G17P`/`G17G`).
pub(crate) mod layout {
    /// Base firmware virtual address for the shared kernel-managed VA window.
    pub(crate) const FW_VA_BASE: u64 = 0xffff_fc20_0000_0000;

    /// Base of the 64 GiB dynamic firmware descriptor arena (`31-bit / 32`
    /// hardware register-locator reach).
    pub(crate) const FW_DESCRIPTOR_WINDOW_BASE: u64 = 0xffff_fc20_c001_8000;

    /// Size of the dynamic firmware descriptor arena (64 GiB).
    pub(crate) const FW_DESCRIPTOR_WINDOW_SIZE: u64 = 1u64 << 36;

    /// Byte offset between the primary ASC L0 page table and the mirrored
    /// secondary ASC L0 page table inside the `"pagetables"` carveout on
    /// dual-ASC chips (`G17P`, `G17G`).
    pub(crate) const SECONDARY_L0_OFFSET: u64 = 0x4_0000;

    /// Fixed Unified Shader Core (USC) executable aperture base (`1 << 40`).
    pub(crate) const USC_EXEC_BASE: u64 = 1u64 << 40;

    /// Number of entries in each outer TX/RX channel ring.
    pub(crate) const OUTER_RING_SLOTS: usize = 256;

    /// Byte stride of one outer work-TX channel notice (`RingSlot`).
    pub(crate) const OUTER_TX_ENTRY_SIZE: usize = 0x18;

    /// Byte stride of one control-channel entry on [`super::ChannelIndex::Control`].
    pub(crate) const CONTROL_ENTRY_SIZE: usize = 0x40;

    /// Byte stride of one firmware-to-host RX event report on
    /// [`super::ChannelIndex::EventRx`].
    pub(crate) const RX_REPORT_ENTRY_SIZE: usize = 0x48;

    /// Offset of the firmware-owned producer cursor inside an RX channel state
    /// block (host consumer is at offset `0`).
    pub(crate) const RX_STATE_PRODUCER_OFFSET: usize = 0x20;

    /// Inner per-queue work-pointer ring capacity (1280 items, `0x500` slots).
    pub(crate) const INNER_RING_CAPACITY: u32 = 0x500;

    /// Number of per-queue `WorkRecord` (`0x200`-byte) slots in the circular
    /// context scratch array.
    pub(crate) const WORK_RECORD_SLOTS: usize = 256;

    /// Byte size of one `WorkRecord` entry.
    pub(crate) const WORK_RECORD_SIZE: usize = 0x200;

    /// Number of hardware event grids (`0..128`).
    pub(crate) const MAX_EVENT_GRIDS: usize = 128;

    /// Maximum 30-bit work generation ordinal before wrap (all-ones reserved).
    pub(crate) const MAX_WORK_GENERATION: u32 = (1u32 << 30) - 1;

    /// Maximum dynamic Parameter Buffer manager slots in the 16 KiB `regions[2]`
    /// table (`16384 / 16 = 1024`).
    pub(crate) const MAX_PB_SLOTS: usize = 1024;

    /// Maximum operand dispatch bank IDs (`0..512`).
    pub(crate) const MAX_OPERAND_BANKS: usize = 512;

    /// Driver backpressure limit on simultaneously in-flight works per lane.
    pub(crate) const MAX_INFLIGHT_PER_LANE: usize = 64;

    /// Number of rotating tilemap/heapmeta scratch slots per render geometry.
    pub(crate) const RENDER_SCRATCH_SLOTS: usize = 64;

    /// Maximum cross-queue hardware dependency waits encoded in one `WorkRecord`.
    pub(crate) const MAX_WORK_DEPS: usize = 4;

    /// `ComputeScheduler` control word at `+0x10` enabling hardware scheduling.
    pub(crate) const COMPUTE_SCHEDULER_ENABLE: u32 = 0x50;

    /// Hardware timer tick frequency shared by GPU timestamps & AIC (24 MHz).
    pub(crate) const HARDWARE_TIMER_HZ: u64 = 24_000_000;
}

/// Host-to-firmware boot handoff record constants written into the `"handoff"`
/// reserved memory region prior to publishing `InitData`.
pub(crate) mod handoff {
    /// Offset of the 64-bit host handoff magic value.
    pub(crate) const HOST_MAGIC_OFFSET: usize = 0x00;
    /// Offset of the 32-bit handoff context word.
    pub(crate) const CONTEXT_OFFSET: usize = 0x08;
    /// Offset of the 8-bit host-ready flag.
    pub(crate) const FLAG_OFFSET: usize = 0x0c;

    /// Verified host handoff magic written by macOS 26.6.2 / Gravity bringup
    /// on `G17P`.
    pub(crate) const HOST_MAGIC_G17P: u64 = 0x0000_0002_0000_0001;
    /// Verified handoff context value on `G17P`.
    pub(crate) const CONTEXT_VALUE_G17P: u32 = 0x0000_0001;
    /// Verified host-ready flag on `G17P`.
    pub(crate) const FLAG_READY: u8 = 1;
}
