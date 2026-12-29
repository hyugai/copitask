# copitask

A Vim-style Terminal UI (TUI) task and event manager built in Rust with [Ratatui](https://ratatui.rs/), storing every event, project, task, and subtask as plain Markdown files with YAML frontmatter.

## Features

- **Hierarchical Tree (`Hierarchy`)** (all sections start collapsed; hybrid relative line numbers with `<number>j`/`<number>k` and `<number>G` navigation; `ff` fuzzy search using the bottom command input box over a dimmed backdrop with live results right above it and `Tab`/`Shift+Tab` cycling; Nerd Font entity icons, no fold triangles):
  - `Overdue` lists unfinished items past their deadline, most recent first. Elsewhere in the tree, a red `󰥕` replaces an overdue task's usual icon.
  - `Ongoing` shows tasks marked with `/ongoing` and events in progress. A live countdown before each icon shows time until the task is due or the event ends. A red negative time means the task is past due. A dim `--:--:--` means the task has no usable deadline. In narrow panes the clock hides to keep names visible.
  - `Today` lists the remaining events and tasks for today in chronological order.
  - Newly created tasks (`/task`) default to today's local date (`due: YYYY-MM-DD`, end-of-day `23:59:59`). A task with `due: 14:30` or `due: 14:30:15` uses today's local date. The time applies to the new day at midnight. Include a date for a fixed deadline, such as `due: 2026-12-17 14:30`. A date alone means 23:59:59. Leave `due` blank to keep the task undated.
  - `events`: Scheduled events sorted relative to today (`` with unfinished tasks / `⚡︎` otherwise; active events missing `start` interleaved A–Z at root level with symlink rows for active undated event tasks/subtasks, then today & upcoming ascending, past most-recent first), with a red inline `(󰚒 : <count>)` missing-date summary and red foreground + `` marker on the root-level undated items only.
  - `projects`: Root-level symlink rows for active undated project events and tasks/subtasks (sorted A–Z, red foreground + `` marker), followed by alphabetical projects—which can contain nested sub-projects, project-nested `event`s (via `/event`), and arbitrarily nested tasks/subtasks (`` open / `` closed / `` empty; tasks `󰄰` undone / `󱤧` done; canonical nested copies stay unflagged), with a red inline `(󰚒 : <count>)` missing-date summary.
  - Projects, events, and parent tasks show their empty icons when all tasks underneath are done. Projects include tasks in nested events and subprojects. You can still expand these rows and reopen completed tasks with `/done`.
- **On-Demand Right Panel**:
  - Starts hidden so `Hierarchy` uses full width (`100%`).
  - `/details` opens the read-only Markdown view (`40% / 60%` split) while keeping left-pane browsing active (`Tab` switches focus between left `Hierarchy` and right `Details` for scrolling and `y` yanking; `Esc` closes the panel).
  - `/edit` spawns `$EDITOR` (falling back to `$VISUAL`, then `vim`) directly inside the right-hand panel via an embedded PTY, keeping the left `Hierarchy` visible (live-reloads on `:w` and switches to read-only `Details` mode on exit).
  - Your editor handles keybindings, saving, and undo. If a rename duplicates a sibling's name, exiting the editor restores the last accepted name and keeps your other edits.
- **`/command` Mode with Autocomplete & Batch Create**:
  - Typing a prefix like `/de` highlights the selected match (`/details`); use `Tab`/`Shift+Tab` to cycle suggestions, press `Enter` to complete `/details `, and press `Enter` again to confirm.
  - When typing `/project <path>`, a minimal **Destination** popup shows single-level matching child projects (`<name>/`) with inline completion and `Tab`/`Shift+Tab` cycling; `Enter` selects the match (`<name>/`) without creating yet, and `Enter` with no match creates the project (at root when there is no `/`, or inside the specified parent path).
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
2. Initializes the local store at `$XDG_DATA_HOME/copitask` (default `~/.local/share/copitask`, creating `events/` and `projects/` if absent).

Make sure `~/.cargo/bin` is in your `PATH`.

## Tmux Configuration

If event names and pane borders shift one column left on rows with `⚡︎` when you open `/details` or `/edit`, tmux and your terminal may disagree about the icon's width. In our tests, tmux 3.8 counted two cells and `foot` 1.29 counted one.

To keep the columns aligned in `foot`, add this line to your active tmux configuration file. No changes to `foot` are needed.

```tmux
set-option -sa codepoint-widths 'U+26A1=1'
```

The override applies to all clients on the tmux server and also affects plain `⚡` without the text-style selector.

Reload the file you edited, then restart Copitask.

| Configuration file | Reload command |
| --- | --- |
| `~/.tmux.conf` | `tmux source-file ~/.tmux.conf` |
| `~/.config/tmux/tmux.conf` | `tmux source-file ~/.config/tmux/tmux.conf` |

## CLI Usage

```text
copitask [--data-dir <PATH>]
copitask [--data-dir <PATH>] login | logout | sync | update
copitask -V | --version
copitask -h | --help
```

Data directory resolution order:
1. `--data-dir <PATH>` / `--data-dir=<PATH>`
2. `COPITASK_DATA_DIR` environment variable
3. Local `./.copitask` if it exists in the current working directory
4. `$XDG_DATA_HOME/copitask` or `~/.local/share/copitask` (auto-created if missing)

## Google Drive Auto-Sync (with Local Fallback)

Tasks and events are stored locally outside this repository (default `$XDG_DATA_HOME/copitask` or `~/.local/share/copitask`) and automatically synced with a `copitask/` folder in Google Drive when signed in.

### 1. Create Google Cloud OAuth Credentials

1. **Create a Google Cloud Project:**
   - Open [Google Cloud Console](https://console.cloud.google.com/).
   - Click the project dropdown in the top bar → **New Project**, enter a name (e.g., `copitask`), click **Create**, and select the newly created project.
2. **Enable Google Drive API:**
   - Go to **APIs & Services → Library**, search for **Google Drive API**, and click **Enable**.
3. **Configure OAuth Consent Screen & Add Yourself as a Tester:**
   - Open **Google Auth platform** (or **APIs & Services → OAuth consent screen**) and click **Get Started** if prompted:
     - Set **App name** (e.g., `copitask`) and **User support email**.
     - Set **Audience** to **External**, enter your contact email, and click **Create**.
   - Go to **Audience** in the left sidebar → under **Test users**, click **+ Add users**, add your Gmail address, and save *(required while the app is in Testing mode so Google allows sign-in)*.
   - *(Optional)* Under **Data Access → Add or remove scopes**, include `https://www.googleapis.com/auth/drive.file`.
   - *(Recommended to avoid 7-day token expiration)* While **Publishing status** is **Testing**, Google expires refresh tokens after 7 days. To keep sign-in active long-term, fill in the 3 **App domain** URLs under **Branding** (e.g., `https://github.com/hyugai/copitask`, `https://github.com/hyugai/copitask#privacy`, and `https://github.com/hyugai/copitask#terms`), save, then go to **Audience → Publish app → Confirm** to switch to **In production**. (Google verification is not required for personal use.)
4. **Create a Desktop OAuth Client:**
   - Go to **Clients → Create Client** (or **APIs & Services → Credentials → + Create Credentials → OAuth client ID**).
   - Set **Application type** to **Desktop app** *(required so Google accepts the local `http://127.0.0.1:<port>/callback` redirect)* and click **Create**.
   - Copy the **Client ID** (`.apps.googleusercontent.com`) and **Client Secret**.

### 2. Configure `copitask` & Sign In

Choose any of the following ways to provide your OAuth credentials:

- **Option A — Interactive setup (recommended):**
  Run `copitask login` in your terminal. When no client config exists yet, `copitask` prompts for your **Client ID** and **Client Secret**, saves them to `~/.config/copitask/gdrive_client.json` (`0600`), and opens your web browser to sign in:
  ```bash
  copitask login
  ```
- **Option B — Pre-configured JSON file:**
  Save your credentials to `$XDG_CONFIG_HOME/copitask/gdrive_client.json` (`~/.config/copitask/gdrive_client.json`), then run `copitask login` (or `/login` in Command mode):
  ```json
  {
    "client_id": "YOUR_CLIENT_ID.apps.googleusercontent.com",
    "client_secret": "YOUR_CLIENT_SECRET"
  }
  ```
- **Option C — Environment variables** *(overrides `gdrive_client.json`)*:
  ```bash
  export COPITASK_GDRIVE_CLIENT_ID="YOUR_CLIENT_ID.apps.googleusercontent.com"
  export COPITASK_GDRIVE_CLIENT_SECRET="YOUR_CLIENT_SECRET"
  copitask login
  ```

OAuth tokens are saved locally at `$XDG_CONFIG_HOME/copitask/gdrive_tokens.json` (`0600`), and sync state is tracked in `.sync_manifest.json` inside your data directory.

### 3. How Implicit Auto-Sync & Fallback Work
- **Automatic triggers**: Once signed in, `copitask` syncs implicitly on startup, ~1.5s after local mutations (`/project`, `/event`, `/task`, `/done`, `/del`, `:w`/`:wq`/`Ctrl+S`), every 60s in the background, and on quit (`copitask sync` also triggers a one-off CLI sync; `copitask logout` or `/logout` signs out).
- **Local fallback**: If not signed in or offline, `copitask` runs normally on local storage (`[Local]` or `[Offline]` in the status bar; `[GDrive]` / `[Syncing]` when connected) and pushes pending changes once reconnected.
- **Concurrent edits.** If you save locally while Drive downloads a different version, copitask keeps your edit and saves the remote version alongside it as `<slug>.conflict-<timestamp>.md`.

### When Drive has several files with the same name

Copitask can keep using a file it already tracks when all copies at that path have the same nonempty checksum and the local file still exists. It leaves the other copies untouched. If the copies disagree, the tracked file is unclear, or the local file is missing, Copitask skips that path and syncs the rest.

The TUI shows `[Partial]` with the affected path and copy count. The `copitask sync` command lists every skipped path and returns a nonzero exit code. Compare the copies, keep the intended version in place, and move the others to a recovery folder outside `copitask/` in Drive. The next sync checks the path again.

Local stores using the same login configuration take turns syncing. Each new upload reuses its reserved Drive ID after an interrupted request. Independent devices can still create same-name files simultaneously.

### When sync pauses

Each data directory remembers its Drive folder ID. If that folder is missing or you switch to a different folder or account, sync pauses and leaves your local files intact. Restore the original `copitask` folder to the root of the original account and run `copitask sync` to retry. For another account, use a separate data directory with `--data-dir`.

On the first sync after upgrading an older manifest, copitask checks for a previously synced file with the same path and Drive ID. If none remain, sync pauses so you can verify both copies. Deleting individual files inside a verified folder still propagates, even if you delete the last file.

## Keybindings & Commands

### Navigation & Panes
| Mode | Keys | Action |
| :--- | :--- | :--- |
| **`Normal`** (Hierarchy) | `j` / `k`, `Up` / `Down` | Move selection (live-updates open `/details`) |
| | `h` / `l`, `Left` / `Right`, `Enter` | Collapse / expand node |
| | `gg` / `G` | Jump to top / bottom |
| | `Ctrl+d` / `Ctrl+u`, `Tab` | Scroll open `/details` / focus right pane |
| | `Esc` | Close open `/details` panel |
| | `/` | Enter Command mode |
| | `q` | Quit |
| **`Details`** (Read-Only) | `j` / `k`, `Ctrl+d` / `Ctrl+u` | Scroll 1 line / 5 lines |
| | `gg` / `G` | Jump to top / bottom |
| | `y` | Yank document Markdown |
| | `Tab`, `h`, `Left` | Focus left `Hierarchy` (keep panel open) |
| | `/` | Enter Command mode |
| | `Esc` or `q` | Close right panel |
| **`Edit`** | Editor shortcuts | Keys go to `$EDITOR`. Exit the editor to return to `Details`. |
| **`Command`** | `Tab` / `Shift+Tab` | Cycle through suggestions |
| | `Enter` | Complete partial prefix + space, or run command |
| | `Esc` | Cancel |

### `/command` Reference
| Command | Description |
| :--- | :--- |
| `/project <names>` | Create one or more projects (comma-separated) |
| `/event <names>` | Create one or more events (at root `events/`, inside selected project, or via `<project>/<name>`) |
| `/task <names>` | Create task(s) under `Today` (`Inbox`, due today), selected event/project, or subtask(s) under selected task |
| `/details` | Open read-only Markdown right panel (browse left, `Tab` to focus right) |
| `/edit` | Open selected entity's Markdown file in embedded `$EDITOR` (default `vim`) inside the right panel |
| `/done` | Toggle `done: true` / `done: false` in entity frontmatter (excludes from `Today`/`Ongoing`/`Overdue`) |
| `/ongoing` | Toggle `ongoing: true` / `ongoing: false` on selected task (events enter `Ongoing` automatically when `start <= now <= end`) |
| `/del` | Delete the selected entity and its children. Press `y` to confirm or `Enter`, `n`, or `Esc` to cancel. |
| `/login` | Sign in to Google Drive for implicit auto-sync |
| `/logout` | Sign out of Google Drive (keeps local storage) |
| `/update` | Update `copitask` from `main` branch and restart |

## Updating `copitask`

`copitask` checks the `main` branch in the background when launching the TUI:
- If a newer commit is available on `main`, a **pop-up notification** appears (`[Enter / u]` to update & restart, `[Esc / d]` to dismiss).
- You can also update anytime from the terminal with `copitask update` (or `/update` in Command mode).

## Privacy

`copitask` is a local-first personal tool. It has no backend server and does not collect, sell, or share any user data.

- When you opt in to Google Drive sync (`copitask login`), `copitask` requests only the `https://www.googleapis.com/auth/drive.file` scope to read and write files it creates in your own Google Drive `copitask/` folder.
- OAuth credentials and tokens are stored locally on your machine under `~/.config/copitask/` (`0600`) and are never transmitted anywhere other than Google's OAuth and Drive APIs.
- To revoke access at any time, run `copitask logout` (or `/logout`) and remove the app from your Google Account's third-party access settings.

## Terms

`copitask` is provided for personal use "as is", without warranty of any kind. You are responsible for keeping backups of your local Markdown files and managing your own Google Cloud OAuth credentials.
