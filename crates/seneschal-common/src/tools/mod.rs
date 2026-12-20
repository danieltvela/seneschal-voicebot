// Tool trait and ToolRegistry — shared types extracted from src/tools/mod.rs.
// Individual tool implementations stay in their respective crates.
pub mod subtask;

use std::collections::HashMap;

/// Whether prompt-build mode is active and what the current prompt text is.
#[derive(Debug, Clone, PartialEq)]
pub enum PromptBuildState {
    Inactive,
    Active { prompt: String },
}

impl PromptBuildState {
    pub fn is_active(&self) -> bool {
        matches!(self, PromptBuildState::Active { .. })
    }

    pub fn prompt_text(&self) -> Option<&str> {
        match self {
            PromptBuildState::Active { prompt } => Some(prompt),
            _ => None,
        }
    }
}

/// Whether Seneschal is actively listening or only responding to its wake word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConversationMode {
    /// Default — responds to the enrolled user's voice normally.
    Active,
    /// Quiet mode activated automatically (silence timer or non-user streak).
    Ambient,
    /// Quiet mode activated explicitly by the user via the tool.
    AmbientLocked,
}

impl ConversationMode {
    /// Stable token used by the Control API (`/control/state` and SSE).
    pub fn wire_token(self) -> &'static str {
        match self {
            ConversationMode::Active => "active",
            ConversationMode::Ambient => "ambient",
            ConversationMode::AmbientLocked => "ambient_locked",
        }
    }

    /// Parse a stable Control wire token.
    pub fn from_wire_token(token: &str) -> Option<Self> {
        match token {
            "active" => Some(ConversationMode::Active),
            "ambient" => Some(ConversationMode::Ambient),
            "ambient_locked" => Some(ConversationMode::AmbientLocked),
            _ => None,
        }
    }
}

/// Observable conversation-mode state shared by the audio loop, tools, TUI and
/// Control. Every production mutation must go through [`Self::update`],
/// [`Self::compare_and_set`] or [`Self::set`] so a real transition is published
/// to subscribers (SSE, TUI, future clients) exactly once and in order.
#[derive(Debug)]
pub struct ConversationModeHandle {
    current: Mutex<ConversationMode>,
    tx: tokio::sync::watch::Sender<ConversationMode>,
}

impl ConversationModeHandle {
    pub fn new(initial: ConversationMode) -> Self {
        let (tx, _) = tokio::sync::watch::channel(initial);
        Self {
            current: Mutex::new(initial),
            tx,
        }
    }

    pub fn get(&self) -> ConversationMode {
        *self.current.lock().unwrap()
    }

    /// Atomically derive the next mode from the current one.
    ///
    /// The closure runs under the mode lock and returns `None` to refuse the
    /// change. A real transition is published to the watch channel *before*
    /// the lock is released, so subscribers can never observe a newer value
    /// before an older one (the previous implementation dropped the guard
    /// before `send_replace`, which let concurrent publishers reorder the
    /// observable state).
    pub fn update<F>(&self, f: F) -> bool
    where
        F: FnOnce(ConversationMode) -> Option<ConversationMode>,
    {
        let mut current = self.current.lock().unwrap();
        let Some(next) = f(*current) else {
            return false;
        };
        if next == *current {
            return false;
        }
        *current = next;
        // `send_replace` keeps the latest value even with no live subscribers,
        // so a late observer still sees the current state instead of a stale
        // pre-transition one.
        self.tx.send_replace(next);
        true
    }

    /// Set `next` only when the current mode is still `expected`.
    ///
    /// Used by automatic transitions that must not overwrite an explicit user
    /// choice (for example `AmbientLocked`) made after their snapshot.
    pub fn compare_and_set(&self, expected: ConversationMode, next: ConversationMode) -> bool {
        self.update(|current| (current == expected).then_some(next))
    }

    /// Set the mode. Returns `true` only when the value actually changed; an
    /// identical set is a no-op and publishes nothing.
    pub fn set(&self, next: ConversationMode) -> bool {
        self.update(|_| Some(next))
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<ConversationMode> {
        self.tx.subscribe()
    }
}

/// Shared handle used throughout the pipeline.
pub type SharedConversationMode = Arc<ConversationModeHandle>;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tracing::info;

use subtask::SubtaskTracker;

/// A tool the LLM can invoke by name.
#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    /// JSON Schema for this tool's parameters (OpenAI function-calling format).
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    /// If true, runs in background and delivers result via ProactiveEvent.
    fn is_background(&self) -> bool {
        false
    }
    /// If true, suppresses any LLM response after tool execution.
    fn is_silent(&self) -> bool {
        false
    }
    /// Execute the tool with optional args.
    async fn run(&self, args: &str) -> String;

    /// Execute the tool with a cooperative cancellation token.
    ///
    /// The deep worker loop (issue #236) executes tools through this entry
    /// point so long-running work can be aborted by barge-in or timeout.
    /// The default ignores the token and runs the tool to completion —
    /// override it when the tool can abort early.
    async fn run_with_cancel(
        &self,
        args: &str,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> String {
        self.run(args).await
    }
}

/// Registry of available tools and tool-call parser.
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
    cached_tool_defs: Mutex<Option<Vec<serde_json::Value>>>,
    /// Tracks background tool executions.
    pub subtask_tracker: Arc<SubtaskTracker>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
            cached_tool_defs: Mutex::new(None),
            subtask_tracker: Arc::new(SubtaskTracker::new()),
        }
    }

    /// Register the built-in list_tasks tool that queries the subtask tracker.
    pub fn register_list_tasks(&mut self) {
        let tracker = Arc::clone(&self.subtask_tracker);
        self.register(subtask::ListTasksTool::new(tracker));
    }

    /// Register a tool that has already been wrapped in an `Arc`.
    ///
    /// Lets callers keep a handle to the same instance (e.g. the deep worker's
    /// agent delegate holds the `RunAgentTool` while the registry serves it).
    pub fn register_arc(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
        *self.cached_tool_defs.lock().unwrap() = None;
    }

    /// Register a tool by value.
    pub fn register(&mut self, tool: impl Tool + 'static) {
        self.register_arc(Arc::new(tool));
    }

    pub fn unregister(&mut self, name: &str) -> bool {
        let removed = self.tools.remove(name).is_some();
        if removed {
            *self.cached_tool_defs.lock().unwrap() = None;
        }
        removed
    }

    pub fn list_registered(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn tool_definitions(&self) -> Vec<serde_json::Value> {
        {
            let cache = self.cached_tool_defs.lock().unwrap();
            if let Some(ref cached) = *cache {
                return cached.clone();
            }
        }
        let defs = self
            .tools
            .values()
            .map(|t| {
                serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": t.name(),
                        "description": t.description(),
                        "parameters": t.parameters(),
                    }
                })
            })
            .collect::<Vec<_>>();
        *self.cached_tool_defs.lock().unwrap() = Some(defs.clone());
        defs
    }

    pub fn system_prompt_section(&self) -> String {
        if self.tools.is_empty() {
            return String::new();
        }
        let mut section = String::from(
            "\n\nREGLA DE NARRACIÓN ANTES DE HERRAMIENTAS: \
             Para consultas rápidas, llama primero a la herramienta y responde con el resultado sin frase previa. \
             Solo si la acción tarda de forma perceptible o cambia el estado del sistema, escribe primero una frase breve \
             en texto natural que describa lo que vas a hacer (por ejemplo: \"Buscando en internet...\", \"Abriendo la aplicación\"). \
             Después de escribir la frase, llama a la herramienta inmediatamente. \
             NUNCA simules ni finjas el resultado de una acción — siempre llama a la herramienta real.",
        );
        if self.tools.contains_key("current_time") {
            section.push_str(
                "\n\nREGLA ESPECÍFICA PARA current_time: \
                 Si el usuario pregunta explícitamente por la hora, fecha, día u hora actual, \
                 DEBES llamar a la herramienta current_time EN CADA OCASIÓN, \
                 sin importar cuán recientemente la hayas usado. \
                 Nunca respondas de memoria ni inventes la fecha.",
            );
        }
        if self.tools.contains_key("seneschal_help") {
            section.push_str(
                "\n\nREGLA ESPECÍFICA PARA seneschal_help: \
                 Cuando el usuario pregunte cómo usar, configurar, cambiar o diagnosticar \
                 Seneschal, o qué capacidades tiene, llama a seneschal_help antes de \
                 responder. No inventes ajustes, comandos ni integraciones; si la guía no \
                 lo cubre, dilo. Distingue entre una función documentada y una disponible \
                 ahora mismo.",
            );
        }
        if self.tools.contains_key("seneschal_doctor") {
            section.push_str(
                "\n\nREGLA ESPECÍFICA PARA seneschal_doctor: \
                 Cuando el usuario pregunte por qué algo no funciona o pida un diagnóstico, \
                 llama a seneschal_doctor y explica sus resultados. No inventes causas. Es \
                 una herramienta de solo lectura: no modifica ajustes.",
            );
        }
        if self.tools.contains_key("seneschal_manage") {
            section.push_str(
                "\n\nREGLA ESPECÍFICA PARA seneschal_manage: \
                 Usa prepare para mostrar el diff antes de cambiar un ajuste. No puedes \
                 aprobar tus propios cambios: el usuario debe aprobar el change_id con \
                 `seneschal --approve-management <id>` o desde Control. Aplica solo después \
                 de esa aprobación y usa rollback si el resultado falla.",
            );
        }
        section
    }

    pub fn parse_tool_call(&self, text: &str) -> Option<(String, String)> {
        let start = text.find("<tool_call>")?;
        let after = &text[start + "<tool_call>".len()..];
        let end = after.find("</tool_call>")?;
        let content = after[..end].trim();

        let (name, args) = match content.find(':') {
            Some(pos) => (
                content[..pos].trim().to_string(),
                content[pos + 1..].trim().to_string(),
            ),
            None => (content.to_string(), String::new()),
        };

        self.tools.contains_key(&name).then_some((name, args))
    }

    pub fn is_background(&self, name: &str) -> bool {
        self.tools
            .get(name)
            .map(|t| t.is_background())
            .unwrap_or(false)
    }

    pub fn get_tool(&self, name: &str) -> Option<&dyn Tool> {
        self.tools.get(name).map(|t| t.as_ref())
    }

    pub fn get_tool_arc(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub async fn execute(&self, name: &str, args: &str) -> String {
        let tool = match self.tools.get(name) {
            Some(t) => Arc::clone(t),
            None => {
                info!(target: "tools", "Unknown tool requested: {}", name);
                return format!("Unknown tool: {name}");
            }
        };
        info!(target: "tools", "Executing tool: {} args={}", name, args);
        tool.run(args).await
    }
}

#[cfg(test)]
mod conversation_mode_tests {
    use super::*;

    #[test]
    fn wire_tokens_round_trip_exactly() {
        for mode in [
            ConversationMode::Active,
            ConversationMode::Ambient,
            ConversationMode::AmbientLocked,
        ] {
            assert_eq!(
                ConversationMode::from_wire_token(mode.wire_token()),
                Some(mode)
            );
        }
        assert_eq!(ConversationMode::from_wire_token("locked"), None);
        assert_eq!(ConversationMode::from_wire_token(""), None);
    }

    #[test]
    fn active_is_the_default_initial_state() {
        let handle = ConversationModeHandle::new(ConversationMode::Active);
        assert_eq!(handle.get(), ConversationMode::Active);
        assert_eq!(*handle.subscribe().borrow(), ConversationMode::Active);
    }

    #[test]
    fn real_changes_notify_once_and_noop_sets_do_not_publish() {
        let handle = ConversationModeHandle::new(ConversationMode::Active);
        let mut rx = handle.subscribe();

        assert!(handle.set(ConversationMode::Ambient));
        assert!(rx.has_changed().expect("watch channel open"));
        assert_eq!(*rx.borrow_and_update(), ConversationMode::Ambient);

        assert!(!handle.set(ConversationMode::Ambient));
        assert!(!rx.has_changed().expect("watch channel open"));

        assert!(handle.set(ConversationMode::Active));
        assert!(rx.has_changed().expect("watch channel open"));
        assert_eq!(*rx.borrow_and_update(), ConversationMode::Active);
    }

    #[test]
    fn latest_value_survives_without_subscribers() {
        let handle = ConversationModeHandle::new(ConversationMode::Active);
        assert!(handle.set(ConversationMode::AmbientLocked));
        let rx = handle.subscribe();
        assert_eq!(*rx.borrow(), ConversationMode::AmbientLocked);
    }

    #[test]
    fn compare_and_set_only_applies_to_the_expected_value() {
        let handle = ConversationModeHandle::new(ConversationMode::Active);
        let mut rx = handle.subscribe();

        assert!(handle.compare_and_set(ConversationMode::Active, ConversationMode::Ambient));
        assert_eq!(handle.get(), ConversationMode::Ambient);
        assert!(rx.has_changed().expect("watch channel open"));
        assert_eq!(*rx.borrow_and_update(), ConversationMode::Ambient);

        // The user switched to AmbientLocked after an automatic path took its
        // snapshot: the automatic Active→Ambient transition must not overwrite it.
        assert!(!handle.compare_and_set(ConversationMode::Active, ConversationMode::Ambient));
        assert_eq!(handle.get(), ConversationMode::Ambient);
        assert!(!rx.has_changed().expect("watch channel open"));
    }

    #[test]
    fn update_refuses_none_and_noops() {
        let handle = ConversationModeHandle::new(ConversationMode::Active);

        assert!(!handle.update(|_| None));
        assert_eq!(handle.get(), ConversationMode::Active);

        assert!(!handle.update(|_| Some(ConversationMode::Active)));
        assert_eq!(handle.get(), ConversationMode::Active);

        assert!(handle.update(|current| {
            (current == ConversationMode::Active).then_some(ConversationMode::AmbientLocked)
        }));
        assert_eq!(handle.get(), ConversationMode::AmbientLocked);
    }

    /// The published watch value must always match the guarded current value,
    /// even with concurrent updaters. The previous implementation released the
    /// mutex before `send_replace`, so two publishers could reach subscribers
    /// out of order and leave the watch channel stale.
    #[test]
    fn published_value_matches_current_under_concurrent_updates() {
        use std::sync::Arc;
        use std::thread;

        for _ in 0..100 {
            let handle = Arc::new(ConversationModeHandle::new(ConversationMode::Active));
            let rx = handle.subscribe();
            let mut threads = Vec::new();
            for _ in 0..4 {
                let handle = Arc::clone(&handle);
                threads.push(thread::spawn(move || {
                    for _ in 0..100 {
                        handle.update(|current| {
                            Some(match current {
                                ConversationMode::Active => ConversationMode::Ambient,
                                ConversationMode::Ambient | ConversationMode::AmbientLocked => {
                                    ConversationMode::Active
                                }
                            })
                        });
                    }
                }));
            }
            for thread in threads {
                thread.join().expect("updater thread");
            }
            assert_eq!(
                *rx.borrow(),
                handle.get(),
                "watch channel diverged from the guarded current value"
            );
        }
    }
}
