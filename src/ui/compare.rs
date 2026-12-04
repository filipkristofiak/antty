//! Pinned drift list and read-only inspection. Selection belongs to the comparison, not Gantt.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use antty::compare::{
    self, ActivityClass, CompareResult, ComparisonEndpoint, DriftKind, EndpointSpec, PairContent, PathRelation,
};
use antty::context::{ContentState, ContentUnavailable, EventContext, PathKind};
use antty::git::{ContentRef, TreeEntry};
use antty::model::{Model, Scope, Ts};
use antty::moves::{RecordedMove, recorded_event_moves};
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
    // Builder captions are display-only; the worker resolves the pinned IDs in `requested`.
    labels: Option<[String; 2]>,
    pub request_id: u64,
    pub result: Option<Result<Arc<CompareResult>, String>>,
    pub selected: usize,
    pub back: Mode,
    pub pair: Option<PairView>,
    counts: Vec<Counts>,
    context_moves: Option<Vec<Option<ContextMove>>>,
}

impl CompareState {
    pub fn new(root: usize, requested: [EndpointSpec; 2], request_id: u64, back: Mode) -> Self {
        Self {
            root,
            requested,
            labels: None,
            request_id,
            result: None,
            selected: 0,
            back,
            pair: None,
            counts: Vec::new(),
            context_moves: None,
        }
    }

    pub(crate) fn with_labels(mut self, labels: Option<[String; 2]>) -> Self {
        self.labels = labels;
        self
    }

    fn caption(&self, side: usize) -> Option<&str> {
        self.labels.as_ref().map(|labels| labels[side].as_str())
    }

    fn endpoint_text(&self, side: usize, width: usize) -> String {
        let caption = self.caption(side);
        match self.ready().map(|result| [&result.a, &result.b][side]) {
            Some(endpoint @ ComparisonEndpoint::Commit { .. }) => {
                caption.map_or_else(|| safe(&endpoint.label()), |label| fit_caption(label, width))
            }
            Some(endpoint @ ComparisonEndpoint::Capture { id, context, .. }) => {
                let interval = match context {
                    EventContext::Observed(_) => "recorded context",
                    EventContext::Unknown => "context unknown",
                    EventContext::Uncertain => "context uncertain",
                };
                format!("{} #{} · {interval}", endpoint.label(), &id.simple().to_string()[..8])
            }
            None => caption.map_or_else(|| request_text(&self.requested[side]), |label| fit_caption(label, width)),
        }
    }

    pub fn ready(&self) -> Option<&Arc<CompareResult>> {
        self.result.as_ref()?.as_ref().ok()
    }

    pub fn row(&self) -> Option<&PathRelation> {
        self.ready()?.relations.get(self.selected)
    }

    pub fn refresh_counts(&mut self, model: &Model, projection: &ActivityProjection, context_visible: bool) {
        let Some(result) = self.ready() else {
            self.context_moves = None;
            return;
        };
        let mut by_path: HashMap<&Path, Vec<usize>> = HashMap::new();
        for (i, relation) in result.relations.iter().enumerate() {
            for path in relation.paths() {
                by_path.entry(path).or_default().push(i);
            }
        }
        let mut counts = vec![Counts::default(); result.relations.len()];
        let mut context_moves = context_visible.then(|| vec![None; result.relations.len()]);
        let endpoint_scopes = if context_visible {
            model
                .checkout_root(result.a.checkout())
                .zip(model.checkout_root(result.b.checkout()))
                .map(|(a, b)| (Scope::Project(a), Scope::Project(b)))
        } else {
            None
        };
        for (_, event) in projection.visible_events(model) {
            let count = event.scope == Scope::Project(self.root);
            let move_scopes = endpoint_scopes.filter(|&(a, b)| event.scope == a || event.scope == b);
            if !count && move_scopes.is_none() {
                continue;
            }
            let Some(rows) = by_path.get(event.rel.as_path()) else {
                continue;
            };
            if count {
                for &i in rows {
                    let class = compare::classify(model, result, &result.relations[i], event);
                    counts[i].add(class);
                }
            }
            if let (Some(scopes), Some(latest)) = (move_scopes, &mut context_moves) {
                for movement in recorded_event_moves(model, event) {
                    for &i in rows {
                        if let Some(found) = ContextMove::for_relation(&result.relations[i], scopes, movement)
                            && latest[i].is_none_or(|old: ContextMove| old.at <= found.at)
                        {
                            latest[i] = Some(found);
                        }
                    }
                }
            }
        }
        self.counts = counts;
        self.context_moves = context_moves;
    }

    pub fn ensure_context_moves(&mut self, model: &Model, projection: &ActivityProjection) {
        if self.context_moves.is_none() && self.ready().is_some() {
            self.refresh_counts(model, projection, true);
        }
    }

    pub fn target(&self) -> Option<(usize, PathBuf)> {
        if self.pair.as_ref().is_some_and(|pair| pair.pending.is_some()) {
            return None;
        }
        let row = self.row()?;
        let entry = match self.pair.as_ref().map(|p| p.cursor.side) {
            Some(0) => row.a.as_ref(),
            Some(1) => row.b.as_ref(),
            _ => row.b.as_ref().or(row.a.as_ref()),
        }?;
        (entry.kind == PathKind::Regular).then(|| (self.root, entry.rel.clone()))
    }
}

#[derive(Clone, Copy)]
struct ContextMove {
    at: Ts,
    from_a: bool,
    watcher: bool,
}

impl ContextMove {
    fn for_relation(row: &PathRelation, scopes: (Scope, Scope), movement: RecordedMove<'_>) -> Option<Self> {
        let a = (scopes.0, row.a.as_ref()?.rel.as_path());
        let b = (scopes.1, row.b.as_ref()?.rel.as_path());
        let from_a = if a == b {
            return None;
        } else if (movement.from, movement.to) == (a, b) {
            true
        } else if (movement.from, movement.to) == (b, a) {
            false
        } else {
            return None;
        };
        Some(Self { at: movement.at, from_a, watcher: movement.watcher.is_some() })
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

/// Position in a read-only pair: which side, text or patch, the first visible line, and whether
/// long lines wrap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairCursor {
    pub scroll: usize,
    pub side: usize,
    pub patch: bool,
    pub wrap: bool,
}

impl PairCursor {
    /// Patch first when there is one; otherwise the side that has a variant.
    pub fn new(side: usize) -> Self {
        Self { scroll: 0, side, patch: true, wrap: false }
    }
}

pub struct PairView {
    pub pending: Option<u64>,
    pub content: Option<Result<PairContent, String>>,
    pub cursor: PairCursor,
}

impl PairView {
    pub fn patch_text(&self) -> Option<&str> {
        self.content.as_ref()?.as_ref().ok()?.patch.as_deref()
    }
}

/// The typed variants and immutable content a read-only pair shows.
pub(super) struct PairText<'a> {
    pub entries: [Option<&'a TreeEntry>; 2],
    pub content: &'a PairContent,
    /// Endpoint listings for directory variants; `None` names a directory without listing it.
    pub listings: Option<[&'a [TreeEntry]; 2]>,
    /// Pane labels: `A`/`B`, or what each side is (`A · HEAD`, `B · work now`).
    pub roles: [&'a str; 2],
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
        let Some(result) = state.ready() else {
            self.events.clear();
            return;
        };
        let relation = &result.relations[self.row];
        self.events = compare::relation_events(model, projection, state.root, relation)
            .into_iter()
            .map(|i| (i, compare::classify(model, result, relation, &model.events[i])))
            .collect();
    }

    pub fn events(&self, model: &Model) -> &[(usize, ActivityClass)] {
        if self.revision == model.revision { &self.events } else { &[] }
    }
}

/// Linked activity's title (the relation it explains) and the legend tying `[A]`/`[B]` to the
/// pinned endpoints, so the labels read without going back to the comparison.
pub fn linked_heading(app: &AppRef) -> Option<(String, String)> {
    let state = app.ui.compare.as_ref()?;
    let result = state.ready()?;
    let caption = |i, endpoint: &ComparisonEndpoint| {
        state
            .caption(i)
            .filter(|_| matches!(endpoint, ComparisonEndpoint::Commit { .. }))
            .map_or_else(|| safe(&endpoint.label()), safe)
    };
    let relation = result.relations.get(app.ui.linked_activity.as_ref()?.row)?;
    Some((
        format!(" Recorded activity · {} ", relation_name(relation)),
        format!("[A] {} · [B] {} · [other] unmatched context", caption(0, &result.a), caption(1, &result.b)),
    ))
}

pub(super) fn clip(text: &str, width: usize) -> &str {
    let mut columns = 0;
    for (i, ch) in text.char_indices() {
        columns += ch.width().unwrap_or(0);
        if columns > width {
            return &text[..i];
        }
    }
    text
}

pub(super) fn ellipsis(text: &str, width: usize) -> String {
    if text.width() <= width {
        text.into()
    } else if width == 0 {
        String::new()
    } else {
        format!("{}…", clip(text, width - 1))
    }
}

pub(super) fn safe(text: &str) -> String {
    display_name(std::ffi::OsStr::new(text))
}

pub(super) fn path_name(path: &Path) -> String {
    display_name(path.as_os_str())
}

pub(super) fn kind(entry: &TreeEntry) -> &'static str {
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
    row.changes
        .iter()
        .map(|change| match change {
            DriftKind::OnlyA => "only A".into(),
            DriftKind::OnlyB => "only B".into(),
            DriftKind::Content => "content".into(),
            DriftKind::Mode => "mode".into(),
            DriftKind::Type => format!("{} → {}", kind(row.a.as_ref().unwrap()), kind(row.b.as_ref().unwrap())),
            DriftKind::RenameCandidate { similarity } => format!("rename? {similarity}%"),
            DriftKind::AmbiguousRename { .. } => "ambiguous rename".into(),
            DriftKind::UnknownContent => "content unknown".into(),
        })
        .collect::<Vec<String>>()
        .join(" · ")
}

fn fit_caption(label: &str, width: usize) -> String {
    let label = safe(label);
    if label.width() <= width {
        return label;
    }
    if let Some((name, oid)) =
        label.rsplit_once(" @ ").filter(|(_, oid)| oid.len() == 7 && oid.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return if width <= 10 { ellipsis(oid, width) } else { format!("{} @ {oid}", ellipsis(name, width - 10)) };
    }
    ellipsis(&label, width)
}

fn request_text(spec: &EndpointSpec) -> String {
    match spec {
        EndpointSpec::Ref(rev) => safe(rev),
        EndpointSpec::Work => "work".into(),
    }
}

pub(super) fn context_lines(app: &AppRef, width: usize) -> Vec<String> {
    let Some(state) = &app.ui.compare else { return vec!["No comparison selected".into()] };
    comparison_context(state, app.ui.view_mode() == Mode::CompareDetail, width)
}

fn comparison_context(state: &CompareState, pair_view: bool, width: usize) -> Vec<String> {
    let result = match &state.result {
        None => return vec!["Resolving comparison endpoints…".into()],
        Some(Err(error)) => return vec!["Comparison unavailable".into(), ellipsis(&safe(error), width)],
        Some(Ok(result)) => result,
    };
    let Some(row) = state.row() else { return vec!["No drift between endpoints".into()] };
    let pair = state.pair.as_ref().filter(|_| pair_view);
    let mut lines = Vec::new();
    for (i, (label, endpoint, entry)) in [('A', &result.a, &row.a), ('B', &result.b, &row.b)].into_iter().enumerate() {
        let marker = if pair.is_some_and(|view| view.cursor.side == i) { "> " } else { "" };
        let prefix = format!("{marker}{label} ");
        let title = match (endpoint, state.caption(i)) {
            (ComparisonEndpoint::Commit { .. }, Some(label)) => {
                format!("{prefix}{}", fit_caption(label, width.saturating_sub(prefix.len())))
            }
            (ComparisonEndpoint::Commit { label, commit, .. }, None) => {
                let name = ellipsis(&safe(label), width.saturating_sub(prefix.len() + 10));
                format!("{prefix}{name} @ {}", &commit.as_str()[..7])
            }
            (ComparisonEndpoint::Capture { id, finished_at, .. }, _) => {
                let time = super::history::hms(*finished_at);
                format!("{prefix}work @ {time} #{}", &id.simple().to_string()[..8])
            }
        };
        lines.push(title);
        if let Some(entry) = entry {
            context_tree(&mut lines, entry, width);
        } else {
            lines.push(" └ absent".into());
        }
    }

    lines.push("Endpoint comparison".into());
    match row
        .changes
        .iter()
        .find(|change| matches!(change, DriftKind::RenameCandidate { .. } | DriftKind::AmbiguousRename { .. }))
    {
        Some(DriftKind::RenameCandidate { similarity })
            if matches!(result.a, ComparisonEndpoint::Commit { .. })
                && matches!(result.b, ComparisonEndpoint::Commit { .. }) =>
        {
            lines.push(format!("Git similarity {similarity}%"));
            lines.push("Possible rename".into());
        }
        Some(DriftKind::RenameCandidate { .. }) => {
            lines.push("Capture: exact byte match".into());
            lines.push("Possible rename".into());
        }
        Some(DriftKind::AmbiguousRename { candidates }) => {
            lines.push(format!("Capture: {candidates} exact matches"));
            lines.push("No unique candidate".into());
        }
        _ => lines.push(ellipsis(&relation_state(row), width)),
    }

    lines.push("Recorded activity".into());
    if let Some(movement) = state.context_moves.as_ref().and_then(|moves| moves[state.selected]) {
        lines.push(if movement.watcher { "━ Paired watcher rename" } else { "━ Recorded tool move" }.into());
        lines.push(super::history::stamp(movement.at));
        lines.push(format!("{} · recorded direction", if movement.from_a { "A → B" } else { "B → A" }));
    } else if width >= "No matching move recorded in scope".len() {
        lines.push("No matching move recorded in scope".into());
    } else {
        lines.extend(["No matching move recorded".into(), "in scope".into()]);
    }
    if let Some(pair) = pair {
        if pair.pending.is_some() {
            lines.push("Loading pinned content…".into());
        } else if let Some(Err(error)) = &pair.content {
            lines.push("Pinned content unavailable".into());
            lines.push(ellipsis(&safe(error), width));
        }
    }
    lines
}

fn context_tree(lines: &mut Vec<String>, entry: &TreeEntry, width: usize) {
    let mut parts = entry.rel.iter().rev();
    let Some(basename) = parts.next() else { return };
    let parent = parts.next();
    let grandparent = parts.next();
    let mut component = |prefix: &str, name: &std::ffi::OsStr, suffix: &str| {
        let name = ellipsis(&display_name(name), width.saturating_sub(prefix.width() + suffix.width()));
        lines.push(format!("{prefix}{name}{suffix}"));
    };
    if let Some(dir) = grandparent {
        component(if parts.next().is_some() { " └ …/" } else { " └ " }, dir, "");
    }
    if let Some(dir) = parent {
        component(if grandparent.is_some() { "   └ " } else { " └ " }, dir, "");
    }
    let prefix = if grandparent.is_some() {
        "     └ "
    } else if parent.is_some() {
        "   └ "
    } else {
        " └ "
    };
    component(prefix, basename, &format!(" [{}]", kind(entry)));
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
    let width = usize::from(inner.width);
    let caption_width = if compact { width.saturating_sub(3) } else { width.saturating_sub(15) / 2 };
    let [first, second] = [0, 1].map(|i| state.endpoint_text(i, caption_width));
    let headings = if compact {
        vec![Line::from(format!("A  {first}")).bold(), Line::from(format!("B  {second}")).bold()]
    } else {
        vec![Line::from(format!("A  {first}    │    B  {second}")).bold()]
    };
    let [head, body] = Layout::vertical([Constraint::Length(headings.len() as u16), Constraint::Min(0)]).areas(inner);
    f.render_widget(Paragraph::new(headings), head);
    let result = match &state.result {
        None => {
            f.render_widget(
                Paragraph::new("Resolving endpoints… work is read only after refs resolve.").wrap(Wrap { trim: true }),
                body,
            );
            return;
        }
        Some(Err(why)) => {
            f.render_widget(
                Paragraph::new(format!("Comparison unavailable: {}", safe(why))).wrap(Wrap { trim: true }),
                body,
            );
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
    let [summary, column_head, rows] =
        Layout::vertical([Constraint::Length(2), Constraint::Length(1), Constraint::Min(0)]).areas(body);
    f.render_widget(
        Paragraph::new(vec![
            Line::from(coverage),
            Line::from(format!("{} relations · {} unchanged", result.relations.len(), result.unchanged)),
        ]),
        summary,
    );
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
    f.render_widget(
        Paragraph::new(
            Line::from(row_text("PATH / RELATION", "STATE", if compact { "" } else { "RECORDED ACTIVITY" })).bold(),
        ),
        column_head,
    );
    let first = (state.selected + 1).saturating_sub(usize::from(rows.height));
    let list = result.relations.iter().enumerate().skip(first).take(usize::from(rows.height)).map(|(i, relation)| {
        let counts = state.counts.get(i).copied().unwrap_or_default();
        let count = if compact {
            String::new()
        } else {
            let both = if counts.both > 0 { format!(" · A+B {}", counts.both) } else { String::new() };
            ellipsis(&format!("A {} · B {} · other {}{both}", counts.a, counts.b, counts.other), count_width)
        };
        ListItem::new(row_text(&relation_name(relation), &relation_state(relation), &count))
    });
    f.render_stateful_widget(
        List::new(list).highlight_style(selection()),
        rows,
        &mut ListState::default().with_selected(Some(state.selected - first.min(state.selected))),
    );
}

pub(super) fn selection() -> Style {
    Style::default().bg(SELECTED_BG).fg(HIGHLIGHT_FG).add_modifier(Modifier::BOLD)
}

pub(super) fn variant_title(entry: Option<&TreeEntry>) -> String {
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

fn variant_len(entry: Option<&TreeEntry>, content: &ContentState, listing: Option<&[TreeEntry]>) -> usize {
    match (entry, content) {
        (Some(e), _) if e.kind == PathKind::Directory => {
            listing.map_or(1, |entries| children(&e.rel, entries).count().max(1))
        }
        (Some(e), ContentState::Text(text)) if e.kind == PathKind::Regular => text.lines().count().max(1),
        _ => 1,
    }
}

pub(super) fn variant_lines(
    entry: Option<&TreeEntry>,
    content: &ContentState,
    listing: Option<&[TreeEntry]>,
    scroll: usize,
    height: u16,
) -> Vec<Line<'static>> {
    let message = |s: String| if scroll == 0 { vec![Line::from(s)] } else { Vec::new() };
    let Some(entry) = entry else { return message("Absent at this endpoint".into()) };
    match (&entry.content, entry.kind, content) {
        (ContentRef::Gitlink(oid), _, _) => message(format!("Submodule commit {}", oid.as_str())),
        (_, PathKind::Directory, _) => {
            let Some(entries) = listing else { return message("Directory at this endpoint (not a file)".into()) };
            let mut children = children(&entry.rel, entries).peekable();
            if children.peek().is_none() {
                return message("Directory (no children in endpoint)".into());
            }
            children
                .skip(scroll)
                .take(usize::from(height))
                .map(|e| Line::from(format!("{} [{}]", path_name(&e.rel), kind(e))))
                .collect()
        }
        (_, PathKind::Symlink, ContentState::Text(target)) => message(format!("Symlink → {target}")),
        (_, _, ContentState::Text(text)) if text.is_empty() => message("(empty file)".into()),
        (_, _, ContentState::Text(text)) => {
            text.lines().skip(scroll).take(usize::from(height)).map(|line| Line::from(safe(line))).collect()
        }
        (_, _, ContentState::Unavailable(reason)) => message(unavailable(*reason).into()),
        (_, _, ContentState::Absent) => message("Absent at this endpoint".into()),
    }
}

/// Lines the cursor can scroll through: the patch, or the selected side's text or listing.
pub(super) fn text_len(cursor: PairCursor, text: &PairText) -> usize {
    if cursor.patch
        && let Some(patch) = &text.content.patch
    {
        return patch.lines().count();
    }
    variant_len(text.entries[cursor.side], &text.content.sides[cursor.side], text.listings.map(|l| l[cursor.side]))
}

/// Reader text at `width`: wrapped when `wrap`; otherwise an overlong line is cut one column
/// short and ends in a dim `›`, so text past the edge never passes for absent.
pub(super) fn reader_text(lines: Vec<Line<'static>>, width: u16, wrap: bool) -> Paragraph<'static> {
    if wrap {
        return Paragraph::new(lines).wrap(Wrap { trim: false });
    }
    let width = usize::from(width);
    Paragraph::new(lines.into_iter().map(|line| clip_line(line, width)).collect::<Vec<_>>())
}

fn clip_line(line: Line<'static>, width: usize) -> Line<'static> {
    if width < 2 || line.width() <= width {
        return line;
    }
    let Line { spans, style, alignment } = line;
    let mut room = width - 1;
    let mut kept = Vec::with_capacity(spans.len() + 1);
    for span in spans {
        let mut text = String::new();
        for c in span.content.chars() {
            let w = c.width().unwrap_or(0);
            if w > room {
                room = 0;
                break;
            }
            room -= w;
            text.push(c);
        }
        kept.push(ratatui::text::Span::styled(text, span.style));
        if room == 0 {
            break;
        }
    }
    kept.push(ratatui::text::Span::styled("›", Style::default().fg(ratatui::style::Color::DarkGray)));
    Line { spans: kept, style, alignment }
}

/// The patch, or both sides (the selected one scrolled), side by side when `wide`.
pub(super) fn render_text(f: &mut Frame, area: Rect, wide: bool, cursor: PairCursor, text: &PairText) {
    if cursor.patch
        && let Some(patch) = &text.content.patch
    {
        let lines: Vec<_> = patch
            .lines()
            .skip(cursor.scroll)
            .take(usize::from(area.height))
            .map(|line| {
                let style = match line.as_bytes().first() {
                    Some(b'+') => Style::default().fg(ratatui::style::Color::Green),
                    Some(b'-') => Style::default().fg(ratatui::style::Color::Red),
                    _ => Style::default(),
                };
                Line::styled(safe(line), style)
            })
            .collect();
        f.render_widget(reader_text(lines, area.width, cursor.wrap), area);
        return;
    }
    let [left, _, right] = if wide {
        Layout::horizontal([Constraint::Percentage(49), Constraint::Length(2), Constraint::Min(0)]).areas(area)
    } else {
        Layout::vertical([Constraint::Percentage(50), Constraint::Length(1), Constraint::Min(0)]).areas(area)
    };
    for (i, region) in [left, right].into_iter().enumerate() {
        let [label, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(region);
        f.render_widget(
            Paragraph::new(
                Line::from(format!("{} {}", if cursor.side == i { '>' } else { ' ' }, text.roles[i])).bold(),
            ),
            label,
        );
        let scroll = if cursor.side == i { cursor.scroll } else { 0 };
        let lines =
            variant_lines(text.entries[i], &text.content.sides[i], text.listings.map(|l| l[i]), scroll, body.height);
        f.render_widget(reader_text(lines, body.width, cursor.wrap), body);
    }
}

pub fn pair_lines(state: &CompareState) -> usize {
    let Some(pair) = &state.pair else { return 0 };
    let Some(Ok(content)) = &pair.content else { return 0 };
    let (Some(result), Some(row)) = (state.ready(), state.row()) else { return 0 };
    let text = PairText {
        entries: [row.a.as_ref(), row.b.as_ref()],
        content,
        listings: Some([result.entries(0), result.entries(1)]),
        roles: ["A", "B"],
    };
    text_len(pair.cursor, &text)
}

pub fn render_pair(f: &mut Frame, area: Rect, app: &AppRef) {
    let Some(state) = &app.ui.compare else { return };
    let (Some(result), Some(row), Some(pair)) = (state.ready(), state.row(), &state.pair) else { return };
    let has_patch = pair.patch_text().is_some();
    let patch_keys = if has_patch { " · Tab text/patch · D delta" } else { "" };
    let inner = boxed(
        f,
        area,
        format!(" Read-only pair · {} ", relation_name(row)),
        format!(" q back · h/l side · j/k scroll · w wrap · a activity{patch_keys} "),
    );
    let entries = [row.a.as_ref(), row.b.as_ref()];
    let headings = [0, 1].map(|i| {
        let side = if i == 0 { 'A' } else { 'B' };
        Line::from(format!(
            "{} {side} {}: {}",
            if pair.cursor.side == i { '>' } else { ' ' },
            state.endpoint_text(i, usize::from(inner.width) / 2),
            variant_title(entries[i])
        ))
        .bold()
    });
    let [head, body] = Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).areas(inner);
    f.render_widget(Paragraph::new(headings.to_vec()), head);
    let content = match &pair.content {
        None => {
            f.render_widget(Paragraph::new("Loading pinned content…"), body);
            return;
        }
        Some(Err(why)) => {
            f.render_widget(Paragraph::new(safe(why)).wrap(Wrap { trim: true }), body);
            return;
        }
        Some(Ok(content)) => content,
    };
    let [note_area, text] = Layout::vertical([Constraint::Length(2), Constraint::Min(0)]).areas(body);
    let patch = content.patch.as_ref().filter(|_| pair.cursor.patch);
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
    let text_view =
        PairText { entries, content, listings: Some([result.entries(0), result.entries(1)]), roles: ["A", "B"] };
    render_text(f, text, area.width >= 100, pair.cursor, &text_view);
}

#[cfg(test)]
mod tests {
    use super::*;
    use antty::context::{CheckoutId, Oid, TimeEvidence};
    use antty::model::{EventDetail, FileEvent, TouchKind, TouchSource};
    use antty::moves::FileTarget;
    use antty::projection::ActivityScope;

    const FROM: &str = "src/auth.rs";
    const TO: &str = "packages/auth/index.rs";

    fn at(second: i64) -> Ts {
        chrono::DateTime::from_timestamp(1_767_261_600 + second, 0).unwrap()
    }

    fn comparison(reverse: bool) -> CompareState {
        let oid = Oid::parse("1234567890123456789012345678901234567890").unwrap();
        let endpoint = |label: &str| ComparisonEndpoint::Commit {
            checkout: CheckoutId("/repo".into()),
            label: label.into(),
            commit: oid.clone(),
            tree: oid.clone(),
        };
        let entry = |rel: &str| {
            Some(TreeEntry {
                rel: rel.into(),
                kind: PathKind::Regular,
                mode: 0o100644,
                content: ContentRef::Unavailable(ContentUnavailable::NotCaptured),
            })
        };
        let mut a = endpoint("main");
        let mut b = endpoint("feat/auth");
        let mut row = PathRelation {
            a: entry(FROM),
            b: entry(TO),
            changes: vec![DriftKind::RenameCandidate { similarity: 100 }],
        };
        if reverse {
            std::mem::swap(&mut a, &mut b);
            std::mem::swap(&mut row.a, &mut row.b);
        }
        let mut state = CompareState::new(
            0,
            [EndpointSpec::Ref("main".into()), EndpointSpec::Ref("feat/auth".into())],
            0,
            Mode::Normal,
        );
        state.result = Some(Ok(Arc::new(CompareResult {
            a,
            b,
            relations: vec![row],
            unchanged: 0,
            captures: [None, None],
            trees: [None, None],
        })));
        state
    }

    fn tool_move(model: &mut Model, from_root: usize, to_root: usize, dest: &str, time: i64) {
        model.push_event(FileEvent {
            who: Model::YOU,
            rel: FROM.into(),
            scope: Scope::Project(from_root),
            kind: TouchKind::Write,
            source: TouchSource::Tool("edit".into()),
            start: at(time - 1),
            end: at(time),
            tool_call_id: Some(format!("move-{time}")),
            detail: EventDetail::Moved { to: FileTarget::project(to_root, dest) },
            context: EventContext::Unknown,
            time_evidence: TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        });
    }

    #[test]
    fn git_actions_compare_captions_keep_both_pinned_ids_visible() {
        let state = comparison(false).with_labels(Some([
            "Observed base with a very long branch name @ 1234567".into(),
            "Selected feature with a very long branch name @ 1234567".into(),
        ]));
        let sidebar = comparison_context(&state, false, 24);
        assert_eq!(sidebar[0], "A Observed ba… @ 1234567");
        assert!(sidebar.iter().any(|line| line == "B Selected fe… @ 1234567"));
    }

    #[test]
    fn compare_context_uses_latest_visible_qualified_move_and_keeps_direction_on_reversal() {
        let mut model = Model::new(vec!["/repo".into(), "/other".into()]);
        tool_move(&mut model, 0, 1, TO, 1);
        tool_move(&mut model, 1, 0, TO, 2);
        tool_move(&mut model, 0, 0, "packages/auth/not-index.rs", 3);
        tool_move(&mut model, 0, 0, TO, 4);
        tool_move(&mut model, 0, 0, TO, 6);
        let all = ActivityProjection::unrestricted(&model);
        let mut state = comparison(false);
        state.refresh_counts(&model, &all, false);
        assert!(state.context_moves.is_none());
        state.ensure_context_moves(&model, &all);
        let shown = comparison_context(&state, false, 32).join("\n");
        assert!(shown.contains("A main @ 1234567") && shown.contains("B feat/auth @ 1234567"));
        assert!(shown.contains("Git similarity 100%\nPossible rename\nRecorded activity\n━ Recorded tool move"));
        assert!(shown.contains(&super::super::history::stamp(at(6))));
        assert!(shown.contains("A → B · recorded direction"));

        let mut reversed = comparison(true);
        reversed.ensure_context_moves(&model, &all);
        let shown = comparison_context(&reversed, false, 32).join("\n");
        assert!(shown.contains("A feat/auth @ 1234567") && shown.contains("B main @ 1234567"));
        assert!(shown.contains("B → A · recorded direction"));

        let scoped = ActivityProjection::build(&model, &ActivityScope::All, None, Some(at(3)), 30);
        state.refresh_counts(&model, &scoped, true);
        let shown = comparison_context(&state, false, 32).join(" ");
        assert!(shown.contains("No matching move recorded in scope"));
    }

    #[test]
    fn pair_context_marks_actual_side_and_capture_is_not_a_git_candidate() {
        let mut state = comparison(false);
        let result = Arc::get_mut(state.result.as_mut().unwrap().as_mut().unwrap()).unwrap();
        result.b = ComparisonEndpoint::Capture {
            checkout: CheckoutId("/repo".into()),
            id: uuid::Uuid::nil(),
            started_at: at(0),
            finished_at: at(1),
            context: EventContext::Unknown,
        };
        state.pair = Some(PairView { pending: Some(3), content: None, cursor: PairCursor::new(1) });
        let shown = comparison_context(&state, true, 32).join("\n");
        assert!(shown.contains("> B work @"));
        assert!(shown.contains(" └ packages\n   └ auth\n     └ index.rs [file]"));
        assert!(shown.contains("Capture: exact byte match"));
        assert!(shown.contains("Loading pinned content"));
        assert!(!shown.contains("Git similarity"));

        state.pair.as_mut().unwrap().cursor.side = 0;
        let shown = comparison_context(&state, true, 32).join("\n");
        assert!(shown.starts_with("> A main @") && !shown.contains("> B"));
    }
}
