# Seneschal — Agent Instructions

## Legal & Naming

- **Jarvis®** is a trademark of Marvel Studios/Disney. This is an independent fan project.
- Refer to this project as **"Seneschal"**. Never "Jarvis" or "Hive".

---

## Commands

```bash
cargo build --release      # Release build
cargo run                  # Dev run (reads .env)
cargo test                 # All tests
cargo fmt                  # Format
cargo clippy               # Lint
cargo run --features tui   # With TUI
cargo run -- --list-devices
cargo run -- --list-voices

# Desktop spike (independent Tauri workspace)
cd desktop
npm install
npm run sidecar:build      # build + stage the daemon sidecar
npm run dev                # build + launch the Tauri shell
npm run check && npm test
```

---

## QA Workflow (AI agents: start here)

**Before opening a PR, run the QA harness end-to-end.**

```bash
make qa                # fast suite: fmt, lint, test, test-ci, test-e2e, build
make qa-full           # adds audit + coverage
QA_SKIP=audit,coverage make qa
```

| Stage | Command | Fails if… |
|---|---|---|
| `fmt` | `cargo fmt --check` | code is unformatted |
| `lint` | `cargo clippy --all-targets --no-deps -- -D warnings` | any clippy warning |
| `test` | `cargo test --workspace` | any default-features test fails |
| `test-ci` | `cargo test --features full` | any feature test fails |
| `test-e2e` | `cargo test e2e -- --ignored` | wiremock e2e harness fails |
| `test-installers` | `bash scripts/test-installers.sh` | offline strict-fake installer suite fails |
| `test-stt` | `cargo test -- --ignored stt` | real-Whisper STT fails (skipped if no model) |
| `test-llm` | `cargo test -- --ignored llm` | real-LLM test fails (skipped if no LLM server) |
| `build` | `cargo build --features full` | release/feature build breaks |

---

## Autonomous issue workflow (OpenCode)

Ready issues from the GitHub project are implemented **one issue = one commit**
by `scripts/ready-issues.sh`; see [`doc/autopilot.md`](doc/autopilot.md).

```bash
scripts/ready-issues.sh --dry-run        # list the Ready queue (no model calls)
scripts/ready-issues.sh --only 40        # pilot one issue
scripts/ready-issues.sh --resume         # resume after a BLOCKED/failure
```

- Implementation: `opencode-go/deepseek-v4.1-flash#high`.
- Plan/review/escalation: `opencode-go/kimi-k3.1-pro#max`.
- The script never pushes, merges, rebases or resets `--hard`; the branch stays
  local for review. An agent that lacks human input must print
  `BLOCKED: <reason>` and leave its card In progress.

---

## Self-documentation and self-management invariants

- Every user-facing capability, setting, tool, provider, skill, plugin, MCP
  server or specialist must update the curated user guide (`doc/user/`), the
  `seneschal_help` index and the runtime capability snapshot in the same change.
- `seneschal_help` must report effective runtime availability, not merely
  compiled or documented support. Never expose secrets, private prompts or
  unrestricted environment/configuration dumps.
- New configurable fields must define schema, validation, environment origin,
  hot/restart tier, secret handling, approval risk and persistence/rollback
  behaviour. Do not add arbitrary TOML, filesystem or shell mutation tools.
- Control, desktop and agent-facing tools must use the same management
  services and validation paths. HTTP is an adapter, never a second source of
  truth or a way to bypass approvals.
- Skills, plugins, MCP servers and prompt changes require bounded content,
  provenance, explicit trust/approval and a reversible apply path.
- Update `doc/user/` and the relevant design/reference documentation whenever
  behaviour changes. Do not document planned functionality as available.
- Add tests for discovery, redaction, validation, approval, apply, restart or
  reload, failure and rollback as applicable.

---

## Architecture

Mono-user voice AI chatbot in Rust. Streaming STT→LLM→TTS pipeline, single process, tokio channels.

```
Microphone → AudioCapture (CPAL) → local Silero VAD (`crates/asr`)
→ FIFO utterance queue → one Nemotron REST request per utterance
→ VoiceController (`src/voice/`: barge-in + turn gating)
→ LLM client (OpenAI-compatible /v1/chat/completions, streaming SSE)
→ SentenceSplitter (buffer until punctuation boundary)
→ TTS (macOS AVSpeechSynthesizer or Kokoro ONNX)
→ AudioOutput (CPAL speaker)
```

**Key decisions:**
- **Single binary**: all stages connected by `tokio::sync` channels
- **No speculative LLM on local GPUs**: single-GPU contention causes jitter. On multi-GPU hosts the LLM server (out-of-process) is pinned with `CUDA_VISIBLE_DEVICES`; the Nemotron ASR/Magpie TTS services run in their own containers on the secondary GPU
- **LLM→TTS streaming**: buffer until sentence boundary, synthesize immediately
- **Voice pipeline**: `src/voice/` implements the Pipecat-style hot path (`VoiceController` → `llm_task` → `sen_task` → `tts_task`). The controller is the only owner of turn gating and barge-in; `main.rs` just forwards audio/STT events
- **Barge-in**: at the local VAD acoustic onset (`SpeechStart`), `barge_in_tx` carries the id of the LLM turn being cancelled. `llm_task` and `tts_task` ignore stale ids (an onset that arrived after a newer turn started), so the new turn is never idled; STT/VAD and queued utterances keep running, and a dispatched deep-worker task is never cancelled
- **Conversational turn policy**: `VoiceController` keeps a logical turn open across acoustic segments
  (`TURN_POLICY=conversation|command|dictation`), with the commit budget
  anchored at the estimated real speech end (VAD/ASR time counts, no fixed
  post-ASR grace). A high Smart Turn score never bypasses the commit grace; it
  only avoids the longer max-hold wait. Silent explicit-wait holds and no
  listener signals/re-engage/EMA are preserved. `INTERRUPTION_MODE=adaptive`
  ducks playback at onset and uses Parakeet live partials to cancel on explicit
  stops or three-word content; a neutral filler or one/two-word fragment keeps
  playback ducked until the final confirms or restores it (`sí`/`no` finals are
  turns). See `doc/design/40-conversational-turn-policy.md`
- **Voice session diagnostics**: `VOICE_CAPTURE_DIR` (default off) enables a
  local-only, bounded, non-blocking capture of aligned `mic.wav`/`agent.wav`,
  `events.jsonl` and `manifest.json` for comparing raw speech, STT results and
  agent playback timing; see `doc/user/voice-and-audio.md` and
  `doc/audio-internals.md`.
- **STT**: the runtime provider is `crates/asr` (local Silero VAD + Nemotron 3.5 REST, one independent request per utterance). Whisper/Parakeet/SFSpeechRecognizer remain as legacy providers in `seneschal-core`
- **STT/VAD contract**: the local VAD owns onset and close; `SpeechStart` fires at the acoustic onset, `UtteranceReady` carries complete pre-roll/pre-tail PCM and is queued FIFO to a single ASR worker, and every closed segment gets exactly one final or typed abort. A new onset never cancels VAD/ASR/queued text, only LLM/TTS (barge-in). There is no persistent stream, server endpointing, `clear`/`commit`, partial shadow or late-final transport recovery. See `doc/stt-contract.md`; locked by `runtime`, `voice::controller` and live REST tests
- **Desktop shell**: `desktop/` is an isolated Tauri v2 app that launches the real `seneschal` binary as a sidecar, consumes Control REST/SSE, and manages tiered Settings; see `doc/design/32-desktop-spike.md` and `doc/design/33-desktop-settings.md`
- **Desktop onboarding**: the first-run wizard owns a durable completion marker, bootstraps a runnable config, and suppresses the startup greeting until the final restart; see `doc/design/36-desktop-onboarding.md`
- **Desktop packaging**: per-arch signed macOS bundles, Linux AppImage (primary/updatable) + `.deb`, signed updater feeds, and CI/release matrix; packaged desktop pins Control to loopback; see `doc/design/37-desktop-packaging.md`
- **Native deep worker = concierge**: when `DEEP_WORKER_ENABLED=1`, `seneschal-worker` owns personal context (canonical files + recent conversation), the native read-only pool (`quick_search`, `read_file`, `list_dir`, calendar, historical archive), typed task lifecycle, `status`/`cancel` via the foreground `deep_task_control`, and routing. External harnesses are the workshop: specialists are reachable only through one awaitable `run_agent` handoff and keep their own skills/plugins/MCP. `run_deep_task` remains the sole background door from voice. See `doc/deep-worker.md`
- **Personal context files**: `SENESCHAL.md`, `USER_PROFILE.md`, `INMUTABLE_RULES.md` and `MEMORIES.md` are the runtime source of truth for the base prompt, `[USER PROFILE]`, `[IMMUTABLE RULES]` and `[MEMORIES]`. Each file is resolved from the working directory first and from the directory containing the config file second (local wins); writes go to the working directory. Legacy SQLite tables are migration/inspection only. See `doc/context-files.md`
- **Cold Path Memory (S-DREAM)**: L1/L2 consolidation, see `src/dream/`
- **Native skills and self-management**: the concierge owns `skill_list`/`skill_view`/`skill_manage` and `personal_context`; skill writes are staged and approved with `--approve-skill`. Settings changes use the shared `seneschal-settings` service, `seneschal_manage`, external approval (`--approve-management` or Control), audit and rollback. See `doc/design/41-self-knowledge-and-management.md`

---

## Documentation Index

Detailed reference docs live in `doc/`. Read the relevant file when needed:

| Topic | File |
|-------|------|
| Curated user guide (`seneschal_help`) | [`doc/user/index.md`](doc/user/index.md) |
| Self-knowledge and self-management design | [`doc/design/41-self-knowledge-and-management.md`](doc/design/41-self-knowledge-and-management.md) |
| STT/VAD pipeline contract (P1–P6) | [`doc/stt-contract.md`](doc/stt-contract.md) |
| Native deep worker / concierge and specialist handoff | [`doc/deep-worker.md`](doc/deep-worker.md) |
| Personal context files (profile, rules, memories) | [`doc/context-files.md`](doc/context-files.md) |
| Voice pipeline (Pipecat-style refactor) | [`doc/design/39-voice-pipeline-refactor.md`](doc/design/39-voice-pipeline-refactor.md) |
| Conversational turn policy (logical turns across pauses) | [`doc/design/40-conversational-turn-policy.md`](doc/design/40-conversational-turn-policy.md) |
| End-of-speech (EOT) detection research | [`doc/end-of-turn-detection.md`](doc/end-of-turn-detection.md) |
| Module boundaries & legacy modules | [`doc/modules.md`](doc/modules.md) |
| Environment variables | [`doc/env-vars.md`](doc/env-vars.md) |
| Build features & dependencies | [`doc/build-features.md`](doc/build-features.md) |
| Config file precedence | [`doc/config.md`](doc/config.md) |
| Code style & patterns | [`doc/code-style.md`](doc/code-style.md) |
| Testing guidelines | [`doc/testing.md`](doc/testing.md) |
| Git workflow & issue process | [`doc/git-workflow.md`](doc/git-workflow.md) |
| Common workflows | [`doc/common-workflows.md`](doc/common-workflows.md) |
| iOS / watch companion (dual-channel) | [`doc/IOS_COMPANION.md`](doc/IOS_COMPANION.md) |
| Apple Watch networking constraints | [`doc/APPLE_WATCH_CLIENT.md`](doc/APPLE_WATCH_CLIENT.md) |
| Desktop spike architecture | [`doc/design/32-desktop-spike.md`](doc/design/32-desktop-spike.md) |
| Desktop Settings & tiered apply | [`doc/design/33-desktop-settings.md`](doc/design/33-desktop-settings.md) |
| Desktop audio panel & diagnostics | [`doc/design/34-desktop-audio.md`](doc/design/34-desktop-audio.md) |
| Desktop model manager | [`doc/design/35-desktop-models.md`](doc/design/35-desktop-models.md) |
| Desktop onboarding wizard | [`doc/design/36-desktop-onboarding.md`](doc/design/36-desktop-onboarding.md) |
| Desktop packaging & updater | [`doc/design/37-desktop-packaging.md`](doc/design/37-desktop-packaging.md) |
