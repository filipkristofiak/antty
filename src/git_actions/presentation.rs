use antty::git::{ActionCommit, ActionRef, ActionSide};
use antty::tui;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::presets::{self, Endpoint};
use super::revisions::{GraphRow, Read};
use super::*;

pub(crate) struct DraftView {
    pub title: &'static str,
    pub headings: Vec<Line<'static>>,
    pub footers: Vec<Line<'static>>,
    pub len: usize,
    pub selected: usize,
    pub native_rows: Option<Vec<Line<'static>>>,
    pub marked: [Option<Oid>; 2],
}

impl DraftView {
    pub(crate) fn heading_count(&self, room: usize) -> usize {
        self.headings.len().min(room.saturating_sub(2) / 2)
    }

    pub(crate) fn footer_cap(&self, room: usize) -> usize {
        room.saturating_sub(self.heading_count(room) + 1).min((room / 3).max(1))
    }
}

pub(crate) struct DisplayRow {
    pub text: Line<'static>,
    pub connector: Option<String>,
}

impl DisplayRow {
    fn simple(text: impl Into<String>) -> Self {
        Self { text: Line::from(text.into()), connector: None }
    }
}

/// `refs/heads/x` → `x`; other refs stay whole.
fn short_ref(full_ref: &str) -> &str {
    full_ref.strip_prefix("refs/heads/").unwrap_or(full_ref)
}

/// `text` with the first whole-word occurrence of `name` drawn in `hue`.
fn painted(text: String, name: &str, hue: Option<Color>) -> Vec<Span<'static>> {
    let found = hue.filter(|_| !name.is_empty()).and_then(|hue| {
        text.match_indices(name)
            .find(|&(i, _)| {
                text[..i].chars().next_back().is_none_or(|c| c == ' ')
                    && text[i + name.len()..].chars().next().is_none_or(|c| c == ' ')
            })
            .map(|(i, _)| (i, hue))
    });
    match found {
        Some((i, hue)) => vec![
            Span::raw(text[..i].to_owned()),
            Span::styled(text[i..i + name.len()].to_owned(), Style::default().fg(hue)),
            Span::raw(text[i + name.len()..].to_owned()),
        ],
        None => vec![Span::raw(text)],
    }
}

fn line(mut spans: Vec<Span<'static>>, prefix: &'static str) -> Line<'static> {
    spans.insert(0, Span::raw(prefix));
    Line::from(spans)
}

/// The first hint that fits; all variants retain the key for leaving the current page or editor.
fn fit_hint(options: &[&'static str], width: usize, prefix: &str) -> Line<'static> {
    let remaining = width.saturating_sub(prefix.width());
    let hint = options.iter().copied().find(|hint| hint.width() <= remaining).unwrap_or(options[options.len() - 1]);
    if prefix.is_empty() { Line::from(hint) } else { Line::from(format!("{prefix}{hint}")) }
}

fn revision_identity(text: &str, width: usize, style: Style, footers: &mut Vec<Line<'static>>, max_rows: usize) {
    let text = tui::fit_middle(text, width * max_rows);
    let mut start = 0;
    let mut used = 0;
    let mut rows = 1;
    for (i, grapheme) in text.grapheme_indices(true) {
        let cells = grapheme.width();
        if used + cells > width && i > start {
            footers.push(Line::from(Span::styled(tui::fit_head(&text[start..i], width).into_owned(), style)));
            start = i;
            used = 0;
            rows += 1;
            if rows == max_rows {
                break;
            }
        }
        used += cells;
    }
    // Wide graphemes can leave unused cells at a line break. Keep the OID if that costs space.
    footers.push(Line::from(Span::styled(tui::fit_middle(&text[start..], width).into_owned(), style)));
}

impl GitActions {
    /// The lane colour of `full_ref` in the draft's checkout, when it is a local branch.
    fn hue(&self, app: &ui::AppRef<'_>, full_ref: &str) -> Option<Color> {
        let root = app.model.checkout_root(&self.revisions.as_ref()?.checkout)?;
        ui::gantt_pane::ref_color(app, root, full_ref)
    }

    /// `label @ short-id`, the branch in the label in its lane colour.
    fn pin_spans_fit(&self, app: &ui::AppRef<'_>, pin: &presets::Pin, room: usize) -> Vec<Span<'static>> {
        let label = tui::fit_middle(&pin.label, room.saturating_sub(10)); // " @ " and seven hex digits
        let text = format!("{label} @ {}", &pin.oid.as_str()[..7]);
        match &pin.full_ref {
            Some(full_ref) => painted(text, &action_label(short_ref(full_ref)), self.hue(app, full_ref)),
            None => vec![Span::raw(text)],
        }
    }

    fn endpoint_spans(&self, app: &ui::AppRef<'_>, endpoint: &Option<Endpoint>, room: usize) -> Vec<Span<'static>> {
        match endpoint {
            Some(Endpoint::Commit(pin)) => self.pin_spans_fit(app, pin, room),
            Some(endpoint) => vec![Span::raw(endpoint.display())],
            None => vec![Span::raw("not selected")],
        }
    }

    pub(crate) fn view(&self, app: &ui::AppRef<'_>, width: usize, room: usize) -> DraftView {
        let model = app.model;
        let frame = self.frame();
        let error = frame.load.as_ref().and_then(|load| load.error.as_ref());
        let extra_footers = usize::from(error.is_some()) + usize::from(self.notice.is_some());
        let selected = frame.selected.min(self.len().saturating_sub(1));
        let mut view = DraftView {
            title: "Git actions",
            headings: vec![Line::from(self.source.label.clone())],
            footers: vec![fit_hint(
                &["Enter choose · ↑↓ select · ? help · Esc back", "Enter choose · Esc back"],
                width,
                "",
            )],
            len: self.len().max(1),
            selected,
            native_rows: None,
            marked: [None, None],
        };
        let checkout = self.revisions.as_ref().map(|state| &state.checkout);
        let mut checkout_heading = |root| {
            view.headings[0] = Line::from(format!("Checkout: {} · {}", checkout_label(model, root), self.source.label));
        };
        match &frame.page {
            Page::Menu => {}
            Page::Choices(choices) => {
                view.title = choices.title;
                view.headings.push(Line::from(choices.heading.clone()));
                if choices.rows.iter().any(|row| matches!(row.choice, Choice::Command(_) | Choice::HistoryCursor)) {
                    view.footers[0] = fit_hint(
                        &[
                            "Enter apply · ↑↓ select · : edit command · Esc back",
                            "Enter apply · : edit · Esc back",
                            "Enter apply · Esc back",
                        ],
                        width,
                        "",
                    );
                }
            }
            Page::Context(picker) => {
                let scope = picker.purpose == PickerPurpose::Scope;
                view.title = if scope { "Filter recorded activity" } else { "Choose target checkout" };
                view.headings.push(Line::from(if scope {
                    "Recorded activity across the admitted sessions (not commit reachability)"
                } else {
                    "Apply the app target; the working checkout does not switch"
                }));
                let rows = ui::context::rows(model, picker, &app.spec.activity);
                view.len = rows.len();
                view.selected = picker.selected.min(view.len.saturating_sub(1));
                view.native_rows = Some(
                    rows.iter()
                        .map(|row| {
                            let applied = ui::context::is_applied(
                                model,
                                picker.purpose,
                                &row.entry,
                                &app.spec.activity,
                                app.target,
                            );
                            let mut spans = ui::context::label_spans(app, row);
                            if applied {
                                spans.push(Span::raw(if scope { " · applied" } else { " · current target" }));
                            }
                            if let Some(n) = row.count {
                                spans.push(Span::raw(format!(" · {n} events")));
                            }
                            Line::from(spans)
                        })
                        .collect(),
                );
                let hints: &[_] = if scope {
                    &[
                        "Enter apply · ↑↓ select · Space expand · Esc back",
                        "Enter apply · Space expand · Esc back",
                        "Enter apply · Esc back",
                    ]
                } else {
                    &["Enter apply · ↑↓ select · Esc back", "Enter apply · Esc back"]
                };
                view.footers[0] = fit_hint(hints, width, "");
            }
            Page::Loading => {
                if let Some(Load { request: Read::Refs { checkout, .. }, .. }) = &frame.load {
                    checkout_heading(checkout);
                }
                view.title = "Local Git revisions";
                view.footers[0] = fit_hint(&["Enter retry · Esc back"], width, "");
            }
            Page::Revisions(list) => {
                if let Some(root) = checkout {
                    checkout_heading(root);
                }
                view.title = list.usage.title();
                view.headings.push(Line::from(if list.filter.is_empty() && !list.typing {
                    "Local refs and saved revisions".into()
                } else {
                    format!("Filter: /{}{}", list.filter, if list.typing { "▏" } else { "" })
                }));
                let hints: &[_] = if list.typing {
                    &["Type filter · Enter finish · Esc stop editing", "Enter finish · Esc stop"]
                } else {
                    &[
                        "Enter choose · ↑↓ select · → earlier commits · / filter · Esc back",
                        "Enter choose · → earlier · / filter · Esc back",
                        "Enter choose · Esc back",
                    ]
                };
                view.footers[0] = fit_hint(hints, width, "");
                let identity_rows = view.footer_cap(room).saturating_sub(view.footers.len() + extra_footers).min(3);
                if identity_rows > 0
                    && let Some(pin) = list.pin(selected)
                {
                    let name = action_label(pin.full_ref.as_deref().unwrap_or(&pin.label));
                    let text = format!("{name} @ {}", &pin.oid.as_str()[..7]);
                    let style = pin
                        .full_ref
                        .as_deref()
                        .and_then(|r| self.hue(app, r))
                        .map_or_else(Style::default, |hue| Style::default().fg(hue));
                    revision_identity(&text, width, style, &mut view.footers, identity_rows);
                }
            }
            Page::Walk(walk) => {
                if let Some(root) = checkout {
                    checkout_heading(root);
                }
                view.title = "Browse earlier commits";
                view.headings.push(Line::from(self.pin_spans_fit(app, &walk.anchor, width)));
                let more = selected == walk.range.rows.len() && walk.range.next_skip.is_some();
                view.footers[0] = fit_hint(
                    &[" · ↑↓ select · Esc back", " · Esc back"],
                    width,
                    if more { "Enter load more" } else { "Enter use revision" },
                );
                if let Some(commit) = walk.range.rows.get(selected).map(|row| &row.commit) {
                    view.footers.push(self.commit_detail(app, commit));
                }
            }
            Page::Graph => {
                if let Some(root) = checkout {
                    checkout_heading(root);
                }
                let graph = self.graph();
                let state = self.revisions.as_ref().unwrap();
                let tree = graph.usage == RevisionUse::Tree;
                let [from, to] = graph.endpoints(self.source.historical, state.head.as_ref());
                view.marked = [&from, &to].map(|endpoint| match endpoint {
                    Some(Endpoint::Commit(pin)) => Some(pin.oid.clone()),
                    _ => None,
                });
                if tree {
                    view.title = "Browse files at a revision";
                    let prefix = "Use for FILES: ";
                    view.headings.push(line(self.endpoint_spans(app, &to, width.saturating_sub(prefix.len())), prefix));
                    if self.source.historical {
                        view.headings.push(Line::from("Leaves recorded history"));
                    }
                } else {
                    view.title = "Review branch changes";
                    let custom = graph.custom();
                    let subject_is_to =
                        !custom && matches!(&to, Some(Endpoint::Commit(pin)) if pin.oid == graph.subject.oid);
                    let (from_prefix, to_prefix, subject_cue) = ("FROM: ", "TO: ", " · r subject");
                    view.headings.push(line(
                        self.endpoint_spans(app, &from, width.saturating_sub(from_prefix.len())),
                        from_prefix,
                    ));
                    let to_room =
                        width.saturating_sub(to_prefix.len() + if subject_is_to { subject_cue.width() } else { 0 });
                    let mut to_spans = self.endpoint_spans(app, &to, to_room);
                    if subject_is_to {
                        to_spans.push(Span::raw(subject_cue));
                    }
                    view.headings.push(line(to_spans, to_prefix));
                    view.headings.push(Line::from(if custom {
                        "Custom endpoints · m resets to a question"
                    } else {
                        graph.question.label()
                    }));
                    let base_prefix = "Base: ";
                    let base = match &graph.base {
                        Some(pin) => {
                            let mut spans = self.pin_spans_fit(app, pin, width.saturating_sub(base_prefix.len()));
                            spans.push(Span::raw(format!(" · {}", action_label(&graph.base_reason))));
                            spans
                        }
                        None => vec![Span::raw("choose a base (b)")],
                    };
                    view.headings.push(line(base, base_prefix));
                    if !subject_is_to {
                        let prefix = "r subject: ";
                        view.headings.push(line(
                            self.pin_spans_fit(app, &graph.subject, width.saturating_sub(prefix.len())),
                            prefix,
                        ));
                    }
                }
                let run = match graph.row(selected) {
                    Some(GraphRow::More) => "Enter load more",
                    Some(GraphRow::Other) => "Enter browse",
                    _ if tree => "Enter use for FILES",
                    _ => "Enter compare",
                };
                let hints: &[_] = if tree {
                    &[
                        " · ↑↓ select · t pin · r revision · : edit · Esc back",
                        " · t pin · r revision · : edit · Esc back",
                        " · t pin · r rev · : edit · Esc back",
                        " · t · r · : · Esc back",
                        " · Esc back",
                    ]
                } else {
                    &[
                        " · ↑↓ select · f/t endpoints · b base · m comparison · : edit command · Esc back",
                        " · ↑↓ select · f/t pin · b base · m mode · : edit · Esc back",
                        " · f/t pin · b base · m mode · : edit · Esc back",
                        " · f/t · b base · m mode · : edit · Esc back",
                        " · f/t · b · m · : · Esc back",
                        " · Esc back",
                    ]
                };
                view.footers[0] = fit_hint(hints, width, run);
                if let Some(why) = (!tree)
                    .then(|| graph.disabled(graph.question, self.source.historical, state.head.as_ref()))
                    .flatten()
                {
                    view.footers.push(Line::from(why));
                }
                if let Some(preview) = self.graph_command(true).map(|(command, _)| command) {
                    view.footers.push(Line::from(format!(":{preview}")));
                }
                if let Some(commit) = graph.commit(selected) {
                    view.footers.push(self.commit_detail(app, commit));
                }
                if let Some(cut) = graph.range.cut() {
                    view.footers.push(Line::from(cut));
                }
            }
        }
        if let Some(error) = error {
            view.footers.insert(0, Line::from(format!("R Retry · Esc back · {error}")));
        }
        if let Some(notice) = &self.notice {
            view.footers.insert(0, Line::from(notice.clone()));
        }
        view
    }

    pub(crate) fn has_connector(&self, row: usize, wide: bool) -> bool {
        let lanes = if wide { 8 } else { 4 };
        match &self.frame().page {
            Page::Walk(walk) => walk.range.rows.get(row).is_some_and(|c| c.has_connector(lanes)),
            Page::Graph => match self.graph().row(row) {
                Some(GraphRow::Commit(i)) => self.graph().range.rows[i].has_connector(lanes),
                _ => false,
            },
            _ => false,
        }
    }

    pub(crate) fn display_row(
        &self,
        app: &ui::AppRef<'_>,
        row: usize,
        context_visible: bool,
        wide: bool,
        width: usize,
        marked: &[Option<Oid>; 2],
    ) -> DisplayRow {
        let lanes = if wide { 8 } else { 4 };
        let commit = |rail: String, c: &ActionCommit, from, to, shared| {
            let mut spans = vec![Span::raw(rail)];
            spans.extend(self.commit_line(app, c, from, to, shared, wide));
            Line::from(spans)
        };
        match &self.frame().page {
            Page::Menu => {
                let action = self.menu[row];
                let text = action.label(context_visible);
                if action == Action::TreeWork && self.source.historical {
                    DisplayRow::simple(format!("{text} · Leaves recorded history"))
                } else {
                    DisplayRow::simple(text)
                }
            }
            Page::Context(_) => unreachable!("native picker rows are rendered from the current view"),
            Page::Choices(choices) => choices.rows.get(row).map_or_else(
                || DisplayRow::simple("No choices available"),
                |item| {
                    let label = match item.disabled {
                        Some(why) => format!("{} · {why}", item.label),
                        None => item.label.clone(),
                    };
                    let spans = match &item.branch {
                        Some((checkout, full_ref)) => {
                            let hue = app
                                .model
                                .checkout_root(checkout)
                                .and_then(|root| ui::gantt_pane::ref_color(app, root, full_ref));
                            painted(label, &action_label(short_ref(full_ref)), hue)
                        }
                        None => vec![Span::raw(label)],
                    };
                    DisplayRow { text: Line::from(spans), connector: None }
                },
            ),
            Page::Loading => {
                DisplayRow::simple(if self.frame().load.as_ref().is_some_and(|load| load.error.is_some()) {
                    "Retry discovery (Enter)"
                } else {
                    "Reading HEAD and local refs…"
                })
            }
            Page::Revisions(list) => list.pin(row).map_or_else(
                || DisplayRow::simple("No matching commit revisions"),
                |pin| {
                    let label = tui::fit_middle(&pin.label, width.saturating_sub(2 + 7 + 2));
                    let style = pin
                        .full_ref
                        .as_deref()
                        .filter(|reference| label == short_ref(reference))
                        .and_then(|reference| self.hue(app, reference))
                        .map_or_else(Style::default, |hue| Style::default().fg(hue));
                    let spans = vec![
                        Span::raw(format!("{}  ", &pin.oid.as_str()[..7])),
                        Span::styled(label.into_owned(), style),
                    ];
                    DisplayRow { text: Line::from(spans), connector: None }
                },
            ),
            Page::Walk(walk) => match walk.range.rows.get(row) {
                Some(c) => DisplayRow {
                    text: commit(format!("{}  ", c.rail(lanes)), &c.commit, false, false, false),
                    connector: c.connector(lanes),
                },
                None if walk.range.next_skip.is_some() => DisplayRow::simple("More commits… · page boundary"),
                _ => DisplayRow::simple("Reading commit ancestry…"),
            },
            Page::Graph => {
                let graph = self.graph();
                let marks = |c: &ActionCommit| marked.each_ref().map(|oid| oid.as_ref() == Some(&c.oid));
                match graph.row(row) {
                    Some(GraphRow::Commit(i)) => {
                        let c = &graph.range.rows[i];
                        let [from, to] = marks(&c.commit);
                        DisplayRow {
                            text: commit(format!("{}  ", c.rail(lanes)), &c.commit, from, to, false),
                            connector: c.connector(lanes),
                        }
                    }
                    Some(GraphRow::Summary(i)) => {
                        let c = &graph.range.summaries[i];
                        let [from, to] = marks(c);
                        let shared = graph.range.common_bases.contains(&c.oid);
                        DisplayRow { text: commit(String::new(), c, from, to, shared), connector: None }
                    }
                    Some(GraphRow::More) => DisplayRow::simple("More commits… · page boundary"),
                    Some(GraphRow::Other)
                        if self.frame().load.as_ref().is_some_and(|load| load.pending.is_some()) && !graph.loaded =>
                    {
                        DisplayRow::simple("Other revision… · reading commit ancestry")
                    }
                    _ => DisplayRow::simple("Other revision…"),
                }
            }
        }
    }

    fn commit_line(
        &self,
        app: &ui::AppRef<'_>,
        c: &ActionCommit,
        from: bool,
        to: bool,
        shared: bool,
        wide: bool,
    ) -> Vec<Span<'static>> {
        let marks = match (from, to) {
            (true, true) => "FROM TO ",
            (true, false) => "FROM ",
            (false, true) => "TO ",
            _ => "",
        };
        let side = match c.side {
            ActionSide::Base => "< ",
            ActionSide::Tip => "> ",
            ActionSide::Ancestry => "",
        };
        let subject = if c.subject.is_empty() { "(no subject)" } else { &c.subject };
        let mut row = format!("{marks}{side}{subject} · {}", &c.oid.as_str()[..7]);
        if shared {
            row.push_str(" · shared boundary");
        }
        let mut spans = vec![Span::raw(row)];
        if wide {
            self.decorate(app, &mut spans, &c.oid);
        }
        spans
    }

    /// ` · main · side`: the refs pointing at `oid`, local branches in their lane colours.
    fn decorate(&self, app: &ui::AppRef<'_>, spans: &mut Vec<Span<'static>>, oid: &Oid) {
        let Some(state) = &self.revisions else { return };
        let mut refs = state.decorations(oid);
        for reference in refs.by_ref().take(3) {
            let ActionRef { full_ref, display, .. } = reference;
            spans.push(Span::raw(" · "));
            let style = self.hue(app, full_ref).map_or_else(Style::default, |hue| Style::default().fg(hue));
            spans.push(Span::styled(display.clone(), style));
        }
        if refs.next().is_some() {
            spans.push(Span::raw(" · …"));
        }
    }

    fn commit_detail(&self, app: &ui::AppRef<'_>, c: &ActionCommit) -> Line<'static> {
        let date = c
            .committed
            .map_or_else(|| "Committer date unavailable".into(), |at| at.format("%Y-%m-%d %H:%M:%S %:z").to_string());
        let mut spans = vec![Span::raw(date)];
        self.decorate(app, &mut spans, &c.oid);
        Line::from(spans)
    }

    pub(super) fn graph_command(&self, short: bool) -> Option<(String, Vec<String>)> {
        let state = self.revisions.as_ref()?;
        let graph = state.graph.as_ref()?;
        let endpoints = graph.endpoints(self.source.historical, state.head.as_ref());
        if graph.usage == RevisionUse::Tree {
            let Some(Endpoint::Commit(pin)) = &endpoints[1] else { return None };
            return Some((
                if short {
                    format!("tree ref {}…", &pin.oid.as_str()[..7])
                } else {
                    format!("tree ref {}", pin.oid.as_str())
                },
                vec![pin.display()],
            ));
        }
        let text = presets::compare_text(&endpoints, short)?;
        Some((text, endpoints.iter().flatten().map(Endpoint::display).collect()))
    }
}
