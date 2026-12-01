mod common;

use std::path::Path;

use common::*;
use seneschal_eot::baseline::{
    FixedSilenceReference, ProductionOutcome, production_final_for_candidate, production_outcome,
};
use seneschal_eot::corpus::{AudioBundle, load_bundle};
use seneschal_eot::replay::{
    DetectorDescriptor, ReplayConfig, ScriptStep, ScriptedDetector, candidate_schedule,
    causal_turn_audio, replay, synthetic_candidate,
};
use seneschal_eot::types::{
    Labels, Language, PauseKind, PauseLabel, Profile, SAMPLE_RATE, Split, TraceEvent,
};

fn bundle(dir: &Path) -> AudioBundle {
    write_bundle(
        dir,
        "s1",
        Split::Calibration,
        Language::Es,
        Profile::Command,
        "headset",
        &basic_labels("s1"),
        &basic_traces(),
    );
    load_bundle(dir, "s1").unwrap()
}

fn descriptor() -> DetectorDescriptor {
    DetectorDescriptor::new("scripted", "none")
}

#[test]
fn repeated_runs_produce_byte_identical_prediction_json() {
    let dir = tempfile::TempDir::new().unwrap();
    let bundle = bundle(dir.path());
    let config = ReplayConfig::default();
    let mut first = ScriptedDetector::new(
        descriptor(),
        (0..50).map(|index| ScriptStep::Score {
            probability: index as f32 / 50.0,
            inference_samples: 160,
        }),
    );
    let mut second = ScriptedDetector::new(
        descriptor(),
        (0..50).map(|index| ScriptStep::Score {
            probability: index as f32 / 50.0,
            inference_samples: 160,
        }),
    );
    let a = replay(&bundle, &config, &mut first).to_json();
    let b = replay(&bundle, &config, &mut second).to_json();
    assert_eq!(a, b);
}

#[test]
fn every_adapter_sees_the_same_candidates_and_pcm_bytes() {
    let dir = tempfile::TempDir::new().unwrap();
    let bundle = bundle(dir.path());
    let config = ReplayConfig::default();
    let mut quiet = ScriptedDetector::constant(0.0, 0);
    let mut loud = ScriptedDetector::constant(1.0, 5_000);
    let quiet = replay(&bundle, &config, &mut quiet);
    let loud = replay(&bundle, &config, &mut loud);
    assert_eq!(quiet.predictions.len(), loud.predictions.len());
    assert!(!quiet.predictions.is_empty());
    for (a, b) in quiet.predictions.iter().zip(&loud.predictions) {
        assert_eq!(a.candidate, b.candidate);
        assert_eq!(a.audio_start_sample, b.audio_start_sample);
        assert_eq!(a.audio_end_sample, b.audio_end_sample);
        assert_eq!(a.audio_sha256, b.audio_sha256);
    }
}

#[test]
fn chunking_never_changes_candidate_sample_offsets() {
    let labels = basic_labels("s1");
    let config = ReplayConfig::default();
    // Build two in-memory bundles with identical labels but different audio.
    let make = |audio: Vec<f32>| AudioBundle {
        meta: session_meta("s1"),
        labels: labels.clone(),
        traces: basic_traces(),
        audio,
    };
    let coarse = make(vec![0.1; 16_000]);
    let irregular: Vec<f32> = (0..16_000)
        .map(|index| (index % 13) as f32 / 13.0)
        .collect();
    let fine = make(irregular);
    let schedule = candidate_schedule(&coarse, &config);
    assert_eq!(schedule, candidate_schedule(&fine, &config));
    let offsets: Vec<u64> = schedule.iter().map(|c| c.score_sample).collect();
    assert_eq!(offsets.first(), Some(&4_000));
    assert!(offsets.contains(&5_600));
}

#[test]
fn fixed_silence_closes_at_the_exact_sample_and_never_on_short_pauses() {
    let reference = FixedSilenceReference::new(300);
    let hold = synthetic_candidate(
        "s1",
        "t1",
        "h",
        Split::Calibration,
        Language::Es,
        Profile::Command,
        PauseKind::Comma,
        PauseLabel::Hold,
        0,
        4_000,
        4_500,
        4_100,
    );
    assert_eq!(reference.close_sample(&hold), 4_000 + 4_800);
    assert!(!reference.closes(&hold), "a 500 ms pause cannot close");
    assert!(!reference.false_cut(&hold));

    let long = synthetic_candidate(
        "s1",
        "t1",
        "h2",
        Split::Calibration,
        Language::Es,
        Profile::Command,
        PauseKind::Thinking,
        PauseLabel::Hold,
        0,
        4_000,
        9_000,
        4_100,
    );
    assert!(reference.closes(&long));
    assert!(reference.false_cut(&long));
}

#[test]
fn production_final_joins_the_matching_hold_pause() {
    let traces = vec![
        TraceEvent::SpeechStart {
            sample: 0,
            segment_seq: 7,
        },
        TraceEvent::Final {
            sample: 5_500,
            segment_seq: 7,
            receipt_sample: 5_600,
            receipt_ms: Some(900.0),
            audio_processed: Some(5.5),
            non_empty: true,
            stale: false,
            active: true,
        },
    ];
    let hold = synthetic_candidate(
        "s1",
        "t1",
        "h",
        Split::Calibration,
        Language::Es,
        Profile::Command,
        PauseKind::Thinking,
        PauseLabel::Hold,
        0,
        4_000,
        8_000,
        4_100,
    );
    let final_ = production_final_for_candidate(&hold, &traces).unwrap();
    assert_eq!(final_.sample, 5_500);
    assert_eq!(
        production_outcome(&hold, &traces),
        ProductionOutcome::FalseCut
    );

    let stale = vec![TraceEvent::Final {
        sample: 5_500,
        segment_seq: 7,
        receipt_sample: 5_600,
        receipt_ms: None,
        audio_processed: None,
        non_empty: true,
        stale: true,
        active: true,
    }];
    assert_eq!(
        production_outcome(&hold, &stale),
        ProductionOutcome::FilteredFinal
    );
}

#[test]
fn resumed_speech_marks_late_inference_stale() {
    let dir = tempfile::TempDir::new().unwrap();
    let bundle = bundle(dir.path());
    let config = ReplayConfig::default();
    // 10,000 samples = 625 ms of inference: candidates late in the 3 s hold
    // pause cannot complete before speech resumes.
    let mut detector = ScriptedDetector::constant(0.9, 10_000);
    let report = replay(&bundle, &config, &mut detector);
    assert!(
        report.predictions.iter().any(|prediction| prediction.stale),
        "a hold prediction finishing after resume must be stale"
    );
    assert!(
        report
            .predictions
            .iter()
            .filter(|prediction| prediction.candidate.label == PauseLabel::Hold)
            .all(|prediction| !prediction.superseded || prediction.stale)
    );
}

#[test]
fn causal_audio_is_bounded_and_never_crosses_the_turn_start() {
    let labels: Labels = labels(
        "s1",
        vec![
            turn(
                "t1",
                0,
                8_000,
                12_000,
                vec![
                    pause("h", 4_000, 7_000, PauseKind::Comma, PauseLabel::Hold, None),
                    pause(
                        "e",
                        8_000,
                        12_000,
                        PauseKind::TurnEnd,
                        PauseLabel::Eot,
                        None,
                    ),
                ],
            ),
            turn(
                "t2",
                20_000,
                28_000,
                40_000,
                vec![pause(
                    "e2",
                    28_000,
                    40_000,
                    PauseKind::TurnEnd,
                    PauseLabel::Eot,
                    None,
                )],
            ),
        ],
    );
    let bundle = AudioBundle {
        meta: session_meta("s1"),
        labels,
        traces: Vec::new(),
        audio: vec![0.1; 40_000],
    };
    let config = ReplayConfig::default();
    let schedule = candidate_schedule(&bundle, &config);
    let second_turn: Vec<_> = schedule
        .iter()
        .filter(|candidate| candidate.turn_id == "t2")
        .collect();
    assert!(!second_turn.is_empty());
    for candidate in second_turn {
        let audio = causal_turn_audio(&bundle, candidate, SAMPLE_RATE as usize * 8);
        assert!(audio.start_sample >= 20_000, "no previous-turn samples");
        assert!(audio.end_sample <= candidate.score_sample);
        assert_eq!(
            audio.samples.len(),
            (audio.end_sample - audio.start_sample) as usize
        );
        assert!(audio.samples.len() <= 8 * SAMPLE_RATE as usize);
    }
}

#[test]
fn long_monologue_is_truncated_to_the_last_eight_seconds() {
    let bundle = AudioBundle {
        meta: session_meta("s1"),
        labels: basic_labels("s1"),
        traces: basic_traces(),
        audio: vec![0.2; 200_000],
    };
    let candidate = synthetic_candidate(
        "s1",
        "t1",
        "e",
        Split::Calibration,
        Language::Es,
        Profile::Command,
        PauseKind::TurnEnd,
        PauseLabel::Eot,
        0,
        190_000,
        200_000,
        195_000,
    );
    let audio = causal_turn_audio(&bundle, &candidate, 8 * SAMPLE_RATE as usize);
    assert_eq!(audio.samples.len(), 8 * SAMPLE_RATE as usize);
    assert_eq!(audio.start_sample, 195_000 - 8 * SAMPLE_RATE as u64);
    assert_eq!(audio.end_sample, 195_000);
}

#[test]
fn detector_errors_are_explicit_dropped_predictions() {
    let dir = tempfile::TempDir::new().unwrap();
    let bundle = bundle(dir.path());
    let mut detector = ScriptedDetector::new(
        descriptor(),
        (0..100).map(|_| ScriptStep::Fail("model unavailable".to_string())),
    );
    let report = replay(&bundle, &ReplayConfig::default(), &mut detector);
    assert!(report.predictions.iter().all(|p| p.dropped));
    assert!(
        report
            .predictions
            .iter()
            .all(|p| p.error.as_deref() == Some("detector failed: model unavailable"))
    );
}

#[test]
fn out_of_range_probabilities_are_rejected() {
    let dir = tempfile::TempDir::new().unwrap();
    let bundle = bundle(dir.path());
    let mut detector = ScriptedDetector::new(
        descriptor(),
        [ScriptStep::Score {
            probability: 1.5,
            inference_samples: 0,
        }],
    );
    let report = replay(&bundle, &ReplayConfig::default(), &mut detector);
    assert!(report.predictions[0].dropped);
    assert!(
        report.predictions[0]
            .error
            .as_deref()
            .unwrap()
            .contains("invalid")
    );
}
