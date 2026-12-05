use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use antty::cmdline::CmdKind;
use antty::filter::{Action, ActionKey, label};

use super::{AppRef, Immersion};
use antty::tui::{APPLIED_BG, BAND_BG, HIGHLIGHT_FG, PILL_BG, fit_head, fit_middle, truncate};

pub fn render(f: &mut Frame, area: Rect, app: &AppRef) {
    if let Some(line) = &app.ui.cmdline {
        if area.is_empty() {
            return;
        }
        let binding = app.ui.git_actions.as_ref().and_then(|draft| draft.prompt_checkout(&line.text));
        let label = match binding {
            Some(Some(id)) => Some(("", checkout_label(app, id))),
            Some(None) => Some(("current target: ", app.model.roots[app.target].label.clone())),
            None if line.kind == CmdKind::Command => target_label(app).map(|name| ("target: ", name.to_owned())),
            None => None,
        };
        let room = usize::from(area.width).saturating_sub(1);
        if let Some((kind, name)) = label.filter(|(kind, _)| kind.width() + 2 <= room / 2) {
            let overhead = kind.width() + 2;
            // Reserve enough identity to distinguish long names, without crowding out the command.
            let name_room = (room / 3).saturating_sub(overhead).max(16).min((room / 2).saturating_sub(overhead));
            let name = antty::git::action_label(&name);
            let name = fit_middle(&name, name_room);
            let prefix = format!("[{kind}{name}] :");
            let available = room - prefix.width();
            let mark = if available != 0 && line.text.width() > available { "…" } else { "" };
            let suffix = command_suffix(&line.text, available - mark.width());
            let x = (prefix.width() + mark.width() + suffix.width()).min(room);
            f.render_widget(Paragraph::new(format!("{prefix}{mark}{suffix}")), area);
            f.set_cursor_position((area.x + x as u16, area.y));
        } else {
            let text = format!("{}{}", line.kind.prompt(), line.text);
            f.render_widget(Paragraph::new(text), area);
            let x = (1 + line.text.width()).min(room);
            f.set_cursor_position((area.x + x as u16, area.y));
        }
        return;
    }
    let width = area.width as usize;
    // While the view is restricted the bar sits on a band, so the restriction is visible at
    // a glance even where the strip above it is not drawn (a filter alone).
    let band = immersed(app).then(|| Style::default().fg(HIGHLIGHT_FG).bg(BAND_BG));
    let paint = |style: Style| band.map_or(style, |band| band.patch(style));
    if let Some(msg) = &app.ui.flash {
        // A flash (e.g. an unknown `:` command) replaces the whole bar, like vim's error line,
        // so it's never at risk of being truncated away by the hints/right-side text.
        let text = truncate(msg, width);
        f.render_widget(Paragraph::new(text).style(paint(Style::default().fg(Color::Red))), area);
        return;
    }
    const HINTS: &str = "; Git actions | Nav (j/k/h/l) | Zoom (+/-) | Now (t) | Fit (f) | Detail (⏎) | Sessions (s) | Help (?) | Quit (:q)";
    // First, so a narrow terminal keeps it: the file-first entry to compare.
    let file_row = app.ui.view_mode() == super::Mode::Normal
        && super::file_review::reviewable(app.tree, app.rows.get(app.ui.selected).copied()).is_some();
    let hints = if file_row { format!("Compare file (d) | {HINTS}") } else { HINTS.to_owned() };
    let mut right = format!(
        "{} · {} sessions · watch:{} · follow:{} · gaps:{}",
        app.view.zoom_label(),
        app.model.sessions.len(),
        if app.ui.watch_on { "on" } else { "off" },
        if app.ui.expand.auto_follow { "on" } else { "off" },
        if app.view.collapse_gaps() { "on" } else { "off" }
    );
    if let Some((done, total)) = app.ui.loading {
        right = format!("indexing {done}/{total} · {right}");
    }
    if app.model.roots.len() > 1 {
        right.push_str(match app.ui.files_view {
            antty::tree::FilesView::Merged => " · worktrees:merged",
            antty::tree::FilesView::Separate => " · worktrees:separate",
        });
    }
    // An applied action filter changes what every row shows, so like the stats state it keeps
    // its width instead of being clipped with the right-hand status text.
    let filtered = filter_label(app).map_or_else(String::new, |actions| format!(" · filter:{actions} (F)"));
    if app.ui.view_mode() == super::Mode::FileReview {
        // The review's header names its checkout and scope; timeline telemetry would compete
        // with it. Notices and an applied filter still change what the review shows.
        let notices = [app.ui.evidence_notice.as_deref(), app.ui.status_extra.as_deref(), filtered.strip_prefix(" · ")];
        let text = notices.into_iter().flatten().collect::<Vec<_>>().join(" · ");
        f.render_widget(Paragraph::new(truncate(&text, width)).style(paint(Style::default())), area);
        return;
    }
    if let Some(query) = &app.ui.search {
        right = format!("/{query} · {right}");
    }
    let mut showcmd = app.ui.count.map_or_else(String::new, |n| n.to_string());
    if let Some(prefix) = app.ui.pending {
        showcmd.push(prefix);
    }
    if !showcmd.is_empty() {
        right = format!("{showcmd} · {right}");
    }
    // Keep the stats state readable even when the narrow layout clips the other status text.
    let stats =
        match (app.ui.stats_window, app.ui.sidebar.stats_requested() && area.width < antty::tui::STATS_MIN_WIDTH) {
            (true, true) => " · stats:range · stats:narrow",
            (true, false) => " · stats:range",
            (false, true) => " · stats:narrow",
            (false, false) => "",
        };
    let target = target_label(app).map(|label| {
        let label = antty::git::action_label(label);
        format!(" · target:{}", fit_middle(&label, width / 3))
    });
    let room = width.saturating_sub(stats.width() + filtered.width() + target.as_deref().map_or(0, str::width));
    // Notices (damaged journals, failed saves) outrank the static hints, so they keep their width.
    let joined;
    let notice = match (&app.ui.evidence_notice, &app.ui.status_extra) {
        (Some(evidence), Some(status)) => {
            joined = format!("{evidence} · {status}");
            Some(joined.as_str())
        }
        (evidence, status) => evidence.as_deref().or(status.as_deref()),
    };
    let notice = match notice {
        Some(err) if err.width() + 3 < room => format!(" · {err}"),
        Some(err) => fit_head(err, room).into_owned(),
        None => String::new(),
    };
    let width = room.saturating_sub(notice.width());
    let left = fit_head(&hints, width);
    let left_len = left.width();
    let right_len = right.width();
    let mut text = if width == 0 {
        String::new()
    } else if left_len + right_len + 2 <= width {
        let pad = width - left_len - right_len;
        format!("{left}{}{right}", " ".repeat(pad))
    } else {
        fit_head(&format!("{left}  {right}"), width).into_owned()
    };
    text.push_str(&notice);
    text.push_str(&filtered);
    if let Some(target) = target {
        text.push_str(&target);
    }
    text.push_str(stats);
    f.render_widget(Paragraph::new(text).style(paint(Style::default())), area);
}

fn target_label<'a>(app: &AppRef<'a>) -> Option<&'a str> {
    (app.model.roots.len() > 1 && app.target != 0).then(|| app.model.roots[app.target].label.as_str())
}

/// A scope, pinned tree, history or action filter restricts what the main view shows.
fn immersed(app: &AppRef) -> bool {
    !app.spec.is_default() || app.model.action_filter.is_some()
}

fn command_suffix(text: &str, room: usize) -> &str {
    let mut left = room;
    let mut start = text.len();
    for (i, grapheme) in text.grapheme_indices(true).rev() {
        let width = grapheme.width();
        if width > left {
            break;
        }
        left -= width;
        start = i;
    }
    &text[start..]
}

fn checkout_label(app: &AppRef, c: &antty::context::CheckoutId) -> String {
    app.model.checkout_root(c).map_or_else(|| c.0.display().to_string(), |i| app.model.roots[i].label.clone())
}

pub(super) fn scope_label(app: &AppRef, scope: &antty::projection::ActivityScope) -> String {
    use antty::projection::ActivityScope;
    match scope {
        ActivityScope::All => "all activity".into(),
        ActivityScope::Checkout(c) => format!("checkout {}", checkout_label(app, c)),
        ActivityScope::ObservedRef { checkout: c, full_ref } => {
            format!("{} {}", checkout_label(app, c), full_ref.strip_prefix("refs/heads/").unwrap_or(full_ref))
        }
        ActivityScope::Context(id) => {
            let c = app.model.context_history.contexts.get(id);
            format!("{} interval #{}", c.map_or_else(|| "?".into(), |c| checkout_label(app, &c.checkout)), id.sequence)
        }
        ActivityScope::Unknown => "unknown / uncertain".into(),
        ActivityScope::Outside(base) => format!("outside {}", scope_label(app, base)),
    }
}

/// The actions an applied filter keeps (`write,fs`, `none`, `+scripts`), or `None` when every
/// action shows.
pub(super) fn filter_label(app: &AppRef) -> Option<String> {
    let filter = app.model.action_filter.as_ref()?;
    let mut tools: Vec<_> = filter.fs_during.iter().map(String::as_str).collect();
    tools.sort_unstable();
    let mut keys: Vec<String> = Action::ALL
        .into_iter()
        .filter(|a| filter.actions.contains(a))
        .map(ActionKey::Fixed)
        .chain(tools.into_iter().map(ActionKey::FsDuring))
        .map(label)
        .collect();
    if keys.is_empty() {
        keys.push("none".into());
    }
    if filter.scripts_only {
        keys.push("+scripts".into());
    }
    Some(keys.join(","))
}

/// The tree source. With several checkouts a pin names the checkout it replaces, and the
/// separate view says which other checkout groups still show (and `e` opens) live files.
fn source_label(app: &AppRef, oid: bool) -> String {
    use antty::projection::TreeSource;
    let TreeSource::Pinned { checkout, label, commit, .. } = &app.spec.source else { return "working".to_owned() };
    let at = if oid { format!(" @ {}", &commit.as_str()[..7]) } else { String::new() };
    if app.model.roots.len() < 2 {
        return format!("{label}{at} [pinned]");
    }
    let pinned = checkout_label(app, checkout);
    let live = match app.ui.files_view {
        antty::tree::FilesView::Merged => String::new(),
        antty::tree::FilesView::Separate => match app.model.roots.len() - 1 {
            1 => {
                let pinned_root = app.model.checkout_root(checkout);
                let other = (0..app.model.roots.len()).find(|&i| Some(i) != pinned_root);
                format!(" · {} live", other.map_or("other", |i| app.model.roots[i].label.as_str()))
            }
            n => format!(" · {n} others live"),
        },
    };
    format!("{pinned} {label}{at} [pinned]{live}")
}

/// One strip segment: an active restriction and which kind of change applies it.
struct Pill {
    /// Shown before the value; empty when the value names itself (history's full form).
    category: &'static str,
    values: Vec<String>,
    whole: bool,
    part: Option<Immersion>,
}

impl Pill {
    /// The value at `tier`; pills with fewer forms reuse their most compact one.
    fn value(&self, tier: usize) -> &str {
        &self.values[tier.min(self.values.len() - 1)]
    }

    fn text(&self, tier: usize) -> String {
        match self.category {
            "" => self.value(tier).to_owned(),
            category => format!("{category} {}", self.value(tier)),
        }
    }

    fn width(&self, tier: usize) -> usize {
        self.text(tier).width()
    }

    fn padded(&self, tier: usize, budget: usize) -> String {
        let category = self.category;
        let value = self.value(tier);
        if self.width(tier) <= budget {
            format!(" {} ", self.text(tier))
        } else if self.whole {
            format!(" {} ", fit_head(&self.text(tier), budget))
        } else {
            let value_room = budget.saturating_sub(category.width() + 1);
            if value_room == 0 {
                format!(" {} ", fit_head(category, budget))
            } else {
                format!(" {category} {} ", fit_middle(value, value_room))
            }
        }
    }
}

/// Pills on one line, the last applied restriction accented (and bold, which survives NO_COLOR).
fn pill_line(pills: &[Option<Pill>], last: Option<Immersion>, width: usize) -> Line<'static> {
    let neutral = Style::default().fg(HIGHLIGHT_FG).bg(PILL_BG);
    let accent = Style::default().fg(HIGHLIGHT_FG).bg(APPLIED_BG).add_modifier(Modifier::BOLD);
    let pills = pills.iter().flatten();
    let count = pills.clone().count();
    // Two padding cells per pill and one gap between pills.
    let available = (width + 1).saturating_sub(3 * count);
    let tier = (0..3).find(|&tier| pills.clone().map(|pill| pill.width(tier)).sum::<usize>() <= available);
    let mut budgets = if tier.is_none() { compact_budgets(pills.clone(), available) } else { None };
    let tier = tier.unwrap_or(2);
    let mut spans = Vec::with_capacity(2 * count);
    let mut room = width;
    for pill in pills {
        let gap = usize::from(!spans.is_empty());
        let budget = budgets.as_mut().map_or_else(|| room.saturating_sub(2 + gap), |widths| widths.next().unwrap());
        if budget == 0 {
            break;
        }
        let text = pill.padded(tier, budget);
        room -= text.width() + gap;
        if gap != 0 {
            spans.push(Span::raw(" "));
        }
        let style = if pill.part.is_some() && pill.part == last { accent } else { neutral };
        spans.push(Span::styled(text, style));
    }
    Line::from(spans)
}

/// Reserve the categories and history's safety text, then share remaining space among the values.
/// If even the minimums do not fit, the caller uses the space greedily from the left.
fn compact_budgets<'a>(pills: impl Iterator<Item = &'a Pill>, available: usize) -> Option<impl Iterator<Item = usize>> {
    let mut widths: Vec<_> = pills
        .enumerate()
        .map(|(i, pill)| {
            let wanted = pill.width(2);
            let floor = if pill.whole { wanted } else { wanted.min(pill.category.width() + 4) };
            (i, floor, wanted - floor)
        })
        .collect();
    let mut remaining = available.checked_sub(widths.iter().map(|&(_, floor, _)| floor).sum())?;
    widths.sort_unstable_by_key(|&(i, _, need)| (need, i));
    let count = widths.len();
    for (i, (_, budget, need)) in widths.iter_mut().enumerate() {
        let extra = (*need).min(remaining / (count - i));
        *budget += extra;
        remaining -= extra;
    }
    widths.sort_unstable_by_key(|&(i, _, _)| i);
    Some(widths.into_iter().map(|(_, budget, _)| budget))
}

/// Two lines while a non-default scope or source is active: the active restrictions as
/// pills, then how to reset them and what they leave out. Reset text comes first so narrow
/// terminals keep it.
pub fn render_strip(f: &mut Frame, area: Rect, app: &AppRef) {
    use antty::projection::{ActivityScope, TreeSource};
    let width = usize::from(area.width);
    let last = app.ui.last_applied;
    let hidden_lanes = app.tree.branches.hidden;
    let lanes = if hidden_lanes == 0 { String::new() } else { format!(" · lanes {hidden_lanes}") };
    let scope = match &app.spec.activity {
        ActivityScope::All => None,
        scope => {
            // Wide and short tiers name the checkout; the compact one drops it when it is the target.
            let label = scope_label(app, scope);
            let mut values = vec![label.clone(), label];
            if let ActivityScope::ObservedRef { checkout, full_ref } = scope
                && app.model.checkout_root(checkout) == Some(app.target)
            {
                values.push(full_ref.strip_prefix("refs/heads/").unwrap_or(full_ref).to_owned());
            }
            Some(Pill { category: "scope", values, whole: false, part: Some(Immersion::Scope) })
        }
    };
    let filter = filter_label(app).map(|actions| Pill {
        category: "filter",
        values: vec![actions],
        whole: false,
        part: Some(Immersion::Filter),
    });
    if let Some(strip) = super::history::strip_lines(app) {
        // The full form reads `repo @ <stamp> · read-only …`; narrower tiers say `history` first.
        let [full, short, compact] = strip.pill;
        let values = vec![full, format!("history {short}"), format!("history {compact}")];
        let history = Pill { category: "", values, whole: true, part: Some(Immersion::History) };
        let pills = [Some(history), scope, filter];
        let text =
            vec![pill_line(&pills, last, width), Line::from(truncate(&format!("{}{lanes}", strip.second), width))];
        f.render_widget(Paragraph::new(text), area);
        return;
    }
    let target = &app.model.roots[app.target.min(app.model.roots.len() - 1)].label;
    let checkout = Pill { category: "checkout", values: vec![target.clone()], whole: false, part: None };
    let tree = match &app.spec.source {
        TreeSource::Working => None,
        TreeSource::Pinned { label, .. } => {
            let mut values = vec![source_label(app, true), source_label(app, false)];
            if app.model.roots.len() == 1 {
                values.push(label.clone());
            }
            Some(Pill { category: "tree", values, whole: false, part: Some(Immersion::Tree) })
        }
    };
    let pills = [Some(checkout), scope, tree, filter];
    let p = app.projection;
    let empty = !p.is_unrestricted() && p.visible_events(app.model).next().is_none() && p.spans(app.model).is_empty();
    // Known activity the scope leaves out: the selection itself while viewing what is outside it.
    let known = match &app.spec.activity {
        ActivityScope::Outside(_) => "selection",
        ActivityScope::Unknown => "known",
        _ => "outside",
    };
    let mut second = if empty {
        "No recorded activity in this scope · :scope unknown · :scope all".to_owned()
    } else {
        format!(
            ":scope all · :tree work reset │ hidden: {known} {} · unknown {} · uncertain {}",
            p.outside, p.unknown, p.uncertain
        )
    };
    second.push_str(&lanes);
    if let Some(super::GitOp::Tree { revision, label, .. }) = app.git_pending {
        second = format!("resolving {}… · {second}", label.as_deref().unwrap_or(revision));
    }
    let text = vec![pill_line(&pills, last, width), Line::from(truncate(&second, width))];
    f.render_widget(Paragraph::new(text), area);
}
