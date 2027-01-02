//! Task-scoped context for concierge tools.
//!
//! The worker runs each task in its own Tokio task, so a task-local scope lets
//! tools correlate publications with the authoritative task id without ever
//! trusting an LLM-provided identifier.

use std::future::Future;

use seneschal_common::action_policy::ContentOrigin;

tokio::task_local! {
    static CURRENT_TASK: TaskScope;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskScope {
    pub task_id: String,
    pub task_label: String,
}

/// Run a worker task future inside its task-scoped publication context and a
/// shared action-policy provenance scope (issue #60).
pub async fn scope_task<F>(task_id: String, task_label: String, future: F) -> F::Output
where
    F: Future,
{
    scope_task_with_origin(task_id, task_label, None, future).await
}

/// Like [`scope_task`], but marks the task as derived from an untrusted
/// source (for example Buzz inbound messages).
pub async fn scope_task_with_origin<F>(
    task_id: String,
    task_label: String,
    initial_origin: Option<ContentOrigin>,
    future: F,
) -> F::Output
where
    F: Future,
{
    let provenance_id = task_id.clone();
    seneschal_common::action_policy::scope_provenance(
        Some(provenance_id),
        initial_origin,
        async move {
            CURRENT_TASK
                .scope(
                    TaskScope {
                        task_id,
                        task_label,
                    },
                    future,
                )
                .await
        },
    )
    .await
}

/// Current task, or `None` outside a worker task (for example direct tool use).
pub fn current_task_scope() -> Option<TaskScope> {
    CURRENT_TASK.try_with(Clone::clone).ok()
}
