//! Off-thread checkout observation. Filesystem callbacks are receipts, never evidence of
//! the bytes on disk or of the Git state in which an edit took place.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use uuid::Uuid;

use crate::compare::{CompareResult, EndpointSpec, PairContent, WorkingCapture};
use crate::context::{
    AttributionEvidence, CheckoutContext, CheckoutId, CheckoutTransition, ContentState, ContentUnavailable, ContextId,
    CoverageGap, EventContext, HeadState, ObservationBatch, ObservationEvidence, ObservedFs, Oid, PathKind,
    PathPresence, PathSample, RenameEndpoint, RenamePair, SampleId, TransitionReason,
};
use crate::context_log::{Journal, WatchRecord};
use crate::model::Ts;
use crate::sessions::Msg;
use crate::snapshot::{self, CapturedPath};
use crate::watch::{self, FsKind, GitignoreSet, RawFs};
use crate::worktree::{self, GitLayout};

mod action_queries;
mod compare_queries;
mod file_queries;

pub use action_queries::{ActionCommit, ActionRangePage, ActionRef, ActionRefs, ActionSide, action_label};
pub use file_queries::{FileCommit, FileEndpoint, FileHistory, FilePair, FilePairSource};

const MAX_PENDING: usize = 4096;
const RECONCILE_EVERY: Duration = Duration::from_secs(1);
const COMMAND_POLL: Duration = Duration::from_millis(25);

pub struct Observer {
    pub commands: Sender<ObserverCommand>,
    pub flushed: Receiver<Result<(), String>>,
    pub capture_watch: CaptureWatch,
}

pub enum ObserverCommand {
    StopIntake,
    PersistWatch(Box<WatchRecord>),
    DiscardWatch { checkout: CheckoutId, evidence: ObservationEvidence },
    FlushAndStop,
}

pub fn spawn_observer(roots: Vec<(PathBuf, Vec<PathBuf>)>, state_dir: PathBuf, tx: SyncSender<Msg>) -> Observer {
    let (commands, command_rx) = mpsc::channel();
    let (flushed_tx, flushed) = mpsc::channel();
    let intake = Arc::new(Mutex::new(Intake::new(roots.iter().map(|(root, _)| root.clone()).collect())));
    let capture_watch = CaptureWatch(intake.clone());
    std::thread::spawn(move || {
        let result = run(roots, &state_dir, &tx, command_rx, intake);
        // Never put this acknowledgement on the bounded UI channel.
        let _ = flushed_tx.send(result);
    });
    Observer { commands, flushed, capture_watch }
}

// ---------------------------------------------------------------------------
// Immutable tree and blob queries (separate from observation, never in render)
// ---------------------------------------------------------------------------

/// One typed entry of a tree shape. Executable mode stays separate from the regular kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub rel: PathBuf,
    pub kind: PathKind,
    pub mode: u32,
    pub content: ContentRef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentRef {
    GitBlob {
        repo: PathBuf,
        oid: Oid,
    },
    Gitlink(Oid),
    Capture {
        id: Uuid,
        rel: PathBuf,
    },
    Observed {
        context: ContextId,
        rel: PathBuf,
        at: Ts,
        observer: Uuid,
        seq: u64,
    },
    /// Exact event-local text whose checkout context may be unknown.
    RecordedText(Arc<str>),
    Unavailable(ContentUnavailable),
}

pub enum GitRequest {
    ResolveTree {
        request_id: u64,
        checkout: CheckoutId,
        revision: String,
    },
    LoadContent {
        request_id: u64,
        content: ContentRef,
    },
    CaptureWorktree {
        request_id: u64,
        checkout: CheckoutId,
        nested: Vec<PathBuf>,
        watch: Option<CaptureWatch>,
    },
    Compare {
        request_id: u64,
        checkout: CheckoutId,
        endpoints: [EndpointSpec; 2],
        nested: Vec<PathBuf>,
        watch: Option<CaptureWatch>,
    },
    InspectPair {
        request_id: u64,
        comparison: Arc<CompareResult>,
        row: usize,
    },
    /// The tree of a commit recorded as HEAD; never resolves a name, so refs moving later
    /// cannot change what an instant shows.
    LoadHistoricalTree {
        request_id: u64,
        checkout: CheckoutId,
        commit: Oid,
    },
    /// One path at two immutable endpoints: HEAD vs a bounded capture of just that path now,
    /// or a commit against one of its actual parents.
    InspectFile {
        request_id: u64,
        checkout: CheckoutId,
        rel: PathBuf,
        source: FilePairSource,
        nested: Vec<PathBuf>,
        watch: Option<CaptureWatch>,
    },
    /// Commits reachable from `anchor` (live HEAD when `None`) that change the exact path.
    FileHistory {
        request_id: u64,
        checkout: CheckoutId,
        rel: PathBuf,
        anchor: Option<Oid>,
        skip: usize,
    },
    /// A commit's parents in header order, read from the raw commit object.
    FileParents {
        request_id: u64,
        checkout: CheckoutId,
        commit: Oid,
    },
    /// The checkout's HEAD now, read once when Compare file chooses it.
    FileHead {
        request_id: u64,
        checkout: CheckoutId,
    },
    ActionRefs {
        request_id: u64,
        checkout: CheckoutId,
    },
    ActionRange {
        request_id: u64,
        checkout: CheckoutId,
        tip: Oid,
        base: Option<Oid>,
        skip: usize,
    },
}

#[derive(Clone)]
pub enum GitAnswer {
    Tree { label: String, commit: Oid, tree: Oid, entries: Arc<Vec<TreeEntry>> },
    Content(Arc<ContentState>),
    Capture(Arc<WorkingCapture>),
    Comparison(Arc<CompareResult>),
    Pair(PairContent),
    FilePair(Arc<FilePair>),
    FileHistory(Arc<FileHistory>),
    FileParents(Vec<Oid>),
    Head(HeadState),
    ActionRefs(Arc<ActionRefs>),
    ActionRange(Arc<ActionRangePage>),
}

const TREE_CACHE: usize = 32;
const BLOB_CACHE_BYTES: usize = 64 << 20;

/// Checkout root, prefix and commit of a cached tree listing.
type TreeKey = (PathBuf, PathBuf, Oid);

#[derive(Default)]
struct QueryCache {
    trees: VecDeque<(TreeKey, Arc<Vec<TreeEntry>>)>,
    blobs: VecDeque<((PathBuf, Oid), Arc<ContentState>)>,
    blob_bytes: usize,
    comparisons: VecDeque<(compare_queries::CommitPairKey, Arc<CompareResult>)>,
}

impl QueryCache {
    fn tree(&mut self, key: &(PathBuf, PathBuf, Oid)) -> Option<Arc<Vec<TreeEntry>>> {
        let i = self.trees.iter().position(|(k, _)| k == key)?;
        let hit = self.trees.remove(i)?;
        let entries = hit.1.clone();
        self.trees.push_back(hit);
        Some(entries)
    }

    fn put_tree(&mut self, key: (PathBuf, PathBuf, Oid), entries: Arc<Vec<TreeEntry>>) {
        if self.trees.len() == TREE_CACHE {
            let Some(i) = self.trees.iter().position(|(_, value)| Arc::strong_count(value) == 1) else { return };
            self.trees.remove(i);
        }
        self.trees.push_back((key, entries));
    }

    fn blob(&mut self, key: &(PathBuf, Oid)) -> Option<Arc<ContentState>> {
        let i = self.blobs.iter().position(|(k, _)| k == key)?;
        let hit = self.blobs.remove(i)?;
        let content = hit.1.clone();
        self.blobs.push_back(hit);
        Some(content)
    }

    fn put_blob(&mut self, key: (PathBuf, Oid), content: Arc<ContentState>) {
        let size = |c: &ContentState| if let ContentState::Text(t) = c { t.len() } else { 0 };
        self.blob_bytes += size(&content);
        self.blobs.push_back((key, content));
        while self.blob_bytes > BLOB_CACHE_BYTES && self.blobs.len() > 1 {
            let (_, old) = self.blobs.pop_front().expect("nonempty");
            self.blob_bytes -= size(&old);
        }
    }
}

/// Answer tree and content queries on a worker of their own; replies carry the request ID so
/// the caller can drop superseded ones (which may still have warmed the cache).
pub fn spawn_queries(tx: SyncSender<Msg>) -> Sender<GitRequest> {
    let (requests, rx) = mpsc::channel::<GitRequest>();
    std::thread::spawn(move || {
        let mut cache = QueryCache::default();
        for request in rx {
            let (request_id, result) = match request {
                GitRequest::ResolveTree { request_id, checkout, revision } => {
                    (request_id, resolve_tree(&mut cache, &checkout.0, &revision))
                }
                GitRequest::LoadContent { request_id, content } => (request_id, load_content(&mut cache, &content)),
                GitRequest::CaptureWorktree { request_id, checkout, nested, watch } => (
                    request_id,
                    compare_queries::capture_worktree(checkout, &nested, watch.as_ref())
                        .map(|c| GitAnswer::Capture(Arc::new(c))),
                ),
                GitRequest::Compare { request_id, checkout, endpoints, nested, watch } => (
                    request_id,
                    compare_queries::compare(&mut cache, checkout, endpoints, &nested, watch.as_ref())
                        .map(GitAnswer::Comparison),
                ),
                GitRequest::InspectPair { request_id, comparison, row } => {
                    (request_id, compare_queries::inspect_pair(&mut cache, &comparison, row).map(GitAnswer::Pair))
                }
                GitRequest::LoadHistoricalTree { request_id, checkout, commit } => {
                    (request_id, historical_tree(&mut cache, &checkout.0, commit))
                }
                GitRequest::InspectFile { request_id, checkout, rel, source, nested, watch } => (
                    request_id,
                    file_queries::inspect_file(&mut cache, &checkout, &rel, source, &nested, watch.as_ref())
                        .map(|pair| GitAnswer::FilePair(Arc::new(pair))),
                ),
                GitRequest::FileHistory { request_id, checkout, rel, anchor, skip } => (
                    request_id,
                    file_queries::file_history(&checkout.0, &rel, anchor, skip)
                        .map(|page| GitAnswer::FileHistory(Arc::new(page))),
                ),
                GitRequest::FileParents { request_id, checkout, commit } => {
                    (request_id, file_queries::commit_parents(&checkout.0, &commit).map(GitAnswer::FileParents))
                }
                GitRequest::FileHead { request_id, checkout } => {
                    (request_id, file_queries::checkout_head(&checkout.0).map(GitAnswer::Head))
                }
                GitRequest::ActionRefs { request_id, checkout } => {
                    (request_id, action_queries::refs(&checkout.0).map(|refs| GitAnswer::ActionRefs(Arc::new(refs))))
                }
                GitRequest::ActionRange { request_id, checkout, tip, base, skip } => (
                    request_id,
                    action_queries::range(&checkout.0, tip, base, skip)
                        .map(|page| GitAnswer::ActionRange(Arc::new(page))),
                ),
            };
            if tx.send(Msg::GitResult { request_id, result }).is_err() {
                return;
            }
        }
    });
    requests
}

fn git_oid(root: &Path, args: &[&str]) -> Result<Oid, String> {
    let out = require_git(root, args)?;
    std::str::from_utf8(&out)
        .ok()
        .and_then(|s| Oid::parse(s.trim()))
        .ok_or_else(|| "Git returned an invalid object ID".into())
}

fn resolve_tree(cache: &mut QueryCache, root: &Path, revision: &str) -> Result<GitAnswer, String> {
    let layout = checkout_layout(root)?.ok_or("not a Git checkout")?;
    let commit = resolve_commit(root, revision)?;
    let (tree, entries) = load_tree(cache, root, &layout, &commit)?;
    Ok(GitAnswer::Tree { label: revision.to_owned(), commit, tree, entries })
}

fn historical_tree(cache: &mut QueryCache, root: &Path, commit: Oid) -> Result<GitAnswer, String> {
    let layout = checkout_layout(root)?.ok_or("not a Git checkout")?;
    let (tree, entries) = load_tree(cache, root, &layout, &commit)
        .map_err(|_| format!("tree of {} not readable", &commit.as_str()[..7]))?;
    Ok(GitAnswer::Tree { label: commit.as_str()[..7].to_owned(), commit, tree, entries })
}

fn resolve_commit(root: &Path, revision: &str) -> Result<Oid, String> {
    let spec = format!("{revision}^{{commit}}");
    let out = read_git(root, &["rev-parse", "--verify", "--quiet", "--end-of-options", &spec])?;
    if !out.status.success() {
        return if out.stderr.is_empty() {
            Err(format!("unknown revision: {revision}"))
        } else {
            Err(git_error("rev-parse", &out))
        };
    }
    std::str::from_utf8(&out.stdout)
        .ok()
        .and_then(|s| Oid::parse(s.trim()))
        .ok_or_else(|| "Git returned an invalid object ID".into())
}

fn checkout_prefix(root: &Path) -> Result<PathBuf, String> {
    let prefix = require_git(root, &["rev-parse", "--show-prefix"])?;
    Ok(Path::new(OsStr::from_bytes(prefix.strip_suffix(b"\n").unwrap_or(&prefix))).to_path_buf())
}

fn load_tree(
    cache: &mut QueryCache,
    root: &Path,
    layout: &GitLayout,
    commit: &Oid,
) -> Result<(Oid, Arc<Vec<TreeEntry>>), String> {
    let tree = git_oid(root, &["rev-parse", "--verify", "--end-of-options", &format!("{}^{{tree}}", commit.as_str())])?;
    let prefix = checkout_prefix(root)?;
    let key = (layout.common_dir.clone(), prefix.clone(), tree.clone());
    let entries = match cache.tree(&key) {
        Some(entries) => entries,
        None => {
            let listing = require_git(root, &["ls-tree", "-r", "-t", "-z", "--full-tree", tree.as_str()])?;
            let entries = Arc::new(parse_ls_tree(&listing, &prefix, &layout.common_dir)?);
            cache.put_tree(key, entries.clone());
            entries
        }
    };
    Ok((tree, entries))
}

/// `<mode> <type> <oid>\t<path>\0` records, kept relative to the checkout's own subdirectory.
fn parse_ls_tree(listing: &[u8], prefix: &Path, repo: &Path) -> Result<Vec<TreeEntry>, String> {
    let mut entries = Vec::new();
    for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let tab = record.iter().position(|b| *b == b'\t').ok_or("malformed Git tree listing")?;
        let mut fields = record[..tab].split(|b| *b == b' ');
        let (Some(mode), Some(_), Some(oid)) = (fields.next(), fields.next(), fields.next()) else {
            return Err("malformed Git tree listing".into());
        };
        let mode =
            std::str::from_utf8(mode).ok().and_then(|m| u32::from_str_radix(m, 8).ok()).ok_or("malformed Git mode")?;
        let oid = std::str::from_utf8(oid).ok().and_then(Oid::parse).ok_or("malformed Git object ID")?;
        let path = Path::new(OsStr::from_bytes(&record[tab + 1..]));
        let Ok(rel) = path.strip_prefix(prefix) else { continue };
        if rel.as_os_str().is_empty() {
            continue;
        }
        let (kind, content) = match mode & 0o170000 {
            0o040000 => (PathKind::Directory, ContentRef::Unavailable(ContentUnavailable::NotRegular)),
            0o120000 => (PathKind::Symlink, ContentRef::GitBlob { repo: repo.to_path_buf(), oid }),
            0o160000 => (PathKind::Gitlink, ContentRef::Gitlink(oid)),
            _ => (PathKind::Regular, ContentRef::GitBlob { repo: repo.to_path_buf(), oid }),
        };
        entries.push(TreeEntry { rel: rel.to_path_buf(), kind, mode, content });
    }
    Ok(entries)
}

fn load_content(cache: &mut QueryCache, content: &ContentRef) -> Result<GitAnswer, String> {
    let ContentRef::GitBlob { repo, oid } = content else {
        return Err("content is not stored in Git".into());
    };
    let key = (repo.clone(), oid.clone());
    if let Some(hit) = cache.blob(&key) {
        return Ok(GitAnswer::Content(hit));
    }
    let size = require_git(repo, &["cat-file", "-s", oid.as_str()])?;
    let size: u64 =
        std::str::from_utf8(&size).ok().and_then(|s| s.trim().parse().ok()).ok_or("malformed object size")?;
    let state = if size > snapshot::MAX_SNAPSHOT_BYTES {
        ContentState::Unavailable(ContentUnavailable::TooLarge)
    } else {
        let bytes = require_git(repo, &["cat-file", "blob", oid.as_str()])?;
        match String::from_utf8(bytes) {
            Ok(text) if !text.contains('\0') => ContentState::Text(text.into()),
            _ => ContentState::Unavailable(ContentUnavailable::Binary),
        }
    };
    let state = Arc::new(state);
    cache.put_blob(key, state.clone());
    Ok(GitAnswer::Content(state))
}

fn git_command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(root)
        .stdin(Stdio::null())
        .args(["--no-replace-objects", "--no-optional-locks", "-c", "core.fsmonitor=false"])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        // Same as --no-lazy-fetch (Git 2.45+), but older Git ignores it instead of failing.
        .env("GIT_NO_LAZY_FETCH", "1");
    for name in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_NAMESPACE",
        "GIT_CONFIG",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_CEILING_DIRECTORIES",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
        "GIT_SHALLOW_FILE",
        // Pathspecs stay literal (`--literal-pathspecs`); these would conflict or reinterpret them.
        "GIT_LITERAL_PATHSPECS",
        "GIT_GLOB_PATHSPECS",
        "GIT_NOGLOB_PATHSPECS",
        "GIT_ICASE_PATHSPECS",
    ] {
        command.env_remove(name);
    }
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_CONFIG_KEY_")
            || name.as_encoded_bytes().starts_with(b"GIT_CONFIG_VALUE_")
        {
            command.env_remove(name);
        }
    }
    command
}

fn read_git(root: &Path, args: &[&str]) -> Result<Output, String> {
    git_command(root, args).output().map_err(|err| format!("Git {} unavailable: {err}", args[0]))
}

fn git_error(command: &str, out: &Output) -> String {
    let detail = String::from_utf8_lossy(&out.stderr);
    let detail: String = detail.trim().chars().take(240).collect();
    format!("Git {command} unavailable ({}): {detail}", out.status)
}

fn require_git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = read_git(root, args)?;
    if out.status.success() { Ok(out.stdout) } else { Err(git_error(args[0], &out)) }
}

pub(crate) fn checkout_layout(root: &Path) -> Result<Option<GitLayout>, String> {
    // A user may open a subdirectory of a checkout. Git's index output is relative
    // to that working directory, but the observer must still watch the parent HEAD.
    for dir in root.ancestors() {
        match fs::symlink_metadata(dir.join(".git")) {
            Ok(_) => return worktree::git_layout(dir).map(Some).ok_or_else(|| "cannot read Git layout".into()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("cannot check Git layout: {err}")),
        }
    }
    if !root.is_dir() {
        return Err("checkout directory unavailable".into());
    }
    // Bare repositories are not verified non-Git working trees.
    if root.join("HEAD").is_file() && root.join("objects").is_dir() {
        return Err("Git repository has no working tree".into());
    }
    Ok(None)
}

/// Whether this checkout has its own Git directory inside a shared repository layout.
pub fn is_linked_worktree(root: &Path) -> bool {
    matches!(checkout_layout(root), Ok(Some(layout)) if layout.git_dir != layout.common_dir)
}

/// Git holds its lock files for milliseconds during routine commands (`git status`
/// refreshing the index, `pack-refs`); a probe waits that long before giving up.
const LOCK_PRESENT: &str = "Git lock present";
const LOCK_WAIT: Duration = Duration::from_millis(200);
const LOCK_POLL: Duration = Duration::from_millis(10);

fn unlocked(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(format!("{LOCK_PRESENT}: {}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("cannot check Git lock {}: {err}", path.display())),
    }
}

fn basic_locks(layout: &GitLayout) -> Result<(), String> {
    for (dir, lock) in [
        (&layout.git_dir, "HEAD.lock"),
        (&layout.git_dir, "index.lock"),
        (&layout.common_dir, "packed-refs.lock"),
        (&layout.common_dir, "reftable/tables.list.lock"),
    ] {
        unlocked(&dir.join(lock))?;
    }
    Ok(())
}

fn ref_lock(layout: &GitLayout, full_ref: &str) -> Result<(), String> {
    let mut path = layout.common_dir.join(full_ref).into_os_string();
    path.push(".lock");
    unlocked(Path::new(&path))
}

#[derive(Debug, PartialEq, Eq)]
struct GitState {
    layout: Option<GitLayout>,
    head: HeadState,
    /// `--stage -z` contains only mode, OID, stage and path, never stat-cache data.
    index: Vec<u8>,
}

/// HEAD of a Git checkout: a symbolic ref (verified unborn when its ref is missing) or detached.
fn read_head(root: &Path, git: &GitLayout) -> Result<HeadState, String> {
    let symbolic = read_git(root, &["symbolic-ref", "-q", "HEAD"])?;
    let commit = || -> Result<Oid, String> {
        let out = require_git(root, &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"])?;
        std::str::from_utf8(&out)
            .ok()
            .and_then(|s| Oid::parse(s.trim()))
            .ok_or_else(|| "Git returned an invalid HEAD object ID".into())
    };
    Ok(match symbolic.status.code() {
        Some(0) => {
            let full_ref = String::from_utf8(symbolic.stdout).map_err(|_| "Git returned a non-UTF-8 HEAD ref")?;
            let full_ref = full_ref.trim_end_matches('\n');
            if !full_ref.starts_with("refs/") || !full_ref.split('/').all(|s| !s.is_empty() && s != "." && s != "..") {
                return Err("Git returned an invalid symbolic HEAD ref".into());
            }
            ref_lock(git, full_ref)?;
            let exists = read_git(root, &["show-ref", "--exists", full_ref])?;
            let commit = match exists.status.code() {
                Some(0) => Some(commit()?),
                Some(2) => None, // verified missing ref, not an arbitrary rev-parse failure
                _ => return Err(git_error("show-ref", &exists)),
            };
            HeadState::Symbolic { full_ref: full_ref.to_owned(), commit }
        }
        Some(1) => HeadState::Detached(commit()?),
        _ => return Err(git_error("symbolic-ref", &symbolic)),
    })
}

impl GitState {
    /// The checkout's Git state, waiting out a briefly held lock; a lock still present
    /// after `LOCK_WAIT` is an error, which the observer records as a gap.
    fn probe(root: &Path) -> Result<Self, String> {
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match Self::probe_once(root) {
                Err(why) if why.starts_with(LOCK_PRESENT) && Instant::now() < deadline => std::thread::sleep(LOCK_POLL),
                result => return result,
            }
        }
    }

    fn probe_once(root: &Path) -> Result<Self, String> {
        let layout = checkout_layout(root)?;
        let Some(git) = &layout else {
            return Ok(Self { layout, head: HeadState::NonGit, index: Vec::new() });
        };
        basic_locks(git)?;
        let head = read_head(root, git)?;
        let index = require_git(root, &["ls-files", "--stage", "-z", "--", "."])?;
        basic_locks(git)?;
        if let HeadState::Symbolic { full_ref, .. } = &head {
            ref_lock(git, full_ref)?;
        }
        Ok(Self { layout, head, index })
    }

    fn entries(&self) -> impl Iterator<Item = (&Path, bool)> {
        self.index.split(|b| *b == 0).filter_map(|entry| {
            let tab = entry.iter().position(|b| *b == b'\t')?;
            Some((Path::new(OsStr::from_bytes(&entry[tab + 1..])), entry[..tab].starts_with(b"160000 ")))
        })
    }

    fn transition_to(&self, newer: &Self) -> Option<TransitionReason> {
        if self.head != newer.head || self.layout != newer.layout {
            Some(TransitionReason::HeadChanged)
        } else if self.index != newer.index {
            Some(TransitionReason::IndexChanged)
        } else {
            None
        }
    }
}

#[derive(Default)]
struct Signal {
    generation: u64,
    boundary: u64,
    hint: bool,
    loss: Option<String>,
    layout: Option<GitLayout>,
    active_ref: Option<PathBuf>,
}

impl Signal {
    fn metadata(&mut self, boundary: bool) {
        self.generation += 1;
        if boundary {
            self.boundary += 1;
            self.hint = true;
        }
    }

    fn lose(&mut self, why: &str) {
        if self.loss.is_none() {
            self.generation += 1;
            self.boundary += 1;
            self.loss = Some(why.to_owned());
        }
    }

    fn take(&mut self) -> Invalidation {
        Invalidation {
            generation: self.generation,
            boundary: self.boundary,
            hint: std::mem::take(&mut self.hint),
            loss: self.loss.take(),
        }
    }
}

struct Invalidation {
    generation: u64,
    boundary: u64,
    hint: bool,
    loss: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Binding {
    root: usize,
    generation: u64,
}

struct Receipt {
    raw: RawFs,
    from: Option<Binding>,
    to: Option<Binding>,
}

struct Intake {
    accepting: bool,
    roots: Vec<PathBuf>,
    signals: Vec<Signal>,
    pending: VecDeque<Receipt>,
    /// File callback sequence. A notification arriving during a capture prevents us
    /// from claiming that the capture explains an earlier callback for that path.
    file_sequence: u64,
    latest: HashMap<PathBuf, u64>,
}

type SharedIntake = Arc<Mutex<Intake>>;

/// A capture can bracket its own probes with the observer's receipt counters, without blocking
/// the observer or pulling any observation work onto the query worker.
#[derive(Clone)]
pub struct CaptureWatch(SharedIntake);

impl CaptureWatch {
    fn stamp(&self, root: &Path) -> Option<(u64, u64)> {
        let intake = self.0.lock().unwrap();
        let i = intake.roots.iter().position(|path| path == root)?;
        Some((intake.signals[i].generation, intake.file_sequence))
    }
}

impl Intake {
    fn new(roots: Vec<PathBuf>) -> Self {
        let signals = (0..roots.len()).map(|_| Signal::default()).collect();
        Self { accepting: true, roots, signals, pending: VecDeque::new(), file_sequence: 0, latest: HashMap::new() }
    }

    fn root_at(&self, path: &Path) -> Option<usize> {
        self.roots
            .iter()
            .enumerate()
            .filter(|(_, root)| path.starts_with(root))
            .max_by_key(|(_, root)| root.as_os_str().len())
            .map(|(i, _)| i)
    }

    fn binding(&mut self, path: &Path) -> Option<Binding> {
        let root = self.root_at(path)?;
        let rel = path.strip_prefix(&self.roots[root]).ok()?;
        if rel == Path::new(".git") {
            self.signals[root].metadata(true);
            return None;
        }
        if rel.as_os_str().is_empty() {
            // Some backends report aggregate directory metadata on the watched root.
            return None;
        }
        if rel.components().any(|part| part.as_os_str() == ".git") {
            return None;
        }
        Some(Binding { root, generation: self.signals[root].generation })
    }

    fn push(&mut self, path: PathBuf, kind: FsKind, rename: Option<PathBuf>, at: Ts) {
        let from = self.binding(&path);
        let to = rename.as_deref().and_then(|target| self.binding(target));
        if let Some(owner) = from.or(to) {
            if self.pending.len() >= MAX_PENDING {
                for binding in from.into_iter().chain(to) {
                    self.signals[binding.root].lose("filesystem observation queue overflow");
                }
                return;
            }
            self.file_sequence += 1;
            if from.is_some() {
                self.latest.insert(path.clone(), self.file_sequence);
            }
            if let Some(target) = rename.as_ref().filter(|_| to.is_some()) {
                self.latest.insert(target.clone(), self.file_sequence);
            }
            self.pending.push_back(Receipt {
                raw: RawFs { path, kind, at, generation: owner.generation, rename },
                from,
                to,
            });
        }
    }

    fn lose(&mut self, paths: &[PathBuf], reason: &str, metadata: bool) {
        if paths.is_empty() {
            for signal in &mut self.signals {
                signal.lose(reason);
            }
        } else if metadata {
            for signal in &mut self.signals {
                if signal.layout.as_ref().is_some_and(|layout| {
                    paths.iter().any(|path| path.starts_with(&layout.git_dir) || path.starts_with(&layout.common_dir))
                }) {
                    signal.lose(reason);
                }
            }
        } else {
            for path in paths {
                if let Some(i) = self.root_at(path) {
                    self.signals[i].lose(reason);
                }
            }
        }
    }

    fn metadata(&mut self, event: &Event) {
        use notify::EventKind;
        if matches!(event.kind, EventKind::Access(_)) {
            return;
        }
        for signal in &mut self.signals {
            let Some(layout) = &signal.layout else { continue };
            let mut invalidates = false;
            let mut boundary = false;
            for path in &event.paths {
                let local = path.strip_prefix(&layout.git_dir).ok();
                let shared = path.strip_prefix(&layout.common_dir).ok();
                let named = |name: &'static str| Some(Path::new(name));
                // Only this worktree's HEAD can hide an unobserved switch between two
                // equal samples; ref storage writes (packing, other branches, the active
                // ref moving) just invalidate, and the semantic re-probe decides.
                if matches!(local.and_then(Path::to_str), Some("HEAD" | "HEAD.lock" | "commondir")) {
                    invalidates = true;
                    boundary = true;
                }
                if matches!(local.and_then(Path::to_str), Some("index" | "index.lock"))
                    || shared == named("packed-refs")
                    || shared == named("packed-refs.lock")
                    || shared.is_some_and(|p| p.starts_with("reftable"))
                    || shared.is_some_and(|p| {
                        signal
                            .active_ref
                            .as_ref()
                            .is_some_and(|r| p == r || r.starts_with(p) && !p.as_os_str().is_empty())
                    })
                {
                    invalidates = true;
                }
            }
            if invalidates {
                signal.metadata(boundary);
            }
        }
    }
}

fn callback(intake: &SharedIntake, wake: &SyncSender<()>, result: notify::Result<Event>, metadata: bool) {
    let at = Utc::now();
    let mut intake = intake.lock().unwrap();
    if !intake.accepting {
        return;
    }
    match result {
        Ok(event) if event.need_rescan() => {
            intake.lose(&event.paths, "filesystem watcher requested a rescan", metadata)
        }
        Ok(event) if metadata => intake.metadata(&event),
        Ok(event) => watch::file_events(event, |path, kind, to| intake.push(path, kind, to, at)),
        Err(err) => intake.lose(&err.paths, &format!("filesystem watcher: {err}"), metadata),
    }
    let _ = wake.try_send(());
}

struct Watches {
    files: Option<RecommendedWatcher>,
    metadata: Option<RecommendedWatcher>,
    registered: HashSet<PathBuf>,
    per_dir: bool,
    file_errors: Vec<Option<String>>,
    file_ready: Vec<bool>,
}

impl Watches {
    fn new(len: usize) -> Self {
        Self {
            files: None,
            metadata: None,
            registered: HashSet::new(),
            per_dir: RecommendedWatcher::kind() == notify::WatcherKind::Inotify,
            file_errors: vec![None; len],
            file_ready: vec![false; len],
        }
    }

    fn ensure(&mut self, checkouts: &[Checkout], intake: &SharedIntake, wake: &SyncSender<()>) -> Vec<Option<String>> {
        let new_watcher = |metadata| {
            let intake = intake.clone();
            let wake = wake.clone();
            notify::recommended_watcher(move |result| callback(&intake, &wake, result, metadata))
                .map_err(|err| err.to_string())
        };
        if self.files.is_none() {
            match new_watcher(false) {
                Ok(watcher) => self.files = Some(watcher),
                Err(err) => return vec![Some(format!("filesystem watch unavailable: {err}")); checkouts.len()],
            }
        }
        if self.metadata.is_none()
            && let Ok(watcher) = new_watcher(true)
        {
            self.metadata = Some(watcher);
        }

        let mut targets = HashMap::<PathBuf, (RecursiveMode, Vec<usize>)>::new();
        let layouts: Vec<_> = checkouts.iter().map(|checkout| checkout_layout(&checkout.id.0)).collect();
        {
            let mut intake = intake.lock().unwrap();
            for (signal, layout) in intake.signals.iter_mut().zip(&layouts) {
                if let Ok(layout) = layout {
                    signal.layout.clone_from(layout);
                }
            }
        }
        let mut metadata_errors = vec![None; checkouts.len()];
        for (i, layout) in layouts.into_iter().enumerate() {
            if !self.file_ready[i] {
                self.watch_dirs(i, &checkouts[i], &checkouts[i].id.0);
                self.file_ready[i] = self.file_errors[i].is_none();
            }
            let Ok(Some(layout)) = layout else { continue };
            for dir in [&layout.git_dir, &layout.common_dir] {
                targets.entry(dir.clone()).or_insert_with(|| (RecursiveMode::NonRecursive, Vec::new())).1.push(i);
            }
            for dir in [layout.common_dir.join("refs"), layout.common_dir.join("reftable")] {
                if dir.is_dir() {
                    targets.entry(dir).or_insert_with(|| (RecursiveMode::Recursive, Vec::new())).1.push(i);
                }
            }
        }
        if let Some(watcher) = self.metadata.as_mut() {
            self.registered.retain(|path| {
                if targets.contains_key(path) {
                    true
                } else {
                    let _ = watcher.unwatch(path);
                    false
                }
            });
            for (path, (mode, owners)) in targets {
                if !self.registered.contains(&path) {
                    match watcher.watch(&path, mode) {
                        Ok(()) => {
                            self.registered.insert(path);
                        }
                        Err(err) => {
                            for owner in owners {
                                metadata_errors[owner] = Some(format!("Git metadata watch unavailable: {err}"));
                            }
                        }
                    }
                }
            }
        } else {
            for (_, (_, owners)) in targets {
                for owner in owners {
                    metadata_errors[owner] = Some("Git metadata watch unavailable".into());
                }
            }
        }
        metadata_errors
    }

    fn watch_dirs(&mut self, i: usize, checkout: &Checkout, start: &Path) {
        let Some(watcher) = self.files.as_mut() else { return };
        let result = if self.per_dir {
            checkout.ignore.watch_dirs(start).iter().try_for_each(|dir| watcher.watch(dir, RecursiveMode::NonRecursive))
        } else {
            watcher.watch(start, RecursiveMode::Recursive)
        };
        self.file_errors[i] = result.err().map(|err| format!("filesystem watch unavailable: {err}"));
        if self.file_errors[i].is_some() {
            self.file_ready[i] = false;
        }
    }
}

struct Verified {
    git: GitState,
    context: CheckoutContext,
}

struct Checkout {
    id: CheckoutId,
    excludes: Vec<PathBuf>,
    ignore: GitignoreSet,
    verified: Option<Verified>,
    gap: Option<CoverageGap>,
    samples: HashMap<PathBuf, PathSample>,
    journal: Option<Journal>,
    notice: Option<String>,
}

impl Checkout {
    fn open(
        root: PathBuf,
        excludes: Vec<PathBuf>,
        state_dir: &Path,
        observer: Uuid,
        tx: &SyncSender<Msg>,
        failures: &mut Vec<String>,
    ) -> Self {
        let id = CheckoutId(root);
        let journal = match Journal::open(state_dir, &id, observer, Utc::now()) {
            Ok(journal) => Some(journal),
            Err(err) => {
                report_recording_error(&id, &err, failures, tx);
                None
            }
        };
        let ignore = GitignoreSet::build(&id.0, excludes.clone());
        Self { id, excludes, ignore, verified: None, gap: None, samples: HashMap::new(), journal, notice: None }
    }

    fn rel(&self, path: &Path) -> PathBuf {
        path.strip_prefix(&self.id.0).expect("receipt belongs to checkout").to_path_buf()
    }

    fn accepts(&self, path: &Path) -> bool {
        let is_dir = fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
            || self.samples.get(path.strip_prefix(&self.id.0).unwrap_or(path)).is_some_and(|sample| {
                matches!(sample.presence, PathPresence::Present { kind: PathKind::Directory | PathKind::Gitlink, .. })
            });
        !self.ignore.is_ignored(path, is_dir)
    }

    fn open_gap(&mut self, at: Ts, why: &str, batch: &mut ObservationBatch) {
        if self.gap.is_none() {
            let start = self.verified.as_ref().map_or(at, |last| last.context.last_observed.min(at));
            let gap = CoverageGap { checkout: self.id.clone(), start, end: None, reason: why.to_owned() };
            batch.gaps.push(gap.clone());
            self.gap = Some(gap);
        }
    }

    fn new_interval(
        &mut self,
        state: GitState,
        start: Ts,
        end: Ts,
        reason: TransitionReason,
        ids: &mut Ids,
        batch: &mut ObservationBatch,
    ) {
        let id = ids.context();
        let old = self.verified.as_ref().map(|last| &last.context);
        let earliest =
            self.gap.as_ref().map(|gap| gap.start).or_else(|| old.map(|ctx| ctx.last_observed)).unwrap_or(start);
        if let Some(mut gap) = self.gap.take() {
            gap.end = Some(start.max(gap.start));
            batch.gaps.push(gap);
        }
        let context = CheckoutContext {
            id,
            checkout: self.id.clone(),
            head: state.head.clone(),
            first_observed: start,
            last_observed: end,
        };
        batch.transitions.push(CheckoutTransition {
            checkout: self.id.clone(),
            from: old.map(|ctx| ctx.id),
            to: Some(id),
            earliest: earliest.min(start),
            latest: start,
            reason,
        });
        self.verified = Some(Verified { git: state, context });
        self.samples.clear();
    }

    fn journal(
        &mut self,
        f: impl FnOnce(&mut Journal) -> Result<(), String>,
        failures: &mut Vec<String>,
        tx: &SyncSender<Msg>,
    ) {
        if let Some(writer) = self.journal.as_mut()
            && let Err(err) = f(writer)
        {
            self.journal = None;
            report_recording_error(&self.id, &err, failures, tx);
        }
    }
}

fn report_recording_error(id: &CheckoutId, err: &str, failures: &mut Vec<String>, tx: &SyncSender<Msg>) {
    let text = format!("{err} (checkout {})", id.0.display());
    let _ = tx.send(Msg::Notice(text.clone()));
    failures.push(text);
}

struct Ids {
    observer: Uuid,
    seq: u64,
    interval: u64,
}

impl Ids {
    fn context(&mut self) -> ContextId {
        self.interval += 1;
        ContextId { observer: self.observer, sequence: self.interval }
    }

    fn sample(&mut self) -> SampleId {
        self.seq += 1;
        SampleId { observer: self.observer, seq: self.seq }
    }
}

#[derive(Clone, Copy)]
struct CapturedEndpoint {
    before: Option<(SampleId, Ts)>,
    after: Option<(SampleId, Ts)>,
    presence: PathPresence,
}

struct Round {
    batch: ObservationBatch,
    captured: HashMap<PathBuf, CapturedEndpoint>,
    changed_during_capture: HashSet<PathBuf>,
    notice: Option<String>,
    pending_loss: bool,
}

fn capture_paths(
    checkout: &Checkout,
    state: &GitState,
    requested: &BTreeSet<PathBuf>,
    reseed: bool,
) -> (BTreeSet<PathBuf>, HashSet<PathBuf>, bool) {
    let mut paths = requested.clone();
    let mut gitlinks = HashSet::new();
    if reseed || !requested.is_empty() {
        for (rel, gitlink) in state.entries() {
            if gitlink || reseed {
                let abs = checkout.id.0.join(rel);
                if checkout.excludes.iter().any(|p| abs.starts_with(p))
                    || rel.components().any(|part| part.as_os_str() == ".git")
                {
                    continue;
                }
                if gitlink {
                    gitlinks.insert(rel.to_path_buf());
                }
                if reseed {
                    paths.insert(rel.to_path_buf());
                }
            }
        }
    }
    let mut excludes = checkout.excludes.clone();
    excludes.extend(gitlinks.iter().map(|path| checkout.id.0.join(path)));
    let mut walk_error = false;
    let mut add_walk = |start: &Path| {
        for entry in snapshot::project_walker(start, excludes.clone()) {
            match entry {
                Ok(entry) if entry.error().is_none() => {
                    if let Ok(rel) = entry.path().strip_prefix(&checkout.id.0)
                        && !rel.as_os_str().is_empty()
                    {
                        paths.insert(rel.to_path_buf());
                    }
                }
                Ok(_) | Err(_) => walk_error = true,
            }
        }
    };
    if reseed {
        add_walk(&checkout.id.0);
        // A previously known file that vanished after a reset still has an
        // independently observed absence, without inventing an author or edit.
        paths.extend(
            checkout
                .samples
                .keys()
                .filter(|rel| !matches!(checkout.samples[*rel].presence, PathPresence::Absent))
                .cloned(),
        );
    } else {
        for rel in requested {
            let abs = checkout.id.0.join(rel);
            if !gitlinks.contains(rel) && fs::symlink_metadata(&abs).is_ok_and(|meta| meta.is_dir()) {
                let known_directory = checkout.samples.get(rel).is_some_and(|sample| {
                    matches!(sample.presence, PathPresence::Present { kind: PathKind::Directory, .. })
                });
                if !known_directory {
                    add_walk(&abs);
                }
            }
        }
        for rel in requested {
            if checkout.samples.get(rel).is_some_and(|sample| {
                matches!(sample.presence, PathPresence::Present { kind: PathKind::Directory, .. })
            }) && !fs::symlink_metadata(checkout.id.0.join(rel)).is_ok_and(|meta| meta.is_dir())
            {
                paths.extend(checkout.samples.keys().filter(|old| old.starts_with(rel)).cloned());
            }
        }
    }
    (paths, gitlinks, walk_error)
}

#[allow(clippy::too_many_arguments)]
fn capture_round(
    i: usize,
    checkout: &mut Checkout,
    requested: &BTreeSet<PathBuf>,
    invalidation: Invalidation,
    watch_error: Option<String>,
    drained_sequence: u64,
    intake: &SharedIntake,
    ids: &mut Ids,
) -> Round {
    let mut round = Round {
        batch: ObservationBatch::new(checkout.id.clone(), invalidation.generation),
        captured: HashMap::new(),
        changed_during_capture: HashSet::new(),
        notice: invalidation.loss.clone(),
        pending_loss: false,
    };
    let now = Utc::now();
    let watch_lost = watch_error.is_some();
    if let Some(why) = invalidation.loss.as_deref().or(watch_error.as_deref()) {
        checkout.open_gap(now, why, &mut round.batch);
        round.notice = Some(why.to_owned());
    }
    let pre = GitState::probe(&checkout.id.0);
    let start = Utc::now();
    let mut transition = match &pre {
        Ok(state) => match &checkout.verified {
            None => Some(TransitionReason::RecordingStarted),
            Some(old) => old
                .git
                .transition_to(state)
                .or_else(|| (checkout.gap.is_some() || invalidation.hint).then_some(TransitionReason::ObservationLost)),
        },
        Err(_) => None,
    };
    if invalidation.hint && transition == Some(TransitionReason::ObservationLost) {
        checkout.open_gap(start, "Git state invalidated between observations", &mut round.batch);
    }
    let reseed = transition.is_some();
    let mut samples = Vec::new();
    let mut failed = None;
    if let Ok(state) = &pre {
        // Do not walk the whole checkout again on every lock/error tick. A single
        // successful verification after recovery will establish the new baseline.
        let (paths, gitlinks, walk_error) = capture_paths(checkout, state, requested, reseed && !watch_lost);
        if walk_error {
            failed = Some("checkout could not be completely walked".to_owned());
        }
        for rel in paths {
            let observed = snapshot::capture(&checkout.id.0, &rel, gitlinks.contains(&rel));
            if observed.content == ContentState::Unavailable(ContentUnavailable::Unstable) {
                failed = Some("working path changed during capture".into());
            }
            samples.push((rel, Utc::now(), observed));
        }
    } else if let Err(why) = &pre {
        failed = Some(why.clone());
        // Even a Git lock must not erase accepted callbacks. Any bytes captured
        // here are useful only as explicitly context-uncertain local evidence.
        for rel in requested {
            let observed = snapshot::capture(&checkout.id.0, rel, false);
            samples.push((rel.clone(), Utc::now(), observed));
        }
    }
    if let Ok(before) = &pre {
        match GitState::probe(&checkout.id.0) {
            Ok(after) if &after == before => {}
            Ok(_) => failed = Some("Git state changed during capture".into()),
            Err(why) => failed = Some(why),
        }
    }
    let end = Utc::now();
    {
        let mut intake = intake.lock().unwrap();
        let signal = &mut intake.signals[i];
        // An index or ref-storage notification during capture (e.g. a stat-cache refresh)
        // is covered by the equal pre/post semantic probes above. Only a HEAD boundary or
        // lost watcher events between those probes can hide an unobserved switch.
        if signal.boundary != invalidation.boundary {
            failed.get_or_insert_with(|| "Git metadata changed during capture".into());
            round.pending_loss = true;
        }
        round.batch.generation = signal.generation;
        if failed.is_none()
            && !watch_lost
            && let Ok(state) = &pre
        {
            signal.active_ref = match &state.head {
                HeadState::Symbolic { full_ref, .. } => Some(PathBuf::from(full_ref)),
                _ => None,
            };
        }
        for rel in requested {
            if intake.latest.get(&checkout.id.0.join(rel)).is_some_and(|seq| *seq > drained_sequence) {
                round.changed_during_capture.insert(rel.clone());
            }
        }
    }
    if let Some(why) = failed {
        checkout.open_gap(start, &why, &mut round.batch);
        if !round.pending_loss {
            round.notice.get_or_insert(why);
        }
    }
    let context = if checkout.gap.is_some() && watch_lost
        || pre.is_err()
        || round.pending_loss
        || (checkout.gap.as_ref().is_some_and(|gap| gap.end.is_none()) && round.notice.is_some() && !reseed)
    {
        EventContext::Uncertain
    } else if let Ok(state) = pre {
        // Failed captures cannot establish a watermark even when they found a
        // candidate transition in the pre-probe.
        if failed_capture(&round, &samples, checkout, reseed, watch_lost) {
            EventContext::Uncertain
        } else {
            if let Some(reason) = transition.take() {
                checkout.new_interval(state, start, end, reason, ids, &mut round.batch);
            }
            let verified = checkout.verified.as_mut().expect("stable reconciliation has a context");
            verified.context.last_observed = end.max(verified.context.last_observed);
            round.batch.watermark = Some(verified.context.last_observed);
            round.batch.contexts.push(verified.context.clone());
            EventContext::Observed(verified.context.id)
        }
    } else {
        EventContext::Uncertain
    };
    for (rel, at, captured) in samples {
        let prior = checkout
            .samples
            .get(&rel)
            .filter(|old| old.context == context && matches!(context, EventContext::Observed(_)));
        let before = prior.map(|old| (old.id, old.at));
        let presence = captured.presence;
        let after = if prior.is_some_and(|old| old.presence == presence && old.content == captured.content) {
            None
        } else {
            let id = ids.sample();
            let sample = PathSample {
                id,
                checkout: checkout.id.clone(),
                rel: rel.clone(),
                at,
                context,
                presence,
                content: captured.content,
            };
            if matches!(context, EventContext::Observed(_)) {
                checkout.samples.insert(rel.clone(), sample.clone());
            }
            round.batch.samples.push(sample);
            Some((id, at))
        };
        if requested.contains(&rel) {
            round.captured.insert(rel, CapturedEndpoint { before, after, presence });
        }
    }
    round
}

fn failed_capture(
    round: &Round,
    samples: &[(PathBuf, Ts, CapturedPath)],
    checkout: &Checkout,
    reseed: bool,
    watch_lost: bool,
) -> bool {
    watch_lost
        || round.pending_loss
        || samples.iter().any(|(_, _, fact)| fact.content == ContentState::Unavailable(ContentUnavailable::Unstable))
        || checkout.gap.is_some() && !reseed
}

fn endpoint(
    checkout: &Checkout,
    round: &Round,
    bind: Binding,
    path: &Path,
    kind: FsKind,
    at: Ts,
    latest: bool,
) -> (RenameEndpoint, EventContext, Option<Ts>) {
    let rel = checkout.rel(path);
    let context = if let Some(ctx) = round.batch.contexts.last() {
        if ctx.first_observed <= at && at <= ctx.last_observed && bind.generation <= round.batch.generation {
            EventContext::Observed(ctx.id)
        } else if round
            .batch
            .transitions
            .iter()
            .any(|transition| transition.reason != TransitionReason::RecordingStarted)
        {
            EventContext::Uncertain
        } else {
            EventContext::Unknown
        }
    } else {
        EventContext::Uncertain
    };
    let captured = round.captured.get(&rel).filter(|_| latest && !round.changed_during_capture.contains(&rel));
    let before = captured
        .and_then(|capture| capture.before.filter(|(_, time)| *time < at))
        .map(|(id, _)| id)
        .filter(|_| matches!(context, EventContext::Observed(_)));
    let after = captured
        .filter(|capture| match kind {
            FsKind::Removed => capture.presence == PathPresence::Absent,
            FsKind::Created => !matches!(capture.presence, PathPresence::Absent),
            FsKind::Modified => !matches!(capture.presence, PathPresence::Absent),
        })
        .and_then(|capture| capture.after.filter(|(_, time)| *time >= at));
    let (after, captured_at) = after.map_or((None, None), |(id, time)| (Some(id), Some(time)));
    (RenameEndpoint { checkout: checkout.id.clone(), rel, before, after }, context, captured_at)
}

fn attach_observations(checkouts: &[Checkout], rounds: &mut [Option<Round>], receipts: Vec<Receipt>, ids: &mut Ids) {
    let mut latest = HashMap::<&Path, usize>::new();
    for (seq, receipt) in receipts.iter().enumerate() {
        latest.insert(&receipt.raw.path, seq);
        if let Some(to) = &receipt.raw.rename {
            latest.insert(to, seq);
        }
    }
    let mut observations = Vec::with_capacity(receipts.len());
    for (seq, receipt) in receipts.iter().enumerate() {
        let path = &receipt.raw.path;
        let at = receipt.raw.at;
        let source = receipt.from.map(|bind| {
            endpoint(
                &checkouts[bind.root],
                rounds[bind.root].as_ref().unwrap(),
                bind,
                path,
                receipt.raw.kind,
                at,
                latest[path.as_path()] == seq,
            )
        });
        let dest = receipt.to.zip(receipt.raw.rename.as_deref()).map(|(bind, to)| {
            endpoint(
                &checkouts[bind.root],
                rounds[bind.root].as_ref().unwrap(),
                bind,
                to,
                FsKind::Created,
                at,
                latest[to] == seq,
            )
        });
        let (binding, raw, endpoint, context, captured_at, rename) = match (source, dest) {
            (Some((from, context, captured_at)), Some((to, dest_context, _))) => {
                let ctx = if dest_context == EventContext::Uncertain { EventContext::Uncertain } else { context };
                (
                    receipt.from.unwrap(),
                    receipt.raw.clone(),
                    from.clone(),
                    ctx,
                    captured_at,
                    Some(RenamePair { from, to }),
                )
            }
            (Some((from, context, captured_at)), None) => {
                let mut raw = receipt.raw.clone();
                raw.rename = None;
                (receipt.from.unwrap(), raw, from, context, captured_at, None)
            }
            (None, Some((to, context, captured_at))) => {
                let binding = receipt.to.unwrap();
                let raw = RawFs {
                    path: receipt.raw.rename.clone().unwrap(),
                    kind: FsKind::Created,
                    at,
                    generation: binding.generation,
                    rename: None,
                };
                (binding, raw, to, context, captured_at, None)
            }
            (None, None) => continue,
        };
        let stamp = ids.sample();
        let attribution = if context == EventContext::Uncertain {
            AttributionEvidence::TransitionUncertain
        } else if endpoint.after.is_none() {
            AttributionEvidence::PossibleDuplicate
        } else {
            AttributionEvidence::Unattributed
        };
        observations.push((
            binding.root,
            ObservedFs {
                raw,
                context,
                before: endpoint.before,
                after: endpoint.after,
                evidence: ObservationEvidence {
                    observer: stamp.observer,
                    seq: stamp.seq,
                    received_at: at,
                    captured_at,
                    attribution,
                },
                rename,
            },
        ));
    }
    for (root, observed) in observations {
        rounds[root].as_mut().unwrap().batch.observed.push(observed);
    }
}

fn run(
    roots: Vec<(PathBuf, Vec<PathBuf>)>,
    state_dir: &Path,
    tx: &SyncSender<Msg>,
    commands: Receiver<ObserverCommand>,
    intake: SharedIntake,
) -> Result<(), String> {
    let mut ids = Ids { observer: Uuid::new_v4(), seq: 0, interval: 0 };
    let mut failures = Vec::new();
    let mut checkouts: Vec<_> = roots
        .into_iter()
        .map(|(root, excludes)| Checkout::open(root, excludes, state_dir, ids.observer, tx, &mut failures))
        .collect();
    let (wake, wake_rx) = mpsc::sync_channel(1);
    let mut watches = Watches::new(checkouts.len());
    let mut metadata_errors = vec![None; checkouts.len()];
    let mut stop = false;
    let mut stopped = false;
    let mut flush = false;
    let mut deadline = Instant::now();
    loop {
        for command in commands.try_iter() {
            match command {
                ObserverCommand::StopIntake => stop = true,
                ObserverCommand::FlushAndStop => {
                    stop = true;
                    flush = true;
                }
                ObserverCommand::PersistWatch(record) => {
                    if let Some(checkout) = checkouts.iter_mut().find(|c| c.id == record.checkout) {
                        checkout.journal(|writer| writer.watch(&record), &mut failures, tx);
                    }
                }
                ObserverCommand::DiscardWatch { checkout, evidence } => {
                    if let Some(checkout) = checkouts.iter_mut().find(|c| c.id == checkout) {
                        checkout.journal(|writer| writer.discard(evidence), &mut failures, tx);
                    }
                }
            }
        }
        if stop && !stopped {
            intake.lock().unwrap().accepting = false;
            // Dropping watcher handles cannot race a still-accepted receipt.
            watches.files = None;
            watches.metadata = None;
        }
        let periodic = !stop && Instant::now() >= deadline;
        if periodic {
            metadata_errors = watches.ensure(&checkouts, &intake, &wake);
            deadline = Instant::now() + RECONCILE_EVERY;
        }
        let (mut receipts, invalidations, drained_sequence) = {
            let mut intake = intake.lock().unwrap();
            let receipts = std::mem::take(&mut intake.pending);
            intake.latest.clear();
            let signals: Vec<_> = intake.signals.iter_mut().map(Signal::take).collect();
            (receipts, signals, intake.file_sequence)
        };
        let mut requested = vec![BTreeSet::new(); checkouts.len()];
        for receipt in &mut receipts {
            let mut accept = |binding: &mut Option<Binding>, path: &Path, kind: FsKind| {
                let Some(owner) = *binding else { return };
                let checkout = &mut checkouts[owner.root];
                if path.file_name() == Some(OsStr::new(".gitignore")) {
                    checkout.ignore = GitignoreSet::build(&checkout.id.0, checkout.excludes.clone());
                    if watches.per_dir && !stop {
                        watches.watch_dirs(owner.root, checkout, &checkout.id.0);
                    }
                }
                if !checkout.accepts(path) {
                    *binding = None;
                    return;
                }
                requested[owner.root].insert(checkout.rel(path));
                if watches.per_dir
                    && !stop
                    && kind == FsKind::Created
                    && fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
                {
                    watches.watch_dirs(owner.root, checkout, path);
                }
            };
            accept(&mut receipt.from, &receipt.raw.path, receipt.raw.kind);
            if let Some(to) = &receipt.raw.rename {
                accept(&mut receipt.to, to, FsKind::Created);
            }
        }
        let mut rounds: Vec<_> = invalidations
            .into_iter()
            .enumerate()
            .map(|(i, signal)| {
                (periodic || !requested[i].is_empty() || signal.hint || signal.loss.is_some()).then(|| {
                    let error = metadata_errors[i].clone().or_else(|| watches.file_errors[i].clone());
                    capture_round(
                        i,
                        &mut checkouts[i],
                        &requested[i],
                        signal,
                        error,
                        drained_sequence,
                        &intake,
                        &mut ids,
                    )
                })
            })
            .collect();
        attach_observations(&checkouts, &mut rounds, receipts.into(), &mut ids);
        // Publish all sample/context facts first so an explicit cross-checkout pair can
        // reference both endpoints before the attributor sees the source receipt.
        let mut delivery = Vec::new();
        for (checkout, round) in checkouts.iter_mut().zip(rounds) {
            let Some(mut round) = round else { continue };
            if round.notice != checkout.notice {
                if let Some(notice) = &round.notice {
                    tx.send(Msg::Notice(format!("{notice} (checkout {})", checkout.id.0.display())))
                        .map_err(|_| "observer UI disconnected")?;
                }
                checkout.notice = round.notice;
            }
            checkout.journal(|writer| writer.batch(&round.batch), &mut failures, tx);
            if !round.batch.observed.is_empty() {
                let mut claims = ObservationBatch::new(round.batch.checkout.clone(), round.batch.generation);
                claims.observed = std::mem::take(&mut round.batch.observed);
                delivery.push(claims);
            }
            tx.send(Msg::Observation(round.batch)).map_err(|_| "observer UI disconnected")?;
        }
        for batch in delivery {
            tx.send(Msg::Observation(batch)).map_err(|_| "observer UI disconnected")?;
        }
        if stop && !stopped {
            tx.send(Msg::ObserverStopped).map_err(|_| "observer UI disconnected")?;
            stopped = true;
        }
        if flush {
            for checkout in &mut checkouts {
                if let Some(mut journal) = checkout.journal.take()
                    && let Err(err) = journal.end(Utc::now())
                {
                    // Errors during final flush are reported after terminal restoration.
                    failures.push(format!("{}: {err}", checkout.id.0.display()));
                }
            }
            return if failures.is_empty() { Ok(()) } else { Err(failures.join("; ")) };
        }
        // A dropped owner should not leave watchers and a recorder alive forever.
        match commands.recv_timeout(Duration::ZERO) {
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("observer owner disconnected before flush".into()),
            Ok(command) => match command {
                ObserverCommand::StopIntake => stop = true,
                ObserverCommand::FlushAndStop => {
                    stop = true;
                    flush = true;
                }
                ObserverCommand::PersistWatch(record) => {
                    if let Some(checkout) = checkouts.iter_mut().find(|c| c.id == record.checkout) {
                        checkout.journal(|writer| writer.watch(&record), &mut failures, tx);
                    }
                }
                ObserverCommand::DiscardWatch { checkout, evidence } => {
                    if let Some(checkout) = checkouts.iter_mut().find(|c| c.id == checkout) {
                        checkout.journal(|writer| writer.discard(evidence), &mut failures, tx);
                    }
                }
            },
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = wake_rx.recv_timeout(COMMAND_POLL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_never_lazily_fetch_missing_partial_clone_objects() {
        struct Temp<'a>(&'a Path);
        impl Drop for Temp<'_> {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(self.0);
            }
        }
        let base = std::env::temp_dir().join(format!("antty-git-test-lazy-fetch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let _temp = Temp(&base);
        let git = |dir: &Path, args: &[&str]| -> Output {
            let out = Command::new("git")
                .current_dir(dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            out
        };
        let version = git(&base, &["version"]);
        let mut parts = std::str::from_utf8(&version.stdout).unwrap().split_whitespace().nth(2).unwrap().split('.');
        let major = parts.next().unwrap().parse::<u32>().unwrap();
        let minor = parts.next().unwrap().parse::<u32>().unwrap();
        // GIT_NO_LAZY_FETCH exists since Git 2.45; older Git lazily fetches regardless.
        if (major, minor) < (2, 45) {
            return;
        }

        let src = base.join("src");
        git(&base, &["init", "-q", "-b", "main", "src"]);
        fs::write(src.join("f"), "hi\n").unwrap();
        git(&src, &["add", "f"]);
        git(&src, &["commit", "-qm", "a"]);
        git(&src, &["config", "uploadpack.allowFilter", "true"]);
        let blob = git(&src, &["rev-parse", "HEAD:f"]);
        let oid = std::str::from_utf8(&blob.stdout).unwrap().trim();

        let url = format!("file://{}", src.display());
        git(&base, &["clone", "-q", "--no-checkout", "--filter=blob:none", &url, "clone"]);
        let clone = base.join("clone");
        let out = read_git(&clone, &["cat-file", "-e", oid]).unwrap();
        assert!(!out.status.success(), "antty's Git call fetched a missing object");

        let status = Command::new("git")
            .current_dir(&clone)
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["cat-file", "-e", oid])
            .status()
            .unwrap();
        assert!(!status.success(), "the blob is no longer missing");
    }
}
