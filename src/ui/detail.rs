use std::borrow::Cow;
use std::path::{Path, PathBuf};

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span as TSpan};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use unicode_width::UnicodeWidthChar;

use antty::context::{
    AttributionEvidence, CheckoutTransition, ContentState, ContentUnavailable, ContextId, EventContext, HeadState,
    TimeEvidence,
};

use antty::model::{EventDetail, FileEvent, FsChange, Model, ParticipantId, ParticipantKind, Scope, TouchSource, Ts};
use antty::script_runs::{Revision, RunOutcome, ScriptRun};
use antty::tree::{FileOwner, NodeKey, Row};

use super::gantt_pane::branch_span;
use super::{AppRef, DetailItem};
use antty::branches::{BoundsEvidence, branch_switch, local_branch, unassigned};
use antty::tui::{HIGHLIGHT_FG, SELECTED_BG};

pub fn event_kind_label(e: &FileEvent) -> Cow<'_, str> {
    let label = match &e.source {
        TouchSource::Tool(t) if t == "web_search" => "search",
        TouchSource::Tool(t) if matches!(t.as_str(), "read" | "mcp" | "eval") => t.as_str(),
        TouchSource::Tool(t) if t == "shell" => "shell write",
        TouchSource::Tool(t) if t == "inline" => "inline script",
        TouchSource::Tool(_) => match e.detail {
            EventDetail::Moved { .. } => "move",
            EventDetail::Removed => "remove",
            _ => "write",
        },
        TouchSource::Window(t) => {
            if let EventDetail::Fs { change, .. } = e.detail {
                return Cow::Owned(format!(
                    "{t} {}",
                    match change {
                        FsChange::Created => "created",
                        FsChange::Modified => "modified",
                        FsChange::Removed => "removed",
                    }
                ));
            }
            t.as_str()
        }
        TouchSource::Inferred => "inferred",
        TouchSource::Watcher => match e.detail {
            EventDetail::Fs { change: FsChange::Created, .. } => "fs created",
            EventDetail::Fs { change: FsChange::Modified, .. } => "fs modified",
            EventDetail::Fs { change: FsChange::Removed, .. } => "fs removed",
            EventDetail::Moved { .. } => "fs move",
            _ => "fs",
        },
    };
    Cow::Borrowed(label)
}

/// Who an event is listed under. The You row groups watcher activity; where the watcher
/// evidence leaves authorship open, the label says so instead of naming a participant.
pub fn author_label<'a>(model: &'a Model, e: &FileEvent) -> &'a str {
    match e.observation.as_ref().map(|o| o.attribution) {
        Some(AttributionEvidence::TransitionUncertain | AttributionEvidence::PossibleDuplicate) => "author uncertain",
        Some(AttributionEvidence::AuthorUnavailable) => "author unavailable",
        _ => &model.participants[e.who.0].label,
    }
}

fn tilde_display(p: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && let Ok(rest) = p.strip_prefix(&home)
    {
        return if rest.as_os_str().is_empty() { "~".to_string() } else { format!("~/{}", rest.display()) };
    }
    p.display().to_string()
}

/// Human-readable rendering of a `FileEvent` target, including its checkout when multiple
/// roots are shown; external/session-temp paths are abbreviated under `$HOME`.
pub fn display_target(model: &Model, e: &FileEvent) -> String {
    display_scoped(model, e.scope, &e.rel)
}

/// `rel` read according to `scope`, as `display_target` shows it.
pub fn display_scoped(model: &Model, scope: Scope, rel: &Path) -> String {
    match scope {
        Scope::Project(i) => model.project_display(i, rel),
        Scope::Remote | Scope::WebFetch => rel.display().to_string(),
        Scope::External => tilde_display(rel),
        Scope::WebSearch => format!("search: {}", rel.display()),
        Scope::Mcp => format!("mcp: {}", rel.display()),
        Scope::Session(_) => match model.session_dir_split(rel) {
            Some((_, rest)) if rest.starts_with("local") => {
                format!("local://{}", rest.strip_prefix("local").unwrap().display())
            }
            Some((_, rest)) if rest.starts_with("eval") => {
                format!("eval: {}", rest.strip_prefix("eval").unwrap().display())
            }
            Some((_, rest)) if rest.starts_with("shell") => {
                format!("shell: {}", rest.strip_prefix("shell").unwrap().display())
            }
            _ => tilde_display(rel),
        },
    }
}

fn run_admitted(app: &AppRef, who: ParticipantId, run: &ScriptRun) -> bool {
    if !app.model.visible(who)
        || app.projection.cutoff.is_some_and(|at| run.time_evidence != TimeEvidence::Recorded || run.end > at)
    {
        return false;
    }
    let root = app.model.execution_root(who, run.cwd.as_deref());
    if let Some(checkout) = &app.projection.checkout
        && (root.is_none() || root != app.model.checkout_root(checkout))
    {
        return false;
    }
    let context = root
        .map_or(EventContext::Unknown, |root| app.model.resolve_context(root, run.start, run.end, run.time_evidence));
    app.projection.scope.admits(app.model, context)
}

fn append_runs(app: &AppRef, row: Row, items: &mut Vec<(Ts, DetailItem)>) {
    if app.model.action_filter.is_none() {
        items.extend(row_runs(app, row));
    }
}

/// The selected row has admitted script runs that the action filter keeps out of Detail.
pub(crate) fn runs_hidden_by_filter(app: &AppRef) -> bool {
    app.model.action_filter.is_some()
        && app.rows.get(app.ui.selected).is_some_and(|&row| !row_runs(app, row).is_empty())
}

/// Admitted runs belonging to `row`, before action filtering.
fn row_runs(app: &AppRef, row: Row) -> Vec<(Ts, DetailItem)> {
    let mut items = Vec::new();
    if app.model.script_runs.is_empty() {
        return items;
    }
    let leaf = match row {
        Row::Participant(..) => None,
        Row::Node(idx) if !app.tree.nodes[idx].is_dir => Some(&app.tree.nodes[idx]),
        _ => return items,
    };
    // Display paths can be compacted or lossy. Match non-project leaves by event identity.
    let mut scoped = std::collections::HashSet::new();
    if let Some(node) = leaf
        && matches!(node.key, NodeKey::Other(_))
    {
        scoped.extend(node.events.iter().filter_map(|&i| {
            let e = &app.model.events[i];
            matches!(e.scope, Scope::Session(_) | Scope::External).then_some((e.scope, e.rel.as_path()))
        }));
    }
    for ((who, id), run) in &app.model.script_runs {
        let caller = ParticipantId(*who);
        let matched = match (row, leaf.map(|node| &node.key)) {
            (Row::Participant(pid, _), _) => pid == caller,
            (_, Some(NodeKey::File { owner, rel, .. })) => {
                matches!(run.target.scope, Scope::Project(root)
                if run.target.rel == *rel
                    && match owner {
                        FileOwner::Merged => true,
                        FileOwner::Checkout(checkout) => app.model.checkout_root(checkout) == Some(root),
                    })
            }
            _ => scoped.contains(&(run.target.scope, run.target.rel.as_path())),
        };
        if matched && run_admitted(app, caller, run) {
            items.push((run.end, DetailItem::ScriptRun { who: caller, id: id.clone() }));
        }
    }
    items
}

pub(super) fn script_run<'a>(app: &AppRef<'a>, who: ParticipantId, id: &str) -> &'a ScriptRun {
    &app.model.script_runs[&(who.0, id.to_owned())]
}

/// The selected row's events/spans/prompts, newest first.
pub fn resolve_items(app: &AppRef) -> Vec<DetailItem> {
    if let Some(activity) = &app.ui.linked_activity {
        return activity.events(app.model).iter().map(|(i, _)| DetailItem::Event(*i)).collect();
    }
    if app.ui.selected >= app.rows.len() {
        return Vec::new();
    }
    let row = app.rows[app.ui.selected];
    let mut items: Vec<(Ts, DetailItem)> = match row {
        Row::Node(idx) => app.tree.nodes[idx]
            .events
            .iter()
            .filter(|&&i| app.projection.visible(app.model, i))
            .map(|&i| (app.model.events[i].end, DetailItem::Event(i)))
            .collect(),
        Row::Participant(pid, _) if app.model.action_filter.is_some() => app
            .projection
            .visible_events(app.model)
            .filter(|(_, e)| e.who == pid)
            .map(|(i, e)| (e.end, DetailItem::Event(i)))
            .collect(),
        Row::Participant(pid, _) => {
            let mut v: Vec<(Ts, DetailItem)> = app
                .projection
                .spans(app.model)
                .iter()
                .filter(|s| s.who == pid)
                .map(|s| (s.end, DetailItem::Span { who: pid, start: s.start, end: s.end }))
                .collect();
            let p = &app.model.participants[pid.0];
            if p.kind == ParticipantKind::Main
                && let Some(sidx) = p.session
            {
                for (i, pr) in app.model.prompts.iter().enumerate() {
                    if pr.session == sidx && app.projection.prompt(i) {
                        v.push((pr.at, DetailItem::Prompt { at: pr.at }));
                    }
                }
            }
            v
        }
        Row::ContextLane => match app.spec.history.as_ref() {
            Some(spec) => super::history::coverage(app.model, &spec.checkout)
                .into_iter()
                .map(|c| {
                    (
                        c.start,
                        DetailItem::Coverage {
                            start: c.start,
                            end: c.end,
                            observed_context: c.observed_context,
                            short: c.short,
                            long: c.long,
                            transition: c.transition,
                        },
                    )
                })
                .collect(),
            None => Vec::new(),
        },
        Row::Branch(i) if app.projection.revision == app.model.revision => {
            app.tree.branches.lanes[i].events.iter().map(|&i| (app.model.events[i].end, DetailItem::Event(i))).collect()
        }
        Row::Section(_) | Row::Fold | Row::BranchFold | Row::Branch(_) => Vec::new(),
    };
    append_runs(app, row, &mut items);
    items.sort_by(|(a_time, a), (b_time, b)| {
        b_time.cmp(a_time).then_with(|| match (a, b) {
            (DetailItem::ScriptRun { who: a, id: a_id }, DetailItem::ScriptRun { who: b, id: b_id }) => {
                (a, a_id).cmp(&(b, b_id))
            }
            (DetailItem::ScriptRun { .. }, _) => std::cmp::Ordering::Greater,
            (_, DetailItem::ScriptRun { .. }) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Equal,
        })
    });
    items.into_iter().map(|(_, it)| it).collect()
}

/// The item at `app.ui.detail_selected`, clamped to the last index; None if the list is empty.
pub fn selected_item(app: &AppRef) -> Option<DetailItem> {
    item_at(&resolve_items(app), app.ui.detail_selected).cloned()
}

pub(super) fn item_at(items: &[DetailItem], selected: usize) -> Option<&DetailItem> {
    items.get(selected.min(items.len().saturating_sub(1)))
}

pub fn item_time(item: &DetailItem, app: &AppRef) -> Ts {
    match item {
        DetailItem::Event(idx) => app.model.events[*idx].end,
        DetailItem::ScriptRun { who, id } => script_run(app, *who, id).end,
        DetailItem::Span { end, .. } => *end,
        DetailItem::Prompt { at, .. } => *at,
        DetailItem::Coverage { start, .. } => *start,
    }
}

/// Index of the item whose time is closest to `cursor`, for the initial Detail-mode selection.
/// A coverage item spans its bounds, so the interval containing the cursor comes first.
pub fn closest_to(app: &AppRef, items: &[DetailItem], cursor: Ts) -> usize {
    // At a shared bound the recorded interval wins, as it does for the strip's context.
    let distance = |item: &DetailItem| match item {
        DetailItem::Coverage { start, end, observed_context, .. } => (
            (*start - cursor).max(cursor - *end).max(chrono::TimeDelta::zero()).num_seconds(),
            observed_context.is_none(),
        ),
        _ => ((item_time(item, app) - cursor).num_seconds().abs(), false),
    };
    items.iter().enumerate().min_by_key(|(_, it)| distance(it)).map(|(i, _)| i).unwrap_or(0)
}

fn local(t: Ts) -> chrono::DateTime<chrono::Local> {
    t.with_timezone(&chrono::Local)
}

fn switch_line(app: &AppRef, transition: &CheckoutTransition) -> Option<Line<'static>> {
    let (from, to) = branch_switch(app.model, transition)?;
    let root = app.model.checkout_root(&transition.checkout)?;
    Some(Line::from(vec![
        TSpan::raw("Branch switch  "),
        branch_span(app, root, from),
        TSpan::raw(" → "),
        branch_span(app, root, to).bold(),
    ]))
}

fn coverage_switch(app: &AppRef, transition: Option<usize>) -> Option<Line<'static>> {
    switch_line(app, app.model.context_history.transitions.get(transition?)?)
}

pub(super) fn observed_coverage(
    app: &AppRef,
    id: Option<ContextId>,
    (start, end): (Ts, Ts),
    long: bool,
) -> Option<Vec<TSpan<'static>>> {
    let c = app.model.context_history.contexts.get(&id?)?;
    let HeadState::Symbolic { commit, .. } = &c.head else { return None };
    let root = app.model.checkout_root(&c.checkout)?;
    let mut spans = Vec::with_capacity(if long { 4 } else { 2 });
    if long {
        spans.push(TSpan::raw("observed "));
    }
    spans.push(branch_span(app, root, local_branch(c)?));
    spans.push(TSpan::raw(super::history::head_suffix(commit.as_ref())));
    if long {
        spans.push(TSpan::raw(format!(" · observed {}–{}", super::history::hms(start), super::history::hms(end))));
    }
    Some(spans)
}

pub(super) fn linked_checkout_suffix(app: &AppRef, root: usize) -> Option<String> {
    app.linked_worktrees[root].then(|| format!(" ⎇ linked: {}", super::compare::safe(&app.model.roots[root].label)))
}

enum EventBranch<'a> {
    Local(&'a str),
    Estimated(&'a str),
    Plain(&'static str),
}

fn event_branch_evidence<'a>(app: &AppRef<'a>, i: usize) -> Option<(usize, EventBranch<'a>)> {
    let Scope::Project(root) = app.model.events[i].scope else { return None };
    let label = match app.branches.evidence(app.model, i) {
        BoundsEvidence::Observed(c) if let Some(name) = local_branch(c) => EventBranch::Local(name),
        BoundsEvidence::Unknown if let Some(est) = app.branches.estimate(app.model, i) => {
            EventBranch::Estimated(&est.branch)
        }
        evidence => EventBranch::Plain(unassigned(app.model, evidence).text()),
    };
    Some((root, label))
}

pub(super) fn event_branch_spans(app: &AppRef, i: usize, spans: &mut Vec<TSpan<'static>>) {
    let Some((root, label)) = event_branch_evidence(app, i) else { return };
    let branch = match label {
        EventBranch::Local(name) => branch_span(app, root, name),
        EventBranch::Estimated(name) => {
            spans.push(TSpan::raw("≈ "));
            branch_span(app, root, name)
        }
        EventBranch::Plain(label) => TSpan::raw(label),
    };
    spans.push(branch);
    if let Some(suffix) = linked_checkout_suffix(app, root) {
        spans.push(TSpan::raw(suffix));
    }
}

pub(super) fn event_branch(app: &AppRef, i: usize) -> Cow<'static, str> {
    let Some((root, label)) = event_branch_evidence(app, i) else { return Cow::Borrowed("") };
    let name = match label {
        EventBranch::Local(name) => Cow::Owned(super::compare::safe(name)),
        EventBranch::Estimated(name) => Cow::Owned(format!("≈ {}", super::compare::safe(name))),
        EventBranch::Plain(label) => Cow::Borrowed(label),
    };
    if let Some(suffix) = linked_checkout_suffix(app, root) {
        let mut name = name.into_owned();
        name.push_str(&suffix);
        Cow::Owned(name)
    } else {
        name
    }
}

fn item_line(app: &AppRef, item: &DetailItem, selected: bool, width: usize) -> Line<'static> {
    let selection = if selected { Style::default().fg(HIGHLIGHT_FG) } else { Style::default() };
    if let DetailItem::Coverage { start, end, transition, .. } = item
        && let Some(mut line) = coverage_switch(app, *transition)
    {
        line.spans.insert(0, TSpan::raw(format!("{}  ", super::history::interval(*start, *end))));
        return line.style(selection);
    }
    let line = match item {
        DetailItem::Event(idx) => {
            let e = &app.model.events[*idx];
            let target = display_target(app.model, e);
            if let Some(activity) = &app.ui.linked_activity {
                use antty::compare::ActivityClass;
                let class = activity.events(app.model).iter().find_map(|(id, class)| (*id == *idx).then_some(*class));
                let label = match class {
                    Some(ActivityClass::A) => "A",
                    Some(ActivityClass::B) => "B",
                    Some(ActivityClass::Both) => "A+B",
                    _ => "other",
                };
                Line::from(format!(
                    "[{label}] {} {} {}",
                    local(e.start).format("%H:%M:%S"),
                    event_kind_label(e),
                    super::compare::safe(&target)
                ))
            } else {
                let mut spans = Vec::with_capacity(4);
                spans.push(TSpan::raw(format!("{}  ", local(e.start).format("%H:%M:%S"))));
                event_branch_spans(app, *idx, &mut spans);
                let separator = if spans.len() == 1 { "" } else { "  " };
                spans.push(TSpan::raw(format!(
                    "{separator}{}  {}  {target}",
                    author_label(app.model, e),
                    event_kind_label(e)
                )));
                Line::from(spans)
            }
        }
        DetailItem::ScriptRun { who, id } => {
            let run = script_run(app, *who, id);
            // On the script's own row the path repeats the row; the outcome tells attempts apart.
            let outcome = outcome_short(run.outcome);
            let label = if matches!(app.rows.get(app.ui.selected), Some(Row::Node(_))) {
                outcome.to_owned()
            } else {
                // A caller's list mixes scripts: outcome, then the filename, which survives
                // narrow panes; the full scoped path is on the run's `Script:` line.
                let name = run.target.rel.file_name().map_or_else(
                    || display_scoped(app.model, run.target.scope, &run.target.rel),
                    |name| name.to_string_lossy().into_owned(),
                );
                format!("{outcome}  {}", safe_label(&name))
            };
            let time = local(run.start).format("%H:%M:%S");
            let full = format!("{time}  script run  {label}");
            // A narrow list keeps outcome and filename over the repeated kind label.
            use unicode_width::UnicodeWidthStr;
            Line::from(if full.width() > width { format!("{time}  run  {label}") } else { full })
        }
        DetailItem::Span { who, start, .. } => {
            Line::from(format!("{}  {}  active", local(*start).format("%H:%M:%S"), app.model.participants[who.0].label))
        }
        DetailItem::Prompt { at, .. } => Line::from(format!("{}  you  prompt", local(*at).format("%H:%M:%S"))),
        DetailItem::Coverage { start, end, short, transition, observed_context, .. } => {
            let time =
                if transition.is_some() { super::history::interval(*start, *end) } else { super::history::hms(*start) };
            if let Some(mut spans) = observed_coverage(app, *observed_context, (*start, *end), false) {
                spans.insert(0, TSpan::raw(format!("{time}  ")));
                Line::from(spans)
            } else {
                Line::from(format!("{time}  {short}"))
            }
        }
    };
    line.style(if selected { selection.add_modifier(Modifier::BOLD) } else { selection })
}

/// Color a unified-diff-shaped block of text: `+` green, `-` red, `@@` hunk headers cyan.
fn diff_lines(text: &str) -> Vec<Line<'static>> {
    text.lines()
        .map(|line| {
            let style = if line.starts_with('+') {
                Style::default().fg(Color::Green)
            } else if line.starts_with('-') {
                Style::default().fg(Color::Red)
            } else if line.starts_with("@@") {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default()
            };
            Line::from(vec![TSpan::styled(line.to_string(), style)])
        })
        .collect()
}

pub(super) fn evidence_line(lines: &mut Vec<Line<'static>>, text: &str, width: u16) {
    wrap_evidence(lines, Line::from(text.to_owned()), width);
}

fn wrap_evidence(lines: &mut Vec<Line<'static>>, line: Line<'static>, width: u16) {
    let width = usize::from(width.max(1));
    if line.width() <= width {
        lines.push(line);
        return;
    }
    let mut row = Line::default().style(line.style);
    let mut used = 0;
    for span in line.spans {
        let mut start = 0;
        for (i, c) in span.content.char_indices() {
            let cols = c.width().unwrap_or(0);
            if used + cols > width && used != 0 {
                if i > start {
                    row.push_span(TSpan::styled(span.content[start..i].to_owned(), span.style));
                }
                lines.push(std::mem::replace(&mut row, Line::default().style(line.style)));
                start = i;
                used = 0;
            }
            used += cols;
        }
        if start == 0 {
            row.push_span(span);
        } else {
            row.push_span(TSpan::styled(span.content[start..].to_owned(), span.style));
        }
    }
    lines.push(row);
}

fn reason(content: &ContentState) -> Option<&'static str> {
    match content {
        ContentState::Unavailable(state) => Some(match state {
            ContentUnavailable::Binary => "binary",
            ContentUnavailable::TooLarge => "over 1 MiB",
            ContentUnavailable::Unreadable => "unreadable",
            ContentUnavailable::Unstable => "changed during capture",
            ContentUnavailable::NotRegular => "not a regular file",
            ContentUnavailable::NotCaptured => "not captured",
        }),
        _ => None,
    }
}

fn content_change(lines: &mut Vec<Line<'static>>, model: &Model, e: &FileEvent) {
    let before = model.event_before(e);
    match (before.and_then(ContentState::patch_text), e.after_text()) {
        (Some(old), Some(new)) => {
            let patch = antty::snapshot::unified(old, new);
            if patch.is_empty() {
                lines.push(Line::from("No text change between recorded sides"));
            } else {
                lines.extend(diff_lines(&patch));
            }
        }
        (old, new) => {
            if old.is_none() {
                lines.push(Line::from("Baseline unavailable in this context"));
                if let Some(reason) = before.and_then(reason) {
                    lines.push(Line::from(format!("Baseline: {reason}")));
                }
            }
            if let Some(new) = new {
                if !new.is_empty() {
                    lines.push(Line::from("Full recorded text:"));
                    lines.extend(new.lines().map(|line| Line::from(line.to_owned())));
                }
            } else if let Some(reason) = e.content.as_ref().and_then(|facts| reason(&facts.after)) {
                lines.push(Line::from(format!("Result: {reason}")));
            }
        }
    }
}

fn safe_label(text: &str) -> String {
    let mut safe = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            safe.extend(ch.escape_default());
        } else {
            safe.push(ch);
        }
    }
    safe
}

fn strong_line(lines: &mut Vec<Line<'static>>, text: &str, width: u16) {
    let mut wrapped = Vec::new();
    evidence_line(&mut wrapped, text, width);
    lines.extend(wrapped.into_iter().map(Stylize::bold));
}

/// Bold, wrapped at word boundaries so times and labels stay whole.
fn strong_words(lines: &mut Vec<Line<'static>>, text: &str, width: u16) {
    for row in antty::tui::wrap_words(text, usize::from(width.max(1))) {
        lines.push(Line::from(row).bold());
    }
}

/// Truncate a list row to `width` cells, marking the cut with an ellipsis.
fn fit_line(line: Line<'static>, width: usize) -> Line<'static> {
    if line.width() <= width || width == 0 {
        return line;
    }
    let mut out = Line::default().style(line.style);
    let mut used = 0;
    for span in line.spans {
        let mut text = String::new();
        for c in span.content.chars() {
            let cols = c.width().unwrap_or(0);
            if used + cols + 1 > width {
                out.push_span(TSpan::styled(text, span.style));
                out.push_span(TSpan::styled("…", span.style));
                return out;
            }
            used += cols;
            text.push(c);
        }
        out.push_span(TSpan::styled(text, span.style));
    }
    out
}

fn context_lines(app: &AppRef, i: usize, lines: &mut Vec<Line<'static>>, foot: &mut Vec<Line<'static>>, width: u16) {
    let e = &app.model.events[i];
    let evidence = app.branches.evidence(app.model, i);
    let context = match e.context {
        EventContext::Observed(id) => app.model.context_history.contexts.get(&id),
        _ => None,
    };
    let root = match e.scope {
        Scope::Project(root) => app.model.roots.get(root),
        _ => context.and_then(|c| app.model.checkout_root(&c.checkout)).and_then(|i| app.model.roots.get(i)),
    };
    if let Some(root) = root {
        evidence_line(lines, &format!("Checkout: {}", safe_label(&root.label)), width);
        evidence_line(foot, &format!("Checkout path: {}", safe_label(&root.path.to_string_lossy())), width);
    }
    if let Some(c) = context {
        let head = match &c.head {
            HeadState::Symbolic { full_ref, commit } => {
                let linked = app.ui.linked_activity.is_some();
                if let Some((root, name)) = app.model.checkout_root(&c.checkout).zip(local_branch(c)) {
                    let prefix = if linked { "Observed ref: refs/heads/" } else { "Observed ref: " };
                    wrap_evidence(lines, Line::from(vec![TSpan::raw(prefix), branch_span(app, root, name)]), width);
                } else {
                    let label = if linked { safe_label(full_ref) } else { super::history::display_ref(full_ref) };
                    evidence_line(lines, &format!("Observed ref: {label}"), width);
                }
                if commit.is_none() {
                    lines.push(Line::from("HEAD: unborn"));
                }
                commit.as_ref()
            }
            HeadState::Detached(oid) => {
                lines.push(Line::from("Observed detached HEAD"));
                Some(oid)
            }
            HeadState::NonGit => {
                lines.push(Line::from("Observed non-Git checkout"));
                None
            }
        };
        if let Some(oid) = head {
            evidence_line(lines, &format!("HEAD: {}", oid.as_str()), width);
        }
        evidence_line(foot, &format!("Context: {} / #{}", c.id.observer, c.id.sequence), width);
    } else if e.context == EventContext::Uncertain {
        if let BoundsEvidence::Switch(t) = evidence
            && let Some(line) = switch_line(app, t)
        {
            wrap_evidence(lines, line, width);
        }
        strong_line(lines, "Context uncertain: checkout state changed or was unobserved during this operation", width);
    } else if root.is_some() || e.observation.is_some() {
        strong_line(lines, "Context unknown: no recorded context for this operation", width);
        if let Scope::Project(r) = e.scope
            && let Some(est) = app.branches.estimate(app.model, i)
        {
            wrap_evidence(
                lines,
                Line::from(vec![TSpan::raw("Reflog estimate: ≈ "), branch_span(app, r, &est.branch)]),
                width,
            );
        }
        if e.time_evidence == TimeEvidence::Fallback {
            lines.push(Line::from("Operation time not fully recorded"));
        }
    }
    if let Some(o) = &e.observation {
        let label = match o.attribution {
            AttributionEvidence::WindowMatched => "Attributed to recorded tool window",
            AttributionEvidence::Unattributed => "Author not established",
            AttributionEvidence::TransitionUncertain => "Git transition / edit uncertain",
            AttributionEvidence::PossibleDuplicate => "Possible duplicate; author uncertain",
            AttributionEvidence::AuthorUnavailable => "Original author unavailable",
        };
        evidence_line(lines, label, width);
        let callback = local(o.received_at).format("%H:%M:%S%.3f").to_string();
        let capture = if let Some(at) = o.captured_at {
            let captured = local(at).format("%H:%M:%S%.3f").to_string();
            if captured == callback {
                format!("Captured: {captured}")
            } else {
                format!("Captured: {captured} · callback {callback}")
            }
        } else {
            format!("Content not captured · callback {callback}")
        };
        evidence_line(lines, &capture, width);
        evidence_line(foot, &format!("Observation: {} / #{}", o.observer, o.seq), width);
    }
    if let Some(file) = &e.unavailable_author {
        evidence_line(foot, &format!("Original log: {}", safe_label(&file.to_string_lossy())), width);
    }
}

fn link_visible(app: &AppRef, i: usize) -> bool {
    app.projection.visible(app.model, i) && withheld(app, &app.model.events[i]).is_none()
}

fn change_lines(app: &AppRef, effects: &[usize], lines: &mut Vec<Line<'static>>, width: u16) {
    let visible: Vec<usize> = effects.iter().copied().filter(|&i| link_visible(app, i)).collect();
    if visible.is_empty() {
        let label = if effects.is_empty() {
            "No captured effects; effects unknown"
        } else {
            "No attributed changes visible in this view"
        };
        evidence_line(lines, label, width);
        return;
    }
    let lead = if visible.len() == effects.len() {
        "Changes attributed to this call:"
    } else {
        "Visible changes attributed to this call:"
    };
    evidence_line(lines, lead, width);
    for i in visible {
        evidence_line(lines, &format!("  {}", safe_label(&display_target(app.model, &app.model.events[i]))), width);
    }
}

fn outcome_label(outcome: RunOutcome) -> &'static str {
    match outcome {
        RunOutcome::Completed => "Outcome: tool reported completion",
        RunOutcome::Failed => "Outcome: tool reported failure",
        RunOutcome::Unknown => "Outcome: unknown",
    }
}

fn outcome_short(outcome: RunOutcome) -> &'static str {
    match outcome {
        RunOutcome::Completed => "completed",
        RunOutcome::Failed => "failed",
        RunOutcome::Unknown => "outcome unknown",
    }
}

fn run_lines(app: &AppRef, who: ParticipantId, id: &str, width: u16) -> Vec<Line<'static>> {
    let index = app.script_run_index();
    let run = script_run(app, who, id);
    let mut lines = Vec::new();
    let revision = match index.revision_for(who, id) {
        Revision::Event(i) if link_visible(app, i) => {
            let e = &app.model.events[i];
            strong_words(
                &mut lines,
                &format!(
                    "Last recorded revision: {} {} · {}",
                    local(e.start).format("%Y-%m-%d"),
                    super::history::interval(e.start, e.end),
                    safe_label(author_label(app.model, e)),
                ),
                width,
            );
            e.content.as_ref().and_then(|facts| match &facts.after {
                ContentState::Text(text) => Some(text.as_ref()),
                _ => None,
            })
        }
        Revision::Event(_) => {
            strong_words(&mut lines, "Recorded revision outside this view", width);
            None
        }
        Revision::Unknown(reason) => {
            strong_words(&mut lines, &format!("Revision unknown: {reason}"), width);
            None
        }
    };
    // The answer first: revision, outcome and effects stay above long paths and commands.
    evidence_line(&mut lines, outcome_label(run.outcome), width);
    change_lines(app, index.effects(who, id), &mut lines, width);
    // The date makes each attempt citeable on its own, even in full text without the list.
    let timing = if run.time_evidence == TimeEvidence::Recorded { "" } else { " (fallback time)" };
    evidence_line(
        &mut lines,
        &format!(
            "Run: {} {}{timing}",
            local(run.start).format("%Y-%m-%d"),
            super::history::interval(run.start, run.end)
        ),
        width,
    );
    let target = safe_label(&display_scoped(app.model, run.target.scope, &run.target.rel));
    evidence_line(&mut lines, &format!("Script: {target}"), width);
    let caller = safe_label(&app.model.participants[who.0].label);
    evidence_line(&mut lines, &format!("Caller: {caller}"), width);
    if let Some(call) = app.model.call(who, id) {
        evidence_line(&mut lines, &format!("Command: {}", safe_label(&call.input)), width);
    }
    if let Some(text) = revision {
        lines.push(Line::default());
        strong_words(&mut lines, "Recorded file text (not verified as executed):", width);
        if text.is_empty() {
            lines.push(Line::from("(empty file)"));
        } else {
            for line in text.split_terminator('\n') {
                evidence_line(&mut lines, &safe_label(line), width);
            }
        }
    }
    lines
}

fn event_run_lines(app: &AppRef, i: usize, lines: &mut Vec<Line<'static>>, width: u16) {
    if app.ui.linked_activity.is_some() || !link_visible(app, i) {
        return;
    }
    let event = &app.model.events[i];
    let source_cell = matches!(&event.source, TouchSource::Tool(tool) if matches!(tool.as_str(), "inline" | "eval"));
    if !source_cell && app.model.script_runs.is_empty() {
        return;
    }
    let index = app.script_run_index();
    if source_cell {
        change_lines(app, index.cell_effects(i), lines, width);
    }
    if app.model.action_filter.is_some() {
        // Say links exist without naming hidden runs, so the filtered view isn't read as "none".
        let hidden = [index.revisions_using(i), index.runs_affecting(i)]
            .into_iter()
            .flatten()
            .any(|key| app.model.script_runs.get(key).is_some_and(|run| run_admitted(app, ParticipantId(key.0), run)));
        if hidden {
            evidence_line(lines, "Script-run links hidden by action filter", width);
        }
        return;
    }
    for (keys, revision) in [(index.revisions_using(i), true), (index.runs_affecting(i), false)] {
        for key in keys {
            let who = ParticipantId(key.0);
            let run = &app.model.script_runs[key];
            if !run_admitted(app, who, run) {
                continue;
            }
            let lead = if revision { "Last recorded revision for script run" } else { "Attributed to script call" };
            let target = safe_label(&display_scoped(app.model, run.target.scope, &run.target.rel));
            let caller = safe_label(&app.model.participants[who.0].label);
            let at = local(run.start).format("%Y-%m-%d %H:%M:%S");
            evidence_line(lines, &format!("{lead}: {target} · {caller} · {at}"), width);
            if revision {
                if let Some(call) = app.model.calls.get(key) {
                    evidence_line(lines, &format!("  Command: {}", safe_label(&call.input)), width);
                }
                evidence_line(lines, outcome_label(run.outcome), width);
            }
        }
    }
}

pub fn detail_lines(app: &AppRef, item: &DetailItem, width: u16) -> Vec<Line<'static>> {
    match item {
        DetailItem::Event(idx) => {
            let e = &app.model.events[*idx];
            let start = local(e.start);
            let start_hms = start.format("%H:%M:%S").to_string();
            let end_hms = local(e.end).format("%H:%M:%S").to_string();
            let completion = if start_hms == end_hms { String::new() } else { format!(" → {end_hms}") };
            let mut headline = Vec::with_capacity(4);
            if app.ui.linked_activity.is_none() {
                event_branch_spans(app, *idx, &mut headline);
            }
            let at = format!("{}{completion}", start.format("%Y-%m-%d %H:%M:%S"));
            let author = author_label(app.model, e);
            let action = event_kind_label(e);
            let event = format!("{author}  {action}  {}", display_target(app.model, e));
            use unicode_width::UnicodeWidthStr;
            let branch_width: usize = headline.iter().map(TSpan::width).sum();
            let headline_width = at.width() + branch_width + author.width() + action.width() + 6;
            let has_branch = !headline.is_empty();
            headline.insert(0, TSpan::raw(format!("{at}  ")));
            let mut lines = Vec::new();
            if has_branch && headline_width > usize::from(width) {
                wrap_evidence(&mut lines, Line::from(headline), width);
                lines.push(Line::from(event));
            } else {
                let separator = if has_branch { "  " } else { "" };
                headline.push(TSpan::raw(format!("{separator}{event}")));
                lines.push(Line::from(headline));
            }
            // Links to script runs lead: a reverse audit starts here, before checkout metadata.
            event_run_lines(app, *idx, &mut lines, width);
            let mut evidence_tail = Vec::new();
            context_lines(app, *idx, &mut lines, &mut evidence_tail, width);
            let call = e
                .tool_call_id
                .as_deref()
                .and_then(|id| app.model.call(e.who, id))
                .filter(|_| !matches!(e.source, TouchSource::Window(_)) || withheld(app, e).is_none());
            let title = match (&e.source, call) {
                (TouchSource::Window(tool), Some(_)) => Some(format!("during {tool} call:")),
                (TouchSource::Inferred, Some(call)) => Some(format!("inferred from {} command:", call.tool)),
                (TouchSource::Tool(t), Some(call)) if t == "shell" => {
                    Some(format!("parsed from {} command:", call.tool))
                }
                (_, Some(_)) if e.scope == Scope::Mcp => Some("arguments:".into()),
                _ => None,
            };
            let mut printed_call = false;
            if let (Some(title), Some(call)) = (title, call) {
                lines.push(Line::from(title));
                for line in call.input.lines() {
                    evidence_line(&mut lines, &format!("  {}", safe_label(line)), width);
                }
                lines.push(Line::default());
                printed_call = true;
            } else if let TouchSource::Window(tool) = &e.source
                && withheld(app, e).is_none()
            {
                lines.push(Line::from(format!("during {tool} call (command unknown)")));
                printed_call = true;
            }
            match &e.detail {
                EventDetail::Diff(d) => lines.extend(diff_lines(d)),
                EventDetail::Written { content } => {
                    let label = match &e.source {
                        TouchSource::Tool(t) if t == "eval" => "eval cell",
                        TouchSource::Tool(t) if t == "inline" => "inline script",
                        _ => "wrote",
                    };
                    lines.push(Line::from(format!("{label} {} bytes", content.len())));
                    content_change(&mut lines, app.model, e);
                }
                EventDetail::Fs { change, diff } => {
                    lines.push(Line::from(format!("fs {change:?}").to_lowercase()));
                    match (diff, withheld(app, e)) {
                        (_, Some(at)) => evidence_line(
                            &mut lines,
                            &format!("Content captured after {}: not shown in history", super::history::hms(at)),
                            width,
                        ),
                        (Some(d), None) => lines.extend(diff_lines(d)),
                        (None, None) => content_change(&mut lines, app.model, e),
                    }
                }
                EventDetail::Moved { to } => {
                    lines.push(Line::from(format!("moved to {}", display_scoped(app.model, to.scope, &to.rel))));
                }
                EventDetail::Removed => {
                    lines.push(Line::from("removed"));
                    content_change(&mut lines, app.model, e);
                }
                EventDetail::Search { sources } => {
                    lines.push(Line::from(format!("{} sources", sources.len())));
                    for (title, url) in sources {
                        if title.is_empty() {
                            lines.push(Line::from(url.clone()));
                        } else {
                            lines.push(Line::from(format!("{title} — {url}")));
                        }
                    }
                }
                EventDetail::None if !printed_call => lines.push(Line::from("(no additional detail)")),
                EventDetail::None => {}
            }
            if !evidence_tail.is_empty() {
                lines.push(Line::default());
                lines.extend(evidence_tail);
            }
            lines
        }
        DetailItem::ScriptRun { who, id } => run_lines(app, *who, id, width),
        DetailItem::Span { who, start, end } => vec![Line::from(format!(
            "{} active {} – {}",
            app.model.participants[who.0].label,
            local(*start).format("%H:%M:%S"),
            local(*end).format("%H:%M:%S")
        ))],
        DetailItem::Prompt { at, .. } => {
            vec![Line::from(format!("prompt sent at {}", local(*at).format("%Y-%m-%d %H:%M:%S")))]
        }
        DetailItem::Coverage { start, end, long, transition, observed_context, .. } => {
            let wrap = |text: &str| antty::tui::wrap_words(text, usize::from(width.max(1))).into_iter().map(Line::from);
            let mut lines = Vec::new();
            if let Some(line) = coverage_switch(app, *transition) {
                wrap_evidence(&mut lines, line, width);
            }
            if let Some(spans) = observed_coverage(app, *observed_context, (*start, *end), true) {
                wrap_evidence(&mut lines, Line::from(spans), width);
            } else {
                lines.extend(wrap(long));
            }
            lines.push(Line::from(format!(
                "{} – {}",
                local(*start).format("%Y-%m-%d %H:%M:%S"),
                local(*end).format("%H:%M:%S")
            )));
            lines.extend(wrap("Checkout evidence, not an edit; bounds, not exact times."));
            lines
        }
    }
}

pub(crate) fn text_area(area: Rect) -> Rect {
    columns(Block::default().borders(Borders::ALL).inner(area))[1]
}

/// List and text columns with a one-column gap so neither runs into the other.
fn columns(inner: Rect) -> [Rect; 2] {
    let [list, _, text] =
        Layout::horizontal([Constraint::Percentage(45), Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    [list, text]
}

/// The historical instant, when `e`'s result bytes were captured after it and stay hidden.
pub(crate) fn withheld(app: &AppRef, e: &FileEvent) -> Option<Ts> {
    app.spec.history.as_ref().map(|h| h.at).filter(|&at| e.captured_after(at))
}

/// Offer `D` only where the selected change has a patch to send.
pub(crate) fn delta_hint(app: &AppRef, item: Option<&DetailItem>) -> &'static str {
    match item {
        Some(DetailItem::Event(idx))
            if withheld(app, &app.model.events[*idx]).is_none()
                && crate::delta::patch_available(app.model, &app.model.events[*idx]) =>
        {
            " · D delta"
        }
        _ => "",
    }
}

pub(crate) fn edit_hint(app: &AppRef, item: Option<&DetailItem>) -> String {
    if !matches!(item, Some(DetailItem::Event(_))) {
        return String::new();
    }
    if let Some(h) = &app.spec.history {
        format!(" · e read-only @ {}", super::history::hms(h.at))
    } else if app.ui.linked_activity.is_some() {
        " · e read-only".into()
    } else {
        " · e edit".into()
    }
}

pub(super) fn render(f: &mut Frame, area: Rect, app: &AppRef, items: &[DetailItem], item: Option<&DetailItem>) {
    let linked = app.ui.linked_activity.is_some();
    let heading = super::compare::linked_heading(app);
    let footer = if items.is_empty() {
        " q back · ; Git actions ".to_string()
    } else {
        let full = match item {
            Some(DetailItem::Coverage { .. } | DetailItem::ScriptRun { .. }) => "full text",
            _ => "full diff",
        };
        let edit = edit_hint(app, item);
        let delta = delta_hint(app, item);
        format!(" q back · ; Git actions · Enter {full} · Ctrl-d/u scroll{edit}{delta} ")
    };
    let title = match &heading {
        Some((title, _)) => title.clone(),
        None if linked => " Recorded activity ".into(),
        None if runs_hidden_by_filter(app) => {
            "Detail · script runs hidden by action filter · q, F, a, Enter shows them".into()
        }
        // A general rule, so nothing hints that a particular later run exists.
        None if app.spec.history.is_some() && !app.model.script_runs.is_empty() => {
            "Detail · script runs appear after their calls finish".into()
        }
        None => "Detail".into(),
    };
    let mut block = Block::default().borders(Borders::ALL).title(title).title_bottom(footer);
    let mut inner = block.inner(area);
    // Linked activity keeps the pinned endpoints in view so [A]/[B] read without going back.
    let legend = heading.filter(|_| inner.height > 1).map(|(_, legend)| {
        let [legend_area, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
        inner = rest;
        (legend, legend_area)
    });
    let draw_legend = |f: &mut Frame| {
        if let Some((legend, legend_area)) = &legend {
            f.render_widget(Paragraph::new(legend.as_str()), *legend_area);
        }
    };
    if inner.width == 0 || inner.height == 0 || items.is_empty() {
        f.render_widget(block, area);
        draw_legend(f);
        if !inner.is_empty() {
            let message = if linked {
                "No recorded activity in this scope"
            } else if app.spec.activity != antty::projection::ActivityScope::All {
                "No recorded items for this row in this scope · :scope all resets"
            } else {
                "(no events for this row)"
            };
            f.render_widget(Paragraph::new(message), inner);
        }
        return;
    }
    let cols = columns(inner);
    let text = item.map(|item| detail_lines(app, item, cols[1].width));
    // The evidence block can push the change below a short pane; say so instead of clipping silently.
    if text.as_ref().is_some_and(|text| text.len() > usize::from(app.ui.detail_scroll) + usize::from(cols[1].height)) {
        block = block.title_bottom(Line::from(" ↓ more ").right_aligned());
    }
    f.render_widget(block, area);
    draw_legend(f);

    let selected = app.ui.detail_selected.min(items.len() - 1);
    let width = usize::from(cols[0].width);
    let list_items: Vec<ListItem> = items
        .iter()
        .enumerate()
        .map(|(i, it)| ListItem::new(fit_line(item_line(app, it, i == selected, width), width)))
        .collect();
    let mut state = ListState::default();
    state.select(Some(selected));
    let list = List::new(list_items).highlight_style(Style::default().bg(SELECTED_BG));
    f.render_stateful_widget(list, cols[0], &mut state);

    if let Some(text) = text {
        f.render_widget(Paragraph::new(text).scroll((app.ui.detail_scroll, 0)), cols[1]);
    }
}
