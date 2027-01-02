pub mod command;
pub mod hierarchy;
pub mod markdown;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};

use crate::app::{AppMode, AppState, PanelMode};
use command::{dim_background, render_command_box, render_command_popup, render_fuzzy_popup};
use hierarchy::render_hierarchy;
use markdown::render_markdown_panel;

/// Renders the entire Ratatui frame (top breadcrumb/status bar + 2-pane split + command/hints box + popup).
pub fn render(frame: &mut Frame, app: &mut AppState) {
    let root_chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(3),
        ])
        .split(frame.area());

    render_top_bar(frame, root_chunks[0], app);

    match app.panel_mode {
        PanelMode::Hidden => {
            render_hierarchy(frame, root_chunks[1], app);
        }
        PanelMode::Details | PanelMode::EmbeddedEditor => {
            let main_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
                .split(root_chunks[1]);

            render_hierarchy(frame, main_chunks[0], app);
            render_markdown_panel(frame, main_chunks[1], app);
        }
    }
    if matches!(app.mode, AppMode::FuzzySearch) {
        dim_background(frame, frame.area());
    }
    render_command_box(frame, root_chunks[2], app);
    render_command_popup(frame, root_chunks[2], app);
    render_fuzzy_popup(frame, root_chunks[2], app);
    render_update_popup(frame, frame.area(), app);
}

/// Returns the x-coordinate where the right panel starts when split mode is active.
pub fn split_panel_x(width: u16, panel_mode: PanelMode) -> Option<u16> {
    match panel_mode {
        PanelMode::Hidden => None,
        PanelMode::Details | PanelMode::EmbeddedEditor => {
            let main_chunks = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(40), Constraint::Percentage(60)])
                .split(Rect::new(0, 0, width, 1));
            Some(main_chunks[1].left())
        }
    }
}

fn display_width(text: &str) -> usize {
    Span::raw(text).width()
}

fn truncate_to_width(text: &str, max_width: usize) -> String {
    if display_width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let mut buf = [0u8; 4];
        let s = ch.encode_utf8(&mut buf);
        let w = display_width(s);
        if used + w > max_width - 1 {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

/// Shortens a `" > "`-separated breadcrumb path to fit within `max_width` display columns.
/// Progressively abbreviates ancestor segments first (keeping the selected leaf intact),
/// then collapses middle ancestors to `…`, then falls back to `… > <leaf>` and leaf truncation.
fn shorten_breadcrumb_segments(full: &str, max_width: usize) -> Vec<String> {
    if max_width == 0 || full.is_empty() {
        return Vec::new();
    }
    let parts: Vec<&str> = full.split(" > ").collect();
    let sep_w = 3; // " > "
    let total_w: usize = parts.iter().map(|p| display_width(p)).sum::<usize>()
        + sep_w * parts.len().saturating_sub(1);
    if total_w <= max_width {
        return parts.into_iter().map(str::to_string).collect();
    }
    if parts.len() == 1 {
        return vec![truncate_to_width(parts[0], max_width)];
    }

    let ancestors = &parts[..parts.len() - 1];
    let leaf = parts[parts.len() - 1];
    let leaf_w = display_width(leaf);

    // 1. Abbreviate ancestor segments with a shared max width cap, preserving short ones in full
    let needed_fixed = leaf_w + sep_w * ancestors.len();
    if max_width > needed_fixed {
        let budget = max_width - needed_fixed;
        let max_anc_w = ancestors
            .iter()
            .map(|a| display_width(a))
            .max()
            .unwrap_or(0);
        for cap in (2..max_anc_w).rev() {
            let sum: usize = ancestors
                .iter()
                .map(|a| display_width(a).min(cap))
                .sum();
            if sum <= budget {
                let mut out: Vec<String> = ancestors
                    .iter()
                    .map(|a| truncate_to_width(a, cap))
                    .collect();
                out.push(leaf.to_string());
                return out;
            }
        }
    }

    // 2. Collapse middle ancestors to `…`, keeping root + `…` + leaf (abbreviating root if needed)
    if ancestors.len() >= 2 {
        let fixed = display_width("…") + leaf_w + sep_w * 2;
        if max_width >= fixed + 2 {
            let root_cap = max_width - fixed;
            return vec![
                truncate_to_width(ancestors[0], root_cap),
                "…".to_string(),
                leaf.to_string(),
            ];
        }
    }

    // 3. Keep `… > <leaf>` if it fits
    let ellipsis_leaf_w = display_width("…") + sep_w + leaf_w;
    if ellipsis_leaf_w <= max_width {
        return vec!["…".to_string(), leaf.to_string()];
    }

    // 4. Truncate leaf itself to fit
    vec![truncate_to_width(leaf, max_width)]
}

/// Returns the parent breadcrumb path for the top bar, excluding the selected entity itself.
/// Top-level section headers (no `" > "` separator) keep their section label.
fn parent_breadcrumb(full: &str) -> &str {
    match full.rsplit_once(" > ") {
        Some((parent, _)) => parent,
        None => full,
    }
}

fn render_top_bar(frame: &mut Frame, area: Rect, app: &AppState) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let (mode_label, mode_color) = command::mode_badge(&app.mode, app.command_mode);
    let left_line = Line::from(vec![
        Span::styled(
            mode_label,
            Style::default()
                .bg(mode_color)
                .fg(Color::Black)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        command::sync_badge_span(&app.sync_status),
    ]);
    let left_w = (left_line.width() as u16).min(area.width);
    let [left_area, crumb_area] = Layout::horizontal([
        Constraint::Length(left_w),
        Constraint::Min(0),
    ])
    .areas(area);

    let full = app.target_breadcrumb();
    let breadcrumb = parent_breadcrumb(&full);
    let pad_left = if crumb_area.width > 3 { 2 } else { 0 };
    let pad_right = usize::from(crumb_area.width > 3);
    let max_width = (crumb_area.width as usize).saturating_sub(pad_left + pad_right);
    let segments = shorten_breadcrumb_segments(breadcrumb, max_width);

    let mut spans = Vec::with_capacity(segments.len() * 2 + 1);
    if pad_left > 0 {
        spans.push(Span::raw("  "));
    }
    for (idx, seg) in segments.iter().enumerate() {
        let is_leaf = idx + 1 == segments.len();
        if is_leaf {
            spans.push(Span::styled(seg.clone(), Style::default().fg(Color::White)));
        } else {
            spans.push(Span::styled(
                seg.clone(),
                Style::default().fg(Color::DarkGray),
            ));
            spans.push(Span::styled(" > ", Style::default().fg(Color::DarkGray)));
        }
    }
    frame.render_widget(Paragraph::new(left_line), left_area);
    frame.render_widget(Paragraph::new(Line::from(spans)), crumb_area);
}

fn render_update_popup(frame: &mut Frame, area: Rect, app: &AppState) {
    if !app.show_update_popup {
        return;
    }
    let Some(info) = app.available_update.as_ref() else {
        return;
    };
    if area.width < 24 || area.height < 8 {
        return;
    }

    let popup_w = area.width.min(62);
    let popup_h = 8u16.min(area.height);
    let x = area.x + (area.width - popup_w) / 2;
    let y = area.y + (area.height - popup_h) / 2;
    let popup_area = Rect::new(x, y, popup_w, popup_h);

    let summary = if info.summary.is_empty() {
        "New commit on main branch".to_string()
    } else {
        info.summary.clone()
    };

    let text = Text::from(vec![
        Line::from(vec![
            Span::styled(
                "A newer build on ",
                Style::default().fg(Color::White),
            ),
            Span::styled(
                "main",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" ({}) is available.", info.short_sha),
                Style::default().fg(Color::White),
            ),
        ]),
        Line::from(""),
        Line::from(Span::styled(summary, Style::default().fg(Color::Yellow))),
        Line::from(""),
        Line::from(vec![
            Span::styled(
                "[Enter / u]",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Update & restart    "),
            Span::styled(
                "[Esc / d]",
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Dismiss"),
        ]),
    ]);

    frame.render_widget(Clear, popup_area);
    let popup = Paragraph::new(text)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Green))
                .title(" Update Available "),
        )
        .wrap(Wrap { trim: true });
    frame.render_widget(popup, popup_area);
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use chrono::NaiveDate;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use super::*;
    use crate::storage::Storage;
    use crate::sync::SyncStatus;

    static NEXT_ID: AtomicUsize = AtomicUsize::new(1);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "copitask_ui_test_{prefix}_{}_{}",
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

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            let mut x = 0;
            while x < buf.area.width {
                let symbol = buf[(x, y)].symbol();
                out.push_str(symbol);
                x += Span::raw(symbol).width().max(1) as u16;
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn partial_sync_badge_explains_the_path_and_clears_on_recovery() {
        let tmp = TempDir::new("partial_sync");
        let mut app = AppState::load(Storage::new(tmp.path.clone())).unwrap();
        let mut stats = crate::sync::SyncStats::default();
        stats
            .skipped_duplicates
            .insert("events/example.md".into(), 3);
        app.sync_status = SyncStatus::Partial(stats.duplicate_warning().unwrap());
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);
        assert!(screen.contains("[Partial]"));
        assert!(screen.contains("3 copies of \"events/example.md\""));
        let buf = terminal.backend().buffer();
        let top_bar: String = (0..100).map(|x| buf[(x, 0)].symbol()).collect();
        assert!(top_bar.contains("NORMAL"));
        assert!(top_bar.contains("[Partial]"));
        app.sync_status = SyncStatus::Synced;
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);
        assert!(screen.contains("[GDrive]"));
        assert!(!screen.contains("Skipped"));
    }

    #[test]
    fn renders_names_only_hierarchy_and_details_panel() {
        let tmp = TempDir::new("render");
        let storage = Storage::new(tmp.path.clone());
        let event = storage.create_event("Design Sync").unwrap();
        if let crate::model::EntityRef::Event { project_path, slug } = &event {
            let md_path = storage
                .events_dir_for(project_path)
                .join(format!("{slug}.md"));
            storage
                .save_markdown(
                    &md_path,
                    "---\nname: Design Sync\nstart: 2026-12-17 14:00\nend: 2026-12-17 15:30\nestimated: 1.5h\n---\n\n## Related Docs / Notes\n- Agenda item\n",
                )
                .unwrap();
        }

        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(storage, today).unwrap();
        assert!(app.expanded.is_empty());
        // Expand Today and move from `Today` (initial selection, below `Overdue`) to `Design Sync`
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));

        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let hidden_screen = buffer_text(&terminal);

        // By default, Hierarchy fills the full workspace width and the right panel is hidden
        assert!(hidden_screen.contains("NORMAL"));
        assert!(!hidden_screen.contains("Hierarchy"));
        assert!(hidden_screen.contains("Design Sync"));
        assert!(!hidden_screen.contains("READ-ONLY"));
        assert!(!hidden_screen.contains("14:00"));
        let border_line: String = hidden_screen.lines().nth(1).unwrap().chars().collect();
        assert_eq!(border_line.chars().nth(99), Some('┐'));

        // Running /details opens the right-sided panel in 40/60 split with Left Hierarchy focused
        app.execute_command_line("/details");
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);

        assert!(!screen.contains("Hierarchy"));
        assert!(screen.contains("NORMAL"));
        assert!(!screen.contains("READ-ONLY"));
        let split_border_line: String = screen.lines().nth(1).unwrap().chars().collect();
        assert!(!split_border_line.contains("Design Sync"));
        assert!(screen.contains("14:00"));

        // Pressing Tab moves focus to the right Details pane
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let details_focused_screen = buffer_text(&terminal);
        assert!(details_focused_screen.contains("DETAILS"));
        assert_eq!(
            terminal.backend().buffer()[(0, 1)].fg,
            Color::DarkGray
        );

        // Ensure left 40% pane shows names only (no `14:00` or `1.5h` in left columns)
        let left_only: String = screen
            .lines()
            .map(|line| line.chars().take(38).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(left_only.contains("Design Sync"));
        assert!(!left_only.contains("14:00"));
        assert!(!left_only.contains("1.5h"));
        let hierarchy_box_only: String = left_only
            .lines()
            .skip(1)
            .take(19)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!hierarchy_box_only.contains("> "));

        // q closes focused Details panel back to full-width Hierarchy
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let closed_screen = buffer_text(&terminal);
        assert!(closed_screen.contains("NORMAL"));
        assert!(!closed_screen.contains("14:00"));

        // Command suggestion: typing /de displays longest matching (/details) inline & in popup
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let suggest_screen = buffer_text(&terminal);
        assert!(suggest_screen.contains("COMMAND (I)"));
        assert!(suggest_screen.contains(" INSERT "));
        assert!(!suggest_screen.contains(" Command "));
        assert!(suggest_screen.contains("/details"));
        assert!(!suggest_screen.contains("<names>"));
        // Esc enters Command Normal mode (hiding popup & inline hint); second Esc exits back to Normal
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let cmd_normal_screen = buffer_text(&terminal);
        assert!(cmd_normal_screen.contains("COMMAND (N)"));
        assert!(cmd_normal_screen.contains(" NORMAL "));
        assert!(!cmd_normal_screen.contains(" Command "));
        assert!(!cmd_normal_screen.contains("Commands"));
        assert!(!cmd_normal_screen.contains("/details"));
        // Second consecutive Esc cancels Command mode back to Normal
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // Expand events so fallback selection after /done lands on canonical Design Sync
        app.expanded
            .insert(crate::model::TreeNodeId::Section(crate::model::SectionKind::Events));
        app.rebuild_rows(None);
        // Marking Design Sync done via /done styles it CROSSED_OUT in Hierarchy and hides Done: in /details
        app.selected_index = 3; // Design Sync under Today (row 0: Overdue, row 1: Ongoing, row 2: Today)
        app.execute_command_line("/details");
        app.execute_command_line("/done");
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let done_screen = buffer_text(&terminal);
        assert!(!done_screen.contains("READ-ONLY"));
        assert!(done_screen.contains("14:00"));
        assert!(!done_screen.contains("Done:"));
        let buf = terminal.backend().buffer();
        let row_y = (1..buf.area.height)
            .find(|&y| {
                let line: String = (0..38).map(|x| buf[(x, y)].symbol()).collect();
                line.contains("Design Sync")
            })
            .unwrap();
        let cell_x = (0..38)
            .find(|&x| buf[(x, row_y)].symbol() == "D")
            .unwrap();
        assert!(buf[(cell_x, row_y)].modifier.contains(Modifier::CROSSED_OUT));

        // Update pop-up notification renders when available
        app.set_available_update(crate::update::UpdateInfo {
            remote_sha: "abcdef1234567890".to_string(),
            short_sha: "abcdef1".to_string(),
            summary: "Fix sync bug".to_string(),
        });
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let update_screen = buffer_text(&terminal);
        assert!(update_screen.contains("Update Available"));
        assert!(update_screen.contains("abcdef1"));
        assert!(update_screen.contains("Fix sync bug"));
    }

    #[test]
    fn renders_entity_icons_without_fold_glyphs() {
        let tmp = TempDir::new("icons");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        storage.create_event("Standup").unwrap();
        storage.create_event("Summit").unwrap();
        let ev_owner = crate::model::TaskOwner::Event {
            project_path: Vec::new(),
            slug: "summit".to_string(),
        };
        storage.create_task(&ev_owner, &[], "Book Venue").unwrap();
        storage.create_project("EmptyProj").unwrap();
        storage.create_project("ActiveProj").unwrap();
        let owner = crate::model::TaskOwner::Project(vec!["activeproj".to_string()]);
        storage.create_task(&owner, &[], "Undone Task").unwrap();
        storage.create_task(&owner, &[], "Done Task").unwrap();
        storage
            .set_markdown_done(
                &tmp.path
                    .join("projects")
                    .join("activeproj")
                    .join("tasks")
                    .join("done-task.md"),
                true,
            )
            .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        assert!(app.expanded.is_empty());

        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let startup_screen = buffer_text(&terminal);
        assert!(startup_screen.contains("\u{f0da} events"));
        assert!(startup_screen.contains("\u{f0da} projects"));

        // Expand Events, Projects, and ActiveProj so their children render, leave EmptyProj empty
        app.expanded
            .insert(crate::model::TreeNodeId::Section(crate::model::SectionKind::Events));
        app.expanded
            .insert(crate::model::TreeNodeId::Section(crate::model::SectionKind::Projects));
        app.expanded
            .insert(crate::model::TreeNodeId::Entity(crate::model::EntityRef::Project {
                path: vec!["activeproj".to_string()],
            }));
        app.rebuild_rows(None);

        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);

        // No ▼/▸ fold glyphs remain
        assert!(!screen.contains('▼'));
        assert!(!screen.contains('▸'));

        // Sections
        assert!(screen.contains("\u{f0955}  Overdue"));
        assert!(screen.contains("\u{f00f6}  Today"));
        assert!(screen.contains("\u{f0d7} events"));
        assert!(screen.contains("\u{f0d7} projects"));

        // Event & Project states (with task: \u{f0e7}, without task: \u{26a1}\u{fe0e})
        assert!(screen.contains("\u{26a1}\u{fe0e}  Standup"));
        assert!(screen.contains("\u{f0e7}  Summit"));
        let label_column = |label: &str| {
            let (prefix, _) = screen
                .lines()
                .find_map(|line| line.split_once(label))
                .unwrap();
            Span::raw(prefix).width()
        };
        assert_eq!(label_column("Standup"), label_column("Summit"));
        assert!(screen.contains("\u{f114}  EmptyProj"));
        assert!(screen.contains("\u{f115}  ActiveProj"));

        // Task states
        assert!(screen.contains("\u{f0130}  Undone Task"));
        assert!(screen.contains("\u{f1927}  Done Task"));

        // Collapsing sections and ActiveProj switches their icons to closed carets/folder
        app.expanded
            .remove(&crate::model::TreeNodeId::Section(crate::model::SectionKind::Events));
        app.expanded
            .remove(&crate::model::TreeNodeId::Entity(crate::model::EntityRef::Project {
                path: vec!["activeproj".to_string()],
            }));
        app.rebuild_rows(None);
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let collapsed_screen = buffer_text(&terminal);
        assert!(collapsed_screen.contains("\u{f0da} events"));
        assert!(collapsed_screen.contains("\u{f07b}  ActiveProj"));
    }

    #[test]
    fn hierarchy_icons_follow_the_last_unfinished_task() {
        let tmp = TempDir::new("completed_icons");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();
        let mut screen = |app: &mut AppState| {
            terminal.draw(|f| render(f, app)).unwrap();
            buffer_text(&terminal)
        };
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);

        app.execute_command_line("/project Work");
        let work = app.selected_row().unwrap().id.clone();
        app.execute_command_line("/project Release");
        app.execute_command_line("/event Review");
        let review = app.selected_row().unwrap().id.clone();
        app.execute_command_line("/task Prepare");
        app.execute_command_line("/task Slides");
        app.execute_command_line("/done");

        // Prepare is still open, but its only subtask is complete.
        let partial = screen(&mut app);
        assert!(partial.contains("\u{f115}  Work"));
        assert!(partial.contains("\u{f115}  Release"));
        assert!(partial.contains("\u{f0e7}  Review"));
        assert_eq!(partial.matches("\u{f0130}  Prepare").count(), 1);
        assert!(partial.contains("\u{f1927}  Slides"));

        app.handle_key(key('h'));
        app.execute_command_line("/done");
        // All tasks inside Review are done, but Review itself is still unfinished ->
        // projects remain non-empty while Review shows the empty event icon.
        let tasks_done = screen(&mut app);
        assert!(tasks_done.contains("\u{f115}  Work"));
        assert!(tasks_done.contains("\u{f115}  Release"));
        assert_eq!(tasks_done.matches("\u{26a1}\u{fe0e}  Review").count(), 2);
        assert!(tasks_done.contains("\u{f1927}  Prepare"));

        // Mark the Review event itself done -> projects now show empty folder icon.
        app.rebuild_rows(Some(review.clone()));
        app.execute_command_line("/done");
        let complete = screen(&mut app);
        assert!(complete.contains("\u{f114}  Work"));
        assert!(complete.contains("\u{f114}  Release"));

        app.rebuild_rows(Some(work.clone()));
        app.handle_key(key('h'));
        assert!(screen(&mut app).contains("\u{f114}  Work"));
        app.handle_key(key('l'));

        // Reopen Review and fold/reopen it to access completed tasks.
        app.rebuild_rows(Some(review.clone()));
        app.execute_command_line("/done");
        app.handle_key(key('h'));
        assert!(!screen(&mut app).contains("\u{f1927}  Prepare"));
        app.handle_key(key('l'));
        app.handle_key(key('j'));
        app.execute_command_line("/done");
        let reopened = screen(&mut app);
        assert!(reopened.contains("\u{f115}  Work"));
        assert!(reopened.contains("\u{f115}  Release"));
        assert_eq!(reopened.matches("\u{f0e7}  Review").count(), 2);
        assert!(reopened.contains("\u{f0130}  Prepare"));

        app.rebuild_rows(Some(work));
        app.handle_key(key('h'));
        assert!(screen(&mut app).contains("\u{f07b}  Work"));

        // A project containing only an unfinished empty event is NOT empty until the event is done.
        app.execute_command_line("/project EmptyEventProj");
        app.execute_command_line("/event Solo");
        let solo_event = app.selected_row().unwrap().id.clone();
        assert!(screen(&mut app).contains("\u{f115}  EmptyEventProj"));
        app.rebuild_rows(Some(solo_event));
        app.execute_command_line("/done");
        assert!(screen(&mut app).contains("\u{f114}  EmptyEventProj"));
    }

    #[test]
    fn renders_section_summaries_for_overdue_and_today() {
        let tmp = TempDir::new("summaries");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(100, 24)).unwrap();

        // Empty store: no summary parentheses shown
        let mut empty_app = AppState::load_with_date(storage.clone(), today).unwrap();
        terminal.draw(|f| render(f, &mut empty_app)).unwrap();
        let empty_screen = buffer_text(&terminal);
        assert!(!empty_screen.contains("\u{f063b} :"));
        assert!(!empty_screen.contains("\u{f0820} :"));
        assert!(!empty_screen.contains("\u{f0692}"));

        // Add 1 event today, 2 tasks today, 1 overdue task, and 1 overdue event
        storage.create_event("Standup").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events").join("standup.md"),
                "---\nname: Standup\nstart: 2026-12-17 09:00\nend: 2026-12-17 09:30\n---\n",
            )
            .unwrap();
        storage.create_event("Missed Sync").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events").join("missed-sync.md"),
                "---\nname: Missed Sync\nstart: 2026-12-16 09:00\nend: 2026-12-16 10:00\n---\n",
            )
            .unwrap();
        storage.create_project("Work").unwrap();
        let owner = crate::model::TaskOwner::Project(vec!["work".to_string()]);
        for (name, due) in [
            ("Due A", "2026-12-17"),
            ("Due B", "2026-12-17 15:00"),
            ("Late Task", "2026-12-15"),
        ] {
            let crate::model::EntityRef::Task { path, .. } =
                storage.create_task(&owner, &[], name).unwrap()
            else {
                panic!("expected task");
            };
            storage
                .save_markdown(
                    &tmp.path
                        .join("projects")
                        .join("work")
                        .join("tasks")
                        .join(format!("{}.md", path[0])),
                    &format!("---\nname: {name}\ndue: {due}\n---\n"),
                )
                .unwrap();
        }

        let mut app = AppState::load_with_date(storage, today).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);
        assert!(screen.contains("\u{f0955}  Overdue (\u{f063b} : 1, \u{f0820} : 1)"));
        assert!(screen.contains("\u{f00f6}  Today (\u{f063b} : 2, \u{f0820} : 1)"));

        // Move selection off Today so its unselected icon and label colors are both Cyan + BOLD
        app.selected_index = 0;
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let today_y = (0..buf.area.height)
            .find(|&y| {
                let line: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                line.contains("Today")
            })
            .unwrap();
        let icon_x = (0..buf.area.width)
            .find(|&x| buf[(x, today_y)].symbol() == "\u{f00f6}")
            .unwrap();
        let label_x = (0..buf.area.width)
            .find(|&x| buf[(x, today_y)].symbol() == "T")
            .unwrap();
        assert_eq!(buf[(icon_x, today_y)].fg, Color::Cyan);
        assert_eq!(buf[(label_x, today_y)].fg, Color::Cyan);
        assert!(buf[(label_x, today_y)].modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn renders_missing_date_counts_and_inline_markers() {
        let tmp = TempDir::new("missing_dates");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();

        // Dated active items only: no missing-date counts or inline icons
        storage.create_event("Dated Event").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events").join("dated-event.md"),
                "---\nname: Dated Event\nstart: 2026-12-17 09:00\n---\n",
            )
            .unwrap();
        storage.create_project("Work").unwrap();
        let work_owner = crate::model::TaskOwner::Project(vec!["work".to_string()]);
        let crate::model::EntityRef::Task { path: dated_p, .. } =
            storage.create_task(&work_owner, &[], "Dated Task").unwrap()
        else {
            panic!("expected task");
        };
        storage
            .save_markdown(
                &tmp.path
                    .join("projects")
                    .join("work")
                    .join("tasks")
                    .join(format!("{}.md", dated_p[0])),
                "---\nname: Dated Task\ndue: 2026-12-18\n---\n",
            )
            .unwrap();

        let mut dated_app = AppState::load_with_date(storage.clone(), today).unwrap();
        dated_app
            .expanded
            .insert(crate::model::TreeNodeId::Section(crate::model::SectionKind::Events));
        dated_app
            .expanded
            .insert(crate::model::TreeNodeId::Section(crate::model::SectionKind::Projects));
        dated_app
            .expanded
            .insert(crate::model::TreeNodeId::Entity(crate::model::EntityRef::Project {
                path: vec!["work".to_string()],
            }));
        dated_app.rebuild_rows(None);
        terminal.draw(|f| render(f, &mut dated_app)).unwrap();
        assert!(!buffer_text(&terminal).contains('\u{f0692}'));
        assert!(!buffer_text(&terminal).contains('\u{f128}'));

        // Undone items missing dates:
        // - events: Undated Event (no start), Event Todo (under Dated Event, no due) => 2
        // - projects: Project Todo (no due), Project Sub (no due) => 2
        storage.create_event("Undated Event").unwrap();
        let dated_event_owner = crate::model::TaskOwner::Event {
            project_path: Vec::new(),
            slug: "dated-event".to_string(),
        };
        storage
            .create_task(&dated_event_owner, &[], "Event Todo")
            .unwrap();
        let crate::model::EntityRef::Task { path: pt_path, .. } =
            storage.create_task(&work_owner, &[], "Project Todo").unwrap()
        else {
            panic!("expected task");
        };
        storage
            .create_task(&work_owner, &pt_path, "Project Sub")
            .unwrap();

        // Done items and children under done parents must NOT be counted or marked
        storage.create_event("Done Event").unwrap();
        storage
            .set_markdown_done(&tmp.path.join("events").join("done-event.md"), true)
            .unwrap();
        let done_event_owner = crate::model::TaskOwner::Event {
            project_path: Vec::new(),
            slug: "done-event".to_string(),
        };
        storage
            .create_task(&done_event_owner, &[], "Child Of Done Event")
            .unwrap();

        let crate::model::EntityRef::Task { path: done_t, .. } =
            storage.create_task(&work_owner, &[], "Done Task").unwrap()
        else {
            panic!("expected task");
        };
        storage
            .set_markdown_done(
                &tmp.path
                    .join("projects")
                    .join("work")
                    .join("tasks")
                    .join(format!("{}.md", done_t[0])),
                true,
            )
            .unwrap();
        storage
            .create_task(&work_owner, &done_t, "Child Of Done Task")
            .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        for node in [
            crate::model::TreeNodeId::Section(crate::model::SectionKind::Events),
            crate::model::TreeNodeId::Section(crate::model::SectionKind::Projects),
            crate::model::TreeNodeId::Entity(crate::model::EntityRef::Event {
                project_path: Vec::new(),
                slug: "dated-event".to_string(),
            }),
            crate::model::TreeNodeId::Entity(crate::model::EntityRef::Event {
                project_path: Vec::new(),
                slug: "done-event".to_string(),
            }),
            crate::model::TreeNodeId::Entity(crate::model::EntityRef::Project {
                path: vec!["work".to_string()],
            }),
            crate::model::TreeNodeId::Entity(crate::model::EntityRef::Task {
                owner: work_owner.clone(),
                path: pt_path,
            }),
            crate::model::TreeNodeId::Entity(crate::model::EntityRef::Task {
                owner: work_owner,
                path: done_t,
            }),
        ] {
            app.expanded.insert(node);
        }
        app.rebuild_rows(None);
        terminal.clear().unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);

        // Header summaries
        assert!(screen.contains("\u{f0d7} events (\u{f0692} : 2)"));
        assert!(screen.contains("\u{f0d7} projects (\u{f0692} : 2)"));

        // Root-level undated events and symlinks show inline \u{f128} marker (not \u{f0692})
        assert!(screen.contains("\u{26a1}\u{fe0e}  Undated Event \u{f128}"));
        assert!(screen.contains("  \u{f0130}  Event Todo \u{f128}"));
        assert!(screen.contains("  \u{f063c}  Project Todo \u{f128}"));
        assert!(screen.contains("  \u{f0130}  Project Sub \u{f128}"));
        assert!(!screen.contains("Undated Event \u{f0692}"));
        assert!(!screen.contains("Project Todo \u{f0692}"));

        // Canonical nested copies inside their parent event/project do NOT show \u{f128}
        assert!(screen.contains("    \u{f0130}  Event Todo"));
        assert!(!screen.contains("    \u{f0130}  Event Todo \u{f128}"));
        assert!(screen.contains("    \u{f063c}  Project Todo"));
        assert!(!screen.contains("    \u{f063c}  Project Todo \u{f128}"));
        assert!(screen.contains("      \u{f0130}  Project Sub"));
        assert!(!screen.contains("      \u{f0130}  Project Sub \u{f128}"));

        // Dated and done items (and children under done parents) do not show marker
        assert!(!screen.contains("Dated Event \u{f128}"));
        assert!(!screen.contains("Dated Task \u{f128}"));
        assert!(!screen.contains("Done Event \u{f128}"));
        assert!(!screen.contains("Child Of Done Event \u{f128}"));
        assert!(!screen.contains("Done Task \u{f128}"));
        assert!(!screen.contains("Child Of Done Task \u{f128}"));

        // Red foreground (matching Overdue) on header summaries and root-level undated rows only
        let buf = terminal.backend().buffer();
        let find_fg = |row_needle: &str, sym: &str| -> Color {
            let y = (0..buf.area.height)
                .find(|&y| {
                    let line: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                    line.contains(row_needle)
                })
                .unwrap();
            let x = (0..buf.area.width)
                .find(|&x| buf[(x, y)].symbol() == sym)
                .unwrap();
            buf[(x, y)].fg
        };

        assert_eq!(find_fg("events (\u{f0692} : 2)", "\u{f0692}"), Color::Red);
        assert_eq!(find_fg("projects (\u{f0692} : 2)", "\u{f0692}"), Color::Red);

        assert_eq!(find_fg("Undated Event \u{f128}", "\u{26a1}\u{fe0e} "), Color::Red);
        assert_eq!(find_fg("Undated Event \u{f128}", "U"), Color::Red);
        assert_eq!(find_fg("Undated Event \u{f128}", "\u{f128}"), Color::Red);

        assert_eq!(find_fg("  \u{f063c}  Project Todo \u{f128}", "\u{f063c}"), Color::Red);
        assert_eq!(find_fg("  \u{f063c}  Project Todo \u{f128}", "P"), Color::Red);
        assert_eq!(find_fg("  \u{f063c}  Project Todo \u{f128}", "\u{f128}"), Color::Red);

        // Canonical nested copy stays non-red
        assert_ne!(find_fg("    \u{f063c}  Project Todo", "\u{f063c}"), Color::Red);
        assert_ne!(find_fg("    \u{f063c}  Project Todo", "P"), Color::Red);
        assert_ne!(find_fg("Dated Event", "D"), Color::Red);
        assert_ne!(find_fg("Dated Task", "\u{f0130}"), Color::Red);
        assert_ne!(find_fg("Dated Task", "D"), Color::Red);
    }

    #[test]
    fn renders_hybrid_relative_line_numbers_in_hierarchy() {
        let tmp = TempDir::new("rel_nums");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(storage, today).unwrap();
        // Collapsed startup has 5 rows: Overdue (0), Ongoing (1), Today (2, selected), events (3), projects (4)
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);
        assert!(screen.contains("  2 \u{f0955}  Overdue"));
        assert!(screen.contains("  1 \u{f46a}  Ongoing"));
        assert!(screen.contains("3   \u{f00f6}  Today"));
        assert!(screen.contains("  1 \u{f0da} events"));
        assert!(screen.contains("  2 \u{f0da} projects"));

        // Unselected gutter number is right-aligned in DarkGray; selected is left-aligned in Yellow + BOLD
        let buf = terminal.backend().buffer();
        let find_y = |needle: &str| {
            (1..buf.area.height)
                .find(|&y| {
                    let line: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                    line.contains(needle)
                })
                .unwrap()
        };
        let overdue_y = find_y("Overdue");
        assert_eq!(buf[(3, overdue_y)].symbol(), "2");
        assert_eq!(buf[(3, overdue_y)].fg, Color::DarkGray);

        let today_y = find_y("Today");
        assert_eq!(buf[(1, today_y)].symbol(), "3");
        assert_eq!(buf[(1, today_y)].fg, Color::Yellow);
        assert!(buf[(1, today_y)].modifier.contains(Modifier::BOLD));

        // Selection background starts after the line number gutter (x = 1..=4 stay unhighlighted)
        for x in 1..=4 {
            assert_ne!(buf[(x, today_y)].bg, Color::DarkGray);
        }
        assert_eq!(buf[(5, today_y)].bg, Color::DarkGray);
        assert_eq!(buf[(7, today_y)].bg, Color::DarkGray);

        // Moving selection down with 2j selects projects (row 5, index 4)
        app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let moved = buffer_text(&terminal);
        assert!(moved.contains("  4 \u{f0955}  Overdue"));
        assert!(moved.contains("  3 \u{f46a}  Ongoing"));
        assert!(moved.contains("  2 \u{f00f6}  Today"));
        assert!(moved.contains("  1 \u{f0da} events"));
        assert!(moved.contains("5   \u{f0da} projects"));

        // Empty unselected Today uses Color::White for both icon and label (matching Overdue/Ongoing)
        let mbuf = terminal.backend().buffer();
        let empty_today_y = (0..mbuf.area.height)
            .find(|&y| {
                let line: String = (0..mbuf.area.width).map(|x| mbuf[(x, y)].symbol()).collect();
                line.contains("Today")
            })
            .unwrap();
        let icon_x = (0..mbuf.area.width)
            .find(|&x| mbuf[(x, empty_today_y)].symbol() == "\u{f00f6}")
            .unwrap();
        let label_x = (0..mbuf.area.width)
            .find(|&x| mbuf[(x, empty_today_y)].symbol() == "T")
            .unwrap();
        assert_eq!(mbuf[(icon_x, empty_today_y)].fg, Color::White);
        assert_eq!(mbuf[(label_x, empty_today_y)].fg, Color::White);
    }

    #[test]
    fn collapse_and_reexpand_leaves_no_stray_gutter_numbers() {
        let tmp = TempDir::new("collapse_reexpand_gutter");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        for i in 1..=8 {
            storage.create_event(&format!("Event {i}")).unwrap();
        }
        let mut app = AppState::load_with_date(storage, today).unwrap();
        app.rebuild_rows(Some(crate::model::TreeNodeId::Section(
            crate::model::SectionKind::Events,
        )));
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();

        // Expand events (l), collapse (h), re-expand (l)
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();

        // When collapsed, rows below "projects" (y=7..16) must contain no stray digits in gutter
        let cbuf = terminal.backend().buffer();
        let proj_y = (1..cbuf.area.height)
            .find(|&y| {
                let line: String = (0..30).map(|x| cbuf[(x, y)].symbol()).collect();
                line.contains("projects")
            })
            .unwrap();
        for y in (proj_y + 1)..15 {
            let gutter: String = (1..5).map(|x| cbuf[(x, y)].symbol()).collect();
            assert!(
                gutter.trim().is_empty(),
                "unexpected gutter text at y={y}: {gutter:?}"
            );
        }

        // Re-expand and confirm gutter numbers strictly match visible rows
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let ebuf = terminal.backend().buffer();
        let ev_y = (1..ebuf.area.height)
            .find(|&y| {
                let line: String = (0..30).map(|x| ebuf[(x, y)].symbol()).collect();
                line.contains("events")
            })
            .unwrap();
        let ev_gutter: String = (1..5).map(|x| ebuf[(x, ev_y)].symbol()).collect();
        assert_eq!(ev_gutter.trim(), "4");
        for offset in 1..=8u16 {
            let y = ev_y + offset;
            let gutter: String = (1..5).map(|x| ebuf[(x, y)].symbol()).collect();
            assert_eq!(gutter.trim(), offset.to_string());
        }
    }

    #[test]
    fn renders_fuzzy_search_popup_and_right_panel_search_highlights() {
        let tmp = TempDir::new("fuzzy_and_search_ui");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        storage.create_project("Book").unwrap();
        let owner = crate::model::TaskOwner::Project(vec!["book".to_string()]);
        storage.create_task(&owner, &[], "Chap 01").unwrap();
        storage.create_task(&owner, &[], "Chap 02").unwrap();
        storage
            .set_markdown_done(
                &tmp.path
                    .join("projects")
                    .join("book")
                    .join("tasks")
                    .join("chap-02.md"),
                true,
            )
            .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));

        // Empty query dims the background, shows Fuzzy Search in the bottom box, and hides Results popup
        let mut terminal = Terminal::new(TestBackend::new(90, 20)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let empty_screen = buffer_text(&terminal);
        assert!(empty_screen.contains("FUZZY"));
        assert!(empty_screen.contains("[Local]"));
        assert!(empty_screen.contains("Tab/S-Tab: move | Enter: jump | Esc: cancel"));
        assert!(!empty_screen.contains("Results ("));
        assert!(!empty_screen.contains("No matching items"));
        assert!(!empty_screen.contains("Chap 01"));
        assert!(terminal.backend().buffer()[(0, 0)].modifier.contains(Modifier::DIM));
        assert_eq!(terminal.backend().buffer()[(0, 0)].fg, Color::DarkGray);
        // Bottom command box (y = 17..20) stays bright (not dimmed)
        assert!(!terminal.backend().buffer()[(0, 17)].modifier.contains(Modifier::DIM));

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);
        assert!(screen.contains("Results (1/2)"));
        assert!(screen.contains("Chap 01"));
        assert!(screen.contains("projects > Book"));
        // Popup bottom border sits directly above the command box (y = 16, command box top = 17)
        let buf = terminal.backend().buffer();
        let popup_bottom_y = (0..17)
            .rev()
            .find(|&y| buf[(0, y)].symbol() == "└")
            .unwrap();
        assert_eq!(popup_bottom_y, 16);
        assert!(!buf[(0, popup_bottom_y)].modifier.contains(Modifier::DIM));

        // Selected active item uses Cyan name + Gray breadcrumb on DarkGray background
        let chap1_y = (0..16)
            .find(|&y| {
                let line: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                line.contains("Chap 01")
            })
            .unwrap();
        let name_x = (0..buf.area.width)
            .find(|&x| buf[(x, chap1_y)].symbol() == "C")
            .unwrap();
        let crumb_x = name_x + "Chap 01  ".len() as u16;
        assert_eq!(buf[(name_x, chap1_y)].fg, Color::Cyan);
        assert_eq!(buf[(name_x, chap1_y)].bg, Color::DarkGray);
        assert!(buf[(name_x, chap1_y)].modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(crumb_x, chap1_y)].fg, Color::Gray);
        assert_eq!(buf[(crumb_x, chap1_y)].bg, Color::DarkGray);

        // Moving selection to done item keeps both name (crossed-out Cyan) and breadcrumb (Gray) readable
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let buf2 = terminal.backend().buffer();
        let chap2_y = (0..16)
            .find(|&y| {
                let line: String = (0..buf2.area.width).map(|x| buf2[(x, y)].symbol()).collect();
                line.contains("Chap 02")
            })
            .unwrap();
        let c2_name_x = (0..buf2.area.width)
            .find(|&x| buf2[(x, chap2_y)].symbol() == "C")
            .unwrap();
        let c2_crumb_x = c2_name_x + "Chap 02  ".len() as u16;
        assert_eq!(buf2[(c2_name_x, chap2_y)].fg, Color::Cyan);
        assert_eq!(buf2[(c2_name_x, chap2_y)].bg, Color::DarkGray);
        assert!(buf2[(c2_name_x, chap2_y)].modifier.contains(Modifier::CROSSED_OUT));
        assert_eq!(buf2[(c2_crumb_x, chap2_y)].fg, Color::Gray);
        assert_eq!(buf2[(c2_crumb_x, chap2_y)].bg, Color::DarkGray);

        // Shift+Tab moves back to Chap 01; Enter jumps to Chap 01 and keeps Normal mode
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.mode, AppMode::Normal);
        assert_eq!(app.selected_row().unwrap().name, "Chap 01");
    }

    #[test]
    fn renders_project_destination_popup_and_inline_hint() {
        let tmp = TempDir::new("proj_dest_ui");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(storage, today).unwrap();
        app.execute_command_line("/project abcdel");
        app.execute_command_line("/project abcdel/sub");

        // Typing `/project ab` shows single-level match `abcdel/` and inline `cdel/` suffix
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        for ch in "project ab".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let mut terminal = Terminal::new(TestBackend::new(90, 20)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let fbuf = terminal.backend().buffer();
        let popup_top = (0..17)
            .find(|&y| {
                let line: String = (0..30).map(|x| fbuf[(x, y)].symbol()).collect();
                line.contains("Destination")
            })
            .unwrap();
        let popup_body: String = (popup_top + 1..16)
            .map(|y| (0..30).map(|x| fbuf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(popup_body.contains(" abcdel/ "));
        assert!(!popup_body.contains("sub"));
        assert!(!popup_body.contains("projects"));

        // Verify inline completion suffix `cdel/` is rendered in DarkGray
        let cmd_row = 18;
        let cmd_line: String = (0..40).map(|x| fbuf[(x, cmd_row)].symbol()).collect();
        assert!(cmd_line.contains("/project abcdel/"));
        let typed_end_byte = cmd_line.find("/project ab").unwrap() + "/project ab".len();
        let typed_end_x = cmd_line[..typed_end_byte].chars().count() as u16;
        assert_eq!(fbuf[(typed_end_x, cmd_row)].symbol(), "c");
        assert_eq!(fbuf[(typed_end_x, cmd_row)].fg, Color::DarkGray);

        // Enter fills `/project abcdel/` and shows only direct child `sub/`
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.command_input, "/project abcdel/");
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let fbuf = terminal.backend().buffer();
        let popup_top = (0..17)
            .find(|&y| {
                let line: String = (0..30).map(|x| fbuf[(x, y)].symbol()).collect();
                line.contains("Destination")
            })
            .unwrap();
        let popup_body: String = (popup_top + 1..16)
            .map(|y| (0..30).map(|x| fbuf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(popup_body.contains(" sub/ "));
        assert!(!popup_body.contains("abcdel/"));

        // Typing a non-matching child hides both Destination and Commands popups
        for ch in "zzz".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);
        assert!(!screen.contains("Destination"));
        assert!(!screen.contains("Commands"));
    }

    #[test]
    fn renders_task_destination_popup_and_inline_hint() {
        use crate::model::TreeNodeId;

        let tmp = TempDir::new("task_dest_ui");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(storage, today).unwrap();
        app.execute_command_line("/project work");
        app.execute_command_line("/project work/backend");
        app.execute_command_line("/task api");
        app.execute_command_line("/event launch");
        // Select the `events` section header to verify `/task` suggests top-level projects & events regardless of selection
        app.rebuild_rows(Some(TreeNodeId::Section(crate::model::SectionKind::Events)));

        // Typing `/task wo` shows top-level match `work/` and inline `rk/` suffix
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        for ch in "task wo".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let mut terminal = Terminal::new(TestBackend::new(90, 20)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let fbuf = terminal.backend().buffer();
        let popup_top = (0..17)
            .find(|&y| {
                let line: String = (0..30).map(|x| fbuf[(x, y)].symbol()).collect();
                line.contains("Destination")
            })
            .unwrap();
        let popup_body: String = (popup_top + 1..16)
            .map(|y| (0..30).map(|x| fbuf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(popup_body.contains(" work/ "));
        assert!(!popup_body.contains("backend"));
        assert!(!popup_body.contains("launch"));

        let cmd_row = 18;
        let cmd_line: String = (0..40).map(|x| fbuf[(x, cmd_row)].symbol()).collect();
        assert!(cmd_line.contains("/task work/"));
        let typed_end_byte = cmd_line.find("/task wo").unwrap() + "/task wo".len();
        let typed_end_x = cmd_line[..typed_end_byte].chars().count() as u16;
        assert_eq!(fbuf[(typed_end_x, cmd_row)].symbol(), "r");
        assert_eq!(fbuf[(typed_end_x, cmd_row)].fg, Color::DarkGray);

        // Enter fills `/task work/` and shows only direct child `backend/`
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.command_input, "/task work/");
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let fbuf = terminal.backend().buffer();
        let popup_top = (0..17)
            .find(|&y| {
                let line: String = (0..30).map(|x| fbuf[(x, y)].symbol()).collect();
                line.contains("Destination")
            })
            .unwrap();
        let popup_body: String = (popup_top + 1..16)
            .map(|y| (0..30).map(|x| fbuf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(popup_body.contains(" backend/ "));
        assert!(!popup_body.contains("api"));
    }

    #[test]
    fn renders_ongoing_countdowns_and_single_status_icons_outside_sections() {
        let tmp = TempDir::new("ongoing_ui_icons");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        storage.create_event("Live Conf").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events").join("live-conf.md"),
                "---\nname: Live Conf\nstart: 2026-12-17 09:00\nend: 2026-12-17 18:00\n---\n",
            )
            .unwrap();
        storage.create_event("Past Event").unwrap();
        storage
            .save_markdown(
                &tmp.path.join("events").join("past-event.md"),
                "---\nname: Past Event\nstart: 2026-12-15 09:00\nend: 2026-12-15 10:00\n---\n",
            )
            .unwrap();
        storage.create_project("Work").unwrap();
        let owner = crate::model::TaskOwner::Project(vec!["work".to_string()]);
        storage.create_task(&owner, &[], "Build API").unwrap();
        storage
            .set_markdown_ongoing(
                &tmp.path
                    .join("projects")
                    .join("work")
                    .join("tasks")
                    .join("build-api.md"),
                true,
            )
            .unwrap();
        storage
            .create_task_with_due(&owner, &[], "Late Task", Some("2026-12-15"))
            .unwrap();
        storage
            .create_task_with_due(&owner, &[], "Late WIP", Some("2026-12-15"))
            .unwrap();
        storage
            .set_markdown_ongoing(
                &tmp.path
                    .join("projects")
                    .join("work")
                    .join("tasks")
                    .join("late-wip.md"),
                true,
            )
            .unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        app.set_now(today.and_hms_opt(12, 0, 0).unwrap());
        app.expanded
            .insert(crate::model::TreeNodeId::Section(crate::model::SectionKind::Overdue));
        app.expanded
            .insert(crate::model::TreeNodeId::Section(crate::model::SectionKind::Ongoing));
        app.expanded
            .insert(crate::model::TreeNodeId::Section(crate::model::SectionKind::Events));
        app.expanded
            .insert(crate::model::TreeNodeId::Section(crate::model::SectionKind::Projects));
        app.expanded
            .insert(crate::model::TreeNodeId::Entity(crate::model::EntityRef::Project {
                path: vec!["work".to_string()],
            }));
        app.rebuild_rows(None);

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);

        // Header counts both tasks (2: Build API + Late WIP) and event (1: Live Conf)
        assert!(screen.contains("\u{f46a}  Ongoing (\u{f063b} : 2, \u{f0820} : 1)"));

        // Ongoing uses the event end or task due time, with the usual entity icons.
        assert!(screen.contains(" --:--:--  \u{f0130}  Build API"));
        assert!(screen.contains(" 06:00:00  \u{26a1}\u{fe0e}  Live Conf"));
        assert!(screen.contains("-36:00:01  \u{f0130}  Late WIP"));
        assert_eq!(screen.matches("06:00:00").count(), 1);
        assert_eq!(screen.matches("--:--:--").count(), 1);
        assert_eq!(screen.matches("-36:00:01").count(), 1);

        // Inside Overdue: default icon only for Late Task (no prepended \u{f0955})
        assert!(screen.contains("  \u{f0130}  Late Task"));

        // Outside Ongoing (canonical & missing-date symlink): replace leading icon with blue \u{eba5}
        assert!(screen.contains("  \u{eba5}  Live Conf"));
        assert!(!screen.contains("  \u{26a1}\u{fe0e}  Live Conf \u{eba5}"));
        assert!(screen.contains("    \u{eba5}  Build API"));
        assert!(screen.contains("  \u{eba5}  Build API \u{f128}"));

        // The overdue icon occupies the same slot as the default task icon.
        assert!(screen.contains("    \u{f0955}  Late Task"));
        assert!(!screen.contains("\u{f0955}  \u{f0130}"));
        // Overdue event stays unchanged (no prepended \u{f0955})
        assert!(screen.contains("  \u{26a1}\u{fe0e}  Past Event"));
        assert!(!screen.contains("\u{f0955}  \u{26a1}\u{fe0e}  Past Event"));
        // Overdue task that is also ongoing shows ongoing icon only (not overdue icon)
        assert!(screen.contains("    \u{eba5}  Late WIP"));
        assert!(!screen.contains("\u{f0955}  Late WIP"));

        // Verify colors on unselected canonical & symlink rows
        let buf = terminal.backend().buffer();
        let find_fg = |row_needle: &str, sym: &str| -> Color {
            let y = (0..buf.area.height)
                .find(|&y| {
                    let line: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                    line.contains(row_needle)
                })
                .unwrap();
            let x = (0..buf.area.width)
                .find(|&x| buf[(x, y)].symbol() == sym)
                .unwrap();
            buf[(x, y)].fg
        };
        assert_eq!(find_fg("    \u{eba5}  Build API", "\u{eba5}"), Color::Blue);
        assert_eq!(find_fg("  \u{eba5}  Live Conf", "\u{eba5}"), Color::Blue);
        assert_eq!(find_fg("  \u{eba5}  Build API \u{f128}", "\u{eba5}"), Color::Blue);
        assert_eq!(find_fg("  \u{eba5}  Build API \u{f128}", "B"), Color::Red);
        assert_eq!(
            find_fg("  \u{eba5}  Build API \u{f128}", "\u{f128}"),
            Color::Red
        );
        assert_eq!(find_fg("    \u{f0955}  Late Task", "\u{f0955}"), Color::Red);
        assert_eq!(find_fg("-36:00:01", "-"), Color::Red);
        assert_eq!(find_fg("--:--:--", "-"), Color::DarkGray);
        assert_eq!(find_fg("06:00:00", ":"), Color::Blue);

        // The placeholder must stay visible against the selected row's dark background.
        let previous = app.selected_index;
        app.selected_index = app
            .rows
            .iter()
            .position(|row| {
                matches!(row.id, crate::model::TreeNodeId::InOngoing(_)) && row.name == "Build API"
            })
            .unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let marker = buf
            .content
            .iter()
            .find(|cell| cell.symbol() == "-" && cell.bg == Color::DarkGray)
            .unwrap();
        assert_ne!(marker.fg, marker.bg);
        app.selected_index = previous;

        // Completing the last child restores the same icons as having no children.
        app.execute_command_line("/task Live Conf/Send Agenda");
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let active = buffer_text(&terminal);
        assert!(active.contains("\u{f0e7}  Live Conf"));
        assert!(active.contains("\u{f28d}  Live Conf"));
        app.execute_command_line("/done");
        app.execute_command_line("/task Work/Build API/Write Tests");
        app.execute_command_line("/done");
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let completed = buffer_text(&terminal);
        assert!(completed.contains("\u{f1927}  Send Agenda"));
        assert!(completed.contains("\u{f1927}  Write Tests"));
        assert!(completed.contains("\u{26a1}\u{fe0e}  Live Conf"));
        assert!(completed.contains("\u{eba5}  Live Conf"));
        assert!(completed.contains("\u{f0130}  Build API"));
        assert_eq!(completed.matches("\u{eba5}  Build API").count(), 2);
    }

    #[test]
    fn ongoing_countdown_ticks_through_zero_and_keeps_the_name_visible() {
        use crate::model::{SectionKind, TaskOwner, TreeNodeId};

        let tmp = TempDir::new("countdown");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let at = |second| today.and_hms_opt(14, 30, second).unwrap();
        storage.create_project("Work").unwrap();
        let owner = TaskOwner::Project(vec!["work".into()]);
        let task = storage
            .create_task_with_due(&owner, &[], "Ship", Some("14:30:02"))
            .unwrap();
        storage
            .set_markdown_ongoing(&tmp.path.join("projects/work/tasks/ship.md"), true)
            .unwrap();
        let mut app = AppState::load_with_datetime(storage, at(0)).unwrap();
        app.expanded
            .insert(TreeNodeId::Section(SectionKind::Ongoing));
        app.rebuild_rows(Some(TreeNodeId::InOngoing(task)));
        let mut terminal = Terminal::new(TestBackend::new(60, 20)).unwrap();
        for (second, clock) in [
            (0, " 00:00:02"),
            (1, " 00:00:01"),
            (2, " 00:00:00"),
            (3, "-00:00:01"),
        ] {
            app.set_now(at(second));
            terminal.draw(|f| render(f, &mut app)).unwrap();
            let screen = buffer_text(&terminal);
            assert!(
                screen.contains(&format!("{clock}  \u{f0130}  Ship")),
                "{screen}"
            );
            assert_eq!(app.selected_row().unwrap().name, "Ship");
        }

        let mut narrow = Terminal::new(TestBackend::new(22, 20)).unwrap();
        narrow.draw(|f| render(f, &mut app)).unwrap();
        assert!(buffer_text(&narrow).contains("\u{f0130}  Ship"));

        app.execute_command_line("/ongoing");
        terminal.draw(|f| render(f, &mut app)).unwrap();
        assert!(!buffer_text(&terminal).contains("00:00:01"));
    }

    #[test]
    fn renders_vt_screen_cells_colors_and_inverse() {
        let mut parser = vt100::Parser::new(
            std::num::NonZeroU16::new(3).unwrap(),
            std::num::NonZeroU16::new(12).unwrap(),
            0,
        );
        parser.process(b"\x1b[32;1mHi\x1b[0m \x1b[7mVim\x1b[0m");
        let area = ratatui::layout::Rect::new(0, 0, 12, 3);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        markdown::render_vt_screen(&mut buf, area, parser.screen());

        assert_eq!(buf[(0, 0)].symbol(), "H");
        assert_eq!(buf[(0, 0)].fg, Color::Indexed(2));
        assert!(buf[(0, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(3, 0)].symbol(), "V");
        assert_eq!(buf[(3, 0)].fg, Color::Black);
        assert_eq!(buf[(3, 0)].bg, Color::White);
    }

    #[test]
    fn wraps_long_entity_names_in_narrow_hierarchy_with_synced_gutter() {
        let tmp = TempDir::new("wrap_hierarchy");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();

        storage.create_project("Work").unwrap();
        let owner = crate::model::TaskOwner::Project(vec!["work".to_string()]);
        let long_name = "Implement Distributed Telemetry Pipeline End To End";
        storage.create_task(&owner, &[], long_name).unwrap();

        let mut app = AppState::load_with_date(storage, today).unwrap();
        app.expanded
            .insert(crate::model::TreeNodeId::Section(crate::model::SectionKind::Projects));
        app.rebuild_rows(Some(crate::model::TreeNodeId::InMissingDate(
            crate::model::EntityRef::Task {
                owner,
                path: vec!["implement-distributed-telemetry-pipeline-end-to-end".to_string()],
            },
        )));
        app.panel_mode = PanelMode::Details;

        // 80 cols total -> 40% left pane = 32 cols (~26 cols for tree text)
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);

        // Full text and trailing missing-date marker remain visible across wrapped lines
        assert!(screen.contains("Implement"));
        assert!(screen.contains("Distributed"));
        assert!(screen.contains("Telemetry"));
        assert!(screen.contains("Pipeline"));
        assert!(screen.contains("End To End"));
        assert!(screen.contains("\u{f128}"));

        // Next row ("Work") still has its aligned relative line number ("1") in the gutter
        let buf = terminal.backend().buffer();
        let work_y = (1..buf.area.height)
            .find(|&y| {
                let line: String = (0..32).map(|x| buf[(x, y)].symbol()).collect();
                line.contains("Work")
            })
            .unwrap();
        let gutter_slice: String = (1..5).map(|x| buf[(x, work_y)].symbol()).collect();
        assert_eq!(gutter_slice.trim(), "1");
    }

    #[test]
    fn shortens_and_renders_top_breadcrumb_bar() {
        let full = "events > reports-submission > draft-v2";
        // Fits in full
        assert_eq!(
            shorten_breadcrumb_segments(full, 50).join(" > "),
            "events > reports-submission > draft-v2"
        );
        // Abbreviates long ancestor while preserving shorter ancestor and full leaf
        assert_eq!(
            shorten_breadcrumb_segments(full, 30).join(" > "),
            "events > reports-s… > draft-v2"
        );
        // Abbreviates both ancestors progressively when tighter
        assert_eq!(
            shorten_breadcrumb_segments(full, 25).join(" > "),
            "even… > repo… > draft-v2"
        );
        // Collapses middle ancestors when ancestors can't fit with ellipsis
        let deep = "Ongoing > projects > Backend Services > API Gateway > Auth Token";
        let collapsed = shorten_breadcrumb_segments(deep, 26).join(" > ");
        assert!(collapsed.starts_with("Ongoing > … > Auth Token"));
        assert!(display_width(&collapsed) <= 26);
        // Falls back to `… > <leaf>` and then leaf truncation on very narrow widths
        assert_eq!(
            shorten_breadcrumb_segments(full, 12).join(" > "),
            "… > draft-v2"
        );
        assert_eq!(
            shorten_breadcrumb_segments(full, 5).join(" > "),
            "draf…"
        );

        // Renders on top row (y=0) excluding the selected entity; keeps section name for root headers
        let tmp = TempDir::new("top_breadcrumb_bar");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        storage.create_event("reports-submission").unwrap();
        let ev_owner = crate::model::TaskOwner::Event {
            project_path: Vec::new(),
            slug: "reports-submission".to_string(),
        };
        storage.create_task(&ev_owner, &[], "draft-v2").unwrap();
        let mut app = AppState::load_with_date(storage, today).unwrap();
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).unwrap();

        // Root section header keeps its section name
        app.rebuild_rows(Some(crate::model::TreeNodeId::Section(
            crate::model::SectionKind::Todays,
        )));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let section_row: String = (0..60).map(|x| buf[(x, 0)].symbol()).collect();
        assert!(section_row.contains("Today"));

        // Selecting an event shows only `events` (excludes `reports-submission`)
        app.expanded
            .insert(crate::model::TreeNodeId::Section(crate::model::SectionKind::Events));
        app.rebuild_rows(Some(crate::model::TreeNodeId::Entity(
            crate::model::EntityRef::Event {
                project_path: Vec::new(),
                slug: "reports-submission".to_string(),
            },
        )));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let top_row: String = (0..60).map(|x| buf[(x, 0)].symbol()).collect();
        let bottom_row: String = (0..60).map(|x| buf[(x, 9)].symbol()).collect();
        assert!(top_row.contains("events"));
        assert!(!top_row.contains("reports-submission"));
        assert!(top_row.contains("NORMAL"));
        assert!(top_row.contains("[Local]"));
        assert!(!bottom_row.contains("reports-submission"));
        assert!(!bottom_row.contains("NORMAL"));

        // Selecting a nested task shows `events > reports-submission` (excludes `draft-v2`)
        // Ancestor `events` is DarkGray; immediate parent `reports-submission` is White
        app.expanded.insert(crate::model::TreeNodeId::Entity(
            crate::model::EntityRef::Event {
                project_path: Vec::new(),
                slug: "reports-submission".to_string(),
            },
        ));
        app.rebuild_rows(Some(crate::model::TreeNodeId::Entity(
            crate::model::EntityRef::Task {
                owner: ev_owner,
                path: vec!["draft-v2".to_string()],
            },
        )));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let nested_row: String = (0..60).map(|x| buf[(x, 0)].symbol()).collect();
        assert!(nested_row.contains("events > reports-submission"));
        assert!(!nested_row.contains("draft-v2"));
        assert!(nested_row.starts_with(" NORMAL  [Local]  events > reports-submission"));
        let anc_x = nested_row.find("events").unwrap() as u16;
        assert_eq!(buf[(anc_x, 0)].fg, Color::DarkGray);
        let parent_x = anc_x + "events > ".len() as u16;
        assert_eq!(buf[(parent_x, 0)].fg, Color::White);
    }

    #[test]
    fn preserves_text_after_lightning_in_split_view() {
        let tmp = TempDir::new("lightning_in_split_view");
        let storage = Storage::new(tmp.path.clone());
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        storage.create_event("Volt \u{26a1}\u{fe0e}Demo").unwrap();
        let mut app = AppState::load_with_date(storage, today).unwrap();
        app.expanded.insert(crate::model::TreeNodeId::Section(
            crate::model::SectionKind::Events,
        ));
        app.rebuild_rows(Some(crate::model::TreeNodeId::Entity(
            crate::model::EntityRef::Event {
                project_path: Vec::new(),
                slug: "volt-demo".to_string(),
            },
        )));
        app.panel_mode = PanelMode::Details;

        let mut terminal = Terminal::new(TestBackend::new(80, 16)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);
        assert!(screen.contains("\u{26a1}\u{fe0e}  Volt \u{26a1}\u{fe0e}Demo"));
        assert!(!screen.contains("READ-ONLY"));
        let right_body: String = screen
            .lines()
            .skip(2)
            .map(|l| l.chars().skip(32).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(right_body.contains("Volt \u{26a1}\u{fe0e}Demo"));
        assert_eq!(split_panel_x(80, PanelMode::Hidden), None);
        assert_eq!(split_panel_x(80, PanelMode::Details), Some(32));
        assert_eq!(split_panel_x(80, PanelMode::EmbeddedEditor), Some(32));
    }

    #[test]
    fn project_event_marks_only_the_missing_date_shortcut() {
        let tmp = TempDir::new("nested_event");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();
        app.execute_command_line("/project Work");
        app.execute_command_line("/event Review");
        let mut terminal = Terminal::new(TestBackend::new(90, 16)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);
        assert_eq!(screen.matches("Review \u{f128}").count(), 1);
    }

    #[test]
    fn enter_cancels_project_deletion_by_default() {
        let tmp = TempDir::new("default_delete");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();
        app.execute_command_line("/project Sample");
        app.execute_command_line("/task Example");
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE));
        app.execute_command_line("/del");
        let mut terminal = Terminal::new(TestBackend::new(90, 16)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        assert!(buffer_text(&terminal).contains("Delete \"Sample\"? [y/N]"));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(tmp.path.join("projects/sample/tasks/example.md").exists());
    }

    #[test]
    fn details_scroll_reaches_last_word_wrapped_line() {
        let tmp = TempDir::new("wrap");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();
        app.execute_command_line("/project Work");
        let body = format!(
            "---\nname: Work\n---\n\n{}\nLASTLINE",
            "abcdefghijklm ".repeat(40)
        );
        fs::write(tmp.path.join("projects/work/_project.md"), body).unwrap();
        app.execute_command_line("/details");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::NONE));
        let mut terminal = Terminal::new(TestBackend::new(44, 16)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);
        assert!(screen.contains("LASTLINE"));
    }

    #[test]
    fn renders_hierarchy_visual_mode_badge_border_and_range_highlight() {
        let tmp = TempDir::new("visual_ui");
        let today = NaiveDate::from_ymd_opt(2026, 12, 17).unwrap();
        let mut app = AppState::load_with_date(Storage::new(tmp.path.clone()), today).unwrap();
        app.execute_command_line("/project Alpha");
        app.execute_command_line("/project /Beta");
        let alpha_idx = app.rows.iter().position(|r| r.name == "Alpha").unwrap();
        app.selected_index = alpha_idx;

        // Enter Visual mode and extend down to Beta
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));

        let mut terminal = Terminal::new(TestBackend::new(90, 16)).unwrap();
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let screen = buffer_text(&terminal);
        assert!(screen.contains(" VISUAL "));
        assert!(screen.contains("y: copy"));
        assert!(screen.contains("d: delete"));
        assert!(screen.contains("p: paste"));

        let buf = terminal.backend().buffer();
        // Hierarchy border uses Magenta in Visual mode
        assert_eq!(buf[(0, 1)].fg, Color::Magenta);
        let find_y = |needle: &str| {
            (1..buf.area.height)
                .find(|&y| {
                    let line: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                    line.contains(needle)
                })
                .unwrap()
        };
        let alpha_y = find_y("Alpha");
        let beta_y = find_y("Beta");
        // Non-cursor row in range (Alpha) uses DarkGray bg; cursor row (Beta) uses Magenta bg
        assert_eq!(buf[(7, alpha_y)].bg, Color::DarkGray);
        assert_eq!(buf[(7, beta_y)].bg, Color::Magenta);

        // Copying a task and pasting onto a task shows the Paste Task prompt
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.execute_command_line("/task Build");
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE));
        terminal.draw(|f| render(f, &mut app)).unwrap();
        let paste_screen = buffer_text(&terminal);
        assert!(paste_screen.contains(" PASTE "));
        assert!(paste_screen.contains("Paste Task"));
        assert!(paste_screen.contains("[s] same-level  [n] nested"));
    }
}
