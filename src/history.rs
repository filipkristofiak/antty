//! The recorded state of one checkout at a past instant: the committed tree of the HEAD observed
//! then, plus the dirty facts recorded in that same interval up to the instant. Pure: callers
//! resolve the committed tree; nothing here runs Git, reads disk or consults today's HEAD.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::context::{
    CheckoutId, ContentState, ContentUnavailable, EventContext, HeadState, Oid, PathKind, PathPresence, TimeEvidence,
};
use crate::git::{ContentRef, TreeEntry};
use crate::model::{EventDetail, FsChange, Model, Scope, TouchKind, Ts};

/// `:history` selection: which checkout, at which recorded instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoricalSpec {
    pub checkout: CheckoutId,
    pub at: Ts,
}

/// Whether the committed tree under the overlay is the one recorded at the instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaseCoverage {
    Exact,
    Unavailable,
}

/// Filesystem notifications never prove the dirty state complete: at best it is partial.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayCoverage {
    Partial,
    Unknown,
}

/// What the instant needs from Git before it can be projected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BaseNeed {
    Commit(Oid),
    /// A verified unborn HEAD: the committed tree is exactly empty.
    Unborn,
    /// No evidenced HEAD (gap, transition, unobserved time) or a non-Git checkout.
    Unavailable,
}

#[derive(Debug, Clone)]
pub struct HistoricalProjection {
    pub checkout: CheckoutId,
    pub at: Ts,
    pub context: EventContext,
    pub entries: Arc<Vec<TreeEntry>>,
    pub committed: BaseCoverage,
    pub overlay: OverlayCoverage,
    /// Paths whose state at `at` is contradictory or was unreadable when observed.
    pub uncertain: BTreeSet<PathBuf>,
}

/// The recorded context at `at` and the committed tree it needs.
pub fn base_need(model: &Model, checkout: &CheckoutId, at: Ts) -> (EventContext, BaseNeed) {
    let Some(root) = model.checkout_root(checkout) else { return (EventContext::Unknown, BaseNeed::Unavailable) };
    let context = model.resolve_context(root, at, at, TimeEvidence::Recorded);
    let need = match context {
        EventContext::Observed(id) => match model.context_history.contexts.get(&id).map(|c| &c.head) {
            Some(HeadState::Symbolic { commit: Some(commit), .. } | HeadState::Detached(commit)) => {
                BaseNeed::Commit(commit.clone())
            }
            Some(HeadState::Symbolic { commit: None, .. }) => BaseNeed::Unborn,
            _ => BaseNeed::Unavailable,
        },
        _ => BaseNeed::Unavailable,
    };
    (context, need)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Effect {
    Upsert { kind: PathKind, mode: Option<u32>, content: ContentRef },
    Remove,
    Move { to: PathBuf },
    Unknown,
}

struct Fact {
    at: Ts,
    order: (u8, u64),
    rel: PathBuf,
    effect: Effect,
    /// The tool call that produced it: effects of one call keep their emission order.
    source: Option<(usize, String)>,
}

fn normalized_mode(kind: PathKind, mode: u32) -> u32 {
    match kind {
        PathKind::Regular if mode & 0o111 != 0 => 0o100755,
        PathKind::Regular => 0o100644,
        PathKind::Symlink => 0o120000,
        PathKind::Directory => 0o040000,
        PathKind::Gitlink => 0o160000,
    }
}

fn content_ref(state: &ContentState) -> Effect {
    match state {
        ContentState::Text(text) => {
            Effect::Upsert { kind: PathKind::Regular, mode: None, content: ContentRef::RecordedText(text.clone()) }
        }
        ContentState::Absent => Effect::Remove,
        ContentState::Unavailable(reason) => {
            Effect::Upsert { kind: PathKind::Regular, mode: None, content: ContentRef::Unavailable(*reason) }
        }
    }
}

/// Where direct facts may come from: the recorded interval's own facts, or for a gap or
/// transition only facts observed inside it. Nothing crosses from an earlier context.
fn window(model: &Model, root: usize, at: Ts, context: EventContext) -> Option<Ts> {
    let here = |checkout: &CheckoutId| model.checkout_root(checkout) == Some(root);
    match context {
        EventContext::Observed(id) => model.context_history.contexts.get(&id).map(|c| c.first_observed),
        _ => {
            let gaps = model
                .context_history
                .gaps
                .iter()
                .filter(|g| here(&g.checkout) && g.start <= at && g.end.is_none_or(|end| at <= end))
                .map(|g| g.start);
            let transitions = model
                .context_history
                .transitions
                .iter()
                .filter(|t| here(&t.checkout) && t.earliest <= at && at <= t.latest)
                .map(|t| t.earliest);
            gaps.chain(transitions).max()
        }
    }
}

fn facts(model: &Model, root: usize, at: Ts, context: EventContext) -> Vec<Fact> {
    let Some(start) = window(model, root, at, context) else { return Vec::new() };
    let in_context = |c: EventContext| !matches!(context, EventContext::Observed(_)) || c == context;
    let mut facts = Vec::new();
    for sample in model.context_history.samples.values() {
        if model.checkout_root(&sample.checkout) != Some(root)
            || sample.at < start
            || sample.at > at
            || !in_context(sample.context)
        {
            continue;
        }
        let effect = match (sample.presence, &sample.content) {
            (PathPresence::Absent, _) => Effect::Remove,
            (PathPresence::Unknown, _) => Effect::Unknown,
            (PathPresence::Present { kind, mode }, content) => {
                let content = match (sample.context, content) {
                    (EventContext::Observed(id), ContentState::Text(_)) => ContentRef::Observed {
                        context: id,
                        rel: sample.rel.clone(),
                        at: sample.at,
                        observer: sample.id.observer,
                        seq: sample.id.seq,
                    },
                    (_, ContentState::Text(text)) => ContentRef::RecordedText(text.clone()),
                    (_, ContentState::Unavailable(reason)) => ContentRef::Unavailable(*reason),
                    (_, ContentState::Absent) => ContentRef::Unavailable(ContentUnavailable::Unstable),
                };
                Effect::Upsert { kind, mode: Some(normalized_mode(kind, mode)), content }
            }
        };
        facts.push(Fact { at: sample.at, order: (0, sample.id.seq), rel: sample.rel.clone(), effect, source: None });
    }
    for (i, e) in model.events.iter().enumerate() {
        if e.scope != Scope::Project(root)
            || e.kind != TouchKind::Write
            || e.time_evidence != TimeEvidence::Recorded
            || e.start < start
            || e.end > at
            || !in_context(e.context)
        {
            continue;
        }
        let not_captured = Effect::Upsert {
            kind: PathKind::Regular,
            mode: None,
            content: ContentRef::Unavailable(ContentUnavailable::NotCaptured),
        };
        let effect = match &e.detail {
            EventDetail::Moved { to } if to.scope == Scope::Project(root) => Effect::Move { to: to.rel.clone() },
            EventDetail::Moved { .. } | EventDetail::Removed | EventDetail::Fs { change: FsChange::Removed, .. } => {
                Effect::Remove
            }
            // The change is known at its notification; bytes read later are not known yet at `at`.
            _ if e.captured_after(at) => not_captured,
            EventDetail::Written { content } => content_ref(&ContentState::Text(content.clone())),
            _ => e.content.as_ref().map_or(not_captured, |facts| content_ref(&facts.after)),
        };
        let source = e.tool_call_id.clone().map(|call| (e.who.0, call));
        facts.push(Fact { at: e.end, order: (1, i as u64), rel: e.rel.clone(), effect, source });
    }
    facts.sort_by(|a, b| (a.at, &a.rel, a.order).cmp(&(b.at, &b.rel, b.order)));
    facts
}

fn remove_tree(entries: &mut BTreeMap<PathBuf, TreeEntry>, rel: &Path) -> Option<TreeEntry> {
    let removed = entries.remove(rel);
    let children: Vec<PathBuf> =
        entries.range(rel.to_path_buf()..).map(|(p, _)| p.clone()).take_while(|p| p.starts_with(rel)).collect();
    for child in children {
        entries.remove(&child);
    }
    removed
}

fn upsert(
    entries: &mut BTreeMap<PathBuf, TreeEntry>,
    rel: &Path,
    kind: PathKind,
    mode: Option<u32>,
    content: ContentRef,
) {
    // A file replaces a former directory's children; a path under a former file replaces it.
    if kind != PathKind::Directory {
        let children: Vec<PathBuf> = entries
            .range(rel.to_path_buf()..)
            .map(|(p, _)| p.clone())
            .take_while(|p| p.starts_with(rel))
            .filter(|p| p != rel)
            .collect();
        for child in children {
            entries.remove(&child);
        }
    }
    for ancestor in rel.ancestors().skip(1).filter(|a| !a.as_os_str().is_empty()) {
        if entries.get(ancestor).is_some_and(|e| e.kind != PathKind::Directory) {
            entries.remove(ancestor);
        }
    }
    let mode = mode
        .or_else(|| entries.get(rel).filter(|e| e.kind == kind).map(|e| e.mode))
        .unwrap_or(normalized_mode(kind, 0o644));
    entries.insert(rel.to_path_buf(), TreeEntry { rel: rel.to_path_buf(), kind, mode, content });
}

/// Apply the recorded facts of `checkout` through `at` to `committed` (the tree of the HEAD
/// recorded at `at`, `Some(&[])` for a verified unborn HEAD, `None` when unavailable).
pub fn project(model: &Model, checkout: &CheckoutId, at: Ts, committed: Option<&[TreeEntry]>) -> HistoricalProjection {
    let root = model.checkout_root(checkout);
    let context =
        root.map_or(EventContext::Unknown, |root| model.resolve_context(root, at, at, TimeEvidence::Recorded));
    let mut entries: BTreeMap<PathBuf, TreeEntry> =
        committed.unwrap_or_default().iter().map(|e| (e.rel.clone(), e.clone())).collect();
    let mut uncertain = BTreeSet::new();
    let facts = root.map_or_else(Vec::new, |root| facts(model, root, at, context));
    let mut i = 0;
    while i < facts.len() {
        // Equal-time facts on one path: one tool call's effects apply in emission order; facts
        // from different sources with no causal order are unavailable unless they agree.
        let mut j = i + 1;
        while j < facts.len() && facts[j].at == facts[i].at && facts[j].rel == facts[i].rel {
            j += 1;
        }
        let group = &facts[i..j];
        let one_call = group[0].source.is_some() && group.iter().all(|f| f.source == group[0].source);
        if one_call {
            for fact in group {
                apply(&mut entries, &mut uncertain, &fact.rel, fact.effect.clone());
            }
        } else if group.iter().all(|f| f.effect == group[0].effect) {
            apply(&mut entries, &mut uncertain, &group[0].rel, group[0].effect.clone());
        } else {
            apply(&mut entries, &mut uncertain, &group[0].rel, Effect::Unknown);
        }
        i = j;
    }
    let mut entries: Vec<TreeEntry> = entries.into_values().collect();
    entries.sort_by(|a, b| a.rel.as_os_str().as_bytes().cmp(b.rel.as_os_str().as_bytes()));
    HistoricalProjection {
        checkout: checkout.clone(),
        at,
        context,
        entries: Arc::new(entries),
        committed: if committed.is_some() { BaseCoverage::Exact } else { BaseCoverage::Unavailable },
        overlay: if facts.is_empty() { OverlayCoverage::Unknown } else { OverlayCoverage::Partial },
        uncertain,
    }
}

fn apply(entries: &mut BTreeMap<PathBuf, TreeEntry>, uncertain: &mut BTreeSet<PathBuf>, rel: &Path, effect: Effect) {
    match effect {
        Effect::Upsert { kind, mode, content } => {
            if matches!(content, ContentRef::Unavailable(ContentUnavailable::Unreadable | ContentUnavailable::Unstable))
            {
                uncertain.insert(rel.to_path_buf());
            } else {
                uncertain.remove(rel);
            }
            upsert(entries, rel, kind, mode, content);
        }
        Effect::Remove => {
            remove_tree(entries, rel);
            uncertain.remove(rel);
        }
        Effect::Move { to } => match remove_tree(entries, rel) {
            Some(e) => upsert(entries, &to, e.kind, Some(e.mode), e.content),
            // The source was never in the shape: the destination is present, and if the shape
            // already holds it, its recorded or committed state stands.
            None if entries.contains_key(&to) => {}
            None => {
                upsert(entries, &to, PathKind::Regular, None, ContentRef::Unavailable(ContentUnavailable::NotCaptured))
            }
        },
        Effect::Unknown => {
            let kind = entries.get(rel).map_or(PathKind::Regular, |e| e.kind);
            upsert(entries, rel, kind, None, ContentRef::Unavailable(ContentUnavailable::Unstable));
            uncertain.insert(rel.to_path_buf());
        }
    }
}

/// The recorded content of a historical entry, when it is held by the model rather than Git.
pub fn recorded_content(model: &Model, entry: &TreeEntry) -> Option<ContentState> {
    match &entry.content {
        ContentRef::RecordedText(text) => Some(ContentState::Text(text.clone())),
        ContentRef::Observed { observer, seq, .. } => {
            let id = crate::context::SampleId { observer: *observer, seq: *seq };
            Some(
                model
                    .context_history
                    .samples
                    .get(&id)
                    .map_or(ContentState::Unavailable(ContentUnavailable::NotCaptured), |s| s.content.clone()),
            )
        }
        ContentRef::Unavailable(reason) => Some(ContentState::Unavailable(*reason)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{
        AttributionEvidence, CheckoutContext, CheckoutTransition, ContentFacts, ContextId, ObservationBatch,
        ObservationEvidence, TransitionReason,
    };
    use crate::model::{FileEvent, TouchSource};
    use crate::moves::FileTarget;

    fn ts(s: i64) -> Ts {
        chrono::DateTime::from_timestamp(1_767_261_600 + s, 0).unwrap()
    }

    fn oid(n: u8) -> Oid {
        Oid::parse(&format!("{n:02x}").repeat(20)).unwrap()
    }

    fn blob(rel: &str, n: u8) -> TreeEntry {
        TreeEntry {
            rel: rel.into(),
            kind: PathKind::Regular,
            mode: 0o100644,
            content: ContentRef::GitBlob { repo: "/r".into(), oid: oid(n) },
        }
    }

    /// Context 1 (main @ 01) over 0..100, transition 100..110, context 2 (feature @ 02) 110..200.
    fn model() -> (Model, CheckoutId) {
        let mut model = Model::new(vec!["/r".into()]);
        let checkout = CheckoutId("/r".into());
        let mut batch = ObservationBatch::new(checkout.clone(), 1);
        let ctx = |sequence| ContextId { observer: uuid::Uuid::from_u128(1), sequence };
        for (seq, name, n, first, last) in [(1, "main", 1, 0, 100), (2, "feature", 2, 110, 200)] {
            batch.contexts.push(CheckoutContext {
                id: ctx(seq),
                checkout: checkout.clone(),
                head: HeadState::Symbolic { full_ref: format!("refs/heads/{name}"), commit: Some(oid(n)) },
                first_observed: ts(first),
                last_observed: ts(last),
            });
        }
        batch.transitions.push(CheckoutTransition {
            checkout: checkout.clone(),
            from: Some(ctx(1)),
            to: Some(ctx(2)),
            earliest: ts(100),
            latest: ts(110),
            reason: TransitionReason::HeadChanged,
        });
        model.install_observation(&batch);
        (model, checkout)
    }

    fn write(model: &mut Model, rel: &str, at: i64, detail: EventDetail) {
        model.push_event(FileEvent {
            who: Model::YOU,
            rel: rel.into(),
            scope: Scope::Project(0),
            kind: TouchKind::Write,
            source: TouchSource::Tool("edit".into()),
            start: ts(at),
            end: ts(at + 1),
            tool_call_id: Some(format!("c{}", model.events.len())),
            detail,
            context: EventContext::Unknown,
            time_evidence: TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        });
    }

    fn paths(p: &HistoricalProjection) -> Vec<(String, PathKind)> {
        p.entries.iter().map(|e| (e.rel.display().to_string(), e.kind)).collect()
    }

    #[test]
    fn history_recorded_head_selects_the_base_not_dates() {
        let (model, checkout) = model();
        assert_eq!(base_need(&model, &checkout, ts(50)).1, BaseNeed::Commit(oid(1)));
        assert_eq!(base_need(&model, &checkout, ts(150)).1, BaseNeed::Commit(oid(2)));
        assert_eq!(
            base_need(&model, &checkout, ts(105)),
            (EventContext::Uncertain, BaseNeed::Unavailable),
            "inside a transition"
        );
        assert_eq!(base_need(&model, &checkout, ts(-10)).1, BaseNeed::Unavailable, "before observation");
        assert_eq!(base_need(&model, &checkout, ts(300)).1, BaseNeed::Unavailable, "after the last observation");
    }

    #[test]
    fn history_replays_dirty_effects_through_the_instant_only() {
        let (mut model, checkout) = model();
        write(&mut model, "a.rs", 10, EventDetail::Written { content: "edited\n".into() });
        write(&mut model, "dir/x.rs", 20, EventDetail::Removed);
        write(&mut model, "a.rs", 30, EventDetail::Moved { to: FileTarget::project(0, "b.rs") });
        write(&mut model, "config/x.toml", 40, EventDetail::Written { content: "x".into() });
        let base = [blob("a.rs", 3), blob("config", 4), blob("dir/x.rs", 5)];
        let at25 = project(&model, &checkout, ts(25), Some(&base));
        assert_eq!(paths(&at25), [("a.rs".into(), PathKind::Regular), ("config".into(), PathKind::Regular)]);
        assert_eq!(at25.entries[0].content, ContentRef::RecordedText("edited\n".into()));
        assert_eq!((at25.committed, at25.overlay), (BaseCoverage::Exact, OverlayCoverage::Partial));
        let at50 = project(&model, &checkout, ts(50), Some(&base));
        assert_eq!(
            paths(&at50),
            [("b.rs".into(), PathKind::Regular), ("config/x.toml".into(), PathKind::Regular)],
            "the move keeps its content; the former file config gives way to a directory"
        );
        assert_eq!(at50.entries[0].content, ContentRef::RecordedText("edited\n".into()));
        // Later live activity never reaches back into an earlier instant.
        write(&mut model, "late.rs", 60, EventDetail::Written { content: "late".into() });
        assert_eq!(paths(&project(&model, &checkout, ts(25), Some(&base))), paths(&at25));
        // An unfinished operation (ends after the instant) is not revealed early.
        assert!(!paths(&project(&model, &checkout, ts(60), Some(&base))).iter().any(|(p, _)| p == "late.rs"));
    }

    #[test]
    fn history_never_carries_dirty_state_across_a_transition() {
        let (mut model, checkout) = model();
        write(&mut model, "dirty.rs", 50, EventDetail::Written { content: "main".into() });
        write(&mut model, "during.rs", 102, EventDetail::Written { content: "?".into() });
        let at = project(&model, &checkout, ts(105), None);
        assert_eq!(at.context, EventContext::Uncertain);
        assert_eq!(at.committed, BaseCoverage::Unavailable);
        assert_eq!(paths(&at), [("during.rs".into(), PathKind::Regular)], "only facts inside the transition");
        let feature = project(&model, &checkout, ts(150), Some(&[blob("f.rs", 6)]));
        assert_eq!(paths(&feature), [("f.rs".into(), PathKind::Regular)]);
        assert_eq!(feature.overlay, OverlayCoverage::Unknown, "no recorded dirty facts in this interval");
        let unknown = project(&model, &checkout, ts(300), None);
        assert!(unknown.entries.is_empty() && unknown.overlay == OverlayCoverage::Unknown);
        let unborn = project(&model, &checkout, ts(150), Some(&[]));
        assert!(unborn.entries.is_empty() && unborn.committed == BaseCoverage::Exact);
    }

    #[test]
    fn history_contradictory_equal_time_facts_are_unavailable() {
        let (mut model, checkout) = model();
        write(&mut model, "a.rs", 10, EventDetail::Written { content: "one".into() });
        write(&mut model, "a.rs", 10, EventDetail::Written { content: "two".into() });
        write(&mut model, "b.rs", 10, EventDetail::Written { content: "same".into() });
        write(&mut model, "b.rs", 10, EventDetail::Written { content: "same".into() });
        let at = project(&model, &checkout, ts(20), Some(&[]));
        assert_eq!(at.entries[0].content, ContentRef::Unavailable(ContentUnavailable::Unstable));
        assert!(at.uncertain.contains(Path::new("a.rs")));
        assert_eq!(at.entries[1].content, ContentRef::RecordedText("same".into()));
    }

    #[test]
    fn history_watcher_bytes_appear_only_from_their_capture() {
        let (mut model, checkout) = model();
        // Notified at 10, read at 15: the change is known at 10, its bytes only from 15.
        model.push_event(FileEvent {
            who: Model::YOU,
            rel: "w.rs".into(),
            scope: Scope::Project(0),
            kind: TouchKind::Write,
            source: TouchSource::Watcher,
            start: ts(10),
            end: ts(10),
            tool_call_id: None,
            detail: EventDetail::Fs { change: FsChange::Modified, diff: None },
            context: EventContext::Observed(ContextId { observer: uuid::Uuid::from_u128(1), sequence: 1 }),
            time_evidence: TimeEvidence::Recorded,
            content: Some(ContentFacts { before: None, after: ContentState::Text("late\n".into()) }),
            observation: Some(ObservationEvidence {
                observer: uuid::Uuid::from_u128(1),
                seq: 1,
                received_at: ts(10),
                captured_at: Some(ts(15)),
                attribution: AttributionEvidence::Unattributed,
            }),
            rename: None,
            unavailable_author: None,
        });
        let content = |s| {
            project(&model, &checkout, ts(s), Some(&[]))
                .entries
                .iter()
                .find(|e| e.rel == Path::new("w.rs"))
                .map(|e| e.content.clone())
        };
        assert_eq!(content(9), None);
        assert_eq!(
            content(14),
            Some(ContentRef::Unavailable(ContentUnavailable::NotCaptured)),
            "present, bytes not read yet"
        );
        assert_eq!(content(15), Some(ContentRef::RecordedText("late\n".into())));
    }
}
