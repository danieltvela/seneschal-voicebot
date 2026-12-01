//! Shared STT partial/telemetry types (issue #28).
//!
//! These types are deliberately diagnostics-only. They let Control/UI clients
//! identify the segment and revision of every live partial and inspect how a
//! segment's hypotheses changed before the authoritative final. They never
//! carry an accepted user turn and must not be fed to the LLM.

use serde::{Deserialize, Serialize};

/// One live partial hypothesis emitted by a streaming STT transport.
///
/// `revision` is 1-based and increases for every *emitted* partial within the
/// transport. `text` is the complete current accumulated hypothesis, not just
/// the latest delta. `legacy_delta` is diagnostic metadata: it is `true` only
/// when the producer had to append a suffix because the upstream server did
/// not supply a complete snapshot (older Nemotron images), which means
/// earlier-text rewrites cannot be reconstructed faithfully.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartialTranscript {
    pub segment_seq: u64,
    pub revision: u64,
    pub text: String,
    #[serde(default)]
    pub legacy_delta: bool,
}

/// Diagnostics-only summary of one transport segment's partial hypotheses.
///
/// All text distances are Unicode scalar-value counts (`chars()`), never UTF-8
/// bytes or tokens. Comparisons are exact: case, punctuation and whitespace
/// changes are revisions. Optional fields are absent when the segment had no
/// partial to measure against.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PartialShadowReport {
    pub segment_seq: u64,
    /// Highest revision accepted for the segment (0 when there were none).
    pub last_revision: u64,
    /// Number of accepted partials, including duplicates.
    pub partial_count: u64,
    /// Partials reconstructed without an upstream snapshot (degraded evidence).
    pub legacy_delta_count: u64,
    /// Acoustic/transport onset to the first accepted partial, provider-observed.
    #[serde(default)]
    pub first_partial_latency_ms: Option<u64>,
    /// Mean interval between accepted partial receipts (needs at least two).
    #[serde(default)]
    pub mean_partial_cadence_ms: Option<f64>,
    /// Maximum interval between accepted partial receipts.
    #[serde(default)]
    pub max_partial_cadence_ms: Option<u64>,
    /// Partial-to-partial text changes; the first partial is the baseline.
    pub changed_partial_count: u64,
    /// `changed_partial_count / seconds from first to last accepted partial`.
    #[serde(default)]
    pub revision_frequency_hz: Option<f64>,
    /// Maximum number of previously emitted trailing chars a revision replaced.
    pub max_revision_depth_chars: u64,
    /// Sum of running-prefix reductions across partial-to-partial revisions.
    pub total_changed_prefix_chars: u64,
    /// Last accepted partial to authoritative `.completed` receipt.
    #[serde(default)]
    pub last_partial_to_final_ms: Option<u64>,
    /// Whether the authoritative final text differs from the last partial.
    #[serde(default)]
    pub final_changed: Option<bool>,
    /// Last-partial-to-final revision depth in chars.
    #[serde(default)]
    pub final_revision_depth_chars: Option<u64>,
    /// Running-prefix chars invalidated by the authoritative final.
    #[serde(default)]
    pub final_changed_prefix_chars: Option<u64>,
}

impl PartialTranscript {
    pub fn new(segment_seq: u64, revision: u64, text: impl Into<String>) -> Self {
        Self {
            segment_seq,
            revision,
            text: text.into(),
            legacy_delta: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_transcript_roundtrips() {
        let partial = PartialTranscript {
            segment_seq: 4,
            revision: 2,
            text: "Hola, señor.".into(),
            legacy_delta: false,
        };
        let json = serde_json::to_string(&partial).unwrap();
        assert_eq!(
            json,
            r#"{"segment_seq":4,"revision":2,"text":"Hola, señor.","legacy_delta":false}"#
        );
        assert_eq!(
            serde_json::from_str::<PartialTranscript>(&json).unwrap(),
            partial
        );
    }

    #[test]
    fn partial_transcript_decodes_missing_legacy_flag_as_false() {
        let partial: PartialTranscript =
            serde_json::from_str(r#"{"segment_seq":1,"revision":1,"text":"hola"}"#).unwrap();
        assert!(!partial.legacy_delta);
    }

    #[test]
    fn shadow_report_roundtrips_with_optional_fields() {
        let report = PartialShadowReport {
            segment_seq: 4,
            last_revision: 2,
            partial_count: 2,
            legacy_delta_count: 0,
            first_partial_latency_ms: Some(100),
            mean_partial_cadence_ms: Some(150.0),
            max_partial_cadence_ms: Some(150),
            changed_partial_count: 1,
            revision_frequency_hz: Some(10.0),
            max_revision_depth_chars: 3,
            total_changed_prefix_chars: 2,
            last_partial_to_final_ms: Some(150),
            final_changed: Some(true),
            final_revision_depth_chars: Some(1),
            final_changed_prefix_chars: Some(0),
        };
        let json = serde_json::to_string(&report).unwrap();
        assert_eq!(
            serde_json::from_str::<PartialShadowReport>(&json).unwrap(),
            report
        );
    }

    #[test]
    fn shadow_report_decodes_final_only_segment() {
        let report: PartialShadowReport = serde_json::from_str(
            r#"{"segment_seq":1,"last_revision":0,"partial_count":0,"legacy_delta_count":0,"changed_partial_count":0,"max_revision_depth_chars":0,"total_changed_prefix_chars":0}"#,
        )
        .unwrap();
        assert_eq!(report.segment_seq, 1);
        assert_eq!(report.partial_count, 0);
        assert_eq!(report.first_partial_latency_ms, None);
        assert_eq!(report.final_changed, None);
    }
}
