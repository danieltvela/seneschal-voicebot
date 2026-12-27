# Conversational turn policy

**Status:** implemented
**Date:** 2026-12-19
**Related:** [stt-contract.md](../stt-contract.md), [end-of-turn-detection.md](../end-of-turn-detection.md)

## Problem

The VAD owns acoustic boundaries, but a silence is not a turn. A user who
pauses to think after "quiero contarte..." must not be interrupted just
because the local VAD closed the segment.

Earlier versions added a fixed grace **after the ASR final**, listener signals
(`Mmm.`), a re-engage prompt (`¿Quieres continuar?`), a pause EMA and lexical
command classification. Those additions accumulated latency, could cancel
the assistant before Parakeet's partial transcript arrived, and treated real
answers such as "sí" as noise. They have been removed from the hot path.

## Design

`VoiceController` separates three identities:

- **Acoustic segment**: `segment_seq`, owned by the VAD/ASR.
- **Logical turn**: the first segment sequence, which stays open across
  intra-turn pauses.
- **LLM turn**: `CONTROLLED_TURN_BASE | logical_turn_id`, allocated when the
  policy commits.

`voice::policy::TurnPolicy` is a pure state machine. It is driven by:

- `on_start(seq)` — a renewed onset continues the held turn and cancels the
  commit timer.
- `on_final_at(seq, text, audio, is_active, eot_p, timing)` — an authoritative
  final is added to the logical turn. `timing.speech_end_at` is the estimated
  instant of the last spoken sample.
- `on_empty_final` / `on_abort` — remove a segment; re-arm from the remaining
  segment timing.
- `tick(now)` — dispatch when the deadline expires.

### Speech-end budget

The commit budget is a **total budget anchored at `speech_end_at`**, not an
extra wait after the ASR result:

```text
speech_end_at ── VAD close ── ASR decode ── final ──► dispatch when budget elapsed
```

The controller anchors at the exact speech end reported by the detector:
`UtteranceReady` and legacy `EotCandidate` carry the segment's
`trailing_silence`, and `speech_end_at` is derived by subtracting that silence
from the acoustic close. It no longer guesses the end from an amplitude ratio,
which could count a soft speech tail as silence and consume the budget early.
When a renewed onset ends as an aborted/unconfirmed noise event, or an empty
final arrives, the commit grace restarts from that noise event instead of
dispatching the preceding fragment immediately. Therefore VAD silence/post-roll
and ASR latency already consume the commit budget.

| `TURN_POLICY` | Budget use |
|---|---|
| `legacy` | One acoustic segment = one turn (historical behavior). |
| `command` | Explicit short profile: grace ≤ 300 ms, max hold ≤ 1500 ms. |
| `conversation` | Grace `TURN_COMMIT_GRACE_MS` (2000 ms), max hold `TURN_MAX_HOLD_MS` (3500 ms). |
| `dictation` | Grace ≥ 1500 ms, max hold ≥ 4000 ms. |

There is no automatic "direct request" classification by keywords. A normal
question starting with «qué», «cómo» or containing «ahora» is not silently
switched to command timing. `TURN_OVERLAP_ASR_GRACE` is deprecated: anchoring
at speech end makes overlap behavior always active.

### EOT probabilities

When `EOT_MODEL_PATH` + `EOT_MODEL_SHA256` are configured and the binary is
built with `--features eot-smart-turn`, the controller scores each closed
segment with Smart Turn v3.2 (started at the acoustic close):

- `p >= TURN_EOT_P_HIGH`: use `TURN_COMMIT_GRACE_MS` measured from
  `speech_end_at`; high confidence never bypasses the grace by itself.
- `p <= TURN_EOT_P_LOW`: wait up to `TURN_MAX_HOLD_MS` measured from
  `speech_end_at`.
- between: wait halfway between `TURN_COMMIT_GRACE_MS` and
  `TURN_MAX_HOLD_MS` from `speech_end_at`.
- no scorer: use `TURN_COMMIT_GRACE_MS` from `speech_end_at`.

No text-tail heuristic overrides the scorer. The scorer remains optional in
source builds and the installer/desktop model manager still requires it.
Until the scorer has a corpus-validated calibration, a high score only avoids
the longer maximum hold; it does not trigger an instant answer to an
intra-turn pause. The scorer remains read-only evidence for future tuning.

### Partial-confirmed EOT (removed)

When live partials are available (`STT_REALTIME_PARTIALS` for Nemotron or the
legacy live path), the controller keeps a `StablePrefixTracker` for
interruption classification and private speculation. A lexically matching
partial no longer shortens the turn decision: the authoritative final always
obeys the normal commit budget. Real-session logs showed that VAD silence
(600 ms), post-roll (200 ms) and ASR latency already consume about one second
from `speech_end_at`, so the previous 800 ms grace was exhausted before the
final arrived and even a complete-looking partial dispatched mid-sentence
pauses. Partials still cannot create a turn or enter history without the
final.

### Explicit wait

If the final is a short, exact request for time («déjame pensar», «espera un
momento», «let me think»), the turn is held **silently** with no deadline, no
listener signal and no commit of the fragment. When the user resumes, the new
segment joins the same logical turn and normal timing is recomputed. Matching
is intentionally narrow to avoid false positives such as «no tengo un momento»
or «no sé cómo explicarlo».

### Adaptive interruption and ducking

`INTERRUPTION_MODE=adaptive` ducks active playback immediately at
`SpeechStart` through `AudioOutput`'s shared duck flag (20% gain in the device
callback). The controller then uses **live partials from Parakeet** to classify
the onset before the final:

- a neutral filler (`mmm`, `mhm`, `ajá`) keeps the assistant ducked but does
  not cancel it; if the final is filler-only or empty, the segment is discarded
  and playback resumes at normal gain;
- an explicit stop instruction (`para`, `cállate`, `stop`, etc.) cancels from
  a single parsed word; otherwise at least three words in a partial cancel;
- one- or two-word fragments (`sí`, `no`, `vale`, `yeah`, noisy English
  partials such as `It is`) keep playback ducked until another partial or the
  authoritative final confirms it. A short fragment is never cancelled
  irreversibly by a noisy partial revision.

Affirmative words are never discarded as backchannels: they can be the answer
to the assistant's question, and a confirmed final ("sí", "no") cancels the
assistant and proceeds as a normal user turn. A confirmed final cancels even
when no partial preceded it. With Nemotron (no partials), ducking still occurs
at onset but cancellation and the lone-word decision happen when the final
arrives. `INTERRUPTION_MODE=vad` restores immediate cancel-on-onset.

### Backchannels, re-engage and EMA removed

The controller no longer emits `Mmm.`, `¿Quieres continuar?` or a periodic
processing tone. It no longer runs an in-session pause EMA. The legacy config
fields remain parseable for compatibility and default to disabled.

## Files

- `src/voice/policy.rs` — pure policy, speech-end budget and unit tests.
- `src/voice/eot.rs` — optional Smart Turn adapter.
- `src/voice/controller.rs` — wiring, ducking, partial-based interruption, timers.
- `crates/seneschal-core/src/audio/output.rs` — real-time playback ducking.
- `src/voice/mod.rs` — pipeline stage wiring.
- `crates/seneschal-common/src/config.rs` — config fields and env parsing.
- `seneschal.pro.toml` / `seneschal.dev.toml` — defaults.

## Streaming cascade extension

Phase 1/2 of the streaming cascade is documented in
[`48-streaming-cascade.md`](48-streaming-cascade.md): live partials, stable
prefix tracking, clause-level TTS and private speculation with private
pre-synthesis. Partial tracking feeds interruption classification and private
speculation only; it never shortens the commit budget. Speculation is invisible
until an exact lexical final match; a new cue or barge-in discards in-flight
work.

## Out of scope

- **Acoustic echo cancellation (AEC)**: the project targets hardware AEC or
  headphones; adaptive ducking reduces but does not remove echo.
- **Native full-duplex speech-to-speech** models: the cascade remains the
  production architecture.
- **Corpus-validated Smart Turn calibration** (see `doc/eot-evaluation.md`).
