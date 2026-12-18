//! Conversational turn policy.
//!
//! The VAD owns acoustic boundaries; this module owns **logical** turn
//! boundaries. A close is a candidate end of turn, not necessarily the end:
//! a renewed onset inside the commit grace attaches the new acoustic segment
//! to the same logical turn. A pure state machine keeps the decision testable
//! without microphones, ASR or clocks (callers pass `now`).
//!
//! Three profiles are supported:
//!
//! - `legacy`: one acoustic segment = one turn (historical behavior).
//! - `command`: short grace, short hold; avoids a slow assistant for commands.
//! - `conversation`: room for thinking pauses, with a hard hold cap.
//! - `dictation`: longer monologue pauses.
//!
//! The audio EOT probability, when available, only widens or narrows the wait
//! inside the profile's bounds. It never disables the hard cap.

use std::sync::Arc;
use std::time::Instant;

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
    pub explicit_wait_ms: u64,
    pub eot_p_high: f32,
    pub eot_p_low: f32,
    /// Overlap the ASR decode with the short high-confidence commit grace.
    pub overlap_asr_grace: bool,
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
            explicit_wait_ms: config.turn_explicit_wait_ms,
            eot_p_high: config.turn_eot_p_high,
            eot_p_low: config.turn_eot_p_low,
            overlap_asr_grace: config.turn_overlap_asr_grace,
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
    /// Acoustic close timestamp when the provider supplied one, else `None`.
    pub closed_at: Option<Instant>,
    /// When the authoritative ASR final arrived.
    pub final_at: Instant,
}

/// Acoustic and final-arrival timing for one authoritative segment.
#[derive(Debug, Clone, Copy)]
pub struct TurnFinalTiming {
    /// Acoustic close when the provider supplied one.
    pub closed_at: Option<Instant>,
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
    /// True when the last authoritative text explicitly asked for time
    /// ("déjame pensar", "un momento").
    explicit_wait: bool,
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
    /// True when the current deadline is a real max hold (low EOT, incomplete
    /// tail, or explicit wait), the point at which a re-engage is allowed —
    /// not merely when an adaptive grace numerically equals the max hold.
    deadline_is_max: bool,
    /// True when the current deadline uses the command bounds, including a
    /// direct request under the conversational profile.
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

    /// True when the held deadline is the max hold (not the short grace).
    pub fn deadline_is_max(&self) -> bool {
        self.deadline_is_max
    }

    /// True when the held deadline uses command bounds. Direct requests under
    /// the conversational profile also qualify, matching the documented rule
    /// that command-timed turns never re-engage.
    pub fn deadline_uses_command_bounds(&self) -> bool {
        self.deadline_uses_command_bounds
    }

    pub fn profile(&self) -> TurnProfile {
        self.config.profile
    }

    /// Current conversational commit grace (after any adaptive update).
    pub fn commit_grace_ms(&self) -> u64 {
        self.config.commit_grace_ms
    }

    /// Update the conversational commit grace from the observed user pauses.
    /// The max hold is kept at least as large as the new grace.
    pub fn set_commit_grace_ms(&mut self, ms: u64) {
        self.config.commit_grace_ms = ms;
        self.config.max_hold_ms = self.config.max_hold_ms.max(ms);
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
    /// the new segment to the same logical turn and cancels any pending
    /// commit deadline: the user is speaking again.
    pub fn on_start(&mut self, seq: u64, _now: Instant) -> TurnAction {
        if self.pending.is_none() {
            self.pending = Some(PendingTurn {
                id: seq,
                segments: Vec::new(),
                last_seq: seq,
                explicit_wait: false,
            });
        }
        self.deadline = None;
        self.deadline_is_max = false;
        self.deadline_uses_command_bounds = false;
        TurnAction::None
    }

    /// Register an authoritative final without an acoustic-close timestamp.
    /// This preserves the historical behaviour used by legacy callers/tests.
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
                final_at,
            },
        )
    }

    /// Register an authoritative final. `eot_p` is the audio EOT probability
    /// (`Some(1.0)` means "complete"), or `None` when no scorer is loaded.
    ///
    /// `timing.closed_at` is the acoustic close timestamp when the provider
    /// supplied one. With `TURN_OVERLAP_ASR_GRACE`, a high-confidence complete
    /// final may start its short grace at that close, overlapping the ASR
    /// decode. Slow ASR then dispatches as soon as the final is available.
    pub fn on_final_at(
        &mut self,
        seq: u64,
        text: String,
        audio: Arc<Vec<f32>>,
        is_active: bool,
        eot_p: Option<f32>,
        timing: TurnFinalTiming,
    ) -> TurnAction {
        let profile = self.config.profile;

        {
            let turn = self.ensure_pending(seq);
            if turn.segments.iter().any(|segment| segment.seq == seq) {
                // Duplicate/late authoritative final: keep the first snapshot.
                return TurnAction::None;
            }
            turn.segments.push(PendingSegment {
                seq,
                text,
                audio,
                is_active,
                eot_p,
                closed_at: timing.closed_at,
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

        // Judge the highest-sequence segment, not the final that happened to
        // arrive last: a late earlier final must not change the timing profile
        // of the acoustic turn tail.
        let (latest_text, effective_eot, latest_close, latest_final) = self
            .pending
            .as_ref()
            .and_then(|turn| turn.segments.iter().max_by_key(|segment| segment.seq))
            .map(|segment| {
                (
                    segment.text.clone(),
                    segment.eot_p,
                    segment.closed_at,
                    segment.final_at,
                )
            })
            .unwrap_or_else(|| (String::new(), None, None, timing.final_at));
        let explicit = is_explicit_wait(&latest_text);
        let incomplete = is_incomplete_tail(&latest_text);
        let (delay, deadline_is_max) =
            self.delay_decision(&latest_text, explicit, effective_eot, incomplete);
        if let Some(turn) = self.pending.as_mut() {
            turn.explicit_wait = explicit;
        }
        let command_bounds = self.bounds_use_command_timing(&latest_text);
        let max_hold = self.bounds(&latest_text).1;
        self.deadline_is_max = deadline_is_max;
        self.deadline_uses_command_bounds = command_bounds;

        // Only move the short, high-confidence grace to the acoustic close.
        // max-hold/incomplete/explicit turns keep their full post-final wait.
        let overlap = self.config.overlap_asr_grace
            && effective_eot.is_some_and(|p| p >= self.config.eot_p_high)
            && !incomplete
            && !explicit
            && delay < max_hold;
        let deadline_base = if overlap {
            latest_close
                .map(|closed| closed.min(latest_final))
                .unwrap_or(latest_final)
        } else {
            latest_final
        };
        self.deadline = Some(deadline_base + std::time::Duration::from_millis(delay));
        TurnAction::Wait {
            deadline: self.deadline.unwrap(),
        }
    }

    /// Register an authoritative empty final (no-speech gate, cough, etc.).
    /// It removes that segment from the turn; an empty-only turn disappears.
    /// If a previous segment is still held, the commit timer is re-armed so
    /// an empty new onset cannot pause the turn forever.
    pub fn on_empty_final(&mut self, seq: u64, now: Instant) -> TurnAction {
        let needs_rearm = self.deadline.is_none();
        {
            let Some(turn) = self.pending.as_mut() else {
                return TurnAction::None;
            };
            // A duplicate empty final for a segment that already has an
            // authoritative non-empty final must not erase it.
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
            let _ = self.rearm_pending(now);
        }
        match self.deadline {
            Some(deadline) => TurnAction::Wait { deadline },
            None => TurnAction::None,
        }
    }

    /// Remove a segment that ended without an authoritative transcript.
    pub fn on_abort(&mut self, seq: u64, now: Instant) -> TurnAction {
        let needs_rearm = self.deadline.is_none();
        {
            let Some(turn) = self.pending.as_mut() else {
                return TurnAction::None;
            };
            // A late abort for a segment that already produced an
            // authoritative final must not erase the accepted text.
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
            let _ = self.rearm_pending(now);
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

    /// Extend the held turn by `ms` after a soft re-engage prompt. This is
    /// the second, shorter wait granted before the buffered turn is committed.
    pub fn extend(&mut self, now: Instant, ms: u64) -> TurnAction {
        let has_text = self
            .pending
            .as_ref()
            .is_some_and(|turn| !turn.segments.is_empty());
        if !has_text {
            return TurnAction::None;
        }
        self.deadline = Some(now + std::time::Duration::from_millis(ms));
        self.deadline_is_max = false;
        self.deadline_uses_command_bounds = false;
        TurnAction::Wait {
            deadline: self.deadline.expect("deadline just set"),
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

    fn rearm_pending(&mut self, now: Instant) -> Option<Instant> {
        let (delay, deadline_is_max, command_bounds) = {
            let turn = self.pending.as_ref()?;
            let text = turn
                .segments
                .last()
                .map(|segment| segment.text.as_str())
                .unwrap_or("");
            let (delay, is_max) =
                self.delay_decision(text, turn.explicit_wait, None, is_incomplete_tail(text));
            (delay, is_max, self.bounds_use_command_timing(text))
        };
        self.deadline = Some(now + std::time::Duration::from_millis(delay));
        self.deadline_is_max = deadline_is_max;
        self.deadline_uses_command_bounds = command_bounds;
        self.deadline
    }

    fn bounds(&self, text: &str) -> (u64, u64) {
        let command = (
            self.config.commit_grace_ms.min(300),
            self.config.max_hold_ms.min(1_500),
        );
        match self.config.profile {
            TurnProfile::Legacy => (0, 0),
            TurnProfile::Command => command,
            TurnProfile::Dictation => (
                self.config.commit_grace_ms.max(1_500),
                self.config.max_hold_ms.max(4_000),
            ),
            TurnProfile::Conversation if looks_like_direct_request(text) => command,
            TurnProfile::Conversation => (
                self.config.commit_grace_ms,
                self.config.max_hold_ms.max(self.config.commit_grace_ms),
            ),
        }
    }

    fn bounds_use_command_timing(&self, text: &str) -> bool {
        match self.config.profile {
            TurnProfile::Command => true,
            TurnProfile::Conversation if looks_like_direct_request(text) => true,
            _ => false,
        }
    }

    /// Return `(delay_ms, is_real_max_hold)` for the turn tail.
    ///
    /// `is_real_max_hold` is a classification of *why* the turn waits — low
    /// EOT, an incomplete tail, or an explicit request for time — not a
    /// numeric coincidence. An adaptive grace that has grown to the max hold
    /// must not turn a high-confidence complete final into a re-engage wait.
    fn delay_decision(
        &self,
        text: &str,
        explicit: bool,
        eot_p: Option<f32>,
        incomplete: bool,
    ) -> (u64, bool) {
        let (grace, max_hold) = self.bounds(text);
        if explicit {
            let delay = self.config.explicit_wait_ms;
            return (delay, delay >= max_hold);
        }
        if incomplete {
            // A trailing conjunction/preposition/article is stronger evidence
            // than an acoustic "finished" score: do not cut a clause short.
            return (max_hold, true);
        }
        let (delay, is_max) = match eot_p {
            Some(p) if p >= self.config.eot_p_high => (grace, false),
            Some(p) if p <= self.config.eot_p_low => (max_hold, true),
            Some(_) => (grace + (max_hold.saturating_sub(grace) / 2), false),
            None => (grace, false),
        };
        (delay.min(max_hold).max(grace), is_max)
    }
}

/// A short listener response while the assistant is speaking ("sí", "mm-hm").
/// Negative tokens and any continuation ("sí, pero...") are real turns.
pub fn is_backchannel(text: &str) -> bool {
    let normalized = text.to_lowercase();
    let words: Vec<&str> = normalized
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-'))
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        return true;
    }
    if words.len() > 3 {
        return false;
    }
    const NEGATIVE: &[&str] = &[
        "no", "nunca", "nada", "espera", "para", "stop", "wait", "hold", "nah", "nope",
    ];
    const POSITIVE: &[&str] = &[
        "sí",
        "si",
        "vale",
        "ok",
        "okay",
        "okey",
        "mm",
        "mmm",
        "mhm",
        "mhmm",
        "mm-hm",
        "mmhmm",
        "ajá",
        "aja",
        "ya",
        "claro",
        "correcto",
        "entiendo",
        "bueno",
        "perfecto",
        "genial",
        "exacto",
        "cierto",
        "gracias",
        "yes",
        "yeah",
        "yep",
        "yup",
        "right",
        "sure",
        "got",
        "it",
        "thanks",
        "thank",
        "you",
        "great",
        "perfect",
        "cool",
        "exactly",
        "correct",
        "true",
        "interesting",
        "ah",
        "oh",
    ];
    if words.iter().any(|word| NEGATIVE.contains(word)) {
        return false;
    }
    words.iter().all(|word| POSITIVE.contains(word))
}

/// Explicit requests to give the user time to think.
fn is_explicit_wait(text: &str) -> bool {
    let lower = text.to_lowercase();
    const PHRASES: &[&str] = &[
        "déjame pensar",
        "dejame pensar",
        "déjame un momento",
        "dejame un momento",
        "espera un momento",
        "espera un segundo",
        "un momento",
        "un segundo",
        "cómo se dice",
        "como se dice",
        "no sé cómo",
        "no se como",
        "pensándolo",
        "pensandolo",
        "let me think",
        "hold on",
        "one moment",
        "wait a second",
        "give me a second",
        "how do you say",
    ];
    PHRASES.iter().any(|phrase| lower.contains(phrase))
}

/// A short direct request/command should not pay the full conversational
/// grace. This is deliberately conservative: only known imperative/question
/// prefixes or task keywords qualify, so "quiero contarte..." and other
/// conversational openings keep the patient profile.
fn looks_like_direct_request(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    let first = lower
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_matches(|c: char| !c.is_alphanumeric());
    const PREFIXES: &[&str] = &[
        "dime",
        "dame",
        "pon",
        "abre",
        "cierra",
        "busca",
        "lanza",
        "haz",
        "manda",
        "envía",
        "envia",
        "recuerda",
        "apunta",
        "lee",
        "reproduce",
        "para",
        "sube",
        "baja",
        "cambia",
        "programa",
        "cuéntame",
        "cuentame",
        "explícame",
        "explicame",
        "podrías",
        "podrias",
        "qué",
        "que",
        "cuánto",
        "cuanto",
        "dónde",
        "donde",
        "cuándo",
        "cuando",
        "quién",
        "quien",
        "cómo",
        "como",
        "tell",
        "give",
        "set",
        "open",
        "close",
        "search",
        "find",
        "play",
        "pause",
        "stop",
        "send",
        "remind",
        "read",
        "turn",
        "what",
        "how",
        "when",
        "where",
        "who",
        "which",
        "calculate",
        "add",
        "delete",
        "call",
        "text",
        "email",
        "schedule",
    ];
    if PREFIXES.contains(&first) {
        return true;
    }
    const KEYWORDS: &[&str] = &[
        "hora",
        "clima",
        "tiempo",
        "busca",
        "buscar",
        "lanza",
        "tarea",
        "recuerda",
        "agenda",
        "volumen",
        "alarma",
        "temporizador",
        "música",
        "musica",
        "noticias",
        "correo",
        "email",
        "calendario",
        "weather",
        "news",
        "timer",
        "alarm",
        "volume",
        "calendar",
    ];
    lower.split_whitespace().count() <= 12 && KEYWORDS.iter().any(|keyword| lower.contains(keyword))
}

/// Heuristic for an obviously unfinished tail. This is a *bias*, not a hard
/// semantic verdict: the EOT model and the user's continuation remain the
/// authoritative signals.
fn is_incomplete_tail(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.ends_with(',') || trimmed.ends_with(';') || trimmed.ends_with(':') {
        return true;
    }
    let normalized = trimmed
        .trim_end_matches(['.', '!', '?', '…'])
        .to_lowercase();
    let mut count = 0usize;
    let mut last = "";
    for word in normalized.split_whitespace() {
        count += 1;
        last = word;
    }
    if count < 2 {
        return false;
    }
    const INCOMPLETE: &[&str] = &[
        "y", "o", "pero", "porque", "que", "como", "cuando", "si", "aunque", "pues", "este", "eh",
        "um", "uh", "para", "con", "sin", "de", "en", "a", "al", "del", "la", "el", "los", "las",
        "un", "una", "unos", "unas", "mi", "tu", "su", "qué", "cómo", "cuándo", "dónde", "quién",
        "and", "or", "but", "because", "so", "if", "when", "while", "with", "without", "to", "of",
        "the", "a", "an", "my", "your", "his", "her", "their", "what", "how", "where", "who",
        "that",
    ];
    INCOMPLETE.contains(&last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn config(profile: TurnProfile) -> TurnPolicyConfig {
        TurnPolicyConfig {
            profile,
            commit_grace_ms: 900,
            max_hold_ms: 3_000,
            explicit_wait_ms: 12_000,
            eot_p_high: 0.70,
            eot_p_low: 0.35,
            overlap_asr_grace: false,
        }
    }

    fn final_for(
        policy: &mut TurnPolicy,
        seq: u64,
        text: &str,
        p: Option<f32>,
        now: Instant,
    ) -> TurnAction {
        policy.on_final(
            seq,
            text.to_string(),
            Arc::new(vec![0.0; 1_600]),
            true,
            p,
            now,
        )
    }

    #[test]
    fn legacy_dispatches_immediately() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Legacy));
        policy.on_start(1, now);
        match final_for(&mut policy, 1, "hola", None, now) {
            TurnAction::Dispatch(turn) => assert_eq!(turn.text(), "hola"),
            other => panic!("expected Dispatch, got {other:?}"),
        }
        assert!(!policy.is_pending());
    }

    #[test]
    fn conversation_high_probability_uses_grace() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        match final_for(&mut policy, 1, "hola", Some(0.9), now) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, now + Duration::from_millis(900))
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        match policy.tick(now + Duration::from_millis(899)) {
            TurnAction::Wait { .. } => {}
            other => panic!("expected Wait before deadline, got {other:?}"),
        }
        match policy.tick(now + Duration::from_millis(900)) {
            TurnAction::Dispatch(turn) => assert_eq!(turn.text(), "hola"),
            other => panic!("expected Dispatch, got {other:?}"),
        }
    }

    #[test]
    fn direct_request_uses_command_timing_in_conversation() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        match final_for(&mut policy, 1, "dime la hora", Some(0.9), now) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, now + Duration::from_millis(300))
            }
            other => panic!("expected Wait, got {other:?}"),
        }
    }

    #[test]
    fn conversation_low_probability_holds_to_max() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(2, now);
        match final_for(&mut policy, 2, "estoy pensando", Some(0.1), now) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, now + Duration::from_millis(3_000))
            }
            other => panic!("expected Wait, got {other:?}"),
        }
    }

    #[test]
    fn continuation_merges_and_extends_from_the_latest_final() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let first = final_for(&mut policy, 1, "quiero contarte", Some(0.5), now);
        assert!(matches!(first, TurnAction::Wait { .. }));

        let later = now + Duration::from_millis(400);
        policy.on_start(2, later);
        assert!(
            matches!(policy.tick(later), TurnAction::None),
            "on_start must cancel the previous deadline"
        );

        let second = final_for(&mut policy, 2, "una cosa", Some(0.8), later);
        match second {
            TurnAction::Wait { deadline } => {
                assert_eq!(
                    deadline,
                    later + Duration::from_millis(900),
                    "grace restarts from the latest final"
                )
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        match policy.tick(later + Duration::from_millis(900)) {
            TurnAction::Dispatch(turn) => assert_eq!(turn.text(), "quiero contarte una cosa"),
            other => panic!("expected Dispatch, got {other:?}"),
        }
    }

    #[test]
    fn backchannel_tokens_are_classified_conservatively() {
        assert!(is_backchannel("sí"));
        assert!(is_backchannel("sí, claro"));
        assert!(is_backchannel("mm-hm"));
        assert!(is_backchannel(""));
        assert!(!is_backchannel("sí, pero escucha"));
        assert!(!is_backchannel("no"));
        assert!(!is_backchannel("espera un momento"));
    }

    #[test]
    fn extend_rearms_a_held_turn() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let _ = final_for(&mut policy, 1, "hola", Some(0.1), now);
        match policy.extend(now, 500) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, now + Duration::from_millis(500))
            }
            other => panic!("expected Wait, got {other:?}"),
        }
    }

    #[test]
    fn explicit_wait_extends_to_the_configured_hold() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        match final_for(&mut policy, 1, "déjame pensar", Some(0.9), now) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, now + Duration::from_millis(12_000))
            }
            other => panic!("expected Wait, got {other:?}"),
        }
    }

    #[test]
    fn incomplete_tail_biases_towards_max_hold_without_a_scorer() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        match final_for(&mut policy, 1, "estuve con", None, now) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, now + Duration::from_millis(3_000))
            }
            other => panic!("expected Wait, got {other:?}"),
        }
    }

    #[test]
    fn duplicate_final_is_ignored() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let first = final_for(&mut policy, 1, "hola", Some(0.9), now);
        let deadline = match first {
            TurnAction::Wait { deadline } => deadline,
            other => panic!("expected Wait, got {other:?}"),
        };
        assert!(matches!(
            final_for(&mut policy, 1, "hola otra vez", Some(0.9), now),
            TurnAction::None
        ));
        assert_eq!(policy.deadline(), Some(deadline));
    }

    #[test]
    fn late_abort_does_not_erase_a_finalized_segment() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let _ = final_for(&mut policy, 1, "texto aceptado", Some(0.9), now);
        let _ = policy.on_abort(1, now + Duration::from_millis(10));
        assert!(policy.owns_segment(1));
        match policy.tick(now + Duration::from_millis(900)) {
            TurnAction::Dispatch(turn) => assert_eq!(turn.text(), "texto aceptado"),
            other => panic!("expected Dispatch, got {other:?}"),
        }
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
        // The latest segment finalizes first; the earlier one arrives late.
        let _ = final_for(&mut policy, 2, "segunda parte", Some(0.9), now);
        let _ = final_for(&mut policy, 1, "primera parte", Some(0.9), now);
        match policy.tick(now + Duration::from_millis(900)) {
            TurnAction::Dispatch(turn) => {
                assert_eq!(turn.text(), "primera parte segunda parte")
            }
            other => panic!("expected Dispatch, got {other:?}"),
        }
    }

    fn overlap_config() -> TurnPolicyConfig {
        let mut cfg = config(TurnProfile::Conversation);
        cfg.overlap_asr_grace = true;
        cfg
    }

    #[test]
    fn overlap_starts_high_confidence_grace_at_acoustic_close() {
        let close = Instant::now();
        let final_at = close + Duration::from_millis(400);
        let mut policy = TurnPolicy::new(overlap_config());
        policy.on_start(1, close);
        match policy.on_final_at(
            1,
            "hola señor".to_string(),
            Arc::new(vec![0.0; 8]),
            true,
            Some(0.9),
            TurnFinalTiming {
                closed_at: Some(close),
                final_at,
            },
        ) {
            TurnAction::Wait { deadline } => {
                assert_eq!(
                    deadline,
                    close + Duration::from_millis(900),
                    "high-confidence grace must overlap the ASR decode"
                );
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        match policy.tick(final_at) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, close + Duration::from_millis(900));
            }
            other => panic!("expected the original deadline, got {other:?}"),
        }
        match policy.tick(close + Duration::from_millis(900)) {
            TurnAction::Dispatch(turn) => assert_eq!(turn.text(), "hola señor"),
            other => panic!("expected Dispatch, got {other:?}"),
        }
    }

    #[test]
    fn overlap_never_shortens_low_confidence_or_incomplete_holds() {
        let close = Instant::now();
        let final_at = close + Duration::from_millis(400);
        let mut policy = TurnPolicy::new(overlap_config());
        policy.on_start(1, close);
        match policy.on_final_at(
            1,
            "estoy con".to_string(),
            Arc::new(vec![0.0; 8]),
            true,
            Some(0.1),
            TurnFinalTiming {
                closed_at: Some(close),
                final_at,
            },
        ) {
            TurnAction::Wait { deadline } => {
                assert_eq!(
                    deadline,
                    final_at + Duration::from_millis(3_000),
                    "max-hold/incomplete turns keep the full post-final wait"
                );
            }
            other => panic!("expected Wait, got {other:?}"),
        }
    }

    #[test]
    fn overlap_ignores_a_late_earlier_final() {
        let close = Instant::now();
        let mut policy = TurnPolicy::new(overlap_config());
        policy.on_start(1, close);
        policy.on_start(2, close + Duration::from_millis(200));
        let latest_close = close + Duration::from_millis(200);
        let _ = policy.on_final_at(
            2,
            "dos".to_string(),
            Arc::new(vec![0.0; 8]),
            true,
            Some(0.9),
            TurnFinalTiming {
                closed_at: Some(latest_close),
                final_at: close + Duration::from_millis(300),
            },
        );
        let _ = policy.on_final_at(
            1,
            "uno".to_string(),
            Arc::new(vec![0.0; 8]),
            true,
            Some(0.9),
            TurnFinalTiming {
                closed_at: Some(close),
                final_at: close + Duration::from_millis(700),
            },
        );
        assert_eq!(
            policy.deadline(),
            Some(latest_close + Duration::from_millis(900)),
            "a late earlier final must not postpone the tail's deadline"
        );
    }

    #[test]
    fn direct_request_never_reengages_even_with_low_eot() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let _ = final_for(&mut policy, 1, "dime la hora", Some(0.1), now);
        assert!(policy.deadline_is_max());
        assert!(
            policy.deadline_uses_command_bounds(),
            "direct requests use command bounds under conversation"
        );
    }

    #[test]
    fn conversational_hold_still_allows_reengage() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        let _ = final_for(&mut policy, 1, "quiero contarte", Some(0.1), now);
        assert!(policy.deadline_is_max());
        assert!(!policy.deadline_uses_command_bounds());
    }

    #[test]
    fn adaptive_grace_equal_to_max_hold_is_not_a_reengage_wait_for_high_eot() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.set_commit_grace_ms(3_000);
        policy.on_start(1, now);
        match final_for(&mut policy, 1, "quiero contarte", Some(0.99), now) {
            TurnAction::Wait { deadline } => {
                assert_eq!(deadline, now + Duration::from_millis(3_000));
            }
            other => panic!("expected Wait, got {other:?}"),
        }
        assert!(
            !policy.deadline_is_max(),
            "a high-EOT final must not become a max hold just because grace == max_hold"
        );
    }

    #[test]
    fn adaptive_grace_equal_to_max_hold_still_marks_low_eot_and_incomplete_as_max() {
        let now = Instant::now();
        let mut low = TurnPolicy::new(config(TurnProfile::Conversation));
        low.set_commit_grace_ms(3_000);
        low.on_start(1, now);
        let _ = final_for(&mut low, 1, "quiero contarte", Some(0.1), now);
        assert!(low.deadline_is_max());

        let mut incomplete = TurnPolicy::new(config(TurnProfile::Conversation));
        incomplete.set_commit_grace_ms(3_000);
        incomplete.on_start(1, now);
        let _ = final_for(&mut incomplete, 1, "quiero contarte con", Some(0.99), now);
        assert!(incomplete.deadline_is_max());
    }

    #[test]
    fn mid_confidence_hold_is_not_marked_as_max_when_grace_reaches_the_cap() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.set_commit_grace_ms(3_000);
        policy.on_start(1, now);
        let _ = final_for(&mut policy, 1, "quiero contarte", Some(0.5), now);
        assert!(!policy.deadline_is_max());
    }

    #[test]
    fn representative_audio_uses_the_longest_segment() {
        let now = Instant::now();
        let mut policy = TurnPolicy::new(config(TurnProfile::Conversation));
        policy.on_start(1, now);
        policy.on_final(
            1,
            "corto".to_string(),
            Arc::new(vec![0.0; 8]),
            true,
            Some(0.9),
            now,
        );
        policy.on_final(
            2,
            "largo".to_string(),
            Arc::new(vec![0.0; 64]),
            true,
            Some(0.9),
            now,
        );
        let turn = match policy.tick(now + Duration::from_millis(900)) {
            TurnAction::Dispatch(turn) => turn,
            other => panic!("expected Dispatch, got {other:?}"),
        };
        assert_eq!(turn.representative_audio().len(), 64);
        assert_eq!(
            turn.representative_seq(),
            Some(2),
            "speaker verification must consume the longest segment's result"
        );
    }
}
