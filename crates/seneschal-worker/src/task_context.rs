//! Task-scoped context for concierge tools.
//!
//! The worker runs each task in its own Tokio task, so a task-local scope lets
//! tools correlate publications with the authoritative task id without ever
//! trusting an LLM-provided identifier.

use std::future::Future;

tokio::task_local! {
    static CURRENT_TASK: TaskScope;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskScope {
    pub task_id: String,
    pub task_label: String,
}

/// Run a worker task future inside its task-scoped publication context.
pub async fn scope_task<F>(task_id: String, task_label: String, future: F) -> F::Output
where
    F: Future,
{
    CURRENT_TASK
        .scope(
            TaskScope {
                task_id,
                task_label,
            },
            future,
        )
        .await
}

/// Current task, or `None` outside a worker task (for example direct tool use).
pub fn current_task_scope() -> Option<TaskScope> {
    CURRENT_TASK.try_with(Clone::clone).ok()
}
