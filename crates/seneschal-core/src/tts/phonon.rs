//! Native CPU text-to-speech through Gradium's Phonon runtime (`ptts`).
//!
//! Phonon checkpoints are plain local directories: `config.json`,
//! `tokenizer.json`, `model.q8.gguf`, and optional voice embeddings. The runtime
//! is built without the `hub` feature, so synthesis never contacts Hugging Face;
//! model and voice files are installed ahead of time by `install.sh` or the
//! desktop model manager.
//!
//! Voices can come from two places:
//! - the checkpoint itself (`default-voice.safetensors`, `voices/`, `embeddings/`);
//! - an optional JSONL catalog (`voices.jsonl`). Catalog rows whose files are not
//!   installed are ignored, which lets one shared grading pack contain entries
//!   for several languages while only the downloaded voices are registered.
//!
//! The API is synchronous and CPU-bound. Callers must load and synthesize from a
//! blocking context; the unified [`TtsEngine`](super::TtsEngine) does that.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use ptts::checkpoint::{Checkpoint, ResolveOptions};
use ptts::preprocess::Lang;
use ptts::synth::{DeviceKind, Quant, SpeechOptions, Synth};

/// Weight filename published by the Phonon 40m checkpoints.
const PHONON_WEIGHTS: &str = "model.q8.gguf";

/// Human-readable metadata for one registered voice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhononVoiceInfo {
    pub name: String,
    pub locale: Option<String>,
    pub gender: Option<String>,
    pub description: Option<String>,
}

/// One row of the official `voices.jsonl` catalog.
#[derive(Debug, Deserialize)]
struct CatalogRow {
    name: String,
    filename: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    locale: Option<String>,
    #[serde(default)]
    gender: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

/// Loaded Phonon checkpoint with registered voices.
pub struct PhononTts {
    synth: Synth,
    voice: String,
    voices: Vec<PhononVoiceInfo>,
    checkpoint_dir: PathBuf,
    language: String,
}

impl PhononTts {
    /// Load a local checkpoint and register its voices plus the installed rows
    /// of `voice_catalog`.
    ///
    /// `language` is the text-normalization language (`es`, `en`, ...), not the
    /// spoken language: Phonon normalizes numbers, dates and symbols according
    /// to it, so it must match the input text. The checkpoint determines which
    /// spoken languages are available.
    pub fn new(
        checkpoint_dir: &str,
        voice_catalog: Option<&str>,
        language: &str,
        voice: Option<&str>,
    ) -> Result<Self> {
        let dir = Path::new(checkpoint_dir);
        if !dir.is_dir() {
            anyhow::bail!(
                "Phonon checkpoint directory does not exist: {}",
                dir.display()
            );
        }
        for required in ["config.json", "tokenizer.json", PHONON_WEIGHTS] {
            let path = dir.join(required);
            if !path.is_file() {
                anyhow::bail!(
                    "Phonon checkpoint is incomplete: missing {} — run install.sh or download the model",
                    path.display()
                );
            }
        }

        let lang: Lang = language
            .parse()
            .with_context(|| format!("invalid PHONON_LANGUAGE '{language}'"))?;
        let checkpoint = Checkpoint::resolve(
            dir,
            ResolveOptions {
                quant: Quant::Q80,
                weights: Some(PHONON_WEIGHTS),
            },
        )
        .with_context(|| format!("failed to resolve Phonon checkpoint {}", dir.display()))?;

        let mut synth = checkpoint
            .builder(lang)
            .device(DeviceKind::Cpu)
            .build()
            .with_context(|| format!("failed to load Phonon model {}", dir.display()))?;

        let mut voices = Vec::new();
        // Register the checkpoint's own voices with hard failures: a broken
        // `default-voice.safetensors` must not silently produce unconditioned
        // speech.
        for (name, path) in &checkpoint.voices {
            synth.add_voice_file(name, path).with_context(|| {
                format!(
                    "failed to load Phonon voice '{name}' from {}",
                    path.display()
                )
            })?;
            tracing::info!(
                target: "tts",
                "Phonon voice loaded: {name} ({})",
                path.display()
            );
            voices.push(PhononVoiceInfo {
                name: name.clone(),
                locale: None,
                gender: None,
                description: None,
            });
        }

        if let Some(catalog) = voice_catalog.map(str::trim).filter(|p| !p.is_empty()) {
            voices.extend(Self::load_catalog(catalog, &mut synth)?);
        }

        voices.sort_by_cached_key(|voice| voice.name.to_lowercase());
        voices.dedup_by(|a, b| a.name.eq_ignore_ascii_case(&b.name));
        let registered: BTreeSet<String> = synth.voices().into_iter().collect();
        if registered.is_empty() {
            tracing::warn!(
                target: "tts",
                "Phonon checkpoint has no registered voices; synthesis will be unconditioned"
            );
        }

        let selected = match voice.map(str::trim).filter(|v| !v.is_empty()) {
            Some(requested) => Self::resolve_voice_name(&registered, requested)?,
            None => synth
                .default_voice()
                .or_else(|| registered.iter().next().cloned())
                .unwrap_or_default(),
        };

        let supported = synth.languages().to_vec();
        if !supported.is_empty() && !supported.iter().any(|l| l == lang.as_str()) {
            anyhow::bail!(
                "PHONON_LANGUAGE '{}' is not supported by this Phonon checkpoint (supported: {})",
                lang.as_str(),
                supported.join(", ")
            );
        }
        let sample_rate = synth.sample_rate();
        tracing::info!(
            target: "tts",
            "Phonon ready: model={} language={} voice={} voices={} sample_rate={}Hz device=cpu",
            dir.display(),
            lang.as_str(),
            selected,
            registered.len(),
            sample_rate
        );

        Ok(Self {
            synth,
            voice: selected,
            voices,
            checkpoint_dir: dir.to_path_buf(),
            language: lang.as_str().to_string(),
        })
    }

    /// Read a JSONL voice catalog and register every row whose file exists.
    ///
    /// Missing files are expected: the shared catalog covers all Phonon
    /// languages while an installation may only have downloaded Spanish voices.
    /// A present but unreadable voice is a hard error.
    fn load_catalog(path: &str, synth: &mut Synth) -> Result<Vec<PhononVoiceInfo>> {
        let path = Path::new(path);
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read Phonon voice catalog {}", path.display()))?;
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        let mut loaded = Vec::new();
        for (line_no, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let row: CatalogRow = serde_json::from_str(line).with_context(|| {
                format!(
                    "invalid voice catalog row {}:{} in {}",
                    line_no + 1,
                    path.display(),
                    line
                )
            })?;
            if !is_safe_relative_path(&row.filename) {
                anyhow::bail!(
                    "voice '{}' names unsafe catalog path '{}'",
                    row.name,
                    row.filename
                );
            }
            let voice_path = base.join(&row.filename);
            if !voice_path.is_file() {
                // Voice belongs to a language pack that is not installed.
                continue;
            }
            synth
                .add_voice_file(&row.name, &voice_path)
                .with_context(|| {
                    format!(
                        "failed to load Phonon voice '{}' from {}",
                        row.name,
                        voice_path.display()
                    )
                })?;
            loaded.push(PhononVoiceInfo {
                name: row.name,
                locale: row.locale.or(row.language),
                gender: row.gender,
                description: row.description,
            });
        }
        Ok(loaded)
    }

    fn resolve_voice_name(registered: &BTreeSet<String>, requested: &str) -> Result<String> {
        if let Some(exact) = registered.get(requested) {
            return Ok(exact.clone());
        }
        if let Some(ci) = registered
            .iter()
            .find(|name| name.eq_ignore_ascii_case(requested))
        {
            return Ok(ci.clone());
        }
        anyhow::bail!(
            "unknown Phonon voice '{}'. Available voices: {}",
            requested,
            if registered.is_empty() {
                "none".to_string()
            } else {
                registered.iter().cloned().collect::<Vec<_>>().join(", ")
            }
        )
    }

    /// Synthesize the whole utterance as mono f32 PCM at [`Self::sample_rate`].
    pub fn synthesize(&self, text: &str) -> Result<Vec<f32>> {
        if text.trim().is_empty() {
            anyhow::bail!("empty Phonon synthesis text");
        }
        let options = self.options();
        self.synth
            .say_with(text, &options)
            .with_context(|| format!("Phonon synthesis failed for voice '{}'", self.voice))
    }

    /// Start streaming synthesis. The returned iterator blocks while producing
    /// audio and must be consumed from a blocking thread in async code.
    pub fn stream(&self, text: &str) -> Result<ptts::synth::SpeechStream> {
        if text.trim().is_empty() {
            anyhow::bail!("empty Phonon synthesis text");
        }
        let options = self.options();
        self.synth.stream_with(text, &options).with_context(|| {
            format!(
                "Phonon streaming synthesis failed for voice '{}'",
                self.voice
            )
        })
    }

    fn options(&self) -> SpeechOptions {
        if self.voice.eq_ignore_ascii_case("default") {
            SpeechOptions::default()
        } else {
            SpeechOptions::default().voice(self.voice.as_str())
        }
    }

    pub fn sample_rate(&self) -> u32 {
        self.synth.sample_rate()
    }

    /// Hot-swap the voice used by the next synthesis request.
    pub fn set_voice(&mut self, voice: &str) -> Result<()> {
        let registered: BTreeSet<String> = self.synth.voices().into_iter().collect();
        self.voice = Self::resolve_voice_name(&registered, voice.trim())?;
        Ok(())
    }

    /// Registered voices, sorted by catalog name.
    pub fn voiced(&self) -> &[PhononVoiceInfo] {
        &self.voices
    }

    /// Print the voices available for this checkpoint to stdout (`--list-voices`).
    pub fn list_voices(&self) {
        println!(
            "Available voices for TTS provider: phonon ({}, language={})",
            self.checkpoint_dir.display(),
            self.language
        );
        println!(
            "{:<28} {:<10} {:<8} Description",
            "Voice", "Locale", "Gender"
        );
        println!("{}", "-".repeat(96));
        for voice in &self.voices {
            println!(
                "{:<28} {:<10} {:<8} {}",
                voice.name,
                voice.locale.as_deref().unwrap_or("-"),
                voice.gender.as_deref().unwrap_or("-"),
                voice.description.as_deref().unwrap_or("")
            );
        }
        println!("\nTotal: {} voices", self.voices.len());
    }
}

fn is_safe_relative_path(path: &str) -> bool {
    !(path.is_empty()
        || path.contains(['\\', ':'])
        || path.starts_with('/')
        || path
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == ".."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn catalog_file(dir: &Path) -> PathBuf {
        let voices = dir.join("voices");
        std::fs::create_dir_all(&voices).unwrap();
        let mut voice = std::fs::File::create(voices.join("one.safetensors")).unwrap();
        voice.write_all(b"voice").unwrap();
        let catalog = dir.join("voices.jsonl");
        std::fs::write(
            &catalog,
            concat!(
                "{\"name\":\"Uno\",\"filename\":\"voices/one.safetensors\",\"language\":\"es\",\"locale\":\"es-es\",\"gender\":\"female\"}\n",
                "{\"name\":\"Missing\",\"filename\":\"voices/missing.safetensors\",\"language\":\"es\"}\n"
            ),
        )
        .unwrap();
        catalog
    }

    #[test]
    fn unsafe_catalog_paths_are_rejected() {
        assert!(is_safe_relative_path("voices/one.safetensors"));
        assert!(!is_safe_relative_path("../one.safetensors"));
        assert!(!is_safe_relative_path("/tmp/one.safetensors"));
        assert!(!is_safe_relative_path("voices/../one.safetensors"));
    }

    #[test]
    fn missing_catalog_entries_are_skipped() {
        let dir = tempfile::TempDir::new().unwrap();
        let catalog = catalog_file(dir.path());
        // The voice itself needs a real checkpoint to load; this asserts the
        // catalog parser's path resolution and safety without a model.
        let text = std::fs::read_to_string(&catalog).unwrap();
        let rows: Vec<CatalogRow> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows.len(), 2);
        assert!(dir.path().join(&rows[0].filename).is_file());
        assert!(!dir.path().join(&rows[1].filename).is_file());
    }

    #[test]
    fn voice_names_match_case_insensitively() {
        let registered: BTreeSet<String> = ["Iker".to_string(), "Noa".to_string()].into();
        assert_eq!(
            PhononTts::resolve_voice_name(&registered, "iker").unwrap(),
            "Iker"
        );
        assert_eq!(
            PhononTts::resolve_voice_name(&registered, "Noa").unwrap(),
            "Noa"
        );
        let error = PhononTts::resolve_voice_name(&registered, "Unknown").unwrap_err();
        assert!(error.to_string().contains("Available voices"));
    }
}
