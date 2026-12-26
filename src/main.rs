mod app;
mod commands;
mod embedded_editor;
mod model;
mod storage;
mod sync;
mod ui;
mod update;

use std::env;
use std::io::{self, Stdout, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use crossterm::cursor::SetCursorStyle;
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::app::{AppMode, AppState};
use crate::storage::Storage;

struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl TerminalGuard {
    fn new() -> Result<Self> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let terminal = Terminal::new(backend)?;
        Ok(Self { terminal })
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(
            self.terminal.backend_mut(),
            SetCursorStyle::DefaultUserShape,
            LeaveAlternateScreen
        );
        let _ = self.terminal.show_cursor();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CursorShape {
    Default,
    Block,
    Bar,
}

impl CursorShape {
    fn to_crossterm(self) -> SetCursorStyle {
        match self {
            CursorShape::Default => SetCursorStyle::DefaultUserShape,
            CursorShape::Block => SetCursorStyle::SteadyBlock,
            CursorShape::Bar => SetCursorStyle::SteadyBar,
        }
    }
}

fn desired_cursor_shape(app: &AppState) -> CursorShape {
    match app.mode {
        AppMode::Command | AppMode::FuzzySearch => CursorShape::Bar,
        AppMode::Edit => CursorShape::Block,
        _ => CursorShape::Default,
    }
}

fn resolve_data_dir(args: &[String]) -> Option<PathBuf> {
    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_data_dir_with(
        args,
        &cwd,
        env::var("COPITASK_DATA_DIR").ok().as_deref(),
        env::var("XDG_DATA_HOME").ok().as_deref(),
        env::var("HOME").ok().as_deref(),
    )
}

fn resolve_data_dir_with(
    args: &[String],
    cwd: &Path,
    copitask_data_dir: Option<&str>,
    xdg_data_home: Option<&str>,
    home: Option<&str>,
) -> Option<PathBuf> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "-h" || arg == "--help" {
            println!(
                "copitask {} - Vim-style TUI task & event manager\n\nUsage:\n  copitask [--data-dir <PATH>] [login | logout | sync | update]\n\nOptions:\n  --data-dir <PATH>  Override data directory (default: $XDG_DATA_HOME/copitask or ~/.local/share/copitask)\n  -V, --version      Print version\n  -h, --help         Print help\n\nSubcommands:\n  login              Sign in to Google Drive for implicit auto-sync\n  logout             Sign out of Google Drive\n  sync               Run one immediate Google Drive sync pass\n  update             Update copitask from the main branch and reinstall\n\nKeys:\n  j/k      Move selection\n  h/l      Collapse / expand\n  /        Command mode (/project, /event, /task, /details, /edit, /done, /del, /login, /logout, /update)\n  q        Quit",
                env!("CARGO_PKG_VERSION")
            );
            return None;
        }
        if arg == "-V" || arg == "--version" {
            let commit = update::build_commit();
            if commit.is_empty() {
                println!("copitask {}", env!("CARGO_PKG_VERSION"));
            } else {
                println!(
                    "copitask {} ({})",
                    env!("CARGO_PKG_VERSION"),
                    update::short_sha(commit)
                );
            }
            return None;
        }
        if arg == "--data-dir" {
            if let Some(val) = iter.next() {
                return Some(PathBuf::from(val));
            }
        } else if let Some(val) = arg.strip_prefix("--data-dir=") {
            return Some(PathBuf::from(val));
        }
    }
    if let Some(env_dir) = copitask_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(env_dir));
    }
    let local_dir = cwd.join(".copitask");
    if local_dir.is_dir() {
        return Some(local_dir);
    }
    if let Some(xdg) = xdg_data_home.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(xdg).join("copitask"));
    }
    if let Some(home_dir) = home.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(
            PathBuf::from(home_dir)
                .join(".local")
                .join("share")
                .join("copitask"),
        );
    }
    Some(local_dir)
}

fn cli_subcommand(args: &[String]) -> Option<&str> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--data-dir" {
            let _ = iter.next();
            continue;
        }
        if arg.starts_with("--data-dir=") || arg.starts_with('-') {
            continue;
        }
        return Some(arg.as_str());
    }
    None
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let Some(data_dir) = resolve_data_dir(&args) else {
        return Ok(());
    };

    match cli_subcommand(&args) {
        Some("login") => return sync::cli_login(&data_dir),
        Some("logout") => return sync::cli_logout(),
        Some("sync") => {
            let storage = Storage::new(data_dir.clone());
            storage.ensure_dirs()?;
            let stats = sync::cli_sync(&data_dir)?;
            println!(
                "Synced with Google Drive (pulled: {}, pushed: {}, conflicts: {}).",
                stats.pulled, stats.pushed, stats.conflicts
            );
            return Ok(());
        }
        Some("update") => return update::run_update(),
        Some(other) => anyhow::bail!("Unknown subcommand: {other} (run `copitask --help`)"),
        None => {}
    }

    let storage = Storage::new(data_dir);
    let mut app = AppState::load(storage)?;
    app.start_auto_sync();
    app.start_update_check();

    let mut guard = TerminalGuard::new()?;
    let mut last_cursor_shape: Option<CursorShape> = None;

    while !app.should_quit {
        app.refresh_clock();
        app.poll_sync_events();
        app.poll_update_check();
        app.poll_embedded_editor();
        // Synchronized update (DEC 2026) commits new cells, cursor position, and cursor shape atomically.
        let _ = write!(guard.terminal.backend_mut(), "\x1b[?2026h");
        guard.terminal.draw(|frame| ui::render(frame, &mut app))?;
        let shape = desired_cursor_shape(&app);
        if last_cursor_shape != Some(shape) {
            execute!(guard.terminal.backend_mut(), shape.to_crossterm())?;
            last_cursor_shape = Some(shape);
        }
        let _ = write!(guard.terminal.backend_mut(), "\x1b[?2026l");
        let _ = guard.terminal.backend_mut().flush();

        let poll_ms = if app.embedded_editor.is_some() { 16 } else { 100 };
        if event::poll(Duration::from_millis(poll_ms))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            app.handle_key(key);
        }

        if let Some((entity, path)) = app.pending_edit.take() {
            let term_size = guard.terminal.size()?;
            let rows = term_size.height.saturating_sub(6).max(1);
            let cols = ((term_size.width as u32 * 60) / 100).saturating_sub(2).max(1) as u16;
            app.start_embedded_editor(entity, path, rows, cols);
        }
    }

    let should_bg_sync = app
        .sync
        .request_shutdown_for_exit(app.sync_status == sync::SyncStatus::Syncing, &app.sync_status);
    let should_update = app.pending_update;
    let sync_data_dir = app.storage.root().to_path_buf();
    drop(guard);

    if should_bg_sync {
        sync::spawn_detached_sync(&sync_data_dir);
    }

    if should_update {
        update::run_update()?;
        update::restart_after_update(&args)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_style_selection() {
        let tmp = std::env::temp_dir().join(format!("copitask_cursor_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let mut app = AppState::load(Storage::new(tmp.clone())).unwrap();
        assert_eq!(desired_cursor_shape(&app), CursorShape::Default);
        app.mode = AppMode::Command;
        assert_eq!(desired_cursor_shape(&app), CursorShape::Bar);
        app.mode = AppMode::FuzzySearch;
        assert_eq!(desired_cursor_shape(&app), CursorShape::Bar);
        app.mode = AppMode::Edit;
        assert_eq!(desired_cursor_shape(&app), CursorShape::Block);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resolves_data_dir_with_cli_env_local_and_global_fallback() {
        let tmp = std::env::temp_dir().join(format!("copitask_main_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        // Help & version exit without returning a data dir
        assert_eq!(
            resolve_data_dir_with(&["--help".into()], &tmp, None, None, Some("/home/u")),
            None
        );
        assert_eq!(
            resolve_data_dir_with(&["-V".into()], &tmp, None, None, Some("/home/u")),
            None
        );

        // No local .copitask -> XDG_DATA_HOME or HOME/.local/share/copitask
        assert_eq!(
            resolve_data_dir_with(&[], &tmp, None, Some("/xdg/data"), Some("/home/u")),
            Some(PathBuf::from("/xdg/data/copitask"))
        );
        assert_eq!(
            resolve_data_dir_with(&[], &tmp, None, None, Some("/home/u")),
            Some(PathBuf::from("/home/u/.local/share/copitask"))
        );

        // Local .copitask present -> prefers local .copitask over global XDG fallback
        std::fs::create_dir_all(tmp.join(".copitask")).unwrap();
        assert_eq!(
            resolve_data_dir_with(&[], &tmp, None, Some("/xdg/data"), Some("/home/u")),
            Some(tmp.join(".copitask"))
        );

        // COPITASK_DATA_DIR overrides local .copitask
        assert_eq!(
            resolve_data_dir_with(&[], &tmp, Some("/custom/env"), None, Some("/home/u")),
            Some(PathBuf::from("/custom/env"))
        );

        // --data-dir overrides COPITASK_DATA_DIR
        assert_eq!(
            resolve_data_dir_with(
                &["--data-dir".into(), "/cli/path".into()],
                &tmp,
                Some("/custom/env"),
                None,
                Some("/home/u")
            ),
            Some(PathBuf::from("/cli/path"))
        );
        assert_eq!(
            resolve_data_dir_with(
                &["--data-dir=/cli/eq".into()],
                &tmp,
                Some("/custom/env"),
                None,
                Some("/home/u")
            ),
            Some(PathBuf::from("/cli/eq"))
        );

        assert_eq!(cli_subcommand(&["--data-dir".into(), "/p".into(), "login".into()]), Some("login"));
        assert_eq!(cli_subcommand(&["sync".into()]), Some("sync"));
        assert_eq!(cli_subcommand(&["update".into()]), Some("update"));
        assert_eq!(cli_subcommand(&["--data-dir=/p".into()]), None);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
