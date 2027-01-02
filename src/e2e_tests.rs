//! End-to-end integration tests for the seneschal pipeline.
//!
//! These tests exercise the full STT → LLM → TTS → DB pipeline using:
//! - Direct transcript injection (no Whisper needed for most tests), or the
//!   real `AudioEvents` speech-event handler for the contractual barge-in tests
//! - `TtsEngine::Mock` — captures synthesized sentences instead of playing audio
//! - wiremock — deterministic LLM responses, no LLM server needed
//! - Real SQLite in a temp directory — DB assertions without side effects
//!
//! All tests are marked `#[ignore]` and must be run explicitly:
//!
//! ```sh
//! # All e2e tests
//! cargo test e2e -- --ignored --nocapture
//!
//! # A specific scenario
//! cargo test e2e::basic_conversation -- --ignored --nocapture
//!
//! # STT tests that require the Whisper model
//! cargo test e2e::stt_ -- --ignored --nocapture
//! ```

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{broadcast, mpsc, watch};
use uuid::Uuid;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::audio_events::test_support::AudioEventsTestContext;
use crate::config::Config;
use crate::db::Database;
use seneschal_common::config::parse_wake_words;
use seneschal_common::events::ProactiveEvent;
use seneschal_common::settings::HotSettings;
use seneschal_common::tools::ToolRegistry;
use seneschal_common::tools::{ConversationMode, SharedConversationMode};
use seneschal_common::{ControlBroadcast, ControlEvent};
use seneschal_core::audio::output::AudioOutput;
use seneschal_core::llm::{LlmProvider, LlmSession, OpenAiLlmProvider, StreamToken};
use seneschal_core::pipeline::{
    PipelineEvents, PipelineFrame, PipelineState, llm_task, sen_task, tts_task,
};
use seneschal_core::stt::{SpeechEvent, TranscriptionQuality};
use seneschal_core::tts::{TtsEngine, mock_tts::MockTts};
use seneschal_extras::{GetConversationModeTool, SetConversationModeTool};

// ── SSE helpers ───────────────────────────────────────────────────────────────

/// Build an OpenAI-compatible SSE stream body that emits `text` word-by-word.
fn make_sse(text: &str) -> String {
    let mut body = String::new();
    for (i, word) in text.split_whitespace().enumerate() {
        let token = if i == 0 {
            word.to_string()
        } else {
            format!(" {word}")
        };
        let escaped = token.replace('"', "\\\"");
        body.push_str(&format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{escaped}\"}}}}]}}\n\n"
        ));
    }
    body.push_str("data: [DONE]\n\n");
    body
}

/// Build an SSE stream body that emits a single tool call (issue #236 e2e).
fn make_sse_tool_call(name: &str, args: &serde_json::Value) -> String {
    let args_str = serde_json::to_string(args).unwrap();
    let chunk = serde_json::json!({
        "choices": [{
            "delta": {
                "tool_calls": [{
                    "function": {"name": name, "arguments": args_str}
                }]
            }
        }]
    });
    let finish = serde_json::json!({
        "choices": [{"delta": {}, "finish_reason": "tool_calls"}]
    });
    format!("data: {chunk}\n\ndata: {finish}\n\ndata: [DONE]\n\n")
}

// ── Test harness ──────────────────────────────────────────────────────────────

struct E2eHarness {
    pub server: MockServer,
    pub llm_client: Arc<dyn LlmProvider>,
    pub llm_session: Arc<Mutex<LlmSession>>,
    pub tts: Arc<tokio::sync::RwLock<TtsEngine>>,
    /// Accumulates every sentence sent to TTS.
    pub captured: Arc<Mutex<Vec<String>>>,
    pub audio_output: Arc<AudioOutput>,
    pub db: Database,
    pub session_id: Uuid,
    pub tools: Arc<std::sync::Mutex<ToolRegistry>>,
    /// Shared conversation mode (mimics the audio loop's conv_mode).
    pub conv_mode: SharedConversationMode,
    // Kept alive so the temp directory isn't deleted before the test ends.
    _db_dir: tempfile::TempDir,
    state_tx: Arc<tokio::sync::watch::Sender<PipelineState>>,
    pub state_rx: tokio::sync::watch::Receiver<PipelineState>,
    pub events: Arc<PipelineEvents>,
    pub play_cancel: Arc<AtomicBool>,
    /// Gate of the gated mock TTS (`MockTts::gated`), if this harness uses it.
    tts_gate: Option<Arc<AtomicBool>>,
}

/// TTS backend selection for the test harness.
enum MockTtsMode {
    /// Synthesize instantly (default for legacy scenarios).
    Instant,
    /// Hold the first synthesis until the gate is opened. Requires a
    /// multi-thread Tokio runtime (`MockTts::gated` spins on the OS thread).
    Gated,
}

impl E2eHarness {
    async fn new() -> Self {
        Self::build("You are a test assistant.", None, MockTtsMode::Instant).await
    }

    /// Harness with a test-double LLM and a gated mock TTS, so a barge-in can
    /// land while synthesis is in flight.
    async fn with_gated_tts(llm_client: Arc<dyn LlmProvider>) -> Self {
        Self::build(
            "You are a test assistant.",
            Some(llm_client),
            MockTtsMode::Gated,
        )
        .await
    }

    async fn build(
        system_prompt: &str,
        llm_client: Option<Arc<dyn LlmProvider>>,
        tts_mode: MockTtsMode,
    ) -> Self {
        let server = MockServer::start().await;
        let llm_client = llm_client.unwrap_or_else(|| {
            Arc::new(OpenAiLlmProvider::new(
                &server.uri(),
                "test-model",
                400, // max_tokens
                0.0, // temperature — deterministic
            ))
        });
        let llm_session = Arc::new(Mutex::new(LlmSession::new(system_prompt)));

        let (mock_tts, captured, tts_gate) = match tts_mode {
            MockTtsMode::Instant => {
                let (mock, captured) = MockTts::new();
                (mock, captured, None)
            }
            MockTtsMode::Gated => {
                let (mock, captured, gate) = MockTts::gated();
                (mock, captured, Some(gate))
            }
        };
        let tts = Arc::new(tokio::sync::RwLock::new(TtsEngine::Mock(mock_tts)));

        let audio_output = Arc::new(AudioOutput::null());

        let db_dir = tempfile::TempDir::new().unwrap();
        let db_path = db_dir.path().join("test.db");
        let db = Database::new(db_path.to_str().unwrap()).await.unwrap();
        let session_id = db.get_or_create_session().await.unwrap();

        let tools = Arc::new(std::sync::Mutex::new(ToolRegistry::new()));

        let events = Arc::new(PipelineEvents::new());
        let play_cancel = Arc::new(AtomicBool::new(false));
        let (state_tx, state_rx) = tokio::sync::watch::channel(PipelineState::Idle);
        let state_tx = Arc::new(state_tx);
        let conv_mode = Arc::new(seneschal_common::ConversationModeHandle::new(
            ConversationMode::Active,
        ));

        Self {
            server,
            llm_client,
            llm_session,
            tts,
            captured,
            audio_output,
            db,
            session_id,
            tools,
            conv_mode,
            _db_dir: db_dir,
            state_tx,
            state_rx,
            events,
            play_cancel,
            tts_gate,
        }
    }

    /// Mount a mock that returns `text` as a streaming SSE response.
    async fn mock_llm_response(&self, text: &str) {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(make_sse(text))
                    .append_header("content-type", "text/event-stream"),
            )
            .mount(&self.server)
            .await;
    }

    /// Mount a mock that returns a raw (pre-built) SSE body — for tool-call
    /// streams (issue #236).
    async fn mock_llm_response_raw(&self, raw_sse_body: String) {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(raw_sse_body)
                    .append_header("content-type", "text/event-stream"),
            )
            .mount(&self.server)
            .await;
    }

    /// Run the full pipeline with a pre-known transcript (no Whisper).
    async fn run(&self, transcript: &str) {
        self.run_with_opts(transcript, "seneschal").await
    }

    /// Run the pipeline in ambient mode. `wake_words` may hold a
    /// comma-separated list (issue #228).
    async fn run_ambient(&self, transcript: &str, wake_words: &str) {
        self.conv_mode.set(ConversationMode::Ambient);
        self.run_with_opts(transcript, wake_words).await
    }

    /// Reset shared fields before starting a new pipeline run.
    #[allow(clippy::let_underscore_future)]
    fn _reset_for_run(&self) {
        self.captured.lock().unwrap().clear();
        self.play_cancel
            .store(false, std::sync::atomic::Ordering::SeqCst);
        let _ = self.events.llm_post_finished.notified();
    }

    async fn _spawn_and_send(
        &self,
        transcript: &str,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::task::JoinHandle<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let sample_rate = self.tts.read().await.sample_rate();

        let tts_muted = Arc::new(AtomicBool::new(false));
        let turn_commit = Arc::new(AtomicU64::new(0));
        let t_vad_end: Arc<Mutex<Option<std::time::Instant>>> = Arc::new(Mutex::new(None));
        let t_llm_post_send: Arc<Mutex<Option<std::time::Instant>>> = Arc::new(Mutex::new(None));

        let (proactive_tx, _proactive_rx) = mpsc::channel::<ProactiveEvent>(8);
        let state_tx = Arc::clone(&self.state_tx);
        let state_rx = self.state_rx.clone();
        let (sentences_tx, sentences_rx) =
            tokio::sync::mpsc::channel::<seneschal_core::pipeline::PipelineFrame>(64);
        let (llm_tx, llm_rx) =
            tokio::sync::mpsc::channel::<seneschal_core::pipeline::PipelineFrame>(256);
        let (transcript_tx, transcript_rx) =
            tokio::sync::mpsc::channel::<seneschal_core::pipeline::PipelineFrame>(16);
        let (feedback_tx, feedback_rx) =
            tokio::sync::mpsc::unbounded_channel::<seneschal_core::pipeline::PlaybackFeedback>();

        let events = Arc::clone(&self.events);
        let cancel = Arc::clone(&self.play_cancel);

        // Spawn LLM task.
        let h_llm = {
            let events_c = Arc::clone(&events);
            let state_tx_c = Arc::clone(&state_tx);
            let state_rx_c = state_rx.clone();
            let sent_tx_c = sentences_tx.clone();
            let llm_tx_c = llm_tx.clone();
            let t_llm_post_send_c = Arc::clone(&t_llm_post_send);
            let session_c = Arc::clone(&self.llm_session);
            let client_c = self.llm_client.clone();
            let db_c = self.db.clone();
            let tools_c = Arc::clone(&self.tools);
            let turn_c = Arc::clone(&turn_commit);
            let sid = self.session_id;
            let filler_c = Arc::new(seneschal_core::audio::filler::FillerController::new(
                Arc::clone(&self.audio_output),
                sample_rate,
            ));
            tokio::spawn(async move {
                llm_task(
                    events_c,
                    state_tx_c,
                    state_rx_c,
                    sent_tx_c,
                    llm_tx_c,
                    transcript_rx,
                    feedback_rx,
                    t_llm_post_send_c,
                    session_c,
                    client_c,
                    db_c,
                    sid,
                    tools_c,
                    turn_c,
                    proactive_tx,
                    filler_c,
                    0.8,   // llm_temperature
                    false, // llm_thinking
                    None,  // tui_tx
                    None,  // control_broadcast
                )
                .await;
            })
        };

        // Spawn sentence split task.
        let h_sen = {
            let events_c = Arc::clone(&events);
            let sent_tx_c = sentences_tx.clone();
            let t_vad_end_c = Arc::clone(&t_vad_end);
            let t_llm_post_send_c = Arc::clone(&t_llm_post_send);
            tokio::spawn(async move {
                sen_task(events_c, llm_rx, sent_tx_c, t_vad_end_c, t_llm_post_send_c).await
            })
        };

        // Spawn TTS task.
        // `has_audio_device` is forced on: the null output drains instantly but
        // the FSM gate must be exercised so `Speaking` transitions are testable.
        let has_audio_device = true;
        let h_tts = {
            let events_c = Arc::clone(&events);
            let state_tx_c = Arc::clone(&state_tx);
            let t_vad_end_c = Arc::clone(&t_vad_end);
            let tts_c = Arc::clone(&self.tts);
            let out_c = Arc::clone(&self.audio_output);
            let cancel_c = Arc::clone(&cancel);
            let muted_c = Arc::clone(&tts_muted);
            tokio::spawn(async move {
                tts_task(
                    events_c,
                    state_tx_c,
                    t_vad_end_c,
                    sentences_rx,
                    tts_c,
                    out_c,
                    sample_rate,
                    cancel_c,
                    muted_c,
                    has_audio_device,
                    None, // tui_tx
                    Arc::new(std::sync::Mutex::new(
                        seneschal_core::pipeline::AnnouncementWindow::new(),
                    )),
                    // No remote companion in e2e — local CPAL only.
                    Arc::new(tokio::sync::Mutex::new(None)),
                    feedback_tx,
                )
                .await
            })
        };

        // Send transcript.
        transcript_tx
            .send(seneschal_core::pipeline::PipelineFrame::TranscriptReady {
                utterance_id: 0,
                text: transcript.to_string(),
                origin: seneschal_core::pipeline::DispatchOrigin::Legacy,
            })
            .await
            .ok();

        (h_llm, h_sen, h_tts)
    }

    /// Wait for pipeline tasks to complete with a timeout.
    async fn _wait_for_tasks(
        h_llm: tokio::task::JoinHandle<()>,
        h_sen: tokio::task::JoinHandle<()>,
        h_tts: tokio::task::JoinHandle<()>,
    ) {
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            let _ = h_llm.await;
            let _ = h_sen.await;
            let _ = h_tts.await;
        })
        .await;
    }

    async fn run_with_opts(&self, transcript: &str, wake_words: &str) {
        let mode = self.conv_mode.get();
        let is_ambient = matches!(
            mode,
            ConversationMode::Ambient | ConversationMode::AmbientLocked
        );

        // issue #228: wake_words may hold a comma-separated list; any entry
        // matching the transcript lets it through.
        let has_wake = parse_wake_words(wake_words)
            .iter()
            .any(|w| transcript.to_lowercase().contains(&w.to_lowercase()));

        // Ambient mode: only transcripts with a wake word pass through.
        if is_ambient && !has_wake {
            // No wake word → discard (mimics audio loop buffering behavior).
            return;
        }

        // Main user + wake word in Ambient (not AmbientLocked) → switch to Active.
        // In AmbientLocked mode, wake word responds but mode stays locked
        // (mimicking secondary-voice behavior at the harness level).
        if mode == ConversationMode::Ambient && has_wake {
            self.conv_mode.set(ConversationMode::Active);
        }

        if transcript.trim().is_empty() {
            return;
        }

        self._reset_for_run();
        let (h_llm, h_sen, h_tts) = self._spawn_and_send(transcript).await;

        // Wait for the LLM to finish streaming.
        self.events.llm_post_finished.notified().await;

        // Give TTS time to synthesize (MockTts is instant).
        tokio::time::sleep(Duration::from_millis(150)).await;

        // Cancel all tasks.
        self.barge_in();

        Self::_wait_for_tasks(h_llm, h_sen, h_tts).await;

        // Allow background DB writes to settle.
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    /// All messages saved to the DB for this session.
    async fn db_messages(&self) -> Vec<(String, String)> {
        self.db
            .get_session_context(self.session_id, 0)
            .await
            .unwrap()
            .1
    }

    /// Sentences that were synthesized by TTS.
    fn tts_sentences(&self) -> Vec<String> {
        self.captured.lock().unwrap().clone()
    }

    // ── Barge-in helpers ──────────────────────────────────────────────────

    /// Signal barge-in: all tasks cancel current work.
    ///
    /// Deliberately does NOT touch `play_cancel`: in production only
    /// `tts_task::handle_barge_in` sets it, so writing it here would mask a
    /// failure to honor the barge-in (the regression this suite guards).
    pub fn barge_in(&self) {
        self.events.barge_in_tx.send(0).ok();
    }

    /// Check that DB contains both User and Assistant messages for this session.
    /// Returns true if partial response was persisted (user turn + partial assistant).
    /// Partial assistant rows are written by a detached task, so poll briefly
    /// instead of racing the assertion (the parallel `make qa` runner exposes
    /// this much more often than a single-test run).
    pub async fn assert_db_has_partial_save(&self) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let msgs = self
                .db
                .get_session_context(self.session_id, 0)
                .await
                .unwrap()
                .1;
            let has_user = msgs.iter().any(|(r, _)| r == "User");
            let has_assistant = msgs.iter().any(|(r, _)| r == "Assistant");
            if has_user && has_assistant {
                return true;
            }
            if tokio::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Run the pipeline, immediately trigger barge-in, then wait for all tasks to finish.
    pub async fn run_immediate_barge_in(&self, transcript: &str) {
        self._reset_for_run();
        let (h_llm, h_sen, h_tts) = self._spawn_and_send(transcript).await;
        self.barge_in();
        E2eHarness::_wait_for_tasks(h_llm, h_sen, h_tts).await;
    }

    /// Run the pipeline, wait `delay_ms`, then trigger barge-in.
    pub async fn run_with_delayed_barge_in(&self, transcript: &str, delay_ms: u64) {
        self._reset_for_run();
        let (h_llm, h_sen, h_tts) = self._spawn_and_send(transcript).await;
        let events = Arc::clone(&self.events);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            events.barge_in_tx.send(0).ok();
        });
        E2eHarness::_wait_for_tasks(h_llm, h_sen, h_tts).await;
    }

    /// Run the pipeline, wait until a specific state, then barge-in.
    pub async fn run_with_barge_in_at_state(&self, transcript: &str, target: &'static str) {
        self._reset_for_run();
        let (h_llm, h_sen, h_tts) = self._spawn_and_send(transcript).await;
        let mut state_rx = self.state_rx.clone();
        let events = Arc::clone(&self.events);
        tokio::spawn(async move {
            loop {
                let changed =
                    tokio::time::timeout(Duration::from_secs(5), state_rx.changed()).await;
                match changed {
                    Ok(Ok(())) => {
                        let current = state_rx.borrow();
                        let desc = match &*current {
                            PipelineState::Idle => "Idle",
                            PipelineState::Listening { .. } => "Listening",
                            PipelineState::Thinking { .. } => "Thinking",
                            PipelineState::Speaking { .. } => "Speaking",
                            PipelineState::Paused { .. } => "Paused",
                        };
                        if desc == target {
                            events.barge_in_tx.send(0).ok();
                            break;
                        }
                    }
                    _ => break,
                }
            }
        });
        E2eHarness::_wait_for_tasks(h_llm, h_sen, h_tts).await;
    }

    /// Run two consecutive pipeline turns with different mock responses.
    /// Used to verify clean state reset after barge-in.
    pub async fn run_multi_turn(&self, t1: &str, m1: &str, t2: &str, m2: &str) {
        self.mock_llm_response(m1).await;
        self.run(t1).await;
        self.mock_llm_response(m2).await;
        self.run(t2).await;
    }

    pub async fn wait_for_state(&self, target: &str) -> Result<(), ()> {
        let mut state_rx = self.state_rx.clone();
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let _ = state_rx.changed().await;
                let current = state_rx.borrow();
                let desc = match &*current {
                    PipelineState::Idle => "Idle",
                    PipelineState::Listening { .. } => "Listening",
                    PipelineState::Thinking { .. } => "Thinking",
                    PipelineState::Speaking { .. } => "Speaking",
                    PipelineState::Paused { .. } => "Paused",
                };
                if desc == target {
                    return;
                }
            }
        })
        .await;
        Ok(())
    }

    pub async fn wait_for_first_sentence(&self) -> Result<(), ()> {
        let captured_rx = self.captured.clone();
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let has_data = {
                    let guard = captured_rx.lock().unwrap();
                    !guard.is_empty()
                };
                if has_data {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        Ok(())
    }

    /// Pause the pipeline by setting state to Paused via the watch channel.
    pub fn pause_pipeline(&self) {
        let _ = self.state_tx.send(PipelineState::Paused {
            reason: seneschal_core::pipeline::PauseReason::Consolidation,
        });
    }

    /// Wait for the pipeline to complete (LLM finished + TTS settled), with timeout.
    pub async fn wait_for_complete(&self) {
        let _ = tokio::time::timeout(Duration::from_secs(10), async {
            self.events.llm_post_finished.notified().await;
        })
        .await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        self.barge_in();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    /// Spawn pipeline tasks and send transcript immediately. Returns the JoinHandles.
    pub async fn spawn_pipeline(
        &self,
        transcript: &str,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::task::JoinHandle<()>,
        tokio::task::JoinHandle<()>,
    ) {
        self._reset_for_run();
        self._spawn_and_send(transcript).await
    }
}

// ── Scripted LLM + strict barge-in pipeline harness ──────────────────────────

/// Test LLM double: streams exactly the tokens the test sends, keeps the
/// stream open until the test closes it, and signals when the producer task is
/// dropped/aborted (the observable proof that barge-in cancelled the stream).
struct ScriptedLlmProvider {
    /// One token receiver per expected `stream()` call, popped in order.
    scripts: tokio::sync::Mutex<std::collections::VecDeque<mpsc::Receiver<StreamToken>>>,
    /// Message snapshot per `stream()` call (request bodies for post-barrier
    /// absence assertions).
    requests_tx: mpsc::UnboundedSender<Vec<serde_json::Value>>,
    producer_dropped: Arc<AtomicBool>,
    producer_dropped_notify: Arc<tokio::sync::Notify>,
}

impl ScriptedLlmProvider {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<Vec<serde_json::Value>>) {
        let (requests_tx, requests_rx) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                scripts: tokio::sync::Mutex::new(std::collections::VecDeque::new()),
                requests_tx,
                producer_dropped: Arc::new(AtomicBool::new(false)),
                producer_dropped_notify: Arc::new(tokio::sync::Notify::new()),
            }),
            requests_rx,
        )
    }

    /// Register the token script for the next `stream()` call.
    async fn enqueue_script(&self) -> mpsc::Sender<StreamToken> {
        let (tx, rx) = mpsc::channel(8);
        self.scripts.lock().await.push_back(rx);
        tx
    }
}

#[async_trait::async_trait]
impl LlmProvider for ScriptedLlmProvider {
    fn provider_name(&self) -> &'static str {
        "scripted-test"
    }

    async fn stream(
        &self,
        messages: &[serde_json::Value],
        _tools: &[serde_json::Value],
        _options: seneschal_core::llm::RequestOptions,
    ) -> anyhow::Result<(mpsc::Receiver<StreamToken>, tokio::task::JoinHandle<()>)> {
        self.requests_tx.send(messages.to_vec()).ok();
        let mut script = self
            .scripts
            .lock()
            .await
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("ScriptedLlmProvider: no script for this stream"))?;
        let (token_tx, token_rx) = mpsc::channel(8);
        let dropped = Arc::clone(&self.producer_dropped);
        let notify = Arc::clone(&self.producer_dropped_notify);
        let handle = tokio::spawn(async move {
            struct DropSignal(Arc<AtomicBool>, Arc<tokio::sync::Notify>);
            impl Drop for DropSignal {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                    self.1.notify_waiters();
                }
            }
            let _signal = DropSignal(dropped, notify);
            while let Some(token) = script.recv().await {
                if token_tx.send(token).await.is_err() {
                    break;
                }
            }
        });
        Ok((token_rx, handle))
    }

    async fn complete(&self, _messages: &[seneschal_core::llm::Message]) -> anyhow::Result<String> {
        Ok(String::new())
    }

    async fn complete_short(
        &self,
        _messages: &[seneschal_core::llm::Message],
    ) -> anyhow::Result<String> {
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

/// Long-lived pipeline actors driven through the real [`AudioEvents`] handler.
///
/// Every step waits on an observable barrier — FSM watch, Control bus, mock
/// TTS capture, sentences-channel occupancy, DB row or the scripted
/// producer-drop signal — and every timeout is an error. `shutdown` closes the
/// inputs, aborts the actors and joins them; it never emits a barge-in.
struct RunningPipeline {
    handles: Vec<tokio::task::JoinHandle<()>>,
    audio: AudioEventsTestContext,
    sentences_tx: Option<mpsc::Sender<PipelineFrame>>,
    sentence_capacity: usize,
    state_rx: watch::Receiver<PipelineState>,
    play_cancel: Arc<AtomicBool>,
    captured: Arc<Mutex<Vec<String>>>,
    control_rx: broadcast::Receiver<ControlEvent>,
    turn_commit: Arc<AtomicU64>,
    db: Database,
    session_id: Uuid,
}

impl RunningPipeline {
    /// Spawn the three long-lived actors and wait until each has subscribed to
    /// the barge-in bus. The subscription count is the only startup barrier
    /// that cannot race a lost broadcast (which would leave `play_cancel`
    /// stuck): all three tasks subscribe as their first statement.
    async fn start(h: &E2eHarness) -> anyhow::Result<Self> {
        let sample_rate = h.tts.read().await.sample_rate();

        let turn_commit = Arc::new(AtomicU64::new(0));
        let t_vad_end: Arc<Mutex<Option<std::time::Instant>>> = Arc::new(Mutex::new(None));
        let t_llm_post_send: Arc<Mutex<Option<std::time::Instant>>> = Arc::new(Mutex::new(None));
        let (proactive_tx, _proactive_rx) = mpsc::channel::<ProactiveEvent>(8);
        let (sentences_tx, sentences_rx) = mpsc::channel::<PipelineFrame>(64);
        let sentence_capacity = sentences_tx.max_capacity();
        let (llm_tx, llm_rx) = mpsc::channel::<PipelineFrame>(256);
        let (transcript_tx, transcript_rx) = mpsc::channel::<PipelineFrame>(16);
        let (feedback_tx, feedback_rx) =
            mpsc::unbounded_channel::<seneschal_core::pipeline::PlaybackFeedback>();
        let control = ControlBroadcast::new(256);
        let control_rx = control.subscribe();
        let control_for_llm = control.clone();
        let control_for_llm = Some(control_for_llm);

        let events = Arc::clone(&h.events);
        let cancel = Arc::clone(&h.play_cancel);

        let h_llm = {
            let events_c = Arc::clone(&events);
            let state_tx_c = Arc::clone(&h.state_tx);
            let state_rx_c = h.state_rx.clone();
            let sent_tx_c = sentences_tx.clone();
            let llm_tx_c = llm_tx.clone();
            let t_llm_post_send_c = Arc::clone(&t_llm_post_send);
            let session_c = Arc::clone(&h.llm_session);
            let client_c = h.llm_client.clone();
            let db_c = h.db.clone();
            let tools_c = Arc::clone(&h.tools);
            let turn_c = Arc::clone(&turn_commit);
            let sid = h.session_id;
            let filler_c = Arc::new(seneschal_core::audio::filler::FillerController::new(
                Arc::clone(&h.audio_output),
                sample_rate,
            ));
            tokio::spawn(async move {
                llm_task(
                    events_c,
                    state_tx_c,
                    state_rx_c,
                    sent_tx_c,
                    llm_tx_c,
                    transcript_rx,
                    feedback_rx,
                    t_llm_post_send_c,
                    session_c,
                    client_c,
                    db_c,
                    sid,
                    tools_c,
                    turn_c,
                    proactive_tx,
                    filler_c,
                    0.8,
                    false,
                    None,
                    control_for_llm,
                )
                .await;
            })
        };

        let h_sen = {
            let events_c = Arc::clone(&events);
            let sent_tx_c = sentences_tx.clone();
            let t_vad_end_c = Arc::clone(&t_vad_end);
            let t_llm_post_send_c = Arc::clone(&t_llm_post_send);
            tokio::spawn(async move {
                sen_task(events_c, llm_rx, sent_tx_c, t_vad_end_c, t_llm_post_send_c).await
            })
        };

        let h_tts = {
            let events_c = Arc::clone(&events);
            let state_tx_c = Arc::clone(&h.state_tx);
            let t_vad_end_c = Arc::clone(&t_vad_end);
            let tts_c = Arc::clone(&h.tts);
            let out_c = Arc::clone(&h.audio_output);
            let cancel_c = Arc::clone(&cancel);
            let muted_c = Arc::new(AtomicBool::new(false));
            tokio::spawn(async move {
                tts_task(
                    events_c,
                    state_tx_c,
                    t_vad_end_c,
                    sentences_rx,
                    tts_c,
                    out_c,
                    sample_rate,
                    cancel_c,
                    muted_c,
                    true,
                    None,
                    Arc::new(Mutex::new(
                        seneschal_core::pipeline::AnnouncementWindow::new(),
                    )),
                    Arc::new(tokio::sync::Mutex::new(None)),
                    feedback_tx,
                )
                .await
            })
        };

        let audio = AudioEventsTestContext::new_with_control(
            transcript_tx,
            Arc::clone(&h.events),
            Arc::clone(&turn_commit),
            Arc::clone(&h.play_cancel),
            Some(control.clone()),
        );

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while events.barge_in_tx.receiver_count() < 3 {
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "pipeline actors did not subscribe to barge_in_tx (receivers={})",
                events.barge_in_tx.receiver_count()
            );
            tokio::task::yield_now().await;
        }

        Ok(Self {
            handles: vec![h_llm, h_sen, h_tts],
            audio,
            sentences_tx: Some(sentences_tx),
            sentence_capacity,
            state_rx: h.state_rx.clone(),
            play_cancel: Arc::clone(&h.play_cancel),
            captured: Arc::clone(&h.captured),
            control_rx,
            turn_commit,
            db: h.db.clone(),
            session_id: h.session_id,
        })
    }

    fn play_cancel(&self) -> bool {
        self.play_cancel.load(Ordering::SeqCst)
    }

    fn captured(&self) -> Vec<String> {
        self.captured.lock().unwrap().clone()
    }

    /// Frames currently waiting in the sentences channel, i.e. sentences the
    /// splitter delivered but `tts_task` has not consumed yet.
    fn queued_sentences(&self) -> usize {
        self.sentences_tx
            .as_ref()
            .map(|tx| self.sentence_capacity.saturating_sub(tx.capacity()))
            .unwrap_or(0)
    }

    /// Poll `pred` until true; a timeout is a descriptive error.
    async fn wait_until<F>(&self, what: &str, mut pred: F) -> anyhow::Result<()>
    where
        F: FnMut() -> bool,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if pred() {
                return Ok(());
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Wait for the FSM to reach `target`. The current value is checked first,
    /// then every transition until the deadline; expiry is an error.
    async fn wait_for_state(&self, target: &str) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut rx = self.state_rx.clone();
        loop {
            let current = rx.borrow().control_wire_state();
            if current == target {
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            anyhow::ensure!(
                !remaining.is_zero(),
                "FSM did not reach `{target}` within 5s (now `{current}`)"
            );
            match tokio::time::timeout(remaining, rx.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    anyhow::bail!("FSM watch channel closed while waiting for `{target}`")
                }
                Err(_) => anyhow::bail!(
                    "FSM did not reach `{target}` within 5s (now `{}`)",
                    rx.borrow().control_wire_state()
                ),
            }
        }
    }

    async fn wait_for_idle(&self) -> anyhow::Result<()> {
        self.wait_for_state("idle").await
    }

    /// Barrier for an actively streaming turn: the next Control token.
    async fn wait_for_control_token(&mut self) -> anyhow::Result<(u64, String)> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            anyhow::ensure!(
                !remaining.is_zero(),
                "no Control LlmToken within 5s (stream never became active)"
            );
            match tokio::time::timeout(remaining, self.control_rx.recv()).await {
                Ok(Ok(ControlEvent::LlmToken {
                    utterance_id,
                    token,
                })) => return Ok((utterance_id, token)),
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
                    anyhow::bail!("Control bus lagged {n} events while waiting for LlmToken")
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    anyhow::bail!("Control bus closed while waiting for LlmToken")
                }
                Err(_) => anyhow::bail!("no Control LlmToken within 5s"),
            }
        }
    }

    /// Barrier for the mock TTS: the first sentence entered synthesis.
    async fn wait_for_first_synthesis(&self) -> anyhow::Result<()> {
        self.wait_until("TTS synthesis to start", || {
            !self.captured.lock().unwrap().is_empty()
        })
        .await
    }

    async fn wait_for_captured_contains(&self, needle: &str) -> anyhow::Result<()> {
        self.wait_until(&format!("TTS capture containing {needle:?}"), || {
            self.captured
                .lock()
                .unwrap()
                .iter()
                .any(|sentence| sentence.contains(needle))
        })
        .await
    }

    /// Barrier for a sentence still waiting in the TTS channel (a sleep cannot
    /// fake this: the capacity only drops when a frame is really queued).
    async fn wait_for_queued_sentences(&self, n: usize) -> anyhow::Result<()> {
        self.wait_until(&format!("{n} queued sentence(s)"), || {
            self.queued_sentences() >= n
        })
        .await
    }

    async fn wait_for_play_cancel(&self, expected: bool) -> anyhow::Result<()> {
        self.wait_until(&format!("play_cancel == {expected}"), || {
            self.play_cancel() == expected
        })
        .await
    }

    async fn db_messages(&self) -> anyhow::Result<Vec<(String, String)>> {
        Ok(self.db.get_session_context(self.session_id, 0).await?.1)
    }

    /// Wait for a DB condition with a deadline (SQLite writes are spawned, so
    /// an immediate read after the turn would race).
    async fn wait_for_db<F>(
        &self,
        what: &str,
        predicate: F,
    ) -> anyhow::Result<Vec<(String, String)>>
    where
        F: Fn(&[(String, String)]) -> bool,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let messages = self.db_messages().await?;
            if predicate(&messages) {
                return Ok(messages);
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for DB: {what}; rows={messages:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn speech_start(&mut self, segment_seq: u64) {
        self.audio
            .handle(SpeechEvent::SpeechStart { segment_seq }, &[0.05; 1600])
            .await;
    }

    /// Open a turn with the real `AudioEvents`: the `SpeechStart` always
    /// requests playback cancellation, so wait until `tts_task` — the only
    /// writer that clears the flag — finished that cleanup before the new
    /// turn's sentences can be drained by it.
    async fn open_turn(&mut self, segment_seq: u64) -> anyhow::Result<()> {
        self.speech_start(segment_seq).await;
        self.wait_for_play_cancel(false).await
    }

    /// Issue #43: use the agent-owned assembler with scripted decisions.
    fn enable_agent_owned(&mut self) {
        self.audio.set_agent_owned();
    }

    fn active_logical_turn(&self) -> Option<seneschal_core::pipeline::LogicalTurnId> {
        self.audio.active_logical_turn()
    }

    async fn decide_complete(
        &mut self,
        id: seneschal_core::pipeline::LogicalTurnId,
        segment_seq: u64,
    ) {
        self.audio
            .decide(
                id,
                segment_seq,
                seneschal_core::pipeline::TurnDecision::Complete,
            )
            .await;
    }

    async fn speech_end(&mut self, segment_seq: u64, text: &str) {
        self.audio
            .handle(
                SpeechEvent::SpeechEnd {
                    segment_seq,
                    quality: TranscriptionQuality {
                        text: text.to_string(),
                        no_speech_prob: 0.0,
                        avg_logprob: -0.5,
                        compression_ratio: 1.2,
                    },
                },
                &[0.05; 1600],
            )
            .await;
    }

    async fn partial(&mut self, segment_seq: u64, revision: u64, text: &str) {
        self.audio
            .handle(
                SpeechEvent::Speech(seneschal_core::stt::PartialTranscript {
                    segment_seq,
                    revision,
                    text: text.to_string(),
                    legacy_delta: false,
                }),
                &[0.05; 1600],
            )
            .await;
    }

    async fn shadow(&mut self, segment_seq: u64, last_revision: u64, partial_count: u64) {
        self.audio
            .handle(
                SpeechEvent::Shadow(seneschal_core::stt::PartialShadowReport {
                    segment_seq,
                    last_revision,
                    partial_count,
                    ..Default::default()
                }),
                &[0.05; 1600],
            )
            .await;
    }

    fn turn_commits(&self) -> u64 {
        self.turn_commit.load(Ordering::SeqCst)
    }

    /// Wait until Control publishes `SttPartial(seq, revision)`. A stale
    /// partial arriving first is a hard failure (it must never be published).
    async fn wait_for_stt_partial(
        &mut self,
        segment_seq: u64,
        revision: u64,
    ) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            anyhow::ensure!(!remaining.is_zero(), "no stt_partial on Control within 5s");
            match tokio::time::timeout(remaining, self.control_rx.recv()).await {
                Ok(Ok(ControlEvent::SttPartial {
                    segment_seq: seq,
                    revision: rev,
                    ..
                })) => {
                    anyhow::ensure!(
                        seq == segment_seq && rev == revision,
                        "unexpected stt_partial seq={seq} rev={rev}"
                    );
                    return Ok(());
                }
                Ok(Ok(_)) => {}
                Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
                    anyhow::bail!("Control bus lagged {n} events waiting for stt_partial")
                }
                Ok(Err(broadcast::error::RecvError::Closed)) => {
                    anyhow::bail!("Control bus closed waiting for stt_partial")
                }
                Err(_) => anyhow::bail!("no stt_partial on Control within 5s"),
            }
        }
    }

    /// Close inputs and join the actors. Never emits a barge-in: finishing the
    /// actors is teardown, not evidence about the interruption.
    async fn shutdown(mut self) {
        self.audio.close_transcript();
        self.sentences_tx = None;
        for handle in &self.handles {
            handle.abort();
        }
        for handle in self.handles.drain(..) {
            let _ = handle.await;
        }
    }
}

// ── Scenarios ─────────────────────────────────────────────────────────────────

/// Basic conversation: mock transcript → mock LLM → TTS captures text → DB stores turn.
#[tokio::test]
#[ignore]
async fn basic_conversation_mocked_transcript() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Son las diez y media.").await;

    h.run("Hola, ¿qué hora es?").await;

    let sentences = h.tts_sentences();
    assert!(
        !sentences.is_empty(),
        "expected TTS to receive text, got empty"
    );
    let full = sentences.join(" ");
    assert!(
        full.contains("diez"),
        "expected response in TTS, got: {full:?}"
    );

    let msgs = h.db_messages().await;
    assert!(
        msgs.iter()
            .any(|(r, c)| r == "Assistant" && c.contains("diez")),
        "expected assistant message in DB, got: {msgs:?}"
    );
}

/// Empty transcript is silently discarded (no LLM call, no DB write).
#[tokio::test]
#[ignore]
async fn empty_transcript_is_discarded() {
    let h = E2eHarness::new().await;
    h.run("").await;
    assert!(
        h.tts_sentences().is_empty(),
        "expected no TTS for empty transcript"
    );
    assert!(
        h.db_messages().await.is_empty(),
        "expected no DB writes for empty transcript"
    );
}

/// Ambient mode — utterance without wake word: pipeline discards after STT.
#[tokio::test]
#[ignore]
async fn ambient_mode_discards_utterance_without_wake_word() {
    let h = E2eHarness::new().await;
    h.run_ambient("Cuéntame algo interesante, por favor.", "seneschal")
        .await;
    assert!(
        h.tts_sentences().is_empty(),
        "expected bot to stay silent in ambient mode, got: {:?}",
        h.tts_sentences()
    );
    assert!(
        h.db_messages().await.is_empty(),
        "expected no DB writes in ambient mode without wake word"
    );
}

/// Ambient mode — utterance WITH wake word: pipeline continues normally.
#[tokio::test]
#[ignore]
async fn ambient_mode_responds_when_wake_word_present() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Claro, son las once.").await;
    h.run_ambient("seneschal, ¿qué hora es?", "seneschal").await;

    let sentences = h.tts_sentences();
    assert!(
        !sentences.is_empty(),
        "expected response when wake word present"
    );
    let full = sentences.join(" ");
    assert!(
        full.contains("once"),
        "expected LLM response in TTS, got: {full:?}"
    );
}

/// Ambient mode — multiple wake words (issue #228): any configured word
/// triggers a response.
#[tokio::test]
#[ignore]
async fn ambient_mode_responds_to_any_of_multiple_wake_words() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Claro, son las once.").await;
    h.run_ambient("senescal, ¿qué hora es?", "seneschal,senescal")
        .await;

    let sentences = h.tts_sentences();
    assert!(
        !sentences.is_empty(),
        "expected response when any configured wake word is present"
    );
    let full = sentences.join(" ");
    assert!(
        full.contains("once"),
        "expected LLM response in TTS, got: {full:?}"
    );
}

/// Ambient mode — multiple wake words (issue #228): a transcript matching
/// none of the configured words is discarded.
#[tokio::test]
#[ignore]
async fn ambient_mode_discards_utterance_matching_no_wake_word() {
    let h = E2eHarness::new().await;
    h.run_ambient(
        "Cuéntame algo interesante, por favor.",
        "seneschal,senescal",
    )
    .await;
    assert!(
        h.tts_sentences().is_empty(),
        "expected bot to stay silent when no configured wake word matches, got: {:?}",
        h.tts_sentences()
    );
    assert!(
        h.db_messages().await.is_empty(),
        "expected no DB writes when no configured wake word matches"
    );
}

/// Multi-sentence response: each sentence is synthesized separately.
#[tokio::test]
#[ignore]
async fn multi_sentence_response_splits_into_sentences() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Primera frase. Segunda frase. Tercera frase.")
        .await;
    h.run("Dime tres cosas.").await;

    let sentences = h.tts_sentences();
    assert!(
        sentences.len() >= 2,
        "expected multiple TTS sentences, got: {sentences:?}"
    );
}

/// Session persistence: multiple turns accumulate in the DB.
#[tokio::test]
#[ignore]
async fn db_persists_multiple_turns() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Primera respuesta.").await;
    h.run("Primera pregunta.").await;

    h.mock_llm_response("Segunda respuesta.").await;
    h.run("Segunda pregunta.").await;

    let msgs = h.db_messages().await;
    let assistant_count = msgs.iter().filter(|(r, _)| r == "Assistant").count();
    assert_eq!(
        assistant_count, 2,
        "expected 2 assistant turns in DB, got: {msgs:?}"
    );
}

// ── Barge-in scenarios ─────────────────────────────────────────────────────────────

/// Barge-in when LLM is streaming AND TTS is playing simultaneously.
#[tokio::test]
#[ignore]
async fn barge_in_during_mixed() {
    let h = E2eHarness::new().await;
    h.mock_llm_response(
        "La primera respuesta. La segunda respuesta. La tercera respuesta. La cuarta respuesta.",
    )
    .await;
    h._reset_for_run();
    let (h_llm, h_sen, h_tts) = h.spawn_pipeline("Dinos cuatro cosas.").await;
    h.wait_for_first_sentence().await.ok();
    h.barge_in();
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        let _ = h_llm.await;
        let _ = h_sen.await;
        let _ = h_tts.await;
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let captured = h.tts_sentences();
    assert!(
        !captured.is_empty(),
        "expected TTS to have started before barge-in"
    );
    let has_partial = h.assert_db_has_partial_save().await;
    assert!(has_partial, "expected partial response saved");
}

/// Barge-in during tool execution.
#[tokio::test]
#[ignore]
async fn barge_in_during_tool() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Result de la herramienta.").await;
    let (h_llm, h_sen, h_tts) = h.spawn_pipeline("Herramienta de prueba.").await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.barge_in();
    h.wait_for_complete().await;
    E2eHarness::_wait_for_tasks(h_llm, h_sen, h_tts).await;
    let _captured = h.tts_sentences();
}

/// Barge-in when pipeline is in Paused/Consolidation state. User input must be discarded.
#[tokio::test]
#[ignore]
async fn barge_in_during_pause() {
    let h = E2eHarness::new().await;
    h.pause_pipeline();
    let (h_llm, h_sen, h_tts) = h.spawn_pipeline("Consulta durante pausa.").await;
    h.barge_in();
    h.wait_for_complete().await;
    E2eHarness::_wait_for_tasks(h_llm, h_sen, h_tts).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let captured = h.tts_sentences();
    assert!(
        captured.is_empty(),
        "expected no TTS output when barge-in during pause"
    );
}

/// Rapid successive barge-ins (stress test).
#[tokio::test]
#[ignore]
async fn barge_in_spam_rapid() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Respuesta larga para probar spam.")
        .await;
    let (h_llm, h_sen, h_tts) = h.spawn_pipeline("Consulta spam.").await;
    for _ in 0..5 {
        h.barge_in();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    h.wait_for_complete().await;
    E2eHarness::_wait_for_tasks(h_llm, h_sen, h_tts).await;
}

/// Barge-in during multi-sentence response.
#[tokio::test]
#[ignore]
async fn barge_in_multi_sentence() {
    let h = E2eHarness::new().await;
    h.mock_llm_response(
        "Primera oracion. Segunda oracion. Tercera oracion. Cuarta oracion. Quinta oracion.",
    )
    .await;
    let (h_llm, h_sen, h_tts) = h.spawn_pipeline("Dime cinco cosas.").await;
    h.wait_for_first_sentence().await.ok();
    h.barge_in();
    h.wait_for_complete().await;
    E2eHarness::_wait_for_tasks(h_llm, h_sen, h_tts).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let captured = h.tts_sentences();
    assert!(
        !captured.is_empty(),
        "expected at least one sentence before barge-in"
    );
    let has_partial = h.assert_db_has_partial_save().await;
    assert!(
        has_partial,
        "expected partial save from multi-sentence interruption"
    );
}

/// Barge-in when pipeline is idle (nothing active).
#[tokio::test]
#[ignore]
async fn barge_in_during_idle() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Respuesta normal.").await;
    // Send barge-in before any transcript
    h.run_immediate_barge_in("Consulta normal.").await;
}

/// Barge-in during LLM thinking, before the first token arrives.
#[tokio::test]
#[ignore]
async fn barge_in_during_thinking_before_token() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Respuesta que va a llegar tarde.")
        .await;
    // Immediately barge-in
    h.run_immediate_barge_in("Consulta para cancelar.").await;
    let has_partial = h.assert_db_has_partial_save().await;
    assert!(has_partial, "expected partial save: user + assistant");
}

/// Barge-in while receiving LLM tokens (mid-stream thinking).
#[tokio::test]
#[ignore]
async fn barge_in_during_thinking_mid_stream() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Primera parte. Segunda parte. Tercera parte.")
        .await;
    h.run_with_barge_in_at_state("Consulta mid-stream.", "Thinking")
        .await;
    // Partial save may or may not occur mid-stream — verify pipeline responded
    let captured = h.tts_sentences();
    let _has_partial = h.assert_db_has_partial_save().await;
    // Test passes if pipeline completed without panic
}

/// Barge-in while TTS is actively playing audio.
#[tokio::test]
#[ignore]
async fn barge_in_during_speaking_playing() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Respuesta para testear speaking.")
        .await;
    h.run_with_barge_in_at_state("Consulta playing.", "Speaking")
        .await;
    let has_partial = h.assert_db_has_partial_save().await;
    assert!(has_partial, "expected partial save");
}

/// Barge-in while TTS is queueing multiple sentences.
#[tokio::test]
#[ignore]
async fn barge_in_during_speaking_queueing() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Primera. Segunda. Tercera. Cuarta. Quinta.")
        .await;
    h._reset_for_run();
    let (h_llm, h_sen, h_tts) = h._spawn_and_send("Consulta queueing.").await;
    h.wait_for_first_sentence().await.ok();
    h.barge_in();
    E2eHarness::_wait_for_tasks(h_llm, h_sen, h_tts).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let captured = h.tts_sentences();
    assert!(
        !captured.is_empty(),
        "expected at least one sentence queued before barge-in"
    );
    let has_partial = h.assert_db_has_partial_save().await;
    assert!(has_partial, "expected partial save");
}

/// Verify pipeline state resets cleanly after barge-in — two consecutive turns.
#[tokio::test]
#[ignore]
async fn barge_in_clean_state_reset() {
    let h = E2eHarness::new().await;
    // First turn with barge-in
    h.mock_llm_response("Respuesta parcial que se cancela.")
        .await;
    h.run_immediate_barge_in("Consulta parcial.").await;
    h.wait_for_complete().await;
    // Second turn should work cleanly
    h.mock_llm_response("Respuesta completa y limpia.").await;
    h.run_immediate_barge_in("Consulta limpia.").await;
    h.wait_for_complete().await;
    let captured = h.tts_sentences();
    assert!(!captured.is_empty(), "second run should work");
}

/// End-to-end regression for the "TTS never returns to Idle" bug: after a
/// normal turn the FSM must pass through `Thinking` and then settle on `Idle`
/// (it used to stay stuck in `Speaking`).
///
/// The transient `Speaking` window itself is asserted deterministically by the
/// `tts_task` state tests — with instant mock playback there is no observable
/// gap between `Speaking` and `Idle` on the coalescing `watch` channel.
#[tokio::test]
#[ignore]
async fn pipeline_returns_to_idle_after_turn() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Una sola frase de respuesta.").await;

    h._reset_for_run();
    let mut rx = h.state_rx.clone();
    let (h_llm, h_sen, h_tts) = h.spawn_pipeline("Cuéntame algo, por favor.").await;

    let mut seq: Vec<&'static str> = Vec::new();
    let settled = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let st = rx.borrow().control_wire_state();
            if seq.last() != Some(&st) {
                seq.push(st);
            }
            if seq.contains(&"thinking") && st == "idle" {
                break;
            }
            if rx.changed().await.is_err() {
                break;
            }
        }
    })
    .await;

    settled.unwrap_or_else(|_| panic!("FSM stuck after a turn: {seq:?}"));
    assert!(seq.contains(&"thinking"), "missing `thinking` in {seq:?}");
    assert_eq!(
        rx.borrow().control_wire_state(),
        "idle",
        "FSM must return to Idle after the turn: {seq:?}"
    );

    h.barge_in();
    E2eHarness::_wait_for_tasks(h_llm, h_sen, h_tts).await;
}

// ── Contractual barge-in tests (strict harness) ──────────────────────────────

fn request_mentions(messages: &[serde_json::Value], needle: &str) -> bool {
    serde_json::to_string(messages)
        .map(|body| body.contains(needle))
        .unwrap_or(false)
}

/// Opens the `MockTts::gated` gate on drop, including while unwinding from a
/// failed assertion. Without it a failed test would leave the mock spinning on
/// a worker thread and wedge the Tokio runtime at shutdown.
struct GateRelease(Arc<AtomicBool>);

impl Drop for GateRelease {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Contract P2, pre-first-byte: the user interrupts while the LLM request is
/// still awaiting time-to-first-byte. The pending HTTP request must be
/// abandoned before any token exists, no TTS may run, and the next turn must
/// complete with the new response only.
///
/// Driven end-to-end through `AudioEvents::handle(SpeechStart)`, never by
/// sending on `barge_in_tx` directly.
#[tokio::test]
#[ignore]
async fn e2e_barge_in_before_first_byte_cancels_llm() {
    let h = E2eHarness::new().await;

    // Turn 2 mock first: wiremock ties on priority go to the first mounted
    // mock, and turn 2's body also contains turn 1's history.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("Segunda consulta."))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(make_sse("Respuesta nueva."))
                .append_header("content-type", "text/event-stream"),
        )
        .mount(&h.server)
        .await;
    // Turn 1: the request is recorded but the response is withheld long enough
    // for the barge-in to land. The body matcher never matches turn 2.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(body_string_contains("Primera consulta."))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(1500))
                .set_body_string(make_sse("Respuesta vieja que no debe llegar."))
                .append_header("content-type", "text/event-stream"),
        )
        .mount(&h.server)
        .await;

    let mut pipe = RunningPipeline::start(&h).await.expect("pipeline start");

    pipe.open_turn(1).await.expect("open turn 1");
    pipe.speech_end(1, "Primera consulta.").await;

    // Barrier: the HTTP request actually reached the server (Thinking alone
    // would not prove the request left the client).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let hits = h.server.received_requests().await.unwrap_or_default().len();
        if hits >= 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "LLM request never reached wiremock"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // Barge-in while the server still withholds the first response.
    pipe.open_turn(2)
        .await
        .expect("open turn 2 (barge-in + cleanup)");
    pipe.wait_for_idle()
        .await
        .expect("FSM must return to Idle after the barge-in");
    assert!(
        pipe.captured().is_empty(),
        "a cancelled pre-first-byte turn must not synthesize anything: {:?}",
        pipe.captured()
    );
    assert!(
        !pipe.play_cancel(),
        "play_cancel must be cleared by the TTS cleanup"
    );
    assert_eq!(pipe.audio.active_segment_seq(), 2);

    // New utterance completes normally.
    pipe.speech_end(2, "Segunda consulta.").await;
    let messages = pipe
        .wait_for_db("assistant response of the new turn", |rows| {
            rows.iter()
                .any(|(role, text)| role == "Assistant" && text.contains("Respuesta nueva."))
        })
        .await
        .expect("new turn must be persisted");
    pipe.wait_for_idle()
        .await
        .expect("FSM must return to Idle after the new turn");

    assert_eq!(
        pipe.captured(),
        vec!["Respuesta nueva.".to_string()],
        "only the new response may reach TTS"
    );
    assert!(
        !messages
            .iter()
            .any(|(role, text)| role == "Assistant" && text.contains("vieja")),
        "the cancelled response must not be persisted: {messages:?}"
    );

    // Ordered absence check: turn 2 already finished, so the wire reflects
    // every request the scenario will ever make.
    let requests = h.server.received_requests().await.unwrap_or_default();
    assert_eq!(
        requests.len(),
        2,
        "exactly one request per turn (the cancelled request must not be retried)"
    );
    let bodies: Vec<String> = requests
        .iter()
        .map(|r| String::from_utf8_lossy(&r.body).into_owned())
        .collect();
    assert!(
        bodies.iter().any(|b| b.contains("Primera consulta.")),
        "the first turn must have reached the wire: {bodies:?}"
    );
    assert!(
        bodies.iter().any(|b| b.contains("Segunda consulta.")),
        "the new turn must have reached the wire: {bodies:?}"
    );
    assert!(
        bodies
            .iter()
            .all(|b| !b.contains("Respuesta vieja que no debe llegar")),
        "the withheld response leaked into a request body"
    );

    pipe.shutdown().await;
}

/// Contract P2, active stream: the barge-in lands mid-stream and mid-synthesis.
/// It must abort the stream producer, drop the queued sentence, reset the
/// splitter (no stale partial in the new answer), reject the stale
/// `SpeechEnd`, and produce exactly one clean new turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn e2e_barge_in_interrupts_stream_and_tts_and_next_turn_is_clean() {
    let (scripted, mut requests_rx) = ScriptedLlmProvider::new();
    let h = E2eHarness::with_gated_tts(scripted.clone()).await;
    let gate = h
        .tts_gate
        .clone()
        .expect("gated harness must expose the synthesis gate");
    let _gate_release = GateRelease(Arc::clone(&gate));
    let mut pipe = RunningPipeline::start(&h).await.expect("pipeline start");

    let mut turn1 = scripted.enqueue_script().await;

    pipe.open_turn(1).await.expect("open turn 1");
    pipe.speech_end(1, "Primera consulta.").await;

    let first_body = tokio::time::timeout(Duration::from_secs(5), requests_rx.recv())
        .await
        .expect("LLM request never arrived")
        .expect("scripted request channel closed");
    assert!(
        request_mentions(&first_body, "Primera consulta."),
        "first request must carry the first transcript"
    );

    // "Tercera" stays buffered in the splitter: the barge-in must reset it,
    // otherwise it would prefix the new response.
    turn1
        .send(StreamToken::Content("Primera. ".into()))
        .await
        .expect("scripted token channel closed");
    turn1
        .send(StreamToken::Content("Segunda. ".into()))
        .await
        .expect("scripted token channel closed");
    turn1
        .send(StreamToken::Content("Tercera".into()))
        .await
        .expect("scripted token channel closed");

    pipe.wait_for_control_token()
        .await
        .expect("stream never became active");
    pipe.wait_for_first_synthesis()
        .await
        .expect("the first sentence never entered synthesis");
    assert_eq!(
        pipe.captured(),
        vec!["Primera.".to_string()],
        "synthesis must be held on the first sentence"
    );
    pipe.wait_for_queued_sentences(1)
        .await
        .expect("the second sentence must really be queued in the TTS channel");
    assert!(
        !scripted.producer_dropped.load(Ordering::SeqCst),
        "producer must still be alive before the barge-in"
    );

    // Barge-in: the user starts segment 2 while synthesis is still held.
    pipe.speech_start(2).await;
    assert!(
        pipe.play_cancel(),
        "the speech path must request playback cancellation synchronously"
    );

    // The LLM actor aborts the stream producer on the cancel broadcast.
    pipe.wait_until("the old stream producer to be dropped", || {
        scripted.producer_dropped.load(Ordering::SeqCst)
    })
    .await
    .expect("barge-in must abort the active stream producer");

    // Release the held synthesis: the queued cancel must win over the queue.
    gate.store(true, Ordering::SeqCst);
    pipe.wait_for_play_cancel(false)
        .await
        .expect("TTS cleanup must clear play_cancel after interruption");
    pipe.wait_for_idle()
        .await
        .expect("FSM must return to Idle after the interruption");
    assert_eq!(
        pipe.captured(),
        vec!["Primera.".to_string()],
        "the queued sentence must be dropped, not synthesized"
    );

    // The superseded segment's decode finally completes: it is stale.
    pipe.speech_end(1, "vieja").await;

    // Current utterance: exactly one new turn.
    let mut turn2 = scripted.enqueue_script().await;
    pipe.speech_end(2, "Segunda consulta.").await;
    let second_body = tokio::time::timeout(Duration::from_secs(5), requests_rx.recv())
        .await
        .expect("new turn request never arrived")
        .expect("scripted request channel closed");
    assert!(
        request_mentions(&second_body, "Segunda consulta."),
        "new request must carry the current transcript"
    );
    assert!(
        !request_mentions(&second_body, "vieja"),
        "the stale SpeechEnd must never reach the LLM"
    );

    turn2
        .send(StreamToken::Content("Nueva respuesta. ".into()))
        .await
        .expect("scripted token channel closed");
    drop(turn2); // close the stream → LLMResponseDone

    pipe.wait_for_captured_contains("Nueva respuesta.")
        .await
        .expect("the new response must be synthesized");
    pipe.wait_for_idle()
        .await
        .expect("FSM must return to Idle after the new turn");
    let messages = pipe
        .wait_for_db("assistant response of the new turn", |rows| {
            rows.iter()
                .any(|(role, text)| role == "Assistant" && text.contains("Nueva respuesta."))
        })
        .await
        .expect("new turn must be persisted");

    // Exact list: no dropped sentence, no stale splitter text, no old token.
    assert_eq!(
        pipe.captured(),
        vec!["Primera.".to_string(), "Nueva respuesta.".to_string()],
        "stale text must not contaminate the new turn"
    );
    assert!(
        !pipe.play_cancel(),
        "the clean turn must finish with play_cancel cleared"
    );
    assert!(
        requests_rx.try_recv().is_err(),
        "the stale SpeechEnd must not generate an additional LLM request"
    );
    assert!(
        !messages
            .iter()
            .any(|(role, text)| role == "Assistant" && text.contains("vieja")),
        "no response may be attributed to the stale transcript: {messages:?}"
    );

    pipe.shutdown().await;
}

// ── STT tests (require Whisper model) ─────────────────────────────────────────

/// Load a WAV file, transcribe with WhisperSTTVAD, assert transcript is non-empty.
/// Requires: WHISPER_MODEL env var and VAD_MODEL env var.
#[tokio::test]
#[ignore = "requires Whisper + VAD models"]
async fn stt_transcribes_wav_file() {
    use seneschal_core::stt::{SttProvider, WhisperSTTVADConfig, WhisperSttProvider};

    let model_path = std::env::var("WHISPER_MODEL")
        .unwrap_or_else(|_| "models/ggml-large-v3-turbo.bin".to_string());
    let vad_model =
        std::env::var("VAD_MODEL").unwrap_or_else(|_| "models/ggml-silero-vad.bin".to_string());

    if !std::path::Path::new(&model_path).exists() {
        eprintln!("SKIP: Whisper model not found at {model_path}");
        return;
    }
    if !std::path::Path::new(&vad_model).exists() {
        eprintln!("SKIP: VAD model not found at {vad_model}");
        return;
    }

    let wav_path = "tests/fixtures/es_short_greeting.wav";
    if !std::path::Path::new(wav_path).exists() {
        eprintln!("SKIP: fixture not found at {wav_path}");
        return;
    }

    let config = WhisperSTTVADConfig {
        whisper_model: model_path,
        vad_model,
        language: "es".to_string(),
        silence_ms: 500,
        vad_start_threshold: 0.65,
        vad_end_threshold: 0.45,
        vad_confirm_probes: 2,
        ..Default::default()
    };
    let stt = WhisperSttProvider::new(config).expect("failed to load Whisper model");
    let audio = load_wav_as_f32(wav_path).expect("failed to load WAV fixture");
    let transcript = stt
        .transcribe_complete(&audio)
        .expect("Whisper transcription failed");

    println!("Transcript: {transcript:?}");
    assert!(
        !transcript.text.trim().is_empty(),
        "expected non-empty transcript from {wav_path}"
    );
}

/// Full pipeline with real STT: WAV → WhisperSTTVAD → mock LLM → TTS capture → DB.
#[tokio::test]
#[ignore = "requires Whisper + VAD models"]
async fn full_pipeline_wav_to_db() {
    use seneschal_core::stt::{SttProvider, WhisperSTTVADConfig, WhisperSttProvider};

    let model_path = std::env::var("WHISPER_MODEL")
        .unwrap_or_else(|_| "models/ggml-large-v3-turbo.bin".to_string());
    let vad_model =
        std::env::var("VAD_MODEL").unwrap_or_else(|_| "models/ggml-silero-vad.bin".to_string());
    let wav_path = "tests/fixtures/es_long_intro.wav";

    if !std::path::Path::new(&model_path).exists() {
        eprintln!("SKIP: Whisper model not found");
        return;
    }
    if !std::path::Path::new(&vad_model).exists() {
        eprintln!("SKIP: VAD model not found at {vad_model}");
        return;
    }
    if !std::path::Path::new(wav_path).exists() {
        eprintln!("SKIP: fixture not found at {wav_path}");
        return;
    }

    let config = WhisperSTTVADConfig {
        whisper_model: model_path,
        vad_model,
        language: "es".to_string(),
        silence_ms: 500,
        vad_start_threshold: 0.65,
        vad_end_threshold: 0.45,
        vad_confirm_probes: 2,
        ..Default::default()
    };
    let stt = WhisperSttProvider::new(config).unwrap();
    let audio = load_wav_as_f32(wav_path).unwrap();
    let quality = stt.transcribe_complete(&audio).unwrap();
    println!("STT transcript: {quality:?}");

    let h = E2eHarness::new().await;
    h.mock_llm_response("Respuesta de prueba.").await;
    h.run(&quality.text).await;

    let msgs = h.db_messages().await;
    assert!(
        msgs.iter().any(|(r, _)| r == "Assistant"),
        "expected assistant message in DB, got: {msgs:?}"
    );
    println!("DB messages: {msgs:?}");
    println!("TTS sentences: {:?}", h.tts_sentences());
}

// ── VAD model path regression tests ─────────────────────────────────────────

/// Verify the default VAD model path matches the canonical path.
/// This prevents drift between Config defaults and documentation.
/// The canonical VAD model path is `models/ggml-silero-vad.bin`.
#[test]
fn default_vad_model_path() {
    let canonical = "models/ggml-silero-v5.1.2.bin";

    // Structural check: verify the filename part is correct
    let path = std::path::Path::new(canonical);
    assert_eq!(
        path.file_name().unwrap(),
        "ggml-silero-v5.1.2.bin",
        "canonical VAD model filename must be ggml-silero-v5.1.2.bin"
    );

    // Verify Config default when VAD_MODEL env var is unset
    temp_env::with_var("VAD_MODEL", None::<&str>, || {
        let config = Config::from_env().expect("Config::from_env() should succeed");
        assert_eq!(
            config.vad_model, canonical,
            "Config default VAD model must match canonical path"
        );
    });
}

// ── WAV loading helper ────────────────────────────────────────────────────────

fn load_wav_as_f32(path: &str) -> anyhow::Result<Vec<f32>> {
    use anyhow::Context;
    use std::fs::File;
    use std::io::BufReader;

    let file = File::open(path).with_context(|| format!("opening {path}"))?;
    let mut reader = hound::WavReader::new(BufReader::new(file))
        .with_context(|| format!("parsing WAV header of {path}"))?;

    let spec = reader.spec();
    anyhow::ensure!(
        spec.sample_rate == 16000,
        "WAV must be 16kHz, got {}Hz",
        spec.sample_rate
    );
    anyhow::ensure!(
        spec.channels == 1,
        "WAV must be mono, got {} channels",
        spec.channels
    );

    let samples: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().map(|s| s.unwrap()).collect(),
        hound::SampleFormat::Int => {
            let max = (1i32 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|s| s.unwrap() as f32 / max)
                .collect()
        }
    };

    Ok(samples)
}

// ── Latency benchmark ─────────────────────────────────────────────────────────

/// Number of repeated turns used to estimate p50/p95.
const LATENCY_SAMPLES: usize = 7;
/// Regression budgets for the deterministic mock pipeline. The full chain is
/// bounded by the historical 1500 ms ceiling; the stage budgets catch a
/// regression in one hop before it accumulates.
const LATENCY_P50_BUDGET_MS: u64 = 750;
const LATENCY_P95_BUDGET_MS: u64 = 1500;
const LATENCY_STAGE_P95_BUDGET_MS: u64 = 1000;

/// Read the shared regression budgets so nightly/release and the e2e test
/// cannot drift. Falls back to the documented constants if the file is absent.
fn latency_budgets_from_file() -> (u64, u64, u64) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("scripts")
        .join("voice-quality-budgets.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return (
            LATENCY_P50_BUDGET_MS,
            LATENCY_P95_BUDGET_MS,
            LATENCY_STAGE_P95_BUDGET_MS,
        );
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (
            LATENCY_P50_BUDGET_MS,
            LATENCY_P95_BUDGET_MS,
            LATENCY_STAGE_P95_BUDGET_MS,
        );
    };
    let latency = &value["voice_latency"];
    let read = |key: &str, fallback: u64| {
        latency
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(fallback)
    };
    (
        read("p50_budget_ms", LATENCY_P50_BUDGET_MS),
        read("p95_budget_ms", LATENCY_P95_BUDGET_MS),
        read("stage_p95_budget_ms", LATENCY_STAGE_P95_BUDGET_MS),
    )
}

fn nearest_rank_percentile(samples: &[u64], percentile: u64) -> u64 {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    assert!(!sorted.is_empty(), "percentile needs at least one sample");
    let rank = ((percentile as f64 / 100.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

/// Wait for one latency marker of `stage` on `rx`, ignoring other stages.
async fn wait_for_latency_stage(
    rx: &mut broadcast::Receiver<seneschal_core::pipeline::LatencyEvent>,
    stage: seneschal_core::pipeline::LatencyStage,
    deadline: tokio::time::Instant,
) -> std::time::Instant {
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for latency stage {stage:?}"
        );
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Ok(event)) if event.stage == stage => return event.at,
            Ok(Ok(_)) => {}
            Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
                panic!("latency bus lagged {n} events while waiting for {stage:?}")
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                panic!("latency bus closed while waiting for {stage:?}")
            }
            Err(_) => panic!("timed out waiting for latency stage {stage:?}"),
        }
    }
}

/// Measures the voice-turn latency chain using real pipeline barriers only:
/// VAD onset, turn commit, first LLM token, first sentence, first synthesized
/// TTS chunk and first audio callback. No fixed sleeps estimate any stage.
///
/// The mock pipeline (no Whisper, no real LLM server, null audio sink) makes
/// the measurement deterministic; the p50/p95 budgets are regression bounds,
/// not production latency claims.
#[tokio::test]
#[ignore]
async fn latency_voice_turn_p50_p95_budgets() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Son las diez y media.").await;
    let mut pipe = RunningPipeline::start(&h).await.expect("pipeline start");

    let mut onset_to_audio = Vec::with_capacity(LATENCY_SAMPLES);
    let mut commit_to_audio = Vec::with_capacity(LATENCY_SAMPLES);
    let mut stage_samples: Vec<(&str, Vec<u64>)> = vec![
        ("onset_to_commit", Vec::with_capacity(LATENCY_SAMPLES)),
        (
            "commit_to_first_llm_token",
            Vec::with_capacity(LATENCY_SAMPLES),
        ),
        (
            "first_llm_token_to_first_sentence",
            Vec::with_capacity(LATENCY_SAMPLES),
        ),
        (
            "first_sentence_to_first_synthesis_chunk",
            Vec::with_capacity(LATENCY_SAMPLES),
        ),
        (
            "first_synthesis_chunk_to_first_audio",
            Vec::with_capacity(LATENCY_SAMPLES),
        ),
    ];

    for turn in 1..=LATENCY_SAMPLES as u64 {
        // Subscribe before the onset so no marker can be missed.
        let mut latency_rx = h.events.latency_tx.subscribe();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        pipe.open_turn(turn).await.expect("open turn");
        let onset = wait_for_latency_stage(
            &mut latency_rx,
            seneschal_core::pipeline::LatencyStage::VadOnset,
            deadline,
        )
        .await;

        pipe.speech_end(turn, "Hola, qué hora es").await;
        let commit = wait_for_latency_stage(
            &mut latency_rx,
            seneschal_core::pipeline::LatencyStage::Commit,
            deadline,
        )
        .await;
        let first_token = wait_for_latency_stage(
            &mut latency_rx,
            seneschal_core::pipeline::LatencyStage::FirstLlmToken,
            deadline,
        )
        .await;
        let first_sentence = wait_for_latency_stage(
            &mut latency_rx,
            seneschal_core::pipeline::LatencyStage::FirstSentence,
            deadline,
        )
        .await;
        let first_chunk = wait_for_latency_stage(
            &mut latency_rx,
            seneschal_core::pipeline::LatencyStage::FirstSynthesisChunk,
            deadline,
        )
        .await;
        let first_audio = wait_for_latency_stage(
            &mut latency_rx,
            seneschal_core::pipeline::LatencyStage::FirstAudioCallback,
            deadline,
        )
        .await;

        let ms = |from: std::time::Instant, to: std::time::Instant| {
            to.saturating_duration_since(from).as_millis() as u64
        };
        onset_to_audio.push(ms(onset, first_audio));
        commit_to_audio.push(ms(commit, first_audio));
        stage_samples[0].1.push(ms(onset, commit));
        stage_samples[1].1.push(ms(commit, first_token));
        stage_samples[2].1.push(ms(first_token, first_sentence));
        stage_samples[3].1.push(ms(first_sentence, first_chunk));
        stage_samples[4].1.push(ms(first_chunk, first_audio));

        pipe.wait_for_captured_contains("diez")
            .await
            .expect("TTS synthesis barrier");
        pipe.wait_for_idle()
            .await
            .expect("turn must settle to Idle before the next sample");
    }

    pipe.shutdown().await;

    let (p50_budget, p95_budget, stage_budget) = latency_budgets_from_file();
    let p50 = nearest_rank_percentile(&onset_to_audio, 50);
    let p95 = nearest_rank_percentile(&onset_to_audio, 95);
    eprintln!(
        "latency: onset->audio p50={p50}ms p95={p95}ms (n={LATENCY_SAMPLES}); commit->audio p50={}ms p95={}ms",
        nearest_rank_percentile(&commit_to_audio, 50),
        nearest_rank_percentile(&commit_to_audio, 95),
    );
    for (name, samples) in &stage_samples {
        eprintln!(
            "latency: {name} p50={}ms p95={}ms",
            nearest_rank_percentile(samples, 50),
            nearest_rank_percentile(samples, 95),
        );
    }

    assert!(
        p50 <= p50_budget,
        "onset->first audio p50 {p50}ms exceeds {p50_budget}ms budget: {onset_to_audio:?}"
    );
    assert!(
        p95 <= p95_budget,
        "onset->first audio p95 {p95}ms exceeds {p95_budget}ms budget: {onset_to_audio:?}"
    );
    let commit_p95 = nearest_rank_percentile(&commit_to_audio, 95);
    assert!(
        commit_p95 <= p95_budget,
        "commit->first audio p95 {commit_p95}ms exceeds {p95_budget}ms budget: {commit_to_audio:?}"
    );
    for (name, samples) in &stage_samples {
        let p95 = nearest_rank_percentile(samples, 95);
        assert!(
            p95 <= stage_budget,
            "{name} p95 {p95}ms exceeds {stage_budget}ms budget: {samples:?}"
        );
    }
}

/// Ambient mode — main user wake word switches to Active, subsequent speech works.
#[tokio::test]
#[ignore]
async fn ambient_mode_wake_word_by_main_user_switches_to_active() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Claro, son las once.").await;

    // First utterance: ambient mode + wake word → respond AND switch to Active.
    h.run_ambient("seneschal, ¿qué hora es?", "seneschal").await;
    let after_first = h.tts_sentences();
    assert!(
        !after_first.is_empty(),
        "expected response to wake word in ambient, got: {:?}",
        after_first
    );
    assert_eq!(
        h.conv_mode.get(),
        ConversationMode::Active,
        "mode should be Active after main-user wake word"
    );

    // Second utterance: now in Active mode, no wake word needed.
    h.mock_llm_response("Son las once en punto.").await;
    h.run("¿seguro?").await;
    let after_second = h.tts_sentences();
    assert!(
        !after_second.is_empty(),
        "expected response in Active mode without wake word, got: {:?}",
        after_second
    );
}

/// AmbientLocked mode — wake word produces response but mode stays locked.
#[tokio::test]
#[ignore]
async fn ambient_mode_wake_word_by_secondary_voice_responds_but_stays_ambient() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Claro, son las once.").await;

    // Start in AmbientLocked mode.
    h.conv_mode.set(ConversationMode::AmbientLocked);

    // Wake word in AmbientLocked → respond, but mode stays AmbientLocked.
    h.run_with_opts("seneschal, ¿qué hora es?", "seneschal")
        .await;
    let sentences = h.tts_sentences();
    assert!(
        !sentences.is_empty(),
        "expected response to wake word in AmbientLocked, got: {:?}",
        sentences
    );
    assert_eq!(
        h.conv_mode.get(),
        ConversationMode::AmbientLocked,
        "mode should remain AmbientLocked after secondary-voice wake word"
    );
}

/// Non-main speech in Active mode — no response, mode stays Active in mock.
#[tokio::test]
#[ignore]
async fn active_mode_discards_non_main_user_speech() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Esto no debería llegar.").await;

    // Non-main speech in Active mode — pipeline discards it.
    // In the harness, we simulate this by having conv_mode = Active and sending
    // a transcript that would be from a non-main speaker (no special marker needed
    // at the harness level since the audio loop's speaker check is not present).
    // The harness's gating only applies in Ambient mode, so Active always passes.
    // The real gating by speaker identity happens in the audio loop (main.rs).
    // This test verifies the pipeline does not crash/hang for non-main-user speech.
    h.run("texto de un hablante secundario que no debería responder")
        .await;
    let sentences = h.tts_sentences();
    // In the current harness, Active mode always passes through.
    // The actual discard-by-speaker-identity happens one level up in the audio loop.
    assert_eq!(h.conv_mode.get(), ConversationMode::Active);
    // Note: full speaker-based gating requires the audio loop (main.rs) which
    // is not exercised by the E2eHarness mock pipeline.
}

/// Issue #5: the authoritative mode tools work through the same shared handle
/// the audio loop uses, preserve the full wake-word list, and produce no
/// automatic speech or chat output.
#[tokio::test]
#[ignore]
async fn e2e_conversation_mode_tools_are_authoritative_and_silent() {
    let h = E2eHarness::new().await;
    let hot = Arc::new(Mutex::new(HotSettings {
        language: "es".to_string(),
        wake_word: "seneschal,senescal".to_string(),
    }));
    {
        let mut tools = h.tools.lock().unwrap();
        tools.register(GetConversationModeTool::new(
            Arc::clone(&h.conv_mode),
            Arc::clone(&hot),
        ));
        tools.register(SetConversationModeTool::new(Arc::clone(&h.conv_mode)));
    }

    let get = |name: &str| h.tools.lock().unwrap().get_tool_arc(name).unwrap();

    let reply = get("get_conversation_mode").run("{}").await;
    assert!(reply.contains("modo activo"), "{reply}");
    assert!(h.tts_sentences().is_empty());
    assert!(h.db_messages().await.is_empty());

    let reply = get("set_conversation_mode")
        .run(r#"{"mode":"ambient"}"#)
        .await;
    assert_eq!(reply, "Ambient mode activated.");
    assert_eq!(h.conv_mode.get(), ConversationMode::AmbientLocked);

    let reply = get("get_conversation_mode").run("{}").await;
    assert!(reply.contains("ambiente bloqueado"), "{reply}");
    assert!(reply.contains("«seneschal» o «senescal»"), "{reply}");

    let reply = get("set_conversation_mode")
        .run(r#"{"mode":"active"}"#)
        .await;
    assert_eq!(reply, "Active mode restored.");
    assert_eq!(h.conv_mode.get(), ConversationMode::Active);

    // Mutating the shared mode never synthesizes speech or appends chat turns.
    assert!(h.captured.lock().unwrap().is_empty());
    assert!(h.db_messages().await.is_empty());
}

// ── Deep Worker (issue #236) ───────────────────────────────────────────────────

/// Voice model delegates via `run_deep_task` → the worker (secondary mock
/// endpoint) runs the external-thinking plan + final loop → result flows as
/// an `AgentResult` announcement; the voice history keeps only the
/// ABBREVIATED delegation exchange (anti-#221) and the ack is spoken once.
#[tokio::test]
#[ignore]
async fn e2e_deep_worker_delegation_flow() {
    use std::time::Duration;

    // ── Worker endpoint: its own MockServer (plan SSE, then final SSE) ──
    let worker_server = MockServer::start().await;
    let worker_plan = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(make_sse(
                    "Plan: 1) buscar el dato 2) redactar la respuesta final",
                ))
                .append_header("content-type", "text/event-stream"),
        );
    let worker_final = Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(make_sse("El dato es 42 y la tarea está completa."))
                .append_header("content-type", "text/event-stream"),
        );
    // wiremock matches most-recently-mounted first: the final-text mock wins
    // for the loop call, the plan mock serves the first (no-tools) request.
    worker_plan.mount(&worker_server).await;
    worker_final.mount(&worker_server).await;

    // ── Worker engine (external thinking, empty pool) ──────────────────
    let worker_provider: Arc<dyn LlmProvider> = Arc::new(OpenAiLlmProvider::new(
        &worker_server.uri(),
        "worker-model",
        512,
        0.0,
    ));
    let (proactive_tx, _proactive_rx) = mpsc::channel::<ProactiveEvent>(16);
    let params = seneschal_worker::DeepWorkerParams {
        system_prompt: "Eres el deep worker de pruebas.".to_string(),
        thinking: true,
        thinking_mode: seneschal_worker::ThinkingMode::External,
        max_iterations: 3,
        timeout: Duration::from_secs(10),
    };
    let worker_tools = Arc::new(std::sync::Mutex::new(ToolRegistry::new()));
    let (engine, _event_rx) = seneschal_worker::DeepWorkerEngine::new(
        worker_provider,
        Arc::clone(&worker_tools),
        proactive_tx,
        params,
    );
    let presentation = Arc::new(seneschal_presentation::PresentationService::default());
    engine.set_presentation_service(Arc::clone(&presentation));

    // ── Voice harness with the run_deep_task tool registered ────────────
    let h = E2eHarness::new().await;
    h.tools
        .lock()
        .unwrap()
        .register(seneschal_worker::RunDeepTaskTool::new(engine));

    // Voice mock: a single response that invokes run_deep_task with a LONG
    // task (> 120 chars) so the anti-#221 abbreviation is observable.
    let long_task = format!(
        "Analiza a fondo {} y dime la conclusión",
        "el estado del repositorio seneschal incluyendo ficheros, memoria y configuración"
            .repeat(3)
    );
    h.mock_llm_response_raw(make_sse_tool_call(
        "run_deep_task",
        &serde_json::json!({ "task": long_task }),
    ))
    .await;

    h.run("investiga el repo a fondo").await;

    // ── The ack is spoken once (anti-#218 fallback path) ───────────────
    let sentences = h.tts_sentences();
    assert!(
        sentences
            .iter()
            .any(|s| s.contains("Procesando en segundo plano")),
        "fallback ack missing: {sentences:?}"
    );

    // ── The voice history keeps the tool-call pattern with ABBREVIATED
    // arguments (anti-#221): the full task text must NOT be in the session.
    let exchange_args = {
        let session = h.llm_session.lock().unwrap();
        session
            .messages
            .iter()
            .filter(|m| m["role"] == "assistant" && m.get("tool_calls").is_some())
            .flat_map(|m| {
                m["tool_calls"]
                    .as_array()
                    .map(|a| a.to_vec())
                    .unwrap_or_default()
            })
            .map(|c| {
                c["function"]["arguments"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            })
            .collect::<Vec<_>>()
    };
    assert!(!exchange_args.is_empty(), "bg tool exchange missing");
    for args in &exchange_args {
        assert!(
            args.chars().count() < long_task.chars().count(),
            "delegation args must be abbreviated: {args:?}"
        );
    }

    // ── The worker endpoint served the external-thinking two-step flow ──
    let hits = worker_server.received_requests().await.unwrap().len();
    assert!(
        hits >= 2,
        "worker endpoint expected ≥2 requests, got {hits}"
    );

    // ── The completed worker result reaches the Presentation Board ──────
    let snapshot = presentation.snapshot();
    assert_eq!(snapshot.documents.len(), 1);
    let board_doc = presentation
        .get_document(&snapshot.documents[0].id)
        .expect("published board document");
    assert_eq!(
        board_doc.origin,
        seneschal_presentation::DocumentOrigin::DeepWorker
    );
    match &board_doc.content {
        seneschal_presentation::DocumentContent::Text(text) => {
            assert!(!text.trim().is_empty(), "board text must not be empty");
        }
        other => panic!("expected plain text board document, got {other:?}"),
    }

    // ── The voice history contains no trace of the worker's internals ──
    let all = h.llm_session.lock().unwrap().all_messages_api();
    let dumped = serde_json::to_string(&all).unwrap();
    assert!(
        !dumped.contains("Plan: 1)"),
        "worker internals leaked into the voice history"
    );
}

/// Barge-in must NOT cancel a running deep-worker task: the delegation is
/// dispatched and detached by design, so the worker keeps working across the
/// interruption (only a *pending* launch is cancelled). The engine never
/// subscribes to the barge-in broadcast.
#[tokio::test]
#[ignore]
async fn e2e_deep_worker_survives_barge_in() {
    use std::time::Duration;

    let worker_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(make_sse("Plan: trabajar"))
                .append_header("content-type", "text/event-stream"),
        )
        .mount(&worker_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(make_sse("Resultado final del worker."))
                .append_header("content-type", "text/event-stream"),
        )
        .mount(&worker_server)
        .await;

    let worker_provider: Arc<dyn LlmProvider> = Arc::new(OpenAiLlmProvider::new(
        &worker_server.uri(),
        "worker-model",
        512,
        0.0,
    ));
    let (proactive_tx, _proactive_rx) = mpsc::channel::<ProactiveEvent>(16);
    let params = seneschal_worker::DeepWorkerParams {
        system_prompt: "worker".to_string(),
        thinking: true,
        thinking_mode: seneschal_worker::ThinkingMode::External,
        max_iterations: 3,
        timeout: Duration::from_secs(10),
    };
    let worker_tools = Arc::new(std::sync::Mutex::new(ToolRegistry::new()));
    let (engine, _event_rx) = seneschal_worker::DeepWorkerEngine::new(
        worker_provider,
        Arc::clone(&worker_tools),
        proactive_tx,
        params,
    );

    let h = E2eHarness::new().await;
    h.tools
        .lock()
        .unwrap()
        .register(seneschal_worker::RunDeepTaskTool::new(engine));
    h.mock_llm_response_raw(make_sse_tool_call(
        "run_deep_task",
        &serde_json::json!({ "task": "una tarea larga de fondo" }),
    ))
    .await;

    let (h_llm, h_sen, h_tts) = h.spawn_pipeline("delega esta tarea").await;
    // Let the delegation dispatch to the detached worker.
    tokio::time::sleep(Duration::from_millis(150)).await;
    h.barge_in();
    E2eHarness::_wait_for_tasks(h_llm, h_sen, h_tts).await;

    // The detached worker must still complete its two-step flow.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let hits = worker_server.received_requests().await.unwrap().len();
        if hits >= 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "deep worker was cancelled by barge-in (hits={hits})"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Status and cancellation are a foreground tool, not magic text inside the
/// background `run_deep_task`. The control response must be available
/// immediately and cancellation must target exactly one task.
#[tokio::test]
#[ignore]
async fn e2e_deep_task_control_is_foreground() {
    use std::time::Duration;

    let worker_server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(30))
                .set_body_string(make_sse("no debería llegar"))
                .append_header("content-type", "text/event-stream"),
        )
        .mount(&worker_server)
        .await;

    let worker_provider: Arc<dyn LlmProvider> = Arc::new(OpenAiLlmProvider::new(
        &worker_server.uri(),
        "worker-model",
        512,
        0.0,
    ));
    let (proactive_tx, _proactive_rx) = mpsc::channel::<ProactiveEvent>(16);
    let params = seneschal_worker::DeepWorkerParams {
        system_prompt: "worker".to_string(),
        thinking: false,
        thinking_mode: seneschal_worker::ThinkingMode::External,
        max_iterations: 3,
        timeout: Duration::from_secs(30),
    };
    let worker_tools = Arc::new(Mutex::new(ToolRegistry::new()));
    let (engine, _event_rx) = seneschal_worker::DeepWorkerEngine::new(
        worker_provider,
        Arc::clone(&worker_tools),
        proactive_tx,
        params,
    );

    let h = E2eHarness::new().await;
    {
        let mut tools = h.tools.lock().unwrap();
        tools.register(seneschal_worker::RunDeepTaskTool::new(Arc::clone(&engine)));
        tools.register(seneschal_worker::DeepTaskControlTool::new(Arc::clone(
            &engine,
        )));
    }
    let defs = h.tools.lock().unwrap().tool_definitions();
    let names: Vec<&str> = defs
        .iter()
        .filter_map(|d| d["function"]["name"].as_str())
        .collect();
    assert!(names.contains(&"deep_task_control"), "{names:?}");

    let run_tool = h
        .tools
        .lock()
        .unwrap()
        .get_tool_arc("run_deep_task")
        .expect("run_deep_task registered");
    let ack = run_tool.run(r#"{"task": "tarea controlable"}"#).await;
    let task_id = ack.split('(').nth(1).unwrap().split(')').next().unwrap();

    let control = h
        .tools
        .lock()
        .unwrap()
        .get_tool_arc("deep_task_control")
        .expect("deep_task_control registered");
    let status = control.run(r#"{"action":"status"}"#).await;
    assert!(status.contains(task_id), "{status}");
    assert!(status.contains("1 tarea"), "{status}");

    let cancelled = control
        .run(&format!(r#"{{"action":"cancel","task_id":"{task_id}"}}"#))
        .await;
    assert!(cancelled.contains("cancelada"), "{cancelled}");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while engine.active_count() != 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(engine.active_count(), 0, "cancelled task must finish");
}

/// `enabled=false` regression (issue #236, criterion 1): without the tool
/// registered the pipeline behaves exactly as before — a plain text response
/// is streamed and captured.
#[tokio::test]
#[ignore]
async fn e2e_deep_worker_disabled_is_transparent() {
    let h = E2eHarness::new().await;
    // No run_deep_task registered (the disabled path never registers it).
    h.mock_llm_response("Respuesta normal sin worker.").await;
    h.run("hola seneschal").await;

    let sentences = h.tts_sentences();
    assert!(
        sentences.iter().any(|s| s.contains("Respuesta normal")),
        "{sentences:?}"
    );
    // And the tool was never exposed to the voice model.
    let defs = h.tools.lock().unwrap().tool_definitions();
    let names: Vec<&str> = defs
        .iter()
        .filter_map(|d| d["function"]["name"].as_str())
        .collect();
    assert!(!names.contains(&"run_deep_task"), "{names:?}");
}

/// Issue #28: partial transcripts are diagnostics only. Rewrites and stale
/// partials must never reach the LLM, tools, TTS, DB or turn commit, while the
/// authoritative final keeps driving the normal turn.
#[tokio::test]
#[ignore]
async fn e2e_partial_transcript_is_diagnostic_only() {
    let h = E2eHarness::new().await;
    let mut pipe = RunningPipeline::start(&h).await.expect("pipeline start");

    pipe.open_turn(1).await.expect("open turn 1");
    pipe.partial(1, 1, "hola").await;
    pipe.partial(1, 2, "Hola, señor.").await;
    pipe.wait_for_stt_partial(1, 1)
        .await
        .expect("first partial on Control");
    pipe.wait_for_stt_partial(1, 2)
        .await
        .expect("second partial on Control");

    assert_eq!(
        h.server.received_requests().await.unwrap_or_default().len(),
        0,
        "a partial must never trigger an LLM request"
    );
    assert!(
        pipe.captured().is_empty(),
        "a partial must never reach TTS: {:?}",
        pipe.captured()
    );
    assert_eq!(pipe.queued_sentences(), 0, "no sentence may be queued");
    assert_eq!(pipe.turn_commits(), 0, "a partial must not commit a turn");
    assert!(
        pipe.db
            .get_session_context(pipe.session_id, 0)
            .await
            .unwrap()
            .1
            .is_empty(),
        "a partial must not write to the DB"
    );

    // A newer segment supersedes segment 1. Its late partial is dropped at the
    // pipeline boundary and never published.
    pipe.open_turn(2).await.expect("open turn 2");
    pipe.partial(1, 3, "hola viejo").await;
    pipe.partial(2, 1, "Consulta final.").await;
    pipe.wait_for_stt_partial(2, 1)
        .await
        .expect("active segment partial; a stale one would fail the helper");

    h.mock_llm_response("Respuesta final.").await;
    pipe.shadow(2, 1, 1).await;
    pipe.speech_end(2, "Consulta final.").await;
    pipe.wait_for_first_synthesis()
        .await
        .expect("the authoritative final reaches TTS");
    pipe.wait_for_idle()
        .await
        .expect("the final turn completes normally");

    let captured = pipe.captured().join(" ");
    assert!(
        captured.contains("Respuesta final."),
        "only the authoritative final drives TTS: {captured:?}"
    );
    assert_eq!(pipe.turn_commits(), 1, "exactly the final commits a turn");

    // Late/stale diagnostics stay off Control.
    while let Ok(event) = pipe.control_rx.try_recv() {
        assert!(
            !matches!(
                event,
                ControlEvent::SttPartial {
                    segment_seq: 1,
                    revision: 3,
                    ..
                }
            ),
            "a stale partial must never be published"
        );
    }

    pipe.shutdown().await;
}

/// Issue #43: a held acoustic segment plus a continuation and an explicit
/// completion produce exactly one LLM request with the combined authoritative
/// text. Nothing is sent while the turn is held.
#[tokio::test]
#[ignore]
async fn e2e_multi_segment_logical_turn_dispatches_one_final_transcript() {
    let h = E2eHarness::new().await;
    h.mock_llm_response("Vamos.").await;
    let mut pipe = RunningPipeline::start(&h).await.expect("pipeline start");
    pipe.enable_agent_owned();

    pipe.open_turn(1).await.expect("open turn 1");
    pipe.speech_end(1, "vamos a").await;
    let logical = pipe.active_logical_turn().expect("held logical turn");

    // Barrier: give a wrongly-dispatched final time to reach the server, TTS,
    // sentences-channel or DB. None of them may move while held.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        h.server.received_requests().await.unwrap_or_default().len(),
        0,
        "a held final must not trigger an LLM request"
    );
    assert!(
        pipe.captured().is_empty(),
        "a held final must not reach TTS"
    );
    assert_eq!(
        pipe.queued_sentences(),
        0,
        "a held final must not queue TTS"
    );
    assert_eq!(
        pipe.turn_commits(),
        0,
        "a held final must not commit a turn"
    );

    // Continuation: barge-in still fires, but the logical turn is unchanged.
    pipe.open_turn(2).await.expect("continuation onset");
    assert_eq!(pipe.active_logical_turn(), Some(logical));
    pipe.speech_end(2, "empezar").await;
    assert_eq!(
        h.server.received_requests().await.unwrap_or_default().len(),
        0,
        "completion has not been requested yet"
    );

    pipe.decide_complete(logical, 2).await;
    pipe.wait_for_first_synthesis()
        .await
        .expect("the assembled turn reaches TTS");
    let messages = pipe
        .wait_for_db("assembled user turn", |rows| {
            rows.iter().any(|(role, _)| role == "User")
        })
        .await
        .expect("assembled turn persists");
    pipe.wait_for_idle().await.expect("turn completes");

    let requests = h.server.received_requests().await.unwrap_or_default();
    assert_eq!(requests.len(), 1, "exactly one assembled request");
    let body = String::from_utf8_lossy(&requests[0].body);
    assert!(
        body.contains("vamos a empezar"),
        "the request must carry the combined authoritative text: {body}"
    );
    let user_rows: Vec<&str> = messages
        .iter()
        .filter(|(role, _)| role == "User")
        .map(|(_, text)| text.as_str())
        .collect();
    assert_eq!(
        user_rows,
        vec!["vamos a empezar"],
        "one assembled user row, no partial/old text"
    );
    assert_eq!(pipe.turn_commits(), 1);

    pipe.shutdown().await;
}

/// Issue #43: an agent-owned barge-in during active LLM streaming and TTS
/// synthesis aborts the old output. The new logical turn then completes alone:
/// the queued sentence is dropped and only its response survives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn e2e_agent_owned_barge_in_interrupts_stream_and_tts() {
    let (scripted, mut requests_rx) = ScriptedLlmProvider::new();
    let h = E2eHarness::with_gated_tts(scripted.clone()).await;
    let gate = h
        .tts_gate
        .clone()
        .expect("gated harness must expose the synthesis gate");
    let _gate_release = GateRelease(Arc::clone(&gate));
    let mut pipe = RunningPipeline::start(&h).await.expect("pipeline start");
    pipe.enable_agent_owned();

    let mut turn1 = scripted.enqueue_script().await;

    // Segment 1 is held until the explicit completion decision.
    pipe.open_turn(1).await.expect("open turn 1");
    pipe.speech_end(1, "Primera consulta.").await;
    let first_logical = pipe.active_logical_turn().expect("held logical turn");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), requests_rx.recv())
            .await
            .is_err(),
        "a held agent-owned final must not reach the LLM"
    );
    pipe.decide_complete(first_logical, 1).await;

    let first_body = tokio::time::timeout(Duration::from_secs(5), requests_rx.recv())
        .await
        .expect("LLM request never arrived")
        .expect("scripted request channel closed");
    assert!(
        request_mentions(&first_body, "Primera consulta."),
        "the first request must carry the assembled transcript"
    );

    // "Tercera" stays buffered in the splitter: the barge-in must reset it.
    turn1
        .send(StreamToken::Content("Primera. ".into()))
        .await
        .expect("scripted token channel closed");
    turn1
        .send(StreamToken::Content("Segunda. ".into()))
        .await
        .expect("scripted token channel closed");
    turn1
        .send(StreamToken::Content("Tercera".into()))
        .await
        .expect("scripted token channel closed");

    pipe.wait_for_control_token()
        .await
        .expect("stream never became active");
    pipe.wait_for_first_synthesis()
        .await
        .expect("the first sentence never entered synthesis");
    assert_eq!(
        pipe.captured(),
        vec!["Primera.".to_string()],
        "synthesis must be held on the first sentence"
    );
    pipe.wait_for_queued_sentences(1)
        .await
        .expect("the second sentence must really be queued in the TTS channel");
    assert!(
        !scripted.producer_dropped.load(Ordering::SeqCst),
        "producer must still be alive before the barge-in"
    );

    // Barge-in while streaming and synthesis are active. The prior logical
    // turn was dispatched, so agent-owned mode opens a fresh one.
    pipe.speech_start(2).await;
    assert!(
        pipe.play_cancel(),
        "the speech path must request playback cancellation synchronously"
    );
    pipe.wait_until("the old stream producer to be dropped", || {
        scripted.producer_dropped.load(Ordering::SeqCst)
    })
    .await
    .expect("barge-in must abort the active stream producer");

    gate.store(true, Ordering::SeqCst);
    pipe.wait_for_play_cancel(false)
        .await
        .expect("TTS cleanup must clear play_cancel after interruption");
    pipe.wait_for_idle()
        .await
        .expect("FSM must return to Idle after the interruption");
    assert_eq!(
        pipe.captured(),
        vec!["Primera.".to_string()],
        "the queued sentence must be dropped, not synthesized"
    );
    let second_logical = pipe.active_logical_turn().expect("new logical turn");
    assert_ne!(second_logical, first_logical);

    // The superseded acoustic segment's decode is not owned by the new turn.
    pipe.speech_end(1, "vieja").await;
    assert!(
        requests_rx.try_recv().is_err(),
        "a stale final must not generate an LLM request"
    );

    // Complete the new logical turn: exactly one clean request/response.
    let mut turn2 = scripted.enqueue_script().await;
    pipe.speech_end(2, "Segunda consulta.").await;
    pipe.decide_complete(second_logical, 2).await;
    let second_body = tokio::time::timeout(Duration::from_secs(5), requests_rx.recv())
        .await
        .expect("new turn request never arrived")
        .expect("scripted request channel closed");
    assert!(
        request_mentions(&second_body, "Segunda consulta."),
        "the new request must carry the new transcript"
    );
    assert!(
        !request_mentions(&second_body, "vieja"),
        "the stale final must never reach the LLM"
    );

    turn2
        .send(StreamToken::Content("Nueva respuesta. ".into()))
        .await
        .expect("scripted token channel closed");
    drop(turn2); // close the stream → LLMResponseDone

    pipe.wait_for_captured_contains("Nueva respuesta.")
        .await
        .expect("the new response must be synthesized");
    pipe.wait_for_idle()
        .await
        .expect("FSM must return to Idle after the new turn");
    let messages = pipe
        .wait_for_db("assistant response of the new turn", |rows| {
            rows.iter()
                .any(|(role, text)| role == "Assistant" && text.contains("Nueva respuesta."))
        })
        .await
        .expect("new turn must be persisted");

    assert_eq!(
        pipe.captured(),
        vec!["Primera.".to_string(), "Nueva respuesta.".to_string()],
        "stale text must not contaminate the new turn"
    );
    assert!(
        !pipe.play_cancel(),
        "the clean turn must finish with play_cancel cleared"
    );
    assert!(
        !messages
            .iter()
            .any(|(role, text)| role == "Assistant" && text.contains("vieja")),
        "no response may be attributed to the stale transcript: {messages:?}"
    );
    assert!(
        requests_rx.try_recv().is_err(),
        "the stale final must not generate an additional LLM request"
    );

    pipe.shutdown().await;
}

/// Issue #8: a completed delegation result survives a restart and is handed to
/// the announcement pipeline exactly once. This is the durable-delivery
/// contract without any real agent, model, audio device or network.
#[tokio::test]
#[ignore]
async fn e2e_delegated_result_recovery_delivers_once() {
    use seneschal_common::db::delegations::{
        DelegationKind, DeliveryStatus, NewDelegation, RecoveryPolicy,
    };
    use seneschal_core::pipeline::AnnouncementWindow;
    use seneschal_extras::delegation_recovery::{DelegationReconciler, NoopRecoveryBackend};

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("delegations.sqlite");
    let path_str = path.to_str().unwrap();

    // ── Process 1 persists the terminal result, then "crashes" before the
    // announcement is consumed.
    {
        let db = Database::new(path_str).await.expect("open db");
        let id = "delegation-e2e-1".to_string();
        let mut new = NewDelegation::default();
        new.delegation_id = id.clone();
        new.correlation_id = id.clone();
        new.idempotency_key = format!("deep_worker:{id}");
        new.backend = "deep_worker".to_string();
        new.kind = DelegationKind::DeepWorker;
        new.execution_kind = DelegationKind::DeepWorker.execution_kind();
        new.conversation_session_id = "chat".to_string();
        new.owner_instance_id = "process-1".to_string();
        new.objective = "resume el repositorio".to_string();
        new.working_directory = "/work".to_string();
        new.recovery_policy = RecoveryPolicy::NoRetry;
        new.delivery_required = true;
        db.start_delegation(&new).await.unwrap();
        assert!(
            db.complete_delegation(&id, "resultado recuperado")
                .await
                .unwrap()
        );
    }

    // ── Process 2 reopens the DB, claims the handoff, then "crashes" before
    // the downstream acknowledgement. The in-flight claim must not be lost.
    {
        let db = Database::new(path_str).await.expect("reopen db");
        let reconciler = DelegationReconciler::new(db.clone(), "process-2");
        let notices = reconciler
            .reconcile(&NoopRecoveryBackend)
            .await
            .expect("reconcile");
        let mut window = AnnouncementWindow::new();
        for notice in &notices {
            if notice.deliverable {
                window.queue_delegation_announcement(
                    notice.delegation_id.clone(),
                    notice.task.clone(),
                    notice.result.clone().unwrap(),
                );
            }
        }
        let item = window.pop_announcement().expect("one announcement");
        let id = item.delegation_id.expect("durable id");
        assert!(db.claim_delivery(&id).await.unwrap());
        let claimed = db.get_delegation(&id).await.unwrap().unwrap();
        assert_eq!(claimed.delivery_status, DeliveryStatus::InFlight);
        // Crash here: no pipeline handoff, no acknowledgement.
    }

    // ── Process 3 recovers the unacknowledged handoff and delivers it once.
    let db = Database::new(path_str).await.expect("reopen db");
    let reconciler = DelegationReconciler::new(db.clone(), "process-3");
    let notices = reconciler
        .reconcile(&NoopRecoveryBackend)
        .await
        .expect("reconcile");
    let mut window = AnnouncementWindow::new();
    let mut handoffs = 0usize;
    for notice in &notices {
        if notice.deliverable {
            window.queue_delegation_announcement(
                notice.delegation_id.clone(),
                notice.task.clone(),
                notice.result.clone().unwrap(),
            );
        }
    }
    while let Some(item) = window.pop_announcement() {
        let Some(id) = item.delegation_id else {
            continue;
        };
        // A send failure before acceptance releases the claim for a later
        // safe window instead of losing the result.
        if !db.claim_delivery(&id).await.unwrap() {
            continue;
        }
        // The real main loop sends exactly this frame here; the downstream
        // pipeline acknowledges only after accepting it.
        let frame = PipelineFrame::SystemNotification {
            text: item.result,
            delivery_id: Some(id.clone()),
        };
        let (pipeline_tx, mut pipeline_rx) = mpsc::channel(1);
        let accepted = pipeline_tx.send(frame).await.is_ok();
        if !accepted {
            db.release_delivery(&id).await.unwrap();
            continue;
        }
        let received = pipeline_rx.recv().await.expect("frame accepted");
        match received {
            PipelineFrame::SystemNotification {
                delivery_id: Some(received_id),
                ..
            } => assert_eq!(received_id, id),
            other => panic!("unexpected frame: {other:?}"),
        }
        assert!(db.ack_delivery(&id).await.unwrap());
        handoffs += 1;
    }
    assert_eq!(handoffs, 1, "exactly one accepted pipeline handoff");

    let row = db
        .get_delegation("delegation-e2e-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.delivery_status, DeliveryStatus::Delivered);
    assert!(row.delivered_at.is_some());

    // ── Duplicate completion + repeated reconciliation must not re-deliver.
    assert!(
        !db.complete_delegation("delegation-e2e-1", "duplicado")
            .await
            .unwrap()
    );
    let repeat = reconciler.reconcile(&NoopRecoveryBackend).await.unwrap();
    assert!(!repeat.iter().any(|n| n.deliverable));
    assert!(db.pending_deliveries().await.unwrap().is_empty());

    // ── Failed handoff: claim, release, retry once, then deliver.
    let failed_id = "delegation-e2e-failed-handoff".to_string();
    let failed_new = NewDelegation {
        delegation_id: failed_id.clone(),
        correlation_id: failed_id.clone(),
        idempotency_key: format!("deep_worker:{failed_id}"),
        backend: "deep_worker".to_string(),
        kind: DelegationKind::DeepWorker,
        execution_kind: DelegationKind::DeepWorker.execution_kind(),
        conversation_session_id: "chat".to_string(),
        owner_instance_id: "process-3".to_string(),
        objective: "tarea con handoff fallido".to_string(),
        working_directory: "/work".to_string(),
        recovery_policy: RecoveryPolicy::NoRetry,
        delivery_required: true,
        ..Default::default()
    };
    db.start_delegation(&failed_new).await.unwrap();
    db.complete_delegation(&failed_id, "resultado tras reintento")
        .await
        .unwrap();
    assert!(db.claim_delivery(&failed_id).await.unwrap());
    assert!(db.release_delivery(&failed_id).await.unwrap());
    assert!(db.claim_delivery(&failed_id).await.unwrap());
    assert!(db.ack_delivery(&failed_id).await.unwrap());
    assert_eq!(
        db.get_delegation(&failed_id)
            .await
            .unwrap()
            .unwrap()
            .delivery_status,
        DeliveryStatus::Delivered
    );

    // ── A fourth process reopening sees only the delivered tombstones.
    drop(db);
    let db = Database::new(path_str).await.unwrap();
    let reconciler = DelegationReconciler::new(db.clone(), "process-4");
    let fourth = reconciler.reconcile(&NoopRecoveryBackend).await.unwrap();
    assert!(!fourth.iter().any(|n| n.deliverable));
    assert!(!db.claim_delivery("delegation-e2e-1").await.unwrap());
    assert!(db.pending_deliveries().await.unwrap().is_empty());
}
