# copitask Implementation Plan

> Derived from [plan.md](./plan.md) with the finalized Ratatui TUI layout and names-only Hierarchy panel.

## 1. Overview & Core Requirements

**copitask** is a Vim-style Terminal UI (TUI) built in Rust with **Ratatui**. It manages hierarchical events, projects, and nested tasks/subtasks, pairing a clean tree browser on the left with a live Markdown metadata panel on the right and a `/command` CRUD prompt at the bottom.

### Key Design Decisions
- **Names-only Hierarchy (Left Pane)**: Displays only section headers (`Overdue`, `Today`, `events`, `projects`) and entity names with Nerd Font icons and indentation (no `▼`/`▸` fold glyphs, and no inline dates, durations, or parent tags; the only counts shown are the `(\u{f063b} : <count>, \u{f0820} : <count>)` summary suffixes on `Overdue` and `Today`, and red `(\u{f0692} : <count>)` missing-date counts on `events` and `projects`, omitting zero counts). All sections start collapsed when opening `copitask`. Icons: `Overdue` `\u{f0955}` (red when non-empty), `Today` `\u{f00f6}`, `events`/`projects` section headers `\u{f0da}` (closed) / `\u{f0d7}` (open), events `\u{26a1}\u{fe0e}` (empty) / `\u{f0e7}` (has tasks), projects `\u{f115}` (open) / `\u{f07b}` (closed) / `\u{f114}` (empty), tasks/subtasks `\u{f0130}` (undone) / `\u{f1927}` (done), missing due/start date marker `\u{f128}` appended to root-level active undated items (rendered with red foreground matching `Overdue`). Active undated tasks/subtasks appear at root level (`depth: 1`) of their section (`events` or `projects`) as symlink rows sorted alphabetically (interleaved with active undated events in `events`), while canonical nested copies inside their parent event/project remain unflagged. Completed (`done: true`) entities are styled dimmed/crossed-out while remaining names-only and excluded from missing-date counts/markers.
- **Date/Time-to-Today Sorting**:
  - `events`, `tasks`, and `subtasks` are sorted with active (`done: false`) items first, then completed (`done: true`) items; within each group, items missing `start`/`due` sort first alphabetically, followed by today & upcoming (`>= today`) chronologically ascending, then past/overdue (`< today`) most-recent first (descending), with case-insensitive `name` tie-breaking. `projects` sort active projects before completed projects, alphabetically by `name`.
  - `Today` interleaves today's active (`done: false`) events and tasks chronologically by time of day (with case-insensitive `name` tie-breaking); items marked `done: true` (or nested under a `done: true` parent) are excluded from `Today`.
  - `Overdue` lists active (`done: false`) tasks, subtasks, and events whose date (`due` for tasks; `end` if present else `start` for events) is strictly before `today` (excluding tasks under `done: true` parents), sorted most-recent first (descending by date/time, then case-insensitive `name`). Creating projects, events, or tasks is disabled while `Overdue` or any item inside `Overdue` is selected.
- **Markdown Metadata (Right Pane, On-Demand via `/details` and `/edit`)**: All entity metadata (`name`, `start`–`end`, `due date`, `estimated remaining time`, `estimated time to complete`, `done`, `docs` / `related docs/notes`) lives in an editable Markdown file. The right-sided panel starts hidden (`Hierarchy` at 100% width) and opens in a 40%/60% split when `/details` or `/edit` is run.
- **Vim-Style Modal Flow**:
  - **Normal mode**: Browse the left hierarchy (`j`/`k` and `<number>j`/`<number>k` movement, `<number>G` jump to 1-based line, `gg`/`G`, `h`/`l` fold/unfold, `ff` fuzzy search using the bottom command input box with a dimmed backdrop and live results popup anchored directly above it—hidden until typing—using `Tab`/`Shift+Tab` to move and `Enter` to jump; selected match renders bold `Color::Cyan` name (crossed out if done) and `Color::Gray` breadcrumb on `Color::DarkGray`) with hybrid relative line numbers (current row's 1-based line number left-aligned and highlighted in yellow/bold; relative distance right-aligned in dark gray on other rows; row selection background starts after the line number gutter). Right panel starts hidden (`PanelMode::Hidden`, 100% width), or stays open in a 40%/60% split when `/details` is active so browsing live-updates the read-only preview.
  - **Details mode**: Triggered by `Tab` while `/details` is open—focuses the right-sided read-only panel for scrolling (`j`/`k`, `Ctrl+d`/`Ctrl+u`, `gg`/`G`), yanking (`y`), and entering Command mode (`/`, e.g. `/edit`); `Tab`/`h`/`Left` returns focus to `Normal` (Hierarchy), and `Esc` or `q` closes the panel back to `Normal` (`PanelMode::Hidden`).
  - **Command mode**: Bottom input box triggered with `/` (from `Normal` or `Details`) to execute CRUD `/command`s.
  - **Edit mode (In-Pane Vim Editor)**: Triggered by `/edit` to open/focus the right-sided panel directly in Vim modal sub-modes (`VimNormal`, `VimInsert`, `VimCommand`). Exiting (`:q`, `:q!`, `:wq`) returns to `Normal` with `PanelMode::Details` open (Left Hierarchy focused).

---

## 2. Tech Stack & Crates

| Concern | Crate / Tool | Purpose |
| :--- | :--- | :--- |
| TUI framework | `ratatui` | Layout splitting, widgets, borders, styling |
| Terminal backend | `crossterm` | Raw mode, alternate screen, keyboard events |
| In-pane Vim editor | Built-in `MarkdownEditor` | Multi-line Vim modal buffer (`Normal` / `Insert` / `:ex`) inside the right panel for `/edit` |
| Markdown rendering | Built-in styled parser | Styled read-only rendering (`#`, `##`, bullets, `` `code` ``, `**bold**`) in `/details` mode |
| Metadata parsing | Built-in YAML frontmatter parser | Syncing frontmatter fields (`name`, `due`, `start`, `end`, `remaining`, `estimated`, `done`) |
| Date/time handling | `chrono` | Computing `Today` / `Overdue` membership and sorting events/tasks by date/time relative to `today` |
| Error handling | `anyhow` | Ergonomic filesystem and CLI error propagation |

---

## 3. UI Layout & Visual Architecture

### Screen Wireframe

**Default (`Normal`, Right Panel Hidden — 100% Hierarchy):**
```text
+--- Hierarchy (Normal) ---------------------------------------------------------------+
| 󰥕 Overdue (󰘻 : 1)                                                                    |
|   󰄰 Fix legacy auth bug                                                              |
| 󰃶 Today (󰘻 : 1, : 1)                                                                |
|    Standup                                                                          |
|   󰄰 Design API Schema                                                                |
|  events                                                                             |
|    Standup                                                                          |
|    Design Sync                                                                      |
|  projects                                                                           |
|    Backend                                                                          |
|     󰄰 Setup DB                                                                       |
|     󰄰 Design API Schema                                                              |
|       󰄰 Write OpenAPI spec                                                           |
+--------------------------------------------------------------------------------------+
| NORMAL | projects > Backend > Design API Schema | j/k: move  h/l: fold  /: cmd       |
+--- Command --------------------------------------------------------------------------+
| /_                                                                                   |
+--------------------------------------------------------------------------------------+
```

- **Split View (`/details` or `/edit` Open — 40% Hierarchy / 60% Right Panel):**
```text
+--- Hierarchy -------------------------+--- Design API Schema [READ-ONLY] ------------+
| 󰥕 Overdue (󰘻 : 1)                     | Design API Schema                            |
|   󰄰 Fix legacy auth bug               |                                              |
| 󰃶 Today (󰘻 : 1, : 1)                 | Due:         2026-12-17                    |
|    Standup                           | Remaining:   2h                              |
|   󰄰 Design API Schema                 | Estimated:   4h                              |
|  events                              |                                              |
|    Standup                           |                                              |
|    Design Sync                       | Docs                                         |
|                                       | • Finalize OAuth2 scopes before kickoff.     |
|  projects                            | • See auth-flow.md for sequence notes.       |
|    Backend                           |                                              |
|     󰄰 Setup DB                        |                                              |
|     󰄰 Design API Schema               |                                              |
|       󰄰 Write OpenAPI spec            |                                              |
|       󰄰 Validate payloads             |                                              |
|    Web                               |                                              |
+---------------------------------------+----------------------------------------------+
| DETAILS  projects > Backend > Design API Schema  |  j/k: scroll  Tab/h: left pane    |
+--- Command --------------------------------------------------------------------------+
| Press / to enter Command mode (/project, /event, /task, /details, /edit, /done, /del)|
+--------------------------------------------------------------------------------------+
```

### Ratatui Layout Constraints
1. **Root (`Direction::Vertical`)**
   - `Constraint::Length(1)` → Top breadcrumb bar (full-width selected target path; progressively shortens ancestors with `…`, dimming parent segments and highlighting the leaf)
   - `Constraint::Min(0)` → Main workspace (single-pane 100% `Hierarchy` when `PanelMode::Hidden`, 2-pane 40%/60% split when `PanelMode::Details` or `PanelMode::Edit`)
   - `Constraint::Length(1)` → Status bar (mode badge, sync badge, key hints / transient feedback)
   - `Constraint::Length(3)` → Bottom Command input box (`Block::bordered().title(" Command ")`)
2. **Main Workspace (`Direction::Horizontal`)**
   - When `PanelMode::Hidden`:
     - `Constraint::Percentage(100)` → **Left Pane (Hierarchy)**
   - When `PanelMode::Details` or `PanelMode::Edit`:
     - `Constraint::Percentage(40)` → **Left Pane (Hierarchy)**
     - `Constraint::Percentage(60)` → **Right Pane (Markdown Metadata)**

### Event Icon Width and Tmux Redraws

The hierarchy reserves three cells for each event icon and its padding. Events with tasks use `` (`U+F0E7`). Events without tasks use `⚡︎` (`U+26A1 U+FE0E`). The selector requests text presentation, and terminals can assign the sequence different widths.

In `src/ui/hierarchy.rs`, Ratatui lays out the empty-event icon with a two-cell placeholder and a one-cell gap. After layout, the renderer replaces the placeholder with the text-style bolt plus a space. In `src/main.rs`, `SyncCursorBackend` draws the bolt and its trailing space(s) in a single pass, avoiding overdraw artifacts outside tmux. The next draw starts with an absolute cursor move so the label position is independent of the bolt's cursor advance.

When `/details` or `/edit` opens the split view, tmux can reconstruct the row from its own grid. In a redraw test, tmux 3.8 counted `⚡︎` as two cells while `foot` 1.29 advanced one. This shifted the label and every subsequent border on that row one cell left. The verified tmux override `set-option -sa codepoint-widths 'U+26A1=1'` aligns the widths for this setup. See [Tmux Configuration](README.md#tmux-configuration) for the server-wide scope and reload commands.

### Focus & Cursor Indicators
- **Normal mode**: Left pane border highlighted (`Color::Cyan`), bottom border `Color::DarkGray` (right pane hidden or unfocused), default terminal cursor.
- **Details mode**: Right pane border highlighted (`Color::Cyan`), left & bottom borders `Color::DarkGray`, title shows `[READ-ONLY]`.
- **Command mode**: Bottom input box border highlighted (`Color::Yellow`), terminal cursor switched to `SteadyBar`.
- **Embedded `$EDITOR` (`/edit`)**: Spawns `$EDITOR` (falling back to `$VISUAL`, then `vim`) inside a PTY (`portable-pty` + `vt100`) rendered directly inside the 60% right-hand panel (`Color::Magenta` border, title ` <name> [<program>] `), keeping the 40% left `Hierarchy` visible. Passes `-c "set number relativenumber"` and `ttimeoutlen=10` for `vim`/`nvim`, using a constant block cursor (`SteadyBlock`) across editor modes to avoid cursor-shape flicker. All keys go strictly to the embedded editor until exit. On live `:w` saves, the left `Hierarchy` reloads and syncs immediately (warning if a duplicate sibling `name:` conflict is detected); on exit (`:wq` / `:q` / `:q!`), duplicate renames revert to the original content and the right panel switches to read-only `Details` mode (`AppMode::Details`).

---

## 4. Data Model & Markdown Storage

### Entity Hierarchy
- **`Overdue`**: Separate virtual section placed above `Ongoing` and `Today`, listing active (`done: false`, `ongoing: false`) events and event/project tasks/subtasks whose deadline (`end` else `start` for events; `due` for tasks) is strictly before the current local date/time `now` (excluding items inside `done: true` parents). Date-only values default to `23:59:59`, so items due today without an explicit time stay in `Today` until the next day, while same-day items with an explicit time that has already passed move automatically into `Overdue` (refreshed live as the clock advances). Ordered most-recent first (descending by deadline, then case-insensitive `name`). No projects, events, or tasks can be created while `Overdue` (or any item inside it) is selected; `/details`, `/edit`, `/done`, `/ongoing`, and `/del` operate on the underlying entity directly. On startup, the initial selection lands on `Today` so `/project`, `/event`, and `/task` work immediately.
- **`Ongoing`**: Separate virtual section placed between `Overdue` and `Today`, listing active (`done: false`) event/project tasks/subtasks marked `ongoing: true` (via `/ongoing`, excluding tasks inside `done: true` parents) and active events whose time range spans `now` (`start <= now <= end`, strictly time-derived; date-only `start` defaults to `00:00:00` and date-only `end` defaults to `23:59:59`, keeping child tasks' own flags independent). Exclusive view: ongoing items are omitted from `Today` and `Overdue` (while remaining in their canonical position under `events` / `projects`). The `Ongoing` header uses `Color::Blue` and icon `\u{f46a}` (``) with `(tasks, events)` summary counts; rows inside `Ongoing` keep their default leading icons (`\u{f0130}` for tasks, `\u{f063c}` for nesting tasks with subtasks, `\u{f0e7}` for events with tasks, `\u{26a1}\u{fe0e}` for events without tasks, with padding inside the hierarchy icon slot to support one- and two-cell terminals), while canonical / missing-date ongoing rows under other sections replace their leading icon with `\u{f28d}  ` (tasks with subtasks and events with tasks) or `\u{eba5}  ` (tasks without subtasks and events without tasks) in `Color::Blue` (all `Project`, `Event`, and `Task` entity icons use a consistent 3-cell column). Similarly, overdue non-ongoing tasks outside `Overdue` prepend `\u{f0955}  ` in `Color::Red` before their default icon (overdue events stay unchanged). Ordered descending by deadline then case-insensitive `name`. No projects, events, or tasks can be created while `Ongoing` (or any item inside it) is selected; `/done` clears `ongoing: false`, and `/ongoing` clears `done: false`.
- **`Today`**: Virtual aggregated section listing active (`done: false`), non-ongoing, non-overdue events occurring today and active, non-ongoing, non-overdue event/project tasks or subtasks whose `due` date matches today, interleaved chronologically by time of day (with case-insensitive `name` tie-breaking). Selecting an item in `Today` targets the underlying `Event` or `Task` directly. Items marked `done: true` (or inside a `done: true` event/project/parent task), marked `ongoing: true`, or already in `Overdue` are excluded from `Today`.
- **`events`**: Top-level scheduled events (active undated events interleaved alphabetically with symlink rows for active undated event tasks/subtasks at `depth: 1`, then dated/completed events sorted by date/time relative to `today`). Events can also contain recursive `tasks` and nested `subtasks` (canonical nested copies keep normal styling; sorted at each level by `due` date/time relative to `today` with undated items first).
- **`projects`**: Root-level symlink rows for active undated project events and tasks/subtasks (sorted alphabetically at `depth: 1`), followed by top-level projects (active first, then completed, sorted alphabetically by `name`). Projects can be nested arbitrarily inside other projects (`projects/<parent>/projects/<child>/_project.md`); typing `/project <path>` or `/event <path>` uses shell-style single-level path completion with a minimal `Destination` popup (matching active child project names only, formatted as `<name>/`) and inline gray suffix completion, cycled with `Tab`/`Shift+Tab`. Each project contains recursive sub-projects (rendered first), nested **events** (`projects/<path>/events/<slug>.md`, promoted to `<slug>/_event.md` when adding tasks), and recursive `tasks` (canonical nested copies keep normal styling; sorted at each level by completion and date/time relative to `today` with undated items first). Marking a parent project `done: true` excludes its entire nested subtree (including nested events) from `Today`, `Ongoing`, `Overdue`, missing-date symlinks, and header counts.

### Sorting Rules (Relative to `today`)
- **Completion Grouping**: At every level (`events`, `projects`, `tasks`, `subtasks`), active items (`done: false` or omitted) are ordered before completed items (`done: true`).
- **Date/Time Parsing**:
  - **Events**: Missing `start` (empty or unparseable) sorts in the undated bucket regardless of `end`. Otherwise, parse `start`; multi-day events spanning `today` (`start <= today <= end`) use `today` at `00:00` as their effective sort timestamp when `start < today`, or `start` when `start == today`.
  - **Tasks & Subtasks**: Parse `due`.
  - **Supported Formats**: `YYYY-MM-DD HH:MM` (or `YYYY-MM-DDTHH:MM`), optional `:SS`, and date-only `YYYY-MM-DD` (defaulting time to `23:59:59`).
- **Ordering Buckets (within active and completed groups)**:
  1. **Undated / Unparseable**: Placed first (alphabetical tie-breaker).
  2. **Today & Upcoming (`date >= today`)**: Chronological ascending (closest to `today` first; earlier time first within the same day).
  3. **Past / Overdue (`date < today`)**: Most-recent first (chronological descending, closest to `today` first).
- **Tie-breaker**: Case-insensitive alphabetical order by `name`.
- **`Today` Interleaving**: Events and tasks/subtasks in `Today` are interleaved in a single list sorted by their parsed `today` timestamp (`23:59:59` for date-only items, `00:00` for ongoing multi-day events) ascending, then case-insensitive `name`.
- **`Overdue` Ordering**: Undone events and tasks/subtasks whose deadline (`end` else `start` for events; `due` for tasks; date-only defaulting to `23:59:59`) is strictly before `now` are sorted most-recent first (descending by parsed deadline), then case-insensitive `name`.

### Markdown File Templates

Each entity's metadata is stored as a Markdown document with YAML frontmatter so structured fields can be parsed without losing freeform Markdown editing. Running `/done` sets or toggles `done: true` / `done: false` in frontmatter (omitted in initial templates, treated as `false` when absent, and hidden from the read-only `/details` metadata list).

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

### On-Disk Layout, Persistence & Google Drive Auto-Sync
Install globally in one command via `./install.sh` (which runs `cargo install --path .` to install `copitask` into `~/.cargo/bin/copitask` and initializes `$XDG_DATA_HOME/copitask` / `~/.local/share/copitask`; supports `--data-dir <PATH>`, `login`, `logout`, `sync`, `-V`/`--version`, and `-h`/`--help`).

Data directory resolution order (`resolve_data_dir`):
1. `--data-dir <PATH>` / `--data-dir=<PATH>`
2. `COPITASK_DATA_DIR` environment variable
3. Local `./.copitask/` if it already exists in the current working directory
4. Global `$XDG_DATA_HOME/copitask` (or `~/.local/share/copitask`, auto-created on startup if missing).

User task/event data is **not** stored inside the repository (`.copitask/` and `.sync_manifest.json` are gitignored). When signed in via `copitask login` or `/login` (OAuth 2.0 PKCE + tokens stored in `$XDG_CONFIG_HOME/copitask/gdrive_tokens.json`), a background worker (`src/sync/`) implicitly syncs local `.md` files with a `copitask/` folder in Google Drive on startup, after local mutations (debounced ~1.5s), every 60s, and on quit—falling back seamlessly to local storage when offline or unauthenticated:
```text
~/.local/share/copitask/
├── .sync_manifest.json
├── events/
│   ├── standup.md
│   └── design-sync/
│       ├── _event.md
│       └── tasks/
│           └── prepare-agenda.md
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
    Visual,
    VisualLine,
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
| **`Normal`** | Left Hierarchy `List` (100% when hidden; 40% when `/details` open) | `j` / `k`: move down/up (live-updates open `/details`)<br>`h` / `l` or `Enter`: collapse/expand node<br>`gg` / `G`: jump to top/bottom<br>`Ctrl+d` / `Ctrl+u`: scroll open `/details`<br>`Tab`: focus open right pane<br>`Esc`: close open `/details`<br>`q`: quit | `Tab` (when `/details` open) → `Details`<br>`/` (or `:`) → `Command` |
| **`Details`** | Right Read-Only Panel (40%/60% split) | `j` / `k`: scroll down/up<br>`Ctrl+d` / `Ctrl+u`: page scroll<br>`gg` / `G`: top/bottom<br>`y`: yank document markdown<br>`Tab` / `h` / `Left`: focus left Hierarchy<br>`Esc` / `q`: close right panel | `Tab` / `h` / `Left` → `Normal` (panel stays open)<br>`Esc` / `q` → `Normal` (`PanelMode::Hidden`)<br>`/` (or `:`) → `Command` |
| **`Command`** | Bottom input box | Type `/command [args]`<br>`Tab`: complete longest match + space<br>`Enter`: complete partial prefix to longest match + space (or run if complete)<br>`Esc`: cancel | `Esc` → previous focus (`Normal` or `Details`)<br>`/details` → `Normal` (`PanelMode::Details`)<br>`/edit` → `Edit { vim_mode: VimMode::Normal }`<br>`/done` → toggle `done` & reload (`Normal` or `Details`)<br>`/del` → `ConfirmDelete` |
| **`Edit (VimNormal)`** | Right `MarkdownEditor` (block cursor) | Motions: `h`/`j`/`k`/`l`, `w`/`b`, `0`/`$`, `gg`/`G`<br>Search: inline `f`/`F`/`t`/`T` + `<char>` (with `<number>`, `;`/`,`), global `/<pattern>` (`n`/`N`, `Esc` clears highlight)<br>Edits: `x` / `X`, `s` / `<number>s` / `S` (substitute char(s)/line → Insert), `D` / `d$` / `d0` / `dw` / `db`, `dd` / `dj` / `dk` / `dG` / `dgg`, `u` (undo)<br>Yank/Paste: `yy`/`Y` (line), `yw`/`yb`/`y$`/`y0` (inline), `p`/`P` (linewise below/above, or inline after/before)<br>`Ctrl+S`: quick save | `i`/`a`/`I`/`A`/`o`/`O`/`s`/`S` → `VimInsert`<br>`v` / `V` / `Ctrl+q` → `VimVisual` / `VimVisualLine` / `VimVisualBlock`<br>`/` → `VimSearch`<br>`:` → `VimCommand` |
| **`Edit (VimSearch)`** | Right editor search prompt (bar cursor) | Type pattern for case-insensitive live jump & yellow match highlights | `Enter` → lock pattern & `VimNormal`<br>`Esc` → restore origin & `VimNormal` |
| **`Edit (VimVisual / VimVisualLine / VimVisualBlock)`** | Right `MarkdownEditor` (block cursor + highlighted selection) | Motions: `h`/`j`/`k`/`l`, `w`/`b`, `0`/`$`, `gg`/`G`, `o` (swap anchor)<br>Operators: `y`/`Y` (yank selection/block), `d`/`x`/`X` (delete selection/block), `c`/`s`/`S` (change selection/block → Insert), `I`/`A` in `VimVisualBlock` (multi-line column insert → Insert)<br>`v`/`V`/`Ctrl+q`: switch or toggle off; `Ctrl+S`: quick save | `y`/`d`/`x`/`Esc` → `VimNormal`<br>`c`/`s`/`S` (and `I`/`A` in block) → `VimInsert` |
| **`Edit (VimInsert)`** | Right `MarkdownEditor` (thin vertical bar cursor) | Type Markdown text, `Enter`, `Tab`, `Backspace`, `Delete`, arrow keys, `Home`/`End`<br>`Ctrl+S`: quick save | `Esc` → `VimNormal` |
| **`Edit (VimCommand)`** | Right editor ex prompt | `:w` save file & refresh tree<br>`:q` exit if clean (warns if dirty)<br>`:q!` discard edits & exit<br>`:wq` save & exit<br>`:[%]s/old/new/[g]` substitute text | `Esc` → `VimNormal`<br>`:q` / `:q!` / `:wq` → `Normal` (`PanelMode::Details` open, Left Hierarchy focused) |
| **`ConfirmDelete`** | Bottom input box | `y` / `Enter`: delete entity & children<br>`n` / `Esc`: cancel | Confirm → `Normal` (`PanelMode::Hidden`)<br>Cancel → previous focus |

---

## 6. `/command` CRUD Specification

Commands are entered in the bottom input box in **Command mode**:

| Operation | Command | Target Rules | Behavior |
| :--- | :--- | :--- | :--- |
| **Create** | `/project <names>` | Global (blocked inside `Overdue` and `Ongoing`) | Creates one or more projects (comma-separated, e.g. `/project Backend, Web` or `/project Parent/Sub`). When no `/` is specified, defaults to the currently selected project (or the owning project when a project task/subtask is selected, including via `Today` or missing-date symlinks), or root `projects` otherwise; prefix with `/` (e.g. `/project /Top`) to force root. Expands `projects` (and parent path), selects the last created project, and keeps focus in `Normal` (`PanelMode::Hidden`). Refused with status error if `Overdue`, `Ongoing`, or an item inside either is selected. |
| **Create** | `/event <names>` | Global (blocked inside `Overdue` and `Ongoing`) | Creates one or more events (comma-separated, e.g. `/event Standup, Sync` or `/event Work/Sprint Sync`). When no `/` is specified, defaults to the currently selected project (or the owning project when a project event or task is selected), or root `events/` otherwise; prefix with `/` (e.g. `/event /Solo`) to force root. Expands `events` (or `projects` + parent path), selects the last created event, and keeps focus in `Normal` (`PanelMode::Hidden`). Refused with status error if `Overdue`, `Ongoing`, or an item inside either is selected. |
| **Create** | `/task <names>` | Must have `Today`, an `Event`, `Project`, or `Task` selected (including items viewed via `Today`; blocked inside `Overdue` and `Ongoing`) | Supports comma-separated names (e.g. `/task Setup DB, Auth API`).<br>If `Overdue`, `Ongoing`, or an item inside either is selected → displays `"Cannot create projects, events, or tasks in Overdue"` (or `Ongoing`).<br>If `Today` header is selected → ensures an `Inbox` project exists and creates task(s) under it with `due: YYYY-MM-DD` set to today.<br>If an `Event` or `Project` is selected (including via `Today`) → adds sibling top-level tasks under it (promoting flat `events/<slug>.md` to `events/<slug>/_event.md` when needed, setting `due` to today when invoked from `Today`).<br>If a `Task`/`Subtask` is selected (including via `Today` or missing-date symlinks) → adds sibling nested subtasks under it.<br>Otherwise → displays `"Select Today, an event, project, or task first"` in the status bar.<br>Selects the last created task and keeps focus in `Normal` (`PanelMode::Hidden`). |
| **Read** | `/details` | Any selected entity (or section) | Opens the right-sided panel (`PanelMode::Details`) in **Read-Only** mode (40%/60% split) while keeping focus on Left Hierarchy (`AppMode::Normal`) for live browsing (`Tab` switches focus to the right panel). |
| **Update** | `/edit` | Any selected entity | Spawns `$EDITOR` (falling back to `$VISUAL`, then `vim`) inside a PTY rendered in the right-hand panel (`40% / 60%` split). All keys go strictly to the editor until it exits; live `:w` saves refresh the left `Hierarchy` immediately, duplicate sibling `name:` renames revert on exit, and the right panel switches to read-only `Details` mode. |
| **Update / Complete** | `/done` | Any selected entity (not root section headers `Today`, `Ongoing`, `Overdue`, `events`, `projects`) | Sets `done: true` (and clears `ongoing: false`) in the entity's YAML frontmatter (or toggles back to `done: false` if already done), excludes completed items from `Today`, `Ongoing`, and `Overdue`, sorts them after active siblings, styles them dimmed/crossed-out in `Hierarchy`, and reloads the tree immediately without confirmation. |
| **Update / Ongoing** | `/ongoing` | Any selected `Task` or `Subtask` (events are automatically time-derived) | Sets `ongoing: true` (and clears `done: false`) in the task's YAML frontmatter (or toggles back to `ongoing: false` if already ongoing). Events enter `Ongoing` automatically while `start <= now <= end` (manual `/ongoing` on an event displays a status message). Keeps default leading icons inside `Ongoing`, and replaces their leading icon with `\u{eba5}  ` in `Color::Blue` under other sections; reloads immediately without confirmation. |
| **Delete** | `/del` | Any selected entity (not root section headers `Today`, `Ongoing`, `Overdue`, `events`, `projects`) | Enters `ConfirmDelete` (`Delete "<name>"? [y/N]`). On confirm, removes the entity (and nested subtasks if any) from disk, closes the right panel if open (`PanelMode::Hidden`), moves selection to the adjacent sibling/parent, and returns to `Normal`. |
| **Cloud Auth** | `/login` / `/logout` | Global | Starts interactive browser Google Drive OAuth sign-in (`/login`) or clears saved tokens (`/logout`); syncing runs implicitly in the background when signed in. |
| **App Update** | `/update` | Global | Rebuilds/reinstalls `copitask` from `main` and restarts (also triggered via the startup `Update Available` pop-up notification when `main` has newer commits, or `copitask update` from CLI). |

> **Note on `Today`, `Ongoing` & `Overdue`**: Completing (`/done`), toggling ongoing (`/ongoing`), editing (`/edit`), or deleting (`/del`) an item while selected under `Today`, `Ongoing`, or `Overdue` operates on the underlying `Event` or `Task` so there is a single source of truth. Saving an edit or toggling `/done` / `/ongoing` that changes `name`, `due`, `start`, `end`, `ongoing`, or `done` immediately re-sorts the tree and updates `Today`, `Ongoing`, and `Overdue` membership.

---

## 7. Rust Module Structure

```text
src/
├── main.rs          # CLI flags/subcommands, data-dir resolution, terminal cursor & setup/teardown, event loop
├── app.rs           # AppState, AppMode, VimMode, MarkdownEditor, tree/todays sorting, sync & update hooks
├── model.rs         # Entity structs (Event, Project, Task metadata only), EntityRef, TreeNodeId, TreeRow
├── storage.rs       # Load/save Markdown files, frontmatter parsing/updates, date/time & done sorting
├── commands.rs      # /project, /event, /task, /details, /edit, /done, /ongoing, /del, /login, /logout, /update parser
├── embedded_editor.rs # PTY + vt100 embedded $EDITOR host & Vim startup args
├── update.rs        # Embedded main SHA check (GitHub API / git ls-remote), `copitask update` & restart
├── sync/
│   ├── mod.rs       # Implicit background auto-sync worker (lazy HTTP client, streaming SHA-256 hashing), two-way diffing
│   ├── auth.rs      # Google OAuth 2.0 PKCE loopback sign-in, token persistence & refresh
│   └── gdrive.rs    # DriveBackend trait & Google Drive v3 REST API client
└── ui/
    ├── mod.rs       # Root Ratatui layout (workspace, status bar, command box, popup)
    ├── hierarchy.rs # Left pane names-only tree renderer (with dimmed/crossed-out done styling)
    ├── markdown.rs  # Right pane /details renderer + /edit Vim modal editor renderer
    └── command.rs   # Bottom input box & command autocomplete overlay
```

---

## 8. Implementation Milestones

1. **Scaffold & Data Layer**: Initialize Cargo project, define `Event`/`Project`/`Task` models, Markdown frontmatter parser/serializer, and disk storage.
2. **Read-Only TUI Shell**: Implement `AppState`, flattened names-only `Hierarchy` tree, `j`/`k`/`h`/`l` Normal mode navigation, and right-pane `/details` Markdown rendering.
3. **Command Bar & CRUD**: Implement `/` Command mode, parser, autocomplete popup, `/project`, `/event`, `/task`, `/details`, `/done`, and `/del` confirmation flow.
4. **In-Pane Vim Editor (`/edit`)**: Upgrade `MarkdownEditor` in `src/app.rs` and `src/ui/markdown.rs` with `VimNormal` (`h/j/k/l`, `w/b`, `0/$`, `gg/G`, `i/a/I/A/o/O`, `s/S`, `x/X`, `D/dw/db/d$/d0/dd/dj/dk/dG/dgg`, `yy/Y/yw/yb/y$/y0/p/P`, `u`), `VimVisual`/`VimVisualLine` (`v`/`V`, `o`, `y`, `d`/`x`, `c`/`s`), `VimInsert` (`Esc` → `VimNormal`), and `VimCommand` (`:w`, `:q`, `:q!`, `:wq`, `:[%]s/old/new/[g]`) + live `today` refresh.
5. **Tests & Polish**: Unit tests for command parsing (including `/done` and comma-separated batch creation), target resolution (`/task` nesting, `Today` / `Overdue` resolution, creation restrictions in `Overdue`), date/time-relative sorting and `done` ordering (`events`, `tasks`, interleaved `Today`, `Overdue`), `/done` frontmatter toggling and `Today`/`Overdue` exclusion, full-width `Hierarchy` + `/details` focus/scroll/close/yank flow, Vim motions/full deletion actions/substitute (`s`/`S`, `:[%]s/...`)/linewise-vs-inline yank-paste/`:wq` workflows, and `TestBackend` UI verification.
