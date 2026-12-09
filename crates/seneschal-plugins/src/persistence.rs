//! Persist the active plugin in the same TOML file Settings writes.

use std::path::Path;

use anyhow::{Context, Result};

/// Set or clear `active_plugin` without disturbing comments or other keys.
pub fn persist_active_plugin(id: Option<&str>) -> Result<()> {
    let path = seneschal_common::settings::active_config_path()?;
    persist_active_plugin_at(&path, id)
}

fn persist_active_plugin_at(path: &Path, id: Option<&str>) -> Result<()> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let mut document = text
        .parse::<toml_edit::DocumentMut>()
        .context("Failed to parse the active TOML config")?;
    document["active_plugin"] = toml_edit::value(id.unwrap_or(""));
    write_atomic(path, &document.to_string())
}

fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.toml".to_string());
    let temp = parent.join(format!(".{file_name}.tmp.plugin.{}", std::process::id()));
    std::fs::write(&temp, contents)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&temp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_without_losing_comments_or_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seneschal.pro.toml");
        std::fs::write(&path, "# keep\nunknown = 1\n").unwrap();
        persist_active_plugin_at(&path, Some("focus")).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep"));
        assert!(text.contains("unknown = 1"));
        assert!(text.contains("active_plugin = \"focus\""));
        persist_active_plugin_at(&path, None).unwrap();
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("active_plugin = \"\"")
        );
    }
}
