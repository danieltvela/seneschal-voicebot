//! Short listener signals.
//!
//! A backchannel is a quiet "Mmm." / "¿Quieres continuar?" played while the
//! logical turn is held. It does not allocate an LLM turn and does not touch
//! the pipeline FSM: it only writes audio to the output device. The shared
//! `play_cancel` flag stops it on a real barge-in.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::RwLock;
use tracing::{debug, warn};

use seneschal_core::audio::output::AudioOutput;
use seneschal_core::tts::TtsEngine;

/// Plays short TTS phrases without entering the turn/LLM state machine.
pub struct BackchannelPlayer {
    tts: Arc<RwLock<TtsEngine>>,
    output: Arc<AudioOutput>,
    play_cancel: Arc<AtomicBool>,
    muted: Arc<AtomicBool>,
    enabled: bool,
}

impl BackchannelPlayer {
    pub fn new(
        tts: Arc<RwLock<TtsEngine>>,
        output: Arc<AudioOutput>,
        play_cancel: Arc<AtomicBool>,
        muted: Arc<AtomicBool>,
        enabled: bool,
    ) -> Self {
        Self {
            tts,
            output,
            play_cancel,
            muted,
            enabled,
        }
    }

    /// Play `text` asynchronously. Re-entrant calls are ignored while a
    /// previous backchannel is still synthesizing or playing.
    ///
    /// Returns `true` when this call started playback, `false` when the signal
    /// was disabled, muted, empty, or dropped because another backchannel was
    /// still active. Callers use this to avoid granting a wait for a phrase
    /// that was never spoken.
    pub fn play(&self, text: &str) -> bool {
        if !self.enabled || self.muted.load(Ordering::SeqCst) {
            return false;
        }
        let text = text.trim();
        if text.is_empty() {
            return false;
        }

        // A backchannel is best-effort: do not queue six of them while the
        // user is still thinking.
        static ACTIVE: AtomicBool = AtomicBool::new(false);
        if ACTIVE.swap(true, Ordering::SeqCst) {
            debug!(target: "voice", "Backchannel already active; skipping");
            return false;
        }

        let tts = Arc::clone(&self.tts);
        let output = Arc::clone(&self.output);
        let play_cancel = Arc::clone(&self.play_cancel);
        let text = text.to_string();

        tokio::spawn(async move {
            let result = play_one(tts, output, play_cancel, text).await;
            if let Err(error) = result {
                debug!(target: "voice", %error, "Backchannel playback failed");
            }
            ACTIVE.store(false, Ordering::SeqCst);
        });
        true
    }
}

async fn play_one(
    tts: Arc<RwLock<TtsEngine>>,
    output: Arc<AudioOutput>,
    play_cancel: Arc<AtomicBool>,
    text: String,
) -> Result<(), String> {
    if play_cancel.load(Ordering::Relaxed) {
        debug!(target: "voice", "Backchannel skipped: playback is cancelled");
        return Ok(());
    }

    let (mut rx, sample_rate) = {
        let engine = tts.read().await;
        match engine.synthesize_stream(&text).await {
            Ok(stream) => (stream.rx, stream.sample_rate),
            Err(error) => return Err(format!("synthesis failed: {error}")),
        }
    };

    let mut samples: Vec<f32> = Vec::new();
    while let Some(chunk) = rx.recv().await {
        if play_cancel.load(Ordering::Relaxed) {
            debug!(target: "voice", "Backchannel cancelled during synthesis");
            return Ok(());
        }
        samples.extend_from_slice(&chunk);
    }
    if samples.is_empty() || play_cancel.load(Ordering::Relaxed) {
        return Ok(());
    }

    let output_for_task = Arc::clone(&output);
    let cancel = Arc::clone(&play_cancel);
    tokio::task::spawn_blocking(move || {
        output_for_task.play_blocking(&samples, sample_rate, &cancel)
    })
    .await
    .map_err(|error| format!("playback task failed: {error}"))?
    .map_err(|error| {
        warn!(target: "voice", %error, "Backchannel output failed");
        error.to_string()
    })
}
