//! Nivel 3: the worker's door to external agents (Hermes, fleet, …).
//!
//! The `AgentDelegate` trait is implemented by the binary's wiring (over the
//! existing `RunAgentTool` cores in seneschal-extras) so this crate stays
//! independent of the agent backends. The nested delegation is synchronous
//! from the worker loop's point of view: it awaits the agent's final result,
//! which then feeds the next loop iteration.

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use seneschal_common::tools::Tool;

/// Maximum specialist result characters returned to the concierge. Full
/// harness transcripts can be huge; the concierge only needs enough to verify
/// and summarise the outcome.
const MAX_SPECIALIST_RESULT_CHARS: usize = 16_000;

/// Awaitable delegation into a registered external agent.
#[async_trait]
pub trait AgentDelegate: Send + Sync {
    /// System-prompt section describing the delegatable agents for the
    /// worker (names + when to use). Empty when no agents are registered.
    fn agents_section(&self) -> String;

    /// Delegate `task` to `agent`, awaiting the final result.
    /// Must honor `cancel` (return promptly with a cancellation marker).
    async fn delegate(&self, agent: &str, task: &str, cancel: CancellationToken) -> String;
}

/// The worker-facing `run_agent` tool: nested delegation (issue #236, Nivel 3).
///
/// Unlike the voice-facing `run_{agent}` tools this one AWAITS the result —
/// the worker's loop needs the agent's answer to continue reasoning.
pub struct RunAgentNestedTool {
    delegate: Arc<dyn AgentDelegate>,
}

impl RunAgentNestedTool {
    pub fn new(delegate: Arc<dyn AgentDelegate>) -> Self {
        Self { delegate }
    }
}

#[async_trait]
impl Tool for RunAgentNestedTool {
    fn name(&self) -> &str {
        "run_agent"
    }

    fn description(&self) -> &str {
        "Handoff awaitable a un especialista externo del taller (OpenCode para \
         código y repositorios, Hermes para investigación/ejecución, etc.). \
         Úsala solo cuando la tarea requiera capacidades que no tienes \
         directamente. El objetivo debe ser autocontenido e incluir contexto útil, \
         restricciones y el resultado esperado. La llamada espera al especialista \
         y devuelve su resultado final para que puedas resumirlo al usuario."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "agent": {
                    "type": "string",
                    "description": "Nombre del agente registrado"
                },
                "task": {
                    "type": "string",
                    "description": "Objetivo completo y autocontenido de la subtarea"
                },
                "context": {
                    "type": "string",
                    "description": "Opcional: solo el contexto relevante que necesita el especialista (datos, restricciones, workspace, resultado esperado). No incluyas toda la memoria personal."
                }
            },
            "required": ["agent", "task"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        self.run_with_cancel(args, CancellationToken::new()).await
    }

    async fn run_with_cancel(&self, args: &str, cancel: CancellationToken) -> String {
        let v = match serde_json::from_str::<serde_json::Value>(args) {
            Ok(v) => v,
            Err(_) => {
                return "Error: run_agent espera JSON args {\"agent\", \"task\", \"context\"}."
                    .to_string();
            }
        };
        let agent = match v["agent"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            Some(a) => a.to_string(),
            None => return "Error: falta el nombre del agente.".to_string(),
        };
        let task = match v["task"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
            Some(t) => t.to_string(),
            None => return "Error: falta la tarea a delegar.".to_string(),
        };
        let context = v["context"].as_str().map(str::trim).unwrap_or_default();
        let packaged = if context.is_empty() {
            task
        } else {
            format!("[CONTEXTO MÍNIMO PARA EL ESPECIALISTA]\n{context}\n\n[TAREA]\n{task}")
        };

        // Spawn + join: if the engine drops this future (its own cancel won
        // the race), the spawned delegation still runs to completion so the
        // agent-side cleanup (session state, dangling permissions) happens.
        let delegate = Arc::clone(&self.delegate);
        let handle =
            tokio::spawn(async move { delegate.delegate(&agent, &packaged, cancel).await });
        match handle.await {
            Ok(result) => truncate_specialist_result(result),
            Err(e) => format!("Agent error: la delegación anidada falló: {e}"),
        }
    }
}

/// Bound the handoff result before it enters the concierge conversation.
fn truncate_specialist_result(result: String) -> String {
    let total = result.chars().count();
    if total <= MAX_SPECIALIST_RESULT_CHARS {
        return result;
    }
    let truncated: String = result.chars().take(MAX_SPECIALIST_RESULT_CHARS).collect();
    format!("{truncated}\n\n[... resultado del especialista truncado: {total} caracteres en total]")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::tests_support::RecordingDelegate;

    fn tool(delegate: Arc<RecordingDelegate>) -> RunAgentNestedTool {
        RunAgentNestedTool::new(delegate)
    }

    #[tokio::test]
    async fn delegates_agent_and_task() {
        let delegate = Arc::new(RecordingDelegate::new());
        let result = tool(delegate.clone())
            .run(r#"{"agent": "hermes", "task": "busca esto"}"#)
            .await;
        assert!(result.contains("hermes"), "{result:?}");
        let calls = delegate.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "hermes");
        assert_eq!(calls[0].1, "busca esto");
    }

    #[tokio::test]
    async fn optional_context_is_packaged_for_the_specialist() {
        let delegate = Arc::new(RecordingDelegate::new());
        let result = tool(delegate.clone())
            .run(
                r#"{"agent":"opencode","task":"arregla el test","context":"workspace=/repo; no toques main"}"#,
            )
            .await;
        assert!(result.contains("opencode"), "{result:?}");
        let calls = delegate.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(
            calls[0]
                .1
                .contains("[CONTEXTO MÍNIMO PARA EL ESPECIALISTA]")
        );
        assert!(calls[0].1.contains("workspace=/repo"));
        assert!(calls[0].1.contains("[TAREA]"));
    }

    #[test]
    fn oversized_specialist_result_is_bounded() {
        let result = truncate_specialist_result("x".repeat(MAX_SPECIALIST_RESULT_CHARS + 10));
        assert!(result.contains("truncado"), "{result:?}");
        assert_eq!(
            result.chars().filter(|c| *c == 'x').count(),
            MAX_SPECIALIST_RESULT_CHARS
        );
    }

    #[tokio::test]
    async fn missing_fields_return_error() {
        let delegate = Arc::new(RecordingDelegate::new());
        assert!(
            tool(delegate.clone())
                .run(r#"{"agent": "hermes"}"#)
                .await
                .contains("falta"),
        );
        assert!(
            tool(delegate)
                .run(r#"{"task": "x"}"#)
                .await
                .contains("falta"),
        );
    }

    #[tokio::test]
    async fn cancel_reaches_delegate() {
        // A delegate that hangs until cancelled.
        let delegate = Arc::new(RecordingDelegate::hanging());
        let t = tool(delegate);
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            c.cancel();
        });
        let result = t
            .run_with_cancel(r#"{"agent": "hermes", "task": "x"}"#, cancel)
            .await;
        assert!(result.contains("cancelada"), "{result:?}");
    }
}
