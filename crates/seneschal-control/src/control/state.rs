use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, watch};

use super::audio::AudioControl;
use super::broadcast::{ControlBroadcast, ControlEvent};
use super::models::ModelControl;
use super::settings::SettingsService;
use seneschal_common::PermissionGate;
use seneschal_common::action_policy::ActionPolicyService;
use seneschal_common::context_files::ContextFiles;
use seneschal_common::db::Database;
use seneschal_common::tools::{ConversationMode, SharedConversationMode};
use seneschal_core::llm::LlmSession;
use seneschal_core::pipeline::frames::PipelineFrame;
use seneschal_core::pipeline::fsm::PipelineState;
use seneschal_settings::ManagementService;

/// Build the `StateChanged` Control event for a pipeline transition.
///
/// Single source of truth for the FSM → Control wire mapping, shared by the
/// supervisor observer in `main.rs`.
pub fn state_changed_event(state: &PipelineState) -> ControlEvent {
    ControlEvent::StateChanged {
        state: state.control_wire_state().to_string(),
        utterance_id: state.utterance_id(),
        pause_reason: state.control_pause_reason().map(str::to_string),
    }
}

/// Build the `ConversationModeChanged` Control event for a mode transition.
pub fn conversation_mode_changed_event(mode: ConversationMode) -> ControlEvent {
    ControlEvent::ConversationModeChanged {
        mode: mode.wire_token().to_string(),
    }
}

/// Forward every real conversation-mode transition to Control subscribers.
///
/// Subscribes before spawning so a transition racing startup is still
/// observed (the watch channel retains the latest value). This observer never
/// touches chat, notifications or TTS.
pub fn spawn_conversation_mode_observer(
    mode: SharedConversationMode,
    broadcast: ControlBroadcast,
) -> tokio::task::JoinHandle<()> {
    let mut rx = mode.subscribe();
    tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            broadcast.send(conversation_mode_changed_event(mode.get()));
        }
    })
}

pub struct ControlState {
    pub broadcast: ControlBroadcast,
    pub pipeline_state_rx: watch::Receiver<PipelineState>,
    /// Observable conversation mode (issue #5). Independent of the pipeline FSM.
    pub conv_mode: SharedConversationMode,
    pub tts_muted: Arc<AtomicBool>,
    pub play_cancel: Arc<AtomicBool>,
    pub barge_in_tx: broadcast::Sender<u64>,
    pub transcript_tx: mpsc::Sender<PipelineFrame>,
    pub llm_session: Arc<Mutex<LlmSession>>,
    pub db: Database,
    /// Shared with the main audio loop (voice permission path).
    pub permission_gate: Arc<PermissionGate>,
    /// Settings read/validate/apply service (issue #33).
    pub settings: Arc<SettingsService>,
    /// Transactional settings management with external approval.
    /// `Option` keeps test-state constructors small; the endpoints return 503
    /// when it is absent.
    pub management: Option<Arc<ManagementService>>,
    /// Unified external-action policy/audit service (issue #60).
    pub action_policy: Option<Arc<ActionPolicyService>>,
    /// Personal context files for the memory review/revert surface (issue #60).
    pub context_files: Option<ContextFiles>,
    /// Audio diagnostics (issue #34); always present when Control is wired by
    /// the daemon. `Option` keeps existing test-state constructors small while
    /// the endpoint returns a clear 503 when it is absent.
    pub audio: Option<Arc<AudioControl>>,
    /// Model manager (issue #35); `Option` for the same reason as `audio`.
    pub models: Option<Arc<ModelControl>>,
    /// Whether the daemon discovered a usable GPU at startup (issue #36).
    pub gpu_available: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use seneschal_core::pipeline::PauseReason;

    fn assert_event(
        state: PipelineState,
        wire: &str,
        utterance_id: Option<u64>,
        reason: Option<&str>,
    ) {
        match state_changed_event(&state) {
            ControlEvent::StateChanged {
                state: s,
                utterance_id: u,
                pause_reason: r,
            } => {
                assert_eq!(s, wire, "wire token for {state:?}");
                assert_eq!(u, utterance_id, "utterance id for {state:?}");
                assert_eq!(r.as_deref(), reason, "pause reason for {state:?}");
            }
            other => panic!("expected StateChanged, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn observer_forwards_real_transitions_and_skips_noops() {
        let handle: SharedConversationMode = Arc::new(
            seneschal_common::ConversationModeHandle::new(ConversationMode::Active),
        );
        let broadcast = ControlBroadcast::new(8);
        let mut rx = broadcast.subscribe();
        let task = spawn_conversation_mode_observer(Arc::clone(&handle), broadcast);

        handle.set(ConversationMode::Ambient);
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("mode event")
            .expect("broadcast open");
        assert!(matches!(
            event,
            ControlEvent::ConversationModeChanged { ref mode } if mode == "ambient"
        ));

        // A no-op set must not emit a duplicate event.
        assert!(!handle.set(ConversationMode::Ambient));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), rx.recv())
                .await
                .is_err()
        );

        handle.set(ConversationMode::AmbientLocked);
        let event = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("mode event")
            .expect("broadcast open");
        assert!(matches!(
            event,
            ControlEvent::ConversationModeChanged { ref mode } if mode == "ambient_locked"
        ));
        task.abort();
    }

    #[test]
    fn maps_every_conversation_mode_to_a_control_event() {
        for (mode, wire) in [
            (ConversationMode::Active, "active"),
            (ConversationMode::Ambient, "ambient"),
            (ConversationMode::AmbientLocked, "ambient_locked"),
        ] {
            match conversation_mode_changed_event(mode) {
                ControlEvent::ConversationModeChanged { mode } => assert_eq!(mode, wire),
                other => panic!("expected ConversationModeChanged, got {other:?}"),
            }
        }
    }

    /// Every FSM state maps to a `StateChanged` Control event with the stable
    /// wire token, the utterance id of speech states, and the pause reason.
    #[test]
    fn maps_every_pipeline_state_to_a_control_event() {
        assert_event(PipelineState::Idle, "idle", None, None);
        assert_event(
            PipelineState::Listening { utterance_id: 1 },
            "listening",
            Some(1),
            None,
        );
        assert_event(
            PipelineState::Thinking { utterance_id: 2 },
            "thinking",
            Some(2),
            None,
        );
        assert_event(
            PipelineState::Speaking { utterance_id: 3 },
            "speaking",
            Some(3),
            None,
        );
        assert_event(
            PipelineState::Paused {
                reason: PauseReason::Consolidation,
            },
            "paused",
            None,
            Some("consolidation"),
        );
    }
}
