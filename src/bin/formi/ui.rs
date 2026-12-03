use std::borrow::Cow;

use antty::sessions::Harness;
use antty::timeline::Column;
use antty::tui::{
    CURSOR_BG, HIGHLIGHT_FG, SELECTED_BG, STATS_MIN_WIDTH, StatsView, bar_lines, bytes, compact, compact_u64,
    cost_cell, fit_head, fmt_span, fold_glyph, render_stats_panel, sidebar_width, tree_width, truncate,
};
use ratatui::Frame;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::app::{ActionRow, App, Order, Row, Summary, overlaps};
use crate::discover::Kind;

use ratatui::layout::{Constraint, Direction, Layout as Split, Rect};

pub const HELP: antty::tui::HelpSections = &[
    (
        "Rows",
        &[
            ("[count]", "repeat: 5j 10l 3n …"),
            ("j/k, ↓/↑", "row down/up"),
            ("gg/G", "first/last row; [count]: row N"),
            ("Ctrl-d/Ctrl-u", "half page down/up; [count]: N rows"),
            ("Wheel", "scroll the rows or help under the pointer by 3 rows; keep selection"),
        ],
    ),
    (
        "Timeline",
        &[
            ("h/l, ←/→", "time cursor ±1 column"),
            ("H/L", "pan by half the pane width"),
            ("+/-", "zoom in/out"),
            ("t", "cursor to now, pinned near the right edge"),
            ("f", "fit all activity"),
            ("c", "collapse idle stretches into ' ~ ' breaks on/off"),
        ],
    ),
    (
        "Projects",
        &[
            ("Enter", "open the project or session in antty; on a fold row: show what it hides"),
            ("Space/za", "open/close a project or directory"),
            ("zo/zc", "open/close"),
            ("zM/zR", "close/open all"),
            ("o", "order: recent activity / path tree"),
            ("p", "fold older sessions and projects on/off"),
        ],
    ),
    ("Search", &[("/", "search project paths and session titles (smartcase)"), ("n/N", "next/prev match")]),
    (
        "Stats",
        &[
            ("i", "hide/show Stats (shown at 140+ columns): selected session, project or directory vs all"),
            ("I", "dashboard at any width: selection vs all; projects by calls and last 7 days"),
            ("v (Dashboard)", "switch all time (default) and the visible timeline range; Stats follows"),
            ("In I", "j/k move the selection · Enter open · q/Esc close"),
            ("F", "action filter: list only sessions that used the chosen actions; bars show those actions"),
            ("In F", "Space toggle · a all · n none · Enter apply · q/Esc cancel; scripts only narrows file actions"),
        ],
    ),
    (
        "General",
        &[
            ("?", "this help. In help: j/k, Ctrl-d/Ctrl-u, g/G scroll"),
            (":q⏎, ZZ/ZQ", "quit"),
            ("Ctrl-C", "hint: quit with :q⏎"),
            ("Ctrl-z", "suspend to the shell; fg resumes"),
            (":/ line", "Ctrl-U clear · Ctrl-W delete word · ↑/↓ history"),
            ("q/Esc", "close help; Esc also clears the search"),
        ],
    ),
];

pub struct Layout {
    pub tree: Rect,
    pub gantt: Rect,
    /// The stats panel, when it is on and the terminal is wide enough.
    pub stats: Option<Rect>,
    pub status: Rect,
    pub help: Rect,
    pub body_height: u16,
    pub gantt_width: u16,
}

pub fn layout(root: Rect, stats_panel: bool) -> Layout {
    let outer = Split::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(1)])
        .split(root);
    let columns = [
        Constraint::Length(tree_width(root.width)),
        Constraint::Min(10),
        Constraint::Length(sidebar_width(root.width)),
    ];
    let panel = stats_panel && root.width >= STATS_MIN_WIDTH;
    let panes = Split::horizontal(&columns[..if panel { 3 } else { 2 }]).split(outer[0]);
    Layout {
        tree: panes[0],
        gantt: panes[1],
        stats: panes.get(2).copied(),
        status: outer[1],
        help: antty::tui::help_rect(root),
        body_height: panes[1].height.saturating_sub(4),
        gantt_width: panes[1].width.saturating_sub(2),
    }
}

pub fn draw(f: &mut Frame, app: &App) {
    tree(f, app);
    gantt(f, app);
    status(f, app);
    if let Some(area) = app.layout.stats {
        let (label, selection, all) = app.stats();
        let label = selection_label(app, &label, usize::from(area.width.saturating_sub(2)));
        let view = StatsView {
            label: &label,
            selected: selection.as_ref().unwrap_or(&all),
            all: &all,
            range: app.stats_window,
            // Against itself the share is always 100%; only a real selection gets the row.
            share: selection.is_some(),
        };
        render_stats_panel(f, area, &view, app.can_toggle_stats());
    }
    if app.dashboard {
        dashboard(f, app);
    }
    if app.actions.is_some() {
        actions(f, app);
    }
    if let Some(scroll) = app.help {
        antty::tui::render_help(f, app.layout.help, scroll, HELP);
    }
    if app.no_color {
        antty::tui::strip_colors(f.buffer_mut());
    }
}

fn harness_color(h: Harness) -> Color {
    match h {
        Harness::Omp => Color::Cyan,
        Harness::Claude => Color::Magenta,
        Harness::Codex => Color::Green,
    }
}

/// A dashboard KPI row: its name and how to format it for one side.
type KpiRow = (&'static str, fn(&Summary) -> String);

/// Fit the longest trailing path components; only cut through a basename when it alone is too wide.
fn fit_path(path: &str, width: usize) -> Cow<'_, str> {
    if width == 0 {
        return Cow::Borrowed("");
    }
    if path.width() <= width {
        return Cow::Borrowed(path);
    }
    if width == 1 {
        return Cow::Borrowed("…");
    }
    let path = path.trim_end_matches('/');
    let mut start = path.len();
    let mut suffix_start = start;
    let mut remaining = width - 2; // reserve `…/`
    for (i, component) in path.rsplit('/').enumerate() {
        let sep = usize::from(i > 0);
        let Some(next) = remaining.checked_sub(component.width() + sep) else { break };
        remaining = next;
        start -= component.len() + sep;
        if !component.is_empty() {
            suffix_start = start;
        }
    }
    if suffix_start < path.len() {
        return Cow::Owned(format!("…/{}", &path[suffix_start..]));
    }
    let basename = path.rsplit('/').next().unwrap_or(path);
    let mut remaining = width - 1;
    let mut start = basename.len();
    for (i, grapheme) in basename.grapheme_indices(true).rev() {
        let Some(next) = remaining.checked_sub(grapheme.width()) else { break };
        remaining = next;
        start = i;
    }
    Cow::Owned(format!("…{}", &basename[start..]))
}

fn fit_title(title: &str, width: usize) -> Cow<'_, str> {
    if ["/", "~/", "./", "../"].iter().any(|prefix| title.starts_with(prefix)) {
        fit_path(title, width)
    } else {
        fit_head(title, width)
    }
}

fn selection_label<'a>(app: &App, label: &'a str, width: usize) -> Cow<'a, str> {
    match app.rows.get(app.selected) {
        Some(Row::Node { .. }) => fit_path(label, width),
        Some(Row::Session { .. }) => fit_title(label, width),
        _ => fit_head(label, width),
    }
}

fn project_row(label: &str, depth: usize, marker: char, count: usize, width: usize) -> String {
    let marker = match width {
        0 | 1 => "",
        2 if marker == '▾' => "▾",
        2 => "▸",
        _ if marker == '▾' => "▾ ",
        _ => "▸ ",
    };
    let mut count = format!(" ({count})");
    let available = width.saturating_sub(marker.width());
    if count.len() >= available {
        count.clear();
    }
    let label_space = available - count.len();
    let indent = depth.saturating_mul(2).min(label_space.saturating_sub(1));
    let label = fit_path(label, label_space - indent);
    format!("{:indent$}{marker}{label}{count}", "")
}

fn session_row(title: &str, depth: usize, timestamp: Option<antty::model::Ts>, width: usize) -> String {
    let indent = depth.saturating_mul(2).min(width.saturating_sub(1));
    let available = width - indent;
    let stamp = timestamp
        .filter(|_| available >= 8 + " · MM-DD HH:MM".width())
        .map(|start| format!(" · {}", start.with_timezone(&chrono::Local).format("%m-%d %H:%M")));
    let stamp = stamp.as_deref().unwrap_or("");
    let label = fit_title(title, available - stamp.width());
    format!("{:indent$}{label}{stamp}", "")
}

/// The last two components of a project path: `tools/antty`.
fn short_label(path: &std::path::Path) -> String {
    match (path.parent().and_then(|p| p.file_name()), path.file_name()) {
        (Some(parent), Some(name)) => format!("{}/{}", parent.to_string_lossy(), name.to_string_lossy()),
        _ => path.display().to_string(),
    }
}

fn actions(f: &mut Frame, app: &App) {
    let Some(overlay) = &app.actions else { return };
    let area = antty::tui::centered_rect(60, 60, f.area());
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title("Actions  (Space toggle · a all · n none · Enter apply · q/Esc cancel)");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let items: Vec<_> = overlay
        .rows
        .iter()
        .enumerate()
        .map(|(i, row)| match row {
            ActionRow::Action { action, sessions, events } => {
                let checked = if overlay.checked.contains(&i) { 'x' } else { ' ' };
                let label = antty::filter::label(antty::filter::ActionKey::Fixed(*action));
                ListItem::new(format!("[{checked}] {label:<9} {sessions:>5} sessions · {events} events"))
            }
            ActionRow::ScriptsOnly => {
                let checked = if overlay.scripts { 'x' } else { ' ' };
                ListItem::new(format!("[{checked}] scripts only  ({})", antty::filter::SCRIPT_EXTS.join(", ")))
            }
        })
        .collect();
    let mut state = ListState::default().with_selected(Some(overlay.cursor));
    let list = List::new(items)
        .highlight_style(Style::default().bg(SELECTED_BG).fg(HIGHLIGHT_FG).add_modifier(Modifier::BOLD));
    f.render_stateful_widget(list, inner, &mut state);
}

fn dashboard(f: &mut Frame, app: &App) {
    use ratatui::style::Stylize;
    let d = app.dashboard();
    let area = antty::tui::centered_rect(80, 80, f.area());
    f.render_widget(Clear, area);
    let range = if app.stats_window { " · range" } else { "" };
    let title = format!("Dashboard  (v range · j/k move selection · Enter open · q/Esc close){range}");
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [left, _, right] =
        Split::horizontal([Constraint::Fill(1), Constraint::Length(2), Constraint::Fill(1)]).areas(inner);

    let sel = d.selection.as_ref().unwrap_or(&d.all);
    let span = if app.stats_window { "visible range" } else { "all time" };
    let suffix = format!(" · {span}");
    let selected_label = selection_label(app, &d.label, usize::from(left.width).saturating_sub(suffix.width()));
    let mut lines = vec![
        Line::from(format!("{selected_label}{suffix}")).bold(),
        Line::from(""),
        Line::from(format!("{:<10}{:>9}{:>9}", "", "sel", "all")),
    ];
    let head: [KpiRow; 2] = [("projects", |s| compact(s.projects)), ("sessions", |s| compact(s.sessions.iter().sum()))];
    for (name, value) in head {
        lines.push(Line::from(format!("{name:<10}{:>9}{:>9}", value(sel), value(&d.all))));
    }
    for (i, harness) in Harness::ALL.iter().enumerate() {
        lines.push(Line::from(format!(
            "  {:<8}{:>9}{:>9}",
            harness.label(),
            compact(sel.sessions[i]),
            compact(d.all.sessions[i])
        )));
    }
    let tail: [KpiRow; 8] = [
        ("calls", |s| compact(s.stats.calls)),
        ("read", |s| compact(s.stats.files_read)),
        ("written", |s| compact(s.stats.files_written)),
        ("agent", |s| s.stats.agent_secs.map_or_else(|| "–".into(), |x| fmt_span(chrono::Duration::seconds(x)))),
        ("prompts", |s| s.stats.prompts.map_or_else(|| "–".into(), compact)),
        ("disk", |s| s.stats.disk.map_or_else(|| "–".into(), bytes)),
        ("tokens", |s| s.stats.usage.as_ref().map_or_else(|| "–".into(), |u| compact_u64(u.tokens.total()))),
        ("cost", |s| s.stats.usage.as_ref().map_or_else(|| "–".into(), cost_cell)),
    ];
    for (name, value) in tail {
        lines.push(Line::from(format!("{name:<10}{:>9}{:>9}", value(sel), value(&d.all))));
    }
    if d.selection.is_some() {
        let share = match d.all.stats.calls {
            0 => "–".into(),
            all => format!("{}%", (sel.stats.calls * 100).div_ceil(all).min(100)),
        };
        lines.push(Line::from(format!("{:<10}{share:>9}", "share")));
    }
    lines.push(Line::from("─".repeat(left.width.into())));
    lines.push(Line::from("tool mix").bold());
    let remaining = usize::from(left.height).saturating_sub(lines.len());
    lines.extend(bar_lines(&sel.stats.tools, left.width, remaining, 12));
    f.render_widget(Paragraph::new(lines), left);

    let ranked_labels = |ranking: &[(usize, usize)]| {
        let count_w = ranking.first().map_or(1, |&(_, calls)| calls.ilog10() as usize + 1);
        let budget = usize::from(right.width).saturating_sub(count_w + 3).min(22);
        ranking
            .iter()
            .map(|&(p, calls)| {
                let mark = if d.current == Some(p) { "▶" } else { " " };
                let label = short_label(&app.projects[p].key.path);
                let fitted = fit_path(&label, budget.saturating_sub(1));
                (format!("{mark}{fitted}"), calls)
            })
            .collect::<Vec<_>>()
    };
    let ranked = ranked_labels(&d.ranked);
    let week = ranked_labels(&d.week);
    // Header and blank line above each block, plus a blank line between the blocks.
    let ranked_rows = usize::from(right.height).saturating_sub(5 + week.len().clamp(1, 8));
    let mut lines = vec![Line::from("projects by calls").bold(), Line::from("")];
    if ranked.len() > ranked_rows && ranked_rows > 0 {
        let shown = ranked_rows - 1;
        lines.extend(bar_lines(&ranked[..shown], right.width, shown, 22));
        let rest: usize = ranked[shown..].iter().map(|&(_, calls)| calls).sum();
        lines.push(Line::from(format!("⋯ {} more · Σ {}", ranked.len() - shown, compact(rest))).fg(Color::DarkGray));
    } else {
        lines.extend(bar_lines(&ranked, right.width, ranked_rows, 22));
    }
    lines.extend([Line::from(""), Line::from("last 7 days").bold(), Line::from("")]);
    let remaining = usize::from(right.height).saturating_sub(lines.len());
    lines.extend(bar_lines(&week, right.width, remaining, 22));
    f.render_widget(Paragraph::new(lines), right);
}

fn tree(f: &mut Frame, app: &App) {
    let block = Block::default().borders(Borders::ALL).title("projects");
    let inner = block.inner(app.layout.tree);
    f.render_widget(block, app.layout.tree);
    if inner.height < 3 || inner.width == 0 {
        return;
    }
    let width = inner.width as usize;
    let buf = f.buffer_mut();
    for (r, row) in app.rows.iter().skip(app.scroll).take(app.layout.body_height as usize).enumerate() {
        let (text, mut style) = match *row {
            Row::Node { node, depth } => {
                let n = &app.forest.nodes[node];
                let marker = if app.expanded.contains(&n.key) { '▾' } else { '▸' };
                let text = project_row(&n.label, depth, marker, n.sessions, width);
                let missing = n.project.is_some_and(|p| app.projects[p].kind == Kind::Missing);
                (text, if missing { Style::default().fg(Color::DarkGray) } else { Style::default() })
            }
            Row::Session { project, session, depth } => {
                let s = &app.projects[project].sessions[session];
                let text = session_row(&s.title, depth, s.span.map(|(start, _)| start), width);
                (text, Style::default().fg(harness_color(s.harness)))
            }
            Row::SessionFold { project, depth } => {
                let folded = app.projects[project].sessions.len() - app.sessions_shown(project, app.live_since);
                (
                    fit_head(&format!("{}⋯ {folded} older", "  ".repeat(depth)), width).into_owned(),
                    Style::default().fg(Color::DarkGray),
                )
            }
            Row::ProjectFold => {
                let folded = app.forest.roots.len() - app.roots_shown(app.live_since);
                (
                    fit_head(&format!("⋯ {folded} older projects"), width).into_owned(),
                    Style::default().fg(Color::DarkGray),
                )
            }
        };
        let y = inner.y + 2 + r as u16;
        if app.scroll + r == app.selected {
            if matches!(style.fg, None | Some(Color::DarkGray)) {
                style = style.fg(HIGHLIGHT_FG);
            }
            style = style.bg(SELECTED_BG).add_modifier(Modifier::BOLD);
            buf.set_string(inner.x, y, " ".repeat(width), style);
        }
        if let Some(query) = &app.search
            && app.search_label(*row).is_some_and(|label| antty::search::is_match(label, query))
        {
            style = style.add_modifier(Modifier::UNDERLINED);
        }
        buf.set_string(inner.x, y, text, style);
    }
}

fn gantt(f: &mut Frame, app: &App) {
    let block = Block::default().borders(Borders::ALL).title("timeline");
    let inner = block.inner(app.layout.gantt);
    f.render_widget(block, app.layout.gantt);
    if inner.height < 3 || inner.width == 0 {
        return;
    }
    antty::tui::render_header(f, Rect { height: 2, ..inner }, &app.view);
    let cols: Vec<_> = (0..inner.width).map(|c| app.view.column(c as i64)).collect();
    let cursor_col = app.view.col_for(app.view.cursor);
    let now_col = app.view.col_for(chrono::Utc::now());
    let buf = f.buffer_mut();
    for (r, row) in app.rows.iter().skip(app.scroll).take(app.layout.body_height as usize).enumerate() {
        let selected = app.scroll + r == app.selected;
        let y = inner.y + 2 + r as u16;
        let folded = if let Row::SessionFold { project, .. } = *row {
            &app.projects[project].sessions[app.sessions_shown(project, app.live_since)..]
        } else {
            &[]
        };
        let folded_roots =
            if *row == Row::ProjectFold { &app.forest.roots[app.roots_shown(app.live_since)..] } else { &[] };
        for (col, &column) in cols.iter().enumerate() {
            let (ch, color) = match column {
                Column::Break { .. } => ('~', Some(Color::DarkGray)),
                Column::GapPad { .. } => (' ', None),
                Column::Time { start, end } => match *row {
                    Row::Node { node, .. } if overlaps(&app.forest.nodes[node].spans, start, end) => {
                        ('▓', Some(Color::DarkGray))
                    }
                    Row::Session { project, session, .. } => {
                        let s = &app.projects[project].sessions[session];
                        if overlaps(s.bars(), start, end) {
                            (if s.activity.is_some() { '█' } else { '▒' }, Some(harness_color(s.harness)))
                        } else {
                            (' ', None)
                        }
                    }
                    Row::SessionFold { .. } => {
                        let mut hits = folded.iter().filter(|s| overlaps(s.bars(), start, end)).take(3);
                        let first = hits.next();
                        fold_glyph(usize::from(first.is_some()) + hits.count(), first.map(|s| harness_color(s.harness)))
                    }
                    Row::ProjectFold => {
                        let count = folded_roots
                            .iter()
                            .filter(|&&root| overlaps(&app.forest.nodes[root].spans, start, end))
                            .take(3)
                            .count();
                        fold_glyph(count, Some(Color::DarkGray))
                    }
                    _ => (' ', None),
                },
            };
            let col = col as i64;
            let mut style = Style::default();
            if let Some(color) = color {
                style = style.fg(color);
            }
            if selected {
                style = style.bg(SELECTED_BG);
            } else if col == cursor_col {
                style = style.bg(CURSOR_BG);
            }
            let out = if matches!(column, Column::Time { .. })
                && ch == ' '
                && col == now_col
                && !selected
                && col != cursor_col
            {
                style = style.fg(Color::LightBlue);
                '│'
            } else {
                ch
            };
            buf.set_string(inner.x + col as u16, y, out.to_string(), style);
        }
    }
}

fn status(f: &mut Frame, app: &App) {
    let area = app.layout.status;
    let width = area.width as usize;
    if width == 0 || area.height == 0 {
        return;
    }
    if let Some(line) = &app.cmdline {
        f.render_widget(Paragraph::new(truncate(&format!("{}{}", line.kind.prompt(), line.text), width)), area);
        f.set_cursor_position((area.x + (1 + line.text.chars().count()).min(width - 1) as u16, area.y));
        return;
    }
    if let Some(flash) = &app.flash {
        f.render_widget(Paragraph::new(truncate(flash, width)).style(Style::default().fg(Color::Red)), area);
        return;
    }
    let left = "Nav (j/k/h/l) | Zoom (+/-) | Now (t) | Fit (f) | Open (⏎) | Fold (␣) | Order (o) | Stats (i/I) | Actions (F) | Help (?) | Quit (:q)";
    // Filter and stats state stay readable even when the rest of the status line is clipped.
    let mut flags = String::new();
    if app.stats_panel && app.layout.stats.is_none() {
        flags.push_str(" · stats:narrow");
    }
    if app.stats_window {
        flags.push_str(" · stats:range");
    }
    if let Some(filter) = &app.action_filter {
        let mut actions: Vec<_> = filter.actions.iter().copied().collect();
        actions.sort_unstable();
        let mut names: Vec<_> =
            actions.into_iter().map(|a| antty::filter::label(antty::filter::ActionKey::Fixed(a))).collect();
        if filter.scripts_only {
            names.push("scripts".into());
        }
        flags.push_str(&format!(" · actions:{}", if names.is_empty() { "none".into() } else { names.join(",") }));
    }
    let right = format!(
        "{} · {} projects · {} sessions · order:{} · gaps:{} · fold:{}",
        app.view.zoom_label(),
        app.projects.len(),
        app.projects.iter().map(|p| p.sessions.len()).sum::<usize>(),
        if app.order == Order::Recent { "recent" } else { "tree" },
        if app.view.collapse_gaps() { "on" } else { "off" },
        if app.fold { "on" } else { "off" },
    );
    let right = if let Some(s) = &app.index_status { format!("{s} · {right}") } else { right };
    // Clip the key hints first; the state on the right goes only when nothing else is left.
    let width = width.saturating_sub(flags.chars().count());
    let left_len = left.chars().count();
    let right_len = right.chars().count();
    let text = if left_len + right_len + 2 <= width {
        format!("{left}{}{right}{flags}", " ".repeat(width - left_len - right_len))
    } else if right_len + 3 <= width {
        format!("{}  {right}{flags}", truncate(left, width - right_len - 2))
    } else {
        format!("{}{flags}", truncate(&right, width))
    };
    f.render_widget(Paragraph::new(text), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use antty::model::Ts;

    #[test]
    fn optional_rail_keeps_tree_width_and_full_status() {
        for (cols, tree, rail, gantt) in [(80, 26, 0, 52), (139, 44, 0, 93), (140, 44, 34, 60), (150, 44, 37, 67)] {
            let root = Rect::new(0, 0, cols, 32);
            let shown = layout(root, true);
            let hidden = layout(root, false);
            assert_eq!((shown.tree.width, shown.gantt_width), (tree, gantt));
            assert_eq!((hidden.tree.width, hidden.gantt_width), (tree, gantt + rail));
            assert_eq!(shown.status, Rect::new(0, 31, cols, 1));
            assert_eq!(shown.stats, (rail > 0).then(|| Rect::new(shown.gantt.right(), 0, rail, 31)));
            assert_eq!(hidden.stats, None);
        }
    }

    #[test]
    fn paths_and_session_titles_fit_whole_graphemes() {
        let cases = [
            ("/long/team/backend", 0, ""),
            ("/long/team/backend", 1, "…"),
            ("/long/team/backend", 14, "…/team/backend"),
            ("/long/team/backend", 8, "…backend"),
            ("/long/team/backend", 7, "…ackend"),
            ("/long/界/e\u{301}", 6, "…/界/e\u{301}"),
            ("/long/verylong👩‍💻", 3, "…👩‍💻"),
            ("/long/verylong👩‍💻", 2, "…"),
        ];
        for (path, width, expected) in cases {
            let fitted = fit_path(path, width);
            assert_eq!(fitted, expected);
            assert!(fitted.width() <= width);
        }
        assert!(matches!(fit_path("界/e\u{301}", 4), Cow::Borrowed("界/e\u{301}")));
        assert_eq!(project_row("/long/team/backend", 99, '▸', 2, 7), "▸ … (2)");
        assert_eq!(project_row("/long/team/backend", 0, '▸', 2, 6), "▸ …end");
        assert_eq!(project_row("/long/team/backend", 0, '▸', 2, 1), "…");
        assert_eq!(session_row("../long/team/backend", 1, None, 16), "  …/team/backend");
        let title = "fix e\u{301} parser/serialization";
        let start = Ts::UNIX_EPOCH;
        let stamp = format!(" · {}", start.with_timezone(&chrono::Local).format("%m-%d %H:%M"));
        let shown = session_row(title, 1, Some(start), 10 + stamp.width());
        assert_eq!(shown, format!("  fix e\u{301} p…{stamp}"));
        assert_eq!(shown.width(), 10 + stamp.width());
        let narrow = session_row(title, 1, Some(start), 9 + stamp.width());
        assert!(narrow.starts_with("  fix e\u{301} parser/") && !narrow.contains(" · "));
    }
}
