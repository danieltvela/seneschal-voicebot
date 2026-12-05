/// How a voice transcript reached the LLM actor.
///
/// Internal to the Rust pipeline: it never crosses the Control/Desktop wire
/// schema. Legacy frames keep the historical pending-user append/reconcile
/// heuristic in `llm_task`; controller-owned and agent-owned frames carry text
/// that is already final for this turn, so they always start a distinct user
/// message.
/// Controller-owned turn ids live above this bit. The LLM actor reserves
/// lower values for its own counter (text/system frames and legacy callers),
/// and `0` remains the manual barge-in wildcard.
pub const CONTROLLED_TURN_BASE: u64 = 1 << 63;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DispatchOrigin {
    /// Legacy `AudioEvents` frames: may append to a pending user message.
    #[default]
    Legacy,
    /// The production `VoiceController`: every accepted final is its own turn.
    VoiceController,
    /// A logical turn assembled across one or more acoustic segments.
    AgentOwned,
}

/// Typed messages that flow between pipeline actors.
///
/// Each variant carries an `utterance_id` so every stage of a single
/// user turn can be correlated in logs and latency metrics.
#[derive(Debug, Clone)]
pub enum PipelineFrame {
    /// STT completed: transcript ready for the LLM actor.
    ///
    /// The production controller mints a monotonic turn id in the high
    /// namespace; the LLM actor reuses it (and reserves `0` for text/system
    /// frames) so barge-in cancellation can be correlated end to end.
    TranscriptReady {
        utterance_id: u64,
        text: String,
        origin: DispatchOrigin,
    },

    /// A single streamed token from the LLM.
    LLMToken { utterance_id: u64, token: String },

    /// LLM stream finished; carries the full concatenated response.
    ///
    /// `end_of_turn` is `true` only for the frame that closes the spoken turn
    /// (the TTS actor returns to `PipelineState::Idle`). Mid-turn flushes — e.g.
    /// between a foreground tool's narration and its follow-up answer — set it
    /// to `false` so the FSM does not leave `Speaking` prematurely.
    LLMResponseDone {
        utterance_id: u64,
        full_text: String,
        end_of_turn: bool,
    },

    /// A complete sentence ready for TTS synthesis.
    SentenceReady { utterance_id: u64, sentence: String },

    /// TTS playback of the last sentence for an utterance has finished.
    PlaybackDone { utterance_id: u64 },

    /// System or background notification injected into the LLM as a system turn.
    SystemNotification { text: String },

    /// Result from a background tool/agent, continuing a prior LLM turn.
    AgentResult {
        task: String,
        result: String,
        tool_call_id: Option<String>,
    },

    /// Text typed via TUI — treated as a user turn (no voice path).
    TextInput { text: String },
}
