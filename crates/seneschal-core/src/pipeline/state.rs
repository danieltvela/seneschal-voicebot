use std::sync::Arc;
use tokio::sync::{Notify, broadcast};

use super::speculation::{PreSynthCache, SpeculationStore};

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
}

impl Default for PipelineEvents {
    fn default() -> Self {
        Self::new()
    }
}

impl PipelineEvents {
    pub fn new() -> Self {
        let (barge_in_tx, _) = broadcast::channel(16);
        Self {
            barge_in_tx,
            llm_post_finished: Arc::new(Notify::new()),
            speculation: Arc::new(SpeculationStore::new()),
            pre_synth: Arc::new(PreSynthCache::new()),
        }
    }
}
