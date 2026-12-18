# Conversational turn policy

**Status:** implemented
**Date:** 2026-12-07
**Branch:** `feat/conversational-turn-policy`
**Related:** [stt-contract.md](../stt-contract.md), [end-of-turn-detection.md](../end-of-turn-detection.md), [eot-evaluation.md](../eot-evaluation.md)

## Problem

The VAD owns acoustic boundaries, but a silence is not a turn. A user who
pauses to think after "quiero contarte..." must not be interrupted just
because the local VAD closed the segment. The historical controller dispatched
every `SpeechEnd` immediately, so a conversation with thinking pauses became a
sequence of short, disjoint answers.

## Design

The production hot path (`VoiceController`) now separates three identities:

- **Acoustic segment**: `segment_seq`, owned by the VAD/ASR.
- **Logical turn**: the first segment sequence, which stays open across
  intra-turn pauses.
- **LLM turn**: `CONTROLLED_TURN_BASE | logical_turn_id`, allocated only when
  the policy commits.

`voice::policy::TurnPolicy` is a pure state machine. It is driven by:

- `on_start(seq)` — a renewed onset continues the held turn and cancels the
  commit timer.
- `on_final(seq, text, audio, is_active, eot_p, now)` — an authoritative final
  is added to the logical turn. The policy computes a deadline.
- `on_empty_final` / `on_abort` — remove a segment; re-arm the timer if a
  previous segment is still held.
- `tick(now)` — dispatch when the deadline expires.

`VoiceController::run` selects on the earliest of three deadlines: commit,
backchannel and interruption. `handle_timer()` services whichever is due.
There is no polling loop.

### Profiles

| `TURN_POLICY` | Grace | Max hold | Use case |
|---|---:|---:|---|
| `legacy` | 0 | 0 | Historical one-segment/one-turn behavior |
| `command` | ≤ 300 ms | ≤ 1500 ms | "dime la hora", tool commands |
| `conversation` | 900 ms | 3000 ms | Long conversations and thinking pauses |
| `dictation` | ≥ 1500 ms | ≥ 4000 ms | Monologues and dictation |

`conversation` also recognizes short direct requests ("dime la hora", "busca
en internet", "¿qué hora es?") and applies the `command` bounds to that turn.
This keeps commands snappy without forcing the whole session into `command`.
Conversational openings ("quiero contarte...") keep the patient profile.

### EOT probabilities

When `EOT_MODEL_PATH` + `EOT_MODEL_SHA256` are configured and the binary is
built with `--features eot-smart-turn`, the controller scores each closed
segment with Smart Turn v3.2:

- `p >= TURN_EOT_P_HIGH`: commit after the short grace.
- `p <= TURN_EOT_P_LOW`: hold until the max hold.
- between: hold for the midpoint.
- no scorer: use the grace unless the transcript has an obviously incomplete
  tail (conjunction/preposition/article), then use the max hold.

The scorer is **required** in the installer and desktop model manager: Smart
Turn is part of the model catalog and the first-run wizard cannot continue
without it. A source build without the feature, or a runtime with a missing
model/SHA mismatch, falls back to the timing-only policy with a warning.
`make qa` never loads a model.

`TurnPolicy` can overlap the ASR decode with the **short, high-confidence**
commit grace (`TURN_OVERLAP_ASR_GRACE`, default off). The overlap applies only
when EOT is in the high band, the transcript is complete, there is no explicit
wait and the grace is below the profile's max hold. The deadline is anchored at
the acoustic close; if it has already elapsed when the authoritative final
arrives, the turn commits immediately. Mid/low EOT, incomplete tails, explicit
waits and max-hold/re-engage turns keep the historical post-final wait. The
option is restart-tier and reversible to `false`.

Legacy providers emit `SpeechEvent::EotCandidate` at `SegmentReady`, before the
final ASR decode. The controller starts the scorer at that acoustic close and
caches the probability per `segment_seq`; `SpeechEnd` consumes it. The Nemotron
runtime starts the same scan at `UtteranceReady`, so the audio judge no longer
waits for the transcript. If the final arrives first, it consumes that same
in-flight scan rather than changing the decision cutoff.

Command-timed turns never re-engage. This includes direct requests detected
inside `conversation`, which use the command bounds from `looks_like_direct_request`.

Speaker verification is precomputed after an accepted final, during the turn
hold. It runs read-only; only the finally dispatched representative (longest)
segment applies its identity to the `ContextLens`, preserving the previous
single-verification semantics while hiding the embedding cost inside the hold.

### Backchannel and re-engage

While a turn is held in a **real max hold** (low EOT, incomplete tail, explicit
wait) longer than `TURN_BACKCHANNEL_MS` and before its commit deadline, the
controller plays a short listener signal (`Mmm.`) through
`voice::backchannel::BackchannelPlayer`. Confident short-grace holds do not
emit it. It is best-effort, one per logical turn, and does not allocate an LLM
turn or touch the FSM.

`deadline_is_max` is a classification of *why* a turn waits, not the numeric
equation `delay >= max_hold`: an adaptive grace that has grown to the max hold
must not turn a high-EOT complete final into a max-hold/re-engage wait.

If a real max hold expires and the profile is `conversation`/`dictation`, the
controller plays `REENGAGE_PHRASE` and grants `TURN_REENGAGE_HOLD_MS` more
**only when the phrase actually started playing**. If playback is skipped
(disabled, muted, or another backchannel is still active), the turn commits
at the max hold instead of granting a silent extra wait. `command` and
`legacy` never re-engage.

### Adaptive interruption

With `INTERRUPTION_MODE=adaptive`, an onset while the assistant is speaking or
thinking does **not** cancel immediately. The controller keeps the FSM in
`Speaking`/`Thinking`, starts a short timer, and waits for the transcript:

- empty transcript or a short affirmative (`sí`, `mm-hm`, `vale`, `ok`):
  treated as a backchannel/noise; the assistant keeps speaking and the segment
  does not become a user turn;
- anything else (`no`, `espera`, a full sentence): real interruption; the
  assistant is cancelled on the transcript;
- no transcript before `INTERRUPTION_MIN_MS`: real interruption; cancel.

`INTERRUPTION_MODE=vad` restores the historical cancel-on-onset behavior.
The timeout is the trade-off: a transcript that arrives after cancellation is
discarded, because resuming cancelled TTS would require replaying the response.
Backchannels are expected to be short and finish before this window.

While the probe is open the FSM keeps `Thinking`/`Speaking`, but the TUI bar
shows `Listening` so the user gets immediate feedback. When the probe is
resolved as backchannel/noise — including a segment aborted with
`UnconfirmedOnset` — the controller re-publishes the FSM phase to the TUI
(`THINKING`/`SPEAKING`). Without that restore, speaker echo or a cough at the
start of playback left the bar on `LISTENING` for the rest of the response. If
the adaptive timer already cancelled the assistant, the controller does not
restore the phase: `tts_task` owns the final `Idle`.

### Adaptive grace

With `TURN_ADAPTIVE_ENABLED`, a natural continuation onset contributes the
observed pause (`last_final → next onset`) to an EMA. After three samples, the
conversational grace becomes `EMA + TURN_ADAPTIVE_MARGIN_MS`, clamped to the
configured `[grace, max_hold]`. The adjustment is session-local: no model and no
recorded corpus.

Onsets that arrive after a backchannel or re-engage signal are excluded: that
gap includes playback time and the granted extra hold, so counting it would
teach the controller a spurious long pause. Even if the learned grace reaches
the max hold, high-EOT complete finals keep their short-grace semantics and do
not trigger re-engage.

### Explicit wait

The final transcript may contain an explicit request for time (`déjame
pensar`, `un momento`, `let me think`, ...). The policy then holds for
`TURN_EXPLICIT_WAIT_MS` instead of the normal grace.

## Tuning

Keep `VAD_SILENCE_MS` in the 250–350 ms range: it is the acoustic segment
close, not the turn commit. The conversational wait is
`VAD close + TURN_COMMIT_GRACE_MS`. A 600 ms VAD close plus a 900 ms grace
means ~1.5 s before the assistant starts, which is usually too slow even for
conversation.

For a command-heavy session, use `TURN_POLICY=command`. For the default
`conversation` profile, short direct requests already use the command bounds,
so both styles coexist without a global mode switch.

## Behavior example

```text
User: "Quiero contarte"        [VAD closes]
  policy: Hold (p low or 900 ms grace)

User: "una cosa importante"    [new onset]
  policy: on_start cancels the deadline; segment joins the same turn

[1.5 s of hold] policy: play "Mmm." (soft listener signal)
[max hold]      policy: play "¿Quieres continuar?" and grant a second wait
[second wait]   policy: Commit
LLM receives: "Quiero contarte una cosa importante"
```

If the user resumes after the grace, the first turn has already been
dispatched. That is a deliberate hard cap: the assistant cannot wait forever.
`TURN_MAX_HOLD_MS` bounds it.

## Files

- `src/voice/policy.rs` — pure policy, turn timing and unit tests.
- `src/voice/eot.rs` — optional Smart Turn adapter (`eot-smart-turn`).
- `src/voice/backchannel.rs` — short listener signals outside the FSM.
- `src/voice/controller.rs` — wiring, timers and tests.
- `crates/seneschal-common/src/config.rs` — config fields and env parsing.
- `seneschal.pro.toml` / `seneschal.dev.toml` — defaults.

## Out of scope (next iteration)

- **Speculative LLM generation before commit.** It needs a provisional-turn
  protocol (LLM, session/DB, sentence splitter and TTS holding) so a discarded
  draft never pollutes history. This change deliberately commits only final
  logical turns; the latency is bounded by the grace, not by a speculation
  layer.

The structural fix is complete: acoustic segments no longer equal
conversational turns.
