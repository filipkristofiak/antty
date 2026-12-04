//! Commands and keys specific to comparison, linked activity, and explicit move chains.

use std::path::PathBuf;

use antty::compare::{ComparisonEndpoint, EndpointSpec};
use antty::context::{PathKind, TimeEvidence};
use antty::git::{GitAnswer, GitRequest};
use antty::model::Scope;
use antty::moves::FileTarget;
use antty::tree::{FileOwner, NodeKey, Row};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::App;
use crate::ui::compare::{self, CompareState, LinkedActivity, PairCursor, PairView};
use crate::ui::{self, Mode};

const READ_ONLY: &str = "read-only; :edit-live opens the live file explicitly";

impl App {
    /// Send one worker query under a fresh request ID; its reply is routed by that ID.
    pub(super) fn send_query(&mut self, request: impl FnOnce(u64) -> GitRequest) -> Result<u64, String> {
        let tx = self.git_tx.as_ref().ok_or("Git queries unavailable")?;
        self.git_next += 1;
        tx.send(request(self.git_next)).map_err(|_| "Git queries unavailable")?;
        Ok(self.git_next)
    }

    pub(super) fn request_compare(&mut self, root: usize, specs: [EndpointSpec; 2], labels: Option<[String; 2]>) {
        if self.ui.mode == Mode::Moves {
            self.ui.flash = Some("q closes the move chain before comparing".into());
            return;
        }
        let checkout = antty::context::CheckoutId(self.model.roots[root].path.clone());
        let nested = self.model.nested_roots(root);
        let watch = self.observer.as_ref().map(|o| o.capture_watch.clone());
        let endpoints = specs.clone();
        let request_id = match self.send_query(|request_id| GitRequest::Compare {
            request_id,
            checkout,
            endpoints,
            nested,
            watch,
        }) {
            Ok(id) => id,
            Err(error) => {
                self.ui.flash = Some(error);
                return;
            }
        };
        let back = self.ui.compare.as_ref().map_or(self.ui.mode, |view| view.back);
        self.close_linked_activity();
        self.ui.compare = Some(CompareState::new(root, specs, request_id, back).with_labels(labels));
        self.ui.git_moves.clear();
        self.ui.mode = Mode::Compare;
    }

    pub(super) fn is_drift_reply(&self, id: u64) -> bool {
        self.ui.compare.as_ref().is_some_and(|view| {
            (view.request_id == id && view.result.is_none())
                || view.pair.as_ref().is_some_and(|pair| pair.pending == Some(id))
        })
    }

    fn compare_context_visible(&self) -> bool {
        self.layout.context_area.is_some() && matches!(self.ui.view_mode(), Mode::Compare | Mode::CompareDetail)
    }

    /// The computed layout may first expose move evidence after a resize or a panel toggle.
    pub(super) fn refresh_compare_context(&mut self) {
        if self.compare_context_visible()
            && let Some(view) = &mut self.ui.compare
        {
            view.ensure_context_moves(&self.model, &self.projection);
        }
    }

    pub(super) fn handle_drift_reply(&mut self, id: u64, result: Result<GitAnswer, String>) -> bool {
        let context_visible = self.compare_context_visible();
        let view = self.ui.compare.as_mut().expect("matched drift request");
        if view.request_id == id {
            view.result = Some(match result {
                Ok(GitAnswer::Comparison(mut result)) => {
                    // Only capture results are unique; commit pairs may share a worker cache entry.
                    if result.captures.iter().any(Option::is_some)
                        && let Some(result) = std::sync::Arc::get_mut(&mut result)
                    {
                        for endpoint in [&mut result.a, &mut result.b] {
                            if let ComparisonEndpoint::Capture { started_at, finished_at, context, .. } = endpoint {
                                *context = self.model.resolve_context(
                                    view.root,
                                    *started_at,
                                    *finished_at,
                                    TimeEvidence::Recorded,
                                );
                            }
                        }
                    }
                    self.ui.git_moves = result.git_moves(view.root, chrono::Utc::now());
                    Ok(result)
                }
                Ok(_) => Err("Unexpected Git comparison reply".into()),
                Err(error) => Err(error),
            });
            view.refresh_counts(&self.model, &self.projection, context_visible);
        } else if let Some(pair) = view.pair.as_mut() {
            pair.pending = None;
            pair.content = Some(match result {
                Ok(GitAnswer::Pair(content)) => Ok(content),
                Ok(_) => Err("Unexpected Git content reply".into()),
                Err(error) => Err(error),
            });
        }
        true
    }

    pub(super) fn refresh_drift(&mut self) {
        let context_visible = self.compare_context_visible();
        if let Some(state) = self.ui.compare.as_mut() {
            state.refresh_counts(&self.model, &self.projection, context_visible);
            if let Some(activity) = self.ui.linked_activity.as_mut() {
                activity.refresh(state, &self.model, &self.projection);
            }
        }
        self.refresh_moves();
    }

    fn open_pair(&mut self) {
        let Some(view) = &self.ui.compare else { return };
        let Some(result) = view.ready().cloned() else { return };
        let row = view.selected;
        let Some(relation) = result.relations.get(row) else { return };
        let side = usize::from(relation.a.is_none());
        let pending = self.send_query(|request_id| GitRequest::InspectPair { request_id, comparison: result, row });
        let (pending, content) = match pending {
            Ok(id) => (Some(id), None),
            Err(error) => (None, Some(Err(error))),
        };
        self.ui.compare.as_mut().unwrap().pair = Some(PairView { pending, content, cursor: PairCursor::new(side) });
        self.ui.mode = Mode::CompareDetail;
    }

    fn open_linked_activity(&mut self) {
        let Some(state) = self.ui.compare.as_ref() else { return };
        if state.row().is_none() || state.pair.as_ref().is_some_and(|p| p.pending.is_some()) {
            return;
        }
        let mut activity = LinkedActivity {
            row: state.selected,
            back: self.ui.mode,
            revision: self.model.revision,
            previous: (self.ui.detail_selected, self.ui.detail_scroll, self.ui.diff_scroll),
            events: Vec::new(),
        };
        activity.refresh(state, &self.model, &self.projection);
        self.ui.linked_activity = Some(activity);
        self.ui.detail_selected = 0;
        self.ui.detail_scroll = 0;
        self.ui.mode = Mode::Detail;
    }

    pub(super) fn close_linked_activity(&mut self) -> bool {
        let Some(activity) = self.ui.linked_activity.take() else { return false };
        (self.ui.detail_selected, self.ui.detail_scroll, self.ui.diff_scroll) = activity.previous;
        self.ui.mode = activity.back;
        true
    }

    pub(super) fn handle_key_compare(&mut self, key: KeyEvent) -> bool {
        let Some(view) = self.ui.compare.as_ref() else { return false };
        let last = view.ready().map_or(0, |r| r.relations.len().saturating_sub(1));
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.ui.mode = view.back;
                self.ui.compare = None;
            }
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Enter => self.open_pair(),
            KeyCode::Char('a') => self.open_linked_activity(),
            KeyCode::Char('e') => self.ui.flash = Some("read-only comparison; Enter inspects the pair".into()),
            _ => {
                let page = self.layout.reader_area.height.saturating_sub(6) / 2;
                self.ui.compare.as_mut().unwrap().selected = navigate(key, view.selected, last, page);
            }
        }
        false
    }

    pub(super) fn handle_key_pair(&mut self, key: KeyEvent) -> bool {
        let Some(view) = &self.ui.compare else { return false };
        let max = compare::pair_lines(view).saturating_sub(1);
        let Some(pair) = self.ui.compare.as_mut().and_then(|v| v.pair.as_mut()) else { return false };
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.ui.compare.as_mut().unwrap().pair = None;
                self.ui.mode = Mode::Compare;
            }
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Char('a') => self.open_linked_activity(),
            KeyCode::Char('e') => self.ui.flash = Some(READ_ONLY.into()),
            KeyCode::Char('D') => {
                if let Some(patch) = pair.patch_text() {
                    self.launch = Some(crate::delta::invocation(patch.to_owned(), self.ui.no_color));
                } else {
                    self.ui.flash = Some(
                        if pair.pending.is_some() { "Loading pinned content" } else { "No pinned text patch" }.into(),
                    );
                }
            }
            _ => {
                let has_patch = pair.patch_text().is_some();
                let page =
                    compare_page(self.layout.reader_area.height, self.layout.reader_area.width, pair.cursor, has_patch);
                pair_cursor_key(key, &mut pair.cursor, has_patch, max, page);
            }
        }
        false
    }

    pub(super) fn readonly_linked(&mut self) -> bool {
        if self.ui.linked_activity.is_some() {
            self.ui.flash = Some(READ_ONLY.into());
            true
        } else {
            false
        }
    }

    pub(super) fn open_moves(&mut self) {
        if self.ui.mode == Mode::Moves {
            return;
        }
        let target = match self.move_target() {
            Ok(target) => target,
            Err(error) => {
                self.ui.flash = Some(error);
                return;
            }
        };
        self.show_moves(target);
    }

    pub(super) fn open_moves_at(&mut self, root: usize, rel: PathBuf) {
        if self.ui.mode != Mode::Moves {
            self.show_moves(FileTarget::project(root, rel));
        }
    }

    fn show_moves(&mut self, target: FileTarget) {
        self.ui.moves = Some(ui::moves::MovesView::new(target, self.ui.mode));
        self.refresh_moves();
        self.ui.mode = Mode::Moves;
    }

    fn move_target(&self) -> Result<FileTarget, String> {
        match self.ui.mode {
            Mode::Detail | Mode::Diff => {
                let Some(ui::DetailItem::Event(i)) = ui::detail::selected_item(&self.as_ref()) else {
                    return Err("select a file event".into());
                };
                let event = &self.model.events[i];
                if matches!(event.scope, Scope::Mcp | Scope::WebFetch | Scope::WebSearch) {
                    return Err("not a file event".into());
                }
                Ok(FileTarget { scope: event.scope, rel: event.rel.clone() })
            }
            Mode::Content => {
                let view = self.ui.content.as_ref().ok_or("no file selected")?;
                Ok(FileTarget::project(view.root, view.rel.clone()))
            }
            Mode::CompareDetail | Mode::Compare => {
                let (root, rel) =
                    self.ui.compare.as_ref().and_then(|view| view.target()).ok_or("select an endpoint file")?;
                Ok(FileTarget::project(root, rel))
            }
            Mode::Normal => {
                let Some(Row::Node(i)) = self.selected_row() else { return Err("select a checkout file".into()) };
                let node = &self.tree.nodes[i];
                let NodeKey::File { owner, rel, kind } = &node.key else { return Err("select a checkout file".into()) };
                if *kind == PathKind::Directory {
                    return Err("select a file, not a directory".into());
                }
                let root = match owner {
                    FileOwner::Checkout(checkout) => {
                        self.model.checkout_root(checkout).ok_or("checkout unavailable")?
                    }
                    FileOwner::Merged => {
                        // A merged row has no unique checkout. Prefer a single observed owner; if
                        // several own it, make the user choose via the separate view.
                        let mut owners = node.events.iter().filter_map(|&i| match self.model.events[i].scope {
                            Scope::Project(root) => Some(root),
                            _ => None,
                        });
                        let first = owners.next();
                        if let Some(root) = first {
                            if owners.any(|other| other != root) {
                                return Err("merged path has several checkout histories; press w to choose one".into());
                            }
                            root
                        } else if let [root] = node.present_in.as_slice() {
                            *root
                        } else {
                            self.pinned_root().unwrap_or(self.target)
                        }
                    }
                };
                Ok(FileTarget::project(root, rel.clone()))
            }
            _ => Err("select a file row or file event first".into()),
        }
    }

    fn refresh_moves(&mut self) {
        if let Some(view) = self.ui.moves.as_mut() {
            view.refresh(&self.model, &self.projection, &self.ui.git_moves);
        }
    }

    pub(super) fn handle_key_moves(&mut self, key: KeyEvent) -> bool {
        let Some(view) = self.ui.moves.as_mut() else { return false };
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.ui.mode = view.back;
                self.ui.moves = None;
            }
            KeyCode::Char('?') => self.open_help(),
            KeyCode::Tab => view.history_focus = !view.history_focus,
            KeyCode::Enter if !view.history_focus => {
                if let Some(link) = view.links.get(view.selected) {
                    if !ui::moves::in_scope(&self.model, &self.spec.activity, link) {
                        self.ui.flash = Some("Link is outside the active scope; use :scope to change it".into());
                    } else {
                        match view.chain.follow(link) {
                            Ok(()) => {
                                view.reset_cursor();
                                self.refresh_moves();
                            }
                            Err(error) => self.ui.flash = Some(error),
                        }
                    }
                }
            }
            KeyCode::Backspace if view.chain.back() => {
                view.reset_cursor();
                self.refresh_moves();
            }
            KeyCode::Char('e') => self.ui.flash = Some("move history is read-only; q goes back".into()),
            _ => {
                let (cursor, len) = if view.history_focus {
                    (&mut view.history_scroll, view.history.len())
                } else {
                    (&mut view.selected, view.links.len())
                };
                *cursor = navigate(key, *cursor, len.saturating_sub(1), self.layout.status_area.y / 4);
            }
        }
        false
    }
}

pub(super) fn compare_page(height: u16, width: u16, cursor: PairCursor, has_patch: bool) -> u16 {
    let text = height.saturating_sub(6);
    if width >= 100 || cursor.patch && has_patch { text / 2 } else { text / 4 }
}

/// Side, patch/text, wrap and scrolling keys of a read-only pair reader.
pub(super) fn pair_cursor_key(key: KeyEvent, cursor: &mut PairCursor, has_patch: bool, max: usize, page: u16) {
    match key.code {
        KeyCode::Tab if has_patch => {
            cursor.patch = !cursor.patch;
            cursor.scroll = 0;
        }
        KeyCode::Char('w') => cursor.wrap = !cursor.wrap,
        KeyCode::Char('h') | KeyCode::Left => {
            cursor.side = 0;
            if !cursor.patch || !has_patch {
                cursor.scroll = 0;
            }
        }
        KeyCode::Char('l') | KeyCode::Right => {
            cursor.side = 1;
            if !cursor.patch || !has_patch {
                cursor.scroll = 0;
            }
        }
        _ => cursor.scroll = navigate(key, cursor.scroll, max, page),
    }
}

pub(super) fn navigate(key: KeyEvent, current: usize, last: usize, page: u16) -> usize {
    let page = usize::from(page.max(1));
    match key.code {
        KeyCode::Char('j') | KeyCode::Down => current.saturating_add(1).min(last),
        KeyCode::Char('k') | KeyCode::Up => current.saturating_sub(1),
        KeyCode::Char('g') | KeyCode::Home => 0,
        KeyCode::Char('G') | KeyCode::End => last,
        KeyCode::PageDown => current.saturating_add(2 * page).min(last),
        KeyCode::PageUp => current.saturating_sub(2 * page),
        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => current.saturating_add(page).min(last),
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => current.saturating_sub(page),
        _ => current,
    }
}
