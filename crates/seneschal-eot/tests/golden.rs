mod common;

use std::fs;
use std::path::Path;

use seneschal_eot::golden::{
    EvidenceStatus, GoldenManifest, QualityBudgets, build_golden_report, check_quality_budgets,
    load_optional_eot_corpus, render_golden_report, validate_golden,
};
use seneschal_eot::types::{Language, Profile, Split};

fn fixture_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("golden")
}

#[test]
fn committed_golden_fixture_validates_with_complete_es_en_coverage() {
    let dir = fixture_dir();
    let manifest = GoldenManifest::from_path(&dir).expect("golden fixture manifest");
    assert!(
        manifest.synthetic,
        "committed fixture must be marked synthetic"
    );
    validate_golden(&manifest, Some(&dir), true).expect("fixture is valid and complete");
    assert!(
        manifest
            .recordings
            .iter()
            .any(|r| r.language == Language::Es)
    );
    assert!(
        manifest
            .recordings
            .iter()
            .any(|r| r.language == Language::En)
    );
    for profile in Profile::ALL {
        assert!(manifest.recordings.iter().any(|r| r.profile == profile));
    }
}

#[test]
fn golden_fixture_audio_hash_mismatch_is_rejected() {
    let dir = fixture_dir();
    let mut manifest = GoldenManifest::from_path(&dir).expect("golden fixture manifest");
    manifest.recordings[0].audio_sha256 = "f".repeat(64);
    let error = validate_golden(&manifest, Some(&dir), false).unwrap_err();
    assert!(error.to_string().contains("SHA-256 mismatch"), "{error}");
}

#[test]
fn golden_fixture_reports_wer_cer_barge_in_and_eot_with_wilson_intervals() {
    let dir = fixture_dir();
    let manifest = GoldenManifest::from_path(&dir).expect("golden fixture manifest");
    validate_golden(&manifest, Some(&dir), true).expect("fixture valid");
    let eot = load_optional_eot_corpus(&dir)
        .expect("load optional EOT corpus")
        .expect("fixture carries EOT corpus");
    let report = build_golden_report(&manifest, Some(&eot));
    assert_eq!(report.evidence, EvidenceStatus::SyntheticFixture);
    assert_eq!(report.coverage.languages.get("es"), Some(&2));
    assert_eq!(report.coverage.languages.get("en"), Some(&2));
    assert_eq!(report.transcript_scores.len(), 2);
    let perfect = report
        .transcript_scores
        .iter()
        .find(|score| score.model_id == "synthetic-asr-perfect")
        .unwrap();
    assert_eq!(perfect.wer.rate, 0.0);
    assert_eq!(perfect.cer.rate, 0.0);
    assert_eq!(perfect.exact_match.successes, 4);
    assert!(
        perfect.wer.wilson_high > 0.0,
        "Wilson interval must be present"
    );
    let noisy = report
        .transcript_scores
        .iter()
        .find(|score| score.model_id == "synthetic-asr-noisy")
        .unwrap();
    assert!(noisy.wer.rate > 0.0);
    assert!(noisy.cer.rate > 0.0);
    assert!(noisy.exact_match.wilson_low < noisy.exact_match.rate);

    let barge = &report.barge_in;
    assert_eq!(barge.genuine_interruption_cancel.successes, 2);
    assert_eq!(barge.genuine_interruption_cancel.total, 2);
    assert_eq!(barge.non_genuine_false_cancel.successes, 0);
    assert_eq!(barge.non_genuine_false_cancel.total, 3);
    assert!(barge.genuine_interruption_cancel.wilson_low > 0.0);
    assert_eq!(barge.onset_to_stop.p50_ms, Some(140));
    assert_eq!(barge.onset_to_stop.p95_ms, Some(190));

    let eot = report.eot.as_ref().expect("EOT report present");
    assert_eq!(eot.hold_pauses, 4);
    assert_eq!(eot.eot_pauses, 4);
    assert_eq!(eot.false_cut.total, 4);
    assert!(eot.false_cut.wilson_high > 0.0);
    assert!(eot.asr_final_latency.count > 0);

    let rendered = render_golden_report(&report);
    assert!(rendered.contains("INSUFFICIENT EVIDENCE"));
    assert!(rendered.contains("synthetic-asr-perfect"));
    assert!(rendered.contains("Wilson"));
}

#[test]
fn quality_budgets_pass_fixture_and_flag_real_regression() {
    let dir = fixture_dir();
    let manifest = GoldenManifest::from_path(&dir).unwrap();
    let eot = load_optional_eot_corpus(&dir).unwrap().unwrap();
    let report = build_golden_report(&manifest, Some(&eot));
    let budgets = QualityBudgets::from_path(
        &Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("scripts")
            .join("voice-quality-budgets.json"),
    )
    .expect("budgets file");
    assert!(
        check_quality_budgets(&report, &budgets).is_empty(),
        "fixture must meet deterministic budgets"
    );

    // A strict perfect-model WER budget catches the noisy model regression.
    let mut tight = budgets.clone();
    tight.models.insert(
        "synthetic-asr-noisy".to_string(),
        serde_json::from_value(serde_json::json!({ "max_wer": 0.01 })).unwrap(),
    );
    let failures = check_quality_budgets(&report, &tight);
    assert!(
        failures
            .iter()
            .any(|failure| failure.contains("synthetic-asr-noisy WER")),
        "{failures:?}"
    );
}

#[test]
fn golden_validation_rejects_bad_versions_hashes_and_barge_in_expectations() {
    let dir = fixture_dir();
    let manifest = GoldenManifest::from_path(&dir).unwrap();
    let mut bad = manifest.clone();
    bad.schema_version = 99;
    assert!(validate_golden(&bad, None, false).is_err());

    let mut bad = manifest.clone();
    bad.recordings[0].barge_in[0].expected_cancel = false;
    let error = validate_golden(&bad, None, false).unwrap_err();
    assert!(error.to_string().contains("disagrees with kind"), "{error}");

    let mut bad = manifest;
    bad.recordings[0].audio_sha256 = "not-a-hash".to_string();
    assert!(validate_golden(&bad, None, false).is_err());
}

#[test]
fn committed_public_fleurs_snapshot_validates_without_committed_audio() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("golden-public");
    assert!(
        !dir.join("sessions").exists(),
        "public snapshot must not commit downloaded audio"
    );
    let manifest = GoldenManifest::from_path(&dir).expect("public snapshot manifest");
    assert!(
        !manifest.synthetic,
        "FLEURS is real public speech, not a synthetic fixture"
    );
    assert_eq!(manifest.corpus_version, "fleurs-public-v1");
    assert_eq!(manifest.recordings.len(), 8);
    validate_golden(&manifest, Some(&dir), false).expect("snapshot manifest validates");
    for recording in &manifest.recordings {
        assert_eq!(recording.audio_path, None);
        assert_eq!(recording.split, Split::Test);
        assert_eq!(recording.profile, Profile::Conversation);
        assert_eq!(recording.hypotheses.len(), 1);
        assert_eq!(recording.hypotheses[0].model_id, "whisper-large-v3-turbo");
        assert!(!recording.hypotheses[0].transcript.trim().is_empty());
        assert!(recording.barge_in.is_empty());
    }
    assert_eq!(
        manifest
            .recordings
            .iter()
            .filter(|r| r.language == Language::Es)
            .count(),
        4
    );
    assert_eq!(
        manifest
            .recordings
            .iter()
            .filter(|r| r.language == Language::En)
            .count(),
        4
    );

    let attribution: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("attribution.json")).unwrap()).unwrap();
    assert_eq!(attribution["dataset"]["id"], "google/fleurs");
    assert_eq!(
        attribution["dataset"]["revision"],
        "70bb2e84b976b7e960aa89f1c648e09c59f894dd"
    );
    assert_eq!(attribution["dataset"]["license"], "CC BY 4.0");
    let attributed = attribution["recordings"].as_array().unwrap();
    assert_eq!(attributed.len(), manifest.recordings.len());
    for (entry, recording) in attributed.iter().zip(&manifest.recordings) {
        assert_eq!(entry["recording_id"], recording.recording_id);
        assert_eq!(entry["canonical_audio_sha256"], recording.audio_sha256);
    }
    let rendered_attribution = fs::read_to_string(dir.join("ATTRIBUTION.md")).unwrap();
    assert!(rendered_attribution.contains("CC BY 4.0"));
    assert!(rendered_attribution.contains("70bb2e84b976b7e960aa89f1c648e09c59f894dd"));
}

#[test]
fn public_snapshot_report_is_insufficient_evidence_but_scores_pinned_hypotheses() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures")
        .join("golden-public");
    let manifest = GoldenManifest::from_path(&dir).unwrap();
    let report = build_golden_report(&manifest, None);
    assert_eq!(report.evidence, EvidenceStatus::InsufficientEvidence);
    assert_eq!(report.coverage.recordings, 8);
    assert_eq!(report.coverage.model_hypotheses, 8);
    assert_eq!(report.coverage.languages.get("es"), Some(&4));
    assert_eq!(report.coverage.languages.get("en"), Some(&4));
    assert_eq!(report.transcript_scores.len(), 1);
    assert_eq!(
        report.transcript_scores[0].model_id,
        "whisper-large-v3-turbo"
    );
    assert!(report.transcript_scores[0].wer.rate < 0.05);
    assert!(report.transcript_scores[0].cer.rate < 0.03);
    assert!(
        report
            .coverage
            .missing
            .iter()
            .any(|gap| gap.contains("missing golden coverage cell 'es/command'")),
        "profile gap must be reported: {:?}",
        report.coverage.missing
    );
    let rendered = render_golden_report(&report);
    assert!(rendered.contains("INSUFFICIENT EVIDENCE"));
    assert!(rendered.contains("Model hypotheses: 8"));
    assert!(rendered.contains("whisper-large-v3-turbo"));
    assert!(rendered.contains("WER (Wilson 95%)"));

    // Budgets must not treat empty denominators as zero error.
    let budgets = QualityBudgets::from_path(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/voice-quality-budgets.json"),
    )
    .unwrap();
    assert!(
        check_quality_budgets(&report, &budgets).is_empty(),
        "public snapshot with pinned hypotheses and empty barge-in cases must not fail budgets"
    );
}

#[test]
fn custom_manifest_split_and_language_metadata_round_trip() {
    // Build a small private-style manifest without committed audio paths.
    let dir = fixture_dir();
    let mut manifest = GoldenManifest::from_path(&dir).unwrap();
    manifest.synthetic = false;
    manifest.recordings[0].audio_path = None;
    manifest.recordings[0].split = Split::Test;
    validate_golden(&manifest, Some(&dir), true).expect("complete private manifest validates");
    let report = build_golden_report(&manifest, None);
    assert_eq!(report.evidence, EvidenceStatus::Evaluated);
    assert!(
        check_quality_budgets(
            &report,
            &QualityBudgets::from_path(
                &Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("../../scripts/voice-quality-budgets.json")
            )
            .unwrap()
        )
        .is_empty()
    );
}
