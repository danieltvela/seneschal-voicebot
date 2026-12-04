# Environment Variables

> **Single source of truth**: the canonical defaults are defined in `seneschal.pro.toml`
> (embedded into the binary at compile time) and in `src/config.rs::SeneschalConfig` (serde `Default` trait).
> Where this document or `readme.md` disagrees, trust `seneschal.pro.toml`.

Read from `.env` (dotenvy loads automatically):

| Variable | Default | Description |
|----------|---------|-------------|
| `SENECHAL_ENV` | `pro` | Environment: pro (default) or dev. Selects seneschal.{env}.toml and data/{env}/ paths. |
| `SENECHAL_SESSION_DIR` | `/tmp/seneschal_sessions` | Directory for visible agent session log files. Each visible PTY session writes its output to `{session_dir}/{session_id}.log`. |
| `VISIBLE_AGENT_ENABLED` | `false` | When `1` or `true`, enables visible agent mode (`mode = "visible"` in agent config). Visible agents launch in a PTY with a Terminal window for real-time monitoring. |
| `AUDIO_SAMPLE_RATE` | `16000` | Audio sample rate |
| `AUDIO_CHANNELS` | `1` | Audio channels |
| `AUDIO_INPUT_DEVICE` | _(default)_ | Microphone device name. Case-insensitive **partial** match against the CPAL device name; append `#N` to pick the Nth match. Run `--list-devices` or `LIST_AUDIO_DEVICES=1` to see names. **Linux/ALSA:** use the CPAL name (e.g. `USB Audio`), which can differ from the OS "friendly" name (the product name lives only in `/proc/asound/cards`). |
| `AUDIO_OUTPUT_DEVICE` | _(default)_ | Speaker device name (same matching rules as `AUDIO_INPUT_DEVICE`). |
| `AUDIO_OUTPUT_VOLUME` | `1.0` | Master TTS/filler playback volume (`0.0`–`1.0`). Settings can hot-apply this value without a restart. |
| `LIST_AUDIO_DEVICES` | `false` | When `1`, print available input **and** output devices and exit (also `--list-devices`). |
| `SENECHAL_LANGUAGE` | `en` | Language (`en` or `es`) |
| `STT_PROVIDER` | `nemotron` | Runtime backend: `nemotron` (Nemotron 3.5 realtime in `crates/asr`) or a legacy `seneschal-core` provider (`whisper`, `parakeet`, `speech`, `openai`). |
| `WHISPER_MODEL` | `models/ggml-large-v3-turbo.bin` | Whisper GGML model path |
| `VAD_SILENCE_MS` | `300` | Trailing silence that closes a segment for the legacy in-process providers. For Nemotron it is only the floor of `STT_HOLD_MS`; the server endpointer is disabled and the client commits explicitly. |
| `VAD_START_THRESHOLD` | `0.65` | Speech probability to start a segment (silence → speech). The Nemotron transport also uses it for the local acoustic onset (`SpeechStart` + barge-in) before any transcription delta. |
| `VAD_END_THRESHOLD` | `0.45` | Speech probability floor to keep a segment open. The Nemotron transport also uses it to accumulate the commit silence. |
| `VAD_CONFIRM_PROBES` | `2` | Speech probes required before the VAD *confirms* a segment (live decoding + close): N decisions within a sliding N+1 window, so one natural inter-word gap is tolerated while an isolated burst (cough/click) fails to confirm and is aborted. **`SpeechStart` (LISTENING + barge-in) fires earlier — on the first speech probe (acoustic onset)**, so the assistant stops as soon as the user speaks. Confirmed/unconfirmed text is filtered by `NoSpeechGate`. |
| `VAD_PROBE_MS` | `200` | VAD probe window. 100 ms windows make Silero's probability oscillate (calibration audit `vad_probe_calibration`); keep 200 ms unless measuring. |
| `VAD_PREROLL_MS` | `300` | Real-audio pre-roll prepended to confirmed segments: preserves the utterance onset the VAD threshold crossed late (first words are no longer lost). |
| `VAD_POST_ROLL_MS` | `200` | Grace after the silence timeout during which resumed speech cancels the closure (uniform for whisper/parakeet/openai; the `speech` provider uses its own 500 ms). |
| `STT_LIVE_ENABLED` | `1` | Live transcription while the user speaks (contract P3, `doc/stt-contract.md`): the open segment is re-decoded every `STT_LIVE_INTERVAL_MS` and partials are emitted as `SpeechEvent::Speech`; the close reuses a decode that already covered all speech. `0` restores the historical batch-at-close behavior. |
| `STT_LIVE_INTERVAL_MS` | `1000` | Minimum new speech audio (ms) between live partial decodes. Raise on CPU-only hosts. |
| `STT_LIVE_WINDOW_MS` | `15000` | Cap on the audio length per partial decode; longer segments decode their tail. |
| `VAD_MODEL` | `models/ggml-silero-v5.1.2.bin` (repo `.env`) | Path to the Silero VAD model (`.bin`) used by whisper-cpp-plus. The Nemotron transport loads it once on CPU for the local acoustic onset and the local commit window; if it is missing/unloadable the provider logs a warning and uses the amplitude fallback (`STT_ONSET_PEAK`). |
| `SENESCHAL_MODELS_DIR` | `~/.local/share/seneschal/models` (Linux) / `~/Library/Application Support/Seneschal/models` (macOS) | Root for app-managed model downloads (desktop model manager, issue #35). Legacy `models/` dirs are detected but never moved. |
| `GPU_AUTO` | `1` | Auto-assign the local ONNX models (Silero VAD, Parakeet, Kokoro TTS) round-robin over the GPUs with the most free VRAM (CUDA builds, issue #14). `0` = manual only. |
| `VAD_GPU` | — | Pin Silero VAD to a GPU index (`0`, `1`, ...) or `cpu`. Wins over `GPU_AUTO`. |
| `PARAKEET_GPU` | — | Pin the Parakeet ONNX encoder/decoder to a GPU index or `cpu`. |
| `TTS_GPU` | — | Pin Kokoro ONNX to a GPU index or `cpu`. |
| `PARAKEET_MODEL_DIR` | — | Required when `STT_PROVIDER=parakeet`. Download ONNX from: https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx |
| `STT_URL` | `http://localhost:8026` | Base URL of the NeMo-Speech.cpp `nemotron-asr` service. The provider connects to `{STT_URL}/v1/audio/transcriptions/realtime`; the client commits each utterance explicitly, so the server-side VAD endpointing is not the turn authority. |
| `STT_API_KEY` | _(empty)_ | Bearer token sent as `Authorization: Bearer <key>` to the remote STT service. Empty = no auth header. |
| `STT_MODEL` | `nemotron-3.5` | Model id from the service's `GET /v1/models`. |
| `STT_TIMEOUT_MS` | `15000` | HTTP timeout for startup verification and the one-shot REST transcription; the streaming WebSocket itself reconnects with backoff. |
| `STT_GATE_ENABLED` | `1` | Client-side utterance gating for the Nemotron transport. `1` streams only speech (plus pre-roll/hold), commits each utterance (`input_audio_buffer.commit`) and resets the session (`input_audio_buffer.clear`) per utterance; `0` streams the raw microphone continuously, which is what loses the first words after ~20 s of audio (see `doc/stt-contract.md`, P4/N1). |
| `STT_PREROLL_MS` | `300` | Real audio replayed after the per-utterance stream reset, so the onset that the detector crossed late is not lost. |
| `STT_HOLD_MS` | `800` | Trailing silence that locally closes the segment. When it is reached the client sends `input_audio_buffer.commit`; the server final is authoritative and covers every sample sent before the commit. Never shorter than `VAD_SILENCE_MS + 300`. |
| `STT_ONSET_PEAK` | `0.02` | **Explicit fallback only** (`VAD_MODEL` missing/unloadable, or `STT_GATE_ENABLED=0`): peak amplitude that starts an utterance while idle. Production uses the Silero probability (`VAD_START_THRESHOLD`); the provider warns whenever it falls back. |
| `STT_ONSET_END_PEAK` | `0.01` | Amplitude fallback only: peak that keeps an open utterance alive (hysteresis). Clamped to `STT_ONSET_PEAK`. |
| `STT_FINAL_TIMEOUT_MS` | `2500` | Watchdog for the authoritative final after a commit. If it never arrives, the transport is reset and the segment is aborted with typed provenance; a final that arrives later is delivered under its own segment instead of being silently dropped. |
| `STT_KEEPALIVE_SECS` | `15` | While no turn is being streamed, send `input_audio_buffer.clear` at this interval so the server's socket read timeout cannot drop the session. Minimum 5 s. |

### EOT evidence and shadow (issue #42)

| Variable | Default | Meaning |
|---|---|---|
| `EOT_RECORDING_ENABLED` | `0` | Passive corpus capture from the exact STT signal. Disabled writes nothing. Enabling requires **all** values below plus `EOT_CONSENT=granted`; a missing value is a hard startup error. |
| `EOT_CORPUS_DIR` | — | Root of the private immutable corpus store (kept outside git). |
| `EOT_SESSION_ID` | — | Pseudonymous id restricted to `[A-Za-z0-9_-]+`. |
| `EOT_CONSENT` | — | Must be `granted` (or `yes`/`1`) when recording. |
| `EOT_PARTICIPANT_ID`, `EOT_CONSENT_BASIS` | — | Pseudonymous participant/group and consent provenance. |
| `EOT_SPLIT` | — | `calibration` \| `validation` \| `test`; frozen by session group. |
| `EOT_LANGUAGE` | — | `es` \| `en` \| `mixed`. |
| `EOT_PROFILE` | — | `command` \| `conversation`. |
| `EOT_MIC_CONDITION` | — | Microphone/noise condition label. |
| `EOT_RECORDING_MAX_MINUTES` | `10` | Bounded capture length; overflow invalidates the session. |
| `EOT_TRACE_PATH` | _(derived)_ | JSONL trace sink. When recording is enabled it defaults to `<EOT_CORPUS_DIR>/traces/<EOT_SESSION_ID>.jsonl`; set explicitly for manual runs. |
| `EOT_SHADOW_ENABLED` | `0` | Diagnostics-only `p_turn_complete` JSONL observations. Never emits `SpeechEvent` or changes turn policy. |
| `EOT_SHADOW_PATH` | — | JSONL sink; required when shadow is enabled. |
| `EOT_MODEL_PATH` | — | Pinned Smart Turn v3 CPU ONNX artifact; only read when shadow is enabled and the `eot-smart-turn` feature is built. |
| `EOT_MODEL_SHA256` | — | Required pinned artifact hash. |
| `EOT_SHADOW_CADENCE_MS` | `100` | Shadow scoring cadence during a pause. |
| `EOT_SHADOW_CONTEXT_MS` | `8000` | Shadow causal context bound. |
| `EOT_SHADOW_QUEUE` | `16` | Bounded shadow job queue; overflow is a diagnostic gap, never a block. |

See [eot-evaluation.md](eot-evaluation.md).

| `LLM_URL` | `http://127.0.0.1:8000` | LLM server URL (mlx-lm default; oMLX is 8001) |
| `LLM_API_KEY` | _(empty)_ | Bearer token sent as `Authorization: Bearer <key>`; leave unset for local servers with no auth. Settings can write it to TOML, but never returns it in snapshots; an env override remains read-only. |
| `LLM_MODEL` | `qwen3.8-27b` | Model name sent in the `model` field of API requests. |
| `LLM_MAX_TOKENS` | `400` | Max tokens per response |
| `LLM_TEMPERATURE` | `1.0` | Sampling temperature (NVIDIA generation_config spec for qwen3.8-flash-next) |
| `LLM_TOP_P` | `0.95` | Sampling top-p (nucleus sampling threshold) |
| `LLM_TOP_K` | `20` | Sampling top-k (only the K most likely tokens are considered) |
| `LLM_MIN_P` | `0` | Sampling min-p (reject tokens with probability < min_p × top-token probability) |
| `LLM_PRESENCE_PENALTY` | `0` | Presence penalty (discourages repeating tokens already present in the output). High values (>1.0) trigger premature EOS / truncated generations on NVFP4 checkpoints. |
| `LLM_REPETITION_PENALTY` | `1.0` | Repetition penalty (1.0 = disabled; >1.0 penalizes repeated tokens) |
| `LLM_THINKING` | `false` | Enable Qwen3 thinking mode (`true` sends `chat_template_kwargs: {"enable_thinking": true}` and strips `think` blocks) |
| `LLM_THINKING_STYLE` | `auto` | Wire shape for the thinking flag: `auto` (name heuristic) \| `kwargs` (`chat_template_kwargs`, vLLM/SGLang/llama.cpp) \| `effort` (`reasoning_effort`, o-series/gpt-5) \| `ollama` (`think: true\|false`) \| `none` (server decides; inline thinking stripped from content) |
| `LLM_THINKING_WITH_TOOLS` | `false` | Send the thinking flag alongside `tools` on voice requests. Set `true` on backends verified to accept `chat_template_kwargs`+tools (SGLang/vLLM reasoning-parser) when you need to force thinking OFF on a thinking-by-default server. Keep `false` on mlx-community quantizations (Jinja conflict). |
| `LLM_SYSTEM_PROMPT` | — | System prompt text |
| `LLM_CONTEXT_TOKENS` | `8192` | Context window size |
| `LLM_CONSOLIDATION_THRESHOLD_PCT` | `80` | % threshold for consolidation |
| `LLM_SUMMARY_KEEP_TURNS` | `6` | Recent turns to keep after consolidation |
| `TTS_PROVIDER` | `kokoro` | TTS backend: `kokoro` (default, ONNX, cross-platform), `avspeech` (macOS AVSpeechSynthesizer) or `openai` (any OpenAI-compatible `POST /v1/audio/speech` service — vLLM-Omni/Qwen3-TTS or NeMo-Speech.cpp/MagpieTTS; requires `--features openai-tts`) |
| `AVSPEECH_VOICE` | `""` | macOS AVSpeech voice name. Empty string = auto-select first available system voice. At runtime, `avspeech.rs` picks the first voice on the system when this is empty or whitespace-only. |
| `AVSPEECH_RATE` | `0.55` | Speech rate (0.0–1.0) |
| `OPENAI_TTS_URL` | `http://localhost:8025` | Base URL of the OpenAI-compatible speech service (`TTS_PROVIDER=openai`) |
| `OPENAI_TTS_VOICE` | `vivian` | Voice name; list with `--list-voices` (Qwen3-TTS presets, or a MagpieTTS speaker such as `John`/`Sofia`). `default` selects the service's configured speaker |
| `OPENAI_TTS_LANGUAGE` | `auto` | Language hint; `auto` is sent as `"Auto"` so the model adapts per utterance (ES/EN code-switching). **MagpieTTS does not accept `Auto`** — set a real code (e.g. `en-US`, `es-ES`) or the request returns 400 |
| `OPENAI_TTS_INSTRUCTIONS` | _(empty)_ | Optional natural-language style/emotion instruction applied to every request (not supported by MagpieTTS; ignored) |
| `OPENAI_TTS_SPEED` | `0.0` | Speech speed; `0` omits the field (service default). MagpieTTS accepts only `1.0`, so leave at the default |
| `OPENAI_TTS_SAMPLE_RATE` | `24000` | PCM output rate (Hz) requested from the service and reported to the pipeline. Set `22050` for MagpieTTS/NanoCodec (NeMo-Speech.cpp); `0` omits the field and assumes the 24000 default |
| `OPENAI_TTS_WARMUP` | `false` | Warm up the service at startup (the first request after a vLLM-Omni container start takes ~90 s; not needed for NeMo-Speech.cpp, which warms itself) |
| `OPENAI_TTS_TIMEOUT_MS` | `120000` | Per-request HTTP timeout; must cover the ~90 s warmup |

> **Qwen3-TTS checkpoint limitation (issue #16):** the service currently runs
> the *CustomVoice* checkpoint, which supports preset voices + `instructions`.
> Voice cloning (`task_type=Base`) and VoiceDesign require separate checkpoints
> and are not supported by this integration yet — see
> [`doc/tts-openai.md`](tts-openai.md).

> **NVIDIA NeMo-Speech.cpp / MagpieTTS (issue #20):** the same `openai` provider
> drives a `nemo-speech serve` container. Differences to configure:
> `OPENAI_TTS_SAMPLE_RATE=22050` (NanoCodec rate — otherwise audio plays ~9%
> fast), `OPENAI_TTS_LANGUAGE` as a real code (`en-US`) since `Auto` is rejected,
> and a real speaker name from `GET /v1/models` (`John`, `Sofia`, `Aria`,
> `Jason`, `Leo`) or `default`. Voice discovery falls back to `GET /v1/models`
> when `/v1/audio/voices` is absent; responses are buffered (no true streaming),
> and `instructions`/`speed` are ignored.
| `TAVILY_API_KEY` | — | Tavily Search API key. Preferred `quick_search` backend when set (wins over Brave/SearXNG) |
| `TAVILY_MAX_TOKENS` | `512` | Tokens for Tavily's AI-generated answer (0 = raw results only) |
| `EXA_API_KEY` | — | Exa API key. Used by `quick_search` only when `TAVILY_API_KEY` is not set |
| `BRAVE_PUBLIC_SEARCH` | `true` | Free keyless Brave scraper fallback for `quick_search`. Native keys / SearXNG take priority over it |
| `SEARXNG_URL` | — | SearXNG base URL (enables web_search) |
| `SEARXNG_SECRET` | — | SearXNG bearer token |
| `SPEAKER_ENABLED` | `true` | Enable/disable speaker verification at runtime (`0`/`false` = disabled, `1`/`true` = enabled). When disabled, the speaker model is not loaded and the associated 50-200ms latency per utterance is avoided. |
| `WS_PORT` | `9090` | WebSocket server port for remote audio (`--features remote`). Companion mic/TTS path. |
| `CONTROL_PORT` | — (optional) | HTTP/SSE Control API port (`--features control`). Recommended **9001** for iOS companion dual-channel. Binds `0.0.0.0` by default. See [`IOS_COMPANION.md`](IOS_COMPANION.md). |
| `CONTROL_HOST` | `0.0.0.0` | Control API bind address. The desktop shell sets `127.0.0.1` for packaged installs; headless/companion defaults are unchanged. |
| `SENESCHAL_DEFER_STARTUP_GREETING` | `false` | Desktop onboarding only (#36): suppress the startup and device-connected greeting until the final restart. Normal TUI/headless runs are unaffected. |
| `S_DREAM_INTERVAL_SECS` | `3600` | Seconds between consolidation cycles (0 = disabled) |
| `S_DREAM_ON_IDLE` | `1` | Trigger consolidation when user is idle (1 = true) |
| `S_DREAM_IDLE_THRESHOLD_SECS` | `600` | Idle seconds before consolidation triggers |
| `S_DREAM_SCHEDULED_HOUR` | `3` | Scheduled daily hour (0-23); set empty to disable |
| `S_DREAM_L2_MIN_MESSAGES` | `50` | Min L2 messages before consolidation triggers |
| `S_DREAM_JSONL_DIR` | `data/{env}/archives` | Directory for archived JSONL consolidation files (default: data/{env}/archives) |
| `MCPS` | — | Comma-separated list of MCP server names. Each name is resolved via `MCP_<NAME>_COMMAND` or `MCP_<NAME>_URL`. Example: `MCPS=apple,filesystem` |
| `MCP_<NAME>_URL` | — | **HTTP transport**: base URL for an MCP Streamable HTTP server. Takes priority over `MCP_<NAME>_COMMAND` when both are set (a warning is logged). Example: `MCP_MY_TOOL_URL=http://localhost:8080/mcp` |
| `MCP_<NAME>_COMMAND` | — | **Stdio transport**: shell command to spawn the MCP server subprocess. Example: `MCP_APPLE_COMMAND=bunx apple-mcp@latest` |
| `MCP_<NAME>_TIMEOUT_SECS` | `30` | Hard timeout in seconds for each tool call. Works for both HTTP and stdio transports. Example: `MCP_APPLE_TIMEOUT_SECS=120` |
| `DEEP_WORKER_ENABLED` | `false` | Enable the native deep worker (issue #236). See [`deep-worker.md`](deep-worker.md). |
| `DEEP_WORKER_URL` | — (required when enabled) | Base URL of the worker's own OpenAI-compatible endpoint (e.g. vLLM on `:8006`). |
| `DEEP_WORKER_MODEL` | — (required when enabled) | Model name for the worker (a dense thinking-capable model). |
| `DEEP_WORKER_API_KEY` | _(empty)_ | Bearer token for the worker endpoint; empty = no auth. |
| `DEEP_WORKER_THINKING` | `true` | Send `chat_template_kwargs: {"enable_thinking": true}` on the worker's thinking-only calls. |
| `DEEP_WORKER_THINKING_MODE` | `external` | `external` (default; plan step without tools, then tool loop without thinking) or `inline` (kwargs alongside tools — requires vLLM `--enable-reasoning --reasoning-parser`). |
| `DEEP_WORKER_THINKING_STYLE` | `auto` | Same values as `LLM_THINKING_STYLE`; how the thinking flag is sent to the worker endpoint. |
| `DEEP_WORKER_MAX_TOKENS` | `2048` | Max tokens per worker response. |
| `DEEP_WORKER_SYSTEM_PROMPT` | — | The worker's own system prompt (independent from the voice prompt). |
| `DEEP_WORKER_TEMPERATURE` | `0.6` | Worker sampling temperature. |
| `DEEP_WORKER_TOP_P` | `0.95` | Worker sampling top-p. |
| `DEEP_WORKER_TOP_K` | `20` | Worker sampling top-k. |
| `DEEP_WORKER_MIN_P` | `0` | Worker sampling min-p. |
| `DEEP_WORKER_PRESENCE_PENALTY` | `0` | Worker presence penalty. |
| `DEEP_WORKER_REPETITION_PENALTY` | `1.05` | Worker repetition penalty. |
| `DEEP_WORKER_MAX_ITERATIONS` | `10` | Max tool-calling iterations of the worker loop (the last one forces a final answer without tools). |
| `DEEP_WORKER_TIMEOUT_MS` | `300000` | Hard timeout for a whole worker task. |
| `DEEP_WORKER_VISION_ENABLED` | `false` | Route vision (EYES + take_screenshot) to the worker endpoint instead of the voice LLM. Requires a multimodal worker model. |

**Mixed stdio + HTTP example**: `MCPS=local,remote` with `MCP_LOCAL_COMMAND=bunx my-local-mcp` and `MCP_REMOTE_URL=http://remote:8080/mcp` spawns a local subprocess for `local` and connects via HTTP for `remote`.

**Precedence**: If both `MCP_<NAME>_URL` and `MCP_<NAME>_COMMAND` are set for the same server, the URL variant is used and a warning is emitted. The `MCP_<NAME>_TIMEOUT_SECS` value applies regardless of transport type.

## Visible Agent Mode (PTY-based)

When `mode = "visible"` (in agent configuration), the agent is launched inside a
pseudo-terminal (PTY) instead of a stdin/stdout pipe. The PTY provides a full
terminal experience for the agent, and all I/O is duplicated to a log file at
`{session_dir}/{session_id}.log`. A macOS Terminal window is automatically opened
showing the log in real time via `tail -f`.

Configuration example (TOML):
```toml
[[agents]]
name = "hermes"
mode = "visible"
# CLI command to invoke the agent in the PTY
command = "hermes chat"
when_to_use = "For complex multi-step tasks that require extended reasoning."
prompt = "Eres el agente externo Hermes."
description = "Delegates complex research and multi-step tasks to Hermes."
task_description = "The research task or action to perform"
```

Env var equivalents:
```bash
AGENTS=hermes
AGENT_HERMES_MODE=visible
AGENT_HERMES_COMMAND="hermes chat"
```

## Herdr Agent Mode (pane-backed)

When `mode = "herdr"`, Seneschal drives a persistent agent TUI running in a
Herdr pane. It uses the `herdr` CLI (`agent prompt --wait`, `agent read`,
`agent get`, `agent send-keys`) and reuses the existing `run_agent` /
`ProactiveEvent::AgentResult` pipeline.

**Requirement:** Seneschal must run inside a Herdr-managed pane
(`HERDR_ENV=1`). Set `HERDR_BIN` to override the `herdr` binary path.

For this spike, existing agent fields are reused:

- `name` — Herdr agent name (sanitized to `[a-z][a-z0-9_-]{0,31}`).
- `command` — launch command; its first token is passed as `--kind`.
- `remote_dir` — working directory for the pane.
- `prompt` — ignored for Herdr sessions (the TUI owns its system prompt).

TOML example:
```toml
[[agents]]
name = "pi"
mode = "herdr"
command = "pi"
remote_dir = "/home/me/projects/example"
when_to_use = "Coding and repository work in the current workspace."
```

Env var equivalent:
```bash
AGENTS=pi
AGENT_PI_MODE=herdr
AGENT_PI_COMMAND=pi
AGENT_PI_REMOTE_DIR=/home/me/projects/example
```

Inline commands supported by the Herdr tool: `launch`/`open` (create or attach
the pane without sending a task), `status` (Herdr lifecycle state) and
`cancel` (`ctrl+c`). Approvals are surfaced as a blocked result; for this spike
the user answers them in the pi pane.

## TOML Config (preferred)

MCP servers can also be defined via the `[[mcp_servers]]` TOML array in your config
file (`seneschal.{pro,dev}.toml`). This is the preferred configuration method for
most use cases — no need for env vars beyond `SENECHAL_ENV`.

```toml
[[mcp_servers]]
name = "apple"
command = "bunx apple-mcp@latest"
tool_timeout_secs = 30
```

**Precedence** (first match wins):
1. `MCPS` env var → multi-MCP format (each server resolved via `MCP_<NAME>_*`)
2. `MCP_COMMAND` env var → legacy single-server format
3. `[[mcp_servers]]` TOML array
4. No MCP servers configured (empty registry)