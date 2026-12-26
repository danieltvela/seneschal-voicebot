//! Voice pipeline orchestration.
//!
//! The production hot path is intentionally linear:
//!
//! ```text
//! crates/asr emite SpeechStart / UtteranceReady / SpeechEnd
//!   → VoiceController (barge-in + turn gating)
//!   → LLM actor (streaming + tools + session)
//!   → sentence splitter
//!   → TTS actor (synthesis + playback)
//! ```
//!
//! `VoiceController` replaces the old `AudioEvents` handler and the
//! conversation state that lived in `main.rs`. The LLM, sentence and TTS
//! actors are the existing `seneschal-core` tasks, reused unchanged so tools
//! and session history keep working.

pub mod controller;
pub mod eot;
pub mod policy;
pub mod speculation;

#[cfg(test)]
mod tests;

pub use controller::{VoiceController, VoiceControllerDeps, VoiceInput};

use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use uuid::Uuid;

use tokio::sync::{RwLock, mpsc, watch};
use tracing::info;

use crate::config::Config;
use crate::db::Database;
use seneschal_common::ControlBroadcast;
use seneschal_common::events::ProactiveEvent;
use seneschal_common::settings::HotSettings;
use seneschal_common::tools::{SharedConversationMode, ToolRegistry};
use seneschal_common::tui_events::TuiEventTx;
use seneschal_core::audio::ambient_buffer::AmbientBuffer;
use seneschal_core::audio::filler::FillerController;
use seneschal_core::audio::output::AudioOutput;
use seneschal_core::llm::{LlmProvider, LlmSession};
use seneschal_core::pipeline::{
    AnnouncementWindow, PipelineEvents, PipelineFrame, PipelineState, RemoteTtsTx, llm_task,
    sen_task, tts_task,
};
use seneschal_core::stt::NoSpeechGate;
use seneschal_core::tts::TtsEngine;
use seneschal_extras::analysis::identity::IdentityAnalyzer;

/// Everything `main.rs` must hand to the pipeline once.
pub struct VoicePipelineDeps {
    pub events: Arc<PipelineEvents>,
    pub state_tx: Arc<watch::Sender<PipelineState>>,
    pub state_rx: watch::Receiver<PipelineState>,
    pub tui_tx: Option<TuiEventTx>,
    pub control_broadcast: Option<ControlBroadcast>,

    // LLM + tools + session history
    pub llm_session: Arc<Mutex<LlmSession>>,
    pub llm_client: Arc<dyn LlmProvider>,
    pub db: Database,
    pub session_id: Uuid,
    pub tools: Arc<Mutex<ToolRegistry>>,
    pub turn_commit_counter: Arc<AtomicU64>,
    pub proactive_tx: mpsc::Sender<ProactiveEvent>,
    pub filler_controller: Arc<FillerController>,
    pub llm_temperature: f32,
    pub llm_thinking: bool,
    pub t_llm_post_send: Arc<Mutex<Option<Instant>>>,

    // TTS + playback
    pub tts: Arc<RwLock<TtsEngine>>,
    pub tts_sample_rate: u32,
    pub audio_output: Arc<AudioOutput>,
    pub play_cancel: Arc<AtomicBool>,
    pub tts_muted: Arc<AtomicBool>,
    pub remote_tts_tx: RemoteTtsTx,
    pub announcement_window: Arc<Mutex<AnnouncementWindow>>,

    // Controller filters
    pub conv_mode: SharedConversationMode,
    pub ambient_buffer: Arc<Mutex<AmbientBuffer>>,
    pub no_speech_gate: NoSpeechGate,
    pub identity_analyzer: Option<Arc<Mutex<IdentityAnalyzer>>>,
    pub config: Config,
    pub hot_settings: Arc<Mutex<HotSettings>>,
    pub t_vad_end: Arc<Mutex<Option<Instant>>>,
    pub last_speech_at: Arc<Mutex<Instant>>,
    pub non_user_streak: Arc<Mutex<u8>>,
    pub source_sample_rate: u32,
}

/// Handles exposed to `main.rs` after the pipeline starts.
pub struct VoicePipelineHandle {
    /// Audio/speech/control input to the controller.
    pub input_tx: mpsc::Sender<VoiceInput>,
    /// The public frame channel used by TUI and Control for text input,
    /// notifications and agent results.
    pub transcript_tx: mpsc::Sender<PipelineFrame>,
}

/// Spawn the complete voice pipeline. The returned sender is the only channel
/// `main.rs` needs for the voice hot path.
pub fn start(deps: VoicePipelineDeps) -> VoicePipelineHandle {
    let (sentences_tx, sentences_rx) = mpsc::channel::<PipelineFrame>(64);
    let (llm_tx, llm_rx) = mpsc::channel::<PipelineFrame>(256);
    let (transcript_tx, transcript_rx) = mpsc::channel::<PipelineFrame>(16);
    let (playback_feedback_tx, playback_feedback_rx) =
        mpsc::unbounded_channel::<seneschal_core::pipeline::PlaybackFeedback>();
    let (voice_tx, voice_rx) = mpsc::channel::<VoiceInput>(64);
    let (speculation_tx, speculation_rx) = mpsc::channel(16);

    let tts_has_device = deps.audio_output.has_device();
    let tui_for_llm = deps.tui_tx.clone();
    let tui_for_tts = deps.tui_tx.clone();
    let control_for_llm = deps.control_broadcast.clone();

    // ── LLM stage: streaming + tools + session/DB ─────────────────────────────
    {
        let events = Arc::clone(&deps.events);
        let state_tx = Arc::clone(&deps.state_tx);
        let state_rx = deps.state_rx.clone();
        let sentences = sentences_tx.clone();
        let llm_out = llm_tx.clone();
        let t_llm_post_send = Arc::clone(&deps.t_llm_post_send);
        let session = Arc::clone(&deps.llm_session);
        let client = deps.llm_client.clone();
        let db = deps.db.clone();
        let session_id = deps.session_id;
        let tools = Arc::clone(&deps.tools);
        let turn_commit = Arc::clone(&deps.turn_commit_counter);
        let proactive = deps.proactive_tx.clone();
        let filler = Arc::clone(&deps.filler_controller);
        let temperature = deps.llm_temperature;
        let thinking = deps.llm_thinking;
        tokio::spawn(async move {
            llm_task(
                events,
                state_tx,
                state_rx,
                sentences,
                llm_out,
                transcript_rx,
                playback_feedback_rx,
                t_llm_post_send,
                session,
                client,
                db,
                session_id,
                tools,
                turn_commit,
                proactive,
                filler,
                temperature,
                thinking,
                tui_for_llm,
                control_for_llm,
            )
            .await;
        });
    }

    // ── Sentence stage ────────────────────────────────────────────────────────
    {
        let events = Arc::clone(&deps.events);
        let sentences = sentences_tx.clone();
        let t_vad_end = Arc::clone(&deps.t_vad_end);
        let t_llm_post_send = Arc::clone(&deps.t_llm_post_send);
        tokio::spawn(async move {
            sen_task(events, llm_rx, sentences, t_vad_end, t_llm_post_send).await;
        });
    }

    // ── TTS/playback stage ────────────────────────────────────────────────────
    {
        let events = Arc::clone(&deps.events);
        let state_tx = Arc::clone(&deps.state_tx);
        let t_vad_end = Arc::clone(&deps.t_vad_end);
        let tts = Arc::clone(&deps.tts);
        let output = Arc::clone(&deps.audio_output);
        let play_cancel = Arc::clone(&deps.play_cancel);
        let muted = Arc::clone(&deps.tts_muted);
        let announcement = Arc::clone(&deps.announcement_window);
        let remote = Arc::clone(&deps.remote_tts_tx);
        let sample_rate = deps.tts_sample_rate;
        let feedback_tx = playback_feedback_tx;
        tokio::spawn(async move {
            tts_task(
                events,
                state_tx,
                t_vad_end,
                sentences_rx,
                tts,
                output,
                sample_rate,
                play_cancel,
                muted,
                tts_has_device,
                tui_for_tts,
                announcement,
                remote,
                feedback_tx,
            )
            .await;
        });
    }

    // ── Private speculation worker ────────────────────────────────────────────
    // Prepars the LLM response and first TTS clause while the user finishes
    // speaking. It is invisible to TUI/Control/history/tools until the LLM
    // actor promotes it on an exact lexical final match.
    {
        let events = Arc::clone(&deps.events);
        let llm_client = Arc::clone(&deps.llm_client);
        let llm_session = Arc::clone(&deps.llm_session);
        let tools = Arc::clone(&deps.tools);
        let tts = Arc::clone(&deps.tts);
        let config = deps.config.clone();
        let temperature = deps.llm_temperature;
        let thinking = deps.llm_thinking;
        tokio::spawn(async move {
            speculation::speculation_task(
                events,
                speculation_rx,
                llm_client,
                llm_session,
                tools,
                tts,
                config,
                temperature,
                thinking,
            )
            .await;
        });
    }

    // ── Controller stage: STT events → one transcript per accepted turn ──────
    let playback_duck = deps.audio_output.duck_flag();
    let controller = VoiceController::new(VoiceControllerDeps {
        transcript_tx: transcript_tx.clone(),
        events: Arc::clone(&deps.events),
        state_tx: Arc::clone(&deps.state_tx),
        state_rx: deps.state_rx.clone(),
        tui_tx: deps.tui_tx.clone(),
        play_cancel: Arc::clone(&deps.play_cancel),
        announcement_window: Arc::clone(&deps.announcement_window),
        conv_mode: Arc::clone(&deps.conv_mode),
        ambient_buffer: Arc::clone(&deps.ambient_buffer),
        no_speech_gate: deps.no_speech_gate.clone(),
        identity_analyzer: deps.identity_analyzer.clone(),
        filler_controller: Some(Arc::clone(&deps.filler_controller)),
        playback_duck,
        config: deps.config.clone(),
        hot_settings: Arc::clone(&deps.hot_settings),
        t_vad_end: Arc::clone(&deps.t_vad_end),
        last_speech_at: Arc::clone(&deps.last_speech_at),
        non_user_streak: Arc::clone(&deps.non_user_streak),
        source_sample_rate: deps.source_sample_rate,
        speculation_tx: Some(speculation_tx),
    });
    tokio::spawn(controller.run(voice_rx));

    info!(
        target: "voice",
        "Voice pipeline started (controller → LLM → sentences → TTS)"
    );

    VoicePipelineHandle {
        input_tx: voice_tx,
        transcript_tx,
    }
}
