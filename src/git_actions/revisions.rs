use std::collections::HashMap;
use std::sync::Arc;

use antty::git::{ActionCommit, ActionRefs, GitAnswer, GitRequest};

use super::lanes::Range;
use super::presets::{self, Endpoint, Pin, Question};
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RevisionUse {
    Subject,
    Base,
    From,
    To,
    Tree,
}

impl RevisionUse {
    pub fn title(self) -> &'static str {
        match self {
            Self::Subject => "Choose subject revision",
            Self::Base => "Choose base revision",
            Self::From => "Choose From revision",
            Self::To => "Choose To revision",
            Self::Tree => "Choose revision for FILES",
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum RevisionFlow {
    Compare(Option<usize>),
    Tree,
}

pub(super) struct RevisionList {
    pub usage: RevisionUse,
    pins: Vec<Pin>,
    visible: Vec<usize>,
    pub filter: String,
    pub typing: bool,
}

impl RevisionList {
    fn new(usage: RevisionUse, head: Option<Pin>, mut saved: Vec<Pin>, catalogue: &ActionRefs) -> Self {
        saved.extend(head);
        saved.extend(catalogue.refs.iter().map(Pin::from_ref));
        let visible = (0..saved.len()).collect();
        Self { usage, pins: saved, visible, filter: String::new(), typing: false }
    }

    pub fn len(&self) -> usize {
        self.visible.len()
    }

    pub fn pin(&self, selected: usize) -> Option<&Pin> {
        self.visible.get(selected).map(|&i| &self.pins[i])
    }

    pub fn refilter(&mut self) {
        let query = self.filter.to_lowercase();
        self.visible.clear();
        self.visible.extend(self.pins.iter().enumerate().filter_map(|(i, pin)| {
            (pin.label.to_lowercase().contains(&query)
                || pin.oid.as_str().contains(&query)
                || pin.full_ref.as_ref().is_some_and(|r| r.to_lowercase().contains(&query)))
            .then_some(i)
        }));
    }
}

pub(super) struct CheckoutGraph {
    pub checkout: CheckoutId,
    catalogue: Arc<ActionRefs>,
    decorations: HashMap<Oid, Vec<usize>>,
    saved: Vec<Pin>,
    pub head: Option<Pin>,
    pub graph: Option<Graph>,
}

pub(super) struct Graph {
    pub usage: RevisionUse,
    pub subject: Pin,
    pub base: Option<Pin>,
    pub base_reason: String,
    pub question: Question,
    overrides: [Option<Endpoint>; 2],
    pub range: Range,
    order: Vec<GraphRow>,
    pub loaded: bool,
}

#[derive(Clone, Copy)]
pub(super) enum GraphRow {
    Commit(usize),
    Summary(usize),
    More,
    Other,
}

impl Graph {
    fn new(usage: RevisionUse, subject: Pin, base: Option<(Pin, String)>) -> Self {
        let (base, base_reason) = base.map_or((None, String::new()), |(pin, reason)| (Some(pin), reason));
        let question = if base.is_some() { Question::Divergence } else { Question::Tips };
        let mut graph = Self {
            usage,
            subject,
            base,
            base_reason,
            question,
            overrides: [None, None],
            range: Range::default(),
            order: Vec::new(),
            loaded: false,
        };
        graph.build_order();
        graph
    }

    pub fn custom(&self) -> bool {
        self.overrides.iter().any(Option::is_some)
    }

    fn reset_range(&mut self) {
        self.overrides = [None, None];
        self.loaded = false;
        self.range = Range::default();
        self.build_order();
    }

    fn build_order(&mut self) {
        self.order.clear();
        self.order.extend((0..self.range.rows.len()).map(GraphRow::Commit));
        self.order.extend(self.range.summaries.iter().enumerate().filter_map(|(i, c)| {
            (!self.range.rows.iter().any(|r| r.commit.oid == c.oid)).then_some(GraphRow::Summary(i))
        }));
        if self.range.next_skip.is_some() {
            self.order.push(GraphRow::More);
        }
        self.order.push(GraphRow::Other);
    }

    pub fn len(&self) -> usize {
        self.order.len()
    }

    pub fn row(&self, i: usize) -> Option<GraphRow> {
        self.order.get(i).copied()
    }

    pub fn commit(&self, selected: usize) -> Option<&ActionCommit> {
        match self.row(selected)? {
            GraphRow::Commit(i) => Some(&self.range.rows[i].commit),
            GraphRow::Summary(i) => Some(&self.range.summaries[i]),
            _ => None,
        }
    }

    pub fn endpoints(&self, historical: bool, head: Option<&Pin>) -> [Option<Endpoint>; 2] {
        if self.usage == RevisionUse::Tree {
            return [None, self.overrides[1].clone().or_else(|| Some(Endpoint::Commit(self.subject.clone())))];
        }
        presets::resolved_endpoints(
            self.question,
            historical,
            head,
            &self.subject,
            self.base.as_ref(),
            &self.range.common_bases,
            &self.overrides,
        )
    }

    pub fn disabled(&self, question: Question, historical: bool, head: Option<&Pin>) -> Option<&'static str> {
        if question == Question::Divergence && self.base.is_some() && !self.loaded {
            Some("Common ancestors not loaded yet")
        } else {
            question.disabled(historical, head, self.base.as_ref(), &self.range.common_bases)
        }
    }
}

impl CheckoutGraph {
    pub fn decorations(&self, oid: &Oid) -> impl Iterator<Item = &antty::git::ActionRef> {
        self.decorations.get(oid).into_iter().flatten().map(|&i| &self.catalogue.refs[i])
    }
}

#[derive(Clone)]
pub(super) enum Read {
    Refs { checkout: CheckoutId, flow: RevisionFlow },
    Range { checkout: CheckoutId, tip: Oid, base: Option<Oid>, skip: usize },
    Walk { checkout: CheckoutId, tip: Oid, skip: usize },
}

pub(super) struct Load {
    pub request: Read,
    pub pending: Option<u64>,
    pub error: Option<String>,
}

pub(super) struct Walk {
    pub usage: RevisionUse,
    pub anchor: Pin,
    pub range: Range,
}

impl App {
    pub(super) fn begin_revisions(&mut self, draft: &mut GitActions, flow: RevisionFlow) {
        match flow {
            RevisionFlow::Compare(None) => {
                let eligible: Vec<_> = draft
                    .source
                    .observed
                    .iter()
                    .enumerate()
                    .filter(|(_, observed)| observed.facts.iter().any(|fact| fact.commit.is_some()))
                    .collect();
                if let [(i, observed)] = eligible.as_slice() {
                    return self.open_revision_checkout(
                        draft,
                        observed.checkout.clone(),
                        RevisionFlow::Compare(Some(*i)),
                    );
                }
                if !eligible.is_empty() {
                    let rows = eligible
                        .into_iter()
                        .map(|(i, observed)| {
                            let branch = observed.branch.as_deref().map(branch_label).unwrap_or("detached HEAD");
                            let time = observed.latest.with_timezone(&chrono::Local).format("%m-%d %H:%M:%S %:z");
                            let intervals = observed.facts.len();
                            let mut row = ChoiceRow::new(
                                format!(
                                    "{} · {} · {time} · {} event{} / {intervals} interval{}",
                                    checkout_label(&self.model, &observed.checkout),
                                    action_label(branch),
                                    observed.events,
                                    if observed.events == 1 { "" } else { "s" },
                                    if intervals == 1 { "" } else { "s" },
                                ),
                                Choice::RevisionCheckout(observed.checkout.clone(), RevisionFlow::Compare(Some(i))),
                            );
                            row.branch = observed.branch.clone().map(|full_ref| (observed.checkout.clone(), full_ref));
                            row
                        })
                        .collect();
                    draft.push(Page::Choices(Choices::new(
                        "Observed checkout / branch",
                        "Choose the recorded subject",
                        rows,
                    )));
                    return;
                }
            }
            _ => {}
        }
        if let Some(checkout) = draft.source.checkout.clone() {
            return self.open_revision_checkout(draft, checkout, flow);
        }
        if let Some(file) = &draft.source.file
            && file.owners.len() > 1
        {
            let rows = self.revision_checkouts(file.owners.iter().cloned(), flow);
            let mut list = Choices::new("Choose checkout", "Recorded or listed owners of this path", rows);
            list.selected = 0;
            draft.push(Page::Choices(list));
            return;
        }
        if self.model.roots.len() == 1 {
            let checkout = CheckoutId(self.model.roots[0].path.clone());
            return self.open_revision_checkout(draft, checkout, flow);
        }
        let ids = self.model.roots.iter().map(|r| CheckoutId(r.path.clone()));
        let mut list = Choices::new(
            "Choose checkout",
            "Browse locally available Git revisions",
            self.revision_checkouts(ids, flow),
        );
        list.selected = self.target;
        draft.push(Page::Choices(list));
    }

    fn revision_checkouts(&self, ids: impl Iterator<Item = CheckoutId>, flow: RevisionFlow) -> Vec<ChoiceRow> {
        ids.map(|id| {
            let label = checkout_label(&self.model, &id);
            let suffix = if self.model.checkout_root(&id) == Some(self.target) { " · current target" } else { "" };
            ChoiceRow::new(format!("{label}{suffix}"), Choice::RevisionCheckout(id, flow))
        })
        .collect()
    }

    pub(super) fn open_revision_checkout(&mut self, draft: &mut GitActions, checkout: CheckoutId, flow: RevisionFlow) {
        draft.push(Page::Loading);
        if let Some(refs) = draft.catalogues.iter().find(|(root, _)| *root == checkout).map(|(_, refs)| refs.clone()) {
            self.open_catalogue(draft, checkout, flow, refs);
        } else {
            self.load_actions(draft, Read::Refs { checkout, flow });
        }
    }

    fn open_catalogue(
        &mut self,
        draft: &mut GitActions,
        checkout: CheckoutId,
        flow: RevisionFlow,
        catalogue: Arc<ActionRefs>,
    ) {
        let head = presets::head_pin(&catalogue);
        let observed_index = match flow {
            RevisionFlow::Compare(index) => index,
            RevisionFlow::Tree => draft.source.observed.iter().position(|row| row.checkout == checkout),
        };
        let observed = observed_index.and_then(|i| draft.source.observed.get(i));
        let mut saved: Vec<Pin> = Vec::new();
        let pinned = draft.source.saved.as_ref().filter(|(root, _)| *root == checkout).map(|(_, pin)| pin);
        let other_observations = draft
            .source
            .observed
            .iter()
            .enumerate()
            .filter_map(|(i, row)| (row.checkout == checkout && Some(i) != observed_index).then_some(row));
        for row in observed.into_iter().chain(other_observations) {
            for fact in &row.facts {
                if let Some(oid) = &fact.commit
                    && !saved.iter().any(|pin| pin.oid == *oid)
                {
                    saved.push(Pin::new(oid.clone(), format!("Observed HEAD · {}", stamp(fact.latest))));
                }
            }
        }
        let recorded_tip = observed
            .and_then(|entry| entry.facts.iter().find_map(|fact| fact.commit.as_ref()))
            .and_then(|oid| saved.iter().find(|pin| pin.oid == *oid))
            .cloned();
        let branch_tip = observed.and_then(|row| row.branch.as_ref()).and_then(|name| {
            catalogue.refs.iter().find(|r| r.full_ref == *name).map(|r| {
                let mut pin = Pin::from_ref(r);
                pin.label = format!("Observed on {} · tip now", r.display);
                pin
            })
        });
        let prefer_saved =
            draft.source.historical || matches!(draft.source.id, SourceId::Event(_) | SourceId::Interval(_));
        let suggested = if prefer_saved {
            recorded_tip.or_else(|| pinned.cloned()).or(branch_tip)
        } else {
            branch_tip.or(recorded_tip)
        }
        .or_else(|| matches!(draft.source.id, SourceId::Other).then(|| head.clone()).flatten());
        if let Some(pin) = pinned
            && !saved.iter().any(|other| other.oid == pin.oid)
        {
            saved.push(pin.clone());
        }
        let mut decorations: HashMap<Oid, Vec<usize>> = HashMap::new();
        for (i, reference) in catalogue.refs.iter().enumerate() {
            decorations.entry(reference.commit.clone()).or_default().push(i);
        }
        draft.revisions = Some(CheckoutGraph { checkout, catalogue, saved, head, graph: None, decorations });
        match (flow, suggested) {
            (RevisionFlow::Compare(_), Some(subject)) => self.replace_with_graph(draft, RevisionUse::Subject, subject),
            (flow, _) => {
                let usage = match flow {
                    RevisionFlow::Tree => RevisionUse::Tree,
                    _ => RevisionUse::Subject,
                };
                let list = draft.revision_list(usage);
                draft.replace(Page::Revisions(list));
            }
        }
    }

    fn replace_with_graph(&mut self, draft: &mut GitActions, usage: RevisionUse, subject: Pin) {
        let state = draft.revisions.as_mut().unwrap();
        let base = (usage != RevisionUse::Tree).then(|| presets::suggest_base(&state.catalogue, &subject)).flatten();
        state.graph = Some(Graph::new(usage, subject, base));
        draft.replace(Page::Graph);
        self.load_range(draft, 0);
    }

    pub(super) fn load_range(&mut self, draft: &mut GitActions, skip: usize) {
        let state = draft.revisions.as_ref().unwrap();
        let graph = state.graph.as_ref().unwrap();
        self.load_actions(
            draft,
            Read::Range {
                checkout: state.checkout.clone(),
                tip: graph.subject.oid.clone(),
                base: graph.base.as_ref().map(|pin| pin.oid.clone()),
                skip,
            },
        );
    }

    pub(super) fn load_walk(&mut self, draft: &mut GitActions, skip: usize) {
        let Page::Walk(walk) = &draft.frame().page else { return };
        self.load_actions(
            draft,
            Read::Walk {
                checkout: draft.revisions.as_ref().unwrap().checkout.clone(),
                tip: walk.anchor.oid.clone(),
                skip,
            },
        );
    }

    pub(super) fn load_actions(&mut self, draft: &mut GitActions, request: Read) {
        let result = self.send_query(|request_id| match &request {
            Read::Refs { checkout, .. } => GitRequest::ActionRefs { request_id, checkout: checkout.clone() },
            Read::Range { checkout, tip, base, skip } => GitRequest::ActionRange {
                request_id,
                checkout: checkout.clone(),
                tip: tip.clone(),
                base: base.clone(),
                skip: *skip,
            },
            Read::Walk { checkout, tip, skip } => GitRequest::ActionRange {
                request_id,
                checkout: checkout.clone(),
                tip: tip.clone(),
                base: None,
                skip: *skip,
            },
        });
        let (pending, error) = match result {
            Ok(id) => (Some(id), None),
            Err(error) => (None, Some(action_label(&error))),
        };
        draft.frame_mut().load = Some(Load { request, pending, error });
    }

    pub(crate) fn is_git_actions_reply(&self, request_id: u64) -> bool {
        self.ui
            .git_actions
            .as_ref()
            .and_then(|draft| draft.frame().load.as_ref())
            .is_some_and(|load| load.pending == Some(request_id))
    }

    pub(crate) fn handle_git_actions_reply(&mut self, result: Result<GitAnswer, String>) -> bool {
        let mut draft = self.ui.git_actions.take().expect("matched draft query");
        let mut load = draft.frame_mut().load.take().expect("matched draft load");
        load.pending = None;
        match (&load.request, result) {
            (Read::Refs { checkout, flow }, Ok(GitAnswer::ActionRefs(catalogue))) => {
                draft.catalogues.push((checkout.clone(), catalogue.clone()));
                self.open_catalogue(&mut draft, checkout.clone(), *flow, catalogue);
            }
            (Read::Range { .. }, Ok(GitAnswer::ActionRange(page))) => {
                let graph = draft.revisions.as_mut().unwrap().graph.as_mut().unwrap();
                let old = graph.range.rows.len();
                let more_selected = matches!(graph.row(draft.pages.last().unwrap().selected), Some(GraphRow::More));
                graph.range.append(&page);
                graph.loaded = true;
                graph.build_order();
                if more_selected {
                    draft.frame_mut().selected =
                        old.min(draft.revisions.as_ref().unwrap().graph.as_ref().unwrap().len() - 1);
                }
            }
            (Read::Walk { .. }, Ok(GitAnswer::ActionRange(page))) => {
                let Page::Walk(walk) = &mut draft.frame_mut().page else { unreachable!() };
                walk.range.append(&page);
            }
            (_, result) => {
                load.error = Some(result.err().map_or_else(|| "Unexpected Git reply".into(), |e| action_label(&e)));
                draft.frame_mut().load = Some(load);
            }
        }
        self.ui.git_actions = Some(draft);
        true
    }

    pub(super) fn open_walk(&mut self, draft: &mut GitActions, usage: RevisionUse, anchor: Pin) {
        draft.push(Page::Walk(Walk { usage, anchor, range: Range::default() }));
        self.load_walk(draft, 0);
    }

    pub(super) fn select_revision(&mut self, draft: &mut GitActions, usage: RevisionUse, pin: Pin) {
        // Return to the graph that opened this chooser, if there was one. Otherwise push
        // the first graph above the revision chooser, preserving its filter and cursor.
        let Some(i) = draft.pages.iter().rposition(|frame| matches!(frame.page, Page::Graph)) else {
            if matches!(draft.frame().page, Page::Walk(_)) {
                draft.pages.pop();
            }
            draft.push(Page::Loading);
            return self.replace_with_graph(draft, usage, pin);
        };
        draft.pages.truncate(i + 1);
        let state = draft.revisions.as_mut().unwrap();
        let graph = state.graph.as_mut().unwrap();
        match usage {
            RevisionUse::Subject | RevisionUse::Tree => {
                graph.subject = pin;
                if usage == RevisionUse::Subject && graph.base_reason != "chosen explicitly" {
                    let (base, reason) = presets::suggest_base(&state.catalogue, &graph.subject)
                        .map_or((None, String::new()), |(base, reason)| (Some(base), reason));
                    graph.base = base;
                    graph.base_reason = reason;
                    if graph.base.is_none() {
                        graph.question = Question::Tips;
                    }
                }
            }
            RevisionUse::Base => {
                graph.base = Some(pin);
                graph.base_reason = "chosen explicitly".into();
            }
            RevisionUse::From | RevisionUse::To => {
                graph.overrides[usize::from(usage == RevisionUse::To)] = Some(Endpoint::Commit(pin));
                if let Some(load) =
                    draft.frame().load.as_ref().filter(|load| load.pending.is_none() && load.error.is_none())
                {
                    self.load_actions(draft, load.request.clone());
                }
                return;
            }
        }
        graph.reset_range();
        draft.frame_mut().selected = 0;
        self.load_range(draft, 0);
    }

    pub(super) fn graph_key(&mut self, draft: &mut GitActions, code: KeyCode) {
        let selected = draft.frame().selected;
        let state = draft.revisions.as_mut().unwrap();
        let graph = state.graph.as_mut().unwrap();
        let tree = graph.usage == RevisionUse::Tree;
        match code {
            KeyCode::Char('b') if !tree => draft.open_revision_list(RevisionUse::Base),
            KeyCode::Char('r') => draft.open_revision_list(if tree { RevisionUse::Tree } else { RevisionUse::Subject }),
            KeyCode::Char('m') if !tree => {
                let custom = graph.custom();
                let rows = Question::ALL
                    .iter()
                    .copied()
                    .map(|q| {
                        let disabled = graph.disabled(q, draft.source.historical, state.head.as_ref());
                        let label = if q == graph.question && !custom {
                            format!("{} · applied", q.label())
                        } else {
                            q.label().into()
                        };
                        let mut row = ChoiceRow::new(label, Choice::Question(q));
                        row.disabled = disabled;
                        row
                    })
                    .collect();
                let heading = if custom {
                    "Custom endpoints apply; choosing a question resets them"
                } else {
                    "Choose what From and To mean"
                };
                let mut choices = Choices::new("Comparison question", heading, rows);
                choices.selected = Question::ALL.iter().position(|q| *q == graph.question).unwrap_or(0);
                draft.push(Page::Choices(choices));
            }
            KeyCode::Char(key @ ('f' | 't')) if !tree || key == 't' => {
                let side = usize::from(key == 't');
                if let Some(c) = graph.commit(selected) {
                    graph.overrides[side] = Some(Endpoint::Commit(Pin::new(c.oid.clone(), c.subject.clone())));
                } else if matches!(graph.row(selected), Some(GraphRow::Other)) {
                    draft.open_revision_list(if tree {
                        RevisionUse::Tree
                    } else if side == 0 {
                        RevisionUse::From
                    } else {
                        RevisionUse::To
                    });
                }
            }
            KeyCode::Enter => match graph.row(selected) {
                Some(GraphRow::More) => {
                    if let Some(skip) = graph.range.next_skip
                        && draft.frame().load.as_ref().is_none_or(|load| load.pending.is_none())
                    {
                        self.load_range(draft, skip);
                    }
                }
                Some(GraphRow::Other) => {
                    draft.open_revision_list(if tree { RevisionUse::Tree } else { RevisionUse::To })
                }
                _ => {}
            },
            _ => {}
        }
    }

    pub(super) fn ref_key(&mut self, draft: &mut GitActions, code: KeyCode) {
        let selected = draft.frame().selected;
        let Page::Revisions(list) = &draft.frame().page else { return };
        let usage = list.usage;
        if let Some(pin) = list.pin(selected).cloned() {
            match code {
                KeyCode::Right | KeyCode::Char('l') => self.open_walk(draft, usage, pin),
                KeyCode::Enter if matches!(usage, RevisionUse::From | RevisionUse::To) => {
                    let rows = vec![
                        ChoiceRow::new("Use this revision".into(), Choice::Pin(usage, pin.clone())),
                        ChoiceRow::new("Browse earlier commits…".into(), Choice::Walk(usage, pin.clone())),
                    ];
                    draft.push(Page::Choices(Choices::new(usage.title(), &pin.display(), rows)));
                }
                KeyCode::Enter => self.select_revision(draft, usage, pin),
                _ => {}
            }
        }
    }

    pub(super) fn walk_key(&mut self, draft: &mut GitActions) {
        let frame = draft.frame();
        let Page::Walk(walk) = &frame.page else { return };
        if let Some(row) = walk.range.rows.get(frame.selected) {
            let commit = &row.commit;
            let pin = if commit.oid == walk.anchor.oid {
                walk.anchor.clone()
            } else {
                Pin::new(commit.oid.clone(), commit.subject.clone())
            };
            self.select_revision(draft, walk.usage, pin);
        } else if let Some(skip) = walk.range.next_skip
            && frame.load.as_ref().is_none_or(|load| load.pending.is_none())
        {
            self.load_walk(draft, skip);
        }
    }
}

impl GitActions {
    pub(super) fn revision_list(&self, usage: RevisionUse) -> RevisionList {
        let state = self.revisions.as_ref().unwrap();
        RevisionList::new(usage, state.head.clone(), state.saved.clone(), &state.catalogue)
    }

    fn open_revision_list(&mut self, usage: RevisionUse) {
        self.push(Page::Revisions(self.revision_list(usage)));
    }

    pub(super) fn choose_question(&mut self, question: Question) {
        let graph = self.revisions.as_mut().unwrap().graph.as_mut().unwrap();
        graph.question = question;
        graph.overrides = [None, None];
    }
}

fn branch_label(reference: &str) -> &str {
    reference.strip_prefix("refs/heads/").unwrap_or(reference)
}
