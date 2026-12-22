//! Opt-in local voice-session capture for diagnosing capture/STT/turn-taking.
//!
//! Disabled unless `VOICE_CAPTURE_DIR` is set. When enabled, one timestamped
//! directory contains:
//! - `mic.wav`: the exact 16 kHz mono PCM consumed by STT;
//! - `agent.wav`: actual speaker playback (post-volume/ducking) resampled to
//!   16 kHz mono and aligned to the same wall-clock timeline;
//! - `events.jsonl`: timestamped STT, response and pipeline events;
//! - `manifest.json`: bounded-session metadata and validity flags.
//!
//! Recording is best-effort and non-blocking: writers run on a dedicated
//! thread, queue saturation is counted instead of stalling audio capture, and
//! length is bounded by `VOICE_CAPTURE_MAX_MINUTES` (default 10, max 60).
//! Files are local diagnostic data; callers should delete them after review.

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use seneschal_core::audio::audio_transform::StreamingResampler;
use seneschal_core::audio::output::PlaybackTap;
use seneschal_core::stt::SpeechEvent;
use seneschal_eot::recorder::{RecordedSession, WavRecorder};
use serde_json::{Value, json};

const CAPTURE_RATE: u32 = 16_000;
const DEFAULT_MAX_MINUTES: u64 = 10;
const MAX_MINUTES_LIMIT: u64 = 60;
const QUEUE_CAPACITY: usize = 1024;
/// Ignore small scheduling gaps between consecutive callbacks; larger gaps
/// become silence in the aligned track so both WAVs share wall-clock time.
const GAP_THRESHOLD_SECS: f64 = 0.08;
const PAD_CHUNK: usize = 4096;

#[derive(Clone)]
pub struct VoiceCaptureHandle {
    tx: SyncSender<CaptureMessage>,
    start: Instant,
    dropped: Arc<AtomicU64>,
}

impl VoiceCaptureHandle {
    /// Feed the exact 16 kHz mono signal that STT consumes.
    pub fn mic(&self, sample_rate: u32, samples: &[f32]) {
        if sample_rate == 0 || samples.is_empty() {
            return;
        }
        let duration = samples.len() as f64 / sample_rate as f64;
        let at = Instant::now()
            .checked_sub(Duration::from_secs_f64(duration))
            .unwrap_or_else(Instant::now);
        self.send(CaptureMessage::Mic {
            at,
            sample_rate,
            samples: samples.to_vec(),
        });
    }

    /// Append one timestamped structured event to `events.jsonl`.
    pub fn event(&self, kind: &'static str, data: Value) {
        self.send(CaptureMessage::Event {
            at: Instant::now(),
            kind,
            data,
        });
    }

    fn send(&self, message: CaptureMessage) {
        match self.tx.try_send(message) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                let previous = self.dropped.fetch_add(1, Ordering::Relaxed);
                if previous == 0 {
                    tracing::warn!(
                        target: "voice_capture",
                        "Voice capture queue is full/closed; recording will be marked incomplete"
                    );
                }
            }
        }
    }
}

impl PlaybackTap for VoiceCaptureHandle {
    fn push(&self, sample_rate: u32, channels: u16, interleaved: &[f32]) {
        if sample_rate == 0 || channels == 0 || interleaved.is_empty() {
            return;
        }
        self.send(CaptureMessage::Agent {
            at: Instant::now(),
            sample_rate,
            channels,
            samples: interleaved.to_vec(),
        });
    }
}

enum CaptureMessage {
    Mic {
        at: Instant,
        sample_rate: u32,
        samples: Vec<f32>,
    },
    Agent {
        at: Instant,
        sample_rate: u32,
        channels: u16,
        samples: Vec<f32>,
    },
    Event {
        at: Instant,
        kind: &'static str,
        data: Value,
    },
    Finish,
}

fn restrict_path(path: &Path, _mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(_mode));
    }
}

pub struct VoiceCapture {
    handle: VoiceCaptureHandle,
    writer: Option<JoinHandle<Result<CaptureSummary>>>,
    dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct CaptureSummary {
    pub dir: PathBuf,
    pub duration_ms: u64,
    pub events: u64,
    pub dropped_messages: u64,
    pub mic_valid: bool,
    pub agent_valid: bool,
    pub truncated: bool,
}

impl VoiceCapture {
    /// Build the capture from `VOICE_CAPTURE_DIR`. `Ok(None)` means disabled.
    pub fn from_env() -> Result<Option<Self>> {
        let Some(dir_value) = std::env::var_os("VOICE_CAPTURE_DIR") else {
            return Ok(None);
        };
        let dir_value = dir_value.to_string_lossy().trim().to_string();
        if dir_value.is_empty() {
            return Ok(None);
        }
        let base_dir = PathBuf::from(&dir_value);
        if base_dir.exists() && !base_dir.is_dir() {
            bail!(
                "VOICE_CAPTURE_DIR points to a file, not a directory: {}",
                base_dir.display()
            );
        }
        fs::create_dir_all(&base_dir)
            .with_context(|| format!("could not create {}", base_dir.display()))?;

        let stamp = Utc::now().format("%Y%m%d-%H%M%S").to_string();
        let mut session_dir = base_dir.join(format!("session-{stamp}"));
        let mut suffix = 1u32;
        while session_dir.exists() {
            session_dir = base_dir.join(format!("session-{stamp}-{suffix}"));
            suffix = suffix.saturating_add(1);
        }
        fs::create_dir_all(&session_dir)
            .with_context(|| format!("could not create {}", session_dir.display()))?;
        restrict_path(&session_dir, 0o700);

        let max_minutes = std::env::var("VOICE_CAPTURE_MAX_MINUTES")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|minutes| *minutes > 0)
            .unwrap_or(DEFAULT_MAX_MINUTES)
            .clamp(1, MAX_MINUTES_LIMIT);
        let max_samples = max_minutes
            .saturating_mul(60)
            .saturating_mul(CAPTURE_RATE as u64);

        let mic_path = session_dir.join("mic.wav");
        let agent_path = session_dir.join("agent.wav");
        let events_path = session_dir.join("events.jsonl");
        let manifest_path = session_dir.join("manifest.json");
        let mic = WavRecorder::create(&mic_path, max_samples)
            .with_context(|| format!("could not create {}", mic_path.display()))?;
        let agent = WavRecorder::create(&agent_path, max_samples)
            .with_context(|| format!("could not create {}", agent_path.display()))?;
        let events = File::create(&events_path)
            .with_context(|| format!("could not create {}", events_path.display()))?;
        for path in [&mic_path, &agent_path, &events_path] {
            restrict_path(path, 0o600);
        }

        let start = Instant::now();
        let created_at = Utc::now().to_rfc3339();
        let dropped = Arc::new(AtomicU64::new(0));
        let (tx, rx) = sync_channel(QUEUE_CAPACITY);
        let writer_start = start;
        let writer_dir = session_dir.clone();
        let writer_handle_dir = session_dir.clone();
        let writer_dropped = Arc::clone(&dropped);
        let writer = thread::Builder::new()
            .name("voice-capture-writer".to_string())
            .spawn(move || {
                run_writer(
                    rx,
                    mic,
                    agent,
                    BufWriter::new(events),
                    writer_start,
                    writer_dir,
                    created_at,
                    max_minutes as f64 * 60.0,
                    max_samples,
                    writer_dropped,
                )
            })
            .with_context(|| {
                format!(
                    "could not start voice capture writer for {}",
                    writer_handle_dir.display()
                )
            })?;

        let handle = VoiceCaptureHandle {
            tx,
            start,
            dropped: Arc::clone(&dropped),
        };
        let readme = session_dir.join("README.txt");
        let _ = fs::write(
            &readme,
            "Seneschal local diagnostic capture\n\
             =================================\n\
             mic.wav   : exact signal consumed by STT (16 kHz mono PCM16)\n\
             agent.wav : actual local playback (post-volume/ducking, resampled to 16 kHz mono)\n\
             events.jsonl : timestamped STT, response and pipeline events (t_ms from capture start)\n\
             manifest.json: duration, validity and dropped-message counters\n\n\
             Privacy: these files contain raw voice audio and conversation text. \
             They are local-only, never uploaded, and should be deleted after diagnosis.\n",
        );
        restrict_path(&readme, 0o600);
        tracing::info!(
            target: "voice_capture",
            dir = %session_dir.display(),
            max_minutes,
            "Voice session capture enabled (local diagnostic files: mic.wav, agent.wav, events.jsonl)"
        );
        Ok(Some(Self {
            handle,
            writer: Some(writer),
            dir: session_dir,
        }))
    }

    pub fn handle(&self) -> VoiceCaptureHandle {
        self.handle.clone()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Flush both WAV tracks and events, write the manifest and join the writer.
    pub fn finish(mut self) -> Result<CaptureSummary> {
        let _ = self.handle.tx.send(CaptureMessage::Finish);
        let writer = self
            .writer
            .take()
            .ok_or_else(|| anyhow!("voice capture already finalized"))?;
        let summary = writer
            .join()
            .map_err(|_| anyhow!("voice capture writer thread panicked"))??;
        tracing::info!(
            target: "voice_capture",
            dir = %summary.dir.display(),
            duration_ms = summary.duration_ms,
            events = summary.events,
            dropped = summary.dropped_messages,
            mic_valid = summary.mic_valid,
            agent_valid = summary.agent_valid,
            truncated = summary.truncated,
            "Voice session capture finalized"
        );
        Ok(summary)
    }
}

impl Drop for VoiceCapture {
    fn drop(&mut self) {
        if let Some(writer) = self.writer.take() {
            let _ = self.handle.tx.send(CaptureMessage::Finish);
            let _ = writer.join();
        }
    }
}

struct Track {
    recorder: WavRecorder,
    resampler: StreamingResampler,
    last_at: Option<Instant>,
    last_duration: f64,
    valid: bool,
    max_samples: u64,
}

impl Track {
    fn new(recorder: WavRecorder, max_samples: u64) -> Self {
        Self {
            recorder,
            resampler: StreamingResampler::new(CAPTURE_RATE, CAPTURE_RATE),
            last_at: None,
            last_duration: 0.0,
            valid: true,
            max_samples,
        }
    }

    fn push(
        &mut self,
        at: Instant,
        start: Instant,
        sample_rate: u32,
        channels: u16,
        samples: &[f32],
    ) {
        if !self.valid || sample_rate == 0 || channels == 0 || samples.is_empty() {
            return;
        }
        let mono: Vec<f32> = if channels <= 1 {
            samples.to_vec()
        } else {
            let channels = usize::from(channels);
            samples
                .chunks(channels)
                .map(|frame| frame.iter().sum::<f32>() / channels as f32)
                .collect()
        };
        if mono.is_empty() {
            return;
        }
        let source_duration = mono.len() as f64 / sample_rate as f64;
        let resampled = self.resampler.process(&mono, sample_rate, CAPTURE_RATE);
        if let Some(previous_at) = self.last_at {
            let delta = at
                .checked_duration_since(previous_at)
                .map(|value| value.as_secs_f64())
                .unwrap_or(0.0);
            let gap = delta - self.last_duration;
            if gap > GAP_THRESHOLD_SECS {
                self.pad_samples((gap * CAPTURE_RATE as f64).round() as u64);
            }
        } else {
            let lead = at
                .checked_duration_since(start)
                .map(|value| value.as_secs_f64())
                .unwrap_or(0.0);
            if lead > 0.0 {
                self.pad_samples((lead * CAPTURE_RATE as f64).round() as u64);
            }
        }
        self.write(&resampled);
        self.last_at = Some(at);
        self.last_duration = source_duration;
    }

    fn write(&mut self, samples: &[f32]) {
        if !self.valid || samples.is_empty() {
            return;
        }
        if !self.recorder.feed(samples) {
            self.valid = false;
        }
    }

    fn pad_samples(&mut self, mut remaining: u64) {
        if remaining == 0 || !self.valid {
            return;
        }
        let padded = self
            .recorder
            .written_samples()
            .saturating_add(remaining)
            .min(self.max_samples);
        remaining = padded.saturating_sub(self.recorder.written_samples());
        while remaining > 0 && self.valid {
            let take = remaining.min(PAD_CHUNK as u64) as usize;
            let zeros = [0.0f32; PAD_CHUNK];
            if !self.recorder.feed(&zeros[..take]) {
                self.valid = false;
                break;
            }
            remaining -= take as u64;
        }
    }

    fn finish(mut self, target_samples: u64) -> Result<RecordedSession> {
        let tail = self.resampler.flush();
        self.write(&tail);
        if self.valid {
            self.pad_samples(target_samples.saturating_sub(self.recorder.written_samples()));
        }
        self.recorder.finish().map_err(Into::into)
    }
}

#[allow(clippy::too_many_arguments)]
fn run_writer(
    rx: Receiver<CaptureMessage>,
    mic_recorder: WavRecorder,
    agent_recorder: WavRecorder,
    mut events: BufWriter<File>,
    start: Instant,
    dir: PathBuf,
    created_at: String,
    max_seconds: f64,
    max_samples: u64,
    dropped: Arc<AtomicU64>,
) -> Result<CaptureSummary> {
    let mut mic = Track::new(mic_recorder, max_samples);
    let mut agent = Track::new(agent_recorder, max_samples);
    let mut event_count = 0u64;
    while let Ok(message) = rx.recv() {
        match message {
            CaptureMessage::Mic {
                at,
                sample_rate,
                samples,
            } => {
                if start.elapsed().as_secs_f64() <= max_seconds {
                    mic.push(at, start, sample_rate, 1, &samples);
                }
            }
            CaptureMessage::Agent {
                at,
                sample_rate,
                channels,
                samples,
            } => {
                if start.elapsed().as_secs_f64() <= max_seconds {
                    agent.push(at, start, sample_rate, channels, &samples);
                }
            }
            CaptureMessage::Event { at, kind, data } => {
                let t_ms = at
                    .checked_duration_since(start)
                    .map(|value| value.as_millis() as u64)
                    .unwrap_or(0);
                let line = json!({ "t_ms": t_ms, "kind": kind, "data": data });
                if serde_json::to_writer(&mut events, &line).is_ok()
                    && events.write_all(b"\n").is_ok()
                {
                    event_count += 1;
                }
            }
            CaptureMessage::Finish => break,
        }
    }
    let _ = events.flush();
    let elapsed = start.elapsed().as_secs_f64();
    let target_samples = ((elapsed * CAPTURE_RATE as f64).round() as u64).min(max_samples);
    let truncated = elapsed > max_seconds;
    let mic_recorded = mic.finish(target_samples)?;
    let agent_recorded = agent.finish(target_samples)?;
    let mic_valid = mic_recorded.valid;
    let agent_valid = agent_recorded.valid;
    let manifest_path = dir.join("manifest.json");
    let duration_ms = target_samples.saturating_mul(1000) / CAPTURE_RATE as u64;
    let dropped_messages = dropped.load(Ordering::Relaxed);
    let manifest = json!({
        "schema": 1,
        "created_at": created_at,
        "finished_at": Utc::now().to_rfc3339(),
        "sample_rate": CAPTURE_RATE,
        "channels": 1,
        "mic_wav": "mic.wav",
        "agent_wav": "agent.wav",
        "events_jsonl": "events.jsonl",
        "duration_ms": duration_ms,
        "events": event_count,
        "dropped_messages": dropped_messages,
        "mic_samples": mic_recorded.duration_samples,
        "agent_samples": agent_recorded.duration_samples,
        "mic_valid": mic_valid,
        "agent_valid": agent_valid,
        "truncated": truncated,
    });
    fs::write(&manifest_path, serde_json::to_vec_pretty(&manifest)?)
        .with_context(|| format!("could not write {}", manifest_path.display()))?;
    restrict_path(&manifest_path, 0o600);
    Ok(CaptureSummary {
        dir,
        duration_ms,
        events: event_count,
        dropped_messages,
        mic_valid,
        agent_valid,
        truncated,
    })
}

/// Append STT/ASR events to the capture timeline. Includes raw partials,
/// finals (even those later rejected), aborts and trailing-silence metadata.
pub fn capture_speech_event(handle: &VoiceCaptureHandle, event: &SpeechEvent) {
    match event {
        SpeechEvent::SpeechStart { segment_seq } => {
            handle.event("stt_start", json!({"seq": segment_seq}));
        }
        SpeechEvent::UtteranceReady {
            segment_seq,
            audio,
            trailing_silence,
        } => {
            handle.event(
                "stt_utterance_ready",
                json!({
                    "seq": segment_seq,
                    "samples": audio.len(),
                    "trailing_silence_samples": trailing_silence,
                    "trailing_silence_ms": trailing_silence.saturating_mul(1000) / CAPTURE_RATE as usize,
                }),
            );
        }
        SpeechEvent::EotCandidate {
            segment_seq,
            audio,
            trailing_silence,
        } => {
            handle.event(
                "stt_eot_candidate",
                json!({
                    "seq": segment_seq,
                    "samples": audio.len(),
                    "trailing_silence_samples": trailing_silence,
                    "trailing_silence_ms": trailing_silence.saturating_mul(1000) / CAPTURE_RATE as usize,
                }),
            );
        }
        SpeechEvent::SpeechEnd {
            segment_seq,
            quality,
        } => {
            handle.event(
                "stt_final",
                json!({
                    "seq": segment_seq,
                    "text": quality.text,
                    "chars": quality.text.chars().count(),
                    "no_speech_prob": quality.no_speech_prob,
                    "avg_logprob": quality.avg_logprob,
                    "compression_ratio": quality.compression_ratio,
                }),
            );
        }
        SpeechEvent::SpeechAborted {
            segment_seq,
            reason,
        } => {
            handle.event(
                "stt_aborted",
                json!({"seq": segment_seq, "reason": format!("{reason:?}")}),
            );
        }
        SpeechEvent::Speech(partial) => {
            handle.event(
                "stt_partial",
                json!({
                    "seq": partial.segment_seq,
                    "revision": partial.revision,
                    "text": partial.text,
                    "legacy_delta": partial.legacy_delta,
                }),
            );
        }
        SpeechEvent::Shadow(_) => {}
    }
}

/// True when `VOICE_CAPTURE_DIR` is configured to a non-empty path.
pub fn is_enabled() -> bool {
    std::env::var_os("VOICE_CAPTURE_DIR")
        .map(|value| !value.to_string_lossy().trim().is_empty())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use seneschal_core::stt::TranscriptionQuality;

    #[test]
    fn disabled_without_directory() {
        temp_env::with_vars([("VOICE_CAPTURE_DIR", None::<&str>)], || {
            assert!(VoiceCapture::from_env().unwrap().is_none());
        });
    }

    #[test]
    fn empty_directory_is_disabled() {
        temp_env::with_vars([("VOICE_CAPTURE_DIR", Some("   "))], || {
            assert!(VoiceCapture::from_env().unwrap().is_none());
        });
    }

    #[test]
    fn manual_capture_writes_aligned_wavs_events_and_manifest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let base = tmp.path().to_path_buf();
        let dir_value = base.to_string_lossy().to_string();
        temp_env::with_vars(
            [
                ("VOICE_CAPTURE_DIR", Some(dir_value.as_str())),
                ("VOICE_CAPTURE_MAX_MINUTES", Some("1")),
            ],
            || {
                let capture = VoiceCapture::from_env().unwrap().expect("capture enabled");
                let handle = capture.handle();
                handle.mic(16_000, &vec![0.1f32; 160]);
                handle.push(
                    24_000,
                    2,
                    &vec![0.2f32; 240]
                        .into_iter()
                        .flat_map(|s| [s, s])
                        .collect::<Vec<_>>(),
                );
                capture_speech_event(
                    &handle,
                    &SpeechEvent::SpeechEnd {
                        segment_seq: 7,
                        quality: TranscriptionQuality {
                            text: "hola mundo".into(),
                            no_speech_prob: 0.0,
                            avg_logprob: -0.2,
                            compression_ratio: 1.1,
                        },
                    },
                );
                let summary = capture.finish().unwrap();
                assert_eq!(summary.events, 1);
                assert!(summary.dir.join("mic.wav").exists());
                assert!(summary.dir.join("agent.wav").exists());
                assert!(summary.dir.join("events.jsonl").exists());
                assert!(summary.dir.join("manifest.json").exists());
                let events = fs::read_to_string(summary.dir.join("events.jsonl")).unwrap();
                assert!(events.contains("\"kind\":\"stt_final\""));
                assert!(events.contains("hola mundo"));
                let manifest: Value =
                    serde_json::from_slice(&fs::read(summary.dir.join("manifest.json")).unwrap())
                        .unwrap();
                assert_eq!(manifest["schema"], 1);
                assert_eq!(manifest["sample_rate"], 16_000);
                let mic = fs::read(summary.dir.join("mic.wav")).unwrap();
                assert_eq!(&mic[0..4], b"RIFF");
                let agent = fs::read(summary.dir.join("agent.wav")).unwrap();
                assert_eq!(&agent[0..4], b"RIFF");
            },
        );
    }

    #[test]
    fn speech_events_preserve_trailing_silence_and_raw_text() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir_value = tmp.path().to_string_lossy().to_string();
        temp_env::with_vars([("VOICE_CAPTURE_DIR", Some(dir_value.as_str()))], || {
            let capture = VoiceCapture::from_env().unwrap().unwrap();
            let handle = capture.handle();
            capture_speech_event(
                &handle,
                &SpeechEvent::UtteranceReady {
                    segment_seq: 3,
                    audio: Arc::new(vec![0.0; 1600]),
                    trailing_silence: 320,
                },
            );
            capture_speech_event(
                &handle,
                &SpeechEvent::SpeechEnd {
                    segment_seq: 3,
                    quality: TranscriptionQuality {
                        text: "texto".into(),
                        no_speech_prob: 0.0,
                        avg_logprob: 0.0,
                        compression_ratio: 1.0,
                    },
                },
            );
            let summary = capture.finish().unwrap();
            let events = fs::read_to_string(summary.dir.join("events.jsonl")).unwrap();
            assert!(events.contains("stt_utterance_ready"));
            assert!(events.contains("\"trailing_silence_ms\":20"));
            assert!(events.contains("stt_final"));
        });
    }
}
