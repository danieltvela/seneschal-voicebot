# Module Boundaries

> **Estado:** 🟢 SALVAR = keep in core, 🟡 AISLAR = separate crate, 🔴 DESCARTAR = remove

| Directory | Purpose | Estado | Doc |
|-----------|---------|--------|-----|
| `src/audio/` | Audio pipeline: capture, VAD, resampling, playback, filler, speaker | 🟢 SALVAR | [audio-internals.md](audio-internals.md) |
| `src/audio_diagnostics.rs` | Main-loop recorder for desktop mic/loopback tests on the existing capture path (issue #34) | 🟢 SALVAR | [design/34-desktop-audio.md](design/34-desktop-audio.md) |
| `src/stt/` | Legacy provider trait + shared VAD segmenter (pre-roll, gap-tolerant confirm, post-roll) + Whisper + Parakeet + SFSpeechRecognizer + OpenAI-compatible remote (issue #17). 16kHz f32 mono. The runtime STT is now `crates/asr` (local VAD + queue-backed Nemotron REST). Contract: [stt-contract.md](stt-contract.md). | 🟢 SALVAR | [ARCHITECTURE.md](ARCHITECTURE.md) |
| `crates/asr/` | Runtime STT provider: local Silero `VadSegmenter` → FIFO utterance queue → one independent Nemotron 3.5 REST request per utterance. `SpeechStart` fires at the acoustic onset, `UtteranceReady` carries complete pre-roll/pre-tail PCM, and a single worker emits ordered finals/typed aborts. No persistent WebSocket, stream reset, server endpointing or partial shadow. | 🟢 SALVAR | [stt-contract.md](stt-contract.md) |
| `src/voice/` | Production voice pipeline: `VoiceController` turns STT events into barge-in + exactly one accepted transcript per utterance, then reuses the LLM/sentence/TTS actors. Linear Pipecat-style hot path; TUI/Control contracts unchanged. | 🟢 SALVAR | [design/39-voice-pipeline-refactor.md](design/39-voice-pipeline-refactor.md) |
| `src/audio_events.rs` | Legacy `SpeechEvent` handler (turn assembler, late-final snapshots, partials). Compiled only under `#[cfg(test)]` as a fixture for the old contracts; not part of the production binary. | 🔴 DESCARTAR (pendiente) | [stt-contract.md](stt-contract.md) |
| `crates/seneschal-eot/` | EOT evidence pipeline (issue #42): versioned corpus/labels/traces, sample-clocked replay, recorded/fixed-silence baselines, metrics and threshold selection, passive recorder, default-off shadow runtime and opt-in Smart Turn v3 CPU adapter. Never changes runtime behavior. | 🟢 SALVAR | [eot-evaluation.md](eot-evaluation.md) |
| `crates/seneschal-worker/` | Native deep worker = concierge: per-task context snapshot, typed task registry, native read-only pool, foreground status/cancel, routing and awaitable specialist handoff. Workers never speak or persist internals in voice history. | 🟢 SALVAR | [deep-worker.md](deep-worker.md), [agents-internal.md](agents-internal.md) |
| `crates/seneschal-scheduler/` | Durable SQLite scheduler (issue #58): timers, reminders, alarms, recurrence with DST-safe timezone math, restart recovery, exactly-once claim, quiet hours/DND, injectable clock/notifier, voice/concierge tools and quick notes. | 🟢 SALVAR | [design/58-durable-scheduler.md](design/58-durable-scheduler.md), [user/scheduling.md](user/scheduling.md) |
| `crates/seneschal-extras/src/self_help.rs` | `seneschal_help`: curated user guide embedded at compile time plus a secret-free runtime capability snapshot shared by voice and concierge. | 🟢 SALVAR | [design/41-self-knowledge-and-management.md](design/41-self-knowledge-and-management.md), [user/index.md](user/index.md) |
| `src/eot_capture.rs` | Passive main-loop tap after downmix/resample; recording is default-off and requires explicit consent + complete config (issue #42). | 🟢 SALVAR | [eot-evaluation.md](eot-evaluation.md) |
| `src/voice_capture.rs` | Opt-in local diagnostic capture (`VOICE_CAPTURE_DIR`): aligned `mic.wav` + `agent.wav`, raw STT/TUI events timeline and manifest; non-blocking writer. | 🟢 SALVAR | [audio-internals.md](audio-internals.md), [user/voice-and-audio.md](user/voice-and-audio.md) |
| `src/llm/` | HTTP client to `/v1/chat/completions`, session management | 🟢 SALVAR | [llm-provider.md](llm-provider.md) |
| `crates/seneschal-core/src/tts/` | `avspeech.rs` (macOS AVSpeech), `sentence.rs` (boundary splitting), `kokoro.rs` (ONNX), `phonon.rs` (Phonon 40m CPU via ptts), `openai/` (OpenAI-compatible TTS; Qwen3-TTS via vLLM-Omni, issue #16) | 🟢 SALVAR | [ARCHITECTURE.md](ARCHITECTURE.md), [tts-openai.md](tts-openai.md), [tts-phonon.md](tts-phonon.md) |
| `src/pipeline/` | Pipeline orchestration with FSM | 🟢 SALVAR | [MAIN_PROCESS.md](MAIN_PROCESS.md), [PROCESS_ARCHITECTURE.md](PROCESS_ARCHITECTURE.md) |
| `src/config.rs` | Environment-based config | 🟢 SALVAR (dividir) | [env-vars.md](env-vars.md), [config.md](config.md) |
| `src/db/` | SQLite persistence: sessions, messages, summary, FTS5 (legacy profile/memories) | 🟡 AISLAR (`seneschal-memory`) | [s-dream-format.md](s-dream-format.md), [context-files.md](context-files.md) |
| `crates/seneschal-common/src/context_files.rs` | Markdown personal context: `USER_PROFILE.md`, `INMUTABLE_RULES.md`, `MEMORIES.md` | 🟢 SALVAR | [context-files.md](context-files.md) |
| `src/memory/` | Extract persistent notes from conversation, archive outdated | 🟡 AISLAR (`seneschal-memory`) | [s-dream-format.md](s-dream-format.md) |
| `src/profile/` | User profile facts extraction | 🟡 AISLAR (`seneschal-memory`) | [s-dream-format.md](s-dream-format.md) |
| `src/dream/` | S-DREAM cold-path memory consolidation daemon | 🟡 AISLAR (`seneschal-memory`) | [s-dream-format.md](s-dream-format.md) |
| `src/search/` | Pluggable web search providers (Brave, Tavily, Exa, SearXNG) | 🟡 AISLAR (`seneschal-search`) | [search-providers.md](search-providers.md) |
| `src/mcp/` | Model Context Protocol integration | 🟡 AISLAR (`seneschal-mcp`) | [ARCHITECTURE-MCP-LAYER.md](ARCHITECTURE-MCP-LAYER.md) |
| `src/tools/` | Tool implementations for LLM-callable actions | 🟡 AISLAR (dividir en `seneschal-tools-core` + `seneschal-extras`) | [TOOLS.md](TOOLS.md) |
| `src/agents/` | Agent delegation for complex tasks | 🟡 AISLAR (`seneschal-agents`) | [agents-internal.md](agents-internal.md) |
| `src/plugins/` | Plugin system (runtime-swappable feature packs) | 🟡 AISLAR (`seneschal-plugins`) | [plugins-internal.md](plugins-internal.md) |
| `src/classifier/` | Intent classifier cascade (heuristic → keyword → fallback) | 🟡 AISLAR (`seneschal-classifier`) | [classifier.md](classifier.md) |
| `crates/seneschal-settings/` | Single Settings validator/writer/hot-apply service plus transactional management (prepare/approve/apply/rollback, audit, backups). Shared by Control, desktop (through Control) and `seneschal_manage`. | 🟢 SALVAR | [design/33-desktop-settings.md](design/33-desktop-settings.md), [design/41-self-knowledge-and-management.md](design/41-self-knowledge-and-management.md) |
| `src/control/` | Control API (HTTP/SSE) + Settings endpoints (issue #33) + model manager/NeMo cards (issue #35) | 🟡 AISLAR (`seneschal-control`) | [MAIN_PROCESS.md](MAIN_PROCESS.md), [IOS_COMPANION.md](IOS_COMPANION.md), [design/33-desktop-settings.md](design/33-desktop-settings.md), [design/35-desktop-models.md](design/35-desktop-models.md) |
| `crates/seneschal-models/` | Central model catalog + resumable checksum-verified downloads + NeMo service status (issue #35) | 🟢 SALVAR | [design/35-desktop-models.md](design/35-desktop-models.md) |
| `src/remote/` | WebSocket server for remote audio streaming | 🟡 AISLAR (`seneschal-remote`) | [APPLE_WATCH_CLIENT.md](APPLE_WATCH_CLIENT.md), [IOS_COMPANION.md](IOS_COMPANION.md) |
| `src/tui/` | Terminal UI (ratatui), status-only | 🟡 AISLAR (`seneschal-tui`) | readme.md §TUI Key Bindings |
| `src/daemon.rs` | InferenceDaemon — proactive reasoning loop | 🟡 AISLAR (`seneschal-extras`) | [MAIN_PROCESS.md](MAIN_PROCESS.md) |
| `src/eyes.rs` | EyesDaemon — screenshot + vision LLM | 🟡 AISLAR (`seneschal-extras`) | [MAIN_PROCESS.md](MAIN_PROCESS.md) |
| `src/screen_capture.rs` | macOS screenshot utility | 🟡 AISLAR (`seneschal-extras`) | — |
| `src/device_monitor.rs` | Audio device hotplug monitor | 🟡 AISLAR (`seneschal-extras`) | — |
| `crates/seneschal-extras/src/device_controls/` | Standard HID/AVRCP audio buttons via Linux evdev + closed bindings | 🟢 SALVAR | [design/49-device-controls.md](design/49-device-controls.md) |
| `src/agent_session.rs` | PTY-based visible agent sessions | 🟡 AISLAR (`seneschal-extras`) | [agents-internal.md](agents-internal.md) |
| `src/i18n.rs` | Multilingual notification templates | 🟡 AISLAR (`seneschal-extras`) | — |
| `src/analysis/` | Identity analysis framework | 🟡 AISLAR (pendiente decisión) | — |
| `src/bin/acp_agent_chat.rs` | Debug/test TUI chat with ACP agent | 🟡 AISLAR (`seneschal-extras`) | — |

## Legacy / Dead Code (🔴 DESCARTAR)

| File | Reason | Action |
|------|--------|--------|
| `src/tts/piper.rs` | Never declared in `tts/mod.rs`; never compiled | 🔴 ELIMINAR |
| `src/classifier/embedding.rs` | Feature `classifier-embedding` is empty in Cargo.toml; always returns error | 🔴 ELIMINAR |
| `src/classifier/logistic.rs` | Same as embedding.rs | 🔴 ELIMINAR |
| `src/bin/bench_pipeline.rs.bak` | Stale backup file in source tree | 🔴 ELIMINAR |
| `src/stt/whisper.rs` | DEPRECATED legacy whisper-rs wrapper; replaced by whisper-cpp-plus in `src/stt/mod.rs` | Descartar en carve-out |
| `provider/` | Python LFM2.5-Audio server (not used) | Eliminar |
