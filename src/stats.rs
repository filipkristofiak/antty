use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::footprint;
use crate::model::{FileEvent, Model, ParticipantId, ParticipantKind, Scope, Tokens, TouchKind, Ts};
use crate::projection::ActivityProjection;
use crate::tree::{self, Row, Tree};

pub enum Subject {
    /// Everything visible (no row, or the PARTICIPANTS header).
    All,
    /// A session's main agent, subagents and advisors.
    Session(usize),
    /// An individual participant, including You.
    Participant(ParticipantId),
    /// A tree node or forest header's sorted, deduplicated indices into `Model.events`.
    Events(Vec<usize>),
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct UsageTotals {
    pub tokens: Tokens,
    pub responses: usize,
    /// Sum of harness-recorded prices.
    pub reported_usd: f64,
    /// Sum of rate-table estimates for responses without a recorded price.
    pub estimated_usd: f64,
    /// Responses with neither a recorded price nor a known rate.
    pub unpriced: usize,
}

#[derive(Debug, Default, PartialEq)]
pub struct Stats {
    /// (Tool, count), sorted by descending count, then by name.
    pub tools: Vec<(String, usize)>,
    pub calls: usize,
    /// Distinct file targets, excluding web and MCP events.
    pub files_read: usize,
    pub files_written: usize,
    /// Summed participant span seconds (concurrent agents add up); absent for event subjects.
    pub agent_secs: Option<i64>,
    /// Absent for event subjects and individual agents.
    pub prompts: Option<usize>,
    /// Bytes on disk for session logs and their artifacts; absent for event subjects and `you`.
    pub disk: Option<u64>,
    /// Absent for event subjects and `you`.
    pub usage: Option<UsageTotals>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SessionEvents {
    /// Admitted events per `Model.sessions` index (dense; zero for quiet sessions).
    pub by_session: Vec<usize>,
    /// Events of `Model::YOU`.
    pub you: usize,
    /// Events of other participants without a session.
    pub no_session: usize,
    pub total: usize,
    /// Sessions with at least one counted event.
    pub active: usize,
}

pub fn subject_for(model: &Model, tree: &Tree, row: Option<Row>) -> (String, Subject) {
    let Some(row) = row else { return ("all".into(), Subject::All) };
    let mut events = match row {
        // The context lane is coverage evidence, never file activity.
        Row::Fold | Row::ContextLane | Row::Branch(_) | Row::BranchFold => return ("all".into(), Subject::All),
        Row::Section(name) => {
            let roots = match name {
                "files" => &tree.files,
                "mounts" => &tree.mounts,
                "web" => &tree.web,
                "mcp" => &tree.mcp,
                _ => return ("all".into(), Subject::All),
            };
            roots.iter().flat_map(|&idx| tree.nodes[idx].events.iter().copied()).collect()
        }
        Row::Participant(who, _) => {
            let participant = &model.participants[who.0];
            let subject = match (participant.kind, participant.session) {
                (ParticipantKind::Main, Some(session)) => Subject::Session(session),
                _ => Subject::Participant(who),
            };
            return (tree::row_label(model, tree, row), subject);
        }
        Row::Node(idx) => tree.nodes[idx].events.clone(),
    };
    events.sort_unstable();
    events.dedup();
    (tree::row_label(model, tree, row), Subject::Events(events))
}

pub fn compute(model: &Model, projection: &ActivityProjection, subject: &Subject, window: Option<(Ts, Ts)>) -> Stats {
    compute_with_events(model, projection, subject, window, |_| {})
}

/// Compute the all-activity stats and per-session event counts in the same admission loop.
pub fn compute_all_with_session_events(
    model: &Model,
    projection: &ActivityProjection,
    window: Option<(Ts, Ts)>,
) -> (Stats, SessionEvents) {
    let mut by_session = vec![0; model.sessions.len()];
    let (mut you, mut no_session) = (0, 0);
    let stats =
        compute_with_events(model, projection, &Subject::All, window, |e| match model.participants[e.who.0].session {
            Some(i) => by_session[i] += 1,
            None if e.who == Model::YOU => you += 1,
            None => no_session += 1,
        });
    let total = you + no_session + by_session.iter().sum::<usize>();
    let active = by_session.iter().filter(|&&count| count > 0).count();
    (stats, SessionEvents { by_session, you, no_session, total, active })
}

fn compute_with_events(
    model: &Model,
    projection: &ActivityProjection,
    subject: &Subject,
    window: Option<(Ts, Ts)>,
    on_event: impl FnMut(&FileEvent),
) -> Stats {
    let mut tally = Tally::default();
    tally.add_with_events(model, projection, subject, window, None, on_event);
    // Session logs are session-wide; a scoped selection never prorates them.
    if projection.is_unrestricted()
        && let Some(bytes) = disk(model, subject, window)
    {
        tally.add_disk(bytes);
    }
    tally.finish()
}

pub fn disk(model: &Model, subject: &Subject, window: Option<(Ts, Ts)>) -> Option<u64> {
    let counted = |idx| {
        model.session_visible(idx)
            && window.is_none_or(|(ws, we)| {
                let s = &model.sessions[idx];
                s.start < we && s.end.unwrap_or(s.last_seen) >= ws
            })
    };
    let bytes = |p: &Path| model.footprints.get(p).copied().unwrap_or(0);
    match subject {
        Subject::All => {
            let mut logs = vec![Vec::new(); model.sessions.len()];
            for p in &model.participants {
                if let (Some(idx), Some(file)) = (p.session, p.file.as_deref())
                    && counted(idx)
                {
                    logs[idx].push(file);
                }
            }
            Some(logs.iter().map(|logs| footprint::session(logs, bytes)).sum())
        }
        Subject::Session(idx) => {
            if !counted(*idx) {
                return Some(0);
            }
            let logs: Vec<_> = model
                .participants
                .iter()
                .filter(|p| p.session == Some(*idx))
                .filter_map(|p| p.file.as_deref())
                .collect();
            Some(footprint::session(&logs, bytes))
        }
        Subject::Participant(who) => {
            let p = &model.participants[who.0];
            p.file.as_deref().map(|file| if p.session.is_none_or(counted) { bytes(file) } else { 0 })
        }
        Subject::Events(_) => None,
    }
}

/// One distinct file target: the project that owns a project-relative path (when merging
/// models from several projects), the scope, and the path.
type FileKey<'a> = (Option<&'a Path>, Scope, &'a Path);

/// Stats summed over several models. Tool and call counts, agent time and prompts add up;
/// files read and written are counted once across all models.
#[derive(Default)]
pub struct Tally<'a> {
    tools: HashMap<&'a str, usize>,
    read: HashSet<FileKey<'a>>,
    written: HashSet<FileKey<'a>>,
    agent_secs: Option<i64>,
    prompts: Option<usize>,
    disk: Option<u64>,
    usage: Option<UsageTotals>,
}

impl<'a> Tally<'a> {
    /// Add `model`'s stats. `project` identifies the project owning the model's single root,
    /// so models of the same project (its worktrees) share project-relative files and models
    /// of different projects do not; `None` keeps the model's own root index.
    pub fn add(
        &mut self,
        model: &'a Model,
        projection: &ActivityProjection,
        subject: &Subject,
        window: Option<(Ts, Ts)>,
        project: Option<&'a Path>,
    ) {
        self.add_with_events(model, projection, subject, window, project, |_| {});
    }

    fn add_with_events(
        &mut self,
        model: &'a Model,
        projection: &ActivityProjection,
        subject: &Subject,
        window: Option<(Ts, Ts)>,
        project: Option<&'a Path>,
        mut on_event: impl FnMut(&FileEvent),
    ) {
        let matches_who = |who: ParticipantId| match subject {
            Subject::All | Subject::Events(_) => true,
            Subject::Session(session) => model.participants[who.0].session == Some(*session),
            Subject::Participant(participant) => who == *participant,
        };
        let contains = |at| window.is_none_or(|(ws, we)| ws <= at && at < we);
        let event_visible = |i: usize| {
            let e = &model.events[i];
            window.is_none_or(|(ws, we)| e.start < we && e.end >= ws) && projection.visible(model, i)
        };

        let (tools, read, written) = (&mut self.tools, &mut self.read, &mut self.written);
        let mut count_file = |e: &'a FileEvent| {
            if !matches!(e.scope, Scope::WebSearch | Scope::WebFetch | Scope::Mcp) {
                let files = match e.kind {
                    TouchKind::Read => &mut *read,
                    TouchKind::Write => &mut *written,
                };
                let key = match e.scope {
                    Scope::Project(_) if project.is_some() => (project, Scope::Project(0), e.rel.as_path()),
                    // Session-scoped paths are absolute, so the session index is not part of identity.
                    Scope::Session(_) => (None, Scope::Session(0), e.rel.as_path()),
                    scope => (None, scope, e.rel.as_path()),
                };
                files.insert(key);
            }
        };
        if let Subject::Events(indices) = subject {
            let mut seen = HashSet::new();
            // Reuse one owned lookup key instead of allocating a String per distinct call ID.
            let mut key = (0, String::new());
            for e in indices.iter().filter(|&&idx| event_visible(idx)).map(|&idx| &model.events[idx]) {
                count_file(e);
                on_event(e);
                if let Some(id) = e.tool_call_id.as_deref()
                    && seen.insert((e.who.0, id))
                {
                    key.0 = e.who.0;
                    key.1.clear();
                    key.1.push_str(id);
                    if projection.call(&key)
                        && let Some(call) = model.tool_calls.get(&key)
                    {
                        *tools.entry(&call.tool).or_default() += 1;
                    }
                }
            }
        } else {
            for (i, e) in model.events.iter().enumerate() {
                if matches_who(e.who) && event_visible(i) {
                    count_file(e);
                    on_event(e);
                }
            }
            for (key, call) in &model.tool_calls {
                let who = ParticipantId(key.0);
                if contains(call.start) && matches_who(who) && model.visible(who) && projection.call(key) {
                    *tools.entry(&call.tool).or_default() += 1;
                }
            }
        }

        if !matches!(subject, Subject::Events(_) | Subject::Participant(Model::YOU)) {
            let totals = self.usage.get_or_insert_with(Default::default);
            for (key, u) in &model.usage {
                let who = ParticipantId(key.0);
                if contains(u.at) && matches_who(who) && model.visible(who) && projection.usage(key) {
                    totals.tokens.add(u.tokens);
                    totals.responses += 1;
                    if let Some(cost) = u.reported_usd {
                        totals.reported_usd += cost;
                    } else if let Some(cost) = crate::pricing::estimate(u) {
                        totals.estimated_usd += cost;
                    } else {
                        totals.unpriced += 1;
                    }
                }
            }
        }

        if !matches!(subject, Subject::Events(_)) {
            let secs: i64 = projection
                .spans(model)
                .iter()
                .filter(|s| {
                    matches_who(s.who)
                        && model.visible(s.who)
                        && (!matches!(subject, Subject::All) || s.who != Model::YOU)
                })
                .map(|s| {
                    let (start, end) = window.map_or((s.start, s.end), |(ws, we)| (s.start.max(ws), s.end.min(we)));
                    (end - start).num_seconds().max(0)
                })
                .sum();
            *self.agent_secs.get_or_insert(0) += secs;
        }
        if let Subject::All | Subject::Participant(Model::YOU) | Subject::Session(_) = subject {
            let prompts = model
                .prompts
                .iter()
                .enumerate()
                .filter(|&(i, p)| {
                    contains(p.at)
                        && projection.prompt(i)
                        && model.session_visible(p.session)
                        && !matches!(subject, Subject::Session(s) if *s != p.session)
                })
                .count();
            *self.prompts.get_or_insert(0) += prompts;
        }
    }

    pub fn add_disk(&mut self, bytes: u64) {
        *self.disk.get_or_insert(0) += bytes;
    }

    pub fn finish(self) -> Stats {
        let calls = self.tools.values().sum();
        let mut tools: Vec<_> = self.tools.into_iter().map(|(tool, count)| (tool.to_owned(), count)).collect();
        tools.sort_unstable_by(|(a, x), (b, y)| y.cmp(x).then_with(|| a.cmp(b)));
        Stats {
            tools,
            calls,
            files_read: self.read.len(),
            files_written: self.written.len(),
            agent_secs: self.agent_secs,
            prompts: self.prompts,
            disk: self.disk,
            usage: self.usage,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filter::{Action, ActionFilter};
    use crate::model::{EventDetail, Prompt, Session, Span, TouchSource};
    use crate::tree::FilesView;
    use std::path::{Path, PathBuf};

    /// Stats for the default, unrestricted view.
    fn compute(model: &Model, subject: &Subject, window: Option<(Ts, Ts)>) -> Stats {
        super::compute(model, &ActivityProjection::unrestricted(model), subject, window)
    }

    #[test]
    fn stats_respect_subject_window_and_visibility() {
        let time = |sec| Ts::from_timestamp(sec, 0).unwrap();
        let root = PathBuf::from("/project");
        let mut model = Model::new(vec![root.clone()]);
        let file = root.join("main.jsonl");
        let main = model.get_or_create_participant(&file, ParticipantKind::Main, "main".into(), Some(0), None);
        let sub = model.get_or_create_participant(
            Path::new("/project/sub.jsonl"),
            ParticipantKind::Subagent,
            "sub".into(),
            Some(0),
            Some(main),
        );
        model.footprints = HashMap::from([("/project/main.jsonl".into(), 100), ("/project/sub.jsonl".into(), 30)]);
        model.sessions.push(Session {
            file,
            id: "session".into(),
            title: "Session title".into(),
            cwd: root,
            start: time(0),
            end: None,
            last_seen: time(20),
            main,
        });
        for (who, id, tool, at) in
            [(main, "b1", "bash", 0), (main, "b2", "bash", 1), (main, "r1", "read", 2), (sub, "g1", "grep", 10)]
        {
            model.record_tool_call(who, id, tool, time(at), crate::context::TimeEvidence::Recorded, None);
        }
        let read = FileEvent {
            who: main,
            rel: "a.rs".into(),
            scope: Scope::Project(0),
            kind: TouchKind::Read,
            source: TouchSource::Tool("read".into()),
            start: time(2),
            end: time(5),
            tool_call_id: Some("r1".into()),
            detail: EventDetail::None,
            context: Default::default(),
            time_evidence: crate::context::TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        };
        let write = FileEvent {
            who: sub,
            rel: "b.rs".into(),
            kind: TouchKind::Write,
            source: TouchSource::Tool("write".into()),
            start: time(10),
            end: time(12),
            tool_call_id: None,
            ..read.clone()
        };
        model.events.extend([read.clone(), write, read]);
        model.spans.extend([
            Span { who: main, start: time(0), end: time(8) },
            Span { who: sub, start: time(6), end: time(12) },
            Span { who: Model::YOU, start: time(0), end: time(20) },
        ]);
        let prompt = |at| Prompt { at, session: 0, time_evidence: crate::context::TimeEvidence::Recorded };
        model.prompts.extend([prompt(time(5)), prompt(time(20))]);

        let tree = Tree::build(
            &model,
            FilesView::Merged,
            &ActivityProjection::unrestricted(&model),
            crate::tree::FilesSource::Working,
        );
        let (label, session) = subject_for(&model, &tree, Some(Row::Participant(main, 0)));
        assert!(label.starts_with("Session title"));
        let total = Stats {
            tools: vec![("bash".into(), 2), ("grep".into(), 1), ("read".into(), 1)],
            calls: 4,
            files_read: 1,
            files_written: 1,
            agent_secs: Some(14),
            prompts: Some(2),
            disk: Some(130),
            usage: Some(UsageTotals::default()),
        };
        assert_eq!(compute(&model, &session, None), total);
        assert_eq!(compute(&model, &Subject::All, None), total);
        let agent = compute(&model, &Subject::Participant(sub), None);
        assert_eq!(agent.tools, vec![("grep".into(), 1)]);
        assert_eq!(agent.prompts, None);
        assert_eq!(agent.disk, Some(30));
        assert_eq!(compute(&model, &Subject::Participant(Model::YOU), None).disk, None);

        let file = Subject::Events(vec![0, 2]);
        let selected = compute(&model, &file, None);
        assert_eq!(selected.tools, vec![("read".into(), 1)]);
        assert_eq!(selected.agent_secs, None);
        assert_eq!(selected.disk, None);
        let window = Some((time(5), time(20)));
        assert_eq!(compute(&model, &file, window), selected);
        let ranged = compute(&model, &session, window);
        assert_eq!(ranged.tools, vec![("grep".into(), 1)]);
        assert_eq!(ranged.agent_secs, Some(9));
        assert_eq!(ranged.prompts, Some(1));
        assert_eq!(ranged.disk, Some(130));
        assert_eq!(compute(&model, &session, Some((time(30), time(40)))).disk, Some(0));

        model.action_filter = Some(ActionFilter { actions: HashSet::from([Action::Write]), ..Default::default() });
        assert_eq!(compute(&model, &file, None), Stats::default());
        assert_eq!(compute(&model, &session, None), Stats { files_read: 0, ..total });
        model.session_filter.insert(1);
        assert_eq!(
            compute(&model, &session, None),
            Stats {
                agent_secs: Some(0),
                prompts: Some(0),
                disk: Some(0),
                usage: Some(UsageTotals::default()),
                ..Default::default()
            }
        );
    }

    #[test]
    fn usage_totals_respect_subject_window_and_pricing() {
        use crate::context::TimeEvidence;
        use crate::model::Usage;

        let time = |sec| Ts::from_timestamp(sec, 0).unwrap();
        let root = PathBuf::from("/project");
        let mut model = Model::new(vec![root.clone()]);
        let [main, other] = ["main", "other"].map(|name| {
            let file = root.join(format!("{name}.jsonl"));
            let session = model.sessions.len();
            let main = model.get_or_create_participant(&file, ParticipantKind::Main, name.into(), Some(session), None);
            model.sessions.push(Session {
                file,
                id: name.into(),
                title: name.into(),
                cwd: root.clone(),
                start: time(0),
                end: None,
                last_seen: time(20),
                main,
            });
            main
        });
        let sub = model.get_or_create_participant(
            &root.join("sub.jsonl"),
            ParticipantKind::Subagent,
            "sub".into(),
            Some(0),
            Some(main),
        );
        let tokens = Tokens { input: 100, output: 20, cache_read: 300, cache_write: 0 };
        for (who, sec, name, reported_usd) in [
            (main, 1, "gpt-6.2-sol", Some(0.5)),
            (sub, 2, "gpt-6.2-sol", None),
            (sub, 3, "mystery-model", None),
            (other, 2, "gpt-6.2-sol", Some(5.0)),
        ] {
            model.record_usage(
                who,
                sec.to_string(),
                Usage {
                    at: time(sec),
                    time_evidence: TimeEvidence::Recorded,
                    model: Some(name.into()),
                    tokens,
                    cache_write_1h: 0,
                    reported_usd,
                    cwd: None,
                },
            );
        }
        let session = Subject::Session(0);
        let usage = compute(&model, &session, None).usage.unwrap();
        assert_eq!((usage.responses, usage.unpriced, usage.tokens.total()), (3, 1, 1260));
        assert_eq!(usage.reported_usd, 0.5);
        assert!((usage.estimated_usd - (100.0 * 2.0 + 20.0 * 10.0 + 300.0 * 0.1) / 1e6).abs() < 1e-12);
        assert_eq!(compute(&model, &Subject::Events(vec![]), None).usage, None);
        assert_eq!(compute(&model, &Subject::Participant(Model::YOU), None).usage, None);
        let window = Some((time(2), time(3)));
        let ranged = compute(&model, &session, window).usage.unwrap();
        assert_eq!((ranged.responses, ranged.unpriced, ranged.tokens), (1, 0, tokens));
        assert_eq!((ranged.reported_usd, ranged.estimated_usd), (0.0, usage.estimated_usd));
        assert_eq!(compute(&model, &Subject::Participant(sub), None).usage.unwrap().responses, 2);

        model.session_filter.insert(0);
        model.action_filter = Some(ActionFilter { actions: HashSet::from([Action::Write]), ..Default::default() });
        assert_eq!(compute(&model, &Subject::All, None).usage, Some(usage));
    }

    #[test]
    fn tally_dedupes_project_files_only_within_one_project() {
        let model = |root: &str, id: &str| {
            let root = PathBuf::from(root);
            let mut model = Model::new(vec![root.clone()]);
            let who = model.get_or_create_participant(
                &root.join("s.jsonl"),
                ParticipantKind::Main,
                "main".into(),
                None,
                None,
            );
            model.record_tool_call(who, id, "read", Ts::UNIX_EPOCH, crate::context::TimeEvidence::Recorded, None);
            model.events.push(FileEvent {
                who,
                rel: "src/main.rs".into(),
                scope: Scope::Project(0),
                kind: TouchKind::Read,
                source: TouchSource::Tool("read".into()),
                start: Ts::UNIX_EPOCH,
                end: Ts::UNIX_EPOCH,
                tool_call_id: Some(id.into()),
                detail: EventDetail::None,
                context: Default::default(),
                time_evidence: crate::context::TimeEvidence::Recorded,
                content: None,
                observation: None,
                rename: None,
                unavailable_author: None,
            });
            model
        };
        let (repo, worktree, other) = (model("/repo", "a"), model("/repo-wt", "b"), model("/other", "c"));
        let mut tally = Tally::default();
        for (model, project) in [(&repo, "/repo"), (&worktree, "/repo"), (&other, "/other")] {
            tally.add(model, &ActivityProjection::unrestricted(model), &Subject::All, None, Some(Path::new(project)));
        }
        let stats = tally.finish();
        assert_eq!((stats.calls, stats.files_read), (3, 2));
    }

    #[test]
    fn session_events_count_records_under_the_same_projection_and_window() {
        use crate::context::{CheckoutId, EventContext, TimeEvidence};
        use crate::projection::ActivityScope;

        let time = |sec| Ts::from_timestamp(sec, 0).unwrap();
        let root = PathBuf::from("/project");
        let side = PathBuf::from("/side");
        let mut model = Model::new(vec![root.clone(), side.clone()]);
        let main_ref = model.observe_for_tests(0, 1, time(0), time(30), "refs/heads/main");
        let side_ref = model.observe_for_tests(1, 2, time(0), time(30), "refs/heads/feature");
        for (i, log) in ["first", "second", "third", "z", "a", "quiet"].into_iter().enumerate() {
            let file = root.join(format!("{log}.jsonl"));
            let main = model.get_or_create_participant(&file, ParticipantKind::Main, log.into(), Some(i), None);
            model.sessions.push(Session {
                file,
                id: log.into(),
                title: "Same title".into(),
                cwd: root.clone(),
                start: time(0),
                end: None,
                last_seen: time(30),
                main,
            });
        }
        let first = model.sessions[0].main;
        let sub = model.get_or_create_participant(
            &root.join("sub.jsonl"),
            ParticipantKind::Subagent,
            "sub".into(),
            Some(0),
            Some(first),
        );
        let event = |who, start, end| FileEvent {
            who,
            start: time(start),
            end: time(end),
            rel: "a.rs".into(),
            scope: Scope::Project(0),
            kind: TouchKind::Read,
            source: TouchSource::Tool("read".into()),
            tool_call_id: None,
            detail: EventDetail::None,
            context: EventContext::Observed(main_ref),
            time_evidence: TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        };
        model.record_tool_call(first, "read-many", "read", time(12), TimeEvidence::Recorded, None);
        for (i, count) in [7, 5, 3, 2, 1].into_iter().enumerate() {
            let who = model.sessions[i].main;
            for j in 0..count {
                let e = match (i, j) {
                    (0, 0) => event(first, 9, 10), // inclusive left end
                    (0, 1) => FileEvent {
                        scope: Scope::Project(1),
                        context: EventContext::Observed(side_ref),
                        ..event(sub, 12, 12)
                    },
                    (0, 2 | 3) => FileEvent { tool_call_id: Some("read-many".into()), ..event(first, 12, 12) },
                    (1, 0) => FileEvent {
                        kind: TouchKind::Write,
                        source: TouchSource::Tool("write".into()),
                        ..event(who, 12, 12)
                    },
                    (4, 0) => event(who, 19, 19),
                    _ => event(who, 12, 12),
                };
                model.events.push(e);
            }
        }
        model.events.push(FileEvent {
            scope: Scope::Session(4),
            rel: "/tmp/test.rs".into(),
            ..event(Model::YOU, 13, 13)
        });
        model.events.push(FileEvent {
            scope: Scope::Mcp,
            source: TouchSource::Tool("mcp".into()),
            context: EventContext::Unknown,
            ..event(Model::YOU, 14, 14)
        });
        model.events.push(event(first, 8, 9)); // wholly before the window
        model.events.push(event(model.sessions[4].main, 20, 21)); // exclusive right start
        model.events.push(FileEvent { source: TouchSource::Watcher, ..event(model.sessions[5].main, 12, 12) });
        model.action_filter = Some(ActionFilter {
            actions: HashSet::from([Action::Read, Action::Write, Action::Mcp]),
            ..Default::default()
        });

        let projection = ActivityProjection::unrestricted(&model);
        let window = Some((time(10), time(20)));
        let (stats, events) = compute_all_with_session_events(&model, &projection, window);
        assert_eq!(stats, compute(&model, &Subject::All, window));
        assert_eq!(stats.calls, 1, "two event records belong to one call");
        let counts = |by_session: [usize; 6], you, total, active| SessionEvents {
            by_session: by_session.into(),
            you,
            no_session: 0,
            total,
            active,
        };
        assert_eq!(events, counts([7, 5, 3, 2, 1, 0], 2, 20, 5));
        let (_, all) = compute_all_with_session_events(&model, &projection, None);
        assert_eq!(all, counts([8, 5, 3, 2, 2, 0], 2, 22, 5));

        let checkout = CheckoutId(root);
        let scope = ActivityScope::ObservedRef { checkout, full_ref: "refs/heads/main".into() };
        let scoped = ActivityProjection::build(&model, &scope, None, Some(time(16)), 30);
        let (_, scoped_events) = compute_all_with_session_events(&model, &scoped, None);
        assert_eq!(scoped_events, counts([7, 5, 3, 2, 0, 0], 1, 18, 4));
        let other = ActivityProjection::build(&model, &ActivityScope::All, Some(&CheckoutId(side)), None, 30);
        assert_eq!(compute_all_with_session_events(&model, &other, None).1.by_session, [1, 0, 0, 0, 0, 0]);

        model.session_filter.insert(0); // same filter the session picker applies
        let (_, picked) = compute_all_with_session_events(&model, &projection, window);
        assert_eq!(picked, counts([7, 0, 0, 0, 0, 0], 2, 9, 1));
        model.session_filter.clear();
        model.session_filter.insert(5);
        let (_, no_owner) = compute_all_with_session_events(&model, &projection, window);
        assert_eq!(no_owner, counts([0; 6], 2, 2, 0));
        assert_eq!(
            compute_all_with_session_events(&model, &projection, Some((time(30), time(40)))).1,
            counts([0; 6], 0, 0, 0),
        );

        model.session_filter.clear();
        let loose = model.get_or_create_participant(
            Path::new("/project/loose.jsonl"),
            ParticipantKind::Main,
            "loose".into(),
            None,
            None,
        );
        model.events.push(event(loose, 12, 12));
        let projection = ActivityProjection::unrestricted(&model);
        let (_, loose_events) = compute_all_with_session_events(&model, &projection, window);
        assert_eq!(loose_events, SessionEvents { no_session: 1, total: 21, ..counts([7, 5, 3, 2, 1, 0], 2, 20, 5) });
    }
}
