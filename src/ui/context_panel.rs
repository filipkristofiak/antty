use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use antty::branches::{BoundsEvidence, branch_switch, classify_bounds, local_branch, recorded_event};
use antty::context::{CheckoutContext, ContextId, EventContext, HeadState, TimeEvidence};
use antty::git::ContentRef;
use antty::history::{BaseCoverage, OverlayCoverage};
use antty::model::{Model, Scope, Ts};
use antty::tree::{FilesView, NodeKey, Row};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use super::compare::{clip, path_name, safe};
use super::detail::{event_branch_spans, observed_coverage};
use super::gantt_pane::branch_span;
use super::history::{hms, stamp};
use super::{AppRef, DetailItem, Mode};

/// Model revision, event index, history instant and FILES view an evidence block was built for.
type EvidenceKey = (u64, usize, Option<Ts>, FilesView);

#[derive(Default)]
pub(super) struct Cache {
    recent: Option<Recent>,
    evidence: Option<(EvidenceKey, EventEvidence)>,
}

#[derive(Default)]
struct EventEvidence {
    header: Option<Line<'static>>,
    rows: Vec<Line<'static>>,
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

fn context_branch(app: &AppRef, c: &CheckoutContext) -> Option<Span<'static>> {
    Some(branch_span(app, app.model.checkout_root(&c.checkout)?, local_branch(c)?))
}

fn head_span(app: &AppRef, context: Option<&CheckoutContext>) -> Span<'static> {
    if let Some(branch) = context.and_then(|c| context_branch(app, c)) {
        return branch;
    }
    match context.map(|c| &c.head) {
        Some(HeadState::Symbolic { full_ref, .. }) => Span::raw(super::history::display_ref(full_ref)),
        Some(HeadState::Detached(oid)) => Span::raw(format!("detached {}", &oid.as_str()[..7])),
        Some(HeadState::NonGit) => Span::raw("non-Git"),
        None => Span::raw("unknown ref"),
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
    if !row.is_empty() {
        lines.push(row);
    }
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

fn live(app: &AppRef, width: usize) -> Vec<Line<'static>> {
    let mut cache = app.ui.context_cache.borrow_mut();
    let Some((node, path)) = file(app) else {
        cache.recent = None;
        return vec!["Select a file for context".into()];
    };
    let key = (app.model.revision, node);
    let recent = cache.recent.get_or_insert_with(|| recent(app, key));
    if recent.key != key {
        *recent = self::recent(app, key);
    }
    let mut location = Vec::new();
    if recent.multiple {
        location.push("Multiple checkouts".into());
    } else if let Some(root) = recent.root {
        location.push(checkout(app.model, root));
    }
    path_lines(&mut location, path, width);
    let mut lines: Vec<_> = location.into_iter().map(Line::from).collect();
    let Some(&(latest, _)) = recent.indices.last() else {
        lines.push("No recorded activity in this scope".into());
        return lines;
    };
    lines.push("Recent observations".into());
    lines.push(stamp(latest).into());
    let earlier = recent.count - recent.indices.len();
    if earlier > 0 {
        lines.push(format!("{earlier} earlier observations").into());
    }
    for &(at, i) in &recent.indices {
        let e = &app.model.events[i];
        let mut spans = Vec::with_capacity(4);
        spans.push(Span::raw(format!("{}  ", clock(at, latest))));
        event_branch_spans(app, i, &mut spans);
        spans.push(Span::raw(format!(
            "  {}  {}",
            safe(super::detail::author_label(app.model, e)),
            safe(&super::detail::event_kind_label(e))
        )));
        lines.push(Line::from(spans));
    }
    lines.push("Enter  inspect events".into());
    lines
}

fn recent(app: &AppRef, key: (u64, usize)) -> Recent {
    let mut recent = Recent { key, root: None, multiple: false, count: 0, indices: Vec::with_capacity(5) };
    for &i in &app.tree.nodes[key.1].events {
        if !app.projection.visible(app.model, i) {
            continue;
        }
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

fn bounds(app: &AppRef, root: usize, context: EventContext, range: (Ts, Ts), marker: &str) -> Vec<Line<'static>> {
    bounds_lines(app, classify_bounds(app.model, root, context, range), range, marker, true)
}

fn bounds_lines(
    app: &AppRef,
    evidence: BoundsEvidence<'_>,
    (start, end): (Ts, Ts),
    marker: &str,
    heading: bool,
) -> Vec<Line<'static>> {
    let mark = || Line::from(format!("● {} {marker}", hms(end)));
    match evidence {
        BoundsEvidence::Observed(c) => {
            let mut lines = Vec::new();
            if heading {
                lines.push(Line::from(vec![Span::raw("━ Observed "), head_span(app, Some(c))]));
            }
            lines.push(format!("{} first seen", clock(c.first_observed, end)).into());
            if start != end {
                lines.push(format!("{} operation began", clock(start, end)).into());
            }
            lines.extend([mark(), format!("{} last seen", clock(c.last_observed, end)).into()]);
            lines
        }
        BoundsEvidence::Gap(gap) => vec![
            "░ Coverage gap".into(),
            mark(),
            format!("{} gap began", clock(gap.start, end)).into(),
            safe(&gap.reason).into(),
        ],
        BoundsEvidence::Switch(t) => {
            let endpoint = |at, id: Option<ContextId>, label| {
                let context = id.and_then(|id| app.model.context_history.contexts.get(&id));
                (
                    at,
                    Line::from(vec![
                        Span::raw(format!("  {} ", clock(at, end))),
                        head_span(app, context),
                        Span::raw(label),
                    ]),
                )
            };
            let mut rows = [
                endpoint(t.earliest, t.from, " last seen"),
                (end, Line::from(format!("● {} {marker}", clock(end, end)))),
                endpoint(t.latest, t.to, " first seen"),
            ];
            rows.sort_by_key(|(at, _)| *at);
            let mut lines = Vec::with_capacity(3 + usize::from(heading));
            if heading {
                lines.push(
                    if branch_switch(app.model, t).is_some() {
                        "░ Uncertain switch interval"
                    } else {
                        "? Uncertain checkout-state interval"
                    }
                    .into(),
                );
            }
            lines.extend(rows.into_iter().map(|(_, line)| line));
            lines
        }
        BoundsEvidence::Ambiguous => vec!["░ Ambiguous checkout context".into(), mark()],
        BoundsEvidence::Unknown | BoundsEvidence::NotApplicable => vec!["Unknown checkout context".into(), mark()],
    }
}

fn event_evidence(app: &AppRef, i: usize) -> EventEvidence {
    let e = &app.model.events[i];
    let at = app.spec.history.as_ref().map(|h| h.at);
    let callback = e.observation.as_ref().map_or(e.end, |o| o.received_at);
    let mut result = EventEvidence::default();
    let lines = &mut result.rows;
    lines.push(stamp(callback).into());
    let marker = if e.observation.is_some() { "change reported" } else { "operation" };
    if let Some((root, context, range)) = recorded_event(e) {
        let evidence = app.branches.evidence(app.model, i);
        let mut keep_heading = true;
        if let BoundsEvidence::Observed(c) = evidence
            && let Some(name) = local_branch(c)
        {
            result.header =
                Some(Line::from(vec![Span::raw("━ Branch at event: "), branch_span(app, root, name).bold()]));
            keep_heading = false;
        } else if context == EventContext::Uncertain {
            result.header = Some(Line::from("░ Branch uncertain"));
            keep_heading = !matches!(evidence, BoundsEvidence::Switch(_));
        }
        lines.extend(bounds_lines(app, evidence, range, marker, keep_heading));
        if let Some(est) = app.branches.estimate(app.model, i) {
            result.header =
                Some(Line::from(vec![Span::raw("≈ Branch estimate: "), branch_span(app, root, &est.branch).bold()]));
            // Estimated events have Unknown evidence, whose bounds end with the operation marker.
            let mark = lines.len() - 1;
            lines.insert(mark, format!("{} reflog: estimate start", clock(est.start, callback)).into());
            if let Some(end) = est.end {
                lines.push(format!("{} reflog: estimate end", clock(end, callback)).into());
            }
        }
    } else if e.time_evidence == TimeEvidence::Fallback {
        lines.push(format!("● {} fallback timestamp", hms(callback)).into());
    } else {
        lines.push(format!("● {} {marker}", hms(callback)).into());
    }
    if let Some(o) = &e.observation {
        match o.captured_at {
            Some(captured) if at.is_some_and(|at| captured > at) => {
                lines.push("Capture after historical instant".into())
            }
            Some(captured) => lines.push(format!("{} file contents read", clock(captured, callback)).into()),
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
            if let Scope::Project(root) = e.scope {
                lines.push(checkout(app.model, root));
            }
            path_lines(&mut lines, &e.rel, width);
            let key = (app.model.revision, *i, app.spec.history.as_ref().map(|h| h.at), app.ui.files_view);
            let mut cache = app.ui.context_cache.borrow_mut();
            if !cache.evidence.as_ref().is_some_and(|(old, _)| *old == key) {
                cache.evidence = Some((key, event_evidence(app, *i)));
            }
            let evidence = &cache.evidence.as_ref().unwrap().1;
            evidence
                .header
                .iter()
                .cloned()
                .chain(lines.into_iter().map(Line::from))
                .chain(evidence.rows.iter().cloned())
                .collect()
        }
        Some(DetailItem::ScriptRun { who, id }) => {
            let run = super::detail::script_run(app, *who, id);
            let mut lines = vec![Line::from("Script run"), Line::from(stamp(run.end))];
            if let Some(root) = app.model.execution_root(*who, run.cwd.as_deref()) {
                lines.push(checkout(app.model, root).into());
                let context = app.model.resolve_context(root, run.start, run.end, run.time_evidence);
                lines.extend(bounds(app, root, context, (run.start, run.end), "call result"));
            }
            lines
        }
        Some(DetailItem::Coverage { start, end, observed_context, long, .. }) => {
            let description = observed_coverage(app, *observed_context, (*start, *end), true)
                .map(Line::from)
                .unwrap_or_else(|| Line::from(safe(long)));
            vec![
                Line::from(if observed_context.is_some() { "━ Observed coverage" } else { "░ Uncertain coverage" }),
                Line::from(stamp(*start)),
                Line::from(stamp(*end)),
                description,
            ]
        }
        Some(item) => {
            vec![Line::from("No file event selected"), Line::from(stamp(super::detail::item_time(item, app)))]
        }
        None => vec![Line::from("No file event selected")],
    }
}

fn historical(app: &AppRef, width: usize) -> Vec<Line<'static>> {
    let spec = app.spec.history.as_ref().unwrap();
    let root = app.model.checkout_root(&spec.checkout);
    let mut lines = vec![
        root.map_or_else(|| path_name(&spec.checkout.0), |root| checkout(app.model, root)).into(),
        stamp(spec.at).into(),
    ];
    let current = app.history.filter(|state| state.current(spec)).and_then(|state| state.shown.as_ref());
    let Some(shown) = current else {
        lines.push("Loading requested tree".into());
        if let Some(shown) = app.history.and_then(|state| state.shown.as_ref()) {
            lines.extend([Line::from("Still showing:"), Line::from(stamp(shown.at))]);
        }
        return lines;
    };
    if let Some(root) = root {
        lines.extend(bounds(app, root, shown.context, (spec.at, spec.at), "selected instant"));
    }
    lines.push(
        match shown.committed {
            BaseCoverage::Exact => "Committed tree: exact",
            BaseCoverage::Unavailable => "Committed tree: unavailable",
        }
        .into(),
    );
    lines.push(
        match shown.overlay {
            OverlayCoverage::Partial => "Local edits: partly recorded",
            OverlayCoverage::Unknown => "Local edits: unknown",
        }
        .into(),
    );
    if let Some((_, path)) = file(app) {
        let mut path_rows = Vec::new();
        path_lines(&mut path_rows, path, width);
        lines.extend(path_rows.into_iter().map(Line::from));
        if let Ok(i) =
            shown.entries.binary_search_by(|entry| entry.rel.as_os_str().as_bytes().cmp(path.as_os_str().as_bytes()))
            && match &shown.entries[i].content {
                ContentRef::GitBlob { .. } | ContentRef::RecordedText(_) => true,
                ContentRef::Observed { observer, seq, .. } => app
                    .model
                    .context_history
                    .samples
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

pub(super) fn render(
    f: &mut Frame,
    area: Rect,
    app: &AppRef,
    mode: Mode,
    item: Option<&DetailItem>,
    stacked_detail: bool,
) {
    let title = if stacked_detail { " Context · detail item " } else { " Context " };
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    f.render_widget(Clear, area);
    f.render_widget(block, area);
    if inner.is_empty() {
        return;
    }
    let width = usize::from(inner.width);
    if mode != Mode::Normal || app.spec.history.is_some() {
        app.ui.context_cache.borrow_mut().recent = None;
    }
    if !matches!(mode, Mode::Detail | Mode::Diff) || !matches!(item, Some(DetailItem::Event(_))) {
        app.ui.context_cache.borrow_mut().evidence = None;
    }
    let plain = |lines: Vec<String>| lines.into_iter().map(Line::from).collect::<Vec<_>>();
    let lines = match mode {
        Mode::Detail | Mode::Diff => detail(app, item, width),
        Mode::Compare | Mode::CompareDetail => plain(super::compare::context_lines(app, width)),
        Mode::Content => plain(super::content::context_lines(app, width)),
        Mode::Normal if app.spec.history.is_some() => historical(app, width),
        Mode::Normal => live(app, width),
        _ => unreachable!(),
    };
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}
