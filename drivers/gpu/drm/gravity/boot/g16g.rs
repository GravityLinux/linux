// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Single-ASC Apple9 microsequence cold firmware boot for Base M4 (`T8132` / `G16G`).

use core::sync::atomic::{
    AtomicBool,
    AtomicU64,
    Ordering, //
};

use kernel::{
    device::Bound,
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
        hwdata::{
            encode_bundle_g16g,
            encode_extra0_g16g,
            g16g_effective_max_power_mw, //
        },
        initdata::{
            write_region_c,
            FirmwareRole,
            G16gBootBarrierStatus,
            G16gRuntimePointers,
            G16gStatusAHeader,
            MmioRegionEntry, //
        },
        FwPtr,
        microseq::{
            encode_notifier_list,
            MicroseqBarrierParams,
            MicroseqOuterSlotParams,
            MicroseqQueueParams, //
        },
        proto::{
            encode_enable_processing,
            encode_publish_initdata,
            layout,
            ChannelIndex,
            RtkitEndpoint,
            Stage, //
        },
        put_u64, //
    },
    hw::{
        g16g,
        regs::{
            asc,
            sgx,
            uat, //
        },
        ChipConfig,
        HardwareId,
        MmioKind, //
    },
    mem::{
        dsb_sy,
        tlbi_vmalle1os,
        FirmwareMemory, //
    },
    pgtable::FirmwarePageTables,
    rx::RxDrainer, //
};

/// Bootstrap opening barrier transport objects (kept separate from user queues).
const BOOT_QUEUE: u64 = 0xffff_fc20_c000_4980;
const BOOT_POINTERS: u64 = 0xffff_fc20_0001_50c0;
const BOOT_RING: u64 = 0xffff_fc20_c001_50c0;
const BOOT_JOBS: u64 = 0xffff_fc20_0000_0030;
const BOOT_CONTEXT: u64 = 0xffff_fc20_c050_8080;
const BOOT_BARRIER: u64 = 0xffff_fc20_c052_0080;
const BOOT_STAMP: u64 = 0xffff_fc20_0013_8000;

/// Compute stage firmware statistics page allocated at boot.
const COMPUTE_STATS_VA: u64 = 0xffff_fc20_c500_8000;

/// Cold boot Apple9 microsequence firmware on Base M4 (`T8132` / `G16G`).
pub(super) fn boot_g16g(
    pdev: &platform::Device<Bound>,
    chip: &'static ChipConfig,
    dt: &DeviceTreeConfig,
    hw_id: &HardwareId,
    sgx_io: &SgxIoMem<'_>,
    asc_primary: &AscIoMem<'_>,
) -> Result<KBox<FirmwareSession>> {
    let dev = pdev.as_ref();
    let ctrl = asc_primary.read(asc::CPU_CONTROL);
    if ctrl.run() {
        dev_err!(dev, "gravity: {} ASC already running\n", chip.name);
        return Err(EBUSY);
    }

    let bundle_va = g16g::BUNDLE_ADDRESS;
    let mut session = FirmwareSession::make_empty_session(
        chip,
        false,
        bundle_va,
        layout::FW_VA_BASE + g16g::PB_TABLE_OFFSET,
        BootState::MicroseqG16G,
    )?;
    session.stage_stats_va = [
        bundle_va + 0x2684,
        bundle_va + 0x32c8,
        COMPUTE_STATS_VA,
    ];
    session.core_mask = u64::from(dt.power.core_mask.filter(|&m| m != 0).unwrap_or_else(|| {
        if hw_id.core_masks[0] != 0 {
            hw_id.core_masks[0]
        } else {
            0x3ff
        }
    }));

    let mut mem = FirmwareMemory::new(&dt.regions)?;
    let pt = FirmwarePageTables::new(dev, &mut mem, chip.uat.ias, false)?;

    let p0 = sgx_io.try_read(sgx::POWER_ENABLE_0)?;
    sgx_io.try_write_reg(p0.with_enable(true))?;
    let p1 = sgx_io.try_read(sgx::POWER_ENABLE_1)?;
    sgx_io.try_write_reg(p1.with_enable(true))?;
    sgx_io.try_write_reg(sgx::SKSM_GATE::zeroed().with_value(sgx::SKSM_GATE_BOOT_INIT))?;
    FirmwareSession::write_cold_handoff(&mut mem)?;
    mem.zero_phys(mem.ttbs_base(), uat::MAX_CONTEXTS * uat::TTBAT_ENTRY_SIZE)?;
    mem.clean_phys(mem.ttbs_base(), uat::MAX_CONTEXTS * uat::TTBAT_ENTRY_SIZE)?;
    tlbi_vmalle1os();
    dsb_sy();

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
        rtkit::RtKit::<AscRtkitOps>::new(dev, Some(c"primary"), 0, peer_data.clone())
            .or_else(|_| rtkit::RtKit::<AscRtkitOps>::new(dev, None, 0, peer_data.clone()))?,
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

    let page = uat::PAGE_SIZE;
    let region_a_va = 0xffff_fc20_0010_8000u64;
    let region_c_va = 0xffff_fc20_000f_8000u64;
    let status_a_va = 0xffff_fc20_0003_f180u64;
    let status_b_va = 0xffff_fc20_0003_0000u64;
    let extra_0_va = layout::FW_VA_BASE + g16g::EXTRA0_OFFSET;
    let codec = g16g::CODEC_G16G;

    {
        let s = &mut *session;
        let mem = s.mem.as_mut().ok_or(EINVAL)?;
        let pt = s.pt.as_mut().ok_or(EINVAL)?;
        pt.adopt_boot_tables(mem)?;

        // 1. RootPointers, Bundle (+1 guard page), shared 0xc4000 extent, RegionA/C, 0xc050_0000.
        let alloc_and_map = |mem: &mut FirmwareMemory,
                             va: u64,
                             sz: usize,
                             flags: u64|
         -> Result {
            let mut off = 0usize;
            while off < sz {
                let pa = mem.alloc_dma(dev, page)?;
                pt.map_fw_range(dev, mem, va + off as u64, pa, page, flags, false)?;
                off += page;
            }
            Ok(())
        };

        alloc_and_map(mem, g16g::ROOT_ADDRESS, page, uat::PTE_FW_SHARED_RO)?;
        alloc_and_map(
            mem,
            bundle_va,
            g16g::BUNDLE_SIZE + page,
            uat::PTE_FW_PRIVATE_RW,
        )?;
        alloc_and_map(mem, status_b_va, 0xc4000, uat::PTE_FW_SHARED_RW)?;
        alloc_and_map(mem, region_a_va, page, uat::PTE_FW_SHARED_RO)?;
        alloc_and_map(mem, region_c_va, page, uat::PTE_FW_SHARED_RO)?;
        alloc_and_map(mem, 0xffff_fc20_c050_0000, page, uat::PTE_FW_PRIVATE_RW)?;

        // 2. Map all 19 firmware MMIO register windows with 1-page guard gaps.
        let active_mcc = dt
            .power
            .active_mcc_mask
            .unwrap_or(chip.boot_profile.default_active_mcc_mask)
            .max(1);
        let sw_irq_phys = dt
            .power
            .firmware_sw_interrupt
            .or(chip.boot_profile.firmware_sw_interrupt)
            .unwrap_or(0);
        let mut mmio_entries: KVec<(usize, MmioRegionEntry)> = KVec::new();
        let mut cursor = g16g::REGISTER_VA_BASE;
        for spec in &g16g::MMIO_APERTURES {
            let (phys, total_sz) = match spec.kind {
                MmioKind::SoftwareInterrupt => {
                    if sw_irq_phys < page as u64 {
                        continue;
                    }
                    (sw_irq_phys & !uat::PAGE_OFFSET_MASK, spec.size)
                }
                MmioKind::StridedMcc { stride_shift } => {
                    let first = spec.phys_base + ((active_mcc.trailing_zeros() as u64) << stride_shift);
                    let total = (active_mcc.count_ones() as u64) * spec.elem_stride;
                    (first, total)
                }
                MmioKind::Flat | MmioKind::StridedBanks { .. } => (spec.phys_base, spec.size),
            };
            let page_off = phys & uat::PAGE_OFFSET_MASK;
            let fw_va = cursor + page_off;
            let flags = spec.access.pte_flags();
            match spec.kind {
                MmioKind::StridedMcc { stride_shift } => {
                    let mut bank = 0u64;
                    for bit in 0..32u32 {
                        if active_mcc & (1u32 << bit) != 0 {
                            pt.map_fw_range(
                                dev,
                                mem,
                                fw_va + bank * spec.elem_stride,
                                spec.phys_base + ((bit as u64) << stride_shift),
                                spec.elem_stride as usize,
                                flags,
                                true,
                            )?;
                            bank += 1;
                        }
                    }
                }
                _ => {
                    let aligned_sz = ((page_off + total_sz + page as u64 - 1) & !uat::PAGE_OFFSET_MASK)
                        as usize;
                    pt.map_fw_range(dev, mem, cursor, phys - page_off, aligned_sz, flags, true)?;
                }
            }
            mmio_entries.push(
                (
                    spec.slot,
                    MmioRegionEntry::new(
                        phys,
                        fw_va,
                        total_sz as u32,
                        spec.elem_stride as u32,
                        spec.sgx_relative,
                        spec.access as u32,
                    ),
                ),
                GFP_KERNEL,
            )?;
            let advance = ((page_off + total_sz + page as u64 - 1) & !uat::PAGE_OFFSET_MASK)
                + page as u64;
            cursor += advance;
            if cursor > g16g::REGISTER_VA_LIMIT {
                return Err(ENOSPC);
            }
        }

        // 3. Map SGX cursor pages with shared-NC attributes.
        pt.map_fw_range(
            dev,
            mem,
            0xffff_fc20_0002_0000,
            g16g::SGX_PHYS_BASE + sgx::CHANNEL_PROD_BASE as u64,
            page,
            uat::PTE_FW_SHARED_RO,
            true,
        )?;
        pt.map_fw_range(
            dev,
            mem,
            0xffff_fc20_0002_8000,
            g16g::SGX_PHYS_BASE + sgx::CHANNEL_CONS_BASE as u64,
            page,
            uat::PTE_FW_SHARED_RW,
            true,
        )?;

        // 4. Allocate all 18 firmware-private heaps, 13 shared pages, resume records, and stats.
        for &(va, sz) in &g16g::FIRMWARE_HEAPS {
            alloc_and_map(mem, va, sz, uat::PTE_FW_PRIVATE_RW)?;
        }
        for &va in &g16g::SHARED_PAGES {
            alloc_and_map(mem, va, page, uat::PTE_FW_SHARED_RW)?;
        }
        alloc_and_map(mem, 0xffff_fc20_001b_8000, page, uat::PTE_FW_SHARED_RO)?;
        alloc_and_map(mem, COMPUTE_STATS_VA, page, uat::PTE_FW_PRIVATE_RW)?;
        pt.write_fw_u32(mem, 0xffff_fc20_001b_0000, 1)?;
        let res_entry = crate::fw::initdata::ResumeTableEntry::new(0x0000_0070_0000_1822);
        for rec in 0..96u64 {
            pt.write_fw_bytes(
                mem,
                0xffff_fc20_001b_8000 + rec * (<crate::fw::initdata::ResumeTableEntry as crate::fw::WireStruct>::WIRE_SIZE as u64),
                crate::fw::WireStruct::wire_as_bytes(&res_entry),
            )?;
        }

        // 5. Context 0 low-VA aliases for firmware shared buffers & PB table.
        for &(low_va, sz) in &[
            (0x70_0000_0000u64, 0x8c000usize),
            (0x70_0009_0000, 0xc0000),
            (0x70_0015_8000, 0x94000),
            (0x70_001f_0000, 0x84000),
        ] {
            let mut off = 0usize;
            while off < sz {
                let pa = mem.alloc_dma(dev, page)?;
                pt.map_ctx_range(
                    dev,
                    mem,
                    0,
                    low_va + off as u64,
                    pa,
                    page,
                    uat::PTE_GPU_SHARED_RO_EXEC,
                    false,
                )?;
                off += page;
            }
        }
        for &(low_va, high_va) in &[
            (0x70_0027_8000u64, 0xffff_fc20_0012_8000u64),
            (0x70_0028_0000, 0xffff_fc20_0013_0000),
        ] {
            pt.alias_fw_to_ctx(dev, mem, 0, low_va, high_va, page, uat::PTE_GPU_SHARED_RW)?;
        }

        // 6. Opening control + opening boot barrier transport pages.
        for &(va, sz, flags) in &[
            (0xffff_fc20_c000_0000u64, 0x8000usize, uat::PTE_FW_PRIVATE_RW),
            (0xffff_fc20_0001_0000, 0x8000, uat::PTE_FW_SHARED_RW),
            (0xffff_fc20_c001_0000, 0x8000, uat::PTE_FW_PRIVATE_RW),
            (0xffff_fc20_0000_0000, page, uat::PTE_FW_SHARED_RW),
            (0xffff_fc20_c050_8000, page, uat::PTE_FW_SHARED_RW),
            (0xffff_fc20_c052_0000, page, uat::PTE_FW_PRIVATE_RW),
            (BOOT_STAMP, page, uat::PTE_FW_SHARED_RW),
            (g16g::CONTROL_DATA_VA, page, uat::PTE_FW_PRIVATE_RW),
            (g16g::CONTROL_AUX_VA, page, uat::PTE_FW_SHARED_RW),
            (0xffff_fc21_8100_0000, page, uat::PTE_FW_SHARED_RW),
            (0xffff_fc21_8100_8000, page, uat::PTE_FW_SHARED_RW),
        ] {
            alloc_and_map(mem, va, sz, flags)?;
        }

        // 7. Build and write full bundle, extra_0, RegionC, status flags, and RootPointers.
        // SAFETY: `get_random_u32` has no caller preconditions.
        let entropy = unsafe { kernel::bindings::get_random_u32() };
        let mut bundle = KVVec::new();
        bundle.extend_with(g16g::BUNDLE_SIZE, 0u8, GFP_KERNEL)?;
        encode_bundle_g16g(&mut bundle, chip, dt, hw_id, &mmio_entries, entropy)
            .map_err(|_| EINVAL)?;
        pt.write_fw_bytes(mem, bundle_va, &bundle)?;

        let mut extra0 = [0u8; g16g::EXTRA0_SIZE];
        let (limit, release, max_pw) =
            encode_extra0_g16g(&bundle, &mut extra0).map_err(|_| EINVAL)?;
        pt.write_fw_bytes(mem, extra_0_va, &extra0)?;
        dev_info!(
            dev,
            "gravity: {} extra_0 policy: fast-die limit {}.{:02}C release {}.{:02}C max_power={}mW\n",
            chip.name,
            limit / 100,
            limit % 100,
            release / 100,
            release % 100,
            max_pw,
        );

        let mut region_c = KVVec::new();
        region_c.extend_with(chip.boot_profile.region_c_size, 0u8, GFP_KERNEL)?;
        write_region_c(
            &mut region_c,
            chip.boot_profile,
            Some(g16g_effective_max_power_mw(chip, dt)),
        )
        .map_err(|_| EINVAL)?;
        pt.write_fw_bytes(mem, region_c_va, &region_c)?;

        let en = crate::fw::initdata::StatusControlHeader {
            state: 0u32.into(),
            enable: 1u32.into(),
        };
        pt.write_fw_bytes(mem, status_a_va, crate::fw::WireStruct::wire_as_bytes(&en))?;
        pt.write_fw_bytes(mem, status_b_va, crate::fw::WireStruct::wire_as_bytes(&en))?;
        pt.write_fw_bytes(mem, g16g::ROOT_ADDRESS, &g16g::encode_root_pointers_g16g())?;

        // 8. Seed opening boot barrier queue & opening FList control data.
        let mut qbuf = [0u8; 0xb0];
        let mut pbuf = [0u8; 0x60];
        let mut cbuf = [0u8; 0x40];
        let mut jbuf = [0u8; 0x18];
        let mut bbuf = [0u8; 0x40];
        let _ = (codec.encode_ring_state)(0x500, 2, &mut pbuf).map_err(|_| EINVAL)?;
        let _ = encode_notifier_list(BOOT_JOBS, &mut jbuf).map_err(|_| EINVAL)?;
        let _ = (codec.encode_context)(&mut cbuf).map_err(|_| EINVAL)?;
        let _ = (codec.encode_queue_info)(
            &MicroseqQueueParams {
                pointers_va: BOOT_POINTERS,
                ring_va: BOOT_RING,
                jobs_va: BOOT_JOBS,
                private_va: BOOT_QUEUE + 0xb0,
                context_va: BOOT_CONTEXT,
                uuid: 1,
                priority: 0,
                is_compute: false,
            },
            &mut qbuf,
        )
        .map_err(|_| EINVAL)?;
        let _ = (codec.encode_barrier)(
            &MicroseqBarrierParams {
                wait_stamp_va: BOOT_STAMP,
                wait_value: 0,
                wait_event_slot: 0,
                stamp_self: 1,
                uuid: 1,
                external: false,
                wait_fw_ts: false,
                internal_barrier_type: 0,
            },
            &mut bbuf,
        )
        .map_err(|_| EINVAL)?;
        pt.write_fw_bytes(mem, BOOT_POINTERS, &pbuf)?;
        pt.write_fw_bytes(mem, BOOT_JOBS, &jbuf)?;
        pt.write_fw_bytes(mem, BOOT_CONTEXT, &cbuf)?;
        pt.write_fw_bytes(mem, BOOT_QUEUE, &qbuf)?;
        pt.write_fw_bytes(mem, BOOT_BARRIER, &bbuf)?;
        pt.write_fw_u64(mem, BOOT_RING, BOOT_BARRIER)?;
        pt.write_fw_u64(mem, BOOT_RING + 8, BOOT_BARRIER)?;
        pt.write_fw_bytes(mem, g16g::CONTROL_DATA_VA, &g16g::encode_opening_flist())?;

        // Context 1 opening FList operand pool (20 guarded 2 MiB buffers + directory).
        let dir_size = 0x40_0000usize;
        for p in 0..(dir_size / page) {
            let pa = mem.alloc_dma(dev, page)?;
            pt.map_ctx_range(
                dev,
                mem,
                1,
                0x70_0000_0000 + (p * page) as u64,
                pa,
                page,
                uat::PTE_GPU_SHARED_RW,
                false,
            )?;
        }
        for p in 0..(0x1_0000 / page) {
            let pa = mem.alloc_dma(dev, page)?;
            pt.map_ctx_range(
                dev,
                mem,
                1,
                g16g::OPERAND_TABLE_VA + (p * page) as u64,
                pa,
                page,
                uat::PTE_GPU_SHARED_RW,
                false,
            )?;
        }
        for buf_idx in 0..20usize {
            let base_va = g16g::opening_operand_page(buf_idx * 512);
            for p in 0..(0x20_0000 / page) {
                let pa = mem.alloc_dma(dev, page)?;
                pt.map_ctx_range(
                    dev,
                    mem,
                    1,
                    base_va + (p * page) as u64,
                    pa,
                    page,
                    uat::PTE_GPU_SHARED_RW,
                    false,
                )?;
            }
        }
        let mut dir_page = [0u8; 256];
        for first in (0..20 * 512).step_by(32) {
            for i in 0..32 {
                put_u64(&mut dir_page, i * 8, g16g::opening_operand_page(first + i));
            }
            pt.write_ctx_bytes(mem, 1, 0x70_0000_0000 + (first * 8) as u64, &dir_page)?;
        }

        pt.publish_boot_context_fw_high(mem, 0)?;
        pt.publish_boot_context(mem, 1)?;
    }

    // Bind exact WORK_STATES SGX MMIO cursors for channels 0..12, control ch12, and RX ch13/14,
    // and initialize SGX cursor SRAM before publishing InitRoot.
    for i in 0..ChannelIndex::WORK_TX_COUNT {
        let desc = g16g::channel_desc(bundle_va, i);
        let (cons_rel, prod_rel) = g16g::WORK_STATES[i];
        let cons = sgx::CHANNEL_CONS_BASE + cons_rel;
        let prod = sgx::CHANNEL_PROD_BASE + prod_rel;
        sgx_io.try_write32(0, cons)?;
        sgx_io.try_write32(0, cons + 8)?;
        sgx_io.try_write32(0, prod)?;
        session.work_tx[i] = OuterTxChannel::with_backing(
            desc,
            CursorBacking::ThreePtrSgxMmio {
                offsets: [cons, cons + 8, prod],
            },
            layout::OUTER_TX_ENTRY_SIZE,
        );
    }
    sgx_io.try_write32(0, sgx::CHANNEL_CONS_BASE + 0xc0)?;
    sgx_io.try_write32(0, sgx::CHANNEL_CONS_BASE + 0xc8)?;
    sgx_io.try_write32(1, sgx::CHANNEL_PROD_BASE + 0x60)?;
    dsb_sy();
    session.control = ControlChannel::with_backing(
        g16g::channel_desc(bundle_va, 12),
        CursorBacking::ThreePtrSgxMmio {
            offsets: [
                sgx::CHANNEL_CONS_BASE + 0xc0,
                sgx::CHANNEL_CONS_BASE + 0xc8,
                sgx::CHANNEL_PROD_BASE + 0x60,
            ],
        },
    );
    session.rx = RxDrainer::new_single(
        g16g::channel_desc(bundle_va, 13),
        g16g::channel_desc(bundle_va, 14),
        &[],
    );

    // 9. Publish InitRoot and await G16G firmware ready signal (`G16gStatusAHeader::ready == 1`).
    session.send_rtkit(
        0,
        RtkitEndpoint::Firmware as u8,
        encode_publish_initdata(g16g::ROOT_ADDRESS),
    )?;
    let start = Instant::<Monotonic>::now();
    loop {
        if session.has_crashed() {
            return Err(EIO);
        }
        if session.fw_ref::<G16gStatusAHeader>(status_a_va)?.ready.get() == 1 {
            break;
        }
        if start.elapsed().as_millis() >= BOOT_TIMEOUT_MS {
            dev_err!(dev, "gravity: {} InitDataAck timeout\n", chip.name);
            return Err(ETIMEDOUT);
        }
        fsleep(Delta::from_millis(5));
    }

    // 10. Publish opening control messages (0x16 + 0x20) and enable processing.
    session.write_fw_bytes(bundle_va + 0x1df40, &g16g::encode_opening_control())?;
    let before = (
        sgx_io.try_read32(sgx::CHANNEL_CONS_BASE + 0xc0)?,
        sgx_io.try_read32(sgx::CHANNEL_CONS_BASE + 0xc8)?,
        sgx_io.try_read32(sgx::CHANNEL_PROD_BASE + 0x60)?,
    );
    if before != (1, 1, 1) {
        dev_err!(
            dev,
            "gravity: {} unexpected opening control cursors {:?}\n",
            chip.name,
            before
        );
        return Err(EIO);
    }
    sgx_io.try_write32(3, sgx::CHANNEL_PROD_BASE + 0x60)?;
    let rtp: &mut G16gRuntimePointers = session.fw_mut(0xffff_fc20_0003_4f88)?;
    rtp.ring_a = FwPtr::from_va(0xffff_fc21_8100_0000);
    rtp.ring_b = FwPtr::from_va(0xffff_fc21_8100_8000);
    rtp.enable = 1u32.into();
    tlbi_vmalle1os();
    dsb_sy();
    fsleep(Delta::from_millis(100));
    session.send_rtkit(0, RtkitEndpoint::Doorbell as u8, encode_enable_processing())?;

    let ctrl_start = Instant::<Monotonic>::now();
    loop {
        if session.has_crashed() {
            return Err(EIO);
        }
        let c = (
            sgx_io.try_read32(sgx::CHANNEL_CONS_BASE + 0xc0)?,
            sgx_io.try_read32(sgx::CHANNEL_CONS_BASE + 0xc8)?,
            sgx_io.try_read32(sgx::CHANNEL_PROD_BASE + 0x60)?,
        );
        if c == (3, 3, 3) && session.read_fw_u32(0xffff_fc20_0003_f19c)? == 1 {
            break;
        }
        if ctrl_start.elapsed().as_millis() >= BOOT_TIMEOUT_MS {
            dev_err!(dev, "gravity: {} opening control timeout {:?}\n", chip.name, c);
            return Err(ETIMEDOUT);
        }
        fsleep(Delta::from_millis(1));
    }

    // 11. Submit and retire opening boot barrier on pair-0 fragment channel.
    let bst: &mut G16gBootBarrierStatus = session.fw_mut(0xffff_fc20_0003_f190)?;
    bst.slot_a = 0u32.into();
    bst.slot_b = 0u32.into();
    let mut slot_bytes = [0u8; 0x18];
    let _ = (codec.encode_outer_slot)(
        &MicroseqOuterSlotParams {
            stage: Stage::Fragment,
            queue_va: BOOT_QUEUE,
            head: 2,
            event_slot: 1,
            is_first: true,
            tag: 1,
        },
        &mut slot_bytes,
    )
    .map_err(|_| EINVAL)?;
    session.write_fw_bytes(bundle_va + 0x16240, &slot_bytes)?;
    sgx_io.try_write32(1, sgx::CHANNEL_PROD_BASE + 0x20)?;
    dsb_sy();

    let bar_start = Instant::<Monotonic>::now();
    loop {
        if session.has_crashed() {
            return Err(EIO);
        }
        let cursor = session.read_fw_u32(g16g::CONTROL_DATA_VA + 0x48)?;
        let aux = session.read_fw_u32(g16g::CONTROL_AUX_VA)?;
        if cursor == 20 * 8 && (aux == 0 || aux == 1) {
            break;
        }
        if bar_start.elapsed().as_millis() >= BOOT_TIMEOUT_MS {
            dev_err!(
                dev,
                "gravity: {} opening FList commit stalled cursor={:#x} aux={:#x}\n",
                chip.name,
                cursor,
                aux,
            );
            return Err(ETIMEDOUT);
        }
        fsleep(Delta::from_millis(1));
    }
    session.send_rtkit(0, RtkitEndpoint::Doorbell as u8, 0x0083_0000_0000_0001)?;

    let opening_receipt = crate::fw::control::ExpectedOperandReceipt {
        asid: 1,
        bank_id: 0,
        support_va: g16g::CONTROL_DATA_VA,
        table_va: g16g::OPERAND_TABLE_VA,
        previous_end_va: g16g::OPERAND_TABLE_VA,
        added_bytes: 20 * 8,
    };
    let mut opening_receipt_matched = false;
    let ret_start = Instant::<Monotonic>::now();
    loop {
        if session.has_crashed() {
            return Err(EIO);
        }
        {
            let s = &mut *session;
            let mem = s.mem.as_mut().ok_or(ENODEV)?;
            let pt = s.pt.as_ref().ok_or(ENODEV)?;
            let expected = if !opening_receipt_matched {
                Some((&opening_receipt, &mut opening_receipt_matched))
            } else {
                None
            };
            let _ = s.rx.drain(mem, pt, expected, None)?;
        }
        if opening_receipt_matched
            && sgx_io.try_read32(sgx::CHANNEL_CONS_BASE + 0x40)? == 1
            && sgx_io.try_read32(sgx::CHANNEL_CONS_BASE + 0x48)? == 1
            && session.read_fw_u32(BOOT_POINTERS + 0x30)? == 2
        {
            break;
        }
        if ret_start.elapsed().as_millis() >= BOOT_TIMEOUT_MS {
            dev_err!(dev, "gravity: {} opening barrier timeout\n", chip.name);
            return Err(ETIMEDOUT);
        }
        fsleep(Delta::from_millis(1));
    }

    dev_info!(dev, "gravity: {} microsequence firmware live\n", chip.name);
    Ok(session)
}
