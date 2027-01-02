pub mod announcement_window;
pub mod consolidation;
pub mod frames;
pub mod fsm;
pub mod llm_task;
pub mod sen_task;
pub mod speculation;
pub mod state;
pub mod tts_task;
pub mod turn_assembler;

pub use announcement_window::AnnouncementWindow;
pub use consolidation::{
    build_system_prompt, check_system_prompt_saturation, consolidation_task,
    run_consolidation_cycle,
};
pub use frames::{CONTROLLED_TURN_BASE, DispatchOrigin, PipelineFrame, PlaybackFeedback};
#[allow(unused_imports)]
pub use fsm::{PauseReason, PipelineState};
pub use llm_task::{llm_task, truncate_chars};
pub use sen_task::sen_task;
pub use speculation::{
    CachedAudio, PreSynthCache, SpeculationCue, SpeculationStore, StablePrefix,
    StablePrefixTracker, lexical_key, lexical_tokens,
};
pub use state::{LatencyEvent, LatencyStage, PipelineEvents};
pub use tts_task::{RemoteTtsTx, tts_task};
pub use turn_assembler::{
    AssembledTurn, LogicalTurnId, SegmentSpeech, SpeechAbortReason, TurnAssembler,
    TurnAssemblyMode, TurnDecision, TurnDecisionRequest,
};
