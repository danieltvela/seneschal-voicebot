use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use seneschal_common::config::parse_wake_words;
use seneschal_common::settings::HotSettings;
use seneschal_common::tools::{ConversationMode, SharedConversationMode, Tool};

/// Tool that lets the LLM switch Seneschal between Active and Ambient mode.
pub struct SetConversationModeTool {
    mode: SharedConversationMode,
}

impl SetConversationModeTool {
    pub fn new(mode: SharedConversationMode) -> Self {
        Self { mode }
    }
}

#[async_trait]
impl Tool for SetConversationModeTool {
    fn name(&self) -> &str {
        "set_conversation_mode"
    }

    fn description(&self) -> &str {
        "Cambia el modo de escucha del asistente entre Active y Ambient. \
         Úsala cuando el usuario pida un cambio: mode='ambient' para silencio, \
         modo espera, duerme, go to sleep, activa el modo ambiente; \
         mode='active' para conversación, despierta, wake up, vuelve al modo activo. \
         SIEMPRE llama a esta herramienta inmediatamente — nunca simules el cambio."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["active", "ambient"],
                    "description": "'ambient' to go quiet, 'active' to resume normal listening"
                }
            },
            "required": ["mode"]
        })
    }

    async fn run(&self, args: &str) -> String {
        let mode_str = serde_json::from_str::<serde_json::Value>(args)
            .ok()
            .and_then(|v| v["mode"].as_str().map(|s| s.to_lowercase()))
            .unwrap_or_else(|| args.trim().to_lowercase());

        let new_mode = if mode_str.contains("ambient") || mode_str.contains("sleep") {
            ConversationMode::AmbientLocked
        } else if mode_str.contains("active")
            || mode_str.contains("wake")
            || mode_str.contains("despierta")
            || mode_str.contains("conversation")
            || mode_str.contains("conversación")
        {
            ConversationMode::Active
        } else {
            // Never silently switch to Active on malformed input.
            return "No mode change: expected mode='ambient' or mode='active'. \
                    No cambié el modo: usa mode='ambient' o mode='active'."
                .to_string();
        };

        let msg = match new_mode {
            ConversationMode::AmbientLocked => "Ambient mode activated.",
            ConversationMode::Active => "Active mode restored.",
            ConversationMode::Ambient => unreachable!(),
        };

        self.mode.set(new_mode);
        msg.to_string()
    }
}

/// Tool that reports the authoritative current conversation mode.
pub struct GetConversationModeTool {
    mode: SharedConversationMode,
    hot_settings: Arc<Mutex<HotSettings>>,
}

impl GetConversationModeTool {
    pub fn new(mode: SharedConversationMode, hot_settings: Arc<Mutex<HotSettings>>) -> Self {
        Self { mode, hot_settings }
    }
}

#[async_trait]
impl Tool for GetConversationModeTool {
    fn name(&self) -> &str {
        "get_conversation_mode"
    }

    fn description(&self) -> &str {
        "Devuelve el modo de escucha actual (Active, Ambient o AmbientLocked) y \
         la palabra de activación configurada. Úsala cuando el usuario pregunte \
         «¿en qué modo estás?», «¿estás en modo ambiente?», «which mode are you in?» \
         o «are you listening?». Respeta el estado real: nunca adivines ni simules."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn run(&self, _args: &str) -> String {
        let hot = self.hot_settings.lock().unwrap().clone();
        conversation_mode_status(self.mode.get(), &hot)
    }
}

/// Compose the concise, localized mode report. No tutorial and no repeated
/// spoken explanation: it only describes the current state and how to return.
pub fn conversation_mode_status(mode: ConversationMode, hot: &HotSettings) -> String {
    let spanish = hot.language.to_ascii_lowercase().starts_with("es");
    let words = wake_words_disjunction(hot, spanish);
    match (spanish, mode) {
        (true, ConversationMode::Active) => {
            "Estás en modo activo: el usuario principal puede hablar sin palabra de activación."
                .to_string()
        }
        (false, ConversationMode::Active) => {
            "You are in Active mode: the main user can speak without a wake word.".to_string()
        }
        (true, ConversationMode::Ambient) => {
            format!("Estás en modo ambiente (automático). Para volver al modo activo, di {words}.")
        }
        (false, ConversationMode::Ambient) => {
            format!("You are in Ambient mode (automatic). To return to Active mode, say {words}.")
        }
        (true, ConversationMode::AmbientLocked) => {
            format!("Estás en modo ambiente bloqueado. Para volver al modo activo, di {words}.")
        }
        (false, ConversationMode::AmbientLocked) => {
            format!("You are in Ambient locked mode. To return to Active mode, say {words}.")
        }
    }
}

/// Render the configured aliases as a localized disjunction.
///
/// The wake-word gate accepts **any** alias, so instructions must not read as a
/// single comma-separated phrase ("say «seneschal, senescal»"), which implies the
/// user has to say both. Examples: `«seneschal» o «senescal»`,
/// `"seneschal" or "senescal"`, `"seneschal", "senescal", or "mayordomo"`.
fn wake_words_disjunction(hot: &HotSettings, spanish: bool) -> String {
    let words = parse_wake_words(&hot.wake_word);
    let words = if words.is_empty() {
        vec!["seneschal".to_string()]
    } else {
        words
    };
    let quoted: Vec<String> = words
        .iter()
        .map(|word| {
            if spanish {
                format!("«{word}»")
            } else {
                format!("\"{word}\"")
            }
        })
        .collect();
    let (last, rest) = quoted.split_last().expect("at least one alias");
    if rest.is_empty() {
        return last.clone();
    }
    if spanish {
        format!("{} o {last}", rest.join(", "))
    } else if rest.len() > 1 {
        format!("{}, or {last}", rest.join(", "))
    } else {
        format!("{} or {last}", rest.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handle(mode: ConversationMode) -> SharedConversationMode {
        Arc::new(seneschal_common::ConversationModeHandle::new(mode))
    }

    fn hot(language: &str, wake_word: &str) -> Arc<Mutex<HotSettings>> {
        Arc::new(Mutex::new(HotSettings {
            language: language.to_string(),
            wake_word: wake_word.to_string(),
        }))
    }

    #[tokio::test]
    async fn get_reports_every_mode_without_mutating_it() {
        for (mode, needle) in [
            (ConversationMode::Active, "modo activo"),
            (ConversationMode::Ambient, "modo ambiente (automático)"),
            (ConversationMode::AmbientLocked, "modo ambiente bloqueado"),
        ] {
            let shared = handle(mode);
            let tool = GetConversationModeTool::new(Arc::clone(&shared), hot("es", "seneschal"));
            let reply = tool.run("{}").await;
            assert!(reply.contains(needle), "{reply}");
            assert_eq!(shared.get(), mode);
        }
    }

    #[tokio::test]
    async fn get_explains_aliases_as_a_disjunction() {
        let shared = handle(ConversationMode::Ambient);
        let tool =
            GetConversationModeTool::new(Arc::clone(&shared), hot("es", "seneschal,senescal"));
        let reply = tool.run("{}").await;
        assert!(reply.contains("di «seneschal» o «senescal»."), "{reply}");
        assert!(
            !reply.contains("«seneschal, senescal»"),
            "the alias list must not read as one phrase: {reply}"
        );

        let tool = GetConversationModeTool::new(
            handle(ConversationMode::AmbientLocked),
            hot("en", "seneschal,senescal"),
        );
        let reply = tool.run("{}").await;
        assert!(
            reply.contains("say \"seneschal\" or \"senescal\"."),
            "{reply}"
        );
        assert!(
            !reply.contains("\"seneschal, senescal\""),
            "the alias list must not read as one phrase: {reply}"
        );
    }

    #[tokio::test]
    async fn get_disjunction_handles_three_aliases() {
        let tool = GetConversationModeTool::new(
            handle(ConversationMode::Ambient),
            hot("en", "seneschal,senescal,mayordomo"),
        );
        let reply = tool.run("{}").await;
        assert!(
            reply.contains("say \"seneschal\", \"senescal\", or \"mayordomo\"."),
            "{reply}"
        );
    }

    #[tokio::test]
    async fn active_status_does_not_demand_a_wake_word() {
        let tool =
            GetConversationModeTool::new(handle(ConversationMode::Active), hot("en", "mayordomo"));
        let reply = tool.run("{}").await;
        assert!(reply.contains("without a wake word"), "{reply}");
        assert!(!reply.contains("say \"mayordomo\""), "{reply}");
    }

    #[tokio::test]
    async fn english_status_is_concise_and_has_no_tutorial() {
        let tool =
            GetConversationModeTool::new(handle(ConversationMode::Ambient), hot("en", "seneschal"));
        let reply = tool.run("{}").await;
        assert!(reply.contains("Ambient mode (automatic)"), "{reply}");
        assert!(reply.contains("say \"seneschal\""), "{reply}");
        assert!(
            !reply.to_ascii_lowercase().contains("onboarding"),
            "{reply}"
        );
    }

    #[tokio::test]
    async fn set_ambient_locks_and_set_active_restores() {
        let shared = handle(ConversationMode::Active);
        let tool = SetConversationModeTool::new(Arc::clone(&shared));
        let reply = tool.run(r#"{"mode":"ambient"}"#).await;
        assert_eq!(shared.get(), ConversationMode::AmbientLocked);
        assert_eq!(reply, "Ambient mode activated.");

        let reply = tool.run(r#"{"mode":"active"}"#).await;
        assert_eq!(shared.get(), ConversationMode::Active);
        assert_eq!(reply, "Active mode restored.");
    }

    #[tokio::test]
    async fn malformed_set_input_leaves_the_mode_unchanged() {
        let shared = handle(ConversationMode::AmbientLocked);
        let tool = SetConversationModeTool::new(Arc::clone(&shared));
        let reply = tool.run("nonsense").await;
        assert_eq!(shared.get(), ConversationMode::AmbientLocked);
        assert!(reply.contains("No mode change"), "{reply}");
    }

    #[test]
    fn registry_definitions_expose_both_tools_and_bilingual_intents() {
        let shared = handle(ConversationMode::Active);
        let settings = hot("es", "seneschal");
        let mut registry = seneschal_common::ToolRegistry::new();
        registry.register(SetConversationModeTool::new(Arc::clone(&shared)));
        registry.register(GetConversationModeTool::new(
            Arc::clone(&shared),
            Arc::clone(&settings),
        ));

        let defs = registry.tool_definitions();
        let by_name = |name: &str| {
            defs.iter()
                .find(|def| def["function"]["name"] == name)
                .expect(name)
        };
        let get = by_name("get_conversation_mode");
        let set = by_name("set_conversation_mode");
        for needle in [
            "¿en qué modo estás?",
            "which mode are you in?",
            "are you listening?",
        ] {
            assert!(
                get["function"]["description"]
                    .as_str()
                    .unwrap()
                    .contains(needle)
            );
        }
        for needle in [
            "modo ambiente",
            "go to sleep",
            "vuelve al modo activo",
            "wake up",
        ] {
            assert!(
                set["function"]["description"]
                    .as_str()
                    .unwrap()
                    .contains(needle)
            );
        }
    }
}
