//! Pinned Smart Turn v3 CPU ONNX adapter.

use std::time::Instant;

use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Tensor;

use super::SmartTurnConfig;
use super::descriptor;
use super::features::{N_FRAMES, N_MELS, log_mel_spectrogram};
use crate::corpus::sha256_hex;
use crate::replay::{
    CausalAudio, DetectorDescriptor, DetectorError, DetectorPrediction, EotDetector,
};

/// CPU-only, single-threaded ONNX detector.
pub struct SmartTurnOnnx {
    session: Session,
    descriptor: DetectorDescriptor,
}

impl SmartTurnOnnx {
    pub fn load(config: &SmartTurnConfig) -> Result<Self, DetectorError> {
        if config.model_sha256.trim().len() != 64 {
            return Err(DetectorError::Failed(
                "EOT_MODEL_SHA256 must be a 64-character hex SHA-256".to_string(),
            ));
        }
        let bytes = std::fs::read(&config.model_path).map_err(|error| {
            DetectorError::Failed(format!(
                "could not read Smart Turn model '{}': {error}",
                config.model_path
            ))
        })?;
        let actual = sha256_hex(&bytes);
        if !actual.eq_ignore_ascii_case(config.model_sha256.trim()) {
            return Err(DetectorError::Failed(format!(
                "Smart Turn model SHA-256 mismatch: expected {}, got {actual}",
                config.model_sha256
            )));
        }
        let session = Session::builder()
            .map_err(ort_error)?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(ort_error)?
            .with_intra_threads(1)
            .map_err(ort_error)?
            .with_inter_threads(1)
            .map_err(ort_error)?
            .commit_from_file(&config.model_path)
            .map_err(ort_error)?;
        Ok(Self {
            session,
            descriptor: descriptor(config),
        })
    }
}

impl EotDetector for SmartTurnOnnx {
    fn descriptor(&self) -> DetectorDescriptor {
        self.descriptor.clone()
    }

    fn predict(&mut self, audio: &CausalAudio) -> Result<DetectorPrediction, DetectorError> {
        let started = Instant::now();
        let features = log_mel_spectrogram(&audio.samples);
        let tensor = Tensor::from_array(([1usize, N_MELS, N_FRAMES], features.into_boxed_slice()))
            .map_err(ort_error)?;
        let outputs = self
            .session
            .run(ort::inputs![tensor.upcast()])
            .map_err(ort_error)?;
        let (_, data) = outputs[0].try_extract_tensor::<f32>().map_err(ort_error)?;
        let probability = data
            .first()
            .copied()
            .ok_or_else(|| DetectorError::Failed("model returned an empty output".to_string()))?;
        if !probability.is_finite() {
            return Err(DetectorError::InvalidProbability(probability));
        }
        let inference_samples = (started.elapsed().as_millis() as u64)
            .saturating_mul(crate::types::SAMPLE_RATE as u64 / 1_000);
        Ok(DetectorPrediction {
            probability,
            inference_samples,
        })
    }
}

fn ort_error<T>(error: ort::Error<T>) -> DetectorError {
    DetectorError::Failed(format!("Smart Turn ONNX error: {error}"))
}
