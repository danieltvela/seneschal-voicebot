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
test layers that lock it. The runtime Nemotron transport has deterministic
tests under `crates/asr` (PCM16 encoding, protocol mapping, client `commit`
endpointing, reconnect backoff and a fake realtime WebSocket server); the
optional live-service audit is `cargo test -p asr --test service -- --ignored`
with `ASR_INTEGRATION_WAV`. Its
`stt_nemotron_onset_survives_repeated_turns_after_long_silences` case is the
N1 regression: three utterances each preceded by 20 s of silence must keep
their first words. `stt_nemotron_commit_preserves_both_phrases` feeds two human
recordings separated by a 600 ms pause and asserts that both phrases survive
the commit (split finals are still delivered exactly once).

The local acoustic onset adds two deterministic layers (no model, no service):

- `crates/asr/src/gate.rs` unit tests with a scripted `SpeechDetector`:
  onset on the first speech probe, quiet speech via detector normalization,
  low-level noise never opening a stream (no reset storm), probe windows
  preserving every real sample, and `Resume` only on a start-threshold
  crossing during hold.
- `crates/asr/tests/realtime.rs` fake-server tests: `SpeechStart` is emitted
  before the `clear` and before the first delta (a full event channel blocks
  the send, so the ordering is deterministic), duplicate starts are impossible,
  a final without partials reuses the onset sequence, and the hold/resume
  cases prove the old final keeps its old `transport_seq`, the pending audio is
  replayed intact (PCM16 decoded and checked), no `clear` is sent before that
  final, and the recovery timeout rejects late old-epoch finals.
- Partial diagnostics (issue #28) are deterministic at four layers:
  `seneschal_core::stt::shadow` uses injected `Instant`s for cadence/latency,
  revision depth/prefix and Unicode-safe text distances; `crates/asr` unit and
  fake-server tests script snapshot rewrites, transport revision reset,
  delta/final ordering and post-final drops; `audio_events`/Control tests prove
  stale/duplicate/post-final partials are not published and the new wire shapes
  roundtrip; `e2e_partial_transcript_is_diagnostic_only` (wiremock + mock TTS +
  temp SQLite) proves no partial triggers an LLM request, tool, TTS, DB write or
  turn commit. None need models, services, audio hardware or credentials.
  The ignored `crates/asr/tests/service.rs` live conformance test reports the
  non-final `transcript` snapshot as a warning when the running image is
  unpatched (`legacy_delta == true`); finals remain authoritative, so a
  diagnostic-only snapshot cannot mask an endpointing regression. The live
  tests are named `stt_nemotron_*` and therefore run under `make test-stt`.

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
matches zero tests, and it verifies by `--list` discovery that both contractual
barge-in tests still exist. `make test-barge-in` is the fast feedback target.
Legacy `barge_in_*` e2e scenarios inject the broadcast directly and are not a
contract proof (see `doc/e2e.md`).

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

## EOT evidence tests (issue #42)

`cargo test -p seneschal-eot` is entirely deterministic: synthetic PCM16 bundles
exercise WAV/hash/consent/coverage validation, streaming recorder round-trips,
sample-clocked replay, identical PCM slices, stale results, both baselines,
hand-computed false-cut/latency/stratification denominators, shadow queue
overflow/errors/panics, idle-silence gating, turn-start PCM parity between shadow
and replay, live stale/superseded dispositions, capture-writer backpressure and
Smart Turn log-mel shape/silence behavior. A capture→trace→replay test proves
non-empty provider traces produce the recorded ASR-final latency. No model,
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
- Zero-coverage modules: **add unit tests**, do not ignore them.