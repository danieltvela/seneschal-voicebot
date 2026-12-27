# Streaming cascade — Phases 1 and 2 (private speculation)

**Status:** implemented on `feat/streaming-voice-pipeline`
**Date:** 2026-12-26
**Related:** [stt-contract.md](../stt-contract.md), [40-conversational-turn-policy.md](40-conversational-turn-policy.md), [voice-and-audio.md](../user/voice-and-audio.md), [env-vars.md](../env-vars.md)

## Goal

Lower end-to-end cascade latency **without** changing the turn-commit
guarantees or introducing native full-duplex speech-to-speech:

- keep the authoritative final as the only source of durable text;
- use live partials for interruption classification, early EOT confirmation,
  and **private** downstream preparation;
- stream TTS text by clause and reuse privately pre-synthesized PCM only when
  the exact promoted clause matches;
- keep the system compatible with hardware AEC / headphones. Software AEC is
  explicitly out of scope.

The latency targets come from published voice-agent guidance: 200–500 ms for
streaming STT, 150–400 ms for LLM TTFT, 200–400 ms for TTS first audio, and
endpointing decisions around 200–300 ms (with an 800 ms fallback timeout in the
Voice-Light full-duplex cascade). No per-installation manual calibration is
required; the defaults are those ranges and every knob remains overridable by
environment.

## Phase 1 — safe streaming

### 1. Live partials

- `crates/asr/realtime.rs` opens a best-effort WebSocket to
  `{STT_URL}/v1/audio/transcriptions/realtime` for `nemotron`. It mirrors the
  microphone PCM and maps server delta snapshots to `SpeechEvent::Speech` for
  the active local-VAD segment. A server that answers
  `streaming_unsupported` (for example a SALM model) disables the side
  channel; connection failures are retried every 500 ms without blocking microphone/VAD/REST.
- The one-shot REST request in `crates/asr/client.rs` remains the
  **authoritative final**. Nothing from the realtime side channel can produce
  a `SpeechEnd` or cancel local VAD/ASR.
- Legacy local providers (Parakeet/Whisper) keep their existing live decode
  path. `STT_LIVE_INTERVAL_MS` now defaults to 300 ms.
- `crates/seneschal-core/src/pipeline/speculation.rs::StablePrefixTracker`
  tracks the longest complete-word prefix that survived revisions and keeps
  the full latest hypothesis separately. Accents remain lexical; punctuation,
  case and whitespace do not. Stale revisions/segments are rejected.

### 2. Bounded timing and live partials

- Live partials feed the stable tracker, interruption classification and the
  private speculation scheduler, but they never shorten the commit budget.
  An earlier partial-confirmed shortcut dispatched a final immediately when
  the latest streaming hypothesis matched it lexically; real-session logs
  showed that VAD silence (600 ms), post-roll (200 ms) and ASR latency already
  consume about one second from `speech_end_at`, so the 800 ms grace was
  exhausted before the final arrived and mid-sentence pauses were cut. The
  shortcut was removed and the authoritative final always obeys the normal
  budget.
- Conversation defaults are `TURN_COMMIT_GRACE_MS=2000`,
  `TURN_MAX_HOLD_MS=3500` (the 800/2000 values introduced here were retired
  on 2026-12-27 for the reason above). `command` keeps its 300/1500 ms clamp;
  `dictation` keeps ≥1500/4000 ms.
- The existing adaptive interruption rules are unchanged. Partial handlers
  feed the stable tracker and speculation scheduler, but only for non-active
  assistant turns; interruption classification still wins while the assistant
  is speaking.

### 3. Clause-level TTS streaming

- `StreamingTextChunker` in `crates/seneschal-core/src/tts/sentence.rs`
  replaces the sentence-only splitter in `sen_task`.
  - A complete sentence boundary (`[.!?]` followed by whitespace) is emitted
    immediately, preserving `SentenceSplitter` behavior.
  - The first clause may end at a comma followed by whitespace once it has
    at least 3 words; after that only sentence boundaries split the answer so
    long replies do not reset TTS prosody on every comma. Commas without
    whitespace (`3,1415`) and colons (`10:30`) are never boundaries.
  - No token is cut mid-word; `flush()` still emits the remaining text on
    `LLMResponseDone`.
- History still joins confirmed clauses with single spaces; only clauses whose
  playback completed are committed.

## Phase 2 — private speculation and pre-synthesis

### 1. Speculation worker

`src/voice/speculation.rs::speculation_task` consumes `SpeculationCue`s:

- The controller emits a cue when a live partial has ≥ `SPECULATION_MIN_WORDS`
  (default 2) stable words and either a partial-stability pause of
  `SPECULATION_STALL_MS` (default 450 ms) elapses with no newer partial, or the
  acoustic close arrives immediately.
- The worker takes a **snapshot** of `LlmSession` messages + the latest partial
  hypothesis as a user message and the current tool definitions, then runs a
  normal streaming request. It never mutates `LlmSession`, SQLite, TUI, Control
  events, playback or history.
- A stream containing a `ToolCall`, an empty response, a timeout
  (`SPECULATION_TIMEOUT_MS`, default 3000 ms), cancellation or a superseding
  cue is discarded. No tool is ever executed speculatively.
- A new cue aborts the previous in-flight request. Results live in the bounded
  `SpeculationStore` (TTL 5 s, max 8 entries), shared through
  `PipelineEvents`.
- If `SPECULATION_PRE_SYNTH=1`, the worker also synthesizes the first clause of
  the candidate answer with the same `StreamingTextChunker` and stores the PCM
  in the bounded `PreSynthCache` keyed by the clause's lexical key.

### 2. Promotion and discard

- `llm_task` checks `SpeculationStore::take_ready_for_final` only for a real
  voice final (`!text`, not a system notification, not a tool continuation).
  The lookup consumes/invalidates **all** entries: a final starts a new turn,
  so a mismatched or late completion cannot leak into a later turn.
- A ready answer is promoted only when the final's lexical key exactly equals
  the speculative prompt's key (case/punctuation/whitespace ignored; accents
  are lexical). The promoted text goes through the normal UI/Control/TTS frames
  and the normal playback-feedback history barrier, but skips the second LLM
  request.
- `tts_task::exec_sentence` checks `PreSynthCache` for the exact clause and
  plays the cached PCM without calling TTS again; otherwise it synthesizes
  normally. The cache entry is consumed once and expires after 5 s.

## Configuration

These are restart-tier, non-secret settings with environment origin; they are
overridable from `seneschal.{env}.toml` and rollback is simply removing the
override (or setting the boolean to `false`). They do not require approval and
are not exposed as desktop hot settings.

| Field | Env | Default | Purpose |
|---|---|---|---|
| `stt_realtime_partials` | `STT_REALTIME_PARTIALS` | `true` | Best-effort Nemotron realtime partial side channel |
| `speculation_enabled` | `SPECULATION_ENABLED` | `true` | Private LLM + TTS preparation |
| `speculation_min_words` | `SPECULATION_MIN_WORDS` | `2` | Minimum stable words before a cue |
| `speculation_stall_ms` | `SPECULATION_STALL_MS` | `450` | Partial-stability pause before a cue |
| `speculation_timeout_ms` | `SPECULATION_TIMEOUT_MS` | `3000` | Private request budget |
| `speculation_pre_synth` | `SPECULATION_PRE_SYNTH` | `true` | Pre-synthesize the first clause |
| `stt_live_interval_ms` | `STT_LIVE_INTERVAL_MS` | `300` | Legacy live partial cadence |
| `turn_commit_grace_ms` | `TURN_COMMIT_GRACE_MS` | `2000` | Conversation commit grace |
| `turn_max_hold_ms` | `TURN_MAX_HOLD_MS` | `3500` | Low-confidence maximum hold |

## Invariants locked by tests

- Partials never become turns, history or direct LLM/TTS input; only a matching
  ready speculative answer is promoted, and only for a real voice final.
- Matching live partials never shorten the commit grace; the authoritative
  final always obeys the turn-policy budget.
- A speculative tool call, timeout, error or lexical mismatch is discarded and
  never reaches TTS, session history or tool execution.
- A mismatched final invalidates every speculative entry; late completions
  cannot be reused.
- Pre-synthesized PCM is consumed once and only for the matching clause.
- The authoritative final still drives history; only completed playback
  clauses are committed.
- Realtime partials are tagged with the active local VAD segment and are
  disabled cleanly when the server does not support streaming.

## Sources

- Voice-Light: full-duplex cascaded voice agent with causal turn-taking and
  private speculative generation (arXiv:2609.20995, 2026): 800 ms timeout,
  80–160 ms causal checks, private speculation with generation IDs,
  audible-only history.
- AssemblyAI, "Build a voice agent with a chained STT-LLM-TTS architecture":
  staged overlapping architecture and 200–500 ms STT / 150–400 ms LLM /
  200–400 ms TTS first-audio targets.
- Qwen3-TTS technical report (arXiv:2601.15621): 12 Hz causal streaming codec
  and ~97–101 ms first-packet latency; context for the first-clause TTS split.
- NeMo-Speech.cpp HTTP API reference: realtime transcription WebSocket event
  protocol, `streaming_unsupported` handling and `input_audio_buffer.clear`.
- NVIDIA NemotronLabs VoiceChat (arXiv:2609.21967) and Nemotron 3.5
  Transcribe: evaluated as alternative native full-duplex / offline options;
  not used here because the project keeps the cascade, explicit tools and audit
  history.
