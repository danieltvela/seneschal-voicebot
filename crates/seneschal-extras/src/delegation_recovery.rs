//! Startup reconciliation for the durable delegation ledger (issue #8).
//!
//! The driver is backend-neutral so deterministic tests can script ACP
//! outcomes without spawning a process. It applies a deliberately
//! conservative matrix:
//!
//! - pending terminal results are scheduled for their single announcement
//!   without probing any backend;
//! - previous-owner deep-worker/nested/CLI/remote/visible work is marked
//!   `Interrupted` (outcome unknown) and never replayed;
//! - a previous-owner ACP row may only reattach to its original request when
//!   the backend advertises `sessionCapabilities.resume`. It never calls
//!   `session/new`, `session/load`, or sends the objective again.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use async_trait::async_trait;
use tracing::{info, warn};

use seneschal_common::db::Database;
use seneschal_common::db::delegations::{
    DelegationKind, DelegationRecord, DelegationStatus, DeliveryStatus, RecoveryPolicy,
};
use seneschal_common::tools::Tool;

/// Production recovery constants.
pub const DEFAULT_RECOVERY_TIMEOUT: Duration = Duration::from_secs(300);

/// Result of a backend-specific recovery probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoveryProbe {
    /// The original external request was reattached and its collector is now
    /// running through the normal result path. The ledger deliberately stays
    /// `Recovering`: the collector persists the terminal outcome only when the
    /// original request actually answers.
    Reattached,
    /// The backend explicitly reports that the external session no longer
    /// exists (e.g. ACP JSON-RPC `-32002`).
    UnknownSession { error: String },
    /// The backend cannot prove the original request is still recoverable
    /// (no resume capability, unsupported method, ambiguous transport or
    /// timeout). The outcome must become `Interrupted`.
    Unsupported { reason: String },
    /// The original request finished with a verified cancelled stop reason.
    Cancelled { reason: String },
}

/// Backend-neutral recovery hook. Implementations must never replay the
/// objective: recovery is limited to observing/reattaching to original work.
#[async_trait]
pub trait RecoveryBackend: Send + Sync {
    async fn recover(&self, record: &DelegationRecord) -> RecoveryProbe;
}

/// Default backend: no external session can be proven recoverable.
pub struct NoopRecoveryBackend;

#[async_trait]
impl RecoveryBackend for NoopRecoveryBackend {
    async fn recover(&self, _record: &DelegationRecord) -> RecoveryProbe {
        RecoveryProbe::Unsupported {
            reason: "no recovery backend configured".to_string(),
        }
    }
}

/// Observable reconciliation outcome. Only `deliverable` notices may be
/// queued in the announcement window; the rest feed TUI/Control state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryNotice {
    pub delegation_id: String,
    pub status: DelegationStatus,
    pub task: String,
    pub result: Option<String>,
    /// `true` only for a real terminal result that must be handed to the
    /// announcement pipeline.
    pub deliverable: bool,
    pub message: Option<String>,
}

impl RecoveryNotice {
    fn pending(record: &DelegationRecord) -> Self {
        Self {
            delegation_id: record.delegation_id.clone(),
            status: record.status,
            task: record.objective.clone(),
            result: record.result.clone(),
            deliverable: true,
            message: None,
        }
    }

    fn state(record: &DelegationRecord, message: impl Into<String>) -> Self {
        Self {
            delegation_id: record.delegation_id.clone(),
            status: record.status,
            task: record.objective.clone(),
            result: None,
            deliverable: false,
            message: Some(message.into()),
        }
    }

    /// Structured failure projection for TUI/Control. Derived from the ledger
    /// status, never from the result text: a recovered `Failed` row must not
    /// surface as a successful completion.
    pub fn is_failure(&self) -> bool {
        matches!(
            self.status,
            DelegationStatus::Failed | DelegationStatus::Cancelled | DelegationStatus::Interrupted
        )
    }

    /// True while the original work is still in flight on a reattached
    /// backend. Used to project an honest "running" state after restart.
    pub fn is_in_progress(&self) -> bool {
        matches!(
            self.status,
            DelegationStatus::Running | DelegationStatus::Recovering
        )
    }
}

/// Reconciles the ledger at startup and on demand.
pub struct DelegationReconciler {
    ledger: Database,
    owner_instance_id: String,
    /// Results already handed to the in-memory announcement window by this
    /// process. SQLite is authoritative after a restart.
    scheduled: Mutex<HashSet<String>>,
    /// Previous-owner ACP rows already reattached by this process. Prevents a
    /// second reconcile pass from spawning a competing collector for the same
    /// external request.
    reattached: Mutex<HashSet<String>>,
    recovery_timeout: Duration,
}

impl DelegationReconciler {
    pub fn new(ledger: Database, owner_instance_id: impl Into<String>) -> Self {
        Self {
            ledger,
            owner_instance_id: owner_instance_id.into(),
            scheduled: Mutex::new(HashSet::new()),
            reattached: Mutex::new(HashSet::new()),
            recovery_timeout: DEFAULT_RECOVERY_TIMEOUT,
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.recovery_timeout = timeout;
        self
    }

    pub fn recovery_timeout(&self) -> Duration {
        self.recovery_timeout
    }

    /// Schedule every durable pending result once per process. Does not probe
    /// a backend: the result already exists.
    pub async fn schedule_pending(&self) -> Result<Vec<RecoveryNotice>> {
        let pending = self.ledger.pending_deliveries().await?;
        let mut scheduled = self.scheduled.lock().unwrap();
        let mut notices = Vec::new();
        for record in pending {
            if scheduled.insert(record.delegation_id.clone()) {
                notices.push(RecoveryNotice::pending(&record));
            }
        }
        Ok(notices)
    }

    /// Full startup pass: pending results first, then previous-owner
    /// unfinished rows following the recovery matrix. Repeated calls in one
    /// process are idempotent.
    pub async fn reconcile(&self, backend: &dyn RecoveryBackend) -> Result<Vec<RecoveryNotice>> {
        // A crash between claim and downstream acknowledgement leaves rows
        // `in_flight`; retry those handoffs instead of losing them.
        let recovered = self.ledger.recover_inflight_deliveries().await?;
        if recovered > 0 {
            info!(
                target: "delegation",
                "recovered {recovered} unacknowledged delivery handoff(s)"
            );
        }

        let mut notices = self.schedule_pending().await?;

        let unfinished = self
            .ledger
            .unfinished_delegations_from_other_owners(&self.owner_instance_id)
            .await?;

        // ACP streaming updates carry no Seneschal prompt id. If two
        // previous-owner prompts share one external session we cannot tell
        // their results apart, so we refuse to guess.
        let mut acp_sessions: HashMap<String, usize> = HashMap::new();
        for record in &unfinished {
            if record.kind == DelegationKind::Acp
                && let Some(session) = &record.external_session_id
            {
                *acp_sessions.entry(session.clone()).or_default() += 1;
            }
        }

        for record in unfinished {
            if record.status.is_terminal() {
                continue;
            }

            if record.kind == DelegationKind::Acp
                && record.recovery_policy == RecoveryPolicy::ResumeOriginalRequest
                && record.external_session_id.is_some()
                && record.external_request_id.is_some()
            {
                let external_session = record.external_session_id.clone().unwrap_or_default();
                if acp_sessions.get(&external_session).copied().unwrap_or(0) > 1 {
                    let reason =
                        "ambiguous: multiple previous-owner prompts share one external session";
                    self.interrupt(&record, reason).await?;
                    notices.push(RecoveryNotice::state(
                        &self.reload(&record.delegation_id).await?,
                        reason,
                    ));
                    continue;
                }

                self.ledger.mark_recovering(&record.delegation_id).await?;
                self.ledger
                    .record_recovery_attempt(&record.delegation_id)
                    .await?;
                {
                    let mut reattached = self.reattached.lock().unwrap();
                    if !reattached.insert(record.delegation_id.clone()) {
                        // This process already owns a collector for the
                        // original request; a second one would compete for the
                        // same ACP session.
                        continue;
                    }
                }
                let probe =
                    match tokio::time::timeout(self.recovery_timeout, backend.recover(&record))
                        .await
                    {
                        Ok(probe) => probe,
                        Err(_) => RecoveryProbe::Unsupported {
                            reason: format!(
                                "recovery timed out after {}s",
                                self.recovery_timeout.as_secs()
                            ),
                        },
                    };
                match probe {
                    RecoveryProbe::Reattached => {
                        info!(
                            target: "delegation",
                            "reattached ACP delegation {}; its collector persists the terminal outcome",
                            record.delegation_id
                        );
                        // No fabricated outcome: the ledger stays `Recovering`
                        // until the normal collector observes the original
                        // request's terminal response. If the collector already
                        // finished before this pass reloaded the row, surface
                        // its real result/state instead.
                        let updated = self.reload(&record.delegation_id).await?;
                        if updated.is_pending_delivery() && updated.status.is_terminal() {
                            notices.push(RecoveryNotice::pending(&updated));
                        } else if updated.status == DelegationStatus::Recovering {
                            notices.push(RecoveryNotice::state(
                                &updated,
                                "ACP session reattached; original request still in flight",
                            ));
                        } else {
                            let message = updated
                                .last_error
                                .clone()
                                .unwrap_or_else(|| "recovered ACP request finished".to_string());
                            notices.push(RecoveryNotice::state(&updated, message));
                        }
                    }
                    RecoveryProbe::UnknownSession { error } => {
                        self.ledger
                            .fail_delegation(&record.delegation_id, &error, None)
                            .await?;
                        let updated = self.reload(&record.delegation_id).await?;
                        notices.push(RecoveryNotice::state(&updated, error));
                    }
                    RecoveryProbe::Cancelled { reason } => {
                        self.ledger
                            .cancel_delegation(&record.delegation_id, &reason)
                            .await?;
                        let updated = self.reload(&record.delegation_id).await?;
                        notices.push(RecoveryNotice::state(&updated, reason));
                    }
                    RecoveryProbe::Unsupported { reason } => {
                        self.interrupt(&record, &reason).await?;
                        let updated = self.reload(&record.delegation_id).await?;
                        notices.push(RecoveryNotice::state(&updated, reason));
                    }
                }
                continue;
            }

            let reason = match record.kind {
                DelegationKind::DeepWorker => {
                    "in-process deep-worker task was lost on restart; outcome unknown"
                }
                DelegationKind::NestedAgent => {
                    "nested agent call lost with its in-process parent; outcome unknown"
                }
                DelegationKind::Cli
                | DelegationKind::Visible
                | DelegationKind::Herdr
                | DelegationKind::Opencode
                | DelegationKind::Hermes => {
                    "no verified result-recovery contract; objective was not replayed"
                }
                DelegationKind::Acp => {
                    "ACP session/request identity is incomplete; objective was not replayed"
                }
            };
            self.interrupt(&record, reason).await?;
            let updated = self.reload(&record.delegation_id).await?;
            notices.push(RecoveryNotice::state(&updated, reason));
        }

        // A recovered result may have appeared during this pass; ensure its
        // notice exists exactly once. If an earlier state notice exists for
        // the same row, upgrade it to the deliverable notice.
        for notice in self.schedule_pending().await? {
            if let Some(existing) = notices
                .iter_mut()
                .find(|existing| existing.delegation_id == notice.delegation_id)
            {
                if !existing.deliverable && notice.deliverable {
                    *existing = notice;
                }
            } else {
                notices.push(notice);
            }
        }

        Ok(notices)
    }

    async fn interrupt(&self, record: &DelegationRecord, reason: &str) -> Result<()> {
        if self
            .ledger
            .interrupt_delegation(&record.delegation_id, reason)
            .await?
        {
            warn!(
                target: "delegation",
                "delegation {} marked interrupted: {}", record.delegation_id, reason
            );
        }
        Ok(())
    }

    async fn reload(&self, delegation_id: &str) -> Result<DelegationRecord> {
        self.ledger
            .get_delegation(delegation_id)
            .await?
            .ok_or_else(|| anyhow::anyhow!("delegation {delegation_id} disappeared"))
    }
}

/// Voice-facing status projection over the durable ledger. Replaces the
/// process-local tracker for delegated work: states survive restart and are
/// reported honestly (interrupted/outcome-unknown, pending delivery, delivered).
pub struct ListDelegationsTool {
    ledger: Database,
}

impl ListDelegationsTool {
    pub fn new(ledger: Database) -> Self {
        Self { ledger }
    }

    fn status_label(record: &DelegationRecord) -> String {
        let work = match record.status {
            DelegationStatus::Running => "en curso",
            DelegationStatus::Recovering => "recuperando (resultado pendiente)",
            DelegationStatus::CompletedPendingDelivery => "completada (pendiente de anuncio)",
            DelegationStatus::Delivered => "entregada",
            DelegationStatus::Interrupted => "interrumpida (resultado desconocido)",
            DelegationStatus::Failed => "fallida",
            DelegationStatus::Cancelled => "cancelada",
        };
        match record.delivery_status {
            DeliveryStatus::NotRequired => work.to_string(),
            DeliveryStatus::Pending => format!("{work}, entrega pendiente"),
            DeliveryStatus::InFlight => format!("{work}, entrega en curso"),
            DeliveryStatus::Delivered if record.status != DelegationStatus::Delivered => {
                format!("{work}, entregada")
            }
            DeliveryStatus::Delivered => work.to_string(),
        }
    }
}

#[async_trait]
impl Tool for ListDelegationsTool {
    fn name(&self) -> &str {
        "list_tasks"
    }

    fn description(&self) -> &str {
        "Lista el estado durable de las tareas delegadas (deep worker, agentes externos) \
         incluso después de un reinicio. Úsala cuando el usuario pregunte qué estás \
         haciendo, el estado de una tarea o si algo terminó."
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn run(&self, _args: &str) -> String {
        let tasks = match self.ledger.list_delegations(20).await {
            Ok(tasks) => tasks,
            Err(e) => return format!("Error: no se pudo consultar el registro de tareas: {e}"),
        };
        if tasks.is_empty() {
            return "No hay tareas delegadas registradas.".to_string();
        }
        let mut output = String::new();
        for task in &tasks {
            output.push_str(&format!(
                "- {} [{}] {}: {}\n",
                task.backend,
                task.kind.as_str(),
                Self::status_label(task),
                task.objective_preview(120)
            ));
        }
        output.trim_end().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use seneschal_common::db::delegations::{
        DelegationKind, DeliveryStatus, ExecutionKind, NewDelegation,
    };
    use tempfile::TempDir;

    struct FakeBackend {
        probe: RecoveryProbe,
        calls: Arc<AtomicUsize>,
        last: Mutex<Option<DelegationRecord>>,
    }

    impl FakeBackend {
        fn new(probe: RecoveryProbe) -> Self {
            Self {
                probe,
                calls: Arc::new(AtomicUsize::new(0)),
                last: Mutex::new(None),
            }
        }
    }

    #[async_trait]
    impl RecoveryBackend for FakeBackend {
        async fn recover(&self, record: &DelegationRecord) -> RecoveryProbe {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last.lock().unwrap() = Some(record.clone());
            self.probe.clone()
        }
    }

    async fn open_db() -> (TempDir, Database) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Database::new(dir.path().join("recovery.sqlite").to_str().unwrap())
            .await
            .expect("open db");
        (dir, db)
    }

    fn record(
        id: &str,
        kind: DelegationKind,
        owner: &str,
        delivery_required: bool,
    ) -> NewDelegation {
        let mut new = NewDelegation::default();
        new.delegation_id = id.to_string();
        new.correlation_id = id.to_string();
        new.idempotency_key = format!("{}:{id}", kind.as_str());
        new.backend = match kind {
            DelegationKind::DeepWorker => "deep_worker",
            DelegationKind::Acp => "hermes",
            _ => "agent",
        }
        .to_string();
        new.kind = kind;
        new.execution_kind = kind.execution_kind();
        new.conversation_session_id = "chat".to_string();
        new.owner_instance_id = owner.to_string();
        new.objective = "objetivo original".to_string();
        new.working_directory = "/work".to_string();
        new.delivery_required = delivery_required;
        if kind == DelegationKind::Acp {
            new.external_session_id = Some("acp-session-1".to_string());
            new.external_request_id = Some("7".to_string());
            new.recovery_policy = RecoveryPolicy::ResumeOriginalRequest;
        }
        new
    }

    #[tokio::test]
    async fn completed_pending_delivery_is_scheduled_once_across_duplicate_reconcile_and_completion()
     {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("done", DelegationKind::DeepWorker, "old", true))
            .await
            .unwrap();
        assert!(
            db.complete_delegation("done", "resultado final")
                .await
                .unwrap()
        );
        // Duplicate completion is rejected and never changes the result.
        assert!(!db.complete_delegation("done", "duplicado").await.unwrap());

        let reconciler = DelegationReconciler::new(db.clone(), "new-owner");
        let backend = FakeBackend::new(RecoveryProbe::Unsupported {
            reason: "must not be called".to_string(),
        });
        let first = reconciler.reconcile(&backend).await.unwrap();
        let second = reconciler.reconcile(&backend).await.unwrap();

        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        let deliverable: Vec<_> = first.iter().filter(|n| n.deliverable).collect();
        assert_eq!(deliverable.len(), 1);
        assert_eq!(deliverable[0].delegation_id, "done");
        assert_eq!(deliverable[0].result.as_deref(), Some("resultado final"));
        assert!(
            !second.iter().any(|n| n.deliverable),
            "repeated reconciliation must not re-schedule a pending result"
        );
    }

    #[tokio::test]
    async fn lost_deep_worker_and_nested_tasks_become_interrupted_without_backend_calls() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("worker", DelegationKind::DeepWorker, "old", true))
            .await
            .unwrap();
        db.start_delegation(&record("nested", DelegationKind::NestedAgent, "old", false))
            .await
            .unwrap();

        let reconciler = DelegationReconciler::new(db.clone(), "new-owner");
        let backend = FakeBackend::new(RecoveryProbe::Unsupported {
            reason: "must not be called".to_string(),
        });
        let notices = reconciler.reconcile(&backend).await.unwrap();

        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        for id in ["worker", "nested"] {
            let row = db.get_delegation(id).await.unwrap().unwrap();
            assert_eq!(row.status, DelegationStatus::Interrupted);
            assert_eq!(row.delivery_status, DeliveryStatus::NotRequired);
            let notice = notices.iter().find(|n| n.delegation_id == id).unwrap();
            assert!(!notice.deliverable);
        }
    }

    #[tokio::test]
    async fn resumable_acp_reattaches_and_leaves_ledger_recovering() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("acp", DelegationKind::Acp, "old", true))
            .await
            .unwrap();

        let reconciler = DelegationReconciler::new(db.clone(), "new-owner");
        let backend = FakeBackend::new(RecoveryProbe::Reattached);
        let notices = reconciler.reconcile(&backend).await.unwrap();

        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        let seen = backend.last.lock().unwrap().as_ref().unwrap().clone();
        assert_eq!(seen.external_session_id.as_deref(), Some("acp-session-1"));
        assert_eq!(seen.external_request_id.as_deref(), Some("7"));
        assert_eq!(
            seen.status,
            DelegationStatus::Running,
            "row was Running when probed"
        );

        // The collector owns the terminal transition: reconciliation must not
        // invent a result or mark the work complete before it actually is.
        let row = db.get_delegation("acp").await.unwrap().unwrap();
        assert_eq!(row.status, DelegationStatus::Recovering);
        assert_eq!(row.delivery_status, DeliveryStatus::Pending);
        assert!(row.result.is_none());
        assert!(!notices.iter().any(|n| n.deliverable));

        let notice = notices
            .iter()
            .find(|n| n.delegation_id == "acp")
            .expect("reattach notice");
        assert!(notice.is_in_progress());
        assert!(!notice.is_failure());

        // A second pass must not spawn a competing collector for the same
        // external request.
        let second = reconciler.reconcile(&backend).await.unwrap();
        assert_eq!(backend.calls.load(Ordering::SeqCst), 1);
        assert!(!second.iter().any(|n| n.delegation_id == "acp"));
    }

    struct CompletingReattached {
        db: Database,
    }

    #[async_trait]
    impl RecoveryBackend for CompletingReattached {
        async fn recover(&self, record: &DelegationRecord) -> RecoveryProbe {
            self.db
                .complete_delegation(&record.delegation_id, "respuesta inmediata")
                .await
                .unwrap();
            RecoveryProbe::Reattached
        }
    }

    #[tokio::test]
    async fn reattach_that_completes_during_probe_still_schedules_its_result() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("acp", DelegationKind::Acp, "old", true))
            .await
            .unwrap();

        let reconciler = DelegationReconciler::new(db.clone(), "new-owner");
        let notices = reconciler
            .reconcile(&CompletingReattached { db: db.clone() })
            .await
            .unwrap();
        let deliverable = notices
            .iter()
            .find(|n| n.delegation_id == "acp" && n.deliverable)
            .expect("a result that lands during reconciliation must not be lost");
        assert_eq!(deliverable.result.as_deref(), Some("respuesta inmediata"));
        assert_eq!(
            db.get_delegation("acp").await.unwrap().unwrap().status,
            DelegationStatus::CompletedPendingDelivery
        );
    }

    #[tokio::test]
    async fn load_session_capability_alone_does_not_count_as_inflight_recovery() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("acp", DelegationKind::Acp, "old", true))
            .await
            .unwrap();
        let reconciler = DelegationReconciler::new(db.clone(), "new-owner");
        let backend = FakeBackend::new(RecoveryProbe::Unsupported {
            reason: "session/load is not resume".to_string(),
        });
        let notices = reconciler.reconcile(&backend).await.unwrap();

        let row = db.get_delegation("acp").await.unwrap().unwrap();
        assert_eq!(row.status, DelegationStatus::Interrupted);
        assert!(row.result.is_none());
        assert!(!notices.iter().any(|n| n.deliverable));
    }

    #[tokio::test]
    async fn unknown_acp_session_maps_to_failed_and_never_reprompts() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("acp", DelegationKind::Acp, "old", true))
            .await
            .unwrap();
        let reconciler = DelegationReconciler::new(db.clone(), "new-owner");
        let backend = FakeBackend::new(RecoveryProbe::UnknownSession {
            error: "ACP error: -32002 unknown session".to_string(),
        });
        let notices = reconciler.reconcile(&backend).await.unwrap();

        let row = db.get_delegation("acp").await.unwrap().unwrap();
        assert_eq!(row.status, DelegationStatus::Failed);
        assert!(
            row.last_error.as_deref().unwrap().contains("-32002"),
            "{:?}",
            row.last_error
        );
        assert!(!notices.iter().any(|n| n.deliverable));
    }

    #[tokio::test]
    async fn cancelled_session_is_not_resumed() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("acp", DelegationKind::Acp, "old", true))
            .await
            .unwrap();
        assert!(
            db.cancel_delegation("acp", "usuario canceló")
                .await
                .unwrap()
        );

        let reconciler = DelegationReconciler::new(db.clone(), "new-owner");
        let backend = FakeBackend::new(RecoveryProbe::Reattached);
        let notices = reconciler.reconcile(&backend).await.unwrap();

        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        let row = db.get_delegation("acp").await.unwrap().unwrap();
        assert_eq!(row.status, DelegationStatus::Cancelled);
        assert!(!notices.iter().any(|n| n.deliverable));
    }

    #[tokio::test]
    async fn verified_cancelled_stop_reason_persists_cancelled() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("acp", DelegationKind::Acp, "old", true))
            .await
            .unwrap();
        let reconciler = DelegationReconciler::new(db.clone(), "new-owner");
        let backend = FakeBackend::new(RecoveryProbe::Cancelled {
            reason: "stopReason=cancelled".to_string(),
        });
        reconciler.reconcile(&backend).await.unwrap();

        let row = db.get_delegation("acp").await.unwrap().unwrap();
        assert_eq!(row.status, DelegationStatus::Cancelled);
        assert_eq!(row.last_error.as_deref(), Some("stopReason=cancelled"));
    }

    #[tokio::test]
    async fn recovered_failed_result_is_projected_as_failure_not_completion() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("failed", DelegationKind::Acp, "old", true))
            .await
            .unwrap();
        db.fail_delegation(
            "failed",
            "OpenCode error: boom",
            Some("OpenCode error: boom"),
        )
        .await
        .unwrap();

        let reconciler = DelegationReconciler::new(db.clone(), "new-owner");
        let notices = reconciler.reconcile(&NoopRecoveryBackend).await.unwrap();
        let notice = notices
            .iter()
            .find(|n| n.delegation_id == "failed")
            .expect("failed notice");
        assert!(notice.deliverable);
        assert!(notice.is_failure());
        assert!(!notice.is_in_progress());
        assert_eq!(
            notice.status,
            DelegationStatus::Failed,
            "structured ledger status drives the UI projection"
        );
    }

    #[tokio::test]
    async fn unacknowledged_inflight_delivery_is_scheduled_again_on_reconcile() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("inflight", DelegationKind::DeepWorker, "old", true))
            .await
            .unwrap();
        db.complete_delegation("inflight", "resultado pendiente")
            .await
            .unwrap();
        assert!(db.claim_delivery("inflight").await.unwrap());

        let reconciler = DelegationReconciler::new(db.clone(), "new-owner");
        let notices = reconciler.reconcile(&NoopRecoveryBackend).await.unwrap();
        let notice = notices
            .iter()
            .find(|n| n.delegation_id == "inflight" && n.deliverable)
            .expect("retried delivery");
        assert_eq!(notice.result.as_deref(), Some("resultado pendiente"));
        let row = db.get_delegation("inflight").await.unwrap().unwrap();
        assert_eq!(row.delivery_status, DeliveryStatus::Pending);
    }

    struct HangingBackend;

    #[async_trait]
    impl RecoveryBackend for HangingBackend {
        async fn recover(&self, _record: &DelegationRecord) -> RecoveryProbe {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            RecoveryProbe::Reattached
        }
    }

    #[tokio::test]
    async fn recovery_timeout_becomes_interrupted_without_reprompt() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("acp", DelegationKind::Acp, "old", true))
            .await
            .unwrap();
        let reconciler = DelegationReconciler::new(db.clone(), "new-owner")
            .with_timeout(Duration::from_millis(10));
        let notices = reconciler.reconcile(&HangingBackend).await.unwrap();
        let row = db.get_delegation("acp").await.unwrap().unwrap();
        assert_eq!(row.status, DelegationStatus::Interrupted);
        assert!(
            notices
                .iter()
                .find(|n| n.delegation_id == "acp")
                .unwrap()
                .message
                .as_deref()
                .unwrap()
                .contains("timed out")
        );
    }

    #[tokio::test]
    async fn unsupported_resume_maps_to_interrupted_with_injectable_timeout() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("acp", DelegationKind::Acp, "old", true))
            .await
            .unwrap();
        let reconciler = DelegationReconciler::new(db.clone(), "new-owner")
            .with_timeout(Duration::from_millis(1));
        assert_eq!(reconciler.recovery_timeout(), Duration::from_millis(1));
        let backend = FakeBackend::new(RecoveryProbe::Unsupported {
            reason: "agent advertises no sessionCapabilities.resume".to_string(),
        });
        reconciler.reconcile(&backend).await.unwrap();

        let row = db.get_delegation("acp").await.unwrap().unwrap();
        assert_eq!(row.status, DelegationStatus::Interrupted);
        assert_eq!(row.recovery_attempts, 1);
    }

    #[tokio::test]
    async fn ambiguous_multiple_prompts_on_one_session_never_mix_results() {
        let (_dir, db) = open_db().await;
        for id in ["acp-a", "acp-b"] {
            let mut new = record(id, DelegationKind::Acp, "old", true);
            new.idempotency_key = format!("acp:{id}");
            new.correlation_id = id.to_string();
            db.start_delegation(&new).await.unwrap();
        }

        let reconciler = DelegationReconciler::new(db.clone(), "new-owner");
        let backend = FakeBackend::new(RecoveryProbe::Reattached);
        let notices = reconciler.reconcile(&backend).await.unwrap();

        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        for id in ["acp-a", "acp-b"] {
            let row = db.get_delegation(id).await.unwrap().unwrap();
            assert_eq!(row.status, DelegationStatus::Interrupted);
            assert!(row.result.is_none());
            let notice = notices.iter().find(|n| n.delegation_id == id).unwrap();
            assert!(notice.message.as_deref().unwrap().contains("ambiguous"));
        }
    }

    #[tokio::test]
    async fn all_unknown_side_effecting_kinds_have_zero_dispatch_or_prompt_calls_during_recovery() {
        let (_dir, db) = open_db().await;
        let kinds = [
            DelegationKind::DeepWorker,
            DelegationKind::Cli,
            DelegationKind::Opencode,
            DelegationKind::Hermes,
            DelegationKind::Visible,
            DelegationKind::NestedAgent,
        ];
        for (i, kind) in kinds.iter().copied().enumerate() {
            let mut new = record(&format!("task-{i}"), kind, "old", true);
            new.idempotency_key = format!("{i}:{}", kind.as_str());
            new.correlation_id = format!("task-{i}");
            db.start_delegation(&new).await.unwrap();
        }

        let reconciler = DelegationReconciler::new(db.clone(), "new-owner");
        let backend = FakeBackend::new(RecoveryProbe::Reattached);
        reconciler.reconcile(&backend).await.unwrap();

        assert_eq!(backend.calls.load(Ordering::SeqCst), 0);
        for i in 0..kinds.len() {
            let row = db
                .get_delegation(&format!("task-{i}"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(row.status, DelegationStatus::Interrupted);
        }
    }

    #[tokio::test]
    async fn list_tool_reports_durable_pending_and_delivered_states() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("pending", DelegationKind::DeepWorker, "old", true))
            .await
            .unwrap();
        db.complete_delegation("pending", "resultado")
            .await
            .unwrap();
        db.start_delegation(&record("lost", DelegationKind::Cli, "old", true))
            .await
            .unwrap();
        db.interrupt_delegation("lost", "outcome unknown")
            .await
            .unwrap();

        let tool = ListDelegationsTool::new(db.clone());
        let before = tool.run("{}").await;
        assert!(before.contains("pendiente de anuncio"), "{before}");
        assert!(before.contains("resultado desconocido"), "{before}");

        db.claim_delivery("pending").await.unwrap();
        let after_claim = tool.run("{}").await;
        assert!(after_claim.contains("entrega en curso"), "{after_claim}");
        db.ack_delivery("pending").await.unwrap();
        let after = tool.run("{}").await;
        assert!(after.contains("entregada"), "{after}");
    }

    #[tokio::test]
    async fn current_owner_running_rows_are_not_interrupted() {
        let (_dir, db) = open_db().await;
        db.start_delegation(&record("live", DelegationKind::DeepWorker, "current", true))
            .await
            .unwrap();
        let reconciler = DelegationReconciler::new(db.clone(), "current");
        reconciler.reconcile(&NoopRecoveryBackend).await.unwrap();
        let row = db.get_delegation("live").await.unwrap().unwrap();
        assert_eq!(row.status, DelegationStatus::Running);
        assert_eq!(row.execution_kind, ExecutionKind::InProcess);
    }
}
