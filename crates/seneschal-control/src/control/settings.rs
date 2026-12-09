//! Settings service re-export.
//!
//! The implementation lives in `seneschal-settings` so Control, the desktop,
//! and agent-facing management tools share one validator, writer and hot-apply
//! path.

pub use seneschal_settings::{SettingsService, SharedTtsEngine};

#[cfg(test)]
pub(crate) mod tests {
    pub(crate) fn config_env_lock() -> &'static std::sync::Mutex<()> {
        seneschal_settings::config_env_lock()
    }
}
