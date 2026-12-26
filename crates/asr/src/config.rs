//! Runtime configuration for the queue-backed Nemotron ASR pipeline.
//!
//! Nemotron uses the remote-STT keys (`STT_URL`, `STT_MODEL`, `STT_API_KEY`,
//! `STT_LANGUAGE`). Segmentation uses the shared VAD configuration; there is no
//! separate transport endpointing, stream reset or keepalive knob.

use std::path::PathBuf;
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
    /// Best-effort realtime WebSocket partials from the Nemotron service
    /// (`STT_REALTIME_PARTIALS`, default true). The authoritative final still
    /// comes from the one-shot REST request.
    pub realtime_partials: bool,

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

    // ── Upload level normalization ────────────────────────────────────────
    /// Peak-normalize quiet utterances before upload (`STT_NORMALIZE_INPUT`,
    /// default true). The VAD already boosts its own probe; without this the
    /// recognizer receives the raw, often 20–40 dB quieter signal.
    pub normalize_input: bool,
    /// Peak the upload is normalized to when the capture is quiet
    /// (`STT_NORMALIZE_TARGET_PEAK`, default 0.5).
    pub input_target_peak: f32,
    /// Peaks below this are normalized; louder captures pass untouched
    /// (`STT_NORMALIZE_BELOW`, default 0.1).
    pub input_normalize_below: f32,
    /// Cap on the normalization gain (`STT_NORMALIZE_MAX_GAIN`, default 500).
    pub input_max_gain: f32,
    /// Digital silence prepended to every upload (`STT_LEADING_SILENCE_MS`,
    /// default 200). Gives the recognizer a clean boundary before the first
    /// phoneme; an abrupt onset degrades the first-word alignment.
    pub leading_silence_ms: usize,
    /// Optional cap on trailing silence kept in the REST upload
    /// (`STT_UPLOAD_MAX_TAIL_MS`). `None` preserves the complete segment.
    pub upload_max_tail_ms: Option<usize>,
    /// Optional directory for a per-utterance WAV dump (`STT_DUMP_DIR`).
    /// Empty/None disables dumping. The files are exactly what the service
    /// received, which makes recognition regressions reproducible offline.
    pub dump_dir: Option<PathBuf>,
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
            realtime_partials: config.stt_realtime_partials,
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
            normalize_input: env_bool("STT_NORMALIZE_INPUT", true),
            input_target_peak: env_f32("STT_NORMALIZE_TARGET_PEAK", 0.5).clamp(0.01, 1.0),
            input_normalize_below: env_f32("STT_NORMALIZE_BELOW", 0.1).clamp(0.0, 1.0),
            input_max_gain: env_f32("STT_NORMALIZE_MAX_GAIN", 500.0).max(1.0),
            leading_silence_ms: env_usize("STT_LEADING_SILENCE_MS", 200).min(2_000),
            upload_max_tail_ms: config
                .stt_upload_max_tail_ms
                .map(|ms| ms.min(5_000) as usize),
            dump_dir: env_string("STT_DUMP_DIR").map(PathBuf::from),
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

fn env_bool(name: &str, default: bool) -> bool {
    match env_string(name).map(|value| value.to_ascii_lowercase()) {
        Some(value) => !matches!(value.as_str(), "0" | "false" | "no" | "off"),
        None => default,
    }
}

fn env_usize(name: &str, default: usize) -> usize {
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

    #[test]
    fn upload_normalization_defaults_to_on() {
        temp_env::with_vars(
            [
                ("STT_NORMALIZE_INPUT", None::<&str>),
                ("STT_NORMALIZE_TARGET_PEAK", None::<&str>),
                ("STT_NORMALIZE_BELOW", None::<&str>),
                ("STT_NORMALIZE_MAX_GAIN", None::<&str>),
                ("STT_LEADING_SILENCE_MS", None::<&str>),
                ("STT_DUMP_DIR", None::<&str>),
            ],
            || {
                let asr = AsrConfig::from_config(&Config::from_env().unwrap()).unwrap();
                assert!(asr.normalize_input);
                assert!((asr.input_target_peak - 0.5).abs() < f32::EPSILON);
                assert!((asr.input_normalize_below - 0.1).abs() < f32::EPSILON);
                assert!((asr.input_max_gain - 500.0).abs() < f32::EPSILON);
                assert_eq!(asr.leading_silence_ms, 200);
                assert!(asr.dump_dir.is_none());
            },
        );
    }

    #[test]
    fn leading_silence_is_environment_overridable_and_clamped() {
        temp_env::with_vars([("STT_LEADING_SILENCE_MS", Some("350"))], || {
            let asr = AsrConfig::from_config(&Config::from_env().unwrap()).unwrap();
            assert_eq!(asr.leading_silence_ms, 350);
        });
        temp_env::with_vars([("STT_LEADING_SILENCE_MS", Some("99999"))], || {
            let asr = AsrConfig::from_config(&Config::from_env().unwrap()).unwrap();
            assert_eq!(asr.leading_silence_ms, 2_000);
        });
    }

    #[test]
    fn upload_tail_cap_is_optional_and_bounded() {
        let mut config = Config::from_env().unwrap();
        config.stt_upload_max_tail_ms = None;
        let asr = AsrConfig::from_config(&config).unwrap();
        assert_eq!(asr.upload_max_tail_ms, None);
        config.stt_upload_max_tail_ms = Some(300);
        let asr = AsrConfig::from_config(&config).unwrap();
        assert_eq!(asr.upload_max_tail_ms, Some(300));
        config.stt_upload_max_tail_ms = Some(99_999);
        let asr = AsrConfig::from_config(&config).unwrap();
        assert_eq!(asr.upload_max_tail_ms, Some(5_000));
    }

    #[test]
    fn upload_normalization_and_dump_are_environment_overridable() {
        temp_env::with_vars(
            [
                ("STT_NORMALIZE_INPUT", Some("0")),
                ("STT_NORMALIZE_TARGET_PEAK", Some("0.7")),
                ("STT_NORMALIZE_BELOW", Some("0.2")),
                ("STT_NORMALIZE_MAX_GAIN", Some("64")),
                ("STT_DUMP_DIR", Some("/tmp/opencode/stt-dumps")),
            ],
            || {
                let asr = AsrConfig::from_config(&Config::from_env().unwrap()).unwrap();
                assert!(!asr.normalize_input);
                assert!((asr.input_target_peak - 0.7).abs() < f32::EPSILON);
                assert!((asr.input_normalize_below - 0.2).abs() < f32::EPSILON);
                assert!((asr.input_max_gain - 64.0).abs() < f32::EPSILON);
                assert_eq!(
                    asr.dump_dir.as_deref(),
                    Some(std::path::Path::new("/tmp/opencode/stt-dumps"))
                );
            },
        );
    }
}
