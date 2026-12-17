mod app;
mod commands;
mod model;
mod storage;
mod ui;

use std::env;
use std::io::{self, Stdout};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use crossterm::event::{self, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::app::AppState;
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
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

fn resolve_data_dir() -> Option<PathBuf> {
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "-h" || arg == "--help" {
            println!(
                "copitask - Vim-style TUI task & event manager\n\nUsage:\n  copitask [--data-dir <PATH>]\n\nKeys:\n  j/k      Move selection\n  h/l      Collapse / expand\n  /        Command mode (/project, /event, /task, /details, /edit, /del)\n  q        Quit"
            );
            return None;
        }
        if arg == "--data-dir" {
            if let Some(val) = args.next() {
                return Some(PathBuf::from(val));
            }
        } else if let Some(val) = arg.strip_prefix("--data-dir=") {
            return Some(PathBuf::from(val));
        }
    }
    if let Ok(env_dir) = env::var("COPITASK_DATA_DIR")
        && !env_dir.trim().is_empty()
    {
        return Some(PathBuf::from(env_dir));
    }
    Some(PathBuf::from(".copitask"))
}

fn main() -> Result<()> {
    let Some(data_dir) = resolve_data_dir() else {
        return Ok(());
    };
    let storage = Storage::new(data_dir);
    let mut app = AppState::load(storage)?;

    let mut guard = TerminalGuard::new()?;

    while !app.should_quit {
        guard.terminal.draw(|frame| ui::render(frame, &mut app))?;

        if event::poll(Duration::from_millis(100))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            app.handle_key(key);
        }
    }

    Ok(())
}
