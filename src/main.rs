mod cli;
mod commands;
mod delta;
mod drift;
mod editor;
mod file_review;
mod git_actions;
mod historical;
mod keys;
mod ui;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use antty::context::ObservationBatch;
use antty::context_log::{self, WatchRecord};
use antty::filter::{Action, ActionFilter, ActionKey, action_key};
use antty::git::{self, Observer, ObserverCommand};
use antty::{attrib, disk, index, model, search, sessions, timeline, tree, watch, worktree};
use crossterm::event::{self, Event, KeyEventKind};
use ratatui::layout::Rect;

use attrib::Attributor;
use cli::Args;
use model::{Model, Ts};
use sessions::{Harness, Msg};
use timeline::View;
use tree::{FilesSource, NodeKey, Row, Tree};
use ui::{ActionRow, AppRef, Mode, UiState};

use antty::git::TreeEntry;
use antty::projection::{ActivityProjection, ProjectionSpec, TreeSource};

/// Earliest/latest timestamp for fit. Filtered or scoped views use only their own activity;
/// the default view also spans whole sessions.
fn model_time_range(model: &Model, projection: &ActivityProjection) -> Option<(Ts, Ts)> {
    let mut min: Option<Ts> = None;
    let mut max: Option<Ts> = None;
    let mut bump = |t: Ts| {
        min = Some(min.map_or(t, |m| m.min(t)));
        max = Some(max.map_or(t, |m| m.max(t)));
    };
    for (_, e) in projection.visible_events(model) {
        bump(e.start);
        bump(e.end);
    }
    if model.action_filter.is_none() {
        for s in projection.spans(model) {
            bump(s.start);
            bump(s.end);
        }
        for (i, p) in model.prompts.iter().enumerate() {
            if projection.prompt(i) {
                bump(p.at);
            }
        }
        if projection.is_unrestricted() {
            for s in &model.sessions {
                bump(s.start);
                if let Some(e) = s.end {
                    bump(e);
                }
            }
            for e in &model.events {
                bump(e.start);
                bump(e.end);
            }
        }
    }
    min.zip(max)
}

/// Scroll a `height`-row viewport over `len` rows by `delta`, returning `(scroll, selected)`.
/// `carry`: the selection moves by `delta` too (paging); otherwise it stays put unless it would
/// leave the viewport, in which case it's pushed to the nearest visible edge (vim `Ctrl-e`/`Ctrl-y`).
fn scrolled(scroll: usize, selected: usize, len: usize, height: usize, delta: i64, carry: bool) -> (usize, usize) {
    let max_scroll = len.saturating_sub(height);
    let new_scroll = (scroll as i64 + delta).clamp(0, max_scroll as i64) as usize;
    let new_sel = if carry {
        (selected as i64 + delta).clamp(0, len as i64 - 1) as usize
    } else {
        selected.clamp(new_scroll, (new_scroll + height - 1).min(len - 1))
    };
    (new_scroll, new_sel)
}

/// Viewport scroll placing the selection `offset` rows below its top, clamped at list ends.
fn scroll_placing(selected: usize, len: usize, height: usize, offset: usize) -> usize {
    selected.saturating_sub(offset).min(len.saturating_sub(height))
}

/// Nth distinct activity after/before the cursor; clamp to the farthest available timestamp.
fn nth_activity(times: &[Ts], cursor: Ts, forward: bool, n: usize) -> Option<Ts> {
    if forward {
        times.iter().filter(|&&t| t > cursor).take(n.max(1)).last().copied()
    } else {
        times.iter().rev().filter(|&&t| t < cursor).take(n.max(1)).last().copied()
    }
}

fn linked_worktrees(model: &Model) -> Vec<bool> {
    model.roots.iter().map(|root| git::is_linked_worktree(&root.path)).collect()
}

struct App {
    model: Model,
    /// Linked Git checkout flags in model-root order, sampled at startup.
    linked_worktrees: Vec<bool>,
    branches: antty::branches::BranchIndex,
    tree: Tree,
    rows: Vec<Row>,
    view: View,
    ui: UiState,
    attributor: Attributor,
    idle_gap: i64,
    layout: ui::LayoutInfo,
    /// Wheel scrolling may leave the selected row outside the shared tree/Gantt viewport.
    wheel_view: bool,
    session_budget: usize,
    launch: Option<antty::tui::Invocation>,
    suspend: bool,
    disk_tx: Option<mpsc::Sender<usize>>,
    walk_pending: std::collections::HashSet<usize>,
    walk_stale: std::collections::HashSet<usize>,
    observer: Option<Observer>,
    observer_roots: Vec<(std::path::PathBuf, Vec<std::path::PathBuf>)>,
    pending_observations: Vec<ObservationBatch>,
    startup_watch_records: Vec<WatchRecord>,
    needs_rebuild: bool,
    branch_hint_shown: bool,
    /// A live observer batch has been applied; the branch-lane hint waits for one.
    observations_applied: bool,
    state_dir: std::path::PathBuf,
    index_spec: index::Spec,
    tx: mpsc::SyncSender<Msg>,
    /// What the views show; the default is today's whole working tree and all activity.
    spec: ProjectionSpec,
    projection: ActivityProjection,
    /// The committed tree behind `TreeSource::Pinned`, once resolved.
    pinned: Option<std::sync::Arc<Vec<TreeEntry>>>,
    git_tx: Option<mpsc::Sender<antty::git::GitRequest>>,
    /// Latest request per operation; superseded replies are ignored.
    git_pending: Option<(u64, ui::GitOp)>,
    git_next: u64,
    /// Checkout root that `:scope ref`, `:tree` and `:edit-live` target; `:checkout` changes it.
    target: usize,
    /// `:history` state; the requested instant itself lives in `spec.history`.
    history: Option<ui::history::HistoryState>,
}

impl App {
    fn rebuild(&mut self) {
        self.needs_rebuild = false;
        let row = self.selected_row();
        let branch_key = self.selected_branch_key(row);
        // A `Row::Node` index is only stable within the current tree; capture its `key` (stable
        // across a rebuild, unlike the index `Tree::build` reassigns) so the selection can be
        // relocated by identity afterward. Participant/Section rows need no such translation.
        let node_key = match row {
            Some(Row::Node(idx)) => Some(self.tree.nodes[idx].key.clone()),
            _ => None,
        };
        let shown_before = self.history.as_ref().and_then(|h| h.shown.as_ref().map(|s| s.at));
        self.sync_history();
        self.model.recolor();
        self.rebuild_projection();
        self.branches.refresh(&self.model);
        self.maybe_branch_hint();
        self.tree = self.build_tree();
        self.ui.invalidate_context();
        self.view.set_activity(timeline::visible_activity(&self.model, &self.projection));
        // A background data refresh, not a cursor movement: recompute `auto_open` from the
        // *existing* `auto_focus` (see `refresh_rows`) rather than re-deriving it from `row` —
        // otherwise every incoming tail line while parked on a session row would undo a `zM`
        // that had just cleared it.
        self.ui.expand.refresh_auto_open(&self.model, &self.tree, &self.projection);
        let relocated_row = match row {
            _ if self.history.is_some()
                && (matches!(row, Some(Row::Node(_))) || self.history.as_ref().is_some_and(|h| h.want.is_some())) =>
            {
                let restore = self
                    .history
                    .as_mut()
                    .and_then(|h| h.want.take())
                    .filter(|(_, placed)| *placed == row)
                    .map(|(k, _)| k);
                let key = restore.or(node_key);
                let exact = key
                    .as_ref()
                    .and_then(|k| self.tree.find_by_key(k))
                    .filter(|&i| !self.tree.nodes[i].activity_only)
                    .map(Row::Node);
                let relocated = exact
                    .or_else(|| {
                        let to = self.spec.history.as_ref()?.at;
                        self.history_relocate(key.as_ref()?, shown_before.unwrap_or(to), to)
                    })
                    .or(row.filter(|r| !matches!(r, Row::Node(_))));
                let current = self.history.as_ref().zip(self.spec.history.as_ref()).is_some_and(|(h, s)| h.current(s));
                if exact.is_none()
                    && !current
                    && let (Some(h), Some(key)) = (self.history.as_mut(), key)
                {
                    h.want = Some((key, relocated));
                }
                relocated
            }
            Some(Row::Branch(_)) => self.relocate_branch(branch_key.as_ref()),
            Some(Row::Node(_)) => node_key.as_ref().and_then(|k| self.tree.find_by_key(k)).map(Row::Node),
            other => other,
        };
        self.finish_row_update(relocated_row);
        self.refresh_file_review();
    }

    fn rebuild_projection(&mut self) {
        let (checkout, cutoff) = match &self.spec.history {
            Some(spec) => (Some(&spec.checkout), Some(spec.at)),
            None => (None, None),
        };
        self.projection = ActivityProjection::build(&self.model, &self.spec.activity, checkout, cutoff, self.idle_gap);
        self.refresh_drift();
    }

    /// Checkout index a pinned source replaces, when one is active and resolved.
    fn pinned_root(&self) -> Option<usize> {
        if let Some(spec) = &self.spec.history {
            return self.model.checkout_root(&spec.checkout);
        }
        match &self.spec.source {
            TreeSource::Pinned { checkout, .. } => self.model.checkout_root(checkout),
            TreeSource::Working => None,
        }
    }

    fn build_tree(&self) -> Tree {
        let shown = self.history.as_ref().and_then(|h| h.shown.as_ref()).map_or(&[][..], |s| s.entries.as_slice());
        let source = match (self.pinned_root(), &self.pinned) {
            (Some(root), _) if self.spec.history.is_some() => FilesSource::Historical { root, entries: shown },
            (Some(root), Some(entries)) => FilesSource::Pinned { root, entries },
            _ => FilesSource::Working,
        };
        let mut tree = Tree::build(&self.model, self.ui.files_view, &self.projection, source);
        tree.branches = antty::branches::BranchBand::build(
            &self.model,
            &self.branches,
            &self.projection,
            self.ui.files_view,
            &tree.nodes,
        );
        tree
    }

    fn selected_branch_key(&self, row: Option<Row>) -> Option<antty::branches::LaneKey> {
        let Some(Row::Branch(i)) = row else { return None };
        self.tree.branches.lanes.get(i).map(|lane| lane.key.clone())
    }

    fn relocate_branch(&self, key: Option<&antty::branches::LaneKey>) -> Option<Row> {
        Some(
            key.and_then(|key| self.tree.branches.equivalent(key, self.target))
                .map_or(Row::Section("branches"), Row::Branch),
        )
    }

    fn maybe_branch_hint(&mut self) {
        // Loading the reflogs or receiving the live observer's first batch can finish after the tailer.
        if !self.branch_hint_shown
            && self.ui.loading.is_none()
            && self.ui.expand.show_branches
            && (self.observer.is_none() || self.observations_applied)
            && !self.model.reflogs.is_empty()
            && !self.branches.has_mapped_context(&self.model)
            && !self.branches.has_estimates(&self.model)
            && self.ui.status_extra.is_none()
            && self.ui.flash.is_none()
            && self.projection.visible_events(&self.model).any(|(_, e)| matches!(e.scope, model::Scope::Project(_)))
        {
            self.branch_hint_shown = true;
            self.ui.flash = Some("branch lanes need recorded checkout context".into());
        }
    }

    fn toggle_branch_lanes(&mut self) {
        self.ui.expand.show_branches = !self.ui.expand.show_branches;
        self.finish_row_update(self.selected_row());
        self.maybe_branch_hint();
    }

    fn set_branch_overflow(&mut self, open: bool) {
        if self.tree.branches.named_count() <= antty::branches::LANE_LIMIT {
            return;
        }
        let row = if open && self.selected_row() == Some(Row::BranchFold) {
            Some(Row::Branch(antty::branches::LANE_LIMIT))
        } else {
            self.selected_row()
        };
        self.ui.expand.all_branches = open;
        self.finish_row_update(row);
    }

    fn toggle_files_view(&mut self) {
        if self.model.roots.len() < 2 {
            self.ui.flash = Some("no other worktrees".into());
            return;
        }
        let other = self.selected_row();
        let branch_key = self.selected_branch_key(other);
        let key = match other {
            Some(Row::Node(idx)) => Some(self.tree.nodes[idx].key.clone()),
            _ => None,
        };
        self.ui.files_view = match self.ui.files_view {
            tree::FilesView::Merged => tree::FilesView::Separate,
            tree::FilesView::Separate => tree::FilesView::Merged,
        };
        self.tree = self.build_tree();
        self.ui.invalidate_context();
        self.ui.expand.refresh_auto_open(&self.model, &self.tree, &self.projection);
        if let Some(idx) = key.as_ref().and_then(|k| tree::equivalent_node(&self.model, &self.tree, k)) {
            self.reveal(Row::Node(idx));
        } else if branch_key.is_some() {
            self.finish_row_update(self.relocate_branch(branch_key.as_ref()));
        } else {
            self.finish_row_update(if key.is_some() { None } else { other });
        }
    }

    /// Rebuild the row list in place (no disk walk, tree node indices unchanged) from the
    /// *current* `auto_focus` — a pure display toggle (expand/collapse, `touched_only`,
    /// `auto_follow`) that must not re-derive focus from wherever the cursor merely happens to
    /// be sitting (that would undo e.g. `zM` while still parked on a session row). Keeps the
    /// same logical row selected even if the toggle shifted its position.
    fn refresh_rows(&mut self) {
        let row = self.selected_row();
        self.ui.expand.refresh_auto_open(&self.model, &self.tree, &self.projection);
        self.finish_row_update(row);
    }

    /// The cursor landed on `row` (a movement, not a toggle): refresh `auto_focus` from it if
    /// it's a `Participant` row (`ExpandState::refocus` leaves it sticky otherwise), then rebuild
    /// rows and keep `row` selected even if that shifted its position.
    fn land_on(&mut self, row: Option<Row>) {
        self.wheel_view = false;
        self.ui.expand.refocus(&self.model, &self.tree, &self.projection, row);
        self.finish_row_update(row);
    }

    /// Shared tail of `rebuild`/`refresh_rows`/`land_on`: rebuild `self.rows` from the current
    /// tree/expand state, then relocate the selection to wherever `row` ended up (including a
    /// session that folded away), falling back to a plain clamp. A `Row::Node` that came from *before* a
    /// `Tree::build` (indices reassigned) must be translated via `Tree::find_by_key` first —
    /// see `rebuild`.
    fn finish_row_update(&mut self, row: Option<Row>) {
        self.ui.expand.session_fold = self.ui.fold_sessions.then(|| tree::SessionFold {
            budget: self.session_budget,
            live_since: chrono::Utc::now() - chrono::Duration::hours(antty::tui::LIVE_HOURS),
        });
        self.rows = tree::build_rows(&self.model, &self.tree, &self.projection, &self.ui.expand);
        if self.history.is_some() {
            self.rows.insert(0, Row::ContextLane);
        }
        let row = match row {
            Some(r @ (Row::Branch(_) | Row::BranchFold | Row::Section("branches"))) if !self.rows.contains(&r) => {
                [Row::BranchFold, Row::Section("branches"), Row::Section("participants")]
                    .into_iter()
                    .find(|r| self.rows.contains(r))
            }
            _ => row,
        };
        if let Some(r) = row
            && let Some(pos) = self.rows.iter().position(|x| *x == r)
        {
            self.ui.selected = pos;
        } else if matches!(row, Some(Row::Participant(..)))
            && let Some(pos) = self.rows.iter().position(|r| *r == Row::Fold)
        {
            self.ui.selected = pos;
        }
        if self.rows.is_empty() {
            self.ui.selected = 0;
        } else if self.ui.selected >= self.rows.len() {
            self.ui.selected = self.rows.len() - 1;
        }
        self.clamp_scroll();
    }

    fn clamp_scroll(&mut self) {
        let h = self.layout.body_height.max(1) as usize;
        if !self.wheel_view {
            if self.ui.selected < self.ui.scroll {
                self.ui.scroll = self.ui.selected;
            } else if self.ui.selected >= self.ui.scroll + h {
                self.ui.scroll = self.ui.selected + 1 - h;
            }
        }
        self.ui.scroll = self.ui.scroll.min(self.rows.len().saturating_sub(h));
        self.wheel_view &= !(self.ui.scroll..self.ui.scroll + h).contains(&self.ui.selected);
    }

    fn update_layout(&mut self, root: Rect) {
        let mode = self.ui.view_mode();
        let strip = !self.spec.is_default();
        self.layout = ui::compute_layout(root, mode, self.ui.sidebar, strip);
        self.refresh_compare_context();
        // Detail shrinks the body without changing how many sessions should be listed.
        let normal_body = if mode == Mode::Detail {
            ui::compute_layout(root, Mode::Normal, ui::Sidebar::Off, strip).body_height
        } else {
            self.layout.body_height
        };
        let budget = ui::session_budget(normal_body);
        if budget != self.session_budget {
            self.session_budget = budget;
            self.refresh_rows();
        }
    }

    fn clamp_view(&mut self) {
        self.clamp_scroll();
        self.view.clamp_to_view(self.layout.gantt_width.max(1) as usize);
    }

    fn move_selected(&mut self, delta: i64) {
        let len = self.rows.len();
        if len == 0 {
            return;
        }
        let cur = self.ui.selected as i64;
        let next = (cur + delta).clamp(0, len as i64 - 1);
        self.ui.selected = next as usize;
        let row = self.selected_row();
        self.land_on(row);
    }

    fn goto_row(&mut self, idx: usize) {
        self.move_selected(idx as i64 - self.ui.selected as i64);
    }

    fn place_selected(&mut self, offset: usize) {
        self.wheel_view = false;
        let h = self.layout.body_height.max(1) as usize;
        self.ui.scroll = scroll_placing(self.ui.selected, self.rows.len(), h, offset);
    }

    fn scroll_viewport(&mut self, delta: i64, carry: bool) {
        let len = self.rows.len();
        if len == 0 {
            return;
        }
        self.wheel_view = false;
        let h = self.layout.body_height.max(1) as usize;
        let (scroll, selected) = scrolled(self.ui.scroll, self.ui.selected, len, h, delta, carry);
        self.ui.scroll = scroll;
        if selected != self.ui.selected {
            self.ui.selected = selected;
            let row = self.selected_row();
            self.land_on(row);
        }
    }

    fn as_ref(&self) -> AppRef<'_> {
        AppRef {
            model: &self.model,
            linked_worktrees: &self.linked_worktrees,
            branches: &self.branches,
            tree: &self.tree,
            rows: &self.rows,
            view: &self.view,
            ui: &self.ui,
            projection: &self.projection,
            spec: &self.spec,
            git_pending: self.git_pending.as_ref().map(|(_, op)| op),
            history: self.history.as_ref(),
            target: self.target,
        }
    }

    fn fit(&mut self) {
        let now = chrono::Utc::now();
        let (mut min, mut max) =
            model_time_range(&self.model, &self.projection).unwrap_or((now - chrono::Duration::hours(1), now));
        if max < min {
            std::mem::swap(&mut min, &mut max);
        }
        if now - max <= chrono::Duration::seconds(60) {
            max = now;
        }
        self.view.fit(min, max, self.layout.gantt_width.max(1) as usize);
    }

    fn selected_row(&self) -> Option<Row> {
        self.rows.get(self.ui.selected).copied()
    }

    fn open_in_editor(&mut self, target: Result<(PathBuf, Option<usize>), String>) {
        match target {
            Err(msg) => self.ui.flash = Some(msg),
            Ok((path, _)) if !path.is_file() => {
                self.ui.flash = Some(format!("no longer on disk: {}", path.display()));
            }
            Ok((path, line)) => {
                match editor::invocation(&path, line, std::env::var_os("NVIM"), std::env::var_os("EDITOR")) {
                    Ok(inv) => self.launch = Some(inv),
                    Err(msg) => self.ui.flash = Some(msg),
                }
            }
        }
    }

    fn open_in_delta(&mut self) {
        let Some(ui::DetailItem::Event(idx)) = ui::detail::selected_item(&self.as_ref()) else {
            self.ui.flash = Some("no diff for this item".into());
            return;
        };
        if let Some(at) = ui::detail::withheld(&self.as_ref(), &self.model.events[idx]) {
            self.ui.flash = Some(format!("content captured after {}: not shown in history", ui::history::hms(at)));
            return;
        }
        match delta::event_patch(&self.model, &self.model.events[idx]) {
            Ok(patch) => self.launch = Some(delta::invocation(patch, self.ui.no_color)),
            Err(msg) => self.ui.flash = Some(msg.into()),
        }
    }

    fn selected_file_target(&self) -> Result<(PathBuf, Option<usize>), String> {
        let Some(Row::Node(idx)) = self.selected_row() else { return Err("not a file".into()) };
        let node = &self.tree.nodes[idx];
        if node.is_dir {
            return Err("not a file".into());
        }
        let (path, project_root) = match &node.key {
            NodeKey::File { owner: tree::FileOwner::Merged, rel, .. } => {
                let mut best_error: Option<String> = None;
                let target = self.model.roots.iter().enumerate().find_map(|(i, root)| {
                    match commands::live_file(&root.path, rel) {
                        Ok(path) => Some((i, path)),
                        Err(why) => {
                            if best_error.as_ref().is_none_or(|first| {
                                first.starts_with("no live file") && !why.starts_with("no live file")
                            }) {
                                best_error = Some(why);
                            }
                            None
                        }
                    }
                });
                let (root, path) = target.ok_or_else(|| best_error.unwrap_or_else(|| "not a local file".into()))?;
                (path, Some(root))
            }
            NodeKey::File { owner: tree::FileOwner::Checkout(checkout), rel, .. } => {
                (commands::live_file(&checkout.0, rel)?, self.model.checkout_root(checkout))
            }
            NodeKey::Other(_) => match node.events.first() {
                Some(&idx) => {
                    (editor::event_path(&self.model, &self.model.events[idx]).ok_or("not a local file")?, None)
                }
                None => return Err("not a file".into()),
            },
        };
        let mut events: Vec<_> = node
            .events
            .iter()
            .filter(|&&idx| self.projection.visible(&self.model, idx))
            .map(|&idx| &self.model.events[idx])
            .filter(|e| project_root.is_none_or(|root| e.scope == model::Scope::Project(root)))
            .collect();
        events.sort_by_key(|e| std::cmp::Reverse(e.end));
        let line = events.into_iter().find_map(|e| editor::event_line(&self.model, e));
        Ok((path, line))
    }

    fn detail_target(&self) -> Result<(PathBuf, Option<usize>), String> {
        let Some(ui::DetailItem::Event(idx)) = ui::detail::selected_item(&self.as_ref()) else {
            return Err("not a file".into());
        };
        let e = &self.model.events[idx];
        let path = match e.scope {
            model::Scope::Project(i) => commands::live_file(&self.model.roots[i].path, &e.rel)?,
            _ => editor::event_path(&self.model, e).ok_or("not a local file")?,
        };
        Ok((path, editor::event_line(&self.model, e)))
    }

    /// Open the ancestors needed to show a match in its current forest.
    fn reveal(&mut self, row: Row) {
        match row {
            Row::Branch(_) => self.ui.expand.all_branches = true,
            Row::Node(idx) => {
                let mut top = idx;
                while let Some(parent) = self.tree.nodes[top].parent {
                    top = parent;
                    self.ui.expand.dir_overrides.insert(self.tree.nodes[parent].key.clone(), true);
                }
                for (&session, roots) in &self.tree.session_files {
                    if roots.contains(&top) {
                        self.ui.expand.expanded_sessions.insert(session);
                    }
                }
            }
            Row::Participant(pid, _) if self.model.participants[pid.0].kind != model::ParticipantKind::Main => {
                if let Some(session) = self.model.participants[pid.0].session {
                    self.ui.expand.expanded_sessions.insert(session);
                }
            }
            _ => {}
        }
        self.land_on(Some(row));
        if self.ui.fold_sessions && !self.rows.contains(&row) {
            self.ui.fold_sessions = false;
            self.land_on(Some(row));
        }
    }

    fn search_step(&mut self, query: &str, forward: bool, n: usize) -> bool {
        let full = search::full_rows(&self.model, &self.tree, &self.projection, &self.ui.expand);
        let matches: Vec<usize> = full
            .iter()
            .enumerate()
            .filter(|&(_, &row)| search::is_match(&tree::row_label(&self.model, &self.tree, row), query))
            .map(|(idx, _)| idx)
            .collect();
        let cur = self.selected_row().and_then(|row| full.iter().position(|&candidate| candidate == row));
        let Some((idx, wrapped)) = search::step(&matches, cur, forward, n) else {
            self.ui.flash = Some(format!("Pattern not found: {query}"));
            return false;
        };
        if wrapped {
            self.ui.flash = Some(
                if forward { "search hit BOTTOM, continuing at TOP" } else { "search hit TOP, continuing at BOTTOM" }
                    .into(),
            );
        }
        self.reveal(full[idx]);
        true
    }

    fn toggle_session_fold(&mut self) {
        self.ui.fold_sessions = !self.ui.fold_sessions;
        self.refresh_rows();
    }

    fn show_folded_sessions(&mut self) {
        let (_, folded) = tree::session_rows(&self.model, &self.projection, &self.ui.expand);
        self.ui.fold_sessions = false;
        self.land_on(folded.first().map(|&s| Row::Participant(self.model.sessions[s].main, 0)));
    }

    fn toggle_expand(&mut self) {
        match self.selected_row() {
            Some(Row::Node(idx)) if self.tree.nodes[idx].is_dir => {
                self.ui.expand.toggle_dir(&self.tree, idx);
            }
            Some(Row::Node(idx)) => {
                // Neotree-style close-node on a file: collapse its parent dir and reselect it,
                // since the parent sits above the file and so survives the collapse.
                if let Some(p) = self.tree.nodes[idx].parent {
                    self.ui.expand.dir_overrides.insert(self.tree.nodes[p].key.clone(), false);
                    if let Some(pos) = self.rows.iter().position(|r| *r == Row::Node(p)) {
                        self.wheel_view = false;
                        self.ui.selected = pos;
                    }
                }
            }
            Some(Row::Participant(pid, _)) => {
                if let Some(sidx) = self.model.participants[pid.0].session
                    && self.model.participants[pid.0].kind == model::ParticipantKind::Main
                {
                    self.ui.expand.toggle_session(sidx);
                }
            }
            Some(Row::Fold) => return self.show_folded_sessions(),
            Some(Row::BranchFold) => return self.set_branch_overflow(true),
            Some(Row::Section("branches")) => return self.set_branch_overflow(!self.ui.expand.all_branches),
            _ => {}
        }
        self.refresh_rows();
    }

    fn fold(&mut self, open: bool, recursive: bool) {
        let Some(row) = self.selected_row() else { return };
        if matches!(row, Row::BranchFold | Row::Section("branches")) {
            return self.set_branch_overflow(open);
        }
        if row == Row::Fold {
            if open {
                self.show_folded_sessions();
            }
            return;
        }
        if let Some(target) = self.ui.expand.fold(&self.model, &self.tree, row, open, recursive)
            && let Some(pos) = self.rows.iter().position(|r| *r == target)
        {
            self.wheel_view = false;
            self.ui.selected = pos;
        }
        self.refresh_rows();
    }

    fn enter_detail(&mut self) {
        if self.selected_row() == Some(Row::BranchFold) {
            self.set_branch_overflow(true);
            return;
        }
        if self.selected_row() == Some(Row::Fold) {
            self.show_folded_sessions();
            return;
        }
        if matches!(self.selected_row(), Some(Row::Section(_)) | None) {
            return;
        }
        self.ui.mode = Mode::Detail;
        let app_ref = self.as_ref();
        let items = ui::detail::resolve_items(&app_ref);
        self.ui.detail_selected = ui::detail::closest_to(&app_ref, &items, self.view.cursor);
        self.ui.detail_scroll = 0;
        self.sync_cursor_to_detail();
    }

    /// Put the gantt time cursor on the selected Detail item (scrolling the gantt if needed), so
    /// the main timeline follows navigation in the Detail list. No-op when the list is empty.
    fn sync_cursor_to_detail(&mut self) {
        if self.ui.linked_activity.is_some() || self.history.is_some() {
            return;
        }
        let Some(t) = ({
            let app_ref = self.as_ref();
            ui::detail::selected_item(&app_ref).map(|it| ui::detail::item_time(&it, &app_ref))
        }) else {
            return;
        };
        self.view.cursor = t;
        self.view.clamp_to_view(self.layout.gantt_width.max(1) as usize);
    }

    /// Select Detail item `idx`, reset the text scroll, and move the gantt cursor to it.
    fn select_detail(&mut self, idx: usize) {
        self.ui.detail_selected = idx;
        self.ui.detail_scroll = 0;
        self.sync_cursor_to_detail();
    }

    fn open_picker(&mut self) {
        self.ui.mode = Mode::Picker;
        self.ui.picker_selected = if self.model.session_filter.is_empty() {
            (0..self.model.sessions.len()).collect()
        } else {
            self.model.session_filter.clone()
        };
        self.ui.picker_cursor = 0;
    }

    fn comparison(&self) -> ui::stats::Comparison<'_> {
        ui::stats::Comparison::new(&self.as_ref(), self.layout.gantt_width)
    }

    fn open_stats(&mut self) {
        self.ui.stats_cursor = self.comparison().rank_index(self.selected_row());
        self.ui.stats_scroll.set(0);
        self.ui.mode = Mode::Stats;
    }

    fn move_stats_cursor(&mut self, delta: isize) {
        let len = self.comparison().rank_len();
        self.ui.stats_cursor = (len > 0).then(|| match self.ui.stats_cursor {
            None if delta > 0 => 0,
            None => len - 1,
            Some(c) => c.min(len - 1).saturating_add_signed(delta).min(len - 1),
        });
    }

    fn enter_stats_row(&mut self) {
        let Some(cursor) = self.ui.stats_cursor else { return };
        let target = self.comparison().rank_target(cursor);
        match target {
            ui::stats::RankTarget::Row(row) => {
                self.reveal(row);
                self.ui.mode = Mode::Normal;
            }
            ui::stats::RankTarget::Unfold => {
                self.show_folded_sessions();
                self.ui.stats_cursor = self.comparison().rank_index(self.selected_row());
            }
            ui::stats::RankTarget::Nothing => {}
        }
    }

    fn open_help(&mut self) {
        use ui::help::HelpTab::{Git, Keys};

        self.ui.help_return = self.ui.mode;
        let historical = self.history.is_some();
        let (tab, section) = match self.ui.mode {
            Mode::Detail | Mode::Diff if self.ui.linked_activity.is_some() => (Git, Some("Compare & moves")),
            Mode::Detail | Mode::Diff | Mode::Content if historical => (Git, Some("History")),
            Mode::Detail | Mode::Diff => (Keys, Some("Detail & diffs")),
            Mode::Content | Mode::Context => (Git, Some("Branches & tree source")),
            Mode::Compare | Mode::CompareDetail | Mode::Moves | Mode::FileReview => (Git, Some("Compare & moves")),
            Mode::Picker | Mode::Actions => (Keys, Some("Pickers & filters")),
            Mode::Stats => (Keys, Some("Stats")),
            Mode::Normal if historical => (Git, Some("History")),
            Mode::Normal
                if matches!(self.selected_row(), Some(Row::Branch(_) | Row::BranchFold | Row::Section("branches"))) =>
            {
                (Git, Some("Lanes & worktrees"))
            }
            Mode::Normal
                if self.ui.expand.show_branches
                    && matches!(self.selected_row(), Some(Row::Node(i))
                if !self.tree.nodes[i].is_dir && self.tree.nodes[i].events.iter().any(|&e| self.tree.branches.lane_of(e).is_some())) =>
            {
                (Git, Some("Branch & file cells"))
            }
            _ => (Keys, None),
        };
        self.ui.help_tab = tab;
        self.ui.help_scroll =
            section.map_or(0, |title| antty::tui::help_section_scroll(tab.sections(), self.layout.help_area, title));
        self.ui.mode = Mode::Help;
    }

    fn apply_picker(&mut self) {
        let n = self.model.sessions.len();
        if self.ui.picker_selected.len() >= n {
            self.model.session_filter.clear();
        } else if self.ui.picker_selected.is_empty() {
            // An empty HashSet means "all visible" elsewhere in the model; represent "show
            // none" with a sentinel index that never matches a real session instead.
            self.model.session_filter = std::collections::HashSet::from([usize::MAX]);
        } else {
            self.model.session_filter = self.ui.picker_selected.clone();
        }
        self.ui.mode = Mode::Normal;
        self.rebuild();
    }

    fn open_actions(&mut self) {
        let filter = self.model.action_filter.as_ref();
        let mut fixed = [0; Action::ALL.len()];
        let mut fs_during = BTreeMap::new();
        for e in self.model.events.iter().filter(|e| self.model.visible(e.who)) {
            match action_key(e) {
                ActionKey::Fixed(action) => fixed[action as usize] += 1,
                ActionKey::FsDuring(tool) => *fs_during.entry(tool).or_default() += 1,
            }
        }
        if let Some(filter) = filter {
            for tool in &filter.fs_during {
                fs_during.entry(tool.as_str()).or_default();
            }
        }
        self.ui.actions_rows = Action::ALL
            .into_iter()
            .filter_map(|action| {
                let count = fixed[action as usize];
                (count > 0 || filter.is_some_and(|f| f.actions.contains(&action)))
                    .then_some(ActionRow::Fixed(action, count))
            })
            .chain(fs_during.into_iter().map(|(tool, count)| ActionRow::FsDuring(tool.to_owned(), count)))
            .chain(std::iter::once(ActionRow::ScriptsOnly))
            .collect();
        self.ui.actions_checked = self
            .ui
            .actions_rows
            .iter()
            .enumerate()
            .filter_map(|(i, row)| {
                match row {
                    ActionRow::Fixed(action, _) => filter.is_none_or(|f| f.actions.contains(action)),
                    ActionRow::FsDuring(tool, _) => filter.is_none_or(|f| f.fs_during.contains(tool)),
                    ActionRow::ScriptsOnly => false,
                }
                .then_some(i)
            })
            .collect();
        self.ui.actions_scripts = filter.is_some_and(|f| f.scripts_only);
        self.ui.actions_cursor = 0;
        self.ui.mode = Mode::Actions;
    }

    fn apply_actions(&mut self) {
        let scripts_only = self.ui.actions_scripts;
        self.model.action_filter = if !scripts_only && self.ui.actions_checked.len() == self.ui.actions_rows.len() - 1 {
            None
        } else {
            let mut filter = ActionFilter { scripts_only, ..ActionFilter::default() };
            for &i in &self.ui.actions_checked {
                match &self.ui.actions_rows[i] {
                    ActionRow::Fixed(action, _) => {
                        filter.actions.insert(*action);
                    }
                    ActionRow::FsDuring(tool, _) => {
                        filter.fs_during.insert(tool.clone());
                    }
                    ActionRow::ScriptsOnly => {}
                }
            }
            Some(filter)
        };
        self.ui.last_applied = Some(ui::Immersion::Filter);
        self.ui.mode = Mode::Normal;
        self.rebuild();
    }

    fn jump_to_activity(&mut self, forward: bool, n: usize) {
        let Some(row) = self.selected_row() else { return };
        let mut times: Vec<Ts> = match row {
            Row::Node(idx) => self.tree.nodes[idx]
                .events
                .iter()
                .filter(|&&i| self.projection.visible(&self.model, i))
                .map(|&i| self.model.events[i].start)
                .collect(),
            Row::Participant(pid, _) if self.model.action_filter.is_some() => self
                .projection
                .visible_events(&self.model)
                .filter(|(_, e)| e.who == pid)
                .map(|(_, e)| e.start)
                .collect(),
            Row::Participant(pid, _) => {
                self.projection.spans(&self.model).iter().filter(|s| s.who == pid).map(|s| s.start).collect()
            }
            Row::Branch(i) if self.projection.revision == self.model.revision => {
                self.tree.branches.lanes[i].events.iter().map(|&i| self.model.events[i].start).collect()
            }
            Row::Section(_) | Row::Fold | Row::BranchFold | Row::Branch(_) | Row::ContextLane => Vec::new(),
        };
        times.sort();
        times.dedup();
        let candidate = nth_activity(&times, self.view.cursor, forward, n);
        if let Some(t) = candidate {
            self.view.cursor = t;
            self.view.clamp_to_view(self.layout.gantt_width.max(1) as usize);
        }
    }

    fn request_disk_refresh(&mut self, root: usize) {
        if let Some(tx) = &self.disk_tx {
            if self.walk_pending.insert(root) {
                let _ = tx.send(root);
            } else {
                self.walk_stale.insert(root);
            }
        }
    }

    fn apply_observation(&mut self, batch: ObservationBatch) {
        self.model.install_observation(&batch);
        self.observations_applied = true;
        self.needs_rebuild = true;
        if !batch.transitions.is_empty()
            && let Some(root) = self.model.checkout_root(&batch.checkout)
        {
            self.request_disk_refresh(root);
        }
        for observed in batch.observed {
            if (matches!(observed.raw.kind, watch::FsKind::Created | watch::FsKind::Removed)
                || observed.rename.is_some())
                && let Some((root, _)) = self.model.project_rel(&observed.raw.path)
            {
                self.request_disk_refresh(root);
            }
            if let Some(pair) = &observed.rename
                && let Some(root) = self.model.checkout_root(&pair.to.checkout)
                && pair.to.checkout != pair.from.checkout
            {
                self.request_disk_refresh(root);
            }
            self.attributor.push(observed);
        }
        if !self.model.dirty_spans.is_empty() {
            sessions::flush_dirty_spans(&mut self.model, self.idle_gap);
            self.needs_rebuild = true;
        }
    }

    fn persist_attribution(&mut self, records: Vec<WatchRecord>) {
        let discarded = self.attributor.take_discarded();
        if let Some(observer) = &self.observer {
            for record in records {
                let _ = observer.commands.send(ObserverCommand::PersistWatch(Box::new(record)));
            }
            for (checkout, evidence) in discarded {
                let _ = observer.commands.send(ObserverCommand::DiscardWatch { checkout, evidence });
            }
        }
    }

    fn stop_observer(&mut self, rx: &mpsc::Receiver<Msg>) -> Result<(), String> {
        let Some(observer) = self.observer.as_ref() else { return Ok(()) };
        let commands = observer.commands.clone();
        let disconnected = || "checkout observer stopped before journal flush".to_owned();
        commands.send(ObserverCommand::StopIntake).map_err(|_| disconnected())?;
        loop {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(Msg::ObserverStopped) => break,
                Ok(msg) => {
                    self.handle_message(msg);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let observer = self.observer.as_ref().expect("observer installed");
                    if matches!(observer.flushed.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                        return Err(disconnected());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(disconnected()),
            }
        }
        for batch in std::mem::take(&mut self.pending_observations) {
            self.apply_observation(batch);
        }
        let records = self.attributor.finish(&mut self.model);
        self.persist_attribution(records);
        commands.send(ObserverCommand::FlushAndStop).map_err(|_| disconnected())?;
        let observer = self.observer.take().expect("observer installed");
        loop {
            match observer.flushed.try_recv() {
                Ok(result) => {
                    if let Err(reason) = &result {
                        self.handle_message(Msg::JournalFlushed(Err(reason.clone())));
                    }
                    return result;
                }
                Err(mpsc::TryRecvError::Disconnected) => return Err(disconnected()),
                Err(mpsc::TryRecvError::Empty) => {}
            }
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(msg) => {
                    self.handle_message(msg);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return observer.flushed.recv().map_err(|_| disconnected())?;
                }
            }
        }
    }

    fn handle_message(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Records { harness, project_dir, participant_file, records } => {
                if self.ui.status_extra.as_deref().is_some_and(|s| s.starts_with("no agent sessions")) {
                    self.ui.status_extra = None;
                }
                sessions::apply_records(
                    &mut self.model,
                    harness,
                    &project_dir,
                    &participant_file,
                    &records,
                    self.idle_gap,
                );
                self.needs_rebuild = true;
                true
            }
            Msg::Reset(path) => {
                if let Some(&who) = self.model.file_participant.get(&path) {
                    self.model.clear_participant_data(who);
                    self.needs_rebuild = true;
                    return true;
                }
                false
            }
            Msg::Observation(batch) => {
                if self.ui.loading.is_some() {
                    self.pending_observations.push(batch);
                    false
                } else {
                    self.apply_observation(batch);
                    self.layout.context_area.is_some() || matches!(self.ui.view_mode(), Mode::Detail | Mode::Diff)
                }
            }
            Msg::Tick => {
                if self.ui.loading.is_some() {
                    return self.ui.view_mode() == Mode::Picker;
                }
                let before = self.model.events.len();
                let records = self.attributor.classify_and_apply(&mut self.model, chrono::Utc::now());
                self.persist_attribution(records);
                let pushed = self.model.events.len() != before;
                self.needs_rebuild |= pushed;
                self.ui.view_mode() == Mode::Picker || pushed
            }
            Msg::Disk { snapshot, walked } => {
                self.model.disk = *snapshot;
                for r in walked {
                    self.walk_pending.remove(&r);
                    if self.walk_stale.remove(&r)
                        && let Some(tx) = &self.disk_tx
                    {
                        self.walk_pending.insert(r);
                        let _ = tx.send(r);
                    }
                }
                self.needs_rebuild = true;
                true
            }
            Msg::Footprints(measured) => {
                self.model.footprints.extend(measured);
                self.layout.stats_area.is_some() || self.ui.view_mode() == Mode::Stats
            }
            Msg::JournalLoaded(replay) => {
                for batch in &replay.batches {
                    self.model.install_observation(batch);
                }
                self.startup_watch_records = replay.records;
                if !replay.notices.is_empty() {
                    self.ui.add_evidence_notice(replay.notices.join("; "));
                }
                if !self.observer_roots.is_empty() {
                    self.observer = Some(git::spawn_observer(
                        std::mem::take(&mut self.observer_roots),
                        self.state_dir.clone(),
                        self.tx.clone(),
                    ));
                }
                self.needs_rebuild = true;
                true
            }
            Msg::Reflogs(reflogs) => {
                self.model.install_reflogs(reflogs);
                self.needs_rebuild = true;
                true
            }
            Msg::Progress { done, total } => {
                let previous = self.ui.loading.map_or(0, |(done, _)| done);
                self.ui.loading = Some((previous.max(done), total));
                true
            }
            Msg::Notice(s) => {
                self.ui.status_extra = Some(s);
                true
            }
            Msg::Cached(mut model) => {
                let disk = std::mem::take(&mut self.model.disk);
                let reflogs = std::mem::take(&mut self.model.reflogs);
                let footprints = std::mem::take(&mut self.model.footprints);
                let session_roots = std::mem::take(&mut self.model.session_roots);
                let harness_roots = std::mem::take(&mut self.model.harness_roots);
                model.adopt_observations_from(&mut self.model);
                self.model = *model;
                self.branches = Default::default();
                self.model.disk = disk;
                self.model.reflogs = reflogs;
                self.model.footprints = footprints;
                self.model.session_roots = session_roots;
                self.model.harness_roots = harness_roots;
                self.needs_rebuild = true;
                true
            }
            Msg::Loaded { found, tails } => {
                self.ui.loading = None;
                if !found && self.ui.status_extra.is_none() {
                    let root = &self.model.roots[0].path;
                    self.ui.status_extra = Some(if self.model.roots.len() == 1 {
                        format!("no agent sessions for {}", root.display())
                    } else {
                        format!(
                            "no agent sessions for {} or its {} other worktrees",
                            root.display(),
                            self.model.roots.len() - 1
                        )
                    });
                }
                match tails.and_then(|tails| index::encode(&self.index_spec, &self.model, &tails)) {
                    Ok(bytes) => {
                        let path = self.index_spec.path.clone();
                        let tx = self.tx.clone();
                        std::thread::spawn(move || {
                            if let Err(e) = index::write(&path, &bytes) {
                                let _ = tx.send(Msg::Notice(format!("index not saved: {e}")));
                            }
                        });
                    }
                    Err(e) => self.ui.status_extra = Some(format!("index not saved: {e}")),
                }
                sessions::flush_dirty_spans(&mut self.model, self.idle_gap);
                if let Some(e) = attrib::replay(&mut self.model, &self.state_dir) {
                    self.ui.add_evidence_notice(e);
                }
                for record in std::mem::take(&mut self.startup_watch_records) {
                    attrib::apply_record(&mut self.model, record);
                }
                for batch in std::mem::take(&mut self.pending_observations) {
                    self.apply_observation(batch);
                }
                self.fit();
                self.needs_rebuild = true;
                true
            }
            Msg::GitResult { request_id, result } => self.handle_git_result(request_id, result),
            Msg::ObserverStopped | Msg::JournalFlushed(Ok(())) => false,
            Msg::JournalFlushed(Err(e)) => {
                self.ui.status_extra = Some(format!("checkout journal not flushed: {e}"));
                true
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    let args = Args::parse()?;

    let roots = if args.no_worktrees { vec![args.project.clone()] } else { worktree::discover(&args.project) };
    let mut model = Model::new(roots.clone());
    let linked_worktrees = linked_worktrees(&model);
    model.session_roots = vec![args.omp_dir.clone(), args.claude_dir.clone()];
    let mut sources = Vec::new();
    let harnesses =
        [(Harness::Omp, &args.omp_dir), (Harness::Claude, &args.claude_dir), (Harness::Codex, &args.codex_dir)];
    model.harness_roots = harnesses.iter().map(|(harness, dir)| (*harness, (*dir).clone())).collect();
    for root in &roots {
        for (harness, dir) in &harnesses {
            sources.push(sessions::TailSource {
                harness: *harness,
                root: (*dir).clone(),
                project_root: root.clone(),
                states: Default::default(),
            });
        }
    }

    let attributor = Attributor::new();
    let source_count = sources.len();
    let index_spec = index::Spec {
        path: index::path_for(&args.state_dir, &args.project),
        harness_roots: harnesses.iter().map(|(_, dir)| (*dir).clone()).collect(),
        idle_gap: args.idle_gap,
        roots: roots.clone(),
    };

    let (tx, rx) = mpsc::sync_channel::<Msg>(256);
    {
        let state_dir = args.state_dir.clone();
        let spec = index_spec.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let replay = context_log::load(&state_dir, &spec.roots);
            if tx.send(Msg::JournalLoaded(replay)).is_ok() {
                sessions::spawn_tailer(sources, Some(spec), tx);
            }
        });
    }
    {
        let roots = roots.clone();
        let tx = tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Reflogs(roots.iter().map(|root| antty::reflog::Reflog::load(root)).collect()));
        });
    }

    let disk_roots: Vec<_> = roots.iter().enumerate().map(|(i, r)| (r.clone(), model.nested_roots(i))).collect();
    let lister_tx = disk::spawn_lister(disk_roots.clone(), tx.clone());
    let disk_tx = (!args.no_watch).then_some(lister_tx);
    let observer_roots = if args.no_watch { Vec::new() } else { disk_roots };

    let mut ui_state = UiState::new(!args.no_watch);
    ui_state.loading = Some((0, source_count));
    ui_state.files_view = if args.separate_worktrees { tree::FilesView::Separate } else { tree::FilesView::Merged };
    ui_state.no_color = std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
    if roots.len() > 1 {
        for i in 0..roots.len() {
            ui_state.expand.dir_overrides.insert(NodeKey::checkout_root(&model, i), true);
        }
    }

    let mut terminal = ratatui::init();
    let size = terminal.size()?;
    let root_rect = Rect::new(0, 0, size.width, size.height);
    let layout = ui::compute_layout(root_rect, ui_state.view_mode(), ui_state.sidebar, false);

    let projection = ActivityProjection::unrestricted(&model);
    let tree = Tree::build(&model, ui_state.files_view, &projection, FilesSource::Working);
    let git_tx = Some(antty::git::spawn_queries(tx.clone()));
    let session_budget = ui::session_budget(layout.body_height);
    let mut app = App {
        model,
        linked_worktrees,
        branches: Default::default(),
        tree,
        rows: Vec::new(),
        view: View::new(!args.no_collapse_gaps),
        ui: ui_state,
        attributor,
        idle_gap: args.idle_gap,
        layout,
        wheel_view: false,
        session_budget,
        launch: None,
        suspend: false,
        disk_tx,
        walk_pending: Default::default(),
        walk_stale: Default::default(),
        observer: None,
        observer_roots,
        pending_observations: Vec::new(),
        startup_watch_records: Vec::new(),
        needs_rebuild: false,
        branch_hint_shown: false,
        observations_applied: false,
        state_dir: args.state_dir,
        index_spec,
        tx,
        spec: ProjectionSpec::default(),
        projection,
        pinned: None,
        git_tx,
        git_pending: None,
        git_next: 0,
        target: 0,
        history: None,
    };
    app.refresh_rows();
    app.view.set_activity(timeline::visible_activity(&app.model, &app.projection));
    app.fit();
    app.clamp_view();

    let mut mouse = antty::tui::MouseCapture::default();
    let result = mouse
        .set(!args.no_mouse)
        .map_err(anyhow::Error::from)
        .and_then(|()| run_loop(&mut terminal, &mut app, &rx, &mut mouse, root_rect));
    let flushed = app.stop_observer(&rx);
    drop(mouse);
    ratatui::restore();
    if let Err(e) = flushed {
        eprintln!("checkout journal not flushed: {e}");
    }
    result
}

fn run_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    rx: &mpsc::Receiver<Msg>,
    mouse: &mut antty::tui::MouseCapture,
    mut root: Rect,
) -> anyhow::Result<()> {
    let mut dirty = true;
    let mut drawn_now_col = i64::MIN;
    const DRAIN_BUDGET: Duration = Duration::from_millis(30);
    const INPUT_BUDGET: Duration = Duration::from_millis(8);
    const MIN_LOADING_REFRESH: Duration = Duration::from_millis(250);
    let mut last_refresh = Instant::now();
    let mut refresh_delay = MIN_LOADING_REFRESH;
    loop {
        let layout_before = (app.ui.view_mode(), app.ui.sidebar, app.spec.is_default());
        let position_before = (app.ui.selected, app.view.cursor);
        let drain_started = Instant::now();
        let mut backlog = false;
        while let Ok(msg) = rx.try_recv() {
            dirty |= app.handle_message(msg);
            if drain_started.elapsed() >= DRAIN_BUDGET {
                backlog = true;
                break;
            }
        }
        let loading = app.ui.loading.is_some();
        let refresh_due = !loading || last_refresh.elapsed() >= refresh_delay;
        let mut refresh_cost = Duration::ZERO;
        if app.needs_rebuild && refresh_due {
            let started = loading.then(Instant::now);
            app.rebuild();
            if let Some(started) = started {
                refresh_cost += started.elapsed();
            }
            dirty = true;
        }
        if layout_before != (app.ui.view_mode(), app.ui.sidebar, app.spec.is_default()) {
            app.update_layout(root);
            app.clamp_view();
        } else if position_before != (app.ui.selected, app.view.cursor) {
            app.clamp_view();
        }

        let timeout = if backlog {
            0
        } else if app.needs_rebuild {
            50
        } else {
            200
        };
        let mut input_changed = false;
        if event::poll(Duration::from_millis(timeout))? {
            let started = Instant::now();
            let mut wheel = None;
            loop {
                match event::read()? {
                    // Keep keyboard actions in order. A motion can refocus a participant and
                    // change the rows that the very next key sees.
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        app.apply_wheel(wheel.take());
                        let layout_before = (app.ui.view_mode(), app.ui.sidebar, app.spec.is_default());
                        let position_before = (app.ui.selected, app.view.cursor);
                        let overlay_before = app.ui.shows_git_actions();
                        if app.handle_key(key) {
                            return Ok(());
                        }
                        if let Some(inv) = app.launch.take() {
                            app.ui.flash = if inv.suspend {
                                mouse.hand_off(|| antty::tui::run(terminal, &inv))?
                            } else {
                                antty::tui::run(terminal, &inv)?
                            };
                        }
                        let suspended = std::mem::take(&mut app.suspend);
                        if suspended {
                            app.ui.flash = mouse.hand_off(|| antty::tui::suspend(terminal))?;
                        }
                        let layout_changed =
                            layout_before != (app.ui.view_mode(), app.ui.sidebar, app.spec.is_default());
                        if layout_changed {
                            app.update_layout(root);
                        }
                        // Draft-only keys must not pan the timeline or pull its selection into view.
                        if layout_changed
                            || position_before != (app.ui.selected, app.view.cursor)
                            || !(overlay_before || app.ui.shows_git_actions())
                        {
                            app.clamp_view();
                        }
                        input_changed = true;
                    }
                    Event::Mouse(event) if mouse.enabled() => {
                        if let Some((pane, delta)) = app.wheel_action(event) {
                            // Do not cancel opposite directions at a scroll boundary.
                            if pane == keys::WheelPane::OverlayArrows {
                                input_changed |= app.apply_wheel(Some((pane, delta)));
                                if !app.ui.shows_git_actions() {
                                    app.clamp_view();
                                }
                            } else if let Some((target, amount)) = &mut wheel
                                && *target == pane
                                && amount.signum() == delta.signum()
                            {
                                *amount += delta;
                            } else {
                                input_changed |= app.apply_wheel(wheel.replace((pane, delta)));
                            }
                        }
                    }
                    Event::Resize(width, height) => {
                        app.apply_wheel(wheel.take());
                        root = Rect::new(0, 0, width, height);
                        app.update_layout(root);
                        app.clamp_view();
                        input_changed = true;
                    }
                    _ => {}
                }
                if started.elapsed() >= INPUT_BUDGET || !event::poll(Duration::ZERO)? {
                    break;
                }
            }
            input_changed |= app.apply_wheel(wheel);
            dirty |= input_changed;
        }

        if !dirty && app.view.col_for(chrono::Utc::now()) == drawn_now_col {
            continue;
        }
        if loading && !refresh_due && !input_changed && drawn_now_col != i64::MIN {
            continue;
        }

        let size = terminal.size()?;
        let current_root = Rect::new(0, 0, size.width, size.height);
        // Messages as well as keys can switch the context strip on or off.
        if root != current_root || app.layout.strip_area.is_some() == app.spec.is_default() {
            root = current_root;
            app.update_layout(root);
            app.clamp_view();
        }
        drawn_now_col = app.view.col_for(chrono::Utc::now());

        let draw_started = (loading && refresh_due).then(Instant::now);
        terminal.draw(|f| {
            let app_ref = app.as_ref();
            ui::draw(f, &app_ref);
        })?;
        if let Some(started) = draw_started {
            refresh_cost += started.elapsed();
            // Bound background view work to roughly one fifth of loading time.
            // Input-driven redraws bypass this cadence.
            refresh_delay = MIN_LOADING_REFRESH.max(refresh_cost * 4);
            last_refresh = Instant::now();
        }
        dirty = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scroll_by_one_pushes_selection_to_new_top() {
        assert_eq!(scrolled(0, 0, 30, 10, 1, false), (1, 1));
    }

    #[test]
    fn scroll_by_one_leaves_visible_selection_in_place() {
        assert_eq!(scrolled(5, 12, 30, 10, 1, false), (6, 12));
    }

    #[test]
    fn scroll_at_max_is_a_no_op() {
        assert_eq!(scrolled(20, 29, 30, 10, 1, false), (20, 29));
    }

    #[test]
    fn scroll_up_by_one_pushes_selection_to_new_bottom() {
        assert_eq!(scrolled(10, 19, 30, 10, -1, false), (9, 18));
    }

    #[test]
    fn page_down_carries_selection() {
        assert_eq!(scrolled(0, 3, 30, 10, 8, true), (8, 11));
    }

    #[test]
    fn page_down_on_last_page_clamps_scroll_and_selection() {
        assert_eq!(scrolled(20, 25, 30, 10, 8, true), (20, 29));
    }

    #[test]
    fn page_down_with_fewer_rows_than_viewport() {
        assert_eq!(scrolled(0, 0, 5, 10, 8, true), (0, 4));
    }

    #[test]
    fn page_up_clamps_at_top() {
        assert_eq!(scrolled(3, 5, 30, 10, -8, true), (0, 0));
    }
    #[test]
    fn placing_selected_clamps_at_both_ends() {
        assert_eq!(scroll_placing(25, 30, 10, 0), 20);
        assert_eq!(scroll_placing(15, 30, 10, 5), 10);
        assert_eq!(scroll_placing(3, 30, 10, 9), 0);
        assert_eq!(scroll_placing(2, 5, 10, 0), 0);
    }

    #[test]
    fn counted_activity_jumps_clamp_to_last_available_time() {
        let t0 = chrono::Utc::now();
        let t1 = t0 + chrono::Duration::seconds(10);
        let t2 = t1 + chrono::Duration::seconds(10);
        let times = [t0, t1, t2];
        let cursor = t0 + chrono::Duration::seconds(1);
        assert_eq!(nth_activity(&times, cursor, true, 1), Some(t1));
        assert_eq!(nth_activity(&times, cursor, true, 2), Some(t2));
        assert_eq!(nth_activity(&times, cursor, true, 5), Some(t2));
        assert_eq!(nth_activity(&times, cursor, false, 1), Some(t0));
        assert_eq!(nth_activity(&times, t2 + chrono::Duration::seconds(1), true, 1), None);
    }
}
