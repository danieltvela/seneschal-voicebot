//! Durable first-run state for the desktop onboarding wizard (issue #36).
//!
//! The marker lives in the Tauri shell, not in the daemon config: the wizard
//! records skips and completion for the *app setup*, while the TOML remains the
//! pipeline configuration. Secrets are never persisted here.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const ONBOARDING_STEPS: [&str; 6] =
    ["language", "llm", "backends", "models", "audio", "finish"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingState {
    pub version: u32,
    pub completed: bool,
    pub in_progress: bool,
    pub current_step: Option<String>,
    pub skipped_steps: Vec<String>,
}

impl Default for OnboardingState {
    fn default() -> Self {
        Self {
            version: 1,
            completed: false,
            in_progress: false,
            current_step: None,
            skipped_steps: Vec::new(),
        }
    }
}

impl OnboardingState {
    pub fn completed(&self) -> bool {
        self.completed
    }

    pub fn in_progress(&self) -> bool {
        self.in_progress
    }

    fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!(
                "unsupported onboarding state version {}",
                self.version
            ));
        }
        if let Some(step) = &self.current_step
            && !ONBOARDING_STEPS.contains(&step.as_str())
        {
            return Err(format!("unknown onboarding step '{step}'"));
        }
        for step in &self.skipped_steps {
            if !ONBOARDING_STEPS.contains(&step.as_str()) {
                return Err(format!("unknown skipped step '{step}'"));
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct OnboardingStore {
    path: PathBuf,
}

impl OnboardingStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// Missing state means "not completed yet"; a corrupt file is reset rather
    /// than trapping the app on the setup screen forever.
    pub fn load(&self) -> OnboardingState {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => match serde_json::from_str::<OnboardingState>(&text) {
                Ok(state) => match state.validate() {
                    Ok(()) => state,
                    Err(error) => {
                        tracing::warn!(target: "onboarding", "resetting invalid state: {error}");
                        OnboardingState::default()
                    }
                },
                Err(error) => {
                    tracing::warn!(target: "onboarding", "resetting unreadable state: {error}");
                    OnboardingState::default()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                OnboardingState::default()
            }
            Err(error) => {
                tracing::warn!(target: "onboarding", "could not read state: {error}");
                OnboardingState::default()
            }
        }
    }

    pub fn save(&self, state: &OnboardingState) -> Result<(), String> {
        state
            .validate()
            .map_err(|error| format!("invalid onboarding state: {error}"))?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
        }
        let text = serde_json::to_string_pretty(state)
            .map_err(|error| format!("failed to serialize onboarding state: {error}"))?;
        let temp = self
            .path
            .with_extension(format!("tmp.{}", std::process::id()));
        std::fs::write(&temp, text)
            .map_err(|error| format!("failed to write {}: {error}", temp.display()))?;
        std::fs::rename(&temp, &self.path)
            .map_err(|error| format!("failed to replace {}: {error}", self.path.display()))?;
        Ok(())
    }
}

/// Whether the app should show the wizard automatically.
///
/// Existing installs that predate the marker are treated as completed so an
/// upgrade never forces every user through setup again.
pub fn should_open_wizard(state: &OnboardingState, config_exists: bool) -> bool {
    !state.completed() && (state.in_progress() || !config_exists)
}

/// Write the smallest neutral config that lets Control start before models
/// exist. Only providers compiled into the desktop sidecar are selected:
/// macOS uses the native zero-download pair, Linux uses the local speech pair
/// installed by the wizard. No service URL is assumed here; a NeMo preset is
/// verified by the wizard before it can continue.
pub fn write_bootstrap_config(path: &Path) -> Result<(), String> {
    write_bootstrap_config_for(path, std::env::consts::OS)
}

pub fn write_bootstrap_config_for(path: &Path, platform: &str) -> Result<(), String> {
    if path.exists() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
    }
    let contents = if platform == "macos" {
        "# Created by desktop onboarding (issue #36)\n# Native macOS speech; no private defaults.\nstt_provider = \"speech\"\ntts_provider = \"avspeech\"\n"
    } else {
        "# Created by desktop onboarding (issue #36)\n# Local Linux speech; download models in the wizard or pick a NeMo preset.\nstt_provider = \"whisper\"\ntts_provider = \"kokoro\"\n"
    };
    write_private_atomic(path, contents)
}

/// Neutral voice-assistant prompt for the desktop onboarding wizard. Keep the
/// wording aligned with `seneschal_common::config::neutral_system_prompt`.
pub fn onboarding_prompt(language: &str, user_name: Option<&str>) -> String {
    let user_name = user_name.map(str::trim).filter(|name| !name.is_empty());
    let english = language.eq_ignore_ascii_case("en");
    let name_rule_es = match user_name {
        Some(name) => format!(
            "- Dirígete al usuario por su nombre ({name}) cuando sea natural; no uses títulos formales salvo que los pida."
        ),
        None => "- Dirígete al usuario de forma natural; usa su nombre solo si te lo ha dicho o si lo pide.".to_string(),
    };
    let name_rule_en = match user_name {
        Some(name) => format!(
            "- Address the user by name ({name}) when it sounds natural; avoid formal titles unless asked."
        ),
        None => "- Address the user naturally; use their name only if they told you or ask you to.".to_string(),
    };
    if english {
        format!(
            "You are Seneschal, a helpful and discreet voice assistant.\n\nLANGUAGE\n- Respond in the user's language. If they switch language, switch with them.\n{name_rule_en}\n\nRESPONSE STRUCTURE\n- Lead with the useful information, without preamble or filler.\n- If the answer is a single word or number, give it directly.\n- Default to one concise sentence; expand when the conversation asks for depth.\n\nSPEAKING STYLE\n- Plain text for speech: no markdown, lists, symbols, or emojis.\n- Do not always end with \"anything else?\"; ask only when you need clarification.\n- Brief humor only when it fits naturally.\n\nRULES\n- If you do not know something, say so directly. Do not invent.\n- Before destructive actions, describe them and ask for confirmation in one brief sentence.\n- If the user says \"stop\", \"enough\", or similar, go silent.\n- If a request is ambiguous, give the most likely interpretation in one sentence and stop.\n- If essential data is missing, state what is missing in one declarative sentence."
        )
    } else {
        format!(
            "Eres Seneschal, un asistente de voz útil y discreto.\n\nIDIOMA\n- Responde en el idioma del usuario. Si cambia de idioma, cambia con él.\n{name_rule_es}\n\nESTRUCTURA DE RESPUESTA\n- Empieza por la información útil, sin preámbulo ni relleno.\n- Si la respuesta es una sola palabra o un número, dalo directamente.\n- Por defecto, una frase concisa; amplía cuando la conversación pida profundidad.\n\nFORMA DE HABLAR\n- Texto plano para voz: sin markdown, listas, símbolos ni emojis.\n- No termines siempre con \"¿algo más?\"; pregunta solo si necesitas aclaración.\n- Humor o comentario breve solo cuando encaje de forma natural.\n\nREGLAS\n- Si no sabes algo, dilo directamente. No inventes.\n- Antes de acciones destructivas, descríbelas y pide confirmación en una frase breve.\n- Si el usuario dice \"para\", \"suficiente\" o similar, calla.\n- Si la petición es ambigua, da la interpretación más probable en una frase y detente.\n- Si faltan datos imprescindibles, indica qué falta en una frase declarativa."
        )
    }
}

/// Write `SENESCHAL.md` with a neutral prompt based on the wizard language and
/// optional user name. Existing user edits are only replaced when `overwrite`
/// is true (the wizard passes true only for generated onboarding prompts).
pub fn write_user_prompt(
    path: &Path,
    language: &str,
    user_name: Option<&str>,
    overwrite: bool,
) -> Result<(), String> {
    if path.exists() && !overwrite {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
    }
    write_private_atomic(path, &(onboarding_prompt(language, user_name) + "\n"))
}

fn write_private_atomic(path: &Path, contents: &str) -> Result<(), String> {
    let temp = path.with_extension(format!("tmp.{}", std::process::id()));
    std::fs::write(&temp, contents)
        .map_err(|error| format!("failed to write {}: {error}", temp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&temp, path)
        .map_err(|error| format!("failed to replace {}: {error}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_store() -> (PathBuf, OnboardingStore) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "seneschal-onboarding-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = OnboardingStore::new(dir.join("onboarding.json"));
        (dir, store)
    }

    #[test]
    fn missing_state_is_first_run_and_survives_save_reload() {
        let (_dir, store) = temp_store();
        assert_eq!(store.load(), OnboardingState::default());

        let mut state = store.load();
        state.in_progress = true;
        state.current_step = Some("models".to_string());
        state.skipped_steps = vec!["language".to_string()];
        store.save(&state).unwrap();

        let loaded = store.load();
        assert!(loaded.in_progress());
        assert_eq!(loaded.current_step.as_deref(), Some("models"));
        assert_eq!(loaded.skipped_steps, ["language"]);
    }

    #[test]
    fn invalid_state_is_reset_instead_of_blocking_setup() {
        let (_dir, store) = temp_store();
        std::fs::write(&store.path, "{not json").unwrap();
        assert_eq!(store.load(), OnboardingState::default());

        std::fs::write(&store.path, r#"{"version":2}"#).unwrap();
        assert_eq!(store.load(), OnboardingState::default());
    }

    #[test]
    fn wizard_opens_for_first_run_and_in_progress_but_not_legacy_installs() {
        let mut state = OnboardingState::default();
        assert!(should_open_wizard(&state, false));
        assert!(!should_open_wizard(&state, true), "legacy install");

        state.in_progress = true;
        assert!(should_open_wizard(&state, true), "resumable first run");

        state.completed = true;
        state.in_progress = false;
        assert!(!should_open_wizard(&state, true), "completed marker");
    }

    fn temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "seneschal-onboarding-config-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn bootstrap_config_matches_the_platform_and_is_idempotent() {
        let dir = temp_dir();
        let path = dir.join("config.toml");
        write_bootstrap_config(&path).unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        if std::env::consts::OS == "macos" {
            assert!(contents.contains("stt_provider = \"speech\""));
            assert!(contents.contains("tts_provider = \"avspeech\""));
        } else {
            assert!(contents.contains("stt_provider = \"whisper\""));
            assert!(contents.contains("tts_provider = \"kokoro\""));
        }
        assert!(!contents.contains("tesla"));
        assert!(!contents.contains("8025"));
        assert!(!contents.contains("Daniel"));
        assert!(!contents.contains("nemotron"));

        std::fs::write(&path, "# user config\n").unwrap();
        write_bootstrap_config(&path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# user config\n");
    }

    #[test]
    fn bootstrap_config_is_capability_aware_for_both_platforms() {
        let dir = temp_dir();
        let mac = dir.join("mac.toml");
        write_bootstrap_config_for(&mac, "macos").unwrap();
        let mac_text = std::fs::read_to_string(&mac).unwrap();
        assert!(mac_text.contains("stt_provider = \"speech\""));
        assert!(mac_text.contains("tts_provider = \"avspeech\""));

        let linux = dir.join("linux.toml");
        write_bootstrap_config_for(&linux, "linux").unwrap();
        let linux_text = std::fs::read_to_string(&linux).unwrap();
        assert!(linux_text.contains("stt_provider = \"whisper\""));
        assert!(linux_text.contains("tts_provider = \"kokoro\""));
        assert!(!linux_text.contains("nemotron"));
        assert!(!linux_text.contains("openai"));
    }

    #[test]
    fn onboarding_prompt_is_neutral_and_uses_language_and_name() {
        let es = onboarding_prompt("es", Some("Lucía"));
        assert!(es.contains("Eres Seneschal"));
        assert!(es.contains("Lucía"));
        assert!(!es.contains("Daniel"));
        assert!(!es.contains(concat!("Al", "fred")));
        let en = onboarding_prompt("en", None);
        assert!(en.contains("You are Seneschal"));
        assert!(!en.contains("señor"));

        let dir = temp_dir();
        let path = dir.join("SENESCHAL.md");
        write_user_prompt(&path, "en", Some("Alex"), false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("Alex"));
        std::fs::write(&path, "custom prompt\n").unwrap();
        write_user_prompt(&path, "en", None, false).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "custom prompt\n");
    }
}
