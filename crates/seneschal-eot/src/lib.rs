//! End-of-turn (EOT) evidence pipeline.
//!
//! This crate is deliberately independent from the live pipeline. It owns the
//! versioned corpus contract, a sample-clocked replay harness, two explicitly
//! named baselines, metrics with fixed latency budgets, and the pure shadow
//! state used by the runtime observer.
//!
//! The crate never reads microphone devices, credentials or network services,
//! and none of its default tests load a model. Smart Turn inference is behind
//! the opt-in `smart-turn` feature and requires an explicitly supplied model
//! path and SHA-256.

pub mod baseline;
pub mod corpus;
pub mod golden;
pub mod metrics;
pub mod recorder;
pub mod replay;
pub mod shadow;
pub mod smart_turn;
pub mod trace;
pub mod types;

pub use corpus::{
    AudioBundle, CorpusError, LoadedCorpus, load_bundle, load_corpus, validate_corpus,
    write_synthetic_bundle,
};
pub use golden::{
    BARGE_IN_STOP_BUDGET_MS, BargeInCase, BargeInKind, BargeInSummary, ErrorRate, EvidenceStatus,
    GOLDEN_SCHEMA_VERSION, GoldenError, GoldenManifest, GoldenRecording, GoldenReport, Hypothesis,
    ModelBudget, QualityBudgets, TranscriptScore, build_golden_report, check_quality_budgets,
    load_optional_eot_corpus, normalize_transcript, render_golden_report, validate_golden,
};
pub use metrics::{
    BudgetMetrics, Evaluation, LatencyStats, RecordedProductionSummary, StratumMetrics,
    ThresholdChoice, evaluate, recorded_production_summary, select_threshold,
};
pub use recorder::{RecordedSession, RecordingError, WavRecorder};
pub use replay::{
    CausalAudio, DetectorDescriptor, DetectorError, DetectorPrediction, EotDetector, RawPrediction,
    ReplayConfig, ReplayReport, ScriptedDetector, candidate_schedule, causal_turn_audio, replay,
};
pub use shadow::{
    ProbeObservation, ShadowConfig, ShadowObservation, ShadowRuntime, ShadowRuntimeConfig,
    ShadowState,
};
pub use trace::{TraceError, TraceWriter};
pub use types::{
    Candidate, Consent, CorpusManifest, EffectiveConfig, Labels, Language, Pause, PauseKind,
    PauseLabel, Profile, SAMPLE_RATE, SCHEMA_VERSION, SessionMeta, Split, TraceEvent, Turn,
};
