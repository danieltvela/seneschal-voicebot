<script lang="ts">
  import { onMount } from "svelte";
  import {
    actionClassLabel,
    actionStatusLabel,
    canRevertAction,
    confidenceLabel,
    loadMemoryReview,
    loadTaskReview,
    originLabel,
    resolveTaskApproval,
    revertMemoryAction,
    taskStatusLabel,
    type ActionAuditRecord,
    type MemoryReview,
    type TaskReview,
  } from "../review";

  let memory = $state<MemoryReview | null>(null);
  let tasks = $state<TaskReview | null>(null);
  let loading = $state(true);
  let busyId = $state<string | null>(null);
  let error = $state<string | null>(null);
  let message = $state<string | null>(null);

  async function refresh(): Promise<void> {
    loading = true;
    error = null;
    try {
      const [memoryResult, taskResult] = await Promise.all([
        loadMemoryReview(),
        loadTaskReview(),
      ]);
      memory = memoryResult;
      tasks = taskResult;
    } catch (cause) {
      error = cause instanceof Error ? cause.message : String(cause);
    } finally {
      loading = false;
    }
  }

  onMount(() => {
    void refresh();
  });

  async function onRevert(action: ActionAuditRecord): Promise<void> {
    busyId = action.id;
    error = null;
    message = null;
    try {
      await revertMemoryAction(action.id);
      message = "Memory change reverted.";
      await refresh();
    } catch (cause) {
      error = cause instanceof Error ? cause.message : String(cause);
    } finally {
      busyId = null;
    }
  }

  async function onResolve(action: ActionAuditRecord, allow: boolean): Promise<void> {
    busyId = action.id;
    error = null;
    message = null;
    try {
      await resolveTaskApproval(action.id, allow);
      message = allow ? "Action approved." : "Action denied.";
      await refresh();
    } catch (cause) {
      error = cause instanceof Error ? cause.message : String(cause);
    } finally {
      busyId = null;
    }
  }
</script>

<section class="review" aria-label="Memory and task review">
  <div class="review-head">
    <div>
      <h2>Review</h2>
      <p class="subtitle">
        Profile, rules, memories, pending approvals and durable tasks. Memory
        changes show their origin and confidence and can be reverted.
      </p>
    </div>
    <button type="button" onclick={refresh} disabled={loading}>Refresh</button>
  </div>

  {#if message}
    <p class="notice" role="status">{message}</p>
  {/if}
  {#if error}
    <p class="error" role="alert">{error}</p>
  {/if}

  {#if loading && !memory && !tasks}
    <p>Loading review data…</p>
  {:else}
    {#if tasks && tasks.pending_approvals.length > 0}
      <section aria-label="Pending approvals">
        <h3>Pending approvals ({tasks.pending_approvals.length})</h3>
        <ul class="cards">
          {#each tasks.pending_approvals as approval (approval.id)}
            <li class="card">
              <div class="card-title">
                <strong>{approval.summary}</strong>
                <span class:tag={true} class:warn={approval.untrusted}>
                  {originLabel(approval.origin)}
                </span>
              </div>
              <p class="meta">
                {approval.tool} · {approval.action} ·
                {actionClassLabel(approval.action_class)}
                {#if approval.task_objective}
                  · Task: {approval.task_objective}
                {/if}
              </p>
              {#if approval.untrusted}
                <p class="warn-text">
                  Derived from untrusted content; human confirmation required.
                </p>
              {/if}
              <div class="actions">
                <button
                  type="button"
                  onclick={() => onResolve(approval, true)}
                  disabled={busyId === approval.id}
                >
                  Approve
                </button>
                <button
                  type="button"
                  class="danger"
                  onclick={() => onResolve(approval, false)}
                  disabled={busyId === approval.id}
                >
                  Deny
                </button>
              </div>
            </li>
          {/each}
        </ul>
      </section>
    {/if}

    {#if memory}
      <section aria-label="Profile">
        <h3>Profile ({memory.profile.length})</h3>
        {#if memory.profile.length === 0}
          <p class="meta">No profile facts stored.</p>
        {:else}
          <ul class="cards">
            {#each memory.profile as entry (entry.key)}
              <li class="card">
                <strong>{entry.key}</strong>
                <p>{entry.value}</p>
                <p class="meta">
                  Origin: {originLabel(entry.origin)} · Confidence:
                  {confidenceLabel(entry.confidence)}
                </p>
              </li>
            {/each}
          </ul>
        {/if}
      </section>

      <section aria-label="Immutable rules">
        <h3>Rules ({memory.rules.length})</h3>
        {#if memory.rules.length === 0}
          <p class="meta">No immutable rules stored.</p>
        {:else}
          <ul class="cards">
            {#each memory.rules as rule (rule.topic)}
              <li class="card">
                <strong>{rule.topic}</strong>
                <p>{rule.text}</p>
                <p class="meta">Origin: {originLabel(rule.origin)}</p>
              </li>
            {/each}
          </ul>
        {/if}
      </section>

      <section aria-label="Memories">
        <h3>Memories ({memory.memories.length})</h3>
        {#if memory.memories.length === 0}
          <p class="meta">No memories stored.</p>
        {:else}
          <ul class="cards">
            {#each memory.memories as entry (entry.id)}
              <li class="card">
                <div class="card-title">
                  <strong>#{entry.id} · {entry.category}</strong>
                  <span class="tag">{originLabel(entry.origin)}</span>
                </div>
                <p>{entry.content}</p>
                <p class="meta">
                  Confidence: {confidenceLabel(entry.confidence)}
                </p>
              </li>
            {/each}
          </ul>
        {/if}
      </section>

      <section aria-label="Action audit">
        <h3>Memory and action history ({memory.actions.length})</h3>
        {#if memory.actions.length === 0}
          <p class="meta">No audited actions yet.</p>
        {:else}
          <ul class="cards">
            {#each memory.actions as action (action.id)}
              <li class="card">
                <div class="card-title">
                  <strong>{action.summary}</strong>
                  <span class="tag">{actionStatusLabel(action.status)}</span>
                </div>
                <p class="meta">
                  {actionClassLabel(action.action_class)} · Origin:
                  {originLabel(action.origin)}
                  {#if action.untrusted}· Untrusted{/if}
                  {#if action.denial_reason}· {action.denial_reason}{/if}
                </p>
                {#if canRevertAction(action)}
                  <div class="actions">
                    <button
                      type="button"
                      onclick={() => onRevert(action)}
                      disabled={busyId === action.id}
                    >
                      Revert
                    </button>
                  </div>
                {/if}
              </li>
            {/each}
          </ul>
        {/if}
      </section>
    {/if}

    {#if tasks}
      <section aria-label="Durable tasks">
        <h3>Delegated tasks ({tasks.tasks.length})</h3>
        {#if tasks.tasks.length === 0}
          <p class="meta">No delegated tasks in the durable ledger.</p>
        {:else}
          <ul class="cards">
            {#each tasks.tasks as task (task.delegation_id)}
              <li class="card">
                <div class="card-title">
                  <strong>{task.objective_preview}</strong>
                  <span class="tag">{taskStatusLabel(task.status)}</span>
                </div>
                <p class="meta">
                  {task.kind} · {task.backend} · delivery:
                  {task.delivery_status}
                  {#if task.pending_approvals.length > 0}
                    · {task.pending_approvals.length} pending approval(s)
                  {/if}
                </p>
                {#if task.result_preview}
                  <p>{task.result_preview}</p>
                {/if}
                {#if task.last_error}
                  <p class="warn-text">{task.last_error}</p>
                {/if}
              </li>
            {/each}
          </ul>
        {/if}
      </section>
    {/if}
  {/if}
</section>

<style>
  .review {
    display: flex;
    flex-direction: column;
    gap: 1.25rem;
  }
  .review-head {
    display: flex;
    justify-content: space-between;
    align-items: flex-start;
    gap: 1rem;
  }
  h2,
  h3 {
    margin: 0 0 0.35rem;
  }
  .subtitle,
  .meta {
    margin: 0;
    color: #555;
    font-size: 0.9rem;
  }
  .cards {
    list-style: none;
    padding: 0;
    margin: 0.5rem 0 0;
    display: grid;
    gap: 0.5rem;
  }
  .card {
    border: 1px solid #ddd;
    border-radius: 8px;
    padding: 0.75rem;
    display: flex;
    flex-direction: column;
    gap: 0.35rem;
  }
  .card p {
    margin: 0;
  }
  .card-title {
    display: flex;
    justify-content: space-between;
    gap: 0.5rem;
    align-items: baseline;
  }
  .tag {
    font-size: 0.75rem;
    padding: 0.1rem 0.45rem;
    border-radius: 999px;
    background: #eef2ff;
    white-space: nowrap;
  }
  .tag.warn {
    background: #fef3c7;
  }
  .warn-text {
    color: #92400e;
    font-size: 0.85rem;
  }
  .actions {
    display: flex;
    gap: 0.5rem;
    margin-top: 0.25rem;
  }
  button.danger {
    color: #b91c1c;
  }
  .notice {
    color: #166534;
  }
  .error {
    color: #b91c1c;
  }
</style>
