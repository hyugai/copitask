use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState};

use crate::app::{AppMode, AppState};
use crate::model::{
    EntityRef, EventItem, ProjectItem, SectionKind, TaskItem, TreeNodeId, TreeRow,
};
use crate::storage::{event_missing_start, task_missing_due};

const ICON_OVERDUE: &str = "\u{f0955}";
const ICON_ONGOING: &str = "\u{f28c}";
const ICON_TODAY: &str = "\u{f00f6}";
const ICON_EVENT_EMPTY: &str = "\u{f06d5}";
const ICON_EVENT_WITH_TASKS: &str = "\u{f0241}";
const ICON_SUMMARY_EVENT: &str = "\u{f0820}";
const ICON_CARET_RIGHT: &str = "\u{f0da}";
const ICON_CARET_DOWN: &str = "\u{f0d7}";
const ICON_FOLDER_OPEN: &str = "\u{f115}";
const ICON_FOLDER_CLOSED: &str = "\u{f07b}";
const ICON_FOLDER_EMPTY: &str = "\u{f114}";
const ICON_TASK_UNDONE: &str = "\u{f0130}";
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
    if !row.has_children {
        ICON_FOLDER_EMPTY
    } else if row.expanded {
        ICON_FOLDER_OPEN
    } else {
        ICON_FOLDER_CLOSED
    }
}

fn event_icon(app: &AppState, slug: &str) -> &'static str {
    if app.find_event(slug).is_some_and(|e| !e.tasks.is_empty()) {
        ICON_EVENT_WITH_TASKS
    } else {
        ICON_EVENT_EMPTY
    }
}

fn row_icon_and_style(app: &AppState, row: &TreeRow) -> (&'static str, Style) {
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
            (ICON_ONGOING, Style::default().fg(color))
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
            Some(EntityRef::Event { slug }) => {
                let color = if row.done {
                    Color::DarkGray
                } else {
                    Color::Yellow
                };
                (event_icon(app, slug), Style::default().fg(color))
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

fn count_items(items: &[(EntityRef, String)]) -> (usize, usize) {
    let mut tasks = 0usize;
    let mut events = 0usize;
    for (entity, _) in items {
        match entity {
            EntityRef::Task { .. } => tasks += 1,
            EntityRef::Event { .. } => events += 1,
            EntityRef::Project { .. } => {}
        }
    }
    (tasks, events)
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

fn count_missing_dates_in_tasks(tasks: &[TaskItem]) -> usize {
    let mut count = 0usize;
    for task in tasks {
        if task.done {
            continue;
        }
        if task_missing_due(task) {
            count += 1;
        }
        count += count_missing_dates_in_tasks(&task.subtasks);
    }
    count
}

fn count_missing_event_dates(events: &[EventItem]) -> usize {
    let mut count = 0usize;
    for event in events {
        if event.done {
            continue;
        }
        if event_missing_start(event) {
            count += 1;
        }
        count += count_missing_dates_in_tasks(&event.tasks);
    }
    count
}

fn count_missing_project_dates(projects: &[ProjectItem]) -> usize {
    projects
        .iter()
        .filter(|p| !p.done)
        .map(|p| count_missing_project_dates(&p.projects) + count_missing_dates_in_tasks(&p.tasks))
        .sum()
}

fn row_is_missing_date(app: &AppState, row: &TreeRow) -> bool {
    if row.done {
        return false;
    }
    match &row.id {
        TreeNodeId::InMissingDate(_) => true,
        TreeNodeId::Entity(EntityRef::Event { slug }) => {
            app.find_event(slug).is_some_and(event_missing_start)
        }
        _ => false,
    }
}

/// Renders the left-hand names-only Hierarchy tree pane with entity icons.
pub fn render_hierarchy(frame: &mut Frame, area: Rect, app: &AppState) {
    let active = matches!(app.mode, AppMode::Normal | AppMode::FuzzySearch);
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

    let (overdue_tasks, overdue_events) = count_items(&app.collect_overdue_tasks());
    let (ongoing_tasks, ongoing_events) = count_items(&app.collect_ongoing_tasks());
    let (today_tasks, today_events) = count_items(&app.collect_todays_items());
    let overdue_summary = format_section_summary(overdue_tasks, overdue_events);
    let ongoing_summary = format_section_summary(ongoing_tasks, ongoing_events);
    let today_summary = format_section_summary(today_tasks, today_events);
    let events_missing_summary =
        format_missing_date_summary(count_missing_event_dates(&app.data.events));
    let projects_missing_summary =
        format_missing_date_summary(count_missing_project_dates(&app.data.projects));

    let num_width = app.rows.len().max(1).to_string().len().max(2);
    let mut gutter_items: Vec<ListItem> = Vec::with_capacity(app.rows.len());
    let mut tree_items: Vec<ListItem> = Vec::with_capacity(app.rows.len());

    for (idx, row) in app.rows.iter().enumerate() {
        let is_selected = idx == app.selected_index;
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
        gutter_items.push(ListItem::new(Line::from(num_span)));

        let indent = "  ".repeat(row.depth);
        let missing_date = row_is_missing_date(app, row);
        let (icon, base_icon_style) = row_icon_and_style(app, row);
        let selected_text_style = Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD);
        let icon_style = if is_selected {
            selected_text_style
        } else if missing_date {
            Style::default().fg(MISSING_DATE_COLOR)
        } else {
            base_icon_style
        };
        let name_style = if is_selected {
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
            TreeNodeId::Section(SectionKind::Overdue | SectionKind::Ongoing | SectionKind::Todays) => {
                format!("{icon}  ")
            }
            other
                if matches!(
                    other.entity_ref(),
                    Some(EntityRef::Project { .. } | EntityRef::Task { .. })
                ) =>
            {
                format!("{icon}  ")
            }
            _ => format!("{icon} "),
        };
        let mut spans = vec![Span::raw(indent)];
        if row.ongoing && !row.done && !matches!(row.id, TreeNodeId::InOngoing(_)) {
            let prefix_style = if is_selected {
                selected_text_style
            } else {
                Style::default().fg(Color::Blue)
            };
            spans.push(Span::styled(format!("{ICON_ONGOING}  "), prefix_style));
        }
        spans.push(Span::styled(icon_text, icon_style));
        spans.push(Span::styled(row.name.as_str(), name_style));
        let summary = match &row.id {
            TreeNodeId::Section(SectionKind::Overdue) => {
                overdue_summary.as_deref().map(|s| (s, Color::DarkGray))
            }
            TreeNodeId::Section(SectionKind::Ongoing) => {
                ongoing_summary.as_deref().map(|s| (s, Color::DarkGray))
            }
            TreeNodeId::Section(SectionKind::Todays) => {
                today_summary.as_deref().map(|s| (s, Color::DarkGray))
            }
            TreeNodeId::Section(SectionKind::Events) => events_missing_summary
                .as_deref()
                .map(|s| (s, MISSING_DATE_COLOR)),
            TreeNodeId::Section(SectionKind::Projects) => projects_missing_summary
                .as_deref()
                .map(|s| (s, MISSING_DATE_COLOR)),
            _ => None,
        };
        if let Some((summary, color)) = summary {
            let style = if is_selected {
                selected_text_style
            } else {
                Style::default().fg(color)
            };
            spans.push(Span::styled(summary, style));
        } else if missing_date {
            let style = if is_selected {
                selected_text_style
            } else {
                Style::default().fg(MISSING_DATE_COLOR)
            };
            spans.push(Span::styled(format!(" {ICON_MISSING_DATE_ITEM}"), style));
        }
        tree_items.push(ListItem::new(Line::from(spans)));
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(border_style)
        .title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let gutter_width = (num_width + 2).min(inner.width as usize) as u16;
    let [gutter_area, tree_area] = Layout::horizontal([
        Constraint::Length(gutter_width),
        Constraint::Min(0),
    ])
    .areas(inner);

    let mut list_state = ListState::default();
    if !app.rows.is_empty() {
        list_state.select(Some(app.selected_index));
    }

    let tree_list = List::new(tree_items).highlight_style(
        Style::default()
            .bg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );
    frame.render_stateful_widget(tree_list, tree_area, &mut list_state);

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
    fn ongoing_section_children_use_default_task_icon() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "copitask_ongoing_icon_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let storage = crate::storage::Storage::new(tmp_dir.clone());
        storage.create_project("Work").unwrap();
        let owner = crate::model::TaskOwner::Project(vec!["work".to_string()]);
        storage.create_task(&owner, &[], "Build").unwrap();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let app = AppState::load_with_date(storage, today).unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);

        let entity = EntityRef::Task {
            owner,
            path: vec!["build".to_string()],
        };
        let header_row = TreeRow {
            id: TreeNodeId::Section(SectionKind::Ongoing),
            name: "Ongoing".to_string(),
            depth: 0,
            expanded: true,
            has_children: true,
            done: false,
            ongoing: false,
        };
        let in_ongoing_row = TreeRow {
            id: TreeNodeId::InOngoing(entity.clone()),
            name: "Build".to_string(),
            depth: 1,
            expanded: false,
            has_children: false,
            done: false,
            ongoing: true,
        };
        let canonical_row = TreeRow {
            id: TreeNodeId::Entity(entity),
            name: "Build".to_string(),
            depth: 2,
            expanded: false,
            has_children: false,
            done: false,
            ongoing: true,
        };

        assert_eq!(
            row_icon_and_style(&app, &header_row),
            (ICON_ONGOING, Style::default().fg(Color::Blue))
        );
        assert_eq!(
            row_icon_and_style(&app, &in_ongoing_row),
            (ICON_TASK_UNDONE, Style::default().fg(Color::Gray))
        );
        // Canonical ongoing tasks keep their default leading icon; ICON_ONGOING is prepended in render_hierarchy
        assert_eq!(
            row_icon_and_style(&app, &canonical_row),
            (ICON_TASK_UNDONE, Style::default().fg(Color::Gray))
        );
    }
}
