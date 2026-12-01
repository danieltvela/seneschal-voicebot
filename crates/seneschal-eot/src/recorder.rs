//! Streaming PCM16 WAV recorder used by the passive capture tap.
//!
//! The writer is bounded: once the configured maximum is exceeded the session
//! is marked invalid and no sample is silently discarded without a diagnostic.

use std::fs::File;
use std::io::{BufWriter, Read};
use std::path::{Path, PathBuf};

use hound::{SampleFormat, WavSpec, WavWriter};
use thiserror::Error;

use crate::corpus::sha256_hex;
use crate::types::SAMPLE_RATE;

#[derive(Debug, Error)]
pub enum RecordingError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("WAV writer error at {path}: {source}")]
    Wav {
        path: PathBuf,
        #[source]
        source: hound::Error,
    },
}

fn wav_error(path: &Path) -> impl Fn(hound::Error) -> RecordingError + '_ {
    move |source| RecordingError::Wav {
        path: path.to_path_buf(),
        source,
    }
}

/// Result of a finalized recording. `valid` is false when samples were dropped
/// or the maximum sample budget was exhausted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedSession {
    pub path: PathBuf,
    pub sample_rate: u32,
    pub duration_samples: u64,
    pub dropped_samples: u64,
    pub finalized: bool,
    pub valid: bool,
    pub wav_sha256: String,
}

/// Streams captured mono f32 samples to an immutable PCM16 mono 16 kHz WAV.
pub struct WavRecorder {
    path: PathBuf,
    writer: WavWriter<BufWriter<File>>,
    written: u64,
    max_samples: u64,
    dropped: u64,
    overflowed: bool,
    finalized: bool,
}

impl WavRecorder {
    /// Create a recorder. `max_samples` bounds the on-disk capture; exceeding
    /// it invalidates the session instead of growing without bound.
    pub fn create(path: impl Into<PathBuf>, max_samples: u64) -> Result<Self, RecordingError> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| RecordingError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let spec = WavSpec {
            channels: 1,
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: SampleFormat::Int,
        };
        let writer = WavWriter::create(&path, spec).map_err(wav_error(&path))?;
        Ok(Self {
            path,
            writer,
            written: 0,
            max_samples,
            dropped: 0,
            overflowed: false,
            finalized: false,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn written_samples(&self) -> u64 {
        self.written
    }

    pub fn dropped_samples(&self) -> u64 {
        self.dropped
    }

    /// Append one chunk. Returns `false` when the chunk (or part of it) could
    /// not be stored; the session is then invalid.
    pub fn feed(&mut self, samples: &[f32]) -> bool {
        if self.finalized || self.overflowed {
            self.dropped = self.dropped.saturating_add(samples.len() as u64);
            return false;
        }
        let remaining = self.max_samples.saturating_sub(self.written) as usize;
        if samples.len() > remaining {
            self.overflowed = true;
            self.dropped = self
                .dropped
                .saturating_add((samples.len() - remaining) as u64);
        }
        let take = samples.len().min(remaining);
        for &sample in &samples[..take] {
            let value = (sample.clamp(-1.0, 1.0) * i16::MAX as f32).round() as i16;
            if let Err(error) = self.writer.write_sample(value) {
                // A write failure also invalidates the session; all remaining
                // input is accounted as dropped.
                self.overflowed = true;
                self.dropped = self
                    .dropped
                    .saturating_add((samples.len().saturating_sub(take)) as u64);
                tracing::error!(target: "eot_capture", "WAV write failed: {error}");
                return false;
            }
            self.written += 1;
        }
        !self.overflowed
    }

    /// Finalize the WAV and return its metadata. A recording with dropped
    /// samples is still finalized on disk but reported as invalid.
    pub fn finish(mut self) -> Result<RecordedSession, RecordingError> {
        let path = self.path.clone();
        self.writer.finalize().map_err(wav_error(&path))?;
        self.finalized = true;
        let mut file = File::open(&path).map_err(|source| RecordingError::Io {
            path: path.clone(),
            source,
        })?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|source| RecordingError::Io {
                path: path.clone(),
                source,
            })?;
        Ok(RecordedSession {
            path,
            sample_rate: SAMPLE_RATE,
            duration_samples: self.written,
            dropped_samples: self.dropped,
            finalized: true,
            valid: !self.overflowed && self.dropped == 0,
            wav_sha256: sha256_hex(&bytes),
        })
    }

    /// Drop the writer without finalizing; the partial WAV is invalid by
    /// construction and callers must not publish it.
    pub fn abandon(mut self) {
        let _ = self.writer.finalize();
        self.finalized = true;
    }
}
