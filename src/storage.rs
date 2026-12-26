use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{NaiveDate, NaiveDateTime, NaiveTime};

use crate::model::{EntityRef, EventItem, ProjectItem, StoreData, TaskItem, TaskOwner};

/// File-backed storage under a root directory (e.g. `./.copitask`).
#[derive(Debug, Clone)]
pub struct Storage {
    root: PathBuf,
}

impl Storage {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn events_dir(&self) -> PathBuf {
        self.root.join("events")
    }

    fn projects_dir(&self) -> PathBuf {
        self.root.join("projects")
    }

    /// Ensures the base `events/` and `projects/` directories exist.
    pub fn ensure_dirs(&self) -> Result<()> {
        fs::create_dir_all(self.events_dir())
            .with_context(|| format!("failed to create {}", self.events_dir().display()))?;
        fs::create_dir_all(self.projects_dir())
            .with_context(|| format!("failed to create {}", self.projects_dir().display()))?;
        Ok(())
    }

    /// Loads all events and projects (with nested tasks/subtasks) from disk,
    /// sorted relative to the current local date.
    #[cfg(test)]
    pub fn load_all(&self) -> Result<StoreData> {
        self.load_all_with_date(chrono::Local::now().date_naive())
    }

    /// Loads all events and projects (with nested events and tasks/subtasks) from disk,
    /// sorted by date/time relative to `today`.
    pub fn load_all_with_date(&self, today: NaiveDate) -> Result<StoreData> {
        self.ensure_dirs()?;

        let events = load_events_in_dir(&self.events_dir())?;
        let projects = load_projects_in_dir(&self.projects_dir())?;

        let mut data = StoreData { events, projects };
        sort_store_data(&mut data, today);
        Ok(data)
    }

    /// Returns the filesystem directory storing events at root (`events/`) or inside a project.
    pub fn events_dir_for(&self, project_path: &[String]) -> PathBuf {
        if project_path.is_empty() {
            self.events_dir()
        } else {
            self.project_dir(project_path).join("events")
        }
    }

    /// Creates a new top-level Event Markdown file and returns its `EntityRef`.
    #[cfg(test)]
    pub fn create_event(&self, name: &str) -> Result<EntityRef> {
        self.create_event_in(&[], name)
    }

    /// Creates a new Event at root (`project_path` empty) or nested inside `project_path`.
    pub fn create_event_in(&self, project_path: &[String], name: &str) -> Result<EntityRef> {
        let name = name.trim();
        if name.is_empty() {
            bail!("event name cannot be empty");
        }
        self.ensure_dirs()?;

        if !project_path.is_empty() && !self.project_dir(project_path).is_dir() {
            bail!("parent project '{}' does not exist", project_path.join("/"));
        }
        let container_dir = self.events_dir_for(project_path);
        let slug = slugify(name);
        if container_dir.join(format!("{slug}.md")).exists()
            || container_dir.join(&slug).exists()
        {
            bail!("event \"{name}\" already exists here");
        }
        fs::create_dir_all(&container_dir)?;
        let path = container_dir.join(format!("{slug}.md"));
        fs::write(&path, event_template(name))
            .with_context(|| format!("failed to write {}", path.display()))?;

        Ok(EntityRef::Event {
            project_path: project_path.to_vec(),
            slug,
        })
    }

    /// Returns the filesystem directory for a project path (`projects/<p1>/projects/<p2>/...`).
    pub fn project_dir(&self, path: &[String]) -> PathBuf {
        let mut dir = self.projects_dir();
        for (i, slug) in path.iter().enumerate() {
            if i > 0 {
                dir.push("projects");
            }
            dir.push(slug);
        }
        dir
    }

    /// Creates a new top-level Project directory + `_project.md` and returns its `EntityRef`.
    #[cfg(test)]
    pub fn create_project(&self, name: &str) -> Result<EntityRef> {
        self.create_project_in(&[], name)
    }

    /// Creates a new Project at top-level (`parent_path` empty) or nested inside `parent_path`.
    pub fn create_project_in(&self, parent_path: &[String], name: &str) -> Result<EntityRef> {
        let name = name.trim();
        if name.is_empty() {
            bail!("project name cannot be empty");
        }
        self.ensure_dirs()?;

        let container_dir = if parent_path.is_empty() {
            self.projects_dir()
        } else {
            let parent_dir = self.project_dir(parent_path);
            if !parent_dir.is_dir() {
                bail!("parent project '{}' does not exist", parent_path.join("/"));
            }
            parent_dir.join("projects")
        };

        let slug = slugify(name);
        if container_dir.join(&slug).exists() {
            bail!("project \"{name}\" already exists here");
        }
        fs::create_dir_all(&container_dir)?;
        let project_dir = container_dir.join(&slug);
        fs::create_dir_all(project_dir.join("tasks"))?;
        let md_path = project_dir.join("_project.md");
        fs::write(&md_path, project_template(name))
            .with_context(|| format!("failed to write {}", md_path.display()))?;

        let mut path = parent_path.to_vec();
        path.push(slug);
        Ok(EntityRef::Project { path })
    }

    /// Ensures a project directory with `_project.md` exists for `slug`, returning `slug`.
    pub fn ensure_project(&self, slug: &str, name: &str) -> Result<String> {
        self.ensure_dirs()?;
        let project_dir = self.projects_dir().join(slug);
        fs::create_dir_all(project_dir.join("tasks"))?;
        let md_path = project_dir.join("_project.md");
        if !md_path.is_file() {
            fs::write(&md_path, project_template(name))
                .with_context(|| format!("failed to write {}", md_path.display()))?;
        }
        Ok(slug.to_string())
    }

    /// Creates a new Task under an Event or Project, or nested Subtask under an existing Task.
    #[cfg(test)]
    pub fn create_task(&self, owner: &TaskOwner, parent_path: &[String], name: &str) -> Result<EntityRef> {
        self.create_task_with_due(owner, parent_path, name, None)
    }

    /// Creates a new Task or Subtask with an optional initial `due` frontmatter value.
    pub fn create_task_with_due(
        &self,
        owner: &TaskOwner,
        parent_path: &[String],
        name: &str,
        due: Option<&str>,
    ) -> Result<EntityRef> {
        let name = name.trim();
        if name.is_empty() {
            bail!("task name cannot be empty");
        }
        self.ensure_dirs()?;

        let slug = slugify(name);
        let check_dir = self.task_list_dir(owner, parent_path);
        if check_dir.join(format!("{slug}.md")).exists() || check_dir.join(&slug).exists() {
            bail!("task \"{name}\" already exists here");
        }

        let container_dir = self.resolve_task_container_for_insert(owner, parent_path)?;
        fs::create_dir_all(&container_dir)?;

        let task_file = container_dir.join(format!("{slug}.md"));
        fs::write(&task_file, task_template_with_due(name, due))
            .with_context(|| format!("failed to write {}", task_file.display()))?;

        let mut path = parent_path.to_vec();
        path.push(slug);
        Ok(EntityRef::Task {
            owner: owner.clone(),
            path,
        })
    }

    /// Writes updated raw Markdown content to an existing entity's `.md` file.
    pub fn save_markdown(&self, file_path: &Path, content: &str) -> Result<()> {
        if let Some(parent) = file_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(file_path, content)
            .with_context(|| format!("failed to save {}", file_path.display()))?;
        Ok(())
    }

    /// Updates the `done` YAML frontmatter field on an existing entity's `.md` file.
    /// Marking an entity as `done: true` also clears `ongoing: false`.
    pub fn set_markdown_done(&self, file_path: &Path, done: bool) -> Result<()> {
        let raw = if file_path.is_file() {
            fs::read_to_string(file_path)
                .with_context(|| format!("failed to read {}", file_path.display()))?
        } else {
            let fallback_name = file_path
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("item");
            project_template(fallback_name)
        };
        let mut updated = set_frontmatter_field(&raw, "done", if done { "true" } else { "false" });
        if done {
            let (fields, _) = parse_frontmatter(&updated);
            if field_bool(&fields, "ongoing") {
                updated = set_frontmatter_field(&updated, "ongoing", "false");
            }
        }
        self.save_markdown(file_path, &updated)
    }

    /// Updates the `ongoing` YAML frontmatter field on an existing task's `.md` file.
    /// Marking a task as `ongoing: true` also clears `done: false`.
    pub fn set_markdown_ongoing(&self, file_path: &Path, ongoing: bool) -> Result<()> {
        let raw = fs::read_to_string(file_path)
            .with_context(|| format!("failed to read {}", file_path.display()))?;
        let mut updated =
            set_frontmatter_field(&raw, "ongoing", if ongoing { "true" } else { "false" });
        if ongoing {
            let (fields, _) = parse_frontmatter(&updated);
            if field_bool(&fields, "done") {
                updated = set_frontmatter_field(&updated, "done", "false");
            }
        }
        self.save_markdown(file_path, &updated)
    }

    /// Deletes an entity (and any nested subtasks/tasks) from disk.
    pub fn delete_entity(&self, entity: &EntityRef) -> Result<()> {
        match entity {
            EntityRef::Event { project_path, slug } => {
                let dir = self.events_dir_for(project_path);
                let md_file = dir.join(format!("{slug}.md"));
                let dir_node = dir.join(slug);
                if md_file.is_file() {
                    fs::remove_file(&md_file)
                        .with_context(|| format!("failed to remove {}", md_file.display()))?;
                }
                if dir_node.is_dir() {
                    fs::remove_dir_all(&dir_node)
                        .with_context(|| format!("failed to remove {}", dir_node.display()))?;
                }
            }
            EntityRef::Project { path } => {
                if path.is_empty() {
                    bail!("invalid empty project path");
                }
                let dir = self.project_dir(path);
                if dir.exists() {
                    fs::remove_dir_all(&dir)
                        .with_context(|| format!("failed to remove {}", dir.display()))?;
                }
            }
            EntityRef::Task { owner, path } => {
                if path.is_empty() {
                    bail!("invalid empty task path");
                }
                let parent_container = self.task_list_dir(owner, &path[..path.len() - 1]);
                let leaf_slug = &path[path.len() - 1];
                let md_file = parent_container.join(format!("{leaf_slug}.md"));
                let dir_node = parent_container.join(leaf_slug);
                if md_file.is_file() {
                    fs::remove_file(&md_file)
                        .with_context(|| format!("failed to remove {}", md_file.display()))?;
                }
                if dir_node.is_dir() {
                    fs::remove_dir_all(&dir_node)
                        .with_context(|| format!("failed to remove {}", dir_node.display()))?;
                }
            }
        }
        Ok(())
    }

    /// Returns the `tasks/` or `subtasks/` directory holding children for `parent_path`.
    fn task_list_dir(&self, owner: &TaskOwner, parent_path: &[String]) -> PathBuf {
        let mut dir = match owner {
            TaskOwner::Event { project_path, slug } => self.events_dir_for(project_path).join(slug),
            TaskOwner::Project(path) => self.project_dir(path),
        }
        .join("tasks");
        for slug in parent_path {
            dir = dir.join(slug).join("subtasks");
        }
        dir
    }

    /// Promotes any leaf `<slug>.md` (an event or parent task) into `<slug>/_event.md`
    /// or `<slug>/_task.md` so nested tasks/subtasks can be stored under it.
    fn resolve_task_container_for_insert(
        &self,
        owner: &TaskOwner,
        parent_path: &[String],
    ) -> Result<PathBuf> {
        let mut list_dir = match owner {
            TaskOwner::Event { project_path, slug } => {
                let events_dir = self.events_dir_for(project_path);
                let flat_file = events_dir.join(format!("{slug}.md"));
                let event_dir = events_dir.join(slug);
                let nested_md = event_dir.join("_event.md");
                let tasks_dir = event_dir.join("tasks");
                promote_if_flat(
                    &flat_file,
                    &nested_md,
                    &tasks_dir,
                    &format!("event '{slug}' does not exist"),
                )?;
                tasks_dir
            }
            TaskOwner::Project(path) => {
                if path.is_empty() {
                    bail!("invalid empty project path");
                }
                let project_dir = self.project_dir(path);
                if !project_dir.is_dir() {
                    bail!("project '{}' does not exist", path.join("/"));
                }
                project_dir.join("tasks")
            }
        };

        for slug in parent_path {
            let flat_file = list_dir.join(format!("{slug}.md"));
            let task_dir = list_dir.join(slug);
            let nested_md = task_dir.join("_task.md");
            let subtasks_dir = task_dir.join("subtasks");

            promote_if_flat(
                &flat_file,
                &nested_md,
                &subtasks_dir,
                &format!("parent task '{slug}' does not exist"),
            )?;

            list_dir = subtasks_dir;
        }
        Ok(list_dir)
    }
}

fn promote_if_flat(
    flat_file: &Path,
    nested_md: &Path,
    child_dir: &Path,
    missing_err: &str,
) -> Result<()> {
    if flat_file.is_file() && !nested_md.exists() {
        fs::create_dir_all(child_dir)?;
        fs::rename(flat_file, nested_md).with_context(|| {
            format!(
                "failed to promote {} to {}",
                flat_file.display(),
                nested_md.display()
            )
        })?;
    } else if !nested_md.is_file() {
        bail!("{missing_err}");
    }
    Ok(())
}

fn load_events_in_dir(dir: &Path) -> Result<Vec<EventItem>> {
    let mut events = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("md")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            events.push(load_event_file(stem, &path, Vec::new())?);
        } else if path.is_dir() {
            let event_md = path.join("_event.md");
            if event_md.is_file()
                && let Some(slug) = path.file_name().and_then(|s| s.to_str())
            {
                let tasks_dir = path.join("tasks");
                let tasks = if tasks_dir.is_dir() {
                    load_tasks_in_dir(&tasks_dir)?
                } else {
                    Vec::new()
                };
                events.push(load_event_file(slug, &event_md, tasks)?);
            }
        }
    }
    Ok(events)
}

fn load_event_file(slug: &str, path: &Path, tasks: Vec<TaskItem>) -> Result<EventItem> {
    let raw_markdown =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    let (fields, _) = parse_frontmatter(&raw_markdown);

    Ok(EventItem {
        slug: slug.to_string(),
        name: field_or(&fields, "name", slug),
        start: field_or(&fields, "start", ""),
        end: field_or(&fields, "end", ""),
        estimated: field_or(&fields, "estimated", ""),
        done: field_bool(&fields, "done"),
        file_path: path.to_path_buf(),
        tasks,
    })
}

fn load_projects_in_dir(dir: &Path) -> Result<Vec<ProjectItem>> {
    let mut projects = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir()
            && let Some(slug) = path.file_name().and_then(|s| s.to_str())
        {
            projects.push(load_project(slug, &path)?);
        }
    }
    Ok(projects)
}

fn load_project(slug: &str, dir: &Path) -> Result<ProjectItem> {
    let md_path = dir.join("_project.md");
    let raw_markdown = if md_path.is_file() {
        fs::read_to_string(&md_path)
            .with_context(|| format!("failed to read {}", md_path.display()))?
    } else {
        project_template(slug)
    };
    let subprojects_dir = dir.join("projects");
    let projects = if subprojects_dir.is_dir() {
        load_projects_in_dir(&subprojects_dir)?
    } else {
        Vec::new()
    };
    let events_dir = dir.join("events");
    let events = if events_dir.is_dir() {
        load_events_in_dir(&events_dir)?
    } else {
        Vec::new()
    };
    let (fields, _) = parse_frontmatter(&raw_markdown);
    let tasks_dir = dir.join("tasks");
    let tasks = if tasks_dir.is_dir() {
        load_tasks_in_dir(&tasks_dir)?
    } else {
        Vec::new()
    };

    Ok(ProjectItem {
        slug: slug.to_string(),
        name: field_or(&fields, "name", slug),
        done: field_bool(&fields, "done"),
        file_path: md_path,
        projects,
        events,
        tasks,
    })
}

fn load_tasks_in_dir(dir: &Path) -> Result<Vec<TaskItem>> {
    let mut tasks = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("md") {
            if let Some(slug) = path.file_stem().and_then(|s| s.to_str()) {
                tasks.push(load_task_file(slug, &path, Vec::new())?);
            }
        } else if path.is_dir() {
            let task_md = path.join("_task.md");
            if task_md.is_file()
                && let Some(slug) = path.file_name().and_then(|s| s.to_str())
            {
                let subtasks_dir = path.join("subtasks");
                let subtasks = if subtasks_dir.is_dir() {
                    load_tasks_in_dir(&subtasks_dir)?
                } else {
                    Vec::new()
                };
                tasks.push(load_task_file(slug, &task_md, subtasks)?);
            }
        }
    }
    Ok(tasks)
}

fn load_task_file(slug: &str, md_path: &Path, subtasks: Vec<TaskItem>) -> Result<TaskItem> {
    let raw_markdown = fs::read_to_string(md_path)
        .with_context(|| format!("failed to read {}", md_path.display()))?;
    let (fields, _) = parse_frontmatter(&raw_markdown);

    Ok(TaskItem {
        slug: slug.to_string(),
        name: field_or(&fields, "name", slug),
        due: field_or(&fields, "due", ""),
        remaining: field_or(&fields, "remaining", ""),
        estimated: field_or(&fields, "estimated", ""),
        done: field_bool(&fields, "done"),
        ongoing: field_bool(&fields, "ongoing"),
        file_path: md_path.to_path_buf(),
        subtasks,
    })
}

/// Parses optional YAML-like `---` frontmatter `key: value` lines and returns `(fields, body)`.
pub fn parse_frontmatter(raw: &str) -> (Vec<(String, String)>, String) {
    let normalized = raw.replace("\r\n", "\n");
    let mut lines = normalized.lines();
    let Some(first) = lines.next() else {
        return (Vec::new(), String::new());
    };
    if first.trim() != "---" {
        return (Vec::new(), normalized);
    }

    let mut fields = Vec::new();
    let mut closed = false;
    let mut body_lines = Vec::new();

    for line in lines {
        if !closed {
            if line.trim() == "---" {
                closed = true;
                continue;
            }
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_lowercase();
                let val = strip_quotes(v.trim());
                if !key.is_empty() {
                    fields.push((key, val));
                }
            }
        } else {
            body_lines.push(line);
        }
    }

    if !closed {
        return (Vec::new(), normalized);
    }

    let body = body_lines.join("\n");
    (fields, body.trim_start_matches('\n').to_string())
}

fn strip_quotes(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn field_or(fields: &[(String, String)], key: &str, default: &str) -> String {
    fields
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn field_bool(fields: &[(String, String)], key: &str) -> bool {
    fields
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .map(|(_, v)| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "yes" | "1"))
        .unwrap_or(false)
}

/// Inserts or updates `key: value` inside a document's leading YAML frontmatter block.
pub fn set_frontmatter_field(raw: &str, key: &str, value: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let had_trailing_newline = normalized.ends_with('\n');
    let lines: Vec<&str> = normalized.lines().collect();

    if lines.first().map(|l| l.trim()) == Some("---")
        && let Some(close_idx) = lines.iter().skip(1).position(|l| l.trim() == "---")
    {
        let close_pos = close_idx + 1;
        let target_key = key.to_ascii_lowercase();
        let new_line = format!("{key}: {value}");
        let mut out_lines: Vec<String> = Vec::with_capacity(lines.len() + 1);
        let mut replaced = false;

        out_lines.push(lines[0].to_string());
        for line in &lines[1..close_pos] {
            if let Some((k, _)) = line.split_once(':')
                && k.trim().eq_ignore_ascii_case(&target_key)
            {
                if !replaced {
                    out_lines.push(new_line.clone());
                    replaced = true;
                }
                continue;
            }
            out_lines.push((*line).to_string());
        }
        if !replaced {
            out_lines.push(new_line);
        }
        for line in &lines[close_pos..] {
            out_lines.push((*line).to_string());
        }

        let mut joined = out_lines.join("\n");
        if had_trailing_newline || !joined.ends_with('\n') {
            joined.push('\n');
        }
        return joined;
    }

    let trimmed = normalized.trim_start_matches('\n');
    if trimmed.is_empty() {
        format!("---\n{key}: {value}\n---\n")
    } else {
        format!("---\n{key}: {value}\n---\n\n{trimmed}")
    }
}

/// Default time used when a timestamp string only provides a `YYYY-MM-DD` date.
pub fn end_of_day_time() -> NaiveTime {
    NaiveTime::from_hms_opt(23, 59, 59).expect("valid end-of-day time")
}

/// Parses a leading `YYYY-MM-DD` date and optional `HH:MM[:SS]` time from strings
/// like `"2026-12-17"`, `"2026-12-17 14:00"`, or `"2026-12-17T14:00"`.
/// Date-only values default to `default_time`.
fn parse_datetime_with_default_time(value: &str, default_time: NaiveTime) -> Option<NaiveDateTime> {
    let trimmed = value.trim();
    let date_part = trimmed.get(..10)?;
    let date = NaiveDate::parse_from_str(date_part, "%Y-%m-%d").ok()?;

    let rest = trimmed.get(10..).unwrap_or("").trim_start();
    let rest = rest.strip_prefix(['T', 't']).unwrap_or(rest).trim_start();
    let time_token = rest.split_whitespace().next().unwrap_or("");
    let time = NaiveTime::parse_from_str(time_token, "%H:%M:%S")
        .or_else(|_| NaiveTime::parse_from_str(time_token, "%H:%M"))
        .unwrap_or(default_time);

    Some(date.and_time(time))
}

/// Parses a leading `YYYY-MM-DD` date and optional `HH:MM[:SS]` time from strings
/// like `"2026-12-17"`, `"2026-12-17 14:00"`, or `"2026-12-17T14:00"`.
/// Date-only values default to `23:59:59`.
pub fn parse_datetime_prefix(value: &str) -> Option<NaiveDateTime> {
    parse_datetime_with_default_time(value, end_of_day_time())
}

/// Parses a leading `YYYY-MM-DD` date prefix from strings like `"2026-12-17"` or `"2026-12-17 14:00"`.
pub fn parse_date_prefix(value: &str) -> Option<NaiveDate> {
    parse_datetime_prefix(value).map(|dt| dt.date())
}

/// Returns the effective timestamp used to sort an Event relative to `today`.
pub fn effective_event_datetime(event: &EventItem, today: NaiveDate) -> Option<NaiveDateTime> {
    let start = parse_datetime_prefix(&event.start);
    let end = parse_datetime_prefix(&event.end);
    match (start, end) {
        (Some(s), Some(e)) if s.date() < today && today <= e.date() => {
            Some(today.and_time(NaiveTime::MIN))
        }
        (Some(s), _) => Some(s),
        (None, Some(e)) => Some(e),
        (None, None) => None,
    }
}

/// Compares two optional timestamps and names relative to `today`:
/// 1. `None` (undated) first
/// 2. `>= today` ascending (closest upcoming/today first)
/// 3. `< today` descending (most recent past first)
///
/// Ties break case-insensitively by `name`.
pub fn cmp_by_date_to_today(
    a_dt: Option<NaiveDateTime>,
    a_name: &str,
    b_dt: Option<NaiveDateTime>,
    b_name: &str,
    today: NaiveDate,
) -> Ordering {
    let rank = |dt: Option<NaiveDateTime>| -> u8 {
        match dt {
            None => 0,
            Some(d) if d.date() >= today => 1,
            Some(_) => 2,
        }
    };

    let ra = rank(a_dt);
    let rb = rank(b_dt);
    let primary = ra.cmp(&rb).then_with(|| match ra {
        1 => a_dt.cmp(&b_dt),
        2 => b_dt.cmp(&a_dt),
        _ => Ordering::Equal,
    });

    primary.then_with(|| a_name.to_lowercase().cmp(&b_name.to_lowercase()))
}

/// Sorts events, projects, and nested tasks/subtasks relative to `today`,
/// placing completed (`done: true`) items after active items within each level.
/// Active events/tasks missing `start`/`due` sort first alphabetically; projects
/// sort alphabetically by `name` within active/completed groups.
pub fn sort_store_data(data: &mut StoreData, today: NaiveDate) {
    sort_events_slice(&mut data.events, today);
    sort_projects_recursive(&mut data.projects, today);
}

fn sort_events_slice(events: &mut [EventItem], today: NaiveDate) {
    events.sort_by(|a, b| {
        let a_dt = if parse_date_prefix(&a.start).is_none() {
            None
        } else {
            effective_event_datetime(a, today)
        };
        let b_dt = if parse_date_prefix(&b.start).is_none() {
            None
        } else {
            effective_event_datetime(b, today)
        };
        a.done
            .cmp(&b.done)
            .then_with(|| cmp_by_date_to_today(a_dt, &a.name, b_dt, &b.name, today))
    });
    for event in events.iter_mut() {
        sort_tasks_recursive(&mut event.tasks, today);
    }
}

fn sort_projects_recursive(projects: &mut [ProjectItem], today: NaiveDate) {
    projects.sort_by(|a, b| {
        a.done
            .cmp(&b.done)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    for project in projects.iter_mut() {
        sort_projects_recursive(&mut project.projects, today);
        sort_events_slice(&mut project.events, today);
        sort_tasks_recursive(&mut project.tasks, today);
    }
}

fn sort_tasks_recursive(tasks: &mut [TaskItem], today: NaiveDate) {
    for task in tasks.iter_mut() {
        sort_tasks_recursive(&mut task.subtasks, today);
    }
    tasks.sort_by(|a, b| {
        a.done.cmp(&b.done).then_with(|| {
            cmp_by_date_to_today(
                parse_datetime_prefix(&a.due),
                &a.name,
                parse_datetime_prefix(&b.due),
                &b.name,
                today,
            )
        })
    });
}

/// Returns the timestamp used to evaluate/sort an Event's overdue deadline (`end`, else `start`).
pub fn overdue_event_datetime(event: &EventItem) -> Option<NaiveDateTime> {
    parse_datetime_prefix(&event.end).or_else(|| parse_datetime_prefix(&event.start))
}

/// Compares overdue items by deadline descending (most recently overdue first),
/// breaking ties case-insensitively by `name`.
pub fn cmp_overdue_items(
    a_dt: Option<NaiveDateTime>,
    a_name: &str,
    b_dt: Option<NaiveDateTime>,
    b_name: &str,
) -> Ordering {
    match (a_dt, b_dt) {
        (Some(a), Some(b)) => b.cmp(&a),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
    .then_with(|| a_name.to_lowercase().cmp(&b_name.to_lowercase()))
}

/// Returns true when an undone Event is currently in progress (`start <= now <= end`).
/// Date-only `start` defaults to `00:00:00`; date-only `end` defaults to `23:59:59`.
pub fn event_is_ongoing(event: &EventItem, now: NaiveDateTime) -> bool {
    if event.done {
        return false;
    }
    let Some(start) = parse_datetime_with_default_time(&event.start, NaiveTime::MIN) else {
        return false;
    };
    let Some(end) = parse_datetime_prefix(&event.end) else {
        return false;
    };
    start <= now && now <= end
}

/// Returns true when a Task is marked `ongoing: true` and not `done`.
pub fn task_is_ongoing(task: &TaskItem) -> bool {
    !task.done && task.ongoing
}

/// Returns true when a Task's `due` date matches `today`.
pub fn task_is_due_today(task: &TaskItem, today: NaiveDate) -> bool {
    parse_date_prefix(&task.due) == Some(today)
}

/// Returns true when an undone Task's `due` datetime is strictly before `now`
/// (date-only values default to `23:59:59`).
pub fn task_is_overdue(task: &TaskItem, now: NaiveDateTime) -> bool {
    !task.done && parse_datetime_prefix(&task.due).is_some_and(|dt| dt < now)
}

/// Returns true when an undone Event has ended (or started, if `end` is absent) strictly before `now`
/// (date-only values default to `23:59:59`).
pub fn event_is_overdue(event: &EventItem, now: NaiveDateTime) -> bool {
    if event.done {
        return false;
    }
    overdue_event_datetime(event).is_some_and(|dt| dt < now)
}

/// Returns true when an undone Task has a missing or unparseable `due` date.
pub fn task_missing_due(task: &TaskItem) -> bool {
    !task.done && parse_date_prefix(&task.due).is_none()
}

/// Returns true when an undone Event has a missing or unparseable `start` date.
pub fn event_missing_start(event: &EventItem) -> bool {
    !event.done && parse_date_prefix(&event.start).is_none()
}

/// Returns true when an Event occurs on or spans `today`.
pub fn event_is_today(event: &EventItem, today: NaiveDate) -> bool {
    let start = parse_date_prefix(&event.start);
    let end = parse_date_prefix(&event.end);
    match (start, end) {
        (Some(s), Some(e)) => s <= today && today <= e,
        (Some(s), None) => s == today,
        (None, Some(e)) => e == today,
        (None, None) => false,
    }
}

pub fn event_template(name: &str) -> String {
    format!(
        "---\nname: {name}\nstart:\nend:\nestimated:\n---\n\n## Related Docs / Notes\n- \n"
    )
}

pub fn project_template(name: &str) -> String {
    format!("---\nname: {name}\n---\n\n## Docs\n- \n")
}

pub fn task_template_with_due(name: &str, due: Option<&str>) -> String {
    let due_line = match due.map(str::trim).filter(|s| !s.is_empty()) {
        Some(d) => format!("due: {d}"),
        None => "due:".to_string(),
    };
    format!("---\nname: {name}\n{due_line}\nremaining:\nestimated:\n---\n\n## Docs\n- \n")
}

pub fn slugify(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "untitled".to_string()
    } else {
        slug
    }
}

#[cfg(test)]
mod tests {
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
                "copitask_test_{prefix}_{}_{}",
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

    #[test]
    fn frontmatter_roundtrip_and_body() {
        let raw = "---\r\nname: \"Design Sync\"\r\nstart: 2026-12-17 14:00\r\nend: 2026-12-17 15:30\r\n---\r\n\r\n## Notes\r\n- Item\r\n";
        let (fields, body) = parse_frontmatter(raw);
        assert_eq!(field_or(&fields, "name", ""), "Design Sync");
        assert_eq!(field_or(&fields, "start", ""), "2026-12-17 14:00");
        assert_eq!(body, "## Notes\n- Item");
    }

    #[test]
    fn create_nested_subtasks_and_delete() {
        let tmp = TempDir::new("storage");
        let storage = Storage::new(tmp.path.clone());

        let proj = storage.create_project("Backend").unwrap();
        let EntityRef::Project { path: proj_path } = proj else {
            panic!("expected project");
        };

        let owner = TaskOwner::Project(proj_path.clone());
        let task = storage
            .create_task(&owner, &[], "Design API Schema")
            .unwrap();
        let EntityRef::Task { path: task_path, .. } = &task else {
            panic!("expected task");
        };

        let sub = storage
            .create_task(&owner, task_path, "Write OpenAPI Spec")
            .unwrap();

        let data = storage.load_all().unwrap();
        assert_eq!(data.projects.len(), 1);
        assert_eq!(data.projects[0].tasks.len(), 1);
        assert_eq!(data.projects[0].tasks[0].name, "Design API Schema");
        assert_eq!(data.projects[0].tasks[0].subtasks.len(), 1);
        assert_eq!(
            data.projects[0].tasks[0].subtasks[0].name,
            "Write OpenAPI Spec"
        );

        storage.delete_entity(&sub).unwrap();
        let after_sub_del = storage.load_all().unwrap();
        assert!(after_sub_del.projects[0].tasks[0].subtasks.is_empty());

        storage
            .delete_entity(&EntityRef::Project { path: proj_path })
            .unwrap();
        let after_proj_del = storage.load_all().unwrap();
        assert!(after_proj_del.projects.is_empty());
    }

    #[test]
    fn todays_date_matching() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let event = EventItem {
            slug: "conf".into(),
            name: "Conf".into(),
            start: "2026-12-16 09:00".into(),
            end: "2026-12-18 17:00".into(),
            estimated: "16h".into(),
            done: false,
            file_path: PathBuf::new(),
            tasks: Vec::new(),
        };
        assert!(event_is_today(&event, today));

        let task = TaskItem {
            slug: "t".into(),
            name: "T".into(),
            due: "2026-12-17".into(),
            remaining: "1h".into(),
            estimated: "2h".into(),
            done: false,
            ongoing: false,
            file_path: PathBuf::new(),
            subtasks: Vec::new(),
        };
        assert!(task_is_due_today(&task, today));
    }

    #[test]
    fn sorts_events_and_tasks_by_date_time_relative_to_today() {
        let tmp = TempDir::new("sorting");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        let write_event = |slug: &str, name: &str, start: &str, end: &str| {
            let content = format!(
                "---\nname: {name}\nstart: {start}\nend: {end}\nestimated:\n---\n"
            );
            fs::write(tmp.path.join("events").join(format!("{slug}.md")), content).unwrap();
        };

        storage.ensure_dirs().unwrap();
        write_event("e_undated_b", "Zeta Undated", "", "");
        write_event("e_undated_a", "Alpha Undated", "", "");
        write_event("e_end_only", "End Only No Start", "", "2026-12-20 12:00");
        write_event("e_old", "Old Retro", "2026-12-10 10:00", "2026-12-10 11:00");
        write_event("e_yesterday_am", "Yesterday AM", "2026-12-16 09:00", "2026-12-16 10:00");
        write_event("e_yesterday_pm", "Yesterday PM", "2026-12-16 16:00", "2026-12-16 17:00");
        write_event("e_future", "Future Launch", "2026-12-20 09:00", "2026-12-20 10:00");
        write_event("e_today_pm", "Design Sync", "2026-12-17 14:00", "2026-12-17 15:00");
        write_event("e_today_am", "Standup", "2026-12-17 09:30", "2026-12-17 10:00");
        write_event("e_multiday", "Summit", "2026-12-16 09:00", "2026-12-18 17:00");

        let proj = storage.create_project("Backend").unwrap();
        let EntityRef::Project { path: proj_path } = proj else {
            panic!("expected project");
        };

        let owner = TaskOwner::Project(proj_path);
        let make_task = |parent: &[String], name: &str, due: &str| {
            let EntityRef::Task { path, .. } = storage.create_task(&owner, parent, name).unwrap() else {
                panic!("expected task");
            };
            let list_dir = storage.task_list_dir(&owner, parent);
            let leaf = path.last().unwrap();
            let file_path = if list_dir.join(leaf).join("_task.md").is_file() {
                list_dir.join(leaf).join("_task.md")
            } else {
                list_dir.join(format!("{leaf}.md"))
            };
            storage
                .save_markdown(
                    &file_path,
                    &format!("---\nname: {name}\ndue: {due}\nremaining:\nestimated:\n---\n"),
                )
                .unwrap();
            path
        };

        make_task(&[], "Undated Task", "");
        make_task(&[], "Past Older", "2026-12-14");
        make_task(&[], "Past Recent", "2026-12-16");
        make_task(&[], "Future Task", "2026-12-19 08:00");
        let parent_path = make_task(&[], "Today Parent", "2026-12-17 11:00");
        make_task(&[], "Today Midnight", "2026-12-17");

        make_task(&parent_path, "Sub Undated", "");
        make_task(&parent_path, "Sub Past", "2026-12-15");
        make_task(&parent_path, "Sub Future", "2026-12-18");
        make_task(&parent_path, "Sub Today", "2026-12-17");

        let data = storage.load_all_with_date(today).unwrap();

        let event_names: Vec<&str> = data.events.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            event_names,
            vec![
                "Alpha Undated",
                "End Only No Start",
                "Zeta Undated",
                "Summit",
                "Standup",
                "Design Sync",
                "Future Launch",
                "Yesterday PM",
                "Yesterday AM",
                "Old Retro",
            ]
        );

        let task_names: Vec<&str> = data.projects[0]
            .tasks
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(
            task_names,
            vec![
                "Undated Task",
                "Today Parent",
                "Today Midnight",
                "Future Task",
                "Past Recent",
                "Past Older",
            ]
        );

        let parent_task = data.projects[0]
            .tasks
            .iter()
            .find(|t| t.name == "Today Parent")
            .unwrap();
        let sub_names: Vec<&str> = parent_task.subtasks.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            sub_names,
            vec!["Sub Undated", "Sub Today", "Sub Future", "Sub Past"]
        );
    }

    #[test]
    fn sorts_projects_alphabetically_ignoring_undated_tasks() {
        let tmp = TempDir::new("alpha_projects");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        let make_proj = |name: &str| {
            let EntityRef::Project { path } = storage.create_project(name).unwrap() else {
                panic!("expected project");
            };
            path
        };

        let zeta_u = make_proj("Zeta Undated");
        let alpha_dated = make_proj("Alpha Dated");
        let beta_u = make_proj("Beta Undated");
        let archived = make_proj("Archived Undated");

        storage
            .create_task(&TaskOwner::Project(zeta_u), &[], "No Due")
            .unwrap();
        storage
            .create_task(&TaskOwner::Project(beta_u), &[], "Also No Due")
            .unwrap();
        let alpha_owner = TaskOwner::Project(alpha_dated.clone());
        let EntityRef::Task { path: a_t, .. } =
            storage.create_task(&alpha_owner, &[], "Dated Only").unwrap()
        else {
            panic!("expected task");
        };
        storage
            .save_markdown(
                &storage
                    .project_dir(&alpha_dated)
                    .join("tasks")
                    .join(format!("{}.md", a_t[0])),
                "---\nname: Dated Only\ndue: 2026-12-18\n---\n",
            )
            .unwrap();
        storage
            .set_markdown_done(
                &storage.project_dir(&archived).join("_project.md"),
                true,
            )
            .unwrap();
        storage
            .create_task(&TaskOwner::Project(archived), &[], "Old No Due")
            .unwrap();

        let data = storage.load_all_with_date(today).unwrap();
        let project_names: Vec<&str> = data.projects.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            project_names,
            vec![
                "Alpha Dated",
                "Beta Undated",
                "Zeta Undated",
                "Archived Undated",
            ]
        );
    }

    #[test]
    fn parse_datetime_prefix_handles_formats_and_utf8() {
        assert_eq!(
            parse_datetime_prefix("2026-12-17 14:05"),
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 17)
                    .unwrap()
                    .and_hms_opt(14, 5, 0)
                    .unwrap()
            )
        );
        assert_eq!(
            parse_datetime_prefix("2026-12-17T09:30"),
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 17)
                    .unwrap()
                    .and_hms_opt(9, 30, 0)
                    .unwrap()
            )
        );
        assert_eq!(
            parse_datetime_prefix("2026-12-17"),
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 17)
                    .unwrap()
                    .and_hms_opt(23, 59, 59)
                    .unwrap()
            )
        );
        assert_eq!(parse_datetime_prefix("äöü"), None);
    }

    #[test]
    fn create_tasks_and_subtasks_under_event_promotes_and_deletes() {
        let tmp = TempDir::new("event_tasks");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        let EntityRef::Event {
            project_path: ev_proj,
            slug: ev_slug,
        } = storage.create_event("Summit").unwrap()
        else {
            panic!("expected event");
        };
        assert!(tmp.path.join("events").join("summit.md").is_file());

        let owner = TaskOwner::Event {
            project_path: ev_proj.clone(),
            slug: ev_slug.clone(),
        };
        let task = storage.create_task(&owner, &[], "Book Venue").unwrap();
        let EntityRef::Task { path: task_path, .. } = &task else {
            panic!("expected task");
        };

        // Flat event promoted to directory layout
        assert!(!tmp.path.join("events").join("summit.md").exists());
        assert!(
            tmp.path
                .join("events")
                .join("summit")
                .join("_event.md")
                .is_file()
        );

        let sub = storage
            .create_task(&owner, task_path, "Confirm AV")
            .unwrap();

        let data = storage.load_all_with_date(today).unwrap();
        assert_eq!(data.events.len(), 1);
        assert_eq!(data.events[0].tasks.len(), 1);
        assert_eq!(data.events[0].tasks[0].name, "Book Venue");
        assert_eq!(data.events[0].tasks[0].subtasks.len(), 1);
        assert_eq!(data.events[0].tasks[0].subtasks[0].name, "Confirm AV");

        storage.delete_entity(&sub).unwrap();
        let after_sub_del = storage.load_all_with_date(today).unwrap();
        assert!(after_sub_del.events[0].tasks[0].subtasks.is_empty());

        storage
            .delete_entity(&EntityRef::Event {
                project_path: ev_proj,
                slug: ev_slug,
            })
            .unwrap();
        let after_ev_del = storage.load_all_with_date(today).unwrap();
        assert!(after_ev_del.events.is_empty());
        assert!(!tmp.path.join("events").join("summit").exists());
    }

    #[test]
    fn set_frontmatter_done_and_sort_completed_last() {
        let tmp = TempDir::new("done_storage");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        let inserted = set_frontmatter_field(
            "---\nname: Alpha\ndue: 2026-12-17\n---\n\n## Docs\n- Note\n",
            "done",
            "true",
        );
        assert_eq!(
            inserted,
            "---\nname: Alpha\ndue: 2026-12-17\ndone: true\n---\n\n## Docs\n- Note\n"
        );
        let toggled_back = set_frontmatter_field(&inserted, "done", "false");
        assert_eq!(
            toggled_back,
            "---\nname: Alpha\ndue: 2026-12-17\ndone: false\n---\n\n## Docs\n- Note\n"
        );

        storage.create_project("Beta").unwrap();
        storage.create_project("Alpha").unwrap();
        storage
            .set_markdown_done(&tmp.path.join("projects").join("alpha").join("_project.md"), true)
            .unwrap();

        let owner = TaskOwner::Project(vec!["beta".to_string()]);
        storage.create_task(&owner, &[], "Active Task").unwrap();
        storage.create_task(&owner, &[], "Done Task").unwrap();
        storage
            .set_markdown_done(
                &tmp.path
                    .join("projects")
                    .join("beta")
                    .join("tasks")
                    .join("done-task.md"),
                true,
            )
            .unwrap();

        let data = storage.load_all_with_date(today).unwrap();
        let proj_names: Vec<(&str, bool)> = data
            .projects
            .iter()
            .map(|p| (p.name.as_str(), p.done))
            .collect();
        assert_eq!(proj_names, vec![("Beta", false), ("Alpha", true)]);

        let task_names: Vec<(&str, bool)> = data.projects[0]
            .tasks
            .iter()
            .map(|t| (t.name.as_str(), t.done))
            .collect();
        assert_eq!(
            task_names,
            vec![("Active Task", false), ("Done Task", true)]
        );
    }

    #[test]
    fn task_is_overdue_checks_date_and_done_status() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 17)
            .unwrap()
            .and_hms_opt(15, 0, 0)
            .unwrap();
        let make = |due: &str, done: bool| TaskItem {
            slug: "t".into(),
            name: "T".into(),
            due: due.into(),
            remaining: String::new(),
            estimated: String::new(),
            done,
            ongoing: false,
            file_path: PathBuf::new(),
            subtasks: Vec::new(),
        };

        assert!(task_is_overdue(&make("2026-12-16", false), now));
        assert!(task_is_overdue(&make("2026-12-16 23:59", false), now));
        assert!(task_is_overdue(&make("2026-12-17 14:59", false), now));
        assert!(!task_is_overdue(&make("2026-12-17 15:00", false), now));
        assert!(!task_is_overdue(&make("2026-12-17 16:00", false), now));
        assert!(!task_is_overdue(&make("2026-12-16", true), now));
        assert!(!task_is_overdue(&make("2026-12-17", false), now));
        assert!(!task_is_overdue(&make("2026-12-18", false), now));
        assert!(!task_is_overdue(&make("", false), now));
    }

    #[test]
    fn event_is_overdue_checks_dates_and_done_status() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 17)
            .unwrap()
            .and_hms_opt(15, 0, 0)
            .unwrap();
        let make = |start: &str, end: &str, done: bool| EventItem {
            slug: "e".into(),
            name: "E".into(),
            start: start.into(),
            end: end.into(),
            estimated: String::new(),
            done,
            file_path: PathBuf::new(),
            tasks: Vec::new(),
        };

        assert!(event_is_overdue(&make("2026-12-16 09:00", "", false), now));
        assert!(event_is_overdue(
            &make("2026-12-17 10:00", "2026-12-17 11:00", false),
            now
        ));
        assert!(event_is_overdue(&make("2026-12-17 14:00", "", false), now));
        assert!(event_is_overdue(
            &make("2026-12-10", "2026-12-16", false),
            now
        ));
        assert!(event_is_overdue(&make("", "2026-12-15", false), now));
        assert!(!event_is_overdue(
            &make("2026-12-17 14:00", "2026-12-17 16:00", false),
            now
        ));
        assert!(!event_is_overdue(
            &make("2026-12-15", "2026-12-17", false),
            now
        ));
        assert!(!event_is_overdue(
            &make("2026-12-15", "2026-12-16", true),
            now
        ));
        assert!(!event_is_overdue(&make("2026-12-17", "", false), now));
        assert!(!event_is_overdue(&make("", "", false), now));
    }

    #[test]
    fn create_load_sort_and_delete_nested_projects() {
        let tmp = TempDir::new("nested_projects");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        let EntityRef::Project { path: parent } = storage.create_project("Parent").unwrap() else {
            panic!("expected project");
        };
        let EntityRef::Project { path: child_b } =
            storage.create_project_in(&parent, "Zeta Sub").unwrap()
        else {
            panic!("expected sub-project");
        };
        let EntityRef::Project { path: child_a } =
            storage.create_project_in(&parent, "Alpha Sub").unwrap()
        else {
            panic!("expected sub-project");
        };
        let EntityRef::Project { path: grandchild } =
            storage.create_project_in(&child_a, "Deep Leaf").unwrap()
        else {
            panic!("expected grandchild project");
        };

        assert_eq!(grandchild, vec!["parent", "alpha-sub", "deep-leaf"]);
        assert!(
            tmp.path
                .join("projects/parent/projects/alpha-sub/projects/deep-leaf/_project.md")
                .is_file()
        );

        let deep_owner = TaskOwner::Project(grandchild.clone());
        storage
            .create_task(&deep_owner, &[], "Deep Task")
            .unwrap();

        let data = storage.load_all_with_date(today).unwrap();
        assert_eq!(data.projects.len(), 1);
        let sub_names: Vec<&str> = data.projects[0]
            .projects
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(sub_names, vec!["Alpha Sub", "Zeta Sub"]);
        assert_eq!(data.projects[0].projects[0].projects[0].name, "Deep Leaf");
        assert_eq!(
            data.projects[0].projects[0].projects[0].tasks[0].name,
            "Deep Task"
        );

        // Deleting one nested sub-project leaves sibling and parent intact
        storage
            .delete_entity(&EntityRef::Project { path: child_b })
            .unwrap();
        let after_child_del = storage.load_all_with_date(today).unwrap();
        assert_eq!(after_child_del.projects[0].projects.len(), 1);

        // Deleting parent removes entire nested subtree
        storage
            .delete_entity(&EntityRef::Project { path: parent })
            .unwrap();
        let after_parent_del = storage.load_all_with_date(today).unwrap();
        assert!(after_parent_del.projects.is_empty());
    }

    #[test]
    fn rejects_duplicate_siblings_per_entity_type_without_side_effects() {
        let tmp = TempDir::new("reject_dup_siblings");
        let storage = Storage::new(tmp.path.clone());

        // Duplicate events (case/punctuation slug collision)
        storage.create_event("Standup").unwrap();
        assert!(storage.create_event("standup").is_err());
        assert!(storage.create_event("Standup!").is_err());
        assert!(!tmp.path.join("events").join("standup-2.md").exists());

        // Duplicate projects at root and nested level
        let EntityRef::Project { path: work } = storage.create_project("Work").unwrap() else {
            panic!("expected project");
        };
        assert!(storage.create_project("work").is_err());
        assert!(!tmp.path.join("projects").join("work-2").exists());
        storage.create_project_in(&work, "API").unwrap();
        assert!(storage.create_project_in(&work, "api").is_err());
        // Same project name under a different parent is allowed
        storage.create_project("API").unwrap();

        // Option A: direct task and sub-project under the same project may share a name
        let owner = TaskOwner::Project(work.clone());
        storage.create_task(&owner, &[], "API").unwrap();
        // Duplicate task under the same parent is rejected without `-2` file
        assert!(storage.create_task(&owner, &[], "api!").is_err());
        assert!(
            !tmp.path
                .join("projects")
                .join("work")
                .join("tasks")
                .join("api-2.md")
                .exists()
        );

        // Duplicate task under a flat event is rejected without promoting the event
        storage.create_event("Launch").unwrap();
        let ev_owner = TaskOwner::Event {
            project_path: Vec::new(),
            slug: "launch".to_string(),
        };
        storage.create_task(&ev_owner, &[], "Checklist").unwrap();
        assert!(storage.create_task(&ev_owner, &[], "checklist").is_err());
        // Duplicate subtask under a flat task is rejected without promoting the task
        storage
            .create_task(&ev_owner, &["checklist".to_string()], "DNS")
            .unwrap();
        assert!(
            storage
                .create_task(&ev_owner, &["checklist".to_string()], "dns")
                .is_err()
        );
    }

    #[test]
    fn create_load_promote_and_delete_project_nested_events() {
        let tmp = TempDir::new("proj_nested_events_storage");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        let EntityRef::Project { path: work } = storage.create_project("Work").unwrap() else {
            panic!("expected project");
        };
        let EntityRef::Event {
            project_path,
            slug: ev_slug,
        } = storage.create_event_in(&work, "Sprint Review").unwrap()
        else {
            panic!("expected event");
        };
        assert_eq!(project_path, work);
        assert!(
            tmp.path
                .join("projects")
                .join("work")
                .join("events")
                .join("sprint-review.md")
                .is_file()
        );

        // Adding a task promotes the project-nested event from flat `.md` to `<slug>/_event.md`
        let ev_owner = TaskOwner::Event {
            project_path: work.clone(),
            slug: ev_slug.clone(),
        };
        storage.create_task(&ev_owner, &[], "Slides").unwrap();
        assert!(
            tmp.path
                .join("projects")
                .join("work")
                .join("events")
                .join("sprint-review")
                .join("_event.md")
                .is_file()
        );

        // Same event name at root `events/` is allowed (different level)
        storage.create_event("Sprint Review").unwrap();
        // Duplicate inside the same project is rejected
        assert!(storage.create_event_in(&work, "sprint review").is_err());

        let data = storage.load_all_with_date(today).unwrap();
        assert_eq!(data.events.len(), 1);
        assert_eq!(data.projects[0].events.len(), 1);
        assert_eq!(data.projects[0].events[0].tasks[0].name, "Slides");

        storage
            .delete_entity(&EntityRef::Event {
                project_path: work,
                slug: ev_slug,
            })
            .unwrap();
        let after = storage.load_all_with_date(today).unwrap();
        assert!(after.projects[0].events.is_empty());
        assert_eq!(after.events.len(), 1);
    }
}
