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

`VoiceController::run` selects on an optional deadline. When it expires,
`tick_turn_policy()` commits the turn. There is no polling loop.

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

The scorer is optional. A missing model, a SHA mismatch or a build without the
feature falls back to the timing-only policy with a warning. `make qa` never
loads a model.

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

[final pause, 900 ms pass]
  policy: Commit
LLM receives: "Quiero contarte una cosa importante"
```

If the user resumes after the grace, the first turn has already been
dispatched. That is a deliberate hard cap: the assistant cannot wait forever.
`TURN_MAX_HOLD_MS` bounds it.

## Files

- `src/voice/policy.rs` — pure policy and unit tests.
- `src/voice/eot.rs` — optional Smart Turn adapter (`eot-smart-turn`).
- `src/voice/controller.rs` — wiring, timer branch and tests.
- `crates/seneschal-common/src/config.rs` — config fields and env parsing.
- `seneschal.pro.toml` — defaults.

## Out of scope (next iterations)

- Backchannel audio during a hold.
- Re-engage prompt after a long hold.
- Speculative LLM generation before the commit.
- Adaptive EMA of the user's pause distribution.
- Adaptive interruption (backchannel vs real barge-in).

These are deliberately not in this change: they add models/audio and need
their own evaluation. The current change is the structural fix: acoustic
segments no longer equal conversational turns.
