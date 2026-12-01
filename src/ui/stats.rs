use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use antty::model::{Model, Ts};
use antty::stats::{SessionEvents, Stats, Subject, compute, compute_all_with_session_events, subject_for};
use antty::tui::{Bar, StatsView, append_stats_chart, ordered_bar_lines, render_stats_column, stats_block, stats_grid};

use super::AppRef;

/// An event bar for a participant, a session, or a group of sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Group {
    You,
    Session(usize),
    /// Participants without a session other than `you`; they have no timeline row.
    NoSession,
    /// Sessions folded into the timeline's `⋯ N older` row.
    Older { sessions: usize, active: usize },
    /// Sessions without a bar of their own: hidden in the popup for lack of rows, or merged on
    /// the rail.
    More { sessions: usize, active: usize },
    /// Every session: the bottom `sessions` row.
    All { active: usize },
}

/// Merge only session events; groups with no session never contribute to an average.
fn merge_sessions(groups: &[(Group, usize)]) -> (usize, usize, usize) {
    let (mut sessions, mut active, mut count) = (0, 0, 0);
    for &(group, n) in groups {
        let (s, a) = match group {
            Group::Session(_) => (1, 1),
            Group::Older { sessions, active } => (sessions, active),
            _ => continue,
        };
        sessions += s;
        active += a;
        count += n;
    }
    (sessions, active, count)
}

/// One comparison per frame, shared when the panel is visible behind the popup.
pub(super) struct Comparison<'a> {
    label: String,
    selection: Option<Stats>,
    all: Stats,
    model: &'a Model,
    events: SessionEvents,
    /// Non-empty event groups in timeline order: `you`, shown sessions, folded sessions, no session.
    groups: Vec<(Group, usize)>,
    range: bool,
}

impl<'a> Comparison<'a> {
    pub(super) fn new(app: &AppRef<'a>, gantt_width: u16) -> Self {
        let window = window(app, gantt_width);
        let (label, subject) = subject_for(app.model, app.tree, app.rows.get(app.ui.selected).copied());
        let selection =
            (!matches!(subject, Subject::All)).then(|| compute(app.model, app.projection, &subject, window));
        let (all, events) = compute_all_with_session_events(app.model, app.projection, window);
        let (shown, folded) = antty::tree::session_rows(app.model, app.projection, &app.ui.expand);
        let mut groups = vec![(Group::You, events.you)];
        groups.extend(shown.iter().map(|&s| (Group::Session(s), events.by_session[s])));
        if !folded.is_empty() {
            let (mut active, mut count) = (0, 0);
            for &s in &folded {
                let n = events.by_session[s];
                active += usize::from(n > 0);
                count += n;
            }
            groups.push((Group::Older { sessions: folded.len(), active }, count));
        }
        groups.push((Group::NoSession, events.no_session));
        groups.retain(|&(_, count)| count > 0);
        Self { label, selection, all, model: app.model, events, groups, range: window.is_some() }
    }

    fn selected(&self) -> &Stats {
        self.selection.as_ref().unwrap_or(&self.all)
    }

    /// The events header: how many timeline events and the mean per active session, or that
    /// there are none to count. Drops "active" when the full line is wider than `width`.
    fn summary(&self, width: usize) -> String {
        let SessionEvents { total, you, no_session, active, .. } = self.events;
        let noun = if total == 1 { "event" } else { "events" };
        match (total, active) {
            (0, _) if self.range => "No events in view".into(),
            (0, _) => "No events".into(),
            (_, 0) => format!("{total} {noun} · none in sessions"),
            _ => {
                let mean = (total - you - no_session) as f64 / active as f64;
                let full = format!("{total} {noun} · {mean:.1}/active session");
                // ASCII apart from `·`, so chars are cells.
                if full.chars().count() <= width { full } else { format!("{total} {noun} · {mean:.1}/session") }
            }
        }
    }

    /// An empty visible range may still have events in all time.
    fn suggest_all_time(&self) -> bool {
        self.range && self.events.total == 0
    }

    fn all_row(&self) -> Option<(Group, usize)> {
        let SessionEvents { total, you, no_session, active, .. } = self.events;
        (active > 1).then(|| (Group::All { active }, total - you - no_session))
    }

    fn bar(&self, (group, count): (Group, usize)) -> Bar {
        let (label, color, active) = match group {
            Group::You => ("you".into(), super::color_for(self.model, Model::YOU), None),
            Group::Session(s) => {
                let s = &self.model.sessions[s];
                let title = if s.title.is_empty() { &s.id } else { &s.title };
                (super::compare::safe(title), super::color_for(self.model, s.main), None)
            }
            Group::NoSession => ("no session".into(), Color::DarkGray, None),
            Group::Older { sessions, active } => (format!("⋯ {sessions} older"), Color::DarkGray, Some(active)),
            Group::More { sessions, active } => (format!("+{sessions} more"), Color::DarkGray, Some(active)),
            Group::All { active } => ("sessions".into(), Color::Reset, Some(active)),
        };
        if let Some(active) = active {
            let value = count as f64 / active.max(1) as f64;
            Bar { label, value, text: format!("{value:.1}"), note: format!(" ({count})"), color }
        } else {
            Bar { label, value: count as f64, text: count.to_string(), note: String::new(), color }
        }
    }

    /// At most `rows` rail bars; overflow merges into one `+N more` bar.
    fn rail_bars(&self, rows: usize, width: u16) -> Vec<Line<'static>> {
        let groups = &self.groups;
        let all = self.all_row().filter(|_| rows >= 3);
        let g = rows - usize::from(all.is_some());
        let mut items = Vec::with_capacity(rows.min(groups.len() + usize::from(all.is_some())));
        if groups.len() <= g {
            items.extend(groups.iter().map(|&group| self.bar(group)));
        } else if g >= 2 {
            let ns = usize::from(groups.last().is_some_and(|(group, _)| *group == Group::NoSession));
            let keep_no_session = g - 1 > ns;
            let keep = if keep_no_session { g - 1 - ns } else { g - 1 };
            let end = groups.len() - ns;
            let (sessions, active, count) = merge_sessions(&groups[keep..end]);
            items.extend(groups[..keep].iter().map(|&group| self.bar(group)));
            items.push(self.bar((Group::More { sessions, active }, count)));
            if keep_no_session {
                items.extend(groups[end..].iter().map(|&group| self.bar(group)));
            }
        }
        items.extend(all.map(|group| self.bar(group)));
        ordered_bar_lines(&items, width, 10)
    }

    /// At most `rows` popup bars; overflow hides middle sessions behind `+N more`, keeping
    /// the `⋯ N older` and `no session` bars when they leave room for a head row.
    fn popup_bars(&self, rows: usize, width: u16) -> Vec<Line<'static>> {
        let groups = &self.groups;
        let all = self.all_row().filter(|_| rows >= 2);
        let g = rows - usize::from(all.is_some());
        let mut items = Vec::with_capacity(rows.min(groups.len() + usize::from(all.is_some())));
        if groups.len() <= g {
            items.extend(groups.iter().map(|&group| self.bar(group)));
        } else if g > 0 {
            let pinned = groups.iter().filter(|(group, _)| matches!(group, Group::Older { .. } | Group::NoSession)).count();
            let (head, tail) = match (g - 1).checked_sub(pinned) {
                Some(head) if head >= 1 => (head, groups.len() - pinned),
                _ => (g - 1, groups.len()),
            };
            let (sessions, active, count) = merge_sessions(&groups[head..tail]);
            items.extend(groups[..head].iter().map(|&group| self.bar(group)));
            if count > 0 {
                items.push(self.bar((Group::More { sessions, active }, count)));
            }
            items.extend(groups[tail..].iter().map(|&group| self.bar(group)));
        }
        items.extend(all.map(|group| self.bar(group)));
        ordered_bar_lines(&items, width, 22)
    }

    /// Rail section: title, summary, then bars in the rest of `height`.
    fn append_events(&self, lines: &mut Vec<Line<'static>>, width: u16, height: usize) {
        if height == 0 {
            return;
        }
        if height > 1 {
            lines.push(Line::from("Events by session").bold());
        }
        lines.push(Line::from(self.summary(width.into())));
        if self.suggest_all_time() && height > 2 {
            lines.push(Line::from("I, then v: all time").fg(Color::DarkGray));
        }
        lines.extend(self.rail_bars(height.saturating_sub(2), width));
    }
}

fn window(app: &AppRef, gantt_width: u16) -> Option<(Ts, Ts)> {
    app.ui
        .stats_window
        .then(|| (app.view.column(0).range().0, app.view.column(i64::from(gantt_width.max(1) - 1)).range().1))
}

pub(super) fn render_panel(
    f: &mut Frame, area: Rect, comparison: &Comparison<'_>, stacked_detail: bool, hide_hint: bool,
) {
    let view = StatsView {
        label: &comparison.label,
        selected: comparison.selected(),
        all: &comparison.all,
        range: comparison.range,
        share: false,
    };
    let title = match (stacked_detail, view.range) {
        (true, true) => "Stats · tree row · range",
        (true, false) => "Stats · tree row · all time",
        (false, true) => "Stats · range",
        (false, false) => "Stats · all time",
    };
    let block = stats_block(title, hide_hint);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let height = usize::from(inner.height);
    let grid = stats_grid(&view, inner.width);
    let mut lines = Vec::new();
    if height < grid.len() + 2 {
        comparison.append_events(&mut lines, inner.width, height.min(2));
        let remaining = height.saturating_sub(lines.len());
        lines.extend(grid.into_iter().take(remaining));
    } else {
        lines = grid;
        let remaining = height - lines.len() - 2;
        let ranking = if remaining >= 4 { remaining - 2 } else { remaining }.min(6);
        comparison.append_events(&mut lines, inner.width, ranking + 2);
        if height - lines.len() >= 2 {
            append_stats_chart(&mut lines, inner, view.selected);
        }
    }
    f.render_widget(Paragraph::new(lines), inner);
}

pub(super) fn render_popup(f: &mut Frame, area: Rect, comparison: &Comparison<'_>) {
    let title = if comparison.range {
        "Stats  (v range/all · j/k move · q/Esc close) · range"
    } else {
        "Stats  (v range/all · j/k move · q/Esc close) · all time"
    };
    f.render_widget(Clear, area);
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    f.render_widget(block, area);
    let wanted = 1 + comparison.groups.len() + usize::from(comparison.all_row().is_some());
    let ranking_height = (inner.height / 2).max(2).min(inner.height).min(u16::try_from(wanted).unwrap_or(u16::MAX));
    let columns = Rect { height: inner.height - ranking_height, ..inner };
    let ranking = Rect { y: columns.bottom(), height: ranking_height, ..inner };
    let mut lines = Vec::new();
    if ranking_height > 0 {
        lines.push(Line::from(vec![
            Span::raw("Events by session").bold(),
            // 20 cells: "Events by session · ".
            Span::raw(format!(" · {}", comparison.summary(usize::from(ranking.width).saturating_sub(20)))),
            Span::raw(if comparison.suggest_all_time() { " · v: all time" } else { "" }).fg(Color::DarkGray),
        ]));
        lines.extend(comparison.popup_bars(usize::from(ranking_height) - 1, ranking.width));
    }
    f.render_widget(Paragraph::new(lines), ranking);
    if columns.is_empty() {
        return;
    }
    if let Some(selection) = &comparison.selection {
        let [left, _, right] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(2), Constraint::Fill(1)]).areas(columns);
        render_stats_column(f, left, &comparison.label, selection);
        render_stats_column(f, right, "all", &comparison.all);
    } else {
        render_stats_column(f, columns, "all", &comparison.all);
    }
}
