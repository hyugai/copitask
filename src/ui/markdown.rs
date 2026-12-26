use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::app::{AppMode, AppState, PanelMode};
use crate::model::{SectionKind, TreeNodeId};
use crate::storage::parse_frontmatter;

/// Renders the right-hand Markdown metadata panel (`/details` read-only or embedded `$EDITOR`).
pub fn render_markdown_panel(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let border_style = match app.mode {
        AppMode::Edit => Style::default().fg(Color::Magenta),
        AppMode::Details => Style::default().fg(Color::Cyan),
        _ => Style::default().fg(Color::DarkGray),
    };

    match app.panel_mode {
        PanelMode::Hidden => {}
        PanelMode::Details => render_details(frame, area, app, border_style),
        PanelMode::EmbeddedEditor => render_embedded_editor(frame, area, app, border_style),
    }
}

fn render_embedded_editor(frame: &mut Frame, area: Rect, app: &mut AppState, border_style: Style) {
    let (entity_name, program) = app
        .embedded_editor
        .as_ref()
        .map(|ed| {
            let name = app
                .entity_details(&ed.entity)
                .map(|(n, _)| n.to_string())
                .unwrap_or_else(|| "Markdown".to_string());
            (name, ed.program.clone())
        })
        .unwrap_or_else(|| ("Markdown".to_string(), "vim".to_string()));
    let title = format!(" {entity_name} [{program}] ");

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let Some(editor) = app.embedded_editor.as_mut() else {
        return;
    };
    editor.resize(inner.height, inner.width);

    if let Some((cursor_row, cursor_col, hide_cursor)) = editor.with_screen(|screen| {
        render_vt_screen(frame.buffer_mut(), inner, screen);
        let (r, c) = screen.cursor_position();
        (r, c, screen.hide_cursor())
    }) && !hide_cursor
        && matches!(app.mode, AppMode::Edit)
    {
        let x = inner
            .x
            .saturating_add(cursor_col.min(inner.width.saturating_sub(1)));
        let y = inner
            .y
            .saturating_add(cursor_row.min(inner.height.saturating_sub(1)));
        frame.set_cursor_position(Position::new(x, y));
    }
}

fn vt_color_to_ratatui(color: vt100::Color) -> Color {
    match color {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

pub fn render_vt_screen(buf: &mut ratatui::buffer::Buffer, area: Rect, screen: &vt100::Screen) {
    let (s_rows, s_cols) = screen.size();
    let max_rows = area.height.min(s_rows);
    let max_cols = area.width.min(s_cols);

    for row in 0..max_rows {
        for col in 0..max_cols {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            let buf_cell = &mut buf[(area.x + col, area.y + row)];
            if cell.is_wide_continuation() {
                buf_cell.set_symbol(" ");
                buf_cell.set_skip(true);
                continue;
            }
            let contents = cell.contents();
            if contents.is_empty() {
                buf_cell.set_symbol(" ");
            } else {
                buf_cell.set_symbol(&contents);
            }

            let mut fg = vt_color_to_ratatui(cell.fgcolor());
            let mut bg = vt_color_to_ratatui(cell.bgcolor());
            if cell.inverse() {
                std::mem::swap(&mut fg, &mut bg);
                if fg == Color::Reset {
                    fg = Color::Black;
                }
                if bg == Color::Reset {
                    bg = Color::White;
                }
            }
            let mut style = Style::default().fg(fg).bg(bg);
            if cell.bold() {
                style = style.add_modifier(Modifier::BOLD);
            }
            if cell.italic() {
                style = style.add_modifier(Modifier::ITALIC);
            }
            if cell.underline() {
                style = style.add_modifier(Modifier::UNDERLINED);
            }
            buf_cell.set_style(style);
        }
    }
}

fn render_details(frame: &mut Frame, area: Rect, app: &mut AppState, border_style: Style) {
    let Some(row) = app.selected_row() else {
        let empty = Paragraph::new("No items yet. Press / and run /project or /event.")
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(border_style)
                    .title(" Details [READ-ONLY] "),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(empty, area);
        return;
    };

    let (title, text) = match &row.id {
        TreeNodeId::Section(kind) => (
            format!(" {} [READ-ONLY] ", kind.label()),
            section_summary_text(*kind, app),
        ),
        TreeNodeId::InTodays(entity)
        | TreeNodeId::InOngoing(entity)
        | TreeNodeId::InOverdue(entity)
        | TreeNodeId::InMissingDate(entity)
        | TreeNodeId::Entity(entity) => {
            if let Some((name, _)) = app.entity_details(entity)
                && let Some(raw) = app.entity_markdown(entity)
            {
                (
                    format!(" {name} [READ-ONLY] "),
                    render_markdown_document(name, &raw),
                )
            } else {
                (
                    " Details [READ-ONLY] ".to_string(),
                    Text::from("Unable to load entity details."),
                )
            }
        }
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(title);
    let inner = block.inner(area);
    let line_count: usize = if inner.width == 0 {
        text.lines.len()
    } else {
        let w = inner.width as usize;
        text.lines
            .iter()
            .map(|l| l.width().div_ceil(w).max(1))
            .sum()
    };
    let max_scroll = line_count.saturating_sub(inner.height as usize) as u16;
    app.details_scroll = app.details_scroll.min(max_scroll);

    let paragraph = Paragraph::new(text)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((app.details_scroll, 0));

    frame.render_widget(paragraph, area);
}

pub fn section_summary_text(kind: SectionKind, app: &AppState) -> Text<'static> {
    let mut lines = Vec::new();
    match kind {
        SectionKind::Todays => {
            lines.push(Line::from(Span::styled(
                format!("# Today ({})", app.today),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(
                "Lists events occurring today and tasks whose due date matches today.",
            ));
            lines.push(Line::from(
                "Move with j/k to inspect, or press / then run /done, /edit, or /del on any item.",
            ));
        }
        SectionKind::Ongoing => {
            lines.push(Line::from(Span::styled(
                "# Ongoing",
                Style::default()
                    .fg(Color::Blue)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(format!(
                "Total ongoing items: {}",
                app.collect_ongoing_tasks().len()
            )));
            lines.push(Line::from(
                "Lists undone tasks marked ongoing: true and events currently in progress (start <= now <= end).",
            ));
            lines.push(Line::from(
                "Creating projects, events, or tasks is disabled in this section; use /ongoing, /done, /edit, or /del on any item.",
            ));
        }
        SectionKind::Overdue => {
            lines.push(Line::from(Span::styled(
                "# Overdue",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(format!(
                "Total overdue tasks: {}",
                app.collect_overdue_tasks().len()
            )));
            lines.push(Line::from(
                "Lists undone tasks, subtasks, and events whose date is before today.",
            ));
            lines.push(Line::from(
                "Creating projects, events, or tasks is disabled in this section; use /done, /edit, or /del on any item.",
            ));
        }
        SectionKind::Events => {
            lines.push(Line::from(Span::styled(
                "# Events",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(format!("Total events: {}", app.data.events.len())));
            lines.push(Line::from("Use `/event <name>` in Command mode (/) to create an event."));
        }
        SectionKind::Projects => {
            lines.push(Line::from(Span::styled(
                "# Projects",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(format!(
                "Total projects: {}",
                app.data.projects.len()
            )));
            lines.push(Line::from(
                "Use `/project <name>` to create a project, or select a project/task and run `/task <name>`.",
            ));
        }
    }
    Text::from(lines)
}

/// Converts raw entity Markdown (with optional YAML frontmatter) into styled Ratatui `Text`.
pub fn render_markdown_document(fallback_name: &str, raw: &str) -> Text<'static> {
    let (fields, body) = parse_frontmatter(raw);
    let mut lines: Vec<Line<'static>> = Vec::new();

    let title = fields
        .iter()
        .rev()
        .find(|(k, _)| k == "name")
        .map(|(_, v)| v.as_str())
        .filter(|v| !v.is_empty())
        .unwrap_or(fallback_name);

    lines.push(Line::from(Span::styled(
        title.to_string(),
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));

    let metadata_fields: Vec<&(String, String)> = fields
        .iter()
        .filter(|(k, _)| k != "name" && k != "done")
        .collect();
    if !metadata_fields.is_empty() {
        for (key, val) in metadata_fields {
            let label = format!("{}: ", capitalize_label(key));
            let display_val = if val.is_empty() { "-" } else { val.as_str() };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("{label:<13}"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(display_val.to_string(), Style::default().fg(Color::White)),
            ]));
        }
        lines.push(Line::from(""));
    }

    for line in body.lines() {
        lines.push(style_markdown_line(line));
    }

    Text::from(lines)
}

fn capitalize_label(key: &str) -> String {
    let mut chars = key.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn style_markdown_line(line: &str) -> Line<'static> {
    let trimmed = line.trim_start();
    if let Some(h) = trimmed.strip_prefix("### ") {
        return Line::from(Span::styled(
            h.to_string(),
            Style::default()
                .fg(Color::LightBlue)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(h) = trimmed.strip_prefix("## ") {
        return Line::from(Span::styled(
            h.to_string(),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(h) = trimmed.strip_prefix("# ") {
        return Line::from(Span::styled(
            h.to_string(),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if let Some(rest) = trimmed.strip_prefix("- ").or_else(|| trimmed.strip_prefix("* ")) {
        let indent_len = line.len() - trimmed.len();
        let mut spans = vec![
            Span::raw(" ".repeat(indent_len)),
            Span::styled("• ", Style::default().fg(Color::Yellow)),
        ];
        spans.extend(parse_inline_spans(rest));
        return Line::from(spans);
    }

    Line::from(parse_inline_spans(line))
}

/// Parses simple inline `` `code` `` and `**bold**` spans.
fn parse_inline_spans(input: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = input;

    while !rest.is_empty() {
        let next_code = rest.find('`');
        let next_bold = rest.find("**");

        match (next_code, next_bold) {
            (Some(ci), Some(bi)) if ci < bi => {
                if ci > 0 {
                    spans.push(Span::raw(rest[..ci].to_string()));
                }
                let after = &rest[ci + 1..];
                if let Some(end) = after.find('`') {
                    spans.push(Span::styled(
                        after[..end].to_string(),
                        Style::default().fg(Color::LightCyan),
                    ));
                    rest = &after[end + 1..];
                } else {
                    spans.push(Span::raw(rest[ci..].to_string()));
                    break;
                }
            }
            (_, Some(bi)) => {
                if bi > 0 {
                    spans.push(Span::raw(rest[..bi].to_string()));
                }
                let after = &rest[bi + 2..];
                if let Some(end) = after.find("**") {
                    spans.push(Span::styled(
                        after[..end].to_string(),
                        Style::default().add_modifier(Modifier::BOLD),
                    ));
                    rest = &after[end + 2..];
                } else {
                    spans.push(Span::raw(rest[bi..].to_string()));
                    break;
                }
            }
            (Some(ci), None) => {
                if ci > 0 {
                    spans.push(Span::raw(rest[..ci].to_string()));
                }
                let after = &rest[ci + 1..];
                if let Some(end) = after.find('`') {
                    spans.push(Span::styled(
                        after[..end].to_string(),
                        Style::default().fg(Color::LightCyan),
                    ));
                    rest = &after[end + 1..];
                } else {
                    spans.push(Span::raw(rest[ci..].to_string()));
                    break;
                }
            }
            (None, None) => {
                spans.push(Span::raw(rest.to_string()));
                break;
            }
        }
    }

    spans
}
