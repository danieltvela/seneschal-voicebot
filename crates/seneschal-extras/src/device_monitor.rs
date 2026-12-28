use cpal::traits::{DeviceTrait, HostTrait};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;
use tracing::{info, warn};

use seneschal_common::events::ProactiveEvent;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod poly;

/// Secret-free connection snapshot used by the monitor state machine.
///
/// Each key is a stable connection identity (for example a PipeWire card, a
/// BlueZ MAC, or a USB wireless interface). Comparing sets detects a new
/// connection even when another default audio device is already present.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PresenceSnapshot {
    pub connections: BTreeSet<String>,
    pub warning: Option<String>,
}

/// Turns successive presence snapshots into "a device connected" signals.
///
/// - The first snapshot is the baseline: if capture is already active, the
///   startup greeting already covered it and no event is emitted.
/// - Later snapshots emit only when a *new* connection identity appears.
/// - While capture is idle and any target connection exists, every tick emits
///   retry signals so the main loop can rebuild a dead/absent stream.
#[derive(Debug, Default)]
struct PresenceTracker {
    previous: Option<BTreeSet<String>>,
}

impl PresenceTracker {
    fn observe(&mut self, current: &BTreeSet<String>, capture_active: bool) -> bool {
        let first = self.previous.is_none();
        let previous = self.previous.take().unwrap_or_default();
        let new_connection = current.difference(&previous).next().is_some();
        let has_device = !current.is_empty();
        self.previous = Some(current.clone());

        if first {
            return has_device && !capture_active;
        }
        new_connection || (has_device && !capture_active)
    }
}

fn presence_snapshot(device_name: Option<&str>) -> PresenceSnapshot {
    #[cfg(target_os = "linux")]
    {
        linux::presence_snapshot(device_name)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let connections = if device_present(device_name) {
            let mut set = BTreeSet::new();
            set.insert(format!(
                "cpal:{}",
                device_name.unwrap_or("default input device")
            ));
            set
        } else {
            BTreeSet::new()
        };
        PresenceSnapshot {
            connections,
            warning: None,
        }
    }
}

/// Spawn a background task that watches for the configured audio device and
/// starts the audio pipeline when it becomes usable.
///
/// The monitor is **presence-based**: it checks whether the configured device is
/// available (never opens the audio streams). Opening the device here collides
/// with the app's own capture/output streams (the device is busy → probe fails →
/// availability "flaps"), which used to re-trigger the startup greeting over and
/// over.
///
/// On Linux the probe combines PipeWire/PulseAudio cards, BlueZ connected
/// audio devices, the kernel `wireless_status` attribute and (for Poly
/// BT600/BT700 dongles) a wire-link HID probe. On macOS/other platforms it
/// keeps the CPAL enumeration check.
///
/// A `ProactiveEvent::DeviceConnected` is sent when a new audio device
/// connection appears, or while a present device has no active capture so the
/// main loop can retry. The main loop rebuilds capture/output and sends the
/// startup greeting on each real connection.
pub fn spawn(
    device_name: Option<String>,
    capture_active: Arc<AtomicBool>,
    proactive_tx: mpsc::Sender<ProactiveEvent>,
    poll_interval_secs: u64,
    shutdown: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        monitor_loop(
            device_name.as_deref(),
            &capture_active,
            &proactive_tx,
            poll_interval_secs,
            &shutdown,
        )
        .await;
    })
}

async fn monitor_loop(
    device_name: Option<&str>,
    capture_active: &AtomicBool,
    proactive_tx: &mpsc::Sender<ProactiveEvent>,
    poll_interval_secs: u64,
    shutdown: &AtomicBool,
) {
    let label = device_name
        .map(|n| n.to_string())
        .unwrap_or_else(|| "default input device".to_string());
    info!(
        target: "audio",
        "Device monitor started for '{}' (poll every {}s)",
        label,
        poll_interval_secs,
    );

    let poll_interval = poll_interval_secs.max(1);
    let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(poll_interval));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tracker = PresenceTracker::default();
    let mut last_warning: Option<String> = None;

    loop {
        interval.tick().await;

        if shutdown.load(Ordering::SeqCst) {
            info!(target: "audio", "Device monitor shutting down");
            break;
        }

        let probe_name = device_name.map(str::to_string);
        let snapshot =
            tokio::task::spawn_blocking(move || presence_snapshot(probe_name.as_deref()))
                .await
                .unwrap_or_else(|error| {
                    warn!(target: "audio", "Device monitor probe task failed: {error}");
                    PresenceSnapshot::default()
                });

        if let Some(warning) = snapshot.warning {
            if last_warning.as_deref() != Some(warning.as_str()) {
                warn!(target: "audio", "Device monitor: {warning}");
                last_warning = Some(warning);
            }
        } else {
            last_warning = None;
        }

        let active = capture_active.load(Ordering::SeqCst);
        if tracker.observe(&snapshot.connections, active) {
            info!(
                target: "audio",
                "Device '{}' connected or capture idle ({} connection(s)) — signalling DeviceConnected",
                label,
                snapshot.connections.len(),
            );

            if proactive_tx
                .send(ProactiveEvent::DeviceConnected)
                .await
                .is_err()
            {
                warn!(target: "audio", "Device monitor proactive channel closed, exiting");
                break;
            }
        }
    }
}

/// Strip an optional `#N` index suffix from a device name string.
///
/// `"AirPods Pro#0"` → `("AirPods Pro", Some(0))`
/// `"AirPods Pro"`   → `("AirPods Pro", None)`
fn parse_device_name(name: &str) -> (&str, Option<usize>) {
    if let Some(pos) = name.rfind('#')
        && let Ok(idx) = name[pos + 1..].parse::<usize>()
    {
        return (&name[..pos], Some(idx));
    }
    (name, None)
}

/// Returns `true` if the configured device is currently enumerated, checking
/// both input and output sides so a headset reconnect is detected regardless of
/// which side becomes available first.
///
/// This never opens the device: opening it while the app holds a capture/output
/// stream fails with "busy" and makes the availability flap (re-triggering the
/// startup greeting). Presence is what matters here; openability is the main
/// loop's job.
///
/// Used on macOS and as the fallback when Linux audio services are unavailable.
fn device_present(device_name: Option<&str>) -> bool {
    let host = cpal::default_host();

    let Some(device_name) = device_name else {
        // No specific device — report available when any input device exists.
        return match host.input_devices() {
            Ok(mut devices) => devices.find(|d| d.default_input_config().is_ok()).is_some(),
            Err(e) => {
                warn!(target: "audio", "Failed to enumerate input devices: {}", e);
                false
            }
        };
    };

    let (name_filter, _index) = parse_device_name(device_name);
    let name_lower = name_filter.to_lowercase();

    let matched = |dev: cpal::Device| {
        dev.description()
            .map(|desc| desc.name().to_lowercase().contains(&name_lower))
            .unwrap_or(false)
    };

    let in_inputs = match host.input_devices() {
        Ok(devices) => {
            let mut devices = devices;
            devices.any(matched)
        }
        Err(e) => {
            warn!(target: "audio", "Failed to enumerate input devices: {}", e);
            false
        }
    };
    if in_inputs {
        return true;
    }

    match host.output_devices() {
        Ok(devices) => {
            let mut devices = devices;
            devices.any(matched)
        }
        Err(e) => {
            warn!(target: "audio", "Failed to enumerate output devices: {}", e);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn first_snapshot_is_baseline_when_capture_is_active() {
        let mut tracker = PresenceTracker::default();
        assert!(!tracker.observe(&keys(&["poly:BT700"]), true));
        assert!(!tracker.observe(&keys(&["poly:BT700"]), true));
    }

    #[test]
    fn first_snapshot_signals_when_capture_is_idle() {
        let mut tracker = PresenceTracker::default();
        assert!(tracker.observe(&keys(&["poly:BT700"]), false));
        // Retries while capture is still idle.
        assert!(tracker.observe(&keys(&["poly:BT700"]), false));
        assert!(!tracker.observe(&keys(&["poly:BT700"]), true));
    }

    #[test]
    fn new_connection_after_absence_or_alongside_other_devices_signals_once() {
        let mut tracker = PresenceTracker::default();
        assert!(!tracker.observe(&keys(&["pulse:default"]), true));
        assert!(tracker.observe(&keys(&["pulse:default", "pulse:bluez_card.AA"]), true));
        assert!(!tracker.observe(&keys(&["pulse:default", "pulse:bluez_card.AA"]), true));
        // Disconnect keeps the built-in default device; reconnect adds the
        // same identity again and therefore signals again.
        assert!(!tracker.observe(&keys(&["pulse:default"]), true));
        assert!(tracker.observe(&keys(&["pulse:default", "pulse:bluez_card.AA"]), true));
    }

    #[test]
    fn absent_to_present_signals_even_without_baseline_device() {
        let mut tracker = PresenceTracker::default();
        assert!(!tracker.observe(&keys(&[]), true));
        assert!(tracker.observe(&keys(&["poly:BT700"]), true));
        assert!(!tracker.observe(&keys(&[]), true));
        assert!(tracker.observe(&keys(&["poly:BT700"]), true));
    }
}
