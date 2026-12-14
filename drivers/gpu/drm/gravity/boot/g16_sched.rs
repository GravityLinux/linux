// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Single-ASC cold firmware boot and lifecycle hooks for M4 Pro (`G16S`) and
//! M4 Max (`G16C`).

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
    sync::Arc, //
};

use crate::{
    boot::{
        AscPeer,
        AscPeerData,
        AscRtkitOps,
        BootState,
        FirmwareSession, //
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
        control::EngineMaintenanceMsg,
        hwdata::{
            encode_hwdata_g16,
            encode_power_controller_g16,
            G16_POWER_OFFSET, //
        },
        initdata::{
            write_primary_status,
            write_region_c,
            ChannelEntry,
            FirmwareRole,
            HardwareRegionEntry,
            InitRoot,
            MainConfigG16C,
            StatusBMaintPointersG16,
            StatusBTopologyG16, //
        },
        FwPtr,
        proto::{
            encode_enable_processing,
            encode_publish_initdata,
            layout,
            ChannelIndex,
            RtkitEndpoint,
            Stage, //
        },
    },
    hw::{
        g16c,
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
    rx::RxDrainer, //
};

#[derive(Copy, Clone)]
struct RamObjectSpec {
    offset: u64,
    size: usize,
    pte_flags: u64,
}

pub(super) const BUNDLE_OFFSET: u64 = 0xc04d_8000;
pub(super) const POLICY_TABLE_OFFSET: u64 = 0x0155_0000;
pub(super) const PB_TABLE_OFFSET: u64 = 0x0154_8000;
const MAIN_OFFSET: usize = 0x1_e100;
const OBJ_STATUS: usize = 2;
const OBJ_REGION_C: usize = 3;
const OBJ_ROOT: usize = 4;
const OBJ_RESUME_FLAG: usize = 14;
const OBJ_RESUME_TABLE: usize = 15;
const OBJ_POLICY: usize = 19;
const OBJ_BUNDLE: usize = 25;

const G16_OBJECTS: [RamObjectSpec; 36] = [
    RamObjectSpec {
        offset: 0x0002_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x0002_8000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x0003_0000,
        size: 0xc_4000,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x000f_8000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RO,
    },
    RamObjectSpec {
        offset: 0x0010_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RO,
    },
    RamObjectSpec {
        offset: 0x0010_c000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RO,
    },
    RamObjectSpec {
        offset: 0x0011_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x0011_8000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x0012_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x0012_8000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x0013_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x0014_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x0014_8000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x0015_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x001b_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x001b_8000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RO,
    },
    RamObjectSpec {
        offset: 0x001c_0000,
        size: 0x1_0000,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x0154_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: PB_TABLE_OFFSET,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: POLICY_TABLE_OFFSET,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0xc001_8000,
        size: 0x9_4000,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: 0xc00b_0000,
        size: 0x2a_4000,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: 0xc035_8000,
        size: 0x12_c000,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: 0xc048_8000,
        size: 0x3_4000,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: 0xc04c_0000,
        size: 0x1_0000,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: BUNDLE_OFFSET,
        size: 0x2_4000,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: 0xc050_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: 0xc051_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: 0xc052_4000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0xc052_8000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: 0xc053_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: 0xc05e_8000,
        size: 0x8000,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: 0xc400_0000,
        size: 0x2_0000,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: 0xc402_8000,
        size: 0x2_0000,
        pte_flags: uat::PTE_FW_PRIVATE_RW,
    },
    RamObjectSpec {
        offset: 0x1_8100_0000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
    RamObjectSpec {
        offset: 0x1_8100_8000,
        size: uat::PAGE_SIZE,
        pte_flags: uat::PTE_FW_SHARED_RW,
    },
];

/// Context-0 low-VA aliases required by `G16S`/`G16C` firmware startup.
const G16_CTX0_ALIASES: &[(u64, u64, usize, u64)] = &[
    (
        0x70_0000_0000,
        0xc001_8000,
        0x9_4000,
        uat::PTE_GPU_SHARED_RO_EXEC,
    ),
    (
        0x70_0009_8000,
        0xc00b_0000,
        0x20_4000,
        uat::PTE_GPU_SHARED_RO_EXEC,
    ),
    (
        0x70_002a_0000,
        0xc02b_8000,
        0x9_8000,
        uat::PTE_GPU_SHARED_RO_EXEC,
    ),
    (
        0x70_0034_0000,
        0xc035_8000,
        0xf_4000,
        uat::PTE_GPU_SHARED_RO_EXEC,
    ),
    (
        0x70_0183_8000,
        PB_TABLE_OFFSET,
        uat::PAGE_SIZE,
        uat::PTE_GPU_SHARED_RW,
    ),
    (
        0x70_0184_0000,
        POLICY_TABLE_OFFSET,
        uat::PAGE_SIZE,
        uat::PTE_GPU_SHARED_RW,
    ),
    (
        0x70_0184_8000,
        0xc400_0000,
        0x2_0000,
        uat::PTE_GPU_SHARED_RW,
    ),
    (
        0x70_0187_0000,
        0xc402_8000,
        0x2_0000,
        uat::PTE_GPU_SHARED_RW,
    ),
];

/// One-time `G16S`/`G16C` cold render-status activation before the first 3D render.
pub(super) fn activate_render_status(fw: &mut FirmwareSession) -> Result {
    let already = matches!(
        fw.state,
        BootState::ScheduledG16 {
            render_activated: true,
            ..
        }
    );
    if already {
        return Ok(());
    }
    let status_b = layout::FW_VA_BASE + 0x3_eac0;
    let status_a = layout::FW_VA_BASE + 0x3_f19c;
    fw.write_fw_u32(status_b, 4)?;
    fw.write_fw_u32(status_a, 1)?;
    dsb_sy();
    if fw.read_fw_u32(status_b)? != 4 || fw.read_fw_u32(status_a)? != 1 {
        return Err(EIO);
    }
    if let BootState::ScheduledG16 {
        ref mut render_activated,
        ..
    } = fw.state
    {
        *render_activated = true;
    }
    Ok(())
}

/// Emit the 6-message `EngineMaintenance` (`0x1b`) synchronization sequence
/// required before the first mid-render TVB growth on `G16S`/`G16C`.
pub(super) fn send_maintenance_6(fw: &mut FirmwareSession) -> Result {
    for stage in [Stage::Tiling, Stage::Fragment, Stage::Compute] {
        for phase in 1..=2u32 {
            let msg = EngineMaintenanceMsg::new(stage, phase).map_err(|_| EINVAL)?;
            fw.send_control_sync(msg.as_bytes(), true)?;
        }
    }
    Ok(())
}

/// Single-ASC cold boot for M4 Pro (`G16S`) and M4 Max (`G16C`).
pub(super) fn boot_g16_sched(
    pdev: &platform::Device<Bound>,
    chip: &'static ChipConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    sgx_io: &SgxIoMem<'_>,
    asc_primary: &AscIoMem<'_>,
) -> Result<KBox<FirmwareSession>> {
    let dev = pdev.as_ref();

    let ctrl = asc_primary.read(asc::CPU_CONTROL);
    let status = asc_primary.read(asc::CPU_STATUS);
    dev_info!(
        dev,
        "gravity: {} cold ASC control={:#x} status={:#x}\n",
        chip.name,
        ctrl.into_raw(),
        status.into_raw()
    );
    if ctrl.run() {
        dev_err!(
            dev,
            "gravity: primary ASC is already running; cold boot required\n"
        );
        return Err(EBUSY);
    }

    let mut session = FirmwareSession::make_empty_session(
        chip,
        false,
        layout::FW_VA_BASE + BUNDLE_OFFSET,
        layout::FW_VA_BASE + PB_TABLE_OFFSET,
        BootState::ScheduledG16 {
            policy_directory: None,
            render_activated: false,
            render_ordinal: 0,
        },
    )?;
    let mut mem = FirmwareMemory::new(&dt.regions)?;
    let pt = FirmwarePageTables::new(dev, &mut mem, chip.uat.ias, false)?;

    // Enable SGX power blocks and open boot-init SKSM gate
    let p0 = sgx_io.try_read(sgx::POWER_ENABLE_0)?;
    sgx_io.try_write_reg(p0.with_enable(true))?;
    let p1 = sgx_io.try_read(sgx::POWER_ENABLE_1)?;
    sgx_io.try_write_reg(p1.with_enable(true))?;
    sgx_io.try_write_reg(sgx::SKSM_GATE::zeroed().with_value(sgx::SKSM_GATE_BOOT_INIT))?;

    FirmwareSession::write_cold_handoff(&mut mem)?;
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
            started: false,
        },
        GFP_KERNEL,
    )?;

    // Release primary ASC CPU and close SKSM gate cleanly
    session.peers[0].started = true;
    asc_primary.write_reg(ctrl.with_run(true));
    sgx_io.try_write_reg(sgx::SKSM_GATE::zeroed().with_value(sgx::SKSM_GATE_CLOSED))?;
    dsb_sy();

    {
        let peer = &mut session.peers[0];
        peer.rtkit.as_mut().boot().inspect_err(|e| {
            dev_err!(dev, "gravity: primary RTKit boot failed: {:?}\n", e);
        })?;
        if peer.data.crashed.load(Ordering::Acquire) {
            return Err(EIO);
        }
        for ep in [RtkitEndpoint::Firmware as u8, RtkitEndpoint::Doorbell as u8] {
            if !peer.rtkit.as_mut().has_endpoint(ep) {
                dev_err!(dev, "gravity: missing RTKit endpoint {:#x}\n", ep);
                return Err(ENODEV);
            }
            peer.rtkit.as_mut().start_endpoint(ep)?;
        }
    }
    dev_info!(
        dev,
        "gravity: {} RTKit management boot complete\n",
        chip.name
    );

    let channels = {
        let s = &mut *session;
        let mem = s.mem.as_mut().ok_or(EINVAL)?;
        let pt = s.pt.as_mut().ok_or(EINVAL)?;
        pt.adopt_boot_tables(mem)?;
        populate_g16_graph(dev, chip, dt, hw_id, mem, pt)?
    };
    for i in 0..ChannelIndex::WORK_TX_COUNT {
        session.work_tx[i] = OuterTxChannel::new(channels[i], layout::OUTER_TX_ENTRY_SIZE);
    }
    session.control = ControlChannel::new(channels[ChannelIndex::Control as usize]);
    session.rx = RxDrainer::new_single(
        channels[ChannelIndex::EventRx as usize],
        channels[ChannelIndex::TraceRx as usize],
        g16c::AUX_CREDIT_OFFSETS,
    );

    {
        let s = &mut *session;
        let mem = s.mem.as_mut().ok_or(EINVAL)?;
        let pt = s.pt.as_ref().ok_or(EINVAL)?;
        pt.write_fw_u32(mem, s.control.desc().states[2], 1)?;
        pt.publish_boot_context(mem, 0)?;
        s.rx.drain(mem, pt, None, None)?;
    }

    let root_va = layout::FW_VA_BASE + G16_OBJECTS[OBJ_ROOT].offset;
    let status_a_va = layout::FW_VA_BASE + 0x3_f180;
    let status_b_va = layout::FW_VA_BASE + 0x3_0000;
    dev_info!(
        dev,
        "gravity: {} publishing InitRoot {:#018x}\n",
        chip.name,
        root_va
    );
    session.send_rtkit(
        0,
        RtkitEndpoint::Firmware as u8,
        encode_publish_initdata(root_va),
    )?;
    session.wait_condition(|mem, pt| Ok(pt.read_fw_u32(mem, status_a_va + 0x14)? == 1))?;
    dev_info!(
        dev,
        "gravity: {} InitData accepted by firmware\n",
        chip.name
    );

    {
        let clusters = u64::from(chip.boot_profile.clusters);
        let cores_per_cl = u64::from(hw_id.cores_per_cluster.max(1));
        let full_mask = (1u64 << cores_per_cl) - 1;
        let mut packed_mask = 0u64;
        let mut total_cores = 0u64;
        for c in 0..(clusters as usize) {
            let hw_m = u64::from(hw_id.core_masks.get(c).copied().unwrap_or(0));
            let cl_mask = if hw_m != 0 && (hw_m & !full_mask) == 0 {
                hw_m
            } else {
                full_mask
            };
            packed_mask |= cl_mask << (c * 16);
            total_cores += u64::from(cl_mask.count_ones());
        }
        let topology = (clusters << 32) | (cores_per_cl << 40) | (total_cores << 48);
        let topo: &mut StatusBTopologyG16 = session.fw_mut(status_b_va + 0x4018)?;
        topo.topology = topology.into();
        topo.packed_mask = packed_mask.into();
        topo.mode = 5u64.into();

        let maint: &mut StatusBMaintPointersG16 = session.fw_mut(status_b_va + 0x48e0)?;
        maint.maint_a = FwPtr::from_va(layout::FW_VA_BASE + 0x15_0000);
        maint.maint_b = FwPtr::from_va(layout::FW_VA_BASE + 0x15_0040);
    }

    session.send_rtkit(0, RtkitEndpoint::Doorbell as u8, encode_enable_processing())?;
    let ctrl_ch = session.control;
    session.wait_condition(|mem, pt| ctrl_ch.is_retired(mem, pt, 1))?;

    let maint_target = {
        let s = &mut *session;
        let mem = s.mem.as_mut().ok_or(EINVAL)?;
        let pt = s.pt.as_ref().ok_or(EINVAL)?;
        ctrl_ch.publish_opening_maintenance(mem, pt)?
    };
    session.send_rtkit(0, RtkitEndpoint::Doorbell as u8, encode_enable_processing())?;
    session.wait_condition(|mem, pt| ctrl_ch.is_retired(mem, pt, maint_target))?;

    let rx_stats = session.drain_rx()?;
    dev_info!(
        dev,
        "gravity: {} firmware live (opening controls retired 0->{}, rx progress={} trace_credits={} aux_credits={})\n",
        chip.name,
        maint_target,
        rx_stats.progress_reports,
        rx_stats.trace_credits,
        rx_stats.aux_credits,
    );
    Ok(session)
}

fn populate_g16_graph(
    dev: &Device<Bound>,
    chip: &ChipConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    mem: &mut FirmwareMemory,
    pt: &FirmwarePageTables,
) -> Result<[ChannelDesc; ChannelIndex::COUNT]> {
    let base = layout::FW_VA_BASE;

    let sw_irq = dt
        .power
        .firmware_sw_interrupt
        .or(chip.boot_profile.firmware_sw_interrupt)
        .ok_or(EINVAL)?;
    let mcc_mask = dt
        .power
        .active_mcc_mask
        .unwrap_or(chip.boot_profile.default_active_mcc_mask);
    if mcc_mask == 0 {
        return Err(EINVAL);
    }
    let mut mmio_plan = KBox::<g16c::ResolvedMmioPlan>::new_uninit(GFP_KERNEL)?;
    // SAFETY: `ResolvedMmioPlan` consists solely of POD integer/byte-array fields.
    let mut mmio_plan = unsafe {
        core::ptr::write_bytes(mmio_plan.as_mut_ptr(), 0, 1);
        mmio_plan.assume_init()
    };
    mmio_plan
        .populate_into(sw_irq, mcc_mask)
        .map_err(|_| EINVAL)?;

    let mut obj_phys = [0u64; G16_OBJECTS.len()];
    for (i, obj) in G16_OBJECTS.iter().enumerate() {
        let pa = mem.alloc_dma(dev, obj.size)?;
        pt.map_fw_range(
            dev,
            mem,
            base + obj.offset,
            pa,
            obj.size,
            obj.pte_flags,
            false,
        )?;
        obj_phys[i] = pa;
    }

    for m in mmio_plan.mappings() {
        pt.map_fw_range(dev, mem, m.fw_va, m.phys_addr, m.size, m.pte_flags, false)?;
    }

    let bundle_va = base + BUNDLE_OFFSET;
    let mut main = MainConfigG16C::default();
    main.hwdata = bundle_va.to_le_bytes();
    let rep = (bundle_va + 0xc040).to_le_bytes();
    main.repeated_0 = rep;
    main.repeated_1 = rep;

    let tx_ring_offs: [u64; 13] = [
        0x1_0240, 0x1_6240, 0x1_c240, 0x0_ea40, 0x1_4a40, 0x1_aa40, 0x0_d240, 0x1_3240, 0x1_9240,
        0x0_ba40, 0x1_1a40, 0x1_7a40, 0x1_df00,
    ];
    for (i, &ring_off) in tx_ring_offs.iter().enumerate() {
        let row = if i == 12 {
            0x300u64
        } else {
            ((i % 3) as u64) * 0x100 + ((3 - i / 3) as u64) * 0x40
        };
        let st = base + 0x2_0000 + row;
        main.channels[i] =
            ChannelEntry::new([st, st + 0x10, st + 0x20], bundle_va + ring_off + 0x6c0);
    }
    main.channels[ChannelIndex::EventRx as usize] = ChannelEntry::new(
        [base + 0x3_f1c0, base + 0x3_f440, base + 0x3_f200],
        base + 0x4_3c40,
    );
    main.channels[ChannelIndex::TraceRx as usize] = ChannelEntry::new(
        [base + 0x3_f3c0, base + 0xe_5c40, base + 0x3_f400],
        base + 0xe_ec40,
    );
    main.channels[ChannelIndex::FaultStats as usize].states[0] = (base + 0x6_c440).to_le_bytes();

    let aux_offs: [u64; 6] = [0, 0x2740, 0x3380, 0x4400, 0xb7c0, 0xb840];
    for (slot, &off) in main.auxiliary.iter_mut().zip(&aux_offs) {
        *slot = if off == 0 {
            [0; 8]
        } else {
            (bundle_va + off).to_le_bytes()
        };
    }
    main.regions = [
        base + 0xc051_8000,
        0x70_0183_8000,
        base + PB_TABLE_OFFSET,
        0x70_0184_0000,
        base + POLICY_TABLE_OFFSET,
        0,
    ]
    .map(u64::to_le_bytes);
    main.unaligned_ptr = (bundle_va + G16_POWER_OFFSET as u64).to_le_bytes();

    let mut bundle = KVVec::new();
    bundle.extend_with(G16_OBJECTS[OBJ_BUNDLE].size, 0, GFP_KERNEL)?;
    let regions = [
        HardwareRegionEntry {
            lead: 0x100u32.to_le_bytes(),
            low_offset: 0x184_8000u32.to_le_bytes(),
            high_va: (base + 0xc400_0000).to_le_bytes(),
            count: 0x800u32.to_le_bytes(),
            stride: 0x40u32.to_le_bytes(),
            trail: 0u32.to_le_bytes(),
            ..HardwareRegionEntry::default()
        },
        HardwareRegionEntry {
            lead: 0u32.to_le_bytes(),
            low_offset: 0x187_0000u32.to_le_bytes(),
            high_va: (base + 0xc402_8000).to_le_bytes(),
            count: 0x800u32.to_le_bytes(),
            stride: 0x40u32.to_le_bytes(),
            trail: 2u32.to_le_bytes(),
            ..HardwareRegionEntry::default()
        },
    ];
    encode_hwdata_g16(
        &mut bundle,
        chip,
        dt,
        hw_id,
        &mmio_plan.entries,
        g16c::HW_STATUS_ALIAS_VA,
        base + 0x0154_0000,
        base + 0x1_8140_0000,
        &regions,
    )
    .map_err(|_| EINVAL)?;
    encode_power_controller_g16(
        &mut bundle[G16_POWER_OFFSET..],
        chip,
        dt,
        base + 0xf_34c0,
        base + 0xc050_0000,
    )
    .map_err(|_| EINVAL)?;
    <crate::fw::hwdata::PowerControllerG16 as crate::fw::WireStruct>::wire_from_bytes_mut(
        &mut bundle[G16_POWER_OFFSET..],
    )
    .map_err(|_| EINVAL)?
    .magic_or_entropy = 0x4752_4156u32.into();
    bundle[MAIN_OFFSET..MAIN_OFFSET + MainConfigG16C::SIZE].copy_from_slice(main.as_bytes());
    mem.write_phys_bytes(obj_phys[OBJ_BUNDLE], &bundle)?;

    let mut root = InitRoot::default();
    root.region_a = (base + 0x10_c000).to_le_bytes();
    root.main_config = (bundle_va + MAIN_OFFSET as u64).to_le_bytes();
    root.region_c = (base + 0x0f_8000).to_le_bytes();
    root.status_a = (base + 0x03_f180).to_le_bytes();
    root.status_b = (base + 0x03_0000).to_le_bytes();
    root.extra_0 = (base + 0x03_e440).to_le_bytes();
    root.extra_1 = (base + 0x0f_3440).to_le_bytes();
    mem.write_phys_bytes(obj_phys[OBJ_ROOT], root.as_bytes(true))?;

    let mut region_c = KVVec::new();
    region_c.extend_with(chip.boot_profile.region_c_size, 0, GFP_KERNEL)?;
    write_region_c(&mut region_c, chip.boot_profile, dt.power.max_power_mw).map_err(|_| EINVAL)?;
    mem.write_phys_bytes(obj_phys[OBJ_REGION_C], &region_c)?;

    let mut status = KVVec::new();
    status.extend_with(chip.boot_profile.primary_status_size, 0, GFP_KERNEL)?;
    write_primary_status(
        &mut status,
        chip.boot_profile,
        base + 0x15_0000,
        base + 0x15_0040,
        dt.power.max_power_mw,
        dt.power.fast_die0_release_temp,
    )
    .map_err(|_| EINVAL)?;
    mem.write_phys_bytes(obj_phys[OBJ_STATUS], &status)?;
    mem.phys_struct_mut::<crate::fw::initdata::StatusControlHeader>(
        obj_phys[OBJ_STATUS] + 0xf180,
    )?
    .enable = 1u32.into();

    mem.write_phys_u32(obj_phys[OBJ_RESUME_FLAG], 1)?;
    {
        use crate::fw::{initdata::ResumeTableEntry, WireStruct};
        let entry = ResumeTableEntry::new(0x70_0000_1822);
        let mut resume = KVVec::new();
        resume.extend_with(uat::PAGE_SIZE, 0, GFP_KERNEL)?;
        for i in 0..96 {
            let off = i * ResumeTableEntry::WIRE_SIZE;
            resume[off..off + ResumeTableEntry::WIRE_SIZE].copy_from_slice(entry.wire_as_bytes());
        }
        mem.write_phys_bytes(obj_phys[OBJ_RESUME_TABLE], &resume)?;
    }

    *mem.phys_struct_mut::<crate::fw::render::OperandBankEntry>(obj_phys[OBJ_POLICY])? =
        crate::fw::render::OperandBankEntry::new(
            0x4000_0000_0000_0000,
            0x70_0000_0000,
            20 * 2048,
        );

    for &(low_va, high_off, size, flags) in G16_CTX0_ALIASES {
        pt.alias_fw_to_ctx(dev, mem, 0, low_va, base + high_off, size, flags)?;
    }

    let mut channels = [ChannelDesc::default(); ChannelIndex::COUNT];
    for (dst, src) in channels.iter_mut().zip(main.channels.iter()) {
        *dst = ChannelDesc::from_wire(src);
    }
    Ok(channels)
}
