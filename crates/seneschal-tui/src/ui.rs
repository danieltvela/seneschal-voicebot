use std::sync::atomic::Ordering;

use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState},
};

use super::app::{AgentTaskStatus, App, ChatMessage, Role};
use super::events::{InputSource, PipelineState};
use seneschal_common::tools::ConversationMode;

const MAX_INPUT_ROWS: u16 = 4;

/// Compute layout heights for conversation stack regions inside `main_h`.
///
/// Returns `(history, streaming, prompt)`. Values sum to `main_h`.
/// Input and status are laid out outside this function (full width).
#[allow(dead_code)]
fn compute_layout_heights(
    total_h: u16,
    input_h: u16,
    prompt_h: u16,
    streaming_nonempty: bool,
) -> (u16, u16, u16, u16, u16) {
    // Legacy signature kept for tests: when called with full terminal height,
    // also returns input/status. Prefer `compute_conversation_heights` for the
    // side-by-side layout path.
    let status_h = 1u16;
    let after_status = total_h.saturating_sub(status_h);
    let input_clamped = input_h.min(after_status);
    let after_input = after_status.saturating_sub(input_clamped);
    let prompt_clamped = prompt_h.min(after_input);
    let remaining = after_input.saturating_sub(prompt_clamped);
    let (streaming_h, history_h) = if !streaming_nonempty || remaining < 3 {
        (0, remaining)
    } else {
        let sh = (remaining / 3).max(3).min(remaining);
        (sh, remaining.saturating_sub(sh))
    };
    (
        history_h,
        streaming_h,
        prompt_clamped,
        input_clamped,
        status_h,
    )
}

/// Heights for history/streaming/prompt inside a main pane of height `main_h`.
fn compute_conversation_heights(
    main_h: u16,
    prompt_h: u16,
    streaming_nonempty: bool,
) -> (u16, u16, u16) {
    let prompt_clamped = prompt_h.min(main_h);
    let remaining = main_h.saturating_sub(prompt_clamped);
    let (streaming_h, history_h) = if !streaming_nonempty || remaining < 3 {
        (0, remaining)
    } else {
        let sh = (remaining / 3).max(3).min(remaining);
        (sh, remaining.saturating_sub(sh))
    };
    (history_h, streaming_h, prompt_clamped)
}

/// Render the fullscreen TUI.
///
/// Outer: main | input | status. Main fills the full width.
pub fn render(frame: &mut Frame, app: &mut App) {
    let total = frame.area();
    let width = total.width as usize;

    let input_height =
        input_display_lines(&app.input, width).clamp(1, MAX_INPUT_ROWS as usize) as u16;
    let status_h = 1u16;
    let after_status = total.height.saturating_sub(status_h);
    let input_h = input_height.min(after_status);
    let main_h = after_status.saturating_sub(input_h);

    let outer = Layout::vertical([
        Constraint::Length(main_h),
        Constraint::Length(input_h),
        Constraint::Length(status_h),
    ])
    .split(total);

    let main_area = outer[0];
    let input_area = outer[1];
    let status_area = outer[2];

    let prompt_active = app.prompt_build_state.lock().unwrap().is_active();
    let prompt_height = if prompt_active {
        let prompt_text = app
            .prompt_build_state
            .lock()
            .unwrap()
            .prompt_text()
            .unwrap_or("")
            .to_string();
        compute_prompt_display_height(&prompt_text, width).min(6) as u16
    } else {
        0
    };

    // The live assistant response is part of the normal history (see
    // `App::push_assistant_token`), so there is no separate streaming pane to
    // clip. `false` keeps the shared height helper in its no-streaming shape.
    let (history_height, _streaming_height, prompt_h) =
        compute_conversation_heights(main_area.height, prompt_height, false);
    let main_parts = Layout::vertical([
        Constraint::Length(history_height),
        Constraint::Length(prompt_h),
    ])
    .split(main_area);

    if history_height > 0 {
        app.history_area = main_parts[0];
        render_chat_list(frame, app, main_parts[0]);
    }
    if prompt_height > 0 {
        render_prompt_display(frame, app, main_parts[1]);
    }

    render_input(frame, app, input_area);
    render_status(frame, app, status_area);
}

/// Resolve the effective scroll offset for the history view.
///
/// - When `auto_scroll` is true the offset always tracks the content end
///   (`total - viewport`, saturated at 0). Any prior `current` value is ignored.
/// - When `auto_scroll` is false the user's `current` offset is preserved,
///   but clamped to the current bottom so it cannot exceed the valid range
///   when the content shrinks.
pub fn resolve_scroll_offset(
    auto_scroll: bool,
    current: usize,
    total_lines: usize,
    viewport: usize,
) -> usize {
    let bottom = total_lines.saturating_sub(viewport);
    if auto_scroll {
        bottom
    } else {
        current.min(bottom)
    }
}

/// Render the message history using a scrollable Paragraph with line-based scrolling.
fn render_chat_list(frame: &mut Frame, app: &mut App, area: Rect) {
    if area.height == 0 {
        return;
    }

    let (text, total_lines, line_ranges) = build_chat_text(app, area.width);
    let viewport = area.height as usize;

    let scroll_offset = resolve_scroll_offset(
        app.auto_scroll_to_bottom,
        app.scroll_offset,
        total_lines,
        viewport,
    );
    app.scroll_offset = scroll_offset;
    app.new_lines_below = if app.auto_scroll_to_bottom {
        0
    } else {
        total_lines.saturating_sub(scroll_offset + viewport)
    };

    let scrollbar_width = 1u16;
    let text_area = Rect::new(
        area.x,
        area.y,
        area.width.saturating_sub(scrollbar_width),
        area.height,
    );
    let scrollbar_area = Rect::new(
        area.x + area.width.saturating_sub(scrollbar_width),
        area.y,
        scrollbar_width,
        area.height,
    );

    let paragraph = Paragraph::new(text).scroll((scroll_offset as u16, 0));
    frame.render_widget(paragraph, text_area);

    if total_lines > 0 {
        let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight).thumb_symbol("█");
        let viewport_lines = area.height as usize;
        let mut scrollbar_state = ScrollbarState::new(total_lines)
            .position(scroll_offset)
            .viewport_content_length(viewport_lines);
        frame.render_stateful_widget(scrollbar, scrollbar_area, &mut scrollbar_state);
    }

    app.item_line_ranges = line_ranges;
    app.total_chat_lines = total_lines;
}

/// Build the full chat text and per-message line ranges for click mapping.
fn build_chat_text(app: &App, width: u16) -> (Text<'static>, usize, Vec<(usize, usize)>) {
    let mut all_lines: Vec<Line<'static>> = Vec::new();
    let mut line_ranges: Vec<(usize, usize)> = Vec::new();

    for msg in &app.messages {
        let start = all_lines.len();
        if msg.collapsed && msg.expandable {
            all_lines.push(collapsed_summary_line(msg, width));
        } else {
            let lines = message_lines(msg, width);
            all_lines.extend(lines);
        }
        all_lines.push(Line::raw(""));
        let end = all_lines.len();
        line_ranges.push((start, end));
    }

    let total = all_lines.len();
    (Text::from(all_lines), total, line_ranges)
}

/// Build a 1-line summary for a collapsed message.
fn collapsed_summary_line(msg: &ChatMessage, width: u16) -> Line<'static> {
    let (icon, color) = match &msg.role {
        Role::Tool => ("▶", Color::Rgb(100, 100, 100)),
        Role::Error => ("▶", Color::Red),
        Role::System => ("▶", Color::Rgb(180, 180, 100)),
        Role::AgentTask => {
            let info = msg.agent_task.as_ref();
            let c = match info.map(|i| &i.status) {
                Some(AgentTaskStatus::Completed) => Color::Green,
                Some(AgentTaskStatus::Failed) => Color::Red,
                Some(AgentTaskStatus::PermissionRequested) => Color::Yellow,
                _ => Color::Magenta,
            };
            ("▶", c)
        }
        _ => ("▶", Color::Rgb(100, 100, 100)),
    };

    let role_label = match &msg.role {
        Role::Tool => "tool",
        Role::Error => "error",
        Role::System => "system",
        Role::AgentTask => {
            if let Some(info) = &msg.agent_task
                && !info.agent_name.is_empty()
            {
                return Line::from(vec![Span::styled(
                    format!(
                        "▶ {} ({}) ",
                        truncate_str(
                            &msg.content,
                            (width as usize).saturating_sub(info.agent_name.len() + 10)
                        ),
                        info.agent_name
                    ),
                    Style::default().fg(color),
                )]);
            }
            "agent"
        }
        _ => "?",
    };

    let truncated = truncate_str(&msg.content, width as usize);
    Line::from(vec![Span::styled(
        format!("{icon} [{role_label}] {truncated}"),
        Style::default().fg(color),
    )])
}

fn truncate_str(s: &str, max_len: usize) -> String {
    let single_line = s.lines().next().unwrap_or("");
    if single_line.len() > max_len.saturating_sub(3) {
        let cut = max_len.saturating_sub(6);
        let truncated: String = single_line.chars().take(cut).collect();
        format!("{truncated}...")
    } else {
        single_line.to_string()
    }
}

/// Render the SENECHAL splash screen (blue, centered).
fn render_splash(text: &str, width: usize) -> Vec<Line<'static>> {
    let text = text.to_string(); // Clone to make it 'static
    let mut lines: Vec<Line<'static>> = vec![];

    // Add top border
    lines.push(Line::from(vec![
        Span::raw("┌"),
        Span::raw("─".repeat(width.saturating_sub(2))),
        Span::raw("┐"),
    ]));

    // Add splash content with blue styling
    for line in text.lines() {
        let trimmed = line.trim_end().to_string();
        if !trimmed.is_empty() {
            lines.push(Line::from(vec![
                Span::raw("│ "),
                Span::styled(
                    trimmed,
                    Style::default()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
            ]));
        }
    }

    // Add bottom border
    lines.push(Line::from(vec![
        Span::raw("└"),
        Span::raw("─".repeat(width.saturating_sub(2))),
        Span::raw("┘"),
    ]));

    lines
}

/// Build display lines for a finalized message.
fn message_lines(msg: &ChatMessage, width: u16) -> Vec<Line<'static>> {
    let w = width as usize;
    let mut lines: Vec<Line<'static>> = vec![];

    match &msg.role {
        Role::Splash => {
            // Splash screen - show SENECHAL ASCII art
            let splash_text = r#"
  _    _     _            ______             
 | |  | |   (_)          (____  \       _    
 | |  | |__  _  ____ ____ ____)  ) ___ | |_  
  \ \/ / _ \| |/ ___) _  )  __  ( / _ \|  _) 
   \  / |_| | ( (__( (/ /| |__)  ) |_| | |__ 
    \/ \___/|_|\____)____)______/ \___/ \___)
"#;
            lines.extend(render_splash(splash_text, w));
        }
        Role::User(source) => {
            let source_label = match source {
                InputSource::Voice => "voice",
                InputSource::Text => "text",
            };
            let time = msg.timestamp.format("%Y-%m-%d %H:%M:%S").to_string();

            lines.push(Line::from(vec![
                Span::raw("┌ "),
                Span::styled(
                    format!("You [{source_label}]"),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(time, Style::default().fg(Color::Rgb(100, 100, 100))),
            ]));

            for content_line in msg.content.lines() {
                let wrapped = word_wrap_plain(content_line, w.saturating_sub(2));
                for line in wrapped {
                    lines.push(Line::from(vec![Span::raw("│ "), Span::raw(line)]));
                }
            }

            let content_lines = msg.content.lines().count();
            if content_lines > 0 {
                lines.push(Line::from(vec![
                    Span::raw("└"),
                    Span::raw("─".repeat(w.saturating_sub(2))),
                    Span::raw("┘"),
                ]));
            }
        }
        Role::Assistant => {
            let time = msg.timestamp.format("%Y-%m-%d %H:%M:%S").to_string();

            lines.push(Line::from(vec![
                Span::raw("┌ "),
                Span::styled(
                    "seneschal",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(time, Style::default().fg(Color::Rgb(100, 100, 100))),
            ]));

            for content_line in msg.content.lines() {
                let wrapped = word_wrap_plain(content_line, w.saturating_sub(2));
                for line in wrapped {
                    lines.push(Line::from(vec![Span::raw("│ "), Span::raw(line)]));
                }
            }
            if msg.streaming {
                lines.push(Line::from(vec![
                    Span::raw("│ "),
                    Span::styled("▌", Style::default().fg(Color::Green)),
                ]));
            }

            let content_lines = msg.content.lines().count();
            if content_lines > 0 {
                lines.push(Line::from(vec![
                    Span::raw("└"),
                    Span::raw("─".repeat(w.saturating_sub(2))),
                    Span::raw("┘"),
                ]));
            }
        }
        Role::Tool => {
            // Tool call - gray, indented
            let tool_text = format!("  > tool: {}", msg.content);
            for row in word_wrap_plain(&tool_text, w) {
                lines.push(Line::from(vec![Span::styled(
                    row,
                    Style::default().fg(Color::Rgb(100, 100, 100)).italic(),
                )]));
            }
        }
        Role::System => {
            let time = msg.timestamp.format("%Y-%m-%d %H:%M:%S").to_string();

            lines.push(Line::from(vec![
                Span::raw("┌ "),
                Span::styled(
                    "System",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(time, Style::default().fg(Color::Rgb(100, 100, 100))),
            ]));

            for content_line in msg.content.lines() {
                let wrapped = word_wrap_plain(content_line, w.saturating_sub(2));
                for line in wrapped {
                    lines.push(Line::from(vec![Span::styled(
                        format!("│ {line}"),
                        Style::default()
                            .fg(Color::Rgb(180, 180, 100))
                            .add_modifier(Modifier::ITALIC),
                    )]));
                }
            }

            let content_lines = msg.content.lines().count();
            if content_lines > 0 {
                lines.push(Line::from(vec![
                    Span::raw("└"),
                    Span::raw("─".repeat(w.saturating_sub(2))),
                    Span::raw("┘"),
                ]));
            }
        }
        Role::Error => {
            let time = msg.timestamp.format("%Y-%m-%d %H:%M:%S").to_string();

            lines.push(Line::from(vec![
                Span::raw("┌ "),
                Span::styled(
                    "ERROR",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(time, Style::default().fg(Color::Rgb(100, 100, 100))),
            ]));

            for content_line in msg.content.lines() {
                let wrapped = word_wrap_plain(content_line, w.saturating_sub(2));
                for line in wrapped {
                    lines.push(Line::from(vec![
                        Span::styled("│ ", Style::default().fg(Color::Red)),
                        Span::styled(line, Style::default().fg(Color::Red)),
                    ]));
                }
            }

            let content_lines = msg.content.lines().count();
            if content_lines > 0 {
                lines.push(Line::from(vec![
                    Span::raw("└"),
                    Span::raw("─".repeat(w.saturating_sub(2))),
                    Span::raw("┘"),
                ]));
            }
        }
        Role::AgentTask => {
            let info = match &msg.agent_task {
                Some(i) => i,
                None => return lines,
            };
            let time = msg.timestamp.format("%Y-%m-%d %H:%M:%S").to_string();

            // Status label and color
            let (label, color) = match info.status {
                AgentTaskStatus::Started => ("[Iniciando]", Color::Magenta),
                AgentTaskStatus::Running => ("[Procesando]", Color::Magenta),
                AgentTaskStatus::Delegated => ("[Proyecto en ejecución]", Color::Magenta),
                AgentTaskStatus::Finalizing => ("[Organizando resultados]", Color::Magenta),
                AgentTaskStatus::Completed => ("[Completado]", Color::Green),
                AgentTaskStatus::PermissionRequested => ("[Necesita confirmación]", Color::Yellow),
                AgentTaskStatus::Failed => ("[Error]", Color::Red),
            };
            let header = if info.agent_name.is_empty() {
                label.to_string()
            } else {
                format!("{label} {}", info.agent_name)
            };

            lines.push(Line::from(vec![
                Span::raw("┌ "),
                Span::styled(
                    header,
                    Style::default().fg(color).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(time, Style::default().fg(Color::Rgb(100, 100, 100))),
            ]));

            // Content
            let content_color = if info.status == AgentTaskStatus::Completed {
                Color::Green
            } else if info.status == AgentTaskStatus::Failed {
                Color::Red
            } else if info.status == AgentTaskStatus::PermissionRequested {
                Color::Yellow
            } else {
                Color::Rgb(200, 160, 200)
            };
            for entry in &info.entries {
                if entry.trim().is_empty() {
                    continue;
                }
                for content_line in entry.lines() {
                    let wrapped = word_wrap_plain(content_line, w.saturating_sub(2));
                    for line in wrapped {
                        lines.push(Line::from(vec![Span::styled(
                            format!("│ {line}"),
                            Style::default().fg(content_color),
                        )]));
                    }
                }
            }

            // Options for permission requests
            if info.status == AgentTaskStatus::PermissionRequested && !info.options.is_empty() {
                let opts_text = format!("Opciones: {}", info.options.join(" / "));
                for row in word_wrap_plain(&opts_text, w.saturating_sub(2)) {
                    lines.push(Line::from(vec![Span::styled(
                        format!("│ {row}"),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )]));
                }
            }

            let has_content = info.entries.iter().any(|e| !e.trim().is_empty());
            if has_content {
                lines.push(Line::from(vec![
                    Span::raw("└"),
                    Span::raw("─".repeat(w.saturating_sub(2))),
                    Span::raw("┘"),
                ]));
            }
        }
    }

    lines
}

/// Render the prompt-build display (read-only).
fn render_prompt_display(frame: &mut Frame, app: &App, area: Rect) {
    let width = area.width as usize;
    let prompt_text = app
        .prompt_build_state
        .lock()
        .unwrap()
        .prompt_text()
        .unwrap_or("")
        .to_string();

    let mut lines: Vec<Line<'static>> = vec![Line::from(vec![
        Span::raw("┌ "),
        Span::styled(
            "PROMPT BUILD",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    ])];

    if prompt_text.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("│ ", Style::default().fg(Color::Rgb(100, 100, 100))),
            Span::styled(
                "(awaiting instructions...)",
                Style::default().fg(Color::Rgb(100, 100, 100)).italic(),
            ),
        ]));
    } else {
        for content_line in prompt_text.lines() {
            let wrapped = word_wrap_plain(&format!("│ {content_line}"), width);
            for row in wrapped {
                lines.push(Line::from(vec![Span::styled(
                    row,
                    Style::default().fg(Color::Yellow),
                )]));
            }
        }
    }

    lines.push(Line::from(vec![
        Span::raw("└"),
        Span::raw("─".repeat(width.saturating_sub(2))),
        Span::raw("┘"),
    ]));

    // Clip to area height
    let skip = lines.len().saturating_sub(area.height as usize);
    let display = Text::from(lines[skip..].to_vec());
    frame.render_widget(Paragraph::new(display), area);
}

/// Compute the display height needed for the prompt-build content.
fn compute_prompt_display_height(prompt_text: &str, width: usize) -> usize {
    if prompt_text.is_empty() {
        // Title line + "(awaiting...)" line + bottom border = 3
        return 3;
    }
    let mut total = 2; // title line + bottom border
    for line in prompt_text.lines() {
        let wrapped = word_wrap_plain(&format!("│ {line}"), width);
        total += wrapped.len();
    }
    total
}

/// Render the text input — no border, full width.
fn render_input(frame: &mut Frame, app: &App, area: Rect) {
    let width = area.width as usize;
    let dest = app.input_destination_label();

    let text = if app.input.is_empty() {
        Text::from(Line::from(vec![
            Span::styled("┌ ", Style::default().fg(Color::Rgb(100, 100, 100))),
            Span::styled(format!("[{dest}] "), Style::default().fg(Color::Cyan)),
            Span::styled(
                "Type a message... (Enter to send)",
                Style::default().fg(Color::Rgb(100, 100, 100)),
            ),
        ]))
    } else {
        let prefix = format!("│ [{dest}] ");
        let content = app.input.clone();
        let chars: Vec<char> = content.chars().collect();
        let wrap_w = width.saturating_sub(prefix.chars().count()).max(1);
        let lines: Vec<Line> = if width == 0 {
            vec![Line::from(vec![
                Span::styled(prefix, Style::default().fg(Color::Rgb(100, 100, 100))),
                Span::raw(app.input.as_str()),
            ])]
        } else {
            chars
                .chunks(wrap_w)
                .enumerate()
                .map(|(i, chunk)| {
                    if i == 0 {
                        Line::from(vec![
                            Span::styled(
                                prefix.clone(),
                                Style::default().fg(Color::Rgb(100, 100, 100)),
                            ),
                            Span::raw(chunk.iter().collect::<String>()),
                        ])
                    } else {
                        Line::from(vec![Span::raw(chunk.iter().collect::<String>())])
                    }
                })
                .collect()
        };
        Text::from(lines)
    };

    frame.render_widget(Paragraph::new(text), area);

    // Always show cursor in insert mode
    {
        let dest_prefix_w = format!("│ [{dest}] ").chars().count();
        let char_pos = app.input[..app.cursor].chars().count();
        let wrap_w = (area.width as usize).saturating_sub(dest_prefix_w).max(1);
        let (row, col) = if width == 0 {
            (0u16, dest_prefix_w as u16 + char_pos as u16)
        } else {
            let line_num = char_pos / wrap_w;
            let col_in_line = char_pos % wrap_w;
            let col = if line_num == 0 {
                dest_prefix_w + col_in_line
            } else {
                col_in_line
            };
            (line_num as u16, col as u16)
        };
        frame.set_cursor_position((area.x + col, area.y + row));
    }
}

/// Compact, plain-language conversation-mode label and its status-bar color.
/// The mode is an independent axis from the pipeline state.
fn conversation_mode_label(mode: ConversationMode) -> (&'static str, Color) {
    match mode {
        ConversationMode::Active => ("ACTIVE · no wake word", Color::Cyan),
        ConversationMode::Ambient => ("AMBIENT · wake word", Color::Rgb(100, 100, 100)),
        ConversationMode::AmbientLocked => ("AMBIENT LOCKED · wake word", Color::Yellow),
    }
}

/// Compact microphone mute indicator. Mute enabled is red; disabled is gray.
fn mic_mute_label(muted: bool) -> (&'static str, Color) {
    if muted {
        ("MIC MUTE ON", Color::Red)
    } else {
        ("MIC MUTE OFF", Color::Rgb(100, 100, 100))
    }
}

/// Render the status bar at the bottom of the viewport.
fn render_status(frame: &mut Frame, app: &mut App, area: Rect) {
    let (state_label, state_color) = match app.state {
        PipelineState::Idle => ("● IDLE", Color::Rgb(100, 100, 100)),
        PipelineState::Listening => ("● LISTENING", Color::Green),
        PipelineState::Transcribing => ("● TRANSCRIBING", Color::Yellow),
        PipelineState::Thinking => ("● THINKING", Color::Rgb(100, 100, 255)),
        PipelineState::Speaking => ("● SPEAKING", Color::Magenta),
    };

    let tts_label = if app.tts_enabled { "TTS ON" } else { "TTS OFF" };
    let tts_color = if app.tts_enabled {
        Color::Green
    } else {
        Color::Rgb(100, 100, 100)
    };

    let mic_muted = app.input_muted.load(Ordering::SeqCst);
    let (mic_label, mic_color) = mic_mute_label(mic_muted);

    let (conv_label, conv_color) = conversation_mode_label(app.conv_mode.get());

    let new_lines = app.new_lines_below;
    let new_label = if new_lines > 0 {
        Some(format!("↓ {new_lines} nuevos"))
    } else {
        None
    };

    let mut spans: Vec<Span> = Vec::new();
    let mut cursor_x: u16 = area.x;
    let push = |spans: &mut Vec<Span>, cursor: &mut u16, text: &str, style: Style| {
        spans.push(Span::styled(text.to_string(), style));
        *cursor += text.chars().count() as u16;
    };
    push(
        &mut spans,
        &mut cursor_x,
        " seneschal ",
        Style::default().fg(Color::Rgb(200, 200, 200)).bold(),
    );
    push(&mut spans, &mut cursor_x, " ", Style::default());
    push(
        &mut spans,
        &mut cursor_x,
        state_label,
        Style::default().fg(state_color),
    );
    push(&mut spans, &mut cursor_x, " │ ", Style::default());
    push(
        &mut spans,
        &mut cursor_x,
        mic_label,
        Style::default().fg(mic_color),
    );
    push(&mut spans, &mut cursor_x, " │ ", Style::default());
    let tts_x = cursor_x;
    push(
        &mut spans,
        &mut cursor_x,
        tts_label,
        Style::default().fg(tts_color),
    );
    push(&mut spans, &mut cursor_x, " │ ", Style::default());
    let conv_x = cursor_x;
    push(
        &mut spans,
        &mut cursor_x,
        conv_label,
        Style::default().fg(conv_color),
    );
    let mut new_x: Option<u16> = None;
    if let Some(ref label) = new_label {
        push(&mut spans, &mut cursor_x, " │ ", Style::default());
        new_x = Some(cursor_x);
        push(
            &mut spans,
            &mut cursor_x,
            label.as_str(),
            Style::default().fg(Color::Cyan).bold(),
        );
    }
    push(&mut spans, &mut cursor_x, " │ ", Style::default());
    push(
        &mut spans,
        &mut cursor_x,
        "Ctrl+T TTS  G↓ bottom  Ctrl+C quit",
        Style::default().fg(Color::Rgb(100, 100, 100)),
    );

    let text = Text::from(vec![Line::from(spans)]);

    let block = Block::default().style(Style::default().bg(Color::Rgb(40, 40, 50)));

    frame.render_widget(Paragraph::new(text).block(block), area);

    let mut segments = Vec::new();
    segments.push((
        tts_label.to_string(),
        super::app::StatusBarAction::ToggleTts,
        Rect::new(tts_x, area.y, tts_label.chars().count() as u16, 1),
    ));
    segments.push((
        conv_label.to_string(),
        super::app::StatusBarAction::ToggleConversationMode,
        Rect::new(conv_x, area.y, conv_label.chars().count() as u16, 1),
    ));
    if let (Some(label), Some(x)) = (new_label.as_ref(), new_x) {
        segments.push((
            label.clone(),
            super::app::StatusBarAction::ScrollToBottom,
            Rect::new(x, area.y, label.chars().count() as u16, 1),
        ));
    }
    app.status_bar_segments = segments
        .into_iter()
        .map(|(label, action, region)| super::app::StatusBarSegment {
            label,
            action,
            region,
        })
        .collect();
}

/// Number of visual rows the input text occupies with hard-wrap at `width`.
fn input_display_lines(input: &str, width: usize) -> usize {
    if width == 0 || input.is_empty() {
        return 1;
    }
    let char_count = input.chars().count();
    char_count.div_ceil(width)
}

/// Word-wrap `text` to `width` columns. Returns one owned `String` per visual row.
fn word_wrap_plain(text: &str, width: usize) -> Vec<String> {
    if width == 0 || text.is_empty() {
        return vec![text.to_string()];
    }

    let mut rows: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut current_w: usize = 0;

    let content = text.trim_start_matches(' ');
    let leading = text.len() - content.len();
    for _ in 0..leading {
        if current_w < width {
            current.push(' ');
            current_w += 1;
        } else {
            rows.push(std::mem::take(&mut current));
            current.push(' ');
            current_w = 1;
        }
    }

    let mut after_leading = leading > 0;

    for word in content.split_whitespace() {
        let ww = word.chars().count();
        if after_leading {
            after_leading = false;
            if current_w + ww <= width {
                current.push_str(word);
                current_w += ww;
            } else {
                rows.push(std::mem::take(&mut current));
                current_w = 0;
                place_word_at_row_start(&mut rows, &mut current, &mut current_w, word, ww, width);
            }
        } else if current_w == 0 {
            place_word_at_row_start(&mut rows, &mut current, &mut current_w, word, ww, width);
        } else if current_w + 1 + ww <= width {
            current.push(' ');
            current.push_str(word);
            current_w += 1 + ww;
        } else {
            rows.push(std::mem::take(&mut current));
            current_w = 0;
            place_word_at_row_start(&mut rows, &mut current, &mut current_w, word, ww, width);
        }
    }

    if !current.is_empty() || rows.is_empty() {
        rows.push(current);
    }
    rows
}

fn place_word_at_row_start(
    rows: &mut Vec<String>,
    current: &mut String,
    current_w: &mut usize,
    word: &str,
    ww: usize,
    width: usize,
) {
    if ww <= width {
        current.push_str(word);
        *current_w = ww;
    } else {
        for ch in word.chars() {
            if *current_w >= width {
                rows.push(std::mem::take(current));
                *current_w = 0;
            }
            current.push(ch);
            *current_w += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // resolve_scroll_offset — pinned to bottom (auto_scroll == true)

    #[test]
    fn resolve_scroll_offset_pinned_growing_content_tracks_bottom() {
        // Fijado + contenido que crece 10 lineas: ignora `current` y devuelve
        // exactamente `total - viewport` aunque `current` estuviese muy por
        // debajo del fondo (caso del bug original con respuestas largas).
        let r = resolve_scroll_offset(true, 5, 110, 20);
        assert_eq!(r, 90);
    }

    #[test]
    fn resolve_scroll_offset_pinned_short_content_clamps_to_zero() {
        // Fijado + contenido corto (total <= viewport): saturating_sub a 0,
        // no negativos, no panic.
        let r = resolve_scroll_offset(true, 999, 5, 20);
        assert_eq!(r, 0);
    }

    // resolve_scroll_offset — manual scroll (auto_scroll == false)

    #[test]
    fn resolve_scroll_offset_manual_preserves_current_when_in_range() {
        // No fijado: devuelve `current` clamped al bottom. current=10, total=100,
        // viewport=20 -> bottom=80, current esta dentro -> 10.
        let r = resolve_scroll_offset(false, 10, 100, 20);
        assert_eq!(r, 10);
    }

    #[test]
    fn resolve_scroll_offset_manual_clamps_when_content_shrinks() {
        // No fijado + current > bottom (el contenido se ha encogido por debajo
        // del offset que el usuario dejo): clamp al nuevo bottom.
        let r = resolve_scroll_offset(false, 200, 50, 20);
        assert_eq!(r, 30);
    }

    // word_wrap_plain tests

    #[test]
    fn empty_text_returns_one_row() {
        assert_eq!(word_wrap_plain("", 80), vec![""]);
    }

    #[test]
    fn short_line_fits_in_one_row() {
        assert_eq!(word_wrap_plain("hello world", 80), vec!["hello world"]);
    }

    #[test]
    fn line_exactly_at_width_is_one_row() {
        assert_eq!(word_wrap_plain("ab cd", 5), vec!["ab cd"]);
    }

    #[test]
    fn line_one_char_over_wraps_to_two_rows() {
        assert_eq!(word_wrap_plain("ab cde", 5), vec!["ab", "cde"]);
    }

    #[test]
    fn long_line_wraps_correctly() {
        let text = "aaaa bbbb cccc dddd eeee ffff gggg hhhh iiii jjjj";
        assert_eq!(
            word_wrap_plain(text, 20),
            vec!["aaaa bbbb cccc dddd", "eeee ffff gggg hhhh", "iiii jjjj"]
        );
    }

    #[test]
    fn word_wider_than_width_is_hard_wrapped() {
        assert_eq!(word_wrap_plain("abcdefghij", 4), vec!["abcd", "efgh", "ij"]);
    }

    #[test]
    fn indented_line_preserves_leading_spaces() {
        assert_eq!(word_wrap_plain("  hello world", 80), vec!["  hello world"]);
    }

    #[test]
    fn indented_line_counts_spaces_in_width() {
        assert_eq!(word_wrap_plain("  ab cd", 6), vec!["  ab", "cd"]);
    }

    #[test]
    fn zero_width_returns_original() {
        assert_eq!(word_wrap_plain("hello world", 0), vec!["hello world"]);
    }

    // Layout height tests

    #[test]
    fn layout_fills_total_height_idle() {
        // total 24, input 1, prompt 0, no streaming
        let (h, s, p, i, st) = compute_layout_heights(24, 1, 0, false);
        assert_eq!(st, 1);
        assert_eq!(i, 1);
        assert_eq!(p, 0);
        assert_eq!(s, 0);
        assert_eq!(h, 22);
        assert_eq!(h + s + p + i + st, 24);
    }

    #[test]
    fn layout_status_always_one() {
        let (_, _, _, _, st) = compute_layout_heights(30, 2, 3, true);
        assert_eq!(st, 1);
    }

    #[test]
    fn layout_tiny_terminal() {
        // total 3, input 1, prompt 0, no streaming
        let (h, s, p, i, st) = compute_layout_heights(3, 1, 0, false);
        assert_eq!(st, 1);
        assert_eq!(i, 1);
        assert_eq!(p, 0);
        assert_eq!(s, 0);
        assert_eq!(h, 1);
        assert_eq!(h + s + p + i + st, 3);
    }

    #[test]
    fn layout_with_streaming_splits_remaining() {
        // total 30, input 2, prompt 0, streaming true
        let (h, s, p, i, st) = compute_layout_heights(30, 2, 0, true);
        assert_eq!(st, 1);
        assert_eq!(i, 2);
        assert_eq!(p, 0);
        assert!(s > 0, "streaming height should be > 0");
        assert!(h > 0, "history height should be > 0");
        assert_eq!(h + s + p + i + st, 30);
    }

    #[test]
    fn layout_sum_always_equals_total() {
        for total in 3..=60u16 {
            for input_h in 1..=4u16 {
                for prompt_h in 0..=6u16 {
                    for streaming in [false, true] {
                        let (h, s, p, i, st) =
                            compute_layout_heights(total, input_h, prompt_h, streaming);
                        let sum = h + s + p + i + st;
                        assert_eq!(
                            sum, total,
                            "total={}, input={}, prompt={}, streaming={}",
                            total, input_h, prompt_h, streaming
                        );
                        assert_eq!(st, 1);
                    }
                }
            }
        }
    }

    #[test]
    fn conversation_heights_sum_to_main_h() {
        for main_h in 0..=40u16 {
            for prompt_h in 0..=6u16 {
                for streaming in [false, true] {
                    let (h, s, p) = compute_conversation_heights(main_h, prompt_h, streaming);
                    assert_eq!(
                        h + s + p,
                        main_h,
                        "main_h={main_h} prompt={prompt_h} streaming={streaming}"
                    );
                }
            }
        }
    }

    /// Regression: a long restored history must start pinned to the last
    /// message (auto-scroll bottom), so the user never lands on the oldest row
    /// with no way to reach the newest one.
    #[test]
    fn long_restored_history_renders_the_latest_message() {
        use crate::app::{App, ChatMessage, Role};
        use crate::events::InputSource;
        use ratatui::{Terminal, backend::TestBackend};
        use seneschal_common::tools::{ConversationModeHandle, PromptBuildState};

        let mut app = App::new(
            std::sync::Arc::new(ConversationModeHandle::new(ConversationMode::Active)),
            std::sync::Arc::new(std::sync::Mutex::new(PromptBuildState::Inactive)),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        for index in 0..60 {
            app.messages.push(ChatMessage::new(
                Role::User(InputSource::Text),
                format!("mensaje {index}"),
            ));
        }

        let mut terminal = Terminal::new(TestBackend::new(80, 30)).unwrap();
        terminal.draw(|frame| render(frame, &mut app)).unwrap();

        assert!(app.total_chat_lines > app.history_area.height as usize);
        assert_eq!(
            app.scroll_offset + app.history_area.height as usize,
            app.total_chat_lines,
            "auto-scroll must pin the viewport to the newest line"
        );
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            screen.contains("mensaje 59"),
            "the newest message must be visible on the first frame"
        );
    }
}

#[cfg(test)]
mod mode_label_tests {
    use super::*;

    #[test]
    fn mic_mute_indicator_is_red_when_muted_and_gray_when_off() {
        let (muted_label, muted_color) = mic_mute_label(true);
        assert_eq!(muted_label, "MIC MUTE ON");
        assert_eq!(muted_color, Color::Red);

        let (off_label, off_color) = mic_mute_label(false);
        assert_eq!(off_label, "MIC MUTE OFF");
        assert_eq!(off_color, Color::Rgb(100, 100, 100));
    }

    #[test]
    fn every_mode_has_a_plain_language_label() {
        assert!(
            conversation_mode_label(ConversationMode::Active)
                .0
                .contains("no wake word")
        );
        assert!(
            conversation_mode_label(ConversationMode::Ambient)
                .0
                .contains("wake word")
        );
        assert!(
            conversation_mode_label(ConversationMode::AmbientLocked)
                .0
                .contains("LOCKED")
        );
        assert!(
            conversation_mode_label(ConversationMode::AmbientLocked)
                .0
                .contains("wake word")
        );
    }
}
