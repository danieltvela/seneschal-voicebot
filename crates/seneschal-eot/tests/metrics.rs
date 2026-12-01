mod common;

use common::*;
use seneschal_eot::corpus::AudioBundle;
use seneschal_eot::metrics::{
    CountRate, evaluate, percentile, recorded_production_summary, select_threshold, wilson_interval,
};
use seneschal_eot::replay::{
    DetectorDescriptor, RawPrediction, ReplayConfig, ReplayReport, synthetic_candidate,
};
use seneschal_eot::types::{
    Candidate, Language, PauseKind, PauseLabel, Profile, SCHEMA_VERSION, Split, TraceEvent,
};

fn descriptor() -> DetectorDescriptor {
    DetectorDescriptor::new("scripted", "none")
}

fn raw(candidate: Candidate, probability: f32, completed_at_ms: u64) -> RawPrediction {
    RawPrediction {
        audio_start_sample: candidate.turn_start_sample,
        audio_end_sample: candidate.score_sample,
        audio_sha256: "0".repeat(64),
        candidate,
        detector: descriptor(),
        probability: Some(probability),
        completed_at_sample: completed_at_ms * 16,
        stale: false,
        superseded: false,
        dropped: false,
        error: None,
    }
}

fn candidate(
    turn_id: &str,
    pause_id: &str,
    label: PauseLabel,
    start_ms: u64,
    end_ms: u64,
    score_ms: u64,
) -> Candidate {
    synthetic_candidate(
        "s1",
        turn_id,
        pause_id,
        Split::Calibration,
        Language::Es,
        Profile::Command,
        if label == PauseLabel::Eot {
            PauseKind::TurnEnd
        } else {
            PauseKind::Comma
        },
        label,
        0,
        start_ms * 16,
        end_ms * 16,
        score_ms * 16,
    )
}

fn bundle() -> AudioBundle {
    AudioBundle {
        meta: session_meta("s1"),
        labels: basic_labels("s1"),
        traces: vec![
            TraceEvent::Probe {
                sample: 1_100 * 16,
                segment_seq: 1,
                level: 0.1,
                below_end: true,
                holding: false,
            },
            TraceEvent::Probe {
                sample: 3_100 * 16,
                segment_seq: 1,
                level: 0.1,
                below_end: true,
                holding: false,
            },
            TraceEvent::Probe {
                sample: 5_100 * 16,
                segment_seq: 1,
                level: 0.1,
                below_end: true,
                holding: false,
            },
            TraceEvent::Probe {
                sample: 7_100 * 16,
                segment_seq: 1,
                level: 0.1,
                below_end: true,
                holding: false,
            },
            TraceEvent::Final {
                sample: 1_200 * 16,
                segment_seq: 1,
                receipt_sample: 1_250 * 16,
                receipt_ms: Some(1_000.0),
                audio_processed: Some(1.2),
                non_empty: true,
                stale: false,
                active: true,
            },
        ],
        audio: vec![0.1; 16_000],
    }
}

fn report(predictions: Vec<RawPrediction>) -> ReplayReport {
    ReplayReport {
        schema_version: SCHEMA_VERSION,
        config: ReplayConfig {
            cadence_ms: 100,
            context_ms: 8_000,
            budgets_ms: vec![300],
        },
        detector: descriptor(),
        predictions,
    }
}

#[test]
fn false_cut_and_potential_false_respond_denominators_are_explicit() {
    let bundle = bundle();
    let predictions = vec![
        raw(
            candidate("t1", "h1", PauseLabel::Hold, 1_000, 2_000, 1_300),
            0.9,
            1_300,
        ),
        raw(
            candidate("t2", "h2", PauseLabel::Hold, 3_000, 4_000, 3_300),
            0.1,
            3_300,
        ),
        raw(
            candidate("t3", "e1", PauseLabel::Eot, 5_000, 6_000, 5_300),
            0.9,
            5_300,
        ),
        raw(
            candidate("t4", "e2", PauseLabel::Eot, 7_000, 8_000, 7_300),
            0.1,
            7_300,
        ),
    ];
    let evaluation = evaluate(&[bundle], &report(predictions), 0.5);
    let point = &evaluation.points[0];
    assert_eq!(point.hold_pauses, 2);
    assert_eq!(point.eot_pauses, 2);
    assert_eq!(point.false_cut.successes, 1);
    assert_eq!(point.false_cut.total, 2);
    assert!((point.false_cut.rate - 0.5).abs() < 1e-9);
    let potential = point.potential_false_respond.unwrap();
    assert_eq!(potential.successes, 1);
    assert_eq!(potential.total, 1);
    assert_eq!(point.eot_latency_inference.count, 1);
    assert_eq!(point.eot_latency_inference.p50_ms, Some(300));
    assert_eq!(point.eot_latency_inference.p95_ms, Some(300));
    assert_eq!(point.eot_latency_inference.missing, 1);
    assert_eq!(point.actual_false_respond, None);
    assert_eq!(point.missed_triggers, 0);
    assert_eq!(point.asr_final_latency.count, 1);
    assert_eq!(point.asr_final_latency.missing, 3);
    assert_eq!(point.asr_final_latency.p50_ms, Some(250));
}

#[test]
fn recorded_production_summary_uses_the_receipt_clock() {
    let bundle = AudioBundle {
        meta: session_meta("s1"),
        labels: labels(
            "s1",
            vec![turn(
                "t1",
                0,
                1_000,
                2_000,
                vec![pause(
                    "h",
                    1_000,
                    2_000,
                    PauseKind::Comma,
                    PauseLabel::Hold,
                    Some(1_000),
                )],
            )],
        ),
        traces: vec![TraceEvent::Final {
            sample: 1_500,
            segment_seq: 1,
            receipt_sample: 1_800,
            receipt_ms: Some(120.0),
            audio_processed: Some(0.09375),
            non_empty: true,
            stale: false,
            active: true,
        }],
        audio: vec![0.1; 2_000],
    };
    let summary = recorded_production_summary(&[bundle]);
    assert_eq!(summary.hold_pauses, 1);
    assert_eq!(summary.false_cuts, 1);
    assert_eq!(summary.filtered_finals, 0);
    assert_eq!(summary.no_final, 0);
    // 1,800 receipt − 1,000 last spoken = 800 samples = 50 ms.
    assert_eq!(summary.asr_final_latency.count, 1);
    assert_eq!(summary.asr_final_latency.p50_ms, Some(50));
}

#[test]
fn potential_false_respond_requires_the_final_by_the_decision_time() {
    let template = bundle();
    let candidate = candidate("t1", "h1", PauseLabel::Hold, 1_000, 2_000, 1_050);
    let prediction = raw(candidate, 0.9, 1_100);

    let with_receipt = |receipt_ms: u64| {
        let mut traces = template.traces.clone();
        if let Some(TraceEvent::Final { receipt_sample, .. }) = traces
            .iter_mut()
            .find(|event| matches!(event, TraceEvent::Final { .. }))
        {
            *receipt_sample = receipt_ms * 16;
        }
        AudioBundle {
            traces,
            ..template.clone()
        }
    };

    // Decision at +100 ms, final receipt at +200 ms, budget 300 ms: the final
    // was not available when the decision was made.
    let late = with_receipt(1_200);
    let evaluation = evaluate(&[late], &report(vec![prediction.clone()]), 0.5);
    let point = &evaluation.points[0];
    assert_eq!(point.false_cut.successes, 1);
    assert_eq!(point.potential_false_respond.unwrap().successes, 0);

    // A final received at +50 ms was already available at decision time.
    let early = with_receipt(1_050);
    let evaluation = evaluate(&[early], &report(vec![prediction]), 0.5);
    let point = &evaluation.points[0];
    assert_eq!(point.potential_false_respond.unwrap().successes, 1);
}

#[test]
fn nearest_rank_percentiles_are_documented_and_hand_computed() {
    assert_eq!(percentile(&[], 50), None);
    assert_eq!(percentile(&[10], 95), Some(10));
    assert_eq!(percentile(&[10, 20, 30, 40], 50), Some(20));
    assert_eq!(percentile(&[10, 20, 30, 40], 95), Some(40));
    assert_eq!(percentile(&[10, 20, 30], 50), Some(20));
    assert_eq!(percentile(&[10, 20, 30], 95), Some(30));
}

#[test]
fn timeouts_and_missing_detections_are_not_zero_error() {
    let bundle = bundle();
    let predictions = vec![
        // Late inference: above threshold but never ready within 300 ms.
        raw(
            candidate("t1", "e1", PauseLabel::Eot, 5_000, 8_000, 5_300),
            0.9,
            9_000,
        ),
        // Never crosses the threshold.
        raw(
            candidate("t2", "e2", PauseLabel::Eot, 9_000, 12_000, 9_300),
            0.1,
            9_300,
        ),
    ];
    let evaluation = evaluate(&[bundle], &report(predictions), 0.5);
    let point = &evaluation.points[0];
    assert_eq!(point.timeouts, 1);
    assert_eq!(point.eot_latency_inference.missing, 2);
    assert_eq!(point.eot_latency_inference.count, 0);
    assert_eq!(point.eot_latency_inference.p50_ms, None);
}

#[test]
fn stratification_reports_every_axis_and_empty_strata_are_not_zero() {
    let bundle = bundle();
    let predictions = vec![
        raw(
            candidate("t1", "h1", PauseLabel::Hold, 1_000, 2_000, 1_300),
            0.9,
            1_300,
        ),
        raw(
            candidate("t2", "e1", PauseLabel::Eot, 3_000, 4_000, 3_300),
            0.9,
            3_300,
        ),
    ];
    let evaluation = evaluate(&[bundle], &report(predictions), 0.5);
    let point = &evaluation.points[0];
    for axis in ["language", "profile", "kind", "microphone", "duration"] {
        assert!(
            point.strata.iter().any(|stratum| stratum.axis == axis),
            "missing axis {axis}"
        );
    }
    let language = point
        .strata
        .iter()
        .find(|stratum| stratum.axis == "language" && stratum.key == "es")
        .unwrap();
    assert_eq!(language.false_cut.successes, 1);
    assert_eq!(language.false_cut.total, 1);
    assert_eq!(language.eot_latency.count, 1);

    // A stratum with no denominator reports a wide interval, never 0% error.
    let empty = CountRate::new(0, 0);
    assert_eq!(empty.rate, 0.0);
    assert_eq!(empty.wilson_low, 0.0);
    assert_eq!(empty.wilson_high, 1.0);
}

#[test]
fn wilson_interval_brackets_hand_computed_proportions() {
    let (low, high) = wilson_interval(1, 2);
    assert!(low > 0.09 && low < 0.10, "{low}");
    assert!(high > 0.90 && high < 0.91, "{high}");
    let (low, high) = wilson_interval(0, 10);
    assert_eq!(low, 0.0);
    assert!(high > 0.25 && high < 0.32, "{high}");
}

#[test]
fn threshold_selection_never_reads_the_test_split() {
    let mut calibration = candidate("t1", "h1", PauseLabel::Hold, 1_000, 2_000, 1_300);
    calibration.split = Split::Calibration;
    let mut held_out = candidate("t2", "h2", PauseLabel::Hold, 3_000, 4_000, 3_300);
    held_out.split = Split::Test;
    let predictions = vec![raw(calibration, 0.9, 1_300), raw(held_out, 0.0, 3_300)];
    let report = report(predictions);
    let choice = select_threshold(&[bundle()], &report, &[0.5], 300, 1.0).unwrap();
    assert_eq!(choice.threshold, 0.5);
    assert!(
        (choice.false_cut_rate - 1.0).abs() < 1e-9,
        "test-split prediction leaked into selection: {choice:?}"
    );
}
