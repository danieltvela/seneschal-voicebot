//! Runtime configuration for the queue-backed Nemotron ASR pipeline.
//!
//! Nemotron uses the remote-STT keys (`STT_URL`, `STT_MODEL`, `STT_API_KEY`,
//! `STT_LANGUAGE`). Segmentation uses the shared VAD configuration; there is no
//! separate transport endpointing, stream reset or keepalive knob.

use std::time::Duration;

use anyhow::Result;

use seneschal_common::config::Config;

/// Wire sample rate accepted by the shipped Nemotron models.
pub const SAMPLE_RATE: usize = 16_000;

/// Real audio kept before a detected onset (`VAD_PREROLL_MS` fallback).
pub const DEFAULT_PREROLL_MS: usize = 300;

/// Extra trailing silence after `VAD_SILENCE_MS` before the local VAD closes.
pub const DEFAULT_HOLD_MS: usize = 800;

/// Amplitude fallback onset while idle.
pub const DEFAULT_ONSET_PEAK: f32 = 0.02;

/// Amplitude fallback end threshold while a turn is open.
pub const DEFAULT_ONSET_END_PEAK: f32 = 0.01;

#[derive(Debug, Clone)]
pub struct AsrConfig {
    /// Service base URL, e.g. `http://localhost:8026`.
    pub base_url: String,
    /// Bearer token; empty = no `Authorization` header.
    pub api_key: String,
    /// Model id from `GET /v1/models` (e.g. `nemotron-3.5`).
    pub model: String,
    /// Language prompt: `auto`, a locale (`es-ES`) or a bare code (`es`).
    pub language: String,
    /// HTTP connection timeout.
    pub connect_timeout: Duration,
    /// Timeout for `/ready`, `/v1/models` and one transcription request.
    pub http_timeout: Duration,

    // ── Local VAD ─────────────────────────────────────────────────────────
    /// Real-audio pre-roll prepended to a confirmed segment.
    pub preroll_ms: usize,
    /// Trailing silence that closes a segment.
    pub hold_ms: usize,
    /// Amplitude fallback onset while idle.
    pub onset_peak: f32,
    /// Amplitude fallback threshold that keeps an open turn alive.
    pub onset_end_peak: f32,
    /// Silero model path (`VAD_MODEL`). Missing/unloadable logs a warning and
    /// selects the explicit amplitude fallback above.
    pub vad_model: String,
    /// Detector probe window (`VAD_PROBE_MS`).
    pub probe_ms: usize,
    /// Probability that opens a turn (`VAD_START_THRESHOLD`).
    pub vad_start_threshold: f32,
    /// Probability floor that keeps a turn open (`VAD_END_THRESHOLD`).
    pub vad_end_threshold: f32,
    /// Speech probes required before confirmation (`VAD_CONFIRM_PROBES`).
    pub vad_confirm_probes: usize,
}

impl AsrConfig {
    pub fn from_config(config: &Config) -> Result<Self> {
        let base_url = config.stt_url.trim().to_string();
        if base_url.is_empty() {
            anyhow::bail!("STT_URL must not be empty for the Nemotron ASR provider");
        }
        let model = config.stt_model.trim().to_string();
        if model.is_empty() {
            anyhow::bail!("STT_MODEL must not be empty for the Nemotron ASR provider");
        }

        Ok(Self {
            base_url,
            api_key: config.stt_api_key.trim().to_string(),
            model,
            language: if config.stt_language.trim().is_empty() {
                "auto".to_string()
            } else {
                config.stt_language.trim().to_string()
            },
            connect_timeout: Duration::from_secs(5),
            http_timeout: Duration::from_millis(config.stt_timeout_ms.max(1_000)),
            preroll_ms: config.vad_preroll_ms,
            // One closing knob: the configured silence plus the historical
            // safety margin that avoids cutting a fading final syllable.
            hold_ms: (config.vad_silence_ms as usize + 300).max(DEFAULT_HOLD_MS),
            onset_peak: env_f32("STT_ONSET_PEAK", DEFAULT_ONSET_PEAK),
            onset_end_peak: env_f32("STT_ONSET_END_PEAK", DEFAULT_ONSET_END_PEAK),
            vad_model: config.vad_model.trim().to_string(),
            probe_ms: config.vad_probe_ms.max(1),
            vad_start_threshold: config.vad_start_threshold.clamp(0.0, 1.0),
            vad_end_threshold: config.vad_end_threshold.clamp(0.0, 1.0),
            vad_confirm_probes: config.vad_confirm_probes.max(1),
        })
    }
}

fn env_string(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_f32(name: &str, default: f32) -> f32 {
    env_string(name)
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_uses_shared_stt_and_vad_settings() {
        let config = Config::from_env().expect("default config must parse");
        let asr = AsrConfig::from_config(&config).expect("ASR config must build");
        assert_eq!(asr.model, config.stt_model);
        assert_eq!(asr.language, config.stt_language);
        assert_eq!(asr.probe_ms, config.vad_probe_ms);
        assert_eq!(asr.preroll_ms, config.vad_preroll_ms);
        assert_eq!(asr.vad_confirm_probes, config.vad_confirm_probes);
        assert!(asr.hold_ms >= config.vad_silence_ms as usize + 300);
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
    fn fallback_thresholds_are_environment_overridable() {
        temp_env::with_vars(
            [
                ("STT_ONSET_PEAK", Some("0.03")),
                ("STT_ONSET_END_PEAK", Some("0.015")),
            ],
            || {
                let asr = AsrConfig::from_config(&Config::from_env().unwrap()).unwrap();
                assert!((asr.onset_peak - 0.03).abs() < f32::EPSILON);
                assert!((asr.onset_end_peak - 0.015).abs() < f32::EPSILON);
            },
        );
    }
}
