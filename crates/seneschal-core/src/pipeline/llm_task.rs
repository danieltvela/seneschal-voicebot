use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{broadcast, mpsc, watch};
use tracing::{debug, error, info, warn};

use super::frames::{DispatchOrigin, PipelineFrame, PlaybackFeedback};
use super::fsm::PipelineState;
use super::state::PipelineEvents;
use crate::llm::{LlmProvider, LlmSession, RequestOptions, StreamToken};
use seneschal_common::ControlBroadcast;
use seneschal_common::ControlEvent;
use seneschal_common::db::Database;
use seneschal_common::events::ProactiveEvent;
use seneschal_common::tools::ToolRegistry;
use seneschal_common::tui_events::{InputSource, TuiEvent, TuiEventTx};

/// Monotonically increasing counter for tagging each pipeline turn with a
/// unique utterance ID. Allocated inside the actor loop: one long-lived
/// `llm_task` serves many turns, and Control consumers key transcript rows by
/// this ID.
// 0 is reserved for the manual barge-in wildcard; generated turn ids start at 1.
static PIPELINE_RUN_ID: AtomicU64 = AtomicU64::new(1);

/// Maximum number of sequential tool calls allowed per user turn.
pub const MAX_TOOL_ITERATIONS: usize = 5;

/// Only legacy voice frames may extend a cancelled pending user message.
///
/// Controller-owned and agent-owned frames carry text that is already final for
/// the turn, so appending it to a previous cancelled user turn would let a
/// genuine new turn inherit old text. They always start a distinct user
/// message/DB row.
fn appends_to_pending_user(origin: DispatchOrigin) -> bool {
    origin == DispatchOrigin::Legacy
}

/// Decide whether a background tool call must emit the ack text as an
/// `LLMToken` before flushing the sentence splitter (issue #218).
///
/// The narration accumulated in `llm_text` was already delivered to the
/// sentence splitter token-by-token during streaming. Re-sending it as a
/// single `LLMToken` would enqueue it a second time (double TTS). So the ack
/// token is only emitted when there was NO prior narration — in that case the
/// default fallback text was never spoken and must be sent. A narration
/// already streamed must NOT be re-emitted; the subsequent `LLMResponseDone`
/// flushes any unpunctuated remainder exactly once.
pub fn should_emit_ack_token(llm_text: &str) -> bool {
    llm_text.trim().is_empty()
}

/// Abbreviate the arguments of a background tool call for persistence in the
/// LLM session history (issue #221).
///
/// The subagent receives the full task as before (this only affects what gets
/// stored in the conversation history). Storing the full rewritten task meant
/// every subsequent prompt carried the text of every previous delegation,
/// which the model read as evidence of what happened — producing self-blame
/// ("la búsqueda falló, señor") and defensive re-delegations.
///
/// `run_hermes`-style args are a JSON object `{"task": "..."}`; we keep the
/// schema but truncate the task to the first ~120 chars. Non-JSON or
/// unrecognized args are truncated verbatim as a fallback.
pub fn abbreviate_tool_args(args: &str, max_task_chars: usize) -> String {
    let v: serde_json::Value = serde_json::from_str(args).unwrap_or(serde_json::Value::Null);
    match v.get("task").and_then(|t| t.as_str()) {
        Some(task) => {
            let short = truncate_chars(task, max_task_chars);
            serde_json::to_string(&serde_json::json!({ "task": short }))
                .unwrap_or_else(|_| truncate_chars(args, max_task_chars * 2))
        }
        None => truncate_chars(args, max_task_chars * 2),
    }
}

/// Whether a barge-in belongs to the turn currently being generated.
///
/// `0` is a manual/wildcard barge-in (Control, shutdown). An acoustic onset
/// broadcast carries the FSM turn id, or `u64::MAX` when no turn was active.
/// A stale onset that the LLM actor observes only after this turn started must
/// not cancel it.
fn cancels_turn(cancel_id: u64, turn_id: u64) -> bool {
    cancel_id == 0 || cancel_id == turn_id
}

/// Close the UI row for one assistant turn (TUI + Control).
///
/// Every path that produced tokens must finalize exactly once: a normal end, a
/// background-tool handoff, a silent tool, an HTTP error or a barge-in. Without
/// this, the TUI keeps the partial text in its streaming buffer and the desktop
/// keeps the `streaming` cursor until a later turn happens to close it — mixing
/// narration from one turn with the answer of the next.
fn close_turn_ui(
    closed: &mut bool,
    tui_tx: Option<&TuiEventTx>,
    control_broadcast: Option<&ControlBroadcast>,
    utterance_id: u64,
    full_text: &str,
) {
    if *closed {
        return;
    }
    *closed = true;
    if let Some(tx) = tui_tx {
        tx.send(TuiEvent::AssistantDone).ok();
    }
    if let Some(ctrl) = control_broadcast {
        ctrl.send(ControlEvent::LlmDone {
            utterance_id,
            full_text: full_text.to_string(),
        });
    }
}

/// Retain targeted cancellations observed while the actor is idle. A manual
/// wildcard `0` and the no-active-turn sentinel are no-ops here: the user
/// cannot cancel a turn that has not started. The controller re-broadcasts a
/// targeted id for a turn that was already dispatched.
fn collect_future_cancels(cancel_rx: &mut broadcast::Receiver<u64>, pending: &mut VecDeque<u64>) {
    loop {
        match cancel_rx.try_recv() {
            Ok(id) if id != 0 && id != u64::MAX => pending.push_back(id),
            Ok(_) => {}
            Err(broadcast::error::TryRecvError::Lagged(_)) => {}
            Err(broadcast::error::TryRecvError::Empty)
            | Err(broadcast::error::TryRecvError::Closed) => return,
        }
        while pending.len() > 64 {
            pending.pop_front();
        }
    }
}

/// Drain cancellations while a turn is active. Returns true when this turn must
/// be cancelled; other targeted ids are retained for their own turn.
fn drain_active_cancels(
    cancel_rx: &mut broadcast::Receiver<u64>,
    pending: &mut VecDeque<u64>,
    turn_id: u64,
) -> bool {
    loop {
        match cancel_rx.try_recv() {
            Ok(0) => return true,
            Ok(id) if id == turn_id => return true,
            Ok(id) if id != u64::MAX => pending.push_back(id),
            Ok(_) => {}
            Err(broadcast::error::TryRecvError::Lagged(_)) => return true,
            Err(broadcast::error::TryRecvError::Empty)
            | Err(broadcast::error::TryRecvError::Closed) => return false,
        }
        while pending.len() > 64 {
            pending.pop_front();
        }
    }
}

/// Remove every cancellation that belongs to `turn_id` (or is a wildcard).
/// Cancellations for other turns stay queued for their own turn.
fn take_matching_cancel(pending: &mut VecDeque<u64>, turn_id: u64) -> bool {
    let mut found = false;
    let mut kept = VecDeque::with_capacity(pending.len());
    while let Some(id) = pending.pop_front() {
        if cancels_turn(id, turn_id) {
            found = true;
        } else {
            kept.push_back(id);
        }
    }
    *pending = kept;
    found
}

/// Truncate a string to at most `n` chars, appending "…" when cut.
pub fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(n).collect();
        out.push('…');
        out
    }
}

/// Background tools that represent a *delegation*: their immediate placeholder
/// is an acknowledgement, not the delegated task's terminal result. The
/// durable ledger records the real outcome later (issue #8).
pub fn is_delegated_background_tool(name: &str) -> bool {
    if name == "run_deep_task" {
        return true;
    }
    // Generic shell background execution is not a delegation: its immediate
    // result is terminal and must stay tracked.
    name.starts_with("run_") && name != "run_shell"
}

/// Stable Control wire origin for a finalized user utterance (issue #41).
fn transcript_source(is_text_input: bool) -> Option<String> {
    Some(if is_text_input { "text" } else { "voice" }.to_string())
}

/// Wait for the TTS actor to settle `turn_id`, collecting only sentences whose
/// playback completed before the turn ended (normally or through barge-in).
/// Cancellations observed here belong to other queued turns and are preserved.
async fn collect_spoken_until_settled(
    playback_rx: &mut mpsc::UnboundedReceiver<PlaybackFeedback>,
    cancel_rx: &mut broadcast::Receiver<u64>,
    pending_cancels: &mut VecDeque<u64>,
    turn_id: u64,
) -> Vec<String> {
    let mut spoken = Vec::new();
    loop {
        while let Ok(feedback) = playback_rx.try_recv() {
            match feedback {
                PlaybackFeedback::SentencePlayed {
                    utterance_id,
                    sentence,
                } if utterance_id == turn_id => spoken.push(sentence),
                PlaybackFeedback::TurnSettled { utterance_id } if utterance_id == turn_id => {
                    return spoken;
                }
                _ => {}
            }
        }

        tokio::select! {
            feedback = playback_rx.recv() => match feedback {
                Some(PlaybackFeedback::SentencePlayed { utterance_id, sentence })
                    if utterance_id == turn_id => spoken.push(sentence),
                Some(PlaybackFeedback::TurnSettled { utterance_id })
                    if utterance_id == turn_id => return spoken,
                Some(_) => {}
                None => return spoken,
            },
            cancel = cancel_rx.recv() => {
                if let Ok(id) = cancel
                    && id != 0
                    && id != turn_id
                    && id != u64::MAX
                {
                    pending_cancels.push_back(id);
                    while pending_cancels.len() > 64 {
                        pending_cancels.pop_front();
                    }
                }
            }
        }
    }
}

/// Persist a completed turn after playback has settled.
///
/// The assistant row contains only sentences confirmed by TTS. Tool-call rows
/// retain their protocol shape but intentionally carry `content: null`: their
/// narration is represented once, in the assistant row, and only if spoken.
async fn commit_turn_history(
    db: &Database,
    session_id: uuid::Uuid,
    session: &Arc<Mutex<LlmSession>>,
    spoken: Vec<String>,
    exchanges: Vec<serde_json::Value>,
    pending_user_original: Option<&str>,
) -> bool {
    let assistant = spoken.join(" ");
    let reconcile = {
        let mut s = session.lock().unwrap();
        if !exchanges.is_empty() {
            s.add_tool_exchange(exchanges.clone());
        }
        if !assistant.is_empty() {
            s.add_assistant_turn(&assistant);
        }
        pending_user_original.and_then(|original| {
            let new_content = s
                .messages
                .iter()
                .rev()
                .find(|m| m["role"].as_str() == Some("user"))
                .and_then(|m| m["content"].as_str())
                .map(str::to_string)?;
            (new_content != original).then(|| (original.to_string(), new_content))
        })
    };

    if !exchanges.is_empty()
        && let Err(e) = db.save_tool_exchanges(session_id, &exchanges).await
    {
        warn!(target: "db", "Failed to save tool exchanges: {}", e);
    }
    let mut assistant_saved = false;
    if !assistant.is_empty() {
        match db.save_message(session_id, "Assistant", &assistant).await {
            Ok(()) => assistant_saved = true,
            Err(e) => warn!(target: "db", "Failed to save assistant message: {}", e),
        }
    }
    if let Some((original, new_text)) = reconcile
        && let Err(e) = db
            .update_user_message_content(session_id, &original, &new_text)
            .await
    {
        warn!(target: "db", "Failed to reconcile user message on commit: {}", e);
    }
    assistant_saved
}

/// Settle a durable delegation delivery after the turn reaches a final state.
/// Acknowledge only after the assistant message was durably committed; release
/// the in-flight claim on cancellation/failure so a later safe window retries.
async fn settle_delivery(db: &Database, delivery_id: Option<&str>, committed: bool) {
    let Some(id) = delivery_id else {
        return;
    };
    if committed {
        match db.ack_delivery(id).await {
            Ok(true) => {
                debug!(target: "delegation", "delivery {id} acknowledged after assistant commit")
            }
            Ok(false) => info!(
                target: "delegation",
                "delivery {id} was already acknowledged; duplicate frame"
            ),
            Err(e) => warn!(target: "delegation", "failed to acknowledge delivery {id}: {e}"),
        }
    } else {
        match db.release_delivery(id).await {
            Ok(true) => info!(
                target: "delegation",
                "delivery {id} released after cancelled/failed/uncommitted turn"
            ),
            Ok(false) => debug!(
                target: "delegation",
                "delivery {id} was not in flight; nothing to release"
            ),
            Err(e) => warn!(target: "delegation", "failed to release delivery {id}: {e}"),
        }
    }
}

/// LLM task: receives transcript frames, runs the LLM+tools pipeline, fires events.
#[allow(clippy::too_many_arguments)]
pub async fn llm_task(
    events: Arc<PipelineEvents>,
    pipeline_state_tx: Arc<watch::Sender<PipelineState>>,
    mut pipeline_state_rx: watch::Receiver<PipelineState>,
    sentences_tx: mpsc::Sender<PipelineFrame>,
    llm_tx: mpsc::Sender<PipelineFrame>,
    mut transcript_rx: mpsc::Receiver<PipelineFrame>,
    mut playback_rx: mpsc::UnboundedReceiver<PlaybackFeedback>,
    t_llm_post_send: Arc<Mutex<Option<Instant>>>,
    llm_session: Arc<Mutex<LlmSession>>,
    llm_client: Arc<dyn LlmProvider>,
    db: Database,
    session_id: uuid::Uuid,
    tools: Arc<std::sync::Mutex<ToolRegistry>>,
    turn_commit_counter: Arc<AtomicU64>,
    proactive_tx: mpsc::Sender<ProactiveEvent>,
    _filler_controller: Arc<crate::audio::filler::FillerController>,
    llm_temperature: f32,
    llm_thinking: bool,
    tui_tx: Option<TuiEventTx>,
    // Optional Control/SSE bus. When Some, live transcript/tokens/tools are published
    // for companions and dashboards. Always typed in common (no feature gate).
    control_broadcast: Option<ControlBroadcast>,
) {
    let mut cancel_rx = events.barge_in_tx.subscribe();
    // Cancellations are deferred, never discarded while idle: a transcript
    // already in the channel must observe its own cancellation.
    let mut pending_cancels: VecDeque<u64> = VecDeque::new();
    // Original content of the first transcript of a pending user turn, captured
    // at user-commit for SQLite reconciliation on assistant-commit. Persists
    // across loop iterations so repeated barge-ins still resolve to the same
    // original SQLite row.
    let mut pending_user_original: Option<String> = None;

    loop {
        // Block until a transcript frame arrives, preserving any cancellations
        // that were already broadcast.
        let frame = loop {
            tokio::select! {
                frame = transcript_rx.recv() => {
                    match frame {
                        Some(f) => break f,
                        None => return, // channel closed — exit
                    }
                }
                cancel = cancel_rx.recv() => {
                    if let Ok(id) = cancel
                        && id != 0
                        && id != u64::MAX
                    {
                        pending_cancels.push_back(id);
                    }
                    collect_future_cancels(&mut cancel_rx, &mut pending_cancels);
                }
            }
        };

        // Decode the incoming frame into
        // (text, tool_continuation, is_text_input, is_system_notification,
        //  frame_turn_id, origin, delivery_id). A controller-owned transcript
        // carries a nonzero turn id that the actor reuses; text/system frames
        // let the actor mint its own id. `delivery_id` is the durable ledger
        // key carried by a recovered delegation result (issue #8).
        let (
            text,
            tool_continuation,
            is_text_input,
            is_system_notification,
            frame_turn_id,
            origin,
            delivery_id,
        ) = match frame {
            PipelineFrame::TranscriptReady {
                utterance_id,
                text,
                origin,
            } => (text, false, false, false, utterance_id, origin, None),
            PipelineFrame::TextInput { text } => {
                (text, false, true, false, 0, DispatchOrigin::Legacy, None)
            }
            PipelineFrame::SystemNotification { text, delivery_id } => (
                text,
                false,
                false,
                true,
                0,
                DispatchOrigin::Legacy,
                delivery_id,
            ),
            PipelineFrame::AgentResult {
                tool_call_id: Some(_),
                ..
            } => (
                String::new(),
                true,
                false,
                false,
                0,
                DispatchOrigin::Legacy,
                None,
            ),
            _ => continue, // unexpected frame type — wait for next
        };

        // Wait for consolidation to finish before starting a new turn.
        loop {
            if !matches!(*pipeline_state_rx.borrow(), PipelineState::Paused { .. }) {
                break;
            }
            pipeline_state_rx.changed().await.ok();
        }

        // The production controller mints and owns the turn id so a barge-in
        // that arrives before this actor sets `Thinking` can still match it.
        // Text/system frames (id 0) use the actor's own counter.
        let pipeline_id = if frame_turn_id >= super::frames::CONTROLLED_TURN_BASE {
            frame_turn_id
        } else {
            PIPELINE_RUN_ID.fetch_add(1, Ordering::SeqCst)
        };

        // A transcript and its cancellation can already be queued when the
        // actor wakes. Check before announcing Thinking so the turn never
        // reaches the LLM in that race.
        collect_future_cancels(&mut cancel_rx, &mut pending_cancels);
        let cancelled_before_start = take_matching_cancel(&mut pending_cancels, pipeline_id);
        if !cancelled_before_start {
            events.emit_latency(pipeline_id, super::LatencyStage::Commit);
            let _ = pipeline_state_tx.send(PipelineState::Thinking {
                utterance_id: pipeline_id,
            });
        }

        if tool_continuation {
            info!(target: "pipeline", "[pipe={}] Tool result delivered — continuing turn", pipeline_id);
        } else if is_system_notification {
            info!(target: "pipeline", "[pipe={}] SystemNotification: {}", pipeline_id, text);
        } else {
            info!(target: "pipeline", "[pipe={}] User: {}", pipeline_id, text);
        }

        if let Some(ref tx) = tui_tx
            && !tool_continuation
            && !is_system_notification
        {
            let source = if is_text_input {
                InputSource::Text
            } else {
                InputSource::Voice
            };
            tx.send(TuiEvent::UserMessage {
                text: text.clone(),
                source,
            })
            .ok();
            if !cancelled_before_start {
                tx.send(TuiEvent::StateChange(
                    seneschal_common::tui_events::PipelineState::Thinking,
                ))
                .ok();
            }
        }
        if !tool_continuation
            && !is_system_notification
            && let Some(ref ctrl) = control_broadcast
        {
            ctrl.send(ControlEvent::Transcript {
                utterance_id: pipeline_id,
                text: text.clone(),
                source: transcript_source(is_text_input),
            });
        }

        if is_system_notification {
            if let Some(ref tx) = tui_tx {
                tx.send(TuiEvent::SystemNotification { text: text.clone() })
                    .ok();
            }
            if let Some(ref ctrl) = control_broadcast {
                ctrl.send(ControlEvent::SystemNotification { text: text.clone() });
            }
            {
                let mut s = llm_session.lock().unwrap();
                s.add_internal_notification(&text);
            }
            turn_commit_counter.fetch_add(1, Ordering::SeqCst);
            // The delivery is acknowledged only after this turn's assistant
            // response is durably committed below (issue #8 review).
        } else if !tool_continuation {
            // Agent-owned logical turns carry text already merged by the turn
            // assembler. They must never be appended to a cancelled pending
            // user message: a genuine new turn is a distinct user message/row.
            let append_to_pending = appends_to_pending_user(origin);
            if !append_to_pending {
                pending_user_original = None;
            }
            let appended = {
                let mut s = llm_session.lock().unwrap();
                let result = if append_to_pending {
                    // Snapshot the original user content (if a previous user
                    // turn is pending) for SQLite reconciliation on
                    // assistant-commit. We do this BEFORE mutation so we get
                    // the pre-append text.
                    if s.is_user_message_pending
                        && let Some(last) = s.messages.last()
                        && last["role"].as_str() == Some("user")
                    {
                        pending_user_original = last["content"].as_str().map(str::to_string);
                    }
                    s.update_last_user_turn(&text)
                } else {
                    false
                };
                if !result {
                    s.add_user_turn(&text);
                }
                turn_commit_counter.fetch_add(1, Ordering::SeqCst);
                result
            };
            if !appended {
                // Only the FIRST transcript of a pending user turn is persisted
                // immediately; subsequent barge-in appends are reconciled in
                // SQLite on assistant-commit.
                let db_c = db.clone();
                let text_c = text.clone();
                tokio::spawn(async move {
                    if let Err(e) = db_c.save_message(session_id, "User", &text_c).await {
                        warn!(target: "db", "Failed to save User message: {}", e);
                    }
                });
            }
        } else {
            turn_commit_counter.fetch_add(1, Ordering::SeqCst);
        }

        if cancelled_before_start {
            info!(
                target: "pipeline",
                "[pipe={}] Cancelled before start — user message kept in session",
                pipeline_id
            );
            settle_delivery(&db, delivery_id.as_deref(), false).await;
            continue;
        }

        // (assistant_text / llm_post_finished flags removed; channel carries this now)

        let tool_defs = tools.lock().unwrap().tool_definitions();
        let mut final_response = String::new();
        // Sanitized tool-call exchanges committed only after playback settles.
        let mut history_exchanges: Vec<serde_json::Value> = Vec::new();
        // Every content token streamed during this turn, across tool iterations.
        // The UI shows one assistant row per turn, so its `done` frame must
        // carry the whole text, not just the last iteration.
        let mut turn_text = String::new();
        let mut ui_closed = false;
        let mut committed = false;
        let mut cancelled = false;
        let mut turn_failed = false;
        let mut first_token_logged = false;

        // Phase 2 private speculation: a completed shadow answer with an exact
        // lexical match to the authoritative final can be promoted without a
        // second LLM request. It was produced without executing tools and has
        // no side effects until this point. Text/system/tool-continuation
        // frames never consume or invalidate a pending voice speculation.
        let speculative_answer = if !is_system_notification && !tool_continuation && !is_text_input
        {
            events.speculation.take_ready_for_final(&text)
        } else {
            None
        };
        if speculative_answer.is_none()
            && !is_system_notification
            && !tool_continuation
            && !is_text_input
        {
            // A real final that does not promote speculation invalidates any
            // orphaned pre-synthesized clause from an older snapshot.
            events.pre_synth.discard_all();
        }
        if let Some(answer) = speculative_answer {
            let answer = answer.trim_start_matches('\n').to_string();
            if drain_active_cancels(&mut cancel_rx, &mut pending_cancels, pipeline_id) {
                info!(
                    target: "pipeline",
                    "[pipe={}] Speculative answer dropped — turn cancelled before promotion",
                    pipeline_id
                );
                settle_delivery(&db, delivery_id.as_deref(), false).await;
                continue;
            }
            info!(
                target: "pipeline",
                "[pipe={}] Speculative answer promoted ({} chars)",
                pipeline_id,
                answer.len()
            );
            // There is no fresh LLM request in this path; clear the timestamp
            // so the sentence/first-audio log does not attribute stale
            // previous-turn LLM time to the promoted answer.
            *t_llm_post_send.lock().unwrap() = None;
            events.emit_latency(pipeline_id, super::LatencyStage::FirstLlmToken);
            turn_text.push_str(&answer);
            final_response = answer.clone();
            let _ = llm_tx
                .send(PipelineFrame::LLMToken {
                    utterance_id: pipeline_id,
                    token: answer.clone(),
                })
                .await;
            if let Some(ref tx) = tui_tx {
                tx.send(TuiEvent::AssistantToken(answer.clone())).ok();
            }
            if let Some(ref ctrl) = control_broadcast {
                ctrl.send(ControlEvent::LlmToken {
                    utterance_id: pipeline_id,
                    token: answer,
                });
            }
            let _ = llm_tx
                .send(PipelineFrame::LLMResponseDone {
                    utterance_id: pipeline_id,
                    full_text: final_response.clone(),
                    end_of_turn: true,
                })
                .await;
            events.llm_post_finished.notify_one();
            committed = true;
        } else {
            info!(
                target: "pipeline",
                "LLM request: {} tool(s) available: {:?}",
                tool_defs.len(),
                tool_defs
                    .iter()
                    .filter_map(|t| t["function"]["name"].as_str())
                    .collect::<Vec<_>>()
            );
            let mut messages = llm_session.lock().unwrap().all_messages_api();

            'pipeline: {
                'tool_loop: for iter in 0..MAX_TOOL_ITERATIONS {
                    let request_options = RequestOptions::new()
                        .with_temperature(llm_temperature)
                        .with_thinking(llm_thinking);

                    info!(target: "performance", "LLM request [pipe={}]", pipeline_id);

                    let mut llm_text = String::new();
                    let mut tool_call: Option<(String, String)> = None;

                    // Always send the full tool schema for KV-cache stability (#191).
                    let active_tools: Vec<serde_json::Value> = tool_defs.clone();
                    // Race the HTTP request (time-to-first-byte) against barge-in so
                    // a request the user just sent is cancelled immediately, not
                    // when the first token eventually arrives. Scoped so the future
                    // (which borrows `messages`) is dropped before the tool loop
                    // mutates `messages`.
                    let stream_result = {
                        // Anchor TTFT before DNS/connect/upload and the wait for
                        // response headers, not after the stream is established.
                        *t_llm_post_send.lock().unwrap() = Some(Instant::now());
                        let stream_fut =
                            llm_client.stream(&messages, &active_tools, request_options);
                        tokio::pin!(stream_fut);
                        'request: loop {
                            // A barge-in queued while the actor was idle belongs to
                            // the utterance that produced this turn, not to a new
                            // interruption. Only ids for `pipeline_id` cancel it.
                            if drain_active_cancels(
                                &mut cancel_rx,
                                &mut pending_cancels,
                                pipeline_id,
                            ) {
                                cancelled = true;
                                break 'pipeline;
                            }
                            tokio::select! {
                                biased;
                                cancel = cancel_rx.recv() => {
                                    let cancel_id = cancel.ok();
                                    if let Some(id) = cancel_id
                                        && !cancels_turn(id, pipeline_id)
                                    {
                                        if id != u64::MAX {
                                            pending_cancels.push_back(id);
                                        }
                                        continue 'request;
                                    }
                                    cancelled = true;
                                    break 'pipeline;
                                }
                                r = &mut stream_fut => break 'request r,
                            }
                        }
                    };

                    let (token_rx, stream_handle) = match stream_result {
                        Ok(stream) => stream,
                        Err(error) => {
                            turn_failed = true;
                            error!(target: "llm", "LLM error: {}", error);
                            if let Some(ref tx) = tui_tx {
                                tx.send(TuiEvent::Error(format!("LLM error: {error}"))).ok();
                            }
                            let error_text =
                                "Lo siento, no pude conectar con el modelo de lenguaje."
                                    .to_string();
                            let _ = sentences_tx
                                .send(super::frames::PipelineFrame::SentenceReady {
                                    utterance_id: pipeline_id,
                                    sentence: error_text.clone(),
                                })
                                .await;
                            let _ = sentences_tx
                                .send(super::frames::PipelineFrame::LLMResponseDone {
                                    utterance_id: pipeline_id,
                                    full_text: String::new(),
                                    end_of_turn: true,
                                })
                                .await;
                            events.llm_post_finished.notify_one();
                            // The spoken fallback is part of the turn: show it in
                            // both chat clients and close their assistant row.
                            let full_text = format!("{turn_text}{error_text}");
                            if let Some(ref tx) = tui_tx {
                                tx.send(TuiEvent::AssistantToken(error_text.clone())).ok();
                            }
                            if let Some(ref ctrl) = control_broadcast {
                                ctrl.send(ControlEvent::LlmToken {
                                    utterance_id: pipeline_id,
                                    token: error_text,
                                });
                            }
                            close_turn_ui(
                                &mut ui_closed,
                                tui_tx.as_ref(),
                                control_broadcast.as_ref(),
                                pipeline_id,
                                &full_text,
                            );
                            break 'pipeline;
                        }
                    };

                    let mut token_rx = token_rx;

                    loop {
                        tokio::select! {
                            token = token_rx.recv() => {
                                match token {
                                    Some(StreamToken::Content(t)) => {
                                        let t = if llm_text.is_empty() {
                                            t.trim_start_matches('\n').to_string()
                                        } else {
                                            t
                                        };
                                        if t.is_empty() { continue; }
                                        if !first_token_logged {
                                            first_token_logged = true;
                                            events.emit_latency(
                                                pipeline_id,
                                                super::LatencyStage::FirstLlmToken,
                                            );
                                            if let Some(t0) = t_llm_post_send.lock().unwrap().as_ref() {
                                                info!(target: "performance", "[+{}ms] LLM request → first token (TTFT)", t0.elapsed().as_millis());
                                            }
                                        }
                                        llm_text.push_str(&t);
                                        turn_text.push_str(&t);
                                        let _ = llm_tx.send(super::frames::PipelineFrame::LLMToken {
                                            utterance_id: pipeline_id,
                                            token: t.clone(),
                                        }).await;
                                        if let Some(ref tx) = tui_tx {
                                            tx.send(TuiEvent::AssistantToken(t.clone())).ok();
                                        }
                                        if let Some(ref ctrl) = control_broadcast {
                                            ctrl.send(ControlEvent::LlmToken {
                                                utterance_id: pipeline_id,
                                                token: t,
                                            });
                                        }
                                    }
                                    Some(StreamToken::ToolCall { name, args }) => {
                                        info!(target: "pipeline", "ToolCall received: name={} args={}", name, args);
                                        tool_call = Some((name, args));
                                        break;
                                    }
                                    Some(StreamToken::Reasoning(_)) => {
                                        // Server reasoning channel: never locuted.
                                    }
                                    None => {
                                        let _ = llm_tx.send(super::frames::PipelineFrame::LLMResponseDone {
                                            utterance_id: pipeline_id,
                                            full_text: llm_text.clone(),
                                            end_of_turn: true,
                                        }).await;
                                        events.llm_post_finished.notify_one();
                                        close_turn_ui(
                                            &mut ui_closed,
                                            tui_tx.as_ref(),
                                            control_broadcast.as_ref(),
                                            pipeline_id,
                                            &turn_text,
                                        );
                                        break;
                                    }
                                }
                            }
                            cancel = cancel_rx.recv() => {
                                if let Ok(id) = cancel
                                    && !cancels_turn(id, pipeline_id)
                                {
                                    if id != u64::MAX {
                                        pending_cancels.push_back(id);
                                    }
                                    continue;
                                }
                                cancelled = true;
                                drop(token_rx);
                                stream_handle.abort();
                                break;
                            }
                        }
                    }

                    if cancelled {
                        // Streaming was interrupted before the TTS frame closed
                        // this turn. Do not persist `llm_text`: the playback
                        // feedback collector below records only sentences that
                        // completed before the barge-in.
                        close_turn_ui(
                            &mut ui_closed,
                            tui_tx.as_ref(),
                            control_broadcast.as_ref(),
                            pipeline_id,
                            &turn_text,
                        );
                        break 'pipeline;
                    }

                    match tool_call {
                        Some((name, args)) => {
                            if tools.lock().unwrap().is_background(&name) {
                                // Barge-in cancels a *pending* background dispatch
                                // (e.g. a `run_deep_task` launch the user
                                // interrupted before it was sent). A task the deep
                                // worker already spawned keeps running: the worker
                                // engine never subscribes to barge-in.
                                if drain_active_cancels(
                                    &mut cancel_rx,
                                    &mut pending_cancels,
                                    pipeline_id,
                                ) {
                                    cancelled = true;
                                    break 'pipeline;
                                }
                                // The narration (llm_text) was already streamed
                                // token-by-token to the sentence splitter above
                                // (StreamToken::Content → LLMToken). Re-sending the
                                // whole thing as a single LLMToken here would
                                // enqueue it a SECOND time (issue #218: doble TTS).
                                // So:
                                //   - narration present → only flush the splitter
                                //     (LLMResponseDone); an unpunctuated remainder
                                //     is spoken exactly once, nothing is repeated.
                                //   - no narration → emit the default fallback ack
                                //     as a single LLMToken (it was never spoken)
                                //     then flush.
                                let had_narration = !should_emit_ack_token(&llm_text);
                                let ack_text = if had_narration {
                                    llm_text.clone()
                                } else {
                                    "Procesando en segundo plano, le aviso al terminar.".to_string()
                                };
                                if !had_narration {
                                    let _ = llm_tx
                                        .send(super::frames::PipelineFrame::LLMToken {
                                            utterance_id: pipeline_id,
                                            token: ack_text.clone(),
                                        })
                                        .await;
                                    // The fallback ack was never streamed as content:
                                    // publish it to both chat clients too.
                                    if let Some(ref tx) = tui_tx {
                                        tx.send(TuiEvent::AssistantToken(ack_text.clone())).ok();
                                    }
                                    if let Some(ref ctrl) = control_broadcast {
                                        ctrl.send(ControlEvent::LlmToken {
                                            utterance_id: pipeline_id,
                                            token: ack_text.clone(),
                                        });
                                    }
                                }
                                let _ = llm_tx
                                    .send(super::frames::PipelineFrame::LLMResponseDone {
                                        utterance_id: pipeline_id,
                                        full_text: ack_text.clone(),
                                        // The ack closes the spoken turn: the background
                                        // result arrives later as a brand-new turn.
                                        end_of_turn: true,
                                    })
                                    .await;
                                events.llm_post_finished.notify_one();

                                // Background work intentionally stays silent: the
                                // spoken acknowledgement is the only feedback.
                                // (A periodic 440 Hz filler competed with TTS and
                                // stopped on the immediate delegation placeholder.)

                                // Execute the tool directly: background tools spawn the real
                                // work internally and return a delegation placeholder
                                // immediately, so awaiting is cheap.
                                // Unique tool_call_id per delegation (issue #221): pipeline_id
                                // is fixed per actor and iter resets per turn, so the old
                                // `bg_{pipeline_id}_{iter}_{name}` reused the same id across
                                // every delegation in a session — a dozen assistant/tool pairs
                                // sharing one id in a single prompt violates the OpenAI tool-call
                                // spec and confuses the model about which call a result belongs to.
                                let tc_id =
                                    format!("bg_{}_{}", pipeline_id, uuid::Uuid::new_v4().simple());
                                let tool_arc = tools.lock().unwrap().get_tool_arc(&name);
                                let placeholder = match tool_arc {
                                    Some(tool) => tool.run(&args).await,
                                    None => format!("Unknown tool: {name}"),
                                };
                                info!(
                                    target: "pipeline",
                                    "Background tool `{}` finished ({} chars): {:?} [tc_id={}]",
                                    name, placeholder.len(), placeholder, tc_id
                                );

                                // Persist the exchange with the FULL tool-call pattern
                                // (assistant(tool_calls) + tool(result)) so the model
                                // keeps *calling* `run_hermes` instead of narrating
                                // delegations. But the persisted `arguments` are
                                // ABBREVIATED (issue #221): the full rewritten task
                                // (300-600+ chars) was being carried into every
                                // subsequent prompt, and the model read its own
                                // previous rewrites as evidence — producing
                                // "la búsqueda falló, señor" self-blame and defensive
                                // re-delegations. A ~120-char description is enough
                                // to preserve the call pattern without the
                                // contamination.
                                let persisted_args = abbreviate_tool_args(&args, 120);
                                // The ack is added later as an Assistant row only if
                                // the TTS confirms it was actually spoken. Keeping
                                // tool-call content null prevents the unspoken ack
                                // from leaking back through ToolExchanges.
                                let tool_call_msg = serde_json::json!({
                                    "role": "assistant",
                                    "content": serde_json::Value::Null,
                                    "tool_calls": [{
                                        "id": tc_id,
                                        "type": "function",
                                        "function": {"name": &name, "arguments": persisted_args}
                                    }]
                                });
                                let tool_result_msg = serde_json::json!({
                                    "role": "tool",
                                    "tool_call_id": tc_id,
                                    "content": placeholder
                                });
                                history_exchanges.extend([tool_call_msg, tool_result_msg]);
                                turn_commit_counter.fetch_add(1, Ordering::SeqCst);

                                // Track subtask + notify main loop (stops filler, updates TUI).
                                // main.rs skips session/DB persistence for bg_* ids — already
                                // persisted above.
                                let description = format!(
                                    "{}: {}",
                                    name,
                                    args.chars().take(80).collect::<String>()
                                );
                                let tracker = tools.lock().unwrap().subtask_tracker.clone();
                                tracker.add(tc_id.clone(), name.clone(), description);
                                if placeholder.starts_with("Error:")
                                    || placeholder.starts_with("Unknown tool:")
                                {
                                    tracker.fail(&tc_id, placeholder.clone());
                                } else if !is_delegated_background_tool(&name) {
                                    // The immediate placeholder of a delegated
                                    // task is only an acknowledgement; its real
                                    // terminal result arrives through the ledger.
                                    tracker.complete(&tc_id, placeholder.clone());
                                }
                                proactive_tx
                                    .send(ProactiveEvent::AgentResult {
                                        task: name.clone(),
                                        result: placeholder,
                                        tool_call_id: Some(tc_id),
                                        correlation_id: String::new(),
                                    })
                                    .await
                                    .ok();

                                // The background result is a brand-new turn: close
                                // this narration row now so it cannot be merged
                                // with the future answer. Include tokens from
                                // earlier foreground iterations when present.
                                // Session/DB persistence is deferred until playback
                                // settles below.
                                let ui_text = if had_narration {
                                    turn_text.clone()
                                } else {
                                    format!("{turn_text}{ack_text}")
                                };
                                close_turn_ui(
                                    &mut ui_closed,
                                    tui_tx.as_ref(),
                                    control_broadcast.as_ref(),
                                    pipeline_id,
                                    &ui_text,
                                );
                                committed = true;
                                break 'pipeline;
                            }

                            let tool_for_exec = tools.lock().unwrap().get_tool_arc(&name);
                            let is_silent = tool_for_exec
                                .as_ref()
                                .map(|t| t.is_silent())
                                .unwrap_or(false);
                            // Barge-in abandons a running main-agent tool call. The
                            // deep worker is the deliberate exception: its work is
                            // detached and never cancelled by barge-in (only the
                            // pre-dispatch check in the background branch guards a
                            // launch that had not happened yet).
                            let result = match tool_for_exec {
                                Some(tool) => {
                                    let run = tool.run(&args);
                                    tokio::pin!(run);
                                    'tool: loop {
                                        tokio::select! {
                                            biased;
                                            cancel = cancel_rx.recv() => {
                                                if let Ok(id) = cancel
                                                    && !cancels_turn(id, pipeline_id)
                                                {
                                                    if id != u64::MAX {
                                                        pending_cancels.push_back(id);
                                                    }
                                                    continue 'tool;
                                                }
                                                cancelled = true;
                                                break 'pipeline;
                                            }
                                            r = &mut run => break 'tool r,
                                        }
                                    }
                                }
                                None => format!("Unknown tool: {name}"),
                            };
                            info!(target: "pipeline", "Tool[{}] `{}` → {}", iter, name, result);

                            // Inject prompt-build system message exactly once, when "start" action is called.
                            if name == "set_prompt_build"
                                && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&args)
                                && parsed["action"].as_str() == Some("start")
                            {
                                llm_session.lock().unwrap().add_system_turn(
                                "[PROMPT-BUILD MODE ACTIVE] You are in prompt-build mode. \
                                 User messages are instructions to modify the prompt. \
                                 After changes, call set_prompt_build(action: \"update\"). \
                                 After saving/copying/sending the prompt, call set_prompt_build(action: \"cancel\"). \
                                 The current prompt text is in your tool call history."
                            );
                            }

                            // Silent tools (e.g. NOOP) suppress all response output.
                            if is_silent {
                                info!(
                                    target: "pipeline",
                                    "Tool `{}` is silent — suppressing response", name,
                                );
                                // Close the spoken turn explicitly: no sentence will
                                // follow, so the TTS actor must still return to Idle
                                // and unblock the announcement window.
                                let _ = sentences_tx
                                    .send(super::frames::PipelineFrame::LLMResponseDone {
                                        utterance_id: pipeline_id,
                                        full_text: String::new(),
                                        end_of_turn: true,
                                    })
                                    .await;
                                events.llm_post_finished.notify_one();
                                close_turn_ui(
                                    &mut ui_closed,
                                    tui_tx.as_ref(),
                                    control_broadcast.as_ref(),
                                    pipeline_id,
                                    &turn_text,
                                );
                                committed = false;
                                break 'pipeline;
                            }

                            if let Some(ref tx) = tui_tx {
                                tx.send(TuiEvent::ToolCall {
                                    name: name.clone(),
                                    result: result.clone(),
                                })
                                .ok();
                            }
                            if let Some(ref ctrl) = control_broadcast {
                                ctrl.send(ControlEvent::ToolCall {
                                    name: name.clone(),
                                    result: result.clone(),
                                });
                            }

                            // Flush sentence splitter between pre-tool narration and post-tool response
                            let _ = llm_tx
                                .send(PipelineFrame::LLMResponseDone {
                                    utterance_id: pipeline_id,
                                    full_text: String::new(),
                                    // Mid-turn: the tool result continues this spoken
                                    // turn, so the TTS FSM must NOT return to Idle.
                                    end_of_turn: false,
                                })
                                .await;

                            let tool_call_id = format!("call_{}_{}", name, iter);
                            let content_value = if llm_text.trim().is_empty() {
                                serde_json::Value::Null
                            } else {
                                serde_json::Value::String(llm_text.clone())
                            };
                            messages.push(serde_json::json!({
                                "role": "assistant",
                                "content": content_value,
                                "tool_calls": [{
                                    "id": tool_call_id,
                                    "type": "function",
                                    "function": {"name": name, "arguments": args}
                                }]
                            }));
                            messages.push(serde_json::json!({
                                "role": "tool",
                                "tool_call_id": tool_call_id,
                                "content": result
                            }));
                            // Persist the protocol exchange without the generated
                            // narration; spoken text is committed once as the
                            // Assistant row after TTS settlement.
                            history_exchanges.push(serde_json::json!({
                                "role": "assistant",
                                "content": serde_json::Value::Null,
                                "tool_calls": [{
                                    "id": tool_call_id,
                                    "type": "function",
                                    "function": {"name": name, "arguments": args}
                                }]
                            }));
                            history_exchanges.push(serde_json::json!({
                                "role": "tool",
                                "tool_call_id": tool_call_id,
                                "content": result
                            }));

                            if drain_active_cancels(
                                &mut cancel_rx,
                                &mut pending_cancels,
                                pipeline_id,
                            ) {
                                cancelled = true;
                                break 'pipeline;
                            }
                        }
                        None => {
                            final_response = llm_text;
                            break 'tool_loop;
                        }
                    }
                }

                if final_response.is_empty() || cancelled {
                    break 'pipeline;
                }

                info!(
                    target: "pipeline",
                    "[pipe={}] Assistant generated ({} chars); awaiting playback before history commit",
                    pipeline_id, final_response.len()
                );
                committed = true;
            }
        } // if speculative promotion

        // Every turn closes its assistant row exactly once. Paths that already
        // emitted `AssistantDone`/`LlmDone` are no-ops; the remaining early
        // exits (request-phase barge-in, empty final after a tool loop, …) still
        // finalize whatever was streamed.
        close_turn_ui(
            &mut ui_closed,
            tui_tx.as_ref(),
            control_broadcast.as_ref(),
            pipeline_id,
            &turn_text,
        );

        // The TTS actor owns the truth about what was heard. Wait until it
        // settles this turn (normal end or barge-in), then persist only the
        // sentences it confirmed. This barrier also guarantees the next LLM
        // request sees the previous turn's exact audible history.
        let spoken = collect_spoken_until_settled(
            &mut playback_rx,
            &mut cancel_rx,
            &mut pending_cancels,
            pipeline_id,
        )
        .await;
        let mut assistant_committed = false;
        if !spoken.is_empty() || !history_exchanges.is_empty() {
            assistant_committed = commit_turn_history(
                &db,
                session_id,
                &llm_session,
                spoken,
                history_exchanges,
                pending_user_original.as_deref(),
            )
            .await;
        }
        settle_delivery(
            &db,
            delivery_id.as_deref(),
            assistant_committed && !cancelled && !turn_failed,
        )
        .await;
        if !committed && cancelled {
            info!(
                target: "pipeline",
                "[pipe={}] Cancelled — only sentences completed before interruption were kept",
                pipeline_id
            );
        }
        pending_user_original = None;

        // Preserve cancellations that belong to turns still queued behind this
        // one instead of draining them.
        collect_future_cancels(&mut cancel_rx, &mut pending_cancels);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::filler::FillerController;
    use crate::audio::output::AudioOutput;
    use crate::llm::Message;
    use async_trait::async_trait;

    /// issue #43: agent-owned logical turns never use the legacy pending-user
    /// append/reconcile heuristic, so a new turn cannot inherit old text.
    #[test]
    fn controller_and_agent_transcripts_never_append_to_a_pending_user() {
        assert!(appends_to_pending_user(DispatchOrigin::Legacy));
        assert!(!appends_to_pending_user(DispatchOrigin::VoiceController));
        assert!(!appends_to_pending_user(DispatchOrigin::AgentOwned));
    }

    /// The UI close helper is the single exit point for normal, background,
    /// silent, error and cancelled turns: both clients get exactly one final
    /// frame, even when a path calls it twice.
    #[test]
    fn close_turn_ui_finalizes_both_clients_exactly_once() {
        let (tui_tx, mut tui_rx) = mpsc::unbounded_channel();
        let control = ControlBroadcast::new(8);
        let mut control_rx = control.subscribe();
        let mut closed = false;

        close_turn_ui(
            &mut closed,
            Some(&tui_tx),
            Some(&control),
            42,
            "texto completo",
        );
        close_turn_ui(
            &mut closed,
            Some(&tui_tx),
            Some(&control),
            42,
            "texto completo",
        );

        assert!(matches!(tui_rx.try_recv(), Ok(TuiEvent::AssistantDone)));
        assert!(tui_rx.try_recv().is_err(), "no duplicate AssistantDone");
        assert!(matches!(
            control_rx.try_recv(),
            Ok(ControlEvent::LlmDone {
                utterance_id: 42,
                ref full_text,
            }) if full_text == "texto completo"
        ));
        assert!(control_rx.try_recv().is_err(), "no duplicate LlmDone");
    }

    #[test]
    fn queued_cancels_only_release_their_own_turn() {
        let mut pending = VecDeque::from(vec![7, 8, 0]);
        assert!(take_matching_cancel(&mut pending, 8));
        assert_eq!(pending, VecDeque::from(vec![7]));
        assert!(!take_matching_cancel(&mut pending, 9));
        assert_eq!(pending, VecDeque::from(vec![7]));
    }

    /// A stale onset broadcast must not cancel a turn that started afterwards.
    #[test]
    fn barge_in_ids_are_turn_scoped() {
        assert!(cancels_turn(0, 8), "manual wildcard");
        assert!(cancels_turn(8, 8), "current turn");
        assert!(!cancels_turn(7, 8), "previous turn");
        assert!(!cancels_turn(u64::MAX, 8), "no active turn sentinel");
    }

    /// issue #41: the Control transcript must expose the same origin that the
    /// TUI already receives through `TuiEvent::UserMessage`.
    #[test]
    fn transcript_source_distinguishes_text_and_voice() {
        assert_eq!(transcript_source(true), Some("text".to_string()));
        assert_eq!(transcript_source(false), Some("voice".to_string()));
    }

    #[test]
    fn delegated_ack_is_not_the_terminal_result() {
        assert!(is_delegated_background_tool("run_deep_task"));
        assert!(is_delegated_background_tool("run_hermes"));
        assert!(!is_delegated_background_tool("run_shell"));
        assert!(!is_delegated_background_tool("web_search"));
        assert!(!is_delegated_background_tool("current_time"));
    }

    /// Streams one token per request, enough for a full `Transcript` →
    /// `LlmToken` → `LlmDone` Control sequence.
    struct SingleTokenLlm;

    #[async_trait]
    impl LlmProvider for SingleTokenLlm {
        fn provider_name(&self) -> &'static str {
            "single-token-test"
        }

        async fn stream(
            &self,
            _messages: &[serde_json::Value],
            _tools: &[serde_json::Value],
            _options: RequestOptions,
        ) -> anyhow::Result<(mpsc::Receiver<StreamToken>, tokio::task::JoinHandle<()>)> {
            let (token_tx, token_rx) = mpsc::channel(2);
            let handle = tokio::spawn(async move {
                token_tx
                    .send(StreamToken::Content("respuesta".to_string()))
                    .await
                    .ok();
            });
            Ok((token_rx, handle))
        }

        async fn complete(&self, _messages: &[Message]) -> anyhow::Result<String> {
            Ok(String::new())
        }

        async fn complete_short(&self, _messages: &[Message]) -> anyhow::Result<String> {
            Ok(String::new())
        }

        async fn complete_multimodal(
            &self,
            _image_data_url: &str,
            _text_prompt: &str,
        ) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    /// Consecutive turns from one long-lived `llm_task` must not share an
    /// utterance ID: the desktop transcript keys its user/assistant rows by
    /// the Control `utterance_id`, so a repeated ID merges turns.
    #[tokio::test]
    async fn consecutive_turns_use_distinct_control_utterance_ids() {
        let db_dir = tempfile::TempDir::new().unwrap();
        let db = Database::new(db_dir.path().join("test.db").to_str().unwrap())
            .await
            .unwrap();
        let session_id = uuid::Uuid::new_v4();

        let (state_tx, state_rx) = watch::channel(PipelineState::Idle);
        let state_tx = Arc::new(state_tx);
        let (sentences_tx, _sentences_rx) = mpsc::channel(16);
        let (llm_tx, _llm_rx) = mpsc::channel(16);
        let (transcript_tx, transcript_rx) = mpsc::channel(16);
        let (playback_tx, playback_rx) = mpsc::unbounded_channel();
        drop(playback_tx);
        let control = ControlBroadcast::new(64);
        let mut control_rx = control.subscribe();
        let events = Arc::new(PipelineEvents::new());
        let filler = Arc::new(FillerController::new(Arc::new(AudioOutput::null()), 16_000));

        let task = tokio::spawn(llm_task(
            Arc::clone(&events),
            Arc::clone(&state_tx),
            state_rx,
            sentences_tx,
            llm_tx,
            transcript_rx,
            playback_rx,
            Arc::new(std::sync::Mutex::new(None)),
            Arc::new(std::sync::Mutex::new(LlmSession::new("test"))),
            Arc::new(SingleTokenLlm),
            db,
            session_id,
            Arc::new(std::sync::Mutex::new(ToolRegistry::new())),
            Arc::new(AtomicU64::new(0)),
            mpsc::channel(8).0,
            filler,
            0.0,
            false,
            None,
            Some(control),
        ));

        async fn turn_ids(rx: &mut tokio::sync::broadcast::Receiver<ControlEvent>) -> Vec<u64> {
            let mut ids = Vec::new();
            while let Ok(event) = rx.try_recv() {
                match event {
                    ControlEvent::Transcript { utterance_id, .. }
                    | ControlEvent::LlmToken { utterance_id, .. }
                    | ControlEvent::LlmDone { utterance_id, .. } => ids.push(utterance_id),
                    _ => {}
                }
            }
            ids
        }

        transcript_tx
            .send(PipelineFrame::TranscriptReady {
                utterance_id: 100,
                text: "primera".to_string(),
                origin: DispatchOrigin::Legacy,
            })
            .await
            .unwrap();
        events.llm_post_finished.notified().await;
        let first = turn_ids(&mut control_rx).await;

        transcript_tx
            .send(PipelineFrame::TextInput {
                text: "segunda".to_string(),
            })
            .await
            .unwrap();
        events.llm_post_finished.notified().await;
        let second = turn_ids(&mut control_rx).await;

        task.abort();

        assert_eq!(first.len(), 3, "expected Transcript/LlmToken/LlmDone");
        assert!(
            first.windows(2).all(|pair| pair[0] == pair[1]),
            "one turn must share one utterance ID: {first:?}"
        );
        assert_eq!(second.len(), 3, "expected Transcript/LlmToken/LlmDone");
        assert!(
            second.windows(2).all(|pair| pair[0] == pair[1]),
            "one turn must share one utterance ID: {second:?}"
        );
        assert_ne!(
            first[0], second[0],
            "consecutive turns must get distinct utterance IDs"
        );
    }

    /// issue #218: when the LLM already streamed a narration before the
    /// background tool call, the ack must NOT be re-emitted as a token (it
    /// would be enqueued to TTS a second time). Only the no-narration case
    /// (pure fallback text, never spoken) emits a token.
    #[test]
    fn should_emit_ack_token_only_without_narration() {
        // Narration present → already streamed → do NOT re-emit.
        assert!(!should_emit_ack_token(
            "Buscando en internet las novedades."
        ));
        assert!(!should_emit_ack_token("Ok, lo dejo en segundo plano."));
        // Whitespace-only counts as no narration → emit the fallback.
        assert!(should_emit_ack_token(""));
        assert!(should_emit_ack_token("   "));
        assert!(should_emit_ack_token("\n\t"));
    }

    /// issue #221: `abbreviate_tool_args` must truncate the `task` field to
    /// the limit while keeping the JSON schema, so the persisted tool-call
    /// pattern is preserved without dragging the full rewritten task into
    /// every subsequent prompt.
    #[test]
    fn abbreviate_tool_args_truncates_task_keeps_schema() {
        let long_task = "Reescribe la búsqueda de los últimos modelos de Hugging Face".repeat(5);
        let args = serde_json::to_string(&serde_json::json!({"task": long_task})).unwrap();
        let out = abbreviate_tool_args(&args, 120);
        // Still valid JSON with the `task` field.
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        let task = v["task"].as_str().expect("task field must be a string");
        // Truncated to ~120 chars + ellipsis.
        assert!(
            task.chars().count() <= 121,
            "task too long: {}",
            task.chars().count()
        );
        assert!(task.ends_with('…'), "should end with ellipsis");
        // The full text must NOT be present.
        assert!(!out.contains(&long_task));
        // A short task is kept verbatim.
        let short = abbreviate_tool_args(r#"{"task": "breve"}"#, 120);
        let v2: serde_json::Value = serde_json::from_str(&short).unwrap();
        assert_eq!(v2["task"].as_str(), Some("breve"));
    }

    /// issue #221: non-JSON or unrecognized args are truncated verbatim as a
    /// fallback, never left at full length.
    #[test]
    fn abbreviate_tool_args_fallback_truncates_verbatim() {
        let blob = "x".repeat(500);
        let out = abbreviate_tool_args(&blob, 120);
        assert!(out.chars().count() <= 241); // 120*2 + ellipsis
        let out_no_task = abbreviate_tool_args(r#"{"other": "data"}"#, 120);
        assert!(out_no_task.chars().count() <= 241);
    }

    /// issue #221: `truncate_chars` respects the limit and appends "…".
    #[test]
    fn truncate_chars_respects_limit() {
        assert_eq!(truncate_chars("hola", 10), "hola");
        assert_eq!(truncate_chars("hola mundo", 4), "hola…");
        // Exactly-at-limit: no ellipsis.
        assert_eq!(truncate_chars("áéí", 3), "áéí");
        // One over: keep `n` chars + ellipsis (total n+1).
        assert_eq!(truncate_chars("áéíó", 3), "áéí…");
        assert_eq!(truncate_chars("áéíó", 3).chars().count(), 4);
    }

    struct ErrorLlm;

    #[async_trait]
    impl LlmProvider for ErrorLlm {
        fn provider_name(&self) -> &'static str {
            "error-test"
        }

        async fn stream(
            &self,
            _messages: &[serde_json::Value],
            _tools: &[serde_json::Value],
            _options: RequestOptions,
        ) -> anyhow::Result<(mpsc::Receiver<StreamToken>, tokio::task::JoinHandle<()>)> {
            anyhow::bail!("simulated LLM failure")
        }

        async fn complete(&self, _messages: &[Message]) -> anyhow::Result<String> {
            Ok(String::new())
        }

        async fn complete_short(&self, _messages: &[Message]) -> anyhow::Result<String> {
            Ok(String::new())
        }

        async fn complete_multimodal(
            &self,
            _image_data_url: &str,
            _text_prompt: &str,
        ) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    struct HangingLlm;

    #[async_trait]
    impl LlmProvider for HangingLlm {
        fn provider_name(&self) -> &'static str {
            "hanging-test"
        }

        async fn stream(
            &self,
            _messages: &[serde_json::Value],
            _tools: &[serde_json::Value],
            _options: RequestOptions,
        ) -> anyhow::Result<(mpsc::Receiver<StreamToken>, tokio::task::JoinHandle<()>)> {
            let (tx, rx) = mpsc::channel(1);
            let handle = tokio::spawn(async move {
                let _keep = tx;
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            });
            Ok((rx, handle))
        }

        async fn complete(&self, _messages: &[Message]) -> anyhow::Result<String> {
            Ok(String::new())
        }

        async fn complete_short(&self, _messages: &[Message]) -> anyhow::Result<String> {
            Ok(String::new())
        }

        async fn complete_multimodal(
            &self,
            _image_data_url: &str,
            _text_prompt: &str,
        ) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    async fn claimed_delegation(db: &Database, id: &str) -> uuid::Uuid {
        let session_id = db.get_or_create_session().await.unwrap();
        let ctx = seneschal_common::db::DelegationContext::new(db.clone(), "chat", "/work");
        let new = seneschal_common::db::delegations::NewDelegation::voice(
            id,
            "deep_worker",
            seneschal_common::db::DelegationKind::DeepWorker,
            &ctx,
            "objetivo",
        );
        db.start_delegation(&new).await.unwrap();
        assert!(
            db.complete_delegation(id, "resultado durable")
                .await
                .unwrap()
        );
        assert!(db.claim_delivery(id).await.unwrap());
        session_id
    }

    async fn wait_delivery_status(
        db: &Database,
        id: &str,
        wanted: seneschal_common::db::DeliveryStatus,
    ) -> seneschal_common::db::DelegationRecord {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let row = db.get_delegation(id).await.unwrap().unwrap();
            if row.delivery_status == wanted {
                return row;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!(
                    "delivery status stuck at {:?}, wanted {:?}",
                    row.delivery_status, wanted
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Issue #8 review: a system-notification delivery is acknowledged only
    /// after the assistant announcement is durably persisted.
    #[tokio::test]
    async fn delivery_ack_happens_only_after_assistant_commit() {
        let db_dir = tempfile::TempDir::new().unwrap();
        let db = Database::new(db_dir.path().join("delivery.db").to_str().unwrap())
            .await
            .unwrap();
        let session_id = claimed_delegation(&db, "delivery-commit").await;

        let (state_tx, state_rx) = watch::channel(PipelineState::Idle);
        let state_tx = Arc::new(state_tx);
        let (sentences_tx, _sentences_rx) = mpsc::channel(16);
        let (llm_tx, _llm_rx) = mpsc::channel(16);
        let (transcript_tx, transcript_rx) = mpsc::channel(16);
        let (playback_tx, playback_rx) = mpsc::unbounded_channel();
        let control = ControlBroadcast::new(64);
        let mut control_rx = control.subscribe();
        let events = Arc::new(PipelineEvents::new());
        let events_obs = Arc::clone(&events);
        let filler = Arc::new(FillerController::new(Arc::new(AudioOutput::null()), 16_000));

        let task = tokio::spawn(llm_task(
            Arc::clone(&events),
            Arc::clone(&state_tx),
            state_rx,
            sentences_tx,
            llm_tx,
            transcript_rx,
            playback_rx,
            Arc::new(std::sync::Mutex::new(None)),
            Arc::new(std::sync::Mutex::new(LlmSession::new("test"))),
            Arc::new(SingleTokenLlm),
            db.clone(),
            session_id,
            Arc::new(std::sync::Mutex::new(ToolRegistry::new())),
            Arc::new(AtomicU64::new(0)),
            mpsc::channel(8).0,
            filler,
            0.0,
            false,
            None,
            Some(control),
        ));

        transcript_tx
            .send(PipelineFrame::SystemNotification {
                text: "resultado de la tarea".to_string(),
                delivery_id: Some("delivery-commit".to_string()),
            })
            .await
            .unwrap();
        events_obs.llm_post_finished.notified().await;

        // Before any playback settlement the assistant row is not committed
        // and the delivery must still be in flight.
        let row = db.get_delegation("delivery-commit").await.unwrap().unwrap();
        assert_eq!(
            row.delivery_status,
            seneschal_common::db::DeliveryStatus::InFlight
        );

        let utterance_id = loop {
            match control_rx.try_recv() {
                Ok(ControlEvent::LlmToken { utterance_id, .. }) => break utterance_id,
                Ok(_) => continue,
                Err(_) => {
                    tokio::task::yield_now().await;
                }
            }
        };
        playback_tx
            .send(PlaybackFeedback::SentencePlayed {
                utterance_id,
                sentence: "respuesta".to_string(),
            })
            .unwrap();
        playback_tx
            .send(PlaybackFeedback::TurnSettled { utterance_id })
            .unwrap();

        let row = wait_delivery_status(
            &db,
            "delivery-commit",
            seneschal_common::db::DeliveryStatus::Delivered,
        )
        .await;
        assert_eq!(
            row.status,
            seneschal_common::db::DelegationStatus::Delivered
        );
        let (_, messages) = db.get_session_context(session_id, 10).await.unwrap();
        assert!(
            messages
                .iter()
                .any(|(role, content)| role == "Assistant" && content == "respuesta"),
            "assistant message must be durably committed before ack: {messages:?}"
        );
        task.abort();
    }

    /// Issue #8 review: cancellation before commit releases the in-flight
    /// delivery so it can be retried later instead of being lost.
    #[tokio::test]
    async fn cancelled_delivery_turn_releases_inflight_claim() {
        let db_dir = tempfile::TempDir::new().unwrap();
        let db = Database::new(db_dir.path().join("delivery-cancel.db").to_str().unwrap())
            .await
            .unwrap();
        let session_id = claimed_delegation(&db, "delivery-cancel").await;

        let (state_tx, state_rx) = watch::channel(PipelineState::Idle);
        let state_tx = Arc::new(state_tx);
        let mut state_obs = state_rx.clone();
        let (sentences_tx, _sentences_rx) = mpsc::channel(16);
        let (llm_tx, _llm_rx) = mpsc::channel(16);
        let (transcript_tx, transcript_rx) = mpsc::channel(16);
        let (playback_tx, playback_rx) = mpsc::unbounded_channel();
        drop(playback_tx);
        let events = Arc::new(PipelineEvents::new());
        let events_obs = Arc::clone(&events);
        let filler = Arc::new(FillerController::new(Arc::new(AudioOutput::null()), 16_000));

        let task = tokio::spawn(llm_task(
            Arc::clone(&events),
            Arc::clone(&state_tx),
            state_rx,
            sentences_tx,
            llm_tx,
            transcript_rx,
            playback_rx,
            Arc::new(std::sync::Mutex::new(None)),
            Arc::new(std::sync::Mutex::new(LlmSession::new("test"))),
            Arc::new(HangingLlm),
            db.clone(),
            session_id,
            Arc::new(std::sync::Mutex::new(ToolRegistry::new())),
            Arc::new(AtomicU64::new(0)),
            mpsc::channel(8).0,
            filler,
            0.0,
            false,
            None,
            None,
        ));

        transcript_tx
            .send(PipelineFrame::SystemNotification {
                text: "resultado de la tarea".to_string(),
                delivery_id: Some("delivery-cancel".to_string()),
            })
            .await
            .unwrap();
        let utterance_id = loop {
            state_obs.changed().await.unwrap();
            if let PipelineState::Thinking { utterance_id } = &*state_obs.borrow() {
                break *utterance_id;
            }
        };
        events_obs.barge_in_tx.send(utterance_id).unwrap();

        wait_delivery_status(
            &db,
            "delivery-cancel",
            seneschal_common::db::DeliveryStatus::Pending,
        )
        .await;
        let (_, messages) = db.get_session_context(session_id, 10).await.unwrap();
        assert!(
            !messages.iter().any(|(role, _)| role == "Assistant"),
            "cancelled notification must not commit an assistant row: {messages:?}"
        );
        task.abort();
    }

    /// Issue #8 review: an LLM failure before commit releases the in-flight
    /// delivery rather than marking it delivered.
    #[tokio::test]
    async fn failed_delivery_turn_releases_inflight_claim() {
        let db_dir = tempfile::TempDir::new().unwrap();
        let db = Database::new(db_dir.path().join("delivery-fail.db").to_str().unwrap())
            .await
            .unwrap();
        let session_id = claimed_delegation(&db, "delivery-fail").await;

        let (state_tx, state_rx) = watch::channel(PipelineState::Idle);
        let state_tx = Arc::new(state_tx);
        let (sentences_tx, _sentences_rx) = mpsc::channel(16);
        let (llm_tx, _llm_rx) = mpsc::channel(16);
        let (transcript_tx, transcript_rx) = mpsc::channel(16);
        let (playback_tx, playback_rx) = mpsc::unbounded_channel();
        drop(playback_tx);
        let events = Arc::new(PipelineEvents::new());
        let events_obs = Arc::clone(&events);
        let filler = Arc::new(FillerController::new(Arc::new(AudioOutput::null()), 16_000));

        let task = tokio::spawn(llm_task(
            Arc::clone(&events),
            Arc::clone(&state_tx),
            state_rx,
            sentences_tx,
            llm_tx,
            transcript_rx,
            playback_rx,
            Arc::new(std::sync::Mutex::new(None)),
            Arc::new(std::sync::Mutex::new(LlmSession::new("test"))),
            Arc::new(ErrorLlm),
            db.clone(),
            session_id,
            Arc::new(std::sync::Mutex::new(ToolRegistry::new())),
            Arc::new(AtomicU64::new(0)),
            mpsc::channel(8).0,
            filler,
            0.0,
            false,
            None,
            None,
        ));

        transcript_tx
            .send(PipelineFrame::SystemNotification {
                text: "resultado de la tarea".to_string(),
                delivery_id: Some("delivery-fail".to_string()),
            })
            .await
            .unwrap();
        events_obs.llm_post_finished.notified().await;

        wait_delivery_status(
            &db,
            "delivery-fail",
            seneschal_common::db::DeliveryStatus::Pending,
        )
        .await;
        let (_, messages) = db.get_session_context(session_id, 10).await.unwrap();
        assert!(
            !messages.iter().any(|(role, _)| role == "Assistant"),
            "failed notification must not commit an assistant row: {messages:?}"
        );
        task.abort();
    }
}
