use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};

use crate::app::{AppMode, AppState, CommandInputMode, PanelMode};
use crate::commands::{autocomplete_candidate, matching_commands};
use crate::sync::SyncStatus;

pub(crate) fn mode_badge(mode: &AppMode, command_mode: CommandInputMode) -> (&'static str, Color) {
    match mode {
        AppMode::Normal => (" NORMAL ", Color::Cyan),
        AppMode::Visual { .. } => (" VISUAL ", Color::Magenta),
        AppMode::Details => (" DETAILS ", Color::Cyan),
        AppMode::Command => match command_mode {
            CommandInputMode::Insert => (" COMMAND (I) ", Color::Yellow),
            CommandInputMode::Normal => (" COMMAND (N) ", Color::Cyan),
        },
        AppMode::FuzzySearch => (" FUZZY ", Color::Cyan),
        AppMode::Edit => (" EDIT ", Color::Magenta),
        AppMode::ConfirmDelete { .. } => (" DELETE ", Color::Red),
        AppMode::ConfirmPaste { .. } => (" PASTE ", Color::Cyan),
    }
}

pub(crate) fn sync_badge_span(status: &SyncStatus) -> Span<'static> {
    match status {
        SyncStatus::Synced => Span::styled("[GDrive]", Style::default().fg(Color::Green)),
        SyncStatus::Partial(_) => Span::styled("[Partial]", Style::default().fg(Color::Yellow)),
        SyncStatus::Syncing => Span::styled("[Syncing]", Style::default().fg(Color::Yellow)),
        SyncStatus::Offline(_) => Span::styled("[Offline]", Style::default().fg(Color::Red)),
        SyncStatus::LocalOnly => Span::styled("[Local]", Style::default().fg(Color::DarkGray)),
    }
}

/// Renders the bottom Command/FuzzySearch/ConfirmDelete input & status/hints box.
/// Mode and sync badges sit on the top bar so the workspace and bottom borders stay uncluttered.
pub fn render_command_box(frame: &mut Frame, area: Rect, app: &AppState) {
    let (border_style, left_title, right_hint, content) = match &app.mode {
        AppMode::Command => {
            let mut spans = vec![Span::raw(app.command_input.as_str())];
            if app.command_mode == CommandInputMode::Insert {
                if let Some((_, leaf_prefix, matches)) = app.active_path_completion() {
                    if let Some(name) =
                        matches.get(app.project_dest_selected.min(matches.len().saturating_sub(1)))
                    {
                        let suffix = if leaf_prefix.is_empty() {
                            format!("{name}/")
                        } else if name
                            .to_lowercase()
                            .starts_with(&leaf_prefix.to_lowercase())
                        {
                            let rest: String =
                                name.chars().skip(leaf_prefix.chars().count()).collect();
                            format!("{rest}/")
                        } else {
                            String::new()
                        };
                        if !suffix.is_empty() {
                            spans.push(Span::styled(
                                suffix,
                                Style::default().fg(Color::DarkGray),
                            ));
                        }
                    }
                } else {
                    let matches = matching_commands(&app.command_input);
                    if autocomplete_candidate(&app.command_input).is_some()
                        && let Some(spec) =
                            matches.get(app.command_selected.min(matches.len().saturating_sub(1)))
                    {
                        let typed_len = app.command_input.trim_start().chars().count();
                        let suffix: String = spec.name.chars().skip(typed_len).collect();
                        if !suffix.is_empty() {
                            spans.push(Span::styled(
                                format!("{suffix} "),
                                Style::default().fg(Color::DarkGray),
                            ));
                        }
                    }
                }
            }
            let (border_color, label, right_hint) = match app.command_mode {
                CommandInputMode::Insert => (
                    Color::Yellow,
                    " INSERT ",
                    " Enter: run | Tab: complete | Esc: normal | Esc Esc: cancel ",
                ),
                CommandInputMode::Normal => (
                    Color::Cyan,
                    " NORMAL ",
                    " i/a/I/A: insert | h/l/w/b/e/f/t: move | d/c/x/s/u: edit | Enter: run | Esc Esc: cancel ",
                ),
            };
            (
                Style::default().fg(border_color),
                Some(label),
                Some(right_hint),
                Line::from(spans),
            )
        }
        AppMode::FuzzySearch => (
            Style::default().fg(Color::Cyan),
            Some(" Fuzzy Search "),
            Some(" Tab/S-Tab: move | Enter: jump | Esc: cancel "),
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
            Some(" Confirm Delete "),
            Some(" y: confirm | Enter/n/Esc: cancel "),
            Line::from(vec![
                Span::styled(
                    format!("Delete \"{label}\"? "),
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                Span::raw("[y/N]"),
            ]),
        ),
        AppMode::ConfirmPaste { target_name, .. } => (
            Style::default().fg(Color::Cyan),
            Some(" Paste Task "),
            Some(" s: same level | n: nested | Esc: cancel "),
            Line::from(vec![
                Span::styled(
                    format!("Paste into \"{target_name}\": "),
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw("[s] same-level  [n] nested"),
            ]),
        ),
        _ => {
            let line = if let Some((msg, is_error)) = &app.status_message {
                let style = if *is_error {
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Green)
                };
                Line::from(Span::styled(msg.as_str(), style))
            } else if let SyncStatus::Partial(reason) = &app.sync_status {
                Line::from(Span::styled(
                    reason.as_str(),
                    Style::default().fg(Color::Yellow),
                ))
            } else {
                let hints = match app.mode {
                    AppMode::Normal if app.panel_mode == PanelMode::Details => {
                        "j/k: move  h/l: fold  v: visual  Ctrl+d/u: scroll  Tab: right pane  Esc: close  /: cmd"
                    }
                    AppMode::Normal => {
                        "j/k: move  h/l: fold  v: visual  yy/dd/p: copy/del/paste  ff: fuzzy  /: cmd  q: quit"
                    }
                    AppMode::Visual { .. } => {
                        "j/k: select  y: copy  d: delete  p: paste  o: swap  Esc: cancel"
                    }
                    AppMode::Details => {
                        "j/k: scroll  Ctrl+d/u: page  y: yank  Tab/h: left pane  /: cmd  Esc/q: close"
                    }
                    AppMode::Edit => {
                        "Embedded $EDITOR active (exit editor e.g. :wq / :q to return)"
                    }
                    _ => "",
                };
                Line::from(Span::styled(hints, Style::default().fg(Color::DarkGray)))
            };
            (Style::default().fg(Color::DarkGray), None, None, line)
        }
    };

    if matches!(app.mode, AppMode::FuzzySearch) {
        frame.render_widget(Clear, area);
    }
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style);
    let left_w = left_title.map(|t| t.len()).unwrap_or(0);
    if let Some(title) = left_title {
        block = block.title_top(Line::from(title));
    }
    if let Some(hint) = right_hint {
        let right_title = Line::from(Span::styled(hint, Style::default().fg(Color::DarkGray)))
            .right_aligned();
        if left_w + right_title.width() + 4 <= area.width as usize {
            block = block.title_top(right_title);
        }
    }
    let inner = block.inner(area);
    let mut scroll_x = 0u16;
    let mut cursor_display_w = 0u16;
    if matches!(app.mode, AppMode::Command) && inner.width > 0 && inner.height > 0 {
        let byte_pos = app
            .command_input
            .char_indices()
            .nth(app.command_cursor)
            .map(|(i, _)| i)
            .unwrap_or(app.command_input.len());
        cursor_display_w = Span::raw(&app.command_input[..byte_pos]).width() as u16;
        if cursor_display_w >= inner.width {
            scroll_x = cursor_display_w - inner.width + 1;
        }
    }
    let paragraph = Paragraph::new(content).block(block).scroll((0, scroll_x));
    frame.render_widget(paragraph, area);

    if matches!(app.mode, AppMode::Command) && inner.width > 0 && inner.height > 0 {
        let x = inner
            .x
            .saturating_add(cursor_display_w.saturating_sub(scroll_x).min(inner.width.saturating_sub(1)));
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
            .enumerate()
            .map(|(idx, m)| {
                let is_sel = idx == selected;
                let mut name_style = if is_sel {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else if m.done {
                    Style::default().fg(Color::DarkGray)
                } else {
                    Style::default().fg(Color::White)
                };
                if m.done {
                    name_style = name_style.add_modifier(Modifier::CROSSED_OUT);
                }
                let breadcrumb_style = if is_sel {
                    Style::default().fg(Color::Gray)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                ListItem::new(Line::from(vec![
                    Span::styled(m.name.clone(), name_style),
                    Span::raw("  "),
                    Span::styled(m.breadcrumb.clone(), breadcrumb_style),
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

/// Renders an autocomplete popup directly above the bottom Command box when typing `/...`
/// or a single-level destination picker when typing `/project <path>` or `/task <path>`.
pub fn render_command_popup(frame: &mut Frame, command_area: Rect, app: &AppState) {
    if !matches!(app.mode, AppMode::Command) || app.command_mode != CommandInputMode::Insert {
        return;
    }

    if app.is_path_command_input() {
        let Some((_, _, matches)) = app.active_path_completion() else {
            return;
        };
        let selected = app.project_dest_selected.min(matches.len().saturating_sub(1));
        let content_rows = (matches.len().max(1) as u16).min(10);
        let height = content_rows + 2;
        if command_area.y < height {
            return;
        }
        let max_label = matches
            .iter()
            .map(|name| name.chars().count() + 1)
            .max()
            .unwrap_or(0);
        let width = ((max_label + 4) as u16)
            .max(15)
            .min(command_area.width.min(68));
        let popup_area = Rect::new(command_area.x, command_area.y - height, width, height);

        let items: Vec<ListItem> = matches
            .iter()
            .enumerate()
            .map(|(idx, name)| {
                let is_sel = idx == selected;
                let style = if is_sel {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Gray)
                };
                ListItem::new(Line::from(Span::styled(format!(" {name}/ "), style)))
            })
            .collect();

        frame.render_widget(Clear, popup_area);
        let mut list_state = ListState::default();
        list_state.select(Some(selected));
        let list = List::new(items)
            .highlight_style(Style::default().bg(Color::DarkGray))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(" Destination "),
            );
        frame.render_stateful_widget(list, popup_area, &mut list_state);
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
    let max_name = matches
        .iter()
        .map(|s| s.name.chars().count())
        .max()
        .unwrap_or(0);
    let width = ((max_name + 4) as u16)
        .max(12)
        .min(command_area.width.min(40));
    let popup_area = Rect::new(command_area.x, command_area.y - height, width, height);

    let trimmed = app.command_input.trim_start();
    let has_suggestion = autocomplete_candidate(&app.command_input).is_some()
        || (trimmed == "/" && app.command_selected > 0);
    let selected = app.command_selected.min(matches.len().saturating_sub(1));
    let items: Vec<ListItem> = matches
        .iter()
        .enumerate()
        .map(|(idx, spec)| {
            let is_sel = has_suggestion && idx == selected;
            let style = if is_sel {
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            let item_style = if is_sel {
                Style::default().bg(Color::DarkGray)
            } else {
                Style::default()
            };
            ListItem::new(Line::from(Span::styled(format!(" {} ", spec.name), style)))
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
