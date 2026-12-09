//! Context packaging for the native deep worker (concierge).
//!
//! The engine remains independent from the voice session and the personal
//! context files: the binary installs a [`TaskContextProvider`] that can read
//! those stores and return an immutable snapshot per task.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;

/// Immutable context captured when a task is accepted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskContextSnapshot {
    /// Profile, immutable rules and active memories, already rendered.
    pub personal_context: String,
    /// Session summary and a bounded number of recent user/assistant turns.
    pub conversation_context: String,
    /// Optional language hint for the final answer.
    pub language: Option<String>,
}

impl TaskContextSnapshot {
    pub fn is_empty(&self) -> bool {
        self.personal_context.trim().is_empty() && self.conversation_context.trim().is_empty()
    }
}

/// Source of per-task context. Implementations must return owned strings and
/// must not hold locks across the returned snapshot.
#[async_trait]
pub trait TaskContextProvider: Send + Sync {
    async fn snapshot(&self, task: &str) -> TaskContextSnapshot;
}

/// Build a stable system-prompt block for the native concierge.
pub fn render_system_context(
    system_prompt: &str,
    ctx: &TaskContextSnapshot,
    has_specialists: bool,
) -> String {
    let mut out = system_prompt.to_string();
    if !ctx.personal_context.trim().is_empty() {
        out.push_str("\n\n## CONTEXTO PERSONAL (USO INTERNO)\n\n");
        out.push_str(ctx.personal_context.trim());
        out.push('\n');
    }
    out.push_str(
        "\n\n## ROUTING\n\
         Resuelve localmente las consultas que puedas responder o completar con las \
         herramientas nativas (búsqueda rápida, lectura de ficheros, calendario y archivo \
         histórico). No tienes acceso directo a las herramientas internas del taller. \
         Si no hay un especialista adecuado, continúa con tus capacidades nativas y explica \
         cualquier límite real.\n",
    );
    if has_specialists {
        out.push_str(
            "\nUsa `run_agent` una sola vez por especialidad y solo cuando la tarea \
             necesite una capacidad del taller que no tengas. Espera su resultado y \
             resume para el usuario. No repitas un handoff que ya falló o quedó incierto \
             sin una decisión explícita.\n",
        );
    } else {
        out.push_str(
            "\nNo hay especialistas externos registrados. No inventes un handoff: \
             completa la tarea con herramientas nativas o informa del límite.\n",
        );
    }
    out
}

/// Build the user message carrying the task plus bounded conversation context.
pub fn render_task_message(task: &str, ctx: &TaskContextSnapshot) -> String {
    let mut out = String::new();
    if let Some(language) = &ctx.language
        && !language.trim().is_empty()
    {
        out.push_str("[Idioma preferido: ");
        out.push_str(language.trim());
        out.push_str("]\n\n");
    }
    if !ctx.conversation_context.trim().is_empty() {
        out.push_str("[CONTEXTO DE CONVERSACIÓN RECIENTE]\n");
        out.push_str(ctx.conversation_context.trim());
        out.push_str("\n\n");
    }
    out.push_str("[TAREA ACTUAL]\n");
    out.push_str(task.trim());
    out
}

/// Shared optional provider holder used by the engine (updated after wiring).
pub(crate) type ContextProviderSlot = Mutex<Option<Arc<dyn TaskContextProvider>>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_context_contains_personal_data_and_routing_rules() {
        let ctx = TaskContextSnapshot {
            personal_context: "[USER PROFILE]\nname: Daniel".into(),
            conversation_context: String::new(),
            language: Some("es".into()),
        };
        let prompt = render_system_context("worker", &ctx, true);
        assert!(prompt.contains("worker"));
        assert!(prompt.contains("name: Daniel"));
        assert!(prompt.contains("run_agent"));
        assert!(prompt.contains("capacidades nativas"));
    }

    #[test]
    fn no_specialists_forbids_invented_handoff() {
        let ctx = TaskContextSnapshot::default();
        let prompt = render_system_context("worker", &ctx, false);
        assert!(prompt.contains("No hay especialistas externos registrados"));
        assert!(!prompt.contains("Usa `run_agent` una sola vez"));
    }

    #[test]
    fn task_message_separates_context_and_current_task() {
        let ctx = TaskContextSnapshot {
            personal_context: String::new(),
            conversation_context: "user: hola\nassistant: hola".into(),
            language: Some("es".into()),
        };
        let message = render_task_message("revisa el repo", &ctx);
        assert!(message.contains("[CONTEXTO DE CONVERSACIÓN RECIENTE]"));
        assert!(message.contains("[TAREA ACTUAL]"));
        assert!(message.contains("revisa el repo"));
        assert!(message.contains("[Idioma preferido: es]"));
    }
}
