# Environment Variables

> **Single source of truth**: the canonical defaults are defined in `seneschal.default.toml`
> (embedded into the binary at compile time) and in `src/config.rs::SeneschalConfig` (serde `Default` trait).
> Where this document or `readme.md` disagrees, trust `seneschal.default.toml`.

Read from `.env` (dotenvy loads automatically):

| Variable | Default | Description |
|----------|---------|-------------|
| `SENECHAL_ENV` | `pro` | Environment: pro (default) or dev. Selects seneschal.{env}.toml and data/{env}/ paths. |
| `SENECHAL_SESSION_DIR` | `/tmp/seneschal_sessions` | Directory for visible agent session log files. Each visible PTY session writes its output to `{session_dir}/{session_id}.log`. |
| `VISIBLE_AGENT_ENABLED` | `false` | When `1` or `true`, enables visible agent mode (`mode = "visible"` in agent config). Visible agents launch in a PTY with a Terminal window for real-time monitoring. |
| `AUDIO_SAMPLE_RATE` | `16000` | Audio sample rate |
| `AUDIO_CHANNELS` | `1` | Audio channels |
| `AUDIO_INPUT_DEVICE` | _(default)_ | Microphone device name. Case-insensitive **partial** match against the CPAL device name; append `#N` to pick the Nth match. Without `#N`, a candidate that supports a **16 kHz mono** config is preferred (the Bluetooth HFP microphone, or an ALSA plugin exposing a 16 kHz PipeWire source); if none supports it, the first working device's default config is used and a warning is logged (capture is then stream-resampled). Run `--list-devices` or `LIST_AUDIO_DEVICES=1` to see names. **Linux/ALSA:** use the CPAL name (e.g. `USB Audio`), which can differ from the OS "friendly" name (the product name lives only in `/proc/asound/cards`). |
| `AUDIO_OUTPUT_DEVICE` | _(default)_ | Speaker device name (same matching rules as `AUDIO_INPUT_DEVICE`). |
| `AUDIO_OUTPUT_VOLUME` | `1.0` | Master TTS/filler playback volume (`0.0`–`1.0`). Settings can hot-apply this value without a restart. |
| `LIST_AUDIO_DEVICES` | `false` | When `1`, print available input **and** output devices and exit (also `--list-devices`). |
| `DEVICE_CONTROLS_ENABLED` | `true` | Linux evdev monitor for standard HID/AVRCP audio-control buttons (mute, play/pause, next/previous, volume). Restart-tier, non-secret; exposed in Settings as `audio.device_controls_enabled`. See `--list-device-controls` and `doc/user/voice-and-audio.md`. |
| `DEVICE_CONTROLS_DEVICE_FILTER` | _(empty)_ | Comma-separated substrings matched against evdev name/phys/vendor:product to replace the automatic audio HID/AVRCP detection. ≤512 chars, no control characters. Restart-tier, non-secret. |
| `DEVICE_CONTROLS_BINDINGS` | _(empty)_ | Semicolon-separated `button=action` map overriding `device_controls_bindings` (e.g. `mic_mute=toggle_input_mute; play_pause=interrupt`). Actions are a closed bounded set (`none`, `toggle_input_mute`, `toggle_tts_mute`, `interrupt`, `set_mode_active`, `set_mode_ambient`, `toggle_mode`, `notify_agent[: message]`). Restart-tier, non-secret; not editable from Settings in this phase. |
| `SENECHAL_LANGUAGE` | `en` | Language (`en` or `es`) |
| `STT_PROVIDER` | `whisper` | Runtime backend: `nemotron` (queue-backed Nemotron REST in `crates/asr`) or a legacy `seneschal-core` provider (`whisper`, `parakeet`, `speech`, `openai`). Unknown names are a startup error. |
| `WHISPER_MODEL` | `models/ggml-large-v3-turbo.bin` | Whisper GGML model path |
| `VAD_SILENCE_MS` | `600` | Trailing silence that closes a segment. Keeps short intra-phrase pauses inside one ASR segment; for Nemotron the effective local close is `max(800, VAD_SILENCE_MS + 300)`; there is no server endpointing or commit. |
| `VAD_START_THRESHOLD` | `0.65` | Speech probability to start a segment (silence → speech), including the local `SpeechStart`/barge-in onset. |
| `VAD_END_THRESHOLD` | `0.45` | Speech probability floor to keep a segment open. |
| `VAD_CONFIRM_PROBES` | `2` | Speech-like probes required before the VAD *confirms* a segment (N decisions within a sliding N+1 window, so one natural inter-word gap is tolerated). The onset probe must reach `VAD_START_THRESHOLD`; continuation probes count at/above `VAD_END_THRESHOLD` (hysteresis), so a real phrase that dips to ~0.6 is not aborted. `SpeechStart` still fires on the first speech probe; an unconfirmed blip ends with `SpeechAborted`. |
| `VAD_PROBE_MS` | `200` | VAD probe window. 100 ms windows make Silero's probability oscillate (calibration audit `vad_probe_calibration`); keep 200 ms unless measuring. Note: each Silero probe below peak 0.1 is independently normalized toward 0.5 (up to ×500) before the VAD model. That gain is not a microphone-level measurement; the logged end-of-segment warning only appears when all speech-like probes needed boost. |
| `VAD_PREROLL_MS` | `300` | Real-audio pre-roll prepended to confirmed segments: preserves the utterance onset the VAD threshold crossed late. |
| `VAD_POST_ROLL_MS` | `200` | Grace after the silence timeout for the legacy providers; the Nemotron runtime uses one close point (`hold_ms`) without a second detector. |
| `STT_LIVE_ENABLED` | `1` | Live transcription while the user speaks for legacy local providers (Parakeet/Whisper): periodic snapshot decodes and partial events. For `nemotron` the authoritative REST final still drives turns; live partials come from `STT_REALTIME_PARTIALS` instead. |
| `STT_LIVE_INTERVAL_MS` | `300` | Minimum new speech audio (ms) between legacy partial decodes (the 200–300 ms streaming cadence recommended for interactive voice agents). |
| `STT_LIVE_WINDOW_MS` | `15000` | Cap on the audio length per legacy partial decode. |
| `STT_REALTIME_PARTIALS` | `true` | Best-effort realtime WebSocket partials from `nemotron-asr` (`{STT_URL}/v1/audio/transcriptions/realtime`). The one-shot REST final remains authoritative. A server that answers `streaming_unsupported` (e.g. SALM) disables the side channel and continues with finals only; connection failure is retried every 500 ms. Restart-tier, non-secret. |
| `STT_UPLOAD_MAX_TAIL_MS` | _(full)_ | Optional cap on trailing silence kept in a Nemotron REST upload. `full`/unset sends the complete segment; an integer caps only the uploaded tail. `UtteranceReady`, EOT and speaker verification keep the original PCM. Restart-tier, non-secret. |
| `TURN_POLICY` | `legacy` | Logical turn policy: `legacy` (one acoustic segment = one turn), `command` (short manual profile), `conversation` (thinking pauses), `dictation` (long monologue pauses). No automatic command classification by keywords. |
| `TURN_COMMIT_GRACE_MS` | `2000` | Total commit budget anchored at the estimated real speech end (so VAD close, post-roll and ASR latency already consume ~0.9 s). Used for high/no-EOT finals at or above `TURN_EOT_P_HIGH`. A lexically matching live partial never shortens it. Intermediate EOT withholds until halfway to max hold. `command` clamps this to 300 ms. |
| `TURN_MAX_HOLD_MS` | `3500` | Maximum wait (from speech end) for low-EOT finals before commit. `command` clamps this to 1500 ms; `dictation` raises it to at least 4000 ms. |
| `TURN_EXPLICIT_WAIT_MS` | `12000` | Deprecated/compatibility only. Explicit requests (`déjame pensar`, `espera un momento`) now hold silently with no timer and no provisional answer. |
| `TURN_EOT_P_HIGH` | `0.70` | EOT probability at/above which the final is high-confidence (uses the normal `TURN_COMMIT_GRACE_MS`; never dispatches immediately) |
| `TURN_EOT_P_LOW` | `0.35` | EOT probability at/below which the final waits to `TURN_MAX_HOLD_MS` from speech end. |
| `SPECULATION_ENABLED` | `true` | Private speculative preparation of the LLM response and first TTS clause while the user finishes a turn. Never played, displayed, persisted or sent to tools until the authoritative final matches the speculative prompt lexically (case/punctuation/whitespace ignored). Restart-tier, non-secret. |
| `SPECULATION_MIN_WORDS` | `2` | Minimum stable partial words required before a speculation cue is emitted. Must be ≥1. |
| `SPECULATION_STALL_MS` | `450` | Partial-stability pause before speculation starts on a live partial (inside the published 200–500 ms endpointing budget). At acoustic close, speculation starts immediately when a stable prefix exists. |
| `SPECULATION_TIMEOUT_MS` | `3000` | Wall-clock budget for one private speculative LLM request; unfinished work is discarded. |
| `SPECULATION_PRE_SYNTH` | `true` | Pre-synthesize the first TTS clause of a candidate speculative answer into a bounded private PCM cache; `tts_task` consumes it only for the exact matching clause. |
| `EOT_MODEL_PATH` | _(unset)_ | Optional pinned Smart Turn v3.2 ONNX artifact. The installer leaves it uncommented/disabled unless `SENESCHAL_ENABLE_EOT=1`; source builds without it stay on the timing-only/legacy path. Requires the `eot-smart-turn` build feature plus `EOT_ACTIVATION_ENABLED=1`. Restart-tier, non-secret. |
| `EOT_MODEL_SHA256` | _(unset)_ | Lower-case hex SHA-256 of the pinned artifact. Verified at startup; a mismatch disables the scorer and logs a warning. Required together with `EOT_MODEL_PATH`. Restart-tier, non-secret. |
| `EOT_ACTIVATION_ENABLED` | `false` | Explicit activation gate for probability-driven audio EOT scoring. Even with model path/SHA configured, the scorer is not loaded unless this is true; activation requires a published real-corpus golden report passing the agreed budgets. Enable only after human approval; disabling restores timing-only/legacy behavior. Restart-tier, non-secret, schema boolean. |
| `TURN_BACKCHANNEL_MS` | `0` | Deprecated: listener signals are disabled and ignored by the controller. |
| `BACKCHANNEL_ENABLED` | `false` | Deprecated: `Mmm.` and re-engage prompts are not played. |
| `BACKCHANNEL_PHRASE` | `Mmm.` | Legacy compatibility value; unused by the controller. |
| `TURN_REENGAGE_ENABLED` | `false` | Deprecated: no `¿Quieres continuar?` prompt or extra hold. |
| `TURN_REENGAGE_HOLD_MS` | `5000` | Legacy compatibility value; unused by the controller. |
| `REENGAGE_PHRASE` | `¿Quieres continuar?` | Legacy compatibility value; unused by the controller. |
| `INTERRUPTION_MODE` | `vad` | `vad` cancels on every acoustic onset; `adaptive` ducks playback immediately and uses live partials (Parakeet, or Nemotron realtime partials when enabled) to cancel on real content. Neutral fillers (`mmm`, `mhm`, `ajá`) keep the assistant ducked; explicit stop words or three or more words cancel on a partial, while one- or two-word fragments wait for the final confirmation. An empty/noise final restores playback. Without any partials, the decision happens at the final. |
| `INTERRUPTION_MIN_MS` | `600` | Deprecated: no timeout-based cancellation. |
| `TURN_ADAPTIVE_ENABLED` | `false` | Deprecated: in-session pause EMA is disabled. |
| `TURN_ADAPTIVE_ALPHA` | `0.3` | Legacy compatibility value; unused. |
| `TURN_ADAPTIVE_MARGIN_MS` | `200` | Legacy compatibility value; unused. |
| `TURN_OVERLAP_ASR_GRACE` | `false` | Deprecated: speech-end anchoring is always in effect; value is ignored. |
| `VAD_MODEL` | `models/ggml-silero-v5.1.2.bin` (repo `.env`) | Silero VAD model (`.bin`) loaded once on CPU. Missing/unloadable logs a warning and selects the explicit amplitude fallback (`STT_ONSET_PEAK`). |
| `SENESCHAL_MODELS_DIR` | `~/.local/share/seneschal/models` (Linux) / `~/Library/Application Support/Seneschal/models` (macOS) | Root for app-managed model downloads (desktop model manager, issue #35). Legacy `models/` dirs are detected but never moved. |
| `SENESCHAL_SKILLS_DIR` | app data `skills/` | Root for native `SKILL.md` skills. Pending writes and audit live under `.management/`. |
| `SENECHAL_PLUGINS_DIR` | `<config dir>/plugins` | Destination for feature packs created by `plugin_manage`. Existing `plugins` paths are unchanged. |
| `SENECHAL_PLUGIN_PERMISSIONS` | _(empty)_ | Comma-separated permissions granted to plugins (`requires_permissions`). A plugin with a missing permission is rejected. |
| `SENECHAL_ALLOW_PROMPT_REPLACE` | `0` | Set to `1`/`true` to allow plugins whose `prompt.mode = "replace"` replaces the base prompt. |
| `GPU_AUTO` | `1` | Auto-assign the local ONNX models (Silero VAD, Parakeet, Kokoro TTS) round-robin over the GPUs with the most free VRAM (CUDA builds, issue #14). `0` = manual only. |
| `VAD_GPU` | — | Pin Silero VAD to a GPU index (`0`, `1`, ...) or `cpu`. Wins over `GPU_AUTO`. |
| `PARAKEET_GPU` | — | Pin the Parakeet ONNX encoder/decoder to a GPU index or `cpu`. |
| `TTS_GPU` | — | Pin Kokoro ONNX to a GPU index or `cpu`. |
| `PARAKEET_MODEL_DIR` | — | Required when `STT_PROVIDER=parakeet`. Download ONNX from: https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx |
| `STT_URL` | `http://localhost:8026` | Base URL of the `nemotron-asr` service. The runtime segments locally, then sends `POST {STT_URL}/v1/audio/transcriptions` once per utterance. |
| `STT_API_KEY` | _(empty)_ | Bearer token sent as `Authorization: Bearer <key>` to the remote STT service. Empty = no auth header. |
| `STT_MODEL` | `nemotron-3.5` | Model id from the service's `GET /v1/models`. |
| `STT_TIMEOUT_MS` | `15000` | HTTP timeout for startup verification and each per-utterance transcription request. The worker retries transient failures twice. |
| `STT_ONSET_PEAK` | `0.02` | **Explicit fallback only** (`VAD_MODEL` missing/unloadable): peak amplitude that starts an utterance while idle. Production uses `VAD_START_THRESHOLD`; the provider warns whenever it falls back. |
| `STT_ONSET_END_PEAK` | `0.01` | Amplitude fallback only: peak that keeps an open utterance alive (hysteresis). Clamped to `STT_ONSET_PEAK`. |
| `STT_NORMALIZE_INPUT` | `1` | Peak-normalize quiet utterances before uploading them. The VAD already boosts its own probe; without this the recognizer receives the raw signal, and a capture 20–40 dB below full scale loses words. Set `0` to upload untouched audio. |
| `STT_NORMALIZE_TARGET_PEAK` | `0.5` | Peak the upload is scaled to when normalization applies (`0.01`–`1.0`). |
| `STT_NORMALIZE_BELOW` | `0.1` | Utterances whose peak is already at/above this value are uploaded untouched. |
| `STT_NORMALIZE_MAX_GAIN` | `500` | Cap on the normalization gain (a near-silent utterance stays quiet instead of amplifying the noise floor). |
| `STT_LEADING_SILENCE_MS` | `200` | Digital silence prepended to every upload. An abrupt speech onset leaves the recognizer without boundary context and garbles/drops the first word; 100–300 ms is the useful range (clamped to 2000). |
| `STT_DUMP_DIR` | _(empty)_ | Optional directory: write the exact WAV uploaded to the STT service (`stt-<timestamp>-<seq>.wav`). Useful to reproduce a misrecognition offline. Empty disables dumping. |
| `STT_EMPTY_DUMP_DIR` | `<tmp>/seneschal-stt-empty` | When the service returns an empty transcript, the exact upload is saved here automatically (unless `STT_DUMP_DIR` already saves every upload). The warning in the `asr` log names the file. |

### EOT corpus capture (issue #42)

Only the passive capture tap remains wired to the runtime. The old
transport-specific shadow observations and provider traces were retired with
the persistent WebSocket provider; `crates/seneschal-eot` remains as a library
and offline evaluation harness.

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

See [eot-evaluation.md](eot-evaluation.md) and
[voice-quality-evaluation.md](voice-quality-evaluation.md). CI evaluation uses
`GOLDEN_CORPUS_DIR`, `EOT_CORPUS_DIR`, `EOT_MODEL_PATH`, `EOT_MODEL_SHA256` and
`REQUIRE_REAL_EVAL=1` only in nightly/release jobs; never commit real audio.

| `PUBLIC_GOLDEN_DIR` | — | Optional `scripts/eval-voice-quality.sh` stage: validates and reports a materialized/snapshot public FLEURS CC BY 4.0 golden corpus (no `--require-real`, no fabricated hypotheses). Fetch with `make fetch-public-golden`; see [third-party-corpus-attribution.md](third-party-corpus-attribution.md). |

### Voice session capture (local diagnostics)

Opt-in and default-off. Set `VOICE_CAPTURE_DIR` to a local directory to write
one `session-YYYYMMDD-HHMMSS/` folder per start with `mic.wav` (exact 16 kHz
mono PCM consumed by STT), `agent.wav` (actual local speaker callback,
post-volume/ducking, downmixed/resampled and wall-clock aligned), `events.jsonl`
(STT raw partials/finals/aborts plus state and response events with `t_ms`) and
`manifest.json` (duration, validity, dropped-message count). No network upload;
bounded by `VOICE_CAPTURE_MAX_MINUTES` (default 10, max 60). Queue sends are
non-blocking so disk I/O never stalls the microphone or playback callbacks.
`seneschal_help` capabilities reports whether capture is active.

| Variable | Default | Meaning |
|---|---|---|
| `VOICE_CAPTURE_DIR` | _(empty)_ | Local directory for per-session diagnostic folders. Empty/unset disables; setting it is the explicit opt-in. |
| `VOICE_CAPTURE_MAX_MINUTES` | `10` | Bounded capture duration per start; clamped to 1–60 minutes. Restart-only. |

| `LLM_URL` | `http://127.0.0.1:8000` | LLM server URL (mlx-lm default; oMLX is 8001) |
| `LLM_API_KEY` | _(empty)_ | Bearer token sent as `Authorization: Bearer <key>`; leave unset for local servers with no auth. Settings can write it to TOML, but never returns it in snapshots; an env override remains read-only. |
| `LLM_MODEL` | `qwen3.8-27b` | Model name sent in the `model` field of API requests. |
| `LLM_MAX_TOKENS` | `400` | Max tokens per voice response |
| `LLM_EXTRACTION_MAX_TOKENS` | `2048` | Max output tokens for background JSON extractions (profile facts, memories) |
| `LLM_TEMPERATURE` | `1.0` | Sampling temperature (NVIDIA generation_config spec for qwen3.8-flash-next) |
| `LLM_TOP_P` | `0.95` | Sampling top-p (nucleus sampling threshold) |
| `LLM_TOP_K` | `20` | Sampling top-k (only the K most likely tokens are considered) |
| `LLM_MIN_P` | `0` | Sampling min-p (reject tokens with probability < min_p × top-token probability) |
| `LLM_PRESENCE_PENALTY` | `0` | Presence penalty (discourages repeating tokens already present in the output). High values (>1.0) trigger premature EOS / truncated generations on NVFP4 checkpoints. |
| `LLM_REPETITION_PENALTY` | `1.0` | Repetition penalty (1.0 = disabled; >1.0 penalizes repeated tokens) |
| `LLM_THINKING` | `false` | Enable Qwen3 thinking mode (`true` sends `chat_template_kwargs: {"enable_thinking": true}` and strips `think` blocks) |
| `LLM_THINKING_STYLE` | `auto` | Wire shape for the thinking flag: `auto` (name heuristic) \| `kwargs` (`chat_template_kwargs`, vLLM/SGLang/llama.cpp) \| `effort` (`reasoning_effort`, o-series/gpt-5) \| `ollama` (`think: true\|false`) \| `none` (server decides; inline thinking stripped from content) |
| `LLM_THINKING_WITH_TOOLS` | `false` | Send the thinking flag alongside `tools` on voice requests. Set `true` on backends verified to accept `chat_template_kwargs`+tools (SGLang/vLLM reasoning-parser) when you need to force thinking OFF on a thinking-by-default server. Keep `false` on mlx-community quantizations (Jinja conflict). |
| `LLM_SYSTEM_PROMPT` | — | Legacy fallback for the system prompt. The base prompt is loaded from `SENESCHAL.md` in the working directory, falling back to the config file's directory |
| `LLM_CONTEXT_TOKENS` | `8192` | Context window size |
| `LLM_CONSOLIDATION_THRESHOLD_PCT` | `80` | % threshold for consolidation |
| `MEMORY_BUDGET_PCT` | `20` | % of `LLM_CONTEXT_TOKENS` reserved for `[USER PROFILE]` + `[MEMORIES]`. `0` disables the L1 saturation check. |
| `LLM_SUMMARY_KEEP_TURNS` | `6` | Recent turns to keep after consolidation |
| `TTS_PROVIDER` | `kokoro` | TTS backend: `phonon` (local Phonon 40m CPU runtime; installer Linux default; `--features phonon`), `kokoro` (ONNX fallback), `avspeech` (macOS AVSpeechSynthesizer) or `openai` (any OpenAI-compatible `POST /v1/audio/speech` service — vLLM-Omni/Qwen3-TTS or NeMo-Speech.cpp/MagpieTTS; requires `--features openai-tts`) |
| `PHONON_MODEL_DIR` | `models/phonon-40m-es` | Local Phonon checkpoint (`config.json`, `tokenizer.json`, `model.q8.gguf`, `default-voice.safetensors`). The runtime never downloads. |
| `PHONON_VOICE_CATALOG` | _(empty)_ | Optional `voices.jsonl`. Rows whose files are missing are ignored; empty uses only checkpoint voices. |
| `PHONON_LANGUAGE` | `es` | Text-normalization language. Must be supported by the checkpoint: `es` for 40m-es; `en/fr/de/es/pt` for multilingual. |
| `PHONON_VOICE` | `default` | Phonon voice name; hot-swappable. Installer sets `Iker`. List with `--list-voices`. |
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
| `AMBIENT_CLEAR_SECS` | `300` | Seconds of inactivity in Active mode before auto-switching to Ambient. `0` disables the inactivity transition; `SPEAKER_AMBIENT_TRIGGER` and explicit mode changes still apply. |
| `SPEAKER_AMBIENT_TRIGGER` | `3` | Consecutive non-main-speaker segments before auto-switching Active → Ambient (only with speaker verification enabled). |
| `WS_PORT` | — (disabled) | WebSocket server port for remote audio (`--features remote`). Requires `WS_ACCESS_TOKEN`. See [`IOS_COMPANION.md`](IOS_COMPANION.md). |
| `WS_HOST` | `127.0.0.1` | Remote WebSocket bind address. Use `0.0.0.0` only on a trusted LAN or behind a private tunnel. |
| `WS_ACCESS_TOKEN` | — (required when `WS_PORT` set) | Secret token for the WebSocket handshake (`Authorization: Bearer` or first `auth` message); at least 32 clean characters. Never accepted in query strings, never logged, never shown in Settings/`seneschal_help`. |
| `WS_ALLOWED_HOSTS` | — | Comma-separated extra `Host` values accepted by the remote WebSocket server (loopback and IP literals are allowed by default). |
| `WS_ALLOWED_ORIGINS` | — | Comma-separated extra `Origin` values accepted by the remote WebSocket server. |
| `WS_MAX_FRAME_BYTES` | `65536` | Maximum WebSocket frame size. |
| `WS_MAX_MESSAGE_BYTES` | `65536` | Maximum WebSocket message size. |
| `WS_PREAUTH_TIMEOUT_SECS` | `5` | Seconds an unauthenticated WebSocket client has to send `auth` before being disconnected. |
| `CONTROL_PORT` | — (optional) | HTTP/SSE Control API port (`--features control`). Recommended **9001** for iOS companion dual-channel. Requires `CONTROL_ACCESS_TOKEN`. See [`IOS_COMPANION.md`](IOS_COMPANION.md). |
| `CONTROL_HOST` | `127.0.0.1` | Control API bind address. Loopback by default; `0.0.0.0` is an explicit LAN choice. |
| `CONTROL_ACCESS_TOKEN` | — (required when `CONTROL_PORT` set) | Secret bearer token for every Control route; at least 32 clean characters. Send as `Authorization: Bearer`; never in query strings. Never logged or shown in Settings/`seneschal_help`. |
| `CONTROL_ALLOWED_HOSTS` | — | Comma-separated extra `Host` values accepted by Control. |
| `CONTROL_ALLOWED_ORIGINS` | — | Comma-separated extra `Origin` values accepted by Control. |
| `SENESCHAL_ACTION_APPROVAL_TIMEOUT_SECS` | `120` | Seconds a pending external-action confirmation (memory, Calendar/Reminders, Buzz, destructive actions) waits before it is denied by default. Integer clamped to 5–600; invalid values fall back to 120. Environment-only, restart-tier, non-secret; reported by `seneschal_help action=capabilities`. See [`design/60-action-permissions-and-review.md`](design/60-action-permissions-and-review.md). |
| `PRESENTATION_PORT` | — (optional) | Dedicated read-only Presentation Board HTTP/SSE port (issue #47; requires `--features control`). Independent from Control; unset = disabled. See [`design/47-presentation-board.md`](design/47-presentation-board.md). |
| `PRESENTATION_HOST` | `127.0.0.1` | Presentation Board bind address. Use `0.0.0.0` only on a trusted LAN or behind a private tunnel. |
| `PRESENTATION_ACCESS_TOKEN` | — (required when port set) | Secret login token for the Presentation Board; at least 32 characters. Never exposed in Settings, logs or `seneschal_help`. Rotate by changing the env/TOML and restarting. |
| `SENESCHAL_DEFER_STARTUP_GREETING` | `false` | Desktop onboarding only (#36): suppress the startup and device-connected greeting until the final restart. Normal TUI/headless runs are unaffected. |
| `SCHEDULER_ENABLED` | `true` | Enable the durable SQLite scheduler loop and voice tools (issue #58). Restart-tier, non-secret. |
| `SCHEDULER_POLL_MS` | `500` | Scheduler poll interval in milliseconds (50–60000). Restart-tier, non-secret. |
| `SCHEDULER_TIMEZONE` | `UTC` | Default IANA timezone for new scheduled jobs and quiet hours. Restart-tier, non-secret. |
| `SCHEDULER_QUIET_HOURS` | _(empty)_ | Optional DND window `HH:MM-HH:MM` in `SCHEDULER_TIMEZONE`; reminders/tasks defer to the window end, timers/alarms still fire. Restart-tier, non-secret. |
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
| `DEEP_WORKER_MAX_TOKENS` | `8192` | Max tokens per worker response. Leave headroom for thinking plus large tool arguments (for example `present_content` Markdown); a truncated tool call is discarded and retried once corrected. |
| `DEEP_WORKER_SYSTEM_PROMPT` | — | The worker's own system prompt (independent from the voice prompt). |
| `DEEP_WORKER_TEMPERATURE` | `0.6` | Worker sampling temperature. |
| `DEEP_WORKER_TOP_P` | `0.95` | Worker sampling top-p. |
| `DEEP_WORKER_TOP_K` | `20` | Worker sampling top-k. |
| `DEEP_WORKER_MIN_P` | `0` | Worker sampling min-p. |
| `DEEP_WORKER_PRESENCE_PENALTY` | `0` | Worker presence penalty. |
| `DEEP_WORKER_REPETITION_PENALTY` | `1.05` | Worker repetition penalty. |
| `DEEP_WORKER_MAX_ITERATIONS` | `10` | Max tool-calling iterations of the worker loop (the last one forces a final answer without tools). |
| `DEEP_WORKER_TIMEOUT_MS` | `300000` | Hard timeout for a whole worker task. |
| `DEEP_WORKER_VISION_ENABLED` | `false` | Route the EYES daemon to the worker endpoint instead of the voice LLM. Requires a multimodal worker model. `take_screenshot` is not part of the native concierge pool. |

### Buzz (Nostr NIP-29/NIP-42)

See [`doc/user/integrations.md`](user/integrations.md#buzz) for provisioning and security rules. All Buzz settings are **restart-tier**.

| Variable | Default | Description |
|---|---|---|
| `BUZZ_ENABLED` | `false` | Enable the Buzz bridge. Requires a relay URL, at least one channel, and a signing key. |
| `BUZZ_RELAY_URL` | _(empty)_ | Buzz relay WebSocket URL (`wss://`; loopback `ws://` or explicit insecure flag for development). |
| `BUZZ_PRIVATE_KEY_ENV` | `SENESCHAL_BUZZ_PRIVATE_KEY` | Name of the environment variable holding the agent's Nostr secret key (`nsec1...` or 64-char hex). `BUZZ_PRIVATE_KEY` is accepted as a fallback. The key is never written to TOML or exposed in logs/help. |
| `BUZZ_ALLOW_INSECURE_WS` | `false` | Allow non-loopback `ws://` relay URLs. Development only. |
| `BUZZ_ALLOWED_SENDERS` | _(empty)_ | Comma-separated pubkeys (hex or `npub1...`) allowed to direct the concierge from subscribed channels. Membership alone is not authority. Required for inbound. |
| `BUZZ_CHANNELS` | _(TOML list)_ | Comma-separated `alias=<uuid>:r|w|rw` channels. When set, replaces `[[buzz_channels]]` from TOML. |
| `BUZZ_CATCH_UP_MAX_AGE_SECS` | `900` | Maximum age of messages replayed after reconnect/restart; older backlog is skipped. Max `86400`. |
| `BUZZ_MAX_INBOUND_CONCURRENCY` | `1` | Concurrent Buzz-origin tasks in the concierge (`1`–`8`); voice delegations are not throttled by this. |
| `BUZZ_RATE_LIMIT_PER_MINUTE` | `6` | Inbound accepted messages per sender per minute (`1`–`60`); outbound has a fixed global cap of 10/min. |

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