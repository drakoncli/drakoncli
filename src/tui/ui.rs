//! Ratatui rendering for the DRAKON TUI.
//!
//! Pure view layer over [`AppState`]: renders the header, conversation panel,
//! activity panel, multiline input editor, footer, and modal overlays without
//! touching the agent runtime or performing blocking I/O.

use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap},
};
use unicode_width::UnicodeWidthStr;

use crate::agent::ToolStatus;

use super::{
    markdown::render_markdown,
    state::{AppState, ChatItem, ConnectionStatus, DelegationStatus, NoticeLevel},
    theme,
};

/// Result of a frame render, used to clamp scroll offsets accurately.
#[derive(Debug, Clone, Copy, Default)]
pub struct RenderMetrics {
    pub max_scroll: u16,
}

/// Draw the full TUI frame.
pub fn draw(frame: &mut Frame<'_>, state: &AppState) -> RenderMetrics {
    let area = frame.area();
    frame.render_widget(Block::default().style(theme::base()), area);

    let input_height = (state.input.lines.len() as u16 + 2).clamp(3, 8);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(6),
            Constraint::Length(input_height),
            Constraint::Length(1),
        ])
        .split(area);

    draw_header(frame, chunks[0], state);
    let metrics = draw_body(frame, chunks[1], state);
    draw_input(frame, chunks[2], state);
    draw_footer(frame, chunks[3], state);

    if state.palette.open {
        draw_palette(frame, chunks[2], state);
    } else if state.autocomplete.open && !state.autocomplete.candidates.is_empty() {
        draw_autocomplete(frame, chunks[2], state);
    }

    if state.pending_approval.is_some() {
        draw_approval_modal(frame, area, state);
    } else if state.model_selector.open {
        draw_model_selector(frame, area, state);
    }

    metrics
}

fn draw_header(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let (conn_dot, conn_color) = match &state.connection {
        ConnectionStatus::Ready => ("●", theme::SUCCESS),
        ConnectionStatus::Local => ("●", theme::ACCENT),
        ConnectionStatus::Streaming => ("◐", theme::WARNING),
        ConnectionStatus::MissingKey => ("○", theme::WARNING),
        ConnectionStatus::Error(_) => ("✗", theme::ERROR),
    };

    let ws_name = state
        .workspace
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(".");
    let session_badge = format!("[{}/{}]", state.active_session + 1, state.sessions.len());

    let line = Line::from(vec![
        Span::styled(
            " DRAKON ",
            Style::default()
                .bg(theme::ACCENT)
                .fg(theme::BG)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            format!("{}/{}", state.provider, state.model),
            Style::default()
                .fg(theme::TEXT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  ·  ", theme::muted()),
        Span::styled(format!("{conn_dot} "), Style::default().fg(conn_color)),
        Span::styled(state.connection.label(), Style::default().fg(conn_color)),
        Span::styled("  ·  ", theme::muted()),
        Span::styled(ws_name, theme::muted()),
        Span::styled("  ·  ", theme::muted()),
        Span::styled(
            format!(
                "{} {}",
                session_badge,
                match state.approval_mode {
                    crate::config::ApprovalMode::Auto => "auto",
                    crate::config::ApprovalMode::OnRequest => "on-request",
                    crate::config::ApprovalMode::Strict => "strict",
                }
            ),
            theme::muted(),
        ),
    ]);

    let block = Block::default()
        .borders(Borders::BOTTOM)
        .border_style(theme::border())
        .style(theme::base());
    let widget = Paragraph::new(line).block(block);
    frame.render_widget(widget, area);
}

fn draw_body(frame: &mut Frame<'_>, area: Rect, state: &AppState) -> RenderMetrics {
    let show_side = state.show_activity && area.width >= 90;
    if show_side {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(72), Constraint::Percentage(28)])
            .split(area);
        let metrics = draw_conversation(frame, cols[0], state);
        draw_activity(frame, cols[1], state);
        metrics
    } else {
        draw_conversation(frame, area, state)
    }
}

fn draw_conversation(frame: &mut Frame<'_>, area: Rect, state: &AppState) -> RenderMetrics {
    let block = Block::default().borders(Borders::NONE).style(theme::base());
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 4 || inner.height == 0 {
        return RenderMetrics::default();
    }

    let mut lines: Vec<Line<'static>> = Vec::new();
    let session = state.session();

    if session.items.is_empty() {
        lines.extend(welcome_lines(state));
    } else {
        for item in &session.items {
            match item {
                ChatItem::User { text } => {
                    for (idx, line) in text.lines().enumerate() {
                        let prefix = if idx == 0 { "› " } else { "  " };
                        lines.push(Line::from(vec![
                            Span::styled(prefix, theme::accent_bold()),
                            Span::styled(
                                line.to_string(),
                                Style::default()
                                    .fg(theme::TEXT)
                                    .add_modifier(Modifier::BOLD),
                            ),
                        ]));
                    }
                    lines.push(Line::default());
                }
                ChatItem::Assistant { text, streaming } => {
                    let mut rendered = render_markdown(text);
                    if *streaming {
                        if let Some(last) = rendered.last_mut() {
                            last.spans.push(Span::styled("▌", theme::accent()));
                        } else {
                            rendered.push(Line::from(Span::styled("▌", theme::accent())));
                        }
                    }
                    lines.extend(rendered);
                    lines.push(Line::default());
                }
                ChatItem::ToolCall {
                    tool,
                    args_summary,
                    status,
                    output_preview,
                    duration_ms,
                    ..
                } => {
                    let (icon, color) = tool_badge(*status);
                    let mut header = vec![
                        Span::styled(format!("  {icon} "), Style::default().fg(color)),
                        Span::styled(
                            tool.clone(),
                            Style::default().fg(color).add_modifier(Modifier::BOLD),
                        ),
                    ];
                    if !args_summary.is_empty() {
                        header.push(Span::styled(format!(" {args_summary}"), theme::muted()));
                    }
                    if let Some(ms) = duration_ms {
                        header.push(Span::styled(format!(" ({ms}ms)"), theme::muted()));
                    }
                    lines.push(Line::from(header));

                    if let Some(preview) = output_preview {
                        for out_line in preview.lines() {
                            lines.push(Line::from(vec![
                                Span::styled("    │ ", Style::default().fg(theme::DIM)),
                                Span::styled(out_line.to_string(), theme::muted()),
                            ]));
                        }
                    }
                    lines.push(Line::default());
                }
                ChatItem::Notice { level, text } => {
                    let (prefix, color) = match level {
                        NoticeLevel::Info => ("  ℹ ", theme::CYAN),
                        NoticeLevel::Warning => ("  ⚠ ", theme::WARNING),
                        NoticeLevel::Error => ("  ✗ ", theme::ERROR),
                    };
                    lines.push(Line::from(vec![
                        Span::styled(prefix, Style::default().fg(color)),
                        Span::styled(text.clone(), Style::default().fg(color)),
                    ]));
                    lines.push(Line::default());
                }
            }
        }
    }

    let padded = Rect {
        x: inner.x + 1,
        y: inner.y,
        width: inner.width.saturating_sub(2),
        height: inner.height,
    };

    // Estimate wrapped line count for smooth auto-scroll.
    let wrap_width = padded.width.max(1) as usize;
    let total_rows: usize = lines
        .iter()
        .map(|l| {
            let w = l.width();
            if w == 0 { 1 } else { w.div_ceil(wrap_width) }
        })
        .sum();
    let max_scroll = total_rows.saturating_sub(padded.height as usize) as u16;
    let scroll_y = if state.auto_scroll {
        max_scroll
    } else {
        state.scroll_offset.min(max_scroll)
    };

    let paragraph = Paragraph::new(lines)
        .wrap(Wrap { trim: false })
        .scroll((scroll_y, 0))
        .style(theme::base());
    frame.render_widget(paragraph, padded);

    RenderMetrics { max_scroll }
}

fn welcome_lines(state: &AppState) -> Vec<Line<'static>> {
    vec![
        Line::default(),
        Line::from(vec![
            Span::styled("  DRAKON ", theme::accent_bold()),
            Span::styled("terminal coding agent", theme::muted()),
        ]),
        Line::default(),
        Line::from(vec![
            Span::styled("  Workspace  ", theme::muted()),
            Span::styled(
                state.workspace.display().to_string(),
                Style::default().fg(theme::TEXT),
            ),
        ]),
        Line::from(vec![
            Span::styled("  Model      ", theme::muted()),
            Span::styled(
                format!("{}/{}", state.provider, state.model),
                Style::default().fg(theme::TEXT),
            ),
        ]),
        Line::default(),
        Line::from(Span::styled(
            "  Type a task and press Enter, or press / for the command palette.",
            theme::muted(),
        )),
    ]
}

fn draw_activity(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let block = Block::default()
        .title(Span::styled(" Activity ", theme::accent_bold()))
        .borders(Borders::LEFT)
        .border_style(theme::border())
        .style(theme::base());
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width < 6 || inner.height < 3 {
        return;
    }

    let padded = Rect {
        x: inner.x + 1,
        y: inner.y,
        width: inner.width.saturating_sub(2),
        height: inner.height,
    };

    let mut lines: Vec<Line<'static>> = Vec::new();
    let elapsed = state
        .activity
        .started_at
        .filter(|_| state.activity.is_running)
        .map(|t| format!(" {}s", t.elapsed().as_secs()))
        .unwrap_or_default();
    let status_color = if state.activity.cancelling {
        theme::WARNING
    } else if state.activity.is_running {
        theme::ACCENT
    } else {
        theme::MUTED
    };

    lines.push(Line::from(vec![
        Span::styled("Agent    ", theme::muted()),
        Span::styled(
            state.activity.current_agent.clone(),
            Style::default()
                .fg(theme::TEXT)
                .add_modifier(Modifier::BOLD),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Status   ", theme::muted()),
        Span::styled(
            format!("{}{elapsed}", state.activity.status_line),
            Style::default().fg(status_color),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Steps    ", theme::muted()),
        Span::styled(
            format!("{}", state.session().steps),
            Style::default().fg(theme::TEXT),
        ),
    ]));

    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "Delegated Tasks",
        Style::default()
            .fg(theme::CYAN)
            .add_modifier(Modifier::BOLD),
    )));
    if state.activity.delegations.is_empty() {
        lines.push(Line::from(Span::styled("  none", theme::muted())));
    } else {
        for d in state.activity.delegations.iter().rev().take(6) {
            let (icon, color) = match d.status {
                DelegationStatus::Running => ("◐", theme::WARNING),
                DelegationStatus::Completed => ("✓", theme::SUCCESS),
                DelegationStatus::Failed => ("✗", theme::ERROR),
            };
            let task_short: String = d.task.chars().take(24).collect();
            lines.push(Line::from(vec![
                Span::styled(format!("  {icon} "), Style::default().fg(color)),
                Span::styled(
                    format!("{}: ", d.role),
                    Style::default()
                        .fg(theme::TEXT)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(task_short, theme::muted()),
            ]));
        }
    }

    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "Recent Tools",
        Style::default()
            .fg(theme::CYAN)
            .add_modifier(Modifier::BOLD),
    )));
    if state.activity.recent_tools.is_empty() {
        lines.push(Line::from(Span::styled("  none", theme::muted())));
    } else {
        for t in state.activity.recent_tools.iter().rev().take(8) {
            let (icon, color) = tool_badge(t.status);
            let dur = t
                .duration_ms
                .map(|ms| format!(" {ms}ms"))
                .unwrap_or_default();
            lines.push(Line::from(vec![
                Span::styled(format!("  {icon} "), Style::default().fg(color)),
                Span::styled(t.tool.clone(), Style::default().fg(theme::TEXT)),
                Span::styled(dur, theme::muted()),
            ]));
        }
    }

    let widget = Paragraph::new(lines)
        .wrap(Wrap { trim: true })
        .style(theme::base());
    frame.render_widget(widget, padded);
}

fn draw_input(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let border_style = if state.activity.is_running {
        Style::default().fg(theme::WARNING)
    } else {
        theme::border_active()
    };
    let title = if state.activity.is_running {
        " Prompt (running · Ctrl+C to cancel) "
    } else {
        " Prompt "
    };

    let block = Block::default()
        .title(Span::styled(title, border_style))
        .borders(Borders::ALL)
        .border_style(border_style)
        .style(theme::surface());
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines: Vec<Line<'static>> = state
        .input
        .lines
        .iter()
        .enumerate()
        .map(|(idx, line)| {
            let prefix = if idx == 0 { "› " } else { "  " };
            Line::from(vec![
                Span::styled(prefix, theme::accent_bold()),
                Span::styled(line.clone(), Style::default().fg(theme::TEXT)),
            ])
        })
        .collect();

    let paragraph = Paragraph::new(lines).style(theme::surface());
    frame.render_widget(paragraph, inner);

    if state.pending_approval.is_none()
        && !state.model_selector.open
        && inner.width > 2
        && inner.height > 0
    {
        let row = state.input.cursor_row as u16;
        let line = &state.input.lines[state.input.cursor_row];
        let before_cursor: String = line.chars().take(state.input.cursor_col).collect();
        let col_width = before_cursor.width() as u16;
        let cx = (inner.x + 2 + col_width).min(inner.x + inner.width.saturating_sub(1));
        let cy = (inner.y + row).min(inner.y + inner.height.saturating_sub(1));
        frame.set_cursor_position((cx, cy));
    }
}

fn draw_footer(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let session = state.session();
    let hints = if state.pending_approval.is_some() {
        "y/Enter allow · n/Esc deny"
    } else if state.model_selector.open {
        "↑↓ select · type to filter · Enter switch · Esc cancel"
    } else if state.palette.open {
        "↑↓ select · Enter run · Tab complete · Esc close"
    } else if state.activity.is_running {
        "Ctrl+C cancel · PgUp/PgDn scroll · Ctrl+B activity"
    } else {
        "Enter send · Shift+Enter newline · Tab complete · / palette · Ctrl+C quit"
    };

    let stats = format!(
        "msgs:{} tools:{} steps:{}",
        session.items.len(),
        session.tool_calls,
        session.steps
    );
    let pad = area
        .width
        .saturating_sub(hints.len() as u16 + stats.len() as u16 + 2) as usize;

    let line = Line::from(vec![
        Span::styled(format!(" {hints}"), theme::muted()),
        Span::raw(" ".repeat(pad)),
        Span::styled(format!("{stats} "), theme::muted()),
    ]);
    frame.render_widget(Paragraph::new(line).style(theme::base()), area);
}

fn draw_palette(frame: &mut Frame<'_>, input_area: Rect, state: &AppState) {
    let items = state.palette.filtered();
    let height = (items.len() as u16 + 2).clamp(3, 12);
    let width = input_area.width.min(68);
    let popup = Rect {
        x: input_area.x + 1,
        y: input_area.y.saturating_sub(height),
        width,
        height,
    };

    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(Span::styled(
            format!(" Command Palette ({}) ", state.palette.filter),
            theme::accent_bold(),
        ))
        .borders(Borders::ALL)
        .border_style(theme::border_active())
        .style(theme::surface());

    let list_items: Vec<ListItem<'static>> = if items.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "  no matching command",
            theme::muted(),
        )))]
    } else {
        items
            .iter()
            .enumerate()
            .map(|(idx, cmd)| {
                let selected = idx == state.palette.selected;
                let row_style = if selected {
                    Style::default().bg(theme::SELECTION)
                } else {
                    theme::surface()
                };
                ListItem::new(Line::from(vec![
                    Span::styled(
                        format!(" {:<12} ", cmd.name),
                        if selected {
                            theme::accent_bold()
                        } else {
                            Style::default().fg(theme::CYAN)
                        },
                    ),
                    Span::styled(cmd.description, theme::muted()),
                ]))
                .style(row_style)
            })
            .collect()
    };

    frame.render_widget(List::new(list_items).block(block), popup);
}

fn draw_autocomplete(frame: &mut Frame<'_>, input_area: Rect, state: &AppState) {
    let height = (state.autocomplete.candidates.len() as u16 + 2).clamp(3, 8);
    let width = input_area.width.min(52);
    let popup = Rect {
        x: input_area.x + 1,
        y: input_area.y.saturating_sub(height),
        width,
        height,
    };

    frame.render_widget(Clear, popup);
    let block = Block::default()
        .title(Span::styled(" Autocomplete ", theme::accent_bold()))
        .borders(Borders::ALL)
        .border_style(theme::border_active())
        .style(theme::surface());

    let items: Vec<ListItem<'static>> = state
        .autocomplete
        .candidates
        .iter()
        .enumerate()
        .map(|(idx, cand)| {
            let selected = idx == state.autocomplete.selected;
            let style = if selected {
                Style::default().bg(theme::SELECTION).fg(theme::ACCENT)
            } else {
                theme::surface()
            };
            ListItem::new(Line::from(format!(" {cand}"))).style(style)
        })
        .collect();

    frame.render_widget(List::new(items).block(block), popup);
}

fn draw_approval_modal(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let Some(prompt) = &state.pending_approval else {
        return;
    };
    let req = &prompt.request;
    let width = area.width.clamp(32, 68);
    let height = 9u16.min(area.height.saturating_sub(2));
    let modal = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    frame.render_widget(Clear, modal);
    let risk_color = match req.risk {
        crate::security::RiskLevel::Low => theme::SUCCESS,
        crate::security::RiskLevel::Medium => theme::WARNING,
        crate::security::RiskLevel::High => theme::ERROR,
    };

    let block = Block::default()
        .title(Span::styled(
            " Approval Required ",
            Style::default()
                .fg(theme::WARNING)
                .add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(theme::WARNING))
        .style(theme::surface());

    let lines = vec![
        Line::from(vec![
            Span::styled("Capability: ", theme::muted()),
            Span::styled(req.capability.as_str(), Style::default().fg(theme::TEXT)),
            Span::styled("   Risk: ", theme::muted()),
            Span::styled(
                req.risk.as_str(),
                Style::default().fg(risk_color).add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("Action:     ", theme::muted()),
            Span::styled(req.action.clone(), Style::default().fg(theme::TEXT)),
        ]),
        Line::from(vec![
            Span::styled("Detail:     ", theme::muted()),
            Span::styled(req.detail.clone(), theme::accent()),
        ]),
        Line::default(),
        Line::from(vec![
            Span::styled(
                "[y/Enter]",
                Style::default()
                    .fg(theme::SUCCESS)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Allow   ", theme::muted()),
            Span::styled(
                "[n/Esc]",
                Style::default()
                    .fg(theme::ERROR)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" Deny", theme::muted()),
        ]),
    ];

    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(block),
        modal,
    );
}

fn draw_model_selector(frame: &mut Frame<'_>, area: Rect, state: &AppState) {
    let entries = state.model_selector.filtered();
    let width = area.width.saturating_sub(4).clamp(36, 78);
    let max_rows = area.height.saturating_sub(8).clamp(4, 14) as usize;
    let list_rows = entries.len().clamp(1, max_rows) as u16;
    let height = (list_rows + 5).min(area.height.saturating_sub(2));
    let modal = Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    };

    frame.render_widget(Clear, modal);
    let block = Block::default()
        .title(Span::styled(" Select Model ", theme::accent_bold()))
        .borders(Borders::ALL)
        .border_style(theme::border_active())
        .style(theme::surface());
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.height < 3 || inner.width < 10 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let filter_display = if state.model_selector.filter.is_empty() {
        Span::styled("type to filter...", theme::muted())
    } else {
        Span::styled(
            state.model_selector.filter.clone(),
            Style::default().fg(theme::TEXT),
        )
    };
    let header = vec![
        Line::from(vec![
            Span::styled(" Active: ", theme::muted()),
            Span::styled(
                format!("{}/{}", state.provider, state.model),
                theme::accent_bold(),
            ),
        ]),
        Line::from(vec![
            Span::styled(" Filter: ", theme::muted()),
            filter_display,
        ]),
    ];
    frame.render_widget(Paragraph::new(header).style(theme::surface()), chunks[0]);

    let items: Vec<ListItem<'static>> = if entries.is_empty() {
        vec![ListItem::new(Line::from(Span::styled(
            "  no matching models",
            theme::muted(),
        )))]
    } else {
        let visible_cap = chunks[1].height as usize;
        let offset = state
            .model_selector
            .selected
            .saturating_sub(visible_cap.saturating_sub(1));
        entries
            .iter()
            .enumerate()
            .skip(offset)
            .take(visible_cap)
            .map(|(idx, entry)| {
                let is_selected = idx == state.model_selector.selected;
                let is_active = entry.provider == state.provider && entry.model_id == state.model;
                let row_style = if is_selected {
                    Style::default().bg(theme::SELECTION)
                } else {
                    theme::surface()
                };
                let active_mark = if is_active { "● " } else { "  " };
                let avail_color = if entry.available {
                    theme::SUCCESS
                } else {
                    theme::WARNING
                };
                ListItem::new(Line::from(vec![
                    Span::styled(active_mark, theme::accent_bold()),
                    Span::styled(
                        format!("{:<11} ", entry.provider),
                        Style::default().fg(theme::CYAN),
                    ),
                    Span::styled(
                        format!("{:<28} ", entry.display_name),
                        if is_selected {
                            Style::default()
                                .fg(theme::TEXT)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default().fg(theme::TEXT)
                        },
                    ),
                    Span::styled(
                        format!("[{}]", entry.status_label),
                        Style::default().fg(avail_color),
                    ),
                ]))
                .style(row_style)
            })
            .collect()
    };
    frame.render_widget(List::new(items).style(theme::surface()), chunks[1]);

    let footer = Line::from(vec![
        Span::styled(" Enter", theme::accent_bold()),
        Span::styled(" select  ", theme::muted()),
        Span::styled("Esc", theme::accent_bold()),
        Span::styled(" cancel", theme::muted()),
    ]);
    frame.render_widget(Paragraph::new(footer).style(theme::surface()), chunks[2]);
}

fn tool_badge(status: ToolStatus) -> (&'static str, ratatui::style::Color) {
    match status {
        ToolStatus::Requested => ("○", theme::MUTED),
        ToolStatus::Running => ("◐", theme::WARNING),
        ToolStatus::Completed => ("✓", theme::SUCCESS),
        ToolStatus::Failed => ("✗", theme::ERROR),
        ToolStatus::Denied => ("⊘", theme::ERROR),
        ToolStatus::Cancelled => ("⊘", theme::WARNING),
    }
}
