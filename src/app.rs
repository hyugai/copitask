mod creation;
mod hierarchy;

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};

use anyhow::Result;
use chrono::{Local, NaiveDate, NaiveDateTime, Timelike};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use creation::CreateKind;

use crate::commands::{
    ParsedCommand, autocomplete_candidate, matching_commands, parse_command,
};
use crate::embedded_editor::EmbeddedEditor;
use crate::model::{
    EntityRef, EventItem, ProjectItem, SectionKind, StoreData, TaskItem, TaskOwner, TreeNodeId,
    TreeRow,
};
use crate::storage::{
    DeletedEntityRecord, EntitySnapshot, Storage, parse_frontmatter, set_frontmatter_field,
};
use crate::sync::{SyncEvent, SyncHandle, SyncStatus};
use crate::update::{self, UpdateInfo};

/// Modal interaction state matching the Vim-style workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppMode {
    Normal,
    Visual { anchor: usize },
    Details,
    Command,
    FuzzySearch,
    Edit,
    ConfirmDelete { target: EntityRef, label: String },
    ConfirmPaste { target_id: TreeNodeId, target_name: String },
}

enum HierarchyUndoEntry {
    Deleted(Vec<DeletedEntityRecord>),
    Pasted(Vec<EntityRef>),
}

/// Sub-mode inside Command mode (`/` prompt): starts in `Insert`, `Esc` enters `Normal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CommandInputMode {
    #[default]
    Insert,
    Normal,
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

fn is_cmd_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn next_word_col(line: &str, col: usize) -> usize {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return 0;
    }
    let last = chars.len() - 1;
    let mut i = col.min(last);
    if is_cmd_word_char(chars[i]) {
        while i < last && is_cmd_word_char(chars[i]) {
            i += 1;
        }
    } else if !chars[i].is_whitespace() {
        while i < last && !chars[i].is_whitespace() && !is_cmd_word_char(chars[i]) {
            i += 1;
        }
    }
    while i < last && chars[i].is_whitespace() {
        i += 1;
    }
    i
}

fn prev_word_col(line: &str, col: usize) -> usize {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() || col == 0 {
        return 0;
    }
    let mut i = col.min(chars.len()).saturating_sub(1);
    while i > 0 && chars[i].is_whitespace() {
        i -= 1;
    }
    if is_cmd_word_char(chars[i]) {
        while i > 0 && is_cmd_word_char(chars[i - 1]) {
            i -= 1;
        }
    } else if !chars[i].is_whitespace() {
        while i > 0 && !chars[i - 1].is_whitespace() && !is_cmd_word_char(chars[i - 1]) {
            i -= 1;
        }
    }
    i
}

fn end_word_col(line: &str, col: usize) -> usize {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return 0;
    }
    let last = chars.len() - 1;
    let mut i = col.min(last);
    if i < last {
        i += 1;
    }
    while i < last && chars[i].is_whitespace() {
        i += 1;
    }
    if is_cmd_word_char(chars[i]) {
        while i < last && is_cmd_word_char(chars[i + 1]) {
            i += 1;
        }
    } else if !chars[i].is_whitespace() {
        while i < last && !chars[i + 1].is_whitespace() && !is_cmd_word_char(chars[i + 1]) {
            i += 1;
        }
    }
    i
}

fn first_non_ws_col(line: &str) -> usize {
    line.chars()
        .position(|c| !c.is_whitespace())
        .unwrap_or(0)
}

fn next_word_end_exclusive(line: &str, col: usize) -> usize {
    let chars: Vec<char> = line.chars().collect();
    let len = chars.len();
    if col >= len {
        return len;
    }
    let mut i = col;
    if is_cmd_word_char(chars[i]) {
        while i < len && is_cmd_word_char(chars[i]) {
            i += 1;
        }
    } else if !chars[i].is_whitespace() {
        while i < len && !chars[i].is_whitespace() && !is_cmd_word_char(chars[i]) {
            i += 1;
        }
    }
    while i < len && chars[i].is_whitespace() {
        i += 1;
    }
    i
}

fn find_char_col(line: &str, col: usize, kind: char, target: char, count: usize) -> Option<usize> {
    let chars: Vec<char> = line.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let mut remaining = count.max(1);
    match kind {
        'f' | 't' => {
            for (idx, &ch) in chars.iter().enumerate().skip(col.saturating_add(1)) {
                if ch == target {
                    remaining -= 1;
                    if remaining == 0 {
                        return if kind == 't' {
                            Some(idx.saturating_sub(1))
                        } else {
                            Some(idx)
                        };
                    }
                }
            }
            None
        }
        'F' | 'T' => {
            for idx in (0..col.min(chars.len())).rev() {
                if chars[idx] == target {
                    remaining -= 1;
                    if remaining == 0 {
                        return if kind == 'T' {
                            Some((idx + 1).min(chars.len().saturating_sub(1)))
                        } else {
                            Some(idx)
                        };
                    }
                }
            }
            None
        }
        _ => None,
    }
}

fn invert_find_kind(kind: char) -> char {
    match kind {
        'f' => 'F',
        'F' => 'f',
        't' => 'T',
        'T' => 't',
        _ => kind,
    }
}

/// Complete application state for `copitask`.
pub struct AppState {
    pub storage: Storage,
    pub data: StoreData,
    pub today: NaiveDate,
    pub now: NaiveDateTime,
    next_change: Option<NaiveDateTime>,
    pub mode: AppMode,
    pub return_mode: AppMode,
    pub panel_mode: PanelMode,
    pub expanded: HashSet<TreeNodeId>,
    pub rows: Vec<TreeRow>,
    pub selected_index: usize,
    pub details_scroll: u16,
    pub command_input: String,
    pub command_cursor: usize,
    pub command_mode: CommandInputMode,
    command_undo: Vec<(String, usize)>,
    command_insert_dirty: bool,
    command_count: Option<usize>,
    command_op: Option<char>,
    command_pending_find: Option<char>,
    command_last_find: Option<(char, char)>,
    command_pending_esc: bool,
    pub command_selected: usize,
    pub project_dest_selected: usize,
    pub fuzzy_input: String,
    pub fuzzy_cursor: usize,
    pub fuzzy_selected: usize,
    pub pending_f: bool,
    pub status_message: Option<(String, bool)>,
    pub pending_g: bool,
    pub pending_count: Option<usize>,
    pending_op: Option<(char, Option<usize>)>,
    pub pending_edit: Option<(EntityRef, PathBuf)>,
    pub embedded_editor: Option<EmbeddedEditor>,
    raw_markdown_cache: RefCell<Option<(EntityRef, String)>>,
    pub yank_register: YankRegister,
    pub entity_clipboard: Vec<EntitySnapshot>,
    hierarchy_undo: Vec<HierarchyUndoEntry>,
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
            now: now.with_nanosecond(0).unwrap(),
            next_change: None,
            mode: AppMode::Normal,
            return_mode: AppMode::Normal,
            panel_mode: PanelMode::Hidden,
            expanded,
            rows: Vec::new(),
            selected_index: 0,
            details_scroll: 0,
            command_input: String::new(),
            command_cursor: 0,
            command_mode: CommandInputMode::Insert,
            command_undo: Vec::new(),
            command_insert_dirty: false,
            command_count: None,
            command_op: None,
            command_pending_find: None,
            command_last_find: None,
            command_pending_esc: false,
            command_selected: 0,
            project_dest_selected: 0,
            fuzzy_input: String::new(),
            fuzzy_cursor: 0,
            fuzzy_selected: 0,
            pending_f: false,
            status_message: None,
            pending_g: false,
            pending_count: None,
            pending_op: None,
            pending_edit: None,
            embedded_editor: None,
            raw_markdown_cache: RefCell::new(None),
            yank_register: YankRegister::default(),
            entity_clipboard: Vec::new(),
            hierarchy_undo: Vec::new(),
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

    pub fn refresh_clock(&mut self) {
        self.set_now(Local::now().naive_local());
    }

    /// Rebuild on clock jumps backwards, day changes, and the next event or deadline.
    pub fn set_now(&mut self, new_now: NaiveDateTime) {
        let new_now = new_now.with_nanosecond(0).unwrap();
        let previous = std::mem::replace(&mut self.now, new_now);
        if new_now.date() != self.today {
            self.today = new_now.date();
            if let Err(err) = self.reload_from_disk(None) {
                self.set_status(format!("Reload failed: {err}"), true);
                self.rebuild_rows(None);
            }
        } else if new_now < previous || self.next_change.is_some_and(|at| new_now >= at) {
            self.rebuild_rows(None);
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
                    let is_sync_paused_msg = self
                        .status_message
                        .as_ref()
                        .is_some_and(|(msg, is_err)| *is_err && msg.starts_with("Sync paused"));
                    if (matches!(status, SyncStatus::Synced | SyncStatus::Partial(_))
                        && is_sync_paused_msg)
                        || (matches!(status, SyncStatus::Partial(_))
                            && self
                                .status_message
                                .as_ref()
                                .is_some_and(|(_, error)| !error))
                    {
                        self.clear_status();
                    }
                    if let SyncStatus::Offline(reason) = &status
                        && reason.starts_with("Sync paused")
                    {
                        self.set_status(reason.clone(), true);
                    }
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
            AppMode::Visual { anchor } => self.handle_visual_key(key, anchor),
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
            AppMode::ConfirmPaste { target_id, .. } => {
                self.handle_confirm_paste_key(key, target_id)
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
                self.pending_op = None;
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

        if let Some((op, pre_count)) = self.pending_op.take() {
            if self.rows.is_empty() {
                self.pending_g = false;
                return;
            }
            let last = self.rows.len() - 1;
            let cur = self.selected_index.min(last);
            match (code, mods) {
                (KeyCode::Char(ch), KeyModifiers::NONE) if ch == op => {
                    let n = pre_count
                        .unwrap_or(1)
                        .saturating_mul(count.unwrap_or(1))
                        .max(1);
                    let hi = cur.saturating_add(n.saturating_sub(1)).min(last);
                    self.apply_hierarchy_operator(op, cur, hi);
                }
                (KeyCode::Char('j'), KeyModifiers::NONE) | (KeyCode::Down, _) => {
                    let step = pre_count
                        .unwrap_or(1)
                        .saturating_mul(count.unwrap_or(1))
                        .max(1);
                    let hi = cur.saturating_add(step).min(last);
                    self.apply_hierarchy_operator(op, cur, hi);
                }
                (KeyCode::Char('k'), KeyModifiers::NONE) | (KeyCode::Up, _) => {
                    let step = pre_count
                        .unwrap_or(1)
                        .saturating_mul(count.unwrap_or(1))
                        .max(1);
                    let lo = cur.saturating_sub(step);
                    self.apply_hierarchy_operator(op, lo, cur);
                }
                (KeyCode::Char('g'), KeyModifiers::NONE) => {
                    if self.pending_g {
                        self.pending_g = false;
                        self.apply_hierarchy_operator(op, 0, cur);
                    } else {
                        self.pending_g = true;
                        self.pending_op = Some((op, pre_count));
                    }
                }
                (KeyCode::Char('G'), KeyModifiers::SHIFT)
                | (KeyCode::Char('G'), KeyModifiers::NONE) => {
                    let target = match count.or(pre_count) {
                        Some(line) => line.saturating_sub(1).min(last),
                        None => last,
                    };
                    self.apply_hierarchy_operator(op, cur.min(target), cur.max(target));
                }
                _ => {
                    self.pending_g = false;
                }
            }
            return;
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
            (KeyCode::Char('v'), KeyModifiers::NONE)
            | (KeyCode::Char('V'), KeyModifiers::SHIFT)
            | (KeyCode::Char('V'), KeyModifiers::NONE) => {
                if !self.rows.is_empty() {
                    self.mode = AppMode::Visual {
                        anchor: self.selected_index,
                    };
                    self.pending_g = false;
                    self.pending_f = false;
                    self.clear_status();
                }
            }
            (KeyCode::Char('y'), KeyModifiers::NONE) => {
                self.pending_op = Some(('y', count));
            }
            (KeyCode::Char('Y'), KeyModifiers::SHIFT)
            | (KeyCode::Char('Y'), KeyModifiers::NONE) => {
                if !self.rows.is_empty() {
                    let last = self.rows.len() - 1;
                    let cur = self.selected_index.min(last);
                    let n = count.unwrap_or(1).max(1);
                    let hi = cur.saturating_add(n.saturating_sub(1)).min(last);
                    self.copy_entities_in_range(cur, hi);
                }
            }
            (KeyCode::Char('d'), KeyModifiers::NONE) => {
                self.pending_op = Some(('d', count));
            }
            (KeyCode::Char('x'), KeyModifiers::NONE) => {
                if !self.rows.is_empty() {
                    let last = self.rows.len() - 1;
                    let cur = self.selected_index.min(last);
                    let n = count.unwrap_or(1).max(1);
                    let hi = cur.saturating_add(n.saturating_sub(1)).min(last);
                    self.delete_entities_in_range(cur, hi);
                }
            }
            (KeyCode::Char('p'), KeyModifiers::NONE)
            | (KeyCode::Char('P'), KeyModifiers::SHIFT)
            | (KeyCode::Char('P'), KeyModifiers::NONE) => {
                self.paste_clipboard();
            }
            (KeyCode::Char('u'), KeyModifiers::NONE) => {
                self.undo_hierarchy_action();
            }
            (KeyCode::Char('q'), KeyModifiers::NONE) => {
                self.should_quit = true;
            }
            _ => {}
        }
    }

    /// Returns the inclusive `(lo, hi)` row range selected in Hierarchy Visual mode.
    pub fn visual_range(&self) -> Option<(usize, usize)> {
        if self.rows.is_empty() {
            return None;
        }
        let AppMode::Visual { anchor } = self.mode else {
            return None;
        };
        let last = self.rows.len() - 1;
        let a = anchor.min(last);
        let b = self.selected_index.min(last);
        Some((a.min(b), a.max(b)))
    }

    fn handle_visual_key(&mut self, key: KeyEvent, anchor: usize) {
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

        match (code, mods) {
            (KeyCode::Char('j'), KeyModifiers::NONE) | (KeyCode::Down, _) => {
                self.move_selection(count.unwrap_or(1) as isize);
            }
            (KeyCode::Char('k'), KeyModifiers::NONE) | (KeyCode::Up, _) => {
                self.move_selection(-(count.unwrap_or(1) as isize));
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
            (KeyCode::Char('G'), KeyModifiers::SHIFT)
            | (KeyCode::Char('G'), KeyModifiers::NONE) => {
                if !self.rows.is_empty() {
                    self.selected_index = match count {
                        Some(line) => line.saturating_sub(1).min(self.rows.len() - 1),
                        None => self.rows.len() - 1,
                    };
                    self.details_scroll = 0;
                }
            }
            (KeyCode::Char('o'), KeyModifiers::NONE) => {
                if !self.rows.is_empty() {
                    let last = self.rows.len() - 1;
                    let prev_sel = self.selected_index.min(last);
                    self.selected_index = anchor.min(last);
                    self.mode = AppMode::Visual { anchor: prev_sel };
                    self.details_scroll = 0;
                }
            }
            (KeyCode::Char('y'), KeyModifiers::NONE) => {
                self.visual_copy(anchor);
            }
            (KeyCode::Char('d'), KeyModifiers::NONE) | (KeyCode::Char('x'), KeyModifiers::NONE) => {
                self.visual_delete(anchor);
            }
            (KeyCode::Char('p'), KeyModifiers::NONE)
            | (KeyCode::Char('P'), KeyModifiers::SHIFT)
            | (KeyCode::Char('P'), KeyModifiers::NONE) => {
                self.mode = AppMode::Normal;
                self.paste_clipboard();
            }
            (KeyCode::Esc, _)
            | (KeyCode::Char('v'), KeyModifiers::NONE)
            | (KeyCode::Char('V'), KeyModifiers::SHIFT)
            | (KeyCode::Char('V'), KeyModifiers::NONE) => {
                self.mode = AppMode::Normal;
                self.pending_g = false;
                self.clear_status();
            }
            _ => {}
        }
    }

    fn entities_in_range(&self, start: usize, end: usize) -> Vec<EntityRef> {
        if self.rows.is_empty() {
            return Vec::new();
        }
        let last = self.rows.len() - 1;
        let lo = start.min(last).min(end.min(last));
        let hi = start.min(last).max(end.min(last));

        let mut raw = Vec::new();
        for row in &self.rows[lo..=hi] {
            if let Some(entity) = row.id.entity_ref()
                && !raw.contains(entity)
            {
                raw.push(entity.clone());
            }
        }

        // Drop any entity whose ancestor is also selected so nested subtrees aren't duplicated/double-deleted.
        raw.iter()
            .filter(|e| !raw.iter().any(|other| entity_is_descendant_of(e, other)))
            .cloned()
            .collect()
    }

    fn apply_hierarchy_operator(&mut self, op: char, start: usize, end: usize) {
        match op {
            'y' => self.copy_entities_in_range(start, end),
            'd' => self.delete_entities_in_range(start, end),
            _ => {}
        }
    }

    fn push_hierarchy_undo(&mut self, entry: HierarchyUndoEntry) {
        self.hierarchy_undo.push(entry);
        if self.hierarchy_undo.len() > 50 {
            self.hierarchy_undo.remove(0);
        }
    }

    fn expand_ancestors_for_entity(&mut self, entity: &EntityRef) {
        match entity {
            EntityRef::Project { path } => {
                self.expanded
                    .insert(TreeNodeId::Section(SectionKind::Projects));
                for depth in 1..path.len() {
                    self.expanded
                        .insert(TreeNodeId::Entity(EntityRef::Project {
                            path: path[..depth].to_vec(),
                        }));
                }
            }
            EntityRef::Event { project_path, .. } => {
                if project_path.is_empty() {
                    self.expanded
                        .insert(TreeNodeId::Section(SectionKind::Events));
                } else {
                    self.expanded
                        .insert(TreeNodeId::Section(SectionKind::Projects));
                    for depth in 1..=project_path.len() {
                        self.expanded
                            .insert(TreeNodeId::Entity(EntityRef::Project {
                                path: project_path[..depth].to_vec(),
                            }));
                    }
                }
            }
            EntityRef::Task { owner, path } => {
                match owner {
                    TaskOwner::Project(proj_path) => {
                        self.expanded
                            .insert(TreeNodeId::Section(SectionKind::Projects));
                        for depth in 1..=proj_path.len() {
                            self.expanded
                                .insert(TreeNodeId::Entity(EntityRef::Project {
                                    path: proj_path[..depth].to_vec(),
                                }));
                        }
                    }
                    TaskOwner::Event { project_path, slug } => {
                        self.expand_ancestors_for_entity(&EntityRef::Event {
                            project_path: project_path.clone(),
                            slug: slug.clone(),
                        });
                        self.expanded
                            .insert(TreeNodeId::Entity(EntityRef::Event {
                                project_path: project_path.clone(),
                                slug: slug.clone(),
                            }));
                    }
                }
                for depth in 1..path.len() {
                    self.expanded
                        .insert(TreeNodeId::Entity(EntityRef::Task {
                            owner: owner.clone(),
                            path: path[..depth].to_vec(),
                        }));
                }
            }
        }
    }

    fn visual_copy(&mut self, anchor: usize) {
        let lo = anchor.min(self.selected_index);
        let hi = anchor.max(self.selected_index);
        self.mode = AppMode::Normal;
        self.copy_entities_in_range(lo, hi);
    }

    fn copy_entities_in_range(&mut self, start: usize, end: usize) {
        let targets = self.entities_in_range(start, end);
        if targets.is_empty() {
            self.set_status("No entities selected", true);
            return;
        }
        let mut snapshots = Vec::with_capacity(targets.len());
        for entity in &targets {
            match self.storage.snapshot_entity(entity) {
                Ok(snap) => snapshots.push(snap),
                Err(err) => {
                    self.set_status(format!("Failed to copy: {err}"), true);
                    return;
                }
            }
        }
        let count = snapshots.len();
        self.entity_clipboard = snapshots;
        self.set_status(
            format!(
                "Copied {count} {}",
                if count == 1 { "item" } else { "items" }
            ),
            false,
        );
    }

    fn visual_delete(&mut self, anchor: usize) {
        let lo = anchor.min(self.selected_index);
        let hi = anchor.max(self.selected_index);
        self.mode = AppMode::Normal;
        self.delete_entities_in_range(lo, hi);
    }

    fn delete_entities_in_range(&mut self, start: usize, end: usize) {
        let targets = self.entities_in_range(start, end);
        let fallback_idx = start.min(end);
        if targets.is_empty() {
            self.set_status("No entities selected", true);
            return;
        }

        let mut records = Vec::with_capacity(targets.len());
        for entity in &targets {
            match self.storage.snapshot_entity(entity) {
                Ok(snapshot) => records.push(DeletedEntityRecord {
                    entity: entity.clone(),
                    snapshot,
                }),
                Err(err) => {
                    self.set_status(format!("Failed to snapshot before delete: {err}"), true);
                    return;
                }
            }
        }

        let mut deleted_records = Vec::with_capacity(records.len());
        for rec in records {
            if let Err(err) = self.storage.delete_entity(&rec.entity) {
                self.set_status(format!("Failed to delete: {err}"), true);
                break;
            }
            deleted_records.push(rec);
        }

        if deleted_records.is_empty() {
            return;
        }

        self.entity_clipboard = deleted_records.iter().map(|r| r.snapshot.clone()).collect();
        let count = deleted_records.len();
        self.push_hierarchy_undo(HierarchyUndoEntry::Deleted(deleted_records));
        self.panel_mode = PanelMode::Hidden;
        self.details_scroll = 0;

        if let Err(err) = self.reload_from_disk(None) {
            self.set_status(format!("Deleted, reload failed: {err}"), true);
            return;
        }
        if !self.rows.is_empty() {
            self.selected_index = fallback_idx.min(self.rows.len() - 1);
        }
        self.sync.notify_local_change();
        self.set_status(
            format!(
                "Deleted {count} {} (u: undo, p: paste)",
                if count == 1 { "item" } else { "items" }
            ),
            false,
        );
    }

    fn handle_confirm_paste_key(&mut self, key: KeyEvent, target_id: TreeNodeId) {
        match (key.code, key.modifiers) {
            (KeyCode::Char('s'), KeyModifiers::NONE)
            | (KeyCode::Char('S'), KeyModifiers::SHIFT)
            | (KeyCode::Char('S'), KeyModifiers::NONE)
            | (KeyCode::Char('1'), KeyModifiers::NONE) => {
                self.mode = AppMode::Normal;
                self.execute_paste_clipboard(target_id, false);
            }
            (KeyCode::Char('n'), KeyModifiers::NONE)
            | (KeyCode::Char('N'), KeyModifiers::SHIFT)
            | (KeyCode::Char('N'), KeyModifiers::NONE)
            | (KeyCode::Char('2'), KeyModifiers::NONE) => {
                self.mode = AppMode::Normal;
                self.execute_paste_clipboard(target_id, true);
            }
            (KeyCode::Esc, _)
            | (KeyCode::Char('q'), KeyModifiers::NONE)
            | (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                self.mode = AppMode::Normal;
                self.set_status("Paste cancelled", false);
            }
            _ => {}
        }
    }

    fn paste_clipboard(&mut self) {
        if self.entity_clipboard.is_empty() {
            self.set_status("Clipboard is empty", true);
            return;
        }
        if let Some(section) = self.restricted_creation_section() {
            self.set_status(format!("Cannot paste in {section}"), true);
            return;
        }
        let Some((selected_id, target_name)) =
            self.selected_row().map(|r| (r.id.clone(), r.name.clone()))
        else {
            self.set_status("No destination selected", true);
            return;
        };

        let has_task_in_clipboard = self
            .entity_clipboard
            .iter()
            .any(|s| matches!(s, EntitySnapshot::Task { .. }));
        if has_task_in_clipboard && matches!(selected_id.entity_ref(), Some(EntityRef::Task { .. }))
        {
            self.mode = AppMode::ConfirmPaste {
                target_id: selected_id,
                target_name,
            };
            self.clear_status();
            return;
        }

        self.execute_paste_clipboard(selected_id, true);
    }

    fn execute_paste_clipboard(&mut self, selected_id: TreeNodeId, nest_under_task: bool) {
        let clipboard = self.entity_clipboard.clone();
        let mut created = Vec::new();
        let mut skipped = 0usize;

        for snap in &clipboard {
            let res: Option<Result<EntityRef>> = match (&selected_id, snap) {
                (TreeNodeId::Section(SectionKind::Projects), EntitySnapshot::Project { .. }) => {
                    Some(self.storage.paste_project(&[], snap))
                }
                (TreeNodeId::Section(SectionKind::Events), EntitySnapshot::Event { .. }) => {
                    Some(self.storage.paste_event(&[], snap))
                }
                (TreeNodeId::Section(SectionKind::Todays), EntitySnapshot::Project { .. }) => {
                    Some(self.storage.paste_project(&[], snap))
                }
                (TreeNodeId::Section(SectionKind::Todays), EntitySnapshot::Event { .. }) => {
                    Some(self.storage.paste_event(&[], snap))
                }
                (TreeNodeId::Section(SectionKind::Todays), EntitySnapshot::Task { .. }) => {
                    match self.storage.ensure_project("inbox", "Inbox") {
                        Ok(slug) => Some(self.storage.paste_task(
                            &TaskOwner::Project(vec![slug]),
                            &[],
                            snap,
                        )),
                        Err(err) => Some(Err(err)),
                    }
                }
                (other, EntitySnapshot::Project { .. }) => match other.entity_ref() {
                    Some(EntityRef::Project { path }) => {
                        Some(self.storage.paste_project(path, snap))
                    }
                    Some(EntityRef::Event { project_path, .. }) => {
                        Some(self.storage.paste_project(project_path, snap))
                    }
                    Some(EntityRef::Task {
                        owner: TaskOwner::Project(path),
                        ..
                    }) => Some(self.storage.paste_project(path, snap)),
                    Some(EntityRef::Task {
                        owner: TaskOwner::Event { project_path, .. },
                        ..
                    }) => Some(self.storage.paste_project(project_path, snap)),
                    None => None,
                },
                (other, EntitySnapshot::Event { .. }) => match other.entity_ref() {
                    Some(EntityRef::Project { path }) => Some(self.storage.paste_event(path, snap)),
                    Some(EntityRef::Event { project_path, .. }) => {
                        Some(self.storage.paste_event(project_path, snap))
                    }
                    Some(EntityRef::Task {
                        owner: TaskOwner::Project(path),
                        ..
                    }) => Some(self.storage.paste_event(path, snap)),
                    Some(EntityRef::Task {
                        owner: TaskOwner::Event { project_path, .. },
                        ..
                    }) => Some(self.storage.paste_event(project_path, snap)),
                    None => None,
                },
                (other, EntitySnapshot::Task { .. }) => match other.entity_ref() {
                    Some(EntityRef::Project { path }) => Some(self.storage.paste_task(
                        &TaskOwner::Project(path.clone()),
                        &[],
                        snap,
                    )),
                    Some(EntityRef::Event { project_path, slug }) => Some(self.storage.paste_task(
                        &TaskOwner::Event {
                            project_path: project_path.clone(),
                            slug: slug.clone(),
                        },
                        &[],
                        snap,
                    )),
                    Some(EntityRef::Task { owner, path }) => {
                        let parent = if nest_under_task {
                            path.as_slice()
                        } else if path.is_empty() {
                            &[][..]
                        } else {
                            &path[..path.len() - 1]
                        };
                        Some(self.storage.paste_task(owner, parent, snap))
                    }
                    None => None,
                },
            };

            match res {
                Some(Ok(entity)) => created.push(entity),
                Some(Err(err)) => {
                    self.set_status(format!("Failed to paste: {err}"), true);
                    break;
                }
                None => skipped += 1,
            }
        }

        if created.is_empty() {
            if skipped > 0 {
                self.set_status("Cannot paste selected item type here", true);
            }
            return;
        }

        for entity in &created {
            self.expand_ancestors_for_entity(entity);
        }
        let target = created.last().cloned().map(TreeNodeId::Entity);
        let count = created.len();
        self.push_hierarchy_undo(HierarchyUndoEntry::Pasted(created));
        if let Err(err) = self.reload_from_disk(target) {
            self.set_status(format!("Pasted, reload failed: {err}"), true);
            return;
        }
        self.sync.notify_local_change();
        let msg = if skipped > 0 {
            format!(
                "Pasted {count} {} ({skipped} skipped)",
                if count == 1 { "item" } else { "items" }
            )
        } else {
            format!(
                "Pasted {count} {}",
                if count == 1 { "item" } else { "items" }
            )
        };
        self.set_status(msg, false);
    }

    fn undo_hierarchy_action(&mut self) {
        let Some(entry) = self.hierarchy_undo.pop() else {
            self.set_status("Nothing to undo", true);
            return;
        };

        match entry {
            HierarchyUndoEntry::Deleted(records) => {
                let mut restored = Vec::with_capacity(records.len());
                for rec in &records {
                    match self.storage.restore_deleted(rec) {
                        Ok(entity) => restored.push(entity),
                        Err(err) => {
                            self.set_status(format!("Failed to undo delete: {err}"), true);
                            break;
                        }
                    }
                }
                if restored.is_empty() {
                    return;
                }
                for entity in &restored {
                    self.expand_ancestors_for_entity(entity);
                }
                let target = restored.first().cloned().map(TreeNodeId::Entity);
                let count = restored.len();
                if let Err(err) = self.reload_from_disk(target) {
                    self.set_status(format!("Restored, reload failed: {err}"), true);
                    return;
                }
                self.sync.notify_local_change();
                self.set_status(
                    format!(
                        "Restored {count} {}",
                        if count == 1 { "item" } else { "items" }
                    ),
                    false,
                );
            }
            HierarchyUndoEntry::Pasted(entities) => {
                let fallback_idx = self.selected_index;
                let mut removed = 0usize;
                for entity in entities.iter().rev() {
                    if let Err(err) = self.storage.delete_entity(entity) {
                        self.set_status(format!("Failed to undo paste: {err}"), true);
                        break;
                    }
                    removed += 1;
                }
                if removed == 0 {
                    return;
                }
                if let Err(err) = self.reload_from_disk(None) {
                    self.set_status(format!("Undid paste, reload failed: {err}"), true);
                    return;
                }
                if !self.rows.is_empty() {
                    self.selected_index = fallback_idx.min(self.rows.len() - 1);
                }
                self.sync.notify_local_change();
                self.set_status(
                    format!(
                        "Undid paste ({removed} {})",
                        if removed == 1 { "item" } else { "items" }
                    ),
                    false,
                );
            }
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
        self.command_mode = CommandInputMode::Insert;
        self.command_input = initial.to_string();
        self.command_cursor = self.command_input.chars().count();
        self.command_undo.clear();
        self.command_insert_dirty = false;
        self.command_count = None;
        self.command_op = None;
        self.command_pending_find = None;
        self.command_pending_esc = false;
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
            let path = self.resolve_project_path(&parent_segments)?;
            self.projects_at(&path)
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
                let text_widget =
                    crate::ui::markdown::section_summary_text(*kind, row.summary, self);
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

    fn reset_command_pending(&mut self) {
        self.command_count = None;
        self.command_op = None;
        self.command_pending_find = None;
    }

    fn push_command_undo(&mut self) {
        let snapshot = (self.command_input.clone(), self.command_cursor);
        if self.command_undo.last() != Some(&snapshot) {
            self.command_undo.push(snapshot);
            if self.command_undo.len() > 100 {
                self.command_undo.remove(0);
            }
        }
    }

    fn cancel_command_mode(&mut self) {
        self.command_input.clear();
        self.command_cursor = 0;
        self.command_mode = CommandInputMode::Insert;
        self.command_undo.clear();
        self.command_insert_dirty = false;
        self.reset_command_pending();
        self.command_pending_esc = false;
        self.command_selected = 0;
        self.project_dest_selected = 0;
        self.mode = self.focus_mode();
    }

    fn complete_or_execute_command(&mut self) {
        let trimmed = self.command_input.trim_start();
        let should_complete_prefix = !trimmed.contains(char::is_whitespace)
            && (autocomplete_candidate(&self.command_input).is_some()
                || (trimmed == "/" && self.command_selected > 0));
        if should_complete_prefix {
            let matches = matching_commands(&self.command_input);
            let idx = self.command_selected.min(matches.len().saturating_sub(1));
            if let Some(spec) = matches.get(idx) {
                self.push_command_undo();
                self.command_input = format!("{} ", spec.name);
                self.command_cursor = self.command_input.chars().count();
                self.reset_command_pending();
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
            self.push_command_undo();
            self.command_input.truncate(replace_start);
            self.command_input.push_str(name);
            self.command_input.push('/');
            self.command_cursor = self.command_input.chars().count();
            self.reset_command_pending();
            self.project_dest_selected = 0;
            return;
        }
        let raw = std::mem::take(&mut self.command_input);
        self.command_cursor = 0;
        self.command_mode = CommandInputMode::Insert;
        self.command_undo.clear();
        self.command_insert_dirty = false;
        self.reset_command_pending();
        self.command_pending_esc = false;
        self.command_selected = 0;
        self.project_dest_selected = 0;
        self.mode = self.focus_mode();
        self.execute_command_line(&raw);
    }

    fn cycle_command_completion(&mut self, forward: bool) {
        if let Some((_, _, matches)) = self.active_path_completion() {
            let len = matches.len();
            self.project_dest_selected = if forward {
                (self.project_dest_selected + 1) % len
            } else {
                (self.project_dest_selected + len - 1) % len
            };
        } else {
            let len = matching_commands(&self.command_input).len();
            if len > 0 {
                self.command_selected = if forward {
                    (self.command_selected + 1) % len
                } else {
                    (self.command_selected + len - 1) % len
                };
            }
        }
    }

    fn apply_command_range_op(&mut self, op: char, start: usize, end: usize) {
        let len = self.command_input.chars().count();
        let start = start.min(len);
        let end = end.min(len);
        if start >= end {
            if op == 'c' {
                self.command_mode = CommandInputMode::Insert;
                self.command_insert_dirty = false;
            }
            return;
        }
        let s_byte = byte_index(&self.command_input, start);
        let e_byte = byte_index(&self.command_input, end);
        let slice = self.command_input[s_byte..e_byte].to_string();
        self.yank_register = YankRegister {
            text: slice,
            linewise: false,
        };
        if op == 'y' {
            return;
        }
        self.push_command_undo();
        self.command_input.replace_range(s_byte..e_byte, "");
        let new_len = self.command_input.chars().count();
        if op == 'c' {
            self.command_cursor = start.min(new_len);
            self.command_mode = CommandInputMode::Insert;
            self.command_insert_dirty = false;
        } else {
            self.command_cursor = start.min(new_len.saturating_sub(1));
        }
        self.command_selected = 0;
        self.project_dest_selected = 0;
    }

    fn handle_command_key(&mut self, key: KeyEvent) {
        match self.command_mode {
            CommandInputMode::Insert => self.handle_command_insert_key(key),
            CommandInputMode::Normal => self.handle_command_normal_key(key),
        }
    }

    fn handle_command_insert_key(&mut self, key: KeyEvent) {
        let mut input_changed = false;

        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) => {
                self.command_cursor = self.command_cursor.saturating_sub(1);
                let len = self.command_input.chars().count();
                self.command_cursor = self.command_cursor.min(len.saturating_sub(1));
                self.command_mode = CommandInputMode::Normal;
                self.command_insert_dirty = false;
                self.reset_command_pending();
                self.command_pending_esc = true;
                return;
            }
            (KeyCode::Char('c'), m) if m.contains(KeyModifiers::CONTROL) => {
                self.cancel_command_mode();
                return;
            }
            (KeyCode::Enter, _) => {
                self.complete_or_execute_command();
                return;
            }
            (KeyCode::Tab, _) => self.cycle_command_completion(true),
            (KeyCode::BackTab, _) => self.cycle_command_completion(false),
            (KeyCode::Char('a'), m) if m.contains(KeyModifiers::CONTROL) => {
                self.command_cursor = 0;
            }
            (KeyCode::Char('e'), m) if m.contains(KeyModifiers::CONTROL) => {
                self.command_cursor = self.command_input.chars().count();
            }
            (KeyCode::Char('w'), m) if m.contains(KeyModifiers::CONTROL) => {
                if self.command_cursor > 0 {
                    let target = prev_word_col(&self.command_input, self.command_cursor);
                    if target < self.command_cursor {
                        self.push_command_undo();
                        self.command_insert_dirty = true;
                        let s = byte_index(&self.command_input, target);
                        let e = byte_index(&self.command_input, self.command_cursor);
                        self.command_input.replace_range(s..e, "");
                        self.command_cursor = target;
                        input_changed = true;
                    }
                }
            }
            (KeyCode::Char('u'), m) if m.contains(KeyModifiers::CONTROL) => {
                if self.command_cursor > 0 {
                    self.push_command_undo();
                    self.command_insert_dirty = true;
                    let e = byte_index(&self.command_input, self.command_cursor);
                    self.command_input.replace_range(0..e, "");
                    self.command_cursor = 0;
                    input_changed = true;
                }
            }
            (KeyCode::Char('k'), m) if m.contains(KeyModifiers::CONTROL) => {
                let len = self.command_input.chars().count();
                if self.command_cursor < len {
                    self.push_command_undo();
                    self.command_insert_dirty = true;
                    let s = byte_index(&self.command_input, self.command_cursor);
                    self.command_input.truncate(s);
                    input_changed = true;
                }
            }
            (KeyCode::Left, m) if m.contains(KeyModifiers::CONTROL) => {
                self.command_cursor = prev_word_col(&self.command_input, self.command_cursor);
            }
            (KeyCode::Right, m) if m.contains(KeyModifiers::CONTROL) => {
                let len = self.command_input.chars().count();
                let next = next_word_col(&self.command_input, self.command_cursor);
                self.command_cursor = if next == self.command_cursor { len } else { next };
            }
            (KeyCode::Char('b'), m) if m.contains(KeyModifiers::ALT) => {
                self.command_cursor = prev_word_col(&self.command_input, self.command_cursor);
            }
            (KeyCode::Char('f'), m) if m.contains(KeyModifiers::ALT) => {
                let len = self.command_input.chars().count();
                let next = next_word_col(&self.command_input, self.command_cursor);
                self.command_cursor = if next == self.command_cursor { len } else { next };
            }
            (KeyCode::Backspace, _) => {
                if self.command_cursor > 0 {
                    if !self.command_insert_dirty {
                        self.push_command_undo();
                        self.command_insert_dirty = true;
                    }
                    let idx = byte_index(&self.command_input, self.command_cursor - 1);
                    self.command_input.remove(idx);
                    self.command_cursor -= 1;
                    input_changed = true;
                }
            }
            (KeyCode::Delete, _) => {
                let len = self.command_input.chars().count();
                if self.command_cursor < len {
                    if !self.command_insert_dirty {
                        self.push_command_undo();
                        self.command_insert_dirty = true;
                    }
                    let idx = byte_index(&self.command_input, self.command_cursor);
                    self.command_input.remove(idx);
                    input_changed = true;
                }
            }
            (KeyCode::Left, _) => {
                self.command_cursor = self.command_cursor.saturating_sub(1);
            }
            (KeyCode::Right, _) => {
                let len = self.command_input.chars().count();
                self.command_cursor = (self.command_cursor + 1).min(len);
            }
            (KeyCode::Home, _) => {
                self.command_cursor = 0;
            }
            (KeyCode::End, _) => {
                self.command_cursor = self.command_input.chars().count();
            }
            (KeyCode::Char(ch), m)
                if !m.contains(KeyModifiers::CONTROL) && !m.contains(KeyModifiers::ALT) =>
            {
                if !self.command_insert_dirty {
                    self.push_command_undo();
                    self.command_insert_dirty = true;
                }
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

    fn handle_command_normal_key(&mut self, key: KeyEvent) {
        let len = self.command_input.chars().count();
        let code = key.code;
        let mods = key.modifiers;

        // Ctrl+c always cancels Command mode back to focus_mode()
        if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
            self.cancel_command_mode();
            return;
        }

        // Double Esc exits Command mode; single Esc enters/stays in Normal and clears pending state
        if code == KeyCode::Esc {
            if self.command_pending_esc {
                self.cancel_command_mode();
            } else {
                self.reset_command_pending();
                self.command_pending_esc = true;
            }
            return;
        }
        self.command_pending_esc = false;

        // Finish a pending f/F/t/T character search
        if let Some(find_kind) = self.command_pending_find.take() {
            if let KeyCode::Char(target) = code
                && !mods.contains(KeyModifiers::CONTROL)
                && !mods.contains(KeyModifiers::ALT)
            {
                let count = self.command_count.take().unwrap_or(1);
                let op = self.command_op.take();
                self.command_last_find = Some((find_kind, target));
                if let Some(found) =
                    find_char_col(&self.command_input, self.command_cursor, find_kind, target, count)
                {
                    if let Some(op) = op {
                        let (s, e) = if matches!(find_kind, 'f' | 't') {
                            (self.command_cursor, found.saturating_add(1))
                        } else {
                            (found, self.command_cursor)
                        };
                        self.apply_command_range_op(op, s, e);
                    } else {
                        self.command_cursor = found;
                    }
                } else {
                    self.reset_command_pending();
                }
            } else {
                self.reset_command_pending();
            }
            return;
        }

        // Accumulate numeric count prefix (0 starts count only when a count is already active)
        if let (KeyCode::Char(ch @ '0'..='9'), KeyModifiers::NONE) = (code, mods)
            && (ch != '0' || self.command_count.is_some())
        {
            let digit = (ch as u8 - b'0') as usize;
            let next = self
                .command_count
                .unwrap_or(0)
                .saturating_mul(10)
                .saturating_add(digit)
                .min(999);
            self.command_count = Some(next);
            return;
        }

        // Operator-pending mode (d / c / y)
        if let Some(op) = self.command_op {
            let count = self.command_count.take().unwrap_or(1);
            match (code, mods) {
                (KeyCode::Char(ch), KeyModifiers::NONE) if ch == op => {
                    self.command_op = None;
                    self.apply_command_range_op(op, 0, len);
                }
                (KeyCode::Char('f'), KeyModifiers::NONE)
                | (KeyCode::Char('F'), KeyModifiers::SHIFT)
                | (KeyCode::Char('F'), KeyModifiers::NONE)
                | (KeyCode::Char('t'), KeyModifiers::NONE)
                | (KeyCode::Char('T'), KeyModifiers::SHIFT)
                | (KeyCode::Char('T'), KeyModifiers::NONE) => {
                    self.command_count = Some(count);
                    if let KeyCode::Char(kind) = code {
                        self.command_pending_find = Some(kind);
                    }
                }
                (KeyCode::Char(';'), KeyModifiers::NONE)
                | (KeyCode::Char(','), KeyModifiers::NONE) => {
                    self.command_op = None;
                    if let Some((last_kind, target)) = self.command_last_find {
                        let kind = if code == KeyCode::Char(',') {
                            invert_find_kind(last_kind)
                        } else {
                            last_kind
                        };
                        if let Some(found) = find_char_col(
                            &self.command_input,
                            self.command_cursor,
                            kind,
                            target,
                            count,
                        ) {
                            let (s, e) = if matches!(kind, 'f' | 't') {
                                (self.command_cursor, found.saturating_add(1))
                            } else {
                                (found, self.command_cursor)
                            };
                            self.apply_command_range_op(op, s, e);
                        }
                    }
                }
                (KeyCode::Char('w'), KeyModifiers::NONE) => {
                    self.command_op = None;
                    let mut end = self.command_cursor;
                    for _ in 0..count {
                        end = if op == 'c' {
                            let chars: Vec<char> = self.command_input.chars().collect();
                            if end < chars.len() && !chars[end].is_whitespace() {
                                end_word_col(&self.command_input, end).saturating_add(1)
                            } else {
                                next_word_end_exclusive(&self.command_input, end)
                            }
                        } else {
                            next_word_end_exclusive(&self.command_input, end)
                        };
                    }
                    self.apply_command_range_op(op, self.command_cursor, end);
                }
                (KeyCode::Char('e'), KeyModifiers::NONE) => {
                    self.command_op = None;
                    let mut target = self.command_cursor;
                    for _ in 0..count {
                        target = end_word_col(&self.command_input, target);
                    }
                    let end = if len == 0 { 0 } else { target.saturating_add(1) };
                    self.apply_command_range_op(op, self.command_cursor, end);
                }
                (KeyCode::Char('b'), KeyModifiers::NONE) => {
                    self.command_op = None;
                    let mut target = self.command_cursor;
                    for _ in 0..count {
                        target = prev_word_col(&self.command_input, target);
                    }
                    self.apply_command_range_op(op, target, self.command_cursor);
                }
                (KeyCode::Char('$'), _) | (KeyCode::End, _) => {
                    self.command_op = None;
                    self.apply_command_range_op(op, self.command_cursor, len);
                }
                (KeyCode::Char('0'), KeyModifiers::NONE) | (KeyCode::Home, _) => {
                    self.command_op = None;
                    self.apply_command_range_op(op, 0, self.command_cursor);
                }
                (KeyCode::Char('^'), _) | (KeyCode::Char('_'), _) => {
                    self.command_op = None;
                    let target = first_non_ws_col(&self.command_input);
                    let (s, e) = (target.min(self.command_cursor), target.max(self.command_cursor));
                    self.apply_command_range_op(op, s, e);
                }
                (KeyCode::Char('h'), KeyModifiers::NONE) | (KeyCode::Left, _) => {
                    self.command_op = None;
                    let target = self.command_cursor.saturating_sub(count);
                    self.apply_command_range_op(op, target, self.command_cursor);
                }
                (KeyCode::Char('l'), KeyModifiers::NONE) | (KeyCode::Right, _) => {
                    self.command_op = None;
                    let end = self.command_cursor.saturating_add(count).min(len);
                    self.apply_command_range_op(op, self.command_cursor, end);
                }
                _ => {
                    self.reset_command_pending();
                }
            }
            return;
        }

        let count = self.command_count.take().unwrap_or(1);
        let mut input_changed = false;

        match (code, mods) {
            (KeyCode::Enter, _) => {
                self.complete_or_execute_command();
                return;
            }
            (KeyCode::Char('i'), KeyModifiers::NONE) => {
                self.command_cursor = self.command_cursor.min(len);
                self.command_mode = CommandInputMode::Insert;
                self.command_insert_dirty = false;
            }
            (KeyCode::Char('a'), KeyModifiers::NONE) => {
                self.command_cursor = (self.command_cursor + 1).min(len);
                self.command_mode = CommandInputMode::Insert;
                self.command_insert_dirty = false;
            }
            (KeyCode::Char('I'), KeyModifiers::SHIFT)
            | (KeyCode::Char('I'), KeyModifiers::NONE) => {
                self.command_cursor = first_non_ws_col(&self.command_input);
                self.command_mode = CommandInputMode::Insert;
                self.command_insert_dirty = false;
            }
            (KeyCode::Char('A'), KeyModifiers::SHIFT)
            | (KeyCode::Char('A'), KeyModifiers::NONE) => {
                self.command_cursor = len;
                self.command_mode = CommandInputMode::Insert;
                self.command_insert_dirty = false;
            }
            (KeyCode::Char('d'), KeyModifiers::NONE) => {
                self.command_op = Some('d');
                if count > 1 {
                    self.command_count = Some(count);
                }
            }
            (KeyCode::Char('c'), KeyModifiers::NONE) => {
                self.command_op = Some('c');
                if count > 1 {
                    self.command_count = Some(count);
                }
            }
            (KeyCode::Char('y'), KeyModifiers::NONE) => {
                self.command_op = Some('y');
                if count > 1 {
                    self.command_count = Some(count);
                }
            }
            (KeyCode::Char('f'), KeyModifiers::NONE)
            | (KeyCode::Char('F'), KeyModifiers::SHIFT)
            | (KeyCode::Char('F'), KeyModifiers::NONE)
            | (KeyCode::Char('t'), KeyModifiers::NONE)
            | (KeyCode::Char('T'), KeyModifiers::SHIFT)
            | (KeyCode::Char('T'), KeyModifiers::NONE) => {
                if count > 1 {
                    self.command_count = Some(count);
                }
                if let KeyCode::Char(kind) = code {
                    self.command_pending_find = Some(kind);
                }
            }
            (KeyCode::Char(';'), KeyModifiers::NONE)
            | (KeyCode::Char(','), KeyModifiers::NONE) => {
                if let Some((last_kind, target)) = self.command_last_find {
                    let kind = if code == KeyCode::Char(',') {
                        invert_find_kind(last_kind)
                    } else {
                        last_kind
                    };
                    if let Some(found) = find_char_col(
                        &self.command_input,
                        self.command_cursor,
                        kind,
                        target,
                        count,
                    ) {
                        self.command_cursor = found;
                    }
                }
            }
            (KeyCode::Char('h'), KeyModifiers::NONE) | (KeyCode::Left, _) => {
                self.command_cursor = self.command_cursor.saturating_sub(count);
            }
            (KeyCode::Char('l'), KeyModifiers::NONE) | (KeyCode::Right, _) => {
                self.command_cursor = self
                    .command_cursor
                    .saturating_add(count)
                    .min(len.saturating_sub(1));
            }
            (KeyCode::Char('0'), KeyModifiers::NONE) | (KeyCode::Home, _) => {
                self.command_cursor = 0;
            }
            (KeyCode::Char('^'), _) | (KeyCode::Char('_'), _) => {
                self.command_cursor = first_non_ws_col(&self.command_input);
            }
            (KeyCode::Char('$'), KeyModifiers::SHIFT)
            | (KeyCode::Char('$'), KeyModifiers::NONE)
            | (KeyCode::End, _) => {
                self.command_cursor = len.saturating_sub(1);
            }
            (KeyCode::Char('w'), KeyModifiers::NONE) => {
                let mut target = self.command_cursor;
                for _ in 0..count {
                    target = next_word_col(&self.command_input, target);
                }
                self.command_cursor = target;
            }
            (KeyCode::Char('b'), KeyModifiers::NONE) => {
                let mut target = self.command_cursor;
                for _ in 0..count {
                    target = prev_word_col(&self.command_input, target);
                }
                self.command_cursor = target;
            }
            (KeyCode::Char('e'), KeyModifiers::NONE) => {
                let mut target = self.command_cursor;
                for _ in 0..count {
                    target = end_word_col(&self.command_input, target);
                }
                self.command_cursor = target;
            }
            (KeyCode::Char('x'), KeyModifiers::NONE) | (KeyCode::Delete, _) => {
                if self.command_cursor < len {
                    let end = self.command_cursor.saturating_add(count).min(len);
                    self.apply_command_range_op('d', self.command_cursor, end);
                    input_changed = true;
                }
            }
            (KeyCode::Char('X'), KeyModifiers::SHIFT)
            | (KeyCode::Char('X'), KeyModifiers::NONE)
            | (KeyCode::Backspace, _) => {
                if self.command_cursor > 0 {
                    let start = self.command_cursor.saturating_sub(count);
                    self.apply_command_range_op('d', start, self.command_cursor);
                    input_changed = true;
                }
            }
            (KeyCode::Char('s'), KeyModifiers::NONE) => {
                let end = self.command_cursor.saturating_add(count).min(len);
                self.apply_command_range_op('c', self.command_cursor, end);
                input_changed = true;
            }
            (KeyCode::Char('S'), KeyModifiers::SHIFT)
            | (KeyCode::Char('S'), KeyModifiers::NONE) => {
                self.apply_command_range_op('c', 0, len);
                input_changed = true;
            }
            (KeyCode::Char('D'), KeyModifiers::SHIFT)
            | (KeyCode::Char('D'), KeyModifiers::NONE) => {
                if self.command_cursor < len {
                    self.apply_command_range_op('d', self.command_cursor, len);
                    input_changed = true;
                }
            }
            (KeyCode::Char('C'), KeyModifiers::SHIFT)
            | (KeyCode::Char('C'), KeyModifiers::NONE) => {
                self.apply_command_range_op('c', self.command_cursor, len);
                input_changed = true;
            }
            (KeyCode::Char('p'), KeyModifiers::NONE) => {
                if !self.yank_register.text.is_empty() {
                    self.push_command_undo();
                    let insert_col = (self.command_cursor + 1).min(len);
                    let idx = byte_index(&self.command_input, insert_col);
                    let text = self.yank_register.text.clone();
                    let inserted = text.chars().count();
                    self.command_input.insert_str(idx, &text);
                    self.command_cursor = insert_col + inserted.saturating_sub(1);
                    input_changed = true;
                }
            }
            (KeyCode::Char('P'), KeyModifiers::SHIFT)
            | (KeyCode::Char('P'), KeyModifiers::NONE) => {
                if !self.yank_register.text.is_empty() {
                    self.push_command_undo();
                    let insert_col = self.command_cursor.min(len);
                    let idx = byte_index(&self.command_input, insert_col);
                    let text = self.yank_register.text.clone();
                    let inserted = text.chars().count();
                    self.command_input.insert_str(idx, &text);
                    self.command_cursor = insert_col + inserted.saturating_sub(1);
                    input_changed = true;
                }
            }
            (KeyCode::Char('u'), KeyModifiers::NONE) => {
                if let Some((prev_input, prev_cursor)) = self.command_undo.pop() {
                    self.command_input = prev_input;
                    let new_len = self.command_input.chars().count();
                    self.command_cursor = prev_cursor.min(new_len.saturating_sub(1));
                    input_changed = true;
                }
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
            ParsedCommand::Project(entries) => self.create_batch(CreateKind::Project, &entries),
            ParsedCommand::Event(entries) => self.create_batch(CreateKind::Event, &entries),
            ParsedCommand::Task(entries) => self.create_batch(CreateKind::Task, &entries),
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
                self.set_status("Details (Tab: right pane, Esc: close)", false);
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
                    .rev()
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
                    if let Err(err) = self.reload_from_disk(preferred) {
                        self.set_status(format!("Saved, reload failed: {err}"), true);
                        return;
                    }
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
    /// Restores only a conflicting name, keeping notes and other saved changes,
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
                .rev()
                .find(|(k, _)| k.eq_ignore_ascii_case("name"))
                && let Some(err) = self.duplicate_sibling_error_for_entity(&entity, new_name)
            {
                // The hierarchy tracks the last accepted save, which can be newer
                // than the document that was opened at the start of the session.
                let Some((valid_name, _)) = self.entity_details(&entity) else {
                    self.set_status(format!("Cannot restore previous name: {err}"), true);
                    return;
                };
                let restored = set_frontmatter_field(content, "name", valid_name);
                if let Err(error) = self.storage.save_markdown(&path, &restored) {
                    self.set_status(format!("Failed to restore name: {error}"), true);
                    return;
                }
                self.sync.notify_local_change();
                if let Err(error) = self.reload_from_disk(None) {
                    self.set_status(format!("Name restored, reload failed: {error}"), true);
                    return;
                }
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
            KeyCode::Char('y') | KeyCode::Char('Y') => {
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
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Enter => {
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

fn entity_is_descendant_of(child: &EntityRef, ancestor: &EntityRef) -> bool {
    if child == ancestor {
        return false;
    }
    match (ancestor, child) {
        (EntityRef::Project { path: anc }, EntityRef::Project { path: ch }) => {
            ch.len() > anc.len() && ch.starts_with(anc)
        }
        (EntityRef::Project { path: anc }, EntityRef::Event { project_path, .. }) => {
            project_path.len() >= anc.len() && project_path.starts_with(anc)
        }
        (
            EntityRef::Project { path: anc },
            EntityRef::Task {
                owner: TaskOwner::Project(p),
                ..
            },
        ) => p.len() >= anc.len() && p.starts_with(anc),
        (
            EntityRef::Project { path: anc },
            EntityRef::Task {
                owner: TaskOwner::Event { project_path, .. },
                ..
            },
        ) => project_path.len() >= anc.len() && project_path.starts_with(anc),
        (
            EntityRef::Event {
                project_path: ap,
                slug: aslug,
            },
            EntityRef::Task {
                owner:
                    TaskOwner::Event {
                        project_path: cp,
                        slug: cslug,
                    },
                ..
            },
        ) => ap == cp && aslug == cslug,
        (
            EntityRef::Task {
                owner: ao,
                path: ap,
            },
            EntityRef::Task {
                owner: co,
                path: cp,
            },
        ) => ao == co && cp.len() > ap.len() && cp.starts_with(ap),
        _ => false,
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
        let updated = original.replace("due: 2026-12-17\n", "due: 2026-12-17 10:00\n");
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

        // Command mode Esc from Insert enters Command Normal; second Esc exits back to Normal
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_mode, CommandInputMode::Insert);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_mode, CommandInputMode::Normal);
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

        // `/` in Details enters Command mode (Insert), double Esc returns to Details
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_mode, CommandInputMode::Insert);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_mode, CommandInputMode::Normal);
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
        let updated = original.replace("due: 2026-12-17\n", "due: 2026-12-17 10:00\n");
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

        // Create task inside Child B -> defaults to due=today (2026-12-17), not missing-date
        app.execute_command_line("/task Sub Default Due");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child B > Sub Default Due"
        );
        let child_b_owner = TaskOwner::Project(vec!["parent".to_string(), "child-b".to_string()]);
        let created_sub = app
            .find_task(&child_b_owner, &["sub-default-due".to_string()])
            .unwrap();
        assert_eq!(created_sub.due, "2026-12-17");
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InMissingDate(_)) && r.name == "Sub Default Due")
        );

        // Explicitly undated task via storage still appears as root missing-date symlink
        app.storage
            .create_task(&child_b_owner, &[], "Sub Undated")
            .unwrap();
        app.reload_from_disk(None).unwrap();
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
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Todays));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Overdue));
        app.reload_from_disk(None).unwrap();
        let today_names: Vec<_> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InTodays(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(today_names, vec!["GC Today", "Sub Default Due"]);
        let overdue_names: Vec<_> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOverdue(_)))
            .map(|r| r.name.as_str())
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
        assert!(
            !app.rows
                .iter()
                .any(|r| { matches!(r.id, TreeNodeId::InTodays(_) | TreeNodeId::InOverdue(_)) })
        );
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
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));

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
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));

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
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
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

        // Mixed batch while `Today` is selected: all newly created tasks default to due=today; plain name goes in Inbox
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Todays)));
        app.execute_command_line("/task Work/Backend/Metrics, Launch/Standup, TodayErrand");
        let metrics = app
            .find_task(
                &TaskOwner::Project(vec!["work".to_string(), "backend".to_string()]),
                &["metrics".to_string()],
            )
            .unwrap();
        assert_eq!(metrics.due, "2026-12-17");
        let standup = app
            .find_task(
                &TaskOwner::Event {
                    project_path: Vec::new(),
                    slug: "launch".to_string(),
                },
                &["standup".to_string()],
            )
            .unwrap();
        assert_eq!(standup.due, "2026-12-17");
        let errand = app
            .find_task(
                &TaskOwner::Project(vec!["inbox".to_string()]),
                &["todayerrand".to_string()],
            )
            .unwrap();
        assert_eq!(errand.due, "2026-12-17");

        // Creating a task or project while a missing-date symlink is selected targets that task / its owning project
        let work_owner = TaskOwner::Project(vec!["work".to_string()]);
        app.storage
            .create_task(&work_owner, &[], "Undated Docs")
            .unwrap();
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Projects));
        app.reload_from_disk(Some(TreeNodeId::InMissingDate(EntityRef::Task {
            owner: work_owner.clone(),
            path: vec!["undated-docs".to_string()],
        })))
        .unwrap();
        app.execute_command_line("/task FromSymlink");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Work > Undated Docs > FromSymlink"
        );
        let from_symlink = app
            .find_task(
                &work_owner,
                &["undated-docs".to_string(), "fromsymlink".to_string()],
            )
            .unwrap();
        assert_eq!(from_symlink.due, "2026-12-17");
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
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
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
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_mode, CommandInputMode::Normal);
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(app.mode, AppMode::Normal);

        // In Details mode (right pane focused), `/` enters Command mode while `:` does not.
        app.execute_command_line("/details");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.mode, AppMode::Details);
        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(app.mode, AppMode::Details);
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Command);
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(app.mode, AppMode::Details);
    }

    #[test]
    fn command_mode_supports_insert_and_normal_editing() {
        let tmp = TempDir::new("cmd_insert_normal");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // Starts in Insert mode ready to type
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_mode, CommandInputMode::Insert);
        type_str(&mut app, "project Foo Bar");
        assert_eq!(app.command_input, "/project Foo Bar");
        assert_eq!(app.command_cursor, 16);

        // Esc enters Normal mode without discarding input; steps left onto last char
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_mode, CommandInputMode::Normal);
        assert_eq!(app.command_input, "/project Foo Bar");
        assert_eq!(app.command_cursor, 15);

        // Any non-Esc key cancels the pending double-Esc exit; single Esc after moving stays in Normal
        app.handle_key(key(KeyCode::Char('0')));
        assert_eq!(app.command_cursor, 0);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_mode, CommandInputMode::Normal);
        // Reset pending Esc via another motion before continuing Normal tests
        app.handle_key(key(KeyCode::Char('0')));
        assert_eq!(app.command_cursor, 0);
        app.handle_key(key(KeyCode::Char('2')));
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(app.command_cursor, 9); // 'F' in "Foo"
        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(app.command_cursor, 11); // 'o' end of "Foo"
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(app.command_cursor, 13); // 'B' in "Bar"
        app.handle_key(key(KeyCode::Char('b')));
        assert_eq!(app.command_cursor, 9); // 'F' in "Foo"
        app.handle_key(key(KeyCode::Char('f')));
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(app.command_cursor, 14); // 'a' in "Bar"
        app.handle_key(key(KeyCode::Char('T')));
        app.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(app.command_cursor, 13); // 'B' in "Bar"
        app.handle_key(key(KeyCode::Char('0')));
        app.handle_key(key(KeyCode::Char('t')));
        app.handle_key(key(KeyCode::Char('B')));
        assert_eq!(app.command_cursor, 12); // ' ' before "Bar"
        app.handle_key(key(KeyCode::Char('0')));
        app.handle_key(key(KeyCode::Char('f')));
        app.handle_key(key(KeyCode::Char('o')));
        assert_eq!(app.command_cursor, 3); // 'o' in "project"
        app.handle_key(key(KeyCode::Char(';')));
        assert_eq!(app.command_cursor, 10); // first 'o' in "Foo"
        app.handle_key(key(KeyCode::Char(';')));
        assert_eq!(app.command_cursor, 11); // second 'o' in "Foo"
        app.handle_key(key(KeyCode::Char(',')));
        assert_eq!(app.command_cursor, 10); // back to first 'o' in "Foo"

        // Operators: dw, cw, dd, cc, s, S, yy/p/P, u (undo)
        app.handle_key(key(KeyCode::Char('0')));
        app.handle_key(key(KeyCode::Char('2')));
        app.handle_key(key(KeyCode::Char('w'))); // 'F' in "Foo"
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(app.command_input, "/project Bar");
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.command_input, "/project Foo Bar");

        app.handle_key(key(KeyCode::Char('c')));
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(app.command_mode, CommandInputMode::Insert);
        assert_eq!(app.command_input, "/project  Bar");
        type_str(&mut app, "Baz");
        assert_eq!(app.command_input, "/project Baz Bar");

        // Esc mid-line steps left by 1 into Normal
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.command_mode, CommandInputMode::Normal);
        assert_eq!(app.command_cursor, 11); // 'z' in "Baz"

        // yw + p paste
        app.handle_key(key(KeyCode::Char('b'))); // 'B' in "Baz"
        app.handle_key(key(KeyCode::Char('y')));
        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(app.yank_register.text, "Baz");
        app.handle_key(key(KeyCode::Char('$')));
        app.handle_key(key(KeyCode::Char('p')));
        assert_eq!(app.command_input, "/project Baz BarBaz");
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.command_input, "/project Baz Bar");

        // s / S / dd / cc
        app.handle_key(key(KeyCode::Char('0')));
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.command_input, "");
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.command_input, "/project Baz Bar");

        // Insert Ctrl shortcuts: Ctrl+w, Ctrl+u, Ctrl+k, Ctrl+a, Ctrl+e
        app.handle_key(key(KeyCode::Char('A')));
        assert_eq!(app.command_mode, CommandInputMode::Insert);
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.command_input, "/project Baz ");
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL));
        assert_eq!(app.command_cursor, 0);
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert_eq!(app.command_cursor, 13);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.command_input, "");
        type_str(&mut app, "/project Alpha Extra");
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(app.command_input, "/project Alpha ");
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
        assert_eq!(app.command_cursor, 9);
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
        assert_eq!(app.command_input, "/project ");
        type_str(&mut app, "Alpha");
        app.handle_key(key(KeyCode::Esc));

        // Enter runs the command directly from Normal mode and resets sub-mode to Insert
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.command_mode, CommandInputMode::Insert);
        assert_eq!(app.selected_row().unwrap().name, "Alpha");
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

        // Mark Overdue WIP as ongoing -> moves exclusively from Overdue to Ongoing (sorted asc by deadline)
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
        assert_eq!(ongoing_names, vec!["Overdue WIP", "Today WIP"]);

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
        assert_eq!(ongoing_names, vec!["Live Conf", "Multi Day"]);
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
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));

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
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Ongoing));
        app.reload_from_disk(None).unwrap();
        assert!(
            app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOngoing(_)) && r.name == "Sprint Sync")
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
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOngoing(_)) && r.name == "Sprint Sync")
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

    #[test]
    fn duplicate_rename_preserves_notes_and_last_valid_name() {
        let tmp = TempDir::new("revert_name");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();
        app.execute_command_line("/project Work");
        app.execute_command_line("/task One, Two");
        let entity = app.selected_entity().unwrap().clone();
        let path = app.entity_details(&entity).unwrap().1.clone();
        let original = std::fs::read_to_string(&path).unwrap();
        let saved = original
            .replace("name: Two", "name: Valid")
            .replace("## Docs", "## Docs\nNew notes");
        std::fs::write(&path, &saved).unwrap();
        app.reload_from_disk(None).unwrap();
        let with_notes = saved.replace("New notes", "New notes and more");
        fs::write(&path, with_notes.replace("name: Valid", "name: One")).unwrap();
        app.finish_external_edit(entity.clone(), path.clone(), Some(original), None);
        assert_eq!(fs::read_to_string(&path).unwrap(), with_notes);
        assert_eq!(app.entity_details(&entity).unwrap().0, "Valid");
        assert_eq!(app.entity_markdown(&entity).unwrap(), with_notes);
    }

    #[test]
    fn event_enters_and_leaves_ongoing_within_a_minute() {
        let tmp = TempDir::new("event_boundaries");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let at = |second| today.and_hms_opt(10, 0, second).unwrap();
        let storage = Storage::new(tmp.path.clone());
        storage.create_event("Review").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events/review.md"),
                "---\nname: Review\nstart: 2026-12-17 10:00:10\nend: 2026-12-17 10:00:20\n---\n",
            )
            .unwrap();
        let mut app = AppState::load_with_datetime(storage, at(0)).unwrap();
        for (second, section) in [
            (9, SectionKind::Todays),
            (10, SectionKind::Ongoing),
            (20, SectionKind::Ongoing),
            (21, SectionKind::Overdue),
            (5, SectionKind::Todays),
        ] {
            app.set_now(at(second));
            let active: Vec<_> = app
                .rows
                .iter()
                .take(3)
                .filter(|row| row.has_children)
                .map(|row| row.id.clone())
                .collect();
            assert_eq!(
                active,
                vec![TreeNodeId::Section(section)],
                "second {second}"
            );
        }
    }

    #[test]
    fn time_only_tasks_follow_the_local_day_and_blank_tasks_stay_undated() {
        let tmp = TempDir::new("time_only");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let storage = Storage::new(tmp.path.clone());
        storage.create_project("Work").unwrap();
        let owner = TaskOwner::Project(vec!["work".into()]);
        let task = storage
            .create_task_with_due(&owner, &[], "Send", Some("14:30"))
            .unwrap();
        storage.create_task(&owner, &[], "Plan").unwrap();
        let mut app =
            AppState::load_with_datetime(storage, today.and_hms_opt(14, 30, 0).unwrap()).unwrap();
        for section in [
            SectionKind::Todays,
            SectionKind::Overdue,
            SectionKind::Projects,
        ] {
            app.expanded.insert(TreeNodeId::Section(section));
        }
        app.rebuild_rows(Some(TreeNodeId::InTodays(task.clone())));
        assert_eq!(app.selected_row().unwrap().name, "Send");
        let missing: Vec<_> = app
            .rows
            .iter()
            .filter(|r| r.missing_date)
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(missing, ["Plan"]);

        app.set_now(today.and_hms_opt(14, 30, 1).unwrap());
        assert_eq!(
            app.selected_row().unwrap().id,
            TreeNodeId::InOverdue(task.clone())
        );
        app.set_now(today.succ_opt().unwrap().and_hms_opt(0, 0, 0).unwrap());
        assert_eq!(app.selected_row().unwrap().id, TreeNodeId::InTodays(task));
        let source = fs::read_to_string(tmp.path.join("projects/work/tasks/send.md")).unwrap();
        assert!(source.contains("due: 14:30\n"));
    }

    #[test]
    fn overdue_updates_within_the_same_minute() {
        let tmp = TempDir::new("deadline");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let storage = Storage::new(tmp.path.clone());
        storage.create_project("Work").unwrap();
        storage
            .create_task_with_due(
                &TaskOwner::Project(vec!["work".into()]),
                &[],
                "Ship",
                Some("2026-12-17 10:00:10"),
            )
            .unwrap();
        let mut app =
            AppState::load_with_datetime(storage, today.and_hms_opt(10, 0, 0).unwrap()).unwrap();
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Overdue));
        app.rebuild_rows(None);
        app.set_now(today.and_hms_opt(10, 0, 10).unwrap());
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOverdue(_)))
        );
        app.set_now(today.and_hms_opt(10, 0, 11).unwrap());
        assert!(
            app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Ship")
        );
    }

    #[test]
    fn visual_mode_copy_paste_auto_rename_delete_cut_and_undo() {
        let tmp = TempDir::new("visual_mode_workflow");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/project Alpha");
        app.execute_command_line("/task Task One");
        app.execute_command_line("/task Sub A");
        app.execute_command_line("/project /Alpha");
        // Go back up to Alpha and add a sibling Task Two
        let alpha_idx = app.rows.iter().position(|r| r.name == "Alpha").unwrap();
        app.selected_index = alpha_idx;
        app.execute_command_line("/task Task Two");
        app.execute_command_line("/project /Beta");

        // Expand Alpha and Task One so Alpha, Task One, Sub A, Task Two, Beta are visible
        app.expanded.insert(TreeNodeId::Entity(EntityRef::Project {
            path: vec!["alpha".to_string()],
        }));
        app.expanded.insert(TreeNodeId::Entity(EntityRef::Task {
            owner: TaskOwner::Project(vec!["alpha".to_string()]),
            path: vec!["task-one".to_string()],
        }));
        app.rebuild_rows(Some(TreeNodeId::Entity(EntityRef::Task {
            owner: TaskOwner::Project(vec!["alpha".to_string()]),
            path: vec!["task-one".to_string()],
        })));

        // Enter Visual mode on Task One, extend down across Sub A and Task Two, test `o` swap
        let t1_idx = app.selected_index;
        app.handle_key(key(KeyCode::Char('v')));
        assert_eq!(app.mode, AppMode::Visual { anchor: t1_idx });
        app.handle_key(key(KeyCode::Char('2')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.visual_range(), Some((t1_idx, t1_idx + 2)));
        app.handle_key(key(KeyCode::Char('o')));
        assert_eq!(app.selected_index, t1_idx);
        assert_eq!(app.mode, AppMode::Visual { anchor: t1_idx + 2 });

        // Copy with `y` -> deduplicates Sub A (child of Task One), copies [Task One, Task Two]
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.entity_clipboard.len(), 2);

        // Paste into Alpha -> auto-renames to "Task One (copy)" (with Sub A) and "Task Two (copy)"
        let alpha_idx = app.rows.iter().position(|r| r.name == "Alpha").unwrap();
        app.selected_index = alpha_idx;
        app.handle_key(key(KeyCode::Char('p')));
        let alpha = app.find_project(&["alpha".to_string()]).unwrap();
        let names: Vec<&str> = alpha.tasks.iter().map(|t| t.name.as_str()).collect();
        assert!(names.contains(&"Task One"));
        assert!(names.contains(&"Task One (copy)"));
        assert!(names.contains(&"Task Two"));
        assert!(names.contains(&"Task Two (copy)"));
        let copied_t1 = alpha.tasks.iter().find(|t| t.name == "Task One (copy)").unwrap();
        assert_eq!(copied_t1.subtasks.len(), 1);
        assert_eq!(copied_t1.subtasks[0].name, "Sub A");

        // Undo paste with `u` -> removes the two pasted copies
        app.handle_key(key(KeyCode::Char('u')));
        let alpha = app.find_project(&["alpha".to_string()]).unwrap();
        assert_eq!(alpha.tasks.len(), 2);

        // Select Task One + Task Two in Visual mode and cut/delete immediately with `d`
        let t1_idx = app.rows.iter().position(|r| r.name == "Task One").unwrap();
        app.selected_index = t1_idx;
        app.handle_key(key(KeyCode::Char('v')));
        app.handle_key(key(KeyCode::Char('2')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.entity_clipboard.len(), 2);
        assert!(app.find_project(&["alpha".to_string()]).unwrap().tasks.is_empty());

        // Paste the cut items into Beta (move workflow!)
        let beta_idx = app.rows.iter().position(|r| r.name == "Beta").unwrap();
        app.selected_index = beta_idx;
        app.handle_key(key(KeyCode::Char('p')));
        let beta = app.find_project(&["beta".to_string()]).unwrap();
        assert_eq!(beta.tasks.len(), 2);
        assert_eq!(beta.tasks[0].subtasks.len(), 1);

        // Undo paste (removes from Beta), then undo delete (restores into Alpha with Sub A intact!)
        app.handle_key(key(KeyCode::Char('u')));
        assert!(app.find_project(&["beta".to_string()]).unwrap().tasks.is_empty());
        app.handle_key(key(KeyCode::Char('u')));
        let alpha = app.find_project(&["alpha".to_string()]).unwrap();
        assert_eq!(alpha.tasks.len(), 2);
        assert_eq!(alpha.tasks[0].name, "Task One");
        assert_eq!(alpha.tasks[0].subtasks[0].name, "Sub A");
        assert_eq!(alpha.tasks[1].name, "Task Two");
    }

    #[test]
    fn pasting_task_onto_task_prompts_same_level_vs_nested() {
        let tmp = TempDir::new("paste_task_prompt");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/project Work");
        app.execute_command_line("/task Alpha");
        app.execute_command_line("/event /Meetup");

        // Copy Alpha task via Visual mode
        let alpha_idx = app
            .rows
            .iter()
            .position(|r| {
                matches!(
                    r.id,
                    TreeNodeId::Entity(EntityRef::Task {
                        owner: TaskOwner::Project(_),
                        ..
                    })
                ) && r.name == "Alpha"
            })
            .unwrap();
        app.selected_index = alpha_idx;
        app.handle_key(key(KeyCode::Char('v')));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.entity_clipboard.len(), 1);

        // Pasting task onto an Event creates a nested task directly (no prompt)
        let meetup_idx = app.rows.iter().position(|r| r.name == "Meetup").unwrap();
        app.selected_index = meetup_idx;
        app.handle_key(key(KeyCode::Char('p')));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.find_event(&[], "meetup").unwrap().tasks.len(), 1);
        assert_eq!(app.find_event(&[], "meetup").unwrap().tasks[0].name, "Alpha");

        // Pasting task onto Alpha task enters ConfirmPaste prompt
        let alpha_idx = app
            .rows
            .iter()
            .position(|r| {
                matches!(
                    r.id,
                    TreeNodeId::Entity(EntityRef::Task {
                        owner: TaskOwner::Project(_),
                        ..
                    })
                ) && r.name == "Alpha"
            })
            .unwrap();
        app.selected_index = alpha_idx;
        app.handle_key(key(KeyCode::Char('p')));
        assert!(matches!(
            app.mode,
            AppMode::ConfirmPaste { ref target_name, .. } if target_name == "Alpha"
        ));

        // Esc cancels without modifying Work
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.find_project(&["work".to_string()]).unwrap().tasks.len(), 1);

        // Choosing `s` creates a same-level sibling task ("Alpha (copy)")
        app.handle_key(key(KeyCode::Char('p')));
        app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(app.mode, AppMode::Normal);
        let work = app.find_project(&["work".to_string()]).unwrap();
        assert_eq!(work.tasks.len(), 2);
        assert!(work.tasks.iter().any(|t| t.name == "Alpha (copy)"));
        assert!(work.tasks[0].subtasks.is_empty());

        // `u` undoes the same-level paste
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.find_project(&["work".to_string()]).unwrap().tasks.len(), 1);

        // Choosing `n` creates a nested subtask under Alpha
        let alpha_idx = app
            .rows
            .iter()
            .position(|r| {
                matches!(
                    r.id,
                    TreeNodeId::Entity(EntityRef::Task {
                        owner: TaskOwner::Project(_),
                        ..
                    })
                ) && r.name == "Alpha"
            })
            .unwrap();
        app.selected_index = alpha_idx;
        app.handle_key(key(KeyCode::Char('p')));
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!(app.mode, AppMode::Normal);
        let work = app.find_project(&["work".to_string()]).unwrap();
        assert_eq!(work.tasks.len(), 1);
        assert_eq!(work.tasks[0].subtasks.len(), 1);
        assert_eq!(work.tasks[0].subtasks[0].name, "Alpha");
    }

    #[test]
    fn normal_mode_copy_paste_delete_motions_counts_and_undo() {
        let tmp = TempDir::new("normal_copy_delete");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/project Work");
        app.execute_command_line("/task Alpha, Beta, Gamma");
        app.execute_command_line("/event /Meetup");

        // Section header guard: `yy` and `dd` on a section header do nothing
        let proj_sec_idx = app
            .rows
            .iter()
            .position(|r| r.id == TreeNodeId::Section(SectionKind::Projects))
            .unwrap();
        app.selected_index = proj_sec_idx;
        app.handle_key(key(KeyCode::Char('y')));
        app.handle_key(key(KeyCode::Char('y')));
        assert!(app.entity_clipboard.is_empty());
        assert_eq!(app.status_message.as_ref().unwrap().1, true);
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.data.projects.len(), 1);

        // `yy` copies current task in Normal mode, `p` onto Event pastes nested task directly
        let alpha_idx = app
            .rows
            .iter()
            .position(|r| {
                matches!(
                    r.id,
                    TreeNodeId::Entity(EntityRef::Task {
                        owner: TaskOwner::Project(_),
                        ..
                    })
                ) && r.name == "Alpha"
            })
            .unwrap();
        app.selected_index = alpha_idx;
        app.handle_key(key(KeyCode::Char('y')));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.entity_clipboard.len(), 1);

        let meetup_idx = app.rows.iter().position(|r| r.name == "Meetup").unwrap();
        app.selected_index = meetup_idx;
        app.handle_key(key(KeyCode::Char('p')));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.find_event(&[], "meetup").unwrap().tasks.len(), 1);

        // `Y` copies current task, `p` onto task triggers ConfirmPaste (`s` same-level)
        let beta_idx = app.rows.iter().position(|r| r.name == "Beta").unwrap();
        app.selected_index = beta_idx;
        app.handle_key(key(KeyCode::Char('Y')));
        app.handle_key(key(KeyCode::Char('p')));
        assert!(matches!(app.mode, AppMode::ConfirmPaste { .. }));
        app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(app.find_project(&["work".to_string()]).unwrap().tasks.len(), 4);

        // `u` undoes paste
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.find_project(&["work".to_string()]).unwrap().tasks.len(), 3);

        // `2dd` deletes two consecutive tasks (Alpha & Beta), leaving Gamma, and copies both
        let alpha_idx = app
            .rows
            .iter()
            .position(|r| {
                matches!(
                    r.id,
                    TreeNodeId::Entity(EntityRef::Task {
                        owner: TaskOwner::Project(_),
                        ..
                    })
                ) && r.name == "Alpha"
            })
            .unwrap();
        app.selected_index = alpha_idx;
        app.handle_key(key(KeyCode::Char('2')));
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('d')));
        let work = app.find_project(&["work".to_string()]).unwrap();
        assert_eq!(work.tasks.len(), 1);
        assert_eq!(work.tasks[0].name, "Gamma");
        assert_eq!(app.entity_clipboard.len(), 2);

        // `u` restores both deleted tasks
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.find_project(&["work".to_string()]).unwrap().tasks.len(), 3);

        // `x` deletes current task immediately, undoable with `u`
        let gamma_idx = app.rows.iter().position(|r| r.name == "Gamma").unwrap();
        app.selected_index = gamma_idx;
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.find_project(&["work".to_string()]).unwrap().tasks.len(), 2);
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.find_project(&["work".to_string()]).unwrap().tasks.len(), 3);

        // `yj` copies current + next row (2 tasks)
        let alpha_idx = app
            .rows
            .iter()
            .position(|r| {
                matches!(
                    r.id,
                    TreeNodeId::Entity(EntityRef::Task {
                        owner: TaskOwner::Project(_),
                        ..
                    })
                ) && r.name == "Alpha"
            })
            .unwrap();
        app.selected_index = alpha_idx;
        app.handle_key(key(KeyCode::Char('y')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.entity_clipboard.len(), 2);

        // `d` followed by `Esc` cancels pending operator without closing details panel
        app.panel_mode = PanelMode::Details;
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.panel_mode, PanelMode::Details);
        assert_eq!(app.find_project(&["work".to_string()]).unwrap().tasks.len(), 3);
    }
}
