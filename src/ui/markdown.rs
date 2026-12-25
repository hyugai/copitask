use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};

use crate::app::{AppMode, AppState, PanelMode, VimMode};
use crate::model::{SectionKind, TreeNodeId};
use crate::storage::parse_frontmatter;

/// Renders the right-hand Markdown metadata panel (`/details` read-only or `/edit` Vim editor).
pub fn render_markdown_panel(frame: &mut Frame, area: Rect, app: &mut AppState) {
    let border_style = match app.mode {
        AppMode::Edit { .. } => Style::default().fg(Color::Magenta),
        AppMode::Details => Style::default().fg(Color::Cyan),
        _ => Style::default().fg(Color::DarkGray),
    };

    match app.panel_mode {
        PanelMode::Hidden => {}
        PanelMode::Edit => render_editor(frame, area, app, border_style),
        PanelMode::Details => render_details(frame, area, app, border_style),
    }
}

fn render_editor(frame: &mut Frame, area: Rect, app: &mut AppState, border_style: Style) {
    let dirty_mark = if app.editor.dirty { "*" } else { "" };
    let entity_name = app
        .editor
        .entity
        .as_ref()
        .and_then(|e| app.entity_details(e))
        .map(|(n, _, _)| n)
        .unwrap_or("Markdown");
    let vim_mode = match app.mode {
        AppMode::Edit { vim_mode } => vim_mode,
        _ => VimMode::Normal,
    };
    let title = format!(" {entity_name}{dirty_mark} [{}] ", vim_mode.badge());

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let (text_area, prompt_area) =
        if matches!(vim_mode, VimMode::Command | VimMode::Search) && inner.height >= 2 {
            let chunks = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(1), Constraint::Length(1)])
                .split(inner);
            (chunks[0], Some(chunks[1]))
        } else {
            (inner, None)
        };

    app.editor.ensure_visible(text_area.height as usize);
    let start = app.editor.scroll_row;
    let end = (start + text_area.height as usize).min(app.editor.lines.len());

    let visual_bounds = match vim_mode {
        VimMode::Visual => app
            .editor
            .visual_char_bounds()
            .map(|(s, e)| VisualBounds::Char {
                sr: s.0,
                sc: s.1,
                er: e.0,
                ec: e.1,
            }),
        VimMode::VisualLine => app
            .editor
            .visual_line_range()
            .map(|(sr, er)| VisualBounds::Line { sr, er }),
        VimMode::VisualBlock => app
            .editor
            .visual_block_bounds()
            .map(|(sr, sc, er, ec)| VisualBounds::Block { sr, sc, er, ec }),
        _ => None,
    };

    let active_search = app.editor.active_search.as_deref();
    let visible_lines: Vec<Line> = (start..end)
        .map(|row_idx| {
            let line = app.editor.lines[row_idx].as_str();
            render_editor_line(line, row_idx, visual_bounds, active_search)
        })
        .collect();

    let paragraph = Paragraph::new(Text::from(visible_lines));
    frame.render_widget(paragraph, text_area);

    if let Some(prompt_rect) = prompt_area {
        let (prefix, color, input) = if vim_mode == VimMode::Search {
            ("/", Color::Cyan, app.editor.search_input.as_str())
        } else {
            (":", Color::Yellow, app.editor.ex_input.as_str())
        };
        let prompt_line = Line::from(vec![
            Span::styled(
                prefix,
                Style::default().fg(color).add_modifier(Modifier::BOLD),
            ),
            Span::raw(input),
        ]);
        frame.render_widget(Paragraph::new(prompt_line), prompt_rect);
        let cursor_offset = (1 + input.chars().count()) as u16;
        let x = prompt_rect
            .x
            .saturating_add(cursor_offset.min(prompt_rect.width.saturating_sub(1)));
        frame.set_cursor_position(Position::new(x, prompt_rect.y));
    } else if matches!(app.mode, AppMode::Edit { .. }) {
        let rel_row = app.editor.cursor_row.saturating_sub(app.editor.scroll_row);
        let x = text_area
            .x
            .saturating_add((app.editor.cursor_col as u16).min(text_area.width.saturating_sub(1)));
        let y = text_area
            .y
            .saturating_add((rel_row as u16).min(text_area.height.saturating_sub(1)));
        frame.set_cursor_position(Position::new(x, y));
    }
}

#[derive(Clone, Copy)]
enum VisualBounds {
    Char {
        sr: usize,
        sc: usize,
        er: usize,
        ec: usize,
    },
    Line {
        sr: usize,
        er: usize,
    },
    Block {
        sr: usize,
        sc: usize,
        er: usize,
        ec: usize,
    },
}

fn render_editor_line(
    line: &str,
    row_idx: usize,
    visual_bounds: Option<VisualBounds>,
    active_search: Option<&str>,
) -> Line<'static> {
    let Some(bounds) = visual_bounds else {
        if let Some(pat) = active_search.filter(|p| !p.is_empty()) {
            return highlight_search_matches(line, pat);
        }
        return Line::from(Span::raw(line.to_string()));
    };

    let (sr, er) = match bounds {
        VisualBounds::Char { sr, er, .. }
        | VisualBounds::Line { sr, er }
        | VisualBounds::Block { sr, er, .. } => (sr, er),
    };
    if row_idx < sr || row_idx > er {
        return Line::from(Span::raw(line.to_string()));
    }

    let sel_style = Style::default().bg(Color::Blue).fg(Color::White);
    let char_count = line.chars().count();
    let (c_start, c_end_excl) = match bounds {
        VisualBounds::Line { .. } => {
            if char_count == 0 {
                return Line::from(Span::styled(" ", sel_style));
            }
            (0, char_count)
        }
        VisualBounds::Char { sr, sc, er, ec } => {
            if char_count == 0 {
                return Line::from(Span::styled(" ", sel_style));
            }
            let s = if row_idx == sr { sc.min(char_count) } else { 0 };
            let e = if row_idx == er {
                ec.saturating_add(1).min(char_count)
            } else {
                char_count
            };
            (s, e.max(s))
        }
        VisualBounds::Block { sc, ec, .. } => {
            if char_count <= sc {
                return Line::from(Span::raw(line.to_string()));
            }
            (sc, ec.saturating_add(1).min(char_count))
        }
    };

    let byte_at = |col: usize| -> usize {
        line.char_indices()
            .nth(col)
            .map(|(i, _)| i)
            .unwrap_or(line.len())
    };
    let sb = byte_at(c_start);
    let eb = byte_at(c_end_excl);

    let mut spans = Vec::new();
    if sb > 0 {
        spans.push(Span::raw(line[..sb].to_string()));
    }
    if eb > sb {
        spans.push(Span::styled(line[sb..eb].to_string(), sel_style));
    }
    if eb < line.len() {
        spans.push(Span::raw(line[eb..].to_string()));
    }
    Line::from(spans)
}

fn highlight_search_matches(line: &str, pattern: &str) -> Line<'static> {
    let needle: Vec<char> = pattern.to_lowercase().chars().collect();
    if needle.is_empty() {
        return Line::from(Span::raw(line.to_string()));
    }
    let chars: Vec<char> = line.chars().collect();
    let lower: Vec<char> = chars.iter().flat_map(|c| c.to_lowercase()).collect();
    if lower.len() != chars.len() || chars.len() < needle.len() {
        return Line::from(Span::raw(line.to_string()));
    }

    let hl = Style::default().bg(Color::Yellow).fg(Color::Black);
    let mut spans = Vec::new();
    let mut buf = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        if i + needle.len() <= chars.len() && lower[i..i + needle.len()] == needle[..] {
            if !buf.is_empty() {
                spans.push(Span::raw(std::mem::take(&mut buf)));
            }
            let matched: String = chars[i..i + needle.len()].iter().collect();
            spans.push(Span::styled(matched, hl));
            i += needle.len();
        } else {
            buf.push(chars[i]);
            i += 1;
        }
    }
    if !buf.is_empty() {
        spans.push(Span::raw(buf));
    }
    Line::from(spans)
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
            if let Some((name, _, raw)) = app.entity_details(entity) {
                (
                    format!(" {name} [READ-ONLY] "),
                    render_markdown_document(name, raw),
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
                "Lists undone events, tasks, and subtasks marked ongoing: true.",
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
