//! Concierge-only tool for publishing rich content to the Presentation Board.

use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use seneschal_common::tools::Tool;
use seneschal_presentation::{
    ContentInput, Document, DocumentOrigin, PresentationService, PublishRequest, StagedFileRequest,
};

use crate::media_fetch::fetch_remote_file;
use crate::task_context::{TaskScope, current_task_scope};

const MAX_READ_CHARS: usize = 32_000;

pub const PRESENTATION_WORKER_GUIDANCE: &str = "\n\n## TABLERO DE PRESENTACIÓN\n\
Cuando el usuario pueda beneficiarse de ver un resultado (informes, tablas, listas, \
páginas, datos multimedia), publica el entregable con `present_content`. Usa Markdown \
para documentos y HTML estático solo cuando aporte estructura. No inventes un \
identificador de tarea: la correlación la asigna el worker. Para imágenes, audio, \
vídeo o PDF en una URL HTTP(S) directa usa `type=\"remote_file\"` con `url`: se \
descargan y publican directamente en Rust, sin delegar en OpenCode/Hermes ni pasar \
bytes por el chat. Para diagramas Mermaid usa `type=\"mermaid\"` con `source` (el \
código Mermaid): Rust lo codifica, lo renderiza vía mermaid.ink y guarda `source` \
para futuras ediciones, sin OpenCode ni base64 manual. Para archivos locales ya \
descargados en la zona de archivos de la tarea usa `type=\"file\"` con una ruta \
relativa; pide al especialista que los guarde ahí solo si hace falta. NO leas \
binarios con `read_file` ni los conviertas a base64 salvo que ya vengan así.\n\
Para MODIFICAR un documento existente: usa `action=\"list\"` para ver los ids y \
títulos del tablero; usa `action=\"read\"` con `document_id` para leer su contenido \
y su `source` guardado; después publica de nuevo con ese mismo `document_id` y el \
`source` actualizado. Los documentos explícitos del conserje se pueden actualizar \
desde tareas posteriores (el staging anterior puede estar limpio; no dependas de \
archivos de staging de otra tarea). Si publicas una imagen generada desde código o \
una URL, guarda en `source` la receta/código/atribución que permita editarla luego. \
Aunque publiques contenido en el tablero, sigue devolviendo una respuesta final \
breve y hablada para la voz.\n";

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
        "Publica o consulta documentos en el Tablero de presentación. Acciones: \
         publish (predeterminada), list y read. Para publicar sirve para informes, \
         listas, tablas, Markdown, HTML estático, URLs externas, medios pequeños en \
         base64, archivos locales ya descargados (imagen, audio, vídeo, PDF) con \
         type=\"file\" y ruta relativa a la zona de la tarea, medios en una URL \
         HTTP(S) directa con type=\"remote_file\" y url, y diagramas Mermaid con \
         type=\"mermaid\" y source (código Mermaid; se renderiza y publica como PNG \
         guardando la fuente). Usa remote_file/mermaid/file para medios: evita \
         OpenCode, read_file de binarios y base64 manual. Para actualizar un \
         documento existente (incluso de una tarea anterior) usa action=\"list\" para \
         obtener su document_id, action=\"read\" para leer contenido/source, y publica \
         con ese document_id y source actualizado. El campo source guarda la \
         receta/código/atribución editable. No incluyas task_id: el worker lo asigna \
         de forma segura. La respuesta final hablada sigue siendo necesaria."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["publish", "list", "read"],
                    "description": "publish (predeterminada), list para listar documentos del tablero, o read para leer un documento por document_id."
                },
                "document_id": {
                    "type": "string",
                    "description": "Identificador de un documento del tablero. Con action=read lee documento/source; con action=publish actualiza ese documento (también si se publicó en una tarea anterior). Omítelo para crear uno nuevo."
                },
                "title": {
                    "type": "string",
                    "description": "Título breve visible para el usuario."
                },
                "type": {
                    "type": "string",
                    "enum": ["text", "markdown", "html", "url", "remote_file", "mermaid", "blob", "file"],
                    "description": "Formato del contenido. remote_file descarga y publica una URL HTTP(S) directa; mermaid renderiza source (código Mermaid) como PNG guardando la fuente; file publica un archivo local de la zona de la tarea."
                },
                "source": {
                    "type": "string",
                    "description": "Fuente textual editable (código Mermaid, HTML original, atribución de una imagen, etc.). Obligatoria para type=mermaid. En actualizaciones, omitirla conserva la fuente anterior; envía texto vacío para borrarla."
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
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let Some(scope) = current_task_scope() else {
            return "[Error de presentación: present_content solo puede ejecutarse dentro de una tarea del conserje.]".to_string();
        };
        match self.dispatch(&scope, args).await {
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
    async fn dispatch(&self, scope: &TaskScope, args: &str) -> Result<String, String> {
        let value: serde_json::Value =
            serde_json::from_str(args).map_err(|_| "argumentos JSON inválidos".to_string())?;
        match value
            .get("action")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("publish")
        {
            "publish" => self.publish(scope, value).await,
            "list" => Ok(self.list_documents()),
            "read" => self.read_document(&value),
            other => Err(format!(
                "action no soportada: {other} (usa publish, list o read)"
            )),
        }
    }

    fn list_documents(&self) -> String {
        let snapshot = self.service.snapshot();
        if snapshot.documents.is_empty() {
            return "[Tablero vacío: no hay documentos publicados.]".to_string();
        }
        let mut output = format!(
            "[Documentos del tablero ({}; revisión {})]\n",
            snapshot.documents.len(),
            snapshot.revision
        );
        for document in snapshot.documents {
            let source = if document.has_source {
                format!("guardada ({} bytes)", document.source_bytes)
            } else {
                "ninguna".to_string()
            };
            let editable = document.origin == DocumentOrigin::Concierge;
            output.push_str(&format!(
                "- id={} título=\"{}\" tipo={} mime={} versión={} revisión={} bytes={} origen={} source={} editable={}\n",
                document.id,
                document.title,
                document.kind.as_str(),
                document.mime_type,
                document.version,
                document.revision,
                document.byte_len,
                document.origin.as_str(),
                source,
                editable,
            ));
        }
        output.push_str(
            "Para leer o editar uno: action=\"read\" con document_id; después publica con el mismo document_id y el source actualizado (los documentos editable=true pueden actualizarse desde una tarea posterior).",
        );
        output
    }

    fn read_document(&self, value: &serde_json::Value) -> Result<String, String> {
        let document_id = value
            .get("document_id")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| "falta document_id para action=read".to_string())?;
        let document = self
            .service
            .get_document(document_id)
            .ok_or_else(|| format!("documento '{document_id}' no encontrado"))?;
        let metadata = document.metadata();
        let mut output = format!(
            "[Documento del tablero]\nid={}\ntítulo=\"{}\"\ntipo={}\nmime={}\nversión={}\nrevisión={}\nbytes={}\norigen={}\nsource={}\n",
            metadata.id,
            metadata.title,
            metadata.kind.as_str(),
            metadata.mime_type,
            metadata.version,
            metadata.revision,
            metadata.byte_len,
            metadata.origin.as_str(),
            if metadata.has_source {
                "guardada"
            } else {
                "ninguna"
            },
        );
        match &document.content {
            seneschal_presentation::DocumentContent::Text(text) => {
                output.push_str("\n[CONTENIDO text]\n");
                output.push_str(&truncate_for_read(text));
            }
            seneschal_presentation::DocumentContent::Markdown(markdown) => {
                output.push_str("\n[CONTENIDO markdown]\n");
                output.push_str(&truncate_for_read(markdown));
            }
            seneschal_presentation::DocumentContent::Html(html) => {
                output.push_str("\n[CONTENIDO html]\n");
                output.push_str(&truncate_for_read(html));
            }
            seneschal_presentation::DocumentContent::Link(url) => {
                output.push_str(&format!("\n[CONTENIDO url]\n{url}"));
            }
            seneschal_presentation::DocumentContent::Blob { .. } => {
                output.push_str(
                    "\n[CONTENIDO blob binario omitido: no se envían imágenes/binarios al modelo]",
                );
            }
        }
        output.push_str("\n\n[SOURCE GUARDADA]\n");
        match &document.source {
            Some(source) => output.push_str(&truncate_for_read(source)),
            None => output
                .push_str("(ninguna: no hay código/fuente editable guardado para este documento)"),
        }
        output.push_str(
            "\n\nPara actualizar: publica con present_content usando el mismo document_id. Si envías source nuevo se guardará; si lo omites se conserva el actual.",
        );
        Ok(output)
    }

    async fn publish(&self, scope: &TaskScope, value: serde_json::Value) -> Result<String, String> {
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
        let source = match value.get("source") {
            None | Some(serde_json::Value::Null) => None,
            Some(serde_json::Value::String(source)) => Some(source.clone()),
            Some(_) => return Err("el campo source debe ser texto".to_string()),
        };

        if kind == "mermaid" {
            let diagram = source
                .as_deref()
                .map(str::trim)
                .filter(|source| !source.is_empty())
                .ok_or_else(|| "type=mermaid requiere source con el código Mermaid".to_string())?
                .to_string();
            let encoded =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(diagram.as_bytes());
            let url = format!("https://mermaid.ink/img/{encoded}?type=png");
            let fetched = fetch_remote_file(&url, self.service.limits().max_blob_bytes)
                .await
                .map_err(|error| format!("no se pudo renderizar el diagrama Mermaid: {error}"))?;
            let mut request = PublishRequest::new(ContentInput::Blob {
                mime: fetched.mime_type,
                bytes: fetched.bytes,
            })
            .source(diagram);
            if let Some(title) =
                title.or_else(|| (document_id.is_none()).then(|| "Diagrama Mermaid".to_string()))
            {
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
            return Ok(published_message(&document));
        }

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
            if let Some(source) = source.clone() {
                request = request.source(source);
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
            if let Some(source) = source.clone() {
                request = request.source(source);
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
        if let Some(source) = source {
            request = request.source(source);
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

fn truncate_for_read(text: &str) -> String {
    if text.chars().count() <= MAX_READ_CHARS {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(MAX_READ_CHARS).collect();
    truncated.push_str("\n...[contenido truncado para lectura]");
    truncated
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
    async fn updates_explicit_document_across_tasks_and_list_read_expose_source() {
        let service = Arc::new(PresentationService::default());
        let tool = PresentContentTool::new(Arc::clone(&service));
        let created = crate::task_context::scope_task(
            "task-a".to_string(),
            "A".to_string(),
            tool.run(r#"{"title":"T","type":"text","text":"v1","source":"fuente v1"}"#),
        )
        .await;
        assert!(created.contains("versión=1"), "{created}");
        let id = created
            .split("id=")
            .nth(1)
            .unwrap()
            .split(',')
            .next()
            .unwrap()
            .to_string();

        let listed = crate::task_context::scope_task(
            "task-b".to_string(),
            "B".to_string(),
            tool.run(r#"{"action":"list"}"#),
        )
        .await;
        assert!(listed.contains(&id), "{listed}");
        assert!(listed.contains("editable=true"), "{listed}");
        assert!(listed.contains("source=guardada"), "{listed}");

        let read = crate::task_context::scope_task(
            "task-b".to_string(),
            "B".to_string(),
            tool.run(&format!(r#"{{"action":"read","document_id":"{id}"}}"#)),
        )
        .await;
        assert!(read.contains("[CONTENIDO text]\nv1"), "{read}");
        assert!(read.contains("[SOURCE GUARDADA]\nfuente v1"), "{read}");

        let updated = crate::task_context::scope_task(
            "task-b".to_string(),
            "B".to_string(),
            tool.run(&format!(
                r#"{{"document_id":"{id}","type":"text","text":"v2","source":"fuente v2"}}"#
            )),
        )
        .await;
        assert!(updated.contains("versión=2"), "{updated}");
        let stored = service.get_document(&id).unwrap();
        assert_eq!(
            stored.content,
            seneschal_presentation::DocumentContent::Text("v2".into())
        );
        assert_eq!(stored.source.as_deref(), Some("fuente v2"));
        assert_eq!(stored.task_id, "task-a");

        let read_updated = crate::task_context::scope_task(
            "task-c".to_string(),
            "C".to_string(),
            tool.run(&format!(r#"{{"action":"read","document_id":"{id}"}}"#)),
        )
        .await;
        assert!(read_updated.contains("v2"), "{read_updated}");
        assert!(read_updated.contains("fuente v2"), "{read_updated}");
    }

    #[tokio::test]
    async fn mermaid_requires_source_and_reads_mermaid_diagram_source() {
        let service = Arc::new(PresentationService::default());
        let tool = PresentContentTool::new(Arc::clone(&service));
        let missing = crate::task_context::scope_task(
            "task-a".to_string(),
            "A".to_string(),
            tool.run(r#"{"type":"mermaid"}"#),
        )
        .await;
        assert!(missing.contains("requiere source"), "{missing}");

        // Simulate a previously published diagram blob with stored source.
        let doc = service
            .publish_for_task(
                "task-a",
                "A",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Blob {
                    mime: "image/png".into(),
                    bytes: vec![1, 2, 3],
                })
                .title("Arquitectura")
                .source("flowchart TD\nA-->B"),
            )
            .unwrap();
        let read = crate::task_context::scope_task(
            "task-b".to_string(),
            "B".to_string(),
            tool.run(&format!(
                r#"{{"action":"read","document_id":"{}"}}"#,
                doc.id
            )),
        )
        .await;
        assert!(read.contains("flowchart TD"), "{read}");
        assert!(read.contains("blob binario omitido"), "{read}");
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
