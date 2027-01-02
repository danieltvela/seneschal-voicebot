// Imports used only in test code (AcpWriter was extracted to common).
// Suppress warnings in non-test builds.
#![cfg_attr(not(test), allow(unused_imports))]
use std::collections::VecDeque;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use dashmap::DashMap;
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use seneschal_agents::agent_session::VisibleSessionManager;
use seneschal_agents::herdr_session::{HerdrPromptResult, HerdrSessionManager};
use seneschal_agents::session_manager::PREWARM_DRAIN_TIMEOUT_SECS;
use seneschal_agents::{
    AcpSessionManager, AgentConfig, HttpAgentTransport, OpenCodeHttpTransport, SessionEvent,
    SessionEventTx,
};
use seneschal_common::db::delegations::{DelegationContext, DelegationKind, NewDelegation};
use seneschal_common::events::ProactiveEvent;
use seneschal_common::permission::PermissionGate;
use seneschal_common::tools::Tool;

use crate::delegation_recovery::RecoveryProbe;

// Re-imported for test code (AcpWriter was extracted to common)
use seneschal_common::acp_writer::{jsonrpc_notification, jsonrpc_request, parse_jsonrpc};

// ── Subprocess helper ─────────────────────────────────────────────────────────

/// Spawns the agent CLI passing `query` via the `-q` flag.
/// Reads the complete stdout as the response.
///
/// Command construction: `{command_parts...} -q {query}`
/// e.g. AGENT_COMMAND=`hermes chat` → `hermes chat -Q -q "..."`
pub(crate) async fn call_agent(command: String, query: String) -> String {
    let parts: Vec<String> = command.split_whitespace().map(String::from).collect();
    let program = match parts.first() {
        Some(p) => p.clone(),
        None => return "Agent error: AGENT_COMMAND is empty.".to_string(),
    };
    let mut args: Vec<String> = parts[1..].to_vec();
    args.push("-Q".to_string()); // quiet: suppress banner, spinner, tool previews
    args.push("-q".to_string());
    args.push(query);

    let child = match Command::new(&program)
        .args(&args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            warn!("Failed to spawn agent '{}': {}", program, e);
            return format!("Agent error: failed to launch '{}': {}", program, e);
        }
    };

    match child.wait_with_output().await {
        Ok(output) => {
            let raw = String::from_utf8_lossy(&output.stdout).to_string();
            let text = strip_hermes_cli_noise(&raw);
            if text.is_empty() {
                "Agent completed with no output.".to_string()
            } else {
                text
            }
        }
        Err(e) => {
            warn!("Agent process error: {}", e);
            format!("Agent error: {}", e)
        }
    }
}

/// Strip structural lines Hermes emits even in quiet mode:
///   - Box borders: lines whose trimmed content starts with ╭, ╰, or │
///   - Session trailer: lines starting with "session_id:"
///
/// Everything else is kept; leading/trailing whitespace is removed.
fn strip_hermes_cli_noise(raw: &str) -> String {
    let lines: Vec<&str> = raw.lines().collect();

    let start = lines
        .iter()
        .position(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with('╭') && !t.starts_with('╰') && !t.starts_with('│')
        })
        .unwrap_or(0);

    let end = lines
        .iter()
        .rposition(|l| {
            let t = l.trim();
            !t.is_empty() && !t.starts_with("session_id:")
        })
        .map(|i| i + 1)
        .unwrap_or(lines.len());

    if start >= end {
        return String::new();
    }
    lines[start..end].join("\n").trim().to_string()
}

// ── JSON-RPC 2.0 helpers (now in seneschal-common) ──────────────────────────

// ── RunAgentTool ──────────────────────────────────────────────────────────────

/// Unified agent delegation tool.
///
/// Supports four modes (selected by the `config.mode` field):
/// - `"cli"` — spawns the agent as a one-shot CLI subprocess (fire-and-forget).
/// - `"acp"` — maintains a persistent ACP subprocess via JSON-RPC 2.0 over stdio.
/// - `"remote"` — connects to an OpenCode HTTP server for prompt submission.
/// - `"visible"` — spawns the agent in a PTY with a visible Terminal window.
///
/// Additionally handles two inline commands that require no subprocess:
/// - `run_<name>: cancel` — cancels the currently running ACP task.
/// - `run_<name>: status` — reports whether the ACP agent is busy.
pub struct RunAgentTool {
    config: AgentConfig,
    task_map: Arc<DashMap<String, ActiveTask>>,
    proactive_tx: mpsc::Sender<ProactiveEvent>,
    session_manager: Option<Arc<AcpSessionManager>>,
    opencode_transport: Option<Arc<OpenCodeHttpTransport>>,
    /// Shared permission gate. When set, any pending permission slots for the
    /// task's scope are cancelled when the ACP prompt finishes (success,
    /// cancel, or error). Issue #167.
    permission_gate: Option<Arc<PermissionGate>>,
    /// Manager for visible (PTY-based) agent sessions.
    visible_manager: Option<Arc<VisibleSessionManager>>,
    /// Manager for Herdr-managed agent sessions.
    herdr_manager: Option<Arc<HerdrSessionManager>>,
    /// Timeout for a single Herdr prompt turn.
    agent_timeout: std::time::Duration,
    /// Directory for visible session log files.
    session_dir: String,
    /// Serializes awaitable handoffs for this specialist. Shared ACP/HTTP
    /// sessions and Hermes' per-transport run id cannot safely serve parallel
    /// handoffs; queued handoffs remain cancellable while waiting.
    delegation_lock: tokio::sync::Mutex<()>,
    tool_name: OnceLock<&'static str>,
    /// Resolved tool description (config.description or built-in fallback).
    tool_description: String,
    /// Resolved task parameter description (config.task_description or built-in fallback).
    task_description: String,
    /// Optional durable delegation ledger (issue #8).
    delegation: Option<DelegationContext>,
}

impl RunAgentTool {
    pub fn new(
        config: AgentConfig,
        task_map: Arc<DashMap<String, ActiveTask>>,
        proactive_tx: mpsc::Sender<ProactiveEvent>,
    ) -> Self {
        let tool_description = if config.description.is_empty() {
            "Delegates a task to an external agent for execution. \
             Use when the user asks for web search, complex reasoning, \
             or file system actions. The result arrives asynchronously."
                .to_string()
        } else {
            config.description.clone()
        };
        let task_description = if config.task_description.is_empty() {
            "The task to delegate".to_string()
        } else {
            config.task_description.clone()
        };
        Self {
            config,
            task_map,
            proactive_tx,
            session_manager: None,
            opencode_transport: None,
            permission_gate: None,
            visible_manager: None,
            herdr_manager: None,
            agent_timeout: std::time::Duration::from_secs(300),
            session_dir: "/tmp/seneschal_sessions".to_string(),
            delegation_lock: tokio::sync::Mutex::new(()),
            tool_name: OnceLock::new(),
            tool_description,
            task_description,
            delegation: None,
        }
    }

    /// Attach the durable delegation ledger (issue #8). Every top-level mode
    /// persists `Running` before dispatch and its terminal outcome before the
    /// proactive `AgentResult`.
    pub fn with_delegation_context(mut self, context: DelegationContext) -> Self {
        self.delegation = Some(context);
        self
    }

    fn delegation_kind(&self) -> DelegationKind {
        match self.config.mode.as_str() {
            "acp" => DelegationKind::Acp,
            "remote"
                if self
                    .opencode_transport
                    .as_ref()
                    .map(|t| t.is_hermes())
                    .unwrap_or(false) =>
            {
                DelegationKind::Hermes
            }
            "remote" => DelegationKind::Opencode,
            "visible" => DelegationKind::Visible,
            "herdr" => DelegationKind::Herdr,
            _ => DelegationKind::Cli,
        }
    }

    async fn start_top_level_delegation(
        &self,
        delegation_id: &str,
        objective: &str,
    ) -> anyhow::Result<()> {
        if let Some(ctx) = &self.delegation {
            let new = NewDelegation::voice(
                delegation_id,
                self.config.name.clone(),
                self.delegation_kind(),
                ctx,
                objective,
            );
            ctx.ledger.start_delegation(&new).await?;
        }
        Ok(())
    }

    /// Persist a nested (non-announcing) outcome. Consumed by a live parent.
    async fn persist_nested_outcome(&self, delegation_id: &str, result: &str) {
        persist_nested_for(self.delegation.as_ref(), delegation_id, result).await
    }
}

async fn claim_terminal_event(ctx: &DelegationContext, delegation_id: &str) -> bool {
    match ctx.ledger.claim_terminal_event(delegation_id).await {
        Ok(claimed) => claimed,
        Err(e) => {
            warn!(
                target: "agent",
                "failed to claim terminal event for {delegation_id}: {e}"
            );
            false
        }
    }
}

async fn persist_terminal_for(
    context: Option<&DelegationContext>,
    delegation_id: &str,
    result: &str,
) -> bool {
    let Some(ctx) = context else {
        return true;
    };
    let cancelled = result == "[Tarea cancelada.]";
    let outcome = if cancelled {
        ctx.ledger
            .cancel_delegation(delegation_id, "agent task cancelled")
            .await
    } else if is_agent_error_result(result) {
        ctx.ledger
            .fail_delegation(delegation_id, result, Some(result))
            .await
    } else {
        ctx.ledger.complete_delegation(delegation_id, result).await
    };
    let persisted = match outcome {
        Ok(true) => true,
        Ok(false) if cancelled => {
            // `cancel()` persists `Cancelled` before cancelling the runtime
            // token, so the collector's own cancellation write is an expected
            // no-op. Reload the row: when it really is Cancelled, authorize
            // the caller's single terminal AgentResult via the one-shot
            // terminal-event claim (the main loop emits the task event and
            // skips the announcement because delivery is `not_required`).
            match ctx.ledger.get_delegation(delegation_id).await {
                Ok(Some(row))
                    if row.status == seneschal_common::db::DelegationStatus::Cancelled =>
                {
                    true
                }
                Ok(_) => false,
                Err(e) => {
                    warn!(
                        target: "agent",
                        "failed to reload cancelled delegation {delegation_id}: {e}"
                    );
                    false
                }
            }
        }
        Ok(false) => false,
        Err(e) => {
            warn!(
                target: "agent",
                "failed to persist terminal delegation outcome for {delegation_id}: {e}"
            );
            false
        }
    };
    if !persisted {
        return false;
    }
    claim_terminal_event(ctx, delegation_id).await
}

async fn persist_nested_for(
    context: Option<&DelegationContext>,
    delegation_id: &str,
    result: &str,
) {
    let Some(ctx) = context else {
        return;
    };
    let outcome = if result == "[Tarea cancelada.]" {
        ctx.ledger
            .cancel_delegation(delegation_id, "nested task cancelled")
            .await
    } else if is_agent_error_result(result) {
        ctx.ledger
            .fail_delegation(delegation_id, result, None)
            .await
    } else {
        ctx.ledger.complete_delegation(delegation_id, result).await
    };
    if let Err(e) = outcome {
        warn!(
            target: "agent",
            "failed to persist nested delegation outcome for {delegation_id}: {e}"
        );
    }
}

impl RunAgentTool {
    /// Attach the shared permission gate. When set, the gate cancels any
    /// pending permission slots for the task's scope at the end of every
    /// ACP prompt (so a finishing turn never leaves a permission hanging).
    /// Issue #167.
    pub fn with_permission_gate(mut self, gate: Arc<PermissionGate>) -> Self {
        self.permission_gate = Some(gate);
        self
    }

    /// Attach an optional session manager for persistent ACP sessions.
    pub fn with_session_manager(mut self, mgr: Arc<AcpSessionManager>) -> Self {
        self.session_manager = Some(mgr);
        self
    }

    /// Attach an OpenCode HTTP transport for remote mode.
    pub fn with_opencode_transport(mut self, transport: Arc<OpenCodeHttpTransport>) -> Self {
        self.opencode_transport = Some(transport);
        self
    }

    /// Attach a visible session manager for PTY-based (visible) agent mode.
    pub fn with_visible_manager(mut self, mgr: Arc<VisibleSessionManager>) -> Self {
        self.visible_manager = Some(mgr);
        self
    }

    /// Attach a Herdr session manager for pane-backed agent mode.
    pub fn with_herdr_manager(mut self, mgr: Arc<HerdrSessionManager>) -> Self {
        self.herdr_manager = Some(mgr);
        self
    }

    /// Set the timeout used for a single Herdr prompt turn.
    pub fn with_agent_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.agent_timeout = timeout;
        self
    }

    /// Set the directory for visible session log files.
    pub fn with_session_dir(mut self, dir: String) -> Self {
        self.session_dir = dir;
        self
    }

    /// The agent's configured name (issue #236: delegate lookup).
    pub fn agent_name(&self) -> &str {
        &self.config.name
    }

    /// The voice-facing tool name (`run_{agent}`).
    pub fn agent_name_with_prefix(&self) -> String {
        format!("run_{}", self.config.name)
    }

    /// Shared live task map for this agent (used to expose recovered ACP work
    /// to the inline `status`/`cancel` commands, issue #8 review).
    pub fn task_map_handle(&self) -> Arc<DashMap<String, ActiveTask>> {
        Arc::clone(&self.task_map)
    }

    /// The agent's `when_to_use` hint (issue #236: delegate prompt section).
    pub fn when_to_use(&self) -> &str {
        &self.config.when_to_use
    }

    /// Cancel the in-flight ACP task, if any.
    async fn cancel(&self) -> String {
        // Clone keys first to avoid holding read lock during remove (deadlock)
        let keys: Vec<String> = self.task_map.iter().map(|e| e.key().clone()).collect();
        if keys.len() == 1 {
            let task_id = keys[0].clone();
            // Persist cancellation before requesting runtime cancellation. If
            // this fails, do not claim a durable cancellation we cannot keep.
            if let Some(ctx) = &self.delegation
                && let Err(e) = ctx
                    .ledger
                    .cancel_delegation(&task_id, "cancelled by user")
                    .await
            {
                return format!("Error: no se pudo persistir la cancelación: {e}");
            }
            if let Some((_k, active)) = self.task_map.remove(&task_id) {
                active.cancel_handle.cancel();
            }
            info!(target: "agent", "RunAgentTool(acp): task cancelled: {}", task_id);
            "[Tarea cancelada.]".to_string()
        } else if keys.is_empty() {
            "[No hay ninguna tarea en curso para cancelar.]".to_string()
        } else {
            format!(
                "[Hay {} tareas activas: {}. Cancela con el ID específico si es necesario.]",
                keys.len(),
                keys.join(", ")
            )
        }
    }

    /// Report whether the ACP agent is currently busy.
    async fn status(&self) -> String {
        // Clone data to avoid holding read lock
        let entries: Vec<(String, std::time::Instant)> = self
            .task_map
            .iter()
            .map(|e| (e.key().clone(), e.value().created_at))
            .collect();
        if entries.is_empty() {
            "[El agente no tiene ninguna tarea activa.]".to_string()
        } else {
            let tasks: Vec<String> = entries
                .iter()
                .map(|(id, created)| format!("- {} ({}s)", id, created.elapsed().as_secs()))
                .collect();
            format!(
                "[El agente tiene {} tarea(s) activa(s):\n{}]",
                entries.len(),
                tasks.join("\n")
            )
        }
    }

    /// Remote mode: submit prompt to OpenCode or Hermes HTTP server, deliver result proactively.
    async fn run_remote(&self, task: String) -> String {
        let transport = match &self.opencode_transport {
            Some(t) => Arc::clone(t),
            None => return "Error: Remote transport not configured.".to_string(),
        };

        if transport.is_hermes() {
            return self.run_remote_hermes(transport, task).await;
        }
        self.run_remote_opencode(transport, task).await
    }

    /// Remote mode, awaitable (deep worker path, issue #236): same transports,
    /// but the result is returned to the caller instead of being announced.
    pub async fn run_remote_await(&self, task: String, cancel: CancellationToken) -> String {
        let transport = match &self.opencode_transport {
            Some(t) => Arc::clone(t),
            None => return "Error: Remote transport not configured.".to_string(),
        };
        let query = build_agent_query(&task, &self.config.prompt);
        // Remote milestone narration is a voice-path feature. In an awaitable
        // handoff the concierge owns status and synthesis; sending milestones
        // straight to ProactiveEvent would let the specialist bypass it.
        let (milestone_tx, milestone_rx) = mpsc::channel::<ProactiveEvent>(1);
        drop(milestone_rx);
        let agent_name = self.config.name.clone();
        if transport.is_hermes() {
            hermes_prompt_core(transport, query, cancel, milestone_tx, agent_name).await
        } else {
            opencode_prompt_core(transport, query, cancel, milestone_tx, agent_name).await
        }
    }

    /// CLI mode, awaitable (deep worker path, issue #236).
    pub async fn run_cli_await(&self, task: String, _cancel: CancellationToken) -> String {
        let command = match &self.config.command {
            Some(c) => c.clone(),
            None => return "Error: CLI agent command not configured.".to_string(),
        };
        let query = build_agent_query(&task, &self.config.prompt);
        call_agent(command, query).await
    }

    /// Visible mode, awaitable (deep worker path, issue #236).
    ///
    /// Visible sessions have no cancellation protocol — the poll loop is
    /// bounded by its own idle/hard timeouts. Dropping the await merely
    /// orphans the (already detached) blocking poll task.
    pub async fn run_visible_await(&self, task: String, _cancel: CancellationToken) -> String {
        let command = match &self.config.command {
            Some(c) => c.clone(),
            None => return "Error: Visible agent command not configured.".to_string(),
        };
        let query = build_agent_query(&task, &self.config.prompt);
        let visible_mgr = match &self.visible_manager {
            Some(m) => Arc::clone(m),
            None => return "Error: Visible session manager not configured.".to_string(),
        };
        let agent_name = self.config.name.clone();
        let session_dir = self.session_dir.clone();

        let handle = tokio::task::spawn_blocking(move || {
            visible_task_core(&visible_mgr, &agent_name, &command, &session_dir, &query)
        });
        match handle.await {
            Ok(result) => result,
            Err(e) => format!("Visible session error: {e}"),
        }
    }

    /// Herdr mode, awaitable (deep worker path, issue #236).
    pub async fn run_herdr_await(&self, task: String, cancel: CancellationToken) -> String {
        let lower = task.trim().to_lowercase();
        if lower == "launch" || lower == "open" {
            return self.launch_herdr().await;
        }
        if lower.starts_with("cancel") {
            return self.cancel_herdr().await;
        }
        if lower.starts_with("status") {
            return self.status_herdr().await;
        }

        if cancel.is_cancelled() {
            return "[Tarea cancelada.]".to_string();
        }

        let herdr_mgr = match &self.herdr_manager {
            Some(m) => Arc::clone(m),
            None => return "Error: Herdr session manager not configured.".to_string(),
        };
        let agent_name = self.config.name.clone();
        let launch_command = self.config.command.clone();
        let cwd = self.herdr_cwd();
        let timeout = self.agent_timeout;

        let cancel_mgr = Arc::clone(&herdr_mgr);
        let cancel_name = agent_name.clone();
        let cancel_task = tokio::spawn(async move {
            cancel.cancelled().await;
            let _ = tokio::task::spawn_blocking(move || cancel_mgr.cancel(&cancel_name)).await;
        });

        let handle = tokio::task::spawn_blocking(move || {
            herdr_task_core(
                &herdr_mgr,
                &agent_name,
                launch_command.as_deref(),
                &cwd,
                &task,
                timeout,
            )
        });
        let result = handle.await;
        cancel_task.abort();
        match result {
            Ok(result) => result,
            Err(e) => format!("Herdr task error: {e}"),
        }
    }

    fn herdr_cwd(&self) -> String {
        if !self.config.remote_dir.is_empty() {
            self.config.remote_dir.clone()
        } else {
            std::env::current_dir()
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or_else(|_| ".".to_string())
        }
    }

    async fn launch_herdr(&self) -> String {
        let herdr_mgr = match &self.herdr_manager {
            Some(m) => Arc::clone(m),
            None => return "Error: Herdr session manager not configured.".to_string(),
        };
        let agent_name = self.config.name.clone();
        let launch_command = self.config.command.clone();
        let cwd = self.herdr_cwd();
        let handle = tokio::task::spawn_blocking(move || {
            herdr_mgr.ensure(&agent_name, launch_command.as_deref(), &cwd)
        });
        match handle.await {
            Ok(Ok(session)) => format!(
                "[Herdr agent '{}' ready in pane {} (cwd={}).]",
                session.agent_name, session.pane_id, session.cwd
            ),
            Ok(Err(e)) => format!("Herdr launch error: {e}"),
            Err(e) => format!("Herdr launch task error: {e}"),
        }
    }

    async fn status_herdr(&self) -> String {
        let herdr_mgr = match &self.herdr_manager {
            Some(m) => Arc::clone(m),
            None => return "Error: Herdr session manager not configured.".to_string(),
        };
        let agent_name = self.config.name.clone();
        let display_name = self.config.name.clone();
        let handle = tokio::task::spawn_blocking(move || herdr_mgr.status(&agent_name));
        match handle.await {
            Ok(Ok(status)) => format!("[Herdr agent '{}' is {}.]", display_name, status.as_str()),
            Ok(Err(e)) => format!("Herdr status error: {e}"),
            Err(e) => format!("Herdr status task error: {e}"),
        }
    }

    async fn cancel_herdr(&self) -> String {
        let herdr_mgr = match &self.herdr_manager {
            Some(m) => Arc::clone(m),
            None => return "Error: Herdr session manager not configured.".to_string(),
        };
        let agent_name = self.config.name.clone();
        let handle = tokio::task::spawn_blocking(move || herdr_mgr.cancel(&agent_name));
        match handle.await {
            Ok(Ok(())) => "[Herdr cancel sent (ctrl+c).]".to_string(),
            Ok(Err(e)) => format!("Herdr cancel error: {e}"),
            Err(e) => format!("Herdr cancel task error: {e}"),
        }
    }

    /// Mode-dispatching awaitable delegation (deep worker path, issue #236).
    ///
    /// Unlike `run()` (voice path: fire-and-forget + proactive result) this
    /// runs the delegation to completion and returns the final result, so
    /// the worker loop can keep reasoning over it.
    pub async fn run_await(&self, task: String, cancel: CancellationToken) -> String {
        // Wait for the specialist's turn without making cancellation wait for
        // the lock: a queued handoff aborts immediately when the parent task is
        // cancelled.
        let _guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return "[Tarea cancelada.]".to_string(),
            guard = self.delegation_lock.lock() => guard,
        };

        let delegation_id = Uuid::new_v4().to_string();
        if let Some(ctx) = &self.delegation {
            let new = NewDelegation::voice(
                delegation_id.clone(),
                self.config.name.clone(),
                self.delegation_kind(),
                ctx,
                task.clone(),
            )
            .nested();
            if let Err(e) = ctx.ledger.start_delegation(&new).await {
                return format!("Agent error: no se pudo registrar la delegación anidada: {e}");
            }
        }
        let result = match self.config.mode.as_str() {
            "remote" => self.run_remote_await(task, cancel).await,
            "acp" => {
                self.run_acp_await_with_id(task, cancel, delegation_id.clone())
                    .await
            }
            "visible" => self.run_visible_await(task, cancel).await,
            "herdr" => self.run_herdr_await(task, cancel).await,
            _ => self.run_cli_await(task, cancel).await,
        };
        self.persist_nested_outcome(&delegation_id, &result).await;
        result
    }
    /// OpenCode remote mode (voice path): fire-and-forget + proactive result.
    async fn run_remote_opencode(
        &self,
        transport: Arc<OpenCodeHttpTransport>,
        task: String,
    ) -> String {
        let delegation_id = Uuid::new_v4().to_string();
        if let Err(e) = self.start_top_level_delegation(&delegation_id, &task).await {
            return format!("Error: no se pudo registrar la delegación: {e}");
        }
        let query = build_agent_query(&task, &self.config.prompt);
        let proactive_tx = self.proactive_tx.clone();
        let agent_name = self.config.name.clone();
        let delegation = self.delegation.clone();
        let result_id = delegation_id.clone();

        tokio::spawn(async move {
            info!(target: "opencode", "RunAgentTool(remote): task started: {:?}", task);
            let result = opencode_prompt_core(
                transport,
                query,
                CancellationToken::new(),
                proactive_tx.clone(),
                agent_name,
            )
            .await;
            if !persist_terminal_for(delegation.as_ref(), &result_id, &result).await {
                return;
            }
            if proactive_tx
                .send(ProactiveEvent::AgentResult {
                    task,
                    result,
                    tool_call_id: None,
                    correlation_id: result_id,
                })
                .await
                .is_err()
            {
                warn!(
                    "RunAgentTool(remote): failed to deliver agent result: main loop channel closed"
                );
            }
        });

        format!(
            "[Tarea delegada al agente remoto ({delegation_id}). El resultado llegará en breve.]"
        )
    }

    /// Hermes remote mode (voice path): fire-and-forget + proactive result.
    /// Submits via the Hermes protocol (POST /v1/runs, per-run events,
    /// cancel via POST /v1/runs/{id}/stop).
    async fn run_remote_hermes(&self, transport: Arc<HttpAgentTransport>, task: String) -> String {
        let delegation_id = Uuid::new_v4().to_string();
        if let Err(e) = self.start_top_level_delegation(&delegation_id, &task).await {
            return format!("Error: no se pudo registrar la delegación: {e}");
        }
        let query = build_agent_query(&task, &self.config.prompt);
        let proactive_tx = self.proactive_tx.clone();
        let agent_name = self.config.name.clone();
        let delegation = self.delegation.clone();
        let result_id = delegation_id.clone();
        tokio::spawn(async move {
            info!(target: "hermes", "RunAgentTool(hermes): task started: {:?}", task);
            let result = hermes_prompt_core(
                transport,
                query,
                CancellationToken::new(),
                proactive_tx.clone(),
                agent_name,
            )
            .await;
            if !persist_terminal_for(delegation.as_ref(), &result_id, &result).await {
                return;
            }
            if proactive_tx
                .send(ProactiveEvent::AgentResult {
                    task,
                    result,
                    tool_call_id: None,
                    correlation_id: result_id,
                })
                .await
                .is_err()
            {
                warn!(
                    "RunAgentTool(hermes): failed to deliver agent result: main loop channel closed"
                );
            }
        });

        format!(
            "[Tarea delegada al agente remoto (Hermes, {delegation_id}). El resultado llegará en breve.]"
        )
    }

    /// Visible mode (voice path): fire-and-forget + proactive result.
    async fn run_visible(&self, task: String) -> String {
        let command = match &self.config.command {
            Some(c) => c.clone(),
            None => return "Error: Visible agent command not configured.".to_string(),
        };
        let visible_mgr = match &self.visible_manager {
            Some(m) => Arc::clone(m),
            None => return "Error: Visible session manager not configured.".to_string(),
        };
        let delegation_id = Uuid::new_v4().to_string();
        if let Err(e) = self.start_top_level_delegation(&delegation_id, &task).await {
            return format!("Error: no se pudo registrar la delegación: {e}");
        }
        let query = build_agent_query(&task, &self.config.prompt);
        let proactive_tx = self.proactive_tx.clone();
        let agent_name = self.config.name.clone();
        let session_dir = self.session_dir.clone();
        let delegation = self.delegation.clone();
        let result_id = delegation_id.clone();

        let handle = tokio::runtime::Handle::current();

        tokio::task::spawn_blocking(move || {
            info!(target: "agent", "RunAgentTool(visible): task started: {:?}", task);
            let result =
                visible_task_core(&visible_mgr, &agent_name, &command, &session_dir, &query);
            let persisted = handle.block_on(persist_terminal_for(
                delegation.as_ref(),
                &result_id,
                &result,
            ));
            if !persisted {
                return;
            }
            if handle
                .block_on(proactive_tx.send(ProactiveEvent::AgentResult {
                    task,
                    result,
                    tool_call_id: None,
                    correlation_id: result_id,
                }))
                .is_err()
            {
                warn!(
                    "RunAgentTool(visible): failed to deliver agent result: main loop channel closed"
                );
            }
        });

        format!(
            "[Tarea delegada al agente visible ({delegation_id}). El resultado llegará en breve.]"
        )
    }

    /// Herdr mode (voice path): fire-and-forget + proactive result.
    async fn run_herdr(&self, task: String) -> String {
        let herdr_mgr = match &self.herdr_manager {
            Some(m) => Arc::clone(m),
            None => return "Error: Herdr session manager not configured.".to_string(),
        };
        let delegation_id = Uuid::new_v4().to_string();
        if let Err(e) = self.start_top_level_delegation(&delegation_id, &task).await {
            return format!("Error: no se pudo registrar la delegación: {e}");
        }
        let agent_name = self.config.name.clone();
        let launch_command = self.config.command.clone();
        let cwd = self.herdr_cwd();
        let timeout = self.agent_timeout;
        let proactive_tx = self.proactive_tx.clone();
        let task_for_event = task.clone();
        let delegation = self.delegation.clone();
        let result_id = delegation_id.clone();

        tokio::spawn(async move {
            info!(target: "herdr", "RunAgentTool(herdr): task started: {:?}", task);
            let result = tokio::task::spawn_blocking(move || {
                herdr_task_core(
                    &herdr_mgr,
                    &agent_name,
                    launch_command.as_deref(),
                    &cwd,
                    &task,
                    timeout,
                )
            })
            .await
            .unwrap_or_else(|e| format!("Herdr task error: {e}"));
            if !persist_terminal_for(delegation.as_ref(), &result_id, &result).await {
                return;
            }

            if proactive_tx
                .send(ProactiveEvent::AgentResult {
                    task: task_for_event,
                    result,
                    tool_call_id: None,
                    correlation_id: result_id,
                })
                .await
                .is_err()
            {
                warn!(
                    "RunAgentTool(herdr): failed to deliver agent result: main loop channel closed"
                );
            }
        });

        format!(
            "[Tarea delegada al agente Herdr ({delegation_id}). El resultado llegará en breve.]"
        )
    }

    /// CLI mode: spawn agent as one-shot subprocess, deliver result proactively.
    async fn run_cli(&self, task: String) -> String {
        let command = match &self.config.command {
            Some(c) => c.clone(),
            None => return "Error: CLI agent command not configured.".to_string(),
        };
        let delegation_id = Uuid::new_v4().to_string();
        if let Err(e) = self.start_top_level_delegation(&delegation_id, &task).await {
            return format!("Error: no se pudo registrar la delegación: {e}");
        }
        let query = build_agent_query(&task, &self.config.prompt);
        let proactive_tx = self.proactive_tx.clone();
        let delegation = self.delegation.clone();
        let result_id = delegation_id.clone();

        tokio::spawn(async move {
            info!("RunAgentTool(cli): task started: {:?}", task);
            let result = call_agent(command, query).await;
            info!("RunAgentTool(cli): task complete ({} chars)", result.len());
            if !persist_terminal_for(delegation.as_ref(), &result_id, &result).await {
                return;
            }
            if proactive_tx
                .send(ProactiveEvent::AgentResult {
                    task,
                    result,
                    tool_call_id: None,
                    correlation_id: result_id,
                })
                .await
                .is_err()
            {
                warn!(
                    "RunAgentTool(cli): failed to deliver agent result: main loop channel closed"
                );
            }
        });

        format!("[Tarea delegada al agente ({delegation_id}). El resultado llegará en breve.]")
    }

    /// ACP mode: spawn a new ACP process per task, deliver result proactively.
    async fn run_acp(&self, task: String) -> String {
        let task_id = Uuid::new_v4().to_string();
        if let Err(e) = self.start_top_level_delegation(&task_id, &task).await {
            return format!("Error: no se pudo registrar la delegación: {e}");
        }
        let task_id_return = task_id.clone();
        info!(target: "agent", "RunAgentTool(acp): task started: {:?} (id={})", task, task_id);

        let config = self.config.clone();
        let session_mgr = self.session_manager.clone();
        let permission_gate = self.permission_gate.clone();
        let task_map = Arc::clone(&self.task_map);
        let proactive_tx = self.proactive_tx.clone();
        let delegation = self.delegation.clone();
        let task_c = task.clone();
        let task_id_c = task_id.clone();

        tokio::spawn(async move {
            let result = acp_task_core(
                config,
                session_mgr,
                permission_gate,
                Some(task_map),
                proactive_tx.clone(),
                task_id_c,
                delegation.clone(),
                task_c,
                CancellationToken::new(),
            )
            .await;
            if !persist_terminal_for(delegation.as_ref(), &task_id, &result).await {
                return;
            }
            if proactive_tx
                .send(ProactiveEvent::AgentResult {
                    task,
                    result,
                    tool_call_id: None,
                    correlation_id: task_id,
                })
                .await
                .is_err()
            {
                warn!(
                    "RunAgentTool(acp): failed to deliver agent result: main loop channel closed"
                );
            }
        });

        format!(
            "[Tarea ACP delegada al agente ({}). El resultado llegará en breve.]",
            task_id_return
        )
    }

    /// ACP mode, awaitable (deep worker path, issue #236): runs the same core
    /// but RETURNS the final result instead of announcing it proactively.
    pub async fn run_acp_await(&self, task: String, cancel: CancellationToken) -> String {
        let task_id = Uuid::new_v4().to_string();
        self.run_acp_await_with_id(task, cancel, task_id).await
    }

    async fn run_acp_await_with_id(
        &self,
        task: String,
        cancel: CancellationToken,
        task_id: String,
    ) -> String {
        info!(target: "agent", "RunAgentTool(acp/await): task started: {:?} (id={})", task, task_id);
        acp_task_core(
            self.config.clone(),
            self.session_manager.clone(),
            self.permission_gate.clone(),
            Some(Arc::clone(&self.task_map)),
            self.proactive_tx.clone(),
            task_id,
            self.delegation.clone(),
            task,
            cancel,
        )
        .await
    }
}

#[async_trait]
impl Tool for RunAgentTool {
    fn name(&self) -> &str {
        self.tool_name
            .get_or_init(|| Box::leak(format!("run_{}", self.config.name).into_boxed_str()))
    }

    fn is_background(&self) -> bool {
        true
    }

    fn description(&self) -> &str {
        &self.tool_description
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": &self.task_description
                }
            },
            "required": ["task"],
            "additionalProperties": false
        })
    }

    async fn run(&self, args: &str) -> String {
        let task = parse_task(args);
        info!(target: "agent", "run_agent({}) invoked: mode={} raw_args={:?} task={:?}", self.config.name, self.config.mode, args, task);
        if task.is_empty() {
            warn!(target: "agent", "run_agent called with empty task");
            return "Error: run_agent requires a task description.".to_string();
        }

        // Inline commands — no subprocess needed.
        let lower = task.trim().to_lowercase();
        if self.config.mode == "herdr" && (lower == "launch" || lower == "open") {
            return self.launch_herdr().await;
        }
        if lower.starts_with("cancel") {
            return if self.config.mode == "herdr" {
                self.cancel_herdr().await
            } else {
                self.cancel().await
            };
        }
        if lower.starts_with("status") {
            return if self.config.mode == "herdr" {
                self.status_herdr().await
            } else {
                self.status().await
            };
        }

        match self.config.mode.as_str() {
            "remote" => self.run_remote(task).await,
            "acp" => self.run_acp(task).await,
            "visible" => self.run_visible(task).await,
            "herdr" => self.run_herdr(task).await,
            _ => self.run_cli(task).await,
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// OpenCode remote core: session + SSE milestones + prompt submission.
///
/// Returns the final result; forwards milestones on `proactive_tx` (both the
/// voice path and the deep worker's nested path keep progress narration).
async fn opencode_prompt_core(
    transport: Arc<OpenCodeHttpTransport>,
    query: String,
    cancel: CancellationToken,
    proactive_tx: mpsc::Sender<ProactiveEvent>,
    agent_name: String,
) -> String {
    // Get or create session
    let session = match transport.get_or_create_session().await {
        Ok(s) => s,
        Err(e) => {
            warn!(target: "opencode", "Session creation failed: {e}");
            return format!("OpenCode session error: {e}");
        }
    };

    // ── Subscribe to SSE events for milestone narration ────────────────
    let (mut milestone_rx, sse_cancel) = transport.subscribe_events(&session.session_id);

    // ── Submit prompt (runs in parallel with SSE subscriber) ──────────
    // Use the task's own token. Calling transport.cancel() here cancelled the
    // shared root token and poisoned every later handoff on this transport.
    let submit_cancel = cancel.clone();
    let submit_handle = tokio::spawn({
        let transport = Arc::clone(&transport);
        let session_id = session.session_id.clone();
        let query = query.clone();
        async move {
            transport
                .submit_prompt(&session_id, &query, submit_cancel)
                .await
        }
    });

    // ── Forward milestones while prompt runs ──────────────────────────
    let milestone_tx = proactive_tx.clone();
    let milestone_task = tokio::spawn(async move {
        while let Some(ms) = milestone_rx.recv().await {
            let _ = milestone_tx
                .send(ProactiveEvent::AgentMilestone {
                    agent_name: agent_name.clone(),
                    milestone: ms.milestone,
                    correlation_id: ms.correlation_id,
                })
                .await;
        }
    });

    // ── Wait for prompt submission result ─────────────────────────────
    let result = match submit_handle.await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            warn!(target: "opencode", "Prompt submission failed: {e}");
            format!("OpenCode error: {e}")
        }
        Err(e) => {
            warn!(target: "opencode", "Prompt task panicked: {e}");
            format!("OpenCode internal error: {e}")
        }
    };

    // Cancel SSE subscriber and abort milestone forwarding
    sse_cancel.cancel();
    milestone_task.abort();

    info!(target: "opencode", "remote task complete ({} chars)", result.len());
    result
}

/// Hermes remote core: POST /v1/runs + per-run SSE milestones + cancel.
async fn hermes_prompt_core(
    transport: Arc<HttpAgentTransport>,
    query: String,
    cancel: CancellationToken,
    proactive_tx: mpsc::Sender<ProactiveEvent>,
    agent_name: String,
) -> String {
    // ── Submit prompt creates a new run ─────────────────────────────
    // As above: cancellation is per handoff, never a shared transport-wide
    // cancel that would also stop unrelated specialists/runs.
    let submit_cancel = cancel.clone();
    let submit_transport: Arc<HttpAgentTransport> = Arc::clone(&transport);

    let submit_handle = tokio::spawn(async move {
        // For Hermes we pass an empty session_id — the run is created
        // by submit_prompt using session_create_path (/v1/runs).
        submit_transport
            .submit_prompt("", &query, submit_cancel)
            .await
    });

    // ── Subscribe to SSE events once the run_id is available ─────────
    let event_transport: Arc<HttpAgentTransport> = Arc::clone(&transport);
    let event_agent_name = agent_name.clone();
    let event_proactive_tx = proactive_tx.clone();
    let event_task = tokio::spawn(async move {
        // Poll for the run_id to become available (Hermes creates it)
        let run_id = loop {
            if let Some(rid) = event_transport.get_last_run_id().await {
                break rid;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        };

        let (mut milestone_rx, cancel_token) = event_transport.subscribe_hermes_events(&run_id);

        while let Some(ms) = milestone_rx.recv().await {
            let _ = event_proactive_tx
                .send(ProactiveEvent::AgentMilestone {
                    agent_name: event_agent_name.clone(),
                    milestone: ms.milestone,
                    correlation_id: ms.correlation_id,
                })
                .await;
        }

        cancel_token.cancel();
    });

    // ── Wait for prompt submission result ─────────────────────────────
    let result = match submit_handle.await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            warn!(target: "hermes", "Hermes prompt submission failed: {e}");
            // Cancel the run if submission failed
            if let Some(run_id) = transport.get_last_run_id().await.as_deref() {
                let _ = transport.cancel_run(run_id).await;
            }
            format!("Hermes error: {e}")
        }
        Err(e) => {
            warn!(target: "hermes", "Hermes prompt task panicked: {e}");
            format!("Hermes internal error: {e}")
        }
    };

    // Cancel the event subscriber
    event_task.abort();

    info!(target: "hermes", "remote task complete ({} chars)", result.len());
    result
}

/// Visible (PTY) session core: send the query and poll until idle/timeout.
///
/// Synchronous by design (runs inside `spawn_blocking`); returns the
/// accumulated output. `cancel` is not supported by visible sessions —
/// the poll loop is bounded by its own idle/hard timeouts.
fn visible_task_core(
    visible_mgr: &Arc<VisibleSessionManager>,
    agent_name: &str,
    command: &str,
    session_dir: &str,
    query: &str,
) -> String {
    // Get or create visible session
    let session = match visible_mgr.get_or_create(agent_name, command, session_dir) {
        Ok(s) => s,
        Err(e) => {
            warn!(target: "agent", "Failed to create visible session: {e}");
            return format!("Visible session error: {e}");
        }
    };

    // Send the query
    if let Err(e) = session.send(query) {
        warn!(target: "agent", "Failed to send to visible agent: {e}");
        return format!("Visible agent send error: {e}");
    }

    // Poll for output with timeout
    let max_idle = std::time::Duration::from_secs(5); // 5s idle -> consider done
    let hard_timeout = std::time::Duration::from_secs(300); // 5min max
    let poll_interval = std::time::Duration::from_millis(200);
    let start = std::time::Instant::now();
    let mut last_output = std::time::Instant::now();
    let mut accumulated = String::new();

    loop {
        // Check hard timeout
        if start.elapsed() > hard_timeout {
            info!(target: "agent", "RunAgentTool(visible): hard timeout reached");
            break;
        }

        // Poll for new output
        if let Some(lines) = session.receive()
            && !lines.is_empty()
        {
            accumulated.push_str(&lines);
            accumulated.push('\n');
            last_output = std::time::Instant::now();
        }

        // Check if agent has gone idle (no output for 5s + process may have exited)
        if last_output.elapsed() > max_idle {
            // Give one more brief chance and break
            std::thread::sleep(poll_interval);
            if let Some(lines) = session.receive()
                && !lines.is_empty()
            {
                accumulated.push_str(&lines);
                accumulated.push('\n');
            }
            info!(target: "agent", "RunAgentTool(visible): idle timeout — accumulated {} chars", accumulated.len());
            break;
        }

        std::thread::sleep(poll_interval);
    }

    let result = if accumulated.is_empty() {
        accumulated
    } else {
        accumulated.trim().to_string()
    };

    info!(target: "agent", "RunAgentTool(visible): task complete ({} chars)", result.len());
    result
}

/// Herdr prompt core: ensure the pane, submit, wait and collect the delta.
///
/// The task is sent verbatim. Unlike one-shot agents, a persistent TUI agent
/// already owns its system prompt, so injecting `AgentConfig.prompt` on every
/// turn would duplicate instructions and pollute the session.
fn herdr_task_core(
    herdr_mgr: &Arc<HerdrSessionManager>,
    agent_name: &str,
    launch_command: Option<&str>,
    cwd: &str,
    task: &str,
    timeout: std::time::Duration,
) -> String {
    let session = match herdr_mgr.ensure(agent_name, launch_command, cwd) {
        Ok(session) => session,
        Err(e) => return format!("Herdr session error: {e}"),
    };

    match herdr_mgr.prompt(&session.agent_name, task, timeout) {
        HerdrPromptResult::Completed { text } => {
            if text.is_empty() {
                "Herdr agent completed with no output.".to_string()
            } else {
                text
            }
        }
        HerdrPromptResult::Blocked { text } => {
            format!("[Herdr agent is waiting for approval. Last output:\n{text}]")
        }
        HerdrPromptResult::Busy { status, text } => format!(
            "[Herdr agent is {}; no prompt was sent. Last output:\n{text}]",
            status.as_str()
        ),
        HerdrPromptResult::Unknown { text } => format!(
            "[Herdr cannot classify the agent state; no prompt was sent. Last output:\n{text}]"
        ),
        HerdrPromptResult::Timeout { text, uncertain } => {
            let suffix = if uncertain {
                " (submission may not have been delivered; do not retry blindly)"
            } else {
                ""
            };
            format!("[Herdr agent did not settle within the timeout{suffix}. Last output:\n{text}]")
        }
        HerdrPromptResult::Error(e) => format!("Herdr error: {e}"),
    }
}

// ── ACP recovery (issue #8) ───────────────────────────────────────────────────

/// Reattach to a previous-owner ACP request and start collecting its original
/// terminal response through the shared collector. Never sends `session/new`,
/// `session/load`, or another `session/prompt`.
///
/// Only the initialize/resume handshake is bounded by `timeout`. The original
/// prompt may legitimately run for minutes (or wait for a permission), so the
/// collection is spawned as a normal task that keeps the session `Busy` and
/// pushes its result through the regular `ProactiveEvent::AgentResult` path.
/// The ledger stays `Recovering` until that collector persists a terminal
/// outcome.
#[allow(clippy::too_many_arguments)]
pub async fn recover_acp_delegation(
    config: AgentConfig,
    manager: Arc<AcpSessionManager>,
    record: &seneschal_common::db::DelegationRecord,
    timeout: std::time::Duration,
    proactive_tx: mpsc::Sender<ProactiveEvent>,
    permission_gate: Option<Arc<PermissionGate>>,
    task_map: Option<Arc<DashMap<String, ActiveTask>>>,
    ledger: Option<seneschal_common::db::Database>,
) -> RecoveryProbe {
    use seneschal_common::acp_writer::AcpResumeError;

    let Some(external_session) = record.external_session_id.as_deref() else {
        return RecoveryProbe::Unsupported {
            reason: "ACP recovery: missing external session id".to_string(),
        };
    };
    let Some(request_id) = record
        .external_request_id
        .as_deref()
        .and_then(|raw| raw.parse::<u64>().ok())
    else {
        return RecoveryProbe::Unsupported {
            reason: "ACP recovery: missing or invalid original prompt request id".to_string(),
        };
    };

    let entry = match tokio::time::timeout(
        timeout,
        manager.resume_session(&config, external_session, &record.working_directory),
    )
    .await
    {
        Err(_) => {
            return RecoveryProbe::Unsupported {
                reason: format!(
                    "ACP recovery timed out after {}s during initialize/resume",
                    timeout.as_secs()
                ),
            };
        }
        Ok(Ok(entry)) => entry,
        Ok(Err(e)) => {
            if let Some(resume) = e.downcast_ref::<AcpResumeError>() {
                return if resume.unknown_session {
                    RecoveryProbe::UnknownSession {
                        error: resume.message.clone(),
                    }
                } else {
                    RecoveryProbe::Unsupported {
                        reason: resume.message.clone(),
                    }
                };
            }
            return RecoveryProbe::Unsupported {
                reason: format!("ACP resume failed: {e}"),
            };
        }
    };

    // The recovered session is actively collecting the original request. Mark
    // it busy before spawning so prewarm/keep-alive refuse it (finding: warm-up
    // traffic must never enter the recovered prompt's collector).
    manager.mark_session_busy(&config.name);
    manager.add_task(&config.name, &record.delegation_id);

    let task_id = record.delegation_id.clone();
    let objective = record.objective.clone();
    let agent_name = config.name.clone();
    let entry_for_collect = entry.clone();
    let manager_for_collect = Arc::clone(&manager);
    let ledger_for_collect = ledger;
    let session_event_tx = manager.event_sender();
    let cancel = CancellationToken::new();

    // Register the recovered task in the live status/cancel map *before*
    // handing ownership to the detached collector, so `status`/`cancel` see
    // it as soon as recovery reports it in progress (issue #8 review).
    if let Some(map) = &task_map {
        map.insert(
            task_id.clone(),
            ActiveTask {
                task_id: task_id.clone(),
                agent_name: agent_name.clone(),
                session_id: entry.session_id.clone(),
                prompt_request_id: request_id,
                task_text: objective.clone(),
                state: TaskState::Running,
                created_at: std::time::Instant::now(),
                last_progress: None,
                accumulated_text: String::new(),
                cancel_handle: cancel.clone(),
            },
        );
    }
    let task_map_for_collect = task_map;

    // Detached collection: this is the same collector the live ACP path uses,
    // with the real proactive channel, permission gate, shared writer and
    // session events. It owns the terminal ledger transition.
    let (ready_tx, ready_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        // Acquire receiver ownership before returning from recovery (signalled
        // through `ready_tx`). A concurrent delegation blocks on its own
        // receiver acquisition before it can send a prompt, so its responses
        // can never be discarded or merged into the recovered result.
        let mut rx = entry_for_collect.inbound_rx.lock().await;
        let pending = {
            let mut buffer = entry_for_collect.pending_inbound.lock().await;
            buffer.drain(..).collect::<VecDeque<_>>()
        };
        let _ = ready_tx.send(());

        let outcome = collect_acp_response_outcome(
            Some(Arc::clone(&entry_for_collect.writer)),
            &mut rx,
            proactive_tx.clone(),
            entry_for_collect.session_id.clone(),
            request_id,
            cancel,
            task_id.clone(),
            agent_name.clone(),
            session_event_tx,
            Some(Arc::clone(&manager_for_collect)),
            pending,
        )
        .await;
        drop(rx);

        // Same end-of-task cleanup as the normal ACP path.
        if let Some(gate) = &permission_gate {
            let cancelled = gate.cancel_scope(&task_id);
            if cancelled > 0 {
                info!(
                    target: "acp",
                    "Cancelled {cancelled} dangling permission(s) at end of recovered task={task_id}",
                );
            }
        }
        manager_for_collect.remove_task(&agent_name, &task_id);
        if !manager_for_collect.has_tasks(&agent_name) {
            manager_for_collect.mark_session_idle(&agent_name);
        }
        if let Some(map) = &task_map_for_collect {
            map.remove(&task_id);
        }

        let cancelled =
            outcome.explicitly_cancelled || outcome.stop_reason.as_deref() == Some("cancelled");
        let result = if cancelled {
            "[Tarea cancelada.]".to_string()
        } else if outcome.transport_lost {
            "ACP error: transport closed before terminal response".to_string()
        } else {
            outcome.text
        };

        let accepted = match ledger_for_collect {
            None => true,
            Some(ledger) => {
                let persisted = if cancelled {
                    match ledger
                        .cancel_delegation(&task_id, "ACP original request was cancelled")
                        .await
                    {
                        Ok(true) => Ok(true),
                        Ok(false) => match ledger.get_delegation(&task_id).await {
                            Ok(Some(row))
                                if row.status
                                    == seneschal_common::db::DelegationStatus::Cancelled =>
                            {
                                Ok(true)
                            }
                            Ok(_) => Ok(false),
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e),
                    }
                } else if outcome.transport_lost {
                    // Outcome unknown: never announce a manufactured result.
                    manager_for_collect.close_session(&entry_for_collect.session_id);
                    ledger.fail_delegation(&task_id, &result, None).await
                } else if is_agent_error_result(&result) {
                    ledger
                        .fail_delegation(&task_id, &result, Some(&result))
                        .await
                } else {
                    ledger.complete_delegation(&task_id, &result).await
                };
                match persisted {
                    Ok(true) => match ledger.claim_terminal_event(&task_id).await {
                        Ok(claimed) => claimed,
                        Err(e) => {
                            warn!(
                                target: "delegation",
                                "failed to claim terminal event for recovered ACP task {task_id}: {e}"
                            );
                            false
                        }
                    },
                    Ok(false) => false,
                    Err(e) => {
                        warn!(
                            target: "delegation",
                            "failed to persist recovered ACP outcome for {task_id}: {e}"
                        );
                        false
                    }
                }
            }
        };

        if !accepted {
            info!(
                target: "delegation",
                "recovered ACP request {task_id} produced no new terminal outcome; not announcing"
            );
            return;
        }

        if proactive_tx
            .send(ProactiveEvent::AgentResult {
                task: objective,
                result,
                tool_call_id: None,
                correlation_id: task_id,
            })
            .await
            .is_err()
        {
            warn!(
                target: "delegation",
                "recovered ACP result could not be delivered: main loop channel closed"
            );
        }
    });

    // Do not return `Reattached` until the collector owns the receiver; this
    // closes the handoff gap that let another prompt race the recovered one.
    let _ = ready_rx.await;

    RecoveryProbe::Reattached
}

/// Production recovery backend over the configured ACP agents.
pub struct AcpRecoveryBackend {
    manager: Arc<AcpSessionManager>,
    configs: std::collections::HashMap<String, AgentConfig>,
    timeout: std::time::Duration,
    proactive_tx: mpsc::Sender<ProactiveEvent>,
    permission_gate: Option<Arc<PermissionGate>>,
    task_maps: std::collections::HashMap<String, Arc<DashMap<String, ActiveTask>>>,
    ledger: Option<seneschal_common::db::Database>,
}

impl AcpRecoveryBackend {
    pub fn new(
        manager: Arc<AcpSessionManager>,
        configs: impl IntoIterator<Item = AgentConfig>,
        proactive_tx: mpsc::Sender<ProactiveEvent>,
    ) -> Self {
        Self {
            manager,
            configs: configs.into_iter().map(|c| (c.name.clone(), c)).collect(),
            timeout: crate::delegation_recovery::DEFAULT_RECOVERY_TIMEOUT,
            proactive_tx,
            permission_gate: None,
            task_maps: std::collections::HashMap::new(),
            ledger: None,
        }
    }

    pub fn with_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_permission_gate(mut self, gate: Arc<PermissionGate>) -> Self {
        self.permission_gate = Some(gate);
        self
    }

    pub fn with_task_maps(
        mut self,
        task_maps: std::collections::HashMap<String, Arc<DashMap<String, ActiveTask>>>,
    ) -> Self {
        self.task_maps = task_maps;
        self
    }

    pub fn with_ledger(mut self, ledger: seneschal_common::db::Database) -> Self {
        self.ledger = Some(ledger);
        self
    }
}

#[async_trait]
impl crate::delegation_recovery::RecoveryBackend for AcpRecoveryBackend {
    async fn recover(
        &self,
        record: &seneschal_common::db::DelegationRecord,
    ) -> crate::delegation_recovery::RecoveryProbe {
        let Some(config) = self.configs.get(&record.backend) else {
            return crate::delegation_recovery::RecoveryProbe::Unsupported {
                reason: format!(
                    "ACP recovery: backend '{}' is no longer configured",
                    record.backend
                ),
            };
        };
        recover_acp_delegation(
            config.clone(),
            Arc::clone(&self.manager),
            record,
            self.timeout,
            self.proactive_tx.clone(),
            self.permission_gate.clone(),
            self.task_maps.get(&record.backend).cloned(),
            self.ledger.clone(),
        )
        .await
    }
}

/// Build the prompt sent to the agent.
/// Prepends the agent's own prompt (role, capabilities, style) when available
/// so the agent knows how to behave, followed by the delegated task.
fn build_agent_query(task: &str, prompt: &str) -> String {
    let mut parts = Vec::new();
    if !prompt.is_empty() {
        parts.push(format!("[Prompt del agente]: {prompt}"));
    }
    parts.push(format!("[Tarea delegada]: {task}"));
    parts.join("\n\n")
}

fn parse_task(args: &str) -> String {
    serde_json::from_str::<serde_json::Value>(args)
        .ok()
        .and_then(|v| v["task"].as_str().map(String::from))
        .unwrap_or_else(|| args.to_string())
}

/// Stable classification shared by ledger persistence and the main loop.
/// Structured outcomes are preferred where available; this is the edge
/// conversion for subprocess/transport errors that only exist as text.
pub fn is_agent_error_result(result: &str) -> bool {
    const ERROR_PREFIXES: &[&str] = &[
        "ACP error:",
        "ACP spawn error:",
        "ACP init error:",
        "ACP send error:",
        "ACP persistence error:",
        "ACP session error:",
        "Agent error:",
        "Deep worker error:",
        "Deep worker timeout",
        "Hermes error:",
        "Hermes internal error:",
        "Herdr error:",
        "Herdr task error:",
        "Herdr session error:",
        "Visible session error:",
        "Visible agent send error:",
        "OpenCode session error:",
        "OpenCode error:",
        "OpenCode internal error:",
    ];
    ERROR_PREFIXES
        .iter()
        .any(|prefix| result.starts_with(prefix))
}
// ── AcpWriter (moved to seneschal-common, re-exported for compat) ──────────
pub use seneschal_common::acp_writer::AcpWriter;
pub use seneschal_common::acp_writer::JsonRpcMessage;

// ── ActiveAcpTask ─────────────────────────────────────────────────────────────

/// Tracks a single in-flight ACP task.
pub struct ActiveAcpTask {
    #[allow(dead_code)]
    pub session_id: String,
    /// The JSON-RPC request id for the prompt, used for cancellation.
    pub prompt_request_id: u64,
    /// Sending on this channel cancels the task's collect loop.
    pub cancel_tx: oneshot::Sender<()>,
}

// ── Per-task ACP runtime types ────────────────────────────────────────────────

/// Lifecycle state of a delegated agent task.
#[derive(Debug, Clone, PartialEq)]
pub enum TaskState {
    Running,
    AwaitingUserInput,
    Completed,
    Cancelled,
    Failed,
}

/// Full state for a single delegated task. Each task owns its own ACP process.
#[derive(Debug)]
pub struct ActiveTask {
    pub task_id: String,
    pub agent_name: String,
    pub session_id: String,
    pub prompt_request_id: u64,
    pub task_text: String,
    pub state: TaskState,
    pub created_at: std::time::Instant,
    pub last_progress: Option<String>,
    pub accumulated_text: String,
    /// Cancels the task's collect loop (inline `cancel` command, deep
    /// worker barge-in/timeout — issue #236).
    pub cancel_handle: CancellationToken,
}

/// Handle returned to the caller when a task is spawned.
/// Gives the caller access to the task's ACP writer, message receiver, and cancel channel.
pub struct AgentTaskHandle {
    pub task_id: String,
    pub writer: AcpWriter,
    pub rx: mpsc::Receiver<JsonRpcMessage>,
    pub session_id: String,
    pub prompt_request_id: u64,
    pub state: Arc<std::sync::atomic::AtomicU8>,
    pub cancel_handle: oneshot::Sender<()>,
    pub created_at: std::time::Instant,
}

impl std::fmt::Debug for AgentTaskHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentTaskHandle")
            .field("task_id", &self.task_id)
            .field("session_id", &self.session_id)
            .field("prompt_request_id", &self.prompt_request_id)
            .finish_non_exhaustive()
    }
}

/// Entry for an agent-initiated interaction that requires user input.
/// Prefer [`seneschal_common::PermissionGate`] for new code; this type remains
/// for any external callers that still build a local FIFO.
#[derive(Debug)]
pub struct PendingInteractionEntry {
    pub task_id: String,
    pub agent_name: String,
    pub server_request_id: u64,
    pub question: String,
    pub options: Vec<seneschal_common::PermissionOptionWire>,
    pub response_tx: tokio::sync::oneshot::Sender<String>,
}

// ── collect_acp_response ──────────────────────────────────────────────────────

/// Drive one ACP delegation to completion and return its result.
///
/// Shared by the voice path (`run_acp` spawns it and announces the result
/// proactively) and the deep worker path (`run_acp_await` awaits it, issue
/// #236). Handles the persistent/ad-hoc session, prewarm drain, prompt send,
/// permission gate cleanup and session bookkeeping on every exit path.
#[allow(clippy::too_many_arguments)]
async fn acp_task_core(
    config: AgentConfig,
    session_mgr: Option<Arc<AcpSessionManager>>,
    permission_gate: Option<Arc<PermissionGate>>,
    task_map: Option<Arc<DashMap<String, ActiveTask>>>,
    proactive_tx: mpsc::Sender<ProactiveEvent>,
    task_id: String,
    delegation: Option<DelegationContext>,
    task: String,
    cancel: CancellationToken,
) -> String {
    let query = build_agent_query(&task, &config.prompt);
    let acp_command = config.acp_command.clone();
    let agent_name = config.name.clone();

    let writer_arc: Arc<Mutex<AcpWriter>>;
    let inbound_rx: Arc<Mutex<mpsc::Receiver<JsonRpcMessage>>>;
    let session_id: String;
    let session_event_tx: Option<SessionEventTx> =
        session_mgr.as_ref().and_then(|m| m.event_sender());
    let owned_process = if let Some(ref mgr) = session_mgr {
        let sess = match mgr.get_or_create_session(&config).await {
            Ok(e) => e,
            Err(e) => return format!("ACP session error: {e}"),
        };
        writer_arc = sess.writer;
        inbound_rx = sess.inbound_rx;
        session_id = sess.session_id;
        mgr.mark_session_busy(&agent_name);
        mgr.add_task(&agent_name, &task_id);
        false
    } else {
        let (mut writer, mut rx) = match AcpWriter::spawn(&acp_command).await {
            Ok(pair) => pair,
            Err(e) => return format!("ACP spawn error: {e}"),
        };

        let cwd = std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let sid = match writer.initialize(&mut rx, &cwd).await {
            Ok(sid) => sid,
            Err(e) => {
                let _ = writer.kill().await;
                return format!("ACP init error: {e}");
            }
        };
        writer_arc = Arc::new(Mutex::new(writer));
        inbound_rx = Arc::new(Mutex::new(rx));
        session_id = sid;
        true
    };

    // Persist the external session id as soon as it is known, before the
    // prompt write. A crash after this point is recoverable as an ACP row.
    if let Some(ctx) = &delegation
        && let Err(e) = ctx
            .ledger
            .attach_external_ids(&task_id, Some(&session_id), None)
            .await
    {
        warn!(target: "agent", "failed to persist ACP session id for {task_id}: {e}");
        return format!("ACP persistence error: {e}");
    }

    // ── Announce the task to the UI (task-level identity) ───────────
    if let Some(tx) = &session_event_tx {
        let _ = tx.try_send(SessionEvent::TaskStarted {
            agent_name: agent_name.clone(),
            session_id: session_id.clone(),
            task_id: task_id.clone(),
            task_text: task.clone(),
        });
    }

    let latency_start = std::time::Instant::now();

    // ── Drain any pending warm-up response before the real prompt ─────
    // The startup warm-up prompt (`prewarm_agent`) does not block on its
    // own reply; if it is still buffered when the first task runs, those
    // `agent_message_chunk` notifications (which carry no request id)
    // would be appended to this task's accumulated result. Wait for and
    // discard that response first (bounded by PREWARM_DRAIN_TIMEOUT_SECS).
    if let Some(ref mgr) = session_mgr {
        let drain_timeout = std::time::Duration::from_secs(PREWARM_DRAIN_TIMEOUT_SECS);
        mgr.drain_pending_prewarm(&agent_name, drain_timeout).await;
    }

    // ── Acquire receiver ownership before sending any prompt ───────────
    // A recovered collector may own the same session; a second delegation
    // must not write its prompt before owning the inbound receiver or its
    // response could be consumed/discarded by the collector (issue #8 review).
    let mut rx_guard = inbound_rx.lock().await;

    // ── Reserve and persist the prompt request id, then write the prompt ──
    // A crash at any gap leaves the row without a complete request identity,
    // which recovery maps to `Interrupted`; the objective is never replayed.
    let prompt_request_id = {
        let mut w = writer_arc.lock().await;
        let request_id = w.reserve_request_id();
        if let Some(ctx) = &delegation
            && let Err(e) = ctx
                .ledger
                .attach_external_ids(&task_id, None, Some(&request_id.to_string()))
                .await
        {
            if let Some(ref mgr) = session_mgr {
                mgr.mark_session_error(&agent_name);
                mgr.remove_task(&agent_name, &task_id);
            }
            return format!("ACP persistence error: {e}");
        }
        if let Err(e) = w.send_prompt_with_id(request_id, &session_id, &query).await {
            if let Some(ref mgr) = session_mgr {
                mgr.mark_session_error(&agent_name);
                mgr.remove_task(&agent_name, &task_id);
            }
            let _ = w.kill().await;
            return format!("ACP send error: {e}");
        }
        request_id
    };

    if let Some(ref tx) = session_event_tx {
        let preview = if task.chars().count() > 200 {
            let t: String = task.chars().take(200).collect();
            format!("{t}…")
        } else {
            task.clone()
        };
        let _ = tx.try_send(SessionEvent::UserMessage {
            agent_name: agent_name.clone(),
            session_id: session_id.clone(),
            text: preview,
            correlation_id: task_id.clone(),
        });
    }

    // ── Register active task in task_map ─────────────────────────────
    if let Some(task_map) = &task_map {
        let active = ActiveTask {
            task_id: task_id.clone(),
            agent_name: agent_name.clone(),
            session_id: session_id.to_string(),
            prompt_request_id,
            task_text: task.clone(),
            state: TaskState::Running,
            created_at: std::time::Instant::now(),
            last_progress: None,
            accumulated_text: String::new(),
            cancel_handle: cancel.clone(),
        };
        task_map.insert(task_id.clone(), active);
    }

    // ── Collect responses ─────────────────────────────────────────────
    let outcome = collect_acp_response_outcome(
        Some(Arc::clone(&writer_arc)),
        &mut rx_guard,
        proactive_tx,
        session_id.clone(),
        prompt_request_id,
        cancel,
        task_id.clone(),
        agent_name.clone(),
        session_event_tx.clone(),
        session_mgr.clone(),
        VecDeque::new(),
    )
    .await;
    let result =
        if outcome.explicitly_cancelled || outcome.stop_reason.as_deref() == Some("cancelled") {
            "[Tarea cancelada.]".to_string()
        } else if outcome.transport_lost {
            "ACP error: transport closed before terminal response".to_string()
        } else {
            outcome.text
        };
    let latency_ms = latency_start.elapsed().as_millis();
    info!(target: "acp", latency_ms, task_id, "ACP round-trip complete");
    drop(rx_guard);

    // ── Cancel any dangling permission slots for this task's scope ──
    // Issued at the end of the ACP prompt so a finishing turn never
    // leaves permissions hanging past the turn boundary (issue #167).
    // Any permission that was already answered (normal or HTTP) is
    // no longer in the gate, so cancel_scope is a no-op for those.
    if let Some(gate) = &permission_gate {
        let cancelled = gate.cancel_scope(&task_id);
        if cancelled > 0 {
            info!(
                target: "acp",
                "Cancelled {cancelled} dangling permission(s) at end of task={task_id}",
            );
        }
    }

    // ── Cleanup ──────────────────────────────────────────────────────
    if let Some(ref mgr) = session_mgr {
        mgr.remove_task(&agent_name, &task_id);
        if result.starts_with("ACP error:") || result.starts_with("ACP send error:") {
            mgr.mark_session_error(&agent_name);
        } else if owned_process {
            mgr.mark_session_done(&agent_name);
        } else if !mgr.has_tasks(&agent_name) {
            mgr.mark_session_idle(&agent_name);
        }
    }

    if owned_process {
        {
            let mut w = writer_arc.lock().await;
            let _ = w.kill().await;
        }
    }

    if let Some(ref task_map) = task_map {
        if let Some(mut entry) = task_map.get_mut(&task_id) {
            entry.state = TaskState::Completed;
        }
        task_map.remove(&task_id);
    }

    info!(target: "acp", "Agent task complete [{}] — result ready ({} chars)", task_id, result.len());
    result
}

/// Structured terminal result of one ACP prompt collection.
///
/// Text alone is ambiguous: `"[Tarea cancelada.]"` is produced both by an
/// explicit `session/cancel` and by transport loss, and a `stopReason`
/// of `cancelled` is otherwise lost. Recovery persists an honest state from
/// these fields instead of inferring from prefixes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AcpCollectOutcome {
    text: String,
    stop_reason: Option<String>,
    /// Our cancellation token fired (user/deep-worker cancellation).
    explicitly_cancelled: bool,
    /// The ACP transport closed before the original terminal response.
    transport_lost: bool,
}

impl AcpCollectOutcome {
    fn resumed(text: String, stop_reason: Option<String>) -> Self {
        Self {
            text,
            stop_reason,
            explicitly_cancelled: false,
            transport_lost: false,
        }
    }
}

/// Drive the ACP inbound message loop for one task.
///
/// Handles streaming session/update notifications, permission requests, and
/// cancellation. Returns the accumulated text result or an error/cancel string.
#[allow(clippy::too_many_arguments)]
async fn collect_acp_response_outcome(
    acp_writer: Option<Arc<Mutex<AcpWriter>>>,
    inbound_rx: &mut mpsc::Receiver<JsonRpcMessage>,
    proactive_tx: mpsc::Sender<ProactiveEvent>,
    session_id: String,
    prompt_request_id: u64,
    cancel: CancellationToken,
    task_id: String,
    agent_name: String,
    session_event_tx: Option<SessionEventTx>,
    session_mgr: Option<Arc<AcpSessionManager>>,
    mut pending: VecDeque<JsonRpcMessage>,
) -> AcpCollectOutcome {
    let emit_log = |tx: &Option<SessionEventTx>, text: String| {
        if let Some(tx) = tx {
            let _ = tx.try_send(SessionEvent::AgentMessage {
                agent_name: agent_name.clone(),
                session_id: session_id.clone(),
                text,
                correlation_id: task_id.clone(),
            });
        }
    };
    let mut accumulated_text = String::new();
    let mut progress: Vec<String> = Vec::new();

    loop {
        // Replay messages that raced the session/resume handshake before
        // reading live traffic. They belong to the original prompt and must
        // not be dropped.
        let maybe_msg = if let Some(msg) = pending.pop_front() {
            Some(msg)
        } else {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                msg = inbound_rx.recv() => msg,
            }
        };

        match maybe_msg {
            None => {
                let explicitly_cancelled = cancel.is_cancelled();
                // Cancel fired or channel closed — notify the agent only when
                // we still have a writer.
                if let Some(writer) = acp_writer.as_ref() {
                    let mut guard = writer.lock().await;
                    let _ = guard.send_cancel(prompt_request_id).await;
                }
                return AcpCollectOutcome {
                    text: "[Tarea cancelada.]".to_string(),
                    stop_reason: None,
                    explicitly_cancelled,
                    transport_lost: !explicitly_cancelled,
                };
            }
            // ── Response to our prompt request → task complete ─────────────
            Some(JsonRpcMessage::Response { id, result, error }) if id == prompt_request_id => {
                if let Some(err) = error {
                    return AcpCollectOutcome {
                        text: format!("ACP error: {}", err),
                        stop_reason: None,
                        explicitly_cancelled: false,
                        transport_lost: false,
                    };
                }
                let stop_reason = result
                    .as_ref()
                    .and_then(|r| r["stopReason"].as_str())
                    .unwrap_or("unknown")
                    .to_string();
                debug!(target: "acp", "Prompt complete, stopReason={}", stop_reason);

                let text = if accumulated_text.is_empty() && !progress.is_empty() {
                    format!("[Progreso: {}]", progress.join("; "))
                } else if !accumulated_text.is_empty() && !progress.is_empty() {
                    format!(
                        "{}\n\n[Progreso: {}]",
                        accumulated_text.trim(),
                        progress.join("; ")
                    )
                } else if accumulated_text.is_empty() {
                    format!("[Agente terminó con stopReason={stop_reason}]")
                } else {
                    accumulated_text.trim().to_string()
                };
                return AcpCollectOutcome::resumed(text, Some(stop_reason));
            }
            // ── session/update notification → streaming content ───────────
            Some(JsonRpcMessage::Notification { method, params }) if method == "session/update" => {
                let params = params.unwrap_or_default();
                let update = &params["update"];
                let session_update = update["sessionUpdate"].as_str().unwrap_or("");

                match session_update {
                    "agent_message_chunk" => {
                        if let Some(text) = update["content"]["text"].as_str() {
                            accumulated_text.push_str(text);
                            debug!(target: "acp", "Agent chunk: {}", text);
                            emit_log(&session_event_tx, text.to_string());
                        }
                    }
                    "agent_thought_chunk" => {
                        if let Some(text) = update["content"]["text"].as_str() {
                            debug!(target: "acp", "Thought: {}", text);
                            emit_log(&session_event_tx, format!("thinking: {text}"));
                        }
                    }
                    "tool_call" => {
                        let tool_name = update["name"].as_str().unwrap_or("unknown");
                        info!(target: "acp", "Tool start: {}", tool_name);
                        progress.push(format!("usando {tool_name}"));
                        if let Some(ref tx) = session_event_tx {
                            let _ = tx.try_send(SessionEvent::ToolCall {
                                agent_name: agent_name.clone(),
                                session_id: session_id.clone(),
                                tool_name: tool_name.to_string(),
                                task_id: task_id.clone(),
                                correlation_id: task_id.clone(),
                            });
                        }
                    }
                    "tool_call_update" => {
                        let tool_name = update["name"].as_str().unwrap_or("unknown");
                        let status = update["status"].as_str().unwrap_or("");
                        debug!(target: "acp", "Tool update: {}", tool_name);
                        if let Some(ref tx) = session_event_tx {
                            let _ = tx.try_send(SessionEvent::ToolResult {
                                agent_name: agent_name.clone(),
                                session_id: session_id.clone(),
                                tool_name: tool_name.to_string(),
                                task_id: task_id.clone(),
                                result: status.to_string(),
                                correlation_id: task_id.clone(),
                            });
                        }
                    }
                    other => {
                        debug!(target: "acp", "Ignored session update: {}", other);
                    }
                }
            }
            // ── session/request_permission request → auto-allow or ask user ─
            Some(JsonRpcMessage::Request { id, method, params })
                if method == "session/request_permission" =>
            {
                let params = params.unwrap_or_default();

                // Structured ACP options (optionId + label + kind) for Control / voice.
                let options =
                    seneschal_common::permission_options_from_acp_json(&params["options"]);

                // Build a description from the toolCall info
                let tool_call = &params["toolCall"];
                let tool_name = tool_call["name"].as_str().unwrap_or("acción desconocida");
                let description = if let Some(input) = tool_call["input"].as_str() {
                    let truncated = seneschal_core::pipeline::truncate_chars(input, 200);
                    format!("{tool_name}: {truncated}")
                } else {
                    tool_name.to_string()
                };

                if let Some(ref mgr) = session_mgr {
                    mgr.mark_session_needs_input(&agent_name);
                }
                emit_log(&session_event_tx, format!("? ¿permiso: {description}?"));

                let (resp_tx, resp_rx) = oneshot::channel::<String>();
                let _ = proactive_tx
                    .send(ProactiveEvent::AgentQuestion {
                        task_id: task_id.clone(),
                        agent_name: agent_name.clone(),
                        question: description,
                        options,
                        response_tx: resp_tx,
                    })
                    .await;

                let outcome_option_id =
                    match tokio::time::timeout(std::time::Duration::from_secs(60), resp_rx).await {
                        Ok(Ok(ans)) => ans,
                        _ => {
                            warn!(target: "acp", "Permission timeout — defaulting to cancelled");
                            String::new() // will send cancelled outcome
                        }
                    };

                if let Some(ref mgr) = session_mgr {
                    mgr.mark_session_busy(&agent_name);
                }

                // Build the response: AllowedOutcome or DeniedOutcome
                let result = if outcome_option_id.is_empty() || outcome_option_id == "cancelled" {
                    serde_json::json!({"outcome": "cancelled"})
                } else {
                    serde_json::json!({"outcome": "selected", "optionId": outcome_option_id})
                };

                if let Some(writer) = acp_writer.as_ref() {
                    let mut guard = writer.lock().await;
                    let _ = guard.send_response(id, result).await;
                }
            }
            // ── Unmatched response (different id) ─────────────────────────
            Some(JsonRpcMessage::Response { id, .. }) => {
                debug!(target: "acp", "Ignored response for id={}", id);
            }
            // ── Other notifications / requests ────────────────────────────
            Some(other) => {
                debug!(target: "acp", "Ignored: {:?}", other);
            }
        }
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;

    use crate::delegation_recovery::RecoveryProbe;
    use seneschal_agents::AgentConfig;

    fn test_agent_config(name: &str, mode: &str, command: Option<String>) -> AgentConfig {
        AgentConfig {
            name: name.to_string(),
            mode: mode.to_string(),
            command,
            acp_command: format!("{name} acp"),
            remote_url: String::new(),
            remote_dir: String::new(),
            remote_session_path: String::new(),
            remote_message_path: String::new(),
            remote_event_path: String::new(),
            remote_api_key: String::new(),
            when_to_use: "Test".to_string(),
            prompt: "Test prompt".to_string(),
            description: String::new(),
            task_description: String::new(),
        }
    }

    fn cli_tool(command: &str, tx: mpsc::Sender<ProactiveEvent>) -> RunAgentTool {
        let config = test_agent_config("hermes", "cli", Some(command.to_string()));
        RunAgentTool::new(config, Arc::new(DashMap::new()), tx)
    }

    fn acp_tool(tx: mpsc::Sender<ProactiveEvent>) -> RunAgentTool {
        let config = test_agent_config("hermes", "acp", None);
        RunAgentTool::new(config, Arc::new(DashMap::new()), tx)
    }

    #[tokio::test]
    async fn herdr_without_manager_returns_error() {
        let (tx, _rx) = mpsc::channel::<ProactiveEvent>(8);
        let config = test_agent_config("pi", "herdr", Some("pi".to_string()));
        let tool = RunAgentTool::new(config, Arc::new(DashMap::new()), tx);

        let result = tool
            .run_await("hello".to_string(), CancellationToken::new())
            .await;

        assert!(result.contains("not configured"), "{result:?}");
    }

    // ── strip_hermes_cli_noise ────────────────────────────────────────────────

    #[test]
    fn strip_noise_quiet_mode_output() {
        let input = "\r\n╭─ ⚕ Hermes ──────────────────────────────────────────────────────────────────╮\r\nEl resultado es 42.\n\nsession_id: 20260403_121303_abc\n";
        assert_eq!(strip_hermes_cli_noise(input), "El resultado es 42.");
    }

    #[test]
    fn strip_noise_clean_output() {
        let input = "Respuesta limpia sin ruido.";
        assert_eq!(strip_hermes_cli_noise(input), "Respuesta limpia sin ruido.");
    }

    #[test]
    fn strip_noise_only_structural_lines() {
        let input = "╭─ header ─╮\nsession_id: abc\n";
        assert_eq!(strip_hermes_cli_noise(input), "");
    }

    #[test]
    fn strip_noise_multiline_response() {
        let input = "╭─ Hermes ─╮\nPrimera línea.\nSegunda línea.\n\nsession_id: xyz\n";
        assert_eq!(
            strip_hermes_cli_noise(input),
            "Primera línea.\nSegunda línea."
        );
    }

    // ── RunAgentTool — name / description ─────────────────────────────────────

    #[test]
    fn tool_name_and_description() {
        let (tx, _rx) = mpsc::channel::<ProactiveEvent>(8);
        let tool = cli_tool("echo", tx);
        assert_eq!(tool.name(), "run_hermes");
        assert!(!tool.description().is_empty());
    }

    // ── ACP collector structured outcomes ─────────────────────────────────────

    async fn collect_from(
        rx: &mut mpsc::Receiver<JsonRpcMessage>,
        cancel: CancellationToken,
    ) -> AcpCollectOutcome {
        let (proactive_tx, _proactive_rx) = mpsc::channel::<ProactiveEvent>(8);
        collect_acp_response_outcome(
            None,
            rx,
            proactive_tx,
            "session-1".to_string(),
            7,
            cancel,
            "delegation-1".to_string(),
            "hermes".to_string(),
            None,
            None,
            VecDeque::new(),
        )
        .await
    }

    #[tokio::test]
    async fn acp_collector_preserves_cancelled_stop_reason() {
        let (tx, mut rx) = mpsc::channel::<JsonRpcMessage>(8);
        tx.send(JsonRpcMessage::Notification {
            method: "session/update".to_string(),
            params: Some(serde_json::json!({
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"text": "hola"}}
            })),
        })
        .await
        .unwrap();
        tx.send(JsonRpcMessage::Response {
            id: 7,
            result: Some(serde_json::json!({"stopReason": "cancelled"})),
            error: None,
        })
        .await
        .unwrap();

        let outcome = collect_from(&mut rx, CancellationToken::new()).await;
        assert_eq!(outcome.text, "hola");
        assert_eq!(outcome.stop_reason.as_deref(), Some("cancelled"));
        assert!(!outcome.explicitly_cancelled);
        assert!(!outcome.transport_lost);
    }

    #[tokio::test]
    async fn acp_transport_loss_is_not_an_explicit_cancellation() {
        let (tx, mut rx) = mpsc::channel::<JsonRpcMessage>(8);
        drop(tx); // transport closed without a terminal response
        let outcome = collect_from(&mut rx, CancellationToken::new()).await;
        assert!(!outcome.explicitly_cancelled);
        assert!(outcome.transport_lost);
    }

    #[tokio::test]
    async fn acp_explicit_cancel_maps_to_cancelled() {
        let (_tx, mut rx) = mpsc::channel::<JsonRpcMessage>(8);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = collect_from(&mut rx, cancel).await;
        assert!(outcome.explicitly_cancelled);
        assert!(!outcome.transport_lost);
    }

    // ── Production ACP recovery path (scripted process) ───────────────────────

    /// A tiny JSON-RPC ACP peer: answers initialize/resume, emits a permission
    /// request, waits for its response, then streams a chunk and the original
    /// terminal response (id 7). Uses only `/bin/sh` + `sed`.
    const SCRIPTED_RECOVERY_ACP: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":{}}}}}\n' "$id"
      ;;
    *'"method":"session/resume"'*)
      # These race the handshake: they arrive *before* the session/resume
      # response and must be buffered by resume_session, never dropped.
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-session-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"prefijo recuperado "}}}}\n'
      printf '{"jsonrpc":"2.0","id":900,"method":"session/request_permission","params":{"sessionId":"acp-session-1","options":[{"optionId":"allow","name":"Allow","kind":"allow"}],"toolCall":{"name":"bash"}}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      while IFS= read -r reply; do
        case "$reply" in
          *'"id":900'*) break;;
        esac
      done
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-session-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"resultado recuperado"}}}}\n'
      printf '{"jsonrpc":"2.0","id":7,"result":{"stopReason":"end_turn"}}\n'
      ;;
  esac
done
"#;

    async fn scripted_recovery_setup() -> (
        tempfile::TempDir,
        seneschal_common::db::Database,
        AgentConfig,
        String,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("scripted_acp.sh");
        std::fs::write(&script, SCRIPTED_RECOVERY_ACP).expect("write script");

        let db = seneschal_common::db::Database::new(
            dir.path().join("recovery.sqlite").to_str().unwrap(),
        )
        .await
        .expect("open db");

        let new = seneschal_common::db::delegations::NewDelegation {
            delegation_id: "recovered-acp".to_string(),
            correlation_id: "recovered-acp".to_string(),
            idempotency_key: "acp:recovered-acp".to_string(),
            backend: "scripted".to_string(),
            kind: seneschal_common::db::DelegationKind::Acp,
            execution_kind: seneschal_common::db::ExecutionKind::ExternalSession,
            conversation_session_id: "chat".to_string(),
            owner_instance_id: "previous-process".to_string(),
            external_session_id: Some("acp-session-1".to_string()),
            external_request_id: Some("7".to_string()),
            objective: "objetivo original".to_string(),
            working_directory: dir.path().to_string_lossy().to_string(),
            recovery_policy:
                seneschal_common::db::delegations::RecoveryPolicy::ResumeOriginalRequest,
            delivery_required: true,
            ..Default::default()
        };
        db.start_delegation(&new).await.expect("start delegation");

        let mut config = test_agent_config("scripted", "acp", None);
        config.acp_command = format!("sh {}", script.display());
        (dir, db, config, "recovered-acp".to_string())
    }

    #[tokio::test]
    async fn recovered_acp_request_runs_through_normal_collector_and_permission_path() {
        let (_dir, db, config, id) = scripted_recovery_setup().await;
        let manager = Arc::new(AcpSessionManager::new());
        let (proactive_tx, mut proactive_rx) = mpsc::channel::<ProactiveEvent>(16);
        let task_map: Arc<DashMap<String, ActiveTask>> = Arc::new(DashMap::new());
        let record = db.get_delegation(&id).await.unwrap().unwrap();
        assert!(db.mark_recovering(&id).await.unwrap());

        let probe = recover_acp_delegation(
            config.clone(),
            Arc::clone(&manager),
            &record,
            std::time::Duration::from_secs(10),
            proactive_tx.clone(),
            None,
            Some(Arc::clone(&task_map)),
            Some(db.clone()),
        )
        .await;
        assert_eq!(probe, RecoveryProbe::Reattached);
        assert!(
            task_map.contains_key(&id),
            "recovered work must be visible to status/cancel"
        );
        let status_tool = RunAgentTool::new(config.clone(), Arc::clone(&task_map), proactive_tx)
            .with_session_manager(Arc::clone(&manager));
        let status = status_tool.status().await;
        assert!(status.contains(&id), "{status}");

        // The ledger stays Recovering while the original request is in flight.
        let row = db.get_delegation(&id).await.unwrap().unwrap();
        assert_eq!(
            row.status,
            seneschal_common::db::DelegationStatus::Recovering
        );
        assert!(!manager.is_session_available_for_keepalive("scripted"));

        // Concurrent startup warm-up must refuse the recovered session: if it
        // wrote a prompt and waited for its reply, this call would block on
        // `drain_pending_prewarm` and time out.
        let warm = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            manager.prewarm_agent(&config),
        )
        .await
        .expect("prewarm must not touch a recovered session")
        .expect("session id");
        assert_eq!(warm, "acp-session-1");
        assert!(!manager.is_session_available_for_keepalive("scripted"));

        // The real collector forwards the permission request to the proactive
        // channel; the main loop answers it exactly like a live task.
        let permission =
            tokio::time::timeout(std::time::Duration::from_secs(10), proactive_rx.recv())
                .await
                .expect("permission timeout")
                .expect("channel closed");
        match permission {
            ProactiveEvent::AgentQuestion {
                task_id,
                response_tx,
                options,
                ..
            } => {
                assert_eq!(task_id, id);
                assert!(options.iter().any(|o| o.id == "allow"), "{options:?}");
                response_tx.send("allow".to_string()).unwrap();
            }
            other => panic!("expected AgentQuestion, got {other:?}"),
        }

        // Delayed terminal completion arrives through the normal result path.
        let event = tokio::time::timeout(std::time::Duration::from_secs(10), proactive_rx.recv())
            .await
            .expect("result timeout")
            .expect("channel closed");
        let (result, correlation_id) = match event {
            ProactiveEvent::AgentResult {
                result,
                correlation_id,
                tool_call_id,
                ..
            } => {
                assert!(tool_call_id.is_none());
                (result, correlation_id)
            }
            other => panic!("expected AgentResult, got {other:?}"),
        };
        assert_eq!(correlation_id, id);
        assert!(result.contains("prefijo recuperado"), "{result:?}");
        assert!(result.contains("resultado recuperado"), "{result:?}");

        let row = db.get_delegation(&id).await.unwrap().unwrap();
        assert_eq!(
            row.status,
            seneschal_common::db::DelegationStatus::CompletedPendingDelivery
        );
        assert_eq!(
            row.delivery_status,
            seneschal_common::db::DeliveryStatus::Pending
        );
        assert!(manager.is_session_available_for_keepalive("scripted"));
    }

    // ── Stable error classification ───────────────────────────────────────────

    #[test]
    fn agent_error_classification_covers_remote_transport_failures() {
        for text in [
            "OpenCode error: connection refused",
            "OpenCode internal error: panicked",
            "OpenCode session error: missing session",
            "Hermes error: run failed",
            "Hermes internal error: panicked",
        ] {
            assert!(is_agent_error_result(text), "{text:?}");
        }
        // Legitimate agent output that merely mentions the backend is not an error.
        assert!(!is_agent_error_result("Hermes encontró 3 tareas"));
        assert!(!is_agent_error_result("El agente OpenCode terminó bien"));
    }

    // ── RunAgentTool — CLI mode ───────────────────────────────────────────────

    #[tokio::test]
    async fn cli_empty_args_returns_error() {
        let (tx, _rx) = mpsc::channel::<ProactiveEvent>(8);
        let tool = cli_tool("echo", tx);
        let result = tool.run("").await;
        assert!(result.to_lowercase().contains("error"), "got: {result:?}");
    }

    #[tokio::test]
    async fn cli_returns_acknowledgment_immediately() {
        let (tx, _rx) = mpsc::channel::<ProactiveEvent>(8);
        let tool = cli_tool("sleep 2", tx);
        let start = std::time::Instant::now();
        let result = tool.run(r#"{"task": "slow task"}"#).await;
        assert!(
            start.elapsed().as_millis() < 200,
            "should return immediately"
        );
        assert!(
            !result.is_empty(),
            "should return acknowledgment: {result:?}"
        );
    }

    #[tokio::test]
    async fn visible_returns_acknowledgment_immediately() {
        let (tx, _rx) = mpsc::channel::<ProactiveEvent>(8);
        let config = test_agent_config("test-visible", "visible", Some("echo".to_string()));
        let tool = RunAgentTool::new(config, Arc::new(DashMap::new()), tx);
        let start = std::time::Instant::now();
        let result = tool.run(r#"{"task": "test task"}"#).await;
        assert!(
            start.elapsed().as_millis() < 200,
            "should return immediately"
        );
        assert!(
            !result.is_empty(),
            "should return acknowledgment: {result:?}"
        );
    }

    #[tokio::test]
    async fn visible_without_manager_returns_error() {
        let (tx, _rx) = mpsc::channel::<ProactiveEvent>(8);
        let config = test_agent_config("test-visible", "visible", Some("echo".to_string()));
        let tool = RunAgentTool::new(config, Arc::new(DashMap::new()), tx);
        let result = tool.run("test task").await;
        assert!(
            result.contains("Visible session manager not configured"),
            "should report missing manager: {result:?}"
        );
    }

    #[tokio::test]
    async fn cli_delivers_result_to_proactive_channel() {
        let (tx, mut rx) = mpsc::channel::<ProactiveEvent>(8);
        let tool = cli_tool("echo agent_done", tx);
        tool.run(r#"{"task": "some task"}"#).await;

        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out")
            .expect("channel closed");

        match event {
            ProactiveEvent::AgentResult { task, result, .. } => {
                assert!(task.contains("some task"), "task: {task:?}");
                assert!(!result.is_empty(), "result should not be empty");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn cli_receives_only_task_not_history() {
        let (tx, mut rx) = mpsc::channel::<ProactiveEvent>(8);
        let tool = cli_tool("echo done", tx);
        tool.run(r#"{"task": "busca noticias"}"#).await;

        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out")
            .expect("channel closed");

        match event {
            ProactiveEvent::AgentResult { task, .. } => {
                assert!(task.contains("busca noticias"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn cli_delivers_error_on_launch_failure() {
        let (tx, mut rx) = mpsc::channel::<ProactiveEvent>(8);
        let tool = cli_tool("__nonexistent__", tx);
        tool.run(r#"{"task": "task"}"#).await;

        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out")
            .expect("channel closed");

        match event {
            ProactiveEvent::AgentResult { result, .. } => {
                assert!(result.to_lowercase().contains("error"), "got: {result:?}");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    // ── RunAgentTool — cancel / status inline commands ────────────────────────

    #[tokio::test]
    async fn cancel_returns_no_task_when_idle() {
        let (tx, _rx) = mpsc::channel::<ProactiveEvent>(8);
        let tool = acp_tool(tx);
        let result = tool.run(r#"{"task": "cancel"}"#).await;
        assert!(result.contains("No hay"), "got: {result:?}");
    }

    #[tokio::test]
    async fn cancel_fires_cancel_channel() {
        let cancel_token = CancellationToken::new();
        let task_map: Arc<DashMap<String, ActiveTask>> = Arc::new(DashMap::new());
        let active = ActiveTask {
            task_id: "t1".to_string(),
            agent_name: "hermes".to_string(),
            session_id: "s1".to_string(),
            prompt_request_id: 2,
            task_text: "test task".to_string(),
            state: TaskState::Running,
            created_at: std::time::Instant::now(),
            last_progress: None,
            accumulated_text: String::new(),
            cancel_handle: cancel_token.clone(),
        };
        task_map.insert("t1".to_string(), active);

        let (tx, _rx) = mpsc::channel::<ProactiveEvent>(8);
        let config = test_agent_config("hermes", "acp", None);
        let tool = RunAgentTool::new(config, task_map, tx);
        let result = tool.run(r#"{"task": "cancel"}"#).await;
        assert!(result.contains("cancelada"), "got: {result:?}");
        assert!(
            cancel_token.is_cancelled(),
            "cancel token should have fired"
        );
    }

    #[tokio::test]
    async fn status_returns_idle_when_no_task() {
        let (tx, _rx) = mpsc::channel::<ProactiveEvent>(8);
        let tool = acp_tool(tx);
        let result = tool.run(r#"{"task": "status"}"#).await;
        assert!(result.contains("no tiene"), "got: {result:?}");
    }

    // ── JSON-RPC helpers ─────────────────────────────────────────────────────

    #[test]
    fn jsonrpc_request_has_correct_structure() {
        let msg = jsonrpc_request(0, "initialize", serde_json::json!({"protocolVersion": 1}));
        assert_eq!(msg["jsonrpc"], "2.0");
        assert_eq!(msg["id"], 0);
        assert_eq!(msg["method"], "initialize");
        assert_eq!(msg["params"]["protocolVersion"], 1);
    }

    #[test]
    fn jsonrpc_notification_has_no_id() {
        let msg = jsonrpc_notification("session/cancel", serde_json::json!({"requestId": 5}));
        assert_eq!(msg["jsonrpc"], "2.0");
        assert!(msg.get("id").is_none(), "notification must not have id");
        assert_eq!(msg["method"], "session/cancel");
        assert_eq!(msg["params"]["requestId"], 5);
    }

    #[test]
    fn parse_jsonrpc_response() {
        let v: Value = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1,"agentInfo":{"name":"hermes","version":"0.1.0"}}}"#
        ).unwrap();
        let msg = parse_jsonrpc(&v).unwrap();
        match msg {
            JsonRpcMessage::Response { id, result, error } => {
                assert_eq!(id, 0);
                assert!(result.is_some());
                assert!(error.is_none());
                assert_eq!(result.unwrap()["protocolVersion"], 1);
            }
            other => panic!("expected Response, got: {:?}", other),
        }
    }

    #[test]
    fn parse_jsonrpc_notification() {
        let v: Value = serde_json::from_str(
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hello"}}}}"#
        ).unwrap();
        let msg = parse_jsonrpc(&v).unwrap();
        match msg {
            JsonRpcMessage::Notification { method, params } => {
                assert_eq!(method, "session/update");
                let params = params.unwrap();
                assert_eq!(params["sessionId"], "s1");
                assert_eq!(params["update"]["sessionUpdate"], "agent_message_chunk");
                assert_eq!(params["update"]["content"]["text"], "hello");
            }
            other => panic!("expected Notification, got: {:?}", other),
        }
    }

    #[test]
    fn parse_jsonrpc_request_from_server() {
        let v: Value = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":5,"method":"session/request_permission","params":{"sessionId":"s1","options":[{"optionId":"allow","name":"Allow","kind":"allow"}],"toolCall":{"name":"bash"}}}"#
        ).unwrap();
        let msg = parse_jsonrpc(&v).unwrap();
        match msg {
            JsonRpcMessage::Request { id, method, params } => {
                assert_eq!(id, 5);
                assert_eq!(method, "session/request_permission");
                let params = params.unwrap();
                assert_eq!(params["options"][0]["optionId"], "allow");
                assert_eq!(params["toolCall"]["name"], "bash");
            }
            other => panic!("expected Request, got: {:?}", other),
        }
    }

    #[test]
    fn parse_jsonrpc_error_response() {
        let v: Value = serde_json::from_str(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":"Invalid request"}}"#,
        )
        .unwrap();
        let msg = parse_jsonrpc(&v).unwrap();
        match msg {
            JsonRpcMessage::Response { id, result, error } => {
                assert_eq!(id, 1);
                assert!(result.is_none());
                assert!(error.is_some());
                assert_eq!(error.unwrap()["message"], "Invalid request");
            }
            other => panic!("expected Response, got: {:?}", other),
        }
    }

    // ── Initialize request format ────────────────────────────────────────────

    #[test]
    fn initialize_request_uses_camel_case() {
        let msg = jsonrpc_request(
            0,
            "initialize",
            serde_json::json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "seneschal", "version": "0.1.0"}
            }),
        );
        assert_eq!(msg["params"]["protocolVersion"], 1);
        assert!(msg["params"]["clientCapabilities"].is_object());
        assert_eq!(msg["params"]["clientInfo"]["name"], "seneschal");
    }

    // ── Prompt request format ────────────────────────────────────────────────

    #[test]
    fn prompt_request_uses_session_id_camel_case() {
        let msg = jsonrpc_request(
            2,
            "session/prompt",
            serde_json::json!({
                "sessionId": "abc123",
                "prompt": [{"type": "text", "text": "hello"}]
            }),
        );
        assert_eq!(msg["method"], "session/prompt");
        assert_eq!(msg["params"]["sessionId"], "abc123");
        assert_eq!(msg["params"]["prompt"][0]["type"], "text");
        assert_eq!(msg["params"]["prompt"][0]["text"], "hello");
    }

    // ── Cancel notification format ───────────────────────────────────────────

    #[test]
    fn cancel_notification_uses_request_id() {
        let msg = jsonrpc_notification(
            "session/cancel",
            serde_json::json!({
                "requestId": 2
            }),
        );
        assert_eq!(msg["method"], "session/cancel");
        assert_eq!(msg["params"]["requestId"], 2);
        assert!(
            msg.get("id").is_none(),
            "cancel must be a notification (no id)"
        );
    }

    // ── Permission response format ───────────────────────────────────────────

    #[test]
    fn permission_response_allowed_format() {
        let result = serde_json::json!({"outcome": "selected", "optionId": "allow"});
        let msg = serde_json::json!({"jsonrpc": "2.0", "id": 5, "result": result});
        assert_eq!(msg["result"]["outcome"], "selected");
        assert_eq!(msg["result"]["optionId"], "allow");
    }

    #[test]
    fn permission_response_denied_format() {
        let result = serde_json::json!({"outcome": "cancelled"});
        let msg = serde_json::json!({"jsonrpc": "2.0", "id": 5, "result": result});
        assert_eq!(msg["result"]["outcome"], "cancelled");
    }

    // ── Permission request description enrichment ─────────────────────────────

    #[test]
    fn permission_description_includes_tool_input() {
        let params = serde_json::json!({
            "toolCall": {
                "name": "bash",
                "input": "cargo build --release"
            }
        });
        let tool_call = &params["toolCall"];
        let tool_name = tool_call["name"].as_str().unwrap_or("acción desconocida");
        let description = if let Some(input) = tool_call["input"].as_str() {
            format!("{tool_name}: {input}")
        } else {
            tool_name.to_string()
        };
        assert_eq!(description, "bash: cargo build --release");
    }

    #[test]
    fn permission_description_no_input_fallback() {
        let params = serde_json::json!({
            "toolCall": {
                "name": "bash"
            }
        });
        let tool_call = &params["toolCall"];
        let tool_name = tool_call["name"].as_str().unwrap_or("acción desconocida");
        let description = if let Some(input) = tool_call["input"].as_str() {
            format!("{tool_name}: {input}")
        } else {
            tool_name.to_string()
        };
        assert_eq!(description, "bash");
    }

    #[test]
    fn permission_description_input_is_null() {
        let params = serde_json::json!({
            "toolCall": {
                "name": "read",
                "input": null
            }
        });
        let tool_call = &params["toolCall"];
        let tool_name = tool_call["name"].as_str().unwrap_or("acción desconocida");
        let description = if let Some(input) = tool_call["input"].as_str() {
            format!("{tool_name}: {input}")
        } else {
            tool_name.to_string()
        };
        assert_eq!(description, "read");
    }

    #[test]
    fn permission_description_truncates_long_input() {
        let long_arg = "x".repeat(250);
        let params = serde_json::json!({
            "toolCall": {
                "name": "bash",
                "input": long_arg
            }
        });
        let tool_call = &params["toolCall"];
        let tool_name = tool_call["name"].as_str().unwrap_or("acción desconocida");
        let description = if let Some(input) = tool_call["input"].as_str() {
            let truncated = seneschal_core::pipeline::truncate_chars(input, 200);
            format!("{tool_name}: {truncated}")
        } else {
            tool_name.to_string()
        };
        assert!(description.starts_with("bash: "));
        assert!(description.ends_with('…'));
        assert_eq!(description.len(), "bash: ".len() + 200 + 3);
    }

    #[test]
    fn permission_description_truncates_non_ascii_without_panic() {
        let long_arg = "héllo wörld ünïcode – 1234".repeat(20);
        let params = serde_json::json!({
            "toolCall": {
                "name": "bash",
                "input": long_arg
            }
        });
        let tool_call = &params["toolCall"];
        let tool_name = tool_call["name"].as_str().unwrap_or("acción desconocida");
        let description = if let Some(input) = tool_call["input"].as_str() {
            let truncated = seneschal_core::pipeline::truncate_chars(input, 200);
            format!("{tool_name}: {truncated}")
        } else {
            tool_name.to_string()
        };
        assert!(description.starts_with("bash: "));
        assert!(description.ends_with('…'));
    }

    // ── Permission options enrichment ─────────────────────────────────────────

    #[test]
    fn permission_options_include_labels() {
        let params = serde_json::json!({
            "options": [
                {"optionId": "allow", "label": "Allow once"},
                {"optionId": "deny", "label": "Deny"},
                {"optionId": "always_allow", "label": "Always allow"}
            ]
        });
        let options: Vec<String> = params["options"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|o| {
                        let id = o["optionId"].as_str().unwrap_or("?");
                        let label = o["label"].as_str().or_else(|| o["description"].as_str());
                        match label {
                            Some(l) if !l.is_empty() => format!("{l} ({id})"),
                            _ => id.to_string(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(options[0], "Allow once (allow)");
        assert_eq!(options[1], "Deny (deny)");
        assert_eq!(options[2], "Always allow (always_allow)");
    }

    #[test]
    fn permission_options_no_label_fallback_to_option_id() {
        let params = serde_json::json!({
            "options": [
                {"optionId": "allow"},
                {"optionId": "deny"}
            ]
        });
        let options: Vec<String> = params["options"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|o| {
                        let id = o["optionId"].as_str().unwrap_or("?");
                        let label = o["label"].as_str().or_else(|| o["description"].as_str());
                        match label {
                            Some(l) if !l.is_empty() => format!("{l} ({id})"),
                            _ => id.to_string(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(options[0], "allow");
        assert_eq!(options[1], "deny");
    }

    #[test]
    fn permission_options_use_description_fallback() {
        let params = serde_json::json!({
            "options": [
                {"optionId": "allow", "description": "Grant permission once"}
            ]
        });
        let options: Vec<String> = params["options"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|o| {
                        let id = o["optionId"].as_str().unwrap_or("?");
                        let label = o["label"].as_str().or_else(|| o["description"].as_str());
                        match label {
                            Some(l) if !l.is_empty() => format!("{l} ({id})"),
                            _ => id.to_string(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(options[0], "Grant permission once (allow)");
    }

    #[test]
    fn permission_options_empty_label_uses_option_id() {
        let params = serde_json::json!({
            "options": [
                {"optionId": "allow", "label": ""}
            ]
        });
        let options: Vec<String> = params["options"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|o| {
                        let id = o["optionId"].as_str().unwrap_or("?");
                        let label = o["label"].as_str().or_else(|| o["description"].as_str());
                        match label {
                            Some(l) if !l.is_empty() => format!("{l} ({id})"),
                            _ => id.to_string(),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        assert_eq!(options[0], "allow");
    }

    // ── Durable delegation ledger (issue #8) ─────────────────────────────

    async fn cli_tool_with_ledger(
        command: &str,
        tx: mpsc::Sender<ProactiveEvent>,
    ) -> (
        RunAgentTool,
        seneschal_common::db::Database,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db =
            seneschal_common::db::Database::new(dir.path().join("agent.sqlite").to_str().unwrap())
                .await
                .unwrap();
        let context = seneschal_common::db::DelegationContext::new(db.clone(), "chat", "/work");
        (
            cli_tool(command, tx).with_delegation_context(context),
            db,
            dir,
        )
    }

    #[tokio::test]
    async fn cli_delegation_completes_with_nonempty_correlation_and_pending_delivery() {
        let (tx, mut rx) = mpsc::channel::<ProactiveEvent>(8);
        let (tool, db, _dir) = cli_tool_with_ledger("echo hola-desde-agente", tx).await;

        let ack = tool.run(r#"{"task": "saluda"}"#).await;
        assert!(ack.contains("delegada"), "{ack:?}");

        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out")
            .expect("channel closed");
        let (result, correlation_id) = match event {
            ProactiveEvent::AgentResult {
                result,
                correlation_id,
                tool_call_id,
                ..
            } => {
                assert!(tool_call_id.is_none());
                (result, correlation_id)
            }
            other => panic!("unexpected event: {other:?}"),
        };
        assert!(result.contains("hola-desde-agente"), "{result:?}");
        assert!(!correlation_id.is_empty(), "correlation id must be durable");

        let row = db
            .get_delegation(&correlation_id)
            .await
            .unwrap()
            .expect("ledger row");
        assert_eq!(
            row.status,
            seneschal_common::db::DelegationStatus::CompletedPendingDelivery
        );
        assert_eq!(
            row.delivery_status,
            seneschal_common::db::DeliveryStatus::Pending
        );
        assert_eq!(row.correlation_id, correlation_id);
    }

    #[tokio::test]
    async fn nested_await_delegation_is_not_independently_announced() {
        let (tx, _rx) = mpsc::channel::<ProactiveEvent>(8);
        let (tool, db, _dir) = cli_tool_with_ledger("echo resultado-anidado", tx).await;

        let result = tool
            .run_await("subterea".to_string(), CancellationToken::new())
            .await;
        assert!(result.contains("resultado-anidado"), "{result:?}");

        let rows = db.list_delegations(10).await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].kind, DelegationKind::NestedAgent);
        assert_eq!(
            rows[0].delivery_status,
            seneschal_common::db::DeliveryStatus::NotRequired
        );
        assert!(
            db.pending_deliveries().await.unwrap().is_empty(),
            "nested outcomes must not be queued for voice delivery"
        );
    }

    /// ACP `cancel()` persists `Cancelled` before cancelling the runtime token.
    /// When the collector finishes, its own cancellation write is an expected
    /// no-op; it must still authorize exactly one terminal AgentResult (the
    /// main loop projects it and skips the announcement because delivery is
    /// `not_required`). Genuine duplicate completions stay suppressed.
    #[tokio::test]
    async fn expected_acp_cancellation_authorizes_terminal_event_once() {
        let dir = tempfile::tempdir().unwrap();
        let db = seneschal_common::db::Database::new(
            dir.path().join("acp-cancel.sqlite").to_str().unwrap(),
        )
        .await
        .unwrap();
        let ctx = DelegationContext::new(db.clone(), "chat", "/work");

        let new = NewDelegation::voice(
            "cancel-acp",
            "scripted",
            DelegationKind::Acp,
            &ctx,
            "objetivo",
        );
        ctx.ledger.start_delegation(&new).await.unwrap();
        assert!(
            ctx.ledger
                .cancel_delegation("cancel-acp", "cancelled by user")
                .await
                .unwrap()
        );

        assert!(
            persist_terminal_for(Some(&ctx), "cancel-acp", "[Tarea cancelada.]").await,
            "the collector's expected cancellation must authorize the terminal event"
        );
        assert!(
            !persist_terminal_for(Some(&ctx), "cancel-acp", "[Tarea cancelada.]").await,
            "a second terminal event for the same cancelled row must be suppressed"
        );
        let row = db.get_delegation("cancel-acp").await.unwrap().unwrap();
        assert!(row.terminal_event_claimed);
        assert_eq!(
            row.status,
            seneschal_common::db::DelegationStatus::Cancelled
        );
        assert_eq!(
            row.delivery_status,
            seneschal_common::db::DeliveryStatus::NotRequired,
            "a cancellation must not be announced"
        );

        // A genuine duplicate completion is still suppressed.
        let done = NewDelegation::voice("done-once", "scripted", DelegationKind::Acp, &ctx, "otra");
        ctx.ledger.start_delegation(&done).await.unwrap();
        assert!(persist_terminal_for(Some(&ctx), "done-once", "respuesta final").await);
        assert!(!persist_terminal_for(Some(&ctx), "done-once", "respuesta final").await);
    }

    /// A recovered collector owns the session's inbound receiver before
    /// recovery reports success. A second delegation must acquire that same
    /// receiver before writing its prompt, so its response can never be
    /// discarded or merged into the recovered result; recovered work is also
    /// visible to status/cancel.
    const SCRIPTED_OWNERSHIP_ACP: &str = r#"#!/bin/sh
LOG="$0.log"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$LOG"
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"resume":{}}}}}\n' "$id"
      ;;
    *'"method":"session/resume"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      sleep 1
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-session-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"resultado recuperado"}}}}\n'
      printf '{"jsonrpc":"2.0","id":7,"result":{"stopReason":"end_turn"}}\n'
      ;;
    *'"method":"session/prompt"'*)
      printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp-session-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"segunda respuesta"}}}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#;

    #[tokio::test]
    async fn recovered_acp_acquires_receiver_before_second_prompt_and_cancel_sees_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("ownership_acp.sh");
        std::fs::write(&script, SCRIPTED_OWNERSHIP_ACP).expect("write script");
        let log = dir.path().join("ownership_acp.sh.log");

        let db = seneschal_common::db::Database::new(
            dir.path().join("ownership.sqlite").to_str().unwrap(),
        )
        .await
        .expect("open db");
        let new = seneschal_common::db::delegations::NewDelegation {
            delegation_id: "recovered-acp".to_string(),
            correlation_id: "recovered-acp".to_string(),
            idempotency_key: "acp:recovered-acp".to_string(),
            backend: "scripted".to_string(),
            kind: seneschal_common::db::DelegationKind::Acp,
            execution_kind: seneschal_common::db::ExecutionKind::ExternalSession,
            conversation_session_id: "chat".to_string(),
            owner_instance_id: "previous-process".to_string(),
            external_session_id: Some("acp-session-1".to_string()),
            external_request_id: Some("7".to_string()),
            objective: "objetivo original".to_string(),
            working_directory: dir.path().to_string_lossy().to_string(),
            recovery_policy:
                seneschal_common::db::delegations::RecoveryPolicy::ResumeOriginalRequest,
            delivery_required: true,
            ..Default::default()
        };
        db.start_delegation(&new).await.expect("start delegation");

        let mut config = test_agent_config("scripted", "acp", None);
        config.acp_command = format!("sh {}", script.display());
        let manager = Arc::new(AcpSessionManager::new());
        let (proactive_tx, mut proactive_rx) = mpsc::channel::<ProactiveEvent>(16);
        let task_map: Arc<DashMap<String, ActiveTask>> = Arc::new(DashMap::new());
        let record = db.get_delegation("recovered-acp").await.unwrap().unwrap();
        assert!(db.mark_recovering("recovered-acp").await.unwrap());

        let probe = recover_acp_delegation(
            config.clone(),
            Arc::clone(&manager),
            &record,
            std::time::Duration::from_secs(10),
            proactive_tx.clone(),
            None,
            Some(Arc::clone(&task_map)),
            Some(db.clone()),
        )
        .await;
        assert_eq!(probe, RecoveryProbe::Reattached);
        assert!(task_map.contains_key("recovered-acp"));

        // Start a second delegation against the same recovered session. It
        // must block before sending its prompt until the recovered collector
        // releases receiver ownership.
        let second_manager = Arc::clone(&manager);
        let second_tx = proactive_tx.clone();
        let second_config = config.clone();
        let second = tokio::spawn(async move {
            acp_task_core(
                second_config,
                Some(second_manager),
                None,
                None,
                second_tx,
                "second-delegation".to_string(),
                None,
                "segunda tarea".to_string(),
                CancellationToken::new(),
            )
            .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let early_log = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            !early_log.contains("\"method\":\"session/prompt\""),
            "second prompt was written before the recovered collector finished: {early_log}"
        );

        // The recovered request still delivers its own result exactly once.
        let first = tokio::time::timeout(std::time::Duration::from_secs(10), proactive_rx.recv())
            .await
            .expect("recovered result timeout")
            .expect("channel closed");
        match first {
            ProactiveEvent::AgentResult {
                result,
                correlation_id,
                ..
            } => {
                assert_eq!(correlation_id, "recovered-acp");
                assert!(result.contains("resultado recuperado"), "{result}");
            }
            other => panic!("expected recovered AgentResult, got {other:?}"),
        }

        let second_result = tokio::time::timeout(std::time::Duration::from_secs(10), second)
            .await
            .expect("second task timeout")
            .expect("second task panicked");
        assert!(
            second_result.contains("segunda respuesta"),
            "{second_result}"
        );
        let final_log = std::fs::read_to_string(&log).unwrap_or_default();
        assert!(
            final_log.contains("\"method\":\"session/prompt\""),
            "second prompt was never sent: {final_log}"
        );
    }

    #[tokio::test]
    async fn recovered_acp_task_is_visible_to_status_and_cancel() {
        let (_dir, db, config, id) = scripted_recovery_setup().await;
        let manager = Arc::new(AcpSessionManager::new());
        let (proactive_tx, mut proactive_rx) = mpsc::channel::<ProactiveEvent>(16);
        let task_map: Arc<DashMap<String, ActiveTask>> = Arc::new(DashMap::new());
        let record = db.get_delegation(&id).await.unwrap().unwrap();
        assert!(db.mark_recovering(&id).await.unwrap());
        let ctx = DelegationContext::new(db.clone(), "chat", "/work");

        let probe = recover_acp_delegation(
            config.clone(),
            Arc::clone(&manager),
            &record,
            std::time::Duration::from_secs(10),
            proactive_tx.clone(),
            None,
            Some(Arc::clone(&task_map)),
            Some(db.clone()),
        )
        .await;
        assert_eq!(probe, RecoveryProbe::Reattached);

        let tool = RunAgentTool::new(config, Arc::clone(&task_map), proactive_tx)
            .with_session_manager(Arc::clone(&manager))
            .with_delegation_context(ctx);
        let status = tool.run(r#"{"task":"status"}"#).await;
        assert!(status.contains(&id), "{status}");
        let cancel = tool.run(r#"{"task":"cancel"}"#).await;
        assert!(cancel.contains("cancelada"), "{cancel}");

        // The cancellation reaches the recovered collector and authorizes one
        // terminal event, while the ledger records Cancelled without delivery.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match tokio::time::timeout_at(deadline, proactive_rx.recv()).await {
                Ok(Some(ProactiveEvent::AgentResult {
                    result,
                    correlation_id,
                    ..
                })) => {
                    assert_eq!(correlation_id, id);
                    assert_eq!(result, "[Tarea cancelada.]");
                    break;
                }
                Ok(Some(_)) => continue,
                _ => panic!("recovered cancellation did not finish"),
            }
        }
        assert!(!task_map.contains_key(&id));
        let row = db.get_delegation(&id).await.unwrap().unwrap();
        assert_eq!(
            row.status,
            seneschal_common::db::DelegationStatus::Cancelled
        );
        assert!(row.terminal_event_claimed);
        assert_eq!(
            row.delivery_status,
            seneschal_common::db::DeliveryStatus::NotRequired
        );
    }
}

// ── Integration tests (require running `hermes acp`) ──────────────────────────

#[cfg(test)]
mod integration_tests {
    use super::*;

    /// Full initialize + session/new handshake with a real `hermes acp` process.
    ///
    /// Requires `hermes acp` to be available in PATH.
    /// Run with: `cargo test acp_initialize_handshake -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn acp_initialize_handshake() {
        let (mut writer, mut rx) = AcpWriter::spawn("hermes acp")
            .await
            .expect("failed to spawn hermes acp");

        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();

        let session_id = writer
            .initialize(&mut rx, &cwd)
            .await
            .expect("initialize failed");

        assert!(!session_id.is_empty(), "session_id should not be empty");
        println!("Got session_id: {session_id}");

        writer.kill().await;
    }

    /// Full flow: initialize → session/new → prompt("say hello") → collect response.
    ///
    /// Requires `hermes acp` to be available in PATH.
    /// Run with: `cargo test acp_simple_prompt -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn acp_simple_prompt() {
        let (mut writer, mut rx) = AcpWriter::spawn("hermes acp")
            .await
            .expect("failed to spawn hermes acp");

        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();

        let session_id = writer
            .initialize(&mut rx, &cwd)
            .await
            .expect("initialize failed");

        let prompt_id = writer
            .send_prompt(&session_id, "Say hello in one sentence.")
            .await
            .expect("send_prompt failed");

        println!("Sent prompt with request id={prompt_id}");

        let writer = Arc::new(Mutex::new(writer));
        let (proactive_tx, _proactive_rx) = tokio::sync::mpsc::channel(8);
        let cancel = CancellationToken::new();

        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            collect_acp_response_outcome(
                Some(Arc::clone(&writer)),
                &mut rx,
                proactive_tx,
                session_id,
                prompt_id,
                cancel,
                String::new(),
                String::new(),
                None,
                None,
                VecDeque::new(),
            ),
        )
        .await
        .expect("timed out waiting for agent response");
        let result = outcome.text;

        println!("Agent response: {result}");
        assert!(!result.is_empty(), "response should not be empty");
        assert!(
            !result.contains("error") && !result.contains("Error"),
            "should not be an error: {result}"
        );

        let mut guard = writer.lock().await;
        guard.kill().await;
    }

    /// Start a prompt, immediately cancel it, verify we get the cancel result.
    ///
    /// Requires `hermes acp` to be available in PATH.
    /// Run with: `cargo test acp_cancel_running_task -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    async fn acp_cancel_running_task() {
        let (mut writer, mut rx) = AcpWriter::spawn("hermes acp")
            .await
            .expect("failed to spawn hermes acp");

        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .to_string();

        let session_id = writer
            .initialize(&mut rx, &cwd)
            .await
            .expect("initialize failed");

        let prompt_id = writer
            .send_prompt(
                &session_id,
                "Write a very long essay about the history of computing.",
            )
            .await
            .expect("send_prompt failed");

        // Give the agent a moment to start processing, then cancel
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        writer
            .send_cancel(prompt_id)
            .await
            .expect("send_cancel failed");

        println!("Sent cancel for request id={prompt_id}");

        // Drain messages until we get the prompt response
        let result = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            loop {
                match rx.recv().await {
                    Some(JsonRpcMessage::Response { id, result, .. }) if id == prompt_id => {
                        let stop_reason = result
                            .as_ref()
                            .and_then(|r| r["stopReason"].as_str())
                            .unwrap_or("unknown");
                        return stop_reason.to_string();
                    }
                    Some(_) => continue,
                    None => return "channel closed".to_string(),
                }
            }
        })
        .await
        .expect("timed out waiting for cancel response");

        println!("Stop reason after cancel: {result}");

        writer.kill().await;
    }
}
