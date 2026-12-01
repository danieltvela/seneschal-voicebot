//! Append-only trace writer for the passive capture tap.
//!
//! The provider and the recorder must share one session id and one sample clock
//! (the number of 16 kHz mono samples fed to STT). This writer is the only
//! place that serializes [`TraceEvent`]s, so the resulting JSONL can be loaded
//! by [`crate::corpus::load_bundle`] unchanged.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::types::TraceEvent;

#[derive(Debug, Error)]
pub enum TraceError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not serialize trace event: {0}")]
    Json(#[from] serde_json::Error),
}

/// Streaming JSONL trace sink.
pub struct TraceWriter {
    path: PathBuf,
    file: BufWriter<File>,
}

impl TraceWriter {
    /// Create (or truncate) the trace file, creating parent directories.
    pub fn create(path: impl Into<PathBuf>) -> Result<Self, TraceError> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| TraceError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let file = File::create(&path).map_err(|source| TraceError::Io {
            path: path.clone(),
            source,
        })?;
        Ok(Self {
            path,
            file: BufWriter::new(file),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one event and flush it so a crash keeps everything written before
    /// the failure. Trace events are rare (one probe per gate window), so the
    /// flush cost never touches the per-audio-chunk path.
    pub fn append(&mut self, event: &TraceEvent) -> Result<(), TraceError> {
        serde_json::to_writer(&mut self.file, event)?;
        self.file
            .write_all(b"\n")
            .map_err(|source| TraceError::Io {
                path: self.path.clone(),
                source,
            })?;
        self.file.flush().map_err(|source| TraceError::Io {
            path: self.path.clone(),
            source,
        })
    }
}
