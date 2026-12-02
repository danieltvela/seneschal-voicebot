# EOT evaluation — corpus, replay and shadow observations (issue #42)

**Status:** evidence pipeline implemented; evaluation result is **NO-GO /
INSUFFICIENT EVIDENCE** until consented real recordings and human-adjudicated
labels exist. See [`tasks/eot-42-smart-turn-result.md`](../tasks/eot-42-smart-turn-result.md).

This document defines the contract implemented by `crates/seneschal-eot`. It is
diagnostics/evidence only: it does not change LLM dispatch, barge-in, TTS,
history, Active/Ambient behavior or turn policy.

## Consent and storage

Recording is **off by default**. `EOT_RECORDING_ENABLED=1` requires all of:

- `EOT_CORPUS_DIR`, `EOT_SESSION_ID`, `EOT_PARTICIPANT_ID`,
  `EOT_CONSENT_BASIS`, `EOT_SPLIT`, `EOT_LANGUAGE`, `EOT_PROFILE`,
  `EOT_MIC_CONDITION`;
- `EOT_CONSENT=granted` (explicit consent marker).

A missing value is a hard startup error. Session ids are restricted to
`[A-Za-z0-9_-]+`. Real WAV/labels belong in a human-approved private immutable
store outside git; only schemas, synthetic fixtures, manifests without sensitive
data and hashes are committed. No API keys or transcript text are serialized.
The main-loop tap receives exactly the 16 kHz mono signal consumed by STT
(after downmix/resample, before `process_audio`) and streams PCM16 to disk
through a bounded queue and a dedicated writer thread. A full queue is counted
as dropped input and invalidates the session; it never blocks audio capture.
The provider writes `traces/<session>.jsonl` for the same `EOT_SESSION_ID` on
the same fed-samples clock, so WAV samples, `SpeechStart`, probe samples and
`.completed` receipts share one time base.

## Bundle layout and schema

```text
<EOT_CORPUS_DIR>/
  corpus.json                  # schema/corpus version, revision, split policy
  sessions/<session>.wav       # immutable PCM16 mono16k
  sessions/<session>.json      # consent/device/config/hash/duration/finalized
  labels/<session>.json        # turns and every candidate pause
  traces/<session>.jsonl       # probes, SpeechStart, .completed receipt
```

Sample offsets are integer, zero-based and end-exclusive at 16 kHz. They are
the replay clock; wall time is annotation only. A `Final` trace carries both
`sample` (the `audio_processed` position, i.e. the end of the spoken audio) and
`receipt_sample` (the fed-samples clock when `.completed` arrived), plus
`active`/`stale`/`non_empty`. The receipt clock is what decision-time
availability and ASR-final latency use; never substitute `audio_processed` for
it. Every silence span of at least 100 ms is a candidate decision point labelled
`hold` or `eot`. Pause metadata
records `comma`, `thinking`, `filled`, `self_correction`, `turn_end` or `other`,
language (`es`, `en`, `mixed`), profile (`command`, `conversation`),
microphone/noise condition, and optional reviewer notes. `trigger_sample` is
the first local below-end-threshold probe, kept separately from the human
boundary; a missed live trigger is retained and reported.

Validation rejects: wrong WAV rate/channels/format, empty audio, hash mismatch,
unfinalized recordings, dropped samples, missing consent/provenance, duplicate
ids, overlapping/out-of-order/out-of-bounds intervals, pauses shorter than
100 ms, invalid labels/splits, and labels beyond the WAV. `--require-complete`
additionally fails when the coverage matrix (every language, both profiles,
every language×profile cell, every pause kind, two microphone conditions) has a
gap.

Splits are frozen **by recording session/speaker group before inspecting
scores**, never by individual pause. Threshold selection only sees
calibration/validation; the test split is evaluated once.

## Replay and adapters

`candidate_schedule` derives immutable candidates from labels and a fixed
cadence, independent of capture chunking. Each adapter receives byte-identical
causal PCM (`CausalAudio`) from the current turn only, bounded to the last 8 s.
Raw predictions are written before threshold sweeps and include audio slices,
hashes, detector identity and timing.

Two baselines are named explicitly:

1. `recorded_production_nemotron` — actual `.completed` traces joined to the
   same labelled spans; the authoritative current-behavior comparison.
2. `fixed_silence_reference` — deterministic close after `endpointing_ms`; a
   repeatable trade-off curve, **not** the server VAD implementation.

## Metric definitions

- **False cut**: a `hold` pause where a usable (non-stale, non-dropped)
  decision above threshold completes before speech resumes and within the
  reporting budget.
- **Potential false respond**: a false cut whose recorded final was active,
  non-stale and non-empty by the detector decision time, i.e. the final's
  `receipt_sample` is at or before the selected prediction's
  `completed_at_sample`. `null` if final availability is unknown. Actual
  activated false-response measurement belongs to #44.
- **Turn-completion decision latency**: last spoken sample to the decision
  timestamp, nearest-rank p50/p95, with raw n, missing and timeout counts.
  Reported both score-time and inference-inclusive.
- **ASR-final latency**: last spoken sample to the `.completed`
  `receipt_sample`, kept separate from detector inference/policy latency and
  reported as its own `asr_final_latency` p50/p95 with a missing count.
- **Stratification**: language, pause kind/duration bucket, profile and
  microphone condition, with raw denominators and Wilson 95% intervals. Empty
  strata report `(0, 1)`, never zero error.
- **Resources**: detector preprocessing/inference time, CPU, RSS, queue drops
  and measured ASR/TTS interference (manual reference-host runs only).

Budgets 300 ms and 600 ms are reporting points from the research baseline, not
a production delay. Thresholds are derived on calibration/validation, never
hard-coded from the vendor's 0.5 cutoff. The `eot report` command prints the
recorded-production baseline (hold pauses, false cuts, filtered finals, no
final) and the ASR-final p50/p95 with its sample count and missing count.

## Shadow mode

`EOT_SHADOW_ENABLED=1` starts a bounded worker fed by read-only
`UtteranceGate` observations. Observations are only active while an acoustic
turn is open: idle silence never starts inference. The detector input starts at
the current acoustic turn's start (not at the pause), bounded by the configured
8 s context, so it is byte-identical to the replay adapter for the same samples.
Every producer call is `try_send`; overflow, detector error and panic become
explicit diagnostic gaps. `stale` and `superseded` are decided when the pause
closes: a prediction whose inference completed after speech resumed is stale,
and a later score that was due before completion supersedes the earlier one.
The worker writes versioned JSONL (`eot_shadow` target) with
session/segment/pause identity, causal sample offsets, `p_turn_complete`,
detector/model hash, inference ms and stale/superseded/dropped status. It never
emits a `SpeechEvent`, Control command or pipeline frame. Default is off; with
shadow on/off the fake-server tests observe the same ordered
`SpeechStart`/partial/`SpeechEnd` stream.

The `active`/`stale` trace fields and `RecordedFinal::usable()` describe the
recorded acoustic/legacy baseline, not the logical-turn ownership decision
introduced in #43. Shadow output remains diagnostics-only and is never read by
`TurnAssembler`; #44 owns adapting fresh probabilities into `Hold`/`Complete`
decisions and any activation flag.

## Commands

```bash
cargo test -p seneschal-eot
cargo test -p asr
make qa

cargo run -p seneschal-eot --bin eot -- validate-corpus --corpus "$EOT_CORPUS_DIR"
cargo run -p seneschal-eot --bin eot -- validate-corpus --corpus "$EOT_CORPUS_DIR" --require-complete
cargo run -p seneschal-eot --bin eot -- report --corpus "$EOT_CORPUS_DIR" --out tasks/eot-42-smart-turn-result.md

# Compile-only feature checks; no model or service is read.
cargo check -p seneschal-eot --features smart-turn
cargo check --features eot-smart-turn

# Manual, only after a real corpus/model are supplied.
EOT_MODEL_PATH=/path/smart-turn-v3.2-cpu.onnx \
EOT_MODEL_SHA256=<pinned-sha256> \
  cargo test -p seneschal-eot --features smart-turn \
  -- --ignored eot_smart_turn --test-threads=1
```

`make qa` must not read `EOT_CORPUS_DIR`, `EOT_MODEL_PATH`, credentials,
microphones, Nemotron, Magpie or an LLM.

## Smart Turn v3 adapter

The adapter is behind the opt-in `smart-turn` feature (never default/`full`).
It verifies the pinned artifact SHA-256, keeps the last 8 s / left-pads silence,
uses 16 kHz mono f32, Whisper-compatible log-mel preprocessing (`[1, 80, 800]`),
CPU execution with one inter-op/intra-op thread, and returns the model's
sigmoid probability without a second sigmoid. Model downloads never happen in
constructors, configuration or QA. Upstream BSD-2-Clause/Apache-2.0 notices must
be retained with the pinned artifact.
