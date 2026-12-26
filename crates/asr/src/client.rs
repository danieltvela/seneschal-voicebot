//! One-shot HTTP client for the Nemotron ASR service.
//!
//! The runtime pipeline owns utterance segmentation and sends one complete WAV
//! per request. A fresh request has no shared encoder/decoder state, so there is
//! no stream reset to perform and no transcript from a previous utterance can
//! leak into the next one.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use reqwest::Client;
use seneschal_core::stt::TranscriptionQuality;
use seneschal_core::stt::wav::encode_pcm16_mono_16k;
use tracing::{debug, info, warn};

use crate::config::AsrConfig;

/// HTTP client used by both the runtime worker and the one-shot diagnostics
/// path. Cloning it is cheap; the underlying connection pool is shared.
#[derive(Clone)]
pub struct NemotronClient {
    cfg: AsrConfig,
    client: Client,
    /// Monotonic suffix for `STT_DUMP_DIR` files.
    dump_seq: Arc<AtomicU64>,
}

impl NemotronClient {
    pub fn new(cfg: AsrConfig) -> Result<Self> {
        let client = Client::builder()
            .connect_timeout(cfg.connect_timeout)
            .timeout(cfg.http_timeout)
            .build()
            .context("failed to build the Nemotron ASR HTTP client")?;
        Ok(Self {
            cfg,
            client,
            dump_seq: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn config(&self) -> &AsrConfig {
        &self.cfg
    }

    /// Best-effort startup check (`/ready` + `/v1/models`).
    pub async fn verify_server(&self) -> Result<()> {
        let base = self.cfg.base_url.trim_end_matches('/');
        let ready_url = format!("{base}/ready");
        let mut ready = self.client.get(&ready_url);
        if !self.cfg.api_key.is_empty() {
            ready = ready.bearer_auth(&self.cfg.api_key);
        }
        let response = ready.send().await.map_err(map_reqwest)?;
        let status = response.status();
        let body = response.bytes().await.map_err(map_reqwest)?;
        if !status.is_success() {
            anyhow::bail!(
                "HTTP {} from {ready_url}: {}",
                status.as_u16(),
                extract_error_message(&body)
            );
        }

        let models_url = format!("{base}/v1/models");
        let mut models_request = self.client.get(&models_url);
        if !self.cfg.api_key.is_empty() {
            models_request = models_request.bearer_auth(&self.cfg.api_key);
        }
        let models_response = models_request.send().await.map_err(map_reqwest)?;
        let models_status = models_response.status();
        let models_body = models_response.bytes().await.map_err(map_reqwest)?;
        if !models_status.is_success() {
            warn!(
                target: "asr",
                "Model inventory check failed (HTTP {}); continuing with '{}'",
                models_status.as_u16(),
                self.cfg.model
            );
            return Ok(());
        }

        let models: serde_json::Value =
            serde_json::from_slice(&models_body).context("malformed /v1/models response")?;
        let entries = models.get("data").and_then(serde_json::Value::as_array);
        match entries.and_then(|list| {
            list.iter().find(|entry| {
                entry.get("id").and_then(serde_json::Value::as_str) == Some(self.cfg.model.as_str())
            })
        }) {
            Some(entry) => {
                if entry.get("streaming").and_then(serde_json::Value::as_bool) == Some(false) {
                    warn!(
                        target: "asr",
                        "Model '{}' reports streaming=false; one-shot HTTP transcription is still supported",
                        self.cfg.model
                    );
                } else {
                    info!(
                        target: "asr",
                        "Nemotron ASR model '{}' available at {}",
                        self.cfg.model,
                        self.cfg.base_url
                    );
                }
            }
            None => {
                let available = entries
                    .map(|list| {
                        list.iter()
                            .filter_map(|entry| entry.get("id").and_then(serde_json::Value::as_str))
                            .take(10)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                warn!(
                    target: "asr",
                    "Model '{}' not listed by {} (available: {}). Requests may fail.",
                    self.cfg.model,
                    self.cfg.base_url,
                    if available.is_empty() {
                        "<none>"
                    } else {
                        &available
                    }
                );
            }
        }
        Ok(())
    }

    /// Transcribe one complete utterance.
    pub async fn transcribe(&self, audio: &[f32]) -> Result<TranscriptionQuality> {
        self.transcribe_with_tail(audio, 0).await
    }

    /// Transcribe one utterance, optionally bounding the trailing silence sent
    /// to the service. The original PCM remains owned by the runtime and is
    /// never modified.
    pub async fn transcribe_with_tail(
        &self,
        audio: &[f32],
        trailing_silence: usize,
    ) -> Result<TranscriptionQuality> {
        if audio.is_empty() {
            return Ok(TranscriptionQuality::empty());
        }
        let upload = trim_upload_tail(audio, trailing_silence, self.cfg.upload_max_tail_ms);
        let (samples, peak, gain) = prepare_upload(&upload, &self.cfg);
        debug!(
            target: "asr",
            samples = audio.len(),
            upload_samples = samples.len(),
            trailing_silence,
            upload_max_tail_ms = self.cfg.upload_max_tail_ms,
            peak = f64::from(peak),
            gain = f64::from(gain),
            leading_silence_ms = self.cfg.leading_silence_ms,
            "STT utterance prepared for upload"
        );
        let samples = with_leading_silence(samples, self.cfg.leading_silence_ms);
        let wav = encode_pcm16_mono_16k(&samples);
        self.maybe_dump(&wav).await;
        let quality = transcribe_remote(&self.client, &self.cfg, &wav).await?;
        if quality.text.trim().is_empty() {
            self.dump_empty(&wav).await;
        }
        Ok(quality)
    }

    /// Blocking form for the existing `SttProvider::transcribe_complete` and
    /// the microphone diagnostic. The runtime voice path uses [`Self::transcribe`]
    /// from the async worker instead.
    pub fn transcribe_blocking(&self, audio: &[f32]) -> Result<TranscriptionQuality> {
        if audio.is_empty() {
            return Ok(TranscriptionQuality::empty());
        }
        let client = self.client.clone();
        let cfg = self.cfg.clone();
        let (samples, peak, gain) = prepare_upload(audio, &self.cfg);
        debug!(
            target: "asr",
            samples = audio.len(),
            peak = f64::from(peak),
            gain = f64::from(gain),
            leading_silence_ms = self.cfg.leading_silence_ms,
            "STT utterance prepared for upload (blocking)"
        );
        let samples = with_leading_silence(samples, self.cfg.leading_silence_ms);
        let wav = encode_pcm16_mono_16k(&samples);
        self.maybe_dump_blocking(&wav);
        let result = thread::scope(|scope| {
            scope
                .spawn(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .context("failed to build the one-shot transcription runtime")?;
                    runtime.block_on(transcribe_remote(&client, &cfg, &wav))
                })
                .join()
                .map_err(|_| anyhow!("remote Nemotron transcription thread panicked"))?
        })?;
        if result.text.trim().is_empty() {
            self.dump_empty_blocking(&wav);
        }
        Ok(result)
    }

    /// Write the exact upload WAV when `STT_DUMP_DIR` is configured.
    async fn maybe_dump(&self, wav: &[u8]) {
        let Some(dir) = &self.cfg.dump_dir else {
            return;
        };
        let path = dump_path(dir, &self.dump_seq);
        if let Err(error) = tokio::fs::create_dir_all(dir).await {
            warn!(target: "asr", "Could not create STT_DUMP_DIR {}: {error}", dir.display());
            return;
        }
        match tokio::fs::write(&path, wav).await {
            Ok(()) => debug!(target: "asr", path = %path.display(), "STT utterance dumped"),
            Err(error) => {
                warn!(target: "asr", "Could not dump utterance to {}: {error}", path.display())
            }
        }
    }

    fn maybe_dump_blocking(&self, wav: &[u8]) {
        let Some(dir) = &self.cfg.dump_dir else {
            return;
        };
        let path = dump_path(dir, &self.dump_seq);
        if let Err(error) = std::fs::create_dir_all(dir) {
            warn!(target: "asr", "Could not create STT_DUMP_DIR {}: {error}", dir.display());
            return;
        }
        match std::fs::write(&path, wav) {
            Ok(()) => debug!(target: "asr", path = %path.display(), "STT utterance dumped"),
            Err(error) => {
                warn!(target: "asr", "Could not dump utterance to {}: {error}", path.display())
            }
        }
    }

    /// Keep the upload whenever the service returns no text. This is the only
    /// reliable way to diagnose a misrecognition after the fact; the dump is
    /// skipped when `STT_DUMP_DIR` already saved every upload.
    async fn dump_empty(&self, wav: &[u8]) {
        if self.cfg.dump_dir.is_some() {
            return;
        }
        let dir = empty_dump_dir();
        let path = dump_path(&dir, &self.dump_seq);
        if let Err(error) = tokio::fs::create_dir_all(&dir).await {
            warn!(target: "asr", "Could not create {}: {error}", dir.display());
            return;
        }
        match tokio::fs::write(&path, wav).await {
            Ok(()) => warn!(
                target: "asr",
                path = %path.display(),
                "STT returned an empty transcript; upload dumped for diagnosis"
            ),
            Err(error) => {
                warn!(target: "asr", "Could not dump empty upload to {}: {error}", path.display())
            }
        }
    }

    fn dump_empty_blocking(&self, wav: &[u8]) {
        if self.cfg.dump_dir.is_some() {
            return;
        }
        let dir = empty_dump_dir();
        let path = dump_path(&dir, &self.dump_seq);
        if let Err(error) = std::fs::create_dir_all(&dir) {
            warn!(target: "asr", "Could not create {}: {error}", dir.display());
            return;
        }
        match std::fs::write(&path, wav) {
            Ok(()) => warn!(
                target: "asr",
                path = %path.display(),
                "STT returned an empty transcript; upload dumped for diagnosis"
            ),
            Err(error) => {
                warn!(target: "asr", "Could not dump empty upload to {}: {error}", path.display())
            }
        }
    }
}

fn empty_dump_dir() -> std::path::PathBuf {
    std::env::var_os("STT_EMPTY_DUMP_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("seneschal-stt-empty"))
}

/// Apply the configured peak normalization to one utterance.
///
/// The VAD already normalizes its own probe (see `vad_input_gain`), but the
/// PCM handed to the recognizer used to be uploaded untouched: a capture
/// 20–40 dB below full scale reached the model at -50…-60 dBFS and lost
/// words. Returns the samples plus the measured peak and applied gain for
/// logging/diagnostics. Loud captures are borrowed and left untouched.
/// Keep only the configured amount of the trailing silence in the upload.
/// Spoken audio, pre-roll and the leading alignment pad are untouched.
fn trim_upload_tail<'a>(
    audio: &'a [f32],
    trailing_silence: usize,
    max_tail_ms: Option<usize>,
) -> Cow<'a, [f32]> {
    let Some(max_tail_ms) = max_tail_ms else {
        return Cow::Borrowed(audio);
    };
    let trailing = trailing_silence.min(audio.len());
    let keep = max_tail_ms.saturating_mul(16).min(trailing);
    let end = audio.len() - trailing + keep;
    if end >= audio.len() {
        Cow::Borrowed(audio)
    } else {
        Cow::Owned(audio[..end].to_vec())
    }
}

fn prepare_upload<'a>(audio: &'a [f32], cfg: &AsrConfig) -> (Cow<'a, [f32]>, f32, f32) {
    let peak = audio
        .iter()
        .fold(0.0f32, |max, sample| max.max(sample.abs()));
    if !cfg.normalize_input || peak >= cfg.input_normalize_below || peak <= f32::EPSILON {
        return (Cow::Borrowed(audio), peak, 1.0);
    }
    let gain = (cfg.input_target_peak / peak).min(cfg.input_max_gain);
    if gain <= 1.0 {
        return (Cow::Borrowed(audio), peak, 1.0);
    }
    let scaled = audio
        .iter()
        .map(|sample| (sample * gain).clamp(-1.0, 1.0))
        .collect();
    (Cow::Owned(scaled), peak, gain)
}

/// Prepend digital silence before the utterance. An abrupt onset leaves the
/// recognizer's encoder without boundary context, which garbles or drops the
/// first word; a short clean pad fixes the alignment.
fn with_leading_silence<'a>(samples: Cow<'a, [f32]>, ms: usize) -> Cow<'a, [f32]> {
    let pad = ms.saturating_mul(16); // 16 samples per millisecond at 16 kHz
    if pad == 0 {
        return samples;
    }
    let mut padded = Vec::with_capacity(pad + samples.len());
    padded.extend(std::iter::repeat_n(0.0f32, pad));
    padded.extend_from_slice(&samples);
    Cow::Owned(padded)
}

fn dump_path(dir: &std::path::Path, seq: &AtomicU64) -> std::path::PathBuf {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default();
    dir.join(format!(
        "stt-{millis:013}-{:06}.wav",
        seq.fetch_add(1, Ordering::Relaxed)
    ))
}

async fn transcribe_remote(
    client: &Client,
    cfg: &AsrConfig,
    wav: &[u8],
) -> Result<TranscriptionQuality> {
    let part = reqwest::multipart::Part::bytes(wav.to_vec())
        .file_name("audio.wav")
        .mime_str("audio/wav")
        .context("invalid WAV content type")?;
    let mut form = reqwest::multipart::Form::new()
        .text("model", cfg.model.clone())
        .text("response_format", "json")
        .text("automatic_punctuation", "true")
        .part("file", part);
    if !cfg.language.is_empty() {
        form = form.text("language", cfg.language.clone());
    }

    let url = format!(
        "{}/v1/audio/transcriptions",
        cfg.base_url.trim_end_matches('/')
    );
    let mut request = client.post(&url).multipart(form);
    if !cfg.api_key.is_empty() {
        request = request.bearer_auth(&cfg.api_key);
    }
    let response = request.send().await.map_err(map_reqwest)?;
    let status = response.status();
    let body = response.bytes().await.map_err(map_reqwest)?;
    if !status.is_success() {
        anyhow::bail!(
            "HTTP {} from {url}: {}",
            status.as_u16(),
            extract_error_message(&body)
        );
    }

    let parsed: serde_json::Value =
        serde_json::from_slice(&body).context("malformed transcription response")?;
    let text = parsed
        .get("text")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_string();
    Ok(TranscriptionQuality {
        text,
        no_speech_prob: 0.0,
        avg_logprob: 0.0,
        compression_ratio: 0.0,
    })
}

fn extract_error_message(body: &[u8]) -> String {
    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) {
        if let Some(message) = value
            .get("error")
            .and_then(|error| error.get("message"))
            .and_then(serde_json::Value::as_str)
        {
            return message.to_string();
        }
        if let Some(message) = value.get("detail").and_then(serde_json::Value::as_str) {
            return message.to_string();
        }
    }
    let raw = String::from_utf8_lossy(body).trim().to_string();
    if raw.is_empty() {
        "<no body>".to_string()
    } else {
        raw
    }
}

fn map_reqwest(error: reqwest::Error) -> anyhow::Error {
    if error.is_timeout() {
        anyhow!("Nemotron ASR request timed out: {error}")
    } else if error.is_connect() {
        anyhow!("could not connect to the Nemotron ASR service: {error}")
    } else if error.is_decode() {
        anyhow!("could not decode the Nemotron ASR response: {error}")
    } else {
        anyhow!("Nemotron ASR request failed: {error}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        DEFAULT_HOLD_MS, DEFAULT_ONSET_END_PEAK, DEFAULT_ONSET_PEAK, DEFAULT_PREROLL_MS,
    };
    use std::time::Duration;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn cfg(base_url: String) -> AsrConfig {
        AsrConfig {
            base_url,
            api_key: String::new(),
            model: "nemotron-3.5".to_string(),
            language: "es".to_string(),
            connect_timeout: Duration::from_secs(2),
            http_timeout: Duration::from_secs(2),
            realtime_partials: false,
            preroll_ms: DEFAULT_PREROLL_MS,
            hold_ms: DEFAULT_HOLD_MS,
            onset_peak: DEFAULT_ONSET_PEAK,
            onset_end_peak: DEFAULT_ONSET_END_PEAK,
            vad_model: String::new(),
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

    fn peak(samples: &[f32]) -> f32 {
        samples
            .iter()
            .fold(0.0f32, |max, sample| max.max(sample.abs()))
    }

    #[test]
    fn quiet_utterance_is_scaled_to_the_target_peak() {
        let audio = vec![0.001f32, -0.001, 0.0005];
        let (samples, measured_peak, gain) = prepare_upload(&audio, &cfg("http://unused".into()));
        assert!((measured_peak - 0.001).abs() < 1e-6);
        assert!((gain - 500.0).abs() < 1e-3);
        // Capped at 500×: 0.001 × 500 = 0.5.
        assert!((peak(&samples) - 0.5).abs() < 1e-3);
    }

    #[test]
    fn normal_level_utterance_is_untouched() {
        let audio = vec![0.2f32, -0.3, 0.1];
        let (samples, measured_peak, gain) = prepare_upload(&audio, &cfg("http://unused".into()));
        assert!((measured_peak - 0.3).abs() < 1e-6);
        assert_eq!(gain, 1.0);
        assert!(matches!(samples, Cow::Borrowed(_)));
        assert_eq!(&samples[..], &audio[..]);
    }

    #[test]
    fn digital_silence_is_never_amplified() {
        let audio = vec![0.0f32; 1_600];
        let (samples, _, gain) = prepare_upload(&audio, &cfg("http://unused".into()));
        assert_eq!(gain, 1.0);
        assert!(matches!(samples, Cow::Borrowed(_)));
    }

    #[test]
    fn normalization_can_be_disabled() {
        let mut config = cfg("http://unused".into());
        config.normalize_input = false;
        let audio = vec![0.001f32; 1_600];
        let (samples, _, gain) = prepare_upload(&audio, &config);
        assert_eq!(gain, 1.0);
        assert!(matches!(samples, Cow::Borrowed(_)));
    }

    #[test]
    fn leading_silence_is_prepended() {
        let audio = vec![0.2f32; 160];
        let padded = with_leading_silence(Cow::Borrowed(&audio), 200);
        assert_eq!(padded.len(), 160 + 200 * 16);
        assert!(padded[..3_200].iter().all(|sample| *sample == 0.0));
        assert_eq!(&padded[3_200..], &audio[..]);
    }

    #[test]
    fn upload_tail_cap_keeps_spoken_audio_and_configured_silence() {
        let mut audio = vec![0.2f32; 16 * 1_000]; // 1 s "speech"
        audio.extend(std::iter::repeat_n(0.0f32, 16 * 800)); // 800 ms tail
        let trimmed = trim_upload_tail(&audio, 16 * 800, Some(300));
        assert_eq!(trimmed.len(), 16 * 1_300);
        assert_eq!(&trimmed[..16 * 1_000], &audio[..16 * 1_000]);
        assert!(trimmed[16 * 1_000..].iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn upload_tail_cap_is_optional_and_never_extends_audio() {
        let audio = vec![0.2f32; 1_600];
        assert!(matches!(
            trim_upload_tail(&audio, 800, None),
            Cow::Borrowed(_)
        ));
        let capped = trim_upload_tail(&audio, 100, Some(5_000));
        assert_eq!(capped.len(), audio.len(), "a large cap must not extend");
        assert!(matches!(capped, Cow::Borrowed(_)));
    }

    #[test]
    fn zero_leading_silence_borrows_the_original() {
        let audio = vec![0.2f32; 160];
        let unchanged = with_leading_silence(Cow::Borrowed(&audio), 0);
        assert!(matches!(unchanged, Cow::Borrowed(_)));
        assert_eq!(&unchanged[..], &audio[..]);
    }

    #[test]
    fn gain_is_capped_and_clips_safely() {
        let mut config = cfg("http://unused".into());
        config.input_max_gain = 64.0;
        let audio = vec![0.0001f32, -0.0001];
        let (samples, _, gain) = prepare_upload(&audio, &config);
        assert!((gain - 64.0).abs() < 1e-6);
        assert!(samples.iter().all(|sample| sample.abs() <= 1.0));
    }

    #[test]
    fn empty_transcript_dumps_the_upload_for_diagnosis() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let server = runtime.block_on(MockServer::start());
        runtime.block_on(
            Mock::given(method("POST"))
                .and(path("/v1/audio/transcriptions"))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": ""})),
                )
                .mount(&server),
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        temp_env::with_vars([("STT_EMPTY_DUMP_DIR", Some(path.as_os_str()))], || {
            let client = NemotronClient::new(cfg(server.uri())).unwrap();
            let quality = runtime
                .block_on(client.transcribe(&[0.1f32; 1_600]))
                .unwrap();
            assert!(quality.text.is_empty());
        });

        let dumped: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(
            dumped.len(),
            1,
            "an empty transcript must leave exactly one diagnostic WAV"
        );
        let reader = hound::WavReader::open(&dumped[0]).unwrap();
        assert_eq!(reader.spec().sample_rate, 16_000);
    }

    #[tokio::test]
    async fn dump_dir_receives_the_exact_normalized_upload() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "hola"
            })))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let mut config = cfg(server.uri());
        config.dump_dir = Some(dir.path().to_path_buf());
        let client = NemotronClient::new(config).unwrap();
        let quiet = vec![0.001f32; 1_600];
        client.transcribe(&quiet).await.unwrap();

        let dumped: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(dumped.len(), 1, "one upload must produce one dump");
        let reader = hound::WavReader::open(&dumped[0]).unwrap();
        let spec = reader.spec();
        assert_eq!(spec.sample_rate, 16_000);
        assert_eq!(spec.channels, 1);
        let samples: Vec<f32> = reader
            .into_samples::<i16>()
            .map(|sample| f32::from(sample.unwrap()) / 32_768.0)
            .collect();
        assert!(
            (peak(&samples) - 0.5).abs() < 0.01,
            "dumped WAV must carry the normalized upload, peak={}",
            peak(&samples)
        );
    }

    #[tokio::test]
    async fn upload_tail_cap_changes_the_wav_not_the_owned_pcm() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"text": "hola"})),
            )
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let mut config = cfg(server.uri());
        config.dump_dir = Some(dir.path().to_path_buf());
        config.upload_max_tail_ms = Some(300);
        let client = NemotronClient::new(config).unwrap();
        let mut audio = vec![0.1f32; 16_000];
        audio.extend(std::iter::repeat_n(0.0f32, 12_800));
        let original_len = audio.len();
        client.transcribe_with_tail(&audio, 12_800).await.unwrap();
        assert_eq!(audio.len(), original_len, "the caller's PCM is immutable");

        let dumped: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(dumped.len(), 1);
        let reader = hound::WavReader::open(&dumped[0]).unwrap();
        assert_eq!(reader.spec().channels, 1);
        let samples = reader.len() as usize;
        assert_eq!(
            samples,
            16_000 + 16 * 300 + 16 * 200,
            "upload keeps 1 s speech, 300 ms tail and 200 ms leading pad"
        );
    }

    #[tokio::test]
    async fn posts_one_wav_and_returns_the_trimmed_text() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "text": "  hola, señor.  "
            })))
            .expect(1)
            .mount(&server)
            .await;

        let client = NemotronClient::new(cfg(server.uri())).unwrap();
        let quality = client.transcribe(&[0.0; 16_000]).await.unwrap();
        assert_eq!(quality.text, "hola, señor.");
    }

    #[tokio::test]
    async fn surfaces_http_errors_with_the_server_message() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(500).set_body_json(serde_json::json!({
                "error": {"message": "model overloaded"}
            })))
            .mount(&server)
            .await;

        let client = NemotronClient::new(cfg(server.uri())).unwrap();
        let error = client.transcribe(&[0.0; 1_600]).await.unwrap_err();
        assert!(error.to_string().contains("model overloaded"), "{error:#}");
    }

    #[tokio::test]
    async fn empty_audio_never_calls_the_service() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let client = NemotronClient::new(cfg(server.uri())).unwrap();
        let quality = client.transcribe(&[]).await.unwrap();
        assert!(quality.text.is_empty());
    }
}
