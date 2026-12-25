//! Shared Presentation Board model and bounded in-memory store (issue #47).
//!
//! The deep worker publishes user-facing documents here. The HTTP/SSE adapter
//! lives in `seneschal-control`; this crate deliberately has no Axum dependency
//! so the worker can depend on it without linking the Control server.

use std::collections::VecDeque;
use std::sync::RwLock;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

/// Default hard limits for the ephemeral board store.
pub const DEFAULT_MAX_DOCUMENTS: usize = 64;
pub const DEFAULT_MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_MAX_BLOB_BYTES: usize = 16 * 1024 * 1024;
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_URL_BYTES: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationLimits {
    pub max_documents: usize,
    pub max_text_bytes: usize,
    pub max_blob_bytes: usize,
    pub max_total_bytes: usize,
}

impl Default for PresentationLimits {
    fn default() -> Self {
        Self {
            max_documents: DEFAULT_MAX_DOCUMENTS,
            max_text_bytes: DEFAULT_MAX_TEXT_BYTES,
            max_blob_bytes: DEFAULT_MAX_BLOB_BYTES,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentOrigin {
    /// Automatic full-text fallback from a successful deep-worker task.
    DeepWorker,
    /// Automatic fallback from a task originating outside the voice turn.
    ExternalTask,
    /// Explicit publication by the concierge `present_content` tool.
    Concierge,
}

impl DocumentOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeepWorker => "deep_worker",
            Self::ExternalTask => "external_task",
            Self::Concierge => "concierge",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    Text,
    Markdown,
    Html,
    Link,
    Blob,
}

impl ContentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Markdown => "markdown",
            Self::Html => "html",
            Self::Link => "link",
            Self::Blob => "blob",
        }
    }
}

/// Validated content supplied for a create or full-document update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentInput {
    Text(String),
    Markdown(String),
    Html(String),
    Link(String),
    Blob { mime: String, bytes: Vec<u8> },
}

impl ContentInput {
    /// Build a binary input from base64 supplied by the model tool.
    pub fn blob_from_base64(
        mime: impl Into<String>,
        data_base64: &str,
    ) -> Result<Self, PublishError> {
        let encoded_len = data_base64.len();
        let max_encoded = (DEFAULT_MAX_BLOB_BYTES / 3 + 1) * 4;
        if encoded_len > max_encoded {
            return Err(PublishError::TooLarge {
                message: format!(
                    "blob is too large (maximum {} bytes)",
                    DEFAULT_MAX_BLOB_BYTES
                ),
            });
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data_base64.trim())
            .map_err(|_| {
                PublishError::Invalid("blob data_base64 is not valid base64".to_string())
            })?;
        Ok(Self::Blob {
            mime: mime.into(),
            bytes,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishRequest {
    /// Existing document owned by the current task to update. `None` creates.
    pub document_id: Option<String>,
    /// Optional title. A new document inherits the task label when omitted.
    pub title: Option<String>,
    pub content: ContentInput,
}

impl PublishRequest {
    pub fn new(content: ContentInput) -> Self {
        Self {
            document_id: None,
            title: None,
            content,
        }
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn document_id(mut self, id: impl Into<String>) -> Self {
        self.document_id = Some(id.into());
        self
    }
}

/// Stored content. Binary bytes never leave the service except through the
/// dedicated content endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocumentContent {
    Text(String),
    Markdown(String),
    Html(String),
    Link(String),
    Blob { mime: String, bytes: Vec<u8> },
}

impl DocumentContent {
    pub fn kind(&self) -> ContentKind {
        match self {
            Self::Text(_) => ContentKind::Text,
            Self::Markdown(_) => ContentKind::Markdown,
            Self::Html(_) => ContentKind::Html,
            Self::Link(_) => ContentKind::Link,
            Self::Blob { .. } => ContentKind::Blob,
        }
    }

    pub fn mime_type(&self) -> &str {
        match self {
            Self::Text(_) => "text/plain; charset=utf-8",
            Self::Markdown(_) => "text/markdown; charset=utf-8",
            Self::Html(_) => "text/html; charset=utf-8",
            Self::Link(_) => "text/uri-list; charset=utf-8",
            Self::Blob { mime, .. } => mime,
        }
    }

    fn byte_len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Markdown(markdown) => markdown.len(),
            Self::Html(html) => html.len(),
            Self::Link(url) => url.len(),
            Self::Blob { bytes, .. } => bytes.len(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DocumentMetadata {
    pub id: String,
    pub version: u64,
    pub revision: u64,
    pub task_id: String,
    pub task_label: String,
    pub origin: DocumentOrigin,
    pub title: String,
    pub kind: ContentKind,
    pub mime_type: String,
    pub byte_len: usize,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    pub id: String,
    pub version: u64,
    pub revision: u64,
    pub task_id: String,
    pub task_label: String,
    pub origin: DocumentOrigin,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    pub content: DocumentContent,
}

impl Document {
    pub fn metadata(&self) -> DocumentMetadata {
        DocumentMetadata {
            id: self.id.clone(),
            version: self.version,
            revision: self.revision,
            task_id: self.task_id.clone(),
            task_label: self.task_label.clone(),
            origin: self.origin,
            title: self.title.clone(),
            kind: self.content.kind(),
            mime_type: self.content.mime_type().to_string(),
            byte_len: self.content.byte_len(),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }

    pub fn byte_len(&self) -> usize {
        self.content.byte_len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoreSnapshot {
    pub revision: u64,
    pub documents: Vec<DocumentMetadata>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PresentationEvent {
    DocumentPublished {
        revision: u64,
        document: DocumentMetadata,
    },
    DocumentEvicted {
        revision: u64,
        document_id: String,
    },
    Resync {
        revision: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishError {
    Invalid(String),
    NotFound(String),
    Forbidden(String),
    TooLarge { message: String },
}

impl std::fmt::Display for PublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(message) | Self::NotFound(message) | Self::Forbidden(message) => {
                f.write_str(message)
            }
            Self::TooLarge { message } => f.write_str(message),
        }
    }
}

impl std::error::Error for PublishError {}

struct StoreState {
    revision: u64,
    documents: VecDeque<Document>,
    total_bytes: usize,
}

/// Bounded in-memory document store with a revisioned event stream.
pub struct PresentationService {
    limits: PresentationLimits,
    state: RwLock<StoreState>,
    events: broadcast::Sender<PresentationEvent>,
}

impl Default for PresentationService {
    fn default() -> Self {
        Self::new(PresentationLimits::default())
    }
}

impl PresentationService {
    pub fn new(limits: PresentationLimits) -> Self {
        let (events, _) = broadcast::channel(256);
        Self {
            limits,
            state: RwLock::new(StoreState {
                revision: 0,
                documents: VecDeque::new(),
                total_bytes: 0,
            }),
            events,
        }
    }

    pub fn limits(&self) -> PresentationLimits {
        self.limits
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PresentationEvent> {
        self.events.subscribe()
    }

    pub fn revision(&self) -> u64 {
        self.state.read().unwrap().revision
    }

    pub fn document_count(&self) -> usize {
        self.state.read().unwrap().documents.len()
    }

    pub fn snapshot(&self) -> StoreSnapshot {
        let state = self.state.read().unwrap();
        let mut documents: Vec<DocumentMetadata> =
            state.documents.iter().map(Document::metadata).collect();
        documents.sort_by(|a, b| b.revision.cmp(&a.revision));
        StoreSnapshot {
            revision: state.revision,
            documents,
        }
    }

    pub fn get_document(&self, id: &str) -> Option<Document> {
        self.state
            .read()
            .unwrap()
            .documents
            .iter()
            .find(|doc| doc.id == id)
            .cloned()
    }

    /// Whether this task has already published at least one document. Used to
    /// avoid replacing an explicit rich deliverable with the text fallback.
    pub fn has_documents_for_task(&self, task_id: &str) -> bool {
        self.state
            .read()
            .unwrap()
            .documents
            .iter()
            .any(|doc| doc.task_id == task_id)
    }

    /// Create or update a document owned by `task_id`.
    pub fn publish_for_task(
        &self,
        task_id: &str,
        task_label: &str,
        origin: DocumentOrigin,
        request: PublishRequest,
    ) -> Result<Document, PublishError> {
        let task_id = task_id.trim();
        if task_id.is_empty() {
            return Err(PublishError::Invalid(
                "publication requires a task context".to_string(),
            ));
        }
        let task_label = normalize_task_label(task_label);
        let content = self.validate_content(task_id, request.content)?;
        let requested_title = request.title.as_deref().map(normalize_title).transpose()?;
        let now = chrono::Utc::now().to_rfc3339();

        let mut state = self.state.write().unwrap();
        let mut events = Vec::new();

        if let Some(document_id) = request.document_id.as_deref() {
            let index = state
                .documents
                .iter()
                .position(|doc| doc.id == document_id)
                .ok_or_else(|| {
                    PublishError::NotFound(format!("document '{document_id}' not found"))
                })?;
            let existing = &state.documents[index];
            if existing.task_id != task_id {
                return Err(PublishError::Forbidden(
                    "a task may only update documents it owns".to_string(),
                ));
            }
            let old_len = existing.byte_len();
            let new_len = content.byte_len();
            let projected_total = state.total_bytes - old_len + new_len;
            if new_len > self.limits.max_total_bytes {
                return Err(PublishError::TooLarge {
                    message: format!(
                        "document is {} bytes; board limit is {} bytes",
                        new_len, self.limits.max_total_bytes
                    ),
                });
            }

            // Evict other oldest documents if an update grows the store.
            if projected_total > self.limits.max_total_bytes {
                let victims = self.pick_update_evictions(
                    &state,
                    document_id,
                    projected_total - self.limits.max_total_bytes,
                );
                if projected_total
                    - victims
                        .iter()
                        .filter_map(|id| {
                            state
                                .documents
                                .iter()
                                .find(|doc| &doc.id == id)
                                .map(Document::byte_len)
                        })
                        .sum::<usize>()
                    > self.limits.max_total_bytes
                {
                    return Err(PublishError::TooLarge {
                        message: format!(
                            "document update exceeds the board memory limit ({} bytes)",
                            self.limits.max_total_bytes
                        ),
                    });
                }
                for victim_id in victims {
                    self.evict_unchecked(&mut state, &victim_id, &mut events);
                }
            }

            let revision = state.revision + 1;
            state.revision = revision;
            let index = state
                .documents
                .iter()
                .position(|doc| doc.id == document_id)
                .ok_or_else(|| {
                    PublishError::NotFound(format!("document '{document_id}' not found"))
                })?;
            let (document, updated_len) = {
                let existing = &mut state.documents[index];
                existing.version += 1;
                existing.revision = revision;
                existing.title = requested_title.unwrap_or_else(|| existing.title.clone());
                existing.updated_at = now;
                existing.content = content;
                (existing.clone(), existing.byte_len())
            };
            state.total_bytes = state.total_bytes - old_len + updated_len;
            events.push(PresentationEvent::DocumentPublished {
                revision,
                document: document.metadata(),
            });
            drop(state);
            self.broadcast(events);
            return Ok(document);
        }

        let new_len = content.byte_len();
        if new_len > self.limits.max_total_bytes || self.limits.max_documents == 0 {
            return Err(PublishError::TooLarge {
                message: format!(
                    "document is {} bytes; board limit is {} bytes (max {} documents)",
                    new_len, self.limits.max_total_bytes, self.limits.max_documents
                ),
            });
        }

        let mut victims = Vec::new();
        let mut projected_count = state.documents.len();
        let mut projected_bytes = state.total_bytes;
        for document in state.documents.iter() {
            if projected_count < self.limits.max_documents
                && projected_bytes + new_len <= self.limits.max_total_bytes
            {
                break;
            }
            victims.push(document.id.clone());
            projected_count -= 1;
            projected_bytes = projected_bytes.saturating_sub(document.byte_len());
        }
        if projected_count >= self.limits.max_documents
            || projected_bytes + new_len > self.limits.max_total_bytes
        {
            return Err(PublishError::TooLarge {
                message: format!(
                    "document needs {new_len} bytes but the board is full ({} bytes, {} documents)",
                    self.limits.max_total_bytes, self.limits.max_documents
                ),
            });
        }
        for victim_id in victims {
            self.evict_unchecked(&mut state, &victim_id, &mut events);
        }

        let revision = state.revision + 1;
        state.revision = revision;
        let id = format!("doc_{}", uuid::Uuid::new_v4().simple());
        let title = requested_title.unwrap_or_else(|| {
            let derived = truncate_chars(&task_label, 80);
            if derived.is_empty() {
                "Resultado".to_string()
            } else {
                derived
            }
        });
        let document = Document {
            id,
            version: 1,
            revision,
            task_id: task_id.to_string(),
            task_label: task_label.clone(),
            origin,
            title,
            created_at: now.clone(),
            updated_at: now,
            content,
        };
        state.total_bytes += document.byte_len();
        events.push(PresentationEvent::DocumentPublished {
            revision,
            document: document.metadata(),
        });
        state.documents.push_back(document.clone());
        drop(state);
        self.broadcast(events);
        Ok(document)
    }

    /// Publish the automatic text fallback for a successfully completed task.
    /// Returns `None` when an explicit document already exists, when the text
    /// is blank, or when no document could be stored.
    pub fn publish_auto_result(
        &self,
        task_id: &str,
        task_label: &str,
        origin: DocumentOrigin,
        result: &str,
    ) -> Option<Document> {
        if self.has_documents_for_task(task_id) || result.trim().is_empty() {
            return None;
        }
        let text = truncate_bytes_with_notice(result, self.limits.max_text_bytes);
        let label = normalize_task_label(task_label);
        let title = if label.is_empty() {
            "Resultado".to_string()
        } else {
            format!("Resultado: {}", truncate_chars(&label, 80))
        };
        let request = PublishRequest::new(ContentInput::Text(text)).title(title);
        match self.publish_for_task(task_id, task_label, origin, request) {
            Ok(document) => Some(document),
            Err(_) => None,
        }
    }

    fn validate_content(
        &self,
        _task_id: &str,
        content: ContentInput,
    ) -> Result<DocumentContent, PublishError> {
        match content {
            ContentInput::Text(text) => {
                validate_text("text", &text, self.limits.max_text_bytes)?;
                Ok(DocumentContent::Text(text))
            }
            ContentInput::Markdown(markdown) => {
                validate_text("markdown", &markdown, self.limits.max_text_bytes)?;
                Ok(DocumentContent::Markdown(markdown))
            }
            ContentInput::Html(html) => {
                validate_text("html", &html, self.limits.max_text_bytes)?;
                Ok(DocumentContent::Html(html))
            }
            ContentInput::Link(url) => {
                validate_link(&url)?;
                Ok(DocumentContent::Link(url))
            }
            ContentInput::Blob { mime, bytes } => {
                let mime = normalize_mime(&mime)?;
                if bytes.is_empty() {
                    return Err(PublishError::Invalid(
                        "blob content cannot be empty".to_string(),
                    ));
                }
                if bytes.len() > self.limits.max_blob_bytes {
                    return Err(PublishError::TooLarge {
                        message: format!(
                            "blob is {} bytes; limit is {} bytes",
                            bytes.len(),
                            self.limits.max_blob_bytes
                        ),
                    });
                }
                Ok(DocumentContent::Blob { mime, bytes })
            }
        }
    }

    fn pick_update_evictions(
        &self,
        state: &StoreState,
        protected: &str,
        mut need: usize,
    ) -> Vec<String> {
        let mut victims = Vec::new();
        for document in state.documents.iter() {
            if need == 0 {
                break;
            }
            if document.id == protected {
                continue;
            }
            victims.push(document.id.clone());
            need = need.saturating_sub(document.byte_len());
        }
        victims
    }

    fn evict_unchecked(
        &self,
        state: &mut StoreState,
        id: &str,
        events: &mut Vec<PresentationEvent>,
    ) {
        if let Some(index) = state.documents.iter().position(|doc| doc.id == id)
            && let Some(removed) = state.documents.remove(index)
        {
            state.total_bytes = state.total_bytes.saturating_sub(removed.byte_len());
            state.revision += 1;
            events.push(PresentationEvent::DocumentEvicted {
                revision: state.revision,
                document_id: id.to_string(),
            });
        }
    }

    fn broadcast(&self, events: Vec<PresentationEvent>) {
        for event in events {
            let _ = self.events.send(event);
        }
    }
}

fn normalize_title(raw: &str) -> Result<String, PublishError> {
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return Err(PublishError::Invalid("title cannot be empty".to_string()));
    }
    if trimmed.chars().count() > MAX_TITLE_CHARS {
        return Err(PublishError::Invalid(format!(
            "title is too long (maximum {MAX_TITLE_CHARS} characters)"
        )));
    }
    Ok(trimmed.to_string())
}

fn normalize_task_label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    cleaned.trim().to_string()
}

fn validate_text(field: &str, value: &str, max_bytes: usize) -> Result<(), PublishError> {
    if value.trim().is_empty() {
        return Err(PublishError::Invalid(format!(
            "{field} content cannot be empty"
        )));
    }
    if value.as_bytes().contains(&0) {
        return Err(PublishError::Invalid(format!(
            "{field} content cannot contain NUL bytes"
        )));
    }
    if value.len() > max_bytes {
        return Err(PublishError::TooLarge {
            message: format!(
                "{field} is {} bytes; limit is {} bytes",
                value.len(),
                max_bytes
            ),
        });
    }
    Ok(())
}

fn validate_link(raw: &str) -> Result<(), PublishError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PublishError::Invalid("url cannot be empty".to_string()));
    }
    if trimmed.len() > MAX_URL_BYTES {
        return Err(PublishError::Invalid(format!(
            "url is too long (maximum {MAX_URL_BYTES} bytes)"
        )));
    }
    let url = url::Url::parse(trimmed)
        .map_err(|_| PublishError::Invalid("url is not a valid absolute URL".to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(PublishError::Invalid(
            "only http(s) URLs can be presented".to_string(),
        ));
    }
    if url.host_str().is_none() {
        return Err(PublishError::Invalid("url must include a host".to_string()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(PublishError::Invalid(
            "urls with embedded credentials are not allowed".to_string(),
        ));
    }
    Ok(())
}

fn normalize_mime(raw: &str) -> Result<String, PublishError> {
    let mime = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let mut parts = mime.split('/');
    let (Some(major), Some(minor), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(PublishError::Invalid(
            "mime must use type/subtype syntax".to_string(),
        ));
    };
    let valid = |token: &str| {
        !token.is_empty()
            && token.len() <= 64
            && token
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '+' | '-' | '_'))
    };
    if !valid(major) || !valid(minor) {
        return Err(PublishError::Invalid(
            "mime contains invalid characters".to_string(),
        ));
    }
    Ok(mime)
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn truncate_bytes_with_notice(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let notice = "\n\n[Resultado truncado en el tablero; consulta el resumen hablado.]";
    let budget = max_bytes.saturating_sub(notice.len());
    let mut end = budget;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &text[..end], notice)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> PresentationService {
        PresentationService::default()
    }

    #[test]
    fn explicit_document_is_bounded_and_correlated_to_task() {
        let service = service();
        let doc = service
            .publish_for_task(
                "task-1",
                "Investigar",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Markdown("# Hola".into())).title("Informe"),
            )
            .unwrap();
        assert_eq!(doc.task_id, "task-1");
        assert_eq!(doc.version, 1);
        assert_eq!(doc.content.kind(), ContentKind::Markdown);
        assert!(service.has_documents_for_task("task-1"));
        assert!(!service.has_documents_for_task("task-2"));
        let snapshot = service.snapshot();
        assert_eq!(snapshot.revision, 1);
        assert_eq!(snapshot.documents.len(), 1);
        assert_eq!(snapshot.documents[0].title, "Informe");
    }

    #[test]
    fn another_task_cannot_update_the_document() {
        let service = service();
        let doc = service
            .publish_for_task(
                "task-1",
                "Uno",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("original".into())),
            )
            .unwrap();
        let error = service
            .publish_for_task(
                "task-2",
                "Dos",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("hijack".into())).document_id(&doc.id),
            )
            .unwrap_err();
        assert!(matches!(error, PublishError::Forbidden(_)));
        assert_eq!(
            service.get_document(&doc.id).unwrap().content,
            DocumentContent::Text("original".into())
        );
    }

    #[test]
    fn own_task_can_update_and_revision_increases() {
        let service = service();
        let doc = service
            .publish_for_task(
                "task-1",
                "Uno",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("v1".into())).title("T"),
            )
            .unwrap();
        let updated = service
            .publish_for_task(
                "task-1",
                "Uno",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("v2".into())).document_id(&doc.id),
            )
            .unwrap();
        assert_eq!(updated.id, doc.id);
        assert_eq!(updated.version, 2);
        assert_eq!(updated.revision, 2);
        assert_eq!(updated.title, "T");
        assert_eq!(updated.content, DocumentContent::Text("v2".into()));
        assert_eq!(service.snapshot().documents.len(), 1);
    }

    #[test]
    fn auto_result_is_skipped_when_task_published_rich_content() {
        let service = service();
        service
            .publish_for_task(
                "task-1",
                "Uno",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Html("<p>rich</p>".into())),
            )
            .unwrap();
        assert!(
            service
                .publish_auto_result("task-1", "Uno", DocumentOrigin::DeepWorker, "plain")
                .is_none()
        );
        assert_eq!(service.document_count(), 1);

        let auto = service
            .publish_auto_result("task-2", "Dos", DocumentOrigin::DeepWorker, "resultado")
            .unwrap();
        assert_eq!(auto.origin, DocumentOrigin::DeepWorker);
        assert_eq!(auto.content, DocumentContent::Text("resultado".into()));
    }

    #[test]
    fn auto_result_keeps_large_results_beyond_control_truncation() {
        let service = service();
        let text = "x".repeat(100_000);
        let doc = service
            .publish_auto_result("task", "Grande", DocumentOrigin::DeepWorker, &text)
            .unwrap();
        assert!(doc.byte_len() > 32 * 1024);
        assert_eq!(doc.byte_len(), text.len());
    }

    #[test]
    fn rejects_unsafe_or_invalid_content() {
        let service = service();
        for content in [
            ContentInput::Text("  ".into()),
            ContentInput::Text("a\0b".into()),
            ContentInput::Link("javascript:alert(1)".into()),
            ContentInput::Link("file:///etc/passwd".into()),
            ContentInput::Link("https://user:pass@example.com/x".into()),
            ContentInput::Blob {
                mime: "not a mime".into(),
                bytes: vec![1],
            },
            ContentInput::Blob {
                mime: "image/png".into(),
                bytes: vec![],
            },
        ] {
            let result = service.publish_for_task(
                "task",
                "label",
                DocumentOrigin::Concierge,
                PublishRequest::new(content.clone()),
            );
            assert!(result.is_err(), "invalid content should fail: {content:?}");
            assert_eq!(service.document_count(), 0);
        }
        assert!(
            service
                .publish_for_task(
                    "task",
                    "label",
                    DocumentOrigin::Concierge,
                    PublishRequest::new(ContentInput::Link("https://example.com/a".into())),
                )
                .is_ok()
        );
    }

    #[test]
    fn trims_mime_parameters_and_accepts_common_media() {
        let result = ContentInput::blob_from_base64("Image/PNG; charset=binary", "AQID").unwrap();
        let service = service();
        let doc = service
            .publish_for_task(
                "task",
                "label",
                DocumentOrigin::Concierge,
                PublishRequest::new(result),
            )
            .unwrap();
        assert_eq!(doc.metadata().mime_type, "image/png");
        assert_eq!(doc.metadata().byte_len, 3);
    }

    #[test]
    fn evicts_oldest_documents_when_count_or_memory_limit_is_exceeded() {
        let service = PresentationService::new(PresentationLimits {
            max_documents: 2,
            max_text_bytes: 100,
            max_blob_bytes: 100,
            max_total_bytes: 12,
        });
        let first = service
            .publish_for_task(
                "t",
                "l",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("12345".into())),
            )
            .unwrap();
        let second = service
            .publish_for_task(
                "t",
                "l",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("67890".into())),
            )
            .unwrap();
        assert_eq!(service.document_count(), 2);
        let third = service
            .publish_for_task(
                "t",
                "l",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("abcde".into())),
            )
            .unwrap();
        assert_eq!(service.document_count(), 2);
        assert!(service.get_document(&first.id).is_none());
        assert!(service.get_document(&second.id).is_some());
        assert!(service.get_document(&third.id).is_some());
        assert_eq!(service.revision(), 4); // eviction revision + publish revision per extra doc
    }

    #[test]
    fn update_that_evicts_older_docs_still_updates_the_right_document() {
        let service = PresentationService::new(PresentationLimits {
            max_documents: 3,
            max_text_bytes: 100,
            max_blob_bytes: 100,
            max_total_bytes: 12,
        });
        let first = service
            .publish_for_task(
                "task",
                "l",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("aaaa".into())).title("first"),
            )
            .unwrap();
        let target = service
            .publish_for_task(
                "task",
                "l",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("bbbb".into())).title("target"),
            )
            .unwrap();
        let updated = service
            .publish_for_task(
                "task",
                "l",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("ccccccccc".into())).document_id(&target.id),
            )
            .unwrap();
        assert_eq!(updated.id, target.id);
        assert_eq!(updated.title, "target");
        assert_eq!(updated.content, DocumentContent::Text("ccccccccc".into()));
        assert!(service.get_document(&first.id).is_none());
        assert!(service.get_document(&target.id).is_some());
    }

    #[test]
    fn events_are_ordered_and_revisioned() {
        let service = service();
        let mut rx = service.subscribe();
        let first = service
            .publish_for_task(
                "task",
                "label",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("one".into())),
            )
            .unwrap();
        let event = rx.try_recv().unwrap();
        match event {
            PresentationEvent::DocumentPublished { revision, document } => {
                assert_eq!(revision, 1);
                assert_eq!(document.id, first.id);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
