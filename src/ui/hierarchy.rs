use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState};

use crate::app::{AppMode, AppState};
use crate::model::{EntityRef, SectionKind, TreeNodeId, TreeRow};

const ICON_OVERDUE: &str = "\u{f0955}";
const ICON_TODAY: &str = "\u{f00f6}";
const ICON_EVENT: &str = "\u{ea86}";
const ICON_CARET_RIGHT: &str = "\u{f0da}";
const ICON_CARET_DOWN: &str = "\u{f0d7}";
const ICON_FOLDER_OPEN: &str = "\u{f115}";
const ICON_FOLDER_CLOSED: &str = "\u{f07b}";
const ICON_FOLDER_EMPTY: &str = "\u{f114}";
const ICON_TASK_UNDONE: &str = "\u{f0130}";
const ICON_TASK_DONE: &str = "\u{f1927}";

fn section_caret_icon(row: &TreeRow) -> &'static str {
    if row.expanded && row.has_children {
        ICON_CARET_DOWN
    } else {
        ICON_CARET_RIGHT
    }
}

fn folder_icon(row: &TreeRow) -> &'static str {
    if !row.has_children {
        ICON_FOLDER_EMPTY
    } else if row.expanded {
        ICON_FOLDER_OPEN
    } else {
        ICON_FOLDER_CLOSED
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
        TreeNodeId::Section(SectionKind::Todays) => (ICON_TODAY, Style::default().fg(Color::Cyan)),
        TreeNodeId::Section(SectionKind::Events | SectionKind::Projects) => {
            (section_caret_icon(row), Style::default().fg(Color::DarkGray))
        }
        other => match other.entity_ref() {
            Some(EntityRef::Event { .. }) => {
                let color = if row.done {
                    Color::DarkGray
                } else {
                    Color::Yellow
                };
                (ICON_EVENT, Style::default().fg(color))
            }
            Some(EntityRef::Project { .. }) => {
                let color = if row.done {
                    Color::DarkGray
                } else {
                    Color::Blue
                };
                (folder_icon(row), Style::default().fg(color))
            }
            Some(EntityRef::Task { .. }) => {
                if row.done {
                    (ICON_TASK_DONE, Style::default().fg(Color::Green))
                } else {
                    (ICON_TASK_UNDONE, Style::default().fg(Color::Gray))
                }
            }
            None => (" ", Style::default()),
        },
    }
}

/// Renders the left-hand names-only Hierarchy tree pane with entity icons.
pub fn render_hierarchy(frame: &mut Frame, area: Rect, app: &AppState) {
    let active = matches!(app.mode, AppMode::Normal);
    let border_style = if active {
        Style::default().fg(Color::Cyan)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let title = if active {
        " Hierarchy (Normal) "
    } else {
        " Hierarchy "
    };

    let items: Vec<ListItem> = app
        .rows
        .iter()
        .map(|row| {
            let indent = "  ".repeat(row.depth);
            let (icon, icon_style) = row_icon_and_style(row);
            let name_style = match &row.id {
                TreeNodeId::Section(SectionKind::Overdue) if row.has_children => Style::default()
                    .fg(Color::Red)
                    .add_modifier(Modifier::BOLD),
                TreeNodeId::Section(_) => Style::default()
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
                _ if row.done => Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::CROSSED_OUT),
                _ => Style::default().fg(Color::Gray),
            };
            let line = Line::from(vec![
                Span::raw(indent),
                Span::styled(format!("{icon} "), icon_style),
                Span::styled(row.name.as_str(), name_style),
            ]);
            ListItem::new(line)
        })
        .collect();

    let mut list_state = ListState::default();
    if !app.rows.is_empty() {
        list_state.select(Some(app.selected_index));
    }

    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(border_style)
                .title(title),
        )
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        );

    frame.render_stateful_widget(list, area, &mut list_state);
}
