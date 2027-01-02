//! Resolve and validate the entire batch before creating any entities.
use std::collections::HashSet;

use super::{AppMode, AppState, PanelMode};
use crate::model::{EntityRef, ProjectItem, SectionKind, TaskItem, TaskOwner, TreeNodeId};
use crate::storage::slugify;

#[derive(Clone, Copy)]
pub(super) enum CreateKind {
    Project,
    Event,
    Task,
}

impl CreateKind {
    fn label(self) -> &'static str {
        match self {
            Self::Project => "Project",
            Self::Event => "Event",
            Self::Task => "Task",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Destination {
    Project(Vec<String>),
    Event(Vec<String>),
    Task(TaskOwner, Vec<String>),
}

impl AppState {
    pub(super) fn create_batch(&mut self, kind: CreateKind, entries: &[String]) {
        if let Some(section) = self.restricted_creation_section() {
            self.set_status(
                format!("Cannot create projects, events, or tasks in {section}"),
                true,
            );
            return;
        }
        let label = kind.label();
        let mut targets = Vec::with_capacity(entries.len());
        let mut seen = HashSet::new();
        let mut needs_inbox = false;
        for entry in entries {
            let (parent, name) = match entry.rsplit_once('/') {
                Some((parent, leaf)) => (Some(parent.trim()), leaf.trim()),
                None => (None, entry.trim()),
            };
            if name.is_empty() {
                self.set_status(format!("{label} name cannot be empty"), true);
                return;
            }
            let destination = match self.resolve_destination(kind, parent) {
                Ok(destination) => destination,
                Err(error) => {
                    self.set_status(error, true);
                    return;
                }
            };
            let in_today = matches!(kind, CreateKind::Task)
                && parent.is_none()
                && matches!(
                    self.selected_row().map(|r| &r.id),
                    Some(TreeNodeId::Section(SectionKind::Todays) | TreeNodeId::InTodays(_))
                );
            needs_inbox |= in_today && self.selected_entity().is_none();
            let exists = match &destination {
                Destination::Project(path) => self.project_sibling_exists(path, name, None),
                Destination::Event(path) => self.event_sibling_exists(path, name, None),
                Destination::Task(owner, path) => self.task_sibling_exists(owner, path, name, None),
            };
            if exists || !seen.insert((destination.clone(), slugify(name))) {
                self.set_status(format!("{label} \"{name}\" already exists here"), true);
                return;
            }
            targets.push((destination, name, in_today));
        }

        if needs_inbox && let Err(err) = self.storage.ensure_project("inbox", "Inbox") {
            self.set_status(format!("Failed to prepare Inbox: {err}"), true);
            return;
        }
        let today = self.today.to_string();
        let mut last = None;
        for (destination, name, in_today) in targets {
            let result = match destination {
                Destination::Project(path) => self.storage.create_project_in(&path, name),
                Destination::Event(path) => self.storage.create_event_in(&path, name),
                Destination::Task(owner, path) => self.storage.create_task_with_due(
                    &owner,
                    &path,
                    name,
                    Some(today.as_str()),
                ),
            };
            let entity = match result {
                Ok(entity) => entity,
                Err(err) => {
                    if last.is_some() {
                        self.sync.notify_local_change();
                        let _ = self.reload_from_disk(last);
                    }
                    self.set_status(err.to_string(), true);
                    return;
                }
            };
            self.expand_created_path(&entity);
            last = Some(if in_today {
                self.expanded
                    .insert(TreeNodeId::Section(SectionKind::Todays));
                TreeNodeId::InTodays(entity)
            } else {
                TreeNodeId::Entity(entity)
            });
        }

        let noun = label.to_ascii_lowercase();
        self.sync.notify_local_change();
        if let Err(err) = self.reload_from_disk(last) {
            self.set_status(format!("Created {noun}, reload failed: {err}"), true);
            return;
        }
        self.panel_mode = PanelMode::Hidden;
        self.mode = AppMode::Normal;
        if let [entry] = entries {
            self.set_status(format!("Created {noun} \"{entry}\""), false);
        } else {
            self.set_status(format!("Created {} {noun}s", entries.len()), false);
        }
    }

    fn resolve_destination(
        &self,
        kind: CreateKind,
        parent: Option<&str>,
    ) -> Result<Destination, String> {
        let segments: Vec<_> = parent
            .unwrap_or_default()
            .split('/')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if matches!(kind, CreateKind::Task) {
            let (owner, path) = match parent {
                Some(parent) => self
                    .resolve_task_path_from_root(&segments)
                    .ok_or_else(|| format!("Parent \"{parent}\" not found"))?,
                None => self
                    .current_task_scope()
                    .ok_or("Select Today, an event, project, or task first")?,
            };
            return Ok(Destination::Task(owner, path));
        }

        let path = match parent {
            Some(parent) => self
                .resolve_project_path(&segments)
                .ok_or_else(|| format!("Parent project \"{parent}\" not found"))?,
            None => self.current_project_scope(),
        };
        Ok(if matches!(kind, CreateKind::Project) {
            Destination::Project(path)
        } else {
            Destination::Event(path)
        })
    }

    fn current_task_scope(&self) -> Option<(TaskOwner, Vec<String>)> {
        if matches!(
            self.selected_row()?.id,
            TreeNodeId::Section(SectionKind::Todays)
        ) {
            return Some((TaskOwner::Project(vec!["inbox".into()]), Vec::new()));
        }
        Some(match self.selected_entity()? {
            EntityRef::Project { path } => (TaskOwner::Project(path.clone()), Vec::new()),
            EntityRef::Event { project_path, slug } => (
                TaskOwner::Event {
                    project_path: project_path.clone(),
                    slug: slug.clone(),
                },
                Vec::new(),
            ),
            EntityRef::Task { owner, path } => (owner.clone(), path.clone()),
        })
    }

    fn expand_created_path(&mut self, entity: &EntityRef) {
        let path = project_path(entity);
        if path.is_empty() {
            self.expanded
                .insert(TreeNodeId::Section(SectionKind::Events));
        } else {
            self.expanded
                .insert(TreeNodeId::Section(SectionKind::Projects));
            for len in 1..=path.len() {
                self.expanded.insert(TreeNodeId::Entity(EntityRef::Project {
                    path: path[..len].to_vec(),
                }));
            }
        }
        if let EntityRef::Task { owner, path } = entity {
            if let TaskOwner::Event { project_path, slug } = owner {
                self.expanded.insert(TreeNodeId::Entity(EntityRef::Event {
                    project_path: project_path.clone(),
                    slug: slug.clone(),
                }));
            }
            for len in 1..path.len() {
                self.expanded.insert(TreeNodeId::Entity(EntityRef::Task {
                    owner: owner.clone(),
                    path: path[..len].to_vec(),
                }));
            }
        }
    }

    fn current_project_scope(&self) -> Vec<String> {
        self.selected_entity()
            .map(project_path)
            .unwrap_or_default()
            .to_vec()
    }

    /// Resolves a sequence of project path segments (matching `slug` or `name` case-insensitively)
    /// against `self.data.projects`, returning canonical slugs if every segment exists.
    pub(super) fn resolve_project_path(&self, segments: &[&str]) -> Option<Vec<String>> {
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

    /// Walks `segments` starting from global root (`projects` + `events`) for `/task`.
    /// Level 0 matches a top-level project (preferred) or event.
    /// Once inside a project (with empty `task_path`), segments traverse nested sub-projects,
    /// project-nested events, or direct tasks. Once inside a task or event, segments traverse tasks/subtasks only.
    pub(super) fn resolve_task_path_from_root(
        &self,
        segments: &[&str],
    ) -> Option<(TaskOwner, Vec<String>)> {
        let (&first, rest) = segments.split_first()?;
        let mut cur_owner = if let Some(proj) = self
            .data
            .projects
            .iter()
            .find(|p| p.slug.eq_ignore_ascii_case(first) || p.name.eq_ignore_ascii_case(first))
        {
            TaskOwner::Project(vec![proj.slug.clone()])
        } else {
            let ev = self.data.events.iter().find(|e| {
                e.slug.eq_ignore_ascii_case(first) || e.name.eq_ignore_ascii_case(first)
            })?;
            TaskOwner::Event {
                project_path: Vec::new(),
                slug: ev.slug.clone(),
            }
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
                        } else {
                            let task = proj.tasks.iter().find(|t| {
                                t.slug.eq_ignore_ascii_case(seg) || t.name.eq_ignore_ascii_case(seg)
                            })?;
                            cur_task_path.push(task.slug.clone());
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

    pub(super) fn restricted_creation_section(&self) -> Option<&'static str> {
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

    pub(super) fn projects_at(&self, parent_path: &[String]) -> &[ProjectItem] {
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

    pub(super) fn duplicate_sibling_error_for_entity(
        &self,
        entity: &EntityRef,
        new_name: &str,
    ) -> Option<String> {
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
}

fn project_path(entity: &EntityRef) -> &[String] {
    match entity {
        EntityRef::Project { path }
        | EntityRef::Event {
            project_path: path, ..
        }
        | EntityRef::Task {
            owner: TaskOwner::Project(path),
            ..
        }
        | EntityRef::Task {
            owner: TaskOwner::Event {
                project_path: path, ..
            },
            ..
        } => path,
    }
}
