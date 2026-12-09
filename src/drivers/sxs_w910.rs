//! SXS-W910 wireless macro pad (Shenzhen Yixintong) on its 2.4 GHz receiver B6A4:4101, product
//! string "K100 Keyboard".
//!
//! Protocol captured from the vendor software and checked on the device by its owner (#1140).
//! Interface 2, vendor collection FF01:0001, feature report 06 (41 bytes):
//!
//!   set  06 00 01 81 SQ 00 00 00 03 00 ..       SQ = any sequence number, echoed back
//!   get  06 00 01 81 SQ 00 00 00 03 01 ST ..    20-70 ms later; ST bit 7 charging, bits 0..6 level
//!
//! All zeros after the report id: the pad is switched off. Only this status request is sent.
use std::sync::atomic::{AtomicU8, Ordering};

use crate::device::{DeviceKind, DeviceStatus, PollContext};
use crate::hid::{HidColl, HidDev};
use crate::util::sleep_ms;

const VID: u16 = 0xB6A4;
const PID: u16 = 0x4101;
const REPORT: u8 = 0x06;
const LEN: u16 = 41;

fn request(seq: u8) -> [u8; 9] {
    [REPORT, 0x00, 0x01, 0x81, seq, 0, 0, 0, 0x03]
}

/// `(level, charging)` from the reply to the request numbered `seq`.
fn parse(r: &[u8], seq: u8) -> Option<(i32, bool)> {
    if r.len() < 11 || r[..9] != request(seq) || r[9] != 0x01 {
        return None;
    }
    let level = i32::from(r[10] & 0x7F);
    (1..=100).contains(&level).then_some((level, r[10] & 0x80 != 0))
}

fn read(c: &HidColl) -> Option<(i32, bool)> {
    static SEQ: AtomicU8 = AtomicU8::new(1);
    let d = HidDev::open(c).or_else(|| HidDev::open_feature_only(c))?;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    if !d.set_feature(&request(seq)) {
        return None;
    }
    (0..4).find_map(|_| {
        sleep_ms(50);
        parse(&d.get_feature(REPORT)?, seq)
    })
}

pub fn poll(ctx: &mut PollContext) {
    if ctx.is_claimed(VID, PID) {
        return;
    }
    let colls = ctx.find(VID, PID, |c| c.page() == 0xFF01 && c.usage() == 0x0001 && c.feat_len() == LEN);
    if colls.is_empty() {
        return;
    }
    let base = DeviceStatus {
        key: "sxs_w910".into(),
        name: "SXS-W910 macro pad".into(),
        kind: DeviceKind::Keyboard,
        via: "2.4 GHz receiver".into(),
        hw: Some((VID, PID)),
        grace_sec: 60,
        ..Default::default()
    };
    let s = match colls.iter().find_map(read) {
        Some((percent, charging)) => DeviceStatus { percent, charging, ..base },
        None => DeviceStatus { connected: false, ..base },
    };
    ctx.add(s, VID, PID);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies() {
        let reply = |seq, st| [0x06, 0x00, 0x01, 0x81, seq, 0, 0, 0, 0x03, 0x01, st, 0];
        assert_eq!(parse(&reply(7, 0xCB), 7), Some((75, true)));
        assert_eq!(parse(&reply(7, 0x58), 7), Some((88, false)));
        assert_eq!(parse(&reply(6, 0x58), 7), None); // an older reply
        assert_eq!(parse(&[0x06, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0], 7), None); // switched off
        assert_eq!(parse(&request(7), 7), None); // the request read back
    }
}
