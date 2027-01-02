//! Optional audio end-of-turn scorer.
//!
//! The scorer is deliberately independent from the STT provider: it consumes
//! the same 16 kHz mono PCM the VAD segmented. `EOT_MODEL_PATH` +
//! `EOT_MODEL_SHA256` opt in; without them the conversational policy uses its
//! timing-only fallback.
//!
//! The model is never bundled or downloaded. This matches the project rule
//! that `make qa` loads no model and builds offline.

use std::sync::Arc;

#[cfg(feature = "eot-smart-turn")]
use std::sync::Mutex;

#[cfg(feature = "eot-smart-turn")]
use tracing::info;
use tracing::warn;

use crate::config::Config;

/// Audio EOT scorer used by the voice controller.
pub trait TurnEotScorer: Send + Sync {
    /// Probability in `[0, 1]` that the current turn is complete.
    fn score(&self, samples: &[f32]) -> Result<f32, String>;
}

/// Load the pinned Smart Turn scorer when the feature and configuration are
/// present. Missing configuration is not an error: it selects the timing-only
/// policy.
pub fn from_config(config: &Config) -> Option<Arc<dyn TurnEotScorer>> {
    let path = config.eot_model_path.as_deref()?.trim();
    if path.is_empty() {
        return None;
    }
    let sha = config.eot_model_sha256.as_deref()?.trim();
    if sha.is_empty() {
        warn!(
            target: "voice",
            "EOT_MODEL_PATH is set but EOT_MODEL_SHA256 is empty; audio EOT scorer disabled"
        );
        return None;
    }
    if !config.eot_activation_enabled {
        warn!(
            target: "voice",
            "audio EOT scorer disabled: corpus evidence has not approved activation              (set EOT_ACTIVATION_ENABLED=1 only with a supported evaluation report)"
        );
        return None;
    }

    #[cfg(feature = "eot-smart-turn")]
    {
        use seneschal_eot::smart_turn::{SmartTurnConfig, create_detector};

        let detector = match create_detector(&SmartTurnConfig {
            model_path: path.to_string(),
            model_sha256: sha.to_string(),
        }) {
            Ok(detector) => detector,
            Err(error) => {
                warn!(
                    target: "voice",
                    path,
                    "Failed to load Smart Turn EOT model ({error}); using timing-only policy"
                );
                return None;
            }
        };
        info!(
            target: "voice",
            path,
            "Smart Turn EOT scorer loaded (conversational turn policy active)"
        );
        Some(Arc::new(SmartTurnScorer {
            detector: Mutex::new(detector),
        }))
    }

    #[cfg(not(feature = "eot-smart-turn"))]
    {
        warn!(
            target: "voice",
            path,
            "EOT_MODEL_PATH is set but this build lacks the 'eot-smart-turn' feature; \
             using timing-only policy"
        );
        None
    }
}

#[cfg(feature = "eot-smart-turn")]
struct SmartTurnScorer {
    detector: Mutex<Box<dyn seneschal_eot::replay::EotDetector>>,
}

#[cfg(feature = "eot-smart-turn")]
impl TurnEotScorer for SmartTurnScorer {
    fn score(&self, samples: &[f32]) -> Result<f32, String> {
        use seneschal_eot::replay::CausalAudio;

        let audio = CausalAudio {
            start_sample: 0,
            end_sample: samples.len() as u64,
            samples: samples.to_vec(),
            sha256: String::new(),
        };
        let mut detector = self
            .detector
            .lock()
            .map_err(|_| "Smart Turn detector lock poisoned".to_string())?;
        detector
            .predict(&audio)
            .map(|prediction| prediction.probability)
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_model_path_disables_the_scorer() {
        let config = Config::embedded_defaults();
        assert!(config.eot_model_path.is_none());
        assert!(!config.eot_activation_enabled);
        assert!(from_config(&config).is_none());
    }

    #[test]
    fn model_without_explicit_activation_is_disabled() {
        let mut config = Config::embedded_defaults();
        config.eot_model_path = Some("models/smart-turn-v3.2-cpu.onnx".to_string());
        config.eot_model_sha256 = Some("a".repeat(64));
        config.eot_activation_enabled = false;
        assert!(from_config(&config).is_none());
    }

    #[test]
    #[ignore = "requires EOT_MODEL_PATH + EOT_MODEL_SHA256 and the pinned ONNX artifact"]
    fn smart_turn_scores_a_causal_audio_buffer() {
        let path = std::env::var("EOT_MODEL_PATH").expect("EOT_MODEL_PATH");
        let sha = std::env::var("EOT_MODEL_SHA256").expect("EOT_MODEL_SHA256");
        let mut config = Config::embedded_defaults();
        config.eot_model_path = Some(path);
        config.eot_model_sha256 = Some(sha);
        config.eot_activation_enabled = true;
        let scorer = from_config(&config).expect("pinned Smart Turn model loads");
        let probability = scorer
            .score(&vec![0.0_f32; 16_000])
            .expect("inference on one second of silence succeeds");
        assert!(
            (0.0..=1.0).contains(&probability),
            "probability out of range: {probability}"
        );
    }
}
