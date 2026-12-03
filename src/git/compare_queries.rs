use super::*;
use crate::compare::{self, BlobFact, ComparisonEndpoint, MAX_CAPTURE_BYTES, Side};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Component;
use std::process::{Child, ChildStdin, ChildStdout};

const COMPARISON_CACHE: usize = 16;
const CAPTURE_CHANGED: &str = "Working tree changed during capture; run :compare again";

#[derive(PartialEq, Eq)]
pub(super) struct CommitPairKey {
    checkout: CheckoutId,
    pins: [(String, Oid); 2],
}

pub(super) fn compare(
    cache: &mut QueryCache,
    checkout: CheckoutId,
    specs: [EndpointSpec; 2],
    nested: &[PathBuf],
    watch: Option<&CaptureWatch>,
) -> Result<Arc<CompareResult>, String> {
    let root = &checkout.0;
    let layout = checkout_layout(root)?;
    // Resolve both mutable names first. Everything below uses only their pinned IDs.
    let mut pins = [None, None];
    for (slot, spec) in pins.iter_mut().zip(specs) {
        if let EndpointSpec::Ref(label) = spec {
            if layout.is_none() {
                return Err("not a Git checkout".into());
            }
            let commit = resolve_commit(root, &label)?;
            *slot = Some((label, commit));
        }
    }
    let key = match &pins {
        [Some(a), Some(b)] => Some(CommitPairKey { checkout: checkout.clone(), pins: [a.clone(), b.clone()] }),
        _ => None,
    };
    if let Some(key) = &key
        && let Some(i) = cache.comparisons.iter().position(|(k, _)| k == key)
    {
        let hit = cache.comparisons.remove(i).unwrap();
        let result = hit.1.clone();
        cache.comparisons.push_back(hit);
        return Ok(result);
    }
    let mut trees = [None, None];
    let mut captures = [None, None];
    let mut endpoint = |i: usize, pin| -> Result<ComparisonEndpoint, String> {
        if let Some((label, commit)) = pin {
            let (tree, entries) =
                load_tree(cache, root, layout.as_ref().expect("commit resolved in a checkout"), &commit)?;
            trees[i] = Some(entries);
            Ok(ComparisonEndpoint::Commit { checkout: checkout.clone(), label, commit, tree })
        } else {
            let capture = capture_worktree(checkout.clone(), nested, watch)?;
            let endpoint = ComparisonEndpoint::Capture {
                checkout: checkout.clone(),
                id: capture.id,
                started_at: capture.started_at,
                finished_at: capture.finished_at,
                context: EventContext::Unknown,
            };
            captures[i] = Some(Arc::new(capture));
            Ok(endpoint)
        }
    };
    let [pa, pb] = pins;
    let a = endpoint(0, pa)?;
    let b = endpoint(1, pb)?;
    let side = |i: usize| Side {
        entries: trees[i]
            .as_deref()
            .map(Vec::as_slice)
            .or_else(|| captures[i].as_deref().map(|c| c.entries.as_slice()))
            .unwrap(),
        capture: captures[i].as_deref(),
    };
    let (sa, sb) = (side(0), side(1));
    let (renames, blobs) = match (&a, &b) {
        (ComparisonEndpoint::Commit { commit: a, .. }, ComparisonEndpoint::Commit { commit: b, .. }) => {
            (if a == b { Vec::new() } else { git_renames(root, a, b)? }, HashMap::new())
        }
        _ => (Vec::new(), comparison_blobs(root, &sa, &sb)?),
    };
    let (relations, unchanged) = compare::relate(&sa, &sb, &renames, &blobs);
    let result = Arc::new(CompareResult { a, b, relations, unchanged, captures, trees });
    if let Some(key) = key {
        if cache.comparisons.len() == COMPARISON_CACHE
            && let Some(i) = cache.comparisons.iter().position(|(_, r)| Arc::strong_count(r) == 1)
        {
            cache.comparisons.remove(i);
        }
        if cache.comparisons.len() < COMPARISON_CACHE {
            cache.comparisons.push_back((key, result.clone()));
        }
    }
    Ok(result)
}

type Rename = (PathBuf, PathBuf, u8);

fn git_renames(root: &Path, a: &Oid, b: &Oid) -> Result<Vec<Rename>, String> {
    let prefix = checkout_prefix(root)?;
    let raw = require_git(
        root,
        &[
            "diff-tree",
            "--no-commit-id",
            "-r",
            "--raw",
            "-z",
            "--no-ext-diff",
            "--no-textconv",
            "--find-renames=50%",
            a.as_str(),
            b.as_str(),
            "--",
        ],
    )?;
    let mut fields = raw.strip_suffix(&[0]).unwrap_or(&raw).split(|b| *b == 0);
    let mut result = Vec::new();
    while let Some(header) = fields.next() {
        if header.is_empty() {
            break;
        }
        let status = header.rsplit(|b| *b == b' ').next().ok_or("malformed Git drift record")?;
        let src = fields.next().ok_or("missing Git drift path")?;
        if let [code @ (b'R' | b'C'), score @ ..] = status {
            let dst = fields.next().ok_or("missing Git rename destination")?;
            if *code != b'R' {
                continue;
            }
            let similarity: u8 = std::str::from_utf8(score)
                .ok()
                .and_then(|s| s.parse().ok())
                .filter(|s| *s <= 100)
                .ok_or("invalid Git rename similarity")?;
            let rel =
                |bytes: &[u8]| Path::new(OsStr::from_bytes(bytes)).strip_prefix(&prefix).ok().map(Path::to_path_buf);
            if let (Some(src), Some(dst)) = (rel(src), rel(dst)) {
                result.push((src, dst, similarity));
            }
        }
    }
    Ok(result)
}

#[derive(PartialEq, Eq)]
pub(super) struct EntryStamp {
    pub(super) kind: PathKind,
    pub(super) mode: u32,
    dev: u64,
    ino: u64,
    pub(super) size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    pub(super) gitlink: Option<Oid>,
}

impl EntryStamp {
    /// Typed, normalized Git mode of an entry read without following it. A directory that the
    /// index records as a gitlink is a gitlink, with the submodule's HEAD when it has one.
    pub(super) fn read(path: &Path, rel: &Path, meta: &fs::Metadata, gitlink: bool) -> Result<Self, String> {
        let (kind, mode) = if meta.is_symlink() {
            (PathKind::Symlink, 0o120000)
        } else if meta.is_file() {
            (PathKind::Regular, if meta.mode() & 0o100 == 0 { 0o100644 } else { 0o100755 })
        } else if meta.is_dir() && gitlink {
            (PathKind::Gitlink, 0o160000)
        } else if meta.is_dir() {
            (PathKind::Directory, 0o040000)
        } else {
            return Err(format!(
                "Working tree manifest unavailable: unsupported entry {}",
                crate::tree::display_name(rel.as_os_str())
            ));
        };
        // `rev-parse` in an uninitialized submodule would discover the parent repository.
        let gitlink = (kind == PathKind::Gitlink && worktree::git_layout(path).is_some())
            .then(|| git_oid(path, &["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"]).ok())
            .flatten();
        Ok(Self {
            kind,
            mode,
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
            gitlink,
        })
    }
}

type Manifest = BTreeMap<PathBuf, EntryStamp>;

pub(super) fn valid_relative(path: &Path) -> bool {
    !path.as_os_str().is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)))
}

/// Why a working-tree path is never captured: it belongs to a nested checkout or submodule, or
/// is Git metadata.
pub(super) fn outside_capture(
    root: &Path,
    rel: &Path,
    nested: &[PathBuf],
    gitlinks: &HashSet<&Path>,
) -> Option<&'static str> {
    if nested.iter().any(|r| r.strip_prefix(root).is_ok_and(|p| rel.starts_with(p))) {
        Some("inside a nested checkout")
    } else if rel.ancestors().skip(1).any(|p| gitlinks.contains(p)) {
        Some("inside a submodule")
    } else if rel.components().any(|c| c.as_os_str() == ".git") {
        Some("Git metadata")
    } else {
        None
    }
}

/// Bytes of a regular file or a symlink's target, read without following symlinks; `None` when
/// the entry is no longer of `kind`.
pub(super) fn read_bytes(root: &Path, rel: &Path, kind: PathKind) -> Option<Result<Vec<u8>, ContentUnavailable>> {
    let sample = snapshot::capture_bytes(root, rel, false, snapshot::MAX_SNAPSHOT_BYTES);
    match sample.presence {
        PathPresence::Present { kind: now, .. } if now == kind => Some(sample.bytes),
        _ if sample.bytes == Err(ContentUnavailable::Unreadable) => Some(sample.bytes),
        _ => None,
    }
}

fn manifest(root: &Path, state: &GitState, nested: &[PathBuf]) -> Result<Manifest, String> {
    let gitlinks: HashSet<&Path> = state.entries().filter_map(|(path, link)| link.then_some(path)).collect();
    let excluded = |rel: &Path| outside_capture(root, rel, nested, &gitlinks).is_some();
    let mut paths = BTreeSet::new();
    let mut insert = |rel: &Path| {
        if valid_relative(rel) && !excluded(rel) {
            paths.extend(rel.ancestors().take_while(|p| !p.as_os_str().is_empty()).map(Path::to_path_buf));
        }
    };
    if state.layout.is_some() {
        for (path, _) in state.entries() {
            insert(path);
        }
        let raw = require_git(root, &["ls-files", "--others", "--exclude-standard", "-z", "--", "."])?;
        for record in raw.split(|b| *b == 0).filter(|part| !part.is_empty()) {
            insert(Path::new(OsStr::from_bytes(record)));
        }
    } else {
        for item in snapshot::project_walker(root, nested.to_vec()) {
            let item = item.map_err(|e| format!("Working tree manifest unavailable: {e}"))?;
            if let Ok(rel) = item.path().strip_prefix(root) {
                insert(rel);
            }
        }
    }
    let mut entries = Manifest::new();
    // BTreeSet<PathBuf> visits a parent before its children. Never probe a child through
    // a missing or non-directory parent, including a tracked file replaced with a symlink.
    for rel in paths {
        if rel.parent().is_some_and(|p| {
            !p.as_os_str().is_empty() && !entries.get(p).is_some_and(|e| e.kind == PathKind::Directory)
        }) {
            continue;
        }
        let path = root.join(&rel);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(format!(
                    "Working tree manifest unavailable at {}: {err}",
                    crate::tree::display_name(rel.as_os_str())
                ));
            }
        };
        let stamp = EntryStamp::read(&path, &rel, &meta, gitlinks.contains(rel.as_path()))?;
        entries.insert(rel, stamp);
    }
    Ok(entries)
}

pub(super) fn capture_worktree(
    checkout: CheckoutId,
    nested: &[PathBuf],
    watch: Option<&CaptureWatch>,
) -> Result<WorkingCapture, String> {
    capture(checkout, nested, watch, || {})
}

fn capture(
    checkout: CheckoutId,
    nested: &[PathBuf],
    watch: Option<&CaptureWatch>,
    during: impl FnOnce(),
) -> Result<WorkingCapture, String> {
    let root = &checkout.0;
    let stamp = || watch.and_then(|watch| watch.stamp(root));
    let watch_before = stamp();
    let started_at = Utc::now();
    let before = GitState::probe(root)?;
    let manifest_before = manifest(root, &before, nested)?;
    let id = Uuid::new_v4();
    let mut bytes = HashMap::new();
    let mut entries = Vec::with_capacity(manifest_before.len());
    let mut ordered: Vec<_> = manifest_before.iter().collect();
    ordered.sort_unstable_by(|(a, _), (b, _)| a.as_os_str().as_bytes().cmp(b.as_os_str().as_bytes()));
    let mut remaining = MAX_CAPTURE_BYTES;
    let mut omitted = 0;
    let mut capped = false;
    during();
    for (rel, entry) in ordered {
        let content = match entry.kind {
            PathKind::Directory => ContentRef::Unavailable(ContentUnavailable::NotRegular),
            PathKind::Gitlink => entry.gitlink.clone().map_or_else(
                || {
                    omitted += 1;
                    ContentRef::Unavailable(ContentUnavailable::NotCaptured)
                },
                ContentRef::Gitlink,
            ),
            PathKind::Regular | PathKind::Symlink => {
                let read = if capped {
                    Err(ContentUnavailable::NotCaptured)
                } else if entry.size > snapshot::MAX_SNAPSHOT_BYTES {
                    Err(ContentUnavailable::TooLarge)
                } else if remaining == 0 || entry.size > remaining as u64 {
                    capped = true;
                    Err(ContentUnavailable::NotCaptured)
                } else {
                    read_bytes(root, rel, entry.kind).ok_or(CAPTURE_CHANGED)?
                };
                match read {
                    Ok(data) if data.len() <= remaining => {
                        remaining -= data.len();
                        bytes.insert(rel.clone(), Arc::from(data));
                        ContentRef::Capture { id, rel: rel.clone() }
                    }
                    Ok(_) => {
                        capped = true;
                        omitted += 1;
                        ContentRef::Unavailable(ContentUnavailable::NotCaptured)
                    }
                    Err(reason) => {
                        omitted += 1;
                        ContentRef::Unavailable(reason)
                    }
                }
            }
        };
        entries.push(TreeEntry { rel: rel.clone(), kind: entry.kind, mode: entry.mode, content });
    }
    let after = GitState::probe(root).map_err(|_| CAPTURE_CHANGED)?;
    if before != after
        || manifest_before != manifest(root, &after, nested).map_err(|_| CAPTURE_CHANGED)?
        || watch_before != stamp()
    {
        return Err(CAPTURE_CHANGED.into());
    }
    Ok(WorkingCapture { id, checkout, started_at, finished_at: Utc::now(), entries, bytes, omitted })
}

/// A bounded, request/response pipe. Only validated OIDs enter stdin; neither refs nor paths do.
struct Batch {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    header: String,
}

impl Batch {
    fn start(root: &Path, mode: &str) -> Result<Self, String> {
        let mut child = git_command(root, &["cat-file", mode])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Git cat-file unavailable: {e}"))?;
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        Ok(Self { child, input, output, header: String::new() })
    }

    fn size(&mut self, oid: &Oid) -> Result<Option<u64>, String> {
        self.header.clear();
        writeln!(self.input, "{}", oid.as_str()).map_err(|e| format!("Git cat-file unavailable: {e}"))?;
        self.output.read_line(&mut self.header).map_err(|e| format!("Git cat-file unavailable: {e}"))?;
        let mut fields = self.header.split_ascii_whitespace();
        if fields.next() != Some(oid.as_str()) {
            return Err("Git cat-file unavailable: no matching object reply".into());
        }
        match fields.next() {
            Some("missing") => Ok(None),
            Some("blob") => fields.next().and_then(|s| s.parse().ok()).map(Some).ok_or("invalid Git blob size".into()),
            _ => Err("Git cat-file unavailable: expected a blob".into()),
        }
    }

    fn bytes(&mut self, oid: &Oid, expected: u64) -> Result<BlobFact, String> {
        if self.size(oid)? != Some(expected) {
            return Err("Git blob disappeared during comparison".into());
        }
        let mut bytes = vec![0; expected as usize];
        let mut separator = [0];
        self.output
            .read_exact(&mut bytes)
            .and_then(|_| self.output.read_exact(&mut separator))
            .map_err(|e| format!("Git blob unavailable: {e}"))?;
        if separator != *b"\n" {
            return Err("invalid Git blob reply".into());
        }
        Ok(BlobFact::Bytes(bytes.into()))
    }
}

impl Drop for Batch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub(super) fn comparison_blobs(root: &Path, a: &Side<'_>, b: &Side<'_>) -> Result<HashMap<Oid, BlobFact>, String> {
    let (commit, capture) = match (a.capture, b.capture) {
        (None, Some(capture)) => (a.entries, capture),
        (Some(capture), None) => (b.entries, capture),
        _ => return Ok(HashMap::new()),
    };
    let captured_paths: HashSet<_> = capture.entries.iter().map(|e| e.rel.as_path()).collect();
    let commit_paths: HashSet<_> = commit.iter().map(|e| e.rel.as_path()).collect();
    let added_sizes: HashSet<u64> = capture
        .entries
        .iter()
        .filter(|e| e.kind == PathKind::Regular && !commit_paths.contains(e.rel.as_path()))
        .filter_map(|e| capture.bytes.get(&e.rel).map(|bytes| bytes.len() as u64))
        .collect();
    let mut candidates: BTreeMap<&Oid, (HashSet<u64>, bool)> = BTreeMap::new();
    for entry in commit {
        let ContentRef::GitBlob { oid, .. } = &entry.content else { continue };
        if let Some(bytes) = capture.bytes.get(&entry.rel) {
            candidates.entry(oid).or_default().0.insert(bytes.len() as u64);
        } else if entry.kind == PathKind::Regular
            && !captured_paths.contains(entry.rel.as_path())
            && !added_sizes.is_empty()
        {
            candidates.entry(oid).or_default().1 = true;
        }
    }
    let mut facts = HashMap::with_capacity(candidates.len());
    if candidates.is_empty() {
        return Ok(facts);
    }
    let mut sizes = Batch::start(root, "--batch-check")?;
    let mut content = None;
    let mut remaining = BLOB_CACHE_BYTES;
    for (oid, (same_path_sizes, rename)) in candidates {
        let fact = match sizes.size(oid)? {
            Some(size)
                if size <= snapshot::MAX_SNAPSHOT_BYTES
                    && size <= remaining as u64
                    && (same_path_sizes.contains(&size) || (rename && added_sizes.contains(&size))) =>
            {
                if content.is_none() {
                    content = Some(Batch::start(root, "--batch")?);
                }
                remaining -= size as usize;
                content.as_mut().unwrap().bytes(oid, size)?
            }
            Some(size) => BlobFact::Size(size),
            None => BlobFact::Unavailable,
        };
        facts.insert(oid.clone(), fact);
    }
    Ok(facts)
}

/// Content of one typed variant: a bounded Git blob or symlink target, retained capture bytes,
/// or why there is none. Never reads the live path.
pub(super) fn entry_content(
    cache: &mut QueryCache,
    entry: Option<&TreeEntry>,
    capture: Option<&WorkingCapture>,
) -> Arc<ContentState> {
    let Some(entry) = entry else { return Arc::new(ContentState::Absent) };
    match &entry.content {
        ContentRef::GitBlob { repo, oid } if entry.kind == PathKind::Symlink => {
            let target = Batch::start(repo, "--batch-check").and_then(|mut batch| batch.size(oid)).and_then(|size| {
                let size = size.ok_or("missing Git symlink target")?;
                if size > snapshot::MAX_SNAPSHOT_BYTES {
                    return Ok(ContentState::Unavailable(ContentUnavailable::TooLarge));
                }
                let BlobFact::Bytes(bytes) = Batch::start(repo, "--batch")?.bytes(oid, size)? else { unreachable!() };
                Ok(ContentState::Text(crate::tree::display_name(OsStr::from_bytes(&bytes)).into()))
            });
            Arc::new(target.unwrap_or(ContentState::Unavailable(ContentUnavailable::Unreadable)))
        }
        ContentRef::GitBlob { .. } => match load_content(cache, &entry.content) {
            Ok(GitAnswer::Content(content)) => content,
            _ => Arc::new(ContentState::Unavailable(ContentUnavailable::Unreadable)),
        },
        ContentRef::Capture { .. } => {
            Arc::new(capture.map_or(ContentState::Unavailable(ContentUnavailable::NotCaptured), |c| c.content(entry)))
        }
        ContentRef::Unavailable(reason) => Arc::new(ContentState::Unavailable(*reason)),
        _ => Arc::new(ContentState::Unavailable(ContentUnavailable::NotRegular)),
    }
}

pub(super) fn inspect_pair(
    cache: &mut QueryCache,
    result: &CompareResult,
    row: usize,
) -> Result<compare::PairContent, String> {
    let relation = result.relations.get(row).ok_or("no comparison row selected")?;
    let a = entry_content(cache, relation.a.as_ref(), result.captures[0].as_deref());
    let b = entry_content(cache, relation.b.as_ref(), result.captures[1].as_deref());
    Ok(compare::PairContent::new(relation, [a, b]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_an_entry_changed_after_initial_manifest() {
        let dir = std::env::temp_dir().join(format!("antty-git-test-mutation-{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let root = dir.canonicalize().unwrap();
        let file = root.join("tracked.txt");
        fs::write(&file, "initial").unwrap();
        let result = capture(CheckoutId(root), &[], None, || fs::write(file, "changed length").unwrap());
        fs::remove_dir_all(dir).unwrap();
        assert_eq!(result.unwrap_err(), CAPTURE_CHANGED);
    }
}
