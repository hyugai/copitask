use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

use anyhow::{Context, Result};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::model::EntityRef;

/// Resolves the external editor program and optional arguments from `$EDITOR` / `$VISUAL`,
/// falling back to `vim`.
pub fn resolve_editor_command(
    editor_env: Option<&str>,
    visual_env: Option<&str>,
) -> (String, Vec<String>) {
    let raw = editor_env
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| visual_env.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or("vim");
    let mut parts = raw.split_whitespace();
    let program = parts.next().unwrap_or("vim").to_string();
    let args = parts.map(str::to_string).collect();
    (program, args)
}

/// Returns extra `-c` startup arguments for `vim` / `nvim` to enable line numbers
/// and snappy `Esc` handling (`ttimeoutlen=10`) with a constant block cursor.
pub fn vim_startup_args(program: &str) -> Vec<&'static str> {
    let base = Path::new(program)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    if base.eq_ignore_ascii_case("vim") {
        vec![
            "-c",
            "set number relativenumber",
            "-c",
            "set ttimeout",
            "-c",
            "set ttimeoutlen=10",
        ]
    } else if base.eq_ignore_ascii_case("nvim") {
        vec!["-c", "set number relativenumber", "-c", "set ttimeoutlen=10"]
    } else {
        Vec::new()
    }
}

/// Interactive `$EDITOR` process attached to a PTY and backed by a `vt100::Parser`
/// so it renders directly inside the right-hand Ratatui panel.
pub struct EmbeddedEditor {
    pub entity: EntityRef,
    pub file_path: PathBuf,
    pub program: String,
    pub original_content: Option<String>,
    pub last_seen_content: Option<String>,
    parser: Arc<Mutex<vt100::Parser>>,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    size: (u16, u16),
}

impl EmbeddedEditor {
    pub fn spawn(
        entity: EntityRef,
        file_path: PathBuf,
        original_content: Option<String>,
        rows: u16,
        cols: u16,
    ) -> Result<Self> {
        let rows = rows.max(1);
        let cols = cols.max(1);
        let (program, args) = resolve_editor_command(
            std::env::var("EDITOR").ok().as_deref(),
            std::env::var("VISUAL").ok().as_deref(),
        );

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to allocate PTY for embedded editor")?;

        let mut cmd = CommandBuilder::new(&program);
        for arg in &args {
            cmd.arg(arg);
        }
        for arg in vim_startup_args(&program) {
            cmd.arg(arg);
        }
        cmd.arg(&file_path);
        cmd.env("TERM", "xterm-256color");

        let child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("failed to launch \"{program}\""))?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .context("failed to clone PTY reader")?;
        let writer = pair
            .master
            .take_writer()
            .context("failed to open PTY writer")?;

        let nz_rows = NonZeroU16::new(rows.max(1)).expect("rows >= 1");
        let nz_cols = NonZeroU16::new(cols.max(1)).expect("cols >= 1");
        let parser = Arc::new(Mutex::new(vt100::Parser::new(nz_rows, nz_cols, 0)));
        let reader_parser = Arc::clone(&parser);
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut p) = reader_parser.lock() {
                            p.process(&buf[..n]);
                        }
                    }
                }
            }
        });

        Ok(Self {
            entity,
            file_path,
            program,
            last_seen_content: original_content.clone(),
            original_content,
            parser,
            master: pair.master,
            writer,
            child,
            size: (rows, cols),
        })
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let rows = rows.max(1);
        let cols = cols.max(1);
        if (rows, cols) == self.size {
            return;
        }
        self.size = (rows, cols);
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        if let Ok(mut p) = self.parser.lock() {
            let nz_rows = NonZeroU16::new(rows).expect("rows >= 1");
            let nz_cols = NonZeroU16::new(cols).expect("cols >= 1");
            p.set_size(nz_rows, nz_cols);
        }
    }

    pub fn send_key(&mut self, key: KeyEvent) {
        let app_cursor = self
            .parser
            .lock()
            .map(|p| p.screen().application_cursor())
            .unwrap_or(false);
        let bytes = encode_key_event(key, app_cursor);
        if !bytes.is_empty() {
            let _ = self.writer.write_all(&bytes);
            let _ = self.writer.flush();
        }
    }

    pub fn with_screen<R>(&self, f: impl FnOnce(&vt100::Screen) -> R) -> Option<R> {
        let guard = self.parser.lock().ok()?;
        Some(f(guard.screen()))
    }

    /// Returns `Some(error_msg_opt)` once the child editor process has exited.
    pub fn try_wait(&mut self) -> Option<Option<String>> {
        match self.child.try_wait() {
            Ok(Some(status)) => {
                if status.success() {
                    Some(None)
                } else {
                    Some(Some(format!(
                        "Editor \"{}\" exited with code {}",
                        self.program,
                        status.exit_code()
                    )))
                }
            }
            Ok(None) => None,
            Err(err) => Some(Some(format!(
                "Failed waiting on \"{}\": {err}",
                self.program
            ))),
        }
    }
}

/// Encodes a crossterm `KeyEvent` into VT/ANSI bytes understood by terminal editors like Vim.
pub fn encode_key_event(key: KeyEvent, application_cursor: bool) -> Vec<u8> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let mut out = Vec::new();

    let seq: Option<&[u8]> = match key.code {
        KeyCode::Enter => Some(b"\r"),
        KeyCode::Tab => Some(b"\t"),
        KeyCode::BackTab => Some(b"\x1b[Z"),
        KeyCode::Backspace => Some(b"\x7f"),
        KeyCode::Esc => Some(b"\x1b"),
        KeyCode::Delete => Some(b"\x1b[3~"),
        KeyCode::Insert => Some(b"\x1b[2~"),
        KeyCode::PageUp => Some(b"\x1b[5~"),
        KeyCode::PageDown => Some(b"\x1b[6~"),
        KeyCode::Up => Some(if application_cursor {
            b"\x1bOA"
        } else {
            b"\x1b[A"
        }),
        KeyCode::Down => Some(if application_cursor {
            b"\x1bOB"
        } else {
            b"\x1b[B"
        }),
        KeyCode::Right => Some(if application_cursor {
            b"\x1bOC"
        } else {
            b"\x1b[C"
        }),
        KeyCode::Left => Some(if application_cursor {
            b"\x1bOD"
        } else {
            b"\x1b[D"
        }),
        KeyCode::Home => Some(if application_cursor {
            b"\x1bOH"
        } else {
            b"\x1b[H"
        }),
        KeyCode::End => Some(if application_cursor {
            b"\x1bOF"
        } else {
            b"\x1b[F"
        }),
        KeyCode::F(1) => Some(b"\x1bOP"),
        KeyCode::F(2) => Some(b"\x1bOQ"),
        KeyCode::F(3) => Some(b"\x1bOR"),
        KeyCode::F(4) => Some(b"\x1bOS"),
        KeyCode::F(5) => Some(b"\x1b[15~"),
        KeyCode::F(6) => Some(b"\x1b[17~"),
        KeyCode::F(7) => Some(b"\x1b[18~"),
        KeyCode::F(8) => Some(b"\x1b[19~"),
        KeyCode::F(9) => Some(b"\x1b[20~"),
        KeyCode::F(10) => Some(b"\x1b[21~"),
        KeyCode::F(11) => Some(b"\x1b[23~"),
        KeyCode::F(12) => Some(b"\x1b[24~"),
        _ => None,
    };

    if let Some(bytes) = seq {
        if alt && key.code != KeyCode::Esc {
            out.push(0x1b);
        }
        out.extend_from_slice(bytes);
        return out;
    }

    if let KeyCode::Char(ch) = key.code {
        if ctrl {
            let b = match ch {
                'a'..='z' => Some((ch as u8) - b'a' + 1),
                'A'..='Z' => Some((ch as u8) - b'A' + 1),
                ' ' | '@' => Some(0x00),
                '[' => Some(0x1b),
                '\\' => Some(0x1c),
                ']' => Some(0x1d),
                '^' => Some(0x1e),
                '_' => Some(0x1f),
                _ => None,
            };
            if let Some(byte) = b {
                if alt {
                    out.push(0x1b);
                }
                out.push(byte);
                return out;
            }
        }
        if alt {
            out.push(0x1b);
        }
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_editor_command_with_fallbacks_and_args() {
        assert_eq!(
            resolve_editor_command(None, None),
            ("vim".to_string(), Vec::<String>::new())
        );
        assert_eq!(
            resolve_editor_command(Some(""), Some("nano")),
            ("nano".to_string(), Vec::<String>::new())
        );
        assert_eq!(
            resolve_editor_command(Some("nvim -u NONE"), Some("nano")),
            ("nvim".to_string(), vec!["-u".to_string(), "NONE".to_string()])
        );
    }

    #[test]
    fn encodes_common_vim_keys_and_application_cursor_mode() {
        let key = |c, m| KeyEvent::new(c, m);
        assert_eq!(encode_key_event(key(KeyCode::Char('j'), KeyModifiers::NONE), false), b"j");
        assert_eq!(encode_key_event(key(KeyCode::Char('é'), KeyModifiers::NONE), false), "é".as_bytes());
        assert_eq!(encode_key_event(key(KeyCode::Enter, KeyModifiers::NONE), false), b"\r");
        assert_eq!(encode_key_event(key(KeyCode::Esc, KeyModifiers::NONE), false), b"\x1b");
        assert_eq!(encode_key_event(key(KeyCode::Backspace, KeyModifiers::NONE), false), b"\x7f");
        assert_eq!(encode_key_event(key(KeyCode::Char('q'), KeyModifiers::CONTROL), false), vec![17]);
        assert_eq!(encode_key_event(key(KeyCode::Char('s'), KeyModifiers::CONTROL), false), vec![19]);
        assert_eq!(encode_key_event(key(KeyCode::Up, KeyModifiers::NONE), false), b"\x1b[A");
        assert_eq!(encode_key_event(key(KeyCode::Up, KeyModifiers::NONE), true), b"\x1bOA");
        assert_eq!(encode_key_event(key(KeyCode::BackTab, KeyModifiers::SHIFT), false), b"\x1b[Z");
    }

    #[test]
    fn configures_vim_and_nvim_startup_args() {
        assert_eq!(
            vim_startup_args("/usr/bin/vim"),
            vec![
                "-c",
                "set number relativenumber",
                "-c",
                "set ttimeout",
                "-c",
                "set ttimeoutlen=10"
            ]
        );
        assert_eq!(
            vim_startup_args("nvim"),
            vec!["-c", "set number relativenumber", "-c", "set ttimeoutlen=10"]
        );
        assert!(vim_startup_args("nano").is_empty());
    }
}
