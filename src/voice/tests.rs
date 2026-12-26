//! Integration tests for the voice pipeline wrapper.
//!
//! They spawn the real `llm_task` / `sen_task` / `tts_task` and the new
//! controller, with a scripted LLM, an in-memory tool registry and the mock
//! TTS backend. No network, audio hardware or real models are required.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::sync::{RwLock, mpsc, watch};
use uuid::Uuid;

use crate::db::Database;
use crate::voice::{VoiceInput, VoicePipelineDeps, start as start_voice_pipeline};
use seneschal_common::events::ProactiveEvent;
use seneschal_common::settings::HotSettings;
use seneschal_common::tools::{ConversationMode, ConversationModeHandle, Tool, ToolRegistry};
use seneschal_common::tui_events::{InputSource, TuiEvent};
use seneschal_core::audio::ambient_buffer::AmbientBuffer;
use seneschal_core::audio::filler::FillerController;
use seneschal_core::audio::output::AudioOutput;
use seneschal_core::llm::{LlmProvider, LlmSession, Message, RequestOptions, StreamToken};
use seneschal_core::pipeline::{
    AnnouncementWindow, CONTROLLED_TURN_BASE, DispatchOrigin, PipelineEvents, PipelineFrame,
    PipelineState,
};
use seneschal_core::stt::{NoSpeechGate, SpeechEvent, TranscriptionQuality};
use seneschal_core::tts::TtsEngine;
use seneschal_core::tts::mock_tts::MockTts;
use tempfile::TempDir;

enum Script {
    Tokens(Vec<StreamToken>),
    /// Keep the stream open with no tokens so barge-in has something to cancel.
    Hang,
}

struct MockLlm {
    scripts: Mutex<VecDeque<Script>>,
    stream_calls: AtomicUsize,
    requests: Mutex<Vec<Vec<serde_json::Value>>>,
}

impl MockLlm {
    fn new(scripts: Vec<Script>) -> Self {
        Self {
            scripts: Mutex::new(scripts.into()),
            stream_calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn take_script(&self) -> Script {
        self.stream_calls.fetch_add(1, Ordering::SeqCst);
        self.scripts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Script::Tokens(vec![]))
    }
}

#[async_trait]
impl LlmProvider for MockLlm {
    fn provider_name(&self) -> &'static str {
        "mock"
    }

    async fn stream(
        &self,
        messages: &[serde_json::Value],
        _tools: &[serde_json::Value],
        _options: RequestOptions,
    ) -> anyhow::Result<(mpsc::Receiver<StreamToken>, tokio::task::JoinHandle<()>)> {
        self.requests.lock().unwrap().push(messages.to_vec());
        let script = self.take_script();
        let (tx, rx) = mpsc::channel::<StreamToken>(16);
        let handle = match script {
            Script::Tokens(tokens) => tokio::spawn(async move {
                for token in tokens {
                    if tx.send(token).await.is_err() {
                        return;
                    }
                }
            }),
            Script::Hang => tokio::spawn(async move {
                // Keep the receiver alive until the stream is aborted by
                // barge-in. Holding the sender keeps `recv()` pending.
                tokio::time::sleep(Duration::from_secs(60)).await;
                drop(tx);
            }),
        };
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

struct EchoTool {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Echo a value."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {"value": {"type": "string"}},
            "required": ["value"]
        })
    }

    async fn run(&self, args: &str) -> String {
        self.calls.fetch_add(1, Ordering::SeqCst);
        format!("echo:{args}")
    }
}

struct Harness {
    _tempdir: TempDir,
    input_tx: mpsc::Sender<VoiceInput>,
    transcript_tx: mpsc::Sender<PipelineFrame>,
    session: Arc<Mutex<LlmSession>>,
    db: Database,
    session_id: Uuid,
    captured: Arc<Mutex<Vec<String>>>,
    tui_rx: mpsc::UnboundedReceiver<TuiEvent>,
    state_rx: watch::Receiver<PipelineState>,
    events: Arc<PipelineEvents>,
    llm: Arc<MockLlm>,
    _proactive_rx: mpsc::Receiver<ProactiveEvent>,
}

fn rejection_quality(text: &str) -> TranscriptionQuality {
    TranscriptionQuality {
        text: text.to_string(),
        no_speech_prob: 0.0,
        avg_logprob: -0.5,
        compression_ratio: 1.2,
    }
}

async fn harness(scripts: Vec<Script>, tools: Arc<Mutex<ToolRegistry>>) -> Harness {
    let (mock_tts, captured) = MockTts::new();
    harness_with_tts(scripts, tools, mock_tts, captured).await
}

async fn harness_with_tts(
    scripts: Vec<Script>,
    tools: Arc<Mutex<ToolRegistry>>,
    mock_tts: MockTts,
    captured: Arc<Mutex<Vec<String>>>,
) -> Harness {
    let tempdir = TempDir::new().unwrap();
    let db = Database::new(tempdir.path().join("voice.db").to_str().unwrap())
        .await
        .unwrap();
    let session_id = db.get_or_create_session().await.unwrap();

    let mut config = seneschal_common::config::Config::embedded_defaults();
    config.speaker_enabled = false;
    config.turn_policy = "legacy".to_string();
    config.llm_system_prompt = "You are a test assistant.".to_string();

    let session = Arc::new(Mutex::new(LlmSession::new(&config.llm_system_prompt)));
    let llm = Arc::new(MockLlm::new(scripts));
    let (proactive_tx, proactive_rx) = mpsc::channel::<ProactiveEvent>(8);
    let (tui_tx, tui_rx) = mpsc::unbounded_channel::<TuiEvent>();
    let events = Arc::new(PipelineEvents::new());
    let (state_tx, state_rx) = watch::channel(PipelineState::Idle);
    let announcement_window = Arc::new(Mutex::new(AnnouncementWindow::new()));
    let conv_mode = Arc::new(ConversationModeHandle::new(ConversationMode::Active));
    let ambient_buffer = Arc::new(Mutex::new(AmbientBuffer::new(30, 3)));
    let play_cancel = Arc::new(AtomicBool::new(false));
    let tts_muted = Arc::new(AtomicBool::new(false));
    let tts_rate = 22_050;
    let output = Arc::new(AudioOutput::null());
    let tts = Arc::new(RwLock::new(TtsEngine::Mock(mock_tts)));
    let filler = Arc::new(FillerController::new(Arc::clone(&output), tts_rate));
    let hot_settings = Arc::new(Mutex::new(HotSettings {
        language: config.language.clone(),
        wake_word: config.wake_word.clone(),
    }));
    let turn_commit_counter = Arc::new(AtomicU64::new(0));
    let t_vad_end = Arc::new(Mutex::new(None));
    let t_llm_post_send = Arc::new(Mutex::new(None));
    let last_speech_at = Arc::new(Mutex::new(Instant::now()));
    let non_user_streak = Arc::new(Mutex::new(0u8));
    let remote_tts_tx = Arc::new(tokio::sync::Mutex::new(None));

    let handle = start_voice_pipeline(VoicePipelineDeps {
        events: Arc::clone(&events),
        state_tx: Arc::new(state_tx),
        state_rx: state_rx.clone(),
        tui_tx: Some(tui_tx),
        control_broadcast: None,
        llm_session: Arc::clone(&session),
        llm_client: llm.clone(),
        db: db.clone(),
        session_id,
        tools,
        turn_commit_counter,
        proactive_tx,
        filler_controller: filler,
        llm_temperature: 0.0,
        llm_thinking: false,
        t_llm_post_send,
        tts,
        tts_sample_rate: tts_rate,
        audio_output: output,
        play_cancel: Arc::clone(&play_cancel),
        tts_muted,
        remote_tts_tx,
        announcement_window,
        conv_mode,
        ambient_buffer,
        no_speech_gate: NoSpeechGate::default(),
        identity_analyzer: None,
        config,
        hot_settings,
        t_vad_end,
        last_speech_at,
        non_user_streak,
        source_sample_rate: 16_000,
    });

    // Barrier: controller, llm_task, sen_task and tts_task all subscribe to
    // barge_in_tx as their first action. Without this a test can broadcast
    // before the actor exists and lose the cancellation.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while events.barge_in_tx.receiver_count() < 4 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "pipeline actors did not subscribe to barge_in_tx (receivers={})",
            events.barge_in_tx.receiver_count()
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    Harness {
        _tempdir: tempdir,
        input_tx: handle.input_tx.clone(),
        transcript_tx: handle.transcript_tx,
        session,
        db,
        session_id,
        captured,
        tui_rx,
        state_rx,
        events,
        llm,
        _proactive_rx: proactive_rx,
    }
}

impl Harness {
    async fn send_utterance(&self, seq: u64, text: &str) {
        self.input_tx
            .send(VoiceInput::Speech(SpeechEvent::SpeechStart {
                segment_seq: seq,
            }))
            .await
            .unwrap();
        self.input_tx
            .send(VoiceInput::Speech(SpeechEvent::UtteranceReady {
                segment_seq: seq,
                audio: Arc::new(vec![0.1; 1600]),
                trailing_silence: 0,
            }))
            .await
            .unwrap();
        self.input_tx
            .send(VoiceInput::Speech(SpeechEvent::SpeechEnd {
                segment_seq: seq,
                quality: rejection_quality(text),
            }))
            .await
            .unwrap();
    }

    async fn wait_until<F>(&self, what: &str, mut predicate: F) -> anyhow::Result<()>
    where
        F: FnMut(&Self) -> bool,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if predicate(self) {
                return Ok(());
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn messages(&self) -> Vec<serde_json::Value> {
        self.session.lock().unwrap().messages.clone()
    }
}

fn empty_tools() -> Arc<Mutex<ToolRegistry>> {
    Arc::new(Mutex::new(ToolRegistry::new()))
}

#[tokio::test]
async fn transcript_reaches_llm_tts_and_history() {
    let h = harness(
        vec![Script::Tokens(vec![StreamToken::Content("Hola.".into())])],
        empty_tools(),
    )
    .await;

    h.send_utterance(1, "buenos días").await;

    h.wait_until("assistant response", |h| {
        let messages = h.messages();
        messages
            .iter()
            .any(|m| m["role"] == "assistant" && m["content"].as_str() == Some("Hola."))
    })
    .await
    .unwrap();
    h.wait_until("mock TTS capture", |h| {
        h.captured.lock().unwrap().iter().any(|s| s == "Hola.")
    })
    .await
    .unwrap();

    let messages = h.messages();
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], "buenos días");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"], "Hola.");

    let (_, history) = h.db.get_session_context(h.session_id, 10).await.unwrap();
    assert!(
        history
            .iter()
            .any(|(role, content)| role == "Assistant" && content == "Hola."),
        "assistant turn must be persisted"
    );

    // The pipeline returns to Idle after the end-of-turn frame.
    h.wait_until("idle state", |h| {
        matches!(*h.state_rx.borrow(), PipelineState::Idle)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn barge_in_cancels_hanging_llm_and_the_next_turn_answers() {
    let h = harness(
        vec![
            Script::Hang,
            Script::Tokens(vec![StreamToken::Content("Nueva respuesta.".into())]),
        ],
        empty_tools(),
    )
    .await;

    h.send_utterance(1, "primera pregunta").await;
    h.wait_until("thinking", |h| {
        matches!(*h.state_rx.borrow(), PipelineState::Thinking { .. })
    })
    .await
    .unwrap();

    // A new acoustic onset cancels the hanging stream. The controller keeps
    // the new utterance alive, so the following final starts a fresh turn.
    h.input_tx
        .send(VoiceInput::Speech(SpeechEvent::SpeechStart {
            segment_seq: 2,
        }))
        .await
        .unwrap();

    h.input_tx
        .send(VoiceInput::Speech(SpeechEvent::UtteranceReady {
            segment_seq: 2,
            audio: Arc::new(vec![0.1; 1600]),
            trailing_silence: 0,
        }))
        .await
        .unwrap();
    h.input_tx
        .send(VoiceInput::Speech(SpeechEvent::SpeechEnd {
            segment_seq: 2,
            quality: rejection_quality("segunda pregunta"),
        }))
        .await
        .unwrap();

    h.wait_until("new assistant answer", |h| {
        h.messages()
            .iter()
            .any(|m| m["role"] == "assistant" && m["content"].as_str() == Some("Nueva respuesta."))
    })
    .await
    .unwrap();

    // The barge-in must not leave the pipeline Thinking forever.
    h.wait_until("idle state", |h| {
        matches!(*h.state_rx.borrow(), PipelineState::Idle)
    })
    .await
    .unwrap();

    // An interruption must not merge two distinct user utterances. Both the
    // live session and SQLite history keep separate user rows.
    let messages = h.messages();
    let user_turns = messages.iter().filter(|m| m["role"] == "user").count();
    assert_eq!(
        user_turns, 2,
        "the interrupting utterance must be a separate user turn"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let (_, history) = h.db.get_session_context(h.session_id, 10).await.unwrap();
        let db_users = history.iter().filter(|(role, _)| role == "User").count();
        if db_users == 2 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "SQLite did not persist two separate user rows (got {db_users})"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn tool_call_executes_and_persists_the_exchange() {
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry.register(EchoTool {
        calls: Arc::clone(&tool_calls),
    });
    let tools = Arc::new(Mutex::new(registry));
    let mut h = harness(
        vec![
            Script::Tokens(vec![StreamToken::ToolCall {
                name: "echo".into(),
                args: r#"{"value":"hola"}"#.into(),
            }]),
            Script::Tokens(vec![StreamToken::Content("Listo.".into())]),
        ],
        tools,
    )
    .await;

    h.send_utterance(1, "usa la herramienta").await;

    h.wait_until("assistant final", |h| {
        h.messages()
            .iter()
            .any(|m| m["role"] == "assistant" && m["content"].as_str() == Some("Listo."))
    })
    .await
    .unwrap();
    assert_eq!(tool_calls.load(Ordering::SeqCst), 1);

    let messages = h.messages();
    assert!(
        messages
            .iter()
            .any(|m| { m["role"] == "assistant" && m.get("tool_calls").is_some() }),
        "assistant tool-call message must stay in the session"
    );
    assert!(
        messages
            .iter()
            .any(|m| m["role"] == "tool"
                && m["content"].as_str() == Some(r#"echo:{"value":"hola"}"#)),
        "tool result must be added to the session"
    );

    // TUI compatibility: the tool call is surfaced as a TuiEvent.
    let mut saw_tool = false;
    while let Ok(event) = h.tui_rx.try_recv() {
        if matches!(event, TuiEvent::ToolCall { ref name, .. } if name == "echo") {
            saw_tool = true;
        }
    }
    assert!(saw_tool, "TUI must receive the ToolCall event");
}

#[tokio::test]
async fn queued_transcript_and_its_cancel_never_reach_the_llm() {
    let h = harness(
        vec![Script::Tokens(vec![StreamToken::Content(
            "no debe salir.".into(),
        )])],
        empty_tools(),
    )
    .await;
    // Give the actors their subscriptions before broadcasting.
    tokio::time::sleep(Duration::from_millis(20)).await;

    let turn_id = CONTROLLED_TURN_BASE | 1;
    // Queue the cancellation first so it is definitely in the actor's deferred
    // queue when the transcript is decoded.
    h.events.barge_in_tx.send(turn_id).ok();
    h.transcript_tx
        .try_send(PipelineFrame::TranscriptReady {
            utterance_id: turn_id,
            text: "cancélame".into(),
            origin: DispatchOrigin::VoiceController,
        })
        .unwrap();

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        h.llm.stream_calls.load(Ordering::SeqCst),
        0,
        "a turn cancelled before Thinking must never call the LLM"
    );
    assert!(
        !h.messages().iter().any(|m| m["role"] == "assistant"),
        "no assistant response may be generated"
    );
}

#[tokio::test]
async fn empty_final_never_calls_the_llm() {
    let h = harness(vec![], empty_tools()).await;
    h.send_utterance(1, "   ").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(h.llm.stream_calls.load(Ordering::SeqCst), 0);
    assert!(matches!(*h.state_rx.borrow(), PipelineState::Idle));
}

/// A barge-in must commit only sentences whose playback completed. The second
/// sentence is held before playback, so "Primera." is audible and "Segunda."
/// is not; the next LLM request must contain the former and omit the latter
/// and the still-buffered "Tercera.".
struct GateRelease(Arc<AtomicBool>);

impl Drop for GateRelease {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn barge_in_commits_only_completed_sentences_to_history() {
    let (mock_tts, captured, gate) = MockTts::gated_after(1);
    let _gate_release = GateRelease(Arc::clone(&gate));
    let h = harness_with_tts(
        vec![
            Script::Tokens(vec![StreamToken::Content(
                "Primera. Segunda. Tercera. ".into(),
            )]),
            Script::Tokens(vec![StreamToken::Content("Otra respuesta.".into())]),
        ],
        empty_tools(),
        mock_tts,
        captured,
    )
    .await;

    h.send_utterance(1, "primera pregunta").await;
    h.wait_until("first sentence played and second held", |h| {
        let captured = h.captured.lock().unwrap();
        captured.iter().any(|s| s == "Primera.") && captured.iter().any(|s| s == "Segunda.")
    })
    .await
    .unwrap();

    h.events.barge_in_tx.send(0).ok();
    gate.store(true, Ordering::SeqCst);

    h.wait_until("audible assistant prefix committed", |h| {
        h.messages().iter().any(|m| m["role"] == "assistant")
    })
    .await
    .unwrap();

    let assistants: Vec<_> = h
        .messages()
        .into_iter()
        .filter(|m| m["role"] == "assistant")
        .collect();
    assert_eq!(assistants.len(), 1);
    assert_eq!(assistants[0]["content"], "Primera.");

    let (_, history) = h.db.get_session_context(h.session_id, 20).await.unwrap();
    let db_assistants: Vec<_> = history
        .iter()
        .filter(|(role, _)| role == "Assistant")
        .map(|(_, text)| text.as_str())
        .collect();
    assert_eq!(db_assistants, vec!["Primera."]);

    // The next prompt snapshots the session after the settled commit, so the
    // model only sees what the user actually heard.
    h.send_utterance(2, "segunda pregunta").await;
    h.wait_until("second LLM request", |h| {
        h.llm.requests.lock().unwrap().len() >= 2
    })
    .await
    .unwrap();
    let second_request = h.llm.requests.lock().unwrap()[1].clone();
    let body = serde_json::to_string(&second_request).unwrap();
    assert!(body.contains("Primera."), "audible text missing: {body}");
    assert!(
        !body.contains("Segunda."),
        "interrupted sentence leaked into prompt: {body}"
    );
    assert!(
        !body.contains("Tercera."),
        "queued sentence leaked into prompt: {body}"
    );

    h.wait_until("second answer committed", |h| {
        h.messages()
            .iter()
            .any(|m| m["role"] == "assistant" && m["content"].as_str() == Some("Otra respuesta."))
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ready_speculation_with_matching_final_promotes_without_second_llm_request() {
    let h = harness(vec![], empty_tools()).await;
    let key = seneschal_core::pipeline::lexical_key("buenos días");
    h.events.speculation.begin(&key, 1);
    assert!(
        h.events
            .speculation
            .complete(&key, 1, "Respuesta rápida.".into())
    );

    h.send_utterance(1, "buenos días").await;
    h.wait_until("speculative answer played and committed", |h| {
        h.captured
            .lock()
            .unwrap()
            .iter()
            .any(|s| s == "Respuesta rápida.")
            && h.messages().iter().any(|m| {
                m["role"] == "assistant" && m["content"].as_str() == Some("Respuesta rápida.")
            })
    })
    .await
    .unwrap();
    assert_eq!(
        h.llm.stream_calls.load(Ordering::SeqCst),
        0,
        "promoted speculation must skip the second LLM request"
    );
}

#[tokio::test]
async fn mismatched_speculation_is_discarded_and_normal_llm_runs() {
    let h = harness(
        vec![Script::Tokens(vec![StreamToken::Content(
            "Respuesta normal.".into(),
        )])],
        empty_tools(),
    )
    .await;
    let key = seneschal_core::pipeline::lexical_key("buenos días");
    h.events.speculation.begin(&key, 1);
    assert!(
        h.events
            .speculation
            .complete(&key, 1, "Respuesta especulativa.".into())
    );

    h.send_utterance(1, "buenas tardes").await;
    h.wait_until("normal answer committed", |h| {
        h.messages()
            .iter()
            .any(|m| m["role"] == "assistant" && m["content"].as_str() == Some("Respuesta normal."))
    })
    .await
    .unwrap();
    assert_eq!(h.llm.stream_calls.load(Ordering::SeqCst), 1);
    assert!(
        !h.captured
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.contains("especulativa")),
        "discarded speculation must never reach TTS"
    );
}

#[tokio::test]
async fn speculation_worker_generates_private_answer_that_the_final_promotes() {
    let h = harness(
        vec![Script::Tokens(vec![StreamToken::Content(
            "Respuesta privada.".into(),
        )])],
        empty_tools(),
    )
    .await;

    h.input_tx
        .send(VoiceInput::Speech(SpeechEvent::SpeechStart {
            segment_seq: 1,
        }))
        .await
        .unwrap();
    h.input_tx
        .send(VoiceInput::Speech(SpeechEvent::Speech(
            seneschal_core::stt::PartialTranscript::new(1, 1, "hola que"),
        )))
        .await
        .unwrap();
    h.input_tx
        .send(VoiceInput::Speech(SpeechEvent::Speech(
            seneschal_core::stt::PartialTranscript::new(1, 2, "hola que tal"),
        )))
        .await
        .unwrap();
    h.input_tx
        .send(VoiceInput::Speech(SpeechEvent::UtteranceReady {
            segment_seq: 1,
            audio: Arc::new(vec![0.1; 1_600]),
            trailing_silence: 0,
        }))
        .await
        .unwrap();

    h.wait_until("speculation request started", |h| {
        h.llm.stream_calls.load(Ordering::SeqCst) == 1
    })
    .await
    .unwrap();
    h.wait_until("speculative answer ready", |h| {
        h.events.speculation.is_ready_for_final("hola que tal")
    })
    .await
    .unwrap();
    assert!(
        !matches!(*h.state_rx.borrow(), PipelineState::Speaking { .. }),
        "speculation must not reach playback before the final"
    );
    assert!(
        !h.messages().iter().any(|m| m["role"] == "assistant"),
        "speculation must not touch session history"
    );
    assert_eq!(
        h.captured.lock().unwrap().len(),
        1,
        "the first clause should be pre-synthesized once, privately"
    );

    h.input_tx
        .send(VoiceInput::Speech(SpeechEvent::SpeechEnd {
            segment_seq: 1,
            quality: rejection_quality("hola que tal."),
        }))
        .await
        .unwrap();

    h.wait_until("speculative answer promoted and committed", |h| {
        h.messages().iter().any(|m| {
            m["role"] == "assistant" && m["content"].as_str() == Some("Respuesta privada.")
        })
    })
    .await
    .unwrap();
    assert_eq!(
        h.llm.stream_calls.load(Ordering::SeqCst),
        1,
        "only the speculative request should have called the LLM"
    );
    assert_eq!(
        h.captured.lock().unwrap().len(),
        1,
        "the cached first clause must not be synthesized a second time"
    );
}

#[tokio::test]
async fn tui_text_input_still_answers() {
    let mut h = harness(
        vec![Script::Tokens(vec![StreamToken::Content(
            "Respuesta escrita.".into(),
        )])],
        empty_tools(),
    )
    .await;

    h.transcript_tx
        .send(PipelineFrame::TextInput {
            text: "hola desde la tui".into(),
        })
        .await
        .unwrap();

    h.wait_until("assistant text answer", |h| {
        h.messages().iter().any(|m| {
            m["role"] == "assistant" && m["content"].as_str() == Some("Respuesta escrita.")
        })
    })
    .await
    .unwrap();

    // The TUI receives the user row with the text source.
    let mut saw_user = false;
    while let Ok(event) = h.tui_rx.try_recv() {
        if matches!(
            event,
            TuiEvent::UserMessage {
                source: InputSource::Text,
                ..
            }
        ) {
            saw_user = true;
        }
    }
    assert!(saw_user, "TUI must receive the typed user message");
}
