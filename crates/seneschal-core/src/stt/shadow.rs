//! Shadow telemetry for live STT partials (issue #28).
//!
//! The tracker is a pure, bounded accumulator owned by the Nemotron transport.
//! It is fed at actual delta/`.completed` receipt with an injected `Instant`, so
//! tests can script latency/cadence without sleeping and a lagging Control
//! subscriber can never distort the measurements.
//!
//! There is deliberately no `stable_prefix` contract here: the running common
//! prefix is an *observation* of how earlier text survived later hypotheses,
//! never an immutable promise.

use std::time::Duration;

use seneschal_common::PartialShadowReport;
use tokio::time::Instant;

use super::PartialTranscript;
use super::SpeechEvent;

/// Longest common prefix length in Unicode scalar values (`chars()`).
pub fn common_prefix_chars(a: &str, b: &str) -> usize {
    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count()
}

/// Bounded per-transport shadow metrics accumulator.
#[derive(Debug, Default)]
pub struct PartialShadowTracker {
    segment_seq: u64,
    onset: Option<Instant>,
    previous_text: Option<String>,
    /// Length of the prefix that has survived every snapshot so far.
    running_prefix_len: Option<usize>,
    first_partial_at: Option<Instant>,
    last_partial_at: Option<Instant>,
    cadence_sum_ms: u128,
    cadence_count: u64,
    max_cadence_ms: u64,
    partial_count: u64,
    last_revision: u64,
    legacy_delta_count: u64,
    changed_partial_count: u64,
    max_revision_depth_chars: u64,
    total_changed_prefix_chars: u64,
    finalized: bool,
}

impl PartialShadowTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start (or reset) the tracker for a transport segment.
    ///
    /// `onset` is the acoustic onset that ultimately feeds this transport. A
    /// resumed onset keeps its original timestamp across promotion so the wait
    /// for the old final is included in `first_partial_latency_ms`.
    pub fn start(&mut self, segment_seq: u64, onset: Instant) {
        *self = Self {
            segment_seq,
            onset: Some(onset),
            ..Self::default()
        };
    }

    /// Drop all state (final/close/recovery; the next transport starts clean).
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn is_finalized(&self) -> bool {
        self.finalized
    }

    /// Observe one accepted partial at actual receipt time.
    ///
    /// Revisions are transport-owned by the caller. After finalization the
    /// tracker ignores late observations so a post-final delta cannot alter a
    /// report that was already emitted.
    pub fn observe_partial(&mut self, revision: u64, text: &str, legacy_delta: bool, now: Instant) {
        if self.finalized {
            return;
        }
        self.partial_count = self.partial_count.saturating_add(1);
        self.last_revision = revision;
        if legacy_delta {
            self.legacy_delta_count = self.legacy_delta_count.saturating_add(1);
        }

        self.first_partial_at.get_or_insert(now);
        if let Some(last) = self.last_partial_at {
            let interval_ms = now.saturating_duration_since(last).as_millis() as u64;
            self.cadence_sum_ms = self.cadence_sum_ms.saturating_add(interval_ms as u128);
            self.cadence_count = self.cadence_count.saturating_add(1);
            self.max_cadence_ms = self.max_cadence_ms.max(interval_ms);
        }

        match &self.previous_text {
            None => {
                // The first hypothesis is trivially its own common prefix.
                self.running_prefix_len = Some(text.chars().count());
            }
            Some(previous) if previous != text => {
                let lcp = common_prefix_chars(previous, text);
                let depth = previous.chars().count().saturating_sub(lcp) as u64;
                self.changed_partial_count = self.changed_partial_count.saturating_add(1);
                self.max_revision_depth_chars = self.max_revision_depth_chars.max(depth);
                if let Some(running) = self.running_prefix_len {
                    let next_running = running.min(lcp);
                    self.total_changed_prefix_chars = self
                        .total_changed_prefix_chars
                        .saturating_add(running.saturating_sub(next_running) as u64);
                    self.running_prefix_len = Some(next_running);
                }
            }
            // Duplicate text advances cadence/count but is not a text revision.
            Some(_) => {}
        }

        self.previous_text = Some(text.to_string());
        self.last_partial_at = Some(now);
    }

    /// Finalize the segment at actual `.completed` receipt.
    pub fn finalize(&mut self, final_text: &str, now: Instant) -> PartialShadowReport {
        let first_latency = match (self.onset, self.first_partial_at) {
            (Some(onset), Some(first)) => Some(now_to_ms(first.saturating_duration_since(onset))),
            _ => None,
        };
        let mean_cadence = if self.cadence_count > 0 {
            Some(self.cadence_sum_ms as f64 / self.cadence_count as f64)
        } else {
            None
        };
        let max_cadence = (self.cadence_count > 0).then_some(self.max_cadence_ms);
        let revision_frequency = match (self.first_partial_at, self.last_partial_at) {
            (Some(first), Some(last)) => {
                let span = last.saturating_duration_since(first);
                (!span.is_zero()).then(|| self.changed_partial_count as f64 / span.as_secs_f64())
            }
            _ => None,
        };
        let last_to_final = self
            .last_partial_at
            .map(|last| now_to_ms(now.saturating_duration_since(last)));

        let mut final_changed = None;
        let mut final_depth = None;
        let mut final_changed_prefix = None;
        if let Some(previous) = &self.previous_text {
            let lcp = common_prefix_chars(previous, final_text);
            final_changed = Some(previous != final_text);
            final_depth = Some(previous.chars().count().saturating_sub(lcp) as u64);
            final_changed_prefix = self
                .running_prefix_len
                .map(|running| running.saturating_sub(running.min(lcp)) as u64);
        }

        self.finalized = true;
        PartialShadowReport {
            segment_seq: self.segment_seq,
            last_revision: self.last_revision,
            partial_count: self.partial_count,
            legacy_delta_count: self.legacy_delta_count,
            first_partial_latency_ms: first_latency,
            mean_partial_cadence_ms: mean_cadence,
            max_partial_cadence_ms: max_cadence,
            changed_partial_count: self.changed_partial_count,
            revision_frequency_hz: revision_frequency,
            max_revision_depth_chars: self.max_revision_depth_chars,
            total_changed_prefix_chars: self.total_changed_prefix_chars,
            last_partial_to_final_ms: last_to_final,
            final_changed,
            final_revision_depth_chars: final_depth,
            final_changed_prefix_chars: final_changed_prefix,
        }
    }
}

fn now_to_ms(duration: Duration) -> u64 {
    duration.as_millis() as u64
}

/// Pipeline-boundary stale filter for partial diagnostics (issue #28).
///
/// Holds only the active segment identity/revision and a finalized marker. It
/// is *not* a second copy of the metrics: timing is measured in the provider.
#[derive(Debug, Default)]
pub struct PartialDiagnosticGate {
    active_segment: u64,
    last_revision: u64,
    finalized: bool,
}

impl PartialDiagnosticGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// A new `SpeechStart` resets the accepted identity for the new segment.
    pub fn on_start(&mut self, segment_seq: u64) {
        self.active_segment = segment_seq;
        self.last_revision = 0;
        self.finalized = false;
    }

    /// Accept only strictly newer revisions of the active, not-yet-finalized
    /// segment. Stale/duplicate/post-final partials are rejected.
    pub fn accept_partial(&mut self, partial: &PartialTranscript) -> bool {
        if self.finalized
            || self.active_segment == 0
            || partial.segment_seq != self.active_segment
            || partial.revision == 0
            || partial.revision <= self.last_revision
        {
            return false;
        }
        self.last_revision = partial.revision;
        true
    }

    /// Reports are diagnostics for the active segment only.
    pub fn accept_report(&self, report: &PartialShadowReport) -> bool {
        !self.finalized && self.active_segment != 0 && report.segment_seq == self.active_segment
    }

    /// Mark the active segment final: later partials/reports must not publish.
    pub fn on_final(&mut self, segment_seq: u64) {
        if segment_seq == self.active_segment {
            self.finalized = true;
        }
    }

    /// Handle a shadow/report event at the pipeline boundary.
    pub fn accept_shadow(&self, report: &PartialShadowReport) -> bool {
        self.accept_report(report)
    }
}

/// Convenience constructor used by producers.
pub fn speech_partial(
    segment_seq: u64,
    revision: u64,
    text: impl Into<String>,
    legacy_delta: bool,
) -> SpeechEvent {
    SpeechEvent::Speech(PartialTranscript {
        segment_seq,
        revision,
        text: text.into(),
        legacy_delta,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn shadow_times_are_computed_from_injected_clock() {
        let t0 = Instant::now();
        let mut tracker = PartialShadowTracker::new();
        tracker.start(1, t0);
        tracker.observe_partial(1, "hola", false, at(t0, 100));
        tracker.observe_partial(2, "hola que", false, at(t0, 250));
        let report = tracker.finalize("hola que.", at(t0, 400));

        assert_eq!(report.segment_seq, 1);
        assert_eq!(report.last_revision, 2);
        assert_eq!(report.partial_count, 2);
        assert_eq!(report.first_partial_latency_ms, Some(100));
        assert_eq!(report.mean_partial_cadence_ms, Some(150.0));
        assert_eq!(report.max_partial_cadence_ms, Some(150));
        assert_eq!(report.last_partial_to_final_ms, Some(150));
        assert_eq!(report.changed_partial_count, 1);
        // 1 change over the 150 ms first→last span.
        assert!((report.revision_frequency_hz.unwrap() - (1.0 / 0.15)).abs() < 1e-9);
    }

    #[test]
    fn shadow_counts_duplicates_but_not_as_text_revisions() {
        let t0 = Instant::now();
        let mut tracker = PartialShadowTracker::new();
        tracker.start(1, t0);
        tracker.observe_partial(1, "hola", false, at(t0, 100));
        tracker.observe_partial(2, "hola", false, at(t0, 250));
        let report = tracker.finalize("hola", at(t0, 400));

        assert_eq!(report.partial_count, 2);
        assert_eq!(report.last_revision, 2);
        assert_eq!(report.changed_partial_count, 0);
        assert_eq!(report.max_revision_depth_chars, 0);
        assert_eq!(report.total_changed_prefix_chars, 0);
        assert_eq!(report.mean_partial_cadence_ms, Some(150.0));
        assert_eq!(report.final_changed, Some(false));
    }

    #[test]
    fn shadow_measures_append_and_rewrite_depth() {
        let t0 = Instant::now();
        let mut tracker = PartialShadowTracker::new();
        tracker.start(1, t0);
        tracker.observe_partial(1, "hola", false, at(t0, 10));
        tracker.observe_partial(2, "hola que tal", false, at(t0, 20));
        assert_eq!(
            tracker.max_revision_depth_chars, 0,
            "an append invalidates nothing"
        );
        assert_eq!(tracker.total_changed_prefix_chars, 0);

        // "hola que tal" → "hola!" rewrites the last 8 chars, and the running
        // prefix (4, "hola") survives.
        tracker.observe_partial(3, "hola!", false, at(t0, 30));
        assert_eq!(tracker.max_revision_depth_chars, 8);
        assert_eq!(tracker.total_changed_prefix_chars, 0);

        // "hola!" → "Hola!" changes the first char: the running prefix drops
        // from 4 to 0.
        tracker.observe_partial(4, "Hola!", false, at(t0, 40));
        assert_eq!(tracker.total_changed_prefix_chars, 4);
        assert_eq!(tracker.max_revision_depth_chars, 8);
    }

    #[test]
    fn shadow_handles_punctuation_capitalization_and_unicode() {
        let t0 = Instant::now();
        let mut tracker = PartialShadowTracker::new();
        tracker.start(1, t0);
        tracker.observe_partial(1, "hola senor", false, at(t0, 10));
        tracker.observe_partial(2, "Hola, señor", false, at(t0, 20));
        tracker.observe_partial(3, "Hola, señor.", false, at(t0, 30));
        let report = tracker.finalize("Hola, señor!", at(t0, 40));

        assert_eq!(report.changed_partial_count, 2);
        // "hola senor" length is 10 chars; "Hola, señor" shares 0 → depth 10.
        assert_eq!(report.max_revision_depth_chars, 10);
        assert_eq!(report.total_changed_prefix_chars, 10);
        // The final only changes the trailing punctuation: depth 1, and the
        // (already empty) running prefix loses nothing.
        assert_eq!(report.final_revision_depth_chars, Some(1));
        assert_eq!(report.final_changed_prefix_chars, Some(0));
        assert_eq!(report.final_changed, Some(true));
    }

    #[test]
    fn shadow_final_change_is_separate_from_partial_revisions() {
        let t0 = Instant::now();
        let mut tracker = PartialShadowTracker::new();
        tracker.start(7, t0);
        tracker.observe_partial(1, "hola mundo", false, at(t0, 100));
        let report = tracker.finalize("Hola mundo.", at(t0, 250));

        assert_eq!(report.partial_count, 1);
        assert_eq!(report.changed_partial_count, 0);
        assert_eq!(report.last_partial_to_final_ms, Some(150));
        assert_eq!(report.final_changed, Some(true));
        // "hola mundo" vs "Hola mundo.": first char differs → depth 10.
        assert_eq!(report.final_revision_depth_chars, Some(10));
        assert_eq!(report.final_changed_prefix_chars, Some(10));
    }

    #[test]
    fn shadow_final_without_partials_has_no_baseline() {
        let t0 = Instant::now();
        let mut tracker = PartialShadowTracker::new();
        tracker.start(3, t0);
        let report = tracker.finalize("Directo.", at(t0, 400));

        assert_eq!(report.segment_seq, 3);
        assert_eq!(report.partial_count, 0);
        assert_eq!(report.last_revision, 0);
        assert_eq!(report.first_partial_latency_ms, None);
        assert_eq!(report.mean_partial_cadence_ms, None);
        assert_eq!(report.max_partial_cadence_ms, None);
        assert_eq!(report.revision_frequency_hz, None);
        assert_eq!(report.last_partial_to_final_ms, None);
        assert_eq!(report.final_changed, None);
        assert_eq!(report.final_revision_depth_chars, None);
        assert_eq!(report.final_changed_prefix_chars, None);
    }

    #[test]
    fn shadow_reset_starts_with_empty_prior_text() {
        let t0 = Instant::now();
        let mut tracker = PartialShadowTracker::new();
        tracker.start(1, t0);
        tracker.observe_partial(1, "viejo", false, at(t0, 10));
        let _ = tracker.finalize("viejo.", at(t0, 20));

        tracker.start(2, at(t0, 100));
        tracker.observe_partial(1, "nuevo", false, at(t0, 110));
        let report = tracker.finalize("nuevo", at(t0, 120));
        assert_eq!(report.segment_seq, 2);
        assert_eq!(report.changed_partial_count, 0);
        assert_eq!(report.max_revision_depth_chars, 0);
        assert_eq!(report.final_changed, Some(false));
    }

    #[test]
    fn shadow_ignores_post_final_observations() {
        let t0 = Instant::now();
        let mut tracker = PartialShadowTracker::new();
        tracker.start(1, t0);
        tracker.observe_partial(1, "uno", false, at(t0, 10));
        let report = tracker.finalize("uno.", at(t0, 20));
        let before = report.clone();
        tracker.observe_partial(2, "uno contaminado", false, at(t0, 30));
        let again = tracker.finalize("uno.", at(t0, 40));
        assert_eq!(again.partial_count, before.partial_count);
        assert_eq!(again.last_revision, before.last_revision);
    }

    #[test]
    fn diagnostic_gate_rejects_stale_and_post_final_events() {
        let mut gate = PartialDiagnosticGate::new();
        gate.on_start(2);
        assert!(gate.accept_partial(&PartialTranscript::new(2, 1, "hola")));
        assert!(
            !gate.accept_partial(&PartialTranscript::new(2, 1, "duplicado")),
            "duplicate revision must not republish"
        );
        assert!(
            !gate.accept_partial(&PartialTranscript::new(1, 3, "viejo")),
            "stale segment must not publish"
        );
        assert!(gate.accept_partial(&PartialTranscript::new(2, 2, "hola que")));
        gate.on_final(2);
        assert!(
            !gate.accept_partial(&PartialTranscript::new(2, 3, "tarde")),
            "post-final partial must not publish"
        );
        let report = PartialShadowReport {
            segment_seq: 2,
            ..Default::default()
        };
        assert!(!gate.accept_shadow(&report));
        gate.on_start(3);
        assert!(!gate.accept_shadow(&report), "old report for new segment");
        let report3 = PartialShadowReport {
            segment_seq: 3,
            ..Default::default()
        };
        assert!(gate.accept_shadow(&report3));
    }
}
