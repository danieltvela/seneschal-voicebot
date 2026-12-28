use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use super::events::{InputSource, PipelineState, TuiEvent};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use ratatui::layout::Rect;
use seneschal_common::tools::{ConversationMode, PromptBuildState, SharedConversationMode};

/// Action returned by key event handling.
#[derive(Debug)]
pub enum Action {
    Quit,
    /// Send typed text to the main Seneschal pipeline.
    SubmitToSeneschal(String),
    ToggleTts,
    /// Re-pin the chat view to the bottom and re-enable auto-follow.
    ScrollToBottom,
    /// Toggle the shared conversation mode (Active ↔ Ambient) from a status bar click.
    ToggleConversationMode,
}

/// Role label for conversation messages.
#[derive(Clone, Debug, PartialEq)]
pub enum Role {
    User(InputSource),
    Assistant,
    Tool,
    Error,
    System,
    Splash,
    AgentTask,
}

/// Inline agent task state for timeline.inline rendering.
#[derive(Clone, Debug, PartialEq)]
pub enum AgentTaskStatus {
    Started,
    Running,
    Delegated,
    Finalizing,
    Completed,
    PermissionRequested,
    Failed,
}

/// Metadata for agent task messages (only meaningful when role == AgentTask).
#[derive(Clone, Debug)]
pub struct AgentTaskInfo {
    pub task_id: String,
    pub agent_name: String,
    pub status: AgentTaskStatus,
    pub options: Vec<String>,
    /// Chronological interaction log for this task (prompt, tool calls, agent
    /// messages, result). `content` always mirrors the last entry.
    pub entries: Vec<String>,
}

/// A clickable segment of the status bar.
#[derive(Clone, Debug)]
pub struct StatusBarSegment {
    #[allow(dead_code)]
    pub label: String,
    pub action: StatusBarAction,
    pub region: Rect,
}

/// Actions that can be triggered by clicking on a status bar segment.
#[derive(Clone, Debug, PartialEq)]
pub enum StatusBarAction {
    ToggleTts,
    ScrollToBottom,
    ToggleConversationMode,
}

/// A single message in the conversation view.
#[derive(Clone, Debug)]
pub struct ChatMessage {
    pub role: Role,
    pub content: String,
    pub timestamp: chrono::DateTime<chrono::Local>,
    /// Agent task metadata (only meaningful when role == AgentTask).
    pub agent_task: Option<AgentTaskInfo>,
    /// Whether the message is currently collapsed (shows a 1-line summary).
    pub collapsed: bool,
    /// Whether the user can collapse/expand this message via click or key.
    pub expandable: bool,
    /// True while tokens are still being appended (renders a cursor and is
    /// cleared by `AssistantDone`, the next user message, or Idle).
    pub streaming: bool,
}

impl ChatMessage {
    pub fn new(role: Role, content: String) -> Self {
        let expandable = matches!(
            role,
            Role::Tool | Role::Error | Role::System | Role::AgentTask
        );
        let collapsed = matches!(role, Role::Tool | Role::AgentTask);
        Self {
            role,
            content,
            timestamp: chrono::Local::now(),
            agent_task: None,
            collapsed,
            expandable,
            streaming: false,
        }
    }

    /// Convenience constructor for agent task messages.
    pub fn agent_task(info: AgentTaskInfo, content: String) -> Self {
        Self {
            role: Role::AgentTask,
            content,
            timestamp: chrono::Local::now(),
            agent_task: Some(info),
            collapsed: true,
            expandable: true,
            streaming: false,
        }
    }
}

/// TUI application state.
pub struct App {
    /// Conversation messages, including the assistant row that is currently
    /// receiving tokens (`ChatMessage::streaming`). Rendering it in the normal
    /// scrollable history (instead of a separate clipped pane) lets the user
    /// read the whole response while it is being spoken.
    pub messages: Vec<ChatMessage>,
    /// Current pipeline state.
    pub state: PipelineState,
    /// Text input buffer.
    pub input: String,
    /// Cursor position within input.
    pub cursor: usize,
    /// TTS enabled.
    pub tts_enabled: bool,
    /// Microphone input mute state (shared with the audio loop and device
    /// controls). Read each render tick so physical mute buttons update the
    /// status bar without a TUI event.
    pub input_muted: Arc<AtomicBool>,
    /// Whether the app should quit.
    pub should_quit: bool,
    /// Shared conversation mode — read each render tick directly from the pipeline.
    pub conv_mode: SharedConversationMode,
    /// Shared prompt-build state — read each render tick directly from the pipeline.
    pub prompt_build_state: Arc<Mutex<PromptBuildState>>,
    /// Scroll offset in lines (first visible line in the history view).
    pub scroll_offset: usize,
    /// If true, the chat view will auto-scroll to the bottom whenever new
    /// content is rendered. Manual scroll up disables this; scroll to bottom
    /// or message submission re-enables it.
    pub auto_scroll_to_bottom: bool,
    /// Per-message display line ranges computed during the last render (used for click mapping).
    pub item_line_ranges: Vec<(usize, usize)>,
    /// Total number of display lines in the chat history (for scrollbar).
    pub total_chat_lines: usize,
    /// Number of lines hidden below the current viewport (derived each frame
    /// when the view is not pinned to the bottom). Drives the "↓ N nuevos"
    /// status-bar indicator.
    pub new_lines_below: usize,
    /// Status bar segment regions computed during the last render (used for click mapping).
    pub status_bar_segments: Vec<StatusBarSegment>,
    /// The history area from the last render (used for mouse click mapping).
    pub history_area: Rect,
}

impl App {
    pub fn new(
        conv_mode: SharedConversationMode,
        prompt_build_state: Arc<Mutex<PromptBuildState>>,
        input_muted: Arc<AtomicBool>,
    ) -> Self {
        Self {
            input: String::new(),
            cursor: 0,
            messages: Vec::new(),
            state: PipelineState::Idle,
            tts_enabled: true,
            input_muted,
            conv_mode,
            prompt_build_state,
            should_quit: false,
            scroll_offset: 0,
            auto_scroll_to_bottom: true,
            item_line_ranges: Vec::new(),
            total_chat_lines: 0,
            new_lines_below: 0,
            status_bar_segments: Vec::new(),
            history_area: Rect::default(),
        }
    }

    pub fn input_destination_label(&self) -> String {
        "→ Seneschal".to_string()
    }

    /// Hard cap for UI history rehydration so large sessions do not freeze the TUI.
    pub const UI_HISTORY_HARD_CAP: usize = 100;

    /// Seed the chat buffer with messages restored from persistent session history.
    ///
    /// Roles are matched case-insensitively (`User`/`user`, etc.). `ToolExchanges`
    /// and other non-display roles are skipped. When `history` exceeds
    /// [`UI_HISTORY_HARD_CAP`], only the most recent messages are kept.
    ///
    /// Returns the number of messages actually appended.
    pub fn seed_history(&mut self, history: &[(String, String)]) -> usize {
        let slice = if history.len() > Self::UI_HISTORY_HARD_CAP {
            &history[history.len() - Self::UI_HISTORY_HARD_CAP..]
        } else {
            history
        };

        let mut seeded = 0usize;
        for (role, content) in slice {
            if content.is_empty() {
                continue;
            }
            let chat_role = match role.trim().to_ascii_lowercase().as_str() {
                "user" => Role::User(InputSource::Text),
                "assistant" => Role::Assistant,
                "system" => Role::System,
                // Skip ToolExchanges and any unknown role to avoid dumping JSON blobs.
                _ => continue,
            };
            self.messages
                .push(ChatMessage::new(chat_role, content.clone()));
            seeded += 1;
        }
        self.auto_scroll_to_bottom = true;
        seeded
    }

    /// Find an existing agent task message by task_id, returning a mutable reference.
    fn find_agent_task_mut(&mut self, task_id: &str) -> Option<&mut ChatMessage> {
        self.messages
            .iter_mut()
            .rev()
            .find(|msg| msg.agent_task.as_ref().map(|i| i.task_id.as_str()) == Some(task_id))
    }

    /// Mark the live assistant row as complete.
    fn finish_streaming_message(&mut self) {
        if let Some(message) = self
            .messages
            .iter_mut()
            .rev()
            .find(|message| message.role == Role::Assistant && message.streaming)
        {
            message.streaming = false;
        }
    }

    /// Append a streamed token to the live assistant row, creating it on the
    /// first token of a turn.
    fn push_assistant_token(&mut self, token: String) {
        if let Some(message) = self
            .messages
            .iter_mut()
            .rev()
            .find(|message| message.role == Role::Assistant && message.streaming)
        {
            message.content.push_str(&token);
            return;
        }
        let mut message = ChatMessage::new(Role::Assistant, token);
        message.streaming = true;
        self.messages.push(message);
    }

    /// Process a pipeline event and update app state.
    pub fn handle_tui_event(&mut self, event: TuiEvent) {
        match event {
            TuiEvent::StateChange(s) => {
                // Safety net: if the actor never sent `AssistantDone` (older
                // turn, crash), Idle closes the live row instead of letting it
                // absorb the next answer.
                if matches!(s, PipelineState::Idle) {
                    self.finish_streaming_message();
                }
                tracing::debug!(target: "tui", state = ?s, "TUI pipeline state");
                self.state = s;
            }
            TuiEvent::UserMessage { text, source } => {
                // A new user turn means any previous stream is over (barge-in
                // does not guarantee an AssistantDone).
                self.finish_streaming_message();
                self.messages
                    .push(ChatMessage::new(Role::User(source), text));
                self.auto_scroll_to_bottom = true;
            }
            TuiEvent::AssistantToken(token) => {
                self.push_assistant_token(token);
            }
            TuiEvent::AssistantDone => {
                self.finish_streaming_message();
            }
            TuiEvent::Error(msg) => {
                // A TTS/tool error can arrive while the LLM is still streaming
                // the same response. Do not split the live assistant row: the
                // error is a separate row and the tokens keep appending above it.
                self.messages.push(ChatMessage::new(Role::Error, msg));
            }
            TuiEvent::SystemNotification { text } => {
                self.finish_streaming_message();
                self.messages.push(ChatMessage::new(Role::System, text));
            }
            TuiEvent::ToolCall { name, result } => {
                let short = seneschal_core::pipeline::truncate_chars(&result, 120);
                self.messages
                    .push(ChatMessage::new(Role::Tool, format!("{name} -> {short}")));
            }
            TuiEvent::Splash => {
                self.messages
                    .push(ChatMessage::new(Role::Splash, String::new()));
            }
            TuiEvent::PromptBuildUpdate { prompt: new_text } => {
                let mut state = self.prompt_build_state.lock().unwrap();
                if let PromptBuildState::Active { ref mut prompt, .. } = *state {
                    *prompt = new_text;
                }
            }
            TuiEvent::PromptBuildStateChange { active } => {
                let mut state = self.prompt_build_state.lock().unwrap();
                if active {
                    if !state.is_active() {
                        *state = PromptBuildState::Active {
                            prompt: String::new(),
                        };
                    }
                } else {
                    *state = PromptBuildState::Inactive;
                }
            }
            // Agent task lifecycle events (timeline.inline — qwen-audio-agent style).
            TuiEvent::AgentTaskStarted {
                task_id,
                agent_name,
                objective,
            } => {
                // Dedup: skip if already exists and not terminal.
                if let Some(existing) = self.find_agent_task_mut(&task_id)
                    && !matches!(
                        existing.agent_task.as_ref().map(|i| &i.status),
                        Some(AgentTaskStatus::Completed) | Some(AgentTaskStatus::Failed)
                    )
                {
                    return;
                }
                self.messages.push(ChatMessage::agent_task(
                    AgentTaskInfo {
                        task_id,
                        agent_name,
                        status: AgentTaskStatus::Started,
                        options: vec![],
                        entries: vec![objective.clone()],
                    },
                    objective,
                ));
            }
            TuiEvent::AgentTaskPrompt { task_id, text } => {
                let line = format!("» {text}");
                if let Some(msg) = self.find_agent_task_mut(&task_id) {
                    if let Some(info) = &mut msg.agent_task {
                        info.status = AgentTaskStatus::Running;
                        info.entries.push(line.clone());
                    }
                    msg.content = line;
                } else {
                    self.messages.push(ChatMessage::agent_task(
                        AgentTaskInfo {
                            task_id,
                            agent_name: String::new(),
                            status: AgentTaskStatus::Running,
                            options: vec![],
                            entries: vec![line.clone()],
                        },
                        line,
                    ));
                }
            }
            TuiEvent::AgentTaskRunning { task_id, objective } => {
                if let Some(msg) = self.find_agent_task_mut(&task_id) {
                    if let Some(info) = &mut msg.agent_task {
                        info.status = AgentTaskStatus::Running;
                    }
                    if !objective.trim().is_empty() {
                        msg.agent_task
                            .as_mut()
                            .unwrap()
                            .entries
                            .push(objective.clone());
                        msg.content = objective;
                    }
                } else {
                    self.messages.push(ChatMessage::agent_task(
                        AgentTaskInfo {
                            task_id,
                            agent_name: String::new(),
                            status: AgentTaskStatus::Running,
                            options: vec![],
                            entries: vec![objective.clone()],
                        },
                        objective,
                    ));
                }
            }
            TuiEvent::AgentTaskDelegated { task_id, objective } => {
                let line = format!("[Proyecto en ejecución] {objective}");
                if let Some(msg) = self.find_agent_task_mut(&task_id) {
                    if let Some(info) = &mut msg.agent_task {
                        info.status = AgentTaskStatus::Delegated;
                        info.entries.push(line.clone());
                    }
                    msg.content = line;
                } else {
                    self.messages.push(ChatMessage::agent_task(
                        AgentTaskInfo {
                            task_id,
                            agent_name: String::new(),
                            status: AgentTaskStatus::Delegated,
                            options: vec![],
                            entries: vec![line.clone()],
                        },
                        line,
                    ));
                }
            }
            TuiEvent::AgentTaskFinalizing { task_id, .. } => {
                if let Some(msg) = self.find_agent_task_mut(&task_id) {
                    if let Some(info) = &mut msg.agent_task {
                        info.status = AgentTaskStatus::Finalizing;
                    }
                } else {
                    self.messages.push(ChatMessage::agent_task(
                        AgentTaskInfo {
                            task_id,
                            agent_name: String::new(),
                            status: AgentTaskStatus::Finalizing,
                            options: vec![],
                            entries: vec![],
                        },
                        String::new(),
                    ));
                }
            }
            TuiEvent::AgentTaskCompleted {
                task_id,
                objective: _,
                result,
            } => {
                if let Some(msg) = self.find_agent_task_mut(&task_id) {
                    if let Some(info) = &mut msg.agent_task {
                        info.status = AgentTaskStatus::Completed;
                        info.entries.push(result.clone());
                    }
                    msg.content = result;
                } else {
                    self.messages.push(ChatMessage::agent_task(
                        AgentTaskInfo {
                            task_id,
                            agent_name: String::new(),
                            status: AgentTaskStatus::Completed,
                            options: vec![],
                            entries: vec![result.clone()],
                        },
                        result,
                    ));
                }
            }
            TuiEvent::AgentTaskPermissionRequested {
                task_id,
                agent_name,
                description,
                options,
            } => {
                self.messages.push(ChatMessage::agent_task(
                    AgentTaskInfo {
                        task_id,
                        agent_name: agent_name.clone(),
                        status: AgentTaskStatus::PermissionRequested,
                        options: options.clone(),
                        entries: vec![description.clone()],
                    },
                    description,
                ));
            }
            TuiEvent::AgentTaskFailed { task_id, message } => {
                if let Some(msg) = self.find_agent_task_mut(&task_id) {
                    if let Some(info) = &mut msg.agent_task {
                        info.status = AgentTaskStatus::Failed;
                        info.entries.push(message.clone());
                    }
                    msg.content = message;
                } else {
                    self.messages.push(ChatMessage::agent_task(
                        AgentTaskInfo {
                            task_id,
                            agent_name: String::new(),
                            status: AgentTaskStatus::Failed,
                            options: vec![],
                            entries: vec![message.clone()],
                        },
                        message,
                    ));
                }
            }
        }
    }

    /// Toggle the collapse state of a message at the given index.
    /// Only works for messages with `expandable == true`.
    pub fn toggle_message(&mut self, index: usize) {
        if let Some(msg) = self.messages.get_mut(index)
            && msg.expandable
        {
            msg.collapsed = !msg.collapsed;
        }
    }

    /// Toggle the shared conversation mode: `Active` → `Ambient`, and
    /// `Ambient`/`AmbientLocked` → `Active`. An operator click overrides the
    /// tool-set lock (`AmbientLocked`).
    pub fn toggle_conversation_mode(&mut self) {
        self.conv_mode.update(|current| {
            Some(if matches!(current, ConversationMode::Active) {
                ConversationMode::Ambient
            } else {
                ConversationMode::Active
            })
        });
    }

    fn take_submit_action(&mut self) -> Option<Action> {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return None;
        }
        self.input.clear();
        self.cursor = 0;
        Some(Action::SubmitToSeneschal(text))
    }

    /// Maximum scroll offset for the current history viewport. Returns 0 when
    /// the viewport has not been computed yet (pre-render).
    pub fn current_bottom(&self) -> usize {
        if self.history_area.height == 0 {
            0
        } else {
            self.total_chat_lines
                .saturating_sub(self.history_area.height as usize)
        }
    }

    /// Scroll down by `n` lines, clamped to the current bottom. Re-pins
    /// auto-scroll when the bottom is reached.
    pub fn scroll_down_lines(&mut self, n: usize) {
        let bottom = self.current_bottom();
        self.scroll_offset = self.scroll_offset.saturating_add(n).min(bottom);
        if self.scroll_offset >= bottom {
            self.auto_scroll_to_bottom = true;
        }
    }

    /// Scroll up by `n` lines (saturating). Disables auto-scroll so the user
    /// can browse history without being yanked back to the bottom.
    pub fn scroll_up_lines(&mut self, n: usize) {
        self.scroll_offset = self.scroll_offset.saturating_sub(n);
        self.auto_scroll_to_bottom = false;
    }

    /// Process a crossterm event. Returns an Action if one should be taken.
    pub fn handle_event(&mut self, event: Event, history_area: Rect) -> Option<Action> {
        match event {
            Event::Mouse(mouse) => self.handle_mouse_event(mouse, history_area),
            Event::Key(key) => self.handle_key(key),
            _ => None,
        }
    }

    fn handle_mouse_event(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        history_area: Rect,
    ) -> Option<Action> {
        use crossterm::event::MouseButton;
        tracing::info!(
            target: "tui.mouse",
            kind = ?mouse.kind,
            col = mouse.column,
            row = mouse.row,
            "TUI mouse event received"
        );
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                let col = mouse.column;
                let row = mouse.row;
                // Check status bar clicks
                for segment in &self.status_bar_segments {
                    if col >= segment.region.x
                        && col < segment.region.right()
                        && row >= segment.region.y
                        && row < segment.region.bottom()
                    {
                        return match segment.action {
                            StatusBarAction::ToggleTts => Some(Action::ToggleTts),
                            StatusBarAction::ScrollToBottom => Some(Action::ScrollToBottom),
                            StatusBarAction::ToggleConversationMode => {
                                Some(Action::ToggleConversationMode)
                            }
                        };
                    }
                }
                // Check history area clicks
                if col >= history_area.x
                    && col < history_area.right()
                    && row >= history_area.y
                    && row < history_area.bottom()
                {
                    let relative_y = (row - history_area.y) as usize + self.scroll_offset;
                    for (i, &(start, end)) in self.item_line_ranges.iter().enumerate() {
                        if relative_y >= start && relative_y < end {
                            self.toggle_message(i);
                            return None;
                        }
                    }
                }
                None
            }
            MouseEventKind::ScrollDown => {
                self.scroll_down_lines(3);
                None
            }
            MouseEventKind::ScrollUp => {
                self.scroll_up_lines(3);
                None
            }
            _ => None,
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> Option<Action> {
        let KeyEvent {
            code, modifiers, ..
        } = key;

        if modifiers.contains(KeyModifiers::CONTROL) {
            match code {
                KeyCode::Char('c') => return Some(Action::Quit),
                KeyCode::Char('t') => return Some(Action::ToggleTts),
                _ => {}
            }
        }

        self.handle_insert_key(code, modifiers)
    }

    fn handle_insert_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> Option<Action> {
        match (modifiers, code) {
            (_, KeyCode::Esc) => None,
            (_, KeyCode::Enter) => self.take_submit_action(),
            // Scroll with Up/Down when input is empty
            (m, KeyCode::Up) if m.is_empty() && self.input.is_empty() => {
                self.scroll_up_lines(3);
                None
            }
            (m, KeyCode::Down) if m.is_empty() && self.input.is_empty() => {
                self.scroll_down_lines(3);
                None
            }
            (m, KeyCode::PageUp) if m.is_empty() => {
                self.scroll_up_lines(15);
                None
            }
            (m, KeyCode::PageDown) if m.is_empty() => {
                self.scroll_down_lines(15);
                None
            }
            // G jumps to the bottom (re-pins auto-scroll) when input is empty.
            (m, KeyCode::Char(c))
                if (m == KeyModifiers::NONE || m == KeyModifiers::SHIFT)
                    && self.input.is_empty()
                    && c.eq_ignore_ascii_case(&'g') =>
            {
                Some(Action::ScrollToBottom)
            }
            // Space toggles expand/collapse on the last expandable message
            (m, KeyCode::Char(' ')) if m.is_empty() && self.input.is_empty() => {
                for msg in self.messages.iter_mut().rev() {
                    if msg.expandable {
                        msg.collapsed = !msg.collapsed;
                        break;
                    }
                }
                None
            }
            (_, KeyCode::Backspace) => {
                if self.cursor > 0 {
                    let prev = self.input[..self.cursor]
                        .char_indices()
                        .next_back()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    self.input.drain(prev..self.cursor);
                    self.cursor = prev;
                }
                None
            }
            (_, KeyCode::Delete) => {
                if self.cursor < self.input.len() {
                    let next = self.input[self.cursor..]
                        .char_indices()
                        .nth(1)
                        .map(|(i, _)| self.cursor + i)
                        .unwrap_or(self.input.len());
                    self.input.drain(self.cursor..next);
                }
                None
            }
            (_, KeyCode::Left) => {
                if self.cursor > 0 {
                    self.cursor = self.input[..self.cursor]
                        .char_indices()
                        .next_back()
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                }
                None
            }
            (_, KeyCode::Right) => {
                if self.cursor < self.input.len() {
                    self.cursor = self.input[self.cursor..]
                        .char_indices()
                        .nth(1)
                        .map(|(i, _)| self.cursor + i)
                        .unwrap_or(self.input.len());
                }
                None
            }
            (_, KeyCode::Home) => {
                self.cursor = 0;
                None
            }
            (_, KeyCode::End) => {
                self.cursor = self.input.len();
                None
            }
            (KeyModifiers::NONE | KeyModifiers::SHIFT, KeyCode::Char(c)) => {
                self.input.insert(self.cursor, c);
                self.cursor += c.len_utf8();
                None
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{
        Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton,
        MouseEvent,
    };

    fn test_app() -> App {
        App::new(
            Arc::new(seneschal_common::ConversationModeHandle::new(
                ConversationMode::Active,
            )),
            Arc::new(Mutex::new(PromptBuildState::Inactive)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent {
            code,
            modifiers,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        })
    }

    #[test]
    fn insert_char_grows_input() {
        let mut app = test_app();
        app.handle_event(key(KeyCode::Char('a'), KeyModifiers::NONE), Rect::default());
        assert_eq!(app.input, "a");
    }

    #[test]
    fn enter_submit_with_esc_does_nothing() {
        let mut app = test_app();
        app.handle_event(key(KeyCode::Esc, KeyModifiers::NONE), Rect::default());
        assert!(app.input.is_empty());
    }

    #[test]
    fn enter_submit_seneschal_when_conversation_focused() {
        let mut app = test_app();
        app.input = "hello".into();
        app.cursor = 5;
        let action = app.handle_event(key(KeyCode::Enter, KeyModifiers::NONE), Rect::default());
        match action {
            Some(Action::SubmitToSeneschal(t)) => assert_eq!(t, "hello"),
            other => panic!("unexpected: {other:?}"),
        }
    }

    #[test]
    fn destination_label() {
        let app = test_app();
        assert_eq!(app.input_destination_label(), "→ Seneschal");
    }

    #[test]
    fn seed_history_maps_roles_case_insensitive() {
        let mut app = test_app();
        let history = vec![
            ("User".into(), "hola".into()),
            ("assistant".into(), "buenos dias".into()),
            ("SYSTEM".into(), "note".into()),
            ("ToolExchanges".into(), r#"[{"role":"tool"}]"#.into()),
            ("unknown".into(), "skip me".into()),
            ("User".into(), "".into()), // empty skipped
        ];
        let n = app.seed_history(&history);
        assert_eq!(n, 3);
        assert_eq!(app.messages.len(), 3);
        assert!(matches!(
            app.messages[0].role,
            Role::User(InputSource::Text)
        ));
        assert_eq!(app.messages[0].content, "hola");
        assert_eq!(app.messages[1].role, Role::Assistant);
        assert_eq!(app.messages[1].content, "buenos dias");
        assert_eq!(app.messages[2].role, Role::System);
        assert_eq!(app.messages[2].content, "note");
    }

    #[test]
    fn seed_history_empty_is_noop() {
        let mut app = test_app();
        assert_eq!(app.seed_history(&[]), 0);
        assert!(app.messages.is_empty());
    }

    #[test]
    fn streamed_assistant_tokens_live_in_history_until_done() {
        let mut app = test_app();
        app.handle_tui_event(TuiEvent::UserMessage {
            text: "hola".into(),
            source: InputSource::Voice,
        });
        app.handle_tui_event(TuiEvent::AssistantToken("Hola, ".into()));
        app.handle_tui_event(TuiEvent::AssistantToken("señor.".into()));

        assert_eq!(
            app.messages.len(),
            2,
            "one user row + one live assistant row"
        );
        let assistant = app.messages.last().unwrap();
        assert_eq!(assistant.role, Role::Assistant);
        assert_eq!(assistant.content, "Hola, señor.");
        assert!(
            assistant.streaming,
            "the row must stay live while streaming"
        );

        app.handle_tui_event(TuiEvent::AssistantDone);
        assert!(!app.messages.last().unwrap().streaming);
        assert_eq!(app.messages.last().unwrap().content, "Hola, señor.");
    }

    #[test]
    fn assistant_done_splits_consecutive_turns() {
        let mut app = test_app();
        app.handle_tui_event(TuiEvent::AssistantToken("primera".into()));
        app.handle_tui_event(TuiEvent::AssistantDone);
        app.handle_tui_event(TuiEvent::AssistantToken("segunda".into()));

        let assistants: Vec<_> = app
            .messages
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .collect();
        assert_eq!(assistants.len(), 2);
        assert_eq!(assistants[0].content, "primera");
        assert_eq!(assistants[1].content, "segunda");
        assert!(assistants[1].streaming);
    }

    #[test]
    fn error_mid_stream_keeps_the_assistant_row_together() {
        let mut app = test_app();
        app.handle_tui_event(TuiEvent::AssistantToken("Sistema arriba, ".into()));
        // A TTS/tool error can arrive between LLM tokens.
        app.handle_tui_event(TuiEvent::Error("TTS synthesis error".into()));
        app.handle_tui_event(TuiEvent::AssistantToken("señor.".into()));

        let assistants: Vec<_> = app
            .messages
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .collect();
        assert_eq!(
            assistants.len(),
            1,
            "the error row must not split the reply"
        );
        assert_eq!(assistants[0].content, "Sistema arriba, señor.");
        assert!(
            app.messages
                .iter()
                .any(|message| message.role == Role::Error)
        );
    }

    #[test]
    fn new_user_turn_finalizes_a_stream_without_assistant_done() {
        let mut app = test_app();
        app.handle_tui_event(TuiEvent::AssistantToken("parcial".into()));
        app.handle_tui_event(TuiEvent::UserMessage {
            text: "interrupción".into(),
            source: InputSource::Voice,
        });
        app.handle_tui_event(TuiEvent::AssistantToken("respuesta nueva".into()));

        let assistants: Vec<_> = app
            .messages
            .iter()
            .filter(|message| message.role == Role::Assistant)
            .collect();
        assert_eq!(assistants.len(), 2);
        assert!(!assistants[0].streaming);
        assert_eq!(assistants[0].content, "parcial");
        assert!(assistants[1].streaming);
    }

    #[test]
    fn idle_state_finalizes_a_stream_without_assistant_done() {
        let mut app = test_app();
        app.handle_tui_event(TuiEvent::AssistantToken("sin done".into()));
        app.handle_tui_event(TuiEvent::StateChange(PipelineState::Idle));

        assert!(!app.messages.last().unwrap().streaming);
    }

    #[test]
    fn state_change_events_update_the_status_bar_state() {
        let mut app = test_app();
        assert_eq!(app.state, PipelineState::Idle);

        for state in [
            PipelineState::Listening,
            PipelineState::Transcribing,
            PipelineState::Thinking,
            PipelineState::Speaking,
            PipelineState::Idle,
        ] {
            app.handle_tui_event(TuiEvent::StateChange(state.clone()));
            assert_eq!(app.state, state);
        }
    }

    #[test]
    fn seed_history_hard_cap_keeps_most_recent() {
        let mut app = test_app();
        let mut history = Vec::new();
        for i in 0..(App::UI_HISTORY_HARD_CAP + 25) {
            history.push(("User".into(), format!("msg {i}")));
        }
        let n = app.seed_history(&history);
        assert_eq!(n, App::UI_HISTORY_HARD_CAP);
        assert_eq!(app.messages.len(), App::UI_HISTORY_HARD_CAP);
        // First kept message is the 26th overall (index 25).
        assert_eq!(app.messages[0].content, "msg 25");
        assert_eq!(
            app.messages.last().unwrap().content,
            format!("msg {}", App::UI_HISTORY_HARD_CAP + 24)
        );
    }

    // agent task lifecycle — entries must accumulate, not overwrite

    #[test]
    fn agent_task_full_lifecycle_accumulates_entries() {
        let mut app = test_app();
        app.handle_tui_event(TuiEvent::AgentTaskStarted {
            task_id: "t1".into(),
            agent_name: "coder".into(),
            objective: "fix the bug".into(),
        });
        app.handle_tui_event(TuiEvent::AgentTaskPrompt {
            task_id: "t1".into(),
            text: "fix the bug in src/main.rs".into(),
        });
        app.handle_tui_event(TuiEvent::AgentTaskRunning {
            task_id: "t1".into(),
            objective: "Llamando a read_file...".into(),
        });
        app.handle_tui_event(TuiEvent::AgentTaskRunning {
            task_id: "t1".into(),
            objective: "Analisando el codigo".into(),
        });
        app.handle_tui_event(TuiEvent::AgentTaskFinalizing {
            task_id: "t1".into(),
            objective: "Finalizando".into(),
        });
        app.handle_tui_event(TuiEvent::AgentTaskCompleted {
            task_id: "t1".into(),
            objective: "fix the bug".into(),
            result: "Done: fixed main.rs".into(),
        });

        assert_eq!(app.messages.len(), 1);
        let msg = &app.messages[0];
        let info = msg.agent_task.as_ref().unwrap();
        assert_eq!(info.status, AgentTaskStatus::Completed);
        // Every interaction is preserved in order.
        assert_eq!(
            info.entries,
            vec![
                "fix the bug",
                "» fix the bug in src/main.rs",
                "Llamando a read_file...",
                "Analisando el codigo",
                "Done: fixed main.rs",
            ]
        );
        // content mirrors the last entry (result).
        assert_eq!(msg.content, "Done: fixed main.rs");
    }

    #[test]
    fn agent_task_running_empty_objective_does_not_append() {
        let mut app = test_app();
        app.handle_tui_event(TuiEvent::AgentTaskStarted {
            task_id: "t1".into(),
            agent_name: "coder".into(),
            objective: "task".into(),
        });
        app.handle_tui_event(TuiEvent::AgentTaskRunning {
            task_id: "t1".into(),
            objective: "   ".into(),
        });
        let info = &app.messages[0].agent_task.as_ref().unwrap();
        assert_eq!(info.entries.len(), 1);
        assert_eq!(info.status, AgentTaskStatus::Running);
    }

    #[test]
    fn agent_task_duplicate_started_is_deduped() {
        let mut app = test_app();
        app.handle_tui_event(TuiEvent::AgentTaskStarted {
            task_id: "t1".into(),
            agent_name: "coder".into(),
            objective: "task".into(),
        });
        app.handle_tui_event(TuiEvent::AgentTaskStarted {
            task_id: "t1".into(),
            agent_name: "coder".into(),
            objective: "task".into(),
        });
        assert_eq!(app.messages.len(), 1);
        assert_eq!(
            app.messages[0].agent_task.as_ref().unwrap().entries.len(),
            1
        );
    }

    #[test]
    fn agent_task_second_task_creates_separate_row() {
        let mut app = test_app();
        app.handle_tui_event(TuiEvent::AgentTaskStarted {
            task_id: "t1".into(),
            agent_name: "coder".into(),
            objective: "task one".into(),
        });
        app.handle_tui_event(TuiEvent::AgentTaskCompleted {
            task_id: "t1".into(),
            objective: "task one".into(),
            result: "result one".into(),
        });
        app.handle_tui_event(TuiEvent::AgentTaskStarted {
            task_id: "t2".into(),
            agent_name: "researcher".into(),
            objective: "task two".into(),
        });
        app.handle_tui_event(TuiEvent::AgentTaskCompleted {
            task_id: "t2".into(),
            objective: "task two".into(),
            result: "result two".into(),
        });
        assert_eq!(app.messages.len(), 2);
        assert_eq!(
            app.messages[0]
                .agent_task
                .as_ref()
                .unwrap()
                .entries
                .last()
                .unwrap(),
            "result one"
        );
        assert_eq!(
            app.messages[1]
                .agent_task
                .as_ref()
                .unwrap()
                .entries
                .last()
                .unwrap(),
            "result two"
        );
    }

    #[test]
    fn agent_task_failed_appends_error_message() {
        let mut app = test_app();
        app.handle_tui_event(TuiEvent::AgentTaskStarted {
            task_id: "t1".into(),
            agent_name: "coder".into(),
            objective: "task".into(),
        });
        app.handle_tui_event(TuiEvent::AgentTaskFailed {
            task_id: "t1".into(),
            message: "ACP error: boom".into(),
        });
        let info = app.messages[0].agent_task.as_ref().unwrap();
        assert_eq!(info.status, AgentTaskStatus::Failed);
        assert_eq!(info.entries, vec!["task", "ACP error: boom"]);
        assert_eq!(app.messages[0].content, "ACP error: boom");
    }

    // scroll helpers — issue #219

    #[test]
    fn current_bottom_is_zero_when_history_area_unset() {
        // history_area == Rect::default() (pre-primer render) -> 0
        let app = test_app();
        assert_eq!(app.history_area, Rect::default());
        assert_eq!(app.current_bottom(), 0);
    }

    #[test]
    fn current_bottom_uses_viewport_height() {
        let mut app = test_app();
        app.history_area = Rect::new(0, 0, 80, 20);
        app.total_chat_lines = 100;
        assert_eq!(app.current_bottom(), 80);
    }

    #[test]
    fn scroll_down_lines_jump_re_pins_when_reaching_bottom() {
        // Partimos con offset lejano y pin desactivado (como si el usuario
        // estuviera leyendo el historico). Un solo paso grande debe clavar
        // offset al bottom y re-activar auto_scroll_to_bottom.
        let mut app = test_app();
        app.history_area = Rect::new(0, 0, 80, 20);
        app.total_chat_lines = 100;
        app.scroll_offset = 10;
        app.auto_scroll_to_bottom = false;
        app.scroll_down_lines(500);
        assert_eq!(app.scroll_offset, 80);
        assert!(app.auto_scroll_to_bottom);
    }

    #[test]
    fn scroll_up_lines_with_pin_active_disables_auto_scroll() {
        // Partimos con pin activo (recien enviado / nuevo arranque). Un scroll
        // up debe desactivar auto_scroll para que el usuario pueda leer.
        let mut app = test_app();
        app.history_area = Rect::new(0, 0, 80, 20);
        app.total_chat_lines = 100;
        app.scroll_offset = 80;
        app.auto_scroll_to_bottom = true;
        app.scroll_up_lines(5);
        assert_eq!(app.scroll_offset, 75);
        assert!(!app.auto_scroll_to_bottom);
    }

    #[test]
    fn key_g_with_empty_input_jumps_to_bottom() {
        // G con input vacio -> Action::ScrollToBottom
        let mut app = test_app();
        let action = app.handle_event(key(KeyCode::Char('g'), KeyModifiers::NONE), Rect::default());
        match action {
            Some(Action::ScrollToBottom) => {}
            other => panic!("expected ScrollToBottom, got {other:?}"),
        }
    }

    #[test]
    fn key_g_with_non_empty_input_inserts_letter() {
        // G con input NO vacio -> inserta la letra 'g' (no se dispara como
        // atajo de scroll). Patron equivalente a Up/Down/Space.
        let mut app = test_app();
        app.input = "hola".into();
        app.cursor = 4;
        let action = app.handle_event(key(KeyCode::Char('g'), KeyModifiers::NONE), Rect::default());
        assert!(
            action.is_none(),
            "G must not produce an action while typing"
        );
        assert_eq!(app.input, "holag");
        assert_eq!(app.cursor, 5);
    }

    // status bar mode toggle — issue #229

    fn mouse_left_down(col: u16, row: u16) -> Event {
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn mouse_click_on_mode_segment_returns_toggle_action() {
        // Un click izquierdo sobre el segmento de modo (ACTIVE) en la barra
        // de estado debe devolver Action::ToggleConversationMode.
        let mut app = test_app();
        app.status_bar_segments = vec![StatusBarSegment {
            label: "ACTIVE".into(),
            action: StatusBarAction::ToggleConversationMode,
            region: Rect::new(30, 24, 6, 1),
        }];
        let action = app.handle_event(mouse_left_down(33, 24), Rect::default());
        match action {
            Some(Action::ToggleConversationMode) => {}
            other => panic!("expected ToggleConversationMode, got {other:?}"),
        }
    }

    #[test]
    fn toggle_conversation_mode_flips_active_ambient_active() {
        // test_app() arranca en Active. Dos clicks deben devolver al modo.
        let mut app = test_app();
        assert_eq!(app.conv_mode.get(), ConversationMode::Active);
        app.toggle_conversation_mode();
        assert_eq!(app.conv_mode.get(), ConversationMode::Ambient);
        app.toggle_conversation_mode();
        assert_eq!(app.conv_mode.get(), ConversationMode::Active);
    }

    #[test]
    fn toggle_conversation_mode_unlocks_ambient_locked() {
        // Un click del operador anula el lock seteado por la tool LLM.
        let mut app = test_app();
        app.conv_mode.set(ConversationMode::AmbientLocked);
        app.toggle_conversation_mode();
        assert_eq!(app.conv_mode.get(), ConversationMode::Active);
    }
}
