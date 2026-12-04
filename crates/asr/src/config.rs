//! Runtime configuration for the Nemotron ASR WebSocket provider.
//!
//! The provider deliberately reuses the remote-STT keys (`STT_URL`,
//! `STT_MODEL`, `STT_API_KEY`, `STT_LANGUAGE`) so existing deployments only
//! change the URL/model. `VAD_SILENCE_MS` is forwarded as the server's
//! endpointing threshold, preserving the old turn-close timing knob.

use anyhow::Result;
use std::time::Duration;

use seneschal_common::config::Config;

/// Wire sample rate accepted by the shipped Nemotron models.
pub const SAMPLE_RATE: usize = 16_000;

/// How long a held turn may wait for its endpointing final before the
/// transport is reset (`STT_FINAL_TIMEOUT_MS`).
///
/// It bounds the pending acoustic onset's replay: a slow final must never keep
/// buffering the next utterance past this window.
pub const DEFAULT_FINAL_TIMEOUT_MS: usize = 2_500;

#[derive(Debug, Clone)]
pub struct AsrConfig {
    /// Service base URL, e.g. `http://localhost:8026`. Converted to
    /// `ws://.../v1/audio/transcriptions/realtime`.
    pub base_url: String,
    /// Bearer token; empty = no `Authorization` header.
    pub api_key: String,
    /// Model id from `GET /v1/models` (e.g. `nemotron-3.5`).
    pub model: String,
    /// Language prompt: `auto`, a locale (`es-ES`) or a bare code (`es`).
    pub language: String,
    /// Server-side endpointing value. Only used by the historical
    /// continuous-stream mode (`STT_GATE_ENABLED=0`); the default commit mode
    /// sends a large compatibility value and owns the EOU locally.
    pub endpointing_ms: u32,
    /// TCP/WebSocket connect timeout.
    pub connect_timeout: Duration,
    /// HTTP timeout for `verify_server` / one-shot REST transcription.
    pub http_timeout: Duration,

    // ── Client-side utterance gating (see `gate.rs`) ──────────────────────
    /// Real-audio pre-roll replayed after a stream reset (`STT_PREROLL_MS`).
    pub preroll_ms: usize,
    /// Trailing silence before the client commits an utterance
    /// (`STT_HOLD_MS`); never shorter than `VAD_SILENCE_MS + 300`.
    pub hold_ms: usize,
    /// Peak that starts an utterance while idle (`STT_ONSET_PEAK`) — only the
    /// explicit amplitude fallback uses this.
    pub onset_peak: f32,
    /// Peak that keeps an open utterance alive (`STT_ONSET_END_PEAK`) — only
    /// the explicit amplitude fallback uses this.
    pub onset_end_peak: f32,

    // ── Local acoustic onset (shared VAD settings) ────────────────────────
    /// Silero model path (`VAD_MODEL`). Loaded once per transport session on
    /// CPU; empty or unavailable falls back to the amplitude gate with a
    /// warning.
    pub vad_model: String,
    /// Detector probe window (`VAD_PROBE_MS`, default 200).
    pub probe_ms: usize,
    /// Speech probability that opens an utterance (`VAD_START_THRESHOLD`).
    pub vad_start_threshold: f32,
    /// Speech probability that keeps an open utterance alive
    /// (`VAD_END_THRESHOLD`).
    pub vad_end_threshold: f32,
    /// Service-recovery timeout: how long a held turn may wait for its
    /// endpointing final before the transport is reset (`STT_FINAL_TIMEOUT_MS`).
    pub final_timeout_ms: usize,
    /// Idle keepalive interval for the WebSocket (`STT_KEEPALIVE_SECS`).
    pub keepalive_secs: u64,
    /// `STT_GATE_ENABLED=0` disables the gate (audio streams continuously,
    /// which is the historical behaviour and loses onsets after ~20 s).
    pub gate_enabled: bool,

    // ── EOT shadow observations (issue #42) ───────────────────────────────
    /// `EOT_SHADOW_ENABLED=1` starts the bounded, default-off telemetry worker.
    pub eot_shadow_enabled: bool,
    /// JSONL sink (`EOT_SHADOW_PATH`); required when shadow is enabled.
    pub eot_shadow_path: String,
    /// Pinned Smart Turn artifact (`EOT_MODEL_PATH`).
    pub eot_model_path: String,
    /// Pinned artifact SHA-256 (`EOT_MODEL_SHA256`).
    pub eot_model_sha256: String,
    pub eot_shadow_cadence_ms: u32,
    pub eot_shadow_context_ms: u32,
    pub eot_shadow_queue: usize,
    /// JSONL sink for the passive capture trace (`EOT_CORPUS_DIR` +
    /// `EOT_SESSION_ID` when recording is enabled). Empty = tracing off.
    pub eot_trace_path: String,
}

impl AsrConfig {
    /// Build from the shared runtime configuration.
    pub fn from_config(config: &Config) -> Result<Self> {
        let base_url = config.stt_url.trim().to_string();
        if base_url.is_empty() {
            anyhow::bail!("STT_URL must not be empty for the Nemotron ASR provider");
        }
        let model = config.stt_model.trim().to_string();
        if model.is_empty() {
            anyhow::bail!("STT_MODEL must not be empty for the Nemotron ASR provider");
        }

        let gate_enabled = env_flag("STT_GATE_ENABLED", true);
        let eot_shadow_enabled = env_flag("EOT_SHADOW_ENABLED", false);
        let eot_shadow_path = env_string("EOT_SHADOW_PATH").unwrap_or_default();
        if eot_shadow_enabled && eot_shadow_path.is_empty() {
            anyhow::bail!("EOT_SHADOW_PATH must be set when EOT_SHADOW_ENABLED=1");
        }
        let eot_trace_path = capture_trace_path();

        Ok(Self {
            base_url,
            api_key: config.stt_api_key.trim().to_string(),
            model,
            language: if config.stt_language.trim().is_empty() {
                "auto".to_string()
            } else {
                config.stt_language.trim().to_string()
            },
            endpointing_ms: config.vad_silence_ms,
            connect_timeout: Duration::from_secs(5),
            http_timeout: Duration::from_millis(config.stt_timeout_ms.max(1_000)),
            preroll_ms: env_usize("STT_PREROLL_MS", crate::gate::DEFAULT_PREROLL_MS),
            hold_ms: env_usize("STT_HOLD_MS", crate::gate::DEFAULT_HOLD_MS)
                .max(config.vad_silence_ms as usize + 300),
            onset_peak: env_f32("STT_ONSET_PEAK", crate::gate::DEFAULT_ONSET_PEAK),
            onset_end_peak: env_f32("STT_ONSET_END_PEAK", crate::gate::DEFAULT_ONSET_END_PEAK),
            vad_model: config.vad_model.trim().to_string(),
            probe_ms: config.vad_probe_ms.max(1),
            vad_start_threshold: config.vad_start_threshold.clamp(0.0, 1.0),
            vad_end_threshold: config.vad_end_threshold.clamp(0.0, 1.0),
            final_timeout_ms: env_usize("STT_FINAL_TIMEOUT_MS", DEFAULT_FINAL_TIMEOUT_MS).max(200),
            keepalive_secs: env_usize("STT_KEEPALIVE_SECS", 15).max(5) as u64,
            gate_enabled,
            eot_shadow_enabled,
            eot_shadow_path,
            eot_model_path: env_string("EOT_MODEL_PATH").unwrap_or_default(),
            eot_model_sha256: env_string("EOT_MODEL_SHA256").unwrap_or_default(),
            eot_shadow_cadence_ms: env_usize("EOT_SHADOW_CADENCE_MS", 100).max(1) as u32,
            eot_shadow_context_ms: env_usize("EOT_SHADOW_CONTEXT_MS", 8_000).max(1) as u32,
            eot_shadow_queue: env_usize("EOT_SHADOW_QUEUE", 16).max(1),
            eot_trace_path,
        })
    }

    /// URL of the realtime transcription WebSocket.
    pub fn websocket_url(&self) -> String {
        websocket_url(&self.base_url)
    }
}

/// Convert a service base URL into the realtime transcription WebSocket URL.
///
/// `http` becomes `ws`, `https` becomes `wss`; an already-ws/wss URL is
/// accepted unchanged. A trailing slash is normalized before appending the
/// documented realtime route.
pub fn websocket_url(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    let scheme = if let Some(rest) = base
        .strip_prefix("https://")
        .or_else(|| base.strip_prefix("wss://"))
    {
        format!("wss://{rest}")
    } else if let Some(rest) = base
        .strip_prefix("http://")
        .or_else(|| base.strip_prefix("ws://"))
    {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    format!("{scheme}/v1/audio/transcriptions/realtime")
}

// ── Environment helpers for the gating tunables ───────────────────────────────
//
// These knobs are internal to the Nemotron transport (they describe how the
// session is driven, not pipeline segmentation), so they are read directly from
// the environment instead of widening `seneschal_common::Config`. They are
// documented in `doc/env-vars.md`.

/// The capture tap and the ASR trace must share one session id and sample
/// clock. When recording is enabled, derive the trace path from the same
/// environment the recorder reads. `EOT_TRACE_PATH` is an explicit override for
/// tests and manual runs.
fn capture_trace_path() -> String {
    if let Some(path) = env_string("EOT_TRACE_PATH") {
        return path;
    }
    if !env_flag("EOT_RECORDING_ENABLED", false) {
        return String::new();
    }
    let (Some(dir), Some(session_id)) =
        (env_string("EOT_CORPUS_DIR"), env_string("EOT_SESSION_ID"))
    else {
        return String::new();
    };
    if session_id.is_empty()
        || !session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return String::new();
    }
    std::path::Path::new(&dir)
        .join("traces")
        .join(format!("{session_id}.jsonl"))
        .display()
        .to_string()
}

fn env_string(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_usize(name: &str, default: usize) -> usize {
    env_string(name)
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn env_f32(name: &str, default: f32) -> f32 {
    env_string(name)
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn env_flag(name: &str, default: bool) -> bool {
    match env_string(name) {
        Some(value) => !matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        None => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_service_base_urls_to_realtime_websockets() {
        assert_eq!(
            websocket_url("http://localhost:8026"),
            "ws://localhost:8026/v1/audio/transcriptions/realtime"
        );
        assert_eq!(
            websocket_url("http://localhost:8026/"),
            "ws://localhost:8026/v1/audio/transcriptions/realtime"
        );
        assert_eq!(
            websocket_url("https://asr.example.com"),
            "wss://asr.example.com/v1/audio/transcriptions/realtime"
        );
        assert_eq!(
            websocket_url("ws://localhost:8026"),
            "ws://localhost:8026/v1/audio/transcriptions/realtime"
        );
        assert_eq!(
            websocket_url("wss://asr.example.com/"),
            "wss://asr.example.com/v1/audio/transcriptions/realtime"
        );
    }

    #[test]
    fn config_uses_shared_stt_settings() {
        let config = Config::from_env().expect("default config must parse");
        let asr = AsrConfig::from_config(&config).expect("ASR config must build");
        assert_eq!(asr.model, config.stt_model);
        assert_eq!(asr.endpointing_ms, config.vad_silence_ms);
        assert_eq!(asr.language, config.stt_language);
        assert_eq!(asr.websocket_url(), websocket_url(&config.stt_url));
    }

    #[test]
    fn empty_url_or_model_is_rejected() {
        let mut config = Config::from_env().unwrap();
        config.stt_url = "  ".into();
        assert!(AsrConfig::from_config(&config).is_err());

        let mut config = Config::from_env().unwrap();
        config.stt_model = "".into();
        assert!(AsrConfig::from_config(&config).is_err());
    }

    #[test]
    fn eot_shadow_is_default_off() {
        temp_env::with_vars(
            [
                ("EOT_SHADOW_ENABLED", None::<&str>),
                ("EOT_SHADOW_PATH", None::<&str>),
                ("EOT_MODEL_PATH", None::<&str>),
                ("EOT_MODEL_SHA256", None::<&str>),
            ],
            || {
                let asr = AsrConfig::from_config(&Config::from_env().unwrap()).unwrap();
                assert!(!asr.eot_shadow_enabled);
                assert!(asr.eot_shadow_path.is_empty());
            },
        );
    }

    #[test]
    fn capture_trace_path_shares_the_recording_session_id() {
        temp_env::with_vars(
            [
                ("EOT_RECORDING_ENABLED", Some("1")),
                ("EOT_CORPUS_DIR", Some("/tmp/eot-corpus")),
                ("EOT_SESSION_ID", Some("es-command_01")),
                ("EOT_TRACE_PATH", None::<&str>),
            ],
            || {
                assert_eq!(
                    capture_trace_path(),
                    std::path::Path::new("/tmp/eot-corpus")
                        .join("traces")
                        .join("es-command_01.jsonl")
                        .display()
                        .to_string()
                );
            },
        );
    }

    #[test]
    fn invalid_capture_session_ids_never_build_a_trace_path() {
        temp_env::with_vars(
            [
                ("EOT_RECORDING_ENABLED", Some("1")),
                ("EOT_CORPUS_DIR", Some("/tmp/eot-corpus")),
                ("EOT_SESSION_ID", Some("../escape")),
                ("EOT_TRACE_PATH", None::<&str>),
            ],
            || assert!(capture_trace_path().is_empty()),
        );
    }
}
