use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{RwLock, broadcast, mpsc, watch};
use tracing::error;

use super::fsm::PipelineState;
use super::state::PipelineEvents;
use crate::audio::output::AudioOutput;
use crate::pipeline::frames::{PipelineFrame, PlaybackFeedback};
use crate::tts::TtsEngine;
use seneschal_common::TtsAudioPacket;
use seneschal_common::tui_events::{TuiEvent, TuiEventTx};
use tracing::info;

/// Shared handle for optional remote TTS routing.
///
/// When a remote WebSocket client connects, the remote server installs a sender here.
/// `tts_task` then forwards synthesized audio to that client instead of local CPAL.
pub type RemoteTtsTx = Arc<tokio::sync::Mutex<Option<tokio::sync::mpsc::Sender<TtsAudioPacket>>>>;

/// TTS engine shared with the Settings hot-apply path (issue #33).
pub type SharedTtsEngine = Arc<RwLock<TtsEngine>>;

/// TTS task: receives sentences from sen_task (and llm_task error paths) via typed channel,
/// synthesizes and plays each one.
///
/// Owns the FSM transitions into and out of `PipelineState::Speaking`:
/// - Sets `Speaking { utterance_id }` on the first sentence of each utterance.
/// - Sets `Idle` when the LLM's end-of-turn frame arrives: because frames are
///   FIFO and playback is serialised in this loop, that frame is always observed
///   after every sentence for the turn has finished playing. Mid-turn flushes
///   (`end_of_turn: false`, e.g. a foreground tool's narration) do not idle.
/// - Sets `Idle` when barge-in cancels the in-flight response. Issue #34.
///
/// Playback is incremental (issue #16): the provider streams PCM chunks and
/// they are written to the speaker as they arrive.
#[allow(clippy::too_many_arguments)]
pub async fn tts_task(
    events: Arc<PipelineEvents>,
    pipeline_state_tx: Arc<watch::Sender<PipelineState>>,
    t_vad_end: Arc<Mutex<Option<Instant>>>,
    mut sentences_rx: mpsc::Receiver<PipelineFrame>,
    tts: SharedTtsEngine,
    audio_output: Arc<AudioOutput>,
    tts_sample_rate: u32,
    play_cancel: Arc<AtomicBool>,
    tts_muted: Arc<AtomicBool>,
    has_audio_device: bool,
    tui_tx: Option<TuiEventTx>,
    announcement_window: Arc<Mutex<crate::pipeline::announcement_window::AnnouncementWindow>>,
    // When Some(sender) is installed (remote client connected), TTS is routed there
    // instead of the local speaker. Always present so core does not need a `remote` feature.
    remote_tts_tx: RemoteTtsTx,
    // Confirms completed sentences and turn settlement to the LLM history writer.
    feedback_tx: mpsc::UnboundedSender<PlaybackFeedback>,
) {
    let mut cancel_rx = events.barge_in_tx.subscribe();
    let mut first_sentence = true;
    let mut last_utterance_id: Option<u64> = None;
    // Turn currently owned by playback (last SentenceReady accepted),
    // independent of the FSM so a wildcard barge-in settles the right turn
    // even if the controller already returned the state to Idle.
    let mut active_turn: Option<u64> = None;
    // Frames preserved from a cancelled turn's queue (newer turns must still
    // play). They are processed before reading the channel again.
    let mut deferred_frames: VecDeque<PipelineFrame> = VecDeque::new();
    // Cancellations observed during another cancellation's cleanup. They must
    // be applied later, not discarded (otherwise a newer turn could play).
    let mut deferred_cancels: VecDeque<u64> = VecDeque::new();

    loop {
        // Barge-in is polled on every iteration — including while sentences are
        // queued or deferred — so a barge-in stops playback and drops the
        // cancelled turn's remaining queue immediately.
        let pending_cancel = deferred_cancels
            .pop_front()
            .or_else(|| match cancel_rx.try_recv() {
                Ok(id) => Some(id),
                Err(broadcast::error::TryRecvError::Lagged(_)) => Some(0),
                Err(broadcast::error::TryRecvError::Empty)
                | Err(broadcast::error::TryRecvError::Closed) => None,
            });
        if let Some(cancel) = pending_cancel {
            let cancel_id = Some(cancel);
            // A manual wildcard while the pipeline has no active turn belongs
            // to a stale onset (the legacy handler broadcasts one at every
            // SpeechStart) and must not drop a future turn's audio.
            if manual_cancel_is_noop(cancel_id, &pipeline_state_tx) {
                // Legacy AudioEvents sets play_cancel at every onset; it still
                // expects the TTS actor to clear it even when no audio is active.
                play_cancel.store(false, Ordering::SeqCst);
                continue;
            }
            if !should_apply_cancel(cancel_id, &pipeline_state_tx) {
                if cancel != 0 {
                    drop_frames_for_turn(&mut sentences_rx, &mut deferred_frames, cancel);
                }
                play_cancel.store(false, Ordering::SeqCst);
                continue;
            }
            handle_barge_in(
                &play_cancel,
                &pipeline_state_tx,
                &mut sentences_rx,
                &mut deferred_frames,
                &mut deferred_cancels,
                &mut cancel_rx,
                &mut first_sentence,
                &tui_tx,
                &announcement_window,
                cancel_id,
                &mut active_turn,
                Some(&feedback_tx),
            )
            .await;
            continue;
        }

        let next = if let Some(frame) = deferred_frames.pop_front() {
            Some(frame)
        } else {
            tokio::select! {
                biased;
                cancel = cancel_rx.recv() => {
                    let cancel_id = cancel.ok();
                    if manual_cancel_is_noop(cancel_id, &pipeline_state_tx) {
                        play_cancel.store(false, Ordering::SeqCst);
                        continue;
                    }
                    if !should_apply_cancel(cancel_id, &pipeline_state_tx) {
                        // A stale onset (a newer Thinking/Speaking turn is in
                        // the FSM) must still drop the old turn's queued audio,
                        // but without touching the current turn or `play_cancel`.
                        if let Some(id) = cancel_id
                            && id != 0
                        {
                            drop_frames_for_turn(&mut sentences_rx, &mut deferred_frames, id);
                        }
                        // The controller set this eagerly for the old turn; do
                        // not let it cancel the newer turn's playback.
                        play_cancel.store(false, Ordering::SeqCst);
                        continue;
                    }
                    handle_barge_in(
                        &play_cancel,
                        &pipeline_state_tx,
                        &mut sentences_rx,
                        &mut deferred_frames,
                        &mut deferred_cancels,
                        &mut cancel_rx,
                        &mut first_sentence,
                        &tui_tx,
                        &announcement_window,
                        cancel_id,
                        &mut active_turn,
                        Some(&feedback_tx),
                    ).await;
                    continue;
                }
                frame = sentences_rx.recv() => frame,
            }
        };

        match next {
            Some(PipelineFrame::SentenceReady {
                sentence,
                utterance_id,
            }) => {
                active_turn = Some(utterance_id);
                if tts_muted.load(Ordering::SeqCst) {
                    continue;
                }
                announcement_window.lock().unwrap().queue_audio();

                if has_audio_device {
                    if last_utterance_id != Some(utterance_id) {
                        let _ = pipeline_state_tx.send(PipelineState::Speaking { utterance_id });
                        last_utterance_id = Some(utterance_id);
                    }

                    if let Some(ref tx) = tui_tx {
                        tx.send(TuiEvent::StateChange(
                            seneschal_common::tui_events::PipelineState::Speaking,
                        ))
                        .ok();
                    }
                }

                // Move this response from "queued" to "playing". Without the
                // matching `start_playback`, `queue_audio` accumulated forever
                // and `AnnouncementWindow::is_blocked()` stayed true for the
                // rest of the session — so background results (deep worker,
                // external agents) were never announced.
                announcement_window.lock().unwrap().start_playback();

                // Phase 2: a promoted speculative answer may already have its
                // first clause synthesized privately. Use it only when this
                // exact clause is still present (lexical key match + TTL).
                let pre_synth = events.pre_synth.take(&sentence);
                let outcome = exec_sentence(
                    &tts,
                    &audio_output,
                    &remote_tts_tx,
                    &events,
                    &TtsEngineStreamArgs {
                        sentence: &sentence,
                        sample_rate: tts_sample_rate,
                        cancel: &play_cancel,
                        has_audio_device,
                        utterance_id,
                        first_sentence,
                    },
                    pre_synth,
                )
                .await;

                let first_sample_at = match &outcome {
                    SentenceOutcome::Completed { first_sample_at } => *first_sample_at,
                    _ => None,
                };
                let sentence_completed = matches!(&outcome, SentenceOutcome::Completed { .. });

                if let SentenceOutcome::Error(e) = &outcome {
                    error!(target: "tts", "TTS synthesis error: {}", e);
                    if let Some(ref tx) = tui_tx {
                        tx.send(TuiEvent::Error(format!("TTS synthesis error: {e}")))
                            .ok();
                    }
                }

                if let SentenceOutcome::Cancelled(cancel_id) = outcome {
                    // Cancelled mid-playback: barge-in path drains only the
                    // cancelled turn and preserves newer turns.
                    handle_barge_in(
                        &play_cancel,
                        &pipeline_state_tx,
                        &mut sentences_rx,
                        &mut deferred_frames,
                        &mut deferred_cancels,
                        &mut cancel_rx,
                        &mut first_sentence,
                        &tui_tx,
                        &announcement_window,
                        Some(cancel_id),
                        &mut active_turn,
                        Some(&feedback_tx),
                    )
                    .await;
                    continue;
                }

                if first_sentence && has_audio_device {
                    first_sentence = false;
                    if let (Some(t0), Some(played)) =
                        (t_vad_end.lock().unwrap().as_ref(), first_sample_at)
                    {
                        let elapsed = played
                            .checked_duration_since(*t0)
                            .unwrap_or_default()
                            .as_millis();
                        tracing::info!(
                            target: "performance",
                            utterance_id,
                            "[+{}ms] VAD close → FirstAudioPlayback",
                            elapsed
                        );
                    }
                }

                if sentence_completed {
                    let _ = feedback_tx.send(PlaybackFeedback::SentencePlayed {
                        utterance_id,
                        sentence,
                    });
                }

                announcement_window.lock().unwrap().finish_playback();
            }
            Some(PipelineFrame::LLMResponseDone {
                utterance_id,
                end_of_turn,
                ..
            }) => {
                // Frames are FIFO and playback is serialised in this loop, so an
                // end-of-turn frame is always observed after every `SentenceReady`
                // for that turn has finished playing. Only a real end-of-turn may
                // return the FSM to `Idle`; mid-turn flushes (`end_of_turn: false`,
                // e.g. a foreground tool's narration) keep the current state so
                // the follow-up answer does not briefly flash `Idle`.
                if end_of_turn {
                    try_set_idle(&pipeline_state_tx, &tui_tx, &announcement_window);
                    first_sentence = true;
                    let _ = feedback_tx.send(PlaybackFeedback::TurnSettled { utterance_id });
                    if active_turn == Some(utterance_id) {
                        active_turn = None;
                    }
                }
            }
            Some(_) => continue,
            None => {
                // Channel closed — settle the FSM before exiting.
                try_set_idle(&pipeline_state_tx, &tui_tx, &announcement_window);
                break;
            }
        }
    }
}

/// Result of synthesising + playing one sentence.
enum SentenceOutcome {
    Completed {
        /// Wall-clock instant of the first device callback, if this path used
        /// local audio output.
        first_sample_at: Option<Instant>,
    },
    /// Barge-in interrupted playback. The payload is the cancelled turn id
    /// (`0` = wildcard), so the caller preserves sentences from newer turns.
    Cancelled(u64),
    Error(anyhow::Error),
}

/// Synthesise `sentence` and stream it to the speaker (or remote sink).
#[allow(clippy::too_many_arguments)]
async fn exec_sentence(
    tts: &SharedTtsEngine,
    audio_output: &Arc<AudioOutput>,
    remote_tts_tx: &RemoteTtsTx,
    events: &Arc<PipelineEvents>,
    args: &TtsEngineStreamArgs<'_>,
    pre_synth: Option<crate::pipeline::speculation::CachedAudio>,
) -> SentenceOutcome {
    // Subscribe *before* synthesis so a barge-in that lands while the model is
    // synthesizing is never lost (the subscription must exist when the
    // broadcast is sent). Synchronous backends cannot be preempted mid-synth,
    // so a cancel that arrives during synthesis is drained right below, before
    // any audio is played.
    let mut cancel_rx = events.barge_in_tx.subscribe();

    let synth_result = match pre_synth {
        Some(cached) => {
            let (tx, rx) = mpsc::channel(1);
            let _ = tx.try_send(cached.samples.as_ref().clone());
            Ok(crate::tts::TtsStreamHandle {
                rx,
                sample_rate: cached.sample_rate,
            })
        }
        None => {
            let engine_guard = tts.read().await;
            let synth = engine_guard.synthesize_stream(args.sentence);
            tokio::pin!(synth);
            'synth: loop {
                tokio::select! {
                    biased;
                    cancel = cancel_rx.recv() => {
                        let cancel_id = cancel.ok().unwrap_or(0);
                        if cancel_id != 0 && !cancel_matches(cancel_id, args.utterance_id) {
                            continue 'synth;
                        }
                        return SentenceOutcome::Cancelled(cancel_id);
                    }
                    r = &mut synth => break 'synth r,
                }
            }
        }
    };

    let mut stream = match synth_result {
        Ok(stream) => stream,
        Err(error) => return SentenceOutcome::Error(error),
    };

    // A cancel that arrived while a non-streaming backend was synthesizing.
    if let Some(cancel_id) = drain_sentence_cancels(&mut cancel_rx, args.utterance_id) {
        return SentenceOutcome::Cancelled(cancel_id);
    }

    let mut first_chunk_emitted = false;
    let emit_first_chunk = |first_chunk_emitted: &mut bool| {
        if args.first_sentence && !*first_chunk_emitted {
            *first_chunk_emitted = true;
            events.emit_latency_at(
                args.utterance_id,
                super::LatencyStage::FirstSynthesisChunk,
                Instant::now(),
            );
        }
    };

    // Remote sink owns playback: accumulate chunks and send one packet.
    let remote_active = remote_tts_tx.lock().await.clone();
    if let Some(tx) = remote_active {
        let mut all: Vec<f32> = Vec::new();
        loop {
            tokio::select! {
                cancel = cancel_rx.recv() => {
                    let cancel_id = cancel.ok().unwrap_or(0);
                    if cancel_id != 0 && !cancel_matches(cancel_id, args.utterance_id) {
                        continue;
                    }
                    return SentenceOutcome::Cancelled(cancel_id);
                }
                chunk = stream.rx.recv() => match chunk {
                    Some(chunk) => {
                        emit_first_chunk(&mut first_chunk_emitted);
                        all.extend_from_slice(&chunk);
                    }
                    None => break,
                },
            }
        }
        let n = all.len();
        let packet = TtsAudioPacket {
            samples: all,
            sample_rate: stream.sample_rate,
        };
        info!(
            target: "remote",
            "Routing TTS to remote client ({n} samples @ {} Hz)",
            stream.sample_rate
        );
        if tx.send(packet).await.is_err() {
            tracing::warn!(target: "remote", "Remote TTS channel closed");
        }
        return SentenceOutcome::Completed {
            first_sample_at: None,
        };
    }

    if !args.has_audio_device {
        // Headless: drain the stream so the producer task finishes cleanly.
        loop {
            tokio::select! {
                cancel = cancel_rx.recv() => {
                    let cancel_id = cancel.ok().unwrap_or(0);
                    if cancel_id != 0 && !cancel_matches(cancel_id, args.utterance_id) {
                        continue;
                    }
                    return SentenceOutcome::Cancelled(cancel_id);
                }
                chunk = stream.rx.recv() => {
                    match chunk {
                        Some(_) => emit_first_chunk(&mut first_chunk_emitted),
                        None => break,
                    }
                }
            }
        }
        return SentenceOutcome::Completed {
            first_sample_at: None,
        };
    }

    let session = match crate::tts::blocking(|| {
        audio_output.start_stream(stream.sample_rate, Arc::clone(args.cancel))
    }) {
        Ok(s) => s,
        Err(e) => return SentenceOutcome::Error(e),
    };

    let mut first_audio_emitted = false;
    let mut emit_first_audio = |at: Instant| {
        if args.first_sentence && !first_audio_emitted {
            first_audio_emitted = true;
            events.emit_latency_at(
                args.utterance_id,
                super::LatencyStage::FirstAudioCallback,
                at,
            );
        }
    };

    loop {
        tokio::select! {
            cancel = cancel_rx.recv() => {
                let cancel_id = cancel.ok().unwrap_or(0);
                if cancel_id != 0 && !cancel_matches(cancel_id, args.utterance_id) {
                    continue;
                }
                session.finish();
                drop(stream);
                return SentenceOutcome::Cancelled(cancel_id);
            }
            chunk = stream.rx.recv() => {
                match chunk {
                    Some(samples) => {
                        if args.cancel.load(Ordering::Relaxed) {
                            session.finish();
                            drop(stream);
                            // No broadcast id was consumed here; cancel only the
                            // sentence's own turn and preserve newer ones.
                            return SentenceOutcome::Cancelled(args.utterance_id);
                        }
                        emit_first_chunk(&mut first_chunk_emitted);
                        // The ring can be full while the device drains: this
                        // must not park a runtime worker (same reason as the
                        // synthesis above).
                        crate::tts::blocking(|| session.push(&samples));
                        if let Some(at) = session.first_sample_at() {
                            emit_first_audio(at);
                        } else if !session.has_device() {
                            // The null/headless sink consumes the chunk
                            // synchronously; treat that as its callback marker.
                            emit_first_audio(Instant::now());
                        }
                    }
                    None => break,
                }
            }
        }
    }

    if let Some(at) = session.first_sample_at() {
        emit_first_audio(at);
    }
    let first_sample_at = session.first_sample_at();
    session.finish();
    let drained = crate::tts::blocking(|| session.wait_outcome());
    if !drained || args.cancel.load(Ordering::Relaxed) {
        // The stream may have been cancelled while `wait_outcome` was already
        // blocked inside the playback layer. Never report this sentence as
        // fully spoken: the history writer must omit it.
        return SentenceOutcome::Cancelled(args.utterance_id);
    }
    SentenceOutcome::Completed { first_sample_at }
}

/// Bundle of args for [`exec_sentence`] (avoids a long parameter list).
struct TtsEngineStreamArgs<'a> {
    sentence: &'a str,
    /// Kept for call-site symmetry with remote clients; the stream itself now
    /// carries the authoritative sample rate after hot voice changes.
    #[allow(dead_code)]
    sample_rate: u32,
    cancel: &'a Arc<AtomicBool>,
    has_audio_device: bool,
    utterance_id: u64,
    first_sentence: bool,
}

/// Whether a barge-in belongs to the sentence currently being synthesized.
fn cancel_matches(cancel_id: u64, utterance_id: u64) -> bool {
    cancel_id == 0 || cancel_id == utterance_id
}

/// Drain queued barge-ins, returning the cancelled id when one belongs to
/// `utterance_id` (or `0` for a manual wildcard).
fn drain_sentence_cancels(
    cancel_rx: &mut broadcast::Receiver<u64>,
    utterance_id: u64,
) -> Option<u64> {
    loop {
        match cancel_rx.try_recv() {
            Ok(id) => {
                if cancel_matches(id, utterance_id) {
                    return Some(id);
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => return Some(0),
            Err(broadcast::error::TryRecvError::Empty)
            | Err(broadcast::error::TryRecvError::Closed) => return None,
        }
    }
}

/// Whether this barge-in still applies to the FSM.
///
/// A stale onset (a different Thinking/Speaking turn is active) is ignored.
/// Idle/Listening/Paused do not prove staleness: the controller sets Listening
/// immediately after broadcasting, so an old turn's queued audio must still be
/// cleaned up. `try_set_idle_for` separately prevents a newer turn from being
/// idled.
/// True for a manual wildcard observed while the pipeline is Idle. `Paused`
/// is deliberately not a no-op: consolidation can own the FSM while a
/// notification is still playing, and an onset must interrupt that audio.
fn manual_cancel_is_noop(
    cancel_id: Option<u64>,
    pipeline_state_tx: &Arc<watch::Sender<PipelineState>>,
) -> bool {
    matches!(cancel_id, Some(0)) && matches!(*pipeline_state_tx.borrow(), PipelineState::Idle)
}

fn should_apply_cancel(
    cancel_id: Option<u64>,
    pipeline_state_tx: &Arc<watch::Sender<PipelineState>>,
) -> bool {
    let Some(id) = cancel_id else {
        return true;
    };
    if id == 0 {
        return true;
    }
    // Broadcast when an onset found no active turn. It must never be applied
    // to a turn that starts afterwards, even if this actor observes it while
    // the FSM is only `Listening`.
    if id == u64::MAX {
        return false;
    }
    match *pipeline_state_tx.borrow() {
        PipelineState::Thinking { utterance_id } | PipelineState::Speaking { utterance_id } => {
            utterance_id == id
        }
        _ => true,
    }
}

/// Turn id carried by a TTS frame, when it has one.
fn frame_turn_id(frame: &PipelineFrame) -> Option<u64> {
    match frame {
        PipelineFrame::SentenceReady { utterance_id, .. }
        | PipelineFrame::LLMResponseDone { utterance_id, .. } => Some(*utterance_id),
        _ => None,
    }
}

/// Drop only the frames belonging to `cancel_id`, preserving newer turns.
fn drop_frames_for_turn(
    sentences_rx: &mut mpsc::Receiver<PipelineFrame>,
    deferred_frames: &mut VecDeque<PipelineFrame>,
    cancel_id: u64,
) {
    deferred_frames.retain(|frame| frame_turn_id(frame) != Some(cancel_id));
    while let Ok(frame) = sentences_rx.try_recv() {
        if frame_turn_id(&frame) != Some(cancel_id) {
            deferred_frames.push_back(frame);
        }
    }
}

/// Handle a barge-in: cancel playback, drain the cancelled turn's queue, and
/// preserve frames belonging to newer turns for later playback.
#[allow(clippy::too_many_arguments)]
async fn handle_barge_in(
    play_cancel: &Arc<AtomicBool>,
    pipeline_state_tx: &Arc<watch::Sender<PipelineState>>,
    sentences_rx: &mut mpsc::Receiver<PipelineFrame>,
    deferred_frames: &mut VecDeque<PipelineFrame>,
    deferred_cancels: &mut VecDeque<u64>,
    cancel_rx: &mut broadcast::Receiver<u64>,
    first_sentence: &mut bool,
    tui_tx: &Option<TuiEventTx>,
    announcement_window: &Arc<Mutex<crate::pipeline::announcement_window::AnnouncementWindow>>,
    cancel_id: Option<u64>,
    active_turn: &mut Option<u64>,
    feedback_tx: Option<&mpsc::UnboundedSender<PlaybackFeedback>>,
) {
    // The speech-event path may already have requested cancellation directly
    // (`AudioEvents` sets the flag so a producer blocked inside
    // `StreamSession::push` stops without waiting for this actor). This task
    // remains the only writer that clears it: it owns the queue/playback
    // cleanup below, and the flag is reset only once that cleanup finished.
    play_cancel.store(true, Ordering::SeqCst);
    announcement_window.lock().unwrap().finish_playback();

    let cancel_turn = match cancel_id {
        Some(0) | None => None, // wildcard: drop every queued response
        Some(id) => Some(id),
    };
    match cancel_turn {
        None => deferred_frames.clear(),
        Some(id) => deferred_frames.retain(|frame| frame_turn_id(frame) != Some(id)),
    }
    let mut kept = VecDeque::new();
    while let Ok(frame) = sentences_rx.try_recv() {
        let keep = match cancel_turn {
            None => false,
            Some(id) => frame_turn_id(&frame) != Some(id),
        };
        if keep {
            kept.push_back(frame);
        }
    }
    // Newer-turn frames drained from the channel go after the frames already
    // deferred from earlier cancellations.
    deferred_frames.extend(kept);
    // Preserve cancellations observed during this cleanup: a newer turn's
    // cancellation (or a manual wildcard) must still be applied later.
    let handled = match cancel_id {
        Some(0) | None => None,
        Some(id) => Some(id),
    };
    loop {
        match cancel_rx.try_recv() {
            Ok(0) => {
                if handled.is_some() {
                    deferred_cancels.push_back(0);
                }
            }
            Ok(id) => {
                if handled != Some(id) {
                    deferred_cancels.push_back(id);
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => deferred_cancels.push_back(0),
            Err(broadcast::error::TryRecvError::Empty)
            | Err(broadcast::error::TryRecvError::Closed) => break,
        }
        while deferred_cancels.len() > 32 {
            deferred_cancels.pop_front();
        }
    }

    *first_sentence = true;
    play_cancel.store(false, Ordering::SeqCst);

    // Resolve the interrupted turn before `try_set_idle_for` discards the active
    // state. The LLM actor waits for this settlement before writing history, so
    // no audio from this turn can be committed after a newer prompt starts.
    let settled_turn = match cancel_id {
        Some(id) if id != 0 && id != u64::MAX => Some(id),
        Some(0) => active_turn.or_else(|| pipeline_state_tx.borrow().utterance_id()),
        _ => None,
    };
    try_set_idle_for(pipeline_state_tx, tui_tx, announcement_window, cancel_id);
    if let Some(utterance_id) = settled_turn {
        if let Some(feedback_tx) = feedback_tx {
            let _ = feedback_tx.send(PlaybackFeedback::TurnSettled { utterance_id });
        }
        if *active_turn == Some(utterance_id) {
            *active_turn = None;
        }
    }
}

/// Return to Idle only when this barge-in still refers to the active turn.
///
/// A new onset broadcasts the transcript id that must be cancelled, or
/// `u64::MAX` when no LLM turn was active. Scheduling can make this actor
/// observe that broadcast after the interrupting utterance's final has already
/// started a new turn; comparing ids prevents the old cancellation from idling
/// the new turn. `None`/`0` is a manual wildcard barge-in (Control/shutdown)
/// and always applies.
fn try_set_idle_for(
    pipeline_state_tx: &Arc<watch::Sender<PipelineState>>,
    tui_tx: &Option<TuiEventTx>,
    announcement_window: &Arc<Mutex<crate::pipeline::announcement_window::AnnouncementWindow>>,
    cancel_id: Option<u64>,
) {
    let state = pipeline_state_tx.borrow().clone();
    if let Some(id) = cancel_id
        && id != 0
        && state.utterance_id() != Some(id)
    {
        return;
    }
    try_set_idle(pipeline_state_tx, tui_tx, announcement_window);
}

fn try_set_idle(
    pipeline_state_tx: &Arc<watch::Sender<PipelineState>>,
    tui_tx: &Option<TuiEventTx>,
    announcement_window: &Arc<Mutex<crate::pipeline::announcement_window::AnnouncementWindow>>,
) {
    if matches!(
        *pipeline_state_tx.borrow(),
        PipelineState::Thinking { .. } | PipelineState::Speaking { .. }
    ) {
        announcement_window.lock().unwrap().end_turn();
        let _ = pipeline_state_tx.send(PipelineState::Idle);
        if let Some(tx) = tui_tx {
            tx.send(TuiEvent::StateChange(
                seneschal_common::tui_events::PipelineState::Idle,
            ))
            .ok();
        }
    }
}

#[cfg(test)]
mod state_tests {
    use super::*;
    use crate::pipeline::announcement_window::AnnouncementWindow;
    use crate::pipeline::fsm::PauseReason;
    use crate::tts::mock_tts::MockTts;
    use std::time::Duration;

    type Harness = (
        mpsc::Sender<PipelineFrame>,
        watch::Receiver<PipelineState>,
        tokio::task::JoinHandle<()>,
        Arc<Mutex<AnnouncementWindow>>,
    );

    fn dummy_feedback() -> mpsc::UnboundedSender<PlaybackFeedback> {
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        tx
    }

    /// Spawn a `tts_task` on a null audio output but with the `has_audio_device`
    /// gate enabled, so the FSM actually exercises `Speaking` (the real device
    /// check is irrelevant for state-machine coverage).
    ///
    /// The `AnnouncementWindow` the task owns is returned so tests can assert
    /// the audio-queued accounting (which gates result announcements).
    fn spawn(initial: PipelineState) -> Harness {
        let events = Arc::new(PipelineEvents::new());
        let (state_tx, state_rx) = watch::channel(initial);
        let (tx, rx) = mpsc::channel::<PipelineFrame>(16);
        let (mock, _captured) = MockTts::new();
        let announcement_window = Arc::new(Mutex::new(AnnouncementWindow::new()));
        let handle = tokio::spawn(tts_task(
            events,
            Arc::new(state_tx),
            Arc::new(Mutex::new(None)),
            rx,
            Arc::new(tokio::sync::RwLock::new(TtsEngine::Mock(mock))),
            Arc::new(AudioOutput::null()),
            22050,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            true,
            None,
            Arc::clone(&announcement_window),
            Arc::new(tokio::sync::Mutex::new(None)),
            dummy_feedback(),
        ));
        (tx, state_rx, handle, announcement_window)
    }

    async fn send(tx: &mpsc::Sender<PipelineFrame>, frame: PipelineFrame) {
        tx.send(frame).await.expect("tts channel closed");
    }

    async fn wait_for_wire(rx: &mut watch::Receiver<PipelineState>, target: &str) {
        let reached = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if rx.borrow().control_wire_state() == target {
                    return;
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        })
        .await;
        assert!(
            reached.is_ok(),
            "FSM did not reach `{target}` within timeout (now `{}`)",
            rx.borrow().control_wire_state()
        );
    }

    /// Regression for the observed bug: the end-of-turn frame is only consumed
    /// after the last sentence has already finished playing (FIFO), so the FSM
    /// used to stay stuck in `Speaking` forever. It must return to `Idle`.
    #[tokio::test]
    async fn returns_to_idle_when_end_of_turn_arrives_after_playback() {
        let (tx, mut rx, handle, _aw) = spawn(PipelineState::Thinking { utterance_id: 1 });

        send(
            &tx,
            PipelineFrame::SentenceReady {
                utterance_id: 1,
                sentence: "Hola.".into(),
            },
        )
        .await;
        wait_for_wire(&mut rx, "speaking").await;

        send(
            &tx,
            PipelineFrame::LLMResponseDone {
                utterance_id: 1,
                full_text: "Hola.".into(),
                end_of_turn: true,
            },
        )
        .await;
        wait_for_wire(&mut rx, "idle").await;

        handle.abort();
    }

    /// A mid-turn flush (foreground tool narration) must NOT idle: the follow-up
    /// answer continues the same spoken turn.
    #[tokio::test]
    async fn stays_speaking_on_mid_turn_flush_then_idles_on_end_of_turn() {
        let (tx, mut rx, handle, _aw) = spawn(PipelineState::Thinking { utterance_id: 1 });

        send(
            &tx,
            PipelineFrame::SentenceReady {
                utterance_id: 1,
                sentence: "Te lo busco.".into(),
            },
        )
        .await;
        wait_for_wire(&mut rx, "speaking").await;

        send(
            &tx,
            PipelineFrame::LLMResponseDone {
                utterance_id: 1,
                full_text: String::new(),
                end_of_turn: false,
            },
        )
        .await;
        // Let the task process the flush; state must remain `Speaking`.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(rx.borrow().control_wire_state(), "speaking");

        send(
            &tx,
            PipelineFrame::SentenceReady {
                utterance_id: 1,
                sentence: "Aquí está.".into(),
            },
        )
        .await;
        send(
            &tx,
            PipelineFrame::LLMResponseDone {
                utterance_id: 1,
                full_text: "Aquí está.".into(),
                end_of_turn: true,
            },
        )
        .await;
        wait_for_wire(&mut rx, "idle").await;

        handle.abort();
    }

    /// Empty response (no sentence ever queued): the end-of-turn frame is the
    /// only signal, and it must still return the FSM to `Idle`.
    #[tokio::test]
    async fn returns_to_idle_on_empty_response() {
        let (tx, mut rx, handle, _aw) = spawn(PipelineState::Thinking { utterance_id: 1 });

        send(
            &tx,
            PipelineFrame::LLMResponseDone {
                utterance_id: 1,
                full_text: String::new(),
                end_of_turn: true,
            },
        )
        .await;
        wait_for_wire(&mut rx, "idle").await;

        handle.abort();
    }

    /// Regression for the deep-worker "result never announced" bug: every
    /// `queue_audio` must be balanced by a `start_playback`, otherwise
    /// `audio_queued_count` grows forever and `pop_announcement` returns `None`
    /// for the rest of the session.
    #[tokio::test]
    async fn playback_start_balances_queue_audio_and_unblocks_announcements() {
        let (tx, mut rx, handle, aw) = spawn(PipelineState::Thinking { utterance_id: 1 });

        // A background result (deep worker) is queued while the turn speaks.
        aw.lock()
            .unwrap()
            .queue_announcement("tarea".into(), "resultado".into());

        send(
            &tx,
            PipelineFrame::SentenceReady {
                utterance_id: 1,
                sentence: "Procesando en segundo plano.".into(),
            },
        )
        .await;
        wait_for_wire(&mut rx, "speaking").await;

        send(
            &tx,
            PipelineFrame::LLMResponseDone {
                utterance_id: 1,
                full_text: "Procesando en segundo plano.".into(),
                end_of_turn: true,
            },
        )
        .await;
        wait_for_wire(&mut rx, "idle").await;

        // After playback the window must be open and the result deliverable.
        let announced = aw.lock().unwrap().pop_announcement();
        assert!(
            announced.is_some(),
            "announcement blocked after playback — start_playback accounting broken"
        );

        handle.abort();
    }

    /// Consolidation can set `Paused` while a notification is mid-synthesis.
    /// A wildcard onset must interrupt that work but must not leave Paused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wildcard_cleanup_while_paused_keeps_the_fsm_paused() {
        let events = Arc::new(PipelineEvents::new());
        let (state_tx, state_rx) = watch::channel(PipelineState::Speaking { utterance_id: 1 });
        let state_tx = Arc::new(state_tx);
        let (tx, rx) = mpsc::channel::<PipelineFrame>(16);
        let (mock, captured, gate) = MockTts::gated();
        let announcement_window = Arc::new(Mutex::new(AnnouncementWindow::new()));
        let handle = tokio::spawn(tts_task(
            Arc::clone(&events),
            Arc::clone(&state_tx),
            Arc::new(Mutex::new(None)),
            rx,
            Arc::new(tokio::sync::RwLock::new(TtsEngine::Mock(mock))),
            Arc::new(AudioOutput::null()),
            22050,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            true,
            None,
            Arc::clone(&announcement_window),
            Arc::new(tokio::sync::Mutex::new(None)),
            dummy_feedback(),
        ));

        tx.send(PipelineFrame::SentenceReady {
            utterance_id: 1,
            sentence: "Primera.".into(),
        })
        .await
        .unwrap();
        tx.send(PipelineFrame::SentenceReady {
            utterance_id: 2,
            sentence: "Segunda.".into(),
        })
        .await
        .unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while captured.lock().unwrap().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "synthesis never started"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Consolidation takes ownership of the FSM while synthesis is held.
        state_tx
            .send(PipelineState::Paused {
                reason: PauseReason::Consolidation,
            })
            .unwrap();
        events.barge_in_tx.send(0).ok();
        gate.store(true, Ordering::SeqCst);

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            *captured.lock().unwrap(),
            vec!["Primera.".to_string()],
            "the queued second sentence must be dropped"
        );
        assert!(matches!(
            *state_rx.borrow(),
            PipelineState::Paused {
                reason: PauseReason::Consolidation
            }
        ));

        handle.abort();
    }

    #[test]
    fn should_apply_cancel_keeps_cleanup_while_listening() {
        let (tx, _rx) = watch::channel(PipelineState::Listening { utterance_id: 9 });
        let listening = Arc::new(tx);
        assert!(
            should_apply_cancel(Some(1), &listening),
            "a listening state does not prove the broadcast is stale"
        );
        assert!(
            !should_apply_cancel(Some(u64::MAX), &listening),
            "a no-active-turn onset must never cancel a turn that starts later"
        );

        let (tx, _rx) = watch::channel(PipelineState::Thinking { utterance_id: 2 });
        let tx = Arc::new(tx);
        assert!(should_apply_cancel(Some(2), &tx));
        assert!(!should_apply_cancel(Some(1), &tx));
        assert!(!should_apply_cancel(Some(u64::MAX), &tx));
    }

    #[tokio::test]
    async fn wildcard_barge_in_settles_tracked_turn_even_after_fsm_idles() {
        let events = Arc::new(PipelineEvents::new());
        let mut cancel_rx = events.barge_in_tx.subscribe();
        let (frame_tx, mut frame_rx) = mpsc::channel::<PipelineFrame>(16);
        drop(frame_tx);
        let (state_tx, _state_rx) = watch::channel(PipelineState::Idle);
        let aw = Arc::new(Mutex::new(AnnouncementWindow::new()));
        let play_cancel = Arc::new(AtomicBool::new(false));
        let mut first_sentence = true;
        let mut deferred = VecDeque::new();
        let mut deferred_cancels = VecDeque::new();
        let mut active_turn = Some(42);
        let (feedback_tx, mut feedback_rx) = mpsc::unbounded_channel();

        handle_barge_in(
            &play_cancel,
            &Arc::new(state_tx),
            &mut frame_rx,
            &mut deferred,
            &mut deferred_cancels,
            &mut cancel_rx,
            &mut first_sentence,
            &None,
            &aw,
            Some(0),
            &mut active_turn,
            Some(&feedback_tx),
        )
        .await;

        assert_eq!(
            feedback_rx.try_recv().unwrap(),
            PlaybackFeedback::TurnSettled { utterance_id: 42 }
        );
        assert_eq!(active_turn, None, "settled turn must be cleared");
    }

    #[tokio::test]
    async fn barge_in_preserves_frames_from_newer_turns() {
        let events = Arc::new(PipelineEvents::new());
        let mut cancel_rx = events.barge_in_tx.subscribe();
        let (frame_tx, mut frame_rx) = mpsc::channel::<PipelineFrame>(16);
        frame_tx
            .send(PipelineFrame::SentenceReady {
                utterance_id: 1,
                sentence: "vieja.".into(),
            })
            .await
            .unwrap();
        frame_tx
            .send(PipelineFrame::SentenceReady {
                utterance_id: 2,
                sentence: "nueva.".into(),
            })
            .await
            .unwrap();
        let (state_tx, _state_rx) = watch::channel(PipelineState::Idle);
        let aw = Arc::new(Mutex::new(AnnouncementWindow::new()));
        let play_cancel = Arc::new(AtomicBool::new(false));
        let mut first_sentence = false;
        let mut deferred = VecDeque::new();
        let mut deferred_cancels = VecDeque::new();

        handle_barge_in(
            &play_cancel,
            &Arc::new(state_tx),
            &mut frame_rx,
            &mut deferred,
            &mut deferred_cancels,
            &mut cancel_rx,
            &mut first_sentence,
            &None,
            &aw,
            Some(1),
            &mut None,
            None,
        )
        .await;

        assert_eq!(deferred.len(), 1, "the newer-turn sentence must survive");
        assert!(matches!(
            deferred.front(),
            Some(PipelineFrame::SentenceReady {
                utterance_id: 2,
                ..
            })
        ));
        assert!(
            frame_rx.try_recv().is_err(),
            "the cancelled turn's sentence must be dropped"
        );
    }

    #[tokio::test]
    async fn cleanup_preserves_later_cancellations() {
        let events = Arc::new(PipelineEvents::new());
        let mut cancel_rx = events.barge_in_tx.subscribe();
        // Both cancellations are already queued when cleanup for turn 1 starts.
        events.barge_in_tx.send(1).ok();
        events.barge_in_tx.send(2).ok();
        let (frame_tx, mut frame_rx) = mpsc::channel::<PipelineFrame>(1);
        drop(frame_tx);
        let (state_tx, _state_rx) = watch::channel(PipelineState::Idle);
        let aw = Arc::new(Mutex::new(AnnouncementWindow::new()));
        let play_cancel = Arc::new(AtomicBool::new(false));
        let mut first_sentence = false;
        let mut deferred = VecDeque::new();
        let mut deferred_cancels = VecDeque::new();

        handle_barge_in(
            &play_cancel,
            &Arc::new(state_tx),
            &mut frame_rx,
            &mut deferred,
            &mut deferred_cancels,
            &mut cancel_rx,
            &mut first_sentence,
            &None,
            &aw,
            Some(1),
            &mut None,
            None,
        )
        .await;

        assert_eq!(
            deferred_cancels,
            VecDeque::from(vec![2]),
            "turn 2's cancellation must survive turn 1's cleanup"
        );
    }

    /// A stale onset broadcast (its id belongs to the previous turn) must not
    /// idle the turn that started afterwards. Manual `0`/`None` still apply.
    #[test]
    fn stale_cancel_does_not_idle_a_newer_turn() {
        let aw = Arc::new(Mutex::new(AnnouncementWindow::new()));
        let (tx, rx) = watch::channel(PipelineState::Thinking { utterance_id: 2 });
        let tx = Arc::new(tx);

        try_set_idle_for(&tx, &None, &aw, Some(1));
        assert_eq!(
            rx.borrow().utterance_id(),
            Some(2),
            "cancel id 1 must not idle turn 2"
        );

        try_set_idle_for(&tx, &None, &aw, Some(2));
        assert_eq!(rx.borrow().control_wire_state(), "idle");

        let (tx, rx) = watch::channel(PipelineState::Thinking { utterance_id: 3 });
        let tx = Arc::new(tx);
        try_set_idle_for(&tx, &None, &aw, None);
        assert_eq!(rx.borrow().control_wire_state(), "idle");
    }

    /// `try_set_idle` must only reset active states — never `Idle` (no-op),
    /// `Listening` (still accumulating speech) or `Paused` (consolidation owns
    /// its own resume).
    #[test]
    fn try_set_idle_only_resets_active_states() {
        let aw = Arc::new(Mutex::new(AnnouncementWindow::new()));
        let cases = [
            (PipelineState::Idle, false),
            (PipelineState::Listening { utterance_id: 1 }, false),
            (PipelineState::Thinking { utterance_id: 1 }, true),
            (PipelineState::Speaking { utterance_id: 1 }, true),
            (
                PipelineState::Paused {
                    reason: PauseReason::Consolidation,
                },
                false,
            ),
        ];

        for (state, should_idle) in cases {
            let (tx, rx) = watch::channel(state.clone());
            try_set_idle(&Arc::new(tx), &None, &aw);
            let before = state.control_wire_state();
            let after = rx.borrow().control_wire_state();
            if should_idle {
                assert_eq!(after, "idle", "state {state:?} should reset to Idle");
            } else {
                assert_eq!(
                    after, before,
                    "state {state:?} must stay unchanged after try_set_idle"
                );
            }
        }
    }

    /// Regression: barge-in must cancel immediately, even mid-synthesis and
    /// with sentences still queued. Before the fix the loop drained the queue
    /// via `try_recv` without ever polling `cancel_rx`, so a whole response
    /// played before the barge-in was honored. Held synthesis forces the
    /// cancel to land while the task is inside `exec_sentence`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn barge_in_cancels_during_synthesis_and_drops_queue() {
        let events = Arc::new(PipelineEvents::new());
        let (state_tx, mut state_rx) = watch::channel(PipelineState::Thinking { utterance_id: 1 });
        let (tx, rx) = mpsc::channel::<PipelineFrame>(16);
        let (mock, captured, gate) = MockTts::gated();
        let announcement_window = Arc::new(Mutex::new(AnnouncementWindow::new()));
        let (feedback_tx, mut feedback_rx) = mpsc::unbounded_channel::<PlaybackFeedback>();

        let handle = tokio::spawn(tts_task(
            Arc::clone(&events),
            Arc::new(state_tx),
            Arc::new(Mutex::new(None)),
            rx,
            Arc::new(tokio::sync::RwLock::new(TtsEngine::Mock(mock))),
            Arc::new(AudioOutput::null()),
            22050,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            true,
            None,
            Arc::clone(&announcement_window),
            Arc::new(tokio::sync::Mutex::new(None)),
            feedback_tx,
        ));

        send(
            &tx,
            PipelineFrame::SentenceReady {
                utterance_id: 1,
                sentence: "Primera.".into(),
            },
        )
        .await;
        send(
            &tx,
            PipelineFrame::SentenceReady {
                utterance_id: 1,
                sentence: "Segunda.".into(),
            },
        )
        .await;

        // Wait until the first sentence entered (held) synthesis.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while captured.lock().unwrap().is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "synthesis never started"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Barge-in while synthesis is held, then release it.
        events.barge_in_tx.send(0).ok();
        gate.store(true, Ordering::SeqCst);

        wait_for_wire(&mut state_rx, "idle").await;
        // Give the (dropped) second sentence a chance to (wrongly) surface.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            *captured.lock().unwrap(),
            vec!["Primera.".to_string()],
            "the queued second sentence must be dropped on barge-in"
        );

        let feedback = tokio::time::timeout(Duration::from_secs(2), async {
            let mut events = Vec::new();
            loop {
                match feedback_rx.recv().await {
                    Some(event @ PlaybackFeedback::TurnSettled { .. }) => {
                        events.push(event);
                        break;
                    }
                    Some(event) => events.push(event),
                    None => break,
                }
            }
            events
        })
        .await
        .expect("cancelled turn must settle playback feedback");
        assert!(
            feedback
                .iter()
                .all(|event| !matches!(event, PlaybackFeedback::SentencePlayed { .. })),
            "an interrupted synthesis must never confirm the sentence: {feedback:?}"
        );
        assert_eq!(
            feedback,
            vec![PlaybackFeedback::TurnSettled { utterance_id: 1 }]
        );

        handle.abort();
    }

    #[tokio::test]
    async fn pre_synthesized_first_clause_skips_tts_engine() {
        let events = Arc::new(PipelineEvents::new());
        events.pre_synth.put("Hola.", vec![0.1, 0.1, 0.1], 22050);
        let (state_tx, mut state_rx) = watch::channel(PipelineState::Thinking { utterance_id: 1 });
        let (tx, rx) = mpsc::channel::<PipelineFrame>(16);
        let (mock, captured) = MockTts::new();
        let (feedback_tx, mut feedback_rx) = mpsc::unbounded_channel();
        let handle = tokio::spawn(tts_task(
            Arc::clone(&events),
            Arc::new(state_tx),
            Arc::new(Mutex::new(None)),
            rx,
            Arc::new(tokio::sync::RwLock::new(TtsEngine::Mock(mock))),
            Arc::new(AudioOutput::null()),
            22050,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
            true,
            None,
            Arc::new(Mutex::new(AnnouncementWindow::new())),
            Arc::new(tokio::sync::Mutex::new(None)),
            feedback_tx,
        ));

        send(
            &tx,
            PipelineFrame::SentenceReady {
                utterance_id: 1,
                sentence: "Hola.".into(),
            },
        )
        .await;
        send(
            &tx,
            PipelineFrame::LLMResponseDone {
                utterance_id: 1,
                full_text: "Hola.".into(),
                end_of_turn: true,
            },
        )
        .await;

        let mut played = false;
        let mut settled = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !(played && settled) {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(!remaining.is_zero(), "tts task did not settle in time");
            match tokio::time::timeout(remaining, feedback_rx.recv()).await {
                Ok(Some(PlaybackFeedback::SentencePlayed {
                    utterance_id: 1,
                    sentence,
                })) => {
                    assert_eq!(sentence, "Hola.");
                    played = true;
                }
                Ok(Some(PlaybackFeedback::TurnSettled { utterance_id: 1 })) => settled = true,
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => break,
            }
        }
        assert!(
            played && settled,
            "expected sentence + turn settle feedback"
        );
        assert!(
            captured.lock().unwrap().is_empty(),
            "cached clause must not call TTS synthesis again"
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !matches!(*state_rx.borrow(), PipelineState::Idle) {
            assert!(tokio::time::Instant::now() < deadline, "FSM did not idle");
            state_rx.changed().await.unwrap();
        }
        handle.abort();
    }
}
