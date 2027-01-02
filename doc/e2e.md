# End-to-End Testing

This document explains how to run the seneschal end-to-end (E2E) tests, record WAV fixtures, and what each test scenario covers.

## Overview

E2E tests live in `src/e2e_tests.rs` and are loaded as a `#[cfg(test)]` submodule of `main.rs`. This gives them direct access to `run_pipeline` and all internal types without needing a separate integration test binary.

All E2E tests are marked `#[ignore]` so they never run during `cargo test`. They must be invoked explicitly by the developer.

The tests are split into two categories:

| Category | STT | LLM | Requires |
|----------|-----|-----|---------|
| **Mocked** (fast) | Direct transcript injection via `E2eHarness::run()` or real `AudioEvents` events | wiremock / test doubles | Nothing beyond the Rust toolchain (null audio sink) |
| **Real STT** | Real Whisper on a WAV file | wiremock | Whisper model + WAV fixture |

## Running the tests

```bash
# Run all E2E tests
cargo test e2e -- --ignored --nocapture

# Run a single scenario
cargo test e2e::basic_conversation_mocked_transcript -- --ignored --nocapture

# Run only the contractual barge-in regressions (fast feedback)
make test-barge-in
# equivalent: runs the three strict-harness tests individually with the
# barge-in discovery guard enforced
bash scripts/qa.sh test-barge-in

# Run only real-STT tests (require Whisper model + WAV fixtures)
cargo test e2e::stt_ -- --ignored --nocapture
```

> **Note:** the mocked tests do **not** need a CPAL output device: the harness
> uses `AudioOutput::null()` and `TtsEngine::Mock`. They need no LLM server,
> model, container or hardware. `make qa` runs them through the `test-e2e`
> stage, which also refuses to pass when its filter matches zero tests.

## Barge-in regression (strict harness)

The contract is `doc/stt-contract.md` P2: speech onset broadcasts BARGE_IN and
the LLM request, SentenceSplitter, TTS queue and playback are cancelled; a
`SpeechEnd` with a segment sequence no longer owned by the current logical turn
is stale and dropped.

The strict barge-in contracts run with the turn assembler disabled (legacy
mode), reproducing the historical one-segment/one-dispatch behavior. Issue #43
adds deterministic audio-event coverage for agent-owned continuations
(`agent_owned_*` in `src/audio_events.rs`) and legacy trace equivalence
(`legacy_trace_*`); those use scripted decisions and load no EOT detector.
`e2e_agent_owned_barge_in_interrupts_stream_and_tts` exercises the same strict
harness with the agent-owned assembler: the held turn is completed explicitly,
then a barge-in during streaming/synthesis must still cancel the old output and
let only the new logical turn survive.

Three `#[ignore]` tests in `src/e2e_tests.rs` lock that end-to-end. They drive
the **real** `AudioEvents::handle(SpeechStart|SpeechEnd)` path (never
`barge_in_tx` directly) and keep the same long-lived actors for both turns:

| Test | What it proves |
|------|----------------|
| `e2e_barge_in_before_first_byte_cancels_llm` | The request is pending at the server (wiremock `received_requests` barrier, not just `Thinking`); a new `SpeechStart` cancels it before the first byte, nothing is synthesized, the FSM returns to `Idle`, `play_cancel` is cleared, and the next `SpeechEnd` completes with exactly the new response (one wire request per turn, no retry). |
| `e2e_barge_in_interrupts_stream_and_tts_and_next_turn_is_clean` | With a scripted LLM streaming `Primera.`/`Segunda.` and a gated mock TTS holding synthesis, the second sentence is proven queued (sentences-channel occupancy). The barge-in drops the stream producer, clears `play_cancel`, drops the queued sentence, resets the splitter (a buffered `Tercera` must not prefix the next answer), ignores the duplicate `SpeechEnd` for the already-delivered segment, and the next turn synthesizes exactly `Nueva respuesta.` with no stale DB row. |
| `e2e_agent_owned_barge_in_interrupts_stream_and_tts` | Agent-owned mode: a held final produces no LLM request until `Complete`. After dispatch, the barge-in mid-stream/mid-synthesis drops the producer, clears `play_cancel`, drops the queued sentence, rejects the superseded segment's late final, and the new logical turn dispatches exactly one clean request/response. |

Requirements: `AudioOutput::null()`, a temporary SQLite database, wiremock and
test doubles. No model, external service, audio device or `--test-threads=1`
is needed; the mid-stream test uses `#[tokio::test(flavor = "multi_thread",
worker_threads = 2)]` because the gated mock spins on the OS thread.

Timeout policy: the strict harness (`RunningPipeline`) never returns `Ok` on a
timeout and never ignores task errors. The teardown aborts the long-lived
actors; it does not emit another barge-in or treat actor termination as
evidence about the interruption.

### Legacy barge-in scenarios (not contractual)

The older `barge_in_*` scenarios still guard regressions such as partial-save
behavior and stress handling, but they inject `barge_in_tx` directly and use
sleeps, so they are **not** the contract proof. In particular:

- `barge_in_during_tool` does not register or run a tool; it does not cover
  tool execution.
- `barge_in_during_speaking_playing` does not guarantee that playback is
  active; physical ring-buffer cancellation remains covered by the unit test
  `seneschal_core::audio::output::tests::barge_in_interrupts_audio_even_when_output_ring_is_full`.
- `e2e_deep_worker_survives_barge_in` remains the deliberate carve-out: a
  dispatched deep-worker task is detached and keeps running; only a pending
  launch is cancelled.
- `e2e_deep_task_control_is_foreground` covers the non-barge-in task flow:
  `deep_task_control` is a foreground tool, `status` reports the live task, and
  cancelling one id stops exactly that task.


## Latency benchmark (issue #59)

`latency_voice_turn_p50_p95_budgets` replaces the old sleep-based
`latency_transcript_to_tts_under_1500ms` scenario. It waits on real
`PipelineEvents` latency markers (`VadOnset`, `Commit`, `FirstLlmToken`,
`FirstSentence`, `FirstSynthesisChunk`, `FirstAudioCallback`) over repeated
turns and asserts p50/p95 budgets. See
[`voice-quality-evaluation.md`](voice-quality-evaluation.md).

## Test scenarios

### Mocked transcript tests (no Whisper needed)

| Test | What it verifies |
|------|-----------------|
| `basic_conversation_mocked_transcript` | LLM response reaches TTS and is saved to DB |
| `empty_transcript_is_discarded` | Empty STT output → no LLM call, no DB write |
| `ambient_mode_discards_utterance_without_wake_word` | Ambient mode silences the bot when wake word is absent |
| `ambient_mode_responds_when_wake_word_present` | Ambient mode lets through utterances containing the wake word |
| `ambient_mode_responds_to_any_of_multiple_wake_words` | Multiple wake words (issue #228): any configured word lets the utterance through |
| `ambient_mode_discards_utterance_matching_no_wake_word` | Multiple wake words (issue #228): transcript matching none is discarded |
| `e2e_conversation_mode_tools_are_authoritative_and_silent` | Issue #5: `get_conversation_mode` reads the shared handle and full wake-word list, `set_conversation_mode` switches it, and neither tool synthesizes speech or appends chat turns |
| `e2e_partial_transcript_is_diagnostic_only` | Issue #28: typed partials (including a rewrite) publish only `stt_partial` on Control — zero LLM requests, no TTS/sentences, no DB row and no turn commit; a stale partial from segment 1 is absent after segment 2 starts; only the authoritative final drives the normal turn |
| `multi_sentence_response_splits_into_sentences` | SentenceSplitter emits ≥ 2 TTS chunks for a multi-sentence reply |
| `db_persists_multiple_turns` | DB accumulates 2 assistant messages across 2 pipeline calls |

### Real STT tests (require Whisper + WAV fixtures)

| Test | What it verifies |
|------|-----------------|
| `stt_transcribes_wav_file` | Whisper produces a non-empty transcript for `tests/fixtures/hola.wav` |
| `full_pipeline_wav_to_db` | WAV → Whisper → mock LLM → DB: full pipeline with real STT |

## WAV fixture requirements

Whisper requires **16kHz mono** WAV files. Use the scripts below to record or convert.

### Recording on macOS

```bash
# Record 5 seconds of audio (say "Hola, ¿qué hora es?" while it records)
sox -d -r 16000 -c 1 tests/fixtures/hola.wav trim 0 5

# Or with ffmpeg from mic input (macOS default device index is usually 0)
ffmpeg -f avfoundation -i ":0" -t 5 -ar 16000 -ac 1 tests/fixtures/hola.wav
```

### Converting an existing file

```bash
ffmpeg -i input.m4a -ar 16000 -ac 1 tests/fixtures/hola.wav

# Verify the output
soxi tests/fixtures/hola.wav   # should show: Rate=16000, Channels=1
```

### Required fixtures

| File | Content | Used by |
|------|---------|---------|
| `tests/fixtures/hola.wav` | "Hola, ¿qué hora es?" | `stt_transcribes_wav_file`, `full_pipeline_wav_to_db` |

Additional fixtures can be added for tool-call or ambient-mode scenarios as those tests are written.

## Environment variables for STT tests

```bash
# Path to the Whisper GGML model (default: models/ggml-large-v3-turbo.bin)
export WHISPER_MODEL=models/ggml-large-v3-turbo.bin

cargo test e2e::stt_ -- --ignored --nocapture
```

If the model file or WAV fixture is missing, the tests print a `SKIP:` message and exit cleanly — they do not fail.

## Architecture

```
src/e2e_tests.rs          ← test module (declared via #[cfg(test)] mod in main.rs)
tests/fixtures/           ← pre-recorded WAV files (gitkeep, record manually)
```

### What the harness does

1. Starts a wiremock HTTP server to stand in for the LLM server (mlx-lm / oMLX).
2. Creates a `TtsEngine::Mock` that captures synthesized sentence text instead of playing audio (optionally gated, to hold synthesis open during a barge-in).
3. Opens a real SQLite database in a `tempfile::TempDir`.
4. For legacy scenarios, injects the transcript directly into the pipeline tasks; for the contractual barge-in tests, drives `AudioEvents::handle(SpeechStart|SpeechEnd)` with persistent audio-loop state (`AudioEventsTestContext`).
5. Asserts on captured TTS sentences, FSM state, Control events, wire requests and DB rows. The strict `RunningPipeline` harness treats every timeout as an error and aborts its actors in teardown without sending extra barge-ins.

### Why not temperature=0 against a live LLM server?

wiremock is more reliable: it defines exactly what the LLM says, requires no external process, and never varies across model versions. Temperature=0 is useful for manual smoke-testing but not for automated assertions.
