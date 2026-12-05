//! Terminal UI pieces shared by the antty and formi binaries: highlight colours,
//! the timeline ruler and handing the terminal to a child process.

use std::borrow::Cow;
use std::ffi::OsString;
use std::fmt::Write;

use chrono::Timelike;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::model::Ts;
use crate::stats::UsageTotals;
use crate::timeline::{Column, View};
pub const SELECTED_BG: Color = Color::Rgb(50, 70, 130);
pub const CURSOR_BG: Color = Color::Rgb(40, 40, 60);
/// Text drawn on SELECTED_BG/CURSOR_BG. Explicit RGB so it stays light when the terminal's
/// default foreground is dark (light themes).
pub const HIGHLIGHT_FG: Color = Color::Rgb(235, 235, 235);
/// Status bar band while the view is restricted (scope, tree, history or filter): a tmux-style
/// bar under HIGHLIGHT_FG. Explicit RGB, so it reads the same on light and dark themes.
pub const BAND_BG: Color = Color::Rgb(36, 38, 54);
/// Strip pills for active restrictions that were not applied most recently.
pub const PILL_BG: Color = Color::Rgb(66, 68, 92);
/// The restriction applied most recently. Not a branch palette hue, and lighter than PILL_BG,
/// so SELECTED_BG keeps meaning only "cursor". HIGHLIGHT_FG on it is about 5:1.
pub const APPLIED_BG: Color = Color::Rgb(22, 110, 100);

/// Sessions (and formi projects) active this recently are never folded.
pub const LIVE_HOURS: i64 = 2;

/// Fold-strip cell: bar height is the number of folded rows active (▄ 1, ▆ 2, █ 3+);
/// a lone hit keeps its colour, 2+ are DarkGray. Shape carries the count under NO_COLOR.
pub fn fold_glyph(hits: usize, lone: Option<Color>) -> (char, Option<Color>) {
    match hits {
        0 => (' ', None),
        1 => ('▄', lone),
        2 => ('▆', Some(Color::DarkGray)),
        _ => ('█', Some(Color::DarkGray)),
    }
}

pub fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    let horizontal = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1]);
    horizontal[1]
}

/// Help overlay content: (section title, [(keys, description)]), in display order.
pub type HelpSections = &'static [(&'static str, &'static [(&'static str, &'static str)])];

/// Width of the keys column; descriptions start one column after it.
const HELP_KEYS: usize = 16;

/// The help overlay: 60% wide, but nearly full width on narrow terminals so descriptions stay readable.
pub fn help_rect(root: Rect) -> Rect {
    centered_rect(if root.width < 120 { 90 } else { 60 }, 80, root)
}

/// Greedy word wrap to `width` columns; a word longer than a line is split.
pub fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut line = String::new();
    for word in text.split_whitespace() {
        let mut word: Vec<char> = word.chars().collect();
        while word.len() > width {
            if !line.is_empty() {
                out.push(std::mem::take(&mut line));
            }
            out.push(word.drain(..width).collect());
        }
        let len = line.chars().count();
        if len > 0 && len + 1 + word.len() > width {
            out.push(std::mem::take(&mut line));
        }
        if !line.is_empty() {
            line.push(' ');
        }
        line.extend(word);
    }
    if !line.is_empty() || out.is_empty() {
        out.push(line);
    }
    out
}

/// Help lines for an overlay `width` columns wide: descriptions wrap under a hanging indent,
/// and keys wider than their column get a line of their own.
fn help_layout(sections: HelpSections, width: usize) -> (Vec<Line<'static>>, Vec<usize>) {
    let mut lines = Vec::new();
    let mut headings = Vec::with_capacity(sections.len());
    let heading = Style::default().add_modifier(Modifier::BOLD);
    let desc_width = width.saturating_sub(HELP_KEYS + 1).max(12);
    let indent = " ".repeat(HELP_KEYS + 1);
    for (title, keys) in sections {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        headings.push(lines.len());
        lines.push(Line::styled(*title, heading));
        for (k, d) in keys.iter() {
            let mut lead = if k.chars().count() > HELP_KEYS {
                lines.push(Line::from(k.to_string()));
                indent.clone()
            } else {
                format!("{k:<HELP_KEYS$} ")
            };
            for chunk in wrap_words(d, desc_width) {
                lines.push(Line::from(format!("{lead}{chunk}")));
                lead.clone_from(&indent);
            }
        }
    }
    (lines, headings)
}

#[cfg(test)]
fn help_lines(sections: HelpSections, width: usize) -> Vec<Line<'static>> {
    help_layout(sections, width).0
}

/// Largest scroll offset for help drawn in `area` (border included).
pub fn help_max_scroll(sections: HelpSections, area: Rect) -> u16 {
    let (lines, headings) = help_layout(sections, usize::from(area.width.saturating_sub(2)));
    help_scroll_limit(lines.len(), headings.last().copied().unwrap_or(0), area)
}

fn help_scroll_limit(lines: usize, last_heading: usize, area: Rect) -> u16 {
    let page = usize::from(area.height.saturating_sub(2));
    lines.saturating_sub(page).max(last_heading).min(usize::from(u16::MAX)) as u16
}

/// Scroll so the section heading is the first visible line.
pub fn help_section_scroll(sections: HelpSections, area: Rect, title: &str) -> u16 {
    let Some(section) = sections.iter().position(|(heading, _)| *heading == title) else { return 0 };
    let (_, headings) = help_layout(sections, usize::from(area.width.saturating_sub(2)));
    headings[section].min(usize::from(u16::MAX)) as u16
}

pub fn render_help(f: &mut Frame, area: Rect, scroll: u16, sections: HelpSections) {
    render_help_titled(f, area, scroll, sections, "Help");
}

pub fn render_help_titled(f: &mut Frame, area: Rect, scroll: u16, sections: HelpSections, title: &str) {
    f.render_widget(Clear, area);
    let block = Block::default().borders(Borders::ALL);
    let inner = block.inner(area);
    let (lines, headings) = help_layout(sections, usize::from(inner.width));
    let total = lines.len();
    let visible = usize::from(inner.height);
    let limit = help_scroll_limit(total, headings.last().copied().unwrap_or(0), area);
    let top = usize::from(scroll.min(limit));
    let block = if visible > 0 && (top > 0 || total > visible) {
        block.title(format!("{title} · {}-{}/{}", top + 1, (top + visible).min(total), total))
    } else {
        block.title(title)
    };
    f.render_widget(block, area);
    f.render_widget(Paragraph::new(lines).scroll((top as u16, 0)), inner);
}

/// Applies one key to help open in `area`; returns true when the key closes it.
pub fn help_key(key: KeyEvent, scroll: &mut u16, area: Rect, sections: HelpSections) -> bool {
    let page = area.height.saturating_sub(2);
    let max = help_max_scroll(sections, area);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    // A taller terminal may already be drawing at a lower offset.
    *scroll = (*scroll).min(max);
    match key.code {
        KeyCode::Char('q' | '?') | KeyCode::Esc => return true,
        KeyCode::Char('d') if ctrl => *scroll = scroll.saturating_add(page / 2).min(max),
        KeyCode::Char('u') if ctrl => *scroll = scroll.saturating_sub(page / 2),
        KeyCode::Char('j') | KeyCode::Down => *scroll = scroll.saturating_add(1).min(max),
        KeyCode::Char('k') | KeyCode::Up => *scroll = scroll.saturating_sub(1),
        KeyCode::Char('g') => *scroll = 0,
        KeyCode::Char('G') => *scroll = max,
        _ => {}
    }
    false
}

pub fn truncate(s: &str, width: usize) -> String {
    if s.chars().count() <= width {
        s.to_string()
    } else {
        s.chars().take(width.saturating_sub(1)).collect::<String>() + "…"
    }
}

/// Fit prose without splitting a grapheme or charging bytes as terminal cells.
pub fn fit_head(text: &str, width: usize) -> Cow<'_, str> {
    if width == 0 {
        return Cow::Borrowed("");
    }
    if text.width() <= width {
        return Cow::Borrowed(text);
    }
    let mut remaining = width - 1;
    let mut end = 0;
    for (i, grapheme) in text.grapheme_indices(true) {
        let Some(next) = remaining.checked_sub(grapheme.width()) else { break };
        remaining = next;
        end = i + grapheme.len();
    }
    Cow::Owned(format!("{}…", &text[..end]))
}

/// Fit `text` keeping its start and end around one `…`, for labels that share a long prefix.
pub fn fit_middle(text: &str, width: usize) -> Cow<'_, str> {
    if width < 3 || text.width() <= width {
        return fit_head(text, width);
    }
    let graphemes: Vec<&str> = text.graphemes(true).collect();
    let budget = width - 1;
    let (mut head, mut head_w) = (0, 0);
    while head_w + graphemes[head].width() <= budget.div_ceil(2) {
        head_w += graphemes[head].width();
        head += 1;
    }
    let (mut tail, mut tail_w) = (graphemes.len(), 0);
    while tail > head && head_w + tail_w + graphemes[tail - 1].width() <= budget {
        tail_w += graphemes[tail - 1].width();
        tail -= 1;
    }
    Cow::Owned(format!("{}…{}", graphemes[..head].concat(), graphemes[tail..].concat()))
}

pub fn tree_width(cols: u16) -> u16 {
    (cols / 3).clamp(20, 44)
}

pub fn sidebar_width(cols: u16) -> u16 {
    34 + (cols.saturating_sub(STATS_MIN_WIDTH) / 3).min(4)
}
/// NO_COLOR: drop foreground, background, and underline colours. Background highlights become reverse video,
/// and DarkGray text (deleted files, advisors, collapsed-session bars) becomes dim.
pub fn strip_colors(buf: &mut ratatui::buffer::Buffer) {
    for cell in &mut buf.content {
        if cell.bg != Color::Reset {
            cell.modifier.insert(Modifier::REVERSED);
        }
        if cell.fg == Color::DarkGray {
            cell.modifier.insert(Modifier::DIM);
        }
        cell.fg = Color::Reset;
        cell.bg = Color::Reset;
        cell.underline_color = Color::Reset;
    }
}
fn is_boundary(start: Ts, end: Ts, col_secs: i64) -> bool {
    // Buckets are aligned to UTC seconds-since-epoch, so in a non-UTC timezone a boundary can
    // fall anywhere inside a bucket, not just at its start. Compare the local hour/day just
    // before each end of `[start, end)`: if they differ, a crossing happened somewhere within.
    let a = (start - chrono::Duration::seconds(1)).with_timezone(&chrono::Local);
    let b = (end - chrono::Duration::seconds(1)).with_timezone(&chrono::Local);
    if col_secs < 3600 { a.hour() != b.hour() } else { a.date_naive() != b.date_naive() }
}

fn tick_char(local: chrono::DateTime<chrono::Local>, secs: i64, day_boundary: bool) -> char {
    if secs >= 86400 || day_boundary {
        local.format("%a").to_string().chars().next().unwrap_or(' ')
    } else if secs > 3600 {
        ' '
    } else if secs >= 1800 {
        local.format("%H").to_string().chars().last().unwrap_or(' ')
    } else if matches!(secs, 300 | 600 | 900) {
        local.format("%M").to_string().chars().next().unwrap_or(' ')
    } else {
        local.format("%M").to_string().chars().last().unwrap_or(' ')
    }
}

pub fn fmt_span(d: chrono::Duration) -> String {
    let mut seconds = d.num_seconds().max(0);
    let mut parts = String::new();
    let mut written = 0;
    for (unit, suffix) in [(86400, "d"), (3600, "h"), (60, "m"), (1, "s")] {
        let count = seconds / unit;
        if count > 0 {
            write!(parts, "{count}{suffix}").expect("writing to a String cannot fail");
            seconds %= unit;
            written += 1;
            if written == 2 {
                break;
            }
        }
    }
    if written == 0 { "0s".to_string() } else { parts }
}

/// Omit a duration entirely rather than showing a clipped or overwritten number.
fn break_label(duration: chrono::Duration, col: i64, next_break: Option<i64>, width: i64) -> String {
    let label = format!("~{}", fmt_span(duration));
    let end = col + label.len() as i64;
    if end <= width && next_break.is_none_or(|next| end < next) { label } else { "~".to_string() }
}

pub fn render_header(f: &mut Frame, area: Rect, view: &View) {
    let width = area.width as i64;
    let secs = view.col_secs();
    let cursor_col = view.col_for(view.cursor);
    let cols: Vec<Column> = (0..width).map(|c| view.column(c)).collect();
    let buf = f.buffer_mut();

    // At col_secs < 3600 (every such level divides 3600), `origin` (a multiple of col_secs) is
    // also guaranteed a multiple of 3600 divided evenly by col_secs, so every hour mark lands
    // exactly on a bucket's `start`: label that instant directly. At coarser zooms (2h and up) a
    // local day boundary is not guaranteed to land on a bucket start (the local UTC offset need
    // not divide col_secs), so `is_boundary` finds the crossing anywhere in the bucket and we
    // label its tail instead.
    let label_instant = |start: Ts, end: Ts| -> chrono::DateTime<chrono::Local> {
        if secs < 3600 {
            start.with_timezone(&chrono::Local)
        } else {
            (end - chrono::Duration::seconds(1)).with_timezone(&chrono::Local)
        }
    };

    let breaks: Vec<_> = cols
        .iter()
        .enumerate()
        .filter_map(|(col, column)| match column {
            Column::Break { start, end } => Some((col as i64, *start, *end)),
            Column::Time { .. } | Column::GapPad { .. } => None,
        })
        .collect();
    let mut reserved = Vec::with_capacity(breaks.len());
    for (i, &(col, start, end)) in breaks.iter().enumerate() {
        let next_break = breaks.get(i + 1).map(|b| b.0);
        let shown = break_label(end - start, col, next_break, width);
        buf.set_string(area.x + col as u16, area.y, &shown, Style::default().fg(Color::DarkGray));
        // Protect both blank flanks and a space after the label so it cannot read as a time.
        reserved.push((col - 1, col + shown.len() as i64));
    }

    let mut next_free = 0i64;
    let mut force = true;
    let mut break_start: Option<Ts> = None;
    for (col, &column) in cols.iter().enumerate() {
        let (start, end) = match column {
            Column::Time { start, end } => (start, end),
            Column::Break { start, .. } => {
                force = true;
                break_start = Some(start);
                continue;
            }
            Column::GapPad { .. } => continue,
        };
        let col = col as i64;
        let local = label_instant(start, end);
        if (force || is_boundary(start, end, secs)) && col >= next_free {
            let is_month_start = local.format("%d").to_string() == "01";
            let label = if secs < 3600 {
                if force
                    && break_start.is_some_and(|b| b.with_timezone(&chrono::Local).date_naive() != local.date_naive())
                {
                    local.format("%a %H:%M").to_string()
                } else {
                    local.format("%H:%M").to_string()
                }
            } else if force || is_month_start {
                local.format("%b %d").to_string()
            } else {
                local.format("%d").to_string()
            };
            let len = label.chars().count() as i64;
            if reserved.iter().any(|&(rs, re)| col <= re && rs <= col + len) {
                continue;
            }
            let x = area.x + col as u16;
            let max = (area.x + area.width - x) as usize;
            buf.set_string(x, area.y, label.chars().take(max).collect::<String>(), Style::default().fg(Color::Gray));
            next_free = col + len + 1;
            force = false;
        }
    }

    for (col, &column) in cols.iter().enumerate() {
        let ch = match column {
            Column::Break { .. } => '~',
            Column::GapPad { .. } => ' ',
            Column::Time { start, end } => {
                let local = label_instant(start, end);
                // At day zoom, show the weekday letter. At minute zoom, show the last minute digit;
                // at 30m/1h zoom, show the last hour digit. Between 1h and 1d only mark local day
                // boundaries. At 5m/10m/15m the minute's last digit only alternates 0/5 or stays 0,
                // so show the tens digit instead (5m: 001122…, 15m: 0134).
                tick_char(local, secs, secs > 3600 && secs < 86400 && is_boundary(start, end, secs))
            }
        };
        let mut style = Style::default().fg(Color::DarkGray);
        if col as i64 == cursor_col {
            style = style.bg(CURSOR_BG).fg(HIGHLIGHT_FG);
        }
        let x = area.x + col as u16;
        buf.set_string(x, area.y + 1, ch.to_string(), style);
    }
}
pub struct Invocation {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub suspend: bool,
    /// Bytes written to the child's stdin; honored only when `suspend` is true.
    pub stdin: Option<String>,
}
/// Run `inv`; returns a flash message on failure. Suspending invocations hand the terminal to
/// the child and restore the TUI afterwards.
pub fn run(terminal: &mut ratatui::DefaultTerminal, inv: &Invocation) -> std::io::Result<Option<String>> {
    use crossterm::event::{self, Event, KeyEventKind};
    use std::io::{Write, stdout};
    use std::process::{Command, Stdio};

    let program = inv.program.to_string_lossy();
    if !inv.suspend {
        let result = Command::new(&inv.program).args(&inv.args).stdin(Stdio::null()).output();
        return Ok(match result {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(format!("{program}: not found on PATH")),
            Err(err) => Some(format!("{program}: {err}")),
            Ok(out) if !out.status.success() => Some(
                String::from_utf8_lossy(&out.stderr)
                    .lines()
                    .find(|line| !line.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{program} exited with {}", out.status)),
            ),
            Ok(_) => None,
        });
    }

    leave_tui()?;
    if inv.stdin.is_some() {
        // An earlier pager's output would stay above this one: one diff at a time.
        crossterm::execute!(
            stdout(),
            crossterm::terminal::Clear(crossterm::terminal::ClearType::All),
            crossterm::cursor::MoveTo(0, 0)
        )?;
    }
    let result = match &inv.stdin {
        None => Command::new(&inv.program).args(&inv.args).status(),
        Some(input) => {
            Command::new(&inv.program).args(&inv.args).stdin(Stdio::piped()).spawn().and_then(|mut child| {
                if let Some(mut pipe) = child.stdin.take() {
                    let _ = pipe.write_all(input.as_bytes());
                }
                child.wait()
            })
        }
    };
    crossterm::terminal::enable_raw_mode()?;
    // A pager may exit without waiting (less -F, cat, etc.). Keep its output on the
    // primary screen until the user has had a chance to read it.
    let pause = if inv.stdin.is_some() && result.is_ok() {
        crossterm::execute!(stdout(), crossterm::style::Print("\r\n-- press any key to return to antty --"))?;
        loop {
            match event::read() {
                Ok(Event::Key(key)) if key.kind == KeyEventKind::Press => break Ok(()),
                Ok(_) => {}
                Err(err) => break Err(err),
            }
        }
    } else {
        Ok(())
    };
    enter_tui(terminal)?;
    pause?;
    Ok(match result {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(format!("{program}: not found on PATH")),
        Err(err) => Some(format!("{program}: {err}")),
        Ok(status) if !status.success() => Some(format!("{program} exited with {status}")),
        Ok(_) => None,
    })
}

fn leave_tui() -> std::io::Result<()> {
    ratatui::restore();
    crossterm::execute!(std::io::stdout(), crossterm::cursor::Show)
}

fn enter_tui(terminal: &mut ratatui::DefaultTerminal) -> std::io::Result<()> {
    crossterm::execute!(std::io::stdout(), crossterm::terminal::EnterAlternateScreen)?;
    terminal.clear()?;
    terminal.hide_cursor()
}

/// Terminal mouse reporting that is switched off while a child process owns the terminal
/// and when dropped.
#[derive(Default)]
pub struct MouseCapture(bool);

impl MouseCapture {
    pub fn enabled(&self) -> bool {
        self.0
    }

    pub fn set(&mut self, enabled: bool) -> std::io::Result<()> {
        use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
        if enabled && !self.0 {
            // Also attempt cleanup if enabling fails after writing only part of the sequence.
            self.0 = true;
            crossterm::execute!(std::io::stdout(), EnableMouseCapture)?;
        } else if !enabled && self.0 {
            crossterm::execute!(std::io::stdout(), DisableMouseCapture)?;
            self.0 = false;
        }
        Ok(())
    }

    pub fn hand_off<T>(&mut self, run: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
        let enabled = self.0;
        self.set(false)?;
        let result = run()?;
        self.set(enabled)?;
        Ok(result)
    }
}

impl Drop for MouseCapture {
    fn drop(&mut self) {
        let _ = self.set(false);
    }
}

/// Stop antty like vim's `Ctrl-z`: hand the terminal back, SIGTSTP ourselves, and restore
/// the TUI once the shell resumes us (`fg`). Returns a flash message on failure.
#[cfg(unix)]
pub fn suspend(terminal: &mut ratatui::DefaultTerminal) -> std::io::Result<Option<String>> {
    leave_tui()?;
    // SAFETY: raise(3) only delivers a signal to the calling process.
    let failed = unsafe { libc::raise(libc::SIGTSTP) } != 0;
    let err = failed.then(std::io::Error::last_os_error);
    crossterm::terminal::enable_raw_mode()?;
    enter_tui(terminal)?;
    Ok(err.map(|e| format!("suspend: {e}")))
}

#[cfg(not(unix))]
pub fn suspend(_terminal: &mut ratatui::DefaultTerminal) -> std::io::Result<Option<String>> {
    Ok(Some("Ctrl-z: suspend is not supported on this platform".into()))
}

/// Narrower terminals leave no room for the panel beside the tree and timeline.
pub const STATS_MIN_WIDTH: u16 = 140;

/// Selection-vs-all comparison drawn by the stats panel.
pub struct StatsView<'a> {
    pub label: &'a str,
    pub selected: &'a crate::stats::Stats,
    pub all: &'a crate::stats::Stats,
    /// Limited to the visible timeline range.
    pub range: bool,
    /// Add a row with the selection's share of all tool calls.
    pub share: bool,
}

/// Exact below 10k, then a decimal-unit count in at most six characters.
pub fn compact(n: usize) -> String {
    compact_u64(n as u64)
}

pub fn compact_u64(n: u64) -> String {
    let (step, suffix) = if n < 10_000 {
        return n.to_string();
    } else if n < 999_950 {
        (100, 'k')
    } else if n < 999_950_000 {
        (100_000, 'M')
    } else if n < 999_950_000_000 {
        (100_000_000, 'B')
    } else if n < 999_950_000_000_000 {
        (100_000_000_000, 'T')
    } else if n < 999_950_000_000_000_000 {
        (100_000_000_000_000, 'P')
    } else {
        (100_000_000_000_000_000, 'E')
    };
    // Round to the nearest tenth without losing precision on large counts.
    let tenths = n / step + u64::from(n % step >= step / 2);
    format!("{}.{}{suffix}", tenths / 10, tenths % 10)
}

/// `n` bytes in decimal units: `512 B`, `9.2 MB`, `664.0 MB`.
pub fn bytes(n: u64) -> String {
    if n < 1000 {
        return format!("{n} B");
    }
    let mut value = n as f64 / 1000.0;
    for unit in ["kB", "MB", "GB", "TB", "PB"] {
        if value < 999.95 {
            return format!("{value:.1} {unit}");
        }
        value /= 1000.0;
    }
    format!("{value:.1} EB")
}

pub fn usd(x: f64) -> String {
    if x == 0.0 {
        "$0".into()
    } else if x < 0.01 {
        "<$0.01".into()
    } else if x < 1000.0 {
        format!("${x:.2}")
    } else {
        format!("${:.1}k", x / 1000.0)
    }
}

pub fn cost_cell(u: &UsageTotals) -> String {
    if u.responses == 0 || u.unpriced == u.responses {
        return "–".into();
    }
    let mut cost = usd(u.reported_usd + u.estimated_usd);
    if u.estimated_usd > 0.0 || u.unpriced > 0 {
        cost.insert(0, '~');
    }
    cost
}

const STATS_KPI_ROWS: usize = 8;
/// Popup column height with the full usage breakdown, including `unpriced`.
pub const STATS_USAGE_DETAIL_HEIGHT: u16 = 1 + STATS_KPI_ROWS as u16 + 7;

fn kpis(s: &crate::stats::Stats) -> [(&'static str, String); STATS_KPI_ROWS] {
    [
        ("calls", compact(s.calls)),
        ("read", compact(s.files_read)),
        ("written", compact(s.files_written)),
        ("agent", s.agent_secs.map_or_else(|| "–".into(), |secs| fmt_span(chrono::Duration::seconds(secs)))),
        ("prompts", s.prompts.map_or_else(|| "–".into(), compact)),
        ("disk", s.disk.map_or_else(|| "–".into(), bytes)),
        ("tokens", s.usage.as_ref().map_or_else(|| "–".into(), |u| compact_u64(u.tokens.total()))),
        ("cost", s.usage.as_ref().map_or_else(|| "–".into(), cost_cell)),
    ]
}

/// One labelled bar per `(label, count)` item, sorted by descending count; zero counts are
/// dropped. Labels are cut to `label_max` cells. Rows past `max_rows` fold into `+N more`.
pub fn bar_lines(items: &[(String, usize)], width: u16, max_rows: usize, label_max: usize) -> Vec<Line<'static>> {
    use ratatui::style::Stylize;
    if max_rows == 0 {
        return Vec::new();
    }
    let items = &items[..items.partition_point(|&(_, count)| count > 0)];
    let Some(&(_, max_count)) = items.first() else {
        return vec![Line::from("no tool calls").fg(Color::DarkGray)];
    };
    let label_w = items.iter().map(|(label, _)| label.width()).max().unwrap_or(0).min(label_max);
    let count_w = max_count.ilog10() as usize + 1;
    let bar_w = usize::from(width).saturating_sub(label_w + count_w + 2);
    let shown = if items.len() > max_rows { max_rows - 1 } else { items.len() };
    let mut lines = Vec::with_capacity(items.len().min(max_rows));
    for (tool, count) in &items[..shown] {
        let bar_len = (*count as u128 * bar_w as u128).div_ceil(max_count as u128) as usize;
        let tail = format!(" {count:>count_w$}");
        lines.push(bar_row(&fit_head(tool, label_w), label_w, bar_len, tail, Color::Cyan));
    }
    if shown < items.len() {
        lines.push(Line::from(format!("+{} more", items.len() - shown)).fg(Color::DarkGray));
    }
    lines
}

/// One row of [`ordered_bar_lines`]: `value` sets the bar length; `text` (right-aligned to the
/// widest `text`) and then `note` follow the bar.
pub struct Bar {
    pub label: String,
    pub value: f64,
    pub text: String,
    pub note: String,
    pub color: Color,
}

/// Bars in input order, scaled to the largest value. Labels are cut to `label_max` cells; two
/// different labels that would cut to the same text keep their ends instead. Callers pass only
/// the rows that fit.
pub fn ordered_bar_lines(items: &[Bar], width: u16, label_max: usize) -> Vec<Line<'static>> {
    if items.is_empty() {
        return Vec::new();
    }
    let (mut max, mut label_w, mut text_w, mut note_w) = (0.0_f64, 0, 0, 0);
    for item in items {
        max = max.max(item.value);
        label_w = label_w.max(item.label.width());
        text_w = text_w.max(item.text.width());
        note_w = note_w.max(item.note.width());
    }
    let max = if max > 0.0 { max } else { 1.0 };
    let label_w = label_w.min(label_max);
    let bar_w = usize::from(width).saturating_sub(label_w + text_w + note_w + 2);
    let heads: Vec<_> = items.iter().map(|item| fit_head(&item.label, label_w)).collect();
    let collides =
        |i: usize| items.iter().zip(&heads).any(|(other, head)| *head == heads[i] && other.label != items[i].label);
    items
        .iter()
        .enumerate()
        .map(|(i, Bar { label, value, text, note, color })| {
            let label = if collides(i) { fit_middle(label, label_w) } else { heads[i].clone() };
            // Ratio first: `value == max` gives exactly 1.0, so no bar exceeds `bar_w`.
            let bar_len = ((value / max * bar_w as f64).ceil() as usize).min(bar_w);
            let tail = format!(" {text:>text_w$}{note}");
            bar_row(&label, label_w, bar_len, tail, *color)
        })
        .collect()
}

/// `label` is already fitted to at most `label_w` cells.
fn bar_row(label: &str, label_w: usize, bar_len: usize, tail: String, color: Color) -> Line<'static> {
    use ratatui::style::Stylize;
    use ratatui::text::Span;
    let pad = label_w - label.width() + 1;
    Line::from(vec![
        Span::raw(format!("{label}{:pad$}", "")),
        Span::raw("█".repeat(bar_len.max(1))).fg(color),
        Span::raw(tail),
    ])
}

pub fn append_stats_chart(lines: &mut Vec<Line<'static>>, area: Rect, stats: &crate::stats::Stats) {
    lines.push(Line::from("─".repeat(area.width.into())));
    let remaining = usize::from(area.height).saturating_sub(lines.len());
    lines.extend(bar_lines(&stats.tools, area.width, remaining, 10));
}

pub fn stats_block(title: &str, hide_hint: bool) -> Block<'_> {
    let block = Block::default().borders(Borders::ALL).title(title);
    if hide_hint { block.title(Line::from(" i hide ").right_aligned()) } else { block }
}

pub fn render_stats_panel(f: &mut Frame, area: Rect, view: &StatsView, hide_hint: bool) {
    let title = if view.range { "Stats · range" } else { "Stats · all time" };
    let block = stats_block(title, hide_hint);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let mut lines = stats_grid(view, inner.width);
    append_stats_chart(&mut lines, inner, view.selected);
    f.render_widget(Paragraph::new(lines), inner);
}

pub fn stats_grid(view: &StatsView, width: u16) -> Vec<Line<'static>> {
    use ratatui::style::Stylize;
    let mut lines = vec![
        Line::from(fit_head(view.label, width.into()).into_owned()).bold(),
        Line::from(format!("{:<8}{:>11}{:>11}", "", "sel", "all")),
    ];
    for ((name, sel), (_, all)) in kpis(view.selected).into_iter().zip(kpis(view.all)) {
        lines.push(Line::from(format!("{name:<8}{sel:>11}{all:>11}")));
    }
    if view.share {
        let share = match view.all.calls {
            0 => "–".into(),
            all => format!("{}%", (view.selected.calls * 100).div_ceil(all).min(100)),
        };
        lines.push(Line::from(format!("{:<8}{share:>11}", "share")));
    }
    lines
}

pub fn render_stats_column(f: &mut Frame, area: Rect, label: &str, stats: &crate::stats::Stats) {
    use ratatui::style::Stylize;
    let mut lines = vec![Line::from(truncate(label, area.width.into())).bold()];
    for (name, value) in kpis(stats) {
        lines.push(Line::from(format!("{name:<8}{value:>11}")));
    }
    if let Some(u) = &stats.usage
        && u.responses > 0
    {
        for (name, value) in [
            ("input", compact_u64(u.tokens.input)),
            ("cache rd", compact_u64(u.tokens.cache_read)),
            ("cache wr", compact_u64(u.tokens.cache_write)),
            ("output", compact_u64(u.tokens.output)),
            ("recorded", usd(u.reported_usd)),
            ("est.", usd(u.estimated_usd)),
        ] {
            lines.push(Line::from(format!("{name:<8}{value:>11}")));
        }
        if u.unpriced > 0 {
            lines.push(Line::from(format!("{:<8}{:>11}", "unpriced", compact(u.unpriced))));
        }
    }
    append_stats_chart(&mut lines, area, stats);
    f.render_widget(Paragraph::new(lines), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, Local, TimeZone};
    use ratatui::buffer::Buffer;

    #[test]
    fn bytes_rounds_and_promotes_decimal_units() {
        for (n, label) in [
            (0, "0 B"),
            (999, "999 B"),
            (1000, "1.0 kB"),
            (999_949, "999.9 kB"),
            (999_950, "1.0 MB"),
            (9_208_436, "9.2 MB"),
        ] {
            assert_eq!(bytes(n), label);
        }
    }

    #[test]
    fn compact_counts_promote_at_rounding_boundaries() {
        for (n, label) in [
            (9_999, "9999"),
            (10_000, "10.0k"),
            (999_949, "999.9k"),
            (999_950, "1.0M"),
            (999_950_000, "1.0B"),
            (1_700_000_000, "1.7B"),
            (999_949_999_999_999_999, "999.9P"),
            (999_950_000_000_000_000, "1.0E"),
            (u64::MAX, "18.4E"),
        ] {
            assert_eq!(compact_u64(n), label);
        }
    }

    #[test]
    fn cost_cell_marks_estimated_or_partial_totals() {
        let mut u = UsageTotals { responses: 2, unpriced: 2, ..UsageTotals::default() };
        assert_eq!(cost_cell(&UsageTotals::default()), "–");
        assert_eq!(cost_cell(&u), "–");
        u.reported_usd = 1.2;
        u.unpriced = 1;
        assert_eq!(cost_cell(&u), "~$1.20");
        u.unpriced = 0;
        assert_eq!(cost_cell(&u), "$1.20");
        u.reported_usd = 1.0;
        u.estimated_usd = 0.2;
        assert_eq!(cost_cell(&u), "~$1.20");
        u.reported_usd = 0.004;
        u.estimated_usd = 0.0;
        assert_eq!(cost_cell(&u), "<$0.01");
        assert_eq!(usd(0.0), "$0");
        assert_eq!(usd(1200.0), "$1.2k");
    }

    #[test]
    fn fold_glyph_encodes_session_count() {
        assert_eq!(fold_glyph(0, None), (' ', None));
        assert_eq!(fold_glyph(1, Some(Color::Red)), ('▄', Some(Color::Red)));
        assert_eq!(fold_glyph(2, Some(Color::Red)), ('▆', Some(Color::DarkGray)));
        assert_eq!(fold_glyph(5, None), ('█', Some(Color::DarkGray)));
    }

    #[test]
    fn strip_colors_turns_highlights_into_modifiers() {
        let mut buf = Buffer::empty(Rect::new(0, 0, 3, 1));
        buf[(0, 0)].set_bg(SELECTED_BG).set_fg(Color::Cyan);
        buf[(1, 0)].set_fg(Color::DarkGray);
        buf[(1, 0)].modifier.insert(Modifier::UNDERLINED);
        buf[(2, 0)].underline_color = Color::White;
        strip_colors(&mut buf);
        for cell in &buf.content {
            assert_eq!(cell.fg, Color::Reset);
            assert_eq!(cell.bg, Color::Reset);
            assert_eq!(cell.underline_color, Color::Reset);
        }
        assert!(buf[(0, 0)].modifier.contains(Modifier::REVERSED));
        assert!(buf[(1, 0)].modifier.contains(Modifier::DIM));
        assert!(buf[(1, 0)].modifier.contains(Modifier::UNDERLINED));
        assert!(buf[(2, 0)].modifier.is_empty());
    }
    #[test]
    fn minute_ticks_show_changing_digits() {
        let at = |minute| Local.with_ymd_and_hms(2026, 1, 5, 10, minute, 0).unwrap();
        for (minute, expected) in [(0, '0'), (15, '1'), (30, '3'), (45, '4')] {
            assert_eq!(tick_char(at(minute), 900, false), expected);
        }
        assert_eq!(tick_char(at(5), 300, false), '0');
        assert_eq!(tick_char(at(55), 300, false), '5');
        assert_eq!(tick_char(at(7), 60, false), '7');
    }
    #[test]
    fn fmt_span_uses_two_largest_units() {
        for (secs, label) in [(100_800, "1d4h"), (12_000, "3h20m"), (7_200, "2h"), (2_700, "45m"), (30, "30s")] {
            assert_eq!(fmt_span(Duration::seconds(secs)), label);
        }
        assert_eq!(fmt_span(Duration::seconds(0)), "0s");
    }
    #[test]
    fn break_labels_never_show_partial_durations() {
        let duration = Duration::hours(14) + Duration::minutes(50);
        assert_eq!(break_label(duration, 10, Some(20), 40), "~14h50m");
        assert_eq!(break_label(duration, 10, Some(17), 40), "~");
        assert_eq!(break_label(duration, 10, None, 16), "~");
        assert_eq!(break_label(duration, 10, None, 17), "~14h50m");
    }

    #[test]
    fn help_wraps_every_description_within_the_overlay() {
        const SECTIONS: HelpSections = &[(
            "Section",
            &[
                ("k", "a description long enough that it has to wrap at least twice in a narrow help overlay"),
                ("Space/Enter (:scope)", "a key wider than its column still keeps its whole description"),
            ],
        )];
        for width in [30usize, 46, 72] {
            let lines: Vec<String> = help_lines(SECTIONS, width).iter().map(|l| l.to_string()).collect();
            assert!(lines.iter().all(|l| l.chars().count() <= width), "{width}: {lines:#?}");
            let words = |s: &str| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>();
            let shown: Vec<String> = lines.iter().flat_map(|l| words(l)).collect();
            let expected: Vec<String> =
                SECTIONS[0].1.iter().flat_map(|(k, d)| words(k).into_iter().chain(words(d))).collect();
            assert_eq!(shown[1..], expected[..], "{width}: no text is lost or reordered");
        }
        let area = Rect::new(0, 0, 32, 6);
        assert_eq!(help_max_scroll(SECTIONS, area), help_lines(SECTIONS, 30).len() as u16 - 4);
    }

    #[test]
    fn help_section_scroll_puts_headings_first() {
        const SECTIONS: HelpSections = &[
            ("First", &[("k", "this description wraps several times in the narrow overlay")]),
            ("Second", &[("q", "quit")]),
        ];
        let short = Rect::new(0, 0, 32, 4);
        let lines = help_lines(SECTIONS, 30);
        let second = lines.iter().position(|line| line.to_string() == "Second").unwrap() as u16;
        assert!(second > 3, "wrapping must affect the heading offset");
        assert_eq!(help_section_scroll(SECTIONS, short, "Second"), second);
        let tall = Rect::new(0, 0, 32, 6);
        let max = help_max_scroll(SECTIONS, tall);
        assert_eq!(max, second);
        assert_eq!(help_section_scroll(SECTIONS, tall, "Second"), second);
        assert_eq!(help_section_scroll(SECTIONS, short, "Unknown"), 0);
    }

    #[test]
    fn ordered_bar_lines_keep_order_and_colours() {
        let items = [
            Bar { label: "you".into(), value: 9.0, text: "9".into(), note: String::new(), color: Color::Red },
            Bar { label: "b".into(), value: 24.0, text: "24".into(), note: String::new(), color: Color::Blue },
            Bar { label: "avg".into(), value: 16.5, text: "16.5".into(), note: " (33)".into(), color: Color::DarkGray },
        ];
        let lines = ordered_bar_lines(&items, 30, 4);
        let text: Vec<String> = lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect();
        assert_eq!(text, ["you ██████    9", "b   ████████████████   24", "avg ███████████ 16.5 (33)"]);
        let colors: Vec<_> = lines.iter().map(|line| line.spans[1].style.fg).collect();
        assert_eq!(colors, [Some(Color::Red), Some(Color::Blue), Some(Color::DarkGray)]);
        assert!(ordered_bar_lines(&[], 20, 4).is_empty());
        let third = 7.0 / 3.0;
        let summary =
            [Bar { label: "o".into(), value: third, text: "2.3".into(), note: " (7)".into(), color: Color::DarkGray }];
        let line = ordered_bar_lines(&summary, 24, 4)[0].to_string();
        assert_eq!(line, format!("o {} 2.3 (7)", "█".repeat(14)), "a fractional maximum fills exactly the bar width");
    }

    #[test]
    fn ordered_bar_lines_keep_colliding_labels_apart() {
        let bar = |label: &str| Bar {
            label: label.into(),
            value: 1.0,
            text: "1".into(),
            note: String::new(),
            color: Color::Red,
        };
        let lines = ordered_bar_lines(&[bar("Session bars avg"), bar("Session bars"), bar("Other session")], 30, 10);
        let labels: Vec<_> = lines.iter().map(|line| line.spans[0].content.trim_end().to_owned()).collect();
        assert_eq!(labels, ["Sessi… avg", "Sessi…bars", "Other ses…"]);
    }
}
