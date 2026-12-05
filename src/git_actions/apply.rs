use antty::cmdline::{self, CmdKind, CmdLine, Command};

use super::revisions::GraphRow;
use super::*;

const CHANGED: &str = "Selection changed; reopen Git actions";

#[derive(Clone)]
pub(super) struct ActionCommand {
    text: String,
    checkout: CheckoutId,
    labels: Vec<String>,
    path: Option<PathBuf>,
    event: Option<EventId>,
    source_bound: bool,
}

impl ActionCommand {
    fn new(text: impl Into<String>, checkout: CheckoutId) -> Self {
        Self { text: text.into(), checkout, labels: Vec::new(), path: None, event: None, source_bound: false }
    }
}

pub(super) struct Prompt {
    command: ActionCommand,
    bound: bool,
}

impl Prompt {
    fn binds(&self, text: &str) -> bool {
        self.bound && text.split_whitespace().next() == self.command.text.split_whitespace().next()
    }
}

impl GitActions {
    pub(crate) fn prompt_checkout(&self, text: &str) -> Option<Option<&CheckoutId>> {
        self.prompt.as_ref().map(|prompt| prompt.binds(text).then_some(&prompt.command.checkout))
    }
}

impl App {
    pub(crate) fn action_prompt_changed(&mut self, recall: bool) {
        let Some(draft) = self.ui.git_actions.as_mut() else { return };
        let Some(line) = self.ui.cmdline.as_ref() else {
            draft.prompt = None;
            return;
        };
        let Some(prompt) = &mut draft.prompt else { return };
        let verb = line.text.split_whitespace().next();
        let known = matches!(
            verb,
            Some(
                "compare"
                    | "tree"
                    | "history"
                    | "scope"
                    | "checkout"
                    | "context"
                    | "followmoves"
                    | "edit-live"
                    | "q"
                    | "q!"
                    | "qa"
                    | "qa!"
                    | "quit"
            )
        );
        if recall || known && !prompt.binds(&line.text) {
            prompt.bound = false;
        }
    }

    pub(crate) fn submit_git_actions_prompt(&mut self, text: String) -> bool {
        let mut draft = self.ui.git_actions.take().expect("command line has a draft");
        let prompt = draft.prompt.take().expect("draft prompt is open");
        let binding = prompt.binds(&text).then_some(prompt.command);
        let quit = self.apply_action_text(&mut draft, &text, binding.as_ref());
        if self.ui.mode == Mode::GitActions {
            self.ui.git_actions = Some(draft);
        }
        quit
    }

    fn source_is_current(&self, draft: &GitActions) -> bool {
        let detail = matches!(draft.origin, Mode::Detail | Mode::Diff)
            .then(|| ui::detail::selected_item(&self.as_ref()))
            .flatten();
        self.action_source_id(draft.origin, detail.as_ref()) == draft.source.id
    }

    pub(super) fn warn_if_stale(&self, draft: &mut GitActions) -> bool {
        let stale = !self.source_is_current(draft);
        if stale {
            draft.notice = Some(CHANGED.into());
        }
        stale
    }

    fn apply_action_text(&mut self, draft: &mut GitActions, text: &str, binding: Option<&ActionCommand>) -> bool {
        let command = match Command::parse(text.trim()) {
            Ok(command) => command,
            Err(error) => {
                if !error.is_empty() {
                    draft.notice = Some(error.clone());
                    self.ui.flash = Some(error);
                }
                return false;
            }
        };
        let Some(binding) = binding else {
            cmdline::record(&mut self.ui.command_history, text);
            self.ui.mode = draft.origin;
            return self.execute_command(command);
        };
        let Some(root) = self.model.checkout_root(&binding.checkout) else {
            draft.notice = Some("Selected checkout unavailable".into());
            return false;
        };
        if binding.source_bound && self.warn_if_stale(draft) {
            return false;
        }
        if let Some(key) = &binding.event
            && !self.projection.visible_events(&self.model).any(|(_, event)| {
                matches!(event.scope, Scope::Project(r) if r == root)
                    && event.rel == key.rel
                    && branches::recorded_event(event).is_some()
                    && ObsKey::of(&self.model, event) == key.observation
            })
        {
            draft.notice = Some(CHANGED.into());
            return false;
        }
        cmdline::record(&mut self.ui.command_history, text);
        self.ui.mode = draft.origin;
        if let Some(path) = binding.path.as_ref() {
            match command {
                Command::EditLive => self.edit_live_at(root, path),
                Command::FollowMoves => self.open_moves_at(root, path.clone()),
                _ => unreachable!("bound file command has a file verb"),
            }
            return false;
        }
        if matches!(command, Command::History(_))
            || matches!(command, Command::TreeWork | Command::TreeRef(_)) && draft.source.historical
        {
            self.close_linked_activity();
            self.ui.mode = Mode::Normal;
        }
        let labels = if text.trim() == binding.text { binding.labels.clone() } else { Vec::new() };
        if labels.is_empty() {
            self.execute_command_at(command, root)
        } else {
            self.execute_command_at_labeled(command, root, labels)
        }
    }

    pub(super) fn run_action_command(&mut self, draft: &mut GitActions, command: ActionCommand, edit: bool) {
        if command.source_bound && self.warn_if_stale(draft) {
            return;
        }
        if edit {
            let mut line = CmdLine::new(CmdKind::Command);
            line.text = command.text.clone();
            draft.prompt = Some(Prompt { command, bound: true });
            self.ui.cmdline = Some(line);
        } else {
            self.apply_action_text(draft, &command.text, Some(&command));
        }
    }

    pub(super) fn maybe_run_graph(&mut self, draft: &mut GitActions, code: KeyCode) -> bool {
        let graph = draft.graph();
        if code != KeyCode::Char(':')
            && (code != KeyCode::Enter
                || !matches!(graph.row(draft.frame().selected), Some(GraphRow::Commit(_) | GraphRow::Summary(_))))
        {
            return false;
        }
        if !graph.loaded && graph.question != Question::Work {
            return false;
        }
        if let Some((text, labels)) = draft.graph_command(false) {
            let checkout = draft.revisions.as_ref().unwrap().checkout.clone();
            let mut command = ActionCommand::new(text, checkout);
            command.labels = labels;
            command.source_bound = true;
            self.run_action_command(draft, command, code == KeyCode::Char(':'));
        } else {
            let state = draft.revisions.as_ref().unwrap();
            let reason = graph.disabled(graph.question, draft.source.historical, state.head.as_ref());
            draft.notice = Some(reason.unwrap_or("Choose From and To before comparing").into());
        }
        true
    }

    pub(super) fn menu_action(&mut self, draft: &mut GitActions, action: Action, edit: bool) {
        let checkout = || CheckoutId(self.model.roots[self.target].path.clone());
        match action {
            Action::ToggleContext | Action::TreeWork | Action::HistoryOff => {
                let text = match action {
                    Action::ToggleContext => "context",
                    Action::TreeWork => "tree work",
                    _ => "history off",
                };
                self.run_action_command(draft, ActionCommand::new(text, checkout()), edit);
            }
            _ if edit => {}
            Action::CompareBranches => {
                if !self.warn_if_stale(draft) {
                    self.begin_revisions(draft, RevisionFlow::Compare(None));
                }
            }
            Action::BrowseTree => {
                if !self.warn_if_stale(draft) {
                    self.begin_revisions(draft, RevisionFlow::Tree);
                }
            }
            Action::Scope => self.open_action_context(draft, PickerPurpose::Scope),
            Action::Checkout => self.open_action_context(draft, PickerPurpose::Checkout),
            Action::History => {
                if !self.warn_if_stale(draft) {
                    self.action_history_menu(draft);
                }
            }
            Action::ReviewFile => {
                if self.warn_if_stale(draft) {
                    return;
                }
                self.ui.mode = draft.origin;
                self.open_file_review();
            }
            Action::Moves | Action::EditLive => {
                if !self.warn_if_stale(draft) {
                    self.offer_file(draft, action);
                }
            }
        }
    }

    fn open_action_context(&self, draft: &mut GitActions, purpose: PickerPurpose) {
        let source = &draft.source;
        let unique = match source.observed.as_slice() {
            [row] => Some(row),
            _ => None,
        };
        let checkout = source.checkout.as_ref().or_else(|| unique.map(|row| &row.checkout));
        let root = checkout.and_then(|checkout| self.model.checkout_root(checkout));
        let focus = root.map(|root| {
            if purpose == PickerPurpose::Scope {
                if let SourceId::Interval(id) = source.id {
                    return ContextEntry::Interval { root, id };
                }
                if let Some(row) = unique.filter(|r| self.model.checkout_root(&r.checkout) == Some(root)) {
                    if matches!(source.id, SourceId::Event(_)) || row.branch.is_none() {
                        if let Some(fact) = row.facts.first() {
                            return ContextEntry::Interval { root, id: fact.interval };
                        }
                    } else if let Some(reference) = &row.branch {
                        return ContextEntry::Ref { root, full_ref: Some(reference.clone()) };
                    }
                } else if source.historical
                    && let Some(spec) = self.spec.history.as_ref()
                    && let (EventContext::Observed(id), _) =
                        antty::history::base_need(&self.model, &spec.checkout, spec.at)
                    && self.model.checkout_root(&spec.checkout) == Some(root)
                {
                    return ContextEntry::Interval { root, id };
                }
            }
            ContextEntry::Checkout(root)
        });
        let picker =
            ContextPicker::open_focused(&self.model, purpose, &self.spec.activity, self.target, focus.as_ref());
        draft.push(Page::Context(picker));
    }

    pub(super) fn action_context_key(&mut self, draft: &mut GitActions, code: KeyCode) {
        let Page::Context(picker) = &mut draft.frame_mut().page else { return };
        let rows = ui::context::rows(&self.model, picker, &self.spec.activity);
        if let Some(entry) = picker.key(code, &rows) {
            if matches!(entry, ContextEntry::Ref { full_ref: None, .. }) {
                draft.notice = Some("Detached or non-Git intervals have no ref; Space lists them".into());
                return;
            }
            let purpose = picker.purpose;
            self.ui.mode = draft.origin;
            self.apply_context_choice_for(purpose, entry);
        }
    }

    fn action_history_menu(&self, draft: &mut GitActions) {
        let source = &draft.source;
        let mut rows =
            vec![ChoiceRow::new(format!("At timeline cursor · {}", stamp(source.cursor)), Choice::HistoryCursor)];
        if let SourceId::Event(key) = &source.id
            && let Some(event) = source.timed.iter().find(|event| event.key == *key)
        {
            rows.push(ChoiceRow::new(
                format!(
                    "At selected event · {} · {}",
                    stamp(event.at),
                    checkout_label(&self.model, &event.key.checkout)
                ),
                Choice::Command(history_command(event.at, event.key.checkout.clone(), Some(event.key.clone()))),
            ));
        }
        let selected = usize::from(rows.len() > 1);
        let mut events = ChoiceRow::new("Choose a recorded event…".into(), Choice::HistoryEvents);
        if source.timed.is_empty() {
            events.disabled = Some("No timed project events in this selection");
        }
        rows.push(events);
        let mut choices = Choices::new("View recorded history", "Use the cursor or a recorded event instant", rows);
        choices.selected = selected;
        draft.push(Page::Choices(choices));
    }

    pub(super) fn cursor_history(&mut self, draft: &mut GitActions, edit: bool) {
        let source = &draft.source;
        let at = source.cursor;
        let mut roots = Vec::new();
        let mut add = |checkout: &CheckoutId| {
            if !roots.contains(checkout) && self.model.checkout_root(checkout).is_some() {
                roots.push(checkout.clone());
            }
        };
        if let Some(checkout) = source.checkout.as_ref() {
            add(checkout);
        } else if let Some(file) = &source.file {
            file.owners.iter().for_each(&mut add);
        } else {
            source.timed.iter().for_each(|event| add(&event.key.checkout));
        }
        if roots.is_empty() && self.model.roots.len() > 1 {
            roots.extend(self.model.roots.iter().map(|root| CheckoutId(root.path.clone())));
        }
        match roots.as_slice() {
            [checkout] => self.run_action_command(draft, history_command(at, checkout.clone(), None), edit),
            [] => self.run_action_command(
                draft,
                history_command(at, CheckoutId(self.model.roots[self.target].path.clone()), None),
                edit,
            ),
            _ if edit => draft.notice = Some("Choose a checkout before editing the command".into()),
            _ => {
                let rows = roots
                    .into_iter()
                    .map(|checkout| {
                        let label = checkout_label(&self.model, &checkout);
                        let suffix = if self.model.checkout_root(&checkout) == Some(self.target) {
                            " · current target"
                        } else {
                            ""
                        };
                        ChoiceRow::new(format!("{label}{suffix}"), Choice::Command(history_command(at, checkout, None)))
                    })
                    .collect();
                draft.push(Page::Choices(Choices::new(
                    "History checkout",
                    &format!("At timeline cursor · {}", stamp(at)),
                    rows,
                )));
            }
        }
    }

    pub(super) fn recorded_history_events(&self, draft: &mut GitActions) {
        let rows = draft
            .source
            .timed
            .iter()
            .map(|event| {
                let label = format!(
                    "{} · {} · {} · {}",
                    stamp(event.at),
                    checkout_label(&self.model, &event.key.checkout),
                    event.action,
                    action_label(&event.key.rel.display().to_string())
                );
                ChoiceRow::new(
                    label,
                    Choice::Command(history_command(event.at, event.key.checkout.clone(), Some(event.key.clone()))),
                )
            })
            .collect();
        draft.push(Page::Choices(Choices::new(
            "Choose a recorded event",
            "Project events admitted by this view · newest first",
            rows,
        )));
    }

    fn offer_file(&self, draft: &mut GitActions, action: Action) {
        let file = draft.source.file.as_ref().expect("file actions require a file");
        let unknown = file.owners.is_empty();
        let roots = if unknown {
            self.model.roots.iter().map(|r| CheckoutId(r.path.clone())).collect()
        } else {
            file.owners.clone()
        };
        let rows = roots
            .into_iter()
            .map(|checkout| {
                let label = format!(
                    "{} · {}{}",
                    checkout_label(&self.model, &checkout),
                    action_label(&file.rel.display().to_string()),
                    if unknown { " · presence unknown" } else { "" }
                );
                let mut command =
                    ActionCommand::new(if action == Action::Moves { "followmoves" } else { "edit-live" }, checkout);
                command.path = Some(file.rel.clone());
                command.source_bound = true;
                ChoiceRow::new(label, Choice::Command(command))
            })
            .collect();
        draft.push(Page::Choices(Choices::new(action.label(false), "Choose an explicit checkout and path", rows)));
    }
}

fn history_command(at: Ts, checkout: CheckoutId, event: Option<EventId>) -> ActionCommand {
    let mut command =
        ActionCommand::new(format!("history at {}", at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)), checkout);
    command.source_bound = true;
    command.event = event;
    command
}
