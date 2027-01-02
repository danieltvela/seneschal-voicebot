# Seneschal

<div align="center">

**A source-available voice-first AI butler built in Rust for macOS.**

> Seneschal is an independent source-available project. Free for personal use; commercial use requires a negotiated license. See [LICENSE](LICENSE) and [COMMERCIAL-LICENSE.md](COMMERCIAL-LICENSE.md).

Real-time voice interaction with natural conversation flow, proactive assistance, and computer automation.

[![License: Seneschal O'Saasy-inspired](https://img.shields.io/badge/License-Seneschal%20O%27Saasy--inspired-lightgrey.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-stable-orange.svg)](https://www.rust-lang.org)
[![Platform](https://img.shields.io/badge/platform-macOS-red.svg)](https://www.apple.com/macos)

</div>

---

## Quick Start

### Quick Install (recommended for end users)

```bash
curl -fsSL https://github.com/danieltvela/seneschal-voicebot/releases/latest/download/install.sh | bash
```

The installer requires **bash** (not POSIX `sh`/`dash`). It verifies the
release tarball SHA-256 before extracting, downloads the required models for
your platform, and writes a configuration that only selects providers compiled
into that release (Linux defaults to Whisper STT; Parakeet is used only where
the binary includes it, i.e. the macOS release).

To install a specific stable tag or a prerelease, use the immutable tag URL and
set `SENESCHAL_VERSION` for the same tag:

```bash
curl -fsSL https://github.com/danieltvela/seneschal-voicebot/releases/download/v0.1.0-alpha.10/install.sh | SENESCHAL_VERSION=v0.1.0-alpha.10 bash
```

### For Developers

#### 1. Clone the repository

```bash
git clone https://github.com/danieltvela/seneschal-voicebot.git
cd seneschal
```

### 2. Configure environment variables

Copy the example config and adjust:

```bash
cp .env.example .env
nano .env
```

**Minimum required configuration:**

| Variable | Default | Description |
|----------|---------|-------------|
| `WHISPER_MODEL` | - | Path to Whisper `.bin` model (e.g., `./models/ggml-small.bin`) |
| `LLM_URL` | `http://127.0.0.1:8000` | LLM server URL |
| `LLM_MODEL` | `local-model` | Model name/path for the LLM provider |

**Example `.env`:**

```env
WHISPER_MODEL=./models/ggml-small.bin
WHISPER_COREML=0
LLM_URL=http://127.0.0.1:8000
LLM_MODEL=mlx-community/Qwen3-8B-4bit
TTS_PROVIDER=avspeech
AVSPEECH_VOICE="Jorge (Enhanced)"
AVSPEECH_RATE=0.55
SENECHAL_LANGUAGE=es
```

### 3. Start the LLM server

Seneschal uses Apple MLX-based servers for low-latency inference on Apple Silicon.

**Using mlx-lm (recommended):**

```bash
./scripts/start-mlx-lm.sh mlx-community/Qwen3-8B-4bit
# Set in .env: LLM_URL=http://127.0.0.1:8000
```

Or manually:

```bash
mlx_lm.server \
  --model mlx-community/Qwen3-8B-4bit \
  --host 127.0.0.1 --port 8000 \
  --prompt-cache-size 1 \
  --chat-template-args '{"enable_thinking": false}'
```

**Using oMLX (alternative - persistent tiered KV cache):**

```bash
./scripts/start-omlx.sh ~/models
# Set in .env: LLM_URL=http://127.0.0.1:8001
```

### 4. Build and run Seneschal

**Standard build (AVSpeech TTS - default on macOS):**

```bash
cargo build --release
cargo run --release
```

**With AVSpeech feature flag (explicit):**

```bash
cargo build --features avspeech --release
cargo run --features avspeech --release
```

**With Phonon 40m TTS (local CPU, highest Spanish quality):**

```bash
cargo build --features phonon --release
TTS_PROVIDER=phonon PHONON_MODEL_DIR=models/phonon-40m-es \
PHONON_VOICE_CATALOG=models/phonon-voices-es/voices.jsonl \
PHONON_LANGUAGE=es cargo run --features phonon --release
```

**With Kokoro TTS (high-quality, ONNX-based):**

```bash
cargo build --features kokoro --release
TTS_PROVIDER=kokoro cargo run --features kokoro --release
```

**With terminal UI:**

```bash
cargo build --features tui --release
cargo run --features tui --release
```

**With HTTP Control API + SSE:**

```bash
cargo build --features control --release
CONTROL_PORT=9001 cargo run --features control --release
```

**List available voices for the active TTS provider:**

```bash
cargo run -- --list-voices
# or
LIST_VOICES=1 cargo run
```

The output depends on the `TTS_PROVIDER` setting:
- `avspeech` - lists all AVSpeechSynthesizer voices (name, language, quality, gender, identifier)
- `phonon` - lists the local Phonon checkpoint voices (name, locale, gender)
- `kokoro` - lists all Kokoro ONNX voice styles (voice ID, language, gender)

---

## Overview

Seneschal is a **voice-first AI assistant** designed for natural, real-time conversation with your computer. Unlike traditional chatbots that you type to, it listens and speaks. It runs as an always-on background daemon that responds instantly when you talk.

### What makes it different?

A chatbot answers questions. A butler anticipates needs.

Seneschal is built from the ground up for voice interaction:
- **Always-listening** with automatic speech detection (no push-to-talk)
- **Real-time responses** under 3 second latency
- **Natural conversation flow** with context awareness and personality
- **Barge-in support** - interrupt it mid-speech instantly
- **Computer control** via delegated agent for complex tasks

---

## Features

### Core Voice Pipeline

- Real-time voice capture (CPAL)
- **Nemotron 3.5 ASR** (`crates/asr`) with a local Silero VAD, FIFO utterance queue and one independent REST request per utterance, with native punctuation/capitalization
  - Legacy Whisper, Parakeet and macOS SFSpeechRecognizer providers remain in `seneschal-core` for tests and audits
- Streaming LLM via mlx-lm or oMLX (Apple MLX, KV-cache reuse, sub-second latency)
- Sentence-by-sentence TTS playback (AVSpeechSynthesizer or Kokoro ONNX) - speaks while generating next sentence
- **Multi-GPU hosts (issue #14)** — CUDA build (`--features cuda`) spreads legacy local ONNX models across the available GPUs (`GPU_AUTO`, per-model overrides); the Nemotron ASR and Magpie TTS services run in their own containers
- Barge-in - user speech cancels active pipeline instantly
- Persistent SQLite conversation history with session restoration

### Advanced Features

- Context consolidation with persistent memory (Claude-like context management)
- User profile extraction from conversations (injects into system prompt)
- Startup greeting with name recognition
- Tool calling system (`current_time`, `read_file`, `read_clipboard`/`set_clipboard`, `open_app`, `run_shell`, `run_agent`, `take_screenshot`, `web_search`, `set_conversation_mode`, `seneschal_help`, `mcp_tool`)
- **Self-documentation** — `seneschal_help` answers questions about usage, configuration and capabilities from the curated user guide plus an effective, secret-free runtime snapshot
- **Native skills and assisted self-management** — on-demand `SKILL.md` procedures, bounded memory/profile operations, transactional settings changes and MCP configuration with external approval, audit and rollback
- Web search via SearXNG with multiturn agent support
- Multi-speaker registry (auto-enrolls up to N speakers, ONNX-based embeddings)
- Ambient context buffer - transcribes all ambient speech for contextual responses
- Two conversation modes: **Active** (responds to everything) and **Ambient** (responds only after wake word, auto-switches on non-enrolled speaker detection)
- EYES visual awareness - periodic screen captures analyzed by a vision-capable LLM
- Inference daemon - proactive suggestions and background reasoning ("is there anything worth saying?")
- MCP (Model Context Protocol) - dynamically registered tools from any MCP stdio server
- **Plugin System** - self-contained plugin directories that bundle MCP servers, agents, prompts, and config overrides. LLM can switch active plugins at runtime via `switch_plugin` tool
- HTTP Control API + SSE (feature flag) - manage Seneschal from external apps or web dashboards
- **Presentation Board (issue #47)** - optional authenticated read-only browser view for deep-worker results and rich concierge content, with SSE updates and sandboxed previews

### Control API (HTTP + SSE)

- `GET /control/events` - SSE stream of live pipeline events
- `GET /control/state` - JSON: current pipeline state (listening, thinking, speaking, idle)
- `GET /control/history` - JSON: full conversation message history
- `POST /control/mute` - body `{"muted": true|false}` - mute/unmute TTS
- `POST /control/barge_in` - interrupt current TTS playback
- `POST /control/input` - body `{"text": "..."}` - inject text as user input

Enable with: `CONTROL_PORT=9001 cargo run --features control`

```bash
# Stream all pipeline events
curl -N http://127.0.0.1:9001/control/events

# Current state snapshot
curl http://127.0.0.1:9001/control/state

# Mute TTS
curl -X POST http://127.0.0.1:9001/control/mute \
  -H 'Content-Type: application/json' -d '{"muted":true}'

# Barge in
curl -X POST http://127.0.0.1:9001/control/barge_in

# Send text input
curl -X POST http://127.0.0.1:9001/control/input \
  -H 'Content-Type: application/json' -d '{"text":"hola"}'
```

### Presentation Board (read-only)

A dedicated authenticated browser surface for deep-worker results. It has its own port and never mounts the `/control/*` routes.

```bash
export PRESENTATION_PORT=9005
export PRESENTATION_HOST=127.0.0.1          # 0.0.0.0 only on a trusted LAN/private tunnel
export PRESENTATION_ACCESS_TOKEN="$(openssl rand -hex 32)"
cargo run --features control                 # or --features full
```

Open `http://127.0.0.1:9005/presentation/` and enter the token. Successful deep-worker results appear automatically before Control's 32 KiB event truncation; the concierge can publish Markdown, static HTML, links and small media with `present_content`. Storage is bounded and in-memory. See [`doc/design/47-presentation-board.md`](doc/design/47-presentation-board.md) and the `presentation-board` topic in `seneschal_help`.

### Plugin System

Seneschal supports a **plugin system** that lets you bundle MCP servers, agents, system prompt instructions, and config overrides into self-contained directories. Plugins can be activated at startup or switched at runtime by the LLM itself.

**What a plugin can do:**
- Add MCP servers alongside base MCPs (not replacing them)
- Register additional agents with custom instructions
- Inject prompt instructions (replace base prompt, append after it, or both)
- Override LLM config values (temperature, max tokens, context tokens, language)

**How it works:**
- Each plugin is a directory containing a `plugin.toml`
- Available plugins are configured in `seneschal.{env}.toml` via `plugins` array
- One plugin can be active at a time (set via `active_plugin` config field)
- The LLM can switch plugins at runtime using the `switch_plugin` tool
- Plugin config overrides live in a sibling `config.toml` and are reverted when deactivated
- `requires_permissions` must be granted in `SENECHAL_PLUGIN_PERMISSIONS`; `prompt.mode = "replace"` requires `SENECHAL_ALLOW_PROMPT_REPLACE=1`

**Quick start:**

1. Create a plugin directory with `plugin.toml`:

```toml
name = "my_plugin"
assistant_name = "My Assistant"
description = "My custom plugin"
version = "0.1.0"

[prompt]
mode = "append"
content = "You are a specialized assistant. Be concise."

[[mcp_servers]]
name = "my_tool"
command = "bunx my-mcp-server"
tool_timeout_secs = 30
```

Opcionalmente, crea un `config.toml` hermano:

```toml
llm_temperature = 0.1
llm_max_tokens = 2048
```

2. Configure in `seneschal.dev.toml`:

```toml
plugins = ["path/to/my-plugin"]
active_plugin = "my_plugin"
```

3. The plugin activates at startup. The LLM can switch plugins via the `switch_plugin` tool.

**Example plugins:** See `examples/plugins/medical-assistant/` (full example) and `examples/plugins/minimal-plugin/` (minimal example).

---

### Roadmap

- Calendar sync
- Mobile companion app
- Multi-platform support (Linux/Windows)

---

## Requirements

### System

- **macOS** 12.0+ (Big Sur or later)
- Apple Silicon (M-series) recommended for optimal performance

### Dependencies

```bash
# Rust toolchain
rustup install stable

# Optional: Kokoro TTS requires espeak-ng
brew install espeak-ng

# Optional: Node.js for MCP servers
brew install node
```

### Models Required

The installer (`install.sh`, run with `bash`) automatically downloads the local models for the selected compiled providers: Whisper STT on Linux (Parakeet is macOS-release only, or source builds with `--features parakeet`), on-device speech + Parakeet on the macOS release, Silero VAD, and Phonon TTS on Linux (Kokoro is the explicit fallback). It refuses explicit `STT_PROVIDER`/`TTS_PROVIDER` values that are not compiled into the installed binary. Phonon 40m weights are CC BY-NC 4.0 and their Hugging Face repos are gated, so a first download needs `HF_TOKEN`. The runtime Nemotron path needs the local Silero VAD and the Docker `nemotron-asr` REST service; its server-side VAD/endpointer is not used.

**What the installer downloads:**

| Model | Purpose | Source |
|-------|---------|--------|
| Whisper STT | Legacy speech-to-text | HuggingFace (ggml-small.bin) |
| Silero VAD | Legacy voice activity detection | sherpa-onnx (ggml-silero-vad.bin) |
| Phonon 40m | Text-to-speech (Linux default, CPU) | HuggingFace gated, CC BY-NC 4.0 |
| Kokoro TTS | Text-to-speech fallback | Kokoro GitHub release |
| Nemotron ASR + Silero GGUF | Runtime STT + server-side endpointing | `docker/nemotron-asr/download-weights.sh` |

#### Advanced: Manual Model Setup

If you are building from source, download the models manually:

**Whisper STT Model:**

```bash
# Download whisper.cpp model (choose size: tiny, small, base, medium, large-v3-turbo)
wget https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.bin -O ./models/ggml-small.bin

# Optional: CoreML encoder for faster STT (requires conversion)
# See CONTRIBUTING.md for CoreML conversion instructions
```

**LLM Model:**

```bash
# Download a GGUF model (Qwen2.5-7B recommended)
wget https://hgpu.space/file/hjz3n4QwZbU/Qwen2.5-7B-Instruct-Q4_K_M.gguf -O ./models/Qwen2.5-7B

# Alternative: mlx-lm format (auto-downloads from HuggingFace)
# No manual download needed for mlx-lm
```

**VAD Model (Silero, legacy local providers):**

The Silero VAD model is used by the legacy Whisper and Parakeet providers for local voice activity detection. The runtime Nemotron provider uses a separate Silero GGUF prepared by `docker/nemotron-asr/download-weights.sh`:

```bash
# Download Silero VAD model
wget https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx -O ./models/ggml-silero-vad.bin
```

**Optional: Parakeet STT Models (requires `--features parakeet`):**

```bash
# Download Parakeet TDT model (25 languages, offline)
# From HuggingFace: https://huggingface.co/nvidia/parakeet-tdt-0.6b-v2
# Place tokenizer.json, config.json, and ONNX files in the directory below
```

**Phonon 40m (default on Linux, CPU):** accept the CC BY-NC 4.0 terms on
<https://huggingface.co/gradium/phonon-40m-es>, export `HF_TOKEN`, and run
`./install.sh`. It downloads both checkpoints and the 25 Spanish voices. See
[`doc/tts-phonon.md`](doc/tts-phonon.md) for manual layout and auditioning.

**Optional: Kokoro TTS Models (fallback):**

```bash
# Download Kokoro ONNX model and voices
wget https://github.com/leloykun/kokoro/releases/download/v1.0/kokoro-v1.0.onnx -O ./models/kokoro-v1.0.onnx
wget https://github.com/leloykun/kokoro/releases/download/v1.0/voices-v1.0.bin -O ./models/voices-v1.0.bin
```

---

## Architecture

Seneschal is intentionally **narrow in scope**: it owns the audio pipeline and conversational experience. Complex tasks are delegated to an external agent via stdin/stdout protocol.

### Why this separation?

Response latency matters. A voice bot that only handles conversation responds in under 1 second. Adding shell commands, file access, and calendar operations slows it down significantly.

```
+--------------------------------------------------+
│         SENESCHAL (fast layer)                   │
│                                                  │
│  STT -> LLM (7B) -> TTS                         │
│  Barge-in, conversation awareness                │
│  Proactive suggestions (inference daemon)        │
│  Voice-local tools + MCP tool proxy              │
│  EYES: periodic screen capture + vision analysis │
│                                                  │
│  Complex tasks -> delegate to AGENT              │
+--------------------------------------------------+

+--------------------------------------------------+
│           EXTERNAL AGENT (power layer)           │
│                                                  │
│  Full tool suite                                 │
│  File system, calendar, web, email               │
│  Long-running tasks                              │
+--------------------------------------------------+
```

See [doc/ARCHITECTURE.md](doc/ARCHITECTURE.md) for detailed architectural docs. Also [doc/doc.md](doc/doc.md) for additional info.

### Context Window & Memory Consolidation

Seneschal uses the full context window provided by the LLM (`LLM_CONTEXT_TOKENS`, default 4096). When the conversation approaches the configured threshold (`LLM_CONSOLIDATION_THRESHOLD_PCT`, default 90%), a consolidation cycle runs automatically.

There are two consolidation modes:

**Active (mid-conversation):** Triggered when the context threshold is reached after a turn.
1. Seneschal announces it needs a few minutes to reorganize its memory
2. **Extract profile facts** - Structured facts (name, city, preferences) are extracted and persisted in `USER_PROFILE.md`
3. **Extract memories** - Free-form persistent notes (projects, decisions, technical context) are extracted into `MEMORIES.md`
4. **Summarize** - Old conversation turns are summarized into a compact text
5. **Rebuild system prompt** - The system prompt is rebuilt with updated `[USER PROFILE]`, `[IMMUTABLE RULES]`, `[MEMORIES]`, and `[CONVERSATION SUMMARY]` sections
6. **Announce back online** - Seneschal announces it is available again and tells the user the current time

**Silent (idle):** Triggered when the user has not spoken for `LLM_IDLE_CONSOLIDATION_SECS` (default 1800). Uses `LLM_IDLE_MIN_CONTEXT_PCT` (default 50%) as its threshold - lower than the hard limit - so the context is kept well below `LLM_CONSOLIDATION_THRESHOLD_PCT` while the user is away. Runs transparently, without any voice announcements.

Memories, profile facts and immutable rules persist across sessions in Markdown files in the working directory, falling back to the config file's directory (`MEMORIES.md`, `USER_PROFILE.md`, `INMUTABLE_RULES.md`); local files take priority and `SENESCHAL.md` holds the base prompt. They are read from disk on every startup and re-read completely whenever the live prompt is rebuilt (session restore, hot settings, plugin switch, consolidation), not stored in the database. These files contain personal data and are git-ignored.

---

## Configuration

### Environment Variables

Most configuration is done via environment variables (or `.env` file):

| Variable | Default | Description |
|----------|---------|-------------|
| **Voice & Language** | | |
| `SENECHAL_LANGUAGE` | `en` | Language for STT and TTS |
| `VAD_SILENCE_MS` | `600` | Silence threshold (ms) before processing speech |
| `VAD_MODEL` | `models/ggml-silero-vad.bin` | Path to Silero VAD model file |
| **STT Provider** | | |
| `STT_PROVIDER` | `nemotron` (runtime) / `whisper` (installer on Linux) | Documental en el runtime: `crates/asr` siempre usa Nemotron. Los proveedores legacy (`whisper`, `parakeet`, `speech`, `openai`) siguen en `seneschal-core`. El instalador solo escribe proveedores compilados en el binario instalado (`--print-providers`). |
| `PARAKEET_MODEL_DIR` | - | Path to Parakeet ONNX model directory (required when `STT_PROVIDER=parakeet`) |
| **STT (Whisper)** | | |
| `WHISPER_MODEL` | *required* | Path to Whisper `.bin` model |
| `WHISPER_COREML` | `0` | Use CoreML encoder (Neural Engine) |
| `WHISPER_SILENCE` | `0` | Suppress verbose whisper.cpp logs (Metal/GPU init messages). Set to `1` to silence. |
| **LLM** | | |
| `LLM_URL` | `http://127.0.0.1:8000` | LLM server URL (mlx-lm default; use IP not `localhost` to avoid DNS latency) |
| `LLM_SELF_MANAGED` | `0` | If `1`, seneschal launches and supervises the LLM server process automatically. Requires `LLM_COMMAND`. On crash, restarts up to 3 times before logging a fatal error. |
| `LLM_COMMAND` | - | Full shell command to launch the LLM server. Required when `LLM_SELF_MANAGED=1`. |
| `LLM_MODEL` | `local-model` | Model name or path |
| `LLM_SYSTEM_PROMPT` | - | Legacy fallback for the system prompt. The base prompt is loaded from `SENESCHAL.md` in the working directory, falling back to the config file's directory |
| `LLM_MAX_TOKENS` | `400` | Max response tokens |
| `LLM_EXTRACTION_MAX_TOKENS` | `2048` | Max output tokens for background JSON extractions (profile facts, memories) |
| `LLM_TEMPERATURE` | `0.3` | Sampling temperature |
| `LLM_CONTEXT_TOKENS` | `8192` | Context window size in tokens. Set to match your model's context length. |
| `LLM_CONSOLIDATION_THRESHOLD_PCT` | `80` | Percentage of context window that triggers memory consolidation (see below). |
| `LLM_IDLE_CONSOLIDATION_SECS` | `900` | Seconds of user inactivity before a silent consolidation runs (0 = disabled). |
| `LLM_IDLE_MIN_CONTEXT_PCT` | `20` | Context fill % threshold used by idle-triggered consolidation. Consolidates proactively while idle to stay below the hard limit (0 = disabled). |
| `LLM_SUMMARY_KEEP_TURNS` | `6` | Number of most-recent conversation turns to keep verbatim after summarization. |
| `LLM_HISTORY_LOAD_LIMIT` | `0` (unlimited) | Maximum messages loaded from DB on startup (0 = all). Recommended: 40-60 to prevent restart compaction. |
| **Audio** | | |
| `AUDIO_SAMPLE_RATE` | `16000` | Microphone sample rate (required by Silero VAD) |
| `AUDIO_CHANNELS` | `1` | Number of audio input channels |
| `AUDIO_CHUNK_MS` | `100` | Size of each audio processing chunk in milliseconds |
| `AUDIO_INPUT_DEVICE` | - | Substring match of input device name; unset = system default |
| `AUDIO_OUTPUT_DEVICE` | - | Substring match of output device name; unset = system default |
| **TTS** | | |
| `TTS_PROVIDER` | `kokoro` | Provider: `phonon` (Phonon 40m CPU, installer Linux default), `kokoro` (ONNX cross-platform), `avspeech` (macOS AVSpeechSynthesizer) or `openai` |
| `PHONON_MODEL_DIR` | `models/phonon-40m-es` | Local Phonon checkpoint directory (`--features phonon`) |
| `PHONON_VOICE_CATALOG` | _(empty)_ | Optional Phonon `voices.jsonl`; empty uses checkpoint voices only |
| `PHONON_LANGUAGE` | `es` | Phonon text-normalization language |
| `PHONON_VOICE` | `default` | Phonon voice name (hot-swappable; installer uses `Iker`) |
| `AVSPEECH_VOICE` | `""` | AVSpeechSynthesizer voice display name. Empty string = auto-select first available system voice. |
| `AVSPEECH_RATE` | `0.55` | Normalized speech rate 0.0-1.0 (0.5 = 180 wpm, 0.55 = 215 wpm) |
| `KOKORO_MODEL` | `models/kokoro-v1.0.onnx` | Kokoro ONNX model path |
| `KOKORO_VOICES` | `models/voices-v1.0.bin` | Kokoro voice embeddings file |
| `KOKORO_VOICE` | `af_bella` | Kokoro voice style name |
| `KOKORO_LANGUAGE` | `en-us` | BCP-47 language code for espeak-ng phonemization |
| `KOKORO_SPEED` | `1.3` | Default Kokoro speech speed |
| **Agent Integration** | | |
| `AGENT_COMMAND` | `hermes chat` | CLI command for agent subprocess (CLI mode) |
| `AGENT_TIMEOUT_SECS` | `120` | Timeout for synchronous CLI agent calls |
| `AGENT_MODE` | `cli` | `cli` = fire-and-forget subprocess; `acp` = persistent ACP bidirectional mode |
| `AGENT_ACP_COMMAND` | `hermes acp` | Command to start the ACP process (ACP mode only) |
| `AGENT_ACP_WARMUP` | `0` | Pre-warm the ACP session at startup. Set `1` to spawn and handshake the ACP process at boot, and send a warmup prompt to force model load before first user request. Requires `AGENT_MODE=acp`. |
| **ACP Log Viewer** | | |
| `HERMES_SESSION_VIEWER` | `off` | ACP traffic log viewer: `off` (default) or `logfile`. When `logfile`, all JSON-RPC messages (requests, responses, notifications) are written to `/tmp/seneschal_sessions/{session_id}.log` and a Terminal window is opened with `tail -f`. |

| **Inference Daemon** | | |
| `DAEMON_ENABLED` | `0` | Set to `1` to enable the background "is there anything worth saying?" proactive reasoning loop |
| `DAEMON_INTERVAL_SECS` | `300` | Seconds between daemon proactive-check cycles |
| **Shell Tool** | | |
| `SHELL_ENABLED` | `0` | Set to `1` to enable the `run_shell` tool (off by default for safety) |
| `SHELL_TIMEOUT_SECS` | `30` | Hard timeout per shell command in seconds |
| `LLM_THINKING` | `0` | Enable Qwen3 thinking mode on the main LLM. Strips thinking tags from streamed output. |
| **EYES (visual awareness)** | | |
| `EYES_INTERVAL_SECS` | `0` (disabled) | Seconds between automatic screen captures. Set to e.g. `15` to enable. Seneschal speaks when something important is detected on screen. |
| **Web Search (SearXNG)** | | |
| `SEARXNG_URL` | - (disabled) | Base URL of your SearXNG instance (e.g. `http://localhost:8080`). Enables the `web_search` tool. |
| `SEARXNG_SECRET` | (empty) | Bearer token for SearXNG API authentication. |
| `WEB_SEARCH_ENABLED` | `1` | Enable/disable the web_search tool independently of SEARXNG_URL. Set to `0` to disable. |
| **MCP (Model Context Protocol)** | | |
| `MCP_COMMAND` | - (disabled) | Command to spawn an MCP stdio server (e.g. `bunx apple-mcp@latest`). All tools advertised by the server via `tools/list` are registered dynamically. Calls run in background - Seneschal acknowledges and speaks the result when ready. Compatible with any MCP server using stdio transport. |
| `MCP_TOOL_TIMEOUT_SECS` | `30` | Hard timeout per MCP tool call in seconds. |
| **Speaker Verification** | | |
| `SPEAKER_MODEL` | auto-detect | Path to sherpa-onnx speaker embedding ONNX model. Auto-detected at `models/speaker_embedding.onnx`; disabled if absent. |
| `SPEAKER_ENROLLMENT_PATH` | `data/speaker.emb` | Base path for speaker profiles. Profiles saved as `speaker_0.emb`, `speaker_1.emb`, etc. in the same directory. |
| `SPEAKER_SIMILARITY_MIN` | `0.45` | Cosine similarity threshold [0-1] for speaker matching. |
| `SPEAKER_AMBIENT_TRIGGER` | `3` | Consecutive non-main-user segments before auto-switching to Ambient mode. |
| `SPEAKER_MAX_PROFILES` | `5` | Maximum number of speaker profiles to auto-enroll. The first speaker (id=0) is always the main user. |
| **Conversation Modes** | | |
| `WAKE_WORD` | `seneschal` | Comma-separated list of wake words (case-insensitive substring match) triggering a response in Ambient mode. First entry is the bot's name. |
| `AMBIENT_CLEAR_SECS` | `300` | Seconds of silence before auto-switching from Active to Ambient mode. |
| **Ambient Context Buffer** | | |
| `AMBIENT_BUFFER_MINUTES` | `3` | Rolling window duration for the ambient context buffer. |
| `AMBIENT_BUFFER_MAX_ENTRIES` | `30` | Maximum buffered utterances. Oldest are evicted when full. |
| **Remote Device (WebSocket)** | | |
| `WS_PORT` | - (disabled) | WebSocket server port. Set to e.g. `9090` to enable remote audio. Requires `--features remote` and `WS_ACCESS_TOKEN` (32+ chars). |
| `WS_ACCESS_TOKEN` | - (required with port) | Secret token for the WebSocket handshake (`Authorization: Bearer` or first `auth` message); never in query strings or logs. |
| `WS_HOST` | `127.0.0.1` | Remote WebSocket bind address. |
| **Control API (HTTP + SSE)** | | |
| `CONTROL_PORT` | - (disabled) | HTTP control/SSE API port. Set to e.g. `9001` to enable. Requires `--features control` and `CONTROL_ACCESS_TOKEN` (32+ chars). Binds `127.0.0.1` by default; configure `CONTROL_HOST` for LAN. |
| `CONTROL_ACCESS_TOKEN` | - (required with port) | Secret bearer token for every Control route (`Authorization: Bearer`). Never sent in query strings or logs; excluded from Settings and `seneschal_help`. |
| `CONTROL_HOST` | `127.0.0.1` | Control API bind address. Use `0.0.0.0` only on a trusted LAN or behind a private tunnel. |
| **Presentation Board (read-only HTTP + SSE)** | | |
| `PRESENTATION_PORT` | - (disabled) | Dedicated Presentation Board port (`--features control`); independent from Control. |
| `PRESENTATION_HOST` | `127.0.0.1` | Board bind IP; use `0.0.0.0` only on a trusted LAN or behind a private tunnel. |
| `PRESENTATION_ACCESS_TOKEN` | - (required with port) | Secret login token (>=32 chars); never shown in Settings, logs or `seneschal_help`. |
| **Persistence** | | |
| `DB_PATH` | `data/seneschal.db` | Path to the SQLite database file for chat history persistence. |

See [.env.example](.env.example) for complete environment variable reference.

---

### STT Provider

The runtime uses **Nemotron 3.5 ASR** (`crates/asr`) against a
NeMo-Speech.cpp `nemotron-asr` service. A local Silero VAD owns both acoustic
boundaries; each closed utterance carries its complete PCM to a FIFO queue and
one `POST STT_URL/v1/audio/transcriptions` request. A fresh request has no
shared model state, so there is no per-utterance reset or commit handshake.
Nemotron performs punctuation and capitalization natively.

```bash
STT_URL=http://localhost:8026 STT_MODEL=nemotron-3.5 cargo run
```

**Notes:**
- `SpeechStart` fires at the local acoustic onset and drives barge-in.
  `UtteranceReady` carries complete pre-roll/pre-tail PCM; a single worker emits
  the final/typed abort in acoustic order.
- There are no Nemotron partials in the runtime; the UI transitions
  LISTENING → TRANSCRIBING → THINKING.
- `make test-stt-nemotron` exercises the live REST service with real VAD
  fixtures; it skips when the service is absent.
- Whisper, Parakeet, SFSpeechRecognizer and the OpenAI-compatible remote
  provider remain legacy implementations in `seneschal-core`; select one with
  `STT_PROVIDER=…`. Unknown provider names are a startup error.

#### Legacy Whisper

No extra build flags needed. Uses `whisper-cpp-plus` with Metal GPU on macOS.

```bash
STT_PROVIDER=whisper cargo run
```

**Models:** Download from [HuggingFace](https://huggingface.co/ggerganov/whisper.cpp) (ggml-small.bin, ggml-large-v3-turbo.bin, etc.)

**Languages:** 99 languages. Set `SENECHAL_LANGUAGE=es` or `SENECHAL_LANGUAGE=en`.

#### Legacy Parakeet (requires `--features parakeet`)

Uses NVIDIA's ParakeetTDT model via ONNX Runtime. Fully offline. Supports 25 languages including Spanish.

```bash
# Build with parakeet support
cargo build --release --features parakeet

# Run with parakeet
STT_PROVIDER=parakeet PARAKEET_MODEL_DIR=./models/parakeet-tdt-0.6b-v2 cargo run
```

**Models:** Download the ONNX export from [HuggingFace](https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx). Required files: `encoder-model.onnx`, `decoder_joint-model.onnx`, `vocab.txt` (and optionally `encoder-model.onnx.data`).

**Languages:** 25 languages with auto-detection. The `SENECHAL_LANGUAGE` hint is ignored — ParakeetTDT detects language automatically.

**Notes:**
- Both providers use the same Silero VAD (no change to VAD behavior)
- Parakeet is batch-based: audio is buffered during speech, then transcribed on silence
- ONNX Runtime adds ~200 MB to the binary size — feature-gated to keep default builds lean

#### Legacy OpenAI-compatible remote (requires `--features openai-stt`)

VAD and utterance segmentation stay **local** (shared Silero segmenter); only each finalized utterance is POSTed to an OpenAI-compatible `POST /v1/audio/transcriptions` endpoint. The reference deployment is `seneschal-asr` (vLLM serving Qwen3-ASR) at `http://localhost:8024`; any compatible server works (vLLM ASR, whisper.cpp server, Speaches, ...).

```bash
cargo build --release --features openai-stt
STT_PROVIDER=openai STT_URL=http://localhost:8024 STT_MODEL=qwen3-asr cargo run
```

**Config:** `STT_URL`, `STT_API_KEY`, `STT_MODEL`, `STT_TIMEOUT_MS`.

**Languages:** `STT_LANGUAGE=auto` (default) omits the `language` field so the server auto-detects per utterance (ES/EN code-switching); a concrete code is normalized to its primary subtag (`es-ES` → `es`).

**Notes:**
- Transcription is dispatched asynchronously — the pipeline is never blocked and each request is bounded by `STT_TIMEOUT_MS`. Barge-in never cancels STT: a superseded utterance's stale result is dropped by its `segment_seq`, and its live prefix requests are aborted when the next segment opens.
- The `json` response has no Whisper quality metrics, so `NoSpeechGate` relies on empty-text rejection plus a locally computed `compression_ratio` (same pass-through as Parakeet).

#### Legacy SFSpeechRecognizer (requires `--features speech`, macOS only)

Uses Apple's on-device SFSpeechRecognizer via the `speech` crate. Leverages the ANE (Apple Neural Engine) for ultra-low latency (180-400ms end-of-utterance). No external models required.

```bash
# Build with speech support
cargo build --release --features speech

# Run with SFSpeechRecognizer
STT_PROVIDER=speech cargo run
```

**Requirements:**
- macOS 10.15+ (Catalina)
- Microphone permission granted in System Settings → Privacy & Security → Microphone
- On-device recognition available for the selected locale (~40+ languages supported)

**Notes:**
- Uses Apple's built-in speech detection (no Silero VAD needed)
- Fully on-device — no internet connection required when `requiresOnDeviceRecognition` is enabled
- 60-second task limit per utterance (Apple framework limitation)
- Modern LLMs (Gemma-4, etc.) are robust to minor transcription imperfections

---

## Development

### Build commands

```bash
# Standard build
cargo build --release

# Build with AVSpeech TTS (macOS native)
cargo build --release --features avspeech

# Build with Phonon 40m TTS (native CPU runtime)
cargo build --release --features phonon

# Build with Kokoro TTS (ONNX fallback)
cargo build --release --features kokoro

# Build with TUI (terminal user interface)
cargo build --release --features tui

# Build with remote device support (WebSocket server)
cargo build --release --features remote

# Build with HTTP control API + SSE
cargo build --release --features control

# Build with speaker verification
cargo build --release --features speaker

# Build with Parakeet STT (ONNX Runtime, 25 languages)
cargo build --release --features parakeet

# Build with SFSpeechRecognizer STT (macOS on-device ANE)
cargo build --release --features speech

# Run with debug
cargo run

# Run with TUI
cargo run --features tui

# Run tests
cargo test

# E2E tests (require audio device + env vars set)
cargo test e2e -- --ignored --nocapture
```

### Logging

Debug different subsystems using `RUST_LOG`:

```bash
# Conversation flow only
RUST_LOG=pipeline=info cargo run

# Full debugging with performance metrics
RUST_LOG=performance=debug,seneschal=info cargo run

# TTS and audio debug
RUST_LOG=tts=debug,audio=debug cargo run
```

When running with `--features tui`, all logs are redirected to `seneschal.log` in the working directory.

### TUI Key Bindings

| Key | Action |
|-----|--------|
| `Enter` | Send typed message |
| `Ctrl+T` | Toggle TTS on/off |
| `PageUp/PageDown` | Scroll conversation |
| `Esc` / `Ctrl+C` | Quit |

Voice input and text input work simultaneously - speak or type at any time.

### Benchmarks

Compare LLM server performance:

```bash
# mlx-lm benchmark
./scripts/bench-mlx.sh mlx-community/Qwen3-8B-4bit

# mlx-lm vs oMLX comparison
./scripts/bench-omlx.sh mlx-community/Qwen3-8B-4bit ~/models
```

### VAD Latency Tuning

`VAD_SILENCE_MS` controls how long silence must persist before the pipeline closes a segment (default: 600 ms). Lower values feel more responsive but risk cutting speakers mid-pause into short fragments; higher values keep phrases together for the recognizer. Turn dispatch timing is separate and measured from the real end of speech.

```bash
# More responsive (may cut mid-pause)
VAD_SILENCE_MS=300 cargo run

# More conservative (waits longer for pauses)
VAD_SILENCE_MS=800 cargo run
```

---

## Troubleshooting

### "No audio device found"

Run `cargo run -- --list-devices` to see available devices, then set:

```bash
AUDIO_INPUT_DEVICE="Microphone"
AUDIO_OUTPUT_DEVICE="Speaker"
```

If a device appears multiple times (e.g. a headset with both USB and Bluetooth connections), the code automatically prefers the first candidate that supports a 16 kHz mono configuration (otherwise the first valid default configuration). To force a specific match, append `#N` (0-based index) to the device name:

```bash
AUDIO_INPUT_DEVICE="Poly Sync 20-M#0"   # first match (USB)
AUDIO_INPUT_DEVICE="Poly Sync 20-M#1"   # second match (Bluetooth)
```

### TTS not working

- AVSpeech: Check voices are installed with `say -v ?`
- Kokoro: Ensure models exist in `./models/` directory and `espeak-ng` is installed via `brew install espeak-ng`
- Check feature flag: `--features phonon` for Phonon, `--features kokoro` for Kokoro, `--features avspeech` for AVSpeech (macOS)

### High latency

1. Reduce `VAD_SILENCE_MS` to 150-200ms
2. Use CoreML STT (`WHISPER_COREML=1`)
3. Verify LLM server has Metal acceleration: `-ngl 99 --flash-attn on`
4. Check performance logs: `RUST_LOG=performance=debug`

---

## Roadmap

- Calendar sync
- Mobile companion app
- Multi-platform support (Linux/Windows)

---

## Contributing

1. Fork the repository
2. Create a feature branch: `git checkout -b feature/amazing-feature`
3. Make your changes
4. Run tests: `cargo test`
5. Submit a pull request

See [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines.

---

## License

This project is released under the **Seneschal O'Saasy-inspired License**: free for personal/non-commercial use; commercial use requires a separate negotiated license.

Seneschal is an independent source-available project.

See [LICENSE](LICENSE) for full legal details and license terms.

---

## Acknowledgments

Built with:
- **Rust** - Systems programming language
- **whisper-cpp-plus** - True streaming Whisper.cpp bindings for Rust with VAD support
- **speech** - Safe Rust bindings for macOS SFSpeechRecognizer
- **mlx-lm / oMLX** - Local LLM inference (Apple MLX framework)
- **CPAL** - Cross-platform audio I/O
- **Tokio** - Asynchronous runtime

---

<div align="center">

**Built with heart by Daniel and the Seneschal Team**

*Voice is the future of computing.*

</div>

## Building with CoreML Support

To use Apple's Neural Engine (ANE) via CoreML for faster encoding:

```bash
# Clean previous build
cargo clean -p whisper-cpp-plus-sys

# Build with CoreML enabled
WHISPER_USE_COREML=1 cargo build --release
```

**Requirements:**
- You must have `<model>-encoder.mlmodelc` in your models directory
- For `ggml-large-v3-turbo.bin`, you need `ggml-large-v3-turbo-encoder.mlmodelc`
- CoreML provides ANE acceleration (faster than GPU for encoding)

Metal GPU acceleration is enabled automatically on macOS through the `whisper-cpp-plus` metal feature.
