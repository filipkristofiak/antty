//! Key handling: the per-mode key dispatch and Normal-mode vim grammar (counts, `z`/`g`/`Z` prefixes, the plain-vs-Ctrl modifier guard).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::Position;

use crate::App;
use crate::ui::help::HelpTab;
use crate::ui::{self, Mode};
use antty::cmdline::{self, CmdKind, CmdLine};
use antty::timeline;
use antty::tree::Row;

#[cfg(test)]
#[path = "git_actions/command_tests.rs"]
mod git_actions_command_tests;
#[cfg(test)]
#[path = "git_actions/key_tests.rs"]
mod git_actions_key_tests;

/// Largest accepted Normal-mode count; further digits are ignored.
const MAX_COUNT: usize = 9999;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WheelPane {
    Rows,
    DetailText,
    Diff,
    Help,
    OverlayArrows,
    Content,
}

/// Index of the nth section header strictly after/before selection, or the end of the list.
fn section_target(rows: &[Row], selected: usize, forward: bool, n: usize) -> usize {
    if rows.is_empty() {
        return 0;
    }
    let nth = n.max(1) - 1;
    let sections = if forward {
        rows.iter()
            .enumerate()
            .skip(selected.saturating_add(1))
            .filter(|(_, row)| matches!(row, Row::Section(_)))
            .map(|(i, _)| i)
            .nth(nth)
    } else {
        rows[..selected.min(rows.len())]
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, row)| matches!(row, Row::Section(_)))
            .map(|(i, _)| i)
            .nth(nth)
    };
    sections.unwrap_or(if forward { rows.len() - 1 } else { 0 })
}

impl App {
    pub(super) fn wheel_action(&self, event: MouseEvent) -> Option<(WheelPane, i64)> {
        let delta: i64 = match event.kind {
            MouseEventKind::ScrollUp => -3,
            MouseEventKind::ScrollDown => 3,
            _ => return None,
        };
        let point = Position::new(event.column, event.row);
        let layout = &self.layout;
        if self.ui.mode == Mode::Help && layout.help_area.contains(point) {
            return Some((WheelPane::Help, delta));
        }
        if self.ui.mode == Mode::GitActions {
            return self.ui.cmdline.is_none().then_some((WheelPane::OverlayArrows, delta.signum()));
        }
        if layout.context_area.is_some_and(|area| area.contains(point)) {
            return None;
        }
        let pane = match self.ui.mode {
            // One arrow per report: terminals that send three arrows per notch
            // without capture also send three mouse reports with capture.
            Mode::Picker | Mode::Actions | Mode::Stats | Mode::Context => {
                return Some((WheelPane::OverlayArrows, delta.signum()));
            }
            Mode::Compare | Mode::CompareDetail | Mode::Moves | Mode::FileReview
                if layout.reader_area.contains(point) =>
            {
                return Some((WheelPane::OverlayArrows, delta.signum()));
            }
            Mode::Diff if layout.reader_area.contains(point) => WheelPane::Diff,
            Mode::Content if layout.reader_area.contains(point) => WheelPane::Content,
            Mode::Detail if layout.detail_area.is_some_and(|area| ui::detail::text_area(area).contains(point)) => {
                WheelPane::DetailText
            }
            Mode::Normal | Mode::Detail
                if layout.body_height > 0
                    && (layout.tree_area.contains(point) || layout.gantt_area.contains(point)) =>
            {
                WheelPane::Rows
            }
            _ => return None,
        };
        Some((pane, delta))
    }

    pub(super) fn apply_wheel(&mut self, action: Option<(WheelPane, i64)>) -> bool {
        let Some((pane, delta)) = action else { return false };
        match pane {
            WheelPane::OverlayArrows => {
                let code = if delta < 0 { KeyCode::Up } else { KeyCode::Down };
                self.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
                true
            }
            WheelPane::Rows => {
                let before = self.ui.scroll;
                let max = self.rows.len().saturating_sub(self.layout.body_height.into());
                self.ui.scroll = before.saturating_add_signed(delta as isize).min(max);
                if before != self.ui.scroll {
                    self.wheel_view = true;
                    self.clamp_scroll();
                }
                before != self.ui.scroll
            }
            WheelPane::Diff | WheelPane::DetailText => {
                let width = self.detail_text_width(pane == WheelPane::Diff);
                let app = self.as_ref();
                let max = ui::detail::selected_item(&app)
                    .map(|item| ui::detail::detail_lines(&app, &item, width).len().saturating_sub(1))
                    .unwrap_or_default()
                    .min(u16::MAX as usize) as u16;
                let scroll =
                    if pane == WheelPane::Diff { &mut self.ui.diff_scroll } else { &mut self.ui.detail_scroll };
                step_scroll(scroll, delta, max)
            }
            WheelPane::Content => {
                let Some(view) = self.ui.content.as_mut() else { return false };
                let max = ui::content::lines(view).len().saturating_sub(1).min(u16::MAX as usize) as u16;
                step_scroll(&mut view.scroll, delta, max)
            }
            WheelPane::Help => {
                let max = antty::tui::help_max_scroll(self.ui.help_tab.sections(), self.layout.help_area);
                step_scroll(&mut self.ui.help_scroll, delta, max)
            }
        }
    }

    /// Columns available to Detail text: the right Detail column, or the full-screen Diff interior.
    fn detail_text_width(&self, full_screen: bool) -> u16 {
        if full_screen {
            self.layout.reader_area.width.saturating_sub(2)
        } else {
            self.layout.detail_area.map_or(0, |area| ui::detail::text_area(area).width)
        }
    }

    /// Every key, then the historical instant follows any cursor movement it caused.
    pub(super) fn handle_key(&mut self, key: KeyEvent) -> bool {
        let before = self.view.cursor;
        let quit = self.dispatch_key(key);
        if self.view.cursor != before {
            self.on_cursor_changed();
        }
        quit
    }

    fn dispatch_key(&mut self, key: KeyEvent) -> bool {
        self.ui.flash = None;
        if self.ui.cmdline.is_some() {
            return self.handle_key_command(key);
        }
        if key.code == KeyCode::Char('z') && key.modifiers == KeyModifiers::CONTROL {
            self.ui.pending = None;
            self.ui.count = None;
            self.suspend = true;
            return false;
        }
        // Commands are reachable from every reading view, ahead of its own keys.
        if key.code == KeyCode::Char(':')
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(
                self.ui.mode,
                Mode::Normal
                    | Mode::Detail
                    | Mode::Diff
                    | Mode::Content
                    | Mode::Compare
                    | Mode::CompareDetail
                    | Mode::Moves
            )
        {
            self.ui.pending = None;
            self.ui.count = None;
            self.ui.cmdline = Some(CmdLine::new(CmdKind::Command));
            return false;
        }
        if key.code == KeyCode::Char(';')
            && key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
            && matches!(self.ui.mode, Mode::Normal | Mode::Detail | Mode::Diff)
        {
            self.ui.pending = None;
            self.ui.count = None;
            self.open_git_actions();
            return false;
        }
        match self.ui.mode {
            Mode::Normal => self.handle_key_normal(key),
            Mode::Detail => self.handle_key_detail(key),
            Mode::Diff => self.handle_key_diff(key),
            Mode::Picker => self.handle_key_picker(key),
            Mode::Actions => self.handle_key_actions(key),
            Mode::Stats => self.handle_key_stats(key),
            Mode::Help => self.handle_key_help(key),
            Mode::Context => self.handle_key_context(key),
            Mode::Content => self.handle_key_content(key),
            Mode::Compare => self.handle_key_compare(key),
            Mode::CompareDetail => self.handle_key_pair(key),
            Mode::Moves => self.handle_key_moves(key),
            Mode::FileReview => self.handle_key_file_review(key),
            Mode::GitActions => self.handle_key_git_actions(key),
        }
    }

    /// Handle the `:` command line and `/` search line.
    fn handle_key_command(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Esc => self.ui.cmdline = None,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => self.ui.cmdline = None,
            KeyCode::Backspace => {
                if !self.ui.cmdline.as_mut().unwrap().backspace() {
                    self.ui.cmdline = None;
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.ui.cmdline.as_mut().unwrap().clear();
            }
            KeyCode::Char('w') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.ui.cmdline.as_mut().unwrap().delete_word();
            }
            KeyCode::Up | KeyCode::Down => {
                let line = self.ui.cmdline.as_mut().unwrap();
                let history = match line.kind {
                    CmdKind::Command => &self.ui.command_history,
                    CmdKind::Search => &self.ui.search_history,
                };
                if key.code == KeyCode::Up { line.older(history) } else { line.newer(history) }
            }
            KeyCode::Enter => {
                let line = self.ui.cmdline.take().unwrap();
                match line.kind {
                    CmdKind::Command => {
                        if self.ui.git_actions.as_ref().is_some_and(|draft| draft.prompt_checkout(&line.text).is_some())
                        {
                            return self.submit_git_actions_prompt(line.text);
                        }
                        let cmd = line.text.trim();
                        if !cmd.is_empty() {
                            cmdline::record(&mut self.ui.command_history, &line.text);
                        }
                        match cmdline::Command::parse(cmd) {
                            Ok(command) => return self.execute_command(command),
                            Err(usage) if !usage.is_empty() => self.ui.flash = Some(usage),
                            Err(_) => {}
                        }
                    }
                    CmdKind::Search => {
                        let query = if line.text.is_empty() {
                            self.ui.search_history.last().cloned()
                        } else {
                            cmdline::record(&mut self.ui.search_history, &line.text);
                            Some(line.text)
                        };
                        if let Some(query) = query
                            && self.search_step(&query, true, 1)
                        {
                            self.ui.search = Some(query);
                        }
                    }
                }
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.ui.cmdline.as_mut().unwrap().push(c);
            }
            _ => {}
        }
        self.action_prompt_changed(matches!(key.code, KeyCode::Up | KeyCode::Down));
        false
    }

    fn handle_key_normal(&mut self, key: KeyEvent) -> bool {
        let width = self.layout.gantt_width.max(1) as usize;
        let body = self.layout.body_height.max(1) as i64;
        let half_page = (body / 2).max(1);
        // Letter bindings fire only when typed plain (Shift is part of the letter); Ctrl chords
        // have their own table below, and any other modifier combination is a no-op — a vim
        // reflex must never trigger a different action.
        let plain = key.modifiers.difference(KeyModifiers::SHIFT).is_empty();
        if let Some(prefix) = self.ui.pending.take() {
            let count = self.ui.count.take();
            if plain {
                match (prefix, key.code) {
                    ('Z', KeyCode::Char('Z') | KeyCode::Char('Q')) => return true,
                    ('z', KeyCode::Char('a')) => self.toggle_expand(),
                    ('z', KeyCode::Char('o')) => self.fold(true, false),
                    ('z', KeyCode::Char('O')) => self.fold(true, true),
                    ('z', KeyCode::Char('c')) => self.fold(false, false),
                    ('z', KeyCode::Char('C')) => self.fold(false, true),
                    ('z', KeyCode::Char('M')) => {
                        self.ui.expand.collapse_all();
                        self.refresh_rows();
                    }
                    ('z', KeyCode::Char('R')) => {
                        self.ui.expand.expand_all();
                        self.refresh_rows();
                    }
                    ('z', KeyCode::Char('z')) => self.place_selected(body as usize / 2),
                    ('z', KeyCode::Char('t')) => self.place_selected(0),
                    ('z', KeyCode::Char('b')) => self.place_selected(body as usize - 1),
                    ('g', KeyCode::Char('g')) => self.goto_row(count.map_or(0, |c| c - 1)),
                    _ => {}
                }
            }
            return false;
        }
        if !plain {
            let count = self.ui.count.take();
            if key.modifiers == KeyModifiers::CONTROL {
                let n = count.unwrap_or(1) as i64;
                match key.code {
                    KeyCode::Char('d') => self.move_selected(count.map_or(half_page, |c| c as i64)),
                    KeyCode::Char('u') => self.move_selected(-count.map_or(half_page, |c| c as i64)),
                    KeyCode::Char('f') => self.scroll_viewport(n * (body - 2).max(1), true),
                    KeyCode::Char('b') => self.scroll_viewport(-n * (body - 2).max(1), true),
                    KeyCode::Char('e') => self.scroll_viewport(n, false),
                    KeyCode::Char('y') => self.scroll_viewport(-n, false),
                    KeyCode::Char('c') => self.ui.flash = Some("Type :q and press <Enter> to exit".into()),
                    _ => {}
                }
            }
            return false;
        }
        match key.code {
            KeyCode::Char(c @ '1'..='9') | KeyCode::Char(c @ '0') if c != '0' || self.ui.count.is_some() => {
                let digit = c.to_digit(10).unwrap() as usize;
                self.ui.count = Some((self.ui.count.unwrap_or(0) * 10 + digit).min(MAX_COUNT));
                return false;
            }
            KeyCode::Char(c @ ('z' | 'g' | 'Z')) => {
                self.ui.pending = Some(c);
                return false;
            }
            _ => {}
        }
        let count = self.ui.count.take();
        let n = count.unwrap_or(1);
        let ni = n as i64;
        match key.code {
            KeyCode::Char('/') => self.ui.cmdline = Some(CmdLine::new(CmdKind::Search)),
            KeyCode::Char('j') | KeyCode::Down => self.move_selected(ni),
            KeyCode::Char('k') | KeyCode::Up => self.move_selected(-ni),
            KeyCode::Char('G') => self.goto_row(count.map_or(self.rows.len().saturating_sub(1), |c| c - 1)),
            KeyCode::Char('h') | KeyCode::Left => self.view.move_cursor_cols(-ni, width),
            KeyCode::Char('l') | KeyCode::Right => self.view.move_cursor_cols(ni, width),
            KeyCode::Char('H') => self.view.move_cursor_cols(-ni * (width as i64 / 2), width),
            KeyCode::Char('L') => self.view.move_cursor_cols(ni * (width as i64 / 2), width),
            KeyCode::Char('+') | KeyCode::Char('=') => {
                for _ in 0..n.min(timeline::ZOOM_LEVELS.len()) {
                    self.view.zoom_in();
                }
            }
            KeyCode::Char('-') => {
                for _ in 0..n.min(timeline::ZOOM_LEVELS.len()) {
                    self.view.zoom_out();
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                let forward = key.code == KeyCode::Char('n');
                if let Some(query) = self.ui.search.clone() {
                    self.search_step(&query, forward, n);
                } else {
                    self.jump_to_activity(forward, n);
                }
            }
            KeyCode::Char('}') => self.goto_row(section_target(&self.rows, self.ui.selected, true, n)),
            KeyCode::Char('{') => self.goto_row(section_target(&self.rows, self.ui.selected, false, n)),
            KeyCode::Char('0') => self.view.cursor = self.view.origin,
            KeyCode::Char('$') => {
                self.view.cursor = chrono::Utc::now();
                self.view.clamp_to_view(width);
            }
            KeyCode::Char('t') => self.view.anchor_right(chrono::Utc::now(), width),
            KeyCode::Char('f') => self.fit(),
            KeyCode::Char('c') if self.history.is_some() => {
                self.ui.flash = Some("linear in history; :history off restores idle breaks".into());
            }
            KeyCode::Char('c') => self.view.toggle_collapse_gaps(),
            KeyCode::Char(' ') => self.toggle_expand(),
            KeyCode::Char('a') => {
                self.ui.expand.auto_follow = !self.ui.expand.auto_follow;
                self.refresh_rows();
            }
            KeyCode::Enter => self.enter_detail(),
            KeyCode::Char('d') => self.open_file_review(),
            KeyCode::Char('e') => self.open_selected(),
            KeyCode::Char('T') => {
                self.ui.expand.touched_only = !self.ui.expand.touched_only;
                self.refresh_rows();
            }
            KeyCode::Char('p') => self.toggle_session_fold(),
            KeyCode::Char('b') => self.toggle_branch_lanes(),
            KeyCode::Char('w') => self.toggle_files_view(),
            KeyCode::Char('s') => self.open_picker(),
            KeyCode::Char('F') => self.open_actions(),
            KeyCode::Char('i') => self.ui.sidebar.toggle_stats(),
            KeyCode::Char('I') => self.open_stats(),
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Esc => self.ui.search = None,
            _ => {}
        }
        false
    }

    fn handle_key_stats(&mut self, key: KeyEvent) -> bool {
        match key.code {
            KeyCode::Char('q' | 'I') | KeyCode::Esc => self.ui.mode = Mode::Normal,
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Char('v') => self.ui.stats_window = !self.ui.stats_window,
            KeyCode::Char('j') | KeyCode::Down => self.move_stats_cursor(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_stats_cursor(-1),
            KeyCode::Enter => self.enter_stats_row(),
            _ => {}
        }
        false
    }

    fn handle_key_help(&mut self, key: KeyEvent) -> bool {
        let plain = key.modifiers.is_empty();
        let tab = match key.code {
            KeyCode::Tab | KeyCode::BackTab if plain || key.modifiers == KeyModifiers::SHIFT => {
                Some(match self.ui.help_tab {
                    HelpTab::Keys => HelpTab::Git,
                    HelpTab::Git => HelpTab::Keys,
                    HelpTab::GitActions if key.code == KeyCode::BackTab || !plain => HelpTab::Git,
                    HelpTab::GitActions => HelpTab::Keys,
                })
            }
            KeyCode::Char('1') if plain => Some(HelpTab::Keys),
            KeyCode::Char('2') if plain => Some(HelpTab::Git),
            _ => None,
        };
        if let Some(tab) = tab {
            if tab != self.ui.help_tab {
                self.ui.help_tab = tab;
                self.ui.help_scroll = 0;
            }
            return false;
        }
        if antty::tui::help_key(key, &mut self.ui.help_scroll, self.layout.help_area, self.ui.help_tab.sections()) {
            self.ui.mode = self.ui.help_return;
        }
        false
    }

    fn handle_key_context(&mut self, key: KeyEvent) -> bool {
        let Some(picker) = &self.ui.context_picker else {
            self.ui.mode = Mode::Normal;
            return false;
        };
        let rows = ui::context::rows(&self.model, picker, &self.spec.activity);
        let rows = &rows[..];
        let picker = self.ui.context_picker.as_mut().unwrap();
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.ui.context_picker = None;
                self.ui.mode = self.ui.context_back;
            }
            KeyCode::Char('?') => self.open_help(),
            _ => {
                if let Some(entry) = picker.key(key.code, rows) {
                    self.apply_context_choice(entry);
                }
            }
        }
        false
    }

    /// Read-only pinned content: never launches an editor.
    fn handle_key_content(&mut self, key: KeyEvent) -> bool {
        let Some(view) = self.ui.content.as_mut() else {
            self.ui.mode = Mode::Normal;
            return false;
        };
        let max = ui::content::lines(view).len().saturating_sub(1).min(u16::MAX as usize) as u16;
        let page = self.layout.body_height.max(2) / 2;
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.ui.mode = view.back;
                self.ui.content = None;
            }
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Char('j') | KeyCode::Down => view.scroll = view.scroll.saturating_add(1).min(max),
            KeyCode::Char('k') | KeyCode::Up => view.scroll = view.scroll.saturating_sub(1),
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                view.scroll = view.scroll.saturating_add(page).min(max);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                view.scroll = view.scroll.saturating_sub(page);
            }
            KeyCode::Char('g') => view.scroll = 0,
            KeyCode::Char('G') => view.scroll = max,
            KeyCode::Char('e') => self.ui.flash = Some("read-only; :edit-live opens the live file".into()),
            _ => {}
        }
        false
    }

    fn handle_key_detail(&mut self, key: KeyEvent) -> bool {
        let app_ref = self.as_ref();
        let n = ui::detail::resolve_items(&app_ref).len();
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                if !self.close_linked_activity() {
                    self.ui.mode = Mode::Normal;
                }
            }
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Char('e') => {
                if self.history.is_some() {
                    self.open_detail_read_only();
                } else if !self.readonly_linked() {
                    self.open_in_editor(self.detail_target());
                }
            }
            KeyCode::Char('D') => self.open_in_delta(),
            KeyCode::Enter => {
                if n > 0 {
                    self.ui.mode = Mode::Diff;
                    self.ui.diff_scroll = 0;
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.select_detail(if n > 0 { (self.ui.detail_selected + 1).min(n - 1) } else { 0 });
            }
            KeyCode::Char('k') | KeyCode::Up => self.select_detail(self.ui.detail_selected.saturating_sub(1)),
            KeyCode::Char('g') => self.select_detail(0),
            KeyCode::Char('G') => self.select_detail(n.saturating_sub(1)),
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => self.page_detail_text(true),
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => self.page_detail_text(false),
            _ => {}
        }
        false
    }

    /// Ctrl-d/u in Detail: half the visible text column, so a page never jumps over lines.
    fn page_detail_text(&mut self, down: bool) {
        let page = self.layout.detail_area.map_or(1, |area| (ui::detail::text_area(area).height / 2).max(1));
        self.apply_wheel(Some((WheelPane::DetailText, if down { i64::from(page) } else { -i64::from(page) })));
    }

    /// Full-screen diff view (`Mode::Diff`), opened from Detail with `Enter`.
    fn handle_key_diff(&mut self, key: KeyEvent) -> bool {
        if key.code == KeyCode::Char('?') {
            self.open_help();
            return false;
        }
        let width = self.detail_text_width(true);
        let app_ref = self.as_ref();
        let total = ui::detail::selected_item(&app_ref)
            .map(|it| ui::detail::detail_lines(&app_ref, &it, width).len())
            .unwrap_or(0);
        let page = self.layout.body_height.max(2) / 2;
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.ui.mode = Mode::Detail,
            KeyCode::Char('e') => {
                if self.history.is_some() {
                    self.open_detail_read_only();
                } else if !self.readonly_linked() {
                    self.open_in_editor(self.detail_target());
                }
            }
            KeyCode::Char('D') => self.open_in_delta(),
            KeyCode::Char('j') | KeyCode::Down => self.ui.diff_scroll = self.ui.diff_scroll.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => self.ui.diff_scroll = self.ui.diff_scroll.saturating_sub(1),
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.ui.diff_scroll = self.ui.diff_scroll.saturating_add(page);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.ui.diff_scroll = self.ui.diff_scroll.saturating_sub(page);
            }
            KeyCode::Char('g') => self.ui.diff_scroll = 0,
            KeyCode::Char('G') => self.ui.diff_scroll = total.saturating_sub(1).min(u16::MAX as usize) as u16,
            _ => {}
        }
        let max_scroll = total.saturating_sub(1).min(u16::MAX as usize) as u16;
        self.ui.diff_scroll = self.ui.diff_scroll.min(max_scroll);
        false
    }

    fn handle_key_picker(&mut self, key: KeyEvent) -> bool {
        let n = self.model.sessions.len();
        let half = (self.layout.picker_area.height.saturating_sub(2) / 2).max(1) as usize;
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.ui.mode = Mode::Normal,
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Enter => self.apply_picker(),
            KeyCode::Char('a') => self.ui.picker_selected = (0..n).collect(),
            KeyCode::Char(' ') => {
                if n > 0 {
                    let order = ui::picker::sorted_indices(&self.model);
                    let session_idx = order[self.ui.picker_cursor];
                    if !self.ui.picker_selected.remove(&session_idx) {
                        self.ui.picker_selected.insert(session_idx);
                    }
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if n > 0 {
                    self.ui.picker_cursor = (self.ui.picker_cursor + 1).min(n - 1);
                }
            }
            KeyCode::Char('k') | KeyCode::Up => self.ui.picker_cursor = self.ui.picker_cursor.saturating_sub(1),
            KeyCode::Char('g') => self.ui.picker_cursor = 0,
            KeyCode::Char('G') => self.ui.picker_cursor = n.saturating_sub(1),
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if n > 0 {
                    self.ui.picker_cursor = (self.ui.picker_cursor + half).min(n - 1);
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.ui.picker_cursor = self.ui.picker_cursor.saturating_sub(half)
            }
            _ => {}
        }
        false
    }

    fn handle_key_actions(&mut self, key: KeyEvent) -> bool {
        // ScriptsOnly is always the last row and uses a separate checkbox.
        let last = self.ui.actions_rows.len() - 1;
        let half = (self.layout.picker_area.height.saturating_sub(2) / 2).max(1) as usize;
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.ui.mode = Mode::Normal,
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Enter => self.apply_actions(),
            // "All" means the unfiltered view, so it also clears the filename restriction.
            KeyCode::Char('a') => {
                self.ui.actions_checked = (0..last).collect();
                self.ui.actions_scripts = false;
            }
            KeyCode::Char('n') => self.ui.actions_checked.clear(),
            KeyCode::Char(' ') => {
                let cursor = self.ui.actions_cursor;
                if cursor == last {
                    self.ui.actions_scripts = !self.ui.actions_scripts;
                } else if !self.ui.actions_checked.remove(&cursor) {
                    self.ui.actions_checked.insert(cursor);
                }
            }
            KeyCode::Char('j') | KeyCode::Down => self.ui.actions_cursor = (self.ui.actions_cursor + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => self.ui.actions_cursor = self.ui.actions_cursor.saturating_sub(1),
            KeyCode::Char('g') => self.ui.actions_cursor = 0,
            KeyCode::Char('G') => self.ui.actions_cursor = last,
            KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.ui.actions_cursor = (self.ui.actions_cursor + half).min(last);
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.ui.actions_cursor = self.ui.actions_cursor.saturating_sub(half);
            }
            _ => {}
        }
        false
    }
}

fn step_scroll(scroll: &mut u16, delta: i64, max: u16) -> bool {
    let next = (i64::from((*scroll).min(max)) + delta).clamp(0, i64::from(max)) as u16;
    next != std::mem::replace(scroll, next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::UiState;
    use antty::attrib::Attributor;
    use antty::model::{EventDetail, FileEvent, Model, ParticipantKind, Scope, Session, TouchKind, TouchSource};
    use antty::projection::{ActivityProjection, ProjectionSpec};
    use antty::timeline::View;
    use antty::tree::{self, FilesSource, FilesView, NodeKey, Tree};
    use ratatui::layout::Rect;
    use ratatui::{
        buffer::{Buffer, Cell},
        style::{Color, Modifier},
    };

    fn test_app(root: &std::path::Path, state_dir: &std::path::Path) -> App {
        test_app_with_roots(vec![root.to_path_buf()], state_dir)
    }

    pub(super) fn test_app_with_roots(roots: Vec<std::path::PathBuf>, state_dir: &std::path::Path) -> App {
        let mut model = Model::new(roots.clone());
        let linked_worktrees = crate::linked_worktrees(&model);
        antty::disk::list_now(&mut model);
        let projection = ActivityProjection::unrestricted(&model);
        let tree = Tree::build(&model, FilesView::Merged, &projection, FilesSource::Working);
        let ui = UiState::new(false);
        let rows = tree::build_rows(&model, &tree, &projection, &ui.expand);
        let layout = ui::compute_layout(Rect::new(0, 0, 200, 50), Mode::Normal, ui.sidebar, false);
        let now = chrono::Utc::now();
        let mut view = View::new(true);
        view.fit(now - chrono::Duration::hours(1), now, layout.gantt_width as usize);
        let (tx, _) = std::sync::mpsc::sync_channel(16);
        App {
            model,
            linked_worktrees,
            branches: Default::default(),
            tree,
            rows,
            view,
            ui,
            attributor: {
                std::fs::create_dir_all(state_dir).unwrap();
                Attributor::new()
            },
            idle_gap: 30,
            layout,
            wheel_view: false,
            session_budget: 12,
            launch: None,
            suspend: false,
            disk_tx: None,
            walk_pending: Default::default(),
            walk_stale: Default::default(),
            observer: None,
            observer_roots: Vec::new(),
            pending_observations: Vec::new(),
            startup_watch_records: Vec::new(),
            needs_rebuild: false,
            branch_hint_shown: false,
            observations_applied: false,
            state_dir: state_dir.to_path_buf(),
            index_spec: antty::index::Spec {
                path: antty::index::path_for(state_dir, &roots[0]),
                harness_roots: Vec::new(),
                idle_gap: 30,
                roots,
            },
            tx,
            spec: ProjectionSpec::default(),
            projection,
            pinned: None,
            git_tx: None,
            git_pending: None,
            history: None,
            git_next: 0,
            target: 0,
        }
    }

    #[test]
    fn git_actions_overlay_preserves_the_origin_through_help_and_routes_rail_wheel() {
        let base = std::env::temp_dir().join(format!("antty-keys-test-git-actions-{}", std::process::id()));
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let mut app = test_app(&root, &base.join("state"));
        let screen = Rect::new(0, 0, 150, 42);
        app.ui.sidebar = ui::Sidebar::Context;
        app.handle_key(key(KeyCode::Char(':')));
        app.handle_key(key(KeyCode::Char(';')));
        assert_eq!(app.ui.cmdline.as_ref().unwrap().text, ";");
        assert!(app.ui.git_actions.is_none());
        app.handle_key(key(KeyCode::Esc));

        for origin in [Mode::Normal, Mode::Detail, Mode::Diff] {
            app.ui.mode = origin;
            app.update_layout(screen);
            let rail = app.layout.context_area.unwrap();
            let selected = app.ui.selected;
            let cursor = app.view.cursor;
            let scroll = app.ui.scroll;
            app.ui.pending = Some('g');
            app.ui.count = Some(2);
            app.handle_key(key(KeyCode::Char(';')));
            assert_eq!(app.ui.mode, Mode::GitActions);
            assert_eq!(app.ui.view_mode(), origin);
            assert_eq!((app.ui.pending, app.ui.count), (None, None));

            let wheel = app.wheel_action(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: rail.x,
                row: rail.y,
                modifiers: KeyModifiers::NONE,
            });
            assert!(matches!(wheel, Some((WheelPane::OverlayArrows, 1))));
            assert!(app.apply_wheel(wheel));

            app.handle_key(key(KeyCode::Char('?')));
            assert_eq!(app.ui.mode, Mode::Help);
            assert_eq!(app.ui.help_tab, HelpTab::GitActions);
            assert_eq!(app.ui.view_mode(), origin);
            app.handle_key(key(KeyCode::Tab));
            assert_eq!(app.ui.help_tab, HelpTab::Keys);
            app.handle_key(key(KeyCode::Char('2')));
            assert_eq!(app.ui.help_tab, HelpTab::Git);
            app.handle_key(key(KeyCode::Esc));
            assert_eq!(app.ui.mode, Mode::GitActions);
            app.handle_key(key(KeyCode::Esc));
            assert_eq!(app.ui.mode, origin);
            assert_eq!((app.ui.selected, app.view.cursor, app.ui.scroll), (selected, cursor, scroll));
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn wheel_scrolls_shared_rows_without_moving_selection_or_consuming_a_count() {
        let base = std::env::temp_dir().join(format!("antty-keys-test-wheel-{}", std::process::id()));
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..64 {
            std::fs::write(root.join(format!("{i:02}.txt")), "").unwrap();
        }
        let mut app = test_app(&root, &base.join("state"));
        let screen = Rect::new(0, 0, 140, 25);
        app.ui.sidebar = ui::Sidebar::Stats;
        app.update_layout(screen);
        app.handle_key(KeyEvent::new(KeyCode::Char('2'), KeyModifiers::NONE));
        let wheel = |app: &mut App, area: Rect, kind| {
            let action = app.wheel_action(MouseEvent {
                kind,
                column: area.x + 1,
                row: area.y + 4,
                modifiers: KeyModifiers::NONE,
            });
            app.apply_wheel(action)
        };
        let (tree, gantt, stats) = (app.layout.tree_area, app.layout.gantt_area, app.layout.stats_area.unwrap());
        assert!(!wheel(&mut app, stats, MouseEventKind::ScrollDown));
        assert!(wheel(&mut app, tree, MouseEventKind::ScrollDown));
        assert!(wheel(&mut app, gantt, MouseEventKind::ScrollDown));
        app.rebuild();
        app.clamp_view();
        assert_eq!((app.ui.scroll, app.selected_row()), (6, Some(Row::Section("participants"))));

        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!((app.ui.scroll, app.ui.selected), (2, 2));
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn picker_wheel_moves_one_row_per_report_without_changing_checked_sessions() {
        let base = std::env::temp_dir().join(format!("antty-keys-test-picker-wheel-{}", std::process::id()));
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let mut app = test_app(&root, &base.join("state"));
        let at = chrono::Utc::now();
        for i in 0..5 {
            app.model.sessions.push(Session {
                file: root.join(format!("{i}.jsonl")),
                id: i.to_string(),
                title: i.to_string(),
                cwd: root.clone(),
                start: at,
                last_seen: at,
                end: None,
                main: Model::YOU,
            });
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        let checked = app.ui.picker_selected.clone();
        for (kind, expected) in [
            (MouseEventKind::ScrollDown, 1),
            (MouseEventKind::ScrollDown, 2),
            (MouseEventKind::ScrollDown, 3),
            (MouseEventKind::ScrollUp, 2),
        ] {
            let action = app.wheel_action(MouseEvent { kind, column: 100, row: 25, modifiers: KeyModifiers::NONE });
            assert!(app.apply_wheel(action));
            assert_eq!(app.ui.picker_cursor, expected);
        }
        assert_eq!(app.ui.picker_selected, checked);
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn participant_fold_keys_show_all_and_restore_selection() {
        let root = std::env::temp_dir().join(format!("antty-keys-test-fold-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut app = test_app(&root, &root.join("state"));
        let now = chrono::Utc::now();
        for i in 0..20 {
            let title = format!("s{i}");
            let file = root.join(format!("{title}.jsonl"));
            let at = now - chrono::Duration::hours(i as i64 + 1);
            let main = app.model.get_or_create_participant(&file, ParticipantKind::Main, title.clone(), Some(i), None);
            app.model.sessions.push(Session {
                file,
                id: String::new(),
                title,
                cwd: root.clone(),
                start: at,
                last_seen: at,
                end: None,
                main,
            });
        }
        app.rebuild();

        let count_sessions = |app: &App| {
            app.rows.iter().filter(|row| matches!(row, Row::Participant(pid, 0) if *pid != Model::YOU)).count()
        };
        let press = |app: &mut App, code| app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        assert!(app.rows.contains(&Row::Fold));
        assert_eq!(count_sessions(&app), 12);

        press(&mut app, KeyCode::Char('p'));
        assert!(!app.rows.contains(&Row::Fold));
        assert_eq!(count_sessions(&app), 20);

        let last = Row::Participant(app.model.sessions[19].main, 0);
        app.land_on(Some(last));
        press(&mut app, KeyCode::Char('p'));
        assert_eq!(count_sessions(&app), 12);
        assert_eq!(app.selected_row(), Some(Row::Fold));
        press(&mut app, KeyCode::Enter);
        assert!(!app.ui.fold_sessions);
        assert_eq!(count_sessions(&app), 20);
        assert_eq!(app.selected_row(), Some(Row::Participant(app.model.sessions[12].main, 0)));

        press(&mut app, KeyCode::Char('p'));
        assert!(app.search_step("s19", true, 1));
        assert!(!app.rows.contains(&Row::Fold));
        assert_eq!(app.selected_row(), Some(last));
        drop(app);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn stats_keys_toggle_panel_and_navigate_popup() {
        let root = std::env::temp_dir().join(format!("antty-keys-test-stats-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut app = test_app(&root, &root.join("state"));
        let press = |app: &mut App, c| app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        let resize = |app: &mut App, width| app.update_layout(Rect::new(0, 0, width, 32));
        assert_eq!(app.ui.sidebar, ui::Sidebar::Stats);
        assert!(app.ui.stats_window);
        resize(&mut app, 140);
        let startup = screen_at_size(&app, 140, 32);
        assert!(startup.contains("Stats · range") && startup.contains("i hide"));
        press(&mut app, 'v');
        assert!(app.ui.stats_window, "v is only bound in the popup");
        press(&mut app, ':');
        assert!(!screen_at_size(&app, 140, 32).contains("i hide"));
        app.handle_key(key(KeyCode::Esc));
        command(&mut app, "context");
        assert_eq!(app.ui.sidebar, ui::Sidebar::BothContextLast);
        for (width, visible) in [(139, false), (140, true)] {
            resize(&mut app, width);
            assert_eq!(app.layout.stats_area.is_some(), visible);
            assert_eq!(app.layout.context_area.is_some(), visible);
        }
        press(&mut app, 'i');
        assert_eq!(app.ui.sidebar, ui::Sidebar::Context);
        command(&mut app, "context");
        for width in [140, 139, 150] {
            resize(&mut app, width);
            assert_eq!(app.layout.stats_area, None);
        }
        resize(&mut app, 80);
        press(&mut app, 'I');
        assert_eq!(app.ui.mode, Mode::Stats);
        let popup = screen_at_size(&app, 80, 32);
        let area = antty::tui::centered_rect(80, 80, Rect::new(0, 0, 80, 32)).inner(ratatui::layout::Margin::new(1, 1));
        let buf = render_buffer(&app, 80, 32);
        assert_eq!(row(&buf, area, area.y + 1).split_whitespace().collect::<Vec<_>>(), ["calls", "0"]);
        assert!(popup.contains("Events by session") && !popup.contains("i hide"));
        press(&mut app, 'v');
        assert!(!app.ui.stats_window);
        let selected = app.ui.selected;
        press(&mut app, 'j');
        assert_eq!(app.ui.selected, selected);
        assert_eq!(app.ui.stats_cursor, None);
        press(&mut app, 'v');
        assert!(app.ui.stats_window);
        press(&mut app, '?');
        assert_eq!(app.ui.mode, Mode::Help);
        assert_eq!(app.ui.view_mode(), Mode::Stats);
        press(&mut app, 'q');
        assert_eq!(app.ui.mode, Mode::Stats);
        press(&mut app, 'q');
        assert_eq!(app.ui.mode, Mode::Normal);
        press(&mut app, 'i');
        resize(&mut app, 140);
        assert!(app.ui.sidebar.stats_requested() && screen_at_size(&app, 140, 32).contains("i hide"));
        drop(app);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn stats_events_follow_viewport_not_selection_or_cursor() {
        use antty::model::{ParticipantKind, Session};

        let (mut app, base) = context_app("session-stats");
        let cwd = app.model.roots[0].path.clone();
        let file = base.join("agent.jsonl");
        let main = app.model.get_or_create_participant(&file, ParticipantKind::Main, "Agent".into(), Some(0), None);
        app.model.sessions.push(Session {
            file,
            id: "agent-id".into(),
            title: "Agent".into(),
            cwd,
            start: ts(0),
            end: None,
            last_seen: ts(751),
            main,
        });
        for (id, at) in [("first", 1), ("outside", 750)] {
            app.model.record_tool_call(main, id, "write", ts(at), TimeEvidence::Recorded, None);
        }
        app.model.events[0].who = main;
        app.model.events[0].tool_call_id = Some("first".into());
        let mut outside = app.model.events[0].clone();
        outside.start = ts(750);
        outside.end = ts(751);
        outside.tool_call_id = Some("outside".into());
        app.model.push_event(outside);
        app.rebuild();
        app.ui.sidebar = ui::Sidebar::Stats;
        app.ui.stats_window = true;
        app.reveal(Row::Section("participants"));
        app.view = View::new(false);
        app.view.origin = ts(0);
        app.view.cursor = ts(0);
        app.view.set_activity(antty::timeline::visible_activity(&app.model, &app.projection));
        let size = Rect::new(0, 0, 140, 32);
        app.update_layout(size);

        let rail = app.layout.stats_area.unwrap().inner(ratatui::layout::Margin::new(1, 1));
        let frame = |app: &App| render_buffer(app, size.width, size.height);
        let calls = |buf: &Buffer| row(buf, rail, rail.y + 2).split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        let start = frame(&app);
        assert!(text(&start, rail).contains("3 events · 1.0/active session"));
        assert_eq!(calls(&start), ["calls", "1", "1"]);
        select_file(&mut app, "feat.rs");
        app.handle_key(key(KeyCode::Char('l')));
        let moved = frame(&app);
        assert!(text(&moved, rail).contains("3 events · 1.0/active session"));
        assert_eq!(calls(&moved), ["calls", "0", "1"]);
        assert_eq!(app.view.origin, ts(0));

        app.handle_key(key(KeyCode::Char('I')));
        let popup = antty::tui::centered_rect(80, 80, size).inner(ratatui::layout::Margin::new(1, 1));
        let ranged = frame(&app);
        assert!(text(&ranged, popup).contains("3 events · 1.0/active session"));
        assert_eq!(
            row(&ranged, popup, popup.y + 1).split_whitespace().collect::<Vec<_>>(),
            ["calls", "0", "calls", "1"]
        );
        app.handle_key(key(KeyCode::Char('v')));
        let all = frame(&app);
        assert!(text(&all, popup).contains("4 events · 2.0/active session"));
        assert_eq!(row(&all, popup, popup.y + 1).split_whitespace().collect::<Vec<_>>(), ["calls", "0", "calls", "2"]);
        app.handle_key(key(KeyCode::Char('v')));
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Char('-')));
        assert!(text(&frame(&app), rail).contains("4 events · 2.0/active session"));
        app.handle_key(key(KeyCode::Char('+')));
        app.handle_key(key(KeyCode::Char('3')));
        app.handle_key(key(KeyCode::Char('L')));
        assert!(text(&frame(&app), rail).contains("1 event · 1.0/active session"));
        assert!(!text(&frame(&app), rail).lines().any(|line| line.starts_with("sessions")));
        app.view.origin = ts(0);
        app.view.cursor = ts(0);
        app.handle_key(key(KeyCode::Char('c')));
        assert!(
            text(&frame(&app), rail).contains("4 events · 2.0/active session"),
            "collapsed gaps count in the viewport"
        );

        let short = Rect { height: 19, ..size };
        app.update_layout(short);
        assert!(app.rows.contains(&Row::Fold));
        assert!(screen_at_size(&app, short.width, short.height).contains("4 events · 2.0/active session"));
        app.handle_key(key(KeyCode::Char('p')));
        assert!(!app.rows.contains(&Row::Fold));
        assert!(screen_at_size(&app, short.width, short.height).contains("4 events · 2.0/active session"));

        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn stats_session_bars_follow_participant_fold() {
        let root = std::env::temp_dir().join(format!("antty-keys-test-session-bars-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let mut app = test_app(&root, &root.join("state"));
        let now = chrono::Utc::now();
        let event = |who, at| FileEvent {
            who,
            rel: "a.rs".into(),
            scope: Scope::Project(0),
            kind: TouchKind::Write,
            source: TouchSource::Tool("write".into()),
            start: at,
            end: at,
            tool_call_id: None,
            detail: EventDetail::None,
            context: EventContext::Unknown,
            time_evidence: TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        };
        for i in 0..20 {
            let title = format!("s{i}");
            let file = root.join(format!("{title}.jsonl"));
            let at = now - chrono::Duration::hours(i as i64 + 1);
            let main = app.model.get_or_create_participant(&file, ParticipantKind::Main, title.clone(), Some(i), None);
            app.model.sessions.push(Session {
                file,
                id: String::new(),
                title,
                cwd: root.clone(),
                start: at,
                last_seen: at,
                end: None,
                main,
            });
            if i == 0 {
                app.model.record_usage(
                    main,
                    "response".into(),
                    antty::model::Usage {
                        at,
                        time_evidence: TimeEvidence::Recorded,
                        model: None,
                        tokens: antty::model::Tokens { input: 10, output: 20, cache_read: 30, cache_write: 40 },
                        cache_write_1h: 0,
                        reported_usd: Some(1.2),
                        cwd: None,
                    },
                );
            }
            let count = if i == 5 { 0 } else { i + 1 };
            for _ in 0..count {
                app.model.push_event(event(main, at));
            }
        }
        for _ in 0..2 {
            app.model.push_event(event(Model::YOU, now - chrono::Duration::minutes(30)));
        }
        app.rebuild();
        app.ui.sidebar = ui::Sidebar::Stats;
        app.ui.stats_window = false;
        let size = Rect::new(0, 0, 200, 50);
        app.update_layout(size);

        // Bar rows after the line containing `header`, skipping `skip` lines: bar-less text and
        // the colour of the first bar cell.
        let bars = |buf: &Buffer, area: Rect, header: &str, skip: u16| -> Vec<(String, Option<Color>)> {
            let first = (area.y..area.bottom())
                .find(|&y| row(buf, area, y).contains(header))
                .unwrap_or_else(|| panic!("Missing {header:?}:\n{}", text(buf, area)));
            (first + 1 + skip..area.bottom())
                .map_while(|y| {
                    let line = row(buf, area, y);
                    let words = line.replace('█', " ").split_whitespace().collect::<Vec<_>>().join(" ");
                    let fg = (area.x..area.right()).map(|x| &buf[(x, y)]).find(|c| c.symbol() == "█").map(|c| c.fg);
                    fg.map(|_| (words, fg))
                })
                .collect()
        };
        let color = |app: &App, i: usize| Some(ui::color_for(&app.model, app.model.sessions[i].main));
        let session_bars = |app: &App, range: std::ops::Range<usize>| {
            range.filter(|&i| i != 5).map(|i| (format!("s{i} {}", i + 1), color(app, i))).collect::<Vec<_>>()
        };
        let you = ("you 2".to_string(), Some(ui::color_for(&app.model, Model::YOU)));
        let all = ("sessions 10.7 (204)".to_string(), Some(Color::Reset));

        let rail = app.layout.stats_area.unwrap().inner(ratatui::layout::Margin::new(1, 1));
        let mut expected = vec![you.clone()];
        expected.extend(session_bars(&app, 0..3));
        expected.push(("+16 more 12.4 (198)".into(), Some(Color::DarkGray)));
        expected.push(all.clone());
        assert_eq!(bars(&render_buffer(&app, size.width, size.height), rail, "Events by session", 1), expected);
        let wide = text(&render_buffer(&app, size.width, size.height), rail);
        assert!(wide.lines().any(|line| line.starts_with("tokens") && line.trim_end().ends_with("100")), "{wide}");
        assert!(wide.lines().any(|line| line.starts_with("cost") && line.trim_end().ends_with("$1.20")), "{wide}");

        let popup = antty::tui::centered_rect(80, 80, size).inner(ratatui::layout::Margin::new(1, 1));
        let header = "Events by session · 206 events · 10.7/active session";
        app.handle_key(key(KeyCode::Char('I')));
        let mut expected = vec![you.clone()];
        expected.extend(session_bars(&app, 0..12));
        expected.push(("⋯ 8 older 16.5 (132)".into(), Some(Color::DarkGray)));
        expected.push(all.clone());
        assert_eq!(bars(&render_buffer(&app, size.width, size.height), popup, header, 0), expected);
        let narrow = Rect::new(0, 0, 120, 30);
        app.update_layout(narrow);
        assert!(app.layout.stats_area.is_none());
        let popup_inner = antty::tui::centered_rect(80, 80, narrow).inner(ratatui::layout::Margin::new(1, 1));
        let narrow_popup = text(&render_buffer(&app, narrow.width, narrow.height), popup_inner);
        for marker in ["input", "cache rd", "cache wr", "output", "recorded", "est.", "Events by session"] {
            assert!(narrow_popup.contains(marker), "missing {marker}:\n{narrow_popup}");
        }
        app.update_layout(size);

        for _ in 0..30 {
            app.handle_key(key(KeyCode::Char('k')));
        }
        for _ in 0..12 {
            app.handle_key(key(KeyCode::Char('j')));
        }
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.ui.mode, Mode::Stats);
        assert!(!app.ui.fold_sessions);
        assert!(matches!(app.comparison().rank_target(app.ui.stats_cursor.unwrap()),
            ui::stats::RankTarget::Row(Row::Participant(p, 0)) if p == app.model.sessions[12].main));
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Char('I')));
        let mut expected = vec![you];
        expected.extend(session_bars(&app, 0..17));
        expected.push(all.clone());
        let first = render_buffer(&app, size.width, size.height);
        assert_eq!(bars(&first, popup, header, 0), expected);
        assert!(text(&first, popup).contains("· 1-17/20"));
        for _ in 0..7 {
            app.handle_key(key(KeyCode::Char('j')));
        }
        let mut expected = session_bars(&app, 2..20);
        expected.push(all);
        let last = render_buffer(&app, size.width, size.height);
        assert_eq!(bars(&last, popup, header, 0), expected);
        assert!(row(&last, popup, popup.y).contains("s19"));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.ui.mode, Mode::Normal);
        assert_eq!(app.selected_row(), Some(Row::Participant(app.model.sessions[19].main, 0)));
        drop(app);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn section_motions_stop_at_headers_or_list_ends() {
        let rows = [
            Row::Section("participants"),
            Row::Participant(Model::YOU, 0),
            Row::Participant(Model::YOU, 0),
            Row::Section("files"),
            Row::Node(0),
            Row::Node(0),
            Row::Section("mounts"),
            Row::Node(0),
        ];
        assert_eq!(section_target(&rows, 1, true, 1), 3);
        assert_eq!(section_target(&rows, 1, true, 2), 6);
        assert_eq!(section_target(&rows, 6, true, 1), 7);
        assert_eq!(section_target(&rows, 1, true, 5), 7);
        assert_eq!(section_target(&rows, 5, false, 1), 3);
        assert_eq!(section_target(&rows, 3, false, 1), 0);
        assert_eq!(section_target(&rows, 5, false, 5), 0);
        assert_eq!(section_target(&[], 0, true, 1), 0);
    }

    #[test]
    fn normal_mode_counts_prefixes_and_escape_move_the_selected_row() {
        let root = std::env::temp_dir().join(format!("antty-keys-test-vim-grammar-{}", std::process::id()));
        let state_dir = root.with_extension("state");
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..8 {
            std::fs::write(root.join(format!("{i}.txt")), "").unwrap();
        }
        let mut app = test_app(&root, &state_dir);
        fn keys(app: &mut App, chars: &str) {
            for c in chars.chars() {
                app.handle_key_normal(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            }
        }
        keys(&mut app, "5j");
        assert_eq!(app.ui.selected, 5);
        keys(&mut app, "g");
        assert_eq!(app.ui.selected, 5);
        keys(&mut app, "g");
        assert_eq!(app.ui.selected, 0);
        keys(&mut app, "3gg");
        assert_eq!(app.ui.selected, 2);
        keys(&mut app, "2");
        app.handle_key_normal(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        keys(&mut app, "j");
        assert_eq!(app.ui.selected, 3);
        drop(app);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&state_dir).unwrap();
    }
    #[test]
    fn zz_and_zq_quit_but_other_z_chords_do_not() {
        let root = std::env::temp_dir().join(format!("antty-keys-test-z-{}", std::process::id()));
        let state_dir = root.with_extension("state");
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..8 {
            std::fs::write(root.join(format!("{i}.txt")), "").unwrap();
        }
        let mut app = test_app(&root, &state_dir);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(!app.handle_key(key(KeyCode::Char('Z'))));
        assert!(app.handle_key(key(KeyCode::Char('Z'))));
        assert!(!app.handle_key(key(KeyCode::Char('Z'))));
        assert!(app.handle_key(key(KeyCode::Char('Q'))));
        assert!(!app.handle_key(key(KeyCode::Char('Z'))));
        assert!(!app.handle_key(key(KeyCode::Char('x'))));
        let selected = app.ui.selected;
        assert!(!app.handle_key(key(KeyCode::Char('j'))));
        assert_eq!(app.ui.selected, selected + 1);
        assert!(!app.handle_key(key(KeyCode::Char('Z'))));
        assert!(!app.handle_key(key(KeyCode::Esc)));
        assert_eq!(app.ui.pending, None);
        drop(app);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&state_dir).unwrap();
    }

    #[test]
    fn search_reveals_collapsed_matches_wraps_and_preserves_last_success() {
        let root = std::env::temp_dir().join(format!("antty-keys-test-search-{}", std::process::id()));
        let state_dir = root.with_extension("state");
        let _ = std::fs::remove_dir_all(&root);
        for dir in ["alpha", "beta"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
            std::fs::write(root.join(dir).join("needle.txt"), "").unwrap();
        }
        std::fs::write(root.join("top.txt"), "").unwrap();
        let mut app = test_app(&root, &state_dir);
        let key = |app: &mut App, code| {
            app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        };
        key(&mut app, KeyCode::Char('/'));
        for c in "needle".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        assert_eq!(app.selected_row(), Some(Row::Section("participants")), "typing does not jump");
        key(&mut app, KeyCode::Enter);
        let assert_parent = |app: &App, expected: &str| {
            let Row::Node(idx) = app.selected_row().unwrap() else { panic!("expected file row") };
            assert_eq!(app.tree.nodes[idx].name, "needle.txt");
            let parent = app.tree.nodes[idx].parent.unwrap();
            assert!(app.ui.expand.is_dir_expanded(&app.tree, parent));
            assert_eq!(app.tree.nodes[parent].name, expected);
        };
        assert_parent(&app, "alpha");
        key(&mut app, KeyCode::Char('n'));
        assert_parent(&app, "beta");
        key(&mut app, KeyCode::Char('n'));
        assert_parent(&app, "alpha");
        assert_eq!(app.ui.flash.as_deref(), Some("search hit BOTTOM, continuing at TOP"));
        key(&mut app, KeyCode::Char('/'));
        for c in "Needle".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.ui.flash.as_deref(), Some("Pattern not found: Needle"));
        assert_eq!(app.ui.search.as_deref(), Some("needle"));
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.ui.search, None);
        drop(app);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&state_dir).unwrap();
    }

    #[test]
    fn help_opens_from_every_view_and_returns_there_with_positions_intact() {
        let root = std::env::temp_dir().join(format!("antty-keys-test-help-{}", std::process::id()));
        let state_dir = root.with_extension("state");
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..8 {
            std::fs::write(root.join(format!("{i}.txt")), "").unwrap();
        }
        let mut app = test_app(&root, &state_dir);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert!(app.rows.len() > 2);
        for mode in [Mode::Normal, Mode::Detail, Mode::Diff, Mode::Picker] {
            app.ui.mode = mode;
            app.ui.selected = 2;
            app.ui.scroll = 1;
            app.ui.detail_selected = 1;
            app.ui.detail_scroll = 2;
            app.ui.diff_scroll = 3;
            app.ui.picker_cursor = 1;
            app.ui.picker_selected.insert(0);
            assert!(!app.handle_key(key(KeyCode::Char('?'))));
            assert_eq!(app.ui.mode, Mode::Help);
            assert_eq!(app.ui.view_mode(), mode);
            assert!(!app.handle_key(key(KeyCode::Char('?'))));
            assert_eq!(app.ui.mode, mode);
            assert_eq!(app.ui.selected, 2);
            assert_eq!(app.ui.scroll, 1);
            assert_eq!(app.ui.detail_selected, 1);
            assert_eq!(app.ui.detail_scroll, 2);
            assert_eq!(app.ui.diff_scroll, 3);
            assert_eq!(app.ui.picker_cursor, 1);
            assert!(app.ui.picker_selected.contains(&0));
        }
        app.ui.mode = Mode::Normal;
        assert!(!app.handle_key(key(KeyCode::Char('/'))));
        assert!(!app.handle_key(key(KeyCode::Char('?'))));
        assert_eq!(app.ui.cmdline.as_ref().unwrap().text, "?");
        assert_eq!(app.ui.mode, Mode::Normal);
        drop(app);
        std::fs::remove_dir_all(&root).unwrap();
        std::fs::remove_dir_all(&state_dir).unwrap();
    }

    #[test]
    fn help_opens_at_the_section_for_the_current_view() {
        let base = std::env::temp_dir().join(format!("antty-keys-test-help-section-{}", std::process::id()));
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        let mut app = test_app(&root, &base.join("state"));
        app.ui.compare = Some(ui::compare::CompareState::new(
            0,
            [antty::compare::EndpointSpec::Work, antty::compare::EndpointSpec::Work],
            1,
            Mode::Normal,
        ));
        app.ui.file_review = Some(ui::file_review::FileReview {
            origin: NodeKey::Other("help".into()),
            rel: "x".into(),
            kind: antty::context::PathKind::Regular,
            target: None,
            head: None,
            opened_head: None,
            recorded: Default::default(),
            pages: vec![ui::file_review::Page::Actions { selected: 0 }],
            parked: Default::default(),
            active: None,
        });
        for (mode, tab, title) in [
            (Mode::Stats, HelpTab::Keys, "Stats"),
            (Mode::Detail, HelpTab::Keys, "Detail & diffs"),
            (Mode::Compare, HelpTab::Git, "Compare & moves"),
            (Mode::FileReview, HelpTab::Git, "Compare & moves"),
            (Mode::Normal, HelpTab::Keys, "Rows"),
        ] {
            app.ui.mode = mode;
            let expected = antty::tui::help_section_scroll(tab.sections(), app.layout.help_area, title);
            assert_eq!(expected == 0, mode == Mode::Normal, "{mode:?}");
            app.handle_key(key(KeyCode::Char('?')));
            assert_eq!(app.ui.mode, Mode::Help);
            assert_eq!(app.ui.help_tab, tab, "{mode:?}");
            assert_eq!(app.ui.help_scroll, expected, "{mode:?}");
            app.handle_key(key(KeyCode::Char('q')));
            assert_eq!(app.ui.mode, mode);
            if mode == Mode::Compare {
                app.handle_key(key(KeyCode::Char('q')));
                assert_eq!(app.ui.mode, Mode::Normal);
            }
        }
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn help_scrolls_within_bounds_and_resets_on_open() {
        let base = std::env::temp_dir().join(format!("antty-keys-test-help-scroll-{}", std::process::id()));
        let root = base.join("root");
        let state_dir = base.join("state");
        std::fs::create_dir_all(&root).unwrap();
        let mut app = test_app(&root, &state_dir);
        let page = app.layout.help_area.height - 2;
        let max = antty::tui::help_max_scroll(HelpTab::Keys.sections(), app.layout.help_area);
        assert!(max > 0);

        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.handle_key(key(KeyCode::Char('?')));
        for (code, modifiers, expected) in [
            (KeyCode::Char('j'), KeyModifiers::NONE, 1),
            (KeyCode::Char('k'), KeyModifiers::NONE, 0),
            (KeyCode::Char('k'), KeyModifiers::NONE, 0),
            (KeyCode::Down, KeyModifiers::NONE, 1),
            (KeyCode::Up, KeyModifiers::NONE, 0),
            (KeyCode::Char('G'), KeyModifiers::NONE, max),
            (KeyCode::Char('j'), KeyModifiers::NONE, max),
            (KeyCode::Char('g'), KeyModifiers::NONE, 0),
            (KeyCode::Char('d'), KeyModifiers::CONTROL, (page / 2).min(max)),
            (KeyCode::Char('u'), KeyModifiers::CONTROL, 0),
        ] {
            app.handle_key(KeyEvent::new(code, modifiers));
            assert_eq!(app.ui.help_scroll, expected, "{modifiers:?} {code:?}");
        }

        app.layout = ui::compute_layout(Rect::new(0, 0, 120, 30), app.ui.view_mode(), ui::Sidebar::Off, false);
        app.handle_key(key(KeyCode::Char('G')));
        assert!(app.ui.help_scroll >= max);
        app.layout = ui::compute_layout(Rect::new(0, 0, 200, 50), app.ui.view_mode(), ui::Sidebar::Off, false);
        app.handle_key(key(KeyCode::Char('k')));
        assert_eq!(app.ui.help_scroll, max - 1);

        app.ui.help_scroll = 5;
        app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.ui.mode, Mode::Normal);
        app.handle_key(key(KeyCode::Char('?')));
        assert_eq!(app.ui.mode, Mode::Help);
        assert_eq!(app.ui.help_scroll, 0);
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.ui.mode, Mode::Normal);
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn help_opens_git_sections_on_branch_and_lane_file_rows() {
        let (mut app, base) = context_app("help-git-rows");
        let branch = app.rows.iter().copied().find(|row| matches!(row, Row::Branch(_))).unwrap();
        select_file(&mut app, "main.rs");
        let file = app.selected_row().unwrap();
        for (row, tab, heading) in [
            (branch, HelpTab::Git, "Lanes & worktrees"),
            (file, HelpTab::Git, "Branch & file cells"),
            (Row::Section("participants"), HelpTab::Keys, "Rows"),
        ] {
            app.reveal(row);
            app.handle_key(key(KeyCode::Char('?')));
            assert_eq!(app.ui.help_tab, tab);
            let area = app.layout.help_area;
            let buf = render_buffer(&app, 80, 24);
            assert!(self::row(&buf, area, area.y + 1).contains(heading));
            app.handle_key(key(KeyCode::Char('q')));
        }
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn help_tabs_render_and_scroll_without_moving_the_selected_file() {
        let base = std::env::temp_dir().join(format!("antty-keys-test-help-tabs-{}", std::process::id()));
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("selected.txt"), "").unwrap();
        let mut app = test_app(&root, &base.join("state"));
        let (width, height) = (120, 30);
        app.update_layout(Rect::new(0, 0, width, height));
        select_file(&mut app, "selected.txt");
        let position = |app: &App| (app.selected_row(), app.ui.scroll, app.view.origin, app.view.cursor);
        let initial = position(&app);
        let area = app.layout.help_area;
        let first_body_line = usize::from(area.y) + 1;
        let rendered = |app: &App| screen_at_size(app, width, height);
        let assert_top = |app: &App, tab, heading| {
            let screen = rendered(app);
            assert!(screen.contains(tab), "{screen}");
            assert!(screen.lines().nth(first_body_line).unwrap().contains(heading), "{screen}");
            screen
        };

        app.handle_key(key(KeyCode::Char('?')));
        assert_top(&app, "[1 Keys]", "Rows");
        app.handle_key(key(KeyCode::Char('G')));
        assert!(app.ui.help_scroll > 0);
        app.handle_key(key(KeyCode::Tab));
        let git = assert_top(&app, "[2 Git]", "Branch & file cells");
        let first_cell = git
            .lines()
            .skip(first_body_line + 1)
            .take_while(|line| !line.contains("Read on the recorded branch"))
            .map(|line| line.chars().skip(usize::from(area.x) + 1).take(usize::from(area.width) - 2).collect())
            .collect::<Vec<String>>()
            .join(" ");
        let legend = first_cell.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(legend.starts_with("underline ") && legend.contains("r, █ or ≈"), "{git}");

        app.handle_key(key(KeyCode::Char('G')));
        let git_max = antty::tui::help_max_scroll(HelpTab::Git.sections(), area);
        let keys_max = antty::tui::help_max_scroll(HelpTab::Keys.sections(), area);
        assert_ne!(git_max, keys_max, "the fixture must distinguish Git bounds from Keys bounds");
        assert_eq!(app.ui.help_scroll, git_max);
        let bottom = rendered(&app);
        assert!(bottom.contains("[2 Git]") && bottom.contains("History"), "{bottom}");
        app.handle_key(key(KeyCode::Char('2')));
        assert_eq!(app.ui.help_scroll, git_max, "re-selecting Git keeps its position");
        let wheel = |app: &mut App, kind| {
            let action = app.wheel_action(MouseEvent {
                kind,
                column: area.x + 1,
                row: area.y + 1,
                modifiers: KeyModifiers::NONE,
            });
            app.apply_wheel(action);
        };
        wheel(&mut app, MouseEventKind::ScrollDown);
        assert_eq!(app.ui.help_scroll, git_max);
        wheel(&mut app, MouseEventKind::ScrollUp);
        assert_eq!(app.ui.help_scroll, git_max - 3);
        wheel(&mut app, MouseEventKind::ScrollDown);
        assert_eq!(app.ui.help_scroll, git_max);

        app.handle_key(key(KeyCode::Char('1')));
        assert_top(&app, "[1 Keys]", "Rows");
        app.handle_key(key(KeyCode::Char('2')));
        assert_top(&app, "[2 Git]", "Branch & file cells");
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_top(&app, "[1 Keys]", "Rows");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.ui.mode, Mode::Normal);
        assert_eq!(position(&app), initial);
        assert_eq!(app.ui.count, None);
        assert!(!rendered(&app).contains("Tab switches"));
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn merged_editor_target_uses_existing_checkout_and_its_own_line() {
        let base = std::env::temp_dir().join(format!("antty-keys-test-merged-editor-{}", std::process::id()));
        let a = base.join("a");
        let b = base.join("b");
        let state_dir = base.join("state");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(b.join("shared.rs"), "b").unwrap();
        let mut app = test_app(&a, &state_dir);
        app.model = Model::new(vec![a.clone(), b.clone()]);
        antty::disk::list_now(&mut app.model);
        let now = chrono::Utc::now();
        for (root, line, end) in [(0, 42, now), (1, 7, now - chrono::Duration::seconds(1))] {
            app.model.events.push(FileEvent {
                who: Model::YOU,
                rel: "shared.rs".into(),
                scope: Scope::Project(root),
                kind: TouchKind::Write,
                source: TouchSource::Tool("edit".into()),
                start: end,
                end,
                tool_call_id: None,
                detail: EventDetail::Diff(format!("@@ -1,1 +{line},1 @@\n-old\n+new")),
                context: Default::default(),
                time_evidence: antty::context::TimeEvidence::Recorded,
                content: None,
                observation: None,
                rename: None,
                unavailable_author: None,
            });
        }
        app.rebuild();
        let key = NodeKey::File {
            owner: tree::FileOwner::Merged,
            rel: "shared.rs".into(),
            kind: antty::context::PathKind::Regular,
        };
        let idx = app.tree.find_by_key(&key).unwrap();
        app.ui.selected = app.rows.iter().position(|&r| r == Row::Node(idx)).unwrap();
        assert_eq!(app.selected_file_target().unwrap(), (b.join("shared.rs"), Some(7)));

        std::fs::write(a.join("shared.rs"), "a").unwrap();
        antty::disk::list_now(&mut app.model);
        app.rebuild();
        assert_eq!(app.selected_file_target().unwrap(), (a.join("shared.rs"), Some(42)));

        std::fs::remove_file(a.join("shared.rs")).unwrap();
        std::fs::remove_file(b.join("shared.rs")).unwrap();
        std::os::unix::fs::symlink(base.join("missing"), b.join("shared.rs")).unwrap();
        assert_eq!(app.selected_file_target().unwrap_err(), "live path is a symlink, not opened: shared.rs");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn detail_paging_in_a_short_pane_never_skips_text() {
        let base = std::env::temp_dir().join(format!("antty-keys-test-detail-page-{}", std::process::id()));
        let root = base.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("long.rs"), "").unwrap();
        let mut app = test_app(&root, &base.join("state"));
        let now = chrono::Utc::now();
        let body: String = (0..40).map(|i| format!("+line {i}\n")).collect();
        app.model.events.push(FileEvent {
            who: Model::YOU,
            rel: "long.rs".into(),
            scope: Scope::Project(0),
            kind: TouchKind::Write,
            source: TouchSource::Tool("edit".into()),
            start: now,
            end: now,
            tool_call_id: None,
            detail: EventDetail::Diff(format!("@@ -0,0 +1,40 @@\n{body}")),
            context: Default::default(),
            time_evidence: antty::context::TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        });
        app.rebuild();
        let key = NodeKey::File {
            owner: tree::FileOwner::Checkout(antty::context::CheckoutId(app.model.roots[0].path.clone())),
            rel: "long.rs".into(),
            kind: antty::context::PathKind::Regular,
        };
        let idx = app.tree.find_by_key(&key).unwrap();
        app.ui.selected = app.rows.iter().position(|&r| r == Row::Node(idx)).unwrap();
        app.ui.mode = Mode::Detail;
        app.layout = ui::compute_layout(Rect::new(0, 0, 80, 24), Mode::Detail, ui::Sidebar::Off, false);
        let text = ui::detail::text_area(app.layout.detail_area.unwrap());
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);

        app.handle_key(ctrl('d'));
        assert!(app.ui.detail_scroll > 0 && app.ui.detail_scroll < text.height, "a page overlaps the previous view");
        for _ in 0..40 {
            app.handle_key(ctrl('d'));
        }
        let app_ref = app.as_ref();
        let item = ui::detail::selected_item(&app_ref).unwrap();
        let lines = ui::detail::detail_lines(&app_ref, &item, text.width).len();
        assert_eq!(usize::from(app.ui.detail_scroll), lines - 1, "paging stops at the last line");
        for _ in 0..40 {
            app.handle_key(ctrl('u'));
        }
        assert_eq!(app.ui.detail_scroll, 0);
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    // ---------------------------------------------------------------------------
    // :scope / :tree / :edit-live
    // ---------------------------------------------------------------------------

    use antty::context::{
        CheckoutContext, CheckoutId, ContextId, EventContext, HeadState, ObservationBatch, TimeEvidence,
    };
    use antty::projection::{ActivityScope, TreeSource};

    pub(super) fn ts(secs: i64) -> antty::model::Ts {
        antty::model::Ts::from_timestamp(1_767_225_600 + secs, 0).unwrap()
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// One checkout recorded on main (0–10 s) then feature (20–30 s), with a write in each
    /// and one outside recorded coverage.
    pub(super) fn context_app(name: &str) -> (App, std::path::PathBuf) {
        let base = std::env::temp_dir().join(format!("antty-keys-test-context-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let root = base.join("repo");
        std::fs::create_dir_all(&root).unwrap();
        for file in ["main.rs", "feat.rs", "shared.rs"] {
            std::fs::write(root.join(file), "x\n").unwrap();
        }
        let root = root.canonicalize().unwrap();
        let mut app = test_app(&root, &base.join("state"));
        install_fixture_head_contexts(&mut app);
        for (file, start) in [("main.rs", 1), ("feat.rs", 21), ("shared.rs", 50)] {
            app.model.push_event(FileEvent {
                who: Model::YOU,
                rel: file.into(),
                scope: Scope::Project(0),
                kind: TouchKind::Write,
                source: TouchSource::Tool("write".into()),
                start: ts(start),
                end: ts(start + 1),
                tool_call_id: None,
                detail: EventDetail::None,
                context: EventContext::Unknown,
                time_evidence: TimeEvidence::Recorded,
                content: None,
                observation: None,
                rename: None,
                unavailable_author: None,
            });
        }
        app.rebuild();
        app.update_layout(Rect::new(0, 0, 80, 24));
        (app, base)
    }

    pub(super) fn command(app: &mut App, text: &str) -> bool {
        let press = |app: &mut App, code| app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        press(app, KeyCode::Char(':'));
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
        press(app, KeyCode::Enter)
    }

    fn screen(app: &App) -> String {
        screen_at(app, 80)
    }

    pub(super) fn screen_at(app: &App, width: u16) -> String {
        screen_at_size(app, width, 24)
    }

    pub(super) fn screen_at_size(app: &App, width: u16, height: u16) -> String {
        buffer_text(&render_buffer(app, width, height))
    }

    pub(super) fn render_buffer(app: &App, width: u16, height: u16) -> ratatui::buffer::Buffer {
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| ui::draw(f, &app.as_ref())).unwrap();
        terminal.backend().buffer().clone()
    }

    fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
        buffer
            .content()
            .chunks(usize::from(buffer.area.width))
            .map(|row| row.iter().map(|c| c.symbol()).collect::<String>() + "\n")
            .collect()
    }

    #[test]
    fn context_toggle_respects_width_stats_help_and_wheel() {
        let (mut app, base) = context_app("panel-layout");
        app.ui.sidebar = ui::Sidebar::Off;
        app.ui.stats_window = false;
        let layout = |app: &mut App, width| app.update_layout(Rect::new(0, 0, width, 24));
        layout(&mut app, 140);
        assert!(!screen_at(&app, 140).contains("Select a file for context"));
        command(&mut app, "context extra");
        assert!(!app.ui.sidebar.context_requested());
        assert_eq!(app.ui.flash.as_deref(), Some("usage: :context"));
        command(&mut app, "context");
        layout(&mut app, 140);
        assert!(screen_at(&app, 140).contains("Select a file for context"));
        let slot = app.layout.context_area.unwrap();
        let mouse =
            MouseEvent { kind: MouseEventKind::ScrollDown, column: slot.x, row: slot.y, modifiers: KeyModifiers::NONE };
        assert!(app.wheel_action(mouse).is_none());
        layout(&mut app, 139);
        assert!(app.layout.context_area.is_none() && app.ui.sidebar.context_requested());
        layout(&mut app, 140);
        assert!(app.layout.context_area.is_some());
        for (toggle, exit) in [('i', 'i'), ('I', 'q'), ('?', 'q')] {
            app.handle_key(key(KeyCode::Char(toggle)));
            layout(&mut app, 140);
            assert_eq!(app.layout.context_area.is_some(), toggle == '?');
            app.handle_key(key(KeyCode::Char(exit)));
            layout(&mut app, 140);
            assert!(app.layout.context_area.is_some());
        }
        let resize = |app: &mut App, height| app.update_layout(Rect::new(0, 0, 140, height));
        for context_last in [false, true] {
            command(&mut app, "context");
            if !context_last {
                command(&mut app, "context");
            }
            app.handle_key(key(KeyCode::Char('i')));
            if context_last {
                command(&mut app, "context");
            }
            let requested = app.ui.sidebar;
            for height in [31, 30, 31] {
                resize(&mut app, height);
                assert_eq!(app.ui.sidebar, requested);
                assert_eq!(app.layout.stats_area.is_some(), height == 31 || !context_last);
                assert_eq!(app.layout.context_area.is_some(), height == 31 || context_last);
            }
            app.ui.mode = Mode::Detail;
            let screen = screen_at_size(&app, 140, 31);
            assert!(screen.contains("Context · detail item"));
            assert!(screen.contains("Stats · tree row"));
            let rail = app.layout.stats_area.unwrap().inner(ratatui::layout::Margin::new(1, 1));
            let stats = text(&render_buffer(&app, 140, 31), rail);
            assert!(stats.find("cost").unwrap() < stats.find("Events by session").unwrap());
            assert!(!screen.contains("i hide"));
            app.ui.stats_window = true;
            assert!(screen_at_size(&app, 140, 31).contains("Stats · tree row · range"));
            app.ui.stats_window = false;
            app.ui.sidebar.toggle_context();
            resize(&mut app, 31);
            assert_eq!(app.layout.detail_area.unwrap().width, 140);
            assert_eq!(app.layout.stats_area.unwrap().bottom(), app.layout.detail_area.unwrap().y);
            app.ui.sidebar.toggle_context();
            app.ui.sidebar.toggle_stats();
            resize(&mut app, 31);
            assert_eq!(app.layout.detail_area.unwrap().right(), app.layout.context_area.unwrap().x);
            app.ui.mode = Mode::Normal;
        }
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn branch_lanes_render_activity_not_coverage() {
        use antty::context::{
            AttributionEvidence, CheckoutTransition, CoverageGap, ObservationEvidence, TransitionReason,
        };
        use ratatui::style::Color;
        let (mut app, base) = context_app("branch-cells");
        let checkout = CheckoutId(app.model.roots[0].path.clone());
        let id = |sequence| ContextId { observer: uuid::Uuid::from_u128(7), sequence };
        let mut batch = ObservationBatch::new(checkout.clone(), 2);
        let mut context = app.model.context_history.contexts[&id(2)].clone();
        context.id = id(3);
        context.first_observed = ts(40);
        context.last_observed = ts(48);
        batch.contexts.push(context);
        for (from, to, earliest, latest) in [(1, 2, 10, 20), (2, 3, 30, 40)] {
            batch.transitions.push(CheckoutTransition {
                checkout: checkout.clone(),
                from: Some(id(from)),
                to: Some(id(to)),
                earliest: ts(earliest),
                latest: ts(latest),
                reason: TransitionReason::HeadChanged,
            });
        }
        batch.gaps.push(CoverageGap { checkout, start: ts(52), end: Some(ts(58)), reason: "paused".into() });
        app.apply_observation(batch);
        for (at, kind, callback) in [
            (1, TouchKind::Write, false),
            (15, TouchKind::Write, true),
            (21, TouchKind::Write, false),
            (35, TouchKind::Write, true),
            (45, TouchKind::Read, false),
            (55, TouchKind::Write, true),
        ] {
            let mut event = app.model.events[0].clone();
            event.rel = "src/auth.rs".into();
            event.start = ts(at);
            event.end = ts(at);
            event.kind = kind;
            if callback {
                event.source = TouchSource::Watcher;
                event.context = EventContext::Uncertain;
                event.observation = Some(ObservationEvidence {
                    observer: id(1).observer,
                    seq: at as u64,
                    received_at: ts(at),
                    captured_at: Some(ts(95)),
                    attribution: AttributionEvidence::TransitionUncertain,
                });
            }
            app.model.push_event(event);
        }
        let mut web = app.model.events[0].clone();
        web.rel = "https://example.org".into();
        web.scope = Scope::WebFetch;
        web.kind = TouchKind::Read;
        app.model.push_event(web);
        let web_event = app.model.events.len() - 1;
        app.model.events[web_event].context = EventContext::Observed(id(1));
        app.rebuild();
        assert!(
            app.rows.iter().position(|r| *r == Row::Section("branches")).unwrap()
                < app.rows.iter().position(|r| *r == Row::Section("participants")).unwrap()
        );
        let file = app.tree.nodes.iter().position(|n| n.name == "auth.rs").unwrap();
        app.reveal(Row::Node(file));
        let size = Rect::new(0, 0, 150, 32);
        app.update_layout(size);
        app.view = View::new(false);
        app.view.origin = ts(0);
        app.view.cursor = ts(70);
        let draw = |app: &App| {
            let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(size.width, size.height)).unwrap();
            t.draw(|f| ui::draw(f, &app.as_ref())).unwrap();
            t.backend().buffer().clone()
        };
        let x = app.layout.gantt_area.x + 1;
        let y = |app: &App| app.layout.gantt_area.y + 3 + (app.ui.selected - app.ui.scroll) as u16;
        let buffer = draw(&app);
        let row = y(&app);
        let marks = |buffer: &ratatui::buffer::Buffer, row| -> String {
            (0..6).map(|i| buffer[(x + i, row)].symbol()).collect()
        };
        assert_eq!(marks(&buffer, row), "█░█?r▒");
        assert_eq!(buffer[(x + 2, row)].fg, buffer[(x + 4, row)].fg, "same branch across context IDs");
        assert_ne!(buffer[(x, row)].fg, buffer[(x + 2, row)].fg);
        let web = app.rows.iter().position(|&row| matches!(row, Row::Node(i) if app.tree.web.contains(&i))).unwrap();
        assert_eq!(buffer[(x, 3 + (web - app.ui.scroll) as u16)].symbol(), "░", "non-file encodings stay unchanged");
        let text: String = ui::detail::detail_lines(&app.as_ref(), &ui::DetailItem::Event(web_event), 120)
            .iter()
            .map(|line| line.to_string() + "\n")
            .collect();
        assert!(text.contains("Observed ref: main"), "non-project events keep their recorded context: {text}");
        let bottom = |app: &App, buffer: &ratatui::buffer::Buffer| -> String {
            let area = app.layout.gantt_area;
            (area.x..area.right()).map(|x| buffer[(x, area.bottom() - 1)].symbol()).collect()
        };
        let hms = |secs| ts(secs).with_timezone(&chrono::Local).format("%H:%M:%S").to_string();
        app.view.cursor = ts(15);
        let readout = bottom(&app, &draw(&app));
        assert!(
            readout.contains(&format!("? switching main → feature {}–{} · {}", hms(10), hms(20), hms(15))),
            "{readout}"
        );
        app.view.cursor = ts(45);
        assert!(
            bottom(&app, &draw(&app)).contains(&format!("feature · {} ", hms(45))),
            "the read cell names its branch"
        );
        app.view.cursor = ts(70);
        assert!(!bottom(&app, &draw(&app)).contains('·'), "no readout for an empty cell");
        app.model.action_filter =
            Some(antty::filter::ActionFilter { actions: [antty::filter::Action::Read].into(), ..Default::default() });
        assert!(screen_at_size(&app, 109, 32).contains("filter:read (F)"), "a narrow status bar keeps the filter");
        app.model.action_filter = None;
        app.ui.no_color = true;
        let mono = draw(&app);
        assert_eq!(marks(&mono, row), "█░█?r▒");
        assert_eq!(mono[(x + 2, row)].fg, Color::Reset);
        app.handle_key(key(KeyCode::Char('b')));
        assert_eq!(app.selected_row(), Some(Row::Node(file)));
        assert!(!app.rows.contains(&Row::Section("branches")));
        assert_eq!(marks(&draw(&app), y(&app)), "████r█");
        app.handle_key(key(KeyCode::Char('b')));
        app.view.zoom_out();
        app.view.zoom_out();
        app.view.origin = ts(0);
        assert_eq!(draw(&app)[(x, y(&app))].symbol(), "≋");
        let main = app.tree.branches.lanes.iter().position(|lane| lane.label(&app.model) == "━ main").unwrap();
        app.reveal(Row::Branch(main));
        app.handle_key(key(KeyCode::Enter));
        let items = ui::detail::resolve_items(&app.as_ref());
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|item| matches!(item, ui::DetailItem::Event(i) if [0, 3].contains(i))));
        assert!(matches!(
            antty::stats::subject_for(&app.model, &app.tree, app.selected_row()).1,
            antty::stats::Subject::All
        ));
        app.model.revision += 1;
        assert!(ui::detail::resolve_items(&app.as_ref()).is_empty(), "stale lane IDs are not resolved");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    fn add_linked_checkout(repo: &std::path::Path, side: &std::path::Path) {
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(repo)
                .args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false"])
                .args(args)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "antty test")
                .env("GIT_AUTHOR_EMAIL", "antty@example.invalid")
                .env("GIT_COMMITTER_NAME", "antty test")
                .env("GIT_COMMITTER_EMAIL", "antty@example.invalid")
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "topic"]);
        git(&["commit", "-qm", "initial", "--allow-empty"]);
        git(&["worktree", "add", "-qb", "main", side.to_str().unwrap()]);
    }

    #[test]
    fn branch_lanes_mark_the_linked_checkout_in_either_root_order() {
        let base = std::env::temp_dir().join(format!("antty-keys-test-branch-marker-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&base).unwrap();
        let base = base.canonicalize().unwrap();
        let repo = base.join("repo");
        let side = base.join("side");
        std::fs::create_dir(&repo).unwrap();
        add_linked_checkout(&repo, &side);
        for root in [&repo, &side] {
            std::fs::create_dir(root.join("nested")).unwrap();
            std::fs::write(root.join("main.rs"), "x\n").unwrap();
        }
        assert!(!antty::git::is_linked_worktree(&repo.join("nested")));
        assert!(antty::git::is_linked_worktree(&side.join("nested")));
        assert!(!antty::git::is_linked_worktree(&base));

        for (first, second) in [(&repo, &side), (&side, &repo)] {
            let mut app = test_app_with_roots(vec![first.clone(), second.clone()], &base.join("state"));
            for (sequence, (path, branch, start, end, kind, tool)) in
                [(&repo, "topic", 1, 1, TouchKind::Read, "read"), (&side, "main", 61, 75, TouchKind::Write, "write")]
                    .into_iter()
                    .enumerate()
            {
                let root = app.model.roots.iter().position(|root| &root.path == path).unwrap();
                let checkout = CheckoutId(path.clone());
                let mut batch = ObservationBatch::new(checkout.clone(), 1);
                batch.contexts.push(CheckoutContext {
                    id: ContextId { observer: uuid::Uuid::from_u128(9), sequence: sequence as u64 },
                    checkout,
                    head: HeadState::Symbolic { full_ref: format!("refs/heads/{branch}"), commit: None },
                    first_observed: ts(0),
                    last_observed: ts(80),
                });
                app.model.install_observation(&batch);
                app.model.push_event(FileEvent {
                    who: Model::YOU,
                    rel: "main.rs".into(),
                    scope: Scope::Project(root),
                    kind,
                    source: TouchSource::Tool(tool.into()),
                    start: ts(start),
                    end: ts(end),
                    tool_call_id: None,
                    detail: EventDetail::None,
                    context: EventContext::Unknown,
                    time_evidence: TimeEvidence::Recorded,
                    content: None,
                    observation: None,
                    rename: None,
                    unavailable_author: None,
                });
            }
            app.rebuild();
            select_file(&mut app, "main.rs");
            let size = Rect::new(0, 0, 150, 40);
            app.update_layout(size);
            app.view = View::new(false);
            app.view.origin = ts(0);
            app.view.cursor = ts(61);
            let buffer = render_buffer(&app, size.width, size.height);
            let area = app.layout.gantt_area;
            let x = area.x + 1;
            let y = area.y + 3 + (app.ui.selected - app.ui.scroll) as u16;
            assert_eq!(buffer[(x, y)].symbol(), "r", "main checkout on topic, launched from {first:?}");
            assert!(buffer[(x, y)].modifier.contains(Modifier::REVERSED), "reads render as filled cells");
            assert!(
                !buffer[(x, y)].modifier.contains(Modifier::UNDERLINED),
                "main checkout on topic, launched from {first:?}"
            );
            for col in [x + 6, x + 7] {
                let cell = &buffer[(col, y)];
                assert_eq!(cell.symbol(), "█", "linked checkout on main, launched from {first:?}");
                assert!(
                    cell.modifier.contains(Modifier::UNDERLINED),
                    "linked checkout on main, launched from {first:?}"
                );
                assert_eq!(cell.underline_color, Color::White, "linked checkout on main, launched from {first:?}");
            }
            let readout = |buffer: &ratatui::buffer::Buffer| -> String {
                (area.x..area.right()).map(|x| buffer[(x, area.bottom() - 1)].symbol()).collect()
            };
            let linked = readout(&buffer);
            assert!(linked.contains("main ⎇ linked: side"), "{linked}");
            if first == &repo {
                // `--show-output` exposes the actual normal-view frame for visual review.
                print!("{}", buffer_text(&buffer));
            }
            app.view.cursor = ts(1);
            let main = readout(&render_buffer(&app, size.width, size.height));
            assert!(main.contains("topic ·") && !main.contains('⎇'), "{main}");
            app.ui.expand.show_branches = false;
            app.rebuild();
            select_file(&mut app, "main.rs");
            let buffer = render_buffer(&app, size.width, size.height);
            let y = area.y + 3 + (app.ui.selected - app.ui.scroll) as u16;
            let read = &buffer[(x, y)];
            assert_eq!(read.symbol(), "r", "lanes off: {}", buffer_text(&buffer));
            assert!(read.modifier.contains(Modifier::REVERSED), "lanes-off reads render as filled cells");
            assert_ne!(read.fg, Color::Reset, "lanes-off reads fill with the participant colour");
            app.ui.expand.show_branches = true;
            app.rebuild();
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn branch_lanes_group_worktrees_and_reveal_overflow_by_key() {
        let (mut app, base) = context_app("branch-worktrees");
        let repo = &app.model.roots[0].path;
        let side = repo.parent().unwrap().join("side");
        add_linked_checkout(repo, &side);
        app.model.roots.push(antty::model::ProjectRoot {
            label: "side".into(),
            path: side.clone(),
            aliases: Vec::new(),
        });
        app.linked_worktrees = crate::linked_worktrees(&app.model);
        antty::disk::list_now(&mut app.model);
        let checkout = CheckoutId(side);
        let mut batch = ObservationBatch::new(checkout.clone(), 1);
        for i in 0..9 {
            let name = if i == 0 { "main".into() } else { format!("side-{i}") };
            let first = if i == 0 { 0 } else { 100 + i * 20 };
            let last = if i == 0 { 79 } else { first + 9 };
            batch.contexts.push(CheckoutContext {
                id: ContextId { observer: uuid::Uuid::from_u128(8), sequence: i as u64 },
                checkout: checkout.clone(),
                head: HeadState::Symbolic { full_ref: format!("refs/heads/{name}"), commit: None },
                first_observed: ts(first),
                last_observed: ts(last),
            });
        }
        app.apply_observation(batch);
        for (start, end) in [(1, 1), (61, 75)].into_iter().chain((1..9).map(|i| (101 + i * 20, 101 + i * 20))) {
            let mut event = app.model.events[0].clone();
            event.scope = Scope::Project(1);
            event.start = ts(start);
            event.end = ts(end);
            app.model.push_event(event);
        }
        let mut unknown = app.model.events[0].clone();
        unknown.rel = "side-only.rs".into();
        unknown.scope = Scope::Project(1);
        unknown.start = ts(90);
        unknown.end = ts(90);
        app.model.push_event(unknown);
        let unknown = app.model.events.len() - 1;
        app.rebuild();
        let text: String = ui::detail::detail_lines(&app.as_ref(), &ui::DetailItem::Event(unknown), 120)
            .iter()
            .map(|line| line.to_string())
            .collect();
        assert!(text.contains("? unknown ⎇ linked: side"), "unassigned work keeps its checkout: {text}");
        assert_eq!(app.tree.branches.named_count(), 10);
        assert!(app.rows.contains(&Row::BranchFold));
        assert!(app.rows.contains(&Row::Branch(10)), "Unassigned stays visible");
        app.land_on(Some(Row::BranchFold));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.selected_row(), Some(Row::Branch(6)));
        app.land_on(Some(Row::Section("branches")));
        app.fold(false, false);
        assert!(app.rows.contains(&Row::BranchFold));
        let sessions_folded = app.ui.fold_sessions;
        assert!(app.search_step("side-8", true, 1));
        assert_eq!(app.ui.fold_sessions, sessions_folded);
        let branch = app.selected_branch_key(app.selected_row());
        app.rebuild();
        assert_eq!(app.selected_branch_key(app.selected_row()), branch);

        select_file(&mut app, "main.rs");
        let size = Rect::new(0, 0, 150, 40);
        app.update_layout(size);
        app.view = View::new(false);
        app.view.origin = ts(0);
        let draw = |app: &App| render_buffer(app, size.width, size.height);
        let x = app.layout.gantt_area.x + 1;
        let y = (app.ui.selected - app.ui.scroll) as u16 + 3;
        let merged = draw(&app);
        assert_eq!(merged[(x, y)].symbol(), "≋", "same named lane, different roots");
        assert!(!merged[(x, y)].modifier.contains(Modifier::UNDERLINED));
        for col in [x + 6, x + 7] {
            let cell = &merged[(col, y)];
            assert_eq!(cell.symbol(), "█");
            assert!(cell.modifier.contains(Modifier::UNDERLINED));
        }
        assert!(buffer_text(&merged).contains("main.rs · disk: repo · work: repo,side"), "both checkout labels fit");
        app.view.cursor = ts(65);
        let (area, buffer) = (app.layout.gantt_area, draw(&app));
        let readout: String = (area.x..area.right()).map(|x| buffer[(x, area.bottom() - 1)].symbol()).collect();
        assert!(readout.contains("main ⎇ linked: side"), "the readout names the linked worktree: {readout}");
        app.view.origin = ts(70);
        let panned = draw(&app);
        assert_eq!(panned[(x, y)].symbol(), "█");
        assert!(panned[(x, y)].modifier.contains(Modifier::UNDERLINED), "a linked run stays underlined after panning");

        let main = app.tree.branches.lanes.iter().position(|l| l.label(&app.model) == "━ main").unwrap();
        assert_eq!(main, 0, "the default branch leads the band");
        app.reveal(Row::Branch(main));
        app.target = 1;
        app.toggle_files_view();
        let selected = app.selected_row().unwrap();
        assert_eq!(tree::row_label(&app.model, &app.tree, selected), "━ side:main");
        app.toggle_files_view();
        assert_eq!(tree::row_label(&app.model, &app.tree, app.selected_row().unwrap()), "━ main");
        app.target = 0;
        command(&mut app, "scope ref feature");
        assert_eq!(app.tree.branches.hidden, 10);
        assert_eq!(app.projection.outside, 11, "events and distinct hidden lanes are different counts");
        assert_eq!(app.selected_row(), Some(Row::Section("branches")));
        app.spec.activity = ActivityScope::Context(ContextId { observer: uuid::Uuid::nil(), sequence: 99 });
        app.rebuild();
        assert!(app.tree.branches.lanes.is_empty());
        assert_eq!(app.tree.branches.hidden, 11);
        assert_eq!(app.selected_row(), Some(Row::Section("participants")));
        assert!(screen_at_size(&app, 150, 40).contains("lanes 11"));
        assert!(!app.branch_hint_shown, "empty scope is not missing evidence");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn branch_hint_waits_for_loading_and_does_not_replace_errors() {
        let (mut app, base) = context_app("branch-hint");
        app.model.context_history = Default::default();
        app.model.revision += 1;
        app.ui.loading = Some((0, 1));
        app.rebuild();
        assert!(!app.rows.contains(&Row::Section("branches")));
        assert!(app.ui.flash.is_none());
        app.ui.loading = None;
        app.rebuild();
        assert!(app.ui.flash.is_none(), "wait for the reflog worker too");
        app.handle_message(crate::Msg::Reflogs(vec![Default::default()]));
        app.ui.status_extra = Some("loading error".into());
        app.rebuild();
        assert_eq!(app.ui.status_extra.as_deref(), Some("loading error"));
        assert!(app.ui.flash.is_none());
        app.ui.status_extra = None;
        app.rebuild();
        assert_eq!(app.ui.flash.as_deref(), Some("branch lanes need recorded checkout context"));
        app.ui.flash = None;
        app.rebuild();
        assert!(app.ui.flash.is_none());
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn non_git_projects_get_participant_bars_and_no_hint() {
        let (mut app, base) = context_app("branch-non-git");
        for c in app.model.context_history.contexts.values_mut() {
            c.head = HeadState::NonGit;
        }
        app.model.revision += 1;
        app.ui.loading = None;
        app.rebuild();
        assert!(!app.rows.contains(&Row::Section("branches")), "no band without a Git HEAD");
        assert!(app.ui.flash.is_none(), "recorded non-Git context is not missing context");
        select_file(&mut app, "main.rs");
        let size = Rect::new(0, 0, 150, 32);
        app.update_layout(size);
        app.view = View::new(false);
        app.view.origin = ts(0);
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(size.width, size.height)).unwrap();
        t.draw(|f| ui::draw(f, &app.as_ref())).unwrap();
        let y = app.layout.gantt_area.y + 3 + (app.ui.selected - app.ui.scroll) as u16;
        assert_eq!(t.backend().buffer()[(app.layout.gantt_area.x + 1, y)].symbol(), "█", "plain write bar, not ?");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    fn row(buffer: &Buffer, area: Rect, y: u16) -> String {
        (area.x..area.right()).map(|x| buffer[(x, y)].symbol()).collect()
    }

    fn text(buffer: &Buffer, area: Rect) -> String {
        (area.y..area.bottom()).map(|y| row(buffer, area, y) + "\n").collect()
    }

    fn token<'a>(buffer: &'a Buffer, area: Rect, needle: &str) -> Option<(u16, Vec<&'a Cell>)> {
        for y in area.y..area.bottom() {
            let line = row(buffer, area, y);
            if let Some(offset) = line.find(needle) {
                let x = area.x + line[..offset].chars().count() as u16;
                return Some((y, (x..x + needle.chars().count() as u16).map(|x| &buffer[(x, y)]).collect()));
            }
        }
        None
    }

    #[track_caller]
    fn check(buffer: &Buffer, area: Rect, needle: &str, fg: Color, bold: bool, bg: Option<Color>) -> u16 {
        let (y, cells) =
            token(buffer, area, needle).unwrap_or_else(|| panic!("Missing {needle:?}:\n{}", text(buffer, area)));
        for cell in cells {
            assert_eq!(cell.fg, fg, "{needle:?}");
            assert_eq!(cell.modifier.contains(Modifier::BOLD), bold, "{needle:?}");
            if let Some(bg) = bg {
                assert_eq!(cell.bg, bg, "{needle:?}");
            }
        }
        y
    }

    fn check_context_branch(
        buffer: &Buffer,
        area: Rect,
        (prefix, branch, suffix): (&str, &str, &str),
        fg: Color,
        bold: bool,
    ) -> u16 {
        let needle = format!("{prefix}{branch}{suffix}");
        let (y, cells) =
            token(buffer, area, &needle).unwrap_or_else(|| panic!("Missing {needle:?}:\n{}", text(buffer, area)));
        let start = prefix.chars().count();
        let name = start..start + branch.chars().count();
        for (x, cell) in cells.into_iter().enumerate() {
            let named = name.contains(&x);
            assert_eq!(cell.fg, if named { fg } else { Color::Reset }, "{needle:?} at {x}");
            assert_eq!(cell.modifier.contains(Modifier::BOLD), named && bold, "{needle:?} at {x}");
        }
        y
    }

    fn context_frame(app: &mut App) -> Buffer {
        let size = Rect::new(0, 0, 150, 32);
        app.update_layout(size);
        render_buffer(app, size.width, size.height)
    }

    fn context_inner(app: &App) -> Rect {
        app.layout.context_area.unwrap().inner(ratatui::layout::Margin::new(1, 1))
    }

    fn context_lane_fg(app: &App, buffer: &Buffer, event: usize) -> Color {
        let lane = app.tree.branches.lane_of(event).unwrap();
        let row = app.rows.iter().position(|&row| row == Row::Branch(lane)).unwrap();
        assert_ne!(row, app.ui.selected);
        let tree = app.layout.tree_area;
        let cell = &buffer[(tree.x + 1, tree.y + 3 + (row - app.ui.scroll) as u16)];
        assert_eq!(cell.symbol(), "━", "expected a visible, named lane");
        assert_ne!(cell.fg, Color::Reset);
        cell.fg
    }

    #[test]
    fn context_detail_follows_selected_observation() {
        use antty::context::{
            AttributionEvidence, CheckoutTransition, CoverageGap, ObservationEvidence, Oid, TransitionReason,
        };
        use antty::tui::{HIGHLIGHT_FG, SELECTED_BG};

        let (mut app, base) = context_app("panel-event");
        let checkout = CheckoutId(app.model.roots[0].path.clone());
        let mut batch = ObservationBatch::new(checkout.clone(), 1);
        let id = |sequence| Some(ContextId { observer: uuid::Uuid::from_u128(7), sequence });
        batch.transitions.push(CheckoutTransition {
            checkout: checkout.clone(),
            from: id(1),
            to: id(2),
            earliest: ts(10),
            latest: ts(20),
            reason: TransitionReason::HeadChanged,
        });
        app.model.install_observation(&batch);
        app.model.events[0].context = EventContext::Observed(id(1).unwrap());
        let mut event = app.model.events[0].clone();
        event.start = ts(15);
        event.end = ts(15);
        event.context = EventContext::Uncertain;
        event.source = TouchSource::Watcher;
        event.detail = EventDetail::Diff("@@ range @@\n-old\n+new".into());
        event.observation = Some(ObservationEvidence {
            observer: uuid::Uuid::from_u128(7),
            seq: 9,
            received_at: ts(15),
            captured_at: Some(ts(25)),
            attribution: AttributionEvidence::TransitionUncertain,
        });
        app.model.push_event(event);
        app.rebuild();
        app.ui.sidebar = ui::Sidebar::Off;
        command(&mut app, "context");
        let time = |secs| ts(secs).with_timezone(&chrono::Local).format("%H:%M:%S").to_string();
        select_file(&mut app, "main.rs");
        let live = context_frame(&mut app);
        let context = context_inner(&app);
        let main_fg = context_lane_fg(&app, &live, 0);
        let feature_fg = context_lane_fg(&app, &live, 1);
        check(&live, context, "main.rs", Color::Reset, false, None);
        check_context_branch(&live, context, (&format!("{}  ", time(2)), "main", "  you  write"), main_fg, false);
        check(&live, context, "? switching", Color::Reset, false, None);
        select_file(&mut app, "feat.rs");
        let live = context_frame(&mut app);
        check_context_branch(
            &live,
            context,
            (&format!("{}  ", time(22)), "feature", "  you  write"),
            feature_fg,
            false,
        );
        select_file(&mut app, "shared.rs");
        let live = context_frame(&mut app);
        check(&live, context, &format!("{}  ? unknown  you  write", time(51)), Color::Reset, false, None);

        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Enter));
        app.ui.detail_selected = 0;
        assert!(matches!(
            ui::detail::resolve_items(&app.as_ref()).as_slice(),
            [ui::DetailItem::Event(_), ui::DetailItem::Event(_)]
        ));
        let uncertain = context_frame(&mut app);
        let context = context_inner(&app);
        let overlay = app.layout.detail_area.unwrap();
        let body = ui::detail::text_area(overlay);
        let list = Rect::new(overlay.x + 1, body.y, body.x - overlay.x - 2, body.height);
        assert_eq!(check(&uncertain, context, "░ Branch uncertain", Color::Reset, false, None), context.y);
        let path = token(&uncertain, context, "main.rs").unwrap().0;
        assert!(path > context.y);
        let from = check_context_branch(
            &uncertain,
            context,
            (&format!("{} ", time(10)), "main", " last seen"),
            main_fg,
            false,
        );
        let marker = check(&uncertain, context, &format!("● {} change reported", time(15)), Color::Reset, false, None);
        let to = check_context_branch(
            &uncertain,
            context,
            (&format!("{} ", time(20)), "feature", " first seen"),
            feature_fg,
            false,
        );
        let captured =
            check(&uncertain, context, &format!("{} file contents read", time(25)), Color::Reset, false, None);
        assert!(path < from && from < marker && marker < to && to < captured);
        check(&uncertain, context, "No reliable baseline", Color::Reset, false, None);
        let from = check(&uncertain, body, "Branch switch", Color::Reset, false, None);
        let switch_row = Rect::new(body.x, from, body.width, 1);
        check(&uncertain, switch_row, "main", main_fg, false, None);
        check(&uncertain, switch_row, " → ", Color::Reset, false, None);
        check(&uncertain, switch_row, "feature", feature_fg, true, None);
        check(&uncertain, body, "@@ range @@", Color::Cyan, false, None);
        check(&uncertain, body, "-old", Color::Red, false, None);
        check(&uncertain, body, "+new", Color::Green, false, None);
        assert!(!text(&uncertain, list).contains("Branch switch"));
        check_context_branch(&uncertain, list, (&format!("{}  ", time(1)), "main", "  "), main_fg, false);

        app.handle_key(key(KeyCode::Char('j')));
        let observed = context_frame(&mut app);
        let header = ("━ Branch at event: ", "main", "");
        assert_eq!(check_context_branch(&observed, context, header, main_fg, true), context.y);
        let event_row = Rect::new(list.x, list.y + 1, list.width, 1);
        check(&observed, event_row, "main", main_fg, true, Some(SELECTED_BG));
        check(&observed, event_row, "main.rs", HIGHLIGHT_FG, true, Some(SELECTED_BG));
        let headline = Rect::new(body.x, body.y, body.width, 1);
        check(&observed, headline, "main", main_fg, false, None);
        check(&observed, body, "main.rs", Color::Reset, false, None);
        check_context_branch(&observed, body, ("Observed ref: ", "main", ""), main_fg, false);
        app.ui.no_color = true;
        let mono = context_frame(&mut app);
        assert_eq!(text(&mono, context), text(&observed, context));
        check_context_branch(&mono, context, header, Color::Reset, true);
        assert_eq!(text(&mono, list), text(&observed, list));
        check(&mono, event_row, "main", Color::Reset, true, Some(Color::Reset));
        check_context_branch(&mono, body, ("Observed ref: ", "main", ""), Color::Reset, false);
        app.ui.no_color = false;
        assert!(!text(&observed, context).contains("Observed main"));
        assert!(!text(&observed, context).contains("file contents read"));
        assert!(!text(&observed, body).contains("Branch switch"));
        app.handle_key(key(KeyCode::Enter));
        let diff = context_frame(&mut app);
        let rail = context_inner(&app);
        assert_eq!(check_context_branch(&diff, rail, header, main_fg, true), rail.y);
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Char('k')));

        let heads = &mut app.model.context_history.contexts;
        let feature = heads[&id(2).unwrap()].head.clone();
        heads.get_mut(&id(2).unwrap()).unwrap().head =
            HeadState::Symbolic { full_ref: "refs/heads/main".into(), commit: Oid::parse(&"a".repeat(40)) };
        app.model.revision += 1;
        app.rebuild();
        let same_ref = context_frame(&mut app);
        assert!(!text(&same_ref, body).contains("Branch switch"));
        assert!(text(&same_ref, context).contains("main first seen"));

        app.model.context_history.contexts.get_mut(&id(2).unwrap()).unwrap().head =
            HeadState::Symbolic { full_ref: "refs/tags/main".into(), commit: None };
        app.model.revision += 1;
        app.rebuild();
        let other_ref = context_frame(&mut app);
        check(&other_ref, context, &format!("{} refs/tags/main", time(20)), Color::Reset, false, None);

        let long = "界".repeat(40);
        app.model.context_history.contexts.get_mut(&id(2).unwrap()).unwrap().head =
            HeadState::Symbolic { full_ref: format!("refs/heads/{long}"), commit: None };
        app.model.revision += 1;
        app.rebuild();
        app.handle_key(key(KeyCode::Char('q')));
        let normal = context_frame(&mut app);
        let long_fg = context_lane_fg(&app, &normal, 1);
        app.handle_key(key(KeyCode::Enter));
        app.ui.detail_selected = 0;
        let wrapped = context_frame(&mut app);
        let glyphs: Vec<_> = (body.y..body.bottom())
            .flat_map(|y| (body.x..body.right()).map(move |x| (x, y)))
            .filter(|&pos| wrapped[pos].symbol() == "界")
            .collect();
        assert_eq!(glyphs.len(), 40);
        assert_ne!(glyphs.first().unwrap().1, glyphs.last().unwrap().1);
        for pos in glyphs {
            assert_eq!(wrapped[pos].fg, long_fg);
            assert!(wrapped[pos].modifier.contains(Modifier::BOLD));
        }

        app.model.context_history.contexts.get_mut(&id(2).unwrap()).unwrap().head = feature;
        app.handle_key(key(KeyCode::Char('q')));
        history_at(&mut app, 5);
        let historical = context_frame(&mut app);
        let rail = context_inner(&app);
        check_context_branch(&historical, rail, ("━ Observed ", "main", ""), main_fg, false);
        app.reveal(Row::ContextLane);
        app.handle_key(key(KeyCode::Enter));
        let coverage = context_frame(&mut app);
        let rail = context_inner(&app);
        check(&coverage, rail, "━ Observed coverage", Color::Reset, false, None);
        check_context_branch(&coverage, rail, ("observed ", "main", " · unborn HEAD"), main_fg, false);
        let overlay = app.layout.detail_area.unwrap();
        let coverage_body = ui::detail::text_area(overlay);
        let coverage_list =
            Rect::new(overlay.x + 1, coverage_body.y, coverage_body.x - overlay.x - 2, coverage_body.height);
        let y = token(&coverage, coverage_list, "main · unborn HEAD").unwrap().0;
        let coverage_list = Rect::new(coverage_list.x, y, coverage_list.width, 1);
        check(&coverage, coverage_list, "main", main_fg, true, Some(SELECTED_BG));
        check_context_branch(&coverage, coverage_body, ("observed ", "main", " · unborn HEAD"), main_fg, false);
        app.handle_key(key(KeyCode::Char('q')));

        history_at(&mut app, 15);
        app.ui.selected = app.rows.iter().position(|r| *r == Row::ContextLane).unwrap();
        app.handle_key(key(KeyCode::Enter));
        let lane = context_frame(&mut app);
        let overlay = app.layout.detail_area.unwrap();
        let lane_body = ui::detail::text_area(overlay);
        let lane_list = Rect::new(overlay.x + 1, lane_body.y, lane_body.x - overlay.x - 2, lane_body.height);
        let switch_y = token(&lane, lane_list, "Branch switch").unwrap().0;
        let lane_list = Rect::new(lane_list.x, switch_y, lane_list.width, 1);
        check(&lane, lane_list, "main", main_fg, false, Some(SELECTED_BG));
        check(&lane, lane_list, " → ", HIGHLIGHT_FG, false, Some(SELECTED_BG));
        check(&lane, lane_list, "feature", feature_fg, true, Some(SELECTED_BG));
        assert_eq!(check(&lane, lane_body, "Branch switch", Color::Reset, false, None), lane_body.y);
        let switch_row = Rect::new(lane_body.x, lane_body.y, lane_body.width, 1);
        check(&lane, switch_row, "main", main_fg, false, None);
        check(&lane, switch_row, " → ", Color::Reset, false, None);
        check(&lane, switch_row, "feature", feature_fg, true, None);

        app.handle_key(key(KeyCode::Char('q')));
        command(&mut app, "history off");
        let mut gap = ObservationBatch::new(checkout.clone(), 2);
        gap.gaps.push(CoverageGap { checkout, start: ts(12), end: Some(ts(18)), reason: "observer paused".into() });
        app.model.install_observation(&gap);
        app.rebuild();
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Enter));
        app.ui.detail_selected = 0;
        let covered_by_gap = context_frame(&mut app);
        assert_eq!(check(&covered_by_gap, context, "░ Branch uncertain", Color::Reset, false, None), context.y);
        assert!(text(&covered_by_gap, context).contains("Coverage gap"));
        assert!(!text(&covered_by_gap, body).contains("Branch switch"));
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn context_branch_colours_follow_worktree_lanes() {
        let (mut app, base) = context_app("panel-worktrees");
        let side = app.model.roots[0].path.parent().unwrap().join("side");
        add_linked_checkout(&app.model.roots[0].path, &side);
        std::fs::write(side.join("main.rs"), "x\n").unwrap();
        app.model.roots.push(antty::model::ProjectRoot {
            label: "side".into(),
            path: side.clone(),
            aliases: Vec::new(),
        });
        app.linked_worktrees = crate::linked_worktrees(&app.model);
        antty::disk::list_now(&mut app.model);
        let primary_id = ContextId { observer: uuid::Uuid::from_u128(7), sequence: 1 };
        let linked_id = ContextId { observer: uuid::Uuid::from_u128(8), sequence: 1 };
        app.model.events[0].context = EventContext::Observed(primary_id);
        let checkout = CheckoutId(side);
        let mut batch = ObservationBatch::new(checkout.clone(), 1);
        batch.contexts.push(CheckoutContext {
            id: linked_id,
            checkout,
            head: HeadState::Symbolic { full_ref: "refs/heads/main".into(), commit: None },
            first_observed: ts(60),
            last_observed: ts(70),
        });
        app.model.install_observation(&batch);
        let mut linked = app.model.events[0].clone();
        linked.scope = Scope::Project(1);
        linked.context = EventContext::Observed(linked_id);
        linked.start = ts(61);
        linked.end = ts(62);
        let linked_event = app.model.events.len();
        app.model.push_event(linked);
        app.rebuild();
        app.ui.sidebar = ui::Sidebar::Off;
        command(&mut app, "context");
        select_file(&mut app, "main.rs");
        let time = |secs| format!("{}  ", ts(secs).with_timezone(&chrono::Local).format("%H:%M:%S"));
        let primary = time(2);
        let linked = time(62);
        let observations = [(0, primary.as_str(), "  you  write"), (linked_event, linked.as_str(), " ⎇ linked: side")];
        let merged = context_frame(&mut app);
        let rail = context_inner(&app);
        for (event, prefix, suffix) in observations {
            check_context_branch(&merged, rail, (prefix, "main", suffix), context_lane_fg(&app, &merged, event), false);
        }

        app.toggle_files_view();
        for (event, prefix, suffix) in observations {
            let Scope::Project(root) = app.model.events[event].scope else { unreachable!() };
            let node = app
                .tree
                .nodes
                .iter()
                .position(|node| {
                    matches!(&node.key,
                        NodeKey::File { owner: tree::FileOwner::Checkout(checkout), rel, .. }
                            if checkout.0 == app.model.roots[root].path && rel == std::path::Path::new("main.rs")
                    )
                })
                .unwrap();
            app.reveal(Row::Node(node));
            let separate = context_frame(&mut app);
            let rail = context_inner(&app);
            let fg = context_lane_fg(&app, &separate, event);
            check_context_branch(&separate, rail, (prefix, "main", suffix), fg, false);
            app.handle_key(key(KeyCode::Enter));
            let detail = context_frame(&mut app);
            check_context_branch(&detail, context_inner(&app), ("━ Branch at event: ", "main", ""), fg, true);
            let overlay = app.layout.detail_area.unwrap();
            let body = ui::detail::text_area(overlay);
            let list = Rect::new(overlay.x + 1, body.y, body.x - overlay.x - 2, body.height);
            check(&detail, list, "main", fg, true, Some(antty::tui::SELECTED_BG));
            check_context_branch(&detail, body, ("Observed ref: ", "main", ""), fg, false);
            if root == 1 {
                check(&detail, body, "linked: side", Color::Reset, false, None);
            }
            app.handle_key(key(KeyCode::Char('q')));
        }
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn context_scope_pickers_draw_branches_in_their_lane_colours() {
        let (mut app, base) = context_app("picker-branch-colours");
        for (event, sequence) in [(0, 1), (1, 2)] {
            app.model.events[event].context =
                EventContext::Observed(ContextId { observer: uuid::Uuid::from_u128(7), sequence });
        }
        app.rebuild();
        app.ui.sidebar = ui::Sidebar::Off;
        let timeline = context_frame(&mut app);
        let lanes = [(0, "main"), (1, "feature")].map(|(event, name)| (name, context_lane_fg(&app, &timeline, event)));
        assert_ne!(lanes[0].1, lanes[1].1, "two lanes, two colours");
        let full = Rect::new(0, 0, 150, 32);

        command(&mut app, "scope");
        let picker = context_frame(&mut app);
        for (name, fg) in lanes {
            check_context_branch(&picker, app.layout.picker_area, ("▸ ", name, ""), fg, false);
        }
        app.handle_key(key(KeyCode::Esc));

        // The same picker inside Git actions: menu row 3 is "Filter recorded activity…".
        for code in [KeyCode::Char(';'), KeyCode::Char('g'), KeyCode::Char('j'), KeyCode::Char('j'), KeyCode::Enter] {
            app.handle_key(key(code));
        }
        let draft = context_frame(&mut app);
        assert!(text(&draft, full).contains("Filter recorded activity"), "{}", text(&draft, full));
        for (name, fg) in lanes {
            check_context_branch(&draft, full, ("▸ ", name, " · "), fg, false);
        }
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn restricted_view_bands_the_status_bar_and_accents_the_last_applied_pill() {
        use antty::tui::{APPLIED_BG, BAND_BG, PILL_BG};
        let (mut app, base) = context_app("strip-pills");
        let size = Rect::new(0, 0, 150, 32);
        let status_bg = |app: &mut App| {
            app.update_layout(size);
            let buffer = render_buffer(app, size.width, size.height);
            buffer[(0, size.height - 1)].bg
        };
        assert_eq!(status_bg(&mut app), Color::Reset, "the default view has no band");

        command(&mut app, "scope ref feature");
        let buffer = context_frame(&mut app);
        let strip = app.layout.strip_area.unwrap();
        let (_, scope) = token(&buffer, strip, " scope repo feature ").unwrap();
        assert!(scope.iter().all(|cell| cell.bg == APPLIED_BG && cell.modifier.contains(Modifier::BOLD)));
        let (_, checkout) = token(&buffer, strip, " checkout repo ").unwrap();
        assert!(checkout.iter().all(|cell| cell.bg == PILL_BG && !cell.modifier.contains(Modifier::BOLD)));
        assert_eq!(status_bg(&mut app), BAND_BG);

        command(&mut app, &format!("history at {}", ts(25).to_rfc3339()));
        let buffer = context_frame(&mut app);
        let strip = app.layout.strip_area.unwrap();
        let (_, scope) = token(&buffer, strip, " scope repo feature ").unwrap();
        assert!(scope.iter().all(|cell| cell.bg == PILL_BG), "the scope is no longer the latest change");
        let (_, history) = token(&buffer, strip, " repo @ ").unwrap();
        assert!(history.iter().all(|cell| cell.bg == APPLIED_BG), "history was applied last");

        app.update_layout(Rect::new(0, 0, 80, 24));
        let buffer = render_buffer(&app, 80, 24);
        let strip = app.layout.strip_area.unwrap();
        let first = Rect { height: 1, ..strip };
        assert!(token(&buffer, first, " history repo @ ").is_some());
        assert!(token(&buffer, first, " scope repo feature ").is_some());
        assert!(token(&buffer, first, "read-only · unborn HEAD").is_some());

        // Between two intervals across a recorded switch the compact pill still says it is uncertain.
        install_fixture_head_transition(&mut app);
        command(&mut app, &format!("history at {}", ts(15).to_rfc3339()));
        app.update_layout(Rect::new(0, 0, 80, 24));
        let buffer = render_buffer(&app, 80, 24);
        let strip = app.layout.strip_area.unwrap();
        let first = Rect { height: 1, ..strip };
        assert!(token(&buffer, first, " · read-only · checkout changing ").is_some());
        assert!(token(&buffer, first, " scope repo feature ").is_some());

        command(&mut app, "history off");
        command(&mut app, "scope all");
        assert_eq!(status_bg(&mut app), Color::Reset, "back to the default view, no band");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    fn install_fixture_head_contexts(app: &mut App) {
        let checkout = CheckoutId(app.model.roots[0].path.clone());
        let mut batch = ObservationBatch::new(checkout.clone(), 1);
        for (sequence, name, first, last) in [(1, "main", 0, 10), (2, "feature", 20, 30)] {
            batch.contexts.push(CheckoutContext {
                id: ContextId { observer: uuid::Uuid::from_u128(7), sequence },
                checkout: checkout.clone(),
                head: HeadState::Symbolic { full_ref: format!("refs/heads/{name}"), commit: None },
                first_observed: ts(first),
                last_observed: ts(last),
            });
        }
        app.model.install_observation(&batch);
    }

    fn install_fixture_head_transition(app: &mut App) {
        let checkout = CheckoutId(app.model.roots[0].path.clone());
        let ctx = |sequence| ContextId { observer: uuid::Uuid::from_u128(7), sequence };
        let mut batch = ObservationBatch::new(checkout.clone(), 2);
        batch.transitions.push(antty::context::CheckoutTransition {
            checkout,
            from: Some(ctx(1)),
            to: Some(ctx(2)),
            earliest: ts(10),
            latest: ts(20),
            reason: antty::context::TransitionReason::HeadChanged,
        });
        app.model.install_observation(&batch);
        app.rebuild();
    }

    #[test]
    fn restricted_view_keeps_uncertain_history_and_scope_readable_with_two_checkouts() {
        let base = std::env::temp_dir().join(format!("antty-keys-test-two-checkout-strip-{}", std::process::id()));
        let roots = ["repo", "side"]
            .map(|name| {
                let root = base.join(name);
                std::fs::create_dir_all(&root).unwrap();
                root.canonicalize().unwrap()
            })
            .to_vec();
        let mut app = test_app_with_roots(roots, &base.join("state"));
        install_fixture_head_contexts(&mut app);
        install_fixture_head_transition(&mut app);
        command(&mut app, "scope ref feature");
        command(&mut app, &format!("history at {}", ts(15).to_rfc3339()));

        app.update_layout(Rect::new(0, 0, 60, 24));
        let buffer = render_buffer(&app, 60, 24);
        let shown = text(&buffer, Rect { height: 1, ..app.layout.strip_area.unwrap() });
        let time = ts(15).with_timezone(&chrono::Local).format("%H:%M:%S").to_string();
        assert!(shown.contains(&format!("history {time} · read-only · uncertain")), "{shown}");
        assert!(shown.contains(" scope feature "), "{shown}");

        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn restricted_view_keeps_all_pills_readable_at_60_columns() {
        use antty::filter::{Action, ActionFilter};
        let (mut app, base) = context_app("narrow-restriction-pills");
        let size = Rect::new(0, 0, 60, 24);
        let pills = |app: &mut App| {
            app.update_layout(size);
            let buffer = render_buffer(app, size.width, size.height);
            text(&buffer, Rect { height: 1, ..app.layout.strip_area.unwrap() })
        };

        install_fixture_head_transition(&mut app);
        command(&mut app, "scope ref feature");
        command(&mut app, &format!("history at {}", ts(15).to_rfc3339()));
        let shown = pills(&mut app);
        assert!(shown.contains("read-only · uncertain") && shown.contains(" scope feature "), "{shown}");

        command(&mut app, "history off");
        let checkout = CheckoutId(app.model.roots[0].path.clone());
        app.spec.activity = ActivityScope::ObservedRef {
            checkout: checkout.clone(),
            full_ref: format!("refs/heads/feat/{}-end", "very-long-".repeat(4)),
        };
        let oid = antty::context::Oid::parse(&"b".repeat(40)).unwrap();
        app.spec.source = TreeSource::Pinned { checkout, commit: oid.clone(), tree: oid, label: "main".into() };
        let mut filter = ActionFilter::default();
        filter.actions.insert(Action::Write);
        app.model.action_filter = Some(filter);
        app.rebuild();
        let shown = pills(&mut app);
        assert!(
            shown.contains(" checkout repo ") && shown.contains(" tree main ") && shown.contains(" filter write "),
            "{shown}"
        );
        let scope = shown.split_once(" scope ").unwrap().1.split_once("  tree ").unwrap().0;
        assert!(scope.contains('…') && scope.trim_end().ends_with("-end"), "{shown}");

        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn long_target_checkout_keeps_its_suffix_in_the_status_and_prompt() {
        let base = std::env::temp_dir().join(format!("antty-keys-test-target-label-{}", uuid::Uuid::new_v4()));
        let first = base.join("repo");
        let second = base.join("checkout-with-a-very-long-label-review");
        for root in [&first, &second] {
            std::fs::create_dir_all(root).unwrap();
        }
        let roots = vec![first.canonicalize().unwrap(), second.canonicalize().unwrap()];
        let mut app = test_app_with_roots(roots, &base.join("state"));
        app.target = 1;
        app.update_layout(Rect::new(0, 0, 60, 24));

        let shown = screen_at(&app, 60);
        let status = shown.lines().last().unwrap();
        assert!(status.contains("target:") && status.contains("-review"), "{status}");
        app.handle_key(key(KeyCode::Char(':')));
        let shown = screen_at(&app, 60);
        let prompt = shown.lines().last().unwrap();
        assert!(prompt.starts_with("[target: ") && prompt.contains("-review] :"), "{prompt}");

        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    fn select_file(app: &mut App, rel: &str) {
        let idx = app
            .tree
            .nodes
            .iter()
            .position(|n| matches!(&n.key, NodeKey::File { rel: r, .. } if r == std::path::Path::new(rel)))
            .unwrap();
        app.ui.selected = app.rows.iter().position(|&r| r == Row::Node(idx)).unwrap();
    }

    fn node_events(app: &App, rel: &str) -> Vec<usize> {
        let node = app
            .tree
            .nodes
            .iter()
            .find(|n| matches!(&n.key, NodeKey::File { rel: r, .. } if r == std::path::Path::new(rel)));
        node.map(|n| n.events.clone()).unwrap_or_default()
    }

    #[test]
    fn evidence_notice_survives_later_notices() {
        let (mut app, base) = context_app("evidence-notice");
        app.ui.add_evidence_notice("checkout evidence for repo: x".into());
        app.handle_message(crate::Msg::Notice("index not saved: y".into()));
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(200, 24)).unwrap();
        app.update_layout(terminal.size().unwrap().into());
        terminal.draw(|f| ui::draw(f, &app.as_ref())).unwrap();
        let status: String =
            terminal.backend().buffer().content().rchunks(200).next().unwrap().iter().map(|c| c.symbol()).collect();
        assert!(status.contains("checkout evidence for repo: x · index not saved: y"), "{status}");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn detail_states_unknown_context_and_completion_time() {
        let (mut app, base) = context_app("detail-unknown");
        app.update_layout(Rect::new(0, 0, 140, 24));
        select_file(&mut app, "shared.rs");
        app.handle_key(key(KeyCode::Enter));
        let shown = screen_at(&app, 140);
        let start = ts(50).with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S");
        let end = ts(51).with_timezone(&chrono::Local).format("%H:%M:%S");
        assert!(shown.contains(&format!("{start} → {end}  ? unknown  you  write  shared.rs")), "{shown}");
        assert!(shown.contains("Context unknown: no recorded context for this operation"), "{shown}");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn detail_shows_reflog_estimate_without_recorded_context() {
        let (mut app, base) = context_app("detail-estimate");
        let text = format!(
            "old new {} +0000\tcheckout: moving from feat to main\nold new {} +0000\tcheckout: moving from main to feat",
            ts(40).timestamp(),
            ts(60).timestamp()
        );
        app.model.install_reflogs(vec![antty::reflog::Reflog::parse(&text, |_| false)]);
        app.rebuild();
        app.update_layout(Rect::new(0, 0, 140, 24));
        command(&mut app, "context");
        select_file(&mut app, "shared.rs");
        app.handle_key(key(KeyCode::Enter));
        let shown = screen_at(&app, 140);
        for expected in [
            "≈ main  you  write  shared.rs",
            "Reflog estimate: ≈ main",
            "Context unknown: no recorded context for this operation",
            "≈ Branch estimate: main",
            "Unknown checkout context",
            "reflog: estimate start",
            "reflog: estimate end",
        ] {
            assert!(shown.contains(expected), "missing {expected:?}:\n{shown}");
        }
        let mark = format!("● {} operation", ts(51).with_timezone(&chrono::Local).format("%H:%M:%S"));
        let (Some(start), Some(mark), Some(end)) =
            (shown.find("reflog: estimate start"), shown.find(&mark), shown.find("reflog: estimate end"))
        else {
            panic!("missing estimate bounds or operation marker:\n{shown}");
        };
        assert!(start < mark && mark < end, "estimate bounds out of order:\n{shown}");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn recorded_read_wins_over_estimated_write_in_same_cell() {
        let (mut app, base) = context_app("estimate-shared-cell");
        let text = format!("old new {} +0000\tcheckout: moving from feat to main", ts(40).timestamp());
        app.model.install_reflogs(vec![antty::reflog::Reflog::parse(&text, |_| false)]);
        let mut read = app.model.events[0].clone();
        read.rel = "shared.rs".into();
        read.kind = TouchKind::Read;
        app.rebuild();
        let main = app.tree.branches.lane_of(2).unwrap();
        app.reveal(Row::Branch(main));
        app.view = View::new(false);
        app.view.origin = ts(0);
        let cell = |app: &App, at| {
            let area = app.layout.gantt_area;
            let x = area.x + 1 + app.view.col_for(ts(at)) as u16;
            let y = area.y + 3 + (app.ui.selected - app.ui.scroll) as u16;
            render_buffer(app, 80, 24)[(x, y)].symbol().to_owned()
        };
        assert_eq!(cell(&app, 50), "≈");
        // Isolate both operations on a file row, then zoom them into one column.
        app.model.push_event(read);
        app.rebuild();
        select_file(&mut app, "shared.rs");
        for _ in 0..3 {
            app.view.zoom_out();
        }
        app.view.origin = ts(0);
        assert_eq!(cell(&app, 1), "r");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn context_scope_applies_to_every_view_and_resets() {
        let (mut app, base) = context_app("scope");
        assert!(!command(&mut app, "scope ref feature"));
        let checkout = CheckoutId(app.model.roots[0].path.clone());
        assert_eq!(app.spec.activity, ActivityScope::ObservedRef { checkout, full_ref: "refs/heads/feature".into() });
        assert_eq!(node_events(&app, "feat.rs"), vec![1]);
        assert!(node_events(&app, "main.rs").is_empty(), "the path stays in the working shape without its activity");
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Enter));
        assert!(ui::detail::resolve_items(&app.as_ref()).is_empty());
        app.handle_key(key(KeyCode::Char('q')));
        select_file(&mut app, "feat.rs");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(ui::detail::resolve_items(&app.as_ref()).len(), 1);
        app.handle_key(key(KeyCode::Char('q')));

        let shown = screen(&app);
        assert!(shown.contains("scope repo feature"), "{shown}");
        assert!(shown.contains(":scope all · :tree work reset"), "{shown}");
        assert!(shown.contains("hidden: outside 1 · unknown 1"), "{shown}");
        app.handle_key(key(KeyCode::Char('w')));
        assert!(matches!(app.spec.activity, ActivityScope::ObservedRef { .. }), "w never changes the scope");

        command(&mut app, "scope all");
        assert!(app.spec.is_default());
        assert!(!screen(&app).contains(":scope all"), "the strip is only shown while a view is narrowed");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    fn history_at(app: &mut App, secs: i64) {
        command(app, &format!("history at {}", ts(secs).to_rfc3339()));
    }

    #[test]
    fn history_cuts_activity_at_the_instant_and_restores_everything_on_off() {
        let (mut app, base) = context_app("history-enter");
        if !app.view.collapse_gaps() {
            app.view.toggle_collapse_gaps();
        }
        select_file(&mut app, "main.rs");
        history_at(&mut app, 5);
        assert_eq!(app.spec.history.as_ref().map(|h| h.at), Some(ts(5)));
        assert_eq!(app.rows[0], Row::ContextLane);
        assert!(!app.view.collapse_gaps(), "history uses a linear axis");
        assert_eq!(node_events(&app, "main.rs").len(), 1);
        assert!(node_events(&app, "feat.rs").is_empty(), "activity after the instant is not shown yet");
        let shown = screen(&app);
        let at = ts(5).with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S %:z");
        assert!(shown.contains(&format!("repo @ {at} · read-only · observed main")), "{shown}");
        assert!(shown.contains(":history off"), "{shown}");
        assert!(shown.contains("Committed tree exact"), "an unborn recorded HEAD is an exact empty tree: {shown}");
        app.handle_key(key(KeyCode::Char('c')));
        assert!(app.ui.flash.as_deref().unwrap().starts_with("linear in history"));
        app.handle_key(key(KeyCode::Char('l')));
        assert_eq!(app.spec.history.as_ref().unwrap().at, app.view.cursor, "h/l move the instant");
        history_at(&mut app, 5);
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(app.spec.history.as_ref().unwrap().at, ts(5), "Detail selection never moves the instant");
        app.handle_key(key(KeyCode::Char('e')));
        assert!(app.launch.is_none(), "historical content never launches an editor");
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Char('q')));
        command(&mut app, "history at yesterday");
        assert_eq!(
            app.ui.flash.as_deref(),
            Some("usage: :history [off | at <RFC3339>], e.g. :history at 2026-01-01T10:14:00Z",)
        );
        assert_eq!(app.spec.history.as_ref().unwrap().at, ts(5));
        command(&mut app, "history off");
        assert!(app.spec.is_default());
        assert!(app.view.collapse_gaps(), "the previous gap-collapse choice comes back");
        assert_ne!(app.rows[0], Row::ContextLane);
        assert!(matches!(app.selected_row(), Some(Row::Node(i)) if app.tree.nodes[i].name == "main.rs"));
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn history_applies_only_the_reply_for_the_requested_instant() {
        use antty::git::{ContentRef, GitAnswer, GitRequest, TreeEntry};
        let (mut app, base) = context_app("history-tree");
        let oid = |c: char| antty::context::Oid::parse(&c.to_string().repeat(40)).unwrap();
        for context in app.model.context_history.contexts.values_mut() {
            let HeadState::Symbolic { full_ref, commit } = &mut context.head else { continue };
            *commit = Some(oid(if full_ref.ends_with("main") { 'a' } else { 'b' }));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        let tree = |rel: &str, commit| {
            let entry = TreeEntry {
                rel: rel.into(),
                kind: antty::context::PathKind::Regular,
                mode: 0o100644,
                content: ContentRef::GitBlob { repo: base.clone(), oid: oid('c') },
            };
            Ok(GitAnswer::Tree { label: "x".into(), commit, tree: oid('d'), entries: std::sync::Arc::new(vec![entry]) })
        };
        let request = |rx: &std::sync::mpsc::Receiver<GitRequest>| match rx.try_recv().unwrap() {
            GitRequest::LoadHistoricalTree { request_id, commit, .. } => (request_id, commit),
            _ => panic!("historical tree request expected"),
        };
        history_at(&mut app, 5);
        let (first, commit) = request(&rx);
        assert_eq!(commit, oid('a'), "the HEAD recorded at the instant, not a branch name");
        assert!(screen(&app).contains("Loading tree at"));
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('e')));
        assert!(app.ui.flash.as_deref().unwrap().starts_with("loading tree"), "no content against a stale shape");
        command(&mut app, "edit-live");
        assert!(app.launch.is_none(), "no live editor for a selection from a tree being replaced");
        assert!(app.ui.flash.as_deref().unwrap().starts_with("loading tree"));
        history_at(&mut app, 25);
        let (second, commit) = request(&rx);
        assert_eq!(commit, oid('b'));
        assert!(!app.handle_git_result(first, tree("stale.rs", oid('a'))), "a superseded instant's reply is ignored");
        assert!(app.handle_git_result(second, tree("feature-tree.rs", oid('b'))));
        assert!(app.tree.nodes.iter().any(|n| n.name == "feature-tree.rs"));
        assert!(!app.tree.nodes.iter().any(|n| n.name == "stale.rs"));
        assert!(screen(&app).contains("Committed tree exact"));
        history_at(&mut app, 5);
        let (third, _) = request(&rx);
        assert!(app.handle_git_result(third, Err("committed tree aaaaaaa unavailable".into())));
        assert!(screen(&app).contains("Committed tree unavailable"));
        history_at(&mut app, 25);
        assert!(rx.try_recv().is_err(), "a loaded tree is reused while scrubbing");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn history_selection_survives_entering_before_the_tree_loads() {
        use antty::git::{ContentRef, GitAnswer, GitRequest, TreeEntry};
        let (mut app, base) = context_app("history-cold");
        let oid = antty::context::Oid::parse(&"a".repeat(40)).unwrap();
        for context in app.model.context_history.contexts.values_mut() {
            if let HeadState::Symbolic { commit, .. } = &mut context.head {
                *commit = Some(oid.clone());
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        select_file(&mut app, "main.rs");
        history_at(&mut app, 5);
        let GitRequest::LoadHistoricalTree { request_id, .. } = rx.try_recv().unwrap() else {
            panic!("tree request expected")
        };
        assert!(
            !matches!(app.selected_row(), Some(Row::Node(i)) if app.tree.nodes[i].name == "main.rs"),
            "nothing to select yet"
        );
        let entry = TreeEntry {
            rel: "main.rs".into(),
            kind: antty::context::PathKind::Regular,
            mode: 0o100644,
            content: ContentRef::GitBlob { repo: base.clone(), oid: oid.clone() },
        };
        let tree = GitAnswer::Tree {
            label: "a".into(),
            commit: oid.clone(),
            tree: oid.clone(),
            entries: std::sync::Arc::new(vec![entry]),
        };
        assert!(app.handle_git_result(request_id, Ok(tree)));
        assert!(
            matches!(app.selected_row(), Some(Row::Node(i)) if app.tree.nodes[i].name == "main.rs"),
            "the selection returns once the requested tree is shown"
        );
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn history_selection_follows_a_unique_move_but_not_a_divergent_one() {
        let (mut app, base) = context_app("history-moves");
        let source = app.model.events[0].clone();
        let moved = |to: &str, start: i64| FileEvent {
            start: ts(start),
            end: ts(start + 1),
            detail: EventDetail::Moved { to: antty::moves::FileTarget::project(0, to) },
            ..source.clone()
        };
        app.model.push_event(moved("renamed.rs", 5));
        app.rebuild();
        history_at(&mut app, 3);
        select_file(&mut app, "main.rs");
        history_at(&mut app, 8);
        assert!(matches!(app.selected_row(), Some(Row::Node(i)) if app.tree.nodes[i].name == "renamed.rs"));
        command(&mut app, "history off");
        app.model.push_event(moved("other.rs", 6));
        app.rebuild();
        history_at(&mut app, 3);
        select_file(&mut app, "main.rs");
        history_at(&mut app, 8);
        assert_eq!(app.selected_row(), Some(Row::Section("files")), "a divergent move is never guessed");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn history_withholds_watcher_bytes_until_their_capture() {
        use antty::context::{AttributionEvidence, ContentFacts, ContentState, ObservationEvidence};
        let (mut app, base) = context_app("history-capture");
        // Notified at 3, its bytes read at 6.
        app.model.push_event(FileEvent {
            who: Model::YOU,
            rel: "main.rs".into(),
            scope: Scope::Project(0),
            kind: TouchKind::Write,
            source: TouchSource::Watcher,
            start: ts(3),
            end: ts(3),
            tool_call_id: None,
            detail: EventDetail::Fs { change: antty::model::FsChange::Modified, diff: None },
            context: EventContext::Observed(ContextId { observer: uuid::Uuid::from_u128(7), sequence: 1 }),
            time_evidence: TimeEvidence::Recorded,
            content: Some(ContentFacts {
                before: Some(ContentState::Text("x\n".into())),
                after: ContentState::Text("late-bytes\n".into()),
            }),
            observation: Some(ObservationEvidence {
                observer: uuid::Uuid::from_u128(9),
                seq: 1,
                received_at: ts(3),
                captured_at: Some(ts(6)),
                attribution: AttributionEvidence::Unattributed,
            }),
            rename: None,
            unavailable_author: None,
        });
        app.rebuild();
        let content = |app: &App| {
            ui::content::lines(app.ui.content.as_ref().unwrap()).iter().map(|l| l.to_string()).collect::<String>()
        };
        history_at(&mut app, 4);
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(content(&app), "Content not captured", "the change is known at 3, its bytes only at 6");
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Enter));
        let app_ref = app.as_ref();
        let item = ui::detail::selected_item(&app_ref).unwrap();
        let text: String = ui::detail::detail_lines(&app_ref, &item, 60).iter().map(|l| l.to_string() + "\n").collect();
        assert!(text.contains("Content captured after") && !text.contains("late-bytes"), "{text}");
        let captured = ts(6).with_timezone(&chrono::Local).format("%H:%M:%S%.3f");
        let callback = ts(3).with_timezone(&chrono::Local).format("%H:%M:%S%.3f");
        assert!(text.lines().any(|line| line == format!("Captured: {captured} · callback {callback}")), "{text}");
        app.handle_key(key(KeyCode::Char('D')));
        assert!(app.launch.is_none(), "no patch of bytes read after the instant");
        app.handle_key(key(KeyCode::Char('q')));
        history_at(&mut app, 6);
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(content(&app), "late-bytes");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn history_retarget_and_live_edits_stay_on_the_historical_checkout() {
        use antty::git::{ContentRef, GitAnswer, GitRequest, TreeEntry};
        let base = std::env::temp_dir().join(format!("antty-keys-test-history-two-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (repo, side) = (base.join("repo"), base.join("side"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&side).unwrap();
        std::fs::write(repo.join("shared.rs"), "live in repo only\n").unwrap();
        let (repo, side) = (repo.canonicalize().unwrap(), side.canonicalize().unwrap());
        let mut app = test_app(&repo, &base.join("state"));
        app.model = Model::new(vec![repo.clone(), side.clone()]);
        antty::disk::list_now(&mut app.model);
        let oid = |c: char| antty::context::Oid::parse(&c.to_string().repeat(40)).unwrap();
        for (i, (root, c)) in [(&repo, 'a'), (&side, 'b')].into_iter().enumerate() {
            let mut batch = ObservationBatch::new(CheckoutId(root.clone()), 1);
            batch.contexts.push(CheckoutContext {
                id: ContextId { observer: uuid::Uuid::from_u128(7), sequence: i as u64 + 1 },
                checkout: CheckoutId(root.clone()),
                head: HeadState::Symbolic { full_ref: "refs/heads/main".into(), commit: Some(oid(c)) },
                first_observed: ts(0),
                last_observed: ts(10),
            });
            app.model.install_observation(&batch);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        app.rebuild();
        app.update_layout(Rect::new(0, 0, 80, 24));
        let request = |rx: &std::sync::mpsc::Receiver<GitRequest>| match rx.try_recv().unwrap() {
            GitRequest::LoadHistoricalTree { request_id, .. } => request_id,
            _ => panic!("historical tree request expected"),
        };
        let tree = |rel: &str, c| {
            let entry = TreeEntry {
                rel: rel.into(),
                kind: antty::context::PathKind::Regular,
                mode: 0o100644,
                content: ContentRef::GitBlob { repo: base.clone(), oid: oid('c') },
            };
            Ok(GitAnswer::Tree {
                label: "x".into(),
                commit: oid(c),
                tree: oid('d'),
                entries: std::sync::Arc::new(vec![entry]),
            })
        };
        history_at(&mut app, 5);
        assert!(app.handle_git_result(request(&rx), tree("repo-only.rs", 'a')));
        assert!(app.tree.nodes.iter().any(|n| n.name == "repo-only.rs"));
        app.retarget_history(1);
        let pending = request(&rx);
        assert!(!app.tree.nodes.iter().any(|n| n.name == "repo-only.rs"), "repo's shape never stands in for side's");
        assert!(screen(&app).contains("Loading tree at"));
        command(&mut app, "context");
        let panel = screen_at(&app, 140);
        assert!(panel.contains("Loading requested tree"), "{panel}");
        assert!(!panel.contains("Committed tree: exact") && !panel.contains("e  read recorded file"), "{panel}");
        assert!(app.handle_git_result(pending, tree("shared.rs", 'b')));
        select_file(&mut app, "shared.rs");
        command(&mut app, "edit-live");
        assert!(app.launch.is_none(), "side has no live shared.rs; repo's is not its counterpart");
        assert!(app.ui.flash.as_deref().unwrap().starts_with("no live file at "));
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn context_scope_change_refits_only_when_its_activity_is_off_screen() {
        let (mut app, base) = context_app("refit");
        let width = usize::from(app.layout.gantt_width);
        app.view.anchor_right(ts(100_000), width);
        command(&mut app, "scope ref main");
        assert!(app.view.activity_in_view(width), "a scope whose activity is off-screen is fitted");
        let origin = app.view.origin;
        command(&mut app, "scope ref feature");
        assert_eq!(app.view.origin, origin, "a window that already shows the scope is kept");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn context_picker_marks_and_opens_on_the_applied_scope() {
        let (mut app, base) = context_app("picker");
        command(&mut app, "scope ref feature");
        command(&mut app, "scope");
        let shown = screen(&app);
        assert_eq!(shown.matches("· applied").count(), 1, "{shown}");
        assert!(shown.contains("feature · applied"), "{shown}");
        assert!(shown.contains("Space expand · q cancel "), "the footer fits at 80 columns: {shown}");
        app.handle_key(key(KeyCode::Enter));
        assert!(
            matches!(&app.spec.activity, ActivityScope::ObservedRef { full_ref, .. } if full_ref == "refs/heads/feature"),
            "the cursor opens on the applied scope, so Enter keeps it"
        );
        command(&mut app, "checkout");
        assert!(screen(&app).contains("repo · current target"));
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn context_rejected_commands_leave_the_view_unchanged() {
        let (mut app, base) = context_app("rejected");
        command(&mut app, "scope ref nope");
        assert!(app.ui.flash.as_deref().unwrap().starts_with("no recorded activity on refs/heads/nope"));
        command(&mut app, "tree");
        assert_eq!(app.ui.flash.as_deref(), Some(antty::cmdline::TREE_USAGE));
        command(&mut app, "scope outside");
        assert!(app.spec.is_default(), "outside needs a scope to exclude");

        command(&mut app, "scope ref main");
        command(&mut app, "scope outside");
        assert_eq!(node_events(&app, "feat.rs"), vec![1]);
        assert!(node_events(&app, "main.rs").is_empty() && node_events(&app, "shared.rs").is_empty());
        command(&mut app, "scope unknown");
        assert_eq!(node_events(&app, "shared.rs"), vec![2]);

        select_file(&mut app, "shared.rs");
        app.handle_key(key(KeyCode::Enter));
        assert!(command(&mut app, "q"), ":q still quits from Detail");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn context_only_the_latest_tree_reply_applies_and_pinned_e_is_read_only() {
        use antty::git::{ContentRef, GitAnswer, GitRequest, TreeEntry};
        let (mut app, base) = context_app("tree");
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        let tree = |label: &str| {
            let oid = antty::context::Oid::parse(&"a".repeat(40)).unwrap();
            let blob = ContentRef::GitBlob { repo: base.clone(), oid: oid.clone() };
            let entry = TreeEntry {
                rel: "main.rs".into(),
                kind: antty::context::PathKind::Regular,
                mode: 0o100644,
                content: blob,
            };
            GitAnswer::Tree {
                label: label.into(),
                commit: oid.clone(),
                tree: oid,
                entries: std::sync::Arc::new(vec![entry]),
            }
        };
        command(&mut app, "tree ref main");
        command(&mut app, "tree ref feature");
        let ids: Vec<u64> = rx
            .try_iter()
            .map(|r| match r {
                GitRequest::ResolveTree { request_id, .. } => request_id,
                _ => panic!("unexpected Git request"),
            })
            .collect();
        assert_eq!(ids.len(), 2);
        assert!(!app.handle_git_result(ids[0], Ok(tree("main"))), "a superseded reply is ignored");
        assert_eq!(app.spec.source, TreeSource::Working);
        assert!(app.handle_git_result(ids[1], Ok(tree("feature"))));
        assert!(matches!(&app.spec.source, TreeSource::Pinned { label, .. } if label == "feature"));
        assert!(screen(&app).contains("tree feature @ aaaaaaa [pinned]"));
        assert!(node_events(&app, "feat.rs").len() == 1, "pinning the shape never filters activity");

        command(&mut app, "tree ref bad");
        let id = match rx.try_recv().unwrap() {
            GitRequest::ResolveTree { request_id, .. } => request_id,
            _ => panic!("unexpected Git request"),
        };
        app.handle_git_result(id, Err("unknown revision: bad".into()));
        assert_eq!(app.ui.flash.as_deref(), Some("unknown revision: bad; tree unchanged"));
        assert!(matches!(&app.spec.source, TreeSource::Pinned { label, .. } if label == "feature"));

        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(app.ui.mode, Mode::Content);
        assert!(matches!(rx.try_recv().unwrap(), GitRequest::LoadContent { .. }));
        app.handle_key(key(KeyCode::Char('e')));
        assert!(app.launch.is_none(), "pinned content never launches an editor");
        assert_eq!(app.ui.flash.as_deref(), Some("read-only; :edit-live opens the live file"));
        app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.ui.mode, Mode::Normal);

        select_file(&mut app, "feat.rs");
        app.handle_key(key(KeyCode::Char('e')));
        assert!(app.ui.flash.as_deref().unwrap().starts_with("not in the pinned tree (feature)"));
        assert!(app.launch.is_none());
        command(&mut app, "tree work");
        assert!(app.spec.is_default());
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn compare_discards_superseded_and_closed_requests() {
        use antty::git::GitRequest;
        let (mut app, base) = context_app("compare-late");
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        let initial = (app.ui.selected, app.view.origin, app.view.cursor, app.spec.clone());
        command(&mut app, "compare main work");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.ui.mode, Mode::Compare);
        assert!(screen(&app).contains("Resolving endpoints"));
        command(&mut app, "compare ref:feature work");
        let take = || match rx.try_recv().unwrap() {
            GitRequest::Compare { request_id, .. } => request_id,
            _ => panic!("comparison request expected"),
        };
        let (old, current) = (take(), take());
        assert!(!app.handle_git_result(old, Err("stale failure".into())));
        assert!(!screen(&app).contains("stale failure"));
        app.handle_key(key(KeyCode::Char('?')));
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(app.ui.mode, Mode::Compare);
        app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.ui.mode, Mode::Normal);
        assert!(!app.handle_git_result(current, Err("late failure".into())));
        assert_eq!((app.ui.selected, app.view.origin, app.view.cursor, app.spec.clone()), initial);
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn compare_linked_activity_survives_compaction_and_keeps_gantt_position() {
        use antty::compare::{CompareResult, ComparisonEndpoint, DriftKind, PathRelation};
        use antty::git::{ContentRef, GitAnswer, GitRequest, TreeEntry};
        let (mut app, base) = context_app("compare-activity");
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        let checkout = CheckoutId(app.model.roots[0].path.clone());
        let oid = antty::context::Oid::parse(&"a".repeat(40)).unwrap();
        let endpoint = |label: &str| ComparisonEndpoint::Commit {
            checkout: checkout.clone(),
            label: label.into(),
            commit: oid.clone(),
            tree: oid.clone(),
        };
        let entry = |rel: &str| TreeEntry {
            rel: rel.into(),
            kind: antty::context::PathKind::Regular,
            mode: 0o100644,
            content: ContentRef::GitBlob { repo: base.clone(), oid: oid.clone() },
        };
        let result = CompareResult {
            a: endpoint("main"),
            b: endpoint("feature"),
            unchanged: 0,
            relations: vec![PathRelation {
                a: Some(entry("main.rs")),
                b: Some(entry("feat.rs")),
                changes: vec![DriftKind::RenameCandidate { similarity: 100 }],
            }],
            captures: [None, None],
            trees: [None, None],
        };
        select_file(&mut app, "shared.rs");
        let Some(Row::Node(i)) = app.selected_row() else { panic!("file selection expected") };
        // The test's own data mutation below (clearing participant data) shrinks the
        // BRANCHES band from three lanes to one, so the row *index* legitimately moves; the
        // selected file and the cursor are what must survive the Compare round trip.
        let initial = (app.tree.nodes[i].key.clone(), app.view.cursor);
        command(&mut app, "compare main feature");
        let GitRequest::Compare { request_id, .. } = rx.try_recv().unwrap() else {
            panic!("comparison request expected")
        };
        assert!(app.handle_git_result(request_id, Ok(GitAnswer::Comparison(std::sync::Arc::new(result)))));
        let shown = screen(&app);
        assert!(shown.contains("main.rs → feat.rs") && shown.contains("q back"), "{shown}");
        assert!(!shown.contains("RECORDED ACTIVITY"), "secondary column omitted at 80 columns");
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::InspectPair { request_id: pair_id, .. } = rx.try_recv().unwrap() else {
            panic!("pair request expected")
        };
        app.handle_key(key(KeyCode::Char('a')));
        assert_eq!(app.ui.mode, Mode::CompareDetail, "pair actions wait for content");
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.handle_git_result(pair_id, Err("late pair".into())));
        app.handle_key(key(KeyCode::Char('a')));
        let shown = screen(&app);
        assert!(shown.contains("Recorded activity · main.rs → feat.rs"), "the relation stays named: {shown}");
        assert!(shown.contains("[A] main @ aaaaaaa · [B] feature @ aaaaaaa · [other] unmatched context"), "{shown}");
        assert_eq!(ui::detail::resolve_items(&app.as_ref()).len(), 2);
        app.handle_key(key(KeyCode::Char('e')));
        assert!(app.launch.is_none());
        let feat = app.model.events[1].clone();
        app.model.clear_participant_data(Model::YOU);
        let mut shifted = feat;
        shifted.rel = "main.rs".into();
        app.model.push_event(shifted);
        app.rebuild();
        let Some(ui::DetailItem::Event(i)) = ui::detail::selected_item(&app.as_ref()) else {
            panic!("rebound activity expected")
        };
        assert_eq!(app.model.events[i].rel, std::path::Path::new("main.rs"));
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.ui.mode, Mode::Normal);
        let Some(Row::Node(i)) = app.selected_row() else { panic!("file selection expected") };
        assert_eq!((&app.tree.nodes[i].key, app.view.cursor), (&initial.0, initial.1));
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn compare_moves_require_an_explicit_edge_and_keep_the_active_scope() {
        let (mut app, base) = context_app("move-menu");
        let from = app.model.events[0].clone();
        let sources = [("feat.rs", app.model.events[1].clone()), ("shared.rs", app.model.events[2].clone())];
        for (path, source) in sources {
            let target = antty::moves::FileTarget::project(0, path);
            app.model.push_event(FileEvent {
                start: source.start,
                end: source.end,
                detail: EventDetail::Moved { to: target },
                ..from.clone()
            });
        }
        app.rebuild();
        select_file(&mut app, "main.rs");
        command(&mut app, "scope ref feature");
        command(&mut app, "followmoves");
        assert_eq!(app.ui.mode, Mode::Moves);
        assert!(screen(&app).contains("outside scope"));
        app.handle_key(key(KeyCode::Enter));
        let end = &app.ui.moves.as_ref().unwrap().chain.end().rel;
        assert_eq!(end.as_path(), std::path::Path::new("feat.rs"));
        let shown = screen(&app);
        assert!(shown.contains("Recorded history on this chain"));
        assert!(
            shown.contains("repo:main.rs ─recorded move→ repo:feat.rs"),
            "the breadcrumb keeps the followed evidence: {shown}"
        );
        app.handle_key(key(KeyCode::Backspace));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        assert!(app.ui.flash.as_deref().unwrap().contains("outside the active scope"));
        command(&mut app, "scope");
        app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.ui.mode, Mode::Moves);
        assert!(matches!(app.spec.activity, ActivityScope::ObservedRef { .. }));
        app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.ui.mode, Mode::Normal);
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn compare_moves_and_detail_never_name_an_uncertain_watcher_author() {
        use antty::context::{AttributionEvidence, ObservationEvidence};
        let (mut app, base) = context_app("uncertain-author");
        let uncertain = FileEvent {
            source: TouchSource::Watcher,
            context: EventContext::Uncertain,
            observation: Some(ObservationEvidence {
                observer: uuid::Uuid::from_u128(7),
                seq: 9,
                received_at: ts(15),
                captured_at: None,
                attribution: AttributionEvidence::TransitionUncertain,
            }),
            start: ts(15),
            end: ts(15),
            ..app.model.events[0].clone()
        };
        app.model.push_event(uncertain);
        app.rebuild();
        select_file(&mut app, "main.rs");
        command(&mut app, "followmoves");
        let shown = screen(&app);
        assert!(
            shown.contains("fs  author uncertain  repo/main.rs") || shown.contains("fs  author uncertain  main.rs"),
            "{shown}"
        );
        assert!(!shown.contains("fs  you"), "a transition-uncertain observation never reads as your edit: {shown}");
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Enter));
        let shown = screen(&app);
        assert!(shown.contains("author uncertain  fs"), "{shown}");
        assert!(shown.contains("you  write"), "recorded tool activity keeps its participant: {shown}");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn context_edit_live_refuses_symlinks_and_missing_files() {
        let (mut app, base) = context_app("edit-live");
        let root = app.model.roots[0].path.clone();
        std::os::unix::fs::symlink(root.join("main.rs"), root.join("link.rs")).unwrap();
        antty::disk::list_now(&mut app.model);
        app.rebuild();
        select_file(&mut app, "link.rs");
        command(&mut app, "edit-live");
        assert_eq!(app.ui.flash.as_deref(), Some("live path is a symlink, not opened: link.rs"));
        app.handle_key(key(KeyCode::Char('e')));
        assert_eq!(app.ui.flash.as_deref(), Some("live path is a symlink, not opened: link.rs"));
        assert!(app.launch.is_none());
        std::fs::remove_file(root.join("shared.rs")).unwrap();
        select_file(&mut app, "shared.rs");
        command(&mut app, "edit-live");
        assert!(app.ui.flash.as_deref().unwrap().starts_with("no live file at "));

        let outside = base.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("auth.rs"), "x\n").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("ext")).unwrap();
        let event = FileEvent { rel: "ext/auth.rs".into(), ..app.model.events[0].clone() };
        app.model.push_event(event);
        app.rebuild();
        app.handle_key(key(KeyCode::Char('z')));
        app.handle_key(key(KeyCode::Char('R')));
        select_file(&mut app, "ext/auth.rs");
        command(&mut app, "edit-live");
        assert_eq!(
            app.ui.flash.as_deref(),
            Some("live path goes through symlink ext, not opened: ext/auth.rs"),
            "a symlinked parent directory could lead outside the checkout"
        );
        assert!(app.launch.is_none());
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn plain_e_refuses_a_path_through_a_symlinked_directory() {
        let (mut app, base) = context_app("plain-e-symlink");
        let outside = base.join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("a.txt"), "x\n").unwrap();
        std::os::unix::fs::symlink(&outside, app.model.roots[0].path.join("link")).unwrap();
        app.model.push_event(FileEvent { rel: "link/a.txt".into(), ..app.model.events[0].clone() });
        app.rebuild();
        app.handle_key(key(KeyCode::Char('z')));
        app.handle_key(key(KeyCode::Char('R')));
        select_file(&mut app, "link/a.txt");
        for mode in [Mode::Normal, Mode::Detail, Mode::Diff] {
            assert_eq!(app.ui.mode, mode);
            app.handle_key(key(KeyCode::Char('e')));
            assert!(app.launch.is_none(), "{mode:?}");
            assert_eq!(app.ui.flash.as_deref(), Some("live path goes through symlink link, not opened: link/a.txt"));
            if mode != Mode::Diff {
                app.handle_key(key(KeyCode::Enter));
            }
        }
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    fn review_write(app: &mut App, rel: &str, start: i64, call: &str, diff: &str) {
        app.model.push_event(FileEvent {
            who: Model::YOU,
            rel: rel.into(),
            scope: Scope::Project(0),
            kind: TouchKind::Write,
            source: TouchSource::Tool("edit".into()),
            start: ts(start),
            end: ts(start + 1),
            tool_call_id: Some(call.into()),
            detail: EventDetail::Diff(diff.into()),
            context: EventContext::Unknown,
            time_evidence: TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        });
    }

    fn review_page(app: &App) -> &'static str {
        use ui::file_review::Page;
        match app.ui.file_review.as_ref().and_then(|r| r.pages.last()) {
            Some(Page::Checkouts { .. }) => "checkouts",
            Some(Page::Actions { .. }) => "actions",
            Some(Page::Recorded { .. }) => "recorded",
            Some(Page::Call { .. }) => "call",
            Some(Page::Patch(_)) => "patch",
            Some(Page::Commits(_)) => "commits",
            Some(Page::Parents { .. }) => "parents",
            Some(Page::Pair(_)) => "pair",
            None => "none",
        }
    }

    #[test]
    fn file_review_d_opens_on_files_only_and_ctrl_d_still_pages() {
        let (mut app, base) = context_app("file-review-open");
        review_write(&mut app, "dir/x.rs", 5, "dir-x", "@@ -1 +1 @@\n-a\n+b\n");
        review_write(&mut app, "gone.rs", 6, "gone", "@@ -1 +1 @@\n-a\n+b\n");
        app.rebuild();
        select_file(&mut app, "main.rs");
        let before = (app.ui.selected, app.view.cursor, app.view.origin, app.spec.clone(), app.target);
        assert!(screen(&app).contains("Compare file (d) | ; Git actions"), "both launchers lead on a file row");
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!((app.ui.mode, review_page(&app)), (Mode::FileReview, "actions"), "one checkout: no choice to make");
        let shown = screen(&app);
        let strip = format!("Recorded  {}", ui::history::hms(ts(2)));
        for text in [
            "Compare file · main.rs",
            "FILES › repo",
            strip.as_str(),
            "Recorded changes · 1 other record · 0 reads",
            "Uncommitted changes · HEAD → work now",
            "What changed this exact path in history from HEAD?",
            "Enter open · q back to FILES · 1/2/3 answer · ? help",
        ] {
            assert!(shown.contains(text), "{text}: {shown}");
        }
        assert!(!shown.contains("Zoom (+/-)"), "timeline hints don't advertise keys the review owns: {shown}");
        assert!(
            shown.contains(" 1 Recorded · 1 change ") && shown.contains(" 2 Disk vs HEAD · not read "),
            "the answer line reads nothing: {shown}"
        );
        app.handle_key(key(KeyCode::Enter));
        let shown = screen_at(&app, 140);
        let named = format!("▲ {} write", ui::history::hms(ts(2)));
        assert!(
            shown.contains("FILES › repo › Recorded changes") && shown.contains(&named),
            "the legend names the selected change: {shown}"
        );
        assert!(shown.contains("│> "), "a text gutter marks the selected row without colour: {shown}");
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(app.ui.mode, Mode::Normal);
        assert_eq!((app.ui.selected, app.view.cursor, app.view.origin, app.spec.clone(), app.target), before);

        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(app.ui.file_review.is_none() && app.ui.mode == Mode::Normal);
        assert_ne!(app.ui.selected, before.0, "Ctrl-d still pages");

        select_file(&mut app, "gone.rs");
        app.handle_key(key(KeyCode::Char('d')));
        assert_eq!(review_page(&app), "actions", "a recorded-only path is reviewable");
        app.handle_key(key(KeyCode::Char('q')));

        select_file(&mut app, "dir");
        assert!(!screen(&app).contains("Compare file (d)"));
        let rows = [
            app.ui.selected,
            app.rows.iter().position(|r| *r == Row::Section("files")).unwrap(),
            app.rows.iter().position(|r| matches!(r, Row::Participant(..))).unwrap(),
        ];
        for row in rows {
            app.ui.selected = row;
            app.handle_key(key(KeyCode::Char('d')));
            assert_eq!(app.ui.mode, Mode::Normal);
            assert_eq!(app.ui.flash.as_deref(), Some(ui::file_review::NOT_A_FILE));
        }
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_ambiguous_linked_checkouts_require_a_choice_in_either_root_order() {
        let base = std::env::temp_dir().join(format!("antty-keys-test-file-review-linked-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&base).unwrap();
        let base = base.canonicalize().unwrap();
        let (repo, side) = (base.join("repo"), base.join("side"));
        std::fs::create_dir(&repo).unwrap();
        add_linked_checkout(&repo, &side);
        for root in [&repo, &side] {
            std::fs::write(root.join("main.rs"), "x\n").unwrap();
        }
        for (first, second) in [(&repo, &side), (&side, &repo)] {
            let mut app = test_app_with_roots(vec![first.clone(), second.clone()], &base.join("state"));
            app.update_layout(Rect::new(0, 0, 120, 30));
            select_file(&mut app, "main.rs");
            let before = (app.ui.selected, app.view.cursor, app.spec.clone(), app.target);
            app.handle_key(key(KeyCode::Char('d')));
            assert_eq!(review_page(&app), "checkouts");
            let shown = screen_at(&app, 250);
            assert!(
                shown.contains("FILES › choose checkout")
                    && shown.contains("Choose a checkout for main.rs · its HEAD is shown after choosing"),
                "{shown}"
            );
            for root in [first, second] {
                assert!(shown.contains("· on disk") && shown.contains(&root.display().to_string()), "{shown}");
            }
            app.handle_key(key(KeyCode::Char('j')));
            app.handle_key(key(KeyCode::Enter));
            let review = app.ui.file_review.as_ref().unwrap();
            assert_eq!(review.target.as_ref().map(|t| t.root), Some(1), "the chosen checkout, not the target");
            let label = app.model.roots[1].label.clone();
            assert!(
                screen_at(&app, 250).contains(&format!("FILES › {label} ")),
                "breadcrumb names the chosen checkout"
            );
            assert_eq!(app.target, 0, "choosing a checkout never retargets the app");
            app.handle_key(key(KeyCode::Char('q')));
            assert_eq!(review_page(&app), "checkouts", "back to the choice");
            let shown = screen_at(&app, 250);
            assert!(
                shown.contains("FILES › choose checkout")
                    && !shown.contains(&format!("checkout {label} ·"))
                    && !shown.contains("Recorded  "),
                "nothing chosen: no checkout header or strip remains: {shown}"
            );
            app.handle_key(key(KeyCode::Esc));
            assert_eq!((app.ui.selected, app.view.cursor, app.spec.clone(), app.target), before);
        }
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_recorded_patch_follows_the_observation_not_its_position() {
        let (mut app, base) = context_app("file-review-identity");
        review_write(&mut app, "main.rs", 100, "edit-a", "@@ -1 +1 @@\n-x\n+a\n");
        review_write(&mut app, "main.rs", 200, "edit-b", "@@ -1 +1 @@\n-a\n+b\n");
        app.rebuild();
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(review_page(&app), "recorded");
        app.handle_key(key(KeyCode::Char('j')));
        // A newer write lands before Enter: positions shift, the chosen observation does not.
        review_write(&mut app, "main.rs", 300, "edit-c", "@@ -1 +1 @@\n-b\n+c\n");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(review_page(&app), "patch");
        let shown = screen(&app);
        assert!(shown.contains("+a") && !shown.contains("+c") && !shown.contains("+b"), "{shown}");
        app.handle_key(key(KeyCode::Char('D')));
        let launch = app.launch.take().expect("delta gets exactly the shown patch");
        assert!(launch.stdin.as_deref().is_some_and(|p| p.contains("-x\n+a\n") && !p.contains("+c")));
        app.handle_key(key(KeyCode::Char('q')));

        // Compaction re-ingests the same call at another index.
        let a = app.model.events.iter().find(|e| e.tool_call_id.as_deref() == Some("edit-a")).unwrap().clone();
        let c = app.model.events.iter().find(|e| e.tool_call_id.as_deref() == Some("edit-c")).unwrap().clone();
        app.model.clear_participant_data(Model::YOU);
        app.model.push_event(c.clone());
        app.model.push_event(a);
        app.rebuild();
        app.handle_key(key(KeyCode::Enter));
        assert!(screen(&app).contains("+a"), "re-found by identity after compaction");
        app.handle_key(key(KeyCode::Char('q')));

        // The observation disappears: never open whichever event took its place.
        app.model.clear_participant_data(Model::YOU);
        app.model.push_event(c);
        app.rebuild();
        assert_eq!(app.ui.flash.as_deref(), Some(ui::file_review::SELECTION_CHANGED));
        let shown = screen(&app);
        assert!(
            shown.contains("j/k select · q back") && !shown.contains("│> ") && !shown.contains("Enter open patch"),
            "nothing looks selected: {shown}"
        );
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(review_page(&app), "recorded");
        assert_eq!(app.ui.flash.as_deref(), Some(ui::file_review::SELECTION_CHANGED));
        app.handle_key(key(KeyCode::Char('k')));
        app.handle_key(key(KeyCode::Enter));
        assert!(screen(&app).contains("+c"), "a fresh selection opens");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_strip_keeps_its_scale_and_counts_shared_cells() {
        let (mut app, base) = context_app("file-review-strip");
        review_write(&mut app, "main.rs", 100, "edit-a", "@@ -1 +1 @@\n-x\n+a\n");
        review_write(&mut app, "main.rs", 200, "edit-b", "@@ -1 +1 @@\n-a\n+b\n");
        review_write(&mut app, "main.rs", 200, "edit-c", "@@ -1 +1 @@\n-b\n+c\n");
        // A second record of edit-b's call: one change, two records.
        review_write(&mut app, "main.rs", 199, "edit-b", "@@ -1 +1 @@\n-b\n+b2\n");
        app.rebuild();
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('d')));
        let strip_line = |app: &App| {
            screen_at(app, 140)
                .lines()
                .find(|l| l.contains("Recorded  ") || l.contains("Frozen  "))
                .map(str::to_owned)
                .expect("strip")
        };
        // Writes complete a second after they start; context_app's own edit completes at ts(2).
        let (start, end) = (ui::history::hms(ts(2)), ui::history::hms(ts(201)));
        let plot = |line: &str| line[line.find(&start).unwrap() + start.len()..line.find(&end).unwrap()].to_owned();
        let menu = strip_line(&app);
        let shown = screen_at(&app, 140);
        assert!(
            plot(&menu).contains('+') && shown.contains("+ several"),
            "two calls completing together share a cell: {shown}"
        );
        assert!(
            shown.contains("Recorded changes · 3 tool calls · 1 other record · 0 reads"),
            "a call is one change however many records it left: {shown}"
        );
        app.handle_key(key(KeyCode::Enter));
        let newest = strip_line(&app);
        let column = |line: &str| line[..line.find(&end).unwrap()].chars().count();
        assert_eq!(column(&newest), column(&menu), "the plot keeps its width from page to page");
        assert!(
            plot(&newest).contains('▲') && !plot(&newest).contains('+'),
            "the marked event wins its shared cell: {newest}"
        );
        // edit-b left two records: its row opens a page of them, not a patch.
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(review_page(&app), "call");
        let shown = screen_at(&app, 140);
        assert!(
            shown.contains("› edit-b (2 records)")
                && shown.contains("· call edit-b")
                && shown.contains("Enter open record")
                && shown.contains("q back to recorded changes"),
            "{shown}"
        );
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(review_page(&app), "patch", "a record of the call opens its own patch");
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Char('j')));
        let oldest = plot(&strip_line(&app));
        assert_eq!(
            (oldest.matches('▲').count(), oldest.matches('+').count()),
            (1, 1),
            "one marked edit; the shared cell stays counted: {oldest}"
        );

        // An opened patch keeps its scale; later arrivals are counted, not drawn.
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(review_page(&app), "patch");
        let opened = strip_line(&app);
        assert!(opened.contains("Frozen  "), "an open patch's strip says it no longer follows the records: {opened}");
        review_write(&mut app, "main.rs", 400, "edit-d", "@@ -1 +1 @@\n-c\n+d\n");
        // A late record whose completion falls inside the frozen range is an arrival too.
        review_write(&mut app, "main.rs", 149, "edit-late", "@@ -1 +1 @@\n-c\n+e\n");
        app.rebuild();
        let shown = screen_at(&app, 140);
        assert!(
            shown.contains("│2 new records since opened · ▲") && strip_line(&app) == opened,
            "the count leads the frozen strip's legend: {shown}"
        );
        // Records disappear (a compaction, a narrower scope): the open patch's strip, marker
        // included, stays as it opened.
        app.model.clear_participant_data(Model::YOU);
        app.rebuild();
        assert_eq!(strip_line(&app), opened, "a frozen strip loses nothing");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_answers_switch_keeping_their_place_and_read_once() {
        use antty::compare::{FileStatus, PairContent};
        use antty::context::{ContentState, Oid};
        use antty::git::{FileEndpoint, FilePair, GitAnswer, GitRequest};
        use std::sync::Arc;
        let (mut app, base) = context_app("file-review-answers");
        review_write(&mut app, "main.rs", 100, "edit-a", "@@ -1 +1 @@\n-x\n+a\n");
        app.rebuild();
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('d')));
        let GitRequest::FileHead { .. } = rx.try_recv().unwrap() else { panic!("HEAD read") };
        let patch_scroll = |app: &App| match app.ui.file_review.as_ref().and_then(|r| r.pages.last()) {
            Some(ui::file_review::Page::Patch(patch)) => Some(patch.scroll),
            _ => None,
        };
        // 1 opens Recorded; its newest record's patch, scrolled.
        app.handle_key(key(KeyCode::Char('1')));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Char('j')));
        assert_eq!(patch_scroll(&app), Some(1));
        // 2 reads HEAD → work once; its reply lands while Recorded is back on screen.
        app.handle_key(key(KeyCode::Char('2')));
        let GitRequest::InspectFile { request_id, .. } = rx.try_recv().unwrap() else { panic!("disk read") };
        assert!(screen_at(&app, 140).contains("[2 Disk vs HEAD · reading…]"), "{}", screen_at(&app, 140));
        app.handle_key(key(KeyCode::Char('1')));
        assert_eq!(patch_scroll(&app), Some(1), "the patch is where it was left");
        let text = Arc::new(ContentState::Text("x\n".into()));
        let pair = FilePair {
            rel: "main.rs".into(),
            endpoints: [
                FileEndpoint::Head(HeadState::Detached(Oid::parse(&"a".repeat(40)).unwrap())),
                FileEndpoint::Work { captured_at: ts(9) },
            ],
            entries: [None, None],
            status: FileStatus::Identical,
            content: PairContent { sides: [text.clone(), text], patch: None, patch_note: "" },
        };
        assert!(
            app.handle_git_result(request_id, Ok(GitAnswer::FilePair(Arc::new(pair)))),
            "a parked answer takes its reply"
        );
        let shown = screen_at(&app, 140);
        assert!(shown.contains("[1 Recorded › ") && shown.contains(" 2 Disk vs HEAD · same "), "{shown}");
        let buffer = render_buffer(&app, 140, 24);
        let full = Rect::new(0, 0, 140, 24);
        let (_, inactive) = token(&buffer, full, " 2 Disk vs HEAD").unwrap();
        let key_style = Modifier::BOLD | Modifier::UNDERLINED;
        assert!(inactive[1].modifier.contains(key_style) && inactive[1].fg == Color::Reset, "a key, not a colour");
        assert!(!inactive[3].modifier.contains(Modifier::UNDERLINED), "only the number is the key");
        let (_, active) = token(&buffer, full, "[1 Recorded").unwrap();
        assert!(active.iter().all(|cell| cell.bg == antty::tui::SELECTED_BG), "the active answer is selected");
        app.handle_key(key(KeyCode::Char('2')));
        assert!(screen(&app).contains("No difference from HEAD"), "{}", screen(&app));
        assert!(rx.try_recv().is_err(), "switching back never re-reads");
        // q closes the answer; its number then opens it afresh.
        app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(review_page(&app), "actions");
        app.handle_key(key(KeyCode::Char('2')));
        assert!(matches!(rx.try_recv(), Ok(GitRequest::InspectFile { .. })), "a closed answer reads again");
        app.handle_key(key(KeyCode::Char('1')));
        assert_eq!(patch_scroll(&app), Some(1), "Recorded kept its place through all of it");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_long_patch_lines_say_they_continue_and_wrap_on_w() {
        let (mut app, base) = context_app("file-review-wrap");
        let long = format!("+{}TAIL", "x".repeat(120));
        review_write(&mut app, "main.rs", 100, "edit-long", &format!("@@ -1 +1 @@\n-x\n{long}\n"));
        app.rebuild();
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(review_page(&app), "patch");
        let shown = screen(&app);
        assert!(
            shown.contains("x›") && !shown.contains("TAIL"),
            "a cut line ends in ›, never passing for its whole: {shown}"
        );
        app.handle_key(key(KeyCode::Char('w')));
        let shown = screen(&app);
        assert!(shown.contains("TAIL") && !shown.contains("x›"), "w wraps the line instead: {shown}");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_reads_only_keep_git_choices_and_request_this_path() {
        use antty::filter::{Action, ActionFilter};
        use antty::git::{FilePairSource, GitRequest};
        let (mut app, base) = context_app("file-review-reads");
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        app.model.push_event(FileEvent {
            kind: TouchKind::Read,
            source: TouchSource::Tool("read".into()),
            start: ts(5),
            end: ts(5),
            ..app.model.events[0].clone()
        });
        app.model.action_filter =
            Some(ActionFilter { actions: [Action::Read].into(), fs_during: Default::default(), scripts_only: false });
        app.rebuild();
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('d')));
        let GitRequest::FileHead { .. } = rx.try_recv().unwrap() else {
            panic!("HEAD is read once when the checkout is chosen")
        };
        let shown = screen(&app);
        assert!(
            shown.contains("Read only in this scope · no recorded edit") && shown.contains("filter:read"),
            "the filter that scopes the review stays visible: {shown}"
        );
        assert!(!shown.contains("unavailable"), "{shown}");
        app.handle_key(key(KeyCode::Enter));
        let shown = screen_at(&app, 140);
        assert!(shown.contains("No recorded edit to inspect in view (all sessions · actions read (F)). HEAD → work now and Commits are still available"), "{shown}");
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::InspectFile { checkout, rel, source, .. } = rx.try_recv().unwrap() else {
            panic!("file pair request expected")
        };
        assert_eq!(
            (checkout.0, rel, source),
            (app.model.roots[0].path.clone(), "main.rs".into(), FilePairSource::HeadWork)
        );
        assert!(screen(&app).contains("Reading this path"));
        assert!(rx.try_recv().is_err(), "one request, nothing on redraw");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_never_invents_a_baseline_or_an_author() {
        use antty::context::{AttributionEvidence, ContentFacts, ContentState, ObservationEvidence};
        let (mut app, base) = context_app("file-review-baseline");
        let window = (3, 0, AttributionEvidence::WindowMatched);
        for (seq, at, attribution) in
            [(1, 100, AttributionEvidence::Unattributed), (2, 200, AttributionEvidence::TransitionUncertain), window]
        {
            app.model.push_event(FileEvent {
                who: Model::YOU,
                rel: "main.rs".into(),
                scope: Scope::Project(0),
                kind: TouchKind::Write,
                source: TouchSource::Watcher,
                start: ts(at),
                end: ts(at),
                tool_call_id: None,
                detail: EventDetail::Fs { change: antty::model::FsChange::Modified, diff: None },
                context: EventContext::Unknown,
                time_evidence: TimeEvidence::Recorded,
                content: Some(ContentFacts { before: None, after: ContentState::Text("watched\n".into()) }),
                observation: Some(ObservationEvidence {
                    observer: uuid::Uuid::from_u128(9),
                    seq,
                    received_at: ts(at),
                    captured_at: Some(ts(at)),
                    attribution,
                }),
                rename: None,
                unavailable_author: None,
            });
        }
        app.rebuild();
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Enter));
        let shown = screen(&app);
        assert!(
            shown.contains("fs modified  author uncertain (checkout was switching)")
                && shown.contains("fs modified  unattributed watcher change"),
            "{shown}"
        );
        assert_eq!(
            shown.matches("fs modified  you").count(),
            1,
            "only the window-matched receipt names an author: {shown}"
        );
        let wide = screen_at(&app, 140);
        assert!(
            wide.contains("○ author unknown")
                && wide.contains("░ checkout switching")
                && !wide.contains("r read")
                && !wide.contains("+ several"),
            "the legend explains the strip's own glyphs, and only those: {wide}"
        );
        assert!(
            screen_at(&app, 140).contains("fs modified  you · matched by tool-call window"),
            "{}",
            screen_at(&app, 140)
        );
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        let shown = screen(&app);
        assert!(shown.contains("No patch for this recorded change: baseline unavailable in this context"), "{shown}");
        assert!(!shown.contains("-x") && !shown.contains("+watched"), "the disk is never the baseline: {shown}");
        app.handle_key(key(KeyCode::Char('D')));
        assert!(app.launch.is_none());
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_history_withholds_late_bytes_and_disables_live_actions() {
        use antty::context::{AttributionEvidence, ContentFacts, ContentState, ObservationEvidence};
        let (mut app, base) = context_app("file-review-history");
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        app.model.push_event(FileEvent {
            who: Model::YOU,
            rel: "main.rs".into(),
            scope: Scope::Project(0),
            kind: TouchKind::Write,
            source: TouchSource::Watcher,
            start: ts(3),
            end: ts(3),
            tool_call_id: None,
            detail: EventDetail::Fs { change: antty::model::FsChange::Modified, diff: None },
            context: EventContext::Observed(ContextId { observer: uuid::Uuid::from_u128(7), sequence: 1 }),
            time_evidence: TimeEvidence::Recorded,
            content: Some(ContentFacts {
                before: Some(ContentState::Text("x\n".into())),
                after: ContentState::Text("late-bytes\n".into()),
            }),
            observation: Some(ObservationEvidence {
                observer: uuid::Uuid::from_u128(9),
                seq: 1,
                received_at: ts(3),
                captured_at: Some(ts(6)),
                attribution: AttributionEvidence::Unattributed,
            }),
            rename: None,
            unavailable_author: None,
        });
        app.rebuild();
        history_at(&mut app, 4);
        select_file(&mut app, "main.rs");
        let before = (app.ui.selected, app.view.cursor);
        app.handle_key(key(KeyCode::Char('d')));
        let shown = screen_at(&app, 140);
        assert!(
            shown.contains("FILES › repo › What to compare")
                && shown.contains("checkout repo · history at ")
                && shown.contains("recorded unborn HEAD main"),
            "{shown}"
        );
        assert!(shown.contains("Uncommitted changes · HEAD → work now — unavailable"), "{shown}");
        assert!(shown.contains("history shows a past instant; the live disk is not evidence for it"), "{shown}");
        assert!(
            shown.contains("Commits affecting this path — unavailable") && shown.contains("No commits yet"),
            "recorded unborn HEAD: {shown}"
        );
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(review_page(&app), "actions");
        assert!(app.ui.flash.as_deref().is_some_and(|f| f.starts_with("history shows a past instant")));
        assert!(rx.try_recv().is_err(), "no live read in history");
        app.handle_key(key(KeyCode::Char('k')));
        app.handle_key(key(KeyCode::Enter));
        app.handle_key(key(KeyCode::Enter));
        let shown = screen_at(&app, 140);
        assert!(shown.contains("content captured after") && !shown.contains("late-bytes"), "{shown}");
        app.handle_key(key(KeyCode::Char('D')));
        assert!(app.launch.is_none(), "no patch of bytes read after the instant");
        for _ in 0..3 {
            app.handle_key(key(KeyCode::Char('q')));
        }
        assert_eq!((app.ui.mode, app.ui.selected, app.view.cursor), (Mode::Normal, before.0, before.1));
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_replies_route_by_page_and_survive_help() {
        use antty::compare::{FileStatus, PairContent};
        use antty::context::{ContentState, Oid};
        use antty::git::{FileCommit, FileEndpoint, FileHistory, FilePair, FilePairSource, GitAnswer, GitRequest};
        use std::sync::Arc;
        let (mut app, base) = context_app("file-review-replies");
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        let oid = |c: char| Oid::parse(&c.to_string().repeat(40)).unwrap();
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('d')));
        let GitRequest::FileHead { request_id: head, .. } = rx.try_recv().unwrap() else { panic!("HEAD read") };
        assert!(screen(&app).contains("checkout repo · reading HEAD…"));
        let main = HeadState::Symbolic { full_ref: "refs/heads/main".into(), commit: Some(oid('b')) };
        assert!(app.handle_git_result(head, Ok(GitAnswer::Head(main))));
        assert!(screen(&app).contains("checkout repo · HEAD main @ bbbbbbb · read when opened"), "{}", screen(&app));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::InspectFile { request_id: first, .. } = rx.try_recv().unwrap() else { panic!("pair request") };
        app.handle_key(key(KeyCode::Char('q')));
        assert!(!app.handle_git_result(first, Err("late pair".into())), "backing out drops the reply");
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::InspectFile { request_id: second, .. } = rx.try_recv().unwrap() else { panic!("pair request") };
        app.handle_key(key(KeyCode::Char('?')));
        let text = Arc::new(ContentState::Text("x\n".into()));
        let pair = FilePair {
            rel: "main.rs".into(),
            endpoints: [FileEndpoint::Head(HeadState::Detached(oid('a'))), FileEndpoint::Work { captured_at: ts(9) }],
            entries: [None, None],
            status: FileStatus::Identical,
            content: PairContent { sides: [text.clone(), text], patch: None, patch_note: "No text changes" },
        };
        assert!(app.handle_git_result(second, Ok(GitAnswer::FilePair(Arc::new(pair)))));
        assert_eq!(app.ui.mode, Mode::Help, "a reply never closes Help");
        app.handle_key(key(KeyCode::Esc));
        assert_eq!(review_page(&app), "pair");
        assert!(
            screen_at(&app, 140).contains(ui::file_review::HEAD_WORK_SCOPE),
            "the result says what it compares: {}",
            screen_at(&app, 140)
        );
        let shown = screen(&app);
        assert!(
            shown.contains("No difference from HEAD in the file read at")
                && shown.contains("A detached HEAD @ aaaaaaa"),
            "{shown}"
        );
        assert!(
            !shown.contains("h/l side") && !shown.contains("> A") && !shown.contains("> B"),
            "one text, no side to switch: {shown}"
        );
        let side = |app: &App| match app.ui.file_review.as_ref().and_then(|r| r.pages.last()) {
            Some(ui::file_review::Page::Pair(pair)) => pair.cursor.side,
            _ => panic!("pair"),
        };
        let before = side(&app);
        app.handle_key(key(KeyCode::Char(if before == 0 { 'l' } else { 'h' })));
        assert_eq!(side(&app), before, "h/l have no other text to move to");
        assert!(
            shown.contains("checkout repo · detached HEAD @ aaaaaaa · moved since opened"),
            "a later HEAD read updates the header: {shown}"
        );
        app.handle_key(key(KeyCode::Char('q')));

        // Present on disk but excluded from the capture: never `absent`, and one text to read.
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::InspectFile { request_id: excluded, .. } = rx.try_recv().unwrap() else {
            panic!("pair request")
        };
        let none = Arc::new(ContentState::Absent);
        let pair = FilePair {
            rel: "main.rs".into(),
            endpoints: [FileEndpoint::Head(HeadState::Detached(oid('a'))), FileEndpoint::Work { captured_at: ts(9) }],
            entries: [None, None],
            status: FileStatus::OutsideCapture("ignored or excluded"),
            content: PairContent { sides: [none.clone(), none], patch: None, patch_note: "" },
        };
        assert!(app.handle_git_result(excluded, Ok(GitAnswer::FilePair(Arc::new(pair)))));
        let shown = screen(&app);
        let b = shown.lines().find(|l| l.contains("B work captured")).expect("B endpoint");
        assert!(b.contains(": not captured") && !b.contains("absent"), "{shown}");
        assert!(shown.contains("A only · B was not captured") && !shown.contains("h/l side"), "{shown}");
        app.handle_key(key(KeyCode::Char('q')));

        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::FileHistory { request_id, anchor: None, skip: 0, .. } = rx.try_recv().unwrap() else {
            panic!("history from live HEAD")
        };
        let commit = |c: char, subject: &str| FileCommit {
            oid: oid(c),
            subject: subject.into(),
            committed: None,
            branches: Vec::new(),
        };
        let page = FileHistory {
            anchor: Some(oid('a')),
            head: Some(HeadState::Symbolic { full_ref: "refs/heads/main".into(), commit: Some(oid('a')) }),
            commits: vec![commit('a', "merge"), commit('b', "edit")],
            has_more: true,
            next_skip: 51,
        };
        assert!(app.handle_git_result(request_id, Ok(GitAnswer::FileHistory(Arc::new(page)))));
        let shown = screen(&app);
        assert!(
            shown.contains("Git history · reachable from HEAD main @ aaaaaaa") && shown.contains("More commits"),
            "{shown}"
        );
        app.handle_key(key(KeyCode::End));
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::FileHistory { request_id, anchor, skip: 51, .. } = rx.try_recv().unwrap() else {
            panic!("next page")
        };
        assert_eq!(anchor, Some(oid('a')), "later pages reuse the first anchor");
        let page = FileHistory {
            anchor: Some(oid('a')),
            head: None,
            commits: vec![commit('c', "root")],
            has_more: false,
            next_skip: 52,
        };
        assert!(app.handle_git_result(request_id, Ok(GitAnswer::FileHistory(Arc::new(page)))));
        assert!(screen(&app).contains("ccccccc  root") && !screen(&app).contains("More commits"));
        app.handle_key(key(KeyCode::Home));
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::FileParents { request_id, commit: asked, .. } = rx.try_recv().unwrap() else {
            panic!("parents")
        };
        assert_eq!(asked, oid('a'));
        assert!(app.handle_git_result(request_id, Ok(GitAnswer::FileParents(vec![oid('d'), oid('e')]))));
        assert_eq!(review_page(&app), "parents");
        assert!(screen(&app).contains("parent 2  eeeeeeee"));
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::InspectFile { source, .. } = rx.try_recv().unwrap() else {
            panic!("pair against the first parent")
        };
        assert_eq!(source, FilePairSource::Commit { commit: oid('a'), parent: Some(oid('d')) });
        app.handle_key(key(KeyCode::Char('q')));
        app.handle_key(key(KeyCode::Char('q')));
        assert_eq!(review_page(&app), "commits", "back to the same commit");
        app.handle_key(key(KeyCode::End));
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::FileParents { request_id, .. } = rx.try_recv().unwrap() else { panic!("parents") };
        assert!(app.handle_git_result(request_id, Ok(GitAnswer::FileParents(Vec::new()))));
        let GitRequest::InspectFile { request_id, source, .. } = rx.try_recv().unwrap() else { panic!("root pair") };
        assert_eq!(source, FilePairSource::Commit { commit: oid('c'), parent: None });
        let shown = screen(&app);
        assert!(
            shown.contains("Subject: root") && !shown.contains("in history from"),
            "the subject stays; the anchor the header already names does not repeat: {shown}"
        );
        for _ in 0..4 {
            app.handle_key(key(KeyCode::Char('q')));
        }
        assert_eq!(app.ui.mode, Mode::Normal);
        assert!(!app.handle_git_result(request_id, Err("late".into())), "closing drops every reply");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_history_errors_retry_and_parents_show_progress() {
        use antty::git::{FileCommit, FileHistory, GitAnswer, GitRequest};
        let (mut app, base) = context_app("file-review-retry");
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('d')));
        let GitRequest::FileHead { .. } = rx.try_recv().unwrap() else { panic!("HEAD read") };
        app.handle_key(key(KeyCode::Char('G')));
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::FileHistory { request_id, .. } = rx.try_recv().unwrap() else { panic!("history request") };
        assert!(app.handle_git_result(request_id, Err("object store unavailable".into())));
        let shown = screen_at(&app, 140);
        assert!(
            shown.contains("Git history unavailable: object store unavailable")
                && shown.contains("Enter try again · q back to what to compare"),
            "{shown}"
        );
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::FileHistory { request_id, anchor: None, skip: 0, .. } = rx.try_recv().unwrap() else {
            panic!("the same page again")
        };
        let oid = antty::context::Oid::parse(&"c".repeat(40)).unwrap();
        // A scanned page can hold no change to the path and still have more to scan.
        let empty =
            FileHistory { anchor: Some(oid.clone()), head: None, has_more: true, next_skip: 50, commits: Vec::new() };
        assert!(app.handle_git_result(request_id, Ok(GitAnswer::FileHistory(std::sync::Arc::new(empty)))));
        let shown = screen_at(&app, 140);
        assert!(
            shown.contains("No change to this exact path in the commits scanned so far")
                && shown.contains("> More commits")
                && shown.contains("Enter load more commits"),
            "{shown}"
        );
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::FileHistory { request_id, skip: 50, .. } = rx.try_recv().unwrap() else {
            panic!("the next page")
        };
        let at = antty::model::Ts::from_timestamp(1_767_225_600, 0).unwrap();
        let page = FileHistory {
            anchor: Some(oid.clone()),
            head: None,
            has_more: false,
            next_skip: 51,
            commits: vec![FileCommit {
                oid: oid.clone(),
                subject: "edit".into(),
                committed: Some(at),
                branches: Vec::new(),
            }],
        };
        assert!(app.handle_git_result(request_id, Ok(GitAnswer::FileHistory(std::sync::Arc::new(page)))));
        let date = at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M UTC%:z").to_string();
        assert!(
            screen_at(&app, 140).contains(&format!("ccccccc  {date}  edit"))
                && screen_at(&app, 140).contains("Enter open change")
        );
        app.handle_key(key(KeyCode::Enter));
        assert!(matches!(rx.try_recv().unwrap(), GitRequest::FileParents { .. }));
        assert!(screen_at(&app, 140).contains(&format!("ccccccc  {date}  edit  · reading parents…")));
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_branch_names_and_cells_keep_lane_colours() {
        let (mut app, base) = context_app("file-review-colours");
        app.model.events[0].context =
            EventContext::Observed(ContextId { observer: uuid::Uuid::from_u128(7), sequence: 1 });
        app.rebuild();
        app.ui.sidebar = ui::Sidebar::Off;
        select_file(&mut app, "main.rs");
        let timeline = context_frame(&mut app);
        let lane = context_lane_fg(&app, &timeline, 0);
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Enter));
        // The patch page: its provenance line is not under a selection highlight.
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(review_page(&app), "patch");
        let buffer = context_frame(&mut app);
        let area = Rect::new(0, 0, 150, 32);
        let (_, cells) = token(&buffer, area, "on branch main").unwrap_or_else(|| panic!("{}", buffer_text(&buffer)));
        assert!(
            cells[..10].iter().all(|c| c.fg != lane) && cells[10..].iter().all(|c| c.fg == lane),
            "the branch name, and only it, takes its lane colour"
        );
        let (_, strip) = token(&buffer, area, "▲").unwrap();
        assert_eq!(strip[0].fg, lane, "the selected cell keeps its branch's colour");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_failed_comparison_retries_in_place() {
        use antty::git::{FilePairSource, GitRequest};
        let (mut app, base) = context_app("file-review-pair-retry");
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('d')));
        let GitRequest::FileHead { .. } = rx.try_recv().unwrap() else { panic!("HEAD read") };
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::InspectFile { request_id, .. } = rx.try_recv().unwrap() else { panic!("pair request") };
        assert!(app.handle_git_result(request_id, Err("Checkout changed during capture; retry".into())));
        let shown = screen(&app);
        assert!(
            shown.contains("Enter tries again") && shown.contains("q back to what to compare · Enter try again"),
            "{shown}"
        );
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::InspectFile { source, .. } = rx.try_recv().unwrap() else {
            panic!("the same comparison again")
        };
        assert_eq!((source, review_page(&app)), (FilePairSource::HeadWork, "pair"));
        assert!(screen(&app).contains("Reading this path"));
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn file_review_pinned_tree_anchors_history_at_its_commit() {
        use antty::git::{ContentRef, GitRequest, TreeEntry};
        let (mut app, base) = context_app("file-review-pinned");
        let (tx, rx) = std::sync::mpsc::channel();
        app.git_tx = Some(tx);
        let oid = antty::context::Oid::parse(&"b".repeat(40)).unwrap();
        app.spec.source = TreeSource::Pinned {
            checkout: CheckoutId(app.model.roots[0].path.clone()),
            commit: oid.clone(),
            tree: oid.clone(),
            label: "main".into(),
        };
        app.pinned = Some(std::sync::Arc::new(vec![TreeEntry {
            rel: "main.rs".into(),
            kind: antty::context::PathKind::Regular,
            mode: 0o100644,
            content: ContentRef::GitBlob { repo: base.clone(), oid: oid.clone() },
        }]));
        app.rebuild();
        select_file(&mut app, "main.rs");
        app.handle_key(key(KeyCode::Char('d')));
        let shown = screen(&app);
        assert!(
            shown.contains("FILES › repo › What to compare")
                && shown.contains("checkout repo · pinned tree main @ bbbbbbb")
                && shown.contains("What changed this exact path in history from main @ bbbbbbb?"),
            "{shown}"
        );
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Enter));
        let GitRequest::FileHistory { anchor, .. } = rx.try_recv().unwrap() else { panic!("history request") };
        assert_eq!(anchor, Some(oid), "the pinned commit, never today's HEAD");
        drop(app);
        std::fs::remove_dir_all(base).unwrap();
    }

    // ---------------------------------------------------------------------------
    // script runs in Detail
    // ---------------------------------------------------------------------------

    struct ScriptRunApp {
        app: App,
        base: std::path::PathBuf,
        script: String,
        session_dir: std::path::PathBuf,
    }

    fn omp_call(
        id: &str,
        tool: &str,
        args: serde_json::Value,
        (start, end): (i64, i64),
        error: bool,
    ) -> [serde_json::Value; 2] {
        [
            serde_json::json!({"type": "custom", "customType": "tool_execution_start",
                "data": {"toolCallId": id, "toolName": tool, "startedAt": ts(start).to_rfc3339(), "args": args}}),
            serde_json::json!({"type": "message", "message": {"role": "toolResult", "toolCallId": id,
                "toolName": tool, "details": {}, "isError": error, "timestamp": ts(end).timestamp_millis()}}),
        ]
    }

    impl ScriptRunApp {
        /// Checkout `repo` observed on main over 0–1000 s, plus an unobserved second checkout
        /// `side`; sessions write and run `<base>/tmp/helper.py`, outside both.
        fn new(name: &str) -> Self {
            let base = std::env::temp_dir().join(format!("antty-script-run-test-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            for dir in ["repo", "side"] {
                std::fs::create_dir_all(base.join(dir)).unwrap();
            }
            let root = base.join("repo").canonicalize().unwrap();
            let side = base.join("side").canonicalize().unwrap();
            let mut app = test_app_with_roots(vec![root.clone(), side], &base.join("state"));
            let checkout = CheckoutId(root.clone());
            let mut batch = ObservationBatch::new(checkout.clone(), 1);
            batch.contexts.push(CheckoutContext {
                id: ContextId { observer: uuid::Uuid::from_u128(9), sequence: 1 },
                checkout,
                head: HeadState::Symbolic { full_ref: "refs/heads/main".into(), commit: None },
                first_observed: ts(0),
                last_observed: ts(1000),
            });
            app.model.install_observation(&batch);
            let session_dir = base.join("omp/project");
            std::fs::create_dir_all(&session_dir).unwrap();
            let script = base.join("tmp/helper.py").to_string_lossy().into_owned();
            Self { app, base, script, session_dir }
        }

        /// Append `records` to the session log and deliver only those, as the tailer does.
        fn send(&mut self, session: &str, records: Vec<serde_json::Value>) {
            self.send_in(session, 0, records);
        }

        /// As `send`, for a session launched in checkout `root`.
        fn send_in(&mut self, session: &str, root: usize, mut records: Vec<serde_json::Value>) {
            use std::io::Write;
            let file = self.session_dir.join(format!("{session}.jsonl"));
            if !file.exists() {
                records.insert(
                    0,
                    serde_json::json!({"type": "session", "version": 3, "id": session,
                        "timestamp": ts(0).to_rfc3339(), "cwd": self.app.model.roots[root].path.to_string_lossy()}),
                );
            }
            let mut log = std::fs::OpenOptions::new().create(true).append(true).open(&file).unwrap();
            log.write_all(records.iter().map(|r| format!("{r}\n")).collect::<String>().as_bytes()).unwrap();
            self.app.handle_message(crate::Msg::Records {
                harness: antty::sessions::Harness::Omp,
                project_dir: self.session_dir.clone(),
                participant_file: file,
                records,
            });
            self.app.rebuild();
        }

        fn participant_row(&mut self, session: &str) -> antty::model::ParticipantId {
            let who = self.app.model.file_participant[&self.session_dir.join(format!("{session}.jsonl"))];
            self.app.ui.selected =
                self.app.rows.iter().position(|r| matches!(r, Row::Participant(p, _) if *p == who)).unwrap();
            who
        }

        fn runs(&self) -> Vec<(antty::model::ParticipantId, String)> {
            ui::detail::resolve_items(&self.app.as_ref())
                .into_iter()
                .filter_map(|item| match item {
                    ui::DetailItem::ScriptRun { who, id } => Some((who, id)),
                    _ => None,
                })
                .collect()
        }

        fn text(&self, item: &ui::DetailItem) -> String {
            ui::detail::detail_lines(&self.app.as_ref(), item, 200)
                .iter()
                .map(|line| line.spans.iter().map(|s| s.content.as_ref()).collect::<String>() + "\n")
                .collect()
        }

        /// A watcher change in the checkout that attribution matched to `(who, id)`'s window.
        fn attributed_change(&mut self, who: antty::model::ParticipantId, id: &str, rel: &str, at: i64) -> usize {
            let context = self.app.model.resolve_context(0, ts(at), ts(at), TimeEvidence::Recorded);
            assert!(matches!(context, EventContext::Observed(_)));
            self.app.model.push_event(FileEvent {
                who,
                rel: rel.into(),
                scope: Scope::Project(0),
                kind: TouchKind::Write,
                source: TouchSource::Window("bash".into()),
                start: ts(at),
                end: ts(at),
                tool_call_id: Some(id.into()),
                detail: EventDetail::Fs { change: antty::model::FsChange::Modified, diff: None },
                context,
                time_evidence: TimeEvidence::Recorded,
                content: None,
                observation: Some(antty::context::ObservationEvidence {
                    observer: uuid::Uuid::from_u128(9),
                    seq: at as u64,
                    received_at: ts(at),
                    captured_at: Some(ts(at)),
                    attribution: antty::context::AttributionEvidence::WindowMatched,
                }),
                rename: None,
                unavailable_author: None,
            });
            self.app.rebuild();
            self.app.model.events.len() - 1
        }
    }

    impl Drop for ScriptRunApp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn script_run_detail_shows_each_attempt_with_its_own_revision_and_effects() {
        let mut f = ScriptRunApp::new("detail");
        let script = f.script.clone();
        let command = format!("python3 {script}");
        let w1 = serde_json::json!({"path": script, "content": "print(1)\n"});
        f.send("main", omp_call("w1", "write", w1, (10, 11), false).to_vec());
        // Detail is open before the run arrives: the live update exposes it without a new file event.
        let who = f.participant_row("main");
        f.app.handle_key(key(KeyCode::Enter));
        assert!(f.runs().is_empty());
        let events = f.app.model.events.len();
        f.send("main", omp_call("r1", "bash", serde_json::json!({"command": command}), (30, 32), false).to_vec());
        assert_eq!(f.app.model.events.len(), events, "a run is not a file event");
        assert_eq!(f.runs(), [(who, "r1".to_owned())]);
        let mut records = Vec::new();
        records.extend(omp_call(
            "w2",
            "write",
            serde_json::json!({"path": script, "content": "print(2)\n"}),
            (50, 51),
            false,
        ));
        records.extend(omp_call("r2", "bash", serde_json::json!({"command": command}), (70, 72), true));
        f.send("main", records);
        let effect = f.attributed_change(who, "r1", "out.txt", 31);
        // A session that only reads the script has no run.
        f.send("reader", omp_call("rd", "read", serde_json::json!({"path": script}), (80, 81), false).to_vec());
        assert_eq!(f.app.model.script_runs.len(), 2);

        assert_eq!(f.app.ui.mode, Mode::Detail);
        assert_eq!(f.runs(), [(who, "r2".to_owned()), (who, "r1".to_owned())], "newest first");
        let first = f.text(&ui::DetailItem::ScriptRun { who, id: "r1".into() });
        for want in [
            "Last recorded revision:",
            "Outcome: tool reported completion",
            "Changes attributed to this call:",
            "out.txt",
            "Recorded file text (not verified as executed):",
            "print(1)",
        ] {
            assert!(first.contains(want), "{want}: {first}");
        }
        assert!(first.contains(&format!("Command: {command}")), "{first}");
        assert!(!first.contains("print(2)"), "{first}");
        let second = f.text(&ui::DetailItem::ScriptRun { who, id: "r2".into() });
        for want in [
            "Last recorded revision:",
            "print(2)",
            "Outcome: tool reported failure",
            "No captured effects; effects unknown",
        ] {
            assert!(second.contains(want), "{want}: {second}");
        }
        assert!(!second.contains("print(1)") && !second.contains("out.txt"), "{second}");

        // Reverse links on the revision and on the attributed change.
        let w1 = f.app.model.events.iter().position(|e| e.tool_call_id.as_deref() == Some("w1")).unwrap();
        assert!(f.text(&ui::DetailItem::Event(w1)).contains("Last recorded revision for script run"));
        assert!(f.text(&ui::DetailItem::Event(effect)).contains("Attributed to script call"));

        // The script's own leaf lists both attempts beside its writes.
        let leaf = f.app.tree.nodes.iter().position(|n| !n.is_dir && n.events.contains(&w1)).unwrap();
        f.app.rows.push(Row::Node(leaf));
        f.app.ui.selected = f.app.rows.len() - 1;
        assert_eq!(f.runs().len(), 2);
        let items = ui::detail::resolve_items(&f.app.as_ref());
        assert_eq!(items.iter().filter(|i| matches!(i, ui::DetailItem::Event(_))).count(), 2);
        let shown = screen_at_size(&f.app, 150, 40);
        assert!(shown.contains("script run  failed") && shown.contains("script run  completed"), "{shown}");

        // Action-filtered lists stay event-only.
        f.participant_row("main");
        f.app.model.action_filter = Some(antty::filter::ActionFilter::default());
        assert!(f.runs().is_empty());
        assert!(ui::detail::runs_hidden_by_filter(&f.app.as_ref()), "the filter's omission is announced");
        let mut keeps_effect = antty::filter::ActionFilter::default();
        keeps_effect.fs_during.insert("bash".into());
        f.app.model.action_filter = Some(keeps_effect);
        let filtered = f.text(&ui::DetailItem::Event(effect));
        f.app.model.action_filter = Some(antty::filter::ActionFilter::default());
        assert!(filtered.contains("Script-run links hidden by action filter"), "{filtered}");
        assert!(!filtered.contains("Attributed to script call"), "hidden runs are not named: {filtered}");
        assert!(
            screen_at_size(&f.app, 150, 40).contains("script runs hidden by action filter · q, F, a, Enter shows them")
        );
        let run_date = ts(30).with_timezone(&chrono::Local).format("Run: %Y-%m-%d").to_string();
        let first = f.text(&ui::DetailItem::ScriptRun { who, id: "r1".into() });
        assert!(first.contains(&run_date), "{first}");

        // The hint's path really restores runs, even after the filename-only filter.
        f.app.model.action_filter = None;
        f.app.ui.mode = Mode::Normal;
        f.app.rebuild();
        f.participant_row("main");
        for code in [KeyCode::Char('F'), KeyCode::Char('G'), KeyCode::Char(' '), KeyCode::Enter] {
            f.app.handle_key(key(code));
        }
        assert!(f.app.model.action_filter.as_ref().is_some_and(|filter| filter.scripts_only));
        for code in [KeyCode::Char('F'), KeyCode::Char('a'), KeyCode::Enter] {
            f.app.handle_key(key(code));
        }
        assert!(f.app.model.action_filter.is_none(), "a restores the unfiltered view");
        f.participant_row("main");
        assert_eq!(f.runs().len(), 2);
        // A caller's list leads with the outcome; a reverse link leads the changed file's Detail.
        f.app.handle_key(key(KeyCode::Enter));
        assert!(screen_at_size(&f.app, 80, 24).contains("run  failed  helper.py"), "the filename survives 80 columns");
        let effect_text = f.text(&ui::DetailItem::Event(effect));
        let link = effect_text.find("Attributed to script call").unwrap();
        assert!(effect_text.find("Checkout:").is_none_or(|checkout| link < checkout), "{effect_text}");
    }

    #[test]
    fn script_run_detail_respects_scope_and_history_cutoff() {
        let mut f = ScriptRunApp::new("scope");
        let script = f.script.clone();
        let mut records = Vec::new();
        records.extend(omp_call(
            "w1",
            "write",
            serde_json::json!({"path": script, "content": "print(1)\n"}),
            (10, 11),
            false,
        ));
        records.extend(omp_call(
            "r1",
            "bash",
            serde_json::json!({"command": format!("python3 {script}")}),
            (30, 32),
            false,
        ));
        records.extend(omp_call(
            "r2",
            "bash",
            serde_json::json!({"command": format!("python3 {script}")}),
            (70, 72),
            true,
        ));
        f.send("main", records);
        f.send_in(
            "side",
            1,
            omp_call("r3", "bash", serde_json::json!({"command": format!("python3 {script}")}), (40, 42), false)
                .to_vec(),
        );
        let side = f.participant_row("side");
        let side_row = f.app.rows[f.app.ui.selected];
        assert_eq!(f.runs(), [(side, "r3".to_owned())]);
        let who = f.participant_row("main");
        let row = f.app.rows[f.app.ui.selected];
        assert_eq!(f.runs().len(), 2);
        // Narrowed views can drop participant rows; select them explicitly to test admission.
        let select = |f: &mut ScriptRunApp, row| {
            f.app.rows.push(row);
            f.app.ui.selected = f.app.rows.len() - 1;
        };

        command(&mut f.app, "scope unknown");
        select(&mut f, row);
        assert!(f.runs().is_empty(), "runs in an observed context are outside the unknown scope");
        command(&mut f.app, "scope all");

        // r2 started (70) but had not completed (72): neither the attempt nor its outcome shows.
        history_at(&mut f.app, 71);
        select(&mut f, row);
        assert_eq!(f.runs(), [(who, "r1".to_owned())]);
        // History is restricted to `repo`; a run executed in `side` stays out.
        select(&mut f, side_row);
        assert!(f.runs().is_empty());
    }
}
