//! Logical user-turn assembly across acoustic ASR segments (issue #43).
//!
//! Three identities are deliberately kept separate:
//!
//! - `segment_seq`: provider-owned acoustic ASR segment identity. A provider
//!   final (`SpeechEnd`) is the authoritative transcript snapshot for one
//!   acoustic segment.
//! - [`LogicalTurnId`]: agent-owned identity for one logical user turn. A turn
//!   may contain one or more acoustic segments; only the assembler allocates it.
//! - `utterance_epoch`: the barge-in/onset generation used by the audio loop. It
//!   advances on every onset, including a continuation onset, and is never
//!   reused as a logical turn ID.
//!
//! The assembler is pure and synchronous: it reads no clock, environment,
//! audio, model or EOT shadow data. [`TurnAssemblyMode::Legacy`] reproduces the
//! historical one-segment/one-dispatch behavior; [`TurnAssemblyMode::AgentOwned`]
//! holds a turn open until an explicit [`TurnDecision::Complete`] arrives.
//!
//! Only authoritative final transcripts enter this module. Partial hypotheses
//! are diagnostics and have no representation here, so they can never become
//! LLM, tool or TTS input.

use std::collections::VecDeque;

/// Bound on superseded legacy turns that are still waiting for their final.
///
/// A final is expected to arrive within the provider's final timeout, so this
/// many simultaneously open turns is already pathological. The bound exists
/// only to keep a broken provider from growing memory without limit; it is not
/// a normal discard path.
const MAX_SUPERSEDED_TURNS: usize = 16;

/// Bound on remembered dispatched segment ids (duplicate detection).
const MAX_DELIVERED_SEGMENTS: usize = 64;

/// Assembly policy. `Legacy` is the production default in #43; `AgentOwned` is
/// compiled production code but is only exercised by scripted decisions until
/// #44 supplies a detector-driven policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnAssemblyMode {
    /// One acoustic segment is one logical turn. Every onset invalidates an
    /// undispatched previous turn and each accepted active final dispatches
    /// immediately.
    Legacy,
    /// A renewed onset while the turn is open continues the same logical turn.
    /// Dispatch requires an explicit completion decision and authoritative
    /// finals for every registered segment.
    AgentOwned,
}

/// Agent-owned logical turn identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LogicalTurnId(pub u64);

/// Explicit policy decision for an agent-owned turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnDecision {
    /// Keep the turn open to continuation; retain its text but send nothing.
    Hold,
    /// Stop accepting new segments and dispatch once every registered segment
    /// has an authoritative disposition.
    Complete,
}

/// A decision addresses both the logical turn and the segment that produced it,
/// so a late decision for an earlier pause cannot close a later segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnDecisionRequest {
    pub logical_turn_id: LogicalTurnId,
    pub segment_seq: u64,
    pub decision: TurnDecision,
}

impl TurnDecisionRequest {
    pub fn new(logical_turn_id: LogicalTurnId, segment_seq: u64, decision: TurnDecision) -> Self {
        Self {
            logical_turn_id,
            segment_seq,
            decision,
        }
    }
}

/// Why an acoustic segment ended without an authoritative transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechAbortReason {
    /// The onset never confirmed (cough/click blip). It carries no speech, so
    /// it closes the segment as empty without erasing earlier valid text.
    UnconfirmedOnset,
    /// The provider did not produce an endpointing final before its deadline.
    FinalTimeout,
    /// The transport failed or required a reconnect.
    TransportFailure,
    /// A rapid second onset superseded a still-pending segment.
    PendingSuperseded,
    /// The authoritative final arrived after its audio snapshot was evicted, so
    /// speaker verification (and therefore safe merging) is impossible.
    AudioUnavailable,
}

impl SpeechAbortReason {
    /// True when the transcript content is unknown, so treating the segment as
    /// an authoritative empty final would silently truncate the turn.
    pub fn is_unresolved(self) -> bool {
        !matches!(self, SpeechAbortReason::UnconfirmedOnset)
    }

    /// User-facing reason label used in debug logs.
    pub fn label(self) -> &'static str {
        match self {
            SpeechAbortReason::UnconfirmedOnset => "unconfirmed_onset",
            SpeechAbortReason::FinalTimeout => "final_timeout",
            SpeechAbortReason::TransportFailure => "transport_failure",
            SpeechAbortReason::PendingSuperseded => "pending_superseded",
            SpeechAbortReason::AudioUnavailable => "audio_unavailable",
        }
    }
}

/// Authoritative speech content for one acoustic segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentSpeech {
    pub text: String,
    pub is_main_speaker: bool,
    pub speaker_label: String,
}

impl SegmentSpeech {
    pub fn new(
        text: impl Into<String>,
        is_main_speaker: bool,
        speaker_label: impl Into<String>,
    ) -> Self {
        Self {
            text: text.into(),
            is_main_speaker,
            speaker_label: speaker_label.into(),
        }
    }

    /// An authoritative empty segment (a real empty `.completed`, or a segment
    /// rejected by `NoSpeechGate`). It contributes no text.
    pub fn empty() -> Self {
        Self {
            text: String::new(),
            is_main_speaker: true,
            speaker_label: "Usuario".to_string(),
        }
    }
}

/// A logical turn that is ready to be handed to the LLM actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledTurn {
    pub logical_turn_id: LogicalTurnId,
    /// Segment texts joined in acoustic-start order, never final-arrival order.
    pub text: String,
    pub is_main_speaker: bool,
    pub speaker_label: String,
    /// Assembly policy that produced this turn.
    pub mode: TurnAssemblyMode,
}

/// Internal per-segment final state.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SegmentFinal {
    /// No authoritative disposition yet.
    Missing,
    /// Authoritative non-empty transcript.
    Text(SegmentSpeech),
    /// Authoritative empty transcript (real empty final or skippable abort).
    Empty,
}

#[derive(Debug, Clone)]
struct Segment {
    seq: u64,
    final_state: SegmentFinal,
}

impl Segment {
    fn new(seq: u64) -> Self {
        Self {
            seq,
            final_state: SegmentFinal::Missing,
        }
    }

    fn has_disposition(&self) -> bool {
        !matches!(self.final_state, SegmentFinal::Missing)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnState {
    /// Accepting continuation segments.
    Open,
    /// Completion was requested; waiting for missing finals.
    Closing,
}

#[derive(Debug, Clone)]
struct PendingTurn {
    id: LogicalTurnId,
    state: TurnState,
    /// Segments in acoustic-start order.
    segments: Vec<Segment>,
}

/// Deterministic assembler for logical user turns.
#[derive(Debug)]
pub struct TurnAssembler {
    mode: TurnAssemblyMode,
    next_logical_id: u64,
    /// The turn currently receiving segments.
    pending: Option<PendingTurn>,
    /// Legacy turns superseded by a newer onset whose authoritative final has
    /// not arrived yet. They are not invalidated: a final from any of them is
    /// still user speech and must be delivered exactly once. Agent-owned mode
    /// never uses this queue (continuations belong to the same pending turn).
    superseded: VecDeque<PendingTurn>,
    /// Recently dispatched segment ids, used to ignore duplicate finals while
    /// still allowing a late final without a matching pending turn to be
    /// adopted instead of silently dropped.
    delivered: VecDeque<u64>,
}

impl Default for TurnAssembler {
    fn default() -> Self {
        Self::legacy()
    }
}

impl TurnAssembler {
    pub fn new(mode: TurnAssemblyMode) -> Self {
        Self {
            mode,
            next_logical_id: 1,
            pending: None,
            superseded: VecDeque::new(),
            delivered: VecDeque::new(),
        }
    }

    pub fn legacy() -> Self {
        Self::new(TurnAssemblyMode::Legacy)
    }

    pub fn agent_owned() -> Self {
        Self::new(TurnAssemblyMode::AgentOwned)
    }

    pub fn mode(&self) -> TurnAssemblyMode {
        self.mode
    }

    /// Switch policy. Any in-flight assembly is discarded: a mode change is a
    /// configuration event, not a conversational continuation.
    pub fn set_mode(&mut self, mode: TurnAssemblyMode) {
        self.mode = mode;
        self.pending = None;
        self.superseded.clear();
        self.delivered.clear();
    }

    /// Allocate a logical turn ID.
    fn allocate(&mut self) -> LogicalTurnId {
        let id = LogicalTurnId(self.next_logical_id);
        self.next_logical_id += 1;
        id
    }

    fn start_turn(&mut self, segment_seq: u64) -> LogicalTurnId {
        let id = self.allocate();
        self.pending = Some(PendingTurn {
            id,
            state: TurnState::Open,
            segments: vec![Segment::new(segment_seq)],
        });
        id
    }

    /// Register an acoustic onset and return the logical turn it belongs to.
    ///
    /// - `Legacy`: every onset starts a new logical turn and invalidates any
    ///   undispatched previous one.
    /// - `AgentOwned`: an onset while the current turn is `Open` attaches the
    ///   segment to the same logical turn; an onset while it is `Closing`, after
    ///   dispatch, or with no pending turn starts a fresh turn.
    pub fn on_start(&mut self, segment_seq: u64) -> LogicalTurnId {
        match self.mode {
            TurnAssemblyMode::Legacy => {
                // A duplicate start for a segment we already track must not
                // invalidate it or allocate a second logical turn.
                if self.owns_segment(segment_seq) {
                    return self
                        .turn_id_for(segment_seq)
                        .expect("owns_segment just found the turn");
                }
                // A new onset opens a new legacy turn, but the previous turn is
                // NOT invalidated while its authoritative final is missing:
                // user speech already delivered to the provider remains data
                // that must reach the pipeline exactly once.
                if let Some(previous) = self.pending.take() {
                    self.push_superseded(previous);
                }
                self.start_turn(segment_seq)
            }
            TurnAssemblyMode::AgentOwned => {
                if let Some(pending) = self.pending.as_mut() {
                    if pending.state == TurnState::Open {
                        if !pending.segments.iter().any(|s| s.seq == segment_seq) {
                            pending.segments.push(Segment::new(segment_seq));
                        }
                        return pending.id;
                    }
                    // A closing but still undispatched turn cannot absorb a new
                    // onset: invalidate its buffered text before opening a fresh
                    // turn so a later old final cannot answer over new speech.
                }
                self.start_turn(segment_seq)
            }
        }
    }

    /// Register an authoritative final transcript for a segment.
    ///
    /// Returns an assembled turn only when the turn is dispatchable. In legacy
    /// mode a single accepted active final dispatches immediately; in
    /// agent-owned mode the final is buffered until [`Self::decide`] completes
    /// the turn.
    pub fn on_final(&mut self, segment_seq: u64, speech: SegmentSpeech) -> Option<AssembledTurn> {
        let final_state = if speech.text.trim().is_empty() {
            SegmentFinal::Empty
        } else {
            SegmentFinal::Text(speech)
        };

        // The current turn owns the segment: apply and dispatch it immediately
        // in legacy mode, or buffer it until an explicit decision in
        // agent-owned mode.
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.segments.iter().any(|s| s.seq == segment_seq))
        {
            {
                let pending = self
                    .pending
                    .as_mut()
                    .expect("the pending turn was just checked");
                let segment = pending
                    .segments
                    .iter_mut()
                    .find(|s| s.seq == segment_seq)
                    .expect("the segment was just checked");
                if segment.has_disposition() {
                    // Duplicate/late final: idempotent, never replaces the
                    // first authoritative snapshot.
                    return None;
                }
                segment.final_state = final_state;
            }
            return match self.mode {
                TurnAssemblyMode::Legacy => self.try_dispatch(),
                TurnAssemblyMode::AgentOwned => {
                    if self
                        .pending
                        .as_ref()
                        .is_some_and(|p| p.state == TurnState::Closing)
                    {
                        self.try_dispatch()
                    } else {
                        None
                    }
                }
            };
        }

        // A superseded legacy turn: the segment is old, but its authoritative
        // final is still user speech. Deliver it exactly once instead of
        // dropping it as stale.
        if self.mode == TurnAssemblyMode::Legacy {
            let index = self.superseded.iter().position(|pending| {
                pending
                    .segments
                    .iter()
                    .any(|segment| segment.seq == segment_seq)
            });
            let Some(index) = index else {
                return None;
            };
            let mut pending = self
                .superseded
                .remove(index)
                .expect("the superseded turn index was just found");
            let segment = pending
                .segments
                .iter_mut()
                .find(|segment| segment.seq == segment_seq)
                .expect("the superseded segment was just found");
            if segment.has_disposition() {
                self.superseded.insert(index, pending);
                return None;
            }
            segment.final_state = final_state;
            if !pending.segments.iter().all(Segment::has_disposition) {
                self.superseded.insert(index, pending);
                return None;
            }
            self.mark_delivered(&pending);
            return assemble_pending(pending, self.mode);
        }

        None
    }

    /// Register an abort for a segment that ended without an authoritative
    /// transcript.
    ///
    /// `UnconfirmedOnset` is skippable (empty segment). Any unresolved abort
    /// faults the logical assembly: old buffered text can never dispatch, and a
    /// later segment that was already announced is re-homed under a fresh
    /// logical ID so its own clean speech remains usable.
    pub fn on_abort(
        &mut self,
        segment_seq: u64,
        reason: SpeechAbortReason,
    ) -> Option<AssembledTurn> {
        if self.mode == TurnAssemblyMode::Legacy {
            return self.abort_legacy(segment_seq, reason);
        }
        let mode = self.mode;
        let Some(mut pending) = self.pending.take() else {
            return None;
        };
        let Some(index) = pending.segments.iter().position(|s| s.seq == segment_seq) else {
            self.pending = Some(pending);
            return None;
        };

        // A late abort for a segment that already has an authoritative final
        // (for example a duplicate timeout after the final arrived) is
        // idempotent: it must not fault the assembly or re-home later text.
        if pending.segments[index].has_disposition() {
            self.pending = Some(pending);
            return None;
        }

        if reason.is_unresolved() {
            let later = pending.segments.split_off(index + 1);
            self.pending = if later.is_empty() {
                None
            } else {
                // Re-home the already-announced later segments under a fresh,
                // clean logical turn. Preserve their authoritative finals.
                Some(PendingTurn {
                    id: self.allocate(),
                    state: TurnState::Open,
                    segments: later,
                })
            };
            return None;
        }

        let segment = &mut pending.segments[index];
        if !segment.has_disposition() {
            segment.final_state = SegmentFinal::Empty;
        }

        match mode {
            TurnAssemblyMode::Legacy => self.try_dispatch(),
            TurnAssemblyMode::AgentOwned => {
                self.pending = Some(pending);
                if self
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.state == TurnState::Closing)
                {
                    self.try_dispatch()
                } else {
                    None
                }
            }
        }
    }

    /// Legacy abort: close only the addressed turn and leave every other
    /// pending turn untouched.
    ///
    /// An unresolved abort (timeout, transport failure, supersession) does not
    /// mark the segment as delivered, so a final that arrives later can still
    /// be adopted instead of silently lost. `UnconfirmedOnset` is an empty
    /// segment and produces no turn.
    fn abort_legacy(
        &mut self,
        segment_seq: u64,
        reason: SpeechAbortReason,
    ) -> Option<AssembledTurn> {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| pending.segments.iter().any(|s| s.seq == segment_seq))
        {
            let mut pending = self.pending.take().expect("the turn was just checked");
            let index = pending
                .segments
                .iter()
                .position(|s| s.seq == segment_seq)
                .expect("the segment was just checked");
            if pending.segments[index].has_disposition() {
                self.pending = Some(pending);
                return None;
            }
            if reason.is_unresolved() {
                // Drop only this turn. A later authoritative final will be
                // adopted by `adopt_final`.
                return None;
            }
            pending.segments[index].final_state = SegmentFinal::Empty;
            self.pending = Some(pending);
            return self.try_dispatch();
        }

        let index = self.superseded.iter().position(|pending| {
            pending
                .segments
                .iter()
                .any(|segment| segment.seq == segment_seq)
        });
        let Some(index) = index else {
            return None;
        };
        let mut pending = self
            .superseded
            .remove(index)
            .expect("the superseded turn index was just found");
        let segment = pending
            .segments
            .iter_mut()
            .find(|segment| segment.seq == segment_seq)
            .expect("the superseded segment was just found");
        if segment.has_disposition() {
            self.superseded.insert(index, pending);
            return None;
        }
        if reason.is_unresolved() {
            return None;
        }
        segment.final_state = SegmentFinal::Empty;
        if !pending.segments.iter().all(Segment::has_disposition) {
            self.superseded.insert(index, pending);
            return None;
        }
        self.mark_delivered(&pending);
        assemble_pending(pending, TurnAssemblyMode::Legacy)
    }

    /// Adopt an authoritative final that no pending turn owns (for example a
    /// late final after an abort). This is a recovery path: user text is never
    /// dropped merely because its identity was superseded.
    pub fn adopt_final(
        &mut self,
        segment_seq: u64,
        speech: SegmentSpeech,
    ) -> Option<AssembledTurn> {
        if speech.text.trim().is_empty() || self.was_delivered(segment_seq) {
            return None;
        }
        self.remember_delivered(segment_seq);
        Some(AssembledTurn {
            logical_turn_id: self.allocate(),
            text: speech.text.trim().to_string(),
            is_main_speaker: speech.is_main_speaker,
            speaker_label: speech.speaker_label,
            mode: self.mode,
        })
    }

    /// True when this segment was already delivered to the LLM.
    pub fn was_delivered(&self, segment_seq: u64) -> bool {
        self.delivered.iter().any(|seq| *seq == segment_seq)
    }

    /// Logical turn that currently registers the segment, if any.
    fn turn_id_for(&self, segment_seq: u64) -> Option<LogicalTurnId> {
        if let Some(pending) = &self.pending
            && pending.segments.iter().any(|s| s.seq == segment_seq)
        {
            return Some(pending.id);
        }
        self.superseded
            .iter()
            .find(|pending| pending.segments.iter().any(|s| s.seq == segment_seq))
            .map(|pending| pending.id)
    }

    fn push_superseded(&mut self, pending: PendingTurn) {
        self.superseded.push_back(pending);
        while self.superseded.len() > MAX_SUPERSEDED_TURNS {
            // A broken provider that never produces finals must not grow memory
            // forever. This is an explicit last-resort fault, not a normal path.
            if let Some(dropped) = self.superseded.pop_front() {
                tracing::error!(
                    target: "pipeline",
                    turn = dropped.id.0,
                    "Superseded-turn queue overflow: dropping an undispatched turn"
                );
            }
        }
    }

    fn remember_delivered(&mut self, segment_seq: u64) {
        if self.delivered.contains(&segment_seq) {
            return;
        }
        self.delivered.push_back(segment_seq);
        while self.delivered.len() > MAX_DELIVERED_SEGMENTS {
            self.delivered.pop_front();
        }
    }

    fn mark_delivered(&mut self, pending: &PendingTurn) {
        for segment in &pending.segments {
            if segment.has_disposition() {
                self.remember_delivered(segment.seq);
            }
        }
    }

    /// Apply an explicit policy decision.
    ///
    /// Decisions are ignored unless the logical ID and segment identity still
    /// belong to the current pending turn **and** that segment is the newest
    /// registered one. This prevents a delayed decision for an earlier pause
    /// from closing or reopening a later segment that is still being spoken.
    /// Once completion is requested, a reordered `Hold` from the same segment
    /// cannot reopen the turn.
    pub fn decide(&mut self, request: TurnDecisionRequest) -> Option<AssembledTurn> {
        if self.mode != TurnAssemblyMode::AgentOwned {
            return None;
        }
        {
            let pending = self.pending.as_mut()?;
            if pending.id != request.logical_turn_id {
                return None;
            }
            if !pending
                .segments
                .iter()
                .any(|s| s.seq == request.segment_seq)
            {
                return None;
            }
            // Only the latest registered segment may decide the turn. A
            // delayed `Complete` for segment 1 must not close segment 2, and a
            // delayed `Hold` for segment 1 must not override segment 2's
            // completion.
            if pending.segments.last().map(|s| s.seq) != Some(request.segment_seq) {
                return None;
            }
            match request.decision {
                TurnDecision::Hold => {
                    if pending.state == TurnState::Closing {
                        // Completion already won; a reordered hold cannot reopen
                        // the turn and bypass the missing-final barrier.
                        return None;
                    }
                    pending.state = TurnState::Open;
                    return None;
                }
                TurnDecision::Complete => {
                    pending.state = TurnState::Closing;
                }
            }
        }
        self.try_dispatch()
    }

    /// Invalidate and drop any undispatched turn (gate-out, fault or explicit
    /// reset). Dispatched turns are already gone.
    pub fn invalidate(&mut self) {
        self.pending = None;
        self.superseded.clear();
    }

    /// True while a logical turn is being assembled and not yet dispatched.
    pub fn is_assembling(&self) -> bool {
        self.mode == TurnAssemblyMode::AgentOwned && self.pending.is_some()
    }

    /// The logical turn currently being assembled, if any.
    pub fn active_turn_id(&self) -> Option<LogicalTurnId> {
        self.pending.as_ref().map(|p| p.id)
    }

    /// True when the segment is registered to the current or a superseded turn.
    pub fn owns_segment(&self, segment_seq: u64) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| p.segments.iter().any(|s| s.seq == segment_seq))
            || self.superseded.iter().any(|pending| {
                pending
                    .segments
                    .iter()
                    .any(|segment| segment.seq == segment_seq)
            })
    }

    /// True when the segment already has an authoritative disposition.
    pub fn segment_has_final(&self, segment_seq: u64) -> bool {
        if let Some(pending) = &self.pending
            && let Some(segment) = pending.segments.iter().find(|s| s.seq == segment_seq)
        {
            return segment.has_disposition();
        }
        self.superseded
            .iter()
            .find_map(|pending| pending.segments.iter().find(|s| s.seq == segment_seq))
            .is_some_and(Segment::has_disposition)
    }

    fn try_dispatch(&mut self) -> Option<AssembledTurn> {
        let Some(pending) = self.pending.take() else {
            return None;
        };
        if !pending.segments.iter().all(Segment::has_disposition) {
            self.pending = Some(pending);
            return None;
        }
        self.mark_delivered(&pending);
        assemble_pending(pending, self.mode)
    }
}

/// Build the dispatchable turn for a pending assembly, joining segment texts in
/// acoustic-start order and refusing incompatible speaker identities.
fn assemble_pending(pending: PendingTurn, mode: TurnAssemblyMode) -> Option<AssembledTurn> {
    let mut texts: Vec<(&str, bool, &str)> = Vec::new();
    for segment in &pending.segments {
        if let SegmentFinal::Text(speech) = &segment.final_state {
            let trimmed = speech.text.trim();
            if !trimmed.is_empty() {
                texts.push((
                    trimmed,
                    speech.is_main_speaker,
                    speech.speaker_label.as_str(),
                ));
            }
        }
    }

    if texts.is_empty() {
        // An all-empty logical turn produces no frame; the turn is closed.
        return None;
    }

    // Merge only compatible speaker identities. A speaker change faults the
    // assembly instead of mixing voices.
    let (_, is_main_speaker, speaker_label) = texts[0];
    if texts
        .iter()
        .any(|(_, main, label)| *main != is_main_speaker || *label != speaker_label)
    {
        return None;
    }

    let text = texts
        .iter()
        .map(|(text, _, _)| *text)
        .collect::<Vec<_>>()
        .join(" ");
    Some(AssembledTurn {
        logical_turn_id: pending.id,
        text,
        is_main_speaker,
        speaker_label: speaker_label.to_string(),
        mode,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn speech(text: &str) -> SegmentSpeech {
        SegmentSpeech::new(text, true, "Usuario")
    }

    fn complete(
        assembler: &mut TurnAssembler,
        id: LogicalTurnId,
        seq: u64,
    ) -> Option<AssembledTurn> {
        assembler.decide(TurnDecisionRequest::new(id, seq, TurnDecision::Complete))
    }

    fn hold(assembler: &mut TurnAssembler, id: LogicalTurnId, seq: u64) -> Option<AssembledTurn> {
        assembler.decide(TurnDecisionRequest::new(id, seq, TurnDecision::Hold))
    }

    #[test]
    fn legacy_single_segment_matches_current_dispatch() {
        let mut a = TurnAssembler::legacy();
        let id = a.on_start(1);
        assert_eq!(id, LogicalTurnId(1));
        let turn = a.on_final(1, speech("hola")).expect("legacy dispatches");
        assert_eq!(turn.logical_turn_id, LogicalTurnId(1));
        assert_eq!(turn.text, "hola");
        assert!(!a.is_assembling());
    }

    #[test]
    fn legacy_new_onset_keeps_the_previous_turn_until_its_final_arrives() {
        let mut a = TurnAssembler::legacy();
        let first = a.on_start(1);
        let second = a.on_start(2);
        assert_ne!(first, second);

        let old = a
            .on_final(1, speech("vieja"))
            .expect("the superseded final is still user speech");
        assert_eq!(old.logical_turn_id, first);
        assert_eq!(old.text, "vieja");

        let new = a
            .on_final(2, speech("nueva"))
            .expect("active final dispatches");
        assert_eq!(new.logical_turn_id, second);
        assert_eq!(new.text, "nueva");
        assert!(!a.owns_segment(1));
        assert!(!a.owns_segment(2));
    }

    #[test]
    fn legacy_duplicate_final_is_ignored_after_dispatch() {
        let mut a = TurnAssembler::legacy();
        let _ = a.on_start(1);
        let turn = a.on_final(1, speech("uno")).expect("dispatch");
        assert_eq!(turn.text, "uno");
        assert_eq!(a.on_final(1, speech("duplicado")), None);
        assert!(a.was_delivered(1));
    }

    #[test]
    fn legacy_late_final_after_unresolved_abort_can_be_adopted() {
        let mut a = TurnAssembler::legacy();
        let _ = a.on_start(1);
        assert_eq!(a.on_abort(1, SpeechAbortReason::FinalTimeout), None);
        assert!(!a.owns_segment(1));
        let turn = a
            .adopt_final(1, speech("tarde pero válida"))
            .expect("a late final is never dropped");
        assert_eq!(turn.text, "tarde pero válida");
        assert!(a.was_delivered(1));
        assert_eq!(a.adopt_final(1, speech("otra vez")), None);
    }

    #[test]
    fn legacy_abort_of_old_segment_does_not_touch_the_new_turn() {
        let mut a = TurnAssembler::legacy();
        let _ = a.on_start(1);
        let new = a.on_start(2);
        assert_eq!(a.on_abort(1, SpeechAbortReason::TransportFailure), None);
        assert!(a.owns_segment(2));
        let turn = a.on_final(2, speech("nueva")).expect("new turn survives");
        assert_eq!(turn.logical_turn_id, new);
        assert_eq!(turn.text, "nueva");
    }

    #[test]
    fn thinking_pause_hold_continues_one_logical_turn() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        assert_eq!(a.on_final(1, speech("vamos a")), None);
        hold(&mut a, id, 1);
        assert_eq!(
            a.on_start(2),
            id,
            "continuation onset keeps the logical turn"
        );
        assert_eq!(a.on_final(2, speech("empezar")), None);
        let turn = complete(&mut a, id, 2).expect("completion dispatches");
        assert_eq!(turn.logical_turn_id, id);
        assert_eq!(turn.text, "vamos a empezar");
        assert_eq!(turn.mode, TurnAssemblyMode::AgentOwned);
        assert!(
            complete(&mut a, id, 2).is_none(),
            "dispatch is exactly once"
        );
    }

    #[test]
    fn scripted_comma_filled_pause_and_self_correction_continue_one_turn() {
        for (parts, expected) in [
            (
                vec!["if you want", "we can start"],
                "if you want we can start",
            ),
            (vec!["well", "let me think"], "well let me think"),
            (
                vec!["let's meet at", "no, at six"],
                "let's meet at no, at six",
            ),
        ] {
            let mut a = TurnAssembler::agent_owned();
            let id = a.on_start(1);
            let _ = a.on_final(1, speech(parts[0]));
            hold(&mut a, id, 1);
            let _ = a.on_start(2);
            let _ = a.on_final(2, speech(parts[1]));
            let turn = complete(&mut a, id, 2).unwrap();
            assert_eq!(turn.text, expected);
        }
    }

    #[test]
    fn completed_or_dispatched_turn_cannot_leak_into_next_turn() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_final(1, speech("vieja"));
        let _ = complete(&mut a, id, 1).expect("first turn dispatches");

        let next = a.on_start(2);
        assert_ne!(next, id);
        assert_eq!(a.on_final(1, speech("vieja")), None, "old final rejected");
        let turn = {
            let _ = a.on_final(2, speech("nueva"));
            complete(&mut a, next, 2).unwrap()
        };
        assert_eq!(turn.text, "nueva");
    }

    #[test]
    fn closing_turn_with_missing_final_cannot_absorb_new_onset() {
        let mut a = TurnAssembler::agent_owned();
        let old = a.on_start(1);
        let _ = a.on_start(2);
        let _ = a.on_final(1, speech("vieja"));
        // The newest segment owns the completion decision.
        let _ = complete(&mut a, old, 2);
        assert!(a.is_assembling(), "still waiting for segment 2's final");
        let fresh = a.on_start(3);
        assert_ne!(fresh, old);
        assert_eq!(
            a.on_final(2, speech("vieja")),
            None,
            "old pending text is gone"
        );
        let turn = {
            let _ = a.on_final(3, speech("limpia"));
            complete(&mut a, fresh, 3).unwrap()
        };
        assert_eq!(turn.text, "limpia");
    }

    #[test]
    fn late_final_is_accepted_only_for_registered_continuation_segment() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_final(2, speech("futuro"));
        let _ = a.on_abort(0, SpeechAbortReason::UnconfirmedOnset);
        assert_eq!(a.on_final(99, speech("desconocido")), None);
        hold(&mut a, id, 1);
        let _ = a.on_start(2);
        // The old registered segment's final arrives after the renewed onset.
        assert_eq!(a.on_final(1, speech("uno")), None);
        assert_eq!(a.on_final(2, speech("dos")), None);
        let turn = complete(&mut a, id, 2).unwrap();
        assert_eq!(turn.text, "uno dos");
    }

    #[test]
    fn out_of_order_finals_wait_and_emit_in_acoustic_order() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_start(2);
        assert_eq!(a.on_final(2, speech("dos")), None);
        assert!(complete(&mut a, id, 2).is_none(), "missing segment 1 final");
        let turn = a
            .on_final(1, speech("uno"))
            .expect("completion releases the turn");
        assert_eq!(turn.text, "uno dos");
    }

    #[test]
    fn duplicate_final_is_idempotent_and_cannot_replace_authoritative_text() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        assert_eq!(a.on_final(1, speech("primera")), None);
        assert_eq!(a.on_final(1, speech("reemplazo")), None);
        let turn = complete(&mut a, id, 1).unwrap();
        assert_eq!(turn.text, "primera");
    }

    #[test]
    fn complete_waits_for_all_required_finals_and_never_uses_partials() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_start(2);
        // Segment 2's final arrives, but segment 1 is still missing.
        assert_eq!(a.on_final(2, speech("dos")), None);
        assert!(
            complete(&mut a, id, 2).is_none(),
            "completion cannot bypass a missing final"
        );
        let turn = a
            .on_final(1, speech("uno"))
            .expect("the last authoritative final releases the turn");
        assert_eq!(turn.text, "uno dos");
    }

    #[test]
    fn authoritative_empty_or_unconfirmed_abort_does_not_erase_valid_text() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_final(1, speech("hola"));
        let _ = a.on_start(2);
        let _ = a.on_final(2, SegmentSpeech::empty());
        let _ = a.on_start(3);
        let _ = a.on_abort(3, SpeechAbortReason::UnconfirmedOnset);
        let turn = complete(&mut a, id, 3).unwrap();
        assert_eq!(turn.text, "hola");
    }

    #[test]
    fn all_empty_turn_emits_nothing() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_final(1, SegmentSpeech::empty());
        assert!(complete(&mut a, id, 1).is_none());
        assert!(!a.is_assembling());
    }

    #[test]
    fn timeout_transport_or_pending_supersession_faults_instead_of_truncating() {
        for reason in [
            SpeechAbortReason::FinalTimeout,
            SpeechAbortReason::TransportFailure,
            SpeechAbortReason::PendingSuperseded,
            SpeechAbortReason::AudioUnavailable,
        ] {
            let mut a = TurnAssembler::agent_owned();
            let id = a.on_start(1);
            let _ = a.on_final(1, speech("vieja"));
            let later = a.on_start(2);
            assert_eq!(later, id);
            let _ = a.on_start(3);
            // Abort the unresolved middle segment: old text (1) is faulted and
            // the later segment (3) is re-homed under a fresh clean turn.
            assert_eq!(a.on_abort(2, reason), None);
            let fresh = a.active_turn_id().expect("later segment is re-homed");
            assert_ne!(fresh, id);
            assert!(complete(&mut a, id, 1).is_none(), "old decision is ignored");
            assert!(complete(&mut a, fresh, 3).is_none(), "no final yet");
            let turn = a.on_final(3, speech("limpia"));
            let turn = turn.or_else(|| complete(&mut a, fresh, 3)).unwrap();
            assert_eq!(turn.text, "limpia");
        }
    }

    #[test]
    fn late_final_after_abort_is_rejected() {
        let mut a = TurnAssembler::agent_owned();
        let _ = a.on_start(1);
        let _ = a.on_abort(1, SpeechAbortReason::FinalTimeout);
        assert!(!a.is_assembling());
        assert_eq!(a.on_final(1, speech("tarde")), None);
    }

    #[test]
    fn abort_after_final_is_idempotent_and_keeps_later_segments() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_start(2);
        let _ = a.on_final(1, speech("primera"));

        // A duplicate/late timeout after the authoritative final must not
        // fault the turn or re-home segment 2.
        assert_eq!(a.on_abort(1, SpeechAbortReason::FinalTimeout), None);
        assert_eq!(a.active_turn_id(), Some(id));
        assert!(a.owns_segment(2));
        assert!(a.segment_has_final(1));
        assert!(!a.segment_has_final(2));
    }

    #[test]
    fn new_turn_invalidates_buffered_old_text_and_late_decisions() {
        let mut a = TurnAssembler::agent_owned();
        let old = a.on_start(1);
        let _ = a.on_final(1, speech("vieja"));
        let _ = complete(&mut a, old, 1).unwrap();
        let new = a.on_start(2);
        assert_ne!(new, old);
        assert!(complete(&mut a, old, 1).is_none());
        let _ = a.on_final(2, speech("nueva"));
        let turn = complete(&mut a, new, 2).unwrap();
        assert_eq!(turn.text, "nueva");
    }

    #[test]
    fn dispatch_is_exactly_once() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_final(1, speech("hola"));
        assert_eq!(complete(&mut a, id, 1).unwrap().text, "hola");
        assert!(complete(&mut a, id, 1).is_none());
        assert!(complete(&mut a, id, 1).is_none());
        assert_eq!(a.on_final(1, speech("hola")), None);
    }

    #[test]
    fn decision_for_unknown_segment_is_ignored() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_final(1, speech("hola"));
        assert!(complete(&mut a, id, 2).is_none());
        assert_eq!(complete(&mut a, id, 1).unwrap().text, "hola");
    }

    #[test]
    fn delayed_complete_for_earlier_segment_cannot_close_later_segment() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_final(1, speech("vamos a"));
        let _ = a.on_start(2);
        // A delayed completion for the earlier pause must be ignored.
        assert!(complete(&mut a, id, 1).is_none());
        assert!(a.is_assembling());
        // Even with segment 2's final present, the turn is still Open: no
        // completion decision exists for the newest segment yet.
        assert_eq!(a.on_final(2, speech("empezar")), None);
        assert!(a.is_assembling());
        let turn = complete(&mut a, id, 2).expect("newest segment completes");
        assert_eq!(turn.text, "vamos a empezar");
    }

    #[test]
    fn delayed_hold_for_earlier_segment_cannot_block_latest_completion() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_final(1, speech("uno"));
        let _ = a.on_start(2);
        let _ = a.on_final(2, speech("dos"));
        // A delayed hold for the earlier pause must be ignored.
        assert!(hold(&mut a, id, 1).is_none());
        let turn = complete(&mut a, id, 2).expect("latest completion dispatches");
        assert_eq!(turn.text, "uno dos");
    }

    #[test]
    fn hold_after_complete_cannot_reopen_a_closing_turn() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_start(2);
        let _ = a.on_final(1, speech("uno"));
        // Completion waits for segment 2's authoritative final.
        assert!(complete(&mut a, id, 2).is_none());
        // A reordered hold for the same segment must not reopen the turn.
        assert!(hold(&mut a, id, 2).is_none());
        assert!(a.is_assembling(), "the missing-final barrier still holds");
        let turn = a
            .on_final(2, speech("dos"))
            .expect("the missing final still dispatches under completion");
        assert_eq!(turn.text, "uno dos");
    }

    #[test]
    fn incompatible_speakers_fault_the_assembly() {
        let mut a = TurnAssembler::agent_owned();
        let id = a.on_start(1);
        let _ = a.on_final(1, speech("uno"));
        let _ = a.on_start(2);
        let _ = a.on_final(2, SegmentSpeech::new("dos", false, "Otra"));
        assert!(complete(&mut a, id, 2).is_none());
        assert!(!a.is_assembling());
    }

    #[test]
    fn legacy_never_waits_for_a_decision() {
        let mut a = TurnAssembler::legacy();
        let id = a.on_start(1);
        assert!(!a.is_assembling());
        assert!(complete(&mut a, id, 1).is_none());
    }
}
