//! One activity selection shared by every view: which events, spans, prompts, calls and usage belong
//! to the selected checkout context, independently of the tree's shape source.

use std::collections::{HashMap, HashSet};

use crate::context::{CheckoutId, ContextId, EventContext, HeadState, Oid, TimeEvidence};
use crate::model::{FileEvent, Model, ParticipantId, Span, Ts};

/// Where activity was observed. Branch names are labels within one checkout, never identities.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ActivityScope {
    All,
    Checkout(CheckoutId),
    ObservedRef {
        checkout: CheckoutId,
        full_ref: String,
    },
    Context(ContextId),
    /// Unknown and uncertain contexts (counted separately).
    Unknown,
    /// Known activity excluded by the base scope; never unknown activity.
    Outside(Box<ActivityScope>),
}

impl ActivityScope {
    /// The complement of `base`, unwrapping an existing complement instead of nesting it.
    pub fn outside(base: ActivityScope) -> Self {
        match base {
            ActivityScope::Outside(inner) => *inner,
            base => ActivityScope::Outside(Box::new(base)),
        }
    }

    fn matches_known(&self, model: &Model, id: ContextId) -> bool {
        let Some(c) = model.context_history.contexts.get(&id) else { return false };
        match self {
            ActivityScope::All => true,
            ActivityScope::Checkout(checkout) => c.checkout == *checkout,
            ActivityScope::ObservedRef { checkout, full_ref } => {
                c.checkout == *checkout && matches!(&c.head, HeadState::Symbolic { full_ref: r, .. } if r == full_ref)
            }
            ActivityScope::Context(want) => *want == id,
            ActivityScope::Unknown => false,
            ActivityScope::Outside(base) => !base.matches_known(model, id),
        }
    }

    /// Whether activity with this recorded context belongs to the scope.
    pub fn admits(&self, model: &Model, context: EventContext) -> bool {
        match (self, context) {
            (ActivityScope::All, _) => true,
            (ActivityScope::Unknown, ctx) => !matches!(ctx, EventContext::Observed(_)),
            (scope, EventContext::Observed(id)) => scope.matches_known(model, id),
            _ => false,
        }
    }
}

/// The shape FILES is built from; independent of activity scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeSource {
    Working,
    Pinned { checkout: CheckoutId, commit: Oid, tree: Oid, label: String },
}

/// Everything that selects what the views show; kept in `App`, never in `Model`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectionSpec {
    pub activity: ActivityScope,
    pub source: TreeSource,
    /// `:history`: the checkout and instant the shape is projected at; activity is cut there.
    pub history: Option<crate::history::HistoricalSpec>,
}

impl Default for ProjectionSpec {
    fn default() -> Self {
        ProjectionSpec { activity: ActivityScope::All, source: TreeSource::Working, history: None }
    }
}

impl ProjectionSpec {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

pub struct ActivityProjection {
    pub scope: ActivityScope,
    pub checkout: Option<CheckoutId>,
    pub cutoff: Option<Ts>,
    /// `Model::revision` this was built from; event indices are only meaningful for it.
    pub revision: u64,
    /// Per event index; `None` admits every event (the unrestricted projection).
    in_scope: Option<Vec<bool>>,
    spans: Option<Vec<Span>>,
    prompts: Option<Vec<bool>>,
    calls: Option<HashSet<(usize, String)>>,
    usage: Option<HashSet<(usize, String)>>,
    /// Visible (session/action-filtered) events left out as known-but-elsewhere, and with an
    /// unknown or uncertain context, at build time.
    pub outside: usize,
    pub unknown: usize,
    pub uncertain: usize,
}

impl ActivityProjection {
    /// Everything, as the default views have always shown it.
    pub fn unrestricted(model: &Model) -> Self {
        ActivityProjection {
            scope: ActivityScope::All,
            checkout: None,
            cutoff: None,
            revision: model.revision,
            in_scope: None,
            spans: None,
            prompts: None,
            calls: None,
            usage: None,
            outside: 0,
            unknown: 0,
            uncertain: 0,
        }
    }

    /// Scope, checkout and cutoff are independent intersections.
    pub fn build(
        model: &Model,
        scope: &ActivityScope,
        checkout: Option<&CheckoutId>,
        cutoff: Option<Ts>,
        idle_gap: i64,
    ) -> Self {
        if *scope == ActivityScope::All && checkout.is_none() && cutoff.is_none() {
            return Self::unrestricted(model);
        }
        let root = checkout.and_then(|c| model.checkout_root(c));
        let at_checkout = |r: Option<usize>| checkout.is_none() || (root.is_some() && r == root);
        let before = |t: Ts| cutoff.is_none_or(|c| t <= c);

        let mut in_scope = Vec::with_capacity(model.events.len());
        let (mut outside, mut unknown, mut uncertain) = (0, 0, 0);
        for e in &model.events {
            let placed = at_checkout(model.event_root(e)) && before(e.end);
            let admitted = placed && scope.admits(model, e.context);
            in_scope.push(admitted);
            if placed && !admitted && model.event_visible(e) {
                match e.context {
                    EventContext::Observed(_) => outside += 1,
                    EventContext::Unknown => unknown += 1,
                    EventContext::Uncertain => uncertain += 1,
                }
            }
        }

        let context_at = |root: Option<usize>, start: Ts, end: Ts, evidence: TimeEvidence| match root {
            Some(root) => model.resolve_context(root, start, end, evidence),
            None => EventContext::Unknown,
        };
        let prompts = model
            .prompts
            .iter()
            .map(|p| {
                let main = model.sessions.get(p.session).map(|s| s.main);
                let r = main.and_then(|who| model.execution_root(who, None));
                at_checkout(r) && before(p.at) && scope.admits(model, context_at(r, p.at, p.at, p.time_evidence))
            })
            .collect();
        let calls = model
            .tool_calls
            .iter()
            .filter(|((who, _), call)| {
                let r = model.execution_root(ParticipantId(*who), call.cwd.as_deref());
                at_checkout(r)
                    && before(call.start)
                    && scope.admits(model, context_at(r, call.start, call.start, call.time_evidence))
            })
            .map(|(key, _)| key.clone())
            .collect();
        let usage = model
            .usage
            .iter()
            .filter(|((who, _), u)| {
                let r = model.execution_root(ParticipantId(*who), u.cwd.as_deref());
                at_checkout(r) && before(u.at) && scope.admits(model, context_at(r, u.at, u.at, u.time_evidence))
            })
            .map(|(key, _)| key.clone())
            .collect();

        ActivityProjection {
            scope: scope.clone(),
            checkout: checkout.cloned(),
            cutoff,
            revision: model.revision,
            in_scope: Some(in_scope),
            spans: Some(scoped_spans(model, scope, root, checkout.is_some(), cutoff, idle_gap)),
            prompts: Some(prompts),
            calls: Some(calls),
            usage: Some(usage),
            outside,
            unknown,
            uncertain,
        }
    }

    pub fn is_unrestricted(&self) -> bool {
        self.in_scope.is_none()
    }

    /// The event belongs to the scope (before session/action filtering). FILES is built from
    /// these, so filtering never removes paths the scope contains.
    pub fn contains(&self, i: usize) -> bool {
        self.in_scope.as_ref().is_none_or(|v| v.get(i).copied().unwrap_or(false))
    }

    /// In scope and passing the session/action filters: what every view shows.
    pub fn visible(&self, model: &Model, i: usize) -> bool {
        self.contains(i) && model.events.get(i).is_some_and(|e| model.event_visible(e))
    }

    pub fn visible_events<'a>(&'a self, model: &'a Model) -> impl Iterator<Item = (usize, &'a FileEvent)> + 'a {
        model.events.iter().enumerate().filter(move |&(i, e)| self.contains(i) && model.event_visible(e))
    }

    pub fn spans<'a>(&'a self, model: &'a Model) -> &'a [Span] {
        self.spans.as_deref().unwrap_or(&model.spans)
    }

    pub fn prompt(&self, i: usize) -> bool {
        self.prompts.as_ref().is_none_or(|v| v.get(i).copied().unwrap_or(false))
    }

    pub fn call(&self, key: &(usize, String)) -> bool {
        self.calls.as_ref().is_none_or(|calls| calls.contains(key))
    }

    pub fn usage(&self, key: &(usize, String)) -> bool {
        self.usage.as_ref().is_none_or(|usage| usage.contains(key))
    }
}

/// Raw activity split at recorded boundaries, admitted per piece, then merged within the idle
/// gap only between pieces of one context. Fallback-timed activity is never placed.
fn scoped_spans(
    model: &Model,
    scope: &ActivityScope,
    root: Option<usize>,
    restricted: bool,
    cutoff: Option<Ts>,
    idle_gap: i64,
) -> Vec<Span> {
    let gap = chrono::Duration::seconds(idle_gap);
    let mut spans = Vec::new();
    let mut whos: Vec<_> = model.raw_intervals.keys().copied().collect();
    whos.sort_unstable();
    for who in whos {
        let pid = ParticipantId(who);
        let exec = model.execution_root(pid, None);
        if restricted && (root.is_none() || exec != root) {
            continue;
        }
        let boundaries = model.activity_boundaries(pid);
        let mut pieces: Vec<(Ts, Ts, EventContext)> = Vec::new();
        for interval in &model.raw_intervals[&who] {
            let end = cutoff.map_or(interval.end, |c| interval.end.min(c));
            if end < interval.start {
                continue;
            }
            if interval.time_evidence == TimeEvidence::Fallback || exec.is_none() {
                if scope.admits(model, EventContext::Unknown) {
                    pieces.push((interval.start, end, EventContext::Unknown));
                }
                continue;
            }
            let mut start = interval.start;
            let cuts = boundaries.iter().copied().filter(|&b| b > interval.start && b < end);
            for stop in cuts.chain(std::iter::once(end)) {
                let ctx = model.resolve_context(exec.unwrap(), start, stop, TimeEvidence::Recorded);
                if scope.admits(model, ctx) {
                    pieces.push((start, stop, ctx));
                }
                start = stop;
            }
        }
        pieces.sort_by_key(|p| (p.0, p.1));
        let mut merged: Vec<(Ts, Ts, EventContext)> = Vec::new();
        for (start, end, ctx) in pieces {
            if let Some(last) = merged.last_mut()
                && last.2 == ctx
                && start - last.1 <= gap
            {
                last.1 = last.1.max(end);
                continue;
            }
            merged.push((start, end, ctx));
        }
        spans.extend(merged.into_iter().map(|(start, end, _)| Span { who: pid, start, end }));
    }
    spans
}

/// Visible event counts per selectable scope entry, for the scope picker.
pub fn context_counts(model: &Model) -> HashMap<EventContext, usize> {
    let mut counts = HashMap::new();
    for e in model.events.iter().filter(|e| model.event_visible(e)) {
        *counts.entry(e.context).or_default() += 1;
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{EventDetail, ParticipantKind, Prompt, Scope, Session, ToolCall, TouchKind, TouchSource};
    use std::path::PathBuf;

    fn at(secs: i64) -> Ts {
        Ts::from_timestamp(1_767_225_600 + secs, 0).unwrap()
    }

    struct Fixture {
        model: Model,
        main_ref: ActivityScope,
        feature: ContextId,
        side: CheckoutId,
    }

    /// repo: main 0–10, feature 12–20, main again 22–30; side: one interval 0–30.
    fn fixture() -> Fixture {
        let repo = PathBuf::from("/antty-projection-test/repo");
        let side = PathBuf::from("/antty-projection-test/side");
        let mut model = Model::new(vec![repo.clone(), side.clone()]);
        model.observe_for_tests(0, 1, at(0), at(10), "refs/heads/main");
        let feature = model.observe_for_tests(0, 2, at(12), at(20), "refs/heads/feature");
        model.observe_for_tests(0, 3, at(22), at(30), "refs/heads/main");
        model.observe_for_tests(1, 4, at(0), at(30), "refs/heads/side");
        let who = model.get_or_create_participant(
            &repo.join("s.jsonl"),
            ParticipantKind::Main,
            "agent".into(),
            Some(0),
            None,
        );
        model.sessions.push(Session {
            file: repo.join("s.jsonl"),
            id: "s".into(),
            title: "s".into(),
            cwd: repo.clone(),
            start: at(0),
            end: None,
            last_seen: at(40),
            main: who,
        });
        for (root, start, end) in [(0, 1, 2), (0, 13, 14), (0, 23, 24), (1, 5, 6), (0, 40, 41), (0, 9, 13)] {
            model.push_event(FileEvent {
                who,
                rel: "a.txt".into(),
                scope: Scope::Project(root),
                kind: TouchKind::Write,
                source: TouchSource::Tool("write".into()),
                start: at(start),
                end: at(end),
                tool_call_id: None,
                detail: EventDetail::None,
                context: EventContext::Unknown,
                time_evidence: TimeEvidence::Recorded,
                content: None,
                observation: None,
                rename: None,
                unavailable_author: None,
            });
        }
        for (s, e) in [(1, 2), (9, 13), (23, 24)] {
            crate::parse::push_raw_interval(&mut model, who, at(s), at(e), TimeEvidence::Recorded);
        }
        for (secs, evidence) in
            [(5, TimeEvidence::Recorded), (15, TimeEvidence::Recorded), (25, TimeEvidence::Fallback)]
        {
            model.prompts.push(Prompt { at: at(secs), session: 0, time_evidence: evidence });
        }
        for (id, secs, evidence) in
            [("c1", 1, TimeEvidence::Recorded), ("c2", 13, TimeEvidence::Recorded), ("c3", 2, TimeEvidence::Fallback)]
        {
            model.tool_calls.insert(
                (who.0, id.into()),
                ToolCall { tool: "bash".into(), start: at(secs), time_evidence: evidence, cwd: None },
            );
        }
        let main_ref = ActivityScope::ObservedRef { checkout: CheckoutId(repo), full_ref: "refs/heads/main".into() };
        Fixture { model, main_ref, feature, side: CheckoutId(side) }
    }

    fn members(model: &Model, scope: &ActivityScope) -> Vec<usize> {
        let p = ActivityProjection::build(model, scope, None, None, 30);
        (0..model.events.len()).filter(|&i| p.contains(i)).collect()
    }

    #[test]
    fn projection_scopes_select_by_recorded_context_never_by_branch_today() {
        let f = fixture();
        let m = &f.model;
        assert_eq!(members(m, &ActivityScope::All), vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(members(m, &f.main_ref), vec![0, 2], "both main intervals, never the feature one between");
        assert_eq!(members(m, &ActivityScope::Context(f.feature)), vec![1]);
        assert_eq!(members(m, &ActivityScope::Checkout(f.side.clone())), vec![3]);
        assert_eq!(members(m, &ActivityScope::Unknown), vec![4, 5], "unrecorded time and a crossing operation");
        let outside = ActivityScope::outside(f.main_ref.clone());
        assert_eq!(members(m, &outside), vec![1, 3], "outside holds known activity only");
        assert_eq!(ActivityScope::outside(outside), f.main_ref, "the complement of a complement is the scope");

        let p = ActivityProjection::build(m, &f.main_ref, None, None, 30);
        assert_eq!((p.outside, p.unknown, p.uncertain), (2, 1, 1));
        assert!(ActivityProjection::build(m, &ActivityScope::All, None, None, 30).is_unrestricted());
    }

    #[test]
    fn projection_spans_split_at_boundaries_and_never_merge_across_intervals() {
        let f = fixture();
        let p = ActivityProjection::build(&f.model, &f.main_ref, None, None, 30);
        let spans: Vec<_> = p.spans(&f.model).iter().map(|s| (s.start, s.end)).collect();
        // [1,2] and the main piece [9,10] of the crossing interval merge; the second main
        // interval stays separate although it is within the idle gap.
        assert_eq!(spans, vec![(at(1), at(10)), (at(23), at(24))]);
        let feature = ActivityProjection::build(&f.model, &ActivityScope::Context(f.feature), None, None, 30);
        // Only the feature piece of the crossing raw interval; its main piece stays on main.
        assert_eq!(
            feature.spans(&f.model).iter().map(|s| (s.start, s.end)).collect::<Vec<_>>(),
            vec![(at(12), at(13))]
        );
    }

    #[test]
    fn projection_prompts_and_calls_use_their_own_recorded_time() {
        let f = fixture();
        let who = f.model.sessions[0].main.0;
        let main = ActivityProjection::build(&f.model, &f.main_ref, None, None, 30);
        assert_eq!((main.prompt(0), main.prompt(1), main.prompt(2)), (true, false, false));
        assert!(main.call(&(who, "c1".into())) && !main.call(&(who, "c2".into())) && !main.call(&(who, "c3".into())));
        let unknown = ActivityProjection::build(&f.model, &ActivityScope::Unknown, None, None, 30);
        assert!(
            unknown.prompt(2) && unknown.call(&(who, "c3".into())),
            "fallback-timed activity is unknown, not borrowed"
        );
    }

    #[test]
    fn usage_follows_checkout_scope_and_cutoff() {
        use crate::model::{Tokens, Usage};

        let mut f = fixture();
        let m = &mut f.model;
        let main = m.sessions[0].main;
        let sub = m.get_or_create_participant(
            &m.roots[0].path.join("sub.jsonl"),
            ParticipantKind::Subagent,
            "sub".into(),
            Some(0),
            Some(main),
        );
        for (who, key, time_evidence, cwd) in [
            (main, "main", TimeEvidence::Recorded, None),
            (sub, "side", TimeEvidence::Recorded, Some(f.side.0.clone())),
            (main, "fallback", TimeEvidence::Fallback, None),
        ] {
            m.record_usage(
                who,
                key.into(),
                Usage {
                    at: at(5),
                    time_evidence,
                    model: None,
                    tokens: Tokens { input: 5, ..Tokens::default() },
                    cache_write_1h: 0,
                    reported_usd: None,
                    cwd,
                },
            );
        }
        let main = (main.0, "main".into());
        let side = (sub.0, "side".into());
        let fallback = (main.0, "fallback".into());
        let p = ActivityProjection::build(m, &f.main_ref, None, None, 30);
        assert!(p.usage(&main) && !p.usage(&side) && !p.usage(&fallback));
        let p = ActivityProjection::build(m, &ActivityScope::All, Some(&f.side), Some(at(5)), 30);
        assert!(p.usage(&side) && !p.usage(&main));
        let p = ActivityProjection::build(m, &ActivityScope::All, Some(&f.side), Some(at(4)), 30);
        assert!(!p.usage(&side));
        let p = ActivityProjection::build(m, &ActivityScope::Unknown, None, None, 30);
        assert!(p.usage(&fallback) && !p.usage(&main));
    }

    #[test]
    fn projection_checkout_and_cutoff_intersect_independently() {
        let f = fixture();
        let repo = CheckoutId(f.model.roots[0].path.clone());
        let p = ActivityProjection::build(&f.model, &ActivityScope::Unknown, Some(&repo), Some(at(20)), 30);
        let members: Vec<_> = (0..f.model.events.len()).filter(|&i| p.contains(i)).collect();
        assert_eq!(members, vec![5], "unknown ∩ repo ∩ ended by 20");
        let side = ActivityProjection::build(&f.model, &ActivityScope::All, Some(&f.side), None, 30);
        assert_eq!((0..f.model.events.len()).filter(|&i| side.contains(i)).collect::<Vec<_>>(), vec![3]);
    }
}
