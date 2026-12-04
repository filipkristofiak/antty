//! `d` on a FILES leaf: choose its checkout, then inspect recorded edits, HEAD → work now or the
//! commits that change the path. Never retargets the app, changes the scope or tree source, or
//! moves the selection and the timeline cursor.

use antty::context::{CheckoutId, Oid};
use antty::git::{FilePairSource, GitAnswer, GitRequest};
use antty::history::{self, BaseNeed};
use antty::model::Scope;
use antty::projection::TreeSource;
use antty::tree::{FileOwner, NodeKey, Row};
use crossterm::event::{KeyCode, KeyEvent};

use crate::App;
use crate::drift::{compare_page, navigate, pair_cursor_key};
use crate::ui::compare::PairCursor;
use crate::ui::file_review::{
    self as review, CheckoutChoice, CommitList, FileReview, HeadFact, Page, PairPage, Recorded, RecordedPatch,
    ReviewSource, ReviewTarget,
};
use crate::ui::{self, Mode};

impl App {
    pub(super) fn open_file_review(&mut self) {
        if let Some(why) = self.history_stale() {
            self.ui.flash = Some(why);
            return;
        }
        let Some(idx) = review::reviewable(&self.tree, self.selected_row()) else {
            self.ui.flash = Some(review::NOT_A_FILE.into());
            return;
        };
        let node = &self.tree.nodes[idx];
        let NodeKey::File { owner, rel, kind } = &node.key else { return };
        let single = match owner {
            // An explicit owner is that checkout, whether or not the path still exists there.
            FileOwner::Checkout(checkout) => match self.model.checkout_root(checkout) {
                Some(root) => Some(root),
                None => {
                    self.ui.flash = Some("checkout unavailable".into());
                    return;
                }
            },
            FileOwner::Merged if self.spec.history.is_some() => self.pinned_root(),
            FileOwner::Merged => None,
        };
        let mut file = FileReview {
            origin: node.key.clone(),
            rel: rel.clone(),
            kind: *kind,
            target: None,
            head: None,
            opened_head: None,
            recorded: Recorded::default(),
            pages: Vec::new(),
            parked: Default::default(),
            active: None,
        };
        let choices = match single {
            Some(root) => vec![CheckoutChoice { root, evidence: Vec::new() }],
            None => self.checkout_choices(idx),
        };
        if let [choice] = choices.as_slice() {
            let root = choice.root;
            self.ui.file_review = Some(file);
            self.choose_review_checkout(root);
        } else {
            // No evidence either way: every known checkout, each marked presence unknown.
            let choices = if choices.is_empty() {
                (0..self.model.roots.len()).map(|root| CheckoutChoice { root, evidence: Vec::new() }).collect()
            } else {
                choices
            };
            file.pages.push(Page::Checkouts { choices, selected: 0 });
            self.ui.file_review = Some(file);
        }
        self.ui.mode = Mode::FileReview;
    }

    /// Checkouts the merged leaf has evidence in: visible recorded activity, the cached
    /// working listing, or the pinned tree's own `(path, kind)`. Activity-only rows are not
    /// presence, and nothing here stats the disk.
    pub(super) fn checkout_choices(&self, idx: usize) -> Vec<CheckoutChoice> {
        let node = &self.tree.nodes[idx];
        let NodeKey::File { rel, kind, .. } = &node.key else { return Vec::new() };
        let mut choices: Vec<CheckoutChoice> = Vec::new();
        let mut add = |root: usize, evidence: &'static str| match choices.iter_mut().find(|c| c.root == root) {
            Some(choice) if choice.evidence.contains(&evidence) => {}
            Some(choice) => choice.evidence.push(evidence),
            None => choices.push(CheckoutChoice { root, evidence: vec![evidence] }),
        };
        // Presence first: it says the path is there; activity only says it was touched.
        for &root in &node.present_in {
            add(root, "on disk");
        }
        if let (TreeSource::Pinned { checkout, .. }, Some(entries)) = (&self.spec.source, &self.pinned)
            && let Some(root) = self.model.checkout_root(checkout)
            && entries.iter().any(|e| e.rel == *rel && e.kind == *kind)
        {
            add(root, "in pinned tree");
        }
        for &i in &node.events {
            if let Scope::Project(root) = self.model.events[i].scope
                && self.projection.visible(&self.model, i)
            {
                add(root, "recorded activity in this view");
            }
        }
        choices.sort_by_key(|choice| choice.root);
        choices
    }

    fn review_source(&self, root: usize) -> ReviewSource {
        if let Some(spec) = &self.spec.history
            && self.model.checkout_root(&spec.checkout) == Some(root)
        {
            let (context, head) = history::base_need(&self.model, &spec.checkout, spec.at);
            return ReviewSource::Historical { at: spec.at, head, context };
        }
        match &self.spec.source {
            TreeSource::Pinned { checkout, commit, label, .. } if self.model.checkout_root(checkout) == Some(root) => {
                ReviewSource::Pinned { label: label.clone(), commit: commit.clone() }
            }
            _ => ReviewSource::Working,
        }
    }

    fn choose_review_checkout(&mut self, root: usize) {
        let source = self.review_source(root);
        // Only the working tree names a live HEAD; read it once, off the draw path.
        let head = (source == ReviewSource::Working).then(|| {
            let checkout = CheckoutId(self.model.roots[root].path.clone());
            match self.send_query(|request_id| GitRequest::FileHead { request_id, checkout }) {
                Ok(id) => HeadFact::Pending(id),
                Err(why) => HeadFact::Known(Err(why)),
            }
        });
        let Some(file) = self.ui.file_review.as_mut() else { return };
        file.recorded = Recorded::collect(&self.model, &self.projection, &self.tree, &file.origin, root, &file.rel);
        file.target = Some(ReviewTarget { root, source });
        file.head = head;
        file.pages.push(Page::Actions { selected: 0 });
    }

    /// After every rebuild: recorded indices are disposable, so re-collect them and re-find each
    /// recorded selection by its observation identity, never by its old position.
    pub(super) fn refresh_file_review(&mut self) {
        let Some(file) = self.ui.file_review.as_mut() else { return };
        let Some(target) = &file.target else { return };
        file.recorded =
            Recorded::collect(&self.model, &self.projection, &self.tree, &file.origin, target.root, &file.rel);
        let recorded = &file.recorded;
        let mut lost = false;
        let mut forget = |selected: &mut Option<review::ObsKey>| {
            *selected = None;
            lost = true;
        };
        for page in file.pages.iter_mut().chain(file.parked.iter_mut().flatten()) {
            match page {
                Page::Recorded { cursor, selected } => {
                    match selected.as_ref().map(|key| recorded.find(key).and_then(|pos| recorded.group_of(pos))) {
                        Some(Some(group)) => *cursor = group,
                        Some(None) => forget(selected),
                        None => {}
                    }
                    *cursor = (*cursor).min(recorded.groups.len().saturating_sub(1));
                }
                Page::Call { lead, cursor, selected } => {
                    let group = recorded.find(lead).and_then(|pos| recorded.group_of(pos)).map(|g| &recorded.groups[g]);
                    let found = selected
                        .as_ref()
                        .map(|key| recorded.find(key).and_then(|pos| group?.iter().position(|&p| p == pos)));
                    match found {
                        Some(Some(at)) => *cursor = at,
                        Some(None) => forget(selected),
                        None => {}
                    }
                    *cursor = (*cursor).min(group.map_or(0, |g| g.len().saturating_sub(1)));
                }
                _ => {}
            }
        }
        if lost {
            self.ui.flash = Some(review::SELECTION_CHANGED.into());
        }
    }

    fn close_file_review(&mut self) {
        let Some(file) = self.ui.file_review.take() else { return };
        self.ui.mode = Mode::Normal;
        if let Some(idx) = self.tree.find_by_key(&file.origin)
            && let Some(pos) = self.rows.iter().position(|row| *row == Row::Node(idx))
        {
            self.ui.selected = pos;
            self.clamp_scroll();
        }
    }

    pub(super) fn is_file_review_reply(&self, id: u64) -> bool {
        self.ui.file_review.as_ref().is_some_and(|file| {
            file.head == Some(HeadFact::Pending(id)) || file.all_pages().any(|page| page.awaits(id))
        })
    }

    /// Applies a reply to the page still waiting for it; never changes the mode, so Help opened
    /// over a pending page stays open.
    pub(super) fn handle_file_review_reply(&mut self, id: u64, result: Result<GitAnswer, String>) -> bool {
        let Some(file) = self.ui.file_review.as_mut() else { return false };
        if file.head == Some(HeadFact::Pending(id)) {
            let head = match result {
                Ok(GitAnswer::Head(head)) => Ok(head),
                Ok(_) => Err("Unexpected Git reply".into()),
                Err(why) => Err(why),
            };
            if let Ok(head) = &head {
                file.opened_head.get_or_insert_with(|| head.clone());
            }
            file.head = Some(HeadFact::Known(head));
            return true;
        }
        // An answer not on screen still takes its reply, so switching back shows it.
        let Some(page) = file.pages.iter_mut().chain(file.parked.iter_mut().flatten()).find(|page| page.awaits(id))
        else {
            return false;
        };
        let mut parents = None;
        let mut fresh_head = None;
        match page {
            Page::Pair(pair) => {
                pair.pending = None;
                pair.result = Some(match result {
                    Ok(GitAnswer::FilePair(found)) => {
                        // A deletion has only an A side to show when the patch is toggled off.
                        pair.cursor.side = usize::from(found.entries[1].is_some() || found.entries[0].is_none());
                        if let antty::git::FileEndpoint::Head(head) = &found.endpoints[0] {
                            fresh_head = Some(head.clone());
                        }
                        Ok(found)
                    }
                    Ok(_) => Err("Unexpected Git reply".into()),
                    Err(why) => Err(why),
                });
            }
            Page::Commits(list) if list.pending == Some(id) => {
                list.pending = None;
                match result {
                    Ok(GitAnswer::FileHistory(page)) => {
                        fresh_head.clone_from(&page.head);
                        list.apply(&page);
                    }
                    Ok(_) => list.error = Some("Unexpected Git reply".into()),
                    Err(why) => list.error = Some(why),
                }
            }
            Page::Commits(list) => {
                let (_, commit) = list.opening.take().expect("awaited parents");
                match result {
                    Ok(GitAnswer::FileParents(found)) => parents = Some((commit, found)),
                    Ok(_) => self.ui.flash = Some("Unexpected Git reply".into()),
                    Err(why) => self.ui.flash = Some(why),
                }
            }
            _ => {}
        }
        // A later read of the live HEAD supersedes the one the header showed.
        if let Some(head) = fresh_head
            && file.head.is_some()
        {
            file.opened_head.get_or_insert_with(|| head.clone());
            file.head = Some(HeadFact::Known(Ok(head)));
        }
        if let Some((commit, found)) = parents {
            self.open_commit(commit, found);
        }
        true
    }

    /// Ordered actual parents of the chosen commit: inspect a single parent or a root directly,
    /// let the user choose among several.
    fn open_commit(&mut self, commit: Oid, parents: Vec<Oid>) {
        let context = self.ui.file_review.as_ref().and_then(|file| {
            let source = file.target.as_ref().map(|t| &t.source)?;
            let header = match &file.head {
                Some(HeadFact::Known(Ok(head))) => Some(head),
                _ => None,
            };
            file.all_pages().find_map(|page| match page {
                Page::Commits(list) => list
                    .commits
                    .iter()
                    .find(|c| c.oid == commit)
                    .map(|c| review::commit_context(list, source, c, header)),
                _ => None,
            })
        });
        match parents.as_slice() {
            [] => self.request_file_pair(FilePairSource::Commit { commit, parent: None }, context),
            [parent] => {
                let parent = Some(parent.clone());
                self.request_file_pair(FilePairSource::Commit { commit, parent }, context);
            }
            _ => {
                let Some(file) = self.ui.file_review.as_mut() else { return };
                let found = file.all_pages().find_map(|page| match page {
                    Page::Commits(list) => list.commits.iter().find(|c| c.oid == commit).cloned(),
                    _ => None,
                });
                if let Some(commit) = found {
                    file.push(2, Page::Parents { commit, parents, selected: 0 });
                }
            }
        }
    }

    fn review_checkout(&self) -> Option<(usize, CheckoutId, std::path::PathBuf)> {
        let file = self.ui.file_review.as_ref()?;
        let root = file.target.as_ref()?.root;
        Some((root, CheckoutId(self.model.roots[root].path.clone()), file.rel.clone()))
    }

    fn request_file_pair(&mut self, source: FilePairSource, context: Option<String>) {
        let Some((root, checkout, rel)) = self.review_checkout() else { return };
        let nested = self.model.nested_roots(root);
        let watch = self.observer.as_ref().map(|o| o.capture_watch.clone());
        let sent = self.send_query(|request_id| GitRequest::InspectFile {
            request_id,
            checkout,
            rel,
            source: source.clone(),
            nested,
            watch,
        });
        let (pending, result) = match sent {
            Ok(id) => (Some(id), None),
            Err(why) => (None, Some(Err(why))),
        };
        // HEAD → work is the second answer; a commit's change belongs to Commits.
        let lens = if source == FilePairSource::HeadWork { 1 } else { 2 };
        let page = PairPage { source, context, pending, result, cursor: PairCursor::new(1) };
        if let Some(file) = self.ui.file_review.as_mut() {
            file.push(lens, Page::Pair(page));
        }
    }

    /// One page of path history from `anchor` (live HEAD when `None`), starting at `skip`.
    fn request_file_history(&mut self, anchor: Option<Oid>, skip: usize) -> Result<u64, String> {
        let (_, checkout, rel) = self.review_checkout().ok_or("no checkout chosen")?;
        self.send_query(|request_id| GitRequest::FileHistory { request_id, checkout, rel, anchor, skip })
    }

    /// Where Commits starts: `Some(None)` is the live HEAD; `None` when the source has no commit.
    fn source_anchor(&self) -> Option<Option<Oid>> {
        let target = self.ui.file_review.as_ref()?.target.as_ref()?;
        match &target.source {
            ReviewSource::Working => Some(None),
            ReviewSource::Pinned { commit, .. } | ReviewSource::Historical { head: BaseNeed::Commit(commit), .. } => {
                Some(Some(commit.clone()))
            }
            ReviewSource::Historical { .. } => None,
        }
    }

    fn open_file_history(&mut self) {
        let Some(anchor) = self.source_anchor() else { return };
        let mut list = CommitList::default();
        match self.request_file_history(anchor, 0) {
            Ok(id) => list.pending = Some(id),
            Err(why) => list.error = Some(why),
        }
        if let Some(file) = self.ui.file_review.as_mut() {
            file.push(2, Page::Commits(list));
        }
    }

    /// Opens answer `lens` afresh from its first page, reading Git or the disk if it needs to;
    /// whatever it held before is dropped. The answer on screen is parked as it was.
    fn open_answer(&mut self, lens: usize) {
        let Some(file) = self.ui.file_review.as_mut() else { return };
        let Some(menu) = file.menu_at() else { return };
        if let Some(why) = review::action_rows(file).swap_remove(lens).disabled {
            self.ui.flash = Some(why.into());
            return;
        }
        if let Some(active) = file.active.take() {
            file.parked[active] = file.pages.split_off(menu + 1);
        }
        file.parked[lens].clear();
        file.active = Some(lens);
        if let Some(Page::Actions { selected }) = file.pages.get_mut(menu) {
            *selected = lens;
        }
        match lens {
            0 => {
                let selected = file.recorded.lead(0).cloned();
                file.pages.push(Page::Recorded { cursor: 0, selected });
            }
            1 => self.request_file_pair(FilePairSource::HeadWork, Some(review::HEAD_WORK_SCOPE.into())),
            _ => self.open_file_history(),
        }
    }

    /// `1`/`2`/`3`: shows an answer exactly where it was left, opening it the first time. Never
    /// re-reads: an answer already read keeps its result and its time.
    fn switch_answer(&mut self, lens: usize) {
        let Some(file) = self.ui.file_review.as_mut() else { return };
        let Some(menu) = file.menu_at() else { return };
        if file.active == Some(lens) {
            return;
        }
        if file.parked[lens].is_empty() {
            return self.open_answer(lens);
        }
        if let Some(active) = file.active.take() {
            file.parked[active] = file.pages.split_off(menu + 1);
        }
        file.active = Some(lens);
        if let Some(Page::Actions { selected }) = file.pages.get_mut(menu) {
            *selected = lens;
        }
        let parked = std::mem::take(&mut file.parked[lens]);
        file.pages.extend(parked);
    }

    fn open_recorded_patch(&mut self, i: usize) {
        let app = self.as_ref();
        let e = &self.model.events[i];
        let heading = review::event_parts(&app, i);
        let crumb = review::event_crumb(&self.model, i);
        let event = review::ObsKey::of(&self.model, e);
        // History withholds bytes captured after the instant: check before making any patch.
        let patch = match ui::detail::withheld(&app, e) {
            Some(at) => Err(format!("content captured after {}: not shown in history", ui::history::hms(at))),
            None => crate::delta::event_patch(&self.model, e).map_err(str::to_owned),
        };
        // The strip as it stands now, marker included, travels with the patch.
        let marks =
            app.ui.file_review.as_ref().map(|file| review::strip_marks(&app, file, Some(i))).unwrap_or_default();
        if let Some(file) = self.ui.file_review.as_mut() {
            let (range, members) = (file.recorded.range(&self.model), file.recorded.members(&self.model));
            file.pages.push(Page::Patch(Box::new(RecordedPatch {
                event,
                crumb,
                heading,
                patch,
                scroll: 0,
                wrap: false,
                range,
                marks,
                members,
            })));
        }
    }

    pub(super) fn handle_key_file_review(&mut self, key: KeyEvent) -> bool {
        let Some(file) = self.ui.file_review.as_mut() else {
            self.ui.mode = Mode::Normal;
            return false;
        };
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                // Popping a page drops whatever reply it was waiting for.
                file.pages.pop();
                match file.pages.last() {
                    // An answer backed out of its first page is closed; Enter or its number reopens it.
                    Some(Page::Actions { .. }) => file.active = None,
                    // Back at the checkout choice: nothing is chosen, so no header may name one.
                    Some(Page::Checkouts { .. }) => {
                        file.target = None;
                        file.head = None;
                        file.opened_head = None;
                        file.recorded = Recorded::default();
                        file.parked = Default::default();
                        file.active = None;
                    }
                    _ => {}
                }
                if file.pages.is_empty() {
                    self.close_file_review();
                }
                return false;
            }
            KeyCode::Char(digit @ '1'..='3') if file.target.is_some() => {
                self.switch_answer(usize::from(digit as u8 - b'1'));
                return false;
            }
            KeyCode::Char('?') => {
                self.open_help();
                return false;
            }
            KeyCode::Char('e') => {
                self.ui.flash = Some("read-only review; q goes back".into());
                return false;
            }
            _ => {}
        }
        let list_page = self.layout.reader_area.height.saturating_sub(6) / 2;
        let enter = key.code == KeyCode::Enter;
        match file.pages.last_mut() {
            Some(Page::Checkouts { choices, selected }) => {
                if enter {
                    let root = choices[(*selected).min(choices.len() - 1)].root;
                    self.choose_review_checkout(root);
                } else {
                    *selected = navigate(key, *selected, choices.len().saturating_sub(1), list_page);
                }
            }
            Some(Page::Actions { selected }) => {
                if !enter {
                    *selected = navigate(key, *selected, 2, list_page);
                    return false;
                }
                // Enter opens afresh, so it also re-reads an answer already read.
                let choice = *selected;
                self.open_answer(choice);
            }
            Some(Page::Recorded { cursor, selected }) => {
                if !enter {
                    // Only a key that moves re-selects; anything else leaves a lost selection lost.
                    if moves(key) {
                        *cursor = navigate(key, *cursor, file.recorded.groups.len().saturating_sub(1), list_page);
                        *selected = file.recorded.lead(*cursor).cloned();
                    }
                    return false;
                }
                // Resolve against current evidence, never an index from an older model.
                if self.needs_rebuild || file.recorded.revision != self.model.revision {
                    self.rebuild();
                }
                let Some(file) = self.ui.file_review.as_mut() else { return false };
                let Some(Page::Recorded { selected, .. }) = file.pages.last_mut() else { return false };
                let Some(key) = selected.clone() else {
                    self.ui.flash = Some(review::SELECTION_CHANGED.into());
                    return false;
                };
                let recorded = &file.recorded;
                match recorded.find(&key).and_then(|pos| recorded.group_of(pos)).map(|g| recorded.groups[g].as_slice())
                {
                    // A call that left one record opens it; several get their own page first.
                    Some([pos]) => {
                        let i = recorded.writes[*pos];
                        self.open_recorded_patch(i);
                    }
                    Some(_) => file.pages.push(Page::Call { lead: key.clone(), cursor: 0, selected: Some(key) }),
                    None => {
                        *selected = None;
                        self.ui.flash = Some(review::SELECTION_CHANGED.into());
                    }
                }
            }
            Some(Page::Call { lead, cursor, selected }) => {
                let recorded = &file.recorded;
                let group =
                    recorded.find(lead).and_then(|pos| recorded.group_of(pos)).map(|g| recorded.groups[g].clone());
                let Some(group) = group else { return false };
                if !enter {
                    if moves(key) {
                        *cursor = navigate(key, *cursor, group.len().saturating_sub(1), list_page);
                        *selected = Some(recorded.keys[group[*cursor]].clone());
                    }
                    return false;
                }
                if self.needs_rebuild || file.recorded.revision != self.model.revision {
                    self.rebuild();
                }
                let Some(file) = self.ui.file_review.as_mut() else { return false };
                let Some(Page::Call { selected, .. }) = file.pages.last() else { return false };
                match selected.as_ref().and_then(|key| file.recorded.find(key)) {
                    Some(pos) => {
                        let i = file.recorded.writes[pos];
                        self.open_recorded_patch(i);
                    }
                    None => self.ui.flash = Some(review::SELECTION_CHANGED.into()),
                }
            }
            Some(Page::Patch(patch)) => match (&patch.patch, key.code) {
                (Ok(text), KeyCode::Char('D')) => {
                    self.launch = Some(crate::delta::invocation(text.clone(), self.ui.no_color))
                }
                (Err(_), KeyCode::Char('D')) => self.ui.flash = Some("No recorded patch for this change".into()),
                (Ok(_), KeyCode::Char('w')) => patch.wrap = !patch.wrap,
                (Ok(text), _) => {
                    let last = text.lines().count().saturating_sub(1);
                    patch.scroll = navigate(key, patch.scroll, last, list_page);
                }
                _ => {}
            },
            Some(Page::Commits(list)) => {
                let rows = list.rows();
                if !enter {
                    list.selected = navigate(key, list.selected, rows.saturating_sub(1), list_page);
                    return false;
                }
                if list.error.is_some() {
                    // Retry the failed page; a known anchor stays fixed across retries.
                    let (known, skip) = (list.anchor.clone(), list.next_skip);
                    let Some(anchor) = known.or_else(|| self.source_anchor()) else { return false };
                    let sent = self.request_file_history(anchor, skip);
                    let Some(Page::Commits(list)) = self.ui.file_review.as_mut().and_then(|f| f.pages.last_mut())
                    else {
                        return false;
                    };
                    match sent {
                        Ok(id) => {
                            list.error = None;
                            list.pending = Some(id);
                        }
                        Err(why) => list.error = Some(why),
                    }
                    return false;
                }
                if list.pending.is_some() || list.opening.is_some() || rows == 0 {
                    return false;
                }
                if list.selected >= list.commits.len() {
                    // Later pages reuse the anchor resolved for the first one.
                    let anchor = list.anchor.clone().flatten();
                    let skip = list.next_skip;
                    let sent = self.request_file_history(anchor, skip);
                    let Some(Page::Commits(list)) = self.ui.file_review.as_mut().and_then(|f| f.pages.last_mut())
                    else {
                        return false;
                    };
                    match sent {
                        Ok(id) => list.pending = Some(id),
                        Err(why) => list.error = Some(why),
                    }
                    return false;
                }
                let commit = list.commits[list.selected].oid.clone();
                let (Some((_, checkout, _)), oid) = (self.review_checkout(), commit.clone()) else { return false };
                match self.send_query(|request_id| GitRequest::FileParents { request_id, checkout, commit: oid }) {
                    Ok(id) => {
                        if let Some(Page::Commits(list)) = self.ui.file_review.as_mut().and_then(|f| f.pages.last_mut())
                        {
                            list.opening = Some((id, commit));
                        }
                    }
                    Err(why) => self.ui.flash = Some(why),
                }
            }
            Some(Page::Parents { commit, parents, selected }) => {
                if enter {
                    let source =
                        FilePairSource::Commit { commit: commit.oid.clone(), parent: Some(parents[*selected].clone()) };
                    let context = Some(format!(
                        "{} · parent {} of {}",
                        review::commit_summary(commit),
                        *selected + 1,
                        parents.len()
                    ));
                    self.request_file_pair(source, context);
                } else {
                    *selected = navigate(key, *selected, parents.len().saturating_sub(1), list_page);
                }
            }
            Some(Page::Pair(pair)) if enter && matches!(pair.result, Some(Err(_))) => {
                // A failed comparison retries in place: the same endpoints, a fresh read.
                let (source, context) = (pair.source.clone(), pair.context.clone());
                file.pages.pop();
                self.request_file_pair(source, context);
            }
            Some(Page::Pair(pair)) => {
                let has_patch = pair.patch().is_some();
                // One shown text, or a patch with no side marker: there is no side to move to.
                let one_text = matches!(&pair.result, Some(Ok(found)) if review::one_text(found));
                let sideless = one_text || (pair.cursor.patch && has_patch);
                match key.code {
                    KeyCode::Char('D') => match pair.patch() {
                        Some(patch) => self.launch = Some(crate::delta::invocation(patch.to_owned(), self.ui.no_color)),
                        None => {
                            self.ui.flash = Some(
                                if pair.pending.is_some() {
                                    "Reading this path"
                                } else {
                                    "No text patch for this pair"
                                }
                                .into(),
                            )
                        }
                    },
                    KeyCode::Char('h' | 'l') | KeyCode::Left | KeyCode::Right if sideless => {}
                    _ => {
                        let max = pair.lines().saturating_sub(1);
                        let page = compare_page(
                            self.layout.reader_area.height,
                            self.layout.reader_area.width,
                            pair.cursor,
                            has_patch,
                        );
                        pair_cursor_key(key, &mut pair.cursor, has_patch, max, page);
                    }
                }
            }
            None => self.close_file_review(),
        }
        false
    }
}

/// Keys that move a list's highlight; only these may re-select after a selection was lost.
fn moves(key: KeyEvent) -> bool {
    use crossterm::event::KeyModifiers;
    match key.code {
        KeyCode::Char('j' | 'k' | 'g' | 'G')
        | KeyCode::Up
        | KeyCode::Down
        | KeyCode::Home
        | KeyCode::End
        | KeyCode::PageUp
        | KeyCode::PageDown => true,
        KeyCode::Char('d' | 'u') => key.modifiers.contains(KeyModifiers::CONTROL),
        _ => false,
    }
}
