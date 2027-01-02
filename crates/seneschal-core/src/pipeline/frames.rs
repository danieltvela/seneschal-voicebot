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
///
/// Keep this below `2^53 - 1`: the Desktop UI stores utterance ids as
/// JavaScript numbers, and two consecutive ids above the safe-integer range
/// would deserialize to the same value and corrupt the transcript rows.
pub const CONTROLLED_TURN_BASE: u64 = 1 << 52;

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
#[cfg(test)]
mod js_safe_turn_id_tests {
    use super::*;

    #[test]
    fn consecutive_controller_ids_are_distinct_javascript_numbers() {
        const JS_MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
        const {
            assert!(CONTROLLED_TURN_BASE + 2 <= JS_MAX_SAFE_INTEGER);
        }
        let first = CONTROLLED_TURN_BASE | 1;
        let second = CONTROLLED_TURN_BASE | 2;
        assert_ne!(first, second);
    }
}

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
    ///
    /// Kept for wire compatibility with legacy callers; the live history
    /// contract uses [`PlaybackFeedback`] on a dedicated channel.
    PlaybackDone { utterance_id: u64 },

    /// System or background notification injected into the LLM as a system turn.
    ///
    /// `delivery_id` is the durable delegation ledger key for a recovered
    /// result (issue #8). It travels with the frame so the downstream pipeline
    /// can acknowledge exactly-once delivery after durable acceptance. Plain
    /// notifications carry `None`.
    SystemNotification {
        text: String,
        delivery_id: Option<String>,
    },

    /// Result from a background tool/agent, continuing a prior LLM turn.
    AgentResult {
        task: String,
        result: String,
        tool_call_id: Option<String>,
    },

    /// Text typed via TUI — treated as a user turn (no voice path).
    TextInput { text: String },
}

/// Feedback from the TTS actor to the LLM actor's session-history writer.
///
/// `SentencePlayed` is emitted only after local playback completed without
/// cancellation. Remote and headless paths retain their historical
/// "delivered" semantics because neither can prove acoustic playback.
/// `TurnSettled` is emitted when the TTS actor finishes draining a turn,
/// normally or through barge-in, and releases the LLM actor's history commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaybackFeedback {
    SentencePlayed { utterance_id: u64, sentence: String },
    TurnSettled { utterance_id: u64 },
}
