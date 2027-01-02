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
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};

use crate::app::{AppMode, AppState, CommandInputMode, PanelMode};
use crate::storage::Storage;
use crate::ui::hierarchy::PADDED_EVENT_EMPTY_ICON;

// tmux rebuilds whole lines on refresh, discarding our absolute cursor moves.
// In tmux 3.8 + foot 1.29, VS16 reserves two columns in both grids and the
// final VS15 selects the same outlined text glyph in foot. Keep this
// implementation-specific sequence out of UI text and other terminals.
const TMUX_FOOT_BOLT: &str = "\u{26a1}\u{fe0f}\u{fe0e}";

fn tmux_uses_foot() -> bool {
    env::var_os("TMUX").is_some()
        && std::process::Command::new("tmux")
            .args(["display-message", "-p", "#{client_termtype}"])
            .output()
            .is_ok_and(|output| output.status.success() && output.stdout.starts_with(b"foot("))
}

fn needs_cursor_resync_after(sym: &str) -> bool {
    !sym.is_ascii()
        && !sym
            .chars()
            .all(|c| matches!(c, '\u{2500}'..='\u{257F}'))
}

/// Wraps `CrosstermBackend` to force an explicit `MoveTo(x, y)` after any non-ASCII glyph
/// (such as `⚡︎` or Nerd Font icons) and at the left/right panel split boundary, preventing
/// terminal width disagreements (e.g. in `foot`) from drifting subsequent columns.
struct SyncCursorBackend<W: Write> {
    inner: CrosstermBackend<W>,
    split_x: Option<u16>,
    tmux_foot: bool,
}

impl<W: Write> SyncCursorBackend<W> {
    fn new(writer: W) -> Self {
        Self {
            inner: CrosstermBackend::new(writer),
            split_x: None,
            tmux_foot: false,
        }
    }
}

impl<W: Write> Write for SyncCursorBackend<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Write::flush(&mut self.inner)
    }
}

impl<W: Write> Backend for SyncCursorBackend<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut chunk: Vec<(u16, u16, &'a Cell)> = Vec::new();
        let mut content = content.peekable();
        while let Some((x, y, cell)) = content.next() {
            if cell.symbol() == PADDED_EVENT_EMPTY_ICON {
                if !chunk.is_empty() {
                    self.inner.draw(chunk.drain(..))?;
                }

                // The narrow bolt needs one space inside its two-cell slot.
                // Include the third cell only when it's part of this diff.
                let has_gap = content
                    .next_if(|&(next_x, next_y, next)| {
                        next_x == x + 2 && next_y == y && next.symbol() == " "
                    })
                    .is_some();
                let mut icon = cell.clone();
                icon.set_symbol(match (self.tmux_foot, has_gap) {
                    (true, true) => "\u{26a1}\u{fe0f}\u{fe0e} ",
                    (true, false) => TMUX_FOOT_BOLT,
                    (false, true) => "\u{26a1}\u{fe0e}  ",
                    (false, false) => PADDED_EVENT_EMPTY_ICON,
                });
                self.inner.draw(std::iter::once((x, y, &icon)))?;
                // The next draw begins with an absolute cursor move to the label.
                continue;
            }

            let at_split = self.split_x.is_some_and(|sx| x == sx || x + 1 == sx);
            if at_split && !chunk.is_empty() {
                self.inner.draw(chunk.drain(..))?;
            }
            let resync_after = needs_cursor_resync_after(cell.symbol());
            chunk.push((x, y, cell));
            if resync_after {
                self.inner.draw(chunk.drain(..))?;
            }
        }
        if !chunk.is_empty() {
            self.inner.draw(chunk.drain(..))?;
        }
        Ok(())
    }

    fn append_lines(&mut self, n: u16) -> io::Result<()> {
        self.inner.append_lines(n)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<Size> {
        self.inner.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.inner)
    }
}

struct TerminalGuard {
    terminal: Terminal<SyncCursorBackend<Stdout>>,
}

impl TerminalGuard {
    fn new() -> Result<Self> {
        let tmux_foot = tmux_uses_foot();
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let mut backend = SyncCursorBackend::new(stdout);
        backend.tmux_foot = tmux_foot;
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
        AppMode::Command => match app.command_mode {
            CommandInputMode::Insert => CursorShape::Bar,
            CommandInputMode::Normal => CursorShape::Block,
        },
        AppMode::FuzzySearch => CursorShape::Bar,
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

fn tree_layout_sig(app: &AppState) -> (PanelMode, usize, usize, u64) {
    let hash = app.rows.iter().fold(0u64, |acc, r| {
        acc.wrapping_mul(31)
            .wrapping_add(1 + u64::from(r.expanded) + (r.depth as u64) * 2)
    });
    (app.panel_mode, app.rows.len(), app.expanded.len(), hash)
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
            if let Some(warning) = stats.duplicate_warning() {
                anyhow::bail!(
                    "Partial sync (pulled: {}, pushed: {}, conflicts: {}). {warning}",
                    stats.pulled,
                    stats.pushed,
                    stats.conflicts
                );
            }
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
    let mut last_tree_sig: Option<(PanelMode, usize, usize, u64)> = None;

    while !app.should_quit {
        app.refresh_clock();
        app.poll_sync_events();
        app.poll_update_check();
        app.poll_embedded_editor();
        // Synchronized update (DEC 2026) commits new cells, cursor position, and cursor shape atomically.
        let _ = write!(guard.terminal.backend_mut(), "\x1b[?2026h");
        let sig = tree_layout_sig(&app);
        if last_tree_sig.is_some() && last_tree_sig != Some(sig) {
            guard.terminal.clear()?;
        }
        last_tree_sig = Some(sig);
        if let Ok(sz) = guard.terminal.size() {
            guard.terminal.backend_mut().split_x = ui::split_panel_x(sz.width, app.panel_mode);
        }
        guard.terminal.draw(|frame| ui::render(frame, &mut app))?;
        let shape = desired_cursor_shape(&app);
        if last_cursor_shape != Some(shape) {
            execute!(guard.terminal.backend_mut(), shape.to_crossterm())?;
            last_cursor_shape = Some(shape);
        }
        let _ = write!(guard.terminal.backend_mut(), "\x1b[?2026l");
        let _ = Write::flush(guard.terminal.backend_mut());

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
        app.command_mode = CommandInputMode::Insert;
        assert_eq!(desired_cursor_shape(&app), CursorShape::Bar);
        app.command_mode = CommandInputMode::Normal;
        assert_eq!(desired_cursor_shape(&app), CursorShape::Block);
        app.mode = AppMode::FuzzySearch;
        assert_eq!(desired_cursor_shape(&app), CursorShape::Bar);
        app.mode = AppMode::Edit;
        assert_eq!(desired_cursor_shape(&app), CursorShape::Block);
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sync_cursor_backend_emits_moveto_after_non_ascii_and_at_split() {
        let mut raw_out: Vec<u8> = Vec::new();
        {
            let mut backend = SyncCursorBackend::new(&mut raw_out);
            backend.split_x = Some(10);

            // Row 0: ASCII -> Nerd Font icon at x=2 -> ASCII at x=3,4 -> border at x=9,10 -> ASCII at x=11
            let cells = [
                (0u16, 0u16, Cell::new("a")),
                (1, 0, Cell::new("b")),
                (2, 0, Cell::new("\u{f0130}")),
                (3, 0, Cell::new(" ")),
                (4, 0, Cell::new("T")),
                (9, 0, Cell::new("│")),
                (10, 0, Cell::new("│")),
                (11, 0, Cell::new("R")),
            ];
            backend
                .draw(cells.iter().map(|(x, y, c)| (*x, *y, c)))
                .unwrap();
            Backend::flush(&mut backend).unwrap();
        }

        let out = String::from_utf8(raw_out).unwrap();
        // MoveTo uses 1-based ANSI CSI row;colH:
        // After non-ASCII icon at x=2 (col 3), cell at x=3 (col 4) must receive explicit MoveTo(3, 0) -> "\x1b[1;4H"
        assert!(out.contains("\x1b[1;4H"), "expected MoveTo after icon: {out:?}");
        // Left border at x=9 (col 10) and right border at x=10 (col 11) must each receive explicit MoveTo
        assert!(out.contains("\x1b[1;10H"), "expected MoveTo at split_x-1: {out:?}");
        assert!(out.contains("\x1b[1;11H"), "expected MoveTo at split_x: {out:?}");
    }

    #[test]
    fn lightning_icon_draws_in_single_pass_and_moves_directly_to_label() {
        let padded_icon = Cell::new(PADDED_EVENT_EMPTY_ICON);
        let gap = Cell::new(" ");
        let label = Cell::new("Event");

        for redraw_gap in [false, true] {
            let mut out = Vec::new();
            let cells = [(2, 0, &padded_icon), (4, 0, &gap), (5, 0, &label)];
            SyncCursorBackend::new(&mut out)
                .draw(cells.into_iter().filter(|(x, _, _)| redraw_gap || *x != 4))
                .unwrap();
            let out = String::from_utf8(out).unwrap();
            let expected_icon = if redraw_gap {
                "\u{26a1}\u{fe0e}  "
            } else {
                PADDED_EVENT_EMPTY_ICON
            };
            assert!(
                out.contains(&format!("\x1b[1;3H{expected_icon}")),
                "{out:?}"
            );
            assert!(
                !out.contains("\x1b[1;3H  "),
                "should not overdraw spaces before icon: {out:?}"
            );
            assert!(out.contains("\x1b[1;6HEvent"), "{out:?}");
            // Single occurrence of the bolt (no jump-back overdraw)
            assert_eq!(
                out.matches(crate::ui::hierarchy::ICON_EVENT_EMPTY).count(),
                1,
                "{out:?}"
            );
        }
    }

    #[test]
    fn tmux_foot_bolt_uses_two_cells_and_preserves_the_label_and_split() {
        let icon = Cell::new(PADDED_EVENT_EMPTY_ICON);
        let gap = Cell::new(" ");
        let label = Cell::new("Event");
        let border = Cell::new("│");
        for redraw_gap in [false, true] {
            let mut bytes = Vec::new();
            let mut backend = SyncCursorBackend::new(&mut bytes);
            backend.tmux_foot = true;
            backend.split_x = Some(11);
            let cells = [
                (2, 0, &icon),
                (4, 0, &gap),
                (5, 0, &label),
                (10, 0, &border),
                (11, 0, &border),
            ];
            backend
                .draw(cells.into_iter().filter(|(x, _, _)| redraw_gap || *x != 4))
                .unwrap();
            let out = String::from_utf8(bytes).unwrap();
            let after_bolt = out.strip_prefix("\x1b[1;3H\u{26a1}\u{fe0f}\u{fe0e}").unwrap();
            assert_eq!(after_bolt.starts_with(' '), redraw_gap);
            assert!(!after_bolt.starts_with("  "));
            assert!(out.contains("\x1b[1;6HEvent"), "{out:?}");
            assert!(out.contains("\x1b[1;11H│"), "{out:?}");
            assert!(out.contains("\x1b[1;12H│"), "{out:?}");
        }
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
