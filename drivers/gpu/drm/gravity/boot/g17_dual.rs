// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Dual-ASC cold firmware boot and lifecycle hooks for A18 Pro / MacBook Neo
//! (`G17P`) and Apple M5 (`G17G`, macOS `27.3`).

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
        BOOT_TIMEOUT_MS,
        HANDOFF_COLD_MAGIC, //
    },
    channel::{
        ChannelDesc,
        OuterTxChannel, //
    },
    control::ControlChannel,
    driver::{
        AscIoMem,
        SgxIoMem, //
    },
    dt::DeviceTreeConfig,
    fw::{
        control::{
            LifetimeTickMsg,
            OpeningMsg, //
        },
        hwdata::{
            encode_bundle_g17p,
            encode_hwdata_g17g, //
        },
        initdata::{
            encode_version_words,
            write_primary_status,
            write_region_c,
            ChannelEntry,
            FirmwareRole,
            HardwareRegionEntry,
            InitRoot,
            MainConfigG17G,
            MainConfigG17P,
            RegionTriple, //
        },
        proto::{
            encode_enable_processing,
            encode_publish_initdata,
            encode_start_control,
            layout,
            ChannelIndex,
            ControlOpcode,
            QueuePriority,
            RtkitEndpoint, //
        },
        queue::{
            QueueParameters,
            QueuePointersG17G,
            QueueRecordG17G, //
        }, //
    },
    hw::{
        g17g::{
            self,
            boot_tables as g17g_data, //
        },
        g17p,
        g17c,
        g17s::{
            self,
            boot_tables as g17s_data, //
        },
        regs::{
            asc,
            sgx,
            uat, //
        },
        ChipConfig,
        HardwareId, //
    },
    mem::{
        dsb_sy,
        tlbi_vmalle1os,
        FirmwareMemory, //
    },
    pgtable::FirmwarePageTables,
    rx::{
        PeerRxChannels,
        RxDrainer, //
    }, //
};

const PB_TABLE_OFFSET: u64 = 0x015e_0000;

/// Zero-backed firmware high-VA runs required by `G17P` cold boot.
#[rustfmt::skip]
const G17P_FIRMWARE_RUNS: &[(u64, usize, u64)] = &[
    (0xffff_fc20_0000_0000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_0001_0000, 2, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_0002_0000, 94, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_001a_0000, 1, uat::PTE_FW_SHARED_RO),
    (0xffff_fc20_001a_8000, 1, uat::PTE_FW_SHARED_RO),
    (0xffff_fc20_001b_0000, 1, uat::PTE_FW_SHARED_RO),
    (0xffff_fc20_001b_8000, 1, uat::PTE_FW_SHARED_RO),
    (0xffff_fc20_001c_0000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_001c_8000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_001d_0000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_001d_8000, 8, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_0020_0000, 8, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_015d_8000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_015e_0000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_015e_8000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_015f_0000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_015f_8000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_0160_0000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_0160_8000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_0161_0000, 1, uat::PTE_FW_SHARED_RO),
    (0xffff_fc20_0161_8000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_0162_0000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_0162_8000, 1, uat::PTE_FW_SHARED_RW),
    (0xffff_fc20_0163_0000, 1, uat::PTE_FW_SHARED_RO),
    (0xffff_fc20_c000_0000, 1, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c000_8000, 2, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c001_8000, 37, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c00b_0000, 129, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c02b_8000, 38, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c035_8000, 61, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c045_0000, 85, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c05a_8000, 1, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c05b_0000, 1, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c05b_8000, 2, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c05c_8000, 2, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c05d_8000, 3, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c05e_8000, 4, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c060_0000, 6, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c062_0000, 1, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c062_8000, 1, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c063_0000, 13, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c066_8000, 50, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c073_8000, 13, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c077_0000, 4, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c078_8000, 10, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c07b_8000, 1, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c07c_0000, 1, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c07c_8000, 1, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c07d_0000, 8, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c07f_8000, 8, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c082_0000, 1, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c082_8000, 1, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c083_0000, 1, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c083_8000, 1, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c084_0000, 2, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c085_0000, 4, uat::PTE_FW_PRIVATE_RW),
    (0xffff_fc20_c086_8000, 1, uat::PTE_FW_PRIVATE_RW),
];

/// Context-0 low-VA aliases required by `G17P` cold boot.
#[rustfmt::skip]
const G17P_CTX0_ALIASES: &[(u64, usize, u64, u64)] = &[
    (0x70_0000_0000, 37, 0xffff_fc20_c001_8000, uat::PTE_GPU_SHARED_RO_EXEC),
    (0x70_0009_8000, 129, 0xffff_fc20_c00b_0000, uat::PTE_GPU_SHARED_RO_EXEC),
    (0x70_002a_0000, 38, 0xffff_fc20_c02b_8000, uat::PTE_GPU_SHARED_RO_EXEC),
    (0x70_0034_0000, 61, 0xffff_fc20_c035_8000, uat::PTE_GPU_SHARED_RO_EXEC),
    (0x70_0043_8000, 8, 0xffff_fc20_001d_8000, uat::PTE_GPU_SHARED_RO_EXEC),
    (0x70_0046_0000, 8, 0xffff_fc20_0020_0000, uat::PTE_GPU_SHARED_RO_EXEC),
    (0x70_0183_8000, 1, 0xffff_fc20_015e_0000, uat::PTE_GPU_SHARED_RW),
    (0x70_0184_0000, 1, 0xffff_fc20_015e_8000, uat::PTE_GPU_SHARED_RW),
    (0x70_0184_8000, 8, 0xffff_fc20_c07d_0000, uat::PTE_GPU_SHARED_RW),
    (0x70_0187_0000, 8, 0xffff_fc20_c07f_8000, uat::PTE_GPU_SHARED_RW),
];

/// Secondary ASC extra-1 calibration bytes at `FW_VA_BASE + 0x197400` on `G17P`.
const G17P_SEC_EXTRA1_RUNS: &[(usize, &[u8])] = &[
    (0x14, &[0x01]),
    (0x2c, &[0x01]),
    (0x30, &[0x01]),
    (0x40, &[0x01]),
    (0x4c, &[0x01]),
    (0x50, &[0x6a, 0x18]),
];

/// Publish a `G17P`/`G17G` `LifetimeTick` (`0x2e`) control housekeeping message
/// asynchronously on the 256-slot control ring without stalling the render hot path.
/// Only backpressures if the control ring has <= 16 free slots remaining.
pub(super) fn send_lifetime_tick(fw: &mut FirmwareSession, sequence: u32) -> Result {
    if fw.has_crashed() {
        return Err(EIO);
    }
    if fw
        .chip()
        .scheduled_profile()
        .is_some_and(|p| p.drain_control_before_render)
    {
        fw.wait_control_drained()?;
    } else {
        let ctrl = fw.control;
        let need_wait = {
            let mem = fw.mem.as_ref().ok_or(ENODEV)?;
            let pt = fw.pt.as_ref().ok_or(ENODEV)?;
            ctrl.cursors(mem, pt)?.available() <= 16
        };
        if need_wait {
            let start = Instant::<Monotonic>::now();
            loop {
                if fw.has_crashed() {
                    return Err(EIO);
                }
                let avail = {
                    let mem = fw.mem.as_ref().ok_or(ENODEV)?;
                    let pt = fw.pt.as_ref().ok_or(ENODEV)?;
                    ctrl.cursors(mem, pt)?.available()
                };
                if avail > 16 {
                    break;
                }
                if start.elapsed().as_millis() >= 250 {
                    pr_err!(
                        "gravity: lifetime_tick(seq={}) backpressure timeout\n",
                        sequence
                    );
                    return Err(ETIMEDOUT);
                }
                fsleep(Delta::from_micros(50));
            }
        }
    }
    let msg = LifetimeTickMsg::new(sequence);
    {
        let mem = fw.mem.as_mut().ok_or(ENODEV)?;
        let pt = fw.pt.as_ref().ok_or(ENODEV)?;
        let _ = fw.control.publish(mem, pt, msg.as_bytes())?;
    }
    crate::mem::dmb_oshst();
    fw.send_rtkit(0, RtkitEndpoint::Doorbell as u8, encode_enable_processing())
}

/// Dual-ASC cold boot for A18 Pro / MacBook Neo (`G17P`).
pub(super) fn boot_g17p(
    pdev: &platform::Device<Bound>,
    chip: &'static ChipConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    sgx_io: &SgxIoMem<'_>,
    asc_primary: &AscIoMem<'_>,
    asc_secondary: &AscIoMem<'_>,
) -> Result<KBox<FirmwareSession>> {
    let dev = pdev.as_ref();
    let fw_sec = dt.regions.firmware_secondary.ok_or(ENODEV)?;

    let asc_ios = [asc_primary, asc_secondary];
    let mut asc_ctrls = [asc::CPU_CONTROL::zeroed(); 2];
    for (i, (io, name)) in asc_ios.iter().zip([c"primary", c"secondary"]).enumerate() {
        let ctrl = io.read(asc::CPU_CONTROL);
        let status = io.read(asc::CPU_STATUS);
        dev_info!(
            dev,
            "gravity: {} {} cold ASC control={:#x} status={:#x}\n",
            chip.name,
            name,
            ctrl.into_raw(),
            status.into_raw()
        );
        if ctrl.run() {
            dev_err!(dev, "gravity: {} ASC is already running\n", name);
            return Err(EBUSY);
        }
        asc_ctrls[i] = ctrl;
    }

    let p0 = sgx_io.try_read(sgx::POWER_ENABLE_0)?;
    sgx_io.try_write_reg(p0.with_enable(true))?;
    let p1 = sgx_io.try_read(sgx::POWER_ENABLE_1)?;
    sgx_io.try_write_reg(p1.with_enable(true))?;
    dsb_sy();

    let mut session = FirmwareSession::make_empty_session(
        chip,
        true,
        layout::FW_VA_BASE + g17p::init_layout::HWDATA_OFFSET,
        layout::FW_VA_BASE + PB_TABLE_OFFSET,
        BootState::ScheduledG17 { render_ordinal: 0, lifetime_tick_seq: 0 },
    )?;
    let mut mem = FirmwareMemory::new(&dt.regions)?;
    let pt = FirmwarePageTables::new(dev, &mut mem, chip.uat.ias, true)?;

    for slot in 3..uat::MAX_CONTEXTS {
        let at = mem.ttbs_base() + (slot as u64) * (uat::TTBAT_ENTRY_SIZE as u64);
        *mem.phys_struct_mut::<crate::fw::initdata::TtbatEntry>(at)? =
            crate::fw::initdata::TtbatEntry::default();
    }
    mem.clean_phys(mem.ttbs_base(), uat::MAX_CONTEXTS * uat::TTBAT_ENTRY_SIZE)?;

    let specs = [
        (
            FirmwareRole::Primary,
            c"primary",
            0usize,
            dt.regions.firmware,
        ),
        (FirmwareRole::Secondary, c"secondary", 1usize, fw_sec),
    ];
    for (role, name, mbox_idx, fw_region) in specs {
        let peer_data = Arc::new(
            AscPeerData {
                dev: pdev.into(),
                role,
                name,
                firmware_region: fw_region,
                crashed: AtomicBool::new(false),
                acknowledged: AtomicBool::new(false),
                last_message: AtomicU64::new(0),
                notify_count: AtomicU64::new(0),
                notify_hub: session.notify_hub.clone(),
            },
            GFP_KERNEL,
        )?;
        let rtkit = KBox::pin(
            rtkit::RtKit::<AscRtkitOps>::new(dev, Some(name), mbox_idx, peer_data.clone())?,
            GFP_KERNEL,
        )?;
        session.peers.push(
            AscPeer {
                rtkit,
                data: peer_data,
                started: false,
            },
            GFP_KERNEL,
        )?;
    }
    session.mem = Some(mem);
    session.pt = Some(pt);

    for (i, peer) in session.peers.iter_mut().enumerate() {
        peer.started = true;
        asc_ios[i].write_reg(asc_ctrls[i].with_run(true));
        dsb_sy();
        peer.rtkit.as_mut().boot().inspect_err(|e| {
            dev_err!(
                dev,
                "gravity: {} RTKit boot failed: {:?}\n",
                peer.data.name,
                e
            );
        })?;
        if peer.data.crashed.load(Ordering::Acquire) {
            return Err(EIO);
        }
        for ep in [RtkitEndpoint::Firmware as u8, RtkitEndpoint::Doorbell as u8] {
            if !peer.rtkit.as_mut().has_endpoint(ep) {
                dev_err!(
                    dev,
                    "gravity: {} missing RTKit endpoint {:#x}\n",
                    peer.data.name,
                    ep
                );
                return Err(ENODEV);
            }
        }
        dev_info!(
            dev,
            "gravity: {} {} RTKit management boot complete\n",
            chip.name,
            peer.data.name
        );
    }

    let all_channels = {
        let s = &mut *session;
        let mem = s.mem.as_mut().ok_or(EINVAL)?;
        let pt = s.pt.as_mut().ok_or(EINVAL)?;
        FirmwareSession::write_cold_handoff(mem)?;
        pt.adopt_boot_tables(mem)?;
        pt.clear_upper_fw_l0(mem)?;
        populate_g17p_graph(dev, chip, dt, mem, pt)?
    };

    for i in 0..ChannelIndex::WORK_TX_COUNT {
        session.work_tx[i] = OuterTxChannel::new(all_channels[0][i], layout::OUTER_TX_ENTRY_SIZE);
    }
    session.control = ControlChannel::new(all_channels[0][ChannelIndex::Control as usize]);
    session.control_secondary = Some(ControlChannel::new(
        all_channels[1][ChannelIndex::Control as usize],
    ));
    session.rx = RxDrainer::new_dual(
        PeerRxChannels {
            event: all_channels[0][ChannelIndex::EventRx as usize],
            trace: all_channels[0][ChannelIndex::TraceRx as usize],
        },
        PeerRxChannels {
            event: all_channels[1][ChannelIndex::EventRx as usize],
            trace: all_channels[1][ChannelIndex::TraceRx as usize],
        },
    );

    let roots = [
        layout::FW_VA_BASE + g17p::init_layout::ROOT_OFFSET as u64,
        layout::FW_VA_BASE
            + (g17p::init_layout::ROOT_OFFSET + g17p::init_layout::SECONDARY_ROOT_DELTA) as u64,
    ];
    for (i, peer) in session.peers.iter_mut().enumerate() {
        peer.rtkit
            .as_mut()
            .start_endpoint(RtkitEndpoint::Firmware as u8)?;
        peer.rtkit
            .as_mut()
            .start_endpoint(RtkitEndpoint::Doorbell as u8)?;
        let msg = encode_publish_initdata(roots[i]);
        dev_info!(
            dev,
            "gravity: {} publishing {} InitRoot {:#018x}\n",
            chip.name,
            peer.data.name,
            roots[i]
        );
        peer.rtkit
            .as_mut()
            .send_message(RtkitEndpoint::Firmware as u8, msg)?;
    }

    let start = Instant::<Monotonic>::now();
    loop {
        if session.has_crashed() {
            return Err(EIO);
        }
        if session
            .peers
            .iter()
            .all(|p| p.data.acknowledged.load(Ordering::Acquire))
        {
            break;
        }
        if start.elapsed().as_millis() >= BOOT_TIMEOUT_MS {
            dev_err!(
                dev,
                "gravity: {} dual-ASC InitDataAck timeout (primary={} secondary={})\n",
                chip.name,
                session.peers[0].data.acknowledged.load(Ordering::Acquire),
                session.peers[1].data.acknowledged.load(Ordering::Acquire),
            );
            return Err(ETIMEDOUT);
        }
        fsleep(Delta::from_millis(5));
    }
    dev_info!(
        dev,
        "gravity: {} both ASCs acknowledged InitData (0x0009)\n",
        chip.name
    );

    session.send_rtkit(0, RtkitEndpoint::Doorbell as u8, encode_start_control())?;
    fsleep(Delta::from_millis(12));
    session.send_rtkit(1, RtkitEndpoint::Doorbell as u8, encode_start_control())?;

    {
        let clusters = u64::from(chip.boot_profile.clusters);
        let cores_per_cl = u64::from(hw_id.cores_per_cluster.max(1));
        let hw_core_mask = sgx_io
            .try_read(sgx::CORE_MASK_0)
            .map_or(0, |r| r.into_raw());
        let core_mask = dt.power.core_mask.map(|m| m as u32).unwrap_or_else(|| {
            let full = (1u32 << cores_per_cl) - 1;
            if hw_core_mask != 0 && (hw_core_mask & !full) == 0 {
                hw_core_mask
            } else if let Some(default_mask) = chip.boot_profile.default_core_mask {
                default_mask
            } else {
                full
            }
        });
        let active_cores = u64::from(core_mask.count_ones());
        let topology = (clusters << 32) | (cores_per_cl << 40) | (active_cores << 48);
        dev_info!(
            dev,
            "gravity: {} status topology={:#018x} core_mask={:#x} (hw_fuse={:#x})\n",
            chip.name,
            topology,
            core_mask,
            hw_core_mask,
        );
        let status_b_va = layout::FW_VA_BASE
            + g17p::init_layout::PRIMARY_WORK_STATE_OFFSET as u64
            + g17p::init_layout::STATUS_B_OFFSET as u64;
        let fwctl_va = layout::FW_VA_BASE + g17p::init_layout::FWCTL_OFFSET as u64;

        let s = &mut *session;
        let mem = s.mem.as_mut().ok_or(EINVAL)?;
        let pt = s.pt.as_ref().ok_or(EINVAL)?;
        for (off, val) in [
            (0x4018u64, topology),
            (0x4020, u64::from(core_mask)),
            (0x40b0, 5),
            (0x48e0, fwctl_va),
            (0x48e8, fwctl_va + 0x40),
        ] {
            pt.write_fw_u64(mem, status_b_va + off, val)?;
        }
    }

    session.send_rtkit(0, RtkitEndpoint::Doorbell as u8, encode_enable_processing())?;
    fsleep(Delta::from_millis(100));

    if session.has_crashed() {
        return Err(EIO);
    }
    let rx_stats = session.drain_rx()?;
    {
        let mem = session.mem.as_ref().ok_or(EINVAL)?;
        let pt = session.pt.as_ref().ok_or(EINVAL)?;
        let c0 = session.control.cursors(mem, pt)?;
        let c1 = session.control_secondary.ok_or(EINVAL)?.cursors(mem, pt)?;
        dev_info!(
            dev,
            "gravity: {} dual-ASC opening controls primary={:?} secondary={:?} rx(progress={} trace={} aux={})\n",
            chip.name,
            c0,
            c1,
            rx_stats.progress_reports,
            rx_stats.trace_credits,
            rx_stats.aux_credits,
        );
        if c0.read != 1
            || c0.done != 1
            || c0.producer != 1
            || c1.read != 1
            || c1.done != 1
            || c1.producer != 1
        {
            return Err(EIO);
        }
    }
    Ok(session)
}

/// M5 (`G17G`) firmware-global addresses populated in Stage 2 (`post_control`).
const G17G_BASE: u64 = layout::FW_VA_BASE;
const G17G_ROOTS: [u64; 2] = [G17G_BASE + 0x1a_8000, G17G_BASE + 0x1b_0000];
const G17G_MAIN: [u64; 2] = [G17G_BASE + 0xc07a_6ec0, G17G_BASE + 0xc07a_b380];
const G17G_HWDATA: u64 = G17G_BASE + 0xc078_8000;
const G17G_REGION_A: u64 = G17G_BASE + 0x1b_8000;
const G17G_REGION_C: u64 = G17G_BASE + 0x1a_0000;
const G17G_STATUS_A: [u64; 2] = [G17G_BASE + 0x2_f180, G17G_BASE + 0xe_3440];
const G17G_STATUS_B: u64 = G17G_BASE + 0x2_0340;
const G17G_REGIONS: [u64; 4] = [
    G17G_BASE + 0xc07f_8000,
    G17G_BASE + 0xc082_0000,
    G17G_BASE + 0xc084_8000,
    G17G_BASE + 0xc088_0000,
];
const G17G_ALIAS_OFFSETS: [u32; 4] = [0x184_8000, 0x187_0000, 0x189_8000, 0x18c_0000];
const G17G_AUXILIARY_TOKEN: u64 = g17g_data::AUXILIARY_TOKEN_VA;

const G17G_JOB_LIST: u64 = G17G_BASE;
const G17G_POINTERS: u64 = G17G_BASE + 0x1_0000;
const G17G_SCHEDULER_SLOTS: u64 = G17G_BASE + 0x160_0000;
const G17G_SCHEDULER_STATE: u64 = G17G_BASE + 0x160_8000;
const G17G_QUEUES: u64 = G17G_BASE + 0xc000_0000;
const G17G_ITEM_RINGS: u64 = G17G_BASE + 0xc000_8000;
const G17G_QUEUE_AUX: u64 = G17G_BASE + 0xc07c_0000;
const G17G_ADDRESS_TABLE: u64 = G17G_BASE + 0xc08a_8000;
const G17G_TARGET_RECORDS: u64 = G17G_BASE + 0xc08b_8000;

/// Device-wide boot compute operand directory/table VAs & page count (`11 × 512`).
const G17G_BOOT_DIRECTORY: u64 = 0x72_0000_0000;
const G17G_BOOT_TABLE: u64 = 0x72_0040_8000;
const G17G_COMPUTE_OPERAND_PAGES: u64 = 64 * 512;
const G17G_RENDER_OPERAND_PAGES: u64 = 16 * 512;

#[rustfmt::skip]
const G17G_POST_CONTROL_GLOBALS: &[(u64, usize)] = &[
    (G17G_JOB_LIST, 1), (G17G_POINTERS, 2), (G17G_BASE + 0x1d_8000, 8), (G17G_BASE + 0x20_0000, 8),
    (G17G_BASE + 0x15f_8000, 1), (G17G_SCHEDULER_SLOTS, 1), (G17G_SCHEDULER_STATE, 1),
    (G17G_BASE + 0x161_0000, 1), (G17G_BASE + 0x161_8000, 1), (G17G_BASE + 0x162_0000, 1),
    (G17G_BASE + 0x162_8000, 1), (G17G_BASE + 0x163_0000, 1), (G17G_QUEUES, 1), (G17G_ITEM_RINGS, 2),
    (G17G_QUEUE_AUX, 1), (G17G_BASE + 0xc07e_0000, 1), (G17G_ADDRESS_TABLE, 1),
    (G17G_BASE + 0xc08b_0000, 1), (G17G_BASE + 0xc08b_8000, 1), (G17G_BASE + 0xc08c_0000, 1),
    (G17G_BASE + 0xc08c_8000, 6), (G17G_BASE + 0xc08e_8000, 1),
];

fn g17g_main_config(role: FirmwareRole, channels: &[ChannelDesc; 17]) -> MainConfigG17G {
    let mut main = MainConfigG17G::for_role(role);
    main.hwdata = G17G_HWDATA.to_le_bytes();
    main.repeated_0 = (G17G_BASE + 0xc079_4e00).to_le_bytes();
    main.repeated_1 = main.repeated_0;
    for (dst, src) in main.channels.iter_mut().zip(channels.iter()) {
        *dst = ChannelEntry::new(src.states, src.ring);
    }
    let is_primary = role == FirmwareRole::Primary;
    if is_primary {
        main.auxiliary = [
            0xc078_a880u64,
            0xc078_b4c0,
            0xc078_c540,
            0xc079_4580,
            0xc079_4600,
        ]
        .map(|off| (G17G_BASE + off).to_le_bytes());
        main.regions[2].address = (G17G_BASE + 0x15f_0000).to_le_bytes();
    } else {
        main.unaligned_ptr = (G17G_BASE + 0xc078_d380).to_le_bytes();
    }
    for (region, offset) in main.regions.iter_mut().zip([0x183_8000u32, 0x184_0000]) {
        *region = RegionTriple {
            address: if !is_primary {
                [0; 8]
            } else if offset == 0x183_8000 {
                (G17G_BASE + 0xc07e_0000).to_le_bytes()
            } else {
                (G17G_BASE + 0x15e_8000).to_le_bytes()
            },
            value: offset.to_le_bytes(),
            kind: 0x72u32.to_le_bytes(),
        };
    }
    main
}

fn g17g_channel_control() -> [u8; 0x40] {
    let ctrl = crate::fw::initdata::ChannelControl::default_g17();
    let mut out = [0u8; 0x40];
    out.copy_from_slice(crate::fw::WireStruct::wire_as_bytes(&ctrl));
    out
}

fn g17g_resource_descriptor(
    index: u64,
    scratch: u64,
    ids: u64,
    status: u64,
    flags: u64,
    relative: u32,
) -> [u8; 0xa0] {
    let desc =
        crate::fw::initdata::G17gResourceDescriptor::new(index, scratch, ids, status, flags, relative);
    let mut out = [0u8; 0xa0];
    out.copy_from_slice(crate::fw::WireStruct::wire_as_bytes(&desc));
    out
}

fn g17g_write_operand_support(
    out: &mut [u8; 0x64],
    directory: u64,
    table: u64,
    state: u64,
    resource_mib: u32,
    cursor: u32,
    kind: u32,
) -> Result {
    let rec = crate::fw::render::OperandSupport::for_g17g(
        1,
        0,
        kind,
        2,
        0,
        directory,
        table,
        state,
        resource_mib,
        cursor,
    )
    .map_err(|_| EINVAL)?;
    out.copy_from_slice(rec.as_bytes());
    Ok(())
}

/// Stage-1 M5 (`G17G`) firmware RAM, MMIO, `HardwareData`, `MainConfigG17G`,
/// boot calibration pages, and primary/secondary `InitRoot` population.
fn populate_g17g_graph(
    dev: &Device<Bound>,
    dt: &DeviceTreeConfig,
    mem: &mut FirmwareMemory,
    pt: &FirmwarePageTables,
) -> Result {
    let page = uat::PAGE_SIZE;

    // 1. Allocate and map all 50 firmware RAM spans (~590 pages) with exact leaf flags.
    for &(va_base, pages, flags) in g17g_data::BOOT_RAM {
        for i in 0..pages {
            let va = va_base + (i * page) as u64;
            let pa = mem.alloc_dma(dev, page)?;
            pt.map_fw_range(dev, mem, va, pa, page, flags, false)?;
        }
    }

    // 2. Alias the 10 `0x72_xxxx_xxxx` spans into context 0 low-VA space.
    for &(low_base, high_base, pages, flags) in g17g_data::BOOT_ALIASES {
        pt.alias_fw_to_ctx(dev, mem, 0, low_base, high_base, pages * page, flags)?;
    }

    // 3. Map all 22 active MMIO register windows into firmware high-VA space.
    for &(_, physical, address, size, _, _, mode) in g17g_data::REGISTER_WINDOWS {
        let first = address & !uat::PAGE_OFFSET_MASK;
        let end = (address + u64::from(size) + uat::PAGE_OFFSET_MASK) & !uat::PAGE_OFFSET_MASK;
        let flags = if mode == 2 {
            0x00c0_0000_0000_0447
        } else {
            0x0080_0000_0000_0447
        };
        pt.map_fw_range(
            dev,
            mem,
            first,
            physical & !uat::PAGE_OFFSET_MASK,
            (end - first) as usize,
            flags,
            true,
        )?;
    }

    // 4. Write all 8 boot calibration pages + random auxiliary token.
    let mut page_buf = KVVec::new();
    page_buf.extend_with(page, 0u8, GFP_KERNEL)?;
    for seed in g17g_data::BOOT_PAGE_SEEDS {
        g17g_data::encode_boot_page(seed, &mut page_buf);
        pt.write_fw_bytes(mem, seed.va, &page_buf[..seed.size])?;
    }
    // SAFETY: `get_random_u32` has no caller memory or context preconditions.
    let token = unsafe { kernel::bindings::get_random_u32() };
    pt.write_fw_u32(mem, G17G_AUXILIARY_TOKEN, token)?;

    // 5. Write primary (`0xb8` B) and secondary (`0xc8` B) `InitRoot` records.
    let ver27 = encode_version_words([
        g17g::init_layout::INITDATA_VERSION_27_3[0] as u16,
        g17g::init_layout::INITDATA_VERSION_27_3[1] as u16,
        g17g::init_layout::INITDATA_VERSION_27_3[2] as u16,
        g17g::init_layout::INITDATA_VERSION_27_3[3] as u16,
    ]);
    let mut primary = InitRoot::for_role(FirmwareRole::Primary);
    primary.version = ver27;
    primary.region_a = G17G_REGION_A.to_le_bytes();
    primary.main_config = G17G_MAIN[0].to_le_bytes();
    primary.region_c = G17G_REGION_C.to_le_bytes();
    primary.status_a = G17G_STATUS_A[0].to_le_bytes();
    primary.status_b = G17G_STATUS_B.to_le_bytes();
    pt.write_fw_bytes(mem, G17G_ROOTS[0], primary.as_bytes(false))?;

    let mut secondary = InitRoot::for_role(FirmwareRole::Secondary);
    secondary.version = ver27;
    secondary.region_a = G17G_REGION_A.to_le_bytes();
    secondary.main_config = G17G_MAIN[1].to_le_bytes();
    secondary.region_c = G17G_REGION_C.to_le_bytes();
    secondary.status_a = G17G_STATUS_A[1].to_le_bytes();
    secondary.status_b = 0u64.to_le_bytes();
    secondary.extra_0 = (G17G_BASE + 0x2_ea80).to_le_bytes();
    secondary.extra_1 = (G17G_BASE + 0x19_7740).to_le_bytes();
    pt.write_fw_bytes(mem, G17G_ROOTS[1], secondary.as_bytes(true))?;

    // 6. Populate `HardwareData` (`0x3ef4` B) with the 59-slot MMIO table, OPP ladder,
    //    4 `0x72` alias regions, and status pointers.
    let mut hwdata = KVVec::new();
    hwdata.extend_with(g17g::init_layout::HWDATA_SIZE, 0u8, GFP_KERNEL)?;
    let alias_pairs = [
        (G17G_REGIONS[0], G17G_ALIAS_OFFSETS[0]),
        (G17G_REGIONS[1], G17G_ALIAS_OFFSETS[1]),
        (G17G_REGIONS[2], G17G_ALIAS_OFFSETS[2]),
        (G17G_REGIONS[3], G17G_ALIAS_OFFSETS[3]),
    ];
    encode_hwdata_g17g(
        &mut hwdata,
        dt,
        &alias_pairs,
        [G17G_BASE + 0x15e_0000, G17G_BASE + 0x15d_8000],
    )
    .map_err(|_| EINVAL)?;
    pt.write_fw_bytes(mem, G17G_HWDATA, &hwdata)?;

    // 7. Write primary & secondary `MainConfigG17G`, seed channel 12 producer=1 & status flags.
    for (idx, (role, channels)) in [
        (FirmwareRole::Primary, &g17g_data::PRIMARY_CHANNELS),
        (FirmwareRole::Secondary, &g17g_data::SECONDARY_CHANNELS),
    ]
    .into_iter()
    .enumerate()
    {
        let mc = g17g_main_config(role, channels);
        pt.write_fw_bytes(mem, G17G_MAIN[idx], mc.as_bytes())?;
        pt.write_fw_u32(mem, channels[ChannelIndex::Control as usize].states[2], 1)?;
        let st_a = crate::fw::initdata::G17gStatusAHeader {
            state: 0u32.into(),
            enable: 1u32.into(),
            pad_08: [0; 8],
            flag_10: 1u32.into(),
            flag_14: 1u32.into(),
        };
        pt.write_fw_bytes(mem, G17G_STATUS_A[idx], crate::fw::WireStruct::wire_as_bytes(&st_a))?;
    }
    let st_b = crate::fw::initdata::StatusControlHeader {
        state: 0u32.into(),
        enable: 1u32.into(),
    };
    pt.write_fw_bytes(mem, G17G_STATUS_B, crate::fw::WireStruct::wire_as_bytes(&st_b))?;
    Ok(())
}

/// Stage-2 M5 (`G17G`) post-control global object mapping and seeding.
fn post_control_g17g(
    dev: &Device<Bound>,
    mem: &mut FirmwareMemory,
    pt: &FirmwarePageTables,
) -> Result {
    let page = uat::PAGE_SIZE;
    for &(base, count) in G17G_POST_CONTROL_GLOBALS {
        for p in 0..count {
            let va = base + (p * page) as u64;
            let flags = if va == G17G_BASE + 0x161_0000 {
                g17g_data::SHARED_EXEC
            } else if va < G17G_QUEUES {
                g17g_data::SHARED_UXN
            } else {
                g17g_data::NORMAL_UXN
            };
            let pa = mem.alloc_dma(dev, page)?;
            pt.map_fw_range(dev, mem, va, pa, page, flags, false)?;
        }
    }

    for (addr, value) in [
        (G17G_JOB_LIST + 8, G17G_JOB_LIST),
        (G17G_SCHEDULER_SLOTS + 4, 1),
        (G17G_SCHEDULER_STATE, 1),
        (G17G_BASE + 0x161_8000, 3 | (3 << 32)),
        (G17G_BASE + 0x161_8060, 1),
        (G17G_ITEM_RINGS + 0x2870, G17G_BASE + 0xc060_0000),
        (G17G_ADDRESS_TABLE + 0x110, 0x50),
        (G17G_BASE + 0x2_4358, 0x0008_0a01_0000_0000),
        (G17G_BASE + 0x2_4360, 0x3bd),
        (G17G_BASE + 0x2_45d0, 5),
        (G17G_BASE + 0x2_f128, 2u64 << 32),
        (G17G_BASE + 0x1a_0094, 0x0000_0002_0000_0001),
        (G17G_BASE + 0x15e_0000, 0xff),
        (G17G_BASE + 0x15e_0008, 0x400),
        (G17G_BASE + 0x15e_0010, 0x400),
        (G17G_BASE + 0x15e_0400, 0x0000_0001_0000_0001),
        (G17G_BASE + 0x15e_0408, 1),
        (G17G_BASE + 0x15e_0600, 3),
        (G17G_BASE + 0x15e_0e00, 3),
        (G17G_BASE + 0x15e_0e20, 1),
        (G17G_BASE + 0x15e_0e28, 1),
        (G17G_BASE + 0x15e_8000, 0x8000_0030_0002_4000),
        (
            G17G_BASE + 0x15f_0000,
            (G17G_BOOT_DIRECTORY | (1u64 << 42)) >> 7,
        ),
        (G17G_BASE + 0x15f_0008, G17G_COMPUTE_OPERAND_PAGES << 32),
        (
            G17G_BASE + 0x15f_0010,
            0x0008_0000_0000_0000 | G17G_COMPUTE_OPERAND_PAGES,
        ),
        (
            G17G_BASE + 0x15f_0020,
            ((1u64 << 42) | (g17g::CTX0_ALIAS_BASE + 0x01aa_0000)) >> 7,
        ),
        (G17G_BASE + 0x15f_0028, G17G_RENDER_OPERAND_PAGES << 32),
        (
            G17G_BASE + 0x15f_0030,
            0x0008_0000_0000_0000 | G17G_RENDER_OPERAND_PAGES,
        ),
        (G17G_BASE + 0xc079_0078, 0x0000_002a_0000_1746),
        (G17G_BASE + 0xc00b_0000, 1),
        (G17G_BASE + 0xc00b_0008, 1 << 32),
        (G17G_BASE + 0xc00b_2100, 1),
        (G17G_BASE + 0xc00b_21d0, 0x0001_0000_0000_0000),
        (G17G_BASE + 0xc00b_21d8, 0xb180),
        (G17G_BASE + 0xc00b_21e0, 0x0200_0000_0000_0000),
        (G17G_BASE + 0xc00b_21e8, 0x0004_0000_0000_0000),
    ] {
        pt.write_fw_bytes(mem, addr, &value.to_le_bytes())?;
    }

    pt.write_fw_bytes(mem, G17G_QUEUE_AUX, &g17g_channel_control())?;
    for i in 0u64..2 {
        let stride = i * 0x2870;
        let rec = QueueRecordG17G::new(QueueParameters {
            pointers_va: G17G_POINTERS + stride,
            ring_va: G17G_ITEM_RINGS + stride,
            job_list_va: G17G_JOB_LIST,
            context_va: G17G_QUEUE_AUX,
            uuid: 0xb4,
            priority: QueuePriority::Realtime,
            aux_flags: 0,
        });
        pt.write_fw_bytes(
            mem,
            G17G_QUEUES + i * QueueRecordG17G::SIZE as u64,
            rec.as_bytes(),
        )?;
        let ptrs = QueuePointersG17G::with_write(i as u32);
        pt.write_fw_bytes(mem, G17G_POINTERS + stride, ptrs.as_bytes())?;
    }

    for i in 0u64..36 {
        let entry = crate::fw::initdata::G17gAddressTableEntry {
            scheduler_slot: crate::fw::FwPtr::from_va(G17G_SCHEDULER_SLOTS + i * 4),
            pad_08: [0; 0xf8],
        };
        pt.write_fw_bytes(
            mem,
            G17G_ADDRESS_TABLE + i * 0x100,
            crate::fw::WireStruct::wire_as_bytes(&entry),
        )?;
    }

    for i in 0u64..80 {
        let mut rec = crate::fw::render::SceneRecord::new(
            0x10_0008_0000u64 + i * 0x40,
            G17G_BASE + 0x162_0000 + i * 0x40,
            0x22_0000 + (i % 36) * 0x40,
            G17G_BASE + 0x161_8000 + 0x40,
        );
        rec.active = u32::from(i == 1).into();
        pt.write_fw_bytes(mem, G17G_TARGET_RECORDS + i * 0x80, rec.as_bytes())?;
    }

    for (i, start) in [0x11u32, 0x22, 0x33].into_iter().enumerate() {
        pt.write_fw_u32(mem, G17G_BASE + 0xc08c_0000 + (i * 8) as u64, start)?;
        for off in 0u32..16 {
            pt.write_fw_u32(
                mem,
                G17G_BASE + 0xc08c_8000 + (i * 64 + 4 * off as usize) as u64,
                start + off,
            )?;
        }
    }

    let mut support = [0u8; 0x64];
    g17g_write_operand_support(
        &mut support,
        G17G_BOOT_DIRECTORY | (1u64 << 42),
        G17G_BOOT_TABLE | (1u64 << 42),
        G17G_SCHEDULER_STATE,
        64 * 2,
        64 * 8,
        1,
    )?;
    pt.write_fw_bytes(mem, G17G_BASE + 0xc08b_0000, &support)?;

    let tail = g17g_resource_descriptor(
        G17G_BASE + 0xc08c_8000,
        0x10_0023_8000,
        G17G_BASE + 0xc08c_0000,
        G17G_BASE + 0x161_8000,
        G17G_BASE + 0x162_8000,
        0x22_8000,
    );
    pt.write_fw_bytes(mem, G17G_BASE + 0xc08e_8000, &tail)?;

    for (low, high) in [
        (0x72_0043_8000u64, G17G_BASE + 0x1d_8000),
        (0x72_0046_0000u64, G17G_BASE + 0x20_0000),
    ] {
        pt.alias_fw_to_ctx(dev, mem, 0, low, high, 8 * page, g17g_data::ALIAS_UXN)?;
    }

    tlbi_vmalle1os();
    dsb_sy();
    Ok(())
}

/// Dual-ASC cold boot for Apple M5 (`T8142` / `G17G`, macOS `27.3`).
///
/// Mirrors the complete two-stage M5 boot sequence:
/// 1. Pre-ASC host-owned UAT roots + borrowed `l2` + cold handoff + full 609-page
///    Stage-1 graph (`BOOT_RAM`, `BOOT_ALIASES`, 59 MMIO windows, 8 typed boot pages,
///    `HwDataG17G`, `MainConfigG17G`, primary/secondary `InitRoot`) + `TTBAT[0]`.
/// 2. Boot both ASCs via RTKit, validate firmware roots & `TTBAT[0]`.
/// 3. Publish `InitRoot` to both ASCs, await `InitDataAck (0x0009)`.
/// 4. Kick `0x0089` primary -> 12 ms -> `0x0089` secondary, await `[1, 1, 1]` on
///    channel 12 of both ASCs, then run Stage-2 `post_control_g17g()`.
pub(super) fn boot_g17g_with_hub(
    pdev: &platform::Device<Bound>,
    chip: &'static ChipConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    sgx_io: &SgxIoMem<'_>,
    asc_primary: &AscIoMem<'_>,
    asc_secondary: &AscIoMem<'_>,
    notify_hub: Option<Arc<crate::boot::AscNotifyHub>>,
) -> Result<KBox<FirmwareSession>> {
    let dev = pdev.as_ref();
    let fw_sec = dt.regions.firmware_secondary.ok_or(ENODEV)?;
    let asc_ios = [asc_primary, asc_secondary];
    let mut asc_ctrls = [asc::CPU_CONTROL::zeroed(); 2];
    for (i, (io, name)) in asc_ios.iter().zip([c"primary", c"secondary"]).enumerate() {
        let ctrl = io.read(asc::CPU_CONTROL);
        let status = io.read(asc::CPU_STATUS);
        dev_info!(
            dev,
            "gravity: {} {} cold ASC control={:#x} status={:#x}\n",
            chip.name,
            name,
            ctrl.into_raw(),
            status.into_raw()
        );
        if ctrl.run() {
            dev_err!(dev, "gravity: {} {} ASC already running\n", chip.name, name);
            return Err(EBUSY);
        }
        asc_ctrls[i] = ctrl;
    }

    let p0 = sgx_io.try_read(sgx::POWER_ENABLE_0)?;
    sgx_io.try_write_reg(p0.with_enable(true))?;
    let p1 = sgx_io.try_read(sgx::POWER_ENABLE_1)?;
    sgx_io.try_write_reg(p1.with_enable(true))?;
    dsb_sy();

    // On G17G `0x015e_0000` is the scheduler/resource config page (not a 16-byte PB
    // table) and `0x015e_8000` holds the upper-root PB window seeded in `post_control_g17g`.
    let mut session = FirmwareSession::make_empty_session_with_hub(
        chip,
        true,
        G17G_HWDATA,
        0,
        BootState::ScheduledG17 { render_ordinal: 0, lifetime_tick_seq: 0 },
        notify_hub,
    )?;

    // Prepare host-owned UAT roots, borrowed `l2`, cold handoff, full Stage-1
    // firmware graph, and `TTBAT[0]` BEFORE releasing either ASC CPU.
    let mut mem = FirmwareMemory::new(&dt.regions)?;
    let pt = FirmwarePageTables::new_g17g(dev, &mut mem)?;
    {
        let handoff = mem.handoff_base();
        mem.zero_phys(handoff, uat::PAGE_SIZE)?;
        {
            let hdr = mem.phys_struct_mut::<crate::fw::initdata::G17ColdHandoffHeader>(handoff)?;
            hdr.host_magic = HANDOFF_COLD_MAGIC.into();
            hdr.context_value = 0xffffu32.into();
            hdr.flag = 1;
        }
        mem.clean_phys(handoff, uat::PAGE_SIZE)?;
        mem.zero_phys(mem.ttbs_base(), uat::MAX_CONTEXTS * uat::TTBAT_ENTRY_SIZE)?;
        mem.clean_phys(mem.ttbs_base(), uat::MAX_CONTEXTS * uat::TTBAT_ENTRY_SIZE)?;
    }
    populate_g17g_graph(dev, dt, &mut mem, &pt)?;
    pt.publish_boot_context(&mut mem, 0)?;

    for i in 0..ChannelIndex::WORK_TX_COUNT {
        session.work_tx[i] = OuterTxChannel::new(
            g17g_data::PRIMARY_CHANNELS[i],
            layout::OUTER_TX_ENTRY_SIZE,
        );
    }
    session.control = ControlChannel::new(g17g_data::PRIMARY_CHANNELS[ChannelIndex::Control as usize]);
    session.control_secondary = Some(ControlChannel::new(
        g17g_data::SECONDARY_CHANNELS[ChannelIndex::Control as usize],
    ));
    session.rx = RxDrainer::new_dual(
        PeerRxChannels {
            event: g17g_data::PRIMARY_CHANNELS[ChannelIndex::EventRx as usize],
            trace: g17g_data::PRIMARY_CHANNELS[ChannelIndex::TraceRx as usize],
        },
        PeerRxChannels {
            event: g17g_data::SECONDARY_CHANNELS[ChannelIndex::EventRx as usize],
            trace: g17g_data::SECONDARY_CHANNELS[ChannelIndex::TraceRx as usize],
        },
    );

    let specs = [
        (
            FirmwareRole::Primary,
            c"primary",
            0usize,
            dt.regions.firmware,
        ),
        (FirmwareRole::Secondary, c"secondary", 1usize, fw_sec),
    ];
    for (role, name, mbox_idx, fw_region) in specs {
        let peer_data = Arc::new(
            AscPeerData {
                dev: pdev.into(),
                role,
                name,
                firmware_region: fw_region,
                crashed: AtomicBool::new(false),
                acknowledged: AtomicBool::new(false),
                last_message: AtomicU64::new(0),
                notify_count: AtomicU64::new(0),
                notify_hub: session.notify_hub.clone(),
            },
            GFP_KERNEL,
        )?;
        let rtkit = KBox::pin(
            rtkit::RtKit::<AscRtkitOps>::new(dev, Some(name), mbox_idx, peer_data.clone())?,
            GFP_KERNEL,
        )?;
        session.peers.push(
            AscPeer {
                rtkit,
                data: peer_data,
                started: false,
            },
            GFP_KERNEL,
        )?;
    }
    session.mem = Some(mem);
    session.pt = Some(pt);

    for (i, peer) in session.peers.iter_mut().enumerate() {
        peer.started = true;
        asc_ios[i].write_reg(asc_ctrls[i].with_run(true));
        dsb_sy();
        peer.rtkit.as_mut().boot()?;
        if peer.data.crashed.load(Ordering::Acquire) {
            return Err(EIO);
        }
        dev_info!(
            dev,
            "gravity: {} {} RTKit management boot complete\n",
            chip.name,
            peer.data.name
        );
    }

    {
        let mem = session.mem.as_ref().ok_or(EINVAL)?;
        let pt = session.pt.as_ref().ok_or(EINVAL)?;
        pt.validate_g17g_roots(mem)?;
    }

    dsb_sy();
    for (i, peer) in session.peers.iter_mut().enumerate() {
        peer.rtkit
            .as_mut()
            .start_endpoint(RtkitEndpoint::Firmware as u8)?;
        peer.rtkit
            .as_mut()
            .start_endpoint(RtkitEndpoint::Doorbell as u8)?;
        let msg = encode_publish_initdata(G17G_ROOTS[i]);
        dev_info!(
            dev,
            "gravity: {} publishing {} InitRoot {:#018x}\n",
            chip.name,
            peer.data.name,
            G17G_ROOTS[i]
        );
        peer.rtkit
            .as_mut()
            .send_message(RtkitEndpoint::Firmware as u8, msg)?;
    }

    let start = Instant::<Monotonic>::now();
    loop {
        if session.has_crashed() {
            return Err(EIO);
        }
        if session
            .peers
            .iter()
            .all(|p| p.data.acknowledged.load(Ordering::Acquire))
        {
            break;
        }
        if start.elapsed().as_millis() >= BOOT_TIMEOUT_MS {
            dev_err!(
                dev,
                "gravity: {} dual-ASC InitDataAck timeout (primary={} secondary={})\n",
                chip.name,
                session.peers[0].data.acknowledged.load(Ordering::Acquire),
                session.peers[1].data.acknowledged.load(Ordering::Acquire),
            );
            return Err(ETIMEDOUT);
        }
        fsleep(Delta::from_millis(5));
    }
    dev_info!(
        dev,
        "gravity: {} both ASCs acknowledged InitData (0x0009)\n",
        chip.name
    );

    session.send_rtkit(0, RtkitEndpoint::Doorbell as u8, encode_start_control())?;
    fsleep(Delta::from_millis(12));
    session.send_rtkit(1, RtkitEndpoint::Doorbell as u8, encode_start_control())?;

    // Wait for channel 12 [read, done, producer] == [1, 1, 1] on both ASCs.
    let mut retired = false;
    for _ in 0..50 {
        if session.has_crashed() {
            return Err(EIO);
        }
        let (c0, c1) = {
            let mem = session.mem.as_ref().ok_or(EINVAL)?;
            let pt = session.pt.as_ref().ok_or(EINVAL)?;
            (
                session.control.cursors(mem, pt)?,
                session.control_secondary.ok_or(EINVAL)?.cursors(mem, pt)?,
            )
        };
        if c0.read > 1
            || c0.done > 1
            || c0.producer > 1
            || c1.read > 1
            || c1.done > 1
            || c1.producer > 1
        {
            dev_err!(
                dev,
                "gravity: {} opening control out-of-range primary={:?} secondary={:?}\n",
                chip.name,
                c0,
                c1
            );
            return Err(EIO);
        }
        if c0.read == 1
            && c0.done == 1
            && c0.producer == 1
            && c1.read == 1
            && c1.done == 1
            && c1.producer == 1
        {
            retired = true;
            break;
        }
        fsleep(Delta::from_millis(10));
    }
    if !retired {
        dev_err!(dev, "gravity: {} opening control timed out\n", chip.name);
        return Err(ETIMEDOUT);
    }

    // Stage 2: install and seed all 22 post-control global objects + `0x72` aliases.
    {
        let s = &mut *session;
        let mem = s.mem.as_mut().ok_or(EINVAL)?;
        let pt = s.pt.as_ref().ok_or(EINVAL)?;
        post_control_g17g(dev, mem, pt)?;
    }

    let _ = hw_id;
    dev_info!(
        dev,
        "gravity: {} dual-ASC macOS 27.3 Stage-1 + Stage-2 boot complete\n",
        chip.name
    );
    Ok(session)
}

fn populate_g17p_graph(
    dev: &Device<Bound>,
    chip: &ChipConfig,
    dt: &DeviceTreeConfig,
    mem: &mut FirmwareMemory,
    pt: &FirmwarePageTables,
) -> Result<[[ChannelDesc; ChannelIndex::COUNT]; 2]> {
    use g17p::init_layout as il;

    let base = layout::FW_VA_BASE;
    let hwdata_va = base + il::HWDATA_OFFSET;
    let fwctl_va = base + il::FWCTL_OFFSET as u64;

    let core_objs: [(u64, usize, u64); 12] = [
        (
            il::PRIVATE_CLUSTER_OFFSET as u64,
            il::PRIVATE_CLUSTER_SIZE,
            uat::PTE_FW_SHARED_RW,
        ),
        (
            il::FWCTL_OFFSET as u64,
            uat::PAGE_SIZE,
            uat::PTE_FW_SHARED_RW,
        ),
        (
            il::HWDATA_OFFSET,
            il::SHARED_CLUSTER_SIZE,
            uat::PTE_FW_PRIVATE_RW,
        ),
        (
            il::HWDATA_OFFSET + il::HWDATA_REGION_OFFSETS[0] as u64,
            uat::PAGE_SIZE,
            uat::PTE_FW_PRIVATE_RW,
        ),
        (
            il::HWDATA_OFFSET + il::HWDATA_REGION_OFFSETS[1] as u64,
            uat::PAGE_SIZE,
            uat::PTE_FW_PRIVATE_RW,
        ),
        (
            il::ROOT_OFFSET as u64,
            uat::PAGE_SIZE,
            uat::PTE_FW_SHARED_RO,
        ),
        (
            (il::ROOT_OFFSET + il::SECONDARY_ROOT_DELTA) as u64,
            uat::PAGE_SIZE,
            uat::PTE_FW_SHARED_RO,
        ),
        (
            (il::ROOT_OFFSET - il::SECONDARY_ROOT_DELTA) as u64,
            uat::PAGE_SIZE,
            uat::PTE_FW_SHARED_RO,
        ),
        (
            (il::ROOT_OFFSET + 2 * il::SECONDARY_ROOT_DELTA) as u64,
            uat::PAGE_SIZE,
            uat::PTE_FW_SHARED_RO,
        ),
        (0x015d_8000, uat::PAGE_SIZE, uat::PTE_FW_SHARED_RW),
        (PB_TABLE_OFFSET, uat::PAGE_SIZE, uat::PTE_FW_SHARED_RW),
        (0x015e_8000, uat::PAGE_SIZE, uat::PTE_FW_SHARED_RW),
    ];
    for (off, sz, flags) in core_objs {
        let pa = mem.alloc_dma(dev, sz)?;
        pt.map_fw_range(dev, mem, base + off, pa, sz, flags, false)?;
    }

    let mut bundle = KVVec::new();
    bundle.extend_with(il::SHARED_CLUSTER_SIZE, 0, GFP_KERNEL)?;
    let regions = [
        HardwareRegionEntry {
            lead: 0x100u32.to_le_bytes(),
            low_offset: 0x184_8000u32.to_le_bytes(),
            high_va: (base + 0xc07d_0000).to_le_bytes(),
            count: 0x800u32.to_le_bytes(),
            stride: 0x40u32.to_le_bytes(),
            trail: 0u32.to_le_bytes(),
            ..HardwareRegionEntry::default()
        },
        HardwareRegionEntry {
            lead: 0u32.to_le_bytes(),
            low_offset: 0x187_0000u32.to_le_bytes(),
            high_va: (base + 0xc07f_8000).to_le_bytes(),
            count: 0x800u32.to_le_bytes(),
            stride: 0x40u32.to_le_bytes(),
            trail: 2u32.to_le_bytes(),
            ..HardwareRegionEntry::default()
        },
    ];
    encode_bundle_g17p(&mut bundle, chip, dt, &regions).map_err(|_| EINVAL)?;

    let mut private = KVVec::new();
    private.extend_with(il::PRIVATE_CLUSTER_SIZE, 0, GFP_KERNEL)?;
    let addr_objs = il::MAIN_AUX_OFFSETS.map(|o| hwdata_va + o as u64);
    let mut all_channels = [[ChannelDesc::default(); ChannelIndex::COUNT]; 2];

    for (slot, role) in [FirmwareRole::Primary, FirmwareRole::Secondary]
        .into_iter()
        .enumerate()
    {
        let main_off = if role == FirmwareRole::Primary {
            il::PRIMARY_MAIN_OFFSET
        } else {
            il::SECONDARY_MAIN_OFFSET
        };
        let main_va = hwdata_va + main_off as u64;
        let st_off = if role == FirmwareRole::Primary {
            il::PRIMARY_WORK_STATE_OFFSET
        } else {
            il::SECONDARY_WORK_STATE_OFFSET
        };
        let sa_off = if role == FirmwareRole::Primary {
            il::PRIMARY_STATUS_A_OFFSET
        } else {
            il::SECONDARY_STATUS_A_OFFSET
        };
        let st_va = base + st_off as u64;
        let sa_va = base + sa_off as u64;
        let sb_va = if role == FirmwareRole::Primary {
            st_va + il::STATUS_B_OFFSET as u64
        } else {
            0
        };

        let mut mc = MainConfigG17P::for_role(role);
        mc.hwdata = hwdata_va.to_le_bytes();
        let rep = (hwdata_va + 0xc500).to_le_bytes();
        mc.repeated_0 = rep;
        mc.repeated_1 = rep;
        for i in 0..ChannelIndex::COUNT {
            let entry = if i <= 12 {
                let s0 = st_va + il::WORK_STATE_OFFSETS[i] as u64;
                let ring = if i < 12 {
                    hwdata_va + il::WORK_RING_OFFSETS[i] as u64
                } else {
                    main_va + 0x4c0
                };
                ChannelEntry::new([s0, s0 + 0x10, s0 + 0x20], ring)
            } else if i == ChannelIndex::EventRx as usize {
                ChannelEntry::new([sa_va + 0x40, sa_va + 0x2c0, sa_va + 0x80], sa_va + 0x4ac0)
            } else if i == ChannelIndex::TraceRx as usize {
                ChannelEntry::new(
                    [sa_va + 0x240, sa_va + 0xa_6ac0, sa_va + 0x280],
                    sa_va + 0xa_fac0,
                )
            } else if i == ChannelIndex::FaultStats as usize {
                ChannelEntry::new([sa_va + 0x2_d2c0, 0, 0], 0)
            } else {
                ChannelEntry::default()
            };
            mc.channels[i] = entry;
            all_channels[slot][i] = ChannelDesc::from_wire(&entry);
        }

        if role == FirmwareRole::Primary {
            mc.auxiliary = addr_objs.map(u64::to_le_bytes);
            mc.regions = [
                RegionTriple {
                    address: (base + 0xc07c_8000).to_le_bytes(),
                    value: 0x0183_8000u32.to_le_bytes(),
                    kind: 0x70u32.to_le_bytes(),
                },
                RegionTriple {
                    address: (base + PB_TABLE_OFFSET).to_le_bytes(),
                    value: 0x0184_0000u32.to_le_bytes(),
                    kind: 0x70u32.to_le_bytes(),
                },
                RegionTriple {
                    address: (base + 0x015e_8000).to_le_bytes(),
                    value: 0u32.to_le_bytes(),
                    kind: 0u32.to_le_bytes(),
                },
            ];
        } else {
            mc.auxiliary = addr_objs.map(u64::to_le_bytes);
            mc.regions = [
                RegionTriple {
                    address: 0u64.to_le_bytes(),
                    value: 0x0183_8000u32.to_le_bytes(),
                    kind: 0x70u32.to_le_bytes(),
                },
                RegionTriple {
                    address: 0u64.to_le_bytes(),
                    value: 0x0184_0000u32.to_le_bytes(),
                    kind: 0x70u32.to_le_bytes(),
                },
                RegionTriple::default(),
            ];
            mc.unaligned_ptr = (addr_objs[2] + 0xe40).to_le_bytes();
        }
        bundle[main_off..main_off + MainConfigG17P::SIZE].copy_from_slice(mc.as_bytes());

        let sa_rel = sa_off - il::PRIVATE_CLUSTER_OFFSET;
        <crate::fw::initdata::StatusControlHeader as crate::fw::WireStruct>::wire_from_bytes_mut(&mut private[sa_rel..])
            .map_err(|_| EINVAL)?
            .enable = 1u32.into();

        if role == FirmwareRole::Primary {
            let sb_rel = (st_off + il::STATUS_B_OFFSET) - il::PRIVATE_CLUSTER_OFFSET;
            write_primary_status(
                &mut private[sb_rel..sb_rel + il::PRIMARY_STATUS_SIZE],
                chip.boot_profile,
                fwctl_va,
                fwctl_va + 0x40,
                dt.power.max_power_mw,
                dt.power.fast_die0_release_temp,
            )
            .map_err(|_| EINVAL)?;
            let mut root0 = InitRoot::for_role(FirmwareRole::Primary);
            root0.region_a =
                (base + (il::ROOT_OFFSET + 2 * il::SECONDARY_ROOT_DELTA) as u64).to_le_bytes();
            root0.main_config = main_va.to_le_bytes();
            root0.region_c =
                (base + (il::ROOT_OFFSET - il::SECONDARY_ROOT_DELTA) as u64).to_le_bytes();
            root0.status_a = sa_va.to_le_bytes();
            root0.status_b = sb_va.to_le_bytes();
            pt.write_fw_bytes(
                mem,
                base + il::ROOT_OFFSET as u64,
                root0.as_bytes(false),
            )?;
        } else {
            let ex1_rel = il::SECONDARY_ROOT_EXTRA_OFFSETS[1] - il::PRIVATE_CLUSTER_OFFSET;
            for &(off, bytes) in G17P_SEC_EXTRA1_RUNS {
                private[ex1_rel + off..ex1_rel + off + bytes.len()].copy_from_slice(bytes);
            }
            let mut root1 = InitRoot::for_role(FirmwareRole::Secondary);
            root1.region_a =
                (base + (il::ROOT_OFFSET + 2 * il::SECONDARY_ROOT_DELTA) as u64).to_le_bytes();
            root1.main_config = main_va.to_le_bytes();
            root1.region_c =
                (base + (il::ROOT_OFFSET - il::SECONDARY_ROOT_DELTA) as u64).to_le_bytes();
            root1.status_a = sa_va.to_le_bytes();
            root1.status_b = 0u64.to_le_bytes();
            root1.extra_0 = (base + il::SECONDARY_ROOT_EXTRA_OFFSETS[0] as u64).to_le_bytes();
            root1.extra_1 = (base + il::SECONDARY_ROOT_EXTRA_OFFSETS[1] as u64).to_le_bytes();
            pt.write_fw_bytes(
                mem,
                base + (il::ROOT_OFFSET + il::SECONDARY_ROOT_DELTA) as u64,
                root1.as_bytes(true),
            )?;
        }
    }

    let sec_ctrl_state = all_channels[1][ChannelIndex::Control as usize].states[0] + 0xc0;
    <crate::fw::hwdata::BundleG17PExt as crate::fw::WireStruct>::wire_from_bytes_mut(
        &mut bundle[0x8ed8..],
    )
    .map_err(|_| EINVAL)?
    .sec_ctrl_state = crate::fw::FwPtr::from_va(sec_ctrl_state);

    pt.write_fw_bytes(mem, base + il::PRIVATE_CLUSTER_OFFSET as u64, &private)?;
    pt.write_fw_bytes(mem, hwdata_va, &bundle)?;

    let mut region_c = KVVec::new();
    region_c.extend_with(chip.boot_profile.region_c_size, 0, GFP_KERNEL)?;
    write_region_c(&mut region_c, chip.boot_profile, dt.power.max_power_mw).map_err(|_| EINVAL)?;
    pt.write_fw_bytes(
        mem,
        base + (il::ROOT_OFFSET - il::SECONDARY_ROOT_DELTA) as u64,
        &region_c,
    )?;

    let page = uat::PAGE_SIZE as u64;
    for spec in &g17p::MMIO_APERTURES {
        let page_off = spec.fixed_va & uat::PAGE_OFFSET_MASK;
        let map_size = ((page_off + spec.size + page - 1) & !uat::PAGE_OFFSET_MASK) as usize;
        pt.map_fw_range(
            dev,
            mem,
            spec.fixed_va - page_off,
            spec.phys_base - page_off,
            map_size,
            spec.access.pte_flags(),
            false,
        )?;
    }

    for &(va, pages, flags) in G17P_FIRMWARE_RUNS {
        pt.ensure_fw_mapped(dev, mem, va, pages * uat::PAGE_SIZE, flags)?;
    }

    {
        use crate::fw::{initdata::G17pBootCtxBlock, WireStruct};
        let mut blk0 = KVVec::new();
        blk0.extend_with(G17pBootCtxBlock::WIRE_SIZE, 0u8, GFP_KERNEL)?;
        {
            let b = G17pBootCtxBlock::wire_init_in_slice(&mut blk0).map_err(|_| EINVAL)?;
            b.config_200 = 0x1000_0000_0000_0004u64.into();
            b.mask_220 = 0xffff_0c00_0000_0001u64.into();
            b.slots_350[0] = 0x0002_3803_8000_0003u64.into();
            b.active_mask_378 = 0x003f_ffff_ffff_ffffu64.into();
        }
        pt.ensure_ctx_mapped(dev, mem, 1, 0x70_0043_8000, 8 * uat::PAGE_SIZE, uat::PTE_GPU_SHARED_RW)?;
        pt.write_fw_bytes(mem, 0xffff_fc20_001d_8000, &blk0)?;

        let mut blk1 = KVVec::new();
        blk1.extend_with(G17pBootCtxBlock::WIRE_SIZE, 0u8, GFP_KERNEL)?;
        {
            let b = G17pBootCtxBlock::wire_init_in_slice(&mut blk1).map_err(|_| EINVAL)?;
            b.config_200 = 0x1000_0400_0000_0004u64.into();
            b.mask_220 = 0xffff_1800_0000_0003u64.into();
            b.flag_228 = 1u64.into();
            b.aperture_230 = 0x100_0000_0000u64.into();
            b.slots_350 = [
                0x0002_b003_8000_4c05u64.into(),
                0x0000_8003_8000_4c3eu64.into(),
                0x0000_b803_8000_4c77u64.into(),
                0x0000_5003_8000_4cb0u64.into(),
            ];
            b.active_mask_378 = 0x003f_ffff_ffff_ffffu64.into();
        }
        pt.ensure_ctx_mapped(dev, mem, 1, 0x70_0046_0000, 8 * uat::PAGE_SIZE, uat::PTE_GPU_SHARED_RW)?;
        pt.write_fw_bytes(mem, 0xffff_fc20_0020_0000, &blk1)?;
    }

    let ch_ctrl = crate::fw::initdata::ChannelControl::default_g17();
    pt.write_fw_bytes(
        mem,
        0xffff_fc20_c07b_8000,
        crate::fw::WireStruct::wire_as_bytes(&ch_ctrl),
    )?;

    for &(low_va, pages, high_va, flags) in G17P_CTX0_ALIASES {
        pt.alias_fw_to_ctx(dev, mem, 0, low_va, high_va, pages * uat::PAGE_SIZE, flags)?;
    }

    let sup = crate::fw::render::OperandSupportG17PRender::new(
        1,
        0,
        0x70_0000_0000,
        0x70_0020_8000,
        0xffff_fc20_0160_0000,
        0x1900,
        28,
    );
    pt.write_fw_bytes(mem, 0xffff_fc20_c082_8000, sup.as_bytes())?;
    pt.write_fw_u32(mem, 0xffff_fc20_0160_0000, 2)?;

    let pb_rec = crate::fw::render::ParameterDescriptor::new_with_upper(0x10_0019_0000, 0x20, false)
        .map_err(|_| EINVAL)?;
    let disp_rec =
        crate::fw::render::OperandBankEntry::new(1u64 << 59, 0x70_0200_0000, 28 * 256);
    let comp_disp =
        crate::fw::render::OperandBankEntry::new(1u64 << 59, 0x70_0000_0000, 21 * 256);
    pt.write_ctx_bytes(mem, 0, 0x70_0183_8000, &pb_rec.as_bytes()[..8])?;
    pt.write_ctx_bytes(mem, 0, 0x70_0184_0000, disp_rec.as_bytes())?;
    pt.write_ctx_bytes(mem, 0, 0x70_0184_0020, comp_disp.as_bytes())?;
    pt.write_fw_bytes(mem, 0xffff_fc20_015e_8000, disp_rec.as_bytes())?;
    pt.write_fw_bytes(mem, 0xffff_fc20_015e_8020, comp_disp.as_bytes())?;

    for (idx, addr) in [0xffff_fc20_c07d_0000u64, 0xffff_fc20_c07f_8000u64]
        .into_iter()
        .enumerate()
    {
        use crate::fw::{initdata::ControlJobEntry, WireStruct};
        let entries = [
            ControlJobEntry::new(
                0x0001_0000_0000_0013,
                if idx == 1 { 0 } else { 0x20 },
                0xffff_fc20_c001_8000,
                0xffff_fc20_c000_0000,
            ),
            ControlJobEntry::new(
                0x0101_0000_0000_0223,
                if idx == 1 { 0 } else { 0x82 },
                0xffff_fc20_c00b_0000,
                0xffff_fc20_c000_00c0,
            ),
        ];
        for (j, e) in entries.iter().enumerate() {
            pt.write_fw_bytes(
                mem,
                addr + (j * ControlJobEntry::WIRE_SIZE) as u64,
                e.wire_as_bytes(),
            )?;
        }
    }

    for (slot, role) in [FirmwareRole::Primary, FirmwareRole::Secondary]
        .into_iter()
        .enumerate()
    {
        let ch = all_channels[slot][ChannelIndex::Control as usize];
        let msg = OpeningMsg::for_role(role);
        pt.write_fw_bytes(mem, ch.ring, msg.as_bytes())?;
        for &st_va in &ch.states {
            pt.write_fw_u32(mem, st_va, 1)?;
        }
    }

    pt.mirror_secondary_l0(mem)?;
    mem.zero_phys(mem.ttbs_base(), uat::MAX_CONTEXTS * uat::TTBAT_ENTRY_SIZE)?;
    pt.publish_boot_context(mem, 0)?;
    pt.publish_boot_context(mem, 1)?;
    Ok(all_channels)
}

// ============================================================================
// M5 Pro (`T6050` / `G17S`) dual-ASC wrapped SKSM cold boot (macOS 27.3 ABI)
// ============================================================================

fn g17s_main_config(role: FirmwareRole, channels: &[ChannelDesc; 17]) -> MainConfigG17G {
    let mut main = MainConfigG17G::for_role(role);
    main.hwdata = g17s::init_layout::HWDATA_VA.to_le_bytes();
    main.repeated_0 = 0xffff_fc20_c07b_8340u64.to_le_bytes();
    main.repeated_1 = main.repeated_0;
    for (dst, src) in main.channels.iter_mut().zip(channels.iter()) {
        *dst = ChannelEntry::new(src.states, src.ring);
    }
    let is_primary = role == FirmwareRole::Primary;
    if is_primary {
        main.auxiliary = [
            0xffff_fc20_c07a_2880u64,
            0xffff_fc20_c07a_34c0,
            0xffff_fc20_c07a_4540,
            0xffff_fc20_c07b_7ac0,
            0xffff_fc20_c07b_7b40,
        ]
        .map(u64::to_le_bytes);
        main.regions[2].address = g17s::GLOBAL_OPERAND_BANK_VA.to_le_bytes();
    } else {
        main.unaligned_ptr = 0xffff_fc20_c07a_5380u64.to_le_bytes();
    }
    for (region, offset) in main.regions.iter_mut().zip([0x183_8000u32, 0x184_0000]) {
        *region = RegionTriple {
            address: if !is_primary {
                [0; 8]
            } else if offset == 0x183_8000 {
                0xffff_fc20_c07f_0000u64.to_le_bytes()
            } else {
                (layout::FW_VA_BASE + g17s::init_layout::PB_TABLE_OFFSET).to_le_bytes()
            },
            value: offset.to_le_bytes(),
            kind: 0x72u32.to_le_bytes(),
        };
    }
    main
}

fn populate_g17s_graph(
    dev: &Device<Bound>,
    dt: &DeviceTreeConfig,
    mem: &mut FirmwareMemory,
    pt: &FirmwarePageTables,
) -> Result {
    let page = uat::PAGE_SIZE;

    // 1. Allocate and map all 40 firmware RAM spans with exact leaf attributes.
    for &(va_base, pages, flags) in g17s_data::BOOT_RAM {
        for i in 0..pages {
            let va = va_base + (i * page) as u64;
            let pa = mem.alloc_dma(dev, page)?;
            pt.map_fw_range(dev, mem, va, pa, page, flags, false)?;
        }
    }

    // 2. Map all 35 firmware MMIO apertures into TTBR1.
    for &(va_base, pa_base, pages, flags) in g17s_data::BOOT_IO {
        pt.map_fw_range(dev, mem, va_base, pa_base, pages * page, flags, true)?;
    }

    // 3. Alias the 10 `0x72_xxxx_xxxx` spans into context 0 low-VA space.
    for &(low_base, high_base, pages, flags) in g17s_data::BOOT_ALIASES {
        pt.alias_fw_to_ctx(dev, mem, 0, low_base, high_base, pages * page, flags)?;
    }

    // 4. Write all pre-init calibration, HwData, DVFS/PMP, and status seed pages.
    let mut page_buf = KVVec::new();
    page_buf.extend_with(page, 0u8, GFP_KERNEL)?;
    for seed in g17s_data::BOOT_PAGE_SEEDS {
        page_buf.fill(0);
        for &(off, val) in seed.u32s {
            crate::fw::put_u32(&mut page_buf, off, val);
        }
        pt.write_fw_bytes(mem, seed.va, &page_buf)?;
    }

    // Overlay board DT power budget if provided (`apple,max-power-milliwatt`).
    if let Some(max_mw) = dt.power.max_power_mw.filter(|&v| v != 0) {
        pt.write_fw_u32(mem, g17s::init_layout::REGION_C_VA + 0x9c, max_mw)?;
        pt.write_fw_u32(mem, g17s::init_layout::HWDATA_VA + 0x5d98, max_mw)?;
        pt.write_fw_u32(mem, g17s::init_layout::HWDATA_VA + 0x5e50, max_mw)?;
    }

    // 5. Write primary (`0xb8` B) and secondary (`0xc8` B) `InitRoot` records.
    let ver27 = encode_version_words(g17s::init_layout::INITDATA_VERSION_27_3);
    let mut primary = InitRoot::for_role(FirmwareRole::Primary);
    primary.version = ver27;
    primary.region_a = g17s::init_layout::REGION_A_VA.to_le_bytes();
    primary.main_config = g17s::init_layout::MAIN_PRIMARY_VA.to_le_bytes();
    primary.region_c = g17s::init_layout::REGION_C_VA.to_le_bytes();
    primary.status_a = g17s::init_layout::STATUS_A_PRIMARY_VA.to_le_bytes();
    primary.status_b = g17s::init_layout::STATUS_B_VA.to_le_bytes();
    pt.write_fw_bytes(mem, g17s::init_layout::ROOT_PRIMARY_VA, primary.as_bytes(false))?;

    let mut secondary = InitRoot::for_role(FirmwareRole::Secondary);
    secondary.version = ver27;
    secondary.region_a = g17s::init_layout::REGION_A_VA.to_le_bytes();
    secondary.main_config = g17s::init_layout::MAIN_SECONDARY_VA.to_le_bytes();
    secondary.region_c = g17s::init_layout::REGION_C_VA.to_le_bytes();
    secondary.status_a = g17s::init_layout::STATUS_A_SECONDARY_VA.to_le_bytes();
    secondary.status_b = 0u64.to_le_bytes();
    secondary.extra_0 = (layout::FW_VA_BASE + 0x2_ea80).to_le_bytes();
    secondary.extra_1 = (layout::FW_VA_BASE + 0x19_7800).to_le_bytes();
    pt.write_fw_bytes(
        mem,
        g17s::init_layout::ROOT_SECONDARY_VA,
        secondary.as_bytes(true),
    )?;

    // 6. Write primary & secondary `MainConfigG17G`, opening control messages (`0x15` / `0x2a`),
    //    and seed channel 12 producer=1.
    for (role, main_va, channels, op) in [
        (
            FirmwareRole::Primary,
            g17s::init_layout::MAIN_PRIMARY_VA,
            &g17s_data::PRIMARY_CHANNELS,
            ControlOpcode::OpeningPrimaryG17S,
        ),
        (
            FirmwareRole::Secondary,
            g17s::init_layout::MAIN_SECONDARY_VA,
            &g17s_data::SECONDARY_CHANNELS,
            ControlOpcode::OpeningSecondary,
        ),
    ] {
        let mc = g17s_main_config(role, channels);
        pt.write_fw_bytes(mem, main_va, mc.as_bytes())?;
        let msg = OpeningMsg::from_opcode(op);
        let ctrl_ch = channels[ChannelIndex::Control as usize];
        pt.write_fw_bytes(mem, ctrl_ch.ring, msg.as_bytes())?;
        pt.write_fw_u32(mem, ctrl_ch.states[2], 1)?;
    }

    Ok(())
}

/// Populate the firmware graph for Apple M5 Max (`T6050` / `G17C`, 100% UNTESTED).
///
/// Reuses the `G17S` RAM/alias/seed layout and applies all `G17S -> G17C` deltas:
/// - Dynamic PIO TTBR1 mapping & `hwdata + 0x0640..+0x0fa0` VA shifts for
///   8-MCC / 6-MCC (`active-mcc-bit-vector`), 4 AFR banks, and 4 cluster DVFM banks
///   (keeping dual-die Slots 13 and 59 strictly zero).
/// - 64-bit active-core mask (`hwdata + 0x267c`), popcount (`+0x10a4`, `+0x268c`),
///   `core_id = 0x19` (`+0x10d4`), `max_cores = 40` (`+0x10dc`), and `SGX + 0xd04018`
///   block masks (`+0x2668`, `+0x266c`, `+0x2670`).
/// - 4-cluster / 4-AFR 320-bit thermal sensor masks (`+0x76a4`, `+0x807c`, `+0x9f54`, `+0xd60c`).
/// - Power-controller tunable `3000 -> 2000` (`hwdata + 0x9ca8` and `status_a_aux + 0x608`),
///   4-cluster GPU/SRAM leakage floats (`+0x17560..+0x1756f`, `+0x175e0..+0x175ef`), and
///   full 4-cluster power budget propagation.
fn populate_g17c_graph(
    dev: &Device<Bound>,
    chip: &ChipConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    mem: &mut FirmwareMemory,
    pt: &FirmwarePageTables,
) -> Result<u64> {
    let page = uat::PAGE_SIZE;

    // 1. Allocate and map all 40 firmware RAM spans with exact leaf attributes.
    for &(va_base, pages, flags) in g17s_data::BOOT_RAM {
        for i in 0..pages {
            let va = va_base + (i * page) as u64;
            let pa = mem.alloc_dma(dev, page)?;
            pt.map_fw_range(dev, mem, va, pa, page, flags, false)?;
        }
    }

    // 2. Dynamically map firmware MMIO apertures into TTBR1 (expanding PIO Slots 3, 20, 24).
    let active_mcc_mask = dt
        .power
        .active_mcc_mask
        .filter(|&m| m != 0)
        .unwrap_or(chip.boot_profile.default_active_mcc_mask)
        & 0xff;
    let mcc_banks = active_mcc_mask.count_ones();
    if mcc_banks == 0 {
        return Err(EINVAL);
    }
    let delta_mcc = (i64::from(mcc_banks) - 4) * 0x1_8000;
    let delta_afr = 0x8_0000i64; // 2 extra AFR banks * 0x4_0000
    let delta_dvfm = 0x2_0000i64; // 2 extra DVFM banks * 0x1_0000
    let pio_rw_flags: u64 = 0x00c0_0000_0000_0447;

    // Dedicated non-PIO mapping (`0xffff_fc20_001c_8000`) and Slot 0 (`0xffff_fc21_8000_0000`).
    for &(va_base, pa_base, pages, flags) in &g17s_data::BOOT_IO[..2] {
        pt.map_fw_range(dev, mem, va_base, pa_base, pages * page, flags, true)?;
    }

    // Slot 3 (`MCache`): one 6-page (96 KiB) bank per set bit in `active-mcc-bit-vector`.
    let mut first_mcc_pa = 0u64;
    let mut mcc_idx = 0u64;
    for bit in 0..8u32 {
        if (active_mcc_mask & (1u32 << bit)) != 0 {
            let pa = g17c::g17c_mcc_bank_pa(bit);
            if mcc_idx == 0 {
                first_mcc_pa = pa;
            }
            let va = 0xffff_fc21_8000_8000u64 + mcc_idx * 0x1_8000;
            pt.map_fw_range(dev, mem, va, pa, 6 * page, pio_rw_flags, true)?;
            mcc_idx += 1;
        }
    }

    // Slots 4..19 (shifted by `delta_mcc`).
    for &(va_base, pa_base, pages, flags) in g17s_data::BOOT_IO {
        if (0xffff_fc21_8007_0000..0xffff_fc21_8010_0000).contains(&va_base) {
            pt.map_fw_range(
                dev,
                mem,
                va_base.wrapping_add_signed(delta_mcc),
                pa_base,
                pages * page,
                flags,
                true,
            )?;
        }
    }

    // Slot 20 (`AFR`): 4 banks × 16 pages (`0x4_0000` each = `0x10_0000` total).
    let afr_va_base = 0xffff_fc21_8010_0000u64.wrapping_add_signed(delta_mcc);
    for (idx, &pa) in g17c::G17C_AFR_BANKS_PA.iter().enumerate() {
        let va = afr_va_base + (idx as u64) * 0x4_0000;
        pt.map_fw_range(dev, mem, va, pa, 16 * page, pio_rw_flags, true)?;
    }

    // Slots 21..23 (shifted by `delta_mcc + delta_afr`).
    for &(va_base, pa_base, pages, flags) in g17s_data::BOOT_IO {
        if (0xffff_fc21_8018_8000..0xffff_fc21_801b_0000).contains(&va_base) {
            pt.map_fw_range(
                dev,
                mem,
                va_base.wrapping_add_signed(delta_mcc + delta_afr),
                pa_base,
                pages * page,
                flags,
                true,
            )?;
        }
    }

    // Slot 24 (`DVFM`): 4 contiguous cluster banks (`0x23_00ec_0000..0x23_00ef_ffff`, 16 pages).
    let dvfm_va_base = 0xffff_fc21_801b_0000u64.wrapping_add_signed(delta_mcc + delta_afr);
    pt.map_fw_range(
        dev,
        mem,
        dvfm_va_base,
        g17c::G17C_DVFM_BASE_PA,
        16 * page,
        pio_rw_flags,
        true,
    )?;

    // Slots 25..58 (shifted by `delta_mcc + delta_afr + delta_dvfm`).
    for &(va_base, pa_base, pages, flags) in g17s_data::BOOT_IO {
        if va_base >= 0xffff_fc21_801d_8000 {
            pt.map_fw_range(
                dev,
                mem,
                va_base.wrapping_add_signed(delta_mcc + delta_afr + delta_dvfm),
                pa_base,
                pages * page,
                flags,
                true,
            )?;
        }
    }

    // 3. Alias the 10 `0x72_xxxx_xxxx` spans into context 0 low-VA space.
    for &(low_base, high_base, pages, flags) in g17s_data::BOOT_ALIASES {
        pt.alias_fw_to_ctx(dev, mem, 0, low_base, high_base, pages * page, flags)?;
    }

    // 4. Write all pre-init calibration, HwData, DVFS/PMP, and status seed pages,
    //    patching the PIO descriptor table inside `hwdata + 0x0640..+0x0fa0` in memory.
    let mut page_buf = KVVec::new();
    page_buf.extend_with(page, 0u8, GFP_KERNEL)?;
    for seed in g17s_data::BOOT_PAGE_SEEDS {
        page_buf.fill(0);
        for &(off, val) in seed.u32s {
            crate::fw::put_u32(&mut page_buf, off, val);
        }
        if seed.va == g17s::init_layout::HWDATA_VA {
            // Update Slot 3 (`MCache`) physical base and total mapped size.
            crate::fw::put_u64(&mut page_buf, 0x06b8, first_mcc_pa);
            crate::fw::put_u32(&mut page_buf, 0x06c8, mcc_banks * 0x1_8000);
            // Shift all subsequent populated PIO slot VAs (leaving Slots 13 & 59 null).
            for slot in 4..60usize {
                let base = 0x0640 + slot * 0x28;
                let va = crate::fw::get_u64(&page_buf, base + 0x08);
                if va != 0 {
                    let shift = if slot <= 20 {
                        delta_mcc
                    } else if slot <= 24 {
                        delta_mcc + delta_afr
                    } else {
                        delta_mcc + delta_afr + delta_dvfm
                    };
                    crate::fw::put_u64(&mut page_buf, base + 0x08, va.wrapping_add_signed(shift));
                    if slot == 20 {
                        crate::fw::put_u32(&mut page_buf, base + 0x10, 0x10_0000);
                    } else if slot == 24 {
                        crate::fw::put_u32(&mut page_buf, base + 0x10, 0x04_0000);
                    }
                }
            }
        }
        pt.write_fw_bytes(mem, seed.va, &page_buf)?;
    }

    // 5. Patch G17C topology, 64-bit active-core mask, thermal masks, tunable, leakage, and power budget.
    let hwdata = g17s::init_layout::HWDATA_VA;
    let status_a_aux_page = layout::FW_VA_BASE + 0x2_c000;
    let full_mask = (1u64 << g17c::G17C_MAX_CORES) - 1;
    let core_mask = dt
        .power
        .core_mask
        .filter(|&m| m != 0)
        .map(|m| m & full_mask)
        .unwrap_or_else(|| {
            let hw = hw_id.raw_core_mask_lo & full_mask;
            if hw != 0 {
                hw
            } else {
                full_mask
            }
        });
    let active_cores = core_mask.count_ones();
    let cfg2 = hw_id.id_features_1;
    let block_mask = |hi_shift: u32, lo_shift: u32, fallback: u32| -> u32 {
        let cnt = ((cfg2 >> hi_shift) & 0xf) * ((cfg2 >> lo_shift) & 0xf);
        if cnt > 0 && cnt < 32 {
            (1u32 << cnt) - 1
        } else {
            fallback
        }
    };

    pt.write_fw_u32(mem, hwdata + 0x10a4, active_cores)?;
    pt.write_fw_u64(mem, hwdata + 0x10a8, u64::from(active_mcc_mask))?;
    pt.write_fw_u32(mem, hwdata + 0x10d4, g17c::G17C_CORE_ID)?;
    pt.write_fw_u32(mem, hwdata + 0x10dc, g17c::G17C_MAX_CORES)?;
    pt.write_fw_u32(mem, hwdata + 0x2668, block_mask(16, 0, 0x0f))?;
    pt.write_fw_u32(mem, hwdata + 0x266c, block_mask(20, 4, 0x07))?;
    pt.write_fw_u32(mem, hwdata + 0x2670, block_mask(24, 8, 0x07))?;
    pt.write_fw_u64(mem, hwdata + 0x267c, core_mask)?;
    pt.write_fw_u64(mem, hwdata + 0x2684, 0)?;
    pt.write_fw_u32(mem, hwdata + 0x268c, active_cores)?;

    // 320-bit thermal telemetry sensor masks (4 clusters × 0x6fcc_3fcc, 4 AFRs = 0x303).
    for off in [0x76b0u64, 0x76b4, 0x9f60, 0x9f64, 0xd618, 0xd61c] {
        pt.write_fw_u32(mem, hwdata + off, 0x6fcc_3fcc)?;
    }
    pt.write_fw_u64(mem, hwdata + 0x807c, 0x0000_0303)?;
    pt.write_fw_u32(mem, hwdata + 0x9f54, 0x0000_0303)?;
    pt.write_fw_u32(mem, hwdata + 0xd60c, 0x0000_0303)?;

    // Power-controller tunable (`3000 -> 2000` on `core_id == 0x19`).
    pt.write_fw_u32(mem, hwdata + 0x9ca8, g17c::G17C_POWER_CTRL_TUNABLE)?;
    pt.write_fw_u32(
        mem,
        status_a_aux_page + 0x3088,
        g17c::G17C_POWER_CTRL_TUNABLE,
    )?;

    // 4-cluster per-cluster GPU & SRAM leakage arrays (`+0x17560..+0x1756f`, `+0x175e0..+0x175ef`).
    for i in 0..4usize {
        pt.write_fw_u32(
            mem,
            hwdata + 0x17560 + (i as u64) * 4,
            g17c::G17C_DEFAULT_GPU_LEAKAGE_F32[i],
        )?;
        pt.write_fw_u32(
            mem,
            hwdata + 0x175e0 + (i as u64) * 4,
            g17c::G17C_DEFAULT_SRAM_LEAKAGE_F32[i],
        )?;
    }

    // 4-cluster GPU power budget (prefer DT `apple,max-power-milliwatt`).
    let max_mw = dt
        .power
        .max_power_mw
        .filter(|&v| v != 0)
        .unwrap_or(chip.boot_profile.default_max_power_mw);
    for va in [
        g17s::init_layout::REGION_C_VA + 0x9c,
        status_a_aux_page + 0x2bd4,
        hwdata + 0x5d98,
        hwdata + 0x5e50,
        hwdata + 0x9824,
        hwdata + 0x9828,
        hwdata + 0x982c,
        hwdata + 0x9964,
    ] {
        pt.write_fw_u32(mem, va, max_mw)?;
    }

    dev_info!(
        dev,
        "gravity: {} (UNTESTED) topology core_mask={:#012x} ({} cores) mcc={:#x} ({} banks) max_power={}mW\n",
        chip.name,
        core_mask,
        active_cores,
        active_mcc_mask,
        mcc_banks,
        max_mw,
    );

    // 6. Write primary (`0xb8` B) and secondary (`0xc8` B) `InitRoot` records.
    let ver27 = encode_version_words(g17s::init_layout::INITDATA_VERSION_27_3);
    let mut primary = InitRoot::for_role(FirmwareRole::Primary);
    primary.version = ver27;
    primary.region_a = g17s::init_layout::REGION_A_VA.to_le_bytes();
    primary.main_config = g17s::init_layout::MAIN_PRIMARY_VA.to_le_bytes();
    primary.region_c = g17s::init_layout::REGION_C_VA.to_le_bytes();
    primary.status_a = g17s::init_layout::STATUS_A_PRIMARY_VA.to_le_bytes();
    primary.status_b = g17s::init_layout::STATUS_B_VA.to_le_bytes();
    pt.write_fw_bytes(mem, g17s::init_layout::ROOT_PRIMARY_VA, primary.as_bytes(false))?;

    let mut secondary = InitRoot::for_role(FirmwareRole::Secondary);
    secondary.version = ver27;
    secondary.region_a = g17s::init_layout::REGION_A_VA.to_le_bytes();
    secondary.main_config = g17s::init_layout::MAIN_SECONDARY_VA.to_le_bytes();
    secondary.region_c = g17s::init_layout::REGION_C_VA.to_le_bytes();
    secondary.status_a = g17s::init_layout::STATUS_A_SECONDARY_VA.to_le_bytes();
    secondary.status_b = 0u64.to_le_bytes();
    secondary.extra_0 = (layout::FW_VA_BASE + 0x2_ea80).to_le_bytes();
    secondary.extra_1 = (layout::FW_VA_BASE + 0x19_7800).to_le_bytes();
    pt.write_fw_bytes(
        mem,
        g17s::init_layout::ROOT_SECONDARY_VA,
        secondary.as_bytes(true),
    )?;

    // 7. Write primary & secondary `MainConfigG17G`, opening control messages (`0x15` / `0x2a`),
    //    and seed channel 12 producer=1.
    for (role, main_va, channels, op) in [
        (
            FirmwareRole::Primary,
            g17s::init_layout::MAIN_PRIMARY_VA,
            &g17s_data::PRIMARY_CHANNELS,
            ControlOpcode::OpeningPrimaryG17S,
        ),
        (
            FirmwareRole::Secondary,
            g17s::init_layout::MAIN_SECONDARY_VA,
            &g17s_data::SECONDARY_CHANNELS,
            ControlOpcode::OpeningSecondary,
        ),
    ] {
        let mc = g17s_main_config(role, channels);
        pt.write_fw_bytes(mem, main_va, mc.as_bytes())?;
        let msg = OpeningMsg::from_opcode(op);
        let ctrl_ch = channels[ChannelIndex::Control as usize];
        pt.write_fw_bytes(mem, ctrl_ch.ring, msg.as_bytes())?;
        pt.write_fw_u32(mem, ctrl_ch.states[2], 1)?;
    }

    Ok(core_mask)
}

/// Cold-boot Apple M5 Pro (`T6050` / `G17S`, macOS `27.3` dual-ASC wrapped SKSM ABI).
pub(super) fn boot_g17s(
    pdev: &platform::Device<Bound>,
    chip: &'static ChipConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    sgx_io: &SgxIoMem<'_>,
    asc_primary: &AscIoMem<'_>,
    asc_secondary: &AscIoMem<'_>,
) -> Result<KBox<FirmwareSession>> {
    boot_g17_wrapped(pdev, chip, dt, hw_id, sgx_io, asc_primary, asc_secondary, false)
}

/// Cold-boot Apple M5 Max (`T6050` / `G17C`, macOS `27.3` dual-ASC wrapped SKSM ABI).
///
/// **WARNING: 100% UNTESTED on real M5 Max hardware.**
pub(super) fn boot_g17c(
    pdev: &platform::Device<Bound>,
    chip: &'static ChipConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    sgx_io: &SgxIoMem<'_>,
    asc_primary: &AscIoMem<'_>,
    asc_secondary: &AscIoMem<'_>,
) -> Result<KBox<FirmwareSession>> {
    boot_g17_wrapped(pdev, chip, dt, hw_id, sgx_io, asc_primary, asc_secondary, true)
}

fn boot_g17_wrapped(
    pdev: &platform::Device<Bound>,
    chip: &'static ChipConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    sgx_io: &SgxIoMem<'_>,
    asc_primary: &AscIoMem<'_>,
    asc_secondary: &AscIoMem<'_>,
    is_g17c: bool,
) -> Result<KBox<FirmwareSession>> {
    let dev = pdev.as_ref();
    let fw_sec = dt.regions.firmware_secondary.ok_or(ENODEV)?;
    let asc_ios = [asc_primary, asc_secondary];
    let mut asc_ctrls = [asc::CPU_CONTROL::zeroed(); 2];
    for (i, (io, name)) in asc_ios.iter().zip([c"primary", c"secondary"]).enumerate() {
        let ctrl = io.read(asc::CPU_CONTROL);
        let status = io.read(asc::CPU_STATUS);
        dev_info!(
            dev,
            "gravity: {} {} cold ASC control={:#x} status={:#x}\n",
            chip.name,
            name,
            ctrl.into_raw(),
            status.into_raw()
        );
        if ctrl.run() {
            dev_err!(dev, "gravity: {} {} ASC already running\n", chip.name, name);
            return Err(EBUSY);
        }
        asc_ctrls[i] = ctrl;
    }

    // Enable SGX power blocks and initialize SKSM gate to closed (`0`).
    let p0 = sgx_io.try_read(sgx::POWER_ENABLE_0)?;
    sgx_io.try_write_reg(p0.with_enable(true))?;
    let p1 = sgx_io.try_read(sgx::POWER_ENABLE_1)?;
    sgx_io.try_write_reg(p1.with_enable(true))?;
    sgx_io.try_write_reg(sgx::SKSM_GATE::zeroed().with_value(sgx::SKSM_GATE_CLOSED))?;
    dsb_sy();

    let mut session = FirmwareSession::make_empty_session(
        chip,
        true,
        g17s::init_layout::HWDATA_VA,
        layout::FW_VA_BASE + g17s::init_layout::PB_TABLE_OFFSET,
        BootState::ScheduledG17 {
            render_ordinal: 0,
            lifetime_tick_seq: 0,
        },
    )?;

    let mut mem = FirmwareMemory::new(&dt.regions)?;
    let pt = FirmwarePageTables::new_g17g(dev, &mut mem)?;
    {
        let handoff = mem.handoff_base();
        mem.zero_phys(handoff, uat::PAGE_SIZE)?;
        {
            let hdr = mem.phys_struct_mut::<crate::fw::initdata::G17ColdHandoffHeader>(handoff)?;
            hdr.host_magic = HANDOFF_COLD_MAGIC.into();
            hdr.context_value = u32::MAX.into();
            hdr.flag = 0;
        }
        mem.clean_phys(handoff, uat::PAGE_SIZE)?;
        mem.zero_phys(mem.ttbs_base(), uat::MAX_CONTEXTS * uat::TTBAT_ENTRY_SIZE)?;
        mem.clean_phys(mem.ttbs_base(), uat::MAX_CONTEXTS * uat::TTBAT_ENTRY_SIZE)?;
    }
    if is_g17c {
        session.core_mask = populate_g17c_graph(dev, chip, dt, hw_id, &mut mem, &pt)?;
    } else {
        populate_g17s_graph(dev, dt, &mut mem, &pt)?;
    }
    pt.publish_boot_context(&mut mem, 0)?;

    for i in 0..ChannelIndex::WORK_TX_COUNT {
        session.work_tx[i] = OuterTxChannel::new(
            g17s_data::PRIMARY_CHANNELS[i],
            layout::OUTER_TX_ENTRY_SIZE,
        );
    }
    session.control =
        ControlChannel::new(g17s_data::PRIMARY_CHANNELS[ChannelIndex::Control as usize]);
    session.control_secondary = Some(ControlChannel::new(
        g17s_data::SECONDARY_CHANNELS[ChannelIndex::Control as usize],
    ));
    session.rx = RxDrainer::new_dual(
        PeerRxChannels {
            event: g17s_data::PRIMARY_CHANNELS[ChannelIndex::EventRx as usize],
            trace: g17s_data::PRIMARY_CHANNELS[ChannelIndex::TraceRx as usize],
        },
        PeerRxChannels {
            event: g17s_data::SECONDARY_CHANNELS[ChannelIndex::EventRx as usize],
            trace: g17s_data::SECONDARY_CHANNELS[ChannelIndex::TraceRx as usize],
        },
    );

    let specs = [
        (FirmwareRole::Primary, c"primary", 0usize, dt.regions.firmware),
        (FirmwareRole::Secondary, c"secondary", 1usize, fw_sec),
    ];
    for (role, name, mbox_idx, fw_region) in specs {
        let peer_data = Arc::new(
            AscPeerData {
                dev: pdev.into(),
                role,
                name,
                firmware_region: fw_region,
                crashed: AtomicBool::new(false),
                acknowledged: AtomicBool::new(false),
                last_message: AtomicU64::new(0),
                notify_count: AtomicU64::new(0),
                notify_hub: session.notify_hub.clone(),
            },
            GFP_KERNEL,
        )?;
        let rtkit = KBox::pin(
            rtkit::RtKit::<AscRtkitOps>::new(dev, Some(name), mbox_idx, peer_data.clone())?,
            GFP_KERNEL,
        )?;
        session.peers.push(
            AscPeer {
                rtkit,
                data: peer_data,
                started: false,
            },
            GFP_KERNEL,
        )?;
    }
    session.mem = Some(mem);
    session.pt = Some(pt);

    for (i, peer) in session.peers.iter_mut().enumerate() {
        peer.started = true;
        asc_ios[i].write_reg(asc_ctrls[i].with_run(true));
        dsb_sy();
        peer.rtkit.as_mut().boot()?;
        if peer.data.crashed.load(Ordering::Acquire) {
            return Err(EIO);
        }
        dev_info!(
            dev,
            "gravity: {} {} RTKit management boot complete\n",
            chip.name,
            peer.data.name
        );
    }

    {
        let mem = session.mem.as_ref().ok_or(EINVAL)?;
        let pt = session.pt.as_ref().ok_or(EINVAL)?;
        pt.validate_g17g_roots(mem)?;
    }

    dsb_sy();
    let roots = [
        g17s::init_layout::ROOT_PRIMARY_VA,
        g17s::init_layout::ROOT_SECONDARY_VA,
    ];
    for (i, peer) in session.peers.iter_mut().enumerate() {
        peer.rtkit
            .as_mut()
            .start_endpoint(RtkitEndpoint::Firmware as u8)?;
        peer.rtkit
            .as_mut()
            .start_endpoint(RtkitEndpoint::Doorbell as u8)?;
        let msg = encode_publish_initdata(roots[i]);
        dev_info!(
            dev,
            "gravity: {} publishing {} InitRoot {:#018x}\n",
            chip.name,
            peer.data.name,
            roots[i]
        );
        peer.rtkit
            .as_mut()
            .send_message(RtkitEndpoint::Firmware as u8, msg)?;
    }

    let start = Instant::<Monotonic>::now();
    loop {
        if session.has_crashed() {
            return Err(EIO);
        }
        if session
            .peers
            .iter()
            .all(|p| p.data.acknowledged.load(Ordering::Acquire))
        {
            break;
        }
        if start.elapsed().as_millis() >= BOOT_TIMEOUT_MS {
            dev_err!(
                dev,
                "gravity: {} dual-ASC InitDataAck timeout (primary={} secondary={})\n",
                chip.name,
                session.peers[0].data.acknowledged.load(Ordering::Acquire),
                session.peers[1].data.acknowledged.load(Ordering::Acquire),
            );
            return Err(ETIMEDOUT);
        }
        fsleep(Delta::from_millis(5));
    }
    dev_info!(
        dev,
        "gravity: {} both ASCs acknowledged InitData (0x0009)\n",
        chip.name
    );

    session.send_rtkit(0, RtkitEndpoint::Doorbell as u8, encode_start_control())?;
    fsleep(Delta::from_millis(12));
    session.send_rtkit(1, RtkitEndpoint::Doorbell as u8, encode_start_control())?;

    let mut retired = false;
    for _ in 0..50 {
        if session.has_crashed() {
            return Err(EIO);
        }
        let (c0, c1) = {
            let mem = session.mem.as_ref().ok_or(EINVAL)?;
            let pt = session.pt.as_ref().ok_or(EINVAL)?;
            (
                session.control.cursors(mem, pt)?,
                session.control_secondary.ok_or(EINVAL)?.cursors(mem, pt)?,
            )
        };
        if c0.read == 1
            && c0.done == 1
            && c0.producer == 1
            && c1.read == 1
            && c1.done == 1
            && c1.producer == 1
        {
            retired = true;
            break;
        }
        fsleep(Delta::from_millis(10));
    }
    if !retired {
        dev_err!(dev, "gravity: {} opening control timed out\n", chip.name);
        return Err(ETIMEDOUT);
    }

    let _ = hw_id;
    dev_info!(
        dev,
        "gravity: {} dual-ASC macOS 27.3 boot complete\n",
        chip.name
    );
    Ok(session)
}
