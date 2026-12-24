// SPDX-License-Identifier: GPL-2.0-only

//! Decode firmware capability replies into public IEEE capability elements.
//!
//! The channel query contains both operating channels and wider channel
//! combinations. Only unadorned 20 MHz entries are accepted here; unknown
//! channel metadata is never converted into permission to transmit.

use kernel::prelude::*;

pub(crate) const MAX_CHANNELS: usize = 64;

/// Driver-private FFI record, filled before publishing the wiphy.
#[repr(C)]
pub(crate) struct Capabilities {
    pub(crate) channels: [u16; MAX_CHANNELS],
    pub(crate) channel_count: u16,
    pub(crate) rates: [u8; 12],
    pub(crate) rate_count: u8,
    pub(crate) ht: [u8; 26],
    pub(crate) vht: [u8; 12],
    pub(crate) he: [u8; 29],
    pub(crate) present: u8,
}

impl Capabilities {
    pub(crate) fn new() -> Self {
        Self {
            channels: [0; MAX_CHANNELS],
            channel_count: 0,
            rates: [0; 12],
            rate_count: 0,
            ht: [0; 26],
            vht: [0; 12],
            he: [0; 29],
            present: 0,
        }
    }

    fn rates(&mut self, ie: &[u8], id: u8) -> Result {
        if ie.len() < 2 || ie[0] != id || usize::from(ie[1]) > ie.len() - 2 {
            return Err(EPROTO);
        }
        for rate in &ie[2..2 + usize::from(ie[1])] {
            let rate = rate & 0x7f;
            // The cfg80211 legacy rate table uses these public 500 kbit/s
            // values. Do not interpret an unknown rate or membership selector.
            if ![2, 4, 11, 22, 12, 18, 24, 36, 48, 72, 96, 108].contains(&rate)
                || self.rates[..usize::from(self.rate_count)].contains(&rate)
            {
                continue;
            }
            let slot = self
                .rates
                .get_mut(usize::from(self.rate_count))
                .ok_or(EPROTO)?;
            *slot = rate;
            self.rate_count += 1;
        }
        Ok(())
    }

    pub(crate) fn parameters(&mut self, mut reply: &[u8]) -> Result {
        while !reply.is_empty() {
            if reply.len() < 4 {
                return Err(EPROTO);
            }
            let tag = u16::from_le_bytes([reply[0], reply[1]]);
            let length = usize::from(u16::from_le_bytes([reply[2], reply[3]]));
            let value = reply.get(4..4 + length).ok_or(EPROTO)?;
            match tag {
                // Fixed-version combined capability record. The leading two
                // band records remain uninterpreted; the embedded IEEE IEs
                // have their own ID and length checks.
                0x106 if value.len() == 119 => {
                    self.rates(&value[44..64], 1)?;
                    self.rates(&value[64..84], 50)?;
                    if value[87..89] != [45, 26] {
                        return Err(EPROTO);
                    }
                    self.ht.copy_from_slice(&value[89..115]);
                    self.present |= 1;
                }
                0xbf => {
                    if value.len() != 14 || value[..2] != [191, 12] {
                        return Err(EPROTO);
                    }
                    self.vht.copy_from_slice(&value[2..]);
                    self.present |= 2;
                }
                0xff => {
                    if value.len() < 20
                        || value[0] != 255
                        || usize::from(value[1]) != value.len() - 2
                        || value[2] != 35
                    {
                        return Err(EPROTO);
                    }
                    // MAC (6), PHY (11), then a pair of RX/TX MCS maps for
                    // <=80 MHz and each advertised wider channel width.
                    let phy = &value[9..20];
                    let maps = 4
                        + if phy[0] & 8 != 0 { 4 } else { 0 }
                        + if phy[0] & 16 != 0 { 4 } else { 0 };
                    // PPE thresholds need a separate variable-length parser.
                    // Leave HE unadvertised for that format until supported.
                    if phy[6] & 0x80 == 0 && value.len() == 20 + maps {
                        self.he[17..].fill(0xff);
                        self.he[..17 + maps].copy_from_slice(&value[3..]);
                        self.present |= 4;
                    }
                }
                _ => (),
            }
            reply = &reply[4 + length..];
        }
        if self.rate_count == 0 {
            return Err(EOPNOTSUPP);
        }
        Ok(())
    }

    pub(crate) fn channels(&mut self, reply: &[u8]) -> Result {
        let count = usize::from(*reply.first().ok_or(EPROTO)?);
        let words = reply.get(1..1 + count * 4).ok_or(EPROTO)?;
        for bytes in words.chunks_exact(4) {
            let word = u32::from_le_bytes(bytes.try_into().unwrap());
            if !plain_channel(word) {
                continue;
            }
            let word = word as u16;
            if self.channels[..usize::from(self.channel_count)].contains(&word) {
                continue;
            }
            let slot = self
                .channels
                .get_mut(usize::from(self.channel_count))
                .ok_or(E2BIG)?;
            *slot = word;
            self.channel_count += 1;
        }
        if self.channel_count == 0 {
            return Err(EOPNOTSUPP);
        }
        Ok(())
    }
}

pub(crate) fn plain_channel(word: u32) -> bool {
    (1..=14).contains(&word) || (word & !0xff == 0x100 && (36..=177).contains(&(word & 0xff)))
}

#[kernel::macros::kunit_tests(centauri_caps)]
mod tests {
    use super::*;

    #[test]
    fn channel_extent_precedes_record_access() {
        let mut caps = Capabilities::new();
        assert_eq!(caps.channels(&[]), Err(EPROTO));
        assert_eq!(caps.channels(&[255]), Err(EPROTO));
    }

    #[test]
    fn wide_and_unknown_metadata_never_become_plain_channels() {
        let mut caps = Capabilities::new();
        let mut body = [0; 13];
        body[0] = 3;
        for (slot, channel) in body[1..]
            .chunks_exact_mut(4)
            .zip([0x6099bu32, 0x100b, 0x195])
        {
            slot.copy_from_slice(&channel.to_le_bytes());
        }
        assert_eq!(caps.channels(&body), Ok(()));
        assert_eq!(caps.channel_count, 1);
        assert_eq!(caps.channels[0], 0x195);
    }

    #[test]
    fn truncated_parameter_records_are_rejected() {
        let mut caps = Capabilities::new();
        assert_eq!(caps.parameters(&[6, 1, 119, 0]), Err(EPROTO));
        assert_eq!(caps.parameters(&[0xff, 0, 28, 0]), Err(EPROTO));
        assert_eq!(caps.parameters(&[0xbf, 0, 14]), Err(EPROTO));
    }
}
