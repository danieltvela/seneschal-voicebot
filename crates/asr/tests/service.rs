//! Optional integration test against a live `nemotron-asr` service.
//!
//! Skipped unless a WAV fixture is supplied:
//!
//! ```bash
//! ASR_INTEGRATION_WAV=/path/to/es-sample.wav \
//!   cargo test -p asr --test service -- --ignored --nocapture
//! ```
//!
//! The fixture should be 16 kHz mono (or will be resampled) and contain one
//! short spoken utterance followed by enough silence for endpointing.

use std::time::Duration;

use asr::config::AsrConfig;
use asr::provider::NemotronAsrProvider;
use seneschal_core::audio::audio_transform::resample_nearest;
use seneschal_core::stt::{SpeechEvent, SttProvider};
use tokio::sync::mpsc;

const SAMPLES_PER_CHUNK: usize = 1_600; // 100 ms at 16 kHz
const ENDING_SILENCE_MS: u32 = 1_200;

/// Workspace root as seen from `crates/asr`.
fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("crates/asr has a workspace root")
        .to_path_buf()
}

/// Prefer the Silero model actually present in the workspace; empty means the
/// provider's explicit amplitude fallback, which still exercises the transport.
fn vad_model_path() -> String {
    let candidate = workspace_root().join("models/ggml-silero-v5.1.2.bin");
    if candidate.exists() {
        candidate.display().to_string()
    } else {
        std::env::var("VAD_MODEL").unwrap_or_default()
    }
}

fn read_mono_16k(path: &str) -> anyhow::Result<Vec<f32>> {
    let reader = hound::WavReader::open(path)?;
    let spec = reader.spec();
    let channels = usize::from(spec.channels.max(1));
    let source_rate = spec.sample_rate;
    let mut frames = Vec::new();
    for sample in reader.into_samples::<i16>() {
        frames.push(f32::from(sample?) / 32_768.0);
    }
    let mono: Vec<f32> = frames
        .chunks(channels)
        .map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
        .collect();
    Ok(resample_nearest(&mono, source_rate, 16_000))
}

#[tokio::test]
#[ignore = "live Nemotron service: set ASR_INTEGRATION_WAV (and optionally ASR_INTEGRATION_URL)"]
async fn stt_nemotron_service_completes_a_fixture_turn() {
    let Some(path) = std::env::var("ASR_INTEGRATION_WAV")
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        eprintln!("ASR_INTEGRATION_WAV not set; skipping");
        return;
    };
    let base_url = std::env::var("ASR_INTEGRATION_URL")
        .unwrap_or_else(|_| "http://localhost:8026".to_string());

    // Best-effort readiness: the ignored test should not fail merely because
    // the Docker profile is not running.
    let check = reqwest::Client::new()
        .get(format!("{}/ready", base_url.trim_end_matches('/')))
        .timeout(Duration::from_secs(2))
        .send()
        .await;
    if let Ok(response) = check {
        if !response.status().is_success() {
            eprintln!("ASR service returned {}", response.status());
            return;
        }
    } else {
        eprintln!("ASR service is not reachable at {base_url}; skipping");
        return;
    }

    let mut audio = read_mono_16k(&path).expect("valid WAV fixture");
    assert!(!audio.is_empty(), "fixture has no samples");
    audio.extend(std::iter::repeat_n(0.0, (ENDING_SILENCE_MS as usize) * 16));

    let config = AsrConfig {
        base_url,
        api_key: std::env::var("STT_API_KEY").unwrap_or_default(),
        model: std::env::var("STT_MODEL").unwrap_or_else(|_| "nemotron-3.5".to_string()),
        language: std::env::var("STT_LANGUAGE").unwrap_or_else(|_| "auto".to_string()),
        endpointing_ms: 300,
        connect_timeout: Duration::from_secs(5),
        http_timeout: Duration::from_secs(15),
        preroll_ms: asr::gate::DEFAULT_PREROLL_MS,
        hold_ms: asr::gate::DEFAULT_HOLD_MS,
        onset_peak: asr::gate::DEFAULT_ONSET_PEAK,
        onset_end_peak: asr::gate::DEFAULT_ONSET_END_PEAK,
        vad_model: vad_model_path(),
        probe_ms: 200,
        vad_start_threshold: 0.65,
        vad_end_threshold: 0.45,
        final_timeout_ms: asr::config::DEFAULT_FINAL_TIMEOUT_MS,
        keepalive_secs: 60,
        gate_enabled: true,
        eot_shadow_enabled: false,
        eot_shadow_path: String::new(),
        eot_model_path: String::new(),
        eot_model_sha256: String::new(),
        eot_shadow_cadence_ms: 100,
        eot_shadow_context_ms: 8_000,
        eot_shadow_queue: 16,
        eot_trace_path: String::new(),
    };

    let (event_tx, mut event_rx) = mpsc::channel(256);
    let mut provider = NemotronAsrProvider::new(config).unwrap();
    for chunk in audio.chunks(SAMPLES_PER_CHUNK) {
        provider.process_audio(chunk, &event_tx).await.unwrap();
    }

    let mut saw_partial = false;
    let mut legacy_partials = 0_u64;
    let mut final_text = String::new();
    while let Ok(Some(event)) = tokio::time::timeout(Duration::from_secs(20), event_rx.recv()).await
    {
        match event {
            SpeechEvent::Speech(partial) => {
                saw_partial = true;
                if partial.legacy_delta {
                    legacy_partials += 1;
                }
            }
            SpeechEvent::SpeechEnd { quality, .. } => {
                final_text = quality.text;
                break;
            }
            SpeechEvent::SpeechStart { .. } => {}
            SpeechEvent::Shadow(_) => {}
            SpeechEvent::SpeechAborted { reason, .. } => {
                eprintln!("Live Nemotron abort: {}", reason.label());
            }
        }
    }

    assert!(
        saw_partial,
        "the live service should emit at least one partial"
    );
    if legacy_partials > 0 {
        eprintln!(
            "WARNING: the running image lacks the non-final `transcript` snapshot \
             ({legacy_partials} legacy deltas); partial rewrite telemetry is degraded, \
             but finals are authoritative and unaffected"
        );
    }
    assert!(
        !final_text.trim().is_empty(),
        "endpointing should produce a non-empty final transcript"
    );
    eprintln!("Live Nemotron transcript: {final_text}");
}

/// Regression for the onset loss this transport had to work around: with a
/// continuously streamed session (no per-turn reset), roughly 20 s of leading
/// silence made the model drop the first words, and 21 s produced an empty
/// final. The client now resets the stream before every utterance and replays a
/// pre-roll, so the same phrase must keep its onset in every turn.
///
/// Run with `make test-stt-nemotron` (or
/// `ASR_INTEGRATION_WAV=... cargo test -p asr --test service -- --ignored --nocapture`).
#[tokio::test]
#[ignore = "live Nemotron service: set ASR_INTEGRATION_WAV (and optionally ASR_INTEGRATION_URL)"]
async fn stt_nemotron_onset_survives_repeated_turns_after_long_silences() {
    let Some(path) = std::env::var("ASR_INTEGRATION_WAV")
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        eprintln!("ASR_INTEGRATION_WAV not set; skipping");
        return;
    };
    let base_url = std::env::var("ASR_INTEGRATION_URL")
        .unwrap_or_else(|_| "http://localhost:8026".to_string());
    if reqwest::Client::new()
        .get(format!("{}/ready", base_url.trim_end_matches('/')))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map(|response| !response.status().is_success())
        .unwrap_or(true)
    {
        eprintln!("ASR service is not reachable at {base_url}; skipping");
        return;
    }

    let audio = read_mono_16k(&path).expect("valid WAV fixture");
    assert!(!audio.is_empty(), "fixture has no samples");

    let config = AsrConfig {
        base_url,
        api_key: std::env::var("STT_API_KEY").unwrap_or_default(),
        model: std::env::var("STT_MODEL").unwrap_or_else(|_| "nemotron-3.5".to_string()),
        language: std::env::var("STT_LANGUAGE").unwrap_or_else(|_| "auto".to_string()),
        endpointing_ms: 300,
        connect_timeout: Duration::from_secs(5),
        http_timeout: Duration::from_secs(15),
        preroll_ms: asr::gate::DEFAULT_PREROLL_MS,
        hold_ms: asr::gate::DEFAULT_HOLD_MS,
        onset_peak: asr::gate::DEFAULT_ONSET_PEAK,
        onset_end_peak: asr::gate::DEFAULT_ONSET_END_PEAK,
        vad_model: vad_model_path(),
        probe_ms: 200,
        vad_start_threshold: 0.65,
        vad_end_threshold: 0.45,
        final_timeout_ms: asr::config::DEFAULT_FINAL_TIMEOUT_MS,
        keepalive_secs: 60,
        gate_enabled: true,
        eot_shadow_enabled: false,
        eot_shadow_path: String::new(),
        eot_model_path: String::new(),
        eot_model_sha256: String::new(),
        eot_shadow_cadence_ms: 100,
        eot_shadow_context_ms: 8_000,
        eot_shadow_queue: 16,
        eot_trace_path: String::new(),
    };

    let (event_tx, mut event_rx) = mpsc::channel(256);
    let mut provider = NemotronAsrProvider::new(config).unwrap();

    let silence = vec![0.0f32; SAMPLES_PER_CHUNK];
    let mut turns = Vec::new();
    for turn in 1..=3 {
        // 20 s of idle silence: the gate must withhold it, so the service sees
        // a fresh stream for the utterance that follows.
        for _ in 0..200 {
            provider.process_audio(&silence, &event_tx).await.unwrap();
        }
        for chunk in audio.chunks(SAMPLES_PER_CHUNK) {
            provider.process_audio(chunk, &event_tx).await.unwrap();
        }
        // Trailing silence so the service can endpoint.
        for _ in 0..20 {
            provider.process_audio(&silence, &event_tx).await.unwrap();
        }

        let mut text = String::new();
        while let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_secs(20), event_rx.recv()).await
        {
            if let SpeechEvent::SpeechEnd { quality, .. } = event {
                text = quality.text;
                break;
            }
        }
        eprintln!("[turn {turn}] {text:?}");
        assert!(
            !text.trim().is_empty(),
            "turn {turn}: the service produced no final transcript"
        );
        turns.push(text);
    }

    // The fixture is a question about the time; every turn must keep its onset.
    for (index, text) in turns.iter().enumerate() {
        let lower = text.to_lowercase();
        assert!(
            lower.contains("hora"),
            "turn {}: the utterance onset was lost after long silences: {text:?}",
            index + 1
        );
    }
}

/// Commit-based EOU regression: a short pause inside one utterance must not
/// lose either phrase. The client commits after its local hold window, so the
/// final covers the complete audio (both phrases).
#[tokio::test]
#[ignore = "live Nemotron service: uses tests/fixtures human recordings"]
async fn stt_nemotron_commit_preserves_both_phrases() {
    let base_url = std::env::var("ASR_INTEGRATION_URL")
        .unwrap_or_else(|_| "http://localhost:8026".to_string());
    if reqwest::Client::new()
        .get(format!("{}/ready", base_url.trim_end_matches('/')))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map(|response| !response.status().is_success())
        .unwrap_or(true)
    {
        eprintln!("ASR service is not reachable at {base_url}; skipping");
        return;
    }

    let first = workspace_root().join("tests/fixtures/es_short_greeting.wav");
    let second = workspace_root().join("tests/fixtures/es_short_numbers.wav");
    if !first.exists() || !second.exists() {
        eprintln!("human fixtures are missing; skipping");
        return;
    }

    let mut audio = read_mono_16k(first.to_str().unwrap()).expect("first fixture");
    audio.extend(std::iter::repeat_n(0.0, 16_000 * 600 / 1000));
    audio.extend(read_mono_16k(second.to_str().unwrap()).expect("second fixture"));
    audio.extend(std::iter::repeat_n(0.0, 16_000 * 1_500 / 1000));

    let config = AsrConfig {
        base_url,
        api_key: std::env::var("STT_API_KEY").unwrap_or_default(),
        model: std::env::var("STT_MODEL").unwrap_or_else(|_| "nemotron-3.5".to_string()),
        language: "es".to_string(),
        endpointing_ms: 500,
        connect_timeout: Duration::from_secs(5),
        http_timeout: Duration::from_secs(15),
        preroll_ms: asr::gate::DEFAULT_PREROLL_MS,
        hold_ms: asr::gate::DEFAULT_HOLD_MS,
        onset_peak: asr::gate::DEFAULT_ONSET_PEAK,
        onset_end_peak: asr::gate::DEFAULT_ONSET_END_PEAK,
        vad_model: vad_model_path(),
        probe_ms: 200,
        vad_start_threshold: 0.65,
        vad_end_threshold: 0.45,
        final_timeout_ms: asr::config::DEFAULT_FINAL_TIMEOUT_MS,
        keepalive_secs: 60,
        gate_enabled: true,
        eot_shadow_enabled: false,
        eot_shadow_path: String::new(),
        eot_model_path: String::new(),
        eot_model_sha256: String::new(),
        eot_shadow_cadence_ms: 100,
        eot_shadow_context_ms: 8_000,
        eot_shadow_queue: 16,
        eot_trace_path: String::new(),
    };

    let (event_tx, mut event_rx) = mpsc::channel(256);
    let mut provider = NemotronAsrProvider::new(config).unwrap();
    for chunk in audio.chunks(SAMPLES_PER_CHUNK) {
        provider.process_audio(chunk, &event_tx).await.unwrap();
    }

    let mut final_text = String::new();
    // The local hold may split the utterance at the pause; every authoritative
    // final is still user speech. Collect them all (the pipeline delivers each
    // one exactly once) and assert the union covers both phrases.
    loop {
        match tokio::time::timeout(Duration::from_secs(10), event_rx.recv()).await {
            Ok(Some(SpeechEvent::SpeechEnd { quality, .. })) => {
                final_text.push(' ');
                final_text.push_str(&quality.text);
                if final_text.to_lowercase().contains("diez") {
                    break;
                }
            }
            Ok(Some(SpeechEvent::SpeechAborted { reason, .. })) => {
                panic!("commit final aborted: {}", reason.label());
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => break,
        }
    }

    let lower = final_text.to_lowercase();
    assert!(
        lower.contains("hola"),
        "the first phrase was lost: {final_text:?}"
    );
    assert!(
        lower.contains("diez"),
        "the second phrase was lost: {final_text:?}"
    );
}
