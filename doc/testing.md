# Testing

- **VAD/audio tests**: Use synthetic sine waves / silence (see `src/audio/` tests).
- **STT tests**: Skip if model file missing (`#[ignore]`). Uses `whisper-cpp-plus`.
- **TTS tests**: macOS requires voices installed; kokoro for Linux CI.
- **Parallel tests**: Use `temp-env` crate to safely override env vars.
- **Mock LLM**: Use `wiremock` crate for HTTP client tests.

Run specific test:
```bash
cargo test <test_name> -- --nocapture
```

## STT/VAD contract tests (regression guard)

The STT/VAD subsystem has a written contract (`doc/stt-contract.md`) and three
test layers that lock it. The runtime Nemotron path has deterministic tests
under `crates/asr`:

- `runtime` unit tests exercise VAD → `UtteranceReady` → FIFO worker → ordered
  terminal results, including that the acoustic close is emitted before the
  transcript.
- `client` tests use wiremock to prove the one-shot multipart request, text
  trimming, empty-audio short-circuit and HTTP error propagation.
- `config` tests cover shared VAD/STT settings and the explicit fallback
  thresholds.

The optional live-service audit is `make test-stt-nemotron` (or
`cargo test -p asr --test service -- --ignored --nocapture`). It skips when
`ASR_INTEGRATION_WAV`/the service is absent. The long-silence case feeds three
utterances separated by 20 s of silence and asserts each keeps its onset; the
pause case feeds two human recordings separated by 600 ms and asserts both
phrases survive. The workspace `make test-stt` still covers the legacy
Whisper/Parakeet audits and any `stt_nemotron_*` tests.

Voice latency is logged per phase on the `performance` target: acoustic VAD
close, ASR final, EOT scan, turn commit, LLM request/headers/first token,
first sentence and the actual first device callback. The controller anchors
`t_vad_end` at the acoustic close (`UtteranceReady` for Nemotron,
`EotCandidate` for legacy) rather than at the ASR final. Tests that inject a
final directly still exercise the historical fallback.

Pipeline-side contracts are locked in `src/audio_events.rs`:
`owned_utterance_final_is_delivered_from_its_own_pcm` proves speaker
verification uses the utterance's PCM rather than the old per-event buffer, and
`owned_finals_wait_for_speech_and_keep_acoustic_order` proves an earlier final
cannot answer while newer speech is open and that multiple results dispatch in
acoustic order. Partial diagnostics remain tested for the legacy providers and
Control wire schema; Nemotron no longer emits them.

Playback-confirmed history is locked by
`voice::tests::barge_in_commits_only_completed_sentences_to_history`: with a
TTS that fully plays sentence 1 and holds sentence 2, a barge-in commits only
sentence 1 to `LlmSession` and SQLite, and the following LLM request omits the
interrupted sentence and the still-split third sentence. Unit tests in
`tts_task` assert that an interrupted synthesis emits `TurnSettled` without any
`SentencePlayed`.

Playback cancellation is locked by
`seneschal_core::audio::output::tests::barge_in_interrupts_audio_even_when_output_ring_is_full`
(the producer's blocking enqueue returns once the speech path sets the flag,
even with a full ring) and by `audio_events::tests::
speechstart_requests_playback_cancel_immediately` /
`later_utterance_does_not_inherit_cancelled_playback` (the speech path only
*requests* cancellation; `tts_task` remains the only writer that clears it).

### Barge-in regression layers (P2)

Barge-in is guarded at four complementary levels:

1. **Unit — TTS actor** (`tts_task::state_tests`): barge-in mid-synthesis drops
   the queued sentences and returns the FSM to `Idle`; the output-ring test
   above covers physical playback cancellation.
2. **Unit — speech path** (`audio_events::tests`): `SpeechStart` requests
   cancellation synchronously and broadcasts BARGE_IN, a current `SpeechEnd`
   launches the transcript, and a stale one is dropped after a newer onset.
3. **E2E — strict harness** (`src/e2e_tests.rs`, `make test-barge-in`):
   `e2e_barge_in_before_first_byte_cancels_llm` and
   `e2e_barge_in_interrupts_stream_and_tts_and_next_turn_is_clean` drive the
   real `AudioEvents::handle` entry point and synchronize on observable
   barriers only (wiremock `received_requests`, Control `LlmToken`, TTS capture,
   sentences-channel occupancy, producer drop, DB condition). They need no
   models, services or audio device; see `doc/e2e.md`.
4. **Audit — deep worker**: `e2e_deep_worker_survives_barge_in` locks the
   carve-out (a dispatched background task is never cancelled).

`make qa` runs (3) automatically. The `test-e2e` stage fails when its filter
matches zero tests, and it verifies by `--list` discovery that all three
contractual barge-in tests (including the agent-owned scenario) still exist.
The fast suite also runs `test-installers` (`bash scripts/test-installers.sh`,
offline strict fakes); the heavy real-binary post-install smoke
(`scripts/install-smoke.sh`) runs in clean containers via
`.github/workflows/install-test.yml` rather than in `make qa`.
`make test-barge-in` is the fast feedback target and runs those three tests
individually, failing if any is missing or executes zero tests.
Legacy `barge_in_*` e2e scenarios inject the broadcast directly and are not a
contract proof (see `doc/e2e.md`).

## CI gate and branch protection

`.github/workflows/ci.yml` is the blocking QA gate for pull requests and pushes
to `main`. It is also exposed through `workflow_call`, and
`.github/workflows/release.yml` invokes it as the `qa` job before preparing or
packaging any release artifact. Every Cargo invocation is `--locked`, jobs have
explicit timeouts, and superseded pull-request runs are cancelled by
concurrency while `main` pushes and releases are never cancelled.

| Job | Command / scope |
|-----|-----------------|
| Format | `cargo fmt --all -- --check` |
| Clippy | `cargo clippy --workspace --all-targets --locked --no-deps -- -D warnings` |
| Tests · workspace | `cargo test --workspace --locked` |
| Tests · feature-gated | `cargo test --workspace --features full --locked` |
| Tests · E2E | `bash scripts/qa.sh test-e2e` (wiremock + three barge-in discovery guards) |
| QA harness self-checks | `bash scripts/test-qa.sh` (fake cargo/curl tests for `scripts/qa.sh`) |
| Installer · syntax + shellcheck + offline tests | `bash -n install.sh scripts/test-installers.sh scripts/install-smoke.sh`; `shellcheck install.sh scripts/test-installers.sh scripts/install-smoke.sh`; `bash scripts/test-installers.sh` |
| Install smoke · clean containers + macOS | `.github/workflows/install-test.yml` (Ubuntu 22.04/24.04 Docker `install-smoke.sh`, macOS offline installer suite) |
| Desktop · Check + Bundle | desktop frontend checks, Rust formatting/tests/clippy (`--locked`), sidecar and unsigned bundle verification |
| Release build · CLI macOS | `speech,avspeech,tui,parakeet,eot-smart-turn` on `aarch64-apple-darwin` |
| Release build · CLI Linux | `kokoro,phonon,openai-tts,eot-smart-turn` |
| Release build · Sidecar macOS | `control,avspeech,speech,openai-tts,eot-smart-turn` (arm64); `control,avspeech,speech,openai-tts` (x86_64) |
| Release build · Sidecar Linux | `control,kokoro,phonon,openai-tts,eot-smart-turn` |

Branch protection for `main` is stored in GitHub settings, not repository
files. `scripts/protect-main.sh` is the checked-in source of truth: it applies
the required check list with `gh api` and `--check` verifies the live setting
against the job names above. Run it after authenticated `gh` setup with admin
rights on the repository.

1. **L1 — deterministic unit tests** (no models, run in `make qa`): state
   machine + streaming orchestrator behavior in
   `crates/seneschal-core/src/stt/segmenter.rs` and `streaming.rs` (onset-fired
   `SpeechStart` + `SpeechAborted`, commit budget, trailing silence, hysteresis,
   live cadence, single-flight, stale discard). The barge-in delivery is locked
   in `crates/seneschal-core/src/pipeline/tts_task.rs`
   (`barge_in_cancels_during_synthesis_and_drops_queue`: a barge-in mid-synthesis
   drops the queued sentences and returns the FSM to `Idle`).
2. **L2 — pipeline contract tests** (no models): `src/audio_events.rs` drives
   the extracted SpeechEvent handler with mock events (barge-in at onset, and
   that STT/VAD are *not* touched, `TranscriptReady` gating, stale drop,
   NoSpeechGate, ambient gating). The pure `turn_assembler` unit tests plus the
   `agent_owned_*` / `legacy_trace_*` audio-event tests lock multi-segment
   logical turns, held-turn announcement blocking, late-final ownership,
   typed-abort faulting and dispatch-once with scripted `Hold`/`Complete`
   decisions. No detector, model, service, audio device or credential is read.
3. **L3 — real-model audits** (`make test-stt`, `#[ignore]`, espeak fixtures
   under `target/stt-fixtures/`): `tests/stt_audit_contract.rs` (onset/tail/
   live), `stt_audit_continuous.rs` (silence-only close on >25 s of unbroken
   speech, commit budget), plus
   code-switching and terms audits. Provider selection via
   `STT_AUDIT_PROVIDER=whisper|openai`. The audits assert wall-clock RTF and
   commit budgets measured against real decode work, so run them serialized
   (`-- --ignored stt --test-threads=1`, as `make test-stt` does); parallel
   test threads oversubscribe the CPU on CPU-only hosts and trip the budgets.

When a budget trips in L3, run the `vad_probe_calibration` audit first —
Silero's probability behavior on synthetic audio is the usual suspect.

## Voice quality golden corpus and latency budgets (issue #59)

`scripts/eval-voice-quality.sh` (`make test-eval`, run nightly and before
release) validates the committed synthetic golden corpus, writes a
`golden-report` with WER/CER, barge-in/backchannel and EOT metrics with Wilson
intervals, and applies `scripts/voice-quality-budgets.json`. It never reads real
audio unless `GOLDEN_CORPUS_DIR`/`EOT_CORPUS_DIR`/`PUBLIC_GOLDEN_DIR` is
explicitly supplied; the private stage requires `--require-complete`,
`--require-real` evidence and the pinned Smart Turn test when
`EOT_MODEL_PATH`/`EOT_MODEL_SHA256` are set. The committed FLEURS public
snapshot (`fixtures/golden-public`) is validated offline by `cargo test -p
seneschal-eot`; `make test-public-golden` is the explicit network fetch/verify
target and is never part of `make qa`. See
[`voice-quality-evaluation.md`](voice-quality-evaluation.md) and
[`third-party-corpus-attribution.md`](third-party-corpus-attribution.md).

`latency_voice_turn_p50_p95_budgets` (`src/e2e_tests.rs`, `#[ignore]`, fast
mock pipeline) waits on real `PipelineEvents::latency_tx` markers for VAD
onset, commit, first LLM token, first sentence, first synthesized chunk and
first audio callback, then asserts nearest-rank p50/p95 budgets. It uses no
fixed sleeps and needs no model, service or audio device.

## EOT evidence tests (issue #42)

`cargo test -p seneschal-eot` is entirely deterministic: synthetic PCM16 bundles
exercise WAV/hash/consent/coverage validation, streaming recorder round-trips,
sample-clocked replay, identical PCM slices, stale results, both baselines,
hand-computed false-cut/latency/stratification denominators, shadow queue
overflow/errors/panics, idle-silence gating, turn-start PCM parity between shadow
and replay, live stale/superseded dispositions, capture-writer backpressure and
Smart Turn log-mel shape/silence behavior. A capture→trace→replay test proves
non-empty provider traces produce the recorded ASR-final latency. Golden
manifest validation, hash mismatch rejection, WER/CER, Wilson intervals,
barge-in metrics and budget-gate tests are in `tests/golden.rs`. No model,
service, audio device or credential is read.

`cargo test -p asr` adds the gate/provider layers: read-only probe observations
do not alter `GateAction` sequences, observation offsets are chunking-invariant
and bounded, shadow is default-off, and a fake-server scenario proves the
ordered `SpeechEvent` stream is identical with shadow off/on.

Smart Turn ONNX parity is `#[ignore]` behind `--features smart-turn` and requires
`EOT_MODEL_PATH`/`EOT_MODEL_SHA256`; it is never discovered by `make qa`.

## Debugging Binary

The `test_stt_plus` binary provides standalone STT testing without full pipeline:
```bash
cargo run --bin test_stt_plus --release
```

## Adding New Test Categories

- Default unit tests: `#[test]` / `#[tokio::test]` anywhere under `src/`. Picked up by `test`.
- Wiremock-based e2e: add to `src/e2e_tests.rs` and mark `#[ignore]`. Picked up by `test-e2e`.
- Real-LLM / real-audio integration: `#[ignore]` + check env at top of fn. Add to `test-llm` / `test-stt` filter patterns.
- Real Phonon checkpoints: `make test-phonon` runs `cargo test -p seneschal-core --features phonon --test phonon_live -- --ignored`; default `models/...` paths resolve from the workspace root (not the crate cwd), and it skips cleanly only when the checkpoint is truly absent. An explicit `PHONON_TEST_MODEL_DIR_ES`/`PHONON_TEST_MODEL_DIR_MULTILINGUAL`/`PHONON_TEST_VOICE_CATALOG` that does not exist fails the run instead of skipping.
- Zero-coverage modules: **add unit tests**, do not ignore them.
## Delegation recovery (issue #8)

Deterministic layers (no models, services, credentials or audio hardware):

- `seneschal-common/src/db/delegations.rs`: tempfile SQLite round-trip,
  idempotent start, first-result-wins completion, atomic `pending -> in_flight`
  claim, downstream acknowledgement, unacknowledged `in_flight` recovery,
  claim release after a failed handoff, current-owner skip, cancellation vs
  late completion, one-shot terminal-event claims separate from Cancelled
  state, nested `not_required` delivery and list previews.
- `seneschal-extras/src/delegation_recovery.rs`: scripted `RecoveryBackend`
  fakes cover pending-result scheduling, lost in-process work, ACP reattach
  (ledger stays `recovering`), `session/load`-only rejection, `-32002` →
  failed, cancellation, handshake timeout, recovered-failure projection and
  ambiguous sibling prompts. Recovered ACP ownership tests cover receiver
  acquisition before prompt send and status/cancel visibility. Fakes assert zero objective replay/prompt calls.
  A real scripted ACP process (`/bin/sh` JSON-RPC peer) exercises the
  production `recover_acp_delegation` path: `session/resume`, a permission
  request answered through the proactive channel, delayed completion, ledger
  persistence and the normal `ProactiveEvent::AgentResult` handoff.
- `seneschal-agents`: pre-warm refuses busy/needs-input sessions (no warm-up
  traffic may enter a recovered prompt collector).
- `seneschal-worker`: Running persisted before spawn, pending delivery before
  `AgentResult`, duplicate finish suppressed, cancellation persisted before
  the token.
- `seneschal-core`: announcement queue dedupe and durable survival across
  `interrupt()`; delivery acknowledgement only after the assistant message is
  durably committed (released on cancellation/failure);
  `bg_*` delegation acknowledgements are not terminal results.
- `src/e2e_tests.rs::e2e_delegated_result_recovery_delivers_once`: a completed
  result survives a simulated restart, an interrupted claim is recovered and
  delivered once, a failed handoff is released and retried, and a delivered
  tombstone suppresses later delivery.
