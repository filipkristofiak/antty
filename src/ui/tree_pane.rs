use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders};

use antty::model::ParticipantKind;
use antty::search;
use antty::tree::{self, Row};

use super::{AppRef, TOUCHED_BG, color_for};
use antty::tui::{HIGHLIGHT_FG, SELECTED_BG, truncate};

/// Row state that must survive truncation: full form, then a compact form for narrow panes.
const ACTIVITY_ONLY: (&str, &str) = (" · activity only", " · act only");
/// History without the recorded committed tree: FILES holds only paths evidenced by then.
const EVIDENCED_ONLY: (&str, &str) = (" · evidenced paths only", " · evidenced only");

/// Fits `text` plus a state `tail` into `width`, cutting the name before the state. The compact
/// tail is used when the full one would leave fewer than `MIN_NAME` columns of the name.
fn fit_row(text: &str, lead: usize, tail: Option<(&str, &str)>, width: usize) -> String {
    const MIN_NAME: usize = 8;
    let Some((full, compact)) = tail else { return truncate(text, width) };
    let len = text.chars().count();
    if len + full.chars().count() <= width {
        return format!("{text}{full}");
    }
    let name = len.saturating_sub(lead).min(MIN_NAME);
    let tail = if width >= lead + name + full.chars().count() { full } else { compact };
    let room = width.saturating_sub(tail.chars().count());
    if room <= lead {
        return truncate(&format!("{text}{tail}"), width);
    }
    format!("{}{tail}", truncate(text, room))
}

/// Row text, the columns of indent/arrow before the name, an optional state tail, and style.
type RowText = (String, usize, Option<(String, String)>, Style);

fn row_text_and_style(app: &AppRef, row: Row, touched: &[bool], folded: &[usize]) -> RowText {
    let label = tree::row_label(app.model, app.tree, row);
    let highlighted = app.ui.search.as_deref().is_some_and(|query| search::is_match(&label, query));
    let mut tail = None;
    let mut lead = 0;
    let (text, mut style) = match row {
        Row::Section(section) => {
            let no_base = app
                .history
                .and_then(|h| h.shown.as_ref())
                .is_some_and(|shown| shown.committed == antty::history::BaseCoverage::Unavailable);
            if section == "files" && no_base {
                tail = Some((EVIDENCED_ONLY.0.into(), EVIDENCED_ONLY.1.into()));
            }
            (label, Style::default().add_modifier(Modifier::BOLD))
        }
        Row::ContextLane => ("checkout context".to_string(), Style::default().add_modifier(Modifier::BOLD)),
        Row::Branch(i) => (label, Style::default().fg(super::gantt_pane::lane_color(app, i).unwrap_or(Color::Reset))),
        Row::BranchFold => (label, Style::default().fg(Color::DarkGray)),
        Row::Fold => {
            let touched_n = folded.iter().filter(|&&s| touched[app.model.sessions[s].main.0]).count();
            let style = Style::default().fg(Color::DarkGray);
            let n = folded.len();
            if touched_n > 0 {
                (format!("⋯ {n} older · {touched_n} touched"), style.add_modifier(Modifier::BOLD))
            } else {
                (format!("⋯ {n} older"), style)
            }
        }
        Row::Participant(pid, depth) => {
            let indent = "  ".repeat(depth);
            let p = &app.model.participants[pid.0];
            let marker = if p.kind == ParticipantKind::Main {
                match p.session {
                    Some(sidx) if app.ui.expand.expanded_sessions.contains(&sidx) => "▾ ",
                    Some(_) => "▸ ",
                    None => "",
                }
            } else {
                ""
            };
            let mut style = Style::default().fg(color_for(app.model, pid));
            if touched[pid.0] {
                style = style.add_modifier(Modifier::BOLD);
            }
            (format!("{indent}{marker}{label}"), style)
        }
        Row::Node(idx) => {
            let node = &app.tree.nodes[idx];
            let indent = "  ".repeat(node.depth);
            let arrow = if node.is_dir {
                if app.ui.expand.is_dir_expanded(app.tree, idx) { "▾ " } else { "▸ " }
            } else {
                "  "
            };
            let mut style = Style::default();
            if node.removed {
                style = style.fg(Color::DarkGray);
            }
            let (mut full, mut compact) = if !node.present_in.is_empty()
                && node.present_in.len() < app.model.roots.len()
            {
                let labels =
                    node.present_in.iter().map(|&i| app.model.roots[i].label.as_str()).collect::<Vec<_>>().join(",");
                (format!(" · on disk: {labels}"), format!(" · disk: {labels}"))
            } else {
                (String::new(), String::new())
            };
            if app.ui.expand.show_branches
                && let Some(roots) = app.tree.branches.activity_roots.get(&idx)
            {
                let labels = roots
                    .iter()
                    .map(|&i| super::compare::safe(&app.model.roots[i].label))
                    .collect::<Vec<_>>()
                    .join(",");
                let work = format!(" · work: {labels}");
                full.push_str(&work);
                compact.push_str(&work);
            }
            if node.activity_only {
                full.push_str(ACTIVITY_ONLY.0);
                compact.push_str(ACTIVITY_ONLY.1);
            }
            if !full.is_empty() {
                tail = Some((full, compact));
            }
            lead = indent.len() + 2;
            (format!("{indent}{arrow}{label}"), style)
        }
    };
    if highlighted {
        style = style.add_modifier(Modifier::UNDERLINED);
    }
    (text, lead, tail, style)
}

pub fn render(f: &mut Frame, area: Rect, app: &AppRef, touched: &[bool], folded: &[usize]) {
    let block = Block::default().borders(Borders::ALL).title("files");
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.height < 3 || inner.width == 0 {
        return;
    }
    // 2-line spacer to align rows with the gantt pane's date/tick header.
    let body_y = inner.y + 2;
    let body_height = inner.height.saturating_sub(2);
    let width = inner.width as usize;
    let buf = f.buffer_mut();
    for r in 0..body_height {
        let row_idx = app.ui.scroll + r as usize;
        if row_idx >= app.rows.len() {
            break;
        }
        let row = app.rows[row_idx];
        let (text, lead, tail, mut style) = row_text_and_style(app, row, touched, folded);
        let is_selected = row_idx == app.ui.selected;
        if is_selected {
            if matches!(style.fg, None | Some(Color::DarkGray)) {
                style = style.fg(HIGHLIGHT_FG);
            }
            style = style.bg(SELECTED_BG).add_modifier(Modifier::BOLD);
            buf.set_string(inner.x, body_y + r, " ".repeat(width), style);
        } else if !app.ui.no_color && matches!(row, Row::Participant(pid, _) if touched[pid.0]) {
            style = style.bg(TOUCHED_BG);
            buf.set_string(inner.x, body_y + r, " ".repeat(width), style);
        }
        let tail = tail.as_ref().map(|(full, compact)| (full.as_str(), compact.as_str()));
        buf.set_string(inner.x, body_y + r, fit_row(&text, lead, tail, width), style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_rows_cut_the_name_before_the_state() {
        let row = "    scratch.md";
        assert_eq!(fit_row(row, 4, Some(ACTIVITY_ONLY), 40), "    scratch.md · activity only");
        assert_eq!(fit_row(row, 4, Some(ACTIVITY_ONLY), 28), "    scratch… · activity only");
        assert_eq!(fit_row(row, 4, Some(ACTIVITY_ONLY), 24), "    scratch.… · act only");
        assert_eq!(fit_row(row, 4, None, 10), "    scrat…");
        let disk = Some((" · on disk: repo", " · disk: repo"));
        assert_eq!(fit_row("    capture-note.txt", 4, disk, 40), "    capture-note.txt · on disk: repo");
        assert_eq!(fit_row("    capture-note.txt", 4, disk, 30), "    capture-n… · on disk: repo");
        assert_eq!(fit_row("    capture-note.txt", 4, disk, 24), "    captur… · disk: repo");
    }
}
