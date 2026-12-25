//! Concierge-only tool for publishing rich content to the Presentation Board.

use std::sync::Arc;

use async_trait::async_trait;
use seneschal_common::tools::Tool;
use seneschal_presentation::{ContentInput, DocumentOrigin, PresentationService, PublishRequest};

use crate::task_context::{TaskScope, current_task_scope};

pub const PRESENTATION_WORKER_GUIDANCE: &str = "\n\n## TABLERO DE PRESENTACIÓN\n\
Cuando el usuario pueda beneficiarse de ver un resultado (informes, tablas, listas, \
páginas, datos multimedia), publica el entregable con `present_content`. Usa Markdown \
para documentos y HTML estático solo cuando aporte estructura. No inventes un \
identificador de tarea: la correlación la asigna el worker. Aunque publiques contenido \
en el tablero, sigue devolviendo una respuesta final breve y hablada para la voz.\n";

/// Publishes a typed document for the currently executing deep-worker task.
pub struct PresentContentTool {
    service: Arc<PresentationService>,
}

impl PresentContentTool {
    pub fn new(service: Arc<PresentationService>) -> Self {
        Self { service }
    }
}

#[async_trait]
impl Tool for PresentContentTool {
    fn name(&self) -> &str {
        "present_content"
    }

    fn description(&self) -> &str {
        "Publica un documento en el Tablero de presentación para que el usuario lo vea \
         en su navegador. Sirve para informes, listas, tablas, Markdown, HTML estático, \
         URLs externas y medios pequeños codificados en base64. Para actualizar un \
         documento propio de esta misma tarea, indica document_id. No incluyas task_id: \
         el worker lo asigna de forma segura. La respuesta final hablada sigue siendo \
         necesaria."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "document_id": {
                    "type": "string",
                    "description": "Identificador de un documento publicado por esta misma tarea para actualizarlo. Omítelo para crear uno nuevo."
                },
                "title": {
                    "type": "string",
                    "description": "Título breve visible para el usuario."
                },
                "type": {
                    "type": "string",
                    "enum": ["text", "markdown", "html", "url", "blob"],
                    "description": "Formato del contenido."
                },
                "text": {
                    "type": "string",
                    "description": "Contenido para type=text, markdown o html."
                },
                "url": {
                    "type": "string",
                    "description": "URL HTTP(S) absoluta para type=url."
                },
                "mime": {
                    "type": "string",
                    "description": "Tipo MIME para type=blob, por ejemplo image/png o audio/wav."
                },
                "data_base64": {
                    "type": "string",
                    "description": "Bytes del medio codificados en base64 estándar para type=blob."
                }
            },
            "required": ["type"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let Some(scope) = current_task_scope() else {
            return "[Error de presentación: present_content solo puede ejecutarse dentro de una tarea del conserje.]".to_string();
        };
        match self.publish(&scope, args) {
            Ok(message) => message,
            Err(message) => format!("[Error de presentación: {message}]"),
        }
    }
}

impl PresentContentTool {
    fn publish(&self, scope: &TaskScope, args: &str) -> Result<String, String> {
        let value: serde_json::Value =
            serde_json::from_str(args).map_err(|_| "argumentos JSON inválidos".to_string())?;
        let kind = value
            .get("type")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| "falta el campo type".to_string())?;
        let document_id = value
            .get("document_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let title = value
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let content = match kind {
            "text" | "markdown" | "html" => {
                let text = value
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| format!("falta el campo text para type={kind}"))?
                    .to_string();
                match kind {
                    "text" => ContentInput::Text(text),
                    "markdown" => ContentInput::Markdown(text),
                    _ => ContentInput::Html(text),
                }
            }
            "url" | "link" => {
                let url = value
                    .get("url")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| "falta el campo url para type=url".to_string())?
                    .to_string();
                ContentInput::Link(url)
            }
            "blob" => {
                let mime = value
                    .get("mime")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| "falta el campo mime para type=blob".to_string())?
                    .to_string();
                let data = value
                    .get("data_base64")
                    .and_then(serde_json::Value::as_str)
                    .ok_or_else(|| "falta el campo data_base64 para type=blob".to_string())?;
                ContentInput::blob_from_base64(mime, data).map_err(|error| error.to_string())?
            }
            other => return Err(format!("type no soportado: {other}")),
        };

        let mut request = PublishRequest::new(content);
        if let Some(title) = title {
            request = request.title(title);
        }
        if let Some(document_id) = document_id {
            request = request.document_id(document_id);
        }
        let document = self
            .service
            .publish_for_task(
                &scope.task_id,
                &scope.task_label,
                DocumentOrigin::Concierge,
                request,
            )
            .map_err(|error| error.to_string())?;
        Ok(format!(
            "[Contenido publicado en el tablero (id={}, título=\"{}\", tipo={}, versión={}). El usuario puede verlo en el navegador; sigue respondiendo de forma hablada.]",
            document.id,
            document.title,
            document.content.kind().as_str(),
            document.version
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seneschal_common::tools::Tool;
    use seneschal_presentation::ContentKind;

    #[tokio::test]
    async fn publish_uses_task_local_context_not_llm_task_id() {
        let service = Arc::new(PresentationService::default());
        let tool = PresentContentTool::new(Arc::clone(&service));
        let args = serde_json::json!({
            "title": "Informe",
            "type": "markdown",
            "text": "# Hola",
            "task_id": "forged-task"
        });
        let result = crate::task_context::scope_task(
            "real-task".to_string(),
            "Tarea real".to_string(),
            tool.run(&args.to_string()),
        )
        .await;
        assert!(result.contains("Contenido publicado"), "{result}");
        let snapshot = service.snapshot();
        assert_eq!(snapshot.documents.len(), 1);
        assert_eq!(snapshot.documents[0].task_id, "real-task");
        assert_eq!(snapshot.documents[0].title, "Informe");
        assert_eq!(snapshot.documents[0].kind, ContentKind::Markdown);
    }

    #[tokio::test]
    async fn fails_outside_task_scope() {
        let tool = PresentContentTool::new(Arc::new(PresentationService::default()));
        let result = tool.run(r#"{"type":"text","text":"hola"}"#).await;
        assert!(result.contains("solo puede ejecutarse dentro"), "{result}");
    }

    #[tokio::test]
    async fn updates_document_owned_by_same_task_and_rejects_other_task() {
        let service = Arc::new(PresentationService::default());
        let tool = PresentContentTool::new(Arc::clone(&service));
        let created = crate::task_context::scope_task(
            "task-a".to_string(),
            "A".to_string(),
            tool.run(r#"{"title":"T","type":"text","text":"v1"}"#),
        )
        .await;
        let id = created
            .split("id=")
            .nth(1)
            .unwrap()
            .split(',')
            .next()
            .unwrap()
            .to_string();
        let updated = crate::task_context::scope_task(
            "task-a".to_string(),
            "A".to_string(),
            tool.run(&format!(
                r#"{{"document_id":"{id}","type":"text","text":"v2"}}"#
            )),
        )
        .await;
        assert!(updated.contains("versión=2"), "{updated}");
        assert_eq!(
            service.get_document(&id).unwrap().content,
            seneschal_presentation::DocumentContent::Text("v2".into())
        );

        let foreign = crate::task_context::scope_task(
            "task-b".to_string(),
            "B".to_string(),
            tool.run(&format!(
                r#"{{"document_id":"{id}","type":"text","text":"hijack"}}"#
            )),
        )
        .await;
        assert!(foreign.contains("Error de presentación"), "{foreign}");
    }
}
