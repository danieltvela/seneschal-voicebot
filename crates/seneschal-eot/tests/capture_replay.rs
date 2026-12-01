mod common;

use common::{labels, pause, session_meta, turn};
use seneschal_eot::corpus::load_bundle;
use seneschal_eot::metrics::evaluate;
use seneschal_eot::recorder::WavRecorder;
use seneschal_eot::replay::{ReplayConfig, ScriptedDetector, replay};
use seneschal_eot::trace::TraceWriter;
use seneschal_eot::types::{PauseKind, PauseLabel, TraceEvent};

/// End-to-end evidence path: the capture recorder writes the immutable WAV, the
/// provider-side `TraceWriter` writes the same session's probes/starts/finals,
/// and the loaded bundle replays with a recorded ASR-final latency.
#[test]
fn recorded_capture_and_provider_traces_replay_with_asr_final_latency() {
    let dir = tempfile::TempDir::new().unwrap();
    let corpus = dir.path();
    std::fs::create_dir_all(corpus.join("labels")).unwrap();

    let mut recorder = WavRecorder::create(corpus.join("sessions/s1.wav"), 16_000).unwrap();
    let audio: Vec<f32> = (0..16_000)
        .map(|index| (index as f32 * 0.01).sin() * 0.2)
        .collect();
    assert!(recorder.feed(&audio));
    let recorded = recorder.finish().unwrap();

    let mut meta = session_meta("s1");
    meta.wav_sha256 = recorded.wav_sha256.clone();
    meta.duration_samples = recorded.duration_samples;
    std::fs::write(
        corpus.join("sessions/s1.json"),
        serde_json::to_vec_pretty(&meta).unwrap(),
    )
    .unwrap();

    let labels = labels(
        "s1",
        vec![turn(
            "t1",
            0,
            8_000,
            16_000,
            vec![
                pause(
                    "p1",
                    4_000,
                    7_000,
                    PauseKind::Comma,
                    PauseLabel::Hold,
                    Some(4_000),
                ),
                pause(
                    "e1",
                    8_000,
                    16_000,
                    PauseKind::TurnEnd,
                    PauseLabel::Eot,
                    Some(8_020),
                ),
            ],
        )],
    );
    std::fs::write(
        corpus.join("labels/s1.json"),
        serde_json::to_vec_pretty(&labels).unwrap(),
    )
    .unwrap();

    let mut trace = TraceWriter::create(corpus.join("traces/s1.jsonl")).unwrap();
    trace
        .append(&TraceEvent::SpeechStart {
            sample: 0,
            segment_seq: 1,
        })
        .unwrap();
    trace
        .append(&TraceEvent::Probe {
            sample: 4_000,
            segment_seq: 1,
            level: 0.1,
            below_end: true,
            holding: false,
        })
        .unwrap();
    trace
        .append(&TraceEvent::Final {
            sample: 8_000,
            segment_seq: 1,
            receipt_sample: 8_600,
            receipt_ms: Some(60.0),
            audio_processed: Some(0.5),
            non_empty: true,
            stale: false,
            active: true,
        })
        .unwrap();
    drop(trace);

    let bundle = load_bundle(corpus, "s1").expect("capture + provider traces load");
    assert_eq!(bundle.traces.len(), 3);
    assert_eq!(bundle.audio.len(), 16_000);

    let mut detector = ScriptedDetector::constant(0.9, 0);
    let report = replay(&bundle, &ReplayConfig::default(), &mut detector);
    assert!(!report.predictions.is_empty());
    let evaluation = evaluate(&[bundle], &report, 0.5);
    let point = &evaluation.points[0];
    assert_eq!(point.asr_final_latency.count, 1);
    // 8,600 receipt − 8,000 last spoken = 600 samples = 37.5 ms (integer ms).
    assert_eq!(point.asr_final_latency.p50_ms, Some(37));
}
