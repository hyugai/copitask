use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};

use crate::app::{AppMode, AppState};
use crate::commands::{autocomplete_candidate, matching_commands};

/// Renders the bottom Command input box (active in Command or ConfirmDelete mode).
pub fn render_command_box(frame: &mut Frame, area: Rect, app: &AppState) {
    let (border_style, title, content) = match &app.mode {
        AppMode::Command => {
            let mut spans = vec![Span::raw(app.command_input.as_str())];
            if let Some(spec) = autocomplete_candidate(&app.command_input) {
                let typed_len = app.command_input.trim_start().chars().count();
                let suffix: String = spec.name.chars().skip(typed_len).collect();
                if !suffix.is_empty() {
                    spans.push(Span::styled(
                        format!("{suffix} "),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
            }
            (
                Style::default().fg(Color::Yellow),
                " Command (Enter: complete/run | Tab: complete | Esc: cancel) ",
                Line::from(spans),
            )
        }
        AppMode::FuzzySearch => (
            Style::default().fg(Color::Cyan),
            " Fuzzy Search (Tab/S-Tab: move | Enter: jump | Esc: cancel) ",
            Line::from(vec![
                Span::styled(
                    "> ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(app.fuzzy_input.as_str()),
            ]),
        ),
        AppMode::ConfirmDelete { label, .. } => (
            Style::default().fg(Color::Red),
            " Confirm Delete ",
            Line::from(vec![
                Span::styled(
                    format!("Delete \"{label}\"? "),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                Span::raw("[y/N]"),
            ]),
        ),
        _ => (
            Style::default().fg(Color::DarkGray),
            " Command ",
            Line::from(Span::styled(
                "Press / to enter Command mode (/project, /event, /task, /details, /edit, /done, /del)",
                Style::default().fg(Color::DarkGray),
            )),
        ),
    };

    if matches!(app.mode, AppMode::FuzzySearch) {
        frame.render_widget(Clear, area);
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(title);
    let inner = block.inner(area);
    let paragraph = Paragraph::new(content).block(block);
    frame.render_widget(paragraph, area);

    if matches!(app.mode, AppMode::Command) && inner.width > 0 && inner.height > 0 {
        let x = inner
            .x
            .saturating_add((app.command_cursor as u16).min(inner.width.saturating_sub(1)));
        frame.set_cursor_position(Position::new(x, inner.y));
    } else if matches!(app.mode, AppMode::FuzzySearch) && inner.width > 0 && inner.height > 0 {
        let x = inner
            .x
            .saturating_add((2 + app.fuzzy_cursor as u16).min(inner.width.saturating_sub(1)));
        frame.set_cursor_position(Position::new(x, inner.y));
    }
}

/// Dims every cell currently rendered in the frame buffer (used behind fuzzy search).
pub fn dim_background(frame: &mut Frame, area: Rect) {
    let buf = frame.buffer_mut();
    let dim_area = area.intersection(*buf.area());
    for y in dim_area.top()..dim_area.bottom() {
        for x in dim_area.left()..dim_area.right() {
            let cell = &mut buf[(x, y)];
            cell.set_fg(Color::DarkGray);
            cell.set_bg(Color::Reset);
            cell.modifier.insert(Modifier::DIM);
        }
    }
}

/// Renders the live fuzzy-search results component directly above the bottom Command box.
pub fn render_fuzzy_popup(frame: &mut Frame, command_area: Rect, app: &AppState) {
    if !matches!(app.mode, AppMode::FuzzySearch) || app.fuzzy_input.is_empty() {
        return;
    }

    let matches = app.fuzzy_matches();
    let total = matches.len();
    let selected = if total == 0 {
        0
    } else {
        app.fuzzy_selected.min(total - 1)
    };
    let count_label = if total == 0 {
        "0/0".to_string()
    } else {
        format!("{}/{total}", selected + 1)
    };

    let content_rows = (total.max(1) as u16).min(10);
    let height = content_rows + 2;
    if command_area.y < height || command_area.width < 12 {
        return;
    }
    let popup_area = Rect::new(
        command_area.x,
        command_area.y - height,
        command_area.width,
        height,
    );

    frame.render_widget(Clear, popup_area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(format!(" Results ({count_label}) "));
    let inner = block.inner(popup_area);
    frame.render_widget(block, popup_area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    if matches.is_empty() {
        frame.render_widget(
            Paragraph::new(Span::styled(
                "No matching items",
                Style::default().fg(Color::DarkGray),
            )),
            inner,
        );
    } else {
        let items: Vec<ListItem> = matches
            .iter()
            .map(|m| {
                let name_style = if m.done {
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::CROSSED_OUT)
                } else {
                    Style::default().fg(Color::White)
                };
                ListItem::new(Line::from(vec![
                    Span::styled(m.name.clone(), name_style),
                    Span::raw("  "),
                    Span::styled(m.breadcrumb.clone(), Style::default().fg(Color::DarkGray)),
                ]))
            })
            .collect();
        let mut list_state = ListState::default();
        list_state.select(Some(selected));
        let list = List::new(items).highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );
        frame.render_stateful_widget(list, inner, &mut list_state);
    }
}

/// Renders an autocomplete popup directly above the bottom Command box when typing `/...`.
pub fn render_command_popup(frame: &mut Frame, command_area: Rect, app: &AppState) {
    if !matches!(app.mode, AppMode::Command) {
        return;
    }

    let matches = matching_commands(&app.command_input);
    if matches.is_empty() {
        return;
    }

    let height = (matches.len() as u16) + 2;
    if command_area.y < height {
        return;
    }
    let width = command_area.width.min(68);
    let popup_area = Rect::new(command_area.x, command_area.y - height, width, height);

    let has_suggestion = autocomplete_candidate(&app.command_input).is_some();
    let items: Vec<ListItem> = matches
        .iter()
        .enumerate()
        .map(|(idx, spec)| {
            let prefix = if has_suggestion && idx == 0 { "> " } else { "  " };
            let item_style = if has_suggestion && idx == 0 {
                Style::default().bg(Color::DarkGray)
            } else {
                Style::default()
            };
            ListItem::new(Line::from(vec![
                Span::styled(
                    prefix,
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{:<18}", spec.usage),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(spec.description, Style::default().fg(Color::Gray)),
            ]))
            .style(item_style)
        })
        .collect();

    frame.render_widget(Clear, popup_area);
    let list = List::new(items).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Yellow))
            .title(" Commands "),
    );
    frame.render_widget(list, popup_area);
}
