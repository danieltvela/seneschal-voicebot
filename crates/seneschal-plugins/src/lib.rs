// seneschal-plugins — Plugin system for Seneschal.
//
// Provides plugin lifecycle management, manifest parsing, config overrides,
// MCP server spawning, and prompt injection for agent delegation.

pub mod config_overrides;
pub mod manager;
pub mod manifest;
pub mod mcp_spawner;
pub mod permissions;
pub mod persistence;
pub mod prompt_injection;

pub use config_overrides::{OriginalConfigSnapshot, PluginConfigOverrides};
pub use manager::PluginManager;
pub use manifest::{
    McpServerConfig, PluginAgentConfig, PluginManifest, PluginPromptConfig, PromptMode,
};
pub use mcp_spawner::SpawnedMcpServers;
pub use permissions::{prompt_replace_allowed, validate_for_activation, validate_manifest};
pub use persistence::persist_active_plugin;
pub use prompt_injection::{PluginPromptSections, build_plugin_prompt_section};
