use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use chrono::Duration;
use serde_json::Value;

use crate::context::{
    AttributionEvidence, CheckoutId, ContentFacts, ContentState, ContentUnavailable, EventContext, ObservationEvidence,
    ObservedFs, PathPresence, PathSample, RenameEndpoint, SampleId, TimeEvidence,
};
use crate::context_log::{WatchAuthor, WatchRecord};
use crate::model::{
    EventDetail, FileEvent, FsChange, Model, ParticipantId, Scope, ToolWindow, TouchKind, TouchSource, Ts,
};
use crate::watch::FsKind;

const CLASSIFY_DELAY_SECS: i64 = 5;
pub(crate) const TOOL_RECEIPT_SLACK_SECS: i64 = 8;
const PERSIST_INPUT_MAX: usize = 4096;

fn cap_input(s: &str) -> String {
    if s.len() <= PERSIST_INPUT_MAX {
        return s.to_owned();
    }
    let mut end = PERSIST_INPUT_MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n… (truncated)", &s[..end])
}

fn fs_kind_to_change(kind: FsKind) -> FsChange {
    match kind {
        FsKind::Created => FsChange::Created,
        FsKind::Modified => FsChange::Modified,
        FsKind::Removed => FsChange::Removed,
    }
}

pub(crate) fn state_file_stem(root: &Path) -> String {
    root.to_string_lossy().replace('/', "_")
}

#[derive(Default)]
pub struct Attributor {
    pending: Vec<ObservedFs>,
    discarded: Vec<(CheckoutId, ObservationEvidence)>,
}

impl Attributor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, observed: ObservedFs) {
        self.pending.push(observed);
    }

    pub fn classify_and_apply(&mut self, model: &mut Model, now: Ts) -> Vec<WatchRecord> {
        self.drain(model, Some(now - Duration::seconds(CLASSIFY_DELAY_SECS)))
    }

    pub fn finish(&mut self, model: &mut Model) -> Vec<WatchRecord> {
        self.drain(model, None)
    }

    /// Enqueue these after the corresponding completed rows, so replay distinguishes a deliberate
    /// suppression from a notification still pending when a process crashed.
    pub fn take_discarded(&mut self) -> Vec<(CheckoutId, ObservationEvidence)> {
        std::mem::take(&mut self.discarded)
    }

    fn drain(&mut self, model: &mut Model, cutoff: Option<Ts>) -> Vec<WatchRecord> {
        let mut paths = HashMap::<&Path, (usize, bool)>::new();
        for observed in &self.pending {
            for path in std::iter::once(observed.raw.path.as_path()).chain(observed.raw.rename.as_deref()) {
                let (count, waiting) = paths.entry(path).or_default();
                *count += 1;
                *waiting |= cutoff.is_some_and(|cutoff| observed.raw.at > cutoff);
            }
        }
        let disposition: Vec<_> = self
            .pending
            .iter()
            .map(|observed| {
                let (count, waiting) = paths[observed.raw.path.as_path()];
                let (other_count, other_waiting) = observed.raw.rename.as_deref().map_or((0, false), |to| paths[to]);
                (count.max(other_count), waiting || other_waiting)
            })
            .collect();
        let mut grouped = Vec::<Batch>::new();
        let mut previous = HashMap::<PathBuf, usize>::new();
        for (observed, (count, waiting)) in std::mem::take(&mut self.pending).into_iter().zip(disposition) {
            if waiting {
                self.pending.push(observed);
                continue;
            }
            let path = &observed.raw.path;
            if let Some(to) = &observed.raw.rename {
                previous.remove(to);
                previous.remove(path);
            } else if let Some(&i) = previous.get(path) {
                let batch = &mut grouped[i];
                if can_join(model, batch, &observed) {
                    // An endpoint-less first receipt adopts the shared baseline that predates it.
                    let first_at = batch.elided.first().map_or(batch.last.raw.at, |e| e.received_at);
                    if batch.before.is_none()
                        && observed
                            .before
                            .and_then(|id| model.context_history.samples.get(&id))
                            .is_some_and(|s| s.at < first_at)
                    {
                        batch.before = observed.before;
                    }
                    batch.elided.push(batch.last.evidence.clone());
                    batch.last = observed;
                    continue;
                }
            }
            if observed.raw.rename.is_none() {
                previous.insert(path.clone(), grouped.len());
            }
            grouped.push(Batch::new(observed, count));
        }
        grouped.sort_by_key(|batch| batch.last.raw.at);
        let mut records = Vec::new();
        for batch in grouped {
            self.classify_one(model, batch, cutoff.is_some(), &mut records);
        }
        records
    }

    fn classify_one(&mut self, model: &mut Model, batch: Batch, settled: bool, records: &mut Vec<WatchRecord>) {
        let Batch { last, before, first_kind, count, elided } = batch;
        let (root, checkout, rel) = if let Some(pair) = &last.rename {
            let Some(root) = model.checkout_root(&pair.from.checkout) else { return };
            (root, pair.from.checkout.clone(), pair.from.rel.clone())
        } else {
            let Some((root, rel)) = model.project_rel(&last.raw.path) else { return };
            (root, CheckoutId(model.roots[root].path.clone()), rel)
        };
        let at = last.raw.at;
        let mut evidence = last.evidence;
        let context = checked_context(model, root, last.context, &evidence);
        let mut change = fs_kind_to_change(last.raw.kind);
        let before_sample = if matches!(context, EventContext::Observed(_)) {
            endpoint(model, before, &checkout, &rel, context).filter(|s| s.at < at)
        } else {
            None
        };
        let after_sample = endpoint(model, last.after, &checkout, &rel, context)
            .filter(|s| Some(s.at) == evidence.captured_at && at <= s.at);
        if !elided.is_empty()
            && matches!(first_kind, FsKind::Created)
            && matches!(last.raw.kind, FsKind::Removed)
            && count == elided.len() + 1
            && verified_change(before_sample, after_sample) == Some(None)
        {
            self.discarded.extend(elided.into_iter().chain([evidence]).map(|e| (checkout.clone(), e)));
            return;
        }
        if !elided.is_empty()
            && let Some(Some(net)) = verified_change(before_sample, after_sample)
        {
            change = net;
        }

        // A late sample can describe the path but cannot erase an incompatible callback.
        let compatible = verified_change(before_sample, after_sample) == Some(Some(change));
        let facts = Some(ContentFacts {
            before: before_sample.filter(|_| compatible).map(|s| s.content.clone()),
            after: after_sample
                .filter(|sample| {
                    agrees_with_callback(change, sample.presence) || sample.presence == PathPresence::Unknown
                })
                .map_or(ContentState::Unavailable(ContentUnavailable::NotCaptured), |sample| sample.content.clone()),
        });
        let mut author = None;
        if !matches!(context, EventContext::Observed(_))
            || evidence.attribution == AttributionEvidence::TransitionUncertain
        {
            if context == EventContext::Uncertain {
                evidence.attribution = AttributionEvidence::TransitionUncertain;
            }
        } else if last.rename.is_none() {
            let lower = at - Duration::seconds(TOOL_RECEIPT_SLACK_SECS);
            let mut nearby = model.events.iter().filter(|e| {
                e.kind != TouchKind::Read
                    && e.scope == Scope::Project(root)
                    && e.rel == rel
                    && matches!(&e.source, TouchSource::Tool(t) if t != "shell")
                    && e.end >= lower
                    && e.start <= evidence.captured_at.unwrap_or(at)
            });
            if let Some(tool) = nearby.next() {
                if nearby.next().is_none()
                    && settled
                    && count == 1
                    && compatible
                    && let (Some(before), Some(after)) = (before_sample, after_sample)
                    && is_echo(model, root, tool, before, after, at, context)
                {
                    self.discarded.push((checkout, evidence));
                    return;
                }
                evidence.attribution = AttributionEvidence::PossibleDuplicate;
            } else if settled && count == 1 && compatible {
                author = window_author(model, root, at, context);
                if author.is_some() {
                    evidence.attribution = AttributionEvidence::WindowMatched;
                }
            }
        }
        self.discarded.extend(elided.into_iter().map(|e| (checkout.clone(), e)));
        let record = WatchRecord {
            checkout,
            rel,
            at,
            change,
            context,
            content: facts,
            evidence,
            rename: last.rename,
            author,
            diff: None,
        };
        apply_record(model, record.clone());
        records.push(record);
    }
}

struct Batch {
    before: Option<SampleId>,
    first_kind: FsKind,
    last: ObservedFs,
    count: usize,
    elided: Vec<ObservationEvidence>,
}

impl Batch {
    fn new(last: ObservedFs, count: usize) -> Self {
        Self { before: last.before, first_kind: last.raw.kind, last, count, elided: Vec::new() }
    }
}

fn checked_context(model: &Model, root: usize, context: EventContext, evidence: &ObservationEvidence) -> EventContext {
    match context {
        EventContext::Observed(_) => {
            let resolved = model.resolve_context(
                root,
                evidence.received_at,
                evidence.captured_at.unwrap_or(evidence.received_at),
                TimeEvidence::Recorded,
            );
            if resolved == context { context } else { EventContext::Uncertain }
        }
        _ => context,
    }
}

fn endpoint<'a>(
    model: &'a Model,
    id: Option<SampleId>,
    checkout: &CheckoutId,
    rel: &Path,
    context: EventContext,
) -> Option<&'a PathSample> {
    model
        .context_history
        .samples
        .get(&id?)
        .filter(|sample| sample.checkout == *checkout && sample.rel == rel && sample.context == context)
}

fn agrees_with_callback(change: FsChange, presence: PathPresence) -> bool {
    match change {
        FsChange::Created | FsChange::Modified => matches!(presence, PathPresence::Present { .. }),
        FsChange::Removed => presence == PathPresence::Absent,
    }
}

/// `Some(None)` is a verified absence at both ends, not unknown evidence.
fn verified_change(before: Option<&PathSample>, after: Option<&PathSample>) -> Option<Option<FsChange>> {
    use PathPresence::{Absent, Present};
    let (before, after) = (before?, after?);
    match (before.presence, after.presence) {
        (Absent, Absent) => Some(None),
        (Absent, Present { .. }) => Some(Some(FsChange::Created)),
        (Present { .. }, Absent) => Some(Some(FsChange::Removed)),
        (a @ Present { .. }, b @ Present { .. })
            if a != b
                || matches!((&before.content, &after.content), (ContentState::Text(a), ContentState::Text(b)) if a != b) =>
        {
            Some(Some(FsChange::Modified))
        }
        _ => None,
    }
}

fn can_join(model: &Model, batch: &Batch, next: &ObservedFs) -> bool {
    let prev = &batch.last;
    // One reconciliation answers every receipt it drained for a path: only the newest
    // receipt carries its endpoints. An endpoint-less earlier receipt is bracketed by
    // them; a superseded round may instead have sampled the path after this receipt.
    if prev.after.is_none()
        && (prev.before == next.before
            || next
                .before
                .and_then(|id| model.context_history.samples.get(&id))
                .is_some_and(|s| s.context == prev.context && (prev.before.is_none() || s.at >= prev.raw.at)))
        && prev.rename.is_none()
        && next.rename.is_none()
        && matches!(prev.context, EventContext::Observed(_))
        && prev.context == next.context
        && prev.raw.generation == next.raw.generation
        && prev.evidence.observer == next.evidence.observer
        && prev.evidence.seq < next.evidence.seq
        && prev.raw.at <= next.raw.at
        && prev.evidence.attribution != AttributionEvidence::TransitionUncertain
        && next.evidence.attribution != AttributionEvidence::TransitionUncertain
    {
        return true;
    }
    if !matches!(prev.context, EventContext::Observed(_))
        || prev.context != next.context
        || prev.raw.generation != next.raw.generation
        || prev.evidence.observer != next.evidence.observer
        || prev.evidence.seq >= next.evidence.seq
        || prev.raw.at >= next.raw.at
        || next.raw.at - prev.raw.at > Duration::seconds(CLASSIFY_DELAY_SECS)
        || prev.after.is_none()
        || prev.after != next.before
        || prev.evidence.attribution == AttributionEvidence::TransitionUncertain
        || next.evidence.attribution == AttributionEvidence::TransitionUncertain
    {
        return false;
    }
    let Some((root, rel)) = model.project_rel(&next.raw.path) else { return false };
    if checked_context(model, root, prev.context, &prev.evidence) != prev.context
        || checked_context(model, root, next.context, &next.evidence) != next.context
    {
        return false;
    }
    let checkout = CheckoutId(model.roots[root].path.clone());
    let get = |id| endpoint(model, id, &checkout, &rel, next.context);
    let (Some(before), Some(shared), Some(after)) = (get(prev.before), get(prev.after), get(next.after)) else {
        return false;
    };
    let net = verified_change(get(batch.before), Some(after));
    before.at < prev.raw.at
        && prev.raw.at <= shared.at
        && Some(shared.at) == prev.evidence.captured_at
        && shared.at < next.raw.at
        && next.raw.at <= after.at
        && Some(after.at) == next.evidence.captured_at
        && model.resolve_context(root, before.at, after.at, TimeEvidence::Recorded) == next.context
        && verified_change(Some(before), Some(shared)) == Some(Some(fs_kind_to_change(prev.raw.kind)))
        && verified_change(Some(shared), Some(after)) == Some(Some(fs_kind_to_change(next.raw.kind)))
        && net.is_some()
}

fn is_echo(
    model: &Model,
    root: usize,
    tool: &FileEvent,
    before: &PathSample,
    after: &PathSample,
    at: Ts,
    context: EventContext,
) -> bool {
    tool.kind == TouchKind::Write
        && tool.context == context
        && tool.time_evidence == TimeEvidence::Recorded
        && before.at < tool.start
        && tool.start <= tool.end
        && tool.end <= at
        && at <= after.at
        && model.resolve_context(root, before.at, after.at, TimeEvidence::Recorded) == context
        && tool.tool_call_id.as_ref().is_none_or(|id| {
            let cwd = model.tool_calls.get(&(tool.who.0, id.clone())).and_then(|call| call.cwd.as_deref());
            model.execution_root(tool.who, cwd).is_none_or(|execution| execution == root)
        })
        && tool.content.as_ref().is_some_and(|facts| {
            facts.before.as_ref() == Some(&before.content)
                && facts.after == after.content
                && matches!(facts.after, ContentState::Text(_) | ContentState::Absent)
                && matches!(before.content, ContentState::Text(_) | ContentState::Absent)
        })
        && !model.context_history.samples.values().any(|sample| {
            sample.checkout == before.checkout
                && sample.rel == before.rel
                && sample.id != before.id
                && sample.id != after.id
                && before.at <= sample.at
                && sample.at <= after.at
        })
        && !model.events.iter().any(|event| {
            !std::ptr::eq(event, tool)
                && event.scope == Scope::Project(root)
                && event.rel == before.rel
                && event.kind != TouchKind::Read
                && event.start <= after.at
                && before.at <= event.end
        })
}

/// A closed window could have produced a change received at `at` in checkout `root`, `context`.
fn window_compatible(model: &Model, window: &ToolWindow, root: usize, at: Ts, context: EventContext) -> bool {
    let Some(end) = window.end else { return false };
    window.start <= at
        && at <= end + Duration::seconds(TOOL_RECEIPT_SLACK_SECS)
        && model.execution_root(window.who, window.cwd.as_deref()) == Some(root)
        && model.resolve_context(root, window.start, end.max(at), window.time_evidence) == context
}

/// The current window of call `(who, id)` matches a change at `at`, and no other window in that
/// checkout competes for it: neither a compatible closed one nor one still open at `at`.
pub(crate) fn call_owns_change(
    model: &Model,
    (who, id): (ParticipantId, &str),
    root: usize,
    at: Ts,
    context: EventContext,
) -> bool {
    let mut own = false;
    for window in &model.tool_windows {
        if window.who == who && window.tool_call_id == id {
            own |= window_compatible(model, window, root, at, context);
        } else if match window.end {
            Some(_) => window_compatible(model, window, root, at, context),
            None => window.start <= at && model.execution_root(window.who, window.cwd.as_deref()) == Some(root),
        } {
            return false;
        }
    }
    own
}

fn window_author(model: &Model, root: usize, at: Ts, context: EventContext) -> Option<WatchAuthor> {
    let mut matching = model.tool_windows.iter().filter(|window| window_compatible(model, window, root, at, context));
    let window = matching.next()?;
    if matching.next().is_some() {
        return None;
    }
    let call = model.call(window.who, &window.tool_call_id);
    Some(WatchAuthor {
        file: model.participants.get(window.who.0)?.file.clone()?,
        call_id: window.tool_call_id.clone(),
        tool: call.map_or_else(|| "bash".into(), |c| c.tool.clone()),
        input: call.map(|c| cap_input(&c.input)),
    })
}

struct ResolvedAuthor {
    who: ParticipantId,
    source: TouchSource,
    call_id: Option<String>,
    unavailable: Option<PathBuf>,
}

fn resolve_author(model: &mut Model, author: Option<WatchAuthor>) -> ResolvedAuthor {
    let mut resolved =
        ResolvedAuthor { who: Model::YOU, source: TouchSource::Watcher, call_id: None, unavailable: None };
    if let Some(author) = author {
        if let Some(&who) = model.file_participant.get(&author.file) {
            resolved.who = who;
            if !author.call_id.is_empty() {
                if model.call(who, &author.call_id).is_none()
                    && let Some(input) = author.input
                {
                    model.record_call(who, &author.call_id, author.tool.clone(), input);
                }
                resolved.source = TouchSource::Window(author.tool);
                resolved.call_id = Some(author.call_id);
            }
        } else {
            resolved.unavailable = Some(author.file);
        }
    }
    resolved
}

/// Apply one classified journal record. A paired notification represents two file effects, but only
/// one journal identity. The destination gets its own checkout and independently checked evidence.
pub fn apply_record(model: &mut Model, mut record: WatchRecord) {
    let author = resolve_author(model, record.author.take());
    if author.unavailable.is_some() {
        record.evidence.attribution = AttributionEvidence::AuthorUnavailable;
    }
    let destination = record.rename.as_ref().and_then(|pair| {
        let root = model.checkout_root(&pair.to.checkout)?;
        let (context, change, content, captured_at) = destination_facts(model, record.at, root, &pair.to);
        let mut evidence = record.evidence.clone();
        evidence.captured_at = captured_at;
        if context == EventContext::Uncertain && author.unavailable.is_none() {
            evidence.attribution = AttributionEvidence::TransitionUncertain;
        }
        Some(FileEvent {
            who: author.who,
            source: author.source.clone(),
            tool_call_id: author.call_id.clone(),
            unavailable_author: author.unavailable.clone(),
            scope: Scope::Project(root),
            rel: pair.to.rel.clone(),
            kind: TouchKind::Write,
            start: record.at,
            end: record.at,
            detail: EventDetail::Fs { change, diff: None },
            context,
            time_evidence: TimeEvidence::Recorded,
            content,
            observation: Some(evidence),
            rename: record.rename.clone(),
        })
    });
    if let Some(root) = model.checkout_root(&record.checkout) {
        model.push_event(FileEvent {
            who: author.who,
            source: author.source,
            tool_call_id: author.call_id,
            unavailable_author: author.unavailable,
            scope: Scope::Project(root),
            rel: record.rel,
            kind: TouchKind::Write,
            start: record.at,
            end: record.at,
            detail: EventDetail::Fs { change: record.change, diff: record.diff },
            context: record.context,
            time_evidence: TimeEvidence::Recorded,
            content: record.content,
            observation: Some(record.evidence),
            rename: record.rename,
        });
    }
    if let Some(event) = destination {
        model.push_event(event);
    }
}

fn destination_facts(
    model: &Model,
    at: Ts,
    root: usize,
    to: &RenameEndpoint,
) -> (EventContext, FsChange, Option<ContentFacts>, Option<Ts>) {
    let Some(after) = to
        .after
        .and_then(|id| model.context_history.samples.get(&id))
        .filter(|s| s.checkout == to.checkout && s.rel == to.rel && at <= s.at)
    else {
        return (EventContext::Unknown, FsChange::Created, None, None);
    };
    let context = if model.resolve_context(root, at, after.at, TimeEvidence::Recorded) == after.context {
        after.context
    } else {
        EventContext::Uncertain
    };
    let before = if matches!(context, EventContext::Observed(_)) {
        endpoint(model, to.before, &to.checkout, &to.rel, context).filter(|sample| sample.at < at)
    } else {
        None
    };
    let change = if before.is_some_and(|sample| matches!(sample.presence, PathPresence::Present { .. })) {
        FsChange::Modified
    } else {
        FsChange::Created
    };
    let content = (context == after.context && agrees_with_callback(change, after.presence))
        .then(|| ContentFacts { before: before.map(|sample| sample.content.clone()), after: after.content.clone() });
    (context, change, content, Some(after.at))
}

/// Read old watcher logs without reclassifying their context or attribution.
pub fn replay(model: &mut Model, state_dir: &Path) -> Option<String> {
    let roots: Vec<_> = model.roots.iter().map(|root| root.path.clone()).collect();
    let mut first_error = None;
    for (i, root) in roots.iter().enumerate() {
        let path = state_dir.join(format!("{}.jsonl", state_file_stem(root)));
        let content = match fs::read_to_string(&path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                first_error
                    .get_or_insert_with(|| format!("failed reading persisted watch events: {}: {e}", path.display()));
                continue;
            }
        };
        for (line_no, line) in content.lines().enumerate() {
            if replay_legacy_line(model, i, root, line).is_none() {
                first_error
                    .get_or_insert_with(|| format!("malformed legacy watch event: {}:{}", path.display(), line_no + 1));
            }
        }
    }
    first_error
}

fn replay_legacy_line(model: &mut Model, root_index: usize, root: &Path, line: &str) -> Option<()> {
    let v: Value = serde_json::from_str(line).ok()?;
    let rel = PathBuf::from(v.get("path")?.as_str()?);
    if rel.as_os_str().is_empty() || rel.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    let at = chrono::DateTime::parse_from_rfc3339(v.get("t")?.as_str()?).ok()?.with_timezone(&chrono::Utc);
    let change = match v.get("change")?.as_str()? {
        "created" => FsChange::Created,
        "modified" => FsChange::Modified,
        "removed" => FsChange::Removed,
        _ => return None,
    };
    let author = match v.get("who")? {
        Value::String(who) if who == "you" => None,
        Value::Object(o) => Some(WatchAuthor {
            file: o.get("file")?.as_str()?.into(),
            call_id: o.get("toolCallId").and_then(Value::as_str).unwrap_or_default().into(),
            tool: o.get("tool").and_then(Value::as_str).unwrap_or("bash").into(),
            input: o.get("input").and_then(Value::as_str).map(str::to_owned),
        }),
        _ => return None,
    };
    let author = resolve_author(model, author);
    let (event_root, rel) = model.project_rel(&root.join(&rel)).unwrap_or((root_index, rel));
    let diff = v.get("diff").and_then(Value::as_str).map(str::to_owned);
    model.push_event(FileEvent {
        who: author.who,
        rel,
        scope: Scope::Project(event_root),
        kind: TouchKind::Write,
        source: author.source,
        start: at,
        end: at,
        tool_call_id: author.call_id,
        detail: EventDetail::Fs { change, diff },
        context: EventContext::Unknown,
        time_evidence: TimeEvidence::Recorded,
        content: None,
        observation: None,
        rename: None,
        unavailable_author: author.unavailable,
    });
    Some(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{CheckoutContext, ContextId, HeadState, PathKind, RenamePair};
    use crate::model::ParticipantKind;
    use crate::watch::RawFs;
    use serde_json::json;
    use uuid::Uuid;

    fn at(seconds: i64) -> Ts {
        chrono::DateTime::from_timestamp(1_700_000_000 + seconds, 0).unwrap()
    }

    fn text(s: &str) -> ContentState {
        ContentState::Text(s.into())
    }

    struct Fixture {
        model: Model,
        checkout: CheckoutId,
        context: ContextId,
    }

    impl Fixture {
        fn new() -> Self {
            let observer = Uuid::new_v4();
            let checkout = CheckoutId(std::env::temp_dir().join(format!("antty-attrib-test-{observer}")));
            let id = ContextId { observer, sequence: 1 };
            let mut model = Model::new(vec![checkout.0.clone()]);
            model.context_history.contexts.insert(
                id,
                CheckoutContext {
                    id,
                    checkout: checkout.clone(),
                    head: HeadState::NonGit,
                    first_observed: at(0),
                    last_observed: at(99),
                },
            );
            Self { model, checkout, context: id }
        }

        fn who(&mut self) -> ParticipantId {
            self.model.get_or_create_participant(
                &self.checkout.0.join("session.jsonl"),
                ParticipantKind::Main,
                "main".into(),
                None,
                None,
            )
        }

        fn sample(&mut self, seq: u64, time: i64, content: ContentState) -> SampleId {
            let id = SampleId { observer: self.context.observer, seq };
            let presence = if content == ContentState::Absent {
                PathPresence::Absent
            } else {
                PathPresence::Present { kind: PathKind::Regular, mode: 0o100644 }
            };
            self.model.context_history.samples.insert(
                id,
                PathSample {
                    id,
                    checkout: self.checkout.clone(),
                    rel: "a.txt".into(),
                    at: at(time),
                    context: EventContext::Observed(self.context),
                    presence,
                    content,
                },
            );
            id
        }

        fn observed(&self, time: i64, kind: FsKind, before: Option<SampleId>, after: Option<SampleId>) -> ObservedFs {
            ObservedFs {
                raw: RawFs { path: self.checkout.0.join("a.txt"), kind, at: at(time), generation: 1, rename: None },
                context: EventContext::Observed(self.context),
                before,
                after,
                evidence: ObservationEvidence {
                    observer: self.context.observer,
                    seq: time as u64,
                    received_at: at(time),
                    captured_at: after.map(|id| self.model.context_history.samples[&id].at),
                    attribution: AttributionEvidence::Unattributed,
                },
                rename: None,
            }
        }

        fn tool_edit(&mut self, before: Option<ContentState>, time_evidence: TimeEvidence) {
            let who = self.who();
            self.model.push_event(FileEvent {
                who,
                rel: "a.txt".into(),
                scope: Scope::Project(0),
                kind: TouchKind::Write,
                source: TouchSource::Tool("edit".into()),
                start: at(3),
                end: at(4),
                tool_call_id: Some("tc1".into()),
                detail: EventDetail::None,
                context: EventContext::Observed(self.context),
                time_evidence,
                content: Some(ContentFacts { before, after: text("after") }),
                observation: None,
                rename: None,
                unavailable_author: None,
            });
        }
    }

    #[test]
    fn ordered_echo_needs_matching_endpoints_recorded_time_and_no_intervening_callback() {
        for (before_fact, time, extra, suppress) in [
            (Some(text("before")), TimeEvidence::Recorded, false, true),
            (None, TimeEvidence::Recorded, false, false),
            (Some(text("different")), TimeEvidence::Recorded, false, false),
            (Some(text("before")), TimeEvidence::Fallback, false, false),
            (Some(text("before")), TimeEvidence::Recorded, true, false),
        ] {
            let mut f = Fixture::new();
            f.tool_edit(before_fact, time);
            let before = f.sample(100, 1, text("before"));
            let after = f.sample(101, 7, text("after"));
            let mut attrib = Attributor::new();
            if extra {
                // The endpoint-less receipt is bracketed by the capture and joins it,
                // so the change is one record that can no longer be suppressed as an echo.
                attrib.push(f.observed(5, FsKind::Modified, None, None));
            }
            attrib.push(f.observed(6, FsKind::Modified, Some(before), Some(after)));
            assert!(attrib.classify_and_apply(&mut f.model, at(10)).is_empty());
            let records = attrib.classify_and_apply(&mut f.model, at(11));
            assert_eq!(records.len(), usize::from(!suppress));
            assert_eq!(attrib.take_discarded().len(), usize::from(suppress) + usize::from(extra));
            assert!(records.iter().all(|r| r.evidence.attribution == AttributionEvidence::PossibleDuplicate));
            if let Some(record) = records.last() {
                assert_eq!(record.at, at(6));
                assert_eq!(record.evidence.captured_at, Some(at(7)));
                assert_eq!(record.content.as_ref().unwrap().before, Some(text("before")));
            }
        }
    }

    #[test]
    fn shell_intent_never_suppresses_the_observed_change() {
        let mut f = Fixture::new();
        f.tool_edit(Some(text("before")), TimeEvidence::Recorded);
        f.model.events.last_mut().unwrap().source = TouchSource::Tool("shell".into());
        let before = f.sample(100, 1, text("before"));
        let after = f.sample(101, 7, text("after"));
        let mut attrib = Attributor::new();
        attrib.push(f.observed(6, FsKind::Modified, Some(before), Some(after)));
        assert!(attrib.classify_and_apply(&mut f.model, at(10)).is_empty());
        assert_eq!(attrib.classify_and_apply(&mut f.model, at(11)).len(), 1);
        assert!(attrib.take_discarded().is_empty());
    }

    #[test]
    fn receipts_from_one_capture_round_are_one_change_with_its_baseline() {
        let mut f = Fixture::new();
        let before = f.sample(100, 1, text("old"));
        let after = f.sample(101, 4, text("new"));
        let mut attrib = Attributor::new();
        // Only the newest receipt of a round carries endpoints; the earlier one has none.
        attrib.push(f.observed(2, FsKind::Modified, None, None));
        attrib.push(f.observed(3, FsKind::Modified, Some(before), Some(after)));
        let records = attrib.finish(&mut f.model);
        assert_eq!(records.len(), 1, "{records:#?}");
        assert_eq!(records[0].change, FsChange::Modified);
        assert_eq!(records[0].content.as_ref().unwrap().before, Some(text("old")));
        assert_eq!(records[0].content.as_ref().unwrap().after, text("new"));
        assert_eq!(attrib.take_discarded().iter().map(|(_, e)| e.seq).collect::<Vec<_>>(), [2]);
    }

    #[test]
    fn finish_keeps_a_callback_whose_presence_does_not_match_capture() {
        let mut f = Fixture::new();
        let after = f.sample(100, 3, ContentState::Absent);
        let mut attrib = Attributor::new();
        attrib.push(f.observed(2, FsKind::Created, None, Some(after)));
        assert!(attrib.classify_and_apply(&mut f.model, at(3)).is_empty());
        let records = attrib.finish(&mut f.model);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].at, at(2));
        assert_eq!(records[0].change, FsChange::Created);
        assert_eq!(
            records[0].content.as_ref().unwrap().after,
            ContentState::Unavailable(ContentUnavailable::NotCaptured)
        );
        assert_eq!(f.model.events[0].who, Model::YOU);
        assert!(attrib.finish(&mut f.model).is_empty());
    }

    #[test]
    fn scratch_cancellation_requires_a_continuous_endpoint_chain() {
        for same_generation in [true, false] {
            let mut f = Fixture::new();
            let before = f.sample(100, 1, ContentState::Absent);
            let shared = f.sample(101, 3, text(""));
            let after = f.sample(102, 5, ContentState::Absent);
            let mut attrib = Attributor::new();
            attrib.push(f.observed(2, FsKind::Created, Some(before), Some(shared)));
            let mut remove = f.observed(4, FsKind::Removed, Some(shared), Some(after));
            if !same_generation {
                remove.raw.generation += 1;
            }
            attrib.push(remove);
            let records = attrib.classify_and_apply(&mut f.model, at(10));
            if same_generation {
                assert!(records.is_empty());
                assert_eq!(attrib.take_discarded().len(), 2);
            } else {
                assert_eq!(records.len(), 2);
                assert_eq!(records[0].content.as_ref().unwrap().after, text(""));
                assert_eq!(records[1].content.as_ref().unwrap().after, ContentState::Absent);
                assert!(attrib.take_discarded().is_empty());
            }
        }
    }

    #[test]
    fn verified_remove_recreate_is_a_modification() {
        let mut f = Fixture::new();
        let before = f.sample(100, 1, text("old"));
        let shared = f.sample(101, 3, ContentState::Absent);
        let after = f.sample(102, 5, text("new"));
        let mut attrib = Attributor::new();
        attrib.push(f.observed(2, FsKind::Removed, Some(before), Some(shared)));
        attrib.push(f.observed(4, FsKind::Created, Some(shared), Some(after)));
        let records = attrib.classify_and_apply(&mut f.model, at(10));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].change, FsChange::Modified);
        assert_eq!(records[0].evidence.seq, 4);
        assert_eq!(records[0].content.as_ref().unwrap().before, Some(text("old")));
        assert_eq!(attrib.take_discarded()[0].1.seq, 2);
    }

    #[test]
    fn matching_window_requires_compatible_checkout_and_complete_time() {
        for (cwd_matches, time, end, expected) in [
            (true, TimeEvidence::Recorded, 6, true),
            (false, TimeEvidence::Recorded, 6, false),
            (true, TimeEvidence::Fallback, 6, false),
            (true, TimeEvidence::Recorded, 100, false),
        ] {
            let mut f = Fixture::new();
            let who = f.who();
            let cwd = if cwd_matches { f.checkout.0.clone() } else { f.checkout.0.with_extension("other") };
            f.model.open_window(who, "tc1", "eval".into(), at(2), "é".repeat(5000), time, Some(cwd));
            f.model.close_window(who, "tc1", at(end), TimeEvidence::Recorded);
            let before = f.sample(100, 1, text("before"));
            let after = f.sample(101, 5, text("after"));
            let mut attrib = Attributor::new();
            attrib.push(f.observed(4, FsKind::Modified, Some(before), Some(after)));
            let records = attrib.classify_and_apply(&mut f.model, at(10));
            assert_eq!(records[0].author.is_some(), expected);
            assert_eq!(f.model.events[0].who, if expected { who } else { Model::YOU });
            if let Some(author) = &records[0].author {
                assert_eq!(author.input.as_deref().unwrap().strip_suffix("\n… (truncated)").unwrap(), "é".repeat(2048),);
                assert_eq!(f.model.call(who, "tc1").unwrap().input, "é".repeat(5000));
            }
        }
    }

    #[test]
    fn paired_rename_applies_both_effects_from_one_record() {
        let mut f = Fixture::new();
        let mut observed = f.observed(4, FsKind::Removed, None, None);
        observed.raw.rename = Some(f.checkout.0.join("b.txt"));
        let pair = RenamePair {
            from: RenameEndpoint { checkout: f.checkout.clone(), rel: "a.txt".into(), before: None, after: None },
            to: RenameEndpoint { checkout: f.checkout.clone(), rel: "b.txt".into(), before: None, after: None },
        };
        observed.rename = Some(pair.clone());
        let mut attrib = Attributor::new();
        attrib.push(observed);
        let records = attrib.finish(&mut f.model);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].rename.as_ref(), Some(&pair));
        assert_eq!(f.model.events.len(), 2);
        assert_eq!(f.model.events[0].rel, Path::new("a.txt"));
        assert_eq!(f.model.events[1].rel, Path::new("b.txt"));
        assert!(matches!(f.model.events[0].detail, EventDetail::Fs { change: FsChange::Removed, .. }));
        assert!(matches!(f.model.events[1].detail, EventDetail::Fs { change: FsChange::Created, .. }));
        assert!(f.model.events.iter().all(|event| event.rename.as_ref() == Some(&pair)));
    }

    #[test]
    fn legacy_replay_retains_diff_and_missing_author_and_notices_malformed_row() {
        let mut f = Fixture::new();
        let state = f.checkout.0.join("state");
        fs::create_dir_all(&state).unwrap();
        let author = f.checkout.0.join("unavailable.jsonl");
        let row = json!({
            "t": at(4), "path": "a.txt", "change": "modified", "diff": "-old\n+new",
            "who": {"file": &author, "toolCallId": "tc1"}
        });
        fs::write(state.join(format!("{}.jsonl", state_file_stem(&f.checkout.0))), format!("bad line\n{row}\n"))
            .unwrap();
        let notice = replay(&mut f.model, &state).unwrap();
        fs::remove_dir_all(&f.checkout.0).unwrap();
        assert!(notice.contains("malformed legacy watch event"));
        assert_eq!(f.model.events.len(), 1);
        let event = &f.model.events[0];
        assert_eq!(event.who, Model::YOU);
        assert_eq!(event.unavailable_author.as_ref(), Some(&author));
        assert_eq!(event.context, EventContext::Unknown);
        assert!(matches!(&event.detail, EventDetail::Fs { diff: Some(diff), .. } if diff == "-old\n+new"));
    }
}
