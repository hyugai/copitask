use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};

use anyhow::Result;
use chrono::{Local, NaiveDate, NaiveDateTime, Timelike};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::commands::{
    ParsedCommand, autocomplete_candidate, matching_commands, parse_command,
};
use crate::embedded_editor::EmbeddedEditor;
use crate::model::{
    EntityRef, EventItem, ProjectItem, SectionKind, StoreData, TaskItem, TaskOwner, TreeNodeId,
    TreeRow,
};
use crate::storage::{
    Storage, cmp_by_date_to_today, cmp_overdue_items, effective_event_datetime, event_is_ongoing,
    event_is_overdue, event_is_today, event_missing_start, overdue_event_datetime,
    parse_datetime_prefix, parse_frontmatter, slugify, task_is_due_today, task_is_ongoing,
    task_is_overdue, task_missing_due,
};
use crate::sync::{SyncEvent, SyncHandle, SyncStatus};
use crate::update::{self, UpdateInfo};

/// Modal interaction state matching the Vim-style workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppMode {
    Normal,
    Details,
    Command,
    FuzzySearch,
    Edit,
    ConfirmDelete { target: EntityRef, label: String },
}

/// Right-hand panel display mode (`Hidden`, `/details` read-only, or embedded `$EDITOR`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelMode {
    Hidden,
    Details,
    EmbeddedEditor,
}

/// Shared yank register used by `/details` (`y`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct YankRegister {
    pub text: String,
    pub linewise: bool,
}

/// A ranked item inside the floating `ff` fuzzy-search component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatch {
    pub name: String,
    pub breadcrumb: String,
    pub target: TreeNodeId,
    pub ancestors: Vec<TreeNodeId>,
    pub done: bool,
    pub score: usize,
}

/// Converts a character column offset into a UTF-8 byte offset within `line`.
fn byte_index(line: &str, char_col: usize) -> usize {
    line.char_indices()
        .nth(char_col)
        .map(|(i, _)| i)
        .unwrap_or(line.len())
}

/// Complete application state for `copitask`.
pub struct AppState {
    pub storage: Storage,
    pub data: StoreData,
    pub today: NaiveDate,
    pub now: NaiveDateTime,
    pub mode: AppMode,
    pub return_mode: AppMode,
    pub panel_mode: PanelMode,
    pub expanded: HashSet<TreeNodeId>,
    pub rows: Vec<TreeRow>,
    pub selected_index: usize,
    pub details_scroll: u16,
    pub command_input: String,
    pub command_cursor: usize,
    pub command_selected: usize,
    pub project_dest_selected: usize,
    pub fuzzy_input: String,
    pub fuzzy_cursor: usize,
    pub fuzzy_selected: usize,
    pub pending_f: bool,
    pub status_message: Option<(String, bool)>,
    pub pending_g: bool,
    pub pending_count: Option<usize>,
    pub pending_edit: Option<(EntityRef, PathBuf)>,
    pub embedded_editor: Option<EmbeddedEditor>,
    raw_markdown_cache: RefCell<Option<(EntityRef, String)>>,
    pub yank_register: YankRegister,
    pub sync_status: SyncStatus,
    pub sync: SyncHandle,
    pub available_update: Option<UpdateInfo>,
    pub show_update_popup: bool,
    pub update_dismissed: bool,
    pub pending_update: bool,
    update_rx: Option<Receiver<Option<UpdateInfo>>>,
    pub should_quit: bool,
}

impl AppState {
    pub fn load(storage: Storage) -> Result<Self> {
        Self::load_with_datetime(storage, Local::now().naive_local())
    }

    #[cfg(test)]
    pub fn load_with_date(storage: Storage, today: NaiveDate) -> Result<Self> {
        let now = today.and_hms_opt(0, 0, 0).expect("valid midnight");
        Self::load_with_datetime(storage, now)
    }

    pub fn load_with_datetime(storage: Storage, now: NaiveDateTime) -> Result<Self> {
        let today = now.date();
        let data = storage.load_all_with_date(today)?;
        let expanded = HashSet::new();

        let mut app = Self {
            storage,
            data,
            today,
            now,
            mode: AppMode::Normal,
            return_mode: AppMode::Normal,
            panel_mode: PanelMode::Hidden,
            expanded,
            rows: Vec::new(),
            selected_index: 0,
            details_scroll: 0,
            command_input: String::new(),
            command_cursor: 0,
            command_selected: 0,
            project_dest_selected: 0,
            fuzzy_input: String::new(),
            fuzzy_cursor: 0,
            fuzzy_selected: 0,
            pending_f: false,
            status_message: None,
            pending_g: false,
            pending_count: None,
            pending_edit: None,
            embedded_editor: None,
            raw_markdown_cache: RefCell::new(None),
            yank_register: YankRegister::default(),
            sync_status: SyncStatus::LocalOnly,
            sync: SyncHandle::inert(),
            available_update: None,
            show_update_popup: false,
            update_dismissed: false,
            pending_update: false,
            update_rx: None,
            should_quit: false,
        };
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Todays)));
        Ok(app)
    }

    /// Starts the implicit background Google Drive auto-sync worker.
    pub fn start_auto_sync(&mut self) {
        self.sync = SyncHandle::spawn(self.storage.root().to_path_buf());
    }

    /// Starts a non-blocking background check for newer commits on `main`.
    pub fn start_update_check(&mut self) {
        self.update_rx = Some(update::spawn_update_check());
    }

    /// Refreshes `self.now` / `self.today` from the local clock when the minute or date advances.
    pub fn refresh_clock(&mut self) {
        self.set_now(Local::now().naive_local());
    }

    /// Updates `self.now` (and `self.today`), rebuilding/reloading rows if the minute or date changed.
    pub fn set_now(&mut self, new_now: NaiveDateTime) {
        let date_changed = new_now.date() != self.today;
        let minute_changed =
            new_now.hour() != self.now.hour() || new_now.minute() != self.now.minute();
        if !date_changed && !minute_changed {
            return;
        }
        self.now = new_now;
        self.today = new_now.date();
        let preferred = self.selected_row().map(|r| r.id.clone());
        if date_changed {
            let _ = self.reload_from_disk(preferred);
        } else {
            self.rebuild_rows(preferred);
        }
    }

    /// Polls the background `main` update check and triggers the pop-up notification when ready.
    pub fn poll_update_check(&mut self) {
        let Some(rx) = self.update_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(Some(info)) => {
                self.set_available_update(info);
                self.update_rx = None;
            }
            Ok(None) | Err(TryRecvError::Disconnected) => {
                self.update_rx = None;
            }
            Err(TryRecvError::Empty) => {}
        }
    }

    pub fn set_available_update(&mut self, info: UpdateInfo) {
        self.available_update = Some(info);
        if !self.update_dismissed && !matches!(self.mode, AppMode::Edit) {
            self.show_update_popup = true;
        }
    }

    /// Applies any pending background sync status or remote file updates.
    pub fn poll_sync_events(&mut self) {
        for event in self.sync.drain_events() {
            match event {
                SyncEvent::Status(status) => {
                    self.sync_status = status;
                }
                SyncEvent::AuthMessage { message, is_error } => {
                    self.set_status(message, is_error);
                }
                SyncEvent::PulledUpdates { pulled, conflicts } => {
                    let preferred = self.selected_row().map(|r| r.id.clone());
                    let _ = self.reload_from_disk(preferred);
                    if conflicts > 0 {
                        self.set_status(
                            format!("Auto-synced with {conflicts} conflict copy(s)"),
                            true,
                        );
                    } else if pulled > 0 {
                        self.set_status("Auto-synced updates from Google Drive", false);
                    }
                }
            }
        }
    }

    pub fn selected_row(&self) -> Option<&TreeRow> {
        self.rows.get(self.selected_index)
    }

    pub fn selected_entity(&self) -> Option<&EntityRef> {
        self.selected_row().and_then(|r| r.id.entity_ref())
    }

    pub fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_message = Some((msg.into(), is_error));
    }

    pub fn clear_status(&mut self) {
        self.status_message = None;
    }

    /// Rebuilds the flattened visible tree rows while trying to preserve selection.
    pub fn rebuild_rows(&mut self, preferred_selection: Option<TreeNodeId>) {
        let previous_id = preferred_selection.or_else(|| self.selected_row().map(|r| r.id.clone()));
        let mut rows = Vec::new();

        // 1. overdue section
        let overdue_id = TreeNodeId::Section(SectionKind::Overdue);
        let overdue_items = self.collect_overdue_tasks();
        let overdue_expanded = self.expanded.contains(&overdue_id);
        rows.push(TreeRow {
            id: overdue_id,
            name: SectionKind::Overdue.label().to_string(),
            depth: 0,
            has_children: !overdue_items.is_empty(),
            expanded: overdue_expanded,
            done: false,
            ongoing: false,
            overdue: false,
        });
        if overdue_expanded {
            for (entity_ref, name) in overdue_items {
                rows.push(TreeRow {
                    id: TreeNodeId::InOverdue(entity_ref),
                    name,
                    depth: 1,
                    has_children: false,
                    expanded: false,
                    done: false,
                    ongoing: false,
                    overdue: true,
                });
            }
        }

        // 2. ongoing section (in-progress events and tasks)
        let ongoing_id = TreeNodeId::Section(SectionKind::Ongoing);
        let ongoing_items = self.collect_ongoing_tasks();
        let ongoing_expanded = self.expanded.contains(&ongoing_id);
        rows.push(TreeRow {
            id: ongoing_id,
            name: SectionKind::Ongoing.label().to_string(),
            depth: 0,
            has_children: !ongoing_items.is_empty(),
            expanded: ongoing_expanded,
            done: false,
            ongoing: false,
            overdue: false,
        });
        if ongoing_expanded {
            for (entity_ref, name) in ongoing_items {
                rows.push(TreeRow {
                    id: TreeNodeId::InOngoing(entity_ref),
                    name,
                    depth: 1,
                    has_children: false,
                    expanded: false,
                    done: false,
                    ongoing: true,
                    overdue: false,
                });
            }
        }

        // 3. today section
        let todays_id = TreeNodeId::Section(SectionKind::Todays);
        let todays_items = self.collect_todays_items();
        let todays_expanded = self.expanded.contains(&todays_id);
        rows.push(TreeRow {
            id: todays_id,
            name: SectionKind::Todays.label().to_string(),
            depth: 0,
            has_children: !todays_items.is_empty(),
            expanded: todays_expanded,
            done: false,
            ongoing: false,
            overdue: false,
        });
        if todays_expanded {
            for (entity_ref, name) in todays_items {
                rows.push(TreeRow {
                    id: TreeNodeId::InTodays(entity_ref),
                    name,
                    depth: 1,
                    has_children: false,
                    expanded: false,
                    done: false,
                    ongoing: false,
                    overdue: false,
                });
            }
        }

        // 3. events section
        let events_id = TreeNodeId::Section(SectionKind::Events);
        let events_expanded = self.expanded.contains(&events_id);
        let mut missing_event_tasks: Vec<(EntityRef, String)> = Vec::new();
        for event in &self.data.events {
            if event.done {
                continue;
            }
            let owner = TaskOwner::Event {
                project_path: Vec::new(),
                slug: event.slug.clone(),
            };
            collect_missing_date_tasks_in(&owner, &[], &event.tasks, &mut missing_event_tasks);
        }
        rows.push(TreeRow {
            id: events_id,
            name: SectionKind::Events.label().to_string(),
            depth: 0,
            has_children: !self.data.events.is_empty() || !missing_event_tasks.is_empty(),
            expanded: events_expanded,
            done: false,
            ongoing: false,
            overdue: false,
        });
        if events_expanded {
            enum EventTopItem<'a> {
                UndatedEvent(&'a EventItem),
                UndatedTask(EntityRef, String),
            }
            let mut top_undated: Vec<EventTopItem<'_>> = self
                .data
                .events
                .iter()
                .filter(|e| event_missing_start(e))
                .map(EventTopItem::UndatedEvent)
                .chain(
                    missing_event_tasks
                        .into_iter()
                        .map(|(entity, name)| EventTopItem::UndatedTask(entity, name)),
                )
                .collect();
            top_undated.sort_by(|a, b| {
                let name_a = match a {
                    EventTopItem::UndatedEvent(e) => e.name.as_str(),
                    EventTopItem::UndatedTask(_, n) => n.as_str(),
                };
                let name_b = match b {
                    EventTopItem::UndatedEvent(e) => e.name.as_str(),
                    EventTopItem::UndatedTask(_, n) => n.as_str(),
                };
                name_a.to_lowercase().cmp(&name_b.to_lowercase())
            });

            for item in top_undated {
                match item {
                    EventTopItem::UndatedEvent(event) => {
                        self.push_event_rows(&[], event, 1, &mut rows);
                    }
                    EventTopItem::UndatedTask(entity_ref, name) => {
                        let ongoing = self.entity_ongoing_status(&entity_ref);
                        rows.push(TreeRow {
                            id: TreeNodeId::InMissingDate(entity_ref),
                            name,
                            depth: 1,
                            has_children: false,
                            expanded: false,
                            done: false,
                            ongoing,
                            overdue: false,
                        });
                    }
                }
            }

            for event in &self.data.events {
                if !event_missing_start(event) {
                    self.push_event_rows(&[], event, 1, &mut rows);
                }
            }
        }

        // 4. projects section
        let projects_id = TreeNodeId::Section(SectionKind::Projects);
        let projects_expanded = self.expanded.contains(&projects_id);
        let mut missing_project_tasks: Vec<(EntityRef, String)> = Vec::new();
        collect_missing_project_tasks_in(
            &[],
            &self.data.projects,
            &mut missing_project_tasks,
        );
        missing_project_tasks.sort_by_key(|a| a.1.to_lowercase());
        rows.push(TreeRow {
            id: projects_id,
            name: SectionKind::Projects.label().to_string(),
            depth: 0,
            has_children: !self.data.projects.is_empty() || !missing_project_tasks.is_empty(),
            expanded: projects_expanded,
            done: false,
            ongoing: false,
            overdue: false,
        });
        if projects_expanded {
            for (entity_ref, name) in missing_project_tasks {
                let ongoing = self.entity_ongoing_status(&entity_ref);
                rows.push(TreeRow {
                    id: TreeNodeId::InMissingDate(entity_ref),
                    name,
                    depth: 1,
                    has_children: false,
                    expanded: false,
                    done: false,
                    ongoing,
                    overdue: false,
                });
            }
            for project in &self.data.projects {
                self.push_project_rows(Vec::new(), project, 1, &mut rows);
            }
        }

        self.rows = rows;
        if self.rows.is_empty() {
            self.selected_index = 0;
            return;
        }

        if let Some(target) = previous_id {
            if let Some(pos) = self.rows.iter().position(|r| r.id == target) {
                self.selected_index = pos;
                return;
            }
            if let Some(target_entity) = target.entity_ref()
                && let Some(pos) = self
                    .rows
                    .iter()
                    .position(|r| r.id.entity_ref() == Some(target_entity))
            {
                self.selected_index = pos;
                return;
            }
        }

        self.selected_index = self.selected_index.min(self.rows.len() - 1);
    }

    fn push_project_rows(
        &self,
        mut parent_path: Vec<String>,
        project: &ProjectItem,
        depth: usize,
        out: &mut Vec<TreeRow>,
    ) {
        parent_path.push(project.slug.clone());
        let project_id = TreeNodeId::Entity(EntityRef::Project {
            path: parent_path.clone(),
        });
        let project_expanded = self.expanded.contains(&project_id);
        out.push(TreeRow {
            id: project_id,
            name: project.name.clone(),
            depth,
            has_children: !project.projects.is_empty()
                || !project.events.is_empty()
                || !project.tasks.is_empty(),
            expanded: project_expanded,
            done: project.done,
            ongoing: false,
            overdue: false,
        });
        if project_expanded {
            for sub in &project.projects {
                self.push_project_rows(parent_path.clone(), sub, depth + 1, out);
            }
            for event in &project.events {
                self.push_event_rows(&parent_path, event, depth + 1, out);
            }
            let owner = TaskOwner::Project(parent_path);
            for task in &project.tasks {
                self.push_task_rows(&owner, Vec::new(), task, depth + 1, out);
            }
        }
    }

    fn push_event_rows(
        &self,
        project_path: &[String],
        event: &EventItem,
        depth: usize,
        out: &mut Vec<TreeRow>,
    ) {
        let event_id = TreeNodeId::Entity(EntityRef::Event {
            project_path: project_path.to_vec(),
            slug: event.slug.clone(),
        });
        let event_expanded = self.expanded.contains(&event_id);
        out.push(TreeRow {
            id: event_id,
            name: event.name.clone(),
            depth,
            has_children: !event.tasks.is_empty(),
            expanded: event_expanded,
            done: event.done,
            ongoing: event_is_ongoing(event, self.now),
            overdue: false,
        });
        if event_expanded {
            let owner = TaskOwner::Event {
                project_path: project_path.to_vec(),
                slug: event.slug.clone(),
            };
            for task in &event.tasks {
                self.push_task_rows(&owner, Vec::new(), task, depth + 1, out);
            }
        }
    }

    fn push_task_rows(
        &self,
        owner: &TaskOwner,
        mut parent_path: Vec<String>,
        task: &TaskItem,
        depth: usize,
        out: &mut Vec<TreeRow>,
    ) {
        parent_path.push(task.slug.clone());
        let id = TreeNodeId::Entity(EntityRef::Task {
            owner: owner.clone(),
            path: parent_path.clone(),
        });
        let expanded = self.expanded.contains(&id);
        out.push(TreeRow {
            id,
            name: task.name.clone(),
            depth,
            has_children: !task.subtasks.is_empty(),
            expanded,
            done: task.done,
            ongoing: task.ongoing,
            overdue: !task.ongoing && task_is_overdue(task, self.now),
        });
        if expanded {
            for sub in &task.subtasks {
                self.push_task_rows(owner, parent_path.clone(), sub, depth + 1, out);
            }
        }
    }

    pub fn collect_todays_items(&self) -> Vec<(EntityRef, String)> {
        let mut items: Vec<(Option<NaiveDateTime>, EntityRef, String)> = Vec::new();
        collect_matching_events_and_tasks(
            &[],
            &self.data.events,
            self.now,
            |e, now| !event_is_ongoing(e, now) && event_is_today(e, now.date()) && !event_is_overdue(e, now),
            |e, now| effective_event_datetime(e, now.date()),
            |t, now| !t.ongoing && task_is_due_today(t, now.date()) && !task_is_overdue(t, now),
            &mut items,
        );
        collect_matching_project_items(
            &[],
            &self.data.projects,
            self.now,
            |e, now| !event_is_ongoing(e, now) && event_is_today(e, now.date()) && !event_is_overdue(e, now),
            |e, now| effective_event_datetime(e, now.date()),
            |t, now| !t.ongoing && task_is_due_today(t, now.date()) && !task_is_overdue(t, now),
            &mut items,
        );
        items.sort_by(|a, b| cmp_by_date_to_today(a.0, &a.2, b.0, &b.2, self.today));
        items
            .into_iter()
            .map(|(_, entity, name)| (entity, name))
            .collect()
    }

    pub fn collect_ongoing_tasks(&self) -> Vec<(EntityRef, String)> {
        let mut items: Vec<(Option<NaiveDateTime>, EntityRef, String)> = Vec::new();
        collect_matching_events_and_tasks(
            &[],
            &self.data.events,
            self.now,
            |e, now| event_is_ongoing(e, now),
            |e, _| overdue_event_datetime(e),
            |t, _| task_is_ongoing(t),
            &mut items,
        );
        collect_matching_project_items(
            &[],
            &self.data.projects,
            self.now,
            |e, now| event_is_ongoing(e, now),
            |e, _| overdue_event_datetime(e),
            |t, _| task_is_ongoing(t),
            &mut items,
        );
        items.sort_by(|a, b| cmp_overdue_items(a.0, &a.2, b.0, &b.2));
        items
            .into_iter()
            .map(|(_, entity, name)| (entity, name))
            .collect()
    }

    pub fn collect_overdue_tasks(&self) -> Vec<(EntityRef, String)> {
        let mut items: Vec<(Option<NaiveDateTime>, EntityRef, String)> = Vec::new();
        collect_matching_events_and_tasks(
            &[],
            &self.data.events,
            self.now,
            |e, now| !event_is_ongoing(e, now) && event_is_overdue(e, now),
            |e, _| overdue_event_datetime(e),
            |t, now| !t.ongoing && task_is_overdue(t, now),
            &mut items,
        );
        collect_matching_project_items(
            &[],
            &self.data.projects,
            self.now,
            |e, now| !event_is_ongoing(e, now) && event_is_overdue(e, now),
            |e, _| overdue_event_datetime(e),
            |t, now| !t.ongoing && task_is_overdue(t, now),
            &mut items,
        );
        items.sort_by(|a, b| cmp_overdue_items(a.0, &a.2, b.0, &b.2));
        items
            .into_iter()
            .map(|(_, entity, name)| (entity, name))
            .collect()
    }

    pub fn reload_from_disk(&mut self, preferred_selection: Option<TreeNodeId>) -> Result<()> {
        self.data = self.storage.load_all_with_date(self.today)?;
        self.raw_markdown_cache.borrow_mut().take();
        self.rebuild_rows(preferred_selection);
        Ok(())
    }

    pub fn find_event(&self, project_path: &[String], slug: &str) -> Option<&EventItem> {
        self.events_at(project_path)
            .iter()
            .find(|e| e.slug == slug)
    }

    fn events_at(&self, project_path: &[String]) -> &[EventItem] {
        if project_path.is_empty() {
            &self.data.events
        } else {
            self.find_project(project_path)
                .map(|p| p.events.as_slice())
                .unwrap_or(&[])
        }
    }

    pub fn find_project(&self, path: &[String]) -> Option<&ProjectItem> {
        let mut current_list = &self.data.projects;
        let mut found: Option<&ProjectItem> = None;
        for slug in path {
            let item = current_list.iter().find(|p| p.slug == *slug)?;
            found = Some(item);
            current_list = &item.projects;
        }
        found
    }

    pub fn find_task(&self, owner: &TaskOwner, path: &[String]) -> Option<&TaskItem> {
        let mut current_list = match owner {
            TaskOwner::Event { project_path, slug } => &self.find_event(project_path, slug)?.tasks,
            TaskOwner::Project(proj_path) => &self.find_project(proj_path)?.tasks,
        };
        let mut found: Option<&TaskItem> = None;
        for slug in path {
            let item = current_list.iter().find(|t| t.slug == *slug)?;
            found = Some(item);
            current_list = &item.subtasks;
        }
        found
    }

    /// Returns display name and file path for an `EntityRef` (without reading Markdown into RAM).
    pub fn entity_details(&self, entity: &EntityRef) -> Option<(&str, &PathBuf)> {
        match entity {
            EntityRef::Event { project_path, slug } => self
                .find_event(project_path, slug)
                .map(|e| (e.name.as_str(), &e.file_path)),
            EntityRef::Project { path } => self
                .find_project(path)
                .map(|p| (p.name.as_str(), &p.file_path)),
            EntityRef::Task { owner, path } => self
                .find_task(owner, path)
                .map(|t| (t.name.as_str(), &t.file_path)),
        }
    }

    /// Lazy-loads the raw Markdown file for `entity` on demand, caching only the most recent one
    /// so `/details` stays fast without keeping every document resident in RAM.
    pub fn entity_markdown(&self, entity: &EntityRef) -> Option<String> {
        if let Some((cached_ref, cached_md)) = self.raw_markdown_cache.borrow().as_ref()
            && cached_ref == entity
        {
            return Some(cached_md.clone());
        }
        let (_, path) = self.entity_details(entity)?;
        let raw = std::fs::read_to_string(path).ok()?;
        *self.raw_markdown_cache.borrow_mut() = Some((entity.clone(), raw.clone()));
        Some(raw)
    }

    fn entity_done_status(&self, entity: &EntityRef) -> Option<bool> {
        match entity {
            EntityRef::Event { project_path, slug } => {
                self.find_event(project_path, slug).map(|e| e.done)
            }
            EntityRef::Project { path } => self.find_project(path).map(|p| p.done),
            EntityRef::Task { owner, path } => self.find_task(owner, path).map(|t| t.done),
        }
    }

    /// Returns a human-readable path breadcrumb for the status bar.
    pub fn target_breadcrumb(&self) -> String {
        let Some(row) = self.selected_row() else {
            return "none".to_string();
        };
        match &row.id {
            TreeNodeId::Section(sec) => sec.label().to_string(),
            TreeNodeId::InTodays(entity) => {
                format!(
                    "{} > {}",
                    SectionKind::Todays.label(),
                    self.entity_breadcrumb(entity)
                )
            }
            TreeNodeId::InOngoing(entity) => {
                format!(
                    "{} > {}",
                    SectionKind::Ongoing.label(),
                    self.entity_breadcrumb(entity)
                )
            }
            TreeNodeId::InOverdue(entity) => {
                format!(
                    "{} > {}",
                    SectionKind::Overdue.label(),
                    self.entity_breadcrumb(entity)
                )
            }
            TreeNodeId::InMissingDate(entity) | TreeNodeId::Entity(entity) => {
                self.entity_breadcrumb(entity)
            }
        }
    }

    fn entity_breadcrumb(&self, entity: &EntityRef) -> String {
        match entity {
            EntityRef::Event { project_path, slug } => {
                let name = self
                    .find_event(project_path, slug)
                    .map(|e| e.name.as_str())
                    .unwrap_or(slug);
                if project_path.is_empty() {
                    format!("events > {name}")
                } else {
                    let parent = self.entity_breadcrumb(&EntityRef::Project {
                        path: project_path.clone(),
                    });
                    format!("{parent} > {name}")
                }
            }
            EntityRef::Project { path } => {
                let mut parts = vec!["projects".to_string()];
                let mut list = &self.data.projects;
                for slug in path {
                    if let Some(proj) = list.iter().find(|p| p.slug == *slug) {
                        parts.push(proj.name.clone());
                        list = &proj.projects;
                    } else {
                        parts.push(slug.clone());
                        break;
                    }
                }
                parts.join(" > ")
            }
            EntityRef::Task { owner, path } => {
                let mut parts = Vec::new();
                let owner_tasks = match owner {
                    TaskOwner::Event { project_path, slug } => {
                        if project_path.is_empty() {
                            parts.push("events".to_string());
                        } else {
                            parts.push(self.entity_breadcrumb(&EntityRef::Project {
                                path: project_path.clone(),
                            }));
                        }
                        if let Some(e) = self.find_event(project_path, slug) {
                            parts.push(e.name.clone());
                            Some(&e.tasks)
                        } else {
                            parts.push(slug.clone());
                            None
                        }
                    }
                    TaskOwner::Project(proj_path) => {
                        parts.push("projects".to_string());
                        let mut list = &self.data.projects;
                        let mut last_tasks = None;
                        for (idx, slug) in proj_path.iter().enumerate() {
                            if let Some(proj) = list.iter().find(|p| p.slug == *slug) {
                                parts.push(proj.name.clone());
                                list = &proj.projects;
                                if idx + 1 == proj_path.len() {
                                    last_tasks = Some(&proj.tasks);
                                }
                            } else {
                                parts.push(slug.clone());
                                break;
                            }
                        }
                        last_tasks
                    }
                };
                if let Some(tasks) = owner_tasks {
                    let mut list = tasks;
                    for slug in path {
                        if let Some(task) = list.iter().find(|t| t.slug == *slug) {
                            parts.push(task.name.clone());
                            list = &task.subtasks;
                        } else {
                            parts.push(slug.clone());
                            break;
                        }
                    }
                } else {
                    parts.extend(path.iter().cloned());
                }
                parts.join(" > ")
            }
        }
    }

    fn focus_mode(&self) -> AppMode {
        if self.panel_mode == PanelMode::Details && self.return_mode == AppMode::Details {
            AppMode::Details
        } else {
            AppMode::Normal
        }
    }

    /// Handles a keyboard event according to the active `AppMode`.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if self.show_update_popup {
            match key.code {
                KeyCode::Enter
                | KeyCode::Char('y')
                | KeyCode::Char('Y')
                | KeyCode::Char('u')
                | KeyCode::Char('U') => {
                    self.show_update_popup = false;
                    self.pending_update = true;
                    self.should_quit = true;
                }
                KeyCode::Esc
                | KeyCode::Char('n')
                | KeyCode::Char('N')
                | KeyCode::Char('d')
                | KeyCode::Char('D')
                | KeyCode::Char('q') => {
                    self.show_update_popup = false;
                    self.update_dismissed = true;
                }
                _ => {}
            }
            return;
        }

        match self.mode.clone() {
            AppMode::Normal => self.handle_normal_key(key),
            AppMode::Details => self.handle_details_key(key),
            AppMode::Command => self.handle_command_key(key),
            AppMode::FuzzySearch => self.handle_fuzzy_key(key),
            AppMode::Edit => {
                if let Some(editor) = self.embedded_editor.as_mut() {
                    editor.send_key(key);
                }
            }
            AppMode::ConfirmDelete { target, label } => {
                self.handle_confirm_delete_key(key, target, label)
            }
        }
    }

    fn handle_normal_key(&mut self, key: KeyEvent) {
        let code = key.code;
        let mods = key.modifiers;

        if let (KeyCode::Char(ch @ '0'..='9'), KeyModifiers::NONE) = (code, mods) {
            if ch != '0' || self.pending_count.is_some() {
                let digit = (ch as u8 - b'0') as usize;
                let next = self
                    .pending_count
                    .unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add(digit)
                    .min(isize::MAX as usize);
                self.pending_count = Some(next);
                self.pending_g = false;
            } else {
                self.pending_g = false;
            }
            return;
        }

        let count = self.pending_count.take();
        if code != KeyCode::Char('g') {
            self.pending_g = false;
        }
        if code != KeyCode::Char('f') {
            self.pending_f = false;
        }

        match (code, mods) {
            (KeyCode::Char('j'), KeyModifiers::NONE) | (KeyCode::Down, _) => {
                self.move_selection(count.unwrap_or(1) as isize);
            }
            (KeyCode::Char('k'), KeyModifiers::NONE) | (KeyCode::Up, _) => {
                self.move_selection(-(count.unwrap_or(1) as isize));
            }
            (KeyCode::Char('l'), KeyModifiers::NONE)
            | (KeyCode::Right, _)
            | (KeyCode::Enter, _) => {
                self.expand_or_toggle_selected(code == KeyCode::Enter);
            }
            (KeyCode::Char('h'), KeyModifiers::NONE) | (KeyCode::Left, _) => {
                self.collapse_or_parent();
            }
            (KeyCode::Char('g'), KeyModifiers::NONE) => {
                if self.pending_g {
                    self.selected_index = 0;
                    self.details_scroll = 0;
                    self.pending_g = false;
                } else {
                    self.pending_g = true;
                }
            }
            (KeyCode::Char('G'), KeyModifiers::SHIFT) | (KeyCode::Char('G'), KeyModifiers::NONE) => {
                if !self.rows.is_empty() {
                    self.selected_index = match count {
                        Some(line) => line.saturating_sub(1).min(self.rows.len() - 1),
                        None => self.rows.len() - 1,
                    };
                    self.details_scroll = 0;
                }
            }
            (KeyCode::Char('d'), KeyModifiers::CONTROL) | (KeyCode::PageDown, _)
                if self.panel_mode == PanelMode::Details =>
            {
                self.details_scroll = self.details_scroll.saturating_add(5);
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) | (KeyCode::PageUp, _)
                if self.panel_mode == PanelMode::Details =>
            {
                self.details_scroll = self.details_scroll.saturating_sub(5);
            }
            (KeyCode::Tab, _) if self.panel_mode == PanelMode::Details => {
                self.mode = AppMode::Details;
                self.pending_g = false;
                self.clear_status();
            }
            (KeyCode::Esc, _) if self.panel_mode == PanelMode::Details => {
                self.panel_mode = PanelMode::Hidden;
                self.details_scroll = 0;
                self.pending_g = false;
                self.clear_status();
            }
            (KeyCode::Char('/'), KeyModifiers::NONE) => {
                self.enter_command_mode("/");
            }
            (KeyCode::Char('f'), KeyModifiers::NONE) => {
                if self.pending_f {
                    self.enter_fuzzy_search();
                } else {
                    self.pending_f = true;
                }
            }
            (KeyCode::Char('q'), KeyModifiers::NONE) => {
                self.should_quit = true;
            }
            _ => {}
        }
    }

    fn handle_details_key(&mut self, key: KeyEvent) {
        let code = key.code;
        let mods = key.modifiers;

        if code != KeyCode::Char('g') {
            self.pending_g = false;
        }

        match (code, mods) {
            (KeyCode::Char('j'), KeyModifiers::NONE) | (KeyCode::Down, _) => {
                self.details_scroll = self.details_scroll.saturating_add(1);
            }
            (KeyCode::Char('k'), KeyModifiers::NONE) | (KeyCode::Up, _) => {
                self.details_scroll = self.details_scroll.saturating_sub(1);
            }
            (KeyCode::Char('d'), KeyModifiers::CONTROL) | (KeyCode::PageDown, _) => {
                self.details_scroll = self.details_scroll.saturating_add(5);
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) | (KeyCode::PageUp, _) => {
                self.details_scroll = self.details_scroll.saturating_sub(5);
            }
            (KeyCode::Char('g'), KeyModifiers::NONE) => {
                if self.pending_g {
                    self.details_scroll = 0;
                    self.pending_g = false;
                } else {
                    self.pending_g = true;
                }
            }
            (KeyCode::Char('G'), KeyModifiers::SHIFT) | (KeyCode::Char('G'), KeyModifiers::NONE) => {
                self.details_scroll = u16::MAX;
            }
            (KeyCode::Char('y'), KeyModifiers::NONE) => {
                self.yank_selected_details();
            }
            (KeyCode::Char('/'), KeyModifiers::NONE) => {
                self.enter_command_mode("/");
            }
            (KeyCode::Tab, _) | (KeyCode::Char('h'), KeyModifiers::NONE) | (KeyCode::Left, _) => {
                self.mode = AppMode::Normal;
                self.pending_g = false;
                self.clear_status();
            }
            (KeyCode::Esc, _) | (KeyCode::Char('q'), KeyModifiers::NONE) => {
                self.panel_mode = PanelMode::Hidden;
                self.mode = AppMode::Normal;
                self.details_scroll = 0;
                self.pending_g = false;
                self.clear_status();
            }
            _ => {}
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let max_idx = self.rows.len() - 1;
        let next = if delta < 0 {
            self.selected_index.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected_index
                .saturating_add(delta as usize)
                .min(max_idx)
        };
        if next != self.selected_index {
            self.selected_index = next;
            self.details_scroll = 0;
        }
    }

    fn expand_or_toggle_selected(&mut self, toggle_if_open: bool) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        if !row.has_children {
            return;
        }
        if self.expanded.contains(&row.id) {
            if toggle_if_open {
                self.expanded.remove(&row.id);
                self.rebuild_rows(Some(row.id));
            }
        } else {
            self.expanded.insert(row.id.clone());
            self.rebuild_rows(Some(row.id));
        }
    }

    fn collapse_or_parent(&mut self) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        if row.has_children && self.expanded.contains(&row.id) {
            self.expanded.remove(&row.id);
            self.rebuild_rows(Some(row.id));
            return;
        }
        if row.depth == 0 {
            return;
        }
        for idx in (0..self.selected_index).rev() {
            if self.rows[idx].depth < row.depth {
                self.selected_index = idx;
                self.details_scroll = 0;
                break;
            }
        }
    }

    fn enter_command_mode(&mut self, initial: &str) {
        self.return_mode = match self.mode {
            AppMode::Details => AppMode::Details,
            _ => AppMode::Normal,
        };
        self.mode = AppMode::Command;
        self.command_input = initial.to_string();
        self.command_cursor = self.command_input.chars().count();
        self.command_selected = 0;
        self.project_dest_selected = 0;
        self.clear_status();
    }

    /// Returns true when the command input is currently accepting arguments for `/project` or `/task`.
    pub fn is_path_command_input(&self) -> bool {
        let trimmed = self.command_input.trim_start();
        let Some((cmd, _)) = trimmed.split_once(char::is_whitespace) else {
            return false;
        };
        cmd.eq_ignore_ascii_case("/project")
            || cmd.eq_ignore_ascii_case("/event")
            || cmd.eq_ignore_ascii_case("/task")
    }

    /// Resolves a sequence of project path segments (matching `slug` or `name` case-insensitively)
    /// against `self.data.projects`, returning canonical slugs if every segment exists.
    fn resolve_project_path(&self, segments: &[&str]) -> Option<Vec<String>> {
        let mut current: &[ProjectItem] = &self.data.projects;
        let mut resolved = Vec::with_capacity(segments.len());
        for seg in segments {
            let found = current
                .iter()
                .find(|p| p.slug.eq_ignore_ascii_case(seg) || p.name.eq_ignore_ascii_case(seg))?;
            resolved.push(found.slug.clone());
            current = &found.projects;
        }
        Some(resolved)
    }

    /// Returns the base project path for `/project <name>` or `/event <name>` when no `/`
    /// path separator is given: the selected project itself, or the owning project if a
    /// project event or project task/subtask is selected (including via `Today` or
    /// missing-date symlinks). Otherwise returns root (`Vec::new()`).
    fn current_project_scope(&self) -> Vec<String> {
        match self.selected_row().map(|r| &r.id) {
            Some(
                TreeNodeId::Entity(EntityRef::Project { path })
                | TreeNodeId::InTodays(EntityRef::Project { path })
                | TreeNodeId::Entity(EntityRef::Event {
                    project_path: path, ..
                })
                | TreeNodeId::InTodays(EntityRef::Event {
                    project_path: path, ..
                })
                | TreeNodeId::InMissingDate(EntityRef::Event {
                    project_path: path, ..
                })
                | TreeNodeId::Entity(EntityRef::Task {
                    owner: TaskOwner::Project(path),
                    ..
                })
                | TreeNodeId::InTodays(EntityRef::Task {
                    owner: TaskOwner::Project(path),
                    ..
                })
                | TreeNodeId::InMissingDate(EntityRef::Task {
                    owner: TaskOwner::Project(path),
                    ..
                })
                | TreeNodeId::Entity(EntityRef::Task {
                    owner: TaskOwner::Event {
                        project_path: path, ..
                    },
                    ..
                })
                | TreeNodeId::InTodays(EntityRef::Task {
                    owner: TaskOwner::Event {
                        project_path: path, ..
                    },
                    ..
                })
                | TreeNodeId::InMissingDate(EntityRef::Task {
                    owner: TaskOwner::Event {
                        project_path: path, ..
                    },
                    ..
                }),
            ) => path.clone(),
            _ => Vec::new(),
        }
    }

    /// Returns the base `(TaskOwner, task_path, due_today)` scope for `/task` based on the
    /// currently selected tree row. For `Today` header, points at `inbox` (even if not yet on disk).
    fn current_task_scope(&self) -> Option<(TaskOwner, Vec<String>, bool)> {
        match self.selected_row().map(|r| &r.id) {
            Some(TreeNodeId::Section(SectionKind::Todays)) => {
                Some((TaskOwner::Project(vec!["inbox".to_string()]), Vec::new(), true))
            }
            Some(TreeNodeId::InTodays(entity)) => match entity {
                EntityRef::Event { project_path, slug } => Some((
                    TaskOwner::Event {
                        project_path: project_path.clone(),
                        slug: slug.clone(),
                    },
                    Vec::new(),
                    true,
                )),
                EntityRef::Project { path } => {
                    Some((TaskOwner::Project(path.clone()), Vec::new(), true))
                }
                EntityRef::Task { owner, path } => Some((owner.clone(), path.clone(), true)),
            },
            Some(TreeNodeId::Entity(entity) | TreeNodeId::InMissingDate(entity)) => match entity {
                EntityRef::Event { project_path, slug } => Some((
                    TaskOwner::Event {
                        project_path: project_path.clone(),
                        slug: slug.clone(),
                    },
                    Vec::new(),
                    false,
                )),
                EntityRef::Project { path } => {
                    Some((TaskOwner::Project(path.clone()), Vec::new(), false))
                }
                EntityRef::Task { owner, path } => Some((owner.clone(), path.clone(), false)),
            },
            _ => None,
        }
    }

    /// Walks `segments` starting from global root (`projects` + `events`) for `/task`.
    /// Level 0 matches a top-level project (preferred) or event.
    /// Once inside a project (with empty `task_path`), segments traverse nested sub-projects,
    /// project-nested events, or direct tasks. Once inside a task or event, segments traverse tasks/subtasks only.
    fn resolve_task_path_from_root(&self, segments: &[&str]) -> Option<(TaskOwner, Vec<String>)> {
        let (&first, rest) = segments.split_first()?;
        let mut cur_owner = if let Some(proj) = self
            .data
            .projects
            .iter()
            .find(|p| p.slug.eq_ignore_ascii_case(first) || p.name.eq_ignore_ascii_case(first))
        {
            TaskOwner::Project(vec![proj.slug.clone()])
        } else if let Some(ev) = self
            .data
            .events
            .iter()
            .find(|e| e.slug.eq_ignore_ascii_case(first) || e.name.eq_ignore_ascii_case(first))
        {
            TaskOwner::Event {
                project_path: Vec::new(),
                slug: ev.slug.clone(),
            }
        } else {
            return None;
        };
        let mut cur_task_path: Vec<String> = Vec::new();

        for seg in rest {
            if cur_task_path.is_empty() {
                match &cur_owner {
                    TaskOwner::Project(proj_path) => {
                        let proj = self.find_project(proj_path)?;
                        if let Some(sub) = proj.projects.iter().find(|p| {
                            p.slug.eq_ignore_ascii_case(seg) || p.name.eq_ignore_ascii_case(seg)
                        }) {
                            let mut next = proj_path.clone();
                            next.push(sub.slug.clone());
                            cur_owner = TaskOwner::Project(next);
                        } else if let Some(ev) = proj.events.iter().find(|e| {
                            e.slug.eq_ignore_ascii_case(seg) || e.name.eq_ignore_ascii_case(seg)
                        }) {
                            cur_owner = TaskOwner::Event {
                                project_path: proj_path.clone(),
                                slug: ev.slug.clone(),
                            };
                        } else if let Some(task) = proj.tasks.iter().find(|t| {
                            t.slug.eq_ignore_ascii_case(seg) || t.name.eq_ignore_ascii_case(seg)
                        }) {
                            cur_task_path.push(task.slug.clone());
                        } else {
                            return None;
                        }
                    }
                    TaskOwner::Event { project_path, slug } => {
                        let ev = self.find_event(project_path, slug)?;
                        let task = ev.tasks.iter().find(|t| {
                            t.slug.eq_ignore_ascii_case(seg) || t.name.eq_ignore_ascii_case(seg)
                        })?;
                        cur_task_path.push(task.slug.clone());
                    }
                }
            } else {
                let task = self.find_task(&cur_owner, &cur_task_path)?;
                let sub = task.subtasks.iter().find(|t| {
                    t.slug.eq_ignore_ascii_case(seg) || t.name.eq_ignore_ascii_case(seg)
                })?;
                cur_task_path.push(sub.slug.clone());
            }
        }

        Some((cur_owner, cur_task_path))
    }

    /// Returns `(replace_start_byte, leaf_prefix, matching_names)` for single-level
    /// shell-style path completion on the active comma-separated segment of `/project <path>`
    /// or `/task <path>`. For `/task`, completion always starts from global root
    /// (top-level projects and events) regardless of the selected row.
    /// Returns `None` when not in a path command, when a parent segment does not exist,
    /// or when there are zero matching children at the current level.
    pub fn active_path_completion(&self) -> Option<(usize, String, Vec<String>)> {
        let lead_ws = self.command_input.len() - self.command_input.trim_start().len();
        let trimmed = &self.command_input[lead_ws..];
        let (cmd, after_cmd) = trimmed.split_once(char::is_whitespace)?;
        let is_project = cmd.eq_ignore_ascii_case("/project");
        let is_event = cmd.eq_ignore_ascii_case("/event");
        let is_task = cmd.eq_ignore_ascii_case("/task");
        if !is_project && !is_event && !is_task {
            return None;
        }
        let args_offset = lead_ws + trimmed.len() - after_cmd.len();
        let args = &self.command_input[args_offset..];
        let seg_rel = args.rfind(',').map(|i| i + 1).unwrap_or(0);
        let seg_raw = &args[seg_rel..];
        let seg_lead_ws = seg_raw.len() - seg_raw.trim_start().len();
        let seg_offset = args_offset + seg_rel + seg_lead_ws;
        let seg = &self.command_input[seg_offset..];

        let (replace_start, parent_segments, leaf_prefix): (usize, Vec<&str>, &str) =
            if let Some(slash_idx) = seg.rfind('/') {
                let parent_part = &seg[..slash_idx];
                let segs: Vec<&str> = parent_part
                    .split('/')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                (seg_offset + slash_idx + 1, segs, &seg[slash_idx + 1..])
            } else {
                (seg_offset, Vec::new(), seg)
            };

        let leaf_lower = leaf_prefix.to_lowercase();
        let matches_leaf = |name: &str, slug: &str| {
            leaf_lower.is_empty()
                || name.to_lowercase().starts_with(&leaf_lower)
                || slug.to_lowercase().starts_with(&leaf_lower)
        };

        let mut matches: Vec<String> = if is_project || is_event {
            let mut children: &[ProjectItem] = &self.data.projects;
            for parent in &parent_segments {
                let found = children.iter().find(|p| {
                    p.slug.eq_ignore_ascii_case(parent) || p.name.eq_ignore_ascii_case(parent)
                })?;
                children = &found.projects;
            }
            children
                .iter()
                .filter(|p| !p.done && matches_leaf(&p.name, &p.slug))
                .map(|p| p.name.clone())
                .collect()
        } else {
            let mut names = Vec::new();
            if parent_segments.is_empty() {
                for p in &self.data.projects {
                    if !p.done && matches_leaf(&p.name, &p.slug) {
                        names.push(p.name.clone());
                    }
                }
                for e in &self.data.events {
                    if !e.done && matches_leaf(&e.name, &e.slug) {
                        names.push(e.name.clone());
                    }
                }
            } else {
                let (cur_owner, cur_task_path) =
                    self.resolve_task_path_from_root(&parent_segments)?;
                if cur_task_path.is_empty() {
                    match &cur_owner {
                        TaskOwner::Project(proj_path) => {
                            let proj = self.find_project(proj_path)?;
                            for p in &proj.projects {
                                if !p.done && matches_leaf(&p.name, &p.slug) {
                                    names.push(p.name.clone());
                                }
                            }
                            for e in &proj.events {
                                if !e.done && matches_leaf(&e.name, &e.slug) {
                                    names.push(e.name.clone());
                                }
                            }
                            for t in &proj.tasks {
                                if !t.done && matches_leaf(&t.name, &t.slug) {
                                    names.push(t.name.clone());
                                }
                            }
                        }
                        TaskOwner::Event { project_path, slug } => {
                            let ev = self.find_event(project_path, slug)?;
                            for t in &ev.tasks {
                                if !t.done && matches_leaf(&t.name, &t.slug) {
                                    names.push(t.name.clone());
                                }
                            }
                        }
                    }
                } else {
                    let task = self.find_task(&cur_owner, &cur_task_path)?;
                    for t in &task.subtasks {
                        if !t.done && matches_leaf(&t.name, &t.slug) {
                            names.push(t.name.clone());
                        }
                    }
                }
            }
            names
        };

        matches.sort_by_key(|name| name.to_lowercase());
        matches.dedup_by(|a, b| a.eq_ignore_ascii_case(b));

        if matches.is_empty() {
            None
        } else {
            Some((replace_start, leaf_prefix.to_string(), matches))
        }
    }

    fn yank_selected_details(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        match &row.id {
            TreeNodeId::Section(kind) => {
                let text_widget = crate::ui::markdown::section_summary_text(*kind, self);
                let plain = text_widget
                    .lines
                    .iter()
                    .map(|l| {
                        l.spans
                            .iter()
                            .map(|s| s.content.as_ref())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let label = kind.label();
                self.yank_register = YankRegister {
                    text: plain,
                    linewise: true,
                };
                self.set_status(format!("Yanked \"{label}\""), false);
            }
            TreeNodeId::InTodays(entity)
            | TreeNodeId::InOngoing(entity)
            | TreeNodeId::InOverdue(entity)
            | TreeNodeId::InMissingDate(entity)
            | TreeNodeId::Entity(entity) => {
                if let Some((name, _)) = self.entity_details(entity) {
                    let name = name.to_string();
                    if let Some(raw) = self.entity_markdown(entity) {
                        self.yank_register = YankRegister {
                            text: raw,
                            linewise: true,
                        };
                        self.set_status(format!("Yanked \"{name}\""), false);
                    }
                }
            }
        }
    }

    fn enter_fuzzy_search(&mut self) {
        self.fuzzy_input.clear();
        self.fuzzy_cursor = 0;
        self.fuzzy_selected = 0;
        self.pending_f = false;
        self.pending_g = false;
        self.pending_count = None;
        self.clear_status();
        self.mode = AppMode::FuzzySearch;
    }

    /// Returns ranked fuzzy matches across all canonical entities (including collapsed ones).
    pub fn fuzzy_matches(&self) -> Vec<FuzzyMatch> {
        if self.fuzzy_input.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let events_section = TreeNodeId::Section(SectionKind::Events);
        for event in &self.data.events {
            let event_id = TreeNodeId::Entity(EntityRef::Event {
                project_path: Vec::new(),
                slug: event.slug.clone(),
            });
            let breadcrumb = "events".to_string();
            if let Some(score) = fuzzy_score(&self.fuzzy_input, &event.name, &breadcrumb) {
                out.push(FuzzyMatch {
                    name: event.name.clone(),
                    breadcrumb,
                    target: event_id.clone(),
                    ancestors: vec![events_section.clone()],
                    done: event.done,
                    score,
                });
            }
            let owner = TaskOwner::Event {
                project_path: Vec::new(),
                slug: event.slug.clone(),
            };
            let mut ancestors = vec![events_section.clone(), event_id];
            let base_crumb = format!("events > {}", event.name);
            collect_fuzzy_task_matches(
                &owner,
                &[],
                &event.tasks,
                &base_crumb,
                &self.fuzzy_input,
                &mut ancestors,
                &mut out,
            );
        }

        let projects_section = TreeNodeId::Section(SectionKind::Projects);
        let mut proj_ancestors = vec![projects_section];
        collect_fuzzy_project_matches(
            &[],
            &self.data.projects,
            "projects",
            &self.fuzzy_input,
            &mut proj_ancestors,
            &mut out,
        );

        if !self.fuzzy_input.is_empty() {
            out.sort_by(|a, b| {
                b.score
                    .cmp(&a.score)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
        }
        out
    }

    fn handle_fuzzy_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.fuzzy_input.clear();
                self.fuzzy_cursor = 0;
                self.fuzzy_selected = 0;
                self.clear_status();
                self.mode = AppMode::Normal;
            }
            KeyCode::Tab | KeyCode::Down => {
                let len = self.fuzzy_matches().len();
                if len > 0 {
                    self.fuzzy_selected = (self.fuzzy_selected + 1) % len;
                }
            }
            KeyCode::BackTab | KeyCode::Up => {
                let len = self.fuzzy_matches().len();
                if len > 0 {
                    self.fuzzy_selected = (self.fuzzy_selected + len - 1) % len;
                }
            }
            KeyCode::Enter => {
                let matches = self.fuzzy_matches();
                if let Some(selected) = matches.get(self.fuzzy_selected) {
                    for anc in &selected.ancestors {
                        self.expanded.insert(anc.clone());
                    }
                    let target = selected.target.clone();
                    self.rebuild_rows(Some(target));
                    self.details_scroll = 0;
                }
                self.fuzzy_input.clear();
                self.fuzzy_cursor = 0;
                self.fuzzy_selected = 0;
                self.clear_status();
                self.mode = AppMode::Normal;
            }
            KeyCode::Backspace => {
                if self.fuzzy_cursor > 0 {
                    let idx = byte_index(&self.fuzzy_input, self.fuzzy_cursor - 1);
                    self.fuzzy_input.remove(idx);
                    self.fuzzy_cursor -= 1;
                    self.fuzzy_selected = 0;
                }
            }
            KeyCode::Delete => {
                let len = self.fuzzy_input.chars().count();
                if self.fuzzy_cursor < len {
                    let idx = byte_index(&self.fuzzy_input, self.fuzzy_cursor);
                    self.fuzzy_input.remove(idx);
                    self.fuzzy_selected = 0;
                }
            }
            KeyCode::Left => {
                self.fuzzy_cursor = self.fuzzy_cursor.saturating_sub(1);
            }
            KeyCode::Right => {
                let len = self.fuzzy_input.chars().count();
                self.fuzzy_cursor = (self.fuzzy_cursor + 1).min(len);
            }
            KeyCode::Home => {
                self.fuzzy_cursor = 0;
            }
            KeyCode::End => {
                self.fuzzy_cursor = self.fuzzy_input.chars().count();
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                let idx = byte_index(&self.fuzzy_input, self.fuzzy_cursor);
                self.fuzzy_input.insert(idx, ch);
                self.fuzzy_cursor += 1;
                self.fuzzy_selected = 0;
            }
            _ => {}
        }
    }

    fn handle_command_key(&mut self, key: KeyEvent) {
        let mut input_changed = false;

        match key.code {
            KeyCode::Esc => {
                self.command_input.clear();
                self.command_cursor = 0;
                self.command_selected = 0;
                self.project_dest_selected = 0;
                self.mode = self.focus_mode();
                return;
            }
            KeyCode::Enter => {
                let trimmed = self.command_input.trim_start();
                let should_complete_prefix = !trimmed.contains(char::is_whitespace)
                    && (autocomplete_candidate(&self.command_input).is_some()
                        || (trimmed == "/" && self.command_selected > 0));
                if should_complete_prefix {
                    let matches = matching_commands(&self.command_input);
                    let idx = self.command_selected.min(matches.len().saturating_sub(1));
                    if let Some(spec) = matches.get(idx) {
                        self.command_input = format!("{} ", spec.name);
                        self.command_cursor = self.command_input.chars().count();
                        self.command_selected = 0;
                        self.project_dest_selected = 0;
                        return;
                    }
                }
                // If a single-level path completion is active, Enter ONLY fills `<name>/` (does not create)
                if let Some((replace_start, _, matches)) = self.active_path_completion()
                    && let Some(name) =
                        matches.get(self.project_dest_selected.min(matches.len().saturating_sub(1)))
                {
                    self.command_input.truncate(replace_start);
                    self.command_input.push_str(name);
                    self.command_input.push('/');
                    self.command_cursor = self.command_input.chars().count();
                    self.project_dest_selected = 0;
                    return;
                }
                let raw = std::mem::take(&mut self.command_input);
                self.command_cursor = 0;
                self.command_selected = 0;
                self.project_dest_selected = 0;
                self.mode = self.focus_mode();
                self.execute_command_line(&raw);
                return;
            }
            KeyCode::Tab => {
                if let Some((_, _, matches)) = self.active_path_completion() {
                    let len = matches.len();
                    self.project_dest_selected = (self.project_dest_selected + 1) % len;
                } else {
                    let len = matching_commands(&self.command_input).len();
                    if len > 0 {
                        self.command_selected = (self.command_selected + 1) % len;
                    }
                }
            }
            KeyCode::BackTab => {
                if let Some((_, _, matches)) = self.active_path_completion() {
                    let len = matches.len();
                    self.project_dest_selected = (self.project_dest_selected + len - 1) % len;
                } else {
                    let len = matching_commands(&self.command_input).len();
                    if len > 0 {
                        self.command_selected = (self.command_selected + len - 1) % len;
                    }
                }
            }
            KeyCode::Backspace => {
                if self.command_cursor > 0 {
                    let idx = byte_index(&self.command_input, self.command_cursor - 1);
                    self.command_input.remove(idx);
                    self.command_cursor -= 1;
                    input_changed = true;
                }
            }
            KeyCode::Delete => {
                let len = self.command_input.chars().count();
                if self.command_cursor < len {
                    let idx = byte_index(&self.command_input, self.command_cursor);
                    self.command_input.remove(idx);
                    input_changed = true;
                }
            }
            KeyCode::Left => {
                self.command_cursor = self.command_cursor.saturating_sub(1);
            }
            KeyCode::Right => {
                let len = self.command_input.chars().count();
                self.command_cursor = (self.command_cursor + 1).min(len);
            }
            KeyCode::Home => {
                self.command_cursor = 0;
            }
            KeyCode::End => {
                self.command_cursor = self.command_input.chars().count();
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                let idx = byte_index(&self.command_input, self.command_cursor);
                self.command_input.insert(idx, ch);
                self.command_cursor += 1;
                input_changed = true;
            }
            _ => {}
        }

        if input_changed {
            self.command_selected = 0;
            self.project_dest_selected = 0;
        }
    }

    pub fn execute_command_line(&mut self, raw: &str) {
        let parsed = match parse_command(raw) {
            Ok(cmd) => cmd,
            Err(err) => {
                self.set_status(err, true);
                return;
            }
        };

        match parsed {
            ParsedCommand::Project(entries) => {
                if let Some(section) = self.restricted_creation_section() {
                    self.set_status(
                        format!("Cannot create projects, events, or tasks in {section}"),
                        true,
                    );
                    return;
                }
                let mut resolved_targets = Vec::with_capacity(entries.len());
                let mut seen: HashSet<(Vec<String>, String)> = HashSet::new();
                for entry in &entries {
                    let entry = entry.trim();
                    let (parent_path, leaf_name) = if let Some((parent_str, leaf_raw)) =
                        entry.rsplit_once('/')
                    {
                        let leaf = leaf_raw.trim();
                        if leaf.is_empty() {
                            self.set_status("Project name cannot be empty", true);
                            return;
                        }
                        let parent_segs: Vec<&str> = parent_str
                            .split('/')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect();
                        let Some(path) = self.resolve_project_path(&parent_segs) else {
                            self.set_status(
                                format!("Parent project \"{}\" not found", parent_str.trim()),
                                true,
                            );
                            return;
                        };
                        (path, leaf.to_string())
                    } else {
                        (self.current_project_scope(), entry.to_string())
                    };
                    let slug = slugify(&leaf_name);
                    if self.project_sibling_exists(&parent_path, &leaf_name, None)
                        || !seen.insert((parent_path.clone(), slug))
                    {
                        self.set_status(
                            format!("Project \"{leaf_name}\" already exists here"),
                            true,
                        );
                        return;
                    }
                    resolved_targets.push((parent_path, leaf_name));
                }

                let mut created = Vec::with_capacity(resolved_targets.len());
                for (parent_path, leaf_name) in &resolved_targets {
                    match self.storage.create_project_in(parent_path, leaf_name) {
                        Ok(entity) => {
                            self.expanded
                                .insert(TreeNodeId::Section(SectionKind::Projects));
                            if let EntityRef::Project { path } = &entity {
                                for len in 1..=path.len() {
                                    self.expanded.insert(TreeNodeId::Entity(EntityRef::Project {
                                        path: path[..len].to_vec(),
                                    }));
                                }
                            }
                            created.push(entity);
                        }
                        Err(err) => {
                            if let Some(last) = created.last() {
                                let _ = self.reload_from_disk(Some(TreeNodeId::Entity(last.clone())));
                            }
                            self.set_status(err.to_string(), true);
                            return;
                        }
                    }
                }

                let Some(last) = created.last() else {
                    return;
                };
                if let Err(err) = self.reload_from_disk(Some(TreeNodeId::Entity(last.clone()))) {
                    self.set_status(format!("Created project, reload failed: {err}"), true);
                    return;
                }
                self.panel_mode = PanelMode::Hidden;
                self.mode = AppMode::Normal;
                self.sync.notify_local_change();
                if entries.len() == 1 {
                    self.set_status(format!("Created project \"{}\"", entries[0]), false);
                } else {
                    self.set_status(format!("Created {} projects", entries.len()), false);
                }
            }
            ParsedCommand::Event(entries) => {
                if let Some(section) = self.restricted_creation_section() {
                    self.set_status(
                        format!("Cannot create projects, events, or tasks in {section}"),
                        true,
                    );
                    return;
                }
                let mut resolved_targets = Vec::with_capacity(entries.len());
                let mut seen: HashSet<(Vec<String>, String)> = HashSet::new();
                for entry in &entries {
                    let entry = entry.trim();
                    let (project_path, leaf_name) = if let Some((parent_str, leaf_raw)) =
                        entry.rsplit_once('/')
                    {
                        let leaf = leaf_raw.trim();
                        if leaf.is_empty() {
                            self.set_status("Event name cannot be empty", true);
                            return;
                        }
                        let parent_segs: Vec<&str> = parent_str
                            .split('/')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect();
                        let Some(path) = self.resolve_project_path(&parent_segs) else {
                            self.set_status(
                                format!("Parent project \"{}\" not found", parent_str.trim()),
                                true,
                            );
                            return;
                        };
                        (path, leaf.to_string())
                    } else {
                        (self.current_project_scope(), entry.to_string())
                    };
                    let slug = slugify(&leaf_name);
                    if self.event_sibling_exists(&project_path, &leaf_name, None)
                        || !seen.insert((project_path.clone(), slug))
                    {
                        self.set_status(
                            format!("Event \"{leaf_name}\" already exists here"),
                            true,
                        );
                        return;
                    }
                    resolved_targets.push((project_path, leaf_name));
                }

                let mut created = Vec::with_capacity(resolved_targets.len());
                for (project_path, leaf_name) in &resolved_targets {
                    match self.storage.create_event_in(project_path, leaf_name) {
                        Ok(entity) => {
                            if project_path.is_empty() {
                                self.expanded
                                    .insert(TreeNodeId::Section(SectionKind::Events));
                            } else {
                                self.expanded
                                    .insert(TreeNodeId::Section(SectionKind::Projects));
                                for len in 1..=project_path.len() {
                                    self.expanded.insert(TreeNodeId::Entity(EntityRef::Project {
                                        path: project_path[..len].to_vec(),
                                    }));
                                }
                            }
                            created.push(entity);
                        }
                        Err(err) => {
                            if let Some(last) = created.last() {
                                let _ =
                                    self.reload_from_disk(Some(TreeNodeId::Entity(last.clone())));
                            }
                            self.set_status(err.to_string(), true);
                            return;
                        }
                    }
                }

                let Some(last) = created.last() else {
                    return;
                };
                if let Err(err) = self.reload_from_disk(Some(TreeNodeId::Entity(last.clone()))) {
                    self.set_status(format!("Created event, reload failed: {err}"), true);
                    return;
                }
                self.panel_mode = PanelMode::Hidden;
                self.mode = AppMode::Normal;
                self.sync.notify_local_change();
                if entries.len() == 1 {
                    self.set_status(format!("Created event \"{}\"", entries[0]), false);
                } else {
                    self.set_status(format!("Created {} events", entries.len()), false);
                }
            }
            ParsedCommand::Task(entries) => {
                if let Some(section) = self.restricted_creation_section() {
                    self.set_status(
                        format!("Cannot create projects, events, or tasks in {section}"),
                        true,
                    );
                    return;
                }
                let today_str = self.today.format("%Y-%m-%d").to_string();
                let is_today_header = matches!(
                    self.selected_row().map(|r| &r.id),
                    Some(TreeNodeId::Section(SectionKind::Todays))
                );

                let mut resolved_targets = Vec::with_capacity(entries.len());
                let mut seen: HashSet<(TaskOwner, Vec<String>, String)> = HashSet::new();
                let mut needs_inbox = false;
                for entry in &entries {
                    let entry = entry.trim();
                    let target = if let Some((parent_str, leaf_raw)) = entry.rsplit_once('/') {
                        let leaf = leaf_raw.trim();
                        if leaf.is_empty() {
                            self.set_status("Task name cannot be empty", true);
                            return;
                        }
                        let parent_segs: Vec<&str> = parent_str
                            .split('/')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect();
                        let Some((owner, path)) = self.resolve_task_path_from_root(&parent_segs)
                        else {
                            self.set_status(
                                format!("Parent \"{}\" not found", parent_str.trim()),
                                true,
                            );
                            return;
                        };
                        (owner, path, leaf.to_string(), None, false)
                    } else {
                        let Some((base_owner, base_task_path, in_todays)) =
                            self.current_task_scope()
                        else {
                            self.set_status("Select Today, an event, project, or task first", true);
                            return;
                        };
                        if is_today_header {
                            needs_inbox = true;
                        }
                        let due = if in_todays {
                            Some(today_str.clone())
                        } else {
                            None
                        };
                        (base_owner, base_task_path, entry.to_string(), due, in_todays)
                    };
                    let slug = slugify(&target.2);
                    if self.task_sibling_exists(&target.0, &target.1, &target.2, None)
                        || !seen.insert((target.0.clone(), target.1.clone(), slug))
                    {
                        self.set_status(
                            format!("Task \"{}\" already exists here", target.2),
                            true,
                        );
                        return;
                    }
                    resolved_targets.push(target);
                }

                if needs_inbox && let Err(err) = self.storage.ensure_project("inbox", "Inbox") {
                    self.set_status(format!("Failed to prepare Inbox: {err}"), true);
                    return;
                }

                self.create_task_targets(&resolved_targets, &entries);
            }
            ParsedCommand::Details => {
                if self.selected_row().is_none() {
                    self.set_status("No item selected", true);
                    return;
                }
                self.panel_mode = PanelMode::Details;
                self.mode = AppMode::Normal;
                self.details_scroll = 0;
                self.pending_g = false;
                self.pending_count = None;
                self.set_status("Read-only details (Tab: right pane, Esc: close)", false);
            }
            ParsedCommand::Edit => {
                let Some(entity) = self.selected_entity().cloned() else {
                    self.set_status("Select an event, project, or task to edit", true);
                    return;
                };
                let Some((_, path)) = self.entity_details(&entity) else {
                    self.set_status("Selected entity could not be loaded", true);
                    return;
                };
                self.pending_edit = Some((entity, path.clone()));
            }
            ParsedCommand::Done => {
                let Some(entity) = self.selected_entity().cloned() else {
                    self.set_status("Select an event, project, or task to mark done", true);
                    return;
                };
                let Some((name, path)) = self.entity_details(&entity) else {
                    self.set_status("Selected entity could not be loaded", true);
                    return;
                };
                let label = name.to_string();
                let path = path.clone();
                let next_done = !self.entity_done_status(&entity).unwrap_or(false);
                if let Err(err) = self.storage.set_markdown_done(&path, next_done) {
                    self.set_status(format!("Failed to update status: {err}"), true);
                    return;
                }
                let preferred = self.selected_row().map(|r| r.id.clone());
                if let Err(err) = self.reload_from_disk(preferred) {
                    self.set_status(format!("Updated, reload failed: {err}"), true);
                    return;
                }
                self.details_scroll = 0;
                self.sync.notify_local_change();
                if next_done {
                    self.set_status(format!("Marked \"{label}\" as done"), false);
                } else {
                    self.set_status(format!("Reopened \"{label}\""), false);
                }
            }
            ParsedCommand::Ongoing => {
                let Some(entity) = self.selected_entity().cloned() else {
                    self.set_status("Select a task or subtask to mark ongoing", true);
                    return;
                };
                let (label, file_path, current_ongoing) = match &entity {
                    EntityRef::Event { .. } => {
                        self.set_status(
                            "Events become ongoing automatically while in progress (start <= now <= end)",
                            true,
                        );
                        return;
                    }
                    EntityRef::Task { owner, path } => {
                        let Some(task) = self.find_task(owner, path) else {
                            self.set_status("Selected task could not be loaded", true);
                            return;
                        };
                        (task.name.clone(), task.file_path.clone(), task.ongoing)
                    }
                    EntityRef::Project { .. } => {
                        self.set_status("Select a task or subtask to mark ongoing", true);
                        return;
                    }
                };
                let next_ongoing = !current_ongoing;
                if let Err(err) = self.storage.set_markdown_ongoing(&file_path, next_ongoing) {
                    self.set_status(format!("Failed to update status: {err}"), true);
                    return;
                }
                let preferred = self.selected_row().map(|r| r.id.clone());
                if let Err(err) = self.reload_from_disk(preferred) {
                    self.set_status(format!("Updated, reload failed: {err}"), true);
                    return;
                }
                self.details_scroll = 0;
                self.sync.notify_local_change();
                if next_ongoing {
                    self.set_status(format!("Marked \"{label}\" as ongoing"), false);
                } else {
                    self.set_status(format!("Cleared ongoing on \"{label}\""), false);
                }
            }
            ParsedCommand::Del => {
                let Some(entity) = self.selected_entity().cloned() else {
                    self.set_status("Select an event, project, or task to delete", true);
                    return;
                };
                let label = self
                    .entity_details(&entity)
                    .map(|(name, _)| name.to_string())
                    .unwrap_or_else(|| "item".to_string());
                self.mode = AppMode::ConfirmDelete {
                    target: entity,
                    label,
                };
                self.clear_status();
            }
            ParsedCommand::Login => {
                self.sync.trigger_login();
                self.set_status("Starting Google Drive sign-in...", false);
            }
            ParsedCommand::Logout => {
                self.sync.trigger_logout();
            }
            ParsedCommand::Update => {
                self.show_update_popup = false;
                self.pending_update = true;
                self.should_quit = true;
            }
        }
    }

    fn restricted_creation_section(&self) -> Option<&'static str> {
        match self.selected_row().map(|r| &r.id) {
            Some(TreeNodeId::Section(SectionKind::Overdue) | TreeNodeId::InOverdue(_)) => {
                Some("Overdue")
            }
            Some(TreeNodeId::Section(SectionKind::Ongoing) | TreeNodeId::InOngoing(_)) => {
                Some("Ongoing")
            }
            _ => None,
        }
    }

    fn entity_ongoing_status(&self, entity: &EntityRef) -> bool {
        match entity {
            EntityRef::Event { project_path, slug } => self
                .find_event(project_path, slug)
                .is_some_and(|e| event_is_ongoing(e, self.now)),
            EntityRef::Task { owner, path } => {
                self.find_task(owner, path).is_some_and(task_is_ongoing)
            }
            EntityRef::Project { .. } => false,
        }
    }

    fn projects_at(&self, parent_path: &[String]) -> &[ProjectItem] {
        if parent_path.is_empty() {
            &self.data.projects
        } else {
            self.find_project(parent_path)
                .map(|p| p.projects.as_slice())
                .unwrap_or(&[])
        }
    }

    fn tasks_at(&self, owner: &TaskOwner, parent_path: &[String]) -> &[TaskItem] {
        if parent_path.is_empty() {
            match owner {
                TaskOwner::Event { project_path, slug } => self
                    .find_event(project_path, slug)
                    .map(|e| e.tasks.as_slice())
                    .unwrap_or(&[]),
                TaskOwner::Project(path) => self
                    .find_project(path)
                    .map(|p| p.tasks.as_slice())
                    .unwrap_or(&[]),
            }
        } else {
            self.find_task(owner, parent_path)
                .map(|t| t.subtasks.as_slice())
                .unwrap_or(&[])
        }
    }

    fn event_sibling_exists(
        &self,
        project_path: &[String],
        name: &str,
        exclude_slug: Option<&str>,
    ) -> bool {
        let slug = slugify(name);
        self.events_at(project_path).iter().any(|e| {
            exclude_slug != Some(e.slug.as_str())
                && (e.slug == slug || e.name.eq_ignore_ascii_case(name))
        })
    }

    fn project_sibling_exists(
        &self,
        parent_path: &[String],
        name: &str,
        exclude_slug: Option<&str>,
    ) -> bool {
        let slug = slugify(name);
        self.projects_at(parent_path).iter().any(|p| {
            exclude_slug != Some(p.slug.as_str())
                && (p.slug == slug || p.name.eq_ignore_ascii_case(name))
        })
    }

    fn task_sibling_exists(
        &self,
        owner: &TaskOwner,
        parent_path: &[String],
        name: &str,
        exclude_slug: Option<&str>,
    ) -> bool {
        let slug = slugify(name);
        self.tasks_at(owner, parent_path).iter().any(|t| {
            exclude_slug != Some(t.slug.as_str())
                && (t.slug == slug || t.name.eq_ignore_ascii_case(name))
        })
    }

    fn duplicate_sibling_error_for_entity(&self, entity: &EntityRef, new_name: &str) -> Option<String> {
        let new_name = new_name.trim();
        if new_name.is_empty() {
            return None;
        }
        match entity {
            EntityRef::Event { project_path, slug }
                if self.event_sibling_exists(project_path, new_name, Some(slug)) =>
            {
                Some(format!("Event \"{new_name}\" already exists here"))
            }
            EntityRef::Project { path } if !path.is_empty() => {
                let parent = &path[..path.len() - 1];
                let own_slug = path.last().map(String::as_str);
                if self.project_sibling_exists(parent, new_name, own_slug) {
                    Some(format!("Project \"{new_name}\" already exists here"))
                } else {
                    None
                }
            }
            EntityRef::Task { owner, path } if !path.is_empty() => {
                let parent = &path[..path.len() - 1];
                let own_slug = path.last().map(String::as_str);
                if self.task_sibling_exists(owner, parent, new_name, own_slug) {
                    Some(format!("Task \"{new_name}\" already exists here"))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn create_task_targets(
        &mut self,
        targets: &[(TaskOwner, Vec<String>, String, Option<String>, bool)],
        display_entries: &[String],
    ) {
        let mut created: Vec<(EntityRef, bool)> = Vec::with_capacity(targets.len());
        for (owner, parent_path, name, due, select_in_todays) in targets {
            match self
                .storage
                .create_task_with_due(owner, parent_path, name, due.as_deref())
            {
                Ok(entity) => {
                    if *select_in_todays {
                        self.expanded
                            .insert(TreeNodeId::Section(SectionKind::Todays));
                    }
                    match owner {
                        TaskOwner::Event { project_path, slug } => {
                            if project_path.is_empty() {
                                self.expanded
                                    .insert(TreeNodeId::Section(SectionKind::Events));
                            } else {
                                self.expanded
                                    .insert(TreeNodeId::Section(SectionKind::Projects));
                                for len in 1..=project_path.len() {
                                    self.expanded.insert(TreeNodeId::Entity(EntityRef::Project {
                                        path: project_path[..len].to_vec(),
                                    }));
                                }
                            }
                            self.expanded.insert(TreeNodeId::Entity(EntityRef::Event {
                                project_path: project_path.clone(),
                                slug: slug.clone(),
                            }));
                        }
                        TaskOwner::Project(proj_path) => {
                            self.expanded
                                .insert(TreeNodeId::Section(SectionKind::Projects));
                            for len in 1..=proj_path.len() {
                                self.expanded
                                    .insert(TreeNodeId::Entity(EntityRef::Project {
                                        path: proj_path[..len].to_vec(),
                                    }));
                            }
                        }
                    }
                    for len in 1..=parent_path.len() {
                        self.expanded.insert(TreeNodeId::Entity(EntityRef::Task {
                            owner: owner.clone(),
                            path: parent_path[..len].to_vec(),
                        }));
                    }
                    created.push((entity, *select_in_todays));
                }
                Err(err) => {
                    if let Some((last, in_todays)) = created.last() {
                        let node = if *in_todays {
                            TreeNodeId::InTodays(last.clone())
                        } else {
                            TreeNodeId::Entity(last.clone())
                        };
                        let _ = self.reload_from_disk(Some(node));
                    }
                    self.set_status(err.to_string(), true);
                    return;
                }
            }
        }

        let Some((last, in_todays)) = created.last() else {
            return;
        };
        let target_node = if *in_todays {
            TreeNodeId::InTodays(last.clone())
        } else {
            TreeNodeId::Entity(last.clone())
        };
        if let Err(err) = self.reload_from_disk(Some(target_node)) {
            self.set_status(format!("Created task, reload failed: {err}"), true);
            return;
        }
        self.panel_mode = PanelMode::Hidden;
        self.mode = AppMode::Normal;
        self.sync.notify_local_change();
        if display_entries.len() == 1 {
            self.set_status(format!("Created task \"{}\"", display_entries[0]), false);
        } else {
            self.set_status(format!("Created {} tasks", display_entries.len()), false);
        }
    }

    /// Spawns the configured `$EDITOR` (default `vim`) inside the right-hand panel.
    pub fn start_embedded_editor(
        &mut self,
        entity: EntityRef,
        path: PathBuf,
        rows: u16,
        cols: u16,
    ) {
        let original = std::fs::read_to_string(&path).ok();
        match EmbeddedEditor::spawn(entity, path, original, rows, cols) {
            Ok(editor) => {
                let program = editor.program.clone();
                self.embedded_editor = Some(editor);
                self.panel_mode = PanelMode::EmbeddedEditor;
                self.mode = AppMode::Edit;
                self.pending_g = false;
                self.pending_f = false;
                self.pending_count = None;
                self.show_update_popup = false;
                self.set_status(format!("Editing in {program} (exit editor to return)"), false);
            }
            Err(err) => {
                self.set_status(err.to_string(), true);
            }
        }
    }

    /// Polls the embedded right-panel `$EDITOR` for live `:w` saves and process exit.
    pub fn poll_embedded_editor(&mut self) {
        let Some(exit_res) = self.embedded_editor.as_mut().and_then(|e| e.try_wait()) else {
            // Still running: check for live `:w` saves so the left Hierarchy updates immediately.
            let check = self.embedded_editor.as_ref().and_then(|ed| {
                let current = std::fs::read_to_string(&ed.file_path).ok()?;
                if Some(&current) == ed.last_seen_content.as_ref() {
                    return None;
                }
                Some((ed.entity.clone(), current))
            });
            if let Some((entity, current)) = check {
                let (fields, _) = parse_frontmatter(&current);
                let dup_err = fields
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("name"))
                    .and_then(|(_, new_name)| {
                        self.duplicate_sibling_error_for_entity(&entity, new_name)
                    });
                if let Some(ed) = self.embedded_editor.as_mut() {
                    ed.last_seen_content = Some(current);
                }
                if let Some(err) = dup_err {
                    self.set_status(format!("Duplicate name (will revert on exit): {err}"), true);
                } else {
                    let preferred = self.selected_row().map(|r| r.id.clone());
                    let _ = self.reload_from_disk(preferred);
                    self.sync.notify_local_change();
                    self.set_status("Reloaded saved changes", false);
                }
            }
            return;
        };

        let Some(editor) = self.embedded_editor.take() else {
            return;
        };
        self.panel_mode = PanelMode::Details;
        self.return_mode = AppMode::Details;
        self.details_scroll = 0;
        self.finish_external_edit(
            editor.entity,
            editor.file_path,
            editor.original_content,
            exit_res,
        );
        self.mode = AppMode::Details;
        if self.available_update.is_some() && !self.update_dismissed {
            self.show_update_popup = true;
        }
    }

    /// Reconciles disk state after external `$EDITOR` exits for `/edit`.
    /// Validates duplicate sibling `name:` changes (reverting to `original` on conflict),
    /// reloads the tree, and triggers auto-sync only when file content changed.
    pub fn finish_external_edit(
        &mut self,
        entity: EntityRef,
        path: PathBuf,
        original: Option<String>,
        editor_error: Option<String>,
    ) {
        self.mode = self.focus_mode();
        let current = std::fs::read_to_string(&path).ok();
        let changed = current.is_some() && current != original;

        if changed && let Some(content) = current.as_deref() {
            let (fields, _) = parse_frontmatter(content);
            if let Some((_, new_name)) = fields
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("name"))
                && let Some(err) = self.duplicate_sibling_error_for_entity(&entity, new_name)
            {
                if let Some(orig) = original.as_deref() {
                    let _ = self.storage.save_markdown(&path, orig);
                }
                self.raw_markdown_cache.borrow_mut().take();
                self.set_status(format!("Rename reverted: {err}"), true);
                return;
            }
        }

        if let Some(err) = editor_error {
            self.set_status(err, true);
            if changed {
                let preferred = self.selected_row().map(|r| r.id.clone());
                let _ = self.reload_from_disk(preferred);
            }
            return;
        }

        if !changed {
            self.set_status("Closed editor (no changes)", false);
            return;
        }

        let preferred = self.selected_row().map(|r| r.id.clone());
        if let Err(err) = self.reload_from_disk(preferred) {
            self.set_status(format!("Saved, reload failed: {err}"), true);
            return;
        }
        self.details_scroll = 0;
        self.sync.notify_local_change();
        self.set_status("Saved changes from editor", false);
    }

    fn handle_confirm_delete_key(&mut self, key: KeyEvent, target: EntityRef, label: String) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                if let Err(err) = self.storage.delete_entity(&target) {
                    self.set_status(format!("Delete failed: {err}"), true);
                    self.mode = self.focus_mode();
                    return;
                }
                let fallback_idx = self.selected_index.saturating_sub(1);
                if let Err(err) = self.reload_from_disk(None) {
                    self.set_status(format!("Deleted, reload failed: {err}"), true);
                } else {
                    if !self.rows.is_empty() {
                        self.selected_index = fallback_idx.min(self.rows.len() - 1);
                    }
                    self.details_scroll = 0;
                    self.sync.notify_local_change();
                    self.set_status(format!("Deleted \"{label}\""), false);
                }
                self.panel_mode = PanelMode::Hidden;
                self.mode = AppMode::Normal;
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.mode = self.focus_mode();
                self.set_status("Delete cancelled", false);
            }
            _ => {}
        }
    }
}

fn fuzzy_score(query: &str, name: &str, breadcrumb: &str) -> Option<usize> {
    let q: Vec<char> = query.to_lowercase().chars().collect();
    if q.is_empty() {
        return Some(0);
    }
    if let Some(s) = subseq_score(&q, name) {
        return Some(1000 + s);
    }
    let full = format!("{breadcrumb} > {name}");
    subseq_score(&q, &full)
}

fn subseq_score(query: &[char], target: &str) -> Option<usize> {
    let t: Vec<char> = target.to_lowercase().chars().collect();
    let mut qi = 0usize;
    let mut score = 0usize;
    let mut prev_match: Option<usize> = None;
    for (ti, &ch) in t.iter().enumerate() {
        if ch == query[qi] {
            score += 1;
            if prev_match == Some(ti.wrapping_sub(1)) {
                score += 5;
            }
            if ti == 0 || matches!(t[ti - 1], ' ' | '-' | '_' | '>' | '/') {
                score += 4;
            }
            prev_match = Some(ti);
            qi += 1;
            if qi == query.len() {
                // Prefer shorter, tighter matches (and exact matches)
                if t == query {
                    score += 50;
                } else if t.starts_with(query) {
                    score += 20;
                }
                return Some(score);
            }
        }
    }
    None
}

fn collect_fuzzy_project_matches(
    parent_path: &[String],
    projects: &[ProjectItem],
    base_crumb: &str,
    query: &str,
    ancestors: &mut Vec<TreeNodeId>,
    out: &mut Vec<FuzzyMatch>,
) {
    for project in projects {
        let mut path = parent_path.to_vec();
        path.push(project.slug.clone());
        let project_id = TreeNodeId::Entity(EntityRef::Project { path: path.clone() });
        if let Some(score) = fuzzy_score(query, &project.name, base_crumb) {
            out.push(FuzzyMatch {
                name: project.name.clone(),
                breadcrumb: base_crumb.to_string(),
                target: project_id.clone(),
                ancestors: ancestors.clone(),
                done: project.done,
                score,
            });
        }
        let child_crumb = format!("{base_crumb} > {}", project.name);
        ancestors.push(project_id);
        collect_fuzzy_project_matches(
            &path,
            &project.projects,
            &child_crumb,
            query,
            ancestors,
            out,
        );
        for event in &project.events {
            let event_id = TreeNodeId::Entity(EntityRef::Event {
                project_path: path.clone(),
                slug: event.slug.clone(),
            });
            if let Some(score) = fuzzy_score(query, &event.name, &child_crumb) {
                out.push(FuzzyMatch {
                    name: event.name.clone(),
                    breadcrumb: child_crumb.clone(),
                    target: event_id.clone(),
                    ancestors: ancestors.clone(),
                    done: event.done,
                    score,
                });
            }
            let ev_owner = TaskOwner::Event {
                project_path: path.clone(),
                slug: event.slug.clone(),
            };
            let ev_crumb = format!("{child_crumb} > {}", event.name);
            ancestors.push(event_id);
            collect_fuzzy_task_matches(
                &ev_owner,
                &[],
                &event.tasks,
                &ev_crumb,
                query,
                ancestors,
                out,
            );
            ancestors.pop();
        }
        let owner = TaskOwner::Project(path);
        collect_fuzzy_task_matches(
            &owner,
            &[],
            &project.tasks,
            &child_crumb,
            query,
            ancestors,
            out,
        );
        ancestors.pop();
    }
}

fn collect_fuzzy_task_matches(
    owner: &TaskOwner,
    parent_path: &[String],
    tasks: &[TaskItem],
    base_crumb: &str,
    query: &str,
    ancestors: &mut Vec<TreeNodeId>,
    out: &mut Vec<FuzzyMatch>,
) {
    for task in tasks {
        let mut path = parent_path.to_vec();
        path.push(task.slug.clone());
        let task_id = TreeNodeId::Entity(EntityRef::Task {
            owner: owner.clone(),
            path: path.clone(),
        });
        if let Some(score) = fuzzy_score(query, &task.name, base_crumb) {
            out.push(FuzzyMatch {
                name: task.name.clone(),
                breadcrumb: base_crumb.to_string(),
                target: task_id.clone(),
                ancestors: ancestors.clone(),
                done: task.done,
                score,
            });
        }
        let child_crumb = format!("{base_crumb} > {}", task.name);
        ancestors.push(task_id);
        collect_fuzzy_task_matches(
            owner,
            &path,
            &task.subtasks,
            &child_crumb,
            query,
            ancestors,
            out,
        );
        ancestors.pop();
    }
}

fn collect_missing_project_tasks_in(
    parent_path: &[String],
    projects: &[ProjectItem],
    out: &mut Vec<(EntityRef, String)>,
) {
    for project in projects {
        if project.done {
            continue;
        }
        let mut path = parent_path.to_vec();
        path.push(project.slug.clone());
        collect_missing_project_tasks_in(&path, &project.projects, out);
        for event in &project.events {
            if event.done {
                continue;
            }
            if event_missing_start(event) {
                out.push((
                    EntityRef::Event {
                        project_path: path.clone(),
                        slug: event.slug.clone(),
                    },
                    event.name.clone(),
                ));
            }
            let ev_owner = TaskOwner::Event {
                project_path: path.clone(),
                slug: event.slug.clone(),
            };
            collect_missing_date_tasks_in(&ev_owner, &[], &event.tasks, out);
        }
        let owner = TaskOwner::Project(path);
        collect_missing_date_tasks_in(&owner, &[], &project.tasks, out);
    }
}

fn collect_matching_events_and_tasks(
    project_path: &[String],
    events: &[EventItem],
    now: NaiveDateTime,
    event_predicate: fn(&EventItem, NaiveDateTime) -> bool,
    event_sort_dt: fn(&EventItem, NaiveDateTime) -> Option<NaiveDateTime>,
    task_predicate: fn(&TaskItem, NaiveDateTime) -> bool,
    out: &mut Vec<(Option<NaiveDateTime>, EntityRef, String)>,
) {
    for event in events {
        if event.done {
            continue;
        }
        if event_predicate(event, now) {
            out.push((
                event_sort_dt(event, now),
                EntityRef::Event {
                    project_path: project_path.to_vec(),
                    slug: event.slug.clone(),
                },
                event.name.clone(),
            ));
        }
        let owner = TaskOwner::Event {
            project_path: project_path.to_vec(),
            slug: event.slug.clone(),
        };
        for task in &event.tasks {
            collect_matching_tasks(&owner, Vec::new(), task, now, task_predicate, out);
        }
    }
}

fn collect_matching_project_items(
    parent_path: &[String],
    projects: &[ProjectItem],
    now: NaiveDateTime,
    event_predicate: fn(&EventItem, NaiveDateTime) -> bool,
    event_sort_dt: fn(&EventItem, NaiveDateTime) -> Option<NaiveDateTime>,
    task_predicate: fn(&TaskItem, NaiveDateTime) -> bool,
    out: &mut Vec<(Option<NaiveDateTime>, EntityRef, String)>,
) {
    for project in projects {
        if project.done {
            continue;
        }
        let mut path = parent_path.to_vec();
        path.push(project.slug.clone());
        collect_matching_project_items(
            &path,
            &project.projects,
            now,
            event_predicate,
            event_sort_dt,
            task_predicate,
            out,
        );
        collect_matching_events_and_tasks(
            &path,
            &project.events,
            now,
            event_predicate,
            event_sort_dt,
            task_predicate,
            out,
        );
        let owner = TaskOwner::Project(path);
        for task in &project.tasks {
            collect_matching_tasks(&owner, Vec::new(), task, now, task_predicate, out);
        }
    }
}

fn collect_missing_date_tasks_in(
    owner: &TaskOwner,
    parent_path: &[String],
    tasks: &[TaskItem],
    out: &mut Vec<(EntityRef, String)>,
) {
    for task in tasks {
        if task.done {
            continue;
        }
        let mut path = parent_path.to_vec();
        path.push(task.slug.clone());
        if task_missing_due(task) {
            out.push((
                EntityRef::Task {
                    owner: owner.clone(),
                    path: path.clone(),
                },
                task.name.clone(),
            ));
        }
        collect_missing_date_tasks_in(owner, &path, &task.subtasks, out);
    }
}

fn collect_matching_tasks<F>(
    owner: &TaskOwner,
    mut parent_path: Vec<String>,
    task: &TaskItem,
    now: NaiveDateTime,
    predicate: F,
    out: &mut Vec<(Option<NaiveDateTime>, EntityRef, String)>,
) where
    F: Fn(&TaskItem, NaiveDateTime) -> bool + Copy,
{
    if task.done {
        return;
    }
    parent_path.push(task.slug.clone());
    if predicate(task, now) {
        out.push((
            parse_datetime_prefix(&task.due),
            EntityRef::Task {
                owner: owner.clone(),
                path: parent_path.clone(),
            },
            task.name.clone(),
        ));
    }
    for sub in &task.subtasks {
        collect_matching_tasks(owner, parent_path.clone(), sub, now, predicate, out);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "copitask_app_test_{prefix}_{}_{}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_str(app: &mut AppState, text: &str) {
        for ch in text.chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
    }

    #[test]
    fn vim_navigation_and_crud_workflow() {
        let tmp = TempDir::new("workflow");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // Initially 5 root sections: Overdue (0), Ongoing (1), Today (2, initially selected), events (3), projects (4)
        assert_eq!(app.rows.len(), 5);
        assert_eq!(app.rows[0].name, "Overdue");
        assert_eq!(app.rows[1].name, "Ongoing");
        assert_eq!(app.rows[2].name, "Today");
        assert_eq!(app.panel_mode, PanelMode::Hidden);
        assert_eq!(app.selected_row().unwrap().name, "Today");

        // Move down with j into events, try /task (should error)
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "events");
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Command);
        type_str(&mut app, "task Invalid");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.status_message.as_ref().unwrap().1);

        // Create project via Command mode
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "project Backend");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.selected_row().unwrap().name, "Backend");

        // Create task under selected project
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "task Auth API");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.selected_row().unwrap().name, "Auth API");

        // Create nested subtask under selected task
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "task OAuth Tokens");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.selected_row().unwrap().name, "OAuth Tokens");

        // Queue subtask for external $EDITOR, simulate edit adding due date, and finish edit
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "edit");
        app.handle_key(key(KeyCode::Enter));
        let (entity, path) = app.pending_edit.take().expect("expected pending_edit");
        assert_eq!(app.mode, AppMode::Normal);
        let original = fs::read_to_string(&path).unwrap();
        let updated = original.replace("due:\n", "due: 2026-12-17\n");
        fs::write(&path, &updated).unwrap();
        app.finish_external_edit(entity, path, Some(original), None);
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.status_message.as_ref().unwrap().0, "Saved changes from editor");

        // Jump to top (Overdue), down through Ongoing to Today and its child
        app.handle_key(key(KeyCode::Char('g')));
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.selected_row().unwrap().name, "Overdue");
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "Ongoing");
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "Today");
        app.handle_key(key(KeyCode::Char('l')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "OAuth Tokens");

        // Delete subtask while selected from todays
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "del");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.mode, AppMode::ConfirmDelete { .. }));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.data.projects[0].tasks[0].subtasks.is_empty());
    }

    #[test]
    fn details_allows_left_browsing_and_tab_focus_switching() {
        let tmp = TempDir::new("details_focus");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Alpha Event, Beta Event");
        assert_eq!(app.panel_mode, PanelMode::Hidden);
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.selected_row().unwrap().name, "Beta Event");

        // /details opens the right panel while keeping Left Hierarchy focused
        app.execute_command_line("/details");
        assert_eq!(app.panel_mode, PanelMode::Details);
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.details_scroll, 0);

        // Ctrl+d/u scroll right panel directly while browsing in Normal
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.details_scroll, 5);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.details_scroll, 0);

        // Moving with k/j in Normal updates selection and resets scroll while keeping Details open
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.details_scroll, 5);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.selected_row().unwrap().name, "Alpha Event");
        assert_eq!(app.panel_mode, PanelMode::Details);
        assert_eq!(app.details_scroll, 0);

        // Command mode Esc from Normal (with Details open) stays in Normal
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Command);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Normal);

        // Tab switches focus to the right Details panel
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.mode, AppMode::Details);

        // Scrolling inside focused Details mode
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.details_scroll, 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.details_scroll, 6);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.details_scroll, 5);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.details_scroll, 0);

        app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.details_scroll, u16::MAX);
        app.handle_key(key(KeyCode::Char('g')));
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.details_scroll, 0);

        // `/` in Details enters Command mode and returns to Details on Esc or `/edit`
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Command);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Details);

        // Typing `/edit` + Enter while right panel is focused queues embedded editor for the entity
        app.handle_key(key(KeyCode::Char('/')));
        for ch in "edit".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        app.handle_key(key(KeyCode::Enter));
        assert!(app.pending_edit.is_some());
        app.pending_edit = None;
        assert_eq!(app.mode, AppMode::Details);

        // `h` / `Tab` returns focus to Left Hierarchy without closing Details
        app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.panel_mode, PanelMode::Details);

        // Switch back with Tab and delete from Details -> closes panel back to Normal
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.mode, AppMode::Details);
        app.execute_command_line("/del");
        assert!(matches!(app.mode, AppMode::ConfirmDelete { .. }));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.panel_mode, PanelMode::Hidden);
        assert_eq!(app.data.events.len(), 1);
    }

    #[test]
    fn command_enter_completes_longest_match_with_space_then_confirms() {
        let tmp = TempDir::new("cmd_enter_complete");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // Typing /de + Enter -> completes to "/details " and stays in Command mode
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "de");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_input, "/details ");
        assert_eq!(app.command_cursor, "/details ".len());

        // Pressing Enter again confirms and runs /details (left Hierarchy stays focused)
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.panel_mode, PanelMode::Details);

        // Esc closes Details; typing /pr + Enter -> "/project ", type "Web" + Enter -> creates project
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "pr");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_input, "/project ");
        type_str(&mut app, "Web");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.data.projects.len(), 1);
        assert_eq!(app.data.projects[0].name, "Web");
    }

    #[test]
    fn batch_create_adds_multiple_projects_events_and_sibling_tasks() {
        let tmp = TempDir::new("batch_create");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Standup, Design Sync");
        assert_eq!(app.data.events.len(), 2);
        assert_eq!(app.status_message.as_ref().unwrap().0, "Created 2 events");

        app.execute_command_line("/project Backend, Web");
        assert_eq!(app.data.projects.len(), 2);
        assert_eq!(app.selected_row().unwrap().name, "Web");

        // Create multiple sibling tasks under selected project "Web"
        app.execute_command_line("/task Setup UI, Add Auth, Write Tests");
        let web = app.find_project(&["web".to_string()]).unwrap();
        assert_eq!(web.tasks.len(), 3);
        assert_eq!(app.selected_row().unwrap().name, "Write Tests");

        // Create multiple sibling subtasks under selected task "Write Tests"
        app.execute_command_line("/task Unit, Integration");
        let web = app.find_project(&["web".to_string()]).unwrap();
        let write_tests = web.tasks.iter().find(|t| t.name == "Write Tests").unwrap();
        assert_eq!(write_tests.subtasks.len(), 2);
        assert_eq!(app.selected_row().unwrap().name, "Integration");
    }

    #[test]
    fn todays_interleaves_events_and_tasks_by_time() {
        let tmp = TempDir::new("todays_interleave");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let storage = Storage::new(tmp.path.clone());
        storage.ensure_dirs().unwrap();

        fs::write(
            tmp.path.join("events").join("standup.md"),
            "---\nname: Standup\nstart: 2026-12-17 09:30\nend: 2026-12-17 10:00\n---\n",
        )
        .unwrap();
        fs::write(
            tmp.path.join("events").join("sync.md"),
            "---\nname: Design Sync\nstart: 2026-12-17 14:00\nend: 2026-12-17 15:00\n---\n",
        )
        .unwrap();

        let EntityRef::Project { path: proj_path } = storage.create_project("Backend").unwrap() else {
            panic!("expected project");
        };
        let owner = TaskOwner::Project(proj_path.clone());
        let EntityRef::Task { path: t1, .. } = storage.create_task(&owner, &[], "Midday Task").unwrap() else {
            panic!("expected task");
        };
        let EntityRef::Task { path: t2, .. } = storage.create_task(&owner, &[], "All Day Task").unwrap() else {
            panic!("expected task");
        };

        let p_dir = storage.project_dir(&proj_path).join("tasks");
        fs::write(
            p_dir.join(format!("{}.md", t1[0])),
            "---\nname: Midday Task\ndue: 2026-12-17 11:00\n---\n",
        )
        .unwrap();
        fs::write(
            p_dir.join(format!("{}.md", t2[0])),
            "---\nname: All Day Task\ndue: 2026-12-17\n---\n",
        )
        .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        assert!(app.expanded.is_empty());
        app.expanded.insert(TreeNodeId::Section(SectionKind::Todays));
        app.rebuild_rows(None);
        let todays_rows: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InTodays(_)))
            .map(|r| r.name.as_str())
            .collect();

        assert_eq!(
            todays_rows,
            vec!["Standup", "Midday Task", "Design Sync", "All Day Task"]
        );
    }

    #[test]
    fn tasks_under_events_render_in_tree_and_todays_and_support_batch_create() {
        let tmp = TempDir::new("event_tasks_app");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Design Sync");
        assert_eq!(app.selected_row().unwrap().name, "Design Sync");

        // Create multiple tasks under selected Event
        app.execute_command_line("/task Prepare Slides, Share Agenda");
        assert_eq!(app.data.events[0].tasks.len(), 2);
        assert_eq!(app.selected_row().unwrap().name, "Share Agenda");
        assert_eq!(
            app.target_breadcrumb(),
            "events > Design Sync > Share Agenda"
        );

        // Create nested subtask under selected Event task
        app.execute_command_line("/task Draft Outline");
        assert_eq!(app.selected_row().unwrap().name, "Draft Outline");
        assert_eq!(
            app.target_breadcrumb(),
            "events > Design Sync > Share Agenda > Draft Outline"
        );

        // Move up to Prepare Slides, edit due date to today via external editor hook, check Today
        app.handle_key(key(KeyCode::Char('k')));
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.selected_row().unwrap().name, "Prepare Slides");
        app.execute_command_line("/edit");
        let (entity, path) = app.pending_edit.take().expect("expected pending_edit");
        let original = fs::read_to_string(&path).unwrap();
        let updated = original.replace("due:\n", "due: 2026-12-17 10:00\n");
        fs::write(&path, &updated).unwrap();
        app.finish_external_edit(entity, path, Some(original), None);

        // Jump to top (Overdue), move down through Ongoing to Today -> child should be Prepare Slides
        app.handle_key(key(KeyCode::Char('g')));
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.selected_row().unwrap().name, "Overdue");
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "Ongoing");
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "Today");
        app.handle_key(key(KeyCode::Char('l')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "Prepare Slides");
        assert_eq!(
            app.target_breadcrumb(),
            "Today > events > Design Sync > Prepare Slides"
        );
    }

    #[test]
    fn done_command_toggles_frontmatter_and_updates_today() {
        let tmp = TempDir::new("done_cmd");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        let EntityRef::Project { path: proj_path } = storage.create_project("Work").unwrap() else {
            panic!("expected project");
        };
        let owner = TaskOwner::Project(proj_path);
        let EntityRef::Task { path: t1_path, .. } = storage.create_task(&owner, &[], "Alpha").unwrap() else {
            panic!("expected task");
        };
        let EntityRef::Task { path: t2_path, .. } = storage.create_task(&owner, &[], "Beta").unwrap() else {
            panic!("expected task");
        };
        let tasks_dir = tmp.path.join("projects").join("work").join("tasks");
        storage
            .save_markdown(
                &tasks_dir.join(format!("{}.md", t1_path[0])),
                "---\nname: Alpha\ndue: 2026-12-17 09:00\nremaining: 1h\nestimated: 2h\n---\n\n## Docs\n- Do alpha\n",
            )
            .unwrap();
        storage
            .save_markdown(
                &tasks_dir.join(format!("{}.md", t2_path[0])),
                "---\nname: Beta\ndue: 2026-12-17 11:00\nremaining: 1h\nestimated: 1h\n---\n\n## Docs\n- Do beta\n",
            )
            .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();

        // Calling /done on section header reports error
        app.selected_index = 0;
        app.execute_command_line("/done");
        assert!(app.status_message.as_ref().is_some_and(|(_, err)| *err));

        // Expand Today, projects, and Work so fallback selection lands on canonical Alpha
        app.expanded.insert(TreeNodeId::Section(SectionKind::Todays));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Projects));
        let work_id = TreeNodeId::Entity(EntityRef::Project {
            path: vec!["work".to_string()],
        });
        app.expanded.insert(work_id);
        app.rebuild_rows(None);

        // Select Alpha under `today` and open /details
        let alpha_today_idx = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Alpha")
            .unwrap();
        app.selected_index = alpha_today_idx;
        app.execute_command_line("/details");

        // Mark Alpha as done: excluded from `today`, marked done in `projects`, details updated
        app.execute_command_line("/done");
        assert_eq!(app.panel_mode, PanelMode::Details);
        assert!(app.data.projects[0].tasks.iter().find(|t| t.name == "Alpha").unwrap().done);
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Alpha")
        );
        // Active Beta sorts before done Alpha under Work
        let work_tasks: Vec<(&str, bool)> = app.data.projects[0]
            .tasks
            .iter()
            .map(|t| (t.name.as_str(), t.done))
            .collect();
        assert_eq!(work_tasks, vec![("Beta", false), ("Alpha", true)]);

        let alpha_canonical = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::Entity(EntityRef::Task { .. })) && r.name == "Alpha")
            .unwrap();
        assert_eq!(app.selected_index, alpha_canonical);
        assert!(app.rows[alpha_canonical].done);

        // Running /done again reopens Alpha and restores it to `today`
        app.execute_command_line("/done");
        assert!(!app.data.projects[0].tasks.iter().find(|t| t.name == "Alpha").unwrap().done);
        assert!(
            app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Alpha")
        );
    }

    #[test]
    fn task_command_on_today_header_and_item_sets_due_today() {
        let tmp = TempDir::new("task_on_today");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // Initially selected on `Today` header (below `Overdue`) -> /task creates in Inbox with due=2026-12-17
        assert_eq!(app.rows[0].name, "Overdue");
        assert_eq!(app.selected_row().unwrap().name, "Today");
        app.execute_command_line("/task Pay Rent, Buy Milk");
        assert!(app.data.projects.iter().any(|p| p.name == "Inbox"));
        assert_eq!(app.selected_row().unwrap().name, "Buy Milk");
        assert!(matches!(app.selected_row().unwrap().id, TreeNodeId::InTodays(_)));
        assert_eq!(
            app.target_breadcrumb(),
            "Today > projects > Inbox > Buy Milk"
        );

        let inbox = app.find_project(&["inbox".to_string()]).unwrap();
        assert_eq!(inbox.tasks.len(), 2);
        assert!(inbox.tasks.iter().all(|t| t.due == "2026-12-17"));

        // Creating a subtask while an item under `Today` is selected also sets due=2026-12-17
        app.execute_command_line("/task Confirm Receipt");
        assert_eq!(app.selected_row().unwrap().name, "Confirm Receipt");
        assert!(matches!(app.selected_row().unwrap().id, TreeNodeId::InTodays(_)));
    }

    #[test]
    fn update_popup_handles_dismiss_and_confirm() {
        let tmp = TempDir::new("update_popup");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        let info = UpdateInfo {
            remote_sha: "abcdef1234567890".to_string(),
            short_sha: "abcdef1".to_string(),
            summary: "Add feature X".to_string(),
        };

        // Receiving update info in Normal mode opens the pop-up notification
        app.set_available_update(info.clone());
        assert!(app.show_update_popup);
        assert!(!app.pending_update);

        // Dismissing with Esc hides popup without quitting
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.show_update_popup);
        assert!(app.update_dismissed);
        assert!(!app.should_quit);

        // Re-opening via /update command schedules pending_update and exits cleanly
        app.execute_command_line("/update");
        assert!(app.pending_update);
        assert!(app.should_quit);

        // Confirming directly from popup with Enter also schedules update
        let mut app2 = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();
        app2.set_available_update(info);
        app2.handle_key(key(KeyCode::Enter));
        assert!(!app2.show_update_popup);
        assert!(app2.pending_update);
        assert!(app2.should_quit);
    }

    #[test]
    fn overdue_section_lists_undone_tasks_blocks_creation_and_supports_done_edit_del() {
        let tmp = TempDir::new("overdue_section");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let storage = Storage::new(tmp.path.clone());
        storage.ensure_dirs().unwrap();

        // Past undone event AND its undone past task should both appear in Overdue
        let EntityRef::Event {
            project_path: ev_proj,
            slug: ev_slug,
        } = storage.create_event("Past Summit").unwrap()
        else {
            panic!("expected event");
        };
        storage
            .save_markdown(
                &tmp.path.join("events").join(format!("{ev_slug}.md")),
                "---\nname: Past Summit\nstart: 2026-12-10 09:00\nend: 2026-12-10 10:00\n---\n",
            )
            .unwrap();
        let ev_owner = TaskOwner::Event {
            project_path: ev_proj.clone(),
            slug: ev_slug.clone(),
        };
        let EntityRef::Task { path: ev_t, .. } =
            storage.create_task(&ev_owner, &[], "Event Followup").unwrap()
        else {
            panic!("expected task");
        };
        storage
            .save_markdown(
                &tmp.path
                    .join("events")
                    .join(&ev_slug)
                    .join("tasks")
                    .join(format!("{}.md", ev_t[0])),
                "---\nname: Event Followup\ndue: 2026-12-15 10:00\n---\n",
            )
            .unwrap();

        let EntityRef::Project { path: proj_path } = storage.create_project("Backend").unwrap()
        else {
            panic!("expected project");
        };
        let proj_owner = TaskOwner::Project(proj_path.clone());
        let tasks_dir = storage.project_dir(&proj_path).join("tasks");

        for (name, due, done) in [
            ("Recent Overdue", "2026-12-16 14:00", false),
            ("Older Overdue", "2026-12-12", false),
            ("Done Past", "2026-12-14", true),
            ("Due Today", "2026-12-17", false),
            ("Future Task", "2026-12-20", false),
            ("Undated Task", "", false),
        ] {
            let EntityRef::Task { path, .. } =
                storage.create_task(&proj_owner, &[], name).unwrap()
            else {
                panic!("expected task");
            };
            storage
                .save_markdown(
                    &tasks_dir.join(format!("{}.md", path[0])),
                    &format!("---\nname: {name}\ndue: {due}\ndone: {done}\n---\n"),
                )
                .unwrap();
        }

        // Subtask under a done project should be excluded from Overdue
        let EntityRef::Project { path: done_proj } = storage.create_project("Archived").unwrap()
        else {
            panic!("expected project");
        };
        storage
            .set_markdown_done(
                &storage.project_dir(&done_proj).join("_project.md"),
                true,
            )
            .unwrap();
        let done_owner = TaskOwner::Project(done_proj.clone());
        let EntityRef::Task { path: arch_t, .. } = storage
            .create_task(&done_owner, &[], "Archived Overdue")
            .unwrap()
        else {
            panic!("expected task");
        };
        storage
            .save_markdown(
                &storage
                    .project_dir(&done_proj)
                    .join("tasks")
                    .join(format!("{}.md", arch_t[0])),
                "---\nname: Archived Overdue\ndue: 2026-12-10\n---\n",
            )
            .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        assert!(app.expanded.is_empty());
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Overdue));
        app.rebuild_rows(None);
        let overdue_names: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOverdue(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(
            overdue_names,
            vec!["Recent Overdue", "Event Followup", "Older Overdue", "Past Summit"]
        );

        // Select Overdue section header and verify /project, /event, /task are all blocked
        let overdue_header_idx = app
            .rows
            .iter()
            .position(|r| r.id == TreeNodeId::Section(SectionKind::Overdue))
            .unwrap();
        app.selected_index = overdue_header_idx;
        let orig_projects = app.data.projects.len();
        let orig_events = app.data.events.len();

        for cmd in ["/project Nope", "/event Nope", "/task Nope"] {
            app.execute_command_line(cmd);
            let (msg, is_err) = app.status_message.as_ref().unwrap();
            assert!(*is_err, "{cmd} should error in Overdue");
            assert!(msg.contains("Overdue"));
        }
        assert_eq!(app.data.projects.len(), orig_projects);
        assert_eq!(app.data.events.len(), orig_events);

        // Move to first Overdue task (`Recent Overdue`) and verify creation is still blocked
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "Recent Overdue");
        assert_eq!(
            app.target_breadcrumb(),
            "Overdue > projects > Backend > Recent Overdue"
        );
        for cmd in ["/project Nope2", "/event Nope2", "/task Nope2"] {
            app.execute_command_line(cmd);
            assert!(app.status_message.as_ref().unwrap().1);
        }
        assert_eq!(app.data.projects.len(), orig_projects);
        assert_eq!(app.data.events.len(), orig_events);

        // /done on `Recent Overdue` marks it done and removes it from Overdue immediately
        app.execute_command_line("/done");
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Recent Overdue")
        );

        // Select `Event Followup` under Overdue and delete it via /del + y
        let followup_idx = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Event Followup")
            .unwrap();
        app.selected_index = followup_idx;
        app.execute_command_line("/del");
        app.handle_key(key(KeyCode::Char('y')));
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Event Followup")
        );

        // Remaining overdue task is only `Older Overdue`
        let remaining_overdue: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOverdue(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(remaining_overdue, vec!["Older Overdue", "Past Summit"]);
    }

    #[test]
    fn missing_date_symlinks_render_at_section_root_and_support_crud() {
        let tmp = TempDir::new("missing_date_symlinks");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        storage.create_event("Zeta Event").unwrap(); // undated
        storage.create_event("Standup").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events").join("standup.md"),
                "---\nname: Standup\nstart: 2026-12-17 09:00\n---\n",
            )
            .unwrap();
        let ev_owner = TaskOwner::Event {
            project_path: Vec::new(),
            slug: "standup".to_string(),
        };
        storage
            .create_task(&ev_owner, &[], "Alpha Event Task")
            .unwrap();

        storage.create_project("Work").unwrap();
        let work_owner = TaskOwner::Project(vec!["work".to_string()]);
        let EntityRef::Task { path: p_task, .. } =
            storage.create_task(&work_owner, &[], "Middle Task").unwrap()
        else {
            panic!("expected task");
        };
        storage
            .create_task(&work_owner, &p_task, "Beta Subtask")
            .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        for node in [
            TreeNodeId::Section(SectionKind::Events),
            TreeNodeId::Section(SectionKind::Projects),
            TreeNodeId::Entity(EntityRef::Event {
                project_path: Vec::new(),
                slug: "standup".to_string(),
            }),
            TreeNodeId::Entity(EntityRef::Project {
                path: vec!["work".to_string()],
            }),
            TreeNodeId::Entity(EntityRef::Task {
                owner: work_owner,
                path: p_task,
            }),
        ] {
            app.expanded.insert(node);
        }
        app.rebuild_rows(None);

        // Under `events`: undated event tasks and undated events are interleaved A-Z at depth 1
        let events_idx = app
            .rows
            .iter()
            .position(|r| r.id == TreeNodeId::Section(SectionKind::Events))
            .unwrap();
        let projects_idx = app
            .rows
            .iter()
            .position(|r| r.id == TreeNodeId::Section(SectionKind::Projects))
            .unwrap();
        let event_root_names: Vec<(&str, usize, bool)> = app.rows[events_idx + 1..projects_idx]
            .iter()
            .filter(|r| r.depth == 1)
            .map(|r| {
                (
                    r.name.as_str(),
                    r.depth,
                    matches!(r.id, TreeNodeId::InMissingDate(_)),
                )
            })
            .collect();
        assert_eq!(
            event_root_names,
            vec![
                ("Alpha Event Task", 1, true),
                ("Zeta Event", 1, false),
                ("Standup", 1, false),
            ]
        );

        // Under `projects`: undated project tasks/subtasks appear at depth 1 above project folders A-Z
        let project_root_names: Vec<(&str, usize, bool)> = app.rows[projects_idx + 1..]
            .iter()
            .filter(|r| r.depth == 1)
            .map(|r| {
                (
                    r.name.as_str(),
                    r.depth,
                    matches!(r.id, TreeNodeId::InMissingDate(_)),
                )
            })
            .collect();
        assert_eq!(
            project_root_names,
            vec![
                ("Beta Subtask", 1, true),
                ("Middle Task", 1, true),
                ("Work", 1, false),
            ]
        );

        // Selecting symlink shows canonical breadcrumb and /done removes symlink immediately
        let beta_link_idx = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::InMissingDate(_)) && r.name == "Beta Subtask")
            .unwrap();
        app.selected_index = beta_link_idx;
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Work > Middle Task > Beta Subtask"
        );
        app.execute_command_line("/done");
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InMissingDate(_)) && r.name == "Beta Subtask")
        );
        assert!(app.rows.iter().any(|r| {
            matches!(r.id, TreeNodeId::Entity(EntityRef::Task { .. }))
                && r.name == "Beta Subtask"
                && r.done
        }));

        // Deleting symlink removes both symlink and canonical task
        let alpha_link_idx = app
            .rows
            .iter()
            .position(|r| {
                matches!(r.id, TreeNodeId::InMissingDate(_)) && r.name == "Alpha Event Task"
            })
            .unwrap();
        app.selected_index = alpha_link_idx;
        app.execute_command_line("/del");
        app.handle_key(key(KeyCode::Char('y')));
        assert!(!app.rows.iter().any(|r| r.name == "Alpha Event Task"));
    }

    #[test]
    fn normal_mode_count_prefix_moves_with_j_k_and_g() {
        let tmp = TempDir::new("count_prefix");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        storage.create_project("Work").unwrap();
        let owner = TaskOwner::Project(vec!["work".to_string()]);
        for i in 1..=12 {
            storage
                .create_task(&owner, &[], &format!("Task {i:02}"))
                .unwrap();
        }

        let mut app = AppState::load_with_date(storage, today).unwrap();
        app.expanded.insert(TreeNodeId::Section(SectionKind::Projects));
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Overdue)));
        assert_eq!(app.selected_index, 0);

        // Leading 0 is ignored
        app.handle_key(key(KeyCode::Char('0')));
        assert_eq!(app.pending_count, None);

        // Multi-digit 12j moves 12 rows down
        type_str(&mut app, "12j");
        assert_eq!(app.selected_index, 12);
        assert_eq!(app.pending_count, None);

        // 5k moves 5 rows up
        type_str(&mut app, "5k");
        assert_eq!(app.selected_index, 7);

        // 99j clamps at last row
        type_str(&mut app, "99j");
        assert_eq!(app.selected_index, app.rows.len() - 1);

        // 99k clamps at first row
        type_str(&mut app, "99k");
        assert_eq!(app.selected_index, 0);

        // 3G jumps to 1-based line 3 (index 2, Today)
        type_str(&mut app, "3G");
        assert_eq!(app.selected_index, 2);
        assert_eq!(app.selected_row().unwrap().name, "Today");

        // 999G clamps to last row
        type_str(&mut app, "999G");
        assert_eq!(app.selected_index, app.rows.len() - 1);

        // 0G is treated as plain G (last row) since leading 0 is ignored
        app.selected_index = 0;
        type_str(&mut app, "0G");
        assert_eq!(app.selected_index, app.rows.len() - 1);

        // Non-motion key clears pending_count without moving
        app.selected_index = 2;
        app.handle_key(key(KeyCode::Char('4')));
        assert_eq!(app.pending_count, Some(4));
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.pending_count, None);
        assert_eq!(app.selected_index, 2);
    }

    #[test]
    fn normal_mode_fuzzy_search_filters_cycles_with_tab_and_expands_on_enter() {
        let tmp = TempDir::new("fuzzy_search");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        storage.create_event("Chap Kickoff").unwrap();
        storage.create_project("Book").unwrap();
        let owner = TaskOwner::Project(vec!["book".to_string()]);
        let EntityRef::Task { path: chap1, .. } =
            storage.create_task(&owner, &[], "Chap 01").unwrap()
        else {
            panic!("expected task");
        };
        storage
            .create_task(&owner, &chap1, "Chap 02 Nested")
            .unwrap();
        storage.create_task(&owner, &[], "Appendix").unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        assert!(app.expanded.is_empty());

        // Single `f` sets pending_f, non-`f` clears it
        app.handle_key(key(KeyCode::Char('f')));
        assert!(app.pending_f);
        assert_eq!(app.mode, AppMode::Normal);
        app.handle_key(key(KeyCode::Char('x')));
        assert!(!app.pending_f);

        // `ff` opens floating fuzzy search popup with empty results when input is empty
        type_str(&mut app, "ff");
        assert_eq!(app.mode, AppMode::FuzzySearch);
        assert!(app.fuzzy_matches().is_empty());

        // Live filtering narrows to matching Chap items (`c02` fuzzy-matches `Chap 02 Nested` first)
        type_str(&mut app, "chap");
        let names: Vec<String> = app.fuzzy_matches().into_iter().map(|m| m.name).collect();
        assert_eq!(names.len(), 3);
        assert!(names.contains(&"Chap Kickoff".to_string()));
        assert!(names.contains(&"Chap 01".to_string()));
        assert!(names.contains(&"Chap 02 Nested".to_string()));

        // Tab and Shift+Tab cycle forward and backward wrapping around
        assert_eq!(app.fuzzy_selected, 0);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.fuzzy_selected, 1);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.fuzzy_selected, 2);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.fuzzy_selected, 0);
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.fuzzy_selected, 2);

        // Esc cancels without expanding or moving selection
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.expanded.is_empty());
        assert_eq!(app.selected_row().unwrap().name, "Today");

        // `ff` + fuzzy subsequence `c02` + Enter expands collapsed ancestors and selects `Chap 02 Nested`
        type_str(&mut app, "ff");
        type_str(&mut app, "c02");
        assert_eq!(app.fuzzy_matches()[0].name, "Chap 02 Nested");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.selected_row().unwrap().name, "Chap 02 Nested");
    }

    #[test]
    fn overdue_uses_time_and_defaults_date_only_to_end_of_day() {
        let tmp = TempDir::new("overdue_time");
        let storage = Storage::new(tmp.path.clone());
        storage.ensure_dirs().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let now_afternoon = today.and_hms_opt(15, 0, 0).unwrap();

        fs::write(
            tmp.path.join("events").join("morning.md"),
            "---\nname: Morning Event\nstart: 2026-12-17 09:00\nend: 2026-12-17 10:00\n---\n",
        )
        .unwrap();
        fs::write(
            tmp.path.join("events").join("evening.md"),
            "---\nname: Evening Event\nstart: 2026-12-17 18:00\nend: 2026-12-17 19:00\n---\n",
        )
        .unwrap();

        let EntityRef::Project { path: proj_path } = storage.create_project("Work").unwrap() else {
            panic!("expected project");
        };
        let owner = TaskOwner::Project(proj_path.clone());
        let tasks_dir = storage.project_dir(&proj_path).join("tasks");
        for (name, due) in [
            ("Early Task", "2026-12-17 12:00"),
            ("Late Task", "2026-12-17 16:00"),
            ("Date Only Task", "2026-12-17"),
            ("Yesterday Task", "2026-12-16"),
        ] {
            let EntityRef::Task { path, .. } = storage.create_task(&owner, &[], name).unwrap() else {
                panic!("expected task");
            };
            storage
                .save_markdown(
                    &tasks_dir.join(format!("{}.md", path[0])),
                    &format!("---\nname: {name}\ndue: {due}\n---\n"),
                )
                .unwrap();
        }

        let mut app = AppState::load_with_datetime(storage, now_afternoon).unwrap();
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Overdue));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Todays));
        app.rebuild_rows(None);

        let overdue: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOverdue(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(overdue, vec!["Early Task", "Morning Event", "Yesterday Task"]);

        let todays: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InTodays(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(todays, vec!["Late Task", "Evening Event", "Date Only Task"]);

        // Advancing clock past 16:00 moves `Late Task` from Today to Overdue automatically
        app.set_now(today.and_hms_opt(16, 1, 0).unwrap());
        let overdue_after: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOverdue(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(
            overdue_after,
            vec!["Late Task", "Early Task", "Morning Event", "Yesterday Task"]
        );
        let todays_after: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InTodays(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(todays_after, vec!["Evening Event", "Date Only Task"]);
    }

    #[test]
    fn nested_projects_crud_collections_breadcrumbs_fuzzy_and_done() {
        let tmp = TempDir::new("nested_proj_app");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let storage = Storage::new(tmp.path.clone());
        let mut app = AppState::load_with_date(storage, today).unwrap();

        // Create parent project, then nested sub-projects using explicit paths
        app.execute_command_line("/project Parent");
        assert_eq!(app.target_breadcrumb(), "projects > Parent");
        app.execute_command_line("/project Parent/Child A, Parent/Child B");
        assert_eq!(app.target_breadcrumb(), "projects > Parent > Child B");

        // Create task inside Child B -> undated symlink appears at root of `projects`
        app.execute_command_line("/task Sub Undated");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child B > Sub Undated"
        );
        assert!(app.rows.iter().any(|r| {
            matches!(r.id, TreeNodeId::InMissingDate(_))
                && r.depth == 1
                && r.name == "Sub Undated"
        }));

        // Creating a grandchild project explicitly by path nests inside Child B
        app.execute_command_line("/project Parent/Child B/Grandchild");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child B > Grandchild"
        );

        // Add due-today and overdue tasks inside Grandchild
        let gc_path = vec![
            "parent".to_string(),
            "child-b".to_string(),
            "grandchild".to_string(),
        ];
        let gc_owner = TaskOwner::Project(gc_path.clone());
        let EntityRef::Task { path: t_today, .. } = app
            .storage
            .create_task_with_due(&gc_owner, &[], "GC Today", Some("2026-12-17 23:00"))
            .unwrap()
        else {
            panic!("expected task");
        };
        let EntityRef::Task { path: t_late, .. } = app
            .storage
            .create_task_with_due(&gc_owner, &[], "GC Overdue", Some("2026-12-15"))
            .unwrap()
        else {
            panic!("expected task");
        };
        let _ = (t_today, t_late);
        app.reload_from_disk(None).unwrap();

        let today_names: Vec<String> = app
            .collect_todays_items()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(today_names, vec!["GC Today"]);
        let overdue_names: Vec<String> = app
            .collect_overdue_tasks()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(overdue_names, vec!["GC Overdue"]);

        // Fuzzy search finds nested sub-project and its task with full breadcrumb
        app.handle_key(key(KeyCode::Char('f')));
        app.handle_key(key(KeyCode::Char('f')));
        type_str(&mut app, "grandchild");
        let hits = app.fuzzy_matches();
        assert_eq!(hits[0].name, "Grandchild");
        assert_eq!(hits[0].breadcrumb, "projects > Parent > Child B");
        app.handle_key(key(KeyCode::Esc));

        // Marking Parent done excludes all nested tasks from Today, Overdue, and missing-date symlinks
        let parent_idx = app
            .rows
            .iter()
            .position(|r| r.name == "Parent")
            .unwrap();
        app.selected_index = parent_idx;
        app.execute_command_line("/done");
        assert!(app.collect_todays_items().is_empty());
        assert!(app.collect_overdue_tasks().is_empty());
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InMissingDate(_)))
        );
    }

    #[test]
    fn command_and_project_destination_tab_and_shift_tab_cycling() {
        let tmp = TempDir::new("cmd_dest_tab");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // Command-name cycling on `/de` (["/details", "/del"])
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "de");
        assert_eq!(app.command_selected, 0);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.command_selected, 1);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.command_selected, 0);
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.command_selected, 1);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/del ");
        app.handle_key(key(KeyCode::Esc));

        // Create Parent > Child > Grandchild, plus Alpha at root via explicit leading `/`
        app.execute_command_line("/project Parent");
        app.execute_command_line("/project Parent/Child");
        app.execute_command_line("/project Parent/Child/Grandchild");
        app.execute_command_line("/project /Alpha");
        assert_eq!(app.target_breadcrumb(), "projects > Alpha");

        // Typing `/project par` completes 1 level only (`Parent`, NOT `Child` or `Grandchild`)
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "project par");
        let (replace_start, leaf, matches) = app.active_path_completion().unwrap();
        assert_eq!(&app.command_input[replace_start..], "par");
        assert_eq!(leaf, "par");
        assert_eq!(matches, vec!["Parent"]);

        // Enter ONLY fills `Parent/` and stays in Command mode (does not create yet)
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_input, "/project Parent/");

        // Next level shows direct child only (`Child`, NOT `Grandchild`)
        let (_, leaf, matches) = app.active_path_completion().unwrap();
        assert_eq!(leaf, "");
        assert_eq!(matches, vec!["Child"]);

        // Enter drills into `/project Parent/Child/`
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/project Parent/Child/");
        let (_, _, matches) = app.active_path_completion().unwrap();
        assert_eq!(matches, vec!["Grandchild"]);

        // Typing a non-matching leaf hides completion; Enter creates inside Parent/Child
        type_str(&mut app, "LeafNew");
        assert!(app.active_path_completion().is_none());
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child > LeafNew"
        );

        // Plain `/project BrandNew` (no `/`, no match) while a nested project is selected creates under it
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "project SubFromSel");
        assert!(app.active_path_completion().is_none());
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child > LeafNew > SubFromSel"
        );

        // Plain `/project` while a task inside a project is selected creates inside that task's owning project
        app.execute_command_line("/task TaskInSub");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child > LeafNew > SubFromSel > TaskInSub"
        );
        app.execute_command_line("/project SiblingProj");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child > LeafNew > SubFromSel > SiblingProj"
        );

        // Explicit leading `/` escapes back to root even when a nested project is selected
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "project /BrandNew");
        assert!(app.active_path_completion().is_none());
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.target_breadcrumb(), "projects > BrandNew");

        // Tab / BackTab cycle forward / backward across root matches on `/project `
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "project ");
        let (_, _, matches) = app.active_path_completion().unwrap();
        assert_eq!(matches, vec!["Alpha", "BrandNew", "Parent"]);
        assert_eq!(app.project_dest_selected, 0);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.project_dest_selected, 1);
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.project_dest_selected, 0);
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.project_dest_selected, 2); // wraps to Parent
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/project Parent/");
        app.handle_key(key(KeyCode::Esc));

        // Batch create inside Parent using explicit paths
        app.execute_command_line("/project Parent/Sub1, Parent/Sub2");
        assert_eq!(app.target_breadcrumb(), "projects > Parent > Sub2");
        assert!(
            app.find_project(&["parent".to_string(), "sub1".to_string()])
                .is_some()
        );

        // Unknown parent path reports an error without creating anything
        app.execute_command_line("/project Missing/Nope");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("not found"))
        );
    }

    #[test]
    fn task_path_completion_and_nested_creation() {
        let tmp = TempDir::new("task_path_completion");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // Build hierarchy:
        // - projects: Work > Backend (sub-project) > API (task) > Auth (subtask), Work > Docs > Readme,
        //   Work > Archived (done), DoneProj (done)
        // - events: Launch > Checklist, DoneEvent (done)
        app.execute_command_line("/project Work");
        app.execute_command_line("/project Work/Backend");
        app.execute_command_line("/task API");
        app.execute_command_line("/task Auth");
        app.rebuild_rows(Some(TreeNodeId::Entity(EntityRef::Project {
            path: vec!["work".to_string()],
        })));
        app.execute_command_line("/task Docs");
        app.execute_command_line("/task Readme");
        app.rebuild_rows(Some(TreeNodeId::Entity(EntityRef::Project {
            path: vec!["work".to_string()],
        })));
        app.execute_command_line("/task Archived");
        app.execute_command_line("/done");
        app.execute_command_line("/project /DoneProj");
        app.execute_command_line("/done");
        app.execute_command_line("/event /Launch");
        app.execute_command_line("/task Checklist");
        app.execute_command_line("/event /DoneEvent");
        app.execute_command_line("/done");

        // Regardless of selection position (even `projects` header, `events` header, or nested task),
        // `/task ` suggests top-level undone projects AND events only (1 level at a time).
        for sel in [
            TreeNodeId::Section(SectionKind::Projects),
            TreeNodeId::Section(SectionKind::Events),
            TreeNodeId::Section(SectionKind::Todays),
            TreeNodeId::Entity(EntityRef::Task {
                owner: TaskOwner::Project(vec!["work".to_string(), "backend".to_string()]),
                path: vec!["api".to_string()],
            }),
        ] {
            app.rebuild_rows(Some(sel));
            app.handle_key(key(KeyCode::Char('/')));
            type_str(&mut app, "task ");
            assert!(app.is_path_command_input());
            let (_, leaf, matches) = app.active_path_completion().unwrap();
            assert_eq!(leaf, "");
            assert_eq!(matches, vec!["Launch", "Work"]);
            app.handle_key(key(KeyCode::Esc));
        }

        // From `projects` header, Tab/BackTab cycle across top-level matches and drill down 1 level at a time
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Projects)));
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "task ");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.project_dest_selected, 1); // Work
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.project_dest_selected, 0); // Launch
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_input, "/task Work/");

        // Inside `Work/`: direct sub-project (`Backend`) and direct undone task (`Docs`), NOT `API`/`Readme`/`Archived`
        let (_, leaf, matches) = app.active_path_completion().unwrap();
        assert_eq!(leaf, "");
        assert_eq!(matches, vec!["Backend", "Docs"]);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/task Work/Backend/");

        // Inside `Work/Backend/`: direct task `API` (not `Auth`)
        let (_, _, matches) = app.active_path_completion().unwrap();
        assert_eq!(matches, vec!["API"]);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/task Work/Backend/API/");

        // Inside `Work/Backend/API/`: direct subtask `Auth`
        let (_, _, matches) = app.active_path_completion().unwrap();
        assert_eq!(matches, vec!["Auth"]);

        // Typing a non-matching leaf hides completion; Enter creates nested subtask from `projects` header
        type_str(&mut app, "RateLimit");
        assert!(app.active_path_completion().is_none());
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Work > Backend > API > RateLimit"
        );

        // From `events` header, drill into an event and create a nested subtask
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Events)));
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "task la");
        let (_, leaf, matches) = app.active_path_completion().unwrap();
        assert_eq!(leaf, "la");
        assert_eq!(matches, vec!["Launch"]);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/task Launch/");
        let (_, _, matches) = app.active_path_completion().unwrap();
        assert_eq!(matches, vec!["Checklist"]);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/task Launch/Checklist/");
        type_str(&mut app, "Verify DNS");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.target_breadcrumb(),
            "events > Launch > Checklist > Verify DNS"
        );

        // Mixed batch while `Today` is selected: explicit path gets NO due date; plain name goes in Inbox with due=today
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Todays)));
        app.execute_command_line("/task Work/Backend/Metrics, Launch/Standup, TodayErrand");
        let metrics = app
            .find_task(
                &TaskOwner::Project(vec!["work".to_string(), "backend".to_string()]),
                &["metrics".to_string()],
            )
            .unwrap();
        assert_eq!(metrics.due, "");
        let standup = app
            .find_task(
                &TaskOwner::Event {
                    project_path: Vec::new(),
                    slug: "launch".to_string(),
                },
                &["standup".to_string()],
            )
            .unwrap();
        assert_eq!(standup.due, "");
        let errand = app
            .find_task(
                &TaskOwner::Project(vec!["inbox".to_string()]),
                &["todayerrand".to_string()],
            )
            .unwrap();
        assert_eq!(errand.due, "2026-12-17");

        // Creating a task or project while a missing-date symlink is selected targets that task / its owning project
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Projects));
        app.rebuild_rows(Some(TreeNodeId::InMissingDate(EntityRef::Task {
            owner: TaskOwner::Project(vec!["work".to_string()]),
            path: vec!["docs".to_string()],
        })));
        app.execute_command_line("/task FromSymlink");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Work > Docs > FromSymlink"
        );
        app.execute_command_line("/project FromSymlinkProj");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Work > FromSymlinkProj"
        );

        // Unknown parent path, empty leaf, and leading slash report errors atomically
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Projects)));
        app.execute_command_line("/task Missing/Nope");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("not found"))
        );
        app.execute_command_line("/task Work/");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("cannot be empty"))
        );
        app.execute_command_line("/task Work/ShouldNotExist, Missing/Bad");
        assert!(
            app.find_task(
                &TaskOwner::Project(vec!["work".to_string()]),
                &["shouldnotexist".to_string()]
            )
            .is_none()
        );

        // Overdue guard blocks all `/task` creation (both plain and explicit paths)
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Overdue)));
        app.execute_command_line("/task Work/Nope");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("Overdue"))
        );
        app.execute_command_line("/task Nope");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("Overdue"))
        );
        // Completion still shows top-level projects/events regardless of selection
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "task ");
        assert_eq!(
            app.active_path_completion().unwrap().2,
            vec!["Inbox", "Launch", "Work"]
        );
        app.handle_key(key(KeyCode::Esc));
    }

    #[test]
    fn command_mode_only_triggered_by_slash_in_normal_mode() {
        let tmp = TempDir::new("cmd_mode_key");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();
        app.execute_command_line("/project Alpha");

        // In Normal mode, `:` does NOT enter Command mode; `/` does.
        assert_eq!(app.mode, AppMode::Normal);
        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(app.mode, AppMode::Normal);
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Command);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Normal);

        // In Details mode (right pane focused), `/` enters Command mode while `:` does not.
        app.execute_command_line("/details");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.mode, AppMode::Details);
        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(app.mode, AppMode::Details);
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Command);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Details);
    }

    #[test]
    fn ongoing_section_is_exclusive_blocks_creation_and_clears_on_done() {
        let tmp = TempDir::new("ongoing_section");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let now = today.and_hms_opt(12, 0, 0).unwrap();

        storage.create_project("Work").unwrap();
        let owner = TaskOwner::Project(vec!["work".to_string()]);
        let EntityRef::Task { path: t_today, .. } =
            storage.create_task(&owner, &[], "Today WIP").unwrap()
        else {
            panic!("expected task");
        };
        let EntityRef::Task { path: t_overdue, .. } =
            storage.create_task(&owner, &[], "Overdue WIP").unwrap()
        else {
            panic!("expected task");
        };
        let tasks_dir = tmp.path.join("projects").join("work").join("tasks");
        storage
            .save_markdown(
                &tasks_dir.join(format!("{}.md", t_today[0])),
                "---\nname: Today WIP\ndue: 2026-12-17 18:00\n---\n",
            )
            .unwrap();
        storage
            .save_markdown(
                &tasks_dir.join(format!("{}.md", t_overdue[0])),
                "---\nname: Overdue WIP\ndue: 2026-12-15\n---\n",
            )
            .unwrap();

        let mut app = AppState::load_with_datetime(storage, now).unwrap();
        assert_eq!(app.rows[1].name, "Ongoing");

        // Expand Overdue, Ongoing, Today
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Overdue));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Ongoing));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Todays));
        app.rebuild_rows(None);

        // Mark Today WIP as ongoing -> moves exclusively from Today to Ongoing
        let today_wip_idx = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Today WIP")
            .unwrap();
        app.selected_index = today_wip_idx;
        app.execute_command_line("/ongoing");
        assert!(
            app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOngoing(_)) && r.name == "Today WIP")
        );
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Today WIP")
        );

        // Mark Overdue WIP as ongoing -> moves exclusively from Overdue to Ongoing (sorted desc)
        let overdue_wip_idx = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Overdue WIP")
            .unwrap();
        app.selected_index = overdue_wip_idx;
        app.execute_command_line("/ongoing");
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Overdue WIP")
        );
        let ongoing_names: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOngoing(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(ongoing_names, vec!["Today WIP", "Overdue WIP"]);

        // Creating /project, /event, /task inside Ongoing is blocked
        let ongoing_header_idx = app
            .rows
            .iter()
            .position(|r| r.id == TreeNodeId::Section(SectionKind::Ongoing))
            .unwrap();
        app.selected_index = ongoing_header_idx;
        for cmd in ["/project Foo", "/event Bar", "/task Baz"] {
            app.execute_command_line(cmd);
            let (msg, is_err) = app.status_message.as_ref().unwrap();
            assert!(*is_err, "{cmd} should error in Ongoing");
            assert!(msg.contains("Ongoing"));
        }

        // Marking an ongoing task /done clears ongoing and removes it from Ongoing
        let first_ongoing_idx = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::InOngoing(_)) && r.name == "Today WIP")
            .unwrap();
        app.selected_index = first_ongoing_idx;
        assert_eq!(
            app.target_breadcrumb(),
            "Ongoing > projects > Work > Today WIP"
        );
        app.execute_command_line("/done");
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOngoing(_)) && r.name == "Today WIP")
        );
        let saved_task = app
            .find_task(&owner, &t_today)
            .unwrap();
        assert!(saved_task.done);
        assert!(!saved_task.ongoing);
    }

    #[test]
    fn prevents_duplicate_siblings_in_create_batch_and_edit_rename() {
        let tmp = TempDir::new("no_dup_siblings_app");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // In-batch duplicate on Today does not create an empty Inbox project
        app.execute_command_line("/task Pay, pay");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("already exists"))
        );
        assert!(app.find_project(&["inbox".to_string()]).is_none());

        // Atomic batch rejection for events and projects
        app.execute_command_line("/event Sync");
        app.execute_command_line("/event Demo, Sync");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("already exists"))
        );
        assert!(app.find_event(&[], "demo").is_none());

        app.execute_command_line("/project Work");
        app.execute_command_line("/project /Other, /Work");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("already exists"))
        );
        assert!(app.find_project(&["other".to_string()]).is_none());

        // Duplicate done sibling is also blocked
        app.execute_command_line("/project /Work/DoneSub");
        app.execute_command_line("/done");
        app.execute_command_line("/project /Work/donesub");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("already exists"))
        );
        assert_eq!(app.find_project(&["work".to_string()]).unwrap().projects.len(), 1);

        // Same name allowed under a different parent
        app.execute_command_line("/project /Other");
        app.execute_command_line("/project /Other/DoneSub");
        assert!(
            app.find_project(&["other".to_string(), "donesub".to_string()])
                .is_some()
        );

        // Option A: direct task and sub-project under Work may share the same name
        app.execute_command_line("/task /Work/DoneSub");
        assert!(
            app.find_task(
                &TaskOwner::Project(vec!["work".to_string()]),
                &["donesub".to_string()],
            )
            .is_some()
        );

        // Duplicate rename via external /edit is reverted and reports an error
        app.execute_command_line("/task /Work/Alpha");
        app.execute_command_line("/task /Work/Beta");
        app.execute_command_line("/edit");
        let (entity, path) = app.pending_edit.take().expect("expected pending_edit");
        let original = fs::read_to_string(&path).unwrap();
        fs::write(&path, original.replace("name: Beta", "name: alpha")).unwrap();
        app.finish_external_edit(entity.clone(), path.clone(), Some(original.clone()), None);
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("already exists"))
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        // Recasing own name via external /edit is still allowed
        let recased = original.replace("name: Beta", "name: BETA");
        fs::write(&path, &recased).unwrap();
        app.finish_external_edit(entity, path.clone(), Some(original), None);
        assert!(!app.status_message.as_ref().unwrap().1);
        assert_eq!(app.selected_row().unwrap().name, "BETA");
    }

    #[test]
    fn ongoing_supports_events_exclusively_with_independent_child_tasks() {
        let tmp = TempDir::new("ongoing_events");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let storage = Storage::new(tmp.path.clone());
        storage.create_event("Live Conf").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events").join("live-conf.md"),
                "---\nname: Live Conf\nstart: 2026-12-17 09:00\nend: 2026-12-17 18:00\n---\n",
            )
            .unwrap();
        let ev_owner = TaskOwner::Event {
            project_path: Vec::new(),
            slug: "live-conf".to_string(),
        };
        storage
            .create_task_with_due(&ev_owner, &[], "Conf Prep", Some("2026-12-17"))
            .unwrap();
        storage.create_event("Multi Day").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events").join("multi-day.md"),
                "---\nname: Multi Day\nstart: 2026-12-16\nend: 2026-12-18\n---\n",
            )
            .unwrap();
        storage.create_event("Past Summit").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events").join("past-summit.md"),
                "---\nname: Past Summit\nstart: 2026-12-15 09:00\nend: 2026-12-15 17:00\n---\n",
            )
            .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        app.set_now(today.and_hms_opt(12, 0, 0).unwrap());
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Ongoing));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Todays));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Overdue));
        app.rebuild_rows(None);

        // Live Conf (09:00-18:00) and Multi Day (12/16-12/18) are automatically ongoing at 12:00
        let ongoing_names: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOngoing(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(ongoing_names, vec!["Multi Day", "Live Conf"]);
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Live Conf")
        );
        // Child task stays independent in Today
        assert!(
            app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Conf Prep")
        );
        // Past Summit stays in Overdue
        assert!(
            app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Past Summit")
        );

        // Manual /ongoing on an event is rejected (strictly time-derived)
        app.rebuild_rows(Some(TreeNodeId::Entity(EntityRef::Event {
            project_path: Vec::new(),
            slug: "past-summit".to_string(),
        })));
        app.execute_command_line("/ongoing");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("automatically"))
        );

        // Advancing clock past 18:00 moves Live Conf automatically from Ongoing to Overdue
        app.set_now(today.and_hms_opt(18, 1, 0).unwrap());
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOngoing(_)) && r.name == "Live Conf")
        );
        assert!(
            app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Live Conf")
        );

        // Moving clock before 09:00 puts Live Conf in Today (not Ongoing or Overdue)
        app.set_now(today.and_hms_opt(8, 30, 0).unwrap());
        assert!(
            app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Live Conf")
        );

        // Marking Multi Day /done removes it from Ongoing
        app.rebuild_rows(Some(TreeNodeId::InOngoing(EntityRef::Event {
            project_path: Vec::new(),
            slug: "multi-day".to_string(),
        })));
        app.execute_command_line("/done");
        assert!(app.find_event(&[], "multi-day").unwrap().done);
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOngoing(_)) && r.name == "Multi Day")
        );
    }

    #[test]
    fn project_nested_events_crud_collections_breadcrumbs_fuzzy_and_done() {
        let tmp = TempDir::new("proj_nested_events");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();
        app.set_now(today.and_hms_opt(12, 0, 0).unwrap());

        // Create Work > Sub and nest events via current selection and explicit path
        app.execute_command_line("/project Work");
        app.execute_command_line("/event Sprint Sync");
        assert_eq!(app.target_breadcrumb(), "projects > Work > Sprint Sync");
        app.execute_command_line("/task Demo Prep");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Work > Sprint Sync > Demo Prep"
        );

        // Explicit leading `/` escapes to root `events/`
        app.execute_command_line("/event /Solo Meetup");
        assert_eq!(app.target_breadcrumb(), "events > Solo Meetup");

        // Explicit path `/event Work/Release Review` nests inside Work
        app.execute_command_line("/event Work/Release Review");
        assert_eq!(app.target_breadcrumb(), "projects > Work > Release Review");

        // `/event ` path completion suggests active project names
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "event w");
        let (_, leaf, matches) = app.active_path_completion().unwrap();
        assert_eq!(leaf, "w");
        assert_eq!(matches, vec!["Work"]);
        app.handle_key(key(KeyCode::Esc));

        // `/task Work/Sprint Sync/Slide Deck` creates a task inside the project-nested event
        app.execute_command_line("/task Work/Sprint Sync/Slide Deck");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Work > Sprint Sync > Slide Deck"
        );

        // Set Sprint Sync to live right now (10:00-14:00) -> appears in Ongoing
        let sprint_path = app
            .find_event(&["work".to_string()], "sprint-sync")
            .unwrap()
            .file_path
            .clone();
        app.storage
            .save_markdown(
                &sprint_path,
                "---\nname: Sprint Sync\nstart: 2026-12-17 10:00\nend: 2026-12-17 14:00\n---\n",
            )
            .unwrap();
        app.reload_from_disk(None).unwrap();
        assert!(
            app.collect_ongoing_tasks()
                .iter()
                .any(|(_, name)| name == "Sprint Sync")
        );

        // Fuzzy search finds project-nested event and its task
        app.fuzzy_input = "slide deck".to_string();
        let fuzzy = app.fuzzy_matches();
        assert!(fuzzy.iter().any(|m| m.name == "Slide Deck" && m.breadcrumb == "projects > Work > Sprint Sync"));

        // Marking parent project Work `done: true` excludes its nested event from Ongoing & missing-date symlinks
        app.rebuild_rows(Some(TreeNodeId::Entity(EntityRef::Project {
            path: vec!["work".to_string()],
        })));
        app.execute_command_line("/done");
        assert!(
            !app.collect_ongoing_tasks()
                .iter()
                .any(|(_, name)| name == "Sprint Sync")
        );
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Projects));
        app.rebuild_rows(None);
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InMissingDate(_)) && r.name == "Release Review")
        );
    }
}
