//! Optional integration tests against a live `nemotron-asr` REST service.
//!
//! Skipped unless a WAV fixture is supplied:
//!
//! ```bash
//! ASR_INTEGRATION_WAV=/path/to/es-sample.wav \
//!   cargo test -p asr --test service -- --ignored --nocapture
//! ```

use std::time::Duration;

use asr::config::AsrConfig;
use asr::runtime::NemotronRuntimeProvider;
use seneschal_core::audio::audio_transform::resample_nearest;
use seneschal_core::stt::{SpeechEvent, SttProvider};
use tokio::sync::mpsc;

const SAMPLES_PER_CHUNK: usize = 1_600; // 100 ms at 16 kHz
const ENDING_SILENCE_MS: u32 = 1_500;

fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(std::path::Path::parent)
        .expect("crates/asr has a workspace root")
        .to_path_buf()
}

fn vad_model_path() -> String {
    let candidate = workspace_root().join("models/ggml-silero-v5.1.2.bin");
    if candidate.exists() {
        candidate.display().to_string()
    } else {
        std::env::var("VAD_MODEL").unwrap_or_default()
    }
}

fn read_mono_16k(path: &str) -> anyhow::Result<Vec<f32>> {
    let path = std::path::Path::new(path);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace_root().join(path)
    };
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

fn config(base_url: String, language: &str) -> AsrConfig {
    AsrConfig {
        base_url,
        api_key: std::env::var("STT_API_KEY").unwrap_or_default(),
        model: std::env::var("STT_MODEL").unwrap_or_else(|_| "nemotron-3.5".to_string()),
        language: language.to_string(),
        connect_timeout: Duration::from_secs(5),
        http_timeout: Duration::from_secs(15),
        realtime_partials: false,
        preroll_ms: 300,
        hold_ms: 800,
        onset_peak: 0.02,
        onset_end_peak: 0.01,
        vad_model: vad_model_path(),
        probe_ms: 200,
        vad_start_threshold: 0.65,
        vad_end_threshold: 0.45,
        vad_confirm_probes: 2,
        normalize_input: true,
        input_target_peak: 0.5,
        input_normalize_below: 0.1,
        input_max_gain: 500.0,
        leading_silence_ms: 200,
        upload_max_tail_ms: None,
        dump_dir: None,
    }
}

async fn service_ready(base_url: &str) -> bool {
    reqwest::Client::new()
        .get(format!("{}/ready", base_url.trim_end_matches('/')))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map(|response| response.status().is_success())
        .unwrap_or(false)
}

async fn collect_final_text(
    rx: &mut mpsc::Receiver<SpeechEvent>,
    timeout: Duration,
) -> anyhow::Result<String> {
    let mut text = String::new();
    loop {
        let event = tokio::time::timeout(timeout, rx.recv())
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for a final transcript"))?
            .ok_or_else(|| anyhow::anyhow!("STT event channel closed"))?;
        match event {
            SpeechEvent::SpeechStart { .. }
            | SpeechEvent::UtteranceReady { .. }
            | SpeechEvent::EotCandidate { .. }
            | SpeechEvent::Speech(_)
            | SpeechEvent::Shadow(_) => {}
            SpeechEvent::SpeechEnd { quality, .. } => {
                if !text.is_empty() {
                    text.push(' ');
                }
                text.push_str(quality.text.trim());
                return Ok(text);
            }
            SpeechEvent::SpeechAborted { reason, .. } => {
                anyhow::bail!("ASR aborted: {}", reason.label());
            }
        }
    }
}

/// Collect every authoritative final until the service has been quiet for a
/// short bounded window. A pause inside the fixture may legitimately produce
/// more than one acoustic segment; both must survive.
async fn collect_all_final_text(rx: &mut mpsc::Receiver<SpeechEvent>) -> anyhow::Result<String> {
    let mut text = String::new();
    let mut saw_final = false;
    loop {
        let timeout = if saw_final {
            Duration::from_secs(3)
        } else {
            Duration::from_secs(20)
        };
        let event = match tokio::time::timeout(timeout, rx.recv()).await {
            Ok(Some(event)) => event,
            Ok(None) => break,
            Err(_) if saw_final => break,
            Err(_) => anyhow::bail!("timed out waiting for the first final transcript"),
        };
        match event {
            SpeechEvent::SpeechStart { .. }
            | SpeechEvent::UtteranceReady { .. }
            | SpeechEvent::EotCandidate { .. }
            | SpeechEvent::Speech(_)
            | SpeechEvent::Shadow(_) => {}
            SpeechEvent::SpeechEnd { quality, .. } => {
                if !quality.text.trim().is_empty() {
                    if !text.is_empty() {
                        text.push(' ');
                    }
                    text.push_str(quality.text.trim());
                    saw_final = true;
                }
            }
            SpeechEvent::SpeechAborted { reason, .. } => {
                anyhow::bail!("ASR aborted: {}", reason.label());
            }
        }
    }
    if !saw_final {
        anyhow::bail!("no final transcript");
    }
    Ok(text)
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
    if !service_ready(&base_url).await {
        eprintln!("ASR service is not reachable at {base_url}; skipping");
        return;
    }

    let mut audio = read_mono_16k(&path).expect("valid WAV fixture");
    assert!(!audio.is_empty(), "fixture has no samples");
    audio.extend(std::iter::repeat_n(0.0, (ENDING_SILENCE_MS as usize) * 16));

    let (event_tx, mut event_rx) = mpsc::channel(256);
    let mut provider = NemotronRuntimeProvider::new(config(base_url, "auto")).unwrap();
    for chunk in audio.chunks(SAMPLES_PER_CHUNK) {
        provider
            .process_audio(chunk, &event_tx)
            .await
            .expect("process audio");
    }

    let text = collect_final_text(&mut event_rx, Duration::from_secs(20))
        .await
        .expect("final transcript");
    assert!(!text.trim().is_empty(), "empty final transcript");
    eprintln!("Live Nemotron transcript: {text}");
}

/// The per-utterance REST request has no shared encoder state, so leading
/// silence cannot make the next turn lose its onset.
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
    if !service_ready(&base_url).await {
        eprintln!("ASR service is not reachable at {base_url}; skipping");
        return;
    }

    let audio = read_mono_16k(&path).expect("valid WAV fixture");
    assert!(!audio.is_empty(), "fixture has no samples");
    let (event_tx, mut event_rx) = mpsc::channel(256);
    let mut provider = NemotronRuntimeProvider::new(config(base_url, "auto")).unwrap();
    let silence = vec![0.0f32; SAMPLES_PER_CHUNK];

    let mut turns = Vec::new();
    for turn in 1..=3 {
        for _ in 0..200 {
            provider
                .process_audio(&silence, &event_tx)
                .await
                .expect("silence");
        }
        for chunk in audio.chunks(SAMPLES_PER_CHUNK) {
            provider
                .process_audio(chunk, &event_tx)
                .await
                .expect("speech");
        }
        for _ in 0..20 {
            provider
                .process_audio(&silence, &event_tx)
                .await
                .expect("trailing silence");
        }

        let text = collect_final_text(&mut event_rx, Duration::from_secs(20))
            .await
            .expect("final transcript");
        eprintln!("[turn {turn}] {text:?}");
        assert!(
            !text.trim().is_empty(),
            "turn {turn}: the service produced no final transcript"
        );
        turns.push(text);
    }

    for (index, text) in turns.iter().enumerate() {
        assert!(
            text.to_lowercase().contains("hora"),
            "turn {}: the utterance onset was lost after long silences: {text:?}",
            index + 1
        );
    }
}

/// A short intra-utterance pause must not lose either phrase. The shared VAD
/// keeps it as one segment, so the single request covers both phrases.
#[tokio::test]
#[ignore = "live Nemotron service: uses tests/fixtures human recordings"]
async fn stt_nemotron_pause_preserves_both_phrases() {
    let base_url = std::env::var("ASR_INTEGRATION_URL")
        .unwrap_or_else(|_| "http://localhost:8026".to_string());
    if !service_ready(&base_url).await {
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

    let (event_tx, mut event_rx) = mpsc::channel(256);
    let mut provider = NemotronRuntimeProvider::new(config(base_url, "es")).unwrap();
    for chunk in audio.chunks(SAMPLES_PER_CHUNK) {
        provider
            .process_audio(chunk, &event_tx)
            .await
            .expect("process audio");
    }

    let text = collect_all_final_text(&mut event_rx)
        .await
        .expect("final transcripts");
    let lower = text.to_lowercase();
    assert!(
        lower.contains("hola"),
        "the first phrase was lost: {text:?}"
    );
    assert!(
        lower.contains("diez"),
        "the second phrase was lost: {text:?}"
    );
}
