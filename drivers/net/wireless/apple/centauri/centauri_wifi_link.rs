// SPDX-License-Identifier: GPL-2.0-only

//! Peer-checked link metadata and public IEEE operating-channel elements.

use kernel::prelude::*;

pub(crate) const QUERY: u32 = 0x2000e;
pub(crate) const SIGNAL: u8 = 1;
pub(crate) const CHANNEL: u8 = 2;
pub(crate) const HT: u8 = 4;
const LINK_STATUS: u16 = 0x172;
const BEACON_REPORT: u16 = 0x12c;
// The returned report has a fixed metadata prefix before its IEEE beacon.
const BEACON_METADATA_BYTES: usize = 120;

#[repr(C)]
#[derive(Default)]
pub(crate) struct Information {
    pub(crate) width_mhz: u16,
    pub(crate) signal: i8,
    pub(crate) primary: u8,
    pub(crate) center: u8,
    pub(crate) band: u8,
    pub(crate) valid: u8,
}

fn record(mut data: &[u8], wanted: u16) -> Result<&[u8]> {
    let mut found = None;
    while !data.is_empty() {
        if data.len() < 4 {
            return Err(ENODATA);
        }
        let tag = u16::from_le_bytes([data[0], data[1]]);
        let bytes = usize::from(u16::from_le_bytes([data[2], data[3]]));
        let value = data.get(4..4 + bytes).ok_or(ENODATA)?;
        if tag == wanted {
            if found.is_some() {
                return Err(ENODATA);
            }
            found = Some(value);
        }
        data = &data[4 + bytes..];
    }
    found.ok_or(ENODATA)
}

pub(crate) fn station(reply: &[u8], peer: &[u8; 6]) -> Result<Information> {
    let status = record(reply, LINK_STATUS)?;
    if status.len() != 25 || status[13..19] != peer[..] {
        return Err(ENODATA);
    }
    let word = u32::from_le_bytes(status[5..9].try_into().unwrap());
    let band = ((word >> 8) & 3) as u8;
    if band > 1 {
        return Err(ENODATA);
    }
    let mut info = Information {
        signal: status[4] as i8,
        band,
        center: word as u8,
        valid: SIGNAL,
        ..Default::default()
    };
    if super::centauri_wifi_caps::plain_channel(word) {
        info.primary = word as u8;
        info.width_mhz = 20;
        info.valid |= CHANNEL;
    }
    Ok(info)
}

pub(crate) fn operating_channel(reply: &[u8], peer: &[u8; 6], info: &mut Information) -> Result {
    if reply.len() < 8 || reply[1] != 2 {
        return Err(ENODATA);
    }
    let report = record(&reply[8..], BEACON_REPORT)?;
    let frame = report.get(BEACON_METADATA_BYTES..).ok_or(ENODATA)?;
    if frame.len() < 36
        || u16::from_le_bytes([frame[0], frame[1]]) & 0xff != 0x80
        || frame[10..16] != peer[..]
        || frame[16..22] != peer[..]
    {
        return Err(ENODATA);
    }
    let mut ies = &frame[36..];
    let (mut ds, mut ht, mut vht) = (None, None, None);
    while !ies.is_empty() {
        if ies.len() < 2 {
            return Err(ENODATA);
        }
        let size = usize::from(ies[1]);
        let value = ies.get(2..2 + size).ok_or(ENODATA)?;
        match ies[0] {
            3 => {
                if size != 1 || ds.replace(value[0]).is_some() {
                    return Err(ENODATA);
                }
            }
            61 => {
                if size != 22 || ht.replace(value).is_some() {
                    return Err(ENODATA);
                }
            }
            192 => {
                if size != 5 || vht.replace(value).is_some() {
                    return Err(ENODATA);
                }
            }
            _ => (),
        }
        ies = &ies[2 + size..];
    }
    let primary = match (ds, ht) {
        (Some(ds), Some(ht)) if ds != ht[0] => return Err(ENODATA),
        (_, Some(ht)) => ht[0],
        (Some(ds), None) => ds,
        _ => return Err(ENODATA),
    };
    if !super::centauri_wifi_caps::plain_channel(u32::from(primary) | (u32::from(info.band) << 8)) {
        return Err(ENODATA);
    }
    let mut center = primary;
    let mut width = 20;
    if let Some(ht) = ht {
        if ht[1] & 4 != 0 {
            center = match ht[1] & 3 {
                1 => primary.checked_add(2).ok_or(ENODATA)?,
                3 => primary.checked_sub(2).ok_or(ENODATA)?,
                _ => return Err(ENODATA),
            };
            width = 40;
        }
    }
    if let Some(vht) = vht {
        match vht[0] {
            0 => (),
            1 if vht[1] != 0 && vht[2] == 0 => {
                width = 80;
                center = vht[1];
            }
            1 if vht[1] != 0 && vht[1].abs_diff(vht[2]) == 8 => {
                width = 160;
                center = vht[2];
            }
            2 if vht[1] != 0 && vht[2] == 0 => {
                width = 160;
                center = vht[1];
            }
            // Noncontiguous 80+80 MHz is outside the advertised initial subset.
            _ => return Err(ENODATA),
        }
    }
    // The interface query may retain a beacon from an earlier scan. Never
    // replace live channel metadata with a different operating center.
    if center != info.center {
        return Err(ENODATA);
    }
    info.primary = primary;
    info.center = center;
    info.width_mhz = width;
    info.valid |= CHANNEL | if ht.is_some() { HT } else { 0 };
    Ok(())
}

#[kernel::macros::kunit_tests(centauri_link)]
mod tests {
    use super::*;

    const PEER: [u8; 6] = [2, 4, 6, 8, 10, 12];

    fn beacon_reply() -> [u8; 202] {
        let mut reply = [0; 202];
        reply[1] = 2;
        reply[8..10].copy_from_slice(&BEACON_REPORT.to_le_bytes());
        reply[10..12].copy_from_slice(&190u16.to_le_bytes());
        let frame = &mut reply[12 + BEACON_METADATA_BYTES..];
        frame[0] = 0x80;
        frame[10..16].copy_from_slice(&PEER);
        frame[16..22].copy_from_slice(&PEER);
        frame[36..39].copy_from_slice(&[3, 1, 149]);
        frame[39..43].copy_from_slice(&[61, 22, 149, 5]);
        frame[63..70].copy_from_slice(&[192, 5, 1, 155, 0, 0, 0]);
        reply
    }

    #[test]
    fn distinguish_primary_from_wide_channel_center() {
        let mut info = Information {
            band: 1,
            center: 155,
            ..Default::default()
        };
        assert_eq!(operating_channel(&beacon_reply(), &PEER, &mut info), Ok(()));
        assert_eq!(info.primary, 149);
        assert_eq!(info.center, 155);
        assert_eq!(info.width_mhz, 80);
    }

    #[test]
    fn reject_truncated_report_and_noncontiguous_channel() {
        let mut reply = beacon_reply();
        let mut info = Information {
            band: 1,
            center: 155,
            ..Default::default()
        };
        assert_eq!(
            operating_channel(&reply[..201], &PEER, &mut info),
            Err(ENODATA)
        );
        reply[199] = 42;
        assert_eq!(operating_channel(&reply, &PEER, &mut info), Err(ENODATA));
        assert_eq!(info.valid & CHANNEL, 0);
    }

    #[test]
    fn plain_live_channel_does_not_require_a_cached_beacon() {
        let mut reply = [0; 29];
        reply[..2].copy_from_slice(&LINK_STATUS.to_le_bytes());
        reply[2..4].copy_from_slice(&25u16.to_le_bytes());
        reply[9..13].copy_from_slice(&11u32.to_le_bytes());
        reply[17..23].copy_from_slice(&PEER);
        let info = station(&reply, &PEER).unwrap();
        assert_eq!(info.valid & CHANNEL, CHANNEL);
        assert_eq!((info.primary, info.center, info.width_mhz), (11, 11, 20));
    }

    #[test]
    fn stale_beacon_center_cannot_override_current_channel() {
        let mut info = Information {
            band: 1,
            center: 42,
            ..Default::default()
        };
        assert_eq!(
            operating_channel(&beacon_reply(), &PEER, &mut info),
            Err(ENODATA)
        );
        assert_eq!(info.valid & CHANNEL, 0);
    }

    #[test]
    fn never_use_another_peers_signal() {
        let mut reply = [0; 29];
        reply[..2].copy_from_slice(&LINK_STATUS.to_le_bytes());
        reply[2..4].copy_from_slice(&25u16.to_le_bytes());
        reply[17..23].copy_from_slice(&PEER);
        let mut other = PEER;
        other[5] ^= 2;
        assert_eq!(station(&reply, &other).map(|_| ()), Err(ENODATA));
    }
}
