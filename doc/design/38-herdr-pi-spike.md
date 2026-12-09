# ADR — Herdr-backed agent transport (pi spike)

**Status:** implemented (transport slice; active-agent router pending)
**Date:** 2026-12-04

## Context

Seneschal already delegates to external agents through `run_agent` with four
transport modes: `cli`, `acp`, `remote` (OpenCode/Hermes HTTP) and `visible`
(PTY + Terminal). The visible mode proved that a persistent, user-visible agent
session is useful, but turn boundaries are inferred from idle output timeouts
and the session is hard to control from another TUI.

Herdr is a terminal multiplexer for coding agents. Its CLI can split panes,
start recognized agents, submit prompts, wait for lifecycle states (`idle`,
`working`, `blocked`, `done`, `unknown`), read recent output and send keys.
That makes it a better transport for a persistent `pi` TUI than the current PTY
scraper, while keeping both TUIs visible.

This spike validates the transport only. It deliberately does not implement the
full "active agent" voice router (the mode where every utterance is forwarded
to the pi pane).

## Decisions

1. **Herdr is a new `run_agent` mode, not a parallel system.**
   `AgentConfig.mode = "herdr"` reuses `RunAgentTool`, its async path and the
   existing `ProactiveEvent::AgentResult` channel. No new voice-loop concepts
   are introduced in this spike.

2. **`HerdrSessionManager` survives across turns.**
   It maps the configured agent name to a Herdr agent/pane and reuses it. The
   agent context lives in pi; Seneschal never resends history.

3. **Use Herdr's agent surface, not raw pane keystrokes.**
   `agent prompt --wait`, `agent read`, `agent get` and `agent send-keys` are
   the contract. `pane split` + `agent start` is used only to create the
   session. If pi is not a recognized Herdr kind, the integration fails with a
   clear error; a raw-pane fallback can be added later.

4. **Configuration reuses existing agent fields for the spike.**
   `name` is the Herdr agent name, `command` is the launch command (its first
   token is used as `--kind`), and `remote_dir` is the working directory.
   Dedicated `herdr_*` fields can be added once the shape is validated.

5. **Turn state is conservative.**
   A prompt is only submitted when Herdr reports `idle` or `done`. `working`
   returns "busy"; `blocked` returns the approval text; `unknown` is not
   treated as ready. Timeouts and `agent_prompt_stalled` are reported as
   uncertain and are never retried automatically.

6. **The pane is user-visible and user-owned.**
   Seneschal uses `--no-focus`, does not close panes on shutdown and does not
   answer approvals automatically. The user can send `ctrl+c` through the
   `cancel` command.

## Topology

```
voice / concierge deep worker
        │ run_agent(pi, task)  ← only the awaitable handoff is exposed
        ▼
  RunAgentTool (mode=herdr)
        │
  HerdrSessionManager
        │ herdr CLI
        ▼
  Herdr pane: pi TUI
```

## Flow

1. `ensure`: if `herdr agent get <name>` succeeds, reuse the agent. Otherwise
   run `pane split --current --direction right --cwd <cwd> --no-focus`, then
   `agent start <name> --kind <kind> --pane <pane_id>`.
2. `prompt`: check `agent get`; only `idle`/`done` proceed. Read a snapshot,
   run `agent prompt --wait --timeout`, then read again and return the delta.
3. `blocked`: return the approval text to the caller; the user answers in the
   pane or later via a key mapping.
4. `cancel`: `agent send-keys <name> ctrl+c`.
5. The result is returned to the deep worker or announced through
   `ProactiveEvent::AgentResult` on the voice path.

Inline commands supported by the tool in `herdr` mode:

- `launch` / `open`: create or attach the pane without sending a task.
- `status`: report the Herdr lifecycle state.
- `cancel`: send `ctrl+c` to the agent.

## Configuration

```toml
[[agents]]
name = "pi"
mode = "herdr"
command = "pi"
remote_dir = "/home/me/projects/example"
when_to_use = "Coding and repository work in the current workspace."
```

Requirements:

- Seneschal must run inside a Herdr-managed pane (`HERDR_ENV=1`).
- `herdr` must be in `PATH` (or set `HERDR_BIN`).
- The Herdr agent name must match `[a-z][a-z0-9_-]{0,31}`; Seneschal sanitizes
  the configured name.
- `command` may be omitted when attaching to an existing agent with that name.

Env-var equivalent:

```bash
AGENTS=pi
AGENT_PI_MODE=herdr
AGENT_PI_COMMAND=pi
AGENT_PI_REMOTE_DIR=/home/me/projects/example
```

## Failure modes

| Failure | Behavior |
|---|---|
| Not inside Herdr / CLI missing | `herdr` mode returns a configuration error; other modes are unaffected. |
| pi not a recognized kind | `agent start` error; no raw-pane fallback in this spike. |
| Agent working | `Busy` result; no prompt is sent. |
| Approval dialog | `Blocked` result with recent output. |
| `--wait` timeout | `Timeout` result; no automatic retry. |
| `agent_prompt_stalled` | `Timeout { uncertain: true }`; the caller must not resend blindly. |
| TUI alternate screen | `agent read` may return only the viewport; long final answers may be truncated. File fallback is a follow-up. |

## Diagnostics

Run the smoke example with `--raw` inside Herdr to print the raw JSON/text for
`agent list`, `agent get`, `agent read` and `pane read`:

```bash
cargo run -p seneschal-agents --example herdr_smoke -- --agent pi --kind pi --raw
```

If Herdr reports `unknown`, the manager still falls back to `pane read` for
output, but it does not send prompts in that state. This distinguishes a parser
gap (the pane shows live output) from an agent that failed to start (the pane
is empty or at a setup screen).

## Test plan

- Unit tests in `seneschal-agents` with a mock `HerdrRunner`: launch/reuse,
  prompt/read, busy, blocked, timeout, name sanitization, JSON extraction.
- Unit test in `seneschal-extras`: `RunAgentTool` with `mode = "herdr"` and no
  manager returns a clear configuration error.
- Manual smoke: `cargo run -p seneschal-agents --example herdr_smoke` inside a
  Herdr pane.
- Live validation: start Seneschal inside Herdr with a `pi` agent configured
  and ask for a small task.

## Non-goals

- Voice-level active-agent routing.
- Automatic approval answering.
- Multi-workspace fleet registry.
- Desktop integration.
- File-based fallback for alternate-screen output.
