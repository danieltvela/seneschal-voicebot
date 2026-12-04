//! Nemotron 3.5 ASR over the NeMo-Speech.cpp realtime WebSocket.
//!
//! The **client** owns both the acoustic onset and the end of utterance:
//! [`UtteranceGate`] probes the captured audio with the shared
//! [`SpeechDetector`] (Silero on CPU), emits `SpeechStart` before the first
//! `.delta` reaches the service, and sends `input_audio_buffer.commit` when
//! its silence window closes. A `.completed` (commit final) closes the turn.
//! The server-side VAD endpointer is disabled; two independent VADs used to
//! disagree on the speech offset and cut sentences. Events keep the existing
//! `SpeechEvent` / `NoSpeechGate` contract: only the final transcript ever
//! reaches the LLM.
//!
//! ## Why the client resets the stream per utterance
//!
//! `nemotron-asr` keeps the cache-aware encoder and RNNT predictor state across
//! utterances (a server EOU only resets the per-utterance output). Streaming
//! audio continuously — including the long silences between turns — makes the
//! model progressively lose the onset of the next utterance after roughly 20 s,
//! and occasionally emit an empty final. Reproduced deterministically against
//! the reference service, and fixed by `input_audio_buffer.clear` before each
//! turn (10/10 turns preserved the first words).
//!
//! The gate withholds audio that is not part of an utterance and keeps a
//! real-audio pre-roll (contract P4). On onset the worker emits `SpeechStart`
//! and then resets the session and replays the ring; after `hold_ms` of
//! trailing silence it sends `input_audio_buffer.commit` and stops feeding
//! until the authoritative final. The server final therefore covers every
//! sample the client intended as part of the utterance.
//!
//! ## Event identity vs transport identity
//!
//! A new acoustic onset can arrive while the previous transport's final is
//! still in flight. [`TurnState`] keeps them apart: `event` is the segment the
//! pipeline follows (`SpeechStart` already emitted), `transport` is the stream
//! the service is decoding. The old final is emitted with the *old* transport
//! sequence and the pipeline delivers it under its own turn; only then is the
//! stream reset, the pending onset promoted, its audio replayed and, if it was
//! already silent, committed. A bounded recovery timeout
//! (`STT_FINAL_TIMEOUT_MS`) forces the promotion if the final never arrives; a
//! late old final that still reaches the client before the clear
//! acknowledgement is delivered under its own sequence instead of dropped.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior, Sleep};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::{AUTHORIZATION, HeaderValue};
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tracing::{debug, info, warn};

use seneschal_common::config::Config;
use seneschal_core::stt::segmenter::SileroDetector;
use seneschal_core::stt::wav::encode_pcm16_mono_16k;
use seneschal_core::stt::whisper::load_vad;
use seneschal_core::stt::{
    PartialShadowTracker, PartialTranscript, SpeechAbortReason, SpeechDetector, SpeechEvent,
    SttProvider, TranscriptionQuality,
};
use seneschal_eot::replay::EotDetector;
use seneschal_eot::shadow::{ProbeObservation, ShadowConfig, ShadowRuntime, ShadowRuntimeConfig};
use seneschal_eot::trace::TraceWriter;
use seneschal_eot::types::TraceEvent;

use crate::config::{AsrConfig, SAMPLE_RATE};
use crate::gate::{GateAction, UtteranceGate};
use crate::pcm::encode_pcm16_le;
use crate::protocol;

type WsStream = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

/// Server-side endpointing is disabled per session: the client commits each
/// utterance explicitly (`input_audio_buffer.commit`). Keeping a large value
/// (instead of dropping the field) protects clients against a service that
/// only understands the endpointing path: it never fires mid-utterance.
const COMMIT_ENDPOINTING_MS: u32 = 60_000;

/// Audio queued from the capture loop to the WebSocket worker.
enum Command {
    /// 16 kHz mono f32 samples. The worker gates and encodes them so the
    /// pre-roll ring can be replayed (f32 is the pipeline's native format).
    ///
    /// `offset` is the absolute captured-sample clock of this chunk, owned by
    /// the provider (not the transport). It stays correct across reconnects, so
    /// shadow observations and capture traces share the WAV's timeline.
    Audio { offset: u64, samples: Vec<f32> },
}

/// A new acoustic onset detected while the previous transport final is still
/// in flight.
///
/// The pipeline already received the new `SpeechStart` (`event_seq`); the audio
/// is kept here until the old final arrives (or the recovery timeout fires) and
/// only then replayed on a reset stream. It must never be attached to the old
/// `transport_seq`: an old `.completed` that leaked into the new segment would
/// contaminate the turn.
#[derive(Debug)]
struct PendingUtterance {
    /// Identity emitted to the pipeline at the acoustic onset.
    event_seq: u64,
    /// Original acoustic onset; retained across promotion so the shadow
    /// first-partial latency includes the wait for the old final.
    onset: Instant,
    /// Real audio captured since that onset (bounded).
    audio: Vec<f32>,
}

/// Per-connection turn state.
///
/// Two identities are tracked separately (contract N1/P2):
///
/// - `event`: the acoustic segment the pipeline is following (`SpeechStart`
///   was emitted for it).
/// - `transport`: the PCM stream the service is currently decoding. It only
///   changes when the transport is actually reset (`clear`), so a final that is
///   still in flight is always reported with the sequence of its own audio.
struct TurnState {
    /// Next `segment_seq` handed to the pipeline. Starts at 1; 0 is the
    /// legacy "no committed segment" reset value.
    next_seq: u64,
    /// Active acoustic segment (its `SpeechStart` was emitted).
    event: Option<u64>,
    /// When the active segment's onset was emitted (performance milestone).
    event_started_at: Option<Instant>,
    /// Sequence attached to the audio currently decoded by the service.
    transport: Option<u64>,
    /// Accumulated partial transcript of the transport stream.
    partial: String,
    /// 1-based partial revision for the current transport (issue #28). Owned
    /// by the transport, not by the event: it is not reset by `open_event`.
    partial_revision: u64,
    /// Shadow metrics for the transport currently being decoded.
    shadow: PartialShadowTracker,
    /// New onset waiting for the previous transport's final.
    pending: Option<PendingUtterance>,
    /// `STT_GATE_ENABLED=0` keeps the historical text-gated opening.
    open_on_delta: bool,
    /// A reset was sent while a transcript from the previous epoch could still
    /// be in flight: ignore `.delta`/`.completed` until `cleared` arrives.
    awaiting_clear_ack: bool,
    /// The client sent `input_audio_buffer.commit` for the current transport:
    /// its final is due.
    commit_sent: bool,
    /// A promoted pending onset already reached its silence window before the
    /// previous final arrived. The commit must be sent right after its replay.
    commit_after_replay: bool,
    /// The gate reached its silence window while the new onset was still
    /// buffered as pending; the segment must be committed once promoted.
    pending_ready_to_commit: bool,
    /// Segment abandoned by the recovery timeout, if any. A final for it that
    /// arrives before the clear acknowledgement is still delivered under this
    /// sequence instead of being silently dropped.
    last_abandoned_seq: Option<u64>,
    /// When a committed/held transport started waiting for its final.
    awaiting_final_since: Option<Instant>,
    /// Bound on the pending replay buffer (samples).
    pending_limit_samples: usize,
    /// Absolute samples fed to this transport (shadow clock).
    fed_samples: u64,
    /// Read-only EOT shadow telemetry; default-off and never in `AudioEvents`.
    eot_shadow: Option<ShadowRuntime>,
    /// Passive capture trace sink (issue #42); `None` unless recording derives
    /// one. It only writes diagnostics and never affects the event stream.
    eot_trace: Option<TraceWriter>,
}

impl TurnState {
    fn new(gate_enabled: bool, pending_limit_samples: usize) -> Self {
        Self {
            next_seq: 1,
            event: None,
            event_started_at: None,
            transport: None,
            partial: String::new(),
            partial_revision: 0,
            shadow: PartialShadowTracker::new(),
            pending: None,
            open_on_delta: !gate_enabled,
            awaiting_clear_ack: false,
            commit_sent: false,
            commit_after_replay: false,
            pending_ready_to_commit: false,
            last_abandoned_seq: None,
            awaiting_final_since: None,
            pending_limit_samples,
            fed_samples: 0,
            eot_shadow: None,
            eot_trace: None,
        }
    }

    /// Open a new acoustic segment and emit its `SpeechStart`.
    ///
    /// Deliberately does not touch partial text/revision/shadow: revision
    /// belongs to the *transport*. A resumed onset opens its event here while
    /// the old transport (and its revisions) is still decoding.
    async fn open_event(&mut self, event_tx: &mpsc::Sender<SpeechEvent>) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.event = Some(seq);
        self.event_started_at = Some(Instant::now());
        emit(event_tx, SpeechEvent::SpeechStart { segment_seq: seq }).await;
        seq
    }

    /// Attach a fresh transport stream to `seq` and reset its partial state.
    ///
    /// Called on acoustic open, on pending promotion, and on the legacy
    /// text-gated open. The next emitted partial is again revision 1.
    fn begin_transport(&mut self, seq: u64, onset: Instant) {
        self.transport = Some(seq);
        self.partial.clear();
        self.partial_revision = 0;
        self.shadow.start(seq, onset);
        self.commit_sent = false;
        self.commit_after_replay = false;
        self.pending_ready_to_commit = false;
    }

    /// Clear all per-transport partial state after a final/close/recovery.
    fn end_transport(&mut self) {
        self.transport = None;
        self.partial.clear();
        self.partial_revision = 0;
        self.shadow.reset();
        self.commit_sent = false;
        self.commit_after_replay = false;
    }

    /// Append audio to the pending onset, refusing to grow past the bound.
    ///
    /// Returns `false` when the new audio no longer fits; the caller must
    /// force the transport recovery *before* dropping the beginning of the new
    /// utterance.
    fn push_pending(&mut self, audio: &[f32]) -> bool {
        let Some(pending) = self.pending.as_mut() else {
            return false;
        };
        if pending.audio.len() + audio.len() > self.pending_limit_samples {
            return false;
        }
        pending.audio.extend_from_slice(audio);
        true
    }

    /// Close the active acoustic segment after a transport failure. The empty
    /// final is rejected by `NoSpeechGate` and only resets the pipeline FSM.
    async fn close(&mut self, event_tx: &mpsc::Sender<SpeechEvent>) {
        if let Some(seq) = self.event.take() {
            debug!(
                target: "asr",
                "Closing the open turn with a typed abort after a transport failure"
            );
            abort_end(event_tx, seq, SpeechAbortReason::TransportFailure).await;
        }
        self.event_started_at = None;
        self.end_transport();
        self.pending = None;
        self.awaiting_clear_ack = false;
        self.awaiting_final_since = None;
        self.pending_ready_to_commit = false;
    }
}

/// Forward one event, ignoring a closed receiver (the audio loop is gone).
async fn emit(event_tx: &mpsc::Sender<SpeechEvent>, event: SpeechEvent) {
    let _ = event_tx.send(event).await;
}

/// Append a `SpeechStart` to the passive capture trace, if enabled.
fn trace_speech_start(state: &mut TurnState, sample: u64, segment_seq: u64) {
    if let Some(trace) = state.eot_trace.as_mut() {
        let event = TraceEvent::SpeechStart {
            sample,
            segment_seq,
        };
        if let Err(error) = trace.append(&event) {
            warn!(target: "eot_capture", "EOT trace write failed: {error}");
        }
    }
}

/// Promote a pending acoustic onset to the transport right before its replay.
///
/// Called only after the old transport's final was consumed (or the recovery
/// timeout fired), and immediately before the caller sends the `clear` + the
/// pending audio; no server event is processed in between, so the old final can
/// never be attributed to the new sequence.
///
/// If the new utterance already reached its own hold window while the previous
/// final was in flight, its endpointing final is now due: arm the recovery
/// deadline again so a silent promoted transport cannot stall forever.
fn promote_pending(state: &mut TurnState, gate: &UtteranceGate, event_seq: u64, onset: Instant) {
    let ready_to_commit = state.pending_ready_to_commit;
    state.begin_transport(event_seq, onset);
    let gate_held = !gate.is_streaming() && !gate.is_idle();
    if gate_held {
        state.awaiting_final_since = Some(Instant::now());
    }
    // The buffered onset already finished its local silence window before the
    // previous final arrived: commit it as soon as its audio is replayed.
    state.commit_after_replay = ready_to_commit || gate_held;
}

/// Emit a typed abort for `seq`. Unlike an empty `SpeechEnd`, this says the
/// transcript content is unknown/unconfirmed; the pipeline resets only that
/// segment and never treats it as an authoritative empty final.
async fn abort_end(event_tx: &mpsc::Sender<SpeechEvent>, seq: u64, reason: SpeechAbortReason) {
    emit(
        event_tx,
        SpeechEvent::SpeechAborted {
            segment_seq: seq,
            reason,
        },
    )
    .await;
}

/// Provider backed by one persistent NeMo-Speech.cpp realtime session.
pub struct NemotronAsrProvider {
    cfg: AsrConfig,
    client: reqwest::Client,
    session: Option<mpsc::Sender<Command>>,
    /// 1 while the WebSocket is connected (observability).
    connected: Arc<AtomicUsize>,
    /// Detector injected by deterministic tests (production loads Silero from
    /// `VAD_MODEL` inside the session worker). Kept behind a `Mutex` so the
    /// provider stays `Sync` for `&self` async trait methods; it is taken once
    /// when the session worker starts.
    detector: std::sync::Mutex<Option<Box<dyn SpeechDetector>>>,
    /// Optional EOT shadow detector. Production builds the pinned Smart Turn
    /// adapter only when `EOT_SHADOW_ENABLED=1`; tests inject a scripted one.
    eot_detector: std::sync::Mutex<Option<Box<dyn EotDetector>>>,
    /// Absolute captured-sample clock handed to every `Command::Audio`.
    capture_samples: u64,
}

impl NemotronAsrProvider {
    pub fn new(cfg: AsrConfig) -> Result<Self> {
        let client = reqwest::Client::builder()
            .connect_timeout(cfg.connect_timeout)
            .timeout(cfg.http_timeout)
            .build()
            .context("failed to build the Nemotron ASR HTTP client")?;

        info!(
            target: "asr",
            "NemotronAsrProvider ready (url: {}, model: {}, lang: {}, server_endpointing_fallback_ms: {}, sample_rate: {}, gate: {} (commit EOU when on), preroll_ms: {}, hold_ms: {}, onset_peak: {:.3}, vad_model: {}, probe_ms: {}, vad_start: {:.2}, vad_end: {:.2})",
            cfg.base_url,
            cfg.model,
            cfg.language,
            cfg.endpointing_ms,
            SAMPLE_RATE,
            if cfg.gate_enabled { "on" } else { "off" },
            cfg.preroll_ms,
            cfg.hold_ms,
            cfg.onset_peak,
            if cfg.vad_model.is_empty() { "<unset>" } else { &cfg.vad_model },
            cfg.probe_ms,
            cfg.vad_start_threshold,
            cfg.vad_end_threshold,
        );
        if !cfg.gate_enabled {
            warn!(
                target: "asr",
                "STT_GATE_ENABLED=0: audio streams continuously. The service keeps its encoder \
                 state across turns, so the first words degrade after ~20 s of audio."
            );
        }

        Ok(Self {
            cfg,
            client,
            session: None,
            connected: Arc::new(AtomicUsize::new(0)),
            detector: std::sync::Mutex::new(None),
            eot_detector: std::sync::Mutex::new(None),
            capture_samples: 0,
        })
    }

    /// Deterministic test seam: use `detector` for acoustic onset instead of
    /// loading Silero from `VAD_MODEL`.
    pub fn with_detector(cfg: AsrConfig, detector: Box<dyn SpeechDetector>) -> Result<Self> {
        let provider = Self::new(cfg)?;
        *provider.detector.lock().unwrap() = Some(detector);
        Ok(provider)
    }

    /// Deterministic test seam for shadow telemetry.
    pub fn with_shadow_detector(cfg: AsrConfig, detector: Box<dyn EotDetector>) -> Result<Self> {
        let provider = Self::new(cfg)?;
        *provider.eot_detector.lock().unwrap() = Some(detector);
        Ok(provider)
    }

    /// Start the persistent WebSocket worker on the first real audio chunk.
    fn ensure_session(&mut self, event_tx: mpsc::Sender<SpeechEvent>) {
        if self.session.is_none() {
            let (command_tx, command_rx) = mpsc::channel::<Command>(64);
            let cfg = self.cfg.clone();
            let connected = Arc::clone(&self.connected);
            let detector = self.detector.lock().unwrap().take();
            let eot_detector = self.eot_detector.lock().unwrap().take();
            tokio::spawn(run_session_loop(
                cfg,
                command_rx,
                event_tx,
                connected,
                detector,
                eot_detector,
            ));
            self.session = Some(command_tx);
        }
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
                        "Model '{}' reports streaming=false; realtime transcription will fail",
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
                    if available.is_empty() { "<none>" } else { &available }
                );
            }
        }
        Ok(())
    }

    /// Blocking one-shot transcription for trait compatibility / tests. The
    /// voice pipeline itself always uses the streaming WebSocket.
    fn transcribe_remote_blocking(&self, audio: &[f32]) -> Result<TranscriptionQuality> {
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

#[async_trait]
impl SttProvider for NemotronAsrProvider {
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
            .expect("ensure_session just populated the command channel");
        let offset = self.capture_samples;
        self.capture_samples = self.capture_samples.saturating_add(audio.len() as u64);
        session
            .send(Command::Audio {
                offset,
                samples: audio.to_vec(),
            })
            .await
            .context("Nemotron ASR WebSocket worker stopped")?;
        Ok(())
    }

    fn transcribe_complete(&self, audio: &[f32]) -> Result<TranscriptionQuality> {
        self.transcribe_remote_blocking(audio)
    }

    async fn verify_server(&mut self) -> Result<()> {
        NemotronAsrProvider::verify_server(self).await
    }

    fn inflight_transcriptions(&self) -> usize {
        self.connected.load(Ordering::SeqCst)
    }
}

/// Persistent worker: connect, exchange audio/events, reconnect on failure.
///
/// Audio queued while disconnected is discarded rather than replayed after a
/// reconnect; that avoids a transcript whose endpointing timestamp lags real
/// time. The next successfully transported chunk starts the next turn.
async fn run_session_loop(
    cfg: AsrConfig,
    mut commands: mpsc::Receiver<Command>,
    event_tx: mpsc::Sender<SpeechEvent>,
    connected: Arc<AtomicUsize>,
    detector: Option<Box<dyn SpeechDetector>>,
    eot_detector: Option<Box<dyn EotDetector>>,
) {
    // The detector is loaded once for the lifetime of the worker, not per
    // chunk or utterance; a reconnect keeps the same model instance. Loading
    // the model is blocking CPU work, so keep it off the async worker thread.
    let gate_cfg = cfg.clone();
    let mut gate = match tokio::task::spawn_blocking(move || create_gate(&gate_cfg, detector)).await
    {
        Ok(gate) => gate,
        Err(error) => {
            warn!(
                target: "asr",
                "Acoustic onset detector task failed ({error}); using the amplitude fallback"
            );
            amplitude_gate(&cfg)
        }
    };
    // Bound the pending replay buffer as a memory guard, never as a correctness
    // cutoff. It must comfortably cover a long continuation spoken while the
    // previous committed final is still in flight; the final timeout (not this
    // bound) is what recovers a genuinely stuck transport.
    let pending_limit_samples =
        SAMPLE_RATE * cfg.final_timeout_ms.saturating_add(1_000).max(30_000) / 1000;
    let mut state = TurnState::new(cfg.gate_enabled, pending_limit_samples);
    state.eot_shadow = create_shadow(&cfg, eot_detector);
    state.eot_trace = create_trace(&cfg);
    let mut attempt = 0u32;
    loop {
        connected.store(0, Ordering::SeqCst);
        if commands.is_closed() {
            return;
        }
        match connect_session(&cfg).await {
            Ok(mut ws) => {
                connected.store(1, Ordering::SeqCst);
                attempt = 0;
                debug!(target: "asr", "Realtime ASR WebSocket connected");
                match run_connected_session(
                    &mut ws,
                    &cfg,
                    &mut commands,
                    &event_tx,
                    &mut state,
                    &mut gate,
                )
                .await
                {
                    Ok(()) => return, // command channel closed: normal shutdown
                    Err(error) => {
                        warn!(target: "asr", "Realtime ASR session failed: {error:#}");
                    }
                }
            }
            Err(error) => {
                warn!(target: "asr", "Could not connect to Nemotron ASR: {error:#}");
            }
        }

        state.close(&event_tx).await;
        gate.reset();
        // Audio queued while the transport was down stays queued: the next
        // connected session consumes it and the gate opens a fresh segment from
        // the first speech probe. It is deliberately not discarded, because the
        // user's words must be processed even across a short disconnect. The
        // command channel bound caps the backlog; a long outage fails visibly
        // through the capture drop counter instead of silently losing a phrase.
        let backoff = reconnect_backoff(attempt);
        attempt = attempt.saturating_add(1);
        debug!(target: "asr", "Reconnecting Nemotron ASR in {backoff:?}");
        tokio::time::sleep(backoff).await;
    }
}

/// Build the acoustic-onset gate for one transport worker.
///
/// Production loads the shared Silero model on CPU (never on the ASR/LLM/TTS
/// GPUs). If the model is missing or cannot be loaded, the historical
/// amplitude gate is used **explicitly and with a warning**: a silent fallback
/// would make the onset fix look applied when it is not.
fn create_gate(cfg: &AsrConfig, detector: Option<Box<dyn SpeechDetector>>) -> UtteranceGate {
    if !cfg.gate_enabled {
        return amplitude_gate(cfg);
    }
    if let Some(detector) = detector {
        info!(
            target: "asr",
            "Acoustic onset detector: injected test detector (probe_ms={}, start={:.2}, end={:.2})",
            cfg.probe_ms,
            cfg.vad_start_threshold,
            cfg.vad_end_threshold,
        );
        return UtteranceGate::with_detector(
            true,
            cfg.preroll_ms,
            cfg.hold_ms,
            cfg.probe_ms,
            cfg.vad_start_threshold,
            cfg.vad_end_threshold,
            detector,
            SAMPLE_RATE,
        );
    }
    if cfg.vad_model.trim().is_empty() {
        warn!(
            target: "asr",
            "VAD_MODEL is empty: using the amplitude onset fallback (STT_ONSET_PEAK={:.3}, \
             STT_ONSET_END_PEAK={:.3}). LISTENING and barge-in are NOT detector-backed.",
            cfg.onset_peak,
            cfg.onset_end_peak,
        );
        return amplitude_gate(cfg);
    }
    match load_vad(&cfg.vad_model, None) {
        Ok(vad) => {
            info!(
                target: "asr",
                "Acoustic onset detector: Silero '{}' on CPU (probe_ms={}, start={:.2}, end={:.2})",
                cfg.vad_model,
                cfg.probe_ms,
                cfg.vad_start_threshold,
                cfg.vad_end_threshold,
            );
            UtteranceGate::with_detector(
                true,
                cfg.preroll_ms,
                cfg.hold_ms,
                cfg.probe_ms,
                cfg.vad_start_threshold,
                cfg.vad_end_threshold,
                Box::new(SileroDetector::new(vad)),
                SAMPLE_RATE,
            )
        }
        Err(error) => {
            warn!(
                target: "asr",
                "Silero VAD unavailable at '{}' ({error:#}): falling back to the amplitude onset \
                 gate (STT_ONSET_PEAK={:.3}). LISTENING and barge-in are NOT detector-backed.",
                cfg.vad_model,
                cfg.onset_peak,
            );
            amplitude_gate(cfg)
        }
    }
}

/// The explicit amplitude fallback (100 ms chunk peak, historical thresholds).
fn amplitude_gate(cfg: &AsrConfig) -> UtteranceGate {
    UtteranceGate::new(
        cfg.gate_enabled,
        cfg.preroll_ms,
        cfg.hold_ms,
        cfg.onset_peak,
        cfg.onset_end_peak,
        SAMPLE_RATE,
    )
}

/// Build the default-off EOT shadow worker.
///
/// A missing model/feature is an explicit diagnostic gap, never a reason to
/// fail ASR or load a model implicitly. The test seam injects a detector.
fn create_shadow(cfg: &AsrConfig, detector: Option<Box<dyn EotDetector>>) -> Option<ShadowRuntime> {
    if !cfg.eot_shadow_enabled {
        return None;
    }
    let detector = match detector {
        Some(detector) => Some(detector),
        None if !cfg.eot_model_path.is_empty() && !cfg.eot_model_sha256.is_empty() => {
            match seneschal_eot::smart_turn::create_detector(
                &seneschal_eot::smart_turn::SmartTurnConfig {
                    model_path: cfg.eot_model_path.clone(),
                    model_sha256: cfg.eot_model_sha256.clone(),
                },
            ) {
                Ok(detector) => Some(detector),
                Err(error) => {
                    warn!(
                        target: "eot_shadow",
                        "Smart Turn unavailable ({error}); EOT shadow stays off"
                    );
                    None
                }
            }
        }
        None => {
            warn!(
                target: "eot_shadow",
                "EOT_SHADOW_ENABLED=1 but EOT_MODEL_PATH/EOT_MODEL_SHA256 are unset; shadow stays off"
            );
            None
        }
    }?;
    let session_id = format!(
        "asr-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0)
    );
    let config = ShadowRuntimeConfig {
        session_id,
        output_path: std::path::PathBuf::from(&cfg.eot_shadow_path),
        shadow: ShadowConfig {
            cadence_ms: cfg.eot_shadow_cadence_ms,
            context_ms: cfg.eot_shadow_context_ms,
            queue_capacity: cfg.eot_shadow_queue,
        },
    };
    match ShadowRuntime::start(config, detector) {
        Ok(runtime) => {
            info!(
                target: "eot_shadow",
                path = %cfg.eot_shadow_path,
                "EOT shadow observations enabled (telemetry only)"
            );
            Some(runtime)
        }
        Err(error) => {
            warn!(target: "eot_shadow", "could not start EOT shadow worker: {error}");
            None
        }
    }
}

/// Open the passive capture trace sink when recording derives one.
fn create_trace(cfg: &AsrConfig) -> Option<TraceWriter> {
    if cfg.eot_trace_path.trim().is_empty() {
        return None;
    }
    match TraceWriter::create(&cfg.eot_trace_path) {
        Ok(writer) => {
            info!(
                target: "eot_capture",
                path = %cfg.eot_trace_path,
                "EOT capture trace enabled"
            );
            Some(writer)
        }
        Err(error) => {
            warn!(target: "eot_capture", "could not create EOT capture trace: {error}");
            None
        }
    }
}

/// Exponential reconnect backoff, capped at 5 s.
fn reconnect_backoff(attempt: u32) -> Duration {
    const BASE_MS: u64 = 250;
    const MAX_MS: u64 = 5_000;
    let shift = attempt.min(5);
    Duration::from_millis(BASE_MS.saturating_mul(1 << shift).min(MAX_MS))
}

/// Open the realtime WebSocket with the optional bearer token.
async fn connect_session(cfg: &AsrConfig) -> Result<WsStream> {
    let url = cfg.websocket_url();
    let mut request = url
        .as_str()
        .into_client_request()
        .with_context(|| format!("invalid realtime WebSocket URL: {url}"))?;
    if !cfg.api_key.is_empty() {
        let value = HeaderValue::from_str(&format!("Bearer {}", cfg.api_key))
            .context("invalid STT_API_KEY")?;
        request.headers_mut().insert(AUTHORIZATION, value);
    }
    let (stream, _response) = tokio::time::timeout(cfg.connect_timeout, connect_async(request))
        .await
        .map_err(|_| anyhow!("timed out connecting to {url}"))?
        .with_context(|| format!("failed to connect to {url}"))?;
    Ok(stream)
}

/// Wait for the endpointing final of a held transport. Arms a deadline when
/// `awaiting_final_since` changes and returns when it fires.
struct FinalDeadline {
    timeout: Duration,
    armed_for: Option<Instant>,
    sleep: Option<Pin<Box<Sleep>>>,
}

impl FinalDeadline {
    fn new(timeout: Duration) -> Self {
        Self {
            timeout,
            armed_for: None,
            sleep: None,
        }
    }

    /// Re-arm from the current state; call once per loop iteration.
    fn sync(&mut self, state: &TurnState) {
        let wanted = state.awaiting_final_since.map(|start| start + self.timeout);
        if wanted == self.armed_for {
            return;
        }
        self.armed_for = wanted;
        self.sleep = wanted.map(|deadline| Box::pin(tokio::time::sleep_until(deadline)));
    }

    /// Await the armed deadline (never completes when unarmed).
    async fn wait(&mut self) {
        match self.sleep.as_mut() {
            Some(sleep) => sleep.as_mut().await,
            None => std::future::pending::<()>().await,
        }
    }
}

/// Drive one connected WebSocket until the command channel closes or the
/// transport fails.
async fn run_connected_session(
    ws: &mut WsStream,
    cfg: &AsrConfig,
    commands: &mut mpsc::Receiver<Command>,
    event_tx: &mpsc::Sender<SpeechEvent>,
    state: &mut TurnState,
    gate: &mut UtteranceGate,
) -> Result<()> {
    // The client only owns the EOU when gating is enabled. With the historical
    // continuous-stream mode there is no commit, so keep the configured server
    // endpointing as the final authority and document its known onset loss.
    let endpointing_ms = if cfg.gate_enabled {
        COMMIT_ENDPOINTING_MS
    } else {
        cfg.endpointing_ms
    };
    let update = protocol::session_update(SAMPLE_RATE, &cfg.language, endpointing_ms);
    ws.send(Message::text(update))
        .await
        .context("failed to send session.update")?;

    // An idle WebSocket is dropped by the server's read timeout, so keep it
    // alive with a no-op reset while nothing is being streamed. Consume the
    // immediate first tick so no reset races the `session.update`.
    let mut keepalive = tokio::time::interval(Duration::from_secs(cfg.keepalive_secs));
    keepalive.set_missed_tick_behavior(MissedTickBehavior::Delay);
    keepalive.tick().await;

    let mut final_deadline = FinalDeadline::new(Duration::from_millis(cfg.final_timeout_ms as u64));

    loop {
        final_deadline.sync(state);
        tokio::select! {
            command = commands.recv() => {
                match command {
                    None => return Ok(()),
                    Some(Command::Audio { offset, samples }) => {
                        send_gated(ws, event_tx, state, gate, &samples, offset, cfg).await?;
                    }
                }
            }
            _ = keepalive.tick() => {
                if cfg.gate_enabled && gate.is_idle() {
                    ws.send(Message::text(protocol::clear()))
                        .await
                        .context("failed to send the idle keepalive")?;
                }
            }
            _ = final_deadline.wait() => {
                recover_awaiting_final(ws, event_tx, state, gate, cfg).await?;
                final_deadline.armed_for = None;
                final_deadline.sleep = None;
            }
            message = ws.next() => {
                match message {
                    None => anyhow::bail!("realtime ASR WebSocket closed"),
                    Some(Ok(Message::Text(text))) => {
                        if let Some(audio) =
                            handle_event(&text, event_tx, state, gate).await?
                        {
                            // The previous final closed the old transport:
                            // reset it and replay the pending acoustic onset
                            // that arrived while it was in flight.
                            debug!(
                                target: "asr",
                                "Previous final received — resetting the stream and replaying the pending onset ({} ms)",
                                audio.len() * 1000 / SAMPLE_RATE,
                            );
                            ws.send(Message::text(protocol::clear()))
                                .await
                                .context("failed to reset the realtime ASR stream")?;
                            if !audio.is_empty() {
                                ws.send(Message::binary(encode_pcm16_le(&audio)))
                                    .await
                                    .context("failed to replay the pending utterance onset")?;
                            }
                            if state.commit_after_replay {
                                send_commit(ws, state).await?;
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        ws.send(Message::Pong(payload))
                            .await
                            .context("failed to answer the ASR WebSocket ping")?;
                    }
                    Some(Ok(Message::Close(_))) => {
                        anyhow::bail!("realtime ASR WebSocket sent a close frame");
                    }
                    Some(Ok(_)) => {}
                    Some(Err(error)) => return Err(error).context("realtime ASR WebSocket error"),
                }
            }
        }
    }
}

/// Commit the streamed audio of the current transport as one utterance.
///
/// Idempotent: the gate may report the same hold window more than once, and a
/// promoted pending transport commits after its replay without re-sending.
async fn send_commit(ws: &mut WsStream, state: &mut TurnState) -> Result<()> {
    if state.commit_sent || state.transport.is_none() {
        return Ok(());
    }
    ws.send(Message::text(protocol::commit()))
        .await
        .context("failed to commit the realtime ASR stream")?;
    state.commit_sent = true;
    state.awaiting_final_since.get_or_insert_with(Instant::now);
    debug!(
        target: "asr",
        "Utterance commit sent — waiting for the authoritative final"
    );
    Ok(())
}

/// Gate one chunk and transport what the gate decided.
///
/// Event ordering is part of the contract: on an acoustic onset the
/// `SpeechStart` is emitted *before* the transport is reset, so LISTENING and
/// barge-in never wait for the WebSocket or the model.
async fn send_gated(
    ws: &mut WsStream,
    event_tx: &mpsc::Sender<SpeechEvent>,
    state: &mut TurnState,
    gate: &mut UtteranceGate,
    samples: &[f32],
    offset: u64,
    cfg: &AsrConfig,
) -> Result<()> {
    if let Some(shadow) = state.eot_shadow.as_ref() {
        let _ = shadow.feed_audio(offset, samples);
    }
    let action = gate.step(samples);
    state.fed_samples = offset.saturating_add(samples.len() as u64);
    if state.eot_shadow.is_some() || state.eot_trace.is_some() {
        let observations = gate.drain_observations();
        if let Some(shadow) = state.eot_shadow.as_ref() {
            for observation in &observations {
                let _ = shadow.observe_probe(ProbeObservation {
                    sample: observation.sample,
                    level: observation.level,
                    below_end: observation.below_end,
                    holding: observation.holding,
                    active: observation.active,
                    turn_start_sample: observation.turn_start_sample,
                    segment_seq: observation.segment_seq,
                    turn_index: observation.turn_index,
                });
            }
        }
        if let Some(trace) = state.eot_trace.as_mut() {
            for observation in &observations {
                let event = TraceEvent::Probe {
                    sample: observation.sample,
                    segment_seq: observation.segment_seq,
                    level: observation.level,
                    below_end: observation.below_end,
                    holding: observation.holding,
                };
                if let Err(error) = trace.append(&event) {
                    warn!(target: "eot_capture", "EOT trace write failed: {error}");
                }
            }
        }
    }
    match action {
        GateAction::Silent => Ok(()),
        GateAction::Feed(audio) => {
            if state.pending.is_some() {
                if state.push_pending(&audio) {
                    return Ok(());
                }
                // The pending buffer is the bound on how long the old final may
                // remain in flight: recover now, before dropping the beginning
                // of the new utterance.
                warn!(
                    target: "asr",
                    "Pending acoustic onset reached its audio bound — forcing the transport recovery"
                );
                recover_awaiting_final(ws, event_tx, state, gate, cfg).await?;
            }
            ws.send(Message::binary(encode_pcm16_le(&audio)))
                .await
                .context("failed to send audio to the realtime ASR session")
        }
        GateAction::Open { audio } => {
            let onset = Instant::now();
            // A fresh stream per utterance: supersede the open turn and reset
            // the service's encoder/predictor state before replaying the onset.
            let superseded = state.event.is_some() || state.transport.is_some();
            if superseded {
                state.close(event_tx).await;
            }
            let seq = state.open_event(event_tx).await;
            let onset_sample = state.fed_samples;
            trace_speech_start(state, onset_sample, seq);
            state.begin_transport(seq, onset);
            state.awaiting_final_since = None;
            // If a transcript from the superseded stream can still be in
            // flight, ignore it until the server acknowledges the clear.
            state.awaiting_clear_ack = superseded;

            ws.send(Message::text(protocol::clear()))
                .await
                .context("failed to reset the realtime ASR stream")?;
            debug!(
                target: "performance",
                seq,
                "SpeechStart → clear sent (+{} µs)",
                onset.elapsed().as_micros(),
            );
            if !audio.is_empty() {
                ws.send(Message::binary(encode_pcm16_le(&audio)))
                    .await
                    .context("failed to send the utterance onset")?;
            }
            info!(
                target: "performance",
                seq,
                "Acoustic onset → SpeechStart emitted → stream reset + onset PCM sent ({} µs)",
                onset.elapsed().as_micros(),
            );
            Ok(())
        }
        GateAction::Resume { audio, pre_roll } => {
            // Speech resumed while the previous final is still in flight. If a
            // pending onset is already buffered, this is the same unsent
            // segment: append only the new tail and keep the original identity.
            // Replacing it (or aborting it) would drop speech that never
            // reached the service.
            if state.pending.is_some() {
                let tail = &audio[pre_roll.min(audio.len())..];
                if !state.push_pending(tail) {
                    warn!(
                        target: "asr",
                        "Pending acoustic onset reached its audio bound during resume — \
                         forcing the transport recovery"
                    );
                    recover_awaiting_final(ws, event_tx, state, gate, cfg).await?;
                    if !tail.is_empty() {
                        ws.send(Message::binary(encode_pcm16_le(tail)))
                            .await
                            .context("failed to send the resumed utterance tail")?;
                    }
                    if !gate.is_streaming() && !gate.is_idle() {
                        send_commit(ws, state).await?;
                    }
                }
                state.pending_ready_to_commit = false;
                return Ok(());
            }

            let onset = Instant::now();
            let seq = state.open_event(event_tx).await;
            let onset_sample = state.fed_samples;
            trace_speech_start(state, onset_sample, seq);
            state.pending_ready_to_commit = false;
            debug!(
                target: "asr",
                seq,
                buffered_ms = audio.len() * 1000 / SAMPLE_RATE,
                "Pending acoustic onset — waiting for the previous final before resetting"
            );
            state.pending = Some(PendingUtterance {
                event_seq: seq,
                onset,
                audio,
            });
            Ok(())
        }
        GateAction::Hold => {
            // The local detector reached its silence window. The unsent pending
            // onset is not on the transport yet: remember it and commit after
            // promotion. Otherwise commit the streamed utterance now; the
            // server final is then guaranteed and cannot wait on a server VAD
            // that disagrees with the client.
            if state.pending.is_some() {
                state.pending_ready_to_commit = true;
                debug!(
                    target: "asr",
                    "Turn hold while an onset is pending — commit will follow its replay"
                );
                return Ok(());
            }
            send_commit(ws, state).await?;
            debug!(
                target: "asr",
                "Turn hold: waiting for the committed final"
            );
            Ok(())
        }
    }
}

/// Recover a held transport whose endpointing final never arrived.
///
/// The old stream is reset, the pending acoustic onset (if any) is promoted and
/// replayed, and transcripts from the old epoch are rejected until the server
/// acknowledges the clear (`input_audio_buffer.cleared`). Without the epoch
/// guard a late final could be attached to the new segment.
async fn recover_awaiting_final(
    ws: &mut WsStream,
    event_tx: &mpsc::Sender<SpeechEvent>,
    state: &mut TurnState,
    gate: &mut UtteranceGate,
    cfg: &AsrConfig,
) -> Result<()> {
    let Some(since) = state.awaiting_final_since.take() else {
        return Ok(());
    };
    let pending_ms = state
        .pending
        .as_ref()
        .map(|pending| pending.audio.len() * 1000 / SAMPLE_RATE)
        .unwrap_or(0);
    warn!(
        target: "asr",
        waited_ms = since.elapsed().as_millis(),
        timeout_ms = cfg.final_timeout_ms,
        pending_ms,
        "No endpointing final within the recovery timeout — resetting the realtime stream"
    );

    if let Some(seq) = state.transport.take() {
        // Abandon the old transport. If a newer acoustic onset already opened
        // its own segment, this typed abort tells the pipeline the old segment's
        // content is unresolved (not an authoritative empty final). A late final
        // that still arrives before the clear acknowledgement is delivered under
        // this sequence rather than discarded.
        state.last_abandoned_seq = Some(seq);
        abort_end(event_tx, seq, SpeechAbortReason::FinalTimeout).await;
    }
    state.end_transport();
    state.awaiting_clear_ack = true;

    ws.send(Message::text(protocol::clear()))
        .await
        .context("failed to reset the realtime ASR stream after the final timeout")?;

    if let Some(pending) = state.pending.take() {
        debug!(
            target: "asr",
            seq = pending.event_seq,
            "Replaying the pending acoustic onset after the recovery reset"
        );
        promote_pending(state, gate, pending.event_seq, pending.onset);
        if !pending.audio.is_empty() {
            ws.send(Message::binary(encode_pcm16_le(&pending.audio)))
                .await
                .context("failed to replay the pending utterance onset")?;
        }
        if state.commit_after_replay {
            send_commit(ws, state).await?;
        }
    } else {
        // No pending onset: the acoustic turn is abandoned as well. The empty
        // end above already reset the pipeline; clear the local identity so
        // the next onset opens a clean segment (no duplicate empty end).
        state.event = None;
        state.event_started_at = None;
        gate.reset();
    }
    Ok(())
}

/// Map one JSON server event onto the pipeline's `SpeechEvent` stream.
///
/// Returns the audio of a pending acoustic onset when this event is the final
/// of the transport it superseded: the caller resets and replays it.
async fn handle_event(
    text: &str,
    event_tx: &mpsc::Sender<SpeechEvent>,
    state: &mut TurnState,
    gate: &mut UtteranceGate,
) -> Result<Option<Vec<f32>>> {
    let event = protocol::parse_event(text)?;
    let kind = protocol::event_type(&event).to_string();

    match kind.as_str() {
        "conversation.item.input_audio_transcription.delta" => {
            let delta = protocol::string_field(&event, "delta").unwrap_or_default();
            // The updated local NeMo image adds a complete `transcript`
            // snapshot. Prefer it: appending a `delta` cannot reconstruct
            // earlier-text rewrites (punctuation/capitalization corrections).
            let snapshot = protocol::string_field(&event, "transcript");
            let legacy_delta = snapshot.is_none();
            let next_text = match snapshot {
                Some(text) => text.to_string(),
                None => {
                    if delta.trim().is_empty() {
                        return Ok(None);
                    }
                    format!("{}{}", state.partial, delta)
                }
            };
            if next_text.trim().is_empty() {
                return Ok(None);
            }
            if state.awaiting_clear_ack {
                debug!(
                    target: "asr",
                    "Dropping a partial from the superseded stream until its clear is acknowledged"
                );
                return Ok(None);
            }
            let seq = match state.transport {
                Some(seq) => seq,
                None if state.open_on_delta => {
                    let seq = state.open_event(event_tx).await;
                    let onset_sample = state.fed_samples;
                    trace_speech_start(state, onset_sample, seq);
                    state.begin_transport(seq, Instant::now());
                    seq
                }
                None => {
                    debug!(
                        target: "asr",
                        "Partial without an acoustically opened transport — dropped"
                    );
                    return Ok(None);
                }
            };
            let first_delta = state.partial_revision == 0;
            state.partial = next_text;
            if state.pending.is_some() {
                // This text belongs to the transport that the pending onset
                // superseded; keep it for that final, never surface it as the
                // new utterance's live transcript and never advance the new
                // transport's revision.
                debug!(
                    target: "asr",
                    seq,
                    "Partial belongs to the superseded transport — kept for its final"
                );
                return Ok(None);
            }
            let revision = state.partial_revision.saturating_add(1);
            state.partial_revision = revision;
            let now = Instant::now();
            state
                .shadow
                .observe_partial(revision, &state.partial, legacy_delta, now);
            let audio_processed = protocol::number_field(&event, "audio_processed").unwrap_or(0.0);
            if first_delta && let Some(started) = state.event_started_at {
                info!(
                    target: "performance",
                    seq,
                    "Acoustic onset → first delta (+{} ms, audio_processed={audio_processed:.2})",
                    started.elapsed().as_millis()
                );
            }
            debug!(
                target: "asr",
                seq,
                revision,
                legacy_delta,
                audio_processed,
                "Partial: {}",
                state.partial
            );
            if legacy_delta {
                debug!(
                    target: "asr",
                    seq,
                    "Partial reconstructed by suffix append (legacy Nemotron image): \
                     earlier-text rewrites cannot be measured for this segment"
                );
            }
            emit(
                event_tx,
                SpeechEvent::Speech(PartialTranscript {
                    segment_seq: seq,
                    revision,
                    text: state.partial.clone(),
                    legacy_delta,
                }),
            )
            .await;
        }
        "conversation.item.input_audio_transcription.completed" => {
            if state.awaiting_clear_ack {
                // A final for the abandoned epoch can still be in flight. Its
                // identity is old but its text is real user speech: deliver it
                // under its own sequence; the pipeline adopts it as its own
                // turn. Duplicate empty finals are ignored.
                if let Some(seq) = state.last_abandoned_seq.take() {
                    let transcript =
                        protocol::string_field(&event, "transcript").unwrap_or_default();
                    if !transcript.trim().is_empty() {
                        info!(
                            target: "asr",
                            seq,
                            "Late final for the abandoned epoch — delivering it under its own segment"
                        );
                        emit(
                            event_tx,
                            SpeechEvent::SpeechEnd {
                                segment_seq: seq,
                                quality: TranscriptionQuality {
                                    text: transcript.trim().to_string(),
                                    no_speech_prob: 0.0,
                                    avg_logprob: 0.0,
                                    compression_ratio: 0.0,
                                },
                            },
                        )
                        .await;
                    }
                } else {
                    debug!(
                        target: "asr",
                        "Dropping a duplicate final from the superseded stream until its clear is acknowledged"
                    );
                }
                return Ok(None);
            }
            let transcript = protocol::string_field(&event, "transcript").unwrap_or_default();
            let had_pending = state.pending.is_some();
            let seq = match state.transport {
                Some(seq) => seq,
                None if state.open_on_delta && !transcript.trim().is_empty() && !had_pending => {
                    let seq = state.open_event(event_tx).await;
                    let onset_sample = state.fed_samples;
                    trace_speech_start(state, onset_sample, seq);
                    state.begin_transport(seq, Instant::now());
                    seq
                }
                None => {
                    // Empty finals without a turn are ignored (legacy reset
                    // paths); a pending onset always owns its own transport.
                    return Ok(None);
                }
            };
            let audio_processed = protocol::number_field(&event, "audio_processed").unwrap_or(0.0);
            let event_id = protocol::string_field(&event, "event_id").unwrap_or_default();
            if let Some(shadow) = state.eot_shadow.as_ref() {
                let sample = (audio_processed.max(0.0) * SAMPLE_RATE as f64) as u64;
                let _ = shadow.observe_final(sample);
            }
            let active_final = state.event == Some(seq);
            let receipt_sample = state.fed_samples;
            let receipt_ms = state
                .event_started_at
                .map(|started| started.elapsed().as_secs_f64() * 1_000.0);
            if let Some(trace) = state.eot_trace.as_mut() {
                let event = TraceEvent::Final {
                    sample: (audio_processed.max(0.0) * SAMPLE_RATE as f64) as u64,
                    segment_seq: seq,
                    receipt_sample,
                    receipt_ms,
                    audio_processed: Some(audio_processed),
                    non_empty: !transcript.trim().is_empty(),
                    stale: !active_final,
                    active: active_final,
                };
                if let Err(error) = trace.append(&event) {
                    warn!(target: "eot_capture", "EOT trace write failed: {error}");
                }
            }
            info!(
                target: "asr",
                seq,
                audio_processed,
                event_id,
                "Endpointing: {transcript}"
            );
            // Finalize metrics at actual `.completed` receipt, before any
            // downstream gate. The provider-owned tracker is the measurement
            // source; Control publication never affects it.
            let report = state.shadow.finalize(transcript.trim(), Instant::now());
            // A final for the superseded transport is stale: the pipeline drops
            // its SpeechEnd, and its shadow report must not be attributed to
            // the active segment either.
            state.end_transport();
            state.awaiting_final_since = None;
            if active_final {
                emit(event_tx, SpeechEvent::Shadow(report)).await;
            }
            emit(
                event_tx,
                SpeechEvent::SpeechEnd {
                    segment_seq: seq,
                    quality: TranscriptionQuality {
                        text: transcript.trim().to_string(),
                        no_speech_prob: 0.0,
                        avg_logprob: 0.0,
                        compression_ratio: 0.0,
                    },
                },
            )
            .await;

            if had_pending {
                // The final belongs to the superseded transport. The gate is
                // already tracking the new acoustic segment: do not idle it.
                // Promote the pending identity to the transport and let the
                // caller reset + replay its audio. Arm the clear acknowledgement
                // so a late old delta cannot be attributed to the promoted
                // transport before the server confirms the reset.
                let pending = state.pending.take().expect("had_pending was just checked");
                promote_pending(state, gate, pending.event_seq, pending.onset);
                state.awaiting_clear_ack = true;
                return Ok(Some(pending.audio));
            }
            state.event = None;
            state.event_started_at = None;
            state.pending_ready_to_commit = false;
            gate.on_final();
        }
        "error" => {
            anyhow::bail!("{}", protocol::error_message(&event));
        }
        "input_audio_buffer.cleared" => {
            // Our own reset acknowledgement: the stream and its model state are
            // gone. Any transcript still in flight from the previous epoch is
            // now impossible to confuse with the new one.
            state.awaiting_clear_ack = false;
            debug!(target: "asr", "Realtime ASR stream cleared");
        }
        "session.created" | "session.updated" | "input_audio_buffer.committed" => {
            debug!(target: "asr", "ASR realtime event: {text}");
        }
        other => {
            debug!(target: "asr", "Ignoring ASR realtime event '{other}'");
        }
    }
    Ok(None)
}

/// POST one complete utterance to the OpenAI-compatible REST route.
async fn transcribe_remote(
    client: &reqwest::Client,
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

/// Runtime constructor used by the main pipeline.
pub fn create_provider(config: &Config) -> Result<Box<dyn SttProvider>> {
    let cfg = AsrConfig::from_config(config)?;
    Ok(Box::new(NemotronAsrProvider::new(cfg)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use seneschal_core::stt::PartialShadowReport;

    const PENDING_LIMIT: usize = SAMPLE_RATE * 3;

    async fn recv_event(rx: &mut mpsc::Receiver<SpeechEvent>) -> SpeechEvent {
        tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("event must arrive within the test timeout")
            .expect("event channel must stay open")
    }

    async fn recv_shadow(rx: &mut mpsc::Receiver<SpeechEvent>) -> PartialShadowReport {
        match recv_event(rx).await {
            SpeechEvent::Shadow(report) => report,
            other => panic!("expected Shadow, got {other:?}"),
        }
    }

    fn gate(enabled: bool) -> UtteranceGate {
        UtteranceGate::new(
            enabled,
            crate::gate::DEFAULT_PREROLL_MS,
            crate::gate::DEFAULT_HOLD_MS,
            crate::gate::DEFAULT_ONSET_PEAK,
            crate::gate::DEFAULT_ONSET_END_PEAK,
            SAMPLE_RATE,
        )
    }

    fn state(gate_enabled: bool) -> TurnState {
        TurnState::new(gate_enabled, PENDING_LIMIT)
    }

    /// Simulate the acoustic onset the gate reports: the provider opens the
    /// event identity and marks the transport before sending the PCM.
    async fn onset(state: &mut TurnState, tx: &mpsc::Sender<SpeechEvent>) -> u64 {
        let seq = state.open_event(tx).await;
        state.begin_transport(seq, Instant::now());
        seq
    }

    #[tokio::test]
    async fn first_delta_after_onset_does_not_duplicate_start() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);
        onset(&mut state, &tx).await;

        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"Hola","audio_processed":0.16}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":" señor","audio_processed":0.32}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 1 }
        ));
        match recv_event(&mut rx).await {
            SpeechEvent::Speech(p) => {
                assert_eq!(p.text, "Hola");
                assert_eq!(p.segment_seq, 1);
                assert_eq!(p.revision, 1);
                assert!(p.legacy_delta, "old-style suffix events are marked legacy");
            }
            other => panic!("expected Speech, got {other:?}"),
        }
        match recv_event(&mut rx).await {
            SpeechEvent::Speech(p) => {
                assert_eq!(p.text, "Hola señor");
                assert_eq!(p.segment_seq, 1);
                assert_eq!(p.revision, 2);
                assert!(p.legacy_delta);
            }
            other => panic!("expected Speech, got {other:?}"),
        }
        assert!(
            rx.try_recv().is_err(),
            "a delta must never emit a duplicate SpeechStart"
        );
        assert_eq!(state.event, Some(1));
        assert_eq!(state.transport, Some(1));
    }

    /// An unpatched server sends a full replacement in `delta` (no snapshot)
    /// when the hypothesis no longer extends the previous one. The client
    /// cannot distinguish that from a suffix, so it must flag the partial as
    /// legacy and count it as degraded instead of presenting the append as
    /// faithful rewrite telemetry.
    #[tokio::test]
    async fn legacy_full_replacement_delta_is_marked_degraded() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);
        onset(&mut state, &tx).await;

        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"hola"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"Hola, ¿qué tal?"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"Hola, ¿qué tal?"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 1 }
        ));
        for revision in 1..=2 {
            match recv_event(&mut rx).await {
                SpeechEvent::Speech(p) => {
                    assert_eq!(p.revision, revision);
                    assert!(
                        p.legacy_delta,
                        "a delta without a snapshot is never faithful telemetry"
                    );
                }
                other => panic!("expected Speech, got {other:?}"),
            }
        }
        let report = recv_shadow(&mut rx).await;
        assert_eq!(report.partial_count, 2);
        assert_eq!(
            report.legacy_delta_count, 2,
            "consumers must be able to reject legacy rewrite metrics"
        );
        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechEnd { segment_seq: 1, .. }
        ));
    }

    #[tokio::test]
    async fn snapshot_delta_rewrites_earlier_text() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);
        onset(&mut state, &tx).await;

        for (delta, snapshot) in [
            ("hola", "hola"),
            (" que tal", "hola que tal"),
            // Upstream sends the complete replacement in `delta` when the
            // hypothesis no longer extends the previous one; `transcript` is
            // the additive snapshot that makes it unambiguous.
            ("Hola, ¿qué tal?", "Hola, ¿qué tal?"),
            ("", "Hola, ¿qué tal?"),
        ] {
            handle_event(
                &serde_json::json!({
                    "type": "conversation.item.input_audio_transcription.delta",
                    "delta": delta,
                    "transcript": snapshot,
                    "audio_processed": 0.3,
                })
                .to_string(),
                &tx,
                &mut state,
                &mut gate,
            )
            .await
            .unwrap();
        }
        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 1 }
        ));
        let mut seen = Vec::new();
        for _ in 0..4 {
            match recv_event(&mut rx).await {
                SpeechEvent::Speech(p) => {
                    assert_eq!(p.segment_seq, 1);
                    assert!(!p.legacy_delta, "a complete snapshot is not legacy");
                    seen.push((p.revision, p.text));
                }
                other => panic!("expected Speech, got {other:?}"),
            }
        }
        assert_eq!(
            seen,
            vec![
                (1, "hola".to_string()),
                (2, "hola que tal".to_string()),
                (3, "Hola, ¿qué tal?".to_string()),
                (4, "Hola, ¿qué tal?".to_string()),
            ]
        );
        assert_eq!(state.partial, "Hola, ¿qué tal?", "no concatenated rewrite");
        assert_eq!(state.partial_revision, 4);
    }

    #[tokio::test]
    async fn partial_revisions_are_monotonic_and_reset_with_transport() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);
        onset(&mut state, &tx).await;
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"uno","transcript":"uno"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":" dos","transcript":"uno dos"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"Uno dos."}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 1 }
        ));
        for expected in [(1, "uno"), (2, "uno dos")] {
            match recv_event(&mut rx).await {
                SpeechEvent::Speech(p) => {
                    assert_eq!((p.revision, p.text.as_str()), expected);
                    assert_eq!(p.segment_seq, 1);
                }
                other => panic!("expected Speech, got {other:?}"),
            }
        }
        let report = recv_shadow(&mut rx).await;
        assert_eq!(report.partial_count, 2);
        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechEnd { segment_seq: 1, .. }
        ));

        // A new acoustic transport starts again at revision 1 with no text
        // leaking from the finalized segment.
        onset(&mut state, &tx).await;
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"nuevo","transcript":"nuevo"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 2 }
        ));
        match recv_event(&mut rx).await {
            SpeechEvent::Speech(p) => {
                assert_eq!(p.segment_seq, 2);
                assert_eq!(p.revision, 1);
                assert_eq!(p.text, "nuevo");
            }
            other => panic!("expected Speech, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn delta_precedes_final_and_late_delta_is_dropped() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);
        onset(&mut state, &tx).await;
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"uno","transcript":"uno"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"Uno."}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":" tarde","transcript":"uno tarde"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 1 }
        ));
        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::Speech(p) if p.text == "uno"
        ));
        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::Shadow(report) if report.segment_seq == 1
        ));
        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechEnd { segment_seq: 1, .. }
        ));
        assert!(
            rx.try_recv().is_err(),
            "a delta after the final cannot reopen or contaminate the segment"
        );
        assert_eq!(state.partial, "", "the final cleared the partial text");
    }

    /// `STT_GATE_ENABLED=0`: the historical text-gated opening is preserved.
    #[tokio::test]
    async fn gate_disabled_opens_on_the_first_delta() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(false);
        let mut gate = gate(false);

        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"Hola","audio_processed":0.2}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 1 }
        ));
        assert!(matches!(recv_event(&mut rx).await, SpeechEvent::Speech(_)));
    }

    #[tokio::test]
    async fn completed_closes_turn_and_next_onset_starts_a_new_one() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);
        onset(&mut state, &tx).await;

        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"uno","audio_processed":0.2}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"Uno.","audio_processed":1.2,"event_id":"event_9"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 1 }
        ));
        assert!(matches!(recv_event(&mut rx).await, SpeechEvent::Speech(_)));
        let report = recv_shadow(&mut rx).await;
        assert_eq!(report.segment_seq, 1);
        assert_eq!(report.partial_count, 1);
        assert_eq!(report.last_revision, 1);
        match recv_event(&mut rx).await {
            SpeechEvent::SpeechEnd {
                segment_seq,
                quality,
            } => {
                assert_eq!(segment_seq, 1);
                assert_eq!(quality.text, "Uno.");
                assert_eq!(quality.no_speech_prob, 0.0);
            }
            other => panic!("expected SpeechEnd, got {other:?}"),
        }
        assert_eq!(state.event, None);
        assert_eq!(state.transport, None);

        // The next acoustic onset opens a fresh sequence, not a text-driven one.
        onset(&mut state, &tx).await;
        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 2 }
        ));
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"dos","audio_processed":1.5}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        assert!(matches!(recv_event(&mut rx).await, SpeechEvent::Speech(_)));
        assert_eq!(state.partial, "dos");
    }

    /// The server may skip partials: the final must reuse the acoustic onset's
    /// sequence instead of emitting an extra `SpeechStart`.
    #[tokio::test]
    async fn completed_without_delta_reuses_the_onset_segment_seq() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);
        onset(&mut state, &tx).await;

        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"Directo.","audio_processed":0.8}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 1 }
        ));
        let report = recv_shadow(&mut rx).await;
        assert_eq!(report.segment_seq, 1);
        assert_eq!(report.partial_count, 0);
        assert_eq!(report.first_partial_latency_ms, None);
        match recv_event(&mut rx).await {
            SpeechEvent::SpeechEnd {
                segment_seq,
                quality,
            } => {
                assert_eq!(segment_seq, 1);
                assert_eq!(quality.text, "Directo.");
            }
            other => panic!("expected SpeechEnd, got {other:?}"),
        }
        assert_eq!(state.event, None);
    }

    /// A blip that triggered an acoustic onset but produced no text is closed
    /// with an empty final (NoSpeechGate drops it; the pipeline leaves
    /// LISTENING and never launches the LLM).
    #[tokio::test]
    async fn unconfirmed_onset_aborts_with_empty_end() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);
        onset(&mut state, &tx).await;

        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"","audio_processed":0.4}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 1 }
        ));
        let report = recv_shadow(&mut rx).await;
        assert_eq!(report.segment_seq, 1);
        assert_eq!(report.partial_count, 0);
        match recv_event(&mut rx).await {
            SpeechEvent::SpeechEnd {
                segment_seq,
                quality,
            } => {
                assert_eq!(segment_seq, 1);
                assert!(quality.text.is_empty());
            }
            other => panic!("expected empty SpeechEnd, got {other:?}"),
        }
        assert_eq!(state.event, None);
    }

    #[tokio::test]
    async fn empty_completed_without_turn_is_ignored() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);

        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"","audio_processed":0.4}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(rx.try_recv().is_err());
        assert_eq!(state.event, None);
    }

    #[tokio::test]
    async fn transport_failure_aborts_the_open_turn_with_typed_provenance() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        onset(&mut state, &tx).await;
        state.close(&tx).await;

        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 1 }
        ));
        match recv_event(&mut rx).await {
            SpeechEvent::SpeechAborted {
                segment_seq,
                reason,
            } => {
                assert_eq!(segment_seq, 1);
                assert_eq!(reason, SpeechAbortReason::TransportFailure);
            }
            other => panic!("expected typed SpeechAborted, got {other:?}"),
        }
        assert_eq!(state.event, None);
        assert_eq!(state.transport, None);
    }

    /// The previous final must keep the previous transport identity even after
    /// a new acoustic onset already emitted its own `SpeechStart`. The pending
    /// audio is replayed only once that final arrived.
    #[tokio::test]
    async fn previous_final_keeps_previous_transport_seq_after_new_onset() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);

        // Transport 1 is open and holding; the user starts a new utterance.
        let first = onset(&mut state, &tx).await;
        state.partial.push_str("vieja");
        let second = state.open_event(&tx).await;
        state.pending = Some(PendingUtterance {
            event_seq: second,
            onset: Instant::now(),
            audio: vec![0.25; 1_600],
        });
        assert_eq!(state.transport, Some(first));

        // The old final arrives while transport 1 is still the streamed one.
        let replay = handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"Vieja.","audio_processed":1.2}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 1 }
        ));
        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 2 }
        ));
        match recv_event(&mut rx).await {
            SpeechEvent::SpeechEnd {
                segment_seq,
                quality,
            } => {
                assert_eq!(segment_seq, 1, "the old final keeps the old seq");
                assert_eq!(quality.text, "Vieja.");
            }
            other => panic!("expected the old SpeechEnd, got {other:?}"),
        }
        assert_eq!(replay.as_deref(), Some(&[0.25f32; 1_600][..]));
        assert_eq!(state.event, Some(2));
        assert_eq!(state.transport, Some(2));
        assert!(state.pending.is_none());

        // The pending final armed the clear-ack guard; the server confirms the
        // reset before the promoted transport's deltas become valid.
        handle_event(
            r#"{"type":"input_audio_buffer.cleared"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        // Deltas of the promoted transport belong to seq 2.
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"nueva","audio_processed":0.2}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        match recv_event(&mut rx).await {
            SpeechEvent::Speech(p) => {
                assert_eq!(p.text, "nueva");
                assert_eq!(p.segment_seq, 2);
                assert_eq!(p.revision, 1);
            }
            other => panic!("expected Speech, got {other:?}"),
        }
    }

    /// A pending old final arms the clear-ack guard on the normal hold/resume
    /// path too: a late old delta is rejected until the server confirms the
    /// reset, and the promoted transport starts at revision 1.
    #[tokio::test]
    async fn pending_final_clear_ack_rejects_old_partials() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);

        let _first = onset(&mut state, &tx).await;
        state.partial.push_str("viejo");
        let second = state.open_event(&tx).await;
        state.pending = Some(PendingUtterance {
            event_seq: second,
            onset: Instant::now(),
            audio: Vec::new(),
        });

        let replay = handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"Viejo."}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        assert!(replay.is_some());
        assert!(state.awaiting_clear_ack);
        assert_eq!(state.transport, Some(second));

        // Before the clear acknowledgement every delta still belongs to the
        // abandoned epoch and must not advance the promoted transport.
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"viejo tarde","transcript":"viejo tarde"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        assert!(state.partial.is_empty());
        assert_eq!(state.partial_revision, 0);

        handle_event(
            r#"{"type":"input_audio_buffer.cleared"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"nuevo","transcript":"nuevo"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();

        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 1 }
        ));
        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechStart { segment_seq: 2 }
        ));
        assert!(matches!(
            recv_event(&mut rx).await,
            SpeechEvent::SpeechEnd { segment_seq: 1, .. }
        ));
        match recv_event(&mut rx).await {
            SpeechEvent::Speech(p) => {
                assert_eq!(p.segment_seq, 2);
                assert_eq!(p.revision, 1);
                assert_eq!(p.text, "nuevo");
            }
            other => panic!("expected the promoted transport's first partial, got {other:?}"),
        }
    }

    /// After a forced recovery the old epoch's transcripts are rejected until
    /// the server acknowledges the clear; the new segment never receives them.
    #[tokio::test]
    async fn late_final_before_clear_ack_is_dropped() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);
        onset(&mut state, &tx).await;
        state.awaiting_clear_ack = true;

        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"viejo","audio_processed":0.5}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"viejo","audio_processed":0.5}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        assert!(
            rx.try_recv().is_ok(),
            "the acoustic start is the only event so far"
        );
        assert!(rx.try_recv().is_err(), "late old-epoch events are dropped");
        assert_eq!(state.transport, Some(1), "the new transport is untouched");
        assert!(state.partial.is_empty());

        handle_event(
            r#"{"type":"input_audio_buffer.cleared"}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        assert!(!state.awaiting_clear_ack);

        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.delta","delta":"nuevo","audio_processed":0.2}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        match recv_event(&mut rx).await {
            SpeechEvent::Speech(p) => {
                assert_eq!(p.text, "nuevo");
                assert_eq!(p.segment_seq, 1);
                assert_eq!(p.revision, 1);
            }
            other => panic!("expected Speech, got {other:?}"),
        }
    }

    /// The server final that follows a held turn returns the gate to idle, so
    /// the next utterance is opened on a fresh stream.
    #[tokio::test]
    async fn completed_returns_a_held_gate_to_idle() {
        let (tx, _rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);
        onset(&mut state, &tx).await;

        // Open and let the trailing silence reach the hold window.
        let speech = vec![0.2f32; SAMPLE_RATE / 10];
        let silence = vec![0.0f32; SAMPLE_RATE / 10];
        assert!(matches!(gate.step(&speech), GateAction::Open { .. }));
        for _ in 0..12 {
            gate.step(&silence);
        }
        assert!(!gate.is_streaming());

        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"Hola.","audio_processed":1.0}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        assert_eq!(gate.phase(), crate::gate::GatePhase::Idle);
    }

    /// The service may endpoint before the local hold window. The final still
    /// returns the gate to idle so the ongoing detector can open the next
    /// acoustic segment instead of streaming into a closed turn.
    #[tokio::test]
    async fn final_while_streaming_returns_the_gate_to_idle() {
        let (tx, _rx) = mpsc::channel(8);
        let mut state = state(true);
        let mut gate = gate(true);
        onset(&mut state, &tx).await;

        let speech = vec![0.2f32; SAMPLE_RATE / 10];
        assert!(matches!(gate.step(&speech), GateAction::Open { .. }));
        assert!(gate.is_streaming());

        handle_event(
            r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"Hola.","audio_processed":1.0}"#,
            &tx,
            &mut state,
            &mut gate,
        )
        .await
        .unwrap();
        assert_eq!(gate.phase(), crate::gate::GatePhase::Idle);
    }

    /// If the pending utterance already reached its own hold window before the
    /// previous final arrived, the promoted transport must get a fresh
    /// endpointing-final deadline; otherwise a silent replay would stall.
    #[test]
    fn promoted_transport_rearms_the_recovery_timeout_when_already_holding() {
        let chunk = vec![0.2f32; SAMPLE_RATE / 10];
        let silence = vec![0.0f32; SAMPLE_RATE / 10];

        let mut held = gate(true);
        assert!(matches!(held.step(&chunk), GateAction::Open { .. }));
        for _ in 0..12 {
            held.step(&silence);
        }
        assert!(!held.is_streaming());

        let mut held_state = state(true);
        promote_pending(&mut held_state, &held, 2, Instant::now());
        assert_eq!(held_state.transport, Some(2));
        assert!(
            held_state.awaiting_final_since.is_some(),
            "a held promoted transport needs its own final timeout"
        );

        let mut streaming = gate(true);
        assert!(matches!(streaming.step(&chunk), GateAction::Open { .. }));
        let mut streaming_state = state(true);
        promote_pending(&mut streaming_state, &streaming, 3, Instant::now());
        assert_eq!(streaming_state.transport, Some(3));
        assert!(
            streaming_state.awaiting_final_since.is_none(),
            "a streaming transport is not waiting for a final yet"
        );
    }

    #[test]
    fn reconnect_backoff_is_bounded() {
        assert_eq!(reconnect_backoff(0), Duration::from_millis(250));
        assert_eq!(reconnect_backoff(1), Duration::from_millis(500));
        assert_eq!(reconnect_backoff(5), Duration::from_millis(5_000));
        assert_eq!(reconnect_backoff(20), Duration::from_millis(5_000));
    }

    #[tokio::test]
    async fn provider_starts_a_session_for_audio_chunks() {
        let config = Config::from_env().unwrap();
        let cfg = AsrConfig::from_config(&config).unwrap();
        let mut provider = NemotronAsrProvider::new(cfg).unwrap();
        let (tx, _rx) = mpsc::channel(1);
        provider.ensure_session(tx);
        let session = provider.session.as_ref().unwrap().clone();

        session
            .send(Command::Audio {
                offset: 0,
                samples: vec![0.1, 0.2, 0.3, 0.4],
            })
            .await
            .unwrap();
        assert!(!session.is_closed());
    }
}
