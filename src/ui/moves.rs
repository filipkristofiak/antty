//! An explicit path chain through observed moves or comparison candidates.

use antty::context::{EventContext, HeadState};
use antty::model::{Model, Scope};
use antty::moves::{self, Direction, FileTarget, MoveChain, MoveLink, MoveProvenance};
use antty::projection::{ActivityProjection, ActivityScope};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};

use super::compare::{path_name, safe, selection};
use super::{AppRef, Mode};

pub struct MovesView {
    pub chain: MoveChain,
    pub selected: usize,
    pub history_scroll: usize,
    pub history_focus: bool,
    pub back: Mode,
    pub links: Vec<MoveLink>,
    pub history: Vec<usize>,
    revision: u64,
}

impl MovesView {
    pub fn new(start: FileTarget, back: Mode) -> Self {
        Self {
            chain: MoveChain::new(start),
            selected: 0,
            history_scroll: 0,
            history_focus: false,
            back,
            links: Vec::new(),
            history: Vec::new(),
            revision: 0,
        }
    }

    pub fn reset_cursor(&mut self) {
        self.selected = 0;
        self.history_scroll = 0;
        self.history_focus = false;
    }

    pub fn refresh(&mut self, model: &Model, projection: &ActivityProjection, git_links: &[MoveLink]) {
        let end = self.chain.end();
        self.links = moves::recorded_links(model)
            .into_iter()
            .chain(git_links.iter().cloned())
            .filter(|link| link.from == *end || link.to == *end)
            .collect();
        self.links.sort_by_key(|link| (matches!(link.provenance, MoveProvenance::Git { .. }), link.at));
        self.history = moves::chain_events(model, projection, &self.chain);
        self.revision = model.revision;
        self.selected = self.selected.min(self.links.len().saturating_sub(1));
        self.history_scroll = self.history_scroll.min(self.history.len().saturating_sub(1));
    }

    fn history(&self, model: &Model) -> &[usize] {
        if self.revision == model.revision { &self.history } else { &[] }
    }
}

pub fn in_scope(model: &Model, scope: &ActivityScope, link: &MoveLink) -> bool {
    if *scope == ActivityScope::All {
        return true;
    }
    if let MoveProvenance::Git { a, b, .. } = &link.provenance {
        let Scope::Project(root) = link.from.scope else { return false };
        model.context_history.contexts.values().any(|c| {
            model.checkout_root(&c.checkout) == Some(root)
                && matches!(&c.head, HeadState::Symbolic { commit: Some(head), .. } | HeadState::Detached(head) if head == a || head == b)
                && scope.admits(model, EventContext::Observed(c.id))
        })
    } else {
        scope.admits(model, link.context)
    }
}

fn target(model: &Model, target: &FileTarget) -> String {
    match target.scope {
        Scope::Project(i) => format!("{}:{}", safe(&model.roots[i].label), path_name(&target.rel)),
        _ => safe(&super::detail::display_scoped(model, target.scope, &target.rel)),
    }
}

fn provenance(link: &MoveLink) -> String {
    match &link.provenance {
        MoveProvenance::Tool { call_id, .. } if call_id.is_empty() => "tool move".into(),
        MoveProvenance::Tool { call_id, .. } => format!("tool {}", safe(call_id)),
        MoveProvenance::Watcher { observer, seq } => format!("watcher {}:{seq}", &observer.simple().to_string()[..8]),
        MoveProvenance::Git { a, b, .. } => format!("{} → {}", &a.as_str()[..7], &b.as_str()[..7]),
    }
}

pub fn render(f: &mut Frame, area: Rect, app: &AppRef) {
    let Some(view) = &app.ui.moves else { return };
    let focus = if view.history_focus {
        "j/k scroll history · Tab links"
    } else if view.links.is_empty() {
        "Tab history"
    } else {
        "Enter follow · Tab history"
    };
    let undo = if view.chain.edges.is_empty() { "" } else { " · Backspace undo edge" };
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Move links ")
        .title_bottom(format!(" {focus}{undo} · q back · ? help "));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let mut breadcrumb = target(app.model, &view.chain.start);
    for (link, direction) in &view.chain.edges {
        // Each hop names the evidence it was followed on: a recorded move is not a Git guess.
        let (edge, next) = match direction {
            Direction::Out => (format!(" ─{}→ ", link.confidence()), &link.to),
            Direction::In => (format!(" ←{}─ ", link.confidence()), &link.from),
        };
        breadcrumb += &edge;
        breadcrumb += &target(app.model, next);
    }
    let mut crumbs = Vec::new();
    super::detail::evidence_line(&mut crumbs, &breadcrumb, inner.width);
    crumbs.truncate(3);
    let [header, caption, links, history_header, history] = Layout::vertical([
        Constraint::Length(1 + crumbs.len() as u16),
        Constraint::Length(1),
        Constraint::Length((inner.height / 2).min(view.links.len().saturating_mul(2).max(2) as u16)),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(inner);
    let mut header_lines = vec![Line::from(format!("Current path: {}", target(app.model, view.chain.end()))).bold()];
    header_lines.extend(crumbs);
    f.render_widget(Paragraph::new(header_lines), header);
    let caption_text = if view.links.iter().any(|link| !in_scope(app.model, &app.spec.activity, link)) {
        "Adjacent links · outside scope? change with :scope"
    } else {
        "Adjacent links · choose an edge; paths keep their own history"
    };
    f.render_widget(Paragraph::new(caption_text), caption);
    if view.links.is_empty() {
        f.render_widget(Paragraph::new("No recorded move links at this path"), links);
    } else {
        let list = view.links.iter().map(|link| {
            let direction = if link.from == *view.chain.end() { Direction::Out } else { Direction::In };
            let (arrow, other) = match direction {
                Direction::Out => ("→", &link.to),
                Direction::In => ("←", &link.from),
            };
            let context = if !in_scope(app.model, &app.spec.activity, link) { " · outside scope" } else { "" };
            ListItem::new(vec![
                Line::from(format!("{arrow} {}{context}", target(app.model, other))),
                Line::from(format!(
                    "  {} · {} · {}",
                    provenance(link),
                    link.confidence(),
                    match link.provenance {
                        MoveProvenance::Git { .. } => "from :compare".to_string(),
                        _ => link.at.with_timezone(&chrono::Local).format("%H:%M:%S").to_string(),
                    }
                )),
            ])
        });
        let selected = (!view.history_focus).then_some(view.selected);
        let offset = (view.selected + 1).saturating_sub(usize::from(links.height / 2).max(1));
        let mut list_state = ListState::default().with_selected(selected).with_offset(offset);
        f.render_stateful_widget(List::new(list).highlight_style(selection()), links, &mut list_state);
    }
    let events = view.history(app.model);
    f.render_widget(
        Paragraph::new(
            Line::from(format!(
                "{}Recorded history on this chain · {} events in scope",
                if view.history_focus { "> " } else { "" },
                events.len()
            ))
            .bold(),
        ),
        history_header,
    );
    if events.is_empty() {
        f.render_widget(Paragraph::new("No recorded activity in this scope"), history);
    } else {
        let entries = events.iter().skip(view.history_scroll).take(usize::from(history.height)).map(|&i| {
            let event = &app.model.events[i];
            ListItem::new(format!(
                "{}  {}  {}  {}",
                event.start.with_timezone(&chrono::Local).format("%H:%M:%S"),
                super::detail::event_kind_label(event),
                safe(super::detail::author_label(app.model, event)),
                safe(&super::detail::display_target(app.model, event))
            ))
        });
        f.render_widget(List::new(entries), history);
    }
}
