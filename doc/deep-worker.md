# Deep Worker → Conserje (native secondary LLM)

> Issue #236. The native deep worker is the **concierge** inside the Seneschal
> process: it owns personal context, native read-only tools, task lifecycle and
> routing. External harnesses form the **workshop** (taller) and receive one
> awaitable handoff at a time.

```
Voz
 ├─ run_deep_task        → create a detached task (background)
 └─ deep_task_control    → status / cancel (foreground, immediate answer)
        │
        ▼
CONSERJE (native deep worker)
 ├─ context snapshot: profile, rules, memories, summary + recent turns
 ├─ quick_search, read_file, list_dir, calendar/reminders,
 │  recover_historical_context (read-only)
 ├─ routing through a structured specialist catalogue
 ├─ TaskRegistry: queued → running/awaiting specialist → terminal
 ├─ one awaitable run_agent(agent, task) handoff per specialist
 └─ fallback: native tools when no specialist fits
        │
        ▼
TALLER (external agents, each with its own skills/plugins)
 ├─ OpenCode  → code, repository, tests
 ├─ Hermes    → research, multi-step execution
 ├─ OpenClaw  → capabilities declared by its own configuration
 └─ plugin/harness agents
```

**Principle**: the speech model stays lean. All heavy work, personal context
assembly and specialist routing happen in the concierge. Specialists do not
speak directly: their result returns to the concierge, which summarises it for
voice.

## Components

| Piece | Location | Notes |
|---|---|---|
| Engine (loop, lifecycle, routing, cancel) | `crates/seneschal-worker/src/engine.rs` | `DeepWorkerEngine` |
| Task registry | `crates/seneschal-worker/src/task.rs` | Typed states + bounded history |
| Foreground control | `crates/seneschal-worker/src/task_control.rs` | `deep_task_control` |
| Context contract | `crates/seneschal-worker/src/context.rs` | `TaskContextProvider` + snapshot |
| Voice → concierge | `crates/seneschal-worker/src/run_deep_task.rs` | Background tool |
| Concierge → specialist | `crates/seneschal-worker/src/agent_delegate.rs` | Awaitable `run_agent` |
| Specialist catalogue | `crates/seneschal-extras/src/deep_worker_bridge.rs` | Add/replace/remove agents |
| Context provider | `src/worker_context.rs` | Canonical files + live `LlmSession` |
| Awaitable transports | `crates/seneschal-extras/src/run_agent.rs::run_await` | Serialized per specialist |
| Secondary LLM client | `seneschal-core/src/llm/provider.rs::create_deep_worker_provider` | Own endpoint/model/sampling |

## Task flow

1. The voice model calls `run_deep_task(task)`. The pipeline emits the
   acknowledgement, starts the processing sound and persists the **abbreviated**
   delegation exchange (anti-#221).
2. `TaskRegistry` records the task synchronously before the future is spawned.
3. At task start the engine captures a `TaskContextSnapshot`:
   - canonical `USER_PROFILE.md`, `INMUTABLE_RULES.md`, `MEMORIES.md`;
   - conversation summary and the last bounded user/assistant turns;
   - preferred language and the original task.
4. The concierge loops over its native pool and, when needed, performs one
   awaitable `run_agent(agent, task)` handoff. The selected route is recorded in
   the task registry and emitted as `RouteSelected` progress.
5. The specialist result returns to the concierge, which produces the final
   voice-facing summary.
6. A successful result becomes one `ProactiveEvent::AgentResult` without
   `tool_call_id` → `AnnouncementWindow` → one spoken announcement. Worker
   tool-calling never enters the voice history.

Tasks can also originate outside a voice turn. `spawn_external_task(prompt,
label, announcement_prefix)` inserts the same registry record and uses the
same engine/timeout/cancel path, but:
- is gated by a separate concurrency limit (`set_external_concurrency`) so
  channel traffic cannot starve voice delegations;
- shows a short `label` in status/TUI while the LLM receives the full prompt;
- prepends the deterministic source envelope to completed results (errors and
  timeouts keep their machine-readable prefixes).

The Buzz bridge is the first user of this door; see
[`42-buzz-integration.md`](42-buzz-integration.md).

## Task lifecycle

`TaskState` is explicit:

`Queued → RunningNative → AwaitingSpecialist → RunningNative → Completed`

plus terminal `Failed`, `Cancelled` and `TimedOut`.

- `status(task_id?)` reports active and recently finished tasks, route and age.
- `cancel(task_id)` cancels **only** that task.
- `cancel` requires an id; `task_id = "all"` is the explicit way to cancel every
  active task. An omitted id is rejected so a vague voice command cannot wipe
  unrelated work.
- Cancellation is confirmed by the foreground control tool; the worker does not
  queue a second spoken result for a cancelled task.
- Timeout fires the task token before returning, so a spawned specialist
  delegation observes cancellation instead of becoming an orphan.
- A dispatched task remains detached from barge-in. Only explicit control,
  timeout and process exit cancel it.
- Task history is bounded (32 finished tasks); active work is never evicted.

## Routing and handoff

The router is a policy inside the concierge, not a second LLM. The specialist
catalogue comes from base `[[agents]]`/`AGENTS` plus agents contributed by
plugins; activation replaces duplicates and deactivation removes them.

Rules:

- The specialist pool exposes **only** `run_agent(agent, task, context?)`.
  Individual `run_{agent}` tools are never registered in the concierge pool:
  those are fire-and-forget and would return an ack instead of the specialist
  result. `context` carries only the minimum data needed by the specialist;
  native personal context is not dumped wholesale.
- The handoff is awaitable and serialized per specialist because ACP sessions,
  remote sessions and Hermes run ids cannot safely share parallel turns.
- The task's cancellation token is used for the handoff. The engine never calls
  the transport-wide cancel token, which would poison later tasks.
- In an awaitable handoff, remote milestone narration is suppressed: status and
  synthesis belong to the concierge, not to the external harness.
- If no specialist fits or none is configured, the concierge uses its native
  tools and explains any real limitation.
- If a specialist accepted the work and later failed/timed out, the concierge
  reports failure or uncertainty. It does not blindly re-run the task elsewhere,
  because that could duplicate side effects.

## Native pool

With `DEEP_WORKER_ENABLED=1`, the concierge pool contains:

- `quick_search` when a search provider is configured.
- `read_file` and `list_dir`.
- `apple_events` for calendar/reminders when `APPLE_EVENTS_ENABLED=1`.
- `recover_historical_context` once the database exists (read-only FTS).
- `run_agent` when at least one specialist is registered.
- Internal task-control entry points (voice gets `deep_task_control`).

Deliberately **not** in the native pool:

- `write_file`, `run_shell`, `take_screenshot`, `deep_research`.
- Individual `run_{agent}` tools.
- All-purpose MCP servers.
- Plugin skills/prompts and their MCP servers.

Specialist-specific capabilities belong to the harness that owns them. Plugin
agents still appear in the catalogue through `run_agent`.

## Thinking modes

- **`external`** (default): a plan step with no tools and thinking enabled, then
  the tool loop without thinking. Avoids the Jinja thinking/tools conflict.
- **`inline`**: one loop sending `chat_template_kwargs` alongside tools. It is
  opt-in and requires a verified backend (vLLM with
  `--enable-reasoning --reasoning-parser`).

Reasoning-parser servers deliver thinking on `delta.reasoning_content`; the
engine exposes it as `StreamToken::Reasoning` and uses it for the plan when
`content` is empty. Reasoning is progress, never spoken.

Thinking flag styles (`DEEP_WORKER_THINKING_STYLE`, same values as
`LLM_THINKING_STYLE`): `kwargs`, `effort`, `ollama`, `none`, `auto`.

Recommended policy: speech with thinking off; concierge with
`DEEP_WORKER_THINKING=true` and a mode verified on the host.

## Observability

- `deep_worker` TUI/Control rows via the existing `SessionEvent` channel.
- Events: task started, thinking/plan, tool calls/results, `RouteSelected`,
  done/failed/cancelled/timed-out.
- `deep_task_control` returns an immediate foreground answer for voice.
- Task status is authoritative in `TaskRegistry`, not inferred from error
  message prefixes.

## Configuration

Flat `deep_worker_*` keys plus `DEEP_WORKER_*` overrides. See
[`env-vars.md`](env-vars.md) for the complete table.

```toml
deep_worker_enabled = true
deep_worker_url = "http://127.0.0.1:8006"
deep_worker_model = "qwen3-dense"
deep_worker_thinking = true
deep_worker_thinking_mode = "external"
deep_worker_max_tokens = 8192
deep_worker_temperature = 0.6
deep_worker_max_iterations = 10
deep_worker_timeout_ms = 300000
deep_worker_vision_enabled = false   # routes EYES to the worker endpoint; does not add take_screenshot
```

`DEEP_WORKER_URL` and `DEEP_WORKER_MODEL` are required when enabled;
`DEEP_WORKER_THINKING_MODE` must be `external` or `inline`.

## Presentation Board (issue #47)

When `PRESENTATION_PORT` is configured, the binary creates one ephemeral
`PresentationService` and the deep worker publishes into it:

- every successful `TaskOutcome` automatically becomes a `text/plain` document
  **before** Control truncates `AgentTaskCompleted` to 32 KiB;
- a task that already used the concierge-only `present_content` tool keeps its
  richest deliverable and does not receive the automatic text fallback;
- failed, cancelled and timed-out tasks create no automatic document;
- tool calls leaked as plain text/XML in the final answer are rejected and
  retried (or fail cleanly) rather than shown on the board or announced;
- task correlation comes from the worker's task-local `TaskScope`, never from
  an LLM-supplied `task_id`; automatic result documents remain task-owned,
  while explicit concierge documents are editable from later follow-up tasks
  via `present_content` `action="list"`/`action="read"` and `document_id`.
  Documents can store a bounded `source` (Mermaid code/recipe/attribution)
  so edits do not depend on previous staging files;
- Mermaid diagrams publish natively with `present_content type="mermaid"` and
  `source`; Rust encodes and fetches the PNG from mermaid.ink and stores the
  source for later changes;
- for media at a direct public HTTP(S) URL, `present_content`
  `type="remote_file"` downloads it natively in Rust (no OpenCode/Hermes and
  no bytes in the LLM context). The downloader enforces public HTTP(S) only,
  blocks loopback/private/link-local/CGNAT/multicast resolved addresses,
  revalidates redirects, pins a validated address, caps at `max_blob_bytes`
  and preserves the server MIME;
- for local media, the task message includes a task-owned staging directory
  under `<db-dir>/presentation-staging/<task_id>`. The concierge asks its
  specialist to save the downloaded file there (if a specialist is genuinely
  needed) and calls `present_content` with `type="file"` and a path relative
  to that directory. Rust reads the file directly (no `read_file`, no base64
  through the model), rejects traversal/absolute/symlink escapes, removes the
  file after publication and cleans the task directory at terminal state;
  startup clears stale staging entries from previous runs.

The dedicated authenticated HTTP/SSE adapter and embedded viewer live in
`seneschal-control` and never expose `/control/*`. The spoken announcement,
voice history and barge-in behavior are unchanged. The store is in-memory and
bounded; see [`design/47-presentation-board.md`](design/47-presentation-board.md).
`present_content type="file"` reads media directly from the task-owned staging
zone instead of routing image bytes or base64 through the model context.

## Zero-regression contracts

- `DEEP_WORKER_ENABLED=0` (default): legacy wiring is unchanged — MCP, agents
  and plugin tools in the voice registry, vision against the speech LLM, no
  `run_deep_task` or `deep_task_control`.
- ACP/CLI/remote/visible/Herdr modes keep their existing voice paths; only the
  awaitable handoff adds the delegation lock and per-task cancellation.
- Worker results never persist as voice tool exchanges.
- Barge-in never cancels a dispatched task; a pending launch is still skipped
  by the background branch.
- The concierge history contains only the abbreviated delegation exchange,
  never worker internals or specialist tool calls.

## Malformed tool arguments

The worker also detects tool-call syntax leaked into `content` as plain text:
XML (`<tool_calls><invoke name="quick_search">…`), DeepSeek DSML tokens such
as `<｜DSML｜ call>` (fullwidth vertical bars and internal whitespace are
normalized), and other common function-call tags. This happens when a backend
stops parsing tool syntax because tools were stripped for the forced final
iteration; parallel structured calls received while tools are present already
emit one `StreamToken::ToolCall` per `index` and execute normally. Leaked
pseudo-calls (including multi-call blocks) are never executed, announced or
published to the Presentation Board; the worker asks for either structured
tool calls or a plain final answer, with at most two corrective retries. If the
model keeps returning markup, the task fails cleanly with a
`Deep worker error:` result and no automatic board document.

The worker validates each streamed tool call's arguments as JSON before it
executes or replays them. If a generation is truncated (for example
`finish_reason=length` while emitting a large `present_content` call), the
incomplete call is discarded, never echoed back to the model server (which
would reject the next request with `400 invalid tool arguments JSON`), and the
worker receives a bounded corrective retry (at most two) asking for shorter
valid arguments or a concise final answer. Valid sibling calls in the same
parallel batch still execute. `DEEP_WORKER_MAX_TOKENS` defaults to `8192` to
leave headroom for thinking + large tool arguments.

## Tests

- Unit in `seneschal-worker`: task states/cancel/timeout, context rendering,
  routing, foreground control, engine loop, thinking modes, delegate,
  malformed/truncated tool-argument rejection and corrective retries, plus
  detection of textual/XML tool calls leaked into final content (never
  executed or published).
- Unit in `seneschal-extras`: catalogue add/replace/remove, awaitable
  delegation, relay diagnostics.
- Context provider unit in `src/worker_context.rs`.
- E2E wiremock: `e2e_deep_worker_delegation_flow`,
  `e2e_deep_worker_survives_barge_in`,
  `e2e_deep_worker_disabled_is_transparent`,
  `e2e_deep_task_control_is_foreground`.
- `make qa` covers formatting, clippy, workspace tests, feature tests, e2e,
  build and (full mode) audits/coverage.
