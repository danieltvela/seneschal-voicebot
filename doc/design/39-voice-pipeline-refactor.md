# Voice Pipeline Refactor — Pipecat/Nemotron Style

Status: implemented (branch `feat/pipeline-refactor-nemotron-style`)

## Goal

Replace the current voice hot path (`src/main.rs` + `src/audio_events.rs`) with a
small, linear pipeline modelled on NVIDIA's `nemotron-voice-agent` (Pipecat):

```text
mic PCM
  → local VAD (crates/asr)
  → one REST transcription per closed utterance
  → voice controller (turn gating + barge-in)
  → LLM streaming + tool loop
  → sentence splitter
  → TTS synthesis + playback
```

Keep the features that already work and are required:

- the existing TUI (same `TuiEvent` / `PipelineFrame` contracts);
- tool calls (`ToolRegistry`, deep worker, agents, MCP);
- session history (`LlmSession` + `SQLite` persistence, summary, consolidation);
- Control API / SSE and remote audio;
- conversation modes, speaker verification and ambient buffer (as optional
  filters, not as the core of the pipeline).

Deliberately drop from the hot path:

- partial-transcript diagnostics and shadow reporting;
- logical turn assembly across acoustic segments (`TurnAssembler`);
- per-segment late-final snapshots (`SegmentAudioStore`);
- epoch/commit reconciliation heuristics;
- pending-user append/reconcile between interrupted turns.

These can remain in the tree as legacy code until the new path is validated,
then be deleted in a cleanup commit.

## Reference behaviour being imitated

`nemotron-voice-agent` runs Pipecat's `Pipeline` with these stages:

1. transport input (`audio in`);
2. VAD + STT (current stack uses a VAD-segmented OpenAI-compatible
   transcription endpoint, i.e. one request per VAD segment);
3. `LLMUserAggregator` — writes the final transcript to the context and starts
   the LLM turn;
4. LLM service — streaming tokens and function calls;
5. TTS service — sentence aggregation + streaming audio;
6. transport output.

Interruption (`InterruptionFrame`) is broadcast when the user starts speaking.
It flushes the TTS text aggregator, drops queued/interruptible audio contexts
and cancels the in-flight LLM turn. STT/VAD keep running so the interrupting
utterance is transcribed.

Our `crates/asr` already emits the equivalent of the VAD events:
`SpeechStart` at the acoustic onset, `UtteranceReady` with the complete PCM,
and one terminal `SpeechEnd`/`SpeechAborted` per segment. That is the external
contract; it does not change.

## Target architecture

### New module: `src/voice/`

```text
src/voice/
  mod.rs          VoicePipeline::start + channel wiring + stage spawning
  controller.rs   STT events → one transcript per accepted utterance
  tests.rs        unit + integration tests for the controller/wiring
```

`VoicePipeline::start(deps)` spawns and owns:

- `llm_task` (existing `seneschal-core` actor: streaming + tools + session/DB);
- `sen_task` (existing sentence splitter actor);
- `tts_task` (existing synthesis + playback actor);
- the new `VoiceController` (replaces `AudioEvents` and the conversation logic
  currently inlined in `main.rs`).

It returns a handle with:

- `input_tx: mpsc::Sender<VoiceInput>` — audio/speech/control events;
- `transcript_tx: mpsc::Sender<PipelineFrame>` — the same public channel TUI
  and Control already use for text input, notifications and agent results.

`main.rs` keeps the `watch::Receiver<PipelineState>` it already owns and passes
a clone into `VoicePipeline::start`.

### `VoiceInput`

```rust
pub enum VoiceInput {
    /// Raw mono PCM, used only by legacy providers whose final has no PCM.
    Audio(Vec<f32>),
    /// Terminal/acoustic event from crates/asr.
    Speech(SpeechEvent),
    /// Barge-in requested by Control or shutdown.
    BargeIn,
    Shutdown,
}
```

### Controller responsibilities

State held by the controller (moved out of `main.rs`):

- `active_segment_seq`, `t_speech_start`, a rolling `AudioBuffer` and its
  start offset (legacy providers only);
- `utterance_audio: BTreeMap<u64, Arc<Vec<f32>>>` — keeps the PCM that arrived
  with `UtteranceReady` until the matching final, including when a newer onset
  has already opened;
- `delivered_seqs: HashSet<u64>` — guarantees one dispatch per segment;
- `NoSpeechGate`, optional `IdentityAnalyzer`, `ConversationModeHandle`,
  `AmbientBuffer`, `AnnouncementWindow`, `FillerController`;
- `HotSettings` for live language/wake-word changes.

Event handling:

- `SpeechStart { seq }`
  - update `announcement_window.set_user_speaking(true)`;
  - request barge-in (`events.barge_in_tx.send(0)`) and set `play_cancel`;
  - stop the filler sound;
  - set `PipelineState::Listening { seq }`; send `TuiEvent::StateChange(Listening)`;
  - **never** cancel STT/VAD or a queued transcription.
- `UtteranceReady { seq, audio }`
  - store the audio keyed by `seq`;
  - send `TuiEvent::StateChange(Transcribing)`.
- `SpeechEnd { seq, quality }`
  - clear the user-speaking flag;
  - run `NoSpeechGate`; empty/rejected finals go to Idle with no LLM turn;
  - verify the speaker on the segment's own PCM (optional);
  - apply active/ambient/wake-word gating;
  - inject ambient context when the text is referential;
  - call `announcement_window.begin_turn()`;
  - send exactly one `PipelineFrame::TranscriptReady` to the LLM actor.
- `SpeechAborted { seq, reason }`
  - drop the segment, clear the speaking flag, return to Idle when no turn is
    active.
- `BargeIn`
  - broadcast cancellation, set `play_cancel`, interrupt announcements and
    return to Idle.
- TUI/Control text, `SystemNotification`, `AgentResult` continue to flow
  through `transcript_tx`, so their existing handling in `llm_task` is
  unchanged.

Barge-in does not touch the controller's audio/utterance map: a final that
arrives after a newer onset is still dispatched exactly once, in acoustic
order. The difference from the old path is that there is no turn assembler,
no partial gate, no epoch and no commit counter.

### Cancellation identity

Every controller-owned turn gets an id above `CONTROLLED_TURN_BASE` (`1 << 52`)
and sends it in `PipelineFrame::TranscriptReady`. The base stays below
JavaScript's `Number.MAX_SAFE_INTEGER` so consecutive ids remain distinct in
the Desktop UI. `llm_task` reuses that id
instead of minting another one, so the controller can announce a cancellation
even before the LLM actor reaches `Thinking`. The broadcast payload is:

| Value | Meaning |
|---|---|
| `0` | manual/Control wildcard: cancel whatever is active |
| `u64::MAX` | the onset had no active or pending turn |
| `>= CONTROLLED_TURN_BASE` | the exact controller-owned turn to cancel |

`llm_task`, `sen_task` and `tts_task` ignore a broadcast whose id belongs to a
different active turn, but still remove leftovers from the old turn from their
queues. `VoiceController` emits `DispatchOrigin::VoiceController`, so an
interrupting utterance starts a new user row instead of being appended to the
cancelled turn's pending message.

### LLM, tools and history

The new pipeline keeps the proven `llm_task` actor, which already provides:

- `LlmSession` mutation and SQLite persistence;
- streaming SSE and TUI/Control token events;
- foreground and background tool calls;
- playback-confirmed assistant history (only fully played sentences);
- proactive agent results and filler control.

`tts_task` reports `SentencePlayed` and `TurnSettled` over a dedicated
`PlaybackFeedback` channel. `llm_task` keeps generated text out of
`LlmSession` until the turn settles, then writes one Assistant row containing
only confirmed sentences. On barge-in the interrupted sentence and all queued
or still-split text are omitted; the next LLM request waits for that commit, so
the model never sees text the user did not hear. Tool-call exchanges preserve
their protocol structure with null narration content, and the spoken narration
is represented once in the Assistant row. Remote and headless outputs retain
delivery-based confirmation because they have no playback acknowledgement.

This is the safest way to preserve tools and session history while the
orchestration is replaced. A later, separate task may extract the tool loop
into a reusable per-turn function; it is not required for this refactor.

### TTS and FSM

`tts_task` stays as the audio-output stage:

- receives `SentenceReady` / `LLMResponseDone` frames;
- synthesises and plays one sentence at a time, streaming PCM;
- owns `PipelineState::Speaking` and `Idle`;
- confirms local playback in `StreamSession::wait_outcome`, rejecting a
  sentence if cancellation raced with draining;
- emits `PlaybackFeedback::SentencePlayed` and `TurnSettled`;
- cancels playback and drains queued sentences on barge-in;
- updates the announcement window's audio accounting.

The controller sets `Listening`/`Thinking`; `llm_task` sets `Thinking`;
`tts_task` sets `Speaking`/`Idle`. `main.rs` keeps the existing FSM observer
and Control `StateChanged` mapping.

## `main.rs` after the refactor

The audio loop only:

1. receives CPAL chunks, downmixes and resamples;
2. calls `stt_provider.process_audio`;
3. forwards `SpeechEvent`s (and mono PCM only for legacy providers) to
   `VoicePipeline::input_tx`;
4. continues to handle device hotplug, audio diagnostics, EOT capture,
   proactive events, settings hot-reload and shutdown.

All conversation state (`AudioEvents`, turn assembler, utterance maps, speech
buffer, epochs) disappears from `main.rs`.

## What stays / what is removed

| Component | Decision |
|---|---|
| `crates/asr` (VAD + REST) | keep, unchanged |
| `NoSpeechGate` | keep |
| `IdentityAnalyzer` / ambient buffer / conversation modes | keep as optional controller filters |
| `llm_task`, `sen_task`, `tts_task` | keep and reuse |
| `AnnouncementWindow` | keep |
| TUI / Control / remote / desktop contracts | keep, unchanged |
| `src/audio_events.rs` | replaced by `src/voice/controller.rs`; keep only until cleanup |
| `TurnAssembler`, `SegmentAudioStore`, partial diagnostics | not used by the new hot path; delete in cleanup |
| `src/e2e_tests.rs` harness | adapt the basic cases to the new controller; legacy assembler cases move to the cleanup list |

## Acceptance criteria

- `cargo build --features full` and `make qa` pass.
- The TUI renders the same states/messages and text input works.
- One spoken utterance produces exactly one user turn, independent of partials
  or late finals.
- Barge-in at acoustic onset stops TTS playback and cancels the LLM/tool work
  while STT continues and the interrupting utterance is answered.
- A tool call is executed and its result is persisted and sent to the LLM, as
  before.
- Relaunching restores history (`LlmSession` + SQLite) and the TUI rehydrates
  the transcript.
- Dedicated tests cover: one transcript per final, rejected/empty final,
  wake-word/ambient gating, late final after a new onset, SpeechAborted,
  barge-in cancellation, tool continuation and history persistence.
