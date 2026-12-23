// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Complete Rust IOMFB protocol engine — replaces `iomfb_template.{c,h}` and
//! all per-version `iomfb_v*.{c,h}` files across M1/M2, M4/M4 Pro/M4 Max,
//! A18 Pro (Neo), and M5 (27.3.0).

#![allow(missing_docs)]

use core::ffi::{c_char, c_int, c_void};
use core::mem::{offset_of, size_of};
use core::ptr;
use core::slice;

use kernel::prelude::*;

use crate::common::modes::fixed_presentation_deadline;
use crate::hw::a18_pro;
use crate::hw::m1::wire as m1_wire;
use crate::hw::m4;
use crate::hw::m5;
use crate::hw::wire_common::*;
use crate::hw::ChipProfile;
use crate::iface::{PowerTransition, RefreshIntervals};
use crate::iomfb_host::*;
use crate::iomfb_rpc::{
    resolve_rx_ack, CallbackAction, CallbackEntry, CallFrame, ChannelStack,
    ContextId, IomfbRtkitMsg, PacketHeader, RpcQuirks, MAX_CALL_DEPTH, PACKET_ALIGNMENT,
    SHMEM_SIZE,
};
use crate::iomfb_tables::{methods_for_chip, register_chip_callbacks, MethodSpec, MethodTable};
use crate::wire::{reverse_tag, ClientToken, Le32, Le64, WireRead, WireWrite};

const IOMFB_SET_BACKGROUND: u32 = 1u32 << 31;
const IOMFBPARAM_ADAPTIVE_SYNC: u32 = 14;
const DRM_MODE_CONNECTOR_EDP: u32 = 14;
const DCP_COLORSPACE_BG_SRGB: u8 = 0;
const DCP_COLORSPACE_NATIVE: u8 = 12;
const MAX_SWAP_BUF: usize = 8192; // >= sizeof(m5::wire::SwapSubmitReq) == 0x1e80 (7808)
const _: () = assert!(size_of::<m5::wire::SwapSubmitReq>() <= MAX_SWAP_BUF);
const _: () = assert!(size_of::<m4::wire::SwapSubmitReq>() <= MAX_SWAP_BUF);
const _: () = assert!(size_of::<a18_pro::wire::SwapSubmitReq>() <= MAX_SWAP_BUF);
const _: () = assert!(size_of::<m1_wire::SwapSubmitReqV14>() <= MAX_SWAP_BUF);

/// Typed Rust continuation stored per in-flight RPC call frame (replaces raw C
/// `dcp_callback_t` function pointers and `void *cookie` casts).
#[derive(Copy, Clone)]
pub enum Continuation {
    None,
    /// Complete a wait cookie on ACK (optionally parsing a u32 status word).
    CompleteWait {
        cookie: *mut c_void,
        read_u32_status: bool,
    },
    /// Startup chain (`start_signal` -> `get_color_remap_mode` -> ... -> `is_main_display`).
    M5StartAfterFirstClient,
    DcpStarted,
    Init1,
    Init2,
    InitNotificationsDone,
    Init3,
    ResIsMainDisplay,
    /// Nested `Dxxx` boot / PMU / backlight / Neo DFB callbacks that ACK `DCP_CONTEXT_CB` on finish.
    AckCbOnFinish { write_true_to_parent: bool },
    NeoDfbUpdated,
    Boot1_5,
    Boot2,
    Boot3,
    Boot4,
    Boot5,
    NeoPanelDfbCompressionDone,
    NeoPanelDfbInfoDone,
    NeoPanelConfigQueryDone,
    NeoPanelFrameQueried,
    NeoPanelFrameWritten,
    NeoPanelFrameProgrammed,
    /// Power-on state machine.
    PowerOnLegacyAfterDisplay { cookie: *mut c_void },
    PowerOnLegacyAfterParam { cookie: *mut c_void },
    PowerOnNeoInitialSelected { cookie: *mut c_void },
    PowerOnNeoNormalModeApplied { cookie: *mut c_void },
    PowerOnAfterPrepareWake { cookie: *mut c_void },
    PowerOnNeoStatus1 { cookie: *mut c_void },
    PowerOnNeoFirstClientOpened { cookie: *mut c_void },
    PowerOnNeoFinished { cookie: *mut c_void },
    PowerOnNeoStatus2 { cookie: *mut c_void },
    PowerOnAfterFirstClient { cookie: *mut c_void },
    PowerOnAfterFinishWake { cookie: *mut c_void },
    PowerOnAfterMainDisplay { cookie: *mut c_void },
    PowerOnAfterSetPowerState { cookie: *mut c_void },
    PowerOnV26AfterDisplay { cookie: *mut c_void },
    /// Neo A476 -> A478 preflight helper.
    NeoPreflightWritten {
        cookie: *mut c_void,
        is_poweron: bool,
    },
    NeoPreflightChecked {
        cookie: *mut c_void,
        is_poweron: bool,
    },
    /// Power-off / sleep state machine.
    PowerOffLegacyAfterAbort { cookie: *mut c_void },
    PowerOffLegacyAfterLastClient { cookie: *mut c_void },
    PowerOffV26AfterPrepare { cookie: *mut c_void },
    PowerOffNeoStatus1 { cookie: *mut c_void },
    PowerOffNeoStatus2 { cookie: *mut c_void },
    PowerOffAfterMainDisplay { cookie: *mut c_void },
    SleepAfterAbort { cookie: *mut c_void },
    SleepAfterLastClient { cookie: *mut c_void },
    /// Modeset state machine.
    ModesetBootstrapInfo {
        cookie: *mut c_void,
        bootstrap: SetDigitalOutModeReq,
        actual: SetDigitalOutModeReq,
        set_adaptive_sync: bool,
        adaptive_sync_rate: u32,
    },
    ModesetAfterBootstrap {
        cookie: *mut c_void,
        actual: SetDigitalOutModeReq,
        set_adaptive_sync: bool,
        adaptive_sync_rate: u32,
    },
    ModesetActualInfo {
        cookie: *mut c_void,
        actual: SetDigitalOutModeReq,
        set_adaptive_sync: bool,
        adaptive_sync_rate: u32,
    },
    ModesetAfterAdaptiveSync {
        cookie: *mut c_void,
        actual: SetDigitalOutModeReq,
    },
    ModesetNeoSelected {
        cookie: *mut c_void,
    },
    /// Swap / flush / clear / Neo blank state machine.
    FlushAfterMatrix,
    SwapStartForFlush,
    SwapSubmitForFlush,
    SwapStartForClear { cookie: *mut c_void },
    SwapSubmitForClear { cookie: *mut c_void },
    SwapStartForNeoBlank { cookie: *mut c_void },
    SwapSubmitForNeoBlank { cookie: *mut c_void },
}

/// Complete per-instance Rust IOMFB protocol engine.
pub struct IomfbEngine {
    pub chip: ChipProfile,
    pub host: *mut c_void,
    pub shmem: *mut u8,
    pub methods: &'static MethodTable,
    pub callbacks: &'static [CallbackEntry<IomfbEngine>],
    pub quirks: RpcQuirks,
    pub channels: [ChannelStack; 6],
    pub continuations: [[Continuation; MAX_CALL_DEPTH]; 6],
    pub swap_buf: KBox<[u8; MAX_SWAP_BUF]>,
    pub swap_buf_len: usize,
    pub swap_id_offset: usize,
    pub neo_blank_buf: KBox<[u8; 0xe9c]>,
    pub panel_client_opened: bool,
    pub surfaces_cleared: bool,
    pub warned_busy: bool,
}

// SAFETY: Accessed under Linux RTKit/DRM serialization identical to `struct apple_dcp`.
unsafe impl Send for IomfbEngine {}
unsafe impl Sync for IomfbEngine {}

impl IomfbEngine {
    /// Creates a new Rust IOMFB engine for `chip`, registering its private
    /// `Dxxx` callback dispatch table and `Axxx` method table.
    pub fn new(chip: ChipProfile, host: *mut c_void, shmem: *mut u8) -> Result<KBox<Self>> {
        let swap_buf = KBox::new([0u8; MAX_SWAP_BUF], GFP_KERNEL)?;
        let neo_blank_buf = KBox::new([0u8; 0xe9c], GFP_KERNEL)?;
        let mut engine = KBox::new(
            Self {
                chip,
                host,
                shmem,
                methods: methods_for_chip(chip),
                callbacks: &[],
                quirks: chip.rpc_quirks(),
                channels: [
                    ChannelStack::new(),
                    ChannelStack::new(),
                    ChannelStack::new(),
                    ChannelStack::new(),
                    ChannelStack::new(),
                    ChannelStack::new(),
                ],
                continuations: [[Continuation::None; MAX_CALL_DEPTH]; 6],
                swap_buf,
                swap_buf_len: 0,
                swap_id_offset: 0,
                neo_blank_buf,
                panel_client_opened: false,
                surfaces_cleared: false,
                warned_busy: false,
            },
            GFP_KERNEL,
        )?;
        engine.register_dispatch_table(register_chip_callbacks(chip));
        Ok(engine)
    }

    /// Registers this chip backend's internal `Dxxx` callback dispatch table.
    pub fn register_dispatch_table(&mut self, table: &'static [CallbackEntry<Self>]) {
        self.callbacks = table;
    }

    /// Queries the host `struct apple_dcp` snapshot.
    #[inline]
    pub fn host_state(&self) -> HostState {
        let mut st = HostState::default();
        // SAFETY: `self.host` is the owning `struct apple_dcp *`.
        unsafe { dcp_host_get_state(self.host, &mut st) };
        st
    }

    /// Pushes a raw IOMFB outbound RPC packet onto shmem and rings RTKit.
    pub fn push_raw(
        &mut self,
        oob: bool,
        method: MethodSpec,
        in_bytes: &[u8],
        out_len: usize,
        cont: Continuation,
    ) {
        let cmd_ctx = if oob { ContextId::OobCmd } else { ContextId::Cmd };
        let ctx = if self.channels[cmd_ctx.idx()].is_busy() {
            if oob {
                ContextId::OobCb
            } else {
                ContextId::Cb
            }
        } else {
            cmd_ctx
        };
        let Some(tx_base) = ctx.tx_offset() else {
            return;
        };
        let ch = &mut self.channels[ctx.idx()];
        let offset = ch.next_packet_offset();
        let in_len = in_bytes.len();
        let data_len = size_of::<PacketHeader>() + in_len + out_len;
        let aligned_len = (data_len + PACKET_ALIGNMENT - 1) & !(PACKET_ALIGNMENT - 1);
        let end_offset = (offset as usize) + aligned_len;
        if end_offset > 0x8000 {
            return;
        }

        let pkt_start = tx_base + (offset as usize);
        let hdr = PacketHeader {
            tag: reverse_tag(method.tag),
            in_len: Le32::new(in_len as u32),
            out_len: Le32::new(out_len as u32),
        };
        let in_start = pkt_start + size_of::<PacketHeader>();
        let out_start = in_start + in_len;

        // SAFETY: `self.shmem` is a valid `SHMEM_SIZE` buffer and bounds are checked above.
        unsafe {
            let shmem = slice::from_raw_parts_mut(self.shmem, SHMEM_SIZE);
            let _ = hdr.write_to_slice(&mut shmem[pkt_start..in_start]);
            if in_len > 0 {
                shmem[in_start..out_start].copy_from_slice(in_bytes);
            }
            if out_len > 0 {
                shmem[out_start..out_start + out_len].fill(0);
            }
        }

        let frame = CallFrame {
            name: method.name,
            tag: method.tag,
            end_offset: end_offset as u16,
            output_shmem_offset: out_start,
            expected_out_len: out_len,
        };
        let Ok(depth) = ch.push(frame) else {
            return;
        };
        self.continuations[ctx.idx()][depth as usize] = cont;

        // SAFETY: Method tag and NUL-terminated C name come from static tables.
        unsafe {
            dcp_host_trace_push(
                self.host,
                method.tag.as_ptr().cast::<c_char>(),
                method.c_name.as_ptr().cast::<c_char>(),
                ctx as u32,
                offset,
                depth,
            );
            dcp_host_dma_wmb();
            dcp_host_send_rtkit(
                self.host,
                IomfbRtkitMsg::encode_msg(ctx, data_len as u32, offset),
            );
        }
    }

    /// Pushes a typed `WireWrite` request payload.
    pub fn push_typed<Req: WireWrite>(
        &mut self,
        oob: bool,
        method: MethodSpec,
        req: &Req,
        out_len: usize,
        cont: Continuation,
    ) {
        let mut buf = [0u8; 128];
        let len = size_of::<Req>();
        if len <= buf.len() {
            let _ = req.write_to_slice(&mut buf[..len]);
            self.push_raw(oob, method, &buf[..len], out_len, cont);
        } else {
            // SAFETY: `req` is `WireWrite`, all bytes initialized.
            let raw = unsafe { slice::from_raw_parts((req as *const Req).cast::<u8>(), len) };
            self.push_raw(oob, method, raw, out_len, cont);
        }
    }

    /// Sends an ACK on `ctx`, popping its frame and ordering DMA visibility.
    pub fn ack(&mut self, ctx: ContextId) {
        let _ = self.channels[ctx.idx()].pop();
        // SAFETY: Publish output buffer before mailbox notification.
        unsafe {
            dcp_host_dma_wmb();
            dcp_host_send_rtkit(self.host, IomfbRtkitMsg::encode_ack(ctx));
        }
    }

    /// Writes `u8(val)` into the parent callback frame's output buffer on `CB`.
    pub fn write_cb_parent_u8(&mut self, val: u8) {
        let depth = self.channels[ContextId::Cb.idx()].depth();
        if depth == 0 {
            return;
        }
        let frames = self.channels[ContextId::Cb.idx()].active_frames();
        let out_off = frames[(depth - 1) as usize].output_shmem_offset;
        if out_off < SHMEM_SIZE {
            // SAFETY: `out_off < SHMEM_SIZE` verified above.
            unsafe {
                *self.shmem.add(out_off) = val;
            }
        }
    }

    /// Encodes a boolean argument according to the active chip ABI.
    fn push_bool_method(&mut self, oob: bool, method: MethodSpec, val: bool, out_len: usize, cont: Continuation) {
        match self.chip {
            ChipProfile::M1V12_3 | ChipProfile::M1V13_5 | ChipProfile::M1V14_7 => {
                let arg = Le32::new(if val { 1 } else { 0 });
                self.push_typed(oob, method, &arg, out_len, cont);
            }
            ChipProfile::M4 | ChipProfile::M4Max | ChipProfile::A18Pro => {
                let arg = BoolArgV26::new(val);
                self.push_typed(oob, method, &arg, out_len, cont);
            }
            ChipProfile::M5 => {
                let arg = m5::wire::BoolArgM5::new(val);
                self.push_typed(oob, method, &arg, out_len, cont);
            }
        }
    }

    /// Pushes `set_power_state` using the chip's wire encoding.
    fn push_set_power_state(
        &mut self,
        oob: bool,
        state: u64,
        transition: PowerTransition,
        cont: Continuation,
    ) {
        let m = self.methods.set_power_state;
        match self.chip {
            ChipProfile::M1V12_3 | ChipProfile::M1V13_5 | ChipProfile::M1V14_7 => {
                let flag = if matches!(transition, PowerTransition::None) { 0 } else { 1 };
                let req = SetPowerStateReqLegacy {
                    state: Le64::new(state),
                    unkbool: flag,
                    unkint_null: flag,
                    padding: [0; 2],
                };
                self.push_typed(oob, m, &req, size_of::<SetPowerStateResp>(), cont);
            }
            ChipProfile::M4 | ChipProfile::M4Max | ChipProfile::A18Pro => {
                let req = m4::build_power_state_req(state, transition);
                self.push_typed(oob, m, &req, size_of::<SetPowerStateResp>(), cont);
            }
            ChipProfile::M5 => {
                let req = m5::build_power_state_req(state, transition);
                self.push_typed(oob, m, &req, size_of::<SetPowerStateResp>(), cont);
            }
        }
    }

    /// Pushes `swap_start` using the chip's wire encoding and opaque `ClientToken`.
    fn push_swap_start(&mut self, cont: Continuation) {
        let m = self.methods.swap_start;
        let idx = self.host_state().index;
        match self.chip {
            ChipProfile::M1V12_3 | ChipProfile::M1V13_5 | ChipProfile::M1V14_7 => {
                let req = m1_wire::SwapStartReq::default();
                self.push_typed(false, m, &req, size_of::<m1_wire::SwapStartResp>(), cont);
            }
            ChipProfile::M4 | ChipProfile::M4Max | ChipProfile::A18Pro => {
                let req = SwapStartReqV26 {
                    swap_id: Le32::new(0),
                    client: Le64::new(ClientToken::for_instance(idx).raw()),
                    swap_id_null: 0,
                    padding: [0xaa, 0xaa, 0xaa],
                };
                self.push_typed(false, m, &req, size_of::<SwapStartRespV26>(), cont);
            }
            ChipProfile::M5 => {
                let req = SwapStartReqV26 {
                    swap_id: Le32::new(0),
                    client: Le64::new(ClientToken::for_instance(idx).raw()),
                    swap_id_null: 0,
                    padding: [0; 3],
                };
                self.push_typed(false, m, &req, size_of::<SwapStartRespV26>(), cont);
            }
        }
    }

    /// Pushes `abort_swaps_dcp` using the chip's wire encoding.
    fn push_abort_swaps(&mut self, cont: Continuation) {
        let Some(m) = self.methods.abort_swaps else {
            self.run_continuation(cont, &[]);
            return;
        };
        let idx = self.host_state().index;
        if self.chip.is_v26_6_plus() {
            let req = AbortSwapsReqV26 {
                client: Le64::new(ClientToken::for_instance(idx).raw()),
            };
            self.push_typed(false, m, &req, 4, cont);
        } else {
            let mut req = AbortSwapsReqLegacy::default();
            req.client.flag2 = 1;
            self.push_typed(false, m, &req, size_of::<AbortSwapsRespLegacy>(), cont);
        }
    }

    fn swap_submit_resp_len(&self) -> usize {
        match self.chip {
            ChipProfile::M1V12_3 => size_of::<m1_wire::SwapSubmitRespV12>(),
            _ => size_of::<SwapSubmitRespV26>(),
        }
    }

    fn parse_swap_submit_ret(&self, out: &[u8]) -> u32 {
        match self.chip {
            ChipProfile::M1V12_3 => m1_wire::SwapSubmitRespV12::read_from_slice(out)
                .map(|r| r.ret.get())
                .unwrap_or(1),
            _ => SwapSubmitRespV26::read_from_slice(out)
                .map(|r| r.ret.get())
                .unwrap_or(1),
        }
    }

    fn parse_swap_start_id(&self, out: &[u8]) -> (u32, u32) {
        if self.chip.is_v26_6_plus() {
            SwapStartRespV26::read_from_slice(out)
                .map(|r| (r.swap_id.get(), r.ret.get()))
                .unwrap_or((0, 1))
        } else {
            m1_wire::SwapStartResp::read_from_slice(out)
                .map(|r| (r.swap_id.get(), r.ret.get()))
                .unwrap_or((0, 1))
        }
    }

    fn push_first_client_open(&mut self, cont: Continuation) {
        let out_len = if matches!(self.chip, ChipProfile::M5) { 4 } else { 0 };
        self.push_raw(false, self.methods.first_client_open, &[], out_len, cont);
    }

    fn push_prepare_wake(&mut self, cont: Continuation) {
        let Some(m) = self.methods.prepare_wake else {
            return;
        };
        let req = [0u8, 0, 0, 0, 0, 0xaa, 0xaa, 0xaa];
        self.push_raw(false, m, &req, 8, cont);
    }

    fn push_get_mode_info(&mut self, mode: SetDigitalOutModeReq, cont: Continuation) {
        let Some(m) = self.methods.get_mode_info else {
            return;
        };
        let st = self.host_state();
        let fill = if st.is_t8132 { 0xaa } else { 0 };
        let mut req = GetModeInfoReqV26 {
            mode: [0; 0x64],
            mode_null: 0,
            padding0: [fill; 3],
            opaque: Le64::new(if st.is_t8132 { 0xaaaa_aaaa_aaaa_aaaa } else { 0 }),
            timing_mode_id: mode.timing_mode_id,
            color_mode_id: mode.color_mode_id,
            result_null: 0,
            padding1: [0; 3],
        };
        if st.is_t8132 {
            req.mode = [0; 0x64];
        }
        self.push_typed(false, m, &req, size_of::<GetModeInfoRespV26>(), cont);
    }

    fn push_neo_preflight(&mut self, cookie: *mut c_void, is_poweron: bool) {
        let policy = Le32::new(1);
        let m = MethodSpec {
            tag: *b"A476",
            name: "IOMFB::panel_preflight_write",
            c_name: b"dcpep_panel_a476\0",
        };
        self.push_typed(
            false,
            m,
            &policy,
            0,
            Continuation::NeoPreflightWritten { cookie, is_poweron },
        );
    }

    /// Top-level RTKit message receiver for `IOMFB_ENDPOINT` (`0x37`).
    pub fn recv_msg(&mut self, raw: u64) {
        let Ok(msg) = IomfbRtkitMsg::decode(raw) else {
            return;
        };
        match msg {
            IomfbRtkitMsg::Initialized => self.start(),
            IomfbRtkitMsg::Rpc {
                ctx,
                offset,
                length,
                ack,
            } => {
                // SAFETY: Pair with firmware's mailbox notification before reading WC shmem.
                unsafe { dcp_host_dma_rmb() };
                if ack {
                    self.handle_ack(ctx, offset, length);
                } else {
                    self.handle_callback(ctx, offset, length);
                }
            }
        }
    }

    /// Starts IOMFB once firmware signals `IOMFB_MESSAGE_TYPE_INITIALIZED`.
    pub fn start(&mut self) {
        if matches!(self.chip, ChipProfile::M5) {
            self.push_first_client_open(Continuation::M5StartAfterFirstClient);
        } else {
            self.push_raw(
                false,
                self.methods.start_signal,
                &[],
                4,
                Continuation::DcpStarted,
            );
        }
    }

    fn handle_callback(&mut self, ctx: ContextId, offset: u16, length: u32) {
        // Note: `dispatch_rx_callback` needs `&self` for callback invocation while
        // mutating `shmem` and `channels`. Because `IomfbEngine` callbacks may
        // push nested outbound RPCs via `self`, we validate and look up first,
        // copy `raw_in` out to a scratch buffer (preventing aliasing + TOCTOU!),
        // and then invoke the handler with `&mut self`.
        let pkt = {
            // SAFETY: `self.shmem` is `SHMEM_SIZE` bytes.
            let shmem = unsafe { slice::from_raw_parts(self.shmem, SHMEM_SIZE) };
            match crate::iomfb_rpc::validate_rx_packet(shmem, ctx, offset, length) {
                Ok(p) => p,
                Err(_) => {
                    unsafe { dcp_host_log_rpc_err(self.host, 1, ctx as u32, -1, offset as u32, length) };
                    return;
                }
            }
        };
        let Some(tag) = pkt.cb_tag else {
            unsafe {
                dcp_host_log_rpc_err(
                    self.host,
                    5,
                    ctx as u32,
                    u32::from_le_bytes(pkt.wire_tag) as i32,
                    pkt.in_len as u32,
                    pkt.out_len as u32,
                );
            }
            return;
        };
        let Some(entry) = crate::iomfb_rpc::lookup_callback(self.callbacks, tag) else {
            unsafe {
                dcp_host_log_rpc_err(
                    self.host,
                    2,
                    ctx as u32,
                    tag as i32,
                    pkt.in_len as u32,
                    pkt.out_len as u32,
                );
            }
            return;
        };

        if pkt.out_len > 0 && !self.quirks.preserves_output(tag) {
            // SAFETY: Validated within `SHMEM_SIZE`.
            unsafe {
                ptr::write_bytes(self.shmem.add(pkt.out_offset), 0, pkt.out_len);
            }
        }

        let _ = self.channels[ctx.idx()].push(CallFrame {
            name: entry.name,
            tag: reverse_tag(pkt.wire_tag),
            end_offset: pkt.next_region_offset,
            output_shmem_offset: pkt.out_offset,
            expected_out_len: pkt.out_len,
        });

        // Capture swap_id for A18 Pro D590 BEFORE invoking/ACKing so we never read WC shmem after ACK.
        let neo_swap_ack_id = if matches!(self.chip, ChipProfile::A18Pro) && tag == 590 && pkt.in_len >= 4 {
            // SAFETY: `pkt.in_offset + 4 <= SHMEM_SIZE` validated above.
            let mut b = [0u8; 4];
            unsafe {
                ptr::copy_nonoverlapping(self.shmem.add(pkt.in_offset), b.as_mut_ptr(), 4);
            }
            Some(u32::from_le_bytes(b))
        } else {
            None
        };

        // SAFETY: `raw_in` and `raw_out` are disjoint validated sub-slices of `SHMEM_SIZE`.
        let action = unsafe {
            let raw_in = slice::from_raw_parts(self.shmem.add(pkt.in_offset), pkt.in_len);
            let raw_out = slice::from_raw_parts_mut(self.shmem.add(pkt.out_offset), pkt.out_len);
            (entry.invoke)(self, tag, raw_in, raw_out)
        };

        match action {
            Ok(CallbackAction::AckNow) => {
                self.ack(ctx);
                if let Some(swap_id) = neo_swap_ack_id {
                    // Publish strictly AFTER the callback ACK is queued so a modeset
                    // cannot overtake clear-frame completion.
                    // SAFETY: `self.host` is valid.
                    unsafe {
                        dcp_host_swap_ack_publish(self.host, swap_id);
                    }
                }
            }
            Ok(CallbackAction::DeferAck) => {}
            Err(_) => {
                unsafe {
                    dcp_host_log_rpc_err(
                        self.host,
                        3,
                        ctx as u32,
                        tag as i32,
                        pkt.in_len as u32,
                        pkt.out_len as u32,
                    );
                }
                let _ = self.channels[ctx.idx()].pop();
            }
        }
    }

    fn handle_ack(&mut self, ctx: ContextId, offset: u16, length: u32) {
        let depth_before = self.channels[ctx.idx()].depth();
        if depth_before == 0 {
            return;
        }
        let cont = self.continuations[ctx.idx()][(depth_before - 1) as usize];
        self.continuations[ctx.idx()][(depth_before - 1) as usize] = Continuation::None;

        // Copy reply bytes out of shmem into a local stack buffer before running
        // the continuation (which may push another packet onto the same channel).
        let mut reply_buf = [0u8; 128];
        let reply_len = {
            // SAFETY: `self.shmem` is `SHMEM_SIZE` bytes.
            let shmem = unsafe { slice::from_raw_parts(self.shmem, SHMEM_SIZE) };
            match resolve_rx_ack(self.quirks, shmem, &mut self.channels, ctx, offset, length) {
                Ok((_frame, slice)) => {
                    let n = slice.len().min(reply_buf.len());
                    reply_buf[..n].copy_from_slice(&slice[..n]);
                    n
                }
                Err(_) => {
                    unsafe { dcp_host_log_rpc_err(self.host, 4, ctx as u32, -1, offset as u32, length) };
                    return;
                }
            }
        };
        let out = &reply_buf[..reply_len];
        self.run_continuation(cont, out);
    }

    fn run_continuation(&mut self, cont: Continuation, out: &[u8]) {
        let out_u32 = if out.len() >= 4 {
            u32::from_le_bytes([out[0], out[1], out[2], out[3]])
        } else {
            0
        };

        match cont {
            Continuation::None => {}
            Continuation::CompleteWait {
                cookie,
                read_u32_status,
            } => {
                if !cookie.is_null() {
                    let val = if read_u32_status { out_u32 } else { 0 };
                    // SAFETY: Refcounted wait cookie owned by this continuation.
                    unsafe {
                        dcp_host_wait_complete(cookie, 0, val);
                        dcp_host_wait_put(cookie);
                    }
                }
            }
            Continuation::M5StartAfterFirstClient => {
                self.push_raw(
                    false,
                    self.methods.start_signal,
                    &[],
                    4,
                    Continuation::DcpStarted,
                );
            }
            Continuation::DcpStarted => {
                let req = GetColorRemapModeReq {
                    mode: Le32::new(6),
                    mode_null: 0,
                    padding: [0; 3],
                };
                self.push_typed(
                    false,
                    self.methods.get_color_remap_mode,
                    &req,
                    size_of::<GetColorRemapModeResp>(),
                    Continuation::Init1,
                );
            }
            Continuation::Init1 => {
                let val = Le32::new(0);
                self.push_typed(
                    false,
                    self.methods.enable_video_power_savings,
                    &val,
                    4,
                    Continuation::Init2,
                );
            }
            Continuation::Init2 => {
                if matches!(self.chip, ChipProfile::M5) {
                    self.run_continuation(Continuation::Init3, out);
                    return;
                }
                if matches!(
                    self.chip,
                    ChipProfile::M4 | ChipProfile::M4Max | ChipProfile::A18Pro
                ) {
                    let st = self.host_state();
                    let register_notifs = matches!(self.chip, ChipProfile::M4 | ChipProfile::M4Max)
                        || (matches!(self.chip, ChipProfile::A18Pro) && st.has_panel);
                    if register_notifs {
                        if let Some(m) = self.methods.update_notify_clients {
                            let mut notifs = [0u8; 108];
                            for idx in [6usize, 7, 8, 10, 11, 12, 25, 26] {
                                notifs[idx * 4] = 1;
                            }
                            self.push_raw(
                                false,
                                m,
                                &notifs,
                                0,
                                Continuation::InitNotificationsDone,
                            );
                            return;
                        }
                    }
                }
                self.push_first_client_open(Continuation::Init3);
            }
            Continuation::InitNotificationsDone => {
                let st = self.host_state();
                if matches!(self.chip, ChipProfile::A18Pro) && st.has_panel {
                    self.run_continuation(Continuation::Init3, out);
                } else {
                    self.push_first_client_open(Continuation::Init3);
                }
            }
            Continuation::Init3 => {
                self.push_raw(
                    false,
                    self.methods.is_main_display,
                    &[],
                    4,
                    Continuation::ResIsMainDisplay,
                );
            }
            Continuation::ResIsMainDisplay => {
                let is_main = out_u32 != 0;
                // SAFETY: Notifies host DRM/backlight/start_done completion.
                unsafe {
                    dcp_host_on_started(
                        self.host,
                        is_main,
                        matches!(self.chip, ChipProfile::M5),
                        self.chip.is_v26_6_plus(),
                    );
                }
            }
            Continuation::AckCbOnFinish {
                write_true_to_parent,
            } => {
                if write_true_to_parent {
                    self.write_cb_parent_u8(1);
                }
                self.ack(ContextId::Cb);
            }
            Continuation::NeoDfbUpdated => {
                self.write_cb_parent_u8(if out_u32 != 0 { 1 } else { 0 });
                self.ack(ContextId::Cb);
            }
            Continuation::Boot1_5 => {
                self.push_raw(
                    false,
                    self.methods.create_default_fb,
                    &[],
                    4,
                    Continuation::Boot2,
                );
            }
            Continuation::Boot2 => {
                let st = self.host_state();
                if matches!(self.chip, ChipProfile::A18Pro) && st.has_panel {
                    let req = [0u8, 0, 0, 0, 0, 0xaa, 0xaa, 0xaa];
                    let m = MethodSpec {
                        tag: *b"A035",
                        name: "IOMFB::get_dfb_compression_info",
                        c_name: b"get_dfb_compression_info\0",
                    };
                    self.push_raw(false, m, &req, 8, Continuation::NeoPanelDfbCompressionDone);
                } else {
                    self.push_raw(
                        false,
                        self.methods.setup_video_limits,
                        &[],
                        0,
                        Continuation::Boot3,
                    );
                }
            }
            Continuation::NeoPanelDfbCompressionDone => {
                let mut req = [0u8; 44];
                req[41] = 0xaa;
                req[42] = 0xaa;
                req[43] = 0xaa;
                let m = MethodSpec {
                    tag: *b"A034",
                    name: "IOMFB::get_dfb_info",
                    c_name: b"get_dfb_info\0",
                };
                self.push_raw(false, m, &req, 44, Continuation::NeoPanelDfbInfoDone);
            }
            Continuation::NeoPanelDfbInfoDone => {
                let mut req = [0u8; 12];
                req[10] = 0xaa;
                req[11] = 0xaa;
                let m = MethodSpec {
                    tag: *b"A103",
                    name: "IOMFB::get_config_frame_size",
                    c_name: b"get_config_frame_size\0",
                };
                self.push_raw(false, m, &req, 8, Continuation::NeoPanelConfigQueryDone);
            }
            Continuation::NeoPanelConfigQueryDone => {
                let req = [0u8, 0, 0xaa, 0xaa];
                let m = MethodSpec {
                    tag: *b"A445",
                    name: "IOMFB::get_display_size",
                    c_name: b"get_display_size\0",
                };
                self.push_raw(false, m, &req, 8, Continuation::NeoPanelFrameQueried);
            }
            Continuation::NeoPanelFrameQueried => {
                let mut w = if out.len() >= 4 {
                    u32::from_le_bytes([out[0], out[1], out[2], out[3]])
                } else {
                    0
                };
                let mut h = if out.len() >= 8 {
                    u32::from_le_bytes([out[4], out[5], out[6], out[7]])
                } else {
                    0
                };
                if w == 0 || h == 0 || w > 0xffff || h > 0xffff {
                    // SAFETY: Queries DT simple-framebuffer or sole firmware timing.
                    unsafe {
                        let _ = dcp_host_get_panel_dims(self.host, &mut w, &mut h);
                    }
                }
                if w == 0 || h == 0 || w > 0xffff || h > 0xffff {
                    self.push_raw(
                        false,
                        self.methods.setup_video_limits,
                        &[],
                        0,
                        Continuation::Boot3,
                    );
                } else {
                    let mut req = [0u8; 8];
                    req[0..4].copy_from_slice(&w.to_le_bytes());
                    req[4..8].copy_from_slice(&h.to_le_bytes());
                    let m = MethodSpec {
                        tag: *b"A104",
                        name: "IOMFB::set_config_frame_size",
                        c_name: b"set_config_frame_size\0",
                    };
                    self.push_raw(false, m, &req, 0, Continuation::NeoPanelFrameWritten);
                }
            }
            Continuation::NeoPanelFrameWritten => {
                let m = MethodSpec {
                    tag: *b"A105",
                    name: "IOMFB::program_config_frame_size",
                    c_name: b"program_config_frame_size\0",
                };
                self.push_raw(false, m, &[], 0, Continuation::NeoPanelFrameProgrammed);
            }
            Continuation::NeoPanelFrameProgrammed => {
                self.push_raw(
                    false,
                    self.methods.setup_video_limits,
                    &[],
                    0,
                    Continuation::Boot3,
                );
            }
            Continuation::Boot3 => {
                self.push_bool_method(
                    false,
                    self.methods.flush_supports_power,
                    true,
                    0,
                    Continuation::Boot4,
                );
            }
            Continuation::Boot4 => {
                match self.chip {
                    ChipProfile::M1V12_3 => {
                        self.push_raw(
                            false,
                            self.methods.late_init_signal,
                            &[],
                            4,
                            Continuation::Boot5,
                        );
                    }
                    ChipProfile::A18Pro => {
                        self.push_bool_method(
                            false,
                            self.methods.late_init_signal,
                            false,
                            4,
                            Continuation::Boot5,
                        );
                    }
                    _ => {
                        self.push_bool_method(
                            false,
                            self.methods.late_init_signal,
                            true,
                            4,
                            Continuation::Boot5,
                        );
                    }
                }
            }
            Continuation::Boot5 => {
                self.push_raw(
                    false,
                    self.methods.set_display_refresh_properties,
                    &[],
                    4,
                    Continuation::AckCbOnFinish {
                        write_true_to_parent: true,
                    },
                );
            }

            // ---- Power-on state machine ----
            Continuation::PowerOnLegacyAfterDisplay { cookie } => {
                let mut param = SetParameterReq {
                    param: Le32::new(IOMFBPARAM_ADAPTIVE_SYNC),
                    value: [Le64::new(0xaaaa_aaaa_aaaa_aaaa); 4],
                    count: Le32::new(if matches!(self.chip, ChipProfile::M1V12_3) { 1 } else { 3 }),
                };
                for i in 0..(param.count.get() as usize) {
                    param.value[i] = Le64::new(0);
                }
                self.push_typed(
                    false,
                    self.methods.set_parameter_dcp,
                    &param,
                    4,
                    Continuation::PowerOnLegacyAfterParam { cookie },
                );
            }
            Continuation::PowerOnLegacyAfterParam { cookie } => {
                self.push_set_power_state(
                    false,
                    1,
                    PowerTransition::None,
                    Continuation::CompleteWait {
                        cookie,
                        read_u32_status: false,
                    },
                );
            }
            Continuation::PowerOnNeoInitialSelected { cookie } => {
                let req = a18_pro::wire::ModePropertyReq {
                    property: Le32::new(a18_pro::PROPERTY_NORMAL_MODE_ACTIVE),
                    value: Le32::new(1),
                };
                let m = MethodSpec {
                    tag: *b"A352",
                    name: "IOMFB::apply_normal_mode_property",
                    c_name: b"neo_apply_normal_mode_property\0",
                };
                self.push_typed(
                    false,
                    m,
                    &req,
                    4,
                    Continuation::PowerOnNeoNormalModeApplied { cookie },
                );
            }
            Continuation::PowerOnNeoNormalModeApplied { cookie } => {
                if out_u32 != 0 {
                    // SAFETY: Error completion.
                    unsafe {
                        dcp_host_wait_complete(cookie, -71, out_u32);
                        dcp_host_wait_put(cookie);
                    }
                    return;
                }
                self.push_prepare_wake(Continuation::PowerOnAfterPrepareWake { cookie });
            }
            Continuation::PowerOnAfterPrepareWake { cookie } => {
                let st = self.host_state();
                if matches!(self.chip, ChipProfile::A18Pro) && st.has_panel {
                    let m = MethodSpec {
                        tag: *b"A478",
                        name: "IOMFB::panel_preflight_status",
                        c_name: b"dcpep_panel_a478\0",
                    };
                    self.push_raw(false, m, &[], 4, Continuation::PowerOnNeoStatus1 { cookie });
                    return;
                }
                if matches!(self.chip, ChipProfile::M5) {
                    self.run_continuation(Continuation::PowerOnAfterFirstClient { cookie }, out);
                    return;
                }
                if st.has_panel || st.retirement_retained_display {
                    self.push_raw(
                        false,
                        self.methods.is_main_display,
                        &[],
                        4,
                        Continuation::PowerOnAfterMainDisplay { cookie },
                    );
                } else {
                    self.push_first_client_open(Continuation::PowerOnAfterFirstClient { cookie });
                }
            }
            Continuation::PowerOnNeoStatus1 { cookie } => {
                if !self.panel_client_opened {
                    self.push_first_client_open(Continuation::PowerOnNeoFirstClientOpened {
                        cookie,
                    });
                } else {
                    self.run_continuation(Continuation::PowerOnNeoFinished { cookie }, out);
                }
            }
            Continuation::PowerOnNeoFirstClientOpened { cookie } => {
                self.panel_client_opened = true;
                if let Some(m) = self.methods.finish_wake {
                    self.push_raw(
                        false,
                        m,
                        &[],
                        4,
                        Continuation::PowerOnNeoFinished { cookie },
                    );
                }
            }
            Continuation::PowerOnNeoFinished { cookie } => {
                let m = MethodSpec {
                    tag: *b"A478",
                    name: "IOMFB::panel_preflight_status",
                    c_name: b"dcpep_panel_a478\0",
                };
                self.push_raw(false, m, &[], 4, Continuation::PowerOnNeoStatus2 { cookie });
            }
            Continuation::PowerOnNeoStatus2 { cookie } => {
                self.push_neo_preflight(cookie, true);
            }
            Continuation::PowerOnAfterFirstClient { cookie } => {
                if let Some(m) = self.methods.finish_wake {
                    self.push_raw(
                        false,
                        m,
                        &[],
                        4,
                        Continuation::PowerOnAfterFinishWake { cookie },
                    );
                }
            }
            Continuation::PowerOnAfterFinishWake { cookie } => {
                self.push_raw(
                    false,
                    self.methods.is_main_display,
                    &[],
                    4,
                    Continuation::PowerOnAfterMainDisplay { cookie },
                );
            }
            Continuation::PowerOnAfterMainDisplay { cookie } => {
                let st = self.host_state();
                let oob = matches!(self.chip, ChipProfile::A18Pro) && st.has_panel;
                self.push_set_power_state(
                    oob,
                    1,
                    PowerTransition::None,
                    Continuation::PowerOnAfterSetPowerState { cookie },
                );
            }
            Continuation::PowerOnAfterSetPowerState { cookie } => {
                let st = self.host_state();
                if matches!(self.chip, ChipProfile::A18Pro) && st.has_panel {
                    self.run_continuation(
                        Continuation::CompleteWait {
                            cookie,
                            read_u32_status: false,
                        },
                        out,
                    );
                    return;
                }
                let handle = Le32::new(if st.main_display { 0 } else { 2 });
                let next = if st.main_display {
                    Continuation::CompleteWait {
                        cookie,
                        read_u32_status: false,
                    }
                } else {
                    Continuation::PowerOnV26AfterDisplay { cookie }
                };
                self.push_typed(false, self.methods.set_display_device, &handle, 4, next);
            }
            Continuation::PowerOnV26AfterDisplay { cookie } => {
                let mut param = SetParameterReq {
                    param: Le32::new(IOMFBPARAM_ADAPTIVE_SYNC),
                    value: [Le64::new(0xaaaa_aaaa_aaaa_aaaa); 4],
                    count: Le32::new(3),
                };
                param.value[0] = Le64::new(0);
                param.value[1] = Le64::new(0);
                param.value[2] = Le64::new(0);
                self.push_typed(
                    false,
                    self.methods.set_parameter_dcp,
                    &param,
                    4,
                    Continuation::CompleteWait {
                        cookie,
                        read_u32_status: false,
                    },
                );
            }
            Continuation::NeoPreflightWritten { cookie, is_poweron } => {
                let m = MethodSpec {
                    tag: *b"A478",
                    name: "IOMFB::panel_preflight_status",
                    c_name: b"dcpep_panel_a478\0",
                };
                self.push_raw(
                    false,
                    m,
                    &[],
                    4,
                    Continuation::NeoPreflightChecked { cookie, is_poweron },
                );
            }
            Continuation::NeoPreflightChecked { cookie, is_poweron } => {
                if out_u32 != 0 {
                    // SAFETY: Error completion.
                    unsafe {
                        dcp_host_wait_complete(cookie, -71, out_u32);
                        dcp_host_wait_put(cookie);
                    }
                    return;
                }
                if is_poweron {
                    self.run_continuation(Continuation::PowerOnAfterFinishWake { cookie }, out);
                } else {
                    self.push_raw(
                        false,
                        self.methods.is_main_display,
                        &[],
                        4,
                        Continuation::PowerOffAfterMainDisplay { cookie },
                    );
                }
            }

            // ---- Power-off & sleep state machine ----
            Continuation::PowerOffLegacyAfterAbort { cookie } => {
                let st = self.host_state();
                if matches!(self.chip, ChipProfile::M1V14_7) && !st.is_t8132 {
                    self.run_continuation(
                        Continuation::PowerOffLegacyAfterLastClient { cookie },
                        out,
                    );
                    return;
                }
                if let Some(m) = self.methods.last_client_close {
                    let req = LastClientCloseReq::default();
                    self.push_typed(
                        false,
                        m,
                        &req,
                        4,
                        Continuation::PowerOffLegacyAfterLastClient { cookie },
                    );
                } else {
                    self.run_continuation(
                        Continuation::PowerOffLegacyAfterLastClient { cookie },
                        out,
                    );
                }
            }
            Continuation::PowerOffLegacyAfterLastClient { cookie } => {
                self.push_set_power_state(
                    false,
                    0,
                    PowerTransition::DisplayOff,
                    Continuation::CompleteWait {
                        cookie,
                        read_u32_status: false,
                    },
                );
            }
            Continuation::PowerOffV26AfterPrepare { cookie } => {
                let st = self.host_state();
                if matches!(self.chip, ChipProfile::A18Pro) && st.has_panel {
                    let m = MethodSpec {
                        tag: *b"A478",
                        name: "IOMFB::panel_preflight_status",
                        c_name: b"dcpep_panel_a478\0",
                    };
                    self.push_raw(false, m, &[], 4, Continuation::PowerOffNeoStatus1 { cookie });
                } else {
                    self.push_raw(
                        false,
                        self.methods.is_main_display,
                        &[],
                        4,
                        Continuation::PowerOffAfterMainDisplay { cookie },
                    );
                }
            }
            Continuation::PowerOffNeoStatus1 { cookie } => {
                let m = MethodSpec {
                    tag: *b"A478",
                    name: "IOMFB::panel_preflight_status",
                    c_name: b"dcpep_panel_a478\0",
                };
                self.push_raw(false, m, &[], 4, Continuation::PowerOffNeoStatus2 { cookie });
            }
            Continuation::PowerOffNeoStatus2 { cookie } => {
                self.push_neo_preflight(cookie, false);
            }
            Continuation::PowerOffAfterMainDisplay { cookie } => {
                self.push_set_power_state(
                    false,
                    0,
                    PowerTransition::DisplayOff,
                    Continuation::CompleteWait {
                        cookie,
                        read_u32_status: false,
                    },
                );
            }
            Continuation::SleepAfterAbort { cookie } => {
                if let Some(m) = self.methods.last_client_close {
                    let req = LastClientCloseReq::default();
                    self.push_typed(
                        false,
                        m,
                        &req,
                        4,
                        Continuation::SleepAfterLastClient { cookie },
                    );
                } else {
                    self.run_continuation(Continuation::SleepAfterLastClient { cookie }, out);
                }
            }
            Continuation::SleepAfterLastClient { cookie } => {
                self.push_set_power_state(
                    false,
                    0,
                    PowerTransition::RestartableSleep,
                    Continuation::CompleteWait {
                        cookie,
                        read_u32_status: false,
                    },
                );
            }

            // ---- Modeset state machine ----
            Continuation::ModesetBootstrapInfo {
                cookie,
                bootstrap,
                actual,
                set_adaptive_sync,
                adaptive_sync_rate,
            } => {
                if let Some(m) = self.methods.set_digital_out_mode {
                    self.push_typed(
                        false,
                        m,
                        &bootstrap,
                        4,
                        Continuation::ModesetAfterBootstrap {
                            cookie,
                            actual,
                            set_adaptive_sync,
                            adaptive_sync_rate,
                        },
                    );
                }
            }
            Continuation::ModesetAfterBootstrap {
                cookie,
                actual,
                set_adaptive_sync,
                adaptive_sync_rate,
            } => {
                if out_u32 != 0 {
                    self.run_continuation(
                        Continuation::CompleteWait {
                            cookie,
                            read_u32_status: true,
                        },
                        out,
                    );
                    return;
                }
                self.push_get_mode_info(
                    actual,
                    Continuation::ModesetActualInfo {
                        cookie,
                        actual,
                        set_adaptive_sync,
                        adaptive_sync_rate,
                    },
                );
            }
            Continuation::ModesetActualInfo {
                cookie,
                actual,
                set_adaptive_sync,
                adaptive_sync_rate,
            } => {
                if set_adaptive_sync {
                    let param = SetParameterReq {
                        param: Le32::new(IOMFBPARAM_ADAPTIVE_SYNC),
                        value: [
                            Le64::new(adaptive_sync_rate as u64),
                            Le64::new(0),
                            Le64::new(0),
                            Le64::new(0),
                        ],
                        count: Le32::new(3),
                    };
                    self.push_typed(
                        false,
                        self.methods.set_parameter_dcp,
                        &param,
                        4,
                        Continuation::ModesetAfterAdaptiveSync { cookie, actual },
                    );
                } else if let Some(m) = self.methods.set_digital_out_mode {
                    self.push_typed(
                        false,
                        m,
                        &actual,
                        4,
                        Continuation::CompleteWait {
                            cookie,
                            read_u32_status: true,
                        },
                    );
                }
            }
            Continuation::ModesetAfterAdaptiveSync { cookie, actual } => {
                if out_u32 != 0 {
                    self.run_continuation(
                        Continuation::CompleteWait {
                            cookie,
                            read_u32_status: true,
                        },
                        out,
                    );
                    return;
                }
                if let Some(m) = self.methods.set_digital_out_mode {
                    self.push_typed(
                        false,
                        m,
                        &actual,
                        4,
                        Continuation::CompleteWait {
                            cookie,
                            read_u32_status: true,
                        },
                    );
                }
            }
            Continuation::ModesetNeoSelected { cookie } => {
                if out_u32 != 0 {
                    self.run_continuation(
                        Continuation::CompleteWait {
                            cookie,
                            read_u32_status: true,
                        },
                        out,
                    );
                    return;
                }
                let param = SetParameterReq {
                    param: Le32::new(IOMFBPARAM_ADAPTIVE_SYNC),
                    value: [Le64::new(0); 4],
                    count: Le32::new(3),
                };
                self.push_typed(
                    false,
                    self.methods.set_parameter_dcp,
                    &param,
                    4,
                    Continuation::CompleteWait {
                        cookie,
                        read_u32_status: true,
                    },
                );
            }

            // ---- Swap / flush / clear / Neo blank ----
            Continuation::FlushAfterMatrix => {
                if self.host_state().connector_connected {
                    self.push_swap_start(Continuation::SwapStartForFlush);
                } else {
                    // SAFETY: Fake vblank when disconnected so atomic commit does not hang.
                    unsafe { dcp_host_crtc_vblank(self.host) };
                }
            }
            Continuation::SwapStartForFlush => {
                let (swap_id, _ret) = self.parse_swap_start_id(out);
                let off = self.swap_id_offset;
                self.swap_buf[off..off + 4].copy_from_slice(&swap_id.to_le_bytes());
                // SAFETY: Trace swap submit.
                unsafe { dcp_host_trace_swap_submit(self.host, swap_id) };
                let len = self.swap_buf_len;
                let resp_len = self.swap_submit_resp_len();
                let mut tmp_len = len;
                if tmp_len > MAX_SWAP_BUF {
                    tmp_len = MAX_SWAP_BUF;
                }
                // Copy pointer slice via raw ptr to satisfy borrow checker cleanly.
                let ptr = self.swap_buf.as_ptr();
                // SAFETY: `self.swap_buf` is not mutated by `push_raw`.
                let slice = unsafe { slice::from_raw_parts(ptr, tmp_len) };
                self.push_raw(
                    false,
                    self.methods.swap_submit,
                    slice,
                    resp_len,
                    Continuation::SwapSubmitForFlush,
                );
            }
            Continuation::SwapSubmitForFlush => {
                let ret = self.parse_swap_submit_ret(out);
                // SAFETY: Frees old FB refs or fakes vblank on failure.
                unsafe { dcp_host_on_swap_submitted(self.host, ret, false) };
            }
            Continuation::SwapStartForClear { cookie } => {
                let (swap_id, _ret) = self.parse_swap_start_id(out);
                let off = self.swap_id_offset;
                self.swap_buf[off..off + 4].copy_from_slice(&swap_id.to_le_bytes());
                // Stash swap_id into cookie->val via complete? Wait until submit completes!
                // We stash swap_id inside swap_buf[off..off+4] and read it back on SwapSubmitForClear!
                let len = self.swap_buf_len;
                let resp_len = self.swap_submit_resp_len();
                let ptr = self.swap_buf.as_ptr();
                // SAFETY: `self.swap_buf` is valid for `len` bytes.
                let slice = unsafe { slice::from_raw_parts(ptr, len) };
                self.push_raw(
                    false,
                    self.methods.swap_submit,
                    slice,
                    resp_len,
                    Continuation::SwapSubmitForClear { cookie },
                );
            }
            Continuation::SwapSubmitForClear { cookie } => {
                let ret = self.parse_swap_submit_ret(out);
                let off = self.swap_id_offset;
                let swap_id = u32::from_le_bytes([
                    self.swap_buf[off],
                    self.swap_buf[off + 1],
                    self.swap_buf[off + 2],
                    self.swap_buf[off + 3],
                ]);
                if !cookie.is_null() {
                    // SAFETY: Complete wait cookie with `swap_id`.
                    unsafe {
                        dcp_host_wait_complete(cookie, 0, swap_id);
                        dcp_host_wait_put(cookie);
                    }
                }
                // SAFETY: Frees old FB refs or fakes vblank on failure.
                unsafe { dcp_host_on_swap_submitted(self.host, ret, true) };
            }
            Continuation::SwapStartForNeoBlank { cookie } => {
                let (swap_id, ret) = self.parse_swap_start_id(out);
                if ret != 0 {
                    // SAFETY: Complete wait cookie with error.
                    unsafe {
                        dcp_host_wait_complete(cookie, -5, ret);
                        dcp_host_wait_put(cookie);
                    }
                    return;
                }
                let off = offset_of!(a18_pro::wire::SwapRecord, swap_id);
                self.neo_blank_buf[off..off + 4].copy_from_slice(&swap_id.to_le_bytes());
                // SAFETY: Mark modeset blank ID so D590 suppresses client page-flip.
                unsafe { dcp_host_set_modeset_blank(self.host, swap_id, true) };
                let resp_len = self.swap_submit_resp_len();
                let ptr = self.neo_blank_buf.as_ptr();
                // SAFETY: `neo_blank_buf` is valid for `0xe9c` bytes.
                let slice = unsafe { slice::from_raw_parts(ptr, 0xe9c) };
                self.push_raw(
                    false,
                    self.methods.swap_submit,
                    slice,
                    resp_len,
                    Continuation::SwapSubmitForNeoBlank { cookie },
                );
            }
            Continuation::SwapSubmitForNeoBlank { cookie } => {
                let ret = self.parse_swap_submit_ret(out);
                let off = offset_of!(a18_pro::wire::SwapRecord, swap_id);
                let swap_id = u32::from_le_bytes([
                    self.neo_blank_buf[off],
                    self.neo_blank_buf[off + 1],
                    self.neo_blank_buf[off + 2],
                    self.neo_blank_buf[off + 3],
                ]);
                // SAFETY: Complete wait cookie with `swap_id` or `-EIO`.
                unsafe {
                    dcp_host_wait_complete(cookie, if ret != 0 { -5 } else { 0 }, swap_id);
                    dcp_host_wait_put(cookie);
                }
            }
        }
    }

    // ---- Swap wire encoding across all 6 chip layouts ----

    /// Encodes a clear-surface swap into `self.swap_buf` (used by `power_off`).
    fn encode_clear_swap(&mut self, st: &HostState) {
        self.swap_buf.fill(0);
        let enabled = IOMFB_SET_BACKGROUND | 0x7;
        let bg = 0xff00_0000u32;

        match self.chip {
            ChipProfile::M1V12_3 => {
                let req = unsafe { &mut *(self.swap_buf.as_mut_ptr().cast::<m1_wire::SwapSubmitReqV12>()) };
                req.swap.swap_enabled = Le32::new(enabled);
                req.swap.swap_completed = Le32::new(enabled);
                req.swap.bg_color = Le32::new(bg);
                if st.has_panel {
                    req.swap.bl_unk = Le64::new(1);
                    req.swap.bl_value = Le32::new(0);
                    req.swap.bl_power = 0;
                }
                req.surf_null = [1; SWAP_SURFACES];
                self.swap_buf_len = size_of::<m1_wire::SwapSubmitReqV12>();
                self.swap_id_offset = offset_of!(m1_wire::SwapRecordV12, swap_id);
            }
            ChipProfile::M1V13_5 => {
                let req = unsafe { &mut *(self.swap_buf.as_mut_ptr().cast::<m1_wire::SwapSubmitReqV13>()) };
                req.swap.swap_enabled = Le32::new(enabled);
                req.swap.swap_completed = Le32::new(enabled);
                req.swap.bg_color = Le32::new(bg);
                if st.has_panel {
                    req.swap.bl_unk = Le64::new(1);
                    req.swap.bl_value = Le32::new(0);
                    req.swap.bl_power = 0;
                }
                req.surf_null = [1; SWAP_SURFACES];
                req.surf2_null = [1; 5];
                req.unk_u32_ptr_null = 1;
                req.unk_u32_out_null = 1;
                self.swap_buf_len = size_of::<m1_wire::SwapSubmitReqV13>();
                self.swap_id_offset = offset_of!(m1_wire::SwapRecordV13, swap_id);
            }
            ChipProfile::M1V14_7 => {
                let req = unsafe { &mut *(self.swap_buf.as_mut_ptr().cast::<m1_wire::SwapSubmitReqV14>()) };
                req.swap.swap_enabled = Le32::new(enabled);
                req.swap.swap_completed = Le32::new(enabled);
                req.swap.bg_color = Le32::new(bg);
                if st.has_panel {
                    req.swap.bl_update = Le32::new(1);
                    req.swap.bl_value = Le32::new(0);
                    req.swap.bl_power = 0;
                }
                req.surf_null = [1; SWAP_SURFACES];
                req.surf2_null = [1; 5];
                req.unk_u32_ptr_null = 1;
                req.unk_u32_out_null = 1;
                self.swap_buf_len = size_of::<m1_wire::SwapSubmitReqV14>();
                self.swap_id_offset = offset_of!(m1_wire::SwapRecordV14, swap_id);
            }
            ChipProfile::M4 | ChipProfile::M4Max => {
                let req = unsafe { &mut *(self.swap_buf.as_mut_ptr().cast::<m4::wire::SwapSubmitReq>()) };
                req.swap.swap_enabled = Le32::new(enabled);
                req.swap.swap_completed = Le32::new(enabled);
                req.swap.bg_color = Le32::new(bg);
                if st.has_panel {
                    req.swap.set_brightness(0);
                }
                req.surf_null = [1; SWAP_SURFACES];
                req.surf2_null = [1; 6];
                req.unk_u32_ptr_null = 1;
                req.unk_u32_out_null = 1;
                self.swap_buf_len = size_of::<m4::wire::SwapSubmitReq>();
                self.swap_id_offset = offset_of!(m4::wire::SwapRecord, swap_id);
            }
            ChipProfile::A18Pro => {
                let req = unsafe { &mut *(self.swap_buf.as_mut_ptr().cast::<a18_pro::wire::SwapSubmitReq>()) };
                req.swap.swap_enabled = Le32::new(enabled);
                req.swap.swap_completed = Le32::new(enabled);
                req.swap.bg_color = Le32::new(bg);
                if st.has_panel {
                    req.swap.set_brightness(0, 0);
                }
                req.surf_null = [1; SWAP_SURFACES];
                req.unk_u32_ptr_null = 1;
                req.unk_u32_out_null = 1;
                self.swap_buf_len = size_of::<a18_pro::wire::SwapSubmitReq>();
                self.swap_id_offset = offset_of!(a18_pro::wire::SwapRecord, swap_id);
            }
            ChipProfile::M5 => {
                let req = unsafe { &mut *(self.swap_buf.as_mut_ptr().cast::<m5::wire::SwapSubmitReq>()) };
                req.swap.swap_enabled = Le32::new(enabled);
                req.swap.swap_completed = Le32::new(enabled);
                req.swap.bg_color = Le32::new(bg);
                if st.has_panel {
                    req.swap.set_brightness(0, 0);
                }
                req.surf_null = [1; SWAP_SURFACES];
                req.surf2_null = [1; 6];
                req.unk_u32_ptr_null = 1;
                req.unk_u32_out_null = 1;
                self.swap_buf_len = size_of::<m5::wire::SwapSubmitReq>();
                self.swap_id_offset = offset_of!(m5::wire::SwapRecord, swap_id);
            }
        }
    }

    /// Encodes a DRM atomic flush snapshot into `self.swap_buf`.
    /// Returns `false` if this is a no-op active CRTC flush that only needs a delayed vblank.
    fn encode_flush_swap(&mut self, st: &HostState, snap: &FlushSnapshot) -> bool {
        self.swap_buf.fill(0);
        let mut swap_enabled: u32 = 0;
        let mut bg_color: u32 = 0;
        let mut clear: u32 = 0;
        let mut has_surface = false;

        if !self.surfaces_cleared {
            swap_enabled = IOMFB_SET_BACKGROUND | 0x7;
            bg_color = 0xff00_0000;
            self.surfaces_cleared = true;
        }

        let mut active_planes = [false; SWAP_SURFACES];
        let mut surf_ids = [Le32::new(0); SWAP_SURFACES];
        let mut src_rects = [RectWire::default(); SWAP_SURFACES];
        let mut dst_rects = [RectWire::default(); SWAP_SURFACES];
        let mut surf_iovas = [Le64::new(0); SWAP_SURFACES];
        let mut surf_bases = [[0u8; DCP_SURFACE_BASE_SIZE]; SWAP_SURFACES];

        for p in &snap.planes {
            if !p.present {
                continue;
            }
            let l = p.surf_idx as usize;
            if l >= SWAP_SURFACES {
                continue;
            }
            swap_enabled |= 1u32 << l;
            if !p.visible {
                continue;
            }
            active_planes[l] = true;
            has_surface = true;
            src_rects[l] = RectWire {
                x: Le32::new(p.src_x),
                y: Le32::new(p.src_y),
                w: Le32::new(p.src_w),
                h: Le32::new(p.src_h),
            };
            dst_rects[l] = RectWire {
                x: Le32::new(p.dst_x),
                y: Le32::new(p.dst_y.saturating_add(st.notch_height)),
                w: Le32::new(p.dst_w),
                h: Le32::new(p.dst_h),
            };
            if p.modern {
                surf_ids[l] = Le32::new(p.plane_id);
            }
            surf_iovas[l] = Le64::new(p.iova);
            surf_bases[l] = p.raw_surface;
            // Offset 20 in `struct dcp_surface` is `u8 colorspace`.
            if st.connector_type == DRM_MODE_CONNECTOR_EDP
                && surf_bases[l][20] == DCP_COLORSPACE_BG_SRGB
            {
                surf_bases[l][20] = DCP_COLORSPACE_NATIVE;
            }
        }

        if !has_surface && !snap.color_mgmt_changed {
            if snap.crtc_enable && snap.crtc_active && !snap.planes_changed {
                return false;
            }
            swap_enabled |= IOMFB_SET_BACKGROUND;
            bg_color = 0xff00_0000;
            clear = 1;
        }

        let mut ts1 = 0u64;
        let mut ts2 = 0u64;
        let mut ts64_unk = 0u64;
        let mut ts3 = 0u64;
        let mut flags1 = 0u64;
        let mut flags2 = 0u64;

        if has_surface && st.use_timestamps {
            ts1 = 120;
            ts2 = 120;
            ts3 = 120;
            if self.chip.is_v26_6_plus() && st.vrr_active {
                let ready = unsafe { dcp_host_read_fw_time() };
                flags1 = 1u64 << 26;
                flags2 = 1u64 << 2;
                let iv = RefreshIntervals {
                    minimum: st.refresh_min,
                    maximum: st.refresh_max,
                    step: st.refresh_step,
                };
                ts1 = if snap.vrr_requested {
                    ready
                } else {
                    fixed_presentation_deadline(iv, st.last_fw_present_ticks, ready)
                };
                ts2 = ready;
                ts64_unk = ready;
                ts3 = ready;
            }
        }

        let update_bl = st.has_panel && st.brightness_update;
        let bl_nits_v26 = if st.brightness_has_bl_dev && !st.is_t8132 {
            st.brightness_requested_bl_dev.max(0) as u32
        } else {
            st.brightness_nits.max(0) as u32
        };

        macro_rules! fill_common_swap {
            ($req:expr, $has_modern_surf:expr) => {
                $req.swap.ts1 = Le64::new(ts1);
                $req.swap.ts2 = Le64::new(ts2);
                $req.swap.ts64_unk = Le64::new(ts64_unk);
                $req.swap.ts3 = Le64::new(ts3);
                $req.swap.flags1 = Le64::new(flags1);
                $req.swap.flags2 = Le64::new(flags2);
                $req.swap.surf_ids = surf_ids;
                $req.swap.src_rect = src_rects;
                $req.swap.dst_rect = dst_rects;
                $req.swap.swap_enabled = Le32::new(swap_enabled);
                $req.swap.swap_completed = Le32::new(swap_enabled);
                $req.swap.bg_color = Le32::new(bg_color);
                $req.clear = Le32::new(clear);
                for l in 0..SWAP_SURFACES {
                    $req.surf_null[l] = if active_planes[l] { 0 } else { 1 };
                    if active_planes[l] {
                        $req.surf_iova[l] = surf_iovas[l];
                        $req.surf[l].base = surf_bases[l];
                    }
                }
            };
        }

        match self.chip {
            ChipProfile::M1V12_3 => {
                let req = unsafe { &mut *(self.swap_buf.as_mut_ptr().cast::<m1_wire::SwapSubmitReqV12>()) };
                fill_common_swap!(req, false);
                if update_bl {
                    req.swap.bl_unk = Le64::new(1);
                    req.swap.bl_value = Le32::new(st.brightness_dac);
                    req.swap.bl_power = 0x40;
                }
                self.swap_buf_len = size_of::<m1_wire::SwapSubmitReqV12>();
                self.swap_id_offset = offset_of!(m1_wire::SwapRecordV12, swap_id);
            }
            ChipProfile::M1V13_5 => {
                let req = unsafe { &mut *(self.swap_buf.as_mut_ptr().cast::<m1_wire::SwapSubmitReqV13>()) };
                fill_common_swap!(req, true);
                req.surf2_null = [1; 5];
                req.unk_u32_ptr_null = 1;
                req.unk_u32_out_null = 1;
                if update_bl {
                    req.swap.bl_unk = Le64::new(1);
                    req.swap.bl_value = Le32::new(st.brightness_dac);
                    req.swap.bl_power = 0x40;
                }
                self.swap_buf_len = size_of::<m1_wire::SwapSubmitReqV13>();
                self.swap_id_offset = offset_of!(m1_wire::SwapRecordV13, swap_id);
            }
            ChipProfile::M1V14_7 => {
                let req = unsafe { &mut *(self.swap_buf.as_mut_ptr().cast::<m1_wire::SwapSubmitReqV14>()) };
                fill_common_swap!(req, true);
                req.surf2_null = [1; 5];
                req.unk_u32_ptr_null = 1;
                req.unk_u32_out_null = 1;
                if update_bl {
                    req.swap.bl_update = Le32::new(1);
                    req.swap.bl_value = Le32::new(st.brightness_dac);
                    req.swap.bl_power = 0x40;
                }
                self.swap_buf_len = size_of::<m1_wire::SwapSubmitReqV14>();
                self.swap_id_offset = offset_of!(m1_wire::SwapRecordV14, swap_id);
            }
            ChipProfile::M4 | ChipProfile::M4Max => {
                let req = unsafe { &mut *(self.swap_buf.as_mut_ptr().cast::<m4::wire::SwapSubmitReq>()) };
                fill_common_swap!(req, true);
                req.surf2_null = [1; 6];
                req.unk_u32_ptr_null = 1;
                req.unk_u32_out_null = 1;
                req.swap.presents_surface = 1;
                req.swap.has_completion = 1;
                if update_bl {
                    req.swap.set_brightness(bl_nits_v26);
                }
                self.swap_buf_len = size_of::<m4::wire::SwapSubmitReq>();
                self.swap_id_offset = offset_of!(m4::wire::SwapRecord, swap_id);
            }
            ChipProfile::A18Pro => {
                let req = unsafe { &mut *(self.swap_buf.as_mut_ptr().cast::<a18_pro::wire::SwapSubmitReq>()) };
                fill_common_swap!(req, true);
                req.unk_u32_ptr_null = 1;
                req.unk_u32_out_null = 1;
                req.swap.presents_surface = 1;
                req.swap.has_completion = 1;
                if update_bl {
                    req.swap.set_brightness(bl_nits_v26, st.brightness_max);
                }
                self.swap_buf_len = size_of::<a18_pro::wire::SwapSubmitReq>();
                self.swap_id_offset = offset_of!(a18_pro::wire::SwapRecord, swap_id);
            }
            ChipProfile::M5 => {
                let req = unsafe { &mut *(self.swap_buf.as_mut_ptr().cast::<m5::wire::SwapSubmitReq>()) };
                fill_common_swap!(req, true);
                req.surf2_null = [1; 6];
                req.unk_u32_ptr_null = 1;
                req.unk_u32_out_null = 1;
                req.swap.presents_surface = 1;
                req.swap.has_completion = 1;
                if update_bl {
                    req.swap.set_brightness(bl_nits_v26, st.brightness_max);
                }
                self.swap_buf_len = size_of::<m5::wire::SwapSubmitReq>();
                self.swap_id_offset = offset_of!(m5::wire::SwapRecord, swap_id);
            }
        }

        if update_bl {
            // SAFETY: Clears brightness.update (and sets initialized on 26.6+).
            unsafe { dcp_host_clear_brightness_update(self.host, self.chip.is_v26_6_plus()) };
        }
        true
    }

    // ---- Public lifecycle operations called from C subsystem glue ----

    pub fn poweron(&mut self) -> c_int {
        let cookie = unsafe { dcp_host_wait_new() };
        if cookie.is_null() {
            return -12; // -ENOMEM
        }
        unsafe { dcp_host_wait_get(cookie) };

        let st = self.host_state();
        if self.chip.is_v26_6_plus() {
            if matches!(self.chip, ChipProfile::A18Pro) && st.has_panel && !self.panel_client_opened
            {
                let handle = Le32::new(if st.main_display { 0 } else { 2 });
                self.push_typed(
                    false,
                    self.methods.set_display_device,
                    &handle,
                    4,
                    Continuation::PowerOnNeoInitialSelected { cookie },
                );
            } else {
                self.push_prepare_wake(Continuation::PowerOnAfterPrepareWake { cookie });
            }
        } else {
            let handle = Le32::new(if st.main_display { 0 } else { 2 });
            let next = if st.main_display {
                Continuation::PowerOnLegacyAfterParam { cookie }
            } else {
                Continuation::PowerOnLegacyAfterDisplay { cookie }
            };
            self.push_typed(false, self.methods.set_display_device, &handle, 4, next);
        }

        let mut val = 0u32;
        let ret = unsafe { dcp_host_wait_timeout(cookie, 10000, &mut val) };
        unsafe { dcp_host_wait_put(cookie) };
        if ret >= 0 {
            unsafe { dcp_host_mark_brightness_update(self.host, false) };
        }
        ret
    }

    pub fn poweroff(&mut self) -> c_int {
        let st = self.host_state();
        let clear_ack_seq = if matches!(self.chip, ChipProfile::A18Pro) {
            unsafe { dcp_host_swap_ack_seq(self.host) }
        } else {
            0
        };

        let swap_cookie = unsafe { dcp_host_wait_new() };
        if swap_cookie.is_null() {
            return -12;
        }
        unsafe { dcp_host_wait_get(swap_cookie) };
        self.encode_clear_swap(&st);
        self.push_swap_start(Continuation::SwapStartForClear {
            cookie: swap_cookie,
        });

        let mut swap_id = 0u32;
        let ret = unsafe { dcp_host_wait_timeout(swap_cookie, 50, &mut swap_id) };
        unsafe { dcp_host_wait_put(swap_cookie) };
        if ret < 0 {
            unsafe { dcp_host_set_crashed(self.host) };
            return -110; // -ETIMEDOUT
        }

        if matches!(self.chip, ChipProfile::A18Pro) && st.has_panel {
            let ok = unsafe { dcp_host_swap_ack_wait(self.host, clear_ack_seq, swap_id, 1000) };
            if !ok {
                unsafe { dcp_host_set_crashed(self.host) };
                return -110;
            }
        }

        let poff_cookie = unsafe { dcp_host_wait_new() };
        if poff_cookie.is_null() {
            return -12;
        }
        unsafe { dcp_host_wait_get(poff_cookie) };

        if self.chip.is_v26_6_plus() {
            self.push_prepare_wake(Continuation::PowerOffV26AfterPrepare {
                cookie: poff_cookie,
            });
        } else {
            self.push_abort_swaps(Continuation::PowerOffLegacyAfterAbort {
                cookie: poff_cookie,
            });
        }

        let mut unused = 0u32;
        let ret = unsafe { dcp_host_wait_timeout(poff_cookie, 1000, &mut unused) };
        unsafe { dcp_host_wait_put(poff_cookie) };
        ret
    }

    pub fn sleep(&mut self) {
        let cookie = unsafe { dcp_host_wait_new() };
        if cookie.is_null() {
            return;
        }
        unsafe { dcp_host_wait_get(cookie) };
        self.push_abort_swaps(Continuation::SleepAfterAbort { cookie });
        let mut unused = 0u32;
        let _ = unsafe { dcp_host_wait_timeout(cookie, 1000, &mut unused) };
        unsafe { dcp_host_wait_put(cookie) };
    }

    fn neo_modeset_blank(&mut self) -> c_int {
        let seq = unsafe { dcp_host_swap_ack_seq(self.host) };
        self.neo_blank_buf.fill(0);
        let req = unsafe {
            &mut *(self.neo_blank_buf.as_mut_ptr().cast::<a18_pro::wire::SwapSubmitReq>())
        };
        let enabled = IOMFB_SET_BACKGROUND | 0x7;
        req.swap.swap_enabled = Le32::new(enabled);
        req.swap.swap_completed = Le32::new(enabled);
        req.swap.bg_color = Le32::new(0xff00_0000);
        req.surf_null = [1; SWAP_SURFACES];
        req.unk_u32_ptr_null = 1;
        req.unk_u32_out_null = 1;

        let cookie = unsafe { dcp_host_wait_new() };
        if cookie.is_null() {
            return -12;
        }
        unsafe { dcp_host_wait_get(cookie) };
        self.push_swap_start(Continuation::SwapStartForNeoBlank { cookie });
        let mut swap_id = 0u32;
        let ret = unsafe { dcp_host_wait_timeout(cookie, 1000, &mut swap_id) };
        unsafe { dcp_host_wait_put(cookie) };
        if ret < 0 {
            return ret;
        }
        let ok = unsafe { dcp_host_swap_ack_wait(self.host, seq, swap_id, 1000) };
        if ok { 0 } else { -110 }
    }

    pub fn modeset(&mut self, snap: &ModesetSnap) -> c_int {
        let st = self.host_state();
        unsafe {
            dcp_host_set_mode_flags(self.host, -1, -1, -1, false, if snap.mode_vrr { 1 } else { 0 });
        }

        if self.chip.is_v26_6_plus() {
            if st.has_panel && st.main_display && st.nr_modes == 1 && !snap.mode_vrr {
                unsafe { dcp_host_set_mode_flags(self.host, -1, 1, -1, false, -1) };
                return 0;
            }
        }

        let actual = SetDigitalOutModeReq {
            color_mode_id: Le32::new(snap.color_mode_id),
            timing_mode_id: Le32::new(snap.timing_mode_id),
        };

        let mut set_adaptive_sync = false;
        let mut adaptive_sync_rate = 0u32;
        if self.chip.is_v26_6_plus()
            && !st.is_t8132
            && st.has_panel
            && st.main_display
            && st.refresh_min != 0
            && st.refresh_max > st.refresh_min
        {
            set_adaptive_sync = true;
            if snap.mode_vrr {
                let num = 24_000_000u64 << 16;
                adaptive_sync_rate = ((num + st.refresh_max / 2) / st.refresh_max) as u32;
            }
        }

        let cookie = unsafe { dcp_host_wait_new() };
        if cookie.is_null() {
            return -12;
        }
        unsafe {
            dcp_host_wait_get(cookie);
            dcp_host_set_mode_flags(self.host, 1, -1, -1, false, -1);
        }

        if matches!(self.chip, ChipProfile::A18Pro) {
            let handle = Le32::new(if st.main_display { 0 } else { 2 });
            self.push_typed(
                false,
                self.methods.set_display_device,
                &handle,
                4,
                Continuation::ModesetNeoSelected { cookie },
            );
            let mut prep_res = 0u32;
            let prep_ret = unsafe { dcp_host_wait_timeout(cookie, 1000, &mut prep_res) };
            if prep_ret < 0 || prep_res != 0 {
                unsafe {
                    dcp_host_set_mode_flags(self.host, 0, 0, -1, false, -1);
                    dcp_host_wait_put(cookie);
                }
                return if prep_ret < 0 { prep_ret } else { -5 };
            }
            if st.valid_mode {
                let bret = self.neo_modeset_blank();
                if bret < 0 {
                    unsafe {
                        dcp_host_set_mode_flags(self.host, 0, 0, -1, false, -1);
                        dcp_host_wait_put(cookie);
                    }
                    return bret;
                }
            }
            unsafe { dcp_host_wait_put(cookie) };
            let cookie2 = unsafe { dcp_host_wait_new() };
            if cookie2.is_null() {
                unsafe { dcp_host_set_mode_flags(self.host, 0, 0, -1, false, -1) };
                return -12;
            }
            unsafe { dcp_host_wait_get(cookie2) };
            if let Some(m) = self.methods.set_digital_out_mode {
                self.push_typed(
                    false,
                    m,
                    &actual,
                    4,
                    Continuation::CompleteWait {
                        cookie: cookie2,
                        read_u32_status: true,
                    },
                );
            }
            let mut res = 0u32;
            let ret = unsafe { dcp_host_wait_timeout(cookie2, 8500, &mut res) };
            unsafe { dcp_host_wait_put(cookie2) };
            if ret < 0 || res != 0 {
                unsafe { dcp_host_set_mode_flags(self.host, 0, 0, 0, false, -1) };
                return -5;
            }
            unsafe {
                dcp_host_set_mode_flags(
                    self.host,
                    0,
                    1,
                    if set_adaptive_sync && adaptive_sync_rate != 0 { 1 } else { 0 },
                    true,
                    -1,
                );
                if st.has_panel {
                    dcp_host_mark_brightness_update(self.host, false);
                }
            }
            return 0;
        }

        if self.chip.is_v26_6_plus() {
            if !st.valid_mode && snap.has_bootstrap {
                let bootstrap = SetDigitalOutModeReq {
                    color_mode_id: Le32::new(snap.bootstrap_color_mode_id),
                    timing_mode_id: Le32::new(snap.timing_mode_id),
                };
                self.push_get_mode_info(
                    bootstrap,
                    Continuation::ModesetBootstrapInfo {
                        cookie,
                        bootstrap,
                        actual,
                        set_adaptive_sync,
                        adaptive_sync_rate,
                    },
                );
            } else {
                self.push_get_mode_info(
                    actual,
                    Continuation::ModesetActualInfo {
                        cookie,
                        actual,
                        set_adaptive_sync,
                        adaptive_sync_rate,
                    },
                );
            }
        } else if let Some(m) = self.methods.set_digital_out_mode {
            self.push_typed(
                false,
                m,
                &actual,
                4,
                Continuation::CompleteWait {
                    cookie,
                    read_u32_status: false,
                },
            );
        }

        let mut res = 0u32;
        let ret = unsafe { dcp_host_wait_timeout(cookie, 8500, &mut res) };
        unsafe { dcp_host_wait_put(cookie) };

        let failed = ret < 0 || (self.chip.is_v26_6_plus() && res != 0);
        if failed {
            unsafe { dcp_host_set_mode_flags(self.host, 0, 0, 0, false, -1) };
            return -5; // -EIO
        }

        let vrr_flag = if self.chip.is_v26_6_plus() {
            if set_adaptive_sync && adaptive_sync_rate != 0 { 1 } else { 0 }
        } else {
            -1
        };
        unsafe {
            dcp_host_set_mode_flags(
                self.host,
                0,
                1,
                vrr_flag,
                self.chip.is_v26_6_plus(),
                -1,
            );
            if self.chip.is_v26_6_plus() && st.has_panel {
                dcp_host_mark_brightness_update(self.host, false);
            }
        }
        0
    }

    pub fn flush(&mut self, snap: &FlushSnapshot) {
        if self.channels[ContextId::Cmd.idx()].is_busy() {
            self.warned_busy = true;
            unsafe { dcp_host_schedule_vblank(self.host) };
            return;
        }
        self.warned_busy = false;

        let st = self.host_state();
        if !self.encode_flush_swap(&st, snap) {
            unsafe { dcp_host_schedule_vblank(self.host) };
            return;
        }

        if snap.color_mgmt_changed {
            let mut mat = SetMatrixReq {
                location: Le32::new(9),
                matrix: [Le64::new(0); 9],
                matrix_null: 0,
                padding: [0; 3],
            };
            if snap.has_ctm {
                for i in 0..9 {
                    mat.matrix[i] = Le64::new(snap.ctm_matrix[i]);
                }
            } else {
                let ident = Le64::new(1u64 << 32);
                mat.matrix[0] = ident;
                mat.matrix[4] = ident;
                mat.matrix[8] = ident;
            }
            self.push_typed(
                false,
                self.methods.set_matrix,
                &mat,
                4,
                Continuation::FlushAfterMatrix,
            );
        } else if st.connector_connected {
            self.push_swap_start(Continuation::SwapStartForFlush);
        } else {
            // SAFETY: Fake vblank when disconnected so atomic commit does not hang.
            unsafe { dcp_host_crtc_vblank(self.host) };
        }
    }

    pub fn retained_display_off(&mut self, prepare_display: bool, settle_ms: u32) -> c_int {
        let select_tag = if matches!(self.chip, ChipProfile::M5) {
            *b"A461"
        } else {
            *b"A411"
        };
        let power_tag = if matches!(self.chip, ChipProfile::M5) {
            *b"A550"
        } else {
            *b"A500"
        };
        if prepare_display {
            let cookie = unsafe { dcp_host_wait_new() };
            if cookie.is_null() {
                return -12;
            }
            unsafe { dcp_host_wait_get(cookie) };
            let selector = Le32::new(1);
            let m = MethodSpec {
                tag: select_tag,
                name: "IOMFB::retained_select_off",
                c_name: b"retained_select_off\0",
            };
            self.push_typed(
                false,
                m,
                &selector,
                4,
                Continuation::CompleteWait {
                    cookie,
                    read_u32_status: false,
                },
            );
            let mut unused = 0u32;
            let ret = unsafe { dcp_host_wait_timeout(cookie, 1000, &mut unused) };
            unsafe { dcp_host_wait_put(cookie) };
            if ret < 0 {
                return ret;
            }
            let ret = self.poweroff();
            if ret < 0 {
                return ret;
            }
            unsafe { dcp_host_msleep(settle_ms) };
        }
        let cookie = unsafe { dcp_host_wait_new() };
        if cookie.is_null() {
            return -12;
        }
        unsafe { dcp_host_wait_get(cookie) };
        let req = [0u8, 0, 0xaa, 0xaa];
        let m = MethodSpec {
            tag: power_tag,
            name: "IOMFB::retained_dcp_power",
            c_name: b"retained_dcp_power\0",
        };
        self.push_raw(
            false,
            m,
            &req,
            0,
            Continuation::CompleteWait {
                cookie,
                read_u32_status: false,
            },
        );
        let mut unused = 0u32;
        let ret = unsafe { dcp_host_wait_timeout(cookie, 1000, &mut unused) };
        unsafe { dcp_host_wait_put(cookie) };
        if ret < 0 { ret } else { 0 }
    }

    pub fn panel_prepare_idle(&mut self) -> c_int {
        let power_tag = if matches!(self.chip, ChipProfile::M5) {
            *b"A550"
        } else {
            *b"A500"
        };
        let cookie = unsafe { dcp_host_wait_new() };
        if cookie.is_null() {
            return -12;
        }
        unsafe { dcp_host_wait_get(cookie) };
        let req = [0u8, 0, 0xaa, 0xaa];
        let m = MethodSpec {
            tag: power_tag,
            name: "IOMFB::panel_prepare_idle",
            c_name: b"dcpep_panel_prepare_idle\0",
        };
        self.push_raw(
            false,
            m,
            &req,
            0,
            Continuation::CompleteWait {
                cookie,
                read_u32_status: false,
            },
        );
        let mut unused = 0u32;
        let ret = unsafe { dcp_host_wait_timeout(cookie, 1000, &mut unused) };
        unsafe { dcp_host_wait_put(cookie) };
        if ret < 0 { ret } else { 0 }
    }

    pub fn shutdown(&mut self) {
        self.push_set_power_state(false, 0, PowerTransition::Shutdown, Continuation::None);
    }
}

// ---- C FFI entry points called by thin `iomfb.c` ----

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_create(
    host: *mut c_void,
    chip_raw: u32,
    shmem: *mut c_void,
) -> *mut c_void {
    let Some(chip) = ChipProfile::from_raw(chip_raw) else {
        return ptr::null_mut();
    };
    if host.is_null() || shmem.is_null() {
        return ptr::null_mut();
    }
    match IomfbEngine::new(chip, host, shmem.cast::<u8>()) {
        Ok(b) => KBox::into_raw(b).cast::<c_void>(),
        Err(_) => ptr::null_mut(),
    }
}

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_destroy(ptr: *mut c_void) {
    if !ptr.is_null() {
        // SAFETY: Pointer came from `dcp_rs_iomfb_create`.
        drop(unsafe { KBox::from_raw(ptr.cast::<IomfbEngine>()) });
    }
}

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_recv_msg(ptr: *mut c_void, msg: u64) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: Caller owns valid engine pointer on serialized RTKit thread.
    let eng = unsafe { &mut *ptr.cast::<IomfbEngine>() };
    eng.recv_msg(msg);
}

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_poweron(ptr: *mut c_void) -> c_int {
    if ptr.is_null() {
        return -19;
    }
    unsafe { (&mut *ptr.cast::<IomfbEngine>()).poweron() }
}

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_poweroff(ptr: *mut c_void) -> c_int {
    if ptr.is_null() {
        return -19;
    }
    unsafe { (&mut *ptr.cast::<IomfbEngine>()).poweroff() }
}

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_sleep(ptr: *mut c_void) {
    if !ptr.is_null() {
        unsafe { (&mut *ptr.cast::<IomfbEngine>()).sleep() };
    }
}

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_modeset(ptr: *mut c_void, snap: *const ModesetSnap) -> c_int {
    if ptr.is_null() || snap.is_null() {
        return -22;
    }
    unsafe { (&mut *ptr.cast::<IomfbEngine>()).modeset(&*snap) }
}

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_flush(ptr: *mut c_void, snap: *const FlushSnapshot) {
    if !ptr.is_null() && !snap.is_null() {
        unsafe { (&mut *ptr.cast::<IomfbEngine>()).flush(&*snap) };
    }
}

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_retained_display_off(
    ptr: *mut c_void,
    prepare_display: bool,
    settle_ms: u32,
) -> c_int {
    if ptr.is_null() {
        return -19;
    }
    unsafe { (&mut *ptr.cast::<IomfbEngine>()).retained_display_off(prepare_display, settle_ms) }
}

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_panel_prepare_idle(ptr: *mut c_void) -> c_int {
    if ptr.is_null() {
        return -19;
    }
    unsafe { (&mut *ptr.cast::<IomfbEngine>()).panel_prepare_idle() }
}

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_shutdown(ptr: *mut c_void) {
    if !ptr.is_null() {
        unsafe { (&mut *ptr.cast::<IomfbEngine>()).shutdown() };
    }
}

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_is_idle(ptr: *mut c_void) -> bool {
    if ptr.is_null() {
        return true;
    }
    let eng = unsafe { &*ptr.cast::<IomfbEngine>() };
    eng.channels.iter().all(|ch| !ch.is_busy())
}

#[no_mangle]
pub unsafe extern "C" fn dcp_rs_iomfb_cmd_busy(ptr: *mut c_void) -> bool {
    if ptr.is_null() {
        return false;
    }
    let eng = unsafe { &*ptr.cast::<IomfbEngine>() };
    eng.channels[ContextId::Cmd.idx()].is_busy()
}
