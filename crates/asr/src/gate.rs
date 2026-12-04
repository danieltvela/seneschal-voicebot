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
//! 2. On acoustic onset emits [`GateAction::Open`] (or [`GateAction::Resume`]
//!    when a previous final is still in flight): the provider can emit
//!    `SpeechStart` before any transport work, then reset/replay.
//! 3. Feeds the live audio until `hold_ms` of trailing silence; then emits
//!    [`GateAction::Hold`] and stops feeding. The provider translates it into
//!    `input_audio_buffer.commit`: the service returns a final covering the
//!    audio it already received, without depending on its own VAD clock.
//! 4. Returns to idle on the server final ([`UtteranceGate::on_final`]). An
//!    onset while still holding is a new utterance: `Resume` (Phase 3 handles
//!    the pending final without clearing the old transport), never a text
//!    trigger.
//!
//! ## Speech detection
//!
//! Production injects the existing [`SpeechDetector`] (Silero on CPU via
//! `seneschal_core::stt::whisper::load_vad`), so the onset fires from a local
//! acoustic decision *before* the first transcription delta. The detector is
//! probed on `VAD_PROBE_MS` windows (200 ms by default) and its start/end
//! thresholds are the shared `VAD_START_THRESHOLD` / `VAD_END_THRESHOLD`.
//!
//! The historical amplitude gate is kept as an explicit fallback
//! ([`UtteranceGate::new`]): it probes the peak of each 100 ms chunk against
//! `STT_ONSET_PEAK` / `STT_ONSET_END_PEAK`. The provider logs a warning when it
//! falls back — a missing Silero model must never look like a fixed onset.

use std::collections::VecDeque;

use seneschal_core::stt::SpeechDetector;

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

/// Probe window of the amplitude fallback (one legacy chunk).
const PEAK_PROBE_MS: usize = 100;

/// Bound on queued read-only probe observations. Overflow is a diagnostic
/// gap; it never blocks the ASR worker.
pub const MAX_GATE_OBSERVATIONS: usize = 64;

/// Read-only probe observation for the EOT shadow worker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GateObservation {
    /// End-exclusive sample of the probe.
    pub sample: u64,
    pub level: f32,
    pub below_end: bool,
    pub holding: bool,
    /// True only while an acoustic turn is open (or the probe is its onset).
    /// Idle silence must never open a shadow scoring pause.
    pub active: bool,
    /// Start of the current acoustic turn on the same sample clock.
    pub turn_start_sample: u64,
    pub segment_seq: u64,
    /// Monotonic acoustic-turn counter.
    pub turn_index: u64,
}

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
    ///
    /// Emitted for an acoustic onset while no turn is open; the provider emits
    /// `SpeechStart` *before* sending the reset and the replayed audio.
    Open { audio: Vec<f32> },
    /// Acoustic speech resumed while the previous turn is held.
    ///
    /// The provider must emit a new `SpeechStart` immediately but must **not**
    /// reset the transport: the previous final is still in flight. The audio is
    /// buffered and replayed once that final arrives (Phase 3).
    ///
    /// `pre_roll` is the length of the leading ring snapshot inside `audio`.
    /// When a resumed onset is already buffered, the provider appends only the
    /// new tail so the same real samples are never duplicated.
    Resume { audio: Vec<f32>, pre_roll: usize },
    /// Stream the chunk as-is.
    Feed(Vec<f32>),
    /// Trailing silence exhausted: stop feeding until the next onset.
    ///
    /// Emitted once per turn; the server final that follows returns the gate to
    /// idle through [`UtteranceGate::on_final`].
    Hold,
}

/// Level source for the onset decision.
///
/// Model detectors return speech probabilities; the amplitude fallback returns
/// the probe peak. The gate's thresholds are expressed in the same unit as the
/// source it was built with (see [`UtteranceGate::new`] and
/// [`UtteranceGate::with_detector`]).
trait ProbeLevel: Send {
    fn level(&mut self, probe: &[f32]) -> f32;
}

/// Amplitude fallback: the peak of the probe window.
struct PeakLevel;

impl ProbeLevel for PeakLevel {
    fn level(&mut self, probe: &[f32]) -> f32 {
        probe
            .iter()
            .fold(0.0f32, |max, sample| max.max(sample.abs()))
    }
}

/// Production path: the shared [`SpeechDetector`] (Silero on CPU).
struct DetectorLevel {
    detector: Box<dyn SpeechDetector>,
}

impl ProbeLevel for DetectorLevel {
    fn level(&mut self, probe: &[f32]) -> f32 {
        self.detector.probe(probe)
    }
}

/// Acoustic-gated utterance detector with a real-audio pre-roll.
pub struct UtteranceGate {
    enabled: bool,
    preroll_samples: usize,
    hold_samples: usize,
    start_threshold: f32,
    end_threshold: f32,
    probe_samples: usize,
    level: Box<dyn ProbeLevel>,
    sample_rate: usize,

    phase: GatePhase,
    /// Trailing below-threshold samples while open.
    silence_samples: usize,
    /// True once [`GateAction::Hold`] was emitted for the open turn.
    holding: bool,
    /// Audio that preceded the onset (bounded to `preroll_samples`).
    ring: VecDeque<f32>,
    /// Captured samples not yet covered by a completed probe window.
    probe_carry: Vec<f32>,
    /// Total samples consumed from `step`, including `probe_carry`.
    fed_samples: u64,
    /// Monotonic acoustic-turn counter (used only by observations).
    turn_counter: u64,
    /// Start sample of the current acoustic turn (observations only).
    turn_start_sample: u64,
    observations: VecDeque<GateObservation>,
    observation_drops: u64,
}

impl UtteranceGate {
    /// Amplitude fallback: build a gate from millisecond tunables and peak
    /// thresholds, probing each 100 ms chunk.
    ///
    /// Kept for deterministic tests and for the explicit fallback used when the
    /// Silero model is unavailable; production should use
    /// [`UtteranceGate::with_detector`].
    pub fn new(
        enabled: bool,
        preroll_ms: usize,
        hold_ms: usize,
        start_peak: f32,
        end_peak: f32,
        sample_rate: usize,
    ) -> Self {
        Self::build(
            enabled,
            preroll_ms,
            hold_ms,
            PEAK_PROBE_MS,
            start_peak,
            end_peak,
            Box::new(PeakLevel),
            sample_rate,
        )
    }

    /// Detector-backed gate: speech probabilities on `probe_ms` windows.
    ///
    /// The detector is created once per transport session (Silero on CPU), not
    /// per chunk or utterance.
    #[allow(clippy::too_many_arguments)]
    pub fn with_detector(
        enabled: bool,
        preroll_ms: usize,
        hold_ms: usize,
        probe_ms: usize,
        start_threshold: f32,
        end_threshold: f32,
        detector: Box<dyn SpeechDetector>,
        sample_rate: usize,
    ) -> Self {
        Self::build(
            enabled,
            preroll_ms,
            hold_ms,
            probe_ms.max(1),
            start_threshold,
            end_threshold,
            Box::new(DetectorLevel { detector }),
            sample_rate,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build(
        enabled: bool,
        preroll_ms: usize,
        hold_ms: usize,
        probe_ms: usize,
        start_threshold: f32,
        end_threshold: f32,
        level: Box<dyn ProbeLevel>,
        sample_rate: usize,
    ) -> Self {
        let sample_rate = sample_rate.max(1);
        let start_threshold = start_threshold.max(0.0);
        let end_threshold = if end_threshold > start_threshold {
            tracing::warn!(
                target: "asr",
                "Onset end threshold ({end_threshold}) > start threshold ({start_threshold}); clamping"
            );
            start_threshold
        } else {
            end_threshold.max(0.0)
        };
        Self {
            enabled,
            preroll_samples: sample_rate * preroll_ms / 1000,
            // A zero hold would stop feeding before the service can endpoint.
            hold_samples: (sample_rate * hold_ms / 1000).max(sample_rate / 10),
            start_threshold,
            end_threshold,
            probe_samples: (sample_rate * probe_ms.max(1) / 1000).max(1),
            level,
            sample_rate,
            phase: GatePhase::Idle,
            silence_samples: 0,
            holding: false,
            ring: VecDeque::new(),
            probe_carry: Vec::new(),
            fed_samples: 0,
            turn_counter: 0,
            turn_start_sample: 0,
            observations: VecDeque::new(),
            observation_drops: 0,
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

    /// Samples waiting for a complete probe window (diagnostics/tests).
    pub fn probe_carry_len(&self) -> usize {
        self.probe_carry.len()
    }

    /// Drain read-only probe observations. This never changes gate state.
    pub fn drain_observations(&mut self) -> Vec<GateObservation> {
        self.observations.drain(..).collect()
    }

    /// Advance the observation clock over captured audio that was discarded
    /// while the transport was disconnected. Nothing is buffered or probed, but
    /// subsequent observation samples keep the absolute capture timeline (and
    /// therefore stay aligned with the passive WAV recorder).
    pub fn skip(&mut self, samples: usize) {
        self.fed_samples = self.fed_samples.saturating_add(samples as u64);
        self.probe_carry.clear();
        self.ring.clear();
    }

    /// Observations dropped because the bounded queue was full.
    pub fn observation_drops(&self) -> u64 {
        self.observation_drops
    }

    fn push_observation(&mut self, observation: GateObservation) {
        if self.observations.len() >= MAX_GATE_OBSERVATIONS {
            self.observation_drops = self.observation_drops.saturating_add(1);
            return;
        }
        self.observations.push_back(observation);
    }

    /// Consume one chunk of 16 kHz mono f32 audio and decide what to send.
    pub fn step(&mut self, chunk: &[f32]) -> GateAction {
        if chunk.is_empty() {
            return GateAction::Silent;
        }
        if !self.enabled {
            return GateAction::Feed(chunk.to_vec());
        }
        self.fed_samples = self.fed_samples.saturating_add(chunk.len() as u64);

        match self.phase {
            GatePhase::Idle => self.step_idle(chunk),
            GatePhase::Open => self.step_open(chunk),
        }
    }

    /// Idle: buffer captured audio until a full probe window decides onset.
    ///
    /// The probe window is the detector's resolution (`VAD_PROBE_MS`); the
    /// samples are kept verbatim so the pre-roll/onset replay is real audio.
    fn step_idle(&mut self, chunk: &[f32]) -> GateAction {
        self.probe_carry.extend_from_slice(chunk);

        while self.probe_carry.len() >= self.probe_samples {
            let probe: Vec<f32> = self.probe_carry.drain(..self.probe_samples).collect();
            let level = self.level.level(&probe);
            let sample = self
                .fed_samples
                .saturating_sub(self.probe_carry.len() as u64);
            let onset = level >= self.start_threshold;
            let turn_start = if onset {
                sample.saturating_sub(probe.len() as u64)
            } else {
                sample
            };
            self.push_observation(GateObservation {
                sample,
                level,
                below_end: level < self.end_threshold,
                holding: false,
                active: onset,
                turn_start_sample: turn_start,
                segment_seq: self.turn_counter.saturating_add(1),
                turn_index: self.turn_counter.saturating_add(1),
            });
            if onset {
                // Snapshot the pre-onset ring, then the probe that crossed the
                // threshold, then any already-captured audio after it.
                let mut audio = self.ring_snapshot();
                audio.extend_from_slice(&probe);
                audio.extend_from_slice(&self.probe_carry);
                self.probe_carry.clear();

                self.phase = GatePhase::Open;
                self.silence_samples = 0;
                self.holding = false;
                self.turn_counter = self.turn_counter.saturating_add(1);
                self.turn_start_sample = turn_start;
                tracing::debug!(
                    target: "asr",
                    level,
                    threshold = self.start_threshold,
                    "Acoustic onset — opening with {} ms of audio (pre-roll + onset)",
                    audio.len() * 1000 / self.sample_rate,
                );
                return GateAction::Open { audio };
            }
            self.push_ring(&probe);
        }
        GateAction::Silent
    }

    /// Open: probe the streamed audio for the end threshold (hysteresis) and
    /// for a resumed onset once the hold window was reached.
    fn step_open(&mut self, chunk: &[f32]) -> GateAction {
        self.probe_carry.extend_from_slice(chunk);

        while self.probe_carry.len() >= self.probe_samples {
            let probe: Vec<f32> = self.probe_carry.drain(..self.probe_samples).collect();
            let level = self.level.level(&probe);
            let sample = self
                .fed_samples
                .saturating_sub(self.probe_carry.len() as u64);
            self.push_observation(GateObservation {
                sample,
                level,
                below_end: level < self.end_threshold,
                holding: self.holding,
                active: true,
                turn_start_sample: self.turn_start_sample,
                segment_seq: self.turn_counter,
                turn_index: self.turn_counter,
            });

            if self.holding {
                if level >= self.start_threshold {
                    // Speech resumed after the hold window. The provider emits a
                    // new SpeechStart but must keep the old transport alive
                    // until its final arrives (Phase 3).
                    let mut audio = self.ring_snapshot();
                    let pre_roll = audio.len();
                    audio.extend_from_slice(&probe);
                    audio.extend_from_slice(&self.probe_carry);
                    self.probe_carry.clear();

                    self.holding = false;
                    self.silence_samples = 0;
                    tracing::debug!(
                        target: "asr",
                        level,
                        threshold = self.start_threshold,
                        pre_roll,
                        "Speech resumed after hold — pending acoustic onset ({} ms replayed after the final)",
                        audio.len() * 1000 / self.sample_rate,
                    );
                    return GateAction::Resume { audio, pre_roll };
                }
                self.push_ring(&probe);
                continue;
            }

            if level >= self.end_threshold {
                self.silence_samples = 0;
            } else {
                self.silence_samples += probe.len();
            }
            let silence_ms = self.silence_samples * 1000 / self.sample_rate;
            if level < self.end_threshold {
                tracing::debug!(
                    target: "asr",
                    level,
                    threshold = self.end_threshold,
                    silence_ms,
                    "Acoustic silence in the open turn",
                );
            }

            self.push_ring(&probe);
            if self.silence_samples > self.hold_samples {
                self.holding = true;
                tracing::debug!(
                    target: "asr",
                    silence_ms,
                    "Trailing silence reached the hold window — letting the service endpoint"
                );
                return GateAction::Hold;
            }
        }

        if self.holding {
            GateAction::Silent
        } else {
            GateAction::Feed(chunk.to_vec())
        }
    }

    /// The service emitted a final for the open turn.
    ///
    /// The gate returns to idle whether the turn was held or the service
    /// endpointed early: either way there is no streamed turn left locally. If
    /// the user is still speaking, the next detector probe opens a fresh
    /// acoustic segment (and the provider resets the stream then, preserving
    /// N1). A resumed onset whose previous final is still in flight is handled
    /// by the provider without calling this method.
    pub fn on_final(&mut self) {
        if self.phase == GatePhase::Open {
            self.phase = GatePhase::Idle;
            self.silence_samples = 0;
            self.holding = false;
            // The leftover half-probe belongs to the finalized stream.
            self.probe_carry.clear();
        }
    }

    /// Force the gate back to idle (transport failure / recovery).
    pub fn reset(&mut self) {
        self.phase = GatePhase::Idle;
        self.silence_samples = 0;
        self.holding = false;
        self.ring.clear();
        self.probe_carry.clear();
        self.turn_start_sample = 0;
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
    use std::collections::VecDeque;

    const SR: usize = 16_000;
    const CHUNK: usize = SR / 10; // 100 ms

    fn chunk(peak: f32) -> Vec<f32> {
        vec![peak; CHUNK]
    }

    fn gate() -> UtteranceGate {
        UtteranceGate::new(true, 300, 800, 0.02, 0.01, SR)
    }

    /// Scripted speech probabilities: one value per probe window.
    struct ScriptedDetector {
        probs: VecDeque<f32>,
    }

    impl ScriptedDetector {
        fn new(probs: impl IntoIterator<Item = f32>) -> Self {
            Self {
                probs: probs.into_iter().collect(),
            }
        }
    }

    impl SpeechDetector for ScriptedDetector {
        fn probe(&mut self, _chunk: &[f32]) -> f32 {
            self.probs.pop_front().unwrap_or(0.0)
        }
    }

    /// Detector-backed gate with 100 ms probes so one chunk = one probe.
    fn detector_gate(probs: impl IntoIterator<Item = f32>, hold_ms: usize) -> UtteranceGate {
        UtteranceGate::with_detector(
            true,
            300,
            hold_ms,
            100,
            0.6,
            0.4,
            Box::new(ScriptedDetector::new(probs)),
            SR,
        )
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
            GateAction::Open { audio } => {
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
        assert!(matches!(g.step(&chunk(0.2)), GateAction::Open { .. }));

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

    /// The server may endpoint before the local hold window. The gate must
    /// return to idle anyway: the next acoustic probe opens a fresh segment
    /// instead of streaming into a turn the service already closed.
    #[test]
    fn final_while_streaming_returns_the_gate_to_idle() {
        let mut g = gate();
        g.step(&chunk(0.2));
        assert!(g.is_streaming());
        g.on_final();
        assert_eq!(g.phase(), GatePhase::Idle);
    }

    #[test]
    fn speech_resuming_after_hold_emits_resume() {
        let mut g = gate();
        g.step(&chunk(0.2));
        for _ in 0..10 {
            g.step(&chunk(0.0));
        }
        match g.step(&chunk(0.2)) {
            GateAction::Resume { audio, pre_roll } => {
                assert!(!audio.is_empty(), "pre-roll replay");
                assert!(pre_roll > 0, "the ring precedes the new onset");
            }
            other => panic!("expected Resume after hold, got {other:?}"),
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
        assert_eq!(g.end_threshold, 0.02);
    }

    #[test]
    fn zero_hold_still_feeds_one_probe() {
        let g = UtteranceGate::new(true, 300, 0, 0.02, 0.01, SR);
        assert_eq!(g.hold_samples, SR / 10);
    }

    /// Contract P1/P2 for the detector path: the onset fires on the first
    /// speech probe, using the detector's probability — not the audio level.
    #[test]
    fn detector_onset_fires_on_the_first_speech_probe() {
        // 2 probes of quiet capture then speech; the chunks are deliberately
        // quiet (peak 0.005) so the amplitude fallback would never open.
        let mut g = detector_gate([0.05, 0.05, 0.9], 300);
        assert_eq!(g.step(&chunk(0.005)), GateAction::Silent);
        assert_eq!(g.step(&chunk(0.005)), GateAction::Silent);
        match g.step(&chunk(0.005)) {
            GateAction::Open { audio } => {
                assert_eq!(
                    audio.len(),
                    3 * CHUNK,
                    "the two silent probes in the ring + the onset probe"
                );
            }
            other => panic!("expected detector Open, got {other:?}"),
        }
    }

    /// Quiet speech: the detector normalizes the input (`SileroDetector` does
    /// this internally), so the probability crosses the threshold even though
    /// the raw peak is below `STT_ONSET_PEAK`.
    #[test]
    fn quiet_speech_uses_detector_normalization_and_is_not_missed() {
        let mut g = detector_gate([0.9], 300);
        match g.step(&chunk(0.003)) {
            GateAction::Open { .. } => {}
            other => panic!("quiet speech must open via the detector, got {other:?}"),
        }
    }

    /// Low-level noise must not create the historical reset storm: the detector
    /// stays below the start threshold, so no Open/clear is emitted at all.
    #[test]
    fn low_level_noise_does_not_create_repeated_stream_resets() {
        let mut g = detector_gate(std::iter::repeat_n(0.02, 100), 300);
        for _ in 0..100 {
            assert_eq!(
                g.step(&chunk(0.012)),
                GateAction::Silent,
                "noise must never open a transport stream"
            );
        }
        assert_eq!(g.phase(), GatePhase::Idle);
    }

    /// While holding, only a start-threshold crossing resumes the turn; levels
    /// between the end and start thresholds are still silence (hysteresis).
    #[test]
    fn resume_requires_a_start_threshold_crossing() {
        let mut g = detector_gate([0.9, 0.9, 0.1, 0.1, 0.1, 0.1, 0.5, 0.9], 300);
        assert!(matches!(g.step(&chunk(0.5)), GateAction::Open { .. }));
        assert_eq!(g.step(&chunk(0.5)), GateAction::Feed(chunk(0.5)));
        // Four silent probes (400 ms) cross the 300 ms hold window: 300 ms is
        // still fed, the 4th crosses.
        for _ in 0..4 {
            g.step(&chunk(0.0));
        }
        assert!(!g.is_streaming());
        // Below start (0.5 < 0.6) but above end: no resume.
        assert_eq!(g.step(&chunk(0.2)), GateAction::Silent);
        // A real crossing resumes.
        assert!(matches!(g.step(&chunk(0.5)), GateAction::Resume { .. }));
    }

    /// The pre-roll ring must keep every real sample before the oscillator
    /// probe completes: a 200 ms probe spans two 100 ms chunks and the first
    /// chunk must be replayed, not dropped.
    #[test]
    fn detector_probe_preserves_every_real_sample() {
        let mut g = UtteranceGate::with_detector(
            true,
            300,
            800,
            200,
            0.6,
            0.4,
            Box::new(ScriptedDetector::new([0.05, 0.9])),
            SR,
        );
        // First 200 ms probe is silence (kept in the ring).
        assert_eq!(g.step(&chunk(0.001)), GateAction::Silent);
        assert_eq!(g.step(&chunk(0.001)), GateAction::Silent);
        assert_eq!(g.preroll_len(), 2 * CHUNK);
        // The second probe is speech and completes on its second chunk:
        // pre-roll + both chunks of the speech probe.
        assert_eq!(g.step(&chunk(0.3)), GateAction::Silent);
        match g.step(&chunk(0.3)) {
            GateAction::Open { audio } => {
                assert_eq!(audio.len(), 4 * CHUNK, "200 ms pre-roll + 200 ms probe");
                assert!(audio.iter().any(|&s| (s - 0.3).abs() < 1e-6));
            }
            other => panic!("expected Open, got {other:?}"),
        }
    }

    #[test]
    fn skip_advances_the_observation_clock_without_buffering_audio() {
        let mut g = gate();
        g.skip(1_000);
        assert!(matches!(g.step(&chunk(0.5)), GateAction::Open { .. }));
        let observations = g.drain_observations();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].sample, 2_600);
        assert!(observations[0].active);
    }

    #[test]
    fn observations_never_change_the_gate_action_sequence() {
        let probs = [0.9f32, 0.9, 0.1, 0.1, 0.1, 0.9, 0.9, 0.1];
        let mut observed = detector_gate(probs, 300);
        let mut ignored = detector_gate(probs, 300);
        let chunks = [0.5f32, 0.5, 0.0, 0.0, 0.0, 0.5, 0.5, 0.0];
        let mut observations = Vec::new();
        for (index, peak) in chunks.iter().enumerate() {
            let a = observed.step(&chunk(*peak));
            let b = ignored.step(&chunk(*peak));
            assert_eq!(a, b, "chunk {index}");
            observations.extend(observed.drain_observations());
        }
        assert!(!observations.is_empty());
        assert_eq!(observations.len(), chunks.len());
        assert_eq!(ignored.observation_drops(), 0);
    }

    #[test]
    fn observation_sample_offsets_are_chunking_invariant() {
        let probs = [0.1f32; 32];
        let mut uniform = detector_gate(probs, 300);
        let mut irregular = detector_gate(probs, 300);
        let mut uniform_obs = Vec::new();
        let mut irregular_obs = Vec::new();
        for _ in 0..10 {
            uniform.step(&chunk(0.001));
            uniform_obs.extend(uniform.drain_observations());
        }
        let mut remaining = 10 * CHUNK;
        for size in [37usize, 153, 411, 1_399, 2_000] {
            let size = size.min(remaining);
            irregular.step(&vec![0.001f32; size]);
            irregular_obs.extend(irregular.drain_observations());
            remaining -= size;
            if remaining == 0 {
                break;
            }
        }
        if remaining > 0 {
            irregular.step(&vec![0.001f32; remaining]);
            irregular_obs.extend(irregular.drain_observations());
        }
        let uniform_samples: Vec<u64> = uniform_obs.iter().map(|obs| obs.sample).collect();
        let irregular_samples: Vec<u64> = irregular_obs.iter().map(|obs| obs.sample).collect();
        assert_eq!(uniform_samples, irregular_samples);
        assert_eq!(uniform_samples.len(), 10);
        assert_eq!(uniform_samples.first(), Some(&(CHUNK as u64)));
        assert_eq!(uniform_samples.last(), Some(&(10 * CHUNK as u64)));
    }

    #[test]
    fn observations_are_bounded_and_overflow_is_counted() {
        let mut g = gate();
        for _ in 0..500 {
            g.step(&chunk(0.001));
        }
        assert_eq!(g.drain_observations().len(), MAX_GATE_OBSERVATIONS);
        assert!(g.observation_drops() >= 1);
    }

    #[test]
    fn disabled_gate_records_no_observations() {
        let mut g = UtteranceGate::new(false, 300, 800, 0.02, 0.01, SR);
        assert!(matches!(g.step(&chunk(0.0)), GateAction::Feed(_)));
        assert!(g.drain_observations().is_empty());
    }
}
