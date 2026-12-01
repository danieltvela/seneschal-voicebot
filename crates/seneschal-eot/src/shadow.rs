//! Pure shadow state and the bounded runtime worker.
//!
//! Shadow observations are telemetry only. They are not `SpeechEvent`s, control
//! commands or turn policy: no probability can trigger barge-in, LLM dispatch,
//! TTS, history or Active/Ambient transitions.
//!
//! The worker is default-off, owns its detector, uses a bounded queue with
//! `try_send`, and writes versioned JSONL. Queue overflow, detector errors and
//! panics become explicit diagnostic gaps; the ASR worker never awaits
//! inference or disk I/O.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::corpus::sha256_hex;
use crate::replay::{DetectorDescriptor, EotDetector};
use crate::types::{SAMPLE_RATE, SCHEMA_VERSION};

/// Probe outcome forwarded read-only from the live gate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbeObservation {
    /// End-exclusive sample of the probe.
    pub sample: u64,
    pub level: f32,
    pub below_end: bool,
    pub holding: bool,
    /// True only while an acoustic turn is open. Idle silence probes are
    /// `false` and must never open a scoring pause.
    pub active: bool,
    /// Start of the current acoustic turn (end-exclusive sample clock).
    pub turn_start_sample: u64,
    pub segment_seq: u64,
    /// Monotonic acoustic-turn counter owned by the gate.
    pub turn_index: u64,
}

/// A candidate score the shadow state wants evaluated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowRequest {
    pub segment_seq: u64,
    pub turn_index: u64,
    pub turn_start_sample: u64,
    pub pause_start_sample: u64,
    pub trigger_sample: u64,
    pub score_sample: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShadowConfig {
    pub cadence_ms: u32,
    pub context_ms: u32,
    pub queue_capacity: usize,
}

impl Default for ShadowConfig {
    fn default() -> Self {
        Self {
            cadence_ms: 100,
            context_ms: 8_000,
            queue_capacity: 16,
        }
    }
}

impl ShadowConfig {
    pub fn cadence_samples(&self) -> u64 {
        (SAMPLE_RATE as u64 * self.cadence_ms.max(1) as u64 / 1_000).max(1)
    }

    pub fn context_samples(&self) -> usize {
        (SAMPLE_RATE as u64 * self.context_ms as u64 / 1_000) as usize
    }
}

/// Pure pause/cadence state machine. It never touches audio or detectors.
#[derive(Debug, Clone)]
pub struct ShadowState {
    config: ShadowConfig,
    turn_start_sample: u64,
    last_speech_sample: Option<u64>,
    pause_start_sample: Option<u64>,
    trigger_sample: Option<u64>,
    next_score_sample: Option<u64>,
    segment_seq: u64,
    turn_index: u64,
    /// Turn index that currently owns the score state; `None` while idle.
    active_turn: Option<u64>,
}

impl ShadowState {
    pub fn new(config: ShadowConfig) -> Self {
        Self {
            config,
            turn_start_sample: 0,
            last_speech_sample: None,
            pause_start_sample: None,
            trigger_sample: None,
            next_score_sample: None,
            segment_seq: 0,
            turn_index: 0,
            active_turn: None,
        }
    }

    pub fn in_pause(&self) -> bool {
        self.pause_start_sample.is_some()
    }

    /// True while an acoustic turn is open.
    pub fn in_turn(&self) -> bool {
        self.active_turn.is_some()
    }

    /// Feed one read-only probe. Returns every score due at that probe.
    pub fn observe(&mut self, probe: ProbeObservation) -> Vec<ShadowRequest> {
        self.segment_seq = probe.segment_seq;
        self.turn_index = probe.turn_index;
        if !probe.active {
            // Idle silence is not evidence: no turn means no scoring.
            self.close_pause();
            self.active_turn = None;
            return Vec::new();
        }

        if self.active_turn != Some(probe.turn_index) {
            // A new acoustic turn never inherits the previous turn's pause or
            // its causal audio floor.
            self.close_pause();
            self.last_speech_sample = None;
            self.active_turn = Some(probe.turn_index);
            self.turn_start_sample = probe.turn_start_sample;
        } else if probe.turn_start_sample < self.turn_start_sample {
            self.turn_start_sample = probe.turn_start_sample;
        }

        if !probe.below_end {
            self.last_speech_sample = Some(probe.sample);
            self.close_pause();
            return Vec::new();
        }

        if self.pause_start_sample.is_none() {
            let start = self
                .last_speech_sample
                .unwrap_or(self.turn_start_sample)
                .max(self.turn_start_sample);
            self.pause_start_sample = Some(start);
            self.trigger_sample = Some(probe.sample);
            self.next_score_sample = Some(probe.sample.max(start));
        }

        let mut requests = Vec::new();
        let cadence = self.config.cadence_samples();
        while let Some(score) = self.next_score_sample {
            if score > probe.sample {
                break;
            }
            requests.push(ShadowRequest {
                segment_seq: probe.segment_seq,
                turn_index: probe.turn_index,
                turn_start_sample: self.turn_start_sample,
                pause_start_sample: self.pause_start_sample.unwrap_or(score),
                trigger_sample: self.trigger_sample.unwrap_or(score),
                score_sample: score,
            });
            let next = score.saturating_add(cadence);
            self.next_score_sample = Some(next);
            if next <= score {
                break;
            }
        }
        requests
    }

    /// Explicit reset at a final/reconnect; the next probe opens a fresh pause.
    pub fn reset(&mut self) {
        self.close_pause();
        self.active_turn = None;
        self.last_speech_sample = None;
    }

    fn close_pause(&mut self) {
        self.pause_start_sample = None;
        self.trigger_sample = None;
        self.next_score_sample = None;
    }
}

/// Versioned shadow observation. Deliberately has no transcript or credential
/// field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShadowObservation {
    pub schema_version: u32,
    pub session_id: String,
    pub segment_seq: u64,
    pub turn_index: u64,
    pub pause_start_sample: u64,
    pub score_sample: u64,
    pub audio_start_sample: u64,
    pub audio_end_sample: u64,
    pub p_turn_complete: Option<f32>,
    pub detector: DetectorDescriptor,
    pub inference_ms: u64,
    pub stale: bool,
    pub superseded: bool,
    pub dropped: bool,
    pub error: Option<String>,
}

impl ShadowObservation {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("shadow observation serializes")
    }
}

#[derive(Debug, Error)]
pub enum ShadowRuntimeError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("shadow worker could not start")]
    Start,
}

#[derive(Debug, Clone)]
pub struct ShadowRuntimeConfig {
    pub session_id: String,
    pub output_path: PathBuf,
    pub shadow: ShadowConfig,
}

enum Job {
    Audio { offset: u64, samples: Vec<f32> },
    Probe(ProbeObservation),
    Final { sample: u64 },
    Shutdown,
}

/// A scored request held until its pause closes so `stale`/`superseded` can be
/// decided with the same rules as replay.
struct PendingObservation {
    request: ShadowRequest,
    observation: ShadowObservation,
    completed_at_sample: u64,
}

/// How the current pause ended, and therefore which predictions became stale.
#[derive(Debug, Clone, Copy)]
enum PauseClose {
    /// Speech resumed (or the acoustic turn changed) at this sample.
    Resume(u64),
    /// The server finalized the turn; the pause ended the turn.
    Final,
    /// Worker shutdown with the pause still open.
    Shutdown,
}

/// Bounded runtime sink. All producer calls are non-blocking `try_send`.
pub struct ShadowRuntime {
    tx: SyncSender<Job>,
    handle: Option<JoinHandle<()>>,
    dropped: Arc<AtomicU64>,
    errors: Arc<AtomicU64>,
}

impl ShadowRuntime {
    pub fn start<D: EotDetector + 'static>(
        config: ShadowRuntimeConfig,
        detector: D,
    ) -> Result<Self, ShadowRuntimeError> {
        let (tx, rx) = sync_channel(config.shadow.queue_capacity.max(1));
        let dropped = Arc::new(AtomicU64::new(0));
        let errors = Arc::new(AtomicU64::new(0));
        let errors_thread = Arc::clone(&errors);
        let path = config.output_path.clone();
        let spawn_path = path.clone();
        let handle = thread::Builder::new()
            .name("eot-shadow".to_string())
            .spawn(move || {
                let result = run_worker(config, detector, rx, path, errors_thread);
                if let Err(error) = result {
                    tracing::warn!(target: "eot_shadow", "shadow worker stopped: {error}");
                }
            })
            .map_err(|source| ShadowRuntimeError::Io {
                path: spawn_path,
                source,
            })?;
        Ok(Self {
            tx,
            handle: Some(handle),
            dropped,
            errors,
        })
    }

    pub fn feed_audio(&self, offset: u64, samples: &[f32]) -> bool {
        self.send(Job::Audio {
            offset,
            samples: samples.to_vec(),
        })
    }

    pub fn observe_probe(&self, probe: ProbeObservation) -> bool {
        self.send(Job::Probe(probe))
    }

    pub fn observe_final(&self, sample: u64) -> bool {
        self.send(Job::Final { sample })
    }

    fn send(&self, job: Job) -> bool {
        match self.tx.try_send(job) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
            Err(TrySendError::Disconnected(_)) => {
                self.errors.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    pub fn shutdown(mut self) {
        let _ = self.tx.send(Job::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ShadowRuntime {
    fn drop(&mut self) {
        let _ = self.tx.send(Job::Shutdown);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_worker<D: EotDetector>(
    config: ShadowRuntimeConfig,
    mut detector: D,
    rx: std::sync::mpsc::Receiver<Job>,
    path: PathBuf,
    errors: Arc<AtomicU64>,
) -> Result<(), ShadowRuntimeError> {
    let descriptor = detector.descriptor();
    let file = File::create(&path).map_err(|source| ShadowRuntimeError::Io {
        path: path.clone(),
        source,
    })?;
    let mut sink = BufWriter::new(file);
    let mut state = ShadowState::new(config.shadow.clone());
    let context_len = config.shadow.context_samples();
    let mut context: VecDeque<f32> = VecDeque::with_capacity(context_len);
    let mut context_start: u64 = 0;
    let mut last_audio_end: u64 = 0;
    let mut pending: Vec<PendingObservation> = Vec::new();

    loop {
        let job = match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(job) => job,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        match job {
            Job::Shutdown => break,
            Job::Audio { offset, samples } => {
                if !context.is_empty() && offset != last_audio_end {
                    // A gap invalidates the causal window; drop it rather than
                    // splicing unrelated audio into a detector input.
                    context.clear();
                    context_start = offset;
                    errors.fetch_add(1, Ordering::Relaxed);
                }
                context.extend(samples.iter().copied());
                last_audio_end = offset.saturating_add(samples.len() as u64);
                while context.len() > context_len {
                    context.pop_front();
                    context_start += 1;
                }
            }
            Job::Final { sample } => {
                let _ = sample;
                flush_pending(&mut pending, PauseClose::Final, &mut sink, &errors);
                state.reset();
            }
            Job::Probe(probe) => {
                let closes = !probe.active
                    || !probe.below_end
                    || pending
                        .first()
                        .is_some_and(|item| item.request.turn_index != probe.turn_index);
                if closes {
                    flush_pending(
                        &mut pending,
                        PauseClose::Resume(probe.sample),
                        &mut sink,
                        &errors,
                    );
                }
                for request in state.observe(probe) {
                    if pending.first().is_some_and(|item| {
                        item.request.turn_index != request.turn_index
                            || item.request.pause_start_sample != request.pause_start_sample
                    }) {
                        flush_pending(
                            &mut pending,
                            PauseClose::Resume(request.pause_start_sample),
                            &mut sink,
                            &errors,
                        );
                    }
                    let end = request.score_sample.min(last_audio_end).max(context_start);
                    let floor = request
                        .turn_start_sample
                        .max(end.saturating_sub(context_len as u64))
                        .max(context_start);
                    let start = floor.min(end);
                    let mut audio = Vec::with_capacity(end.saturating_sub(start) as usize);
                    for index in start..end {
                        let context_index = index.saturating_sub(context_start) as usize;
                        audio.push(context.get(context_index).copied().unwrap_or(0.0));
                    }
                    let causal = crate::replay::CausalAudio {
                        start_sample: start,
                        end_sample: end,
                        sha256: sha256_hex(
                            &audio
                                .iter()
                                .flat_map(|sample| sample.to_le_bytes())
                                .collect::<Vec<_>>(),
                        ),
                        samples: audio,
                    };
                    let (probability, inference_samples, error) = score(&mut detector, &causal);
                    if error.is_some() {
                        errors.fetch_add(1, Ordering::Relaxed);
                    }
                    let completed_at_sample =
                        request.score_sample.saturating_add(inference_samples);
                    let observation = ShadowObservation {
                        schema_version: SCHEMA_VERSION,
                        session_id: config.session_id.clone(),
                        segment_seq: request.segment_seq,
                        turn_index: request.turn_index,
                        pause_start_sample: request.pause_start_sample,
                        score_sample: request.score_sample,
                        audio_start_sample: start,
                        audio_end_sample: end,
                        p_turn_complete: probability,
                        detector: descriptor.clone(),
                        inference_ms: inference_samples * 1_000 / SAMPLE_RATE as u64,
                        stale: false,
                        superseded: false,
                        dropped: probability.is_none(),
                        error,
                    };
                    pending.push(PendingObservation {
                        request,
                        observation,
                        completed_at_sample,
                    });
                }
            }
        }
    }
    flush_pending(&mut pending, PauseClose::Shutdown, &mut sink, &errors);
    let _ = sink.flush();
    Ok(())
}

/// Write every buffered observation once the pause disposition is known.
///
/// `superseded` mirrors replay: a later decision for the same pause whose score
/// sample is earlier than this prediction's completion superseded it. `stale`
/// is set only when speech resumed (or the turn changed) before inference
/// completed; a `.completed` final ends the turn rather than invalidating it.
fn flush_pending(
    pending: &mut Vec<PendingObservation>,
    close: PauseClose,
    sink: &mut BufWriter<File>,
    errors: &AtomicU64,
) {
    let items = std::mem::take(pending);
    let resume_sample = match close {
        PauseClose::Resume(sample) => Some(sample),
        PauseClose::Final | PauseClose::Shutdown => None,
    };
    for (index, item) in items.iter().enumerate() {
        let superseded = item.request.score_sample < item.completed_at_sample
            && items[index + 1..]
                .iter()
                .any(|later| later.request.score_sample < item.completed_at_sample);
        let stale = resume_sample.is_some_and(|sample| item.completed_at_sample > sample);
        let mut observation = item.observation.clone();
        observation.superseded = superseded;
        observation.stale = stale;
        if serde_json::to_writer(&mut *sink, &observation).is_err() {
            errors.fetch_add(1, Ordering::Relaxed);
        } else {
            let _ = sink.write_all(b"\n");
            let _ = sink.flush();
        }
    }
}

fn score<D: EotDetector>(
    detector: &mut D,
    audio: &crate::replay::CausalAudio,
) -> (Option<f32>, u64, Option<String>) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| detector.predict(audio)));
    match result {
        Ok(Ok(prediction)) => {
            if prediction.probability.is_finite() && (0.0..=1.0).contains(&prediction.probability) {
                (
                    Some(prediction.probability),
                    prediction.inference_samples,
                    None,
                )
            } else {
                (
                    None,
                    0,
                    Some(format!("invalid probability: {}", prediction.probability)),
                )
            }
        }
        Ok(Err(error)) => (None, 0, Some(error.to_string())),
        Err(_) => (None, 0, Some("detector panicked".to_string())),
    }
}

/// Convenience path helper for tests.
pub fn runtime_config(
    session_id: impl Into<String>,
    output_path: impl AsRef<Path>,
) -> ShadowRuntimeConfig {
    ShadowRuntimeConfig {
        session_id: session_id.into(),
        output_path: output_path.as_ref().to_path_buf(),
        shadow: ShadowConfig::default(),
    }
}
