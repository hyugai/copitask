use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState};

use crate::app::{AppMode, AppState};
use crate::model::{EntityRef, SectionKind, SectionSummary, TreeNodeId, TreeRow};

const ICON_OVERDUE: &str = "\u{f0955}";
const ICON_ONGOING_SECTION: &str = "\u{f46a}";
const ICON_ONGOING: &str = "\u{eba5}";
const ICON_ONGOING_WITH_TASKS: &str = "\u{f28d}";
const ICON_TODAY: &str = "\u{f00f6}";
const ICON_EVENT_WITH_TASKS: &str = "\u{f0e7}";
pub(crate) const ICON_EVENT_EMPTY: &str = "\u{26a1}\u{fe0e}";
const EVENT_EMPTY_PLACEHOLDER: &str = "\u{26a1}";
// Reserve two cells in Ratatui's diff. The terminal backend paints these before
// drawing the bolt, which can occupy either one or two cells.
pub(crate) const PADDED_EVENT_EMPTY_ICON: &str = "\u{26a1}\u{fe0e} ";
const ICON_SUMMARY_EVENT: &str = "\u{f0820}";
const ICON_CARET_RIGHT: &str = "\u{f0da}";
const ICON_CARET_DOWN: &str = "\u{f0d7}";
const ICON_FOLDER_OPEN: &str = "\u{f115}";
const ICON_FOLDER_CLOSED: &str = "\u{f07b}";
const ICON_FOLDER_EMPTY: &str = "\u{f114}";
const ICON_TASK_UNDONE: &str = "\u{f0130}";
const ICON_TASK_NESTING: &str = "\u{f063c}";
const ICON_TASK_DONE: &str = "\u{f1927}";
const ICON_SUMMARY_TASK: &str = "\u{f063b}";
const ICON_MISSING_DATE: &str = "\u{f0692}";
const ICON_MISSING_DATE_ITEM: &str = "\u{f128}";
const MISSING_DATE_COLOR: Color = Color::Red;

fn section_caret_icon(row: &TreeRow) -> &'static str {
    if row.expanded && row.has_children {
        ICON_CARET_DOWN
    } else {
        ICON_CARET_RIGHT
    }
}

fn folder_icon(row: &TreeRow) -> &'static str {
    if !row.has_active_tasks {
        ICON_FOLDER_EMPTY
    } else if row.expanded {
        ICON_FOLDER_OPEN
    } else {
        ICON_FOLDER_CLOSED
    }
}

fn show_ongoing_icon(row: &TreeRow) -> bool {
    row.ongoing && !row.done && !matches!(row.id, TreeNodeId::InOngoing(_))
}

fn ongoing_icon(has_tasks: bool) -> &'static str {
    if has_tasks {
        ICON_ONGOING_WITH_TASKS
    } else {
        ICON_ONGOING
    }
}

fn row_icon_and_style(row: &TreeRow) -> (&'static str, Style) {
    match &row.id {
        TreeNodeId::Section(SectionKind::Overdue) => {
            let color = if row.has_children {
                Color::Red
            } else {
                Color::White
            };
            (ICON_OVERDUE, Style::default().fg(color))
        }
        TreeNodeId::Section(SectionKind::Ongoing) => {
            let color = if row.has_children {
                Color::Blue
            } else {
                Color::White
            };
            (ICON_ONGOING_SECTION, Style::default().fg(color))
        }
        TreeNodeId::Section(SectionKind::Todays) => {
            let color = if row.has_children {
                Color::Cyan
            } else {
                Color::White
            };
            (ICON_TODAY, Style::default().fg(color))
        }
        TreeNodeId::Section(SectionKind::Events | SectionKind::Projects) => {
            (section_caret_icon(row), Style::default().fg(Color::DarkGray))
        }
        other => match other.entity_ref() {
            Some(EntityRef::Project { .. }) => {
                let color = if row.done {
                    Color::DarkGray
                } else {
                    Color::Blue
                };
                (folder_icon(row), Style::default().fg(color))
            }
            Some(_) if show_ongoing_icon(row) => (
                ongoing_icon(row.has_active_tasks),
                Style::default().fg(Color::Blue),
            ),
            Some(EntityRef::Event { .. }) => {
                let icon = if row.has_active_tasks {
                    ICON_EVENT_WITH_TASKS
                } else {
                    ICON_EVENT_EMPTY
                };
                let color = if row.done {
                    Color::DarkGray
                } else {
                    Color::Yellow
                };
                (icon, Style::default().fg(color))
            }
            Some(EntityRef::Task { .. }) if row.done => {
                (ICON_TASK_DONE, Style::default().fg(Color::Green))
            }
            Some(EntityRef::Task { .. })
                if row.overdue && !matches!(row.id, TreeNodeId::InOverdue(_)) =>
            {
                (ICON_OVERDUE, Style::default().fg(Color::Red))
            }
            Some(EntityRef::Task { .. }) => {
                let icon = if row.has_active_tasks {
                    ICON_TASK_NESTING
                } else {
                    ICON_TASK_UNDONE
                };
                (icon, Style::default().fg(Color::Gray))
            }
            None => (" ", Style::default()),
        },
    }
}

fn countdown(seconds: Option<i64>, selected: bool) -> Span<'static> {
    let Some(seconds) = seconds else {
        let color = if selected {
            Color::Gray
        } else {
            Color::DarkGray
        };
        return Span::styled(" --:--:--  ", Style::default().fg(color));
    };
    let (sign, color) = if seconds < 0 {
        ('-', Color::Red)
    } else if selected {
        (' ', Color::White)
    } else {
        (' ', Color::Blue)
    };
    let total = seconds.unsigned_abs();
    Span::styled(
        format!(
            "{sign}{:02}:{:02}:{:02}  ",
            total / 3600,
            total / 60 % 60,
            total % 60
        ),
        Style::default().fg(color),
    )
}

fn format_section_summary(tasks: usize, events: usize) -> Option<String> {
    match (tasks, events) {
        (0, 0) => None,
        (t, 0) => Some(format!(" ({ICON_SUMMARY_TASK} : {t})")),
        (0, e) => Some(format!(" ({ICON_SUMMARY_EVENT} : {e})")),
        (t, e) => Some(format!(" ({ICON_SUMMARY_TASK} : {t}, {ICON_SUMMARY_EVENT} : {e})")),
    }
}

fn format_missing_date_summary(count: usize) -> Option<String> {
    if count == 0 {
        None
    } else {
        Some(format!(" ({ICON_MISSING_DATE} : {count})"))
    }
}

/// Splits `text` into display-width-aware wrapped chunks (word-wrapped with character fallback
/// for unbroken tokens wider than the available line width).
fn wrap_text_lines(text: &str, first_avail: usize, cont_avail: usize) -> Vec<String> {
    if first_avail == 0 || cont_avail == 0 || Span::raw(text).width() <= first_avail {
        return vec![text.to_string()];
    }

    let char_w = |ch: char| -> usize {
        let mut buf = [0u8; 4];
        let s: &str = ch.encode_utf8(&mut buf);
        Span::raw(s).width().max(1)
    };

    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    let mut limit = first_avail;

    let mut chars = text.chars().peekable();
    while chars.peek().is_some() {
        // Collect leading whitespace run
        let mut ws = String::new();
        let mut ws_w = 0usize;
        while let Some(&ch) = chars.peek() {
            if ch.is_whitespace() {
                ws.push(ch);
                ws_w += char_w(ch);
                chars.next();
            } else {
                break;
            }
        }
        // Collect next non-whitespace word
        let mut word = String::new();
        let mut word_w = 0usize;
        while let Some(&ch) = chars.peek() {
            if !ch.is_whitespace() {
                word.push(ch);
                word_w += char_w(ch);
                chars.next();
            } else {
                break;
            }
        }

        if word.is_empty() {
            if !ws.is_empty() && cur_w + ws_w <= limit {
                cur.push_str(&ws);
            }
            break;
        }

        if cur_w == 0 {
            // Start of line: keep word together if it fits, else break by character
            if word_w <= limit {
                cur.push_str(&word);
                cur_w = word_w;
            } else {
                for ch in word.chars() {
                    let cw = char_w(ch);
                    if cur_w > 0 && cur_w + cw > limit {
                        out.push(std::mem::take(&mut cur));
                        cur_w = 0;
                        limit = cont_avail;
                    }
                    cur.push(ch);
                    cur_w += cw;
                }
            }
        } else if cur_w + ws_w + word_w <= limit {
            cur.push_str(&ws);
            cur.push_str(&word);
            cur_w += ws_w + word_w;
        } else {
            out.push(std::mem::take(&mut cur));
            cur_w = 0;
            limit = cont_avail;
            if word_w <= limit {
                cur.push_str(&word);
                cur_w = word_w;
            } else {
                for ch in word.chars() {
                    let cw = char_w(ch);
                    if cur_w > 0 && cur_w + cw > limit {
                        out.push(std::mem::take(&mut cur));
                        cur_w = 0;
                    }
                    cur.push(ch);
                    cur_w += cw;
                }
            }
        }
    }

    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

/// Renders the Hierarchy tree, including countdowns on Ongoing rows.
pub fn render_hierarchy(frame: &mut Frame, area: Rect, app: &AppState) {
    let visual_range = app.visual_range();
    let in_visual = visual_range.is_some();
    let active = matches!(
        app.mode,
        AppMode::Normal | AppMode::Visual { .. } | AppMode::FuzzySearch
    );
    let border_style = if in_visual {
        Style::default().fg(Color::Magenta)
    } else if active {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let num_width = app.rows.len().max(1).to_string().len().max(2);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let gutter_width = (num_width + 2).min(inner.width as usize) as u16;
    let [gutter_area, tree_area] = Layout::horizontal([
        Constraint::Length(gutter_width),
        Constraint::Min(0),
    ])
    .areas(inner);
    let tree_width = tree_area.width as usize;

    let mut gutter_items: Vec<ListItem> = Vec::with_capacity(app.rows.len());
    let mut tree_items: Vec<ListItem> = Vec::with_capacity(app.rows.len());
    let mut row_layout = Vec::with_capacity(app.rows.len());

    for (idx, row) in app.rows.iter().enumerate() {
        let is_selected = idx == app.selected_index;
        let in_visual_sel = visual_range.is_some_and(|(lo, hi)| idx >= lo && idx <= hi);
        let is_highlighted = is_selected || in_visual_sel;
        let num_span = if is_selected {
            Span::styled(
                format!("{:<num_width$}  ", idx + 1),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                format!(" {:>num_width$} ", idx.abs_diff(app.selected_index)),
                Style::default().fg(Color::DarkGray),
            )
        };

        let indent = "  ".repeat(row.depth);
        let missing_date = row.missing_date;
        let (icon, base_icon_style) = row_icon_and_style(row);
        let selected_text_style = Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD);
        let icon_style = if is_highlighted {
            selected_text_style
        } else if missing_date && !show_ongoing_icon(row) {
            Style::default().fg(MISSING_DATE_COLOR)
        } else {
            base_icon_style
        };
        let name_style = if is_highlighted {
            if row.done {
                selected_text_style.add_modifier(Modifier::CROSSED_OUT)
            } else {
                selected_text_style
            }
        } else {
            match &row.id {
                TreeNodeId::Section(SectionKind::Overdue) if row.has_children => {
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                }
                TreeNodeId::Section(SectionKind::Ongoing) if row.has_children => {
                    Style::default()
                        .fg(Color::Blue)
                        .add_modifier(Modifier::BOLD)
                }
                TreeNodeId::Section(SectionKind::Todays) if row.has_children => {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                }
                TreeNodeId::Section(_) => selected_text_style,
                _ if row.done => Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::CROSSED_OUT),
                _ if missing_date => Style::default().fg(MISSING_DATE_COLOR),
                _ => Style::default().fg(Color::Gray),
            }
        };
        let icon_text = match &row.id {
            TreeNodeId::Section(SectionKind::Events | SectionKind::Projects) => format!("{icon} "),
            _ => {
                let pad = 3usize.saturating_sub(Span::raw(icon).width()).max(1);
                format!("{icon}{}", " ".repeat(pad))
            }
        };
        let mut prefix_spans = vec![Span::raw(indent.clone())];
        if matches!(row.id, TreeNodeId::InOngoing(_)) {
            let seconds = row.scheduled_at.map(|end| (end - app.now).num_seconds());
            let clock = countdown(seconds, is_highlighted);
            // Keep the icon and at least four name cells visible in a narrow split pane.
            if indent.len() + clock.width() + 3 + 4 <= tree_width {
                prefix_spans.push(clock);
            }
        }
        let icon_column = prefix_spans.iter().map(Span::width).sum::<usize>();
        let empty_icon_column = (icon == ICON_EVENT_EMPTY && icon_column + 3 <= tree_width)
            .then_some(icon_column as u16);
        let icon_span = if empty_icon_column.is_some() {
            Span::styled("\u{26a1} ", icon_style)
        } else if icon == ICON_EVENT_EMPTY {
            Span::styled("   ", icon_style)
        } else {
            Span::styled(icon_text, icon_style)
        };
        prefix_spans.push(icon_span);
        let prefix_width: usize = prefix_spans.iter().map(Span::width).sum();

        let suffix = match row.summary {
            SectionSummary::Items { tasks, events } => {
                format_section_summary(tasks, events).map(|text| (text, Color::DarkGray))
            }
            SectionSummary::MissingDates(count) => {
                format_missing_date_summary(count).map(|text| (text, MISSING_DATE_COLOR))
            }
            SectionSummary::None if missing_date => {
                Some((format!(" {ICON_MISSING_DATE_ITEM}"), MISSING_DATE_COLOR))
            }
            SectionSummary::None => None,
        };

        let first_avail = tree_width.saturating_sub(prefix_width);
        let cont_indent_width = if tree_width > prefix_width + 4 {
            prefix_width
        } else {
            indent.len().min(tree_width.saturating_sub(1))
        };
        let cont_avail = tree_width.saturating_sub(cont_indent_width);
        let wrapped_name = wrap_text_lines(&row.name, first_avail, cont_avail);

        let mut row_lines: Vec<Line> = Vec::with_capacity(wrapped_name.len());
        let cont_indent = " ".repeat(cont_indent_width);
        for (line_idx, chunk) in wrapped_name.into_iter().enumerate() {
            let mut spans = if line_idx == 0 {
                prefix_spans.clone()
            } else {
                vec![Span::raw(cont_indent.clone())]
            };
            spans.push(Span::styled(chunk, name_style));
            row_lines.push(Line::from(spans));
        }

        if let Some((suffix_text, color)) = suffix {
            let suffix_style = if is_highlighted {
                selected_text_style
            } else {
                Style::default().fg(color)
            };
            let suffix_w = Span::raw(suffix_text.as_str()).width();
            let last_w = row_lines.last().map(Line::width).unwrap_or(0);
            if tree_width == 0 || last_w + suffix_w <= tree_width {
                if let Some(last_line) = row_lines.last_mut() {
                    last_line.spans.push(Span::styled(suffix_text, suffix_style));
                }
            } else {
                let trimmed = suffix_text.trim_start().to_string();
                row_lines.push(Line::from(vec![
                    Span::raw(cont_indent.clone()),
                    Span::styled(trimmed, suffix_style),
                ]));
            }
        }

        let mut gutter_lines = Vec::with_capacity(row_lines.len());
        gutter_lines.push(Line::from(num_span));
        for _ in 1..row_lines.len() {
            gutter_lines.push(Line::from(Span::raw(" ".repeat(gutter_width as usize))));
        }
        gutter_items.push(ListItem::new(Text::from(gutter_lines)));
        row_layout.push((row_lines.len(), empty_icon_column));
        let mut item = ListItem::new(Text::from(row_lines));
        if in_visual_sel && !is_selected {
            item = item.style(Style::default().bg(Color::DarkGray));
        }
        tree_items.push(item);
    }

    let mut list_state = ListState::default();
    if !app.rows.is_empty() {
        list_state.select(Some(app.selected_index));
    }

    let highlight_bg = if in_visual {
        Color::Magenta
    } else {
        Color::DarkGray
    };
    let tree_list = List::new(tree_items).highlight_style(
        Style::default()
            .bg(highlight_bg)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(tree_list, tree_area, &mut list_state);

    // Fill only the icon slots of fully visible list items, after selection styling.
    let mut y = tree_area.top();
    let buffer = frame.buffer_mut();
    for &(height, icon_column) in &row_layout[list_state.offset()..] {
        if height > usize::from(tree_area.bottom() - y) {
            break;
        }
        if let Some(column) = icon_column {
            let cell = &mut buffer[(tree_area.left() + column, y)];
            if cell.symbol() == EVENT_EMPTY_PLACEHOLDER {
                cell.set_symbol(PADDED_EVENT_EMPTY_ICON);
            }
        }
        y += height as u16;
    }

    let mut gutter_state = list_state;
    let gutter_list = List::new(gutter_items);
    frame.render_stateful_widget(gutter_list, gutter_area, &mut gutter_state);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_section_summary_omitting_zero_counts() {
        assert_eq!(format_section_summary(0, 0), None);
        assert_eq!(
            format_section_summary(3, 0).as_deref(),
            Some(" (\u{f063b} : 3)")
        );
        assert_eq!(
            format_section_summary(0, 2).as_deref(),
            Some(" (\u{f0820} : 2)")
        );
        assert_eq!(
            format_section_summary(3, 2).as_deref(),
            Some(" (\u{f063b} : 3, \u{f0820} : 2)")
        );
        assert_eq!(format_missing_date_summary(0), None);
        assert_eq!(
            format_missing_date_summary(4).as_deref(),
            Some(" (\u{f0692} : 4)")
        );
    }

    #[test]
    fn overdue_replaces_the_nesting_icon_only_outside_overdue() {
        let entity = EntityRef::Task {
            owner: crate::model::TaskOwner::Project(vec!["work".into()]),
            path: vec!["parent".into()],
        };
        let mut row = TreeRow::new(TreeNodeId::Entity(entity), "Parent", 2);
        row.has_active_tasks = true;
        row.overdue = true;
        assert_eq!(row_icon_and_style(&row).0, ICON_OVERDUE);
        let shortcut = row.shortcut(TreeNodeId::InOverdue, None);
        assert_eq!(row_icon_and_style(&shortcut).0, ICON_TASK_NESTING);
        row.done = true;
        assert_eq!(row_icon_and_style(&row).0, ICON_TASK_DONE);
    }

    #[test]
    fn ongoing_section_children_use_default_task_icon() {
        let entity = EntityRef::Task {
            owner: crate::model::TaskOwner::Project(vec!["work".into()]),
            path: vec!["build".into()],
        };
        let mut row = TreeRow::new(TreeNodeId::Entity(entity), "Build", 2);
        row.ongoing = true;
        row.has_active_tasks = true;
        let shortcut = row.shortcut(TreeNodeId::InOngoing, None);
        assert_eq!(
            row_icon_and_style(&shortcut),
            (ICON_TASK_NESTING, Style::default().fg(Color::Gray))
        );
        assert_eq!(
            row_icon_and_style(&row),
            (ICON_ONGOING_WITH_TASKS, Style::default().fg(Color::Blue))
        );
        row.has_active_tasks = false;
        assert_eq!(
            row_icon_and_style(&row),
            (ICON_ONGOING, Style::default().fg(Color::Blue))
        );
    }
}
