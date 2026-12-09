//! Flydigi pads in XInput mode (Direwolf 4 as 045E:028E): the pad answers Flydigi's queries only
//! through Flydigi's own XUSB filter driver, which only administrators can open. When Flydigi Space
//! Station is installed its service (SYSTEM) already reads the pad, so the level is asked of it
//! instead, over the named pipe its app uses. Read-only; checked on hardware here (Direwolf 4).
//!
//!   pipe     \\.\pipe\fcs.sock
//!   frame    "FDG_PROTOCOL\n" | length (i32 LE) | protobuf
//!   request  IpcCommand { cmdId(1) = 4097 GetConnectedDevices, getConnectedDeviceParam(3) = {} }
//!   reply    IpcResult { cmdId(1) = 4097, getConnectedDevices(5) = { repeated DeviceInfo(1) } }
//!   DeviceInfo  productName 1, category 2 (1 = controller), connectType 3 (1 wired, 2 dongle,
//!               3 Bluetooth), uid 7, isConnected 8, battery 9, vendorId 11, productId 12
//!   battery  0 unknown, 1..5 bars of 20 %, 6 charging (the app's Power0..Power6 icons)
//!
//! Schema from the descriptors embedded in Space Station 4.2's app (resources/app.asar, Device.proto
//! and IpcCommand.proto).
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use crate::device::{DeviceKind, DeviceStatus, PollContext};

const PIPE: &str = r"\\.\pipe\fcs.sock";
const GET_CONNECTED_DEVICES: u64 = 4097;
const CONTROLLER: u64 = 1;
/// SECURITY_IDENTIFICATION: whoever serves the pipe may not act as this user.
const PIPE_QOS: u32 = 0x0001_0000;
/// Set while a request waits for the service, so a hung one cannot pile up threads.
static BUSY: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Default, PartialEq)]
pub struct Pad {
    pub name: String,
    pub uid: String,
    pub connect_type: u64,
    pub connected: bool,
    pub battery: u64,
    pub vid: u16,
    pub pid: u16,
}

fn varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let (mut r, mut s) = (0u64, 0);
    loop {
        let c = *b.get(*i)?;
        *i += 1;
        r |= u64::from(c & 0x7F) << s;
        if c < 0x80 {
            return Some(r);
        }
        s += 7;
        if s > 63 {
            return None;
        }
    }
}

enum Val<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

/// The top-level fields of a protobuf message; None when it is malformed.
fn fields(b: &[u8]) -> Option<Vec<(u64, Val<'_>)>> {
    let (mut out, mut i) = (Vec::new(), 0);
    while i < b.len() {
        let key = varint(b, &mut i)?;
        let v = match key & 7 {
            0 => Val::Int(varint(b, &mut i)?),
            2 => {
                let n = usize::try_from(varint(b, &mut i)?).ok()?;
                let v = b.get(i..i.checked_add(n)?)?;
                i += n;
                Val::Bytes(v)
            }
            5 => {
                i += 4;
                Val::Int(0)
            }
            1 => {
                i += 8;
                Val::Int(0)
            }
            _ => return None,
        };
        out.push((key >> 3, v));
    }
    (i == b.len()).then_some(out)
}

pub fn request() -> Vec<u8> {
    let body = [0x08, 0x81, 0x20, 0x1A, 0x00];
    let mut f = b"FDG_PROTOCOL\n".to_vec();
    f.extend_from_slice(&(body.len() as i32).to_le_bytes());
    f.extend_from_slice(&body);
    f
}

/// Takes the first complete frame off `buf`: Some(body), or None while it is incomplete.
fn take_frame(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let nl = buf.iter().position(|&b| b == b'\n')?;
    let len = usize::try_from(i32::from_le_bytes(buf.get(nl + 1..nl + 5)?.try_into().ok()?)).ok()?;
    let body = buf.get(nl + 5..nl + 5 + len)?.to_vec();
    buf.drain(..nl + 5 + len);
    Some(body)
}

/// The controllers listed in a GetConnectedDevices reply; None for any other message.
pub fn parse(body: &[u8]) -> Option<Vec<Pad>> {
    let top = fields(body)?;
    let cmd = top.iter().find_map(|(f, v)| matches!((f, v), (1, Val::Int(_))).then(|| if let Val::Int(c) = v { *c } else { 0 }))?;
    let Some(result) = top.iter().find_map(|(f, v)| if let (5, Val::Bytes(r)) = (f, v) { Some(*r) } else { None }) else {
        return (cmd == GET_CONNECTED_DEVICES).then(Vec::new); // no devices at all
    };
    let mut pads = Vec::new();
    for (f, v) in fields(result)? {
        let (1, Val::Bytes(d)) = (f, v) else { continue };
        let (mut pad, mut category) = (Pad::default(), 0);
        for (f, v) in fields(d)? {
            match (f, v) {
                (1, Val::Bytes(s)) => pad.name = String::from_utf8_lossy(s).into_owned(),
                (2, Val::Int(c)) => category = c,
                (3, Val::Int(c)) => pad.connect_type = c,
                (7, Val::Bytes(s)) => pad.uid = String::from_utf8_lossy(s).into_owned(),
                (8, Val::Int(c)) => pad.connected = c != 0,
                (9, Val::Int(c)) => pad.battery = c,
                (11, Val::Int(c)) => pad.vid = c as u16,
                (12, Val::Int(c)) => pad.pid = c as u16,
                _ => {}
            }
        }
        if category == CONTROLLER {
            pads.push(pad);
        }
    }
    Some(pads)
}

/// Asks the service; None when it is not running or does not answer within `ms`.
fn ask(ms: u64) -> Option<Vec<Pad>> {
    if BUSY.swap(true, Ordering::SeqCst) {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    // shortcut: a pipe read cannot time out, so a service that never answers leaves this thread
    // blocked until the service exits (and the pad unread); use overlapped I/O if that is ever seen.
    std::thread::spawn(move || {
        let run = || -> Option<Vec<Pad>> {
            let mut pipe = std::fs::OpenOptions::new().read(true).write(true).security_qos_flags(PIPE_QOS).open(PIPE).ok()?;
            pipe.write_all(&request()).ok()?;
            let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
            loop {
                let n = pipe.read(&mut chunk).ok().filter(|&n| n > 0)?;
                buf.extend_from_slice(&chunk[..n]);
                while let Some(body) = take_frame(&mut buf) {
                    if let Some(pads) = parse(&body) {
                        return Some(pads);
                    }
                }
                if buf.len() > 1 << 20 {
                    return None;
                }
            }
        };
        let r = run();
        BUSY.store(false, Ordering::SeqCst);
        let _ = tx.send(r);
    });
    rx.recv_timeout(Duration::from_millis(ms)).ok().flatten()
}

/// (percent, charging) from the service's 0..6 gauge.
fn level(battery: u64) -> Option<(i32, bool)> {
    match battery {
        1..=5 => Some((battery as i32 * 20, false)),
        6 => Some((-1, true)),
        _ => None,
    }
}

/// Lists pads the HID driver could not read, when a Flydigi pad in XInput mode is plugged in.
pub fn poll(ctx: &mut PollContext) {
    let xinput = (0x045E, 0x028E);
    if ctx.is_claimed(xinput.0, xinput.1) || !ctx.colls.iter().any(|c| (c.vid, c.pid) == xinput) {
        return;
    }
    let Some(pads) = ask(1500) else { return };
    for pad in pads.into_iter().filter(|p| p.connected && (p.vid, p.pid) == xinput) {
        let Some((percent, charging)) = level(pad.battery) else { continue };
        let name = pad.name.trim_start_matches("Controller (").trim_end_matches(')').to_string();
        let s = DeviceStatus {
            key: format!("flydigi:station:{}", pad.uid),
            name: if name.is_empty() { "Flydigi controller".into() } else { name },
            kind: DeviceKind::Gamepad,
            via: match pad.connect_type {
                1 => "USB cable",
                3 => "Bluetooth",
                _ => "2.4 GHz receiver",
            }
            .into(),
            percent,
            charging,
            hw: Some(xinput),
            grace_sec: 60,
            ..Default::default()
        };
        ctx.add(s, xinput.0, xinput.1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_from_space_station() {
        // DeviceInfo as the service sent it for a Direwolf 4 on its dongle, battery 4.
        let mut dev = vec![0x0A, 31];
        dev.extend_from_slice(b"Controller (Flydigi Direwolf 4)");
        dev.extend_from_slice(&[0x10, 0x01, 0x18, 0x02, 0x3A, 0x08]);
        dev.extend_from_slice(b"383003E2");
        dev.extend_from_slice(&[0x40, 0x01, 0x48, 0x04, 0x58, 0xDE, 0x08, 0x60, 0x8E, 0x05]);
        let mut result = vec![0x0A, dev.len() as u8];
        result.extend_from_slice(&dev);
        let mut body = vec![0x08, 0x81, 0x20, 0x10, 0x01, 0x2A, result.len() as u8];
        body.extend_from_slice(&result);
        let mut buf = b"FDG_PROTOCOL\n".to_vec();
        buf.extend_from_slice(&(body.len() as i32).to_le_bytes());
        buf.extend_from_slice(&body);
        buf.extend_from_slice(b"FDG_PRO"); // the next frame, unfinished
        let frame = take_frame(&mut buf).unwrap();
        assert_eq!(buf, b"FDG_PRO");
        let pads = parse(&frame).unwrap();
        assert_eq!(pads.len(), 1);
        let p = &pads[0];
        assert_eq!(
            (p.name.as_str(), p.uid.as_str(), p.battery, p.vid, p.pid, p.connected),
            ("Controller (Flydigi Direwolf 4)", "383003E2", 4, 0x045E, 0x028E, true)
        );
        assert_eq!(level(4), Some((80, false)));
        assert_eq!(level(6), Some((-1, true)));
        assert_eq!(level(0), None);
    }

    #[test]
    fn other_messages_are_skipped() {
        assert_eq!(parse(&[0x08, 0x82, 0x20, 0x10, 0x01]), None); // DeviceConnectionChanged
        assert_eq!(parse(&[0x08, 0x81, 0x20, 0x10, 0x01]), Some(vec![])); // nothing connected
        assert_eq!(parse(&[0x08, 0x81, 0x20, 0x2A, 0x05, 0x0A]), None); // truncated
        assert_eq!(&request()[..13], b"FDG_PROTOCOL\n");
    }
}
