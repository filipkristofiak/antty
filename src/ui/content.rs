//! Read-only viewer for pinned or historical content. Never opens an editor; `:edit-live` is
//! the explicit way to the live file.

use std::path::PathBuf;
use std::sync::Arc;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph};

use antty::context::{ContentState, ContentUnavailable, EventContext, PathKind};
use antty::git::ContentRef;
use antty::history::{BaseCoverage, OverlayCoverage};
use antty::model::Ts;

use super::compare::{clip, safe};
use super::context_panel::path_lines;
use super::history::stamp;
use super::{AppRef, Mode};

pub enum ContentLoad {
    Loading,
    Ready(Arc<ContentState>),
    Failed(String),
}

pub(crate) struct ContentOrigin {
    pub checkout: String,
    pub revision: ContentRevision,
    pub source: ContentSource,
}

pub(crate) enum ContentRevision {
    Historical { at: Ts, context: EventContext, committed: BaseCoverage, overlay: OverlayCoverage },
    Pinned { label: String, short_oid: String },
}

pub(crate) enum ContentSource {
    Blob,
    Recorded,
    Unavailable,
    Gitlink,
}

impl From<&ContentRef> for ContentSource {
    fn from(content: &ContentRef) -> Self {
        match content {
            ContentRef::GitBlob { .. } => Self::Blob,
            ContentRef::Capture { .. } | ContentRef::Observed { .. } | ContentRef::RecordedText(_) => Self::Recorded,
            ContentRef::Unavailable(_) => Self::Unavailable,
            ContentRef::Gitlink(_) => Self::Gitlink,
        }
    }
}

pub struct ContentView {
    /// Checkout root whose live counterpart `:edit-live` may open.
    pub root: usize,
    pub rel: PathBuf,
    pub kind: PathKind,
    /// `<path> @ [<checkout>] <revision> <short commit>`; the checkout only when there are several.
    pub title: String,
    pub load: ContentLoad,
    pub(crate) origin: ContentOrigin,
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
            (ContentState::Unavailable(why), _) => say(unavailable(*why)),
        },
    }
}

fn unavailable(why: ContentUnavailable) -> &'static str {
    match why {
        ContentUnavailable::Binary => "Binary content: not shown as text",
        ContentUnavailable::TooLarge => "Larger than 1 MiB: not loaded",
        ContentUnavailable::Unreadable => "Content unreadable",
        ContentUnavailable::Unstable => "Content changed while reading",
        ContentUnavailable::NotRegular => "Not a regular file",
        ContentUnavailable::NotCaptured => "Content not captured",
    }
}

pub(super) fn context_lines(app: &AppRef, width: usize) -> Vec<String> {
    let Some(view) = &app.ui.content else { return vec!["No file open".into()] };
    view_context_lines(view, width)
}

fn view_context_lines(view: &ContentView, width: usize) -> Vec<String> {
    let mut lines = vec![safe(&view.origin.checkout)];
    match &view.origin.revision {
        ContentRevision::Historical { at, .. } => lines.push(stamp(*at)),
        ContentRevision::Pinned { label, short_oid } => {
            let label = safe(label);
            let label = clip(&label, width.saturating_sub(short_oid.len() + 8));
            lines.push(format!("Pinned {label} {short_oid}"));
        }
    }
    path_lines(&mut lines, &view.rel, width);

    let source = match view.origin.source {
        ContentSource::Blob => "Committed blob",
        ContentSource::Recorded => "Recorded bytes",
        ContentSource::Unavailable => "Capture",
        ContentSource::Gitlink => "Gitlink",
    };
    let (status, reason) = match (&view.load, view.kind) {
        (_, PathKind::Directory | PathKind::Gitlink) => ("no file content", None),
        (ContentLoad::Loading, _) => ("loading", None),
        (ContentLoad::Failed(why), _) => ("failed", Some(safe(why))),
        (ContentLoad::Ready(state), _) => match state.as_ref() {
            ContentState::Text(text) if text.is_empty() => ("empty", None),
            ContentState::Text(_) => ("available", None),
            ContentState::Absent => ("absent", None),
            ContentState::Unavailable(why) => ("unavailable", Some(unavailable(*why).into())),
        },
    };
    lines.push(format!("{source} · {status}"));
    lines.extend(reason);
    if let ContentRevision::Historical { context, committed, overlay, .. } = &view.origin.revision {
        lines.push(
            match context {
                EventContext::Observed(_) => "Observed checkout context",
                EventContext::Uncertain => "Uncertain checkout context",
                EventContext::Unknown => "Unknown checkout context",
            }
            .into(),
        );
        lines.push(
            match committed {
                BaseCoverage::Exact => "Committed tree: exact",
                BaseCoverage::Unavailable => "Committed tree: unavailable",
            }
            .into(),
        );
        lines.push(
            match overlay {
                OverlayCoverage::Partial => "Local edits: partly recorded",
                OverlayCoverage::Unknown => "Local edits: unknown",
            }
            .into(),
        );
    }
    for line in &mut lines {
        line.truncate(clip(line, width).len());
    }
    lines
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

#[cfg(test)]
mod tests {
    use super::*;

    fn viewer(revision: ContentRevision, source: ContentSource, load: ContentLoad) -> ContentView {
        ContentView {
            root: 0,
            rel: "src/auth.rs".into(),
            kind: PathKind::Regular,
            title: "unused body title".into(),
            load,
            origin: ContentOrigin { checkout: "auth-checkout".into(), revision, source },
            scroll: 0,
            back: Mode::Normal,
        }
    }

    #[test]
    fn historical_content_reports_opening_instant_and_coverage() {
        let at = chrono::DateTime::from_timestamp(1_767_262_440, 0).unwrap();
        let view = viewer(
            ContentRevision::Historical {
                at,
                context: EventContext::Uncertain,
                committed: BaseCoverage::Unavailable,
                overlay: OverlayCoverage::Partial,
            },
            ContentSource::Recorded,
            ContentLoad::Ready(Arc::new(ContentState::Text("private file contents".into()))),
        );
        let panel = view_context_lines(&view, 32).join("\n");
        for expected in [
            "auth-checkout",
            "src/auth.rs",
            &stamp(at),
            "Recorded bytes · available",
            "Uncertain checkout context",
            "Committed tree: unavailable",
            "Local edits: partly recorded",
        ] {
            assert!(panel.contains(expected), "{panel}");
        }
        assert!(!panel.contains("private file contents"));
    }

    #[test]
    fn pinned_content_distinguishes_loading_failure_unavailability_and_empty() {
        let mut view = viewer(
            ContentRevision::Pinned { label: "main".into(), short_oid: "012abcd".into() },
            ContentSource::Blob,
            ContentLoad::Loading,
        );
        let panel = |view: &ContentView| view_context_lines(view, 32).join("\n");
        assert!(panel(&view).contains("Pinned main 012abcd"));
        assert!(panel(&view).contains("Committed blob · loading"));
        view.load = ContentLoad::Failed("Git queries unavailable".into());
        assert!(panel(&view).contains("Committed blob · failed\nGit queries unavailable"));
        view.load = ContentLoad::Ready(Arc::new(ContentState::Unavailable(ContentUnavailable::Binary)));
        assert!(panel(&view).contains("Committed blob · unavailable"));
        view.load = ContentLoad::Ready(Arc::new(ContentState::Text("".into())));
        assert!(panel(&view).contains("Committed blob · empty"));
    }
}
