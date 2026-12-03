//! One path at a time: its variant at HEAD against a bounded capture of just that path, a commit
//! against one of its actual parents, and the commits reachable from one anchor that change it.
//! Every path argument is a literal pathspec after `--`; nothing here writes to the repository.

use super::compare_queries::{
    EntryStamp, comparison_blobs, entry_content, outside_capture, read_bytes, valid_relative,
};
use super::*;
use crate::compare::{self, FileStatus, PairContent, PathRelation, Side};

const FILE_CHANGED: &str = "Checkout changed during capture; retry";
const NOT_GIT: &str = "Not a Git checkout: no HEAD to compare";
/// Commits shown per history page; one more is looked for to offer the next page.
const PAGE: usize = 50;
/// Raw path-history records examined per page before handing back a partial page.
const SCAN_LIMIT: usize = 500;

/// Which two immutable endpoints a file pair compares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilePairSource {
    /// HEAD at the capture's opening probe against the working tree now.
    HeadWork,
    /// `parent` → `commit`; `None` is a verified root commit, compared with absence.
    Commit { commit: Oid, parent: Option<Oid> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileEndpoint {
    /// HEAD as probed when the capture began (unborn: an empty baseline).
    Head(HeadState),
    Work {
        captured_at: Ts,
    },
    Commit(Oid),
    /// Nothing exists before a root commit.
    BeforeRoot,
}

/// One raw path's typed variants at two endpoints, with the content and patch made from them.
#[derive(Debug)]
pub struct FilePair {
    pub rel: PathBuf,
    pub endpoints: [FileEndpoint; 2],
    pub entries: [Option<TreeEntry>; 2],
    pub status: FileStatus,
    pub content: PairContent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileCommit {
    pub oid: Oid,
    pub subject: String,
    /// Committer date; `None` when Git printed none it could parse.
    pub committed: Option<Ts>,
    /// Local branch tips pointing at this commit now; not branches that contain it.
    pub branches: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHistory {
    /// The commit the history is reachable from; `None` for a verified unborn HEAD.
    pub anchor: Option<Oid>,
    /// The live HEAD resolved for this page, when no anchor was supplied.
    pub head: Option<HeadState>,
    pub commits: Vec<FileCommit>,
    pub has_more: bool,
    /// Raw history offset where the next page continues.
    pub next_skip: usize,
}

/// Run Git with one literal pathspec after `--`, regardless of inherited pathspec settings.
fn path_git(root: &Path, args: &[&str], path: &Path) -> Result<Vec<u8>, String> {
    let mut all = Vec::with_capacity(args.len() + 1);
    all.push("--literal-pathspecs");
    all.extend_from_slice(args);
    let out = git_command(root, &all)
        .arg("--")
        .arg(path.as_os_str())
        .output()
        .map_err(|err| format!("Git {} unavailable: {err}", args[0]))?;
    if out.status.success() { Ok(out.stdout) } else { Err(git_error(args[0], &out)) }
}

/// The exact entry at `rel` in `commit`, from a path-limited listing. `Ok(None)` is verified
/// absence; a missing object or failed lookup is an error.
fn commit_entry(
    root: &Path,
    prefix: &Path,
    repo: &Path,
    commit: &Oid,
    rel: &Path,
) -> Result<Option<TreeEntry>, String> {
    let listing = path_git(root, &["ls-tree", "-z", "--full-tree", commit.as_str()], &prefix.join(rel))?;
    Ok(parse_ls_tree(&listing, prefix, repo)?.into_iter().find(|entry| entry.rel == rel))
}

/// Parents in header order, read from the raw commit object (never from simplified history).
pub(super) fn commit_parents(root: &Path, commit: &Oid) -> Result<Vec<Oid>, String> {
    let raw = require_git(root, &["cat-file", "commit", commit.as_str()])?;
    let mut parents = Vec::new();
    for line in raw.split(|b| *b == b'\n') {
        if line.is_empty() {
            break;
        }
        if let Some(oid) = line.strip_prefix(b"parent ") {
            parents.push(std::str::from_utf8(oid).ok().and_then(Oid::parse).ok_or("malformed Git commit parent")?);
        }
    }
    Ok(parents)
}

#[derive(PartialEq, Eq)]
struct PathState {
    /// `(dev, ino)` of every ancestor directory below the root.
    parents: Vec<(u64, u64)>,
    leaf: Option<EntryStamp>,
}

/// The path's entry as a capture would see it: absent behind a missing or non-directory
/// ancestor (symlinks included), never followed.
fn path_state(root: &Path, rel: &Path, gitlinks: &HashSet<&Path>) -> Result<PathState, String> {
    use std::os::unix::fs::MetadataExt;
    let parts: Vec<_> = rel.components().collect();
    let mut path = root.to_path_buf();
    let mut parents = Vec::with_capacity(parts.len().saturating_sub(1));
    for (i, part) in parts.iter().enumerate() {
        path.push(part);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(PathState { parents, leaf: None }),
            Err(err) => {
                return Err(format!(
                    "Working tree unavailable at {}: {err}",
                    crate::tree::display_name(rel.as_os_str())
                ));
            }
        };
        if i + 1 == parts.len() {
            return Ok(PathState { parents, leaf: Some(EntryStamp::read(&path, rel, &meta, gitlinks.contains(rel))?) });
        }
        if !meta.file_type().is_dir() {
            return Ok(PathState { parents, leaf: None });
        }
        parents.push((meta.dev(), meta.ino()));
    }
    Ok(PathState { parents, leaf: None })
}

/// Tracked (itself or below it) or a non-ignored untracked path: what a full capture would list.
fn listed(root: &Path, state: &GitState, rel: &Path) -> Result<bool, String> {
    if state.entries().any(|(path, _)| path.starts_with(rel)) {
        return Ok(true);
    }
    let others = path_git(root, &["ls-files", "--others", "--exclude-standard", "-z"], rel)?;
    Ok(others.split(|b| *b == 0).any(|record| !record.is_empty()))
}

/// A bounded capture of just `rel`, bracketed by HEAD/index, the path's metadata and the
/// observer's receipts. Returns the opening probe (HEAD for side A) with the capture.
fn capture_file(
    checkout: &CheckoutId,
    rel: &Path,
    nested: &[PathBuf],
    watch: Option<&CaptureWatch>,
    during: impl FnOnce(),
) -> Result<(GitState, WorkingCapture, Option<&'static str>), String> {
    let root = &checkout.0;
    if !valid_relative(rel) {
        return Err("not a checkout-relative path".into());
    }
    let stamp = || watch.and_then(|watch| watch.stamp(root));
    let watch_before = stamp();
    let started_at = Utc::now();
    let before = GitState::probe(root)?;
    if before.layout.is_none() {
        return Err(NOT_GIT.into());
    }
    let gitlinks: HashSet<&Path> = before.entries().filter_map(|(path, link)| link.then_some(path)).collect();
    let state = path_state(root, rel, &gitlinks)?;
    let outside = match outside_capture(root, rel, nested, &gitlinks) {
        Some(reason) => Some(reason),
        None if state.leaf.is_some() && !listed(root, &before, rel)? => Some("ignored or excluded"),
        None => None,
    };
    during();
    let id = Uuid::new_v4();
    let mut bytes = HashMap::new();
    let mut entries = Vec::new();
    let mut omitted = 0;
    if let (None, Some(entry)) = (outside, &state.leaf) {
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
                let read = if entry.size > snapshot::MAX_SNAPSHOT_BYTES {
                    Err(ContentUnavailable::TooLarge)
                } else {
                    read_bytes(root, rel, entry.kind).ok_or(FILE_CHANGED)?
                };
                match read {
                    Ok(data) => {
                        bytes.insert(rel.to_path_buf(), Arc::from(data));
                        ContentRef::Capture { id, rel: rel.to_path_buf() }
                    }
                    Err(reason) => {
                        omitted += 1;
                        ContentRef::Unavailable(reason)
                    }
                }
            }
        };
        entries.push(TreeEntry { rel: rel.to_path_buf(), kind: entry.kind, mode: entry.mode, content });
    }
    let after = GitState::probe(root).map_err(|_| FILE_CHANGED)?;
    if before != after
        || state != path_state(root, rel, &gitlinks).map_err(|_| FILE_CHANGED)?
        || watch_before != stamp()
    {
        return Err(FILE_CHANGED.into());
    }
    let capture =
        WorkingCapture { id, checkout: checkout.clone(), started_at, finished_at: Utc::now(), entries, bytes, omitted };
    Ok((before, capture, outside))
}

pub(super) fn inspect_file(
    cache: &mut QueryCache,
    checkout: &CheckoutId,
    rel: &Path,
    source: FilePairSource,
    nested: &[PathBuf],
    watch: Option<&CaptureWatch>,
) -> Result<FilePair, String> {
    inspect(cache, checkout, rel, source, nested, watch, || {})
}

fn inspect(
    cache: &mut QueryCache,
    checkout: &CheckoutId,
    rel: &Path,
    source: FilePairSource,
    nested: &[PathBuf],
    watch: Option<&CaptureWatch>,
    during: impl FnOnce(),
) -> Result<FilePair, String> {
    let root = &checkout.0;
    match source {
        FilePairSource::HeadWork => {
            let (state, capture, outside) = capture_file(checkout, rel, nested, watch, during)?;
            let layout = state.layout.as_ref().expect("Git checkout verified by capture");
            let prefix = checkout_prefix(root)?;
            // The opening probe pinned HEAD; its commit is immutable, so reading it now is exact.
            let head = match &state.head {
                HeadState::Symbolic { commit: Some(commit), .. } | HeadState::Detached(commit) => {
                    commit_entry(root, &prefix, &layout.common_dir, commit, rel)?
                }
                HeadState::Symbolic { commit: None, .. } => None,
                HeadState::NonGit => return Err(NOT_GIT.into()),
            };
            let work = capture.entries.first().cloned();
            let endpoints =
                [FileEndpoint::Head(state.head.clone()), FileEndpoint::Work { captured_at: capture.finished_at }];
            pair(cache, root, rel, endpoints, [head, work], Some(&capture), outside)
        }
        FilePairSource::Commit { commit, parent } => {
            let layout = checkout_layout(root)?.ok_or(NOT_GIT)?;
            let parents = commit_parents(root, &commit)?;
            match &parent {
                None if !parents.is_empty() => return Err("the selected commit has parents; choose one".into()),
                Some(p) if !parents.contains(p) => return Err("not a parent of the selected commit".into()),
                _ => {}
            }
            let prefix = checkout_prefix(root)?;
            let after = commit_entry(root, &prefix, &layout.common_dir, &commit, rel)?;
            let before = match &parent {
                Some(p) => commit_entry(root, &prefix, &layout.common_dir, p, rel).map_err(|why| {
                    format!("Parent {} unavailable (shallow or missing object): {why}", &p.as_str()[..7])
                })?,
                None => None,
            };
            let endpoints =
                [parent.map_or(FileEndpoint::BeforeRoot, FileEndpoint::Commit), FileEndpoint::Commit(commit)];
            pair(cache, root, rel, endpoints, [before, after], None, None)
        }
    }
}

fn pair(
    cache: &mut QueryCache,
    root: &Path,
    rel: &Path,
    endpoints: [FileEndpoint; 2],
    entries: [Option<TreeEntry>; 2],
    capture: Option<&WorkingCapture>,
    outside: Option<&'static str>,
) -> Result<FilePair, String> {
    let a = Side { entries: entries[0].as_slice(), capture: None };
    let b = Side { entries: entries[1].as_slice(), capture };
    let blobs = comparison_blobs(root, &a, &b)?;
    let status = match outside {
        Some(reason) => FileStatus::OutsideCapture(reason),
        None => compare::file_status(&a, &b, &blobs),
    };
    let after = if outside.is_some() {
        Arc::new(ContentState::Unavailable(ContentUnavailable::NotCaptured))
    } else {
        entry_content(cache, entries[1].as_ref(), capture)
    };
    let sides = [entry_content(cache, entries[0].as_ref(), None), after];
    let relation = PathRelation { a: entries[0].clone(), b: entries[1].clone(), changes: Vec::new() };
    let content = PairContent::new(&relation, sides);
    Ok(FilePair { rel: rel.to_path_buf(), endpoints, entries, status, content })
}

/// `count` path-history records from `skip`, reachable from `anchor` only, in topological order.
fn history_records(
    root: &Path,
    rel: &Path,
    anchor: &Oid,
    skip: usize,
    count: usize,
) -> Result<Vec<FileCommit>, String> {
    let (skip, count) = (format!("--skip={skip}"), format!("--max-count={count}"));
    let raw = path_git(
        root,
        &[
            "log",
            "-z",
            "--no-color",
            "--no-show-signature",
            "--no-follow",
            "--clear-decorations",
            "--decorate-refs=refs/heads/",
            "--format=%H%x00%ct%x00%s%x00%D",
            "--full-history",
            "--show-pulls",
            "--topo-order",
            &skip,
            &count,
            "--end-of-options",
            anchor.as_str(),
        ],
        rel,
    )?;
    let mut fields = raw.split(|b| *b == 0);
    let mut records = Vec::new();
    while let Some(oid) = fields.next().filter(|f| !f.is_empty()) {
        let oid = std::str::from_utf8(oid).ok().and_then(Oid::parse).ok_or("malformed Git history record")?;
        let (Some(time), Some(subject), Some(refs)) = (fields.next(), fields.next(), fields.next()) else {
            return Err("malformed Git history record".into());
        };
        let committed =
            std::str::from_utf8(time).ok().and_then(|t| t.parse().ok()).and_then(|secs| Ts::from_timestamp(secs, 0));
        let branches = String::from_utf8_lossy(refs)
            .split(", ")
            .filter(|r| !r.is_empty())
            .map(|r| r.strip_prefix("HEAD -> ").unwrap_or(r).to_owned())
            .filter(|r| r != "HEAD")
            .collect();
        records.push(FileCommit { oid, subject: String::from_utf8_lossy(subject).into_owned(), committed, branches });
    }
    Ok(records)
}

/// The checkout's HEAD now: the review's header names it once a checkout is chosen.
pub fn checkout_head(root: &Path) -> Result<HeadState, String> {
    let layout = checkout_layout(root)?.ok_or(NOT_GIT)?;
    read_head(root, &layout)
}

/// Whether a path-history candidate changes the exact typed entry against an actual parent.
/// Changes only below a directory at that path (on both sides) are not file changes; an
/// unreadable side keeps the commit, since it cannot be shown to be descendant-only.
fn changes_entry(
    root: &Path,
    prefix: &Path,
    repo: &Path,
    rel: &Path,
    commit: &Oid,
    entries: &mut HashMap<Oid, Result<Option<TreeEntry>, String>>,
) -> Result<bool, String> {
    let mut entry =
        |oid: &Oid| entries.entry(oid.clone()).or_insert_with(|| commit_entry(root, prefix, repo, oid, rel)).clone();
    let Ok(own) = entry(commit) else { return Ok(true) };
    let file = |e: &Option<TreeEntry>| e.as_ref().is_some_and(|e| e.kind != PathKind::Directory);
    let parents = commit_parents(root, commit)?;
    if parents.is_empty() {
        return Ok(file(&own));
    }
    for parent in &parents {
        match entry(parent) {
            Err(_) => return Ok(true),
            Ok(before) if before != own && (file(&before) || file(&own)) => return Ok(true),
            Ok(_) => {}
        }
    }
    Ok(false)
}

pub(super) fn file_history(root: &Path, rel: &Path, anchor: Option<Oid>, skip: usize) -> Result<FileHistory, String> {
    if !valid_relative(rel) {
        return Err("not a checkout-relative path".into());
    }
    let layout = checkout_layout(root)?.ok_or(NOT_GIT)?;
    let (anchor, head) = match anchor {
        Some(anchor) => (Some(anchor), None),
        None => {
            let head = read_head(root, &layout)?;
            let commit = match &head {
                HeadState::Symbolic { commit, .. } => commit.clone(),
                HeadState::Detached(commit) => Some(commit.clone()),
                HeadState::NonGit => return Err(NOT_GIT.into()),
            };
            (commit, Some(head))
        }
    };
    let Some(oid) = anchor.clone() else {
        return Ok(FileHistory { anchor, head, commits: Vec::new(), has_more: false, next_skip: skip });
    };
    let prefix = checkout_prefix(root)?;
    let mut entries = HashMap::new();
    let mut commits = Vec::new();
    let mut consumed = 0;
    let mut has_more = false;
    'scan: loop {
        let records = history_records(root, rel, &oid, skip + consumed, PAGE + 1)?;
        let exhausted = records.len() <= PAGE;
        let total = records.len();
        for (i, record) in records.into_iter().enumerate() {
            let accepted = changes_entry(root, &prefix, &layout.common_dir, rel, &record.oid, &mut entries)?;
            if accepted && commits.len() == PAGE {
                has_more = true;
                break 'scan;
            }
            consumed += 1;
            if accepted {
                commits.push(record);
            }
            if consumed >= SCAN_LIMIT {
                has_more = !exhausted || i + 1 < total;
                break 'scan;
            }
        }
        if exhausted {
            break;
        }
    }
    Ok(FileHistory { anchor, head, commits, has_more, next_skip: skip + consumed })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    struct Repo(PathBuf);

    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(dir)
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "init.defaultBranch=main",
                "-c",
                "user.name=antty",
                "-c",
                "user.email=antty@example.invalid",
            ])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    }

    fn repo(name: &str) -> Repo {
        let dir = std::env::temp_dir().join(format!("antty-git-test-file-{name}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let dir = dir.canonicalize().unwrap();
        git(&dir, &["init", "-q"]);
        fs::write(dir.join("a.txt"), "one\n").unwrap();
        fs::write(dir.join("other.txt"), "other\n").unwrap();
        git(&dir, &["add", "-A"]);
        git(&dir, &["commit", "-qm", "A"]);
        Repo(dir)
    }

    #[test]
    fn file_review_capture_rejects_head_drift_during_capture() {
        let repo = repo("drift");
        let checkout = CheckoutId(repo.0.clone());
        fs::write(repo.0.join("a.txt"), "two\n").unwrap();
        let mut cache = QueryCache::default();
        let moved = inspect(&mut cache, &checkout, Path::new("a.txt"), FilePairSource::HeadWork, &[], None, || {
            git(&repo.0, &["commit", "-qam", "B"]);
        });
        assert_eq!(moved.unwrap_err(), FILE_CHANGED);
        let edited = inspect(&mut cache, &checkout, Path::new("a.txt"), FilePairSource::HeadWork, &[], None, || {
            fs::write(repo.0.join("a.txt"), "three, longer\n").unwrap();
        });
        assert_eq!(edited.unwrap_err(), FILE_CHANGED);
        let unrelated = inspect(&mut cache, &checkout, Path::new("a.txt"), FilePairSource::HeadWork, &[], None, || {
            fs::write(repo.0.join("other.txt"), "an unrelated edit\n").unwrap();
        });
        let pair = unrelated.expect("another path's edit does not invalidate this path's capture");
        assert_eq!(pair.status, FileStatus::Changed(vec![compare::DriftKind::Content]));
        assert_eq!(pair.content.sides[1].patch_text(), Some("three, longer\n"));
    }
}
