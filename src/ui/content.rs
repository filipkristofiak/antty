//! Read-only viewer for pinned (committed) content. Never opens an editor; `:edit-live` is
//! the explicit way to the live file.

use std::path::PathBuf;
use std::sync::Arc;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph};

use antty::context::{ContentState, ContentUnavailable, PathKind};

use super::{AppRef, Mode};

pub enum ContentLoad {
    Loading,
    Ready(Arc<ContentState>),
    Failed(String),
}

pub struct ContentView {
    /// Checkout root whose live counterpart `:edit-live` may open.
    pub root: usize,
    pub rel: PathBuf,
    pub kind: PathKind,
    /// `<path> @ [<checkout>] <revision> <short commit>`; the checkout only when there are several.
    pub title: String,
    pub load: ContentLoad,
    pub scroll: u16,
    /// View to return to on `q`/Esc.
    pub back: Mode,
}

pub fn lines(view: &ContentView) -> Vec<Line<'static>> {
    let say = |s: &str| vec![Line::from(s.to_owned())];
    match (&view.load, view.kind) {
        (_, PathKind::Directory) => say("Directory: no file content"),
        (_, PathKind::Gitlink) => say("Gitlink (submodule commit): no file content"),
        (ContentLoad::Loading, _) => say("Loading committed content…"),
        (ContentLoad::Failed(why), _) => say(&format!("Content unavailable: {why}")),
        (ContentLoad::Ready(state), kind) => match (state.as_ref(), kind) {
            (ContentState::Text(text), PathKind::Symlink) => say(&format!("Symlink → {text}")),
            (ContentState::Text(text), _) if text.is_empty() => say("(empty file)"),
            (ContentState::Text(text), _) => text.lines().map(|l| Line::from(l.to_owned())).collect(),
            (ContentState::Absent, _) => say("Absent in this tree"),
            (ContentState::Unavailable(why), _) => say(match why {
                ContentUnavailable::Binary => "Binary content: not shown as text",
                ContentUnavailable::TooLarge => "Larger than 1 MiB: not loaded",
                ContentUnavailable::Unreadable => "Content unreadable",
                ContentUnavailable::Unstable => "Content changed while reading",
                ContentUnavailable::NotRegular => "Not a regular file",
                ContentUnavailable::NotCaptured => "Content not captured",
            }),
        },
    }
}

pub fn render(f: &mut Frame, area: Rect, app: &AppRef) {
    let Some(view) = &app.ui.content else { return };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" READ ONLY · {} ", view.title))
        .title_bottom(" q back · j/k scroll · Ctrl-d/u page · :edit-live opens the live file ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    f.render_widget(Paragraph::new(lines(view)).scroll((view.scroll, 0)), inner);
}
