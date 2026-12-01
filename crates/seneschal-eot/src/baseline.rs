//! Two honestly named baselines.
//!
//! 1. The recorded production outcome is the authoritative comparison: actual
//!    `.completed` receipts joined to the same labelled pause spans.
//! 2. The deterministic fixed-silence reference closes after the configured
//!    `endpointing_ms`. It is *not* claimed to reproduce the Nemotron VAD.

use serde::{Deserialize, Serialize};

use crate::types::{Candidate, PauseLabel, SAMPLE_RATE, TraceEvent};

pub const FIXED_SILENCE_REFERENCE: &str = "fixed_silence_reference";
pub const RECORDED_PRODUCTION_BASELINE: &str = "recorded_production_nemotron";

/// Deterministic silence reference on the same sample clock as every adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixedSilenceReference {
    pub endpointing_ms: u32,
}

impl FixedSilenceReference {
    pub fn new(endpointing_ms: u32) -> Self {
        Self { endpointing_ms }
    }

    pub fn close_samples(self) -> u64 {
        SAMPLE_RATE as u64 * self.endpointing_ms as u64 / 1_000
    }

    /// Exact sample at which the fixed reference would close the turn.
    pub fn close_sample(self, candidate: &Candidate) -> u64 {
        candidate
            .pause_start_sample
            .saturating_add(self.close_samples())
    }

    /// The reference closes only if the pause really lasts that long. A hold
    /// pause that resumes earlier can never trigger it.
    pub fn closes(self, candidate: &Candidate) -> bool {
        let close = self.close_sample(candidate);
        close <= candidate.pause_end_sample
    }

    /// Whether the close is a false cut on a hold pause.
    pub fn false_cut(self, candidate: &Candidate) -> bool {
        candidate.label == PauseLabel::Hold && self.closes(candidate)
    }
}

/// A real server `.completed` mapped onto the sample timeline.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RecordedFinal {
    pub segment_seq: u64,
    /// `audio_processed` mapped onto the session timeline (end of spoken audio).
    pub sample: u64,
    /// Stream clock (samples fed) when the receipt arrived. Distinct from
    /// `sample`: this is what decision-time availability and ASR-final latency
    /// must use.
    pub receipt_sample: u64,
    /// Measured wall-clock receipt annotation, retained separately from
    /// `audio_processed`.
    pub receipt_ms: Option<f64>,
    pub non_empty: bool,
    pub stale: bool,
    pub active: bool,
}

impl RecordedFinal {
    /// A final that would have allowed a `TranscriptReady` for this transport.
    pub fn usable(self) -> bool {
        self.active && !self.stale && self.non_empty
    }

    /// Last spoken sample → `.completed` receipt latency on the sample clock.
    pub fn latency_samples(self, last_spoken_sample: u64) -> u64 {
        self.receipt_sample.saturating_sub(last_spoken_sample)
    }
}

/// Extract the recorded production finals from a trace file.
pub fn recorded_finals(traces: &[TraceEvent]) -> Vec<RecordedFinal> {
    traces
        .iter()
        .filter_map(|event| match *event {
            TraceEvent::Final {
                segment_seq,
                sample,
                receipt_sample,
                receipt_ms,
                non_empty,
                stale,
                active,
                ..
            } => Some(RecordedFinal {
                segment_seq,
                sample,
                receipt_sample,
                receipt_ms,
                non_empty,
                stale,
                active,
            }),
            _ => None,
        })
        .collect()
}

/// Join an actual final to a candidate pause.
///
/// For a hold pause the final must land before speech resumes; for an EOT pause
/// it may land anywhere up to the turn boundary. A stale/empty/inactive final
/// is returned too so callers can report it explicitly rather than as zero
/// error.
pub fn production_final_for_candidate(
    candidate: &Candidate,
    traces: &[TraceEvent],
) -> Option<RecordedFinal> {
    let finals = recorded_finals(traces);
    let upper = candidate.pause_end_sample;
    finals.into_iter().rfind(|final_| {
        // Prefer the latest final whose transport belongs to this turn.
        final_.segment_seq != 0
            && final_.sample >= candidate.pause_start_sample
            && final_.sample <= upper
    })
}

/// Why a recorded-production pause was or was not a false cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProductionOutcome {
    /// The server finalized during a hold pause.
    FalseCut,
    /// No usable final in the pause.
    NoFinal,
    /// A final arrived but was stale/empty/inactive.
    FilteredFinal,
}

pub fn production_outcome(candidate: &Candidate, traces: &[TraceEvent]) -> ProductionOutcome {
    if candidate.label != PauseLabel::Hold {
        return ProductionOutcome::NoFinal;
    }
    match production_final_for_candidate(candidate, traces) {
        Some(final_) if final_.usable() => ProductionOutcome::FalseCut,
        Some(_) => ProductionOutcome::FilteredFinal,
        None => ProductionOutcome::NoFinal,
    }
}
