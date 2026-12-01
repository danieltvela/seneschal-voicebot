#![allow(dead_code)]

use std::path::Path;

use seneschal_eot::corpus::write_synthetic_bundle;
use seneschal_eot::types::{
    Consent, CorpusManifest, EffectiveConfig, Labels, Language, Pause, PauseKind, PauseLabel,
    Profile, SAMPLE_RATE, SCHEMA_VERSION, SessionMeta, Split, TraceEvent, Turn,
};

pub const SR: u64 = SAMPLE_RATE as u64;

pub fn pause(
    id: &str,
    start: u64,
    end: u64,
    kind: PauseKind,
    label: PauseLabel,
    trigger: Option<u64>,
) -> Pause {
    Pause {
        pause_id: id.to_string(),
        start_sample: start,
        end_sample: end,
        kind,
        label,
        trigger_sample: trigger,
        notes: None,
    }
}

pub fn turn(id: &str, start: u64, last_spoken: u64, end: u64, pauses: Vec<Pause>) -> Turn {
    Turn {
        turn_id: id.to_string(),
        start_sample: start,
        last_spoken_sample: last_spoken,
        end_sample: end,
        pauses,
    }
}

pub fn labels(session: &str, turns: Vec<Turn>) -> Labels {
    Labels {
        schema_version: SCHEMA_VERSION,
        session_id: session.to_string(),
        turns,
    }
}

pub fn basic_labels(session: &str) -> Labels {
    labels(
        session,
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
                    "p2",
                    8_000,
                    16_000,
                    PauseKind::TurnEnd,
                    PauseLabel::Eot,
                    Some(8_020),
                ),
            ],
        )],
    )
}

pub fn basic_traces() -> Vec<TraceEvent> {
    vec![
        TraceEvent::SpeechStart {
            sample: 0,
            segment_seq: 1,
        },
        TraceEvent::Probe {
            sample: 4_000,
            segment_seq: 1,
            level: 0.1,
            below_end: true,
            holding: false,
        },
        TraceEvent::Probe {
            sample: 8_020,
            segment_seq: 1,
            level: 0.1,
            below_end: true,
            holding: false,
        },
        TraceEvent::Final {
            sample: 8_500,
            segment_seq: 1,
            receipt_sample: 8_600,
            receipt_ms: Some(1_000.0),
            audio_processed: Some(8.5),
            non_empty: true,
            stale: false,
            active: true,
        },
    ]
}

pub fn tone(len: usize) -> Vec<f32> {
    (0..len)
        .map(|index| (index as f32 * 0.01).sin() * 0.2)
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub fn write_bundle(
    dir: &Path,
    session: &str,
    split: Split,
    language: Language,
    profile: Profile,
    microphone: &str,
    labels: &Labels,
    traces: &[TraceEvent],
) -> SessionMeta {
    write_synthetic_bundle(
        dir,
        session,
        split,
        language,
        profile,
        microphone,
        &tone(16_000),
        labels,
        traces,
    )
    .expect("synthetic bundle writes")
}

pub fn write_manifest(dir: &Path, sessions: &[String]) {
    let manifest = CorpusManifest {
        schema_version: SCHEMA_VERSION,
        corpus_version: "synthetic-v1".to_string(),
        created_revision: "test".to_string(),
        split_policy: "session groups".to_string(),
        sessions: sessions.to_vec(),
    };
    std::fs::write(
        dir.join("corpus.json"),
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
}

/// Write a full coverage corpus: every language x profile cell and every pause
/// kind, with two microphone conditions.
pub fn write_complete_corpus(dir: &Path) -> Vec<String> {
    let cells = [
        (
            "es-command",
            Split::Calibration,
            Language::Es,
            Profile::Command,
            "headset",
        ),
        (
            "es-conversation",
            Split::Calibration,
            Language::Es,
            Profile::Conversation,
            "laptop",
        ),
        (
            "en-command",
            Split::Validation,
            Language::En,
            Profile::Command,
            "headset",
        ),
        (
            "en-conversation",
            Split::Validation,
            Language::En,
            Profile::Conversation,
            "laptop",
        ),
        (
            "mixed-command",
            Split::Test,
            Language::Mixed,
            Profile::Command,
            "headset",
        ),
        (
            "mixed-conversation",
            Split::Test,
            Language::Mixed,
            Profile::Conversation,
            "laptop",
        ),
    ];
    let mut ids = Vec::new();
    for (id, split, language, profile, microphone) in cells {
        let kinds = [
            PauseKind::Comma,
            PauseKind::Thinking,
            PauseKind::Filled,
            PauseKind::SelfCorrection,
            PauseKind::Other,
        ];
        let mut pauses = Vec::new();
        for (index, kind) in kinds.iter().enumerate() {
            let start = 500 + index as u64 * 1_700;
            pauses.push(pause(
                &format!("p{index}"),
                start,
                start + 1_600,
                *kind,
                PauseLabel::Hold,
                Some(start),
            ));
        }
        pauses.push(pause(
            "eot",
            10_000,
            16_000,
            PauseKind::TurnEnd,
            PauseLabel::Eot,
            Some(10_020),
        ));
        let labels = labels(id, vec![turn("t1", 0, 10_000, 16_000, pauses)]);
        write_bundle(
            dir,
            id,
            split,
            language,
            profile,
            microphone,
            &labels,
            &basic_traces(),
        );
        ids.push(id.to_string());
    }
    write_manifest(dir, &ids);
    ids
}

pub fn session_meta(session: &str) -> SessionMeta {
    SessionMeta {
        schema_version: SCHEMA_VERSION,
        session_id: session.to_string(),
        split: Split::Calibration,
        language: Language::Es,
        profile: Profile::Command,
        microphone_condition: "headset".to_string(),
        consent: Consent {
            granted: true,
            participant_id: "p1".to_string(),
            basis: "consent-v1".to_string(),
        },
        wav_sha256: "0".repeat(64),
        sample_rate: SAMPLE_RATE,
        channels: 1,
        duration_samples: 16_000,
        finalized: true,
        dropped_samples: 0,
        config: EffectiveConfig::default(),
        app_revision: "test".to_string(),
        service_version: "none".to_string(),
    }
}
