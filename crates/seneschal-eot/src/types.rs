//! Versioned corpus, trace and candidate types.
//!
//! Sample offsets are integer, zero-based and end-exclusive at [`SAMPLE_RATE`].
//! They are the replay clock; wall-clock timestamps are annotations only.

use serde::{Deserialize, Serialize};

/// Schema version for every JSON artifact in the corpus bundle.
pub const SCHEMA_VERSION: u32 = 1;

/// Canonical corpus / replay sample rate.
pub const SAMPLE_RATE: u32 = 16_000;

/// Role of a recording session in the frozen evaluation split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    Calibration,
    Validation,
    Test,
}

impl Split {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Calibration => "calibration",
            Self::Validation => "validation",
            Self::Test => "test",
        }
    }
}

/// Language label for a session/turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    Es,
    En,
    Mixed,
}

impl Language {
    pub const ALL: [Self; 3] = [Self::Es, Self::En, Self::Mixed];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Es => "es",
            Self::En => "en",
            Self::Mixed => "mixed",
        }
    }
}

/// Conversation versus command profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Profile {
    Command,
    Conversation,
}

impl Profile {
    pub const ALL: [Self; 2] = [Self::Command, Self::Conversation];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::Conversation => "conversation",
        }
    }
}

/// Human label for a candidate silence span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseLabel {
    /// The user continues speaking after the pause.
    Hold,
    /// The pause is the end of the turn.
    Eot,
}

impl PauseLabel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hold => "hold",
            Self::Eot => "eot",
        }
    }
}

/// Acoustic/linguistic class of a pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseKind {
    Comma,
    Thinking,
    Filled,
    SelfCorrection,
    TurnEnd,
    Other,
}

impl PauseKind {
    pub const ALL: [Self; 6] = [
        Self::Comma,
        Self::Thinking,
        Self::Filled,
        Self::SelfCorrection,
        Self::TurnEnd,
        Self::Other,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Comma => "comma",
            Self::Thinking => "thinking",
            Self::Filled => "filled",
            Self::SelfCorrection => "self_correction",
            Self::TurnEnd => "turn_end",
            Self::Other => "other",
        }
    }
}

/// Consent provenance. Recording without a granted, documented consent is a
/// hard validation error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Consent {
    /// Must be `true` for any real recording.
    pub granted: bool,
    /// Pseudonymous participant/group identifier.
    pub participant_id: String,
    /// Human-readable consent basis (form revision, date, scope).
    pub basis: String,
}

/// Effective configuration captured with a session. Never contains secrets or
/// transcript text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectiveConfig {
    pub endpointing_ms: u32,
    pub hold_ms: u32,
    pub preroll_ms: u32,
    pub final_timeout_ms: u32,
    pub vad_probe_ms: u32,
    pub vad_start_threshold: f32,
    pub vad_end_threshold: f32,
    pub stt_language: String,
    pub stt_model: String,
    pub stt_provider: String,
}

impl Default for EffectiveConfig {
    fn default() -> Self {
        Self {
            endpointing_ms: 300,
            hold_ms: 800,
            preroll_ms: 300,
            final_timeout_ms: 2_500,
            vad_probe_ms: 200,
            vad_start_threshold: 0.65,
            vad_end_threshold: 0.45,
            stt_language: "auto".to_string(),
            stt_model: "nemotron-3.5".to_string(),
            stt_provider: "nemotron".to_string(),
        }
    }
}

/// Session-level metadata (`sessions/<session>.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub schema_version: u32,
    pub session_id: String,
    pub split: Split,
    pub language: Language,
    pub profile: Profile,
    pub microphone_condition: String,
    pub consent: Consent,
    /// SHA-256 of the immutable WAV file bytes (lowercase hex).
    pub wav_sha256: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub duration_samples: u64,
    /// A recording that was not finalized or dropped samples is invalid.
    pub finalized: bool,
    pub dropped_samples: u64,
    pub config: EffectiveConfig,
    pub app_revision: String,
    pub service_version: String,
}

/// Corpus manifest (`corpus.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CorpusManifest {
    pub schema_version: u32,
    /// Frozen corpus version, e.g. a date and revision.
    pub corpus_version: String,
    pub created_revision: String,
    /// Human-readable split policy; splits are by session/speaker group.
    pub split_policy: String,
    pub sessions: Vec<String>,
}

/// Human turn boundaries (`labels/<session>.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Labels {
    pub schema_version: u32,
    pub session_id: String,
    pub turns: Vec<Turn>,
}

/// One turn with every candidate pause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub turn_id: String,
    pub start_sample: u64,
    /// Last spoken sample before the turn closed.
    pub last_spoken_sample: u64,
    pub end_sample: u64,
    pub pauses: Vec<Pause>,
}

/// One silence span of at least 100 ms.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Pause {
    pub pause_id: String,
    /// First sample of the silence span (last spoken sample).
    pub start_sample: u64,
    /// First sample after the silence (resumed speech or turn end).
    pub end_sample: u64,
    pub kind: PauseKind,
    pub label: PauseLabel,
    /// First local below-end-threshold probe, when the live gate observed one.
    /// Kept separately from the human boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_sample: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

impl Pause {
    pub fn duration_samples(&self) -> u64 {
        self.end_sample.saturating_sub(self.start_sample)
    }

    pub fn duration_ms(&self) -> u64 {
        self.duration_samples() * 1_000 / SAMPLE_RATE as u64
    }

    /// Trigger used by replay. Falls back to the human boundary and is never
    /// allowed to precede it.
    pub fn effective_trigger_sample(&self) -> u64 {
        self.trigger_sample
            .unwrap_or(self.start_sample)
            .max(self.start_sample)
    }
}

/// One line of `traces/<session>.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TraceEvent {
    /// Local probe outcome. `sample` is the end-exclusive probe boundary.
    Probe {
        sample: u64,
        segment_seq: u64,
        level: f32,
        below_end: bool,
        holding: bool,
    },
    /// Acoustic `SpeechStart` emitted to the pipeline.
    SpeechStart { sample: u64, segment_seq: u64 },
    /// Server `.completed` receipt. `sample` maps `audio_processed` onto the
    /// session timeline. `receipt_sample` is the stream clock (samples fed)
    /// when the receipt arrived, so ASR-final latency and decision-time final
    /// availability use the same elapsed clock as replay. `receipt_ms` is a
    /// wall-clock annotation only.
    Final {
        sample: u64,
        segment_seq: u64,
        #[serde(default)]
        receipt_sample: u64,
        #[serde(default)]
        receipt_ms: Option<f64>,
        #[serde(default)]
        audio_processed: Option<f64>,
        non_empty: bool,
        stale: bool,
        active: bool,
    },
}

/// One causal decision point. The same candidate is consumed by every adapter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub candidate_id: String,
    pub session_id: String,
    pub turn_id: String,
    pub pause_id: String,
    pub split: Split,
    pub language: Language,
    pub profile: Profile,
    pub microphone_condition: String,
    pub kind: PauseKind,
    pub label: PauseLabel,
    pub turn_start_sample: u64,
    /// Pause boundary (last spoken sample).
    pub pause_start_sample: u64,
    /// First sample after the pause.
    pub pause_end_sample: u64,
    pub trigger_sample: u64,
    /// Decision/score timestamp on the sample clock.
    pub score_sample: u64,
}

impl Candidate {
    pub fn duration_ms(&self) -> u64 {
        self.pause_end_sample
            .saturating_sub(self.pause_start_sample)
            * 1_000
            / SAMPLE_RATE as u64
    }

    pub fn silence_ms(&self) -> u64 {
        self.score_sample.saturating_sub(self.pause_start_sample) * 1_000 / SAMPLE_RATE as u64
    }
}
