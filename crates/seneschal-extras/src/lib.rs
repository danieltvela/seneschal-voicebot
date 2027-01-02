// seneschal-extras — Optional/unstable features for Seneschal.
//
// Catch-all crate for daemons, visual awareness, advanced tools, and
// agent bridging that are not part of the core voice pipeline.

pub mod agent_bridge;
pub mod analysis;
pub mod conversation_mode;
pub mod daemon;
pub mod deep_research;
pub mod deep_worker_bridge;
pub mod delegation_recovery;
pub mod device_controls;
pub mod device_monitor;
pub mod doctor;
pub mod eyes;
pub mod management_tool;
pub mod mcp_manage;
pub mod permission_tool;
pub mod personal_context;
pub mod plugin_manage;
pub mod prompt_build;
pub mod recover_historical_context;
pub mod run_agent;
pub mod screen_capture;
pub mod self_help;
pub mod skills;
pub mod subtask;
pub mod switch_plugin;
pub mod take_screenshot;

// Re-export Tool trait so `super::Tool` works in submodules.
pub use seneschal_common::tools::Tool;

// Commonly used types
pub use agent_bridge::{register_plugin_agent_tools, resolve_plugin_agents};
pub use conversation_mode::{GetConversationModeTool, SetConversationModeTool};
pub use daemon::{AcpKeepAliveDaemon, InferenceDaemon};
pub use deep_research::DeepResearchTool;
pub use deep_worker_bridge::RunAgentToolDelegate;
pub use delegation_recovery::{DelegationReconciler, ListDelegationsTool};
pub use device_controls::{
    DeviceControlDevice, DeviceControlEvent, DeviceControlsSnapshot, DeviceControlsStatus,
};
pub use doctor::{DiagnosticStatus, DoctorReport, DoctorTool, GuidedFix};
pub use eyes::EyesDaemon;
pub use management_tool::ManagementTool;
pub use mcp_manage::{MCP_WORKER_GUIDANCE, McpManageTool, McpService};
pub use permission_tool::RespondAgentPermissionTool;
pub use personal_context::{PERSONAL_CONTEXT_WORKER_GUIDANCE, PersonalContextTool};
pub use plugin_manage::{PLUGIN_WORKER_GUIDANCE, PluginManageTool, PluginService};
pub use prompt_build::SetPromptBuildTool;
pub use recover_historical_context::RecoverHistoricalContextTool;
pub use run_agent::{
    ActiveTask, AgentTaskHandle, PendingInteractionEntry, RunAgentTool, TaskState,
};
pub use self_help::{
    ActionPolicySnapshot, AgentSnapshot, BuzzSnapshot, McpSnapshot, PresentationSnapshot,
    ProviderSnapshot, RuntimeCapabilities, SELF_HELP_WORKER_GUIDANCE, SelfHelpTool,
};
pub use seneschal_common::tools::ConversationMode;
pub use skills::{
    SKILLS_WORKER_GUIDANCE, SkillListTool, SkillManageTool, SkillService, SkillViewTool,
};
pub use subtask::{ListTasksTool, SubtaskTracker};
pub use switch_plugin::SwitchPluginTool;
pub use take_screenshot::TakeScreenshotTool;
