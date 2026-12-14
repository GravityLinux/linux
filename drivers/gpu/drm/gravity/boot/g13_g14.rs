// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Single-ASC M1/M2 cold firmware boot for Apple M1 & M2 GPUs
//! (`G13G`/`S`/`C`/`D` and `G14G`/`S`/`C`/`D`), pinned to firmware `13.5.0`.
//!
//! Builds the complete `13.5.0` firmware `InitData` object graph (`HwDataA`,
//! `HwDataB`, `Globals`, `RuntimePointers`, `FwStatus`, per-stage stats,
//! 25-slot MMIO aperture table, `buffer_mgr_ctl` dual-mapped page, and all
//! TX/RX ring channels), boots RTKit, publishes `InitData`, waits for firmware
//! initialization (`Globals.do_init == 0`), and sends the opening `Initialize`
//! device-control message.

use core::sync::atomic::{
    AtomicBool,
    AtomicU64,
    Ordering, //
};

use kernel::{
    device::{
        Bound,
        Device, //
    },
    io::Io,
    platform,
    prelude::*,
    soc::apple::rtkit,
    sync::Arc,
    time::{
        delay::fsleep,
        Delta,
        Instant,
        Monotonic, //
    }, //
};

use crate::{
    boot::{
        AscPeer,
        AscPeerData,
        AscRtkitOps,
        BootState,
        FirmwareSession,
        BOOT_TIMEOUT_MS, //
    },
    channel::{
        ChannelDesc,
        CursorBacking,
        OuterTxChannel, //
    },
    control::ControlChannel,
    driver::{
        AscIoMem,
        SgxIoMem, //
    },
    dt::DeviceTreeConfig,
    fw::{
        initdata::{
            DevCtrlState,
            FirmwareRole,
            InitDataG13,
            InitDataG14X, //
        },
        microseq::DekkerHandoffHeader,
        proto::{
            encode_publish_initdata,
            ChannelIndex,
            RtkitEndpoint, //
        },
        softfp::SoftF32,
        WireError, //
    },
    hw::{
        g13_g14::{
            soc_config_for_chip,
            G13G14SocConfig,
            BUFMGR_CTL_HIGH_VA,
            BUFMGR_CTL_LOW_VA,
            IOVA_UNK_PAGE,
            TIMESTAMP_G13_G14, //
        },
        regs::{
            asc,
            uat, //
        },
        ChipConfig,
        GpuRevision,
        HardwareId,
        TimestampSpec, //
    },
    mem::{
        dsb_sy,
        tlbi_vmalle1os,
        FirmwareMemory, //
    },
    pgtable::FirmwarePageTables,
    rx::RxDrainer, //
};

/// Base firmware VA for M1/M2 (`13.5.0`) boot objects (`0xffff_ffa0_0020_0000`).
const G13_G14_BOOT_VA_BASE: u64 = 0xffff_ffa0_0020_0000;
/// Base firmware VA for M1/M2 (`13.5.0`) firmware MMIO aperture mappings.
const G13_G14_MMIO_VA_BASE: u64 = 0xffff_ffae_0000_0000;
/// Number of `IOMapping` entries in `13.5.0` `HwDataB`.
const IO_MAPPING_COUNT: usize = 25;
/// Number of entries in each `13.5.0` work/control/RX channel ring.
const RING_ENTRIES: usize = 0x100;
/// `DeviceControlMsg::Initialize` discriminant on `13.5.0`.
const DEVCTL_INITIALIZE_OP: u32 = 0x19;

// ============================================================================
// Exact `#[repr(C)]` cursor writer for `13.5.0` `InitData` structures
// ============================================================================

struct InitWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> InitWriter<'a> {
    fn new(buf: &'a mut [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn pos(&self) -> usize {
        self.pos
    }

    #[inline]
    fn align(&mut self, a: usize) -> Result<(), WireError> {
        let next = (self.pos + a - 1) & !(a - 1);
        if next > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..next].fill(0);
        self.pos = next;
        Ok(())
    }

    #[inline]
    fn pad(&mut self, n: usize) -> Result<(), WireError> {
        let next = self.pos.checked_add(n).ok_or(WireError::InvalidSize)?;
        if next > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..next].fill(0);
        self.pos = next;
        Ok(())
    }

    #[inline]
    fn fill(&mut self, n: usize, byte: u8) -> Result<(), WireError> {
        let next = self.pos.checked_add(n).ok_or(WireError::InvalidSize)?;
        if next > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..next].fill(byte);
        self.pos = next;
        Ok(())
    }

    #[inline]
    fn u8(&mut self, v: u8) -> Result<(), WireError> {
        if self.pos + 1 > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos] = v;
        self.pos += 1;
        Ok(())
    }

    #[inline]
    fn u16(&mut self, v: u16) -> Result<(), WireError> {
        self.align(2)?;
        if self.pos + 2 > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..self.pos + 2].copy_from_slice(&v.to_le_bytes());
        self.pos += 2;
        Ok(())
    }

    #[inline]
    fn i16(&mut self, v: i16) -> Result<(), WireError> {
        self.u16(v as u16)
    }

    #[inline]
    fn u32(&mut self, v: u32) -> Result<(), WireError> {
        self.align(4)?;
        if self.pos + 4 > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..self.pos + 4].copy_from_slice(&v.to_le_bytes());
        self.pos += 4;
        Ok(())
    }

    #[inline]
    fn i32(&mut self, v: i32) -> Result<(), WireError> {
        self.u32(v as u32)
    }

    #[inline]
    fn f32(&mut self, v: SoftF32) -> Result<(), WireError> {
        self.u32(v.to_bits())
    }

    #[inline]
    fn u32_packed(&mut self, v: u32) -> Result<(), WireError> {
        if self.pos + 4 > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..self.pos + 4].copy_from_slice(&v.to_le_bytes());
        self.pos += 4;
        Ok(())
    }

    #[inline]
    fn u64_packed(&mut self, v: u64) -> Result<(), WireError> {
        if self.pos + 8 > self.buf.len() {
            return Err(WireError::InvalidSize);
        }
        self.buf[self.pos..self.pos + 8].copy_from_slice(&v.to_le_bytes());
        self.pos += 8;
        Ok(())
    }

    #[inline]
    fn finish(mut self, struct_align: usize) -> Result<usize, WireError> {
        self.align(struct_align)?;
        Ok(self.pos)
    }
}

/// Simple page-aligned firmware high-VA bump allocator used during cold boot.
struct FwBump {
    cursor: u64,
}

impl FwBump {
    fn new(base: u64) -> Self {
        Self { cursor: base }
    }

    fn alloc_and_map(
        &mut self,
        dev: &Device<Bound>,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
        size: usize,
        pte_flags: u64,
    ) -> Result<u64> {
        let page = uat::PAGE_SIZE;
        let aligned = (size.max(page) + page - 1) & !(page - 1);
        let va = self.cursor;
        self.cursor = self.cursor.checked_add(aligned as u64).ok_or(ENOMEM)?;
        let mut off = 0usize;
        while off < aligned {
            let pa = mem.alloc_dma(dev, page)?;
            pt.map_fw_range(dev, mem, va + off as u64, pa, page, pte_flags, false)?;
            off += page;
        }
        Ok(va)
    }

    fn reserve_va(&mut self, size: usize) -> Result<u64> {
        let page = uat::PAGE_SIZE;
        let aligned = (size.max(page) + page - 1) & !(page - 1);
        let va = self.cursor;
        self.cursor = self.cursor.checked_add(aligned as u64).ok_or(ENOMEM)?;
        Ok(va)
    }
}

/// Resolved `13.5.0` power parameters derived from DT OPPs + SoC defaults.
struct PowerParams {
    period_ms: u32,
    clocks_per_period: u32,
    max_power_mw: u32,
    perf_base_pstate: u32,
    perf_max_pstate: u32,
    max_freq_mhz: u32,
    perf_tgt_util: u32,
    fast_die0_release_temp: u32,
    min_sram_mv: u32,
}

impl PowerParams {
    fn derive(soc: &G13G14SocConfig, dt: &DeviceTreeConfig) -> Self {
        let period_ms = dt.power.power_sample_period_ms.unwrap_or(1).max(1);
        let clocks_per_period = dt
            .power
            .power_sample_period_aic_clks
            .unwrap_or((soc.base_clock_hz / 1000) * period_ms);
        let max_power_mw = dt
            .power
            .max_power_mw
            .unwrap_or(soc.default_max_power_mw)
            .max(1000);
        let num_opps = dt.core_opps.len().max(2).min(16);
        let perf_max_pstate = (num_opps - 1) as u32;
        let perf_base_pstate = 1u32.min(perf_max_pstate);
        let max_freq_mhz = (dt.max_freq_mhz() as u32).max(1200);
        let perf_tgt_util = dt.power.perf_tgt_utilization.unwrap_or(85);
        let fast_die0_release_temp = dt.power.fast_die0_release_temp.unwrap_or(80);
        let min_sram_mv = dt.power.csafr_min_sram_uv.unwrap_or(750_000) / 1000;
        Self {
            period_ms,
            clocks_per_period,
            max_power_mw,
            perf_base_pstate,
            perf_max_pstate,
            max_freq_mhz,
            perf_tgt_util,
            fast_die0_release_temp,
            min_sram_mv,
        }
    }
}

fn gpu_rev_id(rev: GpuRevision, is_g14x: bool) -> u32 {
    let raw = match rev {
        GpuRevision::A0 => 1,
        GpuRevision::A1 => 2,
        GpuRevision::B0 => 3,
        GpuRevision::B1 => 4,
        GpuRevision::C0 => 5,
        GpuRevision::C1 => 6,
        GpuRevision::Unknown(_) => 1,
    };
    if is_g14x && raw == 4 {
        3
    } else {
        raw
    }
}

fn write_hw_shared1(w: &mut InitWriter<'_>, soc: &G13G14SocConfig) -> Result<(), WireError> {
    for i in 0..16 {
        let v = soc.shared1_tab.get(i).copied().unwrap_or(0);
        w.i32(v)?;
    }
    w.pad(0x60)?; // unk_44
    w.u32(soc.shared1_a4)?; // unk_a4
    w.u32(0)?; // unk_a8
    Ok(())
}

fn write_curve(
    w: &mut InitWriter<'_>,
    unk_0: u32,
    unk_4: u32,
    t1: &[u16],
    t2: &[i16],
    t3: &[[i32; 16]; 8],
) -> Result<(), WireError> {
    w.u32(unk_0)?;
    w.u32(unk_4)?;
    let t1_fill = t1.first().copied().unwrap_or(0xffff);
    for i in 0..16 {
        w.u16(t1.get(i).copied().unwrap_or(t1_fill))?;
    }
    let t2_fill = t2.first().copied().unwrap_or(0x0f07);
    for i in 0..16 {
        w.i16(t2.get(i).copied().unwrap_or(t2_fill))?;
    }
    for row in t3 {
        for &val in row {
            w.i32(val)?;
        }
    }
    Ok(())
}

fn compute_g14_curves(
    soc: &G13G14SocConfig,
    dt: &DeviceTreeConfig,
) -> Option<([u16; 16], usize, [[i32; 16]; 8])> {
    let curve_cfg = soc.shared2_curves?;
    let mut t1 = [0xffffu16; 16];
    let mut t3 = [[0x03ff_ffffi32; 16]; 8];
    let n = dt.core_opps.len().min(curve_cfg.t3_coefs.len()).min(16);
    for (i, opp) in dt.core_opps.iter().enumerate().take(n) {
        let coef = curve_cfg.t3_coefs[i];
        if coef == 0 {
            t1[i] = 0xffff;
            continue;
        }
        let f_khz = (opp.freq_hz / 1000).max(1);
        let v_max = (opp
            .core_microvolts
            .iter()
            .copied()
            .max()
            .unwrap_or(750_000)
            / 1000)
            .max(1) as u64;
        t1[i] = ((1_000_000_000u64 * u64::from(curve_cfg.t1_coef)) / (f_khz * v_max))
            .min(u64::from(u16::MAX)) as u16;
        for (j, &scale) in curve_cfg.t3_scales.iter().enumerate().take(8) {
            t3[j][i] = ((u64::from(coef) * 1_000_000_100u64 * u64::from(scale))
                / (f_khz * v_max * 6))
                .min(i32::MAX as u64) as i32;
        }
    }
    Some((t1, n.max(1), t3))
}

fn write_hw_shared2(
    w: &mut InitWriter<'_>,
    soc: &G13G14SocConfig,
    dt: &DeviceTreeConfig,
) -> Result<(), WireError> {
    for i in 0..10 {
        w.i32(soc.shared2_tab.get(i).copied().unwrap_or(0))?;
    }
    w.fill(0x10, 0xff)?; // unk_28
    if let (Some(curve_cfg), Some((t1, t1_len, t3))) =
        (soc.shared2_curves, compute_g14_curves(soc, dt))
    {
        w.pad(5 * 4)?; // g14.unk_0
        w.u32(0x0600_0000)?; // g14.unk_14
        w.pad(8 * 4)?; // g14.unk_18
        let empty_t3 = [[0x03ff_ffffi32; 16]; 8];
        write_curve(w, 0, 0x2000_0000, &[0xffff], &[0x0f07], &empty_t3)?;
        write_curve(w, 7, 0x8000_0000, &t1[..t1_len], curve_cfg.t2, &t3)?;
    } else {
        // HwDataShared2G14 size = 5*4 + 4 + 8*4 + 2*(8 + 32 + 32 + 512) = 56 + 1168 = 1224 = 0x4c8
        w.pad(0x4c8)?;
    }
    w.u32(0)?; // unk_500
    w.u32(0)?; // unk_504
    w.u32(soc.shared2_unk_508)?; // unk_508
    w.u32(0)?; // unk_50c
    Ok(())
}

fn write_hw_shared3(w: &mut InitWriter<'_>, soc: &G13G14SocConfig) -> Result<(), WireError> {
    if !soc.shared3_tab.is_empty() {
        w.u32(1)?; // unk_0
        w.u32(500)?; // unk_4
        w.u32(soc.shared3_unk)?; // unk_8
        for i in 0..16 {
            w.u32(soc.shared3_tab.get(i).copied().unwrap_or(0))?;
        }
        w.u32(1)?; // unk_4c
    } else {
        w.pad(0x50)?;
    }
    Ok(())
}

fn encode_hwdata_a(
    soc: &G13G14SocConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    pwr: &PowerParams,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let f_one = SoftF32::ONE;
    let f_zero = SoftF32::ZERO;
    let f_65536 = SoftF32::from_u32(65_536);
    let period_s = SoftF32::from_u32(pwr.period_ms) / SoftF32::from_u32(1000);
    let base_clock_khz = soc.base_clock_hz / 1000;
    let clocks_per_period_coarse = base_clock_khz * pwr.period_ms;

    let base_ps_scaled = 100 * pwr.perf_base_pstate;
    let max_ps_scaled = 100 * pwr.perf_max_pstate;
    let boost_ps_count = pwr.perf_max_pstate.saturating_sub(pwr.perf_base_pstate);

    let pwr_filter_a = f_one / SoftF32::from_u32(10);
    let ppm_tc_ms = 50u32;
    let ppm_tc_periods = (ppm_tc_ms / pwr.period_ms).max(1);
    let ppm_tc_ms_rounded = ppm_tc_periods * pwr.period_ms;
    let ppm_filter_a = f_one / SoftF32::from_u32(ppm_tc_periods);
    let perf_filter_a = f_one / SoftF32::from_u32(10);
    let perf_filter_a2 = f_one / SoftF32::from_u32(4);
    let avg_pwr_tgt_tc = 50u32;
    let avg_pwr_tgt_a = f_one / SoftF32::from_u32(avg_pwr_tgt_tc);
    let avg_pwr_tc_ms = 100u32;
    let avg_pwr_tc_periods = (avg_pwr_tc_ms / pwr.period_ms).max(1);
    let avg_pwr_tc_ms_rounded = avg_pwr_tc_periods * pwr.period_ms;
    let avg_pwr_filter_a = f_one / SoftF32::from_u32(avg_pwr_tc_periods);
    let se_tc = 25u32;
    let se_tc_1 = 100u32;
    let se_a = f_one / SoftF32::from_u32(se_tc);
    let se_a_1 = f_one / SoftF32::from_u32(se_tc_1);

    let pwr_min_duty = 40u32;
    let pwr_pstate_related_k = (-SoftF32::from_u32(max_ps_scaled)) / SoftF32::from_u32(pwr.max_power_mw);
    let pwr_pstate_max_dc_offset = (pwr_min_duty as i32) - (max_ps_scaled as i32);
    let boost_k = SoftF32::from_u32(boost_ps_count) / SoftF32::from_bits(0x3f73_3333); // / 0.95

    let max_cores_per_cluster: usize = if soc.is_g14x { 16 } else { 8 };
    let total_clusters = (usize::from(hw_id.clusters_per_die) * usize::from(hw_id.num_dies))
        .max(1)
        .min(8);

    let mut w = InitWriter::new(out);
    w.u32(0)?; // unk_0
    w.u32(pwr.clocks_per_period)?; // clocks_per_period
    w.u32(pwr.clocks_per_period)?; // clocks_per_period_2 (V >= 13.0b4)
    w.u32(0)?; // unk_8
    w.u32(4)?; // pwr_status
    w.f32(f_one)?; // unk_10
    w.pad(5 * 4)?; // unk_14..unk_24
    w.u32(1)?; // actual_pstate
    w.u32(1)?; // tgt_pstate
    w.u32(0)?; // unk_30
    w.u32(0)?; // cur_pstate
    w.u32(0)?; // unk_38
    w.u32(0)?; // unk_3c_0
    w.u32(base_ps_scaled)?; // base_pstate_scaled
    w.u32(1)?; // unk_40
    w.u32(max_ps_scaled)?; // max_pstate_scaled
    w.u32(0)?; // unk_48
    w.u32(100)?; // min_pstate_scaled
    w.f32(f_zero)?; // freq_mhz
    w.pad(0x20)?; // unk_54
    w.u32(0)?; // unk_74_0
    let opp_cnt = dt.core_opps.len().max(2).min(16);
    for i in 0..16 {
        w.f32(if i < opp_cnt { soc.sram_k } else { f_zero })?;
    }
    w.pad(0x100)?; // unk_b4
    w.u32(0)?; // unk_1b4
    w.u32(0)?; // temp_c
    w.u32(0)?; // avg_power_mw
    w.u64_packed(0)?; // update_ts
    w.u32(0)?; // unk_1c8
    w.pad(0x478)?; // unk_1cc
    w.pad(0x08)?; // pad_644
    w.u32(625)?; // unk_64c
    w.u32(0)?; // unk_650
    w.u32(0)?; // pad_654
    w.f32(f_one - pwr_filter_a)?; // pwr_filter_a_neg
    w.u32(0)?; // pad_65c
    w.f32(pwr_filter_a)?; // pwr_filter_a
    w.u32(0)?; // pad_664
    w.f32(SoftF32::from_bits(0x3ca3_d70a))?; // pwr_integral_gain (~0.02)
    w.u32(0)?; // pad_66c
    w.f32(f_zero)?; // pwr_integral_min_clamp
    w.f32(SoftF32::from_u32(pwr.max_power_mw))?; // max_power_1
    w.f32(SoftF32::from_bits(0x3d4c_cccd))?; // pwr_proportional_gain (~0.05)
    w.u32(0)?; // pad_67c
    w.f32(pwr_pstate_related_k)?; // pwr_pstate_related_k
    w.i32(pwr_pstate_max_dc_offset)?; // pwr_pstate_max_dc_offset
    w.u32(0)?; // unk_688
    w.u32(max_ps_scaled)?; // max_pstate_scaled_2
    w.u32(0)?; // pad_690
    w.u32(0)?; // unk_694
    w.u32(pwr.max_power_mw)?; // max_power_2
    w.pad(0x18)?; // pad_69c
    w.u32(0)?; // unk_6b4
    w.pad(0x10)?; // unk_6b8_0
    w.u32(max_ps_scaled)?; // max_pstate_scaled_3
    w.u32(0)?; // unk_6bc
    w.pad(0x14)?; // pad_6c0
    w.u32(ppm_tc_periods * 4)?; // ppm_filter_tc_periods_x4
    w.u32(0)?; // unk_6d8
    w.u32(0)?; // pad_6dc
    w.f32(f_one - ppm_filter_a)?; // ppm_filter_a_neg
    w.u32(0)?; // pad_6e4
    w.f32(ppm_filter_a)?; // ppm_filter_a
    w.u32(0)?; // pad_6ec
    w.f32(SoftF32::from_bits(0x40a0_0000) * period_s)?; // ppm_ki_dt
    w.u32(0)?; // pad_6f4
    w.u32(0)?; // pwr_integral_min_clamp_2
    w.f32(f_65536)?; // unk_6fc
    w.f32(SoftF32::from_bits(0x40a0_0000))?; // ppm_kp
    w.u32(0)?; // pad_704
    w.u32(0)?; // unk_708
    w.u32(pwr_min_duty)?; // pwr_min_duty_cycle
    w.u32(max_ps_scaled)?; // max_pstate_scaled_4
    w.u32(0)?; // unk_714
    w.u32(0)?; // pad_718
    w.f32(f_zero)?; // unk_71c
    w.u32(pwr.max_power_mw)?; // max_power_3
    w.u32(0)?; // cur_power_mw_2
    w.u32(ppm_tc_ms)?; // ppm_filter_tc_ms
    w.u32(0)?; // unk_72c
    w.u32(ppm_tc_ms_rounded * base_clock_khz)?; // ppm_filter_tc_clks
    w.u32(0)?; // unk_730_4
    w.u32(0)?; // unk_730_8
    w.u32(0)?; // unk_730_c
    w.f32(f_zero)?; // unk_730
    w.pad(5 * 4)?; // unk_734..unk_744
    w.pad(4 * 4)?; // unk_748
    w.u32(0)?; // unk_758
    w.u32(pwr.perf_tgt_util)?; // perf_tgt_utilization
    w.u32(0)?; // pad_760
    w.u32(100)?; // perf_boost_min_util
    w.u32(25)?; // perf_boost_ce_step
    w.u32(6)?; // perf_reset_iters
    w.u32(0)?; // pad_770
    w.u32(6)?; // unk_774
    w.u32(1)?; // unk_778
    w.u32(15)?; // perf_filter_drop_threshold
    w.f32(f_one - perf_filter_a)?; // perf_filter_a_neg
    w.f32(f_one - perf_filter_a2)?; // perf_filter_a2_neg
    w.f32(perf_filter_a)?; // perf_filter_a
    w.f32(perf_filter_a2)?; // perf_filter_a2
    w.f32(SoftF32::from_bits(0x4100_0000))?; // perf_ki (8.0)
    w.f32(SoftF32::from_bits(0x4080_0000))?; // perf_ki2 (4.0)
    w.f32(SoftF32::from_u32(100))?; // perf_integral_min_clamp
    w.f32(SoftF32::from_u32(95))?; // unk_79c
    w.f32(SoftF32::from_bits(0x4120_0000))?; // perf_kp (10.0)
    w.f32(SoftF32::from_bits(0x40a0_0000))?; // perf_kp2 (5.0)
    w.f32(boost_k)?; // boost_state_unk_k
    w.u32(base_ps_scaled)?; // base_pstate_scaled_2
    w.u32(max_ps_scaled)?; // max_pstate_scaled_5
    w.u32(base_ps_scaled)?; // base_pstate_scaled_3
    w.u32(0)?; // pad_7b8
    w.f32(f_zero)?; // perf_cur_utilization
    w.u32(pwr.perf_tgt_util)?; // perf_tgt_utilization_2
    w.pad(0x18)?; // pad_7c4
    w.u32(0)?; // unk_7dc
    w.pad(0x10)?; // unk_7e0_0
    w.u32(base_ps_scaled)?; // base_pstate_scaled_4
    w.u32(0)?; // pad_7e4
    w.pad(0x14)?; // unk_7e8
    w.f32(f_65536)?; // unk_7fc
    w.f32(SoftF32::from_u32(pwr_min_duty))?; // pwr_min_duty_cycle_2
    w.f32(SoftF32::from_u32(max_ps_scaled))?; // max_pstate_scaled_6
    w.u32(pwr.max_freq_mhz)?; // max_freq_mhz
    w.u32(0)?; // pad_80c
    w.u32(0)?; // unk_810
    w.u32(0)?; // pad_814
    w.u32(pwr_min_duty)?; // pwr_min_duty_cycle_3
    w.u32(0)?; // unk_81c
    w.u32(0)?; // pad_820
    w.f32(SoftF32::from_u32(100))?; // min_pstate_scaled_4
    w.u32(max_ps_scaled)?; // max_pstate_scaled_7
    w.u32(0)?; // unk_82c
    w.f32(SoftF32::from_bits(0x3f4c_cccd))?; // unk_alpha_neg (0.8)
    w.f32(SoftF32::from_bits(0x3e4c_cccd))?; // unk_alpha (0.2)
    w.u32(0)?; // unk_838
    w.u32(0)?; // unk_83c
    w.pad(0x2c)?; // pad_840
    w.u32(0)?; // unk_86c
    w.u64_packed(soc.fast_sensor_mask[0])?; // fast_die0_sensor_mask
    if soc.is_g14x {
        w.u64_packed(soc.fast_sensor_mask[1])?; // fast_die1_sensor_mask
    }
    w.u32(100 * pwr.fast_die0_release_temp)?; // fast_die0_release_temp_cc
    w.i32(soc.da_unk_87c)?; // unk_87c
    w.u32(4)?; // unk_880
    w.u32(0)?; // unk_884
    w.u32(0)?; // pad_888
    w.u32(0)?; // unk_88c
    w.u32(0)?; // pad_890
    w.f32(f_one)?; // unk_894
    w.u32(0)?; // pad_898
    w.f32(SoftF32::from_bits(0x3f80_0000) * period_s)?; // fast_die0_ki_dt
    w.u32(0)?; // pad_8a0
    w.u32(0)?; // unk_8a4
    w.f32(f_65536)?; // unk_8a8
    w.f32(SoftF32::from_bits(0x4120_0000))?; // fast_die0_kp
    w.u32(0)?; // pad_8b0
    w.u32(0)?; // unk_8b4
    w.u32(pwr_min_duty)?; // pwr_min_duty_cycle_4
    w.u32(max_ps_scaled)?; // max_pstate_scaled_8
    w.u32(max_ps_scaled)?; // max_pstate_scaled_9
    w.u32(100 * 5)?; // fast_die0_prop_tgt_delta
    w.u32(0)?; // unk_8c8
    w.u32(soc.da_unk_8cc)?; // unk_8cc
    w.pad(0x14)?; // pad_8d0
    w.pad(0x10)?; // unk_8e4_0
    w.u32(0)?; // unk_8e4
    w.u32(0)?; // unk_8e8
    w.u32(max_ps_scaled)?; // max_pstate_scaled_10
    w.u32(0)?; // unk_8f0
    w.u32(0)?; // unk_8f4
    w.u32(0)?; // pad_8f8
    w.u32(0)?; // pad_8fc
    w.pad(0x24)?; // unk_900

    // unk_coef_a1 & unk_coef_a2: [8][max_cores_per_cluster] F32 each
    for _copy in 0..2 {
        for c in 0..8 {
            let slice = if c < total_clusters {
                soc.unk_coef_a.get(c).copied().unwrap_or(&[])
            } else {
                &[]
            };
            for k in 0..max_cores_per_cluster {
                w.f32(slice.get(k).copied().unwrap_or(f_zero))?;
            }
        }
    }

    w.pad(0x70)?; // pad_b24
    w.u32(max_ps_scaled)?; // max_pstate_scaled_11
    w.u32(0)?; // freq_with_off
    w.u32(0)?; // unk_b9c
    w.u64_packed(0)?; // unk_ba0
    w.u64_packed(0)?; // unk_ba8
    w.u32(0)?; // unk_bb0
    w.u32(0)?; // unk_bb4
    w.pad(0x200)?; // pad_bb8_0 (V >= 13.3)
    w.pad(0x08)?; // pad_bb8_200 (V >= 13.5)
    w.pad(0x74)?; // pad_bb8
    w.u32(1)?; // unk_c2c
    w.u32(0)?; // power_zone_count
    w.u32(pwr.max_power_mw)?; // max_power_4
    w.u32(pwr.max_power_mw)?; // max_power_5
    w.u32(pwr.max_power_mw)?; // max_power_6
    w.u32(0)?; // unk_c40
    w.f32(f_zero)?; // unk_c44
    w.f32(f_one - avg_pwr_tgt_a)?; // avg_power_target_filter_a_neg
    w.f32(avg_pwr_tgt_a)?; // avg_power_target_filter_a
    w.u32(4 * avg_pwr_tgt_tc)?; // avg_power_target_filter_tc_x4
    w.u32(pwr.period_ms * avg_pwr_tgt_tc)?; // avg_power_target_filter_tc_xperiod
    w.u32(pwr.period_ms * avg_pwr_tgt_tc * base_clock_khz)?; // avg_power_target_filter_tc_clks
    w.u32(0)?; // unk_c58_4
    // power_zones: 5 * PowerZone (10 * 4 = 40 B each = 200 B on V >= 13.0b4)
    w.pad(5 * 40)?;
    w.u32(4 * avg_pwr_tc_periods)?; // avg_power_filter_tc_periods_x4
    w.u32(0)?; // unk_cfc
    w.u32(0)?; // unk_d00
    w.f32(f_one - avg_pwr_filter_a)?; // avg_power_filter_a_neg
    w.u32(0)?; // unk_d08
    w.f32(avg_pwr_filter_a)?; // avg_power_filter_a
    w.u32(0)?; // unk_d10
    w.f32(SoftF32::from_bits(0x3f80_0000) * period_s)?; // avg_power_ki_dt
    w.u32(0)?; // unk_d18
    w.u32(0)?; // unk_d1c
    w.f32(f_65536)?; // unk_d20
    w.f32(SoftF32::from_bits(0x40a0_0000))?; // avg_power_kp
    w.u32(0)?; // unk_d28
    w.u32(0)?; // unk_d2c
    w.u32(pwr_min_duty)?; // avg_power_min_duty_cycle
    w.u32(max_ps_scaled)?; // max_pstate_scaled_12
    w.u32(max_ps_scaled)?; // max_pstate_scaled_13
    w.u32(0)?; // unk_d3c
    w.f32(SoftF32::from_u32(pwr.max_power_mw))?; // max_power_7
    w.u32(pwr.max_power_mw)?; // max_power_8
    w.u32(0)?; // unk_d48
    w.u32(avg_pwr_tc_ms)?; // avg_power_filter_tc_ms
    w.u32(0)?; // unk_d50
    w.u32(avg_pwr_tc_ms_rounded * base_clock_khz)?; // avg_power_filter_tc_clks
    w.pad(0x0c)?; // unk_d54_4
    w.pad(0x10)?; // unk_d54
    w.u32(max_ps_scaled)?; // max_pstate_scaled_14
    w.pad(0x24)?; // unk_d68
    // T81xxData (17 * 4 = 0x44 B; zeroed on V >= 13.3)
    w.pad(0x44)?;
    w.pad(0x40)?; // unk_dd0
    w.pad(0x10)?; // unk_e10_pad (V >= 13.2)

    // HwDataA130Extra (0x1b8 B on V >= 13.0b4):
    w.pad(0x38)?; // unk_0
    w.u32(4)?; // unk_38
    w.u32(8000)?; // unk_3c
    w.u32(2500)?; // gpu_se_inactive_threshold
    w.u32(0)?; // unk_44
    w.i32(-1)?; // gpu_se_engagement_criteria
    w.u32(0)?; // gpu_se_reset_criteria
    w.u32(0)?; // unk_50
    w.u32(50)?; // unk_54
    w.u32(1)?; // unk_58
    w.u32(0)?; // unk_5c
    w.f32(f_one - se_a)?; // gpu_se_filter_a_neg
    w.f32(f_one - se_a_1)?; // gpu_se_filter_1_a_neg
    w.f32(se_a)?; // gpu_se_filter_a
    w.f32(se_a_1)?; // gpu_se_filter_1_a
    w.f32(f_zero)?; // gpu_se_ki_dt
    w.f32(f_zero)?; // gpu_se_ki_1_dt
    w.f32(f_zero)?; // unk_78
    w.f32(f_65536)?; // unk_7c
    w.f32(f_zero)?; // gpu_se_kp
    w.f32(f_zero)?; // gpu_se_kp_1
    w.u32(0)?; // unk_88
    w.u32(100)?; // unk_8c (V >= 13.3)
    w.u32(max_ps_scaled)?; // max_pstate_scaled_1
    w.u32(0)?; // unk_94
    w.u32(0)?; // unk_98
    w.f32(SoftF32::from_u32(8000))?; // unk_9c
    w.u32(1400)?; // unk_a0
    w.u32(0)?; // unk_a4
    w.u32(se_tc * pwr.period_ms)?; // gpu_se_filter_time_constant_ms
    w.u32(se_tc_1 * pwr.period_ms)?; // gpu_se_filter_time_constant_1_ms
    w.u64_packed(u64::from(se_tc * clocks_per_period_coarse))?; // clks
    w.u64_packed(u64::from(se_tc_1 * clocks_per_period_coarse))?; // clks_1
    w.u32(0)?; // unk_c0
    w.f32(f_65536)?; // unk_c4
    w.pad(0x4c)?; // unk_c8
    w.f32(f_65536)?; // unk_114
    w.u32(0)?; // unk_118
    w.u32(0)?; // unk_11c
    w.u32(0)?; // unk_120
    w.u32(40)?; // unk_124
    w.u32(max_ps_scaled)?; // max_pstate_scaled_2
    w.pad(0x8c)?; // unk_12c

    w.pad(0x0c)?; // unk_e10
    w.u64_packed(soc.fast_sensor_mask[0])?; // fast_die0_sensor_mask_2
    if soc.is_g14x {
        w.u64_packed(soc.fast_sensor_mask[1])?; // fast_die1_sensor_mask_2
    }
    w.u32(soc.da_unk_e24)?; // unk_e24
    w.u32(1)?; // unk_e28
    w.pad(0x1c)?; // unk_e2c

    // unk_coef_b1 & unk_coef_b2: [8][max_cores_per_cluster] F32 each
    for _copy in 0..2 {
        for c in 0..8 {
            let slice = if c < total_clusters {
                soc.unk_coef_b.get(c).copied().unwrap_or(&[])
            } else {
                &[]
            };
            for k in 0..max_cores_per_cluster {
                w.f32(slice.get(k).copied().unwrap_or(f_zero))?;
            }
        }
    }

    if soc.is_g14x {
        w.pad(0x600)?; // pad_1048_0
    }
    w.pad(0x5e4)?; // pad_1048
    w.u64_packed(soc.fast_sensor_mask_alt[0])?; // fast_die0_sensor_mask_alt
    if soc.is_g14x {
        w.u64_packed(soc.fast_sensor_mask_alt[1])?; // fast_die1_sensor_mask_alt
    }
    w.u32(1)?; // unk_163c
    w.pad(0x2000)?; // unk_1640
    if soc.is_g14x {
        w.pad(0x2000)?; // unk_3640_0
    }
    w.u32(0)?; // unk_3640
    w.u32(0)?; // unk_3644
    write_hw_shared1(&mut w, soc)?;
    // unk_hws2: [u16; 16] (V >= 13.0b4)
    if soc.is_g14x {
        if let Some((t1, _, _)) = compute_g14_curves(soc, dt) {
            for &val in &t1 {
                w.u16(if val == 0xffff { 0 } else { val / 2 })?;
            }
        } else {
            w.pad(32)?;
        }
    } else {
        w.pad(32)?;
    }
    write_hw_shared2(&mut w, soc, dt)?;
    w.u32(0)?; // unk_3c00
    w.u32(0)?; // unk_3c04
    write_hw_shared3(&mut w, soc)?;
    w.pad(0x3c)?; // unk_3c58
    w.u32(0)?; // unk_3c94
    w.pad(9 * 8)?; // unk_3c98..unk_3cd8
    w.u32(0)?; // unk_3ce0_0
    w.u32(0)?; // unk_3ce0
    w.u32(0)?; // unk_3ce4
    w.u32(1)?; // unk_3ce8
    w.u32(0)?; // unk_3cec
    w.u32(0)?; // unk_3cf0
    w.pad(8 * 4)?; // core_leak_coef
    w.pad(8 * 4)?; // sram_leak_coef
    w.pad(8 * 4)?; // aux_leak_coef
    w.pad(0x18)?; // unk_3d34_0
    w.pad(0x38)?; // unk_3d34
    w.finish(4)
}

#[derive(Copy, Clone, Default)]
struct ResolvedIoMapping {
    phys: u64,
    virt: u64,
    total_size: u32,
    elem_size: u32,
    readwrite: u64,
}

#[expect(clippy::too_many_arguments)]
fn encode_hwdata_b(
    soc: &G13G14SocConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    pwr: &PowerParams,
    uat_ttb_base: u64,
    io_mappings: &[ResolvedIoMapping; IO_MAPPING_COUNT],
    sgx_sram_ptr: u64,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let ts_base = match TIMESTAMP_G13_G14 {
        TimestampSpec::FirmwareAperture { base_va, .. } => base_va,
        TimestampSpec::HostTickWriteback { .. } => 0,
    };
    let total_clusters = (u32::from(hw_id.clusters_per_die) * u32::from(hw_id.num_dies)).max(1);
    let num_cores = u32::from(hw_id.cores_per_cluster).max(soc.max_num_cores) * total_clusters;
    let num_frags = soc.max_num_frags * total_clusters;

    let mut w = InitWriter::new(out);
    w.u64_packed(0x14_0000_0000)?; // unk_8
    w.u64_packed(0xffc0_0000)?; // unk_18
    w.u64_packed(0)?; // unk_20
    w.u64_packed(0)?; // unk_28
    w.u64_packed(IOVA_UNK_PAGE)?; // unk_30
    w.u64_packed(ts_base)?; // timestamp_area_base
    w.pad(0x20)?; // pad_40
    w.pad(0x3f * 3 * 4 * 2)?; // yuv_matrices (V >= 13.0b4)
    w.pad(0x08)?; // pad_1c8
    for m in io_mappings {
        w.u64_packed(m.phys)?;
        w.u64_packed(m.virt)?;
        w.u32(m.total_size)?;
        w.u32(m.elem_size)?;
        w.u64_packed(m.readwrite)?;
    }
    w.u64_packed(sgx_sram_ptr)?; // sgx_sram_ptr (V >= 13.0b4)
    w.u32(soc.chip_id)?; // chip_id
    w.u32(soc.db_unk_454)?; // unk_454
    w.u32(1)?; // unk_458
    w.u32(0)?; // unk_45c
    w.u32(1)?; // unk_460
    w.u32(1)?; // unk_464
    w.u32(1)?; // unk_468
    w.pad(4 * 4)?; // unk_46c..unk_478
    w.u32(1)?; // unk_47c
    w.u32(0)?; // unk_480
    w.u32(1)?; // unk_484
    w.u32(0)?; // unk_488
    w.u32(1)?; // unk_48c
    w.u32(soc.base_clock_hz / 1000)?; // base_clock_khz
    w.u32(pwr.period_ms)?; // power_sample_period
    w.pad(4)?; // pad_498
    w.u32(1)?; // unk_49c
    w.u32(1)?; // unk_4a0
    w.u32(1)?; // unk_4a4
    w.pad(4)?; // pad_4a8
    w.u32(0)?; // unk_4ac
    w.pad(8)?; // pad_4b0
    w.u32(0)?; // unk_4b8
    w.pad(4)?; // unk_4bc
    w.u32(0x1f)?; // unk_4c0
    w.pad(5 * 4)?; // unk_4c4..unk_4d4
    w.pad(4)?; // unk_4d8
    w.u32(0)?; // unk_4dc
    w.u64_packed(soc.db_unk_4e0)?; // unk_4e0
    w.u32(0)?; // unk_4e8
    w.u32(0)?; // unk_4ec
    w.u32(1)?; // unk_4f0
    w.u32(1)?; // unk_4f4
    w.u32(0)?; // unk_4f8
    w.u32(0)?; // unk_4fc
    w.u32(0)?; // unk_500
    w.u32(0)?; // unk_504_0 (V >= 13.0b4)
    w.u32(0x31)?; // unk_504
    w.pad(7 * 4)?; // unk_508..unk_520
    w.u32(1)?; // unk_524
    w.pad(3 * 4)?; // unk_528..unk_530
    w.u32(0)?; // unk_534_0
    w.u32(soc.db_unk_534)?; // unk_534
    w.u32(0)?; // unk_538
    w.u32(num_frags)?; // num_frags
    w.pad(5 * 4)?; // unk_540..unk_550
    w.u32(1)?; // unk_554
    w.u64_packed(uat_ttb_base)?; // uat_ttb_base
    w.u32(soc.gpu_core_id)?; // gpu_core_id
    w.u32(gpu_rev_id(hw_id.revision, soc.is_g14x))?; // gpu_rev_id
    w.u32(num_cores)?; // num_cores
    w.u32(pwr.perf_max_pstate)?; // max_pstate

    // frequencies[16]
    let opp_cnt = dt.core_opps.len().min(16);
    for i in 0..16 {
        let freq_mhz = dt
            .core_opps
            .get(i)
            .map_or(0, |o| (o.freq_hz / 1_000_000) as u32);
        w.u32(freq_mhz)?;
    }
    // voltages[16][8]
    for i in 0..16 {
        if let Some(opp) = dt.core_opps.get(i) {
            let v0 = opp.core_microvolts.first().copied().unwrap_or(0) / 1000;
            for j in 0..8 {
                let mv = opp.core_microvolts.get(j).copied().map_or(v0, |u| u / 1000);
                w.u32(mv)?;
            }
        } else {
            w.pad(8 * 4)?;
        }
    }
    // voltages_sram[16][8]
    for i in 0..16 {
        if let Some(opp) = dt.core_opps.get(i) {
            let v0 = (opp.core_microvolts.first().copied().unwrap_or(0) / 1000).max(pwr.min_sram_mv);
            for j in 0..8 {
                let mv = opp
                    .sram_microvolts
                    .get(j)
                    .or_else(|| opp.core_microvolts.get(j))
                    .copied()
                    .map_or(v0, |u| (u / 1000).max(pwr.min_sram_mv));
                w.u32(mv)?;
            }
        } else {
            w.pad(8 * 4)?;
        }
    }
    w.pad(64)?; // unk_9f4_0 (V >= 13.3)
    for i in 0..16 {
        w.f32(if i < opp_cnt { soc.sram_k } else { SoftF32::ZERO })?;
    }
    w.pad(16 * 4)?; // unk_9f4
    // rel_max_powers[16]
    for i in 0..16 {
        let rel = dt.core_opps.get(i).map_or(0, |o| {
            let mw = o.power_microwatts.unwrap_or(0) / 1000;
            (mw * 100) / pwr.max_power_mw
        });
        w.u32(rel)?;
    }
    // rel_boost_freqs[16]
    let base_freq = dt
        .core_opps
        .get(pwr.perf_base_pstate as usize)
        .map_or(0, |o| o.freq_hz);
    let max_freq = dt
        .core_opps
        .get(pwr.perf_max_pstate as usize)
        .map_or(base_freq, |o| o.freq_hz);
    let denom = ((max_freq.saturating_sub(base_freq)) / 100).max(1);
    for i in 0..16 {
        let rel = if i > pwr.perf_base_pstate as usize {
            dt.core_opps
                .get(i)
                .map_or(0, |o| (o.freq_hz.saturating_sub(base_freq) / denom) as u32)
        } else {
            0
        };
        w.u32(rel)?;
    }
    // unk_arr_0[32] (V >= 13.3)
    for i in 0..32u32 {
        w.u32(if i < 16 { i } else { 0 })?;
    }

    // aux_ps: HwDataBAuxPStates (V >= 13.0b4)
    if !dt.cs_opps.is_empty() {
        let n = dt.cs_opps.len().min(16);
        w.u32((n - 1) as u32)?; // cs_max_pstate
        for i in 0..16 {
            w.u32(dt.cs_opps.get(i).map_or(0, |o| (o.freq_hz / 1_000_000) as u32))?;
        }
        for i in 0..16 {
            let mv = dt.cs_opps.get(i).map_or(0, |o| o.microvolts / 1000);
            w.u32(mv)?;
            w.u32(mv)?;
        }
        for i in 0..16 {
            let mv = dt
                .cs_opps
                .get(i)
                .map_or(0, |o| (o.microvolts / 1000).max(pwr.min_sram_mv));
            w.u32(mv)?;
            w.u32(mv)?;
        }
        w.u32(0)?; // cs_unkpad
        // afr section: 1 + 8 + 16 + 16 + 1 = 42 u32s
        w.pad(42 * 4)?;
    } else {
        // HwDataBAuxPStates total = (1+16+32+32+1 + 1+8+16+16+1) * 4 = 124 * 4 = 496 B
        w.pad(124 * 4)?;
    }

    w.pad(0x44c)?; // pad_ac4_0 (V >= 13.3)
    w.pad(0x08)?; // pad_ac4
    w.u32(0)?; // unk_acc
    w.u32(0)?; // unk_ad0
    w.pad(0x10)?; // pad_ad4
    w.u32(0)?; // unk_ae4[0]
    w.u32(3)?; // unk_ae4[1]
    w.u32(7)?; // unk_ae4[2]
    w.u32(7)?; // unk_ae4[3]
    w.pad(4)?; // pad_af4
    w.u32(0)?; // unk_af8
    w.pad(8)?; // pad_afc
    w.u32(0)?; // unk_b04
    w.u32(0)?; // unk_b08
    w.u32(0)?; // unk_b0c
    if soc.is_g14x {
        w.pad(8)?; // pad_b10_0
    }
    w.u32(1)?; // unk_b10
    w.u64_packed(0)?; // timer_offset
    w.u32(0)?; // unk_b1c
    w.u32(0)?; // unk_b20
    w.u32(1)?; // unk_b24
    w.u32(1)?; // unk_b28
    w.u32(1)?; // unk_b2c
    w.u32(soc.db_unk_b30)?; // unk_b30
    w.u32(0)?; // unk_b34
    w.u32(1)?; // unk_b38_0
    w.u32(1)?; // unk_b38_4
    w.u32(0)?; // unk_b38_8 (V >= 13.3)
    for _ in 0..12 {
        w.u32(0xffff_ffff)?; // unk_b38
    }
    w.u32(0)?; // unk_b68
    w.pad(0xd0)?; // unk_b6c
    if soc.is_g14x {
        w.pad(0x08)?; // unk_c3c_0
    } else {
        w.pad(0x10)?; // unk_c3c_8 (G < G14X && V >= 13.5)
    }
    w.pad(0x20)?; // unk_c3c_18 (V >= 13.5)
    w.u32(0x1a)?; // unk_c3c (V >= 13.3)
    w.finish(4)
}

/// Encode `13.5.0` `Globals`, returning `(total_size, do_init_byte_offset)`.
fn encode_globals(
    soc: &G13G14SocConfig,
    dt: &DeviceTreeConfig,
    pwr: &PowerParams,
    out: &mut [u8],
) -> Result<(usize, usize), WireError> {
    let period_s = SoftF32::from_u32(pwr.period_ms) / SoftF32::from_u32(1000);
    let avg_pwr_tc_periods = (100u32 / pwr.period_ms).max(1);
    let max_ps_scaled = 100 * pwr.perf_max_pstate;

    let mut w = InitWriter::new(out);
    w.u32(0)?; // ktrace_enable
    w.pad(0x20)?; // unk_4
    w.u32(3000)?; // unk_24_0 (V >= 13.2)
    w.u32(0)?; // unk_24
    w.u32(0)?; // debug
    w.u32(0)?; // unk_28_4 (V >= 13.3)
    w.u32(1)?; // unk_28
    w.u32(u32::from(soc.is_g14x))?; // unk_2c_0
    w.u32(1)?; // unk_2c
    w.u32(0)?; // unk_30
    w.u32(120)?; // unk_34
    w.pad(0x1c)?; // unk_38
    // GlobalsSub
    w.u16(soc.global_unk_54)?; // unk_54
    w.u16(40)?; // unk_56
    w.u16(0xffff)?; // unk_58
    w.u32_packed(0)?; // unk_5a
    w.u32_packed(1)?; // unk_5e
    w.u32_packed(0)?; // unk_62
    w.pad(0x0c)?; // unk_66_0
    w.u32_packed(1)?; // unk_66
    w.pad(0x16)?; // unk_6a
    w.pad(0xf80)?; // unk_80
    w.pad(0x7000)?; // unk_1000
    w.pad(0x900)?; // unk_8000
    if soc.is_g14x {
        w.pad(0x484c)?; // unk_8900_pad
    }
    w.pad(0x54)?; // unk_8900_pad2 (V >= 13.3)
    w.u32(1)?; // unk_8900
    w.u32(0)?; // pending_submissions
    w.u32(pwr.max_power_mw)?; // max_power
    w.u32(max_ps_scaled)?; // max_pstate_scaled
    w.u32(max_ps_scaled)?; // max_pstate_scaled_2
    w.u32(0)?; // unk_8914
    w.u32(0)?; // unk_8918
    w.u32(max_ps_scaled)?; // max_pstate_scaled_3
    w.u32(0)?; // unk_8920
    w.u32(0)?; // power_zone_count
    w.u32(avg_pwr_tc_periods)?; // avg_power_filter_tc_periods
    w.f32(SoftF32::from_bits(0x3f80_0000) * period_s)?; // avg_power_ki_dt
    w.f32(SoftF32::from_bits(0x40a0_0000))?; // avg_power_kp
    w.u32(40)?; // avg_power_min_duty_cycle
    w.u32(50)?; // avg_power_target_filter_tc
    w.pad(5 * 12)?; // power_zones: [PowerZoneGlobal; 5]
    w.pad(0x44)?; // unk_8978
    w.pad(0x3c)?; // unk_89bc_0
    w.u32(soc.da_unk_8cc)?; // unk_89bc
    w.u32(100 * pwr.fast_die0_release_temp)?; // fast_die0_release_temp
    w.i32(soc.da_unk_87c)?; // unk_89c4
    w.u32(100 * 5)?; // fast_die0_prop_tgt_delta
    w.f32(SoftF32::from_bits(0x4120_0000))?; // fast_die0_kp
    w.f32(SoftF32::from_bits(0x3f80_0000) * period_s)?; // fast_die0_ki_dt
    w.pad(0x0c)?; // unk_89d4
    w.u32(1)?; // unk_89e0
    w.u32(pwr.max_power_mw)?; // max_power_2
    w.f32(SoftF32::from_bits(0x40a0_0000))?; // ppm_kp
    w.f32(SoftF32::from_bits(0x40a0_0000) * period_s)?; // ppm_ki_dt
    w.u32(0)?; // unk_89f0
    w.pad(0x08)?; // unk_89f4_0
    w.u32(1)?; // unk_89f4_8
    w.pad(0x50)?; // unk_89f4_c
    w.pad(0x0c)?; // unk_89f4_5c (V >= 13.3)
    w.u32(0)?; // unk_89f4
    write_hw_shared1(&mut w, soc)?;
    write_hw_shared2(&mut w, soc, dt)?;
    w.u32(soc.idle_off_standby_timer_default)?; // idle_off_standby_timer
    if let Some(arr) = soc.unk_hws2_4 {
        for v in arr {
            w.f32(v)?;
        }
    } else {
        w.pad(8 * 4)?;
    }
    w.u32(soc.unk_hws2_24)?; // unk_hws2_24
    w.u32(0)?; // unk_hws2_28
    write_hw_shared3(&mut w, soc)?;
    w.pad(8)?; // unk_9004
    w.u32(1)?; // unk_900c
    w.u32(1)?; // unk_9010_0
    w.pad(0x14)?; // unk_9010_4
    w.pad(0x2c)?; // unk_9010
    w.u32(1)?; // unk_903c
    w.pad(0xc0)?; // unk_9040
    w.pad(0x6f00)?; // unk_9100
    w.pad(0xe50)?; // unk_10000
    w.u32(0)?; // unk_10e50
    w.pad(0x2c)?; // unk_10e54
    if !soc.is_g14x {
        w.pad(4)?; // unk_x_pad (G <= G14 && V >= 13.3)
    }
    w.u32(0)?; // fault_control
    w.align(4)?;
    let do_init_off = w.pos();
    w.u32(1)?; // do_init
    w.pad(0x188)?; // unk_10e88
    w.u64_packed(0)?; // idle_ts
    w.u64_packed(0)?; // idle_unk
    w.u32(250)?; // progress_check_interval_3d
    w.u32(250)?; // progress_check_interval_ta
    w.u32(250)?; // progress_check_interval_cl
    w.u32(1)?; // unk_1102c_0
    w.u32(1)?; // unk_1102c_4
    w.u32(100)?; // unk_1102c_8
    w.u32(1)?; // unk_1102c_c
    w.u32(0)?; // unk_1102c_10
    w.u32(0)?; // unk_1102c
    w.u32(8)?; // idle_off_delay_ms
    w.u32(40)?; // fender_idle_off_delay_ms
    w.u32(5)?; // fw_early_wake_timeout_ms
    w.pad(0x100 * 8)?; // pending_stamps (V == 13.5: ps_pad_0 is AFTER pending_stamps)
    w.pad(0x08)?; // ps_pad_0
    w.pad(0x78)?; // unkpad_ps
    w.u32(0)?; // unk_117bc
    w.pad(24)?; // fault_info
    w.u32(0)?; // counter
    w.u32(0)?; // unk_118dc
    w.pad(0x9c)?; // unk_118e0_0
    if soc.is_g14x {
        w.pad(0x580)?; // unk_118e0_9c
    }
    w.pad(0x08)?; // unk_118e0_9c_x (V >= 13.3)
    w.u32(40)?; // cl_context_switch_timeout_ms
    w.u32(50)?; // cl_kill_timeout_ms
    w.u32(0)?; // cdm_context_store_latency_threshold
    if let Some(tab) = soc.global_tab {
        w.u32(1)?; // unk_118e8
        let tab_start = w.pos();
        w.pad(0x400)?;
        let n = tab.len().min(0x400);
        w.buf[tab_start..tab_start + n].copy_from_slice(&tab[..n]);
    } else {
        w.u32(0)?; // unk_118e8
        w.pad(0x400)?; // unk_118ec
    }
    w.pad(0x54)?; // unk_11cec
    w.pad(0x19c)?; // unk_11d40
    w.u32(0)?; // unk_11edc
    w.pad(0x1c)?; // unk_11ee0
    w.u32(0)?; // unk_11efc
    w.pad(0x280)?; // unk_11f00 (V >= 13.3)
    let len = w.finish(4)?;
    Ok((len, do_init_off))
}

struct RuntimePtrParams {
    pipes: [(u64, u64); 12],
    devctrl: (u64, u64),
    event: (u64, u64),
    fw_log: (u64, u64),
    ktrace: (u64, u64),
    stats_ch: (u64, u64),
    stats_vtx: u64,
    stats_frag: u64,
    stats_comp: u64,
    hwdata_a: u64,
    unkptr_190: u64,
    unkptr_198: u64,
    hwdata_b: u64,
    fwlog_buf: u64,
    unkptr_1b8: u64,
    unkptr_1c0: u64,
    unkptr_1c8: u64,
}

fn encode_runtime_pointers(
    soc: &G13G14SocConfig,
    p: &RuntimePtrParams,
    out: &mut [u8],
) -> Result<usize, WireError> {
    let mut w = InitWriter::new(out);
    for &(st, ring) in &p.pipes {
        w.u64_packed(st)?;
        w.u64_packed(ring)?;
    }
    for &(st, ring) in &[p.devctrl, p.event, p.fw_log, p.ktrace, p.stats_ch] {
        w.u64_packed(st)?;
        w.u64_packed(ring)?;
    }
    w.pad(0x50)?; // __pad0
    w.u64_packed(0)?; // unk_160
    w.u64_packed(0)?; // unk_168
    w.u64_packed(p.stats_vtx)?; // stats_vtx
    w.u64_packed(p.stats_frag)?; // stats_frag
    w.u64_packed(p.stats_comp)?; // stats_comp
    w.u64_packed(p.hwdata_a)?; // hwdata_a
    w.u64_packed(p.unkptr_190)?; // unkptr_190
    w.u64_packed(p.unkptr_198)?; // unkptr_198
    w.u64_packed(p.hwdata_b)?; // hwdata_b
    w.u64_packed(p.hwdata_b)?; // hwdata_b_2
    w.u64_packed(p.fwlog_buf)?; // fwlog_buf
    w.u64_packed(p.unkptr_1b8)?; // unkptr_1b8
    if !soc.is_g14x {
        w.u64_packed(p.unkptr_1c0)?;
        w.u64_packed(p.unkptr_1c8)?;
    }
    w.u32(0)?; // unk_1d0
    w.u32(0)?; // unk_1d4
    w.pad(0x3c)?; // unk_1d8
    w.u64_packed(BUFMGR_CTL_LOW_VA)?; // buffer_mgr_ctl_gpu_addr
    w.u64_packed(BUFMGR_CTL_HIGH_VA)?; // buffer_mgr_ctl_fw_addr
    w.pad(0x5c)?; // __pad1

    // RuntimeScratch:
    w.pad(0x6800)?; // unk_280
    w.pad(0x80)?; // unk_6a80..unk_6afc
    w.pad(0x38)?; // pad_6b00
    if soc.is_g14x {
        w.pad(0x4800)?; // pad_6b00_extra
    }
    w.u32(0xff)?; // unk_6b38
    w.pad(0x84)?; // pad_6b3c
    w.finish(4)
}

fn encode_initdata(
    soc: &G13G14SocConfig,
    oas: u32,
    unk_buf_va: u64,
    runtime_ptrs_va: u64,
    globals_va: u64,
    fw_status_va: u64,
    out: &mut [u8],
) -> Result<usize, WireError> {
    if soc.is_g14x {
        let init = InitDataG14X::new(oas, unk_buf_va, runtime_ptrs_va, globals_va, fw_status_va);
        let src = init.as_bytes();
        if out.len() < src.len() {
            return Err(WireError::InvalidSize);
        }
        out[..src.len()].copy_from_slice(src);
        Ok(src.len())
    } else {
        let init = InitDataG13::new(oas, unk_buf_va, runtime_ptrs_va, globals_va, fw_status_va);
        let src = init.as_bytes();
        if out.len() < src.len() {
            return Err(WireError::InvalidSize);
        }
        out[..src.len()].copy_from_slice(src);
        Ok(src.len())
    }
}

/// Cold boot M1/M2 (`G13`/`G14`, pinned `13.5.0`) firmware.
pub(super) fn boot_g13_g14(
    pdev: &platform::Device<Bound>,
    chip: &'static ChipConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    _sgx_io: &SgxIoMem<'_>,
    asc_primary: &AscIoMem<'_>,
) -> Result<KBox<FirmwareSession>> {
    let dev = pdev.as_ref();
    let soc = soc_config_for_chip(chip.chip_id).ok_or(ENODEV)?;
    let ctrl = asc_primary.read(asc::CPU_CONTROL);
    if ctrl.run() {
        dev_err!(dev, "gravity: {} ASC already running\n", chip.name);
        return Err(EBUSY);
    }

    let mut session = FirmwareSession::make_empty_session(
        chip,
        false,
        G13_G14_BOOT_VA_BASE,
        0,
        BootState::G13G14,
    )?;
    let mut mem = FirmwareMemory::new(&dt.regions)?;
    let pt = FirmwarePageTables::new(dev, &mut mem, chip.uat.ias, false)?;

    // Write M1/M2 Dekker handoff header (`HND0`).
    let handoff = DekkerHandoffHeader::new();
    mem.write_phys_bytes(mem.handoff_base(), handoff.as_bytes())?;
    mem.zero_phys(mem.ttbs_base(), uat::MAX_CONTEXTS * uat::TTBAT_ENTRY_SIZE)?;
    tlbi_vmalle1os();

    let peer_data = Arc::new(
        AscPeerData {
            dev: pdev.into(),
            role: FirmwareRole::Primary,
            name: c"primary",
            firmware_region: dt.regions.firmware,
            firmware_shared_ro: dt.regions.firmware_shared_ro,
            crashed: AtomicBool::new(false),
            acknowledged: AtomicBool::new(false),
            last_message: AtomicU64::new(0),
            notify_count: AtomicU64::new(0),
            notify_hub: session.notify_hub.clone(),
        },
        GFP_KERNEL,
    )?;
    let rtkit = KBox::pin(
        rtkit::RtKit::<AscRtkitOps>::new(dev, Some(c"primary"), 0, peer_data.clone())?,
        GFP_KERNEL,
    )?;
    session.mem = Some(mem);
    session.pt = Some(pt);
    session.peers.push(
        AscPeer {
            rtkit,
            data: peer_data,
            started: true,
        },
        GFP_KERNEL,
    )?;

    asc_primary.write_reg(ctrl.with_run(true));
    dsb_sy();

    {
        let peer = &mut session.peers[0];
        peer.rtkit.as_mut().boot()?;
        if peer.data.crashed.load(Ordering::Acquire) {
            return Err(EIO);
        }
        for ep in [RtkitEndpoint::Firmware as u8, RtkitEndpoint::Doorbell as u8] {
            peer.rtkit.as_mut().start_endpoint(ep)?;
        }
    }

    let pwr = PowerParams::derive(soc, dt);
    let pipe_entry_size: usize = if soc.is_g14 { 0x40 } else { 0x30 };
    let devctrl_entry_size: usize = pipe_entry_size;
    let initdata_va: u64;
    let globals_do_init_va: u64;
    let devctrl_state_va: u64;
    let devctrl_ring_va: u64;
    let event_state_va: u64;
    let event_ring_va: u64;
    let ktrace_state_va: u64;
    let ktrace_ring_va: u64;
    let mut work_descs = [(0u64, 0u64); 12];
    let stats_vtx_va: u64;
    let stats_frag_va: u64;
    let stats_comp_va: u64;

    {
        let s = &mut *session;
        let mem = s.mem.as_mut().ok_or(EINVAL)?;
        let pt = s.pt.as_mut().ok_or(EINVAL)?;
        pt.adopt_boot_tables(mem)?;

        let mut fw_va = FwBump::new(G13_G14_BOOT_VA_BASE);
        let mut mmio_va = FwBump::new(G13_G14_MMIO_VA_BASE);
        let page = uat::PAGE_SIZE;

        // 1. Map firmware MMIO apertures (`HwDataB.io_mappings`, 25 slots).
        let mut resolved_io = [ResolvedIoMapping::default(); IO_MAPPING_COUNT];
        let num_dies = usize::from(hw_id.num_dies).max(1);
        for (idx, spec_opt) in soc.io_mappings.iter().enumerate().take(IO_MAPPING_COUNT) {
            let Some(spec) = *spec_opt else {
                continue;
            };
            let dies = if spec.per_die { num_dies } else { 1 };
            let elem_aligned = (spec.range_size + page - 1) & !(page - 1);
            let total_mapped = elem_aligned * spec.count * dies;
            let virt_base = mmio_va.reserve_va(total_mapped)?;
            let pte_flags = if spec.writable {
                uat::PTE_FW_DEVICE_RW
            } else {
                uat::PTE_FW_DEVICE_RO
            };
            let mut cur_va = virt_base;
            for die in 0..dies {
                let die_base = spec.base + (die as u64) * 0x20_0000_0000;
                for elem in 0..spec.count {
                    let phys = die_base + (elem as u64) * spec.stride;
                    let phys_page = phys & !uat::PAGE_OFFSET_MASK;
                    pt.map_fw_range(dev, mem, cur_va, phys_page, elem_aligned, pte_flags, false)?;
                    cur_va += elem_aligned as u64;
                }
            }
            let page_off = spec.base & uat::PAGE_OFFSET_MASK;
            resolved_io[idx] = ResolvedIoMapping {
                phys: spec.base,
                virt: virt_base + page_off,
                total_size: (spec.range_size * spec.count * dies) as u32,
                elem_size: spec.range_size as u32,
                readwrite: u64::from(spec.writable),
            };
        }

        // Optional G14X SGX SRAM mapping.
        let sgx_sram_ptr = if let (Some(base), Some(size)) = (soc.sram_base, soc.sram_size) {
            let aligned = (size + page - 1) & !(page - 1);
            let va = mmio_va.reserve_va(aligned)?;
            pt.map_fw_range(dev, mem, va, base, aligned, uat::PTE_FW_DEVICE_RW, false)?;
            va
        } else {
            0
        };

        // 2. Dual-map `buffer_mgr_ctl` (16 KiB) into ctx0 low VA and firmware high VA.
        let bm_ctl_pa = mem.alloc_dma(dev, page)?;
        pt.map_fw_range(
            dev,
            mem,
            BUFMGR_CTL_HIGH_VA,
            bm_ctl_pa,
            page,
            uat::PTE_FW_SHARED_RW,
            false,
        )?;
        pt.map_ctx_range(
            dev,
            mem,
            0,
            BUFMGR_CTL_LOW_VA,
            bm_ctl_pa,
            page,
            uat::PTE_GPU_SHARED_RW,
            false,
        )?;

        // 3. Allocate & initialize per-stage stats (`GpuGlobalStatsVtx`, `GpuGlobalStatsFrag`, `GpuStatsComp`).
        stats_vtx_va = fw_va.alloc_and_map(dev, mem, pt, 0x3004, uat::PTE_FW_PRIVATE_RW)?;
        let frag_stats_size = if soc.is_g14x { 0x1a28 } else { 0x1118 };
        stats_frag_va =
            fw_va.alloc_and_map(dev, mem, pt, frag_stats_size, uat::PTE_FW_PRIVATE_RW)?;
        let frag_cur_stamp_off: u64 = 8 + if soc.is_g14x { 0x910 } else { 0 } + 0x100;
        let frag_stamps = crate::fw::initdata::FragStatsCurStamp {
            cur_stamp_id: u32::MAX.into(),
            pad_04: [0; 0x14],
            unk_id: u32::MAX.into(),
        };
        pt.write_fw_bytes(
            mem,
            stats_frag_va + frag_cur_stamp_off,
            crate::fw::WireStruct::wire_as_bytes(&frag_stamps),
        )?;
        stats_comp_va = fw_va.alloc_and_map(dev, mem, pt, 0x3000, uat::PTE_FW_PRIVATE_RW)?;

        // 4. Allocate & encode `HwDataA`, `HwDataB`, and `Globals`.
        let mut hwa_buf = KVVec::new();
        hwa_buf.extend_with(0x8000, 0u8, GFP_KERNEL)?;
        let hwa_len = encode_hwdata_a(soc, dt, hw_id, &pwr, &mut hwa_buf).map_err(|_| EINVAL)?;
        let hwdata_a_va = fw_va.alloc_and_map(dev, mem, pt, hwa_len, uat::PTE_FW_PRIVATE_RW)?;
        pt.write_fw_bytes(mem, hwdata_a_va, &hwa_buf[..hwa_len])?;

        let mut hwb_buf = KVVec::new();
        hwb_buf.extend_with(0x4000, 0u8, GFP_KERNEL)?;
        let hwb_len = encode_hwdata_b(
            soc,
            dt,
            hw_id,
            &pwr,
            mem.ttbs_base(),
            &resolved_io,
            sgx_sram_ptr,
            &mut hwb_buf,
        )
        .map_err(|_| EINVAL)?;
        let hwdata_b_va = fw_va.alloc_and_map(dev, mem, pt, hwb_len, uat::PTE_FW_PRIVATE_RW)?;
        pt.write_fw_bytes(mem, hwdata_b_va, &hwb_buf[..hwb_len])?;

        let mut glob_buf = KVVec::new();
        glob_buf.extend_with(0x1_c000, 0u8, GFP_KERNEL)?;
        let (glob_len, do_init_off) =
            encode_globals(soc, dt, &pwr, &mut glob_buf).map_err(|_| EINVAL)?;
        let globals_va = fw_va.alloc_and_map(dev, mem, pt, glob_len, uat::PTE_FW_PRIVATE_RW)?;
        pt.write_fw_bytes(mem, globals_va, &glob_buf[..glob_len])?;
        globals_do_init_va = globals_va + do_init_off as u64;

        // 5. Allocate all channel states & rings (`12` pipes, `DeviceControl`, `Event`, `FwLog`, `KTrace`, `Stats`, `FwCtl`).
        let ch_states_va = fw_va.alloc_and_map(dev, mem, pt, page, uat::PTE_FW_SHARED_RW)?;
        for i in 0..12 {
            let st_va = ch_states_va + (i as u64) * 0x40;
            let ring_va = fw_va.alloc_and_map(
                dev,
                mem,
                pt,
                RING_ENTRIES * pipe_entry_size,
                uat::PTE_FW_SHARED_RW,
            )?;
            work_descs[i] = (st_va, ring_va);
        }
        devctrl_state_va = ch_states_va + 12 * 0x40;
        devctrl_ring_va = fw_va.alloc_and_map(
            dev,
            mem,
            pt,
            RING_ENTRIES * devctrl_entry_size,
            uat::PTE_FW_SHARED_RW,
        )?;
        event_state_va = ch_states_va + 13 * 0x40;
        event_ring_va =
            fw_va.alloc_and_map(dev, mem, pt, RING_ENTRIES * 0x38, uat::PTE_FW_SHARED_RW)?;
        ktrace_state_va = ch_states_va + 14 * 0x40;
        ktrace_ring_va =
            fw_va.alloc_and_map(dev, mem, pt, RING_ENTRIES * 0x38, uat::PTE_FW_SHARED_RW)?;
        let stats_ch_state_va = ch_states_va + 15 * 0x40;
        let stats_ch_ring_va =
            fw_va.alloc_and_map(dev, mem, pt, RING_ENTRIES * 0x40, uat::PTE_FW_SHARED_RW)?;
        let fwlog_state_va = ch_states_va + 16 * 0x40; // 6 * 0x30 = 0x120 B
        let fwlog_ring_va =
            fw_va.alloc_and_map(dev, mem, pt, 6 * RING_ENTRIES * 0x38, uat::PTE_FW_SHARED_RW)?;
        let fwlog_buf_va =
            fw_va.alloc_and_map(dev, mem, pt, 6 * RING_ENTRIES * 0xd8, uat::PTE_FW_SHARED_RW)?;
        let fwctl_state_va = ch_states_va + 0x600;
        let fwctl_ring_va =
            fw_va.alloc_and_map(dev, mem, pt, RING_ENTRIES * 0x14, uat::PTE_FW_SHARED_RW)?;

        // 6. Auxiliary private scratch buffers referenced by `RuntimePointers`.
        let unkptr_190 = fw_va.alloc_and_map(dev, mem, pt, 0x80, uat::PTE_FW_PRIVATE_RW)?;
        let unkptr_198 = fw_va.alloc_and_map(dev, mem, pt, 0xc0, uat::PTE_FW_PRIVATE_RW)?;
        let unkptr_1b8 = fw_va.alloc_and_map(dev, mem, pt, 0x1000, uat::PTE_FW_PRIVATE_RW)?;
        let unkptr_1c0 = if !soc.is_g14x {
            fw_va.alloc_and_map(dev, mem, pt, 0x300, uat::PTE_FW_PRIVATE_RW)?
        } else {
            0
        };
        let unkptr_1c8 = if !soc.is_g14x {
            fw_va.alloc_and_map(dev, mem, pt, 0x1000, uat::PTE_FW_PRIVATE_RW)?
        } else {
            0
        };

        // 7. Encode `RuntimePointers`, `FwStatus`, `unk_buf`, and root `InitData`.
        let mut rptr_buf = KVVec::new();
        rptr_buf.extend_with(0x1_0000, 0u8, GFP_KERNEL)?;
        let rptr_len = encode_runtime_pointers(
            soc,
            &RuntimePtrParams {
                pipes: work_descs,
                devctrl: (devctrl_state_va, devctrl_ring_va),
                event: (event_state_va, event_ring_va),
                fw_log: (fwlog_state_va, fwlog_ring_va),
                ktrace: (ktrace_state_va, ktrace_ring_va),
                stats_ch: (stats_ch_state_va, stats_ch_ring_va),
                stats_vtx: stats_vtx_va,
                stats_frag: stats_frag_va,
                stats_comp: stats_comp_va,
                hwdata_a: hwdata_a_va,
                unkptr_190,
                unkptr_198,
                hwdata_b: hwdata_b_va,
                fwlog_buf: fwlog_buf_va,
                unkptr_1b8,
                unkptr_1c0,
                unkptr_1c8,
            },
            &mut rptr_buf,
        )
        .map_err(|_| EINVAL)?;
        let runtime_ptrs_va =
            fw_va.alloc_and_map(dev, mem, pt, rptr_len, uat::PTE_FW_PRIVATE_RW)?;
        pt.write_fw_bytes(mem, runtime_ptrs_va, &rptr_buf[..rptr_len])?;

        let fw_status_va = fw_va.alloc_and_map(dev, mem, pt, 0x100, uat::PTE_FW_SHARED_RW)?;
        let fw_st = crate::fw::initdata::FwStatusHeader {
            fwctl_state: crate::fw::FwPtr::from_va(fwctl_state_va),
            fwctl_ring: crate::fw::FwPtr::from_va(fwctl_ring_va),
        };
        pt.write_fw_bytes(mem, fw_status_va, crate::fw::WireStruct::wire_as_bytes(&fw_st))?;

        let unk_buf_va = fw_va.alloc_and_map(dev, mem, pt, 0x4000, uat::PTE_FW_SHARED_RO)?;

        let mut init_buf = [0u8; 0x100];
        let init_len = encode_initdata(
            soc,
            chip.uat.oas,
            unk_buf_va,
            runtime_ptrs_va,
            globals_va,
            fw_status_va,
            &mut init_buf,
        )
        .map_err(|_| EINVAL)?;
        initdata_va = fw_va.alloc_and_map(dev, mem, pt, page, uat::PTE_FW_PRIVATE_RW)?;
        pt.write_fw_bytes(mem, initdata_va, &init_buf[..init_len])?;

        // Publish context slot 0 with `fw_root` as `ttb1`.
        pt.publish_boot_context_fw_high(mem, 0)?;
        dsb_sy();
    }

    for i in 0..ChannelIndex::WORK_TX_COUNT {
        let (st_va, ring_va) = work_descs[i];
        let desc = ChannelDesc {
            states: [st_va, st_va, st_va + 0x20],
            ring: ring_va,
        };
        session.work_tx[i] = OuterTxChannel::with_backing(
            desc,
            CursorBacking::TwoPtrRam {
                state_va: st_va,
                write_offset: 0x20,
            },
            pipe_entry_size,
        );
    }
    session.control = ControlChannel::new(ChannelDesc {
        states: [devctrl_state_va, devctrl_state_va, devctrl_state_va + 0x20],
        ring: devctrl_ring_va,
    });
    session.rx = RxDrainer::new_legacy_13_5(
        ChannelDesc {
            states: [event_state_va, event_ring_va, event_state_va + 0x20],
            ring: event_ring_va,
        },
        ChannelDesc {
            states: [ktrace_state_va, ktrace_ring_va, ktrace_state_va + 0x20],
            ring: ktrace_ring_va,
        },
    );
    session.hwdata_bundle_va = initdata_va;
    session.stage_stats_va = [stats_vtx_va + 4, stats_frag_va + 8, stats_comp_va];
    session.core_mask =
        u64::from(hw_id.core_masks[0]) | (u64::from(hw_id.core_masks[1]) << 32);

    // Publish InitData and wake firmware.
    session.send_rtkit(
        0,
        RtkitEndpoint::Firmware as u8,
        encode_publish_initdata(initdata_va),
    )?;
    if let Some(wakeup) = chip.doorbells.wakeup_kick_msg {
        session.send_rtkit(0, RtkitEndpoint::Doorbell as u8, wakeup)?;
    }

    // Wait for firmware to clear `Globals.do_init`.
    let start = Instant::<Monotonic>::now();
    loop {
        if session.has_crashed() {
            dev_err!(dev, "gravity: {} crashed during 13.5.0 InitData boot\n", chip.name);
            return Err(EIO);
        }
        if session.read_fw_u32(globals_do_init_va)? == 0 {
            break;
        }
        if start.elapsed().as_millis() >= BOOT_TIMEOUT_MS {
            dev_err!(
                dev,
                "gravity: {} timed out waiting for Globals.do_init == 0\n",
                chip.name
            );
            return Err(ETIMEDOUT);
        }
        fsleep(Delta::from_micros(500));
    }

    // Send opening `DeviceControlMsg::Initialize` (`0x19`) on the 2-ptr control ring.
    let init_msg = crate::fw::initdata::DevCtrlInitMsg {
        opcode: DEVCTL_INITIALIZE_OP.into(),
        pad_04: [0; 0x3c],
    };
    session.write_fw_bytes(
        devctrl_ring_va,
        &crate::fw::WireStruct::wire_as_bytes(&init_msg)[..devctrl_entry_size],
    )?;
    dsb_sy();
    session.fw_mut::<DevCtrlState>(devctrl_state_va)?.write_ptr = 1u32.into();
    dsb_sy();
    session.send_rtkit(
        0,
        RtkitEndpoint::Doorbell as u8,
        chip.doorbells.control_kick_msg,
    )?;

    dev_info!(
        dev,
        "gravity: {} M1/M2 (13.5.0) firmware session initialized\n",
        chip.name
    );
    Ok(session)
}
