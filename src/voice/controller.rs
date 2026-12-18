//! Linear voice-turn controller.
//!
//! This is the replacement for the old `AudioEvents` + conversation logic in
//! `main.rs`. It implements the Pipecat-style front half of the pipeline:
//!
//! ```text
//! SpeechStart ──► barge-in, Listening
//! UtteranceReady ──► owns the segment PCM
//! SpeechEnd ──► NoSpeechGate + speaker/mode gate ──► TranscriptReady
//! ```
//!
//! It deliberately does not assemble logical turns across segments, publish
//! partial transcripts, snapshot late finals or reconcile epochs. The ASR
//! worker is FIFO, so each closed utterance is dispatched exactly once, in
//! acoustic order. The LLM, sentence-splitter and TTS actors are reused
//! unchanged downstream.
//!
//! Barge-in cancels LLM/TTS only; it never cancels VAD/ASR or a queued
//! transcription.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use super::backchannel::BackchannelPlayer;
use super::eot::{TurnEotScorer, from_config as load_eot_scorer};
use super::policy::{
    PendingTurn, TurnAction, TurnFinalTiming, TurnPolicy, TurnPolicyConfig, TurnProfile,
    is_backchannel,
};
use crate::config::Config;
use seneschal_common::settings::HotSettings;
use seneschal_common::tools::{ConversationMode, SharedConversationMode};
use seneschal_common::tui_events::{PipelineState as TuiPipelineState, TuiEvent, TuiEventTx};
use seneschal_core::audio::ambient_buffer::{AmbientBuffer, has_referential};
use seneschal_core::audio::buffer::AudioBuffer;
use seneschal_core::audio::filler::FillerController;
use seneschal_core::pipeline::{
    AnnouncementWindow, CONTROLLED_TURN_BASE, DispatchOrigin, PipelineEvents, PipelineFrame,
    PipelineState,
};
use seneschal_core::stt::{NoSpeechGate, SpeechEvent};
use seneschal_extras::analysis::identity::{IdentityAnalyzer, IdentityResult};

/// Maximum rolling PCM kept for legacy providers whose final carries no audio.
pub const MAX_SPEECH_BUFFER_SECS: u32 = 30;

/// Upper bound for the dedicated legacy segment buffer. Large enough for a
/// multi-minute utterance; the rolling pre-roll ring above is much smaller.
pub const MAX_LEGACY_SEGMENT_SECS: u32 = 300;

/// Broadcast payload used when an onset happens while no LLM turn is active.
/// It matches no turn id, so a late TTS observation of this barge-in cannot
/// idle a turn that started after the onset.
pub const CANCEL_NO_ACTIVE_TURN: u64 = u64::MAX;

/// Input handled by the controller.
#[derive(Debug)]
pub enum VoiceInput {
    /// Mono PCM at the configured sample rate. Only needed for legacy providers
    /// whose `SpeechEnd` has no `UtteranceReady` PCM; queue-backed providers
    /// always carry the segment audio in the event.
    Audio(Vec<f32>),
    /// Acoustic/terminal event from `crates/asr`.
    Speech(SpeechEvent),
    /// Explicit barge-in from Control or shutdown.
    BargeIn,
    /// Stop accepting new audio and cancel the current response.
    Shutdown,
}

/// Dependencies of the controller. All handles are shared with the rest of the
/// process; the controller owns only its per-turn state.
pub struct VoiceControllerDeps {
    pub transcript_tx: mpsc::Sender<PipelineFrame>,
    pub events: Arc<PipelineEvents>,
    pub state_tx: Arc<watch::Sender<PipelineState>>,
    pub state_rx: watch::Receiver<PipelineState>,
    pub tui_tx: Option<TuiEventTx>,
    pub play_cancel: Arc<AtomicBool>,
    pub announcement_window: Arc<Mutex<AnnouncementWindow>>,
    pub conv_mode: SharedConversationMode,
    pub ambient_buffer: Arc<Mutex<AmbientBuffer>>,
    pub no_speech_gate: NoSpeechGate,
    pub identity_analyzer: Option<Arc<Mutex<IdentityAnalyzer>>>,
    pub filler_controller: Option<Arc<FillerController>>,
    /// Short listener signals ("Mmm.", "¿Quieres continuar?"). `None` in tests
    /// and headless harnesses that do not exercise audio playback.
    pub backchannel: Option<Arc<BackchannelPlayer>>,
    pub config: Config,
    pub hot_settings: Arc<Mutex<HotSettings>>,
    pub t_vad_end: Arc<Mutex<Option<Instant>>>,
    pub last_speech_at: Arc<Mutex<Instant>>,
    pub non_user_streak: Arc<Mutex<u8>>,
    /// Sample rate of the PCM delivered in [`VoiceInput::Audio`].
    pub source_sample_rate: u32,
}

/// Final transcript waiting for the user to stop speaking before dispatch.
struct PendingFinal {
    /// First acoustic sequence of the logical turn; also the stable turn id
    /// handed to the LLM.
    segment_seq: u64,
    /// Last acoustic sequence of the logical turn (acoustic-order watermark).
    last_segment_seq: u64,
    /// Every acoustic sequence merged into this logical turn, for late-final
    /// duplicate detection.
    segment_seqs: Vec<u64>,
    /// Sequence whose PCM speaker verification consumes (longest segment).
    representative_seq: u64,
    text: String,
    audio: Arc<Vec<f32>>,
    is_active: bool,
}

/// The voice-turn controller.
pub struct VoiceController {
    transcript_tx: mpsc::Sender<PipelineFrame>,
    events: Arc<PipelineEvents>,
    cancel_rx: broadcast::Receiver<u64>,
    state_tx: Arc<watch::Sender<PipelineState>>,
    state_rx: watch::Receiver<PipelineState>,
    tui_tx: Option<TuiEventTx>,
    play_cancel: Arc<AtomicBool>,
    announcement_window: Arc<Mutex<AnnouncementWindow>>,
    conv_mode: SharedConversationMode,
    ambient_buffer: Arc<Mutex<AmbientBuffer>>,
    no_speech_gate: NoSpeechGate,
    identity_analyzer: Option<Arc<Mutex<IdentityAnalyzer>>>,
    filler_controller: Option<Arc<FillerController>>,
    config: Config,
    hot_settings: Arc<Mutex<HotSettings>>,
    t_vad_end: Arc<Mutex<Option<Instant>>>,
    last_speech_at: Arc<Mutex<Instant>>,
    non_user_streak: Arc<Mutex<u8>>,
    source_sample_rate: u32,

    // ── Per-session acoustic state ────────────────────────────────────────────
    active_segment_seq: u64,
    t_speech_start: Option<Instant>,
    speech_open: bool,
    speech_buffer: AudioBuffer,
    /// PCM for the current legacy segment, accumulated from `VoiceInput::Audio`
    /// independently of the rolling pre-roll ring (which can wrap).
    legacy_audio: Vec<f32>,
    /// Complete PCM for every closed utterance, keyed by acoustic sequence.
    utterance_audio: BTreeMap<u64, Arc<Vec<f32>>>,
    /// Acoustic close timestamp for every closed utterance.
    utterance_closed_at: BTreeMap<u64, Instant>,
    /// In-flight early EOT scan, started at the acoustic close.
    eot_tasks: BTreeMap<u64, JoinHandle<Option<f32>>>,
    /// In-flight speaker verification started after an accepted final is
    /// reviewed, so the common hold hides the embedding cost.
    speaker_tasks: BTreeMap<u64, JoinHandle<IdentityResult>>,
    /// Completed logical turns waiting for the interrupting utterance to
    /// close, in acoustic order.
    pending_finals: VecDeque<PendingFinal>,
    /// Highest segment sequence already dispatched. Duplicate/late finals for
    /// an older sequence are ignored.
    max_delivered: u64,
    /// Turn id handed to the LLM actor but not yet reflected in the FSM as
    /// `Thinking`/`Speaking`. Lets an onset that races the actor cancel it.
    pending_turn_id: Option<u64>,

    // ── Conversational turn policy ───────────────────────────────────────────
    /// Logical turn assembly across acoustic segments (`TURN_POLICY`).
    turn_policy: TurnPolicy,
    /// Deadline that commits the held logical turn. `None` while the user is
    /// speaking, no final is latched, or the policy is legacy.
    turn_deadline: Option<Instant>,
    /// Optional audio EOT scorer (Smart Turn). `None` = timing-only fallback.
    eot_scorer: Option<Arc<dyn TurnEotScorer>>,
    /// Short listener signals during a hold.
    backchannel: Option<Arc<BackchannelPlayer>>,
    /// Next soft listener signal, if the turn is held long enough.
    backchannel_deadline: Option<Instant>,
    backchannel_sent: bool,
    /// Re-engage phrase already played for the current hold.
    reengaged: bool,
    /// Adaptive interruption waiting for its transcript/timeout.
    pending_interruption: Option<u64>,
    interruption_deadline: Option<Instant>,
    /// The adaptive timer already cancelled the assistant; a late backchannel
    /// transcript must not become a new user turn.
    interruption_cancelled: bool,
    /// Timestamp of the last authoritative final in the held turn, used to
    /// learn the user's continuation-pause distribution.
    last_final_at: Option<Instant>,
    /// EMA of observed continuation pauses (ms).
    pause_ema_ms: Option<f64>,
    /// Number of continuation pauses observed this session.
    pause_samples: u32,
}

impl VoiceController {
    pub fn new(deps: VoiceControllerDeps) -> Self {
        let cancel_rx = deps.events.barge_in_tx.subscribe();
        let turn_policy = TurnPolicy::new(TurnPolicyConfig::from_config(&deps.config));
        // Legacy does not consult EOT at all; do not load a model for it.
        let eot_scorer = if turn_policy.profile() == TurnProfile::Legacy {
            None
        } else {
            load_eot_scorer(&deps.config)
        };
        info!(
            target: "voice",
            profile = ?turn_policy.profile(),
            grace_ms = deps.config.turn_commit_grace_ms,
            max_hold_ms = deps.config.turn_max_hold_ms,
            eot_scorer = eot_scorer.is_some(),
            "Conversational turn policy configured"
        );
        Self {
            transcript_tx: deps.transcript_tx,
            events: deps.events,
            cancel_rx,
            state_tx: deps.state_tx,
            state_rx: deps.state_rx,
            tui_tx: deps.tui_tx,
            play_cancel: deps.play_cancel,
            announcement_window: deps.announcement_window,
            conv_mode: deps.conv_mode,
            ambient_buffer: deps.ambient_buffer,
            no_speech_gate: deps.no_speech_gate,
            identity_analyzer: deps.identity_analyzer,
            filler_controller: deps.filler_controller,
            config: deps.config,
            hot_settings: deps.hot_settings,
            t_vad_end: deps.t_vad_end,
            last_speech_at: deps.last_speech_at,
            non_user_streak: deps.non_user_streak,
            source_sample_rate: deps.source_sample_rate,
            active_segment_seq: 0,
            t_speech_start: None,
            speech_open: false,
            speech_buffer: AudioBuffer::new(deps.source_sample_rate, MAX_SPEECH_BUFFER_SECS),
            legacy_audio: Vec::new(),
            utterance_audio: BTreeMap::new(),
            utterance_closed_at: BTreeMap::new(),
            eot_tasks: BTreeMap::new(),
            speaker_tasks: BTreeMap::new(),
            pending_finals: VecDeque::new(),
            max_delivered: 0,
            pending_turn_id: None,
            turn_policy,
            turn_deadline: None,
            eot_scorer,
            backchannel: deps.backchannel,
            backchannel_deadline: None,
            backchannel_sent: false,
            reengaged: false,
            pending_interruption: None,
            interruption_deadline: None,
            interruption_cancelled: false,
            last_final_at: None,
            pause_ema_ms: None,
            pause_samples: 0,
        }
    }

    /// Run the controller until the input channel closes.
    pub async fn run(mut self, mut input_rx: mpsc::Receiver<VoiceInput>) {
        loop {
            let next_deadline = self.next_timer_deadline();
            tokio::select! {
                input = input_rx.recv() => {
                    match input {
                        Some(input) => self.handle_input(input).await,
                        None => return,
                    }
                }
                _ = async move {
                    if let Some(deadline) = next_deadline {
                        tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    self.handle_timer().await;
                }
                cancel = self.cancel_rx.recv() => {
                    if matches!(cancel, Ok(0) | Err(_)) {
                        // Manual barge-in from Control/remote/shutdown bypasses
                        // `VoiceInput`. Re-broadcast it as a targeted cancel when
                        // a turn is known: a wildcard while idle must not cancel
                        // a transcript that starts later.
                        let target = match &*self.state_rx.borrow() {
                            PipelineState::Thinking { utterance_id }
                            | PipelineState::Speaking { utterance_id } => Some(*utterance_id),
                            _ => self.pending_turn_id,
                        };
                        if let Some(id) = target {
                            self.events.barge_in_tx.send(id).ok();
                        }
                        self.pending_turn_id = None;
                        self.announcement_window.lock().unwrap().end_turn();
                        self.idle_if_no_turn();
                    }
                }
                result = self.state_rx.changed() => {
                    if result.is_err() {
                        return;
                    }
                    let state = self.state_rx.borrow().clone();
                    match state {
                        PipelineState::Idle => {
                            // The LLM/TTS actors returned to Idle; a queued final
                            // can now start the next turn.
                            self.pending_turn_id = None;
                            self.drain_pending().await;
                        }
                        PipelineState::Thinking { utterance_id }
                        | PipelineState::Speaking { utterance_id }
                            if self.pending_turn_id == Some(utterance_id) =>
                        {
                            self.pending_turn_id = None;
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    async fn handle_input(&mut self, input: VoiceInput) {
        match input {
            VoiceInput::Audio(pcm) => {
                if pcm.is_empty() {
                    return;
                }
                self.speech_buffer.push(&pcm);
                if self.speech_open {
                    self.legacy_audio.extend_from_slice(&pcm);
                    let max = self.source_sample_rate as usize * MAX_LEGACY_SEGMENT_SECS as usize;
                    if self.legacy_audio.len() > max {
                        let excess = self.legacy_audio.len() - max;
                        self.legacy_audio.drain(..excess);
                        warn!(
                            target: "voice",
                            "Legacy segment buffer exceeded {MAX_LEGACY_SEGMENT_SECS}s; truncated"
                        );
                    }
                }
            }
            VoiceInput::Speech(event) => self.handle_speech(event).await,
            VoiceInput::BargeIn => {
                self.request_barge_in(true);
                self.idle_if_no_turn();
            }
            VoiceInput::Shutdown => {
                self.request_barge_in(true);
            }
        }
    }

    /// Handle one acoustic/terminal STT event.
    pub async fn handle_speech(&mut self, event: SpeechEvent) {
        match event {
            SpeechEvent::SpeechStart { segment_seq } => {
                if segment_seq <= self.active_segment_seq {
                    debug!(
                        target: "voice",
                        seq = segment_seq,
                        active = self.active_segment_seq,
                        "Ignoring stale SpeechStart"
                    );
                    return;
                }
                self.active_segment_seq = segment_seq;
                self.t_speech_start = Some(Instant::now());
                *self.last_speech_at.lock().unwrap() = Instant::now();
                self.speech_open = true;
                // A renewed onset continues the held logical turn and cancels
                // any pending commit deadline: the user is speaking again.
                let onset = Instant::now();
                if self.config.turn_adaptive_enabled && self.turn_policy.is_pending() {
                    self.observe_continuation_pause(onset);
                }
                self.turn_deadline = None;
                self.turn_policy.on_start(segment_seq, onset);
                // Seed the dedicated legacy segment with real audio pre-roll.
                let preroll_samples =
                    (self.source_sample_rate as usize * self.config.vad_preroll_ms) / 1000;
                let start = self
                    .speech_buffer
                    .sample_count()
                    .saturating_sub(preroll_samples);
                self.legacy_audio = self.speech_buffer.get_samples_from(start);
                self.announcement_window
                    .lock()
                    .unwrap()
                    .set_user_speaking(true);

                // A new onset supersedes any older soft-signal or interruption
                // deadline. The logical turn itself stays open.
                self.backchannel_deadline = None;
                self.reengaged = false;
                self.pending_interruption = None;
                self.interruption_deadline = None;
                self.interruption_cancelled = false;

                if let Some(filler) = &self.filler_controller {
                    filler.stop();
                }

                let state = self.state_rx.borrow().clone();
                let assistant_active = matches!(
                    state,
                    PipelineState::Thinking { .. } | PipelineState::Speaking { .. }
                ) || self.pending_turn_id.is_some()
                    || self.announcement_window.lock().unwrap().has_active_audio();
                let adaptive = self
                    .config
                    .interruption_mode
                    .eq_ignore_ascii_case("adaptive")
                    && self.turn_policy.profile() != TurnProfile::Legacy;

                if adaptive && assistant_active {
                    // Wait briefly for the transcript. A short affirmative
                    // ("sí", "mm-hm") is a backchannel and must not kill the
                    // assistant's speech. A real interruption is canceled on
                    // its transcript or when this timer expires.
                    self.pending_interruption = Some(segment_seq);
                    self.interruption_deadline = Some(
                        Instant::now()
                            + std::time::Duration::from_millis(self.config.interruption_min_ms),
                    );
                    // Keep Thinking/Speaking in the FSM: the assistant is
                    // still speaking. Only the TUI shows Listening.
                    self.send_tui(TuiEvent::StateChange(TuiPipelineState::Listening));
                } else {
                    // Historical behavior: barge-in at the acoustic onset,
                    // before confirmation and before any network work.
                    self.request_barge_in(false);

                    // Consolidation owns the Paused state. The acoustic onset
                    // must not override it, or consolidation could resume while
                    // the user is speaking. The TUI still shows Listening
                    // immediately.
                    if matches!(state, PipelineState::Paused { .. }) {
                        self.send_tui(TuiEvent::StateChange(TuiPipelineState::Listening));
                    } else {
                        self.set_phase(
                            PipelineState::Listening {
                                utterance_id: segment_seq,
                            },
                            Some(TuiPipelineState::Listening),
                        );
                    }
                }
            }

            SpeechEvent::UtteranceReady { segment_seq, audio } => {
                let closed_at = Instant::now();
                self.utterance_closed_at.insert(segment_seq, closed_at);
                self.utterance_audio.insert(segment_seq, Arc::clone(&audio));
                if segment_seq == self.active_segment_seq {
                    self.send_tui(TuiEvent::StateChange(TuiPipelineState::Transcribing));
                    if let Some(start) = self.t_speech_start {
                        info!(
                            target: "performance",
                            seq = segment_seq,
                            "[+{}ms] VAD close (acoustic)",
                            start.elapsed().as_millis()
                        );
                    }
                    // The downstream latency chain is anchored at the acoustic
                    // close, not at the later ASR final.
                    *self.t_vad_end.lock().unwrap() = Some(closed_at);
                }
                self.start_early_eot(segment_seq, &audio);
            }

            SpeechEvent::EotCandidate { segment_seq, audio } => {
                // Legacy provider equivalent of the acoustic close. Start the
                // read-only scorer immediately; the final consumes the cached
                // result. It never dispatches or mutates a turn.
                self.utterance_closed_at
                    .entry(segment_seq)
                    .or_insert_with(Instant::now);
                if segment_seq == self.active_segment_seq {
                    *self.t_vad_end.lock().unwrap() = Some(Instant::now());
                }
                self.start_early_eot(segment_seq, &audio);
            }

            SpeechEvent::SpeechEnd {
                segment_seq,
                quality,
            } => {
                let is_active = segment_seq == self.active_segment_seq;
                let audio = self.take_segment_audio(segment_seq, is_active);
                let closed_at = self.utterance_closed_at.remove(&segment_seq);
                let text = quality.text.trim().to_string();

                if is_active {
                    self.speech_open = false;
                    self.legacy_audio.clear();
                    if let Some(start) = self.t_speech_start.take() {
                        info!(
                            target: "performance",
                            seq = segment_seq,
                            "[+{}ms] ASR final (from acoustic onset)",
                            start.elapsed().as_millis()
                        );
                    }
                    if let Some(closed) = closed_at {
                        info!(
                            target: "performance",
                            seq = segment_seq,
                            "[+{}ms] VAD close → ASR final",
                            closed.elapsed().as_millis()
                        );
                    }
                    *self.last_speech_at.lock().unwrap() = Instant::now();
                    self.announcement_window
                        .lock()
                        .unwrap()
                        .set_user_speaking(false);
                }

                // Adaptive interruption: a transcript arrived before/after
                // the timer. Short affirmatives are backchannels; an empty
                // transcript is noise. Neither may become a user turn.
                let interrupted = if self.pending_interruption == Some(segment_seq) {
                    let cancelled = self.interruption_cancelled;
                    self.pending_interruption = None;
                    self.interruption_deadline = None;
                    self.interruption_cancelled = false;
                    Some(cancelled)
                } else {
                    None
                };
                if let Some(was_cancelled) = interrupted {
                    if text.is_empty() || is_backchannel(&text) {
                        debug!(
                            target: "voice",
                            seq = segment_seq,
                            text = %text,
                            cancelled = was_cancelled,
                            "Adaptive interruption treated as backchannel/noise"
                        );
                        self.eot_tasks.remove(&segment_seq);
                        self.speaker_tasks.remove(&segment_seq);
                        let _ = self.turn_policy.on_empty_final(segment_seq, Instant::now());
                        self.turn_deadline = self.turn_policy.deadline();
                        self.backchannel_deadline = None;
                        if !self.turn_policy.is_pending() {
                            self.backchannel_sent = false;
                            self.reengaged = false;
                            self.last_final_at = None;
                            self.announcement_window
                                .lock()
                                .unwrap()
                                .set_assembling(false);
                            self.idle_if_no_turn();
                        }
                        if !was_cancelled {
                            match self.state_rx.borrow().clone() {
                                PipelineState::Thinking { .. } => {
                                    self.send_tui(TuiEvent::StateChange(TuiPipelineState::Thinking))
                                }
                                PipelineState::Speaking { .. } => {
                                    self.send_tui(TuiEvent::StateChange(TuiPipelineState::Speaking))
                                }
                                _ => {}
                            }
                        }
                        return;
                    }
                    if !was_cancelled {
                        self.request_barge_in(false);
                    }
                    debug!(
                        target: "voice",
                        seq = segment_seq,
                        text = %text,
                        cancelled = was_cancelled,
                        "Adaptive interruption is a real user turn"
                    );
                }

                // The policy owns segments of the held logical turn. A final
                // for an owned segment is accepted once; a late/duplicate
                // final for a previously dispatched segment is ignored.
                let owned = self.turn_policy.owns_segment(segment_seq);
                if owned && self.turn_policy.segment_has_final(segment_seq) {
                    debug!(
                        target: "voice",
                        seq = segment_seq,
                        "Duplicate final for held segment ignored"
                    );
                    return;
                }
                if !owned
                    && (segment_seq <= self.max_delivered
                        || self
                            .pending_finals
                            .iter()
                            .any(|pending| pending.segment_seqs.contains(&segment_seq)))
                {
                    debug!(
                        target: "voice",
                        seq = segment_seq,
                        "Duplicate/stale final ignored"
                    );
                    return;
                }

                if self.no_speech_gate.should_reject(&quality) || text.is_empty() {
                    debug!(target: "voice", seq = segment_seq, "Final rejected by NoSpeechGate/empty");
                    self.eot_tasks.remove(&segment_seq);
                    self.speaker_tasks.remove(&segment_seq);
                    let _ = self.turn_policy.on_empty_final(segment_seq, Instant::now());
                    self.turn_deadline = self.turn_policy.deadline();
                    if !self.turn_policy.is_pending() {
                        self.backchannel_deadline = None;
                        self.backchannel_sent = false;
                        self.reengaged = false;
                        self.last_final_at = None;
                        self.announcement_window
                            .lock()
                            .unwrap()
                            .set_assembling(false);
                        if is_active {
                            self.idle_if_no_turn();
                        }
                    }
                    return;
                }

                // Remember when the authoritative final landed so the next
                // onset can contribute a pause sample for the adaptive grace.
                self.last_final_at = Some(Instant::now());

                // Start speaker verification now, while the turn policy holds
                // the final. The result stays read-only until dispatch, and the
                // representative segment's embedding is consumed once. Legacy
                // dispatches immediately, so it keeps the synchronous path.
                if self.turn_policy.profile() != TurnProfile::Legacy
                    && !audio.is_empty()
                    && audio.len() >= self.turn_policy.pending_max_audio_len()
                    && let Some(handle) = self.spawn_speaker_scan(&audio)
                {
                    self.speaker_tasks.insert(segment_seq, handle);
                }

                // The EOT scan was started at the acoustic close. Waiting here
                // only occurs when the scorer is slower than ASR, which keeps
                // the pre-LLM cost at max(ASR, EOT) instead of ASR + EOT.
                let eot_p = if self.turn_policy.profile() == TurnProfile::Legacy {
                    None
                } else if !audio.is_empty() {
                    self.finish_early_eot(segment_seq).await
                } else {
                    None
                };

                debug!(
                    target: "voice",
                    seq = segment_seq,
                    chars = text.len(),
                    samples = audio.len(),
                    eot_p,
                    profile = ?self.turn_policy.profile(),
                    "Final transcript added to logical turn"
                );
                let final_at = Instant::now();
                let action = self.turn_policy.on_final_at(
                    segment_seq,
                    text,
                    Arc::clone(&audio),
                    is_active,
                    eot_p,
                    TurnFinalTiming {
                        closed_at,
                        final_at,
                    },
                );
                self.turn_deadline = self.turn_policy.deadline();

                match action {
                    TurnAction::Dispatch(turn) => {
                        self.enqueue_turn(turn);
                        self.backchannel_deadline = None;
                        self.backchannel_sent = false;
                        self.reengaged = false;
                        self.last_final_at = None;
                        self.announcement_window
                            .lock()
                            .unwrap()
                            .set_assembling(false);
                        if !self.announcement_window.lock().unwrap().is_user_speaking() {
                            self.drain_pending().await;
                        }
                    }
                    TurnAction::Wait { deadline } => {
                        self.announcement_window
                            .lock()
                            .unwrap()
                            .set_assembling(true);
                        self.schedule_backchannel(deadline, Instant::now());
                        info!(
                            target: "voice",
                            seq = segment_seq,
                            wait_ms = deadline.saturating_duration_since(Instant::now()).as_millis(),
                            profile = ?self.turn_policy.profile(),
                            direct = self.turn_policy.deadline_uses_command_bounds(),
                            max_hold = self.turn_policy.deadline_is_max(),
                            eot_p,
                            "Holding logical turn for a possible continuation"
                        );
                    }
                    TurnAction::None => {
                        if !self.turn_policy.is_pending() {
                            self.backchannel_deadline = None;
                            self.backchannel_sent = false;
                            self.reengaged = false;
                            self.last_final_at = None;
                            self.announcement_window
                                .lock()
                                .unwrap()
                                .set_assembling(false);
                            if is_active {
                                self.idle_if_no_turn();
                            }
                        }
                    }
                }
            }

            SpeechEvent::SpeechAborted {
                segment_seq,
                reason,
            } => {
                let is_active = segment_seq == self.active_segment_seq;
                // An adaptive probe that never becomes a real interruption must
                // not leave the TUI bar on Listening while the assistant keeps
                // Thinking/Speaking. If the probe already cancelled the
                // assistant, the TTS actor owns the return to Idle.
                let was_interruption_probe = self.pending_interruption == Some(segment_seq);
                let probe_cancelled = self.interruption_cancelled;
                self.utterance_audio.remove(&segment_seq);
                self.utterance_closed_at.remove(&segment_seq);
                self.eot_tasks.remove(&segment_seq);
                self.speaker_tasks.remove(&segment_seq);
                if is_active {
                    self.speech_open = false;
                    self.legacy_audio.clear();
                    self.t_speech_start = None;
                    self.announcement_window
                        .lock()
                        .unwrap()
                        .set_user_speaking(false);
                }
                warn!(
                    target: "voice",
                    seq = segment_seq,
                    ?reason,
                    "Utterance aborted without a final"
                );
                if was_interruption_probe {
                    self.pending_interruption = None;
                    self.interruption_deadline = None;
                    self.interruption_cancelled = false;
                }
                let _ = self.turn_policy.on_abort(segment_seq, Instant::now());
                self.turn_deadline = self.turn_policy.deadline();
                if !self.turn_policy.is_pending() {
                    self.backchannel_deadline = None;
                    self.backchannel_sent = false;
                    self.reengaged = false;
                    self.last_final_at = None;
                    self.announcement_window
                        .lock()
                        .unwrap()
                        .set_assembling(false);
                }
                if is_active {
                    self.idle_if_no_turn();
                    // The adaptive onset showed Listening while the assistant
                    // kept its FSM phase. Restore the bar once the probe is
                    // proven to be noise/silence (unless it already cancelled
                    // the response, which the TTS actor turns into Idle).
                    if was_interruption_probe && !probe_cancelled {
                        self.restore_tui_from_fsm();
                    }
                }
                if !self.announcement_window.lock().unwrap().is_user_speaking() {
                    self.drain_pending().await;
                }
            }

            // Partials and shadow reports are diagnostics from the legacy
            // transports; the new hot path only accepts authoritative finals.
            SpeechEvent::Speech(_) | SpeechEvent::Shadow(_) => {}
        }
    }

    /// Remove the PCM for `segment_seq`. Queue-backed providers always supply
    /// it in `UtteranceReady`; legacy providers fall back to the rolling ring
    /// only when the final belongs to the active segment.
    fn take_segment_audio(&mut self, segment_seq: u64, is_active: bool) -> Arc<Vec<f32>> {
        if let Some(audio) = self.utterance_audio.remove(&segment_seq) {
            return audio;
        }
        if is_active && !self.legacy_audio.is_empty() {
            return Arc::new(std::mem::take(&mut self.legacy_audio));
        }
        Arc::new(Vec::new())
    }

    /// Add a completed logical turn to the ready queue.
    fn enqueue_turn(&mut self, turn: PendingTurn) {
        let text = turn.text();
        if text.trim().is_empty() {
            debug!(target: "voice", "Empty logical turn discarded");
            return;
        }
        let segment_seqs = turn.segments.iter().map(|segment| segment.seq).collect();
        let representative_seq = turn.representative_seq().unwrap_or(turn.id);
        self.pending_finals.push_back(PendingFinal {
            segment_seq: turn.id,
            last_segment_seq: turn.last_seq,
            segment_seqs,
            representative_seq,
            text,
            audio: turn.representative_audio(),
            is_active: turn.is_active(),
        });
    }

    /// Start the optional audio EOT scorer at the acoustic close, while the
    /// ASR worker is still decoding the authoritative final. The scan is
    /// read-only and cached by `segment_seq`.
    fn start_early_eot(&mut self, segment_seq: u64, audio: &Arc<Vec<f32>>) {
        if segment_seq <= self.max_delivered
            || self.turn_policy.profile() == TurnProfile::Legacy
            || audio.is_empty()
            || self.eot_tasks.contains_key(&segment_seq)
        {
            return;
        }
        let Some(handle) = self.spawn_eot_scan(segment_seq, audio) else {
            return;
        };
        self.eot_tasks.insert(segment_seq, handle);
    }

    fn spawn_eot_scan(
        &self,
        segment_seq: u64,
        audio: &Arc<Vec<f32>>,
    ) -> Option<JoinHandle<Option<f32>>> {
        // Smart Turn expects 16 kHz mono PCM. Do not silently feed another
        // rate: the model produces plausible but wrong probabilities.
        if self.source_sample_rate != 16_000 {
            debug!(
                target: "voice",
                rate = self.source_sample_rate,
                "Skipping EOT scorer: audio is not 16 kHz"
            );
            return None;
        }
        let scorer = Arc::clone(self.eot_scorer.as_ref()?);
        let samples = Arc::clone(audio);
        Some(tokio::spawn(async move {
            let started = Instant::now();
            let result = match tokio::task::spawn_blocking(move || scorer.score(samples.as_slice()))
                .await
            {
                Ok(Ok(probability)) => Some(probability.clamp(0.0, 1.0)),
                Ok(Err(error)) => {
                    debug!(target: "voice", %error, "EOT scorer failed; using timing-only policy");
                    None
                }
                Err(error) => {
                    debug!(target: "voice", %error, "EOT scorer task failed; using timing-only policy");
                    None
                }
            };
            info!(
                target: "performance",
                seq = segment_seq,
                eot_ms = started.elapsed().as_millis(),
                "EOT scan finished"
            );
            result
        }))
    }

    /// Consume a cached EOT probability, or await the scan that started at the
    /// acoustic close. Returning `None` preserves the timing-only fallback.
    async fn finish_early_eot(&mut self, segment_seq: u64) -> Option<f32> {
        let handle = self.eot_tasks.remove(&segment_seq)?;
        match handle.await {
            Ok(Some(probability)) => {
                debug!(
                    target: "voice",
                    seq = segment_seq,
                    eot_p = probability,
                    "Early EOT score completed"
                );
                Some(probability)
            }
            Ok(None) | Err(_) => None,
        }
    }

    /// Commit the held logical turn when its deadline expires. This is
    /// idempotent: an expired deadline with no pending turn is a no-op.
    pub async fn tick_turn_policy(&mut self) {
        if self.turn_policy.profile() == TurnProfile::Legacy {
            self.turn_deadline = None;
            return;
        }
        if self.announcement_window.lock().unwrap().is_user_speaking() {
            self.turn_deadline = None;
            return;
        }
        let action = self.turn_policy.tick(Instant::now());
        self.turn_deadline = self.turn_policy.deadline();
        match action {
            TurnAction::Wait { deadline } => {
                self.turn_deadline = Some(deadline);
            }
            TurnAction::Dispatch(turn) => {
                self.enqueue_turn(turn);
                self.backchannel_deadline = None;
                self.backchannel_sent = false;
                self.reengaged = false;
                self.last_final_at = None;
                self.announcement_window
                    .lock()
                    .unwrap()
                    .set_assembling(false);
                if !self.announcement_window.lock().unwrap().is_user_speaking() {
                    self.drain_pending().await;
                }
            }
            TurnAction::None => {
                if !self.turn_policy.is_pending() {
                    self.backchannel_deadline = None;
                    self.backchannel_sent = false;
                    self.reengaged = false;
                    self.last_final_at = None;
                    self.announcement_window
                        .lock()
                        .unwrap()
                        .set_assembling(false);
                    self.idle_if_no_turn();
                }
            }
        }
    }

    /// Earliest of the three controller timers (commit, backchannel,
    /// interruption). A single `tokio::select!` branch services all of them.
    fn next_timer_deadline(&self) -> Option<Instant> {
        [
            self.turn_deadline,
            self.backchannel_deadline,
            self.interruption_deadline,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Service whichever timer is due. Called from the `run` select loop and
    /// directly by the timer tests.
    pub async fn handle_timer(&mut self) {
        let now = Instant::now();

        if self
            .interruption_deadline
            .is_some_and(|deadline| deadline <= now)
        {
            self.interruption_deadline = None;
            if self.pending_interruption.is_some()
                && self.announcement_window.lock().unwrap().is_user_speaking()
            {
                info!(
                    target: "voice",
                    "Adaptive interruption timeout — canceling assistant"
                );
                self.request_barge_in(false);
                self.interruption_cancelled = true;
            }
        }

        if self
            .backchannel_deadline
            .is_some_and(|deadline| deadline <= now)
        {
            self.backchannel_deadline = None;
            if self.turn_policy.is_pending()
                && !self.announcement_window.lock().unwrap().is_user_speaking()
                && !self.backchannel_sent
                && self.play_backchannel()
            {
                self.backchannel_sent = true;
            }
        }

        if self.turn_deadline.is_some_and(|deadline| deadline <= now) {
            if self.should_reengage() {
                self.backchannel_deadline = None;
                if self.play_reengage() {
                    self.reengaged = true;
                    let action = self
                        .turn_policy
                        .extend(now, self.config.turn_reengage_hold_ms);
                    self.turn_deadline = match action {
                        TurnAction::Wait { deadline } => Some(deadline),
                        _ => self.turn_policy.deadline(),
                    };
                    info!(
                        target: "voice",
                        hold_ms = self.config.turn_reengage_hold_ms,
                        "Max hold reached — re-engaged the user before committing"
                    );
                } else {
                    debug!(
                        target: "voice",
                        hold_ms = self.config.turn_reengage_hold_ms,
                        "Re-engage phrase could not be played; committing at max hold"
                    );
                    self.tick_turn_policy().await;
                }
            } else {
                self.tick_turn_policy().await;
            }
        }
    }

    /// A paused conversation gets one soft re-engage before its buffered turn
    /// is committed. Command/legacy profiles never do this.
    fn should_reengage(&self) -> bool {
        self.config.turn_reengage_enabled
            && !self.reengaged
            && self.turn_policy.deadline_is_max()
            && !self.turn_policy.deadline_uses_command_bounds()
            && matches!(
                self.turn_policy.profile(),
                TurnProfile::Conversation | TurnProfile::Dictation
            )
            && self.turn_policy.is_pending()
    }

    /// Observe how long the user waited after a final before continuing. The
    /// EMA drives the conversational grace within the configured bounds.
    ///
    /// Only natural continuations count. A new onset after a backchannel or
    /// re-engage prompt includes playback time and the granted extra wait; it
    /// must not teach the controller that the user naturally pauses that long.
    fn observe_continuation_pause(&mut self, now: Instant) {
        let Some(last_final) = self.last_final_at.take() else {
            return;
        };
        let gap_ms = now.saturating_duration_since(last_final).as_millis() as f64;
        if self.reengaged || self.backchannel_sent {
            debug!(
                target: "voice",
                gap_ms,
                reengaged = self.reengaged,
                backchannel_sent = self.backchannel_sent,
                "Skipping adaptive grace sample after a system wait signal"
            );
            return;
        }
        let configured_alpha = self.config.turn_adaptive_alpha;
        let alpha = if configured_alpha.is_finite() {
            configured_alpha.clamp(0.05, 0.95)
        } else {
            0.3
        } as f64;
        let ema = match self.pause_ema_ms {
            Some(previous) => alpha * previous + (1.0 - alpha) * gap_ms,
            None => gap_ms,
        };
        self.pause_ema_ms = Some(ema);
        self.pause_samples = self.pause_samples.saturating_add(1);

        if self.pause_samples >= 3 {
            let target = (ema + self.config.turn_adaptive_margin_ms as f64).round() as u64;
            let min = self.config.turn_commit_grace_ms;
            let max = self.config.turn_max_hold_ms.max(min);
            let target = target.clamp(min, max);
            self.turn_policy.set_commit_grace_ms(target);
            debug!(
                target: "voice",
                pause_ema_ms = ema,
                samples = self.pause_samples,
                commit_grace_ms = target,
                "Adapted the conversational commit grace"
            );
        }
    }

    fn schedule_backchannel(&mut self, commit_deadline: Instant, now: Instant) {
        if !self.config.backchannel_enabled
            || self.config.turn_backchannel_ms == 0
            || self.backchannel_sent
            || !self.turn_policy.deadline_is_max()
        {
            self.backchannel_deadline = None;
            return;
        }
        let at = now + std::time::Duration::from_millis(self.config.turn_backchannel_ms);
        self.backchannel_deadline = (at < commit_deadline).then_some(at);
    }

    fn play_backchannel(&self) -> bool {
        if !self.config.backchannel_enabled || self.config.turn_backchannel_ms == 0 {
            return false;
        }
        match &self.backchannel {
            Some(player) => player.play(&self.config.backchannel_phrase),
            // Headless harnesses have no audio playback; keep the logical
            // signal contract so controller tests exercise the same timers.
            None => true,
        }
    }

    fn play_reengage(&self) -> bool {
        match &self.backchannel {
            Some(player) => player.play(&self.config.reengage_phrase),
            // Headless harnesses have no audio playback; keep the logical
            // re-engage contract so controller tests exercise the extension.
            None => true,
        }
    }

    /// Dispatch the oldest queued final. Called when the user is no longer
    /// speaking; after the turn returns to Idle the next pending final is
    /// dispatched. Keeping one in flight preserves the announcement window
    /// and gives every logical turn its own conversation turn.
    async fn drain_pending(&mut self) {
        {
            let window = self.announcement_window.lock().unwrap();
            if window.is_user_speaking() || window.is_assembling() {
                return;
            }
        }
        if self.pending_turn_id.is_some() {
            return;
        }
        while let Some(pending) = self.pending_finals.pop_front() {
            if pending.last_segment_seq <= self.max_delivered {
                for seq in &pending.segment_seqs {
                    self.eot_tasks.remove(seq);
                    self.speaker_tasks.remove(seq);
                    self.utterance_closed_at.remove(seq);
                }
                continue;
            }
            let speaker = self.finish_speaker_scan(pending.representative_seq).await;
            let delivered = self
                .dispatch_final(
                    pending.segment_seq,
                    &pending.text,
                    &pending.audio,
                    pending.is_active,
                    speaker,
                )
                .await;
            for seq in &pending.segment_seqs {
                self.eot_tasks.remove(seq);
                self.speaker_tasks.remove(seq);
                self.utterance_closed_at.remove(seq);
            }
            if delivered {
                self.max_delivered = self.max_delivered.max(pending.last_segment_seq);
                return;
            }
        }
        if !self.turn_policy.is_pending() {
            self.announcement_window
                .lock()
                .unwrap()
                .set_assembling(false);
        }
    }

    /// Apply speaker/mode gating and send exactly one transcript to the LLM
    /// actor. Returns whether the transcript was handed off.
    async fn dispatch_final(
        &mut self,
        segment_seq: u64,
        text: &str,
        audio: &Arc<Vec<f32>>,
        is_active: bool,
        prefetched_speaker: Option<IdentityResult>,
    ) -> bool {
        let identity = match prefetched_speaker {
            Some(result) => {
                self.apply_prefetched_identity(&result);
                result
            }
            None => self.verify_speaker(audio).await,
        };
        let is_main_speaker = identity.is_main_speaker;
        let speaker_label = identity.speaker_label;
        self.apply_speaker_side_effects(is_main_speaker, &speaker_label, text);

        let mode_snapshot = self.conv_mode.get();
        let is_ambient = matches!(
            mode_snapshot,
            ConversationMode::Ambient | ConversationMode::AmbientLocked
        );
        let has_wake_word = self.has_wake_word(text);

        match mode_gate_decision(mode_snapshot, is_main_speaker, has_wake_word) {
            ModeGateDecision::Respond {
                switch_to_active: true,
            } => {
                self.conv_mode.set(ConversationMode::Active);
                info!(target: "voice", "Main-user wake word — switching to Active");
            }
            ModeGateDecision::Respond {
                switch_to_active: false,
            } => {
                if is_ambient && !is_main_speaker {
                    info!(
                        target: "voice",
                        "Secondary-voice wake word — responding, staying Ambient"
                    );
                }
            }
            ModeGateDecision::GatedOut => {
                if is_ambient && is_main_speaker {
                    self.ambient_buffer
                        .lock()
                        .unwrap()
                        .push(speaker_label.clone(), text.to_string());
                    debug!(target: "voice", "Ambient main-user speech buffered (no wake word)");
                }
                self.announcement_window
                    .lock()
                    .unwrap()
                    .set_assembling(false);
                if is_active {
                    self.idle_if_no_turn();
                }
                return false;
            }
        }

        let final_text = self.inject_ambient_context(text.to_string());
        let turn_id = CONTROLLED_TURN_BASE | segment_seq;
        self.announcement_window.lock().unwrap().begin_turn();

        let frame = PipelineFrame::TranscriptReady {
            utterance_id: turn_id,
            text: final_text.clone(),
            origin: DispatchOrigin::VoiceController,
        };
        if self.transcript_tx.send(frame).await.is_err() {
            warn!(target: "voice", "Transcript channel closed — dropping turn");
            {
                let mut window = self.announcement_window.lock().unwrap();
                window.end_turn();
                window.set_assembling(false);
            }
            self.idle_if_no_turn();
            return false;
        }

        self.pending_turn_id = Some(turn_id);
        info!(
            target: "voice",
            seq = segment_seq,
            turn_id,
            chars = final_text.len(),
            "User turn dispatched to LLM"
        );
        true
    }

    /// Start speaker verification off the controller actor. It runs during
    /// the turn hold and never mutates conversation mode or buffers.
    fn spawn_speaker_scan(&self, audio: &Arc<Vec<f32>>) -> Option<JoinHandle<IdentityResult>> {
        let analyzer = Arc::clone(self.identity_analyzer.as_ref()?);
        let audio = Arc::clone(audio);
        let sample_rate = self.config.sample_rate;
        Some(tokio::spawn(async move {
            match tokio::task::spawn_blocking(move || {
                let mut analyzer = analyzer.lock().unwrap();
                analyzer.verify_only(sample_rate, &audio)
            })
            .await
            {
                Ok(result) => result,
                Err(error) => {
                    warn!(target: "speaker", %error, "Speaker verification task failed — defaulting to main speaker");
                    fallback_identity()
                }
            }
        }))
    }

    /// Consume verification for the representative segment if it was started at
    /// the final. Missing/panicked scans fall back to the synchronous path.
    async fn finish_speaker_scan(&mut self, segment_seq: u64) -> Option<IdentityResult> {
        let handle = self.speaker_tasks.remove(&segment_seq)?;
        match handle.await {
            Ok(result) => Some(result),
            Err(error) => {
                warn!(target: "speaker", %error, "Speaker verification task failed — recalculating");
                None
            }
        }
    }

    /// Apply only the representative segment's precomputed identity to the
    /// ContextLens, preserving the previous "verify once at dispatch" semantics.
    fn apply_prefetched_identity(&self, result: &IdentityResult) {
        if let Some(analyzer) = &self.identity_analyzer {
            analyzer.lock().unwrap().apply(result);
        }
    }

    /// Speaker verification on the utterance's own PCM (best-effort).
    async fn verify_speaker(&self, audio: &Arc<Vec<f32>>) -> IdentityResult {
        let Some(analyzer) = &self.identity_analyzer else {
            return fallback_identity();
        };
        let analyzer = Arc::clone(analyzer);
        let audio = Arc::clone(audio);
        let sample_rate = self.config.sample_rate;
        match tokio::task::spawn_blocking(move || {
            let mut analyzer = analyzer.lock().unwrap();
            analyzer.verify(sample_rate, &audio)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                warn!(
                    target: "voice",
                    "Speaker verification task failed ({error}) — defaulting to main speaker"
                );
                fallback_identity()
            }
        }
    }

    fn apply_speaker_side_effects(
        &mut self,
        is_main_speaker: bool,
        speaker_label: &str,
        text: &str,
    ) {
        if is_main_speaker {
            *self.non_user_streak.lock().unwrap() = 0;
            return;
        }
        let streak = {
            let mut streak = self.non_user_streak.lock().unwrap();
            *streak = streak.saturating_add(1);
            *streak
        };
        if streak >= self.config.speaker_ambient_trigger
            && self
                .conv_mode
                .compare_and_set(ConversationMode::Active, ConversationMode::Ambient)
        {
            info!(
                target: "voice",
                "Ambient mode: {streak} consecutive non-user voices"
            );
        }
        self.ambient_buffer
            .lock()
            .unwrap()
            .push(speaker_label.to_string(), text.to_string());
        debug!(target: "voice", "Ambient buffer ← {speaker_label}: {text}");
    }

    fn inject_ambient_context(&self, text: String) -> String {
        if !has_referential(&text) {
            return text;
        }
        let buffer = self.ambient_buffer.lock().unwrap();
        match buffer.format_context() {
            Some(context) => format!("{context}\n---\n{text}"),
            None => text,
        }
    }

    /// Effective wake-word check using the live settings, not the startup
    /// snapshot: the Control API can change `WAKE_WORD` between turns.
    fn has_wake_word(&self, text: &str) -> bool {
        let lower = text.to_lowercase();
        let raw = self.hot_settings.lock().unwrap().wake_word.clone();
        let mut found = false;
        for word in raw.split(',') {
            let word = word.trim();
            if !word.is_empty() && lower.contains(&word.to_lowercase()) {
                found = true;
                break;
            }
        }
        if !found && raw.trim().is_empty() {
            lower.contains("seneschal")
        } else {
            found
        }
    }

    fn request_barge_in(&mut self, manual: bool) {
        // Tag the cancellation with the LLM turn currently in the FSM. The TTS
        // actor uses it to avoid idling a newer turn if it observes this
        // broadcast after that turn already reached Thinking.
        let target = match &*self.state_rx.borrow() {
            PipelineState::Thinking { utterance_id } | PipelineState::Speaking { utterance_id } => {
                Some(*utterance_id)
            }
            _ => self.pending_turn_id,
        };
        // Consolidation may own `Paused` while a notification is still playing,
        // and `Listening` may be set at this onset before TTS observes the
        // barge-in. In both cases no turn id is visible, but active audio must
        // still be interrupted with a wildcard so `exec_sentence` sees it.
        let has_active_audio = self.announcement_window.lock().unwrap().has_active_audio();
        let cancel_id = match target {
            Some(id) => id,
            None if manual => 0, // idle manual barge-in is a no-op twice over
            None if has_active_audio => 0, // wildcard: interrupt lingering audio
            None => CANCEL_NO_ACTIVE_TURN,
        };
        if target.is_some() {
            // Manual barge-in cancels whatever is active, including a turn
            // already dispatched but not yet reflected in the FSM.
            self.pending_turn_id = None;
        }
        // There is nothing to stop when no turn is active. Setting the flag
        // eagerly in that case would race a turn that starts after this onset
        // and could trip `exec_sentence`'s playback check.
        if target.is_some() || has_active_audio {
            self.play_cancel.store(true, Ordering::SeqCst);
        }
        self.events.barge_in_tx.send(cancel_id).ok();
        let mut window = self.announcement_window.lock().unwrap();
        window.interrupt();
        if target.is_some() || has_active_audio {
            // The cancelled turn will never reach the TTS end-of-turn frame.
            window.end_turn();
        }
    }

    /// Set the FSM and (when enabled) the TUI state in lockstep.
    fn set_phase(&self, state: PipelineState, tui: Option<TuiPipelineState>) {
        let _ = self.state_tx.send(state);
        if let Some(tui) = tui {
            self.send_tui(TuiEvent::StateChange(tui));
        }
    }

    /// Return to Idle only when there is no active LLM/TTS turn. A late final
    /// for an old segment must never kill the response that is playing.
    fn idle_if_no_turn(&self) {
        if self.announcement_window.lock().unwrap().is_user_speaking()
            || self.pending_turn_id.is_some()
            || self.turn_policy.is_pending()
        {
            return;
        }
        let state = self.state_rx.borrow().clone();
        if matches!(
            state,
            PipelineState::Thinking { .. } | PipelineState::Speaking { .. }
        ) {
            return;
        }
        if matches!(state, PipelineState::Paused { .. }) {
            // Consolidation owns the FSM. Still clear the TUI status bar so a
            // rejected/aborted final does not leave it on Listening.
            self.send_tui(TuiEvent::StateChange(TuiPipelineState::Idle));
            return;
        }
        if !matches!(state, PipelineState::Idle) {
            self.set_phase(PipelineState::Idle, Some(TuiPipelineState::Idle));
        }
    }

    /// Re-publish the assistant-owned FSM phase to the TUI.
    ///
    /// Adaptive interruptions deliberately keep the FSM in `Thinking`/
    /// `Speaking` while the TUI shows `Listening` to acknowledge the onset. If
    /// that onset turns out to be noise, a backchannel or an aborted probe, the
    /// bar must return to the phase the assistant is actually in; otherwise it
    /// stays on `Listening` for the rest of the response.
    fn restore_tui_from_fsm(&self) {
        let phase = match &*self.state_rx.borrow() {
            PipelineState::Thinking { .. } => TuiPipelineState::Thinking,
            PipelineState::Speaking { .. } => TuiPipelineState::Speaking,
            // Idle/Listening are already correct (or will be set by
            // `idle_if_no_turn`); Paused has no TUI token.
            _ => return,
        };
        self.send_tui(TuiEvent::StateChange(phase));
    }

    fn send_tui(&self, event: TuiEvent) {
        if let Some(tx) = &self.tui_tx {
            tx.send(event).ok();
        }
    }
}

fn fallback_identity() -> IdentityResult {
    IdentityResult {
        is_main_speaker: true,
        speaker_label: "Usuario".to_string(),
        context_value: "Usuario (default)".to_string(),
        confidence: 1.0,
    }
}

/// What the ambient/active gate does with one final transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeGateDecision {
    /// Hand the transcript to the LLM; `switch_to_active` is true only for the
    /// main user's wake word in an ambient mode.
    Respond { switch_to_active: bool },
    /// Keep the transcript out of the LLM.
    GatedOut,
}

/// Pure ambient/active gating decision, mirrored from the legacy path.
pub fn mode_gate_decision(
    mode: ConversationMode,
    is_main_speaker: bool,
    has_wake_word: bool,
) -> ModeGateDecision {
    match mode {
        ConversationMode::Active => {
            if is_main_speaker {
                ModeGateDecision::Respond {
                    switch_to_active: false,
                }
            } else {
                ModeGateDecision::GatedOut
            }
        }
        ConversationMode::Ambient | ConversationMode::AmbientLocked => {
            if !has_wake_word {
                ModeGateDecision::GatedOut
            } else {
                ModeGateDecision::Respond {
                    switch_to_active: is_main_speaker,
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::backchannel::BackchannelPlayer;
    use seneschal_common::tools::ConversationModeHandle;
    use seneschal_core::audio::output::AudioOutput;
    use seneschal_core::stt::TranscriptionQuality;
    use seneschal_core::tts::{TtsEngine, mock_tts::MockTts};
    use std::time::Duration;
    use tokio::sync::RwLock;
    use tokio::sync::broadcast;

    struct Fixture {
        controller: VoiceController,
        transcript_rx: mpsc::Receiver<PipelineFrame>,
        barge_rx: broadcast::Receiver<u64>,
        tui_rx: mpsc::UnboundedReceiver<TuiEvent>,
        state_tx: Arc<watch::Sender<PipelineState>>,
        state_rx: watch::Receiver<PipelineState>,
        play_cancel: Arc<AtomicBool>,
        announcement: Arc<Mutex<AnnouncementWindow>>,
        conv_mode: SharedConversationMode,
        ambient: Arc<Mutex<AmbientBuffer>>,
    }

    fn config() -> Config {
        let mut config = Config::embedded_defaults();
        config.speaker_enabled = false;
        config.vad_preroll_ms = 300;
        // Existing controller tests assert the historical one-segment/one-turn
        // behavior. Conversational policy has its own tests below.
        config.turn_policy = "legacy".to_string();
        config.interruption_mode = "vad".to_string();
        config
    }

    fn fixture() -> Fixture {
        fixture_with_config(config())
    }

    fn fixture_with_config(config: Config) -> Fixture {
        fixture_with_config_and_backchannel(config, None)
    }

    fn fixture_with_config_and_backchannel(
        config: Config,
        backchannel: Option<Arc<BackchannelPlayer>>,
    ) -> Fixture {
        let (transcript_tx, transcript_rx) = mpsc::channel(16);
        let events = Arc::new(PipelineEvents::new());
        let barge_rx = events.barge_in_tx.subscribe();
        let (state_tx, state_rx) = watch::channel(PipelineState::Idle);
        let (tui_tx, tui_rx) = mpsc::unbounded_channel::<TuiEvent>();
        let play_cancel = Arc::new(AtomicBool::new(false));
        let announcement = Arc::new(Mutex::new(AnnouncementWindow::new()));
        let conv_mode: SharedConversationMode =
            Arc::new(ConversationModeHandle::new(ConversationMode::Active));
        let ambient = Arc::new(Mutex::new(AmbientBuffer::new(30, 3)));
        let hot_settings = Arc::new(Mutex::new(HotSettings {
            language: config.language.clone(),
            wake_word: config.wake_word.clone(),
        }));
        let state_tx = Arc::new(state_tx);
        let controller = VoiceController::new(VoiceControllerDeps {
            transcript_tx,
            events,
            state_tx: Arc::clone(&state_tx),
            state_rx: state_rx.clone(),
            tui_tx: Some(tui_tx),
            play_cancel: Arc::clone(&play_cancel),
            announcement_window: Arc::clone(&announcement),
            conv_mode: Arc::clone(&conv_mode),
            ambient_buffer: Arc::clone(&ambient),
            no_speech_gate: NoSpeechGate::default(),
            identity_analyzer: None,
            filler_controller: None,
            backchannel,
            config,
            hot_settings,
            t_vad_end: Arc::new(Mutex::new(None)),
            last_speech_at: Arc::new(Mutex::new(Instant::now())),
            non_user_streak: Arc::new(Mutex::new(0)),
            source_sample_rate: 16_000,
        });
        Fixture {
            controller,
            transcript_rx,
            barge_rx,
            tui_rx,
            state_tx,
            state_rx,
            play_cancel,
            announcement,
            conv_mode,
            ambient,
        }
    }

    /// Drain pending TUI events and return the last state token sent.
    fn last_tui_state(rx: &mut mpsc::UnboundedReceiver<TuiEvent>) -> Option<TuiPipelineState> {
        let mut last = None;
        while let Ok(event) = rx.try_recv() {
            if let TuiEvent::StateChange(state) = event {
                last = Some(state);
            }
        }
        last
    }

    fn quality(text: &str) -> TranscriptionQuality {
        TranscriptionQuality {
            text: text.to_string(),
            no_speech_prob: 0.0,
            avg_logprob: -0.5,
            compression_ratio: 1.2,
        }
    }

    fn conversation_config() -> Config {
        let mut config = config();
        config.turn_policy = "conversation".to_string();
        config.turn_commit_grace_ms = 50;
        config.turn_max_hold_ms = 200;
        config.turn_explicit_wait_ms = 500;
        config.interruption_mode = "adaptive".to_string();
        config.interruption_min_ms = 20;
        config.turn_reengage_enabled = false;
        config.turn_backchannel_ms = 0;
        config
    }

    fn reengage_config() -> Config {
        let mut config = conversation_config();
        config.turn_reengage_enabled = true;
        config.turn_reengage_hold_ms = 50;
        config.turn_backchannel_ms = 0;
        config
    }

    fn backchannel_config() -> Config {
        let mut config = conversation_config();
        config.turn_backchannel_ms = 50;
        config.backchannel_enabled = true;
        config
    }

    async fn recv_transcript(rx: &mut mpsc::Receiver<PipelineFrame>) -> Option<String> {
        match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
            Ok(Some(PipelineFrame::TranscriptReady { text, .. })) => Some(text),
            _ => None,
        }
    }

    async fn recv_barge_in(rx: &mut broadcast::Receiver<u64>) -> Option<u64> {
        tokio::time::timeout(Duration::from_millis(250), rx.recv())
            .await
            .ok()
            .and_then(Result::ok)
    }

    #[tokio::test]
    async fn speech_start_without_active_turn_only_broadcasts_the_sentinel() {
        let mut f = fixture();
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;

        assert!(
            !f.play_cancel.load(Ordering::SeqCst),
            "no active turn means nothing to cancel"
        );
        assert_eq!(
            recv_barge_in(&mut f.barge_rx).await,
            Some(CANCEL_NO_ACTIVE_TURN)
        );
        assert!(matches!(
            *f.state_rx.borrow(),
            PipelineState::Listening { utterance_id: 1 }
        ));
        assert!(f.announcement.lock().unwrap().is_user_speaking());
    }

    #[tokio::test]
    async fn barge_in_before_thinking_cancels_the_dispatched_turn() {
        let mut f = fixture();
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        // The first onset has no active turn; consume its sentinel so the
        // assertion below targets the interrupting onset.
        assert_eq!(
            recv_barge_in(&mut f.barge_rx).await,
            Some(CANCEL_NO_ACTIVE_TURN)
        );
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("hola"),
            })
            .await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("hola")
        );

        // The actor has not set Thinking yet; the onset must still cancel the
        // turn id carried by the dispatched transcript.
        assert_eq!(
            f.controller.pending_turn_id,
            Some(CONTROLLED_TURN_BASE | 1),
            "dispatch must remember the turn id until Thinking"
        );
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 2 })
            .await;
        assert!(f.play_cancel.load(Ordering::SeqCst));
        assert_eq!(
            recv_barge_in(&mut f.barge_rx).await,
            Some(CONTROLLED_TURN_BASE | 1)
        );
    }

    #[tokio::test]
    async fn manual_barge_in_targets_the_active_turn() {
        let mut f = fixture();
        f.state_tx
            .send(PipelineState::Thinking { utterance_id: 7 })
            .unwrap();
        f.controller.handle_input(VoiceInput::BargeIn).await;
        assert!(f.play_cancel.load(Ordering::SeqCst));
        assert_eq!(recv_barge_in(&mut f.barge_rx).await, Some(7));
    }

    #[tokio::test]
    async fn barge_in_carries_the_active_turn_id() {
        let mut f = fixture();
        f.state_tx
            .send(PipelineState::Thinking { utterance_id: 7 })
            .unwrap();

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;

        assert!(f.play_cancel.load(Ordering::SeqCst));
        assert_eq!(
            recv_barge_in(&mut f.barge_rx).await,
            Some(7),
            "an onset during Thinking must cancel turn 7, not use the wildcard"
        );
    }

    #[tokio::test]
    async fn speech_start_while_paused_with_audio_uses_wildcard_and_cancel() {
        let mut f = fixture();
        f.state_tx
            .send(PipelineState::Paused {
                reason: seneschal_core::pipeline::PauseReason::Consolidation,
            })
            .unwrap();
        {
            let mut window = f.announcement.lock().unwrap();
            window.queue_audio();
            window.start_playback();
            assert!(window.has_active_audio());
        }

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;

        assert!(f.play_cancel.load(Ordering::SeqCst));
        assert_eq!(recv_barge_in(&mut f.barge_rx).await, Some(0));
        assert!(matches!(
            *f.state_rx.borrow(),
            PipelineState::Paused {
                reason: seneschal_core::pipeline::PauseReason::Consolidation
            }
        ));
        assert!(f.announcement.lock().unwrap().is_user_speaking());
    }

    #[tokio::test]
    async fn speech_start_does_not_override_consolidation_pause() {
        let mut f = fixture();
        f.state_tx
            .send(PipelineState::Paused {
                reason: seneschal_core::pipeline::PauseReason::Consolidation,
            })
            .unwrap();

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;

        assert!(matches!(
            *f.state_rx.borrow(),
            PipelineState::Paused {
                reason: seneschal_core::pipeline::PauseReason::Consolidation
            }
        ));
        assert!(f.announcement.lock().unwrap().is_user_speaking());
    }

    #[tokio::test]
    async fn one_final_emits_one_transcript() {
        let mut f = fixture();
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("hola mundo"),
            })
            .await;

        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("hola mundo")
        );
        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "a single final must produce exactly one transcript"
        );
        assert!(!f.announcement.lock().unwrap().is_user_speaking());
    }

    #[tokio::test]
    async fn empty_or_rejected_final_emits_no_transcript_and_idles() {
        let mut f = fixture();
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("   "),
            })
            .await;

        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
        assert!(matches!(*f.state_rx.borrow(), PipelineState::Idle));
    }

    #[tokio::test]
    async fn late_final_after_new_onset_is_delivered_once_in_acoustic_order() {
        let mut f = fixture();
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        // The user starts a second utterance before the first final arrives.
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 2 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 2,
                audio: Arc::new(vec![0.2; 1600]),
            })
            .await;
        // The first final arrives late; it must wait for the new speech to close.
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("primera"),
            })
            .await;
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());

        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 2,
                quality: quality("segunda"),
            })
            .await;

        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("primera")
        );
        // In production the FSM returning to Idle clears `pending_turn_id`
        // and schedules the next final. Simulate that transition here.
        f.controller.pending_turn_id = None;
        f.controller.drain_pending().await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("segunda")
        );
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
    }

    #[tokio::test]
    async fn duplicate_final_is_ignored() {
        let mut f = fixture();
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("hola"),
            })
            .await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("hola")
        );
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("hola otra vez"),
            })
            .await;
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
    }

    #[tokio::test]
    async fn speech_aborted_emits_no_transcript() {
        let mut f = fixture();
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechAborted {
                segment_seq: 1,
                reason: seneschal_core::stt::SpeechAbortReason::TransportFailure,
            })
            .await;

        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
        assert!(matches!(*f.state_rx.borrow(), PipelineState::Idle));
        assert!(!f.announcement.lock().unwrap().is_user_speaking());
    }

    #[tokio::test]
    async fn ambient_wake_word_switches_to_active() {
        let mut f = fixture();
        f.conv_mode.set(ConversationMode::Ambient);
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("Hola seneschal, ¿qué tal?"),
            })
            .await;

        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("Hola seneschal, ¿qué tal?")
        );
        assert_eq!(f.conv_mode.get(), ConversationMode::Active);
    }

    #[tokio::test]
    async fn ambient_without_wake_word_is_gated_out_and_buffered() {
        let mut f = fixture();
        f.conv_mode.set(ConversationMode::Ambient);
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("esto es una conversación ajena"),
            })
            .await;

        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
        let context = f
            .ambient
            .lock()
            .unwrap()
            .format_context()
            .expect("ambient buffer should retain the gated utterance");
        assert!(context.contains("conversación ajena"));
        assert_eq!(f.conv_mode.get(), ConversationMode::Ambient);
    }

    #[tokio::test]
    async fn legacy_final_uses_buffered_pcm() {
        let mut f = fixture();
        f.controller
            .handle_input(VoiceInput::Audio(vec![0.1; 1600]))
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_input(VoiceInput::Audio(vec![0.1; 1600]))
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("legacy sin pcm"),
            })
            .await;

        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("legacy sin pcm")
        );
    }

    #[tokio::test]
    async fn conversation_policy_waits_for_the_commit_grace() {
        let mut f = fixture_with_config(conversation_config());
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("quiero contarte algo"),
            })
            .await;

        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "conversation policy must not dispatch at the first silence"
        );
        assert!(
            f.controller.turn_policy.is_pending(),
            "the logical turn must stay open"
        );

        tokio::time::sleep(Duration::from_millis(60)).await;
        f.controller.tick_turn_policy().await;

        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("quiero contarte algo")
        );
        assert!(!f.controller.turn_policy.is_pending());
    }

    #[tokio::test]
    async fn conversation_policy_merges_a_fast_continuation() {
        let mut f = fixture_with_config(conversation_config());
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("quiero contarte"),
            })
            .await;

        // The user resumes thinking out loud before the grace expires.
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 2 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 2,
                audio: Arc::new(vec![0.2; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 2,
                quality: quality("una cosa importante"),
            })
            .await;

        tokio::time::sleep(Duration::from_millis(60)).await;
        f.controller.tick_turn_policy().await;

        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("quiero contarte una cosa importante")
        );
    }

    #[tokio::test]
    async fn conversation_policy_new_onset_cancels_the_commit_timer() {
        let mut f = fixture_with_config(conversation_config());
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("estoy pensando"),
            })
            .await;

        // A new onset before the deadline must cancel the commit, even if
        // the timer is ticked while the user is speaking.
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 2 })
            .await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        f.controller.tick_turn_policy().await;

        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "no dispatch while the user is still speaking"
        );
        assert!(f.controller.turn_policy.is_pending());
    }

    #[tokio::test]
    async fn conversation_policy_timer_dispatches_without_manual_tick() {
        let Fixture {
            controller,
            mut transcript_rx,
            ..
        } = fixture_with_config(conversation_config());
        let (input_tx, input_rx) = mpsc::channel(8);
        tokio::spawn(controller.run(input_rx));

        input_tx
            .send(VoiceInput::Speech(SpeechEvent::SpeechStart {
                segment_seq: 1,
            }))
            .await
            .unwrap();
        input_tx
            .send(VoiceInput::Speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            }))
            .await
            .unwrap();
        input_tx
            .send(VoiceInput::Speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("esto tarda un poco"),
            }))
            .await
            .unwrap();

        let frame = tokio::time::timeout(Duration::from_secs(2), transcript_rx.recv())
            .await
            .expect("the policy timer should commit the turn")
            .expect("transcript channel closed");
        match frame {
            PipelineFrame::TranscriptReady { text, .. } => {
                assert_eq!(text, "esto tarda un poco");
            }
            other => panic!("expected TranscriptReady, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn adaptive_grace_learns_continuation_pauses() {
        let mut f = fixture_with_config(conversation_config());
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("quiero contarte"),
            })
            .await;

        for seq in 2..=4 {
            tokio::time::sleep(Duration::from_millis(80)).await;
            f.controller
                .handle_speech(SpeechEvent::SpeechStart { segment_seq: seq })
                .await;
            f.controller
                .handle_speech(SpeechEvent::UtteranceReady {
                    segment_seq: seq,
                    audio: Arc::new(vec![0.1; 1600]),
                })
                .await;
            f.controller
                .handle_speech(SpeechEvent::SpeechEnd {
                    segment_seq: seq,
                    quality: quality("y otra cosa"),
                })
                .await;
        }

        assert!(
            f.controller.turn_policy.commit_grace_ms() > 50,
            "the adaptive grace should grow after repeated continuation pauses"
        );
    }

    #[tokio::test]
    async fn adaptive_grace_ignores_continuation_after_reengage() {
        let mut f = fixture_with_config(reengage_config());
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("estoy con"),
            })
            .await;

        tokio::time::sleep(Duration::from_millis(210)).await;
        f.controller.handle_timer().await;
        assert!(f.controller.reengaged);

        tokio::time::sleep(Duration::from_millis(20)).await;
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 2 })
            .await;

        assert_eq!(
            f.controller.pause_samples, 0,
            "a continuation after a re-engage prompt must not train the EMA"
        );
        assert!(f.controller.pause_ema_ms.is_none());
        assert_eq!(f.controller.turn_policy.commit_grace_ms(), 50);
    }

    #[tokio::test]
    async fn adaptive_grace_ignores_continuation_after_backchannel() {
        let mut f = fixture_with_config(backchannel_config());
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("estoy con"),
            })
            .await;

        tokio::time::sleep(Duration::from_millis(60)).await;
        f.controller.handle_timer().await;
        assert!(f.controller.backchannel_sent);

        tokio::time::sleep(Duration::from_millis(10)).await;
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 2 })
            .await;

        assert_eq!(
            f.controller.pause_samples, 0,
            "a continuation after the Mmm signal must not train the EMA"
        );
        assert!(f.controller.pause_ema_ms.is_none());
        assert_eq!(f.controller.turn_policy.commit_grace_ms(), 50);
    }

    #[tokio::test]
    async fn conversation_policy_schedules_a_backchannel_before_the_max_hold() {
        let mut f = fixture_with_config(backchannel_config());
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("estoy con"),
            })
            .await;

        assert!(
            f.controller.backchannel_deadline.is_some(),
            "a low-confidence/incomplete final should schedule a listener signal"
        );
        assert!(!f.controller.backchannel_sent);
    }

    struct FixedEotScorer(f32);

    impl TurnEotScorer for FixedEotScorer {
        fn score(&self, _samples: &[f32]) -> Result<f32, String> {
            Ok(self.0)
        }
    }

    #[tokio::test]
    async fn backchannel_is_not_scheduled_for_high_confidence_short_hold() {
        let mut config = conversation_config();
        config.turn_commit_grace_ms = 120;
        config.turn_max_hold_ms = 500;
        config.turn_backchannel_ms = 50;
        config.backchannel_enabled = true;
        config.turn_adaptive_enabled = false;
        let mut f = fixture_with_config(config);
        f.controller.eot_scorer = Some(Arc::new(FixedEotScorer(0.9)));

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("hola"),
            })
            .await;

        assert!(!f.controller.turn_policy.deadline_is_max());
        assert!(
            f.controller.backchannel_deadline.is_none(),
            "a confident short grace must not emit Mmm just because it exceeds the threshold"
        );
    }

    #[tokio::test]
    async fn eot_scan_starts_at_acoustic_close_before_the_final() {
        let mut f = fixture_with_config(conversation_config());
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        struct CountingScorer(Arc<std::sync::atomic::AtomicUsize>);
        impl TurnEotScorer for CountingScorer {
            fn score(&self, _samples: &[f32]) -> Result<f32, String> {
                self.0.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
                Ok(0.9)
            }
        }
        f.controller.eot_scorer = Some(Arc::new(CountingScorer(Arc::clone(&calls))));

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "the EOT scan must start at the acoustic close"
        );
        assert!(
            f.controller.turn_policy.is_pending(),
            "EOT must never dispatch a turn by itself"
        );

        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("hola"),
            })
            .await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        f.controller.tick_turn_policy().await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("hola")
        );
    }

    #[tokio::test]
    async fn overlap_deadline_dispatches_as_soon_as_a_slow_final_arrives() {
        let mut config = conversation_config();
        config.turn_commit_grace_ms = 100;
        config.turn_max_hold_ms = 500;
        config.turn_overlap_asr_grace = true;
        let mut f = fixture_with_config(config);
        f.controller.eot_scorer = Some(Arc::new(FixedEotScorer(0.9)));

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        // Simulate an ASR decode slower than the high-confidence grace.
        tokio::time::sleep(Duration::from_millis(150)).await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("dime la hora"),
            })
            .await;
        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "the policy must not bypass the timer while processing SpeechEnd"
        );
        f.controller.handle_timer().await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("dime la hora"),
            "the high-confidence grace had already elapsed at the acoustic close"
        );
    }

    #[tokio::test]
    async fn direct_request_does_not_reengage_at_max_hold() {
        let mut f = fixture_with_config(reengage_config());
        f.controller.eot_scorer = Some(Arc::new(FixedEotScorer(0.1)));

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("dime la hora"),
            })
            .await;
        assert!(f.controller.turn_policy.deadline_is_max());
        assert!(
            f.controller.turn_policy.deadline_uses_command_bounds(),
            "a direct request uses command bounds under conversation"
        );

        tokio::time::sleep(Duration::from_millis(210)).await;
        f.controller.handle_timer().await;
        assert!(
            !f.controller.reengaged,
            "command-timed turns must never re-engage"
        );
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("dime la hora")
        );
    }

    #[tokio::test]
    async fn conversation_policy_reengages_before_the_second_commit() {
        let mut f = fixture_with_config(reengage_config());
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("estoy con"),
            })
            .await;

        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());

        tokio::time::sleep(Duration::from_millis(210)).await;
        f.controller.handle_timer().await;
        assert!(f.controller.reengaged);
        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "the re-engage must not commit the turn"
        );

        tokio::time::sleep(Duration::from_millis(60)).await;
        f.controller.handle_timer().await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("estoy con")
        );
    }

    #[tokio::test]
    async fn reengage_without_playback_commits_without_extra_wait() {
        let mut config = reengage_config();
        config.turn_reengage_hold_ms = 5_000;
        config.turn_adaptive_enabled = false;
        let (mock_tts, captured) = MockTts::new();
        let tts = Arc::new(RwLock::new(TtsEngine::Mock(mock_tts)));
        let output = Arc::new(AudioOutput::null());
        let play_cancel = Arc::new(AtomicBool::new(false));
        let muted = Arc::new(AtomicBool::new(false));
        let player = Arc::new(BackchannelPlayer::new(
            tts,
            output,
            play_cancel,
            muted,
            false,
        ));
        let mut f = fixture_with_config_and_backchannel(config, Some(player));
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("estoy con"),
            })
            .await;

        tokio::time::sleep(Duration::from_millis(210)).await;
        f.controller.handle_timer().await;

        assert!(!f.controller.reengaged);
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("estoy con"),
            "a re-engage that was not played must not grant the 5 s extra hold"
        );
        assert!(
            captured.lock().unwrap().is_empty(),
            "disabled player must not synthesize the re-engage phrase"
        );
    }

    #[tokio::test]
    async fn adaptive_backchannel_does_not_cancel_the_assistant() {
        let mut f = fixture_with_config(conversation_config());
        f.state_tx
            .send(PipelineState::Speaking { utterance_id: 7 })
            .unwrap();

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        assert!(!f.play_cancel.load(Ordering::SeqCst));
        assert!(recv_barge_in(&mut f.barge_rx).await.is_none());

        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("sí"),
            })
            .await;

        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "a backchannel must not become a user turn"
        );
        assert!(!f.play_cancel.load(Ordering::SeqCst));
        assert!(recv_barge_in(&mut f.barge_rx).await.is_none());
        assert!(matches!(
            *f.state_rx.borrow(),
            PipelineState::Speaking { utterance_id: 7 }
        ));
    }

    #[tokio::test]
    async fn adaptive_real_interruption_cancels_the_assistant() {
        let mut f = fixture_with_config(conversation_config());
        f.state_tx
            .send(PipelineState::Speaking { utterance_id: 7 })
            .unwrap();

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("no, espera"),
            })
            .await;

        assert!(f.play_cancel.load(Ordering::SeqCst));
        assert_eq!(recv_barge_in(&mut f.barge_rx).await, Some(7));
    }

    #[tokio::test]
    async fn adaptive_timeout_cancels_when_no_transcript_arrives() {
        let mut f = fixture_with_config(conversation_config());
        f.state_tx
            .send(PipelineState::Speaking { utterance_id: 7 })
            .unwrap();

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        f.controller.handle_timer().await;

        assert!(f.play_cancel.load(Ordering::SeqCst));
        assert_eq!(recv_barge_in(&mut f.barge_rx).await, Some(7));
    }

    /// Regression: an adaptive onset during `Speaking` shows `Listening` in the
    /// TUI while the FSM intentionally keeps `Speaking`. If the probe aborts as
    /// noise, the bar must return to `Speaking` instead of staying on
    /// `Listening` for the rest of the response.
    #[tokio::test]
    async fn adaptive_aborted_onset_restores_speaking_in_tui() {
        let mut f = fixture_with_config(conversation_config());
        f.state_tx
            .send(PipelineState::Speaking { utterance_id: 7 })
            .unwrap();

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        assert_eq!(
            last_tui_state(&mut f.tui_rx),
            Some(TuiPipelineState::Listening)
        );
        assert!(matches!(
            *f.state_rx.borrow(),
            PipelineState::Speaking { utterance_id: 7 }
        ));

        f.controller
            .handle_speech(SpeechEvent::SpeechAborted {
                segment_seq: 1,
                reason: seneschal_core::stt::SpeechAbortReason::UnconfirmedOnset,
            })
            .await;

        assert!(
            matches!(
                *f.state_rx.borrow(),
                PipelineState::Speaking { utterance_id: 7 }
            ),
            "an aborted probe must not end the assistant turn"
        );
        assert_eq!(
            last_tui_state(&mut f.tui_rx),
            Some(TuiPipelineState::Speaking),
            "the TUI must show SPEAKING again after the false onset"
        );
    }

    /// Same invariant while the LLM is still generating (`Thinking`).
    #[tokio::test]
    async fn adaptive_aborted_onset_restores_thinking_in_tui() {
        let mut f = fixture_with_config(conversation_config());
        f.state_tx
            .send(PipelineState::Thinking { utterance_id: 8 })
            .unwrap();

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        assert_eq!(
            last_tui_state(&mut f.tui_rx),
            Some(TuiPipelineState::Listening)
        );

        f.controller
            .handle_speech(SpeechEvent::SpeechAborted {
                segment_seq: 1,
                reason: seneschal_core::stt::SpeechAbortReason::UnconfirmedOnset,
            })
            .await;

        assert_eq!(
            last_tui_state(&mut f.tui_rx),
            Some(TuiPipelineState::Thinking),
            "the TUI must show THINKING again after the false onset"
        );
    }

    /// When the adaptive timer already cancelled the assistant, the controller
    /// must not resurrect `Speaking`; the TTS actor owns the return to `Idle`.
    #[tokio::test]
    async fn cancelled_adaptive_probe_does_not_restore_speaking_in_tui() {
        let mut f = fixture_with_config(conversation_config());
        f.state_tx
            .send(PipelineState::Speaking { utterance_id: 7 })
            .unwrap();

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        assert_eq!(
            last_tui_state(&mut f.tui_rx),
            Some(TuiPipelineState::Listening)
        );

        tokio::time::sleep(Duration::from_millis(30)).await;
        f.controller.handle_timer().await;
        assert!(f.controller.interruption_cancelled);

        f.controller
            .handle_speech(SpeechEvent::SpeechAborted {
                segment_seq: 1,
                reason: seneschal_core::stt::SpeechAbortReason::UnconfirmedOnset,
            })
            .await;

        assert_ne!(
            last_tui_state(&mut f.tui_rx),
            Some(TuiPipelineState::Speaking),
            "a real cancellation must wait for the TTS actor to publish Idle"
        );
    }

    #[tokio::test]
    async fn conversation_policy_empty_final_does_not_break_the_held_turn() {
        let mut f = fixture_with_config(conversation_config());
        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 1 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::UtteranceReady {
                segment_seq: 1,
                audio: Arc::new(vec![0.1; 1600]),
            })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 1,
                quality: quality("primera parte"),
            })
            .await;

        f.controller
            .handle_speech(SpeechEvent::SpeechStart { segment_seq: 2 })
            .await;
        f.controller
            .handle_speech(SpeechEvent::SpeechEnd {
                segment_seq: 2,
                quality: quality("   "),
            })
            .await;

        tokio::time::sleep(Duration::from_millis(60)).await;
        f.controller.tick_turn_policy().await;

        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("primera parte")
        );
    }
}
