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
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, HighlightSpacing, List, ListItem, ListState, Paragraph, Wrap};

use super::compare::{
    PairCursor, PairText, ellipsis, kind, path_name, render_text, safe, selection, text_len, variant_title,
};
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
pub const HEAD_WORK_SCOPE: &str = "HEAD against one read of this path, not the history between";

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
    Pinned {
        label: String,
        commit: Oid,
    },
    /// `:history`: the instant, the commit it needs and the context recorded there.
    Historical {
        at: Ts,
        head: BaseNeed,
        context: EventContext,
    },
}

/// The working checkout's live HEAD, read once when the checkout is chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadFact {
    Pending(u64),
    Known(Result<HeadState, String>),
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
    /// Positions in `writes`: one group per tool call (all its records on this path), one per
    /// record without a call; ordered by their newest record.
    pub groups: Vec<Vec<usize>>,
    /// Groups that are tool calls, watcher receipts, or neither.
    pub calls: usize,
    pub watcher: usize,
    pub other: usize,
    pub reads: Vec<usize>,
    pub revision: u64,
}

impl Recorded {
    pub fn collect(
        model: &Model,
        projection: &ActivityProjection,
        tree: &Tree,
        origin: &NodeKey,
        root: usize,
        rel: &std::path::Path,
    ) -> Self {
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
        // One tool call can leave several records on a path (a move and its write): one group.
        let mut calls: Vec<((usize, &str), usize)> = Vec::new();
        for (pos, &i) in recorded.writes.iter().enumerate() {
            let e = &model.events[i];
            let call = e.tool_call_id.as_deref().map(|call| (e.who.0, call));
            match call.and_then(|key| calls.iter().find(|(k, _)| *k == key)) {
                Some(&(_, group)) => recorded.groups[group].push(pos),
                None => {
                    if let Some(key) = call {
                        calls.push((key, recorded.groups.len()));
                    }
                    recorded.groups.push(vec![pos]);
                }
            }
        }
        for group in &recorded.groups {
            let e = &model.events[recorded.writes[group[0]]];
            match (&e.tool_call_id, &e.source) {
                (Some(_), _) => recorded.calls += 1,
                (None, TouchSource::Watcher) => recorded.watcher += 1,
                (None, _) => recorded.other += 1,
            }
        }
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

    /// The group holding the write at `pos`.
    pub fn group_of(&self, pos: usize) -> Option<usize> {
        self.groups.iter().position(|group| group.contains(&pos))
    }

    /// The identity that selects a group: its newest record's.
    pub fn lead(&self, group: usize) -> Option<&ObsKey> {
        self.groups.get(group).map(|records| &self.keys[records[0]])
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
    pub wrap: bool,
    /// The strip as it was when the patch opened: its time range and every mark, the selected
    /// one included, so nothing on it moves or disappears while the patch is read.
    pub range: Option<(Ts, Ts)>,
    pub marks: Vec<Mark>,
    /// The recorded events when the patch opened; arrivals since are counted, not drawn.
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
            // One shown text is A's.
            Some(Ok(pair)) if one_text(pair) => text_len(PairCursor { side: 0, ..self.cursor }, &pair_text(pair)),
            Some(Ok(pair)) => text_len(self.cursor, &pair_text(pair)),
            _ => 0,
        }
    }
}

/// The pair shows one text: identical sides, or a work side that was never captured.
pub fn one_text(pair: &FilePair) -> bool {
    matches!(pair.status, FileStatus::Identical | FileStatus::OutsideCapture(_))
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
    Checkouts {
        choices: Vec<CheckoutChoice>,
        selected: usize,
    },
    Actions {
        selected: usize,
    },
    /// Groups of recorded writes; `selected` is the chosen group's lead record.
    Recorded {
        cursor: usize,
        selected: Option<ObsKey>,
    },
    /// The records one tool call left on the path, found again by the group's `lead`.
    Call {
        lead: ObsKey,
        cursor: usize,
        selected: Option<ObsKey>,
    },
    Patch(Box<RecordedPatch>),
    Commits(CommitList),
    Parents {
        commit: FileCommit,
        parents: Vec<Oid>,
        selected: usize,
    },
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
/// selection so `q` returns to exactly the previous choice. After the menu, `pages` holds the
/// active answer's pages; the other answers wait in `parked` exactly as they were left.
pub struct FileReview {
    pub origin: NodeKey,
    pub rel: PathBuf,
    pub kind: PathKind,
    pub target: Option<ReviewTarget>,
    /// Only for a working checkout; pinned trees and history name their own commit.
    pub head: Option<HeadFact>,
    /// The first HEAD read; a later read that differs marks the checkout line.
    pub opened_head: Option<HeadState>,
    pub recorded: Recorded,
    pub pages: Vec<Page>,
    /// Pages of the answers not on screen, by answer: recorded, disk vs HEAD, commits.
    pub parked: [Vec<Page>; 3],
    /// The answer whose pages follow the menu in `pages`.
    pub active: Option<usize>,
}

impl FileReview {
    /// Where the menu sits in `pages`, once a checkout is chosen.
    pub fn menu_at(&self) -> Option<usize> {
        self.pages.iter().position(|page| matches!(page, Page::Actions { .. }))
    }

    /// An answer's pages as they stand: on screen after the menu, or parked.
    pub fn answer(&self, lens: usize) -> &[Page] {
        match self.menu_at() {
            Some(menu) if self.active == Some(lens) => &self.pages[menu + 1..],
            _ => &self.parked[lens],
        }
    }

    /// Adds `page` to answer `lens`, on screen or parked: a reply may land in either.
    pub fn push(&mut self, lens: usize, page: Page) {
        if self.active == Some(lens) { self.pages.push(page) } else { self.parked[lens].push(page) }
    }

    /// Every page, on screen or parked.
    pub fn all_pages(&self) -> impl Iterator<Item = &Page> {
        self.pages.iter().chain(self.parked.iter().flatten())
    }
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
        HeadState::Symbolic { full_ref, commit: Some(c) } => {
            format!("HEAD {} @ {}", super::history::display_ref(full_ref), short(c))
        }
        HeadState::Symbolic { full_ref, commit: None } => {
            format!("unborn HEAD {}", super::history::display_ref(full_ref))
        }
        HeadState::Detached(c) => format!("detached HEAD @ {}", short(c)),
        HeadState::NonGit => "not a Git checkout".into(),
    }
}

/// Local date, time and UTC offset: every clock on these pages can be compared across days and zones.
fn date_time(t: Ts) -> String {
    t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S UTC%:z").to_string()
}

/// The second header line: which checkout, and its HEAD or the tree it shows. It carries no
/// clock: each result carries its own.
fn facts(app: &AppRef, review: &FileReview) -> Option<String> {
    let target = review.target.as_ref()?;
    let state = match &target.source {
        ReviewSource::Working => match &review.head {
            Some(HeadFact::Known(Ok(head))) if review.opened_head.as_ref().is_some_and(|first| first != head) => {
                format!("{} · moved since opened", head_label(head))
            }
            Some(HeadFact::Known(Ok(head))) => format!("{} · read when opened", head_label(head)),
            Some(HeadFact::Pending(_)) => "reading HEAD…".into(),
            Some(HeadFact::Known(Err(_))) | None => "HEAD unavailable".into(),
        },
        ReviewSource::Pinned { label, commit } => format!("pinned tree {} @ {}", safe(label), short(commit)),
        ReviewSource::Historical { at, context, .. } => {
            let head = match context {
                EventContext::Observed(id) => {
                    app.model.context_history.contexts.get(id).map(|c| format!("recorded {}", head_label(&c.head)))
                }
                _ => None,
            };
            format!("history at {} · {}", date_time(*at), head.as_deref().unwrap_or("no recorded HEAD"))
        }
    };
    Some(format!("checkout {} · {state}", root_label(app, target.root)))
}

/// Records that appeared since `patch` opened: counted beside its frozen strip, never drawn on it.
fn arrivals(app: &AppRef, review: &FileReview, patch: &RecordedPatch) -> Option<String> {
    match review.recorded.members(app.model).iter().filter(|key| !patch.members.contains(key)).count() {
        0 => None,
        1 => Some("1 new record since opened".into()),
        n => Some(format!("{n} new records since opened")),
    }
}

/// Which recorded activity the review can see: the session, scope and action filters in force.
fn view_label(app: &AppRef) -> String {
    let model = app.model;
    let sessions = match model.session_filter.len() {
        0 => "all sessions".to_owned(),
        1 => model
            .session_filter
            .iter()
            .next()
            .and_then(|&s| model.sessions.get(s))
            .filter(|s| !s.title.is_empty())
            .map_or_else(|| "1 session".to_owned(), |s| format!("session {}", safe(&s.title))),
        n => format!("{n} of {} sessions", model.sessions.len()),
    };
    let mut parts = vec![sessions];
    if !matches!(app.spec.activity, antty::projection::ActivityScope::All) {
        parts.push(format!("scope {}", super::status::scope_label(app, &app.spec.activity)));
    }
    if let Some(actions) = super::status::filter_label(app) {
        parts.push(format!("actions {actions} (F)"));
    }
    parts.join(" · ")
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
        ReviewSource::Historical { head: BaseNeed::Commit(commit), .. } => {
            Ok(format!("recorded HEAD @ {}", short(commit)))
        }
        ReviewSource::Historical { head: BaseNeed::Unborn, .. } => Err("No commits yet"),
        ReviewSource::Historical { head: BaseNeed::Unavailable, .. } => Err("No recorded HEAD at this instant"),
    }
}

/// The recorded writes in units that mean what they say: a tool call is one change however
/// many records it left; a watcher receipt is not an edit by anyone in particular.
fn write_summary(recorded: &Recorded) -> Vec<String> {
    [
        (recorded.calls, "tool call", "tool calls"),
        (recorded.watcher, "watcher change", "watcher changes"),
        (recorded.other, "other record", "other records"),
    ]
    .into_iter()
    .filter(|(n, ..)| *n > 0)
    .map(|(n, one, many)| format!("{n} {}", if n == 1 { one } else { many }))
    .collect()
}

fn recorded_summary(recorded: &Recorded) -> String {
    if recorded.writes.is_empty() {
        return if recorded.reads.is_empty() {
            "No recorded activity in this scope".into()
        } else {
            "Read only in this scope · no recorded edit".into()
        };
    }
    let mut parts = write_summary(recorded);
    let reads = recorded.reads.len();
    parts.push(format!("{reads} {}", if reads == 1 { "read" } else { "reads" }));
    parts.join(" · ")
}

/// For Git answers: the recorded edits, the view they come from, and the newest one, so
/// `unchanged` is read beside them rather than instead of them.
fn recorded_line(app: &AppRef, recorded: &Recorded) -> Option<String> {
    let newest = *recorded.writes.first()?;
    let branch = event_branch(app, newest).map(|b| format!(" on branch {}", safe(&b))).unwrap_or_default();
    let at = super::history::hms(app.model.events[newest].end);
    Some(format!("Recorded edits ({}): {} · latest {at}{branch}", view_label(app), write_summary(recorded).join(" · ")))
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
        (Some(AttributionEvidence::WindowMatched), _) => {
            (safe(&model.participants[e.who.0].label), Attribution::Window)
        }
        (Some(AttributionEvidence::TransitionUncertain), _) => {
            ("author uncertain (checkout was switching)".into(), Attribution::None)
        }
        (Some(AttributionEvidence::PossibleDuplicate), _) => {
            ("author uncertain (possible duplicate)".into(), Attribution::None)
        }
        (Some(AttributionEvidence::AuthorUnavailable), _) => {
            ("author unavailable (log missing)".into(), Attribution::None)
        }
        (Some(AttributionEvidence::Unattributed) | None, TouchSource::Watcher) => {
            ("unattributed watcher change".into(), Attribution::None)
        }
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
            source: "What did the sessions or the watcher record for this file?".into(),
            disabled: None,
        },
        ActionRow {
            label: "Uncommitted changes · HEAD → work now".into(),
            source: "Does this file on disk differ from HEAD now? One read; not session history".into(),
            disabled: historical.then_some("history shows a past instant; the live disk is not evidence for it"),
        },
        ActionRow {
            label: "Commits affecting this path".into(),
            source: anchor.as_ref().map_or_else(|_| String::new(), |anchor| {
                format!("What changed this exact path in history from {anchor}? Renames not followed; not proof of authorship")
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
    /// The tool call that recorded it, for matching against logs.
    call: Option<String>,
    branch: Option<String>,
    intent: &'static str,
}

impl EventParts {
    fn what(&self) -> String {
        format!("{}  {}", self.time, self.action)
    }

    /// List form: `agent (omp · Extract auth) · call w-main · branch main`.
    fn who(&self) -> String {
        let origin: Vec<&str> = self.harness.into_iter().chain(self.session.as_deref()).collect();
        let origin = if origin.is_empty() { String::new() } else { format!(" ({})", origin.join(" · ")) };
        let window = if self.attribution == Attribution::Window { " · matched by tool-call window" } else { "" };
        let call = self.call.as_ref().map(|c| format!(" · call {c}")).unwrap_or_default();
        let branch = self.branch.as_ref().map(|b| format!(" · branch {b}")).unwrap_or_default();
        format!("{}{origin}{window}{call}{branch}{}", self.author, self.intent)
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
        time,
        action,
        day: local.format("%Y-%m-%d").to_string(),
        zone: local.format("UTC%:z").to_string(),
        author,
        attribution,
        harness,
        session: session_title(app.model, e),
        call: e.tool_call_id.as_deref().map(safe),
        branch,
        intent,
    }
}

/// Where a recorded event came from, for someone matching it against logs: the watcher's
/// observation, or the transcript's tool call and log file.
fn identity(key: &ObsKey) -> String {
    match key {
        ObsKey::Observation { observer, seq } => {
            format!("watcher observation {} #{seq}", &observer.simple().to_string()[..8])
        }
        ObsKey::Transcript { log, call, .. } => {
            let call = call.as_ref().map_or_else(|| "no tool call id".to_owned(), |c| format!("tool call {}", safe(c)));
            let log = log
                .as_ref()
                .map_or_else(|| "log unknown".to_owned(), |l| format!("log {}", safe(&l.display().to_string())));
            format!("{call} · {log}")
        }
    }
}

/// One list row for a group of recorded writes, the lead's time with the actions of every
/// record (`move + write`); who and where go on a second line when it does not fit.
/// `dated` prefixes the month and day when the list spans several days.
fn group_list_row(app: &AppRef, recorded: &Recorded, group: &[usize], dated: bool, width: usize) -> ListRow {
    use unicode_width::UnicodeWidthStr;
    let parts = event_parts(app, recorded.writes[group[0]]);
    let action = if group.len() == 1 {
        parts.action.clone()
    } else {
        let mut kinds: Vec<String> = Vec::new();
        for &pos in group {
            let kind = super::detail::event_kind_label(&app.model.events[recorded.writes[pos]]).into_owned();
            if !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        kinds.join(" + ")
    };
    let day = if dated { format!("{} ", &parts.day[5..]) } else { String::new() };
    let what = format!("{day}{}  {action}", parts.time);
    let who = parts.who();
    let whole = format!("{what}  {who}");
    if whole.width() <= width {
        ListRow::line(whole)
    } else {
        ListRow { text: what, note: Some(who), enabled: true, plain: false }
    }
}

/// The write a call page's `lead` names, and its group.
fn call_group<'a>(recorded: &'a Recorded, lead: &ObsKey) -> Option<&'a [usize]> {
    recorded.find(lead).and_then(|pos| recorded.group_of(pos)).map(|group| recorded.groups[group].as_slice())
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
    if matches!(review.pages.last(), Some(Page::Actions { .. })) {
        crumbs.push("What to compare".into());
    }
    crumbs.extend(review.pages.iter().filter_map(|page| page_crumb(review, page)));
    crumbs
}

/// What one page shows, as a crumb; the checkout choice and the menu are named elsewhere.
fn page_crumb(review: &FileReview, page: &Page) -> Option<String> {
    Some(match page {
        Page::Checkouts { .. } | Page::Actions { .. } => return None,
        Page::Recorded { .. } => "Recorded changes".into(),
        Page::Call { lead, .. } => match (call_group(&review.recorded, lead), lead) {
            (Some(group), ObsKey::Transcript { call: Some(call), .. }) => {
                format!("{} ({} records)", safe(call), group.len())
            }
            _ => "tool call".into(),
        },
        Page::Patch(patch) => patch.crumb.clone(),
        Page::Commits(_) => "Commits".into(),
        Page::Parents { commit, .. } => format!("{} parents", short(&commit.oid)),
        Page::Pair(pair) => match &pair.source {
            FilePairSource::HeadWork => "HEAD → captured work".into(),
            FilePairSource::Commit { commit, parent: Some(parent) } => format!("{} → {}", short(parent), short(commit)),
            FilePairSource::Commit { commit, parent: None } => format!("root {}", short(commit)),
        },
    })
}

/// The three answers by number, full and short.
const ANSWERS: [(&str, &str); 3] = [("Recorded", "Rec"), ("Disk vs HEAD", "Disk"), ("Commits", "Git")];

/// Where answer `lens` stands: where it was left (`› 10:14:00 write`), its verdict once read
/// (`same 11:59`), or `not read`; never a read of its own.
fn answer_state(review: &FileReview, rows: &[ActionRow], lens: usize) -> String {
    if rows[lens].disabled.is_some() {
        return "n/a".into();
    }
    let pages = review.answer(lens);
    if let [_, .., last] = pages {
        return format!("› {}", page_crumb(review, last).unwrap_or_default());
    }
    let plural = |n: usize, one: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") };
    match (lens, pages.first()) {
        (0, _) if review.recorded.writes.is_empty() => {
            if review.recorded.reads.is_empty() {
                "none".into()
            } else {
                "reads only".into()
            }
        }
        (0, _) => plural(review.recorded.groups.len(), "change"),
        (_, None) => "not read".into(),
        (_, Some(Page::Pair(pair))) => match &pair.result {
            None => "reading…".into(),
            Some(Err(_)) => "failed".into(),
            Some(Ok(found)) => {
                let verdict = match &found.status {
                    FileStatus::Identical => "same",
                    FileStatus::Changed(_) => "changed",
                    FileStatus::Added => "added",
                    FileStatus::Deleted => "deleted",
                    FileStatus::AbsentBoth => "absent at both",
                    FileStatus::Directories => "directory",
                    FileStatus::OutsideCapture(_) => "not captured",
                };
                match &found.endpoints[1] {
                    FileEndpoint::Work { captured_at } => {
                        format!("{verdict} {}", captured_at.with_timezone(&chrono::Local).format("%H:%M"))
                    }
                    _ => verdict.into(),
                }
            }
        },
        (_, Some(Page::Commits(list))) => match (&list.error, list.pending) {
            (Some(_), _) => "failed".into(),
            (None, Some(_)) if list.commits.is_empty() => "reading…".into(),
            _ if list.commits.is_empty() && !list.has_more => "none".into(),
            _ => format!("{}{}", plural(list.commits.len(), "commit"), if list.has_more { "+" } else { "" }),
        },
        _ => String::new(),
    }
}

/// `[1 Recorded › 10:14:00 write]  2 Disk vs HEAD · same 11:59  3 Commits · not read`: every
/// answer, the active one in the selection style. The others' numbers are bold and underlined
/// so they read as keys without a colour, which stays free for branches. Narrow, labels
/// shorten, then states go.
fn answer_line(review: &FileReview, width: usize) -> Line<'static> {
    use unicode_width::UnicodeWidthStr;
    let rows = action_rows(review);
    let states: Vec<String> = (0..3).map(|lens| answer_state(review, &rows, lens)).collect();
    let entries = |short: bool, stated: bool| -> Vec<String> {
        (0..3)
            .map(|lens| {
                let label = if short { ANSWERS[lens].1 } else { ANSWERS[lens].0 };
                let state = &states[lens];
                let text = match (stated || review.active == Some(lens), state.starts_with('›')) {
                    (false, _) => format!("{} {label}", lens + 1),
                    (true, true) => format!("{} {label} {state}", lens + 1),
                    (true, false) => format!("{} {label} · {state}", lens + 1),
                };
                if review.active == Some(lens) { format!("[{text}]") } else { format!(" {text} ") }
            })
            .collect()
    };
    let fits = |entries: &[String]| entries.iter().map(|e| e.width()).sum::<usize>() + 2 * (entries.len() - 1) <= width;
    let chosen = [(false, true), (true, true), (true, false)]
        .into_iter()
        .map(|(short, stated)| entries(short, stated))
        .find(|candidate| fits(candidate))
        .unwrap_or_else(|| entries(true, false));
    let key = Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    let mut spans = Vec::with_capacity(11);
    for (lens, entry) in chosen.into_iter().enumerate() {
        if lens > 0 {
            spans.push(Span::raw("  "));
        }
        if review.active == Some(lens) {
            spans.push(Span::styled(entry, selection()));
        } else {
            // Inactive entries are ` N label… `; the digit is the second character.
            spans.push(Span::raw(entry[..1].to_owned()));
            spans.push(Span::styled(entry[1..2].to_owned(), key));
            spans.push(Span::raw(entry[2..].to_owned()));
        }
    }
    Line::from(spans)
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
/// Same width as `STRIP_LABEL`: an open patch's strip says it no longer follows the records.
const FROZEN_LABEL: &str = "Frozen  ";
/// Plot cells the legend may never squeeze out of a single-line strip.
const INLINE_CELLS: usize = 24;
const MIN_CELLS: usize = 12;
/// Room the selected event's name keeps in the legend, so the plot does not move with it.
const SELECTED_WIDTH: usize = 22;
/// Narrower than 113 terminal columns (the frame takes two), pages whose answer comes from Git
/// give the strip's row to the answer.
const GIT_STRIP_MIN_WIDTH: usize = 113 - 2;
/// Every glyph the strip can draw besides `▲`, in legend order. `○` and `░` keep the
/// timeline's `?` for an unassigned branch: here the question is the author.
const GLYPHS: [(char, &str); 5] = [
    ('█', "edit"),
    ('○', "author unknown"),
    ('░', "checkout switching"),
    ('r', "read, counted only"),
    ('+', "several records"),
];

/// One recorded event as the strip draws it, independent of the model so an open patch can
/// keep its strip exactly as it opened, lane colour included.
#[derive(Debug, Clone)]
pub struct Mark {
    end: Ts,
    /// Strength (the strongest wins a shared cell) and glyph.
    glyph: (u8, char),
    /// Its tool call, so a call's records count as one change.
    change: Option<(usize, String)>,
    /// Its branch's lane colour when the marks were taken.
    hue: Option<Color>,
    marked: bool,
}

/// The marks of this file's recorded events, `marked` (an index into the model's events) as the
/// selected one.
pub fn strip_marks(app: &AppRef, review: &FileReview, marked: Option<usize>) -> Vec<Mark> {
    let recorded = &review.recorded;
    recorded
        .writes
        .iter()
        .chain(&recorded.reads)
        .map(|&i| {
            let e = &app.model.events[i];
            let glyph = match (e.kind, author(app.model, e).1) {
                (TouchKind::Read, _) => (1, 'r'),
                (TouchKind::Write, Attribution::None)
                    if e.observation
                        .as_ref()
                        .is_some_and(|o| o.attribution == AttributionEvidence::TransitionUncertain) =>
                {
                    (2, '░')
                }
                (TouchKind::Write, Attribution::None) => (2, '○'),
                (TouchKind::Write, _) => (3, '█'),
            };
            let change = e.tool_call_id.clone().map(|call| (e.who.0, call));
            let hue = event_branch(app, i).map(|branch| branch_hue(app, review, &branch));
            Mark { end: e.end, glyph, change, hue, marked: Some(i) == marked }
        })
        .collect()
}

/// The name of the branch an event was observed on, when that is known.
fn event_branch(app: &AppRef, i: usize) -> Option<String> {
    match app.branches.evidence(app.model, i) {
        antty::branches::BoundsEvidence::Observed(c) => antty::branches::local_branch(c).map(str::to_owned),
        _ => None,
    }
}

/// The colour a branch has on the timeline's lanes.
fn branch_hue(app: &AppRef, review: &FileReview, name: &str) -> Color {
    let root = review.target.as_ref().map(|t| t.root).filter(|_| app.ui.files_view == antty::tree::FilesView::Separate);
    super::gantt_pane::branch_color(app, name, root)
}

/// `text` with each branch name — after `branch `, in `HEAD <name> @`, or in a
/// `branches: a, b` list — in its timeline lane colour; everything else in `base`.
fn paint(app: &AppRef, review: &FileReview, text: &str, base: Style) -> Line<'static> {
    let mut spans = Vec::new();
    let mut rest = text;
    while let Some((at, marker)) = ["branch ", "HEAD ", "branches: "]
        .into_iter()
        .filter_map(|m| rest.find(m).map(|at| (at, m)))
        .min_by_key(|&(at, _)| at)
    {
        let start = at + marker.len();
        spans.push(Span::styled(rest[..start].to_owned(), base));
        rest = &rest[start..];
        loop {
            let end = rest.find([' ', ',', ')']).unwrap_or(rest.len());
            let name = &rest[..end];
            let branch = !name.is_empty() && (marker != "HEAD " || rest[end..].starts_with(" @ "));
            spans.push(Span::styled(
                name.to_owned(),
                if branch { base.fg(branch_hue(app, review, name)) } else { base },
            ));
            rest = &rest[end..];
            match rest.strip_prefix(", ") {
                Some(next) if marker == "branches: " => {
                    spans.push(Span::styled(", ".to_owned(), base));
                    rest = next;
                }
                _ => break,
            }
        }
    }
    spans.push(Span::styled(rest.to_owned(), base));
    Line::from(spans)
}

/// This file's recorded activity in the reviewed checkout on its own time scale over `range`,
/// each mark at its completion in its branch's lane colour, the `selected` one as `▲`. `label`
/// says whether it follows the records (`Recorded`) or stays as a patch opened (`Frozen`), and
/// `news` (records since) leads the legend in full brightness. The legend names the dates, zone
/// and selected event, and explains only glyphs the strip shows; the plot's width never depends
/// on it. Glyphs carry every meaning; `faded` dims the strip, without a legend, on pages whose
/// answer comes from Git, and drops it below `GIT_STRIP_MIN_WIDTH`.
fn strip(
    marks: &[Mark],
    range: Option<(Ts, Ts)>,
    label: &str,
    selected: Option<String>,
    news: Option<String>,
    faded: bool,
    width: usize,
) -> Vec<Line<'static>> {
    use unicode_width::UnicodeWidthStr;
    let style = if faded { Style::default().fg(Color::DarkGray) } else { Style::default() };
    if faded && width < GIT_STRIP_MIN_WIDTH {
        return Vec::new();
    }
    let Some((first, last)) = range else {
        return if faded {
            Vec::new()
        } else {
            vec![Line::styled(ellipsis(&format!("{label}  no recorded activity in this view"), width), style)]
        };
    };
    let (from_day, to_day) = (first.with_timezone(&chrono::Local), last.with_timezone(&chrono::Local));
    let dates = if from_day.date_naive() == to_day.date_naive() {
        to_day.format("%Y-%m-%d UTC%:z").to_string()
    } else {
        format!("{} → {}", from_day.format("%Y-%m-%d"), to_day.format("%m-%d UTC%:z"))
    };
    // Room for the longest legend, so the plot never resizes with what it shows.
    let reserved = dates.width() + 3 + SELECTED_WIDTH + GLYPHS.iter().map(|(_, name)| 5 + name.width()).sum::<usize>();
    let inline = width >= STRIP_LABEL.len() + 2 + 8 + 1 + INLINE_CELLS + 1 + 8 + 3 + reserved;
    let hm = |t: Ts| t.with_timezone(&chrono::Local).format("%H:%M").to_string();
    // Narrow: the dates ride on the plot line, so the legend line has room for every glyph.
    let tail = if inline { 3 + reserved } else { 3 + dates.width() };
    let room =
        |from: &str, to: &str| width.saturating_sub(STRIP_LABEL.len() + 2 + from.width() + 1 + 1 + to.width() + tail);
    let (from, to) = [(super::history::hms(first), super::history::hms(last)), (hm(first), hm(last))]
        .into_iter()
        .find(|(from, to)| room(from, to) >= MIN_CELLS)
        .unwrap_or_else(|| (hm(first), hm(last)));
    let cells = room(&from, &to);
    if cells < MIN_CELLS {
        return vec![Line::styled(ellipsis(&format!("{label}  {from}–{to}"), width), style)];
    }
    let span = (last - first).num_milliseconds();
    let column = |t: Ts| {
        if span == 0 {
            cells / 2
        } else {
            (((t - first).num_milliseconds() as f64 / span as f64) * (cells - 1) as f64).round() as usize
        }
    };
    // Per cell: the changes there (records of one tool call are one change), the strongest
    // mark, and whether the selected one is there.
    type Cell<'a> = (Vec<Option<(usize, &'a str)>>, Option<&'a Mark>, bool);
    let mut row: Vec<Cell> = vec![(Vec::new(), None, false); cells];
    for mark in marks.iter().filter(|mark| (first..=last).contains(&mark.end)) {
        let cell = &mut row[column(mark.end).min(cells - 1)];
        let change = mark.change.as_ref().map(|(who, call)| (*who, call.as_str()));
        if change.is_none() || !cell.0.contains(&change) {
            cell.0.push(change);
        }
        if mark.marked || (!cell.2 && cell.1.is_none_or(|strongest| mark.glyph > strongest.glyph)) {
            cell.1 = Some(mark);
        }
        cell.2 |= mark.marked;
    }
    let mut shown = String::new();
    let mut spans = vec![Span::styled(format!("{label}  {from} "), style)];
    spans.extend(row.into_iter().map(|(changes, mark, marked)| {
        let glyph = match (marked, changes.len(), mark) {
            (true, ..) => '▲',
            (_, 2.., _) => '+',
            (_, _, Some(mark)) => mark.glyph.1,
            _ => '·',
        };
        shown.push(glyph);
        if let Some(mark) = mark.filter(|_| marked) {
            shown.push(mark.glyph.1);
        }
        // The cell takes its mark's lane colour; dimmed pages and unknown branches stay plain.
        // Never bold: terminals that brighten bold text would shift the hue to another lane's.
        let hue = mark.filter(|_| !faded).and_then(|m| m.hue);
        Span::styled(glyph.to_string(), hue.map_or(style, |hue| Style::default().fg(hue)))
    }));
    // `▲` is explained only when something is selected.
    let mut legend: Vec<String> = selected
        .filter(|_| shown.contains('▲'))
        .map(|s| ellipsis(&format!("▲ {s}"), SELECTED_WIDTH))
        .into_iter()
        .collect();
    legend.extend(
        GLYPHS.iter().filter(|(glyph, _)| shown.contains(*glyph)).map(|(glyph, name)| format!("{glyph} {name}")),
    );
    let dim = Style::default().fg(Color::DarkGray);
    let news = news.filter(|_| !faded).map(|news| Span::styled(format!("{news} · "), Style::default()));
    if inline {
        // Git pages keep the plot where Recorded pages draw it, without the legend.
        if faded {
            spans.push(Span::styled(format!(" {to}"), style));
        } else {
            spans.push(Span::styled(format!(" {to}   "), style));
            spans.extend(news);
            spans.push(Span::styled(format!("{dates} · {}", legend.join(" · ")), style));
        }
        return vec![Line::from(spans)];
    }
    spans.push(Span::styled(format!(" {to} · {dates}"), style));
    if faded {
        return vec![Line::from(spans)];
    }
    // The count of records since opening comes first, so a narrow legend gives up glyphs instead.
    let lead = news.as_ref().map_or(0, |news| unicode_width::UnicodeWidthStr::width(news.content.as_ref()));
    let key = Span::styled(ellipsis(&legend.join(" · "), width.saturating_sub(lead)), dim);
    vec![Line::from(spans), Line::from(news.into_iter().chain([key]).collect::<Vec<_>>())]
}

/// The recorded event the current page points at: the highlighted write, or the opened patch.
fn marked_event(review: &FileReview) -> Option<usize> {
    let recorded = &review.recorded;
    match review.pages.last()? {
        Page::Recorded { cursor, selected: Some(_) } => {
            recorded.groups.get(*cursor).map(|group| recorded.writes[group[0]])
        }
        Page::Call { selected: Some(key), .. } => recorded.find(key).map(|pos| recorded.writes[pos]),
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
            changes
                .iter()
                .map(|change| match (change, a, b) {
                    (DriftKind::Content, ..) => "content changed".into(),
                    (DriftKind::Mode, Some(a), Some(b)) => format!("mode {:06o} → {:06o}", a.mode, b.mode),
                    (DriftKind::Type, Some(a), Some(b)) => format!("{} → {}", kind(a), kind(b)),
                    (DriftKind::UnknownContent, ..) => "content unknown".into(),
                    _ => String::new(),
                })
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ")
        }
    }
}

/// Where the listed history starts: the HEAD the first page resolved, else the source's anchor.
fn history_from(list: &CommitList, source: &ReviewSource) -> String {
    match (&list.anchor, &list.head) {
        (Some(Some(oid)), Some(HeadState::Symbolic { full_ref, .. })) => {
            format!("HEAD {} @ {}", super::history::display_ref(full_ref), short(oid))
        }
        (Some(Some(oid)), Some(HeadState::Detached(_))) => format!("detached HEAD @ {}", short(oid)),
        _ => history_anchor(source).unwrap_or_default(),
    }
}

fn commits_heading(list: &CommitList, source: &ReviewSource) -> String {
    format!("Git history · reachable from {}", history_from(list, source))
}

/// `Subject: A: auth in src · committed 2026-01-01 09:00:00 UTC+00:00`: the commit as Git records it.
pub fn commit_summary(commit: &FileCommit) -> String {
    match commit.committed {
        Some(at) => format!("Subject: {} · committed {}", safe(&commit.subject), date_time(at)),
        None => format!("Subject: {}", safe(&commit.subject)),
    }
}

/// The commit's own facts, and the history it was found in when that is not the HEAD the
/// header already names.
pub fn commit_context(
    list: &CommitList,
    source: &ReviewSource,
    commit: &FileCommit,
    header: Option<&HeadState>,
) -> String {
    let from = history_from(list, source);
    if header.is_some_and(|head| head_label(head) == from) {
        commit_summary(commit)
    } else {
        format!("{} · in history from {from}", commit_summary(commit))
    }
}

/// The keys that work on this page, with `q` naming the page it returns to. Too wide for
/// `width`, it gives up the least needed keys first; `q` and `?` always stay.
fn footer(review: &FileReview, page: &Page, width: usize) -> String {
    use unicode_width::UnicodeWidthStr;
    let back = match review.pages.len().checked_sub(2).map(|i| &review.pages[i]) {
        None => "FILES",
        Some(Page::Checkouts { .. }) => "checkouts",
        Some(Page::Actions { .. }) => "what to compare",
        Some(Page::Recorded { .. }) => "recorded changes",
        Some(Page::Call { .. }) => "tool call",
        Some(Page::Commits(_)) => "commits",
        Some(Page::Parents { .. }) => "parents",
        Some(Page::Patch(_) | Page::Pair(_)) => "previous page",
    };
    let keys = match page {
        Page::Checkouts { .. } => vec!["Enter choose checkout"],
        Page::Actions { .. } => vec!["Enter open"],
        Page::Recorded { .. } if review.recorded.writes.is_empty() => vec![],
        Page::Recorded { selected: None, .. } | Page::Call { selected: None, .. } => vec!["j/k select"],
        Page::Recorded { .. } => vec!["Enter inspect"],
        // A record may have no patch; opening it says why.
        Page::Call { .. } => vec!["Enter open record"],
        Page::Commits(list) if list.error.is_some() => vec!["Enter try again"],
        Page::Commits(list) if list.pending.is_some() || list.opening.is_some() || list.rows() == 0 => vec![],
        Page::Commits(list) if list.selected >= list.commits.len() => vec!["Enter load more commits"],
        Page::Commits(_) => vec!["Enter open change"],
        Page::Parents { .. } => vec!["Enter compare"],
        Page::Patch(patch) if patch.patch.is_ok() => vec!["j/k scroll", "w wrap", "D delta"],
        Page::Patch(_) => vec![],
        Page::Pair(pair) if matches!(pair.result, Some(Err(_))) => vec!["Enter try again"],
        Page::Pair(pair) if pair.result.is_none() => vec![],
        Page::Pair(pair) => {
            let patch = pair.patch().is_some();
            let mut keys = vec!["j/k scroll"];
            // One shown text: there is no side to switch to.
            let one_text = matches!(&pair.result, Some(Ok(found)) if one_text(found));
            if !(patch && pair.cursor.patch) && !one_text {
                keys.push("h/l side");
            }
            match (patch, pair.cursor.patch) {
                (true, true) => keys.push("Tab text"),
                (true, false) => keys.push("Tab patch"),
                _ => {}
            }
            keys.push("w wrap");
            if patch {
                keys.push("D delta");
            }
            keys
        }
    };
    let back = format!("q back to {back}");
    // (text, kept however narrow)
    let mut all: Vec<(&str, bool)> = Vec::with_capacity(keys.len() + 3);
    // Enter leads on lists; on readers the way back does.
    let reader = matches!(page, Page::Patch(_) | Page::Pair(_));
    if reader {
        all.push((&back, true));
        all.extend(keys.into_iter().map(|key| (key, false)));
    } else {
        all.extend(keys.into_iter().map(|key| (key, true)));
        all.push((&back, true));
    }
    all.push(("? help", true));
    // Answers switch from every page once a checkout is chosen; narrow, they go before j/k.
    if review.target.is_some() {
        let at = all.iter().position(|(key, _)| *key == "j/k scroll").map_or(all.len() - 1, |i| i + 1);
        all.insert(at, ("1/2/3 answer", false));
    }
    if !reader && !matches!(page, Page::Recorded { selected: None, .. } | Page::Call { selected: None, .. }) {
        all.push(("j/k move", false));
    }
    let text = |all: &[(&str, bool)]| format!(" {} ", all.iter().map(|(key, _)| *key).collect::<Vec<_>>().join(" · "));
    while text(&all).width() > width
        && let Some(pos) = all.iter().rposition(|(_, kept)| !kept)
    {
        all.remove(pos);
    }
    text(&all)
}

fn boxed(f: &mut Frame, area: Rect, title: String, footer: &str) -> Rect {
    let room = usize::from(area.width.saturating_sub(2));
    let block =
        Block::default().borders(Borders::ALL).title(ellipsis(&title, room)).title_bottom(ellipsis(footer, room));
    let inner = block.inner(area);
    f.render_widget(block, area);
    inner
}

/// A list row, optionally with a second line that explains it: dim unless `plain`, where the
/// explanation is what the choice turns on.
struct ListRow {
    text: String,
    note: Option<String>,
    enabled: bool,
    plain: bool,
}

impl ListRow {
    fn line(text: String) -> Self {
        Self { text, note: None, enabled: true, plain: false }
    }

    /// The row at `width`: the text on one line, the note wrapped under a two-column indent,
    /// both through `paint` so branch names keep their lane colours.
    fn lines(&self, width: usize, paint: &dyn Fn(&str, Style) -> Line<'static>) -> Vec<Line<'static>> {
        let mut lines = vec![paint(&ellipsis(&self.text, width), Style::default())];
        if let Some(note) = &self.note {
            let style = if self.plain { Style::default() } else { Style::default().fg(Color::DarkGray) };
            lines.extend(
                antty::tui::wrap_words(note, width.saturating_sub(2).max(1))
                    .into_iter()
                    .map(|l| paint(&format!("  {l}"), style)),
            );
        }
        lines
    }
}

/// Rows under a `> ` gutter on the selected one, so the selection survives without colour.
/// `None` highlights nothing.
fn list(
    f: &mut Frame,
    area: Rect,
    rows: &[ListRow],
    selected: Option<usize>,
    paint: &dyn Fn(&str, Style) -> Line<'static>,
) {
    let height = usize::from(area.height);
    if height == 0 || rows.is_empty() {
        return;
    }
    let width = usize::from(area.width).saturating_sub(GUTTER.len());
    let rendered: Vec<_> = rows.iter().map(|row| row.lines(width, paint)).collect();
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
    let items: Vec<ListItem> = rows
        .iter()
        .zip(rendered)
        .skip(first)
        .map(|(row, lines)| {
            let item = ListItem::new(lines);
            if row.enabled { item } else { item.style(dim) }
        })
        .collect();
    let mut state = ListState::default().with_selected(highlighted.map(|s| s - first));
    let list = List::new(items)
        .highlight_style(selection())
        .highlight_symbol(GUTTER)
        .highlight_spacing(HighlightSpacing::Always);
    f.render_stateful_widget(list, area, &mut state);
}

const GUTTER: &str = "> ";

pub fn render(f: &mut Frame, area: Rect, app: &AppRef) {
    let Some(review) = &app.ui.file_review else { return };
    let Some(page) = review.pages.last() else { return };
    let kind = if review.kind == PathKind::Regular { String::new() } else { format!(" [{}]", kind_name(review.kind)) };
    let title = format!(" Compare file · {}{kind} ", path_name(&review.rel));
    // Help covers the reader; its keys are Help's until it closes.
    let footer = if app.ui.mode == Mode::Help {
        " Help is open · q closes it ".to_owned()
    } else {
        footer(review, page, usize::from(area.width.saturating_sub(2)))
    };
    let inner = boxed(f, area, title, &footer);
    let width = usize::from(inner.width);
    let anchored = review.target.is_some();
    let faded = matches!(page, Page::Commits(_) | Page::Parents { .. } | Page::Pair(_));
    let strip = match page {
        _ if !anchored => Vec::new(),
        // An open patch draws the strip it opened with.
        Page::Patch(patch) => strip(
            &patch.marks,
            patch.range,
            FROZEN_LABEL,
            Some(patch.crumb.clone()),
            arrivals(app, review, patch),
            faded,
            width,
        ),
        _ => {
            let marked = marked_event(review);
            let marks = strip_marks(app, review, marked);
            strip(
                &marks,
                review.recorded.range(app.model),
                STRIP_LABEL,
                marked.map(|i| event_crumb(app.model, i)),
                None,
                faded,
                width,
            )
        }
    };
    let [trail, fact, activity, answers, heading, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(u16::from(anchored)),
        Constraint::Length(strip.len() as u16),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(inner);
    let paint = |text: &str, style: Style| paint(app, review, text, style);
    f.render_widget(Paragraph::new(breadcrumb(&crumbs(app, review), width)).bold(), trail);
    if let Some(facts) = facts(app, review) {
        f.render_widget(Paragraph::new(paint(&ellipsis(&facts, width), Style::default())), fact);
    }
    f.render_widget(Paragraph::new(strip), activity);
    if anchored {
        f.render_widget(Paragraph::new(answer_line(review, width)), answers);
    }
    let message = |f: &mut Frame, text: String| f.render_widget(Paragraph::new(text).wrap(Wrap { trim: true }), body);
    let recorded = &review.recorded;
    match page {
        Page::Checkouts { choices, selected } => {
            let unknown = choices.iter().all(|choice| choice.evidence.is_empty());
            let ask = if unknown {
                format!("No checkout evidence in this view · choose a checkout for {}", path_name(&review.rel))
            } else {
                format!("Choose a checkout for {} · its HEAD is shown after choosing", path_name(&review.rel))
            };
            f.render_widget(Paragraph::new(ellipsis(&ask, width)), heading);
            let rows: Vec<_> = choices
                .iter()
                .map(|choice| {
                    let evidence = if choice.evidence.is_empty() {
                        "presence unknown".into()
                    } else {
                        choice.evidence.join(" · ")
                    };
                    ListRow {
                        text: format!("{} · {evidence}", safe(&app.model.roots[choice.root].label)),
                        note: Some(path_name(&app.model.roots[choice.root].path)),
                        enabled: true,
                        plain: false,
                    }
                })
                .collect();
            list(f, body, &rows, Some(*selected), &paint);
        }
        Page::Actions { selected } => {
            // The answer line heads the menu; the list takes the heading's row too.
            let area = Rect { y: heading.y, height: heading.height + body.height, ..body };
            let view = view_label(app);
            let rows: Vec<_> = action_rows(review)
                .into_iter()
                .enumerate()
                .map(|(i, row)| match row.disabled {
                    Some(why) => ListRow {
                        text: format!("{} {} — unavailable", i + 1, row.label),
                        note: Some(why.to_owned()),
                        enabled: false,
                        plain: false,
                    },
                    // Each lens's question stays readable unselected: it is what the choice turns on.
                    None if i == 0 => ListRow {
                        text: format!("1 {}", row.label),
                        note: Some(format!("{} In view: {view}", row.source)),
                        enabled: true,
                        plain: true,
                    },
                    None => ListRow {
                        text: format!("{} {}", i + 1, row.label),
                        note: Some(row.source),
                        enabled: true,
                        plain: true,
                    },
                })
                .collect();
            list(f, area, &rows, Some(*selected), &paint);
        }
        Page::Recorded { cursor, selected } => {
            // The legend dates the list; each row carries its month and day when it spans days.
            let days: std::collections::BTreeSet<String> = recorded
                .writes
                .iter()
                .map(|&i| app.model.events[i].end.with_timezone(&chrono::Local).format("%Y-%m-%d %:z").to_string())
                .collect();
            let dated = days.len() > 1;
            f.render_widget(
                Paragraph::new(ellipsis(&format!("Recorded changes · {}", recorded_summary(recorded)), width)),
                heading,
            );
            if recorded.revision != app.model.revision {
                return message(f, "Recorded activity changed; refreshing…".into());
            }
            let view = view_label(app);
            if recorded.writes.is_empty() {
                let open: Vec<&str> = action_rows(review)
                    .iter()
                    .skip(1)
                    .filter(|row| row.disabled.is_none())
                    .map(|row| if row.label.starts_with("Uncommitted") { "HEAD → work now" } else { "Commits" })
                    .collect();
                let next = match open.as_slice() {
                    [] => String::new(),
                    [one] => format!(" {one} is still available under what to compare."),
                    [a, b, ..] => format!(" {a} and {b} are still available under what to compare."),
                };
                return message(f, format!("No recorded edit to inspect in view ({view}).{next}"));
            }
            let rows: Vec<_> = recorded
                .groups
                .iter()
                .map(|group| group_list_row(app, recorded, group, dated, width.saturating_sub(GUTTER.len())))
                .collect();
            // What the counts and rows cover, so absent here never reads as never happened.
            let [scope, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(body);
            f.render_widget(Paragraph::new(ellipsis(&format!("In view: {view}"), width)).fg(Color::DarkGray), scope);
            let area = lost_selection(f, rest, selected.is_none(), width);
            list(f, area, &rows, selected.is_some().then_some(*cursor), &paint);
        }
        Page::Call { lead, cursor, selected } => {
            let Some(group) = call_group(recorded, lead) else {
                return message(f, "This tool call is no longer in the recorded activity; q goes back.".into());
            };
            let parts = event_parts(app, recorded.writes[group[0]]);
            f.render_widget(Paragraph::new(paint(&ellipsis(&parts.who(), width), Style::default())), heading);
            let rows: Vec<_> =
                group.iter().map(|&pos| ListRow::line(event_parts(app, recorded.writes[pos]).what())).collect();
            let area = lost_selection(f, body, selected.is_none(), width);
            list(f, area, &rows, selected.is_some().then_some(*cursor), &paint);
        }
        Page::Patch(patch) => {
            // What happened first; when, who and where under it.
            let heading_text = format!("Recorded {}", patch.heading.action);
            f.render_widget(Paragraph::new(ellipsis(&heading_text, width)), heading);
            let dim = Style::default().fg(Color::DarkGray);
            let when = format!(
                "{} {} {} · {}",
                patch.heading.day,
                patch.heading.time,
                patch.heading.zone,
                patch.heading.provenance()
            );
            let mut about: Vec<Line> =
                antty::tui::wrap_words(&when, width.max(1)).into_iter().map(|l| paint(&l, Style::default())).collect();
            about.extend(
                antty::tui::wrap_words(&identity(&patch.event), width.max(1)).into_iter().map(|l| Line::styled(l, dim)),
            );
            let [about_area, text_area] =
                Layout::vertical([Constraint::Length(about.len() as u16), Constraint::Min(0)]).areas(body);
            f.render_widget(Paragraph::new(about), about_area);
            match &patch.patch {
                Ok(text) => {
                    let lines: Vec<_> = text
                        .lines()
                        .skip(patch.scroll)
                        .take(usize::from(text_area.height))
                        .map(|line| {
                            let style = match line.as_bytes().first() {
                                Some(b'+') => Style::default().fg(Color::Green),
                                Some(b'-') => Style::default().fg(Color::Red),
                                _ => Style::default(),
                            };
                            Line::styled(safe(line), style)
                        })
                        .collect();
                    f.render_widget(super::compare::reader_text(lines, text_area.width, patch.wrap), text_area);
                }
                Err(why) => f.render_widget(
                    Paragraph::new(format!("No patch for this recorded change: {}", safe(why)))
                        .wrap(Wrap { trim: true }),
                    text_area,
                ),
            }
        }
        Page::Commits(list_state) => {
            let source = review.target.as_ref().map_or(&ReviewSource::Working, |t| &t.source);
            f.render_widget(
                Paragraph::new(paint(&ellipsis(&commits_heading(list_state, source), width), Style::default())),
                heading,
            );
            if let Some(error) = &list_state.error {
                return message(f, format!("Git history unavailable: {}\n\nEnter tries again.", safe(error)));
            }
            let scanned_empty = list_state.commits.is_empty() && list_state.has_more && list_state.pending.is_none();
            if list_state.commits.is_empty() && !scanned_empty {
                return message(
                    f,
                    match (&list_state.anchor, list_state.pending) {
                        (_, Some(_)) => "Loading commits…".into(),
                        (Some(None), _) => "No commits yet".into(),
                        _ => "No commit reachable from this anchor changes this exact path".into(),
                    },
                );
            }
            let dim = Style::default().fg(Color::DarkGray);
            let mut notes = vec![Line::styled(
                ellipsis("exact path only · renames not followed · branch tips are refs, not authors", width),
                dim,
            )];
            if scanned_empty {
                notes.push(Line::from(ellipsis("No change to this exact path in the commits scanned so far", width)));
            }
            let [note, rows_area] =
                Layout::vertical([Constraint::Length(notes.len() as u16 + 1), Constraint::Min(0)]).areas(body);
            f.render_widget(Paragraph::new(notes), note);
            let mut rows: Vec<_> = list_state
                .commits
                .iter()
                .map(|c| {
                    let date = c
                        .committed
                        .map(|t| format!("  {}", t.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M UTC%:z")))
                        .unwrap_or_default();
                    let reading = if list_state.opening.as_ref().is_some_and(|(_, oid)| *oid == c.oid) {
                        "  · reading parents…"
                    } else {
                        ""
                    };
                    let tips = (!c.branches.is_empty()).then(|| {
                        format!(
                            "tips of local branches: {}",
                            c.branches.iter().map(|b| safe(b)).collect::<Vec<_>>().join(", ")
                        )
                    });
                    ListRow {
                        text: format!("{}{date}  {}{reading}", short(&c.oid), safe(&c.subject)),
                        note: tips,
                        enabled: true,
                        plain: false,
                    }
                })
                .collect();
            if list_state.has_more {
                rows.push(ListRow::line(
                    if list_state.pending.is_some() { "Loading more commits…" } else { "More commits" }.into(),
                ));
            }
            list(f, rows_area, &rows, Some(list_state.selected), &paint);
        }
        Page::Parents { commit, parents, selected } => {
            f.render_widget(
                Paragraph::new(ellipsis(
                    &format!("Choose parent of {}  {}", short(&commit.oid), safe(&commit.subject)),
                    width,
                )),
                heading,
            );
            let rows: Vec<_> = parents
                .iter()
                .enumerate()
                .map(|(i, p)| ListRow::line(format!("parent {}  {} → {}", i + 1, p.as_str(), short(&commit.oid))))
                .collect();
            list(f, body, &rows, Some(*selected), &paint);
        }
        Page::Pair(pair) => {
            render_pair(f, heading, body, area.width >= 100, pair, recorded_line(app, recorded), &paint)
        }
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

/// A selection a refresh took away stays visibly gone until a key selects again: a line above
/// the list says so, and the list gets the rest of `body`.
fn lost_selection(f: &mut Frame, body: Rect, lost: bool, width: usize) -> Rect {
    if !lost {
        return body;
    }
    let [notice, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(body);
    f.render_widget(
        Paragraph::new(ellipsis("Selection no longer available · choose a record with j/k", width)).bold(),
        notice,
    );
    rest
}

/// The pair's answer as a sentence: what differs between the two endpoints, and where.
fn answer(pair: &FilePair, source: &FilePairSource) -> String {
    let status = status_text(pair);
    let sentence = match source {
        FilePairSource::HeadWork => {
            let at = match &pair.endpoints[1] {
                FileEndpoint::Work { captured_at } => format!(" read at {}", super::history::hms(*captured_at)),
                _ => String::new(),
            };
            match &pair.status {
                FileStatus::Identical => format!("no difference from HEAD in the file{at}"),
                FileStatus::AbsentBoth | FileStatus::Directories | FileStatus::OutsideCapture(_) => status,
                _ => format!("{status} since HEAD in the file{at}"),
            }
        }
        FilePairSource::Commit { commit, .. } if matches!(pair.status, FileStatus::Identical) => {
            format!("no change to this path in commit {}", short(commit))
        }
        FilePairSource::Commit { commit, parent: None } => format!("{status} in root commit {}", short(commit)),
        FilePairSource::Commit { commit, .. } => format!("{status} in commit {}", short(commit)),
    };
    let mut chars = sentence.chars();
    chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
}

fn render_pair(
    f: &mut Frame,
    heading: Rect,
    body: Rect,
    wide: bool,
    page: &PairPage,
    recorded: Option<String>,
    paint: &dyn Fn(&str, Style) -> Line<'static>,
) {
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
            let text = format!("{}\n\nEnter tries again; q goes back.", safe(why));
            f.render_widget(Paragraph::new(text).wrap(Wrap { trim: true }), body);
            return;
        }
        Some(Ok(pair)) => pair,
    };
    let identical = matches!(pair.status, FileStatus::Identical);
    let outside = matches!(pair.status, FileStatus::OutsideCapture(_));
    let patch = page.cursor.patch && pair.content.patch.is_some();
    let note = if patch {
        " · patch".to_owned()
    } else if pair.content.patch.is_some() {
        " · endpoint text".to_owned()
    } else if identical || pair.content.patch_note.is_empty() {
        String::new()
    } else {
        format!(" · {}", pair.content.patch_note.trim_start_matches(" · "))
    };
    let width = usize::from(body.width).max(1);
    f.render_widget(Paragraph::new(ellipsis(&format!("{}{note}", answer(pair, &page.source)), width)).bold(), heading);
    let mut headings: Vec<Line> = page
        .context
        .iter()
        .flat_map(|context| antty::tui::wrap_words(context, width))
        .map(|l| paint(&l, Style::default()))
        .collect();
    // Recorded edits sit beside a Git answer on a line of their own: neither explains the other.
    headings.extend(
        recorded.iter().flat_map(|line| antty::tui::wrap_words(line, width)).map(|l| paint(&l, Style::default())),
    );
    // Kind and mode only when they are part of the answer; an absent side always says so.
    let typed = matches!(&pair.status, FileStatus::Changed(changes) if changes.iter().any(|c| matches!(c, DriftKind::Mode | DriftKind::Type)));
    // `>` marks the side h/l moves to; a patch or one shown text has none.
    let sided = !patch && !one_text(pair);
    headings.extend([0, 1].map(|i| {
        let variant = match pair.entries[i].as_ref() {
            // Present on disk but not read: nothing says it is gone.
            None if outside && i == 1 => ": not captured".to_owned(),
            None => ": absent".to_owned(),
            Some(entry) if typed => format!(": {}", variant_title(Some(entry))),
            Some(_) => String::new(),
        };
        paint(
            &format!(
                "{} {} {}{variant}",
                if sided && page.cursor.side == i { '>' } else { ' ' },
                if i == 0 { 'A' } else { 'B' },
                endpoint_label(&pair.endpoints[i], i),
            ),
            Style::default(),
        )
    }));
    let [head, text] = Layout::vertical([Constraint::Length(headings.len() as u16), Constraint::Min(0)]).areas(body);
    f.render_widget(Paragraph::new(headings), head);
    // Sides that match say so once, with the text once; a work side never captured leaves A's.
    if one_text(pair) && !patch {
        let [label, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(text);
        let label_text = if outside {
            "  A only · B was not captured, so there is nothing to compare"
        } else {
            "  A and B · identical text"
        };
        f.render_widget(Paragraph::new(label_text).bold(), label);
        let lines = super::compare::variant_lines(
            pair.entries[0].as_ref(),
            &pair.content.sides[0],
            None,
            page.cursor.scroll,
            rest.height,
        );
        f.render_widget(super::compare::reader_text(lines, rest.width, page.cursor.wrap), rest);
        return;
    }
    render_text(f, text, wide, page.cursor, &pair_text(pair));
}
