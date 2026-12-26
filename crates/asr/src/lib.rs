//! Queue-backed Nemotron ASR.
//!
//! Captured PCM is segmented locally by the shared Silero `VadSegmenter`.
//! Each closed utterance carries its complete audio to a single FIFO worker,
//! which sends one HTTP transcription request per utterance. A fresh request
//! has no shared model state, so there is no per-utterance stream reset, no
//! clear acknowledgement and no late final from a previous transport.
//!
//! `SpeechStart` is emitted at the acoustic onset; `UtteranceReady` carries the
//! complete PCM; `SpeechEnd`/`SpeechAborted` is the terminal ASR disposition.

pub mod client;
pub mod config;
pub mod realtime;
pub mod runtime;

pub use client::NemotronClient;
pub use config::AsrConfig;
pub use runtime::NemotronRuntimeProvider;

/// Build the default Nemotron runtime provider.
pub fn create_provider(
    config: &seneschal_common::config::Config,
) -> anyhow::Result<Box<dyn seneschal_core::stt::SttProvider>> {
    let cfg = AsrConfig::from_config(config)?;
    Ok(Box::new(NemotronRuntimeProvider::new(cfg)?))
}
