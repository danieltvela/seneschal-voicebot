# Audio Internals — Architecture Reference

The audio subsystem (`src/audio/`) handles microphone capture, speaker playback, sample-rate resampling, ring buffering, ambient context buffering, and background filler sound.

## AudioOutput (Playback)

```rust
pub struct AudioOutput;

impl AudioOutput {
    /// Create a null audio output for testing (no-op).
    pub fn null() -> Arc<AudioOutput>;

    /// Play audio samples to CPAL speaker output.
    /// cancel: atomic flag checked per-chunk; set to true to abort playback.
    pub fn play_blocking(
        &self,
        samples: &[f32],
        sample_rate: u32,
        cancel: &Arc<AtomicBool>,
    ) -> Result<()>;
}
```

The `null()` constructor returns an `AudioOutput` that silently discards all samples — used in tests and when no output device is available.

The `play_blocking` method:
1. Opens a CPAL output stream with the requested sample rate and mono channels.
2. Splits samples into chunks (configurable via `AUDIO_CHUNK_MS`, default 100 ms).
3. For each chunk, checks `cancel.load(Ordering::Relaxed)` — if true, returns immediately (barge-in).
4. Writes chunk to CPAL and sleeps for chunk duration.

## AudioCapture (Microphone)

```rust
pub struct AudioCapture;

impl AudioCapture {
    pub fn start(
        config: &Config,
        audio_tx: async_channel::Sender<AudioChunk>,
        cancel: CancellationToken,
    ) -> Result<tokio::task::JoinHandle<()>>;
}
```

- Opens a CPAL input stream, preferring a supported **16 kHz mono** configuration even when the device's default config is 44.1/48 kHz stereo (for example CPAL's ALSA `pulse` plugin wrapping a 16 kHz PipeWire source). The sample format prefers `f32`, then `i16`.
- If no 16 kHz mono config is supported, falls back to the device default config, logs a warning, and the main loop resamples.
- Pushes raw `AudioChunk` structs into a bounded `async_channel` (200 slots).
- The `cancel` token stops capture cleanly.

## AudioChunk

```rust
pub struct AudioChunk {
    pub samples: Vec<f32>,
    pub sample_rate: u32,
    pub channels: u16,
    pub timestamp: Instant,
}
```

## AudioTransformer (Resampling)

```rust
pub struct AudioTransformer {
    target_sample_rate: u32,
    target_channels: u16,
    target_bit_depth: u16,
    resampler: Option<FftFixedIn<f32>>,   // rubato
    source_sample_rate: u32,
    source_channels: u16,
    chunk_size: usize,
}

impl AudioTransformer {
    pub fn new(config: &Config, source_sample_rate: u32, source_channels: u16) -> Result<Self>;
    pub fn transform(&mut self, chunk: AudioChunk) -> Result<TransformedAudio>;
}
```

### Transform Pipeline

```
AudioChunk (raw f32 samples)
  │
  ├─ to_mono / to_stereo  (channel conversion)
  │
  ├─ resample            (rubato::FftFixedIn<f32>, band-limited SRC)
  │
  └─ to_pcm_bytes        (f32 → i16 LE or i24 LE or f32 LE)
  │
  ▼
TransformedAudio { data: Vec<u8>, sample_rate, channels, bit_depth }
```

- **Channel conversion:** averages frames for stereo-to-mono; duplicates for mono-to-stereo.
- **Resampling:** Uses `rubato::FftFixedIn<f32>` with 2 sub-chunks. Handles deinterleaving/reinterleaving.
- **PCM encoding:** 16-bit signed LE (default), 24-bit (3 bytes), or 32-bit float LE depending on `bit_depth`.

### Streaming capture resampler

```rust
pub struct StreamingResampler { /* rubato::FftFixedIn<f32> + carry buffer */ }

impl StreamingResampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Self;
    pub fn process(&mut self, samples: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32>;
    pub fn flush(&mut self) -> Vec<f32>;
}
```

The main capture loop uses this only as a fallback when the device cannot be opened at 16 kHz mono. It keeps filter state across arbitrary input chunks (and reconfigures on capture rate changes), so there are no boundary clicks or nearest-neighbour aliasing.

```rust
pub fn resample_nearest(samples: &[f32], from_rate: u32, to_rate: u32) -> Vec<f32>;
```

Legacy/test helper for offline fixtures, and last-resort fallback if rubato cannot be initialized. The live path no longer uses point-sampling when a 44.1/48 kHz device must be resampled.

## Ring Buffer (Speech Buffer)

```rust
// crates/seneschal-core/src/audio/buffer.rs
pub struct AudioBuffer { /* circular buffer */ }
```

Rolling window of recent microphone audio (30 s) kept by the main loop for
legacy provider speaker verification. It is not the Nemotron STT input path:
the queue-backed runtime carries the complete `UtteranceReady` PCM and uses
that exact buffer for speaker verification (see below).

## STT Pipeline (VAD + segmentation + live transcription)

The observable behavior is specified in [`doc/stt-contract.md`](stt-contract.md).

```
Mic (CPAL, 16 kHz mono preferred; streaming resample only as fallback)
  → NemotronRuntimeProvider::process_audio (non-blocking hand-off)
      → local VadSegmenter (Silero probes, 200 ms; quiet captures normalized;
        confirm N-of-window; real-audio pre-roll; closed only by silence)
          → SpeechStart { segment_seq } → LISTENING + barge-in
          → UtteranceReady { seq, Arc<PCM> } → FIFO utterance queue
              → single Nemotron REST worker (one request in flight)
              → SpeechEnd { seq, quality } / typed SpeechAborted
  → AudioEvents: speaker verification on the utterance's own PCM,
    NoSpeechGate, ambient/wake-word, then TranscriptReady → LLM
```

Key properties:

- The VAD has one owner and both boundaries are local. There is no server
  endpointing, persistent WebSocket, per-utterance reset, `clear`/`commit`,
  keepalive or late-final transport recovery.
- A new utterance is independent: it queues behind any transcription already in
  flight, and every closed segment gets exactly one terminal disposition.
- `UtteranceReady` carries complete audio, including pre-roll and trailing
  silence. `AudioEvents` never rebuilds it from the microphone buffer.
- Nemotron emits no partials. Partials and shadow metrics remain legacy
  provider/offline diagnostics only.

Legacy whisper/parakeet/openai providers still use the shared `VadSegmenter` +
`LiveStreamer` live-decode path in `seneschal-core`; the macOS speech provider
keeps its own state machine.

## Voice session capture (diagnostics)

With `VOICE_CAPTURE_DIR` set, `src/voice_capture.rs` owns a bounded writer
thread and two aligned PCM16 mono 16 kHz WAV tracks:

- `mic.wav` receives the same downmixed/resampled PCM the STT provider consumes.
- `agent.wav` receives samples from `AudioOutput`'s device callback
  (`PlaybackTap`), after volume/ducking and after barge-in has removed queued
  audio, then downmixes/resamples to 16 kHz. Wall-clock gaps are padded with
  silence so both tracks share the session timeline.
- `events.jsonl` records raw STT events (`stt_start`, `stt_partial`, `stt_final`,
  `stt_aborted`, trailing-silence metadata), TUI `user_message`/`assistant_response`
  tokens and `state` transitions with `t_ms` from capture start.
- `manifest.json` records validity, duration, event count and dropped messages.

The recording callback only does `try_send`; queue saturation is counted and
never blocks audio. Capture is off unless explicitly enabled, local-only, and
finalized on SIGINT/SIGTERM or normal TUI close.

## Ambient Context Buffer

```rust
// src/audio/ambient_buffer.rs
pub struct AmbientContextBuffer {
    entries: VecDeque<AmbientEntry>,
    max_entries: usize,
    window_duration: Duration,
}

struct AmbientEntry {
    text: String,
    timestamp: Instant,
    speaker_id: Option<usize>,
    is_wake_word: bool,
}
```

Maintains a rolling window of ambient speech context for:
- Speaker verification (identifying who is speaking)
- Wake word detection
- Ambient-to-Active mode transitions

**Eviction policy:**
- Fixed `max_entries` (default 30).
- Time-based eviction: entries older than `window_duration` (default 3 minutes) are removed.
- Oldest entries evicted first when both limits are reached.

### Env Vars

| Variable | Default | Description |
|----------|---------|-------------|
| `AMBIENT_BUFFER_MINUTES` | `3` | Rolling window duration |
| `AMBIENT_BUFFER_MAX_ENTRIES` | `30` | Max buffered utterances |

## Filler Sound (Background Processing Cue)

```rust
pub struct FillerController {
    audio_output: Arc<AudioOutput>,
    generation: Arc<AtomicU64>,
    active: Arc<AtomicBool>,
    sample_rate: u32,
}

impl FillerController {
    pub fn new(audio_output: Arc<AudioOutput>, sample_rate: u32) -> Self;

    /// Start playing a subtle "processing" sound.
    pub fn start(&self);

    /// Stop the sound.
    pub fn stop(&self);

    pub fn is_active(&self) -> bool;
}
```

### Sound Characteristics

- **Tone:** 440 Hz sine wave
- **Amplitude:** 0.05 (very quiet, background level)
- **Burst:** 200 ms on, 800 ms off, repeating
- **Envelope:** 10 ms fade-in/fade-out to avoid clicks
- **Thread:** Runs on a **blocking thread** (not tokio task) with cancel check per tick

### When Used

- Started when a tool call is dispatched (auditory feedback that work is happening)
- Stopped when the tool returns or barge-in occurs

### Cancellation

Uses a generation counter: `start()` increments it, `stop()` increments it. The loop checks the generation on every tick (every 50 ms) and exits on mismatch.

## Device Monitor

```rust
// src/device_monitor.rs
pub struct DeviceMonitor;

impl DeviceMonitor {
    pub fn spawn(
        audio_tx: async_channel::Sender<AudioChunk>,
        cancel: CancellationToken,
    ) -> tokio::task::JoinHandle<()>;
}
```

On macOS/other platforms it polls CPAL device enumeration. On Linux the
monitor combines PipeWire/PulseAudio cards (`pactl`), BlueZ connected audio
devices as a fallback, the kernel `wireless_status` USB attribute, and an
isolated HID link probe for Poly BT600/BT700 dongles whose USB card persists
while the headset is off. It emits `ProactiveEvent::DeviceConnected` only when
a new connection identity appears (or while capture is idle and a device is
present). The main loop reopens capture/output and sends the configured
startup greeting on every real connection. A baseline snapshot at startup
does not re-trigger the greeting already sent at launch.

## Speaker Verification

```rust
// src/audio/speaker.rs
pub struct SpeakerVerifier { /* sherpa-onnx embedding model */ }
```

Uses sherpa-onnx speaker embedding model to identify who is speaking. Maintains up to `SPEAKER_MAX_PROFILES` (default 5) speaker profiles. The first profile (id=0) is the main user.

### Env Vars

| Variable | Default | Description |
|----------|---------|-------------|
| `SPEAKER_MODEL` | auto-detect (`models/speaker_embedding.onnx`) | Path to ONNX model |
| `SPEAKER_ENROLLMENT_PATH` | `data/pro/speaker.emb` | Base path for profiles |
| `SPEAKER_SIMILARITY_MIN` | `0.45` | Cosine similarity threshold |
| `SPEAKER_AMBIENT_TRIGGER` | `3` | Consecutive non-main-user segments to switch to Ambient mode |
| `SPEAKER_MAX_PROFILES` | `5` | Max auto-enrolled profiles |
