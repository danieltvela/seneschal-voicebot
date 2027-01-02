use std::sync::Arc;

use async_trait::async_trait;
use seneschal_common::action_policy::{
    ActionAuthorization, ActionClass, ActionPolicyService, ActionRequest,
};
use seneschal_common::tools::Tool;
use serde::Deserialize;

use crate::error::BuzzError;
use crate::service::{BuzzService, MAX_OUTBOUND_CHARS};

pub struct BuzzSendTool {
    service: Arc<BuzzService>,
    description: String,
    /// Shared external-action policy. `None` keeps the legacy direct-send
    /// constructor used by focused unit tests; the daemon always installs a
    /// policy so every external message requires confirmation.
    policy: Option<Arc<ActionPolicyService>>,
}

impl BuzzSendTool {
    pub fn new(service: Arc<BuzzService>) -> Self {
        let aliases: Vec<String> = service
            .send_channels()
            .into_iter()
            .map(|channel| format!("#{}", channel.alias))
            .collect();
        let description = format!(
            "Envía un mensaje de texto a un canal de Buzz. Úsala solo cuando el usuario \
             pida explícitamente publicar un mensaje. Canales con permiso de envío: {}. \
             No inventes canales: si el usuario no indica uno de estos o el canal es ambiguo, \
             pregúntale antes de enviar. El envío requiere confirmación humana y queda auditado.",
            aliases.join(", ")
        );
        Self {
            service,
            description,
            policy: None,
        }
    }

    pub fn with_policy(service: Arc<BuzzService>, policy: Arc<ActionPolicyService>) -> Self {
        let mut tool = Self::new(service);
        tool.policy = Some(policy);
        tool
    }
}

#[derive(Debug, Deserialize)]
struct SendArgs {
    channel: String,
    message: String,
}

#[async_trait]
impl Tool for BuzzSendTool {
    fn name(&self) -> &str {
        "buzz_send_message"
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "channel": {
                    "type": "string",
                    "description": "Alias del canal Buzz (sin #), exactamente uno de los configurados con permiso de envío."
                },
                "message": {
                    "type": "string",
                    "description": "Texto plano que se publicará en el canal. Máximo 4000 caracteres."
                }
            },
            "required": ["channel", "message"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let parsed: SendArgs = match serde_json::from_str(args) {
            Ok(args) => args,
            Err(_) => {
                return "Error: se requieren 'channel' y 'message' como texto.".to_string();
            }
        };
        if parsed.message.chars().count() > MAX_OUTBOUND_CHARS {
            return format!(
                "Error: el mensaje supera el máximo de {MAX_OUTBOUND_CHARS} caracteres y no se envió."
            );
        }
        let audit_id = if let Some(policy) = &self.policy {
            let summary = format!(
                "buzz_send_message #{}: {}",
                parsed.channel,
                truncate_preview(&parsed.message, 120)
            );
            let request = ActionRequest::new(
                "buzz_send_message",
                "send",
                ActionClass::ExternalCommunication,
                summary,
            );
            match policy.authorize(request).await {
                ActionAuthorization::Allowed { audit_id, .. } => Some(audit_id),
                ActionAuthorization::Denied { reason, .. } => {
                    return format!("Permiso denegado: {reason}");
                }
            }
        } else {
            None
        };
        let (result, success) = match self
            .service
            .send_message(&parsed.channel, &parsed.message)
            .await
        {
            Ok(sent) => (
                format!("Mensaje enviado al canal #{}.", sent.channel_alias),
                true,
            ),
            Err(error) => (format_send_error(error, &self.service), false),
        };
        if let Some(audit_id) = audit_id
            && let Some(policy) = &self.policy
        {
            let undo = serde_json::json!({
                "kind": "external_communication",
                "operation": "buzz_send_message",
                "channel": parsed.channel,
            });
            policy
                .record_result(&audit_id, success, &result, Some(&undo))
                .await;
        }
        result
    }
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

fn format_send_error(error: BuzzError, service: &BuzzService) -> String {
    match error {
        BuzzError::ChannelNotFound(alias) => {
            let available: Vec<String> = service
                .send_channels()
                .into_iter()
                .map(|channel| format!("#{}", channel.alias))
                .collect();
            if available.is_empty() {
                "Error: no hay canales Buzz habilitados para envío.".to_string()
            } else {
                format!(
                    "Error: el canal '{alias}' no está configurado. Canales disponibles para envío: {}.",
                    available.join(", ")
                )
            }
        }
        BuzzError::ReadOnlyChannel(alias) => format!(
            "Error: el canal #{alias} está configurado solo para lectura; no se envió el mensaje."
        ),
        BuzzError::MessageTooLong { chars, max } => format!(
            "Error: el mensaje tiene {chars} caracteres (máximo {max}); no se envió."
        ),
        BuzzError::RateLimited => {
            "Error: se alcanzó el límite de envíos por minuto; no se envió el mensaje.".to_string()
        }
        BuzzError::Rejected(message) => format!(
            "Error: el relay de Buzz rechazó el mensaje: {message}. No se publicó."
        ),
        BuzzError::ConfirmationTimeout => {
            "Error: el relay de Buzz no confirmó el mensaje a tiempo. El envío está sin confirmar; no afirmes que se publicó.".to_string()
        }
        BuzzError::Auth(message) => format!(
            "Error: la autenticación con Buzz falló: {message}. No se envió el mensaje."
        ),
        other => format!(
            "Error: no se pudo enviar el mensaje a Buzz ({other}). No se publicó."
        ),
    }
}
