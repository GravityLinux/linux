// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Stateless per-queue and outer-ring wire codecs (`QueueContext`,
//! `QueueRecord`, `QueuePointers`, `JobListHeader`, `OuterRingSlot`,
//! `EventSignalItem`, and ring counter arithmetic).
//!
//! Cross-chip wire structures (`QueueContext`, `QueueRecord`, `QueuePointers`)
//! are generated from single field tables across all supported Apple AGX
//! generations (`G13`..`G17G`) via [`wire_struct_variants!`].

#![expect(dead_code)]

use crate::fw::{
    proto::{
        layout,
        QueuePriority,
        Stage,
        WorkOpcode, //
    },
    WireError, //
};

/// Offset of the firmware completion cursor inside `QueuePointers`.
pub(crate) const POINTER_DONE_OFFSET: u64 = 0x00;
/// Offset of the firmware read cursor inside `QueuePointers`.
pub(crate) const POINTER_READ_OFFSET: u64 = 0x30;
/// Offset of the host write cursor inside `QueuePointers`.
pub(crate) const POINTER_WRITE_OFFSET: u64 = 0x40;

// Per-queue opaque context control header (`0x40` bytes):
// - `QueueContextG13`: M1/M2 (`tail_sentinel = 0xff` @ `+0x1e`, `mode_flag = 2` @ `+0x23`).
// - `QueueContextG16`: M4/A18/M5 (`mode_flag = 2` @ `+0x26`, `tail_sentinel = 0xff` @ `+0x33`).
wire_struct_variants! {
    variants: [
        QueueContextG13 => G13 {
            size: 0x40,
            offsets: [sentinel == 0x00, state_flag == 0x05, tail_sentinel == 0x1e, mode_flag == 0x23],
        },
        QueueContextG16 => G16C {
            size: 0x40,
            offsets: [sentinel == 0x00, state_flag == 0x05, mode_flag == 0x26, tail_sentinel == 0x33],
        },
    ];
    fields: {
        pub(crate) sentinel: [u8; 2] = [0xff; 2],
        pub(crate) pad_02: [u8; 3] = [0; 3],
        pub(crate) state_flag: [u8; 1] = [1],
        [G13] pub(crate) pad_06: [u8; 0x18] = [0; 0x18],
        [G13] pub(crate) tail_sentinel: [u8; 1] = [0xff],
        [G13] pub(crate) pad_1f: [u8; 0x04] = [0; 0x04],
        [G13] pub(crate) mode_flag: [u8; 1] = [2],
        [G13] pub(crate) pad_24: [u8; 0x1c] = [0; 0x1c],
        [G16C] pub(crate) pad_06: [u8; 0x20] = [0; 0x20],
        [G16C] pub(crate) mode_flag: [u8; 1] = [2],
        [G16C] pub(crate) pad_27: [u8; 0x0c] = [0; 0x0c],
        [G16C] pub(crate) tail_sentinel: [u8; 1] = [0xff],
        [G16C] pub(crate) pad_34: [u8; 0x0c] = [0; 0x0c],
    }
}

/// Aliases for the M4/A18/M5 `QueueContext` layout (`G16G`..`G17G` are identical).
pub(crate) type QueueContext = QueueContextG16;
pub(crate) type QueueContextG16G = QueueContextG16;

/// Firmware scheduling weight parameters associated with a [`QueuePriority`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct QueuePriorityProfile {
    pub(crate) priority: u32,
    pub(crate) mask_word: u64,
    pub(crate) sched_flag: u32,
    pub(crate) weight_class: u32,
}

impl QueuePriorityProfile {
    /// Return the firmware priority parameters for `priority`.
    pub(crate) const fn for_priority(priority: QueuePriority) -> Self {
        let (mask_word, sched_flag, weight_class) = match priority {
            QueuePriority::Realtime => (0xffff_ffff_ffff_0000, 1, 1),
            QueuePriority::High => (0xffff_ffff_0000_0000, 0, 0),
            QueuePriority::Normal => (0xffff_0000_0000_0000, 0, 2),
            QueuePriority::Background => (0x0000_0000_0000_0000, 0, 3),
        };
        Self {
            priority: priority as u32,
            mask_word,
            sched_flag,
            weight_class,
        }
    }
}

/// Logical parameters used to encode a versioned `QueueRecord`.
#[derive(Copy, Clone, Debug)]
pub(crate) struct QueueParameters {
    pub(crate) pointers_va: u64,
    pub(crate) ring_va: u64,
    pub(crate) job_list_va: u64,
    pub(crate) context_va: u64,
    pub(crate) uuid: u32,
    pub(crate) priority: QueuePriority,
    pub(crate) aux_flags: u32,
}

// Per-lane queue metadata record across every Apple AGX generation:
// - `QueueRecordG13`: `0xb8` B (`G13`/`G14`: `gpu_buf` @ `+0x18`, `unk_84_0` @ `+0x84`, `context` @ `+0xa4`, `unk_b0` @ `+0xb4`).
// - `QueueRecordG14X`: `0xb0` B (`gpu_buf` @ `+0x18`, `context` @ `+0xa0`).
// - `QueueRecordG16G`: `0xb0` B (`gpu_buf` @ `+0x18`, `context` @ `+0xa4`, `pad_a4` @ `+0xac`).
// - `QueueRecordG16C`: `0xa8` B (`G16S`/`G16C`: `context` @ `+0x9c`).
// - `QueueRecordG17P`: `0xac` B (`context` @ `+0x9c`, `pad_a8` @ `+0xa8`).
// - `QueueRecordG17G`: `0x80` B compact M5 layout (`limit` @ `+0x1c`, `control` @ `+0x70`).
wire_struct_variants! {
    variants: [
        QueueRecordG13 => G13 {
            size: 0xb8,
            offsets: [pointers == 0x00, ring == 0x08, jobs == 0x10, gpu_buf == 0x18, priority == 0x30, uuid == 0x50, context == 0xa4],
        },
        QueueRecordG14X => G14X {
            size: 0xb0,
            offsets: [pointers == 0x00, ring == 0x08, jobs == 0x10, gpu_buf == 0x18, context == 0xa0],
        },
        QueueRecordG16G => G16G {
            size: 0xb0,
            offsets: [pointers == 0x00, ring == 0x08, jobs == 0x10, gpu_buf == 0x18, priority == 0x30, weight_class == 0x48, uuid == 0x50, context == 0xa4],
        },
        QueueRecordG16C => G16C {
            size: 0xa8,
            offsets: [pointers == 0x00, ring == 0x08, jobs == 0x10, priority == 0x28, uuid == 0x48, context == 0x9c],
        },
        QueueRecordG17P => G17P {
            size: 0xac,
            offsets: [pointers == 0x00, ring == 0x08, jobs == 0x10, context == 0x9c, pad_a8 == 0xa8],
        },
        QueueRecordG17G => G17G {
            size: 0x80,
            offsets: [pointers == 0x00, ring == 0x08, jobs == 0x10, limit == 0x1c, control == 0x70],
        },
    ];
    fields: {
        pub(crate) pointers: [u8; 8] = [0; 8],
        pub(crate) ring: [u8; 8] = [0; 8],
        pub(crate) jobs: [u8; 8] = [0; 8],
        [G13, G14X, G16G] pub(crate) gpu_buf: [u8; 8] = [0; 8],
        [!G17G] pub(crate) gpu_rptr1: [u8; 4] = [0; 4],
        [!G17G] pub(crate) gpu_rptr2: [u8; 4] = [0; 4],
        [!G17G] pub(crate) gpu_rptr3: [u8; 4] = [0; 4],
        [!G17G] pub(crate) sentinel_24: [u8; 4] = u32::MAX.to_le_bytes(),
        [!G17G] pub(crate) priority: [u8; 4] = [0; 4],
        [!G17G] pub(crate) priority_mirror: [u8; 4] = [0; 4],
        [!G17G] pub(crate) priority_mask: [u8; 8] = [0; 8],
        [!G17G] pub(crate) sched_flag: [u8; 4] = [0; 4],
        [!G17G] pub(crate) reserved_3c: [u8; 4] = [0; 4],
        [!G17G] pub(crate) weight_class: [u8; 4] = [0; 4],
        [!G17G] pub(crate) sentinel_44: [u8; 4] = u32::MAX.to_le_bytes(),
        [!G17G] pub(crate) uuid: [u8; 4] = [0; 4],
        [G13, G14X] pub(crate) reserved_4c: [u8; 4] = u32::MAX.to_le_bytes(),
        [G16G, G16C, G17P] pub(crate) reserved_4c: [u8; 4] = [0; 4],
        [!G17G] pub(crate) reserved_50: [u8; 8] = [0; 8],
        [!G17G] pub(crate) busy: [u8; 4] = [0; 4],
        [G13, G14X] pub(crate) pad_busy: [u8; 0x20] = [0; 0x20],
        [G16G, G16C, G17P] pub(crate) pad_busy: [u8; 0x1c] = [0; 0x1c],
        [G13] pub(crate) unk_84_0: [u8; 4] = [0; 4],
        [G16G, G16C, G17P] pub(crate) reserved_78: [u8; 4] = [0; 4],
        [!G17G] pub(crate) has_commands: [u8; 4] = [0; 4],
        [!G17G] pub(crate) pad_80: [u8; 0x10] = [0; 0x10],
        [!G17G] pub(crate) inflight: [u8; 4] = [0; 4],
        [!G17G] pub(crate) aux_flags: [u8; 4] = [0; 4],
        [G16G, G16C, G17P] pub(crate) reserved_98: [u8; 4] = [0; 4],
        [!G17G] pub(crate) context: [u8; 8] = [0; 8],
        [G13, G14X] pub(crate) unk_a8: [u8; 8] = [0; 8],
        [G13] pub(crate) unk_b0: [u8; 4] = [0; 4],
        [G16G, G16C, G17P] pub(crate) pad_a4: [u8; 4] = [0; 4],
        [G17P] pub(crate) pad_a8: [u8; 4] = [0; 4],
        [G17G] pub(crate) reserved_18: [u8; 4] = [0; 4],
        [G17G] pub(crate) limit: [u8; 4] = [0; 4],
        [G17G] pub(crate) word_20: [u8; 8] = 0xffff_ffff_0000_0000u64.to_le_bytes(),
        [G17G] pub(crate) word_28: [u8; 8] = [0; 8],
        [G17G] pub(crate) word_30: [u8; 8] = 0xffff_ffff_ffff_0000u64.to_le_bytes(),
        [G17G] pub(crate) word_38: [u8; 8] = 0x0000_0001_0000_0001u64.to_le_bytes(),
        [G17G] pub(crate) word_40: [u8; 8] = [0; 8],
        [G17G] pub(crate) reserved_48: [u8; 0x20] = [0; 0x20],
        [G17G] pub(crate) accumulator: [u8; 8] = [0; 8],
        [G17G] pub(crate) control: [u8; 8] = [0; 8],
        [G17G] pub(crate) reserved_78: [u8; 8] = [0; 8],
    }
}

macro_rules! impl_queue_record_with_private {
    ($($ty:ident),+) => {
        $(
            impl $ty {
                pub(crate) fn new_with_private(p: QueueParameters, private_va: u64) -> Self {
                    let prof = QueuePriorityProfile::for_priority(p.priority);
                    Self {
                        pointers: p.pointers_va.to_le_bytes(),
                        ring: p.ring_va.to_le_bytes(),
                        jobs: p.job_list_va.to_le_bytes(),
                        gpu_buf: private_va.to_le_bytes(),
                        priority: prof.priority.to_le_bytes(),
                        priority_mirror: prof.priority.to_le_bytes(),
                        priority_mask: prof.mask_word.to_le_bytes(),
                        sched_flag: prof.sched_flag.to_le_bytes(),
                        weight_class: prof.weight_class.to_le_bytes(),
                        uuid: p.uuid.to_le_bytes(),
                        aux_flags: p.aux_flags.to_le_bytes(),
                        context: p.context_va.to_le_bytes(),
                        ..Self::default()
                    }
                }
            }
        )+
    };
}

macro_rules! impl_queue_record_standard {
    ($($ty:ident),+) => {
        $(
            impl $ty {
                pub(crate) fn new(p: QueueParameters) -> Self {
                    let prof = QueuePriorityProfile::for_priority(p.priority);
                    Self {
                        pointers: p.pointers_va.to_le_bytes(),
                        ring: p.ring_va.to_le_bytes(),
                        jobs: p.job_list_va.to_le_bytes(),
                        priority: prof.priority.to_le_bytes(),
                        priority_mirror: prof.priority.to_le_bytes(),
                        priority_mask: prof.mask_word.to_le_bytes(),
                        sched_flag: prof.sched_flag.to_le_bytes(),
                        weight_class: prof.weight_class.to_le_bytes(),
                        uuid: p.uuid.to_le_bytes(),
                        aux_flags: p.aux_flags.to_le_bytes(),
                        context: p.context_va.to_le_bytes(),
                        ..Self::default()
                    }
                }
            }
        )+
    };
}

impl_queue_record_with_private!(QueueRecordG13, QueueRecordG14X, QueueRecordG16G);
impl_queue_record_standard!(QueueRecordG16C, QueueRecordG17P);

impl QueueRecordG17G {
    pub(crate) fn new(p: QueueParameters) -> Self {
        let prof = QueuePriorityProfile::for_priority(p.priority);
        let word_28 = (u64::from(prof.priority) * 0x1_0000_0001).to_le_bytes();
        let word_30 = prof.mask_word.to_le_bytes();
        let word_38 =
            ((u64::from(prof.weight_class) << 32) | u64::from(prof.sched_flag)).to_le_bytes();
        Self {
            pointers: p.pointers_va.to_le_bytes(),
            ring: p.ring_va.to_le_bytes(),
            jobs: p.job_list_va.to_le_bytes(),
            word_28,
            word_30,
            word_38,
            word_40: ((u64::from(p.uuid) << 32) | u64::from(u32::MAX)).to_le_bytes(),
            control: p.context_va.to_le_bytes(),
            ..Self::default()
        }
    }
}

// Producer/consumer pointer block across every Apple AGX generation:
// - `QueuePointersG13`: `0x70` B (`G13`/`G14`/`G14X`: `capacity` @ `+0x50`, `cpu_freeptr` @ `+0x60`).
// - `QueuePointersG16G`: `0x60` B (`capacity` @ `+0x50`).
// - `QueuePointersG16C`: `0x80` B (`G16S`/`G16C`/`G17P`: `capacity_sentinel = u32::MAX` @ `+0x50`, `extended_capacity` @ `+0x60`).
// - `QueuePointersG17G`: `0x68` B (`capacity_sentinel = u32::MAX` @ `+0x50`, `extended_capacity` @ `+0x60`, 4 B pad).
wire_struct_variants! {
    variants: [
        QueuePointersG13 => G13 {
            size: 0x70,
            offsets: [done == 0x00, read == 0x30, write == 0x40, capacity == 0x50, cpu_freeptr == 0x60],
        },
        QueuePointersG16G => G16G {
            size: 0x60,
            offsets: [done == 0x00, read == 0x30, write == 0x40, capacity == 0x50],
        },
        QueuePointersG16C => G16C {
            size: 0x80,
            offsets: [done == 0x00, read == 0x30, write == 0x40, capacity_sentinel == 0x50, extended_capacity == 0x60],
        },
        QueuePointersG17G => G17G {
            size: 0x68,
            offsets: [done == 0x00, read == 0x30, write == 0x40, capacity_sentinel == 0x50, extended_capacity == 0x60],
        },
    ];
    fields: {
        pub(crate) done: [u8; 4] = [0; 4],
        pub(crate) pad_04: [u8; 0x0c] = [0; 0x0c],
        pub(crate) reserved_10: [u8; 4] = [0; 4],
        pub(crate) pad_14: [u8; 0x0c] = [0; 0x0c],
        pub(crate) reserved_20: [u8; 4] = [0; 4],
        pub(crate) pad_24: [u8; 0x0c] = [0; 0x0c],
        pub(crate) read: [u8; 4] = [0; 4],
        pub(crate) pad_34: [u8; 0x0c] = [0; 0x0c],
        pub(crate) write: [u8; 4] = [0; 4],
        pub(crate) pad_44: [u8; 0x0c] = [0; 0x0c],
        [G13, G16G] pub(crate) capacity: [u8; 4] = layout::INNER_RING_CAPACITY.to_le_bytes(),
        [G16C, G17G] pub(crate) capacity_sentinel: [u8; 4] = u32::MAX.to_le_bytes(),
        pub(crate) pad_54: [u8; 0x0c] = [0; 0x0c],
        [G13] pub(crate) cpu_freeptr: [u8; 4] = [0; 4],
        [G13] pub(crate) pad_64: [u8; 0x0c] = [0; 0x0c],
        [G16C, G17G] pub(crate) extended_capacity: [u8; 4] = layout::INNER_RING_CAPACITY.to_le_bytes(),
        [G16C] pub(crate) pad_64: [u8; 0x1c] = [0; 0x1c],
        [G17G] pub(crate) pad_64: [u8; 4] = [0; 4],
    }
}

/// Alias for `G17P` `QueuePointers` (`0x80`-byte extended-capacity layout:
/// `+0x50 = u32::MAX`, `+0x60 = 0x500`, identical to `G16C`).
pub(crate) type QueuePointersG17P = QueuePointersG16C;

macro_rules! impl_queue_pointers_direct_cap {
    ($($ty:ident),+) => {
        $(
            impl $ty {
                pub(crate) fn with_capacity_and_write(capacity: u32, write_index: u32) -> Self {
                    Self {
                        write: write_index.to_le_bytes(),
                        capacity: capacity.to_le_bytes(),
                        ..Self::default()
                    }
                }
            }
        )+
    };
}

macro_rules! impl_queue_pointers_ext_cap {
    ($($ty:ident),+) => {
        $(
            impl $ty {
                pub(crate) fn with_write(write_index: u32) -> Self {
                    Self {
                        write: write_index.to_le_bytes(),
                        ..Self::default()
                    }
                }
            }
        )+
    };
}

impl_queue_pointers_direct_cap!(QueuePointersG13, QueuePointersG16G);
impl_queue_pointers_ext_cap!(QueuePointersG16C, QueuePointersG17G);

/// Self-referencing empty job-list header (`0x18` bytes).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct JobListHeader {
    pub(crate) head: [u8; 8],
    pub(crate) self_ptr: [u8; 8],
    pub(crate) reserved: [u8; 8],
}

impl JobListHeader {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) const fn new(self_va: u64) -> Self {
        Self {
            head: [0; 8],
            self_ptr: self_va.to_le_bytes(),
            reserved: [0; 8],
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE) }
    }
}

/// 24-byte routing notice written into one of the 12 outer work TX rings
/// (`G16G`/`G16S`/`G16C`/`G17P`/`G17G`).
#[derive(Copy, Clone, Default)]
#[repr(C)]
pub(crate) struct OuterRingSlot {
    pub(crate) tag: [u8; 8],
    pub(crate) queue_va: [u8; 8],
    pub(crate) stage: [u8; 4],
    pub(crate) packed_ctrl: [u8; 4],
}

impl OuterRingSlot {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) const fn new(
        tag: u64,
        queue_va: u64,
        head: u16,
        event_grid: u8,
        first_on_queue: bool,
        stage: Stage,
    ) -> Self {
        let ctrl = (head as u32) | ((event_grid as u32) << 16) | ((first_on_queue as u32) << 24);
        Self {
            tag: tag.to_le_bytes(),
            queue_va: queue_va.to_le_bytes(),
            stage: (stage as u32).to_le_bytes(),
            packed_ctrl: ctrl.to_le_bytes(),
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE) }
    }
}

/// Direct-mode completion event signal item (`0x40` bytes, opcode `0x0e`).
#[derive(Copy, Clone)]
#[repr(C)]
pub(crate) struct EventSignalItem {
    pub(crate) opcode: [u8; 4],
    pub(crate) subtype: [u8; 4],
    pub(crate) counter: [u8; 4],
    pub(crate) reserved_0c: [u8; 4],
    pub(crate) stage_shifted: [u8; 4],
    pub(crate) pad_14: [u8; 0x2c],
}

/// High flag bit set in `EventSignalItem::subtype` (`0x1_0000 | event_grid`).
pub(crate) const EVENT_SIGNAL_SUBTYPE_FLAG: u32 = 0x0001_0000;

impl EventSignalItem {
    pub(crate) const SIZE: usize = core::mem::size_of::<Self>();

    pub(crate) fn new(
        group: u32,
        event_grid: u16,
        stage: Stage,
        counter_low: u8,
    ) -> Result<Self, WireError> {
        if group > 0x00ff_ffff || usize::from(event_grid) >= layout::MAX_EVENT_GRIDS {
            return Err(WireError::Overflow);
        }
        Ok(Self {
            opcode: (WorkOpcode::EventSignal as u32).to_le_bytes(),
            subtype: (EVENT_SIGNAL_SUBTYPE_FLAG | u32::from(event_grid)).to_le_bytes(),
            counter: ((group << 8) | u32::from(counter_low)).to_le_bytes(),
            reserved_0c: [0; 4],
            stage_shifted: ((stage as u32) << 8).to_le_bytes(),
            pad_14: [0; 0x2c],
        })
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: All fields are initialized byte arrays (`align == 1`).
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), Self::SIZE) }
    }
}

/// Snapshot of the three 8-bit wrapping cursors of an outer 256-slot TX channel
/// (`[fw_read, fw_done, host_producer]`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct RingCounters {
    pub(crate) read: u8,
    pub(crate) done: u8,
    pub(crate) producer: u8,
}

impl RingCounters {
    pub(crate) fn from_raw(read: u32, done: u32, producer: u32) -> Result<Self, WireError> {
        if read >= layout::OUTER_RING_SLOTS as u32
            || done >= layout::OUTER_RING_SLOTS as u32
            || producer >= layout::OUTER_RING_SLOTS as u32
        {
            return Err(WireError::Invalid);
        }
        Ok(Self {
            read: read as u8,
            done: done as u8,
            producer: producer as u8,
        })
    }

    #[inline]
    pub(crate) const fn available_slots(self) -> u8 {
        let free_read = self.read.wrapping_sub(self.producer).wrapping_sub(1);
        let free_done = self.done.wrapping_sub(self.producer).wrapping_sub(1);
        if free_read < free_done {
            free_read
        } else {
            free_done
        }
    }

    #[inline]
    pub(crate) const fn next_slot(self) -> Result<u8, WireError> {
        if self.available_slots() == 0 {
            Err(WireError::RingFull)
        } else {
            Ok(self.producer)
        }
    }
}

/// Check whether a wrapping 32-bit stamp `current` has reached `target`.
#[inline]
pub(crate) const fn stamp_reached(current: u32, target: u32) -> bool {
    current.wrapping_sub(target) < 0x8000_0000
}

/// Check whether a wrapping ring cursor `current` has reached `target` modulo `capacity`.
#[inline]
pub(crate) const fn ring_cursor_reached(current: u32, target: u32, capacity: u32) -> bool {
    capacity >= 4
        && current < capacity
        && target < capacity
        && ((current + capacity - target) % capacity) < capacity / 2
}

const _: () = {
    assert!(JobListHeader::SIZE == 0x18);
    assert!(OuterRingSlot::SIZE == layout::OUTER_TX_ENTRY_SIZE);
    assert!(EventSignalItem::SIZE == 0x40);
};
