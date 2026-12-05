use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span as TextSpan;
use ratatui::widgets::{Block, Borders};

use antty::branches::{LaneKey, Unassigned, unassigned};
use antty::model::{Model, ParticipantId, ParticipantKind, Scope, Span, TouchKind, Ts};
use antty::timeline::Column;
use antty::tree::{FileOwner, FilesView, NodeKey, Row};

use super::{AppRef, TOUCHED_BG, color_for, palette_color};
use antty::tui::{CURSOR_BG, SELECTED_BG, fold_glyph};

type FoldLane = (ParticipantId, Vec<(Ts, Ts)>);

pub fn render(f: &mut Frame, area: Rect, app: &AppRef, touched: &[bool], folded: &[usize]) {
    let mut block = Block::default().borders(Borders::ALL).title("Gantt Chart Timeline");
    if let Some(readout) = cell_readout(app) {
        block = block.title_bottom(format!(" {readout} "));
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height < 3 || inner.width == 0 {
        return;
    }
    antty::tui::render_header(f, Rect { height: 2, ..inner }, app.view);
    let body = Rect { y: inner.y + 2, height: inner.height.saturating_sub(2), ..inner };
    render_body(f, body, app, touched, folded);
}

/// What the selected file or lane row holds in the cursor's time column, as text: the branch
/// verdict first (with switch bounds), then time and action. Marks alone can share a hue, and
/// `≋` replaces the read/write glyph and a linked worktree only underlines it, so this names
/// what the cell stands for.
fn cell_readout(app: &AppRef) -> Option<String> {
    use antty::branches::{BoundsEvidence, branch_switch};
    let members: Vec<usize> = match *app.rows.get(app.ui.selected)? {
        Row::Branch(i) if app.projection.revision == app.model.revision => {
            app.tree.branches.lanes.get(i)?.events.clone()
        }
        Row::Node(i) if matches!(app.tree.nodes[i].key, NodeKey::File { .. }) => {
            app.tree.nodes[i].events.iter().copied().filter(|&e| app.projection.visible(app.model, e)).collect()
        }
        _ => return None,
    };
    let Column::Time { start: bs, end: be } = app.view.column(app.view.col_for(app.view.cursor)) else { return None };
    let mut hits: Vec<usize> = members
        .into_iter()
        .filter(|&i| {
            let e = &app.model.events[i];
            e.start < be && e.end >= bs
        })
        .collect();
    hits.sort_by_key(|&i| app.model.events[i].start);
    let verdict = |i: usize| {
        let mut text = super::detail::event_branch(app, i).into_owned();
        match app.branches.evidence(app.model, i) {
            BoundsEvidence::Switch(t) => {
                if let Some((from, to)) = branch_switch(app.model, t) {
                    text.push_str(&format!(" {} → {}", super::compare::safe(from), super::compare::safe(to)));
                }
                text.push_str(&format!(" {}", super::history::interval(t.earliest, t.latest)));
            }
            BoundsEvidence::Gap(gap) => text.push_str(&format!(" from {}", super::history::hms(gap.start))),
            _ => {}
        }
        text
    };
    let action = |i: usize| super::detail::event_kind_label(&app.model.events[i]).into_owned();
    match hits.as_slice() {
        [] => None,
        &[i] => {
            let e = &app.model.events[i];
            Some(format!(
                "{} · {} {} · {}",
                verdict(i),
                super::history::hms(e.start),
                action(i),
                super::compare::safe(super::detail::author_label(app.model, e))
            ))
        }
        many => {
            let mut verdicts: Vec<String> = Vec::new();
            let mut actions: Vec<String> = Vec::new();
            for &i in many {
                let (v, a) = (verdict(i), action(i));
                if !verdicts.contains(&v) {
                    verdicts.push(v);
                }
                if !actions.contains(&a) {
                    actions.push(a);
                }
            }
            Some(format!(
                "{} events {}–{} · {} · {}",
                many.len(),
                super::history::hms(bs),
                super::history::hms(be),
                verdicts.join(", "),
                actions.join(", ")
            ))
        }
    }
}

/// (glyph, color) for one row's cell at time bucket `[bs, be)`.
fn glyph_for_row(
    app: &AppRef,
    row: Row,
    bs: Ts,
    be: Ts,
    lanes: Option<&[Vec<(Ts, Ts)>]>,
    fold: &[FoldLane],
) -> (char, Option<Color>) {
    match row {
        Row::Section(_) | Row::BranchFold | Row::Branch(_) | Row::ContextLane => (' ', None),
        Row::Fold => {
            let mut hits = fold.iter().filter(|(_, lane)| lane.iter().any(|&(s, e)| s < be && e >= bs));
            let Some((main, _)) = hits.next() else { return fold_glyph(0, None) };
            if hits.next().is_none() {
                fold_glyph(1, Some(color_for(app.model, *main)))
            } else {
                fold_glyph(2 + usize::from(hits.next().is_some()), None)
            }
        }
        Row::Participant(pid, _) => glyph_for_participant(app, pid, bs, be, lanes),
        Row::Node(idx) => glyph_for_node(app, idx, bs, be),
    }
}

fn glyph_for_participant(
    app: &AppRef,
    pid: ParticipantId,
    bs: Ts,
    be: Ts,
    lanes: Option<&[Vec<(Ts, Ts)>]>,
) -> (char, Option<Color>) {
    if let Some(lanes) = lanes {
        let hit = |lane: &[(Ts, Ts)]| lane.iter().any(|&(s, e)| s < be && e >= bs);
        if hit(&lanes[pid.0]) {
            let color = if pid == Model::YOU { palette_color(0) } else { color_for(app.model, pid) };
            return ('█', Some(color));
        }
        let p = &app.model.participants[pid.0];
        if p.kind == ParticipantKind::Main
            && let Some(sidx) = p.session
            && !app.ui.expand.expanded_sessions.contains(&sidx)
            && app
                .model
                .participants
                .iter()
                .enumerate()
                .any(|(i, q)| i != pid.0 && q.session == Some(sidx) && hit(&lanes[i]))
        {
            return ('▓', Some(Color::DarkGray));
        }
        return (' ', None);
    }
    if pid == Model::YOU {
        let has_prompt =
            app.model.prompts.iter().enumerate().any(|(i, p)| {
                p.at >= bs && p.at < be && app.projection.prompt(i) && app.model.session_visible(p.session)
            });
        if has_prompt {
            return ('●', Some(palette_color(0)));
        }
        let has_event = app
            .model
            .events
            .iter()
            .enumerate()
            .any(|(i, e)| e.who == Model::YOU && e.start < be && e.end >= bs && app.projection.contains(i));
        if has_event {
            return ('█', Some(palette_color(0)));
        }
        return (' ', None);
    }
    let spans = app.projection.spans(app.model);
    let own = spans.iter().any(|s| s.who == pid && s.start < be && s.end >= bs);
    if own {
        return ('█', Some(color_for(app.model, pid)));
    }
    let p = &app.model.participants[pid.0];
    if p.kind == ParticipantKind::Main
        && let Some(sidx) = p.session
        && !app.ui.expand.expanded_sessions.contains(&sidx)
    {
        let child_hit = spans.iter().any(|s| {
            s.who != pid && s.start < be && s.end >= bs && app.model.participants[s.who.0].session == Some(sidx)
        });
        if child_hit {
            return ('▓', Some(Color::DarkGray));
        }
    }
    (' ', None)
}

fn glyph_for_node(app: &AppRef, idx: usize, bs: Ts, be: Ts) -> (char, Option<Color>) {
    let node = &app.tree.nodes[idx];
    let mut last_write: Option<(Ts, ParticipantId)> = None;
    let mut last_read: Option<&antty::model::FileEvent> = None;
    for &ei in &node.events {
        if !app.projection.visible(app.model, ei) {
            continue;
        }
        let e = &app.model.events[ei];
        if e.start < be && e.end >= bs {
            match e.kind {
                TouchKind::Write => {
                    if last_write.map(|(t, _)| e.end > t).unwrap_or(true) {
                        last_write = Some((e.end, e.who));
                    }
                }
                TouchKind::Read => {
                    if last_read.is_none_or(|last| e.end > last.end) {
                        last_read = Some(e);
                    }
                }
            }
        }
    }
    if let Some((_, who)) = last_write {
        return ('█', Some(color_for(app.model, who)));
    }
    if let Some(e) = last_read {
        let glyph = if matches!(e.scope, Scope::WebSearch | Scope::WebFetch | Scope::Mcp) { '░' } else { 'r' };
        return (glyph, Some(color_for(app.model, e.who)));
    }
    (' ', None)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BranchCell {
    Empty,
    Named { lane: usize, root: usize, write: bool, estimated: bool },
    Unassigned { root: usize, reason: Unassigned },
    Mixed,
}

impl BranchCell {
    /// Merged file rows underline named activity from a linked worktree.
    fn linked(self, linked_worktrees: &[bool]) -> bool {
        matches!(self, Self::Named { root, .. } if linked_worktrees[root])
    }

    fn glyph(self, colors: &[Option<Color>]) -> (char, Option<Color>) {
        match self {
            Self::Empty => (' ', None),
            Self::Named { lane, estimated: true, .. } => ('≈', colors[lane]),
            Self::Named { lane, write, .. } => (if write { '█' } else { 'r' }, colors[lane]),
            Self::Unassigned { reason, .. } => (
                match reason {
                    Unassigned::Gap => '▒',
                    Unassigned::Switching => '░',
                    _ => '?',
                },
                Some(Color::DarkGray),
            ),
            Self::Mixed => ('≋', Some(Color::DarkGray)),
        }
    }
}

fn branch_cell(app: &AppRef, members: &[usize], bs: Ts, be: Ts) -> BranchCell {
    let band = &app.tree.branches;
    let mut cell = BranchCell::Empty;
    let merged = app.ui.files_view == FilesView::Merged;
    for &i in members {
        let e = &app.model.events[i];
        if e.start >= be || e.end < bs {
            continue;
        }
        let (Some(lane), Scope::Project(root)) = (band.lane_of(i), e.scope) else { continue };
        let next = match band.lanes[lane].key {
            LaneKey::Named { .. } => BranchCell::Named {
                lane,
                root,
                write: e.kind == TouchKind::Write,
                estimated: app.branches.estimate(app.model, i).is_some(),
            },
            LaneKey::Unassigned => {
                BranchCell::Unassigned { root, reason: unassigned(app.model, app.branches.evidence(app.model, i)) }
            }
        };
        cell = match (cell, next) {
            (BranchCell::Empty, next) => next,
            (
                BranchCell::Named { lane: a, root: r, write: x, estimated: p },
                BranchCell::Named { lane: b, root: s, write: y, estimated: q },
            ) if a == b && r == s => match (p, q) {
                (true, false) => next,
                (false, true) => cell,
                _ => BranchCell::Named { lane: a, root: r, write: x || y, estimated: p },
            },
            (BranchCell::Unassigned { root: r, reason: a }, BranchCell::Unassigned { root: s, reason: b })
                if a == b && (!merged || r == s) =>
            {
                cell
            }
            _ => return BranchCell::Mixed,
        };
    }
    cell
}

/// Claim each hash's preferred slot or the next free slot, resetting once the palette is full.
fn palette_slots(hashes: impl Iterator<Item = u64>, n: usize) -> impl Iterator<Item = usize> {
    let mut used = 0u64;
    let mut remaining = n;
    hashes.map(move |hash| {
        if remaining == 0 {
            used = 0;
            remaining = n;
        }
        let mut slot = (hash % n as u64) as usize;
        while used & (1 << slot) != 0 {
            slot = (slot + 1) % n;
        }
        used |= 1 << slot;
        remaining -= 1;
        slot
    })
}

fn named_lanes<'a>(app: &AppRef<'a>) -> impl Iterator<Item = (&'a str, Option<usize>)> + use<'a> {
    app.tree.branches.lanes.iter().filter_map(|lane| match &lane.key {
        LaneKey::Named { name, root } => Some((name.as_ref(), *root)),
        LaneKey::Unassigned => None,
    })
}

pub(super) fn branch_color(app: &AppRef, name: &str, root: Option<usize>) -> Color {
    let hash = |(name, root)| antty::branches::palette_hash(app.model, name, root);
    let n = super::PALETTE.len();
    named_lanes(app)
        .zip(palette_slots(named_lanes(app).map(hash), n))
        .find_map(|(key, slot)| (key == (name, root)).then_some(slot))
        .map_or_else(|| palette_color((hash((name, root)) % n as u64) as usize), palette_color)
}

pub(super) fn branch_span(app: &AppRef, root: usize, raw_name: &str) -> TextSpan<'static> {
    let root_key = (app.ui.files_view == FilesView::Separate).then_some(root);
    let hue = branch_color(app, raw_name, root_key);
    TextSpan::styled(super::compare::safe(raw_name), Style::default().fg(hue))
}

/// The lane colour of a local branch, by full ref, so every view draws a branch in the colour
/// its BRANCHES lane uses. Other refs (remote-tracking, tags) have no lane and no colour.
pub(crate) fn ref_color(app: &AppRef, root: usize, full_ref: &str) -> Option<Color> {
    let name = full_ref.strip_prefix("refs/heads/").filter(|name| !name.is_empty())?;
    let root_key = (app.ui.files_view == FilesView::Separate).then_some(root);
    Some(branch_color(app, name, root_key))
}

pub(super) fn lane_color(app: &AppRef, lane: usize) -> Option<Color> {
    match &app.tree.branches.lanes[lane].key {
        LaneKey::Named { name, root } => Some(branch_color(app, name, *root)),
        LaneKey::Unassigned => Some(Color::DarkGray),
    }
}

fn fold_lanes(model: &Model, spans: &[Span], folded: &[usize], lanes: Option<&[Vec<(Ts, Ts)>]>) -> Vec<FoldLane> {
    if folded.is_empty() {
        return Vec::new();
    }
    // Group once by session rather than scanning all spans separately for each folded session.
    let mut index = vec![None; model.sessions.len()];
    let mut fold = Vec::with_capacity(folded.len());
    for &s in folded {
        index[s] = Some(fold.len());
        fold.push((model.sessions[s].main, Vec::new()));
    }
    if let Some(lanes) = lanes {
        for (p, lane) in model.participants.iter().zip(lanes) {
            if let Some(i) = p.session.and_then(|s| index[s]) {
                fold[i].1.extend_from_slice(lane);
            }
        }
    } else {
        for s in spans {
            if let Some(i) = model.participants[s.who.0].session.and_then(|s| index[s]) {
                fold[i].1.push((s.start, s.end));
            }
        }
    }
    fold
}

fn render_body(f: &mut Frame, area: Rect, app: &AppRef, touched: &[bool], folded: &[usize]) {
    let width = area.width as i64;
    let cols: Vec<Column> = (0..width).map(|c| app.view.column(c)).collect();
    let cursor_col = app.view.col_for(app.view.cursor);
    let now = chrono::Utc::now();
    let now_col = app.view.col_for(now);
    let buf = f.buffer_mut();
    let lanes = app.model.action_filter.as_ref().map(|_| {
        let mut lanes = vec![Vec::new(); app.model.participants.len()];
        for (_, e) in app.projection.visible_events(app.model) {
            lanes[e.who.0].push((e.start, e.end));
        }
        lanes
    });
    let fold = fold_lanes(app.model, app.projection.spans(app.model), folded, lanes.as_deref());
    let branch_band = app.ui.expand.show_branches
        && !app.tree.branches.lanes.is_empty()
        && app.projection.revision == app.model.revision;
    let colors: Vec<_> = if branch_band {
        let hashes = named_lanes(app).map(|(name, root)| antty::branches::palette_hash(app.model, name, root));
        let mut slots = palette_slots(hashes, super::PALETTE.len());
        app.tree
            .branches
            .lanes
            .iter()
            .map(|lane| match lane.key {
                LaneKey::Named { .. } => slots.next().map(palette_color),
                LaneKey::Unassigned => Some(Color::DarkGray),
            })
            .collect()
    } else {
        Vec::new()
    };
    let history = app.spec.history.as_ref().map(|spec| super::history::lane_cells(app, &spec.checkout, &cols));
    let merged = app.ui.files_view == FilesView::Merged;

    for r in 0..area.height {
        let row_idx = app.ui.scroll + r as usize;
        if row_idx >= app.rows.len() {
            break;
        }
        let row = app.rows[row_idx];
        let is_selected = row_idx == app.ui.selected;
        let touched_row = !app.ui.no_color && matches!(row, Row::Participant(pid, _) if touched[pid.0]);
        let y = area.y + r;
        let members = if branch_band {
            match row {
                Row::Branch(i) => Some(app.tree.branches.lanes[i].events.as_slice()),
                Row::Node(i) if matches!(app.tree.nodes[i].key, NodeKey::File { .. }) => {
                    Some(app.tree.nodes[i].events.as_slice())
                }
                _ => None,
            }
        } else {
            None
        };
        let mark_root = merged
            && matches!(row, Row::Node(i) if matches!(app.tree.nodes[i].key, NodeKey::File { owner: FileOwner::Merged, .. }));
        for (col, &column) in cols.iter().enumerate() {
            let col = col as i64;
            let (ch, color, linked) = match column {
                Column::Break { .. } => ('~', Some(Color::DarkGray), false),
                Column::GapPad { .. } => (' ', None, false),
                Column::Time { start, end } if let Some(members) = members => {
                    let cell = branch_cell(app, members, start, end);
                    let (glyph, color) = cell.glyph(&colors);
                    (glyph, color, mark_root && cell.linked(app.linked_worktrees))
                }
                Column::Time { .. } if row == Row::ContextLane => {
                    let (ch, color) = history.as_ref().map_or((' ', None), |row| row[col as usize]);
                    (ch, color, false)
                }
                Column::Time { start, end } => {
                    let (ch, color) = glyph_for_row(app, row, start, end, lanes.as_deref(), &fold);
                    (ch, color, false)
                }
            };
            let mut style = Style::default();
            if let Some(c) = color {
                style = style.fg(c);
            }
            if is_selected {
                style = style.bg(SELECTED_BG);
            } else if col == cursor_col {
                style = style.bg(CURSOR_BG);
            } else if touched_row {
                style = style.bg(TOUCHED_BG);
            }
            if linked {
                style = style.add_modifier(Modifier::UNDERLINED).underline_color(Color::White);
            }
            if ch == 'r' {
                // Reversed: the cell fills with the lane colour and the letter takes the
                // terminal's background, so reads stay as visible as writes in any theme.
                style = style.add_modifier(Modifier::REVERSED);
            }
            let x = area.x + col as u16;
            let out = if matches!(column, Column::Time { .. })
                && ch == ' '
                && row != Row::Fold
                && !matches!(row, Row::Branch(_) | Row::BranchFold | Row::ContextLane)
                && col == now_col
                && !is_selected
                && col != cursor_col
            {
                style = style.fg(Color::LightBlue);
                '│'
            } else {
                ch
            };
            buf.set_string(x, y, out.to_string(), style);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::palette_slots;

    #[test]
    fn palette_probes_collisions_and_wraps_after_a_full_cycle() {
        assert_eq!(palette_slots([0, 8, 6].into_iter(), 8).collect::<Vec<_>>(), [0, 1, 6]);
        assert_eq!(palette_slots([3; 9].into_iter(), 8).collect::<Vec<_>>(), [3, 4, 5, 6, 7, 0, 1, 2, 3]);
    }
}
