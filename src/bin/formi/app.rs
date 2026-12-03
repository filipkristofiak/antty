use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use antty::cmdline::{self, CmdKind, CmdLine};
use antty::filter::{Action, ActionFilter, ActionKey, action_key};
use antty::model::{Model, Ts};
use antty::search;
use antty::sessions::Harness;
use antty::stats::{Stats, Subject, Tally};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::layout::Position;

use crate::discover::{Drill, Kind, Origin, Project, ProjectKey, SessionInfo, project_of};

const SESSIONS_SHOWN: usize = 5;
const PROJECTS_SHOWN: usize = 12;

fn live_cutoff() -> Ts {
    chrono::Utc::now() - chrono::Duration::hours(antty::tui::LIVE_HOURS)
}

#[derive(Clone)]
pub struct ProjectView {
    pub key: ProjectKey,
    pub kind: Kind,
    pub drill: Drill,
    pub sessions: Vec<SessionInfo>,
}

impl ProjectView {
    fn refresh(&mut self) {
        self.sessions
            .sort_by(|a, b| b.span.map(|(_, e)| e).cmp(&a.span.map(|(_, e)| e)).then_with(|| a.title.cmp(&b.title)));
        self.drill =
            self.sessions.iter().find(|s| matches!(s.drill, Drill::Local(_))).map_or(Drill::None, |s| s.drill.clone());
    }
}

pub fn project_views(projects: Vec<Project<Vec<SessionInfo>>>) -> Vec<ProjectView> {
    projects
        .into_iter()
        .map(|p| {
            let sessions = p.cwds.into_iter().flat_map(|(_, s)| s).collect();
            let mut project = ProjectView { key: p.key, kind: p.kind, drill: Drill::None, sessions };
            project.refresh();
            project
        })
        .collect()
}

/// One row of the `F` overlay: an action with how many indexed sessions and events used it,
/// or the scripts-only checkbox, which is always last.
pub enum ActionRow {
    Action { action: Action, sessions: usize, events: usize },
    ScriptsOnly,
}

pub struct ActionsOverlay {
    pub rows: Vec<ActionRow>,
    pub checked: HashSet<usize>,
    pub scripts: bool,
    pub cursor: usize,
}

/// Merged spans of `model`'s events that `filter` keeps.
fn matching_activity(model: &Model, filter: &ActionFilter) -> Vec<(Ts, Ts)> {
    merge(model.events.iter().filter(|e| filter.matches(e)).map(|e| (e.start.min(e.end), e.start.max(e.end))).collect())
}

fn last_active(p: &ProjectView) -> Option<Ts> {
    p.sessions.first().and_then(|s| s.span.map(|(_, e)| e))
}

fn display_path(p: &Path, home: &Path) -> String {
    if !home.as_os_str().is_empty()
        && let Ok(rest) = p.strip_prefix(home)
    {
        if rest.as_os_str().is_empty() { "~".into() } else { format!("~/{}", rest.display()) }
    } else {
        p.display().to_string()
    }
}

pub struct Node {
    pub key: ProjectKey,
    pub label: String,
    pub full_label: String,
    pub project: Option<usize>,
    pub children: Vec<usize>,
    pub spans: Vec<(Ts, Ts)>,
    pub sessions: usize,
}

pub struct Forest {
    pub nodes: Vec<Node>,
    pub roots: Vec<usize>,
}

fn merge(mut spans: Vec<(Ts, Ts)>) -> Vec<(Ts, Ts)> {
    spans.sort_unstable();
    let mut merged: Vec<(Ts, Ts)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

pub fn overlaps(spans: &[(Ts, Ts)], bs: Ts, be: Ts) -> bool {
    let i = spans.partition_point(|&(_, e)| e < bs);
    i < spans.len() && spans[i].0 < be
}

impl Forest {
    /// Every project at `node` or below it.
    fn projects_under(&self, node: usize, out: &mut Vec<usize>) {
        out.extend(self.nodes[node].project);
        for &child in &self.nodes[node].children {
            self.projects_under(child, out);
        }
    }

    fn aggregate(&mut self, node: usize, projects: &[ProjectView]) {
        let mut spans = Vec::new();
        let mut sessions = 0;
        if let Some(p) = self.nodes[node].project {
            sessions += projects[p].sessions.len();
            spans.extend(projects[p].sessions.iter().flat_map(|s| s.bars()).copied());
        }
        for i in 0..self.nodes[node].children.len() {
            let child = self.nodes[node].children[i];
            self.aggregate(child, projects);
            sessions += self.nodes[child].sessions;
            spans.extend_from_slice(&self.nodes[child].spans);
        }
        self.nodes[node].spans = merge(spans);
        self.nodes[node].sessions = sessions;
    }
}

pub fn recent_forest(projects: &[ProjectView], home: &Path) -> Forest {
    let nodes = projects
        .iter()
        .enumerate()
        .map(|(p, project)| {
            let label = display_path(&project.key.path, home);
            Node {
                key: project.key.clone(),
                full_label: label.clone(),
                label,
                project: Some(p),
                children: Vec::new(),
                spans: Vec::new(),
                sessions: 0,
            }
        })
        .collect();
    let mut roots: Vec<_> = (0..projects.len()).collect();
    roots.sort_by(|&a, &b| {
        last_active(&projects[b]).cmp(&last_active(&projects[a])).then_with(|| projects[a].key.cmp(&projects[b].key))
    });
    let mut forest = Forest { nodes, roots };
    for n in 0..forest.nodes.len() {
        forest.aggregate(n, projects);
    }
    forest
}

#[derive(Default)]
struct Trie {
    children: BTreeMap<OsString, usize>,
    project: Option<usize>,
}

pub fn tree_forest(projects: &[ProjectView], home: &Path) -> Forest {
    fn emit(
        trie: &[Trie],
        mut at: usize,
        mut key: ProjectKey,
        parent: Option<&Path>,
        home: &Path,
        forest: &mut Forest,
    ) -> usize {
        while trie[at].project.is_none() && trie[at].children.len() == 1 {
            let (name, &child) = trie[at].children.first_key_value().unwrap();
            key.path.push(name);
            at = child;
        }
        let node = forest.nodes.len();
        let full_label = display_path(&key.path, home);
        forest.nodes.push(Node {
            label: match parent {
                Some(parent) => key.path.strip_prefix(parent).unwrap().display().to_string(),
                None => full_label.clone(),
            },
            full_label,
            key: key.clone(),
            project: trie[at].project,
            children: Vec::new(),
            spans: Vec::new(),
            sessions: 0,
        });
        for (name, &child) in &trie[at].children {
            let child_key = ProjectKey { origin: key.origin, path: key.path.join(name) };
            let child = emit(trie, child, child_key, Some(&key.path), home, forest);
            forest.nodes[node].children.push(child);
        }
        node
    }
    let mut forest = Forest { nodes: Vec::new(), roots: Vec::new() };
    let mut origins = BTreeMap::<Origin, Vec<usize>>::new();
    for (p, project) in projects.iter().enumerate() {
        origins.entry(project.key.origin).or_default().push(p);
    }
    for (origin, indices) in origins {
        let mut trie = vec![Trie::default()];
        for p in indices {
            let mut at = 0;
            for component in projects[p].key.path.components() {
                if matches!(component, Component::RootDir | Component::Prefix(_) | Component::CurDir) {
                    continue;
                }
                let name = component.as_os_str();
                at = if let Some(&child) = trie[at].children.get(name) {
                    child
                } else {
                    let child = trie.len();
                    trie.push(Trie::default());
                    trie[at].children.insert(name.to_os_string(), child);
                    child
                };
            }
            trie[at].project = Some(p);
        }
        // Root itself can be a project (a session launched in /).
        if trie[0].project.is_some() {
            let key = ProjectKey { origin, path: PathBuf::from("/") };
            let root = emit(&trie, 0, key, None, home, &mut forest);
            forest.roots.push(root);
        } else {
            for (name, &child) in &trie[0].children {
                let key = ProjectKey { origin, path: Path::new("/").join(name) };
                let root = emit(&trie, child, key, None, home, &mut forest);
                forest.roots.push(root);
            }
        }
    }
    for i in 0..forest.roots.len() {
        forest.aggregate(forest.roots[i], projects);
    }
    forest
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Order {
    Recent,
    Tree,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Node { node: usize, depth: usize },
    Session { project: usize, session: usize, depth: usize },
    SessionFold { project: usize, depth: usize },
    ProjectFold,
}

enum Anchor {
    Node(ProjectKey),
    Session { project: ProjectKey, file: PathBuf },
    SessionFold(ProjectKey),
    ProjectFold,
    None,
}

/// What a wheel event acts on: the shared tree/Gantt rows, the Help overlay, or (over the
/// dashboard) the selection underneath, one row per report like arrow keys.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WheelPane {
    Rows,
    Help,
    Arrows,
}

/// Project and session counts plus stats for one side of the dashboard.
pub struct Summary {
    pub projects: usize,
    /// Sessions per harness, indexed like `Harness::ALL`.
    pub sessions: [usize; 3],
    pub stats: Stats,
}

pub struct Dashboard {
    pub label: String,
    /// `None` when the selection is everything.
    pub selection: Option<Summary>,
    pub all: Summary,
    /// `(project, calls)` in the stats range, most calls first, projects without calls left out.
    pub ranked: Vec<(usize, usize)>,
    /// The same ranking over the last seven days, ignoring the stats range.
    pub week: Vec<(usize, usize)>,
    /// Project of the selected row, marked in both rankings.
    pub current: Option<usize>,
}

pub struct App {
    /// The projects shown: `source` narrowed by `action_filter`.
    pub projects: Vec<ProjectView>,
    /// Every discovered project and session, as last reported by the indexer.
    source: Vec<ProjectView>,
    /// Only sessions with a matching event are listed, and their bars show only those events.
    pub action_filter: Option<ActionFilter>,
    /// The `F` overlay, while open.
    pub actions: Option<ActionsOverlay>,
    pub home: PathBuf,
    pub order: Order,
    pub forest: Forest,
    pub expanded: HashSet<ProjectKey>,
    pub fold: bool,
    pub unfolded: HashSet<ProjectKey>,
    pub projects_unfolded: bool,
    pub rows: Vec<Row>,
    pub live_since: Ts,
    pub selected: usize,
    pub scroll: usize,
    /// Forwarded to antty on drill-down so capture stays off there too.
    pub no_mouse: bool,
    /// Wheel scrolling may leave the selected row outside the shared tree/Gantt viewport.
    wheel_view: bool,
    pub view: antty::timeline::View,
    pub layout: crate::ui::Layout,
    pub flash: Option<String>,
    pub index_status: Option<String>,
    pub cmdline: Option<CmdLine>,
    pub search: Option<String>,
    pub help: Option<u16>,
    pub stats_panel: bool,
    /// The `I` dashboard is open.
    pub dashboard: bool,
    /// Stats count only the visible timeline range (`v` in the dashboard).
    pub stats_window: bool,
    /// Thin activity models by session file, used for stats; missing until a session is indexed.
    pub models: HashMap<PathBuf, Arc<Model>>,
    pub no_color: bool,
    pub launch: Option<antty::tui::Invocation>,
    pub suspend: bool,
    roots: [(Harness, PathBuf); 3],
    count: usize,
    pending: Option<char>,
    command_history: Vec<String>,
    search_history: Vec<String>,
}

impl App {
    pub fn new(projects: Vec<ProjectView>, home: PathBuf, roots: [(Harness, PathBuf); 3]) -> Self {
        let stats_panel = true;
        let mut app = Self {
            projects: Vec::new(),
            source: projects,
            action_filter: None,
            actions: None,
            home,
            roots,
            order: Order::Recent,
            forest: Forest { nodes: Vec::new(), roots: Vec::new() },
            expanded: Default::default(),
            fold: true,
            unfolded: HashSet::new(),
            projects_unfolded: false,
            rows: Vec::new(),
            live_since: live_cutoff(),
            selected: 0,
            scroll: 0,
            wheel_view: false,
            no_mouse: false,
            view: antty::timeline::View::new(true),
            layout: crate::ui::layout(ratatui::layout::Rect::default(), stats_panel),
            flash: None,
            index_status: Some("indexing".into()),
            cmdline: None,
            search: None,
            help: None,
            stats_panel,
            dashboard: false,
            stats_window: false,
            models: HashMap::new(),
            no_color: std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
            launch: None,
            suspend: false,
            count: 0,
            pending: None,
            command_history: Vec::new(),
            search_history: Vec::new(),
        };
        app.refresh_view();
        app.refresh_activity();
        app.rebuild_at(app.live_since);
        app
    }

    pub fn can_toggle_stats(&self) -> bool {
        self.cmdline.is_none()
            && self.help.is_none()
            && self.actions.is_none()
            && !self.dashboard
            && self.pending.is_none()
    }

    /// Rebuild `projects` from `source` under the action filter. Unindexed sessions have no
    /// events to match, so a filter hides them until they are indexed.
    fn refresh_view(&mut self) {
        let Some(filter) = &self.action_filter else {
            self.projects = self.source.clone();
            return;
        };
        self.projects = self
            .source
            .iter()
            .filter_map(|p| {
                let sessions: Vec<_> = p
                    .sessions
                    .iter()
                    .filter_map(|s| {
                        let activity = matching_activity(self.models.get(&s.file)?, filter);
                        (!activity.is_empty()).then(|| SessionInfo { activity: Some(activity), ..s.clone() })
                    })
                    .collect();
                (!sessions.is_empty()).then(|| ProjectView { sessions, ..p.clone() })
            })
            .collect();
    }

    fn open_actions(&mut self) {
        let mut used = [(0, 0); Action::ALL.len()];
        for s in self.source.iter().flat_map(|p| &p.sessions) {
            let Some(model) = self.models.get(&s.file) else { continue };
            let mut events = [0; Action::ALL.len()];
            for e in &model.events {
                if let ActionKey::Fixed(action) = action_key(e) {
                    events[action as usize] += 1;
                }
            }
            for (total, n) in used.iter_mut().zip(events) {
                *total = (total.0 + usize::from(n > 0), total.1 + n);
            }
        }
        let filter = self.action_filter.as_ref();
        let rows: Vec<_> = Action::ALL
            .into_iter()
            .filter(|&action| used[action as usize].1 > 0 || filter.is_some_and(|f| f.actions.contains(&action)))
            .map(|action| {
                let (sessions, events) = used[action as usize];
                ActionRow::Action { action, sessions, events }
            })
            .chain(std::iter::once(ActionRow::ScriptsOnly))
            .collect();
        let checked = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| match row {
                ActionRow::Action { action, .. } => filter.is_none_or(|f| f.actions.contains(action)),
                ActionRow::ScriptsOnly => false,
            })
            .map(|(i, _)| i)
            .collect();
        let scripts = filter.is_some_and(|f| f.scripts_only);
        self.actions = Some(ActionsOverlay { rows, checked, scripts, cursor: 0 });
    }

    fn apply_actions(&mut self) {
        let Some(overlay) = self.actions.take() else { return };
        let all = overlay.checked.len() == overlay.rows.len() - 1;
        self.action_filter = (overlay.scripts || !all).then(|| ActionFilter {
            actions: overlay
                .checked
                .iter()
                .filter_map(|&i| match overlay.rows[i] {
                    ActionRow::Action { action, .. } => Some(action),
                    ActionRow::ScriptsOnly => None,
                })
                .collect(),
            scripts_only: overlay.scripts,
            ..ActionFilter::default()
        });
        let anchor = self.anchor();
        self.refresh_view();
        self.refresh_activity();
        self.rebuild_from(anchor, live_cutoff());
    }

    fn handle_key_actions(&mut self, key: KeyEvent) {
        let half = (self.layout.help.height.saturating_sub(2) / 2).max(1) as usize;
        let Some(overlay) = &mut self.actions else { return };
        // Scripts-only is always the last row and has its own checkbox.
        let last = overlay.rows.len() - 1;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.actions = None,
            KeyCode::Char('?') => self.help = Some(0),
            KeyCode::Enter => self.apply_actions(),
            KeyCode::Char('a') => overlay.checked = (0..last).collect(),
            KeyCode::Char('n') => overlay.checked.clear(),
            KeyCode::Char(' ') if overlay.cursor == last => overlay.scripts = !overlay.scripts,
            KeyCode::Char(' ') => {
                if !overlay.checked.remove(&overlay.cursor) {
                    overlay.checked.insert(overlay.cursor);
                }
            }
            KeyCode::Char('d') if ctrl => overlay.cursor = (overlay.cursor + half).min(last),
            KeyCode::Char('u') if ctrl => overlay.cursor = overlay.cursor.saturating_sub(half),
            KeyCode::Char('j') | KeyCode::Down => overlay.cursor = (overlay.cursor + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => overlay.cursor = overlay.cursor.saturating_sub(1),
            KeyCode::Char('g') => overlay.cursor = 0,
            KeyCode::Char('G') => overlay.cursor = last,
            _ => {}
        }
    }

    /// The selected row's label and `(project, session)` pairs; `None` on fold rows, which
    /// stand for everything.
    fn selected_sessions(&self) -> Option<(String, Vec<(usize, usize)>)> {
        match self.rows.get(self.selected).copied()? {
            Row::Session { project, session, .. } => {
                Some((self.projects[project].sessions[session].title.clone(), vec![(project, session)]))
            }
            Row::Node { node, .. } => {
                let mut projects = Vec::new();
                self.forest.projects_under(node, &mut projects);
                let sessions =
                    projects.into_iter().flat_map(|p| (0..self.projects[p].sessions.len()).map(move |s| (p, s)));
                Some((self.forest.nodes[node].full_label.clone(), sessions.collect()))
            }
            Row::SessionFold { .. } | Row::ProjectFold => None,
        }
    }

    fn all_sessions(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.projects.iter().enumerate().flat_map(|(p, v)| (0..v.sessions.len()).map(move |s| (p, s)))
    }

    /// The visible timeline range when `v` limits stats to it.
    pub fn stats_range(&self) -> Option<(Ts, Ts)> {
        self.stats_window.then(|| {
            let last = i64::from(self.layout.gantt_width.max(1) - 1);
            (self.view.column(0).range().0, self.view.column(last).range().1)
        })
    }

    /// The stats panel's label, the selection's stats (`None` when it is everything), and the
    /// stats over every indexed session.
    pub fn stats(&self) -> (String, Option<Stats>, Stats) {
        let window = self.stats_range();
        let all = self.tally(self.all_sessions(), window);
        match self.selected_sessions() {
            Some((label, sessions)) => (label, Some(self.tally(sessions, window)), all),
            None => ("all".into(), None, all),
        }
    }

    pub fn dashboard(&self) -> Dashboard {
        let window = self.stats_range();
        let summary = |sessions: &[(usize, usize)]| {
            // With a range, count only sessions whose bars reach into it.
            let in_range = |&&(p, s): &&(usize, usize)| {
                window.is_none_or(|(ws, we)| overlaps(self.projects[p].sessions[s].bars(), ws, we))
            };
            let mut harnesses = [0; 3];
            let mut projects = Vec::new();
            for &(p, s) in sessions.iter().filter(in_range) {
                harnesses[self.projects[p].sessions[s].harness as usize] += 1;
                projects.push(p);
            }
            projects.dedup();
            Summary {
                projects: projects.len(),
                sessions: harnesses,
                stats: self.tally(sessions.iter().copied(), window),
            }
        };
        let (label, selection) = match self.selected_sessions() {
            Some((label, sessions)) => (label, Some(summary(&sessions))),
            None => ("all".into(), None),
        };
        let all: Vec<_> = self.all_sessions().collect();
        let now = chrono::Utc::now();
        let current = match self.rows.get(self.selected) {
            Some(&Row::Session { project, .. }) => Some(project),
            Some(&Row::Node { node, .. }) => self.forest.nodes[node].project,
            _ => None,
        };
        Dashboard {
            label,
            selection,
            all: summary(&all),
            ranked: self.ranking(window),
            week: self.ranking(Some((now - chrono::Duration::days(7), now + chrono::Duration::minutes(1)))),
            current,
        }
    }

    fn ranking(&self, window: Option<(Ts, Ts)>) -> Vec<(usize, usize)> {
        let mut ranked: Vec<_> = (0..self.projects.len())
            .map(|p| (p, self.tally((0..self.projects[p].sessions.len()).map(|s| (p, s)), window).calls))
            .filter(|&(_, calls)| calls > 0)
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| self.projects[a.0].key.cmp(&self.projects[b.0].key)));
        ranked
    }

    fn tally(&self, sessions: impl IntoIterator<Item = (usize, usize)>, window: Option<(Ts, Ts)>) -> Stats {
        let mut tally = Tally::default();
        for (project, session) in sessions {
            let project = &self.projects[project];
            let info = &project.sessions[session];
            if let Some(model) = self.models.get(&info.file) {
                let all = antty::projection::ActivityProjection::unrestricted(model);
                tally.add(model, &all, &Subject::All, window, Some(&project.key.path));
            }
            if let Some(bytes) = info.disk
                && window.is_none_or(|(ws, we)| overlaps(info.bars(), ws, we))
            {
                tally.add_disk(bytes);
            }
        }
        tally.finish()
    }

    fn refresh_activity(&mut self) {
        let spans = merge(self.projects.iter().flat_map(|p| &p.sessions).flat_map(|s| s.bars()).copied().collect());
        self.view.set_activity(spans.into_iter().map(|(s, e)| (s.timestamp(), e.timestamp())).collect());
    }

    pub fn apply(&mut self, updates: Vec<(SessionInfo, bool)>) {
        let anchor = self.anchor();
        let mut touched = HashSet::new();
        for (info, fresh_title) in updates {
            if let Some((project, session)) = self
                .source
                .iter_mut()
                .enumerate()
                .find_map(|(p, project)| project.sessions.iter_mut().find(|s| s.file == info.file).map(|s| (p, s)))
            {
                session.span = info.span;
                session.activity = info.activity;
                session.disk = info.disk;
                if fresh_title {
                    session.title = info.title;
                }
                touched.insert(project);
                continue;
            }
            let p =
                self.source.iter().position(|p| p.sessions.iter().any(|s| s.cwd == info.cwd)).unwrap_or_else(|| {
                    let (key, kind) = project_of(&info.cwd);
                    self.source.iter().position(|p| p.key == key).unwrap_or_else(|| {
                        let p = self.source.len();
                        self.source.push(ProjectView { key, kind, drill: Drill::None, sessions: Vec::new() });
                        p
                    })
                });
            self.source[p].sessions.push(info);
            touched.insert(p);
        }
        for p in touched {
            self.source[p].refresh();
        }
        self.refresh_view();
        self.refresh_activity();
        self.rebuild_from(anchor, live_cutoff());
    }

    pub fn sessions_shown(&self, project: usize, live_since: Ts) -> usize {
        let project = &self.projects[project];
        let sessions = &project.sessions;
        if !self.fold || self.unfolded.contains(&project.key) {
            return sessions.len();
        }
        let live = sessions.iter().take_while(|s| s.span.is_some_and(|(_, end)| end >= live_since)).count();
        SESSIONS_SHOWN.max(live).min(sessions.len())
    }

    pub fn roots_shown(&self, live_since: Ts) -> usize {
        let roots = &self.forest.roots;
        if !self.fold || self.order == Order::Tree || self.projects_unfolded {
            return roots.len();
        }
        let live = roots
            .iter()
            .take_while(|&&root| self.forest.nodes[root].spans.last().is_some_and(|&(_, end)| end >= live_since))
            .count();
        PROJECTS_SHOWN.max(live).min(roots.len())
    }

    fn rebuild(&mut self) {
        self.rebuild_at(live_cutoff());
    }

    fn rebuild_at(&mut self, live_since: Ts) {
        self.rebuild_from(self.anchor(), live_since);
    }

    fn anchor(&self) -> Anchor {
        match self.rows.get(self.selected).copied() {
            Some(Row::Node { node, .. }) => Anchor::Node(self.forest.nodes[node].key.clone()),
            Some(Row::Session { project, session, .. }) => {
                let p = &self.projects[project];
                Anchor::Session { project: p.key.clone(), file: p.sessions[session].file.clone() }
            }
            Some(Row::SessionFold { project, .. }) => Anchor::SessionFold(self.projects[project].key.clone()),
            Some(Row::ProjectFold) => Anchor::ProjectFold,
            None => Anchor::None,
        }
    }

    fn rebuild_from(&mut self, anchor: Anchor, live_since: Ts) {
        self.forest = match self.order {
            Order::Recent => recent_forest(&self.projects, &self.home),
            Order::Tree => tree_forest(&self.projects, &self.home),
        };
        self.live_since = live_since;
        let rows = self.rows_for(false);
        let exact = rows.iter().position(|row| match (&anchor, *row) {
            (Anchor::Node(key), Row::Node { node, .. }) => *key == self.forest.nodes[node].key,
            (Anchor::Session { project: key, file }, Row::Session { project, session, .. }) => {
                let p = &self.projects[project];
                *key == p.key && *file == p.sessions[session].file
            }
            (Anchor::ProjectFold, Row::ProjectFold) => true,
            _ => false,
        });
        let key = match &anchor {
            Anchor::Node(key) | Anchor::Session { project: key, .. } | Anchor::SessionFold(key) => Some(key),
            Anchor::ProjectFold | Anchor::None => None,
        };
        let session_fold = || {
            if let Anchor::Session { project: key, .. } | Anchor::SessionFold(key) = &anchor {
                rows.iter()
                    .position(|r| matches!(*r, Row::SessionFold { project, .. } if self.projects[project].key == *key))
            } else {
                None
            }
        };
        let project_node = || {
            rows.iter().position(|row| match row {
                Row::Node { node, .. } => key == Some(&self.forest.nodes[*node].key),
                _ => false,
            })
        };
        self.selected = exact
            .or_else(session_fold)
            .or_else(project_node)
            .or_else(|| {
                (matches!(anchor, Anchor::Node(_)) && rows.last() == Some(&Row::ProjectFold)).then(|| rows.len() - 1)
            })
            .unwrap_or(self.selected.min(rows.len().saturating_sub(1)));
        self.rows = rows;
        self.clamp_scroll();
    }

    fn rows_for(&self, full: bool) -> Vec<Row> {
        fn walk(app: &App, node: usize, depth: usize, full: bool, live_since: Ts, rows: &mut Vec<Row>) {
            rows.push(Row::Node { node, depth });
            let n = &app.forest.nodes[node];
            if full || app.expanded.contains(&n.key) {
                if let Some(project) = n.project {
                    let total = app.projects[project].sessions.len();
                    let shown = if full { total } else { app.sessions_shown(project, live_since) };
                    rows.extend((0..shown).map(|session| Row::Session { project, session, depth: depth + 1 }));
                    if shown < total {
                        rows.push(Row::SessionFold { project, depth: depth + 1 });
                    }
                }
                for &child in &n.children {
                    walk(app, child, depth + 1, full, live_since, rows);
                }
            }
        }
        let mut rows = Vec::new();
        let live_since = self.live_since;
        let total = self.forest.roots.len();
        let shown = if full { total } else { self.roots_shown(live_since) };
        for &root in &self.forest.roots[..shown] {
            walk(self, root, 0, full, live_since, &mut rows);
        }
        if shown < total {
            rows.push(Row::ProjectFold);
        }
        rows
    }

    pub fn search_label(&self, row: Row) -> Option<&str> {
        match row {
            Row::Node { node, .. } => Some(&self.forest.nodes[node].full_label),
            Row::Session { project, session, .. } => Some(&self.projects[project].sessions[session].title),
            Row::SessionFold { .. } | Row::ProjectFold => None,
        }
    }

    fn path_to(&self, target: usize) -> Vec<usize> {
        fn visit(forest: &Forest, node: usize, target: usize, path: &mut Vec<usize>) -> bool {
            path.push(node);
            if node == target || forest.nodes[node].children.iter().any(|&child| visit(forest, child, target, path)) {
                return true;
            }
            path.pop();
            false
        }
        let mut path = Vec::new();
        for &root in &self.forest.roots {
            if visit(&self.forest, root, target, &mut path) {
                break;
            }
        }
        path
    }

    fn reveal(&mut self, row: Row) {
        let target = match row {
            Row::Node { node, .. } => node,
            Row::Session { project, .. } => self.forest.nodes.iter().position(|n| n.project == Some(project)).unwrap(),
            Row::SessionFold { .. } | Row::ProjectFold => return,
        };
        let path = self.path_to(target);
        let live_since = live_cutoff();
        let shown = self.roots_shown(live_since);
        if self.forest.roots[shown..].contains(&path[0]) {
            self.projects_unfolded = true;
        }
        for &node in &path[..path.len() - 1] {
            self.expanded.insert(self.forest.nodes[node].key.clone());
        }
        if let Row::Session { project, session, .. } = row {
            self.expanded.insert(self.forest.nodes[target].key.clone());
            if session >= self.sessions_shown(project, live_since) {
                self.unfolded.insert(self.projects[project].key.clone());
            }
        }
        self.rebuild_at(live_since);
        if let Some(i) = self.rows.iter().position(|&r| same_row(r, row)) {
            self.wheel_view = false;
            self.selected = i;
        }
        self.clamp_scroll();
    }

    fn search_step(&mut self, query: &str, forward: bool, n: usize) -> bool {
        let full = self.rows_for(true);
        let matches: Vec<_> = full
            .iter()
            .enumerate()
            .filter_map(|(i, &r)| self.search_label(r).filter(|label| search::is_match(label, query)).map(|_| i))
            .collect();
        let cur = self.rows.get(self.selected).and_then(|&row| full.iter().position(|&r| same_row(r, row)));
        let Some((idx, wrapped)) = search::step(&matches, cur, forward, n) else {
            self.flash = Some(format!("Pattern not found: {query}"));
            return false;
        };
        if wrapped {
            self.flash = Some(
                if forward { "search hit BOTTOM, continuing at TOP" } else { "search hit TOP, continuing at BOTTOM" }
                    .into(),
            );
        }
        self.reveal(full[idx]);
        true
    }

    pub fn fit(&mut self) {
        let spans = merge(self.forest.roots.iter().flat_map(|&n| self.forest.nodes[n].spans.iter().copied()).collect());
        let now = chrono::Utc::now();
        let (min, mut max) =
            spans.first().zip(spans.last()).map(|(a, b)| (a.0, b.1)).unwrap_or((now - chrono::Duration::hours(1), now));
        if now - max <= chrono::Duration::seconds(60) {
            max = now;
        }
        self.view.fit(min, max, self.layout.gantt_width.max(1) as usize);
    }

    pub fn clamp_scroll(&mut self) {
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        let height = self.layout.body_height.max(1) as usize;
        if !self.wheel_view {
            if self.selected < self.scroll {
                self.scroll = self.selected;
            }
            if self.selected >= self.scroll + height {
                self.scroll = self.selected + 1 - height;
            }
        }
        self.scroll = self.scroll.min(self.rows.len().saturating_sub(height));
        self.wheel_view &= !(self.scroll..self.scroll + height).contains(&self.selected);
    }

    pub fn wheel_action(&self, event: MouseEvent) -> Option<(WheelPane, i64)> {
        let delta: i64 = match event.kind {
            MouseEventKind::ScrollUp => -3,
            MouseEventKind::ScrollDown => 3,
            _ => return None,
        };
        let point = Position::new(event.column, event.row);
        let layout = &self.layout;
        let pane = if self.help.is_some() {
            layout.help.contains(point).then_some(WheelPane::Help)?
        } else if self.dashboard || self.actions.is_some() {
            // One arrow per report, as terminals without capture send for each notch.
            return Some((WheelPane::Arrows, delta.signum()));
        } else if layout.body_height > 0 && (layout.tree.contains(point) || layout.gantt.contains(point)) {
            WheelPane::Rows
        } else {
            return None;
        };
        Some((pane, delta))
    }

    pub fn apply_wheel(&mut self, action: Option<(WheelPane, i64)>) -> bool {
        let Some((pane, delta)) = action else { return false };
        match pane {
            WheelPane::Rows => {
                let before = self.scroll;
                let max = self.rows.len().saturating_sub(self.layout.body_height.into());
                self.scroll = before.saturating_add_signed(delta as isize).min(max);
                if before != self.scroll {
                    self.wheel_view = true;
                    self.clamp_scroll();
                }
                before != self.scroll
            }
            WheelPane::Help => {
                let max = antty::tui::help_max_scroll(crate::ui::HELP, self.layout.help);
                let Some(scroll) = &mut self.help else { return false };
                let next = (i64::from((*scroll).min(max)) + delta).clamp(0, i64::from(max)) as u16;
                next != std::mem::replace(scroll, next)
            }
            WheelPane::Arrows => {
                let code = if delta < 0 { KeyCode::Up } else { KeyCode::Down };
                for _ in 0..delta.unsigned_abs() {
                    self.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
                }
                true
            }
        }
    }

    fn unfold_sessions(&mut self, project: usize) {
        let first_hidden = self.sessions_shown(project, self.live_since);
        self.unfolded.insert(self.projects[project].key.clone());
        self.rebuild();
        if let Some(i) = self.rows.iter().position(
            |r| matches!(*r, Row::Session { project: p, session, .. } if p == project && session == first_hidden),
        ) {
            self.selected = i;
        }
    }

    fn unfold_projects(&mut self) {
        let first_hidden = self.roots_shown(self.live_since);
        self.projects_unfolded = true;
        self.rebuild();
        if let Some(&root) = self.forest.roots.get(first_hidden)
            && let Some(i) = self.rows.iter().position(|r| *r == (Row::Node { node: root, depth: 0 }))
        {
            self.selected = i;
        }
    }

    fn fold(&mut self, open: Option<bool>) {
        let key = match self.rows.get(self.selected).copied() {
            Some(Row::Node { node, .. }) => self.forest.nodes[node].key.clone(),
            Some(Row::Session { project, .. }) => {
                // Space/za on a session closes its project rather than opening it.
                if open.is_none() {
                    let key = &self.projects[project].key;
                    self.expanded.remove(key);
                    self.unfolded.remove(key);
                    self.rebuild();
                    return;
                }
                return;
            }
            Some(Row::SessionFold { project, .. }) => {
                if open != Some(false) {
                    self.unfold_sessions(project);
                }
                return;
            }
            Some(Row::ProjectFold) => {
                if open != Some(false) {
                    self.unfold_projects();
                }
                return;
            }
            None => return,
        };
        if open.unwrap_or(!self.expanded.contains(&key)) {
            self.expanded.insert(key);
        } else {
            self.expanded.remove(&key);
            self.unfolded.remove(&key);
        }
        self.rebuild();
    }

    fn drill_down(&mut self) {
        let (drill, cwd) = match self.rows.get(self.selected).copied() {
            Some(Row::Session { project, session, .. }) => {
                let session = &self.projects[project].sessions[session];
                (&session.drill, &session.cwd)
            }
            Some(Row::Node { node, .. }) => {
                let Some(p) = self.forest.nodes[node].project else {
                    self.fold(None);
                    return;
                };
                let project = &self.projects[p];
                (&project.drill, project.sessions.first().map_or(&project.key.path, |s| &s.cwd))
            }
            Some(Row::SessionFold { project, .. }) => {
                self.unfold_sessions(project);
                return;
            }
            Some(Row::ProjectFold) => {
                self.unfold_projects();
                return;
            }
            None => return,
        };
        let Drill::Local(target) = drill else {
            self.flash = Some(format!("cwd no longer exists: {}", cwd.display()));
            return;
        };
        self.launch = Some(antty_invocation(target, &self.roots, self.no_mouse));
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> bool {
        self.flash = None;
        let plain = key.modifiers.difference(KeyModifiers::SHIFT).is_empty();
        if self.cmdline.is_some() {
            return self.handle_key_command(key);
        }
        if let Some(scroll) = &mut self.help {
            if antty::tui::help_key(key, scroll, self.layout.help, crate::ui::HELP) {
                self.help = None;
                if key.code == KeyCode::Esc {
                    self.search = None;
                }
            }
            return false;
        }
        if key.code == KeyCode::Char('z') && key.modifiers == KeyModifiers::CONTROL {
            self.count = 0;
            self.pending = None;
            self.suspend = true;
            return false;
        }
        if self.actions.is_some() {
            self.handle_key_actions(key);
            return false;
        }
        if self.dashboard {
            if plain {
                self.handle_key_dashboard(key);
            }
            return false;
        }
        if plain && key.code == KeyCode::Esc {
            self.search = None;
            self.count = 0;
            self.pending = None;
            return false;
        }
        let width = self.layout.gantt_width.max(1) as usize;
        if let Some(prefix) = self.pending.take() {
            let count = std::mem::take(&mut self.count);
            // Every prefix command selects or folds rows; bring the result into view.
            self.wheel_view = false;
            if plain {
                match (prefix, key.code) {
                    ('Z', KeyCode::Char('Z' | 'Q')) => return true,
                    ('g', KeyCode::Char('g')) => self.selected = count.saturating_sub(1),
                    ('z', KeyCode::Char('a')) => self.fold(None),
                    ('z', KeyCode::Char('o')) => self.fold(Some(true)),
                    ('z', KeyCode::Char('c')) => self.fold(Some(false)),
                    ('z', KeyCode::Char('R')) => {
                        self.expanded.extend(self.forest.nodes.iter().map(|n| n.key.clone()));
                        self.rebuild();
                    }
                    ('z', KeyCode::Char('M')) => {
                        self.expanded.clear();
                        self.unfolded.clear();
                        self.rebuild();
                    }
                    _ => {}
                }
            }
            self.clamp_scroll();
            return false;
        }
        if !plain {
            let count = std::mem::take(&mut self.count);
            if matches!(key.code, KeyCode::Char('d' | 'u')) {
                self.wheel_view = false;
            }
            if key.modifiers == KeyModifiers::CONTROL {
                let half = if count > 0 { count } else { (self.layout.body_height as usize / 2).max(1) };
                match key.code {
                    KeyCode::Char('c') => self.flash = Some("Type :q and press <Enter> to exit".into()),
                    KeyCode::Char('d') => self.selected = self.selected.saturating_add(half),
                    KeyCode::Char('u') => self.selected = self.selected.saturating_sub(half),
                    _ => {}
                }
            }
            self.clamp_scroll();
            return false;
        }
        match key.code {
            KeyCode::Char(c @ '1'..='9') | KeyCode::Char(c @ '0') if c != '0' || self.count > 0 => {
                self.count = (self.count * 10 + c.to_digit(10).unwrap() as usize).min(9999);
                return false;
            }
            KeyCode::Char(c @ ('g' | 'z' | 'Z')) => {
                self.pending = Some(c);
                return false;
            }
            _ => {}
        }
        let count = std::mem::take(&mut self.count);
        let n = count.max(1);
        if matches!(key.code, KeyCode::Char('j' | 'k' | 'G' | ' ') | KeyCode::Down | KeyCode::Up | KeyCode::Enter) {
            self.wheel_view = false;
        }
        match key.code {
            KeyCode::Char(':') => self.cmdline = Some(CmdLine::new(CmdKind::Command)),
            KeyCode::Char('/') => self.cmdline = Some(CmdLine::new(CmdKind::Search)),
            KeyCode::Char('i') => self.stats_panel = !self.stats_panel,
            KeyCode::Char('I') => self.dashboard = true,
            KeyCode::Char('F') => self.open_actions(),
            KeyCode::Char('n' | 'N') => {
                if let Some(query) = self.search.take() {
                    self.search_step(&query, key.code == KeyCode::Char('n'), n);
                    self.search = Some(query);
                }
            }
            KeyCode::Char('?') => self.help = Some(0),
            KeyCode::Char('j') | KeyCode::Down => self.selected = self.selected.saturating_add(n),
            KeyCode::Char('k') | KeyCode::Up => self.selected = self.selected.saturating_sub(n),
            KeyCode::Char('G') => self.selected = if count > 0 { count - 1 } else { self.rows.len().saturating_sub(1) },
            KeyCode::Char('h') | KeyCode::Left => self.view.move_cursor_cols(-(n as i64), width),
            KeyCode::Char('l') | KeyCode::Right => self.view.move_cursor_cols(n as i64, width),
            KeyCode::Char('H') => self.view.move_cursor_cols(-(n as i64) * (width as i64 / 2), width),
            KeyCode::Char('L') => self.view.move_cursor_cols(n as i64 * (width as i64 / 2), width),
            KeyCode::Char('+' | '=') => {
                for _ in 0..n.min(antty::timeline::ZOOM_LEVELS.len()) {
                    self.view.zoom_in();
                }
            }
            KeyCode::Char('-') => {
                for _ in 0..n.min(antty::timeline::ZOOM_LEVELS.len()) {
                    self.view.zoom_out();
                }
            }
            KeyCode::Char('t') => self.view.anchor_right(chrono::Utc::now(), width),
            KeyCode::Char('f') => self.fit(),
            KeyCode::Char('c') => self.view.toggle_collapse_gaps(),
            KeyCode::Char('o') => {
                self.order = if self.order == Order::Recent { Order::Tree } else { Order::Recent };
                self.rebuild();
            }
            KeyCode::Char('p') => {
                self.fold = !self.fold;
                if self.fold {
                    self.unfolded.clear();
                    self.projects_unfolded = false;
                }
                self.rebuild();
            }
            KeyCode::Char(' ') => self.fold(None),
            KeyCode::Enter => self.drill_down(),
            _ => {}
        }
        self.clamp_scroll();
        false
    }

    fn handle_key_dashboard(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('q' | 'I') | KeyCode::Esc => self.dashboard = false,
            KeyCode::Char('?') => self.help = Some(0),
            KeyCode::Char('v') => self.stats_window = !self.stats_window,
            KeyCode::Char('j') | KeyCode::Down => {
                self.wheel_view = false;
                self.selected = self.selected.saturating_add(1);
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.wheel_view = false;
                self.selected = self.selected.saturating_sub(1);
            }
            KeyCode::Enter => {
                self.wheel_view = false;
                self.drill_down();
            }
            _ => {}
        }
        self.clamp_scroll();
    }

    fn handle_key_command(&mut self, key: KeyEvent) -> bool {
        let line = self.cmdline.as_mut().unwrap();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => self.cmdline = None,
            KeyCode::Char('c') if ctrl => self.cmdline = None,
            KeyCode::Backspace => {
                if !line.backspace() {
                    self.cmdline = None;
                }
            }
            KeyCode::Char('u') if ctrl => line.clear(),
            KeyCode::Char('w') if ctrl => line.delete_word(),
            KeyCode::Up | KeyCode::Down => {
                let history = match line.kind {
                    CmdKind::Command => &self.command_history,
                    CmdKind::Search => &self.search_history,
                };
                if key.code == KeyCode::Up { line.older(history) } else { line.newer(history) }
            }
            KeyCode::Enter => {
                let line = self.cmdline.take().unwrap();
                match line.kind {
                    CmdKind::Command => {
                        let cmd = line.text.trim();
                        if !cmd.is_empty() {
                            cmdline::record(&mut self.command_history, &line.text);
                        }
                        match cmd {
                            "q" | "q!" | "qa" | "qa!" | "quit" => return true,
                            "" => {}
                            other => self.flash = Some(format!("not an editor command: {other}")),
                        }
                    }
                    CmdKind::Search => {
                        let query = if line.text.is_empty() {
                            self.search_history.last().cloned()
                        } else {
                            cmdline::record(&mut self.search_history, &line.text);
                            Some(line.text)
                        };
                        if let Some(query) = query
                            && self.search_step(&query, true, 1)
                        {
                            self.search = Some(query);
                        }
                    }
                }
            }
            KeyCode::Char(c) if !ctrl && !c.is_control() => line.push(c),
            _ => {}
        }
        false
    }
}

fn same_row(a: Row, b: Row) -> bool {
    match (a, b) {
        (Row::Node { node: a, .. }, Row::Node { node: b, .. }) => a == b,
        (Row::Session { project: a, session: s, .. }, Row::Session { project: b, session: t, .. }) => a == b && s == t,
        _ => false,
    }
}

fn antty_invocation(target: &Path, roots: &[(Harness, PathBuf); 3], no_mouse: bool) -> antty::tui::Invocation {
    let program = std::env::current_exe()
        .ok()
        .map(|p| p.with_file_name(format!("antty{}", std::env::consts::EXE_SUFFIX)))
        .filter(|p| p.exists())
        .map(PathBuf::into_os_string)
        .unwrap_or_else(|| "antty".into());
    let mut args = Vec::with_capacity(3 + 2 * roots.len());
    args.extend(["--project".into(), target.as_os_str().to_owned()]);
    for (harness, dir) in roots {
        let flag = match harness {
            Harness::Omp => "--omp-dir",
            Harness::Claude => "--claude-dir",
            Harness::Codex => "--codex-dir",
        };
        args.extend([flag.into(), dir.as_os_str().to_owned()]);
    }
    if no_mouse {
        args.push("--no-mouse".into());
    }
    antty::tui::Invocation { program, args, suspend: true, stdin: None }
}

#[cfg(test)]
mod tests {
    #[test]
    fn folding_restores_project_and_modified_keys_do_not_launch() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let cwd = std::env::temp_dir();
        let session = crate::discover::SessionInfo {
            harness: Harness::Omp,
            cwd: cwd.clone(),
            file: cwd.join("folding.jsonl"),
            drill: Drill::Local(cwd.clone()),
            title: "session".into(),
            span: Some((Ts::UNIX_EPOCH, Ts::UNIX_EPOCH)),
            activity: None,
            disk: None,
        };
        let mut app = super::App::new(
            vec![super::ProjectView {
                key: ProjectKey { origin: Origin::Local, path: cwd.clone() },
                kind: crate::discover::Kind::NoGit,
                drill: Drill::Local(cwd.clone()),
                sessions: vec![session],
            }],
            PathBuf::new(),
            roots(),
        );
        let key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
        app.handle_key(key(' '));
        app.handle_key(key('j'));
        assert!(matches!(app.rows[app.selected], super::Row::Session { .. }));
        app.handle_key(key(' '));
        assert!(matches!(app.rows[app.selected], super::Row::Node { .. }));
        assert!(!app.expanded.contains(&ProjectKey { origin: Origin::Local, path: cwd.clone() }));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert!(app.launch.is_none());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let expected = [
            OsString::from("--project"),
            cwd.into_os_string(),
            OsString::from("--omp-dir"),
            OsString::from("/q/omp"),
            OsString::from("--claude-dir"),
            OsString::from("/q/claude"),
            OsString::from("--codex-dir"),
            OsString::from("/q/codex"),
        ];
        assert_eq!(app.launch.take().unwrap().args, expected);
        app.no_mouse = true;
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.launch.take().unwrap().args[expected.len()..], [OsString::from("--no-mouse")]);
        app.handle_key(key('9'));
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        assert_eq!(app.selected, 0);
        app.handle_key(key(':'));
        app.handle_key(key('q'));
        assert!(app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)));
    }

    use super::*;
    use crossterm::event::{KeyCode, KeyEvent};

    fn roots() -> [(Harness, PathBuf); 3] {
        [(Harness::Omp, "/q/omp".into()), (Harness::Claude, "/q/claude".into()), (Harness::Codex, "/q/codex".into())]
    }

    fn project(index: usize, minutes_ago: impl IntoIterator<Item = i64>) -> ProjectView {
        let path = PathBuf::from(format!("/q/p{index}"));
        let now = chrono::Utc::now();
        let sessions = minutes_ago
            .into_iter()
            .enumerate()
            .map(|(i, offset)| {
                let end = now - chrono::Duration::minutes(offset);
                SessionInfo {
                    harness: Harness::Omp,
                    cwd: path.clone(),
                    file: path.join(format!("s{i}.jsonl")),
                    drill: Drill::Local(path.clone()),
                    title: format!("session {i}"),
                    span: Some((end - chrono::Duration::minutes(1), end)),
                    activity: None,
                    disk: None,
                }
            })
            .collect();
        ProjectView {
            key: ProjectKey { origin: Origin::Local, path: path.clone() },
            kind: Kind::NoGit,
            drill: Drill::Local(path),
            sessions,
        }
    }

    /// Give each `(project, session, call id, at)` a thin model with one `tool` call that
    /// reads `src/main.rs`.
    fn seed_events(app: &mut App, tool: &str, reads: &[(usize, usize, &str, Ts)]) {
        use antty::model::{EventDetail, FileEvent, ParticipantKind, Scope, TouchKind, TouchSource};
        for &(p, s, id, at) in reads {
            let session = &app.projects[p].sessions[s];
            let mut model = Model::new(vec![session.cwd.clone()]);
            let who = model.get_or_create_participant(&session.file, ParticipantKind::Main, "main".into(), None, None);
            model.record_tool_call(who, id, tool, at, antty::context::TimeEvidence::Recorded, None);
            model.events.push(FileEvent {
                who,
                rel: "src/main.rs".into(),
                scope: Scope::Project(0),
                kind: TouchKind::Read,
                source: TouchSource::Tool(tool.into()),
                start: at,
                end: at,
                tool_call_id: Some(id.into()),
                detail: EventDetail::None,
                context: Default::default(),
                time_evidence: antty::context::TimeEvidence::Recorded,
                content: None,
                observation: None,
                rename: None,
                unavailable_author: None,
            });
            app.models.insert(session.file.clone(), Arc::new(model));
        }
    }

    #[test]
    fn stats_sum_a_projects_sessions_and_count_its_files_once() {
        let mut app = App::new(vec![project(0, [10, 20]), project(1, [30])], PathBuf::new(), roots());
        let epoch = Ts::UNIX_EPOCH;
        seed_events(&mut app, "read", &[(0, 0, "a", epoch), (0, 1, "b", epoch), (1, 0, "c", epoch)]);
        let mut first = app.projects[0].sessions[0].clone();
        let mut second = app.projects[0].sessions[1].clone();
        let mut other = app.projects[1].sessions[0].clone();
        first.disk = Some(10);
        second.disk = Some(20);
        other.disk = Some(50);
        let (start, end) = second.span.unwrap();
        app.apply(vec![(first, false), (second, false), (other, false)]);
        let counts = |stats: &Stats| (stats.calls, stats.files_read);
        let (label, selection, all) = app.stats();
        assert_eq!((label.as_str(), selection.as_ref().map(counts), counts(&all)), ("/q/p0", Some((2, 1)), (3, 2)));
        assert_eq!((selection.unwrap().disk, all.disk), (Some(30), Some(80)));
        assert_eq!(app.tally(app.all_sessions(), Some((start, end))).disk, Some(20));
        assert_eq!(app.tally(app.all_sessions(), Some((epoch, epoch))).disk, None);

        app.handle_key(KeyEvent::from(KeyCode::Char(' ')));
        app.handle_key(KeyEvent::from(KeyCode::Char('j')));
        let (label, selection, _) = app.stats();
        assert_eq!((label.as_str(), selection.as_ref().map(counts)), ("session 0", Some((1, 1))));
        assert_eq!(selection.unwrap().disk, Some(10));
    }

    #[test]
    fn action_filter_lists_only_sessions_that_used_the_chosen_actions() {
        let mut app = App::new(vec![project(0, [10, 20]), project(1, [30])], PathBuf::new(), roots());
        let at = Ts::UNIX_EPOCH + chrono::Duration::hours(1);
        seed_events(&mut app, "eval", &[(0, 0, "e", at)]);
        seed_events(&mut app, "read", &[(0, 1, "r", Ts::UNIX_EPOCH), (1, 0, "s", Ts::UNIX_EPOCH)]);
        let key = |app: &mut App, code| app.handle_key(KeyEvent::from(code));

        key(&mut app, KeyCode::Char('F'));
        let rows: Vec<_> = app
            .actions
            .as_ref()
            .unwrap()
            .rows
            .iter()
            .map(|row| match row {
                ActionRow::Action { action, sessions, events } => Some((*action, *sessions, *events)),
                ActionRow::ScriptsOnly => None,
            })
            .collect();
        assert_eq!(rows, [Some((Action::Eval, 1, 1)), Some((Action::Read, 2, 2)), None]);
        for code in [KeyCode::Char('n'), KeyCode::Char(' '), KeyCode::Enter] {
            key(&mut app, code);
        }
        assert!(app.actions.is_none());
        let shown: Vec<_> = app.projects.iter().map(|p| (p.key.path.clone(), p.sessions.len())).collect();
        assert_eq!(shown, [(PathBuf::from("/q/p0"), 1)]);
        assert_eq!(app.projects[0].sessions[0].activity, Some(vec![(at, at)]));

        // A live update keeps the filter; checking every action again clears it.
        let update = app.source[1].sessions[0].clone();
        app.apply(vec![(update, false)]);
        assert_eq!(app.projects.len(), 1);
        for code in [KeyCode::Char('F'), KeyCode::Char('a'), KeyCode::Enter] {
            key(&mut app, code);
        }
        assert!(app.action_filter.is_none());
        assert_eq!(app.projects.len(), 2);
    }

    #[test]
    fn dashboard_ranks_projects_and_moves_the_selection_underneath() {
        let mut app = App::new(vec![project(0, [10, 20]), project(1, [30])], PathBuf::new(), roots());
        let size = ratatui::layout::Rect::new(0, 0, 150, 32);
        app.layout = crate::ui::layout(size, app.stats_panel);
        let now = chrono::Utc::now();
        seed_events(&mut app, "read", &[(0, 0, "a", Ts::UNIX_EPOCH), (0, 1, "b", Ts::UNIX_EPOCH), (1, 0, "c", now)]);
        app.handle_key(KeyEvent::from(KeyCode::Char('I')));
        assert!(app.dashboard);
        let dashboard = antty::tui::centered_rect(80, 80, size);
        let buf = frame(&app);
        assert!(frame_row(&buf, dashboard, dashboard.y + 1).contains("all time"));
        let displayed = (dashboard.y..dashboard.bottom()).map(|y| frame_row(&buf, dashboard, y)).collect::<Vec<_>>();
        assert!(displayed.iter().any(|line| line.contains("projects by calls")));
        assert!(displayed.iter().any(|line| line.contains("last 7 days")));
        assert!(!displayed.iter().any(|line| line.contains("Events by session")));
        assert!(!frame_row(&buf, app.layout.stats.unwrap(), 0).contains("i hide"));
        let d = app.dashboard();
        assert_eq!((d.ranked, d.week, d.current), (vec![(0, 2), (1, 1)], vec![(1, 1)], Some(0)));
        let summary = d.selection.unwrap();
        assert_eq!((summary.projects, summary.sessions, d.all.projects, d.all.sessions), (1, [2, 0, 0], 2, [3, 0, 0]));

        app.handle_key(KeyEvent::from(KeyCode::Char('j')));
        assert_eq!(app.dashboard().current, Some(1));
        let up = MouseEvent { kind: MouseEventKind::ScrollUp, column: 0, row: 0, modifiers: KeyModifiers::NONE };
        let action = app.wheel_action(up);
        assert!(app.apply_wheel(action));
        assert_eq!((app.selected, app.dashboard().current), (0, Some(0)));

        app.handle_key(KeyEvent::from(KeyCode::Char('v')));
        assert!(app.stats_window && app.stats_range().is_some());
        assert!(frame_row(&frame(&app), dashboard, dashboard.y + 1).contains("visible range"));
        app.handle_key(KeyEvent::from(KeyCode::Char('q')));
        assert!(!app.dashboard);
    }

    fn frame(app: &App) -> ratatui::buffer::Buffer {
        let size = app.layout.status;
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(size.width, size.bottom())).unwrap();
        t.draw(|f| crate::ui::draw(f, app)).unwrap();
        t.backend().buffer().clone()
    }

    fn frame_row(buf: &ratatui::buffer::Buffer, area: ratatui::layout::Rect, y: u16) -> String {
        (area.x..area.right()).map(|x| buf[(x, y)].symbol()).collect()
    }

    #[test]
    fn default_stats_request_survives_width_changes_and_dashboard_stays_available() {
        use ratatui::layout::Rect;

        let mut app = App::new(vec![project(0, [10])], PathBuf::new(), roots());
        let resize = |app: &mut App, width| {
            app.layout = crate::ui::layout(Rect::new(0, 0, width, 32), app.stats_panel);
        };
        let press = |app: &mut App, c| app.handle_key(KeyEvent::from(KeyCode::Char(c)));
        assert!(app.stats_panel);
        assert!(app.stats_range().is_none());

        for (width, visible) in [(140, true), (139, false), (140, true)] {
            resize(&mut app, width);
            assert_eq!(app.layout.stats.is_some(), visible);
            assert_eq!(frame_text(&app).contains("i hide"), visible);
        }
        press(&mut app, ':');
        assert!(!frame_text(&app).contains("i hide"));
        app.handle_key(KeyEvent::from(KeyCode::Esc));
        press(&mut app, 'i');
        for width in [140, 139, 150] {
            resize(&mut app, width);
            assert!(!app.stats_panel && app.layout.stats.is_none());
        }
        resize(&mut app, 80);
        press(&mut app, 'I');
        assert!(app.dashboard);
        let size = Rect::new(0, 0, 80, 32);
        let popup = antty::tui::centered_rect(80, 80, size);
        assert!(frame_row(&frame(&app), popup, popup.y).contains("Dashboard"));
        assert!(!app.stats_window);
        press(&mut app, 'q');
        press(&mut app, 'i');
        resize(&mut app, 140);
        assert!(frame_text(&app).contains("i hide"));
    }

    fn frame_text(app: &App) -> String {
        let buf = frame(app);
        (0..buf.area.height).map(|y| frame_row(&buf, buf.area, y) + "\n").collect()
    }

    #[test]
    fn long_project_paths_show_distinct_tails_without_changing_search_or_launch() {
        use ratatui::{layout::Rect, style::Modifier};

        let make = |i, end| {
            let path =
                PathBuf::from("/long-hidden-prefix-that-does-not-fit/in-the-tree-or-the-stats-rail/team").join(end);
            let mut p = project(i, [10 + i as i64]);
            p.key.path = path.clone();
            p.drill = Drill::Local(path.clone());
            p.sessions[0].cwd = path.clone();
            p.sessions[0].drill = Drill::Local(path);
            p
        };
        let mut app = App::new(vec![make(0, "backend"), make(1, "frontend")], PathBuf::new(), roots());
        app.layout = crate::ui::layout(Rect::new(0, 0, 140, 32), true);
        app.search = Some("long-hidden-prefix".into());
        let tree = app.layout.tree;
        let rail = app.layout.stats.unwrap();
        let buf = frame(&app);
        for (y, name) in [(3, "backend"), (4, "frontend")] {
            let line = frame_row(&buf, tree, y);
            assert!(line.starts_with(&format!("│▸ …/team/{name} (1)")), "{line}");
            assert!(line.ends_with('│'), "{line}");
            assert!(buf[(tree.x + 1, y)].modifier.contains(Modifier::UNDERLINED));
        }
        let label = frame_row(&buf, rail, 1);
        assert!(label.starts_with("│…/team/backend"), "{label}");
        assert!(!label.contains("hidden-prefix"), "{label}");
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.launch.take().unwrap().args[1].as_os_str(), app.projects[0].key.path.as_os_str());

        app.handle_key(KeyEvent::from(KeyCode::Char('o')));
        app.handle_key(KeyEvent::from(KeyCode::Char(' ')));
        let buf = frame(&app);
        for (y, name) in [(4, "backend"), (5, "frontend")] {
            let line = frame_row(&buf, tree, y);
            assert!(line.starts_with(&format!("│  ▸ {name} (1)")), "{line}");
            assert!(line.ends_with('│'), "{line}");
            assert!(buf[(tree.x + 3, y)].modifier.contains(Modifier::UNDERLINED));
        }
        app.handle_key(KeyEvent::from(KeyCode::Char('j')));
        app.handle_key(KeyEvent::from(KeyCode::Char('I')));
        let buf = frame(&app);
        let dashboard = antty::tui::centered_rect(80, 80, Rect::new(0, 0, 140, 32));
        let title = frame_row(&buf, dashboard, dashboard.y + 1);
        assert!(title.contains("…/team/backend · all time"), "{title}");
    }

    #[test]
    fn wheel_scrolls_rows_without_moving_selection_until_a_row_key() {
        let projects = (0..14).map(|i| project(i, [(i as i64 + 3) * 60])).collect();
        let mut app = App::new(projects, PathBuf::new(), roots());
        app.layout = crate::ui::layout(ratatui::layout::Rect::new(0, 0, 160, 12), false);
        app.clamp_scroll();
        let gantt = app.layout.gantt;
        let wheel = |app: &mut App, kind| {
            let event = MouseEvent { kind, column: gantt.x + 1, row: gantt.y + 3, modifiers: KeyModifiers::NONE };
            let action = app.wheel_action(event);
            app.apply_wheel(action)
        };
        assert!(wheel(&mut app, MouseEventKind::ScrollDown));
        assert!(wheel(&mut app, MouseEventKind::ScrollDown));
        app.rebuild();
        app.clamp_scroll();
        assert_eq!((app.scroll, app.selected), (6, 0));
        assert!(!wheel(&mut app, MouseEventKind::ScrollDown));

        app.handle_key(KeyEvent::from(KeyCode::Char('j')));
        assert_eq!((app.scroll, app.selected), (1, 1));

        app.handle_key(KeyEvent::from(KeyCode::Char('?')));
        assert!(wheel(&mut app, MouseEventKind::ScrollDown));
        assert_eq!((app.help, app.scroll), (Some(3), 1));
    }

    #[test]
    fn activity_updates_keep_the_selected_log_when_sessions_resort() {
        let mut app = App::new(vec![project(0, [10, 20])], PathBuf::new(), roots());
        app.handle_key(KeyEvent::from(KeyCode::Char(' ')));
        app.handle_key(KeyEvent::from(KeyCode::Char('j')));
        app.handle_key(KeyEvent::from(KeyCode::Char('j')));
        let mut update = app.projects[0].sessions[1].clone();
        let file = update.file.clone();
        let (_, end) = app.projects[0].sessions[0].span.unwrap();
        update.span = Some((end, end + chrono::Duration::minutes(1)));
        update.activity = Some(update.span.into_iter().collect());
        update.title = "stale cached title".into();
        app.apply(vec![(update, false)]);
        let Row::Session { project, session, .. } = app.rows[app.selected] else {
            panic!("selected session was lost");
        };
        let selected = &app.projects[project].sessions[session];
        assert_eq!(selected.file, file);
        assert_eq!(selected.title, "session 1");
        assert_eq!(app.selected, 1);
    }

    #[test]
    fn session_fold_opens_at_first_hidden_row_and_restores_selection() {
        let mut app = App::new(vec![project(0, (3..11).map(|hours| hours * 60))], PathBuf::new(), roots());
        app.handle_key(KeyEvent::from(KeyCode::Char(' ')));
        assert_eq!(app.rows.len(), 7);
        assert!(app.rows[1..6].iter().all(|r| matches!(r, Row::Session { .. })));
        assert!(matches!(app.rows[6], Row::SessionFold { project: 0, .. }));
        app.handle_key(KeyEvent::from(KeyCode::Char('G')));
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.rows.len(), 9);
        assert!(app.rows[1..].iter().all(|r| matches!(r, Row::Session { .. })));
        assert!(matches!(app.rows[app.selected], Row::Session { project: 0, session: 5, .. }));
        for _ in 0..2 {
            app.handle_key(KeyEvent::from(KeyCode::Char('p')));
        }
        assert!(matches!(app.rows[app.selected], Row::SessionFold { project: 0, .. }));
    }

    #[test]
    fn session_fold_keeps_all_live_sessions_visible() {
        let mut app = App::new(vec![project(0, [30, 30, 30, 30, 30, 30, 30, 180])], PathBuf::new(), roots());
        app.handle_key(KeyEvent::from(KeyCode::Char(' ')));
        assert_eq!(app.rows.len(), 9);
        assert!(app.rows[1..8].iter().all(|r| matches!(r, Row::Session { .. })));
        assert!(matches!(app.rows[8], Row::SessionFold { project: 0, .. }));
    }

    #[test]
    fn fold_label_uses_the_cutoff_the_rows_were_built_with() {
        let mut app = App::new(vec![project(0, [60, 60, 60, 60, 60, 150, 240])], PathBuf::new(), roots());
        app.handle_key(KeyEvent::from(KeyCode::Char(' ')));
        app.rebuild_at(chrono::Utc::now() - chrono::Duration::hours(3));
        assert_eq!(app.rows.len(), 8);

        app.layout = crate::ui::layout(ratatui::layout::Rect::new(0, 0, 160, 20), false);
        app.clamp_scroll();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 20)).unwrap();
        terminal.draw(|f| crate::ui::draw(f, &app)).unwrap();
        let screen = terminal.backend().buffer().content().iter().map(|c| c.symbol()).collect::<String>();
        assert!(screen.contains("⋯ 1 older"));
        assert!(!screen.contains("⋯ 2 older"));
    }

    #[test]
    fn project_fold_applies_in_recent_order_and_opens_at_first_hidden_root() {
        let projects = (0..14).map(|i| project(i, [(i as i64 + 3) * 60])).collect();
        let mut app = App::new(projects, PathBuf::new(), roots());
        let folded = |app: &App| {
            assert_eq!(app.rows.len(), 13);
            assert!(app.rows[..12].iter().all(|r| matches!(r, Row::Node { .. })));
            assert!(matches!(app.rows[12], Row::ProjectFold));
        };
        folded(&app);
        app.handle_key(KeyEvent::from(KeyCode::Char('o')));
        // Tree order groups these projects beneath /q; expand that directory.
        app.handle_key(KeyEvent::from(KeyCode::Char(' ')));
        assert_eq!(app.rows.len(), 15);
        assert!(app.rows.iter().all(|r| matches!(r, Row::Node { .. })));
        app.handle_key(KeyEvent::from(KeyCode::Char('o')));
        folded(&app);
        app.handle_key(KeyEvent::from(KeyCode::Char('G')));
        app.handle_key(KeyEvent::from(KeyCode::Enter));
        assert_eq!(app.rows.len(), 14);
        assert!(app.rows.iter().all(|r| matches!(r, Row::Node { .. })));
        assert!(matches!(app.rows[app.selected], Row::Node { node: 12, depth: 0 }));
        for _ in 0..2 {
            app.handle_key(KeyEvent::from(KeyCode::Char('p')));
        }
        folded(&app);
        assert!(matches!(app.rows[app.selected], Row::ProjectFold));
    }

    #[test]
    fn help_scrolls_without_moving_the_selected_row() {
        let mut app = App::new(vec![project(0, [180]), project(1, [240])], PathBuf::new(), roots());
        app.layout = crate::ui::layout(ratatui::layout::Rect::new(0, 0, 160, 24), false);
        app.handle_key(KeyEvent::from(KeyCode::Char('?')));
        assert_eq!(app.help, Some(0));
        app.handle_key(KeyEvent::from(KeyCode::Char('j')));
        assert_eq!(app.help, Some(1));
        assert_eq!(app.selected, 0);
        assert!(!app.handle_key(KeyEvent::from(KeyCode::Char('q'))));
        assert_eq!(app.help, None);
    }

    fn enter_search(app: &mut App, query: &str) {
        app.handle_key(KeyEvent::from(KeyCode::Char('/')));
        for c in query.chars() {
            app.handle_key(KeyEvent::from(KeyCode::Char(c)));
        }
        app.handle_key(KeyEvent::from(KeyCode::Enter));
    }

    #[test]
    fn search_reveals_older_sessions_and_wraps_in_smartcase_order() {
        let mut first = project(0, (3..11).map(|hours| hours * 60));
        first.sessions[7].title = "needle".into();
        let mut second = project(1, [20 * 60]);
        second.sessions[0].title = "Needle two".into();
        let mut app = App::new(vec![first, second], PathBuf::new(), roots());
        enter_search(&mut app, "needle");
        assert!(matches!(app.rows[app.selected], Row::Session { project: 0, session: 7, .. }));
        let key = &app.projects[0].key;
        assert!(app.expanded.contains(key));
        assert!(app.unfolded.contains(key));
        app.handle_key(KeyEvent::from(KeyCode::Char('n')));
        assert!(matches!(app.rows[app.selected], Row::Session { project: 1, session: 0, .. }));
        app.handle_key(KeyEvent::from(KeyCode::Char('n')));
        assert!(matches!(app.rows[app.selected], Row::Session { project: 0, session: 7, .. }));
        assert_eq!(app.flash.as_deref(), Some("search hit BOTTOM, continuing at TOP"));
        let selected = app.selected;
        enter_search(&mut app, "zzz");
        assert_eq!(app.flash.as_deref(), Some("Pattern not found: zzz"));
        assert_eq!(app.selected, selected);
        assert_eq!(app.search.as_deref(), Some("needle"));
    }

    #[test]
    fn search_reveals_folded_projects_and_collapsed_tree_ancestors() {
        let projects = (0..14).map(|i| project(i, [(i as i64 + 3) * 60])).collect();
        let mut app = App::new(projects, PathBuf::new(), roots());
        enter_search(&mut app, "p13");
        assert!(app.projects_unfolded);
        assert_eq!(app.search_label(app.rows[app.selected]), Some("/q/p13"));
        app.handle_key(KeyEvent::from(KeyCode::Char('o')));
        enter_search(&mut app, "/q/p13");
        let row = app.rows[app.selected];
        let Row::Node { node, depth: 1 } = row else {
            panic!("search must select the project under its directory");
        };
        assert_eq!(app.forest.nodes[node].label, "p13");
        assert_eq!(app.search_label(row), Some("/q/p13"));
    }

    #[test]
    fn missing_discovery_target_does_not_launch() {
        let cwd = PathBuf::from("/q/gone");
        let mut app = App::new(
            project_views(vec![Project {
                key: ProjectKey { origin: Origin::Local, path: PathBuf::from("/q/repo") },
                kind: Kind::Git,
                cwds: vec![(
                    cwd.clone(),
                    vec![SessionInfo {
                        harness: Harness::Omp,
                        file: cwd.join("gone.jsonl"),
                        cwd,
                        drill: Drill::None,
                        title: "gone".into(),
                        span: None,
                        activity: None,
                        disk: None,
                    }],
                )],
            }]),
            PathBuf::new(),
            roots(),
        );
        app.handle_key(crossterm::event::KeyEvent::from(crossterm::event::KeyCode::Enter));
        assert!(app.launch.is_none());
        assert_eq!(app.flash.as_deref(), Some("cwd no longer exists: /q/gone"));
    }

    #[test]
    fn tree_forest_merges_single_child_dirs() {
        let paths = [
            "/h/projects",
            "/h/projects/sandbox",
            "/h/projects/sandbox/tmp",
            "/h/projects/tools/antty",
            "/private/tmp",
        ];
        let projects = project_views(
            paths
                .iter()
                .enumerate()
                .map(|(i, path)| {
                    let start = Ts::UNIX_EPOCH + chrono::Duration::hours(i as i64);
                    let session = SessionInfo {
                        harness: Harness::Omp,
                        cwd: PathBuf::from(path),
                        file: Path::new(path).join("s0.jsonl"),
                        drill: Drill::Local(PathBuf::from(path)),
                        title: path.to_string(),
                        span: Some((start, start + chrono::Duration::minutes(1))),
                        activity: None,
                        disk: None,
                    };
                    let sessions = if i == 3 {
                        vec![SessionInfo { file: Path::new(path).join("s1.jsonl"), ..session.clone() }, session]
                    } else {
                        vec![session]
                    };
                    Project {
                        key: ProjectKey { origin: Origin::Local, path: PathBuf::from(path) },
                        kind: Kind::NoGit,
                        cwds: vec![(PathBuf::from(path), sessions)],
                    }
                })
                .collect(),
        );
        let home = Path::new("/h");
        let tree = tree_forest(&projects, home);
        let labels = |indices: &[usize]| indices.iter().map(|&i| tree.nodes[i].label.as_str()).collect::<Vec<_>>();
        assert_eq!(labels(&tree.roots), ["~/projects", "/private/tmp"]);
        let root = tree.roots[0];
        assert_eq!(labels(&tree.nodes[root].children), ["sandbox", "tools/antty"]);
        let sandbox = tree.nodes[root].children[0];
        assert_eq!(labels(&tree.nodes[sandbox].children), ["tmp"]);
        assert_eq!(tree.nodes[root].sessions, 5);
        let recent = recent_forest(&projects, home);
        assert_eq!(
            recent.roots.iter().map(|&i| recent.nodes[i].key.path.as_path()).collect::<Vec<_>>(),
            paths.iter().rev().map(Path::new).collect::<Vec<_>>()
        );
    }
}
