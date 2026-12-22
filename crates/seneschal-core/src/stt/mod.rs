use std::sync::Arc;

pub mod local;
pub mod no_speech_gate;
pub mod provider;
pub mod segmenter;
pub mod shadow;
pub mod streaming;
pub mod wav;
pub mod whisper;
pub mod whisper_log;

#[cfg(feature = "parakeet")]
pub mod parakeet;

#[cfg(feature = "openai-stt")]
pub mod openai;

#[cfg(feature = "speech")]
pub mod speech_recognizer;

pub use crate::pipeline::turn_assembler::SpeechAbortReason;
pub use no_speech_gate::{NoSpeechGate, TranscriptionQuality};
pub use provider::{SttProvider, create_provider, supported_providers};
pub use segmenter::{SegmenterConfig, SegmenterEvent, SpeechDetector, VadSegmenter};
pub use seneschal_common::{PartialShadowReport, PartialTranscript};
pub use shadow::{PartialDiagnosticGate, PartialShadowTracker, common_prefix_chars};
pub use streaming::{LiveDecoder, LiveStreamConfig, LiveStreamer};
#[allow(unused_imports)]
pub use whisper::{WhisperSTTVAD, WhisperSTTVADConfig, WhisperSttProvider};

#[cfg(feature = "openai-stt")]
pub use openai::{OpenAiSttConfig, OpenAiSttProvider};

/// Events emitted while processing the audio stream.
///
/// `segment_seq` is the id the VAD segmenter assigned to the utterance; it
/// lets the pipeline correlate the acoustic close with its transcript. The
/// macOS `speech` provider starts its own seq counter; 0 marks an end without a
/// committed segment (FSM-reset paths).
#[derive(Debug, Clone)]
pub enum SpeechEvent {
    SpeechStart {
        segment_seq: u64,
    },
    /// The local VAD closed an utterance and owns its complete PCM.
    ///
    /// This is an acoustic event, not a transcript. The Nemotron utterance
    /// pipeline emits it before handing the same audio to its ASR worker. The
    /// matching `SpeechEnd` or `SpeechAborted` carries the ASR disposition for
    /// the same sequence. Downstream code therefore never reconstructs segment
    /// audio from whichever chunks happened to arrive with events.
    UtteranceReady {
        segment_seq: u64,
        audio: Arc<Vec<f32>>,
        /// Trailing below-threshold silence samples included in `audio`.
        trailing_silence: usize,
    },
    /// The local VAD closed a legacy-provider segment and the complete PCM is
    /// available before the final decode finishes. It exists only for a
    /// read-only end-of-turn scorer: it never becomes a transcript or gates
    /// the LLM by itself. Queue-backed providers keep using `UtteranceReady`.
    EotCandidate {
        segment_seq: u64,
        audio: Arc<Vec<f32>>,
        /// Trailing below-threshold silence samples included in `audio`.
        trailing_silence: usize,
    },
    /// Live partial transcript (contract P3): emitted while the user speaks.
    ///
    /// Carries `(segment_seq, revision)` identity and the complete current
    /// hypothesis. It is tentative diagnostics: it never gates the LLM, tools,
    /// TTS or a turn commit, and `NoSpeechGate` applies only to the final.
    Speech(PartialTranscript),
    /// Diagnostics-only shadow metrics for one transport segment. Produced by
    /// the production Nemotron provider immediately before the active
    /// authoritative `SpeechEnd`; legacy providers need not synthesize it.
    Shadow(PartialShadowReport),
    /// Authoritative provider final for one acoustic segment (a `.completed`,
    /// including a genuine empty one). This is a transcript snapshot, not an
    /// instruction to answer: the pipeline may merge it with other segments of
    /// the same logical turn before dispatching.
    SpeechEnd {
        segment_seq: u64,
        quality: TranscriptionQuality,
    },
    /// An acoustic segment ended without an authoritative transcript. It is
    /// distinct from an empty `SpeechEnd`: the transcript content is unknown
    /// (timeout, transport failure, pending supersession) or the onset never
    /// confirmed.
    SpeechAborted {
        segment_seq: u64,
        reason: SpeechAbortReason,
    },
}
