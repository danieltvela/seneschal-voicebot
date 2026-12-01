//! Corpus loading, hashing and validation.
//!
//! A bundle is one immutable WAV plus the session metadata, human labels and
//! trace JSONL. Real recordings live in a human-approved immutable store; the
//! repository only commits schemas, synthetic fixtures and hashes.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use hound::{SampleFormat, WavReader};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::types::{
    CorpusManifest, Labels, Language, PauseKind, PauseLabel, Profile, SAMPLE_RATE, SCHEMA_VERSION,
    SessionMeta, TraceEvent,
};

/// Minimum candidate pause duration (100 ms at 16 kHz).
pub const MIN_PAUSE_SAMPLES: u64 = SAMPLE_RATE as u64 / 10;

#[derive(Debug, Error)]
pub enum CorpusError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid JSON in {path}: {source}")]
    Json {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid WAV {path}: {message}")]
    Wav { path: PathBuf, message: String },
    #[error("corpus validation failed: {0}")]
    Invalid(String),
}

fn io(path: &Path, source: std::io::Error) -> CorpusError {
    CorpusError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, CorpusError> {
    let bytes = fs::read(path).map_err(|source| io(path, source))?;
    serde_json::from_slice(&bytes).map_err(|source| CorpusError::Json {
        path: path.to_path_buf(),
        source,
    })
}

fn jsonl(path: &Path) -> Result<Vec<TraceEvent>, CorpusError> {
    let text = fs::read_to_string(path).map_err(|source| io(path, source))?;
    let mut events = Vec::new();
    for (index, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let event = serde_json::from_str(line).map_err(|source| CorpusError::Json {
            path: path.to_path_buf(),
            source: serde_json::Error::io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("line {}: {source}", index + 1),
            )),
        })?;
        events.push(event);
    }
    Ok(events)
}

/// One validated session bundle with decoded mono f32 audio.
#[derive(Debug, Clone)]
pub struct AudioBundle {
    pub meta: SessionMeta,
    pub labels: Labels,
    pub traces: Vec<TraceEvent>,
    /// PCM16 mono 16 kHz decoded to `[-1.0, 1.0]`.
    pub audio: Vec<f32>,
}

/// The whole corpus, loaded into memory for a deterministic replay run.
#[derive(Debug, Clone)]
pub struct LoadedCorpus {
    pub manifest: CorpusManifest,
    pub sessions: Vec<AudioBundle>,
}

/// Lower-case hex SHA-256.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Read the WAV bytes, validate the canonical format and decode PCM16 to f32.
pub fn read_wav(path: &Path) -> Result<(Vec<f32>, String), CorpusError> {
    let bytes = fs::read(path).map_err(|source| io(path, source))?;
    let hash = sha256_hex(&bytes);
    let mut reader = WavReader::open(path).map_err(|error| CorpusError::Wav {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    let spec = reader.spec();
    if spec.channels != 1 {
        return Err(CorpusError::Wav {
            path: path.to_path_buf(),
            message: format!("expected mono, found {} channels", spec.channels),
        });
    }
    if spec.sample_rate != SAMPLE_RATE {
        return Err(CorpusError::Wav {
            path: path.to_path_buf(),
            message: format!("expected {SAMPLE_RATE} Hz, found {} Hz", spec.sample_rate),
        });
    }
    if spec.bits_per_sample != 16 || spec.sample_format != SampleFormat::Int {
        return Err(CorpusError::Wav {
            path: path.to_path_buf(),
            message: format!(
                "expected PCM16 integers, found {:?}/{} bits",
                spec.sample_format, spec.bits_per_sample
            ),
        });
    }
    let sample_count = reader.len() as usize;
    let mut audio = Vec::with_capacity(sample_count);
    for sample in reader.samples::<i16>() {
        let sample = sample.map_err(|error| CorpusError::Wav {
            path: path.to_path_buf(),
            message: error.to_string(),
        })?;
        audio.push(sample as f32 / i16::MAX as f32);
    }
    if audio.is_empty() {
        return Err(CorpusError::Wav {
            path: path.to_path_buf(),
            message: "empty audio".to_string(),
        });
    }
    Ok((audio, hash))
}

/// Load and validate one session bundle.
pub fn load_bundle(corpus_dir: &Path, session_id: &str) -> Result<AudioBundle, CorpusError> {
    let sessions = corpus_dir.join("sessions");
    let meta: SessionMeta = json(&sessions.join(format!("{session_id}.json")))?;
    let labels: Labels = json(&corpus_dir.join("labels").join(format!("{session_id}.json")))?;
    let traces = jsonl(
        &corpus_dir
            .join("traces")
            .join(format!("{session_id}.jsonl")),
    )?;
    let (audio, hash) = read_wav(&sessions.join(format!("{session_id}.wav")))?;
    let bundle = AudioBundle {
        meta,
        labels,
        traces,
        audio,
    };
    validate_bundle(&bundle, Some(&hash))?;
    Ok(bundle)
}

/// Load and validate every session listed by `corpus.json`.
pub fn load_corpus(corpus_dir: &Path) -> Result<LoadedCorpus, CorpusError> {
    let manifest: CorpusManifest = json(&corpus_dir.join("corpus.json"))?;
    let mut sessions = Vec::with_capacity(manifest.sessions.len());
    for id in &manifest.sessions {
        sessions.push(load_bundle(corpus_dir, id)?);
    }
    validate_corpus(&manifest, &sessions, false)?;
    Ok(LoadedCorpus { manifest, sessions })
}

/// Validate the whole corpus. `require_complete` is release-corpus mode: it
/// additionally fails when the agreed coverage matrix has a gap.
pub fn validate_corpus(
    manifest: &CorpusManifest,
    sessions: &[AudioBundle],
    require_complete: bool,
) -> Result<(), CorpusError> {
    let mut problems = Vec::new();
    if manifest.schema_version != SCHEMA_VERSION {
        problems.push(format!(
            "corpus schema {} != {SCHEMA_VERSION}",
            manifest.schema_version
        ));
    }
    if manifest.corpus_version.trim().is_empty() {
        problems.push("corpus_version is empty".to_string());
    }
    if manifest.split_policy.trim().is_empty() {
        problems.push("split_policy is empty".to_string());
    }
    if manifest.sessions.is_empty() {
        problems.push("manifest has no sessions".to_string());
    }
    let mut seen = HashSet::new();
    for id in &manifest.sessions {
        if !seen.insert(id.clone()) {
            problems.push(format!("duplicate session id '{id}'"));
        }
    }
    let mut loaded = HashSet::new();
    for bundle in sessions {
        if !loaded.insert(bundle.meta.session_id.clone()) {
            problems.push(format!(
                "duplicate loaded session '{}'",
                bundle.meta.session_id
            ));
        }
        if !seen.contains(&bundle.meta.session_id) {
            problems.push(format!(
                "loaded session '{}' is not listed in corpus.json",
                bundle.meta.session_id
            ));
        }
        if let Err(error) = validate_bundle(bundle, None) {
            problems.push(format!("{}: {error}", bundle.meta.session_id));
        }
    }
    if require_complete {
        let missing = required_coverage_missing(sessions);
        problems.extend(missing);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(CorpusError::Invalid(problems.join("; ")))
    }
}

/// Validate one bundle. `wav_hash`, when supplied, is the hash of the bytes
/// actually read from disk (so a metadata/hash mismatch is caught).
pub fn validate_bundle(bundle: &AudioBundle, wav_hash: Option<&str>) -> Result<(), CorpusError> {
    validate_bundle_inner(bundle, wav_hash).map_err(CorpusError::Invalid)
}

fn validate_bundle_inner(bundle: &AudioBundle, wav_hash: Option<&str>) -> Result<(), String> {
    let meta = &bundle.meta;
    let mut problems = Vec::new();
    if meta.schema_version != SCHEMA_VERSION {
        problems.push(format!(
            "session schema {} != {SCHEMA_VERSION}",
            meta.schema_version
        ));
    }
    if meta.session_id.trim().is_empty() {
        problems.push("session_id is empty".to_string());
    }
    if bundle.labels.session_id != meta.session_id {
        problems.push(format!(
            "labels session '{}' does not match session '{}'",
            bundle.labels.session_id, meta.session_id
        ));
    }
    if bundle.labels.schema_version != SCHEMA_VERSION {
        problems.push(format!(
            "labels schema {} != {SCHEMA_VERSION}",
            bundle.labels.schema_version
        ));
    }
    if !meta.consent.granted {
        problems.push("consent was not granted".to_string());
    }
    if meta.consent.participant_id.trim().is_empty() {
        problems.push("consent participant_id is empty".to_string());
    }
    if meta.consent.basis.trim().is_empty() {
        problems.push("consent basis is empty".to_string());
    }
    if meta.microphone_condition.trim().is_empty() {
        problems.push("microphone_condition is empty".to_string());
    }
    if !meta.finalized {
        problems.push("recording was not finalized".to_string());
    }
    if meta.dropped_samples != 0 {
        problems.push(format!(
            "recording dropped {} samples",
            meta.dropped_samples
        ));
    }
    if meta.sample_rate != SAMPLE_RATE {
        problems.push(format!("sample_rate {} != {SAMPLE_RATE}", meta.sample_rate));
    }
    if meta.channels != 1 {
        problems.push(format!("channels {} != 1", meta.channels));
    }
    if bundle.audio.is_empty() {
        problems.push("WAV contains no audio".to_string());
    }
    if meta.duration_samples != bundle.audio.len() as u64 {
        problems.push(format!(
            "duration_samples {} != decoded {}",
            meta.duration_samples,
            bundle.audio.len()
        ));
    }
    if let Some(hash) = wav_hash
        && hash != meta.wav_sha256
    {
        problems.push("WAV SHA-256 does not match session metadata".to_string());
    }
    if meta.wav_sha256.len() != 64 || !meta.wav_sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        problems.push("wav_sha256 is not a hex SHA-256".to_string());
    }

    let duration = bundle.audio.len() as u64;
    let mut pause_ids = HashSet::new();
    let mut previous_turn_end = 0u64;
    for (turn_index, turn) in bundle.labels.turns.iter().enumerate() {
        if turn.turn_id.trim().is_empty() {
            problems.push(format!("turn {turn_index} has an empty id"));
        }
        if turn.start_sample >= turn.end_sample || turn.end_sample > duration {
            problems.push(format!(
                "turn '{}' has an invalid span {}..{} (duration {duration})",
                turn.turn_id, turn.start_sample, turn.end_sample
            ));
        }
        if turn.start_sample < previous_turn_end {
            problems.push(format!(
                "turn '{}' overlaps the previous turn",
                turn.turn_id
            ));
        }
        previous_turn_end = turn.end_sample;
        if turn.last_spoken_sample < turn.start_sample || turn.last_spoken_sample > turn.end_sample
        {
            problems.push(format!(
                "turn '{}' last_spoken_sample is outside the turn",
                turn.turn_id
            ));
        }
        let mut previous_pause_end = turn.start_sample;
        for (pause_index, pause) in turn.pauses.iter().enumerate() {
            if pause.pause_id.trim().is_empty() || !pause_ids.insert(pause.pause_id.clone()) {
                problems.push(format!(
                    "turn '{}' has an empty or duplicate pause id '{}'",
                    turn.turn_id, pause.pause_id
                ));
            }
            if pause.start_sample < previous_pause_end
                || pause.end_sample <= pause.start_sample
                || pause.end_sample > turn.end_sample
            {
                problems.push(format!(
                    "pause '{}' has an invalid/overlapping span {}..{}",
                    pause.pause_id, pause.start_sample, pause.end_sample
                ));
            }
            previous_pause_end = pause.end_sample;
            if pause.duration_samples() < MIN_PAUSE_SAMPLES {
                problems.push(format!("pause '{}' is shorter than 100 ms", pause.pause_id));
            }
            if let Some(trigger) = pause.trigger_sample
                && (trigger < pause.start_sample || trigger > pause.end_sample)
            {
                problems.push(format!(
                    "pause '{}' trigger_sample is outside the pause",
                    pause.pause_id
                ));
            }
            let is_last = pause_index + 1 == turn.pauses.len();
            match pause.label {
                PauseLabel::Eot => {
                    if !is_last {
                        problems.push(format!(
                            "pause '{}' is labeled eot but is not the last pause of its turn",
                            pause.pause_id
                        ));
                    }
                    if pause.end_sample != turn.end_sample {
                        problems.push(format!(
                            "pause '{}' is labeled eot but does not end the turn",
                            pause.pause_id
                        ));
                    }
                    if pause.start_sample != turn.last_spoken_sample {
                        problems.push(format!(
                            "pause '{}' eot start does not match last_spoken_sample",
                            pause.pause_id
                        ));
                    }
                }
                PauseLabel::Hold => {
                    if is_last {
                        problems.push(format!(
                            "turn '{}' ends on a hold pause (missing eot)",
                            turn.turn_id
                        ));
                    }
                    if pause.end_sample >= turn.end_sample {
                        problems.push(format!(
                            "hold pause '{}' ends at the turn boundary",
                            pause.pause_id
                        ));
                    }
                }
            }
        }
        if turn.pauses.is_empty() {
            problems.push(format!("turn '{}' has no candidate pauses", turn.turn_id));
        }
    }

    let mut last_trace_sample = 0u64;
    for event in &bundle.traces {
        let sample = match event {
            TraceEvent::Probe { sample, .. }
            | TraceEvent::SpeechStart { sample, .. }
            | TraceEvent::Final { sample, .. } => *sample,
        };
        if sample > duration {
            problems.push(format!("trace sample {sample} exceeds duration {duration}"));
        }
        if sample < last_trace_sample {
            problems.push("trace events are out of order".to_string());
        }
        last_trace_sample = sample;
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

/// Return the required coverage gaps for release-corpus mode.
///
/// Required: every language, both profiles, every language×profile cell, every
/// pause kind, and at least two microphone/noise conditions. Target counts per
/// cell are agreed by humans before a go result and are not hard-coded here.
pub fn required_coverage_missing(sessions: &[AudioBundle]) -> Vec<String> {
    let mut languages = HashSet::new();
    let mut profiles = HashSet::new();
    let mut cells = HashSet::new();
    let mut kinds = HashSet::new();
    let mut microphones = HashSet::new();
    for bundle in sessions {
        languages.insert(bundle.meta.language);
        profiles.insert(bundle.meta.profile);
        cells.insert((bundle.meta.language, bundle.meta.profile));
        microphones.insert(bundle.meta.microphone_condition.clone());
        for turn in &bundle.labels.turns {
            for pause in &turn.pauses {
                kinds.insert(pause.kind);
            }
        }
    }
    let mut missing = Vec::new();
    for language in Language::ALL {
        if !languages.contains(&language) {
            missing.push(format!("missing language '{}'", language.as_str()));
        }
        for profile in Profile::ALL {
            if !cells.contains(&(language, profile)) {
                missing.push(format!(
                    "missing coverage cell '{}'/{}",
                    language.as_str(),
                    profile.as_str()
                ));
            }
        }
    }
    for profile in Profile::ALL {
        if !profiles.contains(&profile) {
            missing.push(format!("missing profile '{}'", profile.as_str()));
        }
    }
    for kind in PauseKind::ALL {
        if !kinds.contains(&kind) {
            missing.push(format!("missing pause kind '{}'", kind.as_str()));
        }
    }
    if microphones.len() < 2 {
        missing.push("need at least two microphone/noise conditions".to_string());
    }
    missing
}

/// Coverage counts used by reports. Keyed by `language/profile/microphone`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageMatrix {
    pub sessions: BTreeMap<String, usize>,
    pub pause_kinds: BTreeMap<String, usize>,
    pub eot: usize,
    pub hold: usize,
}

impl CoverageMatrix {
    pub fn from_sessions(sessions: &[AudioBundle]) -> Self {
        let mut matrix = Self::default();
        for bundle in sessions {
            let key = format!(
                "{}/{}/{}",
                bundle.meta.language.as_str(),
                bundle.meta.profile.as_str(),
                bundle.meta.microphone_condition
            );
            *matrix.sessions.entry(key).or_default() += 1;
            for turn in &bundle.labels.turns {
                for pause in &turn.pauses {
                    *matrix
                        .pause_kinds
                        .entry(pause.kind.as_str().to_string())
                        .or_default() += 1;
                    match pause.label {
                        PauseLabel::Eot => matrix.eot += 1,
                        PauseLabel::Hold => matrix.hold += 1,
                    }
                }
            }
        }
        matrix
    }
}

/// Write a synthetic fixture bundle. Used by deterministic tests and as a
/// schema example; never presented as evaluation evidence.
#[allow(clippy::too_many_arguments)]
pub fn write_synthetic_bundle(
    corpus_dir: &Path,
    session_id: &str,
    split: crate::types::Split,
    language: Language,
    profile: Profile,
    microphone_condition: &str,
    samples: &[f32],
    labels: &Labels,
    traces: &[TraceEvent],
) -> Result<SessionMeta, CorpusError> {
    for dir in ["sessions", "labels", "traces"] {
        fs::create_dir_all(corpus_dir.join(dir)).map_err(|source| io(corpus_dir, source))?;
    }
    let wav_path = corpus_dir
        .join("sessions")
        .join(format!("{session_id}.wav"));
    write_wav(&wav_path, samples)?;
    let wav_bytes = fs::read(&wav_path).map_err(|source| io(&wav_path, source))?;
    let meta = SessionMeta {
        schema_version: SCHEMA_VERSION,
        session_id: session_id.to_string(),
        split,
        language,
        profile,
        microphone_condition: microphone_condition.to_string(),
        consent: crate::types::Consent {
            granted: true,
            participant_id: format!("synthetic-{session_id}"),
            basis: "synthetic fixture, no human audio".to_string(),
        },
        wav_sha256: sha256_hex(&wav_bytes),
        sample_rate: SAMPLE_RATE,
        channels: 1,
        duration_samples: samples.len() as u64,
        finalized: true,
        dropped_samples: 0,
        config: crate::types::EffectiveConfig::default(),
        app_revision: "synthetic".to_string(),
        service_version: "none".to_string(),
    };
    write_json(
        &corpus_dir
            .join("sessions")
            .join(format!("{session_id}.json")),
        &meta,
    )?;
    write_json(
        &corpus_dir.join("labels").join(format!("{session_id}.json")),
        labels,
    )?;
    let trace_path = corpus_dir
        .join("traces")
        .join(format!("{session_id}.jsonl"));
    let mut text = String::new();
    for event in traces {
        text.push_str(&serde_json::to_string(event).expect("trace serializes"));
        text.push('\n');
    }
    fs::write(&trace_path, text).map_err(|source| io(&trace_path, source))?;
    Ok(meta)
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<(), CorpusError> {
    let bytes = serde_json::to_vec_pretty(value).expect("corpus types serialize");
    fs::write(path, bytes).map_err(|source| io(path, source))
}

/// Write canonical PCM16 mono 16 kHz.
pub fn write_wav(path: &Path, samples: &[f32]) -> Result<(), CorpusError> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec).map_err(|error| CorpusError::Wav {
        path: path.to_path_buf(),
        message: error.to_string(),
    })?;
    for &sample in samples {
        let value = (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
        writer
            .write_sample(value)
            .map_err(|error| CorpusError::Wav {
                path: path.to_path_buf(),
                message: error.to_string(),
            })?;
    }
    writer.finalize().map_err(|error| CorpusError::Wav {
        path: path.to_path_buf(),
        message: error.to_string(),
    })
}
