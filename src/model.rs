use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::context::{
    CheckoutId, ContentFacts, ContentState, ContentUnavailable, ContextHistory, ContextId, EventContext,
    ObservationBatch, ObservationEvidence, RenamePair, SampleId, TimeEvidence,
};
use crate::script_runs::ScriptRun;

pub type Ts = chrono::DateTime<chrono::Utc>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ParticipantId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParticipantKind {
    You,
    Main,
    Subagent,
    Advisor,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Participant {
    pub kind: ParticipantKind,
    pub label: String,
    /// index into Model.sessions
    pub session: Option<usize>,
    /// hierarchy link (subagent/advisor -> spawning participant); not yet surfaced in the UI.
    #[allow(dead_code)]
    pub parent: Option<ParticipantId>,
    pub color_idx: usize,
    /// absolute path to the jsonl file this participant is tailed from; None for You.
    pub file: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub file: PathBuf,
    pub id: String,
    pub title: String,
    pub cwd: PathBuf,
    pub start: Ts,
    /// set by a `session_exit` entry, and cleared again if any later entry (from any
    /// participant in the session) shows the session resumed. `None` combined with a stale
    /// `last_seen` means "ended without a clean exit", not "still live".
    pub end: Option<Ts>,
    /// timestamp of the most recent entry seen from any participant in this session; used to
    /// tell a genuinely live session from one that ended without a `session_exit` record.
    pub last_seen: Ts,
    pub main: ParticipantId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TouchKind {
    Read,
    Write,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TouchSource {
    Tool(String),
    /// Watcher change attributed to a tool-call window.
    Window(String),
    /// Target parsed out of a shell command; never observed.
    Inferred,
    Watcher,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FsChange {
    Created,
    Modified,
    Removed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum EventDetail {
    None,
    Diff(String),
    Written { content: Arc<str> },
    Moved { to: crate::moves::FileTarget },
    Removed,
    Fs { change: FsChange, diff: Option<String> },
    Search { sources: Vec<(String, String)> },
}

/// Which tree section a touched target belongs to, and how `FileEvent.rel` is to be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Scope {
    /// `rel` is relative to `Model.roots[.0]` (FILES).
    Project(usize),
    /// `rel` is an absolute local path outside the project and not a session's own file (MOUNTS).
    External,
    /// `rel` is `<scheme>://<host>[/<path>]` — ssh paths from file tools or scp/rsync,
    /// or host-only ssh/docker/kubectl targets inferred from shell commands (MOUNTS).
    Remote,
    /// `rel` is absolute: inside session `.0`'s own dir, or a temp-dir file that session touched
    /// (nested under the session row).
    Session(usize),
    /// `rel` is the search query (WEB).
    WebSearch,
    /// `rel` is the fetched URL (WEB).
    WebFetch,
    /// `rel` is `<server>/<tool>` (MCP).
    Mcp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEvent {
    pub who: ParticipantId,
    pub rel: PathBuf,
    pub scope: Scope,
    pub kind: TouchKind,
    pub source: TouchSource,
    pub start: Ts,
    pub end: Ts,
    /// Correlates this event back to the originating tool call.
    pub tool_call_id: Option<String>,
    pub detail: EventDetail,
    #[serde(skip)]
    pub context: EventContext,
    pub time_evidence: TimeEvidence,
    pub content: Option<ContentFacts>,
    #[serde(skip)]
    pub observation: Option<ObservationEvidence>,
    #[serde(skip)]
    pub rename: Option<RenamePair>,
    #[serde(skip)]
    pub unavailable_author: Option<PathBuf>,
}

impl FileEvent {
    pub fn after_text(&self) -> Option<&str> {
        match &self.detail {
            EventDetail::Written { content } => Some(content),
            _ => self.content.as_ref()?.after.patch_text(),
        }
    }

    /// A watcher reads the result bytes after its notification: they are not known before the
    /// capture, even though the change itself is.
    pub fn captured_after(&self, at: Ts) -> bool {
        self.observation.as_ref().and_then(|o| o.captured_at).is_some_and(|captured| captured > at)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Span {
    pub who: ParticipantId,
    pub start: Ts,
    pub end: Ts,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Prompt {
    pub at: Ts,
    pub session: usize,
    pub time_evidence: TimeEvidence,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Call {
    /// Display label: bash, eval, an omp device name, or mcp:<server>/<tool>.
    pub tool: String,
    /// Command, code, or compact JSON arguments, shown verbatim in Detail.
    pub input: String,
}

/// Every tool call seen in a transcript, for stats. `tool` is the normalized name.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub tool: String,
    pub start: Ts,
    pub time_evidence: TimeEvidence,
    pub cwd: Option<PathBuf>,
}

/// Token counts of one response. Input excludes cache traffic; output includes billed reasoning.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.input.saturating_add(self.output).saturating_add(self.cache_read).saturating_add(self.cache_write)
    }

    pub fn is_zero(&self) -> bool {
        *self == Self::default()
    }

    /// Keep the most complete streaming count for each field.
    pub fn max(self, other: Self) -> Self {
        Self {
            input: self.input.max(other.input),
            output: self.output.max(other.output),
            cache_read: self.cache_read.max(other.cache_read),
            cache_write: self.cache_write.max(other.cache_write),
        }
    }

    pub fn add(&mut self, other: Self) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
    }
}

/// One model response's usage.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Usage {
    pub at: Ts,
    pub time_evidence: TimeEvidence,
    /// Model id as named in the transcript.
    pub model: Option<String>,
    pub tokens: Tokens,
    /// Part of `tokens.cache_write` billed at the one-hour TTL rate.
    pub cache_write_1h: u64,
    /// Dollar amount recorded by the harness for this response.
    pub reported_usd: Option<f64>,
    pub cwd: Option<PathBuf>,
}

/// Per-participant Codex token snapshot reconciliation state.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodexUsageState {
    pub model: Option<String>,
    pub cwd: Option<PathBuf>,
    /// Last cumulative snapshot seen, normalized.
    pub last_total: Option<Tokens>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolWindow {
    pub who: ParticipantId,
    pub tool_call_id: String,
    pub start: Ts,
    pub end: Option<Ts>,
    pub time_evidence: TimeEvidence,
    pub cwd: Option<PathBuf>,
}

/// A tool call seen via `tool_execution_start` or an assistant `toolCall` block,
/// awaiting its matching `toolResult`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    pub tool: String,
    pub args: serde_json::Value,
    pub start: Ts,
    pub time_evidence: TimeEvidence,
    pub cwd: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ActivityInterval {
    pub start: Ts,
    pub end: Ts,
    pub time_evidence: TimeEvidence,
}

#[derive(PartialEq, Eq)]
enum SampleOrigin {
    Transcript(ParticipantId, Option<String>),
    Observed(SampleId),
}

struct BaselineSample {
    origin: SampleOrigin,
    content: ContentState,
}

type SnapshotTimeline = BTreeMap<Ts, Vec<BaselineSample>>;

#[derive(Serialize, Deserialize)]
pub struct ProjectRoot {
    pub path: PathBuf,
    /// Non-canonical spellings seen in session headers.
    pub aliases: Vec<PathBuf>,
    pub label: String,
}

/// Find the most specific checkout containing `abs`, including known aliases.
pub fn project_rel(roots: &[ProjectRoot], abs: &Path) -> Option<(usize, PathBuf)> {
    roots
        .iter()
        .enumerate()
        .flat_map(|(i, root)| {
            std::iter::once(&root.path).chain(root.aliases.iter()).filter_map(move |prefix| {
                abs.strip_prefix(prefix).ok().map(|rel| (i, prefix.components().count(), rel.to_path_buf()))
            })
        })
        .max_by_key(|(_, len, _)| *len)
        .map(|(i, _, rel)| (i, rel))
}

#[derive(Serialize, Deserialize)]
pub struct Model {
    /// Canonical checkout paths, with the selected --project at index zero.
    pub roots: Vec<ProjectRoot>,
    #[serde(skip)]
    pub disk: crate::disk::DiskSnapshot,
    /// Footprint (`footprint::of_log`) per participant log, filled by the tailer.
    #[serde(skip)]
    pub footprints: HashMap<PathBuf, u64>,
    pub participants: Vec<Participant>,
    pub sessions: Vec<Session>,
    pub events: Vec<FileEvent>,
    pub spans: Vec<Span>,
    pub prompts: Vec<Prompt>,
    pub tool_windows: Vec<ToolWindow>,
    pub window_keys: HashSet<(usize, String)>,
    /// Tool calls keyed by participant index + call id; never cleared on reset,
    /// so retained watcher events keep their command.
    pub calls: HashMap<(usize, String), Call>,
    /// Result-backed script attempts keyed by participant and actual completion ID.
    pub script_runs: HashMap<(usize, String), ScriptRun>,
    ambiguous_script_runs: HashSet<(usize, String)>,
    /// Every tool call keyed by participant index + call id; cleared on reset.
    pub tool_calls: HashMap<(usize, String), ToolCall>,
    /// Model responses keyed by participant index + response key; cleared on reset.
    pub usage: HashMap<(usize, String), Usage>,
    pub codex_usage: HashMap<usize, CodexUsageState>,
    /// Completion IDs which carry execution cwd but are not separate counted calls.
    execution_cwds: HashMap<(usize, String), PathBuf>,
    /// empty = all sessions visible
    #[serde(skip)]
    pub session_filter: HashSet<usize>,
    /// None = every action shown.
    #[serde(skip)]
    pub action_filter: Option<crate::filter::ActionFilter>,

    /// glue: resolve a jsonl file path to its participant.
    pub file_participant: HashMap<PathBuf, ParticipantId>,
    /// glue: pending tool calls per participant, keyed by toolCallId.
    pub pending_tools: HashMap<(usize, String), Pending>,
    /// glue: raw (unmerged) activity intervals per participant, for span recomputation.
    pub raw_intervals: HashMap<usize, Vec<ActivityInterval>>,
    /// glue: participant indices whose spans need recomputing before the next render.
    pub dirty_spans: HashSet<usize>,

    /// Bumped by every change that adds, removes or re-resolves events, spans or contexts;
    /// projections and derived event indices are only valid for the revision they came from.
    #[serde(skip)]
    pub revision: u64,
    #[serde(skip)]
    pub context_history: ContextHistory,
    /// Display estimates indexed by checkout root; never persisted as evidence.
    #[serde(skip)]
    pub reflogs: Vec<crate::reflog::Reflog>,
    #[serde(skip)]
    project_snapshots: HashMap<ContextId, HashMap<PathBuf, SnapshotTimeline>>,
    #[serde(skip)]
    other_snapshots: HashMap<PathBuf, SnapshotTimeline>,
    /// Per execution/target checkout, indexed by operation end for watermark updates.
    #[serde(skip)]
    transcript_times: Vec<BTreeMap<Ts, Vec<usize>>>,
    /// Session roots for formats with session-specific directories; other layouts are
    /// excluded because `session_dir_split` cannot associate their paths with a session.
    pub session_roots: Vec<PathBuf>,
    /// Each harness's session directory, to name the harness a participant's log came from.
    #[serde(skip)]
    pub harness_roots: Vec<(crate::sessions::Harness, PathBuf)>,
    /// Latest entry in a participant's activity sequence; anchors the next interval.
    pub last_entry_ts: HashMap<usize, (Ts, TimeEvidence)>,
}

impl Model {
    pub const YOU: ParticipantId = ParticipantId(0);

    pub fn new(roots: Vec<PathBuf>) -> Self {
        assert!(!roots.is_empty(), "a project root is required");
        let project_roots: Vec<_> = roots
            .iter()
            .map(|path| {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned());
                let collides = name.as_ref().is_some_and(|name| {
                    roots.iter().filter(|other| other.file_name().is_some_and(|n| n.to_string_lossy() == *name)).count()
                        > 1
                });
                ProjectRoot {
                    path: path.clone(),
                    aliases: Vec::new(),
                    label: if collides { None } else { name }.unwrap_or_else(|| path.display().to_string()),
                }
            })
            .collect();
        let you = Participant {
            kind: ParticipantKind::You,
            label: "you".to_string(),
            session: None,
            parent: None,
            color_idx: 0,
            file: None,
        };
        Model {
            roots: project_roots,
            disk: crate::disk::DiskSnapshot::default(),
            footprints: HashMap::new(),
            participants: vec![you],
            sessions: Vec::new(),
            events: Vec::new(),
            spans: Vec::new(),
            prompts: Vec::new(),
            tool_windows: Vec::new(),
            window_keys: HashSet::new(),
            calls: HashMap::new(),
            script_runs: HashMap::new(),
            ambiguous_script_runs: HashSet::new(),
            tool_calls: HashMap::new(),
            usage: HashMap::new(),
            codex_usage: HashMap::new(),
            execution_cwds: HashMap::new(),
            session_filter: HashSet::new(),
            action_filter: None,
            file_participant: HashMap::new(),
            pending_tools: HashMap::new(),
            raw_intervals: HashMap::new(),
            dirty_spans: HashSet::new(),
            revision: 0,
            context_history: ContextHistory::default(),
            reflogs: Vec::new(),
            project_snapshots: HashMap::new(),
            transcript_times: Vec::new(),
            other_snapshots: HashMap::new(),
            session_roots: Vec::new(),
            harness_roots: Vec::new(),
            last_entry_ts: HashMap::new(),
        }
    }

    pub fn install_reflogs(&mut self, reflogs: Vec<crate::reflog::Reflog>) {
        self.reflogs = reflogs;
        self.revision += 1;
    }

    pub fn reflog_estimate(&self, root: usize, start: Ts, end: Ts) -> Option<(usize, &crate::reflog::Estimate)> {
        let log = self.reflogs.get(root)?;
        let i = log.covering(start, end)?;
        Some((i, log.get(i)?))
    }

    pub fn record_call(&mut self, who: ParticipantId, id: &str, tool: String, input: String) {
        self.calls.insert((who.0, id.to_owned()), Call { tool, input });
    }

    pub(crate) fn record_script_run(&mut self, who: ParticipantId, id: &str, run: ScriptRun) -> bool {
        use std::collections::hash_map::Entry;
        let key = (who.0, id.to_owned());
        if self.ambiguous_script_runs.contains(&key) {
            return false;
        }
        match self.script_runs.entry(key) {
            Entry::Vacant(slot) => {
                slot.insert(run);
                self.revision += 1;
                true
            }
            Entry::Occupied(slot) if slot.get().target != run.target => {
                self.ambiguous_script_runs.insert(slot.remove_entry().0);
                self.revision += 1;
                false
            }
            Entry::Occupied(mut slot)
                if slot.get().time_evidence == TimeEvidence::Fallback
                    && run.time_evidence == TimeEvidence::Recorded =>
            {
                slot.insert(run);
                self.revision += 1;
                true
            }
            Entry::Occupied(_) => false,
        }
    }

    pub fn record_event_cwd(&mut self, who: ParticipantId, id: &str, cwd: PathBuf) {
        self.execution_cwds.insert((who.0, id.to_owned()), cwd);
    }

    pub fn record_tool_call(
        &mut self,
        who: ParticipantId,
        id: &str,
        tool: &str,
        start: Ts,
        time_evidence: TimeEvidence,
        cwd: Option<PathBuf>,
    ) {
        if tool.is_empty() {
            return;
        }
        let call = self.tool_calls.entry((who.0, id.to_owned())).or_insert_with(|| ToolCall {
            tool: tool.to_owned(),
            start,
            time_evidence,
            cwd: cwd.clone(),
        });
        // Recorded evidence replaces a fallback start; the first recorded start stays authoritative.
        if time_evidence == TimeEvidence::Recorded && call.time_evidence == TimeEvidence::Fallback {
            call.start = start;
            call.time_evidence = time_evidence;
        }
        if cwd.is_some() {
            call.cwd = cwd;
        }
    }

    pub fn record_usage(&mut self, who: ParticipantId, key: String, usage: Usage) {
        if usage.tokens.is_zero() && usage.reported_usd.is_none_or(|cost| cost == 0.0) {
            return;
        }
        use std::collections::hash_map::Entry;
        match self.usage.entry((who.0, key)) {
            Entry::Vacant(entry) => {
                entry.insert(usage);
            }
            Entry::Occupied(mut entry) => {
                let old = entry.get_mut();
                old.tokens = old.tokens.max(usage.tokens);
                old.cache_write_1h = old.cache_write_1h.max(usage.cache_write_1h);
                if let Some(cost) = usage.reported_usd {
                    old.reported_usd = Some(old.reported_usd.map_or(cost, |prev| prev.max(cost)));
                }
                if old.model.is_none() {
                    old.model = usage.model;
                }
                if old.cwd.is_none() {
                    old.cwd = usage.cwd;
                }
                if old.time_evidence == TimeEvidence::Fallback && usage.time_evidence == TimeEvidence::Recorded {
                    old.at = usage.at;
                    old.time_evidence = usage.time_evidence;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn open_window(
        &mut self,
        who: ParticipantId,
        id: &str,
        tool: String,
        start: Ts,
        input: String,
        time_evidence: TimeEvidence,
        cwd: Option<PathBuf>,
    ) {
        if self.window_keys.insert((who.0, id.to_owned())) {
            self.tool_windows.push(ToolWindow {
                who,
                tool_call_id: id.to_owned(),
                start,
                end: None,
                time_evidence,
                cwd,
            });
            self.revision += 1;
        }
        self.record_call(who, id, tool, input);
    }

    pub fn close_window(&mut self, who: ParticipantId, id: &str, end: Ts, time_evidence: TimeEvidence) {
        if let Some(w) =
            self.tool_windows.iter_mut().rev().find(|w| w.who == who && w.tool_call_id == id && w.end.is_none())
        {
            w.end = Some(end);
            w.time_evidence = w.time_evidence.and(time_evidence);
            self.revision += 1;
        }
    }

    pub fn call(&self, who: ParticipantId, id: &str) -> Option<&Call> {
        self.calls.get(&(who.0, id.to_owned()))
    }

    /// The harness whose session directory holds `log`; the most specific directory wins.
    pub fn harness_of(&self, log: &Path) -> Option<crate::sessions::Harness> {
        self.harness_roots
            .iter()
            .filter(|(_, root)| !root.as_os_str().is_empty() && log.starts_with(root))
            .max_by_key(|(_, root)| root.components().count())
            .map(|(harness, _)| *harness)
    }

    /// For `abs` = `<session root>/<any project dir>/<session stem>/<rest>`, the session whose
    /// jsonl file stem is `<session stem>`, and `<rest>`. Roots are tried in order; the first
    /// match wins. Matching the stem (not the whole dir) keeps this correct for sessions
    /// `/move`d between project dirs. None if `abs` is outside every root or no known session
    /// has that stem.
    pub fn session_dir_split(&self, abs: &Path) -> Option<(usize, PathBuf)> {
        self.session_roots.iter().find_map(|root| {
            if root.as_os_str().is_empty() {
                return None;
            }
            let rest = abs.strip_prefix(root).ok()?;
            let mut comps = rest.components();
            comps.next()?; // project dir component
            let stem = comps.next()?.as_os_str();
            let idx = self.sessions.iter().position(|s| s.file.file_stem() == Some(stem))?;
            Some((idx, comps.as_path().to_path_buf()))
        })
    }

    pub fn project_rel(&self, abs: &Path) -> Option<(usize, PathBuf)> {
        project_rel(&self.roots, abs)
    }

    pub fn nested_roots(&self, i: usize) -> Vec<PathBuf> {
        self.roots
            .iter()
            .enumerate()
            .filter(|(j, root)| *j != i && root.path.starts_with(&self.roots[i].path))
            .map(|(_, root)| root.path.clone())
            .collect()
    }

    pub fn project_display(&self, root: usize, rel: &Path) -> String {
        if self.roots.len() > 1 {
            format!("{}/{}", self.roots[root].label, rel.display())
        } else {
            rel.display().to_string()
        }
    }

    /// Retain raw cwd spellings so paths in non-canonical session logs still resolve.
    pub fn note_root_alias(&mut self, cwd: &Path) {
        if self.roots.iter().any(|root| root.path == cwd || root.aliases.iter().any(|a| a == cwd)) {
            return;
        }
        if let Ok(canonical) = cwd.canonicalize()
            && let Some(root) = self.roots.iter_mut().find(|root| root.path == canonical)
        {
            root.aliases.push(cwd.to_path_buf());
            self.revision += 1;
        }
    }

    pub fn visible(&self, who: ParticipantId) -> bool {
        if who == Self::YOU {
            return true;
        }
        if self.session_filter.is_empty() {
            return true;
        }
        match self.participants[who.0].session {
            Some(s) => self.session_filter.contains(&s),
            None => true,
        }
    }

    /// A session is visible under the current filter iff its Main participant is.
    pub fn session_visible(&self, session_idx: usize) -> bool {
        self.session_filter.is_empty() || self.session_filter.contains(&session_idx)
    }

    /// The participant is visible and the event passes the action filter, if set.
    pub fn event_visible(&self, e: &FileEvent) -> bool {
        self.visible(e.who) && self.action_filter.as_ref().is_none_or(|f| f.matches(e))
    }

    fn next_color_idx(&self) -> usize {
        let n = self.participants.len() - 1; // non-you participants registered so far
        1 + (n % 7)
    }

    /// Visible session indices in display order: most recently active first. `last_seen`
    /// covers every participant of the session; ties fall back to the newer start, then the
    /// transcript path, so the order is the same on every run. Display order only: session
    /// indices are keys elsewhere, so `sessions` itself stays in discovery order.
    pub fn sessions_by_latest_activity(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.sessions.len()).filter(|&s| self.session_visible(s)).collect();
        order.sort_by(|&a, &b| {
            let (a, b) = (&self.sessions[a], &self.sessions[b]);
            b.last_seen.cmp(&a.last_seen).then(b.start.cmp(&a.start)).then_with(|| a.file.cmp(&b.file))
        });
        order
    }

    /// Reassign agent colours from the display order so adjacent session rows never share a
    /// colour: the session ranked `r` gets palette slot `1 + r % 7` (slot 0 is You), and its
    /// subagents cycle through the other six slots. Hidden sessions keep their last colours.
    pub fn recolor(&mut self) {
        let rank: HashMap<usize, usize> =
            self.sessions_by_latest_activity().into_iter().enumerate().map(|(r, s)| (s, r)).collect();
        let mut subagents_seen: HashMap<usize, usize> = HashMap::new();
        for (pidx, p) in self.participants.iter_mut().enumerate() {
            let Some(&r) = p.session.and_then(|s| rank.get(&s)) else { continue };
            if pidx == self.sessions[p.session.unwrap_or_default()].main.0 {
                p.color_idx = 1 + r % 7;
            } else {
                let j = subagents_seen.entry(r).or_default();
                p.color_idx = 1 + (r + 1 + *j % 6) % 7;
                *j += 1;
            }
        }
    }

    /// Register a participant for `file` if it isn't already known. Idempotent.
    pub fn get_or_create_participant(
        &mut self,
        file: &Path,
        kind: ParticipantKind,
        label: String,
        session: Option<usize>,
        parent: Option<ParticipantId>,
    ) -> ParticipantId {
        if let Some(&id) = self.file_participant.get(file) {
            return id;
        }
        let color_idx = self.next_color_idx();
        let id = ParticipantId(self.participants.len());
        self.participants.push(Participant { kind, label, session, parent, color_idx, file: Some(file.to_path_buf()) });
        self.file_participant.insert(file.to_path_buf(), id);
        id
    }

    /// Drop every *tool-authored* event/span/prompt/tool-window owned by `who`, e.g. before a
    /// Reset re-ingest of its session file from offset 0. Watcher- and window-attributed
    /// `FileEvent`s are deliberately kept: they come from live fs observation, not from the
    /// session file, so re-ingesting the file can never reconstruct them. Wiping them on every
    /// truncation-triggered Reset would permanently erase real history.
    pub fn clear_participant_data(&mut self, who: ParticipantId) {
        self.revision += 1;
        self.events.retain(|e| !(e.who == who && matches!(e.source, TouchSource::Tool(_) | TouchSource::Inferred)));
        self.spans.retain(|s| s.who != who);
        self.tool_windows.retain(|w| w.who != who);
        self.window_keys.retain(|(w, _)| *w != who.0);
        self.script_runs.retain(|(w, _), _| *w != who.0);
        self.ambiguous_script_runs.retain(|(w, _)| *w != who.0);
        self.tool_calls.retain(|(w, _), _| *w != who.0);
        self.usage.retain(|(w, _), _| *w != who.0);
        self.codex_usage.remove(&who.0);
        self.execution_cwds.retain(|(w, _), _| *w != who.0);
        self.raw_intervals.remove(&who.0);
        self.last_entry_ts.remove(&who.0);
        let p = &self.participants[who.0];
        if p.kind == ParticipantKind::Main
            && let Some(session) = p.session
        {
            self.prompts.retain(|pr| pr.session != session);
        }
        self.pending_tools.retain(|(idx, _), _| *idx != who.0);
        for paths in self.project_snapshots.values_mut() {
            Self::drop_participant_samples(paths, who);
        }
        self.project_snapshots.retain(|_, paths| !paths.is_empty());
        Self::drop_participant_samples(&mut self.other_snapshots, who);
        self.rebuild_transcript_times();
    }

    fn drop_participant_samples(paths: &mut HashMap<PathBuf, SnapshotTimeline>, who: ParticipantId) {
        paths.retain(|_, timeline| {
            timeline.retain(|_, sides| {
                sides.retain(|s| !matches!(s.origin, SampleOrigin::Transcript(p, _) if p == who));
                !sides.is_empty()
            });
            !timeline.is_empty()
        });
    }

    pub fn execution_root(&self, who: ParticipantId, cwd: Option<&Path>) -> Option<usize> {
        let cwd = match cwd {
            Some(cwd) if cwd.is_absolute() => cwd,
            Some(_) => return None,
            None => &self.sessions.get(self.participants.get(who.0)?.session?)?.cwd,
        };
        self.project_rel(cwd).map(|(root, _)| root)
    }

    fn checkout_matches(root: &ProjectRoot, checkout: &CheckoutId) -> bool {
        root.path == checkout.0 || root.aliases.contains(&checkout.0)
    }

    pub fn checkout_root(&self, checkout: &CheckoutId) -> Option<usize> {
        self.roots.iter().position(|root| Self::checkout_matches(root, checkout))
    }

    pub fn resolve_context(&self, root: usize, start: Ts, end: Ts, evidence: TimeEvidence) -> EventContext {
        let Some(root) = self.roots.get(root) else { return EventContext::Unknown };
        self.context_history.resolve(|checkout| Self::checkout_matches(root, checkout), start, end, evidence)
    }

    pub fn activity_boundaries(&self, who: ParticipantId) -> Vec<Ts> {
        let Some(root) = self.execution_root(who, None).and_then(|i| self.roots.get(i)) else {
            return Vec::new();
        };
        let mut times = Vec::new();
        for c in self.context_history.contexts.values().filter(|c| Self::checkout_matches(root, &c.checkout)) {
            times.extend([c.first_observed, c.last_observed]);
        }
        for g in self.context_history.gaps.iter().filter(|g| Self::checkout_matches(root, &g.checkout)) {
            times.push(g.start);
            times.extend(g.end);
        }
        for t in self.context_history.transitions.iter().filter(|t| Self::checkout_matches(root, &t.checkout)) {
            times.extend([t.earliest, t.latest]);
        }
        times.sort_unstable();
        times.dedup();
        times
    }

    fn transcript(e: &FileEvent) -> bool {
        matches!(e.source, TouchSource::Tool(_) | TouchSource::Inferred)
    }

    /// The checkout an event's target (project files) or execution (other targets) belongs to.
    pub fn event_root(&self, e: &FileEvent) -> Option<usize> {
        match e.scope {
            Scope::Project(root) => Some(root),
            _ => {
                let key = (e.who.0, e.tool_call_id.clone()?);
                if let Some(call) = self.tool_calls.get(&key) {
                    self.execution_root(e.who, call.cwd.as_deref())
                } else {
                    self.execution_root(e.who, Some(self.execution_cwds.get(&key)?))
                }
            }
        }
    }

    fn add_transcript_time(&mut self, index: usize, root: usize, end: Ts) {
        if self.transcript_times.len() <= root {
            self.transcript_times.resize_with(self.roots.len(), BTreeMap::new);
        }
        self.transcript_times[root].entry(end).or_default().push(index);
    }

    fn rebuild_transcript_times(&mut self) {
        self.transcript_times.clear();
        for i in 0..self.events.len() {
            let e = &self.events[i];
            if Self::transcript(e)
                && e.time_evidence == TimeEvidence::Recorded
                && let Some(root) = self.event_root(e)
            {
                self.add_transcript_time(i, root, e.end);
            }
        }
    }

    fn result_sample(event: &FileEvent) -> Option<BaselineSample> {
        let content = event.content.as_ref()?.after.clone();
        (event.end >= event.start
            && (event.time_evidence == TimeEvidence::Recorded || !matches!(event.scope, Scope::Project(_))))
        .then(|| BaselineSample { origin: SampleOrigin::Transcript(event.who, event.tool_call_id.clone()), content })
    }

    fn record_result(&mut self, index: usize) {
        let event = &self.events[index];
        let Some(sample) = Self::result_sample(event) else { return };
        let paths = if matches!(event.scope, Scope::Project(_)) {
            let EventContext::Observed(context) = event.context else { return };
            self.project_snapshots.entry(context).or_default()
        } else {
            &mut self.other_snapshots
        };
        paths.entry(event.rel.clone()).or_default().entry(event.end).or_default().push(sample);
    }

    /// Register transcript facts and derive their context, or preserve checked watcher evidence.
    pub fn push_event(&mut self, mut event: FileEvent) {
        self.revision += 1;
        let i = self.events.len();
        let transcript = Self::transcript(&event);
        if transcript {
            event.context = EventContext::Unknown;
            if event.time_evidence == TimeEvidence::Recorded
                && let Some(root) = self.event_root(&event)
            {
                event.context = self.resolve_context(root, event.start, event.end, event.time_evidence);
                self.add_transcript_time(i, root, event.end);
            }
            if event.content.is_none() {
                let after = match &event.detail {
                    EventDetail::Written { content } => Some(ContentState::Text(content.clone())),
                    EventDetail::Removed | EventDetail::Moved { .. } => Some(ContentState::Absent),
                    _ if event.kind == TouchKind::Write => {
                        Some(ContentState::Unavailable(ContentUnavailable::NotCaptured))
                    }
                    _ => None,
                };
                event.content = after.map(|after| ContentFacts { before: None, after });
            }
        }
        self.events.push(event);
        if transcript {
            self.record_result(i);
        }
    }

    pub fn adopt_observations_from(&mut self, previous: &mut Self) {
        self.context_history = std::mem::take(&mut previous.context_history);
        self.project_snapshots = std::mem::take(&mut previous.project_snapshots);
        self.rebuild_transcript_contexts();
    }

    /// Rehydrate cached transcript facts against the already installed journal, not today's Git state.
    pub fn rebuild_transcript_contexts(&mut self) {
        self.rebuild_transcript_times();
        self.other_snapshots.clear();
        for paths in self.project_snapshots.values_mut() {
            paths.retain(|_, timeline| {
                timeline.retain(|_, sides| {
                    sides.retain(|s| matches!(s.origin, SampleOrigin::Observed(_)));
                    !sides.is_empty()
                });
                !timeline.is_empty()
            });
        }
        self.project_snapshots.retain(|_, paths| !paths.is_empty());
        for i in 0..self.events.len() {
            let e = &self.events[i];
            if Self::transcript(e) {
                let context = self
                    .event_root(e)
                    .map_or(EventContext::Unknown, |root| self.resolve_context(root, e.start, e.end, e.time_evidence));
                self.events[i].context = context;
                self.record_result(i);
            }
        }
        self.dirty_spans.extend(self.raw_intervals.keys().copied());
    }

    /// Install coverage first, then samples. Only transcript operations intersecting changed
    /// evidence are resolved again; samples from other contexts and observers are left alone.
    pub fn install_observation(&mut self, batch: &ObservationBatch) {
        self.revision += 1;
        let mut changed = None::<(Ts, Ts)>;
        let mut affect = |start: Ts, end: Ts| {
            changed = Some(changed.map_or((start, end), |(a, b)| (a.min(start), b.max(end))));
        };
        for context in &batch.contexts {
            match self.context_history.contexts.entry(context.id) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    affect(context.first_observed, context.last_observed);
                    entry.insert(context.clone());
                }
                std::collections::hash_map::Entry::Occupied(mut entry)
                    if entry.get().last_observed < context.last_observed =>
                {
                    affect(entry.get().last_observed, context.last_observed);
                    entry.get_mut().last_observed = context.last_observed;
                }
                _ => {}
            }
        }
        for gap in &batch.gaps {
            if let Some(old) = self
                .context_history
                .gaps
                .iter_mut()
                .find(|old| old.checkout == gap.checkout && old.start == gap.start && old.reason == gap.reason)
            {
                if old.end.is_none() && gap.end.is_some() {
                    affect(gap.start, Ts::MAX_UTC);
                    old.end = gap.end;
                }
            } else {
                affect(gap.start, gap.end.unwrap_or(Ts::MAX_UTC));
                self.context_history.gaps.push(gap.clone());
            }
        }
        for transition in &batch.transitions {
            if !self.context_history.transitions.contains(transition) {
                affect(transition.earliest, transition.latest);
                self.context_history.transitions.push(transition.clone());
            }
        }
        for sample in &batch.samples {
            if let std::collections::hash_map::Entry::Vacant(entry) = self.context_history.samples.entry(sample.id) {
                entry.insert(sample.clone());
                if let EventContext::Observed(context) = sample.context {
                    self.project_snapshots
                        .entry(context)
                        .or_default()
                        .entry(sample.rel.clone())
                        .or_default()
                        .entry(sample.at)
                        .or_default()
                        .push(BaselineSample {
                            origin: SampleOrigin::Observed(sample.id),
                            content: sample.content.clone(),
                        });
                }
            }
        }
        if let (Some((start, end)), Some(root)) = (changed, self.checkout_root(&batch.checkout)) {
            self.refresh_contexts(root, start, end);
        }
    }

    fn refresh_contexts(&mut self, root: usize, start: Ts, end: Ts) {
        let updates: Vec<_> = self
            .transcript_times
            .get(root)
            .into_iter()
            .flat_map(|times| times.range(start..).flat_map(|(_, indices)| indices))
            .filter_map(|&i| {
                let e = &self.events[i];
                if e.start > end {
                    return None;
                }
                let next = self.resolve_context(root, e.start, e.end, e.time_evidence);
                (next != e.context).then_some((i, next))
            })
            .collect();
        for (i, next) in updates {
            let e = &self.events[i];
            if let Scope::Project(_) = e.scope {
                if let EventContext::Observed(previous) = e.context
                    && let Some(paths) = self.project_snapshots.get_mut(&previous)
                    && let Some(timeline) = paths.get_mut(&e.rel)
                    && let Some(samples) = timeline.get_mut(&e.end)
                {
                    if let Some(old) = samples.iter().position(|s| {
                        matches!(&s.origin, SampleOrigin::Transcript(who, call)
                            if *who == e.who && *call == e.tool_call_id)
                            && e.content.as_ref().is_some_and(|facts| facts.after == s.content)
                    }) {
                        samples.swap_remove(old);
                    }
                    if samples.is_empty() {
                        timeline.remove(&e.end);
                    }
                }
                self.events[i].context = next;
                self.record_result(i);
            } else {
                self.events[i].context = next;
            }
        }
        let dirty: Vec<_> = self
            .raw_intervals
            .iter()
            .filter_map(|(&who, intervals)| {
                (self.execution_root(ParticipantId(who), None) == Some(root)
                    && intervals.iter().any(|i| i.end >= start && i.start <= end))
                .then_some(who)
            })
            .collect();
        self.dirty_spans.extend(dirty);
    }

    pub fn event_before<'a>(&'a self, event: &'a FileEvent) -> Option<&'a ContentState> {
        if let Some(before) = event.content.as_ref().and_then(|facts| facts.before.as_ref()) {
            return Some(before);
        }
        // Watcher pairs must come from verified endpoints, never an unrelated
        // earlier sample that happens to predate a delayed callback.
        if !Self::transcript(event) {
            return None;
        }
        let timeline = match event.scope {
            Scope::Project(_) => {
                let EventContext::Observed(context) = event.context else { return None };
                self.project_snapshots.get(&context)?.get(&event.rel)?
            }
            _ => self.other_snapshots.get(&event.rel)?,
        };
        for (_, sides) in timeline.range(..event.start).rev() {
            let mut candidates = sides.iter().filter(|s| {
                !matches!(&s.origin, SampleOrigin::Transcript(who, call)
                    if *who == event.who && call.is_some() && *call == event.tool_call_id)
            });
            let Some(first) = candidates.next() else { continue };
            // A single recorder orders its own same-time captures. Different recorders,
            // or a transcript and a capture, have no such causal order.
            if let SampleOrigin::Observed(id) = first.origin
                && sides
                    .iter()
                    .all(|s| matches!(s.origin, SampleOrigin::Observed(other) if other.observer == id.observer))
            {
                return sides
                    .iter()
                    .max_by_key(|s| match s.origin {
                        SampleOrigin::Observed(id) => id.seq,
                        SampleOrigin::Transcript(..) => unreachable!(),
                    })
                    .map(|s| &s.content);
            }
            return candidates.all(|s| s.content == first.content).then_some(&first.content);
        }
        None
    }
}

#[cfg(test)]
impl Model {
    /// Install one recorded interval for `root`, as the checkout observer would.
    pub(crate) fn observe_for_tests(
        &mut self,
        root: usize,
        sequence: u64,
        first: Ts,
        last: Ts,
        full_ref: &str,
    ) -> ContextId {
        use crate::context::{CheckoutContext, HeadState};
        let id = ContextId { observer: uuid::Uuid::from_u128(1), sequence };
        let checkout = CheckoutId(self.roots[root].path.clone());
        let mut batch = ObservationBatch::new(checkout.clone(), sequence);
        batch.contexts.push(CheckoutContext {
            id,
            checkout,
            head: HeadState::Symbolic { full_ref: full_ref.into(), commit: None },
            first_observed: first,
            last_observed: last,
        });
        self.install_observation(&batch);
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recolor_follows_latest_activity_order() {
        let root = PathBuf::from("/tmp/antty-model-test-recolor");
        let mut model = Model::new(vec![root.clone()]);
        let t0 = chrono::Utc::now();
        // Discovery order s0..s7; activity puts s0 first and s7 right after it. Creation-order
        // colours gave both slot 1, so the two top rows shared a colour.
        let activity = [80, 10, 20, 30, 40, 50, 60, 70];
        let mut mains = Vec::new();
        for (i, secs) in activity.into_iter().enumerate() {
            let file = root.join(format!("s{i}.jsonl"));
            let who = model.get_or_create_participant(&file, ParticipantKind::Main, "main".into(), None, None);
            model.participants[who.0].session = Some(model.sessions.len());
            model.sessions.push(Session {
                file,
                id: String::new(),
                title: format!("s{i}"),
                cwd: root.clone(),
                start: t0,
                last_seen: t0 + chrono::Duration::seconds(secs),
                end: None,
                main: who,
            });
            mains.push(who);
        }
        let sub = model.get_or_create_participant(
            &root.join("s0/sub.jsonl"),
            ParticipantKind::Subagent,
            "sub".into(),
            Some(0),
            Some(mains[0]),
        );

        model.recolor();

        let order = model.sessions_by_latest_activity();
        assert_eq!(order, vec![0, 7, 6, 5, 4, 3, 2, 1]);
        let colors: Vec<usize> =
            order.iter().map(|&s| model.participants[model.sessions[s].main.0].color_idx).collect();
        assert_eq!(colors, vec![1, 2, 3, 4, 5, 6, 7, 1]);
        assert_ne!(model.participants[sub.0].color_idx, model.participants[mains[0].0].color_idx);
        assert_ne!(model.participants[sub.0].color_idx, 0, "slot 0 is reserved for You");
    }

    fn event(who: ParticipantId, scope: Scope, source: TouchSource, at: Ts, call: Option<&str>) -> FileEvent {
        FileEvent {
            who,
            rel: PathBuf::from("a.txt"),
            scope,
            kind: TouchKind::Write,
            source,
            start: at,
            end: at,
            tool_call_id: call.map(str::to_owned),
            detail: EventDetail::None,
            context: EventContext::Unknown,
            time_evidence: TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        }
    }

    fn write(who: ParticipantId, call: &str, start: Ts, end: Ts, text: &str) -> FileEvent {
        FileEvent {
            start,
            end,
            detail: EventDetail::Written { content: text.into() },
            ..event(who, Scope::Project(0), TouchSource::Tool("write".into()), start, Some(call))
        }
    }

    fn at(secs: i64) -> Ts {
        Ts::from_timestamp(1_767_225_600 + secs, 0).unwrap()
    }

    fn text(s: &str) -> Option<ContentState> {
        Some(ContentState::Text(s.into()))
    }

    #[test]
    fn reset_clears_transcript_events_but_keeps_watcher_events_and_calls() {
        let root = PathBuf::from("/tmp/x");
        let mut model = Model::new(vec![root.clone()]);
        let file = root.join("session.jsonl");
        let who = model.get_or_create_participant(&file, ParticipantKind::Main, "main".into(), None, None);
        let now = chrono::Utc::now();
        model.events.push(event(who, Scope::Project(0), TouchSource::Tool("edit".into()), now, Some("tc1")));
        model.events.push(event(who, Scope::Project(0), TouchSource::Window("bash".into()), now, Some("tc2")));
        model.events.push(event(who, Scope::Project(0), TouchSource::Watcher, now, None));
        model.events.push(FileEvent {
            rel: PathBuf::from("ssh://h"),
            kind: TouchKind::Read,
            ..event(who, Scope::Remote, TouchSource::Inferred, now, Some("tc2"))
        });
        model.record_call(who, "tc2", "bash".into(), "ssh h".into());
        model.record_tool_call(who, "tc2", "bash", now, TimeEvidence::Recorded, None);

        model.clear_participant_data(who);
        assert!(model.tool_calls.is_empty());

        assert_eq!(model.events.len(), 2, "observed watcher events must survive a Reset");
        assert!(model.events.iter().all(|e| !matches!(e.source, TouchSource::Tool(_) | TouchSource::Inferred)));
        assert_eq!(model.call(who, "tc2").unwrap().input, "ssh h");
    }

    #[test]
    fn context_baselines_never_cross_intervals_or_unrecorded_time() {
        let mut model = Model::new(vec![PathBuf::from("/repo")]);
        let main = model.observe_for_tests(0, 1, at(0), at(10), "refs/heads/main");
        let feature = model.observe_for_tests(0, 2, at(12), at(20), "refs/heads/feature");
        let who = Model::YOU;

        model.push_event(write(who, "w1", at(1), at(2), "main-1"));
        model.push_event(write(who, "w2", at(3), at(4), "main-2"));
        assert_eq!(model.events[0].context, EventContext::Observed(main));
        assert_eq!(model.event_before(&model.events[0]), None, "an operation's own result is not its baseline");
        assert_eq!(model.event_before(&model.events[1]).cloned(), text("main-1"));

        model.push_event(write(who, "w3", at(13), at(14), "feature-1"));
        assert_eq!(model.events[2].context, EventContext::Observed(feature));
        assert_eq!(model.event_before(&model.events[2]), None, "main's content is not feature's baseline");

        model.push_event(write(who, "w4", at(9), at(13), "crossing"));
        assert_eq!(model.events[3].context, EventContext::Uncertain);
        assert_eq!(model.event_before(&model.events[3]), None);

        model.push_event(FileEvent { time_evidence: TimeEvidence::Fallback, ..write(who, "w5", at(5), at(6), "late") });
        assert_eq!(model.events[4].context, EventContext::Unknown);
        assert_eq!(model.event_before(&model.events[4]), None);

        // An explicit old side is event-local evidence and survives an unknown context.
        let mut explicit = write(who, "w6", at(30), at(31), "new");
        explicit.content = Some(ContentFacts { before: text("old"), after: ContentState::Text("new".into()) });
        model.push_event(explicit);
        assert_eq!(model.events[5].context, EventContext::Unknown);
        assert_eq!(model.event_before(&model.events[5]).cloned(), text("old"));

        // Coverage arriving later re-resolves exactly the operations it now covers.
        let late = model.observe_for_tests(0, 3, at(25), at(40), "refs/heads/main");
        assert_eq!(model.events[5].context, EventContext::Observed(late));
        assert_eq!(model.events[0].context, EventContext::Observed(main));
    }

    #[test]
    fn context_reset_keeps_observed_samples_and_equal_time_conflicts_have_no_baseline() {
        use crate::context::{PathPresence, PathSample, SampleId};
        let root = PathBuf::from("/repo");
        let mut model = Model::new(vec![root.clone()]);
        let main = model.observe_for_tests(0, 1, at(0), at(100), "refs/heads/main");
        let agent =
            model.get_or_create_participant(&root.join("s.jsonl"), ParticipantKind::Main, "a".into(), None, None);
        let mut batch = ObservationBatch::new(CheckoutId(root.clone()), 2);
        batch.samples.push(PathSample {
            id: SampleId { observer: uuid::Uuid::from_u128(1), seq: 7 },
            checkout: CheckoutId(root),
            rel: PathBuf::from("a.txt"),
            at: at(1),
            context: EventContext::Observed(main),
            presence: PathPresence::Unknown,
            content: ContentState::Text("observed".into()),
        });
        model.install_observation(&batch);
        model.push_event(write(agent, "w1", at(3), at(4), "agent"));
        assert_eq!(model.event_before(&model.events[0]).cloned(), text("observed"));

        model.clear_participant_data(agent);
        model.push_event(write(Model::YOU, "w2", at(6), at(7), "you"));
        assert_eq!(model.event_before(&model.events[0]).cloned(), text("observed"), "reset kept the observed sample");

        // A transcript result and a capture at one instant have no causal order.
        model.push_event(write(Model::YOU, "w3", at(1), at(1), "transcript"));
        model.push_event(write(Model::YOU, "w4", at(2), at(2), "next"));
        assert_eq!(model.event_before(&model.events[2]), None);
    }

    #[test]
    fn context_is_per_checkout_and_nested_roots_take_precedence() {
        let mut model = Model::new(vec![PathBuf::from("/repo"), PathBuf::from("/repo/.claude/worktrees/feat")]);
        assert_eq!(
            model.project_rel(Path::new("/repo/.claude/worktrees/feat/src/a.rs")),
            Some((1, PathBuf::from("src/a.rs")))
        );
        assert_eq!(model.nested_roots(0), vec![PathBuf::from("/repo/.claude/worktrees/feat")]);
        let feat = model.observe_for_tests(1, 1, at(0), at(10), "refs/heads/feat");
        assert_eq!(model.resolve_context(1, at(2), at(3), TimeEvidence::Recorded), EventContext::Observed(feat));
        assert_eq!(model.resolve_context(0, at(2), at(3), TimeEvidence::Recorded), EventContext::Unknown);
    }
}
