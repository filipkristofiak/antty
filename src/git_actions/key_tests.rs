use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use antty::compare::{COMPARE_USAGE, CompareResult, ComparisonEndpoint, DriftKind, EndpointSpec, PathRelation};
use antty::context::{
    AttributionEvidence, CheckoutContext, CheckoutId, ContextId, EventContext, HeadState, ObservationBatch,
    ObservationEvidence, Oid, PathKind, TimeEvidence,
};
use antty::filter::{Action, ActionFilter};
use antty::git::{
    ActionCommit, ActionRangePage, ActionRef, ActionRefs, ActionSide, ContentRef, GitAnswer, GitRequest, TreeEntry,
};
use antty::model::{EventDetail, FileEvent, ParticipantId, ParticipantKind, Scope, Session, TouchKind, TouchSource};
use antty::projection::{ActivityScope, TreeSource};
use antty::tree::NodeKey;
use ratatui::layout::Rect;
use uuid::Uuid;

use super::tests::{command, screen_at, test_app_with_roots, ts};
use super::*;

const FEATURE: &str = "refs/heads/feat/auth";
const MAIN: &str = "refs/heads/main";

fn oid(digit: char) -> Oid {
    Oid::parse(&digit.to_string().repeat(40)).unwrap()
}

fn interval(sequence: u64) -> ContextId {
    ContextId { observer: Uuid::from_u128(1), sequence }
}

fn head(full_ref: &str, digit: char) -> HeadState {
    HeadState::Symbolic { full_ref: full_ref.into(), commit: Some(oid(digit)) }
}

struct Fixture {
    app: App,
    rx: mpsc::Receiver<GitRequest>,
    base: PathBuf,
    a: CheckoutId,
    b: CheckoutId,
    main: ParticipantId,
    sub: ParticipantId,
    event_b: usize,
}

impl Fixture {
    fn new(reversed_roots: bool) -> Self {
        let base = std::env::temp_dir().join(format!("antty-git-action-keys-{}", Uuid::new_v4()));
        let make_checkout = |name| {
            let root = base.join(name);
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("shared.rs"), name).unwrap();
            CheckoutId(root.canonicalize().unwrap())
        };
        let a = make_checkout("checkout-a");
        let b = make_checkout("checkout-b");
        std::fs::write(b.0.join("working-only.rs"), "live\n").unwrap();
        let mut roots = vec![a.0.clone(), b.0.clone()];
        if reversed_roots {
            roots.reverse();
        }
        let mut app = test_app_with_roots(roots, &base.join("state"));
        let root_a = app.model.checkout_root(&a).unwrap();
        let root_b = app.model.checkout_root(&b).unwrap();
        app.target = root_a;

        let file = base.join("session.jsonl");
        let main =
            app.model.get_or_create_participant(&file, ParticipantKind::Main, "Auth session".into(), Some(0), None);
        app.model.sessions.push(Session {
            file,
            id: "auth".into(),
            title: "Auth session".into(),
            cwd: a.0.clone(),
            start: ts(0),
            last_seen: ts(99),
            end: Some(ts(99)),
            main,
        });
        let sub = app.model.get_or_create_participant(
            &base.join("subagent.jsonl"),
            ParticipantKind::Subagent,
            "Auth worker".into(),
            Some(0),
            Some(main),
        );

        for (checkout, contexts) in [
            (
                &a,
                vec![
                    (1, FEATURE, 'a', 0, 15),
                    (3, "refs/heads/fallback-clock", 'd', 16, 20),
                    (5, "refs/heads/filtered-read", 'e', 70, 80),
                ],
            ),
            (&b, vec![(2, FEATURE, 'b', 20, 50), (4, "refs/heads/wrong-owner", 'f', 55, 65)]),
        ] {
            let mut batch = ObservationBatch::new(checkout.clone(), 1);
            batch.contexts.extend(contexts.into_iter().map(|(sequence, full_ref, digit, first, last)| {
                CheckoutContext {
                    id: interval(sequence),
                    checkout: checkout.clone(),
                    head: head(full_ref, digit),
                    first_observed: ts(first),
                    last_observed: ts(last),
                }
            }));
            app.model.install_observation(&batch);
        }

        let event = |who, root, start, end| FileEvent {
            who,
            scope: Scope::Project(root),
            rel: "shared.rs".into(),
            kind: TouchKind::Write,
            source: TouchSource::Tool("write".into()),
            start: ts(start),
            end: ts(end),
            tool_call_id: None,
            detail: EventDetail::None,
            context: EventContext::Unknown,
            time_evidence: TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        };
        app.model.push_event(event(main, root_a, 2, 5));
        let event_b = app.model.events.len();
        let mut sub_write = event(sub, root_b, 22, 26);
        sub_write.end += chrono::Duration::nanoseconds(123_456_789);
        app.model.push_event(sub_write);
        app.model.push_event(FileEvent {
            kind: TouchKind::Read,
            source: TouchSource::Tool("read".into()),
            ..event(main, root_a, 71, 72)
        });
        app.model.push_event(event(main, root_a, 90, 91)); // No recorded context.

        // Deliberately stale bindings: neither a fallback clock nor an observed interval from
        // another checkout is legitimate evidence for the session's subject picker.
        for (sequence, at, time_evidence) in [(3, 18, TimeEvidence::Fallback), (4, 60, TimeEvidence::Recorded)] {
            app.model.push_event(FileEvent { time_evidence, ..event(main, root_a, at, at) });
            app.model.events.last_mut().unwrap().context = EventContext::Observed(interval(sequence));
        }
        app.model.action_filter =
            Some(ActionFilter { actions: [Action::Write, Action::Fs].into(), ..Default::default() });
        let (tx, rx) = mpsc::channel();
        app.git_tx = Some(tx);
        app.rebuild();
        app.update_layout(Rect::new(0, 0, 80, 24));
        app.view.fit(ts(0), ts(100), usize::from(app.layout.gantt_width));
        Self { app, rx, base, a, b, main, sub, event_b }
    }

    fn action_refs_request(&self) -> u64 {
        let GitRequest::ActionRefs { request_id, checkout } = self.rx.try_recv().expect("local ref discovery") else {
            panic!("expected ActionRefs");
        };
        assert_eq!(checkout, self.b);
        request_id
    }

    fn action_range_request(&self, base: Option<Oid>) -> u64 {
        let GitRequest::ActionRange { request_id, checkout, tip, base: actual, skip } =
            self.rx.try_recv().expect("pinned graph request")
        else {
            panic!("expected ActionRange");
        };
        assert_eq!((checkout, tip, actual, skip), (self.b.clone(), oid('c'), base, 0));
        request_id
    }

    fn select_event(&mut self, event: usize) {
        let app = &mut self.app;
        let file = app
            .tree
            .files
            .iter()
            .copied()
            .find(|&idx| {
                let node = &app.tree.nodes[idx];
                node.name == "shared.rs" && node.events.contains(&event)
            })
            .expect("shared project FILES row");
        app.reveal(Row::Node(file));
        press(app, KeyCode::Enter);
        assert_eq!(app.ui.mode, Mode::Detail);
        let items = ui::detail::resolve_items(&app.as_ref());
        let index = items
            .iter()
            .position(|item| matches!(item, ui::DetailItem::Event(i) if *i == event))
            .expect("projected event in Detail");
        keys(app, [KeyCode::Char('g')].into_iter().chain(std::iter::repeat_n(KeyCode::Down, index)));
        assert!(matches!(ui::detail::selected_item(&app.as_ref()), Some(ui::DetailItem::Event(i)) if i == event));
    }

    fn assert_target_a(&self) {
        assert_eq!(self.app.model.roots[self.app.target].path, self.a.0);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn press(app: &mut App, code: KeyCode) {
    assert!(!app.handle_key(KeyEvent::new(code, KeyModifiers::NONE)));
}

fn keys(app: &mut App, codes: impl IntoIterator<Item = KeyCode>) {
    for code in codes {
        press(app, code);
    }
}

fn screen(app: &App) -> String {
    screen_at(app, 80)
}

fn highlighted(app: &App, label: &str) {
    let shown = screen(app);
    assert!(
        shown.lines().any(|line| line.strip_prefix("│▸ ").is_some_and(|row| row.contains(label))),
        "expected highlighted {label:?}:\n{shown}"
    );
}

fn local_refs() -> GitAnswer {
    GitAnswer::ActionRefs(Arc::new(ActionRefs {
        head: head(MAIN, 'd'),
        refs: [(FEATURE, "feat/auth", 'c'), (MAIN, "main", 'd')]
            .into_iter()
            .map(|(full_ref, display, digit)| ActionRef {
                full_ref: full_ref.into(),
                display: display.into(),
                commit: oid(digit),
            })
            .collect(),
        remote_defaults: Vec::new(),
    }))
}

fn graph_page(two_tips: bool) -> GitAnswer {
    let node = |digit, subject: &str, side, parents: &[char]| ActionCommit {
        oid: oid(digit),
        subject: subject.into(),
        side,
        parents: parents.iter().copied().map(oid).collect(),
        committed: Some(ts(8).fixed_offset()),
        shallow: false,
    };
    let mut feature = node('c', "Extract auth", ActionSide::Tip, &['1']);
    let base = node('d', "Main continues", ActionSide::Base, &['1']);
    let common = node('1', "Auth before divergence", ActionSide::Ancestry, &[]);
    let (commits, summaries, common_bases) = if two_tips {
        (vec![feature.clone(), base.clone()], vec![feature, base, common], vec![oid('1')])
    } else {
        feature.side = ActionSide::Ancestry;
        (vec![feature.clone(), common], vec![feature], Vec::new())
    };
    GitAnswer::ActionRange(Arc::new(ActionRangePage {
        tip: oid('c'),
        base: two_tips.then(|| oid('d')),
        commits,
        summaries,
        common_bases,
        next_skip: None,
    }))
}

fn entry(checkout: &CheckoutId, name: &str) -> TreeEntry {
    TreeEntry {
        rel: name.into(),
        kind: PathKind::Regular,
        mode: 0o100644,
        content: ContentRef::GitBlob { repo: checkout.0.clone(), oid: oid('7') },
    }
}

fn tree_answer(checkout: &CheckoutId, commit: Oid, name: &str) -> GitAnswer {
    GitAnswer::Tree {
        label: "worker revision".into(),
        commit,
        tree: oid('6'),
        entries: Arc::new(vec![entry(checkout, name)]),
    }
}

fn comparison(checkout: &CheckoutId) -> GitAnswer {
    let endpoint = |digit| ComparisonEndpoint::Commit {
        checkout: checkout.clone(),
        label: "worker revision".into(),
        commit: oid(digit),
        tree: oid(digit),
    };
    GitAnswer::Comparison(Arc::new(CompareResult {
        a: endpoint('1'),
        b: endpoint('c'),
        unchanged: 0,
        captures: [None, None],
        trees: [None, None],
        relations: vec![PathRelation {
            a: Some(entry(checkout, "shared.rs")),
            b: Some(entry(checkout, "renamed.rs")),
            changes: vec![DriftKind::RenameCandidate { similarity: 100 }],
        }],
    }))
}

#[test]
fn git_actions_session_groups_projected_evidence_and_compares_in_the_chosen_checkout() {
    for reversed in [false, true] {
        let mut f = Fixture::new(reversed);
        f.app.reveal(Row::Participant(f.sub, 1));
        keys(&mut f.app, [KeyCode::Char(';'), KeyCode::Enter]);
        let sub_query = f.action_refs_request(); // A subagent sees only its own B event.
        keys(&mut f.app, [KeyCode::Esc, KeyCode::Esc]);
        assert!(!f.app.handle_git_result(sub_query, Ok(local_refs())));

        let session = Row::Participant(f.main, 0);
        f.app.reveal(session);
        let position = (f.app.view.origin, f.app.view.cursor);
        let spec = f.app.spec.clone();
        press(&mut f.app, KeyCode::Char(';'));
        highlighted(&f.app, "Review branch changes");
        press(&mut f.app, KeyCode::Enter);
        let choices = screen(&f.app);
        assert!(f.rx.try_recv().is_err(), "ambiguous subjects require a choice before any Git read");
        assert_eq!(choices.matches("· feat/auth ·").count(), 2, "same branch in two checkouts: {choices}");
        assert_eq!(
            choices.matches("1 event / 1 interval").count(),
            2,
            "only the valid write on each checkout: {choices}"
        );
        for excluded in ["filtered-read", "fallback-clock", "wrong-owner", "current target"] {
            assert!(!choices.contains(excluded), "not observed: {excluded}\n{choices}");
        }
        highlighted(&f.app, "checkout-b · feat/auth"); // Newer subagent observation wins the initial focus.
        press(&mut f.app, KeyCode::Enter);
        let refs = f.action_refs_request();
        assert!(f.app.handle_git_result(refs, Ok(local_refs())));
        let range = f.action_range_request(Some(oid('d')));
        assert!(f.app.handle_git_result(range, Ok(graph_page(true))));
        f.app.ui.no_color = true;
        let graph = screen(&f.app);
        assert!(graph.contains("Checkout: checkout-b") && graph.contains("suggested by name"), "{graph}");
        assert!(graph.contains("Observed on feat/auth · tip now @ ccccccc"), "{graph}");
        for (subject, mark) in [("Extract auth", "TO"), ("Auth before divergence", "FROM")] {
            assert!(graph.lines().any(|line| line.contains(subject) && line.contains(mark)), "{graph}");
        }
        press(&mut f.app, KeyCode::Down);
        highlighted(&f.app, "Main continues");
        assert!(f.app.ui.command_history.is_empty(), "browsing never records commands");
        press(&mut f.app, KeyCode::Enter);
        let GitRequest::Compare { request_id, checkout, endpoints, .. } = f.rx.try_recv().expect("native comparison")
        else {
            panic!("expected Compare");
        };
        assert_eq!(checkout, f.b);
        assert_eq!(
            endpoints,
            [EndpointSpec::Ref(oid('1').as_str().into()), EndpointSpec::Ref(oid('c').as_str().into())]
        );
        assert_eq!(f.app.ui.command_history, [format!("compare ref:{} ref:{}", oid('1').as_str(), oid('c').as_str())]);
        assert!(f.app.handle_git_result(request_id, Ok(comparison(&f.b))));
        assert_eq!(f.app.ui.mode, Mode::Compare);
        let shown = screen(&f.app);
        assert!(shown.contains("shared.rs → renamed.rs") && shown.contains("rename? 100%"), "{shown}");
        assert!(shown.contains("common base @ 1111111") && shown.contains("feat/auth"), "{shown}");
        press(&mut f.app, KeyCode::Char('q'));
        assert_eq!(f.app.ui.mode, Mode::Normal);
        assert_eq!(f.app.selected_row(), Some(session));
        assert_eq!((f.app.view.origin, f.app.view.cursor), position);
        assert_eq!(f.app.spec, spec);
        f.assert_target_a();

        command(&mut f.app, "compare ref:main ref:feat/auth");
        let GitRequest::Compare { checkout, endpoints, .. } = f.rx.try_recv().expect("typed comparison") else {
            panic!("expected Compare");
        };
        assert_eq!(checkout, f.a);
        assert_eq!(endpoints, [EndpointSpec::Ref("main".into()), EndpointSpec::Ref("feat/auth".into())]);
    }
}

#[test]
fn git_actions_deleted_observed_branch_uses_its_recorded_head_not_the_files_pin() {
    let mut f = Fixture::new(false);
    f.app.spec.source = TreeSource::Pinned {
        checkout: f.b.clone(),
        commit: oid('7'),
        tree: oid('8'),
        label: "unrelated FILES pin".into(),
    };
    f.app.rebuild();
    f.app.reveal(Row::Participant(f.sub, 1));
    keys(&mut f.app, [KeyCode::Char(';'), KeyCode::Enter]);
    let id = f.action_refs_request();
    let GitAnswer::ActionRefs(refs) = local_refs() else { unreachable!() };
    let mut refs = Arc::try_unwrap(refs).unwrap();
    refs.refs.retain(|reference| reference.full_ref != FEATURE);
    assert!(f.app.handle_git_result(id, Ok(GitAnswer::ActionRefs(Arc::new(refs)))));
    let GitRequest::ActionRange { request_id, checkout, tip, base, skip } = f.rx.try_recv().unwrap() else {
        panic!("recorded HEAD range expected");
    };
    assert_eq!((checkout, tip, base, skip), (f.b.clone(), oid('b'), Some(oid('d')), 0));
    assert!(f.app.handle_git_result(request_id, Err("Pinned revision is not a readable commit".into())));
    assert!(screen(&f.app).contains("R Retry · Esc back · Pinned revision is not a readable commit"));
    assert_eq!(f.app.ui.mode, Mode::GitActions);
}

#[test]
fn git_actions_branch_selection_ignores_estimated_event_times() {
    let (mut app, base) = super::tests::context_app("git-actions-estimate");
    let text = format!("old new {} +0000\tcheckout: moving from feat to main", ts(40).timestamp());
    app.model.install_reflogs(vec![antty::reflog::Reflog::parse(&text, |_| false)]);
    app.rebuild();
    let lane = app.tree.branches.lane_of(2).unwrap();
    app.reveal(Row::Branch(lane));
    app.update_layout(Rect::new(0, 0, 140, 24));
    keys(&mut app, [KeyCode::Char(';'), KeyCode::End, KeyCode::Up]);
    highlighted(&app, "View recorded history");
    keys(&mut app, [KeyCode::Enter, KeyCode::End, KeyCode::Enter]);
    let shown = screen(&app);
    assert!(shown.contains("Choose a recorded event"), "{shown}");
    assert!(shown.contains("· repo · write · main.rs") && !shown.contains("· repo · write · shared.rs"), "{shown}");
    drop(app);
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn git_actions_event_history_uses_completion_or_watcher_receipt_in_its_own_checkout() {
    for watcher in [false, true] {
        let mut f = Fixture::new(false);
        let transcript = f.app.model.events[f.event_b].clone();
        let (event, at) = if watcher {
            let receipt = ts(35) + chrono::Duration::nanoseconds(987_654_321);
            let i = f.app.model.events.len();
            f.app.model.push_event(FileEvent {
                source: TouchSource::Watcher,
                start: ts(30),
                end: ts(32),
                observation: Some(ObservationEvidence {
                    observer: Uuid::from_u128(1),
                    seq: 100,
                    received_at: receipt,
                    captured_at: Some(ts(46)),
                    attribution: AttributionEvidence::Unattributed,
                }),
                ..transcript.clone()
            });
            (i, receipt)
        } else {
            (f.event_b, transcript.end)
        };
        let later_event = f.app.model.events.len();
        f.app.model.push_event(FileEvent { start: ts(40), end: ts(42), ..transcript });
        f.app.rebuild();
        f.select_event(event);
        let Some(Row::Node(file)) = f.app.selected_row() else {
            panic!("FILE row expected");
        };
        let file = f.app.tree.nodes[file].key.clone();
        f.app.view.cursor = ts(60); // Deliberately distinct from the chosen recorded instant.
        press(&mut f.app, KeyCode::Char(';'));
        highlighted(&f.app, "View recorded history");
        press(&mut f.app, KeyCode::Enter);
        highlighted(&f.app, "At selected event");
        press(&mut f.app, KeyCode::Enter);
        assert_eq!(f.app.ui.mode, Mode::Normal);
        let historical = f.app.spec.history.as_ref().expect("native historical view");
        assert_eq!((&historical.checkout, historical.at), (&f.b, at));
        let GitRequest::LoadHistoricalTree { request_id, checkout, commit } =
            f.rx.try_recv().expect("recorded HEAD tree")
        else {
            panic!("expected LoadHistoricalTree");
        };
        assert_eq!((&checkout, &commit), (&f.b, &oid('b')));
        assert!(f.app.handle_git_result(request_id, Ok(tree_answer(&checkout, commit, "shared.rs"))));
        assert!(f.app.projection.visible(&f.app.model, event));
        assert!(!f.app.projection.visible(&f.app.model, later_event), "history cuts off later B activity");
        assert!(!f.app.projection.visible(&f.app.model, 0), "history excludes activity from checkout A");
        let text = format!("history at {}", at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true));
        assert_eq!(f.app.ui.command_history, [text.as_str()]);
        f.assert_target_a();
        keys(&mut f.app, [KeyCode::Char(';'), KeyCode::End]);
        highlighted(&f.app, "Return to live timeline");
        press(&mut f.app, KeyCode::Enter);
        assert!(f.app.spec.is_default());
        assert_eq!(f.app.ui.command_history, [text.as_str(), "history off"]);
        assert!(matches!(f.app.selected_row(), Some(Row::Node(i)) if f.app.tree.nodes[i].key == file));
        assert!(f.app.projection.visible(&f.app.model, later_event));
        f.assert_target_a();
    }
}

#[test]
fn git_actions_context_pickers_focus_the_selected_events_interval_or_checkout() {
    for (steps_up, menu, row) in [(2, "Filter recorded activity", "#2"), (1, "Choose target checkout", "checkout-b")] {
        let mut f = Fixture::new(false);
        f.select_event(f.event_b);
        let selection = (f.app.selected_row(), f.app.ui.detail_selected, f.app.view.cursor);
        press(&mut f.app, KeyCode::Char(';'));
        for _ in 0..steps_up {
            press(&mut f.app, KeyCode::Up);
        }
        highlighted(&f.app, menu);
        press(&mut f.app, KeyCode::Enter);
        highlighted(&f.app, row);
        press(&mut f.app, KeyCode::Esc);
        highlighted(&f.app, menu);
        press(&mut f.app, KeyCode::Esc);
        assert_eq!(f.app.ui.mode, Mode::Detail);
        assert_eq!((f.app.selected_row(), f.app.ui.detail_selected, f.app.view.cursor), selection);
        assert!(f.app.spec.is_default());
        f.assert_target_a();

        press(&mut f.app, KeyCode::Char(';'));
        for _ in 0..steps_up {
            press(&mut f.app, KeyCode::Up);
        }
        keys(&mut f.app, [KeyCode::Enter, KeyCode::Enter]);
        assert_eq!(f.app.ui.mode, Mode::Detail);
        assert_eq!(f.app.model.roots[f.app.target].path, f.b.0);
        if steps_up == 2 {
            assert_eq!(f.app.spec.activity, ActivityScope::Context(interval(2)));
            assert!(f.app.projection.visible(&f.app.model, f.event_b));
            assert!(!f.app.projection.visible(&f.app.model, 0));
        } else {
            assert_eq!(f.app.spec.activity, ActivityScope::All);
            assert!(f.app.projection.visible(&f.app.model, 0));
        }
        assert_eq!(f.app.spec.source, TreeSource::Working);
        assert!(f.app.ui.command_history.is_empty(), "picker choices do not have a command spelling");
        assert!(f.rx.try_recv().is_err(), "recorded pickers never query Git");
    }
}

#[test]
fn git_actions_ancestry_commit_pins_files_in_the_draft_checkout_then_restores_working_tree() {
    let mut f = Fixture::new(false);
    f.app.reveal(Row::Participant(f.main, 0));
    keys(&mut f.app, [KeyCode::Char(';'), KeyCode::Down, KeyCode::Enter]);
    highlighted(&f.app, "checkout-a · current target");
    keys(&mut f.app, [KeyCode::Down, KeyCode::Enter]);
    let refs = f.action_refs_request();
    assert!(f.app.handle_git_result(refs, Ok(local_refs())));
    // Browse the real ref rather than selecting the saved observation or current HEAD.
    for _ in 0..4 {
        if screen(&f.app).lines().any(|line| line.starts_with("│▸ ccccccc  feat/auth ")) {
            break;
        }
        press(&mut f.app, KeyCode::Down);
    }
    highlighted(&f.app, "ccccccc  feat/auth");
    press(&mut f.app, KeyCode::Enter);
    let range = f.action_range_request(None);
    assert!(f.app.handle_git_result(range, Ok(graph_page(false))));
    keys(&mut f.app, [KeyCode::Down, KeyCode::Char('t')]);
    highlighted(&f.app, "Auth before divergence");
    assert!(screen(&f.app).contains("Use for FILES: Auth before divergence @ 1111111"));
    assert_eq!(f.app.spec.source, TreeSource::Working);
    f.assert_target_a();
    press(&mut f.app, KeyCode::Enter);
    let GitRequest::ResolveTree { request_id, checkout, revision } = f.rx.try_recv().expect("native tree resolution")
    else {
        panic!("expected ResolveTree");
    };
    assert_eq!((&checkout, revision.as_str()), (&f.b, oid('1').as_str()));
    assert_eq!(f.app.spec.source, TreeSource::Working, "the shape changes only on native success");
    assert!(f.app.handle_git_result(request_id, Ok(tree_answer(&checkout, oid('1'), "committed-only.rs"))));
    assert!(matches!(&f.app.spec.source, TreeSource::Pinned { checkout, commit, label, .. }
        if checkout == &f.b && commit == &oid('1') && label == "Auth before divergence"));
    let has_file = |app: &App, name: &str| {
        app.tree
            .files
            .iter()
            .any(|&i| matches!(&app.tree.nodes[i].key, NodeKey::File { rel, .. } if rel == Path::new(name)))
    };
    assert!(has_file(&f.app, "committed-only.rs"));
    assert!(!has_file(&f.app, "working-only.rs"));
    assert_eq!(f.app.spec.activity, ActivityScope::All);
    f.assert_target_a();
    keys(&mut f.app, [KeyCode::Char(';'), KeyCode::End]);
    highlighted(&f.app, "Return to working tree");
    press(&mut f.app, KeyCode::Enter);
    assert!(f.app.spec.is_default());
    assert!(has_file(&f.app, "working-only.rs"));
    assert!(!has_file(&f.app, "committed-only.rs"));
    assert_eq!(f.app.ui.command_history, [format!("tree ref {}", oid('1').as_str()), "tree work".into()]);
    assert!(f.rx.try_recv().is_err());
    f.assert_target_a();
}

#[test]
fn git_actions_late_replies_after_back_cannot_change_the_menu_help_or_replacement_graph() {
    let mut f = Fixture::new(false);
    f.app.reveal(Row::Participant(f.main, 0));
    let initial = (f.app.selected_row(), f.app.view.origin, f.app.view.cursor, f.app.spec.clone());
    keys(&mut f.app, [KeyCode::Char(';'), KeyCode::Enter, KeyCode::Enter]);
    let cancelled = f.action_refs_request();
    press(&mut f.app, KeyCode::Esc);
    assert!(!f.app.handle_git_result(cancelled, Ok(local_refs())));
    highlighted(&f.app, "checkout-b · feat/auth");
    assert!(f.rx.try_recv().is_err(), "cancelled discovery cannot start a range walk");

    press(&mut f.app, KeyCode::Enter);
    let superseded = f.action_refs_request();
    keys(&mut f.app, [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('?')]);
    let live = f.action_refs_request();
    assert_eq!(f.app.ui.mode, Mode::Help);
    assert!(!f.app.handle_git_result(superseded, Err("stale discovery failed".into())));
    assert!(f.app.handle_git_result(live, Ok(local_refs())));
    assert_eq!(f.app.ui.mode, Mode::Help, "even a live reply must not dismiss Help");
    let cancelled_range = f.action_range_request(Some(oid('d')));
    press(&mut f.app, KeyCode::Esc);
    assert_eq!(f.app.ui.mode, Mode::GitActions);
    keys(&mut f.app, [KeyCode::Esc, KeyCode::Enter, KeyCode::Char('?')]);
    let fresh_range = f.action_range_request(Some(oid('d')));
    assert!(!f.app.handle_git_result(cancelled_range, Ok(graph_page(true))));
    assert_eq!(f.app.ui.mode, Mode::Help);
    assert!(f.app.handle_git_result(fresh_range, Err("Git history temporarily unavailable".into())));
    assert_eq!(f.app.ui.mode, Mode::Help, "errors stay in the draft until Help closes");
    press(&mut f.app, KeyCode::Esc);
    let failed = screen(&f.app);
    assert!(failed.contains("Git history temporarily unavailable") && failed.contains("Retry"), "{failed}");
    assert!(!failed.contains("Extract auth") && !failed.contains("stale discovery failed"), "{failed}");

    press(&mut f.app, KeyCode::Char('R'));
    let retry = f.action_range_request(Some(oid('d')));
    assert!(f.app.handle_git_result(retry, Ok(graph_page(true))));
    highlighted(&f.app, "Extract auth");
    keys(&mut f.app, [KeyCode::Esc, KeyCode::Esc, KeyCode::Esc]);
    assert_eq!(f.app.ui.mode, Mode::Normal);
    assert_eq!((f.app.selected_row(), f.app.view.origin, f.app.view.cursor, f.app.spec.clone()), initial);
    assert!(f.app.ui.command_history.is_empty() && f.app.ui.search_history.is_empty());
    assert!(f.rx.try_recv().is_err());
    f.assert_target_a();
}

#[test]
fn git_actions_preserves_bare_commands_and_native_picker_selection() {
    let mut f = Fixture::new(false);
    for (text, usage) in [("compare", COMPARE_USAGE), ("tree", cmdline::TREE_USAGE)] {
        command(&mut f.app, text);
        assert_eq!(f.app.ui.flash.as_deref(), Some(usage));
        assert_eq!(f.app.ui.mode, Mode::Normal);
    }
    assert!(f.rx.try_recv().is_err());
    command(&mut f.app, "checkout");
    assert_eq!(f.app.ui.mode, Mode::Context);
    keys(&mut f.app, [KeyCode::Down, KeyCode::Enter]);
    assert_eq!(f.app.model.roots[f.app.target].path, f.b.0);
    assert_eq!(f.app.spec.activity, ActivityScope::All);
    f.select_event(f.event_b);
    command(&mut f.app, "scope");
    assert_eq!(f.app.ui.mode, Mode::Context);
    press(&mut f.app, KeyCode::Enter);
    assert_eq!(f.app.ui.mode, Mode::Detail);
    assert_eq!(f.app.spec.activity, ActivityScope::All, "ordinary scope starts at the applied scope, not the event");
}
