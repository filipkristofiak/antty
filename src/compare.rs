//! Two-endpoint drift: pinned commits and bounded working-tree captures, compared as typed
//! path variants. Endpoints are resolved once and never refresh; reissue `:compare` to refresh.
//! This is a comparison, not merge-conflict detection.

use std::collections::{BTreeMap, HashMap};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use uuid::Uuid;

use crate::context::{CheckoutId, ContentState, ContentUnavailable, EventContext, HeadState, Oid, PathKind};
use crate::git::{ContentRef, TreeEntry};
use crate::model::{FileEvent, Model, Scope, Ts};
use crate::moves::{FileTarget, MoveLink, MoveProvenance};
use crate::projection::ActivityProjection;

/// Retained bytes per captured working tree; later entries (by raw path) are not captured.
pub const MAX_CAPTURE_BYTES: usize = 64 << 20;

pub const COMPARE_USAGE: &str = "usage: :compare <A> <B>  (each ref:<revision> or work)";

/// One side of `:compare`, as typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointSpec {
    Ref(String),
    Work,
}

impl EndpointSpec {
    /// `work`, `ref:<revision>`, or a bare revision.
    pub fn parse(token: &str) -> Result<Self, String> {
        if token == "work" {
            return Ok(Self::Work);
        }
        let revision = token.strip_prefix("ref:").unwrap_or(token);
        if revision.is_empty() { Err(COMPARE_USAGE.into()) } else { Ok(Self::Ref(revision.into())) }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComparisonEndpoint {
    Commit {
        checkout: CheckoutId,
        label: String,
        commit: Oid,
        tree: Oid,
    },
    /// `context` is the recorded interval covering the whole capture, if one did.
    Capture {
        checkout: CheckoutId,
        id: Uuid,
        started_at: Ts,
        finished_at: Ts,
        context: EventContext,
    },
}

impl ComparisonEndpoint {
    pub fn checkout(&self) -> &CheckoutId {
        match self {
            Self::Commit { checkout, .. } | Self::Capture { checkout, .. } => checkout,
        }
    }

    /// `main @ fd8da43` or `work captured 10:41:02`.
    pub fn label(&self) -> String {
        match self {
            Self::Commit { label, commit, .. } => format!("{label} @ {}", &commit.as_str()[..7]),
            Self::Capture { finished_at, .. } => {
                format!("work captured {}", finished_at.with_timezone(&chrono::Local).format("%H:%M:%S"))
            }
        }
    }
}

/// A bounded observed capture of one working tree, read entry by entry without following
/// symlinks. Not an atomic filesystem snapshot: it is rejected if HEAD, the index or the
/// manifest changed while it was read.
#[derive(Debug)]
pub struct WorkingCapture {
    pub id: Uuid,
    pub checkout: CheckoutId,
    pub started_at: Ts,
    pub finished_at: Ts,
    pub entries: Vec<TreeEntry>,
    /// Retained bytes: a regular file's content or a symlink's target, by path.
    pub bytes: HashMap<PathBuf, Arc<[u8]>>,
    /// Entries listed without their bytes (over 1 MiB, unreadable, or past the aggregate cap).
    pub omitted: usize,
}

impl WorkingCapture {
    /// The captured state of `entry`, for display. Never reads the live path again.
    pub fn content(&self, entry: &TreeEntry) -> ContentState {
        match (&entry.content, self.bytes.get(&entry.rel)) {
            (ContentRef::Capture { .. }, Some(bytes)) if entry.kind == PathKind::Symlink => {
                ContentState::Text(crate::tree::display_name(std::ffi::OsStr::from_bytes(bytes)).into())
            }
            (ContentRef::Capture { .. }, Some(bytes)) => text_state(bytes),
            (ContentRef::Unavailable(reason), _) => ContentState::Unavailable(*reason),
            _ => ContentState::Unavailable(ContentUnavailable::NotCaptured),
        }
    }
}

/// Text when the bytes are UTF-8 without NUL; otherwise binary.
pub fn text_state(bytes: &[u8]) -> ContentState {
    match std::str::from_utf8(bytes) {
        Ok(text) if !bytes.contains(&0) => ContentState::Text(text.into()),
        _ => ContentState::Unavailable(ContentUnavailable::Binary),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriftKind {
    OnlyA,
    OnlyB,
    Content,
    Type,
    Mode,
    /// Git rename detection (commits) or a unique exact-byte match (captures).
    RenameCandidate {
        similarity: u8,
    },
    /// Several byte-identical counterparts: no pairing is chosen.
    AmbiguousRename {
        candidates: usize,
    },
    /// Content could not be compared (not retained, missing object, too large).
    UnknownContent,
}

/// One relation between the typed variants at A and B; a rename candidate pairs two paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathRelation {
    pub a: Option<TreeEntry>,
    pub b: Option<TreeEntry>,
    pub changes: Vec<DriftKind>,
}

impl PathRelation {
    /// The A path, or B's when only B has one.
    pub fn path(&self) -> &Path {
        self.a.as_ref().or(self.b.as_ref()).map_or(Path::new(""), |e| e.rel.as_path())
    }

    /// Paths this relation covers (one, or both sides of a rename candidate).
    pub fn paths(&self) -> Vec<&Path> {
        let mut paths: Vec<&Path> = self.a.iter().chain(self.b.iter()).map(|e| e.rel.as_path()).collect();
        paths.dedup();
        paths
    }
}

#[derive(Debug, Clone)]
pub struct CompareResult {
    pub a: ComparisonEndpoint,
    pub b: ComparisonEndpoint,
    pub relations: Vec<PathRelation>,
    /// Paths identical at both endpoints; not listed.
    pub unchanged: usize,
    /// Captured endpoints keep their bytes here, for content inspection without the live disk.
    pub captures: [Option<Arc<WorkingCapture>>; 2],
    pub trees: [Option<Arc<Vec<TreeEntry>>>; 2],
}

/// Immutable content and the unified patch constructed from that content on the worker.
#[derive(Debug, Clone)]
pub struct PairContent {
    pub sides: [Arc<ContentState>; 2],
    pub patch: Option<String>,
    pub patch_note: &'static str,
}

impl PairContent {
    pub(crate) fn new(row: &PathRelation, sides: [Arc<ContentState>; 2]) -> Self {
        let text_sides = row.a.iter().chain(row.b.iter()).all(|entry| entry.kind == PathKind::Regular);
        let (patch, patch_note) = match (text_sides, sides[0].patch_text(), sides[1].patch_text()) {
            (true, Some(a), Some(b)) if a != b => {
                let path = |entry: Option<&TreeEntry>| {
                    entry.map_or_else(|| "/dev/null".into(), |e| crate::tree::display_name(e.rel.as_os_str()))
                };
                let diff = crate::snapshot::unified(a, b);
                (Some(format!("--- {}\n+++ {}\n{diff}", path(row.a.as_ref()), path(row.b.as_ref()))), "")
            }
            (true, Some(_), Some(_)) => (None, "No text changes"),
            _ => (None, "No text patch for these variants"),
        };
        Self { sides, patch, patch_note }
    }
}

impl CompareResult {
    pub fn entries(&self, side: usize) -> &[TreeEntry] {
        if let Some(tree) = &self.trees[side] {
            tree
        } else if let Some(capture) = &self.captures[side] {
            &capture.entries
        } else {
            &[]
        }
    }

    pub fn git_moves(&self, root: usize, at: Ts) -> Vec<MoveLink> {
        let (ComparisonEndpoint::Commit { commit: a, .. }, ComparisonEndpoint::Commit { commit: b, .. }) =
            (&self.a, &self.b)
        else {
            return Vec::new();
        };
        self.relations
            .iter()
            .filter_map(|row| {
                let similarity = row.changes.iter().find_map(|change| match change {
                    DriftKind::RenameCandidate { similarity } => Some(*similarity),
                    _ => None,
                })?;
                Some(MoveLink {
                    from: FileTarget::project(root, row.a.as_ref()?.rel.clone()),
                    to: FileTarget::project(root, row.b.as_ref()?.rel.clone()),
                    context: EventContext::Unknown,
                    at,
                    provenance: MoveProvenance::Git { a: a.clone(), b: b.clone(), similarity },
                })
            })
            .collect()
    }
}

/// What the worker learned about a commit-side blob compared against captured bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlobFact {
    Bytes(Arc<[u8]>),
    /// Only the size was read (it could not match, or the blob is over 1 MiB).
    Size(u64),
    /// Missing (e.g. a promisor object that is never fetched) or unreadable.
    Unavailable,
}

/// One endpoint's entries, and its capture when it is a working tree.
pub struct Side<'a> {
    pub entries: &'a [TreeEntry],
    pub capture: Option<&'a WorkingCapture>,
}

enum Ident<'a> {
    Oid(&'a Oid),
    Bytes(&'a [u8]),
    Unknown,
}

fn ident<'a>(side: &Side<'a>, entry: &'a TreeEntry) -> Ident<'a> {
    match &entry.content {
        ContentRef::GitBlob { oid, .. } | ContentRef::Gitlink(oid) => Ident::Oid(oid),
        ContentRef::Capture { rel, .. } => {
            side.capture.and_then(|c| c.bytes.get(rel)).map_or(Ident::Unknown, |b| Ident::Bytes(b))
        }
        _ => Ident::Unknown,
    }
}

fn same(x: Ident, y: Ident, blobs: &HashMap<Oid, BlobFact>) -> Option<bool> {
    match (x, y) {
        (Ident::Oid(a), Ident::Oid(b)) => Some(a == b),
        (Ident::Bytes(a), Ident::Bytes(b)) => Some(a == b),
        (Ident::Oid(oid), Ident::Bytes(bytes)) | (Ident::Bytes(bytes), Ident::Oid(oid)) => match blobs.get(oid) {
            Some(BlobFact::Bytes(blob)) => Some(**blob == *bytes),
            Some(BlobFact::Size(size)) if *size != bytes.len() as u64 => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// Typed differences between two present variants of one path; empty when identical. Two
/// directories never differ here: their children are related on their own.
fn variant_changes(
    a: &Side,
    ea: &TreeEntry,
    b: &Side,
    eb: &TreeEntry,
    blobs: &HashMap<Oid, BlobFact>,
) -> Vec<DriftKind> {
    let mut changes = Vec::new();
    if ea.kind != eb.kind {
        changes.push(DriftKind::Type);
    } else if ea.kind != PathKind::Directory {
        if ea.mode != eb.mode {
            changes.push(DriftKind::Mode);
        }
        match same(ident(a, ea), ident(b, eb), blobs) {
            Some(true) => {}
            Some(false) => changes.push(DriftKind::Content),
            None => changes.push(DriftKind::UnknownContent),
        }
    }
    changes
}

/// How one path's typed variant changed between two endpoints holding at most that entry each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileStatus {
    AbsentBoth,
    Identical,
    Added,
    Deleted,
    /// Content, mode, type or unknown content. No text hunk is not the same as unchanged.
    Changed(Vec<DriftKind>),
    /// A directory at both endpoints: descendants may differ, but no file changed here.
    Directories,
    /// Present in the working tree but outside the bounded capture (ignored, nested, metadata).
    OutsideCapture(&'static str),
}

pub fn file_status(a: &Side, b: &Side, blobs: &HashMap<Oid, BlobFact>) -> FileStatus {
    match (a.entries.first(), b.entries.first()) {
        (None, None) => FileStatus::AbsentBoth,
        (Some(_), None) => FileStatus::Deleted,
        (None, Some(_)) => FileStatus::Added,
        (Some(ea), Some(eb)) if ea.kind == PathKind::Directory && eb.kind == PathKind::Directory => {
            FileStatus::Directories
        }
        (Some(ea), Some(eb)) => {
            let changes = variant_changes(a, ea, b, eb, blobs);
            if changes.is_empty() { FileStatus::Identical } else { FileStatus::Changed(changes) }
        }
    }
}

/// Bytes of `entry` when known: retained capture bytes or a loaded blob. Empty content is no
/// evidence of identity, so it never takes part in exact-byte matching.
fn known_bytes(side: &Side, entry: &TreeEntry, blobs: &HashMap<Oid, BlobFact>) -> Option<Arc<[u8]>> {
    if entry.kind != PathKind::Regular {
        return None;
    }
    let bytes = match &entry.content {
        ContentRef::Capture { rel, .. } => side.capture.and_then(|c| c.bytes.get(rel)).cloned(),
        ContentRef::GitBlob { oid, .. } => match blobs.get(oid) {
            Some(BlobFact::Bytes(bytes)) => Some(bytes.clone()),
            _ => None,
        },
        _ => None,
    }?;
    (!bytes.is_empty()).then_some(bytes)
}

fn raw(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

/// Relate two endpoints path by path. `renames` are Git's candidates between two commits
/// `(from, to, similarity)`; captured endpoints instead propose unique exact-byte matches.
/// A directory whose children changed is not itself a change; a file↔directory relation keeps
/// both variants, and the directory's children are related on their own.
pub fn relate(
    a: &Side,
    b: &Side,
    renames: &[(PathBuf, PathBuf, u8)],
    blobs: &HashMap<Oid, BlobFact>,
) -> (Vec<PathRelation>, usize) {
    fn index<'a>(side: &Side<'a>) -> BTreeMap<&'a Path, &'a TreeEntry> {
        side.entries.iter().map(|e| (e.rel.as_path(), e)).collect()
    }
    let (ia, ib) = (index(a), index(b));
    let mut relations = Vec::new();
    let mut unchanged = 0;
    let mut only_a: Vec<&TreeEntry> = Vec::new();
    for (path, ea) in &ia {
        let Some(eb) = ib.get(path) else {
            if ea.kind != PathKind::Directory {
                only_a.push(ea);
            }
            continue;
        };
        if ea.kind == PathKind::Directory && eb.kind == PathKind::Directory {
            continue;
        }
        let changes = variant_changes(a, ea, b, eb, blobs);
        if changes.is_empty() {
            unchanged += 1;
        } else {
            relations.push(PathRelation { a: Some((*ea).clone()), b: Some((*eb).clone()), changes });
        }
    }
    let mut only_b: Vec<&TreeEntry> = ib
        .iter()
        .filter(|(path, e)| !ia.contains_key(*path) && e.kind != PathKind::Directory)
        .map(|(_, e)| *e)
        .collect();

    let pair = |ea: &TreeEntry, eb: &TreeEntry, similarity: u8| {
        let mut changes = vec![DriftKind::RenameCandidate { similarity }];
        if ea.mode != eb.mode {
            changes.push(DriftKind::Mode);
        }
        if same(ident(a, ea), ident(b, eb), blobs) == Some(false) {
            changes.push(DriftKind::Content);
        }
        PathRelation { a: Some(ea.clone()), b: Some(eb.clone()), changes }
    };
    for (from, to, similarity) in renames {
        let (Some(i), Some(j)) = (only_a.iter().position(|e| e.rel == *from), only_b.iter().position(|e| e.rel == *to))
        else {
            continue;
        };
        relations.push(pair(only_a.remove(i), only_b.remove(j), *similarity));
    }

    let mut ambiguous: HashMap<&Path, usize> = HashMap::new();
    if a.capture.is_some() || b.capture.is_some() {
        type Sides = (Vec<usize>, Vec<usize>);
        let mut groups: HashMap<Arc<[u8]>, Sides> = HashMap::new();
        for (i, e) in only_a.iter().enumerate() {
            if let Some(bytes) = known_bytes(a, e, blobs) {
                groups.entry(bytes).or_default().0.push(i);
            }
        }
        for (j, e) in only_b.iter().enumerate() {
            if let Some(bytes) = known_bytes(b, e, blobs) {
                groups.entry(bytes).or_default().1.push(j);
            }
        }
        let mut paired = (Vec::new(), Vec::new());
        for (xs, ys) in groups.values() {
            match (xs.as_slice(), ys.as_slice()) {
                ([], _) | (_, []) => {}
                ([i], [j]) => {
                    relations.push(pair(only_a[*i], only_b[*j], 100));
                    paired.0.push(*i);
                    paired.1.push(*j);
                }
                _ => {
                    for &i in xs {
                        ambiguous.insert(only_a[i].rel.as_path(), ys.len());
                    }
                    for &j in ys {
                        ambiguous.insert(only_b[j].rel.as_path(), xs.len());
                    }
                }
            }
        }
        let keep = |list: &mut Vec<&TreeEntry>, gone: &[usize]| {
            let mut i = 0;
            list.retain(|_| {
                i += 1;
                !gone.contains(&(i - 1))
            });
        };
        keep(&mut only_a, &paired.0);
        keep(&mut only_b, &paired.1);
    }
    for (side, list, kind) in [(true, &only_a, DriftKind::OnlyA), (false, &only_b, DriftKind::OnlyB)] {
        for e in list.iter() {
            let mut changes = vec![kind];
            if let Some(&candidates) = ambiguous.get(e.rel.as_path()) {
                changes.push(DriftKind::AmbiguousRename { candidates });
            }
            let (ea, eb) = if side { (Some((*e).clone()), None) } else { (None, Some((*e).clone())) };
            relations.push(PathRelation { a: ea, b: eb, changes });
        }
    }
    relations.sort_by(|x, y| raw(x.path()).cmp(raw(y.path())));
    (relations, unchanged)
}

/// Whether `e` was recorded at `endpoint`: under a recorded context whose HEAD was the pinned
/// commit, or inside the capture's own recorded interval and no later than the capture.
pub fn endpoint_admits(model: &Model, endpoint: &ComparisonEndpoint, e: &FileEvent) -> bool {
    let EventContext::Observed(id) = e.context else { return false };
    let Some(context) = model.context_history.contexts.get(&id) else { return false };
    if context.checkout != *endpoint.checkout()
        && model.checkout_root(&context.checkout) != model.checkout_root(endpoint.checkout())
    {
        return false;
    }
    match endpoint {
        ComparisonEndpoint::Commit { commit, .. } => match &context.head {
            HeadState::Symbolic { commit: Some(head), .. } | HeadState::Detached(head) => head == commit,
            _ => false,
        },
        ComparisonEndpoint::Capture { context: captured, finished_at, .. } => {
            *captured == EventContext::Observed(id) && e.end <= *finished_at
        }
    }
}

/// How a recorded event relates to a comparison's endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActivityClass {
    A,
    B,
    Both,
    /// Unknown context, another interval, or after a capture: not the author of this drift.
    Other,
}

/// How `e` relates to the endpoints of `row`: it must touch one of the relation's paths (a rename
/// candidate covers both), and counts for A or B only under that endpoint's recorded context.
pub fn classify(model: &Model, result: &CompareResult, row: &PathRelation, e: &FileEvent) -> ActivityClass {
    if !row.paths().contains(&e.rel.as_path()) {
        return ActivityClass::Other;
    }
    match (endpoint_admits(model, &result.a, e), endpoint_admits(model, &result.b, e)) {
        (true, true) => ActivityClass::Both,
        (true, false) => ActivityClass::A,
        (false, true) => ActivityClass::B,
        (false, false) => ActivityClass::Other,
    }
}

/// Visible recorded events on the relation's paths in the compared checkout, newest first.
pub fn relation_events(
    model: &Model,
    projection: &ActivityProjection,
    root: usize,
    relation: &PathRelation,
) -> Vec<usize> {
    let paths = relation.paths();
    let mut events: Vec<usize> = (0..model.events.len())
        .filter(|&i| {
            let e = &model.events[i];
            e.scope == Scope::Project(root) && paths.contains(&e.rel.as_path()) && projection.visible(model, i)
        })
        .collect();
    events.sort_by_key(|&i| std::cmp::Reverse((model.events[i].end, i)));
    events
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn dir(rel: &str) -> TreeEntry {
        TreeEntry {
            rel: rel.into(),
            kind: PathKind::Directory,
            mode: 0o040000,
            content: ContentRef::Unavailable(ContentUnavailable::NotRegular),
        }
    }

    fn states(relations: &[PathRelation]) -> Vec<(String, Vec<DriftKind>)> {
        relations.iter().map(|r| (r.path().display().to_string(), r.changes.clone())).collect()
    }

    #[test]
    fn typed_relations_keep_both_variants_and_skip_directories() {
        let a = vec![blob("config", 1), blob("same", 2), blob("tool.sh", 3), blob("old", 4), dir("d"), blob("d/x", 5)];
        let mut exec = blob("tool.sh", 3);
        exec.mode = 0o100755;
        let b = vec![
            dir("config"),
            blob("config/settings.toml", 6),
            blob("same", 2),
            exec,
            blob("new", 7),
            dir("d"),
            blob("d/x", 8),
        ];
        let (relations, unchanged) =
            relate(&Side { entries: &a, capture: None }, &Side { entries: &b, capture: None }, &[], &HashMap::new());
        assert_eq!(unchanged, 1);
        assert_eq!(
            states(&relations),
            [
                ("config".into(), vec![DriftKind::Type]),
                ("config/settings.toml".into(), vec![DriftKind::OnlyB]),
                ("d/x".into(), vec![DriftKind::Content]),
                ("new".into(), vec![DriftKind::OnlyB]),
                ("old".into(), vec![DriftKind::OnlyA]),
                ("tool.sh".into(), vec![DriftKind::Mode]),
            ]
        );
        let config = &relations[0];
        assert_eq!(
            (config.a.as_ref().unwrap().kind, config.b.as_ref().unwrap().kind),
            (PathKind::Regular, PathKind::Directory)
        );
    }

    #[test]
    fn git_candidates_pair_paths_and_captures_pair_only_unique_bytes() {
        let a = vec![blob("src/auth.rs", 1)];
        let b = vec![blob("packages/auth/index.rs", 1)];
        let (relations, _) = relate(
            &Side { entries: &a, capture: None },
            &Side { entries: &b, capture: None },
            &[("src/auth.rs".into(), "packages/auth/index.rs".into(), 100)],
            &HashMap::new(),
        );
        assert_eq!(states(&relations), [("src/auth.rs".into(), vec![DriftKind::RenameCandidate { similarity: 100 }])]);
        assert_eq!(relations[0].paths().len(), 2);

        let captured = |rel: &str| TreeEntry {
            rel: rel.into(),
            kind: PathKind::Regular,
            mode: 0o100644,
            content: ContentRef::Capture { id: Uuid::nil(), rel: rel.into() },
        };
        let entries = vec![captured("moved.rs"), captured("dup1"), captured("dup2"), captured("empty")];
        let bytes: HashMap<PathBuf, Arc<[u8]>> =
            [("moved.rs", "unique"), ("dup1", "same"), ("dup2", "same"), ("empty", "")]
                .into_iter()
                .map(|(rel, text)| (PathBuf::from(rel), Arc::from(text.as_bytes())))
                .collect();
        let capture = WorkingCapture {
            id: Uuid::nil(),
            checkout: CheckoutId("/r".into()),
            started_at: chrono::Utc::now(),
            finished_at: chrono::Utc::now(),
            entries: entries.clone(),
            bytes,
            omitted: 0,
        };
        let a = vec![blob("orig.rs", 1), blob("twin", 2), blob("blank", 3)];
        let blobs = HashMap::from([
            (oid(1), BlobFact::Bytes(Arc::from(&b"unique"[..]))),
            (oid(2), BlobFact::Bytes(Arc::from(&b"same"[..]))),
            (oid(3), BlobFact::Bytes(Arc::from(&b""[..]))),
        ]);
        let (relations, _) = relate(
            &Side { entries: &a, capture: None },
            &Side { entries: &entries, capture: Some(&capture) },
            &[],
            &blobs,
        );
        assert_eq!(
            states(&relations),
            [
                ("blank".into(), vec![DriftKind::OnlyA]),
                ("dup1".into(), vec![DriftKind::OnlyB, DriftKind::AmbiguousRename { candidates: 1 }]),
                ("dup2".into(), vec![DriftKind::OnlyB, DriftKind::AmbiguousRename { candidates: 1 }]),
                ("empty".into(), vec![DriftKind::OnlyB]),
                ("orig.rs".into(), vec![DriftKind::RenameCandidate { similarity: 100 }]),
                ("twin".into(), vec![DriftKind::OnlyA, DriftKind::AmbiguousRename { candidates: 2 }]),
            ],
            "duplicate bytes stay ambiguous and empty files are never evidence"
        );
    }

    #[test]
    fn captured_bytes_compare_against_blob_facts_without_guessing() {
        let captured = TreeEntry {
            rel: "a".into(),
            kind: PathKind::Regular,
            mode: 0o100644,
            content: ContentRef::Capture { id: Uuid::nil(), rel: "a".into() },
        };
        let capture = WorkingCapture {
            id: Uuid::nil(),
            checkout: CheckoutId("/r".into()),
            started_at: chrono::Utc::now(),
            finished_at: chrono::Utc::now(),
            entries: vec![captured.clone()],
            bytes: HashMap::from([(PathBuf::from("a"), Arc::from(&b"four"[..]))]),
            omitted: 0,
        };
        let commit = [blob("a", 1)];
        let side_b = Side { entries: std::slice::from_ref(&captured), capture: Some(&capture) };
        let run = |fact: Option<BlobFact>| {
            let blobs: HashMap<Oid, BlobFact> = fact.into_iter().map(|f| (oid(1), f)).collect();
            let (relations, _) = relate(&Side { entries: &commit, capture: None }, &side_b, &[], &blobs);
            relations.first().map(|r| r.changes.clone()).unwrap_or_default()
        };
        assert_eq!(run(Some(BlobFact::Bytes(Arc::from(&b"four"[..])))), []);
        assert_eq!(run(Some(BlobFact::Size(3))), [DriftKind::Content], "a different size is a content change");
        assert_eq!(run(Some(BlobFact::Size(4))), [DriftKind::UnknownContent]);
        assert_eq!(
            run(Some(BlobFact::Unavailable)),
            [DriftKind::UnknownContent],
            "a missing object is unknown, not equal"
        );
        assert_eq!(run(None), [DriftKind::UnknownContent]);
    }
}
