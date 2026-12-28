//! Linux evdev monitor for standard audio-device buttons.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::{
    BUTTON_DEBOUNCE, ButtonDebouncer, ClassifiedInput, DeviceControlDevice, DeviceControlEvent,
    DeviceControlsStatus, DeviceSwitch, HOTPLUG_SCAN_INTERVAL, classify_evdev,
};
use seneschal_common::device_controls::DeviceButton;

const SYSFS_INPUT: &str = "/sys/class/input";

/// Pure eligibility rule. `device_filter` entries (comma-separated,
/// case-insensitive) are matched against name/phys/vendor:product; when empty,
/// only audio HID devices and BlueZ AVRCP virtual inputs are eligible.
fn eligibility_reason(
    name: &str,
    phys: &str,
    vendor_id: Option<&str>,
    product_id: Option<&str>,
    device_filter: &str,
    usb_audio_sibling: bool,
    bluetooth_hid: bool,
) -> Option<String> {
    let filters: Vec<String> = device_filter
        .split(',')
        .map(|part| part.trim().to_ascii_lowercase())
        .filter(|part| !part.is_empty())
        .collect();
    if !filters.is_empty() {
        let ids = match (vendor_id, product_id) {
            (Some(vendor), Some(product)) => format!("{vendor}:{product}"),
            _ => String::new(),
        };
        let haystack = format!("{name} {phys} {ids}").to_ascii_lowercase();
        return filters
            .iter()
            .any(|filter| haystack.contains(filter))
            .then(|| "filter".to_string());
    }

    if name.to_ascii_lowercase().contains("avrcp") {
        return Some("avrcp".to_string());
    }
    if usb_audio_sibling {
        return Some("audio-HID".to_string());
    }
    if bluetooth_hid {
        return Some("bluetooth-HID".to_string());
    }
    None
}

/// Parse the sysfs `capabilities/key` bitmap (hex words, most significant
/// word first) into Linux key codes.
fn parse_key_bitmap(raw: &str) -> HashSet<u16> {
    let words: Vec<u64> = raw
        .split_whitespace()
        .filter_map(|word| u64::from_str_radix(word.trim_start_matches("0x"), 16).ok())
        .collect();
    let mut codes = HashSet::new();
    for (index_from_left, word) in words.iter().enumerate() {
        let base = (words.len() - 1 - index_from_left) as u64 * 64;
        for bit in 0..64u64 {
            if word & (1u64 << bit) != 0 {
                let code = base + bit;
                if code <= u16::MAX as u64 {
                    codes.insert(code as u16);
                }
            }
        }
    }
    codes
}

fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn device_dir_for(event_name: &str) -> PathBuf {
    Path::new(SYSFS_INPUT).join(event_name).join("device")
}

/// True when a nearby USB device ancestor exposes an Audio Class interface
/// (class 01) in its interface siblings. This is how USB headsets and dongles
/// such as the Poly BT700 are recognized regardless of their HID vendor page.
fn ancestor_has_audio_usb_interface(device_dir: &Path) -> bool {
    let Ok(real) = std::fs::canonicalize(device_dir) else {
        return false;
    };
    for ancestor in real.ancestors().take(7) {
        let Ok(entries) = std::fs::read_dir(ancestor) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if read_trimmed(&path.join("bInterfaceClass")).as_deref() == Some("01") {
                return true;
            }
        }
    }
    false
}

/// True when a HID ancestor reports Bluetooth as its bus (`HID_ID=0005:...`
/// or `BUS=0005`). Covers HID-over-GATT/classic-Bluetooth headsets that expose
/// standard consumer/telephony usages.
fn ancestor_is_bluetooth_hid(device_dir: &Path) -> bool {
    let Ok(real) = std::fs::canonicalize(device_dir) else {
        return false;
    };
    for ancestor in real.ancestors().take(7) {
        let uevent = ancestor.join("uevent");
        let Some(text) = std::fs::read_to_string(uevent).ok() else {
            continue;
        };
        if text
            .lines()
            .any(|line| line.starts_with("HID_ID=0005:") || line == "BUS=0005")
        {
            return true;
        }
    }
    false
}

fn read_device(path: &Path, device_filter: &str) -> Option<DeviceControlDevice> {
    let event_name = path.file_name()?.to_str()?;
    let device_dir = device_dir_for(event_name);
    let keys =
        parse_key_bitmap(&std::fs::read_to_string(device_dir.join("capabilities/key")).ok()?);
    let buttons: Vec<DeviceButton> = DeviceButton::ALL
        .into_iter()
        .filter(|button| {
            super::key_code_for_button(*button).is_some_and(|code| keys.contains(&code))
                || (*button == DeviceButton::Stop && keys.contains(&166))
        })
        .collect();
    if buttons.is_empty() {
        return None;
    }
    let name = read_trimmed(&device_dir.join("name")).unwrap_or_else(|| event_name.to_string());
    let phys = read_trimmed(&device_dir.join("phys")).unwrap_or_default();
    let vendor_id = read_trimmed(&device_dir.join("id/vendor"));
    let product_id = read_trimmed(&device_dir.join("id/product"));
    let usb_audio = ancestor_has_audio_usb_interface(&device_dir);
    let bluetooth_hid = ancestor_is_bluetooth_hid(&device_dir);
    let eligibility = eligibility_reason(
        &name,
        &phys,
        vendor_id.as_deref(),
        product_id.as_deref(),
        device_filter,
        usb_audio,
        bluetooth_hid,
    );
    Some(DeviceControlDevice {
        path: path.display().to_string(),
        name,
        phys,
        vendor_id,
        product_id,
        buttons,
        eligibility,
    })
}

pub(super) fn enumerate_devices(device_filter: &str) -> Vec<DeviceControlDevice> {
    let Ok(entries) = std::fs::read_dir("/dev/input") else {
        return Vec::new();
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("event"))
        })
        .collect();
    paths.sort();
    paths
        .iter()
        .filter_map(|path| read_device(path, device_filter))
        .collect()
}

fn open_event_device(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
}

struct OpenDevice {
    info: DeviceControlDevice,
    handle: JoinHandle<()>,
}

pub(super) fn spawn(
    device_filter: String,
    sender: mpsc::Sender<DeviceControlEvent>,
    status: Arc<Mutex<DeviceControlsStatus>>,
    shutdown: Arc<AtomicBool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        info!(
            target: "device_controls",
            filter = %device_filter,
            "Device control monitor started (Linux evdev, scan every {}s)",
            HOTPLUG_SCAN_INTERVAL.as_secs()
        );
        let mut open: HashMap<String, OpenDevice> = HashMap::new();
        let mut denied: HashMap<String, String> = HashMap::new();
        let mut announced_ready = false;
        let mut interval = tokio::time::interval(HOTPLUG_SCAN_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            interval.tick().await;
            if shutdown.load(Ordering::SeqCst) {
                break;
            }

            let current: HashMap<String, DeviceControlDevice> = enumerate_devices(&device_filter)
                .into_iter()
                .filter(|device| device.eligibility.is_some())
                .map(|device| (device.path.clone(), device))
                .collect();

            // Remove devices that disappeared, changed metadata, or whose
            // reader task ended (e.g. unplugged mid-read).
            let open_paths: Vec<String> = open.keys().cloned().collect();
            for path in open_paths {
                let stale = match (open.get(&path), current.get(&path)) {
                    (Some(entry), Some(info)) => entry.info != *info || entry.handle.is_finished(),
                    (_, None) => true,
                    _ => false,
                };
                if stale && let Some(entry) = open.remove(&path) {
                    entry.handle.abort();
                    let _ =
                        sender.try_send(DeviceControlEvent::DeviceRemoved { device: entry.info });
                }
            }
            denied.retain(|path, _| current.contains_key(path));

            // Open newly eligible devices. Opening is read-only and non-grabbing.
            for (path, info) in &current {
                if open.contains_key(path) {
                    continue;
                }
                match open_event_device(path) {
                    Ok(file) => match AsyncFd::new(file) {
                        Ok(async_fd) => {
                            let task_info = info.clone();
                            let tx = sender.clone();
                            let handle = tokio::spawn(async move {
                                read_loop(async_fd, task_info, tx).await;
                            });
                            open.insert(
                                path.clone(),
                                OpenDevice {
                                    info: info.clone(),
                                    handle,
                                },
                            );
                            denied.remove(path);
                            let _ = sender.try_send(DeviceControlEvent::DeviceAdded {
                                device: info.clone(),
                            });
                        }
                        Err(error) => {
                            denied.insert(
                                path.clone(),
                                format!("No se pudo registrar {}: {error}", info.name),
                            );
                        }
                    },
                    Err(error) if error.kind() == ErrorKind::PermissionDenied => {
                        let message = format!(
                            "Sin permiso para leer {} ({}); concede acceso con una regla udev con uaccess o añade el usuario al grupo input",
                            path, info.name
                        );
                        if !denied.contains_key(path) {
                            warn!(
                                target: "device_controls",
                                device = %info.name,
                                path = %path,
                                "No permission to read {} ({}); device controls need a udev uaccess rule or membership in the input group",
                                path,
                                info.name
                            );
                            let _ = sender.try_send(DeviceControlEvent::MonitorError {
                                message: message.clone(),
                            });
                        }
                        denied.insert(path.clone(), message);
                    }
                    Err(error) => {
                        denied.insert(
                            path.clone(),
                            format!("No se pudo abrir {} ({}): {error}", path, info.name),
                        );
                    }
                }
            }

            let mut st = status
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.enabled = true;
            st.platform_supported = true;
            st.monitor_active = true;
            st.devices = open.values().map(|entry| entry.info.summary()).collect();
            st.devices.sort();
            st.last_error = denied.values().next().cloned();
            drop(st);
            if !announced_ready {
                announced_ready = true;
                let _ = sender.try_send(DeviceControlEvent::MonitorReady);
            }
        }

        for (_, entry) in open.drain() {
            entry.handle.abort();
        }
        let mut st = status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.monitor_active = false;
        st.devices.clear();
        debug!(target: "device_controls", "Device control monitor stopped");
    })
}

async fn read_loop(
    async_fd: AsyncFd<File>,
    device: DeviceControlDevice,
    sender: mpsc::Sender<DeviceControlEvent>,
) {
    let entry_size = std::mem::size_of::<libc::input_event>();
    let mut events = unsafe { std::mem::zeroed::<[libc::input_event; 32]>() };
    let mut debouncer = ButtonDebouncer::new(BUTTON_DEBOUNCE);
    let mut switch_state: HashMap<DeviceSwitch, bool> = HashMap::new();

    loop {
        let mut guard = match async_fd.readable().await {
            Ok(guard) => guard,
            Err(error) => {
                debug!(target: "device_controls", device = %device.name, "readable() failed: {error}");
                break;
            }
        };
        let read_result = guard.try_io(|inner| {
            let mut file = inner.get_ref();
            // SAFETY: `events` is a live, aligned, zero-initialised buffer; the
            // byte slice covers exactly its storage and is passed to `read` for
            // initialization before any element is observed.
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(
                    events.as_mut_ptr() as *mut u8,
                    std::mem::size_of_val(&events),
                )
            };
            file.read(bytes)
        });
        let bytes_read = match read_result {
            Ok(Ok(0)) => break,
            Ok(Ok(count)) => count,
            Ok(Err(error)) if error.kind() == ErrorKind::WouldBlock => continue,
            Ok(Err(error)) if error.kind() == ErrorKind::Interrupted => continue,
            Ok(Err(error)) => {
                debug!(target: "device_controls", device = %device.name, "evdev read failed: {error}");
                break;
            }
            Err(_would_block) => continue,
        };
        let count = (bytes_read / entry_size).min(events.len());
        for event in &events[..count] {
            match classify_evdev(event.type_, event.code, event.value) {
                Some(ClassifiedInput::Button(button)) => {
                    if !debouncer.accepts(button, Instant::now()) {
                        continue;
                    }
                    let _ = sender.try_send(DeviceControlEvent::Button {
                        device: device.clone(),
                        button,
                        raw_code: event.code,
                    });
                }
                Some(ClassifiedInput::Switch(switch, active))
                    if switch_state.insert(switch, active) != Some(active) =>
                {
                    let _ = sender.try_send(DeviceControlEvent::Switch {
                        device: device.clone(),
                        switch,
                        active,
                    });
                }
                Some(ClassifiedInput::Switch(_, _)) => {}
                None => {
                    if event.type_ == 0x01 && event.value == 1 {
                        debug!(
                            target: "device_controls",
                            device = %device.name,
                            raw_code = event.code,
                            "Unclassified key press on audio HID device"
                        );
                    }
                }
            }
        }
    }
    debug!(target: "device_controls", device = %device.name, "device reader stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_poly_bt700_capability_bitmap() {
        let codes = parse_key_bitmap("100000000008000 3800000000 8c000000000000 0");
        let expected = [
            DeviceButton::MicMute,
            DeviceButton::VolumeUp,
            DeviceButton::VolumeDown,
            DeviceButton::PlayPause,
            DeviceButton::Play,
            DeviceButton::Pause,
            DeviceButton::NextTrack,
            DeviceButton::PreviousTrack,
        ];
        for button in expected {
            let code = super::super::key_code_for_button(button).unwrap();
            assert!(codes.contains(&code), "{button:?} (code {code}) missing");
        }
        assert!(!codes.contains(&999));
    }

    #[test]
    fn empty_bitmap_has_no_codes() {
        assert!(parse_key_bitmap("").is_empty());
        assert!(parse_key_bitmap("0 0").is_empty());
    }

    #[test]
    fn eligibility_auto_detects_audio_hid_avrcp_and_filter() {
        assert_eq!(
            eligibility_reason(
                "Plantronics Poly BT700",
                "usb-0/input3",
                Some("047f"),
                Some("02e6"),
                "",
                true,
                false
            ),
            Some("audio-HID".into())
        );
        assert_eq!(
            eligibility_reason("AirPods Pro (AVRCP)", "", None, None, "", false, false),
            Some("avrcp".into())
        );
        assert_eq!(
            eligibility_reason(
                "Bluetooth Headset",
                "bluetooth",
                None,
                None,
                "",
                false,
                true
            ),
            Some("bluetooth-HID".into())
        );
        assert_eq!(
            eligibility_reason("Keyboard", "usb", None, None, "", false, false),
            None
        );
        assert_eq!(
            eligibility_reason(
                "Some Keypad",
                "usb-0",
                Some("1234"),
                Some("5678"),
                "keypad, 1234:5678",
                false,
                false
            ),
            Some("filter".into())
        );
        assert_eq!(
            eligibility_reason("Some Keypad", "usb-0", None, None, "other", false, false),
            None
        );
    }
}
