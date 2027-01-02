//! Audio-side `SpeechEvent` handler for both provider generations.
//!
//! Contract implemented here (`doc/stt-contract.md`):
//! - `SpeechStart` fires BARGE_IN (cancelling the in-flight LLM request, the
//!   SentenceSplitter and all TTS queue + playback) at the acoustic onset.
//!   STT/VAD and queued work are never cancelled by barge-in.
//! - Queue-backed providers deliver complete PCM in `UtteranceReady`; their
//!   final/aborted disposition is correlated by `segment_seq` and dispatched
//!   in acoustic order after the current speech closes.
//! - Legacy providers retain their per-event buffer and assembler path.
//! - The LLM launch is gated on a final transcript after `NoSpeechGate` and
//!   ambient/wake-word gating.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use seneschal_common::tools::{ConversationMode, SharedConversationMode};
use seneschal_common::{ControlBroadcast, ControlEvent};
use seneschal_core::audio::ambient_buffer::AmbientBuffer;
use seneschal_core::audio::buffer::AudioBuffer;
use seneschal_core::audio::filler::FillerController;
use seneschal_core::pipeline::{
    AnnouncementWindow, AssembledTurn, DispatchOrigin, LogicalTurnId, PipelineEvents,
    PipelineFrame, SegmentSpeech, SpeechAbortReason, TurnAssembler, TurnAssemblyMode,
    TurnDecisionRequest,
};
use seneschal_core::stt::{NoSpeechGate, PartialDiagnosticGate, SpeechEvent};
use seneschal_extras::analysis::identity::IdentityAnalyzer;

use crate::config::Config;

/// Utterances shorter than this are only processed when they produced text
/// (the macOS speech provider's short-utterance path can close in <50 ms).
pub const MIN_SPEECH_DURATION_MS: u32 = 300;

/// What the ambient/active gate does with one final transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeGateDecision {
    /// Hand the transcript to the LLM; `switch_to_active` is true only for the
    /// main user's wake word in an ambient mode.
    Respond { switch_to_active: bool },
    /// Keep the transcript out of the LLM (buffered when ambient + main user).
    GatedOut,
}

/// Pure ambient/active gating decision (issue #5 extraction).
///
/// Preserves the long-standing behavior: Active responds only to the main
/// speaker; ambient modes require a configured wake word. A main-user wake word
/// returns to Active, while a secondary voice with the wake word gets a response
/// without flipping the main session.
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

/// Per-segment audio/timing ownership for late authoritative finals (issue #43).
///
/// The shared ring keeps receiving the active segment's audio. When a renewed
/// onset arrives, the preceding segment's range is snapshotted before offsets
/// or the ring change, so a late final can run speaker verification on its own
/// audio without touching the new segment's timing.
#[derive(Debug)]
pub struct SegmentAudioStore {
    active: Option<ActiveSegmentAudio>,
    snapshots: std::collections::HashMap<u64, SegmentAudioSnapshot>,
    order: std::collections::VecDeque<u64>,
}

#[derive(Debug)]
struct ActiveSegmentAudio {
    seq: u64,
    start: Instant,
    start_offset: usize,
}

#[derive(Debug)]
struct SegmentAudioSnapshot {
    start: Instant,
    samples: Vec<f32>,
}

/// Keep at most this many superseded segment snapshots. Enough for a few
/// in-flight finals; unbounded history is neither needed nor safe.
const MAX_SEGMENT_SNAPSHOTS: usize = 8;

impl Default for SegmentAudioStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SegmentAudioStore {
    pub fn new() -> Self {
        Self {
            active: None,
            snapshots: std::collections::HashMap::new(),
            order: std::collections::VecDeque::new(),
        }
    }

    /// Snapshot the still-open active segment before the ring/offset changes.
    pub fn close_previous(&mut self, next_seq: u64, buffer: &AudioBuffer) {
        let Some(previous) = self.active.take() else {
            return;
        };
        if previous.seq == next_seq {
            self.active = Some(previous);
            return;
        }
        let samples = buffer.get_samples_from(previous.start_offset);
        if samples.is_empty() {
            return;
        }
        self.snapshots.insert(
            previous.seq,
            SegmentAudioSnapshot {
                start: previous.start,
                samples,
            },
        );
        self.order.push_back(previous.seq);
        while self.order.len() > MAX_SEGMENT_SNAPSHOTS {
            if let Some(oldest) = self.order.pop_front() {
                self.snapshots.remove(&oldest);
            }
        }
    }

    /// Register the new active segment at the given ring offset.
    pub fn begin(&mut self, seq: u64, start: Instant, start_offset: usize) {
        self.active = Some(ActiveSegmentAudio {
            seq,
            start,
            start_offset,
        });
    }

    /// Audio/onset of the currently active segment.
    pub fn current(&self, seq: u64, buffer: &AudioBuffer) -> Option<(Instant, Vec<f32>)> {
        let active = self.active.as_ref().filter(|a| a.seq == seq)?;
        Some((active.start, buffer.get_samples_from(active.start_offset)))
    }

    /// Take (and remove) the snapshot of a superseded segment.
    pub fn take_snapshot(&mut self, seq: u64) -> Option<(Instant, Vec<f32>)> {
        let snapshot = self.snapshots.remove(&seq)?;
        self.order.retain(|queued| *queued != seq);
        Some((snapshot.start, snapshot.samples))
    }

    /// Drop all state for a segment (final consumed or aborted).
    pub fn forget(&mut self, seq: u64) {
        self.snapshots.remove(&seq);
        self.order.retain(|queued| *queued != seq);
        if self.active.as_ref().is_some_and(|a| a.seq == seq) {
            self.active = None;
        }
    }

    /// True when the segment has a retained audio snapshot.
    pub fn has_snapshot(&self, seq: u64) -> bool {
        self.snapshots.contains_key(&seq)
    }

    /// Number of retained samples for a superseded segment.
    pub fn snapshot_len(&self, seq: u64) -> Option<usize> {
        self.snapshots
            .get(&seq)
            .map(|snapshot| snapshot.samples.len())
    }

    pub fn clear(&mut self) {
        self.active = None;
        self.snapshots.clear();
        self.order.clear();
    }
}

/// Per-batch handler context. Holds mutable references to the audio loop's
/// locals and clones of the shared Arcs; construct one per event batch.
pub struct AudioEvents<'a> {
    pub t_speech_start: &'a mut Option<Instant>,
    pub active_segment_seq: &'a mut u64,
    pub last_cleared_commit: &'a mut u64,
    pub speech_buffer: &'a mut AudioBuffer,
    pub speech_buffer_start_offset: &'a mut usize,
    pub source_sample_rate: u32,
    pub config: &'a Config,
    pub events: Arc<PipelineEvents>,
    pub utterance_epoch: Arc<AtomicU64>,
    pub turn_commit_counter: Arc<AtomicU64>,
    pub t_vad_end: Arc<Mutex<Option<Instant>>>,
    pub last_speech_at: Arc<Mutex<Instant>>,
    pub non_user_streak: Arc<Mutex<u8>>,
    pub conv_mode: SharedConversationMode,
    pub ambient_buffer: Arc<Mutex<AmbientBuffer>>,
    pub announcement_window: Arc<Mutex<AnnouncementWindow>>,
    pub no_speech_gate: NoSpeechGate,
    pub transcript_tx: mpsc::Sender<PipelineFrame>,
    pub identity_analyzer: Option<Arc<Mutex<IdentityAnalyzer>>>,
    /// Background "processing" tone; stopped on barge-in (it is speaker output
    /// and must fall silent the moment the user speaks).
    pub filler_controller: Option<Arc<FillerController>>,
    /// Playback cancellation flag owned by `tts_task` (the only writer that
    /// clears it). The speech-event path requests cancellation directly so a
    /// producer blocked inside `StreamSession::push` (full output ring) stops
    /// immediately instead of waiting for the TTS actor to make progress.
    pub play_cancel: Arc<AtomicBool>,
    /// Diagnostics-only STT partial/report publication (issue #28). `None`
    /// outside the Control build; measurement happens in the provider, so a
    /// missing or lagging subscriber never changes cadence or latency.
    pub control_broadcast: Option<ControlBroadcast>,
    /// Persists across per-batch `AudioEvents` values: rejects stale,
    /// duplicate/decreasing-revision and post-final partial diagnostics.
    pub partial_gate: &'a mut PartialDiagnosticGate,
    /// Persists across per-batch `AudioEvents` values: owns logical turn IDs and
    /// decides whether contiguous acoustic segments belong to one turn.
    pub turn_assembler: &'a mut TurnAssembler,
    /// Persists across per-batch `AudioEvents` values: per-segment onset/audio
    /// ownership for late finals after a renewed onset.
    pub segment_audio: &'a mut SegmentAudioStore,
    /// Complete PCM for queue-backed utterances, keyed by segment sequence.
    /// `UtteranceReady` inserts; the matching terminal event removes it.
    pub utterance_audio: &'a mut BTreeMap<u64, Arc<Vec<f32>>>,
    /// Completed ASR results waiting for the acoustic pipeline to become idle.
    /// They are drained in acoustic order, never in arrival order.
    pub owned_finals:
        &'a mut BTreeMap<u64, (seneschal_core::stt::TranscriptionQuality, Arc<Vec<f32>>)>,
    /// True for queue-backed providers. Their acoustic events carry owned PCM
    /// and they do not use the legacy assembler/speech-buffer path.
    pub async_stt: bool,
    #[cfg(feature = "tui")]
    pub tui_tx: tokio::sync::mpsc::UnboundedSender<seneschal_tui::events::TuiEvent>,
}

impl<'a> AudioEvents<'a> {
    #[cfg(feature = "tui")]
    fn tui_state(&self, state: seneschal_tui::events::PipelineState) {
        self.tui_tx
            .send(seneschal_tui::events::TuiEvent::StateChange(state))
            .ok();
    }

    /// Handle one `SpeechEvent` from the STT provider.
    pub async fn handle(&mut self, event: SpeechEvent, mono: &[f32]) {
        match event {
            SpeechEvent::SpeechStart { segment_seq } => {
                // Request playback cancellation before anything else: the TTS
                // task may be blocked inside `StreamSession::push` on a full
                // output ring, so it cannot be the one to observe the
                // broadcast and set this flag. It stays the only writer that
                // clears it, after its own cleanup.
                self.play_cancel.store(true, Ordering::SeqCst);

                *self.active_segment_seq = segment_seq;
                self.partial_gate.on_start(segment_seq);
                let onset = Instant::now();
                *self.t_speech_start = Some(onset);
                self.events.emit_latency_at(
                    segment_seq,
                    seneschal_core::pipeline::LatencyStage::VadOnset,
                    onset,
                );
                // Queue-backed providers own their per-utterance audio and do
                // not participate in the legacy logical-turn assembler.
                if !self.async_stt {
                    self.turn_assembler.on_start(segment_seq);
                }
                info!(target: "performance", "[+0ms] SpeechStart (seq {segment_seq})");
                #[cfg(feature = "tui")]
                self.tui_state(seneschal_tui::events::PipelineState::Listening);
                *self.last_speech_at.lock().unwrap() = Instant::now();

                info!(target: "pipeline", "SpeechStart — firing BARGE_IN");
                // Legacy path only: wildcard barge-in. The production voice
                // pipeline tags cancellations with the active turn id so a
                // stale onset cannot idle a newer turn.
                self.events.barge_in_tx.send(0).ok();
                // Barge-in cancels the LLM request, the SentenceSplitter and
                // TTS (queue + playback) — never the STT/VAD pipeline: the
                // utterance that just started keeps accumulating here.
                if let Some(filler) = &self.filler_controller {
                    filler.stop();
                }
                self.announcement_window
                    .lock()
                    .unwrap()
                    .set_user_speaking(true);
                self.announcement_window.lock().unwrap().interrupt();
                info!(target: "pipeline", "SpeechStart — interrupted pending announcements");

                // Snapshot the preceding segment's audio before the ring or
                // offset changes, so a late final can still use its own PCM.
                // Legacy always drops a stale final, so it needs no snapshots.
                let agent_owned = self.turn_assembler.mode() == TurnAssemblyMode::AgentOwned;
                if agent_owned {
                    self.segment_audio
                        .close_previous(segment_seq, self.speech_buffer);
                }
                let current_commits = self.turn_commit_counter.load(Ordering::SeqCst);
                // Agent-owned continuations do not commit between acoustic
                // segments. Rebase the bounded ring for every new segment:
                // otherwise a saturated buffer keeps `sample_count` at capacity
                // and the new segment's start offset points past the end,
                // yielding empty speaker-verification PCM. The previous
                // segment's samples are already in `SegmentAudioStore`.
                if agent_owned || current_commits > *self.last_cleared_commit {
                    self.speech_buffer.clear();
                    *self.last_cleared_commit = current_commits;
                }
                *self.speech_buffer_start_offset = self.speech_buffer.sample_count();
                self.segment_audio
                    .begin(segment_seq, onset, *self.speech_buffer_start_offset);
                self.speech_buffer.push(mono);

                self.utterance_epoch.fetch_add(1, Ordering::SeqCst);
            }
            SpeechEvent::UtteranceReady {
                segment_seq, audio, ..
            } => {
                self.utterance_audio.insert(segment_seq, audio);
                // The acoustic utterance is closed, but its transcript may
                // still be in flight. Keep the segment identity until the
                // terminal result arrives; only the *speaking* flag changes.
                if segment_seq == *self.active_segment_seq {
                    *self.t_speech_start = None;
                    *self.t_vad_end.lock().unwrap() = Some(Instant::now());
                    self.announcement_window
                        .lock()
                        .unwrap()
                        .set_user_speaking(false);
                    #[cfg(feature = "tui")]
                    self.tui_state(seneschal_tui::events::PipelineState::Transcribing);
                    info!(
                        target: "performance",
                        "[+0ms] VAD end (seq {segment_seq}, owned audio)"
                    );
                }
            }
            SpeechEvent::EotCandidate { segment_seq, .. } => {
                // Read-only early-EOT candidate from a legacy provider. It is
                // not a transcript and must not touch assembly or dispatch.
                debug!(
                    target: "stt_shadow",
                    seq = segment_seq,
                    "EOT candidate received (diagnostics only in the legacy handler)"
                );
            }

            SpeechEvent::Speech(partial) => {
                // Audio capture is unconditional and must stay byte-identical:
                // diagnostic filtering below never changes what is buffered.
                self.speech_buffer.push(mono);
                if !self.partial_gate.accept_partial(&partial) {
                    debug!(
                        target: "stt_shadow",
                        "Dropped stale/duplicate/post-final partial (seq {}, rev {})",
                        partial.segment_seq, partial.revision
                    );
                    return;
                }
                debug!(
                    target: "stt_shadow",
                    seq = partial.segment_seq,
                    revision = partial.revision,
                    legacy_delta = partial.legacy_delta,
                    "Partial: {}",
                    partial.text
                );
                if let Some(control) = &self.control_broadcast {
                    control.send(ControlEvent::SttPartial {
                        segment_seq: partial.segment_seq,
                        revision: partial.revision,
                        text: partial.text,
                        legacy_delta: partial.legacy_delta,
                    });
                }
            }
            SpeechEvent::Shadow(report) => {
                // Diagnostics only: never push audio, never touch generation,
                // tools, TTS or conversation state. Report publication is
                // best-effort; metrics were already measured by the provider.
                if !self.partial_gate.accept_shadow(&report) {
                    debug!(
                        target: "stt_shadow",
                        "Dropped shadow report for stale/finalized segment (seq {})",
                        report.segment_seq
                    );
                    return;
                }
                debug!(target: "stt_shadow", "Shadow report: {report:?}");
                if let Some(control) = &self.control_broadcast {
                    control.send(ControlEvent::SttShadowReport { report });
                }
            }
            SpeechEvent::SpeechEnd {
                segment_seq,
                quality,
            } => {
                if let Some(audio) = self.utterance_audio.remove(&segment_seq) {
                    self.owned_finals.insert(segment_seq, (quality, audio));
                    self.try_dispatch_owned_finals().await;
                    return;
                }
                if self.async_stt {
                    warn!(
                        target: "pipeline",
                        "Queue-backed final without UtteranceReady (seq {segment_seq}) — ignoring its missing audio"
                    );
                    self.try_dispatch_owned_finals().await;
                    return;
                }
                self.speech_buffer.push(mono);
                if self.turn_assembler.mode() == TurnAssemblyMode::AgentOwned {
                    self.handle_agent_owned_final(segment_seq, quality).await;
                } else {
                    self.handle_legacy_final(segment_seq, quality).await;
                }
            }
            SpeechEvent::SpeechAborted {
                segment_seq,
                reason,
            } => {
                if self.async_stt {
                    self.utterance_audio.remove(&segment_seq);
                    self.owned_finals.remove(&segment_seq);
                    if segment_seq == *self.active_segment_seq {
                        *self.t_speech_start = None;
                        self.announcement_window
                            .lock()
                            .unwrap()
                            .set_user_speaking(false);
                        #[cfg(feature = "tui")]
                        self.tui_state(seneschal_tui::events::PipelineState::Idle);
                    }
                    debug!(
                        target: "pipeline",
                        "Queue-backed utterance aborted (seq {segment_seq}, reason {})",
                        reason.label()
                    );
                    self.try_dispatch_owned_finals().await;
                    return;
                }
                // Match `SpeechEnd`: the chunk belongs to the acoustic buffer
                // even when the abort is stale.
                self.speech_buffer.push(mono);
                // A late abort for a segment that was already dispatched (or
                // never registered) must not clear the active LLM turn's TUI or
                // announcement state. Only owned assemblies can be aborted.
                if !self.turn_assembler.owns_segment(segment_seq) {
                    debug!(
                        target: "pipeline",
                        "SpeechAborted for unowned/superseded segment (seq {segment_seq}) — ignored"
                    );
                    return;
                }
                self.handle_abort(segment_seq, reason).await;
            }
        }
    }

    /// Drain queue-backed finals once every acoustic close has its terminal
    /// ASR result and the user is no longer speaking.
    async fn try_dispatch_owned_finals(&mut self) {
        loop {
            if self.announcement_window.lock().unwrap().is_user_speaking()
                || !self.utterance_audio.is_empty()
            {
                return;
            }
            let Some(segment_seq) = self.owned_finals.keys().next().copied() else {
                return;
            };
            let Some((quality, audio)) = self.owned_finals.remove(&segment_seq) else {
                return;
            };
            self.handle_owned_final(segment_seq, quality, audio).await;
        }
    }

    /// Final disposition for an utterance whose PCM travelled with the event.
    ///
    /// This path deliberately bypasses the legacy assembler: results arrive
    /// FIFO from the single ASR worker, and every closed utterance is delivered
    /// exactly once regardless of a newer onset.
    async fn handle_owned_final(
        &mut self,
        segment_seq: u64,
        quality: seneschal_core::stt::TranscriptionQuality,
        audio: Arc<Vec<f32>>,
    ) {
        // Remove the transient registration made by SpeechStart. New-path
        // finals never enter the legacy pending/superseded machinery.
        let _ = self
            .turn_assembler
            .on_abort(segment_seq, SpeechAbortReason::UnconfirmedOnset);

        let is_active = segment_seq == *self.active_segment_seq;
        if is_active {
            *self.t_speech_start = None;
            *self.t_vad_end.lock().unwrap() = Some(Instant::now());
            *self.last_speech_at.lock().unwrap() = Instant::now();
        }
        self.partial_gate.on_final(segment_seq);

        if self.no_speech_gate.should_reject(&quality) {
            debug!(target: "nospeechgate", "NoSpeechGate rejected transcription, skipping");
            if is_active {
                self.announcement_window
                    .lock()
                    .unwrap()
                    .set_user_speaking(false);
                #[cfg(feature = "tui")]
                self.tui_state(seneschal_tui::events::PipelineState::Idle);
            }
            return;
        }

        let segment_text = quality.text.trim().to_string();
        if segment_text.is_empty() {
            debug!(target: "pipeline", "Empty transcription — skipping");
            if is_active {
                self.announcement_window
                    .lock()
                    .unwrap()
                    .set_user_speaking(false);
                #[cfg(feature = "tui")]
                self.tui_state(seneschal_tui::events::PipelineState::Idle);
            }
            return;
        }

        let duration_ms = audio.len() as u32 * 1000 / 16_000;
        info!(target: "pipeline", "Speech: {}ms (owned segment {})", duration_ms, segment_seq);

        let (is_main_speaker, speaker_label) = self.verify_speaker(&audio).await;

        // A new onset may have arrived while speaker verification was running.
        // Queue the completed result instead of answering over the new speech;
        // the next terminal event will drain it in acoustic order.
        if self.announcement_window.lock().unwrap().is_user_speaking() {
            self.owned_finals.insert(segment_seq, (quality, audio));
            return;
        }

        self.apply_speaker_side_effects(is_main_speaker, &speaker_label, &segment_text);

        let mode_snapshot = self.conv_mode.get();
        let is_ambient = matches!(
            mode_snapshot,
            ConversationMode::Ambient | ConversationMode::AmbientLocked
        );
        let has_wake_word = self.config.has_wake_word(&segment_text);

        match mode_gate_decision(mode_snapshot, is_main_speaker, has_wake_word) {
            ModeGateDecision::Respond {
                switch_to_active: true,
            } => {
                self.conv_mode.set(ConversationMode::Active);
                info!(target: "pipeline", "Main user wake word — switching to Active");
            }
            ModeGateDecision::Respond {
                switch_to_active: false,
            } => {
                if is_ambient && !is_main_speaker {
                    info!(target: "pipeline", "Secondary voice wake word — responding, staying Ambient");
                }
            }
            ModeGateDecision::GatedOut => {
                if is_ambient && is_main_speaker {
                    self.ambient_buffer
                        .lock()
                        .unwrap()
                        .push(speaker_label.clone(), segment_text.clone());
                    debug!(target: "pipeline", "Ambient: main user without wake word — buffered");
                }
                self.announcement_window
                    .lock()
                    .unwrap()
                    .set_user_speaking(false);
                #[cfg(feature = "tui")]
                if is_active {
                    self.tui_state(seneschal_tui::events::PipelineState::Idle);
                }
                return;
            }
        }

        let final_text = self.inject_ambient_context(segment_text);
        self.emit_transcript(
            LogicalTurnId(segment_seq),
            final_text,
            DispatchOrigin::Legacy,
        )
        .await;
    }

    /// Legacy final path (policy disabled): one acoustic segment is one turn.
    ///
    /// This reproduces the historical behavior exactly, including dropping a
    /// final whose seq is no longer active after a newer onset.
    async fn handle_legacy_final(
        &mut self,
        segment_seq: u64,
        quality: seneschal_core::stt::TranscriptionQuality,
    ) {
        // A newer SpeechStart only changes the barge-in/active identity. It does
        // NOT make the previous segment's authoritative final disappear: that
        // is user speech and must be delivered exactly once. The assembler
        // retains superseded legacy turns until their final arrives.
        let is_active = segment_seq == *self.active_segment_seq;
        if !is_active
            && !self.turn_assembler.owns_segment(segment_seq)
            && !self.turn_assembler.was_delivered(segment_seq)
        {
            debug!(
                target: "pipeline",
                "SpeechEnd for an unknown segment (seq {segment_seq}) — adopting it as a turn"
            );
        }

        // Late partials/reports for this segment must not publish.
        self.partial_gate.on_final(segment_seq);

        // NoSpeechGate: reject non-speech transcriptions. With Nemotron only
        // empty text is rejected (its quality metrics are neutral).
        if self.no_speech_gate.should_reject(&quality) {
            debug!(target: "nospeechgate", "NoSpeechGate rejected transcription, skipping");
            if is_active {
                *self.t_speech_start = None;
                #[cfg(feature = "tui")]
                self.tui_state(seneschal_tui::events::PipelineState::Idle);
            }
            self.turn_assembler
                .on_abort(segment_seq, SpeechAbortReason::UnconfirmedOnset);
            return;
        }

        let segment_duration_ms = if is_active {
            self.t_speech_start
                .as_ref()
                .map(|t| t.elapsed().as_millis() as u32)
                .unwrap_or(0)
        } else {
            0
        };

        // Wall-clock duration can be tiny on the short-utterance path
        // (SpeechStart fires at finalize, Apple returns in ~50–200ms).
        // NoSpeechGate already rejected empty/junk; accept non-empty gated
        // text even if wall duration is low.
        if is_active
            && segment_duration_ms < MIN_SPEECH_DURATION_MS
            && quality.text.trim().is_empty()
        {
            debug!(target: "pipeline", "Too short ({}ms), skipping", segment_duration_ms);
            *self.t_speech_start = None;
            self.turn_assembler
                .on_abort(segment_seq, SpeechAbortReason::UnconfirmedOnset);
            #[cfg(feature = "tui")]
            self.tui_state(seneschal_tui::events::PipelineState::Idle);
            return;
        }

        let current_commits = self.turn_commit_counter.load(Ordering::SeqCst);
        if current_commits > *self.last_cleared_commit {
            *self.last_cleared_commit = current_commits;
        }

        // Only the active segment's audio belongs to the current ring. A late
        // final for a superseded segment must not run speaker verification on
        // the new segment's PCM; fall back to the default identity instead.
        let audio = if is_active {
            self.speech_buffer
                .get_samples_from(*self.speech_buffer_start_offset)
        } else {
            Vec::new()
        };
        let duration_ms = audio.len() as u32 * 1000 / self.source_sample_rate;

        info!(target: "pipeline", "Speech: {}ms (segment {}ms)", duration_ms, segment_duration_ms);

        let segment_text = quality.text;

        if is_active {
            #[cfg(feature = "tui")]
            self.tui_state(seneschal_tui::events::PipelineState::Transcribing);

            let vad_elapsed = self
                .t_speech_start
                .take()
                .map(|t| t.elapsed().as_millis())
                .unwrap_or(0);
            info!(target: "performance", "[+{}ms] VAD end ({}ms speech)", vad_elapsed, duration_ms);
            *self.t_vad_end.lock().unwrap() = Some(Instant::now());
            *self.last_speech_at.lock().unwrap() = Instant::now();
        }

        let (is_main_speaker, speaker_label) = if is_active {
            self.verify_speaker(&audio).await
        } else {
            (true, "Usuario".to_string())
        };

        let stt_elapsed_ms = segment_duration_ms as u128;
        info!(
            target: "performance",
            "[+{}ms] STT transcription complete (audio={}samples, {}chars)",
            stt_elapsed_ms, audio.len(), segment_text.len()
        );
        debug!(target: "stt", "Segment final: {}", segment_text);

        if segment_text.trim().is_empty() {
            debug!(target: "pipeline", "Empty transcription — skipping");
            if is_active {
                #[cfg(feature = "tui")]
                self.tui_state(seneschal_tui::events::PipelineState::Idle);
            }
            self.turn_assembler
                .on_abort(segment_seq, SpeechAbortReason::UnconfirmedOnset);
            return;
        }

        // Feed the authoritative final to the assembler. Legacy mode
        // dispatches one segment per turn immediately, including a superseded
        // segment whose final arrived after a newer onset. If no pending turn
        // owns the segment (for example a late final after an abort), adopt it
        // instead of dropping user text.
        let speech =
            SegmentSpeech::new(segment_text.clone(), is_main_speaker, speaker_label.clone());
        let assembled = self
            .turn_assembler
            .on_final(segment_seq, speech.clone())
            .or_else(|| {
                if self.turn_assembler.was_delivered(segment_seq) {
                    None
                } else {
                    self.turn_assembler.adopt_final(segment_seq, speech)
                }
            });
        let Some(assembled) = assembled else {
            debug!(
                target: "pipeline",
                "Final for segment {segment_seq} was already delivered — duplicate ignored"
            );
            return;
        };
        let logical_turn_id = assembled.logical_turn_id;

        // ── Mode-change side effects (streak, ambient buffer) ──
        self.apply_speaker_side_effects(is_main_speaker, &speaker_label, &segment_text);

        // ── Ambient/Active mode gating with wake word ─────────
        let mode_snapshot = self.conv_mode.get();
        let is_ambient = matches!(
            mode_snapshot,
            ConversationMode::Ambient | ConversationMode::AmbientLocked
        );
        // issue #228: WAKE_WORD may hold a comma-separated list; any entry
        // triggers a response.
        let has_wake_word = self.config.has_wake_word(&segment_text);

        match mode_gate_decision(mode_snapshot, is_main_speaker, has_wake_word) {
            ModeGateDecision::Respond {
                switch_to_active: true,
            } => {
                self.conv_mode.set(ConversationMode::Active);
                info!(target: "pipeline", "Main user wake word — switching to Active");
            }
            ModeGateDecision::Respond {
                switch_to_active: false,
            } => {
                if is_ambient && !is_main_speaker {
                    info!(target: "pipeline", "Secondary voice wake word — responding, staying Ambient");
                }
            }
            ModeGateDecision::GatedOut => {
                if is_ambient && is_main_speaker {
                    self.ambient_buffer
                        .lock()
                        .unwrap()
                        .push(speaker_label.clone(), segment_text.clone());
                    debug!(target: "pipeline", "Ambient: main user without wake word — buffered");
                }
                #[cfg(feature = "tui")]
                if is_active {
                    self.tui_state(seneschal_tui::events::PipelineState::Idle);
                }
                return;
            }
        }

        let final_text = self.inject_ambient_context(segment_text);
        self.emit_transcript(logical_turn_id, final_text, DispatchOrigin::Legacy)
            .await;
    }

    /// Agent-owned final path: hold authoritative segments until an explicit
    /// completion decision releases exactly one assembled logical turn.
    async fn handle_agent_owned_final(
        &mut self,
        segment_seq: u64,
        quality: seneschal_core::stt::TranscriptionQuality,
    ) {
        // A segment is valid only while the assembler still registers it to the
        // current logical turn. Unknown, superseded and already-dispatched
        // segments are rejected regardless of numeric ordering.
        if !self.turn_assembler.owns_segment(segment_seq) {
            debug!(
                target: "pipeline",
                "Final for unowned/superseded segment (seq {segment_seq}) — dropped"
            );
            return;
        }

        // A duplicate final for an already-resolved segment is idempotent. It
        // must not touch the consumed audio snapshot: a missing snapshot would
        // be misread as `AudioUnavailable` and fault the whole logical turn,
        // discarding the text that the first final already accepted.
        if self.turn_assembler.segment_has_final(segment_seq) {
            debug!(
                target: "pipeline",
                "Duplicate final for resolved segment (seq {segment_seq}) — ignored"
            );
            return;
        }

        self.partial_gate.on_final(segment_seq);

        let is_active = segment_seq == *self.active_segment_seq;
        let (segment_start, audio) = if is_active {
            match self.segment_audio.current(segment_seq, self.speech_buffer) {
                Some((start, samples)) if !samples.is_empty() => (start, samples),
                _ => {
                    // Never verify an active segment with missing PCM: fault
                    // explicitly instead of accepting an empty segment.
                    debug!(
                        target: "pipeline",
                        "No active audio for segment (seq {segment_seq}) — \
                         faulting logical assembly"
                    );
                    self.handle_abort(segment_seq, SpeechAbortReason::AudioUnavailable)
                        .await;
                    return;
                }
            }
        } else {
            match self.segment_audio.take_snapshot(segment_seq) {
                Some((start, samples)) => (start, samples),
                None => {
                    // The authoritative final arrived, but its audio snapshot
                    // was never retained or was evicted. Without its own PCM we
                    // cannot verify the speaker, so the segment must fault the
                    // assembly explicitly — returning here would leave the turn
                    // waiting forever on a `Missing` final.
                    debug!(
                        target: "pipeline",
                        "No owned audio snapshot for segment (seq {segment_seq}) — \
                         faulting logical assembly"
                    );
                    self.handle_abort(segment_seq, SpeechAbortReason::AudioUnavailable)
                        .await;
                    return;
                }
            }
        };
        let segment_duration_ms = segment_start.elapsed().as_millis() as u32;
        let duration_ms = audio.len() as u32 * 1000 / self.source_sample_rate;

        // Only the currently active acoustic segment may move the global
        // onset/timing fields and the TUI/listening state.
        if is_active {
            *self.t_speech_start = None;
            *self.t_vad_end.lock().unwrap() = Some(Instant::now());
            *self.last_speech_at.lock().unwrap() = Instant::now();
            #[cfg(feature = "tui")]
            self.tui_state(seneschal_tui::events::PipelineState::Transcribing);
            info!(target: "pipeline", "Speech: {}ms (segment {}ms)", duration_ms, segment_duration_ms);
        }

        self.segment_audio.forget(segment_seq);

        let rejected = self.no_speech_gate.should_reject(&quality)
            || (segment_duration_ms < MIN_SPEECH_DURATION_MS && quality.text.trim().is_empty());
        let speech = if rejected {
            SegmentSpeech::empty()
        } else {
            let (is_main_speaker, speaker_label) = self.verify_speaker(&audio).await;
            SegmentSpeech::new(quality.text, is_main_speaker, speaker_label)
        };

        if let Some(turn) = self.turn_assembler.on_final(segment_seq, speech) {
            self.dispatch_assembled(turn).await;
        } else if self.turn_assembler.is_assembling() {
            // Hold: the acoustic segment is closed, but the logical turn stays
            // open. Announcements must not overtake it. Only the active segment
            // may clear the speaking flag / TUI: a late final for an earlier
            // segment must not mark the renewed onset idle.
            let mut window = self.announcement_window.lock().unwrap();
            if is_active {
                window.set_user_speaking(false);
            }
            window.set_assembling(true);
            drop(window);
            if is_active {
                #[cfg(feature = "tui")]
                self.tui_state(seneschal_tui::events::PipelineState::Idle);
            }
        } else {
            // The turn was faulted/gated out (or was all-empty): release the
            // held-turn announcement block immediately. The active segment is
            // terminal, so clear its speaking flag and TUI state too; leaving
            // `user_speaking` set would block announcements forever.
            let mut window = self.announcement_window.lock().unwrap();
            window.set_assembling(false);
            if is_active {
                window.set_user_speaking(false);
            }
            drop(window);
            if is_active {
                #[cfg(feature = "tui")]
                self.tui_state(seneschal_tui::events::PipelineState::Idle);
            }
        }
    }

    /// Typed abort (timeout/transport/supersession/unconfirmed onset).
    async fn handle_abort(&mut self, segment_seq: u64, reason: SpeechAbortReason) {
        let is_active = segment_seq == *self.active_segment_seq;
        if is_active {
            *self.t_speech_start = None;
            // The active acoustic segment is terminal even without a final;
            // do not leave the announcement window blocked on `user_speaking`.
            self.announcement_window
                .lock()
                .unwrap()
                .set_user_speaking(false);
            #[cfg(feature = "tui")]
            self.tui_state(seneschal_tui::events::PipelineState::Idle);
        }
        self.segment_audio.forget(segment_seq);
        self.partial_gate.on_final(segment_seq);
        debug!(
            target: "pipeline",
            "SpeechAborted (seq {segment_seq}, reason {})",
            reason.label()
        );

        if let Some(turn) = self.turn_assembler.on_abort(segment_seq, reason) {
            self.dispatch_assembled(turn).await;
            return;
        }
        // Synchronize in both directions: an abort of the newest segment can
        // leave an earlier segment's assembly pending (`assembling=true`), and
        // an abort that consumes the turn must release it.
        let assembling = self.turn_assembler.is_assembling();
        self.announcement_window
            .lock()
            .unwrap()
            .set_assembling(assembling);
    }

    /// Speaker verification (best-effort, issue #220): a failed task falls back
    /// to the default speaker identity instead of panicking the audio loop.
    async fn verify_speaker(&self, audio: &[f32]) -> (bool, String) {
        if let Some(ref analyzer) = self.identity_analyzer {
            let analyzer = Arc::clone(analyzer);
            let audio_c = audio.to_vec();
            let sample_rate = self.config.sample_rate;
            match tokio::task::spawn_blocking(move || {
                let mut a = analyzer.lock().unwrap();
                let result = a.verify(sample_rate, &audio_c);
                (result.is_main_speaker, result.speaker_label)
            })
            .await
            {
                Ok(result) => result,
                Err(e) => {
                    warn!(
                        target: "pipeline",
                        "Speaker verification task failed ({e}) — \
                         defaulting to main speaker",
                    );
                    (true, "Usuario".to_string())
                }
            }
        } else {
            (true, "Usuario".to_string())
        }
    }

    /// Apply non-user streak and ambient-buffer side effects once per logical
    /// turn (legacy: once for its single segment).
    fn apply_speaker_side_effects(
        &mut self,
        is_main_speaker: bool,
        speaker_label: &str,
        text: &str,
    ) {
        if !is_main_speaker {
            let mut streak = self.non_user_streak.lock().unwrap();
            *streak = streak.saturating_add(1);
            if *streak >= self.config.speaker_ambient_trigger
                && self
                    .conv_mode
                    .compare_and_set(ConversationMode::Active, ConversationMode::Ambient)
            {
                info!(
                    target: "pipeline",
                    "Ambient mode: {} consecutive non-user voices",
                    *streak
                );
            }
            drop(streak);
            self.ambient_buffer
                .lock()
                .unwrap()
                .push(speaker_label.to_string(), text.to_string());
            debug!(
                target: "pipeline",
                "Ambient buffer ← {speaker_label}: {}",
                text
            );
        } else {
            *self.non_user_streak.lock().unwrap() = 0;
        }
    }

    /// Inject ambient referential context once on the assembled logical text.
    fn inject_ambient_context(&self, final_text: String) -> String {
        if !seneschal_core::audio::ambient_buffer::has_referential(&final_text) {
            return final_text;
        }
        let buf = self.ambient_buffer.lock().unwrap();
        match buf.format_context() {
            Some(ctx) => format!("{ctx}\n---\n{final_text}"),
            None => final_text,
        }
    }

    /// Gate an assembled logical turn through mode/wake-word and emit exactly
    /// one `TranscriptReady`.
    async fn dispatch_assembled(&mut self, turn: AssembledTurn) {
        let AssembledTurn {
            logical_turn_id,
            text,
            is_main_speaker,
            speaker_label,
            ..
        } = turn;

        // A dispatched turn means the acoustic speech that fed it ended,
        // including a closing turn whose final arrived after `Complete` and a
        // gated-out turn that never reaches `begin_turn`. Leaving
        // `user_speaking` set would block announcements forever.
        self.announcement_window
            .lock()
            .unwrap()
            .set_user_speaking(false);

        self.apply_speaker_side_effects(is_main_speaker, &speaker_label, &text);

        let mode_snapshot = self.conv_mode.get();
        let is_ambient = matches!(
            mode_snapshot,
            ConversationMode::Ambient | ConversationMode::AmbientLocked
        );
        let has_wake_word = self.config.has_wake_word(&text);

        match mode_gate_decision(mode_snapshot, is_main_speaker, has_wake_word) {
            ModeGateDecision::Respond {
                switch_to_active: true,
            } => {
                self.conv_mode.set(ConversationMode::Active);
                info!(target: "pipeline", "Main user wake word — switching to Active");
            }
            ModeGateDecision::Respond {
                switch_to_active: false,
            } => {
                if is_ambient && !is_main_speaker {
                    info!(target: "pipeline", "Secondary voice wake word — responding, staying Ambient");
                }
            }
            ModeGateDecision::GatedOut => {
                if is_ambient && is_main_speaker {
                    self.ambient_buffer
                        .lock()
                        .unwrap()
                        .push(speaker_label.clone(), text.clone());
                    debug!(target: "pipeline", "Ambient: main user without wake word — buffered");
                }
                self.announcement_window
                    .lock()
                    .unwrap()
                    .set_assembling(false);
                #[cfg(feature = "tui")]
                self.tui_state(seneschal_tui::events::PipelineState::Idle);
                return;
            }
        }

        let final_text = self.inject_ambient_context(text);
        self.emit_transcript(logical_turn_id, final_text, DispatchOrigin::AgentOwned)
            .await;
    }

    async fn emit_transcript(
        &mut self,
        logical_turn_id: LogicalTurnId,
        final_text: String,
        origin: DispatchOrigin,
    ) {
        if final_text.trim().is_empty() {
            debug!(target: "pipeline", "Empty after context injection — skipping");
            self.announcement_window
                .lock()
                .unwrap()
                .set_assembling(false);
            #[cfg(feature = "tui")]
            self.tui_state(seneschal_tui::events::PipelineState::Idle);
            return;
        }
        if let Some(t0) = self.t_vad_end.lock().unwrap().as_ref() {
            info!(
                target: "performance",
                "[+{}ms] STT done → transcript channel",
                t0.elapsed().as_millis()
            );
        }
        {
            let mut window = self.announcement_window.lock().unwrap();
            window.set_user_speaking(false);
            window.begin_turn();
        }
        self.transcript_tx
            .send(PipelineFrame::TranscriptReady {
                utterance_id: logical_turn_id.0,
                text: final_text,
                origin,
            })
            .await
            .ok();
    }

    /// Apply an explicit completion/hold decision (agent-owned test seam; #44
    /// will drive this from detector observations).
    pub async fn decide(&mut self, request: TurnDecisionRequest) {
        // Capture whether this decision could actually target an assembly.
        // A stale/duplicate Complete after dispatch returns `None` but must not
        // clear the announcement block or force the TUI idle while the
        // dispatched LLM turn is still running.
        let was_assembling = self.turn_assembler.is_assembling();
        let addressed_active = request.segment_seq == *self.active_segment_seq;
        if let Some(turn) = self.turn_assembler.decide(request) {
            self.dispatch_assembled(turn).await;
        } else if was_assembling && !self.turn_assembler.is_assembling() {
            // Completion consumed the pending turn without producing a frame
            // (all-empty text or an incompatible-speaker fault). No logical
            // turn exists any more, so release the announcement block that the
            // preceding held final installed.
            let mut window = self.announcement_window.lock().unwrap();
            window.set_assembling(false);
            if addressed_active {
                window.set_user_speaking(false);
            }
            drop(window);
            if addressed_active {
                #[cfg(feature = "tui")]
                self.tui_state(seneschal_tui::events::PipelineState::Idle);
            }
        }

        // A decision that leaves a logical turn open (Hold, or Complete waiting
        // for a missing final) must keep announcements blocked by the assembly
        // flag, even if the decision arrived before any final installed it.
        if self.turn_assembler.is_assembling() {
            self.announcement_window
                .lock()
                .unwrap()
                .set_assembling(true);
        }
    }
}

/// Test-only support: a reusable `AudioEvents` context.
///
/// The production audio loop owns the handler locals as stack values for the
/// whole session. Tests need the same persistence — most notably
/// `active_segment_seq` and `utterance_epoch`, which decide whether a
/// `SpeechEnd` is stale after a barge-in — so the bundle is extracted here and
/// shared by the unit tests and the strict e2e barge-in harness.
///
/// This module is compiled only for tests and is not part of the productive
/// API. It does not change `AudioEvents::handle`.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// Persistent locals borrowed by [`AudioEvents`] for one event at a time.
    pub(crate) struct AudioEventsTestContext {
        t_speech_start: Option<Instant>,
        active_segment_seq: u64,
        last_cleared_commit: u64,
        speech_buffer: AudioBuffer,
        speech_buffer_start_offset: usize,
        source_sample_rate: u32,
        events: Arc<PipelineEvents>,
        utterance_epoch: Arc<AtomicU64>,
        turn_commit_counter: Arc<AtomicU64>,
        t_vad_end: Arc<Mutex<Option<Instant>>>,
        last_speech_at: Arc<Mutex<Instant>>,
        non_user_streak: Arc<Mutex<u8>>,
        conv_mode: SharedConversationMode,
        ambient_buffer: Arc<Mutex<AmbientBuffer>>,
        announcement_window: Arc<Mutex<AnnouncementWindow>>,
        no_speech_gate: NoSpeechGate,
        transcript_tx: mpsc::Sender<PipelineFrame>,
        play_cancel: Arc<AtomicBool>,
        control_broadcast: Option<ControlBroadcast>,
        partial_gate: PartialDiagnosticGate,
        turn_assembler: TurnAssembler,
        segment_audio: SegmentAudioStore,
        utterance_audio: BTreeMap<u64, Arc<Vec<f32>>>,
        owned_finals: BTreeMap<u64, (seneschal_core::stt::TranscriptionQuality, Arc<Vec<f32>>)>,
        async_stt: bool,
        #[cfg(feature = "tui")]
        tui_tx: tokio::sync::mpsc::UnboundedSender<seneschal_tui::events::TuiEvent>,
        #[cfg(feature = "tui")]
        tui_rx: tokio::sync::mpsc::UnboundedReceiver<seneschal_tui::events::TuiEvent>,
    }

    impl AudioEventsTestContext {
        /// Build a context wired to the shared pipeline signals. Reusing the
        /// same value across events preserves the segment sequence, epoch and
        /// audio-buffer offsets exactly like the real audio loop.
        pub(crate) fn new(
            transcript_tx: mpsc::Sender<PipelineFrame>,
            events: Arc<PipelineEvents>,
            turn_commit_counter: Arc<AtomicU64>,
            play_cancel: Arc<AtomicBool>,
        ) -> Self {
            Self::new_with_control(
                transcript_tx,
                events,
                turn_commit_counter,
                play_cancel,
                None,
            )
        }

        /// Same context, but wired to the Control bus for the diagnostics-only
        /// partial/shadow tests (issue #28).
        pub(crate) fn new_with_control(
            transcript_tx: mpsc::Sender<PipelineFrame>,
            events: Arc<PipelineEvents>,
            turn_commit_counter: Arc<AtomicU64>,
            play_cancel: Arc<AtomicBool>,
            control_broadcast: Option<ControlBroadcast>,
        ) -> Self {
            #[cfg(feature = "tui")]
            let (tui_tx, tui_rx) =
                tokio::sync::mpsc::unbounded_channel::<seneschal_tui::events::TuiEvent>();
            Self {
                t_speech_start: None,
                active_segment_seq: 0,
                last_cleared_commit: 0,
                speech_buffer: AudioBuffer::new(16_000, 60),
                speech_buffer_start_offset: 0,
                source_sample_rate: 16_000,
                events,
                utterance_epoch: Arc::new(AtomicU64::new(0)),
                turn_commit_counter,
                t_vad_end: Arc::new(Mutex::new(None)),
                last_speech_at: Arc::new(Mutex::new(Instant::now())),
                non_user_streak: Arc::new(Mutex::new(0)),
                conv_mode: Arc::new(seneschal_common::ConversationModeHandle::new(
                    ConversationMode::Active,
                )),
                ambient_buffer: Arc::new(Mutex::new(AmbientBuffer::new(30, 3))),
                announcement_window: Arc::new(Mutex::new(AnnouncementWindow::new())),
                no_speech_gate: NoSpeechGate::default(),
                transcript_tx,
                play_cancel,
                control_broadcast,
                partial_gate: PartialDiagnosticGate::new(),
                turn_assembler: TurnAssembler::legacy(),
                segment_audio: SegmentAudioStore::new(),
                utterance_audio: BTreeMap::new(),
                owned_finals: BTreeMap::new(),
                async_stt: false,
                #[cfg(feature = "tui")]
                tui_tx,
                #[cfg(feature = "tui")]
                tui_rx,
            }
        }

        /// Drive one `SpeechEvent` through the productive handler.
        pub(crate) async fn handle(&mut self, event: SpeechEvent, mono: &[f32]) {
            let mut audio_events = AudioEvents {
                t_speech_start: &mut self.t_speech_start,
                active_segment_seq: &mut self.active_segment_seq,
                last_cleared_commit: &mut self.last_cleared_commit,
                speech_buffer: &mut self.speech_buffer,
                speech_buffer_start_offset: &mut self.speech_buffer_start_offset,
                source_sample_rate: self.source_sample_rate,
                config: config(),
                events: Arc::clone(&self.events),
                utterance_epoch: Arc::clone(&self.utterance_epoch),
                turn_commit_counter: Arc::clone(&self.turn_commit_counter),
                t_vad_end: Arc::clone(&self.t_vad_end),
                last_speech_at: Arc::clone(&self.last_speech_at),
                non_user_streak: Arc::clone(&self.non_user_streak),
                conv_mode: Arc::clone(&self.conv_mode),
                ambient_buffer: Arc::clone(&self.ambient_buffer),
                announcement_window: Arc::clone(&self.announcement_window),
                no_speech_gate: self.no_speech_gate.clone(),
                transcript_tx: self.transcript_tx.clone(),
                identity_analyzer: None,
                filler_controller: None,
                play_cancel: Arc::clone(&self.play_cancel),
                control_broadcast: self.control_broadcast.clone(),
                partial_gate: &mut self.partial_gate,
                turn_assembler: &mut self.turn_assembler,
                segment_audio: &mut self.segment_audio,
                utterance_audio: &mut self.utterance_audio,
                owned_finals: &mut self.owned_finals,
                async_stt: self.async_stt,
                #[cfg(feature = "tui")]
                tui_tx: self.tui_tx.clone(),
            };
            audio_events.handle(event, mono).await;
        }

        /// Enable the queue-backed event path for tests.
        pub(crate) fn set_async_stt(&mut self) {
            self.async_stt = true;
        }

        /// Switch the persistent assembler policy (test-only seam). Legacy is
        /// the production default; agent-owned is driven by `decide` below.
        pub(crate) fn set_agent_owned(&mut self) {
            self.turn_assembler = TurnAssembler::agent_owned();
        }

        /// The logical turn currently being assembled, if any.
        pub(crate) fn active_logical_turn(&self) -> Option<LogicalTurnId> {
            self.turn_assembler.active_turn_id()
        }

        pub(crate) fn assembling(&self) -> bool {
            self.turn_assembler.is_assembling()
        }

        /// Drive a scripted Hold/Complete decision through the productive
        /// dispatch path (the seam #44 will feed from detector observations).
        pub(crate) async fn decide(
            &mut self,
            logical_turn_id: LogicalTurnId,
            segment_seq: u64,
            decision: seneschal_core::pipeline::TurnDecision,
        ) {
            let request = TurnDecisionRequest::new(logical_turn_id, segment_seq, decision);
            let mut audio_events = AudioEvents {
                t_speech_start: &mut self.t_speech_start,
                active_segment_seq: &mut self.active_segment_seq,
                last_cleared_commit: &mut self.last_cleared_commit,
                speech_buffer: &mut self.speech_buffer,
                speech_buffer_start_offset: &mut self.speech_buffer_start_offset,
                source_sample_rate: self.source_sample_rate,
                config: config(),
                events: Arc::clone(&self.events),
                utterance_epoch: Arc::clone(&self.utterance_epoch),
                turn_commit_counter: Arc::clone(&self.turn_commit_counter),
                t_vad_end: Arc::clone(&self.t_vad_end),
                last_speech_at: Arc::clone(&self.last_speech_at),
                non_user_streak: Arc::clone(&self.non_user_streak),
                conv_mode: Arc::clone(&self.conv_mode),
                ambient_buffer: Arc::clone(&self.ambient_buffer),
                announcement_window: Arc::clone(&self.announcement_window),
                no_speech_gate: self.no_speech_gate.clone(),
                transcript_tx: self.transcript_tx.clone(),
                identity_analyzer: None,
                filler_controller: None,
                play_cancel: Arc::clone(&self.play_cancel),
                control_broadcast: self.control_broadcast.clone(),
                partial_gate: &mut self.partial_gate,
                turn_assembler: &mut self.turn_assembler,
                segment_audio: &mut self.segment_audio,
                utterance_audio: &mut self.utterance_audio,
                owned_finals: &mut self.owned_finals,
                async_stt: self.async_stt,
                #[cfg(feature = "tui")]
                tui_tx: self.tui_tx.clone(),
            };
            audio_events.decide(request).await;
        }

        /// True when the segment has a retained audio snapshot.
        pub(crate) fn has_segment_snapshot(&self, segment_seq: u64) -> bool {
            self.segment_audio.has_snapshot(segment_seq)
        }

        /// Number of retained samples for a superseded segment.
        pub(crate) fn segment_snapshot_len(&self, segment_seq: u64) -> Option<usize> {
            self.segment_audio.snapshot_len(segment_seq)
        }

        /// Number of samples currently attributable to the active segment.
        pub(crate) fn active_audio_len(&self, segment_seq: u64) -> Option<usize> {
            self.segment_audio
                .current(segment_seq, &self.speech_buffer)
                .map(|(_, samples)| samples.len())
        }

        /// True when a held logical turn blocks announcement delivery.
        pub(crate) fn announcements_blocked(&self) -> bool {
            self.announcement_window.lock().unwrap().is_blocked()
        }

        /// The announcement window's held-turn flag (distinct from
        /// `turn_pending`, which a dispatched LLM turn sets).
        pub(crate) fn announcement_assembling(&self) -> bool {
            self.announcement_window.lock().unwrap().is_assembling()
        }

        /// The announcement window's VAD speaking flag.
        pub(crate) fn announcement_user_speaking(&self) -> bool {
            self.announcement_window.lock().unwrap().is_user_speaking()
        }

        /// Test-only probe: retained samples for the active segment's
        /// speaker-verification window.
        pub(crate) fn buffered_samples(&self) -> usize {
            self.speech_buffer.sample_count()
        }

        /// Test-only probe: force the announcement block used by a held turn
        /// so a duplicate decision can be proven not to clear it.
        pub(crate) fn set_assembling_for_test(&self, assembling: bool) {
            self.announcement_window
                .lock()
                .unwrap()
                .set_assembling(assembling);
        }

        /// True while the user is actively speaking (VAD onset … final).
        pub(crate) fn user_speaking(&self) -> bool {
            self.announcement_window.lock().unwrap().is_user_speaking()
        }

        /// Queue an agent announcement for delivery tests.
        pub(crate) fn queue_announcement(&self, task: &str, result: &str) {
            self.announcement_window
                .lock()
                .unwrap()
                .queue_announcement(task.to_string(), result.to_string());
        }

        /// Pop the next deliverable announcement, if the window allows it.
        pub(crate) fn pop_announcement_task(&self) -> Option<String> {
            self.announcement_window
                .lock()
                .unwrap()
                .pop_announcement()
                .map(|item| item.task)
        }

        /// Seed an authoritative final directly into the assembler. Used to
        /// exercise speaker-fault cleanup without a real identity analyzer.
        pub(crate) fn force_final(&mut self, segment_seq: u64, speech: SegmentSpeech) {
            let _ = self.turn_assembler.on_final(segment_seq, speech);
        }

        /// Set the announcement window's held-turn flag directly.
        pub(crate) fn mark_assembling(&self, assembling: bool) {
            self.announcement_window
                .lock()
                .unwrap()
                .set_assembling(assembling);
        }

        /// Set the announcement window's speaking flag directly.
        pub(crate) fn mark_user_speaking(&self, speaking: bool) {
            self.announcement_window
                .lock()
                .unwrap()
                .set_user_speaking(speaking);
        }

        /// Drain the TUI state events emitted since the last call.
        #[cfg(feature = "tui")]
        pub(crate) fn drain_tui_states(&mut self) -> Vec<seneschal_tui::events::PipelineState> {
            let mut states = Vec::new();
            while let Ok(event) = self.tui_rx.try_recv() {
                if let seneschal_tui::events::TuiEvent::StateChange(state) = event {
                    states.push(state);
                }
            }
            states
        }

        /// Close the transcript input so a consumer blocked on `recv` sees EOF.
        /// The replaced sender belongs to a fresh channel whose receiver is
        /// already gone, so later `send` attempts fail instead of hanging.
        pub(crate) fn close_transcript(&mut self) {
            let (tx, rx) = mpsc::channel(1);
            drop(rx);
            self.transcript_tx = tx;
        }

        pub(crate) fn active_segment_seq(&self) -> u64 {
            self.active_segment_seq
        }

        pub(crate) fn utterance_epoch(&self) -> u64 {
            self.utterance_epoch.load(Ordering::SeqCst)
        }

        pub(crate) fn speech_open(&self) -> bool {
            self.t_speech_start.is_some()
        }

        pub(crate) fn conv_mode(&self) -> SharedConversationMode {
            Arc::clone(&self.conv_mode)
        }

        pub(crate) fn play_cancel(&self) -> Arc<AtomicBool> {
            Arc::clone(&self.play_cancel)
        }
    }

    static CONFIG: std::sync::OnceLock<Config> = std::sync::OnceLock::new();

    pub(crate) fn config() -> &'static Config {
        CONFIG.get_or_init(|| Config::from_env().expect("Config::from_env() should succeed"))
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::AudioEventsTestContext;
    use super::*;
    use seneschal_core::stt::TranscriptionQuality;

    async fn recv_transcript(rx: &mut mpsc::Receiver<PipelineFrame>) -> Option<String> {
        match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
            Ok(Some(PipelineFrame::TranscriptReady { text, .. })) => Some(text),
            _ => None,
        }
    }

    struct Fixture {
        ctx: AudioEventsTestContext,
        transcript_rx: mpsc::Receiver<PipelineFrame>,
        barge_in_rx: tokio::sync::broadcast::Receiver<u64>,
    }

    fn fixture() -> Fixture {
        let (transcript_tx, transcript_rx) = mpsc::channel(16);
        let events = Arc::new(PipelineEvents::new());
        let barge_in_rx = events.barge_in_tx.subscribe();
        let ctx = AudioEventsTestContext::new(
            transcript_tx,
            events,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        Fixture {
            ctx,
            transcript_rx,
            barge_in_rx,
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

    fn partial(seq: u64, revision: u64, text: &str) -> SpeechEvent {
        SpeechEvent::Speech(seneschal_core::stt::PartialTranscript {
            segment_seq: seq,
            revision,
            text: text.into(),
            legacy_delta: false,
        })
    }

    fn shadow(seq: u64, revision: u64, count: u64) -> SpeechEvent {
        SpeechEvent::Shadow(seneschal_core::stt::PartialShadowReport {
            segment_seq: seq,
            last_revision: revision,
            partial_count: count,
            ..Default::default()
        })
    }

    struct DiagnosticFixture {
        ctx: AudioEventsTestContext,
        transcript_rx: mpsc::Receiver<PipelineFrame>,
        control_rx: tokio::sync::broadcast::Receiver<ControlEvent>,
    }

    fn diagnostic_fixture() -> DiagnosticFixture {
        let (transcript_tx, transcript_rx) = mpsc::channel(16);
        let events = Arc::new(PipelineEvents::new());
        let control = ControlBroadcast::new(64);
        let control_rx = control.subscribe();
        let ctx = AudioEventsTestContext::new_with_control(
            transcript_tx,
            events,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
            Some(control),
        );
        DiagnosticFixture {
            ctx,
            transcript_rx,
            control_rx,
        }
    }

    fn drain_control(rx: &mut tokio::sync::broadcast::Receiver<ControlEvent>) -> Vec<ControlEvent> {
        let mut events = Vec::new();
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        events
    }

    #[tokio::test]
    async fn stale_speech_partial_is_dropped_after_new_speechstart() {
        let mut f = diagnostic_fixture();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx.handle(partial(1, 1, "hola"), &[0.1; 1600]).await;
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;
        // Late partial from the superseded segment.
        f.ctx
            .handle(partial(1, 2, "hola viejo"), &[0.1; 1600])
            .await;
        f.ctx.handle(partial(2, 1, "nuevo"), &[0.1; 1600]).await;

        let events = drain_control(&mut f.control_rx);
        let partials: Vec<(u64, u64, &str)> = events
            .iter()
            .filter_map(|event| match event {
                ControlEvent::SttPartial {
                    segment_seq,
                    revision,
                    text,
                    ..
                } => Some((*segment_seq, *revision, text.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(partials, vec![(1, 1, "hola"), (2, 1, "nuevo")]);
        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "partials never reach the LLM channel"
        );
    }

    #[tokio::test]
    async fn duplicate_or_decreasing_revision_is_not_republished() {
        let mut f = diagnostic_fixture();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 3 }, &[0.1; 1600])
            .await;
        f.ctx.handle(partial(3, 1, "uno"), &[0.1; 1600]).await;
        f.ctx.handle(partial(3, 1, "duplicado"), &[0.1; 1600]).await;
        f.ctx.handle(partial(3, 0, "cero"), &[0.1; 1600]).await;
        f.ctx.handle(partial(3, 2, "uno dos"), &[0.1; 1600]).await;

        let events = drain_control(&mut f.control_rx);
        let texts: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                ControlEvent::SttPartial { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(texts, vec!["uno", "uno dos"]);
    }

    #[tokio::test]
    async fn partial_after_final_is_not_published() {
        let mut f = diagnostic_fixture();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 4 }, &[0.1; 1600])
            .await;
        f.ctx.handle(partial(4, 1, "hola"), &[0.1; 1600]).await;
        f.ctx.handle(shadow(4, 1, 1), &[0.1; 1600]).await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 4,
                    quality: quality("hola"),
                },
                &[0.1; 1600],
            )
            .await;
        f.ctx.handle(partial(4, 2, "tarde"), &[0.1; 1600]).await;

        let events = drain_control(&mut f.control_rx);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ControlEvent::SttShadowReport { .. })),
            "the pre-final shadow report is published"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ControlEvent::SttPartial { revision: 2, .. })),
            "a post-final partial must not publish"
        );
    }

    /// Final gates still run, and a rejected final keeps its shadow diagnostics.
    #[tokio::test]
    async fn shadow_report_is_emitted_for_no_speech_rejection() {
        let mut f = diagnostic_fixture();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 5 }, &[0.1; 1600])
            .await;
        f.ctx.handle(shadow(5, 0, 0), &[0.1; 1600]).await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 5,
                    quality: TranscriptionQuality::empty(),
                },
                &[0.1; 1600],
            )
            .await;
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
        f.ctx.handle(shadow(5, 0, 0), &[0.1; 1600]).await;
        let events = drain_control(&mut f.control_rx);
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event, ControlEvent::SttShadowReport { .. }))
                .count(),
            1,
            "the pre-final report survives NoSpeechGate; the late one is dropped"
        );
    }

    /// The speech path requests playback cancellation directly (the TTS actor
    /// may be blocked on a full output ring). Only the TTS cleanup clears it.
    #[tokio::test]
    async fn speechstart_requests_playback_cancel_immediately() {
        let mut f = fixture();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        assert!(
            f.ctx.play_cancel().load(Ordering::SeqCst),
            "SpeechStart must request cancellation before the TTS actor observes it"
        );
    }

    /// The flag is reset by the TTS task after cleanup; a later utterance must
    /// not inherit the previous cancellation state.
    #[tokio::test]
    async fn later_utterance_does_not_inherit_cancelled_playback() {
        let mut f = fixture();
        let cancel = f.ctx.play_cancel();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        // tts_task cleanup: the only writer allowed to clear the flag.
        cancel.store(false, Ordering::SeqCst);
        f.ctx
            .handle(
                SpeechEvent::Speech(seneschal_core::stt::PartialTranscript {
                    segment_seq: 1,
                    revision: 1,
                    text: "hola".into(),
                    legacy_delta: false,
                }),
                &[0.1; 1600],
            )
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("hola"),
                },
                &[0.1; 1600],
            )
            .await;
        assert!(
            !cancel.load(Ordering::SeqCst),
            "a normal turn must not request playback cancellation"
        );

        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;
        assert!(
            cancel.load(Ordering::SeqCst),
            "a later barge-in must request cancellation again"
        );
    }

    /// P2: SpeechStart fires BARGE_IN, opens a new utterance epoch, and does
    /// NOT touch the STT pipeline (barge-in never cancels STT/VAD).
    #[tokio::test]
    async fn speechstart_fires_barge_in_and_opens_epoch() {
        let mut f = fixture();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 7 }, &[0.1; 1600])
            .await;
        assert_eq!(
            f.barge_in_rx.try_recv().ok(),
            Some(0),
            "barge-in must fire with the wildcard cancel id"
        );
        assert_eq!(f.ctx.utterance_epoch(), 1);
        assert_eq!(f.ctx.active_segment_seq(), 7);
        assert!(f.ctx.speech_open());
        assert!(f.transcript_rx.try_recv().is_err());
    }

    /// P4: a current SpeechEnd with valid text hands the transcript to the LLM.
    #[tokio::test]
    async fn speechend_launches_transcript_for_active_segment() {
        let mut f = fixture();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 3 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 3,
                    quality: quality("hola"),
                },
                &[0.1; 1600],
            )
            .await;
        let text = recv_transcript(&mut f.transcript_rx)
            .await
            .expect("transcript must reach the LLM channel");
        assert_eq!(text, "hola");
    }

    /// A SpeechEnd from a superseded segment (a barge-in opened a newer
    /// utterance) is still user speech: it must reach the LLM exactly once,
    /// without clearing the new utterance's timing.
    #[tokio::test]
    async fn late_speech_end_after_new_speechstart_is_delivered() {
        let mut f = fixture();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        // Barge-in: the user starts a new utterance.
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;
        // The old segment's decode finally completes.
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("vieja"),
                },
                &[0.1; 1600],
            )
            .await;
        // The new utterance is still open: its start time must survive.
        assert!(
            f.ctx.speech_open(),
            "a late final must not clear the new utterance timing"
        );
        assert_eq!(
            recv_transcript(&mut f.transcript_rx)
                .await
                .expect("the old final is still user speech"),
            "vieja"
        );

        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 2,
                    quality: quality("nueva"),
                },
                &[0.1; 1600],
            )
            .await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx)
                .await
                .expect("the new final dispatches"),
            "nueva"
        );
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
    }

    #[tokio::test]
    async fn late_final_after_timeout_abort_is_adopted() {
        let mut f = fixture();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechAborted {
                    segment_seq: 1,
                    reason: SpeechAbortReason::FinalTimeout,
                },
                &[0.1; 1600],
            )
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("tarde pero válida"),
                },
                &[0.1; 1600],
            )
            .await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx)
                .await
                .expect("a late final after an abort is still user speech"),
            "tarde pero válida"
        );
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
    }

    /// Legacy trace equivalence (`Start(1) → End(1) → Start(2) → late End(1)
    /// → End(2)`): two barge-in epochs, the late old final delivered once, and
    /// two distinct logical turn IDs with exactly their own text.
    #[tokio::test]
    async fn legacy_trace_start_end_start_late_end() {
        let mut f = fixture();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        assert_eq!(f.barge_in_rx.try_recv().ok(), Some(0));
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("uno"),
                },
                &[0.1; 1600],
            )
            .await;
        let first = recv_frame(&mut f.transcript_rx).await.unwrap();

        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;
        assert_eq!(f.barge_in_rx.try_recv().ok(), Some(0));
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("vieja"),
                },
                &[0.1; 1600],
            )
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 2,
                    quality: quality("dos"),
                },
                &[0.1; 1600],
            )
            .await;
        let second = recv_frame(&mut f.transcript_rx).await.unwrap();

        match (first, second) {
            (
                PipelineFrame::TranscriptReady {
                    utterance_id: a,
                    text: ta,
                    origin: DispatchOrigin::Legacy,
                },
                PipelineFrame::TranscriptReady {
                    utterance_id: b,
                    text: tb,
                    origin: DispatchOrigin::Legacy,
                },
            ) => {
                assert_eq!(ta, "uno");
                assert_eq!(tb, "dos");
                assert_ne!(a, b);
            }
            other => panic!("expected two legacy transcripts, got {other:?}"),
        }
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
        assert_eq!(f.ctx.utterance_epoch(), 2);
    }

    async fn recv_frame(rx: &mut mpsc::Receiver<PipelineFrame>) -> Option<PipelineFrame> {
        match tokio::time::timeout(std::time::Duration::from_millis(200), rx.recv()).await {
            Ok(Some(frame)) => Some(frame),
            _ => None,
        }
    }

    /// Issue #43: a held segment followed by a renewal and a completion emits
    /// exactly one logical turn with both authoritative texts in acoustic order.
    #[tokio::test]
    async fn agent_owned_continuation_dispatches_one_assembled_turn() {
        let mut f = fixture();
        f.ctx.set_agent_owned();

        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("vamos a"),
                },
                &[0.1; 1600],
            )
            .await;
        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "a held final must not reach the LLM"
        );
        let logical = f.ctx.active_logical_turn().expect("assembling turn");
        assert!(f.ctx.assembling());
        assert!(
            f.ctx.announcements_blocked(),
            "a held logical turn must block announcements"
        );

        // Continuation onset: barge-in fires and the epoch advances, but the
        // logical turn does not change.
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 2,
                    quality: quality("empezar"),
                },
                &[0.1; 1600],
            )
            .await;
        f.ctx
            .decide(logical, 2, seneschal_core::pipeline::TurnDecision::Complete)
            .await;

        let frame = recv_frame(&mut f.transcript_rx)
            .await
            .expect("one assembled transcript");
        match frame {
            PipelineFrame::TranscriptReady {
                utterance_id,
                text,
                origin,
            } => {
                assert_eq!(utterance_id, logical.0);
                assert_eq!(text, "vamos a empezar");
                assert_eq!(origin, DispatchOrigin::AgentOwned);
            }
            other => panic!("expected TranscriptReady, got {other:?}"),
        }
        assert!(!f.ctx.assembling());
        assert_eq!(
            f.ctx.utterance_epoch(),
            2,
            "each onset advances barge-in epoch"
        );
        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "dispatch is exactly once"
        );
    }

    /// Issue #43 review: a duplicate late final for a segment whose snapshot
    /// was already consumed must be idempotent. It must not be misread as
    /// `AudioUnavailable` and fault the text the first final accepted.
    #[tokio::test]
    async fn agent_owned_duplicate_late_final_keeps_accepted_text() {
        let mut f = fixture();
        f.ctx.set_agent_owned();

        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;
        let logical = f.ctx.active_logical_turn().expect("assembling turn");
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("primera"),
                },
                &[0.1; 1600],
            )
            .await;
        // Duplicate final: the audio snapshot is already consumed, so without
        // the idempotence guard this would fault the assembly as missing PCM.
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("duplicada"),
                },
                &[0.1; 1600],
            )
            .await;
        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "a held final must not dispatch"
        );

        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 2,
                    quality: quality("segunda"),
                },
                &[0.1; 1600],
            )
            .await;
        f.ctx
            .decide(logical, 2, seneschal_core::pipeline::TurnDecision::Complete)
            .await;

        let frame = recv_frame(&mut f.transcript_rx)
            .await
            .expect("assembled transcript");
        match frame {
            PipelineFrame::TranscriptReady {
                utterance_id, text, ..
            } => {
                assert_eq!(utterance_id, logical.0);
                assert_eq!(
                    text, "primera segunda",
                    "the duplicate final must not erase the accepted text"
                );
            }
            other => panic!("expected TranscriptReady, got {other:?}"),
        }
    }

    /// Issue #43 review: a stale typed abort still contributes its audio chunk
    /// to the buffer, or the active continuation segment loses PCM during
    /// speaker verification.
    #[tokio::test]
    async fn stale_abort_keeps_active_segment_audio() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;

        let before = f.ctx.buffered_samples();
        f.ctx
            .handle(
                SpeechEvent::SpeechAborted {
                    segment_seq: 1,
                    reason: SpeechAbortReason::FinalTimeout,
                },
                &[0.1; 1600],
            )
            .await;
        assert_eq!(
            f.ctx.buffered_samples(),
            before + 1600,
            "the stale abort's chunk still belongs to the active segment buffer"
        );
    }

    /// Issue #43 review: a duplicate Complete after dispatch is a no-op; it
    /// must not clear the announcement block or force the active LLM turn idle.
    #[tokio::test]
    async fn duplicate_complete_after_dispatch_does_not_clear_announcements() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("hola"),
                },
                &[0.1; 1600],
            )
            .await;
        let logical = f.ctx.active_logical_turn().unwrap();
        f.ctx
            .decide(logical, 1, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert!(recv_frame(&mut f.transcript_rx).await.is_some());
        assert!(!f.ctx.assembling());
        // Drain the legitimate state transitions from the first turn; the
        // duplicate decision below must not add another Idle.
        #[cfg(feature = "tui")]
        let _ = f.ctx.drain_tui_states();

        // Simulate an announcement block that a later held turn installed.
        f.ctx.set_assembling_for_test(true);
        assert!(f.ctx.announcement_assembling());
        f.ctx
            .decide(logical, 1, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert!(
            f.ctx.announcement_assembling(),
            "a duplicate Complete must not clear the held-turn flag"
        );
        assert!(
            f.ctx.announcements_blocked(),
            "a duplicate Complete must not clear the block"
        );
        #[cfg(feature = "tui")]
        {
            let states = f.ctx.drain_tui_states();
            assert!(
                !states
                    .iter()
                    .any(|state| matches!(state, seneschal_tui::events::PipelineState::Idle)),
                "a duplicate Complete must not emit TUI Idle: {states:?}"
            );
        }
    }

    /// Issue #43 review: Complete before the final, then an authoritative empty
    /// final, consumes the turn without dispatching. The active segment is
    /// terminal, so speaking/assembling flags and TUI must be released.
    #[tokio::test]
    async fn complete_before_empty_final_releases_pending_state() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        let logical = f.ctx.active_logical_turn().unwrap();
        f.ctx
            .decide(logical, 1, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert!(f.ctx.announcement_user_speaking());
        assert!(f.ctx.announcement_assembling());

        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: TranscriptionQuality::empty(),
                },
                &[0.1; 1600],
            )
            .await;

        assert!(!f.ctx.assembling());
        assert!(!f.ctx.announcement_assembling());
        assert!(
            !f.ctx.announcement_user_speaking(),
            "an active terminal empty final must clear the speaking flag"
        );
        assert!(
            !f.ctx.announcements_blocked(),
            "no logical turn or speech may block announcements"
        );
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
        #[cfg(feature = "tui")]
        {
            let states = f.ctx.drain_tui_states();
            assert!(
                states
                    .iter()
                    .any(|state| matches!(state, seneschal_tui::events::PipelineState::Idle)),
                "the consumed turn must return the TUI to Idle: {states:?}"
            );
        }
    }

    /// Issue #43 review: a closing turn can dispatch directly on its final
    /// (after Complete), bypassing the hold branch. A gate-out must still clear
    /// the active speaking flag and the assembly block.
    #[tokio::test]
    async fn closing_gated_out_turn_clears_user_speaking() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .conv_mode()
            .set(seneschal_common::tools::ConversationMode::Ambient);
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        let logical = f.ctx.active_logical_turn().unwrap();
        f.ctx
            .decide(logical, 1, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert!(f.ctx.announcement_user_speaking());

        // No wake word in Ambient → the dispatched final is gated out.
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("sin palabra"),
                },
                &[0.1; 1600],
            )
            .await;

        assert!(!f.ctx.assembling());
        assert!(!f.ctx.announcement_assembling());
        assert!(
            !f.ctx.announcement_user_speaking(),
            "a gated-out closing turn must clear the speaking flag"
        );
        assert!(!f.ctx.announcements_blocked());
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
    }

    /// Issue #43 review: aborting the newest segment with a skippable onset
    /// must keep an earlier pending segment's assembly blocked for
    /// announcements/decay.
    #[tokio::test]
    async fn unconfirmed_abort_of_new_onset_keeps_assembly_blocked() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechAborted {
                    segment_seq: 2,
                    reason: SpeechAbortReason::UnconfirmedOnset,
                },
                &[0.1; 1600],
            )
            .await;

        assert!(
            f.ctx.assembling(),
            "segment 1 is still awaiting its authoritative final"
        );
        assert!(
            f.ctx.announcement_assembling(),
            "a live assembly must keep the announcement/decay guard set"
        );
        assert!(f.ctx.announcements_blocked());
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
    }

    /// Issue #43 review: an abort for a segment that was already dispatched
    /// must not touch the active LLM turn's TUI/announcement state.
    #[tokio::test]
    async fn late_abort_after_dispatch_is_a_noop() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("hola"),
                },
                &[0.1; 1600],
            )
            .await;
        let logical = f.ctx.active_logical_turn().unwrap();
        f.ctx
            .decide(logical, 1, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert!(recv_frame(&mut f.transcript_rx).await.is_some());
        #[cfg(feature = "tui")]
        let _ = f.ctx.drain_tui_states();

        // Simulate a later held-state guard; the stale abort must not clear it.
        f.ctx.set_assembling_for_test(true);
        f.ctx
            .handle(
                SpeechEvent::SpeechAborted {
                    segment_seq: 1,
                    reason: SpeechAbortReason::FinalTimeout,
                },
                &[0.1; 1600],
            )
            .await;
        assert!(
            f.ctx.announcement_assembling(),
            "a late abort must not clear the announcement guard"
        );
        #[cfg(feature = "tui")]
        {
            let states = f.ctx.drain_tui_states();
            assert!(
                !states
                    .iter()
                    .any(|state| matches!(state, seneschal_tui::events::PipelineState::Idle)),
                "a late abort must not emit TUI Idle: {states:?}"
            );
        }
    }

    /// Issue #43 review: a saturated ring must be rebased for each agent-owned
    /// continuation. Otherwise the new segment's start offset points at
    /// capacity, yielding empty speaker PCM and discarding accepted text.
    #[tokio::test]
    async fn saturated_ring_is_rebased_for_continuation_segments() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        // Fill the test ring (60 s / 16 kHz) exactly to capacity.
        for revision in 1..=600 {
            f.ctx
                .handle(partial(1, revision, "audio"), &[0.1; 1600])
                .await;
        }

        // A renewed onset snapshots segment 1 and rebases the ring for segment 2.
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;
        assert_eq!(
            f.ctx.segment_snapshot_len(1),
            Some(960_000),
            "the full preceding segment must be retained"
        );
        assert_eq!(
            f.ctx.active_audio_len(2),
            Some(1600),
            "the new segment must start from a rebased, non-empty ring"
        );

        // Late final for the saturated segment still has its own PCM.
        let logical = f.ctx.active_logical_turn().unwrap();
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("primera"),
                },
                &[0.1; 1600],
            )
            .await;
        // Active final of the continuation must also see non-empty PCM.
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 2,
                    quality: quality("segunda"),
                },
                &[0.1; 1600],
            )
            .await;
        f.ctx
            .decide(logical, 2, seneschal_core::pipeline::TurnDecision::Complete)
            .await;

        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("primera segunda")
        );
    }

    /// Issue #43: a late final for a registered continuation segment is
    /// accepted, uses its own audio/timing, and never clears the new onset.
    #[tokio::test]
    async fn agent_owned_late_final_does_not_clear_new_onset() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;
        let logical = f.ctx.active_logical_turn().unwrap();
        assert!(f.ctx.has_segment_snapshot(1));
        // Drop the Listening event emitted by the renewed onset so the next
        // drain only reflects the late final.
        #[cfg(feature = "tui")]
        let _ = f.ctx.drain_tui_states();

        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("vieja"),
                },
                &[0.1; 1600],
            )
            .await;
        assert!(
            f.ctx.speech_open(),
            "a late old final must not clear the new segment's onset"
        );
        assert!(
            f.ctx.user_speaking(),
            "a late old final must not clear the renewed segment's speaking state"
        );
        #[cfg(feature = "tui")]
        {
            let states = f.ctx.drain_tui_states();
            assert!(
                !states.contains(&seneschal_tui::events::PipelineState::Idle),
                "a late old final must not mark the renewed onset idle: {states:?}"
            );
        }
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());

        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 2,
                    quality: quality("nueva"),
                },
                &[0.1; 1600],
            )
            .await;
        f.ctx
            .decide(logical, 2, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("vieja nueva")
        );
    }

    /// Issue #43: a genuine new turn cannot inherit old buffered text, and a
    /// late/duplicate final cannot resurrect the dispatched turn.
    #[tokio::test]
    async fn agent_owned_new_turn_does_not_inherit_dispatched_text() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("vieja"),
                },
                &[0.1; 1600],
            )
            .await;
        let first = f.ctx.active_logical_turn().unwrap();
        f.ctx
            .decide(first, 1, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("vieja")
        );

        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;
        // Late duplicate/old final: rejected.
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("vieja"),
                },
                &[0.1; 1600],
            )
            .await;
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());

        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 2,
                    quality: quality("nueva"),
                },
                &[0.1; 1600],
            )
            .await;
        let second = f.ctx.active_logical_turn().unwrap();
        assert_ne!(first, second);
        f.ctx
            .decide(second, 2, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        let frame = recv_frame(&mut f.transcript_rx).await.unwrap();
        match frame {
            PipelineFrame::TranscriptReady {
                utterance_id, text, ..
            } => {
                assert_eq!(utterance_id, second.0);
                assert_eq!(text, "nueva");
            }
            other => panic!("expected TranscriptReady, got {other:?}"),
        }
    }

    /// Issue #43: an unresolved abort faults prior buffered text; a later
    /// registered onset is re-homed and can only dispatch its own clean text.
    #[tokio::test]
    async fn agent_owned_unresolved_abort_never_dispatches_old_text() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("vieja"),
                },
                &[0.1; 1600],
            )
            .await;
        let old = f.ctx.active_logical_turn().unwrap();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 3 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechAborted {
                    segment_seq: 2,
                    reason: SpeechAbortReason::FinalTimeout,
                },
                &[0.0; 1600],
            )
            .await;

        let fresh = f.ctx.active_logical_turn().expect("later segment re-homed");
        assert_ne!(fresh, old);
        f.ctx
            .decide(old, 1, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());

        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 3,
                    quality: quality("limpia"),
                },
                &[0.1; 1600],
            )
            .await;
        f.ctx
            .decide(fresh, 3, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("limpia")
        );
    }

    /// Issue #43: partial diagnostics never become assembler text, even when
    /// completion is requested without an authoritative final.
    #[tokio::test]
    async fn agent_owned_partials_never_dispatch() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(partial(1, 1, "solo parcial"), &[0.1; 1600])
            .await;
        let logical = f.ctx.active_logical_turn().unwrap();
        f.ctx
            .decide(logical, 1, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
        assert!(f.ctx.assembling(), "missing final keeps the turn waiting");
    }

    /// Issue #43: an authoritative final whose audio snapshot was evicted must
    /// fault the assembly instead of leaving a `Missing` final forever.
    #[tokio::test]
    async fn agent_owned_evicted_snapshot_faults_instead_of_waiting_forever() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        let old = f.ctx.active_logical_turn().unwrap();
        // Fill the snapshot ring past its cap so segment 1's audio is evicted.
        for seq in 2..=(MAX_SEGMENT_SNAPSHOTS as u64 + 2) {
            f.ctx
                .handle(SpeechEvent::SpeechStart { segment_seq: seq }, &[0.1; 1600])
                .await;
        }
        assert!(
            !f.ctx.has_segment_snapshot(1),
            "the oldest snapshot must be evicted at the cap"
        );
        assert_eq!(f.ctx.active_logical_turn(), Some(old));

        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("vieja"),
                },
                &[0.1; 1600],
            )
            .await;

        // The unresolved segment faults the old turn; later registered
        // segments are re-homed under a fresh logical ID so their own clean
        // speech stays usable.
        let fresh = f
            .ctx
            .active_logical_turn()
            .expect("later segments re-homed");
        assert_ne!(fresh, old);
        assert!(f.ctx.assembling(), "the later segments still assemble");
        f.ctx
            .decide(old, 1, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "the faulted segment's text can never dispatch"
        );
    }

    /// Issue #43: an all-empty completion consumes the logical turn without a
    /// frame, so it must release the announcement block the held final set.
    #[tokio::test]
    async fn agent_owned_empty_completion_releases_queued_announcement() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        // Queue after the onset: `SpeechStart` interrupts legacy announcements.
        f.ctx.queue_announcement("agent", "resultado");
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: TranscriptionQuality::empty(),
                },
                &[0.1; 1600],
            )
            .await;
        let logical = f.ctx.active_logical_turn().unwrap();
        assert!(
            f.ctx.announcements_blocked(),
            "a held logical turn blocks announcements"
        );

        f.ctx
            .decide(logical, 1, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert!(!f.ctx.assembling(), "all-empty turn is consumed");
        assert!(
            !f.ctx.announcements_blocked(),
            "no logical turn remains, so announcements must be released"
        );
        assert_eq!(f.ctx.pop_announcement_task().as_deref(), Some("agent"));
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
    }

    /// Issue #43: an incompatible-speaker fault also consumes the pending turn
    /// without a frame, releasing the announcement block.
    #[tokio::test]
    async fn agent_owned_speaker_fault_releases_queued_announcement() {
        let mut f = fixture();
        f.ctx.set_agent_owned();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[0.1; 1600])
            .await;
        f.ctx
            .force_final(1, SegmentSpeech::new("uno", true, "Usuario"));
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[0.1; 1600])
            .await;
        // Queue after the onset: `SpeechStart` interrupts legacy announcements.
        f.ctx.queue_announcement("agent", "resultado");
        f.ctx
            .force_final(2, SegmentSpeech::new("dos", false, "Otra"));
        // Simulate the active final closing speech while the logical turn is
        // still held (the force-seeded final bypasses the audio path).
        f.ctx.mark_user_speaking(false);
        f.ctx.mark_assembling(true);
        let logical = f.ctx.active_logical_turn().unwrap();

        f.ctx
            .decide(logical, 2, seneschal_core::pipeline::TurnDecision::Complete)
            .await;
        assert!(!f.ctx.assembling(), "the speaker fault consumes the turn");
        assert!(
            !f.ctx.announcements_blocked(),
            "no logical turn remains, so announcements must be released"
        );
        assert_eq!(f.ctx.pop_announcement_task().as_deref(), Some("agent"));
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
    }

    /// NoSpeechGate: an empty/junk transcription is rejected and nothing is
    /// launched (FSM reset paths stay exercised via the TUI cfg when enabled).
    #[tokio::test]
    async fn no_speech_transcription_is_rejected() {
        let mut f = fixture();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 4 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 4,
                    quality: TranscriptionQuality {
                        text: String::new(),
                        no_speech_prob: 0.0,
                        avg_logprob: 0.0,
                        compression_ratio: 0.0,
                    },
                },
                &[0.1; 1600],
            )
            .await;
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
    }

    /// Queue-backed path: the complete PCM arrives with UtteranceReady and is
    /// used for the final without relying on the per-event speech buffer.
    #[tokio::test]
    async fn owned_utterance_final_is_delivered_from_its_own_pcm() {
        let mut f = fixture();
        f.ctx.set_async_stt();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 21 }, &[])
            .await;
        f.ctx
            .handle(
                SpeechEvent::UtteranceReady {
                    segment_seq: 21,
                    audio: Arc::new(vec![0.1; 16_000]),
                    trailing_silence: 0,
                },
                &[],
            )
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 21,
                    quality: quality("hola desde la cola"),
                },
                &[],
            )
            .await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("hola desde la cola")
        );
    }

    /// A result for an earlier utterance waits while a newer utterance is
    /// still open, then both are delivered in acoustic order.
    #[tokio::test]
    async fn owned_finals_wait_for_speech_and_keep_acoustic_order() {
        let mut f = fixture();
        f.ctx.set_async_stt();
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 1 }, &[])
            .await;
        f.ctx
            .handle(
                SpeechEvent::UtteranceReady {
                    segment_seq: 1,
                    audio: Arc::new(vec![0.1; 16_000]),
                    trailing_silence: 0,
                },
                &[],
            )
            .await;
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 2 }, &[])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 1,
                    quality: quality("primera"),
                },
                &[],
            )
            .await;
        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "an earlier result must not answer while the user is still speaking"
        );

        f.ctx
            .handle(
                SpeechEvent::UtteranceReady {
                    segment_seq: 2,
                    audio: Arc::new(vec![0.1; 16_000]),
                    trailing_silence: 0,
                },
                &[],
            )
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 2,
                    quality: quality("segunda"),
                },
                &[],
            )
            .await;
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("primera")
        );
        assert_eq!(
            recv_transcript(&mut f.transcript_rx).await.as_deref(),
            Some("segunda")
        );
    }

    /// Ambient mode without the wake word: the transcript is buffered, the
    /// LLM stays cold.
    #[tokio::test]
    async fn ambient_mode_without_wake_word_skips_llm() {
        let mut f = fixture();
        f.ctx.conv_mode().set(ConversationMode::Ambient);
        f.ctx
            .handle(SpeechEvent::SpeechStart { segment_seq: 9 }, &[0.1; 1600])
            .await;
        f.ctx
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq: 9,
                    quality: quality("qué hora es"),
                },
                &[0.1; 1600],
            )
            .await;
        assert!(recv_transcript(&mut f.transcript_rx).await.is_none());
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    #[test]
    fn active_main_speaker_responds_without_switching() {
        assert_eq!(
            mode_gate_decision(ConversationMode::Active, true, false),
            ModeGateDecision::Respond {
                switch_to_active: false
            }
        );
    }

    #[test]
    fn active_secondary_speaker_is_discarded() {
        assert_eq!(
            mode_gate_decision(ConversationMode::Active, false, true),
            ModeGateDecision::GatedOut
        );
    }

    #[test]
    fn main_wake_word_in_both_ambient_modes_returns_to_active() {
        for mode in [ConversationMode::Ambient, ConversationMode::AmbientLocked] {
            assert_eq!(
                mode_gate_decision(mode, true, true),
                ModeGateDecision::Respond {
                    switch_to_active: true
                }
            );
        }
    }

    #[test]
    fn secondary_wake_word_in_ambient_responds_but_keeps_mode() {
        for mode in [ConversationMode::Ambient, ConversationMode::AmbientLocked] {
            assert_eq!(
                mode_gate_decision(mode, false, true),
                ModeGateDecision::Respond {
                    switch_to_active: false
                }
            );
        }
    }

    #[test]
    fn ambient_without_wake_word_remains_gated() {
        for mode in [ConversationMode::Ambient, ConversationMode::AmbientLocked] {
            assert_eq!(
                mode_gate_decision(mode, true, false),
                ModeGateDecision::GatedOut
            );
            assert_eq!(
                mode_gate_decision(mode, false, false),
                ModeGateDecision::GatedOut
            );
        }
    }
}
