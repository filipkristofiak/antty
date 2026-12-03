use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::context::{CheckoutId, ContentState, PathKind};
use crate::git::TreeEntry;
use crate::model::{EventDetail, FileEvent, FsChange, Model, ParticipantId, ParticipantKind, Scope};
use crate::projection::ActivityProjection;

/// Which FILES grouping a file row belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FileOwner {
    Merged,
    Checkout(CheckoutId),
}

/// Row identity that survives rebuilds. FILES rows are typed raw paths, never parsed from
/// display text; a checkout wrapper is its owner with an empty path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NodeKey {
    File { owner: FileOwner, rel: PathBuf, kind: PathKind },
    Other(String),
}

impl NodeKey {
    pub fn checkout_root(model: &Model, root: usize) -> NodeKey {
        NodeKey::File {
            owner: FileOwner::Checkout(CheckoutId(model.roots[root].path.clone())),
            rel: PathBuf::new(),
            kind: PathKind::Directory,
        }
    }
}

pub struct Node {
    /// Display name: lossy, control characters escaped, `[file]`/`[dir]`/… when kinds collide.
    pub name: String,
    /// unique across every forest; keys `ExpandState::dir_overrides`.
    pub key: NodeKey,
    pub parent: Option<usize>,
    pub is_dir: bool,
    pub depth: usize,
    pub children: Vec<usize>,
    /// indices into Model.events; for dirs this is the union of every descendant's events.
    pub events: Vec<usize>,
    /// Root indices whose checkout has this path on disk, ascending; filled only in the merged multi-root view.
    pub present_in: Vec<usize>,
    /// The latest recorded activity on this path, in every checkout that touched it, removed it.
    pub removed: bool,
    /// Shown only through activity: absent from a pinned tree source (not evidence of deletion).
    pub activity_only: bool,
}

pub struct Tree {
    pub branches: crate::branches::BranchBand,
    pub nodes: Vec<Node>,
    /// FILES forest roots: file entries (merged or single-root), or one wrapper per checkout.
    pub files: Vec<usize>,
    /// MOUNTS forest roots: `Scope::External`/`Scope::Remote` events, path-compacted.
    pub mounts: Vec<usize>,
    /// WEB forest roots: `Scope::WebSearch`/`Scope::WebFetch` events.
    pub web: Vec<usize>,
    /// MCP forest roots: `Scope::Mcp` events, server → tool.
    pub mcp: Vec<usize>,
    /// Per-session forest roots (a session's own temp files), keyed by session index; rendered
    /// nested under that session's row when expanded.
    pub session_files: HashMap<usize, Vec<usize>>,
}

/// How FILES presents multiple project roots; irrelevant with a single root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilesView {
    Merged,
    Separate,
}

/// Where FILES gets its shape. Activity is added on top and never changes the source.
#[derive(Clone, Copy)]
pub enum FilesSource<'a> {
    /// Today's listings of every checkout.
    Working,
    /// A committed tree replacing checkout `root`'s shape (the whole shape when merged).
    Pinned { root: usize, entries: &'a [TreeEntry] },
    /// `:history`: checkout `root`'s recorded shape and nothing else; no other checkout's
    /// listing (today's disk) appears beside it.
    Historical { root: usize, entries: &'a [TreeEntry] },
}

// ---------------------------------------------------------------------------
// generic typed path trie -> forest
// ---------------------------------------------------------------------------

type TrieKey = (OsString, PathKind);

#[derive(Clone, Default)]
pub(crate) struct Trie {
    children: BTreeMap<TrieKey, Trie>,
    events: Vec<usize>,
    present: Vec<usize>,
    /// In the shape source (listing or pinned tree).
    listed: bool,
    removed: bool,
    activity_only: bool,
}

fn effective_is_dir(kind: PathKind, t: &Trie) -> bool {
    kind == PathKind::Directory || !t.children.is_empty()
}

impl Trie {
    /// The node for `segs`, creating directories for every intermediate segment; `visit` sees
    /// each node on the way, the leaf last.
    fn path(&mut self, segs: &[OsString], kind: PathKind, mut visit: impl FnMut(&mut Trie)) -> Option<&mut Trie> {
        let (last, init) = segs.split_last()?;
        let mut node = self;
        for seg in init {
            node = node.children.entry((seg.clone(), PathKind::Directory)).or_default();
            visit(node);
        }
        node = node.children.entry((last.clone(), kind)).or_default();
        visit(node);
        Some(node)
    }

    /// Record that `root` has every prefix of `segs` in its shape; indices stay sorted and unique.
    fn mark(&mut self, segs: &[OsString], kind: PathKind, root: Option<usize>) {
        self.path(segs, kind, |node| {
            node.listed = true;
            if let Some(root) = root
                && let Err(pos) = node.present.binary_search(&root)
            {
                node.present.insert(pos, root);
            }
        });
    }

    /// Neotree-style path compaction: while a dir has exactly one child and that child is
    /// itself a dir, merge them into a single `"a/b"`-named node. Files never merge into dirs.
    fn compact(&mut self) {
        let keys: Vec<TrieKey> = self.children.keys().cloned().collect();
        for key in keys {
            let mut child = self.children.remove(&key).unwrap();
            child.compact();
            let (merged_key, merged_child) = Self::merge_chain(key, child);
            self.children.insert(merged_key, merged_child);
        }
    }

    fn merge_chain(mut key: TrieKey, mut node: Trie) -> (TrieKey, Trie) {
        loop {
            if !effective_is_dir(key.1, &node) || node.children.len() != 1 {
                break;
            }
            let only_key = node.children.keys().next().unwrap().clone();
            let only_child = node.children.remove(&only_key).unwrap();
            if !effective_is_dir(only_key.1, &only_child) {
                node.children.insert(only_key, only_child);
                break;
            }
            let mut name = key.0;
            name.push("/");
            name.push(&only_key.0);
            key = (name, PathKind::Directory);
            node = only_child;
        }
        (key, node)
    }

    /// Emit this trie's children as `Node`s (recursively), sorted dirs-first then
    /// case-insensitively by name. Returns the emitted children's indices. FILES keys join raw
    /// path components; other forests key on `/`-joined segment text (segments may be rooted).
    fn emit(
        &self,
        owner: &Owner,
        path: &Path,
        depth: usize,
        parent: Option<usize>,
        nodes: &mut Vec<Node>,
    ) -> Vec<usize> {
        self.emit_at(owner, path, "", depth, parent, nodes)
    }

    fn emit_at(
        &self,
        owner: &Owner,
        path: &Path,
        text: &str,
        depth: usize,
        parent: Option<usize>,
        nodes: &mut Vec<Node>,
    ) -> Vec<usize> {
        let mut entries: Vec<(&TrieKey, &Trie)> = self.children.iter().collect();
        entries.sort_by_key(|((name, kind), t)| (!effective_is_dir(*kind, t), name.to_string_lossy().to_lowercase()));
        let mut names: HashMap<&OsStr, usize> = HashMap::new();
        for ((name, _), _) in &entries {
            *names.entry(name.as_os_str()).or_default() += 1;
        }

        let mut idxs = Vec::with_capacity(entries.len());
        for ((name, kind), trie) in entries {
            let is_dir = effective_is_dir(*kind, trie);
            let rel = path.join(name);
            let lossy = name.to_string_lossy();
            let text = if text.is_empty() { lossy.into_owned() } else { format!("{text}/{lossy}") };
            let mut display = display_name(name);
            if names[name.as_os_str()] > 1 {
                display.push_str(match kind {
                    PathKind::Directory => " [dir]",
                    PathKind::Regular => " [file]",
                    PathKind::Symlink => " [link]",
                    PathKind::Gitlink => " [gitlink]",
                });
            }
            let key = match owner {
                Owner::Files(owner) => NodeKey::File { owner: owner.clone(), rel: rel.clone(), kind: *kind },
                Owner::Other(prefix) => NodeKey::Other(format!("{prefix}{text}")),
            };
            let idx = nodes.len();
            nodes.push(Node {
                name: display,
                key,
                parent,
                is_dir,
                depth,
                children: Vec::new(),
                events: Vec::new(),
                present_in: trie.present.clone(),
                removed: trie.removed,
                activity_only: trie.activity_only,
            });
            idxs.push(idx);
            let mut agg = trie.events.clone();
            if is_dir {
                let child_idxs = trie.emit_at(owner, &rel, &text, depth + 1, Some(idx), nodes);
                for &ci in &child_idxs {
                    agg.extend_from_slice(&nodes[ci].events);
                }
                nodes[idx].children = child_idxs;
            }
            agg.sort_unstable();
            agg.dedup();
            nodes[idx].events = agg;
        }
        idxs
    }
}

enum Owner {
    Files(FileOwner),
    Other(String),
}

fn add_event(trie: &mut Trie, segs: &[OsString], i: usize) {
    if let Some(leaf) = trie.path(segs, PathKind::Regular, |_| {}) {
        leaf.events.push(i);
    }
}

/// Lossy text with control characters escaped, so a filename cannot drive the terminal.
pub fn display_name(name: &OsStr) -> String {
    let lossy = name.to_string_lossy();
    if !lossy.chars().any(char::is_control) {
        return lossy.into_owned();
    }
    lossy.chars().flat_map(|c| if c.is_control() { c.escape_default().collect::<Vec<_>>() } else { vec![c] }).collect()
}

fn path_components(p: &Path) -> Vec<OsString> {
    p.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_os_string()),
            _ => None,
        })
        .collect()
}

pub(crate) fn merged_disk_trie(listings: &[Option<Arc<crate::disk::Listing>>]) -> Trie {
    let mut trie = Trie::default();
    for (root, listing) in listings.iter().enumerate() {
        let Some(listing) = listing else { continue };
        for (rel, &kind) in listing.iter() {
            trie.mark(&path_components(rel), kind, Some(root));
        }
    }
    trie
}

/// Segments for an absolute path outside the project: `["~", rest…]` under `$HOME`, else
/// `["/<first component>", rest…]`.
fn external_style_segments(rel: &Path) -> Vec<OsString> {
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
        && let Ok(rest) = rel.strip_prefix(&home)
    {
        let mut v = vec![OsString::from("~")];
        v.extend(path_components(rest));
        return v;
    }
    let mut comps = path_components(rel);
    if comps.is_empty() {
        return Vec::new();
    }
    let mut first = OsString::from("/");
    first.push(comps.remove(0));
    let mut v = vec![first];
    v.extend(comps);
    v
}

/// Segment lists a non-project `FileEvent.rel` decomposes into, for the forest its `scope` belongs to.
fn segments(model: &Model, e: &FileEvent) -> Vec<OsString> {
    let strings = |v: Vec<String>| v.into_iter().map(OsString::from).collect();
    match e.scope {
        Scope::Project(_) => path_components(&e.rel),
        Scope::External => external_style_segments(&e.rel),
        Scope::Remote => {
            let s = e.rel.to_string_lossy();
            let (scheme, rest) = s.split_once("://").unwrap_or(("ssh", &s));
            let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
            let mut v = vec![format!("{scheme}://{host}")];
            v.extend(path.split('/').filter(|p| !p.is_empty()).map(str::to_owned));
            if v.len() == 1 {
                v.push("$".into());
            }
            strings(v)
        }
        Scope::Session(_) => match model.session_dir_split(&e.rel) {
            Some((_, rest)) => path_components(&rest),
            None => external_style_segments(&e.rel),
        },
        Scope::WebSearch => strings(vec!["search".to_string(), e.rel.to_string_lossy().to_string()]),
        Scope::WebFetch => {
            let s = e.rel.to_string_lossy();
            let rest = s.strip_prefix("https://").or_else(|| s.strip_prefix("http://")).unwrap_or(&s);
            strings(match rest.split_once('/') {
                Some((host, path)) => vec![host.to_string(), format!("/{path}")],
                None => vec![rest.to_string(), "/".to_string()],
            })
        }
        Scope::Mcp => {
            let s = e.rel.to_string_lossy();
            let (server, tool) = s.split_once('/').unwrap_or(("mcp", &s));
            strings(vec![server.to_string(), tool.to_string()])
        }
    }
}

/// A recorded change that leaves the path absent.
fn removes(e: &FileEvent) -> bool {
    matches!(
        e.detail,
        EventDetail::Removed | EventDetail::Moved { .. } | EventDetail::Fs { change: FsChange::Removed, .. }
    )
}

/// The row kind for an event, given the kind its path has in the shape source. Text content or
/// a diff proves a file, which a directory or gitlink in the shape cannot hold: such activity
/// gets its own regular-file row. A symlink shape keeps writes made through it.
fn event_kind(e: &FileEvent, shape: Option<PathKind>) -> PathKind {
    let text = |s: &ContentState| matches!(s, ContentState::Text(_));
    let file_evidence =
        matches!(e.detail, EventDetail::Written { .. } | EventDetail::Diff(_) | EventDetail::Fs { diff: Some(_), .. })
            || e.content.as_ref().is_some_and(|c| text(&c.after) || c.before.as_ref().is_some_and(text));
    match shape {
        Some(PathKind::Directory | PathKind::Gitlink) if file_evidence => PathKind::Regular,
        Some(kind) => kind,
        None => PathKind::Regular,
    }
}

impl Tree {
    /// FILES = the shape source (cached listings, or a pinned committed tree) plus every
    /// in-scope `Scope::Project` event; not path-compacted. Multiple roots use either one merged
    /// trie or one checkout wrapper per root. MOUNTS = `External`/`Remote` events,
    /// path-compacted. WEB = `WebSearch`/`WebFetch` events, not compacted. One forest per session
    /// index touched by a `Scope::Session` event, path-compacted, rendered at depth 1 (nested
    /// under that session's row). Never reads disk: unknown presence stays unknown.
    pub fn build(model: &Model, view: FilesView, projection: &ActivityProjection, source: FilesSource) -> Tree {
        let merged = model.roots.len() > 1 && view == FilesView::Merged;
        let (pinned, historical) = match source {
            FilesSource::Pinned { root, entries } => (Some((root, entries)), false),
            FilesSource::Historical { root, entries } => (Some((root, entries)), true),
            FilesSource::Working => (None, false),
        };
        let mut files_tries: Vec<Trie> =
            (0..if merged { 1 } else { model.roots.len() }).map(|_| Trie::default()).collect();
        let mut pinned_kinds: HashMap<&Path, PathKind> = HashMap::new();

        if let Some((root, entries)) = pinned {
            let target = if merged { 0 } else { root };
            // One committed tree replaces the shape; per-worktree presence would be meaningless.
            for entry in entries {
                pinned_kinds.insert(&entry.rel, entry.kind);
                files_tries[target].mark(&path_components(&entry.rel), entry.kind, None);
            }
        }
        if merged {
            if pinned.is_none() {
                files_tries[0] = model.disk.merged.clone().unwrap_or_default();
            }
        } else {
            for (i, listing) in model.disk.listings.iter().enumerate() {
                if historical || pinned.is_some_and(|(root, _)| root == i) {
                    continue;
                }
                let Some(listing) = listing else { continue };
                for (rel, &kind) in listing.iter() {
                    files_tries[i].mark(&path_components(rel), kind, None);
                }
            }
        }
        let pinned_root = |root: usize| pinned.is_some_and(|(r, _)| merged || r == root);
        let shape_kind = |root: usize, rel: &Path| {
            if pinned_root(root) { pinned_kinds.get(rel).copied() } else { model.disk.kind(root, rel) }
        };

        let mut mounts_trie = Trie::default();
        let mut web_trie = Trie::default();
        let mut mcp_trie = Trie::default();
        let mut session_tries: HashMap<usize, Trie> = HashMap::new();
        // Latest in-scope activity per checkout path, for evidenced removal.
        let mut latest: HashMap<(usize, &Path), (crate::model::Ts, bool)> = HashMap::new();

        for (i, e) in model.events.iter().enumerate() {
            if !projection.contains(i) {
                continue;
            }
            match e.scope {
                Scope::Project(root) => {
                    let shape = shape_kind(root, &e.rel);
                    let kind = event_kind(e, shape);
                    let in_source = shape == Some(kind);
                    let trie = &mut files_tries[if merged { 0 } else { root }];
                    if let Some(leaf) = trie.path(&path_components(&e.rel), kind, |_| {}) {
                        leaf.events.push(i);
                        leaf.activity_only |= pinned_root(root) && !in_source;
                    }
                    let entry = latest.entry((root, &e.rel)).or_insert((e.end, removes(e)));
                    if e.end >= entry.0 {
                        *entry = (e.end, removes(e));
                    }
                }
                Scope::External | Scope::Remote => add_event(&mut mounts_trie, &segments(model, e), i),
                Scope::WebSearch | Scope::WebFetch => add_event(&mut web_trie, &segments(model, e), i),
                Scope::Mcp => add_event(&mut mcp_trie, &segments(model, e), i),
                Scope::Session(s) => add_event(session_tries.entry(s).or_default(), &segments(model, e), i),
            }
        }
        // A merged row counts as removed only when every checkout that touched it removed it last.
        let mut removal: HashMap<(usize, &Path), bool> = HashMap::new();
        for ((root, rel), (_, removed)) in latest {
            let slot = if merged { 0 } else { root };
            let all = removal.entry((slot, rel)).or_insert(true);
            *all &= removed;
        }
        for ((slot, rel), removed) in removal {
            if !removed {
                continue;
            }
            let segs = path_components(rel);
            let trie = &mut files_tries[slot];
            for kind in [PathKind::Regular, PathKind::Symlink, PathKind::Directory, PathKind::Gitlink] {
                if let Some(leaf) = trie.lookup(&segs, kind)
                    && !leaf.events.is_empty()
                    && !leaf.listed
                {
                    leaf.removed = true;
                }
            }
        }
        mounts_trie.compact();
        for t in session_tries.values_mut() {
            t.compact();
        }

        let mut nodes = Vec::new();
        let files = if merged {
            files_tries[0].emit(&Owner::Files(FileOwner::Merged), Path::new(""), 0, None, &mut nodes)
        } else if files_tries.len() == 1 {
            let owner = FileOwner::Checkout(CheckoutId(model.roots[0].path.clone()));
            files_tries[0].emit(&Owner::Files(owner), Path::new(""), 0, None, &mut nodes)
        } else {
            let mut files = Vec::with_capacity(files_tries.len());
            for (i, trie) in files_tries.iter().enumerate() {
                if historical && pinned.is_some_and(|(root, _)| root != i) {
                    continue;
                }
                let idx = nodes.len();
                nodes.push(Node {
                    name: model.roots[i].label.clone(),
                    key: NodeKey::checkout_root(model, i),
                    parent: None,
                    is_dir: true,
                    depth: 0,
                    children: Vec::new(),
                    events: Vec::new(),
                    present_in: Vec::new(),
                    removed: false,
                    activity_only: false,
                });
                let owner = FileOwner::Checkout(CheckoutId(model.roots[i].path.clone()));
                let children = trie.emit(&Owner::Files(owner), Path::new(""), 1, Some(idx), &mut nodes);
                let mut events = Vec::new();
                for &child in &children {
                    events.extend_from_slice(&nodes[child].events);
                }
                events.sort_unstable();
                events.dedup();
                nodes[idx].children = children;
                nodes[idx].events = events;
                files.push(idx);
            }
            files
        };
        let mounts = mounts_trie.emit(&Owner::Other("m:".into()), Path::new(""), 0, None, &mut nodes);
        let web = web_trie.emit(&Owner::Other("w:".into()), Path::new(""), 0, None, &mut nodes);
        let mcp = mcp_trie.emit(&Owner::Other("mcp:".into()), Path::new(""), 0, None, &mut nodes);
        let mut session_files = HashMap::new();
        let mut sessions: Vec<_> = session_tries.into_iter().collect();
        sessions.sort_unstable_by_key(|(s, _)| *s);
        for (s, trie) in sessions {
            let roots = trie.emit(&Owner::Other(format!("s{s}:")), Path::new(""), 1, None, &mut nodes);
            session_files.insert(s, roots);
        }

        Tree { nodes, files, mounts, web, mcp, session_files, branches: Default::default() }
    }

    /// Index of the node with this `key`. Keys are stable across a `Tree::build` (derived from
    /// typed paths), unlike node indices, so this is how a `Row::Node` selection survives a
    /// rebuild that reassigns every index.
    pub fn find_by_key(&self, key: &NodeKey) -> Option<usize> {
        self.nodes.iter().position(|n| n.key == *key)
    }
}

impl Trie {
    fn lookup(&mut self, segs: &[OsString], kind: PathKind) -> Option<&mut Trie> {
        let (last, init) = segs.split_last()?;
        let mut node = self;
        for seg in init {
            node = node.children.get_mut(&(seg.clone(), PathKind::Directory))?;
        }
        node.children.get_mut(&(last.clone(), kind))
    }
}

/// Find the node showing the same typed FILES path in the other view. Merged keys map to the
/// first checkout that has the path; wrapper keys have no equivalent.
pub fn equivalent_node(model: &Model, tree: &Tree, key: &NodeKey) -> Option<usize> {
    match key {
        NodeKey::File { owner: FileOwner::Merged, rel, kind } => model.roots.iter().find_map(|root| {
            tree.find_by_key(&NodeKey::File {
                owner: FileOwner::Checkout(CheckoutId(root.path.clone())),
                rel: rel.clone(),
                kind: *kind,
            })
        }),
        NodeKey::File { owner: FileOwner::Checkout(_), rel, kind } => (!rel.as_os_str().is_empty())
            .then(|| tree.find_by_key(&NodeKey::File { owner: FileOwner::Merged, rel: rel.clone(), kind: *kind }))
            .flatten(),
        other => tree.find_by_key(other),
    }
}

// ---------------------------------------------------------------------------
// row list
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Section(&'static str),
    /// Older sessions folded out of PARTICIPANTS; one strip row.
    Fold,
    Branch(usize),
    BranchFold,
    Participant(ParticipantId, usize),
    Node(usize),
    /// The historical checkout's recorded contexts, transitions and gaps; not an edit row.
    ContextLane,
}

/// A row's searchable name without its indentation or expand/collapse marker.
pub fn row_label(model: &Model, tree: &Tree, row: Row) -> String {
    match row {
        Row::Section(name) => name.to_uppercase(),
        Row::Fold => "older sessions".to_string(),
        Row::BranchFold => {
            let hidden = tree.branches.named_count() - crate::branches::LANE_LIMIT;
            format!("+{hidden} more")
        }
        Row::Branch(i) => tree.branches.lanes[i].key.label(model),
        Row::ContextLane => "CHECKOUT CONTEXT".to_string(),
        Row::Participant(pid, _) => {
            let p = &model.participants[pid.0];
            if pid == Model::YOU {
                "you".to_string()
            } else if p.kind == ParticipantKind::Main {
                match p.session {
                    Some(sidx) => {
                        let s = &model.sessions[sidx];
                        format!("{} · {}", s.title, s.start.with_timezone(&chrono::Local).format("%m-%d %H:%M"))
                    }
                    None => p.label.clone(),
                }
            } else {
                p.label.clone()
            }
        }
        Row::Node(idx) => tree.nodes[idx].name.clone(),
    }
}

/// How many session rows PARTICIPANTS may show before older sessions fold into `Row::Fold`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionFold {
    /// Session rows allowed; live sessions are always shown even past this.
    pub budget: usize,
    /// Sessions with `last_seen >= live_since` are live and always shown.
    pub live_since: crate::model::Ts,
}

pub struct ExpandState {
    pub show_branches: bool,
    pub all_branches: bool,
    /// explicit user toggles, keyed by `Node.key`; always wins over `auto_open`/`all_open`.
    pub dir_overrides: HashMap<NodeKey, bool>,
    /// default for dirs without an override: false (neotree: everything collapsed) until `zR`.
    pub all_open: bool,
    /// session indices explicitly expanded (sessions are collapsed by default).
    pub expanded_sessions: HashSet<usize>,
    /// None shows every session (the `p` toggle, and search's full row list).
    pub session_fold: Option<SessionFold>,
    pub touched_only: bool,
    /// cursor-on-session auto-expansion enabled (`a` toggles).
    pub auto_follow: bool,
    /// node indices force-opened for the currently focused session; recomputed from
    /// `auto_focus` by `App::refresh_rows`/`rebuild`. An explicit `dir_overrides` entry always
    /// wins over this, so the user can still collapse an auto-opened dir.
    pub auto_open: HashSet<usize>,
    /// participants an auto-opened dir set was last computed for; only updated when the cursor
    /// lands on a `Row::Participant` (so browsing into the revealed Node rows doesn't collapse
    /// them again — `auto_open_nodes` is recomputed from this against the current tree on every
    /// row-list rebuild, so it stays correct across a `Tree::build` even though node indices
    /// change).
    pub auto_focus: Vec<ParticipantId>,
}

impl Default for ExpandState {
    fn default() -> Self {
        ExpandState {
            show_branches: true,
            all_branches: false,
            dir_overrides: HashMap::new(),
            all_open: false,
            expanded_sessions: HashSet::new(),
            session_fold: None,
            touched_only: false,
            auto_follow: true,
            auto_open: HashSet::new(),
            auto_focus: Vec::new(),
        }
    }
}

impl ExpandState {
    pub fn is_dir_expanded(&self, tree: &Tree, idx: usize) -> bool {
        self.dir_overrides
            .get(&tree.nodes[idx].key)
            .copied()
            .unwrap_or_else(|| self.auto_open.contains(&idx) || self.all_open)
    }

    pub fn toggle_dir(&mut self, tree: &Tree, idx: usize) {
        let cur = self.is_dir_expanded(tree, idx);
        self.dir_overrides.insert(tree.nodes[idx].key.clone(), !cur);
    }

    /// Set a dir open/closed; recursively apply the state to its descendant dirs when requested.
    pub fn set_dir(&mut self, tree: &Tree, idx: usize, open: bool, recursive: bool) {
        let node = &tree.nodes[idx];
        if !node.is_dir {
            return;
        }
        self.dir_overrides.insert(node.key.clone(), open);
        if recursive {
            for &child in &node.children {
                self.set_dir(tree, child, open, true);
            }
        }
    }

    /// Apply `zo`/`zO`/`zc`/`zC`, returning an enclosing row when closing it moves the cursor.
    pub fn fold(&mut self, model: &Model, tree: &Tree, row: Row, open: bool, recursive: bool) -> Option<Row> {
        match row {
            Row::Node(idx) => {
                let node = &tree.nodes[idx];
                if open {
                    self.set_dir(tree, idx, true, recursive);
                } else if !node.is_dir {
                    let parent = node.parent?;
                    self.set_dir(tree, parent, false, recursive);
                    return Some(Row::Node(parent));
                } else if recursive || self.is_dir_expanded(tree, idx) {
                    self.set_dir(tree, idx, false, recursive);
                } else if let Some(parent) = node.parent {
                    self.set_dir(tree, parent, false, false);
                    return Some(Row::Node(parent));
                }
            }
            Row::Participant(pid, _) if pid != Model::YOU => {
                let participant = &model.participants[pid.0];
                let session = participant.session?;
                match participant.kind {
                    ParticipantKind::Main => {
                        if open {
                            self.expanded_sessions.insert(session);
                        } else {
                            self.expanded_sessions.remove(&session);
                        }
                        if recursive && let Some(roots) = tree.session_files.get(&session) {
                            for &root in roots {
                                self.set_dir(tree, root, open, true);
                            }
                        }
                    }
                    ParticipantKind::Subagent | ParticipantKind::Advisor if !open => {
                        self.expanded_sessions.remove(&session);
                        return Some(Row::Participant(model.sessions[session].main, 0));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        None
    }

    /// Close every dir. Also clears `auto_focus`/`auto_open`, so a session that had auto-opened
    /// dirs stays fully closed even while the cursor is still sitting on its row — it reopens
    /// only once the cursor next lands on a participant row (`refocus`).
    pub fn collapse_all(&mut self) {
        self.dir_overrides.clear();
        self.all_open = false;
        self.auto_focus.clear();
        self.auto_open.clear();
    }

    pub fn expand_all(&mut self) {
        self.dir_overrides.clear();
        self.all_open = true;
    }

    /// The cursor landed on `row` (from a movement, not a display toggle): if it's a
    /// `Participant` row, refresh `auto_focus` from it — otherwise `auto_focus` is left as-is,
    /// so browsing into the Node rows an auto-opened session revealed doesn't collapse them
    /// again. Either way, `auto_open` is then recomputed fresh from `auto_focus` against
    /// `tree`, so it stays correct across a `Tree::build` even though node indices change.
    pub fn refocus(&mut self, model: &Model, tree: &Tree, projection: &ActivityProjection, row: Option<Row>) {
        if let Some(r @ Row::Participant(..)) = row {
            self.auto_focus = focus_of(model, r);
        }
        self.refresh_auto_open(model, tree, projection);
    }

    /// Recompute `auto_open` from the current `auto_focus` without touching it: for display
    /// toggles (Space/za, zM/zR, `T`, `a`) that must not re-derive focus from wherever the
    /// cursor merely happens to be sitting.
    pub fn refresh_auto_open(&mut self, model: &Model, tree: &Tree, projection: &ActivityProjection) {
        self.auto_open =
            if self.auto_follow { auto_open_nodes(model, tree, projection, &self.auto_focus) } else { HashSet::new() };
    }

    pub fn toggle_session(&mut self, session_idx: usize) {
        if !self.expanded_sessions.remove(&session_idx) {
            self.expanded_sessions.insert(session_idx);
        }
    }
}

/// The participants whose events should auto-expand dirs when `row` is selected: a Main
/// session row focuses every participant in that session (main + subagents/advisors); a
/// subagent/advisor row focuses just itself. Everything else (You, a Node, a Section) is empty.
pub fn focus_of(model: &Model, row: Row) -> Vec<ParticipantId> {
    let Row::Participant(pid, _) = row else { return Vec::new() };
    if pid == Model::YOU {
        return Vec::new();
    }
    match model.participants[pid.0].kind {
        ParticipantKind::Main => match model.participants[pid.0].session {
            Some(s) => model
                .participants
                .iter()
                .enumerate()
                .filter(|(_, p)| p.session == Some(s))
                .map(|(i, _)| ParticipantId(i))
                .collect(),
            None => Vec::new(),
        },
        ParticipantKind::Subagent | ParticipantKind::Advisor => vec![pid],
        ParticipantKind::You => Vec::new(),
    }
}

/// Every dir node (in any forest) carrying an event from `focus`, for temporary auto-expansion.
/// Dir `events` already aggregate every descendant, so this opens every ancestor of each
/// touched file too. Empty `focus` (nothing selected, or a non-participant row) opens nothing.
pub fn auto_open_nodes(
    model: &Model,
    tree: &Tree,
    projection: &ActivityProjection,
    focus: &[ParticipantId],
) -> HashSet<usize> {
    if focus.is_empty() {
        return HashSet::new();
    }
    tree.nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| {
            n.is_dir && n.events.iter().any(|&i| focus.contains(&model.events[i].who) && projection.visible(model, i))
        })
        .map(|(idx, _)| idx)
        .collect()
}

/// Participants to embolden while `row` is selected, indexed by `ParticipantId.0`: for a
/// `Row::Node` (a file, or a dir via its aggregated descendant `events`), every visible
/// participant with an event on it plus that participant's session Main, so a collapsed
/// session row still shows the touch. Any other row, or none, marks nothing.
pub fn touching_participants(
    model: &Model,
    tree: &Tree,
    projection: &ActivityProjection,
    row: Option<Row>,
) -> Vec<bool> {
    let mut touched = vec![false; model.participants.len()];
    let Some(Row::Node(idx)) = row else { return touched };
    for &i in &tree.nodes[idx].events {
        let who = model.events[i].who;
        if touched[who.0] || !projection.visible(model, i) {
            continue;
        }
        touched[who.0] = true;
        if let Some(s) = model.participants[who.0].session {
            touched[model.sessions[s].main.0] = true;
        }
    }
    touched
}

fn node_has_visible_events(model: &Model, projection: &ActivityProjection, node: &Node) -> bool {
    node.events.iter().any(|&i| projection.visible(model, i))
}

fn push_node_rows(
    model: &Model,
    tree: &Tree,
    projection: &ActivityProjection,
    state: &ExpandState,
    idx: usize,
    events_only: bool,
    rows: &mut Vec<Row>,
) {
    let node = &tree.nodes[idx];
    if (state.touched_only || events_only || model.action_filter.is_some())
        && !node_has_visible_events(model, projection, node)
    {
        return;
    }
    rows.push(Row::Node(idx));
    if node.is_dir && state.is_dir_expanded(tree, idx) {
        for &c in &node.children {
            push_node_rows(model, tree, projection, state, c, events_only, rows);
        }
    }
}

/// None shows every participant: no action filter and an unrestricted scope. Otherwise a
/// participant needs a visible event, or (without an action filter) in-scope activity.
fn active_participants(model: &Model, projection: &ActivityProjection) -> Option<Vec<bool>> {
    if model.action_filter.is_none() && projection.is_unrestricted() {
        return None;
    }
    let mut active = vec![false; model.participants.len()];
    for (_, e) in projection.visible_events(model) {
        active[e.who.0] = true;
    }
    if model.action_filter.is_none() {
        for span in projection.spans(model) {
            active[span.who.0] = true;
        }
    }
    Some(active)
}

/// PARTICIPANTS session indices in display order (latest activity first), split into rows
/// and folded sessions. The action filter and activity scope drop sessions first. Live
/// sessions sort first by definition, so the shown part is the first `max(budget, live)` sessions.
pub fn session_rows(model: &Model, projection: &ActivityProjection, state: &ExpandState) -> (Vec<usize>, Vec<usize>) {
    split_sessions(model, state, active_participants(model, projection).as_deref())
}

fn split_sessions(model: &Model, state: &ExpandState, active: Option<&[bool]>) -> (Vec<usize>, Vec<usize>) {
    let mut order = model.sessions_by_latest_activity();
    if let Some(active) = active {
        let mut active_sessions = vec![false; model.sessions.len()];
        for (p, &shown) in model.participants.iter().zip(active) {
            if shown && let Some(s) = p.session {
                active_sessions[s] = true;
            }
        }
        order.retain(|&s| active_sessions[s]);
    }
    let Some(fold) = state.session_fold else { return (order, Vec::new()) };
    let live = order.iter().take_while(|&&s| model.sessions[s].last_seen >= fold.live_since).count();
    let folded = order.split_off(fold.budget.max(live).min(order.len()));
    (order, folded)
}

/// Build the shared row list: participants section (YOU + sessions, most recently active
/// first, with subagents, advisors, and touched temp files nested under expanded sessions).
/// An action filter keeps only sessions and subagent/advisor rows with a matching event.
/// FILES is always shown; MOUNTS, WEB, and MCP need at least one visible event.
pub fn build_rows(model: &Model, tree: &Tree, projection: &ActivityProjection, state: &ExpandState) -> Vec<Row> {
    let mut rows = Vec::new();
    let active = active_participants(model, projection);
    let shown = |pid: usize| active.as_ref().is_none_or(|a| a[pid]);

    if state.show_branches && !tree.branches.lanes.is_empty() {
        use crate::branches::LANE_LIMIT;
        rows.push(Row::Section("branches"));
        let named = tree.branches.named_count();
        let shown = if state.all_branches { named } else { named.min(LANE_LIMIT) };
        rows.extend((0..shown).map(Row::Branch));
        if shown < named {
            rows.push(Row::BranchFold);
        }
        if named < tree.branches.lanes.len() {
            rows.push(Row::Branch(named));
        }
    }

    rows.push(Row::Section("participants"));
    rows.push(Row::Participant(Model::YOU, 0));

    let (shown_sessions, folded) = split_sessions(model, state, active.as_deref());
    for sidx in shown_sessions {
        rows.push(Row::Participant(model.sessions[sidx].main, 0));
        if state.expanded_sessions.contains(&sidx) {
            for (pidx, p) in model.participants.iter().enumerate() {
                if p.session == Some(sidx)
                    && matches!(p.kind, ParticipantKind::Subagent | ParticipantKind::Advisor)
                    && shown(pidx)
                {
                    rows.push(Row::Participant(ParticipantId(pidx), 1));
                }
            }
            if let Some(roots) = tree.session_files.get(&sidx) {
                for &root_idx in roots {
                    push_node_rows(model, tree, projection, state, root_idx, true, &mut rows);
                }
            }
        }
    }
    if !folded.is_empty() {
        rows.push(Row::Fold);
    }

    rows.push(Row::Section("files"));
    for &root_idx in &tree.files {
        push_node_rows(model, tree, projection, state, root_idx, false, &mut rows);
    }

    let mut mount_rows = Vec::new();
    for &root_idx in &tree.mounts {
        push_node_rows(model, tree, projection, state, root_idx, true, &mut mount_rows);
    }
    if !mount_rows.is_empty() {
        rows.push(Row::Section("mounts"));
        rows.extend(mount_rows);
    }

    let mut web_rows = Vec::new();
    for &root_idx in &tree.web {
        push_node_rows(model, tree, projection, state, root_idx, true, &mut web_rows);
    }
    if !web_rows.is_empty() {
        rows.push(Row::Section("web"));
        rows.extend(web_rows);
    }

    let mut mcp_rows = Vec::new();
    for &root_idx in &tree.mcp {
        push_node_rows(model, tree, projection, state, root_idx, true, &mut mcp_rows);
    }
    if !mcp_rows.is_empty() {
        rows.push(Row::Section("mcp"));
        rows.extend(mcp_rows);
    }

    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{ContentRef, TreeEntry};
    use crate::model::{EventDetail, ParticipantKind, Session, TouchKind, TouchSource};
    use crate::projection::ActivityProjection;
    use std::fs;

    fn all(model: &Model) -> ActivityProjection {
        ActivityProjection::unrestricted(model)
    }

    /// The default view: every event over today's working tree.
    fn build(model: &Model, view: FilesView) -> Tree {
        Tree::build(model, view, &all(model), FilesSource::Working)
    }

    fn build_rows(model: &Model, tree: &Tree, state: &ExpandState) -> Vec<Row> {
        super::build_rows(model, tree, &all(model), state)
    }

    fn session_rows(model: &Model, state: &ExpandState) -> (Vec<usize>, Vec<usize>) {
        super::session_rows(model, &all(model), state)
    }

    fn touching_participants(model: &Model, tree: &Tree, row: Option<Row>) -> Vec<bool> {
        super::touching_participants(model, tree, &all(model), row)
    }

    fn auto_open_nodes(model: &Model, tree: &Tree, focus: &[ParticipantId]) -> HashSet<usize> {
        super::auto_open_nodes(model, tree, &all(model), focus)
    }

    fn merged(rel: &str, kind: PathKind) -> NodeKey {
        NodeKey::File { owner: FileOwner::Merged, rel: rel.into(), kind }
    }

    fn in_root(model: &Model, root: usize, rel: &str, kind: PathKind) -> NodeKey {
        NodeKey::File { owner: FileOwner::Checkout(CheckoutId(model.roots[root].path.clone())), rel: rel.into(), kind }
    }

    fn temp_root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("antty-tree-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src/ui")).unwrap();
        fs::write(dir.join("src/a.rs"), "").unwrap();
        fs::write(dir.join("src/ui/b.rs"), "").unwrap();
        fs::write(dir.join("Cargo.toml"), "").unwrap();
        dir
    }

    fn model_with_main(root: PathBuf) -> (Model, ParticipantId) {
        let mut model = Model::new(vec![root.clone()]);
        let file = root.join("session.jsonl");
        let who = model.get_or_create_participant(&file, ParticipantKind::Main, "main".into(), None, None);
        let idx = model.sessions.len();
        model.sessions.push(Session {
            file,
            id: String::new(),
            title: "(untitled)".into(),
            cwd: root,
            start: chrono::Utc::now(),
            last_seen: chrono::DateTime::<chrono::Utc>::MIN_UTC,
            end: None,
            main: who,
        });
        model.participants[who.0].session = Some(idx);
        crate::disk::list_now(&mut model);
        (model, who)
    }

    #[test]
    fn only_a_recorded_removal_marks_history_removed() {
        let a = temp_root("unlisted-a").canonicalize().unwrap();
        let b = temp_root("unlisted-b").canonicalize().unwrap();
        let mut model = Model::new(vec![a.clone(), b.clone()]);
        push_event(&mut model, Model::YOU, PathBuf::from("gone.rs"), Scope::Project(0));
        let key = |model: &Model, view| {
            if view == FilesView::Merged {
                merged("gone.rs", PathKind::Regular)
            } else {
                in_root(model, 0, "gone.rs", PathKind::Regular)
            }
        };
        for listed in [false, true] {
            if listed {
                crate::disk::list_now(&mut model);
            }
            for view in [FilesView::Merged, FilesView::Separate] {
                let tree = build(&model, view);
                let node = &tree.nodes[tree.find_by_key(&key(&model, view)).unwrap()];
                assert!(!node.removed, "absence from a listing is not evidence of removal");
            }
        }
        model.events.push(FileEvent { detail: EventDetail::Removed, ..model.events[0].clone() });
        for view in [FilesView::Merged, FilesView::Separate] {
            let tree = build(&model, view);
            assert!(tree.nodes[tree.find_by_key(&key(&model, view)).unwrap()].removed);
        }
        fs::remove_dir_all(a).unwrap();
        fs::remove_dir_all(b).unwrap();
    }

    #[test]
    fn the_builder_never_stats_disk_for_unlisted_event_paths() {
        let a = temp_root("ignored-a").canonicalize().unwrap();
        let b = temp_root("ignored-b").canonicalize().unwrap();
        for root in [&a, &b] {
            fs::write(root.join(".ignore"), "ignored.rs\n").unwrap();
            fs::write(root.join("ignored.rs"), "").unwrap();
        }
        let mut model = Model::new(vec![a.clone(), b.clone()]);
        crate::disk::list_now(&mut model);
        assert_eq!(model.disk.listed(0, Path::new("ignored.rs")), Some(false));
        push_event(&mut model, Model::YOU, PathBuf::from("ignored.rs"), Scope::Project(0));
        let key = merged("ignored.rs", PathKind::Regular);
        for remove in [false, true] {
            if remove {
                fs::remove_file(a.join("ignored.rs")).unwrap();
            }
            let tree = build(&model, FilesView::Merged);
            let file = &tree.nodes[tree.find_by_key(&key).unwrap()];
            assert!(file.present_in.is_empty(), "presence comes from listings only");
            assert!(!file.removed && !file.activity_only);
        }
        fs::remove_dir_all(a).unwrap();
        fs::remove_dir_all(b).unwrap();
    }

    #[test]
    fn a_file_and_a_directory_at_one_path_stay_separate_typed_rows() {
        let a = temp_root("typed-a").canonicalize().unwrap();
        let b = temp_root("typed-b").canonicalize().unwrap();
        fs::write(a.join("config"), "file").unwrap();
        fs::create_dir_all(b.join("config")).unwrap();
        fs::write(b.join("config/settings.toml"), "").unwrap();
        let mut model = Model::new(vec![a.clone(), b.clone()]);
        crate::disk::list_now(&mut model);
        push_event(&mut model, Model::YOU, PathBuf::from("config"), Scope::Project(0));

        let tree = build(&model, FilesView::Merged);
        let file = &tree.nodes[tree.find_by_key(&merged("config", PathKind::Regular)).unwrap()];
        let dir = &tree.nodes[tree.find_by_key(&merged("config", PathKind::Directory)).unwrap()];
        assert_eq!((file.name.as_str(), file.is_dir, file.present_in.as_slice()), ("config [file]", false, &[0][..]));
        assert_eq!((dir.name.as_str(), dir.is_dir, dir.present_in.as_slice()), ("config [dir]", true, &[1][..]));
        assert_eq!(file.events, vec![0], "activity stays on the variant its checkout has");
        assert!(file.children.is_empty() && dir.children.len() == 1, "only the directory owns children");

        let separate = build(&model, FilesView::Separate);
        let in_a = &separate.nodes[separate.find_by_key(&in_root(&model, 0, "config", PathKind::Regular)).unwrap()];
        assert_eq!(in_a.name, "config", "no suffix without a collision");
        fs::remove_dir_all(a).unwrap();
        fs::remove_dir_all(b).unwrap();
    }

    #[test]
    fn a_pinned_source_labels_activity_only_paths_without_removing_them() {
        let root = temp_root("pinned").canonicalize().unwrap();
        let mut model = Model::new(vec![root.clone()]);
        crate::disk::list_now(&mut model);
        push_event(&mut model, Model::YOU, PathBuf::from("src/new.rs"), Scope::Project(0));
        let entry = |rel: &str, kind| TreeEntry {
            rel: rel.into(),
            kind,
            mode: 0o100644,
            content: ContentRef::Unavailable(crate::context::ContentUnavailable::NotCaptured),
        };
        let entries = [entry("src", PathKind::Directory), entry("src/old.rs", PathKind::Regular)];
        let tree =
            Tree::build(&model, FilesView::Merged, &all(&model), FilesSource::Pinned { root: 0, entries: &entries });
        let new = &tree.nodes[tree.find_by_key(&in_root(&model, 0, "src/new.rs", PathKind::Regular)).unwrap()];
        assert!(new.activity_only && !new.removed);
        assert!(tree.find_by_key(&in_root(&model, 0, "src/old.rs", PathKind::Regular)).is_some());
        assert!(
            tree.find_by_key(&in_root(&model, 0, "Cargo.toml", PathKind::Regular)).is_none(),
            "the working shape is replaced"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn file_activity_at_a_pinned_directory_path_gets_its_own_file_row() {
        let root = temp_root("pinned-dir").canonicalize().unwrap();
        let mut model = Model::new(vec![root.clone()]);
        push_event(&mut model, Model::YOU, PathBuf::from("config"), Scope::Project(0));
        model.events[0].detail = EventDetail::Written { content: "draft\n".into() };
        push_event(&mut model, Model::YOU, PathBuf::from("config"), Scope::Project(0));
        let entry = |rel: &str, kind| TreeEntry {
            rel: rel.into(),
            kind,
            mode: 0o100644,
            content: ContentRef::Unavailable(crate::context::ContentUnavailable::NotCaptured),
        };
        let entries = [entry("config", PathKind::Directory), entry("config/settings.toml", PathKind::Regular)];
        let tree =
            Tree::build(&model, FilesView::Merged, &all(&model), FilesSource::Pinned { root: 0, entries: &entries });
        let file = &tree.nodes[tree.find_by_key(&in_root(&model, 0, "config", PathKind::Regular)).unwrap()];
        let dir = &tree.nodes[tree.find_by_key(&in_root(&model, 0, "config", PathKind::Directory)).unwrap()];
        assert_eq!(file.events, vec![0], "written text belongs to a file, not the pinned directory");
        assert!(file.activity_only && !file.is_dir);
        assert_eq!(dir.events, vec![1], "evidence-free activity follows the source's kind");
        assert!(!dir.activity_only);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_historical_source_never_lists_another_checkouts_disk() {
        let (a, b) = (temp_root("hist-a").canonicalize().unwrap(), temp_root("hist-b").canonicalize().unwrap());
        fs::write(b.join("today.txt"), "").unwrap();
        let mut model = Model::new(vec![a.clone(), b.clone()]);
        crate::disk::list_now(&mut model);
        let entries = [TreeEntry {
            rel: "src/old.rs".into(),
            kind: PathKind::Regular,
            mode: 0o100644,
            content: ContentRef::Unavailable(crate::context::ContentUnavailable::NotCaptured),
        }];
        let pinned =
            Tree::build(&model, FilesView::Separate, &all(&model), FilesSource::Pinned { root: 0, entries: &entries });
        assert!(
            pinned.find_by_key(&in_root(&model, 1, "today.txt", PathKind::Regular)).is_some(),
            "a pin keeps other checkouts live"
        );
        let historical = Tree::build(
            &model,
            FilesView::Separate,
            &all(&model),
            FilesSource::Historical { root: 0, entries: &entries },
        );
        assert!(historical.find_by_key(&in_root(&model, 0, "src/old.rs", PathKind::Regular)).is_some());
        assert!(
            historical
                .nodes
                .iter()
                .all(|n| !matches!(&n.key, NodeKey::File { owner: FileOwner::Checkout(c), .. } if c.0 == b)),
            "no row of today's other checkout in a historical view"
        );
        assert_eq!(historical.files.len(), 1, "only the historical checkout's group");
        fs::remove_dir_all(a).unwrap();
        fs::remove_dir_all(b).unwrap();
    }

    #[test]
    fn mcp_section_keeps_server_and_tool_separate_and_filters_hidden_calls() {
        let root = temp_root("mcp");
        let (mut model, who) = model_with_main(root.clone());
        push_event(&mut model, who, PathBuf::from("github/create_issue"), Scope::Mcp);
        let tree = build(&model, FilesView::Merged);
        let mut state = ExpandState::default();
        state.expand_all();
        let rows = build_rows(&model, &tree, &state);
        let section = rows.iter().position(|row| matches!(row, Row::Section("mcp"))).unwrap();
        let Row::Node(server) = rows[section + 1] else { panic!("missing server") };
        let Row::Node(tool) = rows[section + 2] else { panic!("missing tool") };
        assert_eq!(tree.nodes[server].name, "github");
        assert!(tree.nodes[server].is_dir);
        assert_eq!(tree.nodes[tool].name, "create_issue");
        assert_eq!(tree.nodes[tool].parent, Some(server));
        assert_eq!(tree.nodes[tool].events, vec![0]);
        model.session_filter.insert(1);
        assert!(!build_rows(&model, &tree, &state).iter().any(|row| matches!(row, Row::Section("mcp"))));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn remote_host_events_survive_compaction_with_and_without_path_events() {
        for with_path in [false, true] {
            let root = temp_root(if with_path { "remote-path" } else { "remote-host" });
            let (mut model, who) = model_with_main(root.clone());
            push_event(&mut model, who, PathBuf::from("ssh://h"), Scope::Remote);
            if with_path {
                push_event(&mut model, who, PathBuf::from("ssh://h/etc/x"), Scope::Remote);
            }
            let tree = build(&model, FilesView::Merged);
            let host = tree.mounts.iter().copied().find(|&idx| tree.nodes[idx].name == "ssh://h").unwrap();
            assert!(tree.nodes[host].is_dir);
            let target = tree.nodes[host].children.iter().copied().find(|&idx| tree.nodes[idx].name == "$").unwrap();
            assert_eq!(tree.nodes[target].events, vec![0]);
            if with_path {
                let path =
                    tree.nodes[host].children.iter().copied().find(|&idx| tree.nodes[idx].name == "etc").unwrap();
                assert_eq!(tree.nodes[path].events, vec![1]);
            }
            fs::remove_dir_all(root).unwrap();
        }
    }

    fn push_event(model: &mut Model, who: ParticipantId, rel: PathBuf, scope: Scope) {
        let now = chrono::Utc::now();
        model.events.push(FileEvent {
            who,
            rel,
            scope,
            kind: TouchKind::Read,
            source: TouchSource::Tool("read".into()),
            start: now,
            end: now,
            tool_call_id: None,
            detail: EventDetail::None,
            context: Default::default(),
            time_evidence: crate::context::TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        });
    }

    fn fold_fixture() -> (Model, crate::model::Ts) {
        let root = PathBuf::from("/project");
        let mut model = Model::new(vec![root.clone()]);
        let now = chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        for i in 0..20 {
            let title = format!("s{i}");
            let file = root.join(format!("{title}.jsonl"));
            let at = now - chrono::Duration::hours(i + 1);
            let main =
                model.get_or_create_participant(&file, ParticipantKind::Main, title.clone(), Some(i as usize), None);
            model.sessions.push(Session {
                file,
                id: String::new(),
                title,
                cwd: root.clone(),
                start: at,
                last_seen: at,
                end: None,
                main,
            });
        }
        (model, now)
    }

    #[test]
    fn session_fold_respects_budget_and_live_window() {
        let (model, now) = fold_fixture();
        let tree = build(&model, FilesView::Merged);
        for (budget, minutes, keep) in [(12, 1440, 20), (12, 90, 12), (0, 150, 2)] {
            let session_fold = Some(SessionFold { budget, live_since: now - chrono::Duration::minutes(minutes) });
            let state = ExpandState { session_fold, ..Default::default() };
            assert_eq!(session_rows(&model, &state), ((0..keep).collect(), (keep..20).collect()));
            let rows = build_rows(&model, &tree, &state);
            let folds: Vec<_> = rows.iter().enumerate().filter_map(|(i, r)| (*r == Row::Fold).then_some(i)).collect();
            if keep == 20 {
                assert!(folds.is_empty());
            } else {
                assert_eq!(folds, [2 + keep]);
                assert_eq!(rows[folds[0] + 1], Row::Section("files"));
            }
        }
        let state = ExpandState::default();
        assert_eq!(session_rows(&model, &state), ((0..20).collect(), Vec::new()));
        assert!(!build_rows(&model, &tree, &state).contains(&Row::Fold));
    }

    #[test]
    fn session_fold_applies_action_filter_before_budget() {
        let (mut model, now) = fold_fixture();
        let main = model.sessions[15].main;
        push_event(&mut model, main, PathBuf::from("Cargo.toml"), Scope::Project(0));
        model.action_filter =
            Some(crate::filter::ActionFilter { actions: [crate::filter::Action::Read].into(), ..Default::default() });
        let state = ExpandState {
            session_fold: Some(SessionFold { budget: 12, live_since: now - chrono::Duration::minutes(90) }),
            ..Default::default()
        };
        assert_eq!(session_rows(&model, &state), (vec![15], Vec::new()));
        let tree = build(&model, FilesView::Merged);
        let rows = build_rows(&model, &tree, &state);
        assert_eq!(&rows[1..4], &[Row::Participant(Model::YOU, 0), Row::Participant(main, 0), Row::Section("files")]);
    }

    #[test]
    fn touching_participants_marks_toucher_and_its_session_main() {
        let root = temp_root("touching");
        let (mut model, main) = model_with_main(root.clone());
        let sub = model.get_or_create_participant(
            &root.join("sub.jsonl"),
            ParticipantKind::Subagent,
            "sub".into(),
            Some(0),
            Some(main),
        );
        model.participants[sub.0].session = Some(0);
        let file = root.join("other.jsonl");
        let other = model.get_or_create_participant(&file, ParticipantKind::Main, "other".into(), None, None);
        model.participants[other.0].session = Some(1);
        let now = chrono::Utc::now();
        model.sessions.push(Session {
            file,
            id: String::new(),
            title: "other".into(),
            cwd: root.clone(),
            start: now,
            last_seen: now,
            end: None,
            main: other,
        });
        push_event(&mut model, sub, PathBuf::from("src/ui/b.rs"), Scope::Project(0));
        let tree = build(&model, FilesView::Merged);
        let file_row = Row::Node(tree.find_by_key(&in_root(&model, 0, "src/ui/b.rs", PathKind::Regular)).unwrap());
        let touched = touching_participants(&model, &tree, Some(file_row));
        assert!(touched[sub.0]);
        assert!(touched[main.0]);
        assert!(!touched[other.0]);
        assert!(!touched[Model::YOU.0]);
        let dir_row = Row::Node(tree.find_by_key(&in_root(&model, 0, "src", PathKind::Directory)).unwrap());
        assert_eq!(touching_participants(&model, &tree, Some(dir_row)), touched);
        for row in [Some(Row::Section("files")), Some(Row::Participant(main, 0)), None] {
            assert!(touching_participants(&model, &tree, row).iter().all(|&marked| !marked));
        }
        model.session_filter = HashSet::from([1]);
        assert!(touching_participants(&model, &tree, Some(file_row)).iter().all(|&marked| !marked));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn action_filter_hides_sessions_and_subagents_without_matching_events() {
        let root = temp_root("action-filter-rows");
        let (mut model, main) = model_with_main(root.clone());
        let sub = model.get_or_create_participant(
            &root.join("sub.jsonl"),
            ParticipantKind::Subagent,
            "sub".into(),
            Some(0),
            Some(main),
        );
        model.participants[sub.0].session = Some(0);
        let idle = model.get_or_create_participant(
            &root.join("idle.jsonl"),
            ParticipantKind::Advisor,
            "idle".into(),
            Some(0),
            Some(main),
        );
        model.participants[idle.0].session = Some(0);
        let file = root.join("other.jsonl");
        let other = model.get_or_create_participant(&file, ParticipantKind::Main, "other".into(), None, None);
        model.participants[other.0].session = Some(1);
        let now = chrono::Utc::now();
        model.sessions.push(Session {
            file,
            id: String::new(),
            title: "other".into(),
            cwd: root.clone(),
            start: now,
            last_seen: now,
            end: None,
            main: other,
        });
        push_event(&mut model, sub, PathBuf::from("src/ui/b.rs"), Scope::Project(0));
        push_event(&mut model, other, PathBuf::from("Cargo.toml"), Scope::Project(0));
        model.events.last_mut().unwrap().source = TouchSource::Tool("write".into());

        let tree = build(&model, FilesView::Merged);
        let mut state = ExpandState::default();
        state.expanded_sessions.insert(0);
        let participants = |model: &Model| {
            build_rows(model, &tree, &state)
                .into_iter()
                .filter_map(|row| match row {
                    Row::Participant(pid, _) => Some(pid),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };

        let unfiltered = participants(&model);
        for pid in [Model::YOU, main, sub, idle, other] {
            assert!(unfiltered.contains(&pid));
        }

        model.action_filter =
            Some(crate::filter::ActionFilter { actions: [crate::filter::Action::Read].into(), ..Default::default() });
        assert_eq!(participants(&model), vec![Model::YOU, main, sub]);

        model.action_filter =
            Some(crate::filter::ActionFilter { actions: [crate::filter::Action::Eval].into(), ..Default::default() });
        assert_eq!(participants(&model), vec![Model::YOU]);
        fs::remove_dir_all(root).unwrap();
    }

    fn node_names(tree: &Tree, rows: &[Row]) -> Vec<String> {
        rows.iter()
            .filter_map(|r| match r {
                Row::Node(idx) => Some(tree.nodes[*idx].name.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn default_rows_show_only_top_level_files_entries() {
        let root = temp_root("default");
        let (model, _) = model_with_main(root);
        let tree = build(&model, FilesView::Merged);
        let rows = build_rows(&model, &tree, &ExpandState::default());
        let names = node_names(&tree, &rows);
        assert!(names.contains(&"src".to_string()));
        assert!(names.contains(&"Cargo.toml".to_string()));
        assert!(!names.contains(&"a.rs".to_string()), "src should start collapsed: {names:?}");
    }

    #[test]
    fn separate_worktrees_have_distinct_files_nodes_and_events() {
        let a = temp_root("worktree-a").canonicalize().unwrap();
        let b = temp_root("worktree-b").canonicalize().unwrap();
        let mut model = Model::new(vec![a, b]);
        push_event(&mut model, Model::YOU, PathBuf::from("src/a.rs"), Scope::Project(0));
        push_event(&mut model, Model::YOU, PathBuf::from("src/a.rs"), Scope::Project(1));
        crate::disk::list_now(&mut model);

        let tree = build(&model, FilesView::Separate);
        assert_eq!(tree.files.len(), 2);
        for i in 0..2 {
            let wrapper = &tree.nodes[tree.files[i]];
            assert_eq!(wrapper.name, model.roots[i].label);
            assert_eq!(wrapper.key, NodeKey::checkout_root(&model, i));
            assert_eq!(wrapper.depth, 0);
            assert_eq!(wrapper.parent, None);
            assert_eq!(wrapper.events, vec![i]);
            let file = &tree.nodes[tree.find_by_key(&in_root(&model, i, "src/a.rs", PathKind::Regular)).unwrap()];
            assert_eq!(file.name, "a.rs");
            assert_eq!(file.events, vec![i]);
        }
    }

    #[test]
    fn merged_worktrees_share_rows_and_mark_partial_presence() {
        let a = temp_root("merged-a").canonicalize().unwrap();
        let b = temp_root("merged-b").canonicalize().unwrap();
        fs::write(b.join("only_b.rs"), "").unwrap();
        let mut model = Model::new(vec![a, b]);
        push_event(&mut model, Model::YOU, PathBuf::from("src/a.rs"), Scope::Project(0));
        push_event(&mut model, Model::YOU, PathBuf::from("src/a.rs"), Scope::Project(1));
        push_event(&mut model, Model::YOU, PathBuf::from("gone.rs"), Scope::Project(0));
        crate::disk::list_now(&mut model);

        let merged_tree = build(&model, FilesView::Merged);
        let shared = &merged_tree.nodes[merged_tree.find_by_key(&merged("src/a.rs", PathKind::Regular)).unwrap()];
        assert_eq!(shared.events, vec![0, 1]);
        assert_eq!(shared.present_in, vec![0, 1]);
        let only_b = &merged_tree.nodes[merged_tree.find_by_key(&merged("only_b.rs", PathKind::Regular)).unwrap()];
        assert_eq!(only_b.present_in, vec![1]);
        assert!(!only_b.removed);
        let gone = &merged_tree.nodes[merged_tree.find_by_key(&merged("gone.rs", PathKind::Regular)).unwrap()];
        assert!(!gone.removed, "an edit alone does not mean the path was removed");
        assert!(gone.present_in.is_empty());
        assert!(merged_tree.nodes.iter().all(|n| model.roots.iter().all(|r| n.name != r.label)));

        let separate = build(&model, FilesView::Separate);
        let idx = equivalent_node(&model, &separate, &merged("only_b.rs", PathKind::Regular)).unwrap();
        assert_eq!(separate.nodes[idx].key, in_root(&model, 1, "only_b.rs", PathKind::Regular));
        let idx = equivalent_node(&model, &merged_tree, &in_root(&model, 0, "src/a.rs", PathKind::Regular)).unwrap();
        assert_eq!(merged_tree.nodes[idx].key, merged("src/a.rs", PathKind::Regular));
        assert_eq!(equivalent_node(&model, &merged_tree, &NodeKey::checkout_root(&model, 0)), None);
    }

    #[test]
    fn nested_worktree_is_walked_only_under_its_own_root() {
        let outer = temp_root("nested-outer").canonicalize().unwrap();
        let inner = outer.join("nested");
        fs::create_dir_all(inner.join("src")).unwrap();
        fs::write(inner.join("src/a.rs"), "inner").unwrap();
        let mut model = Model::new(vec![outer, inner.canonicalize().unwrap()]);
        crate::disk::list_now(&mut model);

        let tree = build(&model, FilesView::Separate);
        assert_eq!(tree.files.len(), 2);
        assert!(tree.find_by_key(&in_root(&model, 0, "nested", PathKind::Directory)).is_none());
        assert!(tree.find_by_key(&in_root(&model, 0, "nested/src/a.rs", PathKind::Regular)).is_none());
        assert!(tree.find_by_key(&in_root(&model, 0, "src/a.rs", PathKind::Regular)).is_some());
        assert!(tree.find_by_key(&in_root(&model, 1, "src/a.rs", PathKind::Regular)).is_some());
    }

    #[test]
    fn mounts_section_only_appears_with_events_and_compacts_common_prefix() {
        let root = temp_root("mounts");
        let (mut model, who) = model_with_main(root);
        let tree_empty = build(&model, FilesView::Merged);
        let rows_empty = build_rows(&model, &tree_empty, &ExpandState::default());
        assert!(!rows_empty.iter().any(|r| matches!(r, Row::Section("mounts"))));

        let home = PathBuf::from(std::env::var("HOME").unwrap());
        push_event(&mut model, who, home.join("x/y/one.txt"), Scope::External);
        push_event(&mut model, who, home.join("x/y/two.txt"), Scope::External);
        let tree = build(&model, FilesView::Merged);
        let rows = build_rows(&model, &tree, &ExpandState::default());
        assert!(rows.iter().any(|r| matches!(r, Row::Section("mounts"))));
        assert_eq!(tree.mounts.len(), 1);
        assert_eq!(tree.nodes[tree.mounts[0]].name, "~/x/y");
        assert_eq!(tree.nodes[tree.mounts[0]].children.len(), 2);
    }

    #[test]
    fn auto_open_expands_dirs_touched_by_the_focused_row_only() {
        let root = temp_root("autoopen");
        let (mut model, who) = model_with_main(root);
        push_event(&mut model, who, PathBuf::from("src/ui/b.rs"), Scope::Project(0));
        let tree = build(&model, FilesView::Merged);

        let main_row = Row::Participant(model.sessions[0].main, 0);
        let focus = focus_of(&model, main_row);
        let mut state = ExpandState { auto_open: auto_open_nodes(&model, &tree, &focus), ..ExpandState::default() };
        let rows = build_rows(&model, &tree, &state);
        assert!(node_names(&tree, &rows).contains(&"b.rs".to_string()));

        state.auto_open = HashSet::new();
        let rows_no_focus = build_rows(&model, &tree, &state);
        assert!(!node_names(&tree, &rows_no_focus).contains(&"b.rs".to_string()));
    }

    #[test]
    fn explicit_toggle_collapses_a_dir_that_auto_open_opened() {
        // Regression: `is_dir_expanded` must let an explicit user toggle override `auto_open`,
        // and `toggle_dir` must compute its "currently open" baseline including `auto_open` —
        // otherwise Space on an auto-opened dir is a no-op (or takes two presses).
        let root = temp_root("override-beats-autoopen");
        let (mut model, who) = model_with_main(root);
        push_event(&mut model, who, PathBuf::from("src/ui/b.rs"), Scope::Project(0));
        let tree = build(&model, FilesView::Merged);

        let focus = focus_of(&model, Row::Participant(model.sessions[0].main, 0));
        let mut state = ExpandState { auto_open: auto_open_nodes(&model, &tree, &focus), ..ExpandState::default() };
        let src_idx = tree.files.iter().copied().find(|&i| tree.nodes[i].name == "src").unwrap();
        assert!(state.is_dir_expanded(&tree, src_idx), "auto_open should open src");

        state.toggle_dir(&tree, src_idx);
        assert!(!state.is_dir_expanded(&tree, src_idx), "one explicit toggle must collapse an auto-opened dir");

        let rows = build_rows(&model, &tree, &state);
        assert!(!node_names(&tree, &rows).contains(&"b.rs".to_string()));
    }

    #[test]
    fn refocus_is_sticky_for_node_and_section_rows_but_not_for_participant_rows() {
        // Regression: the sticky-focus logic lives in `ExpandState::refocus`, exercised
        // directly here rather than reimplemented in the test (App::land_on is a thin wrapper
        // around it plus row-list bookkeeping that isn't unit-testable without a real Tree/Model).
        let root = temp_root("refocus-sticky");
        let (mut model, who) = model_with_main(root);
        push_event(&mut model, who, PathBuf::from("src/ui/b.rs"), Scope::Project(0));
        let tree = build(&model, FilesView::Merged);
        let mut state = ExpandState::default();

        let main_row = Row::Participant(model.sessions[0].main, 0);
        state.refocus(&model, &tree, &all(&model), Some(main_row));
        assert!(node_names(&tree, &build_rows(&model, &tree, &state)).contains(&"b.rs".to_string()));

        // Landing on a Node row (the user browsing into the dirs that just opened) must not
        // clear auto_focus, or the files it revealed would vanish out from under the cursor.
        let src_idx = tree.files.iter().copied().find(|&i| tree.nodes[i].name == "src").unwrap();
        state.refocus(&model, &tree, &all(&model), Some(Row::Node(src_idx)));
        assert!(
            node_names(&tree, &build_rows(&model, &tree, &state)).contains(&"b.rs".to_string()),
            "browsing into a Node row must not collapse the auto-opened dirs"
        );

        // Landing on a Section row: same (sticky).
        state.refocus(&model, &tree, &all(&model), Some(Row::Section("files")));
        assert!(node_names(&tree, &build_rows(&model, &tree, &state)).contains(&"b.rs".to_string()));

        // Landing back on You (a Participant row) does refresh focus, clearing it.
        state.refocus(&model, &tree, &all(&model), Some(Row::Participant(Model::YOU, 0)));
        assert!(!node_names(&tree, &build_rows(&model, &tree, &state)).contains(&"b.rs".to_string()));
    }

    #[test]
    fn collapse_all_closes_dirs_even_while_still_on_the_focused_session_row() {
        // Regression: zM must mean "closed now", not "closed until the next unrelated
        // recompute reopens it" — `refresh_auto_open` (what a pure toggle like zM/zR/`T`/`a`
        // calls, as opposed to `refocus`) must not resurrect a cleared `auto_focus`.
        let root = temp_root("zm-clears-focus");
        let (mut model, who) = model_with_main(root);
        push_event(&mut model, who, PathBuf::from("src/ui/b.rs"), Scope::Project(0));
        let tree = build(&model, FilesView::Merged);
        let mut state = ExpandState::default();

        state.refocus(&model, &tree, &all(&model), Some(Row::Participant(model.sessions[0].main, 0)));
        assert!(node_names(&tree, &build_rows(&model, &tree, &state)).contains(&"b.rs".to_string()));

        state.collapse_all();
        // No `refocus` call: simulates zM firing as a pure toggle while the cursor is still
        // parked on the same session row, exactly like `App::refresh_rows` would drive it.
        state.refresh_auto_open(&model, &tree, &all(&model));
        assert!(
            !node_names(&tree, &build_rows(&model, &tree, &state)).contains(&"b.rs".to_string()),
            "zM must close dirs auto_open had opened, even while still on that session's row"
        );
    }

    #[test]
    fn expand_all_and_collapse_all_toggle_every_dir() {
        let root = temp_root("expandall");
        let (mut model, who) = model_with_main(root);
        push_event(&mut model, who, PathBuf::from("src/ui/b.rs"), Scope::Project(0));
        let tree = build(&model, FilesView::Merged);

        let mut state = ExpandState::default();
        state.expand_all();
        let rows = build_rows(&model, &tree, &state);
        assert!(node_names(&tree, &rows).contains(&"b.rs".to_string()));

        state.collapse_all();
        let rows2 = build_rows(&model, &tree, &state);
        assert!(!node_names(&tree, &rows2).contains(&"b.rs".to_string()));
    }

    #[test]
    fn zc_on_file_closes_parent_and_returns_it() {
        let root = temp_root("zc-file");
        let (model, _) = model_with_main(root);
        let tree = build(&model, FilesView::Merged);
        let src = tree.nodes.iter().position(|n| n.name == "src" && n.is_dir).unwrap();
        let a_rs = tree.nodes.iter().position(|n| n.name == "a.rs").unwrap();
        let mut state = ExpandState::default();
        state.expand_all();

        assert_eq!(state.fold(&model, &tree, Row::Node(a_rs), false, false), Some(Row::Node(src)));
        assert!(!state.is_dir_expanded(&tree, src));
    }

    #[test]
    fn zc_on_collapsed_dir_escalates_to_parent() {
        let root = temp_root("zc-dir");
        let (model, _) = model_with_main(root);
        let tree = build(&model, FilesView::Merged);
        let src = tree.nodes.iter().position(|n| n.name == "src" && n.is_dir).unwrap();
        let ui = tree.nodes.iter().position(|n| n.name == "ui" && n.is_dir).unwrap();
        let mut state = ExpandState::default();
        state.expand_all();

        assert_eq!(state.fold(&model, &tree, Row::Node(ui), false, false), None);
        assert!(!state.is_dir_expanded(&tree, ui));
        assert_eq!(state.fold(&model, &tree, Row::Node(ui), false, false), Some(Row::Node(src)));
        assert!(!state.is_dir_expanded(&tree, src));
    }

    #[test]
    fn zc_recursive_then_zo_reopens_one_level_only() {
        let root = temp_root("zc-recursive");
        let (model, _) = model_with_main(root);
        let tree = build(&model, FilesView::Merged);
        let src = tree.nodes.iter().position(|n| n.name == "src" && n.is_dir).unwrap();
        let mut state = ExpandState::default();
        state.expand_all();
        state.fold(&model, &tree, Row::Node(src), false, true);
        state.fold(&model, &tree, Row::Node(src), true, false);

        let names = node_names(&tree, &build_rows(&model, &tree, &state));
        assert!(names.contains(&"ui".to_string()));
        assert!(names.contains(&"a.rs".to_string()));
        assert!(!names.contains(&"b.rs".to_string()));
    }

    #[test]
    fn zo_recursive_opens_every_descendant() {
        let root = temp_root("zo-recursive");
        let (model, _) = model_with_main(root);
        let tree = build(&model, FilesView::Merged);
        let src = tree.nodes.iter().position(|n| n.name == "src" && n.is_dir).unwrap();
        let mut state = ExpandState::default();
        state.fold(&model, &tree, Row::Node(src), true, true);

        assert!(node_names(&tree, &build_rows(&model, &tree, &state)).contains(&"b.rs".to_string()));
    }

    #[test]
    fn zc_on_subagent_collapses_session_and_returns_main_row() {
        let root = temp_root("zc-subagent");
        let (mut model, _) = model_with_main(root.clone());
        let sub = model.get_or_create_participant(
            &root.join("sub.jsonl"),
            ParticipantKind::Subagent,
            "sub".into(),
            None,
            None,
        );
        model.participants[sub.0].session = Some(0);
        let tree = build(&model, FilesView::Merged);
        let mut state = ExpandState::default();
        state.expanded_sessions.insert(0);

        assert_eq!(
            state.fold(&model, &tree, Row::Participant(sub, 1), false, false),
            Some(Row::Participant(model.sessions[0].main, 0))
        );
        assert!(state.expanded_sessions.is_empty());
    }

    #[test]
    fn participant_rows_order_sessions_by_latest_activity() {
        let root = temp_root("latest-activity");
        let mut model = Model::new(vec![root.clone()]);
        let t0 = chrono::Utc::now();
        let at = |secs| t0 + chrono::Duration::seconds(secs);
        let mut push = |name: &str, start, last_seen| {
            let file = root.join(format!("{name}.jsonl"));
            let who = model.get_or_create_participant(&file, ParticipantKind::Main, "main".into(), None, None);
            model.participants[who.0].session = Some(model.sessions.len());
            model.sessions.push(Session {
                file,
                id: String::new(),
                title: name.into(),
                cwd: root.clone(),
                start,
                last_seen,
                end: None,
                main: who,
            });
            who
        };
        // Discovery order deliberately differs from activity order.
        let old = push("old", at(0), at(10));
        let newest = push("newest", at(0), at(30));
        let never = push("never", at(40), chrono::DateTime::<chrono::Utc>::MIN_UTC);
        let tie_older_start = push("tie-a", at(0), at(20));
        let tie_newer_start = push("tie-b", at(5), at(20));
        let sub = model.get_or_create_participant(
            &root.join("newest/sub.jsonl"),
            ParticipantKind::Subagent,
            "sub".into(),
            Some(1),
            Some(newest),
        );
        let tree = build(&model, FilesView::Merged);
        let mut state = ExpandState::default();
        state.expanded_sessions.insert(1);

        let participants: Vec<Row> =
            build_rows(&model, &tree, &state).into_iter().filter(|r| matches!(r, Row::Participant(..))).collect();
        assert_eq!(
            participants,
            vec![
                Row::Participant(Model::YOU, 0),
                Row::Participant(newest, 0),
                Row::Participant(sub, 1),
                Row::Participant(tie_newer_start, 0),
                Row::Participant(tie_older_start, 0),
                Row::Participant(old, 0),
                Row::Participant(never, 0),
            ]
        );
    }
}
