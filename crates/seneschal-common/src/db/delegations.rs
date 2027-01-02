//! Durable delegation ledger (issue #8).
//!
//! Delegated work (deep worker, ACP agents, CLI/remote/visible agents and
//! nested delegations) is recorded here *before* it is dispatched. The ledger
//! is the source of truth for two questions that must survive a restart:
//!
//! 1. What happened to a task whose in-process owner disappeared?
//! 2. Has a terminal result already been claimed for announcement?
//!
//! The delivery rule is deliberately conservative: a result is persisted with
//! `delivery_status = pending` *before* it is handed to the announcement
//! pipeline. Handoff first claims it (`pending -> in_flight`), and only a
//! downstream acknowledgement marks it `delivered`. If the process dies while
//! a delivery is in flight, startup resets it to `pending`, so an unconfirmed
//! handoff is retried instead of being silently lost. SQLite and the audio/TTS
//! path cannot share a transaction, so the idempotency key travels with the
//! pipeline frame and the in-flight state bounds duplicate announcements.

use anyhow::Result;
use chrono::Utc;
use sqlx::Row;
use sqlx::sqlite::{SqlitePool, SqliteRow};
use uuid::Uuid;

use super::database::Database;

// ── Enums ─────────────────────────────────────────────────────────────────────

/// Lifecycle of a delegated task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegationStatus {
    Running,
    Recovering,
    CompletedPendingDelivery,
    Delivered,
    Interrupted,
    Failed,
    Cancelled,
}

impl DelegationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Recovering => "recovering",
            Self::CompletedPendingDelivery => "completed_pending_delivery",
            Self::Delivered => "delivered",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        Some(match value {
            "running" => Self::Running,
            "recovering" => Self::Recovering,
            "completed_pending_delivery" => Self::CompletedPendingDelivery,
            "delivered" => Self::Delivered,
            "interrupted" => Self::Interrupted,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => return None,
        })
    }

    /// True when the task itself reached a final outcome. `Delivered` is a
    /// delivery transition of a completed task, not a work outcome.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::CompletedPendingDelivery
                | Self::Delivered
                | Self::Interrupted
                | Self::Failed
                | Self::Cancelled
        )
    }
}

/// Whether a terminal result still needs to be announced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryStatus {
    NotRequired,
    Pending,
    /// Claimed for handoff but not yet acknowledged by the pipeline. A crash
    /// in this state is recovered as `Pending` at startup.
    InFlight,
    Delivered,
}

impl DeliveryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotRequired => "not_required",
            Self::Pending => "pending",
            Self::InFlight => "in_flight",
            Self::Delivered => "delivered",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        Some(match value {
            "not_required" => Self::NotRequired,
            "pending" => Self::Pending,
            "in_flight" => Self::InFlight,
            "delivered" => Self::Delivered,
            _ => return None,
        })
    }
}

/// How the work was executed. Recovery policy depends on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionKind {
    InProcess,
    ExternalSession,
    ChildProcess,
    Remote,
}

impl ExecutionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InProcess => "in_process",
            Self::ExternalSession => "external_session",
            Self::ChildProcess => "child_process",
            Self::Remote => "remote",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        Some(match value {
            "in_process" => Self::InProcess,
            "external_session" => Self::ExternalSession,
            "child_process" => Self::ChildProcess,
            "remote" => Self::Remote,
            _ => return None,
        })
    }
}

/// What startup reconciliation is allowed to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryPolicy {
    /// Never replay the objective. Unknown outcomes become `Interrupted`.
    NoRetry,
    /// Reattach to the original ACP request only; never submit the objective.
    ResumeOriginalRequest,
}

impl RecoveryPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoRetry => "no_retry",
            Self::ResumeOriginalRequest => "resume_original_request",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        Some(match value {
            "no_retry" => Self::NoRetry,
            "resume_original_request" => Self::ResumeOriginalRequest,
            _ => return None,
        })
    }
}

/// Delegation kinds currently produced by the binary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegationKind {
    DeepWorker,
    Acp,
    Cli,
    Opencode,
    Hermes,
    Visible,
    Herdr,
    NestedAgent,
}

impl DelegationKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeepWorker => "deep_worker",
            Self::Acp => "acp",
            Self::Cli => "cli",
            Self::Opencode => "opencode",
            Self::Hermes => "hermes",
            Self::Visible => "visible",
            Self::Herdr => "herdr",
            Self::NestedAgent => "nested_agent",
        }
    }

    pub fn from_str(value: &str) -> Option<Self> {
        Some(match value {
            "deep_worker" => Self::DeepWorker,
            "acp" => Self::Acp,
            "cli" => Self::Cli,
            "opencode" => Self::Opencode,
            "hermes" => Self::Hermes,
            "visible" => Self::Visible,
            "herdr" => Self::Herdr,
            "nested_agent" => Self::NestedAgent,
            _ => return None,
        })
    }

    pub fn execution_kind(self) -> ExecutionKind {
        match self {
            Self::DeepWorker | Self::NestedAgent => ExecutionKind::InProcess,
            Self::Acp => ExecutionKind::ExternalSession,
            Self::Cli | Self::Visible | Self::Herdr => ExecutionKind::ChildProcess,
            Self::Opencode | Self::Hermes => ExecutionKind::Remote,
        }
    }
}

// ── Records ───────────────────────────────────────────────────────────────────

/// A delegation ready to be inserted. The caller allocates the delegation ID
/// (also used as the result's `correlation_id`) before dispatch.
#[derive(Debug, Clone)]
pub struct NewDelegation {
    pub delegation_id: String,
    pub backend: String,
    pub kind: DelegationKind,
    pub execution_kind: ExecutionKind,
    pub conversation_session_id: String,
    pub owner_instance_id: String,
    pub external_session_id: Option<String>,
    pub external_request_id: Option<String>,
    pub objective: String,
    pub working_directory: String,
    pub correlation_id: String,
    pub idempotency_key: String,
    pub recovery_policy: RecoveryPolicy,
    /// `true` for a voice-facing result that must be announced once.
    pub delivery_required: bool,
}

impl NewDelegation {
    /// Build a voice-facing delegation for the current process.
    #[allow(clippy::too_many_arguments)]
    pub fn voice(
        delegation_id: impl Into<String>,
        backend: impl Into<String>,
        kind: DelegationKind,
        context: &DelegationContext,
        objective: impl Into<String>,
    ) -> Self {
        let delegation_id = delegation_id.into();
        let backend = backend.into();
        Self {
            correlation_id: delegation_id.clone(),
            idempotency_key: format!("{}:{}", kind.as_str(), delegation_id),
            delegation_id,
            backend,
            kind,
            execution_kind: kind.execution_kind(),
            conversation_session_id: context.conversation_session_id.clone(),
            owner_instance_id: context.owner_instance_id.clone(),
            external_session_id: None,
            external_request_id: None,
            objective: objective.into(),
            working_directory: context.working_directory.clone(),
            recovery_policy: if kind == DelegationKind::Acp {
                RecoveryPolicy::ResumeOriginalRequest
            } else {
                RecoveryPolicy::NoRetry
            },
            delivery_required: true,
        }
    }

    /// Create a nested (in-process parent) delegation whose result must not be
    /// announced independently.
    pub fn nested(mut self) -> Self {
        self.kind = DelegationKind::NestedAgent;
        self.execution_kind = ExecutionKind::InProcess;
        self.recovery_policy = RecoveryPolicy::NoRetry;
        self.delivery_required = false;
        self
    }
}

impl Default for NewDelegation {
    fn default() -> Self {
        let id = Uuid::new_v4().to_string();
        Self {
            delegation_id: id.clone(),
            backend: "unknown".to_string(),
            kind: DelegationKind::Cli,
            execution_kind: ExecutionKind::ChildProcess,
            conversation_session_id: String::new(),
            owner_instance_id: String::new(),
            external_session_id: None,
            external_request_id: None,
            objective: String::new(),
            working_directory: String::new(),
            correlation_id: id.clone(),
            idempotency_key: id,
            recovery_policy: RecoveryPolicy::NoRetry,
            delivery_required: true,
        }
    }
}

/// A persisted delegation row.
#[derive(Debug, Clone)]
pub struct DelegationRecord {
    pub delegation_id: String,
    pub backend: String,
    pub kind: DelegationKind,
    pub execution_kind: ExecutionKind,
    pub conversation_session_id: String,
    pub owner_instance_id: String,
    pub external_session_id: Option<String>,
    pub external_request_id: Option<String>,
    pub objective: String,
    pub working_directory: String,
    pub status: DelegationStatus,
    pub result: Option<String>,
    pub delivery_status: DeliveryStatus,
    pub correlation_id: String,
    pub idempotency_key: String,
    pub recovery_policy: RecoveryPolicy,
    pub last_error: Option<String>,
    pub recovery_attempts: i64,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub delivered_at: Option<String>,
    pub last_recovery_at: Option<String>,
    /// Set atomically the first time a terminal runtime event is authorized
    /// for this delegation. Independent of the work status (`Cancelled`,
    /// `Failed`, ...) so a cancellation persisted before the runtime finishes
    /// can still authorize exactly one terminal event (issue #8 review).
    pub terminal_event_claimed: bool,
}

impl DelegationRecord {
    /// True when this row still needs a voice announcement.
    pub fn is_pending_delivery(&self) -> bool {
        self.delivery_status == DeliveryStatus::Pending
    }

    /// Short objective used by list/UI projections.
    pub fn objective_preview(&self, max_chars: usize) -> String {
        truncate_chars(&self.objective, max_chars)
    }
}

/// Per-process context shared by every delegation producer.
#[derive(Debug, Clone)]
pub struct DelegationContext {
    pub ledger: Database,
    /// UUID generated once per Seneschal process.
    pub owner_instance_id: String,
    pub conversation_session_id: String,
    pub working_directory: String,
}

impl DelegationContext {
    pub fn new(
        ledger: Database,
        conversation_session_id: impl Into<String>,
        working_directory: impl Into<String>,
    ) -> Self {
        Self {
            ledger,
            owner_instance_id: Uuid::new_v4().to_string(),
            conversation_session_id: conversation_session_id.into(),
            working_directory: working_directory.into(),
        }
    }
}

// ── Migration ─────────────────────────────────────────────────────────────────

pub(crate) async fn migrate(pool: &SqlitePool) -> Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS delegated_tasks (
            delegation_id           TEXT PRIMARY KEY,
            backend                 TEXT NOT NULL,
            kind                    TEXT NOT NULL,
            execution_kind          TEXT NOT NULL,
            conversation_session_id TEXT NOT NULL,
            owner_instance_id       TEXT NOT NULL,
            external_session_id     TEXT,
            external_request_id     TEXT,
            objective               TEXT NOT NULL,
            working_directory       TEXT NOT NULL,
            status                  TEXT NOT NULL,
            result                  TEXT,
            delivery_status         TEXT NOT NULL,
            correlation_id          TEXT NOT NULL UNIQUE,
            idempotency_key         TEXT NOT NULL UNIQUE,
            recovery_policy         TEXT NOT NULL,
            last_error              TEXT,
            recovery_attempts       INTEGER NOT NULL DEFAULT 0,
            created_at              TEXT NOT NULL,
            updated_at              TEXT NOT NULL,
            completed_at            TEXT,
            delivered_at            TEXT,
            last_recovery_at        TEXT,
            terminal_event_claimed  INTEGER NOT NULL DEFAULT 0
        )",
    )
    .execute(pool)
    .await?;

    // Additive migrations for older databases created before a column landed.
    // SQLite has no ADD COLUMN IF NOT EXISTS; ignore duplicate-column errors.
    let _ = sqlx::query(
        "ALTER TABLE delegated_tasks ADD COLUMN recovery_attempts INTEGER NOT NULL DEFAULT 0",
    )
    .execute(pool)
    .await;
    let _ = sqlx::query("ALTER TABLE delegated_tasks ADD COLUMN last_recovery_at TEXT")
        .execute(pool)
        .await;
    let _ = sqlx::query(
        "ALTER TABLE delegated_tasks ADD COLUMN terminal_event_claimed INTEGER NOT NULL DEFAULT 0",
    )
    .execute(pool)
    .await;

    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_delegations_status_delivery
         ON delegated_tasks(status, delivery_status)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_delegations_conversation
         ON delegated_tasks(conversation_session_id)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_delegations_backend_session
         ON delegated_tasks(backend, external_session_id)",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_delegations_owner
         ON delegated_tasks(owner_instance_id)",
    )
    .execute(pool)
    .await?;

    Ok(())
}

// ── Row mapping ───────────────────────────────────────────────────────────────

fn parse_status(value: &str) -> DelegationStatus {
    DelegationStatus::from_str(value).unwrap_or(DelegationStatus::Interrupted)
}

fn parse_delivery(value: &str) -> DeliveryStatus {
    DeliveryStatus::from_str(value).unwrap_or(DeliveryStatus::NotRequired)
}

fn opt_text(row: &SqliteRow, column: &str) -> Option<String> {
    opt_text_preserve(row, column).filter(|value| !value.is_empty())
}

fn opt_text_preserve(row: &SqliteRow, column: &str) -> Option<String> {
    row.try_get::<Option<String>, _>(column).ok().flatten()
}

fn row_to_record(row: &SqliteRow) -> DelegationRecord {
    DelegationRecord {
        delegation_id: row.try_get("delegation_id").unwrap_or_default(),
        backend: row.try_get("backend").unwrap_or_default(),
        kind: DelegationKind::from_str(&row.try_get::<String, _>("kind").unwrap_or_default())
            .unwrap_or(DelegationKind::Cli),
        execution_kind: ExecutionKind::from_str(
            &row.try_get::<String, _>("execution_kind")
                .unwrap_or_default(),
        )
        .unwrap_or(ExecutionKind::ChildProcess),
        conversation_session_id: row.try_get("conversation_session_id").unwrap_or_default(),
        owner_instance_id: row.try_get("owner_instance_id").unwrap_or_default(),
        external_session_id: opt_text(row, "external_session_id"),
        external_request_id: opt_text(row, "external_request_id"),
        objective: row.try_get("objective").unwrap_or_default(),
        working_directory: row.try_get("working_directory").unwrap_or_default(),
        status: parse_status(&row.try_get::<String, _>("status").unwrap_or_default()),
        result: opt_text_preserve(row, "result"),
        delivery_status: parse_delivery(
            &row.try_get::<String, _>("delivery_status")
                .unwrap_or_default(),
        ),
        correlation_id: row.try_get("correlation_id").unwrap_or_default(),
        idempotency_key: row.try_get("idempotency_key").unwrap_or_default(),
        recovery_policy: RecoveryPolicy::from_str(
            &row.try_get::<String, _>("recovery_policy")
                .unwrap_or_default(),
        )
        .unwrap_or(RecoveryPolicy::NoRetry),
        last_error: opt_text(row, "last_error"),
        recovery_attempts: row.try_get("recovery_attempts").unwrap_or(0),
        created_at: row.try_get("created_at").unwrap_or_default(),
        updated_at: row.try_get("updated_at").unwrap_or_default(),
        completed_at: opt_text(row, "completed_at"),
        delivered_at: opt_text(row, "delivered_at"),
        last_recovery_at: opt_text(row, "last_recovery_at"),
        terminal_event_claimed: row.try_get::<i64, _>("terminal_event_claimed").unwrap_or(0) != 0,
    }
}

// ── Database methods ──────────────────────────────────────────────────────────

impl Database {
    /// Internal access for sibling persistence modules. Kept `pub(crate)` so
    /// SQLx never becomes part of the public crate API.
    pub(crate) fn pool(&self) -> &SqlitePool {
        self.database_pool()
    }

    /// Insert a delegation *before* dispatch. Repeating the same
    /// `idempotency_key` returns the original row and never creates a second
    /// delegation.
    pub async fn start_delegation(&self, new: &NewDelegation) -> Result<DelegationRecord> {
        let now = Utc::now().to_rfc3339();
        let delivery = if new.delivery_required {
            DeliveryStatus::Pending
        } else {
            DeliveryStatus::NotRequired
        };
        sqlx::query(
            "INSERT INTO delegated_tasks (
                delegation_id, backend, kind, execution_kind,
                conversation_session_id, owner_instance_id,
                external_session_id, external_request_id,
                objective, working_directory, status, result,
                delivery_status, correlation_id, idempotency_key,
                recovery_policy, last_error, recovery_attempts,
                created_at, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, NULL, ?, ?, ?, ?, NULL, 0, ?, ?)
            ON CONFLICT DO NOTHING",
        )
        .bind(&new.delegation_id)
        .bind(&new.backend)
        .bind(new.kind.as_str())
        .bind(new.execution_kind.as_str())
        .bind(&new.conversation_session_id)
        .bind(&new.owner_instance_id)
        .bind(&new.external_session_id)
        .bind(&new.external_request_id)
        .bind(&new.objective)
        .bind(&new.working_directory)
        .bind(DelegationStatus::Running.as_str())
        .bind(delivery.as_str())
        .bind(&new.correlation_id)
        .bind(&new.idempotency_key)
        .bind(new.recovery_policy.as_str())
        .bind(&now)
        .bind(&now)
        .execute(self.pool())
        .await?;

        let row = sqlx::query("SELECT * FROM delegated_tasks WHERE idempotency_key = ?")
            .bind(&new.idempotency_key)
            .fetch_one(self.pool())
            .await?;
        Ok(row_to_record(&row))
    }

    pub async fn get_delegation(&self, delegation_id: &str) -> Result<Option<DelegationRecord>> {
        let row = sqlx::query("SELECT * FROM delegated_tasks WHERE delegation_id = ?")
            .bind(delegation_id)
            .fetch_optional(self.pool())
            .await?;
        Ok(row.as_ref().map(row_to_record))
    }

    /// Persist external identifiers as soon as they are known.
    pub async fn attach_external_ids(
        &self,
        delegation_id: &str,
        external_session_id: Option<&str>,
        external_request_id: Option<&str>,
    ) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let result = sqlx::query(
            "UPDATE delegated_tasks
             SET external_session_id = COALESCE(?, external_session_id),
                 external_request_id = COALESCE(?, external_request_id),
                 updated_at = ?
             WHERE delegation_id = ?",
        )
        .bind(external_session_id)
        .bind(external_request_id)
        .bind(now)
        .bind(delegation_id)
        .execute(self.pool())
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// `Running -> Recovering`, persisted before an ACP recovery probe.
    pub async fn mark_recovering(&self, delegation_id: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let result = sqlx::query(
            "UPDATE delegated_tasks
             SET status = 'recovering', last_recovery_at = ?, updated_at = ?
             WHERE delegation_id = ? AND status = 'running'",
        )
        .bind(&now)
        .bind(&now)
        .bind(delegation_id)
        .execute(self.pool())
        .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn record_recovery_attempt(&self, delegation_id: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let result = sqlx::query(
            "UPDATE delegated_tasks
             SET recovery_attempts = recovery_attempts + 1,
                 last_recovery_at = ?, updated_at = ?
             WHERE delegation_id = ?",
        )
        .bind(&now)
        .bind(&now)
        .bind(delegation_id)
        .execute(self.pool())
        .await?;
        Ok(result.rows_affected() > 0)
    }

    /// First-result-wins completion. Only `Running`/`Recovering` rows can
    /// complete; a duplicate completion returns `false` and changes nothing.
    pub async fn complete_delegation(&self, delegation_id: &str, result: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let rows = sqlx::query(
            "UPDATE delegated_tasks
             SET status = 'completed_pending_delivery',
                 result = ?,
                 delivery_status = CASE
                     WHEN delivery_status = 'not_required' THEN 'not_required'
                     ELSE 'pending'
                 END,
                 completed_at = ?, updated_at = ?
             WHERE delegation_id = ? AND status IN ('running', 'recovering')",
        )
        .bind(result)
        .bind(&now)
        .bind(&now)
        .bind(delegation_id)
        .execute(self.pool())
        .await?;
        Ok(rows.rows_affected() > 0)
    }

    /// Persist a runtime failure. An optional meaningful result stays pending
    /// for announcement; diagnostics without a result are not spoken.
    pub async fn fail_delegation(
        &self,
        delegation_id: &str,
        error: &str,
        result: Option<&str>,
    ) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let rows = sqlx::query(
            "UPDATE delegated_tasks
             SET status = 'failed',
                 last_error = ?,
                 result = COALESCE(?, result),
                 delivery_status = CASE
                     WHEN ? IS NOT NULL AND delivery_status <> 'not_required' THEN 'pending'
                     ELSE 'not_required'
                 END,
                 completed_at = ?, updated_at = ?
             WHERE delegation_id = ? AND status IN ('running', 'recovering')",
        )
        .bind(error)
        .bind(result)
        .bind(result)
        .bind(&now)
        .bind(&now)
        .bind(delegation_id)
        .execute(self.pool())
        .await?;
        Ok(rows.rows_affected() > 0)
    }

    /// Persist an explicit cancellation *before* the runtime token is
    /// cancelled. Cancellation is terminal: a late completion cannot undo it.
    pub async fn cancel_delegation(&self, delegation_id: &str, reason: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let rows = sqlx::query(
            "UPDATE delegated_tasks
             SET status = 'cancelled',
                 last_error = ?,
                 delivery_status = CASE
                     WHEN result IS NOT NULL AND delivery_status <> 'not_required' THEN 'pending'
                     ELSE 'not_required'
                 END,
                 completed_at = ?, updated_at = ?
             WHERE delegation_id = ? AND status IN ('running', 'recovering')",
        )
        .bind(reason)
        .bind(&now)
        .bind(&now)
        .bind(delegation_id)
        .execute(self.pool())
        .await?;
        Ok(rows.rows_affected() > 0)
    }

    /// Atomically claim the one-shot terminal runtime event for a delegation.
    ///
    /// This is deliberately separate from the work status: `Cancelled` is
    /// persisted before the runtime token is fired, and the runtime may still
    /// observe its own termination and try to emit a terminal event. Only the
    /// first caller sees `true`; duplicates (late completions, repeated cancel
    /// races, recovery reconciliation) see `false` and must not emit or
    /// announce again. Shared by the external-agent and deep-worker backends.
    pub async fn claim_terminal_event(&self, delegation_id: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let rows = sqlx::query(
            "UPDATE delegated_tasks
             SET terminal_event_claimed = 1,
                 updated_at = ?
             WHERE delegation_id = ?
               AND terminal_event_claimed = 0",
        )
        .bind(&now)
        .bind(delegation_id)
        .execute(self.pool())
        .await?;
        Ok(rows.rows_affected() > 0)
    }

    /// Recovery diagnosis for work whose outcome cannot be established.
    /// Never announces fabricated progress or a manufactured result.
    pub async fn interrupt_delegation(&self, delegation_id: &str, reason: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let rows = sqlx::query(
            "UPDATE delegated_tasks
             SET status = 'interrupted',
                 last_error = ?,
                 delivery_status = 'not_required',
                 completed_at = ?, updated_at = ?
             WHERE delegation_id = ? AND status IN ('running', 'recovering')",
        )
        .bind(reason)
        .bind(&now)
        .bind(&now)
        .bind(delegation_id)
        .execute(self.pool())
        .await?;
        Ok(rows.rows_affected() > 0)
    }

    /// Atomically claim a pending delivery for handoff. Returns `true` for the
    /// one caller that moves `pending -> in_flight`; a second claim (or a
    /// claim after acknowledgement) returns `false`.
    pub async fn claim_delivery(&self, delegation_id: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let rows = sqlx::query(
            "UPDATE delegated_tasks
             SET delivery_status = 'in_flight',
                 updated_at = ?
             WHERE delegation_id = ?
               AND delivery_status = 'pending'
               AND status IN ('completed_pending_delivery', 'failed', 'cancelled')",
        )
        .bind(&now)
        .bind(delegation_id)
        .execute(self.pool())
        .await?;
        Ok(rows.rows_affected() > 0)
    }

    /// Acknowledge that the pipeline accepted an in-flight delivery. Only the
    /// consumer of the handoff may call this, and only after acceptance.
    pub async fn ack_delivery(&self, delegation_id: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let rows = sqlx::query(
            "UPDATE delegated_tasks
             SET status = CASE
                     WHEN status = 'completed_pending_delivery' THEN 'delivered'
                     ELSE status
                 END,
                 delivery_status = 'delivered',
                 delivered_at = ?, updated_at = ?
             WHERE delegation_id = ?
               AND delivery_status = 'in_flight'",
        )
        .bind(&now)
        .bind(&now)
        .bind(delegation_id)
        .execute(self.pool())
        .await?;
        Ok(rows.rows_affected() > 0)
    }

    /// Handoff failed before acceptance: return the claim to `pending` so a
    /// later safe window can retry it.
    pub async fn release_delivery(&self, delegation_id: &str) -> Result<bool> {
        let now = Utc::now().to_rfc3339();
        let rows = sqlx::query(
            "UPDATE delegated_tasks
             SET delivery_status = 'pending',
                 updated_at = ?
             WHERE delegation_id = ?
               AND delivery_status = 'in_flight'",
        )
        .bind(&now)
        .bind(delegation_id)
        .execute(self.pool())
        .await?;
        Ok(rows.rows_affected() > 0)
    }

    /// Startup recovery for unacknowledged handoffs. A crash between claim and
    /// acknowledgement leaves an `in_flight` row; it must be retried, not lost.
    pub async fn recover_inflight_deliveries(&self) -> Result<u64> {
        let now = Utc::now().to_rfc3339();
        let rows = sqlx::query(
            "UPDATE delegated_tasks
             SET delivery_status = 'pending',
                 updated_at = ?
             WHERE delivery_status = 'in_flight'
               AND status IN ('completed_pending_delivery', 'failed', 'cancelled')",
        )
        .bind(&now)
        .execute(self.pool())
        .await?;
        Ok(rows.rows_affected())
    }

    /// Terminal results that still need their one announcement.
    pub async fn pending_deliveries(&self) -> Result<Vec<DelegationRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM delegated_tasks
             WHERE delivery_status = 'pending'
               AND status IN ('completed_pending_delivery', 'failed', 'cancelled')
             ORDER BY COALESCE(completed_at, updated_at) ASC, delegation_id ASC",
        )
        .fetch_all(self.pool())
        .await?;
        Ok(rows.iter().map(row_to_record).collect())
    }

    /// Unfinished rows owned by a previous process. Current-owner rows are
    /// deliberately excluded so reconciliation is repeatable in one process.
    pub async fn unfinished_delegations_from_other_owners(
        &self,
        owner_instance_id: &str,
    ) -> Result<Vec<DelegationRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM delegated_tasks
             WHERE owner_instance_id <> ?
               AND status IN ('running', 'recovering')
             ORDER BY created_at ASC, delegation_id ASC",
        )
        .bind(owner_instance_id)
        .fetch_all(self.pool())
        .await?;
        Ok(rows.iter().map(row_to_record).collect())
    }

    /// List recent delegations for task/status projections. Display limits
    /// never delete durable evidence.
    pub async fn list_delegations(&self, limit: usize) -> Result<Vec<DelegationRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM delegated_tasks
             ORDER BY created_at DESC, delegation_id DESC
             LIMIT ?",
        )
        .bind(limit as i64)
        .fetch_all(self.pool())
        .await?;
        Ok(rows.iter().map(row_to_record).collect())
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    async fn open_db() -> (TempDir, Database) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::new(dir.path().join("delegations.sqlite").to_str().unwrap())
            .await
            .expect("open db");
        (dir, db)
    }

    fn new_delegation(id: &str, owner: &str) -> NewDelegation {
        let mut new = NewDelegation::default();
        new.delegation_id = id.to_string();
        new.correlation_id = id.to_string();
        new.idempotency_key = format!("deep_worker:{id}");
        new.backend = "deep_worker".to_string();
        new.kind = DelegationKind::DeepWorker;
        new.execution_kind = ExecutionKind::InProcess;
        new.conversation_session_id = "chat-session".to_string();
        new.owner_instance_id = owner.to_string();
        new.objective = "analiza el repositorio y resume los hallazgos".to_string();
        new.working_directory = "/work/seneschal".to_string();
        new
    }

    #[tokio::test]
    async fn migration_reopens_existing_database_with_all_delegation_fields() {
        let (dir, db) = open_db().await;
        let id = "delegation-roundtrip";
        let result = "resultado completo ".repeat(50);
        db.start_delegation(&new_delegation(id, "owner-a"))
            .await
            .unwrap();
        db.attach_external_ids(id, Some("ext-session"), Some("42"))
            .await
            .unwrap();
        assert!(db.complete_delegation(id, &result).await.unwrap());

        // Reopen the same file with a brand-new Database instance.
        drop(db);
        let db = Database::new(dir.path().join("delegations.sqlite").to_str().unwrap())
            .await
            .unwrap();
        let row = db
            .get_delegation(id)
            .await
            .unwrap()
            .expect("row survives reopen");
        assert_eq!(row.backend, "deep_worker");
        assert_eq!(row.kind, DelegationKind::DeepWorker);
        assert_eq!(row.execution_kind, ExecutionKind::InProcess);
        assert_eq!(row.conversation_session_id, "chat-session");
        assert_eq!(row.external_session_id.as_deref(), Some("ext-session"));
        assert_eq!(row.external_request_id.as_deref(), Some("42"));
        assert_eq!(
            row.objective,
            "analiza el repositorio y resume los hallazgos"
        );
        assert_eq!(row.working_directory, "/work/seneschal");
        assert_eq!(row.status, DelegationStatus::CompletedPendingDelivery);
        assert_eq!(row.delivery_status, DeliveryStatus::Pending);
        assert_eq!(row.result.as_deref(), Some(result.as_str()));
        assert_eq!(row.correlation_id, id);
        assert!(!row.created_at.is_empty());
        assert!(row.completed_at.is_some());
        assert!(row.delivered_at.is_none());
    }

    #[tokio::test]
    async fn start_is_idempotent_and_running_is_persisted_before_dispatch() {
        let (_dir, db) = open_db().await;
        let new = new_delegation("idem-1", "owner-a");
        let first = db.start_delegation(&new).await.unwrap();
        assert_eq!(first.status, DelegationStatus::Running);
        assert_eq!(first.delivery_status, DeliveryStatus::Pending);

        // A second dispatch with the same idempotency key cannot duplicate it.
        let mut duplicate = new.clone();
        duplicate.delegation_id = "different-id".to_string();
        duplicate.correlation_id = "different-id".to_string();
        let second = db.start_delegation(&duplicate).await.unwrap();
        assert_eq!(second.delegation_id, "idem-1");
        assert_eq!(db.list_delegations(10).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn completion_is_persisted_before_notification_and_first_result_wins() {
        let (_dir, db) = open_db().await;
        let id = "first-wins";
        db.start_delegation(&new_delegation(id, "owner-a"))
            .await
            .unwrap();

        assert!(
            db.complete_delegation(id, "primer resultado")
                .await
                .unwrap()
        );
        assert!(
            !db.complete_delegation(id, "resultado duplicado")
                .await
                .unwrap()
        );
        let row = db.get_delegation(id).await.unwrap().unwrap();
        assert_eq!(row.status, DelegationStatus::CompletedPendingDelivery);
        assert_eq!(row.result.as_deref(), Some("primer resultado"));
        assert_eq!(db.pending_deliveries().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn delivery_claim_is_in_flight_until_downstream_acknowledges() {
        let (dir, db) = open_db().await;
        let id = "claim-once";
        db.start_delegation(&new_delegation(id, "owner-a"))
            .await
            .unwrap();
        db.complete_delegation(id, "listo").await.unwrap();

        assert!(db.claim_delivery(id).await.unwrap());
        assert!(!db.claim_delivery(id).await.unwrap());
        let claimed = db.get_delegation(id).await.unwrap().unwrap();
        assert_eq!(claimed.delivery_status, DeliveryStatus::InFlight);
        assert_eq!(claimed.status, DelegationStatus::CompletedPendingDelivery);
        assert!(db.pending_deliveries().await.unwrap().is_empty());

        assert!(db.ack_delivery(id).await.unwrap());
        assert!(!db.ack_delivery(id).await.unwrap());

        drop(db);
        let db = Database::new(dir.path().join("delegations.sqlite").to_str().unwrap())
            .await
            .unwrap();
        let row = db.get_delegation(id).await.unwrap().unwrap();
        assert_eq!(row.status, DelegationStatus::Delivered);
        assert_eq!(row.delivery_status, DeliveryStatus::Delivered);
        assert!(row.delivered_at.is_some());
        assert!(!db.claim_delivery(id).await.unwrap());
        assert_eq!(db.recover_inflight_deliveries().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn unacknowledged_in_flight_delivery_is_recovered_as_pending() {
        let (dir, db) = open_db().await;
        let id = "crash-between-claim-and-ack";
        db.start_delegation(&new_delegation(id, "owner-a"))
            .await
            .unwrap();
        db.complete_delegation(id, "resultado durable")
            .await
            .unwrap();
        assert!(db.claim_delivery(id).await.unwrap());
        drop(db);

        // A new process finds the in-flight handoff and retries it exactly once.
        let db = Database::new(dir.path().join("delegations.sqlite").to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(db.recover_inflight_deliveries().await.unwrap(), 1);
        let recovered = db.pending_deliveries().await.unwrap();
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].delivery_status, DeliveryStatus::Pending);
        assert_eq!(recovered[0].result.as_deref(), Some("resultado durable"));
    }

    #[tokio::test]
    async fn failed_handoff_releases_claim_for_a_later_window() {
        let (_dir, db) = open_db().await;
        let id = "release-handoff";
        db.start_delegation(&new_delegation(id, "owner-a"))
            .await
            .unwrap();
        db.complete_delegation(id, "resultado").await.unwrap();
        assert!(db.claim_delivery(id).await.unwrap());
        assert!(db.release_delivery(id).await.unwrap());

        let row = db.get_delegation(id).await.unwrap().unwrap();
        assert_eq!(row.delivery_status, DeliveryStatus::Pending);
        assert_eq!(db.pending_deliveries().await.unwrap().len(), 1);
        assert!(db.claim_delivery(id).await.unwrap());
    }

    #[tokio::test]
    async fn repeated_reconcile_skips_current_owner() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&new_delegation("live-task", "current-owner"))
            .await
            .unwrap();
        db.start_delegation(&new_delegation("lost-task", "old-owner"))
            .await
            .unwrap();

        let previous = db
            .unfinished_delegations_from_other_owners("current-owner")
            .await
            .unwrap();
        assert_eq!(previous.len(), 1);
        assert_eq!(previous[0].delegation_id, "lost-task");

        // The current owner's running work is untouched by reconciliation.
        let live = db.get_delegation("live-task").await.unwrap().unwrap();
        assert_eq!(live.status, DelegationStatus::Running);
    }

    #[tokio::test]
    async fn cancel_is_terminal_against_late_completion() {
        let (_dir, db) = open_db().await;
        let id = "cancelled-task";
        db.start_delegation(&new_delegation(id, "owner-a"))
            .await
            .unwrap();
        assert!(db.cancel_delegation(id, "usuario canceló").await.unwrap());
        assert!(!db.complete_delegation(id, "tarde").await.unwrap());
        assert!(!db.mark_recovering(id).await.unwrap());
        let row = db.get_delegation(id).await.unwrap().unwrap();
        assert_eq!(row.status, DelegationStatus::Cancelled);
        assert_eq!(row.result, None);
    }

    #[tokio::test]
    async fn pending_terminal_results_do_not_require_backend_recovery() {
        let (_dir, db) = open_db().await;
        let id = "pending-delivery";
        db.start_delegation(&new_delegation(id, "old-owner"))
            .await
            .unwrap();
        db.complete_delegation(id, "resultado durable")
            .await
            .unwrap();

        let pending = db.pending_deliveries().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].delegation_id, id);
        // The row is terminal, so it is not part of the unfinished set.
        assert!(
            db.unfinished_delegations_from_other_owners("new-owner")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn nested_results_are_not_independently_delivered() {
        let (_dir, db) = open_db().await;
        let mut new = new_delegation("nested", "owner-a");
        new = new.nested();
        db.start_delegation(&new).await.unwrap();
        assert!(
            db.complete_delegation("nested", "subresultado")
                .await
                .unwrap()
        );

        let row = db.get_delegation("nested").await.unwrap().unwrap();
        assert_eq!(row.kind, DelegationKind::NestedAgent);
        assert_eq!(row.delivery_status, DeliveryStatus::NotRequired);
        assert!(db.pending_deliveries().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn terminal_event_claim_is_one_shot_and_separate_from_cancelled_state() {
        let (dir, db) = open_db().await;
        let id = "cancelled-terminal-once";
        db.start_delegation(&new_delegation(id, "owner-a"))
            .await
            .unwrap();
        assert!(db.cancel_delegation(id, "cancelado").await.unwrap());

        // Cancelling does not by itself consume the terminal runtime event.
        let row = db.get_delegation(id).await.unwrap().unwrap();
        assert_eq!(row.status, DelegationStatus::Cancelled);
        assert!(!row.terminal_event_claimed);

        assert!(db.claim_terminal_event(id).await.unwrap());
        assert!(!db.claim_terminal_event(id).await.unwrap());
        let row = db.get_delegation(id).await.unwrap().unwrap();
        assert!(row.terminal_event_claimed);
        assert_eq!(row.status, DelegationStatus::Cancelled);

        // The claim survives restart.
        drop(db);
        let db = Database::new(dir.path().join("delegations.sqlite").to_str().unwrap())
            .await
            .unwrap();
        assert!(!db.claim_terminal_event(id).await.unwrap());
    }

    #[tokio::test]
    async fn list_preview_truncates_without_truncating_stored_result() {
        let (_dir, db) = open_db().await;
        let mut new = new_delegation("long-objective", "owner-a");
        new.objective = "x".repeat(500);
        let result = "y".repeat(5_000);
        db.start_delegation(&new).await.unwrap();
        db.complete_delegation("long-objective", &result)
            .await
            .unwrap();

        let rows = db.list_delegations(10).await.unwrap();
        assert_eq!(rows.len(), 1);
        let preview = rows[0].objective_preview(80);
        assert!(preview.chars().count() <= 81);
        assert!(preview.ends_with('…'));
        let stored = db.get_delegation("long-objective").await.unwrap().unwrap();
        assert_eq!(stored.objective.len(), 500);
        assert_eq!(stored.result.unwrap().len(), 5_000);
    }
}
