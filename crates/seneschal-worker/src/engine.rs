//! Deep worker engine: a background tool-calling loop against a secondary,
//! thinking-capable LLM endpoint.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use seneschal_common::config::Config;
use seneschal_common::db::delegations::{
    DelegationContext, DelegationKind, DelegationStatus, NewDelegation,
};
use seneschal_common::events::ProactiveEvent;
use seneschal_common::tools::ToolRegistry;
use seneschal_core::llm::{LlmProvider, RequestOptions, StreamToken};
use seneschal_presentation::{DocumentOrigin, PresentationService};

use crate::context::{
    ContextProviderSlot, TaskContextProvider, TaskContextSnapshot, render_system_context,
    render_task_message,
};
use crate::task::{CancelResult, TaskOutcome, TaskRegistry, TaskState, format_cancel_result};

/// Maximum corrective retries after a model emits malformed tool JSON or
/// textual/XML pseudo-tool-calls instead of a final answer. Retries are
/// bounded so a model stuck in that mode fails cleanly.
const MAX_MALFORMED_TOOL_RETRIES: usize = 2;
const MAX_TEXTUAL_TOOL_CALL_RETRIES: usize = 2;

fn malformed_tool_retry_prompt(tools: &[String]) -> String {
    format!(
        "La llamada anterior a {} no se ejecutó porque sus argumentos JSON estaban truncados o no eran válidos, y no se ha reenviado al servidor. Repite solo si sigue haciendo falta, con JSON válido y argumentos más breves; por ejemplo, para present_content resume el documento o publícalo en varias actualizaciones. Si ya tienes suficiente información, responde con la conclusión final hablada.",
        tools.join(", ")
    )
}

/// Detect model tool-call syntax leaked into `content` instead of structured
/// `tool_calls`. Some backends stop parsing tool syntax when tools are stripped
/// for the forced final iteration, returning XML or DeepSeek DSML (written with
/// fullwidth vertical bars) as plain text.
fn looks_like_textual_tool_call(text: &str) -> bool {
    let lower = text.to_lowercase();
    let normalized = lower
        .replace('｜', "|")
        .replace('＜', "<")
        .replace('＞', ">");
    let compact: String = normalized
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();

    let starts_marker = compact.starts_with("<tool_calls")
        || compact.starts_with("<tool_call")
        || compact.starts_with("<function_call")
        || compact.starts_with("<function=")
        || compact.starts_with("<invokename=")
        || compact.starts_with("<|tool_call");
    let dsml_marker = compact.contains("<|dsml|")
        && (compact.contains("invoke")
            || compact.contains("call")
            || compact.contains("parameter")
            || compact.contains("function"));
    let paired_markers = (compact.contains("<tool_calls") && compact.contains("<invoke"))
        || (compact.contains("<tool_call") && compact.contains("<parameter"))
        || (compact.contains("<function_call") && compact.contains("<function"));
    starts_marker || dsml_marker || paired_markers || compact.contains("<|tool_call|>")
}

fn textual_tool_call_retry_prompt(tools_available: bool) -> &'static str {
    if tools_available {
        "La respuesta anterior escribió una llamada a herramienta como texto/XML en content en lugar de emitir tool_calls estructurados y no se ejecutó. Si necesitas una herramienta, emite tool_calls estructurados válidos; si ya tienes suficiente información, responde ahora con la conclusión final en texto plano, sin XML."
    } else {
        "La respuesta anterior escribió una llamada a herramienta como texto/XML, pero ya no puedes usar herramientas en esta tarea. Responde ahora con la conclusión final en texto plano, sin XML ni llamadas a herramientas, usando los resultados ya obtenidos."
    }
}

/// How the worker's thinking coexists with tool definitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingMode {
    /// Two inferences: a thinking-only plan step (no tools), then a tool loop
    /// without thinking that follows the plan. Default — zero Jinja risk.
    External,
    /// Single loop sending `chat_template_kwargs` alongside tools. Opt-in:
    /// only valid on backends verified to support both (vLLM with
    /// `--enable-reasoning --reasoning-parser`).
    Inline,
}

impl ThinkingMode {
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        match s {
            "external" => Ok(Self::External),
            "inline" => Ok(Self::Inline),
            other => anyhow::bail!(
                "Invalid deep worker thinking mode '{other}' (expected 'external' or 'inline')"
            ),
        }
    }
}

/// Tunables for the engine, built from the `deep_worker_*` config block.
#[derive(Debug, Clone)]
pub struct DeepWorkerParams {
    pub system_prompt: String,
    pub thinking: bool,
    pub thinking_mode: ThinkingMode,
    pub max_iterations: usize,
    pub timeout: Duration,
}

impl DeepWorkerParams {
    pub fn from_config(config: &Config) -> Self {
        Self {
            system_prompt: config.deep_worker_system_prompt.clone(),
            thinking: config.deep_worker_thinking,
            thinking_mode: ThinkingMode::parse(&config.deep_worker_thinking_mode)
                .expect("config validation rejects invalid DEEP_WORKER_THINKING_MODE"),
            max_iterations: config.deep_worker_max_iterations.max(1) as usize,
            timeout: Duration::from_millis(config.deep_worker_timeout_ms.max(1)),
        }
    }
}

/// Only the explicit error prefixes produced by the worker engine classify as
/// failures when text classification is needed. A legitimate answer can start
/// with "Deep worker" (for example "Deep worker completó el análisis").
#[cfg(test)]
fn is_worker_failure(result: &str) -> bool {
    result.starts_with("Deep worker error:") || result.starts_with("Deep worker timeout:")
}

/// Progress events emitted by running worker tasks.
///
/// Forwarded by the binary into the ACP `SessionEvent` channel (agent name
/// `deep_worker`) so the existing TUI/Control bridge displays worker rows
/// without new variants.
#[derive(Debug, Clone)]
pub enum WorkerEvent {
    TaskStarted {
        task_id: String,
        task_text: String,
    },
    ToolCall {
        task_id: String,
        tool_name: String,
    },
    ToolResult {
        task_id: String,
        tool_name: String,
        result: String,
    },
    Thinking {
        task_id: String,
        text: String,
    },
    /// The concierge selected an external specialist.
    RouteSelected {
        task_id: String,
        specialist: String,
    },
    Done {
        task_id: String,
    },
    Cancelled {
        task_id: String,
    },
    Failed {
        task_id: String,
        message: String,
    },
    TimedOut {
        task_id: String,
        message: String,
    },
}

/// The native deep worker (issue #236).
///
/// Owns a secondary `LlmProvider`, a dedicated `ToolRegistry` (the pool the
/// voice model never sees) and a task map. `spawn_task` returns immediately
/// with a task id; the result is delivered later through the standard
/// `ProactiveEvent::AgentResult` announcement flow (single narration,
/// voice history untouched by the worker's tool exchanges).
pub struct DeepWorkerEngine {
    provider: Arc<dyn LlmProvider>,
    tools: Arc<Mutex<ToolRegistry>>,
    proactive_tx: mpsc::Sender<ProactiveEvent>,
    event_tx: mpsc::Sender<WorkerEvent>,
    params: DeepWorkerParams,
    /// Specialist catalogue section. Set/updated by the binary after wiring and
    /// read at task start.
    extra_sections: Mutex<String>,
    /// Optional provider for personal context and recent conversation. The
    /// binary installs it after the context stores and voice session exist.
    context_provider: ContextProviderSlot,
    /// In-flight plus recently finished task records.
    tasks: TaskRegistry,
    /// Concurrency gate for external-origin tasks (Buzz). Voice delegations
    /// are never throttled by this limit.
    external_limit: Arc<Semaphore>,
    /// Optional Presentation Board. When installed, successful tasks submit
    /// their full text fallback unless they already published rich content.
    presentation: Mutex<Option<Arc<PresentationService>>>,
    /// Optional durable delegation ledger (issue #8). When set, Running is
    /// persisted before a task is registered/spawned, its terminal outcome is
    /// persisted before any runtime event or proactive announcement, and the
    /// terminal runtime event is authorized by a one-shot ledger claim.
    delegation: Mutex<Option<DelegationContext>>,
}

impl DeepWorkerEngine {
    /// Create the engine. Returns it behind an `Arc` plus the receiver end
    /// of the progress-event channel (consumed once by the binary).
    pub fn new(
        provider: Arc<dyn LlmProvider>,
        tools: Arc<Mutex<ToolRegistry>>,
        proactive_tx: mpsc::Sender<ProactiveEvent>,
        params: DeepWorkerParams,
    ) -> (Arc<Self>, mpsc::Receiver<WorkerEvent>) {
        // Generous capacity: progress events are best-effort (try_send).
        let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>(256);
        let engine = Arc::new(Self {
            provider,
            tools,
            proactive_tx,
            event_tx,
            params,
            extra_sections: Mutex::new(String::new()),
            context_provider: Mutex::new(None),
            tasks: TaskRegistry::new(),
            external_limit: Arc::new(Semaphore::new(1)),
            presentation: Mutex::new(None),
            delegation: Mutex::new(None),
        });
        (engine, event_rx)
    }

    /// Append extra prompt sections (specialist catalogue).
    pub fn set_extra_sections(&self, sections: String) {
        *self.extra_sections.lock().unwrap() = sections;
    }

    /// Install the per-task context provider after personal context and the
    /// voice session have been initialized by the binary.
    pub fn set_context_provider(&self, provider: Arc<dyn TaskContextProvider>) {
        *self.context_provider.lock().unwrap() = Some(provider);
    }

    /// Clear the context provider (tests/shutdown).
    #[allow(dead_code)]
    pub fn clear_context_provider(&self) {
        *self.context_provider.lock().unwrap() = None;
    }

    /// Set how many external-origin tasks may run concurrently. Must be called
    /// before the first external task is submitted (startup wiring).
    pub fn set_external_concurrency(&self, max: usize) {
        let target = max.max(1);
        let current = self.external_limit.available_permits();
        if target > current {
            self.external_limit.add_permits(target - current);
        }
    }

    /// Install the optional Presentation Board service. Called once during
    /// startup before tasks are accepted.
    pub fn set_presentation_service(&self, service: Arc<PresentationService>) {
        *self.presentation.lock().unwrap() = Some(service);
    }

    /// Attach the durable delegation ledger (issue #8).
    pub fn set_delegation_context(&self, context: DelegationContext) {
        *self.delegation.lock().unwrap() = Some(context);
    }

    pub fn delegation_context(&self) -> Option<DelegationContext> {
        self.delegation.lock().unwrap().clone()
    }

    /// Number of tasks that can still produce work.
    pub fn active_count(&self) -> usize {
        self.tasks.active_count()
    }

    /// Cancel every running task. Persists `Cancelled` *before* cancelling
    /// each runtime token; if the durable write fails the task is left running
    /// rather than claiming a cancellation that may not survive a restart.
    pub async fn cancel_all(&self) -> usize {
        let delegation = self.delegation_context();
        let mut cancelled = 0;
        for task_id in self.tasks.active_task_ids() {
            if let Some(ctx) = &delegation
                && let Err(e) = ctx
                    .ledger
                    .cancel_delegation(&task_id, "cancelled by user")
                    .await
            {
                warn!(
                    target: "deep_worker",
                    "failed to persist cancellation for task {task_id}: {e}"
                );
                continue;
            }
            if self.tasks.cancel(&task_id) == CancelResult::Cancelled {
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Cancel every active task and format the confirmation for voice.
    pub async fn cancel_active(&self) -> String {
        let cancelled = self.cancel_all().await;
        if cancelled == 0 {
            "[El conserje no tiene ninguna tarea activa que cancelar.]".to_string()
        } else {
            format!("[Canceladas {cancelled} tarea(s) del conserje.]")
        }
    }

    /// Cancel one task by id, persisting `Cancelled` before firing the token.
    pub async fn cancel_task(&self, task_id: &str) -> String {
        if let Some(ctx) = &self.delegation_context()
            && let Err(e) = ctx
                .ledger
                .cancel_delegation(task_id, "cancelled by user")
                .await
        {
            return format!("Error: no se pudo persistir la cancelación: {e}");
        }
        let result: CancelResult = self.tasks.cancel(task_id);
        format_cancel_result(task_id, result)
    }

    /// Human-readable task status, optionally scoped to one id.
    pub fn status(&self, task_id: Option<&str>) -> String {
        self.tasks.status(task_id)
    }

    /// Persist the `Running` row before dispatch (fail closed).
    async fn start_delegation(&self, task_id: &str, objective: &str) -> anyhow::Result<()> {
        if let Some(ctx) = self.delegation_context() {
            let new = NewDelegation::voice(
                task_id,
                "deep_worker",
                DelegationKind::DeepWorker,
                &ctx,
                objective,
            );
            ctx.ledger.start_delegation(&new).await?;
        }
        Ok(())
    }

    /// Launch a voice task in the background. Returns the task id immediately.
    ///
    /// With a delegation ledger attached, the `Running` row is persisted
    /// before the Tokio task is spawned; a persistence failure aborts the
    /// dispatch (fail closed).
    pub async fn spawn_task_checked(self: &Arc<Self>, task: String) -> anyhow::Result<String> {
        let task_id = Uuid::new_v4().to_string();
        self.start_delegation(&task_id, &task).await?;
        self.spawn_registered_task(task_id.clone(), task.clone(), task, None, false);
        Ok(task_id)
    }

    /// Legacy/helper wrapper: logs dispatch persistence failures instead of
    /// returning them. Production callers use [`Self::spawn_task_checked`].
    pub async fn spawn_task(self: &Arc<Self>, task: String) -> String {
        match self.spawn_task_checked(task).await {
            Ok(id) => id,
            Err(e) => {
                warn!(target: "deep_worker", "delegation persistence failed: {e}");
                format!("Deep worker error: no se pudo registrar la tarea: {e}")
            }
        }
    }

    /// Launch a task originating outside the voice turn (Buzz).
    ///
    /// `task_prompt` is the full LLM input, `task_label` is the short
    /// secret-free row shown in status/TUI, and `announcement_prefix` gives the
    /// user the channel/author context when the result is spoken. External
    /// tasks share a separate concurrency limit and never throttle voice work.
    pub async fn spawn_external_task_checked(
        self: &Arc<Self>,
        task_prompt: String,
        task_label: String,
        announcement_prefix: String,
    ) -> anyhow::Result<String> {
        let task_id = Uuid::new_v4().to_string();
        self.start_delegation(&task_id, &task_label).await?;
        self.spawn_registered_task(
            task_id.clone(),
            task_prompt,
            task_label,
            Some(announcement_prefix),
            true,
        );
        Ok(task_id)
    }

    /// Legacy wrapper for external tasks; production uses the checked form.
    pub async fn spawn_external_task(
        self: &Arc<Self>,
        task_prompt: String,
        task_label: String,
        announcement_prefix: String,
    ) -> String {
        match self
            .spawn_external_task_checked(task_prompt, task_label, announcement_prefix)
            .await
        {
            Ok(id) => id,
            Err(e) => {
                warn!(target: "deep_worker", "external task persistence failed: {e}");
                String::new()
            }
        }
    }

    fn spawn_registered_task(
        self: &Arc<Self>,
        task_id: String,
        task_prompt: String,
        task_label: String,
        announcement_prefix: Option<String>,
        external: bool,
    ) {
        let cancel = self.tasks.insert(task_id.clone(), task_label.clone());
        let engine = Arc::clone(self);
        let spawned_task_id = task_id;
        if external {
            let cancel_wait = cancel.clone();
            let limit = Arc::clone(&self.external_limit);
            tokio::spawn(async move {
                let permit = tokio::select! {
                    _ = cancel_wait.cancelled() => {
                        if engine
                            .persist_and_claim_terminal(
                                &spawned_task_id,
                                TaskState::Cancelled,
                                "[Tarea cancelada.]",
                            )
                            .await
                        {
                            engine.emit(WorkerEvent::Cancelled {
                                task_id: spawned_task_id.clone(),
                            });
                        }
                        return;
                    }
                    permit = limit.acquire_owned() => permit,
                };
                let Ok(_permit) = permit else {
                    let message =
                        "Deep worker error: el límite de tareas externas está cerrado.".to_string();
                    if engine
                        .persist_and_claim_terminal(&spawned_task_id, TaskState::Failed, &message)
                        .await
                    {
                        engine.emit(WorkerEvent::Failed {
                            task_id: spawned_task_id.clone(),
                            message,
                        });
                    }
                    return;
                };
                let scope_label = task_label.clone();
                let scope_id = spawned_task_id.clone();
                crate::task_context::scope_task_with_origin(
                    scope_id,
                    scope_label,
                    Some(seneschal_common::action_policy::ContentOrigin::Buzz),
                    async move {
                        engine
                            .run_task(
                                spawned_task_id,
                                task_prompt,
                                task_label,
                                announcement_prefix,
                                cancel,
                            )
                            .await;
                    },
                )
                .await;
            });
        } else {
            let scope_label = task_label.clone();
            let scope_id = spawned_task_id.clone();
            tokio::spawn(async move {
                crate::task_context::scope_task(scope_id, scope_label, async move {
                    engine
                        .run_task(
                            spawned_task_id,
                            task_prompt,
                            task_label,
                            announcement_prefix,
                            cancel,
                        )
                        .await;
                })
                .await;
            });
        }
    }

    /// Persist the terminal outcome and atomically claim its one-shot runtime
    /// event. Returns `true` only for the caller authorized to emit and
    /// announce; an already-cancelled row can still authorize once because
    /// `Cancelled` is persisted before the token, while duplicate finishes
    /// (including repeated cancellations) are suppressed by the claim.
    async fn persist_and_claim_terminal(
        &self,
        task_id: &str,
        state: TaskState,
        result: &str,
    ) -> bool {
        let Some(ctx) = self.delegation_context() else {
            return true;
        };
        let persisted = match state {
            TaskState::Cancelled => match ctx
                .ledger
                .cancel_delegation(task_id, "deep worker cancelled")
                .await
            {
                Ok(true) => true,
                Ok(false) => match ctx.ledger.get_delegation(task_id).await {
                    Ok(Some(row)) if row.status == DelegationStatus::Cancelled => true,
                    Ok(_) => false,
                    Err(e) => {
                        warn!(
                            target: "deep_worker",
                            "failed to reload cancelled task {task_id}: {e}"
                        );
                        false
                    }
                },
                Err(e) => {
                    warn!(
                        target: "deep_worker",
                        "failed to persist cancellation for task {task_id}: {e}"
                    );
                    false
                }
            },
            TaskState::Failed | TaskState::TimedOut => {
                match ctx
                    .ledger
                    .fail_delegation(task_id, result, Some(result))
                    .await
                {
                    Ok(persisted) => persisted,
                    Err(e) => {
                        warn!(
                            target: "deep_worker",
                            "failed to persist terminal outcome for task {task_id}: {e}"
                        );
                        false
                    }
                }
            }
            _ => match ctx.ledger.complete_delegation(task_id, result).await {
                Ok(persisted) => persisted,
                Err(e) => {
                    warn!(
                        target: "deep_worker",
                        "failed to persist terminal outcome for task {task_id}: {e}"
                    );
                    false
                }
            },
        };
        if !persisted {
            info!(
                target: "deep_worker",
                "duplicate finish for task {task_id}; result already recorded"
            );
            return false;
        }
        match ctx.ledger.claim_terminal_event(task_id).await {
            Ok(claimed) => claimed,
            Err(e) => {
                warn!(
                    target: "deep_worker",
                    "failed to claim terminal event for task {task_id}: {e}"
                );
                false
            }
        }
    }

    async fn run_task(
        &self,
        task_id: String,
        task_prompt: String,
        task_label: String,
        announcement_prefix: Option<String>,
        cancel: CancellationToken,
    ) {
        if cancel.is_cancelled() {
            if self
                .persist_and_claim_terminal(&task_id, TaskState::Cancelled, "[Tarea cancelada.]")
                .await
            {
                self.emit(WorkerEvent::Cancelled {
                    task_id: task_id.clone(),
                });
            }
            return;
        }

        self.tasks.set_state(&task_id, TaskState::RunningNative);
        self.emit(WorkerEvent::TaskStarted {
            task_id: task_id.clone(),
            task_text: task_label.clone(),
        });
        info!(target: "deep_worker", "task started (id={task_id}): {task_label}");

        // Cancellation semantics: a dispatched task is detached from the
        // conversation (barge-in does not cancel it). The explicit control
        // tool, the task timeout and process exit are the only cancel sources.
        let loop_cancel = cancel.child_token();
        let outcome = match tokio::time::timeout(
            self.params.timeout,
            self.run_loop(&task_id, &task_prompt, loop_cancel.clone()),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(_) => {
                // The timeout future was dropped above. Fire BOTH tokens so a
                // nested specialist spawned by RunAgentNestedTool observes the
                // timeout instead of outliving the native task.
                cancel.cancel();
                loop_cancel.cancel();
                if !self.tasks.mark_timed_out(&task_id) {
                    // An explicit cancel won the race: do not report a timeout
                    // for a task the user already cancelled.
                    TaskOutcome::cancelled()
                } else {
                    warn!(target: "deep_worker", "task timed out (id={task_id})");
                    let message = format!(
                        "Deep worker timeout: la tarea excedió el límite de {}s.",
                        self.params.timeout.as_secs()
                    );
                    TaskOutcome::timed_out(message)
                }
            }
        };

        self.tasks.finish(&task_id, outcome.clone());
        // Re-read the registry state: an explicit cancel can win while the loop
        // is finishing, and it must suppress the late result announcement.
        let terminal_state = self.tasks.state(&task_id).unwrap_or(outcome.state);
        // Staging files are only an ephemeral handoff into the board's bounded
        // memory store; remove any leftovers once the task is terminal.
        if let Some(service) = self.presentation.lock().unwrap().clone() {
            service.cleanup_task_staging(&task_id);
        }

        // A completed external task carries its deterministic source envelope
        // so the spoken result identifies the Buzz channel and author. Errors
        // and timeouts keep their machine-readable prefixes so the pipeline's
        // error classification still works.
        let result = if terminal_state == TaskState::Cancelled {
            "[Tarea cancelada.]".to_string()
        } else {
            match (&terminal_state, announcement_prefix.as_deref()) {
                (TaskState::Completed, Some(prefix)) => {
                    format!("{prefix} {}", outcome.text)
                }
                _ => outcome.text.clone(),
            }
        };

        // Persist the terminal outcome *before* emitting a runtime event or
        // announcing anything. The one-shot terminal-event claim (separate
        // from the persisted Cancelled state) guarantees a duplicate finish or
        // repeated cancellation cannot emit/authorize a second terminal event.
        if !self
            .persist_and_claim_terminal(&task_id, terminal_state, &result)
            .await
        {
            return;
        }

        match terminal_state {
            TaskState::Cancelled => {
                self.emit(WorkerEvent::Cancelled {
                    task_id: task_id.clone(),
                });
                // A cancellation confirmation was already returned by the
                // foreground control tool; do not announce a second result.
                info!(target: "deep_worker", "task cancelled (id={task_id})");
                return;
            }
            TaskState::TimedOut => {
                self.emit(WorkerEvent::TimedOut {
                    task_id: task_id.clone(),
                    message: outcome.text.clone(),
                });
            }
            TaskState::Failed => {
                self.emit(WorkerEvent::Failed {
                    task_id: task_id.clone(),
                    message: outcome.text.clone(),
                });
            }
            _ => {
                self.emit(WorkerEvent::Done {
                    task_id: task_id.clone(),
                });
            }
        }

        info!(
            target: "deep_worker",
            "task complete (id={task_id}, state={terminal_state:?}, {} chars)",
            outcome.text.len()
        );
        // Presentation Board: a successful task publishes its complete text
        // result here, before Control's 32 KiB event truncation. A task that
        // already published rich content keeps that deliverable instead.
        if terminal_state == TaskState::Completed {
            let service = self.presentation.lock().unwrap().clone();
            if let Some(service) = service {
                let origin = if announcement_prefix.is_some() {
                    DocumentOrigin::ExternalTask
                } else {
                    DocumentOrigin::DeepWorker
                };
                if service
                    .publish_auto_result(&task_id, &task_label, origin, &outcome.text)
                    .is_some()
                {
                    info!(
                        target: "presentation",
                        task_id = %task_id,
                        "automatic result published to Presentation Board"
                    );
                }
            }
        }
        // tool_call_id=None → the main loop queues a single announcement
        // (anti-#218) and never persists this into the voice history
        // (anti-#221: the bg_ route already stored the abbreviated exchange).
        let _ = self
            .proactive_tx
            .send(ProactiveEvent::AgentResult {
                task: task_label.clone(),
                result,
                tool_call_id: None,
                correlation_id: task_id.clone(),
            })
            .await;
    }

    fn emit(&self, event: WorkerEvent) {
        let _ = self.event_tx.try_send(event);
    }

    fn effective_prompt(&self) -> String {
        let extra = self.extra_sections.lock().unwrap().clone();
        if extra.is_empty() {
            self.params.system_prompt.clone()
        } else {
            format!("{}\n\n{}", self.params.system_prompt, extra)
        }
    }

    async fn context_snapshot(&self, task: &str) -> TaskContextSnapshot {
        // Clone the Arc and drop the mutex guard before awaiting the provider.
        let provider = self.context_provider.lock().unwrap().clone();
        match provider {
            Some(provider) => provider.snapshot(task).await,
            None => TaskContextSnapshot::default(),
        }
    }

    /// The tool-calling loop. Returns a typed terminal outcome; status and
    /// error classification no longer depend on textual prefixes.
    async fn run_loop(&self, task_id: &str, task: &str, cancel: CancellationToken) -> TaskOutcome {
        let context = self.context_snapshot(task).await;
        let has_specialists = !self.extra_sections.lock().unwrap().trim().is_empty();
        let system_content =
            render_system_context(&self.effective_prompt(), &context, has_specialists);
        let mut task_message = render_task_message(task, &context);
        if let Some(service) = self.presentation.lock().unwrap().clone()
            && let Ok(staging_dir) = service.task_staging_dir(task_id)
        {
            task_message.push_str(&format!(
                "\n\n[ZONA DE ARCHIVOS DEL TABLERO PARA ESTA TAREA]\n{}\n\
                 Si tienes una URL HTTP(S) directa a una imagen, audio, vídeo o PDF, usa `present_content` con type=\"remote_file\" y `url`: Rust lo descarga y lo publica directamente, sin delegar en OpenCode/Hermes ni pasar bytes o base64 por el chat. Para diagramas Mermaid usa `present_content` con type=\"mermaid\" y `source` (código Mermaid): Rust lo codifica, lo renderiza y guarda la fuente. Si el archivo ya está en disco o lo va a generar un especialista, pide que lo guarde EXACTAMENTE en esta carpeta (no cambies ni recortes la ruta) y usa `present_content` con type=\"file\" y `path` relativo (por ejemplo \"foto.jpg\"); esta carpeta se borra al terminar la tarea, así que no dependas de ella en tareas posteriores. Para modificar un documento ya publicado usa `present_content` action=\"list\" para ver ids/títulos y action=\"read\" con document_id para leer su contenido y source; después publica con ese mismo document_id y source actualizado. No leas binarios con read_file ni los codifiques en base64.",
                staging_dir.display()
            ));
        }
        let system = serde_json::json!({"role": "system", "content": system_content});
        let mut messages = vec![
            system.clone(),
            serde_json::json!({"role": "user", "content": task_message.clone()}),
        ];

        // External thinking: plan first (one-shot, no tools, thinking on),
        // then run the tool loop without thinking following the plan. This
        // rides around the thinking/tools Jinja conflict entirely.
        if self.params.thinking
            && self.params.thinking_mode == ThinkingMode::External
            && let Some(plan) = self.plan_step(&system, &task_message, &cancel).await
            && !plan.is_empty()
        {
            self.emit(WorkerEvent::Thinking {
                task_id: task_id.to_string(),
                text: plan.clone(),
            });
            messages.push(serde_json::json!({
                "role": "assistant",
                "content": format!("[Plan de trabajo]\n{plan}")
            }));
        }

        let tool_defs = self.tools.lock().unwrap().tool_definitions();
        let max = self.params.max_iterations;
        let mut malformed_retries = 0usize;
        let mut textual_tool_call_retries = 0usize;
        let mut extra_final_attempts = 0usize;
        let mut iter = 0usize;

        while iter < max || extra_final_attempts > 0 {
            if iter >= max {
                extra_final_attempts -= 1;
            }
            if cancel.is_cancelled() {
                return TaskOutcome::cancelled();
            }

            // Last iteration: no tools so the model must produce a final answer.
            let is_last = iter + 1 >= max;
            let tools_this: Vec<serde_json::Value> = if is_last {
                Vec::new()
            } else {
                tool_defs.clone()
            };

            let mut options = RequestOptions::new().with_thinking(
                self.params.thinking && self.params.thinking_mode == ThinkingMode::Inline,
            );
            if self.params.thinking_mode == ThinkingMode::Inline {
                options = options.with_thinking_with_tools();
            }

            let (mut token_rx, stream_handle) =
                match self.provider.stream(&messages, &tools_this, options).await {
                    Ok(r) => r,
                    Err(e) => {
                        return TaskOutcome::failed(format!(
                            "Deep worker error: no se pudo conectar con el LLM del worker: {e}"
                        ));
                    }
                };

            let mut llm_text = String::new();
            // Parallel tool calls arrive as separate tokens; collect the
            // whole turn (the stream closes right after finish_reason) so
            // every requested call runs and is echoed. Echoing only part of
            // the model's call list — or call arguments mangled by the
            // parser — makes strict servers reject the replay with 400.
            let mut tool_calls: Vec<(String, String)> = Vec::new();
            let cancelled = loop {
                tokio::select! {
                    _ = cancel.cancelled() => break true,
                    tok = token_rx.recv() => match tok {
                        Some(StreamToken::Content(t)) => { llm_text.push_str(&t); }
                        Some(StreamToken::Reasoning(_)) => {
                            // Reasoning deltas are progress, not answer text.
                        }
                        Some(StreamToken::ToolCall { name, args }) => {
                            tool_calls.push((name, args));
                        }
                        None => break false,
                    }
                }
            };

            if cancelled {
                stream_handle.abort();
                return TaskOutcome::cancelled();
            }

            if tool_calls.is_empty() {
                let text = llm_text.trim().to_string();
                if !text.is_empty() {
                    if looks_like_textual_tool_call(&text) {
                        textual_tool_call_retries += 1;
                        let tools_available = !tools_this.is_empty();
                        warn!(
                            target: "deep_worker",
                            task_id = %task_id,
                            retry = textual_tool_call_retries,
                            tools_available,
                            chars = text.len(),
                            "discarding textual/XML pseudo-tool-call returned as content"
                        );
                        if textual_tool_call_retries > MAX_TEXTUAL_TOOL_CALL_RETRIES {
                            return TaskOutcome::failed(format!(
                                "Deep worker error: el modelo devolvió una llamada a herramienta como texto/XML en {} ocasión(es) en lugar de una respuesta final; no se ejecutó ni se publicó.",
                                textual_tool_call_retries
                            ));
                        }
                        if !tools_available {
                            extra_final_attempts += 1;
                        }
                        messages.push(serde_json::json!({
                            "role": "assistant",
                            "content": "[Se detectó una llamada a herramienta como texto XML en la respuesta; no se ejecutó.]",
                        }));
                        messages.push(serde_json::json!({
                            "role": "user",
                            "content": textual_tool_call_retry_prompt(tools_available),
                        }));
                        iter += 1;
                        continue;
                    }
                    return TaskOutcome::completed(text);
                }
                // Empty answer without a tool call: keep looping (the model
                // returned nothing); the forced final iteration exits below.
                if iter + 1 >= max {
                    return TaskOutcome::failed(format!(
                        "Deep worker error: el bucle terminó sin respuesta final tras {max} iteraciones."
                    ));
                }
                iter += 1;
                continue;
            }

            // A truncated generation (for example finish_reason=length while
            // writing a large present_content document) can leave a tool call
            // with incomplete JSON. Never execute it, and — critically — never
            // echo those malformed arguments back to strict servers: they
            // reject the whole next request with `400 invalid tool arguments
            // JSON`. Keep only valid calls and ask the model to retry.
            let mut valid_calls: Vec<(String, String)> = Vec::new();
            let mut invalid_names: Vec<String> = Vec::new();
            for (name, args) in tool_calls {
                let normalized = if args.trim().is_empty() {
                    "{}".to_string()
                } else {
                    args
                };
                if serde_json::from_str::<serde_json::Value>(&normalized).is_ok() {
                    valid_calls.push((name, normalized));
                } else {
                    invalid_names.push(name);
                }
            }
            let corrective = !invalid_names.is_empty();
            if corrective {
                malformed_retries += 1;
                warn!(
                    target: "deep_worker",
                    task_id = %task_id,
                    tools = %invalid_names.join(", "),
                    retry = malformed_retries,
                    "discarding truncated or invalid tool arguments before replay"
                );
                if malformed_retries > MAX_MALFORMED_TOOL_RETRIES {
                    return TaskOutcome::failed(format!(
                        "Deep worker error: el modelo devolvió argumentos JSON truncados o inválidos para {} en {} intento(s); las llamadas no se ejecutaron ni se reenviaron.",
                        invalid_names.join(", "),
                        malformed_retries
                    ));
                }
                if iter + 1 >= max {
                    return TaskOutcome::failed(format!(
                        "Deep worker error: argumentos JSON truncados o inválidos para {} sin iteraciones disponibles para reintentar.",
                        invalid_names.join(", ")
                    ));
                }
            }

            if valid_calls.is_empty() && corrective {
                let assistant_note = if llm_text.trim().is_empty() {
                    format!(
                        "[La llamada a {} no se ejecutó porque sus argumentos estaban truncados o no eran JSON válido.]",
                        invalid_names.join(", ")
                    )
                } else {
                    llm_text.trim().to_string()
                };
                messages.push(serde_json::json!({
                    "role": "assistant",
                    "content": assistant_note,
                }));
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": malformed_tool_retry_prompt(&invalid_names),
                }));
                iter += 1;
                continue;
            }

            let mut tool_results: Vec<String> = Vec::new();

            // Execute every valid call sequentially (shared tool pool), then
            // echo one assistant message with only those calls plus one tool
            // result per executed call.
            for (name, args) in &valid_calls {
                self.emit(WorkerEvent::ToolCall {
                    task_id: task_id.to_string(),
                    tool_name: name.clone(),
                });

                // Record the routing decision as soon as the concierge calls
                // the single awaitable specialist door.
                if name == "run_agent"
                    && let Ok(value) = serde_json::from_str::<serde_json::Value>(args)
                    && let Some(specialist) = value["agent"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    self.tasks.set_route(task_id, specialist);
                    self.tasks.set_state(task_id, TaskState::AwaitingSpecialist);
                    self.emit(WorkerEvent::RouteSelected {
                        task_id: task_id.to_string(),
                        specialist: specialist.to_string(),
                    });
                }

                let tool = self.tools.lock().unwrap().get_tool_arc(name);
                let result = match tool {
                    Some(t) => {
                        tokio::select! {
                            _ = cancel.cancelled() => return TaskOutcome::cancelled(),
                            r = t.run_with_cancel(args, cancel.clone()) => r,
                        }
                    }
                    None => format!("Unknown tool: {name}"),
                };
                self.tasks.set_state(task_id, TaskState::RunningNative);
                self.emit(WorkerEvent::ToolResult {
                    task_id: task_id.to_string(),
                    tool_name: name.clone(),
                    result: result.clone(),
                });
                tool_results.push(result);
            }

            let content_value = if llm_text.trim().is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::Value::String(llm_text.clone())
            };
            let mut assistant_msg = serde_json::json!({
                "role": "assistant",
                "content": content_value,
            });
            let echoed: Vec<serde_json::Value> = valid_calls
                .iter()
                .enumerate()
                .map(|(ci, (name, args))| {
                    serde_json::json!({
                        "id": format!("dw_{}_{}_{}", &task_id[..8.min(task_id.len())], iter, ci),
                        "type": "function",
                        "function": {"name": name, "arguments": args}
                    })
                })
                .collect();
            assistant_msg["tool_calls"] = serde_json::json!(echoed);
            messages.push(assistant_msg);
            for (ci, result) in tool_results.into_iter().enumerate() {
                messages.push(serde_json::json!({
                    "role": "tool",
                    "tool_call_id": format!("dw_{}_{}_{}", &task_id[..8.min(task_id.len())], iter, ci),
                    "content": result
                }));
            }
            if corrective {
                messages.push(serde_json::json!({
                    "role": "user",
                    "content": malformed_tool_retry_prompt(&invalid_names),
                }));
            }
            iter += 1;
        }

        TaskOutcome::failed(format!(
            "Deep worker error: el bucle terminó sin respuesta final tras {max} iteraciones."
        ))
    }

    /// External-thinking plan step: one-shot, no tools, thinking on.
    /// Tolerant — on error the loop simply proceeds without a plan.
    async fn plan_step(
        &self,
        system: &serde_json::Value,
        task: &str,
        cancel: &CancellationToken,
    ) -> Option<String> {
        const PLAN_INSTRUCTION: &str = "\n\nAntes de ejecutar, elabora un plan de trabajo breve y operativo (máximo 10 líneas): pasos concretos, qué herramienta usar en cada uno, y el orden. Responde SOLO el plan.";
        let messages = vec![
            system.clone(),
            serde_json::json!({"role": "user", "content": format!("{task}{PLAN_INSTRUCTION}")}),
        ];
        let (mut token_rx, stream_handle) = self
            .provider
            .stream(&messages, &[], RequestOptions::new().with_thinking(true))
            .await
            .map_err(|e| {
                warn!(target: "deep_worker", "plan step failed, continuing without plan: {e}");
                e
            })
            .ok()?;

        let mut plan = String::new();
        let mut reasoning = String::new();
        let cancelled = loop {
            tokio::select! {
                _ = cancel.cancelled() => break true,
                tok = token_rx.recv() => match tok {
                    Some(StreamToken::Content(t)) => { plan.push_str(&t); }
                    Some(StreamToken::Reasoning(t)) => { reasoning.push_str(&t); }
                    Some(StreamToken::ToolCall { .. }) | None => break false,
                }
            }
        };
        if cancelled {
            stream_handle.abort();
            return None;
        }
        // Servers with a reasoning parser (SGLang/vLLM) deliver the plan on
        // `reasoning_content` with empty `content`: fall back to it.
        if plan.trim().is_empty() {
            Some(reasoning.trim().to_string())
        } else {
            Some(plan.trim().to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use tokio::sync::mpsc;

    use seneschal_common::events::ProactiveEvent;
    use seneschal_common::tools::ToolRegistry;
    use seneschal_core::llm::LlmProvider;

    use super::*;
    use crate::RunAgentNestedTool;
    use crate::tests_support::{HangingTool, MockProvider, MockResponse, NoopTool, SlowTool};

    fn params(thinking: bool, mode: ThinkingMode, max_iterations: usize) -> DeepWorkerParams {
        DeepWorkerParams {
            system_prompt: "worker test prompt".to_string(),
            thinking,
            thinking_mode: mode,
            max_iterations,
            timeout: Duration::from_secs(10),
        }
    }

    fn build(
        mock: MockProvider,
        registry: ToolRegistry,
        params: DeepWorkerParams,
    ) -> (
        Arc<DeepWorkerEngine>,
        mpsc::Receiver<ProactiveEvent>,
        Arc<MockProvider>,
    ) {
        let provider = Arc::new(mock);
        let provider_clone: Arc<MockProvider> = Arc::clone(&provider);
        let provider_dyn: Arc<dyn LlmProvider> = provider;
        let tools = Arc::new(Mutex::new(registry));
        let (proactive_tx, proactive_rx) = mpsc::channel::<ProactiveEvent>(8);
        let (engine, _event_rx) = DeepWorkerEngine::new(provider_dyn, tools, proactive_tx, params);
        (engine, proactive_rx, provider_clone)
    }

    /// Wait for the task's AgentResult on the proactive channel.
    async fn next_result(rx: &mut mpsc::Receiver<ProactiveEvent>) -> (String, String, String) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let ev = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .expect("timed out waiting for AgentResult")
                .expect("channel closed");
            match ev {
                ProactiveEvent::AgentResult {
                    task,
                    result,
                    tool_call_id,
                    correlation_id,
                } => {
                    assert!(
                        tool_call_id.is_none(),
                        "worker results carry no tool_call_id"
                    );
                    return (task, result, correlation_id);
                }
                _ => continue,
            }
        }
    }

    #[tokio::test]
    async fn external_mode_two_step_then_final() {
        // plan (call 0: no tools, thinking on) → tool call (1) → final (2).
        let mock = MockProvider::new(vec![
            MockResponse::text("Plan: 1) leer fichero 2) resumir"),
            MockResponse::ToolCall {
                name: "noop".to_string(),
                args: r#"{"x": 1}"#.to_string(),
            },
            MockResponse::text("Resumen final"),
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(NoopTool);
        let (engine, mut rx, provider) =
            build(mock, registry, params(true, ThinkingMode::External, 5));

        let id = engine.spawn_task("analiza el fichero".to_string()).await;
        let (task, result, corr) = next_result(&mut rx).await;
        assert_eq!(task, "analiza el fichero");
        assert_eq!(result, "Resumen final");
        assert_eq!(corr, id);

        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 3, "plan + tool round + final: {calls:?}");
        // Plan step: no tools, thinking requested.
        assert_eq!(calls[0].num_tools, 0);
        assert_eq!(calls[0].thinking, Some(true));
        assert!(!calls[0].thinking_with_tools);
        // Tool loop: tools present, thinking OFF, no kwargs flag (external).
        assert!(calls[1].num_tools >= 1);
        assert_eq!(calls[1].thinking, Some(false));
        assert!(!calls[1].thinking_with_tools);
        // Final round after the tool result: still tools present (not last iter).
        assert!(calls[2].num_tools >= 1);
    }

    #[tokio::test]
    async fn parallel_tool_calls_all_executed_and_echoed() {
        // One turn, two calls: BOTH must run and BOTH must be echoed on the
        // next request — the assistant tool_calls + tool results must match
        // what the model asked for, or strict servers 400 the replay.
        let mock = MockProvider::new(vec![
            MockResponse::ToolCalls(vec![
                ("noop".to_string(), r#"{"a":1}"#.to_string()),
                ("noop".to_string(), r#"{"b":2}"#.to_string()),
            ]),
            MockResponse::text("final"),
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(NoopTool);
        let (engine, mut rx, provider) =
            build(mock, registry, params(false, ThinkingMode::External, 5));

        engine.spawn_task("doble llamada".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert_eq!(result, "final");

        let msgs = provider.last_messages.lock().unwrap();
        let assistant = msgs
            .iter()
            .find(|m| m["tool_calls"].is_array())
            .expect("assistant echo with tool_calls");
        assert_eq!(assistant["tool_calls"].as_array().unwrap().len(), 2);
        let tool_msgs: Vec<&serde_json::Value> =
            msgs.iter().filter(|m| m["role"] == "tool").collect();
        assert_eq!(tool_msgs.len(), 2);
        assert!(
            tool_msgs[0]["content"]
                .as_str()
                .unwrap()
                .contains(r#""a":1"#)
        );
        assert!(
            tool_msgs[1]["content"]
                .as_str()
                .unwrap()
                .contains(r#""b":2"#)
        );
        assert_ne!(
            tool_msgs[0]["tool_call_id"], tool_msgs[1]["tool_call_id"],
            "each call needs its own id"
        );
    }

    #[tokio::test]
    async fn inline_mode_sends_thinking_with_tools() {
        let mock = MockProvider::new(vec![MockResponse::text("respuesta")]);
        let (engine, mut rx, provider) = build(
            mock,
            ToolRegistry::new(),
            params(true, ThinkingMode::Inline, 3),
        );

        engine.spawn_task("tarea".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert_eq!(result, "respuesta");

        let calls = provider.calls.lock().unwrap();
        // Inline: single loop, no plan step.
        assert_eq!(calls.len(), 1, "{calls:?}");
        assert!(
            calls[0].thinking_with_tools,
            "inline must request kwargs with tools"
        );
        assert_eq!(calls[0].thinking, Some(true));
        assert_eq!(calls[0].num_tools, 0, "empty registry → no tool defs");
    }

    #[tokio::test]
    async fn last_iteration_forces_final_without_tools() {
        // max_iterations=2: iter 1 is last → tools stripped.
        let mock = MockProvider::new(vec![
            MockResponse::ToolCall {
                name: "noop".to_string(),
                args: "{}".to_string(),
            },
            MockResponse::text("final forzado"),
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(NoopTool);
        let (engine, mut rx, provider) =
            build(mock, registry, params(false, ThinkingMode::External, 2));

        engine.spawn_task("t".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert_eq!(result, "final forzado");

        let calls = provider.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].num_tools, 0, "last iteration must strip tools");
    }

    #[tokio::test]
    async fn exhausted_iterations_returns_error() {
        // Model keeps calling tools until the loop runs out.
        let mock = MockProvider::new(vec![
            MockResponse::ToolCall {
                name: "noop".into(),
                args: "{}".into(),
            },
            MockResponse::ToolCall {
                name: "noop".into(),
                args: "{}".into(),
            },
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(NoopTool);
        let (engine, mut rx, _p) = build(mock, registry, params(false, ThinkingMode::External, 2));

        engine.spawn_task("t".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert!(result.starts_with("Deep worker error"), "{result:?}");
    }

    #[tokio::test]
    async fn timeout_returns_marker() {
        // The stream never yields and the tool loop hangs: bounded by a tiny timeout.
        let mock = MockProvider::new(vec![MockResponse::Hang]);
        let mut p = params(false, ThinkingMode::External, 5);
        p.timeout = Duration::from_millis(150);
        let (engine, mut rx, _prov) = build(mock, ToolRegistry::new(), p);

        engine.spawn_task("tarea lenta".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert!(result.starts_with("Deep worker timeout"), "{result:?}");
    }

    #[tokio::test]
    async fn cancel_all_aborts_mid_tool() {
        // The model calls a hanging tool; cancel_all must abort the loop.
        let mock = MockProvider::new(vec![MockResponse::ToolCall {
            name: "hanging".to_string(),
            args: "{}".to_string(),
        }]);
        let mut registry = ToolRegistry::new();
        registry.register(HangingTool);
        let (engine, mut rx, _p) = build(mock, registry, params(false, ThinkingMode::External, 5));

        let id = engine.spawn_task("bloqueante".to_string()).await;
        // Wait until the tool is actually running (status shows 1 task).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while engine.active_count() == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // Give the loop a moment to enter the hanging tool, then cancel.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let n = engine.cancel_all().await;
        assert_eq!(n, 1);

        // Cancellation is confirmed by the foreground control tool; the worker
        // must not enqueue a second result announcement.
        assert!(
            tokio::time::timeout(Duration::from_millis(150), rx.recv())
                .await
                .is_err(),
            "cancelled tasks must not announce a result"
        );
        assert_eq!(engine.active_count(), 0, "task must be cleaned up");
        assert_eq!(engine.tasks.state(&id), Some(TaskState::Cancelled));
    }

    #[tokio::test]
    async fn timeout_cancels_spawned_specialist_work() {
        let mock = MockProvider::new(vec![MockResponse::ToolCall {
            name: "run_agent".to_string(),
            args: r#"{"agent":"opencode","task":"tarea larga"}"#.to_string(),
        }]);
        let delegate = Arc::new(crate::tests_support::RecordingDelegate::hanging());
        let delegate_dyn: Arc<dyn crate::AgentDelegate> = delegate.clone();
        let mut registry = ToolRegistry::new();
        registry.register(RunAgentNestedTool::new(delegate_dyn));
        let mut p = params(false, ThinkingMode::External, 5);
        p.timeout = Duration::from_millis(150);
        let (engine, mut rx, _) = build(mock, registry, p);

        engine
            .spawn_task("delegación con timeout".to_string())
            .await;
        let (_, result, _) = next_result(&mut rx).await;
        assert!(result.starts_with("Deep worker timeout"), "{result:?}");

        // RunAgentNestedTool spawns the delegate; the engine's timeout must
        // cancel that child work rather than leaving it orphaned.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !delegate.cancelled.load(std::sync::atomic::Ordering::SeqCst)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            delegate.cancelled.load(std::sync::atomic::Ordering::SeqCst),
            "spawned specialist never observed the task timeout"
        );
    }

    #[tokio::test]
    async fn delegated_tasks_are_detached_from_conversation() {
        // External sub-agents are never cancelled by the conversation; the
        // deep worker must behave identically. Concurrent delegations
        // coexist and nothing in the conversation path aborts them — the
        // only cancel sources are cancel_all (tested separately) and the
        // task timeout.
        let mock = MockProvider::new(vec![MockResponse::Hang, MockResponse::Hang]);
        let mut p = params(false, ThinkingMode::External, 5);
        p.timeout = Duration::from_secs(60);
        let (engine, _rx, _prov) = build(mock, ToolRegistry::new(), p);

        engine.spawn_task("tarea A".to_string()).await;
        engine.spawn_task("tarea B".to_string()).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            engine.active_count(),
            2,
            "concurrent delegations must coexist — no implicit cancellation"
        );
        engine.cancel_all().await;
    }

    #[tokio::test]
    async fn extra_sections_appended_to_prompt() {
        // The final answer echoes the prompt? Simpler: assert via messages is
        // not exposed — use the section text as the scripted answer carrier:
        // the MockProvider ignores messages, so instead verify the effective
        // prompt directly.
        let mock = MockProvider::new(vec![]);
        let (engine, _rx, _p) = build(
            mock,
            ToolRegistry::new(),
            params(false, ThinkingMode::External, 5),
        );
        engine.set_extra_sections("## AGENTES\n- hermes".to_string());
        let prompt = engine.effective_prompt();
        assert!(prompt.contains("worker test prompt"));
        assert!(prompt.contains("## AGENTES"));
    }

    #[tokio::test]
    async fn status_and_slow_tool_flow() {
        // Happy path with a slow-but-finite tool: result flows normally.
        let mock = MockProvider::new(vec![
            MockResponse::ToolCall {
                name: "slow".into(),
                args: "{}".into(),
            },
            MockResponse::text("resultado tras la tool"),
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(SlowTool { secs: 0 });
        let (engine, mut rx, _p) = build(mock, registry, params(false, ThinkingMode::External, 5));

        let id = engine.spawn_task("tarea".to_string()).await;
        let (_, result, corr) = next_result(&mut rx).await;
        assert_eq!(result, "resultado tras la tool");
        assert_eq!(corr, id);
        assert!(engine.status(None).contains("ninguna tarea activa"));
    }

    struct FixedContextProvider;

    #[async_trait::async_trait]
    impl TaskContextProvider for FixedContextProvider {
        async fn snapshot(&self, _task: &str) -> TaskContextSnapshot {
            TaskContextSnapshot {
                personal_context: "[USER PROFILE]\nname: Daniel".to_string(),
                conversation_context: "user: hola\nassistant: hola".to_string(),
                language: Some("es".to_string()),
            }
        }
    }

    #[tokio::test]
    async fn context_snapshot_reaches_system_and_task_message() {
        let mock = MockProvider::new(vec![MockResponse::text("final")]);
        let (engine, mut rx, provider) = build(
            mock,
            ToolRegistry::new(),
            params(false, ThinkingMode::External, 3),
        );
        engine.set_context_provider(Arc::new(FixedContextProvider));

        engine.spawn_task("revisa la agenda".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert_eq!(result, "final");

        let msgs = provider.last_messages.lock().unwrap();
        assert!(
            msgs[0]["content"]
                .as_str()
                .unwrap()
                .contains("[USER PROFILE]")
        );
        assert!(
            msgs[1]["content"]
                .as_str()
                .unwrap()
                .contains("[CONTEXTO DE CONVERSACIÓN RECIENTE]")
        );
        assert!(
            msgs[1]["content"]
                .as_str()
                .unwrap()
                .contains("[TAREA ACTUAL]")
        );
    }

    #[tokio::test]
    async fn run_agent_records_route() {
        let mock = MockProvider::new(vec![
            MockResponse::ToolCall {
                name: "run_agent".to_string(),
                args: r#"{"agent":"opencode","task":"arregla los tests"}"#.to_string(),
            },
            MockResponse::text("Hecho"),
        ]);
        let delegate = Arc::new(crate::tests_support::RecordingDelegate::new());
        let mut registry = ToolRegistry::new();
        registry.register(RunAgentNestedTool::new(delegate));
        let (engine, mut rx, _p) = build(mock, registry, params(false, ThinkingMode::External, 4));

        let id = engine.spawn_task("arregla el repo".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert_eq!(result, "Hecho");
        assert_eq!(engine.tasks.route(&id).as_deref(), Some("opencode"));
    }

    #[test]
    fn thinking_mode_parse() {
        assert_eq!(
            ThinkingMode::parse("external").unwrap(),
            ThinkingMode::External
        );
        assert_eq!(ThinkingMode::parse("inline").unwrap(), ThinkingMode::Inline);
        assert!(ThinkingMode::parse("bogus").is_err());
    }

    #[tokio::test]
    async fn plan_step_consumes_reasoning_channel() {
        // SGLang/vLLM reasoning parsers deliver the plan on `reasoning_content`
        // with empty content: the plan must reach the loop (Thinking event)
        // instead of being dropped by the SSE reader.
        let mock = MockProvider::new(vec![
            MockResponse::reasoning("1) listar  2) resumir"),
            MockResponse::text("final"),
        ]);
        let provider: Arc<dyn LlmProvider> = Arc::new(mock);
        let tools = Arc::new(Mutex::new(ToolRegistry::new()));
        let (proactive_tx, mut rx) = mpsc::channel::<ProactiveEvent>(8);
        let (engine, mut event_rx) = DeepWorkerEngine::new(
            provider,
            tools,
            proactive_tx,
            params(true, ThinkingMode::External, 3),
        );
        engine.spawn_task("tarea".to_string()).await;

        let mut saw_plan = false;
        while let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(5), event_rx.recv()).await
        {
            match ev {
                WorkerEvent::Thinking { text, .. } => {
                    assert!(text.contains("listar"), "{text}");
                    saw_plan = true;
                }
                WorkerEvent::Done { .. } => break,
                WorkerEvent::Failed { message, .. } => panic!("unexpected failure: {message}"),
                _ => continue,
            }
        }
        assert!(saw_plan, "reasoning-only plan must emit a Thinking event");
        let (_, result, _) = next_result(&mut rx).await;
        assert_eq!(result, "final");
    }

    #[tokio::test]
    async fn external_task_carries_source_prefix_and_short_label() {
        let mock = MockProvider::new(vec![MockResponse::text("Hay 3 incidencias abiertas")]);
        let (engine, mut rx, _) = build(
            mock,
            ToolRegistry::new(),
            params(false, ThinkingMode::External, 2),
        );
        let task_id = engine
            .spawn_external_task(
                "prompt largo con el mensaje original".to_string(),
                "Buzz #soporte · Ana".to_string(),
                "Mensaje de Buzz en el canal «soporte» de «Ana»:".to_string(),
            )
            .await;
        let (task, result, correlation) = next_result(&mut rx).await;
        assert_eq!(correlation, task_id);
        assert_eq!(task, "Buzz #soporte · Ana");
        assert_eq!(
            result,
            "Mensaje de Buzz en el canal «soporte» de «Ana»: Hay 3 incidencias abiertas"
        );
    }

    #[tokio::test]
    async fn external_concurrency_limit_queues_second_buzz_task() {
        let mock = MockProvider::new(vec![MockResponse::Hang, MockResponse::Hang]);
        let provider: Arc<dyn LlmProvider> = Arc::new(mock);
        let tools = Arc::new(Mutex::new(ToolRegistry::new()));
        let (proactive_tx, _rx) = mpsc::channel::<ProactiveEvent>(8);
        let (engine, mut event_rx) = DeepWorkerEngine::new(
            provider,
            tools,
            proactive_tx,
            params(false, ThinkingMode::External, 2),
        );
        engine.set_external_concurrency(1);
        engine
            .spawn_external_task("uno".into(), "Buzz #a".into(), "A:".into())
            .await;
        engine
            .spawn_external_task("dos".into(), "Buzz #b".into(), "B:".into())
            .await;

        let first = tokio::time::timeout(Duration::from_secs(3), event_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(first, WorkerEvent::TaskStarted { .. }));
        assert!(
            tokio::time::timeout(Duration::from_millis(250), event_rx.recv())
                .await
                .is_err(),
            "second external task must wait for the single permit"
        );
        engine.cancel_all().await;
    }

    #[tokio::test]
    async fn successful_task_publishes_full_auto_text_to_presentation() {
        let mock = MockProvider::new(vec![MockResponse::text("resultado completo")]);
        let (engine, mut rx, _) = build(
            mock,
            ToolRegistry::new(),
            params(false, ThinkingMode::External, 2),
        );
        let service = Arc::new(seneschal_presentation::PresentationService::default());
        engine.set_presentation_service(Arc::clone(&service));
        let task_id = engine.spawn_task("analiza el proyecto".to_string()).await;

        let (_, result, correlation) = next_result(&mut rx).await;
        assert_eq!(result, "resultado completo");
        assert_eq!(correlation, task_id);
        let snapshot = service.snapshot();
        assert_eq!(snapshot.documents.len(), 1);
        let doc = service.get_document(&snapshot.documents[0].id).unwrap();
        assert_eq!(doc.task_id, task_id);
        assert_eq!(
            doc.origin,
            seneschal_presentation::DocumentOrigin::DeepWorker
        );
        assert_eq!(
            doc.content,
            seneschal_presentation::DocumentContent::Text("resultado completo".into())
        );
    }

    #[tokio::test]
    async fn presentation_auto_text_is_not_truncated_at_32k() {
        let body = "resultado ".repeat(5_000);
        let mock = MockProvider::new(vec![MockResponse::text(body.clone())]);
        let (engine, mut rx, _) = build(
            mock,
            ToolRegistry::new(),
            params(false, ThinkingMode::External, 2),
        );
        let service = Arc::new(seneschal_presentation::PresentationService::default());
        engine.set_presentation_service(Arc::clone(&service));
        engine.spawn_task("informe grande".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert!(result.len() > 32 * 1024);
        let doc = service.snapshot();
        let stored = service.get_document(&doc.documents[0].id).unwrap();
        assert_eq!(stored.byte_len(), body.trim().len());
    }

    #[tokio::test]
    async fn explicit_presentation_survives_without_text_overwrite() {
        let service = Arc::new(seneschal_presentation::PresentationService::default());
        let args = serde_json::json!({
            "title": "Informe rico",
            "type": "markdown",
            "text": "# Sección\n\n- dato"
        })
        .to_string();
        let mock = MockProvider::new(vec![
            MockResponse::ToolCall {
                name: "present_content".to_string(),
                args,
            },
            MockResponse::text("Resumen hablado"),
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(crate::PresentContentTool::new(Arc::clone(&service)));
        let (engine, mut rx, _) = build(mock, registry, params(false, ThinkingMode::External, 4));
        engine.set_presentation_service(Arc::clone(&service));
        let task_id = engine.spawn_task("prepara el informe".to_string()).await;

        let (_, result, _) = next_result(&mut rx).await;
        assert_eq!(result, "Resumen hablado");
        let snapshot = service.snapshot();
        assert_eq!(snapshot.documents.len(), 1);
        assert_eq!(snapshot.documents[0].title, "Informe rico");
        assert_eq!(
            snapshot.documents[0].kind,
            seneschal_presentation::ContentKind::Markdown
        );
        let doc = service.get_document(&snapshot.documents[0].id).unwrap();
        assert_eq!(doc.task_id, task_id);
        assert_eq!(
            doc.origin,
            seneschal_presentation::DocumentOrigin::Concierge
        );
    }

    #[tokio::test]
    async fn failed_or_timed_out_tasks_do_not_publish_auto_documents() {
        let mock = MockProvider::new(vec![MockResponse::Hang]);
        let mut p = params(false, ThinkingMode::External, 2);
        p.timeout = Duration::from_millis(80);
        let (engine, mut rx, _) = build(mock, ToolRegistry::new(), p);
        let service = Arc::new(seneschal_presentation::PresentationService::default());
        engine.set_presentation_service(Arc::clone(&service));
        engine.spawn_task("tarea lenta".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert!(result.starts_with("Deep worker timeout"));
        assert_eq!(service.document_count(), 0);
    }

    #[tokio::test]
    async fn engine_announces_task_staging_zone_and_cleans_it_after_completion() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("staging");
        let service = Arc::new(
            seneschal_presentation::PresentationService::with_staging_root(
                seneschal_presentation::PresentationLimits::default(),
                &root,
            ),
        );
        let mock = MockProvider::new(vec![MockResponse::text("publicado")]);
        let (engine, mut rx, provider) = build(
            mock,
            ToolRegistry::new(),
            params(false, ThinkingMode::External, 2),
        );
        engine.set_presentation_service(Arc::clone(&service));

        let task_id = engine.spawn_task("prepara una foto".to_string()).await;
        let (_, result, correlation) = next_result(&mut rx).await;
        assert_eq!(result, "publicado");
        assert_eq!(correlation, task_id);

        let expected_dir = std::fs::canonicalize(&root).unwrap().join(&task_id);
        let messages = provider.last_messages.lock().unwrap().clone();
        let task_text = messages
            .iter()
            .find(|message| message["role"] == "user")
            .and_then(|message| message["content"].as_str())
            .unwrap_or("");
        assert!(
            task_text.contains("ZONA DE ARCHIVOS DEL TABLERO"),
            "{task_text}"
        );
        assert!(
            task_text.contains(&expected_dir.display().to_string()),
            "staging path missing: {task_text}"
        );
        assert!(task_text.contains("type=\"file\""), "{task_text}");
        assert!(
            !expected_dir.exists(),
            "task staging directory must be cleaned after completion"
        );
    }

    #[tokio::test]
    async fn malformed_tool_arguments_are_not_replayed_and_trigger_a_corrective_retry() {
        let mock = MockProvider::new(vec![
            MockResponse::ToolCall {
                name: "present_content".to_string(),
                // Exactly the failure mode from the log: truncated mid-string.
                args: r##"{"document_id":"doc_1","type":"markdown","text":"# guía truncada"##
                    .to_string(),
            },
            MockResponse::text("No pude publicar el documento completo; resumen final."),
        ]);
        let service = Arc::new(seneschal_presentation::PresentationService::default());
        let mut registry = ToolRegistry::new();
        registry.register(crate::PresentContentTool::new(Arc::clone(&service)));
        let (engine, mut rx, provider) =
            build(mock, registry, params(false, ThinkingMode::External, 4));
        engine.set_presentation_service(Arc::clone(&service));

        engine.spawn_task("publica una guía".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert_eq!(
            result,
            "No pude publicar el documento completo; resumen final."
        );
        // The malformed present_content call never ran; only the automatic
        // text fallback for the completed task is published.
        let snapshot = service.snapshot();
        assert_eq!(snapshot.documents.len(), 1);
        assert_eq!(
            snapshot.documents[0].origin,
            seneschal_presentation::DocumentOrigin::DeepWorker
        );

        let messages = provider.last_messages.lock().unwrap().clone();
        assert!(
            messages
                .iter()
                .all(|message| message.get("tool_calls").is_none()),
            "malformed tool_calls must never be replayed: {messages:?}"
        );
        assert!(
            messages.iter().any(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .unwrap_or("")
                        .contains("argumentos JSON estaban truncados")
            }),
            "corrective prompt missing: {messages:?}"
        );
    }

    #[tokio::test]
    async fn valid_parallel_tool_calls_still_run_when_a_sibling_is_malformed() {
        let mock = MockProvider::new(vec![
            MockResponse::ToolCalls(vec![
                ("noop".to_string(), "{}".to_string()),
                (
                    "present_content".to_string(),
                    r##"{"type":"markdown","text":"cortado"##.to_string(),
                ),
            ]),
            MockResponse::text("final tras corregir"),
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(NoopTool);
        let (engine, mut rx, provider) =
            build(mock, registry, params(false, ThinkingMode::External, 4));

        engine.spawn_task("llamadas mixtas".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert_eq!(result, "final tras corregir");

        let messages = provider.last_messages.lock().unwrap().clone();
        let assistant = messages
            .iter()
            .find(|message| message.get("tool_calls").is_some())
            .expect("valid sibling call is still echoed");
        let calls = assistant["tool_calls"].as_array().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "noop");
        assert_eq!(calls[0]["function"]["arguments"], "{}");
        assert!(
            messages.iter().any(|message| {
                message["role"] == "tool"
                    && message["content"]
                        .as_str()
                        .unwrap_or("")
                        .contains("noop result")
            }),
            "valid tool must execute: {messages:?}"
        );
        assert!(
            messages.iter().any(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .unwrap_or("")
                        .contains("present_content")
            }),
            "corrective prompt must name the dropped tool"
        );
    }

    fn dsml_pseudo_tool_calls() -> String {
        "<DSML calls>\n\
         <DSML invoke name=\"quick_search\">\n\
         <DSML parameter name=\"max_results\" string=\"false\">6</DSML parameter>\n\
         <DSML parameter name=\"query\" string=\"true\">first aid WoW Forever</DSML parameter>\n\
         </DSML invoke>\n\
         <DSML invoke name=\"quick_search\">\n\
         <DSML parameter name=\"query\" string=\"true\">bandages potions</DSML parameter>\n\
         </DSML invoke>\n\
         </DSML calls>"
            .replace("DSML", "\u{ff5c}DSML\u{ff5c}")
    }

    #[test]
    fn detects_textual_xml_tool_calls_without_flagging_normal_answers() {
        assert!(looks_like_textual_tool_call(
            "<tool_calls>\n<invoke name=\"quick_search\">\n<parameter name=\"query\">x</parameter>\n</invoke>\n</tool_calls>"
        ));
        assert!(looks_like_textual_tool_call(
            "<tool_call>{\"name\":\"quick_search\"}</tool_call>"
        ));
        assert!(looks_like_textual_tool_call(
            "Voy a buscar.\n<tool_calls><invoke name=\"read_file\">"
        ));
        assert!(looks_like_textual_tool_call(&dsml_pseudo_tool_calls()));
        assert!(!looks_like_textual_tool_call(
            "La guía de Primeros Auxilios sube de 1 a 300 con vendas de lino."
        ));
        assert!(!looks_like_textual_tool_call(
            "El formato XML usa la etiqueta `<tool_calls>` para envolver llamadas."
        ));
    }

    #[tokio::test]
    async fn textual_tool_call_on_final_iteration_retries_and_publishes_clean_final() {
        let mock = MockProvider::new(vec![
            MockResponse::ToolCall {
                name: "noop".to_string(),
                args: "{}".to_string(),
            },
            MockResponse::text(dsml_pseudo_tool_calls()),
            MockResponse::text("Conclusión final limpia con lo investigado."),
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(NoopTool);
        let service = Arc::new(seneschal_presentation::PresentationService::default());
        let (engine, mut rx, provider) =
            build(mock, registry, params(false, ThinkingMode::External, 2));
        engine.set_presentation_service(Arc::clone(&service));

        engine.spawn_task("investiga el tema".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert_eq!(result, "Conclusión final limpia con lo investigado.");
        assert_eq!(provider.calls.lock().unwrap().len(), 3);

        let snapshot = service.snapshot();
        assert_eq!(snapshot.documents.len(), 1);
        let doc = service.get_document(&snapshot.documents[0].id).unwrap();
        assert_eq!(
            doc.content,
            seneschal_presentation::DocumentContent::Text(
                "Conclusión final limpia con lo investigado.".into()
            )
        );
        let rendered_doc = format!("{:?}", doc.content);
        assert!(
            !rendered_doc.contains("<tool_calls")
                && !rendered_doc.contains("<invoke")
                && !rendered_doc.contains("DSML")
                && !rendered_doc.contains('\u{ff5c}'),
            "raw pseudo-tool-call must never reach the board: {rendered_doc}"
        );

        let messages = provider.last_messages.lock().unwrap().clone();
        assert!(messages.iter().any(|message| {
            message["role"] == "user"
                && message["content"]
                    .as_str()
                    .unwrap_or("")
                    .contains("ya no puedes usar herramientas")
        }));
    }

    #[tokio::test]
    async fn textual_tool_call_with_tools_available_asks_for_structured_calls() {
        let mock = MockProvider::new(vec![
            MockResponse::text(
                "<tool_calls><invoke name=\"quick_search\"><parameter name=\"query\">x</parameter></invoke></tool_calls>",
            ),
            MockResponse::text("Respuesta final válida."),
        ]);
        let mut registry = ToolRegistry::new();
        registry.register(NoopTool);
        let (engine, mut rx, provider) =
            build(mock, registry, params(false, ThinkingMode::External, 2));

        engine.spawn_task("busca algo".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert_eq!(result, "Respuesta final válida.");
        let messages = provider.last_messages.lock().unwrap().clone();
        assert!(
            messages.iter().any(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .unwrap_or("")
                        .contains("tool_calls estructurados")
            }),
            "messages: {messages:?}"
        );
    }

    #[tokio::test]
    async fn persistent_textual_tool_call_fails_without_publishing_pseudo_call() {
        let leak = || {
            MockResponse::text(
                "<tool_calls>\n<invoke name=\"quick_search\">\n<parameter name=\"query\">x</parameter>\n</invoke>\n</tool_calls>",
            )
        };
        let mock = MockProvider::new(vec![leak(), leak(), leak()]);
        let service = Arc::new(seneschal_presentation::PresentationService::default());
        let (engine, mut rx, provider) = build(
            mock,
            ToolRegistry::new(),
            params(false, ThinkingMode::External, 1),
        );
        engine.set_presentation_service(Arc::clone(&service));

        engine.spawn_task("tarea con xml pegado".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert!(result.starts_with("Deep worker error:"), "{result}");
        assert!(result.contains("como texto/XML"), "{result}");
        assert_eq!(provider.calls.lock().unwrap().len(), 3);
        assert_eq!(
            service.document_count(),
            0,
            "failed leaked tool call must not publish an automatic board document"
        );
    }

    #[tokio::test]
    async fn repeated_malformed_tool_arguments_fail_cleanly_with_bounded_retries() {
        let malformed = || MockResponse::ToolCall {
            name: "present_content".to_string(),
            args: r##"{"type":"markdown","text":"sin cerrar"##.to_string(),
        };
        let mock = MockProvider::new(vec![malformed(), malformed(), malformed()]);
        let (engine, mut rx, provider) = build(
            mock,
            ToolRegistry::new(),
            params(false, ThinkingMode::External, 6),
        );
        engine.spawn_task("insiste con json roto".to_string()).await;
        let (_, result, _) = next_result(&mut rx).await;
        assert!(result.starts_with("Deep worker error:"), "{result}");
        assert!(
            result.contains("argumentos JSON truncados o inválidos"),
            "{result}"
        );
        assert_eq!(
            provider.calls.lock().unwrap().len(),
            3,
            "engine must stop after the bounded correction retries"
        );
    }
    // ── Durable ledger instrumentation (issue #8) ─────────────────────────

    async fn ledger_engine(
        mock: MockProvider,
        params: DeepWorkerParams,
    ) -> (
        Arc<DeepWorkerEngine>,
        mpsc::Receiver<ProactiveEvent>,
        Arc<MockProvider>,
        seneschal_common::db::Database,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let db =
            seneschal_common::db::Database::new(dir.path().join("worker.sqlite").to_str().unwrap())
                .await
                .unwrap();
        let (engine, mut rx, provider) = build(mock, ToolRegistry::new(), params);
        engine.set_delegation_context(seneschal_common::db::DelegationContext::new(
            db.clone(),
            "chat-session",
            "/work",
        ));
        // Re-wrap with a fresh channel to observe results reliably.
        let _ = &mut rx;
        (engine, rx, provider, db, dir)
    }

    #[tokio::test]
    async fn spawn_persists_running_before_provider_call() {
        let (engine, _rx, _provider, db, _dir) = ledger_engine(
            MockProvider::new(vec![MockResponse::Hang]),
            params(false, ThinkingMode::External, 5),
        )
        .await;
        let id = engine
            .spawn_task_checked("tarea persistida".to_string())
            .await
            .unwrap();

        let row = db.get_delegation(&id).await.unwrap().expect("row exists");
        assert_eq!(row.status, seneschal_common::db::DelegationStatus::Running);
        // The row was written by `spawn_task_checked` before it returned; the
        // spawned Tokio task may already have started, which is fine.
        assert!(row.result.is_none());
        engine.cancel_all().await;
    }

    #[tokio::test]
    async fn result_is_pending_delivery_before_agent_result() {
        let (engine, mut rx, _provider, db, _dir) = ledger_engine(
            MockProvider::new(vec![MockResponse::text("respuesta final")]),
            params(false, ThinkingMode::External, 3),
        )
        .await;
        let id = engine
            .spawn_task_checked("tarea".to_string())
            .await
            .unwrap();
        let (_, result, corr) = next_result(&mut rx).await;
        assert_eq!(corr, id);
        assert_eq!(result, "respuesta final");

        let row = db.get_delegation(&id).await.unwrap().unwrap();
        assert_eq!(
            row.status,
            seneschal_common::db::DelegationStatus::CompletedPendingDelivery
        );
        assert_eq!(
            row.delivery_status,
            seneschal_common::db::DeliveryStatus::Pending
        );
        assert_eq!(row.result.as_deref(), Some("respuesta final"));
    }

    #[tokio::test]
    async fn duplicate_finish_emits_once() {
        let (engine, mut rx, _provider, db, _dir) = ledger_engine(
            MockProvider::new(vec![
                MockResponse::text("una vez"),
                MockResponse::text("duplicado"),
            ]),
            params(false, ThinkingMode::External, 3),
        )
        .await;
        let id = engine
            .spawn_task_checked("tarea".to_string())
            .await
            .unwrap();
        let (_, first, _) = next_result(&mut rx).await;
        assert_eq!(first, "una vez");
        let row = db.get_delegation(&id).await.unwrap().unwrap();
        assert_eq!(
            row.status,
            seneschal_common::db::DelegationStatus::CompletedPendingDelivery
        );

        // A late/duplicate finish hits the ledger's terminal row and must not
        // emit a second AgentResult.
        engine
            .run_task(
                id.clone(),
                "tarea".to_string(),
                "tarea".to_string(),
                None,
                CancellationToken::new(),
            )
            .await;
        let duplicate = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await;
        assert!(duplicate.is_err(), "duplicate AgentResult emitted");
        let row = db.get_delegation(&id).await.unwrap().unwrap();
        assert_eq!(row.result.as_deref(), Some("una vez"));
    }

    #[tokio::test]
    async fn cancel_persists_before_token() {
        let (engine, _rx, _provider, db, _dir) = ledger_engine(
            MockProvider::new(vec![MockResponse::Hang]),
            params(false, ThinkingMode::External, 5),
        )
        .await;
        let id = engine
            .spawn_task_checked("tarea cancelable".to_string())
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while engine.active_count() == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let n = engine.cancel_all().await;
        assert_eq!(n, 1);
        // Cancellation is durable before the runtime token gets a chance to
        // finish the task and announce.
        let row = db.get_delegation(&id).await.unwrap().unwrap();
        assert_eq!(
            row.status,
            seneschal_common::db::DelegationStatus::Cancelled
        );
        assert_eq!(
            row.delivery_status,
            seneschal_common::db::DeliveryStatus::NotRequired
        );
    }

    #[test]
    fn worker_failure_classification_is_prefix_exact() {
        assert!(is_worker_failure("Deep worker error: boom"));
        assert!(is_worker_failure("Deep worker timeout: too slow"));
        assert!(!is_worker_failure("Deep worker completó el análisis"));
        assert!(!is_worker_failure("El Deep worker terminó bien"));
    }

    /// `cancel_all` persists `Cancelled` before cancelling the token, so the
    /// task's own finish sees an already-terminal row. It must still emit one
    /// terminal runtime event (and no voice announcement).
    #[tokio::test]
    async fn ledger_cancellation_emits_terminal_event_without_announcement() {
        let dir = tempfile::tempdir().unwrap();
        let db =
            seneschal_common::db::Database::new(dir.path().join("worker.sqlite").to_str().unwrap())
                .await
                .unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(MockProvider::new(vec![MockResponse::Hang]));
        let tools = Arc::new(Mutex::new(ToolRegistry::new()));
        let (proactive_tx, mut proactive_rx) = mpsc::channel::<ProactiveEvent>(8);
        let (engine, mut event_rx) = DeepWorkerEngine::new(
            provider,
            tools,
            proactive_tx,
            params(false, ThinkingMode::External, 5),
        );
        engine.set_delegation_context(seneschal_common::db::DelegationContext::new(
            db.clone(),
            "chat-session",
            "/work",
        ));

        let id = engine
            .spawn_task_checked("tarea cancelable".to_string())
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while engine.active_count() == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(engine.cancel_all().await, 1);

        let mut saw_cancelled = false;
        let mut saw_other_terminal = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, event_rx.recv()).await {
                Ok(Some(WorkerEvent::Cancelled { task_id })) => {
                    assert_eq!(task_id, id);
                    saw_cancelled = true;
                }
                Ok(Some(WorkerEvent::Done { .. } | WorkerEvent::Failed { .. })) => {
                    saw_other_terminal = true;
                }
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => break,
            }
        }
        assert!(saw_cancelled, "missing terminal Cancelled event");
        assert!(
            !saw_other_terminal,
            "cancellation must not emit Done/Failed"
        );

        let announcement =
            tokio::time::timeout(Duration::from_millis(200), proactive_rx.recv()).await;
        assert!(
            announcement.is_err(),
            "a cancelled ledger task must not announce a result"
        );

        let row = db.get_delegation(&id).await.unwrap().unwrap();
        assert_eq!(
            row.status,
            seneschal_common::db::DelegationStatus::Cancelled
        );
        assert_eq!(
            row.delivery_status,
            seneschal_common::db::DeliveryStatus::NotRequired
        );
        assert!(row.terminal_event_claimed);
        // A second finish/cancellation path for the same row must not be able
        // to emit another terminal event.
        assert!(
            !engine
                .persist_and_claim_terminal(&id, TaskState::Cancelled, "[Tarea cancelada.]")
                .await
        );
    }
}
