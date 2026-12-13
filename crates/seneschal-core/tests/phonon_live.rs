//! Live Phonon checks. Run explicitly with local checkpoints:
//!
//! ```sh
//! cargo test -p seneschal-core --features phonon --test phonon_live -- --ignored --nocapture
//! ```
//!
//! `PHONON_TEST_MODEL_DIR` and `PHONON_TEST_VOICE_CATALOG` override the paths;
//! otherwise `models/phonon-40m-es`, `models/phonon-40m-multilingual` and
//! `models/phonon-voices-es/voices.jsonl` are used when present.

#![cfg(feature = "phonon")]

use std::path::Path;

use seneschal_core::tts::PhononTts;

const ES: &str = "models/phonon-40m-es";
const MULTILINGUAL: &str = "models/phonon-40m-multilingual";
const CATALOG: &str = "models/phonon-voices-es/voices.jsonl";

fn checkpoint_dir(primary: &str) -> Option<String> {
    let dir = std::env::var("PHONON_TEST_MODEL_DIR").unwrap_or_else(|_| primary.to_string());
    Path::new(&dir).is_dir().then_some(dir)
}

fn catalog() -> Option<String> {
    let path = std::env::var("PHONON_TEST_VOICE_CATALOG").unwrap_or_else(|_| CATALOG.to_string());
    Path::new(&path).is_file().then_some(path)
}

#[test]
#[ignore = "requires a local Phonon checkpoint (models/phonon-40m-es)"]
fn phonon_loads_local_checkpoint_and_streams_audio() {
    let Some(dir) = checkpoint_dir(ES) else {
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
    let Some(dir) = checkpoint_dir(MULTILINGUAL) else {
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
