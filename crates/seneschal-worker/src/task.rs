//! Task lifecycle bookkeeping for the native deep worker (concierge).
//!
//! The registry owns both in-flight and recently finished tasks so the voice
//! model can answer `status` questions without relying on agent-name string
//! prefixes. Cancellation is tracked per task: cancelling one delegation must
//! never poison subsequent work.

use std::time::{Duration, Instant};

use dashmap::DashMap;
use tokio_util::sync::CancellationToken;

/// Maximum number of finished tasks kept for `status` queries.
const MAX_FINISHED_TASKS: usize = 32;

/// Lifecycle state of one native task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    /// Registered but the spawned future has not started yet.
    Queued,
    /// The concierge LLM is reasoning with native tools.
    RunningNative,
    /// An awaitable handoff to an external specialist is in flight.
    AwaitingSpecialist,
    /// The task is waiting for a user answer/permission.
    WaitingForInput,
    /// Finished with a user-facing answer.
    Completed,
    /// Finished with an error.
    Failed,
    /// Cancelled explicitly by the user.
    Cancelled,
    /// Exceeded the configured task timeout.
    TimedOut,
}

impl TaskState {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::TimedOut
        )
    }

    fn label(self) -> &'static str {
        match self {
            Self::Queued => "en cola",
            Self::RunningNative => "ejecutando",
            Self::AwaitingSpecialist => "en el taller",
            Self::WaitingForInput => "esperando respuesta",
            Self::Completed => "completada",
            Self::Failed => "fallida",
            Self::Cancelled => "cancelada",
            Self::TimedOut => "agotada",
        }
    }
}

/// Terminal outcome of one task.
#[derive(Debug, Clone)]
pub struct TaskOutcome {
    pub state: TaskState,
    pub text: String,
}

impl TaskOutcome {
    pub fn completed(text: impl Into<String>) -> Self {
        Self {
            state: TaskState::Completed,
            text: text.into(),
        }
    }

    pub fn failed(text: impl Into<String>) -> Self {
        Self {
            state: TaskState::Failed,
            text: text.into(),
        }
    }

    pub fn cancelled() -> Self {
        Self {
            state: TaskState::Cancelled,
            text: "[Tarea cancelada.]".to_string(),
        }
    }

    pub fn timed_out(text: impl Into<String>) -> Self {
        Self {
            state: TaskState::TimedOut,
            text: text.into(),
        }
    }
}

/// Result of a cancellation request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelResult {
    Cancelled,
    NotFound,
    AlreadyFinished,
}

/// One tracked task.
#[derive(Debug)]
pub struct TaskRecord {
    pub task_id: String,
    pub task_text: String,
    pub state: TaskState,
    pub route: Option<String>,
    pub created_at: Instant,
    pub started_at: Option<Instant>,
    pub finished_at: Option<Instant>,
    pub result: Option<String>,
    pub cancel: CancellationToken,
}

impl TaskRecord {
    fn age_secs(&self) -> u64 {
        match self.finished_at {
            Some(finished) => finished.elapsed().as_secs(),
            None => self.created_at.elapsed().as_secs(),
        }
    }

    fn short_task(&self) -> String {
        self.task_text.chars().take(80).collect()
    }
}

/// In-memory task registry shared by the engine and the control tool.
#[derive(Debug, Default)]
pub struct TaskRegistry {
    tasks: DashMap<String, TaskRecord>,
}

impl TaskRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a task synchronously, before spawning its future. This closes
    /// the status/cancel race where an immediate command could miss the task.
    pub fn insert(&self, task_id: String, task_text: String) -> CancellationToken {
        let cancel = CancellationToken::new();
        self.tasks.insert(
            task_id.clone(),
            TaskRecord {
                task_id,
                task_text,
                state: TaskState::Queued,
                route: None,
                created_at: Instant::now(),
                started_at: None,
                finished_at: None,
                result: None,
                cancel: cancel.clone(),
            },
        );
        self.trim_finished();
        cancel
    }

    /// IDs of tasks that have not reached a terminal state.
    pub fn active_task_ids(&self) -> Vec<String> {
        self.tasks
            .iter()
            .filter(|entry| !entry.value().state.is_terminal())
            .map(|entry| entry.key().clone())
            .collect()
    }

    /// Number of tasks that can still produce work.
    pub fn active_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|entry| !entry.value().state.is_terminal())
            .count()
    }

    /// Move an active task to a new non-terminal state.
    pub fn set_state(&self, task_id: &str, state: TaskState) {
        if state.is_terminal() {
            return;
        }
        if let Some(mut record) = self.tasks.get_mut(task_id) {
            if record.state.is_terminal() {
                return;
            }
            record.state = state;
            if record.started_at.is_none() {
                record.started_at = Some(Instant::now());
            }
        }
    }

    /// Record the external specialist selected for this task.
    pub fn set_route(&self, task_id: &str, specialist: &str) {
        if let Some(mut record) = self.tasks.get_mut(task_id)
            && !record.state.is_terminal()
        {
            record.route = Some(specialist.to_string());
        }
    }

    /// Finish a task. An explicit cancellation wins over a late loop result.
    pub fn finish(&self, task_id: &str, outcome: TaskOutcome) {
        if let Some(mut record) = self.tasks.get_mut(task_id) {
            if matches!(record.state, TaskState::Cancelled | TaskState::TimedOut) {
                record.result = Some(record.result.clone().unwrap_or(outcome.text));
            } else {
                record.state = outcome.state;
                record.result = Some(outcome.text);
            }
            if record.state.is_terminal() {
                record.finished_at.get_or_insert_with(Instant::now);
            }
        }
        self.trim_finished();
    }

    /// Cancel one task only.
    pub fn cancel(&self, task_id: &str) -> CancelResult {
        if let Some(mut record) = self.tasks.get_mut(task_id) {
            if record.state.is_terminal() {
                return CancelResult::AlreadyFinished;
            }
            record.cancel.cancel();
            record.state = TaskState::Cancelled;
            record.finished_at = Some(Instant::now());
            return CancelResult::Cancelled;
        }
        CancelResult::NotFound
    }

    /// Cancel every task that is still active. Returns how many were cancelled.
    pub fn cancel_all(&self) -> usize {
        let ids: Vec<String> = self
            .tasks
            .iter()
            .filter(|entry| !entry.value().state.is_terminal())
            .map(|entry| entry.key().clone())
            .collect();
        let mut cancelled = 0;
        for id in ids {
            if self.cancel(&id) == CancelResult::Cancelled {
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Mark a task as timed out and fire its cancellation token so nested
    /// specialist work observes the timeout instead of outliving the task.
    pub fn mark_timed_out(&self, task_id: &str) -> bool {
        if let Some(mut record) = self.tasks.get_mut(task_id) {
            if record.state.is_terminal() {
                return false;
            }
            record.cancel.cancel();
            record.state = TaskState::TimedOut;
            record.finished_at = Some(Instant::now());
            return true;
        }
        false
    }

    /// Human-readable status. With an id, reports that task only.
    pub fn status(&self, task_id: Option<&str>) -> String {
        if let Some(id) = task_id {
            return match self.tasks.get(id) {
                Some(record) => format!(
                    "[Tarea {id}: {} — {}s{} — {}]",
                    record.state.label(),
                    record.age_secs(),
                    record
                        .route
                        .as_ref()
                        .map(|route| format!(", ruta={route}"))
                        .unwrap_or_default(),
                    record.short_task()
                ),
                None => format!("[No existe ninguna tarea con id {id}.]"),
            };
        }

        let mut records: Vec<TaskRecord> = self
            .tasks
            .iter()
            .map(|entry| TaskRecord {
                task_id: entry.value().task_id.clone(),
                task_text: entry.value().task_text.clone(),
                state: entry.value().state,
                route: entry.value().route.clone(),
                created_at: entry.value().created_at,
                started_at: entry.value().started_at,
                finished_at: entry.value().finished_at,
                result: None,
                cancel: entry.value().cancel.clone(),
            })
            .collect();
        records.sort_by_key(|record| record.created_at);
        records.reverse();

        if records.is_empty() {
            return "[El conserje no tiene ninguna tarea activa ni reciente.]".to_string();
        }

        let active = records
            .iter()
            .filter(|record| !record.state.is_terminal())
            .count();
        let header = if active == 0 {
            format!(
                "[El conserje no tiene ninguna tarea activa; {} tarea(s) reciente(s):]",
                records.len()
            )
        } else {
            format!(
                "[El conserje tiene {active} tarea(s) activa(s); {} en total:]",
                records.len()
            )
        };
        let mut lines = vec![header];
        for record in records.iter().take(20) {
            lines.push(format!(
                "- {}: {} ({}s{}) — {}",
                record.task_id,
                record.state.label(),
                record.age_secs(),
                record
                    .route
                    .as_ref()
                    .map(|route| format!(", ruta={route}"))
                    .unwrap_or_default(),
                record.short_task()
            ));
        }
        lines.join("\n")
    }

    /// Current state, used by tests and the engine.
    pub fn state(&self, task_id: &str) -> Option<TaskState> {
        self.tasks.get(task_id).map(|record| record.state)
    }

    /// Route recorded for a task, used by tests.
    pub fn route(&self, task_id: &str) -> Option<String> {
        self.tasks
            .get(task_id)
            .and_then(|record| record.route.clone())
    }

    /// Keep the registry bounded without evicting running work.
    fn trim_finished(&self) {
        if self.tasks.len() <= MAX_FINISHED_TASKS {
            return;
        }
        let mut finished: Vec<(String, Instant)> = self
            .tasks
            .iter()
            .filter(|entry| entry.value().state.is_terminal())
            .map(|entry| (entry.key().clone(), entry.value().created_at))
            .collect();
        finished.sort_by_key(|(_, created)| *created);
        let excess = self.tasks.len().saturating_sub(MAX_FINISHED_TASKS);
        for (id, _) in finished.into_iter().take(excess) {
            self.tasks.remove(&id);
        }
    }
}

/// Format a cancellation result for the voice-facing control tool.
pub fn format_cancel_result(task_id: &str, result: CancelResult) -> String {
    match result {
        CancelResult::Cancelled => format!("[Tarea {task_id} cancelada.]"),
        CancelResult::NotFound => format!("[No existe ninguna tarea con id {task_id}.]"),
        CancelResult::AlreadyFinished => {
            format!("[La tarea {task_id} ya había terminado; no hay nada que cancelar.]")
        }
    }
}

/// Convenience for tests and diagnostics.
pub fn elapsed_since(instant: Instant) -> Duration {
    instant.elapsed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserted_task_is_active_immediately() {
        let registry = TaskRegistry::new();
        let token = registry.insert("t1".into(), "leer un fichero".into());
        assert_eq!(registry.active_count(), 1);
        assert_eq!(registry.state("t1"), Some(TaskState::Queued));
        assert!(!token.is_cancelled());
    }

    #[test]
    fn cancel_specific_task_does_not_touch_others() {
        let registry = TaskRegistry::new();
        registry.insert("a".into(), "a".into());
        registry.insert("b".into(), "b".into());
        assert_eq!(registry.cancel("a"), CancelResult::Cancelled);
        assert_eq!(registry.state("a"), Some(TaskState::Cancelled));
        assert_eq!(registry.state("b"), Some(TaskState::Queued));
        assert_eq!(registry.active_count(), 1);
    }

    #[test]
    fn cancel_all_is_explicit() {
        let registry = TaskRegistry::new();
        registry.insert("a".into(), "a".into());
        registry.insert("b".into(), "b".into());
        assert_eq!(registry.cancel_all(), 2);
        assert_eq!(registry.active_count(), 0);
    }

    #[test]
    fn terminal_tasks_are_reported_by_status() {
        let registry = TaskRegistry::new();
        registry.insert("t1".into(), "analizar repo".into());
        registry.set_route("t1", "opencode");
        registry.finish("t1", TaskOutcome::completed("hecho"));
        let status = registry.status(None);
        assert!(status.contains("t1"));
        assert!(status.contains("completada"));
        assert!(status.contains("ruta=opencode"));
        assert!(status.contains("ninguna tarea activa"));
    }

    #[test]
    fn timeout_fires_cancellation_token() {
        let registry = TaskRegistry::new();
        let token = registry.insert("slow".into(), "slow".into());
        assert!(registry.mark_timed_out("slow"));
        assert!(token.is_cancelled());
        assert_eq!(registry.state("slow"), Some(TaskState::TimedOut));
    }

    #[test]
    fn explicit_cancel_wins_over_late_completion() {
        let registry = TaskRegistry::new();
        registry.insert("t".into(), "t".into());
        registry.cancel("t");
        registry.finish("t", TaskOutcome::completed("late"));
        assert_eq!(registry.state("t"), Some(TaskState::Cancelled));
    }
}
