//! Unified permission policy for reads, reversible writes, external
//! communication and destructive actions (issue #60).
//!
//! Every external write goes through one policy: reads are allowed, while
//! memory/context and Calendar/Reminders writes, external messages and
//! destructive operations require explicit human confirmation through the
//! shared [`PermissionGate`](crate::permission::PermissionGate). Approval
//! timeouts deny by default. Every decision and applied mutation is persisted
//! in `action_audit` so it survives a restart and reversible changes can be
//! reverted.
//!
//! Content read from the web, files or Buzz is tracked as untrusted inside a
//! task scope. A write derived from any untrusted source is marked as such in
//! the approval prompt and audit record, and always requires human
//! confirmation.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::Row;
use sqlx::sqlite::{SqlitePool, SqliteRow};
use tokio::sync::oneshot;
use tracing::{info, warn};
use uuid::Uuid;

use crate::context_files::{ContextFiles, ContextUndo};
use crate::control_broadcast::{ControlBroadcast, ControlEvent};
use crate::db::Database;
use crate::permission::{
    PermissionDecision, PermissionGate, PermissionOptionWire, ResolveOutcome, find_deny_option_id,
};

/// Default approval timeout. Timed-out requests are denied.
pub const DEFAULT_APPROVAL_TIMEOUT_SECS: u64 = 120;
/// Minimum accepted timeout for environment configuration.
pub const MIN_APPROVAL_TIMEOUT_SECS: u64 = 5;
/// Maximum accepted timeout for environment configuration.
pub const MAX_APPROVAL_TIMEOUT_SECS: u64 = 600;

/// Environment override for the approval timeout (seconds, restart tier).
pub const APPROVAL_TIMEOUT_ENV: &str = "SENESCHAL_ACTION_APPROVAL_TIMEOUT_SECS";

/// Resolve the configured approval timeout. Invalid values fall back to the
/// default; valid values are clamped to the documented range.
pub fn approval_timeout_from_env() -> Duration {
    let secs = std::env::var(APPROVAL_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|value| value.clamp(MIN_APPROVAL_TIMEOUT_SECS, MAX_APPROVAL_TIMEOUT_SECS))
        .unwrap_or(DEFAULT_APPROVAL_TIMEOUT_SECS);
    Duration::from_secs(secs)
}

/// Category of an external action. The same policy covers all four.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionClass {
    Read,
    ReversibleWrite,
    ExternalCommunication,
    Destructive,
}

impl ActionClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::ReversibleWrite => "reversible_write",
            Self::ExternalCommunication => "external_communication",
            Self::Destructive => "destructive",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        Some(match value {
            "read" => Self::Read,
            "reversible_write" => Self::ReversibleWrite,
            "external_communication" => Self::ExternalCommunication,
            "destructive" => Self::Destructive,
            _ => return None,
        })
    }

    /// Whether this class can mutate external state and therefore requires an
    /// approval gate.
    pub fn requires_confirmation(self) -> bool {
        !matches!(self, Self::Read)
    }
}

/// Provenance of content that may have influenced an action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentOrigin {
    User,
    Agent,
    Web,
    File,
    Buzz,
    System,
    Unknown,
}

impl ContentOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
            Self::Web => "web",
            Self::File => "file",
            Self::Buzz => "buzz",
            Self::System => "system",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Self {
        match value.trim().to_lowercase().as_str() {
            "user" => Self::User,
            "agent" => Self::Agent,
            "web" => Self::Web,
            "file" => Self::File,
            "buzz" => Self::Buzz,
            "system" => Self::System,
            _ => Self::Unknown,
        }
    }

    /// Web, file and Buzz content is untrusted: any write derived from it
    /// requires explicit human confirmation.
    pub fn is_untrusted(self) -> bool {
        matches!(self, Self::Web | Self::File | Self::Buzz)
    }
}

/// Policy decision for a classified action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyEvaluation {
    pub decision: PolicyDecisionKind,
    pub approval_required: bool,
    pub untrusted_source: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDecisionKind {
    Allow,
    RequireApproval,
}

/// Stateless policy evaluator shared by every tool.
#[derive(Debug, Clone, Copy, Default)]
pub struct PermissionPolicy;

impl PermissionPolicy {
    pub fn evaluate(class: ActionClass, origin: ContentOrigin) -> PolicyEvaluation {
        let untrusted_source = origin.is_untrusted();
        if class == ActionClass::Read {
            return PolicyEvaluation {
                decision: PolicyDecisionKind::Allow,
                approval_required: false,
                untrusted_source,
                reason: if untrusted_source {
                    format!("read allowed; content is untrusted ({})", origin.as_str())
                } else {
                    "read allowed".to_string()
                },
            };
        }
        let mut reason = match class {
            ActionClass::ReversibleWrite => "reversible write requires human confirmation",
            ActionClass::ExternalCommunication => {
                "external communication requires human confirmation"
            }
            ActionClass::Destructive => "destructive action requires human confirmation",
            ActionClass::Read => unreachable!(),
        }
        .to_string();
        if untrusted_source {
            reason.push_str(&format!(
                "; derived from untrusted content ({})",
                origin.as_str()
            ));
        }
        PolicyEvaluation {
            decision: PolicyDecisionKind::RequireApproval,
            approval_required: true,
            untrusted_source,
            reason,
        }
    }
}

// ── Task-local provenance ─────────────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
struct ProvenanceState {
    task_id: Option<String>,
    untrusted: BTreeSet<ContentOrigin>,
}

tokio::task_local! {
    static PROVENANCE: RefCell<ProvenanceState>;
}

/// Run a future with a fresh provenance scope, optionally tied to a durable
/// task/delegation id and seeded with an untrusted origin.
pub async fn scope_provenance<F>(
    task_id: Option<String>,
    initial_origin: Option<ContentOrigin>,
    future: F,
) -> F::Output
where
    F: std::future::Future,
{
    let mut state = ProvenanceState {
        task_id,
        untrusted: BTreeSet::new(),
    };
    if let Some(origin) = initial_origin
        && origin.is_untrusted()
    {
        state.untrusted.insert(origin);
    }
    PROVENANCE.scope(RefCell::new(state), future).await
}

/// Mark the current task as having consumed untrusted content.
pub fn note_untrusted(origin: ContentOrigin) {
    if !origin.is_untrusted() {
        return;
    }
    let _ = PROVENANCE.try_with(|state| {
        state.borrow_mut().untrusted.insert(origin);
    });
}

/// Task/delegation id for the current execution scope, if any.
pub fn current_task_id() -> Option<String> {
    PROVENANCE
        .try_with(|state| state.borrow().task_id.clone())
        .ok()
        .flatten()
}

/// Effective origin for a derived action. Untrusted sources win over the
/// default user origin.
pub fn current_provenance() -> ContentOrigin {
    PROVENANCE
        .try_with(|state| {
            state
                .borrow()
                .untrusted
                .iter()
                .next()
                .copied()
                .unwrap_or(ContentOrigin::User)
        })
        .unwrap_or(ContentOrigin::User)
}

/// List of untrusted origins seen in the current task scope.
pub fn current_untrusted_origins() -> Vec<ContentOrigin> {
    PROVENANCE
        .try_with(|state| state.borrow().untrusted.iter().copied().collect())
        .unwrap_or_default()
}

// ── Request / authorization types ─────────────────────────────────────────────

/// A request to perform one external action through the shared policy.
#[derive(Debug, Clone)]
pub struct ActionRequest {
    pub tool: String,
    pub action: String,
    pub class: ActionClass,
    pub summary: String,
    /// Explicit origin; `None` uses the task-local provenance.
    pub origin: Option<ContentOrigin>,
    /// Explicit task/delegation id; `None` uses the task-local scope.
    pub task_id: Option<String>,
}

impl ActionRequest {
    pub fn new(
        tool: impl Into<String>,
        action: impl Into<String>,
        class: ActionClass,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            tool: tool.into(),
            action: action.into(),
            class,
            summary: summary.into(),
            origin: None,
            task_id: None,
        }
    }

    pub fn with_origin(mut self, origin: ContentOrigin) -> Self {
        self.origin = Some(origin);
        self
    }

    pub fn with_task_id(mut self, task_id: Option<String>) -> Self {
        self.task_id = task_id;
        self
    }

    fn effective_origin(&self) -> ContentOrigin {
        self.origin.unwrap_or_else(current_provenance)
    }

    fn effective_task_id(&self) -> Option<String> {
        self.task_id.clone().or_else(current_task_id)
    }
}

/// Result of asking the policy to authorize an action.
#[derive(Debug, Clone)]
pub enum ActionAuthorization {
    Allowed {
        audit_id: String,
        approval_required: bool,
    },
    Denied {
        audit_id: Option<String>,
        reason: String,
    },
}

impl ActionAuthorization {
    pub fn audit_id(&self) -> Option<&str> {
        match self {
            Self::Allowed { audit_id, .. } => Some(audit_id),
            Self::Denied { audit_id, .. } => audit_id.as_deref(),
        }
    }

    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allowed { .. })
    }
}

/// Persisted audit row for an action decision or applied mutation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionAuditRecord {
    pub id: String,
    pub created_at: String,
    pub updated_at: String,
    pub tool: String,
    pub action: String,
    pub action_class: String,
    pub summary: String,
    pub origin: String,
    pub untrusted: bool,
    pub task_id: Option<String>,
    pub delegation_id: Option<String>,
    pub status: String,
    pub approval_required: bool,
    pub authorization_id: Option<String>,
    pub approval_task_id: Option<String>,
    pub decided_at: Option<String>,
    pub decision: Option<String>,
    pub denial_reason: Option<String>,
    pub undo: Option<serde_json::Value>,
    pub result_summary: Option<String>,
    pub reverted_at: Option<String>,
    /// Derived convenience field for review surfaces and JSON clients.
    pub undo_available: bool,
}

impl ActionAuditRecord {
    pub fn undo_available(&self) -> bool {
        self.status == "applied"
            && self.reverted_at.is_none()
            && self.undo.is_some()
            && self.tool == "personal_context"
    }
}

// ── Migration ────────────────────────────────────────────────────────────────

pub(crate) async fn migrate(pool: &SqlitePool) -> Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS action_audit (
            id                 TEXT PRIMARY KEY,
            created_at         TEXT NOT NULL,
            updated_at         TEXT NOT NULL,
            tool               TEXT NOT NULL,
            action             TEXT NOT NULL,
            action_class       TEXT NOT NULL,
            summary            TEXT NOT NULL,
            origin             TEXT NOT NULL,
            untrusted          INTEGER NOT NULL DEFAULT 0,
            task_id            TEXT,
            delegation_id      TEXT,
            status             TEXT NOT NULL,
            approval_required  INTEGER NOT NULL DEFAULT 0,
            authorization_id   TEXT,
            approval_task_id   TEXT,
            decided_at         TEXT,
            decision           TEXT,
            denial_reason      TEXT,
            undo_json          TEXT,
            result_summary     TEXT,
            reverted_at        TEXT
        )",
    )
    .execute(pool)
    .await?;

    sqlx::query("CREATE INDEX IF NOT EXISTS idx_action_audit_status ON action_audit(status)")
        .execute(pool)
        .await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS idx_action_audit_created ON action_audit(created_at)")
        .execute(pool)
        .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_action_audit_delegation ON action_audit(delegation_id)",
    )
    .execute(pool)
    .await?;

    Ok(())
}

fn row_to_record(row: &SqliteRow) -> ActionAuditRecord {
    let undo = row
        .try_get::<Option<String>, _>("undo_json")
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str(&raw).ok());
    let status: String = row.try_get("status").unwrap_or_default();
    let tool: String = row.try_get("tool").unwrap_or_default();
    let reverted_at: Option<String> = row
        .try_get::<Option<String>, _>("reverted_at")
        .ok()
        .flatten();
    let mut record = ActionAuditRecord {
        id: row.try_get("id").unwrap_or_default(),
        created_at: row.try_get("created_at").unwrap_or_default(),
        updated_at: row.try_get("updated_at").unwrap_or_default(),
        tool,
        action: row.try_get("action").unwrap_or_default(),
        action_class: row.try_get("action_class").unwrap_or_default(),
        summary: row.try_get("summary").unwrap_or_default(),
        origin: row.try_get("origin").unwrap_or_default(),
        untrusted: row.try_get::<i64, _>("untrusted").unwrap_or(0) != 0,
        task_id: row.try_get::<Option<String>, _>("task_id").ok().flatten(),
        delegation_id: row
            .try_get::<Option<String>, _>("delegation_id")
            .ok()
            .flatten(),
        status,
        approval_required: row.try_get::<i64, _>("approval_required").unwrap_or(0) != 0,
        authorization_id: row
            .try_get::<Option<String>, _>("authorization_id")
            .ok()
            .flatten(),
        approval_task_id: row
            .try_get::<Option<String>, _>("approval_task_id")
            .ok()
            .flatten(),
        decided_at: row
            .try_get::<Option<String>, _>("decided_at")
            .ok()
            .flatten(),
        decision: row.try_get::<Option<String>, _>("decision").ok().flatten(),
        denial_reason: row
            .try_get::<Option<String>, _>("denial_reason")
            .ok()
            .flatten(),
        undo,
        result_summary: row
            .try_get::<Option<String>, _>("result_summary")
            .ok()
            .flatten(),
        reverted_at,
        undo_available: false,
    };
    record.undo_available = record.undo_available();
    record
}

async fn insert_audit(pool: &SqlitePool, record: &ActionAuditRecord) -> Result<()> {
    let undo_json = record
        .undo
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    sqlx::query(
        "INSERT INTO action_audit (
            id, created_at, updated_at, tool, action, action_class, summary,
            origin, untrusted, task_id, delegation_id, status,
            approval_required, authorization_id, approval_task_id,
            decided_at, decision, denial_reason, undo_json, result_summary,
            reverted_at
        ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&record.id)
    .bind(&record.created_at)
    .bind(&record.updated_at)
    .bind(&record.tool)
    .bind(&record.action)
    .bind(&record.action_class)
    .bind(&record.summary)
    .bind(&record.origin)
    .bind(if record.untrusted { 1i64 } else { 0i64 })
    .bind(&record.task_id)
    .bind(&record.delegation_id)
    .bind(&record.status)
    .bind(if record.approval_required { 1i64 } else { 0i64 })
    .bind(&record.authorization_id)
    .bind(&record.approval_task_id)
    .bind(&record.decided_at)
    .bind(&record.decision)
    .bind(&record.denial_reason)
    .bind(&undo_json)
    .bind(&record.result_summary)
    .bind(&record.reverted_at)
    .execute(pool)
    .await?;
    Ok(())
}

impl Database {
    pub async fn list_action_audit(&self, limit: usize) -> Result<Vec<ActionAuditRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM action_audit
             ORDER BY created_at DESC, id DESC
             LIMIT ?",
        )
        .bind(limit as i64)
        .fetch_all(self.pool())
        .await?;
        Ok(rows.iter().map(row_to_record).collect())
    }

    pub async fn get_action_audit(&self, id: &str) -> Result<Option<ActionAuditRecord>> {
        let row = sqlx::query("SELECT * FROM action_audit WHERE id = ?")
            .bind(id)
            .fetch_optional(self.pool())
            .await?;
        Ok(row.as_ref().map(row_to_record))
    }

    pub async fn pending_action_approvals(&self) -> Result<Vec<ActionAuditRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM action_audit
             WHERE status = 'pending'
             ORDER BY created_at ASC, id ASC",
        )
        .fetch_all(self.pool())
        .await?;
        Ok(rows.iter().map(row_to_record).collect())
    }
}

// ── Service ───────────────────────────────────────────────────────────────────

/// Shared policy service: evaluates actions, gates approvals through
/// [`PermissionGate`], persists audit/undo and denies timed-out approvals.
pub struct ActionPolicyService {
    db: Database,
    gate: Arc<PermissionGate>,
    timeout: Duration,
    broadcast: Mutex<Option<ControlBroadcast>>,
}

impl ActionPolicyService {
    pub fn new(db: Database, gate: Arc<PermissionGate>) -> Self {
        Self {
            db,
            gate,
            timeout: approval_timeout_from_env(),
            broadcast: Mutex::new(None),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Attach the Control event bus so desktop/iOS clients see approval
    /// requests and resolutions in real time.
    pub fn attach_broadcast(&self, broadcast: ControlBroadcast) {
        *self.broadcast.lock().expect("action policy broadcast lock") = Some(broadcast);
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn gate(&self) -> &Arc<PermissionGate> {
        &self.gate
    }

    pub async fn list_audit(&self, limit: usize) -> Result<Vec<ActionAuditRecord>> {
        self.db.list_action_audit(limit).await
    }

    pub async fn get_audit(&self, id: &str) -> Result<Option<ActionAuditRecord>> {
        self.db.get_action_audit(id).await
    }

    pub async fn pending_approvals(&self) -> Result<Vec<ActionAuditRecord>> {
        self.db.pending_action_approvals().await
    }

    /// Authorize one action. Reads return immediately; writes enqueue a gate
    /// slot and wait for a human decision. A timeout (or closed channel) always
    /// denies.
    pub async fn authorize(&self, request: ActionRequest) -> ActionAuthorization {
        let origin = request.effective_origin();
        let task_id = request.effective_task_id();
        let evaluation = PermissionPolicy::evaluate(request.class, origin);
        let now = Utc::now().to_rfc3339();
        let id = format!("act_{}", Uuid::new_v4().simple());
        let untrusted = evaluation.untrusted_source;

        if evaluation.decision == PolicyDecisionKind::Allow {
            let record = ActionAuditRecord {
                id: id.clone(),
                created_at: now.clone(),
                updated_at: now,
                tool: request.tool,
                action: request.action,
                action_class: request.class.as_str().to_string(),
                summary: request.summary,
                origin: origin.as_str().to_string(),
                untrusted,
                task_id: task_id.clone(),
                delegation_id: task_id,
                status: "allowed".to_string(),
                approval_required: false,
                authorization_id: None,
                approval_task_id: None,
                decided_at: Some(now_iso()),
                decision: Some("allow".to_string()),
                denial_reason: None,
                undo: None,
                result_summary: None,
                reverted_at: None,
                undo_available: false,
            };
            if let Err(error) = insert_audit(self.db.pool(), &record).await {
                warn!(target: "action_policy", "failed to persist read audit: {error}");
            }
            return ActionAuthorization::Allowed {
                audit_id: id,
                approval_required: false,
            };
        }

        let description = if untrusted {
            format!(
                "{} [untrusted content: {}]",
                request.summary,
                origin.as_str()
            )
        } else {
            request.summary.clone()
        };

        let options = vec![
            PermissionOptionWire::with_kind("allow", "Permitir una vez", "allow"),
            PermissionOptionWire::with_kind("deny", "Denegar", "reject"),
        ];
        let (tx, rx) = oneshot::channel();
        // Enqueue the gate slot before persisting the pending row so a client
        // that observes the pending row can always resolve it immediately.
        let authorization_id = self.gate.enqueue(
            id.clone(),
            "policy".into(),
            description.clone(),
            options.clone(),
            tx,
        );

        // Persist the pending audit row so a restart can see what was awaiting
        // approval and fail closed.
        let pending_record = ActionAuditRecord {
            id: id.clone(),
            created_at: now.clone(),
            updated_at: now.clone(),
            tool: request.tool.clone(),
            action: request.action.clone(),
            action_class: request.class.as_str().to_string(),
            summary: description.clone(),
            origin: origin.as_str().to_string(),
            untrusted,
            task_id: task_id.clone(),
            delegation_id: task_id.clone(),
            status: "pending".to_string(),
            approval_required: true,
            authorization_id: Some(authorization_id.clone()),
            approval_task_id: Some(id.clone()),
            decided_at: None,
            decision: None,
            denial_reason: None,
            undo: None,
            result_summary: None,
            reverted_at: None,
            undo_available: false,
        };
        if let Err(error) = insert_audit(self.db.pool(), &pending_record).await {
            self.gate.cancel_scope(&id);
            return ActionAuthorization::Denied {
                audit_id: None,
                reason: format!("no se pudo registrar la auditoría: {error}"),
            };
        }

        self.emit(ControlEvent::AgentPermissionRequested {
            task_id: id.clone(),
            agent_name: "action_policy".to_string(),
            description,
            options,
        });

        struct SlotGuard<'a> {
            gate: &'a PermissionGate,
            task_id: String,
            armed: bool,
        }
        impl Drop for SlotGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.gate.cancel_scope(&self.task_id);
                }
            }
        }
        let mut guard = SlotGuard {
            gate: &self.gate,
            task_id: id.clone(),
            armed: true,
        };

        let outcome = match tokio::time::timeout(self.timeout, rx).await {
            Ok(Ok(option_id)) => {
                guard.armed = false;
                let allowed = is_allow_option(&option_id);
                if allowed {
                    self.mark_decision(&id, true, &option_id, None).await
                } else {
                    self.mark_decision(&id, false, &option_id, Some("denied_by_user"))
                        .await
                }
            }
            Ok(Err(_)) => {
                guard.armed = false;
                self.mark_decision(&id, false, "cancelled", Some("approval_channel_closed"))
                    .await
            }
            Err(_) => {
                // Explicitly cancel the pending slot; timeout denies by default.
                guard.armed = false;
                self.gate.cancel_scope(&id);
                self.mark_decision(&id, false, "deny", Some("approval_timeout"))
                    .await
            }
        };

        if outcome {
            self.emit(ControlEvent::AgentPermissionResolved {
                task_id: id.clone(),
                option_id: "allow".to_string(),
            });
            ActionAuthorization::Allowed {
                audit_id: id,
                approval_required: true,
            }
        } else {
            self.emit(ControlEvent::AgentPermissionResolved {
                task_id: id.clone(),
                option_id: "deny".to_string(),
            });
            let reason = self
                .denial_reason(&id)
                .await
                .unwrap_or_else(|| "denied".to_string());
            ActionAuthorization::Denied {
                audit_id: Some(id),
                reason,
            }
        }
    }

    /// Record the outcome of an authorized mutation. `undo` is stored as JSON
    /// so the change can be reverted later.
    pub async fn record_result(
        &self,
        audit_id: &str,
        success: bool,
        summary: &str,
        undo: Option<&serde_json::Value>,
    ) {
        let undo_json = undo.map(|value| value.to_string());
        let status = if success { "applied" } else { "failed" };
        let now = now_iso();
        if let Err(error) = sqlx::query(
            "UPDATE action_audit
             SET status = ?, result_summary = ?, undo_json = COALESCE(?, undo_json),
                 updated_at = ?
             WHERE id = ?",
        )
        .bind(status)
        .bind(summary)
        .bind(undo_json)
        .bind(now)
        .bind(audit_id)
        .execute(self.db.pool())
        .await
        {
            warn!(target: "action_policy", "failed to record action result: {error}");
        }
    }

    /// Revert a previously applied personal-context mutation.
    pub async fn revert(
        &self,
        audit_id: &str,
        context: &ContextFiles,
    ) -> Result<ActionAuditRecord, String> {
        let record = self
            .db
            .get_action_audit(audit_id)
            .await
            .map_err(|error| format!("{error:#}"))?
            .ok_or_else(|| format!("No existe la acción '{audit_id}'."))?;
        if record.tool != "personal_context" {
            return Err(format!(
                "La acción '{}' ({}) no admite reversión automática.",
                record.id, record.tool
            ));
        }
        if record.status != "applied" {
            return Err(format!(
                "La acción '{}' no está aplicada (estado: {}).",
                record.id, record.status
            ));
        }
        if record.reverted_at.is_some() {
            return Err(format!("La acción '{}' ya se revirtió.", record.id));
        }
        let undo_value = record
            .undo
            .clone()
            .ok_or_else(|| "La acción no tiene datos de reversión.".to_string())?;
        let undo: ContextUndo = serde_json::from_value(undo_value)
            .map_err(|error| format!("Datos de reversión inválidos: {error}"))?;
        context
            .apply_undo(&undo)
            .await
            .map_err(|error| format!("No se pudo revertir el contexto: {error:#}"))?;

        let now = now_iso();
        sqlx::query(
            "UPDATE action_audit
             SET status = 'reverted', reverted_at = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(&now)
        .bind(&now)
        .bind(audit_id)
        .execute(self.db.pool())
        .await
        .map_err(|error| format!("No se pudo actualizar la auditoría: {error}"))?;

        self.db
            .get_action_audit(audit_id)
            .await
            .map_err(|error| format!("{error:#}"))?
            .ok_or_else(|| "La acción desapareció de la auditoría.".to_string())
    }

    /// Deny every approval that was still pending (or approved but not
    /// recorded) when the previous process died. Pending gate slots cannot be
    /// resolved across a restart, so fail-closed is the only safe outcome.
    pub async fn recover_after_restart(&self) -> Result<usize> {
        let rows =
            sqlx::query("SELECT * FROM action_audit WHERE status IN ('pending', 'approved')")
                .fetch_all(self.db.pool())
                .await?;
        let now = now_iso();
        let mut recovered = 0usize;
        for row in rows {
            let record = row_to_record(&row);
            if let Some(task_id) = record.approval_task_id.as_deref() {
                self.gate.cancel_scope(task_id);
            }
            sqlx::query(
                "UPDATE action_audit
                 SET status = 'denied', denial_reason = 'expired_on_restart',
                     decision = 'deny', decided_at = ?, updated_at = ?
                 WHERE id = ? AND status IN ('pending', 'approved')",
            )
            .bind(&now)
            .bind(&now)
            .bind(&record.id)
            .execute(self.db.pool())
            .await?;
            recovered += 1;
        }
        if recovered > 0 {
            info!(
                target: "action_policy",
                recovered,
                "denied pending external-action approvals during restart recovery"
            );
        }
        Ok(recovered)
    }

    fn emit(&self, event: ControlEvent) {
        if let Some(broadcast) = self
            .broadcast
            .lock()
            .expect("action policy broadcast lock")
            .as_ref()
        {
            broadcast.send(event);
        }
    }

    async fn mark_decision(
        &self,
        id: &str,
        allowed: bool,
        option_id: &str,
        denial_reason: Option<&str>,
    ) -> bool {
        let status = if allowed { "approved" } else { "denied" };
        let now = now_iso();
        if let Err(error) = sqlx::query(
            "UPDATE action_audit
             SET status = ?, decision = ?, decided_at = ?, denial_reason = ?, updated_at = ?
             WHERE id = ?",
        )
        .bind(status)
        .bind(option_id)
        .bind(&now)
        .bind(denial_reason)
        .bind(&now)
        .bind(id)
        .execute(self.db.pool())
        .await
        {
            warn!(target: "action_policy", "failed to persist approval decision: {error}");
        }
        allowed
    }

    async fn denial_reason(&self, id: &str) -> Option<String> {
        self.db
            .get_action_audit(id)
            .await
            .ok()
            .flatten()
            .and_then(|record| record.denial_reason)
    }
}

/// Resolve a pending approval by authorization id. Kept on the service so the
/// Control API and voice tool share one path (used by tests and HTTP).
pub fn resolve_approval_by_authorization_id(
    gate: &PermissionGate,
    authorization_id: &str,
    decision: PermissionDecision,
) -> ResolveOutcome {
    gate.resolve_by_authorization_id(authorization_id, decision)
}

/// True when a gate option is an allow option.
pub fn is_allow_option(option_id: &str) -> bool {
    matches!(
        option_id,
        "allow" | "always" | "allow_once" | "always_allow" | "allow_always" | "approve"
    )
}

/// Default deny option id helper (used by tests and callers).
pub fn deny_option_id(options: &[PermissionOptionWire]) -> String {
    find_deny_option_id(options).unwrap_or_else(|| "deny".to_string())
}

fn now_iso() -> String {
    Utc::now().to_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn service(timeout_ms: u64) -> (ActionPolicyService, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(dir.path().join("actions.sqlite").to_str().unwrap())
            .await
            .unwrap();
        let gate = Arc::new(PermissionGate::new());
        let service =
            ActionPolicyService::new(db, gate).with_timeout(Duration::from_millis(timeout_ms));
        (service, dir)
    }

    #[test]
    fn one_policy_covers_reads_writes_communication_and_destruction() {
        for origin in [
            ContentOrigin::User,
            ContentOrigin::Agent,
            ContentOrigin::Unknown,
        ] {
            let read = PermissionPolicy::evaluate(ActionClass::Read, origin);
            assert_eq!(read.decision, PolicyDecisionKind::Allow);
            assert!(!read.approval_required);

            for class in [
                ActionClass::ReversibleWrite,
                ActionClass::ExternalCommunication,
                ActionClass::Destructive,
            ] {
                let evaluation = PermissionPolicy::evaluate(class, origin);
                assert_eq!(evaluation.decision, PolicyDecisionKind::RequireApproval);
                assert!(evaluation.approval_required);
                assert!(!evaluation.untrusted_source);
            }
        }
    }

    #[test]
    fn web_file_and_buzz_origins_are_untrusted_and_require_confirmation() {
        for origin in [ContentOrigin::Web, ContentOrigin::File, ContentOrigin::Buzz] {
            assert!(origin.is_untrusted());
            let write = PermissionPolicy::evaluate(ActionClass::ReversibleWrite, origin);
            assert_eq!(write.decision, PolicyDecisionKind::RequireApproval);
            assert!(write.untrusted_source);
            assert!(write.reason.contains("untrusted content"));
            // Reads stay allowed, but are still flagged as untrusted.
            let read = PermissionPolicy::evaluate(ActionClass::Read, origin);
            assert_eq!(read.decision, PolicyDecisionKind::Allow);
            assert!(read.untrusted_source);
        }
        assert!(!ContentOrigin::User.is_untrusted());
    }

    #[tokio::test]
    async fn provenance_tracks_untrusted_origins_per_task_scope() {
        assert_eq!(current_provenance(), ContentOrigin::User);
        let seen = scope_provenance(
            Some("task-1".to_string()),
            Some(ContentOrigin::Web),
            async {
                assert_eq!(current_task_id().as_deref(), Some("task-1"));
                note_untrusted(ContentOrigin::File);
                assert!(current_provenance().is_untrusted());
                let origins = current_untrusted_origins();
                assert!(origins.contains(&ContentOrigin::Web));
                assert!(origins.contains(&ContentOrigin::File));
                current_provenance()
            },
        )
        .await;
        assert!(seen.is_untrusted());
        // Scope ended.
        assert_eq!(current_provenance(), ContentOrigin::User);
        assert!(current_task_id().is_none());
    }

    #[tokio::test]
    async fn approval_timeout_denies_and_clears_gate_slot() {
        let (service, _dir) = service(30).await;
        let auth = service
            .authorize(ActionRequest::new(
                "personal_context",
                "remember",
                ActionClass::ReversibleWrite,
                "remember a fact",
            ))
            .await;
        match auth {
            ActionAuthorization::Denied { audit_id, reason } => {
                assert_eq!(reason, "approval_timeout");
                assert!(audit_id.is_some());
            }
            other => panic!("expected timeout denial, got {other:?}"),
        }
        assert!(service.gate().list().is_empty());
        let audit = service.list_audit(10).await.unwrap();
        assert_eq!(audit[0].status, "denied");
        assert_eq!(audit[0].denial_reason.as_deref(), Some("approval_timeout"));
    }

    #[tokio::test]
    async fn explicit_approval_allows_and_records_untouched_undo() {
        let (service, _dir) = service(2_000).await;
        let service = Arc::new(service);
        let gate = Arc::clone(service.gate());
        let task_service = Arc::clone(&service);
        let task = tokio::spawn(async move {
            task_service
                .authorize(ActionRequest::new(
                    "personal_context",
                    "profile",
                    ActionClass::ReversibleWrite,
                    "profile city",
                ))
                .await
        });
        let pending = loop {
            let rows = service.pending_approvals().await.unwrap();
            if let Some(row) = rows.first() {
                break row.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(
            gate.try_resolve_http(&pending.id, "allow"),
            crate::permission::HttpPermissionResult::Ok
        );
        let auth = task.await.unwrap();
        assert!(auth.is_allowed());
        let audit = service.list_audit(10).await.unwrap();
        assert_eq!(audit[0].status, "approved");
        assert_eq!(audit[0].decision.as_deref(), Some("allow"));
        assert!(!audit[0].undo_available());
    }

    #[tokio::test]
    async fn pending_approval_is_denied_on_restart_recovery() {
        let (service, _dir) = service(30_000).await;
        let service = Arc::new(service);
        let task_service = Arc::clone(&service);
        let task = tokio::spawn(async move {
            // Keep the pending request alive until we abort it.
            let _ = task_service
                .authorize(ActionRequest::new(
                    "apple_events",
                    "create_event",
                    ActionClass::ReversibleWrite,
                    "create event",
                ))
                .await;
        });
        loop {
            if !service.pending_approvals().await.unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        task.abort();
        let _ = task.await;
        assert_eq!(service.recover_after_restart().await.unwrap(), 1);
        let audit = service.list_audit(10).await.unwrap();
        assert_eq!(audit[0].status, "denied");
        assert_eq!(
            audit[0].denial_reason.as_deref(),
            Some("expired_on_restart")
        );
        assert!(service.gate().list().is_empty());
    }
}
