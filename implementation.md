# copitask Implementation Plan

> Derived from [plan.md](./plan.md) with the Ratatui layout and Hierarchy panel.

## 1. Overview & Core Requirements

**copitask** is a Vim-style Terminal UI (TUI) built in Rust with **Ratatui**. It manages hierarchical events, projects, and nested tasks/subtasks, pairing a clean tree browser on the left with a live Markdown metadata panel on the right and a `/command` CRUD prompt at the bottom.

### Key Design Decisions
- **Hierarchy** opens with all five sections collapsed. Indented names use a single three-cell icon column. Only `Ongoing` rows show a countdown. Completed names are dimmed and crossed out.
- **Section summaries** show task and event counts in `Overdue`, `Ongoing`, and `Today`. The `events` and `projects` headers show red missing-date counts. All summaries omit zero counts. Active undated shortcuts and standalone undated events appear in alphabetical order at the top of their section with a red `` suffix. Nested copies keep their usual styling.
- **Date/Time-to-Today Sorting**:
  - `events`, `tasks`, and `subtasks` are sorted with active (`done: false`) items first, then completed (`done: true`) items; within each group, items missing `start`/`due` sort first alphabetically, followed by today & upcoming (`>= today`) chronologically ascending, then past/overdue (`< today`) most-recent first (descending), with case-insensitive `name` tie-breaking. `projects` sort active projects before completed projects, alphabetically by `name`.
  - `Today` interleaves today's active (`done: false`) events and tasks chronologically by time of day (with case-insensitive `name` tie-breaking); items marked `done: true` (or nested under a `done: true` parent) are excluded from `Today`.
  - `Overdue` lists active items after their deadline, including items due earlier today. Ongoing tasks and events stay in `Ongoing`. Both sections exclude completed branches and block creation commands.
- **Markdown Metadata (Right Pane, On-Demand via `/details` and `/edit`)**: All entity metadata (`name`, `start`–`end`, `due date`, `estimated remaining time`, `estimated time to complete`, `done`, `docs` / `related docs/notes`) lives in an editable Markdown file. The right-sided panel starts hidden (`Hierarchy` at 100% width) and opens in a 40%/60% split when `/details` or `/edit` is run.
- **Vim-Style Modal Flow**:
  - **Normal mode**: Browse the left hierarchy (`j`/`k` and `<number>j`/`<number>k` movement, `<number>G` jump to 1-based line, `gg`/`G`, `h`/`l` fold/unfold, `v`/`V` Visual mode, Vim operator copy (`yy`/`Y`, `<n>yy`, `y<motion>` such as `yj`/`yk`/`ygg`/`yG`) and cut-delete (`dd`, `<n>dd`, `d<motion>`, `x`/`<n>x`) skipping section headers and deduplicating nested descendants, `p`/`P` paste copied/deleted entities with auto-rename on sibling conflicts—nested directly under `Event`/`Project` or prompting `Paste Task` `[s]` same-level vs `[n]` nested on a `Task`, `u` undo last Normal/Visual delete or paste, `ff` fuzzy search using the bottom command input box with a dimmed backdrop and live results popup anchored directly above it—hidden until typing—using `Tab`/`Shift+Tab` to move and `Enter` to jump; selected match renders bold `Color::Cyan` name (crossed out if done) and `Color::Gray` breadcrumb on `Color::DarkGray`) with hybrid relative line numbers (current row's 1-based line number left-aligned and highlighted in yellow/bold; relative distance right-aligned in dark gray on other rows; row selection background starts after the line number gutter). Right panel starts hidden (`PanelMode::Hidden`, 100% width), or stays open in a 40%/60% split when `/details` is active so browsing live-updates the read-only preview.
  - **Visual mode (Hierarchy)**: Triggered from `Normal` via `v` or `V` (top bar shows `VISUAL` badge and magenta `Hierarchy` border; cursor row highlighted in magenta and range in dark gray). Extend selection with `j`/`k`, `<number>j`/`<number>k`, `gg`/`G`, and swap ends with `o`. Deduplicates selected entities (skipping section headers and nested children of selected ancestors): `y` deep-copies selected subtrees into the entity clipboard, `d`/`x` immediately deletes and copies them to the clipboard (reversible with `u` in `Normal`), `p`/`P` pastes from the clipboard (auto-renaming `Name (copy)`, `Name (copy 2)`, ... on sibling conflicts; pasting a task onto an `Event` or `Project` creates a nested task directly, while pasting a task onto another `Task` prompts `Paste Task` to choose `[s]` same-level sibling or `[n]` nested subtask), and `Esc`/`v`/`V` returns to `Normal`.
  - **Details mode**: Triggered by `Tab` while `/details` is open—focuses the right-sided read-only panel for scrolling (`j`/`k`, `Ctrl+d`/`Ctrl+u`, `gg`/`G`), yanking (`y`), and entering Command mode (`/`, e.g. `/edit`); `Tab`/`h`/`Left` returns focus to `Normal` (Hierarchy), and `Esc` or `q` closes the panel back to `Normal` (`PanelMode::Hidden`).
  - **Command mode**: Bottom input box (no `" Command "` text; shows ` INSERT ` with `Color::Yellow` border or ` NORMAL ` with `Color::Cyan` border, plus `COMMAND (I)` / `COMMAND (N)` on the top bar; display-width-aware cursor with horizontal scrolling) triggered with `/` (from `Normal` or `Details`). Starts in `Insert` (`SteadyBar`, with autocomplete/destination popups and `Ctrl+w`/`u`/`k`/`a`/`e`/`Left`/`Right` shortcuts); `Esc` steps left by 1 into `Normal` (`SteadyBlock`, hiding popups/inline hints; a single `Esc` after moving/editing stays in `Normal`, while double `Esc` exits Command mode), supporting `i`/`a`/`I`/`A`, `h`/`l`/`0`/`$`/`^`/`_`/`w`/`b`/`e`, `f`/`F`/`t`/`T` (`;`/`,`), `<count>`, `x`/`X`/`s`/`S`/`D`/`C`, `d`/`c`/`y` + motion (`dd`/`cc`/`yy`, `dw`/`cw`, etc.), `p`/`P`, `u` undo, `Enter` to complete/run, and `Ctrl+c` (from either sub-mode) to cancel.
  - **Edit mode** opens the configured terminal editor in the right pane. Exiting returns focus to read-only `Details`.


---

## 2. Tech Stack & Crates

| Concern | Crate / Tool | Purpose |
| :--- | :--- | :--- |
| TUI framework | `ratatui` | Layout splitting, widgets, borders, styling |
| Terminal backend | `crossterm` | Raw mode, alternate screen, keyboard events |
| Embedded editor | `portable-pty` and `vt100` | Run `$EDITOR`, falling back to `$VISUAL` and then `vim`, in the right pane |
| Markdown rendering | Built-in styled parser | Styled read-only rendering (`#`, `##`, bullets, `` `code` ``, `**bold**`) in `/details` mode |
| Metadata parsing | Built-in YAML frontmatter parser | Syncing frontmatter fields (`name`, `due`, `start`, `end`, `remaining`, `estimated`, `done`) |
| Date/time handling | `chrono` | Computing `Today` / `Overdue` membership and sorting events/tasks by date/time relative to `today` |
| Error handling | `anyhow` | Ergonomic filesystem and CLI error propagation |

---

## 3. UI Layout & Visual Architecture

### Screen Wireframe

**Default (`Normal`, Right Panel Hidden — 100% Hierarchy):**
```text
 NORMAL  [GDrive]  projects > Backend
+--------------------------------------------------------------------------------------+
| 󰥕 Overdue (󰘻 : 1)                                                                    |
|   󰄰 Fix legacy auth bug                                                              |
|  Ongoing (󰘻 : 1)                                                                    |
|    00:15:32  󰄰 Review logs                                                           |
| 󰃶 Today (󰘻 : 1, 󰠠 : 1)                                                               |
|   ⚡︎ Standup                                                                          |
|   󰄰 Design API Schema                                                                |
|  events                                                                             |
|   ⚡︎ Standup                                                                          |
|    Design Sync                                                                      |
|  projects                                                                           |
|    Backend                                                                          |
|     󰄰 Setup DB                                                                       |
|     󰘼 Design API Schema                                                              |
|       󰄰 Write OpenAPI spec                                                           |
+--------------------------------------------------------------------------------------+
+--------------------------------------------------------------------------------------+
| j/k: move  h/l: fold  ff: fuzzy  /: cmd  q: quit                                     |
+--------------------------------------------------------------------------------------+
```

- **Split View (`/details` or `/edit` Open — 40% Hierarchy / 60% Right Panel):**
```text
 DETAILS  [GDrive]  projects > Backend
+---------------------------------------+----------------------------------------------+
| 󰥕 Overdue (󰘻 : 1)                     | Design API Schema                            |
|   󰄰 Fix legacy auth bug               |                                              |
|  Ongoing (󰘻 : 1)                     |                                              |
|    00:15:32  󰄰 Review logs            |                                              |
| 󰃶 Today (󰘻 : 1, 󰠠 : 1)                | Due:         2026-12-17                    |
|   ⚡︎ Standup                           | Remaining:   2h                              |
|   󰄰 Design API Schema                 | Estimated:   4h                              |
|  events                              |                                              |
|   ⚡︎ Standup                           |                                              |
|    Design Sync                       | Docs                                         |
|                                       | • Finalize OAuth2 scopes before kickoff.     |
|  projects                            | • See auth-flow.md for sequence notes.       |
|    Backend                           |                                              |
|     󰄰 Setup DB                        |                                              |
|     󰘼 Design API Schema               |                                              |
|       󰄰 Write OpenAPI spec            |                                              |
|       󰄰 Validate payloads             |                                              |
|    Web                               |                                              |
+---------------------------------------+----------------------------------------------+
+--------------------------------------------------------------------------------------+
| j/k: scroll  Ctrl+d/u: page  y: yank  Tab/h: left pane  /: cmd  Esc/q: close         |
+--------------------------------------------------------------------------------------+
```

### Ratatui Layout Constraints
1. **Root (`Direction::Vertical`)**
   - `Constraint::Length(1)` → Top bar (left-aligned mode and sync badges, followed by the parent breadcrumb excluding the selected entity itself, progressively shortened with `…`)
   - `Constraint::Min(0)` → Main workspace (single-pane 100% `Hierarchy` when `PanelMode::Hidden`, 2-pane 40%/60% split when `PanelMode::Details` or `PanelMode::EmbeddedEditor`)
   - `Constraint::Length(3)` → Bottom command/hints box (transient feedback, `Partial` sync warnings, hints when idle; titled input + right-aligned hints when active)
2. **Main Workspace (`Direction::Horizontal`)**
   - When `PanelMode::Hidden`:
     - `Constraint::Percentage(100)` → **Left Pane (Hierarchy)**
   - When `PanelMode::Details` or `PanelMode::EmbeddedEditor`:
     - `Constraint::Percentage(40)` → **Left Pane (Hierarchy)**
     - `Constraint::Percentage(60)` → **Right Pane (Markdown Metadata)**

### Hierarchy icons and completion

An empty icon means there are no unfinished tasks under that row. Projects check their own tasks and those in active events and subprojects at every depth, including collapsed branches. Completed children and their descendants do not count toward a parent's icon.

| Row | With unfinished tasks | Without unfinished tasks |
| --- | --- | --- |
| Project | `` expanded or `` collapsed | `` |
| Event | `` | `⚡︎` |
| Unfinished parent task | `󰘼` | `󰄰` |
| Ongoing task or event outside `Ongoing` | `` | `` |
| Overdue task outside `Overdue` | `󰥕` | `󰥕` |

Task icons take priority in this order — completed `󱤧`, ongoing, overdue, nesting, incomplete. A red `󰥕` replaces the normal task icon without shifting the name. Overdue events keep their event icon. Inside `Overdue` and `Ongoing`, the section identifies the status and the row keeps its normal task or event icon.

Folding uses `TreeRow.has_children`, so rows with completed children stay expandable. Reopening a task with `/done` updates the icons immediately.

`src/app/hierarchy.rs` builds the rows, folds, and section counts in one traversal. Each row carries its icon state in `has_active_tasks`. Only root shortcuts and standalone undated events receive the missing-date marker. Drawing a frame reads the prepared rows. Clock updates rebuild them on the next event start, the second after an inclusive deadline, a backward clock jump, or a date change.

The details pane uses Ratatui's `Paragraph::line_count` with the same inner width and wrapping options as the renderer. This requires the `unstable-rendered-line-info` feature of Ratatui 0.29.

### Ongoing countdowns

Each `Ongoing` row displays a clock before its icon. `TreeRow.scheduled_at` holds the same local timestamp used for sorting, taken from the task’s `due` or the event’s `end`. Rendering subtracts `AppState.now` from that timestamp. The existing clock updates the display every second without a separate timer or a tree rebuild on each tick.

- Positive and zero values use `HH:MM:SS`. Hours can exceed 24.
- A task still marked ongoing after its deadline stays in this section with a red negative clock, such as `-00:05:12`. An event leaves this section one second after its end.
- An ongoing task without a usable deadline shows a dim `--:--:--`.
- A narrow pane hides the clock if there is insufficient room for the icon and four name cells.

### Event Icon Width and Tmux Redraws

The hierarchy reserves **three cells** for an event icon and its padding. Events with unfinished tasks use the filled bolt `` (`U+F0E7`). Events without unfinished tasks use the outlined bolt `⚡︎` (`U+26A1 U+FE0E`). Both event names start at the same column for a given indentation.

**Why the divider shifted.** Opening `/details` or `/edit` redraws the split view. When tmux rebuilds a row from its own grid, it can replace Copitask's absolute cursor moves with relative ones. Depending on its grapheme processing state, foot can advance one or two cells for `⚡︎`. If tmux counts one cell and foot advances two, the name and both pane borders shift one column right. The opposite mismatch shifts them left. A server-wide `U+26A1=1` override only addresses one direction.

**How Copitask draws the bolt.** In [hierarchy.rs](src/ui/hierarchy.rs), Ratatui lays out a two-cell placeholder and a one-cell gap. After selection styling, the renderer marks the placeholder with `PADDED_EVENT_EMPTY_ICON`. In [main.rs](src/main.rs), `SyncCursorBackend` draws that slot in one pass, including the gap only when Ratatui requests a redraw of that cell. The next draw starts at an absolute position.

When `TMUX` is set, `tmux_uses_foot()` runs `tmux display-message -p '#{client_termtype}'` once at startup. If the command succeeds and the result begins with `foot(`, the backend emits `TMUX_FOOT_BOLT` (`U+26A1 U+FE0F U+FE0E`) for the outlined hierarchy icon. On tmux 3.8 and foot 1.29, the first selector (VS16) reserves two cells in both grids. The final selector (VS15) preserves the original outline in foot. This selector combination is specific to those implementations. Other clients and failed detection use the original sequence. Names and notes are unchanged.

**Regression checks.** Run `cargo test tmux_foot_bolt` to check the emitted sequence, padding, label position, and split borders with and without a gap redraw. To check the terminal itself, open `/details` with both bolt styles visible, move the selection, run `refresh-client` at the tmux command prompt, and reopen `/details`. In a 174-column test, the hierarchy's right border stayed at column 70 on all seven event rows with foot's grapheme processing enabled or disabled and with or without the tmux width override.

### Focus & Cursor Indicators
- **Normal mode**: Left pane border highlighted (`Color::Cyan`), bottom border `Color::DarkGray` (right pane hidden or unfocused), default terminal cursor.
- **Details mode**: Right pane border highlighted (`Color::Cyan`), left & bottom borders `Color::DarkGray`, no title text (neither entity name nor `[READ-ONLY]`).
- **Command mode**: Bottom input box border highlighted (`Color::Yellow`), terminal cursor switched to `SteadyBar`.
- **Embedded `$EDITOR` (`/edit`)**: Spawns `$EDITOR` (falling back to `$VISUAL`, then `vim`) inside a PTY (`portable-pty` + `vt100`) rendered directly inside the 60% right-hand panel (`Color::Magenta` border, title ` <name> [<program>] `), keeping the 40% left `Hierarchy` visible. Passes `-c "set number relativenumber"` and `ttimeoutlen=10` for `vim`/`nvim`, using a constant block cursor (`SteadyBlock`) across editor modes to avoid cursor-shape flicker. All keys go strictly to the embedded editor until exit. On live `:w` saves, the left `Hierarchy` reloads and syncs immediately (warning if a duplicate sibling `name:` conflict is detected); on exit (`:wq` / `:q` / `:q!`), only a duplicate name reverts to the last valid name and the right panel switches to read-only `Details` mode (`AppMode::Details`).

---

## 4. Data Model & Markdown Storage

### Entity Hierarchy
- **`Overdue`**: Separate virtual section placed above `Ongoing` and `Today`, listing active (`done: false`, `ongoing: false`) events and event/project tasks/subtasks whose deadline (`end` else `start` for events; `due` for tasks) is strictly before the current local date/time `now` (excluding items inside `done: true` parents). Date-only values default to `23:59:59`, so items due today without an explicit time stay in `Today` until the next day, while same-day items with an explicit time that has already passed move automatically into `Overdue` (refreshed live as the clock advances). Ordered most-recent first (descending by deadline, then case-insensitive `name`). No projects, events, or tasks can be created while `Overdue` (or any item inside it) is selected; `/details`, `/edit`, `/done`, `/ongoing`, and `/del` operate on the underlying entity directly. On startup, the initial selection lands on `Today` so `/project`, `/event`, and `/task` work immediately.
- **`Ongoing`** lists unfinished tasks marked `ongoing: true` and events where `start <= now <= end`. Date-only starts use `00:00:00` and date-only ends use `23:59:59`. Each task has its own ongoing flag. Ongoing items remain under their project or event and are excluded from `Today` and `Overdue`. Completed branches are excluded. Rows sort by deadline ascending (undated last), then by name ignoring case. The blue `` header shows task and event counts. Creation commands are disabled here.
- **`Today`**: Virtual aggregated section listing active (`done: false`), non-ongoing, non-overdue events occurring today and active, non-ongoing, non-overdue event/project tasks or subtasks whose `due` date matches today, interleaved chronologically by time of day (with case-insensitive `name` tie-breaking). Selecting an item in `Today` targets the underlying `Event` or `Task` directly. Items marked `done: true` (or inside a `done: true` event/project/parent task), marked `ongoing: true`, or already in `Overdue` are excluded from `Today`.
- **`events`**: Top-level scheduled events (active undated events interleaved alphabetically with symlink rows for active undated event tasks/subtasks at `depth: 1`, then dated/completed events sorted by date/time relative to `today`). Events can also contain recursive `tasks` and nested `subtasks` (canonical nested copies keep normal styling; sorted at each level by `due` date/time relative to `today` with undated items first).
- **`projects`**: Root-level symlink rows for active undated project events and tasks/subtasks (sorted alphabetically at `depth: 1`), followed by top-level projects (active first, then completed, sorted alphabetically by `name`). Projects can be nested arbitrarily inside other projects (`projects/<parent>/projects/<child>/_project.md`); typing `/project <path>`, `/event <path>`, or `/task <path>` uses shell-style single-level path completion with a minimal `Destination` popup (matching active child names only, formatted as `<name>/`) and inline gray suffix completion, cycled with `Tab`/`Shift+Tab`. Each project contains recursive sub-projects (rendered first), nested **events** (`projects/<path>/events/<slug>.md`, promoted to `<slug>/_event.md` when adding tasks), and recursive `tasks` (canonical nested copies keep normal styling; sorted at each level by completion and date/time relative to `today` with undated items first). Marking a parent project `done: true` excludes its entire nested subtree (including nested events) from `Today`, `Ongoing`, `Overdue`, missing-date symlinks, and header counts.

### Sorting Rules (Relative to `today`)
- **Completion Grouping**: At every level (`events`, `projects`, `tasks`, `subtasks`), active items (`done: false` or omitted) are ordered before completed items (`done: true`).
- **Date/Time Parsing**:
  - **Events**: Missing `start` (empty or unparseable) sorts in the undated bucket regardless of `end`. Otherwise, parse `start`; multi-day events spanning `today` (`start <= today <= end`) use `today` at `00:00` as their effective sort timestamp when `start < today`, or `start` when `start == today`.
  - **Tasks and subtasks** also accept a time-only `due` in `HH:MM` or `HH:MM:SS` format. The app uses the current local date for sorting, section membership, overdue icons, and countdowns. At midnight the same time applies to the new day. The Markdown value stays unchanged. Empty or unparseable values remain undated.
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

### Sync safeguards

The sync manifest records the Drive root folder ID. An absent or changed root stops synchronization before any file transfer or deletion. A legacy manifest with tracked files must match at least one path and Drive file ID before it can adopt a folder. A verified folder can legitimately contain zero files.

The worker groups Drive files by relative path. Repeated listings of the same file count once. If multiple copies have matching nonempty checksums, the local file exists and the manifest identifies a copy, sync uses that ID. It leaves all other copies untouched. Otherwise it skips the path, preserves its manifest entry and continues syncing unrelated paths. A local deletion is deferred whenever multiple copies remain.

The TUI shows `[Partial]` for skipped paths. The CLI reports each path and copy count and exits with an error on partial sync. Compare the files, move extra versions outside the synced folder and retry. An invalid Drive path component or an ambiguous root still pauses the entire pass.

The background worker, login sync and CLI sync hold both a per-store `.sync.lock` and a shared `.drive-sync.lock` next to the Google login configuration. Before creating a Markdown file, sync saves a [pre-generated Drive ID](https://developers.google.com/workspace/drive/api/guides/create-file) in the manifest's `pending_creates` map. Retries reuse that ID. The client rechecks the parent and filename before uploading. Separate devices do not share the local lock, so simultaneous creates can still collide.

After a download, the worker rereads the local file before deciding whether to apply the remote version. When both versions changed, the worker preserves the remote version in a conflict copy and uploads the current local bytes. The manifest records the hash of the bytes transferred. Sync also rechecks the local file before applying a remote deletion.

## 5. Modal State Machine & Keybindings

```rust
pub enum PanelMode {
    Hidden,
    Details,
    EmbeddedEditor,
}

pub enum AppMode {
    Normal,
    Details,
    Command,
    FuzzySearch,
    Edit,
    ConfirmDelete { target: EntityRef, label: String },
}
```

| Mode | Actions | Transitions |
| --- | --- | --- |
| Normal | Navigate with `j` and `k`. Fold with `h`, `l`, or `Enter`. | `/` opens Command, `ff` opens search, and `Tab` focuses an open Details panel. |
| Details | Scroll with `j`, `k`, `Ctrl+d`, `Ctrl+u`, `gg`, or `G`. Yank with `y`. | `Tab` or `h` returns to the hierarchy. `Esc` or `q` closes the panel. `/` opens Command. |
| Command | Cycle suggestions with `Tab` or `Shift+Tab`. Press `Enter` to complete or execute. | `Esc` returns to the previous pane. |
| FuzzySearch | Type a query and cycle results with `Tab` or `Shift+Tab`. | `Enter` jumps to the selection. `Esc` cancels. |
| Edit | All keys go to the configured editor. Saves refresh the hierarchy. | Exiting opens read-only Details with focus on the right. |
| ConfirmDelete | Only `y` or `Y` deletes the selected entity and its children. | `Enter`, `n`, `N`, or `Esc` cancels. |

---

## 6. `/command` CRUD Specification

Commands are entered in the bottom input box in **Command mode**:

| Operation | Command | Target Rules | Behavior |
| :--- | :--- | :--- | :--- |
| **Create** | `/project <names>` | Global (blocked inside `Overdue` and `Ongoing`) | Creates one or more projects (comma-separated, e.g. `/project Backend, Web` or `/project Parent/Sub`). When no `/` is specified, defaults to the currently selected project (or the owning project when a project task/subtask is selected, including via `Today` or missing-date symlinks), or root `projects` otherwise; prefix with `/` (e.g. `/project /Top`) to force root. Expands `projects` (and parent path), selects the last created project, and keeps focus in `Normal` (`PanelMode::Hidden`). Refused with status error if `Overdue`, `Ongoing`, or an item inside either is selected. |
| **Create** | `/event <names>` | Global (blocked inside `Overdue` and `Ongoing`) | Creates one or more events (comma-separated, e.g. `/event Standup, Sync` or `/event Work/Sprint Sync`). When no `/` is specified, defaults to the currently selected project (or the owning project when a project event or task is selected), or root `events/` otherwise; prefix with `/` (e.g. `/event /Solo`) to force root. Expands `events` (or `projects` + parent path), selects the last created event, and keeps focus in `Normal` (`PanelMode::Hidden`). Refused with status error if `Overdue`, `Ongoing`, or an item inside either is selected. |
| **Create** | `/task <names>` | Must have `Today`, an `Event`, `Project`, or `Task` selected (including items viewed via `Today`; blocked inside `Overdue` and `Ongoing`) | Supports comma-separated names (e.g. `/task Setup DB, Auth API`). Every newly created task defaults to `due: YYYY-MM-DD` set to today's local date (end-of-day `23:59:59`, clearable in `/edit`).<br>If `Overdue`, `Ongoing`, or an item inside either is selected → displays `"Cannot create projects, events, or tasks in Overdue"` (or `Ongoing`).<br>If `Today` header is selected → ensures an `Inbox` project exists and creates task(s) under it.<br>If an `Event` or `Project` is selected (including via `Today`) → adds sibling top-level tasks under it (promoting flat `events/<slug>.md` to `events/<slug>/_event.md` when needed).<br>If a `Task`/`Subtask` is selected (including via `Today` or missing-date symlinks) → adds sibling nested subtasks under it.<br>Otherwise → displays `"Select Today, an event, project, or task first"` in the status bar.<br>Selects the last created task (under `Today` when invoked from `Today`) and keeps focus in `Normal` (`PanelMode::Hidden`). |
| **Read** | `/details` | Any selected entity (or section) | Opens the right-sided panel (`PanelMode::Details`) in **Read-Only** mode (40%/60% split) while keeping focus on Left Hierarchy (`AppMode::Normal`) for live browsing (`Tab` switches focus to the right panel). |
| **Update** | `/edit` | Any selected entity | Spawns `$EDITOR` (falling back to `$VISUAL`, then `vim`) inside a PTY rendered in the right-hand panel (`40% / 60%` split). All keys go strictly to the editor until it exits; live `:w` saves refresh the left `Hierarchy` immediately, duplicate sibling `name:` renames revert on exit, and the right panel switches to read-only `Details` mode. |
| **Update / Complete** | `/done` | Any selected entity (not root section headers `Today`, `Ongoing`, `Overdue`, `events`, `projects`) | Sets `done: true` (and clears `ongoing: false`) in the entity's YAML frontmatter (or toggles back to `done: false` if already done), excludes completed items from `Today`, `Ongoing`, and `Overdue`, sorts them after active siblings, styles them dimmed/crossed-out in `Hierarchy`, and reloads the tree immediately without confirmation. |
| **Update / Ongoing** | `/ongoing` | Any selected `Task` or `Subtask` (events are automatically time-derived) | Sets `ongoing: true` (and clears `done: false`) in the task's YAML frontmatter (or toggles back to `ongoing: false` if already ongoing). Events enter `Ongoing` automatically while `start <= now <= end` (manual `/ongoing` on an event displays a status message). Keeps default leading icons inside `Ongoing`, and shows a blue `\u{f28d}` with unfinished child tasks or `\u{eba5}` otherwise under other sections; reloads immediately without confirmation. |
| **Delete** | `/del` | Any selected entity (not root section headers `Today`, `Ongoing`, `Overdue`, `events`, `projects`) | Enters `ConfirmDelete` (`Delete "<name>"? [y/N]`). Only `y` or `Y` confirms. `Enter` cancels. Confirmation removes the entity (and nested subtasks if any) from disk, closes the right panel if open (`PanelMode::Hidden`), moves selection to the adjacent sibling/parent, and returns to `Normal`. |
| **Cloud Auth** | `/login` / `/logout` | Global | Starts interactive browser Google Drive OAuth sign-in (`/login`) or clears saved tokens (`/logout`); syncing runs implicitly in the background when signed in. |
| **App Update** | `/update` | Global | Rebuilds/reinstalls `copitask` from `main` and restarts (also triggered via the startup `Update Available` pop-up notification when `main` has newer commits, or `copitask update` from CLI). |

> **Note on `Today`, `Ongoing` & `Overdue`**: Completing (`/done`), toggling ongoing (`/ongoing`), editing (`/edit`), or deleting (`/del`) an item while selected under `Today`, `Ongoing`, or `Overdue` operates on the underlying `Event` or `Task` so there is a single source of truth. Saving an edit or toggling `/done` / `/ongoing` that changes `name`, `due`, `start`, `end`, `ongoing`, or `done` immediately re-sorts the tree and updates `Today`, `Ongoing`, and `Overdue` membership.

---

## 7. Rust Module Structure

```text
src/
├── main.rs          # CLI flags/subcommands, data-dir resolution, terminal cursor & setup/teardown, event loop
├── app.rs           # AppState, input handling, editor lifecycle, sync and update hooks
├── app/
│   ├── creation.rs  # Destination resolution, batch validation, creation and selection
│   └── hierarchy.rs # Visible rows, virtual sections, summaries, icons and clock transitions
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
    ├── mod.rs       # Root Ratatui layout (top breadcrumb bar, workspace, status bar, command box, popup)
    ├── hierarchy.rs # Tree renderer with status icons and Ongoing countdowns
    ├── markdown.rs  # Right pane /details and embedded terminal renderer
    └── command.rs   # Bottom input box & command autocomplete overlay
```

---

## 8. Implementation Milestones

1. **Scaffold & Data Layer**: Initialize Cargo project, define `Event`/`Project`/`Task` models, Markdown frontmatter parser/serializer, and disk storage.
2. **Read-Only TUI Shell**: Implement `AppState`, flattened `Hierarchy` tree, `j`/`k`/`h`/`l` Normal mode navigation, and right-pane `/details` Markdown rendering.
3. **Command Bar & CRUD**: Implement `/` Command mode, parser, autocomplete popup, `/project`, `/event`, `/task`, `/details`, `/done`, and `/del` confirmation flow.
4. **Embedded editor** runs the user's configured terminal editor in the right pane. Live saves refresh the hierarchy. A duplicate rename restores only the conflicting name on exit.
5. **Regression tests** cover nested tasks, completion and reopening, delete cancellation, countdowns, time-only deadlines, midnight transitions, wrapped scrolling, batch validation, editor saves, and simulated Drive sync.

---

### Project Empty Icon With Unfinished Events

- **`src/app/hierarchy.rs`:** Updated `project()` so unfinished events (`!event.done`) count toward a project's `has_active_tasks`, ensuring the empty folder icon (`\u{f114}`) only displays when a project has no tasks/events or all of its tasks and events are completed (keeping each event row's own icon based on its unfinished tasks).
- **`src/ui/mod.rs`:** Updated `hierarchy_icons_follow_the_last_unfinished_task` to cover unfinished events with all-done tasks, completing the event, and a project containing only an unfinished empty event.
