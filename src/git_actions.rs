//! Contextual Git actions. A draft snapshots projected evidence, never the live timeline selection.
mod apply;
mod lanes;
mod presentation;
mod presets;
mod revisions;

use std::path::PathBuf;
use std::sync::Arc;

use antty::branches::{self, BoundsEvidence, LaneKey};
use antty::context::{CheckoutId, ContextId, EventContext, HeadState, Oid, PathKind};
use antty::git::{ActionRefs, action_label};
use antty::model::{Model, ParticipantId, ParticipantKind, Scope, Ts};
use antty::projection::TreeSource;
use antty::tree::{self, FileOwner, NodeKey, Row};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::App;
use crate::ui::context::{ContextEntry, ContextPicker, PickerPurpose};
use crate::ui::{self, DetailItem, Mode, file_review::ObsKey};
use apply::{ActionCommand, Prompt};
use presets::{Pin, Question};
use revisions::{CheckoutGraph, Load, RevisionFlow, RevisionList, RevisionUse, Walk};

#[derive(Clone, Debug, PartialEq, Eq)]
struct EventId {
    checkout: CheckoutId,
    rel: PathBuf,
    observation: ObsKey,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SourceId {
    Event(EventId),
    Interval(ContextId),
    Session(PathBuf, String),
    Participant(ParticipantId, Option<PathBuf>),
    Branch(Option<CheckoutId>, Option<String>),
    Node(NodeKey),
    Other,
}

struct TimedEvent {
    key: EventId,
    at: Ts,
    action: String,
}

struct Observation {
    interval: ContextId,
    commit: Option<Oid>,
    latest: Ts,
}

struct Observed {
    checkout: CheckoutId,
    branch: Option<String>,
    facts: Vec<Observation>,
    latest: Ts,
    events: usize,
}

struct FileSource {
    rel: PathBuf,
    owners: Vec<CheckoutId>,
    reviewable: bool,
}

struct Source {
    id: SourceId,
    label: String,
    // Checkout evidence independent of whether the observation has a usable Git commit.
    checkout: Option<CheckoutId>,
    timed: Vec<TimedEvent>,
    observed: Vec<Observed>,
    file: Option<FileSource>,
    cursor: Ts,
    historical: bool,
    saved: Option<(CheckoutId, Pin)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    CompareBranches,
    BrowseTree,
    Scope,
    Checkout,
    History,
    ReviewFile,
    Moves,
    EditLive,
    ToggleContext,
    TreeWork,
    HistoryOff,
}

impl Action {
    fn label(self, context_visible: bool) -> &'static str {
        match self {
            Self::CompareBranches => "Review branch changes…",
            Self::BrowseTree => "Browse files at a revision…",
            Self::Scope => "Filter recorded activity…",
            Self::Checkout => "Choose target checkout…",
            Self::History => "View recorded history…",
            Self::ReviewFile => "Compare this file",
            Self::Moves => "Follow this file's moves",
            Self::EditLive => "Open live file in editor",
            Self::ToggleContext if context_visible => "Hide context panel",
            Self::ToggleContext => "Show context panel",
            Self::TreeWork => "Return to working tree",
            Self::HistoryOff => "Return to live timeline",
        }
    }
}

enum Page {
    Menu,
    Choices(Choices),
    Context(ContextPicker),
    Loading,
    Revisions(RevisionList),
    Graph,
    Walk(Walk),
}

struct Frame {
    page: Page,
    selected: usize,
    load: Option<Load>,
}

struct Choices {
    title: &'static str,
    heading: String,
    rows: Vec<ChoiceRow>,
    selected: usize,
}

impl Choices {
    fn new(title: &'static str, heading: &str, rows: Vec<ChoiceRow>) -> Self {
        Self { title, heading: heading.to_owned(), rows, selected: 0 }
    }
}

#[derive(Clone)]
enum Choice {
    RevisionCheckout(CheckoutId, RevisionFlow),
    Pin(RevisionUse, Pin),
    Walk(RevisionUse, Pin),
    Question(Question),
    HistoryCursor,
    HistoryEvents,
    Command(ActionCommand),
}

struct ChoiceRow {
    label: String,
    choice: Choice,
    disabled: Option<&'static str>,
    /// The checkout and full ref named in `label`, drawn in that branch's lane colour.
    branch: Option<(CheckoutId, String)>,
}

impl ChoiceRow {
    fn new(label: String, choice: Choice) -> Self {
        Self { label, choice, disabled: None, branch: None }
    }
}

pub(crate) struct GitActions {
    pub origin: Mode,
    source: Source,
    menu: Vec<Action>,
    pages: Vec<Frame>,
    catalogues: Vec<(CheckoutId, Arc<ActionRefs>)>,
    revisions: Option<CheckoutGraph>,
    notice: Option<String>,
    prompt: Option<Prompt>,
}

impl GitActions {
    fn frame(&self) -> &Frame {
        self.pages.last().expect("draft has a menu")
    }

    fn frame_mut(&mut self) -> &mut Frame {
        self.pages.last_mut().expect("draft has a menu")
    }

    fn push(&mut self, page: Page) {
        let selected = match &page {
            Page::Choices(choices) => choices.selected,
            _ => 0,
        };
        if let Some(load) = &mut self.frame_mut().load {
            load.pending = None;
        }
        self.pages.push(Frame { page, selected, load: None });
    }

    fn replace(&mut self, page: Page) {
        *self.frame_mut() = Frame { page, selected: 0, load: None };
    }

    fn len(&self) -> usize {
        match &self.frame().page {
            Page::Menu => self.menu.len(),
            Page::Choices(choices) => choices.rows.len(),
            Page::Context(_) => 0, // The native picker navigates its own projected rows.
            Page::Loading => 0,
            Page::Revisions(list) => list.len(),
            Page::Graph => self.graph().len(),
            Page::Walk(walk) => walk.range.rows.len() + usize::from(walk.range.next_skip.is_some()),
        }
    }

    fn graph(&self) -> &revisions::Graph {
        self.revisions.as_ref().and_then(|state| state.graph.as_ref()).expect("graph page")
    }
}

impl App {
    fn project_event_key(&self, i: usize) -> Option<EventId> {
        let event = self.model.events.get(i)?;
        let Scope::Project(root) = event.scope else { return None };
        if !self.projection.visible(&self.model, i) {
            return None;
        }
        Some(EventId {
            checkout: CheckoutId(self.model.roots.get(root)?.path.clone()),
            rel: event.rel.clone(),
            observation: ObsKey::of(&self.model, event),
        })
    }

    fn action_source_id(&self, mode: Mode, detail: Option<&DetailItem>) -> SourceId {
        if matches!(mode, Mode::Detail | Mode::Diff) {
            return match detail {
                Some(DetailItem::Event(i)) => self.project_event_key(*i).map_or(SourceId::Other, SourceId::Event),
                Some(DetailItem::Coverage { observed_context: Some(id), .. }) => SourceId::Interval(*id),
                _ => SourceId::Other,
            };
        }
        match self.selected_row() {
            Some(Row::Participant(who, _)) => {
                let participant = &self.model.participants[who.0];
                if participant.kind == ParticipantKind::Main
                    && let Some(s) = participant.session
                {
                    let session = &self.model.sessions[s];
                    SourceId::Session(session.file.clone(), session.id.clone())
                } else {
                    SourceId::Participant(who, participant.file.clone())
                }
            }
            Some(Row::Branch(i)) => match &self.tree.branches.lanes[i].key {
                LaneKey::Named { name, root } => {
                    SourceId::Branch(root.map(|r| CheckoutId(self.model.roots[r].path.clone())), Some(name.to_string()))
                }
                LaneKey::Unassigned => SourceId::Branch(None, None),
            },
            Some(Row::Node(i)) => SourceId::Node(self.tree.nodes[i].key.clone()),
            _ => SourceId::Other,
        }
    }

    fn action_snapshot(&self, origin: Mode) -> Source {
        let detail =
            matches!(origin, Mode::Detail | Mode::Diff).then(|| ui::detail::selected_item(&self.as_ref())).flatten();
        let id = self.action_source_id(origin, detail.as_ref());
        let row = self.selected_row();
        let mut source = Source {
            id,
            label: String::new(),
            checkout: self.spec.history.as_ref().map(|spec| spec.checkout.clone()),
            timed: Vec::new(),
            observed: Vec::new(),
            file: None,
            cursor: self.view.cursor,
            historical: self.spec.history.is_some(),
            saved: None,
        };
        source.label = action_label(&if matches!(origin, Mode::Detail | Mode::Diff) {
            match &source.id {
                SourceId::Event(key) => format!("Event · {}", key.rel.display()),
                SourceId::Interval(_) => "Recorded checkout interval".into(),
                _ => "Detail selection".into(),
            }
        } else {
            row.map_or_else(|| "Timeline".into(), |r| tree::row_label(&self.model, &self.tree, r))
        });
        if let SourceId::Event(key) = &source.id {
            source.checkout = Some(key.checkout.clone());
            if !key.rel.as_os_str().is_empty() {
                source.file =
                    Some(FileSource { rel: key.rel.clone(), owners: vec![key.checkout.clone()], reviewable: false });
            }
        } else if let SourceId::Interval(id) = source.id {
            if let Some(context) = self.model.context_history.contexts.get(&id)
                && self.model.checkout_root(&context.checkout).is_some()
            {
                source.checkout = Some(context.checkout.clone());
                record_observed(
                    &mut source.observed,
                    &context.checkout,
                    id,
                    &context.head,
                    context.first_observed,
                    false,
                );
            }
        } else if origin == Mode::Normal {
            if let Some(Row::Node(i)) = row
                && let NodeKey::File { owner, rel, kind } = &self.tree.nodes[i].key
            {
                let owners = match owner {
                    FileOwner::Checkout(id) => vec![id.clone()],
                    FileOwner::Merged if source.historical => source.checkout.clone().into_iter().collect(),
                    FileOwner::Merged => self
                        .checkout_choices(i)
                        .into_iter()
                        .map(|c| CheckoutId(self.model.roots[c.root].path.clone()))
                        .collect(),
                };
                if let [checkout] = owners.as_slice() {
                    source.checkout = Some(checkout.clone());
                }
                if !rel.as_os_str().is_empty() && *kind != PathKind::Directory {
                    source.file = Some(FileSource {
                        rel: rel.clone(),
                        owners,
                        reviewable: ui::file_review::reviewable(&self.tree, row).is_some(),
                    });
                }
            } else if let SourceId::Branch(Some(checkout), _) = &source.id {
                source.checkout = Some(checkout.clone());
            }
        }
        source.saved = if let Some(spec) = &self.spec.history {
            let (_, base) = antty::history::base_need(&self.model, &spec.checkout, spec.at);
            match base {
                antty::history::BaseNeed::Commit(oid) => {
                    Some((spec.checkout.clone(), Pin::new(oid, format!("Historical HEAD · {}", stamp(spec.at)))))
                }
                _ => None,
            }
        } else if let TreeSource::Pinned { checkout, commit, label, .. } = &self.spec.source {
            Some((checkout.clone(), Pin::new(commit.clone(), format!("Pinned FILES · {}", action_label(label)))))
        } else {
            None
        };
        let mut add = |i| self.add_action_event(&mut source, i, true);
        match (origin, row) {
            (Mode::Detail | Mode::Diff, _) => {
                if let Some(DetailItem::Event(i)) = &detail {
                    add(*i);
                }
            }
            (_, Some(Row::Node(i))) => self.tree.nodes[i].events.iter().copied().for_each(add),
            (_, Some(Row::Branch(i))) => self.tree.branches.lanes[i]
                .events
                .iter()
                .copied()
                .filter(|&e| self.branches.estimate(&self.model, e).is_none())
                .for_each(add),
            (_, Some(Row::Participant(who, _))) => {
                let p = &self.model.participants[who.0];
                let session = (p.kind == ParticipantKind::Main).then_some(p.session).flatten();
                for (i, event) in self.projection.visible_events(&self.model) {
                    if session.map_or(event.who == who, |s| self.model.participants[event.who.0].session == Some(s)) {
                        add(i);
                    }
                }
            }
            _ => {}
        }
        if let Some(DetailItem::Event(i)) = detail
            && let Some(event) = self.model.events.get(i)
            && matches!(event.scope, Scope::Project(_))
        {
            for (other, item) in self.projection.visible_events(&self.model) {
                if other != i && item.scope == event.scope && item.rel == event.rel {
                    self.add_action_event(&mut source, other, false);
                }
            }
        }
        source.timed.sort_by_key(|event| std::cmp::Reverse(event.at));
        source.observed.sort_by(|a, b| {
            b.latest.cmp(&a.latest).then_with(|| a.checkout.0.cmp(&b.checkout.0)).then_with(|| a.branch.cmp(&b.branch))
        });
        for entry in &mut source.observed {
            entry.facts.sort_by_key(|fact| std::cmp::Reverse(fact.latest));
        }
        source
    }

    fn add_action_event(&self, source: &mut Source, i: usize, infer_subject: bool) {
        let Some(event) = self.model.events.get(i) else { return };
        let Some((_, binding, (_, at))) = branches::recorded_event(event) else { return };
        let Some(key) = self.project_event_key(i) else { return };
        if infer_subject
            && let EventContext::Observed(interval) = binding
            && let BoundsEvidence::Observed(context) = self.branches.evidence(&self.model, i)
            && context.id == interval
        {
            record_observed(&mut source.observed, &key.checkout, interval, &context.head, at, true);
        }
        source.timed.push(TimedEvent { key, at, action: action_label(&ui::detail::event_kind_label(event)) });
    }

    pub(super) fn open_git_actions(&mut self) {
        let origin = self.ui.mode;
        let source = self.action_snapshot(origin);
        let mut menu =
            vec![Action::CompareBranches, Action::BrowseTree, Action::Scope, Action::Checkout, Action::History];
        if let Some(file) = &source.file {
            if file.reviewable {
                menu.push(Action::ReviewFile);
            }
            menu.extend([Action::Moves, Action::EditLive]);
        }
        menu.push(Action::ToggleContext);
        if source.historical || matches!(self.spec.source, TreeSource::Pinned { .. }) {
            menu.push(Action::TreeWork);
        }
        if source.historical {
            menu.push(Action::HistoryOff);
        }
        let initial = if source.file.as_ref().is_some_and(|f| f.reviewable) {
            Action::ReviewFile
        } else if let SourceId::Event(key) = &source.id
            && source.timed.iter().any(|event| event.key == *key)
        {
            Action::History
        } else {
            Action::CompareBranches
        };
        let selected = menu.iter().position(|a| *a == initial).unwrap_or(0);
        self.ui.git_actions = Some(GitActions {
            origin,
            source,
            menu,
            pages: vec![Frame { page: Page::Menu, selected, load: None }],
            catalogues: Vec::new(),
            revisions: None,
            notice: None,
            prompt: None,
        });
        self.ui.mode = Mode::GitActions;
    }

    fn return_action_page(&mut self, draft: &mut GitActions) {
        draft.pages.pop();
        if let Some(load) = draft.frame().load.as_ref().filter(|load| load.pending.is_none() && load.error.is_none()) {
            self.load_actions(draft, load.request.clone());
        }
    }

    pub(super) fn handle_key_git_actions(&mut self, key: KeyEvent) -> bool {
        // Esc always backs out: terminals deliver rapid repeats as Alt+Esc.
        if key.code != KeyCode::Esc && !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return false;
        }
        let Some(mut draft) = self.ui.git_actions.take() else { return false };
        if matches!(draft.frame().page, Page::Menu) && matches!(key.code, KeyCode::Esc | KeyCode::Char('q')) {
            self.ui.mode = draft.origin;
            return false;
        }
        draft.notice = None;
        self.action_key(&mut draft, key.code);
        if self.ui.shows_git_actions() {
            self.ui.git_actions = Some(draft);
        }
        false
    }

    fn action_key(&mut self, draft: &mut GitActions, code: KeyCode) {
        if let Page::Revisions(list) = &mut draft.frame_mut().page {
            if list.typing {
                match code {
                    KeyCode::Esc | KeyCode::Enter => list.typing = false,
                    KeyCode::Backspace => {
                        list.filter.pop();
                        list.refilter();
                        draft.frame_mut().selected = 0;
                    }
                    KeyCode::Char(c) => {
                        list.filter.push(c);
                        list.refilter();
                        draft.frame_mut().selected = 0;
                    }
                    _ => {}
                }
                return;
            }
            if code == KeyCode::Char('/') {
                list.typing = true;
                return;
            }
        }
        let last = draft.len().saturating_sub(1);
        let selected = draft.frame().selected.min(last);
        match code {
            KeyCode::Esc | KeyCode::Char('q') => return self.return_action_page(draft),
            KeyCode::Char('?') => {
                self.ui.help_return = Mode::GitActions;
                self.ui.help_tab = ui::help::HelpTab::GitActions;
                self.ui.help_scroll = 0;
                self.ui.mode = Mode::Help;
                return;
            }
            _ if matches!(draft.frame().page, Page::Context(_)) => {
                self.action_context_key(draft, code);
                return;
            }
            KeyCode::Up | KeyCode::Char('k') => {
                draft.frame_mut().selected = selected.saturating_sub(1);
                return;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                draft.frame_mut().selected = (selected + 1).min(last);
                return;
            }
            KeyCode::Home | KeyCode::Char('g') => {
                draft.frame_mut().selected = 0;
                return;
            }
            KeyCode::End | KeyCode::Char('G') => {
                draft.frame_mut().selected = last;
                return;
            }
            KeyCode::Char('R') | KeyCode::Enter
                if matches!(draft.frame().page, Page::Loading) || code == KeyCode::Char('R') =>
            {
                if let Some(load) = draft.frame().load.as_ref().filter(|load| load.error.is_some()) {
                    self.load_actions(draft, load.request.clone());
                }
                return;
            }
            _ => {}
        }
        match &draft.frame().page {
            Page::Menu if matches!(code, KeyCode::Enter | KeyCode::Char(':')) => {
                self.menu_action(draft, draft.menu[selected], code == KeyCode::Char(':'))
            }
            Page::Choices(choices) if matches!(code, KeyCode::Enter | KeyCode::Char(':')) => {
                if let Some(row) = choices.rows.get(selected) {
                    if let Some(reason) = row.disabled {
                        draft.notice = Some(reason.into());
                        return;
                    }
                    match row.choice.clone() {
                        Choice::Command(command) => self.run_action_command(draft, command, code == KeyCode::Char(':')),
                        Choice::HistoryCursor => self.cursor_history(draft, code == KeyCode::Char(':')),
                        _ if code != KeyCode::Enter => {}
                        Choice::HistoryEvents => self.recorded_history_events(draft),
                        Choice::RevisionCheckout(checkout, flow) => self.open_revision_checkout(draft, checkout, flow),
                        Choice::Pin(usage, pin) => self.select_revision(draft, usage, pin),
                        Choice::Walk(usage, pin) => self.open_walk(draft, usage, pin),
                        Choice::Question(question) => {
                            self.return_action_page(draft);
                            draft.choose_question(question);
                        }
                    }
                }
            }
            Page::Graph => {
                if !self.maybe_run_graph(draft, code) {
                    self.graph_key(draft, code);
                }
            }
            Page::Revisions(_) => self.ref_key(draft, code),
            Page::Walk(_) if code == KeyCode::Enter => self.walk_key(draft),
            _ => {}
        }
    }
}

fn record_observed(
    groups: &mut Vec<Observed>,
    checkout: &CheckoutId,
    interval: ContextId,
    head: &HeadState,
    at: Ts,
    event: bool,
) {
    let (branch, commit) = match head {
        HeadState::Symbolic { full_ref, commit: Some(oid) } => {
            let branch = full_ref.starts_with("refs/heads/") || full_ref.starts_with("refs/remotes/");
            (branch.then_some(full_ref.as_str()), Some(oid))
        }
        HeadState::Detached(oid) => (None, Some(oid)),
        _ => (None, None),
    };
    let group = match groups.iter_mut().find(|g| &g.checkout == checkout && g.branch.as_deref() == branch) {
        Some(group) => group,
        None => {
            groups.push(Observed {
                checkout: checkout.clone(),
                branch: branch.map(str::to_owned),
                facts: Vec::new(),
                latest: at,
                events: 0,
            });
            groups.last_mut().unwrap()
        }
    };
    group.latest = group.latest.max(at);
    group.events += usize::from(event);
    if let Some(fact) = group.facts.iter_mut().find(|f| f.interval == interval && f.commit.as_ref() == commit) {
        fact.latest = fact.latest.max(at);
    } else {
        group.facts.push(Observation { interval, commit: commit.cloned(), latest: at });
    }
}

fn checkout_label(model: &Model, checkout: &CheckoutId) -> String {
    action_label(
        &model
            .checkout_root(checkout)
            .map_or_else(|| checkout.0.display().to_string(), |i| model.roots[i].label.clone()),
    )
}

fn stamp(at: Ts) -> String {
    at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S%.f %:z").to_string()
}
