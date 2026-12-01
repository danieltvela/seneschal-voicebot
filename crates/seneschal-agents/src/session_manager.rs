use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use dashmap::DashMap;
use tokio::sync::{Mutex, mpsc};
use tracing::warn;

use super::config::AgentConfig;
use seneschal_common::acp_writer::{AcpWriter, JsonRpcMessage};
use seneschal_common::config::Config;

// ── Session events ─────────────────────────────────────────────────────────────

/// Events emitted by ACP sessions for consumption by the terminal display.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// An incoming message from the agent (assistant role).
    AgentMessage {
        agent_name: String,
        session_id: String,
        text: String,
        correlation_id: String,
    },
    /// An outgoing message sent to the agent (user role).
    UserMessage {
        agent_name: String,
        session_id: String,
        text: String,
        correlation_id: String,
    },
    /// A tool call initiated by the agent.
    ToolCall {
        agent_name: String,
        session_id: String,
        tool_name: String,
        task_id: String,
        correlation_id: String,
    },
    /// A tool call completed with a result.
    ToolResult {
        agent_name: String,
        session_id: String,
        tool_name: String,
        task_id: String,
        result: String,
        correlation_id: String,
    },
    /// Session status changed (started, idle, busy, closed).
    Status {
        agent_name: String,
        session_id: String,
        status: SessionStatus,
        correlation_id: String,
    },
    /// An error occurred in the session.
    Error {
        agent_name: String,
        session_id: String,
        message: String,
        correlation_id: String,
    },
    /// A new task started on a session. Carries task-level identity (the task
    /// UUID, distinct from the persistent session_id).
    TaskStarted {
        agent_name: String,
        session_id: String,
        task_id: String,
        task_text: String,
    },
}

/// Human-readable session status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    Started,
    Idle,
    Busy,
    NeedsInput,
    Done,
    Error,
    Closed,
}

impl std::fmt::Display for SessionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Started => write!(f, "started"),
            Self::Idle => write!(f, "idle"),
            Self::Busy => write!(f, "busy"),
            Self::NeedsInput => write!(f, "needs_input"),
            Self::Done => write!(f, "done"),
            Self::Error => write!(f, "error"),
            Self::Closed => write!(f, "closed"),
        }
    }
}

#[derive(Debug, Default)]
struct BackoffState {
    attempts: u32,
    last_failure: Option<Instant>,
}

/// Upper bound for draining a warm-up prompt's response before a real task.
/// Cold model loads can take tens of seconds, so this is deliberately generous;
/// the warm-up reply must be fully consumed or it will pollute the first task.
pub const PREWARM_DRAIN_TIMEOUT_SECS: u64 = 180;

// ── Channel types ─────────────────────────────────────────────────────────────

/// Shared type aliases for the session-event channel.
pub type SessionEventTx = mpsc::Sender<SessionEvent>;
pub type SessionEventRx = mpsc::Receiver<SessionEvent>;

/// Create a bounded event channel (capacity 16).
pub fn create_session_event_channel() -> (SessionEventTx, SessionEventRx) {
    mpsc::channel(16)
}

/// Display-friendly session summary.
#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub session_id: String,
    pub agent_name: String,
    pub created_at: Instant,
    pub last_used: Instant,
    pub status: SessionStatus,
}

/// Handle to a live ACP session.
///
/// The `inbound_rx` receiver is shared via `Arc<Mutex<>>` so multiple tasks
/// can drain messages from the same ACP subprocess.
#[derive(Clone)]
pub struct SessionEntry {
    pub writer: Arc<Mutex<AcpWriter>>,
    pub inbound_rx: Arc<Mutex<mpsc::Receiver<JsonRpcMessage>>>,
    pub session_id: String,
    pub agent_name: String,
    pub created_at: Instant,
    pub last_used: Instant,
    pub task_ids: HashSet<String>,
    pub status: SessionStatus,
    /// Request id of an unconsumed warm-up prompt (if any). Its response must
    /// be drained before the next prompt is sent so the warm-up reply never
    /// leaks into a real task's result.
    pub prewarm_request_id: Option<u64>,
    /// Messages that arrived while the `session/resume` handshake was still in
    /// progress (agent chunks, permission requests, even the original terminal
    /// response). They are replayed into the recovery collector before live
    /// traffic so a fast agent cannot lose its result during reattachment.
    pub pending_inbound: Arc<Mutex<VecDeque<JsonRpcMessage>>>,
}

impl std::fmt::Debug for SessionEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionEntry")
            .field("session_id", &self.session_id)
            .field("agent_name", &self.agent_name)
            .field("created_at", &self.created_at)
            .field("last_used", &self.last_used)
            .field("status", &self.status)
            .finish()
    }
}

/// Manages persistent ACP sessions keyed by agent name.
#[derive(Debug)]
pub struct AcpSessionManager {
    sessions: DashMap<String, SessionEntry>,
    backoff_states: DashMap<String, BackoffState>,
    /// Optional channel for TUI / display consumers (set before wrapping in Arc).
    event_tx: Option<SessionEventTx>,
    /// Fan-out listeners for session events (created via `create_event_listener`).
    session_event_listeners: std::sync::Mutex<Vec<mpsc::Sender<SessionEvent>>>,
}

impl Default for AcpSessionManager {
    fn default() -> Self {
        Self {
            sessions: DashMap::new(),
            backoff_states: DashMap::new(),
            event_tx: None,
            session_event_listeners: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl AcpSessionManager {
    /// Create a new, empty manager.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a session-event sender (call before wrapping in `Arc`).
    pub fn set_event_tx(&mut self, tx: SessionEventTx) {
        self.event_tx = Some(tx);
    }

    /// Clone of the event sender, if configured.
    pub fn event_sender(&self) -> Option<SessionEventTx> {
        self.event_tx.clone()
    }

    fn emit(&self, event: SessionEvent) {
        if let Some(tx) = &self.event_tx {
            let _ = tx.try_send(event.clone());
        }
        let mut listeners = self.session_event_listeners.lock().unwrap();
        listeners.retain(|tx| tx.try_send(event.clone()).is_ok());
    }

    /// Create a new listener for session events.
    /// Returns a receiver that will receive all future session events.
    /// Multiple listeners can be created and will all receive the same events.
    pub fn create_event_listener(&self) -> mpsc::Receiver<SessionEvent> {
        let (tx, rx) = mpsc::channel::<SessionEvent>(64);
        self.session_event_listeners.lock().unwrap().push(tx);
        rx
    }

    fn emit_status(&self, agent_name: &str, session_id: &str, status: SessionStatus) {
        self.emit(SessionEvent::Status {
            agent_name: agent_name.to_string(),
            session_id: session_id.to_string(),
            status,
            correlation_id: String::new(),
        });
    }

    /// Retrieve an existing session for `agent_config.name`, or create one.
    pub async fn get_or_create_session(&self, agent_config: &AgentConfig) -> Result<SessionEntry> {
        if let Some(mut entry) = self.sessions.get_mut(&agent_config.name) {
            entry.last_used = Instant::now();
            if entry.status != SessionStatus::Busy {
                entry.status = SessionStatus::Idle;
            }
            drop(entry);
            return self.get_healthy_session(agent_config).await;
        }

        self.create_session(agent_config).await
    }

    async fn create_session(&self, agent_config: &AgentConfig) -> Result<SessionEntry> {
        let (mut writer, mut inbound_rx) = AcpWriter::spawn(&agent_config.acp_command).await?;
        let cwd = std::env::current_dir()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let session_id = writer.initialize(&mut inbound_rx, &cwd).await?;
        let now = Instant::now();
        let entry = SessionEntry {
            writer: Arc::new(Mutex::new(writer)),
            inbound_rx: Arc::new(Mutex::new(inbound_rx)),
            session_id,
            agent_name: agent_config.name.clone(),
            created_at: now,
            last_used: now,
            task_ids: HashSet::new(),
            status: SessionStatus::Idle,
            prewarm_request_id: None,
            pending_inbound: Arc::new(Mutex::new(VecDeque::new())),
        };
        self.sessions
            .insert(agent_config.name.clone(), entry.clone());
        self.backoff_states
            .insert(agent_config.name.clone(), BackoffState::default());
        Ok(entry)
    }

    /// Reattach to an existing external ACP session without creating a new
    /// one. Recovery only proceeds when the agent advertises
    /// `sessionCapabilities.resume`; `session/load` is history restoration,
    /// not in-flight prompt recovery (issue #8).
    pub async fn resume_session(
        &self,
        agent_config: &AgentConfig,
        external_session_id: &str,
        cwd: &str,
    ) -> Result<SessionEntry> {
        if external_session_id.is_empty() {
            anyhow::bail!("ACP resume: empty external session id");
        }
        let (mut writer, mut inbound_rx) = AcpWriter::spawn(&agent_config.acp_command).await?;
        let capabilities = match writer.initialize_only(&mut inbound_rx).await {
            Ok(caps) => caps,
            Err(e) => {
                let _ = writer.kill().await;
                return Err(e);
            }
        };
        if !capabilities.session_resume {
            let _ = writer.kill().await;
            anyhow::bail!(
                "ACP resume unsupported: agent '{}' does not advertise sessionCapabilities.resume",
                agent_config.name
            );
        }

        let request_id = match writer.send_resume_session(external_session_id, cwd).await {
            Ok(id) => id,
            Err(e) => {
                let _ = writer.kill().await;
                return Err(e);
            }
        };

        // The agent may emit prompt chunks, permission requests or even the
        // original terminal response before its session/resume reply. Buffer
        // them: discarding them would lose part (or all) of the recovered
        // result and could make the collector wait for a permission answer
        // that never reaches the UI.
        let mut pending_inbound: VecDeque<JsonRpcMessage> = VecDeque::new();
        loop {
            match inbound_rx.recv().await {
                Some(JsonRpcMessage::Response {
                    id,
                    result: _,
                    error,
                }) if id == request_id => {
                    if let Some(err) = error {
                        let unknown =
                            seneschal_common::acp_writer::jsonrpc_error_means_unknown_session(&err);
                        let _ = writer.kill().await;
                        return Err(anyhow::Error::new(
                            seneschal_common::acp_writer::AcpResumeError {
                                unknown_session: unknown,
                                message: format!("ACP session/resume error: {err}"),
                            },
                        ));
                    }
                    break;
                }
                Some(msg) => pending_inbound.push_back(msg),
                None => {
                    let _ = writer.kill().await;
                    anyhow::bail!("ACP process closed before session/resume response");
                }
            }
        }

        writer.session_id = Some(external_session_id.to_string());
        let now = Instant::now();
        let entry = SessionEntry {
            writer: Arc::new(Mutex::new(writer)),
            inbound_rx: Arc::new(Mutex::new(inbound_rx)),
            session_id: external_session_id.to_string(),
            agent_name: agent_config.name.clone(),
            created_at: now,
            last_used: now,
            task_ids: HashSet::new(),
            status: SessionStatus::Idle,
            prewarm_request_id: None,
            pending_inbound: Arc::new(Mutex::new(pending_inbound)),
        };
        self.sessions
            .insert(agent_config.name.clone(), entry.clone());
        self.backoff_states
            .insert(agent_config.name.clone(), BackoffState::default());
        Ok(entry)
    }

    /// Ensure the session for `agent_config.name` is healthy, respawning it
    /// with exponential backoff if the underlying ACP process has died.
    pub async fn get_healthy_session(&self, agent_config: &AgentConfig) -> Result<SessionEntry> {
        loop {
            if let Some(entry) = self.sessions.get(&agent_config.name) {
                if entry.status == SessionStatus::Busy {
                    return Ok(entry.clone());
                }

                let writer = entry.writer.clone();
                let session_id = entry.session_id.clone();
                let agent_name = entry.agent_name.clone();
                let entry_clone = entry.clone();
                drop(entry);

                if writer.lock().await.is_alive() {
                    self.backoff_states
                        .insert(agent_name, BackoffState::default());
                    return Ok(entry_clone);
                }

                self.close_session(&session_id);

                let config = Config::from_env()?;
                let base_secs = config.agent_acp_restart_backoff_secs;
                let max_secs = config.agent_acp_restart_max_backoff_secs;

                let delay_secs = {
                    let mut state = self.backoff_states.entry(agent_name.clone()).or_default();
                    let attempts = state.attempts;
                    state.attempts += 1;
                    state.last_failure = Some(Instant::now());
                    std::cmp::min(base_secs * (2u64).saturating_pow(attempts), max_secs)
                };

                tokio::time::sleep(Duration::from_secs(delay_secs)).await;
                continue;
            }

            let new_entry = self.create_session(agent_config).await?;
            self.backoff_states
                .insert(agent_config.name.clone(), BackoffState::default());
            return Ok(new_entry);
        }
    }

    /// Close and remove the session identified by `session_id`.
    /// Returns the set of task IDs that were associated with this session.
    pub fn close_session(&self, session_id: &str) -> HashSet<String> {
        let mut removed_tasks = HashSet::new();
        self.sessions.retain(|_, v| {
            if v.session_id == session_id {
                v.status = SessionStatus::Closed;
                removed_tasks.extend(v.task_ids.drain());
                false
            } else {
                true
            }
        });
        removed_tasks
    }

    /// Mark a session as idle.
    pub fn mark_session_idle(&self, agent_name: &str) {
        if let Some(mut entry) = self.sessions.get_mut(agent_name) {
            entry.status = SessionStatus::Idle;
            entry.last_used = Instant::now();
            let sid = entry.session_id.clone();
            drop(entry);
            self.emit_status(agent_name, &sid, SessionStatus::Idle);
        }
    }

    /// Mark a session as busy.
    pub fn mark_session_busy(&self, agent_name: &str) {
        if let Some(mut entry) = self.sessions.get_mut(agent_name) {
            entry.status = SessionStatus::Busy;
            entry.last_used = Instant::now();
            let sid = entry.session_id.clone();
            drop(entry);
            self.emit_status(agent_name, &sid, SessionStatus::Busy);
        }
    }

    /// Mark a session as waiting for user input.
    pub fn mark_session_needs_input(&self, agent_name: &str) {
        if let Some(mut entry) = self.sessions.get_mut(agent_name) {
            entry.status = SessionStatus::NeedsInput;
            entry.last_used = Instant::now();
            let sid = entry.session_id.clone();
            drop(entry);
            self.emit_status(agent_name, &sid, SessionStatus::NeedsInput);
        }
    }

    /// Mark a session as done (completed cleanly).
    pub fn mark_session_done(&self, agent_name: &str) {
        if let Some(mut entry) = self.sessions.get_mut(agent_name) {
            entry.status = SessionStatus::Done;
            entry.last_used = Instant::now();
            let sid = entry.session_id.clone();
            drop(entry);
            self.emit_status(agent_name, &sid, SessionStatus::Done);
        }
    }

    /// Mark a session as errored.
    pub fn mark_session_error(&self, agent_name: &str) {
        if let Some(mut entry) = self.sessions.get_mut(agent_name) {
            entry.status = SessionStatus::Error;
            entry.last_used = Instant::now();
            let sid = entry.session_id.clone();
            drop(entry);
            self.emit_status(agent_name, &sid, SessionStatus::Error);
        }
    }

    /// Mark a session as closed.
    pub fn mark_session_closed(&self, agent_name: &str) {
        if let Some(mut entry) = self.sessions.get_mut(agent_name) {
            entry.status = SessionStatus::Closed;
            let sid = entry.session_id.clone();
            drop(entry);
            self.emit_status(agent_name, &sid, SessionStatus::Closed);
        }
    }

    /// Whether the agent session still has registered tasks.
    pub fn has_tasks(&self, agent_name: &str) -> bool {
        self.sessions
            .get(agent_name)
            .map(|e| !e.task_ids.is_empty())
            .unwrap_or(false)
    }

    /// Send a follow-up user prompt on an existing session (TUI input path).
    pub async fn send_user_message(&self, agent_name: &str, text: &str) -> Result<()> {
        let entry = self
            .sessions
            .get(agent_name)
            .map(|e| e.clone())
            .ok_or_else(|| anyhow::anyhow!("no ACP session for agent '{agent_name}'"))?;
        let mut writer = entry.writer.lock().await;
        writer.send_prompt(&entry.session_id, text).await?;
        drop(writer);
        self.emit(SessionEvent::UserMessage {
            agent_name: agent_name.to_string(),
            session_id: entry.session_id.clone(),
            text: text.to_string(),
            correlation_id: String::new(),
        });
        self.mark_session_busy(agent_name);
        Ok(())
    }

    /// Check if a session is available for keepalive (status is Idle).
    pub fn is_session_available_for_keepalive(&self, agent_name: &str) -> bool {
        self.sessions
            .get(agent_name)
            .map(|e| e.status == SessionStatus::Idle)
            .unwrap_or(false)
    }

    pub fn add_task(&self, agent_name: &str, task_id: &str) {
        if let Some(mut entry) = self.sessions.get_mut(agent_name) {
            entry.task_ids.insert(task_id.to_string());
        }
    }

    pub fn remove_task(&self, agent_name: &str, task_id: &str) {
        if let Some(mut entry) = self.sessions.get_mut(agent_name) {
            entry.task_ids.remove(task_id);
        }
    }

    pub fn get_all_task_ids(&self) -> HashSet<String> {
        let mut ids = HashSet::new();
        for entry in self.sessions.iter() {
            for tid in &entry.task_ids {
                ids.insert(tid.clone());
            }
        }
        ids
    }

    /// Return information about all active sessions.
    pub fn list_sessions(&self) -> Vec<SessionInfo> {
        self.sessions
            .iter()
            .map(|e| SessionInfo {
                session_id: e.session_id.clone(),
                agent_name: e.agent_name.clone(),
                created_at: e.created_at,
                last_used: e.last_used,
                status: e.status,
            })
            .collect()
    }

    /// Warm up a single agent session (spawn + initialize + warm-up prompt).
    /// Convenience method so callers (e.g. `main.rs`) only need this type.
    pub async fn prewarm_agent(&self, config: &AgentConfig) -> Result<String> {
        // Never inject a warm-up prompt into a session that is already busy or
        // waiting for input. In particular, a recovered ACP collector owns the
        // session while it waits for the original prompt's terminal response:
        // warm-up chunks carry no request id and would pollute that result
        // (issue #8).
        if let Some(entry) = self.sessions.get(&config.name)
            && matches!(
                entry.status,
                SessionStatus::Busy | SessionStatus::NeedsInput
            )
        {
            let session_id = entry.session_id.clone();
            drop(entry);
            warn!(
                target: "agent",
                "ACP pre-warm [{}]: session is {}; skipping warm-up",
                config.name,
                "busy/needs_input"
            );
            return Ok(session_id);
        }

        let entry = self.get_or_create_session(config).await?;
        let timeout_secs = Config::from_env()?.agent_acp_warmup_timeout_secs;

        let warmup_id = {
            let mut writer = entry.writer.lock().await;
            match writer
                .warm_up(&entry.session_id, &config.prompt, timeout_secs)
                .await
            {
                Ok(id) => id,
                Err(e) => {
                    drop(writer);
                    self.close_session(&entry.session_id);
                    return Err(e);
                }
            }
        };

        // Record the warm-up request id so whoever consumes the session next
        // can drain its response before sending a real prompt (see
        // `drain_pending_prewarm`). Without this, the warm-up reply gets
        // buffered and pollutes the first delegated task's result.
        self.set_prewarm_id(&config.name, warmup_id);

        // Best-effort drain: if the reply is already available, consume it now
        // so the session is clean. If it hasn't arrived yet, the next task's
        // drain (in `run_acp`) will wait for it.
        let drain_timeout = Duration::from_secs(PREWARM_DRAIN_TIMEOUT_SECS);
        self.drain_pending_prewarm(&config.name, drain_timeout)
            .await;

        self.mark_session_idle(&config.name);
        Ok(entry.session_id)
    }

    /// Record the request id of a warm-up prompt whose response is pending.
    pub fn set_prewarm_id(&self, agent_name: &str, request_id: u64) {
        if let Some(mut entry) = self.sessions.get_mut(agent_name) {
            entry.prewarm_request_id = Some(request_id);
        }
    }

    /// If a warm-up prompt response is still pending for `agent_name`, block
    /// until it is consumed (streaming notifications are discarded), then clear
    /// the pending marker. Stops early on channel close or after `timeout`.
    ///
    /// ACP `session/update` chunks carry no request id, so the only reliable way
    /// to keep a warm-up reply out of the next task's result is to consume the
    /// entire response before that task sends its prompt. The `inbound_rx`
    /// mutex serializes this with `collect_acp_response`, which locks the same
    /// receiver for the whole task.
    pub async fn drain_pending_prewarm(&self, agent_name: &str, timeout: Duration) {
        let prewarm_id = match self
            .sessions
            .get(agent_name)
            .and_then(|e| e.prewarm_request_id)
        {
            Some(id) => id,
            None => return,
        };
        let entry = match self.sessions.get(agent_name).map(|e| e.clone()) {
            Some(e) => e,
            None => return,
        };

        let consumed = {
            let mut rx = entry.inbound_rx.lock().await;
            let deadline = Instant::now() + timeout;
            let mut consumed = false;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                match tokio::time::timeout(remaining, rx.recv()).await {
                    Ok(Some(JsonRpcMessage::Response { id, .. })) if id == prewarm_id => {
                        consumed = true;
                        break;
                    }
                    Ok(Some(_)) => continue,
                    Ok(None) | Err(_) => break,
                }
            }
            consumed
        };

        if consumed {
            if let Some(mut entry) = self.sessions.get_mut(agent_name) {
                entry.prewarm_request_id = None;
            }
        } else {
            warn!(
                target: "agent",
                "ACP pre-warm [{}]: warm-up response (id={}) not consumed within {timeout:?} — will drain before next task",
                agent_name, prewarm_id
            );
        }
    }

    /// Remove all sessions idle longer than `timeout`.
    /// Returns the number of sessions removed.
    pub fn cleanup_idle_sessions(&self, timeout: Duration) -> usize {
        let cutoff = Instant::now()
            .checked_sub(timeout)
            .unwrap_or(Instant::now());
        let mut removed = 0usize;
        self.sessions.retain(|_, v| {
            if v.last_used <= cutoff {
                removed += 1;
                false
            } else {
                true
            }
        });
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_dummy_entry(session_id: &str, agent_name: &str) -> SessionEntry {
        let (_, rx) = tokio::sync::mpsc::channel::<JsonRpcMessage>(1);
        SessionEntry {
            writer: Arc::new(Mutex::new(AcpWriter::dummy())),
            inbound_rx: Arc::new(Mutex::new(rx)),
            session_id: session_id.to_string(),
            agent_name: agent_name.to_string(),
            created_at: Instant::now(),
            last_used: Instant::now(),
            task_ids: HashSet::new(),
            status: SessionStatus::Idle,
            prewarm_request_id: None,
            pending_inbound: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    #[tokio::test]
    async fn new_manager_is_empty() {
        assert!(AcpSessionManager::new().list_sessions().is_empty());
    }

    #[tokio::test]
    async fn cleanup_close_session_removes_from_map() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("cs-1", "hermes"));
        assert_eq!(mgr.list_sessions().len(), 1);
        mgr.close_session("cs-1");
        assert!(mgr.list_sessions().is_empty());
    }

    #[tokio::test]
    async fn cleanup_closed_session_yields_new_instance() {
        let mgr = AcpSessionManager::new();
        let original = make_dummy_entry("orig-1", "hermes");
        mgr.sessions.insert("hermes".into(), original.clone());

        mgr.close_session("orig-1");
        assert!(mgr.list_sessions().is_empty());

        let newer = make_dummy_entry("new-1", "hermes");
        mgr.sessions.insert("hermes".into(), newer.clone());
        let list = mgr.list_sessions();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].session_id, "new-1");
        assert_ne!(original.session_id, list[0].session_id);
    }

    #[tokio::test]
    async fn close_session_removes_matching_id() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("sid-1", "hermes"));
        assert_eq!(mgr.list_sessions().len(), 1);
        mgr.close_session("sid-1");
        assert!(mgr.list_sessions().is_empty());
    }

    #[tokio::test]
    async fn close_session_ignores_unknown_id() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("sid-1", "hermes"));
        mgr.close_session("nonexistent");
        assert_eq!(mgr.list_sessions().len(), 1);
    }

    #[tokio::test]
    async fn list_sessions_returns_correct_info() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("sid-alpha", "hermes"));
        let list = mgr.list_sessions();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].session_id, "sid-alpha");
        assert_eq!(list[0].agent_name, "hermes");
    }

    #[tokio::test]
    async fn list_sessions_multiple_agents() {
        let mgr = AcpSessionManager::new();
        for name in ["hermes", "oracle", "metis"] {
            mgr.sessions
                .insert(name.into(), make_dummy_entry(&format!("sid-{name}"), name));
        }
        assert_eq!(mgr.list_sessions().len(), 3);
    }

    #[tokio::test]
    async fn lifecycle_start_prompt_close_cleanup() {
        let mgr = AcpSessionManager::new();

        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("lifecyc-1", "hermes"));
        assert_eq!(mgr.list_sessions().len(), 1);

        {
            let guard = mgr.sessions.get("hermes").unwrap();
            assert_eq!(guard.session_id, "lifecyc-1");
        } // Drop guard BEFORE close_session (DashMap deadlock prevention)

        mgr.close_session("lifecyc-1");
        assert!(mgr.list_sessions().is_empty());
    }

    #[tokio::test]
    async fn close_session_idempotent() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("idem-1", "hermes"));

        mgr.close_session("idem-1");
        assert!(mgr.list_sessions().is_empty());

        mgr.close_session("idem-1");
        assert!(mgr.list_sessions().is_empty());
    }

    #[tokio::test]
    async fn session_spawn_nonexistent_fails_gracefully() {
        let result = AcpWriter::spawn("/__nonexistent_cmd_xyz").await;
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(!err.is_empty(), "error message should not be empty");
    }

    #[tokio::test]
    async fn get_or_create_reuses_existing_session() {
        use crate::config::AgentConfig;

        let mgr = AcpSessionManager::new();
        let cfg = AgentConfig {
            name: "hermes".to_string(),
            mode: "acp".to_string(),
            command: None,
            acp_command: "/bin/cat".to_string(),
            remote_url: String::new(),
            remote_dir: String::new(),
            remote_session_path: String::new(),
            remote_message_path: String::new(),
            remote_event_path: String::new(),
            remote_api_key: String::new(),
            when_to_use: "test".to_string(),
            prompt: "test".to_string(),
            description: String::new(),
            task_description: String::new(),
        };

        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("reuse-me", "hermes"));

        let entry = mgr
            .get_or_create_session(&cfg)
            .await
            .expect("should find existing");
        assert_eq!(entry.session_id, "reuse-me");
        assert_eq!(entry.agent_name, "hermes");
    }

    #[tokio::test]
    async fn prewarm_refuses_busy_or_needs_input_sessions() {
        use crate::config::AgentConfig;

        for status in [SessionStatus::Busy, SessionStatus::NeedsInput] {
            let mgr = AcpSessionManager::new();
            let mut entry = make_dummy_entry("owned-by-recovery", "hermes");
            entry.status = status;
            mgr.sessions.insert("hermes".into(), entry);

            let cfg = AgentConfig {
                name: "hermes".to_string(),
                mode: "acp".to_string(),
                command: None,
                acp_command: "/bin/cat".to_string(),
                remote_url: String::new(),
                remote_dir: String::new(),
                remote_session_path: String::new(),
                remote_message_path: String::new(),
                remote_event_path: String::new(),
                remote_api_key: String::new(),
                when_to_use: "test".to_string(),
                prompt: "test".to_string(),
                description: String::new(),
                task_description: String::new(),
            };

            // A warm-up write would block on this unread writer/session; the
            // guard must return the existing session untouched.
            let sid = tokio::time::timeout(Duration::from_secs(1), mgr.prewarm_agent(&cfg))
                .await
                .expect("prewarm must not block on a busy session")
                .expect("existing session id");
            assert_eq!(sid, "owned-by-recovery");
            assert!(!mgr.is_session_available_for_keepalive("hermes"));
            let stored = mgr.sessions.get("hermes").unwrap();
            assert_eq!(stored.status, status);
            assert!(stored.prewarm_request_id.is_none());
        }
    }

    #[tokio::test]
    async fn get_or_create_updates_last_used() {
        use std::time::Duration;

        let mgr = AcpSessionManager::new();
        let mut entry = make_dummy_entry("stamp-1", "hermes");
        entry.last_used = Instant::now() - Duration::from_secs(10);
        mgr.sessions.insert("hermes".into(), entry.clone());

        let cfg = crate::config::AgentConfig {
            name: "hermes".to_string(),
            mode: "acp".to_string(),
            command: None,
            acp_command: "/bin/cat".to_string(),
            remote_url: String::new(),
            remote_dir: String::new(),
            remote_session_path: String::new(),
            remote_message_path: String::new(),
            remote_event_path: String::new(),
            remote_api_key: String::new(),
            when_to_use: "test".to_string(),
            prompt: "test".to_string(),
            description: String::new(),
            task_description: String::new(),
        };

        let before_ts = mgr.sessions.get("hermes").unwrap().value().last_used;
        let _entry = mgr.get_or_create_session(&cfg).await.expect("found");
        let after_ts = mgr.sessions.get("hermes").unwrap().value().last_used;
        assert!(after_ts >= before_ts, "last_used should have been updated");
    }

    #[tokio::test]
    async fn multiple_tasks_same_session_both_visible() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("sess-shared", "hermes"));

        let task_a = "task-a";
        let task_b = "task-b";
        mgr.add_task("hermes", task_a);
        mgr.add_task("hermes", task_b);

        let tasks = mgr.get_all_task_ids();
        assert!(tasks.contains(task_a));
        assert!(tasks.contains(task_b));
        assert_eq!(tasks.len(), 2);

        assert_eq!(mgr.list_sessions().len(), 1);
    }

    #[tokio::test]
    async fn close_session_closes_associated_tasks() {
        let mgr = AcpSessionManager::new();
        let mut entry = make_dummy_entry("sess-close", "hermes");
        entry.task_ids.insert("task-x".to_string());
        entry.task_ids.insert("task-y".to_string());
        mgr.sessions.insert("hermes".into(), entry);

        let removed = mgr.close_session("sess-close");
        assert!(removed.contains("task-x"));
        assert!(removed.contains("task-y"));
        assert_eq!(removed.len(), 2);

        assert!(mgr.list_sessions().is_empty());
        assert!(mgr.get_all_task_ids().is_empty());
    }

    #[tokio::test]
    async fn add_remove_task_roundtrip() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("round-1", "hermes"));

        mgr.add_task("hermes", "rt-task");
        assert!(mgr.get_all_task_ids().contains("rt-task"));

        mgr.remove_task("hermes", "rt-task");
        assert!(!mgr.get_all_task_ids().contains("rt-task"));
    }

    #[tokio::test]
    async fn tasks_persist_across_multiple_sessions() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("s-hermes", "hermes"));
        mgr.sessions
            .insert("oracle".into(), make_dummy_entry("s-oracle", "oracle"));

        mgr.add_task("hermes", "h-task-1");
        mgr.add_task("oracle", "o-task-1");
        mgr.add_task("hermes", "h-task-2");

        let all_tasks = mgr.get_all_task_ids();
        assert_eq!(all_tasks.len(), 3);
        assert!(all_tasks.contains("h-task-1"));
        assert!(all_tasks.contains("h-task-2"));
        assert!(all_tasks.contains("o-task-1"));
    }

    #[tokio::test]
    async fn persistence_twice_get_or_create_same_session_id() {
        use crate::config::AgentConfig;

        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("persist-sid", "hermes"));

        let cfg = AgentConfig {
            name: "hermes".to_string(),
            mode: "acp".to_string(),
            command: None,
            acp_command: "/bin/cat".to_string(),
            remote_url: String::new(),
            remote_dir: String::new(),
            remote_session_path: String::new(),
            remote_message_path: String::new(),
            remote_event_path: String::new(),
            remote_api_key: String::new(),
            when_to_use: "test".to_string(),
            prompt: "test".to_string(),
            description: String::new(),
            task_description: String::new(),
        };

        let first = mgr.get_or_create_session(&cfg).await.unwrap();
        let second = mgr.get_or_create_session(&cfg).await.unwrap();

        assert_eq!(first.session_id, second.session_id);
        assert_eq!(first.session_id, "persist-sid");
    }

    #[tokio::test]
    async fn persistence_writer_not_respawned_between_prompts() {
        use crate::config::AgentConfig;

        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("stable-writer", "hermes"));

        let cfg = AgentConfig {
            name: "hermes".to_string(),
            mode: "acp".to_string(),
            command: None,
            acp_command: "/bin/cat".to_string(),
            remote_url: String::new(),
            remote_dir: String::new(),
            remote_session_path: String::new(),
            remote_message_path: String::new(),
            remote_event_path: String::new(),
            remote_api_key: String::new(),
            when_to_use: "test".to_string(),
            prompt: "test".to_string(),
            description: String::new(),
            task_description: String::new(),
        };

        let first = mgr.get_or_create_session(&cfg).await.unwrap();
        let second = mgr.get_or_create_session(&cfg).await.unwrap();

        assert!(
            Arc::ptr_eq(&first.writer, &second.writer),
            "writer Arc must be identical — no respawn"
        );
    }

    #[tokio::test]
    async fn recovery_session_removed_then_recreated() {
        let mgr = AcpSessionManager::new();

        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("recover-1", "hermes"));
        assert_eq!(mgr.list_sessions().len(), 1);

        mgr.sessions.remove("hermes");
        assert_eq!(mgr.list_sessions().len(), 0);

        let new_entry = make_dummy_entry("recover-2", "hermes");
        mgr.sessions.insert("hermes".into(), new_entry);
        assert_eq!(mgr.list_sessions().len(), 1);
        assert_eq!(mgr.list_sessions()[0].session_id, "recover-2");
    }

    #[tokio::test]
    async fn recovery_spawns_warning_on_transient_error() {
        let err = AcpWriter::spawn("/__nonexistent_disk_failure_cmd")
            .await
            .expect_err("spawn should fail for bad path");
        assert!(
            !err.to_string().is_empty(),
            "transient error should produce a non-empty warning message"
        );
    }

    #[tokio::test]
    async fn recovery_detects_and_retries_after_removal() {
        let mgr = AcpSessionManager::new();

        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("retry-1", "hermes"));

        let cfg = crate::config::AgentConfig {
            name: "hermes".to_string(),
            mode: "acp".to_string(),
            command: None,
            acp_command: "/bin/cat".to_string(),
            remote_url: String::new(),
            remote_dir: String::new(),
            remote_session_path: String::new(),
            remote_message_path: String::new(),
            remote_event_path: String::new(),
            remote_api_key: String::new(),
            when_to_use: "test".to_string(),
            prompt: "test".to_string(),
            description: String::new(),
            task_description: String::new(),
        };

        let s1 = mgr.get_or_create_session(&cfg).await.unwrap();
        assert_eq!(s1.session_id, "retry-1");

        mgr.sessions.remove("hermes");
        assert_eq!(mgr.list_sessions().len(), 0);

        let new_entry = make_dummy_entry("retry-2", "hermes");
        mgr.sessions.insert("hermes".into(), new_entry);

        let s2 = mgr.get_or_create_session(&cfg).await.unwrap();
        assert_eq!(s2.session_id, "retry-2");
    }

    #[tokio::test]
    async fn recovery_close_session_warns_on_missing_entries() {
        let mgr = AcpSessionManager::new();

        let removed = mgr.close_session("nonexistent-sid");
        assert!(
            removed.is_empty(),
            "closing unknown session yields no removed tasks (silent warning)"
        );
        assert!(mgr.list_sessions().is_empty());
    }

    #[tokio::test]
    async fn idle_timeout_removes_expired_sessions() {
        let mgr = AcpSessionManager::new();
        let mut entry = make_dummy_entry("expired-1", "hermes");
        entry.last_used = Instant::now() - Duration::from_secs(100);
        mgr.sessions.insert("hermes".into(), entry);

        let removed = mgr.cleanup_idle_sessions(Duration::from_secs(60));
        assert_eq!(removed, 1);
        assert!(mgr.list_sessions().is_empty());
    }

    #[tokio::test]
    async fn idle_timeout_keeps_recent_sessions() {
        let mgr = AcpSessionManager::new();
        let entry = make_dummy_entry("recent-1", "hermes");
        mgr.sessions.insert("hermes".into(), entry);

        let removed = mgr.cleanup_idle_sessions(Duration::from_secs(60));
        assert_eq!(removed, 0);
        assert_eq!(mgr.list_sessions().len(), 1);
    }

    #[tokio::test]
    async fn idle_timeout_selectively_removes_old_sessions() {
        let mgr = AcpSessionManager::new();

        let mut old_entry = make_dummy_entry("old-1", "hermes");
        old_entry.last_used = Instant::now() - Duration::from_secs(120);
        mgr.sessions.insert("hermes".into(), old_entry);

        let fresh_entry = make_dummy_entry("fresh-1", "oracle");
        mgr.sessions.insert("oracle".into(), fresh_entry);

        let removed = mgr.cleanup_idle_sessions(Duration::from_secs(60));
        assert_eq!(removed, 1);
        assert_eq!(mgr.list_sessions().len(), 1);
        assert_eq!(mgr.list_sessions()[0].agent_name, "oracle");
    }

    #[tokio::test]
    async fn idle_timeout_zero_duration_removes_all() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("a".into(), make_dummy_entry("a-1", "a"));
        mgr.sessions
            .insert("b".into(), make_dummy_entry("b-1", "b"));

        let removed = mgr.cleanup_idle_sessions(Duration::from_secs(0));
        assert_eq!(removed, 2);
    }

    #[test]
    fn idle_timeout_no_effect_on_empty_manager() {
        let mgr = AcpSessionManager::new();
        let removed = mgr.cleanup_idle_sessions(Duration::from_secs(300));
        assert_eq!(removed, 0);
    }

    #[tokio::test]
    async fn concurrency_multiple_tasks_share_session() {
        let mgr = Arc::new(AcpSessionManager::new());
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("shared-sess", "hermes"));

        let n_tasks = 8;
        let handles: Vec<_> = (0..n_tasks)
            .map(|i| {
                let m = Arc::clone(&mgr);
                let task_id = format!("conc-task-{i}");
                tokio::spawn(async move {
                    m.add_task("hermes", &task_id);
                    tokio::task::yield_now().await;
                    task_id
                })
            })
            .collect();

        let joined: Vec<Result<String, tokio::task::JoinError>> =
            futures_util::future::join_all(handles).await;
        let collected: Vec<String> = joined.into_iter().map(|r| r.expect("task join")).collect();
        let stored = mgr.get_all_task_ids();

        for tid in &collected {
            assert!(
                stored.contains(tid.as_str()),
                "task {tid} should be visible"
            );
        }
        assert_eq!(
            stored.len(),
            n_tasks,
            "all {n_tasks} tasks should be stored"
        );
        assert_eq!(mgr.list_sessions().len(), 1, "should still be one session");
    }

    #[tokio::test]
    async fn concurrency_concurrent_add_remove_integrity() {
        let mgr = Arc::new(AcpSessionManager::new());
        mgr.sessions.insert(
            "hermes".into(),
            make_dummy_entry("integrity-sess", "hermes"),
        );

        let n_pairs = 10;
        let handles: Vec<_> = (0..n_pairs)
            .map(|i| {
                let m = Arc::clone(&mgr);
                let add_id = format!("add-{i}");
                let remove_id = format!("remove-{i}");
                tokio::spawn(async move {
                    m.add_task("hermes", &add_id);
                    m.add_task("hermes", &remove_id);
                    tokio::task::yield_now().await;
                    m.remove_task("hermes", &remove_id);
                    tokio::task::yield_now().await;
                    (add_id, remove_id)
                })
            })
            .collect();

        let joined: Vec<Result<(String, String), tokio::task::JoinError>> =
            futures_util::future::join_all(handles).await;
        let pairs: Vec<(String, String)> =
            joined.into_iter().map(|r| r.expect("task join")).collect();
        let stored = mgr.get_all_task_ids();

        for (add_id, remove_id) in &pairs {
            assert!(
                stored.contains(add_id.as_str()),
                "added task {add_id} should remain"
            );
            assert!(
                !stored.contains(remove_id.as_str()),
                "removed task {remove_id} should be gone"
            );
        }
        assert_eq!(
            stored.len(),
            n_pairs,
            "exactly {} tasks should remain (adds minus removes)",
            n_pairs
        );
    }

    #[tokio::test]
    async fn concurrency_concurrent_close_preserves_other_sessions() {
        let mgr = Arc::new(AcpSessionManager::new());

        let mut entry_a = make_dummy_entry("sess-a", "hermes");
        entry_a.task_ids.insert("a-1".to_string());
        entry_a.task_ids.insert("a-2".to_string());
        mgr.sessions.insert("hermes".into(), entry_a);

        let mut entry_b = make_dummy_entry("sess-b", "oracle");
        entry_b.task_ids.insert("b-1".to_string());
        entry_b.task_ids.insert("b-2".to_string());
        mgr.sessions.insert("oracle".into(), entry_b);

        let m1 = Arc::clone(&mgr);
        let m2 = Arc::clone(&mgr);

        let h1 = tokio::spawn(async move { m1.close_session("sess-a") });
        let h2 = tokio::spawn(async move {
            m2.add_task("oracle", "b-3");
        });

        let (removed_a_result, _) = tokio::join!(h1, h2);

        let removed_a = removed_a_result.expect("close_session task");
        assert!(removed_a.contains("a-1"));
        assert!(removed_a.contains("a-2"));
        assert_eq!(mgr.list_sessions().len(), 1);
        assert_eq!(mgr.list_sessions()[0].session_id, "sess-b");

        let remaining = mgr.get_all_task_ids();
        assert!(remaining.contains("b-1"));
        assert!(remaining.contains("b-2"));
        assert!(remaining.contains("b-3"));
        assert!(!remaining.contains("a-1"));
        assert!(!remaining.contains("a-2"));
    }

    #[test]
    fn session_status_display_formats_correctly() {
        assert_eq!(SessionStatus::Started.to_string(), "started");
        assert_eq!(SessionStatus::Idle.to_string(), "idle");
        assert_eq!(SessionStatus::Busy.to_string(), "busy");
        assert_eq!(SessionStatus::NeedsInput.to_string(), "needs_input");
        assert_eq!(SessionStatus::Done.to_string(), "done");
        assert_eq!(SessionStatus::Error.to_string(), "error");
        assert_eq!(SessionStatus::Closed.to_string(), "closed");
    }

    #[test]
    fn create_session_event_channel_has_capacity() {
        let (tx, _rx) = create_session_event_channel();
        assert_eq!(tx.max_capacity(), 16);
    }

    #[tokio::test]
    async fn list_sessions_includes_status() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("list-sid", "hermes"));
        mgr.mark_session_busy("hermes");
        let list = mgr.list_sessions();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].status, SessionStatus::Busy);
        assert_eq!(list[0].session_id, "list-sid");
    }

    #[tokio::test]
    async fn mark_session_busy_emits_status_event() {
        let (tx, mut rx) = create_session_event_channel();
        let mut mgr = AcpSessionManager::new();
        mgr.set_event_tx(tx);
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("emit-sid", "hermes"));
        mgr.mark_session_busy("hermes");
        let ev = rx.try_recv().expect("expected status event");
        match ev {
            SessionEvent::Status {
                agent_name,
                session_id,
                status,
                ..
            } => {
                assert_eq!(agent_name, "hermes");
                assert_eq!(session_id, "emit-sid");
                assert_eq!(status, SessionStatus::Busy);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    /// Regression: run_acp sends TaskStarted/UserMessage directly through
    /// `event_sender()` rather than `emit()`. Verify such events reach the
    /// channel wired in main.rs via `set_event_tx`.
    #[tokio::test]
    async fn direct_event_sender_reaches_main_channel() {
        let (tx, mut rx) = create_session_event_channel();
        let mut mgr = AcpSessionManager::new();
        mgr.set_event_tx(tx);
        let mgr = std::sync::Arc::new(mgr);

        // Same access pattern as run_acp:
        let sender = mgr.event_sender().expect("event_tx must be set");
        sender
            .try_send(SessionEvent::TaskStarted {
                agent_name: "hermes".into(),
                session_id: "sid-1".into(),
                task_id: "task-uuid-1".into(),
                task_text: "fix the bug".into(),
            })
            .expect("channel has capacity");

        let ev = rx.recv().await.expect("event must reach the main channel");
        match ev {
            SessionEvent::TaskStarted {
                task_id, task_text, ..
            } => {
                assert_eq!(task_id, "task-uuid-1");
                assert_eq!(task_text, "fix the bug");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn session_entry_debug_contains_fields() {
        let entry = make_dummy_entry("debug-sid", "debug-agent");
        let s = format!("{:?}", entry);
        assert!(s.contains("debug-sid"));
        assert!(s.contains("debug-agent"));
        assert!(s.contains("SessionEntry"));
    }

    #[tokio::test]
    async fn prewarm_agent_delegates_to_get_or_create() {
        use crate::config::AgentConfig;

        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("prewarm-sid", "hermes"));

        let cfg = AgentConfig {
            name: "hermes".to_string(),
            mode: "acp".to_string(),
            command: None,
            acp_command: "/bin/cat".to_string(),
            remote_url: String::new(),
            remote_dir: String::new(),
            remote_session_path: String::new(),
            remote_message_path: String::new(),
            remote_event_path: String::new(),
            remote_api_key: String::new(),
            when_to_use: "test".to_string(),
            prompt: "test".to_string(),
            description: String::new(),
            task_description: String::new(),
        };

        let sid = mgr.prewarm_agent(&cfg).await.unwrap();
        assert_eq!(sid, "prewarm-sid");
    }

    #[tokio::test]
    async fn drain_pending_prewarm_consumes_response_and_clears_flag() {
        let (tx, rx) = mpsc::channel::<JsonRpcMessage>(16);
        let mut entry = make_dummy_entry("drain-sid", "hermes");
        entry.inbound_rx = Arc::new(Mutex::new(rx));
        entry.prewarm_request_id = Some(2);

        let mgr = AcpSessionManager::new();
        mgr.sessions.insert("hermes".into(), entry);

        // A stale warm-up stream: one chunk notification, then the matching response.
        tx.send(JsonRpcMessage::Notification {
            method: "session/update".to_string(),
            params: Some(serde_json::json!({
                "sessionId": "drain-sid",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "I understand. How shall we proceed?"}
                }
            })),
        })
        .await
        .unwrap();
        tx.send(JsonRpcMessage::Response {
            id: 2,
            result: Some(serde_json::json!({"stopReason": "end_turn"})),
            error: None,
        })
        .await
        .unwrap();

        mgr.drain_pending_prewarm("hermes", Duration::from_secs(5))
            .await;

        let entry = mgr.sessions.get("hermes").unwrap().clone();
        assert!(
            entry.prewarm_request_id.is_none(),
            "pending warm-up marker should be cleared once the response is consumed"
        );
        let mut rx = entry.inbound_rx.lock().await;
        assert!(
            rx.try_recv().is_err(),
            "stale warm-up traffic (chunks + response) should be fully drained"
        );
        drop(tx);
    }

    #[tokio::test]
    async fn drain_pending_prewarm_timeout_keeps_flag_for_later_drain() {
        let (tx, rx) = mpsc::channel::<JsonRpcMessage>(16);
        let mut entry = make_dummy_entry("drain-timeout", "hermes");
        entry.inbound_rx = Arc::new(Mutex::new(rx));
        entry.prewarm_request_id = Some(2);

        let mgr = AcpSessionManager::new();
        mgr.sessions.insert("hermes".into(), entry);

        // Response never arrives within the short timeout → the marker must
        // survive so a later `run_acp` drain can still consume the reply.
        mgr.drain_pending_prewarm("hermes", Duration::from_millis(50))
            .await;
        assert!(
            mgr.sessions
                .get("hermes")
                .unwrap()
                .prewarm_request_id
                .is_some(),
            "marker must survive a timed-out drain"
        );

        // Reply arrives late; a subsequent drain consumes it and clears the marker.
        tx.send(JsonRpcMessage::Response {
            id: 2,
            result: Some(serde_json::json!({"stopReason": "end_turn"})),
            error: None,
        })
        .await
        .unwrap();
        mgr.drain_pending_prewarm("hermes", Duration::from_secs(5))
            .await;
        assert!(
            mgr.sessions
                .get("hermes")
                .unwrap()
                .prewarm_request_id
                .is_none(),
            "late drain should consume the warm-up response"
        );
        drop(tx);
    }

    #[tokio::test]
    async fn drain_pending_prewarm_noop_when_no_pending() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("noop-sid", "hermes"));

        mgr.drain_pending_prewarm("hermes", Duration::from_secs(5))
            .await;
        assert!(
            mgr.sessions
                .get("hermes")
                .unwrap()
                .prewarm_request_id
                .is_none(),
            "no-op drain must not change session state"
        );
    }

    #[test]
    fn add_task_ignores_unknown_agent() {
        let mgr = AcpSessionManager::new();
        mgr.add_task("unknown-agent", "some-task");
        assert!(mgr.get_all_task_ids().is_empty());
    }

    #[test]
    fn remove_task_ignores_unknown_agent() {
        let mgr = AcpSessionManager::new();
        mgr.remove_task("unknown-agent", "some-task");
    }

    #[tokio::test]
    async fn remove_task_ignores_unknown_task_id() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("rm-test", "hermes"));
        mgr.add_task("hermes", "existing-task");
        assert_eq!(mgr.get_all_task_ids().len(), 1);
        mgr.remove_task("hermes", "nonexistent-task");
        assert_eq!(mgr.get_all_task_ids().len(), 1);
        assert!(mgr.get_all_task_ids().contains("existing-task"));
    }

    #[tokio::test]
    async fn idle_timeout_future_cutoff_keeps_recent_sessions() {
        let mgr = AcpSessionManager::new();
        let entry = make_dummy_entry("recent-max", "hermes");
        mgr.sessions.insert("hermes".into(), entry);

        let removed = mgr.cleanup_idle_sessions(Duration::from_secs(365 * 24 * 60 * 60));
        assert_eq!(removed, 0);
        assert_eq!(mgr.list_sessions().len(), 1);
    }

    #[tokio::test]
    async fn add_duplicate_task_id_is_idempotent() {
        let mgr = AcpSessionManager::new();
        mgr.sessions
            .insert("hermes".into(), make_dummy_entry("dedup-sid", "hermes"));

        mgr.add_task("hermes", "same-task");
        mgr.add_task("hermes", "same-task");
        assert_eq!(mgr.get_all_task_ids().len(), 1);
    }

    #[tokio::test]
    async fn close_session_returns_task_ids_for_known_session() {
        let mgr = AcpSessionManager::new();
        let mut entry = make_dummy_entry("known-sid", "hermes");
        entry.task_ids.insert("t1".to_string());
        mgr.sessions.insert("hermes".into(), entry);

        let removed = mgr.close_session("known-sid");
        assert!(removed.contains("t1"));
        assert_eq!(removed.len(), 1);
    }

    #[tokio::test]
    async fn close_session_multiple_sessions_only_one_removed() {
        let mgr = AcpSessionManager::new();
        let mut a = make_dummy_entry("a-sid", "hermes");
        a.task_ids.insert("at1".to_string());
        mgr.sessions.insert("hermes".into(), a);

        let mut b = make_dummy_entry("b-sid", "oracle");
        b.task_ids.insert("bt1".to_string());
        mgr.sessions.insert("oracle".into(), b);

        let removed = mgr.close_session("a-sid");
        assert!(removed.contains("at1"));
        assert!(!removed.contains("bt1"));
        assert_eq!(mgr.list_sessions().len(), 1);
        assert_eq!(mgr.list_sessions()[0].session_id, "b-sid");
    }

    #[tokio::test]
    async fn session_info_created_at_equals_last_used_initially() {
        let entry = make_dummy_entry("info-check", "hermes");
        assert!(entry.created_at <= entry.last_used);
    }
}
