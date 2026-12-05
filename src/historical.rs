//! `:history`: one checkout's recorded state at the cursor time. Entering saves the tree source,
//! selection and gap-collapse choice; `:history off` restores them. Only the cursor moves the
//! historical instant; Detail navigation never does.

use antty::context::{CheckoutId, PathKind};
use antty::git::{GitAnswer, GitRequest};
use antty::history::{self, BaseNeed, HistoricalSpec};
use antty::model::{Scope, Ts};
use antty::moves::{self, MoveProvenance};
use antty::tree::{FileOwner, NodeKey, Row};

use crate::App;
use crate::ui::history::{Base, HistoryState, Saved};

/// Committed trees kept for scrubbing back and forth across a few commits.
const TREE_CACHE: usize = 8;

impl App {
    pub(super) fn enter_history(&mut self, at: Option<Ts>) {
        if self.history.is_some() {
            match at {
                Some(at) => self.move_history(at),
                None => self.ui.flash = Some("already in history; h/l move the instant · :history off returns".into()),
            }
            return;
        }
        self.enter_history_at(self.target, at);
    }

    pub(super) fn enter_history_at(&mut self, root: usize, at: Option<Ts>) {
        let checkout = CheckoutId(self.model.roots[root].path.clone());
        let at = at.unwrap_or(self.view.cursor);
        if let (Some(spec), Some(state)) = (&self.spec.history, &mut self.history) {
            if spec.checkout != checkout {
                state.shown = None;
                state.pending = None;
            }
        } else {
            let selection = match self.selected_row() {
                Some(Row::Node(i)) => Some(self.tree.nodes[i].key.clone()),
                _ => None,
            };
            let saved = Saved {
                source: self.spec.source.clone(),
                pinned: self.pinned.clone(),
                collapse: self.view.collapse_gaps(),
                selection,
            };
            if saved.collapse {
                // Collapsed idle gaps depend on the cut-off activity; a linear axis keeps h/l steady.
                self.view.toggle_collapse_gaps();
            }
            self.history = Some(HistoryState {
                shown: None,
                base: Base::Pending,
                pending: None,
                trees: Vec::new(),
                saved,
                want: None,
            });
        }
        self.spec.history = Some(HistoricalSpec { checkout, at });
        self.ui.last_applied = Some(crate::ui::Immersion::History);
        self.place_cursor(at);
        self.rebuild();
    }

    fn place_cursor(&mut self, at: Ts) {
        self.view.cursor = at;
        self.view.clamp_to_view(self.layout.gantt_width.max(1) as usize);
    }

    pub(super) fn move_history(&mut self, at: Ts) {
        self.place_cursor(at);
        self.on_cursor_changed();
    }

    pub(super) fn exit_history(&mut self) -> bool {
        let Some(state) = self.history.take() else {
            self.ui.flash = Some("not in history; :history enters at the cursor".into());
            return false;
        };
        self.spec.history = None;
        self.spec.source = state.saved.source;
        self.pinned = state.saved.pinned;
        if state.saved.collapse != self.view.collapse_gaps() {
            self.view.toggle_collapse_gaps();
        }
        self.rebuild();
        if let Some(i) = state.saved.selection.and_then(|key| self.tree.find_by_key(&key)) {
            self.reveal(Row::Node(i));
        }
        true
    }

    /// A historical `:checkout` switches the checkout without leaving the mode. The previous
    /// checkout's shape is dropped: until the new tree loads, nothing claims to be its shape.
    pub(super) fn retarget_history(&mut self, root: usize) {
        let checkout = CheckoutId(self.model.roots[root].path.clone());
        if let (Some(spec), Some(state)) = (self.spec.history.as_mut(), self.history.as_mut())
            && spec.checkout != checkout
        {
            spec.checkout = checkout;
            state.shown = None;
            self.rebuild();
        }
    }

    /// The historical instant follows the cursor (h/l, counts, 0/$, t, f, jumps, zoom clamps).
    pub(super) fn on_cursor_changed(&mut self) {
        if let Some(spec) = self.spec.history.as_mut()
            && spec.at != self.view.cursor
        {
            spec.at = self.view.cursor;
            self.rebuild();
        }
    }

    /// Bring the shown projection up to the requested instant, requesting the recorded HEAD's
    /// tree when it is not cached. Called by `rebuild` before the tree is built, so evidence
    /// arriving for a stationary instant re-projects it too.
    pub(super) fn sync_history(&mut self) {
        let Some(spec) = self.spec.history.clone() else { return };
        let (_, need) = history::base_need(&self.model, &spec.checkout, spec.at);
        let state = self.history.as_ref().expect("history state with spec");
        let base = match need {
            BaseNeed::Unborn => Base::Empty,
            BaseNeed::Unavailable => Base::Unavailable(String::new()),
            BaseNeed::Commit(commit) => {
                let key = (spec.checkout.clone(), commit.clone());
                match state.trees.iter().find(|(k, _)| *k == key).map(|(_, tree)| tree.clone()) {
                    Some(Ok(tree)) => Base::Ready(tree),
                    Some(Err(why)) => Base::Unavailable(why),
                    None if state.pending.as_ref().is_some_and(|(_, c, o)| (c, o) == (&key.0, &key.1)) => Base::Pending,
                    None => self.request_history_tree(spec.checkout.clone(), commit),
                }
            }
        };
        let committed = match &base {
            Base::Ready(tree) => Some(tree.as_slice()),
            Base::Empty => Some(&[][..]),
            Base::Pending | Base::Unavailable(_) => None,
        };
        let shown =
            (!matches!(base, Base::Pending)).then(|| history::project(&self.model, &spec.checkout, spec.at, committed));
        let state = self.history.as_mut().unwrap();
        if let Some(shown) = shown {
            state.shown = Some(shown);
        }
        state.base = base;
    }

    fn request_history_tree(&mut self, checkout: CheckoutId, commit: antty::context::Oid) -> Base {
        let Some(tx) = &self.git_tx else { return Base::Unavailable("Git queries unavailable".into()) };
        self.git_next += 1;
        let request_id = self.git_next;
        if tx
            .send(GitRequest::LoadHistoricalTree { request_id, checkout: checkout.clone(), commit: commit.clone() })
            .is_err()
        {
            return Base::Unavailable("Git queries unavailable".into());
        }
        // Superseded tree requests may still warm the worker cache, but cannot apply here.
        self.history.as_mut().unwrap().pending = Some((request_id, checkout, commit));
        Base::Pending
    }

    pub(super) fn is_history_reply(&self, id: u64) -> bool {
        self.history.as_ref().is_some_and(|h| h.pending.as_ref().is_some_and(|(pending, ..)| *pending == id))
    }

    pub(super) fn handle_history_reply(&mut self, result: Result<GitAnswer, String>) -> bool {
        let state = self.history.as_mut().unwrap();
        let (_, checkout, commit) = state.pending.take().unwrap();
        let tree = match result {
            Ok(GitAnswer::Tree { entries, .. }) => Ok(entries),
            Ok(_) => Err("unexpected Git reply".into()),
            Err(why) => Err(why),
        };
        if state.trees.len() == TREE_CACHE {
            state.trees.drain(..1);
        }
        state.trees.push(((checkout, commit), tree));
        self.rebuild();
        if self.history_stale().is_none() && self.ui.flash.as_deref().is_some_and(|s| s.starts_with("loading tree at "))
        {
            self.ui.flash = None;
        }
        true
    }

    /// While a newer instant loads, the shown tree is for another time: no content actions.
    pub(super) fn history_stale(&self) -> Option<String> {
        let (spec, state) = (self.spec.history.as_ref()?, self.history.as_ref()?);
        (!state.current(spec))
            .then(|| format!("loading tree at {}; wait before opening files", crate::ui::history::hms(spec.at)))
    }

    /// A selected path missing from the historical shape at the new instant: follow a unique
    /// recorded move in the scrub direction to a present destination, else the nearest
    /// surviving ancestor, else FILES. Heuristic, cross-checkout and divergent links never move it.
    pub(super) fn history_relocate(&self, key: &NodeKey, from: Ts, to: Ts) -> Option<Row> {
        let NodeKey::File { owner, rel, .. } = key else { return None };
        let in_shape = |rel: &std::path::Path, kind: PathKind| {
            self.tree
                .find_by_key(&NodeKey::File { owner: owner.clone(), rel: rel.to_path_buf(), kind })
                .filter(|&i| !self.tree.nodes[i].activity_only)
        };
        let root = match owner {
            FileOwner::Checkout(checkout) => self.model.checkout_root(checkout),
            FileOwner::Merged => self.pinned_root(),
        }?;
        let forward = to >= from;
        let links: Vec<_> = moves::recorded_links(&self.model)
            .into_iter()
            .filter(|l| {
                matches!(l.provenance, MoveProvenance::Tool { .. } | MoveProvenance::Watcher { .. })
                    && l.from.scope == Scope::Project(root)
                    && l.to.scope == Scope::Project(root)
                    && if forward {
                        l.from.rel == *rel && from < l.at && l.at <= to
                    } else {
                        l.to.rel == *rel && to < l.at && l.at <= from
                    }
            })
            .collect();
        if let [link] = links.as_slice() {
            let dest = if forward { &link.to.rel } else { &link.from.rel };
            if let Some(i) = in_shape(dest, PathKind::Regular) {
                return Some(Row::Node(i));
            }
        }
        rel.ancestors()
            .skip(1)
            .take_while(|a| !a.as_os_str().is_empty())
            .find_map(|a| in_shape(a, PathKind::Directory))
            .map(Row::Node)
            .or(Some(Row::Section("files")))
    }
}
