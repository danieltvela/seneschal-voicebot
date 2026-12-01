//! Smart Turn v3 adapter.
//!
//! Pure preprocessing is always compiled and tested without a model. ONNX
//! inference is behind the opt-in `smart-turn` feature and requires an explicit
//! `EOT_MODEL_PATH` plus a pinned SHA-256, so constructors never download or
//! guess a model.

pub mod features;

#[cfg(feature = "smart-turn")]
pub mod onnx;

use crate::replay::{DetectorDescriptor, DetectorError, EotDetector};

/// Pinned Smart Turn v3 CPU artifact description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartTurnConfig {
    pub model_path: String,
    /// Lower-case hex SHA-256 of the pinned artifact.
    pub model_sha256: String,
}

/// Build the pinned CPU detector.
///
/// Without the `smart-turn` feature this is an explicit error, never a silent
/// fallback. The model is not part of `make qa`.
pub fn create_detector(config: &SmartTurnConfig) -> Result<Box<dyn EotDetector>, DetectorError> {
    #[cfg(feature = "smart-turn")]
    {
        onnx::SmartTurnOnnx::load(config).map(|detector| Box::new(detector) as Box<dyn EotDetector>)
    }
    #[cfg(not(feature = "smart-turn"))]
    {
        let _ = config;
        Err(DetectorError::Failed(
            "Smart Turn support was not compiled (enable the 'smart-turn' feature); \
             shadow mode stays disabled"
                .to_string(),
        ))
    }
}

/// The descriptor every Smart Turn observation must carry.
pub fn descriptor(config: &SmartTurnConfig) -> DetectorDescriptor {
    DetectorDescriptor {
        name: "smart_turn".to_string(),
        model: "smart-turn-v3.2-cpu.onnx".to_string(),
        model_sha256: Some(config.model_sha256.to_ascii_lowercase()),
    }
}
