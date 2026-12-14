use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, info};

use super::{ContextEntry, ContextLens};
use seneschal_core::audio::speaker::{SpeakerVerdict, SpeakerVerifier};

/// How long an identity entry stays fresh in the ContextLens.
const IDENTITY_TTL: Duration = Duration::from_secs(120);

/// Wraps `SpeakerVerifier` and writes speaker-identity context into the
/// shared `ContextLens` after each verification call.
///
/// The `verify` method is synchronous (mirrors the underlying model call) and
/// is intended to be called from the audio loop on each `SpeechEnd` event.
pub struct IdentityAnalyzer {
    verifier: SpeakerVerifier,
    lens: Arc<Mutex<ContextLens>>,
}

/// Result of a single speaker verification call.
pub struct IdentityResult {
    /// Whether the audio came from the primary enrolled user (profile index 0).
    pub is_main_speaker: bool,
    /// Human-readable label for the detected speaker.
    pub speaker_label: String,
    /// ContextLens value produced by this observation.
    pub context_value: String,
    /// Confidence attached to `context_value`.
    pub confidence: f32,
}

impl IdentityAnalyzer {
    pub fn new(verifier: SpeakerVerifier, lens: Arc<Mutex<ContextLens>>) -> Self {
        Self { verifier, lens }
    }

    /// Verify the speaker for the given audio frame, update the ContextLens,
    /// and return a lightweight result the audio loop can act on immediately.
    pub fn verify(&mut self, sample_rate: u32, audio: &[f32]) -> IdentityResult {
        let result = self.verify_only(sample_rate, audio);
        self.apply(&result);
        result
    }

    /// Verify without updating the ContextLens. Used to precompute the result
    /// during a conversational hold; only the finally dispatched representative
    /// segment applies it.
    pub fn verify_only(&mut self, sample_rate: u32, audio: &[f32]) -> IdentityResult {
        let verdict = self.verifier.verify(sample_rate, audio);

        let (is_main_speaker, speaker_label, confidence, context_value) = match &verdict {
            SpeakerVerdict::Enrolled { id, label } => {
                let main = *id == 0;
                let value = if main {
                    format!("{label} (enrolled main user)")
                } else {
                    format!("{label} (enrolled secondary speaker)")
                };
                (main, label.clone(), 1.0_f32, value)
            }
            SpeakerVerdict::Known {
                id,
                label,
                similarity,
            } => {
                let main = *id == 0;
                let value = format!("{label} (similarity={similarity:.2})");
                (main, label.clone(), *similarity, value)
            }
            SpeakerVerdict::Unknown { similarity } => {
                let value = format!("unknown speaker (similarity={similarity:.2})");
                (false, "Ambiente".to_string(), *similarity, value)
            }
        };

        IdentityResult {
            is_main_speaker,
            speaker_label,
            context_value,
            confidence,
        }
    }

    /// Apply one verified observation to the shared ContextLens.
    pub fn apply(&mut self, result: &IdentityResult) {
        if result.is_main_speaker {
            debug!(target: "speaker", "Main speaker verified: {}", result.speaker_label);
        } else {
            info!(
                target: "speaker",
                "Non-main speaker: {} (main=false)",
                result.speaker_label
            );
        }
        let entry = ContextEntry {
            key: "speaker_identity",
            value: result.context_value.clone(),
            confidence: result.confidence,
            valid_until: Instant::now() + IDENTITY_TTL,
            source: "identity_analyzer",
        };
        self.lens.lock().unwrap().upsert(entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn verify_only_defers_context_update_until_apply() {
        let Ok(verifier) = SpeakerVerifier::new(
            "unused-model",
            Path::new("/tmp/seneschal-identity-test/speaker.emb"),
            0.45,
            1,
        ) else {
            // Feature builds without the pinned embedding model skip the
            // model-backed half; the production path remains compile-checked.
            return;
        };
        let lens = Arc::new(Mutex::new(ContextLens::new()));
        let mut analyzer = IdentityAnalyzer::new(verifier, Arc::clone(&lens));

        let result = analyzer.verify_only(16_000, &[0.1f32; 1_600]);
        assert!(
            lens.lock().unwrap().get("speaker_identity").is_none(),
            "prefetched verification must stay read-only"
        );

        analyzer.apply(&result);
        let lens = lens.lock().unwrap();
        let entry = lens.get("speaker_identity").expect("applied identity");
        assert_eq!(entry.value, result.context_value);
    }
}
