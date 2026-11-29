//! Client-side utterance gating for the Nemotron realtime session.
//!
//! `nemotron-asr` keeps its cache-aware encoder and RNNT predictor state across
//! utterances: at a server-side EOU it only resets the per-utterance output.
//! After roughly 20 s of continuously streamed audio (speech *or* silence) the
//! model progressively loses the onset of the next utterance. Measured against
//! the reference service with leading silence before a fixed phrase:
//!
//! | leading silence | transcript |
//! |---|---|
//! | 0–19 s | full phrase |
//! | 20 s | first words lost |
//! | 21 s | empty final |
//! | 22 s | first words lost |
//!
//! Sending `input_audio_buffer.clear` before each utterance resets the stream
//! and the onset survives in 10/10 consecutive turns. This is the same class of
//! regression the project already fixed for `speech` (macOS) and the legacy
//! OpenAI provider with a real-audio pre-roll (contract P4), and it is *not*
//! about Seneschal discarding chunks: the audio is only withheld here so the
//! model never sees long stretches that are not part of an utterance.
//!
//! The gate therefore:
//!
//! 1. While idle keeps only the last `preroll_ms` of audio (real-audio ring).
//! 2. On speech onset emits [`GateAction::Open`]: the provider resets the
//!    session (`clear`) and replays the ring, so the onset is preserved.
//! 3. Feeds the live audio until `hold_ms` of trailing silence; then emits
//!    [`GateAction::Hold`] and stops feeding. The service's own VAD endpointing
//!    (`endpointing_ms`) fires the final on the audio it already has.
//! 4. Returns to idle on the server final ([`UtteranceGate::on_final`]). An
//!    onset while still holding is a new utterance: `Open` again, with the
//!    clear that supersedes the previous turn.
//!
//! Speech detection is an amplitude gate with hysteresis. The thresholds are
//! configurable because capture levels vary a lot on Linux (a USB/Bluetooth
//! speakerphone delivers 20–40 dB below full scale).

use std::collections::VecDeque;

/// Pipeline rate the gate runs at (16 kHz mono).
const GATE_SAMPLE_RATE: usize = 16_000;

/// Default pre-roll: real audio kept before the detected onset (contract P4).
pub const DEFAULT_PREROLL_MS: usize = 300;

/// Default trailing silence that keeps feeding the turn before `Hold`.
///
/// It must exceed the server `endpointing_ms` so the endpointer can fire on the
/// audio it received; the extra margin covers the decode clock lag (~1 chunk).
pub const DEFAULT_HOLD_MS: usize = 800;

/// Default onset threshold (peak of a chunk) when no turn is open.
pub const DEFAULT_ONSET_PEAK: f32 = 0.02;

/// Default end threshold (peak) once a turn is open — hysteresis.
pub const DEFAULT_ONSET_END_PEAK: f32 = 0.01;

/// Gate phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GatePhase {
    /// No streamed turn: audio only enters the pre-roll ring.
    Idle,
    /// A streamed turn is being fed to the service.
    Open,
}

/// What the provider must do with one chunk of captured audio.
#[derive(Debug, Clone, PartialEq)]
pub enum GateAction {
    /// Drop the chunk (silence while idle, or past the hold window).
    Silent,
    /// Reset the session and stream this audio as the start of a fresh turn.
    Open(Vec<f32>),
    /// Stream the chunk as-is.
    Feed(Vec<f32>),
    /// Trailing silence exhausted: stop feeding until the next onset.
    ///
    /// Emitted once per turn; the server final that follows returns the gate to
    /// idle through [`UtteranceGate::on_final`].
    Hold,
}

/// Amplitude-gated utterance detector with a real-audio pre-roll.
#[derive(Debug)]
pub struct UtteranceGate {
    enabled: bool,
    preroll_samples: usize,
    hold_samples: usize,
    start_peak: f32,
    end_peak: f32,

    phase: GatePhase,
    /// Trailing below-threshold samples while open.
    silence_samples: usize,
    /// True once [`GateAction::Hold`] was emitted for the open turn.
    holding: bool,
    /// Pre-onset audio (bounded to `preroll_samples`).
    ring: VecDeque<f32>,
}

impl UtteranceGate {
    /// Build a gate from millisecond tunables and peak thresholds.
    pub fn new(
        enabled: bool,
        preroll_ms: usize,
        hold_ms: usize,
        start_peak: f32,
        end_peak: f32,
        sample_rate: usize,
    ) -> Self {
        let start_peak = start_peak.max(0.0);
        let end_peak = if end_peak > start_peak {
            tracing::warn!(
                target: "asr",
                "STT_ONSET_END_PEAK ({end_peak}) > STT_ONSET_PEAK ({start_peak}); clamping"
            );
            start_peak
        } else {
            end_peak.max(0.0)
        };
        Self {
            enabled,
            preroll_samples: sample_rate * preroll_ms / 1000,
            // A zero hold would stop feeding before the service can endpoint.
            hold_samples: (sample_rate * hold_ms / 1000).max(sample_rate / 10),
            start_peak,
            end_peak,
            phase: GatePhase::Idle,
            silence_samples: 0,
            holding: false,
            ring: VecDeque::new(),
        }
    }

    pub fn phase(&self) -> GatePhase {
        self.phase
    }

    /// True while audio is being streamed for an open turn.
    pub fn is_streaming(&self) -> bool {
        self.phase == GatePhase::Open && !self.holding
    }

    /// True when no turn exists at all (idle or already finalized).
    ///
    /// The idle keepalive may only reset the session in this state: during the
    /// hold window the turn's final is still in flight, and a `clear` would
    /// discard the audio before the service endpoints it.
    pub fn is_idle(&self) -> bool {
        self.phase == GatePhase::Idle
    }

    /// Samples currently held in the pre-roll ring (diagnostics/tests).
    pub fn preroll_len(&self) -> usize {
        self.ring.len()
    }

    /// Consume one chunk of 16 kHz mono f32 audio and decide what to send.
    pub fn step(&mut self, chunk: &[f32]) -> GateAction {
        if chunk.is_empty() {
            return GateAction::Silent;
        }
        if !self.enabled {
            return GateAction::Feed(chunk.to_vec());
        }

        let peak = chunk
            .iter()
            .fold(0.0f32, |max, sample| max.max(sample.abs()));
        match self.phase {
            GatePhase::Idle => {
                if peak >= self.start_peak {
                    // Snapshot the pre-onset ring *before* the onset chunk, so
                    // the replayed audio is `preroll_ms` + this chunk.
                    let mut audio = self.ring_snapshot();
                    audio.extend_from_slice(chunk);
                    self.phase = GatePhase::Open;
                    self.silence_samples = 0;
                    self.holding = false;
                    tracing::debug!(
                        target: "asr",
                        "Turn onset (peak={peak:.3}) — resetting the realtime stream with {} ms of audio (pre-roll + onset)",
                        audio.len() * 1000 / GATE_SAMPLE_RATE,
                    );
                    GateAction::Open(audio)
                } else {
                    self.push_ring(chunk);
                    GateAction::Silent
                }
            }
            GatePhase::Open => {
                if peak >= self.end_peak {
                    if self.holding {
                        // Speech resumed after the hold window: treat it as a new
                        // utterance (the previous turn may already be closed or
                        // about to be), and start it on a fresh stream.
                        let mut audio = self.ring_snapshot();
                        audio.extend_from_slice(chunk);
                        self.push_ring(chunk);
                        self.holding = false;
                        self.silence_samples = 0;
                        tracing::debug!(
                            target: "asr",
                            "Speech resumed after hold (peak={peak:.3}) — resetting the stream"
                        );
                        return GateAction::Open(audio);
                    }
                    self.push_ring(chunk);
                    self.silence_samples = 0;
                    GateAction::Feed(chunk.to_vec())
                } else {
                    self.push_ring(chunk);
                    self.silence_samples += chunk.len();
                    if self.silence_samples <= self.hold_samples {
                        GateAction::Feed(chunk.to_vec())
                    } else if self.holding {
                        GateAction::Silent
                    } else {
                        self.holding = true;
                        tracing::debug!(
                            target: "asr",
                            "Trailing silence reached the hold window — letting the service endpoint"
                        );
                        GateAction::Hold
                    }
                }
            }
        }
    }

    /// The service emitted a final. Reset to idle when the turn was already
    /// held; while audio is still streaming the final belongs to audio we no
    /// longer control, so the gate stays open (the pipeline drops stale seqs).
    pub fn on_final(&mut self) {
        if self.phase == GatePhase::Open && self.holding {
            self.phase = GatePhase::Idle;
            self.silence_samples = 0;
            self.holding = false;
        }
    }

    /// Force the gate back to idle (transport failure / new session).
    pub fn reset(&mut self) {
        self.phase = GatePhase::Idle;
        self.silence_samples = 0;
        self.holding = false;
        self.ring.clear();
    }

    fn push_ring(&mut self, chunk: &[f32]) {
        if self.preroll_samples == 0 {
            return;
        }
        self.ring.extend(chunk.iter().copied());
        let overflow = self.ring.len().saturating_sub(self.preroll_samples);
        if overflow > 0 {
            self.ring.drain(..overflow);
        }
    }

    fn ring_snapshot(&self) -> Vec<f32> {
        self.ring.iter().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: usize = 16_000;
    const CHUNK: usize = SR / 10; // 100 ms

    fn chunk(peak: f32) -> Vec<f32> {
        vec![peak; CHUNK]
    }

    fn gate() -> UtteranceGate {
        UtteranceGate::new(true, 300, 800, 0.02, 0.01, SR)
    }

    #[test]
    fn silence_is_dropped_while_idle() {
        let mut g = gate();
        for _ in 0..50 {
            assert_eq!(g.step(&chunk(0.0)), GateAction::Silent);
        }
        assert_eq!(g.phase(), GatePhase::Idle);
        // Only the bounded pre-roll ring is kept; nothing is streamed.
        assert_eq!(g.preroll_len(), 3 * CHUNK);
        assert!(!g.is_streaming());
    }

    #[test]
    fn onset_opens_with_pre_roll_including_the_onset_chunk() {
        let mut g = gate();
        // 1 s of quiet audio: the ring keeps the last 300 ms.
        for _ in 0..10 {
            g.step(&chunk(0.001));
        }
        assert_eq!(g.preroll_len(), 3 * CHUNK);

        match g.step(&chunk(0.2)) {
            GateAction::Open(audio) => {
                // 300 ms of pre-roll + the 100 ms onset chunk.
                assert_eq!(audio.len(), 4 * CHUNK);
                assert!(audio.iter().all(|&s| s > 0.0));
            }
            other => panic!("expected Open, got {other:?}"),
        }
        assert_eq!(g.phase(), GatePhase::Open);
        assert!(g.is_streaming());
    }

    #[test]
    fn open_turn_feeds_speech_then_holds_after_trailing_silence() {
        let mut g = gate();
        assert!(matches!(g.step(&chunk(0.2)), GateAction::Open(_)));

        // Speech keeps streaming.
        for _ in 0..5 {
            assert_eq!(g.step(&chunk(0.2)), GateAction::Feed(chunk(0.2)));
        }

        // 800 ms hold window: 8 probes are still fed.
        for i in 0..8 {
            assert_eq!(
                g.step(&chunk(0.0)),
                GateAction::Feed(chunk(0.0)),
                "probe {i} inside the hold window"
            );
            assert!(g.is_streaming());
        }
        // The 9th crosses it: Hold once.
        assert_eq!(g.step(&chunk(0.0)), GateAction::Hold);
        assert!(!g.is_streaming());
        // Further silence is dropped.
        assert_eq!(g.step(&chunk(0.0)), GateAction::Silent);
    }

    #[test]
    fn final_returns_a_held_turn_to_idle() {
        let mut g = gate();
        g.step(&chunk(0.2));
        for _ in 0..10 {
            g.step(&chunk(0.0));
        }
        assert!(!g.is_streaming());
        g.on_final();
        assert_eq!(g.phase(), GatePhase::Idle);
    }

    #[test]
    fn final_does_not_close_a_turn_that_is_still_streaming() {
        let mut g = gate();
        g.step(&chunk(0.2));
        // A final arrives for audio from a superseded turn while speech streams.
        g.on_final();
        assert_eq!(g.phase(), GatePhase::Open);
        assert!(g.is_streaming());
    }

    #[test]
    fn speech_resuming_after_hold_opens_a_fresh_stream() {
        let mut g = gate();
        g.step(&chunk(0.2));
        for _ in 0..10 {
            g.step(&chunk(0.0));
        }
        match g.step(&chunk(0.2)) {
            GateAction::Open(audio) => assert!(!audio.is_empty(), "pre-roll replay"),
            other => panic!("expected Open after hold, got {other:?}"),
        }
        assert!(g.is_streaming());
    }

    #[test]
    fn disabled_gate_passes_audio_through() {
        let mut g = UtteranceGate::new(false, 300, 800, 0.02, 0.01, SR);
        assert_eq!(g.step(&chunk(0.0)), GateAction::Feed(chunk(0.0)));
        assert_eq!(g.phase(), GatePhase::Idle);
    }

    #[test]
    fn preroll_is_capped() {
        let mut g = gate();
        for _ in 0..100 {
            g.step(&chunk(0.001));
        }
        assert_eq!(g.preroll_len(), 3 * CHUNK);
    }

    #[test]
    fn end_threshold_above_start_is_clamped() {
        let g = UtteranceGate::new(true, 300, 800, 0.02, 0.5, SR);
        assert_eq!(g.end_peak, 0.02);
    }

    #[test]
    fn zero_hold_still_feeds_one_probe() {
        let g = UtteranceGate::new(true, 300, 0, 0.02, 0.01, SR);
        assert_eq!(g.hold_samples, SR / 10);
    }
}
