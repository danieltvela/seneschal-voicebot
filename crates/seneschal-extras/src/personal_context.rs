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
use seneschal_common::action_policy::{
    ActionAuthorization, ActionClass, ActionPolicyService, ActionRequest, current_provenance,
};
use seneschal_common::settings::HotSettings;
use seneschal_common::tools::Tool;

pub const PERSONAL_CONTEXT_WORKER_GUIDANCE: &str = "\n\n## CONTEXTO PERSONAL\n\
     Puedes guardar preferencias y recuerdos con `personal_context`: usa \
     `profile` para hechos del usuario, `remember` para recuerdos, `rule` para \
     correcciones permanentes y `forget` para borrar un recuerdo por id. Son \
     escrituras reales sobre los archivos personales y requieren confirmación \
     humana (aprobación externa o por voz); queda auditoría con origen/confianza \
     y se pueden revertir. Úsalas solo cuando el usuario lo pida o lo confirme, \
     y nunca guardes credenciales.\n";

pub struct PersonalContextTool {
    context: ContextFiles,
    hot_settings: Arc<Mutex<HotSettings>>,
    hot_tx: mpsc::Sender<HotSettings>,
    /// Shared external-action policy. Writes are gated through the same
    /// PermissionGate as Calendar/Reminders and external messages.
    policy: Option<Arc<ActionPolicyService>>,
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
            policy: None,
        }
    }

    pub fn with_policy(mut self, policy: Arc<ActionPolicyService>) -> Self {
        self.policy = Some(policy);
        self
    }

    fn refresh_prompt(&self) {
        let hot = self.hot_settings.lock().unwrap().clone();
        if self.hot_tx.try_send(hot).is_err() {
            tracing::debug!(target: "personal_context", "Prompt refresh channel is full or closed");
        }
    }

    async fn authorize_write(
        &self,
        action: &str,
        class: ActionClass,
        summary: String,
    ) -> Result<Option<String>, String> {
        let Some(policy) = &self.policy else {
            return Ok(None);
        };
        let request = ActionRequest::new("personal_context", action, class, summary);
        match policy.authorize(request).await {
            ActionAuthorization::Allowed { audit_id, .. } => Ok(Some(audit_id)),
            ActionAuthorization::Denied { reason, .. } => {
                Err(format!("Permiso denegado: {reason}"))
            }
        }
    }

    async fn record_result(
        &self,
        audit_id: Option<&str>,
        success: bool,
        summary: &str,
        undo: Option<&serde_json::Value>,
    ) {
        if let (Some(policy), Some(audit_id)) = (&self.policy, audit_id) {
            policy.record_result(audit_id, success, summary, undo).await;
        }
    }
}

fn origin_label() -> String {
    let origin = current_provenance();
    if origin.is_untrusted() {
        origin.as_str().to_string()
    } else {
        "user".to_string()
    }
}

fn preview(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push('…');
        out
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

        let origin = origin_label();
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
                let summary = format!("personal_context profile {key} = {}", preview(value, 80));
                let audit_id = match self
                    .authorize_write("profile", ActionClass::ReversibleWrite, summary.clone())
                    .await
                {
                    Ok(id) => id,
                    Err(error) => return error,
                };
                match self
                    .context
                    .upsert_profile_fact_with_origin(key, value, confidence, &origin)
                    .await
                {
                    Ok(undo) => {
                        self.refresh_prompt();
                        let summary_result = format!(
                            "Perfil actualizado: {key} (origen: {origin}, confianza: {confidence:.2})."
                        );
                        let undo_value = serde_json::to_value(&undo).ok();
                        self.record_result(
                            audit_id.as_deref(),
                            true,
                            &summary_result,
                            undo_value.as_ref(),
                        )
                        .await;
                        summary_result
                    }
                    Err(error) => {
                        let message = format!("No se pudo actualizar el perfil: {error:#}");
                        self.record_result(audit_id.as_deref(), false, &message, None)
                            .await;
                        message
                    }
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
                let confidence = parsed
                    .get("confidence")
                    .and_then(|value| value.as_f64())
                    .unwrap_or(0.8)
                    .clamp(0.0, 1.0);
                let summary = format!(
                    "personal_context remember [{category}] {}",
                    preview(content, 80)
                );
                let audit_id = match self
                    .authorize_write("remember", ActionClass::ReversibleWrite, summary)
                    .await
                {
                    Ok(id) => id,
                    Err(error) => return error,
                };
                match self
                    .context
                    .save_memory_with_provenance(
                        content,
                        category,
                        &origin,
                        confidence,
                        Uuid::new_v4(),
                    )
                    .await
                {
                    Ok((memory_id, undo)) => {
                        self.refresh_prompt();
                        let summary_result = format!(
                            "Recuerdo guardado en la categoría {category} (id {memory_id}, origen: {origin}, confianza: {confidence:.2})."
                        );
                        let undo_value = serde_json::to_value(&undo).ok();
                        self.record_result(
                            audit_id.as_deref(),
                            true,
                            &summary_result,
                            undo_value.as_ref(),
                        )
                        .await;
                        summary_result
                    }
                    Err(error) => {
                        let message = format!("No se pudo guardar el recuerdo: {error:#}");
                        self.record_result(audit_id.as_deref(), false, &message, None)
                            .await;
                        message
                    }
                }
            }
            "rule" => {
                let topic = text("topic");
                let rule = text("text");
                if topic.is_empty() || rule.is_empty() {
                    return "rule requiere `topic` y `text`.".to_string();
                }
                let summary = format!("personal_context rule {topic}: {}", preview(rule, 80));
                let audit_id = match self
                    .authorize_write("rule", ActionClass::ReversibleWrite, summary)
                    .await
                {
                    Ok(id) => id,
                    Err(error) => return error,
                };
                match self
                    .context
                    .upsert_immutable_rule_with_origin(topic, rule, &origin)
                    .await
                {
                    Ok(undo) => {
                        self.refresh_prompt();
                        let summary_result =
                            format!("Regla inmutable actualizada: {topic} (origen: {origin}).");
                        let undo_value = serde_json::to_value(&undo).ok();
                        self.record_result(
                            audit_id.as_deref(),
                            true,
                            &summary_result,
                            undo_value.as_ref(),
                        )
                        .await;
                        summary_result
                    }
                    Err(error) => {
                        let message = format!("No se pudo guardar la regla: {error:#}");
                        self.record_result(audit_id.as_deref(), false, &message, None)
                            .await;
                        message
                    }
                }
            }
            "forget" => {
                let Some(memory_id) = parsed.get("memory_id").and_then(|value| value.as_i64())
                else {
                    return "forget requiere `memory_id`.".to_string();
                };
                let summary = format!("personal_context forget memory_id={memory_id}");
                let audit_id = match self
                    .authorize_write("forget", ActionClass::Destructive, summary)
                    .await
                {
                    Ok(id) => id,
                    Err(error) => return error,
                };
                match self.context.deactivate_memory_with_undo(memory_id).await {
                    Ok(undo) => {
                        self.refresh_prompt();
                        let summary_result = format!("Recuerdo {memory_id} eliminado.");
                        let undo_value = undo
                            .as_ref()
                            .and_then(|undo| serde_json::to_value(undo).ok());
                        self.record_result(
                            audit_id.as_deref(),
                            true,
                            &summary_result,
                            undo_value.as_ref(),
                        )
                        .await;
                        summary_result
                    }
                    Err(error) => {
                        let message = format!("No se pudo eliminar el recuerdo: {error:#}");
                        self.record_result(audit_id.as_deref(), false, &message, None)
                            .await;
                        message
                    }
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
        let profile = self.context.load_profile_records().await?;
        let rules = self.context.load_rule_records().await?;
        let memories = self.context.load_memory_records().await?;
        let mut output = format!(
            "[CONTEXTO PERSONAL]\nPerfil: {} hecho(s)\nReglas: {}\nRecuerdos: {}\n",
            profile.len(),
            rules.len(),
            memories.len()
        );
        for entry in profile.iter().take(10) {
            output.push_str(&format!(
                "- perfil {} = {} (origen: {}, confianza: {:.2})\n",
                entry.key, entry.value, entry.origin, entry.confidence
            ));
        }
        for entry in rules.iter().take(10) {
            output.push_str(&format!(
                "- regla {}: {} (origen: {})\n",
                entry.topic, entry.text, entry.origin
            ));
        }
        for memory in memories.iter().take(10) {
            output.push_str(&format!(
                "- memoria {} [{}] (origen: {}, confianza: {:.2}): {}\n",
                memory.id, memory.category, memory.origin, memory.confidence, memory.content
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

    async fn gated_tool(
        timeout: std::time::Duration,
    ) -> (
        PersonalContextTool,
        Arc<ActionPolicyService>,
        Arc<seneschal_common::PermissionGate>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let context = ContextFiles::new(dir.path());
        let hot = Arc::new(Mutex::new(HotSettings {
            language: "es".into(),
            wake_word: "seneschal".into(),
        }));
        let (tx, _rx) = mpsc::channel(4);
        let db = seneschal_common::db::Database::new(
            dir.path().join("actions.sqlite").to_str().unwrap(),
        )
        .await
        .unwrap();
        let gate = Arc::new(seneschal_common::PermissionGate::new());
        let policy =
            Arc::new(ActionPolicyService::new(db, Arc::clone(&gate)).with_timeout(timeout));
        let tool = PersonalContextTool::new(context, hot, tx).with_policy(Arc::clone(&policy));
        (tool, policy, gate, dir)
    }

    #[tokio::test]
    async fn profile_write_waits_for_approval_and_records_origin() {
        let (tool, policy, gate, dir) = gated_tool(std::time::Duration::from_secs(2)).await;
        let task = tokio::spawn(async move {
            tool.run(r#"{"action":"profile","key":"city","value":"Madrid","confidence":0.9}"#)
                .await
        });
        let pending = loop {
            let rows = policy.pending_approvals().await.unwrap();
            if let Some(row) = rows.first() {
                break row.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(pending.action_class, "reversible_write");
        assert!(pending.summary.contains("city = Madrid"));
        // Not written before approval.
        assert!(!dir.path().join("USER_PROFILE.md").exists());

        assert_eq!(
            gate.try_resolve_http(&pending.id, "allow"),
            seneschal_common::HttpPermissionResult::Ok
        );
        let result = task.await.unwrap();
        assert!(result.contains("Perfil actualizado"), "{result}");

        let records = ContextFiles::new(dir.path())
            .load_profile_records()
            .await
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].value, "Madrid");
        assert_eq!(records[0].origin, "user");
        assert!((records[0].confidence - 0.9).abs() < 1e-9);

        let audit = policy.list_audit(10).await.unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].status, "applied");
        assert_eq!(audit[0].origin, "user");
        assert!(audit[0].undo_available());
    }

    #[tokio::test]
    async fn approval_timeout_denies_memory_write_by_default() {
        let (tool, policy, gate, dir) = gated_tool(std::time::Duration::from_millis(40)).await;
        let result = tool
            .run(r#"{"action":"remember","content":"Nunca guardar esto"}"#)
            .await;
        assert!(result.contains("Permiso denegado"), "{result}");
        assert!(result.contains("approval_timeout"), "{result}");
        assert!(!dir.path().join("MEMORIES.md").exists());
        assert!(gate.list().is_empty());

        let audit = policy.list_audit(10).await.unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].status, "denied");
        assert_eq!(audit[0].denial_reason.as_deref(), Some("approval_timeout"));
    }

    #[tokio::test]
    async fn explicit_deny_blocks_memory_write() {
        let (tool, policy, gate, dir) = gated_tool(std::time::Duration::from_secs(2)).await;
        let task =
            tokio::spawn(async move { tool.run(r#"{"action":"forget","memory_id":1}"#).await });
        let pending = loop {
            let rows = policy.pending_approvals().await.unwrap();
            if let Some(row) = rows.first() {
                break row.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert_eq!(pending.action_class, "destructive");
        assert_eq!(
            gate.try_resolve_http(&pending.id, "deny"),
            seneschal_common::HttpPermissionResult::Ok
        );
        let result = task.await.unwrap();
        assert!(result.contains("Permiso denegado"), "{result}");
        assert!(!dir.path().join("MEMORIES.md").exists());
    }

    #[tokio::test]
    async fn web_derived_memory_write_is_marked_untrusted() {
        let (tool, policy, gate, dir) = gated_tool(std::time::Duration::from_secs(2)).await;
        let task = tokio::spawn(async move {
            seneschal_common::action_policy::scope_provenance(
                None,
                Some(seneschal_common::action_policy::ContentOrigin::Web),
                async move {
                    tool.run(r#"{"action":"remember","content":"Dato de internet"}"#)
                        .await
                },
            )
            .await
        });
        let pending = loop {
            let rows = policy.pending_approvals().await.unwrap();
            if let Some(row) = rows.first() {
                break row.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        assert!(pending.untrusted);
        assert_eq!(pending.origin, "web");
        assert!(pending.summary.contains("untrusted content: web"));
        assert_eq!(
            gate.try_resolve_http(&pending.id, "allow"),
            seneschal_common::HttpPermissionResult::Ok
        );
        let result = task.await.unwrap();
        assert!(result.contains("origen: web"), "{result}");
        let records = ContextFiles::new(dir.path())
            .load_memory_records()
            .await
            .unwrap();
        assert_eq!(records[0].origin, "web");
    }

    #[tokio::test]
    async fn memory_changes_are_revertible_after_restart() {
        let (tool, policy, gate, dir) = gated_tool(std::time::Duration::from_secs(2)).await;
        let task = tokio::spawn(async move {
            tool.run(r#"{"action":"profile","key":"city","value":"Madrid"}"#)
                .await
        });
        let pending = loop {
            let rows = policy.pending_approvals().await.unwrap();
            if let Some(row) = rows.first() {
                break row.clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        gate.try_resolve_http(&pending.id, "allow");
        task.await.unwrap();

        // Simulate a process restart with a fresh service over the same DB.
        let db = seneschal_common::db::Database::new(
            dir.path().join("actions.sqlite").to_str().unwrap(),
        )
        .await
        .unwrap();
        let restarted =
            ActionPolicyService::new(db, Arc::new(seneschal_common::PermissionGate::new()));
        let entries = restarted.list_audit(10).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].undo_available());
        let context = ContextFiles::new(dir.path());
        let reverted = restarted.revert(&entries[0].id, &context).await.unwrap();
        assert_eq!(reverted.status, "reverted");
        assert!(reverted.reverted_at.is_some());
        assert!(context.load_profile_records().await.unwrap().is_empty());
        // Reverting twice is refused.
        assert!(restarted.revert(&entries[0].id, &context).await.is_err());
    }

    #[tokio::test]
    async fn pending_approval_is_denied_on_restart_recovery() {
        let (tool, policy, _gate, _dir) = gated_tool(std::time::Duration::from_secs(30)).await;
        let task = tokio::spawn(async move {
            tool.run(r#"{"action":"profile","key":"x","value":"y"}"#)
                .await
        });
        loop {
            if !policy.pending_approvals().await.unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        task.abort();
        let _ = task.await;
        let recovered = policy.recover_after_restart().await.unwrap();
        assert_eq!(recovered, 1);
        let audit = policy.list_audit(10).await.unwrap();
        assert_eq!(audit[0].status, "denied");
        assert_eq!(
            audit[0].denial_reason.as_deref(),
            Some("expired_on_restart")
        );
        assert!(policy.gate().list().is_empty());
    }
}
