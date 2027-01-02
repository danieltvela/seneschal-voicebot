//! Settings contract for the desktop Settings UI (issue #33).
//!
//! The Control API deliberately exposes a small, secret-free subset of `Config`
//! instead of serializing the full struct. Every exposed field carries its
//! effective origin (`default` / `file` / `environment`) and apply tier so the
//! UI can render readable validation errors and explain why a value cannot be
//! changed while an env override is active.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;

use crate::config::{Config, SeneschalEnv};

/// Runtime-switchable conversation settings shared with the main audio loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotSettings {
    pub language: String,
    /// Raw effective `WAKE_WORD` value, not just the first alias: it may be a
    /// comma-separated list such as `seneschal,senescal`.
    pub wake_word: String,
}

impl HotSettings {
    /// First configured alias — the assistant identity used by the LLM system
    /// prompt. [`Self::wake_word`] intentionally keeps the full list for
    /// wake-word gating and mode answers, but `Your name is {word}` must stay a
    /// single name after a runtime consolidation. Mirrors
    /// [`Config::primary_wake_word`].
    pub fn primary_wake_word(&self) -> &str {
        self.wake_word
            .split(',')
            .map(str::trim)
            .find(|alias| !alias.is_empty())
            .unwrap_or("seneschal")
    }
}

/// A sparse settings update. `None` means "leave unchanged"; the nested
/// `Option` fields use `Some(None)` to clear an optional value.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_thinking: Option<bool>,
    /// Percentage of the context window reserved for `[USER PROFILE]` +
    /// `[MEMORIES]`. 0 disables the L1 saturation check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_budget_pct: Option<usize>,
    /// Write-only credential for the OpenAI-compatible LLM endpoint (issue #36).
    /// Never serialized in the Settings snapshot. `Some("")` clears it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm_api_key: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub whisper_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parakeet_model_dir: Option<Option<String>>,
    /// Path to the Silero VAD model used by the local STT providers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vad_model: Option<String>,
    /// Smart Turn v3.2 ONNX end-of-turn model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eot_model_path: Option<String>,
    /// Pinned SHA-256 of the EOT model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eot_model_sha256: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tts_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avspeech_voice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avspeech_rate: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kokoro_voice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kokoro_speed: Option<f32>,
    /// Path to the Kokoro ONNX model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kokoro_model: Option<String>,
    /// Path to the Kokoro voices bundle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kokoro_voices: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phonon_model_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phonon_voice_catalog: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phonon_language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phonon_voice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_tts_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_tts_voice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai_tts_speed: Option<f32>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_word: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_volume: Option<f32>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_input_device: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_output_device: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_controls_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_controls_device_filter: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_port: Option<Option<u16>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation_port: Option<Option<u16>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_port: Option<Option<u16>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_host: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_max_frame_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_max_message_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_preauth_timeout_secs: Option<u64>,
}

/// One Settings field on the wire.
#[derive(Debug, Clone, Serialize)]
pub struct SettingsFieldWire {
    pub key: &'static str,
    pub label: &'static str,
    pub category: &'static str,
    pub value: serde_json::Value,
    pub origin: SettingOrigin,
    pub tier: SettingTier,
    pub editable: bool,
    /// Stable values for select fields; empty for free-form fields.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SettingOrigin {
    Default,
    File,
    Environment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettingTier {
    Hot,
    Restart,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingsProviders {
    pub stt: Vec<&'static str>,
    pub tts: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingsSnapshot {
    pub revision: u64,
    pub config_file: Option<String>,
    pub fields: Vec<SettingsFieldWire>,
    pub providers: SettingsProviders,
}

/// Readable field-level validation failure.
#[derive(Debug, Clone, Serialize)]
pub struct FieldError {
    pub field: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ValidationResponse {
    pub ok: bool,
    pub errors: Vec<FieldError>,
    pub tier: Option<SettingTier>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SettingsApplyResponse {
    pub tier: SettingTier,
    pub revision: u64,
    pub snapshot: SettingsSnapshot,
}

#[derive(Debug, Clone, Copy)]
pub struct SettingSpec {
    pub key: &'static str,
    pub label: &'static str,
    pub category: &'static str,
    pub env_var: &'static str,
    pub tier: SettingTier,
}

pub const SETTING_SPECS: &[SettingSpec] = &[
    SettingSpec {
        key: "llm_url",
        label: "LLM URL",
        category: "llm",
        env_var: "LLM_URL",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "llm_model",
        label: "LLM model",
        category: "llm",
        env_var: "LLM_MODEL",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "llm_temperature",
        label: "Temperature",
        category: "llm",
        env_var: "LLM_TEMPERATURE",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "llm_max_tokens",
        label: "Max tokens",
        category: "llm",
        env_var: "LLM_MAX_TOKENS",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "llm_thinking",
        label: "Thinking",
        category: "llm",
        env_var: "LLM_THINKING",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "memory_budget_pct",
        label: "Memory budget (%)",
        category: "llm",
        env_var: "MEMORY_BUDGET_PCT",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "stt_provider",
        label: "STT backend",
        category: "stt",
        env_var: "STT_PROVIDER",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "stt_url",
        label: "STT URL",
        category: "stt",
        env_var: "STT_URL",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "stt_model",
        label: "STT model",
        category: "stt",
        env_var: "STT_MODEL",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "whisper_model",
        label: "Whisper model",
        category: "stt",
        env_var: "WHISPER_MODEL",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "vad_model",
        label: "VAD model",
        category: "stt",
        env_var: "VAD_MODEL",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "parakeet_model_dir",
        label: "Parakeet model dir",
        category: "stt",
        env_var: "PARAKEET_MODEL_DIR",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "eot_model_path",
        label: "End-of-turn model",
        category: "stt",
        env_var: "EOT_MODEL_PATH",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "eot_model_sha256",
        label: "End-of-turn SHA-256",
        category: "stt",
        env_var: "EOT_MODEL_SHA256",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "eot_activation_enabled",
        label: "Activar EOT de audio (requiere evidencia de corpus)",
        category: "stt",
        env_var: "EOT_ACTIVATION_ENABLED",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "tts_provider",
        label: "TTS backend",
        category: "tts",
        env_var: "TTS_PROVIDER",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "avspeech_voice",
        label: "AVSpeech voice",
        category: "tts",
        env_var: "AVSPEECH_VOICE",
        tier: SettingTier::Hot,
    },
    SettingSpec {
        key: "avspeech_rate",
        label: "AVSpeech rate",
        category: "tts",
        env_var: "AVSPEECH_RATE",
        tier: SettingTier::Hot,
    },
    SettingSpec {
        key: "kokoro_voice",
        label: "Kokoro voice",
        category: "tts",
        env_var: "KOKORO_VOICE",
        tier: SettingTier::Hot,
    },
    SettingSpec {
        key: "kokoro_model",
        label: "Kokoro model",
        category: "tts",
        env_var: "KOKORO_MODEL",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "kokoro_voices",
        label: "Kokoro voices",
        category: "tts",
        env_var: "KOKORO_VOICES",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "kokoro_speed",
        label: "Kokoro speed",
        category: "tts",
        env_var: "KOKORO_SPEED",
        tier: SettingTier::Hot,
    },
    SettingSpec {
        key: "phonon_model_dir",
        label: "Phonon model directory",
        category: "tts",
        env_var: "PHONON_MODEL_DIR",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "phonon_voice_catalog",
        label: "Phonon voice catalog",
        category: "tts",
        env_var: "PHONON_VOICE_CATALOG",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "phonon_language",
        label: "Phonon language",
        category: "tts",
        env_var: "PHONON_LANGUAGE",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "phonon_voice",
        label: "Phonon voice",
        category: "tts",
        env_var: "PHONON_VOICE",
        tier: SettingTier::Hot,
    },
    SettingSpec {
        key: "openai_tts_url",
        label: "OpenAI TTS URL",
        category: "tts",
        env_var: "OPENAI_TTS_URL",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "openai_tts_voice",
        label: "OpenAI TTS voice",
        category: "tts",
        env_var: "OPENAI_TTS_VOICE",
        tier: SettingTier::Hot,
    },
    SettingSpec {
        key: "openai_tts_speed",
        label: "OpenAI TTS speed",
        category: "tts",
        env_var: "OPENAI_TTS_SPEED",
        tier: SettingTier::Hot,
    },
    SettingSpec {
        key: "language",
        label: "Language",
        category: "general",
        env_var: "SENECHAL_LANGUAGE",
        tier: SettingTier::Hot,
    },
    SettingSpec {
        key: "wake_word",
        label: "Wake word",
        category: "general",
        env_var: "WAKE_WORD",
        tier: SettingTier::Hot,
    },
    SettingSpec {
        key: "output_volume",
        label: "Output volume",
        category: "general",
        env_var: "AUDIO_OUTPUT_VOLUME",
        tier: SettingTier::Hot,
    },
    SettingSpec {
        key: "audio_input_device",
        label: "Input device",
        category: "audio",
        env_var: "AUDIO_INPUT_DEVICE",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "audio_output_device",
        label: "Output device",
        category: "audio",
        env_var: "AUDIO_OUTPUT_DEVICE",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "device_controls_enabled",
        label: "Device controls",
        category: "audio",
        env_var: "DEVICE_CONTROLS_ENABLED",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "device_controls_device_filter",
        label: "Device control filter",
        category: "audio",
        env_var: "DEVICE_CONTROLS_DEVICE_FILTER",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "control_port",
        label: "Control port",
        category: "network",
        env_var: "CONTROL_PORT",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "control_host",
        label: "Control host",
        category: "network",
        env_var: "CONTROL_HOST",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "presentation_port",
        label: "Presentation Board port",
        category: "network",
        env_var: "PRESENTATION_PORT",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "presentation_host",
        label: "Presentation Board host",
        category: "network",
        env_var: "PRESENTATION_HOST",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "ws_port",
        label: "WebSocket port",
        category: "network",
        env_var: "WS_PORT",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "ws_host",
        label: "WebSocket host",
        category: "network",
        env_var: "WS_HOST",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "ws_max_frame_bytes",
        label: "WebSocket max frame bytes",
        category: "network",
        env_var: "WS_MAX_FRAME_BYTES",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "ws_max_message_bytes",
        label: "WebSocket max message bytes",
        category: "network",
        env_var: "WS_MAX_MESSAGE_BYTES",
        tier: SettingTier::Restart,
    },
    SettingSpec {
        key: "ws_preauth_timeout_secs",
        label: "WebSocket pre-auth timeout",
        category: "network",
        env_var: "WS_PREAUTH_TIMEOUT_SECS",
        tier: SettingTier::Restart,
    },
];

pub fn setting_spec(key: &str) -> Option<&'static SettingSpec> {
    SETTING_SPECS.iter().find(|spec| spec.key == key)
}

/// One read-only, secret-free Settings field for agent introspection.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ConfigFieldView {
    pub key: &'static str,
    pub label: &'static str,
    pub category: &'static str,
    pub value: serde_json::Value,
    pub origin: SettingOrigin,
    pub tier: SettingTier,
    pub editable: bool,
}

/// Project the allow-listed Settings fields with their effective origin.
///
/// `file_keys` contains the root keys present in the active TOML file. The
/// result never includes credentials: `llm_api_key` is outside the allow-list.
pub fn inspect_settings(config: &Config, file_keys: &HashSet<String>) -> Vec<ConfigFieldView> {
    SETTING_SPECS
        .iter()
        .map(|spec| {
            let origin = if std::env::var(spec.env_var).is_ok() {
                SettingOrigin::Environment
            } else if file_keys.contains(spec.key) {
                SettingOrigin::File
            } else {
                SettingOrigin::Default
            };
            ConfigFieldView {
                key: spec.key,
                label: spec.label,
                category: spec.category,
                value: config_value(config, spec.key),
                origin,
                tier: spec.tier,
                editable: origin != SettingOrigin::Environment,
            }
        })
        .collect()
}

/// Effective JSON value for one allow-listed key.
pub fn config_value(config: &Config, key: &str) -> serde_json::Value {
    match key {
        "llm_url" => serde_json::json!(config.llm_url),
        "llm_model" => serde_json::json!(config.llm_model),
        "llm_temperature" => serde_json::json!(config.llm_temperature),
        "llm_max_tokens" => serde_json::json!(config.llm_max_tokens),
        "llm_thinking" => serde_json::json!(config.llm_thinking),
        "memory_budget_pct" => serde_json::json!(config.memory_budget_pct),
        "stt_provider" => serde_json::json!(config.stt_provider),
        "stt_url" => serde_json::json!(config.stt_url),
        "stt_model" => serde_json::json!(config.stt_model),
        "whisper_model" => serde_json::json!(config.whisper_model),
        "vad_model" => serde_json::json!(config.vad_model),
        "eot_model_path" => serde_json::json!(config.eot_model_path),
        "eot_model_sha256" => serde_json::json!(config.eot_model_sha256),
        "eot_activation_enabled" => serde_json::json!(config.eot_activation_enabled),
        "parakeet_model_dir" => serde_json::json!(config.parakeet_model_dir),
        "tts_provider" => serde_json::json!(config.tts_provider),
        "avspeech_voice" => serde_json::json!(config.avspeech_voice),
        "avspeech_rate" => serde_json::json!(config.avspeech_rate),
        "kokoro_voice" => serde_json::json!(config.kokoro_voice),
        "kokoro_model" => serde_json::json!(config.kokoro_model),
        "kokoro_voices" => serde_json::json!(config.kokoro_voices),
        "kokoro_speed" => serde_json::json!(config.kokoro_speed),
        "phonon_model_dir" => serde_json::json!(config.phonon_model_dir),
        "phonon_voice_catalog" => serde_json::json!(config.phonon_voice_catalog),
        "phonon_language" => serde_json::json!(config.phonon_language),
        "phonon_voice" => serde_json::json!(config.phonon_voice),
        "openai_tts_url" => serde_json::json!(config.openai_tts_url),
        "openai_tts_voice" => serde_json::json!(config.openai_tts_voice),
        "openai_tts_speed" => serde_json::json!(config.openai_tts_speed),
        "language" => serde_json::json!(config.language),
        "wake_word" => serde_json::json!(config.wake_word),
        "output_volume" => serde_json::json!(config.output_volume),
        "audio_input_device" => serde_json::json!(config.audio_input_device),
        "audio_output_device" => serde_json::json!(config.audio_output_device),
        "device_controls_enabled" => serde_json::json!(config.device_controls_enabled),
        "device_controls_device_filter" => {
            serde_json::json!(config.device_controls_device_filter)
        }
        "control_port" => serde_json::json!(config.control_port),
        "control_host" => serde_json::json!(config.control_host),
        "presentation_port" => serde_json::json!(config.presentation_port),
        "presentation_host" => serde_json::json!(config.presentation_host),
        "ws_port" => serde_json::json!(config.ws_port),
        "ws_host" => serde_json::json!(config.ws_host),
        "ws_max_frame_bytes" => serde_json::json!(config.ws_max_frame_bytes),
        "ws_max_message_bytes" => serde_json::json!(config.ws_max_message_bytes),
        "ws_preauth_timeout_secs" => serde_json::json!(config.ws_preauth_timeout_secs),
        _ => serde_json::Value::Null,
    }
}

/// Resolve the TOML file Settings writes to, respecting `SENESCHAL_CONFIG_FILE`.
/// When no file exists yet, the env-specific path in the daemon workdir is used.
pub fn active_config_path() -> Result<PathBuf, anyhow::Error> {
    if let Some(path) = Config::resolve_config_path()? {
        return Ok(path);
    }
    let env = SeneschalEnv::from_env_var();
    Ok(PathBuf::from(format!("seneschal.{}.toml", env.as_str())))
}
