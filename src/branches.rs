//! Recorded checkout attribution independent of timeline visibility.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use crate::context::{
    CheckoutContext, CheckoutTransition, ContextId, CoverageGap, EventContext, HeadState, TimeEvidence,
    TransitionReason,
};
use crate::model::{FileEvent, Model, Scope, Ts};
use crate::projection::ActivityProjection;
use crate::reflog::Estimate;
use crate::tree::{FileOwner, FilesView, Node, NodeKey};

pub enum BoundsEvidence<'a> {
    Observed(&'a CheckoutContext),
    Gap(&'a CoverageGap),
    Switch(&'a CheckoutTransition),
    Ambiguous,
    Unknown,
    NotApplicable,
}

pub fn recorded_event(e: &FileEvent) -> Option<(usize, EventContext, (Ts, Ts))> {
    let (Scope::Project(root), TimeEvidence::Recorded) = (e.scope, e.time_evidence) else { return None };
    let range = e.observation.as_ref().map_or((e.start, e.end), |o| (o.received_at, o.received_at));
    Some((root, e.context, range))
}

pub fn overlaps((start, end): (Ts, Ts), first: Ts, last: Option<Ts>) -> bool {
    end > first && last.is_none_or(|last| first < last && start < last)
}

fn endpoints<'a>(
    model: &'a Model,
    t: &CheckoutTransition,
    here: impl Fn(&CheckoutContext) -> bool,
) -> Option<[&'a CheckoutContext; 2]> {
    if t.reason != TransitionReason::HeadChanged {
        return None;
    }
    let context = |id| model.context_history.contexts.get(&id).filter(|c| here(c));
    Some([context(t.from?)?, context(t.to?)?])
}

pub fn classify_bounds(model: &Model, root: usize, context: EventContext, range: (Ts, Ts)) -> BoundsEvidence<'_> {
    let journal = &model.context_history;
    let here = |checkout: &_| model.checkout_root(checkout) == Some(root);
    if let EventContext::Observed(id) = context
        && let Some(c) = journal.contexts.get(&id).filter(|c| here(&c.checkout))
    {
        return BoundsEvidence::Observed(c);
    }
    if let Some(gap) = journal.gaps.iter().find(|g| here(&g.checkout) && overlaps(range, g.start, g.end)) {
        return BoundsEvidence::Gap(gap);
    }
    if context == EventContext::Uncertain {
        let mut matching =
            journal.transitions.iter().filter(|t| here(&t.checkout) && overlaps(range, t.earliest, Some(t.latest)));
        if let Some(t) = matching.next()
            && matching.next().is_none()
            && endpoints(model, t, |c| here(&c.checkout)).is_some()
        {
            return BoundsEvidence::Switch(t);
        }
        return BoundsEvidence::Ambiguous;
    }
    BoundsEvidence::Unknown
}

pub fn local_branch(context: &CheckoutContext) -> Option<&str> {
    let HeadState::Symbolic { full_ref, .. } = &context.head else { return None };
    full_ref.strip_prefix("refs/heads/").filter(|name| !name.is_empty())
}

pub fn branch_switch<'a>(model: &'a Model, t: &CheckoutTransition) -> Option<(&'a str, &'a str)> {
    let root = model.checkout_root(&t.checkout)?;
    let [from, to] = endpoints(model, t, |c| model.checkout_root(&c.checkout) == Some(root))?;
    let (from, to) = (local_branch(from)?, local_branch(to)?);
    (from != to).then_some((from, to))
}

pub fn valid_transition(model: &Model, t: &CheckoutTransition) -> bool {
    model
        .checkout_root(&t.checkout)
        .is_some_and(|root| endpoints(model, t, |c| model.checkout_root(&c.checkout) == Some(root)).is_some())
}

#[derive(Clone, Copy)]
enum Tag {
    Observed(ContextId),
    Gap(usize),
    Switch(usize),
    Estimated { root: usize, estimate: usize },
    Ambiguous,
    Unknown,
    NotApplicable,
}

#[derive(Default)]
pub struct BranchIndex {
    revision: Option<u64>,
    tags: Vec<Tag>,
    mapped_git: bool,
    estimated: bool,
    /// Any checkout context mapped to a root, Git or not.
    mapped_any: bool,
}

#[derive(Clone, Copy)]
struct Query {
    event: usize,
    start: Ts,
    end: Ts,
    uncertain: bool,
}

type Interval = (Ts, Option<Ts>, usize);

#[derive(Clone, Copy)]
struct Matches {
    count: usize,
    first: usize,
}

impl Matches {
    const EMPTY: Self = Self { count: 0, first: usize::MAX };

    fn add(&mut self, other: Self) {
        self.count += other.count;
        self.first = self.first.min(other.first);
    }
}

#[derive(Clone, Copy)]
enum Edges {
    Open,
    Closed,
}

impl Edges {
    fn before(self, a: Ts, b: Ts) -> bool {
        a < b || (matches!(self, Self::Closed) && a == b)
    }
}

/// Sweep by decreasing operation start. A Fenwick prefix over interval starts
/// counts every active candidate and preserves the original journal priority.
fn sweep(
    intervals: &mut Vec<Interval>,
    edges: Edges,
    queries: impl Iterator<Item = Query>,
    mut apply: impl FnMut(Query, Matches),
) {
    intervals.retain(|(first, last, _)| last.is_none_or(|last| edges.before(*first, last)));
    let mut starts: Vec<_> = intervals.iter().map(|&(first, _, _)| first).collect();
    starts.sort_unstable();
    starts.dedup();
    intervals.sort_unstable_by_key(|&(_, last, _)| (last.is_some(), std::cmp::Reverse(last)));
    let mut pending = intervals.iter().peekable();
    let mut prefix = vec![Matches::EMPTY; starts.len() + 1];
    for q in queries {
        while pending.peek().is_some_and(|&&(_, last, _)| last.is_none_or(|last| edges.before(q.start, last))) {
            let &(first, _, index) = pending.next().unwrap();
            let mut pos = starts.partition_point(|&s| s < first) + 1;
            while pos < prefix.len() {
                prefix[pos].add(Matches { count: 1, first: index });
                pos += pos & pos.wrapping_neg();
            }
        }
        let mut pos = starts.partition_point(|&s| edges.before(s, q.end));
        let mut matching = Matches::EMPTY;
        while pos > 0 {
            matching.add(prefix[pos]);
            pos &= pos - 1;
        }
        apply(q, matching);
    }
}

impl BranchIndex {
    pub fn refresh(&mut self, model: &Model) {
        if self.revision == Some(model.revision) {
            return;
        }
        let mut roots: HashMap<&Path, usize> = HashMap::new();
        for (i, root) in model.roots.iter().enumerate() {
            for path in std::iter::once(&root.path).chain(root.aliases.iter()) {
                roots.entry(path).or_insert(i);
            }
        }
        let journal = &model.context_history;
        let contexts: HashMap<_, _> =
            journal.contexts.iter().filter_map(|(&id, c)| Some((id, *roots.get(c.checkout.0.as_path())?))).collect();
        self.mapped_git = contexts.keys().any(|id| journal.contexts[id].head != HeadState::NonGit);
        self.estimated = false;
        self.mapped_any = !contexts.is_empty();
        self.tags.clear();
        self.tags.reserve(model.events.len());
        let mut queries = vec![Vec::new(); model.roots.len()];
        for (event, e) in model.events.iter().enumerate() {
            let tag = match recorded_event(e) {
                Some((root, EventContext::Observed(id), _)) if contexts.get(&id) == Some(&root) => Tag::Observed(id),
                Some((root, context, (start, end))) => {
                    let uncertain = context == EventContext::Uncertain;
                    if let Some(queries) = queries.get_mut(root) {
                        queries.push(Query { event, start, end, uncertain });
                    }
                    if uncertain { Tag::Ambiguous } else { Tag::Unknown }
                }
                None if matches!(e.scope, Scope::Project(_)) => Tag::Unknown,
                None => Tag::NotApplicable,
            };
            self.tags.push(tag);
        }
        let mut gaps = vec![Vec::new(); queries.len()];
        let mut transitions = vec![Vec::new(); queries.len()];
        for (i, g) in journal.gaps.iter().enumerate() {
            if let Some(&root) = roots.get(g.checkout.0.as_path()) {
                gaps[root].push((g.start, g.end, i));
            }
        }
        for (i, t) in journal.transitions.iter().enumerate() {
            if let Some(&root) = roots.get(t.checkout.0.as_path()) {
                transitions[root].push((t.earliest, Some(t.latest), i));
            }
        }
        let mut coverage = vec![Vec::new(); model.reflogs.len().min(queries.len())];
        for (&id, &root) in &contexts {
            if let Some(intervals) = coverage.get_mut(root)
                && !model.reflogs[root].is_empty()
            {
                let c = &journal.contexts[&id];
                intervals.push((c.first_observed, Some(c.last_observed), 0));
            }
        }
        let mut candidates = Vec::new();
        for (root, queries) in queries.iter_mut().enumerate() {
            queries.sort_unstable_by_key(|q| std::cmp::Reverse(q.start));
            sweep(&mut gaps[root], Edges::Open, queries.iter().copied(), |q, m| {
                if m.count > 0 {
                    self.tags[q.event] = Tag::Gap(m.first);
                }
            });
            let has_reflog = model.reflogs.get(root).is_some_and(|log| !log.is_empty());
            queries.retain(|q| match self.tags[q.event] {
                Tag::Ambiguous => true,
                Tag::Unknown => {
                    has_reflog && model.events[q.event].context == EventContext::Unknown && q.start <= q.end
                }
                _ => false,
            });
            sweep(&mut transitions[root], Edges::Open, queries.iter().copied(), |q, m| {
                if q.uncertain
                    && m.count == 1
                    && endpoints(model, &journal.transitions[m.first], |c| contexts.get(&c.id) == Some(&root)).is_some()
                {
                    self.tags[q.event] = Tag::Switch(m.first);
                } else if !q.uncertain && m.count == 0 {
                    candidates.push(q);
                }
            });
            if !candidates.is_empty() {
                // Unlike gaps and switches, recorded contexts include both observed endpoints.
                sweep(&mut coverage[root], Edges::Closed, candidates.drain(..), |q, m| {
                    if m.count == 0
                        && let Some((estimate, _)) = model.reflog_estimate(root, q.start, q.end)
                    {
                        self.tags[q.event] = Tag::Estimated { root, estimate };
                        self.estimated = true;
                    }
                });
            }
        }
        self.revision = Some(model.revision);
    }

    pub fn has_mapped_git(&self, model: &Model) -> bool {
        self.revision == Some(model.revision) && self.mapped_git
    }

    pub fn has_estimates(&self, model: &Model) -> bool {
        self.revision == Some(model.revision) && self.estimated
    }

    pub fn estimate<'a>(&self, model: &'a Model, event: usize) -> Option<&'a Estimate> {
        if self.revision != Some(model.revision) {
            return None;
        }
        let &Tag::Estimated { root, estimate } = self.tags.get(event)? else { return None };
        model.reflogs.get(root)?.get(estimate)
    }

    /// Checkout context was recorded for some root, even if none of it is Git.
    pub fn has_mapped_context(&self, model: &Model) -> bool {
        self.revision == Some(model.revision) && self.mapped_any
    }

    pub fn evidence<'a>(&self, model: &'a Model, event: usize) -> BoundsEvidence<'a> {
        let fallback = || {
            if model.events.get(event).is_some_and(|e| matches!(e.scope, Scope::Project(_))) {
                BoundsEvidence::Unknown
            } else {
                BoundsEvidence::NotApplicable
            }
        };
        if self.revision != Some(model.revision) {
            return fallback();
        }
        let journal = &model.context_history;
        match self.tags.get(event).copied() {
            Some(Tag::Observed(id)) => journal.contexts.get(&id).map_or_else(fallback, BoundsEvidence::Observed),
            Some(Tag::Gap(i)) => journal.gaps.get(i).map_or_else(fallback, BoundsEvidence::Gap),
            Some(Tag::Switch(i)) => journal.transitions.get(i).map_or_else(fallback, BoundsEvidence::Switch),
            Some(Tag::Ambiguous) => BoundsEvidence::Ambiguous,
            Some(Tag::Unknown | Tag::Estimated { .. }) => BoundsEvidence::Unknown,
            Some(Tag::NotApplicable) => BoundsEvidence::NotApplicable,
            None => fallback(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum LaneKey {
    Named { name: Arc<str>, root: Option<usize> },
    Unassigned,
}

pub const LANE_LIMIT: usize = 6;

pub fn palette_hash(model: &Model, name: &str, root: Option<usize>) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    let mut add = |byte| {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
    };
    if let Some(root) = root {
        for &byte in model.roots[root].path.as_os_str().as_encoded_bytes() {
            add(byte);
        }
        add(0);
    }
    for byte in name.bytes() {
        add(byte);
    }
    hash
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Unassigned {
    Gap,
    Switching,
    Uncertain,
    Unknown,
    Detached,
    NonGit,
    OtherRef,
}

impl Unassigned {
    pub fn text(self) -> &'static str {
        match self {
            Self::Gap => "? gap",
            Self::Switching => "? switching",
            Self::Uncertain => "? uncertain",
            Self::Unknown => "? unknown",
            Self::Detached => "detached",
            Self::NonGit => "non-Git",
            Self::OtherRef => "other ref",
        }
    }
}

pub fn unassigned(model: &Model, evidence: BoundsEvidence<'_>) -> Unassigned {
    match evidence {
        BoundsEvidence::Observed(c) => match c.head {
            HeadState::Detached(_) => Unassigned::Detached,
            HeadState::NonGit => Unassigned::NonGit,
            HeadState::Symbolic { .. } => Unassigned::OtherRef,
        },
        BoundsEvidence::Gap(_) => Unassigned::Gap,
        BoundsEvidence::Switch(t) if branch_switch(model, t).is_some() => Unassigned::Switching,
        BoundsEvidence::Switch(_) | BoundsEvidence::Ambiguous => Unassigned::Uncertain,
        BoundsEvidence::Unknown | BoundsEvidence::NotApplicable => Unassigned::Unknown,
    }
}

impl LaneKey {
    pub fn label(&self, model: &Model) -> String {
        self.format(model, "━")
    }

    fn format(&self, model: &Model, mark: &str) -> String {
        let escape = |text: &str| {
            let mut out = String::with_capacity(text.len());
            for c in text.chars() {
                if c.is_control() {
                    out.extend(c.escape_default());
                } else {
                    out.push(c);
                }
            }
            out
        };
        match self {
            Self::Unassigned => "? Unassigned".into(),
            Self::Named { name, root: None } => format!("{mark} {}", escape(name)),
            Self::Named { name, root: Some(root) } => {
                format!("{mark} {}:{}", escape(&model.roots[*root].label), escape(name))
            }
        }
    }
}

pub struct Lane {
    pub key: LaneKey,
    pub events: Vec<usize>,
    pub estimated_only: bool,
}

impl Lane {
    pub fn label(&self, model: &Model) -> String {
        if self.estimated_only { self.key.format(model, "≈") } else { self.key.label(model) }
    }
}

#[derive(Default)]
pub struct BranchBand {
    pub lanes: Vec<Lane>,
    pub hidden: usize,
    /// Zero means the event has no visible lane; otherwise stores lane index plus one.
    event_lanes: Vec<usize>,
    pub activity_roots: HashMap<usize, Vec<usize>>,
}

impl BranchBand {
    pub fn named_count(&self) -> usize {
        self.lanes.len() - usize::from(self.lanes.last().is_some_and(|l| l.key == LaneKey::Unassigned))
    }

    pub fn equivalent(&self, key: &LaneKey, target: usize) -> Option<usize> {
        self.lanes.iter().position(|lane| lane.key == *key).or_else(|| {
            let LaneKey::Named { name, root } = key else { return None };
            let matches = |lane: &Lane, prefer_target: bool| match &lane.key {
                LaneKey::Named { name: other, root: to } if name == other => match (*root, *to) {
                    (Some(_), None) => true,
                    (None, Some(to)) => !prefer_target || to == target,
                    _ => false,
                },
                _ => false,
            };
            self.lanes
                .iter()
                .position(|l| matches(l, true))
                .or_else(|| self.lanes.iter().position(|l| matches(l, false)))
        })
    }
}

impl BranchBand {
    pub fn lane_of(&self, event: usize) -> Option<usize> {
        self.event_lanes.get(event)?.checked_sub(1)
    }

    pub fn build(
        model: &Model,
        evidence: &BranchIndex,
        projection: &ActivityProjection,
        view: FilesView,
        nodes: &[Node],
    ) -> Self {
        if !evidence.has_mapped_git(model) && !evidence.has_estimates(model) {
            return Self::default();
        }
        let checkout = projection.checkout.as_ref().map(|c| model.checkout_root(c));
        let mut names = HashMap::<&str, Arc<str>>::new();
        let mut grouped = HashMap::<LaneKey, (Vec<usize>, bool)>::new();
        for (i, e) in model.events.iter().enumerate() {
            let Scope::Project(root) = e.scope else { continue };
            if checkout.is_some_and(|want| want != Some(root))
                || projection.cutoff.is_some_and(|at| e.end > at)
                || !model.event_visible(e)
            {
                continue;
            }
            let estimate = evidence.estimate(model, i);
            let name = match evidence.evidence(model, i) {
                BoundsEvidence::Observed(c) => local_branch(c),
                _ => estimate.map(|est| est.branch.as_ref()),
            };
            let key = name.map_or(LaneKey::Unassigned, |raw| LaneKey::Named {
                name: names.entry(raw).or_insert_with(|| Arc::from(raw)).clone(),
                root: (view == FilesView::Separate).then_some(root),
            });
            let (members, has_non_estimated) = grouped.entry(key).or_default();
            if projection.visible(model, i) {
                members.push(i);
                *has_non_estimated |= estimate.is_none();
            }
        }
        let mut band = Self::default();
        band.lanes.extend(grouped.into_iter().filter_map(|(key, (events, has_non_estimated))| {
            if events.is_empty() {
                band.hidden += 1;
                None
            } else {
                Some(Lane { key, events, estimated_only: !has_non_estimated })
            }
        }));
        band.lanes.sort_unstable_by(|a, b| match (&a.key, &b.key) {
            (LaneKey::Named { name: a, root: ar }, LaneKey::Named { name: b, root: br }) => {
                // The default branch leads each checkout's lanes; the rest stay alphabetical.
                let label = |root: Option<usize>| root.map(|r| model.roots[r].label.as_str());
                let rest = |name: &str| !matches!(name, "main" | "master");
                (label(*ar), rest(a), a, ar).cmp(&(label(*br), rest(b), b, br))
            }
            (LaneKey::Unassigned, LaneKey::Unassigned) => std::cmp::Ordering::Equal,
            (_, LaneKey::Unassigned) => std::cmp::Ordering::Less,
            (LaneKey::Unassigned, _) => std::cmp::Ordering::Greater,
        });
        if !band.lanes.is_empty() {
            band.event_lanes.resize(model.events.len(), 0);
            for (lane, row) in band.lanes.iter().enumerate() {
                for &i in &row.events {
                    band.event_lanes[i] = lane + 1;
                }
            }
        }
        if view == FilesView::Merged && model.roots.len() > 1 {
            let mut roots = Vec::new();
            for (i, node) in nodes.iter().enumerate() {
                if !matches!(node.key, NodeKey::File { owner: FileOwner::Merged, .. }) {
                    continue;
                }
                roots.clear();
                for &event in &node.events {
                    if band.lane_of(event).is_some()
                        && let Scope::Project(root) = model.events[event].scope
                        && !roots.contains(&root)
                    {
                        roots.push(root);
                    }
                }
                if roots.len() > 1 {
                    roots.sort_unstable();
                    band.activity_roots.insert(i, roots.clone());
                }
            }
        }
        band
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_matches_strict_bounds_and_journal_priority() {
        let at = |s| chrono::DateTime::from_timestamp(s, 0).unwrap();
        let intervals = [
            (at(8), Some(at(13)), 0),
            (at(9), None, 1),
            (at(3), Some(at(9)), 2),
            (at(8), Some(at(8)), 3),
            (at(8), Some(at(7)), 4),
            (at(3), Some(at(10)), 5),
        ];
        let queries = (0..=15).rev().flat_map(|start| {
            (start..=15).map(move |end| Query { event: 0, start: at(start), end: at(end), uncertain: true })
        });
        sweep(&mut intervals.to_vec(), Edges::Open, queries, |q, actual| {
            let expected: Vec<_> =
                intervals.iter().filter(|&&(start, end, _)| overlaps((q.start, q.end), start, end)).collect();
            assert_eq!((actual.count, actual.first), (expected.len(), expected.first().map_or(usize::MAX, |i| i.2)));
        });
    }

    fn at(s: i64) -> Ts {
        chrono::DateTime::from_timestamp(s, 0).unwrap()
    }

    fn id(sequence: u64) -> ContextId {
        ContextId { observer: uuid::Uuid::from_u128(u128::from(sequence % 2)), sequence }
    }

    /// Two checkouts (the first also reachable through an alias), overlapping, open, empty
    /// and inverted gaps, a same-ref and an index transition, and a nested transition.
    fn journal_model() -> Model {
        use crate::context::CheckoutId;
        let mut model = Model::new(vec!["/antty-branches-test/repo".into(), "/antty-branches-test/side".into()]);
        model.roots[0].aliases.push("/antty-branches-test/alias".into());
        let (repo, alias, side) = (
            CheckoutId("/antty-branches-test/repo".into()),
            CheckoutId("/antty-branches-test/alias".into()),
            CheckoutId("/antty-branches-test/side".into()),
        );
        let head = |name: &str| HeadState::Symbolic { full_ref: format!("refs/heads/{name}"), commit: None };
        let journal = &mut model.context_history;
        for (seq, checkout, head, first, last) in [
            (1, &repo, head("main"), 0, 10),
            (2, &alias, head("feature"), 20, 30),
            (3, &side, head("main"), 0, 100),
            (4, &repo, head("feature"), 40, 50),
            (5, &repo, HeadState::NonGit, 60, 70),
        ] {
            journal.contexts.insert(
                id(seq),
                CheckoutContext {
                    id: id(seq),
                    checkout: checkout.clone(),
                    head,
                    first_observed: at(first),
                    last_observed: at(last),
                },
            );
        }
        for (checkout, start, end) in [
            (&alias, 12, Some(18)),
            (&repo, 14, Some(16)),
            (&repo, 90, None),
            (&repo, 5, Some(5)),
            (&repo, 8, Some(6)),
            (&side, 50, Some(55)),
        ] {
            journal.gaps.push(CoverageGap {
                checkout: checkout.clone(),
                start: at(start),
                end: end.map(at),
                reason: "test".into(),
            });
        }
        for (checkout, from, to, earliest, latest, reason) in [
            (&repo, 1, 2, 10, 20, TransitionReason::HeadChanged),
            (&repo, 2, 4, 30, 40, TransitionReason::HeadChanged),
            (&repo, 2, 4, 35, 38, TransitionReason::IndexChanged),
            (&alias, 4, 5, 50, 60, TransitionReason::HeadChanged),
            (&repo, 5, 3, 72, 80, TransitionReason::HeadChanged),
            (&repo, 5, 5, 75, 75, TransitionReason::HeadChanged),
        ] {
            journal.transitions.push(CheckoutTransition {
                checkout: checkout.clone(),
                from: Some(id(from)),
                to: Some(id(to)),
                earliest: at(earliest),
                latest: at(latest),
                reason,
            });
        }
        model.revision += 1;
        model
    }

    fn event(scope: Scope, start: i64, end: i64, context: EventContext, time: TimeEvidence) -> FileEvent {
        use crate::model::{EventDetail, TouchKind, TouchSource};
        FileEvent {
            who: Model::YOU,
            rel: "f.rs".into(),
            scope,
            kind: TouchKind::Write,
            source: TouchSource::Watcher,
            start: at(start),
            end: at(end),
            tool_call_id: None,
            detail: EventDetail::None,
            context,
            time_evidence: time,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        }
    }

    #[test]
    fn indexed_evidence_matches_point_classification() {
        let mut model = journal_model();
        let contexts = [
            EventContext::Unknown,
            EventContext::Uncertain,
            EventContext::Observed(id(1)),
            EventContext::Observed(id(3)),
            EventContext::Observed(id(9)),
        ];
        for root in 0..2 {
            for start in (0..=100).step_by(3) {
                for len in [0, 1, 4, 12] {
                    for context in contexts {
                        model.push_event(event(
                            Scope::Project(root),
                            start,
                            start + len,
                            context,
                            TimeEvidence::Recorded,
                        ));
                    }
                }
            }
        }
        let fallback = model.events.len();
        model.push_event(event(Scope::Project(0), 15, 15, EventContext::Uncertain, TimeEvidence::Fallback));
        model.push_event(event(Scope::WebFetch, 15, 15, EventContext::Observed(id(1)), TimeEvidence::Recorded));
        let mut index = BranchIndex::default();
        index.refresh(&model);
        let mut switches = 0;
        for (i, e) in model.events.iter().enumerate() {
            let actual = index.evidence(&model, i);
            let Some((root, context, range)) = recorded_event(e) else {
                let want_unknown = i == fallback;
                assert!(
                    matches!(
                        (&actual, want_unknown),
                        (BoundsEvidence::Unknown, true) | (BoundsEvidence::NotApplicable, false)
                    ),
                    "event {i}"
                );
                continue;
            };
            let same = match (actual, classify_bounds(&model, root, context, range)) {
                (BoundsEvidence::Observed(a), BoundsEvidence::Observed(b)) => std::ptr::eq(a, b),
                (BoundsEvidence::Gap(a), BoundsEvidence::Gap(b)) => std::ptr::eq(a, b),
                (BoundsEvidence::Switch(a), BoundsEvidence::Switch(b)) => {
                    switches += 1;
                    std::ptr::eq(a, b)
                }
                (BoundsEvidence::Ambiguous, BoundsEvidence::Ambiguous)
                | (BoundsEvidence::Unknown, BoundsEvidence::Unknown) => true,
                _ => false,
            };
            assert!(same, "event {i}: root {root} {context:?} {range:?}");
        }
        assert!(switches > 0, "the fixture exercises unique transitions");
    }

    #[test]
    fn estimates_only_unknown_recorded_time_outside_checkout_coverage() {
        let mut model = journal_model();
        model.install_reflogs(vec![crate::reflog::Reflog::parse(
            "old new -100 +0000\tcheckout: moving from feat to main",
            |_| false,
        )]);
        for (root, start, end, context, time) in [
            (0, -20, -10, EventContext::Unknown, TimeEvidence::Recorded),
            (0, -1, 2, EventContext::Unknown, TimeEvidence::Recorded),
            (0, -1, 0, EventContext::Unknown, TimeEvidence::Recorded),
            (0, -20, -10, EventContext::Unknown, TimeEvidence::Fallback),
            (0, 14, 16, EventContext::Unknown, TimeEvidence::Recorded),
            (0, -20, -10, EventContext::Observed(id(3)), TimeEvidence::Recorded),
            (0, 32, 33, EventContext::Uncertain, TimeEvidence::Recorded),
            (0, 32, 33, EventContext::Unknown, TimeEvidence::Recorded),
            (1, -20, -10, EventContext::Unknown, TimeEvidence::Recorded),
        ] {
            model.push_event(event(Scope::Project(root), start, end, context, time));
        }
        let mut index = BranchIndex::default();
        index.refresh(&model);
        assert!(index.has_estimates(&model));
        assert_eq!(index.estimate(&model, 0).map(|est| &*est.branch), Some("main"));
        assert!(matches!(index.evidence(&model, 0), BoundsEvidence::Unknown));
        assert!(matches!(index.evidence(&model, 4), BoundsEvidence::Gap(_)));
        assert!(matches!(index.evidence(&model, 6), BoundsEvidence::Switch(_)));
        for i in 1..model.events.len() {
            assert!(index.estimate(&model, i).is_none(), "event {i}");
        }
        let projection = ActivityProjection::unrestricted(&model);
        let band = BranchBand::build(&model, &index, &projection, FilesView::Merged, &[]);
        let lane = &band.lanes[band.lane_of(0).unwrap()];
        assert_eq!(lane.events, [0]);
        assert_eq!(lane.label(&model), "≈ main");

        let observed = model.events.len();
        model.push_event(event(Scope::Project(0), 2, 3, EventContext::Observed(id(1)), TimeEvidence::Recorded));
        index.refresh(&model);
        let projection = ActivityProjection::unrestricted(&model);
        let band = BranchBand::build(&model, &index, &projection, FilesView::Merged, &[]);
        assert_eq!(band.lane_of(0), band.lane_of(observed));
        assert_eq!(band.lanes[band.lane_of(0).unwrap()].label(&model), "━ main");

        model.install_reflogs(Vec::new());
        assert!(index.estimate(&model, 0).is_none());
        assert!(!index.has_estimates(&model));
        index.refresh(&model);
        assert!(!index.has_estimates(&model));
    }

    #[test]
    fn band_counts_hidden_lanes_only_for_placed_events() {
        use crate::projection::ActivityScope;
        let mut model = journal_model();
        for (root, start, context) in [(0, 2, id(1)), (0, 41, id(4)), (1, 3, id(3)), (0, 61, id(5))] {
            model.push_event(event(
                Scope::Project(root),
                start,
                start,
                EventContext::Observed(context),
                TimeEvidence::Recorded,
            ));
        }
        model.push_event(event(Scope::WebFetch, 4, 4, EventContext::Observed(id(1)), TimeEvidence::Recorded));
        let mut index = BranchIndex::default();
        index.refresh(&model);
        let labels = |band: &BranchBand| band.lanes.iter().map(|l| l.label(&model)).collect::<Vec<_>>();
        let all = ActivityProjection::unrestricted(&model);
        let merged = BranchBand::build(&model, &index, &all, FilesView::Merged, &[]);
        assert_eq!(labels(&merged), ["━ main", "━ feature", "? Unassigned"], "the default branch leads");
        assert_eq!(merged.lanes[0].events.len(), 2, "one merged lane across checkouts");
        let separate = BranchBand::build(&model, &index, &all, FilesView::Separate, &[]);
        assert_eq!(labels(&separate), ["━ repo:main", "━ repo:feature", "━ side:main", "? Unassigned"]);
        let checkout = model.roots[0].path.clone();
        let by_ref = ActivityProjection::build(
            &model,
            &ActivityScope::ObservedRef {
                checkout: crate::context::CheckoutId(checkout.clone()),
                full_ref: "refs/heads/feature".into(),
            },
            None,
            None,
            30,
        );
        let band = BranchBand::build(&model, &index, &by_ref, FilesView::Merged, &[]);
        assert_eq!((labels(&band), band.hidden), (vec!["━ feature".to_owned()], 2));
        let cut = ActivityProjection::build(
            &model,
            &ActivityScope::ObservedRef {
                checkout: crate::context::CheckoutId(checkout.clone()),
                full_ref: "refs/heads/feature".into(),
            },
            Some(&crate::context::CheckoutId(checkout)),
            Some(at(10)),
            30,
        );
        let band = BranchBand::build(&model, &index, &cut, FilesView::Merged, &[]);
        assert_eq!((band.lanes.len(), band.hidden), (0, 1), "other checkouts and later events are not hidden lanes");
    }
}
