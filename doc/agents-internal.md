# Agent System Internals — Architecture Reference

The agent system (`src/agents/`) enables Seneschal to delegate tasks to external sub-agents via different protocols: CLI subprocess, ACP JSON-RPC over stdio, HTTP remote (Hermes/OpenCode), and visible PTY sessions.

> **Concierge mode (`DEEP_WORKER_ENABLED=1`)**: external harnesses are the
> workshop. Their tools are not copied into the native pool and individual
> `run_{agent}` tools are not registered there. The native deep worker reaches
> them only through the awaitable `run_agent(agent, task)` handoff. Base and
> plugin agents are added to a dynamic catalogue (replace on re-add, remove on
> plugin deactivation), and awaitable handoffs are serialized per specialist.
> See [`deep-worker.md`](deep-worker.md).

## Architecture Overview

```
AgentRegistry (config layer)
   │
   └── AgentConfig[]
        ├── mode: "cli"      → fire-and-forget subprocess
        ├── mode: "acp"      → persistent JSON-RPC session
        ├── mode: "remote"   → HTTP transport (Hermes or OpenCode)
        └── mode: "visible"  → PTY visible in Terminal.app
              │
              ▼
         RunAgentTool (registered as "run_{name}")
              │
              ├── AcpSessionManager   (for acp mode)
              ├── HttpAgentTransport  (for remote mode)
              └── VisibleSessionManager (for visible mode)
              │
              ▼
         ProactiveEvent channel
              │
              ▼
         Pipeline main loop (speak result, handle questions)
```

## AgentConfig

```rust
pub struct AgentConfig {
    pub name: String,
    pub mode: String,              // "cli", "acp", "remote", "visible"
    pub command: Option<String>,
    pub acp_command: String,
    pub acp_warmup: bool,
    pub remote_url: String,
    pub remote_dir: String,
    pub remote_session_path: String,
    pub remote_message_path: String,
    pub remote_event_path: String,
    pub remote_api_key: String,    // non-empty = Hermes protocol
    pub when_to_use: String,       // LLM-facing delegation instructions
    pub prompt: String,             // agent-facing prompt
    pub description: String,        // tool definition description
    pub task_description: String,   // task parameter description
}
```

### Loading Order (AgentRegistry)

```
1. AGENTS=name1,name2 env vars (multi-agent format)
2. AGENT_COMMAND + AGENT_MODE (legacy single agent)
3. [[agents]] TOML array in config file
4. Empty registry (no agents)
```

Environment variable convention:
- `AGENTS=hermes,other` (comma-separated)
- Per-agent: `AGENT_{UPPER_NAME}_MODE`, `AGENT_{UPPER_NAME}_ACP_COMMAND`, `AGENT_{UPPER_NAME}_REMOTE_URL`, etc.

## ACP Session Manager

`AcpSessionManager` manages persistent ACP (Agent Communication Protocol) sessions via JSON-RPC 2.0 over stdio.

```rust
pub struct AcpSessionManager { /* DashMap<String, SessionEntry> */ }
```

### Session Lifecycle

```
SessionManager::get_or_create_session(agent_config)
    │
    ├── existing & alive → return (mark idle if was not busy)
    │
    └── new or dead:
        1. AcpWriter::spawn(acp_command)
           └── spawns subprocess with piped stdin/stdout
        2. writer.initialize(rx, cwd, viewer_mode)
           ├── sends {"method": "initialize", "params": {...}}
           └── sends {"method": "session/new", "params": {...}}
        3. Store session in DashMap with status "Idle"
```

### Session States

| State | Meaning |
|-------|---------|
| `Idle` | Ready to accept a prompt |
| `Busy` | Currently processing (don't reuse until done) |
| `NeedsInput` | Agent requested user input (permission) |
| `Done` | Task completed |
| `Error` | Task failed |
| `Closed` | Session terminated |

### Key Methods

```rust
pub fn get_or_create_session(&self, config: &AgentConfig) -> Result<(String, ...)>;
pub fn mark_session_idle(&self, agent_name: &str);
pub fn mark_session_busy(&self, agent_name: &str);
pub fn close_session(&self, session_id: &str);
pub fn send_user_message(&self, agent_name: &str, text: &str);
pub fn prewarm_agent(&self, config: &AgentConfig);
pub fn cleanup_idle_sessions(&self, timeout_secs: u64);
```

### Health Check & Recovery

`get_healthy_session()` — if `writer.is_alive()` returns false:
1. Calls `close_session()` to clean up.
2. Retries `create_session()` with **exponential backoff** (`agent_acp_restart_backoff_secs` → `agent_acp_restart_max_backoff_secs`).

## AcpWriter (JSON-RPC stdio)

```rust
pub struct AcpWriter { /* child process, stdin writer */ }
```

### JSON-RPC Methods Sent

| Method | Direction | Purpose |
|--------|-----------|---------|
| `initialize` | Client → Server | Handshake; expects `protocolVersion: 1` |
| `session/new` | Client → Server | Create new session; expects `sessionId` |
| `session/prompt` | Client → Server | Send user prompt; expects task result |
| `session/cancel` | Client → Server (notification) | Cancel running task by request ID |
| `session/list` | Client → Server | List all sessions |
| `session/fork` | Client → Server | Fork existing session |
| `session/load` | Client → Server | Load persisted session |

### Drop Behavior
`Drop::drop` sends `SIGKILL` via `libc::kill` to the child PID.

## Remote Transport (HTTP)

`HttpAgentTransport` (aliased `OpenCodeHttpTransport`) handles both Hermes and OpenCode protocols.

### Protocol Detection
- **Hermes mode:** `remote_api_key` is set → `Authorization: Bearer <key>` header
- **OpenCode mode:** `remote_api_key` is empty → `x-opencode-directory: <dir>` header

### Endpoints

| Purpose | OpenCode | Hermes |
|---------|----------|--------|
| Session/Run creation | `POST /session` | `POST /v1/runs` |
| Message submission | `POST /session/{id}/message` | `POST /v1/runs` (reuses create path) |
| SSE event stream | `GET /event` | `GET /v1/runs/{id}/events` |
| Cancel | CancellationToken only | `POST /v1/runs/{id}/stop` |

### Key Methods

```rust
pub async fn get_or_create_session(&self) -> Result<OpenCodeSession>;
pub async fn submit_prompt(&self, session_id: &str, prompt: &str, cancel: CancellationToken) -> Result<String>;
pub fn subscribe_events(&self, session_id: &str) -> (mpsc::Receiver<OpenCodeMilestone>, CancellationToken);
pub fn subscribe_hermes_events(&self, run_id: &str) -> (mpsc::Receiver<HermesMilestone>, CancellationToken);
```

## Event Parsing (SSE)

Both protocols produce SSE text streams that are parsed into milestone events for proactive narration.

### Hermes SSE Events

| SSE event | HermesEvent variant | Milestone |
|-----------|---------------------|-----------|
| `run.started` | `RunStarted` | "Iniciando tarea remota" |
| `run.completed` | `RunCompleted` | (skipped) |
| `run.failed` | `RunFailed` | (skipped) |
| `tool.started` | `ToolStarted` | "Está usando {tool_name}" |
| `tool.completed` | `ToolCompleted` | "Terminó de usar {tool_name}" |
| `approval.request` | `ApprovalRequested` | "Hermes pide permiso para {action}" |

### OpenCode SSE Events

| SSE event | OpenCodeEvent variant | Milestone |
|-----------|----------------------|-----------|
| `tool.invoked` | `ToolInvoked` | "Está usando {tool_name}" |
| `tool.completed` | `ToolCompleted` | "Terminó de usar {tool_name}" |
| `permission.requested` | `PermissionRequested` | "OpenCode pide permiso para {action}" |

## Visible Agent Mode (PTY)

When `mode = "visible"`, the agent runs in a pseudo-terminal with a Terminal.app window showing live output.

```rust
pub struct VisibleSession { /* NativePtySystem, PTY master, child process */ }

pub fn spawn(command: &str, agent_name: &str, session_dir: &str) -> Result<Self>;
pub fn send(&mut self, text: &str);
pub fn receive(&mut self) -> Option<String>;
pub fn close(self);
pub fn is_alive(&self) -> bool;
```

Uses `portable_pty` crate for cross-platform PTY support (macOS Terminal integration is platform-specific via `osascript`).

## Herdr Agent Mode (pane-backed)

When `mode = "herdr"`, the agent runs in a Herdr-managed pane and Seneschal
drives it through the `herdr` CLI. `HerdrSessionManager` maps the configured
agent name to a live Herdr agent/pane and reuses it across turns.

```rust
pub struct HerdrSession {
    pub agent_name: String,
    pub pane_id: String,
    pub cwd: String,
    pub kind: String,
    pub created_by_us: bool,
}

pub fn ensure(agent_name, launch_command, cwd) -> Result<HerdrSession>;
pub fn prompt(agent_name, text, timeout) -> HerdrPromptResult;
pub fn status(agent_name) -> Result<HerdrStatus>;
pub fn cancel(agent_name) -> Result<()>;
```

It uses `agent prompt --wait`, `agent read --source recent-unwrapped`,
`agent get` and `agent send-keys`. It requires `HERDR_ENV=1`; see
[`design/38-herdr-pi-spike.md`](design/38-herdr-pi-spike.md).

## ProactiveEvent Channel

All agent results and questions flow through a single `mpsc::channel<ProactiveEvent>`.

```rust
pub enum ProactiveEvent {
    AgentResult { task, result, tool_call_id, correlation_id },
    AgentQuestion { task_id, agent_name, question, options, response_tx },
    AgentMilestone { agent_name, milestone, correlation_id },
    InferenceDaemon { message },
    McpNotification { server_name, method, params },
    L1Saturated { total_chars, threshold },
    PluginSwitch { plugin_id },
    DeviceConnected,
}
```

The main pipeline loop drains this channel and injects results as LLM context or speaks them directly via TTS.

## Startup Sequence

```
1. AgentRegistry::from_config_and_env(config.agents)
2. Arc<AcpSessionManager>::new()
3. Arc<VisibleSessionManager>::new()
4. For each agent:
   a. Create RunAgentTool
   b. If remote → attach HttpAgentTransport
   c. If acp → attach AcpSessionManager
   d. If visible → attach VisibleSessionManager
   e. Register as "run_{name}" in ToolRegistry
5. If acp_warmup → spawn prewarm task
6. If keepalive → spawn AcpKeepAliveDaemon
```

## Durable delegation ledger (issue #8)

Every delegated task is persisted in SQLite (`delegated_tasks`, migration owned
by `crates/seneschal-common/src/db/delegations.rs`) **before** work is
dispatched:

- `delegation_id` is also the real result's `correlation_id`.
- `owner_instance_id` is generated once per Seneschal process. Startup
  reconciliation only touches rows owned by a previous process, so repeating
  it in one process cannot interrupt live work.
- States: `running`, `recovering`, `completed_pending_delivery`, `delivered`,
  `interrupted`, `failed`, `cancelled`. Delivery state is separate
  (`not_required`, `pending`, `in_flight`, `delivered`).
- Terminal writes are first-result-wins compare-and-swap updates; a duplicate
  completion returns "already recorded" and never emits a second event.
- `terminal_event_claimed` is an atomic one-shot claim separate from the work
  status (`Cancelled`, `Failed`, ...). `Cancelled` is persisted before the
  runtime token is fired, so the runtime's own finish can still produce one
  terminal event; the claim is shared by the external-agent and deep-worker
  backends and suppresses any second authorization/emission (including
  repeated cancellations and late duplicate finishes).
- A voice-facing result is persisted with `delivery_status=pending` before the
  `AgentResult` event. The main loop atomically claims it
  (`pending -> in_flight`) before handing the notification to the pipeline.
  `llm_task` carries the delegation id through the turn and acknowledges it
  (`in_flight -> delivered`) only after the assistant message is durably
  committed to history. A cancelled, failed or otherwise uncommitted turn (or a
  failed assistant save) releases the claim back to `pending` instead of
  marking it delivered. The frame carries the delegation id as its idempotency
  key. If the process dies between claim and acknowledgement, startup resets
  the row to `pending`, so an unconfirmed handoff is retried instead of lost.
  Failed lookups/claims/sends requeue or release the claim rather than dropping
  it.
- `AnnouncementWindow` deduplicates queued delegation IDs and preserves
  durable pending announcements across barge-in/`interrupt()`.
- Nested agent calls are recorded as `nested_agent` with
  `delivery_status=not_required`; their result is consumed by the live parent
  and is never announced independently.

### Recovery matrix at startup

| Persisted row | Action |
|---|---|
| Terminal with `delivery_status=pending` | Queue the stored result once; no backend call |
| Terminal with `delivery_status=in_flight` | Reset to `pending`, then queue the stored result once |
| Previous-owner deep worker / nested | `interrupted` (outcome unknown); never respawn |
| Previous-owner CLI/visible/Herdr/OpenCode/Hermes | `interrupted`; objective never replayed |
| Previous-owner ACP with session + original prompt id | `recovering`; only the `session/resume` handshake is bounded, then the shared collector continues through the normal result path (real proactive channel, permission gate, session events, shared writer). The ledger stays `recovering` until the original request answers |
| ACP resume unsupported, missing backend, handshake timeout or ambiguous sibling prompts | `interrupted` |
| Verified ACP unknown session (`-32002`) | `failed` |
| Original ACP request cancelled | `cancelled`; never resumed |
| Recovered ACP transport lost before the terminal response | `failed` without a fabricated result/announcement |

ACP pre-warm and keep-alive are started only after reconciliation, and both
refuse a session that is busy or waiting for input, so warm-up traffic can
never be appended to a recovered prompt's result.

Recovered ACP collectors acquire the session's inbound receiver before recovery
reports success and before returning `Reattached`; live ACP delegations also
acquire that receiver before writing any prompt. A second delegation therefore
blocks until the recovered collector releases ownership, and its response can
never be discarded or merged into the recovered result. Recovered work is
registered in the same live task map as normal tasks, so `status` and `cancel`
see and can cancel it, and cancellation is one-shot through the terminal-event
claim.

`session/load` and restored history are never treated as proof that an
in-flight prompt completed. No recovery path resubmits the objective.
