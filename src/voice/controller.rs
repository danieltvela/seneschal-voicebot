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
use tracing::{debug, info, warn};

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
use seneschal_extras::analysis::identity::IdentityAnalyzer;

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
    segment_seq: u64,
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
    /// Finals waiting for the interrupting utterance to close (acoustic order).
    pending_finals: VecDeque<PendingFinal>,
    /// Highest segment sequence already dispatched. Duplicate/late finals for
    /// an older sequence are ignored.
    max_delivered: u64,
    /// Turn id handed to the LLM actor but not yet reflected in the FSM as
    /// `Thinking`/`Speaking`. Lets an onset that races the actor cancel it.
    pending_turn_id: Option<u64>,
}

impl VoiceController {
    pub fn new(deps: VoiceControllerDeps) -> Self {
        let cancel_rx = deps.events.barge_in_tx.subscribe();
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
            pending_finals: VecDeque::new(),
            max_delivered: 0,
            pending_turn_id: None,
        }
    }

    /// Run the controller until the input channel closes.
    pub async fn run(mut self, mut input_rx: mpsc::Receiver<VoiceInput>) {
        loop {
            tokio::select! {
                input = input_rx.recv() => {
                    match input {
                        Some(input) => self.handle_input(input).await,
                        None => return,
                    }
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

                // Barge-in at the acoustic onset, before confirmation and before
                // any network work. STT/VAD keep running.
                self.request_barge_in(false);
                if let Some(filler) = &self.filler_controller {
                    filler.stop();
                }

                // Consolidation owns the Paused state. The acoustic onset must
                // not override it, or consolidation could resume while the user
                // is speaking. The TUI still shows Listening immediately.
                if matches!(*self.state_rx.borrow(), PipelineState::Paused { .. }) {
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

            SpeechEvent::UtteranceReady { segment_seq, audio } => {
                self.utterance_audio.insert(segment_seq, audio);
                if segment_seq == self.active_segment_seq {
                    self.send_tui(TuiEvent::StateChange(TuiPipelineState::Transcribing));
                }
            }

            SpeechEvent::SpeechEnd {
                segment_seq,
                quality,
            } => {
                let is_active = segment_seq == self.active_segment_seq;
                let audio = self.take_segment_audio(segment_seq, is_active);

                if is_active {
                    self.speech_open = false;
                    self.legacy_audio.clear();
                    if let Some(start) = self.t_speech_start.take() {
                        info!(
                            target: "performance",
                            "[+{}ms] VAD end",
                            start.elapsed().as_millis()
                        );
                    }
                    *self.t_vad_end.lock().unwrap() = Some(Instant::now());
                    *self.last_speech_at.lock().unwrap() = Instant::now();
                    self.announcement_window
                        .lock()
                        .unwrap()
                        .set_user_speaking(false);
                }

                if segment_seq <= self.max_delivered
                    || self
                        .pending_finals
                        .iter()
                        .any(|pending| pending.segment_seq == segment_seq)
                {
                    debug!(
                        target: "voice",
                        seq = segment_seq,
                        "Duplicate final ignored"
                    );
                    return;
                }

                let text = quality.text.trim().to_string();
                if self.no_speech_gate.should_reject(&quality) || text.is_empty() {
                    debug!(target: "voice", seq = segment_seq, "Final rejected by NoSpeechGate/empty");
                    if is_active {
                        self.idle_if_no_turn();
                    }
                    return;
                }

                debug!(
                    target: "voice",
                    seq = segment_seq,
                    chars = text.len(),
                    samples = audio.len(),
                    "Final transcript queued for dispatch"
                );
                self.pending_finals.push_back(PendingFinal {
                    segment_seq,
                    text,
                    audio,
                    is_active,
                });

                if !self.announcement_window.lock().unwrap().is_user_speaking() {
                    self.drain_pending().await;
                }
            }

            SpeechEvent::SpeechAborted {
                segment_seq,
                reason,
            } => {
                let is_active = segment_seq == self.active_segment_seq;
                self.utterance_audio.remove(&segment_seq);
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
                if is_active {
                    self.idle_if_no_turn();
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

    /// Dispatch the oldest queued final. Called when the user is no longer
    /// speaking; after the turn returns to Idle the next pending final is
    /// dispatched. Keeping one in flight preserves the announcement window
    /// and gives every user utterance its own conversation turn.
    async fn drain_pending(&mut self) {
        if self.announcement_window.lock().unwrap().is_user_speaking() {
            return;
        }
        if self.pending_turn_id.is_some() {
            return;
        }
        while let Some(pending) = self.pending_finals.pop_front() {
            if pending.segment_seq <= self.max_delivered {
                continue;
            }
            let delivered = self
                .dispatch_final(
                    pending.segment_seq,
                    &pending.text,
                    &pending.audio,
                    pending.is_active,
                )
                .await;
            if delivered {
                self.max_delivered = self.max_delivered.max(pending.segment_seq);
                return;
            }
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
    ) -> bool {
        let (is_main_speaker, speaker_label) = self.verify_speaker(audio).await;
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
            self.announcement_window.lock().unwrap().end_turn();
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

    /// Speaker verification on the utterance's own PCM (best-effort).
    async fn verify_speaker(&self, audio: &Arc<Vec<f32>>) -> (bool, String) {
        let Some(analyzer) = &self.identity_analyzer else {
            return (true, "Usuario".to_string());
        };
        let analyzer = Arc::clone(analyzer);
        let audio = Arc::clone(audio);
        let sample_rate = self.config.sample_rate;
        match tokio::task::spawn_blocking(move || {
            let mut analyzer = analyzer.lock().unwrap();
            let result = analyzer.verify(sample_rate, &audio);
            (result.is_main_speaker, result.speaker_label)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                warn!(
                    target: "voice",
                    "Speaker verification task failed ({error}) — defaulting to main speaker"
                );
                (true, "Usuario".to_string())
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

    fn send_tui(&self, event: TuiEvent) {
        if let Some(tx) = &self.tui_tx {
            tx.send(event).ok();
        }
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
    use seneschal_common::tools::ConversationModeHandle;
    use seneschal_core::stt::TranscriptionQuality;
    use std::time::Duration;
    use tokio::sync::broadcast;

    struct Fixture {
        controller: VoiceController,
        transcript_rx: mpsc::Receiver<PipelineFrame>,
        barge_rx: broadcast::Receiver<u64>,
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
        config
    }

    fn fixture() -> Fixture {
        let (transcript_tx, transcript_rx) = mpsc::channel(16);
        let events = Arc::new(PipelineEvents::new());
        let barge_rx = events.barge_in_tx.subscribe();
        let (state_tx, state_rx) = watch::channel(PipelineState::Idle);
        let play_cancel = Arc::new(AtomicBool::new(false));
        let announcement = Arc::new(Mutex::new(AnnouncementWindow::new()));
        let conv_mode: SharedConversationMode =
            Arc::new(ConversationModeHandle::new(ConversationMode::Active));
        let ambient = Arc::new(Mutex::new(AmbientBuffer::new(30, 3)));
        let config = config();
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
            tui_tx: None,
            play_cancel: Arc::clone(&play_cancel),
            announcement_window: Arc::clone(&announcement),
            conv_mode: Arc::clone(&conv_mode),
            ambient_buffer: Arc::clone(&ambient),
            no_speech_gate: NoSpeechGate::default(),
            identity_analyzer: None,
            filler_controller: None,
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
            state_tx,
            state_rx,
            play_cancel,
            announcement,
            conv_mode,
            ambient,
        }
    }

    fn quality(text: &str) -> TranscriptionQuality {
        TranscriptionQuality {
            text: text.to_string(),
            no_speech_prob: 0.0,
            avg_logprob: -0.5,
            compression_ratio: 1.2,
        }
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
}
