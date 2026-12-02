# STT/VAD Contract

Canonical specification of the speech-to-text pipeline's observable behavior.
Every property below is locked by a named test; when changing STT providers,
models or thresholds, these are the invariants that must keep holding.

**Sources of truth:** `crates/asr/src/provider.rs` (Nemotron realtime
transport), `crates/seneschal-core/src/stt/segmenter.rs` (legacy state
machine), `crates/seneschal-core/src/stt/streaming.rs` (legacy live
transcription), `src/audio_events.rs` (pipeline-side event handling), and the
audits in `crates/seneschal-core/tests/stt_audit_contract.rs`.

## Current runtime: Nemotron realtime ASR

The executable no longer runs the in-process Silero segmenter. It opens one
persistent WebSocket to NeMo-Speech.cpp
(`/v1/audio/transcriptions/realtime`), sends PCM16LE mono, and maps server
events to the same `SpeechEvent` stream:

- VAD-driven **endpointing** runs in the server. `VAD_SILENCE_MS` is sent as
  `endpointing_ms`. A `.completed` emits `SpeechEnd`; multiple endpointing
  finals reuse the same connection.
- The Nemotron chunk is configured server-side with
  `NEMO_SPEECH_ASR_STREAMING_RNNT_RIGHT_CONTEXT` (`1` = the 160 ms default).
- Punctuation and capitalization are native to Nemotron 3.5; the client sends
  `automatic_punctuation: true`.
- Partials are typed diagnostics: every accepted `.delta` becomes
  `Speech(PartialTranscript { segment_seq, revision, text, legacy_delta })`.
  `revision` is 1-based and increases once per emitted partial within the
  transport; the next transport starts again at 1. Partials are logged under
  `asr`/`stt_shadow`, published on Control for diagnostics only, and never reach
  the LLM, tools, TTS or a turn commit. Every `.completed` remains the
  authoritative `SpeechEnd` and is logged as the endpointing trace.
- The local image recipe (`docker/magpie-tts/build-image.sh` applies
  `docker/nemotron-asr/patches/realtime-delta-transcript.patch`) adds a complete
  `transcript` snapshot to each non-final delta while leaving `delta`
  byte-identical. The provider prefers the snapshot, so
  punctuation/capitalization and earlier-text rewrites replace the accumulated
  hypothesis instead of being appended. The build fails if upstream drift makes
  the patch inapplicable. Older/unpatched images without the snapshot keep the
  suffix-append fallback and mark those partials `legacy_delta = true`; rewrite
  telemetry is then explicitly degraded (`legacy_delta_count > 0`) and must not
  be treated as faithful. No prefix heuristic is used.
- Immediately before the active `SpeechEnd`, the provider emits a
  diagnostics-only `Shadow(PartialShadowReport)` with cadence/latency, revision
  frequency/depth, changed-prefix length and last-partial-to-final distances
  (Unicode scalar-value counts). Reports are produced at actual provider
  receipt, so a lagging SSE subscriber cannot distort them. Stale old-transport
  finals (hold/resume, clear-ack recovery) publish no report.
- **Acoustic onset runs in the client.** `crates/asr/src/gate.rs` probes the
  captured audio with the shared `SpeechDetector` (`SileroDetector`, loaded
  once per session with `load_vad(VAD_MODEL, None)` on CPU) on `VAD_PROBE_MS`
  windows, using `VAD_START_THRESHOLD` / `VAD_END_THRESHOLD`. The first
  above-threshold probe emits `SpeechStart` (LISTENING + barge-in) **before**
  the stream reset, the WebSocket transport and the first `.delta`. The first
  non-empty `.delta` for the same acoustic segment reuses that sequence; it can
  never emit a second start. This is the Nemotron equivalent of contract P1:
  the ASR endpoint has no speech-start event, so the local detector supplies
  it.
- If `VAD_MODEL` is missing/unloadable (or `STT_GATE_ENABLED=0`), the provider
  logs a warning and uses the explicit amplitude fallback
  (`STT_ONSET_PEAK` / `STT_ONSET_END_PEAK` on 100 ms chunks). A silent fallback
  is forbidden: a missing model must not look like a fixed onset.
- The hold window is also detector-driven: while a turn is open, probes below
  the end threshold accumulate silence and `STT_HOLD_MS` stops the feed so the
  service can endpoint. Low-level noise below the start threshold never opens
  a stream, so the old clear/reset storm cannot recur.
- A resumed onset during the hold window emits one new `SpeechStart`
  immediately but **does not reset the old transport**. Its audio is buffered
  (bounded) while the previous final is in flight. When that final arrives it
  is emitted with the *old* transport sequence (legacy assembly drops it as
  stale; a registered agent-owned continuation may accept it), and only then is
  the stream reset, the pending sequence promoted and its real audio replayed
  (pre-roll + onset). `STT_FINAL_TIMEOUT_MS` bounds the wait; on timeout the old
  transport is aborted with typed `SpeechAborted { reason: FinalTimeout }`, the
  pending onset is promoted and late old-epoch transcripts are rejected until
  `input_audio_buffer.cleared`.
- The local `NoSpeechGate` still rejects empty finals. Nemotron does not
  expose Whisper's `no_speech_prob`/`avg_logprob`, so those metrics are
  neutral.

### Segment, logical turn and onset epoch identities (issue #43)

Three identities are intentionally distinct:

- **`segment_seq`** is provider-owned acoustic identity. An ASR `.completed`
  becomes an authoritative `SpeechEnd` for that acoustic segment; it is a
  transcript snapshot, not automatically an instruction to answer.
- **`logical_turn_id`** is agent-owned. One logical user turn may contain one or
  more acoustic segments. Only `TurnAssembler`
  (`crates/seneschal-core/src/pipeline/turn_assembler.rs`) allocates it; the
  upstream LLM actor still mints its own Control IDs.
- **`utterance_epoch`** is the barge-in/onset generation. It advances on every
  `SpeechStart`, including a continuation onset, and is never reused as a turn
  ID.

`SpeechEnd` is now reserved for authoritative provider finals, including a real
empty `.completed`. A segment that ends without an authoritative transcript
emits the typed `SpeechAborted { segment_seq, reason }`:
`UnconfirmedOnset` (skippable empty segment), `FinalTimeout`,
`TransportFailure`, `PendingSuperseded` or `AudioUnavailable` (unresolved
content that must fault the logical assembly rather than silently truncate it).
`AudioUnavailable` is raised when an authoritative final's audio snapshot was
evicted, so speaker verification and safe merging are impossible; the assembly
is faulted instead of waiting forever on a missing final.

Assembly modes:

- **Legacy** is the production default. Every onset starts a new logical turn
  and invalidates an undispatched previous turn; each accepted active final
  dispatches immediately. This reproduces the historical one-segment behavior.
- **AgentOwned** was introduced in #43 but is not activated by a user-facing
  flag; #44 owns detector-driven activation. A renewed onset while the turn is
  open continues the same logical turn. Dispatch requires an explicit
  `Complete` decision and authoritative finals for every registered segment;
  `Hold` retains text without sending it. Only the newest registered segment may
  decide the turn, so a delayed `Hold`/`Complete` for an earlier pause cannot
  reopen or close a later segment, and a reordered `Hold` cannot undo a
  `Complete`. Finals are joined in acoustic-start
  order with one space, never in final-arrival order. Duplicate, unknown,
  superseded and late post-dispatch finals are rejected. An unresolved abort
  invalidates buffered text; a later already-announced segment is re-homed under
  a fresh logical ID so its own clean speech remains usable.

`PipelineFrame::TranscriptReady.utterance_id` carries the logical turn ID at
this boundary. `DispatchOrigin::{Legacy,AgentOwned}` is internal Rust
provenance: only legacy frames may extend a cancelled pending user message;
agent-owned frames always start a distinct user message/row. The public
Control/Desktop wire schema is unchanged.

A held logical turn sets `AnnouncementWindow::assembling`, which blocks
announcement delivery across intra-turn pauses. Dispatch transitions atomically
from assembling to the existing in-flight turn; invalidation, fault or gate-out
releases the flag. Barge-in still cancels active output/announcements but does
not silently discard assembly state.

*Locked by `turn_assembler` unit tests (legacy equivalence, continuation,
ordered joining, duplicate/stale rejection, abort faulting, dispatch-once),
`agent_owned_*` and `legacy_trace_*` `audio_events` tests, the
`announcement_window` assembling tests, and the migrated `asr` typed-abort
transport tests.*

The legacy sections below document the providers retained in
`seneschal-core` and their locked contract; they are not initialized by the
main runtime unless a test or audit explicitly selects them.

### N1 — Per-utterance stream reset

`nemotron-asr` keeps its cache-aware encoder and RNNT predictor state across
utterances: a server EOU only resets the per-utterance output. A single
continuously streamed session therefore degrades: after ~20 s of audio (speech
or silence) the model loses the first words of the next utterance, and at ~21 s
it produced an empty final. Measured deterministically against the reference
service with leading silence before a fixed phrase (0–19 s: full transcript;
20 s: onset lost; 21 s: empty; 23 s: full again).

The transport must therefore reset the session for every utterance
(`input_audio_buffer.clear`) and replay real audio (`STT_PREROLL_MS`), the same
onset-preservation rule P4 applies to the segmenters. Audio outside an
utterance is withheld: while idle only the pre-roll ring is kept, and after
`STT_HOLD_MS` of trailing silence the client stops feeding so the server can
endpoint on the audio it already has.

A resumed onset inside the hold window is the delicate case: the previous
final may still be in flight, so the client must **not** reset the transport
yet (a `clear` would discard the audio being endpointed, and assigning the new
acoustic segment as the decoder's turn could stamp old text with the new
sequence). The new `SpeechStart` is emitted immediately with its own
`event_seq`; the audio is buffered with bounded capacity; the old final is
emitted with the old `transport_seq`. In legacy assembly it is dropped as
stale; a registered agent-owned continuation may accept it because segment
ownership (not the active seq) authorizes it. Then the stream resets, the
pending `event_seq` becomes the new `transport_seq`, and the buffered audio is
replayed. `STT_FINAL_TIMEOUT_MS` bounds the wait and the same rule applies on
timeout/reconnect: late finals from the abandoned epoch are discarded until the
clear acknowledgement, and the timeout emits `SpeechAborted
{ reason: FinalTimeout }` rather than a synthetic authoritative empty final.

A pending old final now also arms the clear-ack guard for the normal
hold/resume clear+replay path: a late old delta is rejected until
`input_audio_buffer.cleared`, so it can never be attributed to the promoted
transport.

*Locked by `gate::tests` (pure state machine, scripted detectors and
low-level noise), the `crates/asr/tests/realtime.rs` fake-server tests
(onset-before-clear ordering, duplicate-start prevention, hold/resume pending
final, clear-ack before new-transport deltas, replay integrity, late-final
rejection, timeout recovery with `expect_abort`, snapshot rewrites and typed
revision identity), the provider unit tests
(`transport_failure_aborts_the_open_turn_with_typed_provenance`) and the live
`onset_survives_repeated_turns_after_long_silences` audit: three turns preceded
by 20 s of silence must each contain the onset.*

### Partial shadow diagnostics

`PartialShadowTracker` (`crates/seneschal-core/src/stt/shadow.rs`) is owned by
the Nemotron `TurnState` for the lifetime of one transport. It keeps only the
previous snapshot, the running observed common prefix, timestamps and scalar
aggregates — no revision history and no model work. All distances use
Unicode scalar values (`chars()`), never UTF-8 bytes or tokens; case,
punctuation and whitespace changes are real revisions.

The emitted report (`PartialShadowReport`) contains segment identity and
`partial_count`, `legacy_delta_count`, first-partial latency, mean/max partial
cadence, changed-partial count and revision frequency, maximum revision depth,
total changed-prefix length, last-partial-to-final latency and the final-vs-last
distances. It is a measurement, not a stable-prefix contract: the running
common prefix is reported only as how much of it was invalidated.

`AudioEvents` keeps a small persistent `PartialDiagnosticGate` (active segment,
last revision, finalized marker). It drops stale-segment, duplicate/decreasing
revision and post-final partials, publishes accepted ones as Control
`stt_partial`, and forwards active-segment `stt_shadow_report` events without
pushing audio or mutating generation state. `PartialDiagnosticGate` stores no
metrics; timing remains provider-owned.

*Locked by `stt::shadow` injected-clock tests (cadence/latency, duplicates,
append/rewrite depth, punctuation/capitalization/Unicode, final-only segments,
reset, stale/post-final gate), `audio_events` diagnostics tests, the Control
wire/SSE tests, and `e2e_partial_transcript_is_diagnostic_only` (no LLM
request, tool activity, TTS, DB row or turn commit from a partial).*

## Provider landscape

| Provider | Machine | Probes | Pre-roll | Post-roll | Live partials |
|---|---|---|---|---|---|
| `whisper` (default) | shared `VadSegmenter` | 200 ms (config `VAD_PROBE_MS`) | 300 ms real audio (`VAD_PREROLL_MS`) | 200 ms (`VAD_POST_ROLL_MS`) | yes (re-decode) |
| `parakeet` | shared `VadSegmenter` | same | same | same | yes (re-decode) |
| `openai` (remote) | shared `VadSegmenter` | same | same | same | yes (prefix POSTs) |
| `speech` (macOS) | own state machine (`speech_recognizer.rs`) | 100 ms | 300 ms | 500 ms | yes (Apple partials) |

The `speech` provider predates the shared machine and keeps its own; it must
satisfy the same contract properties (locked by the audits). Unifying it onto
`VadSegmenter` is tracked as follow-up work.

## Input level

The VAD input is normalized per probe: a probe whose peak is below 0.1 is
scaled up to a 0.5 peak (capped at ×500). Silero's probabilities collapse on very
quiet captures — measured on this model, the same speech scores 0.6–0.9 at peak
≥ 0.1, 0.2–0.8 at peak 0.03 and 0.05–0.36 at peak 0.01 — so a quiet microphone
(USB speakerphones deliver 20–40 dB below full scale, and their ALSA capture
control is usually a switch rather than a gain) made clear speech read as
silence: the turn closed mid-dictation while the remote ASR, which is robust to
level, kept transcribing correctly. Quiet noise stays below 0.11 after the
boost, so genuine silence still closes the segment. The applied gain is logged
(`input_gain=×N`) together with a warning while the capture is quiet. *Locked by
`vad_input_gain_normalizes_quiet_probes` (unit) and
`stt_audit_quiet_capture_es` (real VAD: a fixture attenuated to peak
0.03/0.01/0.003 stays a single utterance and closes only after the speech
offset).*

## Properties

### P1 — Start detection at the acoustic onset
`SpeechStart` fires on the **first** above-threshold VAD probe of an utterance
(the acoustic onset), before confirmation: barge-in and LISTENING start as early
as the detector allows (worst case one probe window plus Silero's own reaction
lag). Confirmation (`vad_confirm_probes` decisions inside a sliding window of
`vad_confirm_probes + 1` probes, one natural inter-word gap tolerated) still
governs the **segment** — live decoding and the close — not the barge-in. An
onset that never confirms (a cough/click blip) is aborted: typed
`SpeechAborted { reason: UnconfirmedOnset }` closes only that segment, with no
transcript. *Locked by `speech_start_within_commit_budget` (unit: budget = one
probe), `single_probe_fires_onset_then_aborts`,
`isolated_burst_fires_onset_then_aborts` and
`aborted_onset_emits_typed_abort_without_decode` (unit).*

### P2 — Barge-in on speech onset; STT/VAD keep running
When `SpeechStart` fires (the onset), BARGE_IN is broadcast on `barge_in_tx`.
Subscribers cancel the **LLM request in flight** (including one just sent and one
already streaming), the **SentenceSplitter**, and **TTS — both the queued
sentences and the audio currently playing**; the background filler tone is
stopped too. The **STT/VAD pipeline is never cancelled**: the utterance that
just started keeps accumulating and its live transcription keeps running. A
`SpeechEnd` whose `segment_seq` is not registered to the current logical turn is
**stale** and is dropped: a transcript from a superseded utterance never reaches
the LLM. In legacy mode a newer onset invalidates the previous undispatched
turn, so the old final is rejected. In agent-owned mode a final for a segment
registered to the still-open logical turn is accepted even after a renewed
onset; the final that belongs to a genuinely new turn still cannot inherit it.
Consequence (legacy default): if the user chains phrases faster than the final
decode, the previous phrase is cancelled — by design, uniform across providers.

**Deep-worker carve-out:** once a `run_deep_task` delegation has been dispatched
it is detached by design and keeps running across the interruption (the worker
engine never subscribes to `barge_in_tx`); only a launch still pending at
barge-in is skipped.

*Locked by `speechstart_fires_barge_in_and_opens_epoch` and
`stale_speech_end_is_dropped_after_new_speechstart` (unit, mock provider),
`barge_in_cancels_during_synthesis_and_drops_queue` (tts unit), and two strict
end-to-end contracts that enter through `AudioEvents::handle(SpeechStart)` with
no models or audio device: `e2e_barge_in_before_first_byte_cancels_llm` (pending
HTTP request cancelled, one clean new turn) and
`e2e_barge_in_interrupts_stream_and_tts_and_next_turn_is_clean` (active stream
producer dropped, queued TTS sentence discarded, splitter reset, stale
`SpeechEnd` rejected, clean recovery). The legacy `barge_in_*` e2e scenarios
inject the broadcast directly and are not contract proof.
`e2e_deep_worker_survives_barge_in` locks the carve-out.*

### P3 — Live transcription during speech
While the segment is open, transcription runs **during** the user's speech:
partial re-decodes of the buffered speech every `STT_LIVE_INTERVAL_MS`
(default 1 s, window capped at `STT_LIVE_WINDOW_MS`), single-flight, results
emitted as `SpeechEvent::Speech`. The full-buffer-transcribed-only-after-close
pattern is forbidden for all providers (the remote provider dispatches prefix
POSTs). `STT_LIVE_ENABLED=0` restores the historical batch-at-close behavior.
Every producer emits the typed `PartialTranscript` identity (segment/revision);
legacy providers synthesize their own 1-based revision per segment.
Barge-in **never disturbs STT**, so the segment just opened keeps its live
state and its prefix requests (the remote provider would otherwise never send
prefix requests for the new utterance). A superseded segment's live requests are
aborted when the next segment opens, and its `SpeechEnd` is dropped by the seq
check. *Locked by
`partial_decodes_follow_interval_and_stay_single_flight` (unit),
`live_prefix_requests_emit_partials_before_final` and
`speechstart_keeps_live_transcription` (wiremock),
`stt_audit_live_partial_es` (real model: ≥1 partial before SpeechEnd).*

### P4 — Complete final text, gated launch
The text handed to the LLM is the transcription of the **complete utterance**
or, in agent-owned mode, of every authoritative acoustic segment in the
logical turn joined in acoustic-start order. The real-audio pre-roll keeps the
onset that the VAD threshold crossed late (the old system discarded it — first
words were mistranscribed or lost), and the segment includes the trailing
silence tail. If the final decode is not ready when end-of-speech is detected,
the pipeline waits for it (the `TranscriptReady` hand-off only happens from an
authoritative final disposition); when a live decode already covered every
spoken sample, it is **reused** as the final text and legacy mode launches
immediately. Agent-owned mode launches only after an explicit `Complete` and
all required finals; a missing final is never filled from partials.
`NoSpeechGate` applies only to final text (partials are ungated). *Locked by
`onset_preserved_via_preroll`,
`finish_reuses_flight_that_covered_all_speech`,
`finish_decodes_full_when_flight_misses_the_tail` (unit),
`speechend_launches_transcript_for_active_segment`,
`agent_owned_continuation_dispatches_one_assembled_turn`,
`no_speech_transcription_is_rejected` (unit),
`stt_audit_onset_es` (first words present through a soft ramp),
`stt_audit_tail_es` (last words present, fading tail).*

### P5 — Prompt close, silence-only
`SegmentReady` fires ≈ `VAD_SILENCE_MS` after the last speech, plus the
post-roll grace (`VAD_POST_ROLL_MS`, one-shot "last-chance" live decode on
entry); the segment audio extends at least `VAD_SILENCE_MS` past the last
speech probe and never closes before the speech offset. A segment has **no
length limit**: while the VAD keeps reporting speech the utterance stays open,
however long it runs, so the transcript is never handed to the LLM before the
user stops talking.

The silence is measured at the detector's window resolution (7 windows per
200 ms probe on Silero), not per whole probe: a probe counts only for the
fraction of its windows below `VAD_END_THRESHOLD`, and a probe whose average is
at or above that threshold ends the run — a fading tail or a soft syllable
cannot add up to a timeout. A pause shorter than `VAD_SILENCE_MS` therefore
cannot close the segment; Silero's own reaction lag adds ~100–200 ms on top of
the configured value. *Locked by `segment_includes_trailing_silence`,
`noise_between_thresholds_keeps_segment_open` (hysteresis),
`continuous_speech_is_not_cut_before_silence`,
`silence_is_measured_at_window_resolution`,
`mostly_speech_probe_breaks_the_silence_run` (unit),
`stt_audit_pause_tolerance_es` (real model: 600/800 ms pauses stay inside a
1000 ms window), `stt_audit_tail_es` (fading tail stays one utterance) and
`stt_audit_continuous_es`/`_en` (≥25 s of unbroken speech closes as one segment,
only after the measured speech offset).*

### P6 — Provider uniformity
whisper / parakeet / openai share one state machine and the same defaults
(probe, pre-roll, post-roll); rotating providers must not change the
contract. `speech` (macOS) keeps its own machine but satisfies the same
properties. *Locked by the shared unit tests plus the audits running through
`new_provider` with `STT_AUDIT_PROVIDER=whisper|openai`.*

## Tuning knobs (env / config file)

| Key | Default | Effect |
|---|---|---|
| `VAD_PROBE_MS` | 200 | Probe window. 100 ms windows make Silero probabilities oscillate (see `vad_probe_calibration`); keep 200 unless measuring. |
| `VAD_CONFIRM_PROBES` | 2 | Speech decisions required within the sliding N+1 window before the segment **confirms** (live decoding + close). `SpeechStart`/barge-in fire on the first speech probe, not here. |
| `VAD_PREROLL_MS` | 300 | Real-audio pre-roll prepended to confirmed segments. |
| `VAD_POST_ROLL_MS` | 200 | Grace before closing after the silence timeout. |
| `VAD_SILENCE_MS` | 300 | Silence that closes the segment. |
| `STT_LIVE_ENABLED` | 1 | Live partial transcription during speech. |
| `STT_LIVE_INTERVAL_MS` | 1000 | Min new audio between partial decodes. |
| `STT_LIVE_WINDOW_MS` | 15000 | Max audio length per partial decode (tail beyond). |
| `STT_GATE_ENABLED` | 1 | Nemotron transport: per-utterance stream reset + speech gating (N1). `0` streams continuously and loses onsets after ~20 s. |
| `STT_PREROLL_MS` | 300 | Nemotron transport: real audio replayed after each stream reset. |
| `STT_HOLD_MS` | 800 | Nemotron transport: trailing silence still fed after the last speech (`VAD_SILENCE_MS + 300` minimum). |
| `STT_FINAL_TIMEOUT_MS` | 2500 | Nemotron transport: how long a held turn waits for its endpointing final before the stream is reset and a pending onset promoted. Also bounds the pending replay buffer. |
| `STT_ONSET_PEAK` | 0.02 | Amplitude **fallback only** (`VAD_MODEL` missing or gate disabled): chunk peak that opens an utterance. The provider warns when it uses it. |
| `STT_ONSET_END_PEAK` | 0.01 | Amplitude fallback only: chunk peak that keeps an utterance open. |
| `STT_KEEPALIVE_SECS` | 15 | Nemotron transport: idle `clear` keepalive so the socket is not dropped. |
| `VAD_MODEL` | `models/ggml-silero-vad.bin` | Nemotron onset: Silero model loaded once on CPU. Missing/unloadable ⇒ explicit amplitude fallback with a warning. |
| `VAD_PROBE_MS` | 200 | Nemotron onset: detector probe window (100 ms oscillates on Silero). |
| `VAD_START_THRESHOLD` | 0.65 | Nemotron onset: speech probability that emits `SpeechStart`. |
| `VAD_END_THRESHOLD` | 0.45 | Nemotron onset: probability floor that keeps the turn open. |

## Diagnostics-only EOT observations (issue #42)

The gate also exposes a bounded, read-only `GateObservation` stream
(end-exclusive sample, probe level, below-end flag, hold state, active-turn
flag, acoustic turn start/id). Observations with no open turn are marked
inactive and never start EOT scoring. `EOT_SHADOW_ENABLED=0` is the default: no
detector is loaded, no worker is started and no file is written. When enabled, a
separate bounded worker consumes `try_send` observations and writes JSONL
`p_turn_complete` telemetry, slicing from the acoustic turn start. It never
emits `SpeechEvent`/`ControlEvent`, never calls `on_final`/`reset`, and cannot
alter the P1–P6 or N1 behavior above. See [eot-evaluation.md](eot-evaluation.md).

## Running the test layers

```bash
make qa           # L1 unit + L2 pipeline contract tests (no models, deterministic)
cargo test -p asr # Nemotron realtime transport (deterministic, no service)
make test-stt     # L3 audits with the real Whisper + Silero models
make test-stt-openai  # L3 against the remote OpenAI-compatible service (:8024)
```

L3 audits generate espeak-ng/ffmpeg fixtures under `target/stt-fixtures/`
(cached; `STT_FORCE_REGEN=1` regenerates) and skip when models/services are
absent. Budgets in the audits are **measured on the reference machine**; when
a budget trips, run `vad_probe_calibration` first — Silero's probability
behavior on synthetic audio is the usual suspect, not the pipeline.
