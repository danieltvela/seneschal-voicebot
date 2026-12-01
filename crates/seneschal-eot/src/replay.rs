//! Sample-clocked replay runner and detector contract.
//!
//! The runner constructs one immutable candidate schedule, then hands every
//! adapter the same causal PCM slice for each candidate. Predictions are
//! written once; threshold and policy sweeps consume the saved probabilities.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::corpus::{AudioBundle, sha256_hex};
use crate::types::{
    Candidate, Language, PauseKind, PauseLabel, Profile, SAMPLE_RATE, SCHEMA_VERSION, Split,
};

/// Inference context shared by every adapter (Smart Turn's 8 s window).
pub const DEFAULT_CONTEXT_MS: u32 = 8_000;

/// Reporting budgets from the EOT research baseline; not a production delay.
pub const DEFAULT_BUDGETS_MS: [u32; 2] = [300, 600];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectorDescriptor {
    pub name: String,
    pub model: String,
    /// Lower-case hex SHA-256 of the pinned artifact, when one exists.
    pub model_sha256: Option<String>,
}

impl DetectorDescriptor {
    pub fn new(name: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            model: model.into(),
            model_sha256: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum DetectorError {
    #[error("detector failed: {0}")]
    Failed(String),
    #[error("detector returned an invalid probability: {0}")]
    InvalidProbability(f32),
}

/// Immutable causal PCM prefix seen by a detector.
#[derive(Debug, Clone, PartialEq)]
pub struct CausalAudio {
    pub start_sample: u64,
    pub end_sample: u64,
    pub samples: Vec<f32>,
    pub sha256: String,
}

impl CausalAudio {
    pub fn duration_samples(&self) -> usize {
        self.samples.len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DetectorPrediction {
    pub probability: f32,
    /// Simulated/recorded inference duration on the sample clock.
    pub inference_samples: u64,
}

/// Audio-native detector over a causal current-turn prefix.
pub trait EotDetector: Send {
    fn descriptor(&self) -> DetectorDescriptor;

    fn predict(&mut self, audio: &CausalAudio) -> Result<DetectorPrediction, DetectorError>;
}

impl<T: EotDetector + ?Sized> EotDetector for Box<T> {
    fn descriptor(&self) -> DetectorDescriptor {
        (**self).descriptor()
    }

    fn predict(&mut self, audio: &CausalAudio) -> Result<DetectorPrediction, DetectorError> {
        (**self).predict(audio)
    }
}

/// Deterministic detector for tests and for exercising the replay plumbing.
#[derive(Debug, Clone)]
pub enum ScriptStep {
    Score {
        probability: f32,
        inference_samples: u64,
    },
    Fail(String),
}

#[derive(Debug, Clone)]
pub struct ScriptedDetector {
    descriptor: DetectorDescriptor,
    steps: VecDeque<ScriptStep>,
}

impl ScriptedDetector {
    pub fn new(
        descriptor: DetectorDescriptor,
        steps: impl IntoIterator<Item = ScriptStep>,
    ) -> Self {
        Self {
            descriptor,
            steps: steps.into_iter().collect(),
        }
    }

    /// Convenience: one fixed probability and inference duration per call.
    pub fn constant(probability: f32, inference_samples: u64) -> Self {
        Self::new(
            DetectorDescriptor::new("scripted", "none"),
            [ScriptStep::Score {
                probability,
                inference_samples,
            }],
        )
    }

    pub fn remaining(&self) -> usize {
        self.steps.len()
    }
}

impl EotDetector for ScriptedDetector {
    fn descriptor(&self) -> DetectorDescriptor {
        self.descriptor.clone()
    }

    fn predict(&mut self, _audio: &CausalAudio) -> Result<DetectorPrediction, DetectorError> {
        match self.steps.pop_front() {
            Some(ScriptStep::Score {
                probability,
                inference_samples,
            }) => Ok(DetectorPrediction {
                probability,
                inference_samples,
            }),
            Some(ScriptStep::Fail(message)) => Err(DetectorError::Failed(message)),
            // Exhausted script = deterministic silence.
            None => Ok(DetectorPrediction {
                probability: 0.0,
                inference_samples: 0,
            }),
        }
    }
}

/// Replay parameters frozen in the run manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayConfig {
    /// Score cadence during a pause.
    pub cadence_ms: u32,
    /// Maximum causal audio context (Smart Turn: 8 s).
    pub context_ms: u32,
    /// Reporting latency budgets.
    pub budgets_ms: Vec<u32>,
}

impl Default for ReplayConfig {
    fn default() -> Self {
        Self {
            cadence_ms: 100,
            context_ms: DEFAULT_CONTEXT_MS,
            budgets_ms: DEFAULT_BUDGETS_MS.to_vec(),
        }
    }
}

impl ReplayConfig {
    fn cadence_samples(&self) -> u64 {
        (SAMPLE_RATE as u64 * self.cadence_ms.max(1) as u64 / 1_000).max(1)
    }

    fn context_samples(&self) -> usize {
        (SAMPLE_RATE as u64 * self.context_ms as u64 / 1_000) as usize
    }

    fn max_budget_samples(&self) -> u64 {
        self.budgets_ms.iter().copied().max().unwrap_or(600).max(1) as u64 * SAMPLE_RATE as u64
            / 1_000
    }
}

/// Build the one candidate schedule every adapter consumes unchanged.
///
/// Chunking is irrelevant: scores are derived from human sample offsets and
/// the configured cadence/budget, never from capture chunk boundaries.
pub fn candidate_schedule(bundle: &AudioBundle, config: &ReplayConfig) -> Vec<Candidate> {
    let cadence = config.cadence_samples();
    let max_budget = config.max_budget_samples();
    let duration = bundle.audio.len() as u64;
    let mut candidates = Vec::new();
    for turn in &bundle.labels.turns {
        for pause in &turn.pauses {
            let trigger = pause.effective_trigger_sample();
            let limit = pause
                .end_sample
                .min(pause.start_sample.saturating_add(max_budget))
                .min(duration);
            let mut score = trigger.min(limit.max(trigger));
            loop {
                if score > duration {
                    break;
                }
                candidates.push(Candidate {
                    candidate_id: format!(
                        "{}:{}:{}:{}",
                        bundle.meta.session_id, turn.turn_id, pause.pause_id, score
                    ),
                    session_id: bundle.meta.session_id.clone(),
                    turn_id: turn.turn_id.clone(),
                    pause_id: pause.pause_id.clone(),
                    split: bundle.meta.split,
                    language: bundle.meta.language,
                    profile: bundle.meta.profile,
                    microphone_condition: bundle.meta.microphone_condition.clone(),
                    kind: pause.kind,
                    label: pause.label,
                    turn_start_sample: turn.start_sample,
                    pause_start_sample: pause.start_sample,
                    pause_end_sample: pause.end_sample,
                    trigger_sample: trigger,
                    score_sample: score,
                });
                if score >= limit {
                    break;
                }
                let next = score.saturating_add(cadence);
                if next <= score || next > limit {
                    break;
                }
                score = next;
            }
        }
    }
    candidates
}

/// Slice exactly the current turn's causal audio, bounded by the 8 s context.
pub fn causal_turn_audio(
    bundle: &AudioBundle,
    candidate: &Candidate,
    context_samples: usize,
) -> CausalAudio {
    let end = candidate.score_sample.min(bundle.audio.len() as u64);
    let floor = candidate
        .turn_start_sample
        .max(end.saturating_sub(context_samples as u64));
    let start = floor.min(end);
    let samples = bundle.audio[start as usize..end as usize].to_vec();
    let hash = sha256_hex(
        &samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect::<Vec<_>>(),
    );
    CausalAudio {
        start_sample: start,
        end_sample: end,
        samples,
        sha256: hash,
    }
}

/// One saved raw prediction (before any threshold).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RawPrediction {
    pub candidate: Candidate,
    pub detector: DetectorDescriptor,
    pub probability: Option<f32>,
    /// Sample at which inference completed (score + inference duration).
    pub completed_at_sample: u64,
    /// Speech resumed (or a newer decision superseded this one) first.
    pub stale: bool,
    pub superseded: bool,
    pub dropped: bool,
    pub error: Option<String>,
    pub audio_start_sample: u64,
    pub audio_end_sample: u64,
    pub audio_sha256: String,
}

/// Frozen replay artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplayReport {
    pub schema_version: u32,
    pub config: ReplayConfig,
    pub detector: DetectorDescriptor,
    pub predictions: Vec<RawPrediction>,
}

impl ReplayReport {
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("replay report serializes")
    }
}

/// Replay every candidate once through `detector`.
pub fn replay<D: EotDetector>(
    bundle: &AudioBundle,
    config: &ReplayConfig,
    detector: &mut D,
) -> ReplayReport {
    let descriptor = detector.descriptor();
    let schedule = candidate_schedule(bundle, config);
    let context = config.context_samples();
    let mut predictions = Vec::with_capacity(schedule.len());
    for candidate in schedule {
        let audio = causal_turn_audio(bundle, &candidate, context);
        let (probability, inference_samples, error) = match detector.predict(&audio) {
            Ok(prediction) => {
                if !prediction.probability.is_finite()
                    || !(0.0..=1.0).contains(&prediction.probability)
                {
                    (
                        None,
                        0,
                        Some(format!(
                            "detector returned an invalid probability: {}",
                            prediction.probability
                        )),
                    )
                } else {
                    (
                        Some(prediction.probability),
                        prediction.inference_samples,
                        None,
                    )
                }
            }
            Err(error) => (None, 0, Some(error.to_string())),
        };
        predictions.push(RawPrediction {
            completed_at_sample: candidate.score_sample.saturating_add(inference_samples),
            audio_start_sample: audio.start_sample,
            audio_end_sample: audio.end_sample,
            audio_sha256: audio.sha256,
            candidate,
            detector: descriptor.clone(),
            probability,
            stale: false,
            superseded: false,
            dropped: probability.is_none(),
            error,
        });
    }
    mark_stale(&mut predictions);
    ReplayReport {
        schema_version: SCHEMA_VERSION,
        config: config.clone(),
        detector: descriptor,
        predictions,
    }
}

fn mark_stale(predictions: &mut [RawPrediction]) {
    for index in 0..predictions.len() {
        if predictions[index].dropped {
            continue;
        }
        let current = &predictions[index];
        let same_pause = |other: &RawPrediction| {
            other.candidate.session_id == current.candidate.session_id
                && other.candidate.turn_id == current.candidate.turn_id
                && other.candidate.pause_id == current.candidate.pause_id
        };
        let current_completed = current.completed_at_sample;
        let current_score = current.candidate.score_sample;
        let is_hold = current.candidate.label == PauseLabel::Hold;
        let pause_end = current.candidate.pause_end_sample;
        let superseded = predictions.iter().enumerate().any(|(other_index, other)| {
            other_index > index
                && same_pause(other)
                && other.candidate.score_sample < current_completed
        });
        let resumed = is_hold && current_completed > pause_end;
        let stale = superseded || resumed;
        // A prediction that completed before a later score was even due is not
        // superseded by that later decision.
        let superseded = superseded && current_score < current_completed;
        predictions[index].superseded = superseded;
        predictions[index].stale = stale;
    }
}

/// Stratification labels are copied into metrics from the candidate.
pub fn candidate_stratum(candidate: &Candidate) -> (Language, Profile, PauseKind, &str, &str) {
    (
        candidate.language,
        candidate.profile,
        candidate.kind,
        &candidate.microphone_condition,
        candidate.split.as_str(),
    )
}

/// Test/CLI helper: build a session with only the fields needed by a schedule.
#[allow(clippy::too_many_arguments)]
pub fn synthetic_candidate(
    session_id: &str,
    turn_id: &str,
    pause_id: &str,
    split: Split,
    language: Language,
    profile: Profile,
    kind: PauseKind,
    label: PauseLabel,
    turn_start: u64,
    pause_start: u64,
    pause_end: u64,
    score: u64,
) -> Candidate {
    Candidate {
        candidate_id: format!("{session_id}:{turn_id}:{pause_id}:{score}"),
        session_id: session_id.to_string(),
        turn_id: turn_id.to_string(),
        pause_id: pause_id.to_string(),
        split,
        language,
        profile,
        microphone_condition: "headset".to_string(),
        kind,
        label,
        turn_start_sample: turn_start,
        pause_start_sample: pause_start,
        pause_end_sample: pause_end,
        trigger_sample: pause_start,
        score_sample: score,
    }
}
