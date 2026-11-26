//! Pinned drift list and read-only inspection. Selection belongs to the comparison, not Gantt.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use antty::compare::{self, ActivityClass, CompareResult, ComparisonEndpoint, DriftKind, EndpointSpec, PairContent, PathRelation};
use antty::context::{ContentState, ContentUnavailable, EventContext, PathKind};
use antty::git::{ContentRef, TreeEntry};
use antty::model::{Model, Scope};
use antty::projection::ActivityProjection;
use antty::tree::display_name;
use antty::tui::{HIGHLIGHT_FG, SELECTED_BG};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::{AppRef, Mode};

pub struct CompareState {
    pub root: usize,
    pub requested: [EndpointSpec; 2],
    pub request_id: u64,
    pub result: Option<Result<Arc<CompareResult>, String>>,
    pub selected: usize,
    pub back: Mode,
    pub pair: Option<PairView>,
    counts: Vec<Counts>,
}

impl CompareState {
    pub fn new(root: usize, requested: [EndpointSpec; 2], request_id: u64, back: Mode) -> Self {
        Self { root, requested, request_id, result: None, selected: 0, back, pair: None, counts: Vec::new() }
    }

    pub fn ready(&self) -> Option<&Arc<CompareResult>> {
        self.result.as_ref()?.as_ref().ok()
    }

    pub fn row(&self) -> Option<&PathRelation> {
        self.ready()?.relations.get(self.selected)
    }

    pub fn refresh_counts(&mut self, model: &Model, projection: &ActivityProjection) {
        let Some(result) = self.ready() else { return };
        let mut by_path: HashMap<&Path, Vec<usize>> = HashMap::new();
        for (i, relation) in result.relations.iter().enumerate() {
            for path in relation.paths() {
                by_path.entry(path).or_default().push(i);
            }
        }
        let mut counts = vec![Counts::default(); result.relations.len()];
        for (_, event) in projection.visible_events(model) {
            if event.scope != Scope::Project(self.root) { continue; }
            if let Some(rows) = by_path.get(event.rel.as_path()) {
                for &i in rows {
                    let class = compare::classify(model, result, &result.relations[i], event);
                    counts[i].add(class);
                }
            }
        }
        self.counts = counts;
    }

    pub fn target(&self) -> Option<(usize, PathBuf)> {
        if self.pair.as_ref().is_some_and(|pair| pair.pending.is_some()) {
            return None;
        }
        let row = self.row()?;
        let entry = match self.pair.as_ref().map(|p| p.side) {
            Some(0) => row.a.as_ref(),
            Some(1) => row.b.as_ref(),
            _ => row.b.as_ref().or(row.a.as_ref()),
        }?;
        (entry.kind == PathKind::Regular).then(|| (self.root, entry.rel.clone()))
    }
}

#[derive(Clone, Copy, Default)]
struct Counts {
    a: usize,
    b: usize,
    both: usize,
    other: usize,
}

impl Counts {
    fn add(&mut self, class: ActivityClass) {
        *match class {
            ActivityClass::A => &mut self.a,
            ActivityClass::B => &mut self.b,
            ActivityClass::Both => &mut self.both,
            ActivityClass::Other => &mut self.other,
        } += 1;
    }
}

pub struct PairView {
    pub pending: Option<u64>,
    pub content: Option<Result<PairContent, String>>,
    pub scroll: usize,
    pub side: usize,
    pub patch: bool,
}

impl PairView {
    pub fn patch_text(&self) -> Option<&str> {
        self.content.as_ref()?.as_ref().ok()?.patch.as_deref()
    }
}

/// Holds a stable row key into the immutable pair, and indices only for the current model revision.
/// Any rebuild (including scope/filter changes without a revision bump) refreshes the subset.
pub struct LinkedActivity {
    pub row: usize,
    pub back: Mode,
    pub previous: (usize, u16, u16),
    pub revision: u64,
    pub events: Vec<(usize, ActivityClass)>,
}

impl LinkedActivity {
    pub fn refresh(&mut self, state: &CompareState, model: &Model, projection: &ActivityProjection) {
        self.revision = model.revision;
        let Some(result) = state.ready() else { self.events.clear(); return };
        let relation = &result.relations[self.row];
        self.events = compare::relation_events(model, projection, state.root, relation).into_iter()
            .map(|i| (i, compare::classify(model, result, relation, &model.events[i]))).collect();
    }

    pub fn events(&self, model: &Model) -> &[(usize, ActivityClass)] {
        if self.revision == model.revision { &self.events } else { &[] }
    }
}

/// Linked activity's title (the relation it explains) and the legend tying `[A]`/`[B]` to the
/// pinned endpoints, so the labels read without going back to the comparison.
pub fn linked_heading(app: &AppRef) -> Option<(String, String)> {
    let result = app.ui.compare.as_ref()?.ready()?;
    let relation = result.relations.get(app.ui.linked_activity.as_ref()?.row)?;
    Some((
        format!(" Recorded activity · {} ", relation_name(relation)),
        format!("[A] {} · [B] {} · [other] unmatched context", safe(&result.a.label()), safe(&result.b.label())),
    ))
}

pub(super) fn clip(text: &str, width: usize) -> &str {
    let mut columns = 0;
    for (i, ch) in text.char_indices() {
        columns += ch.width().unwrap_or(0);
        if columns > width { return &text[..i]; }
    }
    text
}

fn ellipsis(text: &str, width: usize) -> String {
    if text.width() <= width { text.into() }
    else if width == 0 { String::new() }
    else { format!("{}…", clip(text, width - 1)) }
}

pub(super) fn safe(text: &str) -> String {
    display_name(std::ffi::OsStr::new(text))
}

pub(super) fn path_name(path: &Path) -> String { display_name(path.as_os_str()) }

fn kind(entry: &TreeEntry) -> &'static str {
    match entry.kind {
        PathKind::Regular => "file",
        PathKind::Directory => "dir",
        PathKind::Symlink => "symlink",
        PathKind::Gitlink => "gitlink",
    }
}

pub fn relation_name(row: &PathRelation) -> String {
    match (&row.a, &row.b) {
        (Some(a), Some(b)) if a.rel != b.rel => format!("{} → {}", path_name(&a.rel), path_name(&b.rel)),
        _ => path_name(row.path()),
    }
}

fn relation_state(row: &PathRelation) -> String {
    row.changes.iter().map(|change| match change {
        DriftKind::OnlyA => "only A".into(),
        DriftKind::OnlyB => "only B".into(),
        DriftKind::Content => "content".into(),
        DriftKind::Mode => "mode".into(),
        DriftKind::Type => format!("{} → {}", kind(row.a.as_ref().unwrap()), kind(row.b.as_ref().unwrap())),
        DriftKind::RenameCandidate { similarity } => format!("rename? {similarity}%"),
        DriftKind::AmbiguousRename { .. } => "ambiguous rename".into(),
        DriftKind::UnknownContent => "content unknown".into(),
    }).collect::<Vec<String>>().join(" · ")
}

fn endpoint_text(endpoint: &ComparisonEndpoint) -> String {
    match endpoint {
        ComparisonEndpoint::Commit { .. } => safe(&endpoint.label()),
        ComparisonEndpoint::Capture { id, context, .. } => {
            let interval = match context {
                EventContext::Observed(_) => "recorded context",
                EventContext::Unknown => "context unknown",
                EventContext::Uncertain => "context uncertain",
            };
            format!("{} #{} · {interval}", endpoint.label(), &id.simple().to_string()[..8])
        }
    }
}

fn request_text(spec: &EndpointSpec) -> String {
    match spec { EndpointSpec::Ref(rev) => safe(rev), EndpointSpec::Work => "work".into() }
}

fn boxed(f: &mut Frame, area: Rect, title: String, footer: String) -> Rect {
    let block = Block::default().borders(Borders::ALL).title(title).title_bottom(footer);
    let inner = block.inner(area);
    f.render_widget(block, area);
    inner
}

pub fn render(f: &mut Frame, area: Rect, app: &AppRef) {
    let Some(state) = app.ui.compare.as_ref() else { return };
    let root = safe(&app.model.roots[state.root].label);
    let footer = if state.ready().is_some_and(|result| !result.relations.is_empty()) {
        " Enter inspect · a activity · j/k select · q back · ? help "
    } else {
        " q back · ? help "
    };
    let inner = boxed(f, area, format!(" Compare · {root} "), footer.into());
    let compact = area.width < 100;
    let [first, second] = match state.ready() {
        Some(result) => [endpoint_text(&result.a), endpoint_text(&result.b)],
        None => [request_text(&state.requested[0]), request_text(&state.requested[1])],
    };
    let headings = if compact {
        vec![Line::from(format!("A  {first}")).bold(), Line::from(format!("B  {second}")).bold()]
    } else {
        vec![Line::from(format!("A  {first}    │    B  {second}")).bold()]
    };
    let [head, body] = Layout::vertical([Constraint::Length(headings.len() as u16), Constraint::Min(0)]).areas(inner);
    f.render_widget(Paragraph::new(headings), head);
    let result = match &state.result {
        None => {
            f.render_widget(Paragraph::new("Resolving endpoints… work is read only after refs resolve.").wrap(Wrap { trim: true }), body);
            return;
        }
        Some(Err(why)) => {
            f.render_widget(Paragraph::new(format!("Comparison unavailable: {}", safe(why))).wrap(Wrap { trim: true }), body);
            return;
        }
        Some(Ok(result)) => result,
    };
    let (captures, omitted) = result.captures.iter().flatten().fold((0, 0), |(n, total), c| (n + 1, total + c.omitted));
    let coverage = if captures == 0 {
        "Committed trees · working changes excluded".into()
    } else {
        format!("Bounded observed capture · not atomic · {omitted} entries without content")
    };
    let [summary, column_head, rows] = Layout::vertical([Constraint::Length(2), Constraint::Length(1), Constraint::Min(0)]).areas(body);
    f.render_widget(Paragraph::new(vec![Line::from(coverage), Line::from(format!(
        "{} relations · {} unchanged", result.relations.len(), result.unchanged))]), summary);
    if result.relations.is_empty() {
        f.render_widget(Paragraph::new("No drift between these endpoints"), column_head);
        return;
    }
    let state_width = if compact { 25.min(usize::from(rows.width) / 2) } else { 28 };
    let count_width = if compact { 0 } else { 26 };
    let gaps = if compact { 3 } else { 5 };
    let path_width = usize::from(rows.width).saturating_sub(state_width + count_width + gaps);
    let row_text = |path: &str, state: &str, counts: &str| {
        let path = ellipsis(path, path_width);
        let pad = path_width.saturating_sub(path.width());
        let state = ellipsis(state, state_width);
        let trailing = if compact { 0 } else { state_width.saturating_sub(state.width()) + 2 };
        format!("{path}{:pad$}   {state}{:trailing$}{counts}", "", "")
    };
    f.render_widget(Paragraph::new(Line::from(row_text("PATH / RELATION", "STATE", if compact { "" } else { "RECORDED ACTIVITY" })).bold()), column_head);
    let first = (state.selected + 1).saturating_sub(usize::from(rows.height));
    let list = result.relations.iter().enumerate().skip(first).take(usize::from(rows.height)).map(|(i, relation)| {
        let counts = state.counts.get(i).copied().unwrap_or_default();
        let count = if compact { String::new() } else {
            let both = if counts.both > 0 { format!(" · A+B {}", counts.both) } else { String::new() };
            ellipsis(&format!("A {} · B {} · other {}{both}", counts.a, counts.b, counts.other), count_width)
        };
        ListItem::new(row_text(&relation_name(relation), &relation_state(relation), &count))
    });
    f.render_stateful_widget(List::new(list).highlight_style(selection()), rows, &mut ListState::default().with_selected(Some(state.selected - first.min(state.selected))));
}

pub(super) fn selection() -> Style {
    Style::default().bg(SELECTED_BG).fg(HIGHLIGHT_FG).add_modifier(Modifier::BOLD)
}

fn variant_title(entry: Option<&TreeEntry>) -> String {
    entry.map_or_else(|| "absent".into(), |e| format!("{} [{}] {:06o}", path_name(&e.rel), kind(e), e.mode))
}

fn unavailable(reason: ContentUnavailable) -> &'static str {
    match reason {
        ContentUnavailable::Binary => "Binary content (not shown)",
        ContentUnavailable::TooLarge => "Larger than 1 MiB (not loaded)",
        ContentUnavailable::Unreadable => "Content unavailable (unreadable or missing object)",
        ContentUnavailable::Unstable => "Content changed while reading",
        ContentUnavailable::NotRegular => "Not a regular file",
        ContentUnavailable::NotCaptured => "Content not captured",
    }
}

fn children<'a>(dir: &'a Path, entries: &'a [TreeEntry]) -> impl Iterator<Item = &'a TreeEntry> {
    entries.iter().filter(move |entry| entry.rel.parent() == Some(dir))
}

fn variant_len(entry: Option<&TreeEntry>, content: &ContentState, entries: &[TreeEntry]) -> usize {
    match (entry, content) {
        (Some(e), _) if e.kind == PathKind::Directory => children(&e.rel, entries).count().max(1),
        (Some(e), ContentState::Text(text)) if e.kind == PathKind::Regular => text.lines().count().max(1),
        _ => 1,
    }
}

fn variant_lines(entry: Option<&TreeEntry>, content: &ContentState, entries: &[TreeEntry], scroll: usize, height: u16) -> Vec<Line<'static>> {
    let message = |s: String| if scroll == 0 { vec![Line::from(s)] } else { Vec::new() };
    let Some(entry) = entry else { return message("Absent at this endpoint".into()) };
    match (&entry.content, entry.kind, content) {
        (ContentRef::Gitlink(oid), _, _) => message(format!("Submodule commit {}", oid.as_str())),
        (_, PathKind::Directory, _) => {
            let mut children = children(&entry.rel, entries).peekable();
            if children.peek().is_none() { return message("Directory (no children in endpoint)".into()); }
            children.skip(scroll).take(usize::from(height))
                .map(|e| Line::from(format!("{} [{}]", path_name(&e.rel), kind(e)))).collect()
        }
        (_, PathKind::Symlink, ContentState::Text(target)) => message(format!("Symlink → {target}")),
        (_, _, ContentState::Text(text)) if text.is_empty() => message("(empty file)".into()),
        (_, _, ContentState::Text(text)) => text.lines().skip(scroll).take(usize::from(height)).map(|line| Line::from(safe(line))).collect(),
        (_, _, ContentState::Unavailable(reason)) => message(unavailable(*reason).into()),
        (_, _, ContentState::Absent) => message("Absent at this endpoint".into()),
    }
}

pub fn pair_lines(state: &CompareState) -> usize {
    let Some(pair) = &state.pair else { return 0 };
    let Some(Ok(content)) = &pair.content else { return 0 };
    if pair.patch && let Some(patch) = &content.patch {
        return patch.lines().count();
    }
    let (Some(result), Some(row)) = (state.ready(), state.row()) else { return 0 };
    let entry = if pair.side == 0 { row.a.as_ref() } else { row.b.as_ref() };
    variant_len(entry, &content.sides[pair.side], result.entries(pair.side))
}

pub fn render_pair(f: &mut Frame, area: Rect, app: &AppRef) {
    let Some(state) = &app.ui.compare else { return };
    let (Some(result), Some(row), Some(pair)) = (state.ready(), state.row(), &state.pair) else { return };
    let has_patch = pair.patch_text().is_some();
    let patch_keys = if has_patch { " · Tab text/patch · D delta" } else { "" };
    let inner = boxed(f, area, format!(" Read-only pair · {} ", relation_name(row)), format!(" q back · h/l side · j/k scroll · a activity{patch_keys} "));
    let entries = [row.a.as_ref(), row.b.as_ref()];
    let headings = [0, 1].map(|i| {
        let side = if i == 0 { 'A' } else { 'B' };
        let endpoint = if i == 0 { &result.a } else { &result.b };
        Line::from(format!("{} {side} {}: {}", if pair.side == i { '>' } else { ' ' }, endpoint_text(endpoint), variant_title(entries[i]))).bold()
    });
    let [head, body] = Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).areas(inner);
    f.render_widget(Paragraph::new(headings.to_vec()), head);
    let content = match &pair.content {
        None => { f.render_widget(Paragraph::new("Loading pinned content…"), body); return; }
        Some(Err(why)) => { f.render_widget(Paragraph::new(safe(why)).wrap(Wrap { trim: true }), body); return; }
        Some(Ok(content)) => content,
    };
    let [note_area, text] = Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).areas(body);
    let patch = content.patch.as_ref().filter(|_| pair.patch);
    let note = if patch.is_some() {
        "Pinned patch · Tab for endpoint text"
    } else if has_patch {
        "Pinned content · Tab for patch"
    } else {
        content.patch_note
    };
    let state = relation_state(row);
    if state.is_empty() {
        f.render_widget(Paragraph::new(note), note_area);
    } else {
        f.render_widget(Paragraph::new(format!("{state} · {note}")), note_area);
    }
    if let Some(patch) = patch {
        let lines: Vec<_> = patch.lines().skip(pair.scroll).take(usize::from(text.height)).map(|line| {
            let style = match line.as_bytes().first() {
                Some(b'+') => Style::default().fg(ratatui::style::Color::Green),
                Some(b'-') => Style::default().fg(ratatui::style::Color::Red),
                _ => Style::default(),
            };
            Line::styled(safe(line), style)
        }).collect();
        f.render_widget(Paragraph::new(lines), text);
        return;
    }
    let wide = area.width >= 100;
    let [left, _, right] = if wide {
        Layout::horizontal([Constraint::Percentage(49), Constraint::Length(2), Constraint::Min(0)]).areas(text)
    } else {
        Layout::vertical([Constraint::Percentage(50), Constraint::Length(1), Constraint::Min(0)]).areas(text)
    };
    for (i, region) in [left, right].into_iter().enumerate() {
        let [label, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(region);
        f.render_widget(Paragraph::new(Line::from(format!("{} {}", if pair.side == i { '>' } else { ' ' }, if i == 0 { 'A' } else { 'B' })).bold()), label);
        f.render_widget(Paragraph::new(variant_lines(entries[i], &content.sides[i], result.entries(i), if pair.side == i { pair.scroll } else { 0 }, body.height)), body);
    }
}
