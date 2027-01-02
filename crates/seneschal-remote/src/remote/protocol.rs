use serde::{Deserialize, Serialize};

// ── Client → Server (text frames) ───────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ClientMessage {
    /// First message on an unauthenticated WebSocket upgrade. Tokens are sent
    /// here (or in `Authorization: Bearer`) and never in query strings.
    #[serde(rename = "auth")]
    Auth { token: String },
    #[serde(rename = "session.start")]
    SessionStart {
        #[serde(default = "default_sample_rate")]
        sample_rate: u32,
    },
    #[serde(rename = "barge_in")]
    BargeIn,
}

fn default_sample_rate() -> u32 {
    16000
}

// ── Server → Client (text frames) ───────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
#[allow(dead_code)]
pub enum ServerMessage {
    #[serde(rename = "auth.ok")]
    AuthOk,
    #[serde(rename = "session.ready")]
    SessionReady,
    #[serde(rename = "transcript")]
    Transcript { text: String },
    #[serde(rename = "response.text")]
    ResponseText { text: String },
    #[serde(rename = "response.end")]
    ResponseEnd,
    #[serde(rename = "audio.start")]
    AudioStart,
    #[serde(rename = "audio.end")]
    AudioEnd,
    #[serde(rename = "error")]
    Error { message: String },
}

/// TTS audio packet sent from the pipeline to the WebSocket sink task.
///
/// Defined in `seneschal-common` so the core pipeline can produce packets without a
/// circular dependency on this crate.
pub use seneschal_common::TtsAudioPacket;
