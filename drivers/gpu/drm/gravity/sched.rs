// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! UAPI command-buffer parser and asynchronous `drm_gpu_scheduler` submission
//! engine (`DRM_IOCTL_ASAHI_SUBMIT`) dispatching cleanly across both Scheduled
//! (`G16S`/`G16C`/`G17P`/`G17G`) and Microsequence (`G13`/`G14`/`G16G`)
//! backends with IRQ-driven completion and `dma_fence` signaling.

use core::marker::PhantomPinned;

use kernel::{
    bindings,
    device::{
        Bound,
        Device, //
    },
    dma_fence::{
        Fence,
        FenceContexts,
        RawDmaFence,
        UniqueFence, //
    },
    drm::{
        self,
        sched, //
    },
    io::Io,
    platform,
    prelude::*,
    sync::{
        aref::ARef,
        new_mutex,
        Arc,
        Mutex, //
    },
    time::msecs_to_jiffies,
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
    driver::SgxIoMem,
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
        ChipConfig,
        UatConfig, //
    },
    mmu::{
        MmuSlots,
        Vm,
        VmOperandPool, //
    },
    pool::VmRenderPools,
    power::PowerController,
    queue::{
        Queue,
        QueueBackend,
        QueueInner, //
    },
    sync::{
        lookup_in_sync,
        GravityHwFence,
        OutSync,
        MAX_SYNCS_PER_SUBMIT, //
    },
    transport::{
        ensure_vm_operand_pool,
        poll_compute_flight,
        poll_microseq_flight,
        poll_render_flight,
        stage_and_kick_compute,
        stage_and_kick_microseq_compute,
        stage_and_kick_microseq_render,
        stage_and_kick_render,
        take_or_init_vm_render_pools,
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

/// Bit 3 of `drm_asahi_cmd_render::flags`: place `vdm_barrier` on FR instead of TA.
const RENDER_FLAG_VDM_BARRIER_FRAGMENT: u32 = 1u32 << 3;

/// Allowed bits in `drm_asahi_cmd_render::flags`.
const ALLOWED_RENDER_FLAGS: u32 =
    uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_VERTEX_SCRATCH
        | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_PROCESS_EMPTY_TILES
        | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_NO_VERTEX_CLUSTERING
        | RENDER_FLAG_VDM_BARRIER_FRAGMENT
        | uapi::drm_asahi_render_flags_DRM_ASAHI_RENDER_DBIAS_IS_INT;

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
    uat_cfg: &UatConfig,
    cmdbuf_ptr: u64,
    cmdbuf_size: u32,
) -> Result<KVec<ParsedCmd>> {
    const HDR_SIZE: usize = core::mem::size_of::<uapi::drm_asahi_cmd_header>();
    const COMPUTE_SIZE: usize = core::mem::size_of::<uapi::drm_asahi_cmd_compute>();
    const RENDER_SIZE: usize = core::mem::size_of::<uapi::drm_asahi_cmd_render>();

    if cmdbuf_size == 0 || cmdbuf_size > MAX_CMDBUF_SIZE || (cmdbuf_size as usize) < HDR_SIZE {
        return Err(EINVAL);
    }
    let user_addr = usize::try_from(cmdbuf_ptr).map_err(|_| EFAULT)?;
    let total = cmdbuf_size as usize;

    let mut raw = KVVec::new();
    raw.extend_with(total, 0, GFP_KERNEL)?;
    UserSlice::new(UserPtr::from_addr(user_addr), total)
        .reader()
        .read_slice(&mut raw)?;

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

                if cmd.flags != 0
                    || cmd.cdm_ctrl_stream_base == 0
                    || cmd.cdm_ctrl_stream_end < cmd.cdm_ctrl_stream_base
                    || ((cmd.cdm_ctrl_stream_base | cmd.cdm_ctrl_stream_end) & 3) != 0
                    || !vm.is_valid_user_va(cmd.cdm_ctrl_stream_base)
                    || !vm.is_valid_user_va(cmd.cdm_ctrl_stream_end.saturating_sub(4).max(cmd.cdm_ctrl_stream_base))
                    || (cmd.sampler_heap == 0) != (cmd.sampler_count == 0)
                    || (cmd.sampler_heap & 7) != 0
                    || !check_opt_user_va(vm, cmd.sampler_heap)
                    || !check_opt_user_va(vm, cmd.helper.data)
                    || cmd.sampler_count == u32::MAX
                {
                    return Err(EINVAL);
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
                let mut cmd_bytes = KVVec::new();
                cmd_bytes.extend_with(RENDER_SIZE, 0, GFP_KERNEL)?;
                let copy_len = payload_len.min(RENDER_SIZE);
                cmd_bytes[..copy_len].copy_from_slice(&payload[..copy_len]);
                // SAFETY: `cmd_bytes` is exact size of POD `drm_asahi_cmd_render`.
                let cmd: uapi::drm_asahi_cmd_render =
                    unsafe { core::ptr::read_unaligned(cmd_bytes.as_ptr().cast()) };

                let vdm_va_ok = match uat_cfg.vdm_va_window {
                    Some((lo, hi)) => {
                        cmd.vdm_ctrl_stream_base >= lo && cmd.vdm_ctrl_stream_base < hi
                    }
                    None => cmd.vdm_ctrl_stream_base != 0,
                };
                if (cmd.flags & !ALLOWED_RENDER_FLAGS) != 0
                    || !vdm_va_ok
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
) -> Result<(KVec<Fence>, KVec<OutSync>)> {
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
    let mut raw = KVVec::new();
    raw.extend_with(total_bytes, 0, GFP_KERNEL)?;
    UserSlice::new(UserPtr::from_addr(user_addr), total_bytes)
        .reader()
        .read_slice(&mut raw)?;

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
}

impl<'drm> VmWorkGuard<'drm> {
    pub(crate) fn acquire(vm: Arc<Vm<'drm>>) -> Result<(Self, Arc<KVec<ARef<Bo>>>)> {
        let pinned_bos = vm.begin_work()?;
        Ok((Self { vm }, pinned_bos))
    }
}

impl Drop for VmWorkGuard<'_> {
    fn drop(&mut self) {
        let _ = self.vm.end_work();
    }
}

/// Active GPU submission currently executing on hardware, driven to quiescence
/// by [`GravityExecShared::poll_active_job`] on ASC `Notify` IRQs.
struct ActiveJob<'drm> {
    queue: Arc<Queue<'drm>>,
    asid: u16,
    pinned_bos: Arc<KVec<ARef<Bo>>>,
    _work_guard: VmWorkGuard<'drm>,
    hw_fence: UniqueFence<GravityHwFence>,
    has_compute: bool,
    batch_len: usize,
    /// Remaining commands in this batch stored in reverse order for O(1) `.pop()`.
    remaining_cmds: KVec<ParsedCmd>,
    compute_pool: Option<VmOperandPool>,
    render_pools: Option<KBox<VmRenderPools>>,
    prior_cdm_dep: Option<DepToken>,
    prior_vdm_dep: Option<DepToken>,
    batch_cdm_deps: KVec<DepToken>,
    batch_vdm_deps: KVec<DepToken>,
    compute_flight: Option<ComputeFlight>,
    render_flight: Option<RenderFlight>,
    microseq_flight: Option<MicroseqFlight>,
    last_render_cmd: Option<(u32, uapi::drm_asahi_cmd_render)>,
    any_oom: bool,
}

struct CompletionState<'drm> {
    stopped: bool,
    active: Option<ActiveJob<'drm>>,
}

/// Shared execution context and IRQ-driven completion engine owned by
/// [`crate::driver::GravityRegistrationData`] and referenced by every queued
/// [`GravityJob`].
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
    fence_ctx: FenceContexts,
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
        shared.poll_active_job();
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
    ) -> Result<Arc<Self>> {
        let fence_key = kernel::static_lock_class!();
        let fence_ctx = FenceContexts::new(1, c"gravity_hw_fence", fence_key)?;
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
                fence_ctx,
                state <- new_mutex!(CompletionState {
                    stopped: false,
                    active: None,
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
    fn schedule_poll(&self, delay_jiffies: usize) {
        // SAFETY: `self.dwork` is initialized and pinned, and `mod_delayed_work_on`
        // is safe from any context (and preempts longer fallback delays with 0).
        unsafe {
            bindings::mod_delayed_work_on(
                bindings::wq_misc_consts_WORK_CPU_UNBOUND as core::ffi::c_int,
                bindings::system_highpri_wq,
                self.dwork.get(),
                delay_jiffies,
            );
        }
    }

    /// Stop IRQ callbacks, cancel pending completion work synchronously, and
    /// fail any currently executing hardware job with `ECANCELED`.
    pub(crate) fn stop(&self) {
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
        let active = self.state.lock().active.take();
        if let Some(job) = active {
            self.finish_job(job, Err(ECANCELED), false);
        }
    }

    /// Stage and kick the first command of a scheduled job from `drm_sched`'s
    /// `JobImpl::run()` callback, returning its hardware `Fence` immediately.
    fn start_job(
        &self,
        queue: Arc<Queue<'drm>>,
        mut cmds: KVec<ParsedCmd>,
        pinned_bos: Arc<KVec<ARef<Bo>>>,
        work_guard: VmWorkGuard<'drm>,
        has_compute: bool,
        has_render: bool,
    ) -> Result<Fence> {
        let mut st = self.state.lock();
        if st.stopped {
            return Err(ENODEV);
        }
        if st.active.is_some() {
            return Err(EBUSY);
        }

        let dev = self.pdev.as_ref();
        let vm = queue.vm();
        let batch_len = cmds.len();

        let acq = self.slots.pin_vm_asid(vm.id())?;
        let asid = acq.asid;

        let hw_fence = match self.fence_ctx.new_fence(0, GravityHwFence) {
            Ok(f) => f,
            Err(e) => {
                let _ = self.slots.unpin_vm_asid(asid, vm.id());
                return Err(e);
            }
        };
        let ret_fence = Fence::from_fence(&hw_fence);

        let first_cmd = match cmds.pop() {
            Some(c) => c,
            None => {
                let _ = self.slots.unpin_vm_asid(asid, vm.id());
                return Err(EINVAL);
            }
        };

        let mut job = ActiveJob {
            queue: queue.clone(),
            asid,
            pinned_bos,
            _work_guard: work_guard,
            hw_fence,
            has_compute,
            batch_len,
            remaining_cmds: cmds,
            compute_pool: None,
            render_pools: None,
            prior_cdm_dep: None,
            prior_vdm_dep: None,
            batch_cdm_deps: KVec::new(),
            batch_vdm_deps: KVec::new(),
            compute_flight: None,
            render_flight: None,
            microseq_flight: None,
            last_render_cmd: None,
            any_oom: false,
        };

        let seq_before = self.notify_hub.seq();
        let kick_res = self.prepare_and_kick_first(dev, &mut job, has_compute, has_render, first_cmd);
        if let Err(e) = kick_res {
            self.cleanup_job_resources(&mut job, Err(e), true);
            return Err(e);
        }

        st.active = Some(job);
        drop(st);

        let delay = if self.notify_hub.seq() != seq_before {
            0usize
        } else {
            msecs_to_jiffies(2) as usize
        };
        self.schedule_poll(delay);
        Ok(ret_fence)
    }

    fn prepare_and_kick_first(
        &self,
        dev: &Device<Bound>,
        job: &mut ActiveJob<'drm>,
        has_compute: bool,
        has_render: bool,
        first_cmd: ParsedCmd,
    ) -> Result {
        let queue = job.queue.clone();
        let vm = queue.vm();
        let mut q_inner = queue.lock_inner();
        if q_inner.closed {
            return Err(ENOENT);
        }
        let mut fw = self.firmware.lock();
        if fw.has_crashed() {
            return Err(EIO);
        }
        self.power.on_submit(&mut fw);
        fw.ensure_user_context(dev, job.asid, vm.root_phys(), vm.upper_root_phys())?;

        let needs_compute_pool =
            !matches!(fw.chip().operand_pool, crate::hw::OperandPoolSpec::None);
        if has_compute && needs_compute_pool {
            job.compute_pool = Some(ensure_vm_operand_pool(
                dev,
                &self.slots,
                vm,
                job.asid,
                &mut fw,
            )?);
        }
        if has_render {
            if let QueueBackend::Scheduled(ref mut sched_q) = q_inner.backend {
                let _ = sched_q.ensure_render_lane(
                    dev,
                    &self.slots,
                    &mut fw,
                    queue.priority(),
                )?;
            }
            job.render_pools = Some(take_or_init_vm_render_pools(
                dev,
                &self.slots,
                vm,
                job.asid,
                &mut fw,
            )?);
        }

        job.prior_cdm_dep = q_inner.last_compute_dep;
        job.prior_vdm_dep = q_inner.last_render_dep;

        self.kick_one_cmd(dev, job, &mut q_inner, &mut fw, first_cmd)
    }

    fn kick_one_cmd(
        &self,
        dev: &Device<Bound>,
        job: &mut ActiveJob<'drm>,
        q_inner: &mut QueueInner,
        fw: &mut FirmwareSession,
        cmd: ParsedCmd,
    ) -> Result {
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
                        if sched_q.ordinal >= layout::MAX_WORK_GENERATION {
                            return Err(EOVERFLOW);
                        }
                        let (slot_idx, slot) =
                            sched_q.acquire_slot(dev, &self.slots, vm, fw)?;
                        let ordinal = sched_q.ordinal;
                        let inner_write = sched_q.inner_write;
                        let first_on_queue = sched_q.first_on_queue;
                        let sksm_bound = sched_q.sksm_bound;

                        let mut extra_deps = [GridDependency {
                            grid: 0,
                            milestone: 0,
                        }; 2];
                        let mut dep_count = 0usize;
                        for tok in raw_deps[..raw_count].iter().flatten() {
                            if let Some(g) = tok.as_grid() {
                                if g.grid != job.queue.event_grid() {
                                    extra_deps[dep_count] = g;
                                    dep_count += 1;
                                }
                            }
                        }

                        let pool = job.compute_pool.ok_or(EINVAL)?;
                        let kicked = stage_and_kick_compute(
                            fw,
                            &self.sgx,
                            ComputeKickInput {
                                vm,
                                cmd: &parsed.cmd,
                                asid: job.asid,
                                priority: job.queue.priority(),
                                channel_idx: job.queue.channel_idx(),
                                uuid: job.queue.uuid(),
                                event_grid: u16::from(job.queue.event_grid()),
                                usc_exec_base: job.queue.usc_exec_base(),
                                pool,
                                storage: &sched_q.storage,
                                slot,
                                slot_idx,
                                ordinal,
                                inner_write,
                                first_on_queue,
                                sksm_bound,
                                user_ts_start: parsed.ts_start,
                                user_ts_end: parsed.ts_end,
                                extra_deps: &extra_deps[..dep_count],
                                pinned_bos: job.pinned_bos.clone(),
                            },
                        );
                        match kicked {
                            Ok(res) => {
                                let done_dep = DepToken::Grid(GridDependency {
                                    grid: job.queue.event_grid(),
                                    milestone: ordinal + 1,
                                });
                                sched_q.ordinal += 1;
                                sched_q.inner_write = res.new_inner_write;
                                sched_q.first_on_queue = false;
                                sched_q.sksm_bound = true;
                                q_inner.last_compute_dep = Some(done_dep);
                                let _ = job.batch_cdm_deps.push(done_dep, GFP_KERNEL);
                                job.compute_flight = Some(res.flight);
                                Ok(())
                            }
                            Err(e) => {
                                sched_q.release_slot(slot_idx);
                                Err(e)
                            }
                        }
                    }
                    QueueBackend::Microsequence(ms_q) => {
                        let mut dep_slice = [DepToken::Grid(GridDependency {
                            grid: 0,
                            milestone: 0,
                        }); 2];
                        let mut dep_n = 0usize;
                        for tok in raw_deps[..raw_count].iter().flatten() {
                            dep_slice[dep_n] = *tok;
                            dep_n += 1;
                        }
                        let (fl, done_dep) = stage_and_kick_microseq_compute(
                            fw,
                            &self.sgx,
                            ms_q,
                            MicroseqComputeKickInput {
                                dev,
                                vm,
                                compute_pool: job.compute_pool,
                                cmd: &parsed.cmd,
                                attachments: &parsed.attachments,
                                asid: job.asid,
                                priority: job.queue.priority(),
                                channel_idx: job.queue.channel_idx(),
                                usc_exec_base: job.queue.usc_exec_base(),
                                deps: &dep_slice[..dep_n],
                                user_ts_start: parsed.ts_start,
                                user_ts_end: parsed.ts_end,
                                pinned_bos: job.pinned_bos.clone(),
                            },
                        )?;
                        q_inner.last_compute_dep = Some(done_dep);
                        let _ = job.batch_cdm_deps.push(done_dep, GFP_KERNEL);
                        job.microseq_flight = Some(fl);
                        Ok(())
                    }
                }
            }
            ParsedCmd::Render(mut parsed) => {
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
                        let r_lane = sched_q.render.as_mut().ok_or(EINVAL)?;
                        if r_lane.ordinal >= layout::MAX_WORK_GENERATION {
                            return Err(EOVERFLOW);
                        }
                        let (slot_idx, slot) = r_lane.acquire_slot(dev, &self.slots, fw)?;
                        let ordinal = r_lane.ordinal;
                        let ta_inner_write = r_lane.ta_inner_write;
                        let fr_inner_write = r_lane.fr_inner_write;
                        let first_on_queue = r_lane.first_on_queue;
                        let sksm_bound = r_lane.sksm_bound;
                        let ta_grid = r_lane.ta_grid;
                        let fr_grid = r_lane.fr_grid;
                        let ta_channel_idx = r_lane.ta_channel_idx;
                        let fr_channel_idx = r_lane.fr_channel_idx;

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

                        let Some(pools) = job.render_pools.as_mut() else {
                            r_lane.release_slot(slot_idx);
                            return Err(EINVAL);
                        };

                        let ts_vtx_start = parsed.ts_vtx_start.take();
                        let ts_vtx_end = parsed.ts_vtx_end.take();
                        let ts_frag_start = parsed.ts_frag_start.take();
                        let ts_frag_end = parsed.ts_frag_end.take();

                        job.last_render_cmd = Some((ordinal, parsed.cmd));
                        let kicked = stage_and_kick_render(
                            fw,
                            &self.sgx,
                            RenderKickInput {
                                vm,
                                pools,
                                cmd: &parsed.cmd,
                                fragment_attachment_count: parsed.fragment_attachment_count,
                                asid: job.asid,
                                priority: job.queue.priority(),
                                ta_channel_idx,
                                fr_channel_idx,
                                ta_grid,
                                fr_grid,
                                usc_exec_base: job.queue.usc_exec_base(),
                                storage: &r_lane.storage,
                                slot,
                                slot_idx,
                                ordinal,
                                ta_inner_write,
                                fr_inner_write,
                                first_on_queue,
                                sksm_bound,
                                ta_extra_deps: &ta_deps[..ta_dep_count],
                                fr_extra_deps: &fr_deps[..fr_dep_count],
                                user_ts_vtx_start: ts_vtx_start,
                                user_ts_vtx_end: ts_vtx_end,
                                user_ts_frag_start: ts_frag_start,
                                user_ts_frag_end: ts_frag_end,
                                pinned_bos: job.pinned_bos.clone(),
                            },
                        );
                        match kicked {
                            Ok(res) => {
                                let done_dep = DepToken::Grid(GridDependency {
                                    grid: fr_grid,
                                    milestone: ordinal + 1,
                                });
                                r_lane.ordinal += 1;
                                r_lane.ta_inner_write = res.new_ta_inner_write;
                                r_lane.fr_inner_write = res.new_fr_inner_write;
                                r_lane.first_on_queue = false;
                                r_lane.sksm_bound = true;
                                q_inner.last_render_dep = Some(done_dep);
                                let _ = job.batch_vdm_deps.push(done_dep, GFP_KERNEL);
                                job.render_flight = Some(res.flight);
                                Ok(())
                            }
                            Err(e) => {
                                r_lane.release_slot(slot_idx);
                                Err(e)
                            }
                        }
                    }
                    QueueBackend::Microsequence(ms_q) => {
                        let pools = job.render_pools.as_mut().ok_or(EINVAL)?;
                        let mut dep_slice = [DepToken::Grid(GridDependency {
                            grid: 0,
                            milestone: 0,
                        }); 2];
                        let mut dep_n = 0usize;
                        if let Some(d) = vdm_dep {
                            dep_slice[dep_n] = d;
                            dep_n += 1;
                        }
                        if let Some(d) = cdm_dep {
                            dep_slice[dep_n] = d;
                            dep_n += 1;
                        }
                        let ta_ch = ChannelIndex::for_work(job.queue.priority(), Stage::Tiling);
                        let fr_ch =
                            ChannelIndex::for_work(job.queue.priority(), Stage::Fragment);
                        let ts_vtx_start = parsed.ts_vtx_start.take();
                        let ts_vtx_end = parsed.ts_vtx_end.take();
                        let ts_frag_start = parsed.ts_frag_start.take();
                        let ts_frag_end = parsed.ts_frag_end.take();
                        let (fl, done_dep) = stage_and_kick_microseq_render(
                            fw,
                            &self.sgx,
                            ms_q,
                            MicroseqRenderKickInput {
                                vm,
                                pools,
                                cmd: &parsed.cmd,
                                vtx_attachments: &parsed.vtx_attachments,
                                frag_attachments: &parsed.frag_attachments,
                                asid: job.asid,
                                priority: job.queue.priority(),
                                ta_channel_idx: ta_ch,
                                fr_channel_idx: fr_ch,
                                usc_exec_base: job.queue.usc_exec_base(),
                                deps: &dep_slice[..dep_n],
                                user_ts_vtx_start: ts_vtx_start,
                                user_ts_vtx_end: ts_vtx_end,
                                user_ts_frag_start: ts_frag_start,
                                user_ts_frag_end: ts_frag_end,
                                pinned_bos: job.pinned_bos.clone(),
                            },
                        )?;
                        q_inner.last_render_dep = Some(done_dep);
                        let _ = job.batch_vdm_deps.push(done_dep, GFP_KERNEL);
                        job.microseq_flight = Some(fl);
                        Ok(())
                    }
                }
            }
        }
    }

    /// IRQ-driven completion pass executed on `system_highpri_wq`.
    fn poll_active_job(&self) {
        let mut st = self.state.lock();
        if st.stopped {
            return;
        }
        let Some(ref mut job) = st.active else {
            return;
        };

        let seq_before = self.notify_hub.seq();
        let vm = job.queue.vm().clone();

        let poll_outcome: Result<(bool, bool)> = {
            let mut fw = self.firmware.lock();
            if let Some(ref mut fl) = job.render_flight {
                match job.render_pools.as_deref_mut() {
                    Some(pools) => {
                        poll_render_flight(&vm, job.asid, pools, &mut fw, fl)
                            .map(|q| (q, fl.completed))
                    }
                    None => Err(EINVAL),
                }
            } else if let Some(ref mut fl) = job.compute_flight {
                poll_compute_flight(&mut fw, fl).map(|q| (q, fl.completed))
            } else if let Some(ref mut fl) = job.microseq_flight {
                poll_microseq_flight(
                    &vm,
                    job.asid,
                    job.render_pools.as_deref_mut(),
                    &mut fw,
                    fl,
                )
                .map(|q| (q, fl.completed))
            } else {
                Ok((true, true))
            }
        };

        match poll_outcome {
            Err(e) => {
                let finished = st.active.take().unwrap();
                drop(st);
                self.finish_job(finished, Err(e), true);
            }
            Ok((false, completed)) => {
                let seq_after = self.notify_hub.seq();
                drop(st);
                let delay = if seq_after != seq_before {
                    0usize
                } else if completed {
                    1usize
                } else {
                    msecs_to_jiffies(2) as usize
                };
                self.schedule_poll(delay);
            }
            Ok((true, _)) => {
                // Current command reached quiescence: release its work slot.
                self.release_completed_flights(job);

                if let Some(next_cmd) = job.remaining_cmds.pop() {
                    let dev = self.pdev.as_ref();
                    let next_seq = self.notify_hub.seq();
                    let queue = job.queue.clone();
                    let kick_res = {
                        let mut q_inner = queue.lock_inner();
                        let mut fw = self.firmware.lock();
                        if fw.has_crashed() {
                            Err(EIO)
                        } else {
                            self.kick_one_cmd(dev, job, &mut q_inner, &mut fw, next_cmd)
                        }
                    };
                    if let Err(e) = kick_res {
                        let finished = st.active.take().unwrap();
                        drop(st);
                        self.finish_job(finished, Err(e), true);
                        return;
                    }
                    drop(st);
                    let delay = if self.notify_hub.seq() != next_seq {
                        0usize
                    } else {
                        msecs_to_jiffies(2) as usize
                    };
                    self.schedule_poll(delay);
                } else {
                    let finished = st.active.take().unwrap();
                    drop(st);
                    let res = if finished.any_oom { Err(ENOMEM) } else { Ok(()) };
                    self.finish_job(finished, res, false);
                }
            }
        }
    }

    fn release_completed_flights(&self, job: &mut ActiveJob<'drm>) {
        if let Some(fl) = job.compute_flight.take() {
            if fl.quiescent {
                let mut q_inner = job.queue.lock_inner();
                if let QueueBackend::Scheduled(ref mut sched_q) = q_inner.backend {
                    sched_q.release_slot(fl.slot_idx);
                }
            }
        }
        if let Some(fl) = job.render_flight.take() {
            if fl.oom_reported {
                job.any_oom = true;
            }
            if fl.quiescent {
                let mut q_inner = job.queue.lock_inner();
                if let QueueBackend::Scheduled(ref mut sched_q) = q_inner.backend {
                    if let Some(r_lane) = sched_q.render.as_mut() {
                        r_lane.release_slot(fl.slot_idx);
                    }
                }
            }
        }
        job.microseq_flight = None;
    }

    /// Release all per-job hardware resources (render pools, slots, ASID) and
    /// optionally log failure diagnostics, without signaling `hw_fence` (used on
    /// immediate `start_job` errors before `drm_sched` owns the fence).
    fn cleanup_job_resources(
        &self,
        job: &mut ActiveJob<'drm>,
        result: Result,
        log_failure: bool,
    ) {
        let dev = self.pdev.as_ref();
        let vm = job.queue.vm().clone();

        if let Err(e) = result {
            if log_failure {
                let q_inner = job.queue.lock_inner();
                let fw = self.firmware.lock();
                self.log_submit_failure(dev, &job.queue, &q_inner, &fw, job.asid, e);
                if let Some((ord, c)) = job.last_render_cmd {
                    let (ta_drv, fr_drv, ta_st, fr_st) = if let Some(ref fl) = job.render_flight {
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
                        "gravity: FAIL render-vm bg_pa={:?} eot_pa={:?} vdm_pa={:?} scis_pa={:?} db_pa={:?} mapped_pgs={}\n",
                        vm.translate(if c.bg.usc == 0 { 0 } else { job.queue.usc_exec_base() + u64::from(c.bg.usc) }),
                        vm.translate(if c.eot.usc == 0 { 0 } else { job.queue.usc_exec_base() + u64::from(c.eot.usc) }),
                        vm.translate(c.vdm_ctrl_stream_base),
                        vm.translate(c.isp_scissor_base),
                        vm.translate(c.isp_dbias_base),
                        vm.mapped_pages()
                    );
                    dev_err!(
                        dev,
                        "gravity: FAIL render ord={} batch={} has_cl={} {}x{} L={} S={} ut={}x{} ssz={} fl={:#x} zls={:#x} d={:#x} st={:#x} smp=({:#x},{}) vh=({:#x},{:#x},{:#x}) fh=({:#x},{:#x},{:#x}) bg=({:#x},{:#x}) eot=({:#x},{:#x}) scis={:#x} db={:#x} ocl={:#x} vdm={:#x} drv=[{:#x},{:#x}] st0=[{:#x},{:#x}]\n",
                        ord, job.batch_len, job.has_compute, c.width_px, c.height_px, c.layers, c.samples,
                        c.utile_width_px, c.utile_height_px, c.sample_size_B,
                        c.flags, c.zls_ctrl, c.depth.base, c.stencil.base,
                        c.sampler_heap, c.sampler_count,
                        c.vertex_helper.binary, c.vertex_helper.data, c.vertex_helper.cfg,
                        c.fragment_helper.binary, c.fragment_helper.data, c.fragment_helper.cfg,
                        c.bg.usc, c.bg.rsrc_spec, c.eot.usc, c.eot.rsrc_spec,
                        c.isp_scissor_base, c.isp_dbias_base, c.isp_oclqry_base, c.vdm_ctrl_stream_base,
                        ta_drv, fr_drv, ta_st, fr_st
                    );
                }
            }
        } else {
            self.check_post_submit_uat_fault(dev, &vm);
        }

        if let Some(pools) = job.render_pools.take() {
            vm.put_render_pools(pools);
        }
        self.release_completed_flights(job);
        let _ = self.slots.unpin_vm_asid(job.asid, vm.id());
    }

    /// Finalize an active hardware job, clean up resources, set any error on
    /// `hw_fence`, and signal `hw_fence` so `drm_gpu_scheduler` completes the
    /// job and signals userspace out-syncs.
    fn finish_job(&self, mut job: ActiveJob<'drm>, result: Result, log_failure: bool) {
        self.cleanup_job_resources(&mut job, result, log_failure);
        if let Err(e) = result {
            job.hw_fence.set_error(e);
        }
        job.hw_fence.signal();
        // `_work_guard` drops here -> `vm.end_work()` flushes deferred unmaps.
    }

    /// Invoked from `drm_gpu_scheduler`'s `timedout_job` watchdog callback.
    fn handle_timeout(&self) -> sched::Status {
        let active = self.state.lock().active.take();
        if let Some(job) = active {
            dev_err!(
                self.pdev.as_ref(),
                "{}: drm_sched job timed out (queue={} cl={} render={} ms={})\n",
                self.chip.name,
                job.queue.id(),
                u8::from(job.compute_flight.is_some()),
                u8::from(job.render_flight.is_some()),
                u8::from(job.microseq_flight.is_some()),
            );
            self.finish_job(job, Err(ETIMEDOUT), true);
        }
        if self.firmware.lock().has_crashed() {
            sched::Status::NoDevice
        } else {
            sched::Status::Nominal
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
        let vm = queue.vm();
        let info_lo = self
            .sgx
            .try_read(sgx::UAT_FAULT_INFO_LO)
            .map_or(0u32, |r| r.into_raw());
        let info_hi = self
            .sgx
            .try_read(sgx::UAT_FAULT_INFO_HI)
            .map_or(0u32, |r| r.into_raw());
        let addr_lo = self
            .sgx
            .try_read(sgx::UAT_FAULT_ADDR_LO)
            .map_or(0u32, |r| r.into_raw());
        let addr_hi = self
            .sgx
            .try_read(sgx::UAT_FAULT_ADDR_HI)
            .map_or(0u32, |r| r.into_raw());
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
                let cd = fw.read_fw_u32(sched_q.storage.pointers_va).unwrap_or(0);
                let cr = fw
                    .read_fw_u32(sched_q.storage.pointers_va + 0x30)
                    .unwrap_or(0);
                let cw = fw
                    .read_fw_u32(sched_q.storage.pointers_va + 0x40)
                    .unwrap_or(0);
                let (td, tr, tw, fd, fr, fw_w, tg, fg) = if let Some(ref r) = sched_q.render {
                    (
                        fw.read_fw_u32(r.storage.ta_pointers_va).unwrap_or(0),
                        fw.read_fw_u32(r.storage.ta_pointers_va + 0x30).unwrap_or(0),
                        fw.read_fw_u32(r.storage.ta_pointers_va + 0x40).unwrap_or(0),
                        fw.read_fw_u32(r.storage.fr_pointers_va).unwrap_or(0),
                        fw.read_fw_u32(r.storage.fr_pointers_va + 0x30).unwrap_or(0),
                        fw.read_fw_u32(r.storage.fr_pointers_va + 0x40).unwrap_or(0),
                        r.ta_grid,
                        r.fr_grid,
                    )
                } else {
                    (0, 0, 0, 0, 0, 0, 255u8, 255u8)
                };
                (cd, cr, cw, td, tr, tw, fd, fr, fw_w, tg, fg)
            }
            QueueBackend::Microsequence(ms_q) => (
                fw.read_fw_u32(ms_q.cl.driver_stamp_va).unwrap_or(0),
                ms_q.cl.write_idx,
                ms_q.cl.stamp_value,
                fw.read_fw_u32(ms_q.ta.driver_stamp_va).unwrap_or(0),
                ms_q.ta.write_idx,
                ms_q.ta.stamp_value,
                fw.read_fw_u32(ms_q.fr.driver_stamp_va).unwrap_or(0),
                ms_q.fr.write_idx,
                ms_q.fr.stamp_value,
                ms_q.ta.event_slot as u8,
                ms_q.fr.event_slot as u8,
            ),
        };
        dev_err!(
            dev,
            "{}: submit failed ({:?}) asid={} grids=[cl={},ta={},fr={}] UAT_FAULT_INFO={:#x} (u={:#x} slot={} r={}) fault_va={:#x} vm_pa={:?} cl=[{},{},{}] ta=[{},{},{}] fr=[{},{},{}]\n",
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
            vm.translate(fault_va),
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

    fn check_post_submit_uat_fault(&self, dev: &Device<Bound>, vm: &Vm<'_>) {
        if self.chip.is_dual_asc() {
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
        if info != 0 {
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
                "{}: post-submit UAT_FAULT_INFO={:#x} UAT_FAULT_ADDR={:#x} (va={:#x} vm_pa={:?})\n",
                self.chip.name,
                info,
                addr,
                addr << 6,
                vm.translate(addr << 6),
            );
        }
    }
}

/// One `drm_gpu_scheduler` job representing a validated `DRM_IOCTL_ASAHI_SUBMIT`
/// batch on a persistent [`Queue`].
pub(crate) struct GravityJob<'drm> {
    shared: Arc<GravityExecShared<'drm>>,
    queue: Option<Arc<Queue<'drm>>>,
    /// Commands stored in reverse order so `start_job` / `poll_active_job` pop in O(1).
    cmds: KVec<ParsedCmd>,
    pinned_bos: Option<Arc<KVec<ARef<Bo>>>>,
    work_guard: Option<VmWorkGuard<'drm>>,
    has_compute: bool,
    has_render: bool,
}

impl<'drm> GravityJob<'drm> {
    /// Build a [`GravityJob`] from a validated command batch, acquiring the
    /// VM's in-flight work guard and BO snapshot at submit time.
    pub(crate) fn new(
        shared: Arc<GravityExecShared<'drm>>,
        queue: Arc<Queue<'drm>>,
        mut cmds: KVec<ParsedCmd>,
    ) -> Result<Self> {
        let has_compute = cmds.iter().any(|c| matches!(c, ParsedCmd::Compute(_)));
        let has_render = cmds.iter().any(|c| matches!(c, ParsedCmd::Render(_)));
        cmds.reverse();
        let (work_guard, pinned_bos) = VmWorkGuard::acquire(queue.vm().clone())?;
        Ok(Self {
            shared,
            queue: Some(queue),
            cmds,
            pinned_bos: Some(pinned_bos),
            work_guard: Some(work_guard),
            has_compute,
            has_render,
        })
    }
}

impl<'drm> sched::JobImpl for GravityJob<'drm> {
    fn run(job: &mut sched::Job<Self>) -> Result<Option<Fence>> {
        let Some(queue) = job.queue.take() else {
            return Err(EINVAL);
        };
        let Some(pinned_bos) = job.pinned_bos.take() else {
            return Err(EINVAL);
        };
        let Some(work_guard) = job.work_guard.take() else {
            return Err(EINVAL);
        };
        let cmds = core::mem::replace(&mut job.cmds, KVec::new());
        let fence = job.shared.start_job(
            queue,
            cmds,
            pinned_bos,
            work_guard,
            job.has_compute,
            job.has_render,
        )?;
        Ok(Some(fence))
    }

    fn timed_out(job: &mut sched::Job<Self>) -> sched::Status {
        job.shared.handle_timeout()
    }

    fn cancel(job: &mut sched::Job<Self>) {
        // Release queue, BO pins, and VM in-flight guard for canceled jobs so
        // no GEM BO or VM reference survives teardown.
        job.cmds.clear();
        let _ = job.pinned_bos.take();
        let _ = job.work_guard.take();
        let _ = job.queue.take();
    }
}

/// Queue a validated `DRM_IOCTL_ASAHI_SUBMIT` batch onto `queue`'s
/// `drm_gpu_scheduler` entity, attaching all `in_fences` as async scheduler
/// dependencies and installing `s_fence->finished` onto all `out_syncs`
/// before returning immediately to userspace.
pub(crate) fn enqueue_submit_batch<'drm>(
    shared: &Arc<GravityExecShared<'drm>>,
    queue: &Arc<Queue<'drm>>,
    in_fences: KVec<Fence>,
    out_syncs: KVec<OutSync>,
    cmds: KVec<ParsedCmd>,
) -> Result {
    let shared_bos = queue.vm().snapshot_shared_bos()?;
    let job = GravityJob::new(shared.clone(), queue.clone(), cmds)?;
    queue.submit_job(job, shared_bos, in_fences, out_syncs)
}
