//! Bordered draft overlay, drawn above the origin and below Help.
use antty::tui::{HIGHLIGHT_FG, SELECTED_BG};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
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
    let view = draft.view(app, wide);
    let area = bounds(root);
    if area.is_empty() {
        return;
    }
    f.render_widget(Clear, area);
    let inner = if area.width > 2 && area.height > 2 {
        let block = Block::default().borders(Borders::ALL).title(format!(" {} ", view.title));
        let inner = block.inner(area);
        f.render_widget(block, area);
        inner
    } else {
        area
    };
    let room = usize::from(inner.height);
    // Keep a selected row first, then the main keys. On cramped terminals avoid starving
    // the list of space just to show a heading or a second line of help.
    let nhead = view.headings.len().min(room.saturating_sub(2) / 2);
    let nfoot = view.footers.len().min(room.saturating_sub(nhead + 1).min((room / 3).max(1)));
    let height = room - nhead - nfoot;
    let mut line = |y, text: &str, current| {
        let style = if current {
            Style::default().fg(HIGHLIGHT_FG).bg(SELECTED_BG).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        f.render_widget(Paragraph::new(text).style(style), Rect::new(inner.x, inner.y + y as u16, inner.width, 1));
    };
    for (i, header) in view.headings.iter().take(nhead).enumerate() {
        line(i, header, false);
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
            let marker = if i == selected { '▸' } else { ' ' };
            line(y, &format!("{marker} {}", rows[i]), i == selected);
            y += 1;
            continue;
        }
        let row = draft.display_row(i, context, wide, &view.marked);
        let marker = if i == selected { '▸' } else { ' ' };
        line(y, &format!("{marker} {}", row.text), i == selected);
        y += 1;
        if let Some(connector) = row.connector
            && y < bottom
        {
            line(y, &format!("  {connector}"), false);
            y += 1;
        }
    }
    for (i, footer) in view.footers.iter().take(nfoot).enumerate() {
        line(bottom + i, footer, false);
    }
}
