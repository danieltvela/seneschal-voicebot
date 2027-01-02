//! Foreground voice tool for concierge task control.
//!
//! Status and cancellation are deliberately separate from `run_deep_task`.
//! `run_deep_task` is a background tool, so its return value follows the
//! placeholder path and never becomes an immediate spoken answer. This control
//! tool is synchronous: the voice LLM receives the status/cancel result in the
//! normal foreground loop and can narrate it.

use std::sync::Arc;

use async_trait::async_trait;

use seneschal_common::tools::Tool;

use crate::engine::DeepWorkerEngine;

/// Voice-facing `status` / `cancel` control for native tasks.
pub struct DeepTaskControlTool {
    engine: Arc<DeepWorkerEngine>,
}

impl DeepTaskControlTool {
    pub fn new(engine: Arc<DeepWorkerEngine>) -> Self {
        Self { engine }
    }

    fn parse_action(args: &str) -> (String, Option<String>) {
        let value = serde_json::from_str::<serde_json::Value>(args).ok();
        let action = value
            .as_ref()
            .and_then(|v| v["action"].as_str())
            .unwrap_or_else(|| args.trim())
            .trim()
            .to_lowercase();
        let task_id = value
            .as_ref()
            .and_then(|v| v["task_id"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        (action, task_id)
    }
}

#[async_trait]
impl Tool for DeepTaskControlTool {
    fn name(&self) -> &str {
        "deep_task_control"
    }

    fn description(&self) -> &str {
        "Consulta o cancela tareas del conserje. Usa action=\"status\" con task_id \
         opcional para ver el estado, o action=\"cancel\" con un task_id concreto. Para \
         cancelar todas las tareas activas usa task_id=\"all\" de forma explícita. \
         Esta herramienta responde inmediatamente y no delega trabajo."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["status", "cancel"],
                    "description": "Operación a realizar"
                },
                "task_id": {
                    "type": "string",
                    "description": "ID de la tarea. En cancel es obligatorio: usa un ID concreto o \"all\" para cancelar todas las tareas activas."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let (action, task_id) = Self::parse_action(args);
        match action.as_str() {
            "status" => self.engine.status(task_id.as_deref()),
            "cancel" => match task_id.as_deref() {
                Some("all") => self.engine.cancel_active().await,
                Some(id) => self.engine.cancel_task(id).await,
                None => "Error: cancel requiere task_id concreto; usa \"all\" para \
                         cancelar todas las tareas activas de forma explícita."
                    .to_string(),
            },
            _ => format!("Error: acción desconocida '{action}'. Usa status o cancel."),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::Duration;

    use tokio::sync::mpsc;

    use seneschal_common::events::ProactiveEvent;
    use seneschal_common::tools::ToolRegistry;
    use seneschal_core::llm::LlmProvider;

    use super::*;
    use crate::ThinkingMode;
    use crate::engine::DeepWorkerParams;
    use crate::tests_support::{MockProvider, MockResponse};

    fn hanging_engine() -> Arc<DeepWorkerEngine> {
        let provider: Arc<dyn LlmProvider> = Arc::new(MockProvider::new(vec![MockResponse::Hang]));
        let tools = Arc::new(Mutex::new(ToolRegistry::new()));
        let (proactive_tx, _rx) = mpsc::channel::<ProactiveEvent>(8);
        let params = DeepWorkerParams {
            system_prompt: "test".into(),
            thinking: false,
            thinking_mode: ThinkingMode::External,
            max_iterations: 3,
            timeout: Duration::from_secs(30),
        };
        let (engine, _event_rx) = DeepWorkerEngine::new(provider, tools, proactive_tx, params);
        engine
    }

    #[tokio::test]
    async fn status_reports_active_task() {
        let engine = hanging_engine();
        let tool = DeepTaskControlTool::new(Arc::clone(&engine));
        let id = engine.spawn_task("tarea larga".into()).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        let status = tool.run(r#"{"action":"status"}"#).await;
        assert!(status.contains(&id), "{status}");
        assert!(
            status.contains("ejecutando") || status.contains("en cola"),
            "{status}"
        );
    }

    #[tokio::test]
    async fn cancel_requires_specific_id_or_all() {
        let engine = hanging_engine();
        let tool = DeepTaskControlTool::new(Arc::clone(&engine));
        let a = engine.spawn_task("a".into()).await;
        let b = engine.spawn_task("b".into()).await;
        tokio::time::sleep(Duration::from_millis(20)).await;

        let result = tool
            .run(&format!(r#"{{"action":"cancel","task_id":"{a}"}}"#))
            .await;
        assert!(result.contains(&a), "{result}");
        let status = tool.run(r#"{"action":"status"}"#).await;
        assert!(status.contains(&b), "{status}");
    }

    #[tokio::test]
    async fn unknown_action_returns_error() {
        let engine = hanging_engine();
        let tool = DeepTaskControlTool::new(engine);
        let result = tool.run(r#"{"action":"explode"}"#).await;
        assert!(result.contains("Error: acción desconocida"), "{result}");
    }

    #[tokio::test]
    async fn cancel_without_id_is_refused() {
        let engine = hanging_engine();
        let tool = DeepTaskControlTool::new(Arc::clone(&engine));
        let id = engine.spawn_task("tarea".into()).await;
        let result = tool.run(r#"{"action":"cancel"}"#).await;
        assert!(result.contains("Error: cancel requiere"), "{result}");
        assert_eq!(engine.active_count(), 1);
        engine.cancel_task(&id).await;
    }

    #[tokio::test]
    async fn cancel_all_is_explicit() {
        let engine = hanging_engine();
        let tool = DeepTaskControlTool::new(Arc::clone(&engine));
        engine.spawn_task("a".into()).await;
        engine.spawn_task("b".into()).await;
        let result = tool.run(r#"{"action":"cancel","task_id":"all"}"#).await;
        assert!(result.contains("Canceladas 2"), "{result}");
    }
}
