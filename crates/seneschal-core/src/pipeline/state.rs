use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{Notify, broadcast};

use super::speculation::{PreSynthCache, SpeculationStore};

/// Ordered stages of the voice-turn latency chain.
///
/// These are emitted as real events, never inferred from sleeps, so tests and
/// diagnostics can wait on the exact stage instead of estimating elapsed time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LatencyStage {
    /// Local VAD/acoustic onset accepted by the speech path.
    VadOnset,
    /// Transcript accepted by the LLM actor (turn commit).
    Commit,
    /// First content token received from the LLM stream.
    FirstLlmToken,
    /// First sentence handed to the TTS actor.
    FirstSentence,
    /// First PCM chunk produced by the TTS stream.
    FirstSynthesisChunk,
    /// First chunk delivered to the audio output callback/sink.
    FirstAudioCallback,
    /// Turn finished.
    TurnDone,
}

/// One observed latency marker.
#[derive(Debug, Clone, Copy)]
pub struct LatencyEvent {
    pub utterance_id: u64,
    pub stage: LatencyStage,
    pub at: Instant,
}

/// Signals and events for inter-task communication.
pub struct PipelineEvents {
    /// BARGE_IN: VAD SpeechStart — all tasks must cancel current work.
    /// Payload is the utterance_id of the new speech that interrupted.
    pub barge_in_tx: broadcast::Sender<u64>,
    /// LLM_POST_FINISHED: the LLM has streamed its complete response.
    /// Still used by consolidation_task to reset the idle timer.
    pub llm_post_finished: Arc<Notify>,
    /// Private speculative answers shared between the speculation worker and
    /// the LLM actor. Entries are never visible to TUI/Control/history until
    /// promoted by an exact lexical final match.
    pub speculation: Arc<SpeculationStore>,
    /// First-clause PCM pre-synthesized by the speculation worker and consumed
    /// by `tts_task` only when its clause text matches.
    pub pre_synth: Arc<PreSynthCache>,
    /// Read-only latency markers for diagnostics and barrier-based tests.
    /// Sending is best-effort and never blocks or alters pipeline behavior.
    pub latency_tx: broadcast::Sender<LatencyEvent>,
}

impl Default for PipelineEvents {
    fn default() -> Self {
        Self::new()
    }
}

impl PipelineEvents {
    pub fn new() -> Self {
        let (barge_in_tx, _) = broadcast::channel(16);
        let (latency_tx, _) = broadcast::channel(64);
        Self {
            barge_in_tx,
            llm_post_finished: Arc::new(Notify::new()),
            speculation: Arc::new(SpeculationStore::new()),
            pre_synth: Arc::new(PreSynthCache::new()),
            latency_tx,
        }
    }

    /// Emit a latency marker at the current instant.
    pub fn emit_latency(&self, utterance_id: u64, stage: LatencyStage) {
        self.emit_latency_at(utterance_id, stage, Instant::now());
    }

    /// Emit a latency marker carrying an already-observed instant.
    pub fn emit_latency_at(&self, utterance_id: u64, stage: LatencyStage, at: Instant) {
        let _ = self.latency_tx.send(LatencyEvent {
            utterance_id,
            stage,
            at,
        });
    }
}
