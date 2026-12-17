# copitask Implementation Plan

> Derived from [plan.md](./plan.md) with the finalized Ratatui TUI layout and names-only Hierarchy panel.

## 1. Overview & Core Requirements

**copitask** is a Vim-style Terminal UI (TUI) built in Rust with **Ratatui**. It manages hierarchical events, projects, and nested tasks/subtasks, pairing a clean tree browser on the left with a live Markdown metadata panel on the right and a `/command` CRUD prompt at the bottom.

### Key Design Decisions
- **Names-only Hierarchy (Left Pane)**: Displays only section headers (`todays`, `events`, `projects`) and entity names with fold indicators (`▾`/`▸`) and indentation—no inline dates, durations, counts, or parent tags.
- **Date/Time-to-Today Sorting**:
  - `events`, `tasks`, and `subtasks` are sorted by date/time relative to `today`: today & upcoming (`>= today`) first chronologically ascending, then past/overdue (`< today`) most-recent first (descending), then undated items last, with case-insensitive `name` tie-breaking. `projects` remain sorted alphabetically by `name`.
  - `todays` interleaves today's events and tasks chronologically by time of day (with case-insensitive `name` tie-breaking).
- **Markdown Metadata (Right Pane, On-Demand via `/details` and `/edit`)**: All entity metadata (`name`, `start`–`end`, `due date`, `estimated remaining time`, `estimated time to complete`, `docs` / `related docs/notes`) lives in an editable Markdown file. The right-sided panel starts hidden (`Hierarchy` at 100% width) and opens in a 40%/60% split when `/details` or `/edit` is run.
- **Vim-Style Modal Flow**:
  - **Normal mode**: Browse the left hierarchy (`j`/`k` movement, `h`/`l` fold/unfold) with the right panel hidden (`PanelMode::Hidden`).
  - **Details mode**: Triggered by `/details`—opens the right-sided panel in read-only mode (40%/60% split) and moves focus to the right panel for scrolling (`j`/`k`, `Ctrl+d`/`Ctrl+u`, `gg`/`G`); `Esc` or `q` closes the panel back to `Normal`.
  - **Command mode**: Bottom input box triggered with `/` (from `Normal` or `Details`) to execute CRUD `/command`s.
  - **Edit mode (In-Pane Vim Editor)**: Triggered by `/edit` to open/focus the right-sided panel in Vim modal sub-modes (`VimNormal`, `VimInsert`, `VimCommand`). Exiting (`:q`, `:q!`, `:wq`) returns to focused `Details` read-only mode.

---

## 2. Tech Stack & Crates

| Concern | Crate / Tool | Purpose |
| :--- | :--- | :--- |
| TUI framework | `ratatui` | Layout splitting, widgets, borders, styling |
| Terminal backend | `crossterm` | Raw mode, alternate screen, keyboard events |
| In-pane Vim editor | Built-in `MarkdownEditor` | Multi-line Vim modal buffer (`Normal` / `Insert` / `:ex`) inside the right panel for `/edit` |
| Markdown rendering | Built-in styled parser | Styled read-only rendering (`#`, `##`, bullets, `` `code` ``, `**bold**`) in `/details` mode |
| Metadata parsing | Built-in YAML frontmatter parser | Syncing frontmatter fields (`name`, `due`, `start`, `end`, `remaining`, `estimated`) |
| Date/time handling | `chrono` | Computing `todays` membership and sorting events/tasks by date/time relative to `today` |
| Error handling | `anyhow` | Ergonomic filesystem and CLI error propagation |

---

## 3. UI Layout & Visual Architecture

### Screen Wireframe

**Default (`Normal`, Right Panel Hidden — 100% Hierarchy):**
```text
+--- Hierarchy (Normal) ---------------------------------------------------------------+
| ▼ todays                                                                             |
|     Standup                                                                          |
|     Design API Schema                                                                |
| ▼ events                                                                             |
|     Standup                                                                          |
|     Design Sync                                                                      |
| ▼ projects                                                                           |
|   ▼ Backend                                                                          |
|     ▸ Setup DB                                                                       |
|   > ▾ Design API Schema                                                              |
|         Write OpenAPI spec                                                           |
+--------------------------------------------------------------------------------------+
| NORMAL | projects > Backend > Design API Schema | j/k: move  h/l: fold  /: cmd       |
+--- Command --------------------------------------------------------------------------+
| /_                                                                                   |
+--------------------------------------------------------------------------------------+
```

**Split View (`/details` or `/edit` Open — 40% Hierarchy / 60% Right Panel):**
```text
+--- Hierarchy -------------------------+--- Design API Schema [READ-ONLY] (Active) ---+
| ▼ todays                              | # Design API Schema                          |
|     Standup                           |                                              |
|     Design API Schema                 |   Due:        2026-12-17                     |
|                                       |   Remaining:  2h                             |
| ▼ events                              |   Estimated:  4h                             |
|     Standup                           |                                              |
|     Design Sync                       | ## Docs                                      |
|                                       | - Finalize OAuth2 scopes before kickoff.     |
| ▼ projects                            | - See `auth-flow.md` for sequence notes.     |
|   ▼ Backend                           |                                              |
|     ▸ Setup DB                        |                                              |
|   > ▾ Design API Schema               |                                              |
|         Write OpenAPI spec            |                                              |
|         Validate payloads             |                                              |
|   ▸ Web                               |                                              |
+---------------------------------------+----------------------------------------------+
| DETAILS | projects > Backend > Design API Schema | j/k: scroll  /: cmd  Esc/q: close |
+--- Command --------------------------------------------------------------------------+
| /_                                                                                   |
+--------------------------------------------------------------------------------------+
```

### Ratatui Layout Constraints
1. **Root (`Direction::Vertical`)**
   - `Constraint::Min(0)` → Main workspace (single-pane 100% `Hierarchy` when `PanelMode::Hidden`, 2-pane 40%/60% split when `PanelMode::Details` or `PanelMode::Edit`)
   - `Constraint::Length(1)` → Status bar (mode badge, selected target breadcrumb, key hints / transient feedback)
   - `Constraint::Length(3)` → Bottom Command input box (`Block::bordered().title(" Command ")`)
2. **Main Workspace (`Direction::Horizontal`)**
   - When `PanelMode::Hidden`:
     - `Constraint::Percentage(100)` → **Left Pane (Hierarchy)**
   - When `PanelMode::Details` or `PanelMode::Edit`:
     - `Constraint::Percentage(40)` (min ~34 cols) → **Left Pane (Hierarchy)**
     - `Constraint::Percentage(60)` → **Right Pane (Markdown Metadata)**

### Focus Indicators
- **Normal mode**: Left pane border highlighted (`Color::Cyan`), bottom border `Color::DarkGray` (right pane hidden).
- **Details mode**: Right pane border highlighted (`Color::Cyan`), left & bottom borders `Color::DarkGray`, title shows `[READ-ONLY]`.
- **Command mode**: Bottom input box border highlighted (`Color::Yellow`).
- **Edit mode**: Right pane border highlighted (`Color::Magenta`), title switches from `[READ-ONLY]` to `[VIM NORMAL]`, `[VIM INSERT]`, or `[VIM CMD]`.

---

## 4. Data Model & Markdown Storage

### Entity Hierarchy
- **`todays`**: Virtual aggregated section listing events occurring today and project tasks/subtasks whose `due` date matches today, interleaved chronologically by time of day (with case-insensitive `name` tie-breaking). Selecting an item in `todays` targets the underlying `Event` or `Task` directly.
- **`events`**: Top-level scheduled events, sorted by date/time relative to `today`.
- **`projects`**: Top-level projects (sorted alphabetically by `name`) containing recursive `tasks` (which can nest arbitrarily to form subtasks, sorted at each level by `due` date/time relative to `today`).

### Sorting Rules (Relative to `today`)
- **Date/Time Parsing**:
  - **Events**: Parse `start` (falling back to `end` if `start` is empty or unparseable). Multi-day events spanning `today` (`start <= today <= end`) use `today` at `00:00` as their effective sort timestamp when `start < today`, or `start` when `start == today`.
  - **Tasks & Subtasks**: Parse `due`.
  - **Supported Formats**: `YYYY-MM-DD HH:MM` (or `YYYY-MM-DDTHH:MM`), and date-only `YYYY-MM-DD` (defaulting time to `00:00`).
- **Ordering Buckets**:
  1. **Today & Upcoming (`date >= today`)**: Chronological ascending (closest to `today` first; earlier time first within the same day).
  2. **Past / Overdue (`date < today`)**: Most-recent first (chronological descending, closest to `today` first).
  3. **Undated / Unparseable**: Placed last.
- **Tie-breaker**: Case-insensitive alphabetical order by `name`.
- **`todays` Interleaving**: Events and tasks/subtasks in `todays` are interleaved in a single list sorted by their parsed `today` timestamp (`00:00` for date-only or ongoing multi-day items) ascending, then case-insensitive `name`.

### Markdown File Templates

Each entity's metadata is stored as a Markdown document with YAML frontmatter so structured fields can be parsed without losing freeform Markdown editing.

#### Event `.md`
```markdown
---
name: Design Sync
start: 2026-12-17 14:00
end: 2026-12-17 15:30
estimated: 1.5h
---

## Related Docs / Notes
- Agenda links and meeting notes.
```

#### Task / Subtask `.md`
```markdown
---
name: Design API Schema
due: 2026-12-17
remaining: 2h
estimated: 4h
---

## Docs
- Notes, checklists, and references.
```

#### Project `.md` (Container Metadata)
```markdown
---
name: Backend
---

## Docs
- Project overview and notes.
```

### Suggested On-Disk Layout, Persistence & Global CLI
Install globally in one command via `./install.sh` (which runs `cargo install --path .` to install `copitask` into `~/.cargo/bin/copitask` and symlinks `~/.local/share/copitask` → `./.copitask`; supports `--data-dir <PATH>`, `-V`/`--version`, and `-h`/`--help`).

Data directory resolution order (`resolve_data_dir`):
1. `--data-dir <PATH>` / `--data-dir=<PATH>`
2. `COPITASK_DATA_DIR` environment variable
3. Local `./.copitask/` if it already exists in the current working directory
4. Global `$XDG_DATA_HOME/copitask` (or `~/.local/share/copitask`, which can be symlinked to this repo's `./.copitask/` so global runs stay Git-tracked).

Because this repository is private, `./.copitask/` is **tracked in Git** (not gitignored in `.gitignore`) so tasks and events persist when cloning or syncing across machines:
```text
.copitask/
├── events/
│   ├── standup.md
│   └── design-sync.md
└── projects/
    └── backend/
        ├── _project.md
        └── tasks/
            ├── setup-db.md
            └── design-api-schema/
                ├── _task.md
                └── subtasks/
                    ├── write-openapi-spec.md
                    └── validate-payloads.md
```

---

## 5. Modal State Machine & Keybindings

```rust
pub enum VimMode {
    Normal,
    Insert,
    Command,
}

pub enum PanelMode {
    Hidden,
    Details,
    Edit,
}

pub enum AppMode {
    Normal,
    Details,
    Command,
    Edit { vim_mode: VimMode },
    ConfirmDelete { target: EntityRef, label: String },
}
```

| Mode | Active Widget | Keybindings | Transitions |
| :--- | :--- | :--- | :--- |
| **`Normal`** | Left Hierarchy `List` (100% width) | `j` / `k`: move down/up<br>`h` / `l` or `Enter`: collapse/expand node<br>`gg` / `G`: jump to top/bottom<br>`q`: quit | `/` (or `:`) → `Command` |
| **`Details`** | Right Read-Only Panel (40%/60% split) | `j` / `k`: scroll down/up<br>`Ctrl+d` / `Ctrl+u`: page scroll<br>`gg` / `G`: top/bottom<br>`y`: yank document markdown<br>`Esc` / `q`: close right panel | `Esc` / `q` → `Normal` (`PanelMode::Hidden`)<br>`/` (or `:`) → `Command` |
| **`Command`** | Bottom input box | Type `/command [args]`<br>`Tab`: complete longest match + space<br>`Enter`: complete partial prefix to longest match + space (or run if complete)<br>`Esc`: cancel | `Esc` → previous focus (`Normal` or `Details`)<br>`/details` → `Details`<br>`/edit` → `Edit { vim_mode: VimMode::Normal }`<br>`/del` → `ConfirmDelete` |
| **`Edit (VimNormal)`** | Right `MarkdownEditor` (block cursor) | Motions: `h`/`j`/`k`/`l`, `w`/`b`, `0`/`$`, `gg`/`G`<br>Edits: `x` (delete char), `dd` (delete line), `u` (undo)<br>Yank/Paste: `yy`/`Y` (line), `yw`/`y$`/`y0` (inline), `p`/`P` (linewise below/above, or inline after/before)<br>`Ctrl+S`: quick save | `i`/`a`/`I`/`A`/`o`/`O` → `VimInsert`<br>`:` → `VimCommand` |
| **`Edit (VimInsert)`** | Right `MarkdownEditor` (thin vertical bar cursor) | Type Markdown text, `Enter`, `Tab`, `Backspace`, `Delete`, arrow keys, `Home`/`End`<br>`Ctrl+S`: quick save | `Esc` → `VimNormal` |
| **`Edit (VimCommand)`** | Right editor ex prompt | `:w` save file & refresh tree<br>`:q` exit if clean (warns if dirty)<br>`:q!` discard edits & exit<br>`:wq` save & exit | `Esc` → `VimNormal`<br>`:q` / `:q!` / `:wq` → `Details` (right pane focused in Read-Only) |
| **`ConfirmDelete`** | Bottom input box | `y` / `Enter`: delete entity & children<br>`n` / `Esc`: cancel | Confirm → `Normal` (`PanelMode::Hidden`)<br>Cancel → previous focus |

---

## 6. `/command` CRUD Specification

Commands are entered in the bottom input box in **Command mode**:

| Operation | Command | Target Rules | Behavior |
| :--- | :--- | :--- | :--- |
| **Create** | `/project <names>` | Global | Creates one or more projects under `projects` (comma-separated, e.g. `/project Backend, Web`), expands `projects`, selects the last created project, and keeps focus in `Normal` (`PanelMode::Hidden`). |
| **Create** | `/event <names>` | Global | Creates one or more events under `events` with default template (comma-separated, e.g. `/event Standup, Sync`), expands `events`, selects the last created event, and keeps focus in `Normal` (`PanelMode::Hidden`). |
| **Create** | `/task <names>` | Must have a `Project` or `Task` selected (including tasks viewed via `todays`) | Supports comma-separated names (e.g. `/task Setup DB, Auth API`).<br>If a `Project` is selected → adds sibling top-level tasks under it.<br>If a `Task`/`Subtask` is selected → adds sibling nested subtasks under it.<br>Otherwise → displays `"Select a project or task first"` in the status bar.<br>Selects the last created task and keeps focus in `Normal` (`PanelMode::Hidden`). |
| **Read** | `/details` | Any selected entity (or section) | Opens the right-sided panel (`PanelMode::Details`) in **Read-Only** mode (40%/60% split) and moves focus to the right panel (`AppMode::Details`). |
| **Update** | `/edit` | Any selected entity | Opens/focuses the right-sided panel (`PanelMode::Edit`) and loads the selected entity's `.md` file into the Vim editor in `VimNormal` mode. |
| **Delete** | `/del` | Any selected entity (not root section headers `todays`, `events`, `projects`) | Enters `ConfirmDelete` (`Delete "<name>"? [y/N]`). On confirm, removes the entity (and nested subtasks if any) from disk, closes the right panel if open (`PanelMode::Hidden`), moves selection to the adjacent sibling/parent, and returns to `Normal`. |

> **Note on `todays`**: Editing or deleting an item while selected under `todays` operates on the underlying `Event` or `Task` so there is a single source of truth. Saving an edit that changes `name`, `due`, `start`, or `end` immediately re-sorts the tree and updates `todays` membership.

---

## 7. Suggested Rust Module Structure

```text
src/
├── main.rs          # Terminal setup/teardown (crossterm), main event loop
├── app.rs           # AppState, AppMode, VimMode, MarkdownEditor, tree/todays sorting & selection state
├── model.rs         # Entity structs (Event, Project, Task), EntityRef, TreeNodeId, TreeRow
├── storage.rs       # Load/save Markdown files, frontmatter parsing, date/time sorting & todays filter
├── commands.rs      # /project, /event, /task, /details, /edit, /del parser & executor
└── ui/
    ├── mod.rs       # Root Ratatui layout (workspace, status bar, command box, popup)
    ├── hierarchy.rs # Left pane names-only tree renderer
    ├── markdown.rs  # Right pane /details renderer + /edit Vim modal editor renderer
    └── command.rs   # Bottom input box & command autocomplete overlay
```

---

## 8. Implementation Milestones

1. **Scaffold & Data Layer**: Initialize Cargo project, define `Event`/`Project`/`Task` models, Markdown frontmatter parser/serializer, and disk storage.
2. **Read-Only TUI Shell**: Implement `AppState`, flattened names-only `Hierarchy` tree, `j`/`k`/`h`/`l` Normal mode navigation, and right-pane `/details` Markdown rendering.
3. **Command Bar & CRUD**: Implement `/` Command mode, parser, autocomplete popup, `/project`, `/event`, `/task`, `/details`, and `/del` confirmation flow.
4. **In-Pane Vim Editor (`/edit`)**: Upgrade `MarkdownEditor` in `src/app.rs` and `src/ui/markdown.rs` with `VimNormal` (`h/j/k/l`, `w/b`, `0/$`, `gg/G`, `i/a/I/A/o/O`, `x`, `dd`, `yy`/`Y`/`yw`/`y$`/`y0`/`p`/`P`, `u`), `VimInsert` (`Esc` → `VimNormal`), and `VimCommand` (`:w`, `:q`, `:q!`, `:wq`) + live `todays` refresh.
5. **Tests & Polish**: Unit tests for command parsing (including comma-separated batch creation), target resolution (`/task` nesting, `todays` resolution), date/time-relative sorting (`events`, `tasks`, interleaved `todays`), full-width `Hierarchy` + `/details` focus/scroll/close/yank flow, Vim motions/operators/linewise-vs-inline yank-paste/`:wq` workflows, and `TestBackend` UI verification.
