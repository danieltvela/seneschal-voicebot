//! Linux audio-device connection probes.
//!
//! PTY/PulseAudio on Linux keeps the ALSA `pulse` plugin enumerated forever,
//! so CPAL's device list cannot tell whether a Bluetooth headset is actually
//! connected. This module combines standard Linux signals:
//! - PipeWire/PulseAudio cards and nodes (`pactl`) for USB/Bluetooth audio
//!   devices appearing or disappearing;
//! - BlueZ connected audio devices (`bluetoothctl`) as a fallback when
//!   PulseAudio/PipeWire is unavailable;
//! - the standard kernel `wireless_status` sysfs attribute for USB wireless
//!   audio dongles whose driver exports it;
//! - a Poly BT600/BT700 HID link probe only for dongles that do not export
//!   `wireless_status`, because their USB audio card persists while the
//!   headset is off.

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use super::PresenceSnapshot;
use super::poly::{self, ProbeResult};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PulseSnapshot {
    default_source: Option<String>,
    default_sink: Option<String>,
    sources: Vec<String>,
    sinks: Vec<String>,
    cards: Vec<String>,
}

impl PulseSnapshot {
    fn default_names(&self) -> Vec<String> {
        [&self.default_source, &self.default_sink]
            .into_iter()
            .flatten()
            .filter(|name| !name.trim().is_empty() && *name != "(null)")
            .cloned()
            .collect()
    }
}

pub(super) fn presence_snapshot(device_name: Option<&str>) -> PresenceSnapshot {
    let raw_label = device_name.map(str::trim).filter(|label| !label.is_empty());
    let default_alias = is_default_selector(raw_label);
    let pulse = load_pulse_snapshot();
    let hidraw = poly::find_hidraw();
    let mut connections = BTreeSet::new();
    let mut warning = None;
    let mut poly_definitive = false;

    let filter = raw_label.map(strip_index_suffix);
    let pulse_matches: Vec<String> = match (&pulse, filter) {
        (Some(snapshot), Some(filter)) if !default_alias => snapshot
            .cards
            .iter()
            .chain(snapshot.sources.iter())
            .chain(snapshot.sinks.iter())
            .filter(|candidate| matches_filter(filter, candidate))
            .cloned()
            .collect(),
        _ => Vec::new(),
    };

    let poly_applies = hidraw.as_ref().is_some_and(|hidraw| {
        default_alias
            || filter.is_some_and(|filter| {
                matches_filter(filter, &hidraw.name)
                    || is_poly_name(filter)
                    || pulse_matches
                        .iter()
                        .any(|candidate| is_poly_name(candidate))
            })
    });

    if let (Some(hidraw), true) = (&hidraw, poly_applies) {
        match poly::probe(hidraw) {
            ProbeResult::Connected => {
                poly_definitive = true;
                connections.insert(format!("poly:{}", hidraw.name));
            }
            ProbeResult::Disconnected => {
                poly_definitive = true;
            }
            ProbeResult::Unavailable(message) => {
                warning = Some(format!(
                    "{message}; concede acceso a /dev/hidraw* para detectar la conexión del headset (ver packaging/udev/99-seneschal-device-controls.rules)"
                ));
            }
        }
    }

    let poly_connected = poly_definitive
        && connections.iter().any(|key| {
            key.starts_with(&format!(
                "poly:{}",
                hidraw.as_ref().map(|h| h.name.as_str()).unwrap_or("")
            ))
        });

    if default_alias {
        if let Some(snapshot) = &pulse {
            let defaults = snapshot.default_names();
            let default_is_poly = defaults.iter().any(|name| is_poly_name(name));
            if !defaults.is_empty() && !(poly_definitive && default_is_poly && !poly_connected) {
                connections.insert("pulse:default".to_string());
            }
            for card in &snapshot.cards {
                if is_usb_or_bluetooth_card(card) {
                    if poly_definitive && is_poly_name(card) {
                        continue;
                    }
                    connections.insert(format!("pulse:{card}"));
                }
            }
        }
        for parent in usb_wireless_connected() {
            connections.insert(format!("usb-wireless:{parent}"));
        }
        // PipeWire normally creates a bluez_card/source/sink; BlueZ is only
        // consulted when PulseAudio is unavailable.
        if pulse.is_none() {
            for (mac, alias) in bluetooth_audio_devices() {
                connections.insert(format!("bluez:{mac}:{alias}"));
            }
        }
        if pulse.is_none() && connections.is_empty() && super::device_present(None) {
            connections.insert("cpal:default".to_string());
        }
    } else {
        let filter = filter.unwrap_or_default();
        let pulse_is_poly = pulse_matches
            .iter()
            .any(|candidate| is_poly_name(candidate));
        if !pulse_matches.is_empty()
            && !(poly_definitive && pulse_is_poly && pulse_matches.iter().all(|c| is_poly_name(c)))
        {
            connections.insert(format!("pulse:{}", pulse_matches[0]));
        }
        if pulse_matches.is_empty() && !poly_definitive {
            for (mac, alias) in bluetooth_audio_devices() {
                if matches_filter(filter, &alias) {
                    connections.insert(format!("bluez:{mac}:{alias}"));
                }
            }
        }
        for parent in usb_wireless_connected() {
            let product = usb_product_description(&parent).unwrap_or_default();
            if matches_filter(filter, &product) || matches_filter(filter, &parent) {
                connections.insert(format!("usb-wireless:{parent}"));
            }
        }
        // Devices outside PipeWire (or while it is not running) still get the
        // old CPAL presence probe. Never override a definitive Poly link-off
        // result: the USB card is always enumerated even with the headset off.
        if connections.is_empty()
            && !poly_definitive
            && (pulse.is_none() || pulse_matches.is_empty())
            && super::device_present(Some(filter))
        {
            connections.insert(format!("cpal:{filter}"));
        }
    }

    PresenceSnapshot {
        connections,
        warning,
    }
}

fn is_default_selector(name: Option<&str>) -> bool {
    match name {
        None => true,
        Some(name) if name.trim().is_empty() => true,
        Some(name) => {
            let lower = name.to_ascii_lowercase();
            lower == "default"
                || lower == "pulse"
                || lower == "pipewire"
                || lower.contains("pulseaudio")
        }
    }
}

fn strip_index_suffix(name: &str) -> &str {
    if let Some(position) = name.rfind('#')
        && name[position + 1..].parse::<usize>().is_ok()
    {
        return &name[..position];
    }
    name
}

fn normalize(text: &str) -> String {
    text.to_ascii_lowercase()
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '_'
            }
        })
        .collect()
}

fn matches_filter(filter: &str, candidate: &str) -> bool {
    let filter = normalize(filter);
    if filter.is_empty() {
        return false;
    }
    normalize(candidate).contains(&filter)
}

fn is_poly_name(name: &str) -> bool {
    let normalized = normalize(name);
    normalized.contains("poly_bt700")
        || normalized.contains("poly_bt600")
        || normalized.contains("plantronics_poly_bt")
        || normalized.contains("poly_plantronics")
}

fn is_usb_or_bluetooth_card(card: &str) -> bool {
    card.starts_with("alsa_card.usb-") || card.starts_with("bluez_card.")
}

fn load_pulse_snapshot() -> Option<PulseSnapshot> {
    let info = run_command("pactl", &["info"])?;
    let mut snapshot = PulseSnapshot::default();
    for line in info.lines() {
        if let Some(value) = line.strip_prefix("Default Source:") {
            snapshot.default_source = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("Default Sink:") {
            snapshot.default_sink = Some(value.trim().to_string());
        }
    }
    snapshot.sources = parse_list_short(&run_command("pactl", &["list", "short", "sources"])?);
    snapshot.sinks = parse_list_short(&run_command("pactl", &["list", "short", "sinks"])?);
    snapshot.cards = parse_list_short(&run_command("pactl", &["list", "short", "cards"])?);
    Some(snapshot)
}

fn parse_list_short(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|line| line.split('\t').nth(1))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

fn run_command(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

fn bluetooth_audio_devices() -> Vec<(String, String)> {
    let output = run_command("bluetoothctl", &["--timeout", "2", "devices", "Connected"])
        .unwrap_or_default();
    let mut devices = Vec::new();
    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 3 || parts[0] != "Device" {
            continue;
        }
        let mac = parts[1];
        let alias = parts[2..].join(" ");
        if !is_connected_audio_bt(mac) {
            continue;
        }
        devices.push((mac.to_string(), alias));
    }
    devices
}

fn is_connected_audio_bt(mac: &str) -> bool {
    let output = run_command("bluetoothctl", &["--timeout", "2", "info", mac]).unwrap_or_default();
    is_audio_bt_info(&output)
}

fn is_audio_bt_info(info: &str) -> bool {
    for line in info.lines() {
        let trimmed = line.trim();
        if trimmed.contains("UUID: Audio Sink")
            || trimmed.contains("UUID: Handsfree")
            || trimmed.contains("UUID: Headset")
            || trimmed.starts_with("Icon: audio")
        {
            return true;
        }
        if let Some(class) = trimmed.strip_prefix("Class:") {
            let hex = class.trim().trim_start_matches("0x");
            if let Ok(value) = u32::from_str_radix(hex, 16)
                && ((value >> 8) & 0x1f) == 0x04
            {
                return true;
            }
        }
    }
    false
}

/// USB wireless interfaces whose kernel driver reports `wireless_status`.
fn usb_wireless_connected() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices") else {
        return Vec::new();
    };
    let mut parents = BTreeSet::new();
    for entry in entries.flatten() {
        let status_path = entry.path().join("wireless_status");
        let Ok(status) = std::fs::read_to_string(&status_path) else {
            continue;
        };
        if status.trim() != "connected" {
            continue;
        }
        let interface_name = entry.file_name().to_string_lossy().to_string();
        let Some(parent) = interface_name.split_once(':').map(|(parent, _)| parent) else {
            continue;
        };
        if usb_parent_has_audio(parent) {
            parents.insert(parent.to_string());
        }
    }
    parents.into_iter().collect()
}

fn usb_parent_has_audio(parent: &str) -> bool {
    let prefix = format!("{parent}:");
    let Ok(entries) = std::fs::read_dir("/sys/bus/usb/devices") else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(&prefix) {
            return false;
        }
        std::fs::read_to_string(entry.path().join("bInterfaceClass"))
            .map(|value| value.trim() == "01")
            .unwrap_or(false)
    })
}

fn usb_product_description(parent: &str) -> Option<String> {
    let base = Path::new("/sys/bus/usb/devices").join(parent);
    let manufacturer = std::fs::read_to_string(base.join("manufacturer")).ok();
    let product = std::fs::read_to_string(base.join("product")).ok();
    match (manufacturer, product) {
        (Some(manufacturer), Some(product)) => {
            Some(format!("{} {}", manufacturer.trim(), product.trim()))
        }
        (None, Some(product)) => Some(product.trim().to_string()),
        (Some(manufacturer), None) => Some(manufacturer.trim().to_string()),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pactl_info_and_short_lists() {
        let info = "Server Name: PulseAudio (on PipeWire 1.4.2)\nDefault Sink: alsa_output.usb-Foo-00.analog-stereo\nDefault Source: alsa_input.usb-Foo-00.mono-fallback\n";
        let mut snapshot = PulseSnapshot::default();
        for line in info.lines() {
            if let Some(value) = line.strip_prefix("Default Source:") {
                snapshot.default_source = Some(value.trim().to_string());
            } else if let Some(value) = line.strip_prefix("Default Sink:") {
                snapshot.default_sink = Some(value.trim().to_string());
            }
        }
        assert_eq!(
            snapshot.default_names(),
            vec![
                "alsa_input.usb-Foo-00.mono-fallback".to_string(),
                "alsa_output.usb-Foo-00.analog-stereo".to_string()
            ]
        );
        let cards = parse_list_short(
            "62\talsa_card.usb-Plantronics_Poly_BT700-00\talsa\n63\tbluez_card.00_11_22\talsa\n",
        );
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[1], "bluez_card.00_11_22");
    }

    #[test]
    fn default_and_filter_selectors_are_classified() {
        assert!(is_default_selector(None));
        assert!(is_default_selector(Some("")));
        assert!(is_default_selector(Some("PulseAudio Sound Server")));
        assert!(is_default_selector(Some("default")));
        assert!(!is_default_selector(Some("Poly BT700")));
        assert!(matches_filter(
            "Poly BT700",
            "alsa_card.usb-Plantronics_Poly_BT700_AA2D-00"
        ));
        assert_eq!(strip_index_suffix("Poly BT700#1"), "Poly BT700");
        assert_eq!(strip_index_suffix("Poly BT700"), "Poly BT700");
        assert!(is_poly_name("alsa_card.usb-Plantronics_Poly_BT700_AA2D-00"));
        assert!(!is_poly_name("bluez_card.00_11_22"));
        assert!(is_usb_or_bluetooth_card("bluez_card.00_11_22"));
        assert!(!is_usb_or_bluetooth_card("alsa_card.pci-0000_00_1f.3"));
    }

    #[test]
    fn identifies_bluetooth_audio_devices() {
        assert!(is_audio_bt_info(
            "Device 00:11:22:33:44:55\n\tUUID: Audio Sink                (0000110b-0000-1000-8000-00805f9b34fb)\n"
        ));
        assert!(is_audio_bt_info(
            "Device 00:11:22:33:44:55\n\tClass: 0x240404\n"
        ));
        assert!(!is_audio_bt_info(
            "Device 00:11:22:33:44:55\n\tUUID: Human Interface Device\n\tClass: 0x000540\n"
        ));
    }
}
