use anyhow::{Result, bail};
use async_trait::async_trait;
use tokio::sync::mpsc;

use seneschal_common::config::Config;

use super::SpeechEvent;
use super::no_speech_gate::TranscriptionQuality;
use super::streaming::LiveStreamConfig;
use super::whisper::{WhisperSTTVADConfig, WhisperSttProvider};

#[async_trait]
pub trait SttProvider: Send {
    fn provider_name(&self) -> &'static str;
    async fn process_audio(&mut self, audio: &[f32], tx: &mpsc::Sender<SpeechEvent>) -> Result<()>;
    fn transcribe_complete(&self, audio: &[f32]) -> Result<TranscriptionQuality>;

    /// Best-effort startup check that the configured backend is reachable
    /// (issue #17: "surface a bad URL/model early").
    ///
    /// Local backends accept the no-op default; remote backends override it.
    /// Callers should log and continue on failure, since an external service may
    /// still be starting.
    async fn verify_server(&mut self) -> Result<()> {
        Ok(())
    }

    /// Number of remote transcriptions currently in flight.
    ///
    /// Synchronous/local backends return 0 (their work happens inside
    /// `process_audio`). Used for observability and by test harnesses that need
    /// to wait for out-of-band results.
    fn inflight_transcriptions(&self) -> usize {
        0
    }

    /// Whether `process_audio` may return before all resulting speech events
    /// have been emitted.
    ///
    /// Legacy providers decode synchronously and expose events through
    /// `process_audio`; queue-backed providers return `true` so the runtime
    /// consumes their event channel independently of microphone chunks.
    fn events_are_async(&self) -> bool {
        false
    }
}

/// STT backend tokens compiled into this binary (issue #33). `nemotron` uses
/// the queue-backed REST runtime in `crates/asr`; `whisper` is always compiled
/// as the legacy local fallback.
pub fn supported_providers() -> Vec<&'static str> {
    #[allow(unused_mut)]
    let mut providers = vec!["nemotron", "whisper"];
    #[cfg(feature = "parakeet")]
    providers.push("parakeet");
    #[cfg(feature = "speech")]
    providers.push("speech");
    #[cfg(feature = "openai-stt")]
    providers.push("openai");
    providers
}

pub fn create_provider(
    config: &Config,
    assignments: &seneschal_common::gpu::GpuAssignments,
) -> Result<Box<dyn SttProvider>> {
    let whisper_cfg = WhisperSTTVADConfig {
        whisper_model: config.whisper_model.clone(),
        vad_model: config.vad_model.clone(),
        language: config.language.clone(),
        silence_ms: config.vad_silence_ms,
        vad_start_threshold: config.vad_start_threshold,
        vad_end_threshold: config.vad_end_threshold,
        vad_confirm_probes: config.vad_confirm_probes,
        probe_ms: config.vad_probe_ms,
        preroll_ms: config.vad_preroll_ms,
        post_roll_ms: config.vad_post_roll_ms,
        live: LiveStreamConfig {
            enabled: config.stt_live_enabled,
            interval_ms: config.stt_live_interval_ms,
            window_ms: config.stt_live_window_ms,
        },
        vad_gpu: assignments.vad.index(),
        parakeet_gpu: assignments.parakeet.index(),
    };

    match config.stt_provider.to_lowercase().as_str() {
        "whisper" => {
            // Whisper uses the dedicated stt_language (issue #217): "auto" by
            // default enables auto-detection for code-switched phrases. The
            // shared whisper_cfg keeps config.language for parakeet/speech.
            let mut cfg = whisper_cfg;
            cfg.language = config.stt_language.clone();
            Ok(Box::new(WhisperSttProvider::new(cfg)?))
        }
        "parakeet" => {
            #[cfg(feature = "parakeet")]
            {
                let provider = super::parakeet::ParakeetSttProvider::new(
                    whisper_cfg,
                    config.parakeet_model_dir.as_deref(),
                )?;
                Ok(Box::new(provider))
            }

            #[cfg(not(feature = "parakeet"))]
            {
                bail!(
                    "STT_PROVIDER=parakeet requested but the 'parakeet' feature is not enabled. Rebuild with: cargo run --features parakeet"
                );
            }
        }
        "speech" => {
            #[cfg(feature = "speech")]
            {
                let provider =
                    super::speech_recognizer::SpeechRecognizerSttProvider::new(whisper_cfg)?;
                Ok(Box::new(provider))
            }

            #[cfg(not(feature = "speech"))]
            {
                bail!(
                    "STT_PROVIDER=speech requested but the 'speech' feature is not enabled. Rebuild with: cargo run --features speech"
                );
            }
        }
        "openai" => {
            #[cfg(feature = "openai-stt")]
            {
                let provider = super::openai::OpenAiSttProvider::new(
                    whisper_cfg,
                    super::openai::OpenAiSttConfig {
                        base_url: config.stt_url.clone(),
                        api_key: config.stt_api_key.clone(),
                        model: config.stt_model.clone(),
                        language: config.stt_language.clone(),
                        timeout_ms: config.stt_timeout_ms,
                    },
                )?;
                Ok(Box::new(provider))
            }

            #[cfg(not(feature = "openai-stt"))]
            {
                bail!(
                    "STT_PROVIDER=openai requested but the 'openai-stt' feature is not enabled. Rebuild with: cargo run --features openai-stt"
                );
            }
        }
        other => {
            bail!(
                "Invalid STT_PROVIDER '{other}'. Supported values: \
                 whisper (default, whisper.cpp + Silero VAD, no extra feature), \
                 parakeet (needs --features parakeet + PARAKEET_MODEL_DIR), \
                 speech (macOS SFSpeechRecognizer, needs --features speech), \
                 openai (OpenAI-compatible remote STT, needs --features openai-stt). \
                 Note: for TTS backends use TTS_PROVIDER (avspeech, kokoro, openai)."
            )
        }
    }
}
