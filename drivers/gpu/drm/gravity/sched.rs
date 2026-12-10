// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! UAPI command-buffer parser and asynchronous `drm_gpu_scheduler` submission
//! engine (`DRM_IOCTL_ASAHI_SUBMIT`) dispatching cleanly across both Scheduled
//! (`G16S`/`G16C`/`G17P`/`G17G`) and Microsequence (`G13`/`G14`/`G16G`)
//! backends with IRQ-driven completion and `dma_fence` signaling.

use core::marker::PhantomPinned;
use core::sync::atomic::{
    AtomicBool,
    AtomicU64,
    AtomicUsize,
    Ordering, //
};

use kernel::{
    bindings,
    device::{
        Bound,
        Device, //
    },
    dma_buf::Fence,
    drm::{
        self,
        JobQueueOps,
        JobRunnable, //
    },
    io::Io,
    platform,
    prelude::*,
    sync::{
        aref::ARef,
        new_mutex,
        new_spinlock,
        Arc,
        Mutex,
        SpinLock, //
    },
    time::{
        delay::fsleep,
        msecs_to_jiffies,
        Delta,
        Instant,
        Monotonic, //
    },
    types::Opaque,
    uaccess::{
        UserPtr,
        UserSlice, //
    },
    uapi, //
};

use crate::{
    boot::{
        AscNotifyHub,
        FirmwareSession, //
    },
    driver::{
        GravityDrmDevice,
        SgxIoMem, //
    },
    file::{
        GravityFile,
        MAX_ATTACHMENTS,
        MAX_COMMANDS_PER_SUBMISSION, //
    },
    flight::{
        BoundTimestamp,
        ComputeFlight,
        MicroseqFlight,
        RenderFlight, //
    },
    fw::{
        control::RxReport,
        microseq::{
            MicroseqAttachment,
            MICROSEQ_MAX_ATTACHMENTS, //
        },
        proto::{
            layout,
            ChannelIndex,
            Stage, //
        },
        work::GridDependency, //
    },
    gem::Bo,
    hw::{
        regs::sgx,
        ChipAbi,
        ChipConfig,
        SubmissionModel,
        TvbSpec,
    },
    mmu::{
        MmuSlots,
        Vm,
        VmOperandPool, //
    },
    pool::VmRenderPools,
    power::{
        PowerController,
        RuntimePmGuard, //
    },
    queue::{
        Queue,
        QueueBackend,
        QueueInner,
        QueueJobRef, //
    },
    sync::{
        lookup_in_sync,
        OutSync,
        MAX_SYNCS_PER_SUBMIT, //
    },
    transport::{
        ensure_vm_operand_pool,
        ensure_vm_render_pools,
        poll_compute_flight_no_rx,
        poll_microseq_flight,
        poll_render_flight_no_rx,
        stage_and_kick_compute,
        stage_and_kick_microseq_compute,
        stage_and_kick_microseq_render,
        stage_and_kick_render,
        ComputeKickInput,
        DepToken,
        MicroseqComputeKickInput,
        MicroseqRenderKickInput,
        RenderKickInput, //
    }, //
};

/// Maximum flat command buffer size accepted in one `DRM_IOCTL_ASAHI_SUBMIT` (`256 KiB`).
const MAX_CMDBUF_SIZE: u32 = 256 * 1024;
/// Maximum render layers accepted per `DRM_ASAHI_CMD_RENDER` (Apple AGX HW limit).
const MAX_RENDER_LAYERS: u16 = 2048;
/// Maximum framebuffer width/height in pixels accepted per `DRM_ASAHI_CMD_RENDER`.
const MAX_RENDER_DIM_PX: u16 = 16384;

/// Hardware job timeout handed to `drm_gpu_scheduler` (`10 s`).
pub(crate) const SCHED_TIMEOUT_MS: u32 = 10_000;

/// Bit 29 of `drm_asahi_cmd_render::flags`: place `vdm_barrier` on FR instead of TA.
const RENDER_FLAG_VDM_BARRIER_FRAGMENT: u32 =
    uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_VDM_BARRIER_FRAGMENT;

/// All recognized `drm_asahi_cmd_render::flags` bits in the UAPI header.
const KNOWN_RENDER_FLAGS: u32 =
    uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_VERTEX_SCRATCH
        | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_PROCESS_EMPTY_TILES
        | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NO_VERTEX_CLUSTERING
        | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_DBIAS_IS_INT
        | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_FEW_PRIMITIVES
        | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NATIVE_MESH
        | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_FRAGMENT_STORES
        | RENDER_FLAG_VDM_BARRIER_FRAGMENT;

/// Return the subset of `KNOWN_RENDER_FLAGS` implemented on `chip`.
#[inline]
const fn supported_render_flags(chip: &ChipConfig) -> u32 {
    let common = uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_PROCESS_EMPTY_TILES
        | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_DBIAS_IS_INT
        | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_FEW_PRIMITIVES
        | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_FRAGMENT_STORES
        | RENDER_FLAG_VDM_BARRIER_FRAGMENT;
    let mesh = match (chip.scheduled, chip.microseq) {
        (Some(p), _) if p.native_mesh.is_some() => {
            uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NATIVE_MESH
        }
        (_, Some(p)) if p.native_mesh.is_some() => {
            uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NATIVE_MESH
        }
        _ => 0,
    };
    match chip.abi {
        ChipAbi::G13G
        | ChipAbi::G13S
        | ChipAbi::G13C
        | ChipAbi::G13D
        | ChipAbi::G14G
        | ChipAbi::G14S
        | ChipAbi::G14C
        | ChipAbi::G14D => {
            common
                | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_VERTEX_SCRATCH
                | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NO_VERTEX_CLUSTERING
        }
        ChipAbi::G16G => common | mesh,
        ChipAbi::G16S | ChipAbi::G16C | ChipAbi::G17P | ChipAbi::G17G => {
            common
                | mesh
                | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_VERTEX_SCRATCH
                | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NO_VERTEX_CLUSTERING
        }
    }
}

/// One validated compute command extracted from a UAPI command buffer.
pub(crate) struct ParsedComputeCmd {
    pub(crate) cmd: uapi::drm_asahi_cmd_compute,
    pub(crate) vdm_barrier: u16,
    pub(crate) cdm_barrier: u16,
    pub(crate) attachments: KVec<MicroseqAttachment>,
    pub(crate) ts_start: Option<BoundTimestamp>,
    pub(crate) ts_end: Option<BoundTimestamp>,
}

/// One validated 3D render command extracted from a UAPI command buffer.
pub(crate) struct ParsedRenderCmd {
    pub(crate) cmd: uapi::drm_asahi_cmd_render,
    pub(crate) vdm_barrier: u16,
    pub(crate) cdm_barrier: u16,
    pub(crate) fragment_attachment_count: u32,
    pub(crate) vtx_attachments: KVec<MicroseqAttachment>,
    pub(crate) frag_attachments: KVec<MicroseqAttachment>,
    pub(crate) ts_vtx_start: Option<BoundTimestamp>,
    pub(crate) ts_vtx_end: Option<BoundTimestamp>,
    pub(crate) ts_frag_start: Option<BoundTimestamp>,
    pub(crate) ts_frag_end: Option<BoundTimestamp>,
}

/// Mixed ordered hardware command extracted from `DRM_IOCTL_ASAHI_SUBMIT`.
pub(crate) enum ParsedCmd {
    Compute(ParsedComputeCmd),
    Render(KBox<ParsedRenderCmd>),
    /// Post-render hardware GPU L2 cache flush via bare `CDM_BARRIER` +
    /// `CDM_STREAM_TERMINATE` chained after the last fragment grid.
    RenderL2Flush { vdm_barrier: u16 },
}

/// Resolve an optional `drm_asahi_timestamp` (`handle == 0` -> `None`) via `file`.
fn resolve_timestamp(
    file: &GravityFile,
    ts: &uapi::drm_asahi_timestamp,
) -> Result<Option<BoundTimestamp>> {
    if ts.handle == 0 {
        if ts.offset != 0 {
            return Err(EINVAL);
        }
        return Ok(None);
    }
    Ok(Some(file.resolve_timestamp(ts.handle, ts.offset)?))
}

/// Validate an optional (`0` = unused) userspace GPU VA against `vm`.
#[inline]
fn check_opt_user_va(vm: &Vm<'_>, va: u64) -> bool {
    va == 0 || vm.is_valid_user_va(va)
}

/// Validate a `DRM_ASAHI_SET_*_ATTACHMENTS` command payload and return the validated attachment list.
fn parse_attachments_payload(
    vm: &Vm<'_>,
    hdr: &uapi::drm_asahi_cmd_header,
    payload: &[u8],
    barrier_none: u16,
) -> Result<(u32, KVec<MicroseqAttachment>)> {
    const ATTACH_SIZE: usize = core::mem::size_of::<uapi::drm_asahi_attachment>();
    if hdr.vdm_barrier != barrier_none || hdr.cdm_barrier != barrier_none {
        return Err(EINVAL);
    }
    if payload.len() % ATTACH_SIZE != 0 {
        return Err(EINVAL);
    }
    let count = (payload.len() / ATTACH_SIZE) as u32;
    if count > MAX_ATTACHMENTS {
        return Err(EINVAL);
    }
    let mut out = KVec::new();
    for i in 0..(count as usize) {
        // SAFETY: `payload` is sized to multiples of POD `drm_asahi_attachment`.
        let att: uapi::drm_asahi_attachment =
            unsafe { core::ptr::read_unaligned(payload.as_ptr().add(i * ATTACH_SIZE).cast()) };
        if att.pad != 0 || att.flags != 0 || !check_opt_user_va(vm, att.pointer) {
            return Err(EINVAL);
        }
        if i < MICROSEQ_MAX_ATTACHMENTS {
            out.push(
                MicroseqAttachment {
                    pointer: att.pointer,
                    size: att.size.min(u64::from(u32::MAX)) as u32,
                    order: 0x17,
                    flags: 0x0e,
                },
                GFP_KERNEL,
            )?;
        }
    }
    Ok((count, out))
}

/// Parse and validate a flat `DRM_IOCTL_ASAHI_SUBMIT` command buffer into
/// ordered compute and 3D render commands, validating all user GPU VAs
/// against `vm` and `uat_cfg.vdm_va_window`.
pub(crate) fn parse_submit_cmdbuf(
    file: &GravityFile,
    vm: &Vm<'_>,
    chip: &ChipConfig,
    cmdbuf_ptr: u64,
    cmdbuf_size: u32,
) -> Result<KVec<ParsedCmd>> {
    let uat_cfg = &chip.uat;
    let supported_rflags = supported_render_flags(chip);
    const HDR_SIZE: usize = core::mem::size_of::<uapi::drm_asahi_cmd_header>();
    const COMPUTE_SIZE: usize = core::mem::size_of::<uapi::drm_asahi_cmd_compute>();
    const RENDER_SIZE: usize = core::mem::size_of::<uapi::drm_asahi_cmd_render>();

    if cmdbuf_size == 0 || cmdbuf_size > MAX_CMDBUF_SIZE || (cmdbuf_size as usize) < HDR_SIZE {
        return Err(EINVAL);
    }
    let user_addr = usize::try_from(cmdbuf_ptr).map_err(|_| EFAULT)?;
    let total = cmdbuf_size as usize;

    let mut stack_raw = [0u8; 512];
    let mut heap_raw: KVVec<u8> = KVVec::new();
    let raw: &[u8] = if total <= stack_raw.len() {
        UserSlice::new(UserPtr::from_addr(user_addr), total)
            .reader()
            .read_slice(&mut stack_raw[..total])?;
        &stack_raw[..total]
    } else {
        heap_raw.extend_with(total, 0, GFP_KERNEL)?;
        UserSlice::new(UserPtr::from_addr(user_addr), total)
            .reader()
            .read_slice(&mut heap_raw)?;
        &heap_raw[..]
    };

    let mut parsed: KVec<ParsedCmd> = KVec::new();
    let mut off = 0usize;
    let mut vdm_count = 0u32;
    let mut cdm_count = 0u32;
    let mut total_hw_cmds = 0u32;
    let mut current_comp_attachments: KVec<MicroseqAttachment> = KVec::new();
    let mut current_vtx_attachments: KVec<MicroseqAttachment> = KVec::new();
    let mut current_frag_attachments: KVec<MicroseqAttachment> = KVec::new();
    let mut current_frag_attachment_count = 0u32;

    while off < total {
        if total - off < HDR_SIZE {
            return Err(EINVAL);
        }
        // SAFETY: `raw[off..off+HDR_SIZE]` has exact size of POD `drm_asahi_cmd_header`.
        let hdr: uapi::drm_asahi_cmd_header =
            unsafe { core::ptr::read_unaligned(raw.as_ptr().add(off).cast()) };
        off += HDR_SIZE;

        let payload_len = hdr.size as usize;
        if total - off < payload_len {
            return Err(EINVAL);
        }
        let payload = &raw[off..off + payload_len];
        off += payload_len;

        let barrier_none = uapi::DRM_ASAHI_BARRIER_NONE as u16;
        match u32::from(hdr.cmd_type) {
            uapi::drm_asahi_cmd_type_DRM_ASAHI_CMD_COMPUTE => {
                if total_hw_cmds >= MAX_COMMANDS_PER_SUBMISSION {
                    return Err(EINVAL);
                }
                if hdr.vdm_barrier != barrier_none && u32::from(hdr.vdm_barrier) > vdm_count {
                    return Err(EINVAL);
                }
                if hdr.cdm_barrier != barrier_none && u32::from(hdr.cdm_barrier) > cdm_count {
                    return Err(EINVAL);
                }

                if payload_len > COMPUTE_SIZE && payload[COMPUTE_SIZE..].iter().any(|&b| b != 0) {
                    return Err(EINVAL);
                }
                let mut cmd_bytes = [0u8; COMPUTE_SIZE];
                let copy_len = payload_len.min(COMPUTE_SIZE);
                cmd_bytes[..copy_len].copy_from_slice(&payload[..copy_len]);
                // SAFETY: `cmd_bytes` is exact size of POD `drm_asahi_cmd_compute`.
                let cmd: uapi::drm_asahi_cmd_compute =
                    unsafe { core::ptr::read_unaligned(cmd_bytes.as_ptr().cast()) };

                let allowed_compute_flags = chip
                    .scheduled_profile()
                    .map_or(0u32, |p| p.compute_unit_flags);
                if (cmd.flags & !allowed_compute_flags) != 0
                    || cmd.cdm_ctrl_stream_base == 0
                    || cmd.cdm_ctrl_stream_end <= cmd.cdm_ctrl_stream_base
                    || ((cmd.cdm_ctrl_stream_base | cmd.cdm_ctrl_stream_end) & 3) != 0
                    || !vm.is_valid_user_range(cmd.cdm_ctrl_stream_base, cmd.cdm_ctrl_stream_end)
                    || (cmd.sampler_heap == 0) != (cmd.sampler_count == 0)
                    || (cmd.sampler_heap & 7) != 0
                    || !check_opt_user_va(vm, cmd.sampler_heap)
                    || !check_opt_user_va(vm, cmd.helper.data)
                    || cmd.sampler_count == u32::MAX
                {
                    return Err(EINVAL);
                }

                let rt_enabled = (cmd.flags & crate::fw::compute::COMPUTE_FLAG_RT) != 0;
                if rt_enabled {
                    if !check_opt_user_va(vm, cmd.rt.table_base)
                        || !check_opt_user_va(vm, cmd.rt.table_lib_base)
                        || !check_opt_user_va(vm, cmd.rt.default_stub)
                    {
                        return Err(EINVAL);
                    }
                } else if cmd.rt.table_base != 0
                    || cmd.rt.table_lib_base != 0
                    || cmd.rt.default_stub != 0
                    || cmd.rt.table_prefix_ctrl != 0
                    || cmd.rt.table_lib_ctrl != 0
                    || cmd.rt.default_attr != 0
                    || cmd.rt.ray_record_param != 0
                    || cmd.rt.rt_mem_bytes != 0
                    || cmd.rt.rt_mem_pages_ctrl != 0
                    || cmd.rt.rt_slots_param != 0
                    || cmd.rt.rt_mem_ctrl != 0
                {
                    return Err(EINVAL);
                }

                if chip.abi == ChipAbi::G16G
                    && (cmd.helper.binary != 0 || cmd.helper.cfg != 0 || cmd.helper.data != 0)
                {
                    return Err(EOPNOTSUPP);
                }

                let ts_start = resolve_timestamp(file, &cmd.ts.start)?;
                let ts_end = resolve_timestamp(file, &cmd.ts.end)?;

                let mut cl_att = KVec::new();
                for &a in current_comp_attachments.iter() {
                    cl_att.push(a, GFP_KERNEL)?;
                }
                parsed.push(
                    ParsedCmd::Compute(ParsedComputeCmd {
                        cmd,
                        vdm_barrier: hdr.vdm_barrier,
                        cdm_barrier: hdr.cdm_barrier,
                        attachments: cl_att,
                        ts_start,
                        ts_end,
                    }),
                    GFP_KERNEL,
                )?;
                cdm_count += 1;
                total_hw_cmds += 1;
            }
            uapi::drm_asahi_cmd_type_DRM_ASAHI_CMD_RENDER => {
                if total_hw_cmds >= MAX_COMMANDS_PER_SUBMISSION {
                    return Err(EINVAL);
                }
                if hdr.vdm_barrier != barrier_none && u32::from(hdr.vdm_barrier) > vdm_count {
                    return Err(EINVAL);
                }
                if hdr.cdm_barrier != barrier_none && u32::from(hdr.cdm_barrier) > cdm_count {
                    return Err(EINVAL);
                }

                if payload_len > RENDER_SIZE && payload[RENDER_SIZE..].iter().any(|&b| b != 0) {
                    return Err(EINVAL);
                }
                let mut cmd_bytes = [0u8; RENDER_SIZE];
                let copy_len = payload_len.min(RENDER_SIZE);
                cmd_bytes[..copy_len].copy_from_slice(&payload[..copy_len]);
                // SAFETY: `cmd_bytes` is exact size of POD `drm_asahi_cmd_render`.
                let cmd: uapi::drm_asahi_cmd_render =
                    unsafe { core::ptr::read_unaligned(cmd_bytes.as_ptr().cast()) };

                if (cmd.flags & !KNOWN_RENDER_FLAGS) != 0 {
                    return Err(EINVAL);
                }
                if (cmd.flags & !supported_rflags) != 0 {
                    return Err(EOPNOTSUPP);
                }
                if chip.abi == ChipAbi::G16G
                    && (cmd.vertex_helper.binary != 0
                        || cmd.vertex_helper.cfg != 0
                        || cmd.vertex_helper.data != 0
                        || cmd.fragment_helper.binary != 0
                        || cmd.fragment_helper.cfg != 0
                        || cmd.fragment_helper.data != 0)
                {
                    return Err(EOPNOTSUPP);
                }
                let vdm_va_ok = match uat_cfg.vdm_va_window {
                    Some((lo, hi)) => {
                        cmd.vdm_ctrl_stream_base >= lo && cmd.vdm_ctrl_stream_base < hi
                    }
                    None => cmd.vdm_ctrl_stream_base != 0,
                };
                if !vdm_va_ok
                    || !vm.is_valid_user_va(cmd.vdm_ctrl_stream_base)
                    || (cmd.vdm_ctrl_stream_base & 3) != 0
                    || (cmd.sampler_heap == 0) != (cmd.sampler_count == 0)
                    || (cmd.sampler_heap & 7) != 0
                    || !check_opt_user_va(vm, cmd.sampler_heap)
                    || !check_opt_user_va(vm, cmd.vertex_helper.data)
                    || !check_opt_user_va(vm, cmd.fragment_helper.data)
                    || !check_opt_user_va(vm, cmd.isp_scissor_base)
                    || !check_opt_user_va(vm, cmd.isp_dbias_base)
                    || !check_opt_user_va(vm, cmd.isp_oclqry_base)
                    || !check_opt_user_va(vm, cmd.depth.base)
                    || !check_opt_user_va(vm, cmd.depth.comp_base)
                    || !check_opt_user_va(vm, cmd.stencil.base)
                    || !check_opt_user_va(vm, cmd.stencil.comp_base)
                    || cmd.width_px == 0
                    || cmd.height_px == 0
                    || cmd.width_px > MAX_RENDER_DIM_PX
                    || cmd.height_px > MAX_RENDER_DIM_PX
                    || cmd.layers == 0
                    || cmd.layers > MAX_RENDER_LAYERS
                    || !matches!(cmd.samples, 1 | 2 | 4)
                    || !matches!(
                        (cmd.utile_width_px, cmd.utile_height_px),
                        (32, 32) | (32, 16) | (16, 16)
                    )
                {
                    return Err(EINVAL);
                }

                if let Some(prof) = chip.scheduled_profile() {
                    crate::fw::render::RenderGeometry::compute(
                        prof.codec.supports_4x_32x32_utile,
                        prof.codec.block_bits,
                        cmd.width_px,
                        cmd.height_px,
                        cmd.layers,
                        cmd.samples,
                        cmd.utile_width_px,
                        cmd.utile_height_px,
                        cmd.sample_size_B,
                    )
                    .map_err(|_| EINVAL)?;
                }

                let ts_vtx_start = resolve_timestamp(file, &cmd.ts_vtx.start)?;
                let ts_vtx_end = resolve_timestamp(file, &cmd.ts_vtx.end)?;
                let ts_frag_start = resolve_timestamp(file, &cmd.ts_frag.start)?;
                let ts_frag_end = resolve_timestamp(file, &cmd.ts_frag.end)?;

                let mut vtx_att = KVec::new();
                for &a in current_vtx_attachments.iter() {
                    vtx_att.push(a, GFP_KERNEL)?;
                }
                let mut frag_att = KVec::new();
                for &a in current_frag_attachments.iter() {
                    frag_att.push(a, GFP_KERNEL)?;
                }
                let boxed = KBox::new(
                    ParsedRenderCmd {
                        cmd,
                        vdm_barrier: hdr.vdm_barrier,
                        cdm_barrier: hdr.cdm_barrier,
                        fragment_attachment_count: current_frag_attachment_count,
                        vtx_attachments: vtx_att,
                        frag_attachments: frag_att,
                        ts_vtx_start,
                        ts_vtx_end,
                        ts_frag_start,
                        ts_frag_end,
                    },
                    GFP_KERNEL,
                )?;
                parsed.push(ParsedCmd::Render(boxed), GFP_KERNEL)?;
                vdm_count += 1;
                total_hw_cmds += 1;
            }
            uapi::drm_asahi_cmd_type_DRM_ASAHI_SET_COMPUTE_ATTACHMENTS => {
                let (_, list) = parse_attachments_payload(vm, &hdr, payload, barrier_none)?;
                current_comp_attachments = list;
            }
            uapi::drm_asahi_cmd_type_DRM_ASAHI_SET_VERTEX_ATTACHMENTS => {
                let (_, list) = parse_attachments_payload(vm, &hdr, payload, barrier_none)?;
                current_vtx_attachments = list;
            }
            uapi::drm_asahi_cmd_type_DRM_ASAHI_SET_FRAGMENT_ATTACHMENTS => {
                let (cnt, list) = parse_attachments_payload(vm, &hdr, payload, barrier_none)?;
                current_frag_attachment_count = cnt;
                current_frag_attachments = list;
            }
            _ => return Err(EINVAL),
        }
    }

    if parsed.is_empty() {
        return Err(EINVAL);
    }
    Ok(parsed)
}

/// Parse in-sync dependency [`Fence`]s and pre-validated [`OutSync`] targets
/// from userspace `drm_asahi_submit::syncs`.
pub(crate) fn parse_submit_syncs(
    file: &drm::File<GravityFile>,
    syncs_ptr: u64,
    in_count: u32,
    out_count: u32,
) -> Result<(KVec<ARef<Fence>>, KVec<OutSync>)> {
    const SYNC_SIZE: usize = core::mem::size_of::<uapi::drm_asahi_sync>();

    let total_count = in_count.checked_add(out_count).ok_or(EINVAL)?;
    if total_count > MAX_SYNCS_PER_SUBMIT {
        return Err(EINVAL);
    }
    let mut in_fences = KVec::new();
    let mut out_syncs = KVec::new();
    if total_count == 0 {
        return Ok((in_fences, out_syncs));
    }

    let total_bytes = (total_count as usize)
        .checked_mul(SYNC_SIZE)
        .ok_or(EINVAL)?;
    let user_addr = usize::try_from(syncs_ptr).map_err(|_| EFAULT)?;
    let mut stack_raw = [0u8; 256];
    let mut heap_raw: KVVec<u8> = KVVec::new();
    let raw: &[u8] = if total_bytes <= stack_raw.len() {
        UserSlice::new(UserPtr::from_addr(user_addr), total_bytes)
            .reader()
            .read_slice(&mut stack_raw[..total_bytes])?;
        &stack_raw[..total_bytes]
    } else {
        heap_raw.extend_with(total_bytes, 0, GFP_KERNEL)?;
        UserSlice::new(UserPtr::from_addr(user_addr), total_bytes)
            .reader()
            .read_slice(&mut heap_raw)?;
        &heap_raw[..]
    };

    for i in 0..(in_count as usize) {
        // SAFETY: `raw` has exact size `total_count * SYNC_SIZE`.
        let item: uapi::drm_asahi_sync =
            unsafe { core::ptr::read_unaligned(raw.as_ptr().add(i * SYNC_SIZE).cast()) };
        if let Some(fence) = lookup_in_sync(file, &item)? {
            in_fences.push(fence, GFP_KERNEL)?;
        }
    }
    for i in (in_count as usize)..(total_count as usize) {
        // SAFETY: `raw` has exact size `total_count * SYNC_SIZE`.
        let item: uapi::drm_asahi_sync =
            unsafe { core::ptr::read_unaligned(raw.as_ptr().add(i * SYNC_SIZE).cast()) };
        let out = OutSync::prepare(file, &item)?;
        out_syncs.push(out, GFP_KERNEL)?;
    }

    Ok((in_fences, out_syncs))
}

/// Resolve a UAPI barrier index (`NONE`, `0` = prior submit, `1..=N` = Nth prior
/// command in this batch) into an optional [`DepToken`].
fn resolve_barrier(
    barrier: u16,
    prior_submit_dep: Option<DepToken>,
    batch_deps: &[DepToken],
) -> Option<DepToken> {
    let barrier_none = uapi::DRM_ASAHI_BARRIER_NONE as u16;
    if barrier == barrier_none {
        return None;
    }
    if barrier == 0 {
        return prior_submit_dep;
    }
    batch_deps.get((barrier as usize) - 1).copied()
}

/// RAII token accounting for one queued or executing submission on a [`Vm`].
///
/// Acquired at `DRM_IOCTL_ASAHI_SUBMIT` time via [`Vm::begin_work`] so `VM_BIND`
/// defers unmaps and `VM_DESTROY` returns `EBUSY` for the full async job
/// lifetime, and released deterministically via [`Vm::end_work`] on completion,
/// error, timeout, or teardown cancellation.
pub(crate) struct VmWorkGuard<'drm> {
    vm: Arc<Vm<'drm>>,
    seq: u64,
}

impl<'drm> VmWorkGuard<'drm> {
    pub(crate) fn acquire(vm: Arc<Vm<'drm>>) -> Result<(Self, Arc<KVec<ARef<Bo>>>)> {
        let (seq, pinned_bos) = vm.begin_work()?;
        Ok((Self { vm, seq }, pinned_bos))
    }
}

impl Drop for VmWorkGuard<'_> {
    fn drop(&mut self) {
        let _ = self.vm.end_work(self.seq);
    }
}

/// Active GPU submission currently executing on hardware, driven to quiescence
/// by [`GravityExecShared::poll_active_jobs`] on ASC `Notify` IRQs.
///
/// On Scheduled chips (`G16S`/`G16C`/`G17P`/`G17G`), multiple [`ActiveJob`]s
/// across processes, queues, priorities, and stages (render + compute) execute
/// concurrently, and every command within a batch is staged and kicked
/// immediately using hardware `EventGrid` dependencies.
struct ActiveJob<'drm> {
    job_id: u64,
    /// Per-queue [`drm::JobQueue`] timeline sequence number signaled on completion.
    jq_seqno: u64,
    /// Monotonic timestamp of submission or last forward progress for timeout detection.
    started_at: Instant<Monotonic>,
    queue: QueueJobRef<'drm>,
    asid: u16,
    pinned_bos: Arc<KVec<ARef<Bo>>>,
    _work_guard: VmWorkGuard<'drm>,
    _pm_guard: RuntimePmGuard,
    has_compute: bool,
    has_render: bool,
    is_microseq: bool,
    pools_initialized: bool,
    batch_len: usize,
    /// Remaining un-kicked commands stored in reverse order for O(1) `.pop()`.
    remaining_cmds: KVec<ParsedCmd>,
    compute_pool: Option<VmOperandPool>,
    render_pools: Option<Arc<Mutex<VmRenderPools>>>,
    prior_cdm_dep: Option<DepToken>,
    prior_vdm_dep: Option<DepToken>,
    batch_cdm_deps: KVec<DepToken>,
    batch_vdm_deps: KVec<DepToken>,
    /// All concurrently in-flight scheduled compute flights belonging to this job.
    compute_flights: KVec<ComputeFlight>,
    /// All concurrently in-flight scheduled render flights belonging to this job.
    render_flights: KVec<RenderFlight>,
    /// All concurrently in-flight microsequence flights (M1/M2 `G13`/`G14` & Base M4 `G16G`).
    microseq_flights: KVec<MicroseqFlight>,
    needs_ttbat_update: bool,
    has_pending_ms_flush: bool,
    last_render_cmd: Option<(u32, uapi::drm_asahi_cmd_render)>,
    any_oom: bool,
    pending_error: Option<Error>,
}

impl ActiveJob<'_> {
    #[inline]
    fn has_active_flights(&self) -> bool {
        !self.compute_flights.is_empty()
            || !self.render_flights.is_empty()
            || !self.microseq_flights.is_empty()
    }

    /// True if any in-flight command in this job still owes a host CPU
    /// timestamp writeback (`BoundTimestamp::write_u64`). Follow-up work on
    /// the same queue (such as `vkCmdCopyQueryPoolResults`) must wait until
    /// those writebacks complete so GPU shaders never observe stale
    /// `LIBAGX_QUERY_UNAVAILABLE` entries.
    fn has_pending_host_ts(&self) -> bool {
        self.compute_flights.iter().any(|fl| {
            !fl.completed && (fl.user_ts_start.is_some() || fl.user_ts_end.is_some())
        }) || self.render_flights.iter().any(|fl| {
            !fl.completed
                && (fl.user_ts_vtx_start.is_some()
                    || fl.user_ts_vtx_end.is_some()
                    || fl.user_ts_frag_start.is_some()
                    || fl.user_ts_frag_end.is_some())
        }) || self.microseq_flights.iter().any(|fl| {
            !fl.completed
                && (fl.user_ts_start.is_some()
                    || fl.user_ts_end.is_some()
                    || fl.user_ts_secondary_start.is_some()
                    || fl.user_ts_secondary_end.is_some())
        })
    }

    #[inline]
    fn is_complete(&self) -> bool {
        self.remaining_cmds.is_empty() && !self.has_active_flights()
    }
}

/// Permanently quarantined GPU job state retained after a hardware timeout so
/// hung shaders/firmware can never DMA into freed pages or recycled ASIDs.
struct QuarantinedJob<'drm> {
    _asid: u16,
    _pinned_bos: Arc<KVec<ARef<Bo>>>,
    _work_guard: VmWorkGuard<'drm>,
    _pm_guard: RuntimePmGuard,
    _queue: QueueJobRef<'drm>,
}

#[inline]
fn push_unique_u32(vec: &mut KVec<u32>, val: u32) {
    if !vec.iter().any(|&x| x == val) {
        let _ = vec.push_within_capacity(val);
    }
}

/// Returns `true` if `a` is equal to or earlier than `b` in wrapping `u64`
/// job-ID order (i.e. `b` is at or after `a`).
#[inline]
fn job_id_le(a: u64, b: u64) -> bool {
    b.wrapping_sub(a) < (u64::MAX / 2)
}

#[inline]
fn record_queue_progress(vec: &mut KVec<(u32, u64)>, qid: u32, job_id: u64) {
    if let Some(entry) = vec.iter_mut().find(|(q, _)| *q == qid) {
        if job_id_le(job_id, entry.1) {
            entry.1 = job_id;
        }
    } else {
        let _ = vec.push_within_capacity((qid, job_id));
    }
}

#[inline]
fn push_failed_imm<'drm>(
    failed_imm: &mut KVec<FailedImmediateJob<'drm>>,
    item: FailedImmediateJob<'drm>,
) {
    if let Err(err) = failed_imm.push_within_capacity(item) {
        let item = err.0;
        if failed_imm.reserve(1, GFP_ATOMIC).is_ok() {
            if let Err(err2) = failed_imm.push_within_capacity(item) {
                let item = err2.0;
                item.queue.complete_job(item.jq_seqno, Err(item.err));
                core::mem::forget(item);
            }
        } else {
            item.queue.complete_job(item.jq_seqno, Err(item.err));
            core::mem::forget(item);
        }
    }
}

#[inline]
fn push_failed_active<'drm>(
    vec: &mut KVec<(ActiveJob<'drm>, Error)>,
    job: ActiveJob<'drm>,
    err: Error,
) {
    if let Err(e) = vec.push_within_capacity((job, err)) {
        let (job, err) = e.0;
        if vec.reserve(1, GFP_ATOMIC).is_ok() {
            if let Err(e2) = vec.push_within_capacity((job, err)) {
                let (job, err) = e2.0;
                job.queue.complete_job(job.jq_seqno, Err(err));
                core::mem::forget(job);
            }
        } else {
            job.queue.complete_job(job.jq_seqno, Err(err));
            core::mem::forget(job);
        }
    }
}

#[inline]
fn push_finished_job<'drm>(
    vec: &mut KVec<(ActiveJob<'drm>, Result, bool)>,
    job: ActiveJob<'drm>,
    res: Result,
    log_err: bool,
) {
    if let Err(e) = vec.push_within_capacity((job, res, log_err)) {
        let (job, res, log_err) = e.0;
        if vec.reserve(1, GFP_ATOMIC).is_ok() {
            if let Err(e2) = vec.push_within_capacity((job, res, log_err)) {
                let (job, res, _) = e2.0;
                job.queue.complete_job(job.jq_seqno, res);
                core::mem::forget(job);
            }
        } else {
            job.queue.complete_job(job.jq_seqno, res);
            core::mem::forget(job);
        }
    }
}

struct RetiredScratchEntry {
    pools: Arc<Mutex<VmRenderPools>>,
    ring_va: u64,
    slot_idx: u8,
    tvb_scene_idx: Option<u8>,
    tvb_pool_a_idx: Option<u8>,
    mark_tvb_init: bool,
}

struct FailedImmediateJob<'drm> {
    queue: QueueJobRef<'drm>,
    jq_seqno: u64,
    err: Error,
    work_guard: Option<VmWorkGuard<'drm>>,
    pinned_bos: Option<Arc<KVec<ARef<Bo>>>>,
    render_pools: Option<Arc<Mutex<VmRenderPools>>>,
}

struct CompletionState<'drm> {
    stopped: bool,
    next_job_id: u64,
    active: KVec<ActiveJob<'drm>>,
    /// Jobs temporarily deferred when all hardware ASIDs are simultaneously pinned;
    /// drained automatically as soon as any active job finishes and unpins an ASID.
    deferred_ready: KVec<KBox<GravityJob<'drm>>>,
    deferred_scratch: KVec<KBox<GravityJob<'drm>>>,
    quarantined: KVec<QuarantinedJob<'drm>>,
    /// Pre-reserved scratch buffers populated during `poll_active_jobs_once` /
    /// `handle_timeout` so job retirement and quarantining are OOM-infallible.
    retired_cl_slots: KVec<(usize, usize, bool, Option<(Arc<crate::mmu::Vm<'drm>>, u8)>)>,
    retired_rd_slots: KVec<(usize, usize)>,
    retired_ms_slots: KVec<(Arc<Queue<'drm>>, usize, bool)>,
    retired_scratch: KVec<RetiredScratchEntry>,
    job_errors: KVec<(u64, Error)>,
    blocked_queues: KVec<u32>,
    progressed_queues: KVec<(u32, u64)>,
    progressed_render_vms: KVec<u32>,
    finished_scratch: KVec<(ActiveJob<'drm>, Result, bool)>,
    failed_active_scratch: KVec<(ActiveJob<'drm>, Error)>,
    failed_immediate_scratch: KVec<FailedImmediateJob<'drm>>,
    quarantine_scratch: KVec<QuarantinedJob<'drm>>,
}

impl<'drm> CompletionState<'drm> {
    /// Grow all completion and quarantine scratch buffers to cover at least
    /// `target_jobs` live jobs and `target_cmds` commands BEFORE publishing a
    /// `dma_fence`, so `run_job()`, `poll_active_jobs_once()`, and
    /// `handle_timeout()` never allocate with `GFP_KERNEL`.
    fn grow_capacity(
        &mut self,
        target_jobs: usize,
        target_cmds: usize,
        is_microseq: bool,
    ) -> Result {
        let target_active = target_jobs.max(self.active.len().saturating_add(1));

        if self.active.capacity() < target_active {
            self.active
                .reserve(target_active - self.active.len(), GFP_KERNEL)?;
        }
        if self.deferred_ready.capacity() < target_active {
            self.deferred_ready
                .reserve(target_active - self.deferred_ready.len(), GFP_KERNEL)?;
        }
        if self.deferred_scratch.capacity() < target_active {
            self.deferred_scratch
                .reserve(target_active - self.deferred_scratch.len(), GFP_KERNEL)?;
        }
        if self.quarantined.capacity() < self.quarantined.len().saturating_add(target_active) {
            self.quarantined.reserve(target_active, GFP_KERNEL)?;
        }
        if self.finished_scratch.capacity() < target_active {
            self.finished_scratch
                .reserve(target_active - self.finished_scratch.len(), GFP_KERNEL)?;
        }
        if self.failed_active_scratch.capacity() < target_active {
            self.failed_active_scratch
                .reserve(target_active - self.failed_active_scratch.len(), GFP_KERNEL)?;
        }
        if self.failed_immediate_scratch.capacity() < target_active {
            self.failed_immediate_scratch.reserve(
                target_active - self.failed_immediate_scratch.len(),
                GFP_KERNEL,
            )?;
        }
        if self.quarantine_scratch.capacity() < target_active {
            self.quarantine_scratch
                .reserve(target_active - self.quarantine_scratch.len(), GFP_KERNEL)?;
        }
        if self.job_errors.capacity() < target_active {
            self.job_errors
                .reserve(target_active - self.job_errors.len(), GFP_KERNEL)?;
        }
        if self.blocked_queues.capacity() < target_active {
            self.blocked_queues
                .reserve(target_active - self.blocked_queues.len(), GFP_KERNEL)?;
        }
        if self.progressed_queues.capacity() < target_active {
            self.progressed_queues
                .reserve(target_active - self.progressed_queues.len(), GFP_KERNEL)?;
        }
        if self.progressed_render_vms.capacity() < target_active {
            self.progressed_render_vms.reserve(
                target_active - self.progressed_render_vms.len(),
                GFP_KERNEL,
            )?;
        }
        if is_microseq {
            if self.retired_ms_slots.capacity() < target_cmds {
                self.retired_ms_slots
                    .reserve(target_cmds - self.retired_ms_slots.len(), GFP_KERNEL)?;
            }
        } else {
            if self.retired_cl_slots.capacity() < target_cmds {
                self.retired_cl_slots
                    .reserve(target_cmds - self.retired_cl_slots.len(), GFP_KERNEL)?;
            }
            if self.retired_rd_slots.capacity() < target_cmds {
                self.retired_rd_slots
                    .reserve(target_cmds - self.retired_rd_slots.len(), GFP_KERNEL)?;
            }
        }
        if self.retired_scratch.capacity() < target_cmds {
            self.retired_scratch
                .reserve(target_cmds - self.retired_scratch.len(), GFP_KERNEL)?;
        }
        Ok(())
    }
}

/// Minimum interval between error/fault log lines (`250 ms`) to prevent log
/// flooding from misbehaving userspace workloads.
const ERR_LOG_RATELIMIT_NS: u64 = 250_000_000;

/// Shared execution context and IRQ-driven completion engine owned by
/// [`crate::driver::GravityRegistrationData`] and referenced by every queued
/// [`GravityJob`].
///
/// Strict lock order (never violated):
///   `state` -> `queue.inner` -> `firmware` -> `render_pools` -> `vm.inner`
///
/// Teardown invariant: [`Self::stop`] MUST be called before `drm_sched` drops
/// and before `firmware`, `sgx`, `pdev`, or `mmu` drop.
#[pin_data]
pub(crate) struct GravityExecShared<'drm> {
    pdev: &'drm platform::Device<Bound>,
    chip: &'static ChipConfig,
    sgx: Arc<SgxIoMem<'drm>>,
    firmware: Arc<Mutex<KBox<FirmwareSession>>>,
    power: Arc<PowerController>,
    slots: Arc<MmuSlots>,
    notify_hub: Arc<AscNotifyHub>,
    drm_dev: ARef<GravityDrmDevice>,
    last_err_log_ns: AtomicU64,
    stopped_flag: AtomicBool,
    /// Lock-free reservation counters & high-water capacities so steady-state
    /// `SUBMIT` ioctls skip `state.lock()` and `ready_queue.lock()` completely.
    reserved_jobs_live: AtomicUsize,
    reserved_cmds_live: AtomicUsize,
    cap_jobs_ready: AtomicUsize,
    cap_cmds_ready: AtomicUsize,
    /// Double-buffered zero-extra-hop coalescing device pump `(incoming, spare)`:
    /// `JobQueueOps::run_job` pushes ready jobs into `incoming` under a fast
    /// spinlock; the leader swaps `incoming` with the pre-reserved `spare` so
    /// concurrent producers never observe a 0-capacity vector, drains ALL ready
    /// jobs across all queues in one `state.lock()` pass, then returns the
    /// emptied buffer to `spare`.
    #[pin]
    ready_queue: SpinLock<(KVec<KBox<GravityJob<'drm>>>, KVec<KBox<GravityJob<'drm>>>)>,
    pump_active: AtomicBool,
    #[pin]
    state: Mutex<CompletionState<'drm>>,
    #[pin]
    dwork: Opaque<bindings::delayed_work>,
    #[pin]
    _pin: PhantomPinned,
}

// SAFETY: Every field is `Send`/`Sync` or synchronized under `Mutex`, and `dwork`
// is only touched through the kernel workqueue API while pinned and stopped
// synchronously before drop.
unsafe impl Send for GravityExecShared<'_> {}
unsafe impl Sync for GravityExecShared<'_> {}

impl<'drm> GravityExecShared<'drm> {
    unsafe extern "C" fn completion_work_cb(work: *mut bindings::work_struct) {
        // SAFETY: `work` is the embedded `work` field inside `delayed_work` inside
        // a pinned `Self`, guaranteed alive until `cancel_delayed_work_sync`
        // returns in `GravityExecShared::stop`.
        let dwork: *mut bindings::delayed_work =
            unsafe { kernel::container_of!(work, bindings::delayed_work, work) };
        let opaque_ptr: *const Opaque<bindings::delayed_work> = dwork.cast();
        // SAFETY: `opaque_ptr` points to the `dwork` field of `Self`.
        let shared_ptr: *const Self = unsafe { kernel::container_of!(opaque_ptr, Self, dwork) };
        // SAFETY: `Self` remains pinned and valid until after
        // `cancel_delayed_work_sync()` completes.
        let shared = unsafe { &*shared_ptr };
        shared.poll_active_jobs();
    }

    /// Allocate, initialize, and wire the IRQ-driven completion work item into
    /// `notify_hub`.
    pub(crate) fn new(
        pdev: &'drm platform::Device<Bound>,
        chip: &'static ChipConfig,
        sgx: Arc<SgxIoMem<'drm>>,
        firmware: Arc<Mutex<KBox<FirmwareSession>>>,
        power: Arc<PowerController>,
        slots: Arc<MmuSlots>,
        notify_hub: Arc<AscNotifyHub>,
        drm_dev: ARef<GravityDrmDevice>,
    ) -> Result<Arc<Self>> {
        let work_key = kernel::static_lock_class!();
        let timer_key = kernel::static_lock_class!();

        let shared = Arc::pin_init(
            pin_init!(Self {
                pdev,
                chip,
                sgx,
                firmware,
                power,
                slots,
                notify_hub,
                drm_dev,
                last_err_log_ns: AtomicU64::new(0),
                stopped_flag: AtomicBool::new(false),
                reserved_jobs_live: AtomicUsize::new(0),
                reserved_cmds_live: AtomicUsize::new(0),
                cap_jobs_ready: AtomicUsize::new(0),
                cap_cmds_ready: AtomicUsize::new(0),
                ready_queue <- new_spinlock!((KVec::new(), KVec::new())),
                pump_active: AtomicBool::new(false),
                state <- new_mutex!(CompletionState {
                    stopped: false,
                    next_job_id: 1,
                    active: KVec::new(),
                    deferred_ready: KVec::new(),
                    deferred_scratch: KVec::new(),
                    quarantined: KVec::new(),
                    retired_cl_slots: KVec::new(),
                    retired_rd_slots: KVec::new(),
                    retired_ms_slots: KVec::new(),
                    retired_scratch: KVec::new(),
                    job_errors: KVec::new(),
                    blocked_queues: KVec::new(),
                    progressed_queues: KVec::new(),
                    progressed_render_vms: KVec::new(),
                    finished_scratch: KVec::new(),
                    failed_active_scratch: KVec::new(),
                    failed_immediate_scratch: KVec::new(),
                    quarantine_scratch: KVec::new(),
                }),
                dwork <- Opaque::ffi_init(|slot: *mut bindings::delayed_work| {
                    // SAFETY: `slot` is valid for the pinned lifetime of `Self`,
                    // and `Self::completion_work_cb` matches the container type.
                    unsafe {
                        bindings::init_work_with_key(
                            core::ptr::addr_of_mut!((*slot).work),
                            Some(Self::completion_work_cb),
                            false,
                            c"gravity_complete".as_char_ptr(),
                            work_key.as_ptr(),
                        );
                        bindings::timer_init_key(
                            core::ptr::addr_of_mut!((*slot).timer),
                            Some(bindings::delayed_work_timer_fn),
                            bindings::TIMER_IRQSAFE,
                            c"gravity_complete_timer".as_char_ptr(),
                            timer_key.as_ptr(),
                        );
                    }
                }),
                _pin: PhantomPinned,
            }),
            GFP_KERNEL,
        )?;

        // SAFETY: `shared` is pinned inside `Arc` and `stop()` unregisters the
        // hook and runs `cancel_delayed_work_sync` before `shared` is dropped.
        unsafe {
            shared
                .notify_hub
                .register_completion_work(shared.dwork.get());
        }
        Ok(shared)
    }

    #[inline]
    pub(crate) fn sgx(&self) -> &Arc<SgxIoMem<'drm>> {
        &self.sgx
    }

    #[inline]
    fn allow_err_log(&self) -> bool {
        let now = crate::mem::gpu_timestamp_ns();
        let prev = self.last_err_log_ns.load(Ordering::Relaxed);
        if now.saturating_sub(prev) < ERR_LOG_RATELIMIT_NS {
            return false;
        }
        self.last_err_log_ns
            .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    /// Preempt any pending fallback timer and run `poll_active_jobs` immediately.
    #[inline]
    fn schedule_poll_now(&self) {
        // SAFETY: `self.dwork` is initialized and pinned until `stop()`.
        unsafe {
            bindings::mod_delayed_work_on(
                bindings::wq_misc_consts_WORK_CPU_UNBOUND as core::ffi::c_int,
                bindings::system_highpri_wq,
                self.dwork.get(),
                0,
            );
        }
    }

    /// Arm a fallback watchdog poll ONLY if no completion poll is already queued,
    /// so we never push back an IRQ-queued zero-delay wakeup.
    #[inline]
    fn schedule_poll_fallback(&self, delay_jiffies: usize) {
        // SAFETY: `self.dwork` is initialized and pinned until `stop()`.
        unsafe {
            bindings::queue_delayed_work_on(
                bindings::wq_misc_consts_WORK_CPU_UNBOUND as core::ffi::c_int,
                bindings::system_highpri_wq,
                self.dwork.get(),
                delay_jiffies,
            );
        }
    }

    #[inline]
    fn release_submit_reservation(&self, batch_len: usize) {
        self.reserved_jobs_live.fetch_sub(1, Ordering::AcqRel);
        self.reserved_cmds_live.fetch_sub(batch_len, Ordering::AcqRel);
    }

    /// Stop IRQ callbacks, cancel pending completion work synchronously, and
    /// fail any currently queued or executing hardware jobs with `ECANCELED`.
    pub(crate) fn stop(&self) {
        self.stopped_flag.store(true, Ordering::Release);
        {
            let mut st = self.state.lock();
            st.stopped = true;
        }
        self.notify_hub.unregister_completion_work();
        // SAFETY: `self.dwork` is pinned and unregistered from `notify_hub`, so
        // no new work can be queued while we wait for any in-flight pass.
        unsafe {
            bindings::cancel_delayed_work_sync(self.dwork.get());
        }
        let ready = {
            let mut rq = self.ready_queue.lock();
            core::mem::take(&mut rq.0)
        };
        for job in ready {
            if let Some(q) = job.queue.as_ref() {
                q.complete_job(job.jq_seqno, Err(ECANCELED));
            }
            drop(job);
        }
        let (deferred, active) = {
            let mut st = self.state.lock();
            (
                core::mem::take(&mut st.deferred_ready),
                core::mem::replace(&mut st.active, KVec::new()),
            )
        };
        for job in deferred {
            if let Some(q) = job.queue.as_ref() {
                q.complete_job(job.jq_seqno, Err(ECANCELED));
            }
            drop(job);
        }
        for job in active {
            self.finish_job(job, Err(ECANCELED), false);
        }
        // Release quarantined references off-lock on final driver unbind once firmware is down.
        let quarantined = {
            let mut st = self.state.lock();
            core::mem::take(&mut st.quarantined)
        };
        drop(quarantined);
    }

    /// When `AsidAllocator` evicts an idle VM from a hardware ASID, detach that
    /// VM's compact TVB pool back to `MmuSlots::cached_tvbs` BEFORE the incoming
    /// VM binds the ASID so `PBState[pb_slot]` is immediately reattachable.
    ///
    /// Caller MUST hold `self.firmware` so eviction, TVB detachment, and
    /// `ensure_user_context()` form a single atomic transition with no window
    /// for another thread to observe the reassigned ASID prematurely.
    fn detach_evicted_vm_tvb_locked(&self, evicted_vm_id: Option<u32>, fw: &mut FirmwareSession) {
        let Some(evicted_id) = evicted_vm_id else {
            return;
        };
        if fw.has_crashed() {
            return;
        }
        if let Some(guard) = self.drm_dev.registration_guard() {
            guard.registration_data_with(|reg| {
                reg.mmu.with_vm_by_id(evicted_id, |evicted_vm| {
                    let Some(pools_arc) = evicted_vm.render_pools() else {
                        return;
                    };
                    fw.quiesce_before_asid_clear();
                    let mut pools = pools_arc.lock();
                    pools.detach_compact_tvb(evicted_vm, &self.slots, fw, Some(&self.sgx));
                });
            });
        }
    }

    /// Pre-provision VM operand/render pools, render lane, initial work slot `0`,
    /// and [`CompletionState`] scratch capacity in `SUBMIT` ioctl context BEFORE
    /// any `dma_fence` is published, keeping `run_job()` off the cold `GFP_KERNEL`
    /// and synchronous `RegisterOperandPool` path.
    fn preprovision_for_submit(
        &self,
        queue: &Arc<Queue<'drm>>,
        has_compute: bool,
        has_render: bool,
        batch_len: usize,
        is_microseq: bool,
    ) -> Result {
        // 1. Lock-free steady-state capacity check: only take `state.lock()` /
        //    `ready_queue.lock()` when the high-water mark grows beyond what is
        //    already pre-reserved.
        if self.stopped_flag.load(Ordering::Acquire) {
            return Err(ENODEV);
        }
        let new_jobs = self.reserved_jobs_live.fetch_add(1, Ordering::AcqRel) + 1;
        let new_cmds = self.reserved_cmds_live.fetch_add(batch_len, Ordering::AcqRel) + batch_len;
        if new_jobs > self.cap_jobs_ready.load(Ordering::Acquire)
            || new_cmds > self.cap_cmds_ready.load(Ordering::Acquire)
        {
            let target_jobs = new_jobs.max(16).next_power_of_two();
            let target_cmds = new_cmds.max(32).next_power_of_two();
            {
                let mut st = self.state.lock();
                if st.stopped {
                    self.release_submit_reservation(batch_len);
                    return Err(ENODEV);
                }
                if let Err(e) = st.grow_capacity(target_jobs, target_cmds, is_microseq) {
                    self.release_submit_reservation(batch_len);
                    return Err(e);
                }
            }
            let mut needs_in = false;
            let mut needs_spare = false;
            {
                let mut rq = self.ready_queue.lock();
                if rq.0.capacity() < target_jobs {
                    let extra = target_jobs - rq.0.len();
                    if rq.0.reserve(extra, GFP_NOWAIT).is_err() {
                        needs_in = true;
                    }
                }
                if rq.1.capacity() < target_jobs {
                    let extra = target_jobs - rq.1.len();
                    if rq.1.reserve(extra, GFP_NOWAIT).is_err() {
                        needs_spare = true;
                    }
                }
            }
            if needs_in || needs_spare {
                let mut grown_in = if needs_in {
                    Some(KVec::with_capacity(target_jobs, GFP_KERNEL).map_err(|e| {
                        self.release_submit_reservation(batch_len);
                        e
                    })?)
                } else {
                    None
                };
                let grown_spare = if needs_spare {
                    Some(KVec::with_capacity(target_jobs, GFP_KERNEL).map_err(|e| {
                        self.release_submit_reservation(batch_len);
                        e
                    })?)
                } else {
                    None
                };
                let mut rq = self.ready_queue.lock();
                if let Some(mut g) = grown_in.take() {
                    if rq.0.capacity() < target_jobs {
                        let old = core::mem::take(&mut rq.0);
                        for item in old {
                            let _ = g.push_within_capacity(item);
                        }
                        rq.0 = g;
                    }
                }
                if let Some(g) = grown_spare {
                    if rq.1.capacity() < target_jobs && rq.1.is_empty() {
                        rq.1 = g;
                    }
                }
            }
            let _ = self.cap_jobs_ready.fetch_max(target_jobs, Ordering::Release);
            let _ = self.cap_cmds_ready.fetch_max(target_cmds, Ordering::Release);
        }

        // 2. Fast-path check: steady-state submits already have VM pools, render
        //    lane, and slot 0 provisioned and skip `firmware.lock()` completely.
        let vm = queue.vm();
        let needs_compute_pool = has_compute
            && !matches!(self.chip.operand_pool, crate::hw::OperandPoolSpec::None)
            && vm.operand_pool().is_none();
        let needs_render_pools = has_render && vm.render_pools().is_none();
        let needs_queue_init = {
            let q_inner = queue.lock_inner();
            match &q_inner.backend {
                QueueBackend::Scheduled(s) => {
                    (has_compute && s.compute_lane_idx.is_none())
                        || (has_render && s.render_lane_idx.is_none())
                }
                QueueBackend::Microsequence(ms) => ms.work_slots.is_empty(),
            }
        };
        if !needs_compute_pool && !needs_render_pools && !needs_queue_init {
            return Ok(());
        }

        let dev = self.pdev.as_ref();
        let _pm_guard = match self.power.runtime_get() {
            Ok(g) => g,
            Err(e) => {
                self.release_submit_reservation(batch_len);
                return Err(e);
            }
        };
        let mut q_inner = queue.lock_inner();
        let mut fw = self.firmware.lock();
        if fw.has_crashed() {
            drop(fw);
            drop(q_inner);
            self.release_submit_reservation(batch_len);
            return Err(EIO);
        }
        let acq = match self.slots.pin_vm_asid(vm.id()) {
            Ok(a) => a,
            Err(e) if e == EBUSY => {
                // All hardware ASIDs are temporarily pinned by in-flight jobs:
                // skip optional eager pre-provisioning and let `start_ready_batch`
                // provision lazily once an ASID frees up.
                return Ok(());
            }
            Err(e) => {
                drop(fw);
                drop(q_inner);
                self.release_submit_reservation(batch_len);
                return Err(e);
            }
        };
        let asid = acq.asid;
        self.detach_evicted_vm_tvb_locked(acq.evicted_vm, &mut fw);

        let prov_res: Result = (|| {
            self.power.on_submit();
            fw.ensure_user_context(
                dev,
                asid,
                vm.root_phys(),
                vm.upper_root_phys(),
                acq.needs_ttbat_update,
            )?;
            if needs_compute_pool {
                let _ = ensure_vm_operand_pool(dev, &self.slots, vm, asid, &mut fw)?;
            }
            if has_render {
                if let QueueBackend::Scheduled(ref mut sched_q) = q_inner.backend {
                    let mut pool = self.slots.lane_pool().lock();
                    if let Ok((_, r_lane)) = pool.acquire_render_lane(
                        dev,
                        &self.slots,
                        &mut fw,
                        queue.id(),
                        queue.priority(),
                        &mut sched_q.render_lane_idx,
                    ) {
                        if r_lane.storage.slots.is_empty() {
                            let _ = r_lane.storage.get_or_alloc_slot(dev, &self.slots, &mut fw, 0);
                        }
                    }
                }
                if needs_render_pools {
                    let _ = ensure_vm_render_pools(dev, &self.slots, vm, asid, &mut fw)?;
                }
            }
            if has_compute {
                if let QueueBackend::Scheduled(ref mut sched_q) = q_inner.backend {
                    if let Some(prof) = fw.chip().scheduled_profile() {
                        let _ = vm.ensure_compute_scratch(dev, prof)?;
                    }
                    let mut pool = self.slots.lane_pool().lock();
                    if let Ok((_, c_lane)) = pool.acquire_compute_lane(
                        dev,
                        &self.slots,
                        &mut fw,
                        asid,
                        queue.id(),
                        queue.priority(),
                        &mut sched_q.compute_lane_idx,
                    ) {
                        if c_lane.storage.slots.is_empty() {
                            let _ = c_lane.storage.get_or_alloc_slot(dev, &self.slots, &mut fw, 0);
                        }
                    }
                }
            }
            if let QueueBackend::Microsequence(ref mut ms_q) = q_inner.backend {
                if ms_q.work_slots.is_empty() {
                    if let Ok((idx, _)) = ms_q.acquire_work_slot(
                        dev,
                        &self.slots,
                        vm,
                        &mut fw,
                        &self.sgx,
                        false,
                        false,
                    ) {
                        ms_q.release_work_slot_unused(idx, false);
                    }
                }
            }
            Ok(())
        })();

        let _ = self.slots.unpin_vm_asid(asid, vm.id());
        drop(fw);
        drop(q_inner);
        if let Err(e) = prov_res {
            if e == EBUSY {
                return Ok(());
            }
            self.release_submit_reservation(batch_len);
            return Err(e);
        }
        Ok(())
    }

    /// Enqueue a ready [`GravityJob`] from `JobQueueOps::run_job()` onto the
    /// device-wide coalescing `ready_queue`.
    ///
    /// Zero-extra-hop leader election: if no pump is active, THIS `RunWorker`
    /// thread immediately drains and stages ALL ready jobs across all queues in
    /// one `state.lock()` pass; if another thread is already pumping, returns
    /// immediately with zero mutex spin while the active pumper coalesces our job.
    fn enqueue_and_pump(&self, job: KBox<GravityJob<'drm>>) {
        {
            let mut rq = self.ready_queue.lock();
            if let Err(err) = rq.0.push_within_capacity(job) {
                let _ = rq.0.push(err.0, GFP_ATOMIC);
            }
        }
        if self.pump_active.swap(true, Ordering::Acquire) {
            return;
        }
        self.run_device_pump();
    }

    fn run_device_pump(&self) {
        loop {
            let mut batch = {
                let mut rq = self.ready_queue.lock();
                if rq.0.is_empty() {
                    KVec::new()
                } else {
                    let spare = core::mem::take(&mut rq.1);
                    core::mem::replace(&mut rq.0, spare)
                }
            };
            if !batch.is_empty() {
                self.start_ready_batch(&mut batch);
                batch.clear();
                let mut rq = self.ready_queue.lock();
                if batch.capacity() > rq.1.capacity() {
                    rq.1 = batch;
                }
            }
            self.pump_active.store(false, Ordering::Release);
            core::sync::atomic::fence(Ordering::SeqCst);
            let more = !self.ready_queue.lock().0.is_empty();
            if !more || self.pump_active.swap(true, Ordering::Acquire) {
                break;
            }
        }
    }

    /// Stage and kick an entire coalesced batch of ready jobs across queues
    /// under a single `state.lock()` acquisition.
    fn start_ready_batch(&self, batch: &mut KVec<KBox<GravityJob<'drm>>>) {
        let dev = self.pdev.as_ref();
        let is_microseq = self.chip.submission == SubmissionModel::Microsequence;
        let seq_before = self.notify_hub.seq();
        let mut any_queued_pending = false;
        let mut any_started = false;

        let mut failed_immediate = {
            let mut st = self.state.lock();
            if batch.is_empty() && st.deferred_ready.is_empty() {
                return;
            }
            let mut failed_imm = core::mem::replace(&mut st.failed_immediate_scratch, KVec::new());
            failed_imm.clear();

            // Drain previously deferred jobs FIRST and incoming `batch` jobs SECOND
            // atomically under `state.lock()`, preserving strict per-queue FIFO order
            // so a later job on queue `Q` can never bypass an earlier deferred job on `Q`
            // (which would both skip hardware barriers and prematurely complete the
            // earlier job's `JobQueue` timeline fence).
            let next_deferred = core::mem::take(&mut st.deferred_scratch);
            let mut prior_deferred = core::mem::replace(&mut st.deferred_ready, next_deferred);
            st.deferred_ready.clear();
            prior_deferred.reverse();
            batch.reverse();
            while let Some(mut raw_job) = prior_deferred.pop().or_else(|| batch.pop()) {
                let same_q_deferred = raw_job.queue.as_ref().is_some_and(|q| {
                    let qid = q.id();
                    st.deferred_ready
                        .iter()
                        .any(|d| d.queue.as_ref().is_some_and(|dq| dq.id() == qid))
                });
                if same_q_deferred {
                    if let Err(err) = st.deferred_ready.push_within_capacity(raw_job) {
                        let _ = st.deferred_ready.push(err.0, GFP_ATOMIC);
                    }
                    any_queued_pending = true;
                    continue;
                }
                let acq_opt = if !st.stopped && !raw_job.cmds.is_empty() {
                    if let Some(q_ref) = raw_job.queue.as_ref() {
                        let _pm_tmp = self.power.runtime_get().ok();
                        let mut fw = self.firmware.lock();
                        match self.slots.pin_vm_asid(q_ref.vm().id()) {
                            Ok(acq) => {
                                self.detach_evicted_vm_tvb_locked(acq.evicted_vm, &mut fw);
                                if !fw.has_crashed() {
                                    let _ = fw.ensure_user_context(
                                        dev,
                                        acq.asid,
                                        q_ref.vm().root_phys(),
                                        q_ref.vm().upper_root_phys(),
                                        acq.needs_ttbat_update,
                                    );
                                }
                                Some(acq)
                            }
                            Err(e) if e == EBUSY => {
                                drop(fw);
                                // All 60 hardware ASIDs are currently pinned by in-flight jobs:
                                // defer until any active job retires and unpins an ASID.
                                if let Err(err) = st.deferred_ready.push_within_capacity(raw_job) {
                                    let _ = st.deferred_ready.push(err.0, GFP_ATOMIC);
                                }
                                any_queued_pending = true;
                                continue;
                            }
                            Err(_) => None,
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
                let jq_seqno = raw_job.jq_seqno;
                let queue = raw_job.queue.take();
                let pinned_bos = raw_job.pinned_bos.take();
                let work_guard = raw_job.work_guard.take();
                let Some(queue) = queue else {
                    continue;
                };
                let vm_id_for_cleanup = queue.vm().id();
                let (pinned_bos, work_guard) = match (pinned_bos, work_guard) {
                    (Some(p), Some(w)) => (p, w),
                    (pinned_bos, work_guard) => {
                        if let Some(a) = acq_opt {
                            let _ = self.slots.unpin_vm_asid(a.asid, vm_id_for_cleanup);
                        }
                        push_failed_imm(
                            &mut failed_imm,
                            FailedImmediateJob {
                                queue,
                                jq_seqno,
                                err: EINVAL,
                                work_guard,
                                pinned_bos,
                                render_pools: None,
                            },
                        );
                        continue;
                    }
                };
                let reserved = core::mem::take(&mut raw_job.reserved_batch_len);
                let cmds = core::mem::replace(&mut raw_job.cmds, KVec::new());
                let batch_cdm_deps = core::mem::replace(&mut raw_job.batch_cdm_deps, KVec::new());
                let batch_vdm_deps = core::mem::replace(&mut raw_job.batch_vdm_deps, KVec::new());
                let compute_flights = core::mem::replace(&mut raw_job.compute_flights, KVec::new());
                let render_flights = core::mem::replace(&mut raw_job.render_flights, KVec::new());
                let microseq_flights =
                    core::mem::replace(&mut raw_job.microseq_flights, KVec::new());
                let has_compute = raw_job.has_compute;
                let has_render = raw_job.has_render;
                let batch_len = cmds.len();
                let res_len = if reserved != 0 { reserved } else { batch_len };

                if st.stopped {
                    if let Some(a) = acq_opt {
                        let _ = self.slots.unpin_vm_asid(a.asid, vm_id_for_cleanup);
                    }
                    self.release_submit_reservation(res_len);
                    push_failed_imm(
                        &mut failed_imm,
                        FailedImmediateJob {
                            queue,
                            jq_seqno,
                            err: ENODEV,
                            work_guard: Some(work_guard),
                            pinned_bos: Some(pinned_bos),
                            render_pools: None,
                        },
                    );
                    continue;
                }
                if batch_len == 0 {
                    if let Some(a) = acq_opt {
                        let _ = self.slots.unpin_vm_asid(a.asid, vm_id_for_cleanup);
                    }
                    self.release_submit_reservation(res_len);
                    push_failed_imm(
                        &mut failed_imm,
                        FailedImmediateJob {
                            queue,
                            jq_seqno,
                            err: EINVAL,
                            work_guard: Some(work_guard),
                            pinned_bos: Some(pinned_bos),
                            render_pools: None,
                        },
                    );
                    continue;
                }
                let pm_guard = match self.power.runtime_get() {
                    Ok(g) => g,
                    Err(e) => {
                        if let Some(a) = acq_opt {
                            let _ = self.slots.unpin_vm_asid(a.asid, vm_id_for_cleanup);
                        }
                        self.release_submit_reservation(res_len);
                        push_failed_imm(
                            &mut failed_imm,
                            FailedImmediateJob {
                                queue,
                                jq_seqno,
                                err: e,
                                work_guard: Some(work_guard),
                                pinned_bos: Some(pinned_bos),
                                render_pools: None,
                            },
                        );
                        continue;
                    }
                };
                let vm = queue.vm();
                let acq = match acq_opt {
                    Some(a) => a,
                    None => {
                        let mut fw = self.firmware.lock();
                        match self.slots.pin_vm_asid(vm.id()) {
                            Ok(a) => {
                                self.detach_evicted_vm_tvb_locked(a.evicted_vm, &mut fw);
                                a
                            }
                            Err(e) => {
                                drop(fw);
                                self.release_submit_reservation(res_len);
                                drop(pm_guard);
                                push_failed_imm(
                                    &mut failed_imm,
                                    FailedImmediateJob {
                                        queue,
                                        jq_seqno,
                                        err: e,
                                        work_guard: Some(work_guard),
                                        pinned_bos: Some(pinned_bos),
                                        render_pools: None,
                                    },
                                );
                                continue;
                            }
                        }
                    }
                };
                // Guarantee `st.active` has room BEFORE kicking hardware so a
                // started `ActiveJob` and its `dma_fence` can never be dropped.
                if st.active.len() == st.active.capacity()
                    && st.active.reserve(1, GFP_NOWAIT).is_err()
                {
                    self.release_submit_reservation(res_len);
                    drop(pm_guard);
                    let _ = self.slots.unpin_vm_asid(acq.asid, vm.id());
                    push_failed_imm(
                        &mut failed_imm,
                        FailedImmediateJob {
                            queue,
                            jq_seqno,
                            err: ENOMEM,
                            work_guard: Some(work_guard),
                            pinned_bos: Some(pinned_bos),
                            render_pools: None,
                        },
                    );
                    continue;
                }
                let id = st.next_job_id;
                st.next_job_id = st.next_job_id.wrapping_add(1).max(1);

                let mut job = ActiveJob {
                    job_id: id,
                    jq_seqno,
                    started_at: Instant::<Monotonic>::now(),
                    queue,
                    asid: acq.asid,
                    pinned_bos,
                    _work_guard: work_guard,
                    _pm_guard: pm_guard,
                    has_compute,
                    has_render,
                    is_microseq,
                    pools_initialized: false,
                    batch_len: res_len,
                    remaining_cmds: cmds,
                    compute_pool: None,
                    render_pools: None,
                    prior_cdm_dep: None,
                    prior_vdm_dep: None,
                    batch_cdm_deps,
                    batch_vdm_deps,
                    compute_flights,
                    render_flights,
                    microseq_flights,
                    needs_ttbat_update: acq.needs_ttbat_update,
                    has_pending_ms_flush: false,
                    last_render_cmd: None,
                    any_oom: false,
                    pending_error: None,
                };

                let pending = st.active.iter().any(|j| {
                    j.queue.id() == job.queue.id()
                        && (!j.remaining_cmds.is_empty() || j.has_pending_host_ts())
                });
                if !pending {
                    if let Err(e) = self.kick_ready_cmds_for_job(dev, &mut job) {
                        if job.has_active_flights() {
                            job.remaining_cmds.clear();
                            job.pending_error = Some(e);
                        } else {
                            self.release_submit_reservation(job.batch_len);
                            self.cleanup_job_resources(&mut job, Err(e), true);
                            let ActiveJob {
                                queue,
                                jq_seqno,
                                _work_guard,
                                pinned_bos,
                                render_pools,
                                ..
                            } = job;
                            push_failed_imm(
                                &mut failed_imm,
                                FailedImmediateJob {
                                    queue,
                                    jq_seqno,
                                    err: e,
                                    work_guard: Some(_work_guard),
                                    pinned_bos: Some(pinned_bos),
                                    render_pools,
                                },
                            );
                            continue;
                        }
                    }
                } else {
                    any_queued_pending = true;
                }
                if let Err(err) = st.active.push_within_capacity(job) {
                    let job = err.0;
                    if st.active.reserve(1, GFP_ATOMIC).is_ok() {
                        if let Err(err2) = st.active.push_within_capacity(job) {
                            let job = err2.0;
                            job.queue.complete_job(job.jq_seqno, Err(ENOMEM));
                            core::mem::forget(job);
                        } else {
                            any_started = true;
                        }
                    } else {
                        job.queue.complete_job(job.jq_seqno, Err(ENOMEM));
                        core::mem::forget(job);
                    }
                } else {
                    any_started = true;
                }
            }

            prior_deferred.clear();
            if prior_deferred.capacity() > st.deferred_scratch.capacity() {
                st.deferred_scratch = prior_deferred;
            }
            if failed_imm.is_empty() {
                st.failed_immediate_scratch = failed_imm;
                KVec::new()
            } else {
                failed_imm
            }
        };

        if !failed_immediate.is_empty() {
            failed_immediate.reverse();
            while let Some(FailedImmediateJob {
                queue,
                jq_seqno,
                err,
                work_guard,
                pinned_bos,
                render_pools,
            }) = failed_immediate.pop()
            {
                // Release VM work guard and BO refs strictly off `state.lock()`.
                drop(work_guard);
                drop(pinned_bos);
                drop(render_pools);
                queue.complete_job(jq_seqno, Err(err));
                drop(queue);
                self.drm_dev.schedule_reap_if_retiring();
            }
            let mut st = self.state.lock();
            if failed_immediate.capacity() > st.failed_immediate_scratch.capacity() {
                st.failed_immediate_scratch = failed_immediate;
            }
        }

        if any_started {
            if any_queued_pending || self.notify_hub.seq() != seq_before {
                self.schedule_poll_now();
            } else {
                self.schedule_poll_fallback(msecs_to_jiffies(2) as usize);
            }
        }
    }

    /// Initialize VM pools (once per job) and kick as many commands from
    /// `job.remaining_cmds` as hardware/scratch slots permit:
    /// - Scheduled backend: kicks ALL commands in the batch immediately with
    ///   hardware `EventGrid` dependencies, stopping gracefully on `EBUSY`
    ///   (all lane slots busy) or `EAGAIN` (all 8 geometry scratch slots busy).
    /// - Microsequence backend: kicks 1 command when `microseq_flight.is_none()`.
    fn kick_ready_cmds_for_job(&self, dev: &Device<Bound>, job: &mut ActiveJob<'drm>) -> Result {
        if job.remaining_cmds.is_empty() {
            return Ok(());
        }
        let queue = job.queue.clone();
        let vm = queue.vm();
        let mut q_inner = queue.lock_inner();
        if q_inner.killed {
            // Retain only RenderL2Flush commands for already-kicked renders so
            // hardware drains cleanly before canceling remaining user commands.
            job.remaining_cmds
                .retain(|c| matches!(c, ParsedCmd::RenderL2Flush { .. }));
            if job.remaining_cmds.is_empty() {
                return Err(ECANCELED);
            }
        }
        let is_microseq = matches!(q_inner.backend, QueueBackend::Microsequence(_));
        job.is_microseq = is_microseq;

        let mut fw = self.firmware.lock();
        if fw.has_crashed() {
            return Err(EIO);
        }

        if !job.pools_initialized {
            self.power.on_submit();
            fw.ensure_user_context(
                dev,
                job.asid,
                vm.root_phys(),
                vm.upper_root_phys(),
                job.needs_ttbat_update,
            )?;

            let needs_compute_pool =
                !matches!(fw.chip().operand_pool, crate::hw::OperandPoolSpec::None);
            if job.has_compute && needs_compute_pool {
                job.compute_pool = Some(ensure_vm_operand_pool(
                    dev,
                    &self.slots,
                    vm,
                    job.asid,
                    &mut fw,
                )?);
            }
            if job.has_render {
                match ensure_vm_render_pools(dev, &self.slots, vm, job.asid, &mut fw) {
                    Ok(pools) => {
                        job.render_pools = Some(pools);
                    }
                    Err(e) if e == EBUSY => {
                        // Evicted ASID bank/PB slot is momentarily draining in `Vm::drop`;
                        // leave `pools_initialized = false` and retry on the next poll pass.
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                }
            }

            job.prior_cdm_dep = q_inner.last_compute_dep;
            job.prior_vdm_dep = q_inner.last_render_dep;
            job.pools_initialized = true;
        }

        let mut loop_err: Option<Error> = None;
        while let Some(cmd) = job.remaining_cmds.pop() {
            match self.kick_one_cmd(dev, job, &mut q_inner, &mut fw, cmd) {
                Ok(None) => {
                    if job.has_pending_host_ts() {
                        break;
                    }
                }
                Ok(Some(deferred_cmd)) => {
                    // Temporary resource backpressure (all lane or scratch slots
                    // in flight): re-push command and resume on next retirement.
                    let _ = job.remaining_cmds.push_within_capacity(deferred_cmd);
                    break;
                }
                Err(e) => {
                    loop_err = Some(e);
                    break;
                }
            }
        }
        if let QueueBackend::Microsequence(ref mut ms_q) = q_inner.backend {
            match ms_q.flush_staged(&mut fw, &self.sgx, job.queue.priority()) {
                Ok(()) => {
                    job.has_pending_ms_flush = false;
                }
                Err(e) if e == EBUSY => {
                    job.has_pending_ms_flush = true;
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(e) = loop_err {
            return Err(e);
        }
        Ok(())
    }

    /// Attempt to stage and kick one command. Returns `Ok(None)` on success,
    /// `Ok(Some(cmd))` if temporarily deferred due to slot/scratch saturation,
    /// or `Err(e)` on a hard error.
    fn kick_one_cmd(
        &self,
        dev: &Device<Bound>,
        job: &mut ActiveJob<'drm>,
        q_inner: &mut QueueInner,
        fw: &mut FirmwareSession,
        cmd: ParsedCmd,
    ) -> Result<Option<ParsedCmd>> {
        let vm = job.queue.vm();
        match cmd {
            ParsedCmd::Compute(parsed) => {
                let mut raw_deps = [None; 2];
                let mut raw_count = 0usize;
                if let Some(d) = resolve_barrier(
                    parsed.vdm_barrier,
                    job.prior_vdm_dep,
                    &job.batch_vdm_deps,
                ) {
                    raw_deps[raw_count] = Some(d);
                    raw_count += 1;
                }
                if let Some(d) = resolve_barrier(
                    parsed.cdm_barrier,
                    job.prior_cdm_dep,
                    &job.batch_cdm_deps,
                ) {
                    raw_deps[raw_count] = Some(d);
                    raw_count += 1;
                }

                match &mut q_inner.backend {
                    QueueBackend::Scheduled(sched_q) => {
                        let prof = fw.chip().scheduled_profile().ok_or(EINVAL)?;
                        let (save_slot_idx, slot_save_area_va, slot_robustness_va) =
                            match vm.acquire_compute_save_slot(dev, prof) {
                                Ok(s) => s,
                                Err(e) if e == EBUSY => {
                                    return Ok(Some(ParsedCmd::Compute(parsed)));
                                }
                                Err(e) => return Err(e),
                            };
                        let is_rt =
                            (parsed.cmd.flags & crate::fw::compute::COMPUTE_FLAG_RT) != 0;
                        let mut lane_pool = self.slots.lane_pool().lock();
                        if is_rt {
                            if lane_pool.rt_in_flight != 0
                                || lane_pool.total_compute_in_flight != 0
                                || lane_pool.total_render_in_flight != 0
                            {
                                lane_pool.rt_draining = true;
                                drop(lane_pool);
                                vm.release_compute_save_slot(save_slot_idx);
                                return Ok(Some(ParsedCmd::Compute(parsed)));
                            }
                            lane_pool.rt_draining = false;
                        } else if lane_pool.rt_in_flight != 0 || lane_pool.rt_draining {
                            drop(lane_pool);
                            vm.release_compute_save_slot(save_slot_idx);
                            return Ok(Some(ParsedCmd::Compute(parsed)));
                        }
                        let (lane_idx, c_lane) = match lane_pool.acquire_compute_lane(
                            dev,
                            &self.slots,
                            fw,
                            job.asid,
                            job.queue.id(),
                            job.queue.priority(),
                            &mut sched_q.compute_lane_idx,
                        ) {
                            Ok(l) => l,
                            Err(e) if e == EBUSY => {
                                drop(lane_pool);
                                vm.release_compute_save_slot(save_slot_idx);
                                return Ok(Some(ParsedCmd::Compute(parsed)));
                            }
                            Err(e) => {
                                drop(lane_pool);
                                vm.release_compute_save_slot(save_slot_idx);
                                return Err(e);
                            }
                        };
                        if c_lane.ordinal >= layout::MAX_WORK_GENERATION {
                            drop(lane_pool);
                            vm.release_compute_save_slot(save_slot_idx);
                            return Err(EOVERFLOW);
                        }
                        let (slot_idx, slot) = match c_lane.acquire_slot(dev, &self.slots, fw) {
                            Ok(s) => s,
                            Err(e) if e == EBUSY => {
                                drop(lane_pool);
                                vm.release_compute_save_slot(save_slot_idx);
                                return Ok(Some(ParsedCmd::Compute(parsed)));
                            }
                            Err(e) => {
                                drop(lane_pool);
                                vm.release_compute_save_slot(save_slot_idx);
                                return Err(e);
                            }
                        };
                        let event_grid = c_lane.event_grid;
                        let uuid = c_lane.uuid;
                        let ordinal = c_lane.ordinal;
                        let wrap_reuse =
                            c_lane.local_submits >= (layout::WORK_RECORD_SLOTS as u32);
                        let inner_write = c_lane.inner_write;
                        let first_on_queue = c_lane.first_on_queue;
                        let sksm_bound = c_lane.sksm_bound;

                        let mut extra_deps = [GridDependency {
                            grid: 0,
                            milestone: 0,
                        }; 2];
                        let mut dep_count = 0usize;
                        for tok in raw_deps[..raw_count].iter().flatten() {
                            if let Some(g) = tok.as_grid() {
                                if g.grid != event_grid {
                                    extra_deps[dep_count] = g;
                                    dep_count += 1;
                                }
                            }
                        }

                        let Some(pool) = job.compute_pool else {
                            c_lane.release_slot(slot_idx);
                            drop(lane_pool);
                            vm.release_compute_save_slot(save_slot_idx);
                            return Err(EINVAL);
                        };
                        let emit_wrapper =
                            !first_on_queue && c_lane.last_support_va != pool.support_va;
                        let kicked = stage_and_kick_compute(
                            fw,
                            &self.sgx,
                            ComputeKickInput {
                                vm,
                                cmd: &parsed.cmd,
                                asid: job.asid,
                                priority: job.queue.priority(),
                                channel_idx: job.queue.channel_idx(),
                                uuid,
                                event_grid: u16::from(event_grid),
                                usc_exec_base: job.queue.usc_exec_base(),
                                pool,
                                storage: &mut c_lane.storage,
                                lane_idx,
                                save_slot_idx: Some(save_slot_idx),
                                slot_save_area_va,
                                slot_robustness_va,
                                slot,
                                slot_idx,
                                ordinal,
                                wrap_reuse,
                                inner_write,
                                first_on_queue,
                                emit_wrapper,
                                sksm_bound,
                                user_ts_start: parsed.ts_start.clone(),
                                user_ts_end: parsed.ts_end.clone(),
                                extra_deps: &extra_deps[..dep_count],
                                pinned_bos: job.pinned_bos.clone(),
                            },
                        );
                        match kicked {
                            Ok(res) => {
                                let done_dep = DepToken::Grid(GridDependency {
                                    grid: event_grid,
                                    milestone: ordinal + 1,
                                });
                                c_lane.ordinal += 1;
                                c_lane.local_submits = c_lane.local_submits.saturating_add(1);
                                c_lane.inner_write = res.new_inner_write;
                                c_lane.first_on_queue = false;
                                c_lane.last_support_va = pool.support_va;
                                c_lane.sksm_bound = true;
                                lane_pool.total_compute_in_flight += 1;
                                if is_rt {
                                    lane_pool.rt_in_flight += 1;
                                }
                                drop(lane_pool);
                                q_inner.last_compute_dep = Some(done_dep);
                                let _ = job.batch_cdm_deps.push_within_capacity(done_dep);
                                job.compute_flights
                                    .push_within_capacity(res.flight)
                                    .map_err(|_| ENOMEM)?;
                                Ok(None)
                            }
                            Err(e) if e == EBUSY || e == EAGAIN => {
                                c_lane.release_slot(slot_idx);
                                drop(lane_pool);
                                vm.release_compute_save_slot(save_slot_idx);
                                Ok(Some(ParsedCmd::Compute(parsed)))
                            }
                            Err(e) => {
                                c_lane.release_slot(slot_idx);
                                drop(lane_pool);
                                vm.release_compute_save_slot(save_slot_idx);
                                Err(e)
                            }
                        }
                    }
                    QueueBackend::Microsequence(ms_q) => {
                        let (work_slot_idx, work_slot) = match ms_q.acquire_work_slot(
                            dev,
                            &self.slots,
                            vm,
                            fw,
                            &self.sgx,
                            false,
                            false,
                        ) {
                            Ok(s) => s,
                            Err(e) if e == EBUSY => {
                                return Ok(Some(ParsedCmd::Compute(parsed)));
                            }
                            Err(e) => return Err(e),
                        };
                        let mut dep_slice = [DepToken::Grid(GridDependency {
                            grid: 0,
                            milestone: 0,
                        }); 2];
                        let mut dep_n = 0usize;
                        for tok in raw_deps[..raw_count].iter().flatten() {
                            dep_slice[dep_n] = *tok;
                            dep_n += 1;
                        }
                        let kicked = stage_and_kick_microseq_compute(
                            fw,
                            ms_q,
                            MicroseqComputeKickInput {
                                dev,
                                vm,
                                compute_pool: job.compute_pool,
                                cmd: &parsed.cmd,
                                attachments: &parsed.attachments,
                                asid: job.asid,
                                channel_idx: job.queue.channel_idx(),
                                usc_exec_base: job.queue.usc_exec_base(),
                                deps: &dep_slice[..dep_n],
                                user_ts_start: parsed.ts_start,
                                user_ts_end: parsed.ts_end,
                                work_slot,
                                work_slot_idx,
                                pinned_bos: job.pinned_bos.clone(),
                            },
                        );
                        match kicked {
                            Ok((fl, done_dep)) => {
                                q_inner.last_compute_dep = Some(done_dep);
                                let _ = job.batch_cdm_deps.push_within_capacity(done_dep);
                                job.microseq_flights
                                    .push_within_capacity(fl)
                                    .map_err(|_| ENOMEM)?;
                                Ok(None)
                            }
                            Err(e) => {
                                ms_q.release_work_slot_unused(work_slot_idx, false);
                                Err(e)
                            }
                        }
                    }
                }
            }
            ParsedCmd::RenderL2Flush { vdm_barrier } => {
                let vdm_dep =
                    resolve_barrier(vdm_barrier, job.prior_vdm_dep, &job.batch_vdm_deps);
                if let QueueBackend::Scheduled(sched_q) = &mut q_inner.backend {
                    let prof = fw.chip().scheduled_profile().ok_or(EINVAL)?;
                    let (_, _, cdm_flush_va) = vm.ensure_compute_scratch(dev, prof)?;
                    let (save_slot_idx, slot_save_area_va, slot_robustness_va) =
                        match vm.acquire_compute_save_slot(dev, prof) {
                            Ok(s) => s,
                            Err(e) if e == EBUSY => {
                                return Ok(Some(ParsedCmd::RenderL2Flush { vdm_barrier }));
                            }
                            Err(e) => return Err(e),
                        };
                    let mut lane_pool = self.slots.lane_pool().lock();
                    if lane_pool.rt_in_flight != 0 || lane_pool.rt_draining {
                        drop(lane_pool);
                        vm.release_compute_save_slot(save_slot_idx);
                        return Ok(Some(ParsedCmd::RenderL2Flush { vdm_barrier }));
                    }
                    let (lane_idx, c_lane) = match lane_pool.acquire_compute_lane(
                        dev,
                        &self.slots,
                        fw,
                        job.asid,
                        job.queue.id(),
                        job.queue.priority(),
                        &mut sched_q.compute_lane_idx,
                    ) {
                        Ok(l) => l,
                        Err(e) if e == EBUSY => {
                            drop(lane_pool);
                            vm.release_compute_save_slot(save_slot_idx);
                            return Ok(Some(ParsedCmd::RenderL2Flush { vdm_barrier }));
                        }
                        Err(e) => {
                            drop(lane_pool);
                            vm.release_compute_save_slot(save_slot_idx);
                            return Err(e);
                        }
                    };
                    if c_lane.ordinal >= layout::MAX_WORK_GENERATION {
                        drop(lane_pool);
                        vm.release_compute_save_slot(save_slot_idx);
                        return Err(EOVERFLOW);
                    }
                    let (slot_idx, slot) = match c_lane.acquire_slot(dev, &self.slots, fw) {
                        Ok(s) => s,
                        Err(e) if e == EBUSY => {
                            drop(lane_pool);
                            vm.release_compute_save_slot(save_slot_idx);
                            return Ok(Some(ParsedCmd::RenderL2Flush { vdm_barrier }));
                        }
                        Err(e) => {
                            drop(lane_pool);
                            vm.release_compute_save_slot(save_slot_idx);
                            return Err(e);
                        }
                    };
                    let event_grid = c_lane.event_grid;
                    let uuid = c_lane.uuid;
                    let ordinal = c_lane.ordinal;
                    let wrap_reuse =
                        c_lane.local_submits >= (layout::WORK_RECORD_SLOTS as u32);
                    let inner_write = c_lane.inner_write;
                    let first_on_queue = c_lane.first_on_queue;
                    let sksm_bound = c_lane.sksm_bound;

                    let mut extra_deps = [GridDependency {
                        grid: 0,
                        milestone: 0,
                    }; 1];
                    let mut dep_count = 0usize;
                    if let Some(g) = vdm_dep.and_then(|t| t.as_grid()) {
                        if g.grid != event_grid {
                            extra_deps[0] = g;
                            dep_count = 1;
                        }
                    }

                    let Some(pool) = job.compute_pool else {
                        c_lane.release_slot(slot_idx);
                        drop(lane_pool);
                        vm.release_compute_save_slot(save_slot_idx);
                        return Err(EINVAL);
                    };
                    // SAFETY: All-zero `drm_asahi_cmd_compute` is valid; only the
                    // kernel-owned 12-byte CDM barrier/terminate stream range is set.
                    let mut flush_cmd: uapi::drm_asahi_cmd_compute =
                        unsafe { core::mem::zeroed() };
                    flush_cmd.cdm_ctrl_stream_base = cdm_flush_va;
                    flush_cmd.cdm_ctrl_stream_end = cdm_flush_va + 12;

                    let emit_wrapper =
                        !first_on_queue && c_lane.last_support_va != pool.support_va;
                    let kicked = stage_and_kick_compute(
                        fw,
                        &self.sgx,
                        ComputeKickInput {
                            vm,
                            cmd: &flush_cmd,
                            asid: job.asid,
                            priority: job.queue.priority(),
                            channel_idx: job.queue.channel_idx(),
                            uuid,
                            event_grid: u16::from(event_grid),
                            usc_exec_base: job.queue.usc_exec_base(),
                            pool,
                            storage: &mut c_lane.storage,
                            lane_idx,
                            save_slot_idx: Some(save_slot_idx),
                            slot_save_area_va,
                            slot_robustness_va,
                            slot,
                            slot_idx,
                            ordinal,
                            wrap_reuse,
                            inner_write,
                            first_on_queue,
                            emit_wrapper,
                            sksm_bound,
                            user_ts_start: None,
                            user_ts_end: None,
                            extra_deps: &extra_deps[..dep_count],
                            pinned_bos: job.pinned_bos.clone(),
                        },
                    );
                    match kicked {
                        Ok(res) => {
                            let done_dep = DepToken::Grid(GridDependency {
                                grid: event_grid,
                                milestone: ordinal + 1,
                            });
                            c_lane.ordinal += 1;
                            c_lane.local_submits = c_lane.local_submits.saturating_add(1);
                            c_lane.inner_write = res.new_inner_write;
                            c_lane.first_on_queue = false;
                            c_lane.last_support_va = pool.support_va;
                            c_lane.sksm_bound = true;
                            lane_pool.total_compute_in_flight += 1;
                            drop(lane_pool);
                            q_inner.last_compute_dep = Some(done_dep);
                            job.compute_flights
                                .push_within_capacity(res.flight)
                                .map_err(|_| ENOMEM)?;
                            Ok(None)
                        }
                        Err(e) if e == EBUSY || e == EAGAIN => {
                            c_lane.release_slot(slot_idx);
                            drop(lane_pool);
                            vm.release_compute_save_slot(save_slot_idx);
                            Ok(Some(ParsedCmd::RenderL2Flush { vdm_barrier }))
                        }
                        Err(e) => {
                            c_lane.release_slot(slot_idx);
                            drop(lane_pool);
                            vm.release_compute_save_slot(save_slot_idx);
                            Err(e)
                        }
                    }
                } else {
                    Ok(None)
                }
            }
            ParsedCmd::Render(parsed) => {
                let vdm_dep = resolve_barrier(
                    parsed.vdm_barrier,
                    job.prior_vdm_dep,
                    &job.batch_vdm_deps,
                );
                let cdm_dep = resolve_barrier(
                    parsed.cdm_barrier,
                    job.prior_cdm_dep,
                    &job.batch_cdm_deps,
                );

                match &mut q_inner.backend {
                    QueueBackend::Scheduled(sched_q) => {
                        let mut lane_pool = self.slots.lane_pool().lock();
                        if lane_pool.rt_in_flight != 0 || lane_pool.rt_draining {
                            return Ok(Some(ParsedCmd::Render(parsed)));
                        }
                        let (lane_idx, r_lane) = match lane_pool.acquire_render_lane(
                            dev,
                            &self.slots,
                            fw,
                            job.queue.id(),
                            job.queue.priority(),
                            &mut sched_q.render_lane_idx,
                        ) {
                            Ok(l) => l,
                            Err(e) if e == EBUSY => {
                                return Ok(Some(ParsedCmd::Render(parsed)));
                            }
                            Err(e) => return Err(e),
                        };
                        if r_lane.ordinal >= layout::MAX_WORK_GENERATION {
                            return Err(EOVERFLOW);
                        }
                        let (slot_idx, slot) = match r_lane.acquire_slot(dev, &self.slots, fw) {
                            Ok(s) => s,
                            Err(e) if e == EBUSY => return Ok(Some(ParsedCmd::Render(parsed))),
                            Err(e) => return Err(e),
                        };
                        let ordinal = r_lane.ordinal;
                        let wrap_reuse =
                            r_lane.local_submits >= (layout::WORK_RECORD_SLOTS as u32);
                        let ta_inner_write = r_lane.ta_inner_write;
                        let fr_inner_write = r_lane.fr_inner_write;
                        let first_on_queue = r_lane.first_on_queue;
                        let sksm_bound = r_lane.sksm_bound;
                        let ta_grid = r_lane.ta_grid;
                        let fr_grid = r_lane.fr_grid;
                        let ta_channel_idx = crate::fw::proto::ChannelIndex::for_work(
                            job.queue.priority(),
                            crate::fw::proto::Stage::Tiling,
                        );
                        let fr_channel_idx = crate::fw::proto::ChannelIndex::for_work(
                            job.queue.priority(),
                            crate::fw::proto::Stage::Fragment,
                        );

                        let mut ta_deps = [GridDependency {
                            grid: 0,
                            milestone: 0,
                        }; 2];
                        let mut ta_dep_count = 0usize;
                        let mut fr_deps = [GridDependency {
                            grid: 0,
                            milestone: 0,
                        }; 2];
                        let mut fr_dep_count = 0usize;

                        let vdm_on_fr =
                            (parsed.cmd.flags & RENDER_FLAG_VDM_BARRIER_FRAGMENT) != 0;
                        if let Some(d) = vdm_dep.and_then(DepToken::as_grid) {
                            if vdm_on_fr {
                                fr_deps[fr_dep_count] = d;
                                fr_dep_count += 1;
                            } else {
                                ta_deps[ta_dep_count] = d;
                                ta_dep_count += 1;
                            }
                        }
                        if let Some(d) = cdm_dep.and_then(DepToken::as_grid) {
                            ta_deps[ta_dep_count] = d;
                            ta_dep_count += 1;
                        }

                        let Some(pools_arc) = job.render_pools.as_ref() else {
                            r_lane.release_slot(slot_idx);
                            return Err(EINVAL);
                        };
                        let mut pools = pools_arc.lock();
                        let mesh_payload_va = if (parsed.cmd.flags
                            & uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NATIVE_MESH)
                            != 0
                        {
                            let spec = fw.chip().scheduled_profile().and_then(|p| p.native_mesh);
                            match spec.map(|s| pools.mesh_payload_va(dev, vm, ta_grid, s)) {
                                Some(Ok(va)) => Some(va),
                                Some(Err(e)) => {
                                    drop(pools);
                                    r_lane.release_slot(slot_idx);
                                    return Err(e);
                                }
                                None => {
                                    drop(pools);
                                    r_lane.release_slot(slot_idx);
                                    return Err(EINVAL);
                                }
                            }
                        } else {
                            None
                        };

                        job.last_render_cmd = Some((ordinal, parsed.cmd));
                        let kicked = stage_and_kick_render(
                            fw,
                            &self.sgx,
                            RenderKickInput {
                                vm,
                                pools: &mut pools,
                                cmd: &parsed.cmd,
                                fragment_attachment_count: parsed.fragment_attachment_count,
                                asid: job.asid,
                                priority: job.queue.priority(),
                                ta_channel_idx,
                                fr_channel_idx,
                                ta_grid,
                                fr_grid,
                                usc_exec_base: job.queue.usc_exec_base(),
                                storage: &mut r_lane.storage,
                                lane_idx,
                                slot,
                                slot_idx,
                                ordinal,
                                wrap_reuse,
                                ta_inner_write,
                                fr_inner_write,
                                first_on_queue,
                                sksm_bound,
                                ta_extra_deps: &ta_deps[..ta_dep_count],
                                fr_extra_deps: &fr_deps[..fr_dep_count],
                                user_ts_vtx_start: parsed.ts_vtx_start.clone(),
                                user_ts_vtx_end: parsed.ts_vtx_end.clone(),
                                user_ts_frag_start: parsed.ts_frag_start.clone(),
                                user_ts_frag_end: parsed.ts_frag_end.clone(),
                                pinned_bos: job.pinned_bos.clone(),
                                mesh_payload_va,
                            },
                        );
                        drop(pools);
                        match kicked {
                            Ok(res) => {
                                let done_dep = DepToken::Grid(GridDependency {
                                    grid: fr_grid,
                                    milestone: ordinal + 1,
                                });
                                r_lane.ordinal += 1;
                                r_lane.local_submits = r_lane.local_submits.saturating_add(1);
                                r_lane.ta_inner_write = res.new_ta_inner_write;
                                r_lane.fr_inner_write = res.new_fr_inner_write;
                                r_lane.first_on_queue = false;
                                r_lane.sksm_bound = true;
                                lane_pool.total_render_in_flight += 1;
                                q_inner.last_render_dep = Some(done_dep);
                                let _ = job.batch_vdm_deps.push_within_capacity(done_dep);
                                job.render_flights
                                    .push_within_capacity(res.flight)
                                    .map_err(|_| ENOMEM)?;
                                Ok(None)
                            }
                            Err(e) if e == EAGAIN || e == EBUSY => {
                                r_lane.release_slot(slot_idx);
                                Ok(Some(ParsedCmd::Render(parsed)))
                            }
                            Err(e) => {
                                r_lane.release_slot(slot_idx);
                                Err(e)
                            }
                        }
                    }
                    QueueBackend::Microsequence(ms_q) => {
                        let Some(pools_arc) = job.render_pools.as_ref() else {
                            return Err(EINVAL);
                        };
                        // Serialize the VM's one-time `InitBM` across all sibling
                        // queues on the same VM until `InitBM` actually retires.
                        let need_exclusive = {
                            let pools = pools_arc.lock();
                            let tvb = pools.tvb()?;
                            if !tvb.initialized && tvb.init_in_flight {
                                return Ok(Some(ParsedCmd::Render(parsed)));
                            }
                            !tvb.initialized
                        };
                        let (work_slot_idx, work_slot) = match ms_q.acquire_work_slot(
                            dev,
                            &self.slots,
                            vm,
                            fw,
                            &self.sgx,
                            true,
                            need_exclusive,
                        ) {
                            Ok(s) => s,
                            Err(e) if e == EBUSY => {
                                return Ok(Some(ParsedCmd::Render(parsed)));
                            }
                            Err(e) => return Err(e),
                        };
                        let mut pools = pools_arc.lock();
                        let mut ta_deps = [DepToken::Grid(GridDependency {
                            grid: 0,
                            milestone: 0,
                        }); 2];
                        let mut ta_n = 0usize;
                        let mut fr_deps = [DepToken::Grid(GridDependency {
                            grid: 0,
                            milestone: 0,
                        }); 2];
                        let mut fr_n = 0usize;
                        let vdm_on_fr =
                            (parsed.cmd.flags & RENDER_FLAG_VDM_BARRIER_FRAGMENT) != 0;
                        if let Some(d) = vdm_dep {
                            if vdm_on_fr {
                                fr_deps[fr_n] = d;
                                fr_n += 1;
                            } else {
                                ta_deps[ta_n] = d;
                                ta_n += 1;
                            }
                        }
                        if let Some(d) = cdm_dep {
                            ta_deps[ta_n] = d;
                            ta_n += 1;
                        }
                        let ta_ch = ChannelIndex::for_work(job.queue.priority(), Stage::Tiling);
                        let fr_ch =
                            ChannelIndex::for_work(job.queue.priority(), Stage::Fragment);
                        let mesh_payload_va = if (parsed.cmd.flags
                            & uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NATIVE_MESH)
                            != 0
                        {
                            let spec = fw
                                .chip()
                                .microseq_profile()
                                .and_then(|p| p.native_mesh)
                                .ok_or(EOPNOTSUPP)?;
                            match pools.mesh_payload_va(dev, vm, ms_q.ta.event_slot as u8, spec) {
                                Ok(va) => Some(va),
                                Err(e) => {
                                    drop(pools);
                                    ms_q.release_work_slot_unused(work_slot_idx, true);
                                    return Err(e);
                                }
                            }
                        } else {
                            None
                        };
                        job.last_render_cmd = Some((ms_q.ta.ordinal, parsed.cmd));
                        let (fl, done_dep) = match stage_and_kick_microseq_render(
                            fw,
                            ms_q,
                            MicroseqRenderKickInput {
                                vm,
                                pools: &mut pools,
                                cmd: &parsed.cmd,
                                vtx_attachments: &parsed.vtx_attachments,
                                frag_attachments: &parsed.frag_attachments,
                                asid: job.asid,
                                ta_channel_idx: ta_ch,
                                fr_channel_idx: fr_ch,
                                usc_exec_base: job.queue.usc_exec_base(),
                                ta_deps: &ta_deps[..ta_n],
                                fr_deps: &fr_deps[..fr_n],
                                user_ts_vtx_start: parsed.ts_vtx_start.clone(),
                                user_ts_vtx_end: parsed.ts_vtx_end.clone(),
                                user_ts_frag_start: parsed.ts_frag_start.clone(),
                                user_ts_frag_end: parsed.ts_frag_end.clone(),
                                work_slot,
                                work_slot_idx,
                                pinned_bos: job.pinned_bos.clone(),
                                mesh_payload_va,
                            },
                        ) {
                            Ok(r) => r,
                            Err(e) if e == EAGAIN || e == EBUSY => {
                                drop(pools);
                                ms_q.release_work_slot_unused(work_slot_idx, true);
                                return Ok(Some(ParsedCmd::Render(parsed)));
                            }
                            Err(e) => {
                                drop(pools);
                                ms_q.release_work_slot_unused(work_slot_idx, true);
                                return Err(e);
                            }
                        };
                        drop(pools);
                        q_inner.last_render_dep = Some(done_dep);
                        let _ = job.batch_vdm_deps.push_within_capacity(done_dep);
                        job.microseq_flights
                            .push_within_capacity(fl)
                            .map_err(|_| ENOMEM)?;
                        Ok(None)
                    }
                }
            }
        }
    }

    /// Drain all pending firmware RX reports once per wakeup pass and dispatch
    /// `TvbGrowth` / `TvbOutOfMemory` notifications to the matching active VM.
    fn drain_and_dispatch_rx(
        fw: &mut FirmwareSession,
        sgx_io: &SgxIoMem<'_>,
        active: &mut [ActiveJob<'drm>],
    ) -> Result<bool> {
        let mut pending: [Option<RxReport>; 64] = [None; 64];
        let mut count = 0usize;
        for report in fw.take_pending_work_reports().into_iter() {
            if count < pending.len() {
                pending[count] = Some(report);
                count += 1;
            } else {
                fw.requeue_pending_work_report(report);
            }
        }
        let rx_stats = {
            let mut handler = |report: RxReport| -> Result<bool> {
                if matches!(
                    report,
                    RxReport::TvbGrowth(_)
                        | RxReport::TvbOutOfMemory(_)
                        | RxReport::Timeout { .. }
                ) {
                    if count < pending.len() {
                        pending[count] = Some(report);
                        count += 1;
                        return Ok(true);
                    }
                    return Ok(false);
                }
                Ok(true)
            };
            fw.drain_rx_with_handler(&mut handler)?
        };
        let any_rx = rx_stats.progress_reports > 0 || rx_stats.work_events > 0 || count > 0;

        if count == 0 {
            return Ok(any_rx);
        }

        let render_ctrl_waits_rx = fw
            .chip()
            .scheduled_profile()
            .map_or(false, |p| p.render_ctrl_waits_rx);
        let oom_echoes_cookie = match fw.chip().tvb {
            TvbSpec::Compact(c) => c.oom_echoes_cookie,
            TvbSpec::BufferManager { .. } => false,
        };
        let sgx_opt = fw
            .chip()
            .microseq_profile()
            .is_some_and(|p| p.uses_sgx_mmio_cursors)
            .then_some(sgx_io);

        for report in pending[..count].iter().flatten() {
            match report {
                RxReport::TvbGrowth(req) => {
                    let mut matched = false;
                    for job in active.iter_mut() {
                        if u32::from(job.asid) != req.asid {
                            continue;
                        }
                        if let Some(ref pools_arc) = job.render_pools {
                            let mut pools = pools_arc.lock();
                            if pools.tvb.as_ref().is_some_and(|t| t.pb_slot == req.pb_slot) {
                                if let Some(ref mut tvb) = pools.tvb {
                                match tvb.grow_mid_render_with_sgx(
                                    job.queue.vm(),
                                    job.asid,
                                    fw,
                                    sgx_opt,
                                    req,
                                ) {
                                    Ok(true) => {
                                        matched = true;
                                        break;
                                    }
                                    Ok(false) => {}
                                    Err(e) => {
                                        pr_err!(
                                            "gravity: TvbGrowth failed ({:?}) asid={} pb={} tok={}\n",
                                            e,
                                            req.asid,
                                            req.pb_slot,
                                            req.token
                                        );
                                        job.remaining_cmds.clear();
                                        if job.pending_error.is_none() {
                                            job.pending_error = Some(e);
                                        }
                                        job.any_oom = true;
                                        matched = true;
                                        break;
                                    }
                                }
                                }
                            }
                        }
                    }
                    if !matched {
                        pr_err!(
                            "gravity: unmatched TvbGrowth req asid={} pb={} tok={}\n",
                            req.asid,
                            req.pb_slot,
                            req.token
                        );
                    }
                }
                RxReport::TvbOutOfMemory(oom) => {
                    for job in active.iter_mut() {
                        if u32::from(job.asid) != oom.asid {
                            continue;
                        }
                        for fl in job.render_flights.iter_mut() {
                            if u32::from(fl.event_grid_ta) == oom.event_grid
                                || u32::from(fl.event_grid_fr) == oom.event_grid
                            {
                                fl.oom_reported = true;
                            }
                        }
                        job.any_oom = true;
                    }
                    if let Ok(reply) = oom.build_reply_for_spec(oom_echoes_cookie) {
                        let _ = fw.send_control_sync_with_sgx(
                            sgx_opt,
                            reply.as_bytes(),
                            render_ctrl_waits_rx,
                        );
                    }
                }
                RxReport::Timeout {
                    asid,
                    event_grid,
                    ..
                } => {
                    for job in active.iter() {
                        if u32::from(job.asid) != *asid {
                            continue;
                        }
                        if job.render_flights.iter().any(|fl| {
                            u32::from(fl.event_grid_ta) == *event_grid
                                || u32::from(fl.event_grid_fr) == *event_grid
                        }) || job
                            .compute_flights
                            .iter()
                            .any(|cf| u32::from(cf.event_grid) == *event_grid)
                        {
                            pr_err!(
                                "gravity: firmware timeout on active job={} vm={} asid={} grid={}\n",
                                job.job_id,
                                job.queue.vm().id(),
                                job.asid,
                                event_grid,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(any_rx)
    }

    /// IRQ-driven completion pass executed on `system_highpri_wq`.
    ///
    /// Drains RX once, polls all in-flight compute and render flights across
    /// every active job, releases retired work/scratch slots, kicks any pending
    /// deferred commands, and completes finished `JobQueue` fences off-lock.
    fn poll_active_jobs(&self) {
        // Bounded off-lock microsecond coalesce schedule: when an ASC Notify IRQ
        // fires slightly ahead of ring quiescence or secondary-ASC phase writeback,
        // re-checking after 10-40 us catches completion immediately instead of
        // sleeping on a 1-2 ms jiffy timer (zero spin when idle or running long jobs).
        const COALESCE_DELAYS_US: [i64; 6] = [10, 15, 20, 25, 30, 40];
        let mut coalesce_step = 0usize;

        loop {
            let (
                still_active,
                any_completed_not_quiescent,
                any_near_complete,
                irq_or_rx_progress,
                any_finished,
                timed_out,
                seq_before,
            ) = self.poll_active_jobs_once();
            if timed_out {
                self.handle_timeout();
                return;
            }
            if !still_active {
                return;
            }
            if self.notify_hub.seq() != seq_before {
                // Another Notify IRQ arrived while we were polling/finalizing:
                // immediately run another pass (bounded to avoid starvation).
                if coalesce_step < COALESCE_DELAYS_US.len() {
                    coalesce_step += 1;
                    continue;
                }
                self.schedule_poll_now();
                return;
            }
            if (any_completed_not_quiescent
                || any_near_complete
                || (irq_or_rx_progress && !any_finished))
                && coalesce_step < COALESCE_DELAYS_US.len()
            {
                let delay_us = COALESCE_DELAYS_US[coalesce_step];
                coalesce_step += 1;
                fsleep(Delta::from_micros(delay_us));
                continue;
            }
            if any_completed_not_quiescent || any_near_complete {
                self.schedule_poll_fallback(1);
            } else {
                self.schedule_poll_fallback(msecs_to_jiffies(2) as usize);
            }
            return;
        }
    }

    fn poll_active_jobs_once(&self) -> (bool, bool, bool, bool, bool, bool, u64) {
        let mut st = self.state.lock();
        if st.stopped || st.active.is_empty() {
            return (
                false,
                false,
                false,
                false,
                false,
                false,
                self.notify_hub.seq(),
            );
        }

        let seq_before = self.notify_hub.seq();
        let mut any_completed_not_quiescent = false;
        let mut any_near_complete = false;
        let mut any_rx_progress = false;
        let mut any_slot_freed = false;

        // Reuse pre-reserved scratch buffers from `CompletionState` so
        // slot/job retirement and quarantining are strictly OOM-infallible.
        let mut retired_cl_slots = core::mem::replace(&mut st.retired_cl_slots, KVec::new());
        let mut retired_rd_slots = core::mem::replace(&mut st.retired_rd_slots, KVec::new());
        let mut retired_ms_slots = core::mem::replace(&mut st.retired_ms_slots, KVec::new());
        let mut retired_scratch = core::mem::replace(&mut st.retired_scratch, KVec::new());
        let mut job_errors = core::mem::replace(&mut st.job_errors, KVec::new());
        let mut blocked_queues = core::mem::replace(&mut st.blocked_queues, KVec::new());
        let mut progressed_queues = core::mem::replace(&mut st.progressed_queues, KVec::new());
        let mut progressed_render_vms =
            core::mem::replace(&mut st.progressed_render_vms, KVec::new());
        retired_cl_slots.clear();
        retired_rd_slots.clear();
        retired_ms_slots.clear();
        retired_scratch.clear();
        job_errors.clear();
        blocked_queues.clear();
        progressed_queues.clear();
        progressed_render_vms.clear();

        {
            let mut fw = self.firmware.lock();
            if fw.has_crashed() {
                for job in st.active.iter() {
                    let _ = job_errors.push_within_capacity((job.job_id, EIO));
                }
            } else {
                match Self::drain_and_dispatch_rx(&mut fw, &self.sgx, &mut st.active) {
                    Err(e) => {
                        for job in st.active.iter() {
                            let _ = job_errors.push_within_capacity((job.job_id, e));
                        }
                    }
                    Ok(rx_prog) => {
                        any_rx_progress = rx_prog;
                for job in st.active.iter_mut() {
                    let mut failed_err: Option<Error> = None;
                    let job_id = job.job_id;
                    let qid = job.queue.id();
                    let vm_id = job.queue.vm().id();

                    // 1. Poll all in-flight scheduled compute commands.
                    let mut i = 0usize;
                    while i < job.compute_flights.len() {
                        let was_completed = job.compute_flights[i].completed;
                        match poll_compute_flight_no_rx(&mut fw, &mut job.compute_flights[i]) {
                            Ok(true) => {
                                if let Ok(fl) = job.compute_flights.remove(i) {
                                    let save_rel = fl
                                        .save_slot_idx
                                        .map(|s| (job.queue.vm().clone(), s));
                                    let _ = retired_cl_slots.push_within_capacity((
                                        fl.lane_idx,
                                        fl.slot_idx,
                                        fl.is_rt,
                                        save_rel,
                                    ));
                                    record_queue_progress(&mut progressed_queues, qid, job_id);
                                    any_slot_freed = true;
                                }
                            }
                            Ok(false) => {
                                if job.compute_flights[i].completed {
                                    if !was_completed {
                                        record_queue_progress(&mut progressed_queues, qid, job_id);
                                    }
                                    any_completed_not_quiescent = true;
                                }
                                if job.compute_flights[i].near_complete {
                                    any_near_complete = true;
                                }
                                i += 1;
                            }
                            Err(e) => {
                                failed_err = Some(e);
                                break;
                            }
                        }
                    }

                    // 2. Poll all in-flight scheduled render commands.
                    if failed_err.is_none() {
                        let mut j = 0usize;
                        while j < job.render_flights.len() {
                            let was_completed = job.render_flights[j].completed;
                            match poll_render_flight_no_rx(&mut fw, &mut job.render_flights[j]) {
                                Ok(true) => {
                                    if let Ok(fl) = job.render_flights.remove(j) {
                                        if fl.oom_reported {
                                            job.any_oom = true;
                                        }
                                        let _ = retired_rd_slots
                                            .push_within_capacity((fl.lane_idx, fl.slot_idx));
                                        if let Some(ref pools_arc) = job.render_pools {
                                            let _ = retired_scratch.push_within_capacity(
                                                RetiredScratchEntry {
                                                    pools: pools_arc.clone(),
                                                    ring_va: fl.scratch_ring_va,
                                                    slot_idx: fl.scratch_slot_idx,
                                                    tvb_scene_idx: fl.tvb_scene_idx,
                                                    tvb_pool_a_idx: fl.tvb_pool_a_idx,
                                                    mark_tvb_init: false,
                                                },
                                            );
                                        }
                                        record_queue_progress(&mut progressed_queues, qid, job_id);
                                        push_unique_u32(&mut progressed_render_vms, vm_id);
                                        any_slot_freed = true;
                                    }
                                }
                                Ok(false) => {
                                    if job.render_flights[j].completed {
                                        if !was_completed {
                                            record_queue_progress(
                                                &mut progressed_queues,
                                                qid,
                                                job_id,
                                            );
                                        }
                                        any_completed_not_quiescent = true;
                                    }
                                    if job.render_flights[j].near_complete {
                                        any_near_complete = true;
                                    }
                                    j += 1;
                                }
                                Err(e) => {
                                    failed_err = Some(e);
                                    break;
                                }
                            }
                        }
                    }

                    // 3. Poll all in-flight microsequence commands (M1/M2 & Base M4).
                    if failed_err.is_none() {
                        let mut k = 0usize;
                        while k < job.microseq_flights.len() {
                            let was_completed = job.microseq_flights[k].completed;
                            match poll_microseq_flight(&mut fw, &mut job.microseq_flights[k]) {
                                Ok(true) => {
                                    if let Ok(done_fl) = job.microseq_flights.remove(k) {
                                        if done_fl.scratch_ring_va != 0
                                            || done_fl.tvb_scene_idx.is_some()
                                            || done_fl.is_init_bm
                                        {
                                            if let Some(ref pools_arc) = job.render_pools {
                                                let _ = retired_scratch.push_within_capacity(
                                                    RetiredScratchEntry {
                                                        pools: pools_arc.clone(),
                                                        ring_va: done_fl.scratch_ring_va,
                                                        slot_idx: done_fl.scratch_slot_idx,
                                                        tvb_scene_idx: done_fl.tvb_scene_idx,
                                                        tvb_pool_a_idx: None,
                                                        mark_tvb_init: done_fl.is_init_bm,
                                                    },
                                                );
                                            }
                                        }
                                        let _ = retired_ms_slots.push_within_capacity((
                                            job.queue.clone_arc(),
                                            done_fl.work_slot_idx,
                                            done_fl.is_render,
                                        ));
                                        record_queue_progress(&mut progressed_queues, qid, job_id);
                                        if done_fl.is_render {
                                            push_unique_u32(&mut progressed_render_vms, vm_id);
                                        }
                                        any_slot_freed = true;
                                    }
                                }
                                Ok(false) => {
                                    if job.microseq_flights[k].completed {
                                        if !was_completed {
                                            record_queue_progress(
                                                &mut progressed_queues,
                                                qid,
                                                job_id,
                                            );
                                        }
                                        any_completed_not_quiescent = true;
                                    }
                                    k += 1;
                                }
                                Err(e) => {
                                    failed_err = Some(e);
                                    break;
                                }
                            }
                        }
                    }

                    if let Some(e) = failed_err {
                        let _ = job_errors.push_within_capacity((job_id, e));
                    }
                }
                    }
                }
            }
        } // `firmware.lock()` released here before touching `queue.inner` or `render_pools`.

        // Release retired scratch/TVB slots, mark retired `InitBM` pools ready,
        // and release queue work slots.
        while let Some(ret) = retired_scratch.pop() {
            let mut pools = ret.pools.lock();
            if ret.ring_va != 0 {
                pools.release_scratch(ret.ring_va, ret.slot_idx);
            }
            if let Some(ref mut tvb) = pools.tvb {
                if let Some(sidx) = ret.tvb_scene_idx {
                    tvb.release_scene_slot(usize::from(sidx));
                }
                if let Some(pidx) = ret.tvb_pool_a_idx {
                    tvb.release_pool_a_slot(usize::from(pidx));
                }
                if ret.mark_tvb_init {
                    tvb.init_in_flight = false;
                    tvb.initialized = true;
                }
            }
        }
        if !retired_cl_slots.is_empty() || !retired_rd_slots.is_empty() {
            let mut lane_pool = self.slots.lane_pool().lock();
            while let Some((lane_idx, slot_idx, is_rt, save_rel)) = retired_cl_slots.pop() {
                lane_pool.release_compute_slot(lane_idx, slot_idx, is_rt);
                if let Some((vm, sidx)) = save_rel {
                    vm.release_compute_save_slot(sidx);
                }
            }
            while let Some((lane_idx, slot_idx)) = retired_rd_slots.pop() {
                lane_pool.release_render_slot(lane_idx, slot_idx);
            }
        }
        while let Some((queue, slot_idx, is_render)) = retired_ms_slots.pop() {
            let mut q_inner = queue.lock_inner();
            if let QueueBackend::Microsequence(ref mut ms_q) = q_inner.backend {
                ms_q.release_work_slot(slot_idx, is_render);
            }
        }

        // Kick any remaining commands or retry EBUSY-deferred microseq flushes in
        // strict per-queue FIFO order.
        let any_pending_cmds = st
            .active
            .iter()
            .any(|j| !j.remaining_cmds.is_empty() || j.has_pending_ms_flush);
        if any_slot_freed || !job_errors.is_empty() || any_pending_cmds {
            let dev = self.pdev.as_ref();
                    {
            let mut lp = self.slots.lane_pool().lock();
            if lp.rt_in_flight == 0 {
                let any_rt_waiting = st.active.iter().any(|j| {
                    j.remaining_cmds.last().is_some_and(|c| {
                        matches!(
                            c,
                            ParsedCmd::Compute(cp)
                                if (cp.cmd.flags & crate::fw::compute::COMPUTE_FLAG_RT) != 0
                        )
                    })
                });
                if lp.rt_yield_once {
                    lp.rt_yield_once = false;
                    lp.rt_draining = false;
                } else {
                    lp.rt_draining = any_rt_waiting;
                }
            }
        }
        for job in st.active.iter_mut() {
                let job_id = job.job_id;
                if job_errors.iter().any(|&(id, _)| id == job_id) {
                    continue;
                }
                let qid = job.queue.id();
                if job.has_pending_host_ts() {
                    push_unique_u32(&mut blocked_queues, qid);
                    continue;
                }
                if job.remaining_cmds.is_empty() {
                    if job.has_pending_ms_flush || !job.microseq_flights.is_empty() {
                        let mut q_inner = job.queue.lock_inner();
                        if let QueueBackend::Microsequence(ref mut ms_q) = q_inner.backend {
                            if ms_q.has_pending_flush() {
                                let mut fw = self.firmware.lock();
                                match ms_q.flush_staged(&mut fw, &self.sgx, job.queue.priority()) {
                                    Ok(()) => {
                                        job.has_pending_ms_flush = false;
                                        record_queue_progress(&mut progressed_queues, qid, job_id);
                                    }
                                    Err(e) if e == EBUSY => {
                                        job.has_pending_ms_flush = true;
                                    }
                                    Err(e) => {
                                        job.has_pending_ms_flush = false;
                                        if job.pending_error.is_none() {
                                            job.pending_error = Some(e);
                                        }
                                    }
                                }
                            } else {
                                job.has_pending_ms_flush = false;
                            }
                        }
                    }
                    continue;
                }
                if blocked_queues.iter().any(|&b| b == qid) {
                    continue;
                }
                let rem_before = job.remaining_cmds.len();
                if let Err(e) = self.kick_ready_cmds_for_job(dev, job) {
                    job.remaining_cmds.clear();
                    if job.has_active_flights() {
                        if job.pending_error.is_none() {
                            job.pending_error = Some(e);
                        }
                    } else {
                        let _ = job_errors.push_within_capacity((job_id, e));
                    }
                } else {
                    if job.remaining_cmds.len() != rem_before {
                        record_queue_progress(&mut progressed_queues, qid, job_id);
                    }
                    if !job.remaining_cmds.is_empty() || job.has_pending_host_ts() {
                        push_unique_u32(&mut blocked_queues, qid);
                    }
                }
            }
        }

        // Extract finished or failed jobs in strict per-queue FIFO order to
        // finalize off ALL locks. Because `JobQueue::complete_jobs_up_to_seqno*`
        // completes every running job on that queue up to `seqno`, we MUST NOT
        // extract a later job on queue `Q` while an earlier job on `Q` is still
        // in `st.active`.
        //
        // Security invariant (S3): any job failing while hardware flights are still
        // active MUST be quarantined (keeping ASID, pinned BOs, and deferred unmaps
        // intact) rather than released via `finish_job()`.
        let mut finished = core::mem::replace(&mut st.finished_scratch, KVec::new());
        let mut failed_active = core::mem::replace(&mut st.failed_active_scratch, KVec::new());
        finished.clear();
        failed_active.clear();
        let mut any_extracted = false;
        let mut any_failed_active = false;
        let mut idx = 0usize;
        while idx < st.active.len() {
            let jid = st.active[idx].job_id;
            let qid = st.active[idx].queue.id();
            let earlier_same_queue = st.active[..idx].iter().any(|j| j.queue.id() == qid);
            if earlier_same_queue {
                if let Some(&(_, err)) = job_errors.iter().find(|&&(id, _)| id == jid) {
                    if st.active[idx].pending_error.is_none() {
                        st.active[idx].pending_error = Some(err);
                    }
                }
                idx += 1;
                continue;
            }
            if let Some(&(_, err)) = job_errors.iter().find(|&&(id, _)| id == jid) {
                if let Ok(job) = st.active.remove(idx) {
                    any_extracted = true;
                    self.release_submit_reservation(job.batch_len);
                    record_queue_progress(&mut progressed_queues, qid, jid);
                    if job.has_active_flights() {
                        any_failed_active = true;
                        push_failed_active(&mut failed_active, job, err);
                    } else {
                        push_finished_job(&mut finished, job, Err(err), true);
                    }
                }
            } else if st.active[idx].is_complete() {
                if let Ok(job) = st.active.remove(idx) {
                    any_extracted = true;
                    self.release_submit_reservation(job.batch_len);
                    record_queue_progress(&mut progressed_queues, qid, jid);
                    let (res, log_err) = if let Some(err) = job.pending_error {
                        (Err(err), true)
                    } else if job.any_oom {
                        (Err(ENOMEM), false)
                    } else {
                        (Ok(()), false)
                    };
                    push_finished_job(&mut finished, job, res, log_err);
                }
            } else {
                idx += 1;
            }
        }

        // Propagate per-queue progress strictly forward (`job_id >= min_id` so
        // sibling-lane progress on a later job can never reset a hung
        // head-of-line job's deadline), plus same-VM render progress for
        // un-kicked render jobs waiting on VM-shared InitBM/TVB/scratch pools.
        if !progressed_queues.is_empty() || !progressed_render_vms.is_empty() || any_slot_freed {
            let now = Instant::<Monotonic>::now();
            for job in st.active.iter_mut() {
                if progressed_queues
                    .iter()
                    .any(|&(q, min_id)| q == job.queue.id() && job_id_le(min_id, job.job_id))
                    || (!job.has_active_flights() && (any_slot_freed || !progressed_render_vms.is_empty()))
                {
                    job.started_at = now;
                }
            }
        }

        // Return emptied in-lock scratch buffers while preserving their capacity.
        job_errors.clear();
        blocked_queues.clear();
        progressed_queues.clear();
        progressed_render_vms.clear();
        st.retired_cl_slots = retired_cl_slots;
        st.retired_rd_slots = retired_rd_slots;
        st.retired_ms_slots = retired_ms_slots;
        st.retired_scratch = retired_scratch;
        st.job_errors = job_errors;
        st.blocked_queues = blocked_queues;
        st.progressed_queues = progressed_queues;
        st.progressed_render_vms = progressed_render_vms;

        let still_active = !st.active.is_empty() || !st.deferred_ready.is_empty();
        let any_finished = any_extracted;
        // Evaluate watchdog timeout only on each queue's head-of-line job:
        // queued jobs behind it wait on FIFO execution and receive a fresh
        // deadline when earlier jobs progress or complete.
        let timed_out = st.active.iter().enumerate().any(|(i, j)| {
            let qid = j.queue.id();
            !st.active[..i].iter().any(|prev| prev.queue.id() == qid)
                && j.started_at.elapsed().as_millis() >= i64::from(SCHED_TIMEOUT_MS)
        });
        if finished.is_empty() {
            st.finished_scratch = finished;
            finished = KVec::new();
        }
        if any_failed_active {
            // Mark firmware crashed under `state -> firmware` before releasing
            // `state.lock()` so concurrent `start_ready_batch()` cannot kick
            // new work onto wedged hardware.
            let fw = self.firmware.lock();
            fw.mark_crashed();
        }
        let mut to_quarantine = if failed_active.is_empty() {
            st.failed_active_scratch = failed_active;
            failed_active = KVec::new();
            KVec::new()
        } else {
            let mut q = core::mem::replace(&mut st.quarantine_scratch, KVec::new());
            q.clear();
            q
        };
        drop(st);

        // Finalize cleanly retired jobs off `state` and `firmware` locks in
        // strict forward FIFO order so same-queue `jq_seqno`s complete strictly
        // monotonically after each job's resources have been released.
        let restore_finished = !finished.is_empty();
        finished.reverse();
        while let Some((job, res, log_failure)) = finished.pop() {
            self.finish_job(job, res, log_failure);
        }

        // If any active jobs finished (freeing hardware ASIDs), immediately
        // pump deferred jobs that were waiting on ASID saturation.
        if restore_finished {
            let mut empty = KVec::new();
            self.start_ready_batch(&mut empty);
        }

        // Quarantine any jobs that aborted while hardware flights were still live.
        let restore_failed = !failed_active.is_empty();
        if restore_failed {
            let dev = self.pdev.as_ref();
            failed_active.reverse();
            while let Some((job, err)) = failed_active.pop() {
                if self.allow_err_log() {
                    let q_inner = job.queue.lock_inner();
                    let fw = self.firmware.lock();
                    self.log_submit_failure(dev, &job.queue, &q_inner, &fw, job.asid, err);
                }
                job.queue.complete_job(job.jq_seqno, Err(err));
                let q = QuarantinedJob {
                    _asid: job.asid,
                    _pinned_bos: job.pinned_bos,
                    _work_guard: job._work_guard,
                    _pm_guard: job._pm_guard,
                    _queue: job.queue,
                };
                if let Err(e) = to_quarantine.push_within_capacity(q) {
                    if to_quarantine.reserve(1, GFP_KERNEL).is_ok() {
                        let _ = to_quarantine.push_within_capacity(e.0);
                    } else {
                        // Extreme OOM: leak rather than dropping pinned DMA/ASID
                        // for a hung hardware flight (Security Invariant S3).
                        core::mem::forget(e.0);
                    }
                }
            }
            self.append_quarantined(&mut to_quarantine);
        }

        if restore_finished || restore_failed {
            let mut st = self.state.lock();
            if restore_finished && finished.capacity() > st.finished_scratch.capacity() {
                st.finished_scratch = finished;
            }
            if restore_failed {
                if failed_active.capacity() > st.failed_active_scratch.capacity() {
                    st.failed_active_scratch = failed_active;
                }
                if to_quarantine.capacity() > st.quarantine_scratch.capacity() {
                    st.quarantine_scratch = to_quarantine;
                }
            }
        }

        (
            still_active,
            any_completed_not_quiescent,
            any_near_complete,
            any_rx_progress,
            any_finished,
            timed_out,
            seq_before,
        )
    }

    fn release_job_flights(&self, job: &mut ActiveJob<'drm>) {
        while let Some(fl) = job.compute_flights.pop() {
            if fl.quiescent {
                self.slots.lane_pool().lock().release_compute_slot(
                    fl.lane_idx,
                    fl.slot_idx,
                    fl.is_rt,
                );
                if let Some(sidx) = fl.save_slot_idx {
                    job.queue.vm().release_compute_save_slot(sidx);
                }
            } else {
                self.slots
                    .lane_pool()
                    .lock()
                    .release_compute_inflight_only(fl.is_rt);
            }
        }
        while let Some(fl) = job.render_flights.pop() {
            if fl.oom_reported {
                job.any_oom = true;
            }
            if let Some(ref pools_arc) = job.render_pools {
                let mut pools = pools_arc.lock();
                pools.release_scratch(fl.scratch_ring_va, fl.scratch_slot_idx);
                if let Some(ref mut tvb) = pools.tvb {
                    if let Some(sidx) = fl.tvb_scene_idx {
                        tvb.release_scene_slot(usize::from(sidx));
                    }
                    if let Some(pidx) = fl.tvb_pool_a_idx {
                        tvb.release_pool_a_slot(usize::from(pidx));
                    }
                }
            }
            if fl.quiescent {
                self.slots
                    .lane_pool()
                    .lock()
                    .release_render_slot(fl.lane_idx, fl.slot_idx);
            } else {
                self.slots.lane_pool().lock().release_render_inflight_only();
            }
        }
        while let Some(fl) = job.microseq_flights.pop() {
            if fl.scratch_ring_va != 0 || fl.tvb_scene_idx.is_some() || fl.is_init_bm {
                if let Some(ref pools_arc) = job.render_pools {
                    let mut pools = pools_arc.lock();
                    if fl.scratch_ring_va != 0 {
                        pools.release_scratch(fl.scratch_ring_va, fl.scratch_slot_idx);
                    }
                    if let Some(ref mut tvb) = pools.tvb {
                        if let Some(sidx) = fl.tvb_scene_idx {
                            tvb.release_scene_slot(usize::from(sidx));
                        }
                        if fl.is_init_bm {
                            tvb.init_in_flight = false;
                            if fl.completed {
                                tvb.initialized = true;
                            }
                        }
                    }
                }
            }
            if fl.quiescent {
                let mut q_inner = job.queue.lock_inner();
                if let QueueBackend::Microsequence(ref mut ms_q) = q_inner.backend {
                    ms_q.release_work_slot(fl.work_slot_idx, fl.is_render);
                }
            }
        }
    }

    /// Release all per-job hardware resources (slots, scratch, ASID) and
    /// optionally log rate-limited failure diagnostics, without signaling `hw_fence`.
    fn cleanup_job_resources(
        &self,
        job: &mut ActiveJob<'drm>,
        result: Result,
        log_failure: bool,
    ) {
        let dev = self.pdev.as_ref();
        let vm = job.queue.vm().clone();

        if let Err(e) = result {
            if log_failure && e != ECANCELED && self.allow_err_log() {
                let q_inner = job.queue.lock_inner();
                let fw = self.firmware.lock();
                self.log_submit_failure(dev, &job.queue, &q_inner, &fw, job.asid, e);
                if let Some(fl) = job.compute_flights.first() {
                    let phase = fw.read_fw_u32(fl.scheduler_va + 0x0c).unwrap_or(0);
                    let active = fw.read_fw_u32(fl.scheduler_va + 0x24).unwrap_or(0);
                    let ts_end = fw.read_fw_u64(fl.ts_end_va).unwrap_or(0);
                    dev_err!(
                        dev,
                        "gravity: FAIL compute slot={} target_inner={} target_outer={} phase={} active={} ts_end={:#x} comp={} qui={}\n",
                        fl.slot_idx,
                        fl.inner_target_head,
                        fl.outer_target_total,
                        phase,
                        active,
                        ts_end,
                        fl.completed,
                        fl.quiescent,
                    );
                }
                if let Some((ord, c)) = job.last_render_cmd {
                    let (ta_drv, fr_drv, ta_st, fr_st) =
                        if let Some(fl) = job.render_flights.last() {
                            (
                                fw.read_fw_u32(fl.ta_driver_stamp_va).unwrap_or(0),
                                fw.read_fw_u32(fl.fr_driver_stamp_va).unwrap_or(0),
                                fw.read_fw_u64(fl.ta_status_fw_va).unwrap_or(0),
                                fw.read_fw_u64(fl.fr_status_fw_va).unwrap_or(0),
                            )
                        } else {
                            (0, 0, 0, 0)
                        };
                    dev_err!(
                        dev,
                        "gravity: FAIL render ord={} batch={} has_cl={} {}x{} L={} S={} ut={}x{} ssz={} fl={:#x} drv=[{:#x},{:#x}] st0=[{:#x},{:#x}]\n",
                        ord,
                        job.batch_len,
                        job.has_compute,
                        c.width_px,
                        c.height_px,
                        c.layers,
                        c.samples,
                        c.utile_width_px,
                        c.utile_height_px,
                        c.sample_size_B,
                        c.flags,
                        ta_drv,
                        fr_drv,
                        ta_st,
                        fr_st
                    );
                }
            }
        } else {
            self.check_post_submit_uat_fault(dev, &vm);
        }

        self.release_job_flights(job);
        let _ = self.slots.unpin_vm_asid(job.asid, vm.id());
    }

    /// Finalize an active hardware job, clean up resources, and complete it on
    /// its [`drm::JobQueue`] so userspace out-syncs and waiters wake immediately.
    fn finish_job(&self, mut job: ActiveJob<'drm>, result: Result, log_failure: bool) {
        self.cleanup_job_resources(&mut job, result, log_failure);
        let ActiveJob {
            queue,
            jq_seqno,
            _work_guard,
            pinned_bos,
            render_pools,
            ..
        } = job;
        // Decrement `vm.in_flight_works` and drain deferred unmaps/TLBIs BEFORE
        // signaling `JobQueue`'s fence so immediate post-wait `VM_UNBIND`/`VM_BIND`
        // ioctls never race with an already-retired job's `VmWorkGuard`.
        drop(_work_guard);
        if let Some(ref pools_arc) = render_pools {
            let vm = queue.vm();
            if !vm.has_in_flight_work() {
                pools_arc.lock().scratch.reclaim_idle(vm);
            }
        }
        drop(pinned_bos);
        drop(render_pools);
        queue.complete_job(jq_seqno, result);
        // Drop `QueueJobRef` (releasing `Arc<Queue>` then decrementing
        // `live_job_refs`) before checking for retired queues so `reap_work`
        // observes the decremented refcount and never strands a closed queue.
        drop(queue);
        self.drm_dev.schedule_reap_if_retiring();
    }

    /// Move all newly quarantined jobs into `st.quarantined` without ever
    /// dropping a [`QuarantinedJob`] (and its pinned DMA/ASID/PM guards) on OOM
    /// or capacity exhaustion.
    fn append_quarantined(&self, to_quarantine: &mut KVec<QuarantinedJob<'drm>>) {
        if to_quarantine.is_empty() {
            return;
        }
        loop {
            let need = {
                let mut st = self.state.lock();
                let count = to_quarantine.len();
                let spare = st.quarantined.capacity().saturating_sub(st.quarantined.len());
                if spare >= count || st.quarantined.reserve(count - spare, GFP_NOWAIT).is_ok() {
                    while let Some(q) = to_quarantine.pop() {
                        if let Err(err) = st.quarantined.push_within_capacity(q) {
                            // `reserve` already guaranteed capacity; never drop
                            // a `QuarantinedJob` under `state.lock()`.
                            core::mem::forget(err.0);
                        }
                    }
                    return;
                }
                st.quarantined
                    .len()
                    .saturating_add(count)
                    .checked_next_power_of_two()
                    .unwrap_or(usize::MAX)
            };
            // Drop `state.lock()` before sleeping allocation so completion and
            // submission never block under `GFP_KERNEL`.
            let Ok(mut grown) = KVec::with_capacity(need, GFP_KERNEL) else {
                // Extreme OOM: leak rather than releasing pinned DMA/ASID of
                // hung hardware (Security Invariant S3).
                while let Some(q) = to_quarantine.pop() {
                    core::mem::forget(q);
                }
                return;
            };
            let mut st = self.state.lock();
            if st.quarantined.capacity() < need
                && st
                    .quarantined
                    .len()
                    .checked_add(to_quarantine.len())
                    .is_some_and(|total| total <= grown.capacity())
            {
                let old = core::mem::take(&mut st.quarantined);
                for item in old {
                    if let Err(err) = grown.push_within_capacity(item) {
                        core::mem::forget(err.0);
                    }
                }
                st.quarantined = grown;
                while let Some(q) = to_quarantine.pop() {
                    if let Err(err) = st.quarantined.push_within_capacity(q) {
                        core::mem::forget(err.0);
                    }
                }
                return;
            }
        }
    }

    /// Invoked from the device-level watchdog when active GPU work makes no
    /// forward progress for [`SCHED_TIMEOUT_MS`].
    ///
    /// Security invariant: GPU hangs are unrecoverable — mark firmware crashed
    /// and QUARANTINE every in-flight job's `(asid, pinned_bos, work_guard, pm_guard)`
    /// instead of releasing its pages or recycling its ASID while hung
    /// shaders/DMA may still be referencing them. Queued jobs that never kicked
    /// any hardware flight are finished cleanly with `ETIMEDOUT`.
    fn handle_timeout(&self) {
        let (mut timed_out_jobs, mut to_quarantine) = {
            let mut st = self.state.lock();
            if st.active.is_empty() {
                return;
            }
            // Mark firmware crashed under `state -> firmware` BEFORE releasing
            // `state.lock()` so no concurrent `start_ready_batch()` can kick
            // new work onto wedged hardware during timeout teardown.
            {
                let fw = self.firmware.lock();
                fw.mark_crashed();
            }
            // Drain `st.active` into pre-reserved `failed_active_scratch`
            // without replacing `st.active`, keeping `st.active`'s capacity
            // intact for `cap_jobs_ready`. Popping from the back reverses the
            // order so `.pop()` below visits jobs in strict forward FIFO order.
            let mut drained = core::mem::replace(&mut st.failed_active_scratch, KVec::new());
            drained.clear();
            while let Some(job) = st.active.pop() {
                self.release_submit_reservation(job.batch_len);
                push_failed_active(&mut drained, job, ETIMEDOUT);
            }
            let mut q = core::mem::replace(&mut st.quarantine_scratch, KVec::new());
            q.clear();
            (drained, q)
        };

        let dev = self.pdev.as_ref();
        while let Some((job, _)) = timed_out_jobs.pop() {
            if !job.has_active_flights() {
                // Never kicked to hardware: finish cleanly instead of pinning
                // bystander BOs/VM in permanent quarantine.
                self.finish_job(job, Err(ETIMEDOUT), true);
                continue;
            }
            if self.allow_err_log() {
                let q_inner = job.queue.lock_inner();
                let fw = self.firmware.lock();
                dev_err!(
                    dev,
                    "{}: JobQueue job {} (seqno={}) timed out (queue={} cl={} render={} ms={}); quarantining VM ASID {}\n",
                    self.chip.name,
                    job.job_id,
                    job.jq_seqno,
                    job.queue.id(),
                    job.compute_flights.len(),
                    job.render_flights.len(),
                    job.microseq_flights.len(),
                    job.asid,
                );
                self.log_submit_failure(dev, &job.queue, &q_inner, &fw, job.asid, ETIMEDOUT);
                for fl in job.compute_flights.iter() {
                    let work_id = fw.read_fw_u32(fl.scheduler_va + 0x08).unwrap_or(0);
                    let phase = fw.read_fw_u32(fl.scheduler_va + 0x0c).unwrap_or(0);
                    let active = fw.read_fw_u32(fl.scheduler_va + 0x24).unwrap_or(0);
                    let job_list = fw.read_fw_u64(fl.scheduler_va + 0xa0).unwrap_or(0);
                    let node = fw.read_fw_u64(fl.scheduler_va + 0xa8).unwrap_or(0);
                    let jl0 = if job_list != 0 {
                        fw.read_fw_u64(job_list).unwrap_or(0)
                    } else {
                        0
                    };
                    let jl8 = if job_list != 0 {
                        fw.read_fw_u64(job_list + 8).unwrap_or(0)
                    } else {
                        0
                    };
                    let ts_start = fw.read_fw_u64(fl.ts_start_va).unwrap_or(0);
                    let ts_end = fw.read_fw_u64(fl.ts_end_va).unwrap_or(0);
                    let drv_stamp = fw.read_fw_u32(fl.driver_stamp_va).unwrap_or(0);
                    let ch = fw.work_tx_cursors(fl.channel_idx).ok();
                    let (cr, cd, cp) = ch.map_or((0, 0, 0), |c| (c.read, c.done, c.producer));
                    dev_err!(
                        dev,
                        "gravity: TIMEOUT compute slot={} ord={} drv={:#x}/{:#x} target_in={} target_out={} ch=[{},{},{}] phase={} act={} node={:#x} jl=[{:#x},{:#x}] ts=[{:#x},{:#x}] c={} q={}\n",
                        fl.slot_idx,
                        work_id,
                        drv_stamp,
                        fl.target_stamp,
                        fl.inner_target_head,
                        fl.outer_target_total,
                        cr,
                        cd,
                        cp,
                        phase,
                        active,
                        node,
                        jl0,
                        jl8,
                        ts_start,
                        ts_end,
                        fl.completed,
                        fl.quiescent,
                    );
                }
                for fl in job.render_flights.iter() {
                    let ta_drv = fw.read_fw_u32(fl.ta_driver_stamp_va).unwrap_or(0);
                    let fr_drv = fw.read_fw_u32(fl.fr_driver_stamp_va).unwrap_or(0);
                    let ta_st = fw.read_fw_u64(fl.ta_status_fw_va).unwrap_or(0);
                    let fr_st = fw.read_fw_u64(fl.fr_status_fw_va).unwrap_or(0);
                    let ta_ts0 = fw.read_fw_u64(fl.ta_ts_start_va).unwrap_or(0);
                    let fr_ts0 = fw.read_fw_u64(fl.fr_ts_start_va).unwrap_or(0);
                    let fr_ts1 = fw.read_fw_u64(fl.fr_ts_end_va).unwrap_or(0);
                    let ta_ch = fw.work_tx_cursors(fl.ta_channel_idx).ok();
                    let fr_ch = fw.work_tx_cursors(fl.fr_channel_idx).ok();
                    let (tar, tad, tap) = ta_ch.map_or((0, 0, 0), |c| (c.read, c.done, c.producer));
                    let (frr, frd, frp) = fr_ch.map_or((0, 0, 0), |c| (c.read, c.done, c.producer));
                    dev_err!(
                        dev,
                        "gravity: TIMEOUT render slot={} gord={} grids=[{},{}] drv=[{:#x},{:#x}]/{:#x} st=[{:#x},{:#x}] in=[{},{}] out=[{},{}] tach=[{},{},{}] frch=[{},{},{}] ts=[{:#x},{:#x},{:#x}] c={} q={} oom={}
",
                        fl.slot_idx,
                        fl.global_ordinal,
                        fl.event_grid_ta,
                        fl.event_grid_fr,
                        ta_drv,
                        fr_drv,
                        fl.target_stamp,
                        ta_st,
                        fr_st,
                        fl.ta_inner_target_head,
                        fl.fr_inner_target_head,
                        fl.ta_outer_target_total,
                        fl.fr_outer_target_total,
                        tar, tad, tap,
                        frr, frd, frp,
                        ta_ts0, fr_ts0, fr_ts1,
                        fl.completed,
                        fl.quiescent,
                        fl.oom_reported,
                    );
                }
            }
            job.queue.complete_job(job.jq_seqno, Err(ETIMEDOUT));
            // Move live DMA pins, ASID ownership, VmWorkGuard, and runtime PM
            // into quarantine (never unpinning ASID, dropping pinned BOs, or
            // autosuspending while HW may still DMA).
            let q = QuarantinedJob {
                _asid: job.asid,
                _pinned_bos: job.pinned_bos,
                _work_guard: job._work_guard,
                _pm_guard: job._pm_guard,
                _queue: job.queue,
            };
            if let Err(err) = to_quarantine.push_within_capacity(q) {
                if to_quarantine.reserve(1, GFP_KERNEL).is_ok() {
                    let _ = to_quarantine.push_within_capacity(err.0);
                } else {
                    core::mem::forget(err.0);
                }
            }
        }

        self.append_quarantined(&mut to_quarantine);
        {
            let mut st = self.state.lock();
            if timed_out_jobs.capacity() > st.failed_active_scratch.capacity() {
                st.failed_active_scratch = timed_out_jobs;
            }
            if to_quarantine.capacity() > st.quarantine_scratch.capacity() {
                st.quarantine_scratch = to_quarantine;
            }
        }
    }

    fn log_submit_failure(
        &self,
        dev: &Device<Bound>,
        queue: &Queue<'_>,
        q_inner: &QueueInner,
        fw: &FirmwareSession,
        asid: u16,
        err: Error,
    ) {
        let (info_lo, info_hi, addr_lo, addr_hi) =
            if self.chip.is_dual_asc() || self.chip.abi == crate::hw::ChipAbi::G16G {
                (0u32, 0u32, 0u32, 0u32)
            } else {
                (
                    self.sgx
                        .try_read(sgx::UAT_FAULT_INFO_LO)
                        .map_or(0u32, |r| r.into_raw()),
                    self.sgx
                        .try_read(sgx::UAT_FAULT_INFO_HI)
                        .map_or(0u32, |r| r.into_raw()),
                    self.sgx
                        .try_read(sgx::UAT_FAULT_ADDR_LO)
                        .map_or(0u32, |r| r.into_raw()),
                    self.sgx
                        .try_read(sgx::UAT_FAULT_ADDR_HI)
                        .map_or(0u32, |r| r.into_raw()),
                )
            };
        let fault_info = (u64::from(info_hi) << 32) | u64::from(info_lo);
        let fault_addr = (u64::from(addr_hi) << 32) | u64::from(addr_lo);
        let fault_va = fault_addr << 6;
        let fault_unit = ((fault_info >> 9) & 0xff) as u8;
        let fault_slot = ((fault_info >> 17) & 0x3f) as u32;
        let fault_reason = ((fault_info >> 1) & 0x7) as u8;

        let (
            cl_done,
            cl_read,
            cl_write,
            ta_done,
            ta_read,
            ta_write,
            fr_done,
            fr_read,
            fr_write,
            ta_g,
            fr_g,
        ) = match &q_inner.backend {
            QueueBackend::Scheduled(sched_q) => {
                let lp = self.slots.lane_pool().lock();
                let (cd, cr, cw) = sched_q
                    .compute_lane_idx
                    .and_then(|i| lp.compute.get(i))
                    .map_or((0, 0, 0), |c| {
                        let p = c.storage.pointers_va;
                        (
                            fw.read_fw_u32(p + 0x00).unwrap_or(0),
                            fw.read_fw_u32(p + 0x30).unwrap_or(0),
                            fw.read_fw_u32(p + 0x40).unwrap_or(0),
                        )
                    });
                if let Some(r_lane) = sched_q.render_lane_idx.and_then(|i| lp.render.get(i)) {
                    let tp = r_lane.storage.ta_pointers_va;
                    let fp = r_lane.storage.fr_pointers_va;
                    (
                        cd,
                        cr,
                        cw,
                        fw.read_fw_u32(tp + 0x00).unwrap_or(0),
                        fw.read_fw_u32(tp + 0x30).unwrap_or(0),
                        fw.read_fw_u32(tp + 0x40).unwrap_or(0),
                        fw.read_fw_u32(fp + 0x00).unwrap_or(0),
                        fw.read_fw_u32(fp + 0x30).unwrap_or(0),
                        fw.read_fw_u32(fp + 0x40).unwrap_or(0),
                        r_lane.ta_grid,
                        r_lane.fr_grid,
                    )
                } else {
                    (cd, cr, cw, 0, 0, 0, 0, 0, 0, 0xff, 0xff)
                }
            }
            QueueBackend::Microsequence(ms_q) => (
                fw.read_fw_u32(ms_q.cl.driver_stamp_va).unwrap_or(0),
                ms_q.cl.stamp_value,
                ms_q.cl.counter as u32,
                fw.read_fw_u32(ms_q.ta.driver_stamp_va).unwrap_or(0),
                ms_q.ta.stamp_value,
                ms_q.ta.counter as u32,
                fw.read_fw_u32(ms_q.fr.driver_stamp_va).unwrap_or(0),
                ms_q.fr.stamp_value,
                ms_q.fr.counter as u32,
                0xff,
                0xff,
            ),
        };
        dev_err!(
            dev,
            "{}: submit failed ({:?}) asid={} grids=[cl={},ta={},fr={}] UAT_FAULT_INFO={:#x} (u={:#x} slot={} r={}) fault_va={:#x} cl=[{},{},{}] ta=[{},{},{}] fr=[{},{},{}]\n",
            self.chip.name,
            err,
            asid,
            queue.event_grid(),
            ta_g,
            fr_g,
            fault_info,
            fault_unit,
            fault_slot,
            fault_reason,
            fault_va,
            cl_done,
            cl_read,
            cl_write,
            ta_done,
            ta_read,
            ta_write,
            fr_done,
            fr_read,
            fr_write,
        );
    }

    fn check_post_submit_uat_fault(&self, dev: &Device<Bound>, _vm: &Vm<'_>) {
        if self.chip.is_dual_asc() || self.chip.abi == crate::hw::ChipAbi::G16G {
            return;
        }
        let info_lo = self
            .sgx
            .try_read(sgx::UAT_FAULT_INFO_LO)
            .map_or(0u32, |r| r.into_raw());
        let info_hi = self
            .sgx
            .try_read(sgx::UAT_FAULT_INFO_HI)
            .map_or(0u32, |r| r.into_raw());
        let info = (u64::from(info_hi) << 32) | u64::from(info_lo);
        if info != 0 && self.allow_err_log() {
            let addr_lo = self
                .sgx
                .try_read(sgx::UAT_FAULT_ADDR_LO)
                .map_or(0u32, |r| r.into_raw());
            let addr_hi = self
                .sgx
                .try_read(sgx::UAT_FAULT_ADDR_HI)
                .map_or(0u32, |r| r.into_raw());
            let addr = (u64::from(addr_hi) << 32) | u64::from(addr_lo);
            dev_warn!(
                dev,
                "{}: post-submit UAT_FAULT_INFO={:#x} UAT_FAULT_ADDR={:#x} (va={:#x})\n",
                self.chip.name,
                info,
                addr,
                addr << 6,
            );
        }
    }
}

/// One [`drm::JobQueue`] job representing a validated `DRM_IOCTL_ASAHI_SUBMIT`
/// batch on a persistent [`Queue`].
pub(crate) struct GravityJob<'drm> {
    shared: Arc<GravityExecShared<'drm>>,
    queue: Option<QueueJobRef<'drm>>,
    /// Commands stored in reverse order so `start_ready_batch` / `poll_active_jobs` pop in O(1).
    cmds: KVec<ParsedCmd>,
    pinned_bos: Option<Arc<KVec<ARef<Bo>>>>,
    work_guard: Option<VmWorkGuard<'drm>>,
    batch_cdm_deps: KVec<DepToken>,
    batch_vdm_deps: KVec<DepToken>,
    compute_flights: KVec<ComputeFlight>,
    render_flights: KVec<RenderFlight>,
    microseq_flights: KVec<MicroseqFlight>,
    has_compute: bool,
    has_render: bool,
    reserved_batch_len: usize,
    jq_seqno: u64,
}

impl<'drm> GravityJob<'drm> {
    /// Build a [`GravityJob`] from a validated command batch, pre-allocating
    /// per-job flight/dependency storage, pre-provisioning VM/queue pools and
    /// completion scratch capacity, and acquiring the VM's in-flight work
    /// guard and BO snapshot at submit time (before `dma_fence` publication).
    pub(crate) fn new(
        shared: Arc<GravityExecShared<'drm>>,
        queue: Arc<Queue<'drm>>,
        mut cmds: KVec<ParsedCmd>,
    ) -> Result<Self> {
        let mut cl_count = 0usize;
        let mut rd_count = 0usize;
        for c in cmds.iter() {
            match c {
                ParsedCmd::Compute(_) | ParsedCmd::RenderL2Flush { .. } => cl_count += 1,
                ParsedCmd::Render(_) => rd_count += 1,
            }
        }
        if rd_count != 0
            && shared
                .chip
                .scheduled_profile()
                .is_some_and(|p| p.render_needs_drain)
        {
            cmds.push(
                ParsedCmd::RenderL2Flush {
                    // `resolve_barrier()` is 1-indexed (`0` = prior submit, `1..=N` = batch[0..N]).
                    vdm_barrier: rd_count as u16,
                },
                GFP_KERNEL,
            )?;
            cl_count += 1;
        }
        let batch_len = cmds.len();
        let has_compute = cl_count != 0;
        let has_render = rd_count != 0;
        let is_microseq = shared.chip.submission == SubmissionModel::Microsequence;
        let batch_cdm_deps = KVec::with_capacity(cl_count, GFP_KERNEL)?;
        let batch_vdm_deps = KVec::with_capacity(rd_count, GFP_KERNEL)?;
        let (compute_flights, render_flights, microseq_flights) = if is_microseq {
            (
                KVec::new(),
                KVec::new(),
                KVec::with_capacity(batch_len, GFP_KERNEL)?,
            )
        } else {
            (
                KVec::with_capacity(cl_count, GFP_KERNEL)?,
                KVec::with_capacity(rd_count, GFP_KERNEL)?,
                KVec::new(),
            )
        };
        shared.preprovision_for_submit(&queue, has_compute, has_render, batch_len, is_microseq)?;
        cmds.reverse();
        let (work_guard, pinned_bos) = match VmWorkGuard::acquire(queue.vm().clone()) {
            Ok(v) => v,
            Err(e) => {
                shared.release_submit_reservation(batch_len);
                return Err(e);
            }
        };
        let queue_ref = Queue::acquire_job_ref(&queue);
        Ok(Self {
            shared,
            queue: Some(queue_ref),
            cmds,
            pinned_bos: Some(pinned_bos),
            work_guard: Some(work_guard),
            batch_cdm_deps,
            batch_vdm_deps,
            compute_flights,
            render_flights,
            microseq_flights,
            has_compute,
            has_render,
            reserved_batch_len: batch_len,
            jq_seqno: 0,
        })
    }
}

impl Drop for GravityJob<'_> {
    fn drop(&mut self) {
        if self.reserved_batch_len != 0 {
            self.shared
                .release_submit_reservation(self.reserved_batch_len);
            self.reserved_batch_len = 0;
        }
        if let Some(queue) = self.queue.take() {
            drop(queue);
            self.shared.drm_dev.schedule_reap_if_retiring();
        }
    }
}

/// Per-queue table holding boxed [`GravityJob`] payloads between
/// `JobQueue::submit()` and `JobQueueOps::run_job()` (or `Queue::kill()`).
///
/// Keeping owned payloads here allows `JobQueueOps::JobDataType` to be a plain
/// `Copy` `u64` token (`!core::mem::needs_drop::<u64>()`), completely avoiding
/// `DriverFence::drop`'s per-fence `cond_synchronize_rcu()` grace-period sleep
/// and `JobQueueDropQueue` kworker wakeups on the submission hot path.
#[pin_data]
pub(crate) struct PendingJobTable<'drm> {
    next_token: AtomicU64,
    #[pin]
    entries: SpinLock<KVec<(u64, KBox<GravityJob<'drm>>)>>,
}

impl<'drm> PendingJobTable<'drm> {
    pub(crate) fn new() -> Result<Arc<Self>> {
        let initial = KVec::with_capacity(16, GFP_KERNEL)?;
        Arc::pin_init(
            pin_init!(Self {
                next_token: AtomicU64::new(1),
                entries <- new_spinlock!(initial),
            }),
            GFP_KERNEL,
        )
        .map_err(Into::into)
    }

    #[inline]
    pub(crate) fn alloc_token(&self) -> u64 {
        self.next_token.fetch_add(1, Ordering::Relaxed)
    }

    /// Ensure space for at least one more pending job without allocating under
    /// the spinlock on the hot path.
    pub(crate) fn reserve_one(&self) -> Result {
        let mut entries = self.entries.lock();
        if entries.len() < entries.capacity() {
            return Ok(());
        }
        if entries.reserve(1, GFP_NOWAIT).is_ok() {
            return Ok(());
        }
        let target = entries.capacity().saturating_mul(2).max(16);
        drop(entries);
        let mut grown = KVec::with_capacity(target, GFP_KERNEL)?;
        let mut entries = self.entries.lock();
        if entries.capacity() < target {
            let old = core::mem::take(&mut *entries);
            for item in old {
                let _ = grown.push_within_capacity(item);
            }
            *entries = grown;
        }
        Ok(())
    }

    /// Insert a pre-reserved job payload under `token` right before `Job::submit()`.
    #[inline]
    pub(crate) fn insert(&self, token: u64, job: KBox<GravityJob<'drm>>) {
        let mut entries = self.entries.lock();
        if let Err(err) = entries.push_within_capacity((token, job)) {
            let _ = entries.push(err.0, GFP_ATOMIC);
        }
    }

    /// Remove and return the job payload matching `token` in O(1).
    #[inline]
    fn take(&self, token: u64) -> Option<KBox<GravityJob<'drm>>> {
        let mut entries = self.entries.lock();
        let pos = entries.iter().position(|(t, _)| *t == token)?;
        Some(entries.swap_remove(pos).1)
    }

    /// Remove and return all canceled jobs remaining after `JobQueue::kill()`
    /// has parked and synchronized `RunWorker`, so the caller can drop them
    /// outside any outer queue lock.
    pub(crate) fn take_all(&self) -> KVec<(u64, KBox<GravityJob<'drm>>)> {
        let mut entries = self.entries.lock();
        core::mem::take(&mut *entries)
    }

    /// Drop any canceled jobs remaining after `JobQueue::kill()` has parked
    /// and synchronized `RunWorker`.
    pub(crate) fn drain_all(&self) {
        drop(self.take_all());
    }
}

/// Per-queue [`drm::JobQueueOps`] driver context feeding the shared device pump.
#[pin_data]
pub(crate) struct GravityJqOps<'drm> {
    shared: Arc<GravityExecShared<'drm>>,
    pending: Arc<PendingJobTable<'drm>>,
}

impl<'drm> GravityJqOps<'drm> {
    pub(crate) fn new(
        shared: Arc<GravityExecShared<'drm>>,
        pending: Arc<PendingJobTable<'drm>>,
    ) -> impl PinInit<Self> {
        pin_init!(Self { shared, pending })
    }
}

impl<'drm> JobQueueOps for GravityJqOps<'drm> {
    type JobDataType = u64;

    fn run_job<'a>(&self, runnable: JobRunnable<'a, Self::JobDataType>) {
        let Some(mut job) = self.pending.take(*runnable.data) else {
            return;
        };
        job.jq_seqno = runnable.seqno;
        self.shared.enqueue_and_pump(job);
    }
}

/// Queue a validated `DRM_IOCTL_ASAHI_SUBMIT` batch onto `queue`'s
/// [`drm::JobQueue`], attaching cross-queue `in_fences` as async dependencies
/// and installing the job's completion [`Fence`] onto all `out_syncs` before
/// returning immediately to userspace.
pub(crate) fn enqueue_submit_batch<'drm>(
    shared: &Arc<GravityExecShared<'drm>>,
    queue: &Arc<Queue<'drm>>,
    in_fences: KVec<ARef<Fence>>,
    out_syncs: KVec<OutSync>,
    cmds: KVec<ParsedCmd>,
) -> Result {
    let dmabuf_bos = queue.vm().snapshot_dmabuf_bos()?;
    let job = GravityJob::new(shared.clone(), queue.clone(), cmds)?;
    queue.submit_job(job, &dmabuf_bos, in_fences, out_syncs)
}
