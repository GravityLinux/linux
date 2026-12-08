// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Unified non-blocking firmware-to-host RX ring drainer with data-driven
//! credit returns across single-ASC and dual-ASC Apple AGX GPUs.

use kernel::prelude::*;

use crate::{
    channel::ChannelDesc,
    fw::{
        control::{
            ExpectedOperandReceipt,
            RxReport, //
        },
        proto::layout, //
    },
    mem::{
        dsb_sy,
        CachedFwPtr,
        FirmwareMemory, //
    },
    pgtable::FirmwarePageTables, //
};

/// Summary counters returned by one non-blocking [`RxDrainer::drain`] pass.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct RxDrainStats {
    pub(crate) progress_reports: u32,
    pub(crate) operand_receipts: u32,
    pub(crate) work_events: u32,
    pub(crate) trace_credits: u32,
    pub(crate) aux_credits: u32,
}

/// RX channel geometry for one ASC peer (`ch 13` EventRx + `ch 14` TraceRx).
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct PeerRxChannels {
    pub(crate) event: ChannelDesc,
    pub(crate) trace: ChannelDesc,
}

/// RX ring wire protocol variant across Apple AGX firmware generations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum RxProtocol {
    /// Apple9/10 scheduled & `G16G` microseq: 72-byte (`0x48`) `RxReport`, 512-slot TraceRx.
    Apple9Scheduled,
    /// M1/M2 (`G13`/`G14`) `13.5.0`: 56-byte (`0x38`) `EventMsg`, 256-slot KTrace.
    Legacy13_5,
}

/// Cached `[host, fw]` cursor pointers for one RX state pair.
#[derive(Copy, Clone, Debug)]
struct CachedRxPair {
    host: CachedFwPtr,
    fw: CachedFwPtr,
}

impl CachedRxPair {
    const fn empty() -> Self {
        Self {
            host: CachedFwPtr::empty(),
            fw: CachedFwPtr::empty(),
        }
    }

    fn resolve(mem: &FirmwareMemory, pt: &FirmwarePageTables, state_va: u64) -> Self {
        if state_va == 0 {
            return Self::empty();
        }
        Self {
            host: CachedFwPtr::resolve_u32(mem, pt, state_va),
            fw: CachedFwPtr::resolve_u32(
                mem,
                pt,
                state_va + layout::RX_STATE_PRODUCER_OFFSET as u64,
            ),
        }
    }

    #[inline]
    fn read_host(
        &self,
        mem: &FirmwareMemory,
        pt: &FirmwarePageTables,
        state_va: u64,
    ) -> Result<u32> {
        match self.host.read_u32_fast() {
            Some(v) => Ok(v),
            None => pt.read_fw_u32(mem, state_va),
        }
    }

    #[inline]
    fn read_fw(
        &self,
        mem: &FirmwareMemory,
        pt: &FirmwarePageTables,
        state_va: u64,
    ) -> Result<u32> {
        match self.fw.read_u32_fast() {
            Some(v) => Ok(v),
            None => pt.read_fw_u32(mem, state_va + layout::RX_STATE_PRODUCER_OFFSET as u64),
        }
    }

    #[inline]
    fn write_host(
        &self,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
        state_va: u64,
        val: u32,
    ) -> Result {
        if self.host.write_u32_fast(val) {
            Ok(())
        } else {
            pt.write_fw_u32(mem, state_va, val)
        }
    }
}

#[derive(Copy, Clone, Debug)]
struct PeerRxCache {
    ev_s0: CachedRxPair,
    ev_s2: CachedRxPair,
    tr_s0: CachedRxPair,
    tr_s2: CachedRxPair,
}

impl PeerRxCache {
    const fn empty() -> Self {
        Self {
            ev_s0: CachedRxPair::empty(),
            ev_s2: CachedRxPair::empty(),
            tr_s0: CachedRxPair::empty(),
            tr_s2: CachedRxPair::empty(),
        }
    }
}

/// Data-driven non-blocking RX drainer shared by cold boot, serialized control
/// waits, and runtime completion polling across all ASC topologies.
pub(crate) struct RxDrainer {
    peers: [PeerRxChannels; 2],
    peer_cache: [PeerRxCache; 2],
    peer_count: usize,
    aux_credit_offsets: &'static [u64],
    aux_cache: [CachedRxPair; 8],
    ack_per_entry: bool,
    protocol: RxProtocol,
}

impl RxDrainer {
    /// Create a single-peer Apple9/10 RX drainer with optional auxiliary credit offsets.
    pub(crate) const fn new_single(
        event: ChannelDesc,
        trace: ChannelDesc,
        aux_credit_offsets: &'static [u64],
    ) -> Self {
        Self {
            peers: [
                PeerRxChannels { event, trace },
                PeerRxChannels {
                    event: ChannelDesc {
                        states: [0; 3],
                        ring: 0,
                    },
                    trace: ChannelDesc {
                        states: [0; 3],
                        ring: 0,
                    },
                },
            ],
            peer_cache: [PeerRxCache::empty(); 2],
            peer_count: 1,
            aux_credit_offsets,
            aux_cache: [CachedRxPair::empty(); 8],
            ack_per_entry: true,
            protocol: RxProtocol::Apple9Scheduled,
        }
    }

    /// Create a single-peer `13.5.0` (`G13`/`G14` M1/M2) RX drainer with
    /// 56-byte (`0x38`) `EventMsg` entries and 256-slot `KTrace` credits.
    pub(crate) const fn new_legacy_13_5(event: ChannelDesc, trace: ChannelDesc) -> Self {
        Self {
            peers: [
                PeerRxChannels { event, trace },
                PeerRxChannels {
                    event: ChannelDesc {
                        states: [0; 3],
                        ring: 0,
                    },
                    trace: ChannelDesc {
                        states: [0; 3],
                        ring: 0,
                    },
                },
            ],
            peer_cache: [PeerRxCache::empty(); 2],
            peer_count: 1,
            aux_credit_offsets: &[],
            aux_cache: [CachedRxPair::empty(); 8],
            ack_per_entry: true,
            protocol: RxProtocol::Legacy13_5,
        }
    }

    /// Create a dual-peer RX drainer for primary + secondary ASCs.
    pub(crate) const fn new_dual(primary: PeerRxChannels, secondary: PeerRxChannels) -> Self {
        Self {
            peers: [primary, secondary],
            peer_cache: [PeerRxCache::empty(); 2],
            peer_count: 2,
            aux_credit_offsets: &[],
            aux_cache: [CachedRxPair::empty(); 8],
            ack_per_entry: false,
            protocol: RxProtocol::Apple9Scheduled,
        }
    }

    /// Resolve and cache direct CPU pointers for all RX cursor pairs.
    pub(crate) fn cache_ptrs(&mut self, mem: &FirmwareMemory, pt: &FirmwarePageTables) {
        for i in 0..self.peer_count {
            let p = self.peers[i];
            self.peer_cache[i] = PeerRxCache {
                ev_s0: CachedRxPair::resolve(mem, pt, p.event.states[0]),
                ev_s2: CachedRxPair::resolve(mem, pt, p.event.states[2]),
                tr_s0: CachedRxPair::resolve(mem, pt, p.trace.states[0]),
                tr_s2: CachedRxPair::resolve(mem, pt, p.trace.states[2]),
            };
        }
        for (idx, &off) in self.aux_credit_offsets.iter().enumerate() {
            if idx < self.aux_cache.len() {
                self.aux_cache[idx] = CachedRxPair::resolve(mem, pt, layout::FW_VA_BASE + off);
            }
        }
    }

    /// Drain all pending RX reports and return mandatory credits across every
    /// configured ASC peer and auxiliary credit cursor without blocking.
    pub(crate) fn drain(
        &self,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
        mut expected_receipt: Option<(&ExpectedOperandReceipt, &mut bool)>,
        mut work_handler: Option<&mut dyn FnMut(RxReport) -> Result<bool>>,
    ) -> Result<RxDrainStats> {
        let mut stats = RxDrainStats::default();
        let mut wrote_any = false;

        for peer_idx in 0..self.peer_count {
            let p = self.peers[peer_idx];
            let pc = self.peer_cache[peer_idx];
            let ev_state0 = p.event.states[0];
            let ev_ring = p.event.states[1];
            let ev_state2 = p.event.states[2];

            // 1. Drain EventRx (256 slots × 0x48 bytes)
            if ev_state0 != 0 && ev_ring != 0 {
                let mut host = pc.ev_s0.read_host(mem, pt, ev_state0)?;
                let mut fw = pc.ev_s0.read_fw(mem, pt, ev_state0)?;
                if host >= 256 || fw >= 256 {
                    return Err(EIO);
                }
                let start_host = host;
                let mut stop = false;
                for _ in 0..256 {
                    if host == fw {
                        break;
                    }
                    let mut stop_after_ack = false;
                    if self.protocol == RxProtocol::Legacy13_5 {
                        let entry_va = ev_ring + (host as u64) * 0x38;
                        let mut raw = [0u8; 0x38];
                        pt.read_fw_bytes(mem, entry_va, &mut raw)?;
                        let tag = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                        match tag {
                            0 => {
                                // `EventMsg::Flag` (normal work/stamp notification).
                                stats.progress_reports += 1;
                            }
                            1 => {
                                pr_err!("gravity: peer{} 13.5.0 firmware fault event\n", peer_idx);
                                host = (host + 1) & 255;
                                pc.ev_s0.write_host(mem, pt, ev_state0, host)?;
                                dsb_sy();
                                return Err(ETIMEDOUT);
                            }
                            _ => {
                                // Consume auxiliary `13.5.0` events cleanly without stalling RX.
                                stats.work_events += 1;
                            }
                        }
                    } else {
                        let entry_va =
                            ev_ring + (host as u64) * (layout::RX_REPORT_ENTRY_SIZE as u64);
                        let mut raw = [0u8; layout::RX_REPORT_ENTRY_SIZE];
                        pt.read_fw_bytes(mem, entry_va, &mut raw)?;
                        let report = RxReport::decode(&raw).map_err(|_| EIO)?;

                        match report {
                            RxReport::Progress { .. } => {
                                stats.progress_reports += 1;
                            }
                            RxReport::OperandPoolReceipt(ref receipt) => {
                                let Some((expected, matched)) = expected_receipt.as_mut() else {
                                    pr_err!(
                                        "gravity: peer{} unexpected operand-pool receipt (host={} fw={})\n",
                                        peer_idx,
                                        host,
                                        fw
                                    );
                                    return Err(EIO);
                                };
                                if !expected.matches(receipt) {
                                    return Err(EIO);
                                }
                                **matched = true;
                                stats.operand_receipts += 1;
                            }
                            RxReport::TvbGrowth(_) | RxReport::TvbOutOfMemory(_) => {
                                let handler = work_handler.as_mut().ok_or(EIO)?;
                                if !handler(report)? {
                                    stop = true;
                                    break;
                                }
                                stats.work_events += 1;
                                if self.ack_per_entry {
                                    stop_after_ack = true;
                                }
                            }
                            RxReport::Timeout {
                                asid,
                                event_grid,
                                stamp,
                            } => {
                                let w = |off: usize| -> u32 {
                                    u32::from_le_bytes([
                                        raw[off],
                                        raw[off + 1],
                                        raw[off + 2],
                                        raw[off + 3],
                                    ])
                                };
                                pr_err!(
                                    "gravity: peer{} firmware fault/timeout (asid={} grid={} stamp={:#x} w08={:#x} w14..2c=[{:#x},{:#x},{:#x},{:#x},{:#x},{:#x},{:#x}])\n",
                                    peer_idx,
                                    asid,
                                    event_grid,
                                    stamp,
                                    w(0x08),
                                    w(0x14),
                                    w(0x18),
                                    w(0x1c),
                                    w(0x20),
                                    w(0x24),
                                    w(0x28),
                                    w(0x2c),
                                );
                                if let Some(handler) = work_handler.as_mut() {
                                    let _ = handler(report);
                                    stats.work_events += 1;
                                } else {
                                    host = (host + 1) & 255;
                                    pc.ev_s0.write_host(mem, pt, ev_state0, host)?;
                                    dsb_sy();
                                    return Err(ETIMEDOUT);
                                }
                            }
                            RxReport::Unknown(kind) => {
                                pr_err!(
                                    "gravity: peer{} unknown RX report kind={}\n",
                                    peer_idx,
                                    kind
                                );
                                host = (host + 1) & 255;
                                pc.ev_s0.write_host(mem, pt, ev_state0, host)?;
                                dsb_sy();
                                return Err(EIO);
                            }
                        }
                    }

                    host = (host + 1) & 255;
                    if self.ack_per_entry {
                        pc.ev_s0.write_host(mem, pt, ev_state0, host)?;
                        wrote_any = true;
                        if stop_after_ack {
                            break;
                        }
                        fw = pc.ev_s0.read_fw(mem, pt, ev_state0)?;
                        if fw >= 256 {
                            return Err(EIO);
                        }
                    }
                }
                if !self.ack_per_entry && host != start_host {
                    let target = if !stop && host == fw { fw } else { host };
                    pc.ev_s0.write_host(mem, pt, ev_state0, target)?;
                    wrote_any = true;
                }
            }

            // 2. Return secondary EventRx credit cursor when populated (state[2])
            if !self.ack_per_entry && ev_state2 != 0 {
                let c2 = pc.ev_s2.read_host(mem, pt, ev_state2)?;
                let p2 = pc.ev_s2.read_fw(mem, pt, ev_state2)?;
                if c2 >= 256 || p2 >= 256 {
                    return Err(EIO);
                }
                if c2 != p2 {
                    pc.ev_s2.write_host(mem, pt, ev_state2, p2)?;
                    wrote_any = true;
                    stats.aux_credits += p2.wrapping_sub(c2) & 255;
                }
            }

            // 3. Return TraceRx / KTrace credits (`512` slots on Apple9/10, `256` on `13.5.0`)
            let trace_slots: u32 = match self.protocol {
                RxProtocol::Apple9Scheduled => 512,
                RxProtocol::Legacy13_5 => 256,
            };
            let trace_mask = trace_slots - 1;
            let trace_pairs: &[(u64, CachedRxPair)] = if self.ack_per_entry {
                &[(p.trace.states[0], pc.tr_s0)]
            } else {
                &[(p.trace.states[0], pc.tr_s0), (p.trace.states[2], pc.tr_s2)]
            };
            for &(state_va, pair) in trace_pairs {
                if state_va == 0 {
                    continue;
                }
                let c = pair.read_host(mem, pt, state_va)?;
                let pr = pair.read_fw(mem, pt, state_va)?;
                if c >= trace_slots || pr >= trace_slots {
                    return Err(EIO);
                }
                if c != pr {
                    pair.write_host(mem, pt, state_va, pr)?;
                    wrote_any = true;
                    stats.trace_credits += pr.wrapping_sub(c) & trace_mask;
                }
            }
        }

        // 4. Return data-driven auxiliary telemetry credit cursors (if configured)
        for (idx, &off) in self.aux_credit_offsets.iter().enumerate() {
            let state = layout::FW_VA_BASE + off;
            let pair = if idx < self.aux_cache.len() {
                self.aux_cache[idx]
            } else {
                CachedRxPair::empty()
            };
            let c = pair.read_host(mem, pt, state)?;
            let pr = pair.read_fw(mem, pt, state)?;
            if c >= 256 || pr >= 256 {
                return Err(EIO);
            }
            if c != pr {
                pair.write_host(mem, pt, state, pr)?;
                wrote_any = true;
                stats.aux_credits += pr.wrapping_sub(c) & 255;
            }
        }

        if wrote_any {
            dsb_sy();
        }
        Ok(stats)
    }
}
