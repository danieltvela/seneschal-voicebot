//! Versioned ES/EN golden corpus, WER/CER scoring, barge-in/EOT reports and
//! regression budgets.
//!
//! Real consented recordings are never committed. A golden manifest can point
//! at audio files in a private immutable store (or omit `audio_path` entirely)
//! while still committing the corpus version, transcript references, model
//! hypotheses, consent metadata and SHA-256 hashes. Committed fixtures under
//! `fixtures/golden` are marked `synthetic: true` and are plumbing evidence
//! only, never human evaluation evidence.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::corpus::{AudioBundle, CoverageMatrix, sha256_hex, validate_corpus};
use crate::metrics::{
    CountRate, LatencyStats, RecordedProductionSummary, recorded_production_summary,
    wilson_interval,
};
use crate::types::{Consent, Language, Profile, Split};

/// Schema version for golden manifests, reports and budget files.
pub const GOLDEN_SCHEMA_VERSION: u32 = 1;

/// Reporting budget for "delayed" genuine interruption cancellation.
pub const BARGE_IN_STOP_BUDGET_MS: u64 = 600;

#[derive(Debug, Error)]
pub enum GoldenError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid JSON in {path}: {source}")]
    Json {
        path: std::path::PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("golden validation failed: {0}")]
    Invalid(String),
}

fn io(path: &Path, source: std::io::Error) -> GoldenError {
    GoldenError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T, GoldenError> {
    let bytes = fs::read(path).map_err(|source| io(path, source))?;
    serde_json::from_slice(&bytes).map_err(|source| GoldenError::Json {
        path: path.to_path_buf(),
        source,
    })
}

/// One recorded utterance/turn in the golden corpus.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoldenRecording {
    pub recording_id: String,
    pub split: Split,
    pub language: Language,
    pub profile: Profile,
    pub microphone_condition: String,
    /// Relative path under the golden corpus directory. Synthetic fixtures
    /// commit these; real recordings live in the private store and may leave
    /// this absent while still pinning `audio_sha256`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_path: Option<String>,
    /// SHA-256 of the canonical PCM16 mono 16 kHz WAV bytes.
    pub audio_sha256: String,
    pub duration_ms: u64,
    pub consent: Consent,
    /// Human/reference transcript used for WER/CER.
    pub transcript: String,
    /// One hypothesis per evaluated model/release.
    #[serde(default)]
    pub hypotheses: Vec<Hypothesis>,
    /// Barge-in/backchannel observations captured for this recording.
    #[serde(default)]
    pub barge_in: Vec<BargeInCase>,
    /// Optional cross-reference to an EOT corpus session id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eot_session_id: Option<String>,
}

/// ASR hypothesis for one pinned model/release.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hypothesis {
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_sha256: Option<String>,
    pub transcript: String,
}

/// Broad class of a barge-in observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BargeInKind {
    /// Real interruption that must cancel playback.
    GenuineInterruption,
    /// Short acknowledgement such as "mhm" that must not cancel.
    Backchannel,
    /// Neutral filler/noise that must not cancel.
    Filler,
    /// Non-speech noise that must not cancel.
    Noise,
}

impl BargeInKind {
    pub const ALL: [Self; 4] = [
        Self::GenuineInterruption,
        Self::Backchannel,
        Self::Filler,
        Self::Noise,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::GenuineInterruption => "genuine_interruption",
            Self::Backchannel => "backchannel",
            Self::Filler => "filler",
            Self::Noise => "noise",
        }
    }

    pub fn expected_cancel(self) -> bool {
        matches!(self, Self::GenuineInterruption)
    }
}

/// One barge-in observation with a ground-truth expectation and model output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BargeInCase {
    pub case_id: String,
    pub kind: BargeInKind,
    pub expected_cancel: bool,
    pub observed_cancel: bool,
    /// Time from reliable user onset to stopped audio, when observed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onset_to_stop_ms: Option<u64>,
    /// Model/release that emitted `observed_cancel`, when applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
}

/// Versioned golden corpus manifest (`golden.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoldenManifest {
    pub schema_version: u32,
    pub corpus_version: String,
    pub created_revision: String,
    pub split_policy: String,
    /// Where consented real audio is stored (normally a private immutable
    /// store outside git). Committed fixtures say synthetic-only.
    pub storage_policy: String,
    /// `true` for deterministic synthetic plumbing fixtures: reports must say
    /// INSUFFICIENT EVIDENCE and never claim these are human recordings.
    #[serde(default)]
    pub synthetic: bool,
    pub recordings: Vec<GoldenRecording>,
}

impl GoldenManifest {
    pub fn from_path(dir: &Path) -> Result<Self, GoldenError> {
        read_json(&dir.join("golden.json"))
    }
}

/// Validate a golden manifest. When `dir` is supplied, any present
/// `audio_path` is hashed and checked against `audio_sha256`.
pub fn validate_golden(
    manifest: &GoldenManifest,
    dir: Option<&Path>,
    require_complete: bool,
) -> Result<(), GoldenError> {
    let mut problems = Vec::new();
    if manifest.schema_version != GOLDEN_SCHEMA_VERSION {
        problems.push(format!(
            "golden schema {} != {GOLDEN_SCHEMA_VERSION}",
            manifest.schema_version
        ));
    }
    if manifest.corpus_version.trim().is_empty() {
        problems.push("corpus_version is empty".to_string());
    }
    if manifest.storage_policy.trim().is_empty() {
        problems.push("storage_policy is empty".to_string());
    }
    if manifest.recordings.is_empty() {
        problems.push("manifest has no recordings".to_string());
    }
    let mut ids = HashSet::new();
    let mut case_ids = HashSet::new();
    for recording in &manifest.recordings {
        let id = &recording.recording_id;
        if id.trim().is_empty() || !ids.insert(id.clone()) {
            problems.push(format!("empty or duplicate recording id '{id}'"));
        }
        if recording.microphone_condition.trim().is_empty() {
            problems.push(format!("'{id}': microphone_condition is empty"));
        }
        if !recording.consent.granted
            || recording.consent.participant_id.trim().is_empty()
            || recording.consent.basis.trim().is_empty()
        {
            problems.push(format!("'{id}': consent provenance is incomplete"));
        }
        if recording.audio_sha256.len() != 64
            || !recording
                .audio_sha256
                .chars()
                .all(|c| c.is_ascii_hexdigit())
        {
            problems.push(format!("'{id}': audio_sha256 is not a hex SHA-256"));
        }
        if recording.transcript.trim().is_empty() {
            problems.push(format!("'{id}': reference transcript is empty"));
        }
        if recording.duration_ms == 0 {
            problems.push(format!("'{id}': duration_ms must be positive"));
        }
        let mut models = HashSet::new();
        for hypothesis in &recording.hypotheses {
            if hypothesis.model_id.trim().is_empty() {
                problems.push(format!("'{id}': hypothesis model_id is empty"));
            }
            if !models.insert(hypothesis.model_id.clone()) {
                problems.push(format!(
                    "'{id}': duplicate hypothesis for model '{}'",
                    hypothesis.model_id
                ));
            }
            if let Some(sha) = &hypothesis.model_sha256
                && (sha.len() != 64 || !sha.chars().all(|c| c.is_ascii_hexdigit()))
            {
                problems.push(format!(
                    "'{id}': model_sha256 for '{}' is not a hex SHA-256",
                    hypothesis.model_id
                ));
            }
        }
        for case in &recording.barge_in {
            if case.case_id.trim().is_empty() || !case_ids.insert(case.case_id.clone()) {
                problems.push(format!(
                    "'{id}': empty or duplicate barge-in case id '{}'",
                    case.case_id
                ));
            }
            if case.expected_cancel != case.kind.expected_cancel() {
                problems.push(format!(
                    "'{id}': barge-in case '{}' expected_cancel={} disagrees with kind '{}'",
                    case.case_id,
                    case.expected_cancel,
                    case.kind.as_str()
                ));
            }
        }
        if let (Some(audio_path), Some(dir)) = (&recording.audio_path, dir) {
            let path = dir.join(audio_path);
            match fs::read(&path) {
                Ok(bytes) => {
                    let actual = sha256_hex(&bytes);
                    if actual != recording.audio_sha256.to_ascii_lowercase() {
                        problems.push(format!(
                            "'{id}': audio SHA-256 mismatch at {} (expected {}, got {})",
                            path.display(),
                            recording.audio_sha256,
                            actual
                        ));
                    }
                }
                Err(error) => problems.push(format!(
                    "'{id}': cannot read audio {}: {error}",
                    path.display()
                )),
            }
        }
    }
    if require_complete {
        problems.extend(required_golden_coverage_missing(manifest));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(GoldenError::Invalid(problems.join("; ")))
    }
}

/// Coverage required by release/nightly real-corpus mode: ES and EN, both
/// profiles, at least two microphone/noise conditions, every barge-in kind,
/// and both synthetic/private audio hash provenance.
pub fn required_golden_coverage_missing(manifest: &GoldenManifest) -> Vec<String> {
    let mut languages = HashSet::new();
    let mut profiles = HashSet::new();
    let mut microphones = HashSet::new();
    let mut kinds = HashSet::new();
    for recording in &manifest.recordings {
        languages.insert(recording.language);
        profiles.insert(recording.profile);
        microphones.insert(recording.microphone_condition.clone());
        for case in &recording.barge_in {
            kinds.insert(case.kind);
        }
    }
    let mut missing = Vec::new();
    for language in [Language::Es, Language::En] {
        if !languages.contains(&language) {
            missing.push(format!("missing language '{}'", language.as_str()));
        }
        for profile in Profile::ALL {
            if !manifest
                .recordings
                .iter()
                .any(|recording| recording.language == language && recording.profile == profile)
            {
                missing.push(format!(
                    "missing golden coverage cell '{}/{}'",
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
    if microphones.len() < 2 {
        missing.push("need at least two microphone/noise conditions".to_string());
    }
    for kind in BargeInKind::ALL {
        if !kinds.contains(&kind) {
            missing.push(format!("missing barge-in kind '{}'", kind.as_str()));
        }
    }
    missing
}

/// Token/character-level error rate with a Wilson 95% interval.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ErrorRate {
    pub errors: u64,
    pub reference_units: u64,
    pub rate: f64,
    pub wilson_low: f64,
    pub wilson_high: f64,
}

impl ErrorRate {
    pub fn new(errors: u64, reference_units: u64) -> Self {
        let rate = if reference_units == 0 {
            0.0
        } else {
            errors as f64 / reference_units as f64
        };
        let (wilson_low, wilson_high) = wilson_interval(errors, reference_units);
        Self {
            errors,
            reference_units,
            rate,
            wilson_low,
            wilson_high,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct EditOps {
    substitutions: u64,
    deletions: u64,
    insertions: u64,
}

impl EditOps {
    fn total(self) -> u64 {
        self.substitutions + self.deletions + self.insertions
    }
}

fn levenshtein_ops<T: PartialEq>(reference: &[T], hypothesis: &[T]) -> EditOps {
    let n = reference.len();
    let m = hypothesis.len();
    let mut dp = vec![vec![(0u64, EditOps::default()); m + 1]; n + 1];
    for (i, row) in dp.iter_mut().enumerate().skip(1) {
        row[0] = (
            i as u64,
            EditOps {
                deletions: i as u64,
                ..EditOps::default()
            },
        );
    }
    for (j, cell) in dp[0].iter_mut().enumerate().skip(1) {
        *cell = (
            j as u64,
            EditOps {
                insertions: j as u64,
                ..EditOps::default()
            },
        );
    }
    for i in 1..=n {
        for j in 1..=m {
            if reference[i - 1] == hypothesis[j - 1] {
                dp[i][j] = dp[i - 1][j - 1];
            } else {
                let diagonal = dp[i - 1][j - 1];
                let delete_ref = dp[i - 1][j];
                let insert_hyp = dp[i][j - 1];
                let mut best = diagonal;
                if delete_ref.0 < best.0 {
                    best = delete_ref;
                }
                if insert_hyp.0 < best.0 {
                    best = insert_hyp;
                }
                let ops = if best.0 == diagonal.0 {
                    EditOps {
                        substitutions: diagonal.1.substitutions + 1,
                        ..diagonal.1
                    }
                } else if best.0 == delete_ref.0 {
                    EditOps {
                        deletions: delete_ref.1.deletions + 1,
                        ..delete_ref.1
                    }
                } else {
                    EditOps {
                        insertions: insert_hyp.1.insertions + 1,
                        ..insert_hyp.1
                    }
                };
                dp[i][j] = (best.0 + 1, ops);
            }
        }
    }
    dp[n][m].1
}

/// Lowercase, strip punctuation to spaces and collapse whitespace.
pub fn normalize_transcript(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.to_lowercase().chars() {
        if ch.is_alphanumeric() {
            if pending_space && !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
            out.push(ch);
        } else {
            pending_space = true;
        }
    }
    out
}

fn text_units(text: &str) -> (Vec<String>, Vec<char>) {
    let normalized = normalize_transcript(text);
    let words: Vec<String> = normalized.split_whitespace().map(str::to_string).collect();
    let chars: Vec<char> = normalized.chars().filter(|c| !c.is_whitespace()).collect();
    (words, chars)
}

#[derive(Debug, Clone, Default)]
struct ScoreAccumulator {
    recordings: u64,
    word_errors: u64,
    reference_words: u64,
    word_subs: u64,
    word_dels: u64,
    word_ins: u64,
    char_errors: u64,
    reference_chars: u64,
    exact_matches: u64,
}

impl ScoreAccumulator {
    fn add(&mut self, reference: &str, hypothesis: &str) {
        let (ref_words, _) = text_units(reference);
        let (hyp_words, _) = text_units(hypothesis);
        let word_ops = levenshtein_ops(&ref_words, &hyp_words);
        let (_, ref_chars) = text_units(reference);
        let (_, hyp_chars) = text_units(hypothesis);
        let char_ops = levenshtein_ops(&ref_chars, &hyp_chars);

        self.recordings += 1;
        self.word_errors += word_ops.total();
        self.reference_words += ref_words.len() as u64;
        self.word_subs += word_ops.substitutions;
        self.word_dels += word_ops.deletions;
        self.word_ins += word_ops.insertions;
        self.char_errors += char_ops.total();
        self.reference_chars += ref_chars.len() as u64;
        if ref_words == hyp_words {
            self.exact_matches += 1;
        }
    }

    fn finish(self, model_id: String, model_sha256: Option<String>) -> TranscriptScore {
        TranscriptScore {
            model_id,
            model_sha256,
            recordings: self.recordings,
            reference_words: self.reference_words,
            word_substitutions: self.word_subs,
            word_deletions: self.word_dels,
            word_insertions: self.word_ins,
            wer: ErrorRate::new(self.word_errors, self.reference_words),
            cer: ErrorRate::new(self.char_errors, self.reference_chars),
            exact_match: CountRate::new(self.exact_matches, self.recordings),
        }
    }
}

/// Per-model ASR accuracy summary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptScore {
    pub model_id: String,
    pub model_sha256: Option<String>,
    pub recordings: u64,
    pub reference_words: u64,
    pub word_substitutions: u64,
    pub word_deletions: u64,
    pub word_insertions: u64,
    pub wer: ErrorRate,
    pub cer: ErrorRate,
    pub exact_match: CountRate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BargeInKindSummary {
    pub cases: u64,
    pub cancelled: CountRate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BargeInSummary {
    pub total_cases: u64,
    /// Genuine interruption cancellation rate (successes = cancelled).
    pub genuine_interruption_cancel: CountRate,
    /// Genuine interruptions that were suppressed (`observed_cancel=false`)
    /// or stopped slower than [`BARGE_IN_STOP_BUDGET_MS`].
    pub genuine_suppressed_or_delayed: CountRate,
    /// Non-genuine vocalisations (backchannel/filler/noise) that wrongly
    /// cancelled playback.
    pub non_genuine_false_cancel: CountRate,
    pub onset_to_stop: LatencyStats,
    pub by_kind: BTreeMap<String, BargeInKindSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EotReport {
    pub sessions: usize,
    pub hold_pauses: u64,
    pub eot_pauses: u64,
    pub false_cut: CountRate,
    pub potential_false_respond: Option<CountRate>,
    pub recorded_production: RecordedProductionSummary,
    pub asr_final_latency: LatencyStats,
    pub coverage: CoverageMatrix,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceStatus {
    /// Deterministic synthetic fixture: validates format/plumbing only.
    SyntheticFixture,
    /// Real/private corpus supplied and coverage complete.
    Evaluated,
    /// Real corpus supplied but coverage/evidence has gaps.
    InsufficientEvidence,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoldenCoverage {
    pub recordings: usize,
    pub languages: BTreeMap<String, usize>,
    pub profiles: BTreeMap<String, usize>,
    pub microphone_conditions: usize,
    pub barge_in_cases: usize,
    /// Number of per-model ASR hypothesis transcript entries supplied.
    pub model_hypotheses: usize,
    pub missing: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GoldenReport {
    pub schema_version: u32,
    pub corpus_version: String,
    pub evidence: EvidenceStatus,
    pub coverage: GoldenCoverage,
    pub transcript_scores: Vec<TranscriptScore>,
    pub barge_in: BargeInSummary,
    pub eot: Option<EotReport>,
}

fn summarize_barge_in(recordings: &[GoldenRecording]) -> BargeInSummary {
    let mut total_cases = 0u64;
    let mut genuine_total = 0u64;
    let mut genuine_cancelled = 0u64;
    let mut genuine_suppressed_or_delayed = 0u64;
    let mut non_genuine_total = 0u64;
    let mut non_genuine_cancelled = 0u64;
    let mut stop_latencies = Vec::new();
    let mut by_kind: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    for recording in recordings {
        for case in &recording.barge_in {
            total_cases += 1;
            let entry = by_kind.entry(case.kind.as_str().to_string()).or_default();
            entry.0 += 1;
            if case.observed_cancel {
                entry.1 += 1;
            }
            if case.kind == BargeInKind::GenuineInterruption {
                genuine_total += 1;
                if case.observed_cancel {
                    genuine_cancelled += 1;
                    if let Some(ms) = case.onset_to_stop_ms {
                        stop_latencies.push(ms);
                    }
                }
                let delayed = case
                    .onset_to_stop_ms
                    .is_some_and(|ms| ms > BARGE_IN_STOP_BUDGET_MS);
                if !case.observed_cancel || delayed {
                    genuine_suppressed_or_delayed += 1;
                }
            } else {
                non_genuine_total += 1;
                if case.observed_cancel {
                    non_genuine_cancelled += 1;
                }
            }
        }
    }
    BargeInSummary {
        total_cases,
        genuine_interruption_cancel: CountRate::new(genuine_cancelled, genuine_total),
        genuine_suppressed_or_delayed: CountRate::new(genuine_suppressed_or_delayed, genuine_total),
        non_genuine_false_cancel: CountRate::new(non_genuine_cancelled, non_genuine_total),
        onset_to_stop: LatencyStats::from_samples(stop_latencies, 0),
        by_kind: by_kind
            .into_iter()
            .map(|(kind, (total, cancelled))| {
                (
                    kind,
                    BargeInKindSummary {
                        cases: total,
                        cancelled: CountRate::new(cancelled, total),
                    },
                )
            })
            .collect(),
    }
}

fn summarize_eot(corpus: &[AudioBundle]) -> EotReport {
    let coverage = CoverageMatrix::from_sessions(corpus);
    let recorded_production = recorded_production_summary(corpus);
    let mut hold_pauses = 0u64;
    let mut eot_pauses = 0u64;
    let mut false_cuts = 0u64;
    let mut potential = 0u64;
    let mut potential_known = false;
    for bundle in corpus {
        let traces = &bundle.traces;
        let has_final = !crate::baseline::recorded_finals(traces).is_empty();
        for turn in &bundle.labels.turns {
            for pause in &turn.pauses {
                let candidate = crate::types::Candidate {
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
                match pause.label {
                    crate::types::PauseLabel::Hold => {
                        hold_pauses += 1;
                        let final_for_pause =
                            crate::baseline::production_final_for_candidate(&candidate, traces);
                        if matches!(
                            crate::baseline::production_outcome(&candidate, traces),
                            crate::baseline::ProductionOutcome::FalseCut
                        ) {
                            false_cuts += 1;
                            potential_known |= has_final;
                            if let Some(final_) = final_for_pause
                                && final_.receipt_sample <= candidate.pause_end_sample
                            {
                                potential += 1;
                            }
                        }
                    }
                    crate::types::PauseLabel::Eot => eot_pauses += 1,
                }
            }
        }
    }
    EotReport {
        sessions: corpus.len(),
        hold_pauses,
        eot_pauses,
        false_cut: CountRate::new(false_cuts, hold_pauses),
        potential_false_respond: potential_known.then(|| CountRate::new(potential, false_cuts)),
        recorded_production,
        asr_final_latency: recorded_production_summary(corpus).asr_final_latency,
        coverage,
    }
}

/// Build the complete golden report. `eot_corpus` is optional; when supplied
/// it contributes recorded-production false-cut/potential-false-respond/EOT
/// metrics with Wilson intervals.
pub fn build_golden_report(
    manifest: &GoldenManifest,
    eot_corpus: Option<&[AudioBundle]>,
) -> GoldenReport {
    let missing = required_golden_coverage_missing(manifest);
    let mut languages: BTreeMap<String, usize> = BTreeMap::new();
    let mut profiles: BTreeMap<String, usize> = BTreeMap::new();
    let mut microphones = HashSet::new();
    let mut barge_in_cases = 0usize;
    let mut model_hypotheses = 0usize;
    let mut model_hashes: BTreeMap<String, HashSet<String>> = BTreeMap::new();
    let mut overall: BTreeMap<String, ScoreAccumulator> = BTreeMap::new();
    let mut by_language: BTreeMap<(String, String), ScoreAccumulator> = BTreeMap::new();
    let mut models_seen: HashSet<String> = HashSet::new();

    for recording in &manifest.recordings {
        *languages
            .entry(recording.language.as_str().to_string())
            .or_default() += 1;
        *profiles
            .entry(recording.profile.as_str().to_string())
            .or_default() += 1;
        microphones.insert(recording.microphone_condition.clone());
        barge_in_cases += recording.barge_in.len();
        for hypothesis in &recording.hypotheses {
            model_hypotheses += 1;
            models_seen.insert(hypothesis.model_id.clone());
            if let Some(sha) = &hypothesis.model_sha256 {
                model_hashes
                    .entry(hypothesis.model_id.clone())
                    .or_default()
                    .insert(sha.to_ascii_lowercase());
            }
            overall
                .entry(hypothesis.model_id.clone())
                .or_default()
                .add(&recording.transcript, &hypothesis.transcript);
            by_language
                .entry((
                    hypothesis.model_id.clone(),
                    recording.language.as_str().to_string(),
                ))
                .or_default()
                .add(&recording.transcript, &hypothesis.transcript);
        }
    }

    let transcript_scores: Vec<TranscriptScore> = overall
        .into_iter()
        .map(|(model_id, accumulator)| {
            let hash_set = model_hashes.remove(&model_id).unwrap_or_default();
            let model_sha256 = if hash_set.len() == 1 {
                hash_set.into_iter().next()
            } else {
                None
            };
            accumulator.finish(model_id, model_sha256)
        })
        .collect();

    let _ = by_language;

    let evidence = if manifest.synthetic {
        EvidenceStatus::SyntheticFixture
    } else if missing.is_empty() && !manifest.recordings.is_empty() {
        EvidenceStatus::Evaluated
    } else {
        EvidenceStatus::InsufficientEvidence
    };

    GoldenReport {
        schema_version: GOLDEN_SCHEMA_VERSION,
        corpus_version: manifest.corpus_version.clone(),
        evidence,
        coverage: GoldenCoverage {
            recordings: manifest.recordings.len(),
            languages,
            profiles,
            microphone_conditions: microphones.len(),
            barge_in_cases,
            model_hypotheses,
            missing,
        },
        transcript_scores,
        barge_in: summarize_barge_in(&manifest.recordings),
        eot: eot_corpus.map(summarize_eot),
    }
}

/// Render the golden report as Markdown for release/nightly artifacts.
pub fn render_golden_report(report: &GoldenReport) -> String {
    let mut lines = vec![
        "# Voice quality golden report".to_string(),
        String::new(),
        format!(
            "Corpus version: `{}` (schema v{})",
            report.corpus_version, report.schema_version
        ),
        format!("Evidence status: `{:?}`", report.evidence),
        String::new(),
        "## Coverage".to_string(),
        String::new(),
        format!("- Recordings: {}", report.coverage.recordings),
        format!("- Languages: {:?}", report.coverage.languages),
        format!("- Profiles: {:?}", report.coverage.profiles),
        format!(
            "- Microphone/noise conditions: {}",
            report.coverage.microphone_conditions
        ),
        format!("- Barge-in cases: {}", report.coverage.barge_in_cases),
        format!("- Model hypotheses: {}", report.coverage.model_hypotheses),
    ];
    if report.coverage.missing.is_empty() {
        lines.push("- Coverage gaps: none".to_string());
    } else {
        lines.push("- Coverage gaps (not zero error):".to_string());
        for gap in &report.coverage.missing {
            lines.push(format!("  - {gap}"));
        }
    }
    lines.extend([String::new(), "## ASR WER/CER".to_string(), String::new()]);
    if report.transcript_scores.is_empty() {
        lines.push(
            "No model hypotheses supplied. WER/CER cannot be computed without pinned ASR \
             outputs, so model accuracy is absent rather than zero error."
                .to_string(),
        );
    } else {
        lines.push(
            "| Model | n | WER (Wilson 95%) | CER (Wilson 95%) | Exact match (Wilson 95%) |"
                .to_string(),
        );
        lines.push("|---|---|---|---|---|".to_string());
        for score in &report.transcript_scores {
            lines.push(format!(
                "| {} | {} | {:.3} [{:.3}, {:.3}] | {:.3} [{:.3}, {:.3}] | {:.3} [{:.3}, {:.3}] ({} / {}) |",
                score.model_id,
                score.recordings,
                score.wer.rate,
                score.wer.wilson_low,
                score.wer.wilson_high,
                score.cer.rate,
                score.cer.wilson_low,
                score.cer.wilson_high,
                score.exact_match.rate,
                score.exact_match.wilson_low,
                score.exact_match.wilson_high,
                score.exact_match.successes,
                score.exact_match.total,
            ));
        }
    }
    let barge = &report.barge_in;
    lines.extend([
        String::new(),
        "## Barge-in / backchannel".to_string(),
        String::new(),
        format!("- Cases: {}", barge.total_cases),
        format!(
            "- Genuine interruption cancelled: {}/{} = {:.3} [{:.3}, {:.3}]",
            barge.genuine_interruption_cancel.successes,
            barge.genuine_interruption_cancel.total,
            barge.genuine_interruption_cancel.rate,
            barge.genuine_interruption_cancel.wilson_low,
            barge.genuine_interruption_cancel.wilson_high,
        ),
        format!(
            "- Genuine suppressed/delayed (>{} ms): {}/{} = {:.3} [{:.3}, {:.3}]",
            BARGE_IN_STOP_BUDGET_MS,
            barge.genuine_suppressed_or_delayed.successes,
            barge.genuine_suppressed_or_delayed.total,
            barge.genuine_suppressed_or_delayed.rate,
            barge.genuine_suppressed_or_delayed.wilson_low,
            barge.genuine_suppressed_or_delayed.wilson_high,
        ),
        format!(
            "- Non-genuine false cancel: {}/{} = {:.3} [{:.3}, {:.3}]",
            barge.non_genuine_false_cancel.successes,
            barge.non_genuine_false_cancel.total,
            barge.non_genuine_false_cancel.rate,
            barge.non_genuine_false_cancel.wilson_low,
            barge.non_genuine_false_cancel.wilson_high,
        ),
        format!(
            "- Onset to stop latency: p50={:?} p95={:?} (n={})",
            barge.onset_to_stop.p50_ms, barge.onset_to_stop.p95_ms, barge.onset_to_stop.count
        ),
    ]);
    for (kind, summary) in &barge.by_kind {
        lines.push(format!(
            "- {kind}: {}/{} cancelled = {:.3} [{:.3}, {:.3}]",
            summary.cancelled.successes,
            summary.cancelled.total,
            summary.cancelled.rate,
            summary.cancelled.wilson_low,
            summary.cancelled.wilson_high,
        ));
    }
    lines.extend([
        String::new(),
        "## EOT / false cut".to_string(),
        String::new(),
    ]);
    match &report.eot {
        Some(eot) => {
            lines.push(format!(
                "- Sessions: {}; hold pauses: {}; EOT pauses: {}",
                eot.sessions, eot.hold_pauses, eot.eot_pauses
            ));
            lines.push(format!(
                "- False cut: {}/{} = {:.3} [{:.3}, {:.3}]",
                eot.false_cut.successes,
                eot.false_cut.total,
                eot.false_cut.rate,
                eot.false_cut.wilson_low,
                eot.false_cut.wilson_high,
            ));
            match eot.potential_false_respond {
                Some(rate) => lines.push(format!(
                    "- Potential false respond: {}/{} = {:.3} [{:.3}, {:.3}]",
                    rate.successes, rate.total, rate.rate, rate.wilson_low, rate.wilson_high,
                )),
                None => lines.push(
                    "- Potential false respond: unknown (no recorded final evidence)".to_string(),
                ),
            }
            lines.push(format!(
                "- ASR-final latency: p50={:?} p95={:?} (n={}, missing={})",
                eot.asr_final_latency.p50_ms,
                eot.asr_final_latency.p95_ms,
                eot.asr_final_latency.count,
                eot.asr_final_latency.missing,
            ));
        }
        None => lines.push("No EOT corpus supplied for this report.".to_string()),
    }
    lines.extend([String::new(), "## Result".to_string(), String::new()]);
    match report.evidence {
        EvidenceStatus::SyntheticFixture => lines.push(
            "**INSUFFICIENT EVIDENCE (synthetic fixture).** This validates manifest, hash, \
             WER/CER, Wilson-interval and budget plumbing only. It is not human-recorded \
             evaluation evidence."
                .to_string(),
        ),
        EvidenceStatus::InsufficientEvidence => lines.push(
            "**INSUFFICIENT EVIDENCE.** Coverage or provenance gaps prevent a release claim."
                .to_string(),
        ),
        EvidenceStatus::Evaluated => lines.push(
            "Coverage matrix complete for the supplied real/private corpus. Compare against \
             the configured regression budgets before promoting defaults."
                .to_string(),
        ),
    }
    lines.join("\n") + "\n"
}

/// One model's regression budgets. Missing fields do not gate.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelBudget {
    #[serde(default)]
    pub max_wer: Option<f64>,
    #[serde(default)]
    pub max_cer: Option<f64>,
    #[serde(default)]
    pub min_exact_match_rate: Option<f64>,
    #[serde(default)]
    pub min_genuine_interruption_cancel_rate: Option<f64>,
    #[serde(default)]
    pub max_genuine_suppressed_or_delayed_rate: Option<f64>,
    #[serde(default)]
    pub max_backchannel_false_cancel_rate: Option<f64>,
    #[serde(default)]
    pub max_eot_false_cut_rate: Option<f64>,
    #[serde(default)]
    pub max_potential_false_respond_rate: Option<f64>,
    #[serde(default)]
    pub max_onset_to_stop_p50_ms: Option<u64>,
    #[serde(default)]
    pub max_onset_to_stop_p95_ms: Option<u64>,
}

/// Versioned regression budgets (`scripts/voice-quality-budgets.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualityBudgets {
    pub schema_version: u32,
    #[serde(default)]
    pub default: ModelBudget,
    #[serde(default)]
    pub models: BTreeMap<String, ModelBudget>,
}

impl QualityBudgets {
    pub fn from_path(path: &Path) -> Result<Self, GoldenError> {
        let budgets: Self = read_json(path)?;
        if budgets.schema_version != GOLDEN_SCHEMA_VERSION {
            return Err(GoldenError::Invalid(format!(
                "budget schema {} != {GOLDEN_SCHEMA_VERSION}",
                budgets.schema_version
            )));
        }
        Ok(budgets)
    }
}

/// Check a golden report against regression budgets. Returns every violation
/// with the observed and allowed values; an empty list means pass.
pub fn check_quality_budgets(report: &GoldenReport, budgets: &QualityBudgets) -> Vec<String> {
    let mut failures = Vec::new();
    fn check(failures: &mut Vec<String>, label: &str, observed: f64, allowed: f64, upper: bool) {
        let ok = if upper {
            observed <= allowed
        } else {
            observed >= allowed
        };
        if !ok {
            failures.push(format!(
                "{label}: observed {observed:.4}, allowed {} {allowed:.4}",
                if upper { "<=" } else { ">=" }
            ));
        }
    }
    for score in &report.transcript_scores {
        let budget = budgets
            .models
            .get(&score.model_id)
            .unwrap_or(&budgets.default);
        if let Some(max) = budget.max_wer {
            check(
                &mut failures,
                &format!("{} WER", score.model_id),
                score.wer.rate,
                max,
                true,
            );
        }
        if let Some(max) = budget.max_cer {
            check(
                &mut failures,
                &format!("{} CER", score.model_id),
                score.cer.rate,
                max,
                true,
            );
        }
        if let Some(min) = budget.min_exact_match_rate {
            check(
                &mut failures,
                &format!("{} exact match", score.model_id),
                score.exact_match.rate,
                min,
                false,
            );
        }
    }
    let barge = &report.barge_in;
    let budget = &budgets.default;
    // Empty denominators are missing evidence, not zero error: never gate a
    // rate without observations.
    if let Some(min) = budget.min_genuine_interruption_cancel_rate
        && barge.genuine_interruption_cancel.total > 0
    {
        check(
            &mut failures,
            "genuine interruption cancel",
            barge.genuine_interruption_cancel.rate,
            min,
            false,
        );
    }
    if let Some(max) = budget.max_genuine_suppressed_or_delayed_rate
        && barge.genuine_suppressed_or_delayed.total > 0
    {
        check(
            &mut failures,
            "genuine suppressed/delayed",
            barge.genuine_suppressed_or_delayed.rate,
            max,
            true,
        );
    }
    if let Some(max) = budget.max_backchannel_false_cancel_rate
        && barge.non_genuine_false_cancel.total > 0
    {
        check(
            &mut failures,
            "non-genuine false cancel",
            barge.non_genuine_false_cancel.rate,
            max,
            true,
        );
    }
    if let Some(max) = budget.max_onset_to_stop_p50_ms
        && let Some(observed) = barge.onset_to_stop.p50_ms
        && observed > max
    {
        failures.push(format!(
            "onset-to-stop p50: observed {observed}ms, allowed <= {max}ms"
        ));
    }
    if let Some(max) = budget.max_onset_to_stop_p95_ms
        && let Some(observed) = barge.onset_to_stop.p95_ms
        && observed > max
    {
        failures.push(format!(
            "onset-to-stop p95: observed {observed}ms, allowed <= {max}ms"
        ));
    }
    if let Some(eot) = &report.eot {
        if let Some(max) = budget.max_eot_false_cut_rate
            && eot.false_cut.total > 0
        {
            check(
                &mut failures,
                "EOT false cut",
                eot.false_cut.rate,
                max,
                true,
            );
        }
        if let Some(max) = budget.max_potential_false_respond_rate
            && let Some(rate) = eot.potential_false_respond
            && rate.total > 0
        {
            check(
                &mut failures,
                "potential false respond",
                rate.rate,
                max,
                true,
            );
        }
    }
    failures
}

/// EOT corpus directory helper: load an optional standard corpus next to the
/// golden manifest. Returns `Ok(None)` when `corpus.json` is absent.
pub fn load_optional_eot_corpus(dir: &Path) -> Result<Option<Vec<AudioBundle>>, GoldenError> {
    if !dir.join("corpus.json").exists() {
        return Ok(None);
    }
    let corpus = crate::corpus::load_corpus(dir)
        .map_err(|error| GoldenError::Invalid(format!("EOT corpus validation failed: {error}")))?;
    validate_corpus(&corpus.manifest, &corpus.sessions, false)
        .map_err(|error| GoldenError::Invalid(error.to_string()))?;
    Ok(Some(corpus.sessions))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_strips_punctuation_and_case() {
        assert_eq!(
            normalize_transcript("  ¡Hola, MUNDO!  ¿Qué tal?  "),
            "hola mundo qué tal"
        );
    }

    #[test]
    fn edit_ops_count_substitutions_deletions_insertions() {
        let ops = levenshtein_ops(&["a", "b", "c"], &["a", "x", "c", "d"]);
        assert_eq!(ops.substitutions, 1);
        assert_eq!(ops.deletions, 0);
        assert_eq!(ops.insertions, 1);
        assert_eq!(ops.total(), 2);
        let ops = levenshtein_ops(&["a", "b"], &["a"]);
        assert_eq!(ops.deletions, 1);
        assert_eq!(ops.total(), 1);
    }

    #[test]
    fn wer_cer_and_wilson_intervals_are_reported() {
        let manifest = GoldenManifest {
            schema_version: GOLDEN_SCHEMA_VERSION,
            corpus_version: "test-v1".into(),
            created_revision: "test".into(),
            split_policy: "group".into(),
            storage_policy: "synthetic".into(),
            synthetic: true,
            recordings: vec![GoldenRecording {
                recording_id: "es-1".into(),
                split: Split::Test,
                language: Language::Es,
                profile: Profile::Command,
                microphone_condition: "headset".into(),
                audio_path: None,
                audio_sha256: "0".repeat(64),
                duration_ms: 1_000,
                consent: Consent {
                    granted: true,
                    participant_id: "synthetic".into(),
                    basis: "synthetic".into(),
                },
                transcript: "hola mundo".into(),
                hypotheses: vec![Hypothesis {
                    model_id: "model-a".into(),
                    model_sha256: None,
                    transcript: "hola mundo".into(),
                }],
                barge_in: Vec::new(),
                eot_session_id: None,
            }],
        };
        let report = build_golden_report(&manifest, None);
        assert_eq!(report.evidence, EvidenceStatus::SyntheticFixture);
        let score = &report.transcript_scores[0];
        assert_eq!(score.wer.rate, 0.0);
        assert_eq!(score.cer.rate, 0.0);
        assert_eq!(score.exact_match.successes, 1);
        assert_eq!(score.exact_match.total, 1);
        assert_eq!(score.wer.wilson_low, 0.0);
        assert!(score.wer.wilson_high > 0.0);
    }

    #[test]
    fn barge_in_metrics_use_wilson_intervals_and_genuine_denominator() {
        let manifest = GoldenManifest {
            schema_version: GOLDEN_SCHEMA_VERSION,
            corpus_version: "test-v1".into(),
            created_revision: "test".into(),
            split_policy: "group".into(),
            storage_policy: "synthetic".into(),
            synthetic: true,
            recordings: vec![GoldenRecording {
                recording_id: "es-1".into(),
                split: Split::Test,
                language: Language::Es,
                profile: Profile::Conversation,
                microphone_condition: "headset".into(),
                audio_path: None,
                audio_sha256: "0".repeat(64),
                duration_ms: 1_000,
                consent: Consent {
                    granted: true,
                    participant_id: "synthetic".into(),
                    basis: "synthetic".into(),
                },
                transcript: "hola".into(),
                hypotheses: Vec::new(),
                barge_in: vec![
                    BargeInCase {
                        case_id: "g1".into(),
                        kind: BargeInKind::GenuineInterruption,
                        expected_cancel: true,
                        observed_cancel: true,
                        onset_to_stop_ms: Some(120),
                        model_id: None,
                    },
                    BargeInCase {
                        case_id: "g2".into(),
                        kind: BargeInKind::GenuineInterruption,
                        expected_cancel: true,
                        observed_cancel: false,
                        onset_to_stop_ms: None,
                        model_id: None,
                    },
                    BargeInCase {
                        case_id: "b1".into(),
                        kind: BargeInKind::Backchannel,
                        expected_cancel: false,
                        observed_cancel: true,
                        onset_to_stop_ms: None,
                        model_id: None,
                    },
                    BargeInCase {
                        case_id: "f1".into(),
                        kind: BargeInKind::Filler,
                        expected_cancel: false,
                        observed_cancel: false,
                        onset_to_stop_ms: None,
                        model_id: None,
                    },
                ],
                eot_session_id: None,
            }],
        };
        let report = build_golden_report(&manifest, None);
        let barge = &report.barge_in;
        assert_eq!(barge.genuine_interruption_cancel.successes, 1);
        assert_eq!(barge.genuine_interruption_cancel.total, 2);
        assert_eq!(barge.genuine_suppressed_or_delayed.successes, 1);
        assert_eq!(barge.non_genuine_false_cancel.successes, 1);
        assert_eq!(barge.non_genuine_false_cancel.total, 2);
        assert_eq!(barge.onset_to_stop.p50_ms, Some(120));
        assert!(barge.genuine_interruption_cancel.wilson_low < 0.5);
    }
}
