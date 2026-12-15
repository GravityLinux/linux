// SPDX-License-Identifier: GPL-2.0-only
// Copyright (c) The Gravity Linux Contributors

//! Outer firmware TX ring channels (`ch 0..12` work rings + `ch 12` control
//! ring) supporting 2-cursor RAM rings (`M1/M2`), 3-cursor RAM rings
//! (`G16S`/`G16C`/`G17P`/`G17G`), and 3-cursor SGX MMIO rings (`G16G`),
//! plus indirect SKSM bind/arm/resume kick helpers.

#![expect(dead_code)]

use kernel::{
    io::Io,
    prelude::*, //
};

use crate::{
    driver::SgxIoMem,
    fw::{
        initdata::ChannelEntry,
        proto::{
            layout,
            Stage, //
        }, //
    },
    hw::{
        regs::sgx,
        SksmSpec, //
    },
    mem::{
        dsb_sy,
        CachedFwPtr,
        FirmwareMemory, //
    },
    pgtable::FirmwarePageTables, //
};

/// Decoded firmware addresses for one outer ring channel (`states[3]` + `ring`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ChannelDesc {
    /// `[read_cursor, done_cursor, producer_cursor]` firmware high VAs.
    pub(crate) states: [u64; 3],
    /// Outer ring buffer firmware high VA.
    pub(crate) ring: u64,
}

impl ChannelDesc {
    /// Decode a [`ChannelDesc`] from a wire [`ChannelEntry`].
    pub(crate) fn from_wire(entry: &ChannelEntry) -> Self {
        Self {
            states: [
                u64::from_le_bytes(entry.states[0]),
                u64::from_le_bytes(entry.states[1]),
                u64::from_le_bytes(entry.states[2]),
            ],
            ring: u64::from_le_bytes(entry.ring),
        }
    }
}

/// Hardware cursor backing for an outer TX ring channel.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum CursorBacking {
    /// M1/M2 (`G13`/`G14`): 2-cursor RAM state (`read @ +0x00`, `write @ +write_offset`).
    TwoPtrRam { state_va: u64, write_offset: u64 },
    /// Apple9/10 scheduled (`G16S`/`G16C`/`G17P`/`G17G`): 3-cursor RAM state.
    ThreePtrRam { states: [u64; 3] },
    /// Base M4 (`G16G`): 3-cursor SGX MMIO registers (`[read_off, done_off, prod_off]`).
    ThreePtrSgxMmio { offsets: [usize; 3] },
}

/// Wrap-aware 3-cursor ring state (`[read, done, producer]` mod `256`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) struct RingCursors {
    pub(crate) read: u32,
    pub(crate) done: u32,
    pub(crate) producer: u32,
}

impl RingCursors {
    pub(crate) const CAPACITY: u32 = layout::OUTER_RING_SLOTS as u32;

    pub(crate) fn from_raw(raw: [u32; 3]) -> Result<Self> {
        if raw.iter().any(|&v| v >= Self::CAPACITY) {
            return Err(EIO);
        }
        Ok(Self {
            read: raw[0],
            done: raw[1],
            producer: raw[2],
        })
    }

    #[inline]
    pub(crate) const fn used(&self) -> u32 {
        let u_read = self.producer.wrapping_sub(self.read) & (Self::CAPACITY - 1);
        let u_done = self.producer.wrapping_sub(self.done) & (Self::CAPACITY - 1);
        if u_read >= u_done {
            u_read
        } else {
            u_done
        }
    }

    #[inline]
    pub(crate) const fn available(&self) -> u32 {
        (Self::CAPACITY - 1).saturating_sub(self.used())
    }

    #[inline]
    pub(crate) const fn reached(before: u8, current: u8, target: u8) -> bool {
        let span = target.wrapping_sub(before);
        let progress = current.wrapping_sub(before);
        progress >= span
    }
}

/// Host-to-firmware outer TX ring writer (`ch 0..12` or `ch 12`).
#[derive(Copy, Clone, Debug)]
pub(crate) struct OuterTxChannel {
    desc: ChannelDesc,
    backing: CursorBacking,
    entry_size: usize,
    cached_states: [CachedFwPtr; 3],
}

impl OuterTxChannel {
    /// Construct a 3-cursor RAM-backed [`OuterTxChannel`] for `desc`.
    pub(crate) const fn new(desc: ChannelDesc, entry_size: usize) -> Self {
        Self {
            desc,
            backing: CursorBacking::ThreePtrRam {
                states: desc.states,
            },
            entry_size,
            cached_states: [CachedFwPtr::empty(); 3],
        }
    }

    /// Construct an [`OuterTxChannel`] with explicit [`CursorBacking`].
    pub(crate) const fn with_backing(
        desc: ChannelDesc,
        backing: CursorBacking,
        entry_size: usize,
    ) -> Self {
        Self {
            desc,
            backing,
            entry_size,
            cached_states: [CachedFwPtr::empty(); 3],
        }
    }

    /// Resolve and cache direct CPU pointers for RAM-backed ring cursor words.
    pub(crate) fn cache_ptrs(&mut self, mem: &FirmwareMemory, pt: &FirmwarePageTables) {
        self.cached_states = match self.backing {
            CursorBacking::TwoPtrRam {
                state_va,
                write_offset,
            } => {
                let r = CachedFwPtr::resolve_u32(mem, pt, state_va);
                let w = CachedFwPtr::resolve_u32(mem, pt, state_va + write_offset);
                [r, r, w]
            }
            CursorBacking::ThreePtrRam { states } => [
                CachedFwPtr::resolve_u32(mem, pt, states[0]),
                CachedFwPtr::resolve_u32(mem, pt, states[1]),
                CachedFwPtr::resolve_u32(mem, pt, states[2]),
            ],
            CursorBacking::ThreePtrSgxMmio { .. } => [CachedFwPtr::default(); 3],
        };
    }

    #[inline]
    pub(crate) const fn desc(&self) -> ChannelDesc {
        self.desc
    }

    /// Read and validate live cursors `[read, done, producer]`.
    pub(crate) fn read_cursors(
        &self,
        mem: &FirmwareMemory,
        pt: &FirmwarePageTables,
    ) -> Result<RingCursors> {
        self.read_cursors_with_sgx(mem, pt, None)
    }

    /// Read and validate live cursors, using `sgx_io` when backed by SGX MMIO.
    pub(crate) fn read_cursors_with_sgx(
        &self,
        mem: &FirmwareMemory,
        pt: &FirmwarePageTables,
        sgx_io: Option<&SgxIoMem<'_>>,
    ) -> Result<RingCursors> {
        let raw = match self.backing {
            CursorBacking::TwoPtrRam {
                state_va,
                write_offset,
            } => {
                let r = match self.cached_states[0].read_u32_fast() {
                    Some(v) => v,
                    None => pt.read_fw_u32(mem, state_va)?,
                };
                let w = match self.cached_states[2].read_u32_fast() {
                    Some(v) => v,
                    None => pt.read_fw_u32(mem, state_va + write_offset)?,
                };
                [r, r, w]
            }
            CursorBacking::ThreePtrRam { states } => [
                match self.cached_states[0].read_u32_fast() {
                    Some(v) => v,
                    None => pt.read_fw_u32(mem, states[0])?,
                },
                match self.cached_states[1].read_u32_fast() {
                    Some(v) => v,
                    None => pt.read_fw_u32(mem, states[1])?,
                },
                match self.cached_states[2].read_u32_fast() {
                    Some(v) => v,
                    None => pt.read_fw_u32(mem, states[2])?,
                },
            ],
            CursorBacking::ThreePtrSgxMmio { offsets } => {
                let sgx = sgx_io.ok_or(ENODEV)?;
                [
                    sgx.try_read32(offsets[0])?,
                    sgx.try_read32(offsets[1])?,
                    sgx.try_read32(offsets[2])?,
                ]
            }
        };
        RingCursors::from_raw(raw)
    }

    fn write_producer(
        &self,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
        sgx_io: Option<&SgxIoMem<'_>>,
        next: u32,
    ) -> Result {
        match self.backing {
            CursorBacking::TwoPtrRam {
                state_va,
                write_offset,
            } => {
                if self.cached_states[2].write_u32_fast(next) {
                    Ok(())
                } else {
                    pt.write_fw_u32(mem, state_va + write_offset, next)
                }
            }
            CursorBacking::ThreePtrRam { states } => {
                if self.cached_states[2].write_u32_fast(next) {
                    Ok(())
                } else {
                    pt.write_fw_u32(mem, states[2], next)
                }
            }
            CursorBacking::ThreePtrSgxMmio { offsets } => {
                let sgx = sgx_io.ok_or(ENODEV)?;
                sgx.try_write32(next, offsets[2])
            }
        }
    }

    /// Append one entry to this TX ring, clean cachelines, issue `dsb sy`, and
    /// advance the producer cursor mod `256`.
    pub(crate) fn push_entry(
        &self,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
        entry: &[u8],
    ) -> Result<u32> {
        self.push_entry_with_sgx(mem, pt, None, entry)
    }

    pub(crate) fn push_entry_with_cursors(
        &self,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
        sgx_io: Option<&SgxIoMem<'_>>,
        entry: &[u8],
    ) -> Result<(u32, RingCursors)> {
        if entry.len() != self.entry_size {
            return Err(EINVAL);
        }
        let cursors = self.read_cursors_with_sgx(mem, pt, sgx_io)?;
        if cursors.available() == 0 {
            return Err(EBUSY);
        }
        let slot_va = self
            .desc
            .ring
            .checked_add((cursors.producer as u64) * (self.entry_size as u64))
            .ok_or(EOVERFLOW)?;
        pt.write_fw_bytes(mem, slot_va, entry)?;
        dsb_sy();
        let next = (cursors.producer + 1) & (RingCursors::CAPACITY - 1);
        self.write_producer(mem, pt, sgx_io, next)?;
        dsb_sy();
        Ok((next, cursors))
    }

    pub(crate) fn push_entry_with_sgx(
        &self,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
        sgx_io: Option<&SgxIoMem<'_>>,
        entry: &[u8],
    ) -> Result<u32> {
        self.push_entry_with_cursors(mem, pt, sgx_io, entry)
            .map(|(next, _)| next)
    }

    /// Append a contiguous batch of entries and advance producer once at the end.
    pub(crate) fn push_batch<const N: usize>(
        &self,
        mem: &mut FirmwareMemory,
        pt: &FirmwarePageTables,
        entries: &[[u8; N]],
    ) -> Result<u32> {
        if N != self.entry_size || entries.is_empty() {
            return Err(EINVAL);
        }
        let cursors = self.read_cursors(mem, pt)?;
        if (entries.len() as u32) > cursors.available() {
            return Err(EBUSY);
        }
        let mut prod = cursors.producer;
        for entry in entries {
            let slot_va = self
                .desc
                .ring
                .checked_add((prod as u64) * (self.entry_size as u64))
                .ok_or(EOVERFLOW)?;
            pt.write_fw_bytes(mem, slot_va, entry)?;
            prod = (prod + 1) & (RingCursors::CAPACITY - 1);
        }
        dsb_sy();
        self.write_producer(mem, pt, None, prod)?;
        dsb_sy();
        Ok(prod)
    }
}

fn sksm_bind_arm_resume_one(
    sgx_io: &SgxIoMem<'_>,
    sksm: &SksmSpec,
    stage: Stage,
    event_grid: u32,
    work_record_low_va: u64,
    resume_only: bool,
) -> Result {
    if (event_grid as usize) >= layout::MAX_EVENT_GRIDS {
        return Err(EINVAL);
    }
    let selector =
        sksm.selector_base + (u64::from(event_grid) << sksm.selector_grid_shift);

    if sgx_io.try_read(sgx::SKSM_GATE)?.value() != sgx::SKSM_GATE_CLOSED {
        return Err(EBUSY);
    }

    if !resume_only {
        let tag = match stage {
            Stage::Tiling => sgx::SKSM_BIND_ADDR_TAG_TILING,
            Stage::Fragment => sgx::SKSM_BIND_ADDR_TAG_FRAGMENT,
            Stage::Compute => sgx::SKSM_BIND_ADDR_TAG_COMPUTE,
        };
        let data = (work_record_low_va & !sgx::SKSM_BIND_ADDR_TAG_MASK) | tag;
        let (arm_high, arm_low) = if event_grid >= 64 {
            (1u64 << (event_grid - 64), 0u64)
        } else {
            (0u64, 1u64 << event_grid)
        };

        sgx_io.try_write_reg(sgx::SKSM_GATE::zeroed().with_value(sgx::SKSM_GATE_OPEN))?;
        sgx_io.try_write_reg(sgx::SKSM_SELECTOR::zeroed().with_raw(selector))?;
        sgx_io.try_write_reg(sgx::SKSM_DATA::zeroed().with_raw(data))?;
        sgx_io.try_write_reg(sgx::SKSM_GATE::zeroed().with_value(sgx::SKSM_GATE_CLOSED))?;
        dsb_sy();

        sgx_io.try_write_reg(sgx::SKSM_GATE::zeroed().with_value(sgx::SKSM_GATE_OPEN))?;
        sgx_io.try_write_reg(sgx::SKSM_ARM_HIGH::zeroed().with_mask(arm_high))?;
        sgx_io.try_write_reg(sgx::SKSM_ARM_LOW::zeroed().with_mask(arm_low))?;
        sgx_io.try_write_reg(sgx::SKSM_GATE::zeroed().with_value(sgx::SKSM_GATE_CLOSED))?;
        dsb_sy();
    }

    sgx_io.try_write_reg(sgx::SKSM_GATE::zeroed().with_value(sgx::SKSM_GATE_OPEN))?;
    sgx_io.try_write_reg(
        sgx::SKSM_SELECTOR::zeroed().with_raw(selector + sgx::SKSM_SELECTOR_RESUME_OFFSET),
    )?;
    sgx_io.try_write_reg(sgx::SKSM_DATA::zeroed().with_raw(1u64))?;
    sgx_io.try_write_reg(sgx::SKSM_GATE::zeroed().with_value(sgx::SKSM_GATE_CLOSED))?;
    dsb_sy();
    Ok(())
}

/// Issue an indirect SKSM MMIO bind/arm/resume transaction for one compute event grid.
///
/// Always performs the full bind/arm/resume + `SKSM_START` sequence (matching
/// native multi-context G16C behavior when compute and render queues interleave
/// across concurrent VMs and high-bank grids `>= 64`).
pub(crate) fn sksm_kick_compute(
    sgx_io: &SgxIoMem<'_>,
    sksm: &SksmSpec,
    event_grid: u32,
    work_record_low_va: u64,
    resume_only: bool,
) -> Result {
    sksm_bind_arm_resume_one(
        sgx_io,
        sksm,
        Stage::Compute,
        event_grid,
        work_record_low_va,
        sksm.resume_only_after_bind && resume_only,
    )?;
    if let Some(start_val) = sksm.start_value {
        sgx_io.try_write_reg(sgx::SKSM_START::zeroed().with_value(start_val))?;
        dsb_sy();
    }
    Ok(())
}

/// Issue the paired SKSM bind/arm/resume sequence for a 3D render submission:
/// Fragment (`FR`) first, then Tiling (`TA`) second, followed by optional `SKSM_START`.
pub(crate) fn sksm_kick_render(
    sgx_io: &SgxIoMem<'_>,
    sksm: &SksmSpec,
    fr_grid: u32,
    fr_scratch_low_va: u64,
    ta_grid: u32,
    ta_scratch_low_va: u64,
    resume_only: bool,
) -> Result {
    let skip_bind = sksm.resume_only_after_bind && resume_only;
    sksm_bind_arm_resume_one(
        sgx_io,
        sksm,
        Stage::Fragment,
        fr_grid,
        fr_scratch_low_va,
        skip_bind,
    )?;
    sksm_bind_arm_resume_one(
        sgx_io,
        sksm,
        Stage::Tiling,
        ta_grid,
        ta_scratch_low_va,
        skip_bind,
    )?;
    if let Some(start_val) = sksm.start_value {
        sgx_io.try_write_reg(sgx::SKSM_START::zeroed().with_value(start_val))?;
        dsb_sy();
    }
    Ok(())
}
