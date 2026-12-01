mod common;

use std::path::Path;

use common::*;
use seneschal_eot::corpus::{
    AudioBundle, load_bundle, load_corpus, read_wav, validate_bundle, validate_corpus,
    write_synthetic_bundle,
};
use seneschal_eot::replay::{ReplayConfig, ScriptedDetector, replay};
use seneschal_eot::types::{
    Labels, Language, PauseKind, PauseLabel, Profile, Split, TraceEvent, Turn,
};

fn write_dir() -> tempfile::TempDir {
    tempfile::TempDir::new().expect("tempdir")
}

fn bundle_from(dir: &Path, id: &str, labels: &Labels, traces: &[TraceEvent]) -> AudioBundle {
    write_bundle(
        dir,
        id,
        Split::Calibration,
        Language::Es,
        Profile::Command,
        "headset",
        labels,
        traces,
    );
    load_bundle(dir, id).expect("bundle loads")
}

fn manual_bundle(id: &str, labels: Labels) -> AudioBundle {
    AudioBundle {
        meta: session_meta(id),
        labels,
        traces: basic_traces(),
        audio: tone(16_000),
    }
}

#[test]
fn pcm16_mono16k_wav_round_trips_with_a_stable_hash() {
    let dir = write_dir();
    let bundle = bundle_from(dir.path(), "s1", &basic_labels("s1"), &basic_traces());
    assert_eq!(bundle.audio.len(), 16_000);
    let (audio, hash) = read_wav(&dir.path().join("sessions/s1.wav")).unwrap();
    assert_eq!(audio.len(), bundle.audio.len());
    assert_eq!(hash, bundle.meta.wav_sha256);
}

#[test]
fn hash_mismatch_is_rejected() {
    let dir = write_dir();
    let mut meta = write_bundle(
        dir.path(),
        "s1",
        Split::Calibration,
        Language::Es,
        Profile::Command,
        "headset",
        &basic_labels("s1"),
        &basic_traces(),
    );
    meta.wav_sha256 = "f".repeat(64);
    std::fs::write(
        dir.path().join("sessions/s1.json"),
        serde_json::to_vec_pretty(&meta).unwrap(),
    )
    .unwrap();
    let error = load_bundle(dir.path(), "s1").unwrap_err();
    assert!(error.to_string().contains("SHA-256"), "{error}");
}

#[test]
fn unfinalized_or_dropped_recording_is_rejected() {
    let dir = write_dir();
    let mut meta = write_bundle(
        dir.path(),
        "s1",
        Split::Calibration,
        Language::Es,
        Profile::Command,
        "headset",
        &basic_labels("s1"),
        &basic_traces(),
    );
    meta.finalized = false;
    meta.dropped_samples = 10;
    std::fs::write(
        dir.path().join("sessions/s1.json"),
        serde_json::to_vec_pretty(&meta).unwrap(),
    )
    .unwrap();
    let error = load_bundle(dir.path(), "s1").unwrap_err();
    assert!(error.to_string().contains("not finalized"), "{error}");
    assert!(error.to_string().contains("dropped"), "{error}");
}

#[test]
fn wrong_rate_channel_and_empty_audio_are_rejected() {
    let dir = write_dir();
    std::fs::create_dir_all(dir.path().join("sessions")).unwrap();
    for (name, channels, rate, samples) in [
        ("stereo", 2, 16_000u32, vec![0i16; 16]),
        ("rate", 1, 8_000, vec![0i16; 16]),
        ("empty", 1, 16_000, vec![]),
    ] {
        let path = dir.path().join("sessions").join(format!("{name}.wav"));
        let spec = hound::WavSpec {
            channels,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&path, spec).unwrap();
        for sample in samples {
            writer.write_sample(sample).unwrap();
        }
        writer.finalize().unwrap();
        let error = read_wav(&path).unwrap_err();
        assert!(
            error.to_string().contains("expected") || error.to_string().contains("empty"),
            "{name}: {error}"
        );
    }
}

#[test]
fn overlapping_out_of_order_and_out_of_bounds_intervals_are_rejected() {
    let bad_turns = [
        turn(
            "t1",
            0,
            8_000,
            16_000,
            vec![
                pause("a", 4_000, 8_000, PauseKind::Comma, PauseLabel::Hold, None),
                pause(
                    "b",
                    6_000,
                    7_000,
                    PauseKind::Thinking,
                    PauseLabel::Hold,
                    None,
                ),
                pause(
                    "e",
                    8_000,
                    16_000,
                    PauseKind::TurnEnd,
                    PauseLabel::Eot,
                    None,
                ),
            ],
        ),
        turn(
            "t1",
            0,
            8_000,
            16_000,
            vec![
                pause(
                    "a",
                    8_000,
                    16_000,
                    PauseKind::TurnEnd,
                    PauseLabel::Eot,
                    None,
                ),
                pause(
                    "b",
                    4_000,
                    7_000,
                    PauseKind::Thinking,
                    PauseLabel::Hold,
                    None,
                ),
            ],
        ),
        turn(
            "t1",
            0,
            8_000,
            16_000,
            vec![
                pause("a", 4_000, 7_000, PauseKind::Comma, PauseLabel::Hold, None),
                pause(
                    "e",
                    8_000,
                    20_000,
                    PauseKind::TurnEnd,
                    PauseLabel::Eot,
                    None,
                ),
            ],
        ),
    ];
    for (index, turn) in bad_turns.into_iter().enumerate() {
        let id = format!("bad{index}");
        let bundle = manual_bundle(&id, labels(&id, vec![turn]));
        assert!(
            validate_bundle(&bundle, None).is_err(),
            "bad turn {index} should fail validation"
        );
    }
}

#[test]
fn duplicate_ids_short_pauses_and_bad_eot_are_rejected() {
    let cases = [
        vec![turn(
            "t1",
            0,
            8_000,
            16_000,
            vec![
                pause(
                    "dup",
                    4_000,
                    7_000,
                    PauseKind::Comma,
                    PauseLabel::Hold,
                    None,
                ),
                pause(
                    "dup",
                    8_000,
                    16_000,
                    PauseKind::TurnEnd,
                    PauseLabel::Eot,
                    None,
                ),
            ],
        )],
        vec![turn(
            "t1",
            0,
            8_000,
            16_000,
            vec![
                pause(
                    "short",
                    4_000,
                    4_050,
                    PauseKind::Comma,
                    PauseLabel::Hold,
                    None,
                ),
                pause(
                    "e",
                    8_000,
                    16_000,
                    PauseKind::TurnEnd,
                    PauseLabel::Eot,
                    None,
                ),
            ],
        )],
        vec![turn(
            "t1",
            0,
            8_000,
            16_000,
            vec![
                pause("e", 4_000, 7_000, PauseKind::Comma, PauseLabel::Eot, None),
                pause(
                    "h",
                    8_000,
                    16_000,
                    PauseKind::TurnEnd,
                    PauseLabel::Hold,
                    None,
                ),
            ],
        )],
    ];
    for (index, turns) in cases.into_iter().enumerate() {
        let id = format!("bad{index}");
        let bundle = manual_bundle(&id, labels(&id, turns));
        assert!(validate_bundle(&bundle, None).is_err(), "case {index}");
    }
}

#[test]
fn missing_consent_and_bad_labels_are_rejected() {
    let dir = write_dir();
    let mut bundle = bundle_from(dir.path(), "s1", &basic_labels("s1"), &basic_traces());
    bundle.meta.consent.granted = false;
    assert!(validate_bundle(&bundle, None).is_err());

    let mut bundle = manual_bundle("s2", basic_labels("s2"));
    bundle.labels.session_id = "other".to_string();
    assert!(validate_bundle(&bundle, None).is_err());

    let mut bundle = manual_bundle("s3", basic_labels("s3"));
    bundle.meta.schema_version = 99;
    assert!(validate_bundle(&bundle, None).is_err());
}

#[test]
fn synthetic_complete_corpus_validates_and_release_mode_enforces_coverage() {
    let dir = write_dir();
    let ids = write_complete_corpus(dir.path());
    let corpus = load_corpus(dir.path()).unwrap();
    assert_eq!(corpus.sessions.len(), ids.len());
    validate_corpus(&corpus.manifest, &corpus.sessions, true).unwrap();

    // A single incomplete session is valid as a fixture but not as a release
    // corpus: missing strata are evidence failures, never zero error.
    let small = write_dir();
    let labels = Labels {
        schema_version: 1,
        session_id: "only".to_string(),
        turns: vec![Turn {
            turn_id: "t1".to_string(),
            start_sample: 0,
            last_spoken_sample: 8_000,
            end_sample: 16_000,
            pauses: vec![
                pause("h", 4_000, 7_000, PauseKind::Comma, PauseLabel::Hold, None),
                pause(
                    "e",
                    8_000,
                    16_000,
                    PauseKind::TurnEnd,
                    PauseLabel::Eot,
                    None,
                ),
            ],
        }],
    };
    write_bundle(
        small.path(),
        "only",
        Split::Calibration,
        Language::Es,
        Profile::Command,
        "headset",
        &labels,
        &basic_traces(),
    );
    write_manifest(small.path(), &["only".to_string()]);
    let corpus = load_corpus(small.path()).unwrap();
    validate_corpus(&corpus.manifest, &corpus.sessions, false).unwrap();
    let error = validate_corpus(&corpus.manifest, &corpus.sessions, true).unwrap_err();
    assert!(error.to_string().contains("missing"), "{error}");
}

#[test]
fn synthetic_writer_rejects_out_of_bounds_label_samples() {
    let dir = write_dir();
    let labels = labels(
        "s1",
        vec![turn(
            "t1",
            0,
            8_000,
            16_000,
            vec![
                pause("h", 4_000, 7_000, PauseKind::Comma, PauseLabel::Hold, None),
                pause(
                    "e",
                    8_000,
                    16_000,
                    PauseKind::TurnEnd,
                    PauseLabel::Eot,
                    None,
                ),
            ],
        )],
    );
    // Write a bundle then tamper with the decoded duration to prove the loader
    // validates against the actual WAV, not the declared metadata.
    let meta = write_synthetic_bundle(
        dir.path(),
        "s1",
        Split::Calibration,
        Language::Es,
        Profile::Command,
        "headset",
        &tone(16_000),
        &labels,
        &basic_traces(),
    )
    .unwrap();
    assert_eq!(meta.duration_samples, 16_000);
    let mut bundle = load_bundle(dir.path(), "s1").unwrap();
    bundle.meta.duration_samples = 10_000;
    assert!(validate_bundle(&bundle, None).is_err());
}

#[test]
fn committed_minimal_fixture_is_versioned_and_replayable() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/minimal");
    let corpus = load_corpus(&dir).expect("committed fixture loads");
    assert_eq!(corpus.manifest.corpus_version, "fixture-synthetic-v1");
    assert_eq!(corpus.sessions.len(), 1);
    validate_corpus(&corpus.manifest, &corpus.sessions, false).unwrap();
    assert!(
        validate_corpus(&corpus.manifest, &corpus.sessions, true).is_err(),
        "a single synthetic session cannot satisfy release coverage"
    );
    let mut detector = ScriptedDetector::constant(0.4, 0);
    let report = replay(&corpus.sessions[0], &ReplayConfig::default(), &mut detector);
    assert!(!report.predictions.is_empty());
    assert_eq!(report.to_json(), {
        let mut detector = ScriptedDetector::constant(0.4, 0);
        replay(&corpus.sessions[0], &ReplayConfig::default(), &mut detector).to_json()
    });
}
