//! Standard audio-device control buttons (Linux evdev / HID / AVRCP).
//!
//! The kernel HID stack translates standard and vendor-mapped headset buttons
//! to Linux key codes (`KEY_MICMUTE`, `KEY_PLAYPAUSE`, `KEY_NEXTSONG`, ...).
//! BlueZ's AVRCP plugin exposes Bluetooth media controls through a virtual
//! `evdev` device as well, so a single user-space observer covers USB dongles
//! (like the Poly BT700) and native Bluetooth headsets without model-specific
//! code.
//!
//! Only standard buttons are read, only on audio-related HID/AVRCP devices
//! (unless an explicit filter is configured), and the monitor is read-only: it
//! never grabs exclusive input or forwards raw keystrokes. Actions are a
//! closed, bounded enum owned by `seneschal-common`.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use seneschal_common::device_controls::{DeviceButton, DeviceControlBindings};

#[cfg(target_os = "linux")]
mod linux;

/// Minimum time between two accepted presses of the same button on one device.
///
/// The Poly BT700 dongle emits a second `KEY_MICMUTE` press ~810 ms after the
/// physical press (observed repeatedly in the field; the first event toggles
/// the state and the duplicate immediately toggles it back). A 1 s window
/// absorbs that firmware duplicate while leaving intentional presses beyond
/// one second unaffected.
pub const BUTTON_DEBOUNCE: Duration = Duration::from_millis(1000);
/// How often `/dev/input` is rescanned for added/removed devices.
pub const HOTPLUG_SCAN_INTERVAL: Duration = Duration::from_secs(1);

/// Physical control switches reported through `EV_SW` (analog jack detection).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DeviceSwitch {
    HeadphoneInsert,
    MicrophoneInsert,
    LineOutInsert,
    JackPhysicalInsert,
}

impl DeviceSwitch {
    pub fn as_key(self) -> &'static str {
        match self {
            DeviceSwitch::HeadphoneInsert => "headphone_insert",
            DeviceSwitch::MicrophoneInsert => "microphone_insert",
            DeviceSwitch::LineOutInsert => "lineout_insert",
            DeviceSwitch::JackPhysicalInsert => "jack_physical_insert",
        }
    }
}

/// One evdev input device that advertises at least one supported audio button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceControlDevice {
    /// Stable `/dev/input/eventN` path (diagnostics only; never shown in help).
    pub path: String,
    pub name: String,
    pub phys: String,
    pub vendor_id: Option<String>,
    pub product_id: Option<String>,
    pub buttons: Vec<DeviceButton>,
    /// `Some(reason)` when auto-detection/filter marks it as eligible.
    pub eligibility: Option<String>,
}

impl DeviceControlDevice {
    /// Secret-free summary used by the capability snapshot.
    pub fn summary(&self) -> String {
        let buttons = self
            .buttons
            .iter()
            .map(|button| button.as_key())
            .collect::<Vec<_>>()
            .join(", ");
        format!("{} ({buttons})", self.name)
    }
}

/// Events emitted by the device-control monitor to the main loop.
#[derive(Debug, Clone)]
pub enum DeviceControlEvent {
    /// A mapped button was pressed (releases and autorepeats are ignored).
    Button {
        device: DeviceControlDevice,
        button: DeviceButton,
        raw_code: u16,
    },
    /// A switch (analog jack insert) changed state.
    Switch {
        device: DeviceControlDevice,
        switch: DeviceSwitch,
        active: bool,
    },
    /// An eligible device is now being monitored.
    DeviceAdded { device: DeviceControlDevice },
    /// A monitored device disappeared or stopped being accessible.
    DeviceRemoved { device: DeviceControlDevice },
    /// First scan finished; the consumer can refresh its runtime snapshot.
    MonitorReady,
    /// A monitor-level warning worth surfacing without stopping the app.
    MonitorError { message: String },
}

/// Shared runtime status of the monitor, updated by the Linux backend.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceControlsStatus {
    pub enabled: bool,
    pub platform_supported: bool,
    pub monitor_active: bool,
    /// Secret-free summaries of currently monitored devices.
    pub devices: Vec<String>,
    /// Last permission/monitor error, rendered by help/doctor.
    pub last_error: Option<String>,
}

/// Secret-free projection consumed by `seneschal_help` and `seneschal_doctor`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeviceControlsSnapshot {
    pub enabled: bool,
    pub monitor_active: bool,
    pub devices: Vec<String>,
    pub bindings: Vec<String>,
    pub error: Option<String>,
}

impl DeviceControlsSnapshot {
    pub fn from_status(
        enabled: bool,
        bindings: &DeviceControlBindings,
        status: &DeviceControlsStatus,
    ) -> Self {
        let bindings = bindings
            .entries()
            .into_iter()
            .map(|(button, action)| format!("{}={}", button.as_key(), action.as_config_string()))
            .collect();
        Self {
            enabled,
            monitor_active: status.monitor_active,
            devices: status.devices.clone(),
            bindings,
            error: status.last_error.clone(),
        }
    }
}

/// Classification result for one raw evdev `(type, code, value)` tuple.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClassifiedInput {
    Button(DeviceButton),
    Switch(DeviceSwitch, bool),
}

const EV_KEY: u16 = 0x01;
const EV_SW: u16 = 0x05;

const KEY_MUTE: u16 = 113;
const KEY_VOLUMEDOWN: u16 = 114;
const KEY_VOLUMEUP: u16 = 115;
const KEY_PAUSE: u16 = 119;
const KEY_STOP: u16 = 128;
const KEY_NEXTSONG: u16 = 163;
const KEY_PLAYPAUSE: u16 = 164;
const KEY_PREVIOUSSONG: u16 = 165;
const KEY_STOPCD: u16 = 166;
const KEY_REWIND: u16 = 168;
const KEY_PLAY: u16 = 207;
const KEY_FASTFORWARD: u16 = 208;
const KEY_MICMUTE: u16 = 248;

const SW_HEADPHONE_INSERT: u16 = 0x02;
const SW_MICROPHONE_INSERT: u16 = 0x04;
const SW_LINEOUT_INSERT: u16 = 0x06;
const SW_JACK_PHYSICAL_INSERT: u16 = 0x07;

/// Map a Linux evdev key code to a semantic [`DeviceButton`].
pub fn button_for_key_code(code: u16) -> Option<DeviceButton> {
    match code {
        KEY_MICMUTE => Some(DeviceButton::MicMute),
        KEY_MUTE => Some(DeviceButton::Mute),
        KEY_VOLUMEUP => Some(DeviceButton::VolumeUp),
        KEY_VOLUMEDOWN => Some(DeviceButton::VolumeDown),
        KEY_PLAYPAUSE => Some(DeviceButton::PlayPause),
        KEY_PLAY => Some(DeviceButton::Play),
        KEY_PAUSE => Some(DeviceButton::Pause),
        KEY_STOP | KEY_STOPCD => Some(DeviceButton::Stop),
        KEY_NEXTSONG => Some(DeviceButton::NextTrack),
        KEY_PREVIOUSSONG => Some(DeviceButton::PreviousTrack),
        KEY_FASTFORWARD => Some(DeviceButton::FastForward),
        KEY_REWIND => Some(DeviceButton::Rewind),
        _ => None,
    }
}

/// Primary Linux key code for a semantic button (used to inspect device
/// capability bitmaps). `Stop` also accepts `KEY_STOPCD` on input.
pub(crate) fn key_code_for_button(button: DeviceButton) -> Option<u16> {
    Some(match button {
        DeviceButton::MicMute => KEY_MICMUTE,
        DeviceButton::Mute => KEY_MUTE,
        DeviceButton::VolumeUp => KEY_VOLUMEUP,
        DeviceButton::VolumeDown => KEY_VOLUMEDOWN,
        DeviceButton::PlayPause => KEY_PLAYPAUSE,
        DeviceButton::Play => KEY_PLAY,
        DeviceButton::Pause => KEY_PAUSE,
        DeviceButton::Stop => KEY_STOP,
        DeviceButton::NextTrack => KEY_NEXTSONG,
        DeviceButton::PreviousTrack => KEY_PREVIOUSSONG,
        DeviceButton::FastForward => KEY_FASTFORWARD,
        DeviceButton::Rewind => KEY_REWIND,
    })
}

/// Classify one raw evdev event. Only button presses (value == 1) and switch
/// changes (0/1) are forwarded; key releases and autorepeat are ignored.
pub fn classify_evdev(kind: u16, code: u16, value: i32) -> Option<ClassifiedInput> {
    if kind == EV_KEY && value == 1 {
        return button_for_key_code(code).map(ClassifiedInput::Button);
    }
    if kind == EV_SW {
        let switch = match code {
            SW_HEADPHONE_INSERT => Some(DeviceSwitch::HeadphoneInsert),
            SW_MICROPHONE_INSERT => Some(DeviceSwitch::MicrophoneInsert),
            SW_LINEOUT_INSERT => Some(DeviceSwitch::LineOutInsert),
            SW_JACK_PHYSICAL_INSERT => Some(DeviceSwitch::JackPhysicalInsert),
            _ => None,
        }?;
        return Some(ClassifiedInput::Switch(switch, value != 0));
    }
    None
}

/// Per-device press debouncer (suppresses duplicate press bursts).
#[derive(Debug)]
pub(crate) struct ButtonDebouncer {
    last_press: std::collections::HashMap<DeviceButton, Instant>,
    window: Duration,
}

impl ButtonDebouncer {
    pub(crate) fn new(window: Duration) -> Self {
        Self {
            last_press: std::collections::HashMap::new(),
            window,
        }
    }

    pub(crate) fn accepts(&mut self, button: DeviceButton, now: Instant) -> bool {
        if self
            .last_press
            .get(&button)
            .is_some_and(|last| now.saturating_duration_since(*last) < self.window)
        {
            return false;
        }
        self.last_press.insert(button, now);
        true
    }
}

/// Spawn the Linux evdev monitor. On non-Linux platforms this marks the
/// capability unsupported and returns an idle task.
pub fn spawn(
    device_filter: String,
    sender: mpsc::Sender<DeviceControlEvent>,
    status: Arc<Mutex<DeviceControlsStatus>>,
    shutdown: Arc<AtomicBool>,
) -> tokio::task::JoinHandle<()> {
    {
        let mut status = status.lock().unwrap_or_else(|p| p.into_inner());
        status.enabled = true;
        status.platform_supported = cfg!(target_os = "linux");
    }
    #[cfg(target_os = "linux")]
    {
        linux::spawn(device_filter, sender, status, shutdown)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let message = "Los controles de dispositivo requieren Linux (evdev/HID/AVRCP).".to_string();
        {
            let mut status = status.lock().unwrap_or_else(|p| p.into_inner());
            status.monitor_active = false;
            status.last_error = Some(message.clone());
        }
        tracing::warn!(
            target: "device_controls",
            "Device controls are only available on Linux; monitor not started"
        );
        let _ = sender.try_send(DeviceControlEvent::MonitorError { message });
        drop(shutdown);
        tokio::spawn(async move {})
    }
}

/// Enumerate input devices that advertise standard audio-control buttons.
///
/// `device_filter` is the raw comma-separated filter (empty = auto-detect
/// audio HID/AVRCP devices). Never opens event devices; safe without input
/// permissions.
pub fn enumerate_devices(device_filter: &str) -> Vec<DeviceControlDevice> {
    #[cfg(target_os = "linux")]
    {
        linux::enumerate_devices(device_filter)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = device_filter;
        Vec::new()
    }
}

/// Print the CLI diagnostic (`--list-device-controls`).
pub fn print_controls(device_filter: &str) -> anyhow::Result<()> {
    if !cfg!(target_os = "linux") {
        println!(
            "Los controles de dispositivo requieren Linux (evdev/HID/AVRCP); \
             no hay backend en esta plataforma."
        );
        return Ok(());
    }
    let devices = enumerate_devices(device_filter);
    println!("Dispositivos de entrada con botones de control estándar:");
    if devices.is_empty() {
        println!("  (ninguno detectado)");
    }
    for device in &devices {
        let buttons = device
            .buttons
            .iter()
            .map(|button| button.as_key())
            .collect::<Vec<_>>()
            .join(", ");
        let ids = match (&device.vendor_id, &device.product_id) {
            (Some(vendor), Some(product)) => format!(" {vendor}:{product}"),
            _ => String::new(),
        };
        let eligibility = device
            .eligibility
            .as_deref()
            .map(|reason| format!("[elegible: {reason}]"))
            .unwrap_or_else(|| "[no elegible]".to_string());
        println!(
            "  {} {} — {}{} ({}) botones: {}",
            eligibility, device.path, device.name, ids, device.phys, buttons
        );
    }
    println!(
        "Filtro DEVICE_CONTROLS_DEVICE_FILTER: {}",
        if device_filter.trim().is_empty() {
            "(vacío: detección automática de HID/AVRCP de audio)"
        } else {
            device_filter
        }
    );
    println!(
        "Para leer los eventos, el usuario necesita acceso a /dev/input/event*: \
         regla udev con TAG+=\"uaccess\" o pertenecer al grupo input."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_standard_linux_key_codes() {
        assert_eq!(button_for_key_code(248), Some(DeviceButton::MicMute));
        assert_eq!(button_for_key_code(113), Some(DeviceButton::Mute));
        assert_eq!(button_for_key_code(164), Some(DeviceButton::PlayPause));
        assert_eq!(button_for_key_code(163), Some(DeviceButton::NextTrack));
        assert_eq!(button_for_key_code(165), Some(DeviceButton::PreviousTrack));
        assert_eq!(button_for_key_code(208), Some(DeviceButton::FastForward));
        assert_eq!(button_for_key_code(168), Some(DeviceButton::Rewind));
        assert_eq!(button_for_key_code(166), Some(DeviceButton::Stop));
        assert_eq!(button_for_key_code(999), None);
    }

    #[test]
    fn classifies_presses_switches_and_ignores_releases_repeats() {
        assert_eq!(
            classify_evdev(EV_KEY, 164, 1),
            Some(ClassifiedInput::Button(DeviceButton::PlayPause))
        );
        assert_eq!(classify_evdev(EV_KEY, 164, 0), None);
        assert_eq!(classify_evdev(EV_KEY, 164, 2), None);
        assert_eq!(
            classify_evdev(EV_SW, 0x02, 1),
            Some(ClassifiedInput::Switch(DeviceSwitch::HeadphoneInsert, true))
        );
        assert_eq!(
            classify_evdev(EV_SW, 0x02, 0),
            Some(ClassifiedInput::Switch(
                DeviceSwitch::HeadphoneInsert,
                false
            ))
        );
        assert_eq!(classify_evdev(EV_SW, 0x99, 1), None);
    }

    #[test]
    fn debouncer_suppresses_rapid_duplicates_per_button() {
        let base = Instant::now();
        let mut debouncer = ButtonDebouncer::new(BUTTON_DEBOUNCE);
        assert!(debouncer.accepts(DeviceButton::MicMute, base));
        assert!(!debouncer.accepts(DeviceButton::MicMute, base + Duration::from_millis(50)));
        assert!(debouncer.accepts(DeviceButton::NextTrack, base + Duration::from_millis(50)));
        assert!(debouncer.accepts(
            DeviceButton::MicMute,
            base + BUTTON_DEBOUNCE + Duration::from_millis(1)
        ));
    }

    #[test]
    fn debouncer_absorbs_poly_bt700_duplicate_mic_mute_press() {
        let base = Instant::now();
        let mut debouncer = ButtonDebouncer::new(BUTTON_DEBOUNCE);
        assert!(debouncer.accepts(DeviceButton::MicMute, base));
        // Firmware duplicate arrives ~810 ms after the physical press.
        assert!(!debouncer.accepts(DeviceButton::MicMute, base + Duration::from_millis(810)));
        assert!(debouncer.accepts(DeviceButton::MicMute, base + Duration::from_millis(1001)));
    }

    #[test]
    fn snapshot_contains_only_safe_binding_and_device_summaries() {
        let device = DeviceControlDevice {
            path: "/dev/input/event1".into(),
            name: "Plantronics Poly BT700".into(),
            phys: "usb-0000:11:00.0-7.1/input3".into(),
            vendor_id: Some("047f".into()),
            product_id: Some("02e6".into()),
            buttons: vec![DeviceButton::MicMute, DeviceButton::PlayPause],
            eligibility: Some("audio-HID".into()),
        };
        let status = DeviceControlsStatus {
            enabled: true,
            platform_supported: true,
            monitor_active: true,
            devices: vec![device.summary()],
            last_error: None,
        };
        let mut bindings = DeviceControlBindings::default();
        bindings.set(
            DeviceButton::MicMute,
            seneschal_common::device_controls::DeviceControlAction::ToggleInputMute,
        );
        let snapshot = DeviceControlsSnapshot::from_status(true, &bindings, &status);
        assert_eq!(
            snapshot.devices,
            vec!["Plantronics Poly BT700 (mic_mute, play_pause)".to_string()]
        );
        assert_eq!(
            snapshot.bindings,
            vec!["mic_mute=toggle_input_mute".to_string()]
        );
        assert!(snapshot.error.is_none());
        assert!(!format!("{snapshot:?}").contains("/dev/input"));
    }
}
