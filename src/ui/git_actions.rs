//! Bordered draft overlay, drawn above the origin and below Help.
use antty::tui::{HIGHLIGHT_FG, SELECTED_BG};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

use super::AppRef;

fn bounds(root: Rect) -> Rect {
    // Leave the bottom status/command row alone, including during command editing.
    let body = root.height.saturating_sub(1);
    let compact = root.width < 84 || root.height < 22;
    let width = root.width.saturating_sub(if compact { 0 } else { 4 }).min(116);
    let height = body.saturating_sub(if compact { 0 } else { 1 }).min(32);
    Rect::new(root.x + (root.width - width) / 2, root.y + (body - height) / 2, width, height)
}

pub(super) fn render(f: &mut Frame, root: Rect, app: &AppRef) {
    let Some(draft) = app.ui.git_actions.as_ref() else { return };
    let wide = root.width >= 84;
    let area = bounds(root);
    if area.is_empty() {
        return;
    }
    f.render_widget(Clear, area);
    let bordered = area.width > 2 && area.height > 2;
    let inner = if bordered { area.inner(ratatui::layout::Margin::new(1, 1)) } else { area };
    let width = usize::from(inner.width);
    let view = draft.view(app, width);
    if bordered {
        let block = Block::default().borders(Borders::ALL).title(format!(" {} ", view.title));
        f.render_widget(block, area);
    }
    let room = usize::from(inner.height);
    // Keep a selected row first, then the main keys. On cramped terminals avoid starving
    // the list of space just to show a heading or a second line of help.
    let nhead = view.headings.len().min(room.saturating_sub(2) / 2);
    let nfoot = view.footers.len().min(room.saturating_sub(nhead + 1).min((room / 3).max(1)));
    let height = room - nhead - nfoot;
    // The highlighted row takes the selection style over its whole width, as native lists do.
    let mut line = |y, text: Line<'static>, current| {
        let area = Rect::new(inner.x, inner.y + y as u16, inner.width, 1);
        f.render_widget(Paragraph::new(text), area);
        if current {
            f.buffer_mut()
                .set_style(area, Style::default().fg(HIGHLIGHT_FG).bg(SELECTED_BG).add_modifier(Modifier::BOLD));
        }
    };
    let marked = |current: bool, text: Line<'static>| {
        let mut spans = vec![Span::raw(if current { "▸ " } else { "  " })];
        spans.extend(text.spans);
        Line::from(spans)
    };
    for (i, header) in view.headings.iter().take(nhead).enumerate() {
        line(i, header.clone(), false);
    }
    let selected = view.selected;
    let mut first = selected.saturating_sub(height / 2).min(view.len.saturating_sub(height));
    let context = app.ui.sidebar.context_requested();
    // A row can take a second line for merge connectors. Advance the top until the cursor
    // is guaranteed visible, without dropping selectable rows or breaking rail alignment.
    let mut used = (first..selected).map(|i| 1 + usize::from(draft.has_connector(i, wide))).sum::<usize>();
    while used >= height && first < selected {
        used -= 1 + usize::from(draft.has_connector(first, wide));
        first += 1;
    }
    let mut y = nhead;
    let bottom = nhead + height;
    for i in first..view.len {
        if y >= bottom {
            break;
        }
        if let Some(rows) = &view.native_rows {
            line(y, marked(i == selected, rows[i].clone()), i == selected);
            y += 1;
            continue;
        }
        let row = draft.display_row(app, i, context, wide, width, &view.marked);
        line(y, marked(i == selected, row.text), i == selected);
        y += 1;
        if let Some(connector) = row.connector
            && y < bottom
        {
            line(y, Line::from(format!("  {connector}")), false);
            y += 1;
        }
    }
    for (i, footer) in view.footers.iter().take(nfoot).enumerate() {
        line(bottom + i, footer.clone(), false);
    }
}
