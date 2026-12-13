// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (c) The Gravity Linux Contributors

//! Zero-trust parsers for DCP property transfers and compact OSObject dicts.

use kernel::prelude::*;

use crate::iface::RefreshIntervals;

/// Upper bound on firmware chunked property transfers (`D127`/`D128`/`D129`).
/// Prevents a rogue coprocessor from exhausting kernel memory.
pub const MAX_PROPERTY_BLOB_BYTES: usize = 4 * 1024 * 1024;

/// Parses a firmware `IOMFBDisplayRefresh` compact OSObject dictionary
/// (`'d'` count followed by `'s'` key + `'n'` u64 entries), matching
/// `dcp_parse_refresh_intervals()` in `iomfb_v26_6.c` with strict bounds checks.
pub fn parse_refresh_intervals(data: &[u8]) -> Option<RefreshIntervals> {
    if data.len() < 5 || data[0] != b'd' {
        return None;
    }
    let count = u32::from_le_bytes([data[1], data[2], data[3], data[4]]) as usize;
    if count > data.len() / 14 {
        return None;
    }

    let mut pos = 5usize;
    let mut result = RefreshIntervals::default();

    for _ in 0..count {
        if data.len() - pos < 5 || data[pos] != b's' {
            return None;
        }
        pos += 1;
        let key_len =
            u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;

        if key_len >= data.len() - pos || data[pos + key_len] != 0 {
            return None;
        }
        let key = &data[pos..pos + key_len];
        pos += key_len + 1;

        if data.len() - pos < 9 || data[pos] != b'n' {
            return None;
        }
        pos += 1;
        let val = u64::from_le_bytes([
            data[pos],
            data[pos + 1],
            data[pos + 2],
            data[pos + 3],
            data[pos + 4],
            data[pos + 5],
            data[pos + 6],
            data[pos + 7],
        ]);
        pos += 8;

        match key {
            b"displayMinRefreshIntervalMachTime" => result.minimum = val,
            b"displayMaxRefreshIntervalMachTime" => result.maximum = val,
            b"displayRefreshStepMachTime" => result.step = val,
            _ => {}
        }
    }

    if !result.is_valid_vrr() {
        return None;
    }
    Some(result)
}

/// Bounded accumulator for chunked OSSerialize property blobs (`D127`..`D129`).
pub struct ChunkAccumulator {
    buf: Option<KVec<u8>>,
    expected_len: usize,
}

impl ChunkAccumulator {
    /// Creates an idle chunk accumulator.
    pub const fn new() -> Self {
        Self {
            buf: None,
            expected_len: 0,
        }
    }

    /// Starts a new chunked transfer (`prop_start`), rejecting oversized or
    /// zero-length blobs.
    pub fn start(&mut self, total_len: u32) -> Result<()> {
        let len = total_len as usize;
        if len == 0 || len > MAX_PROPERTY_BLOB_BYTES {
            self.reset();
            return Err(EMSGSIZE);
        }
        let mut v = KVec::with_capacity(len, GFP_KERNEL)?;
        v.resize(len, 0, GFP_KERNEL)?;
        self.buf = Some(v);
        self.expected_len = len;
        Ok(())
    }

    /// Copies one untrusted chunk (`prop_chunk`) into `[offset .. offset + len]`,
    /// rejecting any out-of-bounds write.
    pub fn push_chunk(&mut self, offset: u32, payload: &[u8]) -> Result<()> {
        let buf = self.buf.as_mut().ok_or(EPROTO)?;
        let start = offset as usize;
        let end = start.checked_add(payload.len()).ok_or(EMSGSIZE)?;
        if end > self.expected_len || end > buf.len() {
            return Err(EMSGSIZE);
        }
        buf[start..end].copy_from_slice(payload);
        Ok(())
    }

    /// Completes the transfer (`prop_end`), returning the assembled blob.
    pub fn finish(&mut self) -> Option<KVec<u8>> {
        self.expected_len = 0;
        self.buf.take()
    }

    /// Discards any in-progress transfer.
    pub fn reset(&mut self) {
        self.buf = None;
        self.expected_len = 0;
    }
}
