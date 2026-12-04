use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::widgets::{Block, Borders, Paragraph};

use super::AppRef;
use super::detail;
use crate::ui::DetailItem;

/// Full-screen scrollable rendering of the currently selected Detail item (its diff, for
/// `Diff`/`Written`/`Fs` events; whatever `detail::detail_lines` produces otherwise).
pub(super) fn render(f: &mut Frame, area: Rect, app: &AppRef, item: Option<&DetailItem>) {
    let Some(item) = item else { return };
    let title = match item {
        DetailItem::Event(idx) => {
            let e = &app.model.events[*idx];
            format!(
                " {} · {} · {} · {} ",
                detail::display_target(app.model, e),
                detail::author_label(app.model, e),
                detail::event_kind_label(e),
                e.start.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S")
            )
        }
        DetailItem::ScriptRun { who, id } => {
            let run = detail::script_run(app, *who, id);
            format!(
                " {} · {} · script run · {} ",
                detail::display_scoped(app.model, run.target.scope, &run.target.rel),
                app.model.participants[who.0].label,
                run.start.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M:%S")
            )
        }
        DetailItem::Coverage { .. } => " checkout coverage ".to_string(),
        _ => " detail ".to_string(),
    };
    let edit = detail::edit_hint(app, Some(item));
    let mut block = Block::default().borders(Borders::ALL).title(title).title_bottom(format!(
        " q back · ; Git actions · j/k scroll · Ctrl-d/u page{edit}{} ",
        detail::delta_hint(app, Some(item))
    ));
    if let Some(h) = app.spec.history.as_ref() {
        block = block.title(
            ratatui::text::Line::from(format!(" history @ {} · read-only ", super::history::hms(h.at))).right_aligned(),
        );
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let text = detail::detail_lines(app, item, inner.width);
    let para = Paragraph::new(text).scroll((app.ui.diff_scroll, 0));
    f.render_widget(para, inner);
}
