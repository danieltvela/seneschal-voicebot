//! Concierge-only tool for publishing rich content to the Presentation Board.

use std::sync::Arc;

use async_trait::async_trait;
use seneschal_common::tools::Tool;
use seneschal_presentation::{
    ContentInput, Document, DocumentOrigin, PresentationService, PublishRequest, StagedFileRequest,
};

use crate::media_fetch::fetch_remote_file;
use crate::task_context::{TaskScope, current_task_scope};

pub const PRESENTATION_WORKER_GUIDANCE: &str = "\n\n## TABLERO DE PRESENTACIÓN\n\
Cuando el usuario pueda beneficiarse de ver un resultado (informes, tablas, listas, \
páginas, datos multimedia), publica el entregable con `present_content`. Usa Markdown \
para documentos y HTML estático solo cuando aporte estructura. No inventes un \
identificador de tarea: la correlación la asigna el worker. Para imágenes, audio, \
vídeo o PDF en una URL HTTP(S) directa usa `type=\"remote_file\"` con `url`: se \
descargan y publican directamente en Rust, sin delegar en OpenCode/Hermes ni pasar \
bytes por el chat. Para archivos locales ya descargados en la zona de archivos de la \
tarea usa `type=\"file\"` con una ruta relativa; pide al especialista que los guarde \
ahí solo si hace falta. NO leas binarios con `read_file` ni los conviertas a base64 \
salvo que ya vengan así. Aunque publiques contenido en el tablero, sigue devolviendo \
una respuesta final breve y hablada para la voz.\n";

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
         URLs externas, medios pequeños en base64, archivos locales ya descargados \
         (imagen, audio, vídeo, PDF) mediante type=\"file\" y una ruta relativa a la \
         zona de archivos de la tarea, y medios en una URL HTTP(S) directa mediante \
         type=\"remote_file\" con url. Para una imagen o medio en una URL directa usa \
         type=\"remote_file\": se descarga y publica de forma nativa sin especialista. \
         Prefiere file/remote_file para medios: evita leer binarios con read_file o \
         convertirlos a base64. Para actualizar un documento propio de esta misma \
         tarea, indica document_id. No incluyas task_id: el worker lo asigna de forma \
         segura. La respuesta final hablada sigue siendo necesaria."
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
                    "enum": ["text", "markdown", "html", "url", "remote_file", "blob", "file"],
                    "description": "Formato del contenido. remote_file descarga y publica una URL HTTP(S) directa; file publica un archivo local de la zona de la tarea."
                },
                "text": {
                    "type": "string",
                    "description": "Contenido para type=text, markdown o html."
                },
                "url": {
                    "type": "string",
                    "description": "URL HTTP(S) absoluta. Con type=url publica una tarjeta de enlace externo; con type=remote_file descarga el archivo directamente desde esa URL."
                },
                "mime": {
                    "type": "string",
                    "description": "Tipo MIME para type=blob, por ejemplo image/png o audio/wav."
                },
                "data_base64": {
                    "type": "string",
                    "description": "Bytes del medio codificados en base64 estándar para type=blob. Evítalo si puedes usar type=file."
                },
                "path": {
                    "type": "string",
                    "description": "Ruta relativa dentro de la zona de archivos de la tarea para type=file, por ejemplo \"foto.jpg\". No admite rutas absolutas ni '..'."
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
        match self.publish(&scope, args).await {
            Ok(message) => message,
            Err(message) => format!("[Error de presentación: {message}]"),
        }
    }
}

fn published_message(document: &Document) -> String {
    format!(
        "[Contenido publicado en el tablero (id={}, título=\"{}\", tipo={}, versión={}). El usuario puede verlo en el navegador; sigue respondiendo de forma hablada.]",
        document.id,
        document.title,
        document.content.kind().as_str(),
        document.version
    )
}

fn remote_file_title(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    let segment = parsed
        .path_segments()?
        .filter(|segment| !segment.is_empty())
        .last()?;
    if segment.chars().count() > 100 {
        return None;
    }
    Some(segment.to_string())
}

impl PresentContentTool {
    async fn publish(&self, scope: &TaskScope, args: &str) -> Result<String, String> {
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

        let mut file_request = if kind == "file" {
            let path = value
                .get("path")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|path| !path.is_empty())
                .ok_or_else(|| "falta el campo path para type=file".to_string())?
                .to_string();
            let mut request = StagedFileRequest::new(path);
            if let Some(title) = title.clone() {
                request = request.title(title);
            }
            if let Some(document_id) = document_id.clone() {
                request = request.document_id(document_id);
            }
            Some(request)
        } else {
            None
        };
        if let Some(request) = file_request.take() {
            let service = Arc::clone(&self.service);
            let task_id = scope.task_id.clone();
            let task_label = scope.task_label.clone();
            let document = tokio::task::spawn_blocking(move || {
                service.publish_file_for_task(
                    task_id.as_str(),
                    task_label.as_str(),
                    DocumentOrigin::Concierge,
                    request,
                )
            })
            .await
            .map_err(|error| format!("no se pudo leer el archivo preparado: {error}"))?
            .map_err(|error| error.to_string())?;
            return Ok(published_message(&document));
        }

        if kind == "remote_file" {
            let url = value
                .get("url")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .ok_or_else(|| "falta el campo url para type=remote_file".to_string())?
                .to_string();
            let fetched = fetch_remote_file(&url, self.service.limits().max_blob_bytes)
                .await
                .map_err(|error| format!("no se pudo publicar el archivo remoto: {error}"))?;
            let mut request = PublishRequest::new(ContentInput::Blob {
                mime: fetched.mime_type,
                bytes: fetched.bytes,
            });
            let title = title.clone().or_else(|| remote_file_title(&url));
            if let Some(title) = title {
                request = request.title(title);
            }
            if let Some(document_id) = document_id.clone() {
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
            return Ok(published_message(&document));
        }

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
        Ok(published_message(&document))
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

    #[tokio::test]
    async fn publishes_staged_file_without_inline_base64() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("staging");
        let service = Arc::new(PresentationService::with_staging_root(
            seneschal_presentation::PresentationLimits::default(),
            &root,
        ));
        let task_dir = service.task_staging_dir("task-file").unwrap();
        let bytes = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3];
        std::fs::write(task_dir.join("foto.png"), &bytes).unwrap();
        let tool = PresentContentTool::new(Arc::clone(&service));

        let result = crate::task_context::scope_task(
            "task-file".to_string(),
            "Prueba de imagen".to_string(),
            tool.run(r#"{"title":"Foto","type":"file","path":"foto.png"}"#),
        )
        .await;
        assert!(result.contains("Contenido publicado"), "{result}");
        let snapshot = service.snapshot();
        assert_eq!(snapshot.documents.len(), 1);
        assert_eq!(snapshot.documents[0].title, "Foto");
        assert_eq!(snapshot.documents[0].kind, ContentKind::Blob);
        assert_eq!(snapshot.documents[0].mime_type, "image/png");
        let doc = service.get_document(&snapshot.documents[0].id).unwrap();
        assert_eq!(
            doc.content,
            seneschal_presentation::DocumentContent::Blob {
                mime: "image/png".into(),
                bytes,
            }
        );
        assert!(!task_dir.join("foto.png").exists());
    }

    #[tokio::test]
    async fn staged_file_rejects_paths_outside_task_zone() {
        let temp = tempfile::tempdir().unwrap();
        let service = Arc::new(PresentationService::with_staging_root(
            seneschal_presentation::PresentationLimits::default(),
            temp.path().join("staging"),
        ));
        let tool = PresentContentTool::new(Arc::clone(&service));
        let result = crate::task_context::scope_task(
            "task-file".to_string(),
            "Prueba".to_string(),
            tool.run(r#"{"type":"file","path":"../secreto.png"}"#),
        )
        .await;
        assert!(result.contains("Error de presentación"), "{result}");
        assert_eq!(service.document_count(), 0);
    }

    #[tokio::test]
    async fn remote_file_blocks_private_urls_without_publishing() {
        let service = Arc::new(PresentationService::default());
        let tool = PresentContentTool::new(Arc::clone(&service));
        let result = crate::task_context::scope_task(
            "task-remote".to_string(),
            "Prueba remota".to_string(),
            tool.run(r#"{"type":"remote_file","url":"http://127.0.0.1:9/foto.jpg"}"#),
        )
        .await;
        assert!(result.contains("Error de presentación"), "{result}");
        assert!(result.contains("privada"), "{result}");
        assert_eq!(service.document_count(), 0);
    }
}
