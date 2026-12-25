use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};

use anyhow::Result;
use chrono::{Local, NaiveDate, NaiveDateTime, Timelike};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::commands::{
    ParsedCommand, autocomplete_candidate, matching_commands, parse_command,
};
use crate::model::{
    EntityRef, EventItem, ProjectItem, SectionKind, StoreData, TaskItem, TaskOwner, TreeNodeId,
    TreeRow,
};
use crate::storage::{
    Storage, cmp_by_date_to_today, cmp_overdue_items, effective_event_datetime, event_is_ongoing,
    event_is_overdue, event_is_today, event_missing_start, overdue_event_datetime,
    parse_datetime_prefix, parse_frontmatter, slugify, task_is_due_today, task_is_ongoing,
    task_is_overdue, task_missing_due,
};
use crate::sync::{SyncEvent, SyncHandle, SyncStatus};
use crate::update::{self, UpdateInfo};

/// Vim modal sub-states active only inside the right-hand Markdown editor (`/edit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimMode {
    Normal,
    Insert,
    Command,
    Search,
    Visual,
    VisualLine,
    VisualBlock,
}

impl VimMode {
    pub fn badge(self) -> &'static str {
        match self {
            VimMode::Normal => "VIM NORMAL",
            VimMode::Insert => "VIM INSERT",
            VimMode::Command => "VIM CMD",
            VimMode::Search => "VIM SEARCH",
            VimMode::Visual => "VIM VISUAL",
            VimMode::VisualLine => "VIM V-LINE",
            VimMode::VisualBlock => "VIM V-BLOCK",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisualKind {
    Char,
    Line,
    Block,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockInsertState {
    pub start_row: usize,
    pub end_row: usize,
    pub insert_col: usize,
    pub prefix: String,
    pub suffix: String,
}

/// Modal interaction state matching the Vim-style workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppMode {
    Normal,
    Details,
    Command,
    FuzzySearch,
    Edit { vim_mode: VimMode },
    ConfirmDelete { target: EntityRef, label: String },
}

/// Right-hand panel display mode (`Hidden`, `/details` read-only, or `/edit` Vim editor).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelMode {
    Hidden,
    Details,
    Edit,
}

/// Shared yank/delete register supporting linewise and inline (charwise) paste.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct YankRegister {
    pub text: String,
    pub linewise: bool,
}

/// Multi-key pending operator state for `VimNormal` motions and operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOp {
    Goto,
    Delete,
    DeleteG,
    Yank,
    FindChar {
        forward: bool,
        till: bool,
        count: usize,
    },
}

/// A ranked item inside the floating `ff` fuzzy-search component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzyMatch {
    pub name: String,
    pub breadcrumb: String,
    pub target: TreeNodeId,
    pub ancestors: Vec<TreeNodeId>,
    pub done: bool,
    pub score: usize,
}

/// Inline motions shared between yank (`y*`) and delete (`d*`) operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlineMotion {
    WordForward,
    WordBackward,
    ToEnd,
    ToStart,
}

/// Lightweight multi-line Vim modal buffer for `/edit` inside the right pane.
#[derive(Debug, Clone, Default)]
pub struct MarkdownEditor {
    pub lines: Vec<String>,
    pub cursor_row: usize,
    pub cursor_col: usize,
    pub scroll_row: usize,
    pub dirty: bool,
    pub entity: Option<EntityRef>,
    pub file_path: Option<PathBuf>,
    pub pending_op: Option<PendingOp>,
    pub pending_count: Option<usize>,
    pub visual_anchor: Option<(usize, usize)>,
    pub visual_desired_col: Option<usize>,
    pub block_insert: Option<BlockInsertState>,
    pub ex_input: String,
    pub last_inline_find: Option<(char, bool, bool)>,
    pub search_input: String,
    pub last_search: Option<String>,
    pub active_search: Option<String>,
    pub search_origin: Option<(usize, usize, usize)>,
    undo_stack: Vec<(Vec<String>, usize, usize)>,
}

impl MarkdownEditor {
    pub fn load(&mut self, entity: EntityRef, file_path: PathBuf, content: &str) {
        let normalized = content.replace("\r\n", "\n");
        let mut lines: Vec<String> = normalized.split('\n').map(ToString::to_string).collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        self.lines = lines;
        self.cursor_row = 0;
        self.cursor_col = 0;
        self.scroll_row = 0;
        self.dirty = false;
        self.entity = Some(entity);
        self.file_path = Some(file_path);
        self.pending_op = None;
        self.pending_count = None;
        self.visual_anchor = None;
        self.visual_desired_col = None;
        self.block_insert = None;
        self.ex_input.clear();
        self.last_inline_find = None;
        self.search_input.clear();
        self.active_search = None;
        self.search_origin = None;
        self.undo_stack.clear();
    }

    pub fn text(&self) -> String {
        let mut joined = self.lines.join("\n");
        if !joined.ends_with('\n') {
            joined.push('\n');
        }
        joined
    }

    pub fn push_undo(&mut self) {
        self.undo_stack
            .push((self.lines.clone(), self.cursor_row, self.cursor_col));
    }

    pub fn undo(&mut self) -> bool {
        if let Some((lines, row, col)) = self.undo_stack.pop() {
            self.lines = lines;
            self.cursor_row = row.min(self.lines.len().saturating_sub(1));
            self.cursor_col = col;
            self.clamp_normal_col();
            self.dirty = true;
            true
        } else {
            false
        }
    }

    fn current_line_chars(&self) -> usize {
        self.lines
            .get(self.cursor_row)
            .map(|l| l.chars().count())
            .unwrap_or(0)
    }

    pub fn clamp_normal_col(&mut self) {
        let max_col = self.current_line_chars().saturating_sub(1);
        self.cursor_col = self.cursor_col.min(max_col);
    }

    fn byte_index(line: &str, char_col: usize) -> usize {
        line.char_indices()
            .nth(char_col)
            .map(|(idx, _)| idx)
            .unwrap_or(line.len())
    }

    pub fn insert_char(&mut self, ch: char) {
        if let Some(line) = self.lines.get_mut(self.cursor_row) {
            let idx = Self::byte_index(line, self.cursor_col);
            line.insert(idx, ch);
            self.cursor_col += 1;
            self.dirty = true;
        }
    }

    pub fn insert_tab(&mut self) {
        self.insert_char(' ');
        self.insert_char(' ');
    }

    pub fn newline(&mut self) {
        if let Some(line) = self.lines.get_mut(self.cursor_row) {
            let idx = Self::byte_index(line, self.cursor_col);
            let tail = line.split_off(idx);
            self.cursor_row += 1;
            self.cursor_col = 0;
            self.lines.insert(self.cursor_row, tail);
            self.dirty = true;
        }
    }

    pub fn open_line_below(&mut self) {
        self.push_undo();
        self.cursor_row += 1;
        self.cursor_col = 0;
        self.lines.insert(self.cursor_row, String::new());
        self.dirty = true;
    }

    pub fn open_line_above(&mut self) {
        self.push_undo();
        self.cursor_col = 0;
        self.lines.insert(self.cursor_row, String::new());
        self.dirty = true;
    }

    pub fn backspace(&mut self) {
        if self.cursor_col > 0 {
            if let Some(line) = self.lines.get_mut(self.cursor_row) {
                let remove_at = Self::byte_index(line, self.cursor_col - 1);
                line.remove(remove_at);
                self.cursor_col -= 1;
                self.dirty = true;
            }
        } else if self.cursor_row > 0 {
            let current = self.lines.remove(self.cursor_row);
            self.cursor_row -= 1;
            let prev_len = self.lines[self.cursor_row].chars().count();
            self.lines[self.cursor_row].push_str(&current);
            self.cursor_col = prev_len;
            self.dirty = true;
        }
    }

    pub fn delete(&mut self) {
        let len = self.current_line_chars();
        if self.cursor_col < len {
            if let Some(line) = self.lines.get_mut(self.cursor_row) {
                let remove_at = Self::byte_index(line, self.cursor_col);
                line.remove(remove_at);
                self.dirty = true;
            }
        } else if self.cursor_row + 1 < self.lines.len() {
            let next = self.lines.remove(self.cursor_row + 1);
            self.lines[self.cursor_row].push_str(&next);
            self.dirty = true;
        }
    }

    pub fn find_char_on_line(
        &mut self,
        target: char,
        forward: bool,
        till: bool,
        count: usize,
    ) -> bool {
        let Some(line) = self.lines.get(self.cursor_row) else {
            return false;
        };
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            return false;
        }
        let target_n = count.max(1);
        let mut seen = 0usize;
        if forward {
            for (idx, &ch) in chars.iter().enumerate().skip(self.cursor_col + 1) {
                if ch == target {
                    seen += 1;
                    if seen == target_n {
                        self.cursor_col = if till { idx.saturating_sub(1) } else { idx };
                        return true;
                    }
                }
            }
        } else {
            for idx in (0..self.cursor_col.min(chars.len())).rev() {
                if chars[idx] == target {
                    seen += 1;
                    if seen == target_n {
                        self.cursor_col = if till {
                            (idx + 1).min(chars.len().saturating_sub(1))
                        } else {
                            idx
                        };
                        return true;
                    }
                }
            }
        }
        false
    }

    pub fn find_pattern(&mut self, pattern: &str, forward: bool, inclusive: bool) -> bool {
        let needle_chars: Vec<char> = pattern.to_lowercase().chars().collect();
        if needle_chars.is_empty() {
            return false;
        }
        let mut matches: Vec<(usize, usize)> = Vec::new();
        for (row_idx, line) in self.lines.iter().enumerate() {
            let line_lower: Vec<char> = line.to_lowercase().chars().collect();
            if line_lower.len() < needle_chars.len() {
                continue;
            }
            for col in 0..=(line_lower.len() - needle_chars.len()) {
                if line_lower[col..col + needle_chars.len()] == needle_chars[..] {
                    matches.push((row_idx, col));
                }
            }
        }
        if matches.is_empty() {
            return false;
        }

        let cur = (self.cursor_row, self.cursor_col);
        let chosen = if forward {
            matches
                .iter()
                .copied()
                .find(|&pos| if inclusive { pos >= cur } else { pos > cur })
                .unwrap_or(matches[0])
        } else {
            matches
                .iter()
                .rev()
                .copied()
                .find(|&pos| if inclusive { pos <= cur } else { pos < cur })
                .unwrap_or(*matches.last().unwrap())
        };
        self.cursor_row = chosen.0;
        self.cursor_col = chosen.1;
        true
    }

    pub fn substitute_chars(&mut self, count: usize) -> Option<YankRegister> {
        self.push_undo();
        let len = self.current_line_chars();
        if self.cursor_col >= len {
            return None;
        }
        let end_col = self.cursor_col.saturating_add(count.max(1)).min(len);
        let line = self.lines.get_mut(self.cursor_row)?;
        let start_byte = Self::byte_index(line, self.cursor_col);
        let end_byte = Self::byte_index(line, end_col);
        let removed: String = line.drain(start_byte..end_byte).collect();
        self.dirty = true;
        Some(YankRegister {
            text: removed,
            linewise: false,
        })
    }

    pub fn substitute_line(&mut self) -> Option<YankRegister> {
        self.push_undo();
        let line = self.lines.get_mut(self.cursor_row)?;
        self.cursor_col = 0;
        if line.is_empty() {
            return None;
        }
        let removed = std::mem::take(line);
        self.dirty = true;
        Some(YankRegister {
            text: removed,
            linewise: true,
        })
    }

    pub fn substitute_pattern(
        &mut self,
        pattern: &str,
        replacement: &str,
        all_lines: bool,
        global: bool,
    ) -> usize {
        if pattern.is_empty() || self.lines.is_empty() {
            return 0;
        }
        let row_range = if all_lines {
            0..self.lines.len()
        } else {
            let r = self.cursor_row.min(self.lines.len() - 1);
            r..(r + 1)
        };

        let mut total_hits = 0usize;
        for row in row_range.clone() {
            let line = &self.lines[row];
            if global {
                total_hits += line.matches(pattern).count();
            } else if line.contains(pattern) {
                total_hits += 1;
            }
        }
        if total_hits == 0 {
            return 0;
        }

        self.push_undo();
        for row in row_range {
            if let Some(line) = self.lines.get_mut(row) {
                let updated = if global {
                    line.replace(pattern, replacement)
                } else {
                    line.replacen(pattern, replacement, 1)
                };
                if updated != *line {
                    *line = updated;
                }
            }
        }
        self.clamp_normal_col();
        self.dirty = true;
        total_hits
    }

    pub fn visual_line_range(&self) -> Option<(usize, usize)> {
        let (ar, _) = self.visual_anchor?;
        if self.lines.is_empty() {
            return None;
        }
        let max_row = self.lines.len() - 1;
        let r1 = ar.min(max_row);
        let r2 = self.cursor_row.min(max_row);
        Some((r1.min(r2), r1.max(r2)))
    }

    pub fn visual_char_bounds(&self) -> Option<((usize, usize), (usize, usize))> {
        let (ar, ac) = self.visual_anchor?;
        if self.lines.is_empty() {
            return None;
        }
        let max_row = self.lines.len() - 1;
        let r1 = ar.min(max_row);
        let r2 = self.cursor_row.min(max_row);
        let c1 = ac.min(self.lines[r1].chars().count().saturating_sub(1));
        let c2 = self
            .cursor_col
            .min(self.lines[r2].chars().count().saturating_sub(1));
        if (r1, c1) <= (r2, c2) {
            Some(((r1, c1), (r2, c2)))
        } else {
            Some(((r2, c2), (r1, c1)))
        }
    }

    pub fn visual_block_bounds(&self) -> Option<(usize, usize, usize, usize)> {
        let (ar, ac) = self.visual_anchor?;
        if self.lines.is_empty() {
            return None;
        }
        let max_row = self.lines.len() - 1;
        let r1 = ar.min(max_row);
        let r2 = self.cursor_row.min(max_row);
        let cur_col = self.visual_desired_col.unwrap_or(self.cursor_col);
        Some((r1.min(r2), ac.min(cur_col), r1.max(r2), ac.max(cur_col)))
    }

    fn extract_visual_block_text(&self, sr: usize, sc: usize, er: usize, ec: usize) -> String {
        let mut out = Vec::with_capacity(er - sr + 1);
        for row in sr..=er {
            let line = &self.lines[row];
            let len = line.chars().count();
            if len <= sc {
                out.push(String::new());
            } else {
                let sb = Self::byte_index(line, sc);
                let eb = Self::byte_index(line, (ec + 1).min(len));
                out.push(line[sb..eb].to_string());
            }
        }
        out.join("\n")
    }

    pub fn start_block_insert(&mut self, after: bool) -> bool {
        let Some((sr, sc, er, ec)) = self.visual_block_bounds() else {
            return false;
        };
        let insert_col = if after { ec + 1 } else { sc };
        self.push_undo();
        self.cursor_row = sr;
        let row_len = self.lines[sr].chars().count();
        self.cursor_col = insert_col.min(row_len);
        let split_b = Self::byte_index(&self.lines[sr], self.cursor_col);
        let prefix = self.lines[sr][..split_b].to_string();
        let suffix = self.lines[sr][split_b..].to_string();
        self.block_insert = Some(BlockInsertState {
            start_row: sr,
            end_row: er,
            insert_col,
            prefix,
            suffix,
        });
        self.visual_anchor = None;
        self.visual_desired_col = None;
        self.pending_op = None;
        true
    }

    pub fn finish_block_insert(&mut self) {
        let Some(state) = self.block_insert.take() else {
            return;
        };
        let Some(edited) = self.lines.get(state.start_row) else {
            return;
        };
        let Some(rest) = edited.strip_prefix(&state.prefix) else {
            return;
        };
        let Some(inserted) = rest.strip_suffix(&state.suffix) else {
            return;
        };
        if inserted.is_empty() {
            return;
        }
        let inserted = inserted.to_string();
        let max_row = self.lines.len().saturating_sub(1);
        for row in (state.start_row + 1)..=state.end_row.min(max_row) {
            let len = self.lines[row].chars().count();
            if len < state.insert_col {
                continue;
            }
            let b = Self::byte_index(&self.lines[row], state.insert_col);
            self.lines[row].insert_str(b, &inserted);
        }
        self.dirty = true;
    }

    pub fn swap_visual_anchor(&mut self) {
        if let Some((ar, ac)) = self.visual_anchor {
            self.visual_anchor = Some((self.cursor_row, self.cursor_col));
            self.cursor_row = ar.min(self.lines.len().saturating_sub(1));
            self.cursor_col = ac;
            self.clamp_normal_col();
        }
    }

    fn extract_visual_char_text(&self, start: (usize, usize), end: (usize, usize)) -> String {
        let (sr, sc) = start;
        let (er, ec) = end;
        if sr == er {
            let line = &self.lines[sr];
            if line.is_empty() {
                return String::new();
            }
            let sb = Self::byte_index(line, sc);
            let eb = Self::byte_index(line, ec + 1);
            return line[sb..eb].to_string();
        }
        let mut out = Vec::with_capacity(er - sr + 1);
        let first = &self.lines[sr];
        out.push(if first.is_empty() {
            String::new()
        } else {
            first[Self::byte_index(first, sc)..].to_string()
        });
        for row in (sr + 1)..er {
            out.push(self.lines[row].clone());
        }
        let last = &self.lines[er];
        out.push(if last.is_empty() {
            String::new()
        } else {
            last[..Self::byte_index(last, ec + 1)].to_string()
        });
        out.join("\n")
    }

    fn yank_visual(&mut self, kind: VisualKind) -> Option<YankRegister> {
        let reg = match kind {
            VisualKind::Line => {
                let (sr, er) = self.visual_line_range()?;
                self.cursor_row = sr;
                self.clamp_normal_col();
                YankRegister {
                    text: self.lines[sr..=er].join("\n"),
                    linewise: true,
                }
            }
            VisualKind::Char => {
                let (start, end) = self.visual_char_bounds()?;
                let text = self.extract_visual_char_text(start, end);
                self.cursor_row = start.0;
                self.cursor_col = start.1;
                self.clamp_normal_col();
                YankRegister {
                    text,
                    linewise: false,
                }
            }
            VisualKind::Block => {
                let (sr, sc, er, ec) = self.visual_block_bounds()?;
                let text = self.extract_visual_block_text(sr, sc, er, ec);
                self.cursor_row = sr;
                self.cursor_col = sc;
                self.clamp_normal_col();
                YankRegister {
                    text,
                    linewise: false,
                }
            }
        };
        self.visual_anchor = None;
        self.visual_desired_col = None;
        self.pending_op = None;
        Some(reg)
    }

    fn delete_visual(&mut self, kind: VisualKind, for_change: bool) -> Option<YankRegister> {
        let reg = match kind {
            VisualKind::Line => {
                let (sr, er) = self.visual_line_range()?;
                if for_change {
                    self.push_undo();
                    let removed: Vec<String> = self.lines.drain(sr..=er).collect();
                    self.lines.insert(sr, String::new());
                    self.cursor_row = sr;
                    self.cursor_col = 0;
                    self.dirty = true;
                    YankRegister {
                        text: removed.join("\n"),
                        linewise: true,
                    }
                } else {
                    self.delete_line_range(sr, er)
                }
            }
            VisualKind::Char => {
                let (start, end) = self.visual_char_bounds()?;
                let (sr, sc) = start;
                let (er, ec) = end;
                let deleted = self.extract_visual_char_text(start, end);
                self.push_undo();
                if sr == er {
                    if let Some(line) = self.lines.get_mut(sr)
                        && !line.is_empty()
                    {
                        let sb = Self::byte_index(line, sc);
                        let eb = Self::byte_index(line, ec + 1);
                        line.drain(sb..eb);
                    }
                } else {
                    let prefix = {
                        let first = &self.lines[sr];
                        if first.is_empty() {
                            String::new()
                        } else {
                            first[..Self::byte_index(first, sc)].to_string()
                        }
                    };
                    let suffix = {
                        let last = &self.lines[er];
                        if last.is_empty() {
                            String::new()
                        } else {
                            last[Self::byte_index(last, ec + 1)..].to_string()
                        }
                    };
                    self.lines[sr] = format!("{prefix}{suffix}");
                    self.lines.drain((sr + 1)..=er);
                }
                self.cursor_row = sr;
                self.cursor_col = sc;
                if for_change {
                    self.cursor_col = self.cursor_col.min(self.current_line_chars());
                } else {
                    self.clamp_normal_col();
                }
                self.dirty = true;
                YankRegister {
                    text: deleted,
                    linewise: false,
                }
            }
            VisualKind::Block => {
                let (sr, sc, er, ec) = self.visual_block_bounds()?;
                let deleted = self.extract_visual_block_text(sr, sc, er, ec);
                self.push_undo();
                for row in sr..=er {
                    let line = &mut self.lines[row];
                    let len = line.chars().count();
                    if len > sc {
                        let sb = Self::byte_index(line, sc);
                        let eb = Self::byte_index(line, (ec + 1).min(len));
                        line.drain(sb..eb);
                    }
                }
                self.cursor_row = sr;
                self.cursor_col = sc;
                if for_change {
                    self.cursor_col = self.cursor_col.min(self.current_line_chars());
                    let split_b = Self::byte_index(&self.lines[sr], self.cursor_col);
                    let prefix = self.lines[sr][..split_b].to_string();
                    let suffix = self.lines[sr][split_b..].to_string();
                    self.block_insert = Some(BlockInsertState {
                        start_row: sr,
                        end_row: er,
                        insert_col: sc,
                        prefix,
                        suffix,
                    });
                } else {
                    self.clamp_normal_col();
                }
                self.dirty = true;
                YankRegister {
                    text: deleted,
                    linewise: false,
                }
            }
        };
        self.visual_anchor = None;
        self.visual_desired_col = None;
        self.pending_op = None;
        Some(reg)
    }

    pub fn delete_char_normal(&mut self) -> Option<YankRegister> {
        let len = self.current_line_chars();
        if len == 0 {
            return None;
        }
        self.push_undo();
        let mut removed = None;
        if let Some(line) = self.lines.get_mut(self.cursor_row) {
            let remove_at = Self::byte_index(line, self.cursor_col);
            let ch = line.remove(remove_at);
            removed = Some(YankRegister {
                text: ch.to_string(),
                linewise: false,
            });
            self.dirty = true;
        }
        self.clamp_normal_col();
        removed
    }

    pub fn delete_char_before_normal(&mut self) -> Option<YankRegister> {
        if self.cursor_col == 0 {
            return None;
        }
        self.push_undo();
        let mut removed = None;
        if let Some(line) = self.lines.get_mut(self.cursor_row) {
            let remove_at = Self::byte_index(line, self.cursor_col - 1);
            let ch = line.remove(remove_at);
            self.cursor_col -= 1;
            removed = Some(YankRegister {
                text: ch.to_string(),
                linewise: false,
            });
            self.dirty = true;
        }
        self.clamp_normal_col();
        removed
    }

    pub fn delete_line_range(&mut self, start_row: usize, end_row: usize) -> YankRegister {
        if self.lines.is_empty() {
            self.lines.push(String::new());
            return YankRegister {
                text: String::new(),
                linewise: true,
            };
        }
        self.push_undo();
        let last_idx = self.lines.len() - 1;
        let start = start_row.min(last_idx);
        let end = end_row.min(last_idx).max(start);

        let removed_lines: Vec<String> = self.lines.drain(start..=end).collect();
        if self.lines.is_empty() {
            self.lines.push(String::new());
            self.cursor_row = 0;
            self.cursor_col = 0;
        } else {
            self.cursor_row = start.min(self.lines.len() - 1);
            self.cursor_col = self.first_non_whitespace_col();
            self.clamp_normal_col();
        }
        self.dirty = true;
        YankRegister {
            text: removed_lines.join("\n"),
            linewise: true,
        }
    }

    pub fn delete_lines_down(&mut self) -> Option<YankRegister> {
        if self.cursor_row + 1 < self.lines.len() {
            Some(self.delete_line_range(self.cursor_row, self.cursor_row + 1))
        } else {
            None
        }
    }

    pub fn delete_lines_up(&mut self) -> Option<YankRegister> {
        if self.cursor_row > 0 {
            Some(self.delete_line_range(self.cursor_row - 1, self.cursor_row))
        } else {
            None
        }
    }

    pub fn yank_line(&self) -> YankRegister {
        YankRegister {
            text: self
                .lines
                .get(self.cursor_row)
                .cloned()
                .unwrap_or_default(),
            linewise: true,
        }
    }

    fn inline_char_range(&self, motion: InlineMotion) -> (usize, usize) {
        let chars: Vec<char> = self
            .lines
            .get(self.cursor_row)
            .map(|l| l.chars().collect())
            .unwrap_or_default();
        let len = chars.len();
        let col = self.cursor_col.min(len);

        match motion {
            InlineMotion::WordForward => {
                let mut end = col;
                if end < len {
                    let start_word = is_word_char(chars[end]);
                    while end < len
                        && is_word_char(chars[end]) == start_word
                        && !chars[end].is_whitespace()
                    {
                        end += 1;
                    }
                    while end < len && chars[end].is_whitespace() {
                        end += 1;
                    }
                }
                (col, end)
            }
            InlineMotion::WordBackward => {
                if col == 0 {
                    return (0, 0);
                }
                let mut start = col - 1;
                while start > 0 && chars[start].is_whitespace() {
                    start -= 1;
                }
                if !chars[start].is_whitespace() {
                    let kind = is_word_char(chars[start]);
                    while start > 0
                        && !chars[start - 1].is_whitespace()
                        && is_word_char(chars[start - 1]) == kind
                    {
                        start -= 1;
                    }
                }
                (start, col)
            }
            InlineMotion::ToEnd => (col, len),
            InlineMotion::ToStart => (0, col),
        }
    }

    pub fn yank_motion(&self, motion: InlineMotion) -> YankRegister {
        let line = self
            .lines
            .get(self.cursor_row)
            .map(String::as_str)
            .unwrap_or("");
        let (start_col, end_col) = self.inline_char_range(motion);
        let start_byte = Self::byte_index(line, start_col);
        let end_byte = Self::byte_index(line, end_col);
        YankRegister {
            text: line[start_byte..end_byte].to_string(),
            linewise: false,
        }
    }

    pub fn delete_motion(&mut self, motion: InlineMotion) -> Option<YankRegister> {
        let (start_col, end_col) = self.inline_char_range(motion);
        if start_col >= end_col {
            return None;
        }
        self.push_undo();
        let line = self.lines.get_mut(self.cursor_row)?;
        let start_byte = Self::byte_index(line, start_col);
        let end_byte = Self::byte_index(line, end_col);
        let deleted: String = line.drain(start_byte..end_byte).collect();
        self.cursor_col = start_col;
        self.clamp_normal_col();
        self.dirty = true;
        Some(YankRegister {
            text: deleted,
            linewise: false,
        })
    }

    /// Pastes `reg` linewise (below/above current line) or inline (after/before cursor).
    pub fn paste(&mut self, reg: &YankRegister, after: bool) -> bool {
        if reg.text.is_empty() && !reg.linewise {
            return false;
        }
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }

        self.push_undo();
        let normalized = reg.text.replace("\r\n", "\n");

        if reg.linewise {
            let trimmed = normalized.strip_suffix('\n').unwrap_or(&normalized);
            let pasted_lines: Vec<String> = trimmed.split('\n').map(ToString::to_string).collect();
            let insert_at = if after {
                (self.cursor_row + 1).min(self.lines.len())
            } else {
                self.cursor_row.min(self.lines.len())
            };
            self.lines.splice(insert_at..insert_at, pasted_lines);
            self.cursor_row = insert_at;
            self.cursor_col = self.first_non_whitespace_col();
            self.clamp_normal_col();
            self.dirty = true;
            return true;
        }

        let len = self.current_line_chars();
        let insert_col = if after {
            (self.cursor_col + 1).min(len)
        } else {
            self.cursor_col.min(len)
        };
        let parts: Vec<&str> = normalized.split('\n').collect();
        let byte_idx = Self::byte_index(&self.lines[self.cursor_row], insert_col);
        let tail = self.lines[self.cursor_row].split_off(byte_idx);

        if parts.len() == 1 {
            let inserted_chars = parts[0].chars().count();
            self.lines[self.cursor_row].push_str(parts[0]);
            self.lines[self.cursor_row].push_str(&tail);
            self.cursor_col = insert_col + inserted_chars.saturating_sub(1);
        } else {
            self.lines[self.cursor_row].push_str(parts[0]);
            for (offset, mid) in parts[1..parts.len() - 1].iter().enumerate() {
                self.lines.insert(self.cursor_row + 1 + offset, (*mid).to_string());
            }
            let last_part = parts[parts.len() - 1];
            let last_chars = last_part.chars().count();
            let final_row = self.cursor_row + parts.len() - 1;
            self.lines.insert(final_row, format!("{last_part}{tail}"));
            self.cursor_row = final_row;
            self.cursor_col = last_chars.saturating_sub(1);
        }

        self.clamp_normal_col();
        self.dirty = true;
        true
    }

    pub fn move_left(&mut self) {
        if self.cursor_col > 0 {
            self.cursor_col -= 1;
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
            self.cursor_col = self.current_line_chars();
        }
    }

    pub fn move_left_normal(&mut self) {
        self.cursor_col = self.cursor_col.saturating_sub(1);
    }

    pub fn move_right(&mut self) {
        let len = self.current_line_chars();
        if self.cursor_col < len {
            self.cursor_col += 1;
        } else if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            self.cursor_col = 0;
        }
    }

    pub fn move_right_normal(&mut self) {
        let max_col = self.current_line_chars().saturating_sub(1);
        if self.cursor_col < max_col {
            self.cursor_col += 1;
        }
    }

    pub fn move_up(&mut self, normal: bool) {
        if self.cursor_row > 0 {
            self.cursor_row -= 1;
            if normal {
                self.clamp_normal_col();
            } else {
                self.cursor_col = self.cursor_col.min(self.current_line_chars());
            }
        }
    }

    pub fn move_down(&mut self, normal: bool) {
        if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            if normal {
                self.clamp_normal_col();
            } else {
                self.cursor_col = self.cursor_col.min(self.current_line_chars());
            }
        }
    }

    pub fn move_word_forward(&mut self) {
        let chars: Vec<char> = self
            .lines
            .get(self.cursor_row)
            .map(|l| l.chars().collect())
            .unwrap_or_default();
        let mut col = self.cursor_col;

        if col < chars.len() {
            let start_word = is_word_char(chars[col]);
            while col < chars.len() && is_word_char(chars[col]) == start_word && !chars[col].is_whitespace() {
                col += 1;
            }
            while col < chars.len() && chars[col].is_whitespace() {
                col += 1;
            }
        }

        if col < chars.len() {
            self.cursor_col = col;
        } else if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            self.cursor_col = self.first_non_whitespace_col();
            self.clamp_normal_col();
        } else {
            self.clamp_normal_col();
        }
    }

    pub fn move_word_backward(&mut self) {
        if self.cursor_col == 0 {
            if self.cursor_row > 0 {
                self.cursor_row -= 1;
                self.cursor_col = self.current_line_chars().saturating_sub(1);
            }
            return;
        }

        let chars: Vec<char> = self
            .lines
            .get(self.cursor_row)
            .map(|l| l.chars().collect())
            .unwrap_or_default();
        let mut col = self.cursor_col.min(chars.len().saturating_sub(1));
        col = col.saturating_sub(1);
        while col > 0 && chars[col].is_whitespace() {
            col -= 1;
        }
        if !chars.is_empty() && !chars[col].is_whitespace() {
            let kind = is_word_char(chars[col]);
            while col > 0 && !chars[col - 1].is_whitespace() && is_word_char(chars[col - 1]) == kind {
                col -= 1;
            }
        }
        self.cursor_col = col;
    }

    pub fn first_non_whitespace_col(&self) -> usize {
        self.lines
            .get(self.cursor_row)
            .and_then(|l| l.chars().position(|c| !c.is_whitespace()))
            .unwrap_or(0)
    }

    pub fn home(&mut self) {
        self.cursor_col = 0;
    }

    pub fn end(&mut self) {
        self.cursor_col = self.current_line_chars();
    }

    pub fn end_normal(&mut self) {
        self.cursor_col = self.current_line_chars().saturating_sub(1);
    }

    /// Ensures the editor viewport keeps `cursor_row` visible for a given pane height.
    pub fn ensure_visible(&mut self, viewport_height: usize) {
        if viewport_height == 0 {
            return;
        }
        if self.cursor_row < self.scroll_row {
            self.scroll_row = self.cursor_row;
        } else if self.cursor_row >= self.scroll_row + viewport_height {
            self.scroll_row = self.cursor_row + 1 - viewport_height;
        }
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Complete application state for `copitask`.
pub struct AppState {
    pub storage: Storage,
    pub data: StoreData,
    pub today: NaiveDate,
    pub now: NaiveDateTime,
    pub mode: AppMode,
    pub return_mode: AppMode,
    pub panel_mode: PanelMode,
    pub expanded: HashSet<TreeNodeId>,
    pub rows: Vec<TreeRow>,
    pub selected_index: usize,
    pub details_scroll: u16,
    pub command_input: String,
    pub command_cursor: usize,
    pub command_selected: usize,
    pub project_dest_selected: usize,
    pub fuzzy_input: String,
    pub fuzzy_cursor: usize,
    pub fuzzy_selected: usize,
    pub pending_f: bool,
    pub status_message: Option<(String, bool)>,
    pub pending_g: bool,
    pub pending_count: Option<usize>,
    pub editor: MarkdownEditor,
    pub yank_register: YankRegister,
    pub sync_status: SyncStatus,
    pub sync: SyncHandle,
    pub available_update: Option<UpdateInfo>,
    pub show_update_popup: bool,
    pub update_dismissed: bool,
    pub pending_update: bool,
    update_rx: Option<Receiver<Option<UpdateInfo>>>,
    pub should_quit: bool,
}

impl AppState {
    pub fn load(storage: Storage) -> Result<Self> {
        Self::load_with_datetime(storage, Local::now().naive_local())
    }

    #[cfg(test)]
    pub fn load_with_date(storage: Storage, today: NaiveDate) -> Result<Self> {
        let now = today.and_hms_opt(0, 0, 0).expect("valid midnight");
        Self::load_with_datetime(storage, now)
    }

    pub fn load_with_datetime(storage: Storage, now: NaiveDateTime) -> Result<Self> {
        let today = now.date();
        let data = storage.load_all_with_date(today)?;
        let expanded = HashSet::new();

        let mut app = Self {
            storage,
            data,
            today,
            now,
            mode: AppMode::Normal,
            return_mode: AppMode::Normal,
            panel_mode: PanelMode::Hidden,
            expanded,
            rows: Vec::new(),
            selected_index: 0,
            details_scroll: 0,
            command_input: String::new(),
            command_cursor: 0,
            command_selected: 0,
            project_dest_selected: 0,
            fuzzy_input: String::new(),
            fuzzy_cursor: 0,
            fuzzy_selected: 0,
            pending_f: false,
            status_message: None,
            pending_g: false,
            pending_count: None,
            editor: MarkdownEditor::default(),
            yank_register: YankRegister::default(),
            sync_status: SyncStatus::LocalOnly,
            sync: SyncHandle::inert(),
            available_update: None,
            show_update_popup: false,
            update_dismissed: false,
            pending_update: false,
            update_rx: None,
            should_quit: false,
        };
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Todays)));
        Ok(app)
    }

    /// Starts the implicit background Google Drive auto-sync worker.
    pub fn start_auto_sync(&mut self) {
        self.sync = SyncHandle::spawn(self.storage.root().to_path_buf());
    }

    /// Starts a non-blocking background check for newer commits on `main`.
    pub fn start_update_check(&mut self) {
        self.update_rx = Some(update::spawn_update_check());
    }

    /// Refreshes `self.now` / `self.today` from the local clock when the minute or date advances.
    pub fn refresh_clock(&mut self) {
        self.set_now(Local::now().naive_local());
    }

    /// Updates `self.now` (and `self.today`), rebuilding/reloading rows if the minute or date changed.
    pub fn set_now(&mut self, new_now: NaiveDateTime) {
        let date_changed = new_now.date() != self.today;
        let minute_changed =
            new_now.hour() != self.now.hour() || new_now.minute() != self.now.minute();
        if !date_changed && !minute_changed {
            return;
        }
        self.now = new_now;
        self.today = new_now.date();
        let preferred = self.selected_row().map(|r| r.id.clone());
        if date_changed {
            let _ = self.reload_from_disk(preferred);
        } else {
            self.rebuild_rows(preferred);
        }
    }

    /// Polls the background `main` update check and triggers the pop-up notification when ready.
    pub fn poll_update_check(&mut self) {
        let Some(rx) = self.update_rx.as_ref() else {
            return;
        };
        match rx.try_recv() {
            Ok(Some(info)) => {
                self.set_available_update(info);
                self.update_rx = None;
            }
            Ok(None) | Err(TryRecvError::Disconnected) => {
                self.update_rx = None;
            }
            Err(TryRecvError::Empty) => {}
        }
    }

    pub fn set_available_update(&mut self, info: UpdateInfo) {
        self.available_update = Some(info);
        if !self.update_dismissed && !matches!(self.mode, AppMode::Edit { .. }) {
            self.show_update_popup = true;
        }
    }

    /// Applies any pending background sync status or remote file updates.
    pub fn poll_sync_events(&mut self) {
        for event in self.sync.drain_events() {
            match event {
                SyncEvent::Status(status) => {
                    self.sync_status = status;
                }
                SyncEvent::AuthMessage { message, is_error } => {
                    self.set_status(message, is_error);
                }
                SyncEvent::PulledUpdates { pulled, conflicts } => {
                    let preferred = self.selected_row().map(|r| r.id.clone());
                    let _ = self.reload_from_disk(preferred);
                    if self.panel_mode == PanelMode::Edit {
                        if self.editor.dirty {
                            self.set_status(
                                "Auto-synced remote updates (unsaved editor kept)",
                                false,
                            );
                        } else if let Some(entity) = self.editor.entity.clone()
                            && let Some((_, path, raw_md)) = self.entity_details(&entity)
                        {
                            let path = path.clone();
                            let raw_md = raw_md.to_string();
                            self.editor.load(entity, path, &raw_md);
                        }
                    } else if conflicts > 0 {
                        self.set_status(
                            format!("Auto-synced with {conflicts} conflict copy(s)"),
                            true,
                        );
                    } else if pulled > 0 {
                        self.set_status("Auto-synced updates from Google Drive", false);
                    }
                }
            }
        }
    }

    pub fn selected_row(&self) -> Option<&TreeRow> {
        self.rows.get(self.selected_index)
    }

    pub fn selected_entity(&self) -> Option<&EntityRef> {
        self.selected_row().and_then(|r| r.id.entity_ref())
    }

    pub fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_message = Some((msg.into(), is_error));
    }

    pub fn clear_status(&mut self) {
        self.status_message = None;
    }

    /// Rebuilds the flattened visible tree rows while trying to preserve selection.
    pub fn rebuild_rows(&mut self, preferred_selection: Option<TreeNodeId>) {
        let previous_id = preferred_selection.or_else(|| self.selected_row().map(|r| r.id.clone()));
        let mut rows = Vec::new();

        // 1. overdue section
        let overdue_id = TreeNodeId::Section(SectionKind::Overdue);
        let overdue_items = self.collect_overdue_tasks();
        let overdue_expanded = self.expanded.contains(&overdue_id);
        rows.push(TreeRow {
            id: overdue_id,
            name: SectionKind::Overdue.label().to_string(),
            depth: 0,
            has_children: !overdue_items.is_empty(),
            expanded: overdue_expanded,
            done: false,
            ongoing: false,
        });
        if overdue_expanded {
            for (entity_ref, name) in overdue_items {
                rows.push(TreeRow {
                    id: TreeNodeId::InOverdue(entity_ref),
                    name,
                    depth: 1,
                    has_children: false,
                    expanded: false,
                    done: false,
                    ongoing: false,
                });
            }
        }

        // 2. ongoing section (in-progress events and tasks)
        let ongoing_id = TreeNodeId::Section(SectionKind::Ongoing);
        let ongoing_items = self.collect_ongoing_tasks();
        let ongoing_expanded = self.expanded.contains(&ongoing_id);
        rows.push(TreeRow {
            id: ongoing_id,
            name: SectionKind::Ongoing.label().to_string(),
            depth: 0,
            has_children: !ongoing_items.is_empty(),
            expanded: ongoing_expanded,
            done: false,
            ongoing: false,
        });
        if ongoing_expanded {
            for (entity_ref, name) in ongoing_items {
                rows.push(TreeRow {
                    id: TreeNodeId::InOngoing(entity_ref),
                    name,
                    depth: 1,
                    has_children: false,
                    expanded: false,
                    done: false,
                    ongoing: true,
                });
            }
        }

        // 3. today section
        let todays_id = TreeNodeId::Section(SectionKind::Todays);
        let todays_items = self.collect_todays_items();
        let todays_expanded = self.expanded.contains(&todays_id);
        rows.push(TreeRow {
            id: todays_id,
            name: SectionKind::Todays.label().to_string(),
            depth: 0,
            has_children: !todays_items.is_empty(),
            expanded: todays_expanded,
            done: false,
            ongoing: false,
        });
        if todays_expanded {
            for (entity_ref, name) in todays_items {
                rows.push(TreeRow {
                    id: TreeNodeId::InTodays(entity_ref),
                    name,
                    depth: 1,
                    has_children: false,
                    expanded: false,
                    done: false,
                    ongoing: false,
                });
            }
        }

        // 3. events section
        let events_id = TreeNodeId::Section(SectionKind::Events);
        let events_expanded = self.expanded.contains(&events_id);
        let mut missing_event_tasks: Vec<(EntityRef, String)> = Vec::new();
        for event in &self.data.events {
            if event.done {
                continue;
            }
            let owner = TaskOwner::Event(event.slug.clone());
            collect_missing_date_tasks_in(&owner, &[], &event.tasks, &mut missing_event_tasks);
        }
        rows.push(TreeRow {
            id: events_id,
            name: SectionKind::Events.label().to_string(),
            depth: 0,
            has_children: !self.data.events.is_empty() || !missing_event_tasks.is_empty(),
            expanded: events_expanded,
            done: false,
            ongoing: false,
        });
        if events_expanded {
            enum EventTopItem<'a> {
                UndatedEvent(&'a EventItem),
                UndatedTask(EntityRef, String),
            }
            let mut top_undated: Vec<EventTopItem<'_>> = self
                .data
                .events
                .iter()
                .filter(|e| event_missing_start(e))
                .map(EventTopItem::UndatedEvent)
                .chain(
                    missing_event_tasks
                        .into_iter()
                        .map(|(entity, name)| EventTopItem::UndatedTask(entity, name)),
                )
                .collect();
            top_undated.sort_by(|a, b| {
                let name_a = match a {
                    EventTopItem::UndatedEvent(e) => e.name.as_str(),
                    EventTopItem::UndatedTask(_, n) => n.as_str(),
                };
                let name_b = match b {
                    EventTopItem::UndatedEvent(e) => e.name.as_str(),
                    EventTopItem::UndatedTask(_, n) => n.as_str(),
                };
                name_a.to_lowercase().cmp(&name_b.to_lowercase())
            });

            for item in top_undated {
                match item {
                    EventTopItem::UndatedEvent(event) => {
                        self.push_event_rows(event, &mut rows);
                    }
                    EventTopItem::UndatedTask(entity_ref, name) => {
                        let ongoing = self.entity_ongoing_status(&entity_ref);
                        rows.push(TreeRow {
                            id: TreeNodeId::InMissingDate(entity_ref),
                            name,
                            depth: 1,
                            has_children: false,
                            expanded: false,
                            done: false,
                            ongoing,
                        });
                    }
                }
            }

            for event in &self.data.events {
                if !event_missing_start(event) {
                    self.push_event_rows(event, &mut rows);
                }
            }
        }

        // 4. projects section
        let projects_id = TreeNodeId::Section(SectionKind::Projects);
        let projects_expanded = self.expanded.contains(&projects_id);
        let mut missing_project_tasks: Vec<(EntityRef, String)> = Vec::new();
        collect_missing_project_tasks_in(
            &[],
            &self.data.projects,
            &mut missing_project_tasks,
        );
        missing_project_tasks.sort_by_key(|a| a.1.to_lowercase());
        rows.push(TreeRow {
            id: projects_id,
            name: SectionKind::Projects.label().to_string(),
            depth: 0,
            has_children: !self.data.projects.is_empty() || !missing_project_tasks.is_empty(),
            expanded: projects_expanded,
            done: false,
            ongoing: false,
        });
        if projects_expanded {
            for (entity_ref, name) in missing_project_tasks {
                let ongoing = self.entity_ongoing_status(&entity_ref);
                rows.push(TreeRow {
                    id: TreeNodeId::InMissingDate(entity_ref),
                    name,
                    depth: 1,
                    has_children: false,
                    expanded: false,
                    done: false,
                    ongoing,
                });
            }
            for project in &self.data.projects {
                self.push_project_rows(Vec::new(), project, 1, &mut rows);
            }
        }

        self.rows = rows;
        if self.rows.is_empty() {
            self.selected_index = 0;
            return;
        }

        if let Some(target) = previous_id {
            if let Some(pos) = self.rows.iter().position(|r| r.id == target) {
                self.selected_index = pos;
                return;
            }
            if let Some(target_entity) = target.entity_ref()
                && let Some(pos) = self
                    .rows
                    .iter()
                    .position(|r| r.id.entity_ref() == Some(target_entity))
            {
                self.selected_index = pos;
                return;
            }
        }

        self.selected_index = self.selected_index.min(self.rows.len() - 1);
    }

    fn push_project_rows(
        &self,
        mut parent_path: Vec<String>,
        project: &ProjectItem,
        depth: usize,
        out: &mut Vec<TreeRow>,
    ) {
        parent_path.push(project.slug.clone());
        let project_id = TreeNodeId::Entity(EntityRef::Project {
            path: parent_path.clone(),
        });
        let project_expanded = self.expanded.contains(&project_id);
        out.push(TreeRow {
            id: project_id,
            name: project.name.clone(),
            depth,
            has_children: !project.projects.is_empty() || !project.tasks.is_empty(),
            expanded: project_expanded,
            done: project.done,
            ongoing: false,
        });
        if project_expanded {
            for sub in &project.projects {
                self.push_project_rows(parent_path.clone(), sub, depth + 1, out);
            }
            let owner = TaskOwner::Project(parent_path);
            for task in &project.tasks {
                self.push_task_rows(&owner, Vec::new(), task, depth + 1, out);
            }
        }
    }

    fn push_event_rows(&self, event: &EventItem, out: &mut Vec<TreeRow>) {
        let event_id = TreeNodeId::Entity(EntityRef::Event {
            slug: event.slug.clone(),
        });
        let event_expanded = self.expanded.contains(&event_id);
        out.push(TreeRow {
            id: event_id,
            name: event.name.clone(),
            depth: 1,
            has_children: !event.tasks.is_empty(),
            expanded: event_expanded,
            done: event.done,
            ongoing: event.ongoing,
        });
        if event_expanded {
            let owner = TaskOwner::Event(event.slug.clone());
            for task in &event.tasks {
                self.push_task_rows(&owner, Vec::new(), task, 2, out);
            }
        }
    }

    fn push_task_rows(
        &self,
        owner: &TaskOwner,
        mut parent_path: Vec<String>,
        task: &TaskItem,
        depth: usize,
        out: &mut Vec<TreeRow>,
    ) {
        parent_path.push(task.slug.clone());
        let id = TreeNodeId::Entity(EntityRef::Task {
            owner: owner.clone(),
            path: parent_path.clone(),
        });
        let expanded = self.expanded.contains(&id);
        out.push(TreeRow {
            id,
            name: task.name.clone(),
            depth,
            has_children: !task.subtasks.is_empty(),
            expanded,
            done: task.done,
            ongoing: task.ongoing,
        });
        if expanded {
            for sub in &task.subtasks {
                self.push_task_rows(owner, parent_path.clone(), sub, depth + 1, out);
            }
        }
    }

    pub fn collect_todays_items(&self) -> Vec<(EntityRef, String)> {
        let mut items: Vec<(Option<NaiveDateTime>, EntityRef, String)> = Vec::new();
        for event in &self.data.events {
            if event.done {
                continue;
            }
            if !event.ongoing
                && event_is_today(event, self.today)
                && !event_is_overdue(event, self.now)
            {
                items.push((
                    effective_event_datetime(event, self.today),
                    EntityRef::Event {
                        slug: event.slug.clone(),
                    },
                    event.name.clone(),
                ));
            }
            let owner = TaskOwner::Event(event.slug.clone());
            for task in &event.tasks {
                collect_matching_tasks(
                    &owner,
                    Vec::new(),
                    task,
                    self.now,
                    |t, now| {
                        !t.ongoing && task_is_due_today(t, now.date()) && !task_is_overdue(t, now)
                    },
                    &mut items,
                );
            }
        }
        collect_matching_project_tasks(
            &[],
            &self.data.projects,
            self.now,
            |t, now| !t.ongoing && task_is_due_today(t, now.date()) && !task_is_overdue(t, now),
            &mut items,
        );
        items.sort_by(|a, b| cmp_by_date_to_today(a.0, &a.2, b.0, &b.2, self.today));
        items
            .into_iter()
            .map(|(_, entity, name)| (entity, name))
            .collect()
    }

    pub fn collect_ongoing_tasks(&self) -> Vec<(EntityRef, String)> {
        let mut items: Vec<(Option<NaiveDateTime>, EntityRef, String)> = Vec::new();
        for event in &self.data.events {
            if event.done {
                continue;
            }
            if event_is_ongoing(event) {
                items.push((
                    overdue_event_datetime(event),
                    EntityRef::Event {
                        slug: event.slug.clone(),
                    },
                    event.name.clone(),
                ));
            }
            let owner = TaskOwner::Event(event.slug.clone());
            for task in &event.tasks {
                collect_matching_tasks(
                    &owner,
                    Vec::new(),
                    task,
                    self.now,
                    |t, _| task_is_ongoing(t),
                    &mut items,
                );
            }
        }
        collect_matching_project_tasks(
            &[],
            &self.data.projects,
            self.now,
            |t, _| task_is_ongoing(t),
            &mut items,
        );
        items.sort_by(|a, b| cmp_overdue_items(a.0, &a.2, b.0, &b.2));
        items
            .into_iter()
            .map(|(_, entity, name)| (entity, name))
            .collect()
    }

    pub fn collect_overdue_tasks(&self) -> Vec<(EntityRef, String)> {
        let mut items: Vec<(Option<NaiveDateTime>, EntityRef, String)> = Vec::new();
        for event in &self.data.events {
            if event.done {
                continue;
            }
            if !event.ongoing && event_is_overdue(event, self.now) {
                items.push((
                    overdue_event_datetime(event),
                    EntityRef::Event {
                        slug: event.slug.clone(),
                    },
                    event.name.clone(),
                ));
            }
            let owner = TaskOwner::Event(event.slug.clone());
            for task in &event.tasks {
                collect_matching_tasks(
                    &owner,
                    Vec::new(),
                    task,
                    self.now,
                    |t, now| !t.ongoing && task_is_overdue(t, now),
                    &mut items,
                );
            }
        }
        collect_matching_project_tasks(
            &[],
            &self.data.projects,
            self.now,
            |t, now| !t.ongoing && task_is_overdue(t, now),
            &mut items,
        );
        items.sort_by(|a, b| cmp_overdue_items(a.0, &a.2, b.0, &b.2));
        items
            .into_iter()
            .map(|(_, entity, name)| (entity, name))
            .collect()
    }

    pub fn reload_from_disk(&mut self, preferred_selection: Option<TreeNodeId>) -> Result<()> {
        self.data = self.storage.load_all_with_date(self.today)?;
        self.rebuild_rows(preferred_selection);
        Ok(())
    }

    pub fn find_event(&self, slug: &str) -> Option<&EventItem> {
        self.data.events.iter().find(|e| e.slug == slug)
    }

    pub fn find_project(&self, path: &[String]) -> Option<&ProjectItem> {
        let mut current_list = &self.data.projects;
        let mut found: Option<&ProjectItem> = None;
        for slug in path {
            let item = current_list.iter().find(|p| p.slug == *slug)?;
            found = Some(item);
            current_list = &item.projects;
        }
        found
    }

    pub fn find_task(&self, owner: &TaskOwner, path: &[String]) -> Option<&TaskItem> {
        let mut current_list = match owner {
            TaskOwner::Event(slug) => &self.find_event(slug)?.tasks,
            TaskOwner::Project(proj_path) => &self.find_project(proj_path)?.tasks,
        };
        let mut found: Option<&TaskItem> = None;
        for slug in path {
            let item = current_list.iter().find(|t| t.slug == *slug)?;
            found = Some(item);
            current_list = &item.subtasks;
        }
        found
    }

    /// Returns display name, file path, and raw Markdown for an `EntityRef`.
    pub fn entity_details(&self, entity: &EntityRef) -> Option<(&str, &PathBuf, &str)> {
        match entity {
            EntityRef::Event { slug } => self
                .find_event(slug)
                .map(|e| (e.name.as_str(), &e.file_path, e.raw_markdown.as_str())),
            EntityRef::Project { path } => self
                .find_project(path)
                .map(|p| (p.name.as_str(), &p.file_path, p.raw_markdown.as_str())),
            EntityRef::Task { owner, path } => self
                .find_task(owner, path)
                .map(|t| (t.name.as_str(), &t.file_path, t.raw_markdown.as_str())),
        }
    }

    fn entity_done_status(&self, entity: &EntityRef) -> Option<bool> {
        match entity {
            EntityRef::Event { slug } => self.find_event(slug).map(|e| e.done),
            EntityRef::Project { path } => self.find_project(path).map(|p| p.done),
            EntityRef::Task { owner, path } => self.find_task(owner, path).map(|t| t.done),
        }
    }

    /// Returns a human-readable path breadcrumb for the status bar.
    pub fn target_breadcrumb(&self) -> String {
        let Some(row) = self.selected_row() else {
            return "none".to_string();
        };
        match &row.id {
            TreeNodeId::Section(sec) => sec.label().to_string(),
            TreeNodeId::InTodays(entity) => {
                format!(
                    "{} > {}",
                    SectionKind::Todays.label(),
                    self.entity_breadcrumb(entity)
                )
            }
            TreeNodeId::InOngoing(entity) => {
                format!(
                    "{} > {}",
                    SectionKind::Ongoing.label(),
                    self.entity_breadcrumb(entity)
                )
            }
            TreeNodeId::InOverdue(entity) => {
                format!(
                    "{} > {}",
                    SectionKind::Overdue.label(),
                    self.entity_breadcrumb(entity)
                )
            }
            TreeNodeId::InMissingDate(entity) | TreeNodeId::Entity(entity) => {
                self.entity_breadcrumb(entity)
            }
        }
    }

    fn entity_breadcrumb(&self, entity: &EntityRef) -> String {
        match entity {
            EntityRef::Event { slug } => {
                let name = self.find_event(slug).map(|e| e.name.as_str()).unwrap_or(slug);
                format!("events > {name}")
            }
            EntityRef::Project { path } => {
                let mut parts = vec!["projects".to_string()];
                let mut list = &self.data.projects;
                for slug in path {
                    if let Some(proj) = list.iter().find(|p| p.slug == *slug) {
                        parts.push(proj.name.clone());
                        list = &proj.projects;
                    } else {
                        parts.push(slug.clone());
                        break;
                    }
                }
                parts.join(" > ")
            }
            EntityRef::Task { owner, path } => {
                let mut parts = Vec::new();
                let owner_tasks = match owner {
                    TaskOwner::Event(slug) => {
                        parts.push("events".to_string());
                        if let Some(e) = self.find_event(slug) {
                            parts.push(e.name.clone());
                            Some(&e.tasks)
                        } else {
                            parts.push(slug.clone());
                            None
                        }
                    }
                    TaskOwner::Project(proj_path) => {
                        parts.push("projects".to_string());
                        let mut list = &self.data.projects;
                        let mut last_tasks = None;
                        for (idx, slug) in proj_path.iter().enumerate() {
                            if let Some(proj) = list.iter().find(|p| p.slug == *slug) {
                                parts.push(proj.name.clone());
                                list = &proj.projects;
                                if idx + 1 == proj_path.len() {
                                    last_tasks = Some(&proj.tasks);
                                }
                            } else {
                                parts.push(slug.clone());
                                break;
                            }
                        }
                        last_tasks
                    }
                };
                if let Some(tasks) = owner_tasks {
                    let mut list = tasks;
                    for slug in path {
                        if let Some(task) = list.iter().find(|t| t.slug == *slug) {
                            parts.push(task.name.clone());
                            list = &task.subtasks;
                        } else {
                            parts.push(slug.clone());
                            break;
                        }
                    }
                } else {
                    parts.extend(path.iter().cloned());
                }
                parts.join(" > ")
            }
        }
    }

    fn focus_mode(&self) -> AppMode {
        if self.panel_mode == PanelMode::Details && self.return_mode == AppMode::Details {
            AppMode::Details
        } else {
            AppMode::Normal
        }
    }

    /// Handles a keyboard event according to the active `AppMode`.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if self.show_update_popup {
            match key.code {
                KeyCode::Enter
                | KeyCode::Char('y')
                | KeyCode::Char('Y')
                | KeyCode::Char('u')
                | KeyCode::Char('U') => {
                    self.show_update_popup = false;
                    self.pending_update = true;
                    self.should_quit = true;
                }
                KeyCode::Esc
                | KeyCode::Char('n')
                | KeyCode::Char('N')
                | KeyCode::Char('d')
                | KeyCode::Char('D')
                | KeyCode::Char('q') => {
                    self.show_update_popup = false;
                    self.update_dismissed = true;
                }
                _ => {}
            }
            return;
        }

        match self.mode.clone() {
            AppMode::Normal => self.handle_normal_key(key),
            AppMode::Details => self.handle_details_key(key),
            AppMode::Command => self.handle_command_key(key),
            AppMode::FuzzySearch => self.handle_fuzzy_key(key),
            AppMode::Edit { vim_mode } => self.handle_edit_key(key, vim_mode),
            AppMode::ConfirmDelete { target, label } => {
                self.handle_confirm_delete_key(key, target, label)
            }
        }
    }

    fn handle_normal_key(&mut self, key: KeyEvent) {
        let code = key.code;
        let mods = key.modifiers;

        if let (KeyCode::Char(ch @ '0'..='9'), KeyModifiers::NONE) = (code, mods) {
            if ch != '0' || self.pending_count.is_some() {
                let digit = (ch as u8 - b'0') as usize;
                let next = self
                    .pending_count
                    .unwrap_or(0)
                    .saturating_mul(10)
                    .saturating_add(digit)
                    .min(isize::MAX as usize);
                self.pending_count = Some(next);
                self.pending_g = false;
            } else {
                self.pending_g = false;
            }
            return;
        }

        let count = self.pending_count.take();
        if code != KeyCode::Char('g') {
            self.pending_g = false;
        }
        if code != KeyCode::Char('f') {
            self.pending_f = false;
        }

        match (code, mods) {
            (KeyCode::Char('j'), KeyModifiers::NONE) | (KeyCode::Down, _) => {
                self.move_selection(count.unwrap_or(1) as isize);
            }
            (KeyCode::Char('k'), KeyModifiers::NONE) | (KeyCode::Up, _) => {
                self.move_selection(-(count.unwrap_or(1) as isize));
            }
            (KeyCode::Char('l'), KeyModifiers::NONE)
            | (KeyCode::Right, _)
            | (KeyCode::Enter, _) => {
                self.expand_or_toggle_selected(code == KeyCode::Enter);
            }
            (KeyCode::Char('h'), KeyModifiers::NONE) | (KeyCode::Left, _) => {
                self.collapse_or_parent();
            }
            (KeyCode::Char('g'), KeyModifiers::NONE) => {
                if self.pending_g {
                    self.selected_index = 0;
                    self.details_scroll = 0;
                    self.pending_g = false;
                } else {
                    self.pending_g = true;
                }
            }
            (KeyCode::Char('G'), KeyModifiers::SHIFT) | (KeyCode::Char('G'), KeyModifiers::NONE) => {
                if !self.rows.is_empty() {
                    self.selected_index = match count {
                        Some(line) => line.saturating_sub(1).min(self.rows.len() - 1),
                        None => self.rows.len() - 1,
                    };
                    self.details_scroll = 0;
                }
            }
            (KeyCode::Char('d'), KeyModifiers::CONTROL) | (KeyCode::PageDown, _)
                if self.panel_mode == PanelMode::Details =>
            {
                self.details_scroll = self.details_scroll.saturating_add(5);
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) | (KeyCode::PageUp, _)
                if self.panel_mode == PanelMode::Details =>
            {
                self.details_scroll = self.details_scroll.saturating_sub(5);
            }
            (KeyCode::Tab, _) if self.panel_mode == PanelMode::Details => {
                self.mode = AppMode::Details;
                self.pending_g = false;
                self.clear_status();
            }
            (KeyCode::Esc, _) if self.panel_mode == PanelMode::Details => {
                self.panel_mode = PanelMode::Hidden;
                self.details_scroll = 0;
                self.pending_g = false;
                self.clear_status();
            }
            (KeyCode::Char('/'), KeyModifiers::NONE) => {
                self.enter_command_mode("/");
            }
            (KeyCode::Char('f'), KeyModifiers::NONE) => {
                if self.pending_f {
                    self.enter_fuzzy_search();
                } else {
                    self.pending_f = true;
                }
            }
            (KeyCode::Char('q'), KeyModifiers::NONE) => {
                self.should_quit = true;
            }
            _ => {}
        }
    }

    fn handle_details_key(&mut self, key: KeyEvent) {
        let code = key.code;
        let mods = key.modifiers;

        if code != KeyCode::Char('g') {
            self.pending_g = false;
        }

        match (code, mods) {
            (KeyCode::Char('j'), KeyModifiers::NONE) | (KeyCode::Down, _) => {
                self.details_scroll = self.details_scroll.saturating_add(1);
            }
            (KeyCode::Char('k'), KeyModifiers::NONE) | (KeyCode::Up, _) => {
                self.details_scroll = self.details_scroll.saturating_sub(1);
            }
            (KeyCode::Char('d'), KeyModifiers::CONTROL) | (KeyCode::PageDown, _) => {
                self.details_scroll = self.details_scroll.saturating_add(5);
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) | (KeyCode::PageUp, _) => {
                self.details_scroll = self.details_scroll.saturating_sub(5);
            }
            (KeyCode::Char('g'), KeyModifiers::NONE) => {
                if self.pending_g {
                    self.details_scroll = 0;
                    self.pending_g = false;
                } else {
                    self.pending_g = true;
                }
            }
            (KeyCode::Char('G'), KeyModifiers::SHIFT) | (KeyCode::Char('G'), KeyModifiers::NONE) => {
                self.details_scroll = u16::MAX;
            }
            (KeyCode::Char('y'), KeyModifiers::NONE) => {
                self.yank_selected_details();
            }
            (KeyCode::Tab, _) | (KeyCode::Char('h'), KeyModifiers::NONE) | (KeyCode::Left, _) => {
                self.mode = AppMode::Normal;
                self.pending_g = false;
                self.clear_status();
            }
            (KeyCode::Esc, _) | (KeyCode::Char('q'), KeyModifiers::NONE) => {
                self.panel_mode = PanelMode::Hidden;
                self.mode = AppMode::Normal;
                self.details_scroll = 0;
                self.pending_g = false;
                self.clear_status();
            }
            _ => {}
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.rows.is_empty() {
            return;
        }
        let max_idx = self.rows.len() - 1;
        let next = if delta < 0 {
            self.selected_index.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected_index
                .saturating_add(delta as usize)
                .min(max_idx)
        };
        if next != self.selected_index {
            self.selected_index = next;
            self.details_scroll = 0;
        }
    }

    fn expand_or_toggle_selected(&mut self, toggle_if_open: bool) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        if !row.has_children {
            return;
        }
        if self.expanded.contains(&row.id) {
            if toggle_if_open {
                self.expanded.remove(&row.id);
                self.rebuild_rows(Some(row.id));
            }
        } else {
            self.expanded.insert(row.id.clone());
            self.rebuild_rows(Some(row.id));
        }
    }

    fn collapse_or_parent(&mut self) {
        let Some(row) = self.selected_row().cloned() else {
            return;
        };
        if row.has_children && self.expanded.contains(&row.id) {
            self.expanded.remove(&row.id);
            self.rebuild_rows(Some(row.id));
            return;
        }
        if row.depth == 0 {
            return;
        }
        for idx in (0..self.selected_index).rev() {
            if self.rows[idx].depth < row.depth {
                self.selected_index = idx;
                self.details_scroll = 0;
                break;
            }
        }
    }

    fn enter_command_mode(&mut self, initial: &str) {
        self.return_mode = match self.mode {
            AppMode::Details => AppMode::Details,
            _ => AppMode::Normal,
        };
        self.mode = AppMode::Command;
        self.command_input = initial.to_string();
        self.command_cursor = self.command_input.chars().count();
        self.command_selected = 0;
        self.project_dest_selected = 0;
        self.clear_status();
    }

    /// Returns true when the command input is currently accepting arguments for `/project` or `/task`.
    pub fn is_path_command_input(&self) -> bool {
        let trimmed = self.command_input.trim_start();
        let Some((cmd, _)) = trimmed.split_once(char::is_whitespace) else {
            return false;
        };
        cmd.eq_ignore_ascii_case("/project") || cmd.eq_ignore_ascii_case("/task")
    }

    /// Resolves a sequence of project path segments (matching `slug` or `name` case-insensitively)
    /// against `self.data.projects`, returning canonical slugs if every segment exists.
    fn resolve_project_path(&self, segments: &[&str]) -> Option<Vec<String>> {
        let mut current: &[ProjectItem] = &self.data.projects;
        let mut resolved = Vec::with_capacity(segments.len());
        for seg in segments {
            let found = current
                .iter()
                .find(|p| p.slug.eq_ignore_ascii_case(seg) || p.name.eq_ignore_ascii_case(seg))?;
            resolved.push(found.slug.clone());
            current = &found.projects;
        }
        Some(resolved)
    }

    /// Returns the base project path for `/project <name>` when no `/` path separator is given:
    /// the selected project itself, or the owning project if a project task/subtask is selected
    /// (including via `Today` or missing-date symlinks). Otherwise returns root (`Vec::new()`).
    fn current_project_scope(&self) -> Vec<String> {
        match self.selected_row().map(|r| &r.id) {
            Some(
                TreeNodeId::Entity(EntityRef::Project { path })
                | TreeNodeId::InTodays(EntityRef::Project { path })
                | TreeNodeId::Entity(EntityRef::Task {
                    owner: TaskOwner::Project(path),
                    ..
                })
                | TreeNodeId::InTodays(EntityRef::Task {
                    owner: TaskOwner::Project(path),
                    ..
                })
                | TreeNodeId::InMissingDate(EntityRef::Task {
                    owner: TaskOwner::Project(path),
                    ..
                }),
            ) => path.clone(),
            _ => Vec::new(),
        }
    }

    /// Returns the base `(TaskOwner, task_path, due_today)` scope for `/task` based on the
    /// currently selected tree row. For `Today` header, points at `inbox` (even if not yet on disk).
    fn current_task_scope(&self) -> Option<(TaskOwner, Vec<String>, bool)> {
        match self.selected_row().map(|r| &r.id) {
            Some(TreeNodeId::Section(SectionKind::Todays)) => {
                Some((TaskOwner::Project(vec!["inbox".to_string()]), Vec::new(), true))
            }
            Some(TreeNodeId::InTodays(entity)) => match entity {
                EntityRef::Event { slug } => Some((TaskOwner::Event(slug.clone()), Vec::new(), true)),
                EntityRef::Project { path } => {
                    Some((TaskOwner::Project(path.clone()), Vec::new(), true))
                }
                EntityRef::Task { owner, path } => Some((owner.clone(), path.clone(), true)),
            },
            Some(TreeNodeId::Entity(entity) | TreeNodeId::InMissingDate(entity)) => match entity {
                EntityRef::Event { slug } => {
                    Some((TaskOwner::Event(slug.clone()), Vec::new(), false))
                }
                EntityRef::Project { path } => {
                    Some((TaskOwner::Project(path.clone()), Vec::new(), false))
                }
                EntityRef::Task { owner, path } => Some((owner.clone(), path.clone(), false)),
            },
            _ => None,
        }
    }

    /// Walks `segments` starting from global root (`projects` + `events`) for `/task`.
    /// Level 0 matches a top-level project (preferred) or event.
    /// Once inside a project (with empty `task_path`), segments traverse nested sub-projects
    /// or direct tasks. Once inside a task (or an event), segments traverse tasks/subtasks only.
    fn resolve_task_path_from_root(&self, segments: &[&str]) -> Option<(TaskOwner, Vec<String>)> {
        let (&first, rest) = segments.split_first()?;
        let mut cur_owner = if let Some(proj) = self
            .data
            .projects
            .iter()
            .find(|p| p.slug.eq_ignore_ascii_case(first) || p.name.eq_ignore_ascii_case(first))
        {
            TaskOwner::Project(vec![proj.slug.clone()])
        } else if let Some(ev) = self
            .data
            .events
            .iter()
            .find(|e| e.slug.eq_ignore_ascii_case(first) || e.name.eq_ignore_ascii_case(first))
        {
            TaskOwner::Event(ev.slug.clone())
        } else {
            return None;
        };
        let mut cur_task_path: Vec<String> = Vec::new();

        for seg in rest {
            if cur_task_path.is_empty() {
                match &cur_owner {
                    TaskOwner::Project(proj_path) => {
                        let proj = self.find_project(proj_path)?;
                        if let Some(sub) = proj.projects.iter().find(|p| {
                            p.slug.eq_ignore_ascii_case(seg) || p.name.eq_ignore_ascii_case(seg)
                        }) {
                            let mut next = proj_path.clone();
                            next.push(sub.slug.clone());
                            cur_owner = TaskOwner::Project(next);
                        } else if let Some(task) = proj.tasks.iter().find(|t| {
                            t.slug.eq_ignore_ascii_case(seg) || t.name.eq_ignore_ascii_case(seg)
                        }) {
                            cur_task_path.push(task.slug.clone());
                        } else {
                            return None;
                        }
                    }
                    TaskOwner::Event(slug) => {
                        let ev = self.find_event(slug)?;
                        let task = ev.tasks.iter().find(|t| {
                            t.slug.eq_ignore_ascii_case(seg) || t.name.eq_ignore_ascii_case(seg)
                        })?;
                        cur_task_path.push(task.slug.clone());
                    }
                }
            } else {
                let task = self.find_task(&cur_owner, &cur_task_path)?;
                let sub = task.subtasks.iter().find(|t| {
                    t.slug.eq_ignore_ascii_case(seg) || t.name.eq_ignore_ascii_case(seg)
                })?;
                cur_task_path.push(sub.slug.clone());
            }
        }

        Some((cur_owner, cur_task_path))
    }

    /// Returns `(replace_start_byte, leaf_prefix, matching_names)` for single-level
    /// shell-style path completion on the active comma-separated segment of `/project <path>`
    /// or `/task <path>`. For `/task`, completion always starts from global root
    /// (top-level projects and events) regardless of the selected row.
    /// Returns `None` when not in a path command, when a parent segment does not exist,
    /// or when there are zero matching children at the current level.
    pub fn active_path_completion(&self) -> Option<(usize, String, Vec<String>)> {
        let lead_ws = self.command_input.len() - self.command_input.trim_start().len();
        let trimmed = &self.command_input[lead_ws..];
        let (cmd, after_cmd) = trimmed.split_once(char::is_whitespace)?;
        let is_project = cmd.eq_ignore_ascii_case("/project");
        let is_task = cmd.eq_ignore_ascii_case("/task");
        if !is_project && !is_task {
            return None;
        }
        let args_offset = lead_ws + trimmed.len() - after_cmd.len();
        let args = &self.command_input[args_offset..];
        let seg_rel = args.rfind(',').map(|i| i + 1).unwrap_or(0);
        let seg_raw = &args[seg_rel..];
        let seg_lead_ws = seg_raw.len() - seg_raw.trim_start().len();
        let seg_offset = args_offset + seg_rel + seg_lead_ws;
        let seg = &self.command_input[seg_offset..];

        let (replace_start, parent_segments, leaf_prefix): (usize, Vec<&str>, &str) =
            if let Some(slash_idx) = seg.rfind('/') {
                let parent_part = &seg[..slash_idx];
                let segs: Vec<&str> = parent_part
                    .split('/')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect();
                (seg_offset + slash_idx + 1, segs, &seg[slash_idx + 1..])
            } else {
                (seg_offset, Vec::new(), seg)
            };

        let leaf_lower = leaf_prefix.to_lowercase();
        let matches_leaf = |name: &str, slug: &str| {
            leaf_lower.is_empty()
                || name.to_lowercase().starts_with(&leaf_lower)
                || slug.to_lowercase().starts_with(&leaf_lower)
        };

        let mut matches: Vec<String> = if is_project {
            let mut children: &[ProjectItem] = &self.data.projects;
            for parent in &parent_segments {
                let found = children.iter().find(|p| {
                    p.slug.eq_ignore_ascii_case(parent) || p.name.eq_ignore_ascii_case(parent)
                })?;
                children = &found.projects;
            }
            children
                .iter()
                .filter(|p| !p.done && matches_leaf(&p.name, &p.slug))
                .map(|p| p.name.clone())
                .collect()
        } else {
            let mut names = Vec::new();
            if parent_segments.is_empty() {
                for p in &self.data.projects {
                    if !p.done && matches_leaf(&p.name, &p.slug) {
                        names.push(p.name.clone());
                    }
                }
                for e in &self.data.events {
                    if !e.done && matches_leaf(&e.name, &e.slug) {
                        names.push(e.name.clone());
                    }
                }
            } else {
                let (cur_owner, cur_task_path) =
                    self.resolve_task_path_from_root(&parent_segments)?;
                if cur_task_path.is_empty() {
                    match &cur_owner {
                        TaskOwner::Project(proj_path) => {
                            let proj = self.find_project(proj_path)?;
                            for p in &proj.projects {
                                if !p.done && matches_leaf(&p.name, &p.slug) {
                                    names.push(p.name.clone());
                                }
                            }
                            for t in &proj.tasks {
                                if !t.done && matches_leaf(&t.name, &t.slug) {
                                    names.push(t.name.clone());
                                }
                            }
                        }
                        TaskOwner::Event(slug) => {
                            let ev = self.find_event(slug)?;
                            for t in &ev.tasks {
                                if !t.done && matches_leaf(&t.name, &t.slug) {
                                    names.push(t.name.clone());
                                }
                            }
                        }
                    }
                } else {
                    let task = self.find_task(&cur_owner, &cur_task_path)?;
                    for t in &task.subtasks {
                        if !t.done && matches_leaf(&t.name, &t.slug) {
                            names.push(t.name.clone());
                        }
                    }
                }
            }
            names
        };

        matches.sort_by_key(|name| name.to_lowercase());
        matches.dedup_by(|a, b| a.eq_ignore_ascii_case(b));

        if matches.is_empty() {
            None
        } else {
            Some((replace_start, leaf_prefix.to_string(), matches))
        }
    }

    fn yank_selected_details(&mut self) {
        let Some(row) = self.selected_row() else {
            return;
        };
        match &row.id {
            TreeNodeId::Section(kind) => {
                let text_widget = crate::ui::markdown::section_summary_text(*kind, self);
                let plain = text_widget
                    .lines
                    .iter()
                    .map(|l| {
                        l.spans
                            .iter()
                            .map(|s| s.content.as_ref())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let label = kind.label();
                self.yank_register = YankRegister {
                    text: plain,
                    linewise: true,
                };
                self.set_status(format!("Yanked \"{label}\""), false);
            }
            TreeNodeId::InTodays(entity)
            | TreeNodeId::InOngoing(entity)
            | TreeNodeId::InOverdue(entity)
            | TreeNodeId::InMissingDate(entity)
            | TreeNodeId::Entity(entity) => {
                if let Some((name, _, raw)) = self.entity_details(entity) {
                    let name = name.to_string();
                    self.yank_register = YankRegister {
                        text: raw.to_string(),
                        linewise: true,
                    };
                    self.set_status(format!("Yanked \"{name}\""), false);
                }
            }
        }
    }

    fn enter_fuzzy_search(&mut self) {
        self.fuzzy_input.clear();
        self.fuzzy_cursor = 0;
        self.fuzzy_selected = 0;
        self.pending_f = false;
        self.pending_g = false;
        self.pending_count = None;
        self.clear_status();
        self.mode = AppMode::FuzzySearch;
    }

    /// Returns ranked fuzzy matches across all canonical entities (including collapsed ones).
    pub fn fuzzy_matches(&self) -> Vec<FuzzyMatch> {
        if self.fuzzy_input.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let events_section = TreeNodeId::Section(SectionKind::Events);
        for event in &self.data.events {
            let event_id = TreeNodeId::Entity(EntityRef::Event {
                slug: event.slug.clone(),
            });
            let breadcrumb = "events".to_string();
            if let Some(score) = fuzzy_score(&self.fuzzy_input, &event.name, &breadcrumb) {
                out.push(FuzzyMatch {
                    name: event.name.clone(),
                    breadcrumb,
                    target: event_id.clone(),
                    ancestors: vec![events_section.clone()],
                    done: event.done,
                    score,
                });
            }
            let owner = TaskOwner::Event(event.slug.clone());
            let mut ancestors = vec![events_section.clone(), event_id];
            let base_crumb = format!("events > {}", event.name);
            collect_fuzzy_task_matches(
                &owner,
                &[],
                &event.tasks,
                &base_crumb,
                &self.fuzzy_input,
                &mut ancestors,
                &mut out,
            );
        }

        let projects_section = TreeNodeId::Section(SectionKind::Projects);
        let mut proj_ancestors = vec![projects_section];
        collect_fuzzy_project_matches(
            &[],
            &self.data.projects,
            "projects",
            &self.fuzzy_input,
            &mut proj_ancestors,
            &mut out,
        );

        if !self.fuzzy_input.is_empty() {
            out.sort_by(|a, b| {
                b.score
                    .cmp(&a.score)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
        }
        out
    }

    fn handle_fuzzy_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.fuzzy_input.clear();
                self.fuzzy_cursor = 0;
                self.fuzzy_selected = 0;
                self.clear_status();
                self.mode = AppMode::Normal;
            }
            KeyCode::Tab | KeyCode::Down => {
                let len = self.fuzzy_matches().len();
                if len > 0 {
                    self.fuzzy_selected = (self.fuzzy_selected + 1) % len;
                }
            }
            KeyCode::BackTab | KeyCode::Up => {
                let len = self.fuzzy_matches().len();
                if len > 0 {
                    self.fuzzy_selected = (self.fuzzy_selected + len - 1) % len;
                }
            }
            KeyCode::Enter => {
                let matches = self.fuzzy_matches();
                if let Some(selected) = matches.get(self.fuzzy_selected) {
                    for anc in &selected.ancestors {
                        self.expanded.insert(anc.clone());
                    }
                    let target = selected.target.clone();
                    self.rebuild_rows(Some(target));
                    self.details_scroll = 0;
                }
                self.fuzzy_input.clear();
                self.fuzzy_cursor = 0;
                self.fuzzy_selected = 0;
                self.clear_status();
                self.mode = AppMode::Normal;
            }
            KeyCode::Backspace => {
                if self.fuzzy_cursor > 0 {
                    let idx = MarkdownEditor::byte_index(&self.fuzzy_input, self.fuzzy_cursor - 1);
                    self.fuzzy_input.remove(idx);
                    self.fuzzy_cursor -= 1;
                    self.fuzzy_selected = 0;
                }
            }
            KeyCode::Delete => {
                let len = self.fuzzy_input.chars().count();
                if self.fuzzy_cursor < len {
                    let idx = MarkdownEditor::byte_index(&self.fuzzy_input, self.fuzzy_cursor);
                    self.fuzzy_input.remove(idx);
                    self.fuzzy_selected = 0;
                }
            }
            KeyCode::Left => {
                self.fuzzy_cursor = self.fuzzy_cursor.saturating_sub(1);
            }
            KeyCode::Right => {
                let len = self.fuzzy_input.chars().count();
                self.fuzzy_cursor = (self.fuzzy_cursor + 1).min(len);
            }
            KeyCode::Home => {
                self.fuzzy_cursor = 0;
            }
            KeyCode::End => {
                self.fuzzy_cursor = self.fuzzy_input.chars().count();
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                let idx = MarkdownEditor::byte_index(&self.fuzzy_input, self.fuzzy_cursor);
                self.fuzzy_input.insert(idx, ch);
                self.fuzzy_cursor += 1;
                self.fuzzy_selected = 0;
            }
            _ => {}
        }
    }

    fn handle_command_key(&mut self, key: KeyEvent) {
        let mut input_changed = false;

        match key.code {
            KeyCode::Esc => {
                self.command_input.clear();
                self.command_cursor = 0;
                self.command_selected = 0;
                self.project_dest_selected = 0;
                self.mode = self.focus_mode();
                return;
            }
            KeyCode::Enter => {
                let trimmed = self.command_input.trim_start();
                let should_complete_prefix = !trimmed.contains(char::is_whitespace)
                    && (autocomplete_candidate(&self.command_input).is_some()
                        || (trimmed == "/" && self.command_selected > 0));
                if should_complete_prefix {
                    let matches = matching_commands(&self.command_input);
                    let idx = self.command_selected.min(matches.len().saturating_sub(1));
                    if let Some(spec) = matches.get(idx) {
                        self.command_input = format!("{} ", spec.name);
                        self.command_cursor = self.command_input.chars().count();
                        self.command_selected = 0;
                        self.project_dest_selected = 0;
                        return;
                    }
                }
                // If a single-level path completion is active, Enter ONLY fills `<name>/` (does not create)
                if let Some((replace_start, _, matches)) = self.active_path_completion()
                    && let Some(name) =
                        matches.get(self.project_dest_selected.min(matches.len().saturating_sub(1)))
                {
                    self.command_input.truncate(replace_start);
                    self.command_input.push_str(name);
                    self.command_input.push('/');
                    self.command_cursor = self.command_input.chars().count();
                    self.project_dest_selected = 0;
                    return;
                }
                let raw = std::mem::take(&mut self.command_input);
                self.command_cursor = 0;
                self.command_selected = 0;
                self.project_dest_selected = 0;
                self.mode = self.focus_mode();
                self.execute_command_line(&raw);
                return;
            }
            KeyCode::Tab => {
                if let Some((_, _, matches)) = self.active_path_completion() {
                    let len = matches.len();
                    self.project_dest_selected = (self.project_dest_selected + 1) % len;
                } else {
                    let len = matching_commands(&self.command_input).len();
                    if len > 0 {
                        self.command_selected = (self.command_selected + 1) % len;
                    }
                }
            }
            KeyCode::BackTab => {
                if let Some((_, _, matches)) = self.active_path_completion() {
                    let len = matches.len();
                    self.project_dest_selected = (self.project_dest_selected + len - 1) % len;
                } else {
                    let len = matching_commands(&self.command_input).len();
                    if len > 0 {
                        self.command_selected = (self.command_selected + len - 1) % len;
                    }
                }
            }
            KeyCode::Backspace => {
                if self.command_cursor > 0 {
                    let idx = MarkdownEditor::byte_index(&self.command_input, self.command_cursor - 1);
                    self.command_input.remove(idx);
                    self.command_cursor -= 1;
                    input_changed = true;
                }
            }
            KeyCode::Delete => {
                let len = self.command_input.chars().count();
                if self.command_cursor < len {
                    let idx = MarkdownEditor::byte_index(&self.command_input, self.command_cursor);
                    self.command_input.remove(idx);
                    input_changed = true;
                }
            }
            KeyCode::Left => {
                self.command_cursor = self.command_cursor.saturating_sub(1);
            }
            KeyCode::Right => {
                let len = self.command_input.chars().count();
                self.command_cursor = (self.command_cursor + 1).min(len);
            }
            KeyCode::Home => {
                self.command_cursor = 0;
            }
            KeyCode::End => {
                self.command_cursor = self.command_input.chars().count();
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                let idx = MarkdownEditor::byte_index(&self.command_input, self.command_cursor);
                self.command_input.insert(idx, ch);
                self.command_cursor += 1;
                input_changed = true;
            }
            _ => {}
        }

        if input_changed {
            self.command_selected = 0;
            self.project_dest_selected = 0;
        }
    }

    pub fn execute_command_line(&mut self, raw: &str) {
        let parsed = match parse_command(raw) {
            Ok(cmd) => cmd,
            Err(err) => {
                self.set_status(err, true);
                return;
            }
        };

        match parsed {
            ParsedCommand::Project(entries) => {
                if let Some(section) = self.restricted_creation_section() {
                    self.set_status(
                        format!("Cannot create projects, events, or tasks in {section}"),
                        true,
                    );
                    return;
                }
                let mut resolved_targets = Vec::with_capacity(entries.len());
                let mut seen: HashSet<(Vec<String>, String)> = HashSet::new();
                for entry in &entries {
                    let entry = entry.trim();
                    let (parent_path, leaf_name) = if let Some((parent_str, leaf_raw)) =
                        entry.rsplit_once('/')
                    {
                        let leaf = leaf_raw.trim();
                        if leaf.is_empty() {
                            self.set_status("Project name cannot be empty", true);
                            return;
                        }
                        let parent_segs: Vec<&str> = parent_str
                            .split('/')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect();
                        let Some(path) = self.resolve_project_path(&parent_segs) else {
                            self.set_status(
                                format!("Parent project \"{}\" not found", parent_str.trim()),
                                true,
                            );
                            return;
                        };
                        (path, leaf.to_string())
                    } else {
                        (self.current_project_scope(), entry.to_string())
                    };
                    let slug = slugify(&leaf_name);
                    if self.project_sibling_exists(&parent_path, &leaf_name, None)
                        || !seen.insert((parent_path.clone(), slug))
                    {
                        self.set_status(
                            format!("Project \"{leaf_name}\" already exists here"),
                            true,
                        );
                        return;
                    }
                    resolved_targets.push((parent_path, leaf_name));
                }

                let mut created = Vec::with_capacity(resolved_targets.len());
                for (parent_path, leaf_name) in &resolved_targets {
                    match self.storage.create_project_in(parent_path, leaf_name) {
                        Ok(entity) => {
                            self.expanded
                                .insert(TreeNodeId::Section(SectionKind::Projects));
                            if let EntityRef::Project { path } = &entity {
                                for len in 1..=path.len() {
                                    self.expanded.insert(TreeNodeId::Entity(EntityRef::Project {
                                        path: path[..len].to_vec(),
                                    }));
                                }
                            }
                            created.push(entity);
                        }
                        Err(err) => {
                            if let Some(last) = created.last() {
                                let _ = self.reload_from_disk(Some(TreeNodeId::Entity(last.clone())));
                            }
                            self.set_status(err.to_string(), true);
                            return;
                        }
                    }
                }

                let Some(last) = created.last() else {
                    return;
                };
                if let Err(err) = self.reload_from_disk(Some(TreeNodeId::Entity(last.clone()))) {
                    self.set_status(format!("Created project, reload failed: {err}"), true);
                    return;
                }
                self.panel_mode = PanelMode::Hidden;
                self.mode = AppMode::Normal;
                self.sync.notify_local_change();
                if entries.len() == 1 {
                    self.set_status(format!("Created project \"{}\"", entries[0]), false);
                } else {
                    self.set_status(format!("Created {} projects", entries.len()), false);
                }
            }
            ParsedCommand::Event(names) => {
                if let Some(section) = self.restricted_creation_section() {
                    self.set_status(
                        format!("Cannot create projects, events, or tasks in {section}"),
                        true,
                    );
                    return;
                }
                let mut seen: HashSet<String> = HashSet::new();
                for name in &names {
                    let trimmed = name.trim();
                    let slug = slugify(trimmed);
                    if self.event_sibling_exists(trimmed, None) || !seen.insert(slug) {
                        self.set_status(format!("Event \"{trimmed}\" already exists"), true);
                        return;
                    }
                }
                self.create_batch(
                    &names,
                    "event",
                    |storage, name| storage.create_event(name),
                    |expanded, _| {
                        expanded.insert(TreeNodeId::Section(SectionKind::Events));
                    },
                    |entity| TreeNodeId::Entity(entity.clone()),
                );
            }
            ParsedCommand::Task(entries) => {
                if let Some(section) = self.restricted_creation_section() {
                    self.set_status(
                        format!("Cannot create projects, events, or tasks in {section}"),
                        true,
                    );
                    return;
                }
                let today_str = self.today.format("%Y-%m-%d").to_string();
                let is_today_header = matches!(
                    self.selected_row().map(|r| &r.id),
                    Some(TreeNodeId::Section(SectionKind::Todays))
                );

                let mut resolved_targets = Vec::with_capacity(entries.len());
                let mut seen: HashSet<(TaskOwner, Vec<String>, String)> = HashSet::new();
                let mut needs_inbox = false;
                for entry in &entries {
                    let entry = entry.trim();
                    let target = if let Some((parent_str, leaf_raw)) = entry.rsplit_once('/') {
                        let leaf = leaf_raw.trim();
                        if leaf.is_empty() {
                            self.set_status("Task name cannot be empty", true);
                            return;
                        }
                        let parent_segs: Vec<&str> = parent_str
                            .split('/')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect();
                        let Some((owner, path)) = self.resolve_task_path_from_root(&parent_segs)
                        else {
                            self.set_status(
                                format!("Parent \"{}\" not found", parent_str.trim()),
                                true,
                            );
                            return;
                        };
                        (owner, path, leaf.to_string(), None, false)
                    } else {
                        let Some((base_owner, base_task_path, in_todays)) =
                            self.current_task_scope()
                        else {
                            self.set_status("Select Today, an event, project, or task first", true);
                            return;
                        };
                        if is_today_header {
                            needs_inbox = true;
                        }
                        let due = if in_todays {
                            Some(today_str.clone())
                        } else {
                            None
                        };
                        (base_owner, base_task_path, entry.to_string(), due, in_todays)
                    };
                    let slug = slugify(&target.2);
                    if self.task_sibling_exists(&target.0, &target.1, &target.2, None)
                        || !seen.insert((target.0.clone(), target.1.clone(), slug))
                    {
                        self.set_status(
                            format!("Task \"{}\" already exists here", target.2),
                            true,
                        );
                        return;
                    }
                    resolved_targets.push(target);
                }

                if needs_inbox && let Err(err) = self.storage.ensure_project("inbox", "Inbox") {
                    self.set_status(format!("Failed to prepare Inbox: {err}"), true);
                    return;
                }

                self.create_task_targets(&resolved_targets, &entries);
            }
            ParsedCommand::Details => {
                if self.selected_row().is_none() {
                    self.set_status("No item selected", true);
                    return;
                }
                self.panel_mode = PanelMode::Details;
                self.mode = AppMode::Normal;
                self.details_scroll = 0;
                self.pending_g = false;
                self.pending_count = None;
                self.set_status("Read-only details (Tab: right pane, Esc: close)", false);
            }
            ParsedCommand::Edit => {
                let Some(entity) = self.selected_entity().cloned() else {
                    self.set_status("Select an event, project, or task to edit", true);
                    return;
                };
                let Some((_, path, raw_md)) = self.entity_details(&entity) else {
                    self.set_status("Selected entity could not be loaded", true);
                    return;
                };
                let path = path.clone();
                let raw_md = raw_md.to_string();
                self.editor.load(entity, path, &raw_md);
                self.panel_mode = PanelMode::Edit;
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Normal,
                };
                self.set_status("Vim editor (i insert, :w save, :wq save & exit)", false);
            }
            ParsedCommand::Done => {
                let Some(entity) = self.selected_entity().cloned() else {
                    self.set_status("Select an event, project, or task to mark done", true);
                    return;
                };
                let Some((name, path, _)) = self.entity_details(&entity) else {
                    self.set_status("Selected entity could not be loaded", true);
                    return;
                };
                let label = name.to_string();
                let path = path.clone();
                let next_done = !self.entity_done_status(&entity).unwrap_or(false);
                if let Err(err) = self.storage.set_markdown_done(&path, next_done) {
                    self.set_status(format!("Failed to update status: {err}"), true);
                    return;
                }
                let preferred = self.selected_row().map(|r| r.id.clone());
                if let Err(err) = self.reload_from_disk(preferred) {
                    self.set_status(format!("Updated, reload failed: {err}"), true);
                    return;
                }
                self.details_scroll = 0;
                self.sync.notify_local_change();
                if next_done {
                    self.set_status(format!("Marked \"{label}\" as done"), false);
                } else {
                    self.set_status(format!("Reopened \"{label}\""), false);
                }
            }
            ParsedCommand::Ongoing => {
                let Some(entity) = self.selected_entity().cloned() else {
                    self.set_status("Select an event, task, or subtask to mark ongoing", true);
                    return;
                };
                let (label, file_path, current_ongoing) = match &entity {
                    EntityRef::Event { slug } => {
                        let Some(event) = self.find_event(slug) else {
                            self.set_status("Selected event could not be loaded", true);
                            return;
                        };
                        (event.name.clone(), event.file_path.clone(), event.ongoing)
                    }
                    EntityRef::Task { owner, path } => {
                        let Some(task) = self.find_task(owner, path) else {
                            self.set_status("Selected task could not be loaded", true);
                            return;
                        };
                        (task.name.clone(), task.file_path.clone(), task.ongoing)
                    }
                    EntityRef::Project { .. } => {
                        self.set_status("Select an event, task, or subtask to mark ongoing", true);
                        return;
                    }
                };
                let next_ongoing = !current_ongoing;
                if let Err(err) = self.storage.set_markdown_ongoing(&file_path, next_ongoing) {
                    self.set_status(format!("Failed to update status: {err}"), true);
                    return;
                }
                let preferred = self.selected_row().map(|r| r.id.clone());
                if let Err(err) = self.reload_from_disk(preferred) {
                    self.set_status(format!("Updated, reload failed: {err}"), true);
                    return;
                }
                self.details_scroll = 0;
                self.sync.notify_local_change();
                if next_ongoing {
                    self.set_status(format!("Marked \"{label}\" as ongoing"), false);
                } else {
                    self.set_status(format!("Cleared ongoing on \"{label}\""), false);
                }
            }
            ParsedCommand::Del => {
                let Some(entity) = self.selected_entity().cloned() else {
                    self.set_status("Select an event, project, or task to delete", true);
                    return;
                };
                let label = self
                    .entity_details(&entity)
                    .map(|(name, _, _)| name.to_string())
                    .unwrap_or_else(|| "item".to_string());
                self.mode = AppMode::ConfirmDelete {
                    target: entity,
                    label,
                };
                self.clear_status();
            }
            ParsedCommand::Login => {
                self.sync.trigger_login();
                self.set_status("Starting Google Drive sign-in...", false);
            }
            ParsedCommand::Logout => {
                self.sync.trigger_logout();
            }
            ParsedCommand::Update => {
                self.show_update_popup = false;
                self.pending_update = true;
                self.should_quit = true;
            }
        }
    }

    fn restricted_creation_section(&self) -> Option<&'static str> {
        match self.selected_row().map(|r| &r.id) {
            Some(TreeNodeId::Section(SectionKind::Overdue) | TreeNodeId::InOverdue(_)) => {
                Some("Overdue")
            }
            Some(TreeNodeId::Section(SectionKind::Ongoing) | TreeNodeId::InOngoing(_)) => {
                Some("Ongoing")
            }
            _ => None,
        }
    }

    fn entity_ongoing_status(&self, entity: &EntityRef) -> bool {
        match entity {
            EntityRef::Event { slug } => self.find_event(slug).is_some_and(event_is_ongoing),
            EntityRef::Task { owner, path } => {
                self.find_task(owner, path).is_some_and(task_is_ongoing)
            }
            EntityRef::Project { .. } => false,
        }
    }

    fn projects_at(&self, parent_path: &[String]) -> &[ProjectItem] {
        if parent_path.is_empty() {
            &self.data.projects
        } else {
            self.find_project(parent_path)
                .map(|p| p.projects.as_slice())
                .unwrap_or(&[])
        }
    }

    fn tasks_at(&self, owner: &TaskOwner, parent_path: &[String]) -> &[TaskItem] {
        if parent_path.is_empty() {
            match owner {
                TaskOwner::Event(slug) => self
                    .find_event(slug)
                    .map(|e| e.tasks.as_slice())
                    .unwrap_or(&[]),
                TaskOwner::Project(path) => self
                    .find_project(path)
                    .map(|p| p.tasks.as_slice())
                    .unwrap_or(&[]),
            }
        } else {
            self.find_task(owner, parent_path)
                .map(|t| t.subtasks.as_slice())
                .unwrap_or(&[])
        }
    }

    fn event_sibling_exists(&self, name: &str, exclude_slug: Option<&str>) -> bool {
        let slug = slugify(name);
        self.data.events.iter().any(|e| {
            exclude_slug != Some(e.slug.as_str())
                && (e.slug == slug || e.name.eq_ignore_ascii_case(name))
        })
    }

    fn project_sibling_exists(
        &self,
        parent_path: &[String],
        name: &str,
        exclude_slug: Option<&str>,
    ) -> bool {
        let slug = slugify(name);
        self.projects_at(parent_path).iter().any(|p| {
            exclude_slug != Some(p.slug.as_str())
                && (p.slug == slug || p.name.eq_ignore_ascii_case(name))
        })
    }

    fn task_sibling_exists(
        &self,
        owner: &TaskOwner,
        parent_path: &[String],
        name: &str,
        exclude_slug: Option<&str>,
    ) -> bool {
        let slug = slugify(name);
        self.tasks_at(owner, parent_path).iter().any(|t| {
            exclude_slug != Some(t.slug.as_str())
                && (t.slug == slug || t.name.eq_ignore_ascii_case(name))
        })
    }

    fn duplicate_sibling_error_for_entity(&self, entity: &EntityRef, new_name: &str) -> Option<String> {
        let new_name = new_name.trim();
        if new_name.is_empty() {
            return None;
        }
        match entity {
            EntityRef::Event { slug } if self.event_sibling_exists(new_name, Some(slug)) => {
                Some(format!("Event \"{new_name}\" already exists"))
            }
            EntityRef::Project { path } if !path.is_empty() => {
                let parent = &path[..path.len() - 1];
                let own_slug = path.last().map(String::as_str);
                if self.project_sibling_exists(parent, new_name, own_slug) {
                    Some(format!("Project \"{new_name}\" already exists here"))
                } else {
                    None
                }
            }
            EntityRef::Task { owner, path } if !path.is_empty() => {
                let parent = &path[..path.len() - 1];
                let own_slug = path.last().map(String::as_str);
                if self.task_sibling_exists(owner, parent, new_name, own_slug) {
                    Some(format!("Task \"{new_name}\" already exists here"))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn create_task_targets(
        &mut self,
        targets: &[(TaskOwner, Vec<String>, String, Option<String>, bool)],
        display_entries: &[String],
    ) {
        let mut created: Vec<(EntityRef, bool)> = Vec::with_capacity(targets.len());
        for (owner, parent_path, name, due, select_in_todays) in targets {
            match self
                .storage
                .create_task_with_due(owner, parent_path, name, due.as_deref())
            {
                Ok(entity) => {
                    if *select_in_todays {
                        self.expanded
                            .insert(TreeNodeId::Section(SectionKind::Todays));
                    }
                    match owner {
                        TaskOwner::Event(slug) => {
                            self.expanded
                                .insert(TreeNodeId::Section(SectionKind::Events));
                            self.expanded.insert(TreeNodeId::Entity(EntityRef::Event {
                                slug: slug.clone(),
                            }));
                        }
                        TaskOwner::Project(proj_path) => {
                            self.expanded
                                .insert(TreeNodeId::Section(SectionKind::Projects));
                            for len in 1..=proj_path.len() {
                                self.expanded
                                    .insert(TreeNodeId::Entity(EntityRef::Project {
                                        path: proj_path[..len].to_vec(),
                                    }));
                            }
                        }
                    }
                    for len in 1..=parent_path.len() {
                        self.expanded.insert(TreeNodeId::Entity(EntityRef::Task {
                            owner: owner.clone(),
                            path: parent_path[..len].to_vec(),
                        }));
                    }
                    created.push((entity, *select_in_todays));
                }
                Err(err) => {
                    if let Some((last, in_todays)) = created.last() {
                        let node = if *in_todays {
                            TreeNodeId::InTodays(last.clone())
                        } else {
                            TreeNodeId::Entity(last.clone())
                        };
                        let _ = self.reload_from_disk(Some(node));
                    }
                    self.set_status(err.to_string(), true);
                    return;
                }
            }
        }

        let Some((last, in_todays)) = created.last() else {
            return;
        };
        let target_node = if *in_todays {
            TreeNodeId::InTodays(last.clone())
        } else {
            TreeNodeId::Entity(last.clone())
        };
        if let Err(err) = self.reload_from_disk(Some(target_node)) {
            self.set_status(format!("Created task, reload failed: {err}"), true);
            return;
        }
        self.panel_mode = PanelMode::Hidden;
        self.mode = AppMode::Normal;
        self.sync.notify_local_change();
        if display_entries.len() == 1 {
            self.set_status(format!("Created task \"{}\"", display_entries[0]), false);
        } else {
            self.set_status(format!("Created {} tasks", display_entries.len()), false);
        }
    }

    fn create_batch(
        &mut self,
        names: &[String],
        noun: &str,
        mut create_one: impl FnMut(&Storage, &str) -> Result<EntityRef>,
        mut expand_for: impl FnMut(&mut HashSet<TreeNodeId>, &EntityRef),
        select_node: impl Fn(&EntityRef) -> TreeNodeId,
    ) {
        let mut created = Vec::with_capacity(names.len());
        for name in names {
            match create_one(&self.storage, name) {
                Ok(entity) => {
                    expand_for(&mut self.expanded, &entity);
                    created.push(entity);
                }
                Err(err) => {
                    if let Some(last) = created.last() {
                        let _ = self.reload_from_disk(Some(select_node(last)));
                    }
                    self.set_status(err.to_string(), true);
                    return;
                }
            }
        }

        let Some(last) = created.last() else {
            return;
        };
        if let Err(err) = self.reload_from_disk(Some(select_node(last))) {
            self.set_status(format!("Created {noun}, reload failed: {err}"), true);
            return;
        }
        self.panel_mode = PanelMode::Hidden;
        self.mode = AppMode::Normal;
        self.sync.notify_local_change();
        if names.len() == 1 {
            self.set_status(format!("Created {noun} \"{}\"", names[0]), false);
        } else {
            self.set_status(format!("Created {} {noun}s", names.len()), false);
        }
    }

    fn handle_edit_key(&mut self, key: KeyEvent, vim_mode: VimMode) {
        match vim_mode {
            VimMode::Normal => self.handle_vim_normal_key(key),
            VimMode::Insert => self.handle_vim_insert_key(key),
            VimMode::Command => self.handle_vim_command_key(key),
            VimMode::Search => self.handle_vim_search_key(key),
            VimMode::Visual => self.handle_vim_visual_key(key, VisualKind::Char),
            VimMode::VisualLine => self.handle_vim_visual_key(key, VisualKind::Line),
            VimMode::VisualBlock => self.handle_vim_visual_key(key, VisualKind::Block),
        }
    }

    fn handle_vim_motion_key(&mut self, code: KeyCode, mods: KeyModifiers) -> bool {
        match (code, mods) {
            (KeyCode::Char('h'), KeyModifiers::NONE) | (KeyCode::Left, _) => {
                self.editor.move_left_normal();
            }
            (KeyCode::Char('j'), KeyModifiers::NONE) | (KeyCode::Down, _) => {
                self.editor.move_down(true);
            }
            (KeyCode::Char('k'), KeyModifiers::NONE) | (KeyCode::Up, _) => {
                self.editor.move_up(true);
            }
            (KeyCode::Char('l'), KeyModifiers::NONE) | (KeyCode::Right, _) => {
                self.editor.move_right_normal();
            }
            (KeyCode::Char('w'), KeyModifiers::NONE) => {
                self.editor.move_word_forward();
            }
            (KeyCode::Char('b'), KeyModifiers::NONE) => {
                self.editor.move_word_backward();
            }
            (KeyCode::Char('0'), KeyModifiers::NONE) | (KeyCode::Home, _) => {
                self.editor.home();
            }
            (KeyCode::Char('$'), _) | (KeyCode::End, _) => {
                self.editor.end_normal();
            }
            (KeyCode::Char('g'), KeyModifiers::NONE) => {
                self.editor.pending_op = Some(PendingOp::Goto);
            }
            (KeyCode::Char('G'), _) => {
                self.editor.cursor_row = self.editor.lines.len().saturating_sub(1);
                self.editor.clamp_normal_col();
            }
            _ => return false,
        }
        true
    }

    fn handle_vim_normal_key(&mut self, key: KeyEvent) {
        let code = key.code;
        let mods = key.modifiers;

        if self.editor.pending_op.is_none()
            && let (KeyCode::Char(ch @ '0'..='9'), KeyModifiers::NONE) = (code, mods)
            && (ch != '0' || self.editor.pending_count.is_some())
        {
            let digit = (ch as u8 - b'0') as usize;
            let next = self
                .editor
                .pending_count
                .unwrap_or(0)
                .saturating_mul(10)
                .saturating_add(digit)
                .min(isize::MAX as usize);
            self.editor.pending_count = Some(next);
            return;
        }

        let count = self.editor.pending_count.take();

        if let Some(pending) = self.editor.pending_op.take() {
            match (pending, code) {
                (PendingOp::Goto, KeyCode::Char('g')) => {
                    self.editor.cursor_row = 0;
                    self.editor.clamp_normal_col();
                    return;
                }
                (PendingOp::Delete, KeyCode::Char('d')) => {
                    let row = self.editor.cursor_row;
                    self.yank_register = self.editor.delete_line_range(row, row);
                    self.clear_status();
                    return;
                }
                (PendingOp::Delete, KeyCode::Char('j')) => {
                    if let Some(reg) = self.editor.delete_lines_down() {
                        self.yank_register = reg;
                    }
                    self.clear_status();
                    return;
                }
                (PendingOp::Delete, KeyCode::Char('k')) => {
                    if let Some(reg) = self.editor.delete_lines_up() {
                        self.yank_register = reg;
                    }
                    self.clear_status();
                    return;
                }
                (PendingOp::Delete, KeyCode::Char('G')) => {
                    let row = self.editor.cursor_row;
                    let last = self.editor.lines.len().saturating_sub(1);
                    self.yank_register = self.editor.delete_line_range(row, last);
                    self.clear_status();
                    return;
                }
                (PendingOp::Delete, KeyCode::Char('g')) => {
                    self.editor.pending_op = Some(PendingOp::DeleteG);
                    return;
                }
                (PendingOp::DeleteG, KeyCode::Char('g')) => {
                    let row = self.editor.cursor_row;
                    self.yank_register = self.editor.delete_line_range(0, row);
                    self.clear_status();
                    return;
                }
                (PendingOp::Delete, KeyCode::Char('w')) => {
                    if let Some(reg) = self.editor.delete_motion(InlineMotion::WordForward) {
                        self.yank_register = reg;
                    }
                    self.clear_status();
                    return;
                }
                (PendingOp::Delete, KeyCode::Char('b')) => {
                    if let Some(reg) = self.editor.delete_motion(InlineMotion::WordBackward) {
                        self.yank_register = reg;
                    }
                    self.clear_status();
                    return;
                }
                (PendingOp::Delete, KeyCode::Char('$')) => {
                    if let Some(reg) = self.editor.delete_motion(InlineMotion::ToEnd) {
                        self.yank_register = reg;
                    }
                    self.clear_status();
                    return;
                }
                (PendingOp::Delete, KeyCode::Char('0')) => {
                    if let Some(reg) = self.editor.delete_motion(InlineMotion::ToStart) {
                        self.yank_register = reg;
                    }
                    self.clear_status();
                    return;
                }
                (PendingOp::Yank, KeyCode::Char('y')) => {
                    self.yank_register = self.editor.yank_line();
                    self.set_status("Yanked 1 line", false);
                    return;
                }
                (PendingOp::Yank, KeyCode::Char('w')) => {
                    self.yank_register = self.editor.yank_motion(InlineMotion::WordForward);
                    self.set_status("Yanked word", false);
                    return;
                }
                (PendingOp::Yank, KeyCode::Char('b')) => {
                    self.yank_register = self.editor.yank_motion(InlineMotion::WordBackward);
                    self.set_status("Yanked word backward", false);
                    return;
                }
                (PendingOp::Yank, KeyCode::Char('$')) => {
                    self.yank_register = self.editor.yank_motion(InlineMotion::ToEnd);
                    self.set_status("Yanked to end of line", false);
                    return;
                }
                (PendingOp::Yank, KeyCode::Char('0')) => {
                    self.yank_register = self.editor.yank_motion(InlineMotion::ToStart);
                    self.set_status("Yanked to start of line", false);
                    return;
                }
                (
                    PendingOp::FindChar {
                        forward,
                        till,
                        count,
                    },
                    KeyCode::Char(ch),
                ) if !mods.contains(KeyModifiers::CONTROL) => {
                    self.editor.last_inline_find = Some((ch, forward, till));
                    self.editor.find_char_on_line(ch, forward, till, count);
                    self.clear_status();
                    return;
                }
                _ => {}
            }
        }

        if self.handle_vim_motion_key(code, mods) {
            return;
        }

        match (code, mods) {
            (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                self.save_editor();
            }
            (KeyCode::Char('v'), KeyModifiers::NONE) => {
                self.editor.visual_anchor = Some((self.editor.cursor_row, self.editor.cursor_col));
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Visual,
                };
                self.clear_status();
            }
            (KeyCode::Char('V'), _) => {
                self.editor.visual_anchor = Some((self.editor.cursor_row, self.editor.cursor_col));
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::VisualLine,
                };
                self.clear_status();
            }
            (KeyCode::Char('q'), KeyModifiers::CONTROL) => {
                self.editor.visual_anchor = Some((self.editor.cursor_row, self.editor.cursor_col));
                self.editor.visual_desired_col = None;
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::VisualBlock,
                };
                self.clear_status();
            }
            (KeyCode::Char('x'), KeyModifiers::NONE) => {
                if let Some(reg) = self.editor.delete_char_normal() {
                    self.yank_register = reg;
                }
                self.clear_status();
            }
            (KeyCode::Char('X'), _) => {
                if let Some(reg) = self.editor.delete_char_before_normal() {
                    self.yank_register = reg;
                }
                self.clear_status();
            }
            (KeyCode::Char('D'), _) => {
                if let Some(reg) = self.editor.delete_motion(InlineMotion::ToEnd) {
                    self.yank_register = reg;
                }
                self.clear_status();
            }
            (KeyCode::Char('d'), KeyModifiers::NONE) => {
                self.editor.pending_op = Some(PendingOp::Delete);
            }
            (KeyCode::Char('y'), KeyModifiers::NONE) => {
                self.editor.pending_op = Some(PendingOp::Yank);
            }
            (KeyCode::Char('Y'), _) => {
                self.yank_register = self.editor.yank_line();
                self.set_status("Yanked 1 line", false);
            }
            (KeyCode::Char('p'), KeyModifiers::NONE) => {
                if self.editor.paste(&self.yank_register, true) {
                    self.clear_status();
                } else {
                    self.set_status("Nothing to paste", true);
                }
            }
            (KeyCode::Char('P'), _) => {
                if self.editor.paste(&self.yank_register, false) {
                    self.clear_status();
                } else {
                    self.set_status("Nothing to paste", true);
                }
            }
            (KeyCode::Char('u'), KeyModifiers::NONE) => {
                if self.editor.undo() {
                    self.set_status("Undid change", false);
                } else {
                    self.set_status("Already at oldest change", false);
                }
            }
            (KeyCode::Char('i'), KeyModifiers::NONE) => {
                self.editor.push_undo();
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Insert,
                };
                self.clear_status();
            }
            (KeyCode::Char('a'), KeyModifiers::NONE) => {
                self.editor.push_undo();
                if self.editor.current_line_chars() > 0 {
                    self.editor.cursor_col += 1;
                }
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Insert,
                };
                self.clear_status();
            }
            (KeyCode::Char('I'), _) => {
                self.editor.push_undo();
                self.editor.cursor_col = self.editor.first_non_whitespace_col();
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Insert,
                };
                self.clear_status();
            }
            (KeyCode::Char('A'), _) => {
                self.editor.push_undo();
                self.editor.end();
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Insert,
                };
                self.clear_status();
            }
            (KeyCode::Char('o'), KeyModifiers::NONE) => {
                self.editor.open_line_below();
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Insert,
                };
                self.clear_status();
            }
            (KeyCode::Char('O'), _) => {
                self.editor.open_line_above();
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Insert,
                };
                self.clear_status();
            }
            (KeyCode::Char('s'), KeyModifiers::NONE) => {
                if let Some(reg) = self.editor.substitute_chars(count.unwrap_or(1)) {
                    self.yank_register = reg;
                }
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Insert,
                };
                self.clear_status();
            }
            (KeyCode::Char('S'), _) => {
                if let Some(reg) = self.editor.substitute_line() {
                    self.yank_register = reg;
                }
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Insert,
                };
                self.clear_status();
            }
            (KeyCode::Esc, _) => {
                self.editor.active_search = None;
                self.clear_status();
            }
            (KeyCode::Char('f'), KeyModifiers::NONE) => {
                self.editor.pending_op = Some(PendingOp::FindChar {
                    forward: true,
                    till: false,
                    count: count.unwrap_or(1),
                });
            }
            (KeyCode::Char('F'), _) => {
                self.editor.pending_op = Some(PendingOp::FindChar {
                    forward: false,
                    till: false,
                    count: count.unwrap_or(1),
                });
            }
            (KeyCode::Char('t'), KeyModifiers::NONE) => {
                self.editor.pending_op = Some(PendingOp::FindChar {
                    forward: true,
                    till: true,
                    count: count.unwrap_or(1),
                });
            }
            (KeyCode::Char('T'), _) => {
                self.editor.pending_op = Some(PendingOp::FindChar {
                    forward: false,
                    till: true,
                    count: count.unwrap_or(1),
                });
            }
            (KeyCode::Char(';'), KeyModifiers::NONE) => {
                if let Some((ch, forward, till)) = self.editor.last_inline_find {
                    self.editor
                        .find_char_on_line(ch, forward, till, count.unwrap_or(1));
                }
            }
            (KeyCode::Char(','), KeyModifiers::NONE) => {
                if let Some((ch, forward, till)) = self.editor.last_inline_find {
                    self.editor
                        .find_char_on_line(ch, !forward, till, count.unwrap_or(1));
                }
            }
            (KeyCode::Char('/'), KeyModifiers::NONE) => {
                self.editor.search_origin = Some((
                    self.editor.cursor_row,
                    self.editor.cursor_col,
                    self.editor.scroll_row,
                ));
                self.editor.search_input.clear();
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Search,
                };
                self.clear_status();
            }
            (KeyCode::Char('n'), KeyModifiers::NONE) => {
                if let Some(pattern) = self.editor.last_search.clone() {
                    self.editor.active_search = Some(pattern.clone());
                    if !self.editor.find_pattern(&pattern, true, false) {
                        self.set_status(format!("Pattern not found: {pattern}"), true);
                    } else {
                        self.clear_status();
                    }
                } else {
                    self.set_status("No previous search pattern", true);
                }
            }
            (KeyCode::Char('N'), _) => {
                if let Some(pattern) = self.editor.last_search.clone() {
                    self.editor.active_search = Some(pattern.clone());
                    if !self.editor.find_pattern(&pattern, false, false) {
                        self.set_status(format!("Pattern not found: {pattern}"), true);
                    } else {
                        self.clear_status();
                    }
                } else {
                    self.set_status("No previous search pattern", true);
                }
            }
            (KeyCode::Char(':'), _) => {
                self.editor.ex_input.clear();
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Command,
                };
                self.clear_status();
            }
            _ => {}
        }
    }

    fn handle_vim_visual_key(&mut self, key: KeyEvent, kind: VisualKind) {
        let code = key.code;
        let mods = key.modifiers;

        if let Some(PendingOp::Goto) = self.editor.pending_op.take()
            && code == KeyCode::Char('g')
        {
            self.editor.cursor_row = 0;
            self.editor.clamp_normal_col();
            return;
        }

        if kind == VisualKind::Block {
            match (code, mods) {
                (KeyCode::Char('j'), KeyModifiers::NONE) | (KeyCode::Down, _) => {
                    let want = self.editor.visual_desired_col.unwrap_or(self.editor.cursor_col);
                    self.editor.visual_desired_col = Some(want);
                    if self.editor.cursor_row + 1 < self.editor.lines.len() {
                        self.editor.cursor_row += 1;
                    }
                    self.editor.cursor_col = want;
                    self.editor.clamp_normal_col();
                    return;
                }
                (KeyCode::Char('k'), KeyModifiers::NONE) | (KeyCode::Up, _) => {
                    let want = self.editor.visual_desired_col.unwrap_or(self.editor.cursor_col);
                    self.editor.visual_desired_col = Some(want);
                    self.editor.cursor_row = self.editor.cursor_row.saturating_sub(1);
                    self.editor.cursor_col = want;
                    self.editor.clamp_normal_col();
                    return;
                }
                _ => {}
            }
        }

        if self.handle_vim_motion_key(code, mods) {
            self.editor.visual_desired_col = None;
            return;
        }

        match (code, mods) {
            (KeyCode::Esc, _) => {
                self.editor.visual_anchor = None;
                self.editor.visual_desired_col = None;
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Normal,
                };
                self.clear_status();
            }
            (KeyCode::Char('v'), KeyModifiers::NONE) => {
                if kind == VisualKind::Char {
                    self.editor.visual_anchor = None;
                    self.mode = AppMode::Edit {
                        vim_mode: VimMode::Normal,
                    };
                } else {
                    self.mode = AppMode::Edit {
                        vim_mode: VimMode::Visual,
                    };
                }
                self.clear_status();
            }
            (KeyCode::Char('V'), _) => {
                if kind == VisualKind::Line {
                    self.editor.visual_anchor = None;
                    self.mode = AppMode::Edit {
                        vim_mode: VimMode::Normal,
                    };
                } else {
                    self.mode = AppMode::Edit {
                        vim_mode: VimMode::VisualLine,
                    };
                }
                self.clear_status();
            }
            (KeyCode::Char('q'), KeyModifiers::CONTROL) => {
                if kind == VisualKind::Block {
                    self.editor.visual_anchor = None;
                    self.mode = AppMode::Edit {
                        vim_mode: VimMode::Normal,
                    };
                } else {
                    self.mode = AppMode::Edit {
                        vim_mode: VimMode::VisualBlock,
                    };
                }
                self.clear_status();
            }
            (KeyCode::Char('I'), _) if kind == VisualKind::Block => {
                if self.editor.start_block_insert(false) {
                    self.mode = AppMode::Edit {
                        vim_mode: VimMode::Insert,
                    };
                    self.clear_status();
                }
            }
            (KeyCode::Char('A'), _) if kind == VisualKind::Block => {
                if self.editor.start_block_insert(true) {
                    self.mode = AppMode::Edit {
                        vim_mode: VimMode::Insert,
                    };
                    self.clear_status();
                }
            }
            (KeyCode::Char('o'), KeyModifiers::NONE) => {
                self.editor.swap_visual_anchor();
            }
            (KeyCode::Char('y'), KeyModifiers::NONE) | (KeyCode::Char('Y'), _) => {
                if let Some(reg) = self.editor.yank_visual(kind) {
                    let msg = match kind {
                        VisualKind::Line => {
                            let count = reg.text.lines().count().max(1);
                            format!("Yanked {count} line{}", if count == 1 { "" } else { "s" })
                        }
                        VisualKind::Block => "Yanked block".to_string(),
                        VisualKind::Char => "Yanked selection".to_string(),
                    };
                    self.yank_register = reg;
                    self.set_status(msg, false);
                }
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Normal,
                };
            }
            (KeyCode::Char('d'), KeyModifiers::NONE)
            | (KeyCode::Char('x'), KeyModifiers::NONE)
            | (KeyCode::Char('X'), _) => {
                if let Some(reg) = self.editor.delete_visual(kind, false) {
                    self.yank_register = reg;
                }
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Normal,
                };
                self.clear_status();
            }
            (KeyCode::Char('c'), KeyModifiers::NONE)
            | (KeyCode::Char('s'), KeyModifiers::NONE)
            | (KeyCode::Char('S'), _) => {
                if let Some(reg) = self.editor.delete_visual(kind, true) {
                    self.yank_register = reg;
                }
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Insert,
                };
                self.clear_status();
            }
            (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                self.save_editor();
            }
            _ => {}
        }
    }

    fn handle_vim_insert_key(&mut self, key: KeyEvent) {
        match (key.code, key.modifiers) {
            (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                self.save_editor();
            }
            (KeyCode::Esc, _) => {
                self.editor.finish_block_insert();
                if self.editor.cursor_col > 0 {
                    self.editor.cursor_col -= 1;
                }
                self.editor.clamp_normal_col();
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Normal,
                };
                self.clear_status();
            }
            (KeyCode::Enter, _) => self.editor.newline(),
            (KeyCode::Tab, _) => self.editor.insert_tab(),
            (KeyCode::Backspace, _) => self.editor.backspace(),
            (KeyCode::Delete, _) => self.editor.delete(),
            (KeyCode::Left, _) => self.editor.move_left(),
            (KeyCode::Right, _) => self.editor.move_right(),
            (KeyCode::Up, _) => self.editor.move_up(false),
            (KeyCode::Down, _) => self.editor.move_down(false),
            (KeyCode::Home, _) => self.editor.home(),
            (KeyCode::End, _) => self.editor.end(),
            (KeyCode::Char(ch), m) if !m.contains(KeyModifiers::CONTROL) => {
                self.editor.insert_char(ch);
            }
            _ => {}
        }
    }

    fn handle_vim_command_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.editor.ex_input.clear();
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Normal,
                };
            }
            KeyCode::Enter => {
                let cmd = self.editor.ex_input.trim().to_string();
                self.editor.ex_input.clear();
                self.execute_vim_ex_command(&cmd);
            }
            KeyCode::Backspace => {
                if self.editor.ex_input.pop().is_none() {
                    self.mode = AppMode::Edit {
                        vim_mode: VimMode::Normal,
                    };
                }
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.editor.ex_input.push(ch);
            }
            _ => {}
        }
    }

    fn handle_vim_search_key(&mut self, key: KeyEvent) {
        let mut changed = false;
        match key.code {
            KeyCode::Esc => {
                if let Some((r, c, s)) = self.editor.search_origin.take() {
                    self.editor.cursor_row = r;
                    self.editor.cursor_col = c;
                    self.editor.scroll_row = s;
                }
                self.editor.search_input.clear();
                self.editor.active_search = None;
                self.clear_status();
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Normal,
                };
                return;
            }
            KeyCode::Enter => {
                if !self.editor.search_input.is_empty() {
                    let pat = self.editor.search_input.clone();
                    self.editor.last_search = Some(pat.clone());
                    self.editor.active_search = Some(pat);
                } else {
                    self.editor.active_search = None;
                }
                self.editor.search_origin = None;
                self.editor.search_input.clear();
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Normal,
                };
                return;
            }
            KeyCode::Backspace => {
                if self.editor.search_input.pop().is_none() {
                    if let Some((r, c, s)) = self.editor.search_origin.take() {
                        self.editor.cursor_row = r;
                        self.editor.cursor_col = c;
                        self.editor.scroll_row = s;
                    }
                    self.editor.active_search = None;
                    self.clear_status();
                    self.mode = AppMode::Edit {
                        vim_mode: VimMode::Normal,
                    };
                    return;
                }
                changed = true;
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.editor.search_input.push(ch);
                changed = true;
            }
            _ => {}
        }

        if changed {
            if let Some((r, c, s)) = self.editor.search_origin {
                self.editor.cursor_row = r;
                self.editor.cursor_col = c;
                self.editor.scroll_row = s;
            }
            if self.editor.search_input.is_empty() {
                self.editor.active_search = None;
                self.clear_status();
            } else {
                let pat = self.editor.search_input.clone();
                self.editor.active_search = Some(pat.clone());
                if !self.editor.find_pattern(&pat, true, true) {
                    self.set_status(format!("Pattern not found: {pat}"), true);
                } else {
                    self.clear_status();
                }
            }
        }
    }

    fn execute_vim_ex_command(&mut self, cmd: &str) {
        match cmd {
            "w" | "write" => {
                self.save_editor();
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Normal,
                };
            }
            "q" | "quit" | "/details" => {
                if self.editor.dirty {
                    self.set_status(
                        "No write since last change (use :q! to discard or :wq to save)",
                        true,
                    );
                    self.mode = AppMode::Edit {
                        vim_mode: VimMode::Normal,
                    };
                } else {
                    self.exit_edit_to_details("Read-only details mode");
                }
            }
            "q!" | "quit!" | "/details!" => {
                self.exit_edit_to_details("Discarded unsaved edits");
            }
            "wq" | "x" => {
                if self.save_editor() {
                    self.exit_edit_to_details("Saved markdown");
                } else {
                    self.mode = AppMode::Edit {
                        vim_mode: VimMode::Normal,
                    };
                }
            }
            "" => {
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Normal,
                };
            }
            other => {
                if let Some(sub_res) = parse_ex_substitute(other) {
                    match sub_res {
                        Ok(sub) => {
                            let count = self.editor.substitute_pattern(
                                &sub.pattern,
                                &sub.replacement,
                                sub.all_lines,
                                sub.global,
                            );
                            if count == 0 {
                                self.set_status(format!("Pattern not found: {}", sub.pattern), true);
                            } else {
                                let noun = if count == 1 { "substitution" } else { "substitutions" };
                                self.set_status(format!("{count} {noun}"), false);
                            }
                        }
                        Err(err) => {
                            self.set_status(err, true);
                        }
                    }
                } else {
                    self.set_status(format!("Not an editor command: :{other}"), true);
                }
                self.mode = AppMode::Edit {
                    vim_mode: VimMode::Normal,
                };
            }
        }
    }

    fn exit_edit_to_details(&mut self, status: &str) {
        self.panel_mode = PanelMode::Details;
        self.mode = AppMode::Normal;
        self.details_scroll = 0;
        self.pending_g = false;
        self.pending_f = false;
        self.editor.pending_op = None;
        self.editor.pending_count = None;
        self.editor.active_search = None;
        self.editor.search_origin = None;
        self.editor.search_input.clear();
        self.editor.ex_input.clear();
        self.set_status(status, false);
        if self.available_update.is_some() && !self.update_dismissed {
            self.show_update_popup = true;
        }
    }

    fn save_editor(&mut self) -> bool {
        let Some(path) = self.editor.file_path.clone() else {
            return false;
        };
        let content = self.editor.text();
        if let Some(entity) = self.editor.entity.as_ref() {
            let (fields, _) = parse_frontmatter(&content);
            if let Some((_, new_name)) = fields
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("name"))
                && let Some(err) = self.duplicate_sibling_error_for_entity(entity, new_name)
            {
                self.set_status(err, true);
                return false;
            }
        }
        if let Err(err) = self.storage.save_markdown(&path, &content) {
            self.set_status(format!("Save failed: {err}"), true);
            return false;
        }
        self.editor.dirty = false;
        self.sync.notify_local_change();
        let preferred = self.selected_row().map(|r| r.id.clone());
        if let Err(err) = self.reload_from_disk(preferred) {
            self.set_status(format!("Saved, reload failed: {err}"), true);
            return false;
        }
        self.set_status("Saved markdown", false);
        true
    }

    fn handle_confirm_delete_key(&mut self, key: KeyEvent, target: EntityRef, label: String) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                if let Err(err) = self.storage.delete_entity(&target) {
                    self.set_status(format!("Delete failed: {err}"), true);
                    self.mode = self.focus_mode();
                    return;
                }
                let fallback_idx = self.selected_index.saturating_sub(1);
                if let Err(err) = self.reload_from_disk(None) {
                    self.set_status(format!("Deleted, reload failed: {err}"), true);
                } else {
                    if !self.rows.is_empty() {
                        self.selected_index = fallback_idx.min(self.rows.len() - 1);
                    }
                    self.details_scroll = 0;
                    self.sync.notify_local_change();
                    self.set_status(format!("Deleted \"{label}\""), false);
                }
                self.panel_mode = PanelMode::Hidden;
                self.mode = AppMode::Normal;
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.mode = self.focus_mode();
                self.set_status("Delete cancelled", false);
            }
            _ => {}
        }
    }
}

struct ExSubstitute {
    all_lines: bool,
    pattern: String,
    replacement: String,
    global: bool,
}

fn parse_ex_substitute(cmd: &str) -> Option<Result<ExSubstitute, String>> {
    let (all_lines, rest) = if let Some(after_pct) = cmd.strip_prefix('%') {
        (true, after_pct)
    } else {
        (false, cmd)
    };

    let after_s = rest.strip_prefix('s')?;
    let Some(delim) = after_s.chars().next() else {
        return Some(Err("Usage: :[%]s/pattern/replacement/[g]".to_string()));
    };
    if delim.is_ascii_alphanumeric() {
        return None;
    }

    let body = &after_s[delim.len_utf8()..];
    let mut parts: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut escaped = false;

    for ch in body.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == delim && parts.len() < 2 {
            parts.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    if escaped {
        current.push('\\');
    }
    parts.push(current);

    if parts.len() < 2 {
        return Some(Err("Usage: :[%]s/pattern/replacement/[g]".to_string()));
    }

    let pattern = parts[0].clone();
    if pattern.is_empty() {
        return Some(Err("Empty substitute pattern".to_string()));
    }
    let replacement = parts[1].clone();
    let flags = parts.get(2).map(String::as_str).unwrap_or("");
    let mut global = false;
    for flag in flags.chars() {
        match flag {
            'g' => global = true,
            other => return Some(Err(format!("Unknown substitute flag: {other}"))),
        }
    }

    Some(Ok(ExSubstitute {
        all_lines,
        pattern,
        replacement,
        global,
    }))
}

fn fuzzy_score(query: &str, name: &str, breadcrumb: &str) -> Option<usize> {
    let q: Vec<char> = query.to_lowercase().chars().collect();
    if q.is_empty() {
        return Some(0);
    }
    if let Some(s) = subseq_score(&q, name) {
        return Some(1000 + s);
    }
    let full = format!("{breadcrumb} > {name}");
    subseq_score(&q, &full)
}

fn subseq_score(query: &[char], target: &str) -> Option<usize> {
    let t: Vec<char> = target.to_lowercase().chars().collect();
    let mut qi = 0usize;
    let mut score = 0usize;
    let mut prev_match: Option<usize> = None;
    for (ti, &ch) in t.iter().enumerate() {
        if ch == query[qi] {
            score += 1;
            if prev_match == Some(ti.wrapping_sub(1)) {
                score += 5;
            }
            if ti == 0 || matches!(t[ti - 1], ' ' | '-' | '_' | '>' | '/') {
                score += 4;
            }
            prev_match = Some(ti);
            qi += 1;
            if qi == query.len() {
                // Prefer shorter, tighter matches (and exact matches)
                if t == query {
                    score += 50;
                } else if t.starts_with(query) {
                    score += 20;
                }
                return Some(score);
            }
        }
    }
    None
}

fn collect_fuzzy_project_matches(
    parent_path: &[String],
    projects: &[ProjectItem],
    base_crumb: &str,
    query: &str,
    ancestors: &mut Vec<TreeNodeId>,
    out: &mut Vec<FuzzyMatch>,
) {
    for project in projects {
        let mut path = parent_path.to_vec();
        path.push(project.slug.clone());
        let project_id = TreeNodeId::Entity(EntityRef::Project { path: path.clone() });
        if let Some(score) = fuzzy_score(query, &project.name, base_crumb) {
            out.push(FuzzyMatch {
                name: project.name.clone(),
                breadcrumb: base_crumb.to_string(),
                target: project_id.clone(),
                ancestors: ancestors.clone(),
                done: project.done,
                score,
            });
        }
        let child_crumb = format!("{base_crumb} > {}", project.name);
        ancestors.push(project_id);
        collect_fuzzy_project_matches(
            &path,
            &project.projects,
            &child_crumb,
            query,
            ancestors,
            out,
        );
        let owner = TaskOwner::Project(path);
        collect_fuzzy_task_matches(
            &owner,
            &[],
            &project.tasks,
            &child_crumb,
            query,
            ancestors,
            out,
        );
        ancestors.pop();
    }
}

fn collect_fuzzy_task_matches(
    owner: &TaskOwner,
    parent_path: &[String],
    tasks: &[TaskItem],
    base_crumb: &str,
    query: &str,
    ancestors: &mut Vec<TreeNodeId>,
    out: &mut Vec<FuzzyMatch>,
) {
    for task in tasks {
        let mut path = parent_path.to_vec();
        path.push(task.slug.clone());
        let task_id = TreeNodeId::Entity(EntityRef::Task {
            owner: owner.clone(),
            path: path.clone(),
        });
        if let Some(score) = fuzzy_score(query, &task.name, base_crumb) {
            out.push(FuzzyMatch {
                name: task.name.clone(),
                breadcrumb: base_crumb.to_string(),
                target: task_id.clone(),
                ancestors: ancestors.clone(),
                done: task.done,
                score,
            });
        }
        let child_crumb = format!("{base_crumb} > {}", task.name);
        ancestors.push(task_id);
        collect_fuzzy_task_matches(
            owner,
            &path,
            &task.subtasks,
            &child_crumb,
            query,
            ancestors,
            out,
        );
        ancestors.pop();
    }
}

fn collect_missing_project_tasks_in(
    parent_path: &[String],
    projects: &[ProjectItem],
    out: &mut Vec<(EntityRef, String)>,
) {
    for project in projects {
        if project.done {
            continue;
        }
        let mut path = parent_path.to_vec();
        path.push(project.slug.clone());
        collect_missing_project_tasks_in(&path, &project.projects, out);
        let owner = TaskOwner::Project(path);
        collect_missing_date_tasks_in(&owner, &[], &project.tasks, out);
    }
}

fn collect_matching_project_tasks(
    parent_path: &[String],
    projects: &[ProjectItem],
    now: NaiveDateTime,
    predicate: fn(&TaskItem, NaiveDateTime) -> bool,
    out: &mut Vec<(Option<NaiveDateTime>, EntityRef, String)>,
) {
    for project in projects {
        if project.done {
            continue;
        }
        let mut path = parent_path.to_vec();
        path.push(project.slug.clone());
        collect_matching_project_tasks(&path, &project.projects, now, predicate, out);
        let owner = TaskOwner::Project(path);
        for task in &project.tasks {
            collect_matching_tasks(&owner, Vec::new(), task, now, predicate, out);
        }
    }
}

fn collect_missing_date_tasks_in(
    owner: &TaskOwner,
    parent_path: &[String],
    tasks: &[TaskItem],
    out: &mut Vec<(EntityRef, String)>,
) {
    for task in tasks {
        if task.done {
            continue;
        }
        let mut path = parent_path.to_vec();
        path.push(task.slug.clone());
        if task_missing_due(task) {
            out.push((
                EntityRef::Task {
                    owner: owner.clone(),
                    path: path.clone(),
                },
                task.name.clone(),
            ));
        }
        collect_missing_date_tasks_in(owner, &path, &task.subtasks, out);
    }
}

fn collect_matching_tasks<F>(
    owner: &TaskOwner,
    mut parent_path: Vec<String>,
    task: &TaskItem,
    now: NaiveDateTime,
    predicate: F,
    out: &mut Vec<(Option<NaiveDateTime>, EntityRef, String)>,
) where
    F: Fn(&TaskItem, NaiveDateTime) -> bool + Copy,
{
    if task.done {
        return;
    }
    parent_path.push(task.slug.clone());
    if predicate(task, now) {
        out.push((
            parse_datetime_prefix(&task.due),
            EntityRef::Task {
                owner: owner.clone(),
                path: parent_path.clone(),
            },
            task.name.clone(),
        ));
    }
    for sub in &task.subtasks {
        collect_matching_tasks(owner, parent_path.clone(), sub, now, predicate, out);
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "copitask_app_test_{prefix}_{}_{}",
                std::process::id(),
                id
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_str(app: &mut AppState, text: &str) {
        for ch in text.chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
    }

    #[test]
    fn vim_navigation_and_crud_workflow() {
        let tmp = TempDir::new("workflow");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // Initially 5 root sections: Overdue (0), Ongoing (1), Today (2, initially selected), events (3), projects (4)
        assert_eq!(app.rows.len(), 5);
        assert_eq!(app.rows[0].name, "Overdue");
        assert_eq!(app.rows[1].name, "Ongoing");
        assert_eq!(app.rows[2].name, "Today");
        assert_eq!(app.panel_mode, PanelMode::Hidden);
        assert_eq!(app.selected_row().unwrap().name, "Today");

        // Move down with j into events, try /task (should error)
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "events");
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Command);
        type_str(&mut app, "task Invalid");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.status_message.as_ref().unwrap().1);

        // Create project via Command mode
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "project Backend");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.selected_row().unwrap().name, "Backend");

        // Create task under selected project
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "task Auth API");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.selected_row().unwrap().name, "Auth API");

        // Create nested subtask under selected task
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "task OAuth Tokens");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.selected_row().unwrap().name, "OAuth Tokens");

        // Edit subtask via right-pane Vim editor (`j j A <date> Esc :wq`)
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "edit");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Normal
            }
        );
        assert_eq!(app.panel_mode, PanelMode::Edit);

        // Move in VimNormal to `due:` line (row 2), append with `A`, Esc -> VimNormal, `:wq`
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('A')));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Insert
            }
        );
        type_str(&mut app, " 2026-12-17");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Normal
            }
        );
        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Command
            }
        );
        type_str(&mut app, "wq");
        app.handle_key(key(KeyCode::Enter));
        assert!(!app.editor.dirty);
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.panel_mode, PanelMode::Details);

        // Close right details panel with Esc, then jump to top (Overdue), down through Ongoing to Today and its child
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.panel_mode, PanelMode::Hidden);
        app.handle_key(key(KeyCode::Char('g')));
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.selected_row().unwrap().name, "Overdue");
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "Ongoing");
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "Today");
        app.handle_key(key(KeyCode::Char('l')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "OAuth Tokens");

        // Delete subtask while selected from todays
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "del");
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(app.mode, AppMode::ConfirmDelete { .. }));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.data.projects[0].tasks[0].subtasks.is_empty());
    }

    #[test]
    fn vim_right_pane_motions_operators_and_ex_commands() {
        let tmp = TempDir::new("vim_ops");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Standup");
        app.execute_command_line("/edit");
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Normal
            }
        );

        // Jump to last line with G, open line below with o, type note, Esc, undo with u
        app.handle_key(key(KeyCode::Char('G')));
        app.handle_key(key(KeyCode::Char('o')));
        type_str(&mut app, "- temp line");
        app.handle_key(key(KeyCode::Esc));
        assert!(app.editor.dirty);
        assert!(app.editor.text().contains("- temp line"));

        // `:q` while dirty should refuse and return to VimNormal with error
        app.handle_key(key(KeyCode::Char(':')));
        type_str(&mut app, "q");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Normal
            }
        );
        assert!(app.status_message.as_ref().unwrap().1);

        // `dd` deletes current line, `u` undoes it, `:q!` discards all changes
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('d')));
        assert!(!app.editor.text().contains("- temp line"));
        app.handle_key(key(KeyCode::Char('u')));
        assert!(app.editor.text().contains("- temp line"));

        // Test word forward/backward (`w` / `b`) and char delete (`x`)
        app.handle_key(key(KeyCode::Char('0')));
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(app.editor.cursor_col, 2);
        app.handle_key(key(KeyCode::Char('x')));
        assert!(app.editor.text().contains("- emp line"));
        app.handle_key(key(KeyCode::Char('u')));
        app.handle_key(key(KeyCode::Char('w')));
        app.handle_key(key(KeyCode::Char('b')));
        assert_eq!(app.editor.cursor_col, 2);

        app.handle_key(key(KeyCode::Char(':')));
        type_str(&mut app, "q!");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.panel_mode, PanelMode::Details);
        // Reloaded event should not contain discarded line
        assert!(!app.data.events[0].raw_markdown.contains("- temp line"));
        // Pressing Esc in Normal closes open right panel without quitting app
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.panel_mode, PanelMode::Hidden);
        assert!(!app.should_quit);
    }

    #[test]
    fn details_allows_left_browsing_and_tab_focus_switching() {
        let tmp = TempDir::new("details_focus");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Alpha Event, Beta Event");
        assert_eq!(app.panel_mode, PanelMode::Hidden);
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.selected_row().unwrap().name, "Beta Event");

        // /details opens the right panel while keeping Left Hierarchy focused
        app.execute_command_line("/details");
        assert_eq!(app.panel_mode, PanelMode::Details);
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.details_scroll, 0);

        // Ctrl+d/u scroll right panel directly while browsing in Normal
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.details_scroll, 5);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.details_scroll, 0);

        // Moving with k/j in Normal updates selection and resets scroll while keeping Details open
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.details_scroll, 5);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.selected_row().unwrap().name, "Alpha Event");
        assert_eq!(app.panel_mode, PanelMode::Details);
        assert_eq!(app.details_scroll, 0);

        // Command mode Esc from Normal (with Details open) stays in Normal
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Command);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Normal);

        // Tab switches focus to the right Details panel
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.mode, AppMode::Details);

        // Scrolling inside focused Details mode
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.details_scroll, 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert_eq!(app.details_scroll, 6);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.details_scroll, 5);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(app.details_scroll, 0);

        app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.details_scroll, u16::MAX);
        app.handle_key(key(KeyCode::Char('g')));
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.details_scroll, 0);

        // `/` in Details does NOT enter Command mode (only Normal mode does)
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Details);

        // `h` / `Tab` returns focus to Left Hierarchy without closing Details
        app.handle_key(key(KeyCode::Char('h')));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.panel_mode, PanelMode::Details);

        // Switch back with Tab and delete from Details -> closes panel back to Normal
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.mode, AppMode::Details);
        app.execute_command_line("/del");
        assert!(matches!(app.mode, AppMode::ConfirmDelete { .. }));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.panel_mode, PanelMode::Hidden);
        assert_eq!(app.data.events.len(), 1);
    }

    #[test]
    fn command_enter_completes_longest_match_with_space_then_confirms() {
        let tmp = TempDir::new("cmd_enter_complete");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // Typing /de + Enter -> completes to "/details " and stays in Command mode
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "de");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_input, "/details ");
        assert_eq!(app.command_cursor, "/details ".len());

        // Pressing Enter again confirms and runs /details (left Hierarchy stays focused)
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.panel_mode, PanelMode::Details);

        // Esc closes Details; typing /pr + Enter -> "/project ", type "Web" + Enter -> creates project
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "pr");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_input, "/project ");
        type_str(&mut app, "Web");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.data.projects.len(), 1);
        assert_eq!(app.data.projects[0].name, "Web");
    }

    #[test]
    fn batch_create_adds_multiple_projects_events_and_sibling_tasks() {
        let tmp = TempDir::new("batch_create");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Standup, Design Sync");
        assert_eq!(app.data.events.len(), 2);
        assert_eq!(app.status_message.as_ref().unwrap().0, "Created 2 events");

        app.execute_command_line("/project Backend, Web");
        assert_eq!(app.data.projects.len(), 2);
        assert_eq!(app.selected_row().unwrap().name, "Web");

        // Create multiple sibling tasks under selected project "Web"
        app.execute_command_line("/task Setup UI, Add Auth, Write Tests");
        let web = app.find_project(&["web".to_string()]).unwrap();
        assert_eq!(web.tasks.len(), 3);
        assert_eq!(app.selected_row().unwrap().name, "Write Tests");

        // Create multiple sibling subtasks under selected task "Write Tests"
        app.execute_command_line("/task Unit, Integration");
        let web = app.find_project(&["web".to_string()]).unwrap();
        let write_tests = web.tasks.iter().find(|t| t.name == "Write Tests").unwrap();
        assert_eq!(write_tests.subtasks.len(), 2);
        assert_eq!(app.selected_row().unwrap().name, "Integration");
    }

    #[test]
    fn markdown_editor_handles_utf8_and_multiline() {
        let mut editor = MarkdownEditor::default();
        editor.load(
            EntityRef::Event {
                slug: "demo".into(),
            },
            PathBuf::from("demo.md"),
            "hello",
        );
        editor.end();
        editor.insert_char('!');
        editor.newline();
        editor.insert_char('ü');
        editor.backspace();
        assert_eq!(editor.text(), "hello!\n");
    }

    #[test]
    fn todays_interleaves_events_and_tasks_by_time() {
        let tmp = TempDir::new("todays_interleave");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let storage = Storage::new(tmp.path.clone());
        storage.ensure_dirs().unwrap();

        fs::write(
            tmp.path.join("events").join("standup.md"),
            "---\nname: Standup\nstart: 2026-12-17 09:30\nend: 2026-12-17 10:00\n---\n",
        )
        .unwrap();
        fs::write(
            tmp.path.join("events").join("sync.md"),
            "---\nname: Design Sync\nstart: 2026-12-17 14:00\nend: 2026-12-17 15:00\n---\n",
        )
        .unwrap();

        let EntityRef::Project { path: proj_path } = storage.create_project("Backend").unwrap() else {
            panic!("expected project");
        };
        let owner = TaskOwner::Project(proj_path.clone());
        let EntityRef::Task { path: t1, .. } = storage.create_task(&owner, &[], "Midday Task").unwrap() else {
            panic!("expected task");
        };
        let EntityRef::Task { path: t2, .. } = storage.create_task(&owner, &[], "All Day Task").unwrap() else {
            panic!("expected task");
        };

        let p_dir = storage.project_dir(&proj_path).join("tasks");
        fs::write(
            p_dir.join(format!("{}.md", t1[0])),
            "---\nname: Midday Task\ndue: 2026-12-17 11:00\n---\n",
        )
        .unwrap();
        fs::write(
            p_dir.join(format!("{}.md", t2[0])),
            "---\nname: All Day Task\ndue: 2026-12-17\n---\n",
        )
        .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        assert!(app.expanded.is_empty());
        app.expanded.insert(TreeNodeId::Section(SectionKind::Todays));
        app.rebuild_rows(None);
        let todays_rows: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InTodays(_)))
            .map(|r| r.name.as_str())
            .collect();

        assert_eq!(
            todays_rows,
            vec!["Standup", "Midday Task", "Design Sync", "All Day Task"]
        );
    }

    #[test]
    fn right_pane_yank_and_paste_linewise_and_inline() {
        let tmp = TempDir::new("yank_paste");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Standup, Design Sync");
        app.execute_command_line("/edit");

        // Nothing yanked yet: `p` sets error and does not dirty buffer
        app.handle_key(key(KeyCode::Char('p')));
        assert!(!app.editor.dirty);
        assert!(app.status_message.as_ref().unwrap().1);

        // Linewise `yy` + `p` pastes below; `P` pastes above; `u` undoes (Design Sync is selected)
        app.handle_key(key(KeyCode::Char('j'))); // `name: Design Sync`
        app.handle_key(key(KeyCode::Char('y')));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(
            app.yank_register,
            YankRegister {
                text: "name: Design Sync".to_string(),
                linewise: true
            }
        );
        app.handle_key(key(KeyCode::Char('G')));
        app.handle_key(key(KeyCode::Char('p')));
        assert_eq!(app.editor.lines.last().unwrap(), "name: Design Sync");
        app.handle_key(key(KeyCode::Char('u')));
        assert_ne!(app.editor.lines.last().unwrap(), "name: Design Sync");

        // `dd` + `P` moves a line above
        app.handle_key(key(KeyCode::Char('g')));
        app.handle_key(key(KeyCode::Char('g')));
        app.handle_key(key(KeyCode::Char('j'))); // `name: Design Sync`
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.editor.lines[1], "start:");
        app.handle_key(key(KeyCode::Char('P')));
        assert_eq!(app.editor.lines[1], "name: Design Sync");

        // Inline `yw` + `p` / `P` pastes inline (no new line inserted)
        let line_count_before = app.editor.lines.len();
        app.handle_key(key(KeyCode::Char('0')));
        app.handle_key(key(KeyCode::Char('w'))); // at ':'
        app.handle_key(key(KeyCode::Char('w'))); // at "Design"
        app.handle_key(key(KeyCode::Char('y')));
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(
            app.yank_register,
            YankRegister {
                text: "Design ".to_string(),
                linewise: false
            }
        );
        app.handle_key(key(KeyCode::Char('$'))); // at 'c'
        app.handle_key(key(KeyCode::Char('p')));
        assert_eq!(app.editor.lines.len(), line_count_before);
        assert_eq!(app.editor.lines[1], "name: Design SyncDesign ");

        // `y0` and `y$` inline yank
        app.handle_key(key(KeyCode::Char('0')));
        app.handle_key(key(KeyCode::Char('w')));
        app.handle_key(key(KeyCode::Char('w'))); // col 6
        app.handle_key(key(KeyCode::Char('y')));
        app.handle_key(key(KeyCode::Char('0')));
        assert_eq!(app.yank_register.text, "name: ");
        assert!(!app.yank_register.linewise);

        app.handle_key(key(KeyCode::Char('y')));
        app.handle_key(key(KeyCode::Char('$')));
        assert_eq!(app.yank_register.text, "Design SyncDesign ");
        assert!(!app.yank_register.linewise);

        // `x` puts char into inline register and `P` restores it before cursor
        app.handle_key(key(KeyCode::Char('0')));
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.editor.lines[1], "ame: Design SyncDesign ");
        app.handle_key(key(KeyCode::Char('P')));
        assert_eq!(app.editor.lines[1], "name: Design SyncDesign ");

        // Discard edits, return to Details on Design Sync, focus right pane with Tab, yank with `y`
        app.handle_key(key(KeyCode::Char(':')));
        type_str(&mut app, "q!");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.panel_mode, PanelMode::Details);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.mode, AppMode::Details);

        app.handle_key(key(KeyCode::Char('y')));
        assert!(app.yank_register.linewise);
        assert!(app.yank_register.text.contains("name: Design Sync"));

        // Close details, move to Standup, edit, and paste yanked document linewise
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char('j')));
        app.execute_command_line("/edit");
        let before_len = app.editor.lines.len();
        app.handle_key(key(KeyCode::Char('G')));
        app.handle_key(key(KeyCode::Char('p')));
        assert!(app.editor.lines.len() > before_len);
        assert!(app.editor.text().contains("name: Design Sync"));
    }

    #[test]
    fn inline_multiline_paste_splits_current_line() {
        let mut editor = MarkdownEditor::default();
        editor.load(
            EntityRef::Event {
                slug: "demo".into(),
            },
            PathBuf::from("demo.md"),
            "hello world",
        );
        editor.cursor_col = 5; // at space in "hello world"
        let reg = YankRegister {
            text: "A\nB\nC".to_string(),
            linewise: false,
        };
        assert!(editor.paste(&reg, true));
        assert_eq!(editor.lines, vec!["hello A", "B", "Cworld"]);
    }

    #[test]
    fn tasks_under_events_render_in_tree_and_todays_and_support_batch_create() {
        let tmp = TempDir::new("event_tasks_app");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Design Sync");
        assert_eq!(app.selected_row().unwrap().name, "Design Sync");

        // Create multiple tasks under selected Event
        app.execute_command_line("/task Prepare Slides, Share Agenda");
        assert_eq!(app.data.events[0].tasks.len(), 2);
        assert_eq!(app.selected_row().unwrap().name, "Share Agenda");
        assert_eq!(
            app.target_breadcrumb(),
            "events > Design Sync > Share Agenda"
        );

        // Create nested subtask under selected Event task
        app.execute_command_line("/task Draft Outline");
        assert_eq!(app.selected_row().unwrap().name, "Draft Outline");
        assert_eq!(
            app.target_breadcrumb(),
            "events > Design Sync > Share Agenda > Draft Outline"
        );

        // Move up to Prepare Slides, edit due date to today, save & check todays
        app.handle_key(key(KeyCode::Char('k')));
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.selected_row().unwrap().name, "Prepare Slides");
        app.execute_command_line("/edit");
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('A')));
        type_str(&mut app, " 2026-12-17 10:00");
        app.handle_key(key(KeyCode::Esc));
        app.handle_key(key(KeyCode::Char(':')));
        type_str(&mut app, "wq");
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Esc));

        // Jump to top (Overdue), move down through Ongoing to Today -> child should be Prepare Slides
        app.handle_key(key(KeyCode::Char('g')));
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.selected_row().unwrap().name, "Overdue");
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "Ongoing");
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "Today");
        app.handle_key(key(KeyCode::Char('l')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "Prepare Slides");
        assert_eq!(
            app.target_breadcrumb(),
            "Today > events > Design Sync > Prepare Slides"
        );
    }

    #[test]
    fn right_pane_full_deletion_actions_with_undo_and_paste() {
        let tmp = TempDir::new("full_delete");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Demo");
        app.execute_command_line("/edit");

        app.editor.lines = vec![
            "alpha beta gamma".to_string(),
            "one two three".to_string(),
            "line 3".to_string(),
            "line 4".to_string(),
            "line 5".to_string(),
        ];
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 6; // at 'b' in "alpha beta gamma"

        // `dw` deletes word forward inline and puts it in inline register
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('w')));
        assert_eq!(app.editor.lines[0], "alpha gamma");
        assert_eq!(app.yank_register.text, "beta ");
        assert!(!app.yank_register.linewise);

        // `X` deletes char before cursor (`' '` at col 5) and `P` restores it
        app.handle_key(key(KeyCode::Char('X')));
        assert_eq!(app.editor.lines[0], "alphagamma");
        app.handle_key(key(KeyCode::Char('P')));
        assert_eq!(app.editor.lines[0], "alpha gamma");

        // `db` deletes word backward ("alpha ")
        app.editor.cursor_col = 6; // at 'g'
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('b')));
        assert_eq!(app.editor.lines[0], "gamma");
        assert_eq!(app.yank_register.text, "alpha ");
        assert!(!app.yank_register.linewise);

        // `u` restores "alpha gamma"; `D` deletes to end of line; `d0` deletes to start
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.editor.lines[0], "alpha gamma");
        app.editor.cursor_col = 5;
        app.handle_key(key(KeyCode::Char('D')));
        assert_eq!(app.editor.lines[0], "alpha");
        assert_eq!(app.yank_register.text, " gamma");
        app.handle_key(key(KeyCode::Char('u')));
        app.editor.cursor_col = 6;
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('0')));
        assert_eq!(app.editor.lines[0], "gamma");
        assert_eq!(app.yank_register.text, "alpha ");

        // `d$` deletes to end of line
        app.editor.cursor_row = 1;
        app.editor.cursor_col = 4; // at 't' in "one two three"
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('$')));
        assert_eq!(app.editor.lines[1], "one ");
        assert_eq!(app.yank_register.text, "two three");

        // `dj` deletes current line and line below (linewise)
        app.editor.cursor_row = 1;
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.editor.lines, vec!["gamma", "line 4", "line 5"]);
        assert!(app.yank_register.linewise);
        assert_eq!(app.yank_register.text, "one \nline 3");

        // `dk` deletes previous line and current line (linewise)
        app.editor.cursor_row = 1; // at "line 4"
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.editor.lines, vec!["line 5"]);
        assert_eq!(app.yank_register.text, "gamma\nline 4");

        // Undo `dk`, then test `dG` and `dgg`
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.editor.lines, vec!["gamma", "line 4", "line 5"]);
        app.editor.cursor_row = 1;
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('G')));
        assert_eq!(app.editor.lines, vec!["gamma"]);
        assert_eq!(app.yank_register.text, "line 4\nline 5");

        app.handle_key(key(KeyCode::Char('u')));
        app.editor.cursor_row = 1;
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('g')));
        app.handle_key(key(KeyCode::Char('g')));
        assert_eq!(app.editor.lines, vec!["line 5"]);
        assert_eq!(app.yank_register.text, "gamma\nline 4");
    }

    #[test]
    fn done_command_toggles_frontmatter_and_updates_today() {
        let tmp = TempDir::new("done_cmd");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        let EntityRef::Project { path: proj_path } = storage.create_project("Work").unwrap() else {
            panic!("expected project");
        };
        let owner = TaskOwner::Project(proj_path);
        let EntityRef::Task { path: t1_path, .. } = storage.create_task(&owner, &[], "Alpha").unwrap() else {
            panic!("expected task");
        };
        let EntityRef::Task { path: t2_path, .. } = storage.create_task(&owner, &[], "Beta").unwrap() else {
            panic!("expected task");
        };
        let tasks_dir = tmp.path.join("projects").join("work").join("tasks");
        storage
            .save_markdown(
                &tasks_dir.join(format!("{}.md", t1_path[0])),
                "---\nname: Alpha\ndue: 2026-12-17 09:00\nremaining: 1h\nestimated: 2h\n---\n\n## Docs\n- Do alpha\n",
            )
            .unwrap();
        storage
            .save_markdown(
                &tasks_dir.join(format!("{}.md", t2_path[0])),
                "---\nname: Beta\ndue: 2026-12-17 11:00\nremaining: 1h\nestimated: 1h\n---\n\n## Docs\n- Do beta\n",
            )
            .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();

        // Calling /done on section header reports error
        app.selected_index = 0;
        app.execute_command_line("/done");
        assert!(app.status_message.as_ref().is_some_and(|(_, err)| *err));

        // Expand Today, projects, and Work so fallback selection lands on canonical Alpha
        app.expanded.insert(TreeNodeId::Section(SectionKind::Todays));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Projects));
        let work_id = TreeNodeId::Entity(EntityRef::Project {
            path: vec!["work".to_string()],
        });
        app.expanded.insert(work_id);
        app.rebuild_rows(None);

        // Select Alpha under `today` and open /details
        let alpha_today_idx = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Alpha")
            .unwrap();
        app.selected_index = alpha_today_idx;
        app.execute_command_line("/details");

        // Mark Alpha as done: excluded from `today`, marked done in `projects`, details updated
        app.execute_command_line("/done");
        assert_eq!(app.panel_mode, PanelMode::Details);
        assert!(app.data.projects[0].tasks.iter().find(|t| t.name == "Alpha").unwrap().done);
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Alpha")
        );
        // Active Beta sorts before done Alpha under Work
        let work_tasks: Vec<(&str, bool)> = app.data.projects[0]
            .tasks
            .iter()
            .map(|t| (t.name.as_str(), t.done))
            .collect();
        assert_eq!(work_tasks, vec![("Beta", false), ("Alpha", true)]);

        let alpha_canonical = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::Entity(EntityRef::Task { .. })) && r.name == "Alpha")
            .unwrap();
        assert_eq!(app.selected_index, alpha_canonical);
        assert!(app.rows[alpha_canonical].done);

        // Running /done again reopens Alpha and restores it to `today`
        app.execute_command_line("/done");
        assert!(!app.data.projects[0].tasks.iter().find(|t| t.name == "Alpha").unwrap().done);
        assert!(
            app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Alpha")
        );
    }

    #[test]
    fn vim_substitute_normal_s_and_ex_commands() {
        let tmp = TempDir::new("vim_sub");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Demo");
        app.execute_command_line("/edit");

        app.editor.lines = vec![
            "abc".to_string(),
            "foo bar foo".to_string(),
            "foo baz".to_string(),
            "".to_string(),
        ];
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 2; // at last char 'c'

        // `s` at end of line deletes 'c' without stepping back and enters VimInsert
        app.handle_key(key(KeyCode::Char('s')));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Insert
            }
        );
        assert_eq!(app.editor.lines[0], "ab");
        assert_eq!(app.editor.cursor_col, 2);
        assert_eq!(app.yank_register.text, "c");
        assert!(!app.yank_register.linewise);

        app.handle_key(key(KeyCode::Char('Z')));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.editor.lines[0], "abZ");

        // `u` restores "abc"
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.editor.lines[0], "abc");

        // `s` on empty line enters VimInsert safely
        app.editor.cursor_row = 3;
        app.editor.cursor_col = 0;
        app.handle_key(key(KeyCode::Char('s')));
        app.handle_key(key(KeyCode::Char('X')));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.editor.lines[3], "X");

        // `S` substitutes whole line and saves it linewise
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 1;
        app.handle_key(KeyEvent::new(KeyCode::Char('S'), KeyModifiers::SHIFT));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Insert
            }
        );
        assert_eq!(app.yank_register.text, "abc");
        assert!(app.yank_register.linewise);
        app.handle_key(key(KeyCode::Char('n')));
        app.handle_key(key(KeyCode::Char('e')));
        app.handle_key(key(KeyCode::Char('w')));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.editor.lines[0], "new");

        // `:s/foo/qux` replaces first occurrence on current line
        app.editor.cursor_row = 1;
        app.execute_vim_ex_command("s/foo/qux");
        assert_eq!(app.editor.lines[1], "qux bar foo");
        assert_eq!(app.editor.lines[2], "foo baz");

        // `:%s/foo/oof/g` replaces remaining occurrences across all lines
        app.execute_vim_ex_command("%s/foo/oof/g");
        assert_eq!(app.editor.lines[1], "qux bar oof");
        assert_eq!(app.editor.lines[2], "oof baz");

        // Escaped delimiter and custom delimiter work
        app.editor.lines[0] = "a/b a/b".to_string();
        app.editor.cursor_row = 0;
        app.execute_vim_ex_command("s/a\\/b/c\\/d/g");
        assert_eq!(app.editor.lines[0], "c/d c/d");
        app.execute_vim_ex_command("s|c/d|x|");
        assert_eq!(app.editor.lines[0], "x c/d");

        // Missing pattern sets error status without marking dirty/crashing
        app.execute_vim_ex_command("s/nope/yes");
        assert!(app.status_message.as_ref().is_some_and(|(_, err)| *err));

        // `<number>s`: `3s` deletes 3 chars inline, yanks them, enters VimInsert, and `u` restores all
        app.editor.lines = vec!["abcdefghijkl".to_string(), "äöüxyz".to_string()];
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 2;
        type_str(&mut app, "3s");
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Insert
            }
        );
        assert_eq!(app.editor.lines[0], "abfghijkl");
        assert_eq!(app.yank_register.text, "cde");
        assert!(!app.yank_register.linewise);
        type_str(&mut app, "XY");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.editor.lines[0], "abXYfghijkl");
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.editor.lines[0], "abcdefghijkl");

        // Multi-digit `10s` and clamping past end of line
        app.editor.cursor_col = 1;
        type_str(&mut app, "10s");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.editor.lines[0], "al");
        assert_eq!(app.yank_register.text, "bcdefghijk");

        // `99s` clamps safely to EOL
        app.editor.cursor_col = 0;
        type_str(&mut app, "99s");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.editor.lines[0], "");

        // Standalone `0` still jumps to start of line
        app.editor.cursor_row = 1;
        app.editor.cursor_col = 4;
        app.handle_key(key(KeyCode::Char('0')));
        assert_eq!(app.editor.cursor_col, 0);

        // UTF-8 multibyte `2s`
        type_str(&mut app, "2s");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.editor.lines[1], "üxyz");
        assert_eq!(app.yank_register.text, "äö");

        // Stray count cleared by non-digit motion so following `s` substitutes only 1 char
        app.editor.cursor_col = 0;
        type_str(&mut app, "3l");
        assert_eq!(app.editor.pending_count, None);
        app.handle_key(key(KeyCode::Char('s')));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.yank_register.text.chars().count(), 1);
    }

    #[test]
    fn vim_visual_and_visual_line_selection_yank_delete_and_change() {
        let tmp = TempDir::new("vim_visual");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Demo");
        app.execute_command_line("/edit");

        app.editor.lines = vec![
            "alpha beta".to_string(),
            "gamma delta".to_string(),
            "epsilon".to_string(),
        ];
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 6; // at 'b' in "alpha beta"

        // Charwise visual yank across 2 lines (`v` -> `j` -> `0` -> `y`)
        app.handle_key(key(KeyCode::Char('v')));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Visual
            }
        );
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('0')));
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Normal
            }
        );
        assert_eq!(app.editor.visual_anchor, None);
        assert!(!app.yank_register.linewise);
        assert_eq!(app.yank_register.text, "beta\ng");

        // Backward charwise visual delete (`$` -> `v` -> `b` -> `d`)
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 9; // at 'a' in "beta"
        app.handle_key(key(KeyCode::Char('v')));
        app.handle_key(key(KeyCode::Char('b')));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.editor.lines[0], "alpha ");
        assert_eq!(app.yank_register.text, "beta");

        // Undo restores "alpha beta"
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.editor.lines[0], "alpha beta");

        // Visual change (`v` -> `o` swap anchor -> `c`) replaces selection and enters Insert
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 5; // at ' '
        app.handle_key(key(KeyCode::Char('v')));
        app.handle_key(key(KeyCode::Char('l'))); // 'b'
        app.handle_key(key(KeyCode::Char('o'))); // swap anchor to 'b', cursor to ' '
        assert_eq!(app.editor.cursor_col, 5);
        app.handle_key(key(KeyCode::Char('h'))); // extend left to 'a' (col 4)
        app.handle_key(key(KeyCode::Char('c')));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Insert
            }
        );
        app.handle_key(key(KeyCode::Char('_')));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.editor.lines[0], "alph_eta");

        // Visual-line (`V` -> `j` -> `y`, then `V` -> `d`, then `V` -> `c`)
        app.editor.cursor_row = 0;
        app.handle_key(KeyEvent::new(KeyCode::Char('V'), KeyModifiers::SHIFT));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::VisualLine
            }
        );
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('y')));
        assert!(app.yank_register.linewise);
        assert_eq!(app.yank_register.text, "alph_eta\ngamma delta");

        // `V` then `j` then `d` removes lines 0 and 1
        app.editor.cursor_row = 0;
        app.handle_key(KeyEvent::new(KeyCode::Char('V'), KeyModifiers::SHIFT));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.editor.lines, vec!["epsilon"]);

        // `V` then `c` replaces current line with typed text
        app.handle_key(KeyEvent::new(KeyCode::Char('V'), KeyModifiers::SHIFT));
        app.handle_key(key(KeyCode::Char('c')));
        app.handle_key(key(KeyCode::Char('z')));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.editor.lines, vec!["z"]);
    }

    #[test]
    fn task_command_on_today_header_and_item_sets_due_today() {
        let tmp = TempDir::new("task_on_today");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // Initially selected on `Today` header (below `Overdue`) -> /task creates in Inbox with due=2026-12-17
        assert_eq!(app.rows[0].name, "Overdue");
        assert_eq!(app.selected_row().unwrap().name, "Today");
        app.execute_command_line("/task Pay Rent, Buy Milk");
        assert!(app.data.projects.iter().any(|p| p.name == "Inbox"));
        assert_eq!(app.selected_row().unwrap().name, "Buy Milk");
        assert!(matches!(app.selected_row().unwrap().id, TreeNodeId::InTodays(_)));
        assert_eq!(
            app.target_breadcrumb(),
            "Today > projects > Inbox > Buy Milk"
        );

        let inbox = app.find_project(&["inbox".to_string()]).unwrap();
        assert_eq!(inbox.tasks.len(), 2);
        assert!(inbox.tasks.iter().all(|t| t.due == "2026-12-17"));

        // Creating a subtask while an item under `Today` is selected also sets due=2026-12-17
        app.execute_command_line("/task Confirm Receipt");
        assert_eq!(app.selected_row().unwrap().name, "Confirm Receipt");
        assert!(matches!(app.selected_row().unwrap().id, TreeNodeId::InTodays(_)));
    }

    #[test]
    fn update_popup_handles_dismiss_and_confirm() {
        let tmp = TempDir::new("update_popup");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        let info = UpdateInfo {
            remote_sha: "abcdef1234567890".to_string(),
            short_sha: "abcdef1".to_string(),
            summary: "Add feature X".to_string(),
        };

        // Receiving update info in Normal mode opens the pop-up notification
        app.set_available_update(info.clone());
        assert!(app.show_update_popup);
        assert!(!app.pending_update);

        // Dismissing with Esc hides popup without quitting
        app.handle_key(key(KeyCode::Esc));
        assert!(!app.show_update_popup);
        assert!(app.update_dismissed);
        assert!(!app.should_quit);

        // Re-opening via /update command schedules pending_update and exits cleanly
        app.execute_command_line("/update");
        assert!(app.pending_update);
        assert!(app.should_quit);

        // Confirming directly from popup with Enter also schedules update
        let mut app2 = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();
        app2.set_available_update(info);
        app2.handle_key(key(KeyCode::Enter));
        assert!(!app2.show_update_popup);
        assert!(app2.pending_update);
        assert!(app2.should_quit);
    }

    #[test]
    fn overdue_section_lists_undone_tasks_blocks_creation_and_supports_done_edit_del() {
        let tmp = TempDir::new("overdue_section");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let storage = Storage::new(tmp.path.clone());
        storage.ensure_dirs().unwrap();

        // Past undone event AND its undone past task should both appear in Overdue
        let EntityRef::Event { slug: ev_slug } = storage.create_event("Past Summit").unwrap()
        else {
            panic!("expected event");
        };
        storage
            .save_markdown(
                &tmp.path.join("events").join(format!("{ev_slug}.md")),
                "---\nname: Past Summit\nstart: 2026-12-10 09:00\nend: 2026-12-10 10:00\n---\n",
            )
            .unwrap();
        let ev_owner = TaskOwner::Event(ev_slug.clone());
        let EntityRef::Task { path: ev_t, .. } =
            storage.create_task(&ev_owner, &[], "Event Followup").unwrap()
        else {
            panic!("expected task");
        };
        storage
            .save_markdown(
                &tmp.path
                    .join("events")
                    .join(&ev_slug)
                    .join("tasks")
                    .join(format!("{}.md", ev_t[0])),
                "---\nname: Event Followup\ndue: 2026-12-15 10:00\n---\n",
            )
            .unwrap();

        let EntityRef::Project { path: proj_path } = storage.create_project("Backend").unwrap()
        else {
            panic!("expected project");
        };
        let proj_owner = TaskOwner::Project(proj_path.clone());
        let tasks_dir = storage.project_dir(&proj_path).join("tasks");

        for (name, due, done) in [
            ("Recent Overdue", "2026-12-16 14:00", false),
            ("Older Overdue", "2026-12-12", false),
            ("Done Past", "2026-12-14", true),
            ("Due Today", "2026-12-17", false),
            ("Future Task", "2026-12-20", false),
            ("Undated Task", "", false),
        ] {
            let EntityRef::Task { path, .. } =
                storage.create_task(&proj_owner, &[], name).unwrap()
            else {
                panic!("expected task");
            };
            storage
                .save_markdown(
                    &tasks_dir.join(format!("{}.md", path[0])),
                    &format!("---\nname: {name}\ndue: {due}\ndone: {done}\n---\n"),
                )
                .unwrap();
        }

        // Subtask under a done project should be excluded from Overdue
        let EntityRef::Project { path: done_proj } = storage.create_project("Archived").unwrap()
        else {
            panic!("expected project");
        };
        storage
            .set_markdown_done(
                &storage.project_dir(&done_proj).join("_project.md"),
                true,
            )
            .unwrap();
        let done_owner = TaskOwner::Project(done_proj.clone());
        let EntityRef::Task { path: arch_t, .. } = storage
            .create_task(&done_owner, &[], "Archived Overdue")
            .unwrap()
        else {
            panic!("expected task");
        };
        storage
            .save_markdown(
                &storage
                    .project_dir(&done_proj)
                    .join("tasks")
                    .join(format!("{}.md", arch_t[0])),
                "---\nname: Archived Overdue\ndue: 2026-12-10\n---\n",
            )
            .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        assert!(app.expanded.is_empty());
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Overdue));
        app.rebuild_rows(None);
        let overdue_names: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOverdue(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(
            overdue_names,
            vec!["Recent Overdue", "Event Followup", "Older Overdue", "Past Summit"]
        );

        // Select Overdue section header and verify /project, /event, /task are all blocked
        let overdue_header_idx = app
            .rows
            .iter()
            .position(|r| r.id == TreeNodeId::Section(SectionKind::Overdue))
            .unwrap();
        app.selected_index = overdue_header_idx;
        let orig_projects = app.data.projects.len();
        let orig_events = app.data.events.len();

        for cmd in ["/project Nope", "/event Nope", "/task Nope"] {
            app.execute_command_line(cmd);
            let (msg, is_err) = app.status_message.as_ref().unwrap();
            assert!(*is_err, "{cmd} should error in Overdue");
            assert!(msg.contains("Overdue"));
        }
        assert_eq!(app.data.projects.len(), orig_projects);
        assert_eq!(app.data.events.len(), orig_events);

        // Move to first Overdue task (`Recent Overdue`) and verify creation is still blocked
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.selected_row().unwrap().name, "Recent Overdue");
        assert_eq!(
            app.target_breadcrumb(),
            "Overdue > projects > Backend > Recent Overdue"
        );
        for cmd in ["/project Nope2", "/event Nope2", "/task Nope2"] {
            app.execute_command_line(cmd);
            assert!(app.status_message.as_ref().unwrap().1);
        }
        assert_eq!(app.data.projects.len(), orig_projects);
        assert_eq!(app.data.events.len(), orig_events);

        // /done on `Recent Overdue` marks it done and removes it from Overdue immediately
        app.execute_command_line("/done");
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Recent Overdue")
        );

        // Select `Event Followup` under Overdue and delete it via /del + y
        let followup_idx = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Event Followup")
            .unwrap();
        app.selected_index = followup_idx;
        app.execute_command_line("/del");
        app.handle_key(key(KeyCode::Char('y')));
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Event Followup")
        );

        // Remaining overdue task is only `Older Overdue`
        let remaining_overdue: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOverdue(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(remaining_overdue, vec!["Older Overdue", "Past Summit"]);
    }

    #[test]
    fn missing_date_symlinks_render_at_section_root_and_support_crud() {
        let tmp = TempDir::new("missing_date_symlinks");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        storage.create_event("Zeta Event").unwrap(); // undated
        storage.create_event("Standup").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events").join("standup.md"),
                "---\nname: Standup\nstart: 2026-12-17 09:00\n---\n",
            )
            .unwrap();
        let ev_owner = TaskOwner::Event("standup".to_string());
        storage
            .create_task(&ev_owner, &[], "Alpha Event Task")
            .unwrap();

        storage.create_project("Work").unwrap();
        let work_owner = TaskOwner::Project(vec!["work".to_string()]);
        let EntityRef::Task { path: p_task, .. } =
            storage.create_task(&work_owner, &[], "Middle Task").unwrap()
        else {
            panic!("expected task");
        };
        storage
            .create_task(&work_owner, &p_task, "Beta Subtask")
            .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        for node in [
            TreeNodeId::Section(SectionKind::Events),
            TreeNodeId::Section(SectionKind::Projects),
            TreeNodeId::Entity(EntityRef::Event {
                slug: "standup".to_string(),
            }),
            TreeNodeId::Entity(EntityRef::Project {
                path: vec!["work".to_string()],
            }),
            TreeNodeId::Entity(EntityRef::Task {
                owner: work_owner,
                path: p_task,
            }),
        ] {
            app.expanded.insert(node);
        }
        app.rebuild_rows(None);

        // Under `events`: undated event tasks and undated events are interleaved A-Z at depth 1
        let events_idx = app
            .rows
            .iter()
            .position(|r| r.id == TreeNodeId::Section(SectionKind::Events))
            .unwrap();
        let projects_idx = app
            .rows
            .iter()
            .position(|r| r.id == TreeNodeId::Section(SectionKind::Projects))
            .unwrap();
        let event_root_names: Vec<(&str, usize, bool)> = app.rows[events_idx + 1..projects_idx]
            .iter()
            .filter(|r| r.depth == 1)
            .map(|r| {
                (
                    r.name.as_str(),
                    r.depth,
                    matches!(r.id, TreeNodeId::InMissingDate(_)),
                )
            })
            .collect();
        assert_eq!(
            event_root_names,
            vec![
                ("Alpha Event Task", 1, true),
                ("Zeta Event", 1, false),
                ("Standup", 1, false),
            ]
        );

        // Under `projects`: undated project tasks/subtasks appear at depth 1 above project folders A-Z
        let project_root_names: Vec<(&str, usize, bool)> = app.rows[projects_idx + 1..]
            .iter()
            .filter(|r| r.depth == 1)
            .map(|r| {
                (
                    r.name.as_str(),
                    r.depth,
                    matches!(r.id, TreeNodeId::InMissingDate(_)),
                )
            })
            .collect();
        assert_eq!(
            project_root_names,
            vec![
                ("Beta Subtask", 1, true),
                ("Middle Task", 1, true),
                ("Work", 1, false),
            ]
        );

        // Selecting symlink shows canonical breadcrumb and /done removes symlink immediately
        let beta_link_idx = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::InMissingDate(_)) && r.name == "Beta Subtask")
            .unwrap();
        app.selected_index = beta_link_idx;
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Work > Middle Task > Beta Subtask"
        );
        app.execute_command_line("/done");
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InMissingDate(_)) && r.name == "Beta Subtask")
        );
        assert!(app.rows.iter().any(|r| {
            matches!(r.id, TreeNodeId::Entity(EntityRef::Task { .. }))
                && r.name == "Beta Subtask"
                && r.done
        }));

        // Deleting symlink removes both symlink and canonical task
        let alpha_link_idx = app
            .rows
            .iter()
            .position(|r| {
                matches!(r.id, TreeNodeId::InMissingDate(_)) && r.name == "Alpha Event Task"
            })
            .unwrap();
        app.selected_index = alpha_link_idx;
        app.execute_command_line("/del");
        app.handle_key(key(KeyCode::Char('y')));
        assert!(!app.rows.iter().any(|r| r.name == "Alpha Event Task"));
    }

    #[test]
    fn normal_mode_count_prefix_moves_with_j_k_and_g() {
        let tmp = TempDir::new("count_prefix");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        storage.create_project("Work").unwrap();
        let owner = TaskOwner::Project(vec!["work".to_string()]);
        for i in 1..=12 {
            storage
                .create_task(&owner, &[], &format!("Task {i:02}"))
                .unwrap();
        }

        let mut app = AppState::load_with_date(storage, today).unwrap();
        app.expanded.insert(TreeNodeId::Section(SectionKind::Projects));
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Overdue)));
        assert_eq!(app.selected_index, 0);

        // Leading 0 is ignored
        app.handle_key(key(KeyCode::Char('0')));
        assert_eq!(app.pending_count, None);

        // Multi-digit 12j moves 12 rows down
        type_str(&mut app, "12j");
        assert_eq!(app.selected_index, 12);
        assert_eq!(app.pending_count, None);

        // 5k moves 5 rows up
        type_str(&mut app, "5k");
        assert_eq!(app.selected_index, 7);

        // 99j clamps at last row
        type_str(&mut app, "99j");
        assert_eq!(app.selected_index, app.rows.len() - 1);

        // 99k clamps at first row
        type_str(&mut app, "99k");
        assert_eq!(app.selected_index, 0);

        // 3G jumps to 1-based line 3 (index 2, Today)
        type_str(&mut app, "3G");
        assert_eq!(app.selected_index, 2);
        assert_eq!(app.selected_row().unwrap().name, "Today");

        // 999G clamps to last row
        type_str(&mut app, "999G");
        assert_eq!(app.selected_index, app.rows.len() - 1);

        // 0G is treated as plain G (last row) since leading 0 is ignored
        app.selected_index = 0;
        type_str(&mut app, "0G");
        assert_eq!(app.selected_index, app.rows.len() - 1);

        // Non-motion key clears pending_count without moving
        app.selected_index = 2;
        app.handle_key(key(KeyCode::Char('4')));
        assert_eq!(app.pending_count, Some(4));
        app.handle_key(key(KeyCode::Char('x')));
        assert_eq!(app.pending_count, None);
        assert_eq!(app.selected_index, 2);
    }

    #[test]
    fn normal_mode_fuzzy_search_filters_cycles_with_tab_and_expands_on_enter() {
        let tmp = TempDir::new("fuzzy_search");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        storage.create_event("Chap Kickoff").unwrap();
        storage.create_project("Book").unwrap();
        let owner = TaskOwner::Project(vec!["book".to_string()]);
        let EntityRef::Task { path: chap1, .. } =
            storage.create_task(&owner, &[], "Chap 01").unwrap()
        else {
            panic!("expected task");
        };
        storage
            .create_task(&owner, &chap1, "Chap 02 Nested")
            .unwrap();
        storage.create_task(&owner, &[], "Appendix").unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        assert!(app.expanded.is_empty());

        // Single `f` sets pending_f, non-`f` clears it
        app.handle_key(key(KeyCode::Char('f')));
        assert!(app.pending_f);
        assert_eq!(app.mode, AppMode::Normal);
        app.handle_key(key(KeyCode::Char('x')));
        assert!(!app.pending_f);

        // `ff` opens floating fuzzy search popup with empty results when input is empty
        type_str(&mut app, "ff");
        assert_eq!(app.mode, AppMode::FuzzySearch);
        assert!(app.fuzzy_matches().is_empty());

        // Live filtering narrows to matching Chap items (`c02` fuzzy-matches `Chap 02 Nested` first)
        type_str(&mut app, "chap");
        let names: Vec<String> = app.fuzzy_matches().into_iter().map(|m| m.name).collect();
        assert_eq!(names.len(), 3);
        assert!(names.contains(&"Chap Kickoff".to_string()));
        assert!(names.contains(&"Chap 01".to_string()));
        assert!(names.contains(&"Chap 02 Nested".to_string()));

        // Tab and Shift+Tab cycle forward and backward wrapping around
        assert_eq!(app.fuzzy_selected, 0);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.fuzzy_selected, 1);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.fuzzy_selected, 2);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.fuzzy_selected, 0);
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.fuzzy_selected, 2);

        // Esc cancels without expanding or moving selection
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Normal);
        assert!(app.expanded.is_empty());
        assert_eq!(app.selected_row().unwrap().name, "Today");

        // `ff` + fuzzy subsequence `c02` + Enter expands collapsed ancestors and selects `Chap 02 Nested`
        type_str(&mut app, "ff");
        type_str(&mut app, "c02");
        assert_eq!(app.fuzzy_matches()[0].name, "Chap 02 Nested");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.selected_row().unwrap().name, "Chap 02 Nested");
    }

    #[test]
    fn right_panel_inline_and_global_search() {
        let tmp = TempDir::new("right_search");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Demo");
        app.execute_command_line("/edit");
        app.editor.lines = vec![
            "alpha beta alpha gamma".to_string(),
            "second line with Beta".to_string(),
            "café au lait".to_string(),
            "final ALPHA line".to_string(),
        ];
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 0;

        // Inline `fa` jumps to next 'a' (col 4), `;` repeats to col 11, `2fa`? test count + `,` reverse
        type_str(&mut app, "fa");
        assert_eq!(app.editor.cursor_col, 4);
        app.handle_key(key(KeyCode::Char(';')));
        assert_eq!(app.editor.cursor_col, 9); // 'a' in "beta"
        app.handle_key(key(KeyCode::Char(',')));
        assert_eq!(app.editor.cursor_col, 4);

        // `2fa` jumps to 2nd 'a' after col 4 -> col 11 ('a' in second "alpha")
        type_str(&mut app, "2fa");
        assert_eq!(app.editor.cursor_col, 11);

        // `t` stops right before target; `F` / `T` search backward
        app.editor.cursor_col = 0;
        type_str(&mut app, "tb");
        assert_eq!(app.editor.cursor_col, 5); // space right before 'b' in "beta"
        type_str(&mut app, "Fa");
        assert_eq!(app.editor.cursor_col, 4);
        type_str(&mut app, "Tl");
        assert_eq!(app.editor.cursor_col, 2); // 'p' right after 'l' in "alpha"

        // UTF-8 inline find
        app.editor.cursor_row = 2;
        app.editor.cursor_col = 0;
        type_str(&mut app, "fé");
        assert_eq!(app.editor.cursor_col, 3);

        // Global `/` search live-jumps case-insensitively and Esc restores origin
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 0;
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Search
            }
        );
        type_str(&mut app, "beta");
        assert_eq!((app.editor.cursor_row, app.editor.cursor_col), (0, 6));
        assert_eq!(app.editor.active_search.as_deref(), Some("beta"));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!((app.editor.cursor_row, app.editor.cursor_col), (0, 0));
        assert_eq!(app.editor.active_search, None);

        // Lock `/alpha` with Enter and iterate with `n` / `N` wrapping around
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "alpha");
        assert_eq!((app.editor.cursor_row, app.editor.cursor_col), (0, 0));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.editor.last_search.as_deref(), Some("alpha"));
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!((app.editor.cursor_row, app.editor.cursor_col), (0, 11));
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!((app.editor.cursor_row, app.editor.cursor_col), (3, 6));
        app.handle_key(key(KeyCode::Char('n')));
        assert_eq!((app.editor.cursor_row, app.editor.cursor_col), (0, 0));
        app.handle_key(KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT));
        assert_eq!((app.editor.cursor_row, app.editor.cursor_col), (3, 6));

        // Esc in VimNormal clears highlight
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.editor.active_search, None);
    }

    #[test]
    fn overdue_uses_time_and_defaults_date_only_to_end_of_day() {
        let tmp = TempDir::new("overdue_time");
        let storage = Storage::new(tmp.path.clone());
        storage.ensure_dirs().unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let now_afternoon = today.and_hms_opt(15, 0, 0).unwrap();

        fs::write(
            tmp.path.join("events").join("morning.md"),
            "---\nname: Morning Event\nstart: 2026-12-17 09:00\nend: 2026-12-17 10:00\n---\n",
        )
        .unwrap();
        fs::write(
            tmp.path.join("events").join("evening.md"),
            "---\nname: Evening Event\nstart: 2026-12-17 18:00\nend: 2026-12-17 19:00\n---\n",
        )
        .unwrap();

        let EntityRef::Project { path: proj_path } = storage.create_project("Work").unwrap() else {
            panic!("expected project");
        };
        let owner = TaskOwner::Project(proj_path.clone());
        let tasks_dir = storage.project_dir(&proj_path).join("tasks");
        for (name, due) in [
            ("Early Task", "2026-12-17 12:00"),
            ("Late Task", "2026-12-17 16:00"),
            ("Date Only Task", "2026-12-17"),
            ("Yesterday Task", "2026-12-16"),
        ] {
            let EntityRef::Task { path, .. } = storage.create_task(&owner, &[], name).unwrap() else {
                panic!("expected task");
            };
            storage
                .save_markdown(
                    &tasks_dir.join(format!("{}.md", path[0])),
                    &format!("---\nname: {name}\ndue: {due}\n---\n"),
                )
                .unwrap();
        }

        let mut app = AppState::load_with_datetime(storage, now_afternoon).unwrap();
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Overdue));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Todays));
        app.rebuild_rows(None);

        let overdue: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOverdue(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(overdue, vec!["Early Task", "Morning Event", "Yesterday Task"]);

        let todays: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InTodays(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(todays, vec!["Late Task", "Evening Event", "Date Only Task"]);

        // Advancing clock past 16:00 moves `Late Task` from Today to Overdue automatically
        app.set_now(today.and_hms_opt(16, 1, 0).unwrap());
        let overdue_after: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOverdue(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(
            overdue_after,
            vec!["Late Task", "Early Task", "Morning Event", "Yesterday Task"]
        );
        let todays_after: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InTodays(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(todays_after, vec!["Evening Event", "Date Only Task"]);
    }

    #[test]
    fn vim_visual_block_ctrl_q_yank_delete_change_and_insert() {
        let tmp = TempDir::new("vim_vblock");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        app.execute_command_line("/event Demo");
        app.execute_command_line("/edit");

        app.editor.lines = vec![
            "alpha".to_string(),
            "bb".to_string(),
            "gamma".to_string(),
            "delta".to_string(),
        ];
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 1; // 'l'

        // Enter Visual Block with Ctrl+Q, extend across rows 0..=2 and cols 1..=2
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::VisualBlock
            }
        );
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('l'))); // col 2

        // Yank block (`y`) — short row `bb` contributes only col 1 (`b`)
        app.handle_key(key(KeyCode::Char('y')));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Normal
            }
        );
        assert_eq!(app.yank_register.text, "lp\nb\nam");
        assert!(!app.yank_register.linewise);

        // Toggle between Visual (`v`) and Visual Block (`Ctrl+q`), then delete block (`d`)
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 1;
        app.handle_key(key(KeyCode::Char('v')));
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::VisualBlock
            }
        );
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('l')));
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(app.editor.lines, vec!["aha", "b", "gma", "delta"]);

        // Undo restores all rows at once
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.editor.lines, vec!["alpha", "bb", "gamma", "delta"]);

        // Block `I` inserts prefix on all selected rows where len >= col
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 0;
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(KeyEvent::new(KeyCode::Char('I'), KeyModifiers::SHIFT));
        assert_eq!(
            app.mode,
            AppMode::Edit {
                vim_mode: VimMode::Insert
            }
        );
        type_str(&mut app, "- ");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(
            app.editor.lines,
            vec!["- alpha", "- bb", "- gamma", "delta"]
        );

        // Block `A` appends after end column (skipping shorter rows)
        app.handle_key(key(KeyCode::Char('u')));
        app.editor.cursor_row = 0;
        app.editor.cursor_col = 2;
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT));
        type_str(&mut app, "!");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(
            app.editor.lines,
            vec!["alp!ha", "bb", "gam!ma", "delta"]
        );

        // Block `c` replaces rectangular selection across rows
        app.handle_key(key(KeyCode::Char('u')));
        app.editor.cursor_row = 2;
        app.editor.cursor_col = 1;
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('l'))); // rows 2..=3, cols 1..=2
        app.handle_key(key(KeyCode::Char('c')));
        type_str(&mut app, "XX");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(
            app.editor.lines,
            vec!["alpha", "bb", "gXXma", "dXXta"]
        );
    }

    #[test]
    fn nested_projects_crud_collections_breadcrumbs_fuzzy_and_done() {
        let tmp = TempDir::new("nested_proj_app");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let storage = Storage::new(tmp.path.clone());
        let mut app = AppState::load_with_date(storage, today).unwrap();

        // Create parent project, then nested sub-projects using explicit paths
        app.execute_command_line("/project Parent");
        assert_eq!(app.target_breadcrumb(), "projects > Parent");
        app.execute_command_line("/project Parent/Child A, Parent/Child B");
        assert_eq!(app.target_breadcrumb(), "projects > Parent > Child B");

        // Create task inside Child B -> undated symlink appears at root of `projects`
        app.execute_command_line("/task Sub Undated");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child B > Sub Undated"
        );
        assert!(app.rows.iter().any(|r| {
            matches!(r.id, TreeNodeId::InMissingDate(_))
                && r.depth == 1
                && r.name == "Sub Undated"
        }));

        // Creating a grandchild project explicitly by path nests inside Child B
        app.execute_command_line("/project Parent/Child B/Grandchild");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child B > Grandchild"
        );

        // Add due-today and overdue tasks inside Grandchild
        let gc_path = vec![
            "parent".to_string(),
            "child-b".to_string(),
            "grandchild".to_string(),
        ];
        let gc_owner = TaskOwner::Project(gc_path.clone());
        let EntityRef::Task { path: t_today, .. } = app
            .storage
            .create_task_with_due(&gc_owner, &[], "GC Today", Some("2026-12-17 23:00"))
            .unwrap()
        else {
            panic!("expected task");
        };
        let EntityRef::Task { path: t_late, .. } = app
            .storage
            .create_task_with_due(&gc_owner, &[], "GC Overdue", Some("2026-12-15"))
            .unwrap()
        else {
            panic!("expected task");
        };
        let _ = (t_today, t_late);
        app.reload_from_disk(None).unwrap();

        let today_names: Vec<String> = app
            .collect_todays_items()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(today_names, vec!["GC Today"]);
        let overdue_names: Vec<String> = app
            .collect_overdue_tasks()
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        assert_eq!(overdue_names, vec!["GC Overdue"]);

        // Fuzzy search finds nested sub-project and its task with full breadcrumb
        app.handle_key(key(KeyCode::Char('f')));
        app.handle_key(key(KeyCode::Char('f')));
        type_str(&mut app, "grandchild");
        let hits = app.fuzzy_matches();
        assert_eq!(hits[0].name, "Grandchild");
        assert_eq!(hits[0].breadcrumb, "projects > Parent > Child B");
        app.handle_key(key(KeyCode::Esc));

        // Marking Parent done excludes all nested tasks from Today, Overdue, and missing-date symlinks
        let parent_idx = app
            .rows
            .iter()
            .position(|r| r.name == "Parent")
            .unwrap();
        app.selected_index = parent_idx;
        app.execute_command_line("/done");
        assert!(app.collect_todays_items().is_empty());
        assert!(app.collect_overdue_tasks().is_empty());
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InMissingDate(_)))
        );
    }

    #[test]
    fn command_and_project_destination_tab_and_shift_tab_cycling() {
        let tmp = TempDir::new("cmd_dest_tab");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // Command-name cycling on `/de` (["/details", "/del"])
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "de");
        assert_eq!(app.command_selected, 0);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.command_selected, 1);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.command_selected, 0);
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.command_selected, 1);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/del ");
        app.handle_key(key(KeyCode::Esc));

        // Create Parent > Child > Grandchild, plus Alpha at root via explicit leading `/`
        app.execute_command_line("/project Parent");
        app.execute_command_line("/project Parent/Child");
        app.execute_command_line("/project Parent/Child/Grandchild");
        app.execute_command_line("/project /Alpha");
        assert_eq!(app.target_breadcrumb(), "projects > Alpha");

        // Typing `/project par` completes 1 level only (`Parent`, NOT `Child` or `Grandchild`)
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "project par");
        let (replace_start, leaf, matches) = app.active_path_completion().unwrap();
        assert_eq!(&app.command_input[replace_start..], "par");
        assert_eq!(leaf, "par");
        assert_eq!(matches, vec!["Parent"]);

        // Enter ONLY fills `Parent/` and stays in Command mode (does not create yet)
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_input, "/project Parent/");

        // Next level shows direct child only (`Child`, NOT `Grandchild`)
        let (_, leaf, matches) = app.active_path_completion().unwrap();
        assert_eq!(leaf, "");
        assert_eq!(matches, vec!["Child"]);

        // Enter drills into `/project Parent/Child/`
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/project Parent/Child/");
        let (_, _, matches) = app.active_path_completion().unwrap();
        assert_eq!(matches, vec!["Grandchild"]);

        // Typing a non-matching leaf hides completion; Enter creates inside Parent/Child
        type_str(&mut app, "LeafNew");
        assert!(app.active_path_completion().is_none());
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child > LeafNew"
        );

        // Plain `/project BrandNew` (no `/`, no match) while a nested project is selected creates under it
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "project SubFromSel");
        assert!(app.active_path_completion().is_none());
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child > LeafNew > SubFromSel"
        );

        // Plain `/project` while a task inside a project is selected creates inside that task's owning project
        app.execute_command_line("/task TaskInSub");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child > LeafNew > SubFromSel > TaskInSub"
        );
        app.execute_command_line("/project SiblingProj");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Parent > Child > LeafNew > SubFromSel > SiblingProj"
        );

        // Explicit leading `/` escapes back to root even when a nested project is selected
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "project /BrandNew");
        assert!(app.active_path_completion().is_none());
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.target_breadcrumb(), "projects > BrandNew");

        // Tab / BackTab cycle forward / backward across root matches on `/project `
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "project ");
        let (_, _, matches) = app.active_path_completion().unwrap();
        assert_eq!(matches, vec!["Alpha", "BrandNew", "Parent"]);
        assert_eq!(app.project_dest_selected, 0);
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.project_dest_selected, 1);
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.project_dest_selected, 0);
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.project_dest_selected, 2); // wraps to Parent
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/project Parent/");
        app.handle_key(key(KeyCode::Esc));

        // Batch create inside Parent using explicit paths
        app.execute_command_line("/project Parent/Sub1, Parent/Sub2");
        assert_eq!(app.target_breadcrumb(), "projects > Parent > Sub2");
        assert!(
            app.find_project(&["parent".to_string(), "sub1".to_string()])
                .is_some()
        );

        // Unknown parent path reports an error without creating anything
        app.execute_command_line("/project Missing/Nope");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("not found"))
        );
    }

    #[test]
    fn task_path_completion_and_nested_creation() {
        let tmp = TempDir::new("task_path_completion");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // Build hierarchy:
        // - projects: Work > Backend (sub-project) > API (task) > Auth (subtask), Work > Docs > Readme,
        //   Work > Archived (done), DoneProj (done)
        // - events: Launch > Checklist, DoneEvent (done)
        app.execute_command_line("/project Work");
        app.execute_command_line("/project Work/Backend");
        app.execute_command_line("/task API");
        app.execute_command_line("/task Auth");
        app.rebuild_rows(Some(TreeNodeId::Entity(EntityRef::Project {
            path: vec!["work".to_string()],
        })));
        app.execute_command_line("/task Docs");
        app.execute_command_line("/task Readme");
        app.rebuild_rows(Some(TreeNodeId::Entity(EntityRef::Project {
            path: vec!["work".to_string()],
        })));
        app.execute_command_line("/task Archived");
        app.execute_command_line("/done");
        app.execute_command_line("/project /DoneProj");
        app.execute_command_line("/done");
        app.execute_command_line("/event Launch");
        app.execute_command_line("/task Checklist");
        app.execute_command_line("/event DoneEvent");
        app.execute_command_line("/done");

        // Regardless of selection position (even `projects` header, `events` header, or nested task),
        // `/task ` suggests top-level undone projects AND events only (1 level at a time).
        for sel in [
            TreeNodeId::Section(SectionKind::Projects),
            TreeNodeId::Section(SectionKind::Events),
            TreeNodeId::Section(SectionKind::Todays),
            TreeNodeId::Entity(EntityRef::Task {
                owner: TaskOwner::Project(vec!["work".to_string(), "backend".to_string()]),
                path: vec!["api".to_string()],
            }),
        ] {
            app.rebuild_rows(Some(sel));
            app.handle_key(key(KeyCode::Char('/')));
            type_str(&mut app, "task ");
            assert!(app.is_path_command_input());
            let (_, leaf, matches) = app.active_path_completion().unwrap();
            assert_eq!(leaf, "");
            assert_eq!(matches, vec!["Launch", "Work"]);
            app.handle_key(key(KeyCode::Esc));
        }

        // From `projects` header, Tab/BackTab cycle across top-level matches and drill down 1 level at a time
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Projects)));
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "task ");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.project_dest_selected, 1); // Work
        app.handle_key(key(KeyCode::BackTab));
        assert_eq!(app.project_dest_selected, 0); // Launch
        app.handle_key(key(KeyCode::Tab));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Command);
        assert_eq!(app.command_input, "/task Work/");

        // Inside `Work/`: direct sub-project (`Backend`) and direct undone task (`Docs`), NOT `API`/`Readme`/`Archived`
        let (_, leaf, matches) = app.active_path_completion().unwrap();
        assert_eq!(leaf, "");
        assert_eq!(matches, vec!["Backend", "Docs"]);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/task Work/Backend/");

        // Inside `Work/Backend/`: direct task `API` (not `Auth`)
        let (_, _, matches) = app.active_path_completion().unwrap();
        assert_eq!(matches, vec!["API"]);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/task Work/Backend/API/");

        // Inside `Work/Backend/API/`: direct subtask `Auth`
        let (_, _, matches) = app.active_path_completion().unwrap();
        assert_eq!(matches, vec!["Auth"]);

        // Typing a non-matching leaf hides completion; Enter creates nested subtask from `projects` header
        type_str(&mut app, "RateLimit");
        assert!(app.active_path_completion().is_none());
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Work > Backend > API > RateLimit"
        );

        // From `events` header, drill into an event and create a nested subtask
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Events)));
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "task la");
        let (_, leaf, matches) = app.active_path_completion().unwrap();
        assert_eq!(leaf, "la");
        assert_eq!(matches, vec!["Launch"]);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/task Launch/");
        let (_, _, matches) = app.active_path_completion().unwrap();
        assert_eq!(matches, vec!["Checklist"]);
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.command_input, "/task Launch/Checklist/");
        type_str(&mut app, "Verify DNS");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(
            app.target_breadcrumb(),
            "events > Launch > Checklist > Verify DNS"
        );

        // Mixed batch while `Today` is selected: explicit path gets NO due date; plain name goes in Inbox with due=today
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Todays)));
        app.execute_command_line("/task Work/Backend/Metrics, Launch/Standup, TodayErrand");
        let metrics = app
            .find_task(
                &TaskOwner::Project(vec!["work".to_string(), "backend".to_string()]),
                &["metrics".to_string()],
            )
            .unwrap();
        assert_eq!(metrics.due, "");
        let standup = app
            .find_task(&TaskOwner::Event("launch".to_string()), &["standup".to_string()])
            .unwrap();
        assert_eq!(standup.due, "");
        let errand = app
            .find_task(
                &TaskOwner::Project(vec!["inbox".to_string()]),
                &["todayerrand".to_string()],
            )
            .unwrap();
        assert_eq!(errand.due, "2026-12-17");

        // Creating a task or project while a missing-date symlink is selected targets that task / its owning project
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Projects));
        app.rebuild_rows(Some(TreeNodeId::InMissingDate(EntityRef::Task {
            owner: TaskOwner::Project(vec!["work".to_string()]),
            path: vec!["docs".to_string()],
        })));
        app.execute_command_line("/task FromSymlink");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Work > Docs > FromSymlink"
        );
        app.execute_command_line("/project FromSymlinkProj");
        assert_eq!(
            app.target_breadcrumb(),
            "projects > Work > FromSymlinkProj"
        );

        // Unknown parent path, empty leaf, and leading slash report errors atomically
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Projects)));
        app.execute_command_line("/task Missing/Nope");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("not found"))
        );
        app.execute_command_line("/task Work/");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("cannot be empty"))
        );
        app.execute_command_line("/task Work/ShouldNotExist, Missing/Bad");
        assert!(
            app.find_task(
                &TaskOwner::Project(vec!["work".to_string()]),
                &["shouldnotexist".to_string()]
            )
            .is_none()
        );

        // Overdue guard blocks all `/task` creation (both plain and explicit paths)
        app.rebuild_rows(Some(TreeNodeId::Section(SectionKind::Overdue)));
        app.execute_command_line("/task Work/Nope");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("Overdue"))
        );
        app.execute_command_line("/task Nope");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("Overdue"))
        );
        // Completion still shows top-level projects/events regardless of selection
        app.handle_key(key(KeyCode::Char('/')));
        type_str(&mut app, "task ");
        assert_eq!(
            app.active_path_completion().unwrap().2,
            vec!["Inbox", "Launch", "Work"]
        );
        app.handle_key(key(KeyCode::Esc));
    }

    #[test]
    fn command_mode_only_triggered_by_slash_in_normal_mode() {
        let tmp = TempDir::new("cmd_mode_key");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();
        app.execute_command_line("/project Alpha");

        // In Normal mode, `:` does NOT enter Command mode; `/` does.
        assert_eq!(app.mode, AppMode::Normal);
        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(app.mode, AppMode::Normal);
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Command);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.mode, AppMode::Normal);

        // In Details mode (right pane focused), neither `/` nor `:` enters Command mode.
        app.execute_command_line("/details");
        app.handle_key(key(KeyCode::Tab));
        assert_eq!(app.mode, AppMode::Details);
        app.handle_key(key(KeyCode::Char('/')));
        assert_eq!(app.mode, AppMode::Details);
        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(app.mode, AppMode::Details);
    }

    #[test]
    fn ongoing_section_is_exclusive_blocks_creation_and_clears_on_done() {
        let tmp = TempDir::new("ongoing_section");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let now = today.and_hms_opt(12, 0, 0).unwrap();

        storage.create_project("Work").unwrap();
        let owner = TaskOwner::Project(vec!["work".to_string()]);
        let EntityRef::Task { path: t_today, .. } =
            storage.create_task(&owner, &[], "Today WIP").unwrap()
        else {
            panic!("expected task");
        };
        let EntityRef::Task { path: t_overdue, .. } =
            storage.create_task(&owner, &[], "Overdue WIP").unwrap()
        else {
            panic!("expected task");
        };
        let tasks_dir = tmp.path.join("projects").join("work").join("tasks");
        storage
            .save_markdown(
                &tasks_dir.join(format!("{}.md", t_today[0])),
                "---\nname: Today WIP\ndue: 2026-12-17 18:00\n---\n",
            )
            .unwrap();
        storage
            .save_markdown(
                &tasks_dir.join(format!("{}.md", t_overdue[0])),
                "---\nname: Overdue WIP\ndue: 2026-12-15\n---\n",
            )
            .unwrap();

        let mut app = AppState::load_with_datetime(storage, now).unwrap();
        assert_eq!(app.rows[1].name, "Ongoing");

        // Expand Overdue, Ongoing, Today
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Overdue));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Ongoing));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Todays));
        app.rebuild_rows(None);

        // Mark Today WIP as ongoing -> moves exclusively from Today to Ongoing
        let today_wip_idx = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Today WIP")
            .unwrap();
        app.selected_index = today_wip_idx;
        app.execute_command_line("/ongoing");
        assert!(
            app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOngoing(_)) && r.name == "Today WIP")
        );
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Today WIP")
        );

        // Mark Overdue WIP as ongoing -> moves exclusively from Overdue to Ongoing (sorted desc)
        let overdue_wip_idx = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Overdue WIP")
            .unwrap();
        app.selected_index = overdue_wip_idx;
        app.execute_command_line("/ongoing");
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Overdue WIP")
        );
        let ongoing_names: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOngoing(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(ongoing_names, vec!["Today WIP", "Overdue WIP"]);

        // Creating /project, /event, /task inside Ongoing is blocked
        let ongoing_header_idx = app
            .rows
            .iter()
            .position(|r| r.id == TreeNodeId::Section(SectionKind::Ongoing))
            .unwrap();
        app.selected_index = ongoing_header_idx;
        for cmd in ["/project Foo", "/event Bar", "/task Baz"] {
            app.execute_command_line(cmd);
            let (msg, is_err) = app.status_message.as_ref().unwrap();
            assert!(*is_err, "{cmd} should error in Ongoing");
            assert!(msg.contains("Ongoing"));
        }

        // Marking an ongoing task /done clears ongoing and removes it from Ongoing
        let first_ongoing_idx = app
            .rows
            .iter()
            .position(|r| matches!(r.id, TreeNodeId::InOngoing(_)) && r.name == "Today WIP")
            .unwrap();
        app.selected_index = first_ongoing_idx;
        assert_eq!(
            app.target_breadcrumb(),
            "Ongoing > projects > Work > Today WIP"
        );
        app.execute_command_line("/done");
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOngoing(_)) && r.name == "Today WIP")
        );
        let saved_task = app
            .find_task(&owner, &t_today)
            .unwrap();
        assert!(saved_task.done);
        assert!(!saved_task.ongoing);
    }

    #[test]
    fn prevents_duplicate_siblings_in_create_batch_and_edit_rename() {
        let tmp = TempDir::new("no_dup_siblings_app");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();

        // In-batch duplicate on Today does not create an empty Inbox project
        app.execute_command_line("/task Pay, pay");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("already exists"))
        );
        assert!(app.find_project(&["inbox".to_string()]).is_none());

        // Atomic batch rejection for events and projects
        app.execute_command_line("/event Sync");
        app.execute_command_line("/event Demo, Sync");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("already exists"))
        );
        assert!(app.find_event("demo").is_none());

        app.execute_command_line("/project Work");
        app.execute_command_line("/project /Other, /Work");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("already exists"))
        );
        assert!(app.find_project(&["other".to_string()]).is_none());

        // Duplicate done sibling is also blocked
        app.execute_command_line("/project /Work/DoneSub");
        app.execute_command_line("/done");
        app.execute_command_line("/project /Work/donesub");
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("already exists"))
        );
        assert_eq!(app.find_project(&["work".to_string()]).unwrap().projects.len(), 1);

        // Same name allowed under a different parent
        app.execute_command_line("/project /Other");
        app.execute_command_line("/project /Other/DoneSub");
        assert!(
            app.find_project(&["other".to_string(), "donesub".to_string()])
                .is_some()
        );

        // Option A: direct task and sub-project under Work may share the same name
        app.execute_command_line("/task /Work/DoneSub");
        assert!(
            app.find_task(
                &TaskOwner::Project(vec!["work".to_string()]),
                &["donesub".to_string()],
            )
            .is_some()
        );

        // Duplicate rename via /edit is blocked and keeps editor open/dirty
        app.execute_command_line("/task /Work/Alpha");
        app.execute_command_line("/task /Work/Beta");
        app.execute_command_line("/edit");
        app.editor.lines[1] = "name: alpha".to_string();
        app.editor.dirty = true;
        assert!(!app.save_editor());
        assert!(app.editor.dirty);
        assert!(
            app.status_message
                .as_ref()
                .is_some_and(|(msg, is_err)| *is_err && msg.contains("already exists"))
        );

        // Recasing own name via /edit is still allowed
        app.editor.lines[1] = "name: BETA".to_string();
        assert!(app.save_editor());
        assert!(!app.editor.dirty);
    }

    #[test]
    fn ongoing_supports_events_exclusively_with_independent_child_tasks() {
        let tmp = TempDir::new("ongoing_events");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let storage = Storage::new(tmp.path.clone());
        storage.create_event("Today Conf").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events").join("today-conf.md"),
                "---\nname: Today Conf\nstart: 2026-12-17 09:00\nend: 2026-12-17 18:00\n---\n",
            )
            .unwrap();
        let ev_owner = TaskOwner::Event("today-conf".to_string());
        storage
            .create_task_with_due(&ev_owner, &[], "Conf Prep", Some("2026-12-17"))
            .unwrap();
        storage.create_event("Past Summit").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events").join("past-summit.md"),
                "---\nname: Past Summit\nstart: 2026-12-15 09:00\nend: 2026-12-15 17:00\n---\n",
            )
            .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Ongoing));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Todays));
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Overdue));
        app.rebuild_rows(None);

        // Mark Today Conf ongoing -> moves from Today to Ongoing, while its child task stays in Today
        app.rebuild_rows(Some(TreeNodeId::Entity(EntityRef::Event {
            slug: "today-conf".to_string(),
        })));
        app.execute_command_line("/ongoing");
        assert!(
            app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOngoing(_)) && r.name == "Today Conf")
        );
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Today Conf")
        );
        assert!(
            app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InTodays(_)) && r.name == "Conf Prep")
        );

        // Mark Past Summit ongoing -> moves from Overdue to Ongoing (sorted desc)
        app.rebuild_rows(Some(TreeNodeId::Entity(EntityRef::Event {
            slug: "past-summit".to_string(),
        })));
        app.execute_command_line("/ongoing");
        let ongoing_names: Vec<&str> = app
            .rows
            .iter()
            .filter(|r| matches!(r.id, TreeNodeId::InOngoing(_)))
            .map(|r| r.name.as_str())
            .collect();
        assert_eq!(ongoing_names, vec!["Today Conf", "Past Summit"]);
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOverdue(_)) && r.name == "Past Summit")
        );

        // Marking an ongoing event /done clears ongoing and removes it from Ongoing
        app.rebuild_rows(Some(TreeNodeId::InOngoing(EntityRef::Event {
            slug: "today-conf".to_string(),
        })));
        app.execute_command_line("/done");
        let ev = app.find_event("today-conf").unwrap();
        assert!(ev.done);
        assert!(!ev.ongoing);
        assert!(
            !app.rows
                .iter()
                .any(|r| matches!(r.id, TreeNodeId::InOngoing(_)) && r.name == "Today Conf")
        );
    }
}
