//! `:` command actions: activity scope, target checkout, tree source, read-only content and
//! the explicit live editor. Every command validates first; a rejected one changes nothing.

use std::path::{Component, Path, PathBuf};

use antty::cmdline::{Command, HistoryArg, ScopeArg};
use antty::context::{CheckoutId, HeadState, PathKind};
use antty::git::{ContentRef, GitAnswer, GitRequest};
use antty::projection::{ActivityScope, TreeSource};
use antty::tree::{FileOwner, NodeKey, Row};

use crate::App;
use crate::ui::content::{ContentLoad, ContentView};
use crate::ui::context::{ContextEntry, ContextPicker, PickerPurpose};
use crate::ui::{self, GitOp, Mode};

impl App {
    /// Returns true to quit.
    pub(super) fn execute_command(&mut self, command: Command) -> bool {
        match command {
            Command::History(HistoryArg::Cursor) => self.enter_history(None),
            Command::History(HistoryArg::At(at)) => self.enter_history(Some(at)),
            command => return self.execute_command_at(command, self.target),
        }
        false
    }

    pub(super) fn execute_command_at(&mut self, command: Command, root: usize) -> bool {
        self.execute_command_at_labeled(command, root, Vec::new())
    }

    pub(super) fn execute_command_at_labeled(&mut self, command: Command, root: usize, labels: Vec<String>) -> bool {
        match command {
            Command::Quit => return true,
            Command::Scope(ScopeArg::Picker) => self.open_context_picker(PickerPurpose::Scope),
            Command::Scope(ScopeArg::All) => self.set_scope(ActivityScope::All),
            Command::Scope(ScopeArg::Unknown) => self.set_scope(ActivityScope::Unknown),
            Command::Scope(ScopeArg::Outside) => {
                if matches!(self.spec.activity, ActivityScope::All | ActivityScope::Unknown) {
                    self.ui.flash = Some("choose a branch or interval first (:scope); outside excludes it".into());
                } else {
                    self.set_scope(ActivityScope::outside(self.spec.activity.clone()));
                }
            }
            Command::Scope(ScopeArg::Ref(full_ref)) => {
                let observed = self.model.context_history.contexts.values().any(|c| {
                    self.model.checkout_root(&c.checkout) == Some(root)
                        && matches!(&c.head, HeadState::Symbolic { full_ref: r, .. } if *r == full_ref)
                });
                if observed {
                    let checkout = self.checkout_id(root);
                    self.set_scope(ActivityScope::ObservedRef { checkout, full_ref });
                } else {
                    self.ui.flash = Some(format!(
                        "no recorded activity on {full_ref} in {}; :checkout chooses another checkout",
                        self.model.roots[root].label
                    ));
                }
            }
            Command::Checkout => self.open_context_picker(PickerPurpose::Checkout),
            Command::TreeWork => {
                self.leave_history_for_tree();
                if matches!(self.git_pending, Some((_, GitOp::Tree { .. }))) {
                    self.git_pending = None;
                }
                self.spec.source = TreeSource::Working;
                self.pinned = None;
                self.rebuild();
                self.ui.flash = Some("tree: working".into());
            }
            Command::TreeRef(revision) => {
                self.leave_history_for_tree();
                self.request_tree(root, revision, labels.into_iter().next());
            }
            Command::Compare(endpoints) => self.request_compare(root, endpoints, labels.try_into().ok()),
            Command::FollowMoves => self.open_moves(),
            Command::ToggleContextPanel => {
                self.ui.sidebar.toggle_context();
                let message = if !self.ui.sidebar.context_requested() {
                    "Context panel disabled".into()
                } else if self.layout.status_area.width < antty::tui::STATS_MIN_WIDTH {
                    format!("Context panel enabled (needs {} columns)", antty::tui::STATS_MIN_WIDTH)
                } else if self.ui.view_mode() == crate::ui::Mode::Stats {
                    "Context panel enabled (after Stats popup closes)".into()
                } else {
                    "Context panel enabled".into()
                };
                self.ui.flash = Some(message);
            }
            Command::History(HistoryArg::Cursor) => self.enter_history_at(root, None),
            Command::History(HistoryArg::At(at)) => self.enter_history_at(root, Some(at)),
            Command::History(HistoryArg::Off) => {
                if self.exit_history() {
                    self.ui.flash = Some("history off: live view restored".into());
                }
            }
            Command::EditLive => self.edit_live(),
        }
        false
    }

    fn checkout_id(&self, root: usize) -> CheckoutId {
        CheckoutId(self.model.roots[root].path.clone())
    }

    fn set_scope(&mut self, scope: ActivityScope) {
        self.spec.activity = scope;
        self.ui.last_applied = Some(ui::Immersion::Scope);
        self.ui.context_picker = None;
        if self.ui.mode == Mode::Context {
            self.ui.mode = self.ui.context_back;
        }
        self.rebuild();
        // A blank chart would read as an empty scope: keep the window only if it shows some.
        let has_activity = crate::model_time_range(&self.model, &self.projection).is_some();
        if has_activity && !self.view.activity_in_view(self.layout.gantt_width.into()) {
            self.fit();
        }
    }

    fn open_context_picker(&mut self, purpose: PickerPurpose) {
        self.ui.context_back = self.ui.mode;
        self.ui.context_picker = Some(ContextPicker::open(&self.model, purpose, &self.spec.activity, self.target));
        self.ui.mode = Mode::Context;
    }

    pub(super) fn apply_context_choice(&mut self, entry: ContextEntry) {
        let purpose = self.ui.context_picker.as_ref().map_or(PickerPurpose::Scope, |p| p.purpose);
        self.apply_context_choice_for(purpose, entry);
    }

    pub(super) fn apply_context_choice_for(&mut self, purpose: PickerPurpose, entry: ContextEntry) {
        if purpose == PickerPurpose::Checkout {
            if let ContextEntry::Checkout(root) = entry {
                self.target = root;
                self.retarget_history(root);
                self.ui.context_picker = None;
                if self.ui.mode == Mode::Context {
                    self.ui.mode = self.ui.context_back;
                }
                self.ui.flash = Some(format!("target checkout: {}", self.model.roots[root].label));
            }
            return;
        }
        match entry {
            ContextEntry::All => self.set_scope(ActivityScope::All),
            ContextEntry::Checkout(root) => {
                self.target = root;
                self.set_scope(ActivityScope::Checkout(self.checkout_id(root)));
            }
            ContextEntry::Ref { root, full_ref: Some(full_ref) } => {
                self.target = root;
                self.set_scope(ActivityScope::ObservedRef { checkout: self.checkout_id(root), full_ref });
            }
            ContextEntry::Ref { full_ref: None, .. } => {
                self.ui.flash = Some("detached or non-Git intervals have no ref; Space lists them".into());
            }
            ContextEntry::Interval { root, id } => {
                self.target = root;
                self.set_scope(ActivityScope::Context(id));
            }
            ContextEntry::Outside if matches!(self.spec.activity, ActivityScope::Outside(_)) => {
                self.set_scope(self.spec.activity.clone());
            }
            ContextEntry::Outside => self.set_scope(ActivityScope::outside(self.spec.activity.clone())),
            ContextEntry::Unknown => self.set_scope(ActivityScope::Unknown),
        }
    }

    fn send_git(&mut self, request: impl FnOnce(u64) -> GitRequest, op: GitOp) -> bool {
        let Some(tx) = &self.git_tx else {
            self.ui.flash = Some("Git queries unavailable".into());
            return false;
        };
        self.git_next += 1;
        if tx.send(request(self.git_next)).is_err() {
            self.ui.flash = Some("Git queries unavailable".into());
            return false;
        }
        // The latest request wins; earlier replies may only have warmed the worker cache.
        self.git_pending = Some((self.git_next, op));
        true
    }

    fn request_tree(&mut self, root: usize, revision: String, label: Option<String>) {
        let checkout = self.checkout_id(root);
        let op = GitOp::Tree { revision: revision.clone(), root, label };
        if self.send_git(|request_id| GitRequest::ResolveTree { request_id, checkout, revision }, op) {
            self.ui.flash = Some(format!("resolving tree in {}…", self.model.roots[root].label));
        }
    }

    pub(super) fn handle_git_result(&mut self, request_id: u64, result: Result<GitAnswer, String>) -> bool {
        if self.is_git_actions_reply(request_id) {
            return self.handle_git_actions_reply(result);
        }
        if self.is_history_reply(request_id) {
            return self.handle_history_reply(result);
        }
        if self.is_drift_reply(request_id) {
            return self.handle_drift_reply(request_id, result);
        }
        if self.is_file_review_reply(request_id) {
            return self.handle_file_review_reply(request_id, result);
        }
        let Some((pending, op)) = self.git_pending.take() else { return false };
        if pending != request_id {
            self.git_pending = Some((pending, op));
            return false;
        }
        match (op, result) {
            (GitOp::Tree { root, label: chosen, .. }, Ok(GitAnswer::Tree { label, commit, tree, entries })) => {
                let short = &commit.as_str()[..7];
                let label = if let Some(mut chosen) = chosen {
                    // The native tree captions append the pin's OID themselves.
                    if let Some(name) = chosen.strip_suffix(short).and_then(|s| s.strip_suffix(" @ ")) {
                        chosen.truncate(name.len());
                    }
                    chosen
                } else {
                    label
                };
                self.ui.flash = Some(format!("tree: {label} @ {short}"));
                self.spec.source = TreeSource::Pinned { checkout: self.checkout_id(root), commit, tree, label };
                self.ui.last_applied = Some(ui::Immersion::Tree);
                self.pinned = Some(entries);
                self.rebuild();
            }
            (GitOp::Tree { .. }, Err(why)) => self.ui.flash = Some(format!("{why}; tree unchanged")),
            (GitOp::Content(_), result) => {
                if let Some(view) = self.ui.content.as_mut() {
                    view.load = match result {
                        Ok(GitAnswer::Content(state)) => ContentLoad::Ready(state),
                        Ok(_) => ContentLoad::Failed("unexpected reply".into()),
                        Err(why) => ContentLoad::Failed(why),
                    };
                }
            }
            (GitOp::Tree { .. }, Ok(_)) => {}
        }
        true
    }

    /// `e` on a FILES row: pinned or historical paths open read-only; the working tree keeps
    /// the editor. History never opens an editor, whatever row is selected.
    pub(super) fn open_selected(&mut self) {
        let outside_source = |app: &mut Self| {
            if app.spec.history.is_some() {
                app.ui.flash = Some("history is read-only; :edit-live opens a live file".into());
            } else {
                app.open_in_editor(app.selected_file_target());
            }
        };
        let (Some(root), Some(Row::Node(idx))) = (self.pinned_root(), self.selected_row()) else {
            return outside_source(self);
        };
        let node = &self.tree.nodes[idx];
        let NodeKey::File { owner, rel, kind } = &node.key else {
            return outside_source(self);
        };
        let in_source = match owner {
            FileOwner::Merged => true,
            FileOwner::Checkout(c) => self.model.checkout_root(c) == Some(root),
        };
        if !in_source {
            return outside_source(self);
        }
        if node.is_dir {
            self.ui.flash = Some("not a file".into());
            return;
        }
        let (rel, kind) = (rel.clone(), *kind);
        self.open_read_only(root, &rel, Some(kind));
    }

    /// Detail/Diff `e` in history: the event's path as recorded at the instant, never an editor.
    pub(super) fn open_detail_read_only(&mut self) {
        let Some(ui::DetailItem::Event(i)) = ui::detail::selected_item(&self.as_ref()) else {
            self.ui.flash = Some("not a file".into());
            return;
        };
        let e = &self.model.events[i];
        match (e.scope, self.pinned_root()) {
            (antty::model::Scope::Project(root), Some(shape)) if root == shape => {
                let rel = e.rel.clone();
                self.open_read_only(root, &rel, None);
            }
            _ => self.ui.flash = Some("not in the historical checkout; read-only, :edit-live opens a live file".into()),
        }
    }

    /// Open `rel` of the pinned or historical shape in the read-only viewer. Content comes from
    /// Git (committed blobs) or from recorded evidence, never from the live disk.
    fn open_read_only(&mut self, root: usize, rel: &Path, kind: Option<PathKind>) {
        use ui::content::{ContentOrigin, ContentRevision};

        if let Some(why) = self.history_stale() {
            self.ui.flash = Some(why);
            return;
        }
        let (entries, revision, missing) = match (&self.spec.history, &self.history, &self.spec.source) {
            (Some(spec), state, _) => {
                let Some(shown) =
                    state.as_ref().filter(|state| state.current(spec)).and_then(|state| state.shown.as_ref())
                else {
                    self.ui.flash = Some("no current recorded state; :edit-live opens the live file".into());
                    return;
                };
                (
                    Some(shown.entries.as_slice()),
                    ContentRevision::Historical {
                        at: shown.at,
                        context: shown.context,
                        committed: shown.committed,
                        overlay: shown.overlay,
                    },
                    "not in the recorded state at this time".to_owned(),
                )
            }
            (None, _, TreeSource::Pinned { label, commit, .. }) => (
                self.pinned.as_ref().map(|entries| entries.as_slice()),
                ContentRevision::Pinned { label: label.clone(), short_oid: commit.as_str()[..7].to_owned() },
                format!("not in the pinned tree ({label})"),
            ),
            _ => return self.open_in_editor(self.selected_file_target()),
        };
        let entry = entries.and_then(|entries| {
            entries.iter().find(|e| e.rel == rel && kind.is_none_or(|k| e.kind == k) && e.kind != PathKind::Directory)
        });
        let Some(entry) = entry else {
            self.ui.flash = Some(format!("{missing}; :edit-live opens the live file"));
            return;
        };
        let label = match &revision {
            ContentRevision::Historical { at, .. } => ui::history::hms(*at),
            ContentRevision::Pinned { label, short_oid } => format!("{label} {short_oid}"),
        };
        let checkout = self.model.roots[root].label.clone();
        let checkout_prefix = if self.model.roots.len() > 1 { format!("{checkout} ") } else { String::new() };
        let title = format!("{} @ {checkout_prefix}{label}", antty::tree::display_name(rel.as_os_str()));
        let origin = ContentOrigin { checkout, revision, source: (&entry.content).into() };
        let load = match (&entry.content, entry.kind) {
            (ContentRef::GitBlob { .. }, PathKind::Regular | PathKind::Symlink) => ContentLoad::Loading,
            _ => match antty::history::recorded_content(&self.model, entry) {
                Some(state) => ContentLoad::Ready(std::sync::Arc::new(state)),
                None => ContentLoad::Failed("no file content".into()),
            },
        };
        let query = matches!(load, ContentLoad::Loading).then(|| entry.content.clone());
        self.ui.content = Some(ContentView {
            root,
            rel: entry.rel.clone(),
            kind: entry.kind,
            title: title.clone(),
            load,
            origin,
            scroll: 0,
            back: self.ui.mode,
        });
        self.ui.mode = Mode::Content;
        if let Some(content) = query
            && !self.send_git(|request_id| GitRequest::LoadContent { request_id, content }, GitOp::Content(title))
            && let Some(view) = self.ui.content.as_mut()
        {
            view.load = ContentLoad::Failed("Git queries unavailable".into());
        }
    }

    /// `:tree` leaves history first and then applies the requested source.
    fn leave_history_for_tree(&mut self) {
        if let Some(state) = self.history.take() {
            self.spec.history = None;
            if state.saved.collapse != self.view.collapse_gaps() {
                self.view.toggle_collapse_gaps();
            }
        }
    }

    /// The checkout and relative path `:edit-live` would open, from the current view.
    fn live_target(&self) -> Result<(usize, PathBuf), String> {
        match self.ui.mode {
            Mode::Content => {
                let view = self.ui.content.as_ref().ok_or("no file selected")?;
                Ok((view.root, view.rel.clone()))
            }
            Mode::CompareDetail => self
                .ui
                .compare
                .as_ref()
                .and_then(|state| state.target())
                .ok_or_else(|| "select a regular endpoint file with h/l".into()),
            Mode::Compare | Mode::Moves => Err("inspect an endpoint or select a file event first".into()),
            Mode::Detail | Mode::Diff => {
                let Some(ui::DetailItem::Event(idx)) = ui::detail::selected_item(&self.as_ref()) else {
                    return Err("not a file".into());
                };
                let e = &self.model.events[idx];
                match e.scope {
                    antty::model::Scope::Project(root) => Ok((root, e.rel.clone())),
                    _ => Err("not a checkout file".into()),
                }
            }
            _ => {
                let Some(Row::Node(idx)) = self.selected_row() else { return Err("not a file".into()) };
                match &self.tree.nodes[idx].key {
                    NodeKey::File { owner: FileOwner::Checkout(c), rel, .. } => {
                        let root = self.model.checkout_root(c).ok_or("checkout unavailable")?;
                        Ok((root, rel.clone()))
                    }
                    // History shows one checkout's shape: its counterpart, never another checkout's.
                    NodeKey::File { owner: FileOwner::Merged, rel, .. } if self.spec.history.is_some() => {
                        Ok((self.pinned_root().ok_or("checkout unavailable")?, rel.clone()))
                    }
                    NodeKey::File { owner: FileOwner::Merged, rel, .. } => {
                        let live: Vec<usize> = (0..self.model.roots.len())
                            .filter(|&i| live_file(&self.model.roots[i].path, rel).is_ok())
                            .collect();
                        match live.as_slice() {
                            [root] => Ok((*root, rel.clone())),
                            [] => Err(format!("no live file at {}", rel.display())),
                            several => Err(format!(
                                "ambiguous: live in {}; press w to choose a checkout",
                                several
                                    .iter()
                                    .map(|&i| self.model.roots[i].label.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )),
                        }
                    }
                    NodeKey::Other(_) => Err("not a checkout file".into()),
                }
            }
        }
    }

    /// Open the live regular file in the editor, without a historical line number.
    fn edit_live(&mut self) {
        // While a newer instant loads, the selection belongs to the tree on screen, not to it.
        if let Some(why) = self.history_stale() {
            self.ui.flash = Some(why);
            return;
        }
        match self.live_target() {
            Ok((root, rel)) => self.launch_live_file(root, &rel),
            Err(why) => self.ui.flash = Some(why),
        }
    }

    pub(super) fn edit_live_at(&mut self, root: usize, rel: &Path) {
        if let Some(why) = self.history_stale() {
            self.ui.flash = Some(why);
            return;
        }
        self.launch_live_file(root, rel);
    }

    fn launch_live_file(&mut self, root: usize, rel: &Path) {
        let path = match live_file(&self.model.roots[root].path, rel) {
            Ok(path) => path,
            Err(why) => {
                self.ui.flash = Some(why);
                return;
            }
        };
        match crate::editor::invocation(&path, None, std::env::var_os("NVIM"), std::env::var_os("EDITOR")) {
            Ok(inv) => self.launch = Some(inv),
            Err(msg) => self.ui.flash = Some(msg),
        }
    }
}

/// The live regular file at `rel` in the checkout at `root`, reached without following a
/// symlink at any component: a symlinked parent directory could lead outside the checkout.
pub(crate) fn live_file(root: &Path, rel: &Path) -> Result<PathBuf, String> {
    let mut path = root.to_path_buf();
    let mut parts = rel.components().peekable();
    if parts.peek().is_none() {
        return Err("not a file".into());
    }
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else { return Err(format!("not a checkout path: {}", rel.display())) };
        path.push(name);
        let meta = std::fs::symlink_metadata(&path)
            .map_err(|_| format!("no live file at {} (checkout {})", rel.display(), root.display()))?;
        let last = parts.peek().is_none();
        if meta.file_type().is_symlink() {
            return Err(if last {
                format!("live path is a symlink, not opened: {}", rel.display())
            } else {
                let link = path.strip_prefix(root).unwrap_or(&path);
                format!("live path goes through symlink {}, not opened: {}", link.display(), rel.display())
            });
        }
        if last && !meta.is_file() {
            return Err(format!("not a regular file: {}", rel.display()));
        }
    }
    Ok(path)
}
