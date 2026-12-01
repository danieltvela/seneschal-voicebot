//! Fixed-budget metrics, latency percentiles, stratification and threshold
//! selection.
//!
//! Definitions are locked here and documented in `doc/eot-evaluation.md`:
//!
//! - **False cut**: a `hold` pause where a usable decision fires before speech
//!   resumes and within the reporting budget.
//! - **Potential false respond**: a false cut whose recorded final was active,
//!   non-stale and non-empty at decision time. No LLM/TTS call is made.
//! - **Decision latency**: last spoken sample to the decision timestamp;
//!   nearest-rank p50/p95, with missing/timeout counts published separately.
//!
//! Threshold selection only ever sees calibration/validation sessions. The
//! `test` split is reserved for the single held-out evaluation.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::baseline::{production_final_for_candidate, production_outcome, recorded_finals};
use crate::corpus::AudioBundle;
use crate::replay::{RawPrediction, ReplayReport};
use crate::types::{Candidate, PauseLabel, SAMPLE_RATE};

/// A proportion with a Wilson 95% interval.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CountRate {
    pub successes: u64,
    pub total: u64,
    pub rate: f64,
    pub wilson_low: f64,
    pub wilson_high: f64,
}

impl CountRate {
    pub fn new(successes: u64, total: u64) -> Self {
        let rate = if total == 0 {
            0.0
        } else {
            successes as f64 / total as f64
        };
        let (low, high) = wilson_interval(successes, total);
        Self {
            successes,
            total,
            rate,
            wilson_low: low,
            wilson_high: high,
        }
    }
}

/// Wilson score interval (`z = 1.96`). An empty denominator reports `(0, 1)`:
/// a stratum with no evidence is not zero error.
pub fn wilson_interval(successes: u64, total: u64) -> (f64, f64) {
    if total == 0 {
        return (0.0, 1.0);
    }
    let n = total as f64;
    let p = (successes as f64 / n).clamp(0.0, 1.0);
    let z = 1.96;
    let z2 = z * z;
    let denominator = 1.0 + z2 / n;
    let center = (p + z2 / (2.0 * n)) / denominator;
    let margin = z * ((p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt()) / denominator;
    ((center - margin).max(0.0), (center + margin).min(1.0))
}

/// Nearest-rank percentiles. `n=4`, p50 = the 2nd smallest value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencyStats {
    pub count: u64,
    pub missing: u64,
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
}

impl LatencyStats {
    pub fn from_samples(mut samples: Vec<u64>, missing: u64) -> Self {
        samples.sort_unstable();
        Self {
            count: samples.len() as u64,
            missing,
            p50_ms: percentile(&samples, 50),
            p95_ms: percentile(&samples, 95),
        }
    }
}

pub fn percentile(sorted: &[u64], p: u64) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let p = p.clamp(1, 100);
    let rank = ((p as f64 / 100.0) * sorted.len() as f64).ceil() as usize;
    Some(sorted[rank.saturating_sub(1).min(sorted.len() - 1)])
}

/// Per-stratum result. Empty/small denominators are reported, never treated as
/// zero error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StratumMetrics {
    pub axis: String,
    pub key: String,
    pub false_cut: CountRate,
    pub eot_latency: LatencyStats,
}

/// Metrics at one threshold and one latency budget.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetMetrics {
    pub threshold: f32,
    pub budget_ms: u32,
    pub hold_pauses: u64,
    pub eot_pauses: u64,
    pub false_cut: CountRate,
    /// `None` when no trace can establish final availability.
    pub potential_false_respond: Option<CountRate>,
    /// Never populated by this issue: actual activation belongs to #44.
    pub actual_false_respond: Option<CountRate>,
    pub eot_latency_inference: LatencyStats,
    pub eot_latency_score: LatencyStats,
    /// Last spoken sample → `.completed` receipt, kept separate from detector
    /// inference/policy latency. `missing` counts pauses with no usable final.
    pub asr_final_latency: LatencyStats,
    pub timeouts: u64,
    pub missed_triggers: u64,
    pub strata: Vec<StratumMetrics>,
}

/// Evaluation over every reporting budget at one threshold.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evaluation {
    pub threshold: f32,
    pub points: Vec<BudgetMetrics>,
}

/// Aggregated recorded-production baseline: what the current Nemotron
/// endpointing actually did on the labelled pauses, independent of any
/// detector threshold.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedProductionSummary {
    pub hold_pauses: u64,
    pub false_cuts: u64,
    pub filtered_finals: u64,
    pub no_final: u64,
    pub asr_final_latency: LatencyStats,
}

/// Summarize the authoritative `recorded_production_nemotron` baseline and the
/// last-spoken-sample → `.completed` receipt latency.
pub fn recorded_production_summary(bundles: &[AudioBundle]) -> RecordedProductionSummary {
    let mut summary = RecordedProductionSummary {
        hold_pauses: 0,
        false_cuts: 0,
        filtered_finals: 0,
        no_final: 0,
        asr_final_latency: LatencyStats {
            count: 0,
            missing: 0,
            p50_ms: None,
            p95_ms: None,
        },
    };
    let mut latencies = Vec::new();
    let mut missing = 0u64;
    for bundle in bundles {
        for turn in &bundle.labels.turns {
            for pause in &turn.pauses {
                let candidate = Candidate {
                    candidate_id: format!(
                        "{}:{}:{}",
                        bundle.meta.session_id, turn.turn_id, pause.pause_id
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
                    trigger_sample: pause.effective_trigger_sample(),
                    score_sample: pause.effective_trigger_sample(),
                };
                if pause.label == PauseLabel::Hold {
                    summary.hold_pauses += 1;
                    match production_outcome(&candidate, &bundle.traces) {
                        crate::baseline::ProductionOutcome::FalseCut => {
                            summary.false_cuts += 1;
                        }
                        crate::baseline::ProductionOutcome::FilteredFinal => {
                            summary.filtered_finals += 1;
                        }
                        crate::baseline::ProductionOutcome::NoFinal => {
                            summary.no_final += 1;
                        }
                    }
                }
                match production_final_for_candidate(&candidate, &bundle.traces) {
                    Some(final_) if final_.usable() => {
                        latencies.push(
                            final_.latency_samples(pause.start_sample) * 1_000 / SAMPLE_RATE as u64,
                        );
                    }
                    _ => missing += 1,
                }
            }
        }
    }
    summary.asr_final_latency = LatencyStats::from_samples(latencies, missing);
    summary
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThresholdChoice {
    pub threshold: f32,
    pub budget_ms: u32,
    pub false_cut_rate: f64,
    pub eot_p95_ms: Option<u64>,
}

impl ThresholdChoice {
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("threshold choice serializes")
    }
}

#[derive(Debug, Clone)]
struct PauseGroup<'a> {
    candidate: &'a Candidate,
    predictions: Vec<&'a RawPrediction>,
}

fn group_pauses(report: &ReplayReport) -> Vec<PauseGroup<'_>> {
    let mut groups: BTreeMap<(String, String, String), Vec<&RawPrediction>> = BTreeMap::new();
    for prediction in &report.predictions {
        let key = (
            prediction.candidate.session_id.clone(),
            prediction.candidate.turn_id.clone(),
            prediction.candidate.pause_id.clone(),
        );
        groups.entry(key).or_default().push(prediction);
    }
    groups
        .into_values()
        .map(|mut predictions| {
            predictions.sort_by_key(|prediction| prediction.candidate.score_sample);
            PauseGroup {
                candidate: &predictions[0].candidate,
                predictions,
            }
        })
        .collect()
}

/// A decision is a prediction at/above threshold whose inference completed by
/// the budget and which the policy would actually accept (not stale/superseded).
fn decision_within<'a>(
    group: &'a PauseGroup<'a>,
    threshold: f32,
    budget_samples: u64,
) -> Option<&'a RawPrediction> {
    let deadline = group
        .candidate
        .pause_start_sample
        .saturating_add(budget_samples);
    group
        .predictions
        .iter()
        .copied()
        .filter(|prediction| {
            !prediction.dropped
                && !prediction.stale
                && !prediction.superseded
                && prediction.probability.unwrap_or(0.0) >= threshold
                && prediction.completed_at_sample <= deadline
        })
        .min_by_key(|prediction| prediction.completed_at_sample)
}

/// Evaluate one threshold across every reporting budget.
pub fn evaluate(bundles: &[AudioBundle], report: &ReplayReport, threshold: f32) -> Evaluation {
    let bundles: BTreeMap<&str, &AudioBundle> = bundles
        .iter()
        .map(|bundle| (bundle.meta.session_id.as_str(), bundle))
        .collect();
    let groups = group_pauses(report);
    let points = report
        .config
        .budgets_ms
        .iter()
        .map(|budget_ms| {
            let budget_samples = *budget_ms as u64 * SAMPLE_RATE as u64 / 1_000;
            evaluate_budget(&bundles, &groups, threshold, *budget_ms, budget_samples)
        })
        .collect();
    Evaluation { threshold, points }
}

fn evaluate_budget(
    bundles: &BTreeMap<&str, &AudioBundle>,
    groups: &[PauseGroup<'_>],
    threshold: f32,
    budget_ms: u32,
    budget_samples: u64,
) -> BudgetMetrics {
    type StratumAccumulator = (u64, u64, Vec<u64>, u64);
    let mut hold = 0u64;
    let mut eot = 0u64;
    let mut false_cuts = 0u64;
    let mut potential = 0u64;
    let mut potential_known = false;
    let mut latency_inference = Vec::new();
    let mut latency_score = Vec::new();
    let mut asr_final_latency = Vec::new();
    let mut asr_final_missing = 0u64;
    let mut eot_missing = 0u64;
    let mut timeouts = 0u64;
    let mut missed_triggers = 0u64;
    let mut stratum: BTreeMap<(String, String), StratumAccumulator> = BTreeMap::new();

    for group in groups {
        let candidate = group.candidate;
        let decision = decision_within(group, threshold, budget_samples);
        let traces = bundles
            .get(candidate.session_id.as_str())
            .map(|bundle| bundle.traces.as_slice())
            .unwrap_or(&[]);
        let production_final = production_final_for_candidate(candidate, traces);
        let known_final = !recorded_finals(traces).is_empty();
        match production_final {
            Some(final_) if final_.usable() => {
                asr_final_latency.push(
                    final_.latency_samples(candidate.pause_start_sample) * 1_000
                        / SAMPLE_RATE as u64,
                );
            }
            _ => asr_final_missing += 1,
        }
        let has_recorded_trigger = traces.iter().any(|event| match event {
            crate::types::TraceEvent::Probe {
                sample, below_end, ..
            } => {
                *below_end
                    && *sample >= candidate.pause_start_sample
                    && *sample <= candidate.pause_end_sample
            }
            _ => false,
        });
        if !has_recorded_trigger {
            missed_triggers += 1;
        }

        let axes = [
            ("language", candidate.language.as_str().to_string()),
            ("profile", candidate.profile.as_str().to_string()),
            ("kind", candidate.kind.as_str().to_string()),
            ("microphone", candidate.microphone_condition.clone()),
            ("duration", duration_bucket(candidate).to_string()),
        ];

        match candidate.label {
            PauseLabel::Hold => {
                hold += 1;
                let cut = decision.filter(|prediction| {
                    prediction.completed_at_sample < candidate.pause_end_sample
                });
                let is_cut = cut.is_some();
                if let Some(prediction) = cut {
                    false_cuts += 1;
                    let final_available = production_final.is_some_and(|final_| {
                        final_.usable() && final_.receipt_sample <= prediction.completed_at_sample
                    });
                    potential_known |= known_final;
                    if known_final && final_available {
                        potential += 1;
                    }
                }
                for (axis, key) in axes {
                    let entry = stratum.entry((axis.to_string(), key)).or_default();
                    entry.0 += 1;
                    if is_cut {
                        entry.1 += 1;
                    }
                }
            }
            PauseLabel::Eot => {
                eot += 1;
                match decision {
                    Some(prediction) => {
                        let inference_ms = prediction
                            .completed_at_sample
                            .saturating_sub(candidate.pause_start_sample)
                            * 1_000
                            / SAMPLE_RATE as u64;
                        let score_ms = prediction
                            .candidate
                            .score_sample
                            .saturating_sub(candidate.pause_start_sample)
                            * 1_000
                            / SAMPLE_RATE as u64;
                        latency_inference.push(inference_ms);
                        latency_score.push(score_ms);
                        for (axis, key) in axes {
                            let entry = stratum.entry((axis.to_string(), key)).or_default();
                            entry.2.push(inference_ms);
                        }
                    }
                    None => {
                        let timed_out = group.predictions.iter().any(|prediction| {
                            !prediction.dropped
                                && prediction.probability.unwrap_or(0.0) >= threshold
                        });
                        if timed_out {
                            timeouts += 1;
                        } else {
                            eot_missing += 1;
                        }
                        for (axis, key) in axes {
                            let entry = stratum.entry((axis.to_string(), key)).or_default();
                            entry.3 += 1;
                        }
                    }
                }
            }
        }
    }

    let strata = stratum
        .into_iter()
        .map(|((axis, key), (denominator, cuts, latencies, missing))| {
            let mut latencies = latencies;
            latencies.sort_unstable();
            StratumMetrics {
                axis,
                key,
                false_cut: CountRate::new(cuts, denominator),
                eot_latency: LatencyStats {
                    count: latencies.len() as u64,
                    missing,
                    p50_ms: percentile(&latencies, 50),
                    p95_ms: percentile(&latencies, 95),
                },
            }
        })
        .collect();

    BudgetMetrics {
        threshold,
        budget_ms,
        hold_pauses: hold,
        eot_pauses: eot,
        false_cut: CountRate::new(false_cuts, hold),
        potential_false_respond: if potential_known {
            Some(CountRate::new(potential, false_cuts))
        } else {
            None
        },
        actual_false_respond: None,
        eot_latency_inference: LatencyStats::from_samples(
            latency_inference,
            eot_missing + timeouts,
        ),
        eot_latency_score: LatencyStats::from_samples(latency_score, eot_missing + timeouts),
        asr_final_latency: LatencyStats::from_samples(asr_final_latency, asr_final_missing),
        timeouts,
        missed_triggers,
        strata,
    }
}

fn duration_bucket(candidate: &Candidate) -> &'static str {
    match candidate.duration_ms() {
        0..=299 => "0-299ms",
        300..=599 => "300-599ms",
        600..=1199 => "600-1199ms",
        1200..=1999 => "1200-1999ms",
        _ => "2000ms+",
    }
}

/// Choose an operating point from calibration/validation data only.
///
/// Test-split predictions are excluded; callers evaluate the chosen point once
/// on the held-out sessions with [`evaluate`].
pub fn select_threshold(
    bundles: &[AudioBundle],
    report: &ReplayReport,
    thresholds: &[f32],
    budget_ms: u32,
    max_false_cut_rate: f64,
) -> Option<ThresholdChoice> {
    let mut best: Option<ThresholdChoice> = None;
    for &threshold in thresholds {
        let filtered = filter_split(report, false);
        let evaluation = evaluate(bundles, &filtered, threshold);
        let point = evaluation
            .points
            .iter()
            .find(|point| point.budget_ms == budget_ms)?;
        let choice = ThresholdChoice {
            threshold,
            budget_ms,
            false_cut_rate: point.false_cut.rate,
            eot_p95_ms: point.eot_latency_inference.p95_ms,
        };
        if point.false_cut.rate > max_false_cut_rate {
            continue;
        }
        let better = match &best {
            None => true,
            Some(current) => match (choice.eot_p95_ms, current.eot_p95_ms) {
                (Some(a), Some(b)) => a < b,
                (Some(_), None) => true,
                _ => false,
            },
        };
        if better {
            best = Some(choice);
        }
    }
    best
}

fn filter_split(report: &ReplayReport, include_test: bool) -> ReplayReport {
    let mut filtered = report.clone();
    filtered.predictions.retain(|prediction| {
        include_test || prediction.candidate.split != crate::types::Split::Test
    });
    filtered
}
