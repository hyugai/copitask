use std::path::PathBuf;

/// Top-level sections in the left hierarchy pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SectionKind {
    Todays,
    Ongoing,
    Overdue,
    Events,
    Projects,
}

impl SectionKind {
    pub fn label(self) -> &'static str {
        match self {
            SectionKind::Todays => "Today",
            SectionKind::Ongoing => "Ongoing",
            SectionKind::Overdue => "Overdue",
            SectionKind::Events => "events",
            SectionKind::Projects => "projects",
        }
    }
}

/// Parent container that owns top-level tasks.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TaskOwner {
    Event {
        project_path: Vec<String>,
        slug: String,
    },
    Project(Vec<String>),
}

/// Canonical identifier of a persisted entity on disk.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum EntityRef {
    Event {
        project_path: Vec<String>,
        slug: String,
    },
    Project {
        path: Vec<String>,
    },
    Task {
        owner: TaskOwner,
        path: Vec<String>,
    },
}

/// Unique identifier for a row in the flattened hierarchy tree.
///
/// Items under `Today`, `Ongoing`, `Overdue`, or root-level missing-date symlink rows mirror
/// an underlying `Event` or `Task`, so `InTodays` / `InOngoing` / `InOverdue` / `InMissingDate`
/// keep their tree cursor state distinct from the canonical row while still
/// resolving to the same underlying `EntityRef`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TreeNodeId {
    Section(SectionKind),
    InTodays(EntityRef),
    InOngoing(EntityRef),
    InOverdue(EntityRef),
    InMissingDate(EntityRef),
    Entity(EntityRef),
}

impl TreeNodeId {
    /// Returns the underlying persisted entity reference, if this row is not a section header.
    pub fn entity_ref(&self) -> Option<&EntityRef> {
        match self {
            TreeNodeId::Section(_) => None,
            TreeNodeId::InTodays(entity)
            | TreeNodeId::InOngoing(entity)
            | TreeNodeId::InOverdue(entity)
            | TreeNodeId::InMissingDate(entity)
            | TreeNodeId::Entity(entity) => Some(entity),
        }
    }
}

/// A single visible row rendered in the left Hierarchy pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeRow {
    pub id: TreeNodeId,
    pub name: String,
    pub depth: usize,
    pub has_children: bool,
    pub expanded: bool,
    pub done: bool,
    pub ongoing: bool,
    pub overdue: bool,
}

/// Parsed metadata, raw Markdown content, and recursive tasks for an Event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventItem {
    pub slug: String,
    pub name: String,
    pub start: String,
    pub end: String,
    pub estimated: String,
    pub done: bool,
    pub file_path: PathBuf,
    pub tasks: Vec<TaskItem>,
}

/// Parsed metadata and recursive subtasks for a Task or Subtask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskItem {
    pub slug: String,
    pub name: String,
    pub due: String,
    pub remaining: String,
    pub estimated: String,
    pub done: bool,
    pub ongoing: bool,
    pub file_path: PathBuf,
    pub subtasks: Vec<TaskItem>,
}

/// Parsed metadata, nested sub-projects, nested events, and top-level tasks for a Project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectItem {
    pub slug: String,
    pub name: String,
    pub done: bool,
    pub file_path: PathBuf,
    pub projects: Vec<ProjectItem>,
    pub events: Vec<EventItem>,
    pub tasks: Vec<TaskItem>,
}

/// All loaded copitask data.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StoreData {
    pub events: Vec<EventItem>,
    pub projects: Vec<ProjectItem>,
}
