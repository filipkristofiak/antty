//! `d` on a FILES leaf: one path's recorded edits, its HEAD → work change now, and the commits
//! that change it. State and drawing only; nothing here runs Git or reads the disk.

use std::path::PathBuf;
use std::sync::Arc;

use antty::compare::{DriftKind, FileStatus};
use antty::context::{AttributionEvidence, EventContext, HeadState, Oid, PathKind};
use antty::git::{FileCommit, FileEndpoint, FileHistory, FilePair, FilePairSource};
use antty::history::BaseNeed;
use antty::model::{FileEvent, Model, Scope, TouchKind, TouchSource, Ts};
use antty::projection::ActivityProjection;
use antty::tree::{NodeKey, Tree};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Style, Stylize};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, HighlightSpacing, List, ListItem, ListState, Paragraph, Wrap};

use super::compare::{PairCursor, PairText, ellipsis, kind, path_name, render_text, safe, selection, text_len, variant_title};
use super::{AppRef, Mode};

pub const NOT_A_FILE: &str = "Select a file under FILES to compare";

/// The FILES leaf `d` reviews: a typed non-directory path, never a wrapper, directory or a row
/// of another section.
pub fn reviewable(tree: &Tree, row: Option<antty::tree::Row>) -> Option<usize> {
    let Some(antty::tree::Row::Node(i)) = row else { return None };
    let node = &tree.nodes[i];
    matches!(&node.key, NodeKey::File { kind, rel, .. } if *kind != PathKind::Directory && !node.is_dir && !rel.as_os_str().is_empty())
        .then_some(i)
}

pub const SELECTION_CHANGED: &str = "Recorded selection changed; use j/k to select an event";

/// What HEAD → captured work answers, shown with its result: two endpoints, not the history between.
pub const HEAD_WORK_SCOPE: &str = "HEAD against one read of this path; recorded edits can exist even when these two match";

/// A recorded observation, independent of its index in the model: a watcher receipt by its
/// observer sequence, a transcript event by its log, call, interval and action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObsKey {
    Observation { observer: uuid::Uuid, seq: u64 },
    Transcript { log: Option<PathBuf>, call: Option<String>, start: Ts, end: Ts, action: String },
}

impl ObsKey {
    pub fn of(model: &Model, e: &FileEvent) -> Self {
        match &e.observation {
            Some(o) => Self::Observation { observer: o.observer, seq: o.seq },
            None => Self::Transcript {
                log: model.participants[e.who.0].file.clone(),
                call: e.tool_call_id.clone(),
                start: e.start,
                end: e.end,
                action: super::detail::event_kind_label(e).into_owned(),
            },
        }
    }
}

/// Which source the reviewed checkout shows: its working tree, a pinned commit, or `:history`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewSource {
    Working,
    Pinned { label: String, commit: Oid },
    /// `:history`: the instant, the commit it needs and the context recorded there.
    Historical { at: Ts, head: BaseNeed, context: EventContext },
}

/// The working checkout's live HEAD, read once when the checkout is chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadFact {
    Pending(u64),
    /// The HEAD and when it was read.
    Known(Result<(HeadState, Ts), String>),
}

#[derive(Debug, Clone)]
pub struct ReviewTarget {
    pub root: usize,
    pub source: ReviewSource,
}

/// A checkout the selected leaf may belong to, and what says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutChoice {
    pub root: usize,
    /// `on disk`, `in pinned tree`, `recorded activity in this view`; empty: presence unknown.
    pub evidence: Vec<&'static str>,
}

/// Visible recorded events on the leaf in the chosen checkout, for one model revision.
#[derive(Debug, Default)]
pub struct Recorded {
    /// Writes, newest completion first.
    pub writes: Vec<usize>,
    pub keys: Vec<ObsKey>,
    /// Per write: another write listed before it came from the same tool call.
    pub repeats: Vec<bool>,
    /// Per write: how many listed writes its tool call left (1 without a call).
    pub call_records: Vec<usize>,
    /// Distinct changes: one per tool call, one per record without a call.
    pub changes: usize,
    pub reads: Vec<usize>,
    pub revision: u64,
}

impl Recorded {
    pub fn collect(model: &Model, projection: &ActivityProjection, tree: &Tree, origin: &NodeKey, root: usize, rel: &std::path::Path) -> Self {
        let mut recorded = Self { revision: model.revision, ..Self::default() };
        let Some(leaf) = tree.find_by_key(origin) else { return recorded };
        for &i in &tree.nodes[leaf].events {
            let e = &model.events[i];
            if e.scope != Scope::Project(root) || e.rel != rel || !projection.visible(model, i) {
                continue;
            }
            match e.kind {
                TouchKind::Read => recorded.reads.push(i),
                TouchKind::Write => recorded.writes.push(i),
            }
        }
        recorded.writes.sort_by_key(|&i| std::cmp::Reverse((model.events[i].end, i)));
        recorded.keys = recorded.writes.iter().map(|&i| ObsKey::of(model, &model.events[i])).collect();
        // One tool call can leave several records on a path (a move and its write).
        let mut calls: Vec<(usize, &str)> = Vec::new();
        recorded.repeats = recorded.writes.iter().map(|&i| {
            let e = &model.events[i];
            let Some(call) = e.tool_call_id.as_deref() else { return false };
            let seen = calls.contains(&(e.who.0, call));
            if !seen {
                calls.push((e.who.0, call));
            }
            seen
        }).collect();
        recorded.changes = recorded.repeats.iter().filter(|repeat| !**repeat).count();
        recorded.call_records = recorded.writes.iter().map(|&i| {
            let e = &model.events[i];
            e.tool_call_id.as_deref().map_or(1, |call| {
                recorded.writes.iter().filter(|&&j| model.events[j].who == e.who && model.events[j].tool_call_id.as_deref() == Some(call)).count()
            })
        }).collect();
        recorded
    }

    /// Identities of the recorded events of either kind.
    pub fn members(&self, model: &Model) -> Vec<ObsKey> {
        self.writes.iter().chain(&self.reads).map(|&i| ObsKey::of(model, &model.events[i])).collect()
    }

    /// Completion times of the first and last recorded event.
    pub fn range(&self, model: &Model) -> Option<(Ts, Ts)> {
        let ends = || self.writes.iter().chain(&self.reads).map(|&i| model.events[i].end);
        Some((ends().min()?, ends().max()?))
    }

    /// The position of `key`, only when exactly one recorded write has it.
    pub fn find(&self, key: &ObsKey) -> Option<usize> {
        let mut found = self.keys.iter().enumerate().filter(|(_, k)| *k == key).map(|(i, _)| i);
        let first = found.next()?;
        found.next().is_none().then_some(first)
    }
}

/// A recorded event's patch, frozen when opened.
pub struct RecordedPatch {
    pub event: ObsKey,
    /// Breadcrumb for this page: the event's time and action.
    pub crumb: String,
    /// The event's action, author, session and branch, frozen with the patch.
    pub heading: EventParts,
    pub patch: Result<String, String>,
    pub scroll: usize,
    /// The strip's time range when the patch opened, kept so the marker does not move.
    pub range: Option<(Ts, Ts)>,
    /// The recorded events drawn when the patch opened; arrivals since are counted, not drawn,
    /// and an event that disappears stays out.
    pub members: Vec<ObsKey>,
}

#[derive(Default)]
pub struct CommitList {
    pub pending: Option<u64>,
    pub error: Option<String>,
    /// The resolved anchor, once the first page arrived (`Some(None)`: verified unborn HEAD).
    pub anchor: Option<Option<Oid>>,
    pub head: Option<HeadState>,
    pub commits: Vec<FileCommit>,
    pub has_more: bool,
    pub next_skip: usize,
    pub selected: usize,
    /// Parents requested for this commit; the pair opens when they arrive.
    pub opening: Option<(u64, Oid)>,
}

impl CommitList {
    pub fn apply(&mut self, page: &FileHistory) {
        self.anchor = Some(page.anchor.clone());
        if page.head.is_some() {
            self.head.clone_from(&page.head);
        }
        self.commits.extend(page.commits.iter().cloned());
        self.has_more = page.has_more;
        self.next_skip = page.next_skip;
        self.selected = self.selected.min(self.rows().saturating_sub(1));
    }

    /// Commit rows plus `More commits`.
    pub fn rows(&self) -> usize {
        self.commits.len() + usize::from(self.has_more)
    }
}

pub struct PairPage {
    pub source: FilePairSource,
    /// What led here: a commit's subject, date and history anchor.
    pub context: Option<String>,
    pub pending: Option<u64>,
    pub result: Option<Result<Arc<FilePair>, String>>,
    pub cursor: PairCursor,
}

impl PairPage {
    pub fn patch(&self) -> Option<&str> {
        self.result.as_ref()?.as_ref().ok()?.content.patch.as_deref()
    }

    pub fn lines(&self) -> usize {
        match &self.result {
            Some(Ok(pair)) => text_len(self.cursor, &pair_text(pair)),
            _ => 0,
        }
    }
}

fn pair_text(pair: &FilePair) -> PairText<'_> {
    let role = |endpoint: &FileEndpoint, side: usize| match (endpoint, side) {
        (FileEndpoint::Head(_), _) => "A · HEAD",
        (FileEndpoint::Work { .. }, _) => "B · captured work",
        (FileEndpoint::BeforeRoot, _) => "A · before root",
        (FileEndpoint::Commit(_), 0) => "A · parent",
        (FileEndpoint::Commit(_), _) => "B · commit",
    };
    PairText {
        entries: [pair.entries[0].as_ref(), pair.entries[1].as_ref()],
        content: &pair.content,
        listings: None,
        roles: [role(&pair.endpoints[0], 0), role(&pair.endpoints[1], 1)],
    }
}

pub enum Page {
    Checkouts { choices: Vec<CheckoutChoice>, selected: usize },
    Actions { selected: usize },
    Recorded { cursor: usize, selected: Option<ObsKey> },
    Patch(RecordedPatch),
    Commits(CommitList),
    Parents { commit: FileCommit, parents: Vec<Oid>, selected: usize },
    Pair(PairPage),
}

impl Page {
    pub fn awaits(&self, id: u64) -> bool {
        match self {
            Page::Commits(list) => list.pending == Some(id) || list.opening.as_ref().is_some_and(|(p, _)| *p == id),
            Page::Pair(pair) => pair.pending == Some(id),
            _ => false,
        }
    }
}

/// The open review: the typed leaf it started from and a stack of pages, each keeping its own
/// selection so `q` returns to exactly the previous choice.
pub struct FileReview {
    pub origin: NodeKey,
    pub rel: PathBuf,
    pub kind: PathKind,
    pub target: Option<ReviewTarget>,
    /// Only for a working checkout; pinned trees and history name their own commit.
    pub head: Option<HeadFact>,
    pub recorded: Recorded,
    pub pages: Vec<Page>,
}

pub struct ActionRow {
    pub label: String,
    /// Where this lens's answer comes from, and what it is not.
    pub source: String,
    pub disabled: Option<&'static str>,
}

fn short(oid: &Oid) -> &str {
    &oid.as_str()[..7]
}

/// `HEAD main @ fd8da43`, or what stands in for it.
fn head_label(head: &HeadState) -> String {
    match head {
        HeadState::Symbolic { full_ref, commit: Some(c) } => format!("HEAD {} @ {}", super::history::display_ref(full_ref), short(c)),
        HeadState::Symbolic { full_ref, commit: None } => format!("unborn HEAD {}", super::history::display_ref(full_ref)),
        HeadState::Detached(c) => format!("detached HEAD @ {}", short(c)),
        HeadState::NonGit => "not a Git checkout".into(),
    }
}

/// Local date, time and UTC offset: every clock on these pages can be compared across days and zones.
fn date_time(t: Ts) -> String {
    t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S UTC%:z").to_string()
}

/// The second header line: which checkout, and what its HEAD or shown tree is.
fn facts(app: &AppRef, review: &FileReview) -> Option<String> {
    let target = review.target.as_ref()?;
    let state = match &target.source {
        ReviewSource::Working => match &review.head {
            Some(HeadFact::Known(Ok((head, at)))) => format!("{} · as of {}", head_label(head), date_time(*at)),
            Some(HeadFact::Pending(_)) => "reading HEAD…".into(),
            Some(HeadFact::Known(Err(_))) | None => "HEAD unavailable".into(),
        },
        ReviewSource::Pinned { label, commit } => format!("pinned tree {} @ {}", safe(label), short(commit)),
        ReviewSource::Historical { at, context, .. } => {
            let head = match context {
                EventContext::Observed(id) => app.model.context_history.contexts.get(id).map(|c| format!("recorded {}", head_label(&c.head))),
                _ => None,
            };
            format!("history at {} · {}", date_time(*at), head.as_deref().unwrap_or("no recorded HEAD"))
        }
    };
    let arrived = match review.pages.last() {
        Some(Page::Patch(patch)) => review.recorded.members(app.model).iter().filter(|key| !patch.members.contains(key)).count(),
        _ => 0,
    };
    let arrived = if arrived > 0 { format!(" · {arrived} new since opened") } else { String::new() };
    Some(format!("checkout {} · {state}{arrived}", root_label(app, target.root)))
}

fn root_label(app: &AppRef, root: usize) -> String {
    let label = &app.model.roots[root].label;
    let collides = app.model.roots.iter().enumerate().any(|(i, r)| i != root && r.label == *label);
    if collides { format!("{} ({})", safe(label), path_name(&app.model.roots[root].path)) } else { safe(label) }
}

/// What the Commits action is anchored to, or why it cannot run.
fn history_anchor(source: &ReviewSource) -> Result<String, &'static str> {
    match source {
        ReviewSource::Working => Ok("HEAD".into()),
        ReviewSource::Pinned { label, commit } => Ok(format!("{} @ {}", safe(label), short(commit))),
        ReviewSource::Historical { head: BaseNeed::Commit(commit), .. } => Ok(format!("recorded HEAD @ {}", short(commit))),
        ReviewSource::Historical { head: BaseNeed::Unborn, .. } => Err("No commits yet"),
        ReviewSource::Historical { head: BaseNeed::Unavailable, .. } => Err("No recorded HEAD at this instant"),
    }
}

fn recorded_summary(recorded: &Recorded) -> String {
    let plural = |n: usize, one: &'static str, many: &'static str| if n == 1 { one } else { many };
    match (recorded.writes.len(), recorded.reads.len()) {
        (0, 0) => "No recorded activity in this scope".into(),
        (0, _) => "Read only in this scope · no recorded edit".into(),
        (records, reads) => {
            let n = recorded.changes;
            let records = if records == n { String::new() } else { format!(" ({records} records)") };
            format!("{n} {}{records} · {reads} {}", plural(n, "edit", "edits"), plural(reads, "read", "reads"))
        }
    }
}

/// How firmly a recorded event's author is established.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attribution {
    /// The transcript records the call itself.
    Direct,
    /// A watcher receipt that fell inside one recorded tool-call window.
    Window,
    /// Not established; the text says why.
    None,
}

/// Who an event is listed under, and how firmly. A watcher receipt not matched to a tool-call
/// window names no author, even when grouped under `you`, and says why.
fn author(model: &Model, e: &FileEvent) -> (String, Attribution) {
    match (e.observation.as_ref().map(|o| o.attribution), &e.source) {
        (Some(AttributionEvidence::WindowMatched), _) => (safe(&model.participants[e.who.0].label), Attribution::Window),
        (Some(AttributionEvidence::TransitionUncertain), _) => ("author uncertain (checkout was switching)".into(), Attribution::None),
        (Some(AttributionEvidence::PossibleDuplicate), _) => ("author uncertain (possible duplicate)".into(), Attribution::None),
        (Some(AttributionEvidence::AuthorUnavailable), _) => ("author unavailable (log missing)".into(), Attribution::None),
        (Some(AttributionEvidence::Unattributed) | None, TouchSource::Watcher) => ("unattributed watcher change".into(), Attribution::None),
        _ => (safe(super::detail::author_label(model, e)), Attribution::Direct),
    }
}

pub fn action_rows(review: &FileReview) -> Vec<ActionRow> {
    let source = review.target.as_ref().map_or(&ReviewSource::Working, |t| &t.source);
    let historical = matches!(source, ReviewSource::Historical { .. });
    let anchor = history_anchor(source);
    vec![
        ActionRow {
            label: format!("Recorded changes · {}", recorded_summary(&review.recorded)),
            source: "what the sessions and the watcher recorded for this file, in this view".into(),
            disabled: None,
        },
        ActionRow {
            label: "Uncommitted changes · HEAD → work now".into(),
            source: "HEAD against one read of this path on disk now; not session history".into(),
            disabled: historical.then_some("history shows a past instant; the live disk is not evidence for it"),
        },
        ActionRow {
            label: "Commits affecting this path".into(),
            source: anchor.as_ref().map_or_else(|_| String::new(), |anchor| {
                format!("Git history of this exact path from {anchor}; not proof of authorship")
            }),
            disabled: anchor.err(),
        },
    ]
}

/// The session a transcript event came from; watcher receipts belong to none.
fn session_title(model: &Model, e: &FileEvent) -> Option<String> {
    if e.source == TouchSource::Watcher {
        return None;
    }
    let session = model.participants[e.who.0].session?;
    model.sessions.get(session).map(|s| safe(&s.title)).filter(|title| !title.is_empty())
}

/// A recorded event's time and action, then who, where and how sure.
#[derive(Debug, Clone)]
pub struct EventParts {
    time: String,
    action: String,
    /// Local date and UTC offset of its completion.
    day: String,
    zone: String,
    author: String,
    attribution: Attribution,
    harness: Option<&'static str>,
    session: Option<String>,
    branch: Option<String>,
    intent: &'static str,
}

impl EventParts {
    fn what(&self) -> String {
        format!("{}  {}", self.time, self.action)
    }

    /// List form: `agent (omp · Extract auth) · branch main`.
    fn who(&self) -> String {
        let origin: Vec<&str> = self.harness.into_iter().chain(self.session.as_deref()).collect();
        let origin = if origin.is_empty() { String::new() } else { format!(" ({})", origin.join(" · ")) };
        let window = if self.attribution == Attribution::Window { " · matched by tool-call window" } else { "" };
        let branch = self.branch.as_ref().map(|b| format!(" · branch {b}")).unwrap_or_default();
        format!("{}{origin}{window}{branch}{}", self.author, self.intent)
    }

    /// Labelled form for a single event: `by agent · omp session Extract auth · observed on branch main`.
    fn provenance(&self) -> String {
        let author = match self.attribution {
            Attribution::Direct => format!("by {}", self.author),
            Attribution::Window => format!("attributed to {} by its tool-call window", self.author),
            Attribution::None => self.author.clone(),
        };
        let session = match (self.harness, &self.session) {
            (Some(harness), Some(title)) => format!(" · {harness} session {title}"),
            (None, Some(title)) => format!(" · session {title}"),
            (Some(harness), None) => format!(" · {harness}"),
            (None, None) => String::new(),
        };
        let branch = self.branch.as_ref().map(|b| format!(" · observed on branch {b}")).unwrap_or_default();
        format!("{author}{session}{branch}{}", self.intent)
    }
}

pub fn event_parts(app: &AppRef, i: usize) -> EventParts {
    let e = &app.model.events[i];
    let time = if e.start == e.end { super::history::hms(e.end) } else { super::history::interval(e.start, e.end) };
    let mut action = super::detail::event_kind_label(e).into_owned();
    if let antty::model::EventDetail::Moved { to } = &e.detail {
        action = format!("{action} → {}", path_name(&to.rel));
    }
    let (author, attribution) = author(app.model, e);
    let branch = match app.branches.evidence(app.model, i) {
        antty::branches::BoundsEvidence::Observed(c) => antty::branches::local_branch(c).map(safe),
        _ => None,
    };
    let intent = match &e.source {
        TouchSource::Tool(t) if matches!(t.as_str(), "shell" | "inline") => " · command-derived, not a verified change",
        TouchSource::Inferred => " · command-derived, not a verified change",
        _ => "",
    };
    let harness = (e.source != TouchSource::Watcher)
        .then(|| app.model.participants[e.who.0].file.as_deref().and_then(|log| app.model.harness_of(log)))
        .flatten()
        .map(antty::sessions::Harness::label);
    let local = e.end.with_timezone(&chrono::Local);
    EventParts {
        time, action, day: local.format("%Y-%m-%d").to_string(), zone: local.format("UTC%:z").to_string(),
        author, attribution, harness, session: session_title(app.model, e), branch, intent,
    }
}

/// Where a recorded event came from, for someone matching it against logs: the watcher's
/// observation, or the transcript's tool call and log file.
fn identity(key: &ObsKey) -> String {
    match key {
        ObsKey::Observation { observer, seq } => format!("watcher observation {} #{seq}", &observer.simple().to_string()[..8]),
        ObsKey::Transcript { log, call, .. } => {
            let call = call.as_ref().map_or_else(|| "no tool call id".to_owned(), |c| format!("tool call {}", safe(c)));
            let log = log.as_ref().map_or_else(|| "log unknown".to_owned(), |l| format!("log {}", safe(&l.display().to_string())));
            format!("{call} · {log}")
        }
    }
}

/// One list row when the whole event fits; otherwise who and where go on a second line.
/// `dated` prefixes the month and day when the list spans several days.
fn event_list_row(app: &AppRef, i: usize, call: (bool, usize), dated: bool, width: usize) -> ListRow {
    use unicode_width::UnicodeWidthStr;
    let parts = event_parts(app, i);
    let what = if dated { format!("{} {}", &parts.day[5..], parts.what()) } else { parts.what() };
    let call = match call {
        (true, _) => " · same tool call".to_owned(),
        (false, n @ 2..) => format!(" · {n} records in this call"),
        _ => String::new(),
    };
    let who = format!("{}{call}", parts.who());
    let whole = format!("{what}  {who}");
    if whole.width() <= width { ListRow::line(whole) } else { ListRow { text: what, note: Some(who), enabled: true } }
}

/// Short crumb for a recorded event: its completion time and action.
pub fn event_crumb(model: &Model, i: usize) -> String {
    let e = &model.events[i];
    format!("{} {}", super::history::hms(e.end), super::detail::event_kind_label(e))
}

/// Where the review is: `FILES › checkout › page › item`, from the actual page stack. The menu
/// is named only while it is the current page; deeper crumbs name the evidence instead.
fn crumbs(app: &AppRef, review: &FileReview) -> Vec<String> {
    let mut crumbs = vec!["FILES".to_owned()];
    match &review.target {
        None => crumbs.push("choose checkout".into()),
        Some(target) => crumbs.push(root_label(app, target.root)),
    }
    let last = review.pages.len().saturating_sub(1);
    for (i, page) in review.pages.iter().enumerate() {
        match page {
            Page::Checkouts { .. } => {}
            Page::Actions { .. } if i == last => crumbs.push("What to compare".into()),
            Page::Actions { .. } => {}
            Page::Recorded { .. } => crumbs.push("Recorded changes".into()),
            Page::Patch(patch) => crumbs.push(patch.crumb.clone()),
            Page::Commits(_) => crumbs.push("Commits".into()),
            Page::Parents { commit, .. } => crumbs.push(format!("{} parents", short(&commit.oid))),
            Page::Pair(pair) => crumbs.push(match &pair.source {
                FilePairSource::HeadWork => "HEAD → captured work".into(),
                FilePairSource::Commit { commit, parent: Some(parent) } => format!("{} → {}", short(parent), short(commit)),
                FilePairSource::Commit { commit, parent: None } => format!("root {}", short(commit)),
            }),
        }
    }
    crumbs
}

/// The breadcrumb, dropping leading crumbs (never the last two) until it fits.
fn breadcrumb(crumbs: &[String], width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let mut skip = 0;
    loop {
        let shown = &crumbs[skip..];
        let text = if skip == 0 { shown.join(" › ") } else { format!("… › {}", shown.join(" › ")) };
        if text.width() <= width || crumbs.len() - skip <= 2 {
            return ellipsis(&text, width);
        }
        skip += 1;
    }
}

const STRIP_LABEL: &str = "Recorded";
const STRIP_LEGEND: &str = "▲ selected · █ edit · r read · ? author unknown · + several";
/// Plot cells the legend may never squeeze out of a single-line strip.
const INLINE_CELLS: usize = 24;
const MIN_CELLS: usize = 12;

/// Whether the strip's legend shares its line; depends only on the width, so the plot keeps
/// its size and every event its column from page to page.
fn legend_inline(width: usize) -> bool {
    use unicode_width::UnicodeWidthStr;
    width >= STRIP_LABEL.len() + 2 + 8 + 1 + INLINE_CELLS + 1 + 8 + 3 + STRIP_LEGEND.width()
}

fn strip_height(width: usize, faded: bool) -> u16 {
    if legend_inline(width) || faded { 1 } else { 2 }
}

/// This file's recorded activity in the reviewed checkout on its own time scale, each event at
/// its completion, `marked` (an index into the model's events) as `▲`. A `range` freezes the
/// scale, leaving later arrivals out. Glyphs carry every meaning; `faded` dims it, without its
/// legend, on pages whose answer does not come from recorded activity.
fn strip(app: &AppRef, review: &FileReview, marked: Option<usize>, frozen: Option<(Option<(Ts, Ts)>, &[ObsKey])>, faded: bool, width: usize) -> Vec<Line<'static>> {
    use unicode_width::UnicodeWidthStr;
    let style = if faded { Style::default().fg(Color::DarkGray) } else { Style::default() };
    let recorded = &review.recorded;
    let model = app.model;
    let range = match frozen {
        Some((range, _)) => range,
        None => recorded.range(model),
    };
    let Some((first, last)) = range else {
        return vec![Line::styled(ellipsis(&format!("{STRIP_LABEL}  no recorded activity in this view"), width), style)];
    };
    // A frozen strip draws exactly the events it opened with, by identity.
    let events: Vec<usize> = recorded.writes.iter().chain(&recorded.reads).copied()
        .filter(|&i| frozen.is_none_or(|(_, members)| members.contains(&ObsKey::of(model, &model.events[i])))).collect();
    let inline = legend_inline(width);
    let legend = if inline { format!("   {STRIP_LEGEND}") } else { String::new() };
    let hm = |t: Ts| t.with_timezone(&chrono::Local).format("%H:%M").to_string();
    let room = |from: &str, to: &str| width.saturating_sub(STRIP_LABEL.len() + 2 + from.width() + 1 + 1 + to.width() + legend.width());
    let (from, to) = [(super::history::hms(first), super::history::hms(last)), (hm(first), hm(last))].into_iter()
        .find(|(from, to)| room(from, to) >= MIN_CELLS)
        .unwrap_or_else(|| (hm(first), hm(last)));
    let cells = room(&from, &to);
    if cells < MIN_CELLS {
        return vec![Line::styled(ellipsis(&format!("{STRIP_LABEL}  {from}–{to}"), width), style)];
    }
    let span = (last - first).num_milliseconds();
    let column = |t: Ts| if span == 0 { cells / 2 } else {
        (((t - first).num_milliseconds() as f64 / span as f64) * (cells - 1) as f64).round() as usize
    };
    // Per cell: the changes there (records of one tool call are one change), the strongest
    // single glyph, and whether the marked event is there.
    let mut row: Vec<(Vec<Option<(usize, &str)>>, (u8, char), bool)> = vec![(Vec::new(), (0, '·'), false); cells];
    for &i in &events {
        let e = &model.events[i];
        let glyph = match e.kind {
            TouchKind::Write if author(model, e).1 != Attribution::None => (3, '█'),
            TouchKind::Write => (2, '?'),
            TouchKind::Read => (1, 'r'),
        };
        let cell = &mut row[column(e.end).min(cells - 1)];
        let change = e.tool_call_id.as_deref().map(|call| (e.who.0, call));
        if change.is_none() || !cell.0.contains(&change) {
            cell.0.push(change);
        }
        cell.1 = cell.1.max(glyph);
        cell.2 |= Some(i) == marked;
    }
    let plot: String = row.into_iter().map(|(changes, (_, glyph), marked)| match (marked, changes.len()) {
        (true, _) => '▲',
        (_, 2..) => '+',
        _ => glyph,
    }).collect();
    let mut lines = vec![Line::styled(format!("{STRIP_LABEL}  {from} {plot} {to}{legend}"), style)];
    if !inline && !faded {
        lines.push(Line::styled(ellipsis(STRIP_LEGEND, width), Style::default().fg(Color::DarkGray)));
    }
    lines
}

/// The recorded event the current page points at: the highlighted write, or the opened patch.
fn marked_event(review: &FileReview) -> Option<usize> {
    match review.pages.last()? {
        Page::Recorded { cursor, selected: Some(_) } => review.recorded.writes.get(*cursor).copied(),
        Page::Patch(patch) => review.recorded.find(&patch.event).map(|pos| review.recorded.writes[pos]),
        _ => None,
    }
}

fn endpoint_label(endpoint: &FileEndpoint, side: usize) -> String {
    match endpoint {
        FileEndpoint::Head(HeadState::Symbolic { commit: None, .. }) => "Unborn HEAD · empty baseline".into(),
        FileEndpoint::Head(HeadState::NonGit) => "no HEAD".into(),
        FileEndpoint::Head(head) => head_label(head),
        FileEndpoint::Work { captured_at } => format!("work captured {} · not live", date_time(*captured_at)),
        FileEndpoint::Commit(c) if side == 0 => format!("parent {}", short(c)),
        FileEndpoint::Commit(c) => format!("commit {}", short(c)),
        FileEndpoint::BeforeRoot => "before root commit".into(),
    }
}

pub fn status_text(pair: &FilePair) -> String {
    match &pair.status {
        FileStatus::AbsentBoth => "absent at both endpoints".into(),
        FileStatus::Identical => "unchanged".into(),
        FileStatus::Added => "added".into(),
        FileStatus::Deleted => "deleted".into(),
        FileStatus::Directories => "directory at both endpoints · not a file change".into(),
        FileStatus::OutsideCapture(why) => format!("present on disk but outside the capture ({why}) · not a deletion"),
        FileStatus::Changed(changes) => {
            let [a, b] = [pair.entries[0].as_ref(), pair.entries[1].as_ref()];
            changes.iter().map(|change| match (change, a, b) {
                (DriftKind::Content, ..) => "content changed".into(),
                (DriftKind::Mode, Some(a), Some(b)) => format!("mode {:06o} → {:06o}", a.mode, b.mode),
                (DriftKind::Type, Some(a), Some(b)) => format!("{} → {}", kind(a), kind(b)),
                (DriftKind::UnknownContent, ..) => "content unknown".into(),
                _ => String::new(),
            }).filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ")
        }
    }
}

/// Where the listed history starts: the HEAD the first page resolved, else the source's anchor.
fn history_from(list: &CommitList, source: &ReviewSource) -> String {
    match (&list.anchor, &list.head) {
        (Some(Some(oid)), Some(HeadState::Symbolic { full_ref, .. })) => format!("HEAD {} @ {}", super::history::display_ref(full_ref), short(oid)),
        (Some(Some(oid)), Some(HeadState::Detached(_))) => format!("detached HEAD @ {}", short(oid)),
        _ => history_anchor(source).unwrap_or_default(),
    }
}

fn commits_heading(list: &CommitList, source: &ReviewSource) -> String {
    format!("Git history · reachable from {}", history_from(list, source))
}

/// `A: auth in src · committed 2026-01-01 09:00:00`: the commit as Git records it.
pub fn commit_summary(commit: &FileCommit) -> String {
    match commit.committed {
        Some(at) => format!("{} · committed {}", safe(&commit.subject), date_time(at)),
        None => safe(&commit.subject),
    }
}

/// The commit's own facts, and the history it was found in when that is not the HEAD the
/// header already names.
pub fn commit_context(list: &CommitList, source: &ReviewSource, commit: &FileCommit, header: Option<&HeadState>) -> String {
    let from = history_from(list, source);
    if header.is_some_and(|head| head_label(head) == from) { commit_summary(commit) } else { format!("{} · in history from {from}", commit_summary(commit)) }
}

/// The keys that work on this page, with `q` naming the page it returns to.
fn footer(review: &FileReview, page: &Page) -> String {
    let back = match review.pages.len().checked_sub(2).map(|i| &review.pages[i]) {
        None => "FILES",
        Some(Page::Checkouts { .. }) => "checkouts",
        Some(Page::Actions { .. }) => "what to compare",
        Some(Page::Recorded { .. }) => "recorded changes",
        Some(Page::Commits(_)) => "commits",
        Some(Page::Parents { .. }) => "parents",
        Some(Page::Patch(_) | Page::Pair(_)) => "previous page",
    };
    let keys = match page {
        Page::Checkouts { .. } => vec!["Enter choose checkout"],
        Page::Actions { .. } => vec!["Enter open"],
        Page::Recorded { .. } if review.recorded.writes.is_empty() => vec![],
        Page::Recorded { selected: None, .. } => vec!["j/k select"],
        Page::Recorded { .. } => vec!["Enter open patch"],
        Page::Commits(list) if list.error.is_some() => vec!["Enter try again"],
        Page::Commits(list) if list.pending.is_some() || list.opening.is_some() || list.rows() == 0 => vec![],
        Page::Commits(list) if list.selected >= list.commits.len() => vec!["Enter load more commits"],
        Page::Commits(_) => vec!["Enter open this commit's change"],
        Page::Parents { .. } => vec!["Enter compare"],
        Page::Patch(patch) if patch.patch.is_ok() => vec!["j/k scroll", "D delta"],
        Page::Patch(_) => vec![],
        Page::Pair(pair) if !matches!(pair.result, Some(Ok(_))) => vec![],
        Page::Pair(pair) => {
            let patch = pair.patch().is_some();
            let mut keys = vec!["j/k scroll"];
            if !(patch && pair.cursor.patch) {
                keys.push("h/l side");
            }
            if patch {
                keys.extend(["Tab patch/text", "D delta"]);
            }
            keys
        }
    };
    let back = format!("q back to {back}");
    let mut all: Vec<&str> = Vec::with_capacity(keys.len() + 2);
    // Enter leads on lists; on readers the way back does.
    if matches!(page, Page::Patch(_) | Page::Pair(_)) {
        all.push(&back);
        all.extend(keys);
    } else {
        all.extend(keys);
        all.push(&back);
    }
    all.push("? help");
    format!(" {} ", all.join(" · "))
}

fn boxed(f: &mut Frame, area: Rect, title: String, footer: &str) -> Rect {
    let room = usize::from(area.width.saturating_sub(2));
    let block = Block::default().borders(Borders::ALL).title(ellipsis(&title, room)).title_bottom(ellipsis(footer, room));
    let inner = block.inner(area);
    f.render_widget(block, area);
    inner
}

/// A list row, optionally with a dim second line that explains it.
struct ListRow {
    text: String,
    note: Option<String>,
    enabled: bool,
}

impl ListRow {
    fn line(text: String) -> Self {
        Self { text, note: None, enabled: true }
    }

    /// The row at `width`: the text on one line, the note wrapped under a two-column indent.
    fn lines(&self, width: usize) -> Vec<Line<'static>> {
        let mut lines = vec![Line::from(ellipsis(&self.text, width))];
        if let Some(note) = &self.note {
            let dim = Style::default().fg(Color::DarkGray);
            lines.extend(antty::tui::wrap_words(note, width.saturating_sub(2).max(1)).into_iter().map(|l| Line::styled(format!("  {l}"), dim)));
        }
        lines
    }
}

/// Rows under a `> ` gutter on the selected one, so the selection survives without colour.
/// `None` highlights nothing.
fn list(f: &mut Frame, area: Rect, rows: &[ListRow], selected: Option<usize>) {
    let height = usize::from(area.height);
    if height == 0 || rows.is_empty() {
        return;
    }
    let width = usize::from(area.width).saturating_sub(GUTTER.len());
    let rendered: Vec<_> = rows.iter().map(|row| row.lines(width)).collect();
    let highlighted = selected.map(|s| s.min(rows.len() - 1));
    let selected = highlighted.unwrap_or(0);
    // Scroll only as far as needed to keep the whole selected row on screen.
    let mut first = 0;
    let mut used: usize = rendered[..=selected].iter().map(Vec::len).sum();
    while used > height && first < selected {
        used -= rendered[first].len();
        first += 1;
    }
    let dim = Style::default().fg(Color::DarkGray);
    let items: Vec<ListItem> = rows.iter().zip(rendered).skip(first).map(|(row, lines)| {
        let item = ListItem::new(lines);
        if row.enabled { item } else { item.style(dim) }
    }).collect();
    let mut state = ListState::default().with_selected(highlighted.map(|s| s - first));
    let list = List::new(items).highlight_style(selection()).highlight_symbol(GUTTER).highlight_spacing(HighlightSpacing::Always);
    f.render_stateful_widget(list, area, &mut state);
}

const GUTTER: &str = "> ";

pub fn render(f: &mut Frame, area: Rect, app: &AppRef) {
    let Some(review) = &app.ui.file_review else { return };
    let Some(page) = review.pages.last() else { return };
    let kind = if review.kind == PathKind::Regular { String::new() } else { format!(" [{}]", kind_name(review.kind)) };
    let title = format!(" Compare file · {}{kind} ", path_name(&review.rel));
    // Help covers the reader; its keys are Help's until it closes.
    let footer = if app.ui.mode == Mode::Help { " Help is open · q closes it ".to_owned() } else { footer(review, page) };
    let inner = boxed(f, area, title, &footer);
    let width = usize::from(inner.width);
    let anchored = review.target.is_some();
    let faded = matches!(page, Page::Commits(_) | Page::Parents { .. } | Page::Pair(_));
    let [trail, fact, activity, _, heading, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(u16::from(anchored)),
        Constraint::Length(if anchored { strip_height(width, faded) } else { 0 }),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ]).areas(inner);
    f.render_widget(Paragraph::new(breadcrumb(&crumbs(app, review), width)).bold(), trail);
    if let Some(facts) = facts(app, review) {
        f.render_widget(Paragraph::new(ellipsis(&facts, width)), fact);
    }
    if anchored {
        let frozen = match page {
            Page::Patch(patch) => Some((patch.range, patch.members.as_slice())),
            _ => None,
        };
        f.render_widget(Paragraph::new(strip(app, review, marked_event(review), frozen, faded, width)), activity);
    }
    let message = |f: &mut Frame, text: String| f.render_widget(Paragraph::new(text).wrap(Wrap { trim: true }), body);
    match page {
        Page::Checkouts { choices, selected } => {
            let unknown = choices.iter().all(|choice| choice.evidence.is_empty());
            let ask = if unknown {
                format!("No checkout evidence in this view · choose a checkout for {}", path_name(&review.rel))
            } else {
                format!("Choose a checkout for {} · its HEAD is shown after choosing", path_name(&review.rel))
            };
            f.render_widget(Paragraph::new(ellipsis(&ask, width)), heading);
            let rows: Vec<_> = choices.iter().map(|choice| {
                let evidence = if choice.evidence.is_empty() { "presence unknown".into() } else { choice.evidence.join(" · ") };
                ListRow {
                    text: format!("{} · {evidence}", safe(&app.model.roots[choice.root].label)),
                    note: Some(path_name(&app.model.roots[choice.root].path)),
                    enabled: true,
                }
            }).collect();
            list(f, body, &rows, Some(*selected));
        }
        Page::Actions { selected } => {
            f.render_widget(Paragraph::new(ellipsis("Each answers its own question; they need not agree", width)), heading);
            let rows: Vec<_> = action_rows(review).into_iter().map(|row| match row.disabled {
                Some(why) => ListRow { text: format!("{} — unavailable", row.label), note: Some(why.to_owned()), enabled: false },
                None => ListRow { text: row.label, note: Some(row.source), enabled: true },
            }).collect();
            list(f, body, &rows, Some(*selected));
        }
        Page::Recorded { cursor, selected } => {
            let recorded = &review.recorded;
            // One date for a single-day list; otherwise each row carries its month and day.
            let days: std::collections::BTreeSet<String> = recorded.writes.iter()
                .map(|&i| app.model.events[i].end.with_timezone(&chrono::Local).format("%Y-%m-%d %:z").to_string()).collect();
            let dated = days.len() > 1;
            let when = match recorded.writes.first() {
                Some(&i) if !dated => {
                    let parts = event_parts(app, i);
                    format!(" · {} {}", parts.day, parts.zone)
                }
                Some(_) => " · several days".into(),
                None => String::new(),
            };
            f.render_widget(Paragraph::new(ellipsis(&format!("Recorded changes · {}{when}", recorded_summary(recorded)), width)), heading);
            if recorded.revision != app.model.revision {
                return message(f, "Recorded activity changed; refreshing…".into());
            }
            if recorded.writes.is_empty() {
                let open: Vec<&str> = action_rows(review).iter().skip(1).filter(|row| row.disabled.is_none())
                    .map(|row| if row.label.starts_with("Uncommitted") { "HEAD → work now" } else { "Commits" }).collect();
                let next = match open.as_slice() {
                    [] => String::new(),
                    [one] => format!(" {one} is still available under what to compare."),
                    [a, b, ..] => format!(" {a} and {b} are still available under what to compare."),
                };
                return message(f, format!("No recorded edit to inspect in this view.{next}"));
            }
            let rows: Vec<_> = recorded.writes.iter().enumerate()
                .map(|(pos, &i)| event_list_row(app, i, (recorded.repeats[pos], recorded.call_records[pos]), dated, width.saturating_sub(GUTTER.len())))
                .collect();
            list(f, body, &rows, selected.is_some().then_some(*cursor));
        }
        Page::Patch(patch) => {
            let heading_text = format!(
                "Recorded patch of this event · {} {} {} · {}", patch.heading.day, patch.heading.time, patch.heading.zone, patch.heading.action,
            );
            f.render_widget(Paragraph::new(ellipsis(&heading_text, width)), heading);
            let dim = Style::default().fg(Color::DarkGray);
            let mut about: Vec<Line> = antty::tui::wrap_words(&patch.heading.provenance(), width.max(1)).into_iter().map(Line::from).collect();
            about.extend(antty::tui::wrap_words(&identity(&patch.event), width.max(1)).into_iter().map(|l| Line::styled(l, dim)));
            let [about_area, text_area] = Layout::vertical([Constraint::Length(about.len() as u16), Constraint::Min(0)]).areas(body);
            f.render_widget(Paragraph::new(about), about_area);
            match &patch.patch {
                Ok(text) => {
                    let lines: Vec<_> = text.lines().skip(patch.scroll).take(usize::from(text_area.height)).map(|line| {
                        let style = match line.as_bytes().first() {
                            Some(b'+') => Style::default().fg(Color::Green),
                            Some(b'-') => Style::default().fg(Color::Red),
                            _ => Style::default(),
                        };
                        Line::styled(safe(line), style)
                    }).collect();
                    f.render_widget(Paragraph::new(lines), text_area);
                }
                Err(why) => f.render_widget(
                    Paragraph::new(format!("No patch for this recorded change: {}", safe(why))).wrap(Wrap { trim: true }), text_area,
                ),
            }
        }
        Page::Commits(list_state) => {
            let source = review.target.as_ref().map_or(&ReviewSource::Working, |t| &t.source);
            f.render_widget(Paragraph::new(ellipsis(&commits_heading(list_state, source), width)), heading);
            if let Some(error) = &list_state.error {
                return message(f, format!("Git history unavailable: {}\n\nEnter tries again.", safe(error)));
            }
            let scanned_empty = list_state.commits.is_empty() && list_state.has_more && list_state.pending.is_none();
            if list_state.commits.is_empty() && !scanned_empty {
                return message(f, match (&list_state.anchor, list_state.pending) {
                    (_, Some(_)) => "Loading commits…".into(),
                    (Some(None), _) => "No commits yet".into(),
                    _ => "No commit reachable from this anchor changes this exact path".into(),
                });
            }
            let dim = Style::default().fg(Color::DarkGray);
            let mut notes = vec![Line::styled(ellipsis("exact path only · renames not followed · branch tips are refs, not authors", width), dim)];
            if scanned_empty {
                notes.push(Line::from(ellipsis("No change to this exact path in the commits scanned so far", width)));
            }
            let [note, rows_area] = Layout::vertical([Constraint::Length(notes.len() as u16 + 1), Constraint::Min(0)]).areas(body);
            f.render_widget(Paragraph::new(notes), note);
            let mut rows: Vec<_> = list_state.commits.iter().map(|c| {
                let date = c.committed.map(|t| format!("  {}", t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M %:z"))).unwrap_or_default();
                let reading = if list_state.opening.as_ref().is_some_and(|(_, oid)| *oid == c.oid) { "  · reading parents…" } else { "" };
                let tips = (!c.branches.is_empty())
                    .then(|| format!("local branch tips: {}", c.branches.iter().map(|b| safe(b)).collect::<Vec<_>>().join(", ")));
                ListRow { text: format!("{}{date}  {}{reading}", short(&c.oid), safe(&c.subject)), note: tips, enabled: true }
            }).collect();
            if list_state.has_more {
                rows.push(ListRow::line(if list_state.pending.is_some() { "Loading more commits…" } else { "More commits" }.into()));
            }
            list(f, rows_area, &rows, Some(list_state.selected));
        }
        Page::Parents { commit, parents, selected } => {
            f.render_widget(Paragraph::new(ellipsis(&format!("Choose parent of {}  {}", short(&commit.oid), safe(&commit.subject)), width)), heading);
            let rows: Vec<_> = parents.iter().enumerate()
                .map(|(i, p)| ListRow::line(format!("parent {}  {} → {}", i + 1, p.as_str(), short(&commit.oid)))).collect();
            list(f, body, &rows, Some(*selected));
        }
        Page::Pair(pair) => render_pair(f, heading, body, area.width >= 100, pair),
    }
}

fn kind_name(kind: PathKind) -> &'static str {
    match kind {
        PathKind::Regular => "file",
        PathKind::Directory => "dir",
        PathKind::Symlink => "symlink",
        PathKind::Gitlink => "gitlink",
    }
}

fn render_pair(f: &mut Frame, heading: Rect, body: Rect, wide: bool, page: &PairPage) {
    let pair = match &page.result {
        None => {
            f.render_widget(Paragraph::new("Reading this path…"), heading);
            if let Some(context) = &page.context {
                f.render_widget(Paragraph::new(context.as_str()).wrap(Wrap { trim: true }), body);
            }
            return;
        }
        Some(Err(why)) => {
            f.render_widget(Paragraph::new("Comparison unavailable"), heading);
            let text = format!("{}\n\nq goes back; Enter on the action tries again.", safe(why));
            f.render_widget(Paragraph::new(text).wrap(Wrap { trim: true }), body);
            return;
        }
        Some(Ok(pair)) => pair,
    };
    let note = if page.cursor.patch && pair.content.patch.is_some() {
        "patch · Tab for endpoint text"
    } else if pair.content.patch.is_some() {
        "endpoint text · Tab for patch"
    } else {
        pair.content.patch_note
    };
    let lens = match &page.source {
        FilePairSource::HeadWork => "HEAD → captured work".to_owned(),
        FilePairSource::Commit { commit, .. } => format!("commit {}", short(commit)),
    };
    f.render_widget(Paragraph::new(format!("{lens} · {} · {note}", status_text(pair))).bold(), heading);
    let width = usize::from(body.width).max(1);
    let mut headings: Vec<Line> = page.context.iter().flat_map(|context| antty::tui::wrap_words(context, width)).map(Line::from).collect();
    // Kind and mode only when they are part of the answer; an absent side always says so.
    let typed = matches!(&pair.status, FileStatus::Changed(changes) if changes.iter().any(|c| matches!(c, DriftKind::Mode | DriftKind::Type)));
    headings.extend([0, 1].map(|i| {
        let variant = match pair.entries[i].as_ref() {
            None => ": absent".to_owned(),
            Some(entry) if typed => format!(": {}", variant_title(Some(entry))),
            Some(_) => String::new(),
        };
        Line::from(format!(
            "{} {} {}{variant}",
            if page.cursor.side == i { '>' } else { ' ' },
            if i == 0 { 'A' } else { 'B' },
            endpoint_label(&pair.endpoints[i], i),
        ))
    }));
    let [head, text] = Layout::vertical([Constraint::Length(headings.len() as u16), Constraint::Min(0)]).areas(body);
    f.render_widget(Paragraph::new(headings), head);
    render_text(f, text, wide, page.cursor, &pair_text(pair));
}
