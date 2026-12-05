//! Passive EOT corpus capture tap (issue #42).
//!
//! Recording is **off unless every setting and an explicit consent marker are
//! present**. The tap receives the exact 16 kHz mono signal consumed by STT
//! and writes it on a streaming worker so the capture loop never blocks on
//! disk I/O. No credentials or transcript text are serialized.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};

use anyhow::{Context, Result, bail};
use seneschal_eot::recorder::{RecordedSession, RecordingError, WavRecorder};
use seneschal_eot::types::{
    Consent, EffectiveConfig, Language, Profile, SAMPLE_RATE, SCHEMA_VERSION, SessionMeta, Split,
};

const DEFAULT_MAX_MINUTES: u64 = 10;

/// Bounded chunk queue between the capture loop and the disk writer. At the
/// typical 100 ms capture chunk this is ~6 s of slack before dropping.
const WRITE_QUEUE_CHUNKS: usize = 64;

type WriterHandle = JoinHandle<Result<WavRecorder, RecordingError>>;

/// One enabled passive recording.
///
/// The microphone path only does a non-blocking `try_send`; a dedicated writer
/// thread owns the WAV encoder. A full queue is accounted as dropped samples
/// and invalidates the session instead of stalling audio capture.
pub struct EotCapture {
    tx: SyncSender<Vec<f32>>,
    writer: Option<WriterHandle>,
    dropped: u64,
    settings: CaptureSettings,
}

struct CaptureSettings {
    corpus_dir: PathBuf,
    session_id: String,
    split: Split,
    language: Language,
    profile: Profile,
    microphone_condition: String,
    consent: Consent,
    config: EffectiveConfig,
    app_revision: String,
    service_version: String,
}

impl EotCapture {
    /// Build the tap from the environment. `Ok(None)` means recording is off.
    ///
    /// In recording mode every required value is mandatory: a missing consent
    /// marker or incomplete configuration is a hard startup error, never a
    /// silent default.
    pub fn from_env() -> Result<Option<Self>> {
        if !env_flag("EOT_RECORDING_ENABLED", false) {
            return Ok(None);
        }
        let corpus_dir = required("EOT_CORPUS_DIR")?;
        let corpus_dir = PathBuf::from(corpus_dir);
        let session_id = required("EOT_SESSION_ID")?;
        validate_session_id(&session_id)?;
        let consent_marker = required("EOT_CONSENT")?;
        if !matches!(
            consent_marker.to_ascii_lowercase().as_str(),
            "granted" | "yes" | "1"
        ) {
            bail!("EOT_CONSENT must be explicitly set to 'granted' in recording mode");
        }
        let consent = Consent {
            granted: true,
            participant_id: required("EOT_PARTICIPANT_ID")?,
            basis: required("EOT_CONSENT_BASIS")?,
        };
        let split = parse_split(&required("EOT_SPLIT")?)?;
        let language = parse_language(&required("EOT_LANGUAGE")?)?;
        let profile = parse_profile(&required("EOT_PROFILE")?)?;
        let microphone_condition = required("EOT_MIC_CONDITION")?;
        let max_minutes = env_string("EOT_RECORDING_MAX_MINUTES")
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|minutes| *minutes > 0)
            .unwrap_or(DEFAULT_MAX_MINUTES);
        let max_samples = max_minutes
            .saturating_mul(60)
            .saturating_mul(SAMPLE_RATE as u64);
        let path = corpus_dir
            .join("sessions")
            .join(format!("{session_id}.wav"));
        let recorder = WavRecorder::create(&path, max_samples)
            .with_context(|| format!("could not start EOT recording at {}", path.display()))?;
        let (tx, rx) = sync_channel(WRITE_QUEUE_CHUNKS);
        let writer = spawn_writer(recorder, rx)
            .with_context(|| format!("could not start the EOT writer for {}", path.display()))?;
        let settings = CaptureSettings {
            corpus_dir,
            session_id,
            split,
            language,
            profile,
            microphone_condition,
            consent,
            config: effective_config(),
            app_revision: env_string("SENESCHAL_GIT_REVISION").unwrap_or_else(|| "unknown".into()),
            service_version: env_string("STT_SERVICE_VERSION").unwrap_or_else(|| "unknown".into()),
        };
        tracing::info!(
            target: "eot_capture",
            session = %settings.session_id,
            path = %path.display(),
            "Passive EOT recording enabled (consent granted)"
        );
        Ok(Some(Self {
            tx,
            writer: Some(writer),
            dropped: 0,
            settings,
        }))
    }

    /// Feed the exact post-downmix/resample mono signal consumed by STT.
    ///
    /// Never blocks: a full queue is counted as dropped input and the session
    /// is finalized as invalid. The audio capture loop must not be perturbed by
    /// disk I/O.
    pub fn feed(&mut self, samples: &[f32]) {
        match self.tx.try_send(samples.to_vec()) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped = self.dropped.saturating_add(samples.len() as u64);
                tracing::error!(
                    target: "eot_capture",
                    dropped = self.dropped,
                    "EOT recording queue is full; the session will be invalid"
                );
            }
            Err(TrySendError::Disconnected(_)) => {
                self.dropped = self.dropped.saturating_add(samples.len() as u64);
                tracing::error!(
                    target: "eot_capture",
                    dropped = self.dropped,
                    "EOT recording writer stopped; the session will be invalid"
                );
            }
        }
    }

    /// Finalize the WAV and write session metadata. Invalid sessions are
    /// written as `finalized: false` so corpus validation rejects them.
    pub fn finish(mut self) -> Result<RecordedSession> {
        // Disconnect the queue, then drain/finalize on the writer thread.
        drop(self.tx);
        let recorder = self
            .writer
            .take()
            .expect("EOT writer handle is present until finish")
            .join()
            .map_err(|_| anyhow::anyhow!("EOT writer thread panicked"))??;
        let recorded = recorder.finish()?;
        let dropped_samples = recorded.dropped_samples.saturating_add(self.dropped);
        let meta = SessionMeta {
            schema_version: SCHEMA_VERSION,
            session_id: self.settings.session_id.clone(),
            split: self.settings.split,
            language: self.settings.language,
            profile: self.settings.profile,
            microphone_condition: self.settings.microphone_condition,
            consent: self.settings.consent,
            wav_sha256: recorded.wav_sha256.clone(),
            sample_rate: SAMPLE_RATE,
            channels: 1,
            duration_samples: recorded.duration_samples,
            finalized: recorded.valid && self.dropped == 0,
            dropped_samples,
            config: self.settings.config,
            app_revision: self.settings.app_revision,
            service_version: self.settings.service_version,
        };
        let sessions_dir = self.settings.corpus_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir).map_err(|error| {
            anyhow::anyhow!("could not create {}: {error}", sessions_dir.display())
        })?;
        let meta_path = sessions_dir.join(format!("{}.json", self.settings.session_id));
        std::fs::write(&meta_path, serde_json::to_vec_pretty(&meta)?)
            .with_context(|| format!("could not write {}", meta_path.display()))?;
        // Traces are produced by the gate/provider side; create an empty file so
        // the bundle layout is complete and validation can report the gap.
        let traces_dir = self.settings.corpus_dir.join("traces");
        std::fs::create_dir_all(&traces_dir)?;
        let trace_path = traces_dir.join(format!("{}.jsonl", self.settings.session_id));
        if !trace_path.exists() {
            std::fs::write(&trace_path, b"")
                .with_context(|| format!("could not write {}", trace_path.display()))?;
        }
        Ok(recorded)
    }
}

fn spawn_writer(recorder: WavRecorder, rx: Receiver<Vec<f32>>) -> std::io::Result<WriterHandle> {
    thread::Builder::new()
        .name("eot-writer".to_string())
        .spawn(move || run_writer(recorder, rx))
}

fn run_writer(
    mut recorder: WavRecorder,
    rx: Receiver<Vec<f32>>,
) -> Result<WavRecorder, RecordingError> {
    while let Ok(samples) = rx.recv() {
        recorder.feed(&samples);
    }
    Ok(recorder)
}

fn validate_session_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("EOT_SESSION_ID must be a pseudonymous [A-Za-z0-9_-]+ identifier");
    }
    Ok(())
}

fn required(name: &str) -> Result<String> {
    env_string(name)
        .ok_or_else(|| anyhow::anyhow!("{name} is required when EOT_RECORDING_ENABLED=1"))
}

fn parse_split(value: &str) -> Result<Split> {
    match value.to_ascii_lowercase().as_str() {
        "calibration" => Ok(Split::Calibration),
        "validation" => Ok(Split::Validation),
        "test" => Ok(Split::Test),
        other => bail!("invalid EOT_SPLIT '{other}' (calibration|validation|test)"),
    }
}

fn parse_language(value: &str) -> Result<Language> {
    match value.to_ascii_lowercase().as_str() {
        "es" | "spanish" => Ok(Language::Es),
        "en" | "english" => Ok(Language::En),
        "mixed" | "code_switch" | "code-switching" => Ok(Language::Mixed),
        other => bail!("invalid EOT_LANGUAGE '{other}' (es|en|mixed)"),
    }
}

fn parse_profile(value: &str) -> Result<Profile> {
    match value.to_ascii_lowercase().as_str() {
        "command" => Ok(Profile::Command),
        "conversation" => Ok(Profile::Conversation),
        other => bail!("invalid EOT_PROFILE '{other}' (command|conversation)"),
    }
}

fn effective_config() -> EffectiveConfig {
    EffectiveConfig {
        endpointing_ms: env_usize("VAD_SILENCE_MS", 300) as u32,
        hold_ms: (env_usize("VAD_SILENCE_MS", 300) + 300).max(800) as u32,
        preroll_ms: env_usize("VAD_PREROLL_MS", 300) as u32,
        final_timeout_ms: env_usize("STT_TIMEOUT_MS", 15_000) as u32,
        vad_probe_ms: env_usize("VAD_PROBE_MS", 200) as u32,
        vad_start_threshold: env_f32("VAD_START_THRESHOLD", 0.65),
        vad_end_threshold: env_f32("VAD_END_THRESHOLD", 0.45),
        stt_language: env_string("STT_LANGUAGE").unwrap_or_else(|| "auto".into()),
        stt_model: env_string("STT_MODEL").unwrap_or_else(|| "nemotron-3.5".into()),
        stt_provider: env_string("STT_PROVIDER").unwrap_or_else(|| "nemotron".into()),
    }
}

fn env_string(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_flag(name: &str, default: bool) -> bool {
    match env_string(name) {
        Some(value) => !matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        None => default,
    }
}

fn env_usize(name: &str, default: usize) -> usize {
    env_string(name)
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn env_f32(name: &str, default: f32) -> f32 {
    env_string(name)
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, Instant};

    fn test_settings(dir: &Path) -> CaptureSettings {
        CaptureSettings {
            corpus_dir: dir.to_path_buf(),
            session_id: "s1".to_string(),
            split: Split::Calibration,
            language: Language::Es,
            profile: Profile::Command,
            microphone_condition: "headset".to_string(),
            consent: Consent {
                granted: true,
                participant_id: "p1".to_string(),
                basis: "consent-v1".to_string(),
            },
            config: EffectiveConfig::default(),
            app_revision: "test".to_string(),
            service_version: "none".to_string(),
        }
    }

    #[test]
    fn disabled_recording_writes_nothing() {
        temp_env::with_vars([("EOT_RECORDING_ENABLED", None::<&str>)], || {
            let capture = EotCapture::from_env().unwrap();
            assert!(capture.is_none());
        });
    }

    #[test]
    fn missing_consent_is_a_hard_error() {
        temp_env::with_vars(
            [
                ("EOT_RECORDING_ENABLED", Some("1")),
                ("EOT_CORPUS_DIR", Some("/tmp/eot-corpus")),
                ("EOT_SESSION_ID", Some("s1")),
                ("EOT_CONSENT", None::<&str>),
            ],
            || {
                let error = match EotCapture::from_env() {
                    Ok(_) => panic!("recording must not start without consent"),
                    Err(error) => error,
                };
                assert!(error.to_string().contains("EOT_CONSENT"), "{error}");
            },
        );
    }

    #[test]
    fn path_like_session_ids_are_rejected() {
        for id in ["", "../escape", "a/b", "a b"] {
            assert!(validate_session_id(id).is_err(), "{id}");
        }
        assert!(validate_session_id("es-command_01").is_ok());
    }

    #[test]
    fn a_blocked_writer_cannot_block_the_microphone_path() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("sessions/s1.wav");
        let recorder = WavRecorder::create(&path, 160_000).unwrap();
        // Zero-capacity channel: `try_send` fails unless the writer is already
        // waiting, so a blocked writer can never stall `feed`.
        let (tx, rx) = sync_channel(0);
        let barrier = Arc::new(Barrier::new(2));
        let gate = Arc::clone(&barrier);
        let writer = std::thread::spawn(move || {
            gate.wait();
            run_writer(recorder, rx)
        });
        let mut capture = EotCapture {
            tx,
            writer: Some(writer),
            dropped: 0,
            settings: test_settings(dir.path()),
        };

        let started = Instant::now();
        for _ in 0..4 {
            capture.feed(&[0.0; 160]);
        }
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "feed must not wait for the writer"
        );
        assert_eq!(capture.dropped, 640);

        barrier.wait();
        let recorded = capture.finish().unwrap();
        assert_eq!(recorded.duration_samples, 0);
        let meta: SessionMeta =
            serde_json::from_slice(&std::fs::read(dir.path().join("sessions/s1.json")).unwrap())
                .unwrap();
        assert!(!meta.finalized, "dropped input must invalidate the session");
        assert_eq!(meta.dropped_samples, 640);
    }
}
