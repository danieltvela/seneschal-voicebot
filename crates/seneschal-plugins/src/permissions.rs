//! Plugin activation gates.
//!
//! `requires_permissions` was historically parsed but never enforced. This
//! module makes it explicit: a permission must be present in
//! `SENECHAL_PLUGIN_PERMISSIONS` (comma-separated), and a
//! `prompt.mode = "replace"` plugin requires `SENECHAL_ALLOW_PROMPT_REPLACE=1`.

use std::collections::HashSet;

use crate::manifest::{PluginManifest, PromptMode};

pub fn validate_manifest(
    manifest: &PluginManifest,
    allowed_permissions: &HashSet<String>,
    allow_prompt_replace: bool,
) -> Result<(), String> {
    let missing: Vec<&str> = manifest
        .requires_permissions
        .iter()
        .filter(|permission| !allowed_permissions.contains(permission.as_str()))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "El plugin '{}' requiere permisos no autorizados: {}. Configura SENECHAL_PLUGIN_PERMISSIONS.",
            manifest.name,
            missing.join(", ")
        ));
    }
    if manifest.prompt.mode == PromptMode::Replace && !allow_prompt_replace {
        return Err(format!(
            "El plugin '{}' usa prompt.mode=replace. Autorízalo explícitamente con SENECHAL_ALLOW_PROMPT_REPLACE=1.",
            manifest.name
        ));
    }
    Ok(())
}

pub fn configured_permissions() -> HashSet<String> {
    std::env::var("SENECHAL_PLUGIN_PERMISSIONS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|permission| !permission.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn prompt_replace_allowed() -> bool {
    matches!(
        std::env::var("SENECHAL_ALLOW_PROMPT_REPLACE").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

pub fn validate_for_activation(manifest: &PluginManifest) -> Result<(), String> {
    validate_manifest(
        manifest,
        &configured_permissions(),
        prompt_replace_allowed(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{PluginPromptConfig, PromptMode};

    fn manifest(permissions: &[&str], mode: PromptMode) -> PluginManifest {
        PluginManifest {
            name: "demo".into(),
            assistant_name: "Demo".into(),
            description: "demo".into(),
            version: "1".into(),
            prompt: PluginPromptConfig {
                mode,
                content: "x".into(),
                prepend: false,
            },
            mcp_servers: Vec::new(),
            agents: Vec::new(),
            requires_permissions: permissions.iter().map(|p| p.to_string()).collect(),
        }
    }

    #[test]
    fn missing_permission_is_rejected() {
        let allowed = HashSet::new();
        let error = validate_manifest(&manifest(&["network"], PromptMode::Append), &allowed, false)
            .unwrap_err();
        assert!(error.contains("network"));
    }

    #[test]
    fn replace_prompt_requires_explicit_gate() {
        let allowed = HashSet::new();
        assert!(validate_manifest(&manifest(&[], PromptMode::Replace), &allowed, false).is_err());
        assert!(validate_manifest(&manifest(&[], PromptMode::Replace), &allowed, true).is_ok());
    }
}
