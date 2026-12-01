# Main Process — Complete Flow

This document describes the full lifecycle of `async_main()`: how the process starts up, which tasks are spawned, and how audio flows through the pipeline from microphone to speaker.

---

## Startup Sequence

```
async_main()
  │
  ├─ Init tracing (to seneschal.log if TUI enabled)
  ├─ Load .env (dotenvy)
  ├─ Load config (Config::from_env)
  ├─ Device/voice listing shortcuts (--list-devices, --list-voices)
  ├─ Create proactive event channel
  ├─ Register tools (CurrentTime, ReadClipboard, SetClipboard, OpenApp,
  │   SetConversationMode, RunShell [conditional],
  │   TakeScreenshot [requires vision-capable LLM],
  │   WebSearch [conditional],
  │   RunAgent [ACP mode or agent_command set],
  │   MCP tools [if mcp_command configured])
  ├─ ACP pre-warm (optional — spawns Hermes agent, runs session/new handshake)
  ├─ MCP server init (optional — spawns, discovers tool definitions, registers McpToolProxy)
  ├─ Init DB (SQLite) — load session, history, profile facts, memories
  ├─ Build system prompt (base + [USER PROFILE] + [MEMORIES] + tools)
  ├─ Init LLM session (LlmSession::from_history)
  │     same history slice is later seeded into the TUI (hard-capped at 100)
  ├─ Self-managed LLM process (optional — start + supervise if llm_self_managed)
  ├─ Init primary LLM client (OpenAIClient → /v1/chat/completions)
  ├─ InferenceDaemon (optional — background reasoning at fixed interval)
  ├─ EyesDaemon (optional — screenshots → primary vision LLM at fixed interval)
  ├─ Init WhisperSTTVAD (unified STT + VAD via whisper-cpp-plus, Silero VAD)
  ├─ ContextLens + IdentityAnalyzer (speaker verification via sherpa_onnx)
  ├─ AmbientBuffer (ambient context storage)
  ├─ Init TTS (TtsEngine: avspeech/AVSpeechSynthesizer or kokoro/ONNX)
  ├─ Init AudioOutput (CPAL)
  ├─ Init AudioCapture (CPAL, bounded channel 200 slots)
  ├─ Pipeline FSM state (watch channel: PipelineState)
  ├─ Spawn permanent pipeline tasks: llm_task, sen_task, tts_task, consolidation_task
  ├─ Spawn FSM observer (logs state transitions + control broadcast)
  ├─ Spawn TUI (feature flag) — rehydrates chat from session history + Splash
  ├─ Spawn Remote WebSocket server (feature flag)
  ├─ Spawn Control API HTTP+SSE server (feature flag)
  ├─ Startup consolidation (if context already exceeds idle threshold)
  └─ Startup greeting → transcript_tx(SystemNotification) → triggers LLM → speech out
```

---

## Spawned Tasks

| Task | Module | Trigger to start | Blocked on |
|------|--------|-----------------|------------|
| `llm_task` | `pipeline/llm_task.rs` | spawned at boot | `transcript_rx` (mpsc channel) |
| `sen_task` | `pipeline/sen_task.rs` | spawned at boot | `llm_tx` (mpsc channel from llm_task) |
| `tts_task` | `pipeline/tts_task.rs` | spawned at boot | `sentences_rx` (mpsc channel from sen_task/llm_task) |
| `consolidation_task` | `pipeline/consolidation.rs` | spawned at boot | timer + LLM completion detection via FSM |
| `InferenceDaemon` | `daemon.rs` | spawned at boot (optional) | interval timer |
| `EyesDaemon` | `eyes.rs` | spawned at boot (optional) | interval timer |
| `TUI` | `tui/` | spawned at boot (feature flag) | TUI events |
| `Remote WS server` | `remote/` | spawned at boot (feature flag) | WebSocket connections |
| `Control API server` | `control/` | spawned at boot (feature flag) | HTTP+SSE connections |
| `ACP pre-warm` | inline `tokio::spawn` | if agent_mode="acp" | Hermes spawn + init |
| FSM observer | inline `tokio::spawn` | spawned at boot | `pipeline_state_rx` (watch channel) |

---

## Pipeline Architecture

The pipeline uses a **channel-based architecture** with four permanent tasks connected by async mpsc channels for per-utterance flow. An FSM (`PipelineState` via watch channel) tracks pipeline-wide state transitions.

```
transcript_tx ──► llm_task ──► llm_tx ──► sen_task ──► sentences_tx ──► tts_task ──► speakers
(transcript_rx)     (llm_rx)                   (sentences_rx)
```

Communication primitives:
- **mpsc channels**: transcript → llm → sen → tts (per-utterance data)
- **watch channel**: `PipelineState` (FSM, shared across tasks)
- **broadcast channel**: `events.barge_in_tx` (barge-in cancellation, 16 slots)
- **AtomicBool**: `play_cancel` (TTS playback interruption), `tts_muted`

---

## Main Audio Loop

The audio loop runs in `async_main()` inside a `tokio::select!`. CPAL delivers audio chunks to a bounded `async_channel` (200 slots). The loop processes each chunk through the unified `WhisperSTTVAD` (STT + VAD).

```
AudioCapture (CPAL)
  └─ bounded async_channel (200 slots) — AudioChunk (arbitrary sample rate, i16 → f32)
       └─ main loop: recv AudioChunk
            └─ AudioBuffer.write()
            └─ WhisperSTTVAD.process_chunk()
                 ├─ Internal Silero VAD (WhisperVadProcessor)
                 ├─ SpeechStart → emits SpeechEvent::SpeechStart
                 ├─ accumulates speech samples
                 ├─ SpeechEnd → transcribes via whisper-cpp-plus
                 │                emits SpeechEvent::SpeechEnd(transcript)
                 └─ Silence   → emits SpeechEvent::Silence

SpeechEvent handling in main loop:
  SpeechStart:
    ├─ barge-in: events.barge_in_tx.send() → cancels active pipeline tasks
    └─ start speech buffer + timer

  SpeechEnd("transcript"):
    ├─ IdentityAnalyzer.verify() — speaker verification + identity context update
    │    └─ updates ContextLens + conversation mode state
    │
    ├─ Non-main speaker:
    │    ├─ SpeechEvent::SpeechEnd(transcript) → stt_tx (handled externally)
    │    ├─ transcript pushed to AmbientBuffer
    │    └─ skip LLM pipeline
    │
    └─ Main speaker:
         ├─ AudioBuffer.write(changed) with speech samples
         └─ transcript_tx.send(PipelineFrame::UserTranscript) → wakes llm_task

  Silence:
    └─ update last_speech_at timer (ambient mode timeout tracking)
```

WhisperSTTVAD internals (`src/stt/mod.rs`):
- Silero VAD runs on 200ms probe windows (threshold 0.5)
- 300ms pre-roll retained before VAD onset
- whisper-cpp-plus (`WhisperContext`) transcribes on SpeechEnd
- Segment closes on `VAD_SILENCE_MS` of silence (no length cap)
- Config: `WHISPER_MODEL`, `VAD_MODEL`, `SENECHAL_LANGUAGE`, `VAD_SILENCE_MS`

---

## Per-Utterance STT → LLM → TTS Pipeline

```mermaid
sequenceDiagram
    participant MIC as Microphone (CPAL)
    participant AUD as AudioCapture
    participant WHISPER as WhisperSTTVAD
    participant ID as IdentityAnalyzer
    participant LLM as llm_task
    participant SEN as sen_task
    participant TTS as tts_task
    participant SPK_OUT as AudioOutput (CPAL)
    participant DB as SQLite DB

    MIC->>AUD: AudioChunk
    AUD->>WHISPER: process_chunk()

    WHISPER->>WHISPER: Internal Silero VAD (200ms probes)
    WHISPER->>AUD: SpeechEvent::SpeechStart
    AUD-->>LLM: barge_in (broadcast cancel)
    AUD-->>SEN: barge_in (broadcast cancel)
    AUD-->>TTS: barge_in (broadcast cancel)
    Note over LLM,TTS: All tasks abort current work immediately

    WHISPER->>WHISPER: SpeechEnd → transcribe via whisper-cpp-plus
    WHISPER->>AUD: SpeechEvent::SpeechEnd(transcript)
    AUD->>ID: verify() — speaker identity
    ID-->>AUD: SpeakerIdentity

    alt Non-main speaker
        AUD->>AUD: push to AmbientBuffer, skip LLM
    else Main speaker
        AUD->>LLM: transcript_tx(UserTranscript)
    end

    LLM->>LLM: wake on transcript_rx
    LLM->>DB: persist user message
    LLM->>LLM: build messages from LlmSession + ContextLens
    LLM->>LLM: run tool calls (if any) — CurrentTime, WebSearch, RunAgent…
    LLM->>LLM: POST /v1/chat/completions (streaming SSE)

    loop token stream
        LLM->>SEN: llm_tx(PipelineFrame::Token)
    end

    SEN->>SEN: wake on llm_rx
    SEN->>SEN: scan for sentence boundary (. ! ? ; :)

    loop sentence boundaries
        SEN->>TTS: sentences_tx(PipelineFrame::Sentence)
    end

    TTS->>TTS: wake on sentences_rx
    TTS->>TTS: synthesize sentence (avspeech / kokoro)
    TTS->>SPK_OUT: play PCM audio
    TTS->>DB: persist assistant text (before playback)

    Note over TTS,SPK_OUT: While sentence N plays, LLM streams sentence N+1
```

---

## Conversation Mode State Machine

The `ConversationMode` is shared between the main audio loop and `SetConversationModeTool`.

```
Active ───────────────────────────────────────────────────►  Active
  │  (main user speaks)                                       ▲
  │                                                          │
  │  silence > ambient_clear_secs                           main-user wake word
  │  OR n consecutive non-main-speaker segments              │  (any ambient state)
  ▼                                                          │
Ambient ──── user explicitly sets "ambient locked" ──────► AmbientLocked
  │                                                          │
  │  main-user wake word ────────── respond + Active ─────►  Active
  │                                                          │
  │  secondary-voice wake word ─── respond, stay ─────────►  Ambient / AmbientLocked
  │                                                          │
  └── no wake word ────────────── buffer / discard ───────►  stays Ambient / AmbientLocked
```

---

## Cancellation (Barge-in)

When `SpeechStart` fires (at the acoustic onset — the first speech probe, before the segment confirms), barge-in is triggered immediately:

1. **`llm_task`** — races the in-flight LLM request (including one just sent) and any running foreground tool call against `cancel_rx`; abandons the turn. A **dispatched deep-worker task keeps running** (its work is detached); only a `run_deep_task` launch still pending at barge-in is skipped
2. **`sen_task`** — drains buffered tokens and resets the `SentenceSplitter`
3. **`tts_task`** — polls `cancel_rx` on every loop iteration, sets `play_cancel` (the CPAL callback stops writing audio) and drops the whole queued response
4. **`consolidation_task`** — aborts if consolidation in progress
5. **STT/VAD** — **not** cancelled: the new utterance keeps accumulating and transcribing (contract P3)

Barge-in is delivered via `events.barge_in_tx` (broadcast). The background "processing" filler tone is stopped too. All pipeline tasks monitor `PipelineState` via the watch channel to react to state transitions.

---

## Context Consolidation

`consolidation_task` runs after each completed LLM response or when the context exceeds `llm_idle_min_context_pct` on a timer.

```
LLM turn completes (detected via FSM state transitions)
  └─ consolidation_task wakes
       ├─ check LlmSession::needs_consolidation(context_tokens, threshold_pct)
       │    No → sleep until next trigger
       │    Yes ↓
       ├─ set pipeline state → Consolidating
       ├─ extract_memories()   — background LLM call (secondary or primary client)
       ├─ extract_facts()      — background LLM call (profile extraction)
       ├─ summarize history    — keep last N turns, write summary to DB
       ├─ rebuild LlmSession with new summary
       └─ set pipeline state → Idle
```

Idle consolidation also runs periodically when:
- Context exceeds `llm_idle_min_context_pct` of `LLM_CONTEXT_TOKENS`
- LLM has been idle for `LLM_IDLE_CONSOLIDATION_SECS`

---

## Persistent Memory Flow

```
DB (SQLite)
  ├─ sessions     — session id, summary text, cutoff message id
  ├─ messages     — all user/assistant turns
  ├─ user_profile — key/value/confidence facts extracted from conversation
  └─ memories     — free-form persistent notes

On startup:
  DB → load history, summary, profile, memories
     → build_system_prompt() → LlmSession
     → TUI seed_history(history)  # visual rehydration; cap 100 messages
       + optional "Session restored (N messages)" system line

After each turn:
  persist user transcript + assistant response → DB

After consolidation:
  persist summary + pruned history + new memories + updated profile → DB
```

---

## Optional Daemons

| Daemon | Trigger | Purpose |
|--------|---------|---------|
| `InferenceDaemon` | fixed interval (`DAEMON_INTERVAL_SECS`) | proactive reasoning / background tasks |
| `EyesDaemon` | fixed interval (`EYES_INTERVAL_SECS`) | screenshot → vision LLM → proactive context |

Both daemons emit `ProactiveEvent` via `proactive_tx`. The main loop drains `proactive_rx` inside the `tokio::select!`:
- `AgentResult` with `tool_call_id` injected as tool response
- `AgentResult` without `tool_call_id` queued for next idle window
- `AgentQuestion` handled when LLM is idle (triggers barge-in if busy)

---

## Pipeline FSM

The `PipelineState` machine (via `tokio::sync::watch` channel) tracks pipeline state:

```
Idle → Listening { utterance_id } → Thinking { utterance_id }
→ Speaking { utterance_id } → Idle
            ↓
      Paused { reason: Consolidation } → Idle
```

States match `src/pipeline/fsm.rs::PipelineState` enum. FSM observer logs every transition. Under the `control` feature, state changes are broadcast as SSE events to connected clients.

---

## Conversation mode (issue #5)

`ConversationMode` (`active` | `ambient` | `ambient_locked`) lives in an
observable `ConversationModeHandle` shared by the audio loop, tools, TUI and
Control. Every production mutation goes through `set()`; automatic
transitions (silence timer, consecutive non-main voices) are published only
when the value actually changes. A Control observer emits
`conversation_mode_changed` for each real transition, and `GET /control/state`
includes the current `conversation_mode` so reconnecting clients recover
without a delta replay.

`conversation_mode` is an independent axis from the pipeline FSM token:
Listening/Thinking/Speaking never imply a mode. Automatic transitions are
visual only — they never synthesize TTS, append a chat turn, or emit a
`SystemNotification`. A main-user wake word in either ambient state returns to
Active; a secondary voice using the wake word gets a response without flipping
the main session.

---

## Control API (HTTP + SSE)

Available when compiled with `--features control`. Served on port from `CONTROL_PORT`.

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/control/events` | GET | SSE stream of `ControlEvent` JSON (state, tokens, tools, agents, permissions, …). No cumulative byte cap; lag → `Error` miss notice |
| `/control/state` | GET | Structured state token (`idle`/`listening`/…), `utterance_id`, optional `pause_reason`, `tts_muted`, and `conversation_mode` |
| `/control/history` | GET | Retrieve conversation history |
| `/control/sessions` | GET | List conversation sessions |
| `/control/sessions/{id}/messages` | GET | Messages for a specific session |
| `/control/health` | GET | Health check endpoint (returns 200) |
| `/control/barge_in` | POST | Trigger barge-in from external client |
| `/control/mute` | POST | Toggle TTS mute state (`{"muted":bool}`) |
| `/control/input` | POST | Submit text (`{"text":"…"}`). **409** if an agent permission is pending |
| `/control/permissions` | GET | Pending/resolving agent permission slots (structured options) |
| `/control/permission` | POST | Resolve permission (`{"task_id","option_id"}` — ACP optionId) |

Binds `0.0.0.0` on `CONTROL_PORT` (default often **9001**). Mobile clients also use `WS_PORT` (**9090**) for remote audio — see [`IOS_COMPANION.md`](IOS_COMPANION.md).

---

## TTS Backends

Two backends available via `TtsEngine` enum:

| Backend | Feature | Config | Description |
|---------|---------|--------|-------------|
| `avspeech` | `avspeech` | `AVSPEECH_VOICE`, `AVSPEECH_RATE` | macOS native AVSpeechSynthesizer (requires main thread CFRunLoop) |
| `kokoro` | `kokoro` | `KOKORO_MODEL`, `KOKORO_VOICE`, `KOKORO_LANGUAGE` | Kokoro ONNX TTS (cross-platform) |

Selected via `TTS_PROVIDER` env var (default: `kokoro`; `avspeech` also available on macOS).

## Tools

Registered tools (tool names as seen by the LLM):

| Tool | Module | Enabled | Description |
|------|--------|---------|-------------|
| `current_time` | `tools/current_time.rs` | always | Returns current date/time |
| `read_clipboard` | `tools/clipboard.rs` | always | Reads system clipboard |
| `set_clipboard` | `tools/clipboard.rs` | always | Writes system clipboard |
| `open_app` | `tools/open_app.rs` | always | Opens macOS application by name |
| `set_conversation_mode` | `tools/conversation_mode.rs` | always | Switches Active/Ambient/AmbientLocked |
| `run_shell` | `tools/run_shell.rs` | if `SHELL_ENABLED=true` | Runs shell command with timeout |
| `take_screenshot` | `tools/take_screenshot.rs` | primary LLM provider | Screenshots + vision analysis via primary LLM |
| `web_search` | `tools/web_search.rs` | if `SEARXNG_URL` set | SearXNG-backed search |
| `run_agent` | `tools/run_agent.rs` | if `AGENT_MODE=acp` or `AGENT_COMMAND` set | ACP agent delegation via stdio JSON-RPC |
| `mcp_tool` | `tools/mcp_tool.rs` | if `MCP_COMMAND` set | Dynamically registered from MCP server |
