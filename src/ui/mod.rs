pub mod actions;
pub mod compare;
pub mod content;
pub mod context;
pub mod context_panel;
pub mod detail;
pub mod diff_view;
pub mod file_review;
pub mod gantt_pane;
pub mod git_actions;
pub mod help;
pub mod history;
pub mod moves;
pub mod picker;
pub mod stats;
pub mod status;
pub mod tree_pane;

use std::collections::HashSet;

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::Color;
use ratatui::widgets::Clear;

use antty::cmdline::CmdLine;
use antty::model::{Model, ParticipantId, ParticipantKind};
use antty::script_runs::ScriptRunIndex;
use antty::timeline::View;
use antty::tree::{ExpandState, FilesView, Row, Tree};
use antty::tui::{STATS_MIN_WIDTH, centered_rect, sidebar_width, tree_width};

/// Soft row tint for participants that touched the selected file/dir. Dark slate-teal so the
/// participant's palette foreground stays readable and it differs from CURSOR_BG's column.
pub const TOUCHED_BG: Color = Color::Rgb(32, 48, 62);

const PALETTE: [Color; 8] = [
    Color::Cyan,
    Color::Red,
    Color::Magenta,
    Color::Yellow,
    Color::Green,
    Color::Blue,
    Color::LightRed,
    Color::LightMagenta,
];

pub fn palette_color(idx: usize) -> Color {
    PALETTE[idx % PALETTE.len()]
}

pub fn color_for(model: &Model, who: ParticipantId) -> Color {
    let p = &model.participants[who.0];
    if p.kind == ParticipantKind::Advisor {
        return Color::DarkGray;
    }
    palette_color(p.color_idx)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Normal,
    Detail,
    Diff,
    Picker,
    Actions,
    Stats,
    Help,
    /// `:scope` / `:checkout` picker.
    Context,
    /// Read-only pinned content viewer.
    Content,
    Compare,
    CompareDetail,
    Moves,
    /// `d` on a FILES leaf: recorded edits, HEAD → work now and commits of one path.
    FileReview,
    GitActions,
}

/// One entry in the Detail pane's event/span list, resolved from the selected row.
#[derive(Clone)]
pub enum DetailItem {
    Event(usize),
    ScriptRun {
        who: ParticipantId,
        id: String,
    },
    Span {
        who: ParticipantId,
        start: antty::model::Ts,
        end: antty::model::Ts,
    },
    Prompt {
        at: antty::model::Ts,
    },
    /// A recorded context, transition or gap of the historical checkout (context lane).
    /// `observed_context` identifies a recorded interval, which owns the instants at its bounds.
    Coverage {
        start: antty::model::Ts,
        end: antty::model::Ts,
        observed_context: Option<antty::context::ContextId>,
        short: String,
        long: String,
        transition: Option<usize>,
    },
}

#[derive(Clone, PartialEq, Eq)]
pub enum ActionRow {
    Fixed(antty::filter::Action, usize),
    FsDuring(String, usize),
    ScriptsOnly,
}

/// The Git query a view is waiting for; replies to any other request are ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitOp {
    /// Resolving `:tree ref <revision>` for the checkout targeted at submission.
    Tree { revision: String, root: usize, label: Option<String> },
    /// Loading pinned content for the read-only viewer, by display path.
    Content(String),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sidebar {
    #[default]
    Off,
    Stats,
    Context,
    BothStatsLast,
    BothContextLast,
}

impl Sidebar {
    pub fn stats_requested(self) -> bool {
        matches!(self, Self::Stats | Self::BothStatsLast | Self::BothContextLast)
    }

    pub fn context_requested(self) -> bool {
        matches!(self, Self::Context | Self::BothStatsLast | Self::BothContextLast)
    }

    pub fn toggle_stats(&mut self) {
        *self = match *self {
            Self::Off => Self::Stats,
            Self::Stats => Self::Off,
            Self::Context => Self::BothStatsLast,
            Self::BothStatsLast | Self::BothContextLast => Self::Context,
        };
    }

    pub fn toggle_context(&mut self) {
        *self = match *self {
            Self::Off => Self::Context,
            Self::Context => Self::Off,
            Self::Stats => Self::BothContextLast,
            Self::BothStatsLast | Self::BothContextLast => Self::Stats,
        };
    }
}

pub struct UiState {
    pub mode: Mode,
    /// View underneath the Help overlay; restored when Help closes.
    pub help_return: Mode,
    pub selected: usize,
    pub scroll: usize,
    pub expand: ExpandState,
    /// PARTICIPANTS folds older sessions into one row; `p` toggles. Not persisted.
    pub fold_sessions: bool,
    /// FILES layout for multiple worktrees; `w` toggles.
    pub files_view: FilesView,
    pub watch_on: bool,
    pub status_extra: Option<String>,
    pub evidence_notice: Option<String>,
    pub loading: Option<(usize, usize)>,
    pub no_color: bool,
    pub sidebar: Sidebar,
    context_cache: std::cell::RefCell<context_panel::Cache>,
    pub stats_window: bool,
    pub stats_cursor: Option<usize>,
    pub stats_scroll: std::cell::Cell<usize>,
    /// The open `:` or `/` line; histories and last successful search live for this session.
    pub cmdline: Option<CmdLine>,
    pub command_history: Vec<String>,
    pub search_history: Vec<String>,
    pub search: Option<String>,
    /// One-shot status message (e.g. unknown command); cleared on the next key press.
    pub flash: Option<String>,
    /// Normal-mode prefix key awaiting its second key (`z` for folds/scroll, `g` for `gg`, `Z` for quit).
    pub pending: Option<char>,
    /// Count typed before a Normal-mode command (`5j`); `None` until a digit is typed.
    pub count: Option<usize>,

    // Detail mode
    pub detail_selected: usize,
    pub detail_scroll: u16,
    script_runs: std::cell::RefCell<Option<ScriptRunIndex>>,

    // Diff mode (full-screen)
    pub diff_scroll: u16,

    pub help_tab: help::HelpTab,
    /// Help overlay: first visible line.
    pub help_scroll: u16,

    // Picker mode: working selection, applied to model.session_filter on Enter.
    pub picker_selected: HashSet<usize>,
    pub picker_cursor: usize,

    // Actions mode: rows snapshotted on open and working selection applied on Enter.
    pub actions_rows: Vec<ActionRow>,
    pub actions_checked: HashSet<usize>, // indices into actions_rows
    pub actions_scripts: bool,
    pub actions_cursor: usize,

    pub context_picker: Option<context::ContextPicker>,
    pub context_back: Mode,
    pub content: Option<content::ContentView>,
    pub compare: Option<compare::CompareState>,
    pub linked_activity: Option<compare::LinkedActivity>,
    pub git_moves: Vec<antty::moves::MoveLink>,
    pub moves: Option<moves::MovesView>,
    pub file_review: Option<file_review::FileReview>,
    pub(crate) git_actions: Option<crate::git_actions::GitActions>,
    /// The view restriction changed most recently; its strip pill is accented.
    pub last_applied: Option<Immersion>,
}

/// A restriction of what the main view shows, applied by the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Immersion {
    Scope,
    Tree,
    History,
    Filter,
}

impl UiState {
    pub fn new(watch_on: bool) -> Self {
        UiState {
            mode: Mode::Normal,
            help_return: Mode::Normal,
            selected: 0,
            scroll: 0,
            expand: ExpandState::default(),
            fold_sessions: true,
            files_view: FilesView::Merged,
            watch_on,
            status_extra: None,
            evidence_notice: None,
            loading: None,
            no_color: false,
            sidebar: Sidebar::Stats,
            context_cache: Default::default(),
            stats_window: true,
            stats_cursor: None,
            stats_scroll: std::cell::Cell::new(0),
            cmdline: None,
            command_history: Vec::new(),
            search_history: Vec::new(),
            search: None,
            flash: None,
            pending: None,
            count: None,
            detail_selected: 0,
            detail_scroll: 0,
            script_runs: Default::default(),
            diff_scroll: 0,
            help_tab: help::HelpTab::Keys,
            help_scroll: 0,
            picker_selected: HashSet::new(),
            picker_cursor: 0,
            actions_rows: Vec::new(),
            actions_checked: HashSet::new(),
            actions_scripts: false,
            actions_cursor: 0,
            context_picker: None,
            context_back: Mode::Normal,
            content: None,
            compare: None,
            linked_activity: None,
            git_moves: Vec::new(),
            moves: None,
            file_review: None,
            git_actions: None,
            last_applied: None,
        }
    }

    pub fn add_evidence_notice(&mut self, notice: String) {
        self.evidence_notice = Some(match self.evidence_notice.take() {
            Some(old) => format!("{old}; {notice}"),
            None => notice,
        });
    }

    pub(super) fn shows_git_actions(&self) -> bool {
        self.mode == Mode::GitActions || (self.mode == Mode::Help && self.help_return == Mode::GitActions)
    }

    /// The underlying reading view, including when Git actions sits below Help.
    pub fn view_mode(&self) -> Mode {
        let mode = if self.mode == Mode::Help { self.help_return } else { self.mode };
        if mode == Mode::GitActions {
            self.git_actions.as_ref().map_or(Mode::Normal, |draft| draft.origin)
        } else {
            mode
        }
    }
}

/// Borrowed bundle of everything a frame needs to render; rebuilt fresh each draw.
pub struct AppRef<'a> {
    pub model: &'a Model,
    pub linked_worktrees: &'a [bool],
    pub branches: &'a antty::branches::BranchIndex,
    pub tree: &'a Tree,
    pub rows: &'a [Row],
    pub view: &'a View,
    pub ui: &'a UiState,
    pub projection: &'a antty::projection::ActivityProjection,
    pub spec: &'a antty::projection::ProjectionSpec,
    pub git_pending: Option<&'a GitOp>,
    pub history: Option<&'a history::HistoryState>,
    /// Checkout that `:scope ref`, `:tree` and `:edit-live` target.
    pub target: usize,
}

impl UiState {
    pub(super) fn invalidate_context(&mut self) {
        *self.context_cache.get_mut() = context_panel::Cache::default();
    }
}

impl AppRef<'_> {
    fn script_run_index(&self) -> std::cell::Ref<'_, ScriptRunIndex> {
        let cache = &self.ui.script_runs;
        if cache.borrow().as_ref().is_none_or(|index| index.revision != self.model.revision) {
            *cache.borrow_mut() = Some(ScriptRunIndex::build(self.model));
        }
        std::cell::Ref::map(cache.borrow(), |index| index.as_ref().unwrap())
    }
}

pub struct LayoutInfo {
    pub tree_area: Rect,
    pub gantt_area: Rect,
    pub detail_area: Option<Rect>,
    pub stats_area: Option<Rect>,
    pub context_area: Option<Rect>,
    pub reader_area: Rect,
    pub status_area: Rect,
    /// Context/source strip above the status bar, only while a non-default view is active.
    pub strip_area: Option<Rect>,
    /// visible row-list height shared by the tree and gantt panes.
    pub body_height: u16,
    /// number of timeline columns in the gantt pane.
    pub gantt_width: u16,
    /// Centered picker overlays; inner height determines half-page moves.
    pub picker_area: Rect,
    /// Centered help overlay; its inner height bounds help scrolling.
    pub help_area: Rect,
}

/// Session rows before older ones fold: 12, fewer when needed so FILES keeps at least 10
/// rows. The other 4 rows are the PARTICIPANTS header, `you`, the fold row and the FILES header.
pub fn session_budget(body_height: u16) -> usize {
    usize::from(body_height).saturating_sub(14).min(12)
}

const STACK_STATS_HEIGHT: u16 = 14;
const STACK_CONTEXT_MIN_HEIGHT: u16 = 16;

fn take_sidebar(area: &mut Rect, width: u16) -> Rect {
    area.width -= width;
    Rect::new(area.right(), area.y, width, area.height)
}

/// Shared layout math so main.rs can size scroll/pan behavior identically to what `draw` renders.
/// `strip` reserves two rows for the context/source strip.
pub fn compute_layout(root: Rect, mode: Mode, sidebar: Sidebar, strip: bool) -> LayoutInfo {
    let wide = root.width >= STATS_MIN_WIDTH;
    let side_width = sidebar_width(root.width);
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(if strip { 2 } else { 0 }), Constraint::Length(1)])
        .split(root);

    let mut reader_area = Rect { height: root.height.saturating_sub(1), ..root };
    let reader = matches!(mode, Mode::Diff | Mode::Compare | Mode::CompareDetail | Mode::Content);
    let mut body = outer[0];
    let mut stats_area = None;
    let mut context_area = None;
    if wide {
        if reader && sidebar.context_requested() {
            context_area = Some(take_sidebar(&mut reader_area, side_width));
        } else if matches!(mode, Mode::Normal | Mode::Detail) {
            match sidebar {
                Sidebar::BothStatsLast | Sidebar::BothContextLast => {
                    let mut rail = take_sidebar(&mut body, side_width);
                    if rail.height >= STACK_CONTEXT_MIN_HEIGHT + STACK_STATS_HEIGHT {
                        rail.height -= STACK_STATS_HEIGHT;
                        context_area = Some(rail);
                        stats_area = Some(Rect::new(rail.x, rail.bottom(), rail.width, STACK_STATS_HEIGHT));
                    } else if sidebar == Sidebar::BothStatsLast {
                        stats_area = Some(rail);
                    } else {
                        context_area = Some(rail);
                    }
                }
                Sidebar::Context => context_area = Some(take_sidebar(&mut body, side_width)),
                Sidebar::Off | Sidebar::Stats => {}
            }
        }
    }

    let (mut main_area, detail_area) = if mode == Mode::Detail {
        let detail_height = (body.height * 2 / 5).max(6);
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(detail_height)])
            .split(body);
        (split[0], Some(split[1]))
    } else {
        (body, None)
    };

    if wide
        && sidebar.stats_requested()
        && stats_area.is_none()
        && context_area.is_none()
        && !reader
        && !matches!(mode, Mode::Moves | Mode::FileReview)
    {
        stats_area = Some(take_sidebar(&mut main_area, side_width));
    }
    let main = Layout::horizontal([Constraint::Length(tree_width(root.width)), Constraint::Min(10)]).split(main_area);
    let (tree_area, gantt_area) = (main[0], main[1]);

    // 2 border rows + 2 header rows in the gantt pane; tree pane matches with its own spacer.
    let body_height = gantt_area.height.saturating_sub(4);
    let gantt_width = gantt_area.width.saturating_sub(2);
    LayoutInfo {
        tree_area,
        gantt_area,
        detail_area,
        stats_area,
        context_area,
        reader_area,
        status_area: outer[2],
        strip_area: strip.then_some(outer[1]),
        body_height,
        gantt_width,
        picker_area: centered_rect(60, 60, root),
        help_area: antty::tui::help_rect(root),
    }
}

/// Draw the main panes and status bar, then layer mode-specific overlays on top.
pub fn draw(f: &mut Frame, app: &AppRef) {
    let root = f.area();
    let mode = app.ui.view_mode();
    let layout = compute_layout(root, mode, app.ui.sidebar, !app.spec.is_default());
    let items = matches!(mode, Mode::Detail | Mode::Diff).then(|| detail::resolve_items(app));
    let item = items.as_deref().and_then(|items| detail::item_at(items, app.ui.detail_selected));

    if let Some(area) = layout.detail_area {
        detail::render(f, area, app, items.as_deref().unwrap(), item);
    }
    let touched =
        antty::tree::touching_participants(app.model, app.tree, app.projection, app.rows.get(app.ui.selected).copied());
    let start = app.ui.scroll.min(app.rows.len());
    let end = (start + usize::from(layout.body_height)).min(app.rows.len());
    let folded = if app.rows[start..end].contains(&Row::Fold) {
        antty::tree::session_rows(app.model, app.projection, &app.ui.expand).1
    } else {
        Vec::new()
    };
    tree_pane::render(f, layout.tree_area, app, &touched, &folded);
    gantt_pane::render(f, layout.gantt_area, app, &touched, &folded);
    let comparison =
        (layout.stats_area.is_some() || mode == Mode::Stats).then(|| stats::Comparison::new(app, layout.gantt_width));
    let stacked_detail = mode == Mode::Detail && layout.stats_area.is_some() && layout.context_area.is_some();
    if let (Some(area), Some(comparison)) = (layout.stats_area, &comparison) {
        let hide_hint = app.ui.mode == Mode::Normal && app.ui.cmdline.is_none() && app.ui.pending.is_none();
        stats::render_panel(f, area, comparison, stacked_detail, hide_hint);
    }
    status::render(f, layout.status_area, app);
    if let Some(area) = layout.strip_area {
        status::render_strip(f, area, app);
    }

    match mode {
        Mode::Picker => picker::render(f, layout.picker_area, app),
        Mode::Actions => actions::render(f, layout.picker_area, app),
        Mode::Stats => stats::render_popup(
            f,
            centered_rect(80, 80, root),
            comparison.as_ref().unwrap(),
            app.ui.stats_cursor,
            &app.ui.stats_scroll,
        ),
        Mode::Diff | Mode::Content => {
            let area = layout.reader_area;
            f.render_widget(Clear, area);
            if mode == Mode::Diff { diff_view::render(f, area, app, item) } else { content::render(f, area, app) }
        }
        Mode::Context => context::render(f, layout.picker_area, app),
        Mode::Compare | Mode::CompareDetail | Mode::Moves | Mode::FileReview => {
            let area = layout.reader_area;
            f.render_widget(Clear, area);
            match mode {
                Mode::Compare => compare::render(f, area, app),
                Mode::CompareDetail => compare::render_pair(f, area, app),
                Mode::Moves => moves::render(f, area, app),
                Mode::FileReview => file_review::render(f, area, app),
                _ => unreachable!(),
            }
        }
        _ => {}
    }
    if let Some(area) = layout.context_area {
        context_panel::render(f, area, app, mode, item, stacked_detail);
    }
    if app.ui.shows_git_actions() {
        git_actions::render(f, root, app);
    }
    if app.ui.mode == Mode::Help {
        let tab = app.ui.help_tab;
        antty::tui::render_help_titled(f, layout.help_area, app.ui.help_scroll, tab.sections(), tab.title());
    }
    if app.ui.no_color {
        antty::tui::strip_colors(f.buffer_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_budget_leaves_room_for_files() {
        assert_eq!(session_budget(45), 12);
        assert_eq!(session_budget(20), 6);
        assert_eq!(session_budget(10), 0);
    }

    #[test]
    fn stats_panel_reserves_width_only_when_it_fits() {
        for (cols, tree, rail, gantt) in [(80, 26, 0, 52), (139, 44, 0, 93), (140, 44, 34, 60), (150, 44, 37, 67)] {
            let root = Rect::new(0, 0, cols, 50);
            let normal = compute_layout(root, Mode::Normal, Sidebar::Stats, false);
            let off = compute_layout(root, Mode::Normal, Sidebar::Off, false);
            assert_eq!((normal.tree_area.width, normal.gantt_width), (tree, gantt));
            assert_eq!((off.tree_area.width, off.gantt_width), (tree, gantt + rail));
            assert_eq!(normal.status_area.width, cols);
            assert_eq!(off.stats_area, None);
            assert_eq!(normal.stats_area, (rail > 0).then(|| Rect::new(normal.gantt_area.right(), 0, rail, 49)));
        }

        let root = Rect::new(0, 0, 150, 50);
        let detail = compute_layout(root, Mode::Detail, Sidebar::Stats, false);
        let detail_pane = detail.detail_area.unwrap();
        assert_eq!(detail.stats_area.unwrap().bottom(), detail_pane.y);
        assert_eq!(detail_pane.width, root.width);
    }

    #[test]
    fn context_reserves_one_column_group_without_shrinking_status() {
        let root = Rect::new(0, 0, 140, 40);
        let detail = compute_layout(root, Mode::Detail, Sidebar::Context, true);
        let context = detail.context_area.unwrap();
        assert_eq!(context.width, 34);
        assert_eq!(context.x, detail.gantt_area.right());
        assert_eq!(context.x, detail.detail_area.unwrap().right());
        assert_eq!(context.bottom(), detail.strip_area.unwrap().y);
        assert_eq!(detail.strip_area.unwrap().width, 140);
        assert_eq!(detail.status_area.width, 140);
        let pair = compute_layout(root, Mode::CompareDetail, Sidebar::Context, true);
        assert_eq!(pair.reader_area.right(), pair.context_area.unwrap().x);
        assert_eq!(pair.reader_area.bottom(), pair.status_area.y);
        assert!(
            compute_layout(Rect { width: 139, ..root }, Mode::Normal, Sidebar::Context, false).context_area.is_none()
        );
    }

    #[test]
    fn sidebar_stacks_at_thirty_usable_rows() {
        for mode in [Mode::Normal, Mode::Detail] {
            for sidebar in [Sidebar::BothStatsLast, Sidebar::BothContextLast] {
                for strip in [false, true] {
                    let root = Rect::new(0, 0, 140, if strip { 33 } else { 31 });
                    let stack = compute_layout(root, mode, sidebar, strip);
                    let y = 30 - 14;
                    assert_eq!(stack.context_area, Some(Rect::new(106, 0, 34, y)));
                    assert_eq!(stack.stats_area, Some(Rect::new(106, y, 34, 14)));
                    assert_eq!(stack.status_area.width, 140);
                    assert_eq!(stack.gantt_width, compute_layout(root, mode, Sidebar::Context, strip).gantt_width);
                    let short = compute_layout(Rect { height: root.height - 1, ..root }, mode, sidebar, strip);
                    let rail = Some(Rect::new(106, 0, 34, 29));
                    if sidebar == Sidebar::BothStatsLast {
                        assert_eq!((short.stats_area, short.context_area), (rail, None));
                    } else {
                        assert_eq!((short.stats_area, short.context_area), (None, rail));
                    }
                    assert_eq!(short.detail_area.map(|area| area.right()), stack.detail_area.map(|_| 106));
                    let narrow = compute_layout(Rect { width: 139, ..root }, mode, sidebar, strip);
                    assert_eq!((narrow.stats_area, narrow.context_area), (None, None));
                }
            }
        }
    }

    #[test]
    fn readers_only_reserve_context_regardless_of_priority() {
        let root = Rect::new(0, 0, 140, 31);
        for sidebar in [Sidebar::BothStatsLast, Sidebar::BothContextLast] {
            for mode in [Mode::Diff, Mode::Compare, Mode::CompareDetail, Mode::Content] {
                let layout = compute_layout(root, mode, sidebar, true);
                assert_eq!(layout.stats_area, None);
                assert_eq!(layout.reader_area, Rect::new(0, 0, 106, 30));
                assert_eq!(layout.context_area, Some(Rect::new(106, 0, 34, 30)));
            }
            let moves = compute_layout(root, Mode::Moves, sidebar, true);
            assert_eq!((moves.stats_area, moves.context_area), (None, None));
            assert_eq!(moves.reader_area.width, root.width);
        }
        assert!(compute_layout(root, Mode::Moves, Sidebar::Stats, false).stats_area.is_none());
    }
}
