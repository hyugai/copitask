//! Build canonical rows, shortcuts, and section totals together. Rendering only
//! needs the resulting rows, even when an entity appears in several sections.
use std::collections::HashSet;

use chrono::{NaiveDateTime, TimeDelta};

use super::AppState;
use crate::model::{
    EntityRef, EventItem, ProjectItem, SectionKind, SectionSummary, TaskItem, TaskOwner,
    TreeNodeId, TreeRow,
};
use crate::storage::{
    cmp_by_date_to_today, cmp_ongoing_items, cmp_overdue_items, effective_event_datetime,
    event_is_ongoing, event_is_overdue, event_is_today, event_missing_start,
    overdue_event_datetime, parse_datetime_prefix, task_due_datetime, task_is_ongoing,
};

struct Hierarchy<'a> {
    expanded: &'a HashSet<TreeNodeId>,
    now: NaiveDateTime,
    next_change: Option<NaiveDateTime>,
    overdue: Vec<TreeRow>,
    ongoing: Vec<TreeRow>,
    today: Vec<TreeRow>,
    shortcuts: Vec<TreeRow>,
    canonical: Vec<TreeRow>,
}

impl AppState {
    /// Rebuild the visible tree, preserving selection across moves between sections.
    pub fn rebuild_rows(&mut self, preferred_selection: Option<TreeNodeId>) {
        let previous_id = preferred_selection.or_else(|| self.selected_row().map(|r| r.id.clone()));
        let mut tree = Hierarchy::new(&self.expanded, self.now);
        let mut containers = Vec::new();
        tree.events(&self.data.events, &mut containers);
        tree.projects(&self.data.projects, &mut containers);
        self.next_change = tree.next_change;
        self.rows = tree.scheduled_rows();
        self.rows.extend(containers);

        if let Some(target) = previous_id {
            let position = self.rows.iter().position(|r| r.id == target).or_else(|| {
                let entity = target.entity_ref()?;
                self.rows
                    .iter()
                    .position(|r| r.id.entity_ref() == Some(entity))
            });
            if let Some(pos) = position {
                self.selected_index = pos;
                return;
            }
        }
        self.selected_index = self.selected_index.min(self.rows.len().saturating_sub(1));
    }
}

impl<'a> Hierarchy<'a> {
    fn new(expanded: &'a HashSet<TreeNodeId>, now: NaiveDateTime) -> Self {
        Self {
            expanded,
            now,
            next_change: None,
            overdue: Vec::new(),
            ongoing: Vec::new(),
            today: Vec::new(),
            shortcuts: Vec::new(),
            canonical: Vec::new(),
        }
    }

    fn header(&self, kind: SectionKind, has_children: bool) -> TreeRow {
        let mut row = TreeRow::new(TreeNodeId::Section(kind), kind.label(), 0);
        row.expanded = self.expanded.contains(&row.id);
        row.has_children = has_children;
        row
    }

    fn events(&mut self, events: &[EventItem], out: &mut Vec<TreeRow>) {
        let mut header = self.header(SectionKind::Events, !events.is_empty());
        let mut undated = Vec::new();
        for event in events {
            let start = self.canonical.len();
            self.event(&[], event, header.expanded.then_some(1), true);
            if event_missing_start(event) {
                // Keep an expanded undated event and its children together when sorting.
                undated.push(self.canonical.split_off(start));
            }
        }
        header.summary = SectionSummary::MissingDates(undated.len() + self.shortcuts.len());
        let expanded = header.expanded;
        out.push(header);
        if expanded {
            undated.extend(self.shortcuts.drain(..).map(|row| vec![row]));
            undated.sort_by_cached_key(|group| group[0].name.to_lowercase());
            out.extend(undated.into_iter().flatten());
            out.append(&mut self.canonical);
        }
        self.shortcuts.clear();
    }

    fn projects(&mut self, projects: &[ProjectItem], out: &mut Vec<TreeRow>) {
        let mut header = self.header(SectionKind::Projects, !projects.is_empty());
        for project in projects {
            self.project(&[], project, header.expanded.then_some(1), true);
        }
        header.summary = SectionSummary::MissingDates(self.shortcuts.len());
        let expanded = header.expanded;
        out.push(header);
        if expanded {
            self.shortcuts
                .sort_by_cached_key(|row| row.name.to_lowercase());
            out.append(&mut self.shortcuts);
            out.append(&mut self.canonical);
        }
    }

    // A collapsed subtree contributes to icons and summaries even when it has no
    // visible rows. A completed subtree can be browsed but contributes no shortcuts.
    fn project(
        &mut self,
        parent: &[String],
        project: &ProjectItem,
        depth: Option<usize>,
        active: bool,
    ) -> bool {
        let mut path = parent.to_vec();
        path.push(project.slug.clone());
        let index = self.canonical.len();
        let child_depth = depth.and_then(|depth| {
            let entity = EntityRef::Project { path: path.clone() };
            let mut row = TreeRow::new(TreeNodeId::Entity(entity), &project.name, depth);
            row.done = project.done;
            row.has_children = !project.projects.is_empty()
                || !project.events.is_empty()
                || !project.tasks.is_empty();
            row.expanded = self.expanded.contains(&row.id);
            let expanded = row.expanded;
            self.canonical.push(row);
            expanded.then_some(depth + 1)
        });
        let active = active && !project.done;
        let mut has_tasks = project.tasks.iter().any(|t| !t.done);
        for child in &project.projects {
            has_tasks |= self.project(&path, child, child_depth, active);
        }
        for event in &project.events {
            has_tasks |= self.event(&path, event, child_depth, active) || !event.done;
        }
        self.tasks(
            &TaskOwner::Project(path),
            &[],
            &project.tasks,
            child_depth,
            active,
        );
        if depth.is_some() {
            self.canonical[index].has_active_tasks = has_tasks;
        }
        !project.done && has_tasks
    }

    fn event(
        &mut self,
        project_path: &[String],
        event: &EventItem,
        depth: Option<usize>,
        active: bool,
    ) -> bool {
        let active = active && !event.done;
        let entity = EntityRef::Event {
            project_path: project_path.to_vec(),
            slug: event.slug.clone(),
        };
        let mut row = TreeRow::new(TreeNodeId::Entity(entity), &event.name, depth.unwrap_or(1));
        row.done = event.done;
        row.ongoing = event_is_ongoing(event, self.now);
        row.has_children = !event.tasks.is_empty();
        row.has_active_tasks = event.tasks.iter().any(|t| !t.done);
        row.expanded = self.expanded.contains(&row.id);
        let has_tasks = !event.done && row.has_active_tasks;
        if active {
            let deadline = overdue_event_datetime(event);
            self.track(parse_datetime_prefix(&event.start));
            self.track_end(deadline);
            self.schedule(
                &row,
                deadline,
                event_is_overdue(event, self.now),
                event_is_today(event, self.now.date())
                    .then(|| effective_event_datetime(event, self.now.date()))
                    .flatten(),
            );
            if event_missing_start(event) {
                if project_path.is_empty() {
                    row.missing_date = true;
                } else {
                    self.shortcuts
                        .push(row.shortcut(TreeNodeId::InMissingDate, None));
                }
            }
        }
        let child_depth = depth.filter(|_| row.expanded).map(|d| d + 1);
        if depth.is_some() {
            self.canonical.push(row);
        }
        let owner = TaskOwner::Event {
            project_path: project_path.to_vec(),
            slug: event.slug.clone(),
        };
        self.tasks(&owner, &[], &event.tasks, child_depth, active);
        has_tasks
    }

    fn tasks(
        &mut self,
        owner: &TaskOwner,
        parent: &[String],
        tasks: &[TaskItem],
        depth: Option<usize>,
        active: bool,
    ) {
        for task in tasks {
            let active = active && !task.done;
            if !active && depth.is_none() {
                continue;
            }
            let mut path = parent.to_vec();
            path.push(task.slug.clone());
            let entity = EntityRef::Task {
                owner: owner.clone(),
                path: path.clone(),
            };
            let mut row = TreeRow::new(TreeNodeId::Entity(entity), &task.name, depth.unwrap_or(1));
            let deadline = task_due_datetime(&task.due, self.now.date());
            row.done = task.done;
            row.ongoing = task_is_ongoing(task);
            row.overdue = !row.done && !row.ongoing && deadline.is_some_and(|time| time < self.now);
            row.has_children = !task.subtasks.is_empty();
            row.has_active_tasks = task.subtasks.iter().any(|t| !t.done);
            row.expanded = self.expanded.contains(&row.id);
            if active {
                if !row.ongoing {
                    self.track_end(deadline);
                }
                self.schedule(
                    &row,
                    deadline,
                    row.overdue,
                    deadline.filter(|time| time.date() == self.now.date()),
                );
                if deadline.is_none() {
                    self.shortcuts
                        .push(row.shortcut(TreeNodeId::InMissingDate, None));
                }
            }
            let child_depth = depth.filter(|_| row.expanded).map(|d| d + 1);
            if depth.is_some() {
                self.canonical.push(row);
            }
            self.tasks(owner, &path, &task.subtasks, child_depth, active);
        }
    }

    fn track(&mut self, when: Option<NaiveDateTime>) {
        if let Some(when) = when
            && when > self.now
            && self.next_change.is_none_or(|next| when < next)
        {
            self.next_change = Some(when);
        }
    }

    fn track_end(&mut self, deadline: Option<NaiveDateTime>) {
        // Deadlines and event end times are inclusive through that second.
        self.track(deadline.and_then(|time| time.checked_add_signed(TimeDelta::seconds(1))));
    }

    fn schedule(
        &mut self,
        row: &TreeRow,
        deadline: Option<NaiveDateTime>,
        overdue: bool,
        today: Option<NaiveDateTime>,
    ) {
        if row.ongoing {
            self.ongoing
                .push(row.shortcut(TreeNodeId::InOngoing, deadline));
        } else if overdue {
            self.overdue
                .push(row.shortcut(TreeNodeId::InOverdue, deadline));
        } else if let Some(time) = today {
            self.today
                .push(row.shortcut(TreeNodeId::InTodays, Some(time)));
        }
    }

    fn scheduled_rows(mut self) -> Vec<TreeRow> {
        let mut rows = Vec::new();
        for (kind, items) in [
            (SectionKind::Overdue, &mut self.overdue),
            (SectionKind::Ongoing, &mut self.ongoing),
            (SectionKind::Todays, &mut self.today),
        ] {
            let mut header = TreeRow::new(TreeNodeId::Section(kind), kind.label(), 0);
            let expanded = self.expanded.contains(&header.id);
            header.expanded = expanded;
            header.has_children = !items.is_empty();
            let tasks = items
                .iter()
                .filter(|r| matches!(r.id.entity_ref(), Some(EntityRef::Task { .. })))
                .count();
            header.summary = SectionSummary::Items {
                tasks,
                events: items.len() - tasks,
            };
            rows.push(header);
            if expanded {
                items.sort_by(|left, right| {
                    let (a, b) = (left.scheduled_at, right.scheduled_at);
                    match kind {
                        SectionKind::Todays => {
                            cmp_by_date_to_today(a, &left.name, b, &right.name, self.now.date())
                        }
                        SectionKind::Ongoing => cmp_ongoing_items(a, &left.name, b, &right.name),
                        _ => cmp_overdue_items(a, &left.name, b, &right.name),
                    }
                });
                rows.append(items);
            }
        }
        rows
    }
}
