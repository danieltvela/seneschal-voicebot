# Main Process — Complete Flow

This document describes the full lifecycle of `async_main()`: how the process starts up, which tasks are spawned, and how audio flows through the pipeline from microphone to speaker.

---

## Startup Sequence

```
async_main()
  │
  ├─ Init tracing (append to seneschal.<env>.log if TUI enabled; CLI-only
  │   flags log to stderr and never open/truncate the session log)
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
  ├─ Init DB (SQLite) — load session, history, summary
  ├─ Load personal context files — profile facts, immutable rules, memories
  ├─ Build system prompt (base + [USER PROFILE] + [MEMORIES] + tools)
  ├─ Init LLM session (LlmSession::from_history)
  │     same history slice is later seeded into the TUI (hard-capped at 100)
  ├─ Self-managed LLM process (optional — start + supervise if llm_self_managed)
  ├─ Init primary LLM client (OpenAIClient → /v1/chat/completions)
  ├─ InferenceDaemon (optional — background reasoning at fixed interval)
  ├─ EyesDaemon (optional — screenshots → primary vision LLM at fixed interval)
  ├─ Init STT provider (default: crates/asr local VAD + Nemotron REST)
  ├─ ContextLens + IdentityAnalyzer (speaker verification via sherpa_onnx)
  ├─ AmbientBuffer (ambient context storage)
  ├─ Init TTS (TtsEngine: phonon/ptts, avspeech/AVSpeechSynthesizer, kokoro/ONNX or openai)
  ├─ Init AudioOutput (CPAL)
  ├─ Init AudioCapture (CPAL, bounded channel 200 slots)
  ├─ Pipeline FSM state (watch channel: PipelineState)
  ├─ Start the voice pipeline: VoiceController + llm_task + sen_task + tts_task
  ├─ Spawn consolidation_task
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
| `VoiceController` | `src/voice/controller.rs` | spawned by `VoicePipeline::start` | `VoiceInput` channel (STT events/audio) |
| `llm_task` | `pipeline/llm_task.rs` | spawned by `VoicePipeline::start` | `transcript_rx` (controller/TUI/Control) |
| `sen_task` | `pipeline/sen_task.rs` | spawned by `VoicePipeline::start` | `llm_tx` (mpsc channel from llm_task) |
| `tts_task` | `pipeline/tts_task.rs` | spawned by `VoicePipeline::start` | `sentences_rx` (mpsc channel from sen_task/llm_task) |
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

The pipeline uses a **linear actor chain**. `VoicePipeline::start` owns the
stage channels; `main.rs` only feeds audio and STT events into it. An FSM
(`PipelineState` via watch channel) tracks pipeline-wide state transitions.

```
main audio loop ──► VoiceInput::Speech ──► VoiceController
                                              │
                                              └─ PipelineFrame::TranscriptReady
                                                   ▼
                    llm_task ──► llm_tx ──► sen_task ──► sentences_tx ──► tts_task ──► speakers
                     (llm_rx)                           (sentences_rx)
```

TUI text input and Control notifications use the same `transcript_tx` channel
as before, so the `llm_task` entry points for `TextInput`, `SystemNotification`
and `AgentResult` are unchanged.

Communication primitives:
- **mpsc channels**: controller → llm → sen → tts (per-turn data)
- **watch channel**: `PipelineState` (FSM, shared across tasks)
- **broadcast channel**: `events.barge_in_tx` (barge-in cancellation, payload =
  cancelled turn id)
- **AtomicBool**: `play_cancel` (TTS playback interruption), `tts_muted`

---

## Main Audio Loop

The audio loop runs in `async_main()` inside a `tokio::select!`. CPAL delivers audio chunks to a bounded `async_channel` (200 slots). Capture prefers a supported 16 kHz mono config; only on devices that cannot provide it does `main.rs` stream-resample the downmixed signal with rubato before handing it to the selected STT provider.

```
AudioCapture (CPAL; 16 kHz mono config preferred)
  └─ bounded async_channel (200 slots) — AudioChunk (arbitrary sample rate, i16 → f32)
       └─ main loop: recv AudioChunk
            └─ downmix; streaming resample to 16 kHz only if needed
            └─ stt_provider.process_audio(&mono, &stt_tx)
            └─ forward every SpeechEvent to VoicePipeline::input_tx
                 ├─ SpeechStart      → controller: barge-in + Listening
                 ├─ UtteranceReady   → controller: owns complete PCM
                 ├─ SpeechEnd        → controller: gate + TranscriptReady
                 ├─ SpeechAborted    → controller: typed abort, no LLM turn
                 └─ Speech/Shadow    → diagnostics only (ignored)
```

The controller (`src/voice/controller.rs`) owns the conversation state that
used to live in `main.rs`: active segment, per-utterance PCM, late-final queue,
speaker/mode/wake-word gating and the announcement window's user-speaking flag.
It does **not** implement partial diagnostics, logical turn assembly, late-final
snapshots or epoch/commit reconciliation.

Initialization of `crates/asr`:
- Local Silero VAD on 200 ms probe windows
- `SpeechStart` at the acoustic onset; complete PCM in `UtteranceReady`
- one Nemotron REST request per closed utterance (FIFO ASR worker)
- Segment closes on `max(800, VAD_SILENCE_MS + 300)` ms of silence
- Config: `STT_URL`, `STT_MODEL`, `VAD_MODEL`, `VAD_SILENCE_MS`

---

## Per-Utterance STT → LLM → TTS Pipeline

```mermaid
sequenceDiagram
    participant MIC as Microphone (CPAL)
    participant AUD as AudioCapture
    participant STT as crates/asr
    participant CTL as VoiceController
    participant LLM as llm_task
    participant SEN as sen_task
    participant TTS as tts_task
    participant SPK_OUT as AudioOutput (CPAL)
    participant DB as SQLite DB

    MIC->>AUD: AudioChunk
    AUD->>STT: process_audio(mono)

    STT->>STT: local Silero VAD + one REST request per utterance
    STT->>CTL: SpeechEvent::SpeechStart
    CTL-->>LLM: barge_in(turn_id) (broadcast cancel)
    CTL-->>SEN: barge_in(turn_id) (broadcast cancel)
    CTL-->>TTS: barge_in(turn_id) (broadcast cancel)
    Note over LLM,TTS: matching turn id aborts current work; stale ids are ignored

    STT->>CTL: SpeechEvent::UtteranceReady(seq, complete PCM)
    STT->>CTL: SpeechEvent::SpeechEnd(quality)
    CTL->>CTL: NoSpeechGate + speaker/mode/wake-word gate
    CTL->>CTL: queue until user stops; drain in acoustic order

    alt Non-main speaker or gated out
        CTL->>CTL: push to AmbientBuffer, skip LLM
    else Accepted final
        CTL->>LLM: transcript_tx(TranscriptReady)
    end

    LLM->>LLM: wake on transcript_rx
    LLM->>DB: persist user message
    LLM->>LLM: build messages from LlmSession + ContextLens
    LLM->>LLM: run tool calls (if any) — CurrentTime, WebSearch, RunAgent…
    LLM->>LLM: POST /v1/chat/completions (streaming SSE)

    loop token stream
        LLM->>SEN: llm_tx(PipelineFrame::LLMToken)
    end

    SEN->>SEN: wake on llm_rx
    SEN->>SEN: scan for sentence boundary (. ! ? ; :)

    loop sentence boundaries
        SEN->>TTS: sentences_tx(PipelineFrame::SentenceReady)
    end

    TTS->>TTS: wake on sentences_rx
    TTS->>TTS: synthesize sentence (phonon / avspeech / kokoro / openai)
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

When `SpeechStart` fires (at the acoustic onset — the first speech probe, before the segment confirms), `VoiceController` broadcasts a barge-in tagged with the turn being cancelled:

1. **`llm_task`** — compares the broadcast id with its current `pipeline_id`; a stale onset that arrived after this turn started is ignored. For a matching id it races the in-flight LLM request (including one just sent) and any running foreground tool call against `cancel_rx`; abandons the turn. A **dispatched deep-worker task keeps running** (its work is detached); only a `run_deep_task` launch still pending at barge-in is skipped
2. **`sen_task`** — drains buffered tokens and resets the `SentenceSplitter`
3. **`tts_task`** — a matching id sets `play_cancel` (the CPAL callback stops writing audio) and drops the whole queued response. A stale id only clears the eager `play_cancel` request; it does not drop a newer response
4. **`consolidation_task`** — aborts if consolidation in progress
5. **STT/VAD** — **not** cancelled: the new utterance keeps accumulating and transcribing (contract P3)

Barge-in is delivered via `events.barge_in_tx` (broadcast): payload is the
cancelled turn id, `0` is a manual wildcard (Control/shutdown), and
`u64::MAX` means no LLM turn was active at the onset. The background
"processing" filler tone is stopped too.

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
  └─ messages     — all user/assistant turns

Working directory (Markdown, personal data; config-dir fallback)
  ├─ USER_PROFILE.md     — key/value/confidence facts extracted from conversation
  ├─ INMUTABLE_RULES.md  — corrections the assistant must always follow
  └─ MEMORIES.md         — free-form persistent notes

On startup:
  DB → load history, summary
  Markdown files → profile, rules, memories
     → build_system_prompt() → LlmSession
     → TUI seed_history(history)  # visual rehydration; cap 100 messages
       + optional "Session restored (N messages)" system line

After each turn:
  persist user transcript + assistant response → DB

After consolidation:
  persist summary + pruned history → DB
  update USER_PROFILE.md, INMUTABLE_RULES.md and MEMORIES.md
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

Backends available via the `TtsEngine` enum:

| Backend | Feature | Config | Description |
|---------|---------|--------|-------------|
| `phonon` | `phonon` | `PHONON_MODEL_DIR`, `PHONON_VOICE_CATALOG`, `PHONON_LANGUAGE`, `PHONON_VOICE` | Phonon 40m CPU TTS via `ptts`, streaming 24 kHz; installer Linux default |
| `avspeech` | `avspeech` | `AVSPEECH_VOICE`, `AVSPEECH_RATE` | macOS native AVSpeechSynthesizer (requires main thread CFRunLoop) |
| `kokoro` | `kokoro` | `KOKORO_MODEL`, `KOKORO_VOICE`, `KOKORO_LANGUAGE` | Kokoro ONNX TTS (cross-platform fallback) |
| `openai` | `openai-tts` | `OPENAI_TTS_*` | Any OpenAI-compatible `/v1/audio/speech` service |

Selected via `TTS_PROVIDER`. Without an override, the platform default is
`avspeech` on macOS and `kokoro` elsewhere; `install.sh` sets `phonon` on Linux.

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
