# EOT #42 — Smart Turn v3 result

**Result: NO-GO / INSUFFICIENT EVIDENCE.**

The deterministic evidence pipeline, replay harness, baselines, metrics, passive
recorder, shadow state/worker and opt-in Smart Turn v3 preprocessing/adapter are
implemented and tested. This is **not** a detector-selection result.

## What is missing (human/reference-host inputs)

1. Consented real-microphone ES/EN/code-switching recordings, with a decision
   on private/public immutable storage.
2. Human-adjudicated turn/pause labels covering short commands, complete
   clauses + thinking pauses, comma pauses, filled pauses, self-corrections,
   long monologues and code-switching.
3. Frozen session-group splits agreed before inspecting detector scores.
4. The pinned `smart-turn-v3.2-cpu.onnx` artifact and its Hugging Face commit /
   SHA-256 (not committed and not downloaded by QA).
5. Human-approved latency/error/resource criteria for a go/no-go decision.
6. A reference-host run for CPU/memory and ASR/TTS interference measurements.

No corpus version or model hash can be reported honestly yet: no real corpus or
pinned artifact was supplied in this run.

## What was built and verified

- Versioned corpus manifest/session/label/trace schemas with WAV/hash,
  consent/finalization, interval and coverage validation.
- Sample-clocked replay: one immutable candidate schedule, byte-identical
  causal PCM for every adapter, stale/superseded marking, saved raw predictions.
- `recorded_production_nemotron` and `fixed_silence_reference` baselines.
- False-cut/potential-false-respond denominators, nearest-rank p50/p95,
  missing/timeout counts, stratification and Wilson intervals, calibration-only
  threshold selection.
- Streaming bounded PCM16 recorder; recording default-off and hard-error on
  missing consent/configuration.
- Default-off EOT shadow worker with bounded `try_send`, JSONL observations,
  detector error/panic gaps, and fake-server proof that the `SpeechEvent` stream
  is identical with shadow off/on.
- Smart Turn current-turn 8 s context, zero left-padding, Whisper-compatible
  log-mel `[1, 80, 800]` features, SHA-256-gated CPU ONNX adapter behind the
  opt-in `smart-turn` feature. Vendor accuracy/timing claims remain hypotheses.

## Evidence status by criterion

| Criterion | Status |
|---|---|
| Corpus + labels versioned and replayable | Format, validator, synthetic fixtures and passive recorder implemented; real corpus absent |
| Same audio/decision points for baselines and detectors | Locked by deterministic replay tests |
| Shadow never changes runtime behavior | Locked by fake-server equivalence + gate action tests |
| Written result selects detector/thresholds or no-go | This document: no-go |
| Existing QA/STT contract suites stay green | Verified locally with `make qa` |

## Reproduction

```bash
cargo test -p seneschal-eot
cargo test -p asr
make qa
```

After a real corpus/model are supplied:

```bash
cargo run -p seneschal-eot --bin eot -- validate-corpus --corpus "$EOT_CORPUS_DIR" --require-complete
cargo run -p seneschal-eot --bin eot -- report --corpus "$EOT_CORPUS_DIR"
```
