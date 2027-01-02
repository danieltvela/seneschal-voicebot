# Voice quality evaluation and regression budgets (issue #59)

**Status:** deterministic infrastructure is implemented and tested. Real
consented ES/EN recordings, human-adjudicated labels, a pinned-model run and
real acoustic hardware evidence remain **human-blocked**. Synthetic fixtures
validate format, hashing, WER/CER, Wilson intervals, reporting and budget
plumbing only; they are never human evaluation evidence.

## Golden corpus contract

The golden corpus lives in a directory with `golden.json` (schema v1):

```text
golden.json                 # corpus version, storage policy, synthetic flag, recordings
sessions/<id>.wav           # synthetic fixtures only in git
sessions/<id>.json          # optional EOT session metadata
labels/<id>.json            # optional EOT human turn/pause labels
traces/<id>.jsonl           # optional EOT recorded production trace
```

Each `recording` contains:

- `recording_id`, frozen `split` (`calibration` / `validation` / `test`),
  `language` (`es` / `en` / `mixed`), `profile` (`command` / `conversation`) and
  `microphone_condition`;
- `audio_sha256` (always required) and, for committed deterministic fixtures,
  `audio_path` relative to the corpus directory. Optional `duration_ms` and
  consent provenance (`granted`, `participant_id`, `basis`);
- the human/reference `transcript`;
- `hypotheses`: one transcript per evaluated ASR model/release, with
  `model_id` and optional pinned `model_sha256`;
- `barge_in`: observations with `kind`
  (`genuine_interruption` / `backchannel` / `filler` / `noise`),
  `expected_cancel`, `observed_cancel`, optional `onset_to_stop_ms` and model
  id;
- optional `eot_session_id` cross-referencing a session in the standard
  `crates/seneschal-eot` corpus format (`corpus.json`, `sessions/`, `labels/`,
  `traces/`).

### Real audio storage (never committed)

Consented real recordings and human labels belong in a human-approved private
immutable store outside git, for example `GOLDEN_CORPUS_DIR` /
`EOT_CORPUS_DIR`. The committed manifest may omit `audio_path` while still
pinning `audio_sha256`, reference transcripts, consent basis and model
hypotheses. Do not commit real audio, private transcripts, credentials or
participant identifiers. The committed `fixtures/golden` corpus is explicitly
marked `"synthetic": true` and contains synthetic tones only.

Validation rejects wrong schema/versions, empty coverage metadata, missing
consent provenance, malformed SHA-256 values, audio hash mismatches for present
files, duplicate recording/case ids, and inconsistent barge-in expectations.
`--require-complete` additionally requires ES and EN, both profiles, two
microphone/noise conditions and every barge-in kind.

## Metrics and reports

`golden-report` emits Markdown and optional JSON per model/release:

- **WER/CER**: lowercase/punctuation/whitespace-normalized token and
  character edit distance (`S+D+I`) over reference units, plus per-model
  counts. Every rate carries a Wilson 95% interval; exact-match is a
  `CountRate` with Wilson bounds.
- **False cut**: recorded production final during a labeled `hold` pause,
  reported as `CountRate` with Wilson 95%.
- **Potential false respond**: a false cut whose recorded final was usable and
  whose `.completed` receipt arrived by the end of the pause; reported as a
  Wilson-bounded rate when trace evidence exists, otherwise `unknown` (never
  fabricated as zero error).
- **Barge-in/backchannel**: genuine interruption cancellation rate, suppressed
  or delayed genuine interruptions (`observed_cancel=false` or stop latency >
  600 ms), non-genuine false-cancel rate and per-kind Wilson intervals,
  p50/p95 onset-to-stop latency and raw n.
- **EOT**: recorded-production hold/EOT denominators, false-cut and
  potential-false-respond rates, and recorded ASR-final latency (last spoken
  sample to `.completed` receipt), separate from detector/policy latency.
- **Evidence status**: `synthetic_fixture`, `insufficient_evidence` or
  `evaluated`. Synthetic/partial reports explicitly say **INSUFFICIENT
  EVIDENCE**.

## Regression budgets and jobs

The versioned budgets live in `scripts/voice-quality-budgets.json` (schema v1):
per-model `max_wer`, `max_cer`, `min_exact_match_rate`, barge-in/EOT error and
suppression bounds, onset-to-stop p50/p95 budgets, plus the barrier latency
budgets used by the deterministic mock e2e test. Unknown models fall back to
`default`; missing fields do not gate.

`scripts/eval-voice-quality.sh` (also `make test-eval`) runs in CI:

1. deterministic synthetic golden validation, report and budget gate;
2. `seneschal-eot` tests;
3. the barrier-based voice latency p50/p95 test;
4. when `GOLDEN_CORPUS_DIR`/`EOT_CORPUS_DIR`/`EOT_MODEL_PATH` are supplied by a
   private runner, validates the real corpus with `--require-complete`, writes
   per-model/release reports under `target/voice-quality/`, applies the same
   budgets, requires real evidence and runs the pinned Smart Turn parity test.

`.github/workflows/nightly.yml` runs the deterministic job nightly and the
pinned-model/real-corpus job when repository variables point at the private
store. `.github/workflows/release.yml` gates releases on the same script.
`make qa` stays fast and never reads external models, corpora or microphones.

```bash
cargo test -p seneschal-eot
cargo run -p seneschal-eot --bin eot -- validate-golden \
  --golden crates/seneschal-eot/fixtures/golden --require-complete
cargo run -p seneschal-eot --bin eot -- golden-report \
  --golden crates/seneschal-eot/fixtures/golden \
  --budgets scripts/voice-quality-budgets.json
make test-eval

# Real private corpus (not committed):
GOLDEN_CORPUS_DIR=/private/immutable/golden \
  bash scripts/eval-voice-quality.sh
```

## EOT activation requires evidence

The #42/#44 evaluation is still NO-GO / insufficient evidence. Therefore:

- the embedded defaults and `install.sh` use conservative `turn_policy =
  "legacy"` and `interruption_mode = "vad"`;
- the Smart Turn model is **not** installed or activated by default
  (`SENESCHAL_ENABLE_EOT=1` is an explicit opt-in);
- `EOT_MODEL_PATH`/`EOT_MODEL_SHA256` alone do not activate the scorer:
  `EOT_ACTIVATION_ENABLED=1` (restart tier, non-secret, schema-validated
  boolean) is also required; without it the runtime logs that audio EOT scoring
  is disabled and stays on the timing-only/legacy path;
- `seneschal_help` (`action=capabilities`) reports both the activation flag
  and whether a pinned model is configured, and the user guide explains the
  evidence requirement.

Do not enable `EOT_ACTIVATION_ENABLED` or promote conversational/adaptive
defaults until a real consented ES/EN golden report is published per
model/release and passes the agreed budgets with human approval.

## Latency barriers

The old sleep-based `latency_transcript_to_tts_under_1500ms` test was replaced
by `latency_voice_turn_p50_p95_budgets` in `src/e2e_tests.rs`. `PipelineEvents`
emits read-only `LatencyEvent` markers for real pipeline stages: `VadOnset`,
`Commit`, `FirstLlmToken`, `FirstSentence`, `FirstSynthesisChunk` and
`FirstAudioCallback` (plus `TurnDone` reserved). The test drives the real
`AudioEvents` path and waits on each stage event, collecting repeated turns and
asserting nearest-rank p50/p95 budgets; it contains no fixed measurement
sleeps. Production diagnostics keep the `performance` log targets and the
actual device `first_sample_at`; with the null test sink the first chunk
accepted by the sink is the deterministic callback barrier.

## Acoustic barge-in limitation

The project has **no software AEC**. Deterministic tests prove control-plane
cancellation (VAD onset → BARGE_IN → LLM/TTS stop, queue drop, stale discard)
and headless output cancellation, but they do not prove loudspeaker echo
behavior. Acoustic barge-in with a real microphone and speaker remains
unverified until a person runs a controlled loopback/real-hardware session on
consented ES/EN recordings and reports:

- device/output configuration (headset vs loudspeaker, distance, volume);
- genuine-interruption stop latency p50/p95;
- backchannels/fillers that incorrectly cancel playback;
- echo-triggered false barge-ins and false cuts.

The desktop speaker/microphone/loopback diagnostics and `VOICE_CAPTURE_DIR`
alignment capture can make that manual session repeatable, but they are not
automated evidence and are never required by `make qa`.

## Remaining human blockers

1. Consented real ES/EN (and code-switching) recordings in a private immutable
   store, with frozen session/speaker splits agreed before scoring.
2. Human-adjudicated EOT turn/pause labels and barge-in/backchannel labels.
3. Real ASR hypotheses per pinned model/release and a pinned Smart Turn model
   hash; currently only synthetic hypotheses exist.
4. Human-approved quality/latency budgets for real hardware and the go/no-go
   decision that may enable EOT activation or conversational defaults.
5. Real microphone/speaker acoustic barge-in evidence (including echo
   conditions) or a documented controlled loopback result.
