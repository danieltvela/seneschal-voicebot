//! Bounded personal-context operations for the concierge.
//!
//! Writes go through the canonical `ContextFiles` store (atomic, local-first).
//! After a successful write the tool asks the main loop to reload personal
//! context and rebuild the live system prompt, so the next turn sees the change.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::mpsc;
use uuid::Uuid;

use seneschal_common::ContextFiles;
use seneschal_common::db::NewMemory;
use seneschal_common::settings::HotSettings;
use seneschal_common::tools::Tool;

pub const PERSONAL_CONTEXT_WORKER_GUIDANCE: &str = "\n\n## CONTEXTO PERSONAL\n\
     Puedes guardar preferencias y recuerdos con `personal_context`: usa \
     `profile` para hechos del usuario, `remember` para recuerdos, `rule` para \
     correcciones permanentes y `forget` para borrar un recuerdo por id. Son \
     escrituras reales sobre los archivos personales: úsalas solo cuando el \
     usuario lo pida o lo confirme, y nunca guardes credenciales.\n";

pub struct PersonalContextTool {
    context: ContextFiles,
    hot_settings: Arc<Mutex<HotSettings>>,
    hot_tx: mpsc::Sender<HotSettings>,
}

impl PersonalContextTool {
    pub fn new(
        context: ContextFiles,
        hot_settings: Arc<Mutex<HotSettings>>,
        hot_tx: mpsc::Sender<HotSettings>,
    ) -> Self {
        Self {
            context,
            hot_settings,
            hot_tx,
        }
    }

    fn refresh_prompt(&self) {
        let hot = self.hot_settings.lock().unwrap().clone();
        if self.hot_tx.try_send(hot).is_err() {
            tracing::debug!(target: "personal_context", "Prompt refresh channel is full or closed");
        }
    }
}

#[async_trait]
impl Tool for PersonalContextTool {
    fn name(&self) -> &str {
        "personal_context"
    }

    fn description(&self) -> &str {
        "Guarda o elimina contexto personal persistente. Acciones: profile (key, value, \
         confidence), remember (content, category), rule (topic, text), forget (memory_id) y \
         list. Son escrituras reales en USER_PROFILE.md, MEMORIES.md e INMUTABLE_RULES.md; \
         úsalas solo cuando el usuario lo pida. No guardes credenciales."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["profile", "remember", "rule", "forget", "list"]
                },
                "key": {"type": "string"},
                "value": {"type": "string"},
                "confidence": {"type": "number"},
                "content": {"type": "string"},
                "category": {"type": "string"},
                "topic": {"type": "string"},
                "text": {"type": "string"},
                "memory_id": {"type": "integer"}
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let parsed: serde_json::Value = match serde_json::from_str(args) {
            Ok(value) => value,
            Err(error) => return format!("Argumentos inválidos: {error}"),
        };
        let action = parsed
            .get("action")
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let text = |key: &str| {
            parsed
                .get(key)
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .trim()
        };

        match action {
            "profile" => {
                let key = text("key");
                let value = text("value");
                if key.is_empty() || value.is_empty() {
                    return "profile requiere `key` y `value`.".to_string();
                }
                let confidence = parsed
                    .get("confidence")
                    .and_then(|value| value.as_f64())
                    .unwrap_or(1.0)
                    .clamp(0.0, 1.0);
                match self
                    .context
                    .upsert_profile_fact(key, value, confidence)
                    .await
                {
                    Ok(()) => {
                        self.refresh_prompt();
                        format!("Perfil actualizado: {key}.")
                    }
                    Err(error) => format!("No se pudo actualizar el perfil: {error:#}"),
                }
            }
            "remember" => {
                let content = text("content");
                if content.is_empty() {
                    return "remember requiere `content`.".to_string();
                }
                let category = match text("category") {
                    "" => "general",
                    category @ ("general" | "project" | "preference" | "decision"
                    | "relationship") => category,
                    _ => {
                        return "Categoría inválida; usa general, project, preference, decision o relationship."
                            .to_string();
                    }
                };
                let memory = NewMemory {
                    content: content.to_string(),
                    category: category.to_string(),
                };
                match self
                    .context
                    .save_memories_batch(&[memory], Uuid::new_v4())
                    .await
                {
                    Ok(()) => {
                        self.refresh_prompt();
                        format!("Recuerdo guardado en la categoría {category}.")
                    }
                    Err(error) => format!("No se pudo guardar el recuerdo: {error:#}"),
                }
            }
            "rule" => {
                let topic = text("topic");
                let rule = text("text");
                if topic.is_empty() || rule.is_empty() {
                    return "rule requiere `topic` y `text`.".to_string();
                }
                match self.context.upsert_immutable_rule(topic, rule, 1.0).await {
                    Ok(()) => {
                        self.refresh_prompt();
                        format!("Regla inmutable actualizada: {topic}.")
                    }
                    Err(error) => format!("No se pudo guardar la regla: {error:#}"),
                }
            }
            "forget" => {
                let Some(memory_id) = parsed.get("memory_id").and_then(|value| value.as_i64())
                else {
                    return "forget requiere `memory_id`.".to_string();
                };
                match self.context.deactivate_memory(memory_id).await {
                    Ok(()) => {
                        self.refresh_prompt();
                        format!("Recuerdo {memory_id} eliminado.")
                    }
                    Err(error) => format!("No se pudo eliminar el recuerdo: {error:#}"),
                }
            }
            "list" => match self.render_list().await {
                Ok(text) => text,
                Err(error) => format!("No se pudo leer el contexto: {error:#}"),
            },
            other => format!("Acción desconocida '{other}'."),
        }
    }
}

impl PersonalContextTool {
    async fn render_list(&self) -> anyhow::Result<String> {
        let profile = self.context.load_user_profile().await?;
        let rules = self.context.load_immutable_rules().await?;
        let memories = self.context.load_active_memories().await?;
        let mut output = format!(
            "[CONTEXTO PERSONAL]\nPerfil: {} hecho(s)\nReglas: {}\nRecuerdos: {}\n",
            profile.len(),
            rules.len(),
            memories.len()
        );
        for (key, value, confidence) in profile.iter().take(10) {
            output.push_str(&format!("- perfil {key} = {value} ({confidence:.2})\n"));
        }
        for (topic, value, _) in rules.iter().take(10) {
            output.push_str(&format!("- regla {topic}: {value}\n"));
        }
        for memory in memories.iter().take(10) {
            output.push_str(&format!(
                "- memoria {} [{}]: {}\n",
                memory.id, memory.category, memory.content
            ));
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seneschal_common::settings::HotSettings;

    fn tool() -> (PersonalContextTool, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let context = ContextFiles::new(dir.path());
        let hot = Arc::new(Mutex::new(HotSettings {
            language: "es".into(),
            wake_word: "seneschal".into(),
        }));
        let (tx, _rx) = mpsc::channel(4);
        let tool = PersonalContextTool::new(context, hot, tx);
        (tool, dir)
    }

    #[tokio::test]
    async fn profile_memory_and_rule_are_persisted() {
        let (tool, dir) = tool();
        assert!(
            tool.run(r#"{"action":"profile","key":"city","value":"Madrid"}"#)
                .await
                .contains("actualizado")
        );
        assert!(tool.run(r#"{"action":"remember","content":"Prefiere respuestas breves","category":"preference"}"#).await.contains("guardado"));
        assert!(
            tool.run(r#"{"action":"rule","topic":"units","text":"Usa el sistema métrico"}"#)
                .await
                .contains("actualizada")
        );

        let profile = std::fs::read_to_string(dir.path().join("USER_PROFILE.md")).unwrap();
        assert!(profile.contains("Madrid"));
        let memories = std::fs::read_to_string(dir.path().join("MEMORIES.md")).unwrap();
        assert!(memories.contains("respuestas breves"));
        let rules = std::fs::read_to_string(dir.path().join("INMUTABLE_RULES.md")).unwrap();
        assert!(rules.contains("sistema métrico"));
    }

    #[tokio::test]
    async fn forget_removes_a_memory_by_id() {
        let (tool, dir) = tool();
        tool.run(r#"{"action":"remember","content":"temporal"}"#)
            .await;
        let list = tool.run(r#"{"action":"list"}"#).await;
        assert!(list.contains("temporal"));
        assert!(
            tool.run(r#"{"action":"forget","memory_id":1}"#)
                .await
                .contains("eliminado")
        );
        let memories = std::fs::read_to_string(dir.path().join("MEMORIES.md")).unwrap();
        assert!(!memories.contains("temporal"));
    }

    #[tokio::test]
    async fn invalid_category_is_rejected() {
        let (tool, _dir) = tool();
        let result = tool
            .run(r#"{"action":"remember","content":"x","category":"secret"}"#)
            .await;
        assert!(result.contains("Categoría inválida"));
    }
}
