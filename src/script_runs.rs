//! Script attempts recorded from command results, and the recorded evidence around them: the last
//! revision of the script written before the attempt and the changes attributed to that call.
//! A link is evidence about the command, never proof of the bytes an interpreter loaded.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};

use chrono::Duration;
use serde::{Deserialize, Serialize};

use crate::attrib::{TOOL_RECEIPT_SLACK_SECS, call_owns_change};
use crate::context::{AttributionEvidence, ContentState, EventContext, TimeEvidence};
use crate::model::{EventDetail, FileEvent, FsChange, Model, ParticipantId, Scope, TouchKind, TouchSource, Ts};
use crate::moves::FileTarget;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RunOutcome {
    Completed,
    Failed,
    Unknown,
}

/// One result-backed attempt to run a local script file, keyed in `Model::script_runs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptRun {
    pub target: FileTarget,
    /// The absolute invocation directory recorded for the call, if any.
    pub cwd: Option<PathBuf>,
    pub start: Ts,
    pub end: Ts,
    pub time_evidence: TimeEvidence,
    pub outcome: RunOutcome,
}

/// Why no recorded revision can be named for an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RevisionUnknown {
    FallbackTime,
    NoRecordedWrite,
    ProposedWrite,
    NotCaptured,
    Unordered,
    LateCapture,
    MovedOrRemoved,
    CheckoutNotObserved,
    CheckoutChanged,
    OtherSession,
}

impl fmt::Display for RevisionUnknown {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::FallbackTime => "invocation time not recorded",
            Self::NoRecordedWrite => "no recorded write before the run",
            Self::ProposedWrite => "an earlier shell command proposed a write; file text not captured",
            Self::NotCaptured => "latest write has no full recorded text",
            Self::Unordered => "competing writes cannot be ordered",
            Self::LateCapture => "content captured after the run started",
            Self::MovedOrRemoved => "script was moved, replaced or removed before the run",
            Self::CheckoutNotObserved => "checkout interval not observed",
            Self::CheckoutChanged => "checkout changed between write and run",
            Self::OtherSession => "last recorded write came from another session",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revision {
    /// Index into `Model::events` of the write whose full text is the last recorded revision.
    Event(usize),
    Unknown(RevisionUnknown),
}

struct Links {
    revision: Revision,
    effects: Vec<usize>,
}

/// Derived from a whole model, before any view filtering; valid only for `revision`.
pub struct ScriptRunIndex {
    pub revision: u64,
    runs: HashMap<usize, HashMap<String, Links>>,
    revisions_using: HashMap<usize, Vec<(usize, String)>>,
    runs_affecting: HashMap<usize, Vec<(usize, String)>>,
    cell_effects: HashMap<usize, Vec<usize>>,
}

/// One path on disk: a checkout path, or an absolute path whichever session listed it.
type PhysicalKey<'a> = (Option<usize>, &'a Path);

fn physical(scope: Scope, rel: &Path) -> Option<PhysicalKey<'_>> {
    match scope {
        Scope::Project(root) => Some((Some(root), rel)),
        Scope::Session(_) | Scope::External => Some((None, rel)),
        _ => None,
    }
}

fn source_cell(e: &FileEvent) -> bool {
    matches!(&e.source, TouchSource::Tool(t) if matches!(t.as_str(), "inline" | "eval"))
}

/// The last instant this mutation's evidence depends on: its end, or a later content capture.
fn settled(e: &FileEvent) -> Ts {
    e.observation.as_ref().and_then(|o| o.captured_at).map_or(e.end, |captured| captured.max(e.end))
}

fn after_text(e: &FileEvent) -> Option<&str> {
    match &e.content.as_ref()?.after {
        ContentState::Text(text) => Some(text),
        _ => None,
    }
}

fn removes(e: &FileEvent) -> bool {
    matches!(
        e.detail,
        EventDetail::Removed | EventDetail::Moved { .. } | EventDetail::Fs { change: FsChange::Removed, .. }
    ) || e.content.as_ref().is_some_and(|c| c.after == ContentState::Absent)
}

/// Bytes a single event can vouch for as the full file: a completed file-tool write or a checked
/// watcher capture. Parsed shell writes are intent; reads and source cells are not file writes.
fn revision_of(e: &FileEvent) -> Result<(), RevisionUnknown> {
    if removes(e) {
        return Err(RevisionUnknown::MovedOrRemoved);
    }
    match &e.source {
        TouchSource::Tool(t) if t == "shell" => return Err(RevisionUnknown::ProposedWrite),
        TouchSource::Tool(_) => {}
        TouchSource::Window(_) | TouchSource::Watcher => {
            if e.observation.as_ref().and_then(|o| o.captured_at).is_none() {
                return Err(RevisionUnknown::NotCaptured);
            }
        }
        TouchSource::Inferred => return Err(RevisionUnknown::NotCaptured),
    }
    after_text(e).map(|_| ()).ok_or(RevisionUnknown::NotCaptured)
}

fn resolve_revision(model: &Model, (who, id): (ParticipantId, &str), run: &ScriptRun, mutations: &[usize]) -> Revision {
    use RevisionUnknown::*;
    if run.time_evidence != TimeEvidence::Recorded {
        return Revision::Unknown(FallbackTime);
    }
    let own = |e: &FileEvent| e.who == who && e.tool_call_id.as_deref() == Some(id);
    let mut prior = Vec::new();
    for &i in mutations {
        let e = &model.events[i];
        if own(e) {
            continue;
        }
        if e.time_evidence != TimeEvidence::Recorded {
            // A guessed time cannot be placed on either side of the run, whatever it says.
            return Revision::Unknown(Unordered);
        }
        if e.start > run.start {
            continue;
        }
        if settled(e) >= run.start {
            return Revision::Unknown(if e.end < run.start { LateCapture } else { Unordered });
        }
        prior.push(i);
    }
    let Some(&latest) = prior.iter().max_by_key(|&&i| settled(&model.events[i])) else {
        return Revision::Unknown(NoRecordedWrite);
    };
    let last = &model.events[latest];
    // Every mutation that ends at or after the latest's start overlaps or ties it.
    let overlapping: Vec<usize> =
        prior.iter().copied().filter(|&i| i != latest && settled(&model.events[i]) >= last.start).collect();
    let mut chosen = latest;
    if !overlapping.is_empty() {
        let text = after_text(last);
        if text.is_none() || overlapping.iter().any(|&i| after_text(&model.events[i]) != text) {
            return Revision::Unknown(Unordered);
        }
        // Same recorded bytes from a tool write and its watcher echo: name the tool write.
        if let Some(&tool) = std::iter::once(&latest)
            .chain(&overlapping)
            .find(|&&i| matches!(model.events[i].source, TouchSource::Tool(_)))
        {
            chosen = tool;
        }
    }
    let e = &model.events[chosen];
    if let Err(reason) = revision_of(e) {
        return Revision::Unknown(reason);
    }
    match run.target.scope {
        Scope::Project(root) => match model.resolve_context(root, e.start, run.start, TimeEvidence::Recorded) {
            EventContext::Observed(_) => Revision::Event(chosen),
            EventContext::Unknown => Revision::Unknown(CheckoutNotObserved),
            EventContext::Uncertain => Revision::Unknown(CheckoutChanged),
        },
        _ => {
            let session = |p: ParticipantId| model.participants.get(p.0).and_then(|p| p.session);
            match (session(e.who), session(who)) {
                (Some(writer), Some(caller)) if writer == caller => Revision::Event(chosen),
                _ => Revision::Unknown(OtherSession),
            }
        }
    }
}

/// Captured project changes that the watcher attributed to call `(who, id)`, still attributable to
/// it now: received within `[start, end + slack]`, with no competing window in that checkout.
fn checked_effects(
    model: &Model,
    key: (ParticipantId, &str),
    (start, end): (Ts, Ts),
    candidates: &[usize],
) -> Vec<usize> {
    let slack = Duration::seconds(TOOL_RECEIPT_SLACK_SECS);
    candidates
        .iter()
        .copied()
        .filter(|&i| {
            let e = &model.events[i];
            let (Scope::Project(root), Some(o)) = (e.scope, e.observation.as_ref()) else { return false };
            let at = o.received_at;
            matches!(e.context, EventContext::Observed(_))
                && start <= at
                && at <= end + slack
                && call_owns_change(model, key, root, at, e.context)
        })
        .collect()
}

impl ScriptRunIndex {
    pub fn build(model: &Model) -> Self {
        let mut index = ScriptRunIndex {
            revision: model.revision,
            runs: HashMap::new(),
            revisions_using: HashMap::new(),
            runs_affecting: HashMap::new(),
            cell_effects: HashMap::new(),
        };
        let targets: HashSet<PhysicalKey> =
            model.script_runs.values().filter_map(|run| physical(run.target.scope, &run.target.rel)).collect();
        let mut cells = Vec::new();
        let mut mutations: HashMap<PhysicalKey, Vec<usize>> = HashMap::new();
        let mut attributed: HashMap<(usize, &str), Vec<usize>> = HashMap::new();
        for (i, e) in model.events.iter().enumerate() {
            if e.kind == TouchKind::Read {
                continue;
            }
            if source_cell(e) {
                if e.tool_call_id.is_some() {
                    cells.push(i);
                }
                continue;
            }
            if let (TouchSource::Window(_), Some(id), Some(o)) = (&e.source, &e.tool_call_id, &e.observation)
                && o.attribution == AttributionEvidence::WindowMatched
            {
                attributed.entry((e.who.0, id.as_str())).or_default().push(i);
            }
            if targets.is_empty() {
                continue;
            }
            if let Some(key) = physical(e.scope, &e.rel).filter(|key| targets.contains(key)) {
                mutations.entry(key).or_default().push(i);
            }
            if let EventDetail::Moved { to } = &e.detail
                && let Some(key) = physical(to.scope, &to.rel).filter(|key| targets.contains(key))
            {
                mutations.entry(key).or_default().push(i);
            }
        }
        for ((who, id), run) in &model.script_runs {
            let key = (ParticipantId(*who), id.as_str());
            let revision = match physical(run.target.scope, &run.target.rel) {
                Some(target) => resolve_revision(model, key, run, mutations.get(&target).map_or(&[], Vec::as_slice)),
                None => Revision::Unknown(RevisionUnknown::NoRecordedWrite),
            };
            let candidates = attributed.get(&(*who, id.as_str())).map_or(&[][..], Vec::as_slice);
            let effects = checked_effects(model, key, (run.start, run.end), candidates);
            if let Revision::Event(i) = revision {
                index.revisions_using.entry(i).or_default().push((*who, id.clone()));
            }
            for &i in &effects {
                index.runs_affecting.entry(i).or_default().push((*who, id.clone()));
            }
            index.runs.entry(*who).or_default().insert(id.clone(), Links { revision, effects });
        }
        for i in cells {
            let e = &model.events[i];
            let id = e.tool_call_id.as_deref().unwrap();
            let Some(candidates) = attributed.get(&(e.who.0, id)) else { continue };
            let effects = checked_effects(model, (e.who, id), (e.start, e.end), candidates);
            if !effects.is_empty() {
                index.cell_effects.insert(i, effects);
            }
        }
        for keys in index.revisions_using.values_mut().chain(index.runs_affecting.values_mut()) {
            keys.sort_unstable();
        }
        index
    }

    fn links(&self, who: ParticipantId, id: &str) -> Option<&Links> {
        self.runs.get(&who.0)?.get(id)
    }

    pub fn revision_for(&self, who: ParticipantId, id: &str) -> Revision {
        self.links(who, id).map_or(Revision::Unknown(RevisionUnknown::NoRecordedWrite), |links| links.revision)
    }

    pub fn effects(&self, who: ParticipantId, id: &str) -> &[usize] {
        self.links(who, id).map_or(&[], |links| &links.effects)
    }

    /// Runs whose last recorded revision is event `i`.
    pub fn revisions_using(&self, i: usize) -> &[(usize, String)] {
        self.revisions_using.get(&i).map_or(&[], Vec::as_slice)
    }

    /// Runs whose call event `i` is an attributed change of.
    pub fn runs_affecting(&self, i: usize) -> &[(usize, String)] {
        self.runs_affecting.get(&i).map_or(&[], Vec::as_slice)
    }

    /// Checked changes attributed to the call behind inline/eval source event `i`.
    pub fn cell_effects(&self, i: usize) -> &[usize] {
        self.cell_effects.get(&i).map_or(&[], Vec::as_slice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{CheckoutContext, CheckoutId, ContentFacts, ContextId, HeadState, ObservationEvidence};
    use crate::model::{ParticipantKind, Session, ToolWindow};
    use uuid::Uuid;

    const OBSERVER: Uuid = Uuid::from_u128(0x5c41_0000_0000_4000_8000_0000_0000_0001);

    fn at(seconds: i64) -> Ts {
        chrono::DateTime::from_timestamp(1_700_000_000 + seconds, 0).unwrap()
    }

    struct Fixture {
        model: Model,
        repo: PathBuf,
    }

    impl Fixture {
        /// One checkout observed in a single context over `[0, 1000]`.
        fn new() -> Self {
            let repo = std::env::temp_dir().join("antty-script-runs-test-repo");
            let mut model = Model::new(vec![repo.clone()]);
            let id = ContextId { observer: OBSERVER, sequence: 1 };
            model.context_history.contexts.insert(
                id,
                CheckoutContext {
                    id,
                    checkout: CheckoutId(repo.clone()),
                    head: HeadState::NonGit,
                    first_observed: at(0),
                    last_observed: at(1000),
                },
            );
            Fixture { model, repo }
        }

        fn context(&self) -> EventContext {
            EventContext::Observed(ContextId { observer: OBSERVER, sequence: 1 })
        }

        fn session(&mut self, name: &str) -> ParticipantId {
            let s = self.model.sessions.len();
            let file = PathBuf::from(format!("/sessions/{name}.jsonl"));
            let who = self.model.get_or_create_participant(&file, ParticipantKind::Main, name.into(), Some(s), None);
            self.model.sessions.push(Session {
                file,
                id: name.into(),
                title: name.into(),
                cwd: self.repo.clone(),
                start: at(0),
                end: None,
                last_seen: at(0),
                main: who,
            });
            who
        }

        fn subagent(&mut self, parent: ParticipantId, name: &str) -> ParticipantId {
            let session = self.model.participants[parent.0].session;
            let file = PathBuf::from(format!("/sessions/{name}.jsonl"));
            self.model.get_or_create_participant(&file, ParticipantKind::Subagent, name.into(), session, Some(parent))
        }

        fn event(
            &mut self,
            who: ParticipantId,
            id: &str,
            target: &FileTarget,
            (start, end): (i64, i64),
        ) -> &mut FileEvent {
            let context = match target.scope {
                Scope::Project(_) => self.context(),
                _ => EventContext::Unknown,
            };
            self.model.events.push(FileEvent {
                who,
                rel: target.rel.clone(),
                scope: target.scope,
                kind: TouchKind::Write,
                source: TouchSource::Tool("write".into()),
                start: at(start),
                end: at(end),
                tool_call_id: Some(id.into()),
                detail: EventDetail::None,
                context,
                time_evidence: TimeEvidence::Recorded,
                content: None,
                observation: None,
                rename: None,
                unavailable_author: None,
            });
            self.model.events.last_mut().unwrap()
        }

        /// A completed tool write whose full result text is known.
        fn write(&mut self, who: ParticipantId, id: &str, target: &FileTarget, time: (i64, i64), text: &str) -> usize {
            let e = self.event(who, id, target, time);
            e.content = Some(ContentFacts { before: None, after: ContentState::Text(text.into()) });
            self.model.events.len() - 1
        }

        /// A watcher change attributed to `(who, id)`'s window, received at `t`.
        fn effect(&mut self, who: ParticipantId, id: &str, rel: &str, t: i64) -> usize {
            let target = FileTarget::project(0, rel);
            let e = self.event(who, id, &target, (t, t));
            e.source = TouchSource::Window("bash".into());
            e.detail = EventDetail::Fs { change: FsChange::Modified, diff: None };
            e.observation = Some(ObservationEvidence {
                observer: OBSERVER,
                seq: t as u64,
                received_at: at(t),
                captured_at: Some(at(t)),
                attribution: AttributionEvidence::WindowMatched,
            });
            self.model.events.len() - 1
        }

        fn window(&mut self, who: ParticipantId, id: &str, start: i64, end: Option<i64>) {
            self.model.tool_windows.push(ToolWindow {
                who,
                tool_call_id: id.into(),
                start: at(start),
                end: end.map(at),
                time_evidence: TimeEvidence::Recorded,
                cwd: None,
            });
        }

        fn run(
            &mut self,
            who: ParticipantId,
            id: &str,
            target: &FileTarget,
            (start, end): (i64, i64),
            outcome: RunOutcome,
        ) {
            let run = ScriptRun {
                target: target.clone(),
                cwd: None,
                start: at(start),
                end: at(end),
                time_evidence: TimeEvidence::Recorded,
                outcome,
            };
            assert!(self.model.record_script_run(who, id, run));
        }

        fn index(&self) -> ScriptRunIndex {
            ScriptRunIndex::build(&self.model)
        }
    }

    fn temp(name: &str, session: usize) -> FileTarget {
        FileTarget { scope: Scope::Session(session), rel: PathBuf::from(format!("/tmp/{name}")) }
    }

    #[test]
    fn script_run_retry_links_each_attempt_to_its_own_revision_and_effects() {
        let mut f = Fixture::new();
        let who = f.session("main");
        let script = temp("helper.py", 0);
        let v1 = f.write(who, "w1", &script, (10, 11), "print(1)\n");
        f.window(who, "r1", 20, Some(22));
        f.run(who, "r1", &script, (20, 22), RunOutcome::Completed);
        let effect = f.effect(who, "r1", "out.txt", 21);
        let v2 = f.write(who, "w2", &script, (30, 31), "print(2)\n");
        f.window(who, "r2", 40, Some(41));
        f.run(who, "r2", &script, (40, 41), RunOutcome::Failed);

        let index = f.index();
        assert_eq!(index.revision_for(who, "r1"), Revision::Event(v1));
        assert_eq!(index.revision_for(who, "r2"), Revision::Event(v2));
        assert_eq!(index.effects(who, "r1"), [effect]);
        assert!(index.effects(who, "r2").is_empty());
        assert_eq!(index.revisions_using(v1), [(who.0, "r1".to_owned())]);
        assert_eq!(index.runs_affecting(effect), [(who.0, "r1".to_owned())]);
    }

    #[test]
    fn script_run_never_falls_back_past_an_unusable_later_mutation() {
        type Mutate = fn(&mut Fixture, ParticipantId, &FileTarget);
        let cases: [(&str, Mutate, RevisionUnknown); 6] = [
            (
                "shell heredoc",
                |f, who, t| f.event(who, "w2", t, (30, 31)).source = TouchSource::Tool("shell".into()),
                RevisionUnknown::ProposedWrite,
            ),
            (
                "diff only",
                |f, who, t| f.event(who, "w2", t, (30, 31)).detail = EventDetail::Diff("+x".into()),
                RevisionUnknown::NotCaptured,
            ),
            (
                "removed",
                |f, who, t| f.event(who, "w2", t, (30, 31)).detail = EventDetail::Removed,
                RevisionUnknown::MovedOrRemoved,
            ),
            (
                "moved away",
                |f, who, t| {
                    f.event(who, "w2", t, (30, 31)).detail =
                        EventDetail::Moved { to: FileTarget::project(0, "elsewhere.py") }
                },
                RevisionUnknown::MovedOrRemoved,
            ),
            (
                "overlapping writes",
                |f, who, t| {
                    f.write(who, "w2", t, (30, 33), "a\n");
                    f.write(who, "w3", t, (31, 32), "b\n");
                },
                RevisionUnknown::Unordered,
            ),
            (
                "write overlapping the run start",
                |f, who, t| {
                    f.write(who, "w2", t, (39, 41), "late\n");
                },
                RevisionUnknown::Unordered,
            ),
        ];
        for (name, mutate, reason) in cases {
            let mut f = Fixture::new();
            let who = f.session("main");
            let script = FileTarget::project(0, "tools/helper.py");
            f.write(who, "w1", &script, (10, 11), "print(1)\n");
            mutate(&mut f, who, &script);
            f.run(who, "r", &script, (40, 42), RunOutcome::Completed);
            assert_eq!(f.index().revision_for(who, "r"), Revision::Unknown(reason), "{name}");
        }
    }

    #[test]
    fn script_run_requires_recorded_bytes_time_and_checkout_coverage() {
        let mut f = Fixture::new();
        let who = f.session("main");
        let script = FileTarget::project(0, "a.py");
        // An actual empty file is a revision; missing text is not.
        let empty = f.write(who, "w1", &script, (10, 11), "");
        f.run(who, "empty", &script, (20, 21), RunOutcome::Completed);
        assert_eq!(f.index().revision_for(who, "empty"), Revision::Event(empty));

        let other = FileTarget::project(0, "b.py");
        f.event(who, "w2", &other, (10, 11));
        f.run(who, "missing", &other, (20, 21), RunOutcome::Completed);
        assert_eq!(f.index().revision_for(who, "missing"), Revision::Unknown(RevisionUnknown::NotCaptured));

        // Uncovered after the observed interval ends.
        let outside = FileTarget::project(0, "c.py");
        f.write(who, "w3", &outside, (990, 991), "x\n");
        f.run(who, "uncovered", &outside, (2000, 2001), RunOutcome::Completed);
        assert_eq!(f.index().revision_for(who, "uncovered"), Revision::Unknown(RevisionUnknown::CheckoutNotObserved));

        let fallback = FileTarget::project(0, "d.py");
        f.write(who, "w4", &fallback, (10, 11), "x\n");
        let run = ScriptRun {
            target: fallback,
            cwd: None,
            start: at(20),
            end: at(21),
            time_evidence: TimeEvidence::Fallback,
            outcome: RunOutcome::Unknown,
        };
        f.model.record_script_run(who, "fallback", run);
        assert_eq!(f.index().revision_for(who, "fallback"), Revision::Unknown(RevisionUnknown::FallbackTime));
    }

    #[test]
    fn script_run_watcher_capture_after_the_run_start_is_not_a_revision() {
        let mut f = Fixture::new();
        let who = f.session("main");
        let script = FileTarget::project(0, "a.py");
        f.write(who, "w1", &script, (10, 11), "old\n");
        let late = f.effect(Model::YOU, "", "a.py", 15);
        f.model.events[late].source = TouchSource::Watcher;
        f.model.events[late].content = Some(ContentFacts { before: None, after: ContentState::Text("new\n".into()) });
        f.model.events[late].observation.as_mut().unwrap().captured_at = Some(at(25));
        f.run(who, "r", &script, (20, 21), RunOutcome::Completed);
        assert_eq!(f.index().revision_for(who, "r"), Revision::Unknown(RevisionUnknown::LateCapture));
    }

    #[test]
    fn script_run_fallback_timed_writes_block_wherever_they_are_stamped() {
        for stamp in [(15, 15), (90, 90)] {
            let mut f = Fixture::new();
            let who = f.session("main");
            let script = FileTarget::project(0, "a.py");
            f.write(who, "w1", &script, (10, 11), "old\n");
            f.write(who, "w2", &script, stamp, "guessed\n");
            f.model.events.last_mut().unwrap().time_evidence = TimeEvidence::Fallback;
            f.run(who, "r", &script, (20, 21), RunOutcome::Completed);
            assert_eq!(f.index().revision_for(who, "r"), Revision::Unknown(RevisionUnknown::Unordered), "{stamp:?}");
        }
    }

    #[test]
    fn script_run_checkout_change_between_write_and_run_names_no_revision() {
        let mut f = Fixture::new();
        let id = ContextId { observer: OBSERVER, sequence: 2 };
        f.model.context_history.contexts.insert(
            id,
            CheckoutContext {
                id,
                checkout: CheckoutId(f.repo.clone()),
                head: HeadState::NonGit,
                first_observed: at(1100),
                last_observed: at(2000),
            },
        );
        let who = f.session("main");
        let script = FileTarget::project(0, "a.py");
        f.write(who, "w1", &script, (990, 991), "before the switch\n");
        f.run(who, "r", &script, (1500, 1501), RunOutcome::Completed);
        assert_eq!(f.index().revision_for(who, "r"), Revision::Unknown(RevisionUnknown::CheckoutChanged));
    }

    /// A warm start (index saved between the write and the run, journal replayed) shows the same
    /// revision and effects as a cold ingest.
    #[test]
    fn script_run_warm_index_matches_cold_ingest() {
        use crate::context::ObservationBatch;
        use crate::context_log::{WatchAuthor, WatchRecord};
        use crate::sessions::{Harness, apply_records};

        let base = std::env::temp_dir().join(format!("antty-script-runs-test-warm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (repo, project) = (base.join("repo"), base.join("omp/project"));
        std::fs::create_dir_all(&project).unwrap();
        let file = project.join("s.jsonl");
        let script = repo.join("tools/helper.py").to_string_lossy().into_owned();
        let rfc = |s: i64| at(s).to_rfc3339();
        let call = |id: &str, tool: &str, args: serde_json::Value, (a, b): (i64, i64), error: bool| {
            [
                serde_json::json!({"type": "custom", "customType": "tool_execution_start",
                    "data": {"toolCallId": id, "toolName": tool, "startedAt": rfc(a), "args": args}}),
                serde_json::json!({"type": "message", "message": {"role": "toolResult", "toolCallId": id,
                    "toolName": tool, "details": {}, "isError": error, "timestamp": at(b).timestamp_millis()}}),
            ]
        };
        let mut first = vec![
            serde_json::json!({"type": "title_change", "title": "warm"}),
            serde_json::json!({"type": "session", "version": 3, "id": "s", "timestamp": rfc(0),
                "cwd": repo.to_string_lossy()}),
        ];
        first.extend(call(
            "w1",
            "write",
            serde_json::json!({"path": script, "content": "print(1)\n"}),
            (10, 11),
            false,
        ));
        let mut rest = Vec::new();
        rest.extend(call("r1", "bash", serde_json::json!({"command": format!("python3 {script}")}), (30, 32), false));
        rest.extend(call("w2", "write", serde_json::json!({"path": script, "content": "print(2)\n"}), (50, 51), false));
        rest.extend(call("r2", "bash", serde_json::json!({"command": format!("python3 {script}")}), (70, 72), true));
        let all: String = first.iter().chain(&rest).map(|r| format!("{r}\n")).collect();
        std::fs::write(&file, all).unwrap();

        let checkout = CheckoutId(repo.clone());
        let context = ContextId { observer: OBSERVER, sequence: 1 };
        let mut batch = ObservationBatch::new(checkout.clone(), 1);
        batch.contexts.push(CheckoutContext {
            id: context,
            checkout: checkout.clone(),
            head: HeadState::NonGit,
            first_observed: at(0),
            last_observed: at(1000),
        });
        let record = WatchRecord {
            checkout,
            rel: "out.txt".into(),
            at: at(31),
            change: FsChange::Modified,
            context: EventContext::Observed(context),
            content: None,
            evidence: ObservationEvidence {
                observer: OBSERVER,
                seq: 1,
                received_at: at(31),
                captured_at: Some(at(31)),
                attribution: AttributionEvidence::WindowMatched,
            },
            rename: None,
            author: Some(WatchAuthor { file: file.clone(), call_id: "r1".into(), tool: "bash".into(), input: None }),
            diff: None,
        };
        let journal = || {
            let mut model = Model::new(vec![repo.clone()]);
            model.install_observation(&batch);
            model
        };

        let mut cold = journal();
        apply_records(&mut cold, Harness::Omp, &project, &file, &first, 30);
        apply_records(&mut cold, Harness::Omp, &project, &file, &rest, 30);
        crate::attrib::apply_record(&mut cold, record.clone());

        let mut saved = Model::new(vec![repo.clone()]);
        apply_records(&mut saved, Harness::Omp, &project, &file, &first, 30);
        let mut warm: Model = rmp_serde::from_slice(&rmp_serde::to_vec(&saved).unwrap()).unwrap();
        warm.adopt_observations_from(&mut journal());
        apply_records(&mut warm, Harness::Omp, &project, &file, &rest, 30);
        crate::attrib::apply_record(&mut warm, record);

        let shown = |model: &Model| {
            let index = ScriptRunIndex::build(model);
            let who = model.file_participant[&file];
            ["r1", "r2"].map(|id| {
                let revision = match index.revision_for(who, id) {
                    Revision::Event(i) => Ok(model.events[i].tool_call_id.clone()),
                    Revision::Unknown(reason) => Err(reason),
                };
                let effects: Vec<_> = index.effects(who, id).iter().map(|&i| model.events[i].rel.clone()).collect();
                (revision, effects, model.script_runs[&(who.0, id.to_owned())].outcome)
            })
        };
        let expected = [
            (Ok(Some("w1".to_owned())), vec![PathBuf::from("out.txt")], RunOutcome::Completed),
            (Ok(Some("w2".to_owned())), vec![], RunOutcome::Failed),
        ];
        assert_eq!(shown(&cold), expected);
        assert_eq!(shown(&warm), expected);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn script_run_temp_revisions_stay_within_the_session_but_name_a_subagent_writer() {
        let mut f = Fixture::new();
        let main = f.session("main");
        let sub = f.subagent(main, "sub");
        let other = f.session("other");
        let script = temp("helper.py", 0);
        let written = f.write(sub, "w1", &script, (10, 11), "print(1)\n");
        f.run(main, "r", &script, (20, 21), RunOutcome::Completed);
        assert_eq!(f.index().revision_for(main, "r"), Revision::Event(written));
        assert_eq!(f.model.events[written].who, sub);

        // Another session reuses the temp name, listed under its own session row.
        f.write(other, "w2", &temp("helper.py", 1), (30, 31), "print(2)\n");
        f.run(main, "r2", &script, (40, 41), RunOutcome::Completed);
        assert_eq!(f.index().revision_for(main, "r2"), Revision::Unknown(RevisionUnknown::OtherSession));
    }

    #[test]
    fn script_run_distinct_worktrees_keep_separate_revisions() {
        let mut f = Fixture::new();
        f.model = Model::new(vec![f.repo.clone(), f.repo.with_extension("side")]);
        let who = f.session("main");
        let main = FileTarget::project(0, "a.py");
        let side = FileTarget::project(1, "a.py");
        f.write(who, "w1", &side, (10, 11), "side\n");
        f.run(who, "r", &main, (20, 21), RunOutcome::Completed);
        assert_eq!(f.index().revision_for(who, "r"), Revision::Unknown(RevisionUnknown::NoRecordedWrite));
    }

    #[test]
    fn script_run_effects_require_an_uncontested_current_window() {
        let mut f = Fixture::new();
        let who = f.session("main");
        let peer = f.session("peer");
        let script = FileTarget::project(0, "a.py");
        f.window(who, "r", 20, Some(30));
        f.run(who, "r", &script, (20, 30), RunOutcome::Completed);
        let within_slack = f.effect(who, "r", "out.txt", 35);
        let after_slack = f.effect(who, "r", "late.txt", 45);
        assert_eq!(f.index().effects(who, "r"), [within_slack]);
        assert!(!f.index().effects(who, "r").contains(&after_slack));

        // A still-open window of another caller in the checkout vetoes the association.
        f.window(peer, "open", 25, None);
        assert!(f.index().effects(who, "r").is_empty());
    }

    #[test]
    fn script_run_ids_reused_after_reset_do_not_inherit_old_effects() {
        let mut f = Fixture::new();
        let who = f.session("main");
        let script = FileTarget::project(0, "a.py");
        f.window(who, "r", 20, Some(30));
        let old = f.effect(who, "r", "out.txt", 25);
        f.model.clear_participant_data(who);
        assert!(f.model.script_runs.is_empty());
        f.window(who, "r", 200, Some(210));
        f.run(who, "r", &script, (200, 210), RunOutcome::Completed);
        assert!(!f.index().effects(who, "r").contains(&old));
    }

    #[test]
    fn script_run_conflicting_targets_for_one_id_create_no_link() {
        let mut f = Fixture::new();
        let who = f.session("main");
        f.run(who, "r", &FileTarget::project(0, "a.py"), (20, 21), RunOutcome::Completed);
        let conflicting = ScriptRun {
            target: FileTarget::project(0, "b.py"),
            cwd: None,
            start: at(20),
            end: at(21),
            time_evidence: TimeEvidence::Recorded,
            outcome: RunOutcome::Completed,
        };
        assert!(!f.model.record_script_run(who, "r", conflicting.clone()));
        assert!(f.model.script_runs.is_empty());
        assert!(!f.model.record_script_run(who, "r", conflicting));
        // The same ID of another participant is an unrelated call.
        let peer = f.session("peer");
        f.run(peer, "r", &FileTarget::project(0, "a.py"), (20, 21), RunOutcome::Completed);
        assert_eq!(f.model.script_runs.len(), 1);
    }

    #[test]
    fn script_run_source_cells_show_their_own_checked_effects() {
        let mut f = Fixture::new();
        let who = f.session("main");
        let cell = f.write(who, "c", &temp("eval/cell.py", 0), (10, 12), "open('o','w')\n");
        f.model.events[cell].source = TouchSource::Tool("eval".into());
        f.window(who, "c", 10, Some(12));
        let effect = f.effect(who, "c", "o", 11);
        assert_eq!(f.index().cell_effects(cell), [effect]);
    }
}
