# Seneschal Architecture

## Overview

Seneschal is a mono-user voice AI assistant in Rust. It runs as a single binary using a
**streaming STT → LLM → TTS pipeline** where every stage is connected by `tokio` channels.
There is no inter-service communication; everything runs in-process.

```
Microphone → AudioCapture (CPAL)
           → crates/asr (local Silero VAD + one Nemotron REST request per utterance)
             ├─ SpeechStart  ──► VoiceController: barge-in + Listening
             ├─ UtteranceReady(complete PCM)
             └─ SpeechEnd(final) ──► VoiceController: turn gating
           → llm_task (OpenAI-compatible SSE streaming + tools + session/DB)
           → sen_task (SentenceSplitter; fires per sentence as tokens arrive)
           → tts_task (AvSpeech/Kokoro/Phonon/OpenAI; sentence N overlaps playback of N-1)
           → AudioOutput (CPAL)
```

The hot path is linear and Pipecat-style. `src/voice/` owns the pipeline wiring:
`VoiceController` turns STT events into exactly one accepted transcript per
utterance, then the existing LLM/sentence/TTS actors run the response. Barge-in
is tagged with the turn it cancels so a stale onset cannot idle a newer turn.

All GPU/CPU-heavy work runs in `tokio::task::spawn_blocking` threads so the async event
loop stays unblocked.

---

## Project Structure

```
src/
├── main.rs                    # Process wiring, audio loop, TUI/Control services
├── lib.rs                     # Library exports
├── config.rs                  # All config (env-var driven)
├── voice/
│   ├── mod.rs                 # VoicePipeline::start + stage wiring
│   └── controller.rs          # STT events → barge-in + one transcript per turn
├── daemon.rs                  # InferenceDaemon — proactive suggestions
├── eyes.rs                    # EYES visual awareness daemon
├── e2e_tests.rs               # End-to-end tests (legacy harness, test-only)
│
├── audio/
│   ├── mod.rs
│   ├── audio_capture.rs       # CPAL mic input
│   ├── audio_transform.rs     # Rubato resampling
│   ├── buffer.rs              # Circular VecDeque buffer
│   ├── output.rs              # CPAL speaker playback
│   ├── ambient_buffer.rs      # Ambient speech context buffer
│   └── speaker.rs             # Speaker verification (ONNX)
│
├── stt/
│   ├── mod.rs                 # SpeechEvent enum, module re-exports
│   ├── provider.rs            # SttProvider trait + create_provider() factory
│   ├── whisper.rs             # WhisperSttProvider (whisper-cpp-plus)
│   └── parakeet.rs            # ParakeetSttProvider (ONNX, --features parakeet)
│
├── llm/
│   ├── mod.rs                 # OpenAIClient, LlmSession, Message
│   ├── client.rs              # OpenAIClient — OpenAI-compatible streaming SSE client
│   ├── manager.rs             # LLM client management
│   └── session.rs             # LlmSession — message history
│
├── tts/
│   ├── mod.rs                 # TtsEngine enum (AvSpeech | Kokoro | Phonon | OpenAI | Mock)
│   ├── avspeech.rs            # AvSpeechTts — macOS AVSpeechSynthesizer (native)
│   ├── kokoro.rs              # KokoroTts — ONNX model (--features kokoro)
│   ├── piper.rs               # PiperTts — reference only, not integrated
│   └── sentence.rs            # SentenceSplitter — buffers tokens; emits on punctuation
│
crates/seneschal-core/src/pipeline/
├── mod.rs
├── fsm.rs                 # PipelineState FSM (Idle/Listening/Thinking/Speaking/Paused)
├── state.rs               # PipelineEvents channel types
├── frames.rs              # PipelineFrame — utterance data carrier
├── llm_task.rs            # LLM streaming task (per turn; tools + session/DB)
├── sen_task.rs            # Sentence splitting task
├── tts_task.rs            # TTS synthesis + playback task
└── consolidation.rs       # Context consolidation (summarization)
│
├── tools/                     # Tool registry + individual tool implementations
│   ├── mod.rs                 # ToolRegistry, Tool trait
│   ├── current_time.rs
│   ├── clipboard.rs           # ReadClipboardTool, SetClipboardTool
│   ├── read_file.rs
│   ├── open_app.rs
│   ├── run_shell.rs           # SHELL_ENABLED=1
│   ├── take_screenshot.rs     # Vision via primary LLM
│   ├── run_agent.rs           # Agent delegation (ACP/CLI)
│   ├── web_search.rs          # SearXNG web search
│   ├── conversation_mode.rs   # Active/Ambient mode switching
│   └── mcp_tool.rs            # MCP tool proxy
│
├── control/                   # HTTP + SSE Control API
│   ├── mod.rs
│   ├── api.rs                 # axum routes: state, events, history, mute, barge_in, input
│   ├── state.rs               # ControlState — shared mutable state for the API
│   └── broadcast.rs           # ControlEvent enum + broadcast channel
│
├── db/
│   ├── mod.rs
│   └── database.rs            # SQLite: sessions, messages, summary (legacy profile/memories)
│
├── memory/                    # Memory extraction from conversations
├── profile/                   # User profile fact extraction
├── agents/                    # ACP protocol agent delegation
├── mcp/                       # MCP stdio protocol
├── analysis/                  # Identity analyzer, ContextLens
├── remote/                    # WebSocket server
├── tui/                       # Terminal UI (ratatui)
└── bin/acp_agent_chat.rs      # Debug ACP agent chat
```

---

## Provider Interfaces

The pipeline uses three pluggable provider layers: **STT**, **LLM**, and **TTS**.
Each is designed so the rest of the pipeline is completely backend-agnostic.

### TTS — `TtsEngine` (enum dispatch)

Location: `src/tts/mod.rs`

```rust
pub enum TtsEngine {
    #[cfg(feature = "avspeech")]
    AvSpeech(AvSpeechTts),         // macOS AVSpeechSynthesizer — default
    #[cfg(feature = "kokoro")]
    Kokoro(KokoroTts),             // ONNX model
    #[cfg(test)]
    Mock(MockTts),                 // test only
}

impl TtsEngine {
    pub fn synthesize(&self, text: &str) -> Result<Vec<f32>>;
    pub fn sample_rate(&self) -> u32;
}
```

TTS is selected at startup via `TTS_PROVIDER` env var. AvSpeech is the default on
macOS and requires `--features avspeech`. Kokoro requires `--features kokoro` plus
`espeak-ng` installed.

`piper.rs` exists as a Piper subprocess wrapper but is NOT integrated into `TtsEngine`.
All its public methods are marked `#[allow(dead_code)]`. It is kept for reference.

| Backend | Provider key | Feature flag | Notes |
|---------|-------------|--------------|-------|
| AvSpeech | `avspeech` | `avspeech` | macOS native AVSpeechSynthesizer |
| Phonon 40m | `phonon` | `phonon` | offline CPU (`ptts`), installer Linux default; CC BY-NC weights |
| Kokoro ONNX | `kokoro` | `kokoro` | offline, lightweight fallback, cross-platform |
| Piper | — | — | `piper.rs` exists but is not integrated |

---

### STT — Queue-backed Nemotron

Location: `crates/asr/`; pipeline-side event disposition in
`src/voice/controller.rs`.

The default runtime is one local VAD and an independent HTTP request per
utterance:

```text
PCM → VadSegmenter → SpeechStart / UtteranceReady / SpeechAborted
                       │
                       └── FIFO utterance queue
                             → single REST worker
                             → SpeechEnd / SpeechAborted
```

`SpeechEvent` carries the acoustic close (`UtteranceReady`, with complete
`Arc<PCM>`) separately from the terminal ASR disposition. There are no
server-side endpointing, partials, stream resets, `commit`/`clear`,
keepalives or pending-final recovery in the Nemotron path.

`SttProvider::process_audio` remains the microphone hand-off for compatibility.
The Nemotron implementation enqueues PCM without waiting for the network; its
events are consumed by a dedicated main-loop branch. `events_are_async()`
distinguishes this from the synchronous legacy providers.

**Legacy providers:** `whisper`/`parakeet`/`openai` in `seneschal-core` keep
the shared `VadSegmenter` + `LiveStreamer` path, and macOS `speech` keeps its
own provider. They remain explicit `STT_PROVIDER` alternatives.

---

### LLM — `OpenAIClient`

Location: `src/llm/client.rs`

```rust
pub struct OpenAIClient { ... }

impl OpenAIClient {
    // Streaming completion — yields StreamToken::Content or StreamToken::ToolCall
    pub async fn stream(
        &self,
        messages: &[serde_json::Value],
        tools: &[serde_json::Value],
    ) -> Result<mpsc::Receiver<StreamToken>>;

    // One-shot completion — used for memory extraction, profile, daemon
    pub async fn complete(&self, messages: &[Message]) -> Result<String>;

    // Lightweight one-shot — daemon and short prompts (no KV-cache pressure)
    pub async fn complete_short(&self, messages: &[Message]) -> Result<String>;
}
```

`OpenAIClient` targets **any OpenAI-compatible endpoint** (mlx-lm, oMLX, OpenAI, Ollama).
Extra sampling params (`repetition_penalty`, `top_k`, `min_p`) are sent unconditionally
on every streaming request for best output quality with mlx-lm and oMLX.

The `ThinkFilter` strips `<antThinking>...</antThinking>` blocks from reasoning model
output before tokens reach TTS or tool detection.

`src/llm/session.rs` contains `LlmSession` for message history management.
`src/llm/manager.rs` handles LLM client lifecycle.

---

## Pipeline FSM

Location: `crates/seneschal-core/src/pipeline/` + `src/voice/`

The pipeline is a linear chain of actors with a single `PipelineState` FSM:

```rust
pub enum PipelineState {
    Idle,
    Listening { utterance_id: u64 },
    Thinking { utterance_id: u64 },
    Speaking { utterance_id: u64 },
    Paused { reason: PauseReason },
}
```

State is held in a `watch::Sender<PipelineState>`. Each actor writes the
transitions it owns (controller: Listening/Idle on rejected turns; LLM:
Thinking; TTS: Speaking/Idle; consolidation: Paused). Observers (TUI, Control
API) subscribe via `watch::Receiver::changed()`.

Actors:
- `VoiceController` (`src/voice/controller.rs`) — consumes
  `SpeechEvent`s, decides whether a final becomes a user turn, applies
  speaker/mode/wake-word gating, and requests barge-in at the acoustic onset.
- `llm_task` — streams tokens from the OpenAI-compatible client, detects
  tools, persists the session, and emits `PipelineFrame::LLMToken` /
  `LLMResponseDone`.
- `sen_task` — token buffering and sentence boundary detection.
- `tts_task` — synthesis and playback via `TtsEngine` + `AudioOutput`.
- `consolidation_task` — context summarization when history grows too large.

`PipelineFrame` carries utterance data between actors. `PipelineEvents` carries
the barge-in broadcast; the payload is the turn id being cancelled (`0` = manual
wildcard, `u64::MAX` = no active turn). Reusing the turn id is what keeps a
late onset broadcast from cancelling a turn that started afterwards.

---

## Daemons

### InferenceDaemon (`src/daemon.rs`)

Periodic background loop that asks the LLM if there is something worth telling the user.
Calls `complete_short()` every `interval_secs`. If the LLM returns a non-`NOTHING`
response, pushes a `ProactiveEvent::InferenceDaemon` through the proactive channel.

### EyesDaemon (`src/eyes.rs`)

Periodic visual awareness. Takes a screenshot every `interval_secs`, sends it to a
vision LLM (the primary LLM provider), and asks whether anything
on screen warrants a user notification. Responses follow a structured format:

```
warn_user: true|false
message: <optional natural-language sentence>
```

When `warn_user` is true, an `AgentResult` proactive event is pushed for the main
assistant LLM to reformulate and vocalize.

---

## Control API

Location: `src/control/`

An HTTP + SSE server (built on axum) for external management of the seneschal.

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/control/events` | GET | SSE stream of `ControlEvent` updates |
| `/control/state` | GET | Current `PipelineState`, utterance ID, mute status |
| `/control/history` | GET | Conversation history |
| `/control/mute` | POST | Toggle TTS mute |
| `/control/barge_in` | POST | Trigger barge-in (cancel current pipeline) |
| `/control/input` | POST | Send text input to the pipeline (409 if agent permission pending) |
| `/control/permissions` | GET | Pending/resolving agent permission slots |
| `/control/permission` | POST | Resolve permission `{task_id, option_id}` (ACP optionId) |

`ControlEvent` types include: `StateChanged` (stable tokens `idle` | `listening` |
`thinking` | `speaking` | `paused`, optional `pause_reason`), `Transcript`
(with `source`: `voice` or `text`),
`LlmToken`, `LlmDone`, `TtsStart`, `ToolCall`, `MuteChanged`, `Error`,
`SystemNotification`, `McpNotification`, `Classification`, agent task lifecycle
(`AgentTaskStarted` / `Running` / `Delegated` / `Finalizing` / `Completed` /
`Failed`), and permission (`AgentPermissionRequested` / `AgentPermissionResolved`
with structured ACP `option_id`s).

SSE `/control/events` has **no cumulative byte cap**; lagging subscribers receive
an `Error` event (`Missed N events`) and should resync via `GET /control/state`.
Recommended ports: `WS_PORT=9090`, `CONTROL_PORT=9001`. Control binds `0.0.0.0`.

---

## Data Flow

### Normal turn

```
SpeechStart  (local VAD, at the acoustic onset)
  ├─ VoiceController: barge-in (turn-tagged) + TUI/FSM Listening
  └─ UtteranceReady(seq, complete PCM) → FIFO ASR queue

SpeechEnd(final)
  ├─ VoiceController: NoSpeechGate + speaker/mode/wake-word gate
  ├─ queue the final until the user is no longer speaking; drain in acoustic order
  ├─ PipelineFrame::TranscriptReady → llm_task
  │   ├─ OpenAIClient.stream(messages, tools)
  │   ├─ sen_task buffers tokens, emits on punctuation
  │   └─ tts_task.synthesize(sentence) → AudioOutput.play_blocking()
  ├─ db.save_message(User + Assistant)
  └─ spawn maybe_consolidate()
```

Partials and shadow reports never reach the LLM in the production path; only an
authoritative `SpeechEnd` (or typed abort) closes a segment.

### Barge-in

The moment `SpeechStart` fires (the acoustic onset, first speech probe), while a response is active:
1. `VoiceController` broadcasts the id of the LLM turn being cancelled
   (`0` = manual Control wildcard, `u64::MAX` = no active turn)
2. Each task's `cancel_rx.recv()` triggers inside its `tokio::select!` loop
3. **LLM task**: ignores broadcasts that do not match its current turn id;
   for a matching one it cancels a request that is in flight — including one
   just sent (the HTTP round-trip is raced against `cancel_rx`, not awaited
   unguarded) — aborts the stream handle, drops the token receiver, breaks the
   tool loop. A running foreground tool call is abandoned; a **deep-worker
   task already dispatched keeps running** (only a pending `run_deep_task`
   launch is skipped).
4. **SEN task**: drains remaining tokens from `llm_rx`, resets the
   `SentenceSplitter`, flushes buffered state
5. **TTS task**: a matching cancel sets `play_cancel.store(true, SeqCst)` so
   the CPAL callback stops writing audio, drains the whole queued response, and
   resets `play_cancel` back to `false`. A stale broadcast (the turn id no
   longer matches the FSM) only clears the eager `play_cancel` request; it does
   not drop a newer response. The per-sentence synthesis subscribes to
   `barge_in_tx` *before* it starts, so a barge-in during synthesis is honored.
6. **Filler**: the background "processing" tone is stopped.
7. **STT/VAD are never cancelled**: the utterance that just started keeps accumulating, its ASR request/queue position is preserved, and every closed segment eventually produces a final or typed abort.

> Note: `play_cancel` must stay `true` until the CPAL callback has had time to see it.
> `handle_barge_in` sets it, drains the queue, then clears it; the callback stops
> writing audio on the first buffer it sees the flag in.

---

## Key Design Decisions

| Decision | Rationale |
|----------|-----------|
| Single binary, tokio channels | No IPC overhead; easy to reason about cancellation |
| Single local VAD + per-utterance ASR queue | The acoustic boundary is independent of the network; a fresh REST request resets model state naturally and every closed segment has its own PCM/identity |
| Apple MLX backends | mlx-lm and oMLX maintain KV-cache implicitly; substantially faster than llama.cpp on Apple Silicon |
| Sentence-by-sentence TTS | First word heard in <1s; synthesis of sentence N overlaps playback of N-1 |
| `TtsEngine` enum | Zero-cost dispatch; each variant owns its state; easy to add variants |
| Pipeline FSM | Clear state tracking per utterance; enables TUI, Control API, and external observers |
| SQLite for history | Survives restarts; restored to `LlmSession` on startup |
| `play_cancel: Arc<AtomicBool>` | Single barge-in flag shared between async tasks and CPAL blocking playback thread |

---

## Configuration (env vars)

All config is loaded from environment variables (`.env` file supported via `dotenvy`).

| Variable | Default | Description |
|----------|---------|-------------|
| `AUDIO_SAMPLE_RATE` | `16000` | Microphone sample rate |
| `AUDIO_DEVICE` | — | Substring match for input device name |
| `AUDIO_OUTPUT_DEVICE` | — | Substring match for output device name |
| `SENECHAL_LANGUAGE` | `es` | `es` or `en` — Whisper language + TTS voice |
| `WHISPER_MODEL` | `models/ggml-large-v3-turbo.bin` | Path to GGML model |
| `LLM_URL` | `http://localhost:8000` | OpenAI-compatible endpoint (mlx-lm: 8000; oMLX: 8001) |
| `LLM_MODEL` | `qwen3.8-27b` | Model name sent in API requests |
| `LLM_MAX_TOKENS` | `1024` | Max tokens per response |
| `LLM_TEMPERATURE` | `0.7` | Sampling temperature |
| `LLM_TOP_P` | `0.8` | Sampling top-p |
| `LLM_TOP_K` | `20` | Sampling top-k |
| `LLM_MIN_P` | `0` | Sampling min-p |
| `LLM_PRESENCE_PENALTY` | `1.5` | Presence penalty |
| `LLM_REPETITION_PENALTY` | `1.0` | Repetition penalty |
| `SENESCHAL.md` | — | Base LLM system prompt: working directory first, then the config file's directory (wins over env/TOML). Legacy fallback: `LLM_SYSTEM_PROMPT` |
| `LLM_CONTEXT_TOKENS` | `4096` | Triggers consolidation above 75% |
| `LLM_SUMMARY_KEEP_TURNS` | `6` | Verbatim turns kept after consolidation |
| `TTS_PROVIDER` | platform | `avspeech`, `kokoro`, `phonon` or `openai` |
| `AVSPEECH_VOICE` | `Marisol (Enhanced)` | macOS voice name |
| `AVSPEECH_RATE` | `1.0` | Speech rate multiplier |
| `KOKORO_MODEL` | — | Path to `kokoro-v1.0.onnx` |
| `KOKORO_VOICES` | — | Path to `voices-v1.0.bin` |
| `KOKORO_VOICE` | `af_bella` | Voice style name |
| `KOKORO_LANGUAGE` | `en-us` | BCP-47 language for espeak-ng |
| `KOKORO_SPEED` | `1.3` | Default Kokoro speech speed |
| `DB_PATH` | `seneschal.db` | SQLite database file |
| `SHELL_ENABLED` | `0` | `1` to enable the `run_shell` tool |
| `AGENT_COMMAND` | — | External agent CLI command (enables `run_agent_async`) |
| `DAEMON_ENABLED` | `0` | `1` to enable InferenceDaemon |
| `SPEAKER_MODEL` | — | Path to speaker embedding ONNX model |

---

## Adding a New Provider — Checklist

### New TTS backend

- [ ] `src/tts/<name>.rs` — struct with `synthesize(&self, text: &str) -> Result<Vec<f32>>` and `sample_rate()`
- [ ] Add variant to `TtsEngine` enum in `src/tts/mod.rs`; add its two `match` arms
- [ ] Add branch to `match config.tts_provider.as_str()` in `main.rs`
- [ ] Add `TTS_PROVIDER=<name>` and any new vars to `readme.md`

### New STT backend

- [ ] `src/stt/<name>.rs` — struct that implements `process_audio` with VAD+transcription integration
- [ ] Replace `WhisperSTTVAD` in `main.rs` construction block
- [ ] Update config for new model paths and params

### New LLM backend (OpenAI-compatible)

- [ ] Just set `LLM_URL`, `LLM_MODEL`, `LLM_PROVIDER` in `.env` — `OpenAIClient` handles it
- [ ] If the server needs extra request fields, add them in `OpenAIClient::stream`

### New LLM backend (non-OpenAI)

- [ ] Extract `LlmProvider` trait from `OpenAIClient`
- [ ] `src/llm/<name>.rs` — implement `stream` and `complete`
- [ ] Change pipeline/daemon signatures to `Arc<dyn LlmProvider>`

---

## Log Targets

All logging uses [`tracing`](https://docs.rs/tracing). Filter targets independently with `RUST_LOG`.

| Target | Level(s) used | What it covers |
|--------|--------------|----------------|
| `seneschal` | info | Startup, config summary, shutdown |
| `audio` | info, debug, trace | Device selection, CPAL stream events, resampling |
| `pipeline` | info, debug | Per-utterance lifecycle; barge-in; tool calls; cancellation; `[pipe=N]` run IDs |
| `performance` | info, debug | Per-phase voice latency: acoustic VAD close, ASR queue/request/final, EOT scan, LLM request/TTFT, sentence split and actual first device callback |
| `sttvad` | info, debug, trace | WhisperSTTVAD events: SpeechStart/SpeechEnd, VAD threshold, transcribe timing |
| `llm` | info, debug | LLM endpoint, streaming errors, speculative prefill, consolidation |
| `tts` | info, debug | Per-sentence synthesis, `play_blocking` start/done, WAV header debug |
| `db` | info, warn | Session restore/create, message save, memory persistence |
| `speaker` | info, debug, warn | Enrollment, similarity scores, auto-enroll |
| `daemon` | info, debug, warn | Inference daemon ticks, proactive messages |
| `eyes` | info, debug, warn | EYES ticks, screenshot failures, vision LLM calls |
| `profile` | info, debug, warn | Profile fact extraction and injection |
| `control` | info | Control API startup, endpoint hits |

### Useful `RUST_LOG` recipes

```bash
# Default — only info and above for all targets
RUST_LOG=info cargo run

# Full pipeline debug without noisy audio trace
RUST_LOG=info,pipeline=debug,llm=debug,tts=debug cargo run

# Latency profiling only
RUST_LOG=warn,performance=info cargo run

# TTS sentence trace
RUST_LOG=info,tts=debug cargo run

# STT+VAD timing
RUST_LOG=info,sttvad=debug cargo run

# Everything — very verbose
RUST_LOG=debug cargo run
```

---

## Testing

```bash
cargo test                          # all unit + integration tests
cargo test -p seneschal <name>       # single test
RUST_LOG=debug cargo run            # verbose pipeline logs
RUST_LOG=info,tts=debug cargo run   # TTS-only debug
```

Key test patterns:
- **VAD / buffer**: synthetic sine waves + silence
- **SentenceSplitter**: pure unit tests, no I/O
- **LLM client**: `wiremock` mock server for SSE response tests
- **Pipeline (e2e)**: `TtsEngine::Mock` with mock transcripts — no real audio needed
- **Whisper tests**: require model file; tagged `#[ignore]` in CI
