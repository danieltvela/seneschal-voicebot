/// Manages when it's safe to announce agent task results without interrupting
/// the user or colliding with in-flight audio/turns.
///
/// Blocking logic (per issue #168):
/// - Blocked if: user is speaking, a turn is pending, or audio is queued
///   (not yet playing)
/// - NOT blocked just by having audio in playback (can announce after it
///   finishes)
///
/// Thread-safe usage: wrap in `Arc<Mutex<AnnouncementWindow>>`.
use std::collections::VecDeque;

#[derive(Debug, Clone)]
pub struct PendingAnnouncement {
    pub task: String,
    pub result: String,
    /// Durable ledger identity. `None` marks a legacy, in-memory-only
    /// announcement (e.g. an untracked result producer) that may be dropped by
    /// `interrupt()`.
    pub delegation_id: Option<String>,
}

#[derive(Debug)]
pub struct AnnouncementWindow {
    /// True while the user is actively speaking (VAD SpeechStart … SpeechEnd).
    user_speaking: bool,
    /// True while a logical user turn is held across one or more acoustic
    /// segments (issue #43). Unlike `user_speaking`, this spans intra-turn
    /// pauses and prevents announcements/commits from overtaking assembly.
    assembling: bool,
    /// True while the LLM turn is in-flight (TranscriptReady → LLMResponseDone).
    turn_pending: bool,
    /// Number of audio responses that have been queued (SentenceReady received
    /// by TTS task) but not yet started playback.
    audio_queued_count: usize,
    /// Number of audio responses currently being played by the audio output.
    playing_count: usize,
    /// FIFO queue of agent results waiting to be announced.
    pending: VecDeque<PendingAnnouncement>,
}

impl Default for AnnouncementWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl AnnouncementWindow {
    /// Create an empty window with no pending announcements.
    pub fn new() -> Self {
        Self {
            user_speaking: false,
            assembling: false,
            turn_pending: false,
            audio_queued_count: 0,
            playing_count: 0,
            pending: VecDeque::new(),
        }
    }

    // ── Turn lifecycle ────────────────────────────────────────────────────────

    /// Mark the start of a voice turn (transcript sent to the LLM pipeline).
    /// Dispatch atomically leaves assembly: the held logical turn becomes an
    /// in-flight LLM turn.
    pub fn begin_turn(&mut self) {
        self.assembling = false;
        self.turn_pending = true;
    }

    /// Mark whether a logical user turn is being assembled across acoustic
    /// segments. While set, `is_blocked()`/`pop_announcement()` must not let an
    /// agent/system announcement overtake the held user turn.
    pub fn set_assembling(&mut self, assembling: bool) {
        self.assembling = assembling;
    }

    /// True while a logical user turn is held and not yet dispatched.
    pub fn is_assembling(&self) -> bool {
        self.assembling
    }

    /// Mark the end of a voice turn (LLM response completed, pipeline back to
    /// Idle).
    pub fn end_turn(&mut self) {
        self.turn_pending = false;
    }

    // ── User speech ───────────────────────────────────────────────────────────

    /// Update whether the user is currently speaking.
    /// Called on `SpeechStart` (true) and `SpeechEnd` (false) from VAD.
    pub fn set_user_speaking(&mut self, speaking: bool) {
        self.user_speaking = speaking;
    }

    /// True while the user is actively speaking (VAD SpeechStart … SpeechEnd).
    pub fn is_user_speaking(&self) -> bool {
        self.user_speaking
    }

    // ── Audio lifecycle tracking ──────────────────────────────────────────────

    /// Register that a new audio response has been queued for playback
    /// (SentenceReady received by TTS task, before synthesis/playback starts).
    pub fn queue_audio(&mut self) {
        self.audio_queued_count += 1;
    }

    /// Move one audio response from "queued" to "playing" state.
    /// Called when the TTS task spawns the actual playback.
    pub fn start_playback(&mut self) {
        if self.audio_queued_count > 0 {
            self.audio_queued_count -= 1;
        }
        self.playing_count += 1;
    }

    /// Mark one playing response as finished.
    /// Called when playback completes (normal or barge-in cancellation).
    pub fn finish_playback(&mut self) {
        if self.playing_count > 0 {
            self.playing_count -= 1;
        }
    }

    /// True if there is at least one audio response currently playing.
    pub fn is_playing(&self) -> bool {
        self.playing_count > 0
    }

    /// True if audio is queued for playback or already playing. Used by the
    /// controller to decide whether a `Paused`/`Listening` onset still needs a
    /// wildcard TTS cleanup even though no turn id is visible in the FSM.
    pub fn has_active_audio(&self) -> bool {
        self.audio_queued_count > 0 || self.playing_count > 0
    }

    // ── Blocking logic ────────────────────────────────────────────────────────

    /// True when it is NOT safe to announce a new agent result.
    ///
    /// An announcement is blocked when:
    /// - the user is speaking,
    /// - a turn is pending (LLM is generating), or
    /// - audio is queued but not yet playing.
    ///
    /// Audio that is already playing does NOT block — the announcement can
    /// be delivered after playback finishes.
    pub fn is_blocked(&self) -> bool {
        self.user_speaking || self.assembling || self.turn_pending || self.audio_queued_count > 0
    }

    // ── Announcement queue ────────────────────────────────────────────────────

    /// Enqueue an agent task result that is not backed by the durable ledger.
    /// Legacy producers keep their current behavior (dropped on interrupt).
    pub fn queue_announcement(&mut self, task: String, result: String) {
        self.pending.push_back(PendingAnnouncement {
            task,
            result,
            delegation_id: None,
        });
    }

    /// Enqueue a durable delegation result. Queueing the same delegation twice
    /// is a no-op (issue #8): the ledger still holds the authoritative row.
    pub fn queue_delegation_announcement(
        &mut self,
        delegation_id: impl Into<String>,
        task: String,
        result: String,
    ) {
        let delegation_id = delegation_id.into();
        if self
            .pending
            .iter()
            .any(|item| item.delegation_id.as_deref() == Some(delegation_id.as_str()))
        {
            return;
        }
        self.pending.push_back(PendingAnnouncement {
            task,
            result,
            delegation_id: Some(delegation_id),
        });
    }

    /// True when the delegation is already queued for announcement.
    pub fn contains_delegation(&self, delegation_id: &str) -> bool {
        self.pending
            .iter()
            .any(|item| item.delegation_id.as_deref() == Some(delegation_id))
    }

    /// Try to pop the next announcement from the queue.
    ///
    /// Returns `None` if `is_blocked()` is true or if the queue is empty.
    /// Returns `Some(announcement)` when it is safe to announce.
    pub fn pop_announcement(&mut self) -> Option<PendingAnnouncement> {
        if self.is_blocked() {
            return None;
        }
        self.pending.pop_front()
    }

    /// True if there are announcements waiting in the queue.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Interrupt: reset the audio-queued count and drop only announcements
    /// that are not backed by the durable ledger. Durable results survive
    /// barge-in and are delivered on a later safe window; SQLite remains the
    /// authority, so `reset()` may still clear the in-memory queue. Does NOT
    /// affect `playing_count`, `user_speaking`, `assembling`, or `turn_pending`:
    /// the turn assembler owns the continuation/new-turn decision.
    pub fn interrupt(&mut self) {
        self.pending.retain(|item| item.delegation_id.is_some());
        self.audio_queued_count = 0;
    }

    /// Reset all state back to defaults. Use with care (e.g. shutdown).
    pub fn reset(&mut self) {
        self.user_speaking = false;
        self.assembling = false;
        self.turn_pending = false;
        self.audio_queued_count = 0;
        self.playing_count = 0;
        self.pending.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_window_is_not_blocked() {
        let w = AnnouncementWindow::new();
        assert!(!w.is_blocked());
    }

    #[test]
    fn blocked_when_user_speaking() {
        let mut w = AnnouncementWindow::new();
        w.set_user_speaking(true);
        assert!(w.is_blocked());
    }

    #[test]
    fn blocked_when_turn_pending() {
        let mut w = AnnouncementWindow::new();
        w.begin_turn();
        assert!(w.is_blocked());
    }

    #[test]
    fn blocked_when_audio_queued() {
        let mut w = AnnouncementWindow::new();
        w.queue_audio();
        assert!(w.is_blocked());
    }

    #[test]
    fn not_blocked_when_only_playing() {
        let mut w = AnnouncementWindow::new();
        w.start_playback(); // playing_count=1, audio_queued_count=0
        assert!(!w.is_blocked());
    }

    #[test]
    fn has_active_audio_covers_queued_and_playing() {
        let mut w = AnnouncementWindow::new();
        assert!(!w.has_active_audio());
        w.queue_audio();
        assert!(w.has_active_audio());
        w.start_playback();
        assert!(w.has_active_audio());
        w.finish_playback();
        assert!(!w.has_active_audio());
    }

    #[test]
    fn pop_returns_none_when_blocked() {
        let mut w = AnnouncementWindow::new();
        w.queue_announcement("test".into(), "result".into());
        w.set_user_speaking(true);
        assert!(w.pop_announcement().is_none());
    }

    #[test]
    fn pop_returns_some_when_not_blocked() {
        let mut w = AnnouncementWindow::new();
        w.queue_announcement("test".into(), "result".into());
        let a = w.pop_announcement().unwrap();
        assert_eq!(a.task, "test");
        assert_eq!(a.result, "result");
    }

    #[test]
    fn pop_returns_none_when_queue_empty() {
        let mut w = AnnouncementWindow::new();
        assert!(w.pop_announcement().is_none());
    }

    #[test]
    fn interrupt_clears_pending_and_audio_queued() {
        let mut w = AnnouncementWindow::new();
        w.queue_announcement("t1".into(), "r1".into());
        w.queue_audio();
        w.queue_audio();
        w.start_playback(); // playing_count=1
        assert!(w.has_pending());
        assert_eq!(w.audio_queued_count, 1); // 2 queued, 1 moved to playing

        w.interrupt();
        assert!(!w.has_pending());
        assert_eq!(w.audio_queued_count, 0);
        assert_eq!(w.playing_count, 1); // not cleared by interrupt
    }

    #[test]
    fn reset_clears_everything() {
        let mut w = AnnouncementWindow::new();
        w.set_user_speaking(true);
        w.begin_turn();
        w.queue_audio();
        w.start_playback();
        w.queue_announcement("t".into(), "r".into());

        w.reset();
        assert!(!w.is_blocked());
        assert!(!w.is_playing());
        assert!(!w.has_pending());
    }

    #[test]
    fn end_turn_unblocks() {
        let mut w = AnnouncementWindow::new();
        w.begin_turn();
        assert!(w.is_blocked());
        w.end_turn();
        assert!(!w.is_blocked());
    }

    #[test]
    fn queue_audio_then_start_playback_moves_count() {
        let mut w = AnnouncementWindow::new();
        w.queue_audio();
        w.queue_audio();
        assert_eq!(w.audio_queued_count, 2);
        assert_eq!(w.playing_count, 0);
        assert!(w.is_blocked());

        w.start_playback();
        assert_eq!(w.audio_queued_count, 1);
        assert_eq!(w.playing_count, 1);
        assert!(w.is_blocked()); // still blocked because audio_queued > 0

        w.start_playback();
        assert_eq!(w.audio_queued_count, 0);
        assert_eq!(w.playing_count, 2);
        assert!(!w.is_blocked()); // no longer blocked — only playing
    }

    #[test]
    fn finish_playback_decrements() {
        let mut w = AnnouncementWindow::new();
        w.start_playback();
        w.start_playback();
        assert_eq!(w.playing_count, 2);
        assert!(w.is_playing());

        w.finish_playback();
        assert_eq!(w.playing_count, 1);
        assert!(w.is_playing());

        w.finish_playback();
        assert_eq!(w.playing_count, 0);
        assert!(!w.is_playing());
    }

    #[test]
    fn fifo_order_is_preserved() {
        let mut w = AnnouncementWindow::new();
        w.queue_announcement("a".into(), "ra".into());
        w.queue_announcement("b".into(), "rb".into());
        w.queue_announcement("c".into(), "rc".into());

        assert_eq!(w.pop_announcement().unwrap().task, "a");
        assert_eq!(w.pop_announcement().unwrap().task, "b");
        assert_eq!(w.pop_announcement().unwrap().task, "c");
        assert!(w.pop_announcement().is_none());
    }

    #[test]
    fn assembling_turn_blocks_announcements() {
        let mut w = AnnouncementWindow::new();
        w.queue_announcement("agent".into(), "result".into());
        w.set_assembling(true);
        assert!(w.is_blocked());
        assert!(w.pop_announcement().is_none());

        // Intra-turn pause: the user is momentarily silent, assembly still
        // blocks the announcement.
        w.set_user_speaking(false);
        assert!(w.pop_announcement().is_none());

        // Dispatch atomically transitions assembling → turn_pending.
        w.begin_turn();
        assert!(!w.is_assembling());
        assert!(w.turn_pending);
        assert!(w.pop_announcement().is_none());
        w.end_turn();
        assert_eq!(w.pop_announcement().unwrap().task, "agent");
    }

    #[test]
    fn interrupt_does_not_discard_logical_assembly() {
        let mut w = AnnouncementWindow::new();
        w.set_assembling(true);
        w.interrupt();
        assert!(w.is_assembling(), "barge-in must not silently end assembly");
    }

    #[test]
    fn reset_clears_assembly() {
        let mut w = AnnouncementWindow::new();
        w.set_assembling(true);
        w.reset();
        assert!(!w.is_assembling());
        assert!(!w.is_blocked());
    }

    #[test]
    fn same_delegation_queued_twice_produces_one_item() {
        let mut w = AnnouncementWindow::new();
        w.queue_delegation_announcement("delegation-1", "task".into(), "result".into());
        w.queue_delegation_announcement("delegation-1", "task".into(), "result".into());
        assert!(w.contains_delegation("delegation-1"));
        let item = w.pop_announcement().unwrap();
        assert_eq!(item.delegation_id.as_deref(), Some("delegation-1"));
        assert!(w.pop_announcement().is_none());
    }

    #[test]
    fn distinct_delegations_retain_fifo_order() {
        let mut w = AnnouncementWindow::new();
        w.queue_delegation_announcement("d1", "a".into(), "ra".into());
        w.queue_delegation_announcement("d2", "b".into(), "rb".into());

        assert_eq!(
            w.pop_announcement().unwrap().delegation_id.as_deref(),
            Some("d1")
        );
        assert_eq!(
            w.pop_announcement().unwrap().delegation_id.as_deref(),
            Some("d2")
        );
    }

    #[test]
    fn interrupt_preserves_durable_announcements() {
        let mut w = AnnouncementWindow::new();
        w.queue_announcement("legacy".into(), "ephemeral".into());
        w.queue_delegation_announcement("durable", "task".into(), "result".into());
        w.queue_audio();

        w.interrupt();

        assert!(!w.contains_delegation("legacy"));
        assert!(w.contains_delegation("durable"));
        assert_eq!(w.audio_queued_count, 0);
        let item = w.pop_announcement().unwrap();
        assert_eq!(item.delegation_id.as_deref(), Some("durable"));
    }

    #[test]
    fn reset_clears_durable_queue_but_ledger_remains_authoritative() {
        let mut w = AnnouncementWindow::new();
        w.queue_delegation_announcement("durable", "task".into(), "result".into());
        w.reset();
        assert!(!w.has_pending());
        // A recovery pass may re-queue it from SQLite after reset.
        w.queue_delegation_announcement("durable", "task".into(), "result".into());
        assert!(w.contains_delegation("durable"));
    }
}
