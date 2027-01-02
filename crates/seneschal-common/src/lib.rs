// seneschal-common — Shared types for the Seneschal voice AI pipeline.
//
// This crate provides the foundational types that ALL other crates need:
// - Config (environment-based configuration)
// - Database (SQLite persistence)
// - Tool trait + ToolRegistry (LLM-callable tool infrastructure)
// - i18n (multilingual notification templates)
//
// It is a leaf dependency — it does NOT depend on any other workspace crate.

pub mod acp_writer;
pub mod action_policy;
pub mod audio;
pub mod classifier;
pub mod config;
pub mod context_files;
pub mod control_broadcast;
pub mod db;
pub mod device_controls;
pub mod events;
pub mod gpu;
pub mod i18n;
pub mod permission;
pub mod presets;
pub mod settings;
pub mod stt_telemetry;
pub mod tools;
pub mod tui_events;

pub use action_policy::{
    ActionAuditRecord, ActionAuthorization, ActionClass, ActionPolicyService, ActionRequest,
    ContentOrigin, PermissionPolicy, PolicyDecisionKind, PolicyEvaluation,
    approval_timeout_from_env, scope_provenance,
};
pub use audio::TtsAudioPacket;
pub use context_files::{
    ContextFiles, ContextUndo, MemoryRecord, MigrationReport, ProfileRecord, RuleRecord,
};
pub use control_broadcast::{ControlBroadcast, ControlEvent};
pub use stt_telemetry::{PartialShadowReport, PartialTranscript};

// Re-export the most commonly used types for convenience.
pub use classifier::{
    ClassifierForceMode, ClassifierLevel, ClassifierPipeline, ClassifyResult, Intent,
    build_classifier,
};
pub use config::Config;
pub use config::SeneschalEnv;
pub use config::neutral_system_prompt;
pub use db::Database;
pub use device_controls::{
    DeviceButton, DeviceControlAction, DeviceControlBindings, MAX_NOTIFY_MESSAGE_CHARS,
};
pub use events::{PluginPromptSections, PluginSwitchEvent, ProactiveEvent};
pub use permission::{
    HttpPermissionResult, PermissionDecision, PermissionGate, PermissionOptionWire,
    PermissionPhase, PermissionSlotView, ResolveOutcome, VoiceClaim, find_allow_option_id,
    find_deny_option_id, map_transcript_to_option_id, mint_authorization_id,
    permission_options_from_acp_json,
};
pub use presets::{OnboardingPreset, PresetChoice, PresetConfig};
pub use tools::PromptBuildState;
pub use tools::Tool;
pub use tools::ToolRegistry;
pub use tools::{ConversationMode, ConversationModeHandle, SharedConversationMode};
