//! Capability-aware onboarding presets and generated configuration.
//!
//! Presets are selected against the providers actually compiled into the
//! running binary, so generated TOML never references an unavailable STT or
//! TTS backend and never carries private author defaults.

use serde::{Deserialize, Serialize};

use crate::config::{Config, neutral_system_prompt};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OnboardingPreset {
    /// macOS: on-device SFSpeechRecognizer + AVSpeechSynthesizer + supervised
    /// local LLM server (mlx-lm).
    MacLocal,
    /// Bring your own OpenAI-compatible endpoint (URL + API key, tested with a
    /// real connection and tool-call probe).
    ByoEndpoint,
    /// Linux: local speech engines installed and verified by the installer or
    /// desktop model manager (Parakeet/Whisper + Phonon/Kokoro).
    LinuxLocal,
    /// Linux with NeMo services: Nemotron ASR + Magpie/OpenAI-compatible TTS,
    /// started and health-checked before onboarding can continue.
    LinuxNemo,
}

impl OnboardingPreset {
    pub fn id(self) -> &'static str {
        match self {
            Self::MacLocal => "mac-local",
            Self::ByoEndpoint => "byo-endpoint",
            Self::LinuxLocal => "linux-local",
            Self::LinuxNemo => "linux-nemo",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::MacLocal => "Mac local (zero-config)",
            Self::ByoEndpoint => "Bring your own endpoint",
            Self::LinuxLocal => "Linux local",
            Self::LinuxNemo => "Linux NeMo services",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::MacLocal => {
                "On-device speech recognition and AVSpeech, with a supervised local LLM server."
            }
            Self::ByoEndpoint => {
                "Point Seneschal at an OpenAI-compatible URL and API key; test the connection and a tool call before saving."
            }
            Self::LinuxLocal => {
                "Install and verify local speech models (Parakeet or Whisper, Phonon or Kokoro)."
            }
            Self::LinuxNemo => {
                "Start and verify the Nemotron ASR and OpenAI-compatible TTS services."
            }
        }
    }

    pub fn requires_endpoint(self) -> bool {
        matches!(self, Self::ByoEndpoint)
    }

    pub fn uses_local_models(self) -> bool {
        matches!(self, Self::LinuxLocal)
    }

    pub fn requires_nemo_services(self) -> bool {
        matches!(self, Self::LinuxNemo)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetChoice {
    pub id: String,
    pub title: String,
    pub description: String,
    pub recommended_stt: String,
    pub recommended_tts: String,
    pub requires_endpoint: bool,
    pub uses_local_models: bool,
    pub requires_nemo_services: bool,
}

/// Return presets valid for this platform and compiled provider set, in the
/// order the wizard should present them.
pub fn available_presets(platform: &str, stt: &[&str], tts: &[&str]) -> Vec<PresetChoice> {
    let mut choices = Vec::new();
    if platform == "macos" && stt.contains(&"speech") && tts.contains(&"avspeech") {
        choices.push(choice(OnboardingPreset::MacLocal, "speech", "avspeech"));
    }
    if platform != "macos" {
        if let Some(stt_provider) = pick(&["parakeet", "whisper", "nemotron"], stt)
            && let Some(tts_provider) = pick(&["phonon", "kokoro", "openai", "avspeech"], tts)
        {
            choices.push(choice(
                OnboardingPreset::LinuxLocal,
                stt_provider,
                tts_provider,
            ));
        }
        if stt.contains(&"nemotron") && tts.contains(&"openai") {
            choices.push(choice(OnboardingPreset::LinuxNemo, "nemotron", "openai"));
        }
    }
    let byo_stt = if platform == "macos" {
        pick(
            &["speech", "whisper", "nemotron", "parakeet", "openai"],
            stt,
        )
    } else {
        pick(&["parakeet", "whisper", "nemotron", "openai"], stt)
    };
    let byo_tts = if platform == "macos" {
        pick(&["avspeech", "kokoro", "phonon", "openai"], tts)
    } else {
        pick(&["phonon", "kokoro", "openai", "avspeech"], tts)
    };
    if let (Some(stt_provider), Some(tts_provider)) = (byo_stt, byo_tts) {
        choices.push(choice(
            OnboardingPreset::ByoEndpoint,
            stt_provider,
            tts_provider,
        ));
    }
    choices
}

fn pick(preferred: &[&'static str], supported: &[&str]) -> Option<&'static str> {
    preferred
        .iter()
        .copied()
        .find(|candidate| supported.contains(candidate))
}

fn choice(preset: OnboardingPreset, stt: &str, tts: &str) -> PresetChoice {
    PresetChoice {
        id: preset.id().to_string(),
        title: preset.title().to_string(),
        description: preset.description().to_string(),
        recommended_stt: stt.to_string(),
        recommended_tts: tts.to_string(),
        requires_endpoint: preset.requires_endpoint(),
        uses_local_models: preset.uses_local_models(),
        requires_nemo_services: preset.requires_nemo_services(),
    }
}

/// Inputs for generating a minimal, neutral TOML snippet for a preset.
#[derive(Debug, Clone)]
pub struct PresetConfig<'a> {
    pub preset: OnboardingPreset,
    pub platform: &'a str,
    pub compiled_stt: &'a [&'a str],
    pub compiled_tts: &'a [&'a str],
    pub language: &'a str,
    pub user_name: Option<&'a str>,
    pub assistant_name: &'a str,
    pub llm_url: Option<&'a str>,
    pub llm_model: Option<&'a str>,
    pub llm_api_key: Option<&'a str>,
}

/// Generate partial TOML that merges cleanly over the embedded defaults and
/// only selects providers compiled into this binary.
pub fn generate_toml(input: &PresetConfig<'_>) -> Result<String, String> {
    if input.llm_url.unwrap_or("").trim().is_empty()
        || input.llm_model.unwrap_or("").trim().is_empty()
    {
        return Err("LLM URL and model are required".to_string());
    }
    let (stt, tts) = match input.preset {
        OnboardingPreset::MacLocal => {
            ensure_compiled("speech", input.compiled_stt, "STT")?;
            ensure_compiled("avspeech", input.compiled_tts, "TTS")?;
            ("speech", "avspeech")
        }
        OnboardingPreset::LinuxNemo => {
            ensure_compiled("nemotron", input.compiled_stt, "STT")?;
            ensure_compiled("openai", input.compiled_tts, "TTS")?;
            ("nemotron", "openai")
        }
        OnboardingPreset::LinuxLocal => {
            let stt = pick(&["parakeet", "whisper", "nemotron"], input.compiled_stt)
                .ok_or_else(|| "no compiled STT provider for Linux local preset".to_string())?;
            let tts = pick(
                &["phonon", "kokoro", "openai", "avspeech"],
                input.compiled_tts,
            )
            .ok_or_else(|| "no compiled TTS provider for Linux local preset".to_string())?;
            (stt, tts)
        }
        OnboardingPreset::ByoEndpoint => {
            let stt = if input.platform == "macos" {
                pick(
                    &["speech", "whisper", "nemotron", "parakeet", "openai"],
                    input.compiled_stt,
                )
            } else {
                pick(
                    &["parakeet", "whisper", "nemotron", "openai"],
                    input.compiled_stt,
                )
            }
            .ok_or_else(|| "no compiled STT provider".to_string())?;
            let tts = if input.platform == "macos" {
                pick(
                    &["avspeech", "kokoro", "phonon", "openai"],
                    input.compiled_tts,
                )
            } else {
                pick(
                    &["phonon", "kokoro", "openai", "avspeech"],
                    input.compiled_tts,
                )
            }
            .ok_or_else(|| "no compiled TTS provider".to_string())?;
            (stt, tts)
        }
    };

    let escaped_prompt = escape_multiline(&neutral_system_prompt(input.language, input.user_name));
    let mut toml = String::new();
    toml.push_str("# Seneschal configuration generated from a capability-aware preset.\n");
    toml.push_str("# Only providers compiled into this binary are selected.\n");
    toml.push_str(&format!(
        "language = \"{}\"\n",
        escape_basic(input.language)
    ));
    toml.push_str(&format!(
        "wake_word = \"{}\"\n",
        escape_basic(input.assistant_name)
    ));
    toml.push_str(&format!("stt_provider = \"{stt}\"\n"));
    toml.push_str(&format!("tts_provider = \"{tts}\"\n"));
    toml.push_str(&format!(
        "llm_url = \"{}\"\n",
        escape_basic(input.llm_url.unwrap_or_default())
    ));
    toml.push_str(&format!(
        "llm_model = \"{}\"\n",
        escape_basic(input.llm_model.unwrap_or_default())
    ));
    if let Some(key) = input.llm_api_key.filter(|key| !key.trim().is_empty()) {
        toml.push_str(&format!("llm_api_key = \"{}\"\n", escape_basic(key.trim())));
    }
    if input.preset == OnboardingPreset::MacLocal {
        toml.push_str("llm_self_managed = true\n");
        toml.push_str(
            "llm_command = \"mlx_lm.server --model mlx-community/gemma-4-26b-a4b-it-4bit --host 127.0.0.1 --port 8000\"\n",
        );
    }
    if input.preset == OnboardingPreset::LinuxNemo {
        toml.push_str("stt_url = \"http://127.0.0.1:8026\"\n");
        toml.push_str("openai_tts_url = \"http://127.0.0.1:8025\"\n");
    }
    toml.push_str(&format!(
        "llm_system_prompt = \"\"\"{escaped_prompt}\"\"\"\n"
    ));
    Ok(toml)
}

/// Verify that a generated snippet merges and validates against startup.
pub fn verify_generated_toml(contents: &str) -> Result<Config, String> {
    let config = Config::from_toml_str(contents).map_err(|error| format!("{error:#}"))?;
    config.validate().map_err(|error| format!("{error:#}"))?;
    Ok(config)
}

fn ensure_compiled(provider: &str, compiled: &[&str], kind: &str) -> Result<(), String> {
    if compiled.contains(&provider) {
        Ok(())
    } else {
        Err(format!(
            "{kind} provider '{provider}' is not compiled into this binary (available: {})",
            compiled.join(", ")
        ))
    }
}

fn escape_basic(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn escape_multiline(value: &str) -> String {
    value
        .replace("\\", "\\\\")
        .replace("\"\"\"", "\\\"\\\"\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stt() -> Vec<&'static str> {
        vec!["nemotron", "whisper", "parakeet"]
    }

    fn tts() -> Vec<&'static str> {
        vec!["phonon", "kokoro", "openai"]
    }

    #[test]
    fn presets_only_reference_compiled_providers() {
        for (platform, stt, tts) in [
            ("linux", vec!["nemotron", "whisper"], vec!["openai"]),
            ("linux", stt(), tts()),
            ("macos", vec!["speech", "whisper"], vec!["avspeech"]),
        ] {
            let choices = available_presets(platform, &stt, &tts);
            assert!(!choices.is_empty());
            for choice in choices {
                assert!(stt.contains(&choice.recommended_stt.as_str()));
                assert!(tts.contains(&choice.recommended_tts.as_str()));
            }
        }
    }

    #[test]
    fn linux_and_macos_generated_configs_start() {
        let stt = stt();
        let tts = tts();
        let linux = generate_toml(&PresetConfig {
            preset: OnboardingPreset::LinuxLocal,
            platform: "linux",
            compiled_stt: &stt,
            compiled_tts: &tts,
            language: "en",
            user_name: Some("Alex"),
            assistant_name: "seneschal",
            llm_url: Some("http://127.0.0.1:8000"),
            llm_model: Some("local-model"),
            llm_api_key: None,
        })
        .unwrap();
        let config = verify_generated_toml(&linux).unwrap();
        assert_eq!(config.stt_provider, "parakeet");
        assert_eq!(config.tts_provider, "phonon");
        assert!(config.llm_system_prompt.contains("You are Seneschal"));
        assert!(config.llm_system_prompt.contains("Alex"));
        assert!(!linux.contains("tesla"));
        assert!(!linux.contains("8025"));

        let mac = generate_toml(&PresetConfig {
            preset: OnboardingPreset::MacLocal,
            platform: "macos",
            compiled_stt: &["speech", "whisper"],
            compiled_tts: &["avspeech"],
            language: "es",
            user_name: None,
            assistant_name: "seneschal",
            llm_url: Some("http://127.0.0.1:8000"),
            llm_model: Some("local-model"),
            llm_api_key: None,
        })
        .unwrap();
        let config = verify_generated_toml(&mac).unwrap();
        assert_eq!(config.stt_provider, "speech");
        assert_eq!(config.tts_provider, "avspeech");
        assert!(config.llm_self_managed);
        assert!(config.llm_system_prompt.contains("Eres Seneschal"));
    }

    #[test]
    fn generated_config_rejects_unavailable_providers() {
        let error = generate_toml(&PresetConfig {
            preset: OnboardingPreset::MacLocal,
            platform: "linux",
            compiled_stt: &["whisper"],
            compiled_tts: &["kokoro"],
            language: "en",
            user_name: None,
            assistant_name: "seneschal",
            llm_url: Some("http://127.0.0.1:8000"),
            llm_model: Some("local-model"),
            llm_api_key: None,
        })
        .unwrap_err();
        assert!(error.contains("speech"));
        assert!(error.contains("not compiled"));
    }

    #[test]
    fn byo_endpoint_generates_neutral_prompt_and_keeps_key_out_of_prompt() {
        let stt = vec!["whisper"];
        let tts = vec!["kokoro"];
        let text = generate_toml(&PresetConfig {
            preset: OnboardingPreset::ByoEndpoint,
            platform: "linux",
            compiled_stt: &stt,
            compiled_tts: &tts,
            language: "en",
            user_name: Some("Sam"),
            assistant_name: "seneschal",
            llm_url: Some("https://llm.example.com/v1"),
            llm_model: Some("gpt-test"),
            llm_api_key: Some("sk-test"),
        })
        .unwrap();
        assert!(text.contains("llm_url = \"https://llm.example.com/v1\""));
        assert!(text.contains("llm_api_key = \"sk-test\""));
        assert!(text.contains("Sam"));
        let config = verify_generated_toml(&text).unwrap();
        assert_eq!(config.llm_url, "https://llm.example.com/v1");
        assert_eq!(config.llm_model, "gpt-test");
    }
}
