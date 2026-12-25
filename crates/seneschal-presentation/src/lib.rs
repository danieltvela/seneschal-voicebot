//! Shared Presentation Board model and bounded in-memory store (issue #47).
//!
//! The deep worker publishes user-facing documents here. The HTTP/SSE adapter
//! lives in `seneschal-control`; this crate deliberately has no Axum dependency
//! so the worker can depend on it without linking the Control server.

use std::collections::VecDeque;
use std::path::{Component, Path, PathBuf};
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
/// Optional textual source/recipe kept with a document so a later task can
/// reopen and edit it without relying on ephemeral staging files.
pub const MAX_SOURCE_BYTES: usize = 128 * 1024;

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
    /// Existing document to update. Explicit concierge documents may be
    /// updated by a later task; automatic results stay task-owned.
    pub document_id: Option<String>,
    /// Optional title. A new document inherits the task label when omitted.
    pub title: Option<String>,
    /// Optional textual source (Mermaid code, original HTML/attribution…)
    /// kept with the document for later `read`/edit operations. On update
    /// `None` preserves the existing source; `Some("")` clears it.
    pub source: Option<String>,
    pub content: ContentInput,
}

impl PublishRequest {
    pub fn new(content: ContentInput) -> Self {
        Self {
            document_id: None,
            title: None,
            source: None,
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

    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }
}

/// Request to publish a file already staged by this task's filesystem helper.
/// `path` must be relative to the task-owned staging directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedFileRequest {
    pub document_id: Option<String>,
    pub title: Option<String>,
    pub source: Option<String>,
    pub path: String,
}

impl StagedFileRequest {
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            document_id: None,
            title: None,
            source: None,
            path: path.into(),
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

    pub fn source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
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
    /// Whether an editable textual source/recipe is stored with the document.
    pub has_source: bool,
    pub source_bytes: usize,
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
    /// Most recent task that published or updated this document. Used so a
    /// follow-up task that edits an existing document is still recognized as
    /// having produced explicit content (no duplicate automatic fallback).
    pub last_task_id: String,
    pub origin: DocumentOrigin,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    pub source: Option<String>,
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
            has_source: self.source.is_some(),
            source_bytes: self.source.as_ref().map_or(0, String::len),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }

    pub fn byte_len(&self) -> usize {
        self.content.byte_len()
    }

    /// Total bytes charged against the board's memory budget.
    pub fn memory_bytes(&self) -> usize {
        self.byte_len() + self.source.as_ref().map_or(0, String::len)
    }

    /// Explicit concierge documents are user-facing artifacts that a later
    /// follow-up task may edit by id. Automatic result fallbacks stay owned by
    /// the task that produced them.
    pub fn editable_by_any_task(&self) -> bool {
        self.origin == DocumentOrigin::Concierge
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
    /// Optional root for per-task staged files. Only task subdirectories are
    /// ever readable by `publish_file_for_task`.
    staging_root: Option<PathBuf>,
}

impl Default for PresentationService {
    fn default() -> Self {
        Self::new(PresentationLimits::default())
    }
}

impl PresentationService {
    pub fn new(limits: PresentationLimits) -> Self {
        Self {
            limits,
            state: RwLock::new(StoreState {
                revision: 0,
                documents: VecDeque::new(),
                total_bytes: 0,
            }),
            events: broadcast::channel(256).0,
            staging_root: None,
        }
    }

    /// Create a service whose per-task staging root is fixed at `root`. The
    /// directory is created lazily when a task asks for its staging path.
    pub fn with_staging_root(limits: PresentationLimits, root: impl Into<PathBuf>) -> Self {
        Self {
            staging_root: Some(root.into()),
            ..Self::new(limits)
        }
    }

    /// Absolute task-owned directory where this task's specialist may drop
    /// local files for `present_content type="file"`. The directory is created
    /// on demand and symlink escapes are rejected.
    pub fn task_staging_dir(&self, task_id: &str) -> Result<PathBuf, PublishError> {
        let root = self.staging_root.as_ref().ok_or_else(|| {
            PublishError::Invalid("el almacenamiento de archivos no está configurado".to_string())
        })?;
        validate_task_id(task_id)?;
        std::fs::create_dir_all(root).map_err(|error| {
            PublishError::Invalid(format!(
                "no se pudo crear la zona de archivos {}: {error}",
                root.display()
            ))
        })?;
        let canonical_root = std::fs::canonicalize(root).map_err(|error| {
            PublishError::Invalid(format!(
                "no se pudo resolver la zona de archivos {}: {error}",
                root.display()
            ))
        })?;
        let dir = canonical_root.join(task_id);
        std::fs::create_dir_all(&dir).map_err(|error| {
            PublishError::Invalid(format!(
                "no se pudo crear la carpeta de la tarea {}: {error}",
                dir.display()
            ))
        })?;
        let canonical_dir = std::fs::canonicalize(&dir).map_err(|error| {
            PublishError::Invalid(format!(
                "no se pudo resolver la carpeta de la tarea {}: {error}",
                dir.display()
            ))
        })?;
        if !canonical_dir.starts_with(&canonical_root) || canonical_dir == canonical_root {
            return Err(PublishError::Forbidden(
                "la carpeta de la tarea sale de la zona de archivos".to_string(),
            ));
        }
        Ok(canonical_dir)
    }

    /// Read a task-staged file directly from disk and publish it as a managed
    /// blob. The file path is relative to the task staging directory, must not
    /// escape it (including via symlinks), and is removed after success.
    pub fn publish_file_for_task(
        &self,
        task_id: &str,
        task_label: &str,
        origin: DocumentOrigin,
        request: StagedFileRequest,
    ) -> Result<Document, PublishError> {
        let task_dir = self.task_staging_dir(task_id)?;
        let relative = validate_relative_path(&request.path)?;
        let candidate = task_dir.join(&relative);
        let canonical = std::fs::canonicalize(&candidate).map_err(|error| {
            PublishError::Invalid(format!(
                "no se pudo abrir '{}' en la zona de la tarea: {error}",
                request.path
            ))
        })?;
        if !canonical.starts_with(&task_dir) || canonical == task_dir {
            return Err(PublishError::Forbidden(
                "la ruta del archivo sale de la zona de la tarea".to_string(),
            ));
        }
        let metadata = std::fs::metadata(&canonical).map_err(|error| {
            PublishError::Invalid(format!("no se pudo inspeccionar el archivo: {error}"))
        })?;
        if !metadata.is_file() {
            return Err(PublishError::Invalid(
                "la ruta debe apuntar a un archivo regular".to_string(),
            ));
        }
        if metadata.len() == 0 {
            return Err(PublishError::Invalid(
                "el archivo está vacío y no se puede publicar".to_string(),
            ));
        }
        if metadata.len() > self.limits.max_blob_bytes as u64 {
            return Err(PublishError::TooLarge {
                message: format!(
                    "el archivo pesa {} bytes; el máximo es {} bytes",
                    metadata.len(),
                    self.limits.max_blob_bytes
                ),
            });
        }
        let bytes = std::fs::read(&canonical).map_err(|error| {
            PublishError::Invalid(format!("no se pudo leer el archivo: {error}"))
        })?;
        if bytes.is_empty() || bytes.len() > self.limits.max_blob_bytes {
            return Err(PublishError::TooLarge {
                message: format!(
                    "el archivo pesa {} bytes; el máximo es {} bytes",
                    bytes.len(),
                    self.limits.max_blob_bytes
                ),
            });
        }
        let mime = mime_guess::from_path(&canonical)
            .first_or_octet_stream()
            .essence_str()
            .to_string();
        let title = request.title.or_else(|| {
            canonical
                .file_stem()
                .and_then(|stem| stem.to_str())
                .map(str::to_string)
                .filter(|stem| !stem.trim().is_empty())
        });
        let mut publish_request = PublishRequest::new(ContentInput::Blob { mime, bytes });
        if let Some(title) = title {
            publish_request = publish_request.title(title);
        }
        if let Some(document_id) = request.document_id {
            publish_request = publish_request.document_id(document_id);
        }
        if let Some(source) = request.source {
            publish_request = publish_request.source(source);
        }
        let document = self.publish_for_task(task_id, task_label, origin, publish_request)?;
        let _ = std::fs::remove_file(&canonical);
        Ok(document)
    }

    /// Remove every entry under the staging root. Safe to call at daemon
    /// startup because no previous-process task can still own a staging file.
    pub fn cleanup_all_staging(&self) {
        let Some(root) = self.staging_root.as_ref() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            let file_type = metadata.file_type();
            if file_type.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else if file_type.is_file() || file_type.is_symlink() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }

    /// Best-effort removal of one task's staging directory after the task has
    /// reached a terminal state. Never removes anything outside the root.
    pub fn cleanup_task_staging(&self, task_id: &str) {
        let Some(root) = self.staging_root.as_ref() else {
            return;
        };
        if validate_task_id(task_id).is_err() {
            return;
        }
        let Ok(canonical_root) = std::fs::canonicalize(root) else {
            return;
        };
        let task_dir = canonical_root.join(task_id);
        let Ok(canonical_task) = std::fs::canonicalize(&task_dir) else {
            return;
        };
        if canonical_task.starts_with(&canonical_root) && canonical_task != canonical_root {
            let _ = std::fs::remove_dir_all(&canonical_task);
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
            .any(|doc| doc.task_id == task_id || doc.last_task_id == task_id)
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
        let source_update = validate_source(request.source)?;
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
            if existing.task_id != task_id && !existing.editable_by_any_task() {
                return Err(PublishError::Forbidden(
                    "only the originating task or a later concierge call may update a non-editable result"
                        .to_string(),
                ));
            }
            let old_len = existing.memory_bytes();
            let new_source_len = match &source_update {
                Some(Some(source)) => source.len(),
                Some(None) => 0,
                None => existing.source.as_ref().map_or(0, String::len),
            };
            let new_len = content.byte_len() + new_source_len;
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
                                .map(Document::memory_bytes)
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
                existing.last_task_id = task_id.to_string();
                existing.content = content;
                if let Some(source_update) = source_update {
                    existing.source = source_update;
                }
                (existing.clone(), existing.memory_bytes())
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

        let new_source = source_update.flatten();
        let new_source_len = new_source.as_ref().map_or(0, String::len);
        let new_len = content.byte_len() + new_source_len;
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
            projected_bytes = projected_bytes.saturating_sub(document.memory_bytes());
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
            last_task_id: task_id.to_string(),
            origin,
            title,
            created_at: now.clone(),
            updated_at: now,
            source: new_source,
            content,
        };
        state.total_bytes += document.memory_bytes();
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
            need = need.saturating_sub(document.memory_bytes());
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
            state.total_bytes = state.total_bytes.saturating_sub(removed.memory_bytes());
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

fn validate_task_id(task_id: &str) -> Result<(), PublishError> {
    if task_id.is_empty()
        || task_id.len() > 64
        || task_id == "."
        || task_id == ".."
        || !task_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
    {
        return Err(PublishError::Invalid(
            "identificador de tarea inválido para la zona de archivos".to_string(),
        ));
    }
    Ok(())
}

fn validate_relative_path(raw: &str) -> Result<PathBuf, PublishError> {
    let path = Path::new(raw);
    if raw.trim().is_empty() || raw.contains('\0') || path.is_absolute() {
        return Err(PublishError::Invalid(
            "la ruta debe ser relativa a la zona de archivos de la tarea".to_string(),
        ));
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(PublishError::Forbidden(
                    "la ruta no puede salir de la zona de archivos de la tarea".to_string(),
                ));
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(PublishError::Invalid(
            "la ruta debe apuntar a un archivo".to_string(),
        ));
    }
    Ok(clean)
}

/// Validate optional editable source. `Ok(None)` absent, `Ok(Some(None))`
/// explicit clear, `Ok(Some(Some(text)))` stored source.
fn validate_source(raw: Option<String>) -> Result<Option<Option<String>>, PublishError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.as_bytes().contains(&0) {
        return Err(PublishError::Invalid(
            "source cannot contain NUL bytes".to_string(),
        ));
    }
    if raw.len() > MAX_SOURCE_BYTES {
        return Err(PublishError::TooLarge {
            message: format!(
                "source is {} bytes; limit is {} bytes",
                raw.len(),
                MAX_SOURCE_BYTES
            ),
        });
    }
    if raw.trim().is_empty() {
        return Ok(Some(None));
    }
    Ok(Some(Some(raw)))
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
    fn automatic_result_cannot_be_updated_by_another_task() {
        let service = service();
        let doc = service
            .publish_for_task(
                "task-1",
                "Uno",
                DocumentOrigin::DeepWorker,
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
    fn later_task_can_update_concierge_document_and_source_is_preserved_or_cleared() {
        let service = service();
        let doc = service
            .publish_for_task(
                "task-1",
                "Uno",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Blob {
                    mime: "image/png".into(),
                    bytes: vec![1, 2, 3],
                })
                .title("Diagrama")
                .source("flowchart TD\nA-->B"),
            )
            .unwrap();
        assert!(doc.metadata().has_source);
        assert_eq!(doc.source.as_deref(), Some("flowchart TD\nA-->B"));

        // Follow-up task updates content without source: existing source kept.
        let updated = service
            .publish_for_task(
                "task-2",
                "Dos",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Blob {
                    mime: "image/png".into(),
                    bytes: vec![4, 5, 6],
                })
                .document_id(&doc.id),
            )
            .unwrap();
        assert_eq!(updated.version, 2);
        assert_eq!(updated.source.as_deref(), Some("flowchart TD\nA-->B"));
        assert_eq!(updated.title, "Diagrama");
        assert_eq!(updated.task_id, "task-1");
        assert_eq!(updated.last_task_id, "task-2");
        // The follow-up task produced explicit content; no duplicate auto text.
        assert!(service.has_documents_for_task("task-2"));
        assert!(
            service
                .publish_auto_result("task-2", "Dos", DocumentOrigin::DeepWorker, "resumen")
                .is_none()
        );

        // Explicit empty source clears it.
        let cleared = service
            .publish_for_task(
                "task-3",
                "Tres",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Blob {
                    mime: "image/png".into(),
                    bytes: vec![7],
                })
                .document_id(&doc.id)
                .source(""),
            )
            .unwrap();
        assert_eq!(cleared.version, 3);
        assert!(cleared.source.is_none());
        assert!(!cleared.metadata().has_source);
    }

    #[test]
    fn source_is_bounded_and_memory_accounting_counts_it() {
        let service = PresentationService::new(PresentationLimits {
            max_documents: 2,
            max_text_bytes: 100,
            max_blob_bytes: 100,
            max_total_bytes: 30,
        });
        let first = service
            .publish_for_task(
                "task",
                "label",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("12345".into())).source("abcdefghij"), // 15 bytes total
            )
            .unwrap();
        let second = service
            .publish_for_task(
                "task",
                "label",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("67890".into())).source("abcdefghij"), // 15 bytes total => 30
            )
            .unwrap();
        assert_eq!(service.document_count(), 2);
        // Third 15-byte doc evicts the oldest; source bytes count too.
        let third = service
            .publish_for_task(
                "task",
                "label",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("zzzzz".into())).source("abcdefghij"),
            )
            .unwrap();
        assert!(service.get_document(&first.id).is_none());
        assert!(service.get_document(&second.id).is_some());
        assert!(service.get_document(&third.id).is_some());

        let too_large = service
            .publish_for_task(
                "task",
                "label",
                DocumentOrigin::Concierge,
                PublishRequest::new(ContentInput::Text("ok".into()))
                    .source("x".repeat(MAX_SOURCE_BYTES + 1)),
            )
            .unwrap_err();
        assert!(matches!(too_large, PublishError::TooLarge { .. }));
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

    #[test]
    fn staged_file_is_published_directly_as_blob_and_removed_after_success() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("staging");
        let service = PresentationService::with_staging_root(PresentationLimits::default(), &root);
        let task_dir = service.task_staging_dir("task-file").unwrap();
        let image = vec![0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46];
        std::fs::write(task_dir.join("foto.jpg"), &image).unwrap();

        let document = service
            .publish_file_for_task(
                "task-file",
                "Prueba",
                DocumentOrigin::Concierge,
                StagedFileRequest::new("foto.jpg").title("Foto de prueba"),
            )
            .unwrap();
        assert_eq!(document.title, "Foto de prueba");
        let metadata = document.metadata();
        assert_eq!(metadata.kind, ContentKind::Blob);
        assert_eq!(metadata.mime_type, "image/jpeg");
        assert_eq!(metadata.byte_len, image.len());
        assert_eq!(
            document.content,
            DocumentContent::Blob {
                mime: "image/jpeg".into(),
                bytes: image,
            }
        );
        assert!(!task_dir.join("foto.jpg").exists());
    }

    #[test]
    fn staged_file_rejects_traversal_absolute_paths_and_symlink_escapes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("staging");
        let outside = temp.path().join("secret.jpg");
        std::fs::write(&outside, b"secret").unwrap();
        let service = PresentationService::with_staging_root(PresentationLimits::default(), &root);
        let task_dir = service.task_staging_dir("task-safe").unwrap();

        for bad in [
            "../secret.jpg".to_string(),
            outside.to_string_lossy().into_owned(),
            "sub/../../secret.jpg".to_string(),
            "".to_string(),
        ] {
            let result = service.publish_file_for_task(
                "task-safe",
                "Prueba",
                DocumentOrigin::Concierge,
                StagedFileRequest::new(bad.clone()),
            );
            assert!(result.is_err(), "path '{bad}' must be rejected");
        }
        assert_eq!(service.document_count(), 0);

        #[cfg(unix)]
        {
            let link = task_dir.join("escape.jpg");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            let result = service.publish_file_for_task(
                "task-safe",
                "Prueba",
                DocumentOrigin::Concierge,
                StagedFileRequest::new("escape.jpg"),
            );
            assert!(matches!(result, Err(PublishError::Forbidden(_))));
        }
        assert_eq!(service.document_count(), 0);
    }

    #[test]
    fn staged_file_enforces_blob_limit_and_rejects_empty_files() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("staging");
        let service = PresentationService::with_staging_root(
            PresentationLimits {
                max_blob_bytes: 4,
                ..PresentationLimits::default()
            },
            &root,
        );
        let task_dir = service.task_staging_dir("task-limits").unwrap();
        std::fs::write(task_dir.join("big.jpg"), b"12345").unwrap();
        let error = service
            .publish_file_for_task(
                "task-limits",
                "Prueba",
                DocumentOrigin::Concierge,
                StagedFileRequest::new("big.jpg"),
            )
            .unwrap_err();
        assert!(matches!(error, PublishError::TooLarge { .. }));
        assert!(task_dir.join("big.jpg").exists());

        std::fs::write(task_dir.join("empty.jpg"), b"").unwrap();
        assert!(
            service
                .publish_file_for_task(
                    "task-limits",
                    "Prueba",
                    DocumentOrigin::Concierge,
                    StagedFileRequest::new("empty.jpg"),
                )
                .is_err()
        );
        assert_eq!(service.document_count(), 0);
    }

    #[test]
    fn cleanup_task_staging_removes_only_that_task_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("staging");
        let service = PresentationService::with_staging_root(PresentationLimits::default(), &root);
        let one = service.task_staging_dir("task-one").unwrap();
        let two = service.task_staging_dir("task-two").unwrap();
        std::fs::write(one.join("x.jpg"), b"x").unwrap();
        std::fs::write(two.join("y.jpg"), b"y").unwrap();

        service.cleanup_task_staging("task-one");
        assert!(!one.exists());
        assert!(two.join("y.jpg").exists());
        service.cleanup_task_staging("../task-two");
        assert!(two.join("y.jpg").exists());

        // Startup cleanup removes every stale entry, including files/dirs left
        // by previous-process mistakes, without following symlinks.
        std::fs::write(root.join("stray.txt"), b"stale").unwrap();
        #[cfg(unix)]
        {
            let outside = temp.path().join("outside-dir");
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(outside.join("keep.txt"), b"keep").unwrap();
            std::os::unix::fs::symlink(&outside, root.join("escape-link")).unwrap();
        }
        service.cleanup_all_staging();
        assert!(!one.exists());
        assert!(!two.exists());
        assert!(!root.join("stray.txt").exists());
        #[cfg(unix)]
        {
            assert!(temp.path().join("outside-dir/keep.txt").exists());
            assert!(std::fs::symlink_metadata(root.join("escape-link")).is_err());
        }
    }
}
