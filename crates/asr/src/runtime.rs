//! Queue-backed Nemotron runtime.
//!
//! The audio path is deliberately split into three independent stages:
//!
//! ```text
//! captured PCM -> VAD -> utterances -> one REST request per utterance
//!                                      -> transcript results
//! ```
//!
//! Local VAD owns the acoustic boundaries. Each `SegmentReady` becomes an
//! [`Utterance`] with its complete PCM; the ASR worker processes those
//! utterances one at a time and emits a terminal result for each one. A new
//! onset never cancels the VAD, the worker or a queued utterance.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use async_trait::async_trait;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use seneschal_core::stt::segmenter::{
    SegmenterConfig, SileroDetector, SpeechDetector, VadSegmenter,
};
use seneschal_core::stt::whisper::{WhisperTranscriber, load_vad};
use seneschal_core::stt::{SpeechAbortReason, SpeechEvent, SttProvider, TranscriptionQuality};

use crate::client::NemotronClient;
use crate::config::{AsrConfig, SAMPLE_RATE};

/// One closed acoustic utterance. The PCM is shared with downstream speaker
/// verification and never reconstructed from event-adjacent chunks.
#[derive(Debug, Clone)]
pub(crate) struct Utterance {
    pub(crate) segment_seq: u64,
    pub(crate) audio: Arc<Vec<f32>>,
}

/// Async decoder used by the worker. Kept behind a small trait so the queue
/// behavior can be tested without an HTTP service.
#[async_trait]
pub(crate) trait Transcriber: Send + Sync {
    async fn transcribe(&self, audio: &[f32]) -> Result<TranscriptionQuality>;
}

#[async_trait]
impl Transcriber for NemotronClient {
    async fn transcribe(&self, audio: &[f32]) -> Result<TranscriptionQuality> {
        NemotronClient::transcribe(self, audio).await
    }
}

/// Blocking local decoder used by the empty-result fallback. Kept behind a
/// trait so the fallback branch is testable without loading a Whisper model.
trait LocalFallback: Send + Sync {
    fn transcribe(&self, audio: &[f32]) -> Result<TranscriptionQuality>;
}

impl LocalFallback for WhisperTranscriber {
    fn transcribe(&self, audio: &[f32]) -> Result<TranscriptionQuality> {
        WhisperTranscriber::transcribe(self, audio)
    }
}

/// Primary Nemotron request plus the optional local Whisper fallback. The
/// fallback runs only when the service returned a successful but empty
/// transcript, which is a known failure mode of the streaming RNNT model on
/// fast/connected speech.
struct FallbackTranscriber {
    primary: NemotronClient,
    fallback: Option<Arc<dyn LocalFallback>>,
}

#[async_trait]
impl Transcriber for FallbackTranscriber {
    async fn transcribe(&self, audio: &[f32]) -> Result<TranscriptionQuality> {
        let quality = self.primary.transcribe(audio).await?;
        if !quality.text.trim().is_empty() {
            return Ok(quality);
        }
        let Some(fallback) = &self.fallback else {
            return Ok(quality);
        };
        let fallback = Arc::clone(fallback);
        let audio = audio.to_vec();
        match tokio::task::spawn_blocking(move || fallback.transcribe(&audio)).await {
            Ok(Ok(fallback_quality)) if !fallback_quality.text.trim().is_empty() => {
                info!(
                    target: "asr",
                    "Primary STT returned an empty transcript; Whisper fallback: {:?}",
                    fallback_quality.text
                );
                Ok(fallback_quality)
            }
            Ok(Ok(_)) => Ok(quality),
            Ok(Err(error)) => {
                warn!(target: "asr", "Whisper fallback failed: {error:#}");
                Ok(quality)
            }
            Err(error) => {
                warn!(target: "asr", "Whisper fallback task failed: {error}");
                Ok(quality)
            }
        }
    }
}

/// Queue-backed provider used by the runtime for `STT_PROVIDER=nemotron`.
pub struct NemotronRuntimeProvider {
    cfg: AsrConfig,
    client: NemotronClient,
    transcriber: Arc<dyn Transcriber>,
    fallback: Option<Arc<dyn LocalFallback>>,
    session: Option<mpsc::UnboundedSender<Vec<f32>>>,
    connected: Arc<AtomicUsize>,
    inflight: Arc<AtomicUsize>,
}

impl NemotronRuntimeProvider {
    pub fn new(cfg: AsrConfig) -> Result<Self> {
        let client = NemotronClient::new(cfg.clone())?;
        let fallback = match cfg.fallback_whisper_model.as_deref() {
            Some(path) => match WhisperTranscriber::new(path, &cfg.language) {
                Ok(transcriber) => {
                    info!(target: "asr", "Whisper empty-result fallback enabled ({path})");
                    Some(Arc::new(transcriber) as Arc<dyn LocalFallback>)
                }
                Err(error) => {
                    warn!(target: "asr", "Whisper empty-result fallback disabled: {error:#}");
                    None
                }
            },
            None => None,
        };
        let transcriber: Arc<dyn Transcriber> = Arc::new(FallbackTranscriber {
            primary: client.clone(),
            fallback: fallback.clone(),
        });
        info!(
            target: "asr",
            "Nemotron utterance runtime ready (url: {}, model: {}, sample_rate: {}, silence_ms: {}, preroll_ms: {}, vad_model: {})",
            cfg.base_url,
            cfg.model,
            SAMPLE_RATE,
            cfg.hold_ms,
            cfg.preroll_ms,
            if cfg.vad_model.is_empty() {
                "<amplitude fallback>"
            } else {
                &cfg.vad_model
            },
        );
        Ok(Self {
            cfg,
            client,
            transcriber,
            fallback,
            session: None,
            connected: Arc::new(AtomicUsize::new(0)),
            inflight: Arc::new(AtomicUsize::new(0)),
        })
    }

    fn ensure_session(&mut self, event_tx: mpsc::Sender<SpeechEvent>) {
        if self.session.is_some() {
            return;
        }
        // This is the microphone hand-off, not the utterance/ASR queue. It is
        // unbounded so `process_audio` can never wait on a slow consumer while
        // the main loop is also the only consumer of speech events (a blocked
        // send here would deadlock event drainage). VAD is local and cheap; the
        // actual ASR worker and event queues stay bounded.
        let (audio_tx, audio_rx) = mpsc::unbounded_channel::<Vec<f32>>();
        let cfg = self.cfg.clone();
        let transcriber = Arc::clone(&self.transcriber);
        let connected = Arc::clone(&self.connected);
        let inflight = Arc::clone(&self.inflight);
        tokio::spawn(async move {
            run_pipeline(cfg, audio_rx, event_tx, transcriber, connected, inflight).await;
        });
        self.session = Some(audio_tx);
    }

    pub async fn verify_server(&self) -> Result<()> {
        self.client.verify_server().await
    }
}

#[async_trait]
impl SttProvider for NemotronRuntimeProvider {
    fn provider_name(&self) -> &'static str {
        "nemotron"
    }

    async fn process_audio(&mut self, audio: &[f32], tx: &mpsc::Sender<SpeechEvent>) -> Result<()> {
        if audio.is_empty() {
            return Ok(());
        }
        self.ensure_session(tx.clone());
        let session = self
            .session
            .as_ref()
            .expect("ensure_session just populated the audio queue");
        session
            .send(audio.to_vec())
            .map_err(|_| anyhow::anyhow!("Nemotron VAD worker stopped"))
    }

    fn transcribe_complete(&self, audio: &[f32]) -> Result<TranscriptionQuality> {
        let quality = self.client.transcribe_blocking(audio)?;
        if !quality.text.trim().is_empty() {
            return Ok(quality);
        }
        let Some(fallback) = &self.fallback else {
            return Ok(quality);
        };
        match fallback.transcribe(audio) {
            Ok(fallback_quality) if !fallback_quality.text.trim().is_empty() => {
                info!(
                    target: "asr",
                    "Primary STT returned an empty transcript (blocking); Whisper fallback: {:?}",
                    fallback_quality.text
                );
                Ok(fallback_quality)
            }
            Ok(_) => Ok(quality),
            Err(error) => {
                warn!(target: "asr", "Whisper fallback failed (blocking): {error:#}");
                Ok(quality)
            }
        }
    }

    async fn verify_server(&mut self) -> Result<()> {
        NemotronRuntimeProvider::verify_server(self).await
    }

    fn inflight_transcriptions(&self) -> usize {
        self.inflight.load(Ordering::SeqCst)
    }

    fn events_are_async(&self) -> bool {
        true
    }
}

async fn run_pipeline(
    cfg: AsrConfig,
    audio_rx: mpsc::UnboundedReceiver<Vec<f32>>,
    event_tx: mpsc::Sender<SpeechEvent>,
    transcriber: Arc<dyn Transcriber>,
    connected: Arc<AtomicUsize>,
    inflight: Arc<AtomicUsize>,
) {
    connected.store(1, Ordering::SeqCst);
    let detector_cfg = cfg.clone();
    let segmenter = match tokio::task::spawn_blocking(move || create_segmenter(&detector_cfg)).await
    {
        Ok(Ok(segmenter)) => segmenter,
        Ok(Err(error)) => {
            connected.store(0, Ordering::SeqCst);
            warn!(target: "asr", "Could not build the local VAD segmenter: {error:#}");
            return;
        }
        Err(error) => {
            connected.store(0, Ordering::SeqCst);
            warn!(target: "asr", "VAD initialization task failed: {error}");
            return;
        }
    };

    let (utterance_tx, utterance_rx) = mpsc::channel::<Utterance>(16);
    let vad_event_tx = event_tx.clone();
    let vad = tokio::spawn(run_vad_loop(
        segmenter,
        audio_rx,
        utterance_tx,
        vad_event_tx,
    ));
    let asr = tokio::spawn(run_asr_worker(
        utterance_rx,
        event_tx,
        transcriber,
        inflight,
    ));

    let (vad_result, asr_result) = tokio::join!(vad, asr);
    if let Err(error) = vad_result {
        warn!(target: "asr", "VAD task stopped unexpectedly: {error}");
    }
    if let Err(error) = asr_result {
        warn!(target: "asr", "ASR worker stopped unexpectedly: {error}");
    }
    connected.store(0, Ordering::SeqCst);
}

/// Consume captured audio and turn it into one `Utterance` per local VAD
/// segment. This task never performs network I/O.
pub(crate) async fn run_vad_loop<D>(
    mut segmenter: VadSegmenter<D>,
    mut audio_rx: mpsc::UnboundedReceiver<Vec<f32>>,
    utterance_tx: mpsc::Sender<Utterance>,
    event_tx: mpsc::Sender<SpeechEvent>,
) where
    D: SpeechDetector,
{
    while let Some(audio) = audio_rx.recv().await {
        for event in segmenter.feed(&audio) {
            match event {
                seneschal_core::stt::SegmenterEvent::SpeechStart { segment_seq } => {
                    if event_tx
                        .send(SpeechEvent::SpeechStart { segment_seq })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                seneschal_core::stt::SegmenterEvent::SpeechAborted { segment_seq } => {
                    if event_tx
                        .send(SpeechEvent::SpeechAborted {
                            segment_seq,
                            reason: SpeechAbortReason::UnconfirmedOnset,
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                seneschal_core::stt::SegmenterEvent::SegmentReady {
                    segment_seq,
                    audio,
                    trailing_silence: _,
                } => {
                    let audio = Arc::new(audio);
                    // Publish the acoustic close before the ASR worker can
                    // publish its result. Both messages share `event_tx`, so
                    // awaiting the first send establishes the order.
                    if event_tx
                        .send(SpeechEvent::UtteranceReady {
                            segment_seq,
                            audio: Arc::clone(&audio),
                        })
                        .await
                        .is_err()
                    {
                        return;
                    }
                    debug!(
                        target: "asr",
                        seq = segment_seq,
                        samples = audio.len(),
                        "Utterance closed — queued for ASR"
                    );
                    if utterance_tx
                        .send(Utterance { segment_seq, audio })
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        }
    }
}

/// Process utterances strictly in acoustic order, one request at a time.
pub(crate) async fn run_asr_worker(
    mut utterance_rx: mpsc::Receiver<Utterance>,
    event_tx: mpsc::Sender<SpeechEvent>,
    transcriber: Arc<dyn Transcriber>,
    inflight: Arc<AtomicUsize>,
) {
    while let Some(utterance) = utterance_rx.recv().await {
        let segment_seq = utterance.segment_seq;
        let mut attempt = 0usize;
        let result = loop {
            inflight.fetch_add(1, Ordering::SeqCst);
            let result = transcriber.transcribe(&utterance.audio).await;
            inflight.fetch_sub(1, Ordering::SeqCst);
            match result {
                Ok(quality) => break Ok(quality),
                Err(error) if attempt < 2 => {
                    attempt += 1;
                    warn!(
                        target: "asr",
                        seq = segment_seq,
                        attempt,
                        "Transcription failed ({error:#}); retrying the same utterance"
                    );
                    tokio::time::sleep(Duration::from_millis(100 * attempt as u64)).await;
                }
                Err(error) => break Err(error),
            }
        };

        let event = match result {
            Ok(quality) => SpeechEvent::SpeechEnd {
                segment_seq,
                quality,
            },
            Err(error) => {
                warn!(
                    target: "asr",
                    seq = segment_seq,
                    "Transcription failed permanently: {error:#}"
                );
                SpeechEvent::SpeechAborted {
                    segment_seq,
                    reason: SpeechAbortReason::TransportFailure,
                }
            }
        };
        if event_tx.send(event).await.is_err() {
            return;
        }
    }
}

fn create_segmenter(cfg: &AsrConfig) -> Result<VadSegmenter<BoxedDetector>> {
    let (detector, start, end): (Box<dyn SpeechDetector>, f32, f32) = if cfg
        .vad_model
        .trim()
        .is_empty()
    {
        warn!(
            target: "asr",
            "VAD_MODEL is empty; using the explicit amplitude segmenter fallback"
        );
        (Box::new(PeakDetector), cfg.onset_peak, cfg.onset_end_peak)
    } else {
        match load_vad(&cfg.vad_model, None) {
            Ok(vad) => (
                Box::new(SileroDetector::new(vad)),
                cfg.vad_start_threshold,
                cfg.vad_end_threshold,
            ),
            Err(error) => {
                warn!(
                    target: "asr",
                    "Silero VAD unavailable at '{}' ({error:#}); using the explicit amplitude fallback",
                    cfg.vad_model
                );
                (Box::new(PeakDetector), cfg.onset_peak, cfg.onset_end_peak)
            }
        }
    };

    let config = SegmenterConfig {
        silence_ms: cfg.hold_ms.min(u32::MAX as usize) as u32,
        vad_start_threshold: start,
        vad_end_threshold: end,
        // The shared sliding window is three probes wide.
        vad_confirm_probes: cfg.vad_confirm_probes.clamp(1, 3),
        // The old Nemotron gate closed after its hold window without an
        // additional post-roll. Keep that timing while using the shared VAD.
        post_roll_ms: 0,
        trim_leading_silence: false,
        probe_ms: cfg.probe_ms,
        preroll_ms: cfg.preroll_ms,
    };
    VadSegmenter::new(BoxedDetector(detector), config)
        .context("invalid VAD segmenter configuration")
}

/// Erase the concrete detector type so the runtime can keep using the shared
/// `VadSegmenter` while supporting Silero and the explicit fallback.
struct BoxedDetector(Box<dyn SpeechDetector>);

impl SpeechDetector for BoxedDetector {
    fn probe(&mut self, chunk: &[f32]) -> f32 {
        self.0.probe(chunk)
    }

    fn window_probs(&self) -> &[f32] {
        self.0.window_probs()
    }

    fn input_gain(&self) -> f32 {
        self.0.input_gain()
    }
}

/// Last-resort amplitude detector. It is only used when the configured model
/// cannot be loaded, and the provider logs that condition explicitly.
struct PeakDetector;

impl SpeechDetector for PeakDetector {
    fn probe(&mut self, chunk: &[f32]) -> f32 {
        chunk
            .iter()
            .fold(0.0f32, |max, sample| max.max(sample.abs()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seneschal_core::stt::segmenter::VadSegmenter;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    struct FakeFallback {
        calls: Arc<AtomicUsize>,
    }

    impl LocalFallback for FakeFallback {
        fn transcribe(&self, _audio: &[f32]) -> Result<TranscriptionQuality> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(TranscriptionQuality {
                text: "charla local".to_string(),
                ..TranscriptionQuality::empty()
            })
        }
    }

    async fn fallback_harness(body: serde_json::Value) -> (FallbackTranscriber, Arc<AtomicUsize>) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/audio/transcriptions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let mut config = test_config();
        config.base_url = server.uri();
        let primary = NemotronClient::new(config).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let transcriber = FallbackTranscriber {
            primary,
            fallback: Some(Arc::new(FakeFallback {
                calls: Arc::clone(&calls),
            })),
        };
        (transcriber, calls)
    }

    #[tokio::test]
    async fn empty_primary_uses_the_local_fallback() {
        let (transcriber, calls) = fallback_harness(serde_json::json!({"text": ""})).await;
        let quality = transcriber.transcribe(&[0.1f32; 1_600]).await.unwrap();
        assert_eq!(quality.text, "charla local");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn non_empty_primary_does_not_call_the_fallback() {
        let (transcriber, calls) = fallback_harness(serde_json::json!({"text": "hola"})).await;
        let quality = transcriber.transcribe(&[0.1f32; 1_600]).await.unwrap();
        assert_eq!(quality.text, "hola");
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    struct ScriptedDetector {
        probs: Mutex<Vec<f32>>,
    }

    impl ScriptedDetector {
        fn new(probs: &[f32]) -> Self {
            Self {
                probs: Mutex::new(probs.to_vec()),
            }
        }
    }

    impl SpeechDetector for ScriptedDetector {
        fn probe(&mut self, _chunk: &[f32]) -> f32 {
            let mut probs = self.probs.lock().unwrap();
            if probs.is_empty() {
                0.0
            } else {
                probs.remove(0)
            }
        }
    }

    fn segmenter() -> VadSegmenter<ScriptedDetector> {
        VadSegmenter::new(
            ScriptedDetector::new(&[0.9, 0.9, 0.0, 0.0, 0.0]),
            SegmenterConfig {
                silence_ms: 300,
                vad_start_threshold: 0.65,
                vad_end_threshold: 0.45,
                vad_confirm_probes: 2,
                post_roll_ms: 0,
                trim_leading_silence: false,
                probe_ms: 100,
                preroll_ms: 300,
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn vad_emits_start_then_owned_audio_then_queues_the_utterance() {
        let (audio_tx, audio_rx) = mpsc::unbounded_channel();
        let (utterance_tx, mut utterance_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        tokio::spawn(run_vad_loop(segmenter(), audio_rx, utterance_tx, event_tx));

        let chunk = vec![0.1f32; 1600];
        for _ in 0..5 {
            audio_tx.send(chunk.clone()).unwrap();
        }

        assert!(matches!(
            event_rx.recv().await,
            Some(SpeechEvent::SpeechStart { segment_seq: 1 })
        ));
        let ready = event_rx.recv().await;
        match ready {
            Some(SpeechEvent::UtteranceReady { segment_seq, audio }) => {
                assert_eq!(segment_seq, 1);
                assert!(!audio.is_empty());
            }
            other => panic!("expected UtteranceReady, got {other:?}"),
        }
        let utterance = utterance_rx.recv().await.expect("queued utterance");
        assert_eq!(utterance.segment_seq, 1);
        assert_eq!(utterance.audio.len(), 11_200);
    }

    struct FixedTranscriber {
        text: &'static str,
    }

    #[async_trait]
    impl Transcriber for FixedTranscriber {
        async fn transcribe(&self, _audio: &[f32]) -> Result<TranscriptionQuality> {
            Ok(TranscriptionQuality {
                text: self.text.to_string(),
                no_speech_prob: 0.0,
                avg_logprob: 0.0,
                compression_ratio: 0.0,
            })
        }
    }

    fn test_config() -> AsrConfig {
        AsrConfig {
            base_url: "http://127.0.0.1:1".to_string(),
            api_key: String::new(),
            model: "nemotron-3.5".to_string(),
            language: "auto".to_string(),
            connect_timeout: Duration::from_secs(1),
            http_timeout: Duration::from_secs(1),
            preroll_ms: 300,
            hold_ms: 300,
            onset_peak: 0.02,
            onset_end_peak: 0.01,
            vad_model: String::new(),
            probe_ms: 100,
            vad_start_threshold: 0.65,
            vad_end_threshold: 0.45,
            vad_confirm_probes: 2,
            normalize_input: true,
            input_target_peak: 0.5,
            input_normalize_below: 0.1,
            input_max_gain: 500.0,
            dump_dir: None,
            fallback_whisper_model: None,
        }
    }

    #[tokio::test]
    async fn pipeline_emits_acoustic_close_before_the_transcript() {
        let (audio_tx, audio_rx) = mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let connected = Arc::new(AtomicUsize::new(0));
        let inflight = Arc::new(AtomicUsize::new(0));
        tokio::spawn(run_pipeline(
            test_config(),
            audio_rx,
            event_tx,
            Arc::new(FixedTranscriber { text: "hola" }),
            connected,
            inflight,
        ));

        let speech = vec![0.1f32; 1600];
        let silence = vec![0.0f32; 1600];
        for _ in 0..2 {
            audio_tx.send(speech.clone()).unwrap();
        }
        for _ in 0..3 {
            audio_tx.send(silence.clone()).unwrap();
        }

        assert!(matches!(
            event_rx.recv().await,
            Some(SpeechEvent::SpeechStart { segment_seq: 1 })
        ));
        let ready = event_rx.recv().await.expect("acoustic close");
        assert!(matches!(
            ready,
            SpeechEvent::UtteranceReady { segment_seq: 1, .. }
        ));
        let final_event = event_rx.recv().await.expect("final");
        match final_event {
            SpeechEvent::SpeechEnd {
                segment_seq,
                quality,
            } => {
                assert_eq!(segment_seq, 1);
                assert_eq!(quality.text, "hola");
            }
            other => panic!("expected SpeechEnd, got {other:?}"),
        }
    }

    struct SelectiveFailure;

    #[async_trait]
    impl Transcriber for SelectiveFailure {
        async fn transcribe(&self, audio: &[f32]) -> Result<TranscriptionQuality> {
            if audio.len() == 1 {
                anyhow::bail!("transient service failure")
            }
            Ok(TranscriptionQuality {
                text: "correcta".to_string(),
                no_speech_prob: 0.0,
                avg_logprob: 0.0,
                compression_ratio: 0.0,
            })
        }
    }

    #[tokio::test]
    async fn failed_utterance_is_visible_and_does_not_poison_the_queue() {
        let (utterance_tx, utterance_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        tokio::spawn(run_asr_worker(
            utterance_rx,
            event_tx,
            Arc::new(SelectiveFailure),
            Arc::new(AtomicUsize::new(0)),
        ));

        for (segment_seq, len) in [(1, 1), (2, 2)] {
            utterance_tx
                .send(Utterance {
                    segment_seq,
                    audio: Arc::new(vec![0.1; len]),
                })
                .await
                .unwrap();
        }

        match event_rx.recv().await {
            Some(SpeechEvent::SpeechAborted {
                segment_seq,
                reason: SpeechAbortReason::TransportFailure,
            }) => assert_eq!(segment_seq, 1),
            other => panic!("expected typed abort for segment 1, got {other:?}"),
        }
        match event_rx.recv().await {
            Some(SpeechEvent::SpeechEnd {
                segment_seq,
                quality,
            }) => {
                assert_eq!(segment_seq, 2);
                assert_eq!(quality.text, "correcta");
            }
            other => panic!("expected successful segment 2, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn worker_preserves_utterance_order_and_one_result_each() {
        let (utterance_tx, utterance_rx) = mpsc::channel(8);
        let (event_tx, mut event_rx) = mpsc::channel(8);
        let inflight = Arc::new(AtomicUsize::new(0));
        tokio::spawn(run_asr_worker(
            utterance_rx,
            event_tx,
            Arc::new(FixedTranscriber { text: "hola" }),
            inflight,
        ));

        for segment_seq in [1, 2] {
            utterance_tx
                .send(Utterance {
                    segment_seq,
                    audio: Arc::new(vec![0.1; 1600]),
                })
                .await
                .unwrap();
        }
        drop(utterance_tx);

        for expected in [1, 2] {
            match event_rx.recv().await {
                Some(SpeechEvent::SpeechEnd {
                    segment_seq,
                    quality,
                }) => {
                    assert_eq!(segment_seq, expected);
                    assert_eq!(quality.text, "hola");
                }
                other => panic!("expected SpeechEnd({expected}), got {other:?}"),
            }
        }
        assert!(event_rx.recv().await.is_none());
    }
}
