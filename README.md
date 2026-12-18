# copitask

A Vim-style Terminal UI (TUI) task and event manager built in Rust with [Ratatui](https://ratatui.rs/), storing every event, project, task, and subtask as plain Markdown files with YAML frontmatter.

## Features

- **Hierarchical Tree (`Hierarchy`)**:
  - `today`: Events occurring today and tasks/subtasks due today, interleaved chronologically by time of day.
  - `events`: Scheduled events sorted relative to today (today & upcoming ascending, past most-recent first, undated last), also supporting nested tasks and subtasks.
  - `projects`: Alphabetical projects containing arbitrarily nested tasks and subtasks, sorted at each level by `due` date/time relative to today.
- **On-Demand Right Panel**:
  - Starts hidden so `Hierarchy` uses full width (`100%`).
  - `/details` opens the read-only Markdown view (`40% / 60%` split) while keeping left-pane browsing active (`Tab` switches focus between left `Hierarchy` and right `Details` for scrolling and `y` yanking; `Esc` closes the panel).
  - `/edit` opens the built-in Vim modal editor (`VimNormal` block cursor, `VimInsert` thin vertical bar cursor, `:w`, `:q`, `:q!`, `:wq`, `Ctrl+S`).
- **Vim Yank & Paste**:
  - Linewise (`yy`, `Y`, `dd`) pastes as full lines below/above (`p` / `P`).
  - Inline (`yw`, `y$`, `y0`, `x`) pastes inline after/before the cursor (`p` / `P`).
- **`/command` Mode with Autocomplete & Batch Create**:
  - Typing a prefix like `/de` highlights the longest match (`/details`); pressing `Enter` completes `/details ` and pressing `Enter` again confirms.
  - Create multiple items at once using commas (e.g., `/task Setup DB, Auth API, Write Tests`).

## Installation (Global Command)

Requires Rust & Cargo ([rustup.rs](https://rustup.rs)).

```bash
git clone git@github.com:hyugai/copitask.git
cd copitask
./install.sh
```

`./install.sh`:
1. Installs the `copitask` binary to `~/.cargo/bin/copitask` via `cargo install --path .`.
2. Symlinks `~/.local/share/copitask` (or `$XDG_DATA_HOME/copitask`) to `./.copitask` inside the cloned repository so running `copitask` from any directory shares the same Git-tracked store.

Make sure `~/.cargo/bin` is in your `PATH`.

## CLI Usage

```text
copitask [--data-dir <PATH>]
copitask -V | --version
copitask -h | --help
```

Data directory resolution order:
1. `--data-dir <PATH>` / `--data-dir=<PATH>`
2. `COPITASK_DATA_DIR` environment variable
3. Local `./.copitask` if it exists in the current working directory
4. `$XDG_DATA_HOME/copitask` or `~/.local/share/copitask`

## Syncing Data Across Machines

Because `./.copitask/` is tracked in this repository:

```bash
# Pull updates from another machine
git pull

# Save changes made on this machine
git add .copitask && git commit -m "Update tasks/events" && git push
```

## Keybindings & Commands

### Navigation & Panes
| Mode | Keys | Action |
| :--- | :--- | :--- |
| **`Normal`** (Hierarchy) | `j` / `k`, `Up` / `Down` | Move selection (live-updates open `/details`) |
| | `h` / `l`, `Left` / `Right`, `Enter` | Collapse / expand node |
| | `gg` / `G` | Jump to top / bottom |
| | `Ctrl+d` / `Ctrl+u`, `Tab` | Scroll open `/details` / focus right pane |
| | `Esc` | Close open `/details` panel |
| | `/` or `:` | Enter Command mode |
| | `q` | Quit |
| **`Details`** (Read-Only) | `j` / `k`, `Ctrl+d` / `Ctrl+u` | Scroll 1 line / 5 lines |
| | `gg` / `G` | Jump to top / bottom |
| | `y` | Yank document Markdown |
| | `Tab`, `h`, `Left` | Focus left `Hierarchy` (keep panel open) |
| | `/` or `:` | Enter Command mode |
| | `Esc` or `q` | Close right panel |
| **`Edit (VimNormal)`** | `h`/`j`/`k`/`l`, `w`/`b`, `0`/`$`, `gg`/`G` | Motions |
| | `i`/`a`/`I`/`A`/`o`/`O`, `s`/`S` | Enter `VimInsert` (`s`/`S` substitutes char/line) |
| | `v` / `V` | Enter Visual / Visual-Line selection (`y`, `d`/`x`, `c`/`s`, `o`, `Esc`) |
| | `x`, `X`, `D`, `d{w,b,$,0,d,j,k,G,gg}`, `u` | Delete chars, ranges, or lines; undo |
| | `yy`/`Y`, `yw`/`yb`/`y$`/`y0`, `p`/`P` | Yank & paste (linewise or inline) |
| | `Ctrl+S` | Quick save |
| | `:` | Enter `VimCommand` (`:w`, `:q`, `:q!`, `:wq`, `:[%]s/old/new/[g]`) |
| **`Command`** | `Tab` | Complete top match + space |
| | `Enter` | Complete partial prefix + space, or run command |
| | `Esc` | Cancel |

### `/command` Reference
| Command | Description |
| :--- | :--- |
| `/project <names>` | Create one or more projects (comma-separated) |
| `/event <names>` | Create one or more events (comma-separated) |
| `/task <names>` | Create task(s) under selected event or project, or subtask(s) under selected task |
| `/details` | Open read-only Markdown right panel (browse left, `Tab` to focus right) |
| `/edit` | Open & focus right-pane Vim editor on selected entity |
| `/done` | Toggle `done: true` / `done: false` in entity frontmatter (excludes from `today`) |
| `/del` | Delete selected entity (with confirmation) |
