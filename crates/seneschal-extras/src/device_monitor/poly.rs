//! Wireless-link probe for Plantronics/Poly USB dongles.
//!
//! Standard Linux exposes `wireless_status` only for a few USB dongles, and
//! Poly BT600/BT700 dongles are not among them: the USB audio card stays
//! enumerated while the paired headset is powered off or out of range. The
//! dongle answers Poly's native HID session protocol only while the headset is
//! linked, so this probe sends the dongle and headset HELLO frames and treats
//! an unanswered headset HELLO as "disconnected".
//!
//! This is intentionally isolated from button/mute handling: it only provides
//! a link-status signal for the reconnect greeting and never parses or
//! synthesizes user controls. It is used only when the standard
//! Pulse/BlueZ/`wireless_status` signals cannot observe the wireless link.

use std::fs::OpenOptions;
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const REPORT_ID: u8 = 0x07;
const HDR1: u8 = 0x01;
const HDR2: u8 = 0x01;
const HDR3: u8 = 0x10;
const ADDR_DONGLE: u8 = 0x00;
const ADDR_HEADSET: u8 = 0x20;
const ADDR_HEADSET_REPLY: u8 = 0x02;
const OP_HELLO: u8 = 0x01;
const OP_HELLO_ACK: u8 = 0x08;
const HELLO_ARG1: u8 = 0x01;
const HELLO_ARG2: u8 = 0x02;
const OFF_ADDR: usize = 5;
const OFF_OP: usize = 8;
const OFF_GRP: usize = 9;
const OFF_ITEM: usize = 10;
const MIN_FRAME_LEN: usize = OFF_ITEM + 1;

const DONGLE_ACK_TIMEOUT: Duration = Duration::from_millis(350);
const HEADSET_ACK_TIMEOUT: Duration = Duration::from_millis(700);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PolyHidraw {
    pub path: PathBuf,
    pub name: String,
    pub out_size: usize,
}

#[derive(Debug)]
pub(super) enum ProbeResult {
    Connected,
    Disconnected,
    /// The dongle itself did not speak the expected protocol or the node
    /// could not be opened; callers fall back to the generic audio presence.
    Unavailable(String),
}

/// Locate a Plantronics/Poly dongle hidraw node. Only the two known dongle
/// report sizes are accepted; unknown vendor products are left alone.
pub(super) fn find_hidraw() -> Option<PolyHidraw> {
    let entries = std::fs::read_dir("/sys/class/hidraw").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let uevent = match std::fs::read_to_string(entry.path().join("device/uevent")) {
            Ok(text) => text,
            Err(_) => continue,
        };
        let (vendor, product) = match parse_hid_id(&uevent) {
            Some(ids) => ids,
            None => continue,
        };
        if vendor != 0x047f {
            continue;
        }
        let out_size = match product {
            0x02e6 => 504, // Poly BT700
            0x02ee => 64,  // Poly BT600
            _ => continue,
        };
        let hid_name = uevent
            .lines()
            .find_map(|line| line.strip_prefix("HID_NAME="))
            .unwrap_or("Plantronics dongle")
            .trim()
            .to_string();
        return Some(PolyHidraw {
            path: PathBuf::from(format!("/dev/{name}")),
            name: hid_name,
            out_size,
        });
    }
    None
}

fn parse_hid_id(uevent: &str) -> Option<(u16, u16)> {
    let line = uevent
        .lines()
        .find_map(|line| line.strip_prefix("HID_ID="))?;
    let mut parts = line.trim().split(':');
    let _bus = parts.next()?;
    let vendor = u16::from_str_radix(parts.next()?, 16).ok()?;
    let product = u16::from_str_radix(parts.next()?, 16).ok()?;
    Some((vendor, product))
}

/// Build a HELLO frame padded to the dongle's declared output report size.
fn hello_frame(addr: u8, out_size: usize) -> Vec<u8> {
    let mut frame = vec![0u8; out_size.max(MIN_FRAME_LEN)];
    frame[0] = REPORT_ID;
    frame[1] = HDR1;
    frame[2] = HDR2;
    frame[3] = HDR3;
    frame[4] = 0x07;
    frame[OFF_ADDR] = addr;
    frame[OFF_OP] = OP_HELLO;
    frame[OFF_GRP] = HELLO_ARG1;
    frame[OFF_ITEM] = HELLO_ARG2;
    frame
}

/// True for the solicited HELLO ack sourced from `addr` (0x00 dongle,
/// 0x02 headset). Catalogue fragments and unsolicited events are skipped.
fn is_hello_ack(bytes: &[u8], addr: u8) -> bool {
    bytes.len() >= MIN_FRAME_LEN
        && bytes[0] == REPORT_ID
        && bytes[1] == HDR1
        && bytes[2] == HDR2
        && bytes[3] == HDR3
        && bytes[OFF_ADDR] == addr
        && bytes[OFF_OP] == OP_HELLO_ACK
        && bytes[OFF_GRP] == HELLO_ARG1
        && bytes[OFF_ITEM] == HELLO_ARG2
}

pub(super) fn probe(device: &PolyHidraw) -> ProbeResult {
    match probe_inner(device) {
        Ok(true) => ProbeResult::Connected,
        Ok(false) => ProbeResult::Disconnected,
        Err(error) => ProbeResult::Unavailable(format!(
            "No se pudo sondear el enlace del headset en {} ({}): {error}",
            device.path.display(),
            device.name
        )),
    }
}

fn probe_inner(device: &PolyHidraw) -> io::Result<bool> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&device.path)?;
    let fd = file.as_raw_fd();
    drain_input(fd);

    write_all(fd, &hello_frame(ADDR_DONGLE, device.out_size))?;
    if !wait_for_ack(fd, ADDR_DONGLE, DONGLE_ACK_TIMEOUT)? {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "el dongle no respondió al HELLO",
        ));
    }

    write_all(fd, &hello_frame(ADDR_HEADSET, device.out_size))?;
    wait_for_ack(fd, ADDR_HEADSET_REPLY, HEADSET_ACK_TIMEOUT)
}

fn drain_input(fd: RawFd) {
    let mut buffer = [0u8; 512];
    loop {
        let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if read <= 0 {
            break;
        }
    }
}

fn write_all(fd: RawFd, bytes: &[u8]) -> io::Result<()> {
    let mut written = 0usize;
    let deadline = Instant::now() + Duration::from_millis(500);
    while written < bytes.len() {
        let result =
            unsafe { libc::write(fd, bytes[written..].as_ptr().cast(), bytes.len() - written) };
        if result > 0 {
            written += result as usize;
            continue;
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::WouldBlock => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, error));
                }
                wait_for_fd(fd, libc::POLLOUT, remaining)?;
            }
            _ => return Err(error),
        }
    }
    Ok(())
}

fn wait_for_fd(fd: RawFd, events: i16, timeout: Duration) -> io::Result<bool> {
    let mut poll_fd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    let result = unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) };
    if result < 0 {
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(error);
    }
    if result == 0 {
        return Ok(false);
    }
    if poll_fd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        return Err(io::Error::new(
            io::ErrorKind::BrokenPipe,
            "hidraw reportó error/desconexión",
        ));
    }
    Ok(poll_fd.revents & events != 0)
}

fn wait_for_ack(fd: RawFd, addr: u8, timeout: Duration) -> io::Result<bool> {
    let deadline = Instant::now() + timeout;
    let mut buffer = [0u8; 512];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        if !wait_for_fd(fd, libc::POLLIN, remaining)? {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            continue;
        }
        let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if read < 0 {
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => continue,
                _ => return Err(error),
            }
        }
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "hidraw cerrado",
            ));
        }
        let read = read as usize;
        if is_hello_ack(&buffer[..read], addr) {
            return Ok(true);
        }
    }
}

/// True when `path` is a hidraw name path owned by a Poly dongle probe (used
/// by tests and diagnostics to avoid confusing unrelated HID nodes).
#[allow(dead_code)]
pub(super) fn is_poly_hidraw_path(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let uevent_path = Path::new("/sys/class/hidraw")
        .join(name)
        .join("device/uevent");
    std::fs::read_to_string(uevent_path)
        .ok()
        .and_then(|uevent| parse_hid_id(&uevent))
        .is_some_and(|(vendor, product)| vendor == 0x047f && matches!(product, 0x02e6 | 0x02ee))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_poly_hid_id() {
        assert_eq!(
            parse_hid_id("DRIVER=plantronics\nHID_ID=0003:0000047F:000002E6\n"),
            Some((0x047f, 0x02e6))
        );
        assert_eq!(parse_hid_id("no id here"), None);
    }

    #[test]
    fn builds_padded_hello_frames_and_matches_acks() {
        let frame = hello_frame(ADDR_HEADSET, 504);
        assert_eq!(frame.len(), 504);
        assert_eq!(
            &frame[..11],
            &[0x07, 0x01, 0x01, 0x10, 0x07, 0x20, 0, 0, 0x01, 0x01, 0x02]
        );

        let mut ack = vec![0u8; 64];
        ack[0] = 0x07;
        ack[1] = 0x01;
        ack[2] = 0x01;
        ack[3] = 0x10;
        ack[5] = ADDR_HEADSET_REPLY;
        ack[8] = OP_HELLO_ACK;
        ack[9] = 1;
        ack[10] = 2;
        assert!(is_hello_ack(&ack, ADDR_HEADSET_REPLY));
        assert!(!is_hello_ack(&ack, ADDR_DONGLE));

        // Catalogue fragments after the HELLO ack do not match the header.
        ack[2] = 0x02;
        assert!(!is_hello_ack(&ack, ADDR_HEADSET_REPLY));
    }
}
