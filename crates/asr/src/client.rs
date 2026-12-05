//! One-shot HTTP client for the Nemotron ASR service.
//!
//! The runtime pipeline owns utterance segmentation and sends one complete WAV
//! per request. A fresh request has no shared encoder/decoder state, so there is
//! no stream reset to perform and no transcript from a previous utterance can
//! leak into the next one.

use std::thread;

use anyhow::{Context, Result, anyhow};
use reqwest::Client;
use seneschal_core::stt::TranscriptionQuality;
use seneschal_core::stt::wav::encode_pcm16_mono_16k;
use tracing::{info, warn};

use crate::config::AsrConfig;

/// HTTP client used by both the runtime worker and the one-shot diagnostics
/// path. Cloning it is cheap; the underlying connection pool is shared.
#[derive(Clone)]
pub struct NemotronClient {
    cfg: AsrConfig,
    client: Client,
}

impl NemotronClient {
    pub fn new(cfg: AsrConfig) -> Result<Self> {
        let client = Client::builder()
            .connect_timeout(cfg.connect_timeout)
            .timeout(cfg.http_timeout)
            .build()
            .context("failed to build the Nemotron ASR HTTP client")?;
        Ok(Self { cfg, client })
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
        if audio.is_empty() {
            return Ok(TranscriptionQuality::empty());
        }
        let wav = encode_pcm16_mono_16k(audio);
        transcribe_remote(&self.client, &self.cfg, &wav).await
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
        let wav = encode_pcm16_mono_16k(audio);
        thread::scope(|scope| {
            scope
                .spawn(move || {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .context("failed to build the one-shot transcription runtime")?;
                    runtime.block_on(transcribe_remote(&client, &cfg, &wav))
                })
                .join()
                .map_err(|_| anyhow!("remote Nemotron transcription thread panicked"))?
        })
    }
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
            preroll_ms: DEFAULT_PREROLL_MS,
            hold_ms: DEFAULT_HOLD_MS,
            onset_peak: DEFAULT_ONSET_PEAK,
            onset_end_peak: DEFAULT_ONSET_END_PEAK,
            vad_model: String::new(),
            probe_ms: 200,
            vad_start_threshold: 0.65,
            vad_end_threshold: 0.45,
            vad_confirm_probes: 2,
        }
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
