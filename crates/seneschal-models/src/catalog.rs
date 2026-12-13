//! Static catalog of downloadable models (issue #35).
//!
//! Sourced from the `install.sh` registry (whisper, Silero VAD, Parakeet,
//! Kokoro) plus the docker weight sets for the NeMo services. Sizes and
//! SHA-256 digests were captured from the upstream artifacts (HF LFS pointers
//! for Hugging Face files; direct hashes for the GitHub release assets).
//!
//! NeMo GGUF weight sets are not listed here: they are fetched through
//! `nemo-speech pull` (which verifies size + SHA-256 itself) and are surfaced
//! as `seneschal_models::nemo` service cards instead.

use serde::Serialize;

/// What a model is used for in the pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelPurpose {
    Stt,
    Tts,
    Vad,
    Speaker,
    /// End-of-turn / turn-taking model.
    Eot,
}

/// Which backend consumes the model. Drives activation (which settings keys
/// the model manager writes when the user picks "use this model").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelBackend {
    Whisper,
    Parakeet,
    Silero,
    Kokoro,
    /// Phonon 40m checkpoint consumed by the native `ptts` runtime.
    Phonon,
    /// Shared Phonon voice catalog + embeddings.
    PhononVoices,
    /// Smart Turn v3.2 ONNX end-of-turn detector.
    SmartTurn,
    NemotronAsr,
    MagpieTts,
}

/// One downloadable artifact of a model bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelFile {
    /// Path relative to the models root.
    pub rel_path: String,
    pub url: String,
    pub size_bytes: u64,
    /// SHA-256 (lowercase hex) of the file contents. `None` is only valid for
    /// artifacts whose integrity is verified by an upstream tool.
    pub sha256: Option<String>,
}

/// A selectable model: one or more files plus its dependencies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelSpec {
    pub id: String,
    pub label: String,
    pub purpose: ModelPurpose,
    pub backend: ModelBackend,
    pub files: Vec<ModelFile>,
    /// Model ids that must be installed before this model can be activated.
    pub requires: Vec<String>,
}

impl ModelSpec {
    pub fn total_size(&self) -> u64 {
        self.files.iter().map(|file| file.size_bytes).sum()
    }

    /// Common parent directory of all files, when they share one (Parakeet).
    pub fn bundle_dir(&self) -> Option<String> {
        let first = self.files.first()?;
        let parent = std::path::Path::new(&first.rel_path).parent()?;
        if parent.as_os_str().is_empty() {
            return None;
        }
        if self
            .files
            .iter()
            .all(|file| std::path::Path::new(&file.rel_path).parent() == Some(parent))
        {
            Some(parent.to_string_lossy().into_owned())
        } else {
            None
        }
    }
}

fn file(rel_path: &str, url: &str, size_bytes: u64, sha256: &str) -> ModelFile {
    ModelFile {
        rel_path: rel_path.to_string(),
        url: url.to_string(),
        size_bytes,
        sha256: Some(sha256.to_string()),
    }
}

/// A Gated Hugging Face file whose API exposes only its Git blob id, not a
/// SHA-256. Download still verifies the exact byte length before the rename;
/// large LFS artifacts are pinned with their advertised SHA-256.
fn gated_file(rel_path: &str, url: &str, size_bytes: u64) -> ModelFile {
    ModelFile {
        rel_path: rel_path.to_string(),
        url: url.to_string(),
        size_bytes,
        sha256: None,
    }
}

const WHISPER_BASE: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main";
const PARAKEET_BASE: &str =
    "https://huggingface.co/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/main";
const KOKORO_BASE: &str =
    "https://github.com/thewh1teagle/kokoro-onnx/releases/download/model-files-v1.0";
const SMART_TURN_BASE: &str = "https://huggingface.co/pipecat-ai/smart-turn-v3/resolve/main";
const PHONON_ES_BASE: &str =
    "https://huggingface.co/gradium/phonon-40m-es/resolve/10ebf088aa5f45982b1c418ecba239e6198efa40";
const PHONON_MULTILINGUAL_BASE: &str = "https://huggingface.co/gradium/phonon-40m-multilingual/resolve/6cd789ef4d045ecaaf164e8c49483f90f7346c48";
const PHONON_VOICES_BASE: &str =
    "https://huggingface.co/gradium/phonon-voices/resolve/bedb08b99d9e5470eb17fc0005b0049c7e54f748";

const PHONON_ES_GGUF_SHA: &str = "b90d5897e5e663c56a8975a8b2d6f7db557b9bad59ad82a82361ac56614c2a5c";
const PHONON_ES_DEFAULT_VOICE_SHA: &str =
    "be8c5f329070f40c39007bea13cee9503fe71599704cfe55c67d6eb51f5e6eb2";
const PHONON_MULTILINGUAL_GGUF_SHA: &str =
    "96fa067813244e0c6c5997b98ec2596b65ec8574b14916b48e97db056ff97e27";
const PHONON_MULTILINGUAL_DEFAULT_VOICE_SHA: &str =
    "dc537478eaadc1a5257fcda2e3501ab81e14c111a5d95a5838f350db2afd0f1a";
const PHONON_VOICES_JSONL_SHA: &str =
    "6890f7c6b9edad0169cce4d46125920d0948bd7f48b3768dec0f06d7d3ad3a9b";

/// The 25 Spanish voices published in `gradium/phonon-voices`.
const PHONON_SPANISH_VOICES: &[(&str, &str)] = &[
    (
        "Noa",
        "0bc37938a306a35f6c9f8ea53ccca14c5fc8b5575850f0cd15b352f4c3ce826e",
    ),
    (
        "Lucía-Sol",
        "275928c11b3c8b02e51c72653d060433e1d73a01458ef21b18e9a7f5cbd5205c",
    ),
    (
        "Candela",
        "4857d013c7502e4d074778b17122e85919bffa52741a0072e412dd3926853dcb",
    ),
    (
        "Celia",
        "6ed37f47fe59674b0c9f2c099ab983d4a847ca14d09aedf80f1608a11148c757",
    ),
    (
        "Alba",
        "edd14cc89944ec7a9b1a87cc6be6f371f1a56791d344d921f850e2106e6dee9e",
    ),
    (
        "Alicia",
        "74c6bf732b76478e77072d21feca13b0bf0c664eccd2186902a63ba0d9effe59",
    ),
    (
        "Marcos",
        "be8c5f329070f40c39007bea13cee9503fe71599704cfe55c67d6eb51f5e6eb2",
    ),
    (
        "Borja",
        "fc8828dcdad4a09b7066b9008b108b77976ec4880d531da7761ded9a431bd208",
    ),
    (
        "Iker",
        "25c6df91a261bcb96d9e5152c9b0988398859c0e6f4ee5f08dd577fd3bd0300d",
    ),
    (
        "Nuno",
        "60656e9cd518454850a7e6ecacb953572a4a23f0a358fe3b4fb946b67f6bf934",
    ),
    (
        "Izan",
        "471332253b2f76c406e395230453a7a737708cca18461237cfce0239430cb071",
    ),
    (
        "Guillermo",
        "31a3837cc6705f37f95c27282ebeba71609b32204622245a6436258cd3d3497d",
    ),
    (
        "Rebeca",
        "8756dddf95fa449d0e5a8649c6a242a460329c53e2f870bbe6ed744d0573a251",
    ),
    (
        "Regina",
        "ab923d4fd9ed09954e3a91c61780bcd536f5bb5787e1d0541cb6ff56dd7ff531",
    ),
    (
        "Danae",
        "549f2a8dec851b967edbbd67b29d2da0799eec9ec2fefb5b0ec8aa99436d3eea",
    ),
    (
        "Azucena",
        "b5bcbbce39a6332b2f79067be19688753c28c1fc4053bf41fd4608d54c24e1ee",
    ),
    (
        "Jimena",
        "3d5590357dbd87b697a14573bbdc1f29e2abc5b6cd8a5e9ed3c98e325dede435",
    ),
    (
        "Ximena",
        "ccb1b88e3899db1cb7ba71007d08ed56dd743882214f0495b67feab89850ffe0",
    ),
    (
        "Lalo",
        "08159aad0d92cb391361abaf8c4bf6ac0d8358ab1514cce8cf5c89b448395ce5",
    ),
    (
        "Aldo",
        "128eeba9b5f5c6d336e1246ae20a40765fba8e5ac268aafa691b98bce1e0acfd",
    ),
    (
        "Yael",
        "f4ebe6b59ebfa09339cb4c15c9c8f0af72fb6cecd9feb1f550dee0d95c8092c1",
    ),
    (
        "Ulises",
        "fba1a4349c3c86aabc58d6570a82fac0ed643e5e7aa97b52a3ede6b792e6d420",
    ),
    (
        "Leonel",
        "d32ad93e71b8c726a8f1aac62f276db82346fc1a74a02cfc18ce2b867cf20a07",
    ),
    (
        "Nico",
        "91af1c0e9233b3069fab26eabd191e6be4d7825eff5d5e1ce3034fbd8f7fcf24",
    ),
    (
        "Nerea",
        "c419a49606182c98e06c369d0cfb9b66cc0f16bfdbc70490fa7daf2289144986",
    ),
];

fn phonon_checkpoint(
    id: &str,
    label: &str,
    base: &str,
    config_size: u64,
    tokenizer_size: u64,
    gguf_sha: &str,
    default_voice_sha: &str,
) -> ModelSpec {
    ModelSpec {
        id: id.to_string(),
        label: label.to_string(),
        purpose: ModelPurpose::Tts,
        backend: ModelBackend::Phonon,
        files: vec![
            gated_file(
                &format!("{id}/config.json"),
                &format!("{base}/config.json"),
                config_size,
            ),
            gated_file(
                &format!("{id}/tokenizer.json"),
                &format!("{base}/tokenizer.json"),
                tokenizer_size,
            ),
            file(
                &format!("{id}/model.q8.gguf"),
                &format!("{base}/model.q8.gguf"),
                74_553_568,
                gguf_sha,
            ),
            file(
                &format!("{id}/default-voice.safetensors"),
                &format!("{base}/default-voice.safetensors"),
                256_136,
                default_voice_sha,
            ),
        ],
        requires: vec!["phonon-voices-es".to_string()],
    }
}

fn phonon_voices() -> ModelSpec {
    let mut files = vec![file(
        "phonon-voices-es/voices.jsonl",
        &format!("{PHONON_VOICES_BASE}/voices.jsonl"),
        51_922,
        PHONON_VOICES_JSONL_SHA,
    )];
    for (name, sha) in PHONON_SPANISH_VOICES {
        let voice_id = name_to_voice_id(name);
        files.push(file(
            &format!("phonon-voices-es/voices/{voice_id}.safetensors"),
            &format!("{PHONON_VOICES_BASE}/voices/{voice_id}.safetensors"),
            256_136,
            sha,
        ));
    }
    ModelSpec {
        id: "phonon-voices-es".to_string(),
        label: "Phonon Spanish voices (25)".to_string(),
        purpose: ModelPurpose::Tts,
        backend: ModelBackend::PhononVoices,
        files,
        requires: Vec::new(),
    }
}

/// Voice GUIDs are stable upstream; keep the mapping next to the checksums so
/// the catalog and installer recommend the same files.
fn name_to_voice_id(name: &str) -> &'static str {
    match name {
        "Noa" => "b6FvJAiokjdqIti4",
        "Lucía-Sol" => "3p0eIGbkmny71GlA",
        "Candela" => "c9wqBDmQiBie5q6Y",
        "Celia" => "rmLBOdHrfkFym9MM",
        "Alba" => "u2UscyAnHilpiwmf",
        "Alicia" => "4701YgRXjkBcg6sL",
        "Marcos" => "jvPx8j8zLGQ3utZz",
        "Borja" => "tIjCgP8v3RY8UpgM",
        "Iker" => "t-_TS1e-0GzDAX02",
        "Nuno" => "fghJGlv90qu8OJ36",
        "Izan" => "Ejb29qHnSOK0cIHY",
        "Guillermo" => "FaLVVqpFQcDOtq45",
        "Rebeca" => "Sx8m6WdXBG06zwZT",
        "Regina" => "s58clrg2fe0MO7Y-",
        "Danae" => "evfxKSxpDIhmsNoq",
        "Azucena" => "KJpIQlbYrZPA4aLq",
        "Jimena" => "qG5BXOJYrKEnXLIX",
        "Ximena" => "VDwnGxAo68C8U8vC",
        "Lalo" => "F05gqkzX7WhKVpSL",
        "Aldo" => "ax7dW1XB0eiMfHgO",
        "Yael" => "ALczEazoF4n6PmGl",
        "Ulises" => "G5HLUsQd659UtRe7",
        "Leonel" => "BkuASiOJRrJEB5qA",
        "Nico" => "PwgPEaweQILZdGc4",
        "Nerea" => "EQcQFGkYfMn5YJgx",
        _ => unreachable!("unknown Spanish Phonon voice"),
    }
}

fn whisper(id: &str, label: &str, file_name: &str, size: u64, sha: &str) -> ModelSpec {
    ModelSpec {
        id: id.to_string(),
        label: label.to_string(),
        purpose: ModelPurpose::Stt,
        backend: ModelBackend::Whisper,
        files: vec![file(
            file_name,
            &format!("{WHISPER_BASE}/{file_name}"),
            size,
            sha,
        )],
        requires: vec!["silero-vad-5.1.2".to_string()],
    }
}

/// The canonical catalog. Order is the UI display order.
pub fn catalog() -> Vec<ModelSpec> {
    CATALOG.iter().cloned().collect()
}

pub fn spec<'a>(catalog: &'a [ModelSpec], id: &str) -> Option<&'a ModelSpec> {
    catalog.iter().find(|spec| spec.id == id)
}

pub static CATALOG: std::sync::LazyLock<Vec<ModelSpec>> = std::sync::LazyLock::new(|| {
    vec![
        ModelSpec {
            id: "silero-vad-5.1.2".to_string(),
            label: "Silero VAD 5.1.2".to_string(),
            purpose: ModelPurpose::Vad,
            backend: ModelBackend::Silero,
            // install.sh renames ggml-silero-v5.1.2.bin to the stable name used by
            // VAD_MODEL; the catalog keeps that name.
            files: vec![file(
                "ggml-silero-vad.bin",
                "https://huggingface.co/ggml-org/silero-v5.1.2/resolve/main/ggml-silero-v5.1.2.bin",
                885_098,
                "29940d98d42b91fbd05ce489f3ecf7c72f0a42f027e4875919a28fb4c04ea2cf",
            )],
            requires: Vec::new(),
        },
        ModelSpec {
            id: "smart-turn-v3.2".to_string(),
            label: "Smart Turn v3.2 (end-of-turn)".to_string(),
            purpose: ModelPurpose::Eot,
            backend: ModelBackend::SmartTurn,
            files: vec![file(
                "smart-turn-v3.2-cpu.onnx",
                &format!("{SMART_TURN_BASE}/smart-turn-v3.2-cpu.onnx"),
                8_679_182,
                "2bb026316b14a660486a75b1733cd3fbab8c2fd0314dc9af7be49f8cca967e4f",
            )],
            requires: Vec::new(),
        },
        whisper(
            "whisper-tiny",
            "Whisper tiny (multi-language)",
            "ggml-tiny.bin",
            77_691_713,
            "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21",
        ),
        whisper(
            "whisper-small",
            "Whisper small (multi-language)",
            "ggml-small.bin",
            487_601_967,
            "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b",
        ),
        whisper(
            "whisper-large-v3-turbo",
            "Whisper large-v3-turbo (multi-language)",
            "ggml-large-v3-turbo.bin",
            1_624_555_275,
            "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
        ),
        ModelSpec {
            id: "parakeet-tdt-0.6b-v3".to_string(),
            label: "Parakeet TDT 0.6B v3 (ONNX)".to_string(),
            purpose: ModelPurpose::Stt,
            backend: ModelBackend::Parakeet,
            files: vec![
                file(
                    "parakeet-tdt-0.6b-v3-onnx/encoder-model.onnx",
                    &format!("{PARAKEET_BASE}/encoder-model.onnx"),
                    41_770_866,
                    "98a74b21b4cc0017c1e7030319a4a96f4a9506e50f0708f3a516d02a77c96bb1",
                ),
                file(
                    "parakeet-tdt-0.6b-v3-onnx/encoder-model.onnx.data",
                    &format!("{PARAKEET_BASE}/encoder-model.onnx.data"),
                    2_435_420_160,
                    "9a22d372c51455c34f13405da2520baefb7125bd16981397561423ed32d24f36",
                ),
                file(
                    "parakeet-tdt-0.6b-v3-onnx/decoder_joint-model.onnx",
                    &format!("{PARAKEET_BASE}/decoder_joint-model.onnx"),
                    72_520_893,
                    "e978ddf6688527182c10fde2eb4b83068421648985ef23f7a86be732be8706c1",
                ),
                file(
                    "parakeet-tdt-0.6b-v3-onnx/vocab.txt",
                    &format!("{PARAKEET_BASE}/vocab.txt"),
                    93_939,
                    "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
                ),
            ],
            requires: vec!["silero-vad-5.1.2".to_string()],
        },
        ModelSpec {
            id: "kokoro-v1.0".to_string(),
            label: "Kokoro v1.0 (ONNX TTS)".to_string(),
            purpose: ModelPurpose::Tts,
            backend: ModelBackend::Kokoro,
            files: vec![
                file(
                    "kokoro-v1.0.onnx",
                    &format!("{KOKORO_BASE}/kokoro-v1.0.onnx"),
                    325_532_387,
                    "7d5df8ecf7d4b1878015a32686053fd0eebe2bc377234608764cc0ef3636a6c5",
                ),
                file(
                    "voices-v1.0.bin",
                    &format!("{KOKORO_BASE}/voices-v1.0.bin"),
                    28_214_398,
                    "bca610b8308e8d99f32e6fe4197e7ec01679264efed0cac9140fe9c29f1fbf7d",
                ),
            ],
            requires: Vec::new(),
        },
        phonon_checkpoint(
            "phonon-40m-es",
            "Phonon 40m Spanish (CPU TTS)",
            PHONON_ES_BASE,
            4_634,
            278_837,
            PHONON_ES_GGUF_SHA,
            PHONON_ES_DEFAULT_VOICE_SHA,
        ),
        phonon_checkpoint(
            "phonon-40m-multilingual",
            "Phonon 40m multilingual (CPU TTS)",
            PHONON_MULTILINGUAL_BASE,
            4_674,
            277_749,
            PHONON_MULTILINGUAL_GGUF_SHA,
            PHONON_MULTILINGUAL_DEFAULT_VOICE_SHA,
        ),
        phonon_voices(),
    ]
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_has_stable_ids_and_checksums() {
        let catalog = catalog();
        let mut ids: Vec<&str> = catalog.iter().map(|spec| spec.id.as_str()).collect();
        ids.sort_unstable();
        let unique = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), unique, "catalog ids must be unique");

        for spec in &catalog {
            assert!(!spec.files.is_empty(), "{} has no files", spec.id);
            for f in &spec.files {
                assert!(
                    !f.rel_path.starts_with('/'),
                    "{} path must be relative",
                    spec.id
                );
                assert!(
                    f.url.starts_with("https://"),
                    "{} url must be https",
                    spec.id
                );
                if let Some(sha) = f.sha256.as_ref() {
                    assert_eq!(sha.len(), 64, "{} sha256 must be hex", spec.id);
                    assert!(sha.bytes().all(|b| b.is_ascii_hexdigit()));
                } else {
                    // Only gated Hugging Face checkpoints have files whose API
                    // does not expose a SHA-256; downloads still verify length.
                    assert_eq!(spec.backend, ModelBackend::Phonon, "{}", spec.id);
                    assert!(f.size_bytes > 0, "{} unverified file needs a size", spec.id);
                }
            }
        }
    }

    #[test]
    fn smart_turn_is_the_required_eot_entry() {
        let catalog = catalog();
        let smart_turn = spec(&catalog, "smart-turn-v3.2").expect("Smart Turn entry");
        assert_eq!(smart_turn.purpose, ModelPurpose::Eot);
        assert_eq!(smart_turn.backend, ModelBackend::SmartTurn);
        assert_eq!(smart_turn.files.len(), 1);
        assert_eq!(smart_turn.files[0].rel_path, "smart-turn-v3.2-cpu.onnx");
        assert_eq!(
            smart_turn.files[0].sha256.as_deref(),
            Some("2bb026316b14a660486a75b1733cd3fbab8c2fd0314dc9af7be49f8cca967e4f")
        );
        assert!(smart_turn.requires.is_empty());
    }

    #[test]
    fn whisper_variants_require_the_vad_model() {
        for spec in catalog() {
            if spec.backend == ModelBackend::Whisper || spec.backend == ModelBackend::Parakeet {
                assert_eq!(
                    spec.requires,
                    vec!["silero-vad-5.1.2".to_string()],
                    "{} must require the VAD model",
                    spec.id
                );
            }
        }
    }

    #[test]
    fn phonon_catalog_pins_both_checkpoints_and_all_spanish_voices() {
        let catalog = catalog();
        for id in ["phonon-40m-es", "phonon-40m-multilingual"] {
            let model = spec(&catalog, id).expect("Phonon checkpoint");
            assert_eq!(model.backend, ModelBackend::Phonon);
            assert_eq!(model.purpose, ModelPurpose::Tts);
            assert_eq!(model.bundle_dir().as_deref(), Some(id));
            assert!(model.requires.contains(&"phonon-voices-es".to_string()));
            assert!(
                model
                    .files
                    .iter()
                    .any(|f| f.rel_path.ends_with("model.q8.gguf"))
            );
        }
        let voices = spec(&catalog, "phonon-voices-es").expect("voice pack");
        assert_eq!(voices.backend, ModelBackend::PhononVoices);
        assert_eq!(voices.files.len(), 26, "catalog + 25 Spanish voices");
        let mut paths: Vec<&str> = voices.files.iter().map(|f| f.rel_path.as_str()).collect();
        paths.sort_unstable();
        paths.dedup();
        assert_eq!(paths.len(), 26, "voice artifacts must be unique");
    }

    #[test]
    fn parakeet_files_share_one_bundle_dir() {
        let catalog = catalog();
        let parakeet = spec(&catalog, "parakeet-tdt-0.6b-v3").unwrap();
        assert_eq!(
            parakeet.bundle_dir().as_deref(),
            Some("parakeet-tdt-0.6b-v3-onnx")
        );
        let kokoro = spec(&catalog, "kokoro-v1.0").unwrap();
        assert_eq!(kokoro.bundle_dir(), None);
    }
}
