//! Semantic, device-agnostic audio control bindings.
//!
//! Linux exposes standard headset buttons (mute, play/pause, next/previous,
//! volume, ...) through the kernel HID/AVRCP stack as `evdev` key events. The
//! user-space layer normalizes those codes to [`DeviceButton`] and maps them
//! to a closed set of Seneschal actions through [`DeviceControlBindings`].
//!
//! No vendor-specific report parsing belongs here: the kernel translates
//! proprietary HID usages to standard Linux key codes, and this module only
//! knows the standard capabilities and a safe, bounded action enum.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

/// Standard audio-control buttons recognized by Seneschal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DeviceButton {
    MicMute,
    Mute,
    VolumeUp,
    VolumeDown,
    PlayPause,
    Play,
    Pause,
    Stop,
    NextTrack,
    PreviousTrack,
    FastForward,
    Rewind,
}

impl DeviceButton {
    /// Stable configuration key and capability-snapshot label.
    pub const ALL: [DeviceButton; 12] = [
        DeviceButton::MicMute,
        DeviceButton::Mute,
        DeviceButton::VolumeUp,
        DeviceButton::VolumeDown,
        DeviceButton::PlayPause,
        DeviceButton::Play,
        DeviceButton::Pause,
        DeviceButton::Stop,
        DeviceButton::NextTrack,
        DeviceButton::PreviousTrack,
        DeviceButton::FastForward,
        DeviceButton::Rewind,
    ];

    pub fn as_key(self) -> &'static str {
        match self {
            DeviceButton::MicMute => "mic_mute",
            DeviceButton::Mute => "mute",
            DeviceButton::VolumeUp => "volume_up",
            DeviceButton::VolumeDown => "volume_down",
            DeviceButton::PlayPause => "play_pause",
            DeviceButton::Play => "play",
            DeviceButton::Pause => "pause",
            DeviceButton::Stop => "stop",
            DeviceButton::NextTrack => "next",
            DeviceButton::PreviousTrack => "previous",
            DeviceButton::FastForward => "fast_forward",
            DeviceButton::Rewind => "rewind",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        let key = key.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|button| button.as_key() == key)
    }

    /// Human-readable button label used in notifications and diagnostics.
    pub fn label(self, language: &str) -> &'static str {
        let spanish = language.to_ascii_lowercase().starts_with("es");
        match (self, spanish) {
            (DeviceButton::MicMute, true) => "micrófono",
            (DeviceButton::MicMute, false) => "microphone",
            (DeviceButton::Mute, true) => "silenciar",
            (DeviceButton::Mute, false) => "mute",
            (DeviceButton::VolumeUp, true) => "volumen +",
            (DeviceButton::VolumeUp, false) => "volume up",
            (DeviceButton::VolumeDown, true) => "volumen -",
            (DeviceButton::VolumeDown, false) => "volume down",
            (DeviceButton::PlayPause, true) => "reproducir/pausar",
            (DeviceButton::PlayPause, false) => "play/pause",
            (DeviceButton::Play, true) => "reproducir",
            (DeviceButton::Play, false) => "play",
            (DeviceButton::Pause, true) => "pausar",
            (DeviceButton::Pause, false) => "pause",
            (DeviceButton::Stop, true) => "detener",
            (DeviceButton::Stop, false) => "stop",
            (DeviceButton::NextTrack, true) => "siguiente",
            (DeviceButton::NextTrack, false) => "next",
            (DeviceButton::PreviousTrack, true) => "anterior",
            (DeviceButton::PreviousTrack, false) => "previous",
            (DeviceButton::FastForward, true) => "avance rápido",
            (DeviceButton::FastForward, false) => "fast forward",
            (DeviceButton::Rewind, true) => "retroceso",
            (DeviceButton::Rewind, false) => "rewind",
        }
    }
}

/// Maximum custom `notify_agent` message length (chars).
pub const MAX_NOTIFY_MESSAGE_CHARS: usize = 200;

/// Closed set of actions a physical device button can trigger.
///
/// Deliberately no shell, filesystem or arbitrary tool invocation: bindings
/// only map buttons to bounded Seneschal behaviors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceControlAction {
    /// Disable the binding (also the default when a button is absent).
    None,
    /// Gate the microphone pipeline input (VAD/STT/EOT/capture).
    ToggleInputMute,
    /// Toggle Seneschal's TTS output mute, as the TUI/Control mute control does.
    ToggleTtsMute,
    /// Cancel the in-flight turn and pending announcements.
    Interrupt,
    /// Set conversation mode to Active.
    SetModeActive,
    /// Set conversation mode to AmbientLocked (explicit quiet mode).
    SetModeAmbient,
    /// Toggle between Active and Ambient (automatic ambient mode).
    ToggleMode,
    /// Send a bounded system notification so the LLM can react/speak.
    NotifyAgent { message: Option<String> },
}

impl DeviceControlAction {
    /// Parse the config/env representation of an action.
    ///
    /// `notify_agent` uses a built-in localized message; `notify_agent: text`
    /// carries a bounded custom detail (max [`MAX_NOTIFY_MESSAGE_CHARS`]).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        match raw {
            "none" => Ok(Self::None),
            "toggle_input_mute" => Ok(Self::ToggleInputMute),
            "toggle_tts_mute" => Ok(Self::ToggleTtsMute),
            "interrupt" => Ok(Self::Interrupt),
            "set_mode_active" => Ok(Self::SetModeActive),
            "set_mode_ambient" => Ok(Self::SetModeAmbient),
            "toggle_mode" => Ok(Self::ToggleMode),
            "notify_agent" => Ok(Self::NotifyAgent { message: None }),
            _ => {
                if let Some(rest) = raw.strip_prefix("notify_agent:") {
                    let message = rest.trim();
                    validate_notify_message(message)?;
                    return Ok(Self::NotifyAgent {
                        message: Some(message.to_string()),
                    });
                }
                Err(format!(
                    "Invalid device control action '{raw}'. Valid values: none, \
                     toggle_input_mute, toggle_tts_mute, interrupt, set_mode_active, \
                     set_mode_ambient, toggle_mode, notify_agent[: message]"
                ))
            }
        }
    }

    /// Configuration representation (round-trips through [`Self::parse`]).
    pub fn as_config_string(&self) -> String {
        match self {
            Self::None => "none".to_string(),
            Self::ToggleInputMute => "toggle_input_mute".to_string(),
            Self::ToggleTtsMute => "toggle_tts_mute".to_string(),
            Self::Interrupt => "interrupt".to_string(),
            Self::SetModeActive => "set_mode_active".to_string(),
            Self::SetModeAmbient => "set_mode_ambient".to_string(),
            Self::ToggleMode => "toggle_mode".to_string(),
            Self::NotifyAgent { message: None } => "notify_agent".to_string(),
            Self::NotifyAgent {
                message: Some(message),
            } => format!("notify_agent: {}", message.trim()),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if let Self::NotifyAgent {
            message: Some(message),
        } = self
        {
            validate_notify_message(message)?;
        }
        Ok(())
    }
}

fn validate_notify_message(message: &str) -> Result<(), String> {
    if message.trim().is_empty() {
        return Err("notify_agent message cannot be empty".to_string());
    }
    if message.chars().any(char::is_control) {
        return Err("notify_agent message must not contain control characters".to_string());
    }
    if message.chars().count() > MAX_NOTIFY_MESSAGE_CHARS {
        return Err(format!(
            "notify_agent message must be at most {MAX_NOTIFY_MESSAGE_CHARS} characters"
        ));
    }
    Ok(())
}

impl fmt::Display for DeviceControlAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_config_string())
    }
}

impl Serialize for DeviceControlAction {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.as_config_string())
    }
}

impl<'de> Deserialize<'de> for DeviceControlAction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

/// Per-button bindings. Unknown TOML keys are rejected so a typo cannot be
/// silently ignored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DeviceControlBindings {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic_mute: Option<DeviceControlAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mute: Option<DeviceControlAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_up: Option<DeviceControlAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume_down: Option<DeviceControlAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_pause: Option<DeviceControlAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play: Option<DeviceControlAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause: Option<DeviceControlAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<DeviceControlAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<DeviceControlAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous: Option<DeviceControlAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fast_forward: Option<DeviceControlAction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewind: Option<DeviceControlAction>,
}

impl DeviceControlBindings {
    /// Parse `DEVICE_CONTROLS_BINDINGS` (`key=action; key2=action2`).
    ///
    /// Semicolons separate entries so a `notify_agent: text` payload may
    /// contain commas and colons. An empty variable clears every binding.
    pub fn parse_env(raw: &str) -> Result<Self, String> {
        let mut bindings = Self::default();
        let mut seen = std::collections::HashSet::new();
        for entry in raw.split(';') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let (key, action) = entry.split_once('=').ok_or_else(|| {
                format!("Invalid DEVICE_CONTROLS_BINDINGS entry '{entry}' (expected key=action)")
            })?;
            let button = DeviceButton::from_key(key)
                .ok_or_else(|| format!("Unknown device control button '{}'", key.trim()))?;
            if !seen.insert(button) {
                return Err(format!(
                    "Duplicate DEVICE_CONTROLS_BINDINGS entry for '{}'",
                    button.as_key()
                ));
            }
            let action = DeviceControlAction::parse(action)?;
            bindings.set(button, action);
        }
        Ok(bindings)
    }

    /// Set (or clear with [`DeviceControlAction::None`]) one binding.
    pub fn set(&mut self, button: DeviceButton, action: DeviceControlAction) {
        let slot = match button {
            DeviceButton::MicMute => &mut self.mic_mute,
            DeviceButton::Mute => &mut self.mute,
            DeviceButton::VolumeUp => &mut self.volume_up,
            DeviceButton::VolumeDown => &mut self.volume_down,
            DeviceButton::PlayPause => &mut self.play_pause,
            DeviceButton::Play => &mut self.play,
            DeviceButton::Pause => &mut self.pause,
            DeviceButton::Stop => &mut self.stop,
            DeviceButton::NextTrack => &mut self.next,
            DeviceButton::PreviousTrack => &mut self.previous,
            DeviceButton::FastForward => &mut self.fast_forward,
            DeviceButton::Rewind => &mut self.rewind,
        };
        *slot = if matches!(action, DeviceControlAction::None) {
            None
        } else {
            Some(action)
        };
    }

    /// Binding for one button, if configured (and not `none`).
    pub fn binding(&self, button: DeviceButton) -> Option<&DeviceControlAction> {
        match button {
            DeviceButton::MicMute => self.mic_mute.as_ref(),
            DeviceButton::Mute => self.mute.as_ref(),
            DeviceButton::VolumeUp => self.volume_up.as_ref(),
            DeviceButton::VolumeDown => self.volume_down.as_ref(),
            DeviceButton::PlayPause => self.play_pause.as_ref(),
            DeviceButton::Play => self.play.as_ref(),
            DeviceButton::Pause => self.pause.as_ref(),
            DeviceButton::Stop => self.stop.as_ref(),
            DeviceButton::NextTrack => self.next.as_ref(),
            DeviceButton::PreviousTrack => self.previous.as_ref(),
            DeviceButton::FastForward => self.fast_forward.as_ref(),
            DeviceButton::Rewind => self.rewind.as_ref(),
        }
    }

    /// True when no button is bound (monitoring can still log events).
    pub fn is_empty(&self) -> bool {
        DeviceButton::ALL
            .into_iter()
            .all(|button| self.binding(button).is_none())
    }

    /// Sorted, config-like `button=action` entries for capability snapshots.
    pub fn entries(&self) -> Vec<(DeviceButton, &DeviceControlAction)> {
        DeviceButton::ALL
            .into_iter()
            .filter_map(|button| self.binding(button).map(|action| (button, action)))
            .collect()
    }

    pub fn validate(&self) -> Result<(), String> {
        for (_, action) in self.entries() {
            action.validate()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_closed_action_and_roundtrips() {
        let cases = [
            "none",
            "toggle_input_mute",
            "toggle_tts_mute",
            "interrupt",
            "set_mode_active",
            "set_mode_ambient",
            "toggle_mode",
            "notify_agent",
            "notify_agent: El usuario ha pulsado Siguiente",
        ];
        for raw in cases {
            let parsed = DeviceControlAction::parse(raw).unwrap();
            assert_eq!(parsed.as_config_string(), raw);
            assert_eq!(
                DeviceControlAction::parse(&parsed.as_config_string()).unwrap(),
                parsed
            );
        }
    }

    #[test]
    fn rejects_unknown_actions_and_unsafe_messages() {
        assert!(DeviceControlAction::parse("run_shell").is_err());
        assert!(DeviceControlAction::parse("notify_agent:").is_err());
        assert!(DeviceControlAction::parse("notify_agent: line\nbreak").is_err());
        let long = format!("notify_agent: {}", "x".repeat(MAX_NOTIFY_MESSAGE_CHARS + 1));
        assert!(DeviceControlAction::parse(&long).is_err());
    }

    #[test]
    fn bindings_toml_parses_and_rejects_unknown_buttons() {
        let bindings: DeviceControlBindings = toml::from_str(
            r#"
mic_mute = "toggle_input_mute"
play_pause = "interrupt"
next = "notify_agent: siguiente pista"
"#,
        )
        .unwrap();
        assert_eq!(
            bindings.binding(DeviceButton::MicMute),
            Some(&DeviceControlAction::ToggleInputMute)
        );
        assert_eq!(
            bindings.binding(DeviceButton::PlayPause),
            Some(&DeviceControlAction::Interrupt)
        );
        assert_eq!(
            bindings.binding(DeviceButton::NextTrack),
            Some(&DeviceControlAction::NotifyAgent {
                message: Some("siguiente pista".to_string())
            })
        );
        assert!(bindings.binding(DeviceButton::Pause).is_none());

        let bad = toml::from_str::<DeviceControlBindings>(r#"mutee = "interrupt""#);
        assert!(bad.is_err());
    }

    #[test]
    fn env_parser_supports_semicolons_and_clears_with_empty() {
        let bindings = DeviceControlBindings::parse_env(
            "mic_mute = toggle_input_mute; play_pause = notify_agent: hola, mundo; mute = none",
        )
        .unwrap();
        assert_eq!(
            bindings.binding(DeviceButton::MicMute),
            Some(&DeviceControlAction::ToggleInputMute)
        );
        assert_eq!(
            bindings.binding(DeviceButton::PlayPause),
            Some(&DeviceControlAction::NotifyAgent {
                message: Some("hola, mundo".to_string())
            })
        );
        assert!(bindings.binding(DeviceButton::Mute).is_none());
        assert!(DeviceControlBindings::parse_env("bogus=interrupt").is_err());
        assert!(DeviceControlBindings::parse_env("mute=interrupt; mute=interrupt").is_err());
        assert!(DeviceControlBindings::parse_env("").unwrap().is_empty());
    }

    #[test]
    fn button_keys_and_labels_are_stable() {
        for button in DeviceButton::ALL {
            assert_eq!(DeviceButton::from_key(button.as_key()), Some(button));
            assert!(!button.label("es").is_empty());
            assert!(!button.label("en").is_empty());
        }
        assert_eq!(DeviceButton::from_key("MUTE"), Some(DeviceButton::Mute));
        assert!(DeviceButton::from_key("nope").is_none());
    }
}
