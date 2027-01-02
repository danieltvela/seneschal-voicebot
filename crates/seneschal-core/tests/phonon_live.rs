//! Live Phonon checks. Run explicitly with local checkpoints:
//!
//! ```sh
//! cargo test -p seneschal-core --features phonon --test phonon_live -- --ignored --nocapture
//! ```
//!
//! `PHONON_TEST_MODEL_DIR_ES`, `PHONON_TEST_MODEL_DIR_MULTILINGUAL` and
//! `PHONON_TEST_VOICE_CATALOG` override the paths; otherwise
//! `models/phonon-40m-es`, `models/phonon-40m-multilingual` and
//! `models/phonon-voices-es/voices.jsonl` are resolved from the workspace root
//! (then the cwd) and used when present. An explicit override that does not
//! exist is a hard failure, so a typo cannot silently skip the check.

#![cfg(feature = "phonon")]

use std::path::{Path, PathBuf};

use seneschal_core::tts::PhononTts;

const ES: &str = "models/phonon-40m-es";
const MULTILINGUAL: &str = "models/phonon-40m-multilingual";
const CATALOG: &str = "models/phonon-voices-es/voices.jsonl";

/// Workspace root (repository root) as seen from crates/seneschal-core.
///
/// Cargo runs each integration test with the crate directory as cwd, so plain
/// `models/...` paths would look under `crates/seneschal-core/models` and every
/// live check would skip even when the checkpoints are installed.
fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root above the crate directory")
        .to_path_buf()
}

/// Resolve a relative path against the workspace root first, then the cwd.
fn resolve_path(path: &str) -> Option<PathBuf> {
    let path = Path::new(path);
    if path.is_absolute() {
        return path.exists().then(|| path.to_path_buf());
    }
    [workspace_root().join(path), path.to_path_buf()]
        .into_iter()
        .find(|candidate| candidate.exists())
}

/// Resolve an override or the default path, as an owned string.
///
/// An explicit `env_var` value that does not exist panics; a missing default
/// returns `None` so the caller can skip.
fn resolve_test_path(env_var: &str, default: &str) -> Option<String> {
    let (requested, explicit) = match std::env::var(env_var) {
        Ok(value) => (value, true),
        Err(_) => (default.to_string(), false),
    };
    match resolve_path(&requested) {
        Some(path) => Some(path.to_string_lossy().into_owned()),
        None if explicit => panic!("{env_var}={requested} does not exist"),
        None => None,
    }
}

fn checkpoint_dir(env_var: &str, primary: &str) -> Option<String> {
    resolve_test_path(env_var, primary)
}

fn catalog() -> Option<String> {
    resolve_test_path("PHONON_TEST_VOICE_CATALOG", CATALOG)
}

#[test]
fn model_paths_resolve_from_the_workspace_root() {
    assert!(
        workspace_root().join("Cargo.toml").is_file(),
        "workspace root does not contain Cargo.toml"
    );
    // Regression guard: the test cwd is the crate directory, so a plain
    // `models/...` path must still find a checkpoint installed at the root
    // instead of silently skipping every live check.
    if workspace_root().join(ES).is_dir() {
        assert_eq!(
            checkpoint_dir("PHONON_TEST_MODEL_DIR_ES", ES),
            Some(workspace_root().join(ES).to_string_lossy().into_owned())
        );
    }
}

#[test]
#[ignore = "requires a local Phonon checkpoint (models/phonon-40m-es)"]
fn phonon_loads_local_checkpoint_and_streams_audio() {
    let Some(dir) = checkpoint_dir("PHONON_TEST_MODEL_DIR_ES", ES) else {
        eprintln!("skipping: no local Phonon checkpoint at {ES}");
        return;
    };
    let catalog = catalog();
    let voice = catalog.as_ref().map(|_| "Iker");
    let language = std::env::var("PHONON_TEST_LANGUAGE").unwrap_or_else(|_| "es".to_string());
    let mut tts = PhononTts::new(&dir, catalog.as_deref(), &language, voice).unwrap();
    assert_eq!(tts.sample_rate(), 24_000);
    assert!(!tts.voiced().is_empty());

    let audio = tts.synthesize("Hola, señor. Esto es una prueba.").unwrap();
    assert!(!audio.is_empty(), "synthesis produced no samples");
    assert!(audio.iter().all(|sample| sample.is_finite()));
    assert!(audio.iter().any(|sample| sample.abs() > 0.001));

    let mut chunks = 0usize;
    let mut total = 0usize;
    for chunk in tts.stream("Hola otra vez.").unwrap() {
        let chunk = chunk.unwrap();
        assert!(!chunk.is_empty());
        assert!(chunk.iter().all(|sample| sample.is_finite()));
        chunks += 1;
        total += chunk.len();
    }
    assert!(chunks >= 1, "stream produced no chunks");
    assert!(total > 24_000 / 10, "stream audio is suspiciously short");

    tts.set_voice("default").unwrap();
    let default_audio = tts.synthesize("Prueba de voz.").unwrap();
    assert!(!default_audio.is_empty());
}

#[test]
#[ignore = "requires the multilingual Phonon checkpoint (models/phonon-40m-multilingual)"]
fn phonon_multilingual_uses_its_built_in_languages() {
    let Some(dir) = checkpoint_dir("PHONON_TEST_MODEL_DIR_MULTILINGUAL", MULTILINGUAL) else {
        eprintln!("skipping: no local Phonon checkpoint at {MULTILINGUAL}");
        return;
    };
    let catalog = catalog();
    let tts = PhononTts::new(&dir, catalog.as_deref(), "en", None).unwrap();
    let audio = tts
        .synthesize("Hello sir. This is a multilingual test.")
        .unwrap();
    assert!(!audio.is_empty());
    assert!(audio.iter().all(|sample| sample.is_finite()));

    let unsupported = PhononTts::new(&dir, catalog.as_deref(), "ja", None);
    assert!(
        unsupported.is_err(),
        "multilingual checkpoint must reject an unsupported language"
    );
}
