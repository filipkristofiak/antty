use antty::git::{ActionCommit, ActionSide};

use super::presets::{self, Endpoint};
use super::revisions::{GraphRow, Read};
use super::*;

pub(crate) struct DraftView {
    pub title: &'static str,
    pub headings: Vec<String>,
    pub footers: Vec<String>,
    pub len: usize,
    pub selected: usize,
    pub native_rows: Option<Vec<String>>,
    pub marked: [Option<Oid>; 2],
}

pub(crate) struct DisplayRow {
    pub text: String,
    pub connector: Option<String>,
}

impl DisplayRow {
    fn simple(text: impl Into<String>) -> Self {
        Self { text: text.into(), connector: None }
    }
}

impl GitActions {
    pub(crate) fn view(&self, app: &ui::AppRef<'_>, wide: bool) -> DraftView {
        let model = app.model;
        let frame = self.frame();
        let selected = frame.selected.min(self.len().saturating_sub(1));
        let mut view = DraftView {
            title: "Git actions",
            headings: vec![self.source.label.clone()],
            footers: vec!["Enter choose · ↑↓ select · ? help · Esc back".into()],
            len: self.len().max(1),
            selected,
            native_rows: None,
            marked: [None, None],
        };
        let checkout = self.revisions.as_ref().map(|state| &state.checkout);
        let mut checkout_heading = |root| {
            view.headings[0] = format!("Checkout: {} · {}", checkout_label(model, root), self.source.label);
        };
        match &frame.page {
            Page::Menu => {}
            Page::Choices(choices) => {
                view.title = choices.title;
                view.headings.push(choices.heading.clone());
                if choices.rows.iter().any(|row| matches!(row.choice, Choice::Command(_) | Choice::HistoryCursor)) {
                    view.footers[0] = "Enter apply · ↑↓ select · : edit command · Esc back".into();
                }
            }
            Page::Context(picker) => {
                let scope = picker.purpose == PickerPurpose::Scope;
                view.title = if scope { "Filter recorded activity" } else { "Choose target checkout" };
                view.headings.push(
                    if scope {
                        "Recorded activity across the admitted sessions (not commit reachability)"
                    } else {
                        "Apply the app target; the working checkout does not switch"
                    }
                    .into(),
                );
                let rows = ui::context::rows(model, picker, &app.spec.activity);
                view.len = rows.len();
                view.selected = picker.selected.min(view.len.saturating_sub(1));
                view.native_rows = Some(
                    rows.into_iter()
                        .map(|row| {
                            let applied = ui::context::is_applied(
                                model,
                                picker.purpose,
                                &row.entry,
                                &app.spec.activity,
                                app.target,
                            );
                            let marker = if !applied {
                                ""
                            } else if scope {
                                " · applied"
                            } else {
                                " · current target"
                            };
                            let count = row.count.map_or_else(String::new, |n| format!(" · {n} events"));
                            format!("{}{}{marker}{count}", "  ".repeat(row.depth), action_label(&row.label))
                        })
                        .collect(),
                );
                view.footers[0] = if scope {
                    "Enter apply · ↑↓ select · Space expand · Esc back"
                } else {
                    "Enter apply · ↑↓ select · Esc back"
                }
                .into();
            }
            Page::Loading => {
                if let Some(Load { request: Read::Refs { checkout, .. }, .. }) = &frame.load {
                    checkout_heading(checkout);
                }
                view.title = "Local Git revisions";
                view.footers[0] = "Enter retry · Esc back".into();
            }
            Page::Revisions(list) => {
                if let Some(root) = checkout {
                    checkout_heading(root);
                }
                view.title = list.usage.title();
                view.headings.push(if list.filter.is_empty() && !list.typing {
                    "Local refs and saved revisions".into()
                } else {
                    format!("Filter: /{}{}", list.filter, if list.typing { "▏" } else { "" })
                });
                view.footers[0] = if list.typing {
                    "Type filter · Enter finish · Esc stop editing"
                } else {
                    "Enter choose · ↑↓ select · → earlier commits · / filter · Esc back"
                }
                .into();
            }
            Page::Walk(walk) => {
                if let Some(root) = checkout {
                    checkout_heading(root);
                }
                view.title = "Browse earlier commits";
                view.headings.push(walk.anchor.display());
                let more = selected == walk.range.rows.len() && walk.range.next_skip.is_some();
                view.footers[0] =
                    format!("Enter {} · ↑↓ select · Esc back", if more { "load more" } else { "use revision" });
                if let Some(commit) = walk.range.rows.get(selected).map(|row| &row.commit) {
                    view.footers.push(self.commit_detail(commit));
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
                let endpoint = |endpoint: &Option<Endpoint>| {
                    endpoint.as_ref().map_or_else(|| "not selected".into(), Endpoint::display)
                };
                if tree {
                    view.title = "Browse files at a revision";
                    view.headings.push(format!("Use for FILES: {}", endpoint(&to)));
                    if self.source.historical {
                        view.headings.push("Leaves recorded history".into());
                    }
                } else {
                    view.title = "Review branch changes";
                    view.headings.push(graph.question.label().into());
                    let base = graph.base.as_ref().map_or_else(
                        || "choose a base (b)".into(),
                        |pin| format!("{} · {}", pin.display(), action_label(&graph.base_reason)),
                    );
                    view.headings.push(format!("Base: {base}"));
                    view.headings.push(format!("FROM: {}", endpoint(&from)));
                    view.headings.push(format!("TO: {}", endpoint(&to)));
                    view.headings.push(format!("r subject: {}", graph.subject.display()));
                }
                let run = match graph.row(selected) {
                    Some(GraphRow::More) => "Enter load more",
                    Some(GraphRow::Other) => "Enter browse",
                    _ if tree => "Enter use for FILES",
                    _ => "Enter compare",
                };
                view.footers[0] = if tree {
                    format!("{run} · ↑↓ select · t pin · r revision · : edit · Esc back")
                } else if wide {
                    format!("{run} · ↑↓ select · f/t endpoints · b base · m comparison · : edit command · Esc back")
                } else {
                    format!("{run} · ↑↓ select · f/t pin · b base · m mode · : edit · Esc back")
                };
                if let Some(why) = (!tree)
                    .then(|| graph.disabled(graph.question, self.source.historical, state.head.as_ref()))
                    .flatten()
                {
                    view.footers.push(why.into());
                }
                if let Some(preview) = self.graph_command(true).map(|(command, _)| command) {
                    view.footers.push(format!(":{preview}"));
                }
                if let Some(commit) = graph.commit(selected) {
                    view.footers.push(self.commit_detail(commit));
                }
                if let Some(cut) = graph.range.cut() {
                    view.footers.push(cut);
                }
            }
        }
        if let Some(error) = frame.load.as_ref().and_then(|load| load.error.as_ref()) {
            view.footers.insert(0, format!("R Retry · Esc back · {error}"));
        }
        if let Some(notice) = &self.notice {
            view.footers.insert(0, notice.clone());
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
        row: usize,
        context_visible: bool,
        wide: bool,
        marked: &[Option<Oid>; 2],
    ) -> DisplayRow {
        let lanes = if wide { 8 } else { 4 };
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
                    if let Some(why) = item.disabled {
                        DisplayRow::simple(format!("{} · {why}", item.label))
                    } else {
                        DisplayRow::simple(item.label.as_str())
                    }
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
                    let mut text = pin.display();
                    if let Some(reference) = &pin.full_ref {
                        text.push_str(" · ");
                        text.push_str(&action_label(reference));
                    }
                    DisplayRow::simple(text)
                },
            ),
            Page::Walk(walk) => match walk.range.rows.get(row) {
                Some(c) => DisplayRow {
                    text: format!("{}  {}", c.rail(lanes), self.commit_line(&c.commit, false, false, false, wide)),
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
                            text: format!("{}  {}", c.rail(lanes), self.commit_line(&c.commit, from, to, false, wide)),
                            connector: c.connector(lanes),
                        }
                    }
                    Some(GraphRow::Summary(i)) => {
                        let c = &graph.range.summaries[i];
                        let [from, to] = marks(c);
                        DisplayRow::simple(self.commit_line(
                            c,
                            from,
                            to,
                            graph.range.common_bases.contains(&c.oid),
                            wide,
                        ))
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

    fn commit_line(&self, c: &ActionCommit, from: bool, to: bool, shared: bool, wide: bool) -> String {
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
        if wide {
            self.decorate(&mut row, &c.oid);
        }
        row
    }

    fn decorate(&self, text: &mut String, oid: &Oid) {
        if let Some(state) = &self.revisions {
            let mut labels = state.decorations(oid);
            for label in labels.by_ref().take(3) {
                text.push_str(" · ");
                text.push_str(label);
            }
            if labels.next().is_some() {
                text.push_str(" · …");
            }
        }
    }

    fn commit_detail(&self, c: &ActionCommit) -> String {
        let mut text = c
            .committed
            .map_or_else(|| "Committer date unavailable".into(), |at| at.format("%Y-%m-%d %H:%M:%S %:z").to_string());
        self.decorate(&mut text, &c.oid);
        text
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
