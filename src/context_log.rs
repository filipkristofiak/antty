//! Append-only checkout evidence. Each observer owns a distinct stream; only complete
//! observation batches extend coverage. Watch dispositions refer to the original raw ID.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};

use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use crate::attrib::state_file_stem;
use crate::context::{
    AttributionEvidence, CheckoutContext, CheckoutId, CheckoutTransition, ContentFacts, ContentState,
    ContentUnavailable, ContextId, CoverageGap, EventContext, HeadState, ObservationBatch, ObservationEvidence,
    ObservedFs, PathPresence, PathSample, RenameEndpoint, RenamePair, SampleId, TransitionReason,
};
use crate::model::{FsChange, Ts};
use crate::snapshot::MAX_SNAPSHOT_BYTES;
use crate::watch::{FsKind, RawFs};

const FORMAT: u32 = 1;
const REPLAY_CACHE_FORMAT: u32 = 1;
const INPUT_MAX: usize = 4096;
const DAMAGED: &str = "incomplete or damaged checkout journal";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchAuthor {
    pub file: PathBuf,
    pub call_id: String,
    pub tool: String,
    pub input: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchRecord {
    pub checkout: CheckoutId,
    pub rel: PathBuf,
    pub at: Ts,
    pub change: FsChange,
    pub context: EventContext,
    pub content: Option<ContentFacts>,
    pub evidence: ObservationEvidence,
    pub rename: Option<RenamePair>,
    pub author: Option<WatchAuthor>,
    pub diff: Option<String>,
}

#[derive(Default)]
pub struct Replay {
    pub batches: Vec<ObservationBatch>,
    pub records: Vec<WatchRecord>,
    pub notices: Vec<String>,
}

// Never deserialize the human-readable path as identity, even if it looks valid.
struct WirePath<'a>(Cow<'a, Path>);

impl<'a> WirePath<'a> {
    fn borrowed(path: &'a Path) -> Self {
        Self(Cow::Borrowed(path))
    }

    fn absolute(self) -> Result<PathBuf, &'static str> {
        self.checked(true)
    }

    fn relative(self) -> Result<PathBuf, &'static str> {
        self.checked(false)
    }

    fn checked(self, absolute: bool) -> Result<PathBuf, &'static str> {
        if !safe_path(&self.0, absolute) {
            return Err(if absolute { "invalid absolute path" } else { "invalid relative path" });
        }
        Ok(self.0.into_owned())
    }
}

fn safe_path(path: &Path, absolute: bool) -> bool {
    path.is_absolute() == absolute
        && !path.as_os_str().as_encoded_bytes().contains(&0)
        && !path.components().any(|part| matches!(part, Component::ParentDir | Component::CurDir))
}

fn escaped(path: &Path) -> String {
    let mut text = String::new();
    for chunk in path.as_os_str().as_encoded_bytes().utf8_chunks() {
        for ch in chunk.valid().chars() {
            match ch {
                '\\' => text.push_str("\\\\"),
                ch if ch.is_control() => text.extend(ch.escape_default()),
                ch => text.push(ch),
            }
        }
        for &byte in chunk.invalid() {
            use std::fmt::Write as _;
            let _ = write!(text, "\\x{byte:02x}");
        }
    }
    text
}

impl Serialize for WirePath<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[cfg(unix)]
        {
            let mut state = serializer.serialize_struct("Path", 2)?;
            state.serialize_field("path_bytes", self.0.as_os_str().as_bytes())?;
            state.serialize_field("path", &escaped(&self.0))?;
            state.end()
        }
        #[cfg(not(unix))]
        Err(serde::ser::Error::custom("Unix path identity unavailable on this platform"))
    }
}

impl<'de> Deserialize<'de> for WirePath<'_> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[cfg(unix)]
        {
            #[derive(Deserialize)]
            struct Bytes {
                path_bytes: Vec<u8>,
            }
            let Bytes { path_bytes } = Bytes::deserialize(deserializer)?;
            Ok(Self(Cow::Owned(PathBuf::from(std::ffi::OsString::from_vec(path_bytes)))))
        }
        #[cfg(not(unix))]
        Err(serde::de::Error::custom("Unix path identity unavailable on this platform"))
    }
}

#[derive(Serialize, Deserialize)]
struct Endpoint<'a> {
    checkout: WirePath<'a>,
    #[serde(flatten)]
    rel: WirePath<'a>,
    before: Option<SampleId>,
    after: Option<SampleId>,
}

impl<'a> From<&'a RenameEndpoint> for Endpoint<'a> {
    fn from(endpoint: &'a RenameEndpoint) -> Self {
        Self {
            checkout: WirePath::borrowed(&endpoint.checkout.0),
            rel: WirePath::borrowed(&endpoint.rel),
            before: endpoint.before,
            after: endpoint.after,
        }
    }
}

impl TryFrom<Endpoint<'_>> for RenameEndpoint {
    type Error = &'static str;

    fn try_from(endpoint: Endpoint<'_>) -> Result<Self, Self::Error> {
        Ok(Self {
            checkout: CheckoutId(endpoint.checkout.absolute()?),
            rel: endpoint.rel.relative()?,
            before: endpoint.before,
            after: endpoint.after,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Rename<'a> {
    from: Endpoint<'a>,
    to: Endpoint<'a>,
}

impl<'a> From<&'a RenamePair> for Rename<'a> {
    fn from(pair: &'a RenamePair) -> Self {
        Self { from: (&pair.from).into(), to: (&pair.to).into() }
    }
}

impl TryFrom<Rename<'_>> for RenamePair {
    type Error = &'static str;

    fn try_from(pair: Rename<'_>) -> Result<Self, Self::Error> {
        Ok(Self { from: pair.from.try_into()?, to: pair.to.try_into()? })
    }
}

#[derive(Serialize, Deserialize)]
struct Author<'a> {
    file: WirePath<'a>,
    call_id: Cow<'a, str>,
    tool: Cow<'a, str>,
    input: Option<Cow<'a, str>>,
}

fn cap_input(input: &str) -> Cow<'_, str> {
    if input.len() <= INPUT_MAX {
        return Cow::Borrowed(input);
    }
    let suffix = "\n… (truncated)";
    let mut end = INPUT_MAX - suffix.len();
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    Cow::Owned(format!("{}{suffix}", &input[..end]))
}

fn bounded_content(content: &ContentState) -> Cow<'_, ContentState> {
    match content {
        ContentState::Text(text) if text.len() as u64 > MAX_SNAPSHOT_BYTES => {
            Cow::Owned(ContentState::Unavailable(ContentUnavailable::TooLarge))
        }
        _ => Cow::Borrowed(content),
    }
}

fn bounded_facts(facts: &ContentFacts) -> Cow<'_, ContentFacts> {
    let before = facts.before.as_ref().map(bounded_content);
    let after = bounded_content(&facts.after);
    if matches!(&before, Some(Cow::Owned(_))) || matches!(&after, Cow::Owned(_)) {
        Cow::Owned(ContentFacts { before: before.map(Cow::into_owned), after: after.into_owned() })
    } else {
        Cow::Borrowed(facts)
    }
}

#[derive(Serialize, Deserialize)]
struct Raw<'a> {
    #[serde(flatten)]
    rel: WirePath<'a>,
    raw_kind: FsKind,
    generation: u64,
    // Preserve the original notification as well as the independently checked pair.
    raw_destination: Option<WirePath<'a>>,
    context: EventContext,
    before: Option<SampleId>,
    after: Option<SampleId>,
    evidence: Cow<'a, ObservationEvidence>,
    rename: Option<Rename<'a>>,
}

// Built and serialized one record at a time; boxing fields would only add allocations.
#[allow(clippy::large_enum_variant)]
#[derive(Serialize, Deserialize)]
#[serde(tag = "disposition", rename_all = "snake_case")]
enum Watch<'a> {
    Classified {
        #[serde(flatten)]
        rel: WirePath<'a>,
        change: FsChange,
        context: EventContext,
        content: Option<Cow<'a, ContentFacts>>,
        rename: Option<Rename<'a>>,
        author: Option<Author<'a>>,
        diff: Option<Cow<'a, str>>,
    },
    Discarded,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Record<'a> {
    Run {
        format: u32,
        checkout: WirePath<'a>,
        observer: Uuid,
    },
    Context {
        id: ContextId,
        head: Cow<'a, HeadState>,
        first_observed: Ts,
        last_observed: Ts,
    },
    Gap {
        start: Ts,
        end: Option<Ts>,
        reason: Cow<'a, str>,
    },
    Transition {
        from: Option<ContextId>,
        to: Option<ContextId>,
        earliest: Ts,
        latest: Ts,
        reason: TransitionReason,
    },
    Sample {
        id: SampleId,
        #[serde(flatten)]
        rel: WirePath<'a>,
        context: EventContext,
        presence: PathPresence,
        content: Cow<'a, ContentState>,
    },
    Observation {
        #[serde(skip_serializing_if = "Option::is_none")]
        raw: Option<Raw<'a>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        boundary: Option<Boundary>,
    },
    WatchEvent {
        evidence: Cow<'a, ObservationEvidence>,
        watch: Watch<'a>,
    },
    End,
}

// Complete rows without the final boundary retain activity but do not extend coverage.
#[derive(Serialize, Deserialize)]
struct Boundary {
    generation: u64,
    watermark: Option<Ts>,
}

#[derive(Serialize, Deserialize)]
struct Line<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    seq: Option<u64>,
    at: Ts,
    #[serde(flatten)]
    record: Record<'a>,
}

pub struct Journal {
    out: BufWriter<File>,
    path: PathBuf,
    checkout: CheckoutId,
    observer: Uuid,
    seq: u64,
    last_at: Ts,
    ended: bool,
}

impl Journal {
    pub fn open(state_dir: &Path, checkout: &CheckoutId, observer: Uuid, at: Ts) -> Result<Self, String> {
        if !cfg!(unix) || !safe_path(&checkout.0, true) || observer.is_nil() {
            return Err("checkout evidence not persisted: unsupported checkout or observer identity".into());
        }
        let dir = state_dir.join("contexts").join(state_file_stem(&checkout.0));
        fs::create_dir_all(&dir).map_err(|error| persist_error(&dir, error))?;
        let path = dir.join(format!("{observer}.jsonl"));
        let file =
            OpenOptions::new().write(true).create_new(true).open(&path).map_err(|error| persist_error(&path, error))?;
        let mut journal = Self {
            out: BufWriter::new(file),
            path,
            checkout: checkout.clone(),
            observer,
            seq: 0,
            last_at: at,
            ended: false,
        };
        journal.write(Line {
            seq: None,
            at,
            record: Record::Run { format: FORMAT, checkout: WirePath::borrowed(&checkout.0), observer },
        })?;
        journal.flush()?;
        Ok(journal)
    }

    pub fn batch(&mut self, batch: &ObservationBatch) -> Result<(), String> {
        if batch.checkout != self.checkout
            || batch.contexts.iter().any(|c| c.checkout != self.checkout || c.id.observer != self.observer)
            || batch.gaps.iter().any(|g| g.checkout != self.checkout)
            || batch.transitions.iter().any(|t| t.checkout != self.checkout)
            || batch
                .samples
                .iter()
                .any(|s| s.checkout != self.checkout || s.id.observer != self.observer || !safe_path(&s.rel, false))
        {
            return Err(persist_error(&self.path, "batch contains mismatched checkout, provenance or path"));
        }
        for observation in &batch.observed {
            let rel = observation.raw.path.strip_prefix(&self.checkout.0).ok();
            if !rel.is_some_and(|rel| {
                safe_path(rel, false) && valid_pair(observation.rename.as_ref(), &self.checkout, rel)
            }) || observation.raw.rename.as_ref().is_some_and(|path| !safe_path(path, true))
                || observation.raw.at != observation.evidence.received_at
                || !self.valid_evidence(&observation.evidence)
            {
                return Err(persist_error(&self.path, "raw observation has invalid path or provenance"));
            }
        }
        for context in &batch.contexts {
            self.append(
                context.last_observed,
                Record::Context {
                    id: context.id,
                    head: Cow::Borrowed(&context.head),
                    first_observed: context.first_observed,
                    last_observed: context.last_observed,
                },
            )?;
        }
        for gap in &batch.gaps {
            self.append(
                gap.end.unwrap_or(gap.start),
                Record::Gap { start: gap.start, end: gap.end, reason: Cow::Borrowed(&gap.reason) },
            )?;
        }
        for transition in &batch.transitions {
            self.append(
                transition.latest,
                Record::Transition {
                    from: transition.from,
                    to: transition.to,
                    earliest: transition.earliest,
                    latest: transition.latest,
                    reason: transition.reason,
                },
            )?;
        }
        for sample in &batch.samples {
            self.append(
                sample.at,
                Record::Sample {
                    id: sample.id,
                    rel: WirePath::borrowed(&sample.rel),
                    context: sample.context,
                    presence: sample.presence,
                    content: bounded_content(&sample.content),
                },
            )?;
        }
        for observation in &batch.observed {
            let rel = observation.raw.path.strip_prefix(&batch.checkout.0).expect("validated observation path");
            self.append(
                observation.raw.at,
                Record::Observation {
                    raw: Some(Raw {
                        rel: WirePath::borrowed(rel),
                        raw_kind: observation.raw.kind,
                        generation: observation.raw.generation,
                        raw_destination: observation.raw.rename.as_deref().map(WirePath::borrowed),
                        context: observation.context,
                        before: observation.before,
                        after: observation.after,
                        evidence: Cow::Borrowed(&observation.evidence),
                        rename: observation.rename.as_ref().map(Rename::from),
                    }),
                    boundary: None,
                },
            )?;
        }
        let at = self.last_at.max(batch.watermark.unwrap_or(self.last_at));
        self.append(
            at,
            Record::Observation {
                raw: None,
                boundary: Some(Boundary { generation: batch.generation, watermark: batch.watermark }),
            },
        )?;
        self.flush()
    }

    pub fn watch(&mut self, watch: &WatchRecord) -> Result<(), String> {
        if self.checkout != watch.checkout
            || !self.valid_evidence(&watch.evidence)
            || !safe_path(&watch.rel, false)
            || !valid_pair(watch.rename.as_ref(), &watch.checkout, &watch.rel)
            || watch.author.as_ref().is_some_and(|author| !safe_path(&author.file, true))
        {
            return Err(persist_error(&self.path, "watch event has invalid path or provenance"));
        }
        self.append(
            watch.at,
            Record::WatchEvent {
                evidence: Cow::Borrowed(&watch.evidence),
                watch: Watch::Classified {
                    rel: WirePath::borrowed(&watch.rel),
                    change: watch.change,
                    context: watch.context,
                    content: watch.content.as_ref().map(bounded_facts),
                    rename: watch.rename.as_ref().map(Rename::from),
                    author: watch.author.as_ref().map(|author| Author {
                        file: WirePath::borrowed(&author.file),
                        call_id: Cow::Borrowed(&author.call_id),
                        tool: Cow::Borrowed(&author.tool),
                        input: author.input.as_deref().map(cap_input),
                    }),
                    diff: watch.diff.as_deref().map(Cow::Borrowed),
                },
            },
        )?;
        self.flush()
    }

    /// Persist that a checked notification was intentionally consumed (e.g. a verified echo).
    pub fn discard(&mut self, evidence: ObservationEvidence) -> Result<(), String> {
        if !self.valid_evidence(&evidence) {
            return Err(persist_error(&self.path, "watch disposition has invalid provenance"));
        }
        self.append(
            evidence.received_at,
            Record::WatchEvent { evidence: Cow::Borrowed(&evidence), watch: Watch::Discarded },
        )?;
        self.flush()
    }

    pub fn end(&mut self, at: Ts) -> Result<(), String> {
        if !self.ended {
            self.append(at, Record::End)?;
            self.flush()?;
            self.ended = true;
        }
        Ok(())
    }

    fn valid_evidence(&self, evidence: &ObservationEvidence) -> bool {
        evidence.observer == self.observer
    }

    fn append(&mut self, at: Ts, record: Record<'_>) -> Result<(), String> {
        if self.ended {
            return Err(persist_error(&self.path, "journal already ended"));
        }
        let seq = self.seq.checked_add(1).ok_or_else(|| persist_error(&self.path, "sequence exhausted"))?;
        self.write(Line { seq: Some(seq), at, record })?;
        self.seq = seq;
        self.last_at = self.last_at.max(at);
        Ok(())
    }

    fn write(&mut self, line: Line<'_>) -> Result<(), String> {
        serde_json::to_writer(&mut self.out, &line).map_err(|error| persist_error(&self.path, error))?;
        self.out.write_all(b"\n").map_err(|error| persist_error(&self.path, error))
    }

    fn flush(&mut self) -> Result<(), String> {
        self.out.flush().map_err(|error| persist_error(&self.path, error))
    }
}

fn persist_error(path: &Path, error: impl std::fmt::Display) -> String {
    format!("checkout evidence not persisted: {error} ({})", file_label(path))
}

/// The journal's own name (`<observer>.jsonl`), short enough to leave a notice's reason readable.
fn file_label(path: &Path) -> String {
    escaped(path.file_name().map_or(path, Path::new))
}

fn valid_pair(pair: Option<&RenamePair>, checkout: &CheckoutId, rel: &Path) -> bool {
    pair.is_none_or(|pair| {
        pair.from.checkout == *checkout
            && pair.from.rel == rel
            && safe_path(&pair.to.checkout.0, true)
            && safe_path(&pair.to.rel, false)
    })
}

#[derive(Serialize, Deserialize)]
struct RunOutcome {
    batch: ObservationBatch,
    records: Vec<(WatchRecord, bool)>,
    discards: Vec<(CheckoutId, ObservationEvidence)>,
    issue: Option<String>,
    first_damage: Option<Ts>,
}

#[derive(Serialize)]
struct ReplayCacheRef<'a> {
    format: u32,
    version: &'a str,
    runs: Vec<CachedRunRef<'a>>,
}

#[derive(Serialize)]
struct CachedRunRef<'a> {
    name: &'a str,
    len: u64,
    modified: SystemTime,
    outcome: &'a RunOutcome,
}

#[derive(Deserialize)]
struct ReplayCache {
    format: u32,
    version: String,
    runs: Vec<CachedRun>,
}

#[derive(Deserialize)]
struct CachedRun {
    name: String,
    len: u64,
    modified: SystemTime,
    outcome: RunOutcome,
}

fn read_replay_cache(path: &Path) -> HashMap<String, CachedRun> {
    let Some(cache) = fs::read(path).ok().and_then(|bytes| rmp_serde::from_slice::<ReplayCache>(&bytes).ok()) else {
        return HashMap::new();
    };
    if cache.format != REPLAY_CACHE_FORMAT || cache.version != env!("CARGO_PKG_VERSION") {
        return HashMap::new();
    }
    cache.runs.into_iter().map(|mut run| (std::mem::take(&mut run.name), run)).collect()
}

/// Load the selected checkout journals. The legacy per-root files are migrated by `attrib::replay`.
/// Batches contain historical facts only; watcher activity is returned once through `records`.
pub fn load(state_dir: &Path, roots: &[PathBuf]) -> Replay {
    let mut replay = Replay::default();
    let stems: BTreeSet<_> = roots.iter().map(|root| state_file_stem(root)).collect();
    let roots: HashSet<&Path> = roots.iter().map(PathBuf::as_path).collect();
    let mut records = Vec::new();
    let mut discards = Vec::new();
    let mut synthetic = 0;
    for stem in stems {
        let dir = state_dir.join("contexts").join(&stem);
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                notice(&mut replay, &dir, error);
                continue;
            }
        };
        let mut files = Vec::new();
        for entry in entries {
            match entry {
                Ok(entry) if entry.path().extension().is_some_and(|ext| ext == "jsonl") => files.push(entry.path()),
                Ok(_) => {}
                Err(error) => notice(&mut replay, &dir, error),
            }
        }
        files.sort_unstable();
        let cache_path = state_dir.join("index").join(format!("journal-{stem}.bin"));
        let mut cache = read_replay_cache(&cache_path);
        let mut changed = false;
        let mut outcomes = Vec::with_capacity(files.len());
        for path in &files {
            let stamp = path.file_name().and_then(|name| name.to_str()).and_then(|name| {
                let meta = fs::metadata(path).ok()?;
                Some((name, meta.len(), meta.modified().ok()?))
            });
            let hit = stamp.and_then(|(name, len, modified)| {
                cache
                    .get(name)
                    .is_some_and(|run| {
                        run.len == len
                            && run.modified == modified
                            && roots.contains(run.outcome.batch.checkout.0.as_path())
                    })
                    .then_some(name)
            });
            let (run, stamp) = if let Some(name) = hit {
                (cache.remove(name).unwrap().outcome, stamp)
            } else {
                let before = synthetic;
                let run = match read_run(path, &stem, &roots, &mut synthetic) {
                    Ok(run) => run,
                    Err(error) => {
                        notice(&mut replay, path, error);
                        continue;
                    }
                };
                // Salvaged IDs depend on the order of all runs, so only replay them from JSONL.
                let stamp = stamp.filter(|_| synthetic == before);
                changed |= stamp.is_some();
                (run, stamp)
            };
            if let Some(issue) = &run.issue {
                let checkout = file_label(&run.batch.checkout.0);
                let until = run.first_damage.map_or_else(String::new, |at| {
                    format!("; reliable until {}", at.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S"))
                });
                replay.notices.push(format!("checkout evidence for {checkout}: {issue}{until} ({})", file_label(path)));
            }
            outcomes.push((run, stamp));
        }
        if changed || !cache.is_empty() {
            let runs = outcomes
                .iter()
                .filter_map(|(outcome, stamp)| {
                    let (name, len, modified) = (*stamp)?;
                    Some(CachedRunRef { name, len, modified, outcome })
                })
                .collect();
            let snapshot = ReplayCacheRef { format: REPLAY_CACHE_FORMAT, version: env!("CARGO_PKG_VERSION"), runs };
            // The cache is disposable: encode or write errors leave JSONL to be read next start.
            if let Ok(bytes) = rmp_serde::to_vec(&snapshot) {
                let _ = crate::index::write(&cache_path, &bytes);
            }
        }
        for (run, _) in outcomes {
            records.extend(run.records);
            discards.extend(run.discards);
            replay.batches.push(run.batch);
        }
    }
    let inconsistent = inconsistent_ids(&mut replay.batches);
    if inconsistent {
        replay.notices.push("checkout evidence: conflicting context or sample IDs in recorded streams".into());
    }
    close_replay_gaps(&mut replay.batches);
    merge_records(&mut replay, records, discards);
    replay
}

fn notice(replay: &mut Replay, path: &Path, error: impl std::fmt::Display) {
    replay.notices.push(format!("checkout evidence: {error} ({})", file_label(path)));
}

type WatchKey = (CheckoutId, SampleId);

fn evidence_id(evidence: &ObservationEvidence) -> SampleId {
    SampleId { observer: evidence.observer, seq: evidence.seq }
}

struct RunReader {
    observer: Uuid,
    authoritative: bool,
    ended: bool,
    seq: u64,
    covered_at: Ts,
    damaged_since: Option<Ts>,
    first_damage: Option<Ts>,
    stage_bad: bool,
    issue: Option<String>,
    batch: ObservationBatch,
    staged: ObservationBatch,
    definitions: HashMap<ContextId, usize>,
    records: Vec<(WatchRecord, bool)>,
    discards: Vec<(CheckoutId, ObservationEvidence)>,
}

impl RunReader {
    fn new(checkout: CheckoutId, observer: Uuid, at: Ts, authoritative: bool) -> Self {
        Self {
            observer,
            authoritative,
            ended: false,
            seq: 0,
            covered_at: at,
            damaged_since: None,
            first_damage: None,
            stage_bad: false,
            issue: (!authoritative).then(|| "checkout or observer header does not match its journal location".into()),
            staged: ObservationBatch::new(checkout.clone(), 0),
            batch: ObservationBatch::new(checkout, 0),
            definitions: HashMap::new(),
            records: Vec::new(),
            discards: Vec::new(),
        }
    }

    fn report(&mut self, reason: impl Into<String>) {
        if self.issue.is_none() {
            self.issue = Some(reason.into());
        }
    }

    fn damage(&mut self, reason: impl Into<String>) {
        self.report(reason);
        self.stage_bad = true;
        self.damaged_since.get_or_insert(self.covered_at);
        self.first_damage.get_or_insert(self.covered_at);
    }

    fn sequence(&mut self, seq: Option<u64>) -> bool {
        let Some(seq) = seq else {
            self.damage("missing journal record sequence");
            return false;
        };
        if seq <= self.seq {
            self.damage("duplicate or out-of-order journal sequence");
            return false;
        }
        if self.seq.checked_add(1) != Some(seq) {
            self.damage("missing journal record sequence");
        }
        self.seq = seq;
        if self.ended {
            self.damage("record follows the run end");
        }
        true
    }

    fn definition(&self, id: ContextId) -> Option<&CheckoutContext> {
        self.staged
            .contexts
            .iter()
            .rev()
            .find(|context| context.id == id)
            .or_else(|| self.definitions.get(&id).map(|&index| &self.batch.contexts[index]))
    }

    fn check_context(&mut self, context: EventContext) -> EventContext {
        if let EventContext::Observed(id) = context
            && (self.definition(id).is_none() || self.stage_bad || !self.authoritative || self.ended)
        {
            self.report("unavailable definition for a recorded context");
            EventContext::Uncertain
        } else {
            context
        }
    }

    fn apply(&mut self, at: Ts, record: Record<'_>) -> Result<(), &'static str> {
        let checkout = &self.batch.checkout;
        match record {
            Record::Context { id, head, first_observed, last_observed } => {
                if id.observer != self.observer
                    || first_observed > last_observed
                    || last_observed != at
                    || self.definition(id).is_some_and(|old| {
                        first_observed != old.first_observed || *head != old.head || last_observed < old.last_observed
                    })
                {
                    return Err("invalid or conflicting context definition");
                }
                self.staged.contexts.push(CheckoutContext {
                    id,
                    checkout: checkout.clone(),
                    head: head.into_owned(),
                    first_observed,
                    last_observed,
                });
            }
            Record::Gap { start, end, reason } => {
                if end.is_some_and(|end| end < start) || end.unwrap_or(start) != at {
                    return Err("invalid coverage gap bounds");
                }
                self.staged.gaps.push(CoverageGap {
                    checkout: checkout.clone(),
                    start,
                    end,
                    reason: reason.into_owned(),
                });
            }
            Record::Transition { from, to, earliest, latest, reason } => {
                if earliest > latest
                    || latest != at
                    || from.into_iter().chain(to).any(|id| self.definition(id).is_none())
                {
                    return Err("invalid transition bounds or context reference");
                }
                self.staged.transitions.push(CheckoutTransition {
                    checkout: checkout.clone(),
                    from,
                    to,
                    earliest,
                    latest,
                    reason,
                });
            }
            Record::Sample { id, rel, context, presence, content } => {
                if id.observer != self.observer {
                    return Err("sample belongs to another observer");
                }
                let checkout = checkout.clone();
                let context = self.check_context(context);
                let rel = rel.relative()?;
                let content = checked_state(content);
                self.staged.samples.push(PathSample { id, checkout, rel, at, context, presence, content });
            }
            Record::Observation { raw: Some(raw), boundary: None } => {
                let rel = raw.rel.relative()?;
                let rename = raw.rename.map(RenamePair::try_from).transpose()?;
                if raw.evidence.observer != self.observer
                    || raw.evidence.received_at != at
                    || !valid_pair(rename.as_ref(), checkout, &rel)
                {
                    return Err("invalid observation identity or rename source");
                }
                let raw_fs = RawFs {
                    path: checkout.0.join(rel),
                    kind: raw.raw_kind,
                    at,
                    generation: raw.generation,
                    rename: raw.raw_destination.map(WirePath::absolute).transpose()?,
                };
                let context = self.check_context(raw.context);
                self.staged.observed.push(ObservedFs {
                    raw: raw_fs,
                    context,
                    before: raw.before,
                    after: raw.after,
                    evidence: raw.evidence.into_owned(),
                    rename,
                });
            }
            Record::Observation { raw: None, boundary: Some(boundary) } => {
                if boundary.generation < self.batch.generation
                    || boundary.watermark.is_some_and(|w| w > at || self.batch.watermark.is_some_and(|prior| w < prior))
                    || self.staged.contexts.iter().any(|c| c.last_observed > at)
                    || self.staged.samples.iter().any(|s| s.at > at)
                {
                    self.damage("invalid observation boundary");
                }
                self.finish_stage(Some(boundary));
            }
            Record::WatchEvent { evidence, watch } => {
                if evidence.observer != self.observer {
                    return Err("classified event belongs to another observer");
                }
                let evidence = evidence.into_owned();
                match watch {
                    Watch::Discarded if self.authoritative && !self.stage_bad && !self.ended => {
                        self.discards.push((checkout.clone(), evidence))
                    }
                    Watch::Discarded => {}
                    Watch::Classified { rel, change, context, content, rename, author, diff } => {
                        let rel = rel.relative()?;
                        let rename = rename.map(RenamePair::try_from).transpose()?;
                        if !valid_pair(rename.as_ref(), checkout, &rel) {
                            return Err("watch event rename belongs to another source");
                        }
                        let author = author
                            .map(|author| -> Result<_, &'static str> {
                                Ok(WatchAuthor {
                                    file: author.file.absolute()?,
                                    call_id: author.call_id.into_owned(),
                                    tool: author.tool.into_owned(),
                                    input: author.input.map(|input| match cap_input(&input) {
                                        Cow::Borrowed(_) => input.into_owned(),
                                        Cow::Owned(capped) => capped,
                                    }),
                                })
                            })
                            .transpose()?;
                        let checkout = checkout.clone();
                        let checked = self.check_context(context);
                        let trusted = self.authoritative && !self.ended && !self.stage_bad && checked == context;
                        let mut record = WatchRecord {
                            checkout,
                            rel,
                            at,
                            change,
                            context: checked,
                            evidence,
                            rename,
                            author,
                            content: content.map(checked_facts),
                            diff: diff.map(Cow::into_owned),
                        };
                        if !trusted {
                            degrade(&mut record);
                        }
                        self.records.push((record, trusted));
                    }
                }
            }
            Record::End if !self.ended => self.ended = true,
            Record::End | Record::Run { .. } => return Err("unexpected run header or end record"),
            Record::Observation { .. } => return Err("invalid observation payload"),
        }
        Ok(())
    }

    fn finish_stage(&mut self, boundary: Option<Boundary>) {
        let mut stage = std::mem::replace(&mut self.staged, ObservationBatch::new(self.batch.checkout.clone(), 0));
        if let Some(boundary) = boundary.filter(|_| !self.stage_bad && self.authoritative && !self.ended) {
            self.batch.generation = boundary.generation;
            if let Some(watermark) = boundary.watermark {
                self.batch.watermark = Some(watermark);
                self.covered_at = watermark;
                if self.damaged_since.is_some_and(|start| watermark > start) {
                    self.add_damage_gap(Some(watermark));
                }
            }
            for context in stage.contexts {
                if let Some(&index) = self.definitions.get(&context.id) {
                    self.batch.contexts[index] = context;
                } else {
                    self.definitions.insert(context.id, self.batch.contexts.len());
                    self.batch.contexts.push(context);
                }
            }
            for gap in stage.gaps {
                if let Some(open) = self
                    .batch
                    .gaps
                    .iter_mut()
                    .rev()
                    .find(|old| old.start == gap.start && old.end.is_none() && old.reason == gap.reason)
                {
                    open.end = gap.end;
                } else {
                    self.batch.gaps.push(gap);
                }
            }
            self.batch.transitions.append(&mut stage.transitions);
        } else {
            for sample in &mut stage.samples {
                sample.context = EventContext::Uncertain;
            }
            for observation in &mut stage.observed {
                observation.context = EventContext::Uncertain;
            }
        }
        if self.authoritative {
            self.batch.samples.append(&mut stage.samples);
        }
        self.batch.observed.append(&mut stage.observed);
        self.stage_bad = false;
    }

    fn add_damage_gap(&mut self, end: Option<Ts>) {
        if let Some(start) = self.damaged_since.take()
            && self.authoritative
        {
            self.batch.gaps.push(CoverageGap {
                checkout: self.batch.checkout.clone(),
                start,
                end,
                reason: DAMAGED.into(),
            });
        }
    }

    fn finish(mut self) -> RunOutcome {
        let stage = &self.staged;
        if !(stage.contexts.is_empty()
            && stage.gaps.is_empty()
            && stage.transitions.is_empty()
            && stage.samples.is_empty()
            && stage.observed.is_empty())
        {
            self.damage("checkout journal ended before an observation boundary");
            self.finish_stage(None);
        }
        self.add_damage_gap(None);
        RunOutcome {
            batch: self.batch,
            records: self.records,
            discards: self.discards,
            issue: self.issue,
            first_damage: self.first_damage,
        }
    }
}

fn read_run(path: &Path, stem: &str, roots: &HashSet<&Path>, synthetic: &mut u64) -> Result<RunOutcome, String> {
    let mut input = BufReader::new(File::open(path).map_err(|error| error.to_string())?);
    let mut bytes = Vec::new();
    input.read_until(b'\n', &mut bytes).map_err(|error| error.to_string())?;
    let header = serde_json::from_slice::<Line<'_>>(&bytes).map_err(|_| "invalid run header")?;
    let Line { seq: None, at, record: Record::Run { format, checkout, observer } } = header else {
        return Err("missing run header".into());
    };
    if format != FORMAT || !bytes.ends_with(b"\n") || observer.is_nil() {
        return Err("unsupported or incomplete run header".into());
    }
    let checkout = checkout.absolute()?;
    if !roots.contains(checkout.as_path()) {
        return Err(format!("checkout mismatch: run belongs to {}", escaped(&checkout)));
    }
    let filename_matches =
        path.file_stem().and_then(|name| name.to_str()).and_then(|name| Uuid::parse_str(name).ok()) == Some(observer);
    let authoritative = filename_matches && state_file_stem(&checkout) == stem;
    let mut run = RunReader::new(CheckoutId(checkout), observer, at, authoritative);
    loop {
        bytes.clear();
        match input.read_until(b'\n', &mut bytes) {
            Ok(0) => break,
            Ok(_) if !bytes.ends_with(b"\n") => {
                run.damage("truncated final checkout journal line");
                break;
            }
            Ok(_) => {}
            Err(error) => {
                run.damage(format!("error reading checkout journal: {error}"));
                break;
            }
        }
        match serde_json::from_slice::<Line<'_>>(&bytes) {
            Ok(line) if run.sequence(line.seq) => {
                if let Err(reason) = run.apply(line.at, line.record) {
                    run.damage(reason);
                    recover_line(&mut run, &bytes, synthetic, false);
                }
            }
            Ok(_) => {}
            Err(_) => {
                run.damage("malformed checkout journal record");
                recover_line(&mut run, &bytes, synthetic, true);
            }
        }
    }
    Ok(run.finish())
}

/// Salvage a safely located path/change from a damaged row, without recreating coverage or
/// attribution from incomplete evidence. A readable observation ID still deduplicates it.
fn recover_line(run: &mut RunReader, bytes: &[u8], synthetic: &mut u64, check_seq: bool) {
    use serde_json::{Value, from_value};
    let Ok(row) = serde_json::from_slice::<Value>(bytes) else { return };
    if check_seq && !run.sequence(row["seq"].as_u64()) {
        return;
    }
    let Ok(at) = from_value::<Ts>(row["at"].clone()) else { return };
    let (payload, evidence, change) = match row["kind"].as_str() {
        Some("watch_event") if row["watch"]["disposition"] == "classified" => {
            (&row["watch"], &row["evidence"], from_value::<FsChange>(row["watch"]["change"].clone()).ok())
        }
        Some("observation") => (
            &row["raw"],
            &row["raw"]["evidence"],
            from_value::<FsKind>(row["raw"]["raw_kind"].clone()).ok().map(change_of),
        ),
        _ => return,
    };
    let (Some(change), Ok(rel)) =
        (change, WirePath::deserialize(payload).and_then(|p| p.relative().map_err(serde::de::Error::custom)))
    else {
        return;
    };
    let evidence = from_value::<ObservationEvidence>(evidence.clone())
        .ok()
        .filter(|evidence| evidence.observer == run.observer)
        .unwrap_or_else(|| {
            *synthetic += 1;
            ObservationEvidence {
                observer: Uuid::nil(),
                seq: *synthetic,
                received_at: at,
                captured_at: None,
                attribution: AttributionEvidence::TransitionUncertain,
            }
        });
    let mut record = WatchRecord {
        checkout: run.batch.checkout.clone(),
        rel,
        at,
        change,
        context: EventContext::Uncertain,
        content: None,
        evidence,
        rename: None,
        author: None,
        diff: payload["diff"].as_str().map(str::to_owned),
    };
    degrade(&mut record);
    run.records.push((record, false));
}

fn checked_state(content: Cow<'_, ContentState>) -> ContentState {
    if let ContentState::Text(text) = content.as_ref()
        && text.len() as u64 > MAX_SNAPSHOT_BYTES
    {
        ContentState::Unavailable(ContentUnavailable::TooLarge)
    } else {
        content.into_owned()
    }
}

fn checked_facts(content: Cow<'_, ContentFacts>) -> ContentFacts {
    let mut facts = content.into_owned();
    facts.before = facts.before.map(|content| checked_state(Cow::Owned(content)));
    facts.after = checked_state(Cow::Owned(facts.after));
    facts
}

fn degrade(record: &mut WatchRecord) {
    record.context = EventContext::Uncertain;
    record.author = None;
    record.evidence.attribution = AttributionEvidence::TransitionUncertain;
    if let Some(content) = &mut record.content {
        content.before = None;
    }
}

fn close_replay_gaps(batches: &mut [ObservationBatch]) {
    let mut starts: HashMap<CheckoutId, Vec<Ts>> = HashMap::new();
    for batch in batches.iter() {
        if let Some(start) = batch.contexts.iter().map(|context| context.first_observed).min() {
            starts.entry(batch.checkout.clone()).or_default().push(start);
        }
    }
    for dates in starts.values_mut() {
        dates.sort_unstable();
    }
    for batch in batches {
        for gap in &mut batch.gaps {
            if gap.end.is_none()
                && let Some(dates) = starts.get(&batch.checkout)
            {
                gap.end = dates.get(dates.partition_point(|at| *at <= gap.start)).copied();
            }
        }
    }
}

fn inconsistent_ids(batches: &mut [ObservationBatch]) -> bool {
    let mut contexts = HashMap::new();
    let mut samples = HashMap::new();
    let mut bad_contexts = HashSet::new();
    let mut bad_samples = HashSet::new();
    for batch in batches.iter() {
        for context in &batch.contexts {
            if contexts.insert(context.id, context).is_some_and(|prior| prior != context) {
                bad_contexts.insert(context.id);
            }
        }
        for sample in &batch.samples {
            if samples.insert(sample.id, sample).is_some_and(|prior| prior != sample) {
                bad_samples.insert(sample.id);
            }
        }
    }
    if bad_contexts.is_empty() && bad_samples.is_empty() {
        return false;
    }
    for batch in batches {
        batch.contexts.retain(|context| {
            if bad_contexts.contains(&context.id) {
                batch.gaps.push(CoverageGap {
                    checkout: context.checkout.clone(),
                    start: context.first_observed,
                    end: Some(context.last_observed),
                    reason: DAMAGED.into(),
                });
                false
            } else {
                true
            }
        });
        batch.samples.retain_mut(|sample| {
            if matches!(sample.context, EventContext::Observed(id) if bad_contexts.contains(&id)) {
                sample.context = EventContext::Uncertain;
            }
            !bad_samples.contains(&sample.id)
        });
    }
    true
}

fn merge_records(
    replay: &mut Replay,
    classified: Vec<(WatchRecord, bool)>,
    discards: Vec<(CheckoutId, ObservationEvidence)>,
) {
    let mut raw = Vec::new();
    for batch in &mut replay.batches {
        raw.extend(batch.observed.drain(..).map(|event| (batch.checkout.clone(), event)));
    }
    let samples: HashMap<_, _> = replay.batches.iter().flat_map(|b| b.samples.iter().map(|s| (s.id, s))).collect();
    let contexts: HashMap<_, _> = replay.batches.iter().flat_map(|b| b.contexts.iter().map(|c| (c.id, c))).collect();
    let discarded: HashMap<_, _> =
        discards.into_iter().map(|(checkout, e)| ((checkout, evidence_id(&e)), e.received_at)).collect();
    let mut by_id: HashMap<WatchKey, (WatchRecord, bool)> = HashMap::new();
    let mut conflict = false;
    for (checkout, event) in raw {
        let key = (checkout.clone(), evidence_id(&event.evidence));
        let record = raw_record(checkout, event, &samples);
        if let Some((prior, _)) = by_id.get_mut(&key) {
            if *prior != record {
                degrade(prior);
                conflict = true;
            }
        } else {
            by_id.insert(key, (record, false));
        }
    }
    for (record, trusted) in classified {
        let key = (record.checkout.clone(), evidence_id(&record.evidence));
        match by_id.entry(key) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((record, trusted));
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let (prior, prior_trusted) = entry.get_mut();
                if prior.rel != record.rel
                    || prior.evidence.received_at != record.evidence.received_at
                    || (*prior_trusted && trusted && *prior != record)
                {
                    degrade(prior);
                    conflict = true;
                } else if !*prior_trusted && trusted {
                    *prior = record;
                    *prior_trusted = true;
                }
            }
        }
    }
    for (key, (mut record, trusted)) in by_id {
        if discarded.get(&key).is_some_and(|at| *at == record.evidence.received_at) {
            if !trusted {
                continue;
            }
            conflict = true;
            degrade(&mut record);
        }
        if matches!(record.context, EventContext::Observed(id)
            if contexts.get(&id).is_none_or(|context| context.checkout != record.checkout))
        {
            conflict = true;
            degrade(&mut record);
        }
        if let Some(pair) = &mut record.rename {
            for endpoint in [&mut pair.from, &mut pair.to] {
                for id in [&mut endpoint.before, &mut endpoint.after] {
                    if id.is_some_and(|id| {
                        samples
                            .get(&id)
                            .is_none_or(|sample| sample.checkout != endpoint.checkout || sample.rel != endpoint.rel)
                    }) {
                        conflict |= replay.batches.iter().any(|batch| batch.checkout == endpoint.checkout);
                        *id = None;
                    }
                }
            }
        }
        replay.records.push(record);
    }
    replay.records.sort_unstable_by(|a, b| {
        (a.at, evidence_id(&a.evidence), &a.checkout, &a.rel).cmp(&(
            b.at,
            evidence_id(&b.evidence),
            &b.checkout,
            &b.rel,
        ))
    });
    if conflict {
        replay.notices.push("checkout evidence: conflicting watcher records or missing evidence references".into());
    }
}

fn change_of(kind: FsKind) -> FsChange {
    match kind {
        FsKind::Created => FsChange::Created,
        FsKind::Modified => FsChange::Modified,
        FsKind::Removed => FsChange::Removed,
    }
}

fn raw_record(checkout: CheckoutId, event: ObservedFs, samples: &HashMap<SampleId, &PathSample>) -> WatchRecord {
    let at = event.raw.at;
    let rel = event.raw.path.strip_prefix(&checkout.0).expect("decoded checkout path");
    let sample = |id: Option<SampleId>| {
        id.and_then(|id| samples.get(&id).copied()).filter(|s| s.checkout == checkout && s.rel == rel)
    };
    let change = change_of(event.raw.kind);
    let mut evidence = event.evidence;
    evidence.attribution = if event.context == EventContext::Uncertain {
        AttributionEvidence::TransitionUncertain
    } else {
        AttributionEvidence::Unattributed
    };
    let content = sample(event.after)
        .filter(|s| {
            s.context == event.context
                && s.at >= at
                && Some(s.at) == evidence.captured_at
                && matches!(
                    (change, s.presence),
                    (_, PathPresence::Unknown)
                        | (FsChange::Removed, PathPresence::Absent)
                        | (FsChange::Created | FsChange::Modified, PathPresence::Present { .. })
                )
        })
        .map(|after| {
            let before = sample(event.before)
                .filter(|s| {
                    matches!(event.context, EventContext::Observed(_)) && s.context == event.context && s.at < at
                })
                .map(|s| s.content.clone());
            ContentFacts { before, after: after.content.clone() }
        });
    WatchRecord {
        rel: rel.to_path_buf(),
        checkout,
        at,
        change,
        context: event.context,
        content,
        evidence,
        rename: event.rename,
        author: None,
        diff: None,
    }
}
