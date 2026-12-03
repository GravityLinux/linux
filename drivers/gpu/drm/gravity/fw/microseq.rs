// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Shared parameter structures and common wire helpers for the unified
//! Microsequence submission backend serving both M1/M2 (`G13`/`G14`, pinned
//! `13.5.0`) and Base M4 (`G16G`).
//!
//! Per-generation wire encodings live strictly in `hw/g16g.rs` and
//! `hw/g13_g14.rs`, dispatched through [`crate::hw::MicroseqCodec`].

use kernel::uapi;

use crate::fw::{
    proto::Stage,
    WireError, //
};

/// Maximum number of attachments carried in one microsequence stage command.
pub(crate) const MICROSEQ_MAX_ATTACHMENTS: usize = 16;

/// Maximum byte sizes for staging buffers shared across all microsequence chips.
pub(crate) const MICROSEQ_MAX_QUEUE_BYTES: usize = 0xc0;
pub(crate) const MICROSEQ_MAX_POINTERS_BYTES: usize = 0x80;
pub(crate) const MICROSEQ_MAX_CONTEXT_BYTES: usize = 0x40;
pub(crate) const MICROSEQ_MAX_NOTIFIER_BYTES: usize = 0x100;
pub(crate) const MICROSEQ_MAX_OUTER_SLOT_BYTES: usize = 0x40;
pub(crate) const MICROSEQ_MAX_BARRIER_BYTES: usize = 0x40;
pub(crate) const MICROSEQ_MAX_INIT_BM_BYTES: usize = 0x40;
pub(crate) const MICROSEQ_MAX_COMPUTE_WORK_BYTES: usize = 0xa00;
pub(crate) const MICROSEQ_MAX_TILING_WORK_BYTES: usize = 0xa00;
pub(crate) const MICROSEQ_MAX_FRAGMENT_WORK_BYTES: usize = 0xe00;
pub(crate) const MICROSEQ_MAX_PROGRAM_BYTES: usize = 0x400;

/// One validated attachment descriptor forwarded into `13.5.0` microsequence ops.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct MicroseqAttachment {
    pub(crate) pointer: u64,
    pub(crate) size: u32,
    pub(crate) order: u16,
    pub(crate) flags: u16,
}

/// Parameters for encoding a per-queue metadata record (`QueueInfo` / `Queue`).
#[derive(Copy, Clone, Debug)]
pub(crate) struct MicroseqQueueParams {
    pub(crate) pointers_va: u64,
    pub(crate) ring_va: u64,
    pub(crate) jobs_va: u64,
    pub(crate) private_va: u64,
    pub(crate) context_va: u64,
    pub(crate) uuid: u32,
    pub(crate) priority: u32,
    pub(crate) is_compute: bool,
}

/// Parameters for encoding one outer TX work-channel entry (`PipeMsg` / `Channel`).
#[derive(Copy, Clone, Debug)]
pub(crate) struct MicroseqOuterSlotParams {
    pub(crate) stage: Stage,
    pub(crate) queue_va: u64,
    pub(crate) head: u16,
    pub(crate) event_slot: u32,
    pub(crate) is_first: bool,
    pub(crate) tag: u64,
}

/// Parameters for encoding a 64-byte (`0x40`) inner-ring `WaitBarrier` / `Dependency`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct MicroseqBarrierParams {
    pub(crate) wait_stamp_va: u64,
    pub(crate) wait_value: u32,
    pub(crate) wait_event_slot: u32,
    pub(crate) stamp_self: u32,
    pub(crate) uuid: u32,
    pub(crate) external: bool,
    pub(crate) wait_fw_ts: bool,
    pub(crate) internal_barrier_type: u32,
}

/// Parameters for encoding a 64-byte (`0x40`) inner-ring `InitBuffer` / `tiling_prelude`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct MicroseqInitBmParams {
    pub(crate) asid: u32,
    pub(crate) pb_slot: u32,
    pub(crate) block_count: u32,
    pub(crate) manager_va: u64,
    pub(crate) stamp_value: u32,
}

/// Full compute command + firmware-address bundle passed to [`crate::hw::MicroseqCodec`].
#[derive(Copy, Clone)]
pub(crate) struct MicroseqComputeParams<'a> {
    pub(crate) cmd: &'a uapi::drm_asahi_cmd_compute,
    pub(crate) usc_exec_base: u64,
    pub(crate) asid: u32,
    pub(crate) counter: u64,
    pub(crate) ordinal: u32,
    pub(crate) uuid: u32,
    pub(crate) event_slot: u32,
    pub(crate) event_generation: u32,
    pub(crate) stamp_value: u32,
    pub(crate) work_va: u64,
    pub(crate) register_alias_va: u64,
    pub(crate) microseq_va: u64,
    pub(crate) queue_va: u64,
    pub(crate) stats_va: u64,
    pub(crate) notifier_va: u64,
    pub(crate) support_va: u64,
    pub(crate) driver_stamp_va: u64,
    pub(crate) fw_stamp_va: u64,
    pub(crate) ts_start_va: u64,
    pub(crate) ts_end_va: u64,
    pub(crate) user_ts_start_va: u64,
    pub(crate) user_ts_end_va: u64,
    pub(crate) save_area_va: u64,
    pub(crate) scratch_va: u64,
    pub(crate) marker_va: u64,
    pub(crate) cdm_entry_va: Option<u64>,
    pub(crate) attachments: &'a [MicroseqAttachment],
}

/// Full 3D render command + firmware-address bundle passed to [`crate::hw::MicroseqCodec`].
#[derive(Copy, Clone)]
pub(crate) struct MicroseqRenderParams<'a> {
    pub(crate) cmd: &'a uapi::drm_asahi_cmd_render,
    pub(crate) usc_exec_base: u64,
    pub(crate) asid: u32,
    pub(crate) ta_counter: u64,
    pub(crate) fr_counter: u64,
    pub(crate) ta_uuid: u32,
    pub(crate) fr_uuid: u32,
    pub(crate) ta_event_slot: u32,
    pub(crate) fr_event_slot: u32,
    pub(crate) ta_event_gen: u32,
    pub(crate) fr_event_gen: u32,
    pub(crate) ta_stamp: u32,
    pub(crate) fr_stamp: u32,
    pub(crate) ta_work_va: u64,
    pub(crate) ta_register_alias_va: u64,
    pub(crate) ta_microseq_va: u64,
    pub(crate) ta_queue_va: u64,
    pub(crate) ta_stats_va: u64,
    pub(crate) fr_work_va: u64,
    pub(crate) fr_register_alias_va: u64,
    pub(crate) fr_microseq_va: u64,
    pub(crate) fr_queue_va: u64,
    pub(crate) fr_stats_va: u64,
    pub(crate) notifier_va: u64,
    pub(crate) support_va: u64,
    pub(crate) shared_tail_ta_va: u64,
    pub(crate) shared_tail_fr_va: u64,
    pub(crate) ta_driver_stamp_va: u64,
    pub(crate) ta_fw_stamp_va: u64,
    pub(crate) fr_driver_stamp_va: u64,
    pub(crate) fr_fw_stamp_va: u64,
    pub(crate) ta_ts_start_va: u64,
    pub(crate) ta_ts_end_va: u64,
    pub(crate) fr_ts_start_va: u64,
    pub(crate) fr_ts_end_va: u64,
    pub(crate) user_ts_vtx_start_va: u64,
    pub(crate) user_ts_vtx_end_va: u64,
    pub(crate) user_ts_frag_start_va: u64,
    pub(crate) user_ts_frag_end_va: u64,
    pub(crate) pb_slot: u32,
    pub(crate) manager_va: u64,
    pub(crate) scene_va: u64,
    pub(crate) empty_buffer_va: u64,
    pub(crate) scene_slot: u64,
    pub(crate) cycle: u64,
    pub(crate) tilemap_va: u64,
    pub(crate) heapmeta_va: u64,
    pub(crate) layermeta_va: u64,
    pub(crate) tpc_va: u64,
    pub(crate) tpc_size: u64,
    pub(crate) deflake_1_va: u64,
    pub(crate) deflake_2_va: u64,
    pub(crate) deflake_3_va: u64,
    pub(crate) ta_status_va: u64,
    pub(crate) fr_status_va: u64,
    pub(crate) aux_fb_va: u64,
    pub(crate) vtx_attachments: &'a [MicroseqAttachment],
    pub(crate) frag_attachments: &'a [MicroseqAttachment],
    pub(crate) core_mask: u64,
    pub(crate) tiling_control: u32,
    pub(crate) mesh_payload_va: Option<u64>,
}

/// 24-byte (`0x18`) `NotifierList` / `Jobs` intrusive list head shared by M1/M2 and `G16G`.
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct NotifierList {
    pub(crate) pad_00: [u8; 8],
    pub(crate) head: crate::fw::FwPtr<NotifierList>,
    pub(crate) pad_10: [u8; 8],
}

// SAFETY: `NotifierList` is `#[repr(C)]`, `align == 1`, `FwPtr` + byte arrays.
unsafe impl crate::fw::WireStruct for NotifierList {}

impl NotifierList {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) const fn new(self_va: u64) -> Self {
        Self {
            pad_00: [0; 8],
            head: crate::fw::FwPtr::from_va(self_va),
            pad_10: [0; 8],
        }
    }
}

const _: () = {
    assert!(NotifierList::SIZE == 0x18);
    assert!(core::mem::offset_of!(NotifierList, head) == 0x08);
};

/// Encode the shared 24-byte (`0x18`) [`NotifierList`] head.
pub(crate) fn encode_notifier_list(self_va: u64, out: &mut [u8]) -> Result<usize, WireError> {
    let rec = NotifierList::new(self_va);
    if out.len() < NotifierList::SIZE {
        return Err(WireError::InvalidSize);
    }
    out[..NotifierList::SIZE].copy_from_slice(crate::fw::WireStruct::wire_as_bytes(&rec));
    Ok(NotifierList::SIZE)
}

/// 64-byte (`0x40`) M1/M2 (`G13`/`G14`) Dekker handoff header (`HND0`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct DekkerHandoffHeader {
    pub(crate) magic: [u8; 4],
    pub(crate) version: [u8; 4],
    pub(crate) lock_ap: [u8; 4],
    pub(crate) lock_fw: [u8; 4],
    pub(crate) turn: [u8; 4],
    pub(crate) cur_slot: [u8; 4],
    pub(crate) pad_18: [u8; 0x28],
}

impl DekkerHandoffHeader {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) const fn new() -> Self {
        Self {
            magic: *b"HND0",
            version: 1u32.to_le_bytes(),
            lock_ap: [0; 4],
            lock_fw: [0; 4],
            turn: [0; 4],
            cur_slot: [0; 4],
            pad_18: [0; 0x28],
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE) }
    }
}

// `13.5.0` outer work-channel message (`PipeMsg`: `0x30` B on `G13`, `0x40` B on `G14`/`G14X`).
wire_struct_variants! {
    variants: [
        PipeMsgG13 => G13 { size: 0x30, offsets: [pipe_type == 0x00, work_queue == 0x04, wptr == 0x0c, event_slot == 0x10, is_new == 0x14] },
        PipeMsgG14 => G14 { size: 0x40, offsets: [pipe_type == 0x00, work_queue == 0x04, wptr == 0x0c, event_slot == 0x10, is_new == 0x14] },
    ];
    fields: {
        pub(crate) pipe_type: [u8; 4] = [0; 4],
        pub(crate) work_queue: [u8; 8] = [0; 8],
        pub(crate) wptr: [u8; 4] = [0; 4],
        pub(crate) event_slot: [u8; 4] = [0; 4],
        pub(crate) is_new: u8 = 0,
        [G13] pub(crate) pad: [u8; 0x1b] = [0; 0x1b],
        [G14] pub(crate) pad: [u8; 0x2b] = [0; 0x2b],
    }
}

macro_rules! impl_pipe_msg_g13_g14 {
    ($($ty:ident),+) => {
        $(
            impl $ty {
                pub(crate) fn new(
                    pipe_type: u32,
                    queue_va: u64,
                    wptr: u32,
                    event_slot: u32,
                    is_new: bool,
                ) -> Self {
                    Self {
                        pipe_type: pipe_type.to_le_bytes(),
                        work_queue: queue_va.to_le_bytes(),
                        wptr: wptr.to_le_bytes(),
                        event_slot: event_slot.to_le_bytes(),
                        is_new: is_new as u8,
                        ..Self::default()
                    }
                }
            }
        )+
    };
}

impl_pipe_msg_g13_g14!(PipeMsgG13, PipeMsgG14);

// `13.5.0` BufferManager `Info` descriptor (`G13`/`G14` `0xbc` B, `G14X` `0xc0` B with `unk_1c`).
wire_struct_variants! {
    variants: [
        BufferInfoG13 => G13 { size: 0xbc, offsets: [cur_id == 0x0c, page_list == 0x1c, block_list == 0x38, counter == 0x64] },
        BufferInfoG14X => G14X { size: 0xc0, offsets: [cur_id == 0x0c, page_list == 0x20, block_list == 0x3c, counter == 0x68] },
    ];
    fields: {
        pub(crate) gpu_counter: [u8; 4] = [0; 4],
        pub(crate) unk_4: [u8; 4] = [0; 4],
        pub(crate) last_id: [u8; 4] = [0; 4],
        pub(crate) cur_id: [u8; 4] = u32::MAX.to_le_bytes(),
        pub(crate) unk_10: [u8; 4] = [0; 4],
        pub(crate) gpu_counter2: [u8; 4] = [0; 4],
        pub(crate) unk_18: [u8; 4] = [0; 4],
        [G14X] pub(crate) unk_1c: [u8; 4] = [0; 4],
        pub(crate) page_list: [u8; 8] = [0; 8],
        pub(crate) page_list_size: [u8; 4] = [0; 4],
        pub(crate) page_count: [u8; 4] = [0; 4],
        pub(crate) max_blocks: [u8; 4] = [0; 4],
        pub(crate) block_count: [u8; 4] = [0; 4],
        pub(crate) unk_38: [u8; 4] = [0; 4],
        pub(crate) block_list: [u8; 8] = [0; 8],
        pub(crate) block_ctl: [u8; 8] = [0; 8],
        pub(crate) last_page: [u8; 4] = [0; 4],
        pub(crate) gpu_page_ptr1: [u8; 4] = [0; 4],
        pub(crate) gpu_page_ptr2: [u8; 4] = [0; 4],
        pub(crate) unk_58: [u8; 4] = [0; 4],
        pub(crate) block_size: [u8; 4] = [0; 4],
        pub(crate) unk_60: [u8; 8] = [0; 8],
        pub(crate) counter: [u8; 8] = [0; 8],
        pub(crate) unk_70: [u8; 4] = [0; 4],
        pub(crate) unk_74: [u8; 4] = [0; 4],
        pub(crate) unk_78: [u8; 4] = [0; 4],
        pub(crate) unk_7c: [u8; 4] = [0; 4],
        pub(crate) unk_80: [u8; 4] = 1u32.to_le_bytes(),
        pub(crate) max_pages: [u8; 4] = [0; 4],
        pub(crate) max_pages_nomemless: [u8; 4] = [0; 4],
        pub(crate) unk_8c: [u8; 4] = [0; 4],
        pub(crate) unk_90: [u8; 0x30] = [0; 0x30],
    }
}

macro_rules! impl_buffer_info_g13_g14 {
    ($($ty:ident),+) => {
        $(
            impl $ty {
                #[expect(clippy::too_many_arguments)]
                pub(crate) fn new(
                    page_list_va: u64,
                    block_list_va: u64,
                    block_ctl_va: u64,
                    counter_va: u64,
                    block_size: u32,
                    init_blocks: u32,
                    init_pages: u32,
                    max_blocks: u32,
                    max_pages: u32,
                    max_pages_nomemless: u32,
                ) -> Self {
                    Self {
                        page_list: page_list_va.to_le_bytes(),
                        page_list_size: (max_pages * 4).to_le_bytes(),
                        page_count: init_pages.to_le_bytes(),
                        max_blocks: max_blocks.to_le_bytes(),
                        block_count: init_blocks.to_le_bytes(),
                        block_list: block_list_va.to_le_bytes(),
                        block_ctl: block_ctl_va.to_le_bytes(),
                        last_page: init_pages.saturating_sub(1).to_le_bytes(),
                        block_size: block_size.to_le_bytes(),
                        counter: counter_va.to_le_bytes(),
                        max_pages: max_pages.to_le_bytes(),
                        max_pages_nomemless: max_pages_nomemless.to_le_bytes(),
                        ..Self::default()
                    }
                }
            }
        )+
    };
}

impl_buffer_info_g13_g14!(BufferInfoG13, BufferInfoG14X);

// `13.5.0` BufferManager `Scene` descriptor (`0x48` B on `G13`/`G14` and `G14X`).
wire_struct_variants! {
    variants: [
        BufferSceneG13 => G13 { size: 0x48, offsets: [user_buffer == 0x18, stats == 0x2c] },
        BufferSceneG14X => G14X { size: 0x48, offsets: [control_word == 0x00, user_buffer == 0x28, stats == 0x3c] },
    ];
    fields: {
        [G14X] pub(crate) control_word: [u8; 8] = [0; 8],
        [G14X] pub(crate) control_word2: [u8; 8] = [0; 8],
        pub(crate) pass_page_count: [u8; 4] = [0; 4],
        pub(crate) unk_4: [u8; 4] = [0; 4],
        pub(crate) unk_8: [u8; 8] = [0; 8],
        pub(crate) unk_10: [u8; 8] = [0; 8],
        pub(crate) user_buffer: [u8; 8] = [0; 8],
        pub(crate) unk_20: [u8; 4] = [0; 4],
        pub(crate) unk_28: [u8; 8] = [0; 8],
        pub(crate) stats: [u8; 8] = [0; 8],
        pub(crate) total_page_count: [u8; 4] = [0; 4],
        [G13] pub(crate) unk_30: [u8; 8] = [0; 8],
        [G13] pub(crate) unk_38: [u8; 8] = [0; 8],
    }
}

impl BufferSceneG13 {
    pub(crate) fn new(user_buffer_va: u64, stats_va: u64) -> Self {
        Self {
            user_buffer: user_buffer_va.to_le_bytes(),
            stats: stats_va.to_le_bytes(),
            ..Self::default()
        }
    }
}

impl BufferSceneG14X {
    pub(crate) fn new(control_word_va: u64, user_buffer_va: u64, stats_va: u64) -> Self {
        Self {
            control_word: control_word_va.to_le_bytes(),
            control_word2: (control_word_va + 4).to_le_bytes(),
            user_buffer: user_buffer_va.to_le_bytes(),
            stats: stats_va.to_le_bytes(),
            ..Self::default()
        }
    }
}

const _: () = {
    assert!(DekkerHandoffHeader::SIZE == 0x40);
    assert!(core::mem::align_of::<DekkerHandoffHeader>() == 1);
};
