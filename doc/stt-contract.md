# STT/VAD Contract

Canonical specification of the speech-to-text pipeline's observable behavior.
Every invariant below is locked by a named deterministic test; live-service
audits are optional and skip when Nemotron or the fixtures are unavailable.

**Sources of truth:** `crates/asr/src/runtime.rs` (VAD, utterance queue, ASR
worker), `crates/asr/src/client.rs` (one-shot REST transport),
`crates/asr/src/config.rs`, `src/voice/controller.rs` (pipeline-side
dispositions: one transcript per final, late-final queue, barge-in), and
`doc/audio-internals.md`.

## Runtime: one VAD, one request per utterance

```text
Mic → normalise mono 16 kHz → local VadSegmenter
       ├── SpeechStart ─────────────► LISTENING + barge-in
       ├── SpeechAborted ────────────► reset only that segment
       └── UtteranceReady { PCM } ───► FIFO utterance queue
                                        │
                                        ▼
                              one Nemotron REST request
                              (single worker, one in flight)
                                        │
                                        ▼
                         SpeechEnd { text } / SpeechAborted
                                        │
                                        ▼
                              dispatch in acoustic order
```

- The local VAD owns both acoustic boundaries. The server-side VAD/endpointer
  is not consulted for turn boundaries; realtime partials are a best-effort
  side channel and never cancel local VAD/ASR.
- `SpeechStart` fires on the first above-threshold probe (acoustic onset), before
  confirmation and before any network work.
- `UtteranceReady` carries the complete PCM for that segment, including real
  audio pre-roll and the trailing silence tail, plus the exact
  `trailing_silence` sample count. Legacy `EotCandidate` carries the same
  trailing-silence metadata.
- The ASR worker consumes utterances strictly FIFO and has at most one request in
  flight. A new onset never cancels VAD, the worker, a queued utterance or an
  in-flight request.
- The REST request contains the complete utterance. A fresh HTTP request has no
  shared encoder/predictor state, so there is no per-utterance stream reset,
  `clear`/`commit` exchange, keepalive, late final from another transport or
  cross-utterance contamination.
- Live partials come from legacy local providers (Parakeet/Whisper with
  `STT_LIVE_ENABLED=1`) or from the Nemotron service's realtime WebSocket side
  channel (`STT_REALTIME_PARTIALS=1`; best effort, disabled automatically when
  the server reports `streaming_unsupported`). The controller uses them for
  adaptive interruption classification, `StablePrefixTracker` and private
  speculation. Playback is ducked at onset; an explicit stop phrase or a
  partial with three or more words cancels immediately, while a one/two-word
  fragment waits for another partial or the authoritative final. Empty/filler
  finals restore playback. Partials never become turns, durable history or
  direct LLM/TTS input: a speculative response is promoted only after the
  authoritative final matches its prompt lexically, and pre-synthesized PCM is
  consumed only for the matching clause. A live snapshot that covers every
  spoken sample may be reused as the authoritative `SpeechEnd` text, and if
  the full final decode returns empty the last non-empty live snapshot for that
  segment is promoted to the final instead of silently dropping the utterance.
  A partial whose latest hypothesis matches the authoritative final may also
  let the controller skip the extra commit grace (unless the optional audio EOT
  scorer says low confidence).
- Each local Silero probe below peak `0.1` is independently boosted toward `0.5`
  before the VAD model. This normalization is only for the detector; the segment
  PCM and downstream recognizer keep the original capture level (except for the
  separate upload normalization controlled by `STT_NORMALIZE_INPUT`). The gain
  varies with syllables and silence, so it is not a microphone-level
  diagnostic.

## Invariants

### C1 — Acoustic ownership

Every captured chunk enters the segmenter exactly once. The segmenter emits at
most one pre-roll snapshot per onset and preserves every real sample in
`UtteranceReady`.

*Locked by `runtime::tests::vad_emits_start_then_owned_audio_then_queues_the_utterance`,
the shared `VadSegmenter` tests, and the real-model audits.*

### C2 — Identity

`segment_seq` is monotonic and assigned by the VAD at onset. The same sequence
is echoed by `SpeechStart`, `UtteranceReady`, and the terminal `SpeechEnd` or
`SpeechAborted`. No transport identity is exposed.

### C3 — Per-segment terminal disposition

Every `UtteranceReady` produces exactly one terminal `SpeechEnd` or
`SpeechAborted` with the same sequence. An unconfirmed onset produces
`SpeechAborted { UnconfirmedOnset }` and no request. A failed request produces
`SpeechAborted { TransportFailure }`; it never becomes a synthetic empty final.

### C4 — FIFO ASR and ordered dispatch

The worker processes at most one utterance at a time, in the order the VAD
closed them. Results are queued and dispatched in acoustic order. A result for
an earlier segment waits while a newer utterance is still open; it is never
dropped because a newer sequence exists.

*Locked by `runtime::tests::worker_preserves_utterance_order_and_one_result_each`,
`voice::controller::tests::late_final_after_new_onset_is_delivered_once_in_acoustic_order`.*

### C5 — Complete PCM to both consumers

The caller, ASR worker and speaker verification share the same `Arc<Vec<f32>>`
from `UtteranceReady`. The controller stores that PCM keyed by `segment_seq`;
it does not reconstruct a queue-backed segment from event-adjacent microphone
chunks. A rolling buffer is kept only for legacy providers whose `SpeechEnd`
does not carry PCM. The controller derives `speech_end_at` by subtracting the
VAD-provided `trailing_silence` from the acoustic close; it does not use an
amplitude-relative guess that could treat a soft speech tail as silence.

*Locked by `voice::controller::tests::legacy_final_uses_buffered_pcm` and the
per-segment audio map in `VoiceController`.*

### C6 — Independent event consumption

Speech events are consumed by the `VoicePipeline` input channel, not only when
a microphone chunk happens to arrive. A final arriving after the last audio
chunk is still handled. The microphone hand-off itself is non-blocking for the
queue-backed provider.

### C7 — Barge-in

`SpeechStart` requests cancellation of the in-flight LLM request, sentence
splitter, queued TTS sentences and current playback. It stops the filler tone
and marks announcements as interrupted. STT, VAD and queued utterances are not
cancelled. A deep-worker task already dispatched keeps running.

*Locked by `voice::controller::tests::speech_start_without_active_turn_only_broadcasts_the_sentinel`,
`voice::tests::barge_in_cancels_hanging_llm_and_the_next_turn_answers`,
`voice::tests::queued_transcript_and_its_cancel_never_reach_the_llm`, the
strict `e2e_barge_in_*` tests, the TTS output-ring tests,
`tts_task::state_tests::stale_cancel_does_not_idle_a_newer_turn`,
`tts_task::state_tests::cleanup_preserves_later_cancellations`, and the
`sen_task::turn_filter_tests::*` queue tests.*

### C8 — No silent errors

A failed audio hand-off is logged, an exhausted ASR retry produces a typed
abort, and a result without its `UtteranceReady` is reported. Queue saturation
is observable rather than silently discarded.

### C9 — Logical turns may span acoustic segments

With `TURN_POLICY=conversation|dictation|command`, the controller may hold a
logical turn open across one or more closed acoustic segments. Each segment
still produces exactly one authoritative final/abort (C2/C3); the LLM receives
one assembled transcript per committed logical turn. A renewed `SpeechStart`
before the commit deadline merges the new segment into the held turn and never
cancels VAD/ASR. `legacy` preserves the historical one-segment/one-turn
behavior.

*Locked by `voice::policy::tests::*`, the conversational controller tests in
`src/voice/controller.rs`, and `voice::tests::*` (which run `legacy`). The
deprecated `TURN_OVERLAP_ASR_GRACE` is ignored; anchoring at speech end makes
overlap behavior always active. It never bypasses the final transcript, FIFO
order or C3.*

Legacy providers may emit a read-only `EotCandidate` at `SegmentReady`, before
the final decode. It carries PCM for the optional audio EOT scorer and never
becomes a transcript, dispatches a turn or changes the final/abort contract.

## Configuration

| Key | Default | Effect |
|---|---|---|
| `STT_PROVIDER` | `nemotron` | `nemotron` uses this runtime; legacy names retain their old providers. Unknown values are an error. |
| `STT_URL` | `http://localhost:8026` | REST base URL. |
| `STT_MODEL` | `nemotron-3.5` | Model id. |
| `STT_LANGUAGE` | `auto` | Language hint. |
| `STT_TIMEOUT_MS` | `15000` | Per-request and startup timeout. |
| `STT_NORMALIZE_INPUT` | `1` | Peak-normalize a quiet utterance before upload. The VAD boosts only its probe; the recognizer used to receive the raw signal, so a capture at -50…-60 dBFS lost words. |
| `STT_NORMALIZE_TARGET_PEAK` | `0.5` | Target peak when normalization applies. |
| `STT_NORMALIZE_BELOW` | `0.1` | Uploads at/above this peak pass untouched. |
| `STT_NORMALIZE_MAX_GAIN` | `500` | Gain cap. |
| `STT_LEADING_SILENCE_MS` | `200` | Digital silence prepended to the upload; fixes the first-word alignment on abrupt onsets. |
| `STT_UPLOAD_MAX_TAIL_MS` | _(full)_ | Optional cap on trailing silence in the REST upload. The shared `UtteranceReady` PCM remains complete for barge-in, EOT and speaker verification. |
| `STT_REALTIME_PARTIALS` | `1` | Best-effort realtime WebSocket partials for Nemotron; never replaces the REST final. |
| `STT_LIVE_INTERVAL_MS` | `300` | Legacy live partial cadence. |
| `TURN_COMMIT_GRACE_MS` | `800` | Conversation commit budget after speech end; a partial-confirmed final skips it. |
| `TURN_MAX_HOLD_MS` | `2000` | Maximum hold for low-confidence EOT. |
| `SPECULATION_ENABLED` | `1` | Private speculative LLM/TTS preparation; never audible or durable before a matching final. |
| `STT_DUMP_DIR` | _(empty)_ | Dump each uploaded WAV for offline diagnosis. |
| `STT_EMPTY_DUMP_DIR` | `<tmp>/seneschal-stt-empty` | Automatically dump the upload when the service returns an empty transcript. |
| `VAD_SILENCE_MS` | `600` | Effective close is `max(800, VAD_SILENCE_MS + 300)` ms. |
| `VAD_PROBE_MS` | `200` | Detector window. Keep 200 ms unless calibrating. |
| `VAD_PREROLL_MS` | `300` | Real audio prepended to the segment. |
| `VAD_START_THRESHOLD` | `0.65` | Onset threshold; `SpeechStart` fires on the first crossing. |
| `VAD_END_THRESHOLD` | `0.45` | Hysteresis floor while a segment is open. |
| `VAD_CONFIRM_PROBES` | `2` | Speech-like confirmations needed before the segment feeds ASR. The onset uses `VAD_START_THRESHOLD`; continuations count at `VAD_END_THRESHOLD` (hysteresis), so a dip to ~0.6 does not abort a real phrase. |
| `VAD_MODEL` | `models/ggml-silero-v5.1.2.bin` | Silero model loaded on CPU. Missing/unloadable selects the explicit amplitude fallback. |
| `STT_ONSET_PEAK` / `STT_ONSET_END_PEAK` | `0.02` / `0.01` | Amplitude fallback only; a warning is logged. |

## Legacy providers

`whisper`, `parakeet`, `speech` and `openai` remain available through
`seneschal-core` for hosts without the NeMo services. They keep their shared
`VadSegmenter` / live-decode behavior. They are explicit alternatives, not part
of the default Nemotron pipeline and not the source of truth for its contract.

## Testing

```bash
cargo test -p asr                 # runtime, queue, client and config tests
cargo test --bin seneschal voice:: # pipeline-side controller + integration tests
make qa                            # fmt, clippy, workspace tests, e2e, build
make test-stt-nemotron            # live REST service + real VAD, skips if absent
```

Live REST tests use `ASR_INTEGRATION_WAV` and optionally
`ASR_INTEGRATION_URL`. The pause test asserts both phrases survive; the long
silence test feeds three turns separated by 20 s of silence and asserts each
keeps its onset. A trace/audit budget failure should first re-check the Silero
fixture and VAD thresholds, not weaken the contract.
