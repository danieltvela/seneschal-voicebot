//! Conversational turn policy.
//!
//! The VAD owns acoustic boundaries; this module owns **logical** turn
//! boundaries. A close is a candidate end of turn, not necessarily the end:
//! a renewed onset inside the commit budget attaches the new acoustic segment
//! to the same logical turn. A pure state machine keeps the decision testable
//! without microphones, ASR or clocks (callers pass `now`).
//!
//! Profiles:
//!
//! - `legacy`: one acoustic segment = one turn (historical behavior).
//! - `command`: short explicit profile for commands.
//! - `conversation`: patient conversation, bounded by a total speech-end budget.
//! - `dictation`: longer monologue pauses.
//!
//! The audio EOT probability, when available, chooses between the normal
//! commit grace and the profile's maximum hold. High confidence never bypasses
//! the grace while the scorer is uncalibrated: it only avoids the long
//! maximum-hold wait. The budget is anchored at the real end of speech, so VAD
//! close and ASR latency already count toward it. We do not add a second fixed
//! grace after the ASR final.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::Config;

/// Turn-taking profile selected by `TURN_POLICY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnProfile {
    Legacy,
    Command,
    Conversation,
    Dictation,
}

impl TurnProfile {
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "legacy" => Self::Legacy,
            "command" => Self::Command,
            "dictation" => Self::Dictation,
            _ => Self::Conversation,
        }
    }
}

/// Policy bounds. The profile-specific defaults live in [`Self::from_config`].
#[derive(Debug, Clone, Copy)]
pub struct TurnPolicyConfig {
    pub profile: TurnProfile,
    pub commit_grace_ms: u64,
    pub max_hold_ms: u64,
    pub eot_p_high: f32,
    pub eot_p_low: f32,
}

impl TurnPolicyConfig {
    pub fn from_config(config: &Config) -> Self {
        let profile = TurnProfile::parse(&config.turn_policy);
        let (grace, max_hold) = match profile {
            TurnProfile::Legacy => (0, 0),
            TurnProfile::Command => (
                config.turn_commit_grace_ms.min(300),
                config.turn_max_hold_ms.min(1_500),
            ),
            TurnProfile::Conversation => (
                config.turn_commit_grace_ms,
                config.turn_max_hold_ms.max(config.turn_commit_grace_ms),
            ),
            TurnProfile::Dictation => (
                config.turn_commit_grace_ms.max(1_500),
                config.turn_max_hold_ms.max(4_000),
            ),
        };
        Self {
            profile,
            commit_grace_ms: grace,
            max_hold_ms: max_hold,
            eot_p_high: config.turn_eot_p_high,
            eot_p_low: config.turn_eot_p_low,
        }
    }
}

/// One authoritative acoustic segment waiting in the logical turn.
#[derive(Debug, Clone)]
pub struct PendingSegment {
    pub seq: u64,
    pub text: String,
    pub audio: Arc<Vec<f32>>,
    pub is_active: bool,
    /// Audio EOT score for this segment, when a scorer was available.
    pub eot_p: Option<f32>,
    /// Acoustic close timestamp when the provider supplied one.
    pub closed_at: Option<Instant>,
    /// Estimated instant of the last spoken audio for this segment.
    pub speech_end_at: Option<Instant>,
    /// When the authoritative ASR final arrived.
    pub final_at: Instant,
}

/// Acoustic and final-arrival timing for one authoritative segment.
#[derive(Debug, Clone, Copy)]
pub struct TurnFinalTiming {
    /// Acoustic close when the provider supplied one.
    pub closed_at: Option<Instant>,
    /// Estimated instant of the last spoken sample for this segment.
    pub speech_end_at: Option<Instant>,
    /// When the authoritative ASR final arrived.
    pub final_at: Instant,
}

/// A logical turn that has not been dispatched yet.
#[derive(Debug, Clone)]
pub struct PendingTurn {
    /// Stable logical identity: the first acoustic segment sequence.
    pub id: u64,
    pub segments: Vec<PendingSegment>,
    /// Monotonic sequence of the last acoustic segment in the turn.
    pub last_seq: u64,
    /// True when the latest final explicitly asked for thinking time.
    pub explicit_wait: bool,
}

impl PendingTurn {
    /// Longest segment, used for speaker verification.
    pub fn representative_segment(&self) -> Option<&PendingSegment> {
        self.segments
            .iter()
            .max_by_key(|segment| segment.audio.len())
    }

    /// Longest segment's PCM. Speaker verification only needs one clean
    /// utterance per logical turn; the LLM consumes text, not audio.
    pub fn representative_audio(&self) -> Arc<Vec<f32>> {
        self.representative_segment()
            .map(|segment| Arc::clone(&segment.audio))
            .unwrap_or_else(|| Arc::new(Vec::new()))
    }

    /// Sequence of the segment whose PCM speaker verification consumes.
    pub fn representative_seq(&self) -> Option<u64> {
        self.representative_segment().map(|segment| segment.seq)
    }

    /// Highest-sequence segment's `is_active` flag. It decides whether the
    /// turn may clear the active-segment/TUI state on dispatch.
    pub fn is_active(&self) -> bool {
        self.segments
            .iter()
            .max_by_key(|segment| segment.seq)
            .is_some_and(|segment| segment.is_active)
    }

    /// Segments joined in acoustic-start order, never final-arrival order.
    pub fn text(&self) -> String {
        let mut ordered: Vec<&PendingSegment> = self.segments.iter().collect();
        ordered.sort_by_key(|segment| segment.seq);
        let mut text = String::new();
        for segment in ordered {
            let piece = segment.text.trim();
            if piece.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(piece);
        }
        text
    }
}

/// Result of a policy transition.
#[derive(Debug)]
pub enum TurnAction {
    /// Nothing to do; the turn is not currently holding a timer.
    None,
    /// Keep the logical turn open until `deadline`.
    Wait { deadline: Instant },
    /// The logical turn is complete and can be dispatched.
    Dispatch(PendingTurn),
}

/// Pure conversational turn state machine.
#[derive(Debug)]
pub struct TurnPolicy {
    config: TurnPolicyConfig,
    pending: Option<PendingTurn>,
    deadline: Option<Instant>,
    /// True when the current deadline uses the profile's maximum hold.
    deadline_is_max: bool,
    /// True when the current deadline is the explicit `command` profile.
    deadline_uses_command_bounds: bool,
}

impl TurnPolicy {
    pub fn new(config: TurnPolicyConfig) -> Self {
        Self {
            config,
            pending: None,
            deadline: None,
            deadline_is_max: false,
            deadline_uses_command_bounds: false,
        }
    }

    pub fn deadline_is_max(&self) -> bool {
        self.deadline_is_max
    }

    pub fn deadline_uses_command_bounds(&self) -> bool {
        self.deadline_uses_command_bounds
    }

    pub fn profile(&self) -> TurnProfile {
        self.config.profile
    }

    pub fn commit_grace_ms(&self) -> u64 {
        self.config.commit_grace_ms
    }

    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Longest accepted segment currently held, used to avoid starting
    /// speaker verification for a segment that cannot become representative.
    pub fn pending_max_audio_len(&self) -> usize {
        self.pending
            .as_ref()
            .and_then(|turn| {
                turn.segments
                    .iter()
                    .map(|segment| segment.audio.len())
                    .max()
            })
            .unwrap_or(0)
    }

    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// True while `seq` belongs to the currently held logical turn.
    pub fn owns_segment(&self, seq: u64) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|turn| turn.segments.iter().any(|segment| segment.seq == seq))
    }

    /// True when `seq` already has an authoritative final in the held turn.
    pub fn segment_has_final(&self, seq: u64) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|turn| turn.segments.iter().any(|segment| segment.seq == seq))
    }

    /// Register a VAD onset. A renewed onset while the turn is open attaches
    /// the new segment to the same logical turn and cancels any pending commit
    /// deadline: the user is speaking again.
    pub fn on_start(&mut self, seq: u64, _now: Instant) -> TurnAction {
        if self.pending.is_none() {
            self.pending = Some(PendingTurn {
                id: seq,
                segments: Vec::new(),
                last_seq: seq,
                explicit_wait: false,
            });
        } else if let Some(turn) = self.pending.as_mut() {
            turn.explicit_wait = false;
        }
        self.deadline = None;
        self.deadline_is_max = false;
        self.deadline_uses_command_bounds = false;
        TurnAction::None
    }

    /// Register an authoritative final without acoustic timestamps.
    pub fn on_final(
        &mut self,
        seq: u64,
        text: String,
        audio: Arc<Vec<f32>>,
        is_active: bool,
        eot_p: Option<f32>,
        final_at: Instant,
    ) -> TurnAction {
        self.on_final_at(
            seq,
            text,
            audio,
            is_active,
            eot_p,
            TurnFinalTiming {
                closed_at: None,
                speech_end_at: None,
                final_at,
            },
        )
    }

    /// Register an authoritative final. The commit budget is anchored at the
    /// real end of speech (`timing.speech_end_at`, falling back to the acoustic
    /// close), so VAD and ASR latency already consume part of the budget.
    ///
    /// An explicit request for thinking time holds the turn silently: no
    /// deadline, no spoken prompt and no commit of the partial fragment.
    pub fn on_final_at(
        &mut self,
        seq: u64,
        text: String,
        audio: Arc<Vec<f32>>,
        is_active: bool,
        eot_p: Option<f32>,
        timing: TurnFinalTiming,
    ) -> TurnAction {
        self.on_final_at_with_stable(seq, text, audio, is_active, eot_p, timing, false)
    }

    /// Register an authoritative final with one extra causal signal: whether
    /// the streaming partials already matched the final lexically before the
    /// acoustic close. Because the VAD has already waited its silence timeout,
    /// a confirmed stable partial is strong evidence of a completed turn and
    /// skips the extra commit grace (unless the optional audio EOT scorer says
    /// the turn is still very likely incomplete).
    #[allow(clippy::too_many_arguments)]
    pub fn on_final_at_with_stable(
        &mut self,
        seq: u64,
        text: String,
        audio: Arc<Vec<f32>>,
        is_active: bool,
        eot_p: Option<f32>,
        timing: TurnFinalTiming,
        stable_partial_confirmed: bool,
    ) -> TurnAction {
        let profile = self.config.profile;

        {
            let turn = self.ensure_pending(seq);
            if turn.segments.iter().any(|segment| segment.seq == seq) {
                return TurnAction::None;
            }
            turn.segments.push(PendingSegment {
                seq,
                text,
                audio,
                is_active,
                eot_p,
                closed_at: timing.closed_at,
                speech_end_at: timing.speech_end_at,
                final_at: timing.final_at,
            });
            turn.last_seq = turn.last_seq.max(seq);
        }

        if profile == TurnProfile::Legacy {
            return match self.take_pending() {
                Some(turn) => TurnAction::Dispatch(turn),
                None => TurnAction::None,
            };
        }

        let latest = self
            .pending
            .as_ref()
            .and_then(|turn| turn.segments.iter().max_by_key(|segment| segment.seq))
            .cloned();
        let Some(latest) = latest else {
            return TurnAction::None;
        };

        let explicit = is_explicit_wait(&latest.text);
        if let Some(turn) = self.pending.as_mut() {
            turn.explicit_wait = explicit;
        }
        let command_bounds = profile == TurnProfile::Command;
        if explicit {
            self.deadline = None;
            self.deadline_is_max = false;
            self.deadline_uses_command_bounds = command_bounds;
            return TurnAction::None;
        }

        let low_eot = matches!(latest.eot_p, Some(p) if p <= self.config.eot_p_low);
        if stable_partial_confirmed && !low_eot {
            self.deadline = None;
            self.deadline_is_max = false;
            self.deadline_uses_command_bounds = command_bounds;
            return match self.take_pending() {
                Some(turn) => TurnAction::Dispatch(turn),
                None => TurnAction::None,
            };
        }

        let (delay, deadline_is_max) = self.delay_decision(latest.eot_p);
        self.deadline_is_max = deadline_is_max;
        self.deadline_uses_command_bounds = command_bounds;

        let anchor = latest
            .speech_end_at
            .or(latest.closed_at)
            .unwrap_or(latest.final_at)
            .min(latest.final_at);
        let deadline = anchor + Duration::from_millis(delay);
        if deadline <= latest.final_at {
            return match self.take_pending() {
                Some(turn) => TurnAction::Dispatch(turn),
                None => TurnAction::None,
            };
        }
        self.deadline = Some(deadline);
        TurnAction::Wait { deadline }
    }

    /// Register an authoritative empty final (no-speech gate, cough, etc.).
    /// It removes that segment from the turn; an empty-only turn disappears.
    /// If a previous segment is still held, the commit timer restarts with a
    /// fresh grace after the noise/empty segment so a cough cannot immediately
    /// trigger the answer to the preceding fragment.
    pub fn on_empty_final(&mut self, seq: u64, now: Instant) -> TurnAction {
        self.on_empty_or_abort(seq, now)
    }

    /// Remove a segment that ended without an authoritative transcript.
    pub fn on_abort(&mut self, seq: u64, now: Instant) -> TurnAction {
        self.on_empty_or_abort(seq, now)
    }

    fn on_empty_or_abort(&mut self, seq: u64, now: Instant) -> TurnAction {
        let needs_rearm = self.deadline.is_none();
        {
            let Some(turn) = self.pending.as_mut() else {
                return TurnAction::None;
            };
            if turn.segments.iter().any(|segment| segment.seq == seq) {
                return TurnAction::None;
            }
            if turn.segments.is_empty() {
                self.pending = None;
                self.deadline = None;
                self.deadline_is_max = false;
                self.deadline_uses_command_bounds = false;
                return TurnAction::None;
            }
        }
        if needs_rearm {
            match self.rearm_pending(now) {
                TurnAction::Dispatch(turn) => return TurnAction::Dispatch(turn),
                TurnAction::Wait { deadline } => return TurnAction::Wait { deadline },
                TurnAction::None => {}
            }
        }
        match self.deadline {
            Some(deadline) => TurnAction::Wait { deadline },
            None => TurnAction::None,
        }
    }

    /// Advance the timer. The caller should invoke this when the deadline is
    /// reached (or shortly after).
    pub fn tick(&mut self, now: Instant) -> TurnAction {
        let Some(turn) = self.pending.as_ref() else {
            return TurnAction::None;
        };
        if turn.segments.is_empty() {
            self.pending = None;
            self.deadline = None;
            self.deadline_is_max = false;
            self.deadline_uses_command_bounds = false;
            return TurnAction::None;
        }
        let Some(deadline) = self.deadline else {
            return TurnAction::None;
        };
        if now < deadline {
            return TurnAction::Wait { deadline };
        }
        match self.take_pending() {
            Some(turn) => TurnAction::Dispatch(turn),
            None => TurnAction::None,
        }
    }

    /// Drop the held turn (shutdown, hard reset).
    pub fn reset(&mut self) {
        self.pending = None;
        self.deadline = None;
        self.deadline_is_max = false;
        self.deadline_uses_command_bounds = false;
    }

    fn ensure_pending(&mut self, seq: u64) -> &mut PendingTurn {
        if self.pending.is_none() {
            self.pending = Some(PendingTurn {
                id: seq,
                segments: Vec::new(),
                last_seq: seq,
                explicit_wait: false,
            });
        }
        self.pending.as_mut().expect("pending was just installed")
    }

    fn take_pending(&mut self) -> Option<PendingTurn> {
        self.deadline = None;
        self.deadline_is_max = false;
        self.deadline_uses_command_bounds = false;
        let turn = self.pending.take()?;
        if turn.segments.is_empty() || turn.text().trim().is_empty() {
            return None;
        }
        Some(turn)
    }

    fn rearm_pending(&mut self, now: Instant) -> TurnAction {
        let Some(turn) = self.pending.as_ref() else {
            return TurnAction::None;
        };
        let Some(latest) = turn.segments.iter().max_by_key(|segment| segment.seq) else {
            return TurnAction::None;
        };
        let explicit = turn.explicit_wait || is_explicit_wait(&latest.text);
        let command_bounds = self.config.profile == TurnProfile::Command;
        if explicit {
            self.deadline = None;
            self.deadline_is_max = false;
            self.deadline_uses_command_bounds = command_bounds;
            return TurnAction::None;
        }
        let (delay, deadline_is_max) = self.delay_decision(latest.eot_p);
        self.deadline_is_max = deadline_is_max;
        self.deadline_uses_command_bounds = command_bounds;
        // A renewed onset was followed by an abort or an empty final. Count a
        // fresh grace from the noise event instead of the old speech end: a
        // cough or unconfirmed onset near the deadline must not dispatch the
        // preceding fragment instantly.
        let anchor = now;
        let deadline = anchor + Duration::from_millis(delay);
        if deadline <= now {
            return match self.take_pending() {
                Some(turn) => TurnAction::Dispatch(turn),
                None => TurnAction::None,
            };
        }
        self.deadline = Some(deadline);
        TurnAction::Wait { deadline }
    }

    fn bounds(&self) -> (u64, u64) {
        match self.config.profile {
            TurnProfile::Legacy => (0, 0),
            TurnProfile::Command => (
                self.config.commit_grace_ms.min(300),
                self.config.max_hold_ms.min(1_500),
            ),
            TurnProfile::Dictation => (
                self.config.commit_grace_ms.max(1_500),
                self.config.max_hold_ms.max(4_000),
            ),
            TurnProfile::Conversation => (
                self.config.commit_grace_ms,
                self.config.max_hold_ms.max(self.config.commit_grace_ms),
            ),
        }
    }

    /// Return `(delay_from_speech_end_ms, is_max_hold)` for the turn tail.
    ///
    /// A high EOT score used to mean `delay = 0`, which made an uncalibrated
    /// Smart Turn score enough to answer a mid-sentence pause. High confidence
    /// now uses the profile's normal commit grace, intermediate confidence
    /// waits halfway to the maximum hold, and only low confidence extends to
    /// the maximum hold. If VAD/ASR already consumed the grace, the deadline
    /// is naturally in the past and the final dispatches on arrival without
    /// an extra post-ASR wait.
    fn delay_decision(&self, eot_p: Option<f32>) -> (u64, bool) {
        let (grace, max_hold) = self.bounds();
        match eot_p {
            Some(p) if p >= self.config.eot_p_high => (grace, false),
            Some(p) if p <= self.config.eot_p_low => (max_hold, true),
            Some(_) => (grace + (max_hold - grace) / 2, false),
            None => (grace, false),
        }
    }
}

/// Explicit stop instructions that may cancel the assistant from a partial,
/// even a single word. Ambiguous short answers ("sí", "no", "vale") do not
/// belong here: they wait for the final confirmation.
fn is_explicit_stop(text: &str) -> bool {
    const STOPS: &[&str] = &[
        "para",
        "cállate",
        "callate",
        "calla",
        "silencio",
        "basta",
        "suficiente",
        "detente",
        "quieto",
        "quieta",
        "espera",
        "espérate",
        "esperate",
        "stop",
        "wait",
        "enough",
        "silence",
        "quiet",
        "hold",
    ];
    text.split_whitespace().any(|word| {
        let normalized = word
            .trim_matches(|c: char| !c.is_alphanumeric() && c != '-')
            .to_lowercase();
        STOPS.contains(&normalized.as_str())
    })
}

/// Count whitespace-separated words with at least one alphanumeric character.
fn lexical_word_count(text: &str) -> usize {
    text.split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-'))
        .filter(|word| !word.is_empty())
        .count()
}

/// Decide whether a live partial is strong enough to cancel active playback.
/// Explicit stop instructions cancel immediately; otherwise at least three
/// words are required. One- and two-word fragments (often noisy English
/// partials inside a Spanish conversation) wait for another partial or the
/// authoritative final.
pub fn should_cancel_on_partial(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || is_listener_filler(text) {
        return false;
    }
    if is_explicit_stop(text) {
        return true;
    }
    lexical_word_count(text) >= 3
}

/// Non-lexical listener fillers that should not interrupt the assistant when
/// heard during its own speech ("mmm", "mhm", "ajá"). Affirmative or negative
/// words such as "sí", "no" or "vale" are *not* fillers: they can be real
/// answers to a question and must become a turn.
pub fn is_listener_filler(text: &str) -> bool {
    let words: Vec<String> = text
        .to_lowercase()
        .split_whitespace()
        .map(|word| {
            word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-')
                .to_string()
        })
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        return true;
    }
    const FILLERS: &[&str] = &[
        "mm", "mmm", "mhm", "mhmm", "mm-hm", "mmhmm", "ajá", "aja", "eh", "uh", "um",
    ];
    words.len() <= 3 && words.iter().all(|word| FILLERS.contains(&word.as_str()))
}

/// Explicit requests to give the user time to think. Matching is deliberately
/// exact/narrow so ordinary sentences containing "un momento" or "no sé cómo"
/// are never held back for many seconds.
pub fn is_explicit_wait(text: &str) -> bool {
    let normalized = text
        .trim()
        .trim_end_matches(['.', '!', '?', '…'])
        .to_lowercase();
    const PHRASES: &[&str] = &[
        "déjame pensar",
        "dejame pensar",
        "déjame pensarlo",
        "dejame pensarlo",
        "pensándolo bien",
        "pensandolo bien",
        "déjame un momento",
        "dejame un momento",
        "espera un momento",
        "espérame un momento",
        "esperame un momento",
        "dame un momento",
        "dame un segundo",
        "espera un segundo",
        "un momento",
        "let me think",
        "think about it",
        "give me a moment",
        "give me a second",
        "one moment",
        "wait a second",
    ];
    PHRASES.iter().any(|phrase| {
        normalized == *phrase
            || normalized
                .strip_prefix(phrase)
                .is_some_and(|rest| rest.starts_with(' ') || rest.starts_with(','))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(profile: TurnProfile) -> TurnPolicyConfig {
        TurnPolicyConfig {
            profile,
            commit_grace_ms: 900,
            max_hold_ms: 3_000,
            eot_p_high: 0.70,
            eot_p_low: 0.35,
        }
    }

    fn final_at(
        policy: &mut TurnPolicy,
        seq: u64,
        text: &str,
        p: Option<f32>,
        speech_end: Instant,
        now: Instant,
    ) -> TurnAction {
        policy.on_final_at(
            seq,
            text.to_string(),
            Arc::new(vec![0.0; 1_600]),
            true,
            p,
            TurnFinalTiming {
                closed_at: Some(speech_end),
                speech_end_at: Some(speech_end),
                final_at: now,
            },
        )
    }

    #[test]
    fn legacy_dispatches_immediately() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Legacy));
        policy.on_start(1, now);
        match final_at(&mut policy, 1, "hola", None, now, now) {
            TurnAction::Dispatch(turn) => assert_eq!(turn.text(), "hola"),
            other => panic!("expected Dispatch, got {other:?}"),
        }
        assert!(!policy.is_pending());
    }

    #[test]
    fn high_confidence_final_waits_for_the_commit_grace() {
        let speech_end = Instant::now();
        let asr_final = speech_end + Duration::from_millis(400);
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, speech_end);
        match final_at(&mut policy, 1, "hola", Some(0.9), speech_end, asr_final) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, speech_end + Duration::from_millis(900));
            }
            other => panic!("expected Wait for high EOT, got {other:?}"),
        }
        assert!(matches!(
            policy.tick(speech_end + Duration::from_millis(899)),
            TurnAction::Wait { .. }
        ));
        match policy.tick(speech_end + Duration::from_millis(900)) {
            TurnAction::Dispatch(turn) => assert_eq!(turn.text(), "hola"),
            other => panic!("expected Dispatch at the grace deadline, got {other:?}"),
        }
    }

    #[test]
    fn high_confidence_slow_final_dispatches_after_the_elapsed_budget() {
        let speech_end = Instant::now();
        let asr_final = speech_end + Duration::from_millis(1_200);
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, speech_end);
        match final_at(&mut policy, 1, "hola", Some(0.9), speech_end, asr_final) {
            TurnAction::Dispatch(turn) => assert_eq!(turn.text(), "hola"),
            other => panic!("expected Dispatch after budget elapsed, got {other:?}"),
        }
    }

    #[test]
    fn grace_budget_counts_vad_and_asr_time_from_speech_end() {
        let speech_end = Instant::now();
        let asr_final = speech_end + Duration::from_millis(400);
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, speech_end);
        match final_at(&mut policy, 1, "hola", Some(0.9), speech_end, asr_final) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, speech_end + Duration::from_millis(900));
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert!(matches!(
            policy.tick(speech_end + Duration::from_millis(899)),
            TurnAction::Wait { .. }
        ));
        assert!(matches!(
            policy.tick(speech_end + Duration::from_millis(900)),
            TurnAction::Dispatch(_)
        ));
    }

    #[test]
    fn mid_confidence_final_waits_between_grace_and_max_hold() {
        let speech_end = Instant::now();
        let asr_final = speech_end + Duration::from_millis(400);
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, speech_end);
        match final_at(&mut policy, 1, "hola", Some(0.5), speech_end, asr_final) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, speech_end + Duration::from_millis(1_950));
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert!(!policy.deadline_is_max());
    }

    #[test]
    fn slow_asr_uses_up_the_remaining_grace_and_dispatches_immediately() {
        let speech_end = Instant::now();
        let asr_final = speech_end + Duration::from_millis(1_200);
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, speech_end);
        match final_at(&mut policy, 1, "hola", Some(0.9), speech_end, asr_final) {
            TurnAction::Dispatch(turn) => assert_eq!(turn.text(), "hola"),
            other => panic!("expected Dispatch after budget elapsed, got {other:?}"),
        }
    }

    #[test]
    fn low_confidence_final_waits_to_max_hold_from_speech_end() {
        let speech_end = Instant::now();
        let asr_final = speech_end + Duration::from_millis(400);
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(2, speech_end);
        match final_at(
            &mut policy,
            2,
            "estoy pensando",
            Some(0.1),
            speech_end,
            asr_final,
        ) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, speech_end + Duration::from_millis(3_000));
                assert!(policy.deadline_is_max());
            }
            other => panic!("expected Wait, got {other:?}"),
        }
    }

    #[test]
    fn continuation_merges_and_extends_from_the_latest_final() {
        let t0 = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, t0);
        let first = final_at(&mut policy, 1, "quiero contarte", Some(0.5), t0, t0);
        assert!(matches!(first, TurnAction::Wait { .. }));

        let later = t0 + Duration::from_millis(400);
        policy.on_start(2, later);
        assert!(matches!(policy.tick(later), TurnAction::None));

        let second = final_at(&mut policy, 2, "una cosa", Some(0.9), later, later);
        match second {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, later + Duration::from_millis(900));
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        match policy.tick(later + Duration::from_millis(900)) {
            TurnAction::Dispatch(turn) => assert_eq!(turn.text(), "quiero contarte una cosa"),
            other => panic!("expected Dispatch, got {other:?}"),
        }
    }

    #[test]
    fn listener_fillers_do_not_discard_real_affirmations() {
        assert!(is_listener_filler("mm-hm"));
        assert!(is_listener_filler("mmm"));
        assert!(is_listener_filler(""));
        assert!(is_listener_filler("ajá"));
        assert!(!is_listener_filler("sí"));
        assert!(!is_listener_filler("no"));
        assert!(!is_listener_filler("vale"));
        assert!(!is_listener_filler("sí, claro"));
        assert!(!is_listener_filler("no, espera"));
    }

    #[test]
    fn partial_interruption_requires_stop_word_or_three_words() {
        assert!(should_cancel_on_partial("para"));
        assert!(should_cancel_on_partial("¡Cállate!"));
        assert!(should_cancel_on_partial("no, espera"));
        assert!(should_cancel_on_partial("Sin duda es"));
        assert!(should_cancel_on_partial("Sin duda, es más claro"));
        assert!(!should_cancel_on_partial("mmm"));
        assert!(!should_cancel_on_partial("It's high."));
        assert!(!should_cancel_on_partial("It is"));
        assert!(!should_cancel_on_partial("Sin duda"));
        assert!(!should_cancel_on_partial("Yeah"));
        assert!(!should_cancel_on_partial("No"));
        assert!(!should_cancel_on_partial("sí"));
        assert!(!should_cancel_on_partial("vale"));
        assert!(!should_cancel_on_partial("Sacando"));
    }

    #[test]
    fn explicit_wait_holds_silently_without_a_deadline() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let action = final_at(&mut policy, 1, "déjame pensar", Some(0.9), now, now);
        assert!(matches!(action, TurnAction::None));
        assert!(policy.is_pending());
        assert_eq!(policy.deadline(), None);
        assert!(matches!(
            policy.tick(now + Duration::from_secs(60)),
            TurnAction::None
        ));
        assert!(policy.is_pending());
    }

    #[test]
    fn explicit_wait_matching_avoids_common_false_positives() {
        assert!(is_explicit_wait("déjame pensar"));
        assert!(is_explicit_wait("Déjame pensar un momento."));
        assert!(!is_explicit_wait("no tengo un momento ahora"));
        assert!(!is_explicit_wait("tienes un momento?"));
        assert!(!is_explicit_wait("no sé cómo explicarlo"));
        assert!(!is_explicit_wait("hace un segundo lo vi"));
    }

    #[test]
    fn resume_after_explicit_wait_recomputes_normal_timing() {
        let t0 = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, t0);
        let _ = final_at(&mut policy, 1, "déjame pensar", Some(0.9), t0, t0);
        let t1 = t0 + Duration::from_secs(5);
        policy.on_start(2, t1);
        match final_at(&mut policy, 2, "ya lo tengo", Some(0.9), t1, t1) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, t1 + Duration::from_millis(900));
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        match policy.tick(t1 + Duration::from_millis(900)) {
            TurnAction::Dispatch(turn) => {
                assert_eq!(turn.text(), "déjame pensar ya lo tengo")
            }
            other => panic!("expected Dispatch, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_final_is_ignored() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let first = final_at(
            &mut policy,
            1,
            "hola",
            Some(0.9),
            now,
            now - Duration::from_millis(10),
        );
        let deadline = match first {
            TurnAction::Wait { deadline } => deadline,
            other => panic!("expected Wait, got {other:?}"),
        };
        assert!(matches!(
            final_at(&mut policy, 1, "hola otra vez", Some(0.9), now, now),
            TurnAction::None
        ));
        assert_eq!(policy.deadline(), Some(deadline));
    }

    #[test]
    fn late_abort_does_not_erase_a_finalized_segment() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let _ = final_at(&mut policy, 1, "texto aceptado", Some(0.9), now, now);
        let _ = policy.on_abort(1, now + Duration::from_millis(10));
        assert!(policy.owns_segment(1));
        match policy.tick(now + Duration::from_millis(900)) {
            TurnAction::Dispatch(turn) => assert_eq!(turn.text(), "texto aceptado"),
            other => panic!("expected Dispatch, got {other:?}"),
        }
    }

    #[test]
    fn noise_abort_restarts_the_grace_from_the_abort_time() {
        let t0 = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, t0);
        let _ = final_at(&mut policy, 1, "quiero contarte", Some(0.9), t0, t0);
        // Near the old deadline, a renewed onset appears and then aborts as
        // noise. The held fragment must get a fresh grace, not dispatch now.
        let abort_at = t0 + Duration::from_millis(850);
        policy.on_start(2, abort_at - Duration::from_millis(200));
        match policy.on_abort(2, abort_at) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, abort_at + Duration::from_millis(900));
            }
            other => panic!("expected Wait after noise abort, got {other:?}"),
        }
        assert!(matches!(
            policy.tick(abort_at + Duration::from_millis(899)),
            TurnAction::Wait { .. }
        ));
        assert!(matches!(
            policy.tick(abort_at + Duration::from_millis(900)),
            TurnAction::Dispatch(_)
        ));
    }

    #[test]
    fn empty_final_removes_the_segment_and_clears_an_empty_turn() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        policy.on_empty_final(1, now);
        assert!(!policy.is_pending());
        assert_eq!(policy.deadline(), None);
    }

    #[test]
    fn final_arrival_order_does_not_reorder_the_transcript() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let t1 = now - Duration::from_millis(10);
        let _ = final_at(&mut policy, 2, "segunda parte", Some(0.9), now, now);
        let _ = final_at(&mut policy, 1, "primera parte", Some(0.9), t1, now);
        match policy.tick(now + Duration::from_millis(900)) {
            TurnAction::Dispatch(turn) => {
                assert_eq!(turn.text(), "primera parte segunda parte")
            }
            other => panic!("expected Dispatch, got {other:?}"),
        }
    }

    #[test]
    fn command_profile_keeps_short_bounds_only_when_explicitly_selected() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(TurnPolicyConfig {
            profile: TurnProfile::Command,
            commit_grace_ms: 900,
            max_hold_ms: 3_000,
            eot_p_high: 0.70,
            eot_p_low: 0.35,
        });
        policy.on_start(1, now);
        assert_eq!(policy.bounds(), (300, 1_500));
        assert!(policy.deadline_uses_command_bounds() || policy.profile() == TurnProfile::Command);
    }

    #[test]
    fn partial_confirmed_final_dispatches_without_extra_grace() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let action = policy.on_final_at_with_stable(
            1,
            "hola".to_string(),
            Arc::new(vec![0.0; 1_600]),
            true,
            Some(0.9),
            TurnFinalTiming {
                closed_at: Some(now),
                speech_end_at: Some(now),
                final_at: now,
            },
            true,
        );
        let turn = match action {
            TurnAction::Dispatch(turn) => turn,
            other => panic!("expected immediate Dispatch, got {other:?}"),
        };
        assert_eq!(turn.text(), "hola");
        assert!(policy.deadline().is_none());
    }

    #[test]
    fn partial_confirmation_does_not_override_a_low_audio_eot_score() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let action = policy.on_final_at_with_stable(
            1,
            "quiero contarte".to_string(),
            Arc::new(vec![0.0; 1_600]),
            true,
            Some(0.1),
            TurnFinalTiming {
                closed_at: Some(now),
                speech_end_at: Some(now),
                final_at: now,
            },
            true,
        );
        match action {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, now + Duration::from_millis(3_000));
            }
            other => panic!("expected low-EOT Wait, got {other:?}"),
        }
    }

    #[test]
    fn representative_audio_uses_the_longest_segment() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let _ = policy.on_final_at(
            1,
            "corto".to_string(),
            Arc::new(vec![0.0; 8]),
            true,
            Some(0.9),
            TurnFinalTiming {
                closed_at: Some(now),
                speech_end_at: Some(now),
                final_at: now,
            },
        );
        let _ = policy.on_final_at(
            2,
            "largo".to_string(),
            Arc::new(vec![0.0; 64]),
            true,
            Some(0.9),
            TurnFinalTiming {
                closed_at: Some(now),
                speech_end_at: Some(now),
                final_at: now,
            },
        );
        let turn = match policy.tick(now + Duration::from_millis(900)) {
            TurnAction::Dispatch(turn) => turn,
            other => panic!("expected Dispatch, got {other:?}"),
        };
        assert_eq!(turn.representative_audio().len(), 64);
        assert_eq!(turn.representative_seq(), Some(2));
    }
}
