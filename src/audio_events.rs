//! Audio-side `SpeechEvent` handler, extracted verbatim from the main audio
//! loop so the STT/VAD contract (`doc/stt-contract.md`) is testable end-to-end
//! with mock providers and no audio hardware or models.
//!
//! Contract implemented here:
//! - P2: `SpeechStart` fires BARGE_IN (cancelling the in-flight LLM request,
//!   the SentenceSplitter and all TTS queue + playback) and records the
//!   segment seq; a `SpeechEnd` with a different seq is stale (a barge-in
//!   opened a newer utterance) and is dropped — its transcript never reaches
//!   the LLM. STT/VAD are never cancelled by barge-in.
//! - P4: the LLM launch is gated on the final `SpeechEnd` transcript, after
//!   the `NoSpeechGate` quality filter and the ambient/wake-word gating.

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
use seneschal_core::pipeline::{AnnouncementWindow, PipelineEvents, PipelineFrame};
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
                *self.t_speech_start = Some(Instant::now());
                info!(target: "performance", "[+0ms] SpeechStart (seq {segment_seq})");
                #[cfg(feature = "tui")]
                self.tui_state(seneschal_tui::events::PipelineState::Listening);
                *self.last_speech_at.lock().unwrap() = Instant::now();

                info!(target: "pipeline", "SpeechStart — firing BARGE_IN");
                self.events
                    .barge_in_tx
                    .send(self.utterance_epoch.load(Ordering::SeqCst))
                    .ok();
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

                let current_commits = self.turn_commit_counter.load(Ordering::SeqCst);
                if current_commits > *self.last_cleared_commit {
                    self.speech_buffer.clear();
                    *self.last_cleared_commit = current_commits;
                }
                *self.speech_buffer_start_offset = self.speech_buffer.sample_count();
                self.speech_buffer.push(mono);

                self.utterance_epoch.fetch_add(1, Ordering::SeqCst);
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
                self.speech_buffer.push(mono);

                // Stale result: a newer SpeechStart (barge-in) opened a
                // different utterance, so this end belongs to superseded
                // speech. Drop it — its transcript must never reach the LLM
                // under the new utterance id.
                if segment_seq != *self.active_segment_seq {
                    debug!(
                        target: "pipeline",
                        "Stale SpeechEnd (seq {segment_seq}, active {}) — dropped after barge-in",
                        *self.active_segment_seq
                    );
                    return;
                }

                // Late partials/reports for this segment must not publish, even
                // when an existing final gate rejects the final itself.
                self.partial_gate.on_final(segment_seq);

                // NoSpeechGate: reject non-speech transcriptions
                if self.no_speech_gate.should_reject(&quality) {
                    debug!(target: "nospeechgate", "NoSpeechGate rejected transcription, skipping");
                    *self.t_speech_start = None;
                    #[cfg(feature = "tui")]
                    self.tui_state(seneschal_tui::events::PipelineState::Idle);
                    return;
                }

                let segment_duration_ms = self
                    .t_speech_start
                    .as_ref()
                    .map(|t| t.elapsed().as_millis() as u32)
                    .unwrap_or(0);

                // Wall-clock duration can be tiny on the short-utterance
                // path (SpeechStart fires at finalize, Apple returns in
                // ~50–200ms). NoSpeechGate already rejected empty/junk;
                // accept non-empty gated text even if wall duration is low.
                if segment_duration_ms < MIN_SPEECH_DURATION_MS && quality.text.trim().is_empty() {
                    debug!(target: "pipeline", "Too short ({}ms), skipping", segment_duration_ms);
                    *self.t_speech_start = None;
                    #[cfg(feature = "tui")]
                    self.tui_state(seneschal_tui::events::PipelineState::Idle);
                    return;
                }

                let current_commits = self.turn_commit_counter.load(Ordering::SeqCst);
                if current_commits > *self.last_cleared_commit {
                    *self.last_cleared_commit = current_commits;
                }
                let audio = self
                    .speech_buffer
                    .get_samples_from(*self.speech_buffer_start_offset);
                let duration_ms = audio.len() as u32 * 1000 / self.source_sample_rate;

                info!(target: "pipeline", "Speech: {}ms (segment {}ms)", duration_ms, segment_duration_ms);

                let mut segment_text = quality.text;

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

                // ── Speaker verification (synchronous, CPU-blocking) ──
                // issue #220: the verification is best-effort. A failed
                // JoinHandle used to `.unwrap()` — panicking the audio
                // loop and killing the whole pipeline (no state events
                // ever reach the TUI again). On failure, fall back to the
                // default speaker identity so the utterance still flows.
                let (is_main_speaker, speaker_label) =
                    if let Some(ref analyzer) = self.identity_analyzer {
                        let analyzer = Arc::clone(analyzer);
                        let audio_c = audio.clone();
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
                    };

                // ── Mode-change side effects (streak, ambient buffer) ──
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
                    // Buffer non-main-speaker transcript regardless of mode.
                    self.ambient_buffer
                        .lock()
                        .unwrap()
                        .push(speaker_label.clone(), segment_text.clone());
                    debug!(
                        target: "pipeline",
                        "Ambient buffer ← {speaker_label}: {}",
                        segment_text
                    );
                } else {
                    *self.non_user_streak.lock().unwrap() = 0;
                }

                // ── Permission gate (issue #167) ────────────────────────
                // Previously this branch re-transcribed the audio and
                // mapped keywords (sí/no) to the ACP option. The voice
                // path no longer intercepts permissions: the user's
                // spoken answer flows through the normal transcript
                // pipeline and the frontend LLM resolves the pending
                // permission by calling `respond_agent_permission`. The
                // gate itself is still drained by `cancel_scope` at the
                // end of every ACP prompt and by the HTTP control API.

                let stt_elapsed_ms = segment_duration_ms as u128;
                info!(
                    target: "performance",
                    "[+{}ms] STT transcription complete (audio={}samples, {}chars)",
                    stt_elapsed_ms, audio.len(), segment_text.len()
                );
                debug!(target: "stt", "Segment final: {}", segment_text);

                if segment_text.trim().is_empty() {
                    debug!(target: "pipeline", "Empty transcription — skipping");
                    // issue #220: the TUI was set to Transcribing above;
                    // this rejection branch must return it to Idle or the
                    // status bar stays stuck on TRANSCRIBING.
                    #[cfg(feature = "tui")]
                    self.tui_state(seneschal_tui::events::PipelineState::Idle);
                    return;
                }

                // ── Ambient/Active mode gating with wake word ─────────
                let mode_snapshot = self.conv_mode.get();
                let is_ambient = matches!(
                    mode_snapshot,
                    ConversationMode::Ambient | ConversationMode::AmbientLocked
                );
                // issue #228: WAKE_WORD may hold a comma-separated
                // list; any entry triggers a response.
                let has_wake_word = self.config.has_wake_word(&segment_text);

                match mode_gate_decision(mode_snapshot, is_main_speaker, has_wake_word) {
                    ModeGateDecision::Respond {
                        switch_to_active: true,
                    } => {
                        // Main user + wake word → respond AND switch to Active
                        self.conv_mode.set(ConversationMode::Active);
                        info!(target: "pipeline", "Main user wake word — switching to Active");
                        // Fall through → respond normally
                    }
                    ModeGateDecision::Respond {
                        switch_to_active: false,
                    } => {
                        if is_ambient && !is_main_speaker {
                            // Secondary voice + wake word → respond BUT stay Ambient
                            info!(target: "pipeline", "Secondary voice wake word — responding, staying Ambient");
                        }
                        // Fall through → respond normally (mode unchanged)
                    }
                    ModeGateDecision::GatedOut => {
                        if is_ambient && is_main_speaker {
                            // No wake word → buffer and skip LLM pipeline.
                            self.ambient_buffer
                                .lock()
                                .unwrap()
                                .push(speaker_label.clone(), segment_text.clone());
                            debug!(target: "pipeline", "Ambient: main user without wake word — buffered");
                        }
                        // issue #220: this branch leaves the LLM pipeline
                        // cold, so Transcribing is never resolved by llm_task
                        // — reset the TUI here.
                        #[cfg(feature = "tui")]
                        self.tui_state(seneschal_tui::events::PipelineState::Idle);
                        return;
                    }
                }

                // ── Ambient context injection ──────────────────────────
                let mut final_text = segment_text;
                final_text = {
                    let buf = self.ambient_buffer.lock().unwrap();
                    if seneschal_core::audio::ambient_buffer::has_referential(&final_text) {
                        if let Some(ctx) = buf.format_context() {
                            format!("{ctx}\n---\n{final_text}")
                        } else {
                            final_text
                        }
                    } else {
                        final_text
                    }
                };

                if final_text.trim().is_empty() {
                    debug!(target: "pipeline", "Empty after context injection — skipping");
                    // issue #220: last rejection branch before the LLM
                    // hand-off — return the TUI to Idle so the bar
                    // doesn't stay stuck on TRANSCRIBING.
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
                let uid = self.utterance_epoch.load(Ordering::SeqCst);
                self.announcement_window
                    .lock()
                    .unwrap()
                    .set_user_speaking(false);
                self.announcement_window.lock().unwrap().begin_turn();
                self.transcript_tx
                    .send(PipelineFrame::TranscriptReady {
                        utterance_id: uid,
                        text: final_text,
                    })
                    .await
                    .ok();
            }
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
        #[cfg(feature = "tui")]
        tui_tx: tokio::sync::mpsc::UnboundedSender<seneschal_tui::events::TuiEvent>,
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
            let (tui_tx, _tui_rx) =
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
                #[cfg(feature = "tui")]
                tui_tx,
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
                #[cfg(feature = "tui")]
                tui_tx: self.tui_tx.clone(),
            };
            audio_events.handle(event, mono).await;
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
            "barge-in must fire with the interrupted epoch"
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

    /// P2: a SpeechEnd from a superseded segment (a barge-in opened a newer
    /// utterance) is dropped — no LLM launch, no stale text.
    #[tokio::test]
    async fn stale_speech_end_is_dropped_after_new_speechstart() {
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
            "stale end must not clear the new utterance timing"
        );
        assert!(
            recv_transcript(&mut f.transcript_rx).await.is_none(),
            "stale transcript must never reach the LLM"
        );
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
