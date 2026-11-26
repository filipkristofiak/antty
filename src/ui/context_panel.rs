use std::path::Path;
use std::os::unix::ffi::OsStrExt;

use antty::context::{CheckoutContext, CheckoutTransition, CoverageGap, EventContext, HeadState, TimeEvidence, TransitionReason};
use antty::git::ContentRef;
use antty::history::{BaseCoverage, OverlayCoverage};
use antty::model::{FileEvent, Model, Scope, Ts};
use antty::tree::{NodeKey, Row};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use super::compare::{clip, path_name, safe};
use super::history::{hms, stamp};
use super::{AppRef, DetailItem, Mode};

#[derive(Default)]
pub(super) struct Cache {
    recent: Option<Recent>,
    evidence: Option<((u64, usize, Option<Ts>), EventEvidence)>,
}

#[derive(Default)]
struct EventEvidence {
    header: Option<Line<'static>>,
    rows: Vec<String>,
}

struct Recent {
    key: (u64, usize),
    root: Option<usize>,
    multiple: bool,
    count: usize,
    indices: Vec<(Ts, usize)>,
}

fn file<'a>(app: &AppRef<'a>) -> Option<(usize, &'a Path)> {
    let Row::Node(i) = *app.rows.get(app.ui.selected)? else { return None };
    let node = &app.tree.nodes[i];
    match &node.key {
        NodeKey::File { rel, .. } if !node.is_dir => Some((i, rel)),
        _ => None,
    }
}

fn checkout(model: &Model, root: usize) -> String {
    model.roots.get(root).map_or_else(|| "Checkout unavailable".into(), |r| safe(&r.label))
}

fn head(model: &Model, id: Option<antty::context::ContextId>) -> String {
    match id.and_then(|id| model.context_history.contexts.get(&id)).map(|c| &c.head) {
        Some(HeadState::Symbolic { full_ref, .. }) => safe(full_ref.strip_prefix("refs/heads/").unwrap_or(full_ref)),
        Some(HeadState::Detached(oid)) => format!("detached {}", &oid.as_str()[..7]),
        Some(HeadState::NonGit) => "non-Git".into(),
        None => "unknown ref".into(),
    }
}

pub(super) fn path_lines(lines: &mut Vec<String>, path: &Path, width: usize) {
    let first = lines.len();
    let mut row = String::new();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        let part = path_name(Path::new(component.as_os_str()));
        let suffix = if components.peek().is_some() && part != "/" { "/" } else { "" };
        if row.width() + part.width() + suffix.len() > width && !row.is_empty() {
            lines.push(std::mem::take(&mut row));
        }
        let limit = width.saturating_sub(suffix.len());
        if part.width() > limit && limit > 0 {
            row.push_str(clip(&part, limit - 1));
            row.push('…');
        } else {
            row.push_str(&part);
        }
        row.push_str(suffix);
    }
    if !row.is_empty() { lines.push(row); }
    // Keep room for the evidence below even when a path is deeply nested.
    if lines.len() > first + 2 {
        let tail = path.file_name().map_or_else(String::new, |name| path_name(Path::new(name)));
        lines.truncate(first + 1);
        let limit = width.saturating_sub(2);
        if tail.width() > limit {
            lines.push(format!("…/{}…", clip(&tail, limit.saturating_sub(1))));
        } else {
            lines.push(format!("…/{tail}"));
        }
    }
}

fn clock(at: Ts, day: Ts) -> String {
    let at_local = at.with_timezone(&chrono::Local);
    let day_local = day.with_timezone(&chrono::Local);
    if at_local.date_naive() == day_local.date_naive() && at_local.offset() == day_local.offset() {
        hms(at)
    } else {
        stamp(at)
    }
}

fn live(app: &AppRef, width: usize) -> Vec<String> {
    let mut cache = app.ui.context_cache.borrow_mut();
    let Some((node, path)) = file(app) else {
        cache.recent = None;
        return vec!["Select a file for context".into()];
    };
    let key = (app.model.revision, node);
    let recent = cache.recent.get_or_insert_with(|| recent(app, key));
    if recent.key != key { *recent = self::recent(app, key); }
    let mut lines = Vec::new();
    if recent.multiple {
        lines.push("Multiple checkouts".into());
    } else if let Some(root) = recent.root {
        lines.push(checkout(app.model, root));
    }
    path_lines(&mut lines, path, width);
    let Some(&(latest, _)) = recent.indices.last() else {
        lines.push("No recorded activity in this scope".into());
        return lines;
    };
    lines.push("Recent observations".into());
    lines.push(stamp(latest));
    let earlier = recent.count - recent.indices.len();
    if earlier > 0 { lines.push(format!("{earlier} earlier observations")); }
    for &(at, i) in &recent.indices {
        let e = &app.model.events[i];
        let mark = match e.context { EventContext::Observed(_) => '━', EventContext::Uncertain => '░', EventContext::Unknown => '·' };
        lines.push(format!("{mark} {} {}", clock(at, latest), safe(&super::detail::event_kind_label(e))));
        if recent.multiple && let Scope::Project(root) = e.scope {
            lines.push(format!("  {}", checkout(app.model, root)));
        }
    }
    lines.push("Enter  inspect events".into());
    lines
}

fn recent(app: &AppRef, key: (u64, usize)) -> Recent {
    let mut recent = Recent { key, root: None, multiple: false, count: 0, indices: Vec::with_capacity(5) };
    for &i in &app.tree.nodes[key.1].events {
        if !app.projection.visible(app.model, i) { continue; }
        let e = &app.model.events[i];
        if let Scope::Project(root) = e.scope {
            recent.multiple |= *recent.root.get_or_insert(root) != root;
        }
        recent.count += 1;
        let item = (e.end, i);
        let pos = recent.indices.partition_point(|&old| old < item);
        if recent.indices.len() < 5 {
            recent.indices.insert(pos, item);
        } else if pos > 0 {
            recent.indices[..pos].rotate_left(1);
            recent.indices[pos - 1] = item;
        }
    }
    recent
}

pub(super) enum BoundsEvidence<'a> {
    Observed(&'a CheckoutContext),
    Gap(&'a CoverageGap),
    Switch(&'a CheckoutTransition),
    Ambiguous,
    Unknown,
}

pub(super) fn recorded_event(e: &FileEvent) -> Option<(usize, EventContext, (Ts, Ts))> {
    let (Scope::Project(root), TimeEvidence::Recorded) = (e.scope, e.time_evidence) else { return None };
    let range = e.observation.as_ref().map_or((e.start, e.end), |o| (o.received_at, o.received_at));
    Some((root, e.context, range))
}

pub(super) fn classify_bounds(model: &Model, root: usize, context: EventContext, range: (Ts, Ts)) -> BoundsEvidence<'_> {
    let (start, end) = range;
    let journal = &model.context_history;
    let here = |checkout: &_| model.checkout_root(checkout) == Some(root);
    let overlaps = |first, last: Option<Ts>| end > first && last.is_none_or(|last| first < last && start < last);
    if let EventContext::Observed(id) = context
        && let Some(c) = journal.contexts.get(&id).filter(|c| here(&c.checkout))
    {
        return BoundsEvidence::Observed(c);
    }
    if let Some(gap) = journal.gaps.iter().find(|g| here(&g.checkout) && overlaps(g.start, g.end)) {
        return BoundsEvidence::Gap(gap);
    }
    if context == EventContext::Uncertain {
        let mut matching = journal.transitions.iter().filter(|t| here(&t.checkout) && overlaps(t.earliest, Some(t.latest)));
        if let Some(t) = matching.next()
            && matching.next().is_none()
            && t.reason == TransitionReason::HeadChanged
            && [t.from, t.to].into_iter().all(|id| id.and_then(|id| journal.contexts.get(&id)).is_some_and(|c| here(&c.checkout)))
        {
            return BoundsEvidence::Switch(t);
        }
        return BoundsEvidence::Ambiguous;
    }
    BoundsEvidence::Unknown
}

fn local_branch(context: &CheckoutContext) -> Option<&str> {
    let HeadState::Symbolic { full_ref, .. } = &context.head else { return None };
    full_ref.strip_prefix("refs/heads/").filter(|name| !name.is_empty())
}

pub(super) fn branch_switch<'a>(model: &'a Model, t: &CheckoutTransition) -> Option<(&'a str, &'a str)> {
    if t.reason != TransitionReason::HeadChanged { return None; }
    let root = model.checkout_root(&t.checkout)?;
    let endpoint = |id| {
        let context = model.context_history.contexts.get(&id)?;
        (model.checkout_root(&context.checkout) == Some(root)).then_some(context)
    };
    let from = local_branch(endpoint(t.from?)?)?;
    let to = local_branch(endpoint(t.to?)?)?;
    (from != to).then_some((from, to))
}

fn branch_name(name: &str, bold: bool) -> Span<'static> {
    let green = Style::default().fg(Color::Green);
    Span::styled(safe(name), if bold { green.add_modifier(Modifier::BOLD) } else { green })
}

pub(super) fn switch_line((from, to): (&str, &str)) -> Line<'static> {
    Line::from(vec![
        Span::raw("Branch switch  "),
        branch_name(from, false),
        Span::raw(" → "),
        branch_name(to, true),
    ])
}

fn bounds(model: &Model, root: usize, context: EventContext, range: (Ts, Ts), marker: &str) -> Vec<String> {
    bounds_lines(model, classify_bounds(model, root, context, range), range, marker, true)
}

fn bounds_lines(model: &Model, evidence: BoundsEvidence<'_>, (start, end): (Ts, Ts), marker: &str, heading: bool) -> Vec<String> {
    let mark = format!("● {} {marker}", hms(end));
    match evidence {
        BoundsEvidence::Observed(c) => {
            let mut lines = Vec::new();
            if heading { lines.push(format!("━ Observed {}", head(model, Some(c.id)))); }
            lines.push(format!("{} first seen", clock(c.first_observed, end)));
            if start != end { lines.push(format!("{} operation began", clock(start, end))); }
            lines.extend([mark, format!("{} last seen", clock(c.last_observed, end))]);
            lines
        }
        BoundsEvidence::Gap(gap) => vec!["░ Coverage gap".into(), mark, format!("{} gap began", clock(gap.start, end)), safe(&gap.reason)],
        BoundsEvidence::Switch(t) => {
            let mut rows = [
                (t.earliest, format!("{} last seen", head(model, t.from)), ' '),
                (end, marker.to_owned(), '●'),
                (t.latest, format!("{} first seen", head(model, t.to)), ' '),
            ];
            rows.sort_by_key(|(at, _, _)| *at);
            let mut lines = Vec::new();
            if heading { lines.push("░ Uncertain switch interval".into()); }
            lines.extend(rows.into_iter().map(|(at, label, glyph)| format!("{glyph} {} {label}", clock(at, end))));
            lines
        }
        BoundsEvidence::Ambiguous => vec!["░ Ambiguous checkout context".into(), mark],
        BoundsEvidence::Unknown => vec!["Unknown checkout context".into(), mark],
    }
}

fn event_evidence(app: &AppRef, i: usize) -> EventEvidence {
    let e = &app.model.events[i];
    let at = app.spec.history.as_ref().map(|h| h.at);
    let callback = e.observation.as_ref().map_or(e.end, |o| o.received_at);
    let mut result = EventEvidence::default();
    let lines = &mut result.rows;
    lines.push(stamp(callback));
    let marker = if e.observation.is_some() { "change reported" } else { "operation" };
    if let Some((root, context, range)) = recorded_event(e) {
        let evidence = classify_bounds(app.model, root, context, range);
        let mut keep_heading = true;
        if let BoundsEvidence::Observed(c) = evidence
            && let Some(name) = local_branch(c)
        {
            result.header = Some(Line::from(vec![Span::raw("━ Branch at event: "), branch_name(name, true)]));
            keep_heading = false;
        } else if context == EventContext::Uncertain {
            result.header = Some(Line::from("░ Branch uncertain"));
            keep_heading = !matches!(evidence, BoundsEvidence::Switch(_));
        }
        lines.extend(bounds_lines(app.model, evidence, range, marker, keep_heading));
    } else if e.time_evidence == TimeEvidence::Fallback {
        lines.push(format!("● {} fallback timestamp", hms(callback)));
    } else {
        lines.push(format!("● {} {marker}", hms(callback)));
    }
    if let Some(o) = &e.observation {
        match o.captured_at {
            Some(captured) if at.is_some_and(|at| captured > at) => lines.push("Capture after historical instant".into()),
            Some(captured) => lines.push(format!("{} file contents read", clock(captured, callback))),
            None => lines.push("Capture time unavailable".into()),
        }
        if e.content.as_ref().and_then(|c| c.before.as_ref()).and_then(|c| c.patch_text()).is_none() {
            lines.push("No reliable baseline".into());
        }
    }
    result
}

fn detail(app: &AppRef, item: Option<&DetailItem>, width: usize) -> Vec<Line<'static>> {
    match item {
        Some(DetailItem::Event(i)) => {
            let e = &app.model.events[*i];
            let mut lines = Vec::new();
            if let Scope::Project(root) = e.scope { lines.push(checkout(app.model, root)); }
            path_lines(&mut lines, &e.rel, width);
            let key = (app.model.revision, *i, app.spec.history.as_ref().map(|h| h.at));
            let mut cache = app.ui.context_cache.borrow_mut();
            if !cache.evidence.as_ref().is_some_and(|(old, _)| *old == key) {
                cache.evidence = Some((key, event_evidence(app, *i)));
            }
            let evidence = &cache.evidence.as_ref().unwrap().1;
            evidence.header.iter().cloned()
                .chain(lines.into_iter().map(Line::from))
                .chain(evidence.rows.iter().cloned().map(Line::from))
                .collect()
        }
        Some(DetailItem::Coverage { start, end, observed, long, .. }) => vec![
            Line::from(if *observed { "━ Observed coverage" } else { "░ Uncertain coverage" }),
            Line::from(stamp(*start)), Line::from(stamp(*end)), Line::from(safe(long)),
        ],
        Some(item) => vec![Line::from("No file event selected"), Line::from(stamp(super::detail::item_time(item, app)))],
        None => vec![Line::from("No file event selected")],
    }
}

fn historical(app: &AppRef, width: usize) -> Vec<String> {
    let spec = app.spec.history.as_ref().unwrap();
    let root = app.model.checkout_root(&spec.checkout);
    let mut lines = vec![root.map_or_else(|| path_name(&spec.checkout.0), |root| checkout(app.model, root)), stamp(spec.at)];
    let current = app.history.filter(|state| state.current(spec)).and_then(|state| state.shown.as_ref());
    let Some(shown) = current else {
        lines.push("Loading requested tree".into());
        if let Some(shown) = app.history.and_then(|state| state.shown.as_ref()) {
            lines.extend(["Still showing:".into(), stamp(shown.at)]);
        }
        return lines;
    };
    if let Some(root) = root { lines.extend(bounds(app.model, root, shown.context, (spec.at, spec.at), "selected instant")); }
    lines.push(match shown.committed { BaseCoverage::Exact => "Committed tree: exact", BaseCoverage::Unavailable => "Committed tree: unavailable" }.into());
    lines.push(match shown.overlay { OverlayCoverage::Partial => "Local edits: partly recorded", OverlayCoverage::Unknown => "Local edits: unknown" }.into());
    if let Some((_, path)) = file(app) {
        path_lines(&mut lines, path, width);
        if let Ok(i) = shown.entries.binary_search_by(|entry| entry.rel.as_os_str().as_bytes().cmp(path.as_os_str().as_bytes()))
            && match &shown.entries[i].content {
                ContentRef::GitBlob { .. } | ContentRef::RecordedText(_) => true,
                ContentRef::Observed { observer, seq, .. } => app.model.context_history.samples
                    .get(&antty::context::SampleId { observer: *observer, seq: *seq })
                    .is_some_and(|s| matches!(s.content, antty::context::ContentState::Text(_))),
                _ => false,
            }
        {
            lines.push("e  read recorded file".into());
        }
    }
    lines
}

pub(super) fn render(f: &mut Frame, area: Rect, app: &AppRef, mode: Mode, item: Option<&DetailItem>, stacked_detail: bool) {
    let title = if stacked_detail { " Context · detail item " } else { " Context " };
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    if inner.is_empty() { return; }
    let width = usize::from(inner.width);
    if mode != Mode::Normal || app.spec.history.is_some() { app.ui.context_cache.borrow_mut().recent = None; }
    if !matches!(mode, Mode::Detail | Mode::Diff) || !matches!(item, Some(DetailItem::Event(_))) {
        app.ui.context_cache.borrow_mut().evidence = None;
    }
    let plain = |lines: Vec<String>| lines.into_iter().map(Line::from).collect::<Vec<_>>();
    let lines = match mode {
        Mode::Detail | Mode::Diff => detail(app, item, width),
        Mode::Compare | Mode::CompareDetail => plain(super::compare::context_lines(app, width)),
        Mode::Content => plain(super::content::context_lines(app, width)),
        Mode::Normal if app.spec.history.is_some() => plain(historical(app, width)),
        Mode::Normal => plain(live(app, width)),
        _ => unreachable!(),
    };
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
