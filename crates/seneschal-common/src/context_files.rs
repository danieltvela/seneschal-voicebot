//! Human-editable Markdown files for the personal context that used to live
//! in SQLite: user profile facts, immutable rules and persistent memories.
//!
//! Files are resolved relative to the current working directory so they sit
//! next to `SENESCHAL.md`. Reads are tolerant of missing files (treated as
//! empty); writes are atomic and serialized by an internal async mutex.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::normalize_system_prompt;
use crate::db::{Database, Memory, NewMemory};

/// Base LLM system prompt file, resolved first in the working directory and
/// then in the directory containing the resolved config file.
pub const SYSTEM_PROMPT_FILE: &str = "SENESCHAL.md";
pub const USER_PROFILE_FILE: &str = "USER_PROFILE.md";
pub const IMMUTABLE_RULES_FILE: &str = "INMUTABLE_RULES.md";
pub const MEMORIES_FILE: &str = "MEMORIES.md";

const USER_PROFILE_HEADER: &str = "\
# User Profile

<!-- Managed by Seneschal. Edit values; keep the \"## key\" heading format. -->
";

const IMMUTABLE_RULES_HEADER: &str = "\
# Immutable Rules

<!-- Managed by Seneschal. The heading is the topic; the body is the rule. -->
";

const MEMORIES_HEADER: &str = "\
# Memories

<!-- Managed by Seneschal. Keep the \"## Memory <id> — <category>\" heading. -->
";

/// Report returned by [`ContextFiles::initialize`].
#[derive(Debug, Default)]
pub struct MigrationReport {
    pub migrated_profile_facts: usize,
    pub migrated_immutable_rules: usize,
    pub migrated_memories: usize,
    pub created_files: Vec<&'static str>,
}

/// Markdown-backed personal context store.
#[derive(Clone)]
pub struct ContextFiles {
    /// Working directory: the write target and the first read location.
    dir: Arc<PathBuf>,
    /// Optional installation directory (the one holding the config file) used
    /// as a read-only fallback when the file is absent from `dir`.
    fallback: Option<Arc<PathBuf>>,
    lock: Arc<Mutex<()>>,
}

impl ContextFiles {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self::with_fallback(dir, None)
    }

    /// Build a store that reads from `dir` first and falls back to
    /// `fallback` (the installation/config directory). Writes always go to
    /// `dir`, so bundled defaults are never modified.
    pub fn with_fallback(dir: impl Into<PathBuf>, fallback: Option<PathBuf>) -> Self {
        Self {
            dir: Arc::new(dir.into()),
            fallback: fallback.map(Arc::new),
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn dir(&self) -> &Path {
        self.dir.as_ref().as_path()
    }

    fn exists_anywhere(&self, name: &str) -> bool {
        self.dir.join(name).exists()
            || self
                .fallback
                .as_ref()
                .is_some_and(|fallback| fallback.join(name).exists())
    }

    fn user_profile_path(&self) -> PathBuf {
        self.dir.join(USER_PROFILE_FILE)
    }

    fn immutable_rules_path(&self) -> PathBuf {
        self.dir.join(IMMUTABLE_RULES_FILE)
    }

    fn memories_path(&self) -> PathBuf {
        self.dir.join(MEMORIES_FILE)
    }

    /// Create the files if needed and, when all three are missing, export the
    /// legacy SQLite rows into them once. Existing files are never overwritten.
    pub async fn initialize(&self, db: &Database) -> Result<MigrationReport> {
        let _guard = self.lock.lock().await;

        let paths = [
            self.user_profile_path(),
            self.immutable_rules_path(),
            self.memories_path(),
        ];
        let any_exists = self.exists_anywhere(USER_PROFILE_FILE)
            || self.exists_anywhere(IMMUTABLE_RULES_FILE)
            || self.exists_anywhere(MEMORIES_FILE);
        let mut report = MigrationReport::default();

        if !any_exists {
            // One-time migration from the legacy tables. Corrections are moved
            // to INMUTABLE_RULES.md and excluded from USER_PROFILE.md.
            let profile_rows = db
                .load_user_profile()
                .await
                .context("Failed to load legacy user profile")?;
            let rule_rows = db
                .get_immutable_rules()
                .await
                .context("Failed to load legacy immutable rules")?;
            let memories = db
                .load_active_memories()
                .await
                .context("Failed to load legacy memories")?;

            let profile_entries: Vec<ProfileEntry> = profile_rows
                .into_iter()
                .filter(|(key, _, _)| !is_correction_key(key))
                .map(|(key, value, confidence)| ProfileEntry {
                    key: normalize_key(&key),
                    value: flatten(&value),
                    confidence,
                    origin: "migration".to_string(),
                })
                .filter(|entry| !entry.value.is_empty())
                .collect();
            let rule_entries: Vec<RuleEntry> = rule_rows
                .into_iter()
                .map(|(key, value, _confidence)| RuleEntry {
                    topic: correction_topic(&key),
                    text: flatten(&value),
                    origin: "migration".to_string(),
                })
                .filter(|entry| !entry.topic.is_empty() && !entry.text.is_empty())
                .collect();
            let memory_entries: Vec<MemoryEntry> = memories
                .into_iter()
                .map(|memory| MemoryEntry {
                    id: memory.id,
                    category: flatten(&memory.category),
                    content: flatten(&memory.content),
                    origin: "migration".to_string(),
                    confidence: 1.0,
                })
                .filter(|entry| !entry.content.is_empty())
                .collect();

            report.migrated_profile_facts = profile_entries.len();
            report.migrated_immutable_rules = rule_entries.len();
            report.migrated_memories = memory_entries.len();

            self.write_raw(&paths[0], &render_user_profile(&profile_entries))
                .await?;
            self.write_raw(&paths[1], &render_immutable_rules(&rule_entries))
                .await?;
            self.write_raw(&paths[2], &render_memories(&memory_entries))
                .await?;
            report.created_files = vec![USER_PROFILE_FILE, IMMUTABLE_RULES_FILE, MEMORIES_FILE];

            if report.migrated_profile_facts
                + report.migrated_immutable_rules
                + report.migrated_memories
                > 0
            {
                info!(
                    target: "context",
                    profile = report.migrated_profile_facts,
                    rules = report.migrated_immutable_rules,
                    memories = report.migrated_memories,
                    "Migrated personal context from SQLite to Markdown files"
                );
            }
        }

        for (path, name, header) in [
            (&paths[0], USER_PROFILE_FILE, USER_PROFILE_HEADER),
            (&paths[1], IMMUTABLE_RULES_FILE, IMMUTABLE_RULES_HEADER),
            (&paths[2], MEMORIES_FILE, MEMORIES_HEADER),
        ] {
            // Never create an empty local file when a bundled default exists
            // in the installation directory: it would shadow the real one.
            if !self.exists_anywhere(name) {
                self.write_raw(path, header).await?;
                report.created_files.push(name);
            }
        }

        Ok(report)
    }

    /// Read the base system prompt from `SENESCHAL.md` on every call.
    ///
    /// Resolution matches the other personal context files: the working
    /// directory wins, then the config directory. Returns `Ok(None)` when the
    /// file is absent in both locations so callers can fall back to the
    /// legacy TOML/env prompt; an unreadable or blank file is an error.
    pub async fn load_system_prompt(&self) -> Result<Option<String>> {
        let Some((path, raw)) = self.read_context_file_opt(SYSTEM_PROMPT_FILE).await? else {
            return Ok(None);
        };
        let content = normalize_system_prompt(&raw);
        if content.trim().is_empty() {
            anyhow::bail!(
                "System prompt file {} is empty; refusing to use a blank prompt",
                path.display()
            );
        }
        Ok(Some(content))
    }

    pub async fn load_user_profile(&self) -> Result<Vec<(String, String, f64)>> {
        Ok(self
            .load_profile_records()
            .await?
            .into_iter()
            .map(|entry| (entry.key, entry.value, entry.confidence))
            .collect())
    }

    /// Full profile records including provenance and confidence, for review
    /// surfaces and undo.
    pub async fn load_profile_records(&self) -> Result<Vec<ProfileRecord>> {
        let raw = self.read_context_file(USER_PROFILE_FILE).await?;
        Ok(parse_user_profile(&raw)?
            .into_iter()
            .filter(|entry| !is_correction_key(&entry.key))
            .map(|entry| ProfileRecord {
                key: entry.key,
                value: entry.value,
                confidence: entry.confidence,
                origin: entry.origin,
            })
            .collect())
    }

    pub async fn load_immutable_rules(&self) -> Result<Vec<(String, String, f64)>> {
        Ok(self
            .load_rule_records()
            .await?
            .into_iter()
            .map(|entry| (entry.topic, entry.text, 1.0))
            .collect())
    }

    /// Full immutable-rule records including provenance.
    pub async fn load_rule_records(&self) -> Result<Vec<RuleRecord>> {
        let raw = self.read_context_file(IMMUTABLE_RULES_FILE).await?;
        Ok(parse_immutable_rules(&raw)?
            .into_iter()
            .map(|entry| RuleRecord {
                topic: entry.topic,
                text: entry.text,
                origin: entry.origin,
            })
            .collect())
    }

    pub async fn load_active_memories(&self) -> Result<Vec<Memory>> {
        Ok(self
            .load_memory_records()
            .await?
            .into_iter()
            .map(|entry| Memory {
                id: entry.id,
                content: entry.content,
                category: entry.category,
                source_session_id: None,
                created_at: String::new(),
                updated_at: String::new(),
            })
            .collect())
    }

    /// Full memory records including provenance and confidence.
    pub async fn load_memory_records(&self) -> Result<Vec<MemoryRecord>> {
        let raw = self.read_context_file(MEMORIES_FILE).await?;
        Ok(parse_memories(&raw)?
            .into_iter()
            .map(|entry| MemoryRecord {
                id: entry.id,
                category: entry.category,
                content: entry.content,
                origin: entry.origin,
                confidence: entry.confidence,
            })
            .collect())
    }

    /// Insert or update a profile fact. Existing values are only replaced when
    /// the new confidence is strictly higher, matching the legacy DB semantics.
    ///
    /// Keys prefixed with `correction:` are routed to the immutable rules file.
    pub async fn upsert_profile_fact(&self, key: &str, value: &str, confidence: f64) -> Result<()> {
        self.upsert_profile_fact_with_origin(key, value, confidence, DEFAULT_ORIGIN)
            .await
            .map(|_| ())
    }

    /// Like [`Self::upsert_profile_fact`], recording origin and returning the
    /// inverse operation needed to revert it.
    pub async fn upsert_profile_fact_with_origin(
        &self,
        key: &str,
        value: &str,
        confidence: f64,
        origin: &str,
    ) -> Result<ContextUndo> {
        if is_correction_key(key) {
            return self
                .upsert_immutable_rule_with_origin(&correction_topic(key), value, origin)
                .await;
        }

        let _guard = self.lock.lock().await;
        let path = self.user_profile_path();
        let mut entries = parse_user_profile(&self.read_context_file(USER_PROFILE_FILE).await?)?;
        let key = normalize_key(key);
        let value = flatten(value);
        let previous = entries
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| ProfileRecord {
                key: entry.key.clone(),
                value: entry.value.clone(),
                confidence: entry.confidence,
                origin: entry.origin.clone(),
            });

        if let Some(existing) = entries.iter_mut().find(|entry| entry.key == key) {
            if confidence > existing.confidence {
                existing.value = value;
                existing.confidence = confidence;
                existing.origin = normalize_origin(origin);
            }
        } else if !value.is_empty() {
            entries.push(ProfileEntry {
                key: key.clone(),
                value,
                confidence,
                origin: normalize_origin(origin),
            });
        }

        entries.sort_by(|a, b| a.key.cmp(&b.key));
        self.write_raw(&path, &render_user_profile(&entries))
            .await?;
        Ok(ContextUndo::ProfileSet { key, previous })
    }

    /// Insert or replace an immutable rule. Rules always have implicit
    /// confidence 1.0, so the passed confidence is only kept for API symmetry.
    pub async fn upsert_immutable_rule(
        &self,
        topic: &str,
        text: &str,
        _confidence: f64,
    ) -> Result<()> {
        self.upsert_immutable_rule_with_origin(topic, text, DEFAULT_ORIGIN)
            .await
            .map(|_| ())
    }

    /// Like [`Self::upsert_immutable_rule`], recording origin and returning
    /// the inverse operation.
    pub async fn upsert_immutable_rule_with_origin(
        &self,
        topic: &str,
        text: &str,
        origin: &str,
    ) -> Result<ContextUndo> {
        let _guard = self.lock.lock().await;
        let path = self.immutable_rules_path();
        let mut entries =
            parse_immutable_rules(&self.read_context_file(IMMUTABLE_RULES_FILE).await?)?;
        let topic = normalize_key(topic);
        let text = flatten(text);
        let previous = entries
            .iter()
            .find(|entry| entry.topic == topic)
            .map(|entry| RuleRecord {
                topic: entry.topic.clone(),
                text: entry.text.clone(),
                origin: entry.origin.clone(),
            });

        if let Some(existing) = entries.iter_mut().find(|entry| entry.topic == topic) {
            existing.text = text;
            existing.origin = normalize_origin(origin);
        } else if !topic.is_empty() && !text.is_empty() {
            entries.push(RuleEntry {
                topic: topic.clone(),
                text,
                origin: normalize_origin(origin),
            });
        }

        entries.sort_by(|a, b| a.topic.cmp(&b.topic));
        self.write_raw(&path, &render_immutable_rules(&entries))
            .await?;
        Ok(ContextUndo::RuleSet { topic, previous })
    }

    /// Append new active memories, assigning stable incremental ids.
    pub async fn save_memories_batch(
        &self,
        memories: &[NewMemory],
        session_id: Uuid,
    ) -> Result<()> {
        for memory in memories {
            self.save_memory_with_provenance(
                &memory.content,
                &memory.category,
                DEFAULT_ORIGIN,
                1.0,
                session_id,
            )
            .await?;
        }
        Ok(())
    }

    /// Append one memory with explicit origin/confidence and return its stable
    /// id plus the inverse operation.
    pub async fn save_memory_with_provenance(
        &self,
        content: &str,
        category: &str,
        origin: &str,
        confidence: f64,
        _session_id: Uuid,
    ) -> Result<(i64, ContextUndo)> {
        let content = flatten(content);
        if content.is_empty() {
            anyhow::bail!("Memory content cannot be empty");
        }
        let _guard = self.lock.lock().await;
        let path = self.memories_path();
        let mut entries = parse_memories(&self.read_context_file(MEMORIES_FILE).await?)?;
        let next_id = entries.iter().map(|entry| entry.id).max().unwrap_or(0) + 1;
        entries.push(MemoryEntry {
            id: next_id,
            category: flatten(category),
            content,
            origin: normalize_origin(origin),
            confidence: confidence.clamp(0.0, 1.0),
        });
        entries.sort_by_key(|entry| entry.id);
        self.write_raw(&path, &render_memories(&entries)).await?;
        Ok((next_id, ContextUndo::MemoryAdded { memory_id: next_id }))
    }

    /// Remove a memory from the file. Missing ids are a no-op (logged).
    pub async fn deactivate_memory(&self, memory_id: i64) -> Result<()> {
        self.deactivate_memory_with_undo(memory_id)
            .await
            .map(|_| ())
    }

    /// Remove a memory and return the inverse operation carrying the full
    /// removed entry so it can be restored.
    pub async fn deactivate_memory_with_undo(&self, memory_id: i64) -> Result<Option<ContextUndo>> {
        let _guard = self.lock.lock().await;
        let path = self.memories_path();
        let mut entries = parse_memories(&self.read_context_file(MEMORIES_FILE).await?)?;
        let before = entries.len();
        let removed = entries.iter().find(|entry| entry.id == memory_id).cloned();
        entries.retain(|entry| entry.id != memory_id);

        if entries.len() == before {
            warn!(target: "context", memory_id, "Memory id not found while archiving");
        }

        self.write_raw(&path, &render_memories(&entries)).await?;
        Ok(removed.map(|entry| ContextUndo::MemoryRemoved {
            memory: MemoryRecord {
                id: entry.id,
                category: entry.category,
                content: entry.content,
                origin: entry.origin,
                confidence: entry.confidence,
            },
        }))
    }

    /// Apply an inverse operation produced by one of the mutation methods.
    pub async fn apply_undo(&self, undo: &ContextUndo) -> Result<()> {
        match undo {
            ContextUndo::ProfileSet { key, previous } => {
                let _guard = self.lock.lock().await;
                let path = self.user_profile_path();
                let mut entries =
                    parse_user_profile(&self.read_context_file(USER_PROFILE_FILE).await?)?;
                let key = normalize_key(key);
                entries.retain(|entry| entry.key != key);
                if let Some(previous) = previous {
                    entries.push(ProfileEntry {
                        key: previous.key.clone(),
                        value: previous.value.clone(),
                        confidence: previous.confidence,
                        origin: normalize_origin(&previous.origin),
                    });
                }
                entries.sort_by(|a, b| a.key.cmp(&b.key));
                self.write_raw(&path, &render_user_profile(&entries)).await
            }
            ContextUndo::RuleSet { topic, previous } => {
                let _guard = self.lock.lock().await;
                let path = self.immutable_rules_path();
                let mut entries =
                    parse_immutable_rules(&self.read_context_file(IMMUTABLE_RULES_FILE).await?)?;
                let topic = normalize_key(topic);
                entries.retain(|entry| entry.topic != topic);
                if let Some(previous) = previous {
                    entries.push(RuleEntry {
                        topic: previous.topic.clone(),
                        text: previous.text.clone(),
                        origin: normalize_origin(&previous.origin),
                    });
                }
                entries.sort_by(|a, b| a.topic.cmp(&b.topic));
                self.write_raw(&path, &render_immutable_rules(&entries))
                    .await
            }
            ContextUndo::MemoryAdded { memory_id } => {
                let _guard = self.lock.lock().await;
                let path = self.memories_path();
                let mut entries = parse_memories(&self.read_context_file(MEMORIES_FILE).await?)?;
                entries.retain(|entry| entry.id != *memory_id);
                entries.sort_by_key(|entry| entry.id);
                self.write_raw(&path, &render_memories(&entries)).await
            }
            ContextUndo::MemoryRemoved { memory } => {
                let _guard = self.lock.lock().await;
                let path = self.memories_path();
                let mut entries = parse_memories(&self.read_context_file(MEMORIES_FILE).await?)?;
                entries.retain(|entry| entry.id != memory.id);
                entries.push(MemoryEntry {
                    id: memory.id,
                    category: memory.category.clone(),
                    content: memory.content.clone(),
                    origin: normalize_origin(&memory.origin),
                    confidence: memory.confidence,
                });
                entries.sort_by_key(|entry| entry.id);
                self.write_raw(&path, &render_memories(&entries)).await
            }
        }
    }

    /// Read a context file, preferring the working directory and falling back
    /// to the installation/config directory. Missing in both = empty file.
    async fn read_context_file(&self, name: &str) -> Result<String> {
        Ok(self
            .read_context_file_opt(name)
            .await?
            .map(|(_, contents)| contents)
            .unwrap_or_default())
    }

    /// Like [`Self::read_context_file`], but distinguishes a missing file
    /// (both locations) from an existing empty file.
    async fn read_context_file_opt(&self, name: &str) -> Result<Option<(PathBuf, String)>> {
        let local = self.dir.join(name);
        match tokio::fs::read_to_string(&local).await {
            Ok(contents) => return Ok(Some((local, contents))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("Failed to read context file {}", local.display()));
            }
        }

        let Some(fallback) = self.fallback.as_ref() else {
            return Ok(None);
        };
        let installed = fallback.join(name);
        match tokio::fs::read_to_string(&installed).await {
            Ok(contents) => Ok(Some((installed, contents))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error)
                .with_context(|| format!("Failed to read context file {}", installed.display())),
        }
    }

    /// Atomic write: a unique temp file in the same directory, then rename.
    async fn write_raw(&self, path: &Path, contents: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .with_context(|| format!("Failed to create directory {}", parent.display()))?;
        }

        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("context");
        let tmp = path.with_file_name(format!(".{file_name}.tmp-{}", Uuid::new_v4()));

        tokio::fs::write(&tmp, contents)
            .await
            .with_context(|| format!("Failed to write temporary file {}", tmp.display()))?;
        tokio::fs::rename(&tmp, path)
            .await
            .with_context(|| format!("Failed to replace context file {}", path.display()))?;
        Ok(())
    }
}

const DEFAULT_ORIGIN: &str = "unknown";

/// Profile fact with provenance and confidence, exposed to review surfaces.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileRecord {
    pub key: String,
    pub value: String,
    pub confidence: f64,
    pub origin: String,
}

/// Immutable rule with provenance.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuleRecord {
    pub topic: String,
    pub text: String,
    pub origin: String,
}

/// Memory with provenance and confidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecord {
    pub id: i64,
    pub category: String,
    pub content: String,
    pub origin: String,
    pub confidence: f64,
}

/// Inverse operation for a reversible personal-context mutation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContextUndo {
    ProfileSet {
        key: String,
        previous: Option<ProfileRecord>,
    },
    RuleSet {
        topic: String,
        previous: Option<RuleRecord>,
    },
    MemoryAdded {
        memory_id: i64,
    },
    MemoryRemoved {
        memory: MemoryRecord,
    },
}

#[derive(Debug, Clone)]
struct ProfileEntry {
    key: String,
    value: String,
    confidence: f64,
    origin: String,
}

#[derive(Debug, Clone)]
struct RuleEntry {
    topic: String,
    text: String,
    origin: String,
}

#[derive(Debug, Clone)]
struct MemoryEntry {
    id: i64,
    category: String,
    content: String,
    origin: String,
    confidence: f64,
}

fn normalize_origin(origin: &str) -> String {
    let trimmed = origin.trim().to_lowercase();
    if trimmed.is_empty() {
        DEFAULT_ORIGIN.to_string()
    } else {
        trimmed
    }
}

fn is_correction_key(key: &str) -> bool {
    key.trim_start().starts_with("correction:")
}

fn correction_topic(key: &str) -> String {
    key.trim_start()
        .strip_prefix("correction:")
        .unwrap_or(key)
        .trim()
        .to_string()
}

/// Match the normalization used by the extraction prompts.
fn normalize_key(key: &str) -> String {
    key.trim()
        .to_lowercase()
        .replace(' ', "_")
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == ':' || *c == '-')
        .collect()
}

/// Values live on one line in the file. Flatten embedded newlines so a value
/// can never be mistaken for the next `##` heading.
fn flatten(value: &str) -> String {
    value.trim().replace('\n', " ")
}

fn parse_user_profile(raw: &str) -> Result<Vec<ProfileEntry>> {
    let mut entries = Vec::new();
    let mut current: Option<(String, Vec<String>)> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("## ") {
            if let Some((key, body)) = current.take()
                && let Some(entry) = build_profile_entry(key, &body)?
            {
                entries.push(entry);
            }
            // Header lines outside an entry are ignored by `current = None`.
            let key = rest.trim();
            if key.is_empty() {
                anyhow::bail!("Empty profile key heading in {USER_PROFILE_FILE}");
            }
            current = Some((normalize_key(key), Vec::new()));
        } else if let Some((_, body)) = current.as_mut() {
            body.push(line.to_string());
        }
    }

    if let Some((key, body)) = current
        && let Some(entry) = build_profile_entry(key, &body)?
    {
        entries.push(entry);
    }

    entries.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(entries)
}

fn build_profile_entry(key: String, body: &[String]) -> Result<Option<ProfileEntry>> {
    let (confidence, origin, value_lines) = extract_metadata(body, USER_PROFILE_FILE)?;
    let value = flatten(&value_lines.join("\n"));
    if value.is_empty() {
        return Ok(None);
    }
    Ok(Some(ProfileEntry {
        key,
        value,
        confidence: confidence.unwrap_or(1.0),
        origin: origin.unwrap_or_else(|| DEFAULT_ORIGIN.to_string()),
    }))
}

fn parse_immutable_rules(raw: &str) -> Result<Vec<RuleEntry>> {
    let mut entries = Vec::new();
    let mut current: Option<(String, Vec<String>)> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("## ") {
            if let Some((topic, body)) = current.take()
                && let Some(entry) = build_rule_entry(topic, &body)
            {
                entries.push(entry);
            }
            let topic = rest.trim();
            if topic.is_empty() {
                anyhow::bail!("Empty rule topic heading in {IMMUTABLE_RULES_FILE}");
            }
            current = Some((normalize_key(topic), Vec::new()));
        } else if let Some((_, body)) = current.as_mut() {
            body.push(line.to_string());
        }
    }

    if let Some((topic, body)) = current
        && let Some(entry) = build_rule_entry(topic, &body)
    {
        entries.push(entry);
    }

    entries.sort_by(|a, b| a.topic.cmp(&b.topic));
    Ok(entries)
}

fn build_rule_entry(topic: String, body: &[String]) -> Option<RuleEntry> {
    let (_, origin, text_lines) = extract_metadata(body, IMMUTABLE_RULES_FILE).ok()?;
    let text = flatten(&text_lines.join("\n"));
    if text.is_empty() {
        None
    } else {
        Some(RuleEntry {
            topic,
            text,
            origin: origin.unwrap_or_else(|| DEFAULT_ORIGIN.to_string()),
        })
    }
}

fn parse_memories(raw: &str) -> Result<Vec<MemoryEntry>> {
    let mut entries = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    let mut current: Option<(i64, String, Vec<String>)> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if let Some((id, category)) = parse_memory_heading(trimmed) {
            if let Some((prev_id, prev_category, body)) = current.take()
                && let Some(entry) = build_memory_entry(prev_id, prev_category, &body)?
            {
                entries.push(entry);
            }
            if !seen_ids.insert(id) {
                anyhow::bail!("Duplicate memory id {id} in {MEMORIES_FILE}");
            }
            current = Some((id, category, Vec::new()));
        } else if let Some((_, _, body)) = current.as_mut() {
            body.push(line.to_string());
        }
    }

    if let Some((id, category, body)) = current
        && let Some(entry) = build_memory_entry(id, category, &body)?
    {
        entries.push(entry);
    }

    entries.sort_by_key(|entry| entry.id);
    Ok(entries)
}

fn parse_memory_heading(line: &str) -> Option<(i64, String)> {
    let rest = line.strip_prefix("## Memory ")?;
    let (id_text, tail) = rest.split_once(' ').unwrap_or((rest, ""));
    let id: i64 = id_text.trim().parse().ok()?;
    if id <= 0 {
        return None;
    }

    let tail = tail.trim();
    let category = tail
        .strip_prefix('—')
        .or_else(|| tail.strip_prefix('-'))
        .or_else(|| tail.strip_prefix('|'))
        .unwrap_or(tail)
        .trim()
        .to_string();

    Some((
        id,
        if category.is_empty() {
            "general".into()
        } else {
            category
        },
    ))
}

fn build_memory_entry(id: i64, category: String, body: &[String]) -> Result<Option<MemoryEntry>> {
    let (confidence, origin, content_lines) = extract_metadata(body, MEMORIES_FILE)?;
    let content = flatten(&content_lines.join("\n"));
    if content.is_empty() {
        return Ok(None);
    }
    Ok(Some(MemoryEntry {
        id,
        category,
        content,
        origin: origin.unwrap_or_else(|| DEFAULT_ORIGIN.to_string()),
        confidence: confidence.unwrap_or(1.0),
    }))
}

/// Parse optional `<!-- origin: ... -->` / `<!-- confidence: ... -->`
/// metadata lines inside an entry body. Lines without metadata are content.
fn extract_metadata(
    body: &[String],
    file: &str,
) -> Result<(Option<f64>, Option<String>, Vec<String>)> {
    let mut confidence = None;
    let mut origin = None;
    let mut remaining = Vec::new();

    for line in body {
        let trimmed = line.trim();
        if trimmed.starts_with("<!--") && trimmed.ends_with("-->") {
            let inner = trimmed
                .trim_start_matches("<!--")
                .trim_end_matches("-->")
                .trim();
            let has_meta = inner.contains("confidence:") || inner.contains("origin:");
            if has_meta {
                if let Some(position) = inner.find("confidence:") {
                    let rest = inner[position + "confidence:".len()..].trim();
                    let value = rest.split_whitespace().next().unwrap_or("");
                    let parsed: f64 = value
                        .parse()
                        .with_context(|| format!("Invalid confidence value '{value}' in {file}"))?;
                    confidence = Some(parsed);
                }
                if let Some(position) = inner.find("origin:") {
                    let rest = inner[position + "origin:".len()..].trim();
                    let value = rest.split_whitespace().next().unwrap_or("");
                    if !value.is_empty() {
                        origin = Some(normalize_origin(value));
                    }
                }
                continue;
            }
        }
        remaining.push(line.clone());
    }

    Ok((confidence, origin, remaining))
}

fn render_user_profile(entries: &[ProfileEntry]) -> String {
    let mut output = String::from(USER_PROFILE_HEADER);
    for entry in entries {
        output.push_str(&format!(
            "\n## {}\n<!-- origin: {} -->\n<!-- confidence: {:.2} -->\n{}\n",
            entry.key, entry.origin, entry.confidence, entry.value
        ));
    }
    output
}

fn render_immutable_rules(entries: &[RuleEntry]) -> String {
    let mut output = String::from(IMMUTABLE_RULES_HEADER);
    for entry in entries {
        output.push_str(&format!(
            "\n## {}\n<!-- origin: {} -->\n{}\n",
            entry.topic, entry.origin, entry.text
        ));
    }
    output
}

fn render_memories(entries: &[MemoryEntry]) -> String {
    let mut output = String::from(MEMORIES_HEADER);
    for entry in entries {
        output.push_str(&format!(
            "\n## Memory {} — {}\n<!-- origin: {} -->\n<!-- confidence: {:.2} -->\n{}\n",
            entry.id, entry.category, entry.origin, entry.confidence, entry.content
        ));
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewMemory;

    fn temp_context() -> (ContextFiles, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let context = ContextFiles::new(dir.path());
        (context, dir)
    }

    fn temp_context_with_fallback() -> (ContextFiles, tempfile::TempDir, tempfile::TempDir) {
        let local = tempfile::tempdir().unwrap();
        let installed = tempfile::tempdir().unwrap();
        let context =
            ContextFiles::with_fallback(local.path(), Some(installed.path().to_path_buf()));
        (context, local, installed)
    }

    #[test]
    fn profile_round_trip_preserves_confidence_and_multiline_values() {
        let entries = vec![
            ProfileEntry {
                key: "name".into(),
                value: "Daniel".into(),
                confidence: 0.95,
                origin: "user".into(),
            },
            ProfileEntry {
                key: "city".into(),
                value: "Madrid".into(),
                confidence: 0.8,
                origin: "user".into(),
            },
        ];
        let raw = render_user_profile(&entries);
        let parsed = parse_user_profile(&raw).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].key, "city");
        assert_eq!(parsed[0].confidence, 0.8);
        assert_eq!(parsed[1].key, "name");
        assert_eq!(parsed[1].value, "Daniel");
    }

    #[test]
    fn profile_without_confidence_defaults_to_one() {
        let raw = "# User Profile\n\n## name\nDaniel\n";
        let parsed = parse_user_profile(raw).unwrap();
        assert_eq!(parsed[0].confidence, 1.0);
    }

    #[test]
    fn duplicate_memory_ids_are_rejected() {
        let raw = "# Memories\n\n## Memory 1 — project\nA\n\n## Memory 1 — project\nB\n";
        let error = parse_memories(raw).unwrap_err();
        assert!(error.to_string().contains("Duplicate memory id"));
    }

    #[test]
    fn memory_round_trip() {
        let entries = vec![
            MemoryEntry {
                id: 1,
                category: "project".into(),
                content: "Trabajando en Seneschal".into(),
                origin: "user".into(),
                confidence: 1.0,
            },
            MemoryEntry {
                id: 3,
                category: "preference".into(),
                content: "Prefiere respuestas concisas".into(),
                origin: "conversation".into(),
                confidence: 0.9,
            },
        ];
        let raw = render_memories(&entries);
        let parsed = parse_memories(&raw).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].id, 1);
        assert_eq!(parsed[1].id, 3);
        assert_eq!(parsed[1].category, "preference");
    }

    #[tokio::test]
    async fn upsert_profile_fact_only_replaces_with_higher_confidence() {
        let (context, _dir) = temp_context();
        context
            .upsert_profile_fact("name", "Daniel", 0.9)
            .await
            .unwrap();
        context
            .upsert_profile_fact("name", "David", 0.2)
            .await
            .unwrap();
        let profile = context.load_user_profile().await.unwrap();
        assert_eq!(profile, vec![("name".into(), "Daniel".into(), 0.9)]);

        context
            .upsert_profile_fact("name", "Daniel V.", 1.0)
            .await
            .unwrap();
        let profile = context.load_user_profile().await.unwrap();
        assert_eq!(profile, vec![("name".into(), "Daniel V.".into(), 1.0)]);
    }

    #[tokio::test]
    async fn correction_keys_are_routed_to_immutable_rules() {
        let (context, _dir) = temp_context();
        context
            .upsert_profile_fact("correction:name", "Llámame Daniel", 1.0)
            .await
            .unwrap();

        assert!(context.load_user_profile().await.unwrap().is_empty());
        assert_eq!(
            context.load_immutable_rules().await.unwrap(),
            vec![("name".into(), "Llámame Daniel".into(), 1.0)]
        );
    }

    #[tokio::test]
    async fn saving_and_archiving_memories_keeps_stable_ids() {
        let (context, _dir) = temp_context();
        let sid = Uuid::new_v4();
        context
            .save_memories_batch(
                &[
                    NewMemory {
                        content: "Primera".into(),
                        category: "project".into(),
                    },
                    NewMemory {
                        content: "Segunda".into(),
                        category: "general".into(),
                    },
                ],
                sid,
            )
            .await
            .unwrap();

        let memories = context.load_active_memories().await.unwrap();
        assert_eq!(memories[0].id, 1);
        assert_eq!(memories[1].id, 2);

        context.deactivate_memory(1).await.unwrap();
        let memories = context.load_active_memories().await.unwrap();
        assert_eq!(memories.len(), 1);
        assert_eq!(memories[0].id, 2);
    }

    #[tokio::test]
    async fn initialize_migrates_and_separates_corrections() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::db::Database::new(dir.path().join("test.db").to_str().unwrap())
            .await
            .unwrap();
        let sid = db.get_or_create_session().await.unwrap();
        db.upsert_profile_fact("name", "Daniel", 0.9).await.unwrap();
        db.upsert_profile_fact("correction:name", "Llámame Daniel", 1.0)
            .await
            .unwrap();
        db.save_memories_batch(
            &[NewMemory {
                content: "Trabajando en Seneschal".into(),
                category: "project".into(),
            }],
            sid,
        )
        .await
        .unwrap();

        let context = ContextFiles::new(dir.path());
        let report = context.initialize(&db).await.unwrap();

        assert_eq!(report.migrated_profile_facts, 1);
        assert_eq!(report.migrated_immutable_rules, 1);
        assert_eq!(report.migrated_memories, 1);

        let profile = context.load_user_profile().await.unwrap();
        assert_eq!(profile, vec![("name".into(), "Daniel".into(), 0.9)]);
        let rules = context.load_immutable_rules().await.unwrap();
        assert_eq!(rules, vec![("name".into(), "Llámame Daniel".into(), 1.0)]);
        let memories = context.load_active_memories().await.unwrap();
        assert_eq!(memories[0].content, "Trabajando en Seneschal");
    }

    #[tokio::test]
    async fn loads_fallback_file_when_local_is_missing() {
        let (context, local_dir, installed_dir) = temp_context_with_fallback();
        std::fs::write(
            installed_dir.path().join(USER_PROFILE_FILE),
            "# User Profile\n\n## name\nInstalled\n",
        )
        .unwrap();

        let profile = context.load_user_profile().await.unwrap();
        assert_eq!(profile, vec![("name".into(), "Installed".into(), 1.0)]);
        assert!(!local_dir.path().join(USER_PROFILE_FILE).exists());
    }

    #[tokio::test]
    async fn local_file_shadows_fallback_file() {
        let (context, local_dir, installed_dir) = temp_context_with_fallback();
        std::fs::write(
            local_dir.path().join(USER_PROFILE_FILE),
            "# User Profile\n\n## name\nLocal\n",
        )
        .unwrap();
        std::fs::write(
            installed_dir.path().join(USER_PROFILE_FILE),
            "# User Profile\n\n## name\nInstalled\n",
        )
        .unwrap();

        let profile = context.load_user_profile().await.unwrap();
        assert_eq!(profile, vec![("name".into(), "Local".into(), 1.0)]);
    }

    #[tokio::test]
    async fn writes_go_to_local_directory_when_fallback_exists() {
        let (context, local_dir, installed_dir) = temp_context_with_fallback();
        let installed_path = installed_dir.path().join(USER_PROFILE_FILE);
        std::fs::write(&installed_path, "# User Profile\n\n## name\nInstalled\n").unwrap();

        context
            .upsert_profile_fact("city", "Madrid", 0.8)
            .await
            .unwrap();

        assert!(local_dir.path().join(USER_PROFILE_FILE).exists());
        let profile = context.load_user_profile().await.unwrap();
        assert_eq!(
            profile,
            vec![
                ("city".into(), "Madrid".into(), 0.8),
                ("name".into(), "Installed".into(), 1.0),
            ]
        );
        assert_eq!(
            std::fs::read_to_string(&installed_path).unwrap(),
            "# User Profile\n\n## name\nInstalled\n"
        );
    }

    #[tokio::test]
    async fn initialize_does_not_create_local_files_when_bundled_defaults_exist() {
        let (context, local_dir, installed_dir) = temp_context_with_fallback();
        for (name, content) in [
            (USER_PROFILE_FILE, "# User Profile\n"),
            (IMMUTABLE_RULES_FILE, "# Immutable Rules\n"),
            (MEMORIES_FILE, "# Memories\n"),
        ] {
            std::fs::write(installed_dir.path().join(name), content).unwrap();
        }

        let db = Database::new(local_dir.path().join("test.db").to_str().unwrap())
            .await
            .unwrap();
        let report = context.initialize(&db).await.unwrap();

        assert!(report.created_files.is_empty());
        for name in [USER_PROFILE_FILE, IMMUTABLE_RULES_FILE, MEMORIES_FILE] {
            assert!(!local_dir.path().join(name).exists());
        }
    }

    #[tokio::test]
    async fn initialize_does_not_overwrite_existing_files() {
        let (context, dir) = temp_context();
        tokio::fs::write(
            dir.path().join(USER_PROFILE_FILE),
            "# My profile\n\n## name\nManual\n",
        )
        .await
        .unwrap();

        let db = crate::db::Database::new(dir.path().join("test.db").to_str().unwrap())
            .await
            .unwrap();
        db.upsert_profile_fact("name", "Daniel", 1.0).await.unwrap();

        let report = context.initialize(&db).await.unwrap();
        assert_eq!(report.migrated_profile_facts, 0);

        let profile = context.load_user_profile().await.unwrap();
        assert_eq!(profile, vec![("name".into(), "Manual".into(), 1.0)]);
    }

    #[tokio::test]
    async fn system_prompt_is_read_fresh_from_local_or_fallback() {
        let (context, local_dir, installed_dir) = temp_context_with_fallback();
        std::fs::write(
            installed_dir.path().join(SYSTEM_PROMPT_FILE),
            "installed prompt\r\nline 2",
        )
        .unwrap();

        assert_eq!(
            context.load_system_prompt().await.unwrap().as_deref(),
            Some("installed prompt\nline 2")
        );

        std::fs::write(local_dir.path().join(SYSTEM_PROMPT_FILE), "local prompt\n").unwrap();
        assert_eq!(
            context.load_system_prompt().await.unwrap().as_deref(),
            Some("local prompt\n")
        );

        // A later edit must be visible on the next load (no cached copy).
        std::fs::write(
            local_dir.path().join(SYSTEM_PROMPT_FILE),
            "local prompt v2\n",
        )
        .unwrap();
        assert_eq!(
            context.load_system_prompt().await.unwrap().as_deref(),
            Some("local prompt v2\n")
        );
    }

    #[tokio::test]
    async fn missing_system_prompt_is_none_and_empty_file_is_rejected() {
        let (context, dir) = temp_context();
        assert!(context.load_system_prompt().await.unwrap().is_none());

        std::fs::write(dir.path().join(SYSTEM_PROMPT_FILE), "   \n").unwrap();
        let error = context.load_system_prompt().await.unwrap_err();
        assert!(error.to_string().contains("empty"), "{error}");
    }
}
