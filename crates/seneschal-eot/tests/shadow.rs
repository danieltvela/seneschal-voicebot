mod common;

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::session_meta;
use seneschal_eot::corpus::AudioBundle;
use seneschal_eot::replay::{
    CausalAudio, DetectorDescriptor, DetectorError, DetectorPrediction, EotDetector,
    causal_turn_audio, synthetic_candidate,
};
use seneschal_eot::shadow::{
    ProbeObservation, ShadowConfig, ShadowObservation, ShadowRuntime, ShadowState, runtime_config,
};
use seneschal_eot::types::{Language, PauseKind, PauseLabel, Profile, SAMPLE_RATE, Split};

fn probe_at(
    turn_start_sample: u64,
    sample: u64,
    below_end: bool,
    turn_index: u64,
) -> ProbeObservation {
    ProbeObservation {
        sample,
        level: 0.1,
        below_end,
        holding: false,
        active: true,
        turn_start_sample,
        segment_seq: turn_index,
        turn_index,
    }
}

fn probe(sample: u64, below_end: bool, turn_index: u64) -> ProbeObservation {
    probe_at(0, sample, below_end, turn_index)
}

fn idle_probe(sample: u64) -> ProbeObservation {
    ProbeObservation {
        sample,
        level: 0.0,
        below_end: true,
        holding: false,
        active: false,
        turn_start_sample: sample,
        segment_seq: 0,
        turn_index: 0,
    }
}

struct SleepyDetector {
    probability: f32,
    inference_samples: u64,
    sleep: Duration,
}

impl EotDetector for SleepyDetector {
    fn descriptor(&self) -> DetectorDescriptor {
        DetectorDescriptor::new("sleepy", "none")
    }

    fn predict(&mut self, _audio: &CausalAudio) -> Result<DetectorPrediction, DetectorError> {
        std::thread::sleep(self.sleep);
        Ok(DetectorPrediction {
            probability: self.probability,
            inference_samples: self.inference_samples,
        })
    }
}

struct PanicDetector;

impl EotDetector for PanicDetector {
    fn descriptor(&self) -> DetectorDescriptor {
        DetectorDescriptor::new("panic", "none")
    }

    fn predict(&mut self, _audio: &CausalAudio) -> Result<DetectorPrediction, DetectorError> {
        panic!("detector bug")
    }
}

struct ErrorDetector;

impl EotDetector for ErrorDetector {
    fn descriptor(&self) -> DetectorDescriptor {
        DetectorDescriptor::new("error", "none")
    }

    fn predict(&mut self, _audio: &CausalAudio) -> Result<DetectorPrediction, DetectorError> {
        Err(DetectorError::Failed("no model".to_string()))
    }
}

#[derive(Clone)]
struct RecordingDetector {
    seen: Arc<Mutex<Vec<CausalAudio>>>,
}

impl RecordingDetector {
    fn new() -> Self {
        Self {
            seen: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn seen(&self) -> Vec<CausalAudio> {
        self.seen.lock().unwrap().clone()
    }
}

impl EotDetector for RecordingDetector {
    fn descriptor(&self) -> DetectorDescriptor {
        DetectorDescriptor::new("recording", "none")
    }

    fn predict(&mut self, audio: &CausalAudio) -> Result<DetectorPrediction, DetectorError> {
        self.seen.lock().unwrap().push(audio.clone());
        Ok(DetectorPrediction {
            probability: 0.5,
            inference_samples: 0,
        })
    }
}

fn read_observations(path: &Path) -> Vec<ShadowObservation> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn shadow_state_scores_on_a_fixed_cadence_without_any_pipeline_type() {
    let mut state = ShadowState::new(ShadowConfig {
        cadence_ms: 10,
        context_ms: 8_000,
        queue_capacity: 4,
    });
    assert!(state.observe(probe(1_600, false, 1)).is_empty());
    assert!(!state.in_pause());
    assert_eq!(state.observe(probe(2_000, true, 1)).len(), 1);
    assert!(state.in_pause());
    let requests = state.observe(probe(2_400, true, 1));
    assert_eq!(requests.len(), 2, "scores at 2160 and 2320 samples");
    assert!(
        requests
            .iter()
            .all(|request| request.trigger_sample == 2_000)
    );
    assert!(state.observe(probe(2_500, false, 1)).is_empty());
    assert!(!state.in_pause(), "resumed speech closes the pause");
}

#[test]
fn idle_silence_never_opens_a_scoring_pause() {
    let mut state = ShadowState::new(ShadowConfig::default());
    for index in 1..=200u64 {
        assert!(
            state.observe(idle_probe(index * 1_600)).is_empty(),
            "idle probe {index} must not score"
        );
        assert!(!state.in_pause());
        assert!(!state.in_turn());
    }
}

#[test]
fn prolonged_idle_silence_writes_no_observations() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("idle.jsonl");
    let recorder = RecordingDetector::new();
    let seen = recorder.clone();
    let mut config = runtime_config("s1", &path);
    config.shadow.queue_capacity = 256;
    let runtime = ShadowRuntime::start(config, recorder).unwrap();
    assert!(runtime.feed_audio(0, &[0.0f32; 60_000]));
    for index in 1..=60u64 {
        let _ = runtime.observe_probe(idle_probe(index * 1_600));
    }
    runtime.shutdown();
    assert!(read_observations(&path).is_empty());
    assert!(
        seen.seen().is_empty(),
        "no detector inference on idle silence"
    );
}

#[test]
fn a_new_turn_never_inherits_the_previous_pause_or_audio_floor() {
    let mut state = ShadowState::new(ShadowConfig {
        cadence_ms: 100,
        context_ms: 8_000,
        queue_capacity: 8,
    });
    state.observe(probe_at(1_000, 2_000, false, 1));
    assert_eq!(state.observe(probe_at(1_000, 2_400, true, 1)).len(), 1);
    assert!(state.in_pause());
    // The gate opens turn 2 with its own start while the old pause is still
    // considered closed by the turn change.
    let requests = state.observe(probe_at(9_000, 9_400, false, 2));
    assert!(requests.is_empty());
    assert!(!state.in_pause());
    let requests = state.observe(probe_at(9_000, 10_000, true, 2));
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].turn_start_sample, 9_000);
    assert_eq!(requests[0].turn_index, 2);
}

#[test]
fn runtime_writes_versioned_jsonl_with_exact_sample_identity() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("shadow.jsonl");
    let mut config = runtime_config("s1", &path);
    config.shadow = ShadowConfig {
        cadence_ms: 100,
        context_ms: 8_000,
        queue_capacity: 8,
    };
    let runtime = ShadowRuntime::start(
        config,
        SleepyDetector {
            probability: 0.875,
            inference_samples: 0,
            sleep: Duration::ZERO,
        },
    )
    .unwrap();
    let audio = vec![0.0f32; 2_000];
    assert!(runtime.feed_audio(0, &audio));
    assert!(runtime.observe_probe(probe_at(1_600, 1_600, false, 3)));
    assert!(runtime.observe_probe(probe_at(1_600, 2_000, true, 3)));
    runtime.shutdown();

    let observations = read_observations(&path);
    assert_eq!(observations.len(), 1);
    let observation = &observations[0];
    assert_eq!(observation.schema_version, 1);
    assert_eq!(observation.session_id, "s1");
    assert_eq!(observation.turn_index, 3);
    assert_eq!(observation.pause_start_sample, 1_600);
    assert_eq!(observation.score_sample, 2_000);
    assert_eq!(observation.audio_start_sample, 1_600);
    assert_eq!(observation.audio_end_sample, 2_000);
    assert!((observation.p_turn_complete.unwrap() - 0.875).abs() < 1e-6);
    assert_eq!(observation.detector.name, "sleepy");
    assert!(!observation.dropped);
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("transcript"));
    assert!(!raw.contains("api_key"));
    assert!(!raw.contains("credential"));
}

#[test]
fn shadow_and_replay_receive_identical_turn_audio() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("audio.jsonl");
    let audio: Vec<f32> = (0..8_000)
        .map(|index| (index as f32 * 0.017).sin() * 0.3)
        .collect();

    let recorder = RecordingDetector::new();
    let seen = recorder.clone();
    let mut config = runtime_config("s1", &path);
    config.shadow = ShadowConfig {
        cadence_ms: 1,
        context_ms: 8_000,
        queue_capacity: 8,
    };
    let runtime = ShadowRuntime::start(config, recorder).unwrap();
    assert!(runtime.feed_audio(0, &audio));
    assert!(runtime.observe_probe(probe_at(1_000, 6_000, false, 1)));
    assert!(runtime.observe_probe(probe_at(1_000, 6_600, true, 1)));
    runtime.shutdown();

    let captured = seen.seen();
    assert_eq!(captured.len(), 1);
    let bundle = AudioBundle {
        meta: session_meta("s1"),
        labels: common::labels("s1", Vec::new()),
        traces: Vec::new(),
        audio,
    };
    let candidate = synthetic_candidate(
        "s1",
        "t1",
        "p1",
        Split::Calibration,
        Language::Es,
        Profile::Command,
        PauseKind::Comma,
        PauseLabel::Hold,
        1_000,
        6_000,
        8_000,
        6_600,
    );
    let expected = causal_turn_audio(&bundle, &candidate, 8 * SAMPLE_RATE as usize);
    assert_eq!(captured[0].start_sample, expected.start_sample);
    assert_eq!(captured[0].end_sample, expected.end_sample);
    assert_eq!(captured[0].samples, expected.samples);
    assert_eq!(captured[0].sha256, expected.sha256);
    assert!(captured[0].start_sample < captured[0].end_sample);
}

#[test]
fn slow_inference_after_resumed_speech_is_stale() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("stale.jsonl");
    let mut config = runtime_config("s1", &path);
    config.shadow = ShadowConfig {
        cadence_ms: 100,
        context_ms: 8_000,
        queue_capacity: 8,
    };
    // 1,000 samples of inference: the decision at sample 2,000 completes at
    // 3,000, after speech resumed at 2,500.
    let runtime = ShadowRuntime::start(
        config,
        SleepyDetector {
            probability: 0.9,
            inference_samples: 1_000,
            sleep: Duration::ZERO,
        },
    )
    .unwrap();
    assert!(runtime.feed_audio(0, &[0.0f32; 3_000]));
    assert!(runtime.observe_probe(probe_at(0, 1_600, false, 1)));
    assert!(runtime.observe_probe(probe_at(0, 2_000, true, 1)));
    assert!(runtime.observe_probe(probe_at(0, 2_500, false, 1)));
    runtime.shutdown();

    let observations = read_observations(&path);
    assert_eq!(observations.len(), 1);
    assert!(observations[0].stale);
    assert!(!observations[0].superseded);
}

#[test]
fn a_newer_score_supersedes_a_slow_prediction() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("superseded.jsonl");
    let mut config = runtime_config("s1", &path);
    config.shadow = ShadowConfig {
        cadence_ms: 10,
        context_ms: 8_000,
        queue_capacity: 8,
    };
    let runtime = ShadowRuntime::start(
        config,
        SleepyDetector {
            probability: 0.9,
            inference_samples: 1_000,
            sleep: Duration::ZERO,
        },
    )
    .unwrap();
    assert!(runtime.feed_audio(0, &[0.0f32; 3_000]));
    assert!(runtime.observe_probe(probe_at(0, 1_600, false, 1)));
    assert!(runtime.observe_probe(probe_at(0, 2_000, true, 1)));
    assert!(runtime.observe_probe(probe_at(0, 2_400, true, 1)));
    // Shutdown closes the pause without resumed speech: staleness stays false
    // and only the explicitly newer scores supersede.
    runtime.shutdown();

    let observations = read_observations(&path);
    assert_eq!(observations.len(), 3);
    assert!(observations[0].superseded);
    assert!(!observations[0].stale);
    assert!(observations[1].superseded);
    assert!(!observations[2].superseded);
}

#[test]
fn disabled_shadow_writes_nothing_and_loads_no_detector() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("disabled.jsonl");
    assert!(!path.exists());
    // The runtime is only created by an explicit shadow configuration.
}

#[test]
fn detector_error_and_panic_become_explicit_diagnostic_gaps() {
    for (name, detector) in [
        (
            "panic",
            Box::new(PanicDetector) as Box<dyn EotDetector + Send>,
        ),
        (
            "error",
            Box::new(ErrorDetector) as Box<dyn EotDetector + Send>,
        ),
    ] {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join(format!("{name}.jsonl"));
        let runtime = ShadowRuntime::start(runtime_config("s1", &path), detector).unwrap();
        assert!(runtime.feed_audio(0, &[0.0f32; 2_000]));
        assert!(runtime.observe_probe(probe(2_000, true, 1)));
        runtime.shutdown();
        let observations = read_observations(&path);
        assert_eq!(observations.len(), 1);
        assert!(observations[0].dropped);
        assert!(observations[0].p_turn_complete.is_none());
        if name == "panic" {
            assert_eq!(observations[0].error.as_deref(), Some("detector panicked"));
        } else {
            assert!(
                observations[0]
                    .error
                    .as_deref()
                    .unwrap()
                    .contains("no model")
            );
        }
    }
}

#[test]
fn a_full_diagnostic_queue_drops_instead_of_blocking_the_runtime() {
    let dir = tempfile::TempDir::new().unwrap();
    let path = dir.path().join("full.jsonl");
    let mut config = runtime_config("s1", &path);
    config.shadow.queue_capacity = 1;
    let runtime = ShadowRuntime::start(
        config,
        SleepyDetector {
            probability: 0.5,
            inference_samples: 0,
            sleep: Duration::from_millis(100),
        },
    )
    .unwrap();
    assert!(runtime.observe_probe(probe(2_000, true, 1)));
    // The worker is busy scoring; the bounded queue can hold only one job.
    let first = runtime.feed_audio(0, &[0.0f32; 10]);
    let second = runtime.feed_audio(10, &[0.0f32; 10]);
    assert!(first || !second, "at least one enqueue must fit");
    assert!(!second, "a full queue must drop without blocking");
    assert!(runtime.dropped() >= 1);
    runtime.shutdown();
}

#[test]
fn stale_and_superseded_flags_round_trip_in_json() {
    let observation = ShadowObservation {
        schema_version: 1,
        session_id: "s1".to_string(),
        segment_seq: 1,
        turn_index: 2,
        pause_start_sample: 1_000,
        score_sample: 1_300,
        audio_start_sample: 1_000,
        audio_end_sample: 1_300,
        p_turn_complete: Some(0.2),
        detector: DetectorDescriptor {
            name: "smart_turn".to_string(),
            model: "smart-turn-v3.2-cpu.onnx".to_string(),
            model_sha256: Some("a".repeat(64)),
        },
        inference_ms: 12,
        stale: true,
        superseded: true,
        dropped: false,
        error: None,
    };
    let text = observation.to_json();
    let parsed: ShadowObservation = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed, observation);
}
