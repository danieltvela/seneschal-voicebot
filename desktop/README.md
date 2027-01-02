# Desktop app

Tauri v2 shell for the Seneschal daemon. It launches the real `seneschal`
binary as a sidecar, connects to the existing Control SSE API, renders live
`PipelineState`, and manages Settings over the Control API (issue #33).

The Audio view (issue #34) exposes device pickers, a live VU meter, TTS
preview, speaker test, mic→STT test and loopback. Audio tests use the active
daemon configuration; restart-tier device/provider changes wait for the
sidecar reconnect before the test buttons are enabled.

Settings edits the active TOML config, validates before applying, and uses a
tiered apply model: TTS voice/rate, output volume, language and wake word apply
without a restart; backend/model/URL/port changes restart the sidecar
automatically while the window stays open.

The Models view (issue #35) is the model manager: catalog cards with
installed/missing/active state, resumable downloads with live progress over
SSE, checksum-verified installs, deletion with active-model guards, "Use
model" activation through the Settings apply flow (restart + reconnect), and
NeMo service cards with `docker compose` start/stop, `/ready` + `/v1/models`
health (including `STT_MODEL` mismatch detection) and weight download status.
Downloads land in the standard per-OS data dir (see
`doc/design/35-desktop-models.md`); legacy `models/` dirs are detected but
never moved.

The onboarding wizard (issue #36) chains language, LLM endpoint, voice
backends, model downloads and audio testing on first run. It owns a durable
completion marker, writes a bootstrap config that lets Control start before
local models exist, suppresses the startup greeting until the final restart,
and can be re-run from Settings ("Run setup again"). See
`doc/design/36-desktop-onboarding.md`.

## Commands

```bash
npm install

# Build the sidecar (release, feature-gated)
npm run sidecar:build

# Build the sidecar for an explicit native target (CI/release)
npm run sidecar:build -- aarch64-apple-darwin

# Build sidecar + launch the desktop app
npm run dev

# Type check, frontend tests and production frontend build
npm run check
npm test
npm run build

# Rust shell tests/lint
cargo test --manifest-path src-tauri/Cargo.toml
cargo clippy --manifest-path src-tauri/Cargo.toml --all-targets --no-deps -- -D warnings

# Local unsigned bundle build + structural verification
npm run sidecar:build
npm run tauri build
REQUIRE_UPDATER_ARTIFACTS=0 bash scripts/verify-bundle.sh
```

Release bundles add `--config src-tauri/tauri.release.conf.json`, updater signing
environment, and Apple signing/notarization on macOS. The Linux sidecar build
also stages generated `espeak-ng-data` as a bundle resource for Kokoro. See
`doc/design/37-desktop-packaging.md` and `doc/PUBLISHING.md`.

## Audio diagnostics QA

- Restart-tier device/provider changes resolve only after the shell observes a
  fresh connected Control SSE snapshot; then the test buttons are enabled.
- Mic test and loopback require an active capture and an idle pipeline. They do
  not create conversational turns or open a second capture stream.
- macOS packaged app: the Info.plist includes `NSMicrophoneUsageDescription`
  and `NSSpeechRecognitionUsageDescription`. To re-test the microphone prompt,
  reset TCC for `org.veladan.seneschal` with
  `tccutil reset Microphone org.veladan.seneschal`; reset speech recognition
  with `tccutil reset SpeechRecognition org.veladan.seneschal`.
- Linux: CPAL uses ALSA names, which can differ from PipeWire's friendly names.
  Compare picker values with `pactl list short sources` / `sinks` when
  debugging.

## Onboarding QA

- Use `SENESCHAL_DESKTOP_WORKDIR=/tmp/seneschal-fresh` for an isolated config/
  SQLite workdir; the shell uses `seneschal.pro.toml` there unless
  `SENECHAL_CONFIG_FILE` is already set.
- Delete or move the generated `onboarding.json` in Tauri's app-config directory
  to exercise the first-run marker; the wizard records skipped steps there.
- A fresh run (or one resumed after an app close, `in_progress=true`) opens as a
  full-screen flow: no main navigation is shown and there is no **Setup** tab.
  Completing lands on Chat. **Cancel** exits without a nav entry; re-run only
  from Settings → **Run setup again** (`in_progress=false` does not auto-open).
- If setup cannot load its defaults/settings, the error state still offers
  **Retry** and **Cancel**, so a broken environment cannot trap the shell.
- During setup the shell injects `SENESCHAL_DEFER_STARTUP_GREETING=1`; the final
  restart clears it and produces the normal greeting before the completion
  marker is written.

On macOS, the default sidecar enables `control,avspeech,speech,openai-tts`.
On Linux it enables `control,kokoro,openai-tts`, so Settings can offer both
compiled TTS backends. Override it when your local configuration uses another
backend:

```bash
SENESCHAL_SIDECAR_FEATURES="control,openai-tts" npm run sidecar:build
```

For a Linux smoke test against the repository's Kokoro models, launch the shell
with `TTS_PROVIDER=kokoro` so the existing `TTS_PROVIDER=avspeech` `.env`
override does not apply to the Linux sidecar.

The shell picks a free loopback `CONTROL_PORT` at startup and passes it to the
sidecar, so it does not collide with a manually started daemon or the default
companion port. Override it for manual QA with
`SENESCHAL_DESKTOP_CONTROL_PORT=<port>`.

## Platform prerequisites

- Rust + Node.js
- Tauri Linux dependencies: WebKitGTK 4.1, GTK 3 and related development
  packages
- macOS: standard Xcode command-line tools
- AppImage runtime/FUSE when running a locally built AppImage

## Packaging and updates

The shell generates a per-run 256-bit `CONTROL_ACCESS_TOKEN`, passes it to the
sidecar, and attaches it as `Authorization: Bearer` on every REST/SSE request.
The packaged app launches the same sidecar with `CONTROL_HOST=127.0.0.1`, uses
the per-user data/config directories prepared by onboarding (#36), and checks a
signed updater feed on release builds. Update install remains an explicit user
action. macOS bundles are separate per architecture; Linux uses AppImage as the
updatable primary package and `.deb` as the native secondary package. The
release matrix, signing secrets and updater channels are documented in
`doc/design/37-desktop-packaging.md`.
