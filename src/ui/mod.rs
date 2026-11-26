pub mod actions;
pub mod compare;
pub mod content;
pub mod context;
pub mod context_panel;
pub mod detail;
pub mod diff_view;
pub mod gantt_pane;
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
use antty::timeline::View;
use antty::tree::{ExpandState, FilesView, Row, Tree};
use antty::tui::{STATS_MIN_WIDTH, STATS_PANEL_WIDTH, centered_rect};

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
}

/// One entry in the Detail pane's event/span list, resolved from the selected row.
#[derive(Clone)]
pub enum DetailItem {
    Event(usize),
    Span { who: ParticipantId, start: antty::model::Ts, end: antty::model::Ts },
    Prompt { at: antty::model::Ts },
    /// A recorded context, transition or gap of the historical checkout (context lane).
    /// `observed` marks a recorded interval, which owns the instants at its bounds.
    Coverage { start: antty::model::Ts, end: antty::model::Ts, observed: bool, short: String, long: String },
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
    Tree { revision: String, root: usize },
    /// Loading pinned content for the read-only viewer, by display path.
    Content(String),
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
    pub stats_panel: bool,
    pub context_panel: bool,
    context_cache: std::cell::RefCell<context_panel::Cache>,
    pub stats_window: bool,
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

    // Diff mode (full-screen)
    pub diff_scroll: u16,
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
            stats_panel: false,
            context_panel: false,
            context_cache: Default::default(),
            stats_window: false,
            cmdline: None,
            command_history: Vec::new(),
            search_history: Vec::new(),
            search: None,
            flash: None,
            pending: None,
            count: None,
            detail_selected: 0,
            detail_scroll: 0,
            diff_scroll: 0,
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
        }
    }

    pub fn add_evidence_notice(&mut self, notice: String) {
        self.evidence_notice = Some(match self.evidence_notice.take() {
            Some(old) => format!("{old}; {notice}"),
            None => notice,
        });
    }

    /// The view drawn under any Help overlay; decides layout and which overlay renders below help.
    pub fn view_mode(&self) -> Mode {
        if self.mode == Mode::Help { self.help_return } else { self.mode }
    }
}

/// Borrowed bundle of everything a frame needs to render; rebuilt fresh each draw.
pub struct AppRef<'a> {
    pub model: &'a Model,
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

/// Shared layout math so main.rs can size scroll/pan behavior identically to what `draw` renders.
/// `strip` reserves two rows for the context/source strip.
pub fn compute_layout(root: Rect, mode: Mode, stats_panel: bool, context_panel: bool, strip: bool) -> LayoutInfo {
    let outer = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(0), Constraint::Length(if strip { 2 } else { 0 }), Constraint::Length(1)])
        .split(root);

    let full_reader = Rect { height: root.height.saturating_sub(1), ..root };
    let reader = matches!(mode, Mode::Diff | Mode::Compare | Mode::CompareDetail | Mode::Content);
    let show_context = context_panel && !stats_panel && root.width >= STATS_MIN_WIDTH
        && (reader || matches!(mode, Mode::Normal | Mode::Detail));
    let mut body = outer[0];
    let mut reader_area = full_reader;
    let context_area = show_context.then(|| {
        let area = if reader { &mut reader_area } else { &mut body };
        area.width -= STATS_PANEL_WIDTH;
        Rect::new(area.right(), area.y, STATS_PANEL_WIDTH, area.height)
    });

    let (main_area, detail_area) = if mode == Mode::Detail {
        let detail_height = (body.height * 2 / 5).max(6);
        let split = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(0), Constraint::Length(detail_height)])
            .split(body);
        (split[0], Some(split[1]))
    } else {
        (body, None)
    };

    let tree_width = (root.width / 3).clamp(20, 40);
    let columns = [Constraint::Length(tree_width), Constraint::Min(10), Constraint::Length(STATS_PANEL_WIDTH)];
    let panel = stats_panel && root.width >= STATS_MIN_WIDTH;
    let main = Layout::horizontal(&columns[..if panel { 3 } else { 2 }]).split(main_area);
    let (tree_area, gantt_area) = (main[0], main[1]);

    // 2 border rows + 2 header rows in the gantt pane; tree pane matches with its own spacer.
    let body_height = gantt_area.height.saturating_sub(4);
    let gantt_width = gantt_area.width.saturating_sub(2);
    LayoutInfo {
        tree_area,
        gantt_area,
        detail_area,
        stats_area: main.get(2).copied(),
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
    let layout = compute_layout(root, mode, app.ui.stats_panel, app.ui.context_panel, !app.spec.is_default());
    let items = matches!(mode, Mode::Detail | Mode::Diff).then(|| detail::resolve_items(app));
    let item = items.as_deref().and_then(|items| detail::item_at(items, app.ui.detail_selected));

    if let Some(area) = layout.detail_area {
        detail::render(f, area, app, items.as_deref().unwrap(), item);
    }
    let touched = antty::tree::touching_participants(
        app.model,
        app.tree,
        app.projection,
        app.rows.get(app.ui.selected).copied(),
    );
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
    if let (Some(area), Some(comparison)) = (layout.stats_area, &comparison) {
        stats::render_panel(f, area, comparison);
    }
    status::render(f, layout.status_area, app);
    if let Some(area) = layout.strip_area {
        status::render_strip(f, area, app);
    }

    match mode {
        Mode::Picker => picker::render(f, layout.picker_area, app),
        Mode::Actions => actions::render(f, layout.picker_area, app),
        Mode::Stats => stats::render_popup(f, centered_rect(80, 80, root), comparison.as_ref().unwrap()),
        Mode::Diff | Mode::Content => {
            let area = layout.reader_area;
            f.render_widget(Clear, area);
            if mode == Mode::Diff { diff_view::render(f, area, app, item) } else { content::render(f, area, app) }
        }
        Mode::Context => context::render(f, layout.picker_area, app),
        Mode::Compare | Mode::CompareDetail | Mode::Moves => {
            let area = layout.reader_area;
            f.render_widget(Clear, area);
            match mode {
                Mode::Compare => compare::render(f, area, app),
                Mode::CompareDetail => compare::render_pair(f, area, app),
                Mode::Moves => moves::render(f, area, app),
                _ => unreachable!(),
            }
        }
        _ => {}
    }
    if let Some(area) = layout.context_area {
        context_panel::render(f, area, app, mode, item);
    }
    if app.ui.mode == Mode::Help {
        antty::tui::render_help(f, layout.help_area, app.ui.help_scroll, help::SECTIONS);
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
        let root = Rect::new(0, 0, 200, 50);
        let normal = compute_layout(root, Mode::Normal, true, false, false);
        let panel = normal.stats_area.unwrap();
        assert_eq!(panel.width, 34);
        assert_eq!(panel.x, normal.gantt_area.right());
        assert_eq!(panel.right(), root.right());
        assert_eq!(normal.gantt_width + panel.width, compute_layout(root, Mode::Normal, false, false, false).gantt_width);
        assert!(compute_layout(Rect::new(0, 0, 100, 50), Mode::Normal, true, false, false).stats_area.is_none());

        let detail = compute_layout(root, Mode::Detail, true, false, false);
        let detail_pane = detail.detail_area.unwrap();
        assert_eq!(detail.stats_area.unwrap().bottom(), detail_pane.y);
        assert_eq!(detail_pane.width, root.width);
    }

    #[test]
    fn context_reserves_one_column_group_without_shrinking_status() {
        let root = Rect::new(0, 0, 110, 40);
        let detail = compute_layout(root, Mode::Detail, false, true, true);
        let context = detail.context_area.unwrap();
        assert_eq!(context.width, 34);
        assert_eq!(context.x, detail.gantt_area.right());
        assert_eq!(context.x, detail.detail_area.unwrap().right());
        assert_eq!(context.bottom(), detail.strip_area.unwrap().y);
        assert_eq!(detail.strip_area.unwrap().width, 110);
        assert_eq!(detail.status_area.width, 110);
        let pair = compute_layout(root, Mode::CompareDetail, false, true, true);
        assert_eq!(pair.reader_area.right(), pair.context_area.unwrap().x);
        assert_eq!(pair.reader_area.bottom(), pair.status_area.y);
        assert!(compute_layout(Rect { width: 109, ..root }, Mode::Normal, false, true, false).context_area.is_none());
        assert!(compute_layout(root, Mode::Normal, true, true, false).context_area.is_none());
        assert!(compute_layout(root, Mode::Moves, false, true, false).context_area.is_none());
    }
}
