use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState};

use crate::app::{AppMode, AppState};
use crate::model::{SectionKind, TreeNodeId};

/// Renders the left-hand names-only Hierarchy tree pane.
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
            let glyph = if row.has_children {
                if row.expanded { "▼ " } else { "▸ " }
            } else {
                "  "
            };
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
                Span::styled(glyph, Style::default().fg(Color::DarkGray)),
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
