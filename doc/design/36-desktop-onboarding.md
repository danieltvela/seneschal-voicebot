# ADR — Desktop onboarding wizard (issue #36)

**Status:** implemented
**Date:** 2026-11-23

## Context

The desktop app needs a first-run path from install to a speaking assistant with
zero terminal use. Settings (#33), audio diagnostics (#34) and the model
manager (#35) already exist behind the Control API. The wizard must orchestrate
them without rebuilding their state machines, and must be re-runnable without
duplicating models or settings.

## Decisions

1. **The shell owns the setup marker; the daemon owns the pipeline config.**
   `onboarding.json` lives in Tauri's app-config directory and records
   `completed`, `in_progress`, the current step and a unique set of skipped
   steps. It is versioned, atomically replaced and never stores secrets.
   Existing installs without the marker are treated as completed so an upgrade
   does not force setup.

2. **First-run detection uses a real filesystem check.**
   `SettingsSnapshot.config_file` contains the destination path even when the
   file does not exist yet. The shell checks the resolved path directly, then
   writes a bootstrap TOML before the first sidecar spawn.

3. **One explicit config path for detection and every daemon spawn.**
   In debug the repository workdir is preserved. In a packaged app the daemon
   workdir is Tauri's per-user data directory. The shell resolves
   `seneschal.{env}.toml` there (or honors `SENECHAL_CONFIG_FILE`) and injects
   the resolved value as `SENECHAL_CONFIG_FILE`.

4. **The bootstrap config must let Control start without local models.**
   macOS uses the zero-download native pair (`speech` + `avspeech`). Linux
   starts with `nemotron` + `openai`, which do not require downloaded local
   artifacts, while the wizard's recommended final selection is Whisper + Kokoro
   (or NeMo when a GPU is present). The bootstrap file is normal TOML and is
   updated by the existing Settings apply flow.

5. **Secrets are write-only in Settings.**
   `llm_api_key` can be set through `POST /control/config/apply`, persists in
   the active TOML, and is never serialized in snapshots, SSE or onboarding
   state. A blank patch value means "keep"; an explicit empty string clears it.
   If `LLM_API_KEY` is present in the environment, an in-app write is rejected
   instead of silently shadowed.

6. **The wizard suppresses the startup greeting until completion.**
   While setup is active the shell injects
   `SENESCHAL_DEFER_STARTUP_GREETING=1`; the daemon skips both the normal
   startup greeting and the later device-connected greeting. Before the final
   apply/restart the shell clears the runtime flag, so the final daemon starts
   with the normal greeting.

7. **Model selection reuses the model manager.**
   The catalog is filtered to the selected backends, dependencies (for example
   Silero VAD) are included, downloads use the existing resumable progress flow,
   and activation reuses `POST /control/models/{id}/activate`. Smart Turn v3.2
   is always included and cannot be skipped: it is the EOT signal the
   conversational turn policy needs, including for remote/native STT and TTS.
   Re-running does not re-download installed models or reapply unchanged
   settings.

8. **Completion requires audible confirmation.**
   After the final restart the wizard asks whether the greeting was heard. Only
   then does it mark the marker completed. A "No" leaves the marker incomplete
   and returns the user to the relevant setup step.

9. **Onboarding is a first-run full-screen flow, never a nav tab.**
   On launch the resolved marker is awaited before the normal shell paints. A
   pending run (`!completed && in_progress`) renders only the scrollable setup
   flow, with the header, main navigation and status bar unmounted rather than
   hidden. Completion lands on Chat and leaves no setup entry; the only manual
   re-entry is Settings → "Run setup again". An interrupted run
   (`in_progress=true`) reopens automatically and resumes `current_step`, while
   an explicit Cancel persists `in_progress=false` and does not auto-resume.

## API

- `GET /control/onboarding/defaults`
  Returns `{ platform, gpu_available, recommended_stt, recommended_tts }`.
  Recommendations are compilation-aware and hardware-aware, but are only
  suggestions; the UI still limits choices to `GET /control/config.providers`.
- `GET /control/config` remains secret-free.
- `POST /control/config/apply` accepts the write-only `llm_api_key`.
- Existing model/audio/settings endpoints perform all downloads, activation and
  diagnostics.

## UI flow

```text
detect → language → LLM → backends → models → audio → finish → done
```

Each step records skip state when a sensible default exists. Back/Next resyncs
from Settings, Models and Audio snapshots, so a restart or app close does not
create a parallel wizard state. The final patch is sparse and idempotent.

The flow is presented full-screen: while it runs, the main navigation and
status bar are not rendered, so it cannot be mistaken for a settings tab. An
interrupted run (`in_progress`) reopens on the next launch and resumes the
stored step; explicit Cancel clears `in_progress` and the only way back in is
Settings → "Run setup again".

The Finish step also carries a static listening-modes guide (Active, automatic
Ambient, user-selected Ambient locked, configured re-entry phrase, and the
secondary-voice exception), rendered from the effective Settings language and
full `WAKE_WORD` value. Issue #40 still owns the overlay, steps, completion
marker and greeting suppression; this is explanatory content only and adds no
step or persisted state.

If bootstrap fails (defaults, settings or the model catalog), the flow shows
the error with **Retry** and **Cancel** instead of only the message. Retry
re-runs the same bootstrap; Cancel persists `in_progress=false` before
returning to the normal shell, so a broken environment cannot trap the user on
the setup screen across relaunches. A persistence failure while cancelling is
shown on the error branch.

## Consequences

- A fresh packaged install has a writable per-user location for TOML, SQLite
  and relative data paths before the daemon starts.
- The marker can distinguish a resumable first run from a pre-onboarding
  install without adding a migration to the daemon config schema.
- Packaging still owns signing, notarization, updater and CI artifacts (#37).
- Manual platform QA remains necessary for real microphone/speech permissions,
  audio hardware and NeMo containers.
