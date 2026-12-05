use super::tests::{command, screen_at, screen_at_size, test_app_with_roots, ts};
use super::*;
use antty::compare::{COMPARE_USAGE, EndpointSpec};
use antty::context::{CheckoutId, EventContext, HeadState, Oid, TimeEvidence};
use antty::git::{ActionCommit, ActionRangePage, ActionRef, ActionRefs, ActionSide, GitAnswer, GitRequest};
use antty::model::{EventDetail, FileEvent, Model, Scope, TouchKind, TouchSource};
use antty::moves::FileTarget;
use antty::tree::{FileOwner, NodeKey};
use ratatui::backend::{Backend, TestBackend};
use ratatui::layout::Rect;
use ratatui::style::Color;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

const PATH: &str = "shared name.rs";

struct Checkouts {
    app: App,
    requests: mpsc::Receiver<GitRequest>,
    dir: PathBuf,
}

impl Checkouts {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("antty-git-action-prompt-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let roots = ["alpha", "beta"]
            .into_iter()
            .map(|name| {
                let root = dir.join(name);
                fs::create_dir(&root).unwrap();
                fs::write(root.join(PATH), name).unwrap();
                root.canonicalize().unwrap()
            })
            .collect();
        let mut app = test_app_with_roots(roots, &dir.join("state"));
        app.update_layout(Rect::new(0, 0, 80, 24));
        let (tx, requests) = mpsc::channel();
        app.git_tx = Some(tx);
        Self { app, requests, dir }
    }

    fn checkout(&self, root: usize) -> CheckoutId {
        CheckoutId(self.app.model.roots[root].path.clone())
    }

    fn no_requests(&self) {
        assert!(matches!(self.requests.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    fn expect_compare(&self, root: usize, from: &str, to: &str) {
        let GitRequest::Compare { checkout, endpoints, .. } = self.requests.try_recv().expect("compare request") else {
            panic!("expected a comparison, not another Git query");
        };
        assert_eq!(checkout, self.checkout(root));
        assert_eq!(endpoints, [EndpointSpec::Ref(from.into()), EndpointSpec::Ref(to.into())]);
        assert_eq!(self.app.ui.mode, Mode::Compare);
        assert_eq!(self.app.target, 0);
        assert!(self.app.ui.git_actions.is_none());
        self.no_requests();
    }

    fn select_shared_file(&mut self) {
        self.app.ui.selected = self
            .app
            .rows
            .iter()
            .position(|row| {
                matches!(
                    row,
                    Row::Node(i) if matches!(&self.app.tree.nodes[*i].key,
                        NodeKey::File { owner: FileOwner::Merged, rel, .. } if rel == Path::new(PATH))
                )
            })
            .expect("visible merged leaf");
    }

    fn choose_file_action_for_beta(&mut self, down: usize, label: &str) {
        press(&mut self.app, KeyCode::Char(';'));
        for _ in 0..down {
            press(&mut self.app, KeyCode::Down);
        }
        press(&mut self.app, KeyCode::Enter);
        let shown = screen_at(&self.app, 80);
        assert!(shown.contains(label) && shown.contains(&format!("alpha · {PATH}")), "{shown}");
        press(&mut self.app, KeyCode::Down);
        let shown = screen_at(&self.app, 80);
        assert!(shown.contains(&format!("▸ beta · {PATH}")), "{shown}");
        assert!(self.app.launch.is_none());
    }

    fn open_graph(&mut self, pins: &Pins) {
        self.open_graph_with(pins, Vec::new());
    }

    fn open_graph_with(&mut self, pins: &Pins, extra: Vec<ActionRef>) {
        self.app.ui.selected = self.app.rows.iter().position(|row| *row == Row::Section("files")).unwrap();
        press(&mut self.app, KeyCode::Char(';'));
        press(&mut self.app, KeyCode::Enter);
        self.no_requests();
        press(&mut self.app, KeyCode::Down);
        press(&mut self.app, KeyCode::Enter);
        let GitRequest::ActionRefs { request_id, checkout } = self.requests.try_recv().expect("ref discovery") else {
            panic!("expected ref discovery");
        };
        assert_eq!(checkout, self.checkout(1));
        let mut refs = vec![
            ActionRef { full_ref: "refs/heads/main".into(), display: "main".into(), commit: pins.base.clone() },
            ActionRef { full_ref: "refs/heads/topic".into(), display: "topic".into(), commit: pins.tip.clone() },
        ];
        refs.extend(extra);
        assert!(self.app.handle_git_result(
            request_id,
            Ok(GitAnswer::ActionRefs(Arc::new(ActionRefs {
                head: HeadState::Symbolic { full_ref: "refs/heads/topic".into(), commit: Some(pins.tip.clone()) },
                refs,
                remote_defaults: Vec::new(),
            })))
        ));
        let GitRequest::ActionRange { request_id, checkout, tip, base, skip } =
            self.requests.try_recv().expect("comparison range")
        else {
            panic!("expected a comparison range");
        };
        assert_eq!((checkout, tip, base, skip), (self.checkout(1), pins.tip.clone(), Some(pins.base.clone()), 0));
        let commit = |oid: &Oid, parents, subject: &str, side| ActionCommit {
            oid: oid.clone(),
            parents,
            subject: subject.into(),
            committed: Some(ts(5).fixed_offset()),
            side,
            shallow: false,
        };
        let tip = commit(&pins.tip, vec![pins.common.clone()], "Topic changes", ActionSide::Tip);
        let base = commit(&pins.base, vec![pins.common.clone()], "Main advances", ActionSide::Base);
        let common = commit(&pins.common, Vec::new(), "Shared point", ActionSide::Ancestry);
        assert!(self.app.handle_git_result(
            request_id,
            Ok(GitAnswer::ActionRange(Arc::new(ActionRangePage {
                tip: pins.tip.clone(),
                base: Some(pins.base.clone()),
                common_bases: vec![pins.common.clone()],
                commits: vec![tip.clone(), base.clone()],
                summaries: vec![tip, base, common],
                next_skip: None,
            })))
        ));
        assert_eq!(self.app.target, 0);
        self.no_requests();
    }
}

impl Drop for Checkouts {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn git_actions_footers_keep_esc_back_and_graph_keys_at_60_columns() {
    let mut fx = Checkouts::new();
    fx.open_graph(&Pins::new(40));
    fx.app.update_layout(Rect::new(0, 0, 60, 20));
    for keys in [&[][..], &[KeyCode::Char('b')], &[KeyCode::Esc, KeyCode::Char('m')]] {
        for &key in keys {
            press(&mut fx.app, key);
        }
        let shown = screen_at_size(&fx.app, 60, 20);
        assert!(shown.contains("Esc back"), "{shown}");
        if keys.is_empty() {
            assert!(shown.contains("m mode · : edit · Esc back"), "{shown}");
        }
    }
}

#[test]
fn git_actions_target_checkout_cue_in_status_and_prompt() {
    let mut fx = Checkouts::new();
    fx.app.target = 1;
    let shown = screen_at(&fx.app, 80);
    assert!(shown.lines().last().unwrap().contains("target:beta"), "{shown}");
    press(&mut fx.app, KeyCode::Char(':'));
    assert_prompt(&fx.app, "[target: beta] :");
    press(&mut fx.app, KeyCode::Esc);

    fx.app.target = 0;
    let shown = screen_at(&fx.app, 80);
    assert!(!shown.lines().last().unwrap().contains("target:"), "{shown}");
    press(&mut fx.app, KeyCode::Char(':'));
    assert_prompt(&fx.app, ":");
}

#[test]
fn git_actions_long_refs_keep_their_ids_and_endings_at_80_columns() {
    let mut fx = Checkouts::new();
    let refs = [('d', "earlier"), ('e', "later")]
        .map(|(hex, suffix)| {
            let display = format!("topic/{}-{suffix}", "a".repeat(50));
            ActionRef {
                full_ref: format!("refs/heads/{display}"),
                display,
                commit: Oid::parse(&hex.to_string().repeat(40)).unwrap(),
            }
        })
        .to_vec();
    fx.open_graph_with(&Pins::new(40), refs);
    press(&mut fx.app, KeyCode::Char('b'));
    for width in [80, 60] {
        fx.app.update_layout(Rect::new(0, 0, width, 24));
        let shown = screen_at(&fx.app, width);
        for (oid, suffix) in [("ddddddd", "-earlier"), ("eeeeeee", "-later")] {
            let prefix = format!("{oid}  topic/");
            let row = shown
                .lines()
                .find(|row| row.trim_start_matches(['│', '▸', ' ']).starts_with(&prefix))
                .unwrap_or_else(|| panic!("missing {prefix}:\n{shown}"));
            assert!(row.contains(suffix) && (width == 80 || row.contains('…')), "{row}");
        }
    }
}

#[test]
fn git_actions_highlighted_revision_distinguishes_long_refs_at_the_same_commit() {
    let mut fx = Checkouts::new();
    let names = ['X', 'Y'].map(|middle| format!("topic/{a}{middle}{a}-same", a = "a".repeat(30)));
    let commit = Oid::parse(&"d".repeat(40)).unwrap();
    let refs = names
        .iter()
        .map(|name| ActionRef { full_ref: format!("refs/heads/{name}"), display: name.clone(), commit: commit.clone() })
        .collect();
    fx.open_graph_with(&Pins::new(40), refs);
    press(&mut fx.app, KeyCode::Char('b'));

    let rows = fx.app.ui.git_actions.as_ref().unwrap().view(&fx.app.as_ref(), 78, 21).len;
    let expected = names.map(|name| format!("refs/heads/{name} @ ddddddd"));
    let mut shown = [false; 2];
    for _ in 0..rows {
        let screen = screen_at(&fx.app, 80);
        let flattened: String = screen.lines().map(|line| line.trim_matches('│').trim_end()).collect();
        for (found, identity) in shown.iter_mut().zip(&expected) {
            *found |= flattened.contains(identity);
        }
        press(&mut fx.app, KeyCode::Down);
    }
    for (found, identity) in shown.into_iter().zip(expected) {
        assert!(found, "highlighting the revision never displayed {identity}");
    }

    for height in [12, 9] {
        fx.app.update_layout(Rect::new(0, 0, 80, height));
        press(&mut fx.app, KeyCode::Home);
        let mut checked = 0;
        for _ in 0..rows {
            let screen = screen_at_size(&fx.app, 80, height);
            if screen.contains("▸ ddddddd  topic/") {
                assert!(screen.contains("-same @ ddddddd"), "{screen}");
                checked += 1;
            }
            press(&mut fx.app, KeyCode::Down);
        }
        assert_eq!(checked, 2, "both refs must be highlighted on the short screen");
    }
}

#[test]
fn git_actions_manual_endpoint_retitles_graph_and_m_marks_applied_question() {
    let mut fx = Checkouts::new();
    fx.open_graph(&Pins::new(40));
    let shown = screen_at(&fx.app, 80);
    assert!(shown.contains("Since the branches diverged"), "{shown}");

    press(&mut fx.app, KeyCode::Char('m'));
    let shown = screen_at(&fx.app, 80);
    assert!(shown.contains("▸ Since the branches diverged · applied"), "{shown}");
    press(&mut fx.app, KeyCode::Esc);

    press(&mut fx.app, KeyCode::Down);
    press(&mut fx.app, KeyCode::Char('t'));
    let shown = screen_at(&fx.app, 80);
    assert!(shown.contains("Custom endpoints · m resets to a question"), "{shown}");
    assert!(!shown.contains("Since the branches diverged"), "{shown}");

    press(&mut fx.app, KeyCode::Char('m'));
    let shown = screen_at(&fx.app, 80);
    assert!(shown.contains("Custom endpoints apply; choosing a question resets them"), "{shown}");
    press(&mut fx.app, KeyCode::Enter);
    let shown = screen_at(&fx.app, 80);
    assert!(shown.contains("Since the branches diverged"), "{shown}");
    assert!(shown.lines().any(|row| row.contains("Topic changes") && row.contains("TO")), "{shown}");

    press(&mut fx.app, KeyCode::Char('m'));
    press(&mut fx.app, KeyCode::Down);
    press(&mut fx.app, KeyCode::Enter);
    press(&mut fx.app, KeyCode::Char('m'));
    let shown = screen_at(&fx.app, 80);
    assert!(shown.contains("▸ Compare the two tips now · applied"), "{shown}");
}

struct Pins {
    common: Oid,
    base: Oid,
    tip: Oid,
}

impl Pins {
    fn new(digits: usize) -> Self {
        Self {
            common: Oid::parse(&"a".repeat(digits)).unwrap(),
            base: Oid::parse(&"b".repeat(digits)).unwrap(),
            tip: Oid::parse(&format!("{}0123456789abcdef", "c".repeat(digits - 16))).unwrap(),
        }
    }

    fn line(&self) -> String {
        format!("compare ref:{} ref:{}", self.common.as_str(), self.tip.as_str())
    }
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
}

fn ctrl(app: &mut App, c: char) {
    app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
}

fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        press(app, KeyCode::Char(c));
    }
}

fn assert_prompt(app: &App, prefix: &str) {
    let shown = screen_at(app, 80);
    let status = shown.lines().last().unwrap();
    assert!(status.starts_with(prefix), "{status}");
}

fn assert_graph(shown: &str) {
    assert!(shown.contains("Checkout: beta"), "{shown}");
    assert!(shown.lines().any(|line| line.contains("Topic changes") && line.contains("TO")), "{shown}");
    assert!(shown.lines().any(|line| line.contains("Shared point") && line.contains("FROM")), "{shown}");
}

#[test]
fn git_actions_unchanged_edit_runs_bound_compare_then_typed_compare_uses_target() {
    let mut fx = Checkouts::new();
    let pins = Pins::new(40);
    fx.open_graph(&pins);
    let origin = (fx.app.ui.selected, fx.app.view.cursor, fx.app.spec.clone());
    press(&mut fx.app, KeyCode::Char(':'));
    assert_eq!(fx.app.ui.cmdline.as_ref().unwrap().text, pins.line());
    assert_prompt(&fx.app, "[beta] :");
    assert!(fx.app.ui.command_history.is_empty());
    fx.no_requests();
    press(&mut fx.app, KeyCode::Enter);
    fx.expect_compare(1, pins.common.as_str(), pins.tip.as_str());
    assert_eq!(fx.app.ui.command_history, [pins.line()]);
    press(&mut fx.app, KeyCode::Esc);
    assert_eq!(fx.app.ui.mode, Mode::Normal);
    assert_eq!((fx.app.ui.selected, fx.app.view.cursor, fx.app.spec.clone()), origin);

    command(&mut fx.app, "compare ref:main ref:feat/auth");
    fx.expect_compare(0, "main", "feat/auth");
}

#[test]
fn git_actions_edited_compare_arguments_keep_checkout() {
    let mut fx = Checkouts::new();
    let pins = Pins::new(40);
    fx.open_graph(&pins);
    press(&mut fx.app, KeyCode::Char(':'));
    ctrl(&mut fx.app, 'w');
    type_text(&mut fx.app, pins.base.as_str());
    assert_prompt(&fx.app, "[beta] :");
    press(&mut fx.app, KeyCode::Enter);
    fx.expect_compare(1, pins.common.as_str(), pins.base.as_str());
    assert_eq!(fx.app.ui.command_history, [format!("compare ref:{} ref:{}", pins.common.as_str(), pins.base.as_str())]);
}

#[test]
fn git_actions_changed_verb_runs_in_current_target() {
    let mut fx = Checkouts::new();
    fx.open_graph(&Pins::new(40));
    press(&mut fx.app, KeyCode::Char(':'));
    ctrl(&mut fx.app, 'u');
    type_text(&mut fx.app, "tree ref main");
    assert_prompt(&fx.app, "[current target: alpha] :tree ref main");
    press(&mut fx.app, KeyCode::Enter);
    let GitRequest::ResolveTree { checkout, revision, .. } = fx.requests.try_recv().expect("tree request") else {
        panic!("changed verb should open a tree, not compare");
    };
    assert_eq!((checkout, revision.as_str()), (fx.checkout(0), "main"));
    assert_eq!(fx.app.ui.mode, Mode::Normal);
    assert_eq!(fx.app.ui.command_history, ["tree ref main"]);
    fx.no_requests();
}

#[test]
fn git_actions_recalled_compare_releases_checkout_binding() {
    let mut fx = Checkouts::new();
    let pins = Pins::new(40);
    // History matches by prefix; trailing space distinguishes the recalled text while keeping the same verb and pins.
    let recalled = format!("{} ", pins.line());
    command(&mut fx.app, &recalled);
    fx.expect_compare(0, pins.common.as_str(), pins.tip.as_str());
    press(&mut fx.app, KeyCode::Esc);
    fx.open_graph(&pins);
    press(&mut fx.app, KeyCode::Char(':'));
    assert_prompt(&fx.app, "[beta] :");
    press(&mut fx.app, KeyCode::Up);
    assert_eq!(fx.app.ui.cmdline.as_ref().unwrap().text, recalled);
    assert_prompt(&fx.app, "[current target: alpha] :");
    press(&mut fx.app, KeyCode::Enter);
    fx.expect_compare(0, pins.common.as_str(), pins.tip.as_str());
    assert_eq!(fx.app.ui.command_history, [recalled]);
}

#[test]
fn git_actions_invalid_edit_and_prompt_cancellations_keep_graph() {
    let mut fx = Checkouts::new();
    let pins = Pins::new(40);
    fx.open_graph(&pins);
    let origin = (fx.app.ui.selected, fx.app.view.cursor, fx.app.spec.clone());
    press(&mut fx.app, KeyCode::Down);

    press(&mut fx.app, KeyCode::Char(':'));
    ctrl(&mut fx.app, 'u');
    type_text(&mut fx.app, "compare ref:");
    press(&mut fx.app, KeyCode::Enter);
    assert_eq!(fx.app.ui.flash.as_deref(), Some(COMPARE_USAGE));
    assert!(fx.app.ui.command_history.is_empty());
    fx.no_requests();
    assert_graph(&screen_at(&fx.app, 80));

    for cancel in [KeyCode::Esc, KeyCode::Char('c'), KeyCode::Backspace] {
        press(&mut fx.app, KeyCode::Char(':'));
        assert_eq!(fx.app.ui.cmdline.as_ref().unwrap().text, pins.line());
        assert_prompt(&fx.app, "[beta] :");
        match cancel {
            KeyCode::Char('c') => ctrl(&mut fx.app, 'c'),
            KeyCode::Backspace => {
                ctrl(&mut fx.app, 'u');
                assert!(fx.app.ui.cmdline.as_ref().unwrap().text.is_empty());
                press(&mut fx.app, KeyCode::Backspace);
            }
            _ => press(&mut fx.app, cancel),
        }
        assert_eq!(fx.app.ui.mode, Mode::GitActions);
        assert!(fx.app.ui.cmdline.is_none());
        let graph = screen_at(&fx.app, 80);
        assert_graph(&graph);
        assert!(graph.lines().any(|line| line.contains("▸") && line.contains("Main advances")), "{graph}");
        assert!(fx.app.ui.command_history.is_empty());
        fx.no_requests();
    }
    for _ in 0..3 {
        press(&mut fx.app, KeyCode::Esc);
    }
    assert_eq!(fx.app.ui.mode, Mode::Normal);
    assert_eq!(fx.app.target, 0);
    assert_eq!((fx.app.ui.selected, fx.app.view.cursor, fx.app.spec.clone()), origin);
}

#[test]
fn git_actions_sha256_prompt_keeps_checkout_tail_and_colorless_endpoint_marks() {
    let mut fx = Checkouts::new();
    let pins = Pins::new(64);
    fx.app.ui.no_color = true;
    fx.open_graph(&pins);
    let shown = screen_at(&fx.app, 80);
    assert_graph(&shown);
    assert!(shown.lines().any(|line| line.contains("▸") && line.contains("Topic changes")), "{shown}");
    press(&mut fx.app, KeyCode::Down);
    let shown = screen_at(&fx.app, 80);
    assert_graph(&shown);
    assert!(shown.lines().any(|line| line.contains("▸") && line.contains("Main advances")), "{shown}");
    press(&mut fx.app, KeyCode::Char(':'));
    assert_eq!(fx.app.ui.cmdline.as_ref().unwrap().text, pins.line());
    assert_graph(&screen_at(&fx.app, 80));

    let mut terminal = ratatui::Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| ui::draw(frame, &fx.app.as_ref())).unwrap();
    let cells = terminal.backend().buffer().content();
    let status: String = cells[cells.len() - 80..].iter().map(|cell| cell.symbol()).collect();
    assert!(status.starts_with("[beta] :…") && status.trim_end().ends_with(pins.tip.as_str()), "{status}");
    assert!(cells.iter().all(|cell| cell.fg == Color::Reset && cell.bg == Color::Reset));
    let cursor = terminal.backend_mut().get_cursor_position().unwrap();
    assert_eq!((usize::from(cursor.x), cursor.y), (unicode_width::UnicodeWidthStr::width(status.trim_end()), 23));
    assert!(cursor.x < 80);
    press(&mut fx.app, KeyCode::Enter);
    fx.expect_compare(1, pins.common.as_str(), pins.tip.as_str());
}

#[test]
fn git_actions_file_review_matches_d_checkout_and_answers() {
    let mut fx = Checkouts::new();
    fx.select_shared_file();
    let origin = (fx.app.ui.selected, fx.app.view.cursor, fx.app.spec.clone());
    for launcher in [false, true] {
        if launcher {
            press(&mut fx.app, KeyCode::Char(';'));
            assert!(screen_at(&fx.app, 80).contains("▸ Compare this file"));
            press(&mut fx.app, KeyCode::Enter);
        } else {
            press(&mut fx.app, KeyCode::Char('d'));
        }
        assert_eq!(fx.app.ui.mode, Mode::FileReview);
        let shown = screen_at(&fx.app, 120);
        assert!(shown.contains(&format!("Choose a checkout for {PATH}")), "{shown}");
        assert!(shown.contains("alpha · on disk") && shown.contains("beta · on disk"), "{shown}");
        fx.no_requests();
        press(&mut fx.app, KeyCode::Down);
        press(&mut fx.app, KeyCode::Enter);
        let GitRequest::FileHead { request_id, checkout } = fx.requests.try_recv().expect("chosen checkout's HEAD")
        else {
            panic!("expected the native file review query");
        };
        assert_eq!(checkout, fx.checkout(1));
        fx.app.handle_git_result(request_id, Ok(GitAnswer::Head(HeadState::Detached(Pins::new(40).tip))));
        let shown = screen_at(&fx.app, 120);
        for answer in ["Recorded changes", "Uncommitted changes", "Commits affecting this path"] {
            assert!(shown.contains(answer), "missing {answer}: {shown}");
        }
        press(&mut fx.app, KeyCode::Esc);
        press(&mut fx.app, KeyCode::Esc);
        assert_eq!(fx.app.ui.mode, Mode::Normal);
        assert_eq!(fx.app.target, 0);
        assert_eq!((fx.app.ui.selected, fx.app.view.cursor, fx.app.spec.clone()), origin);
        assert!(fx.app.ui.command_history.is_empty());
    }
}

#[test]
fn git_actions_moves_uses_explicit_owner_on_merged_file() {
    let mut fx = Checkouts::new();
    for (root, destination) in [(0, "moved-in-alpha.rs"), (1, "moved-in-beta.rs")] {
        fx.app.model.push_event(FileEvent {
            who: Model::YOU,
            rel: PATH.into(),
            scope: Scope::Project(root),
            kind: TouchKind::Write,
            source: TouchSource::Tool("move".into()),
            start: ts(1),
            end: ts(2),
            tool_call_id: None,
            detail: EventDetail::Moved { to: FileTarget::project(root, destination) },
            context: EventContext::Unknown,
            time_evidence: TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        });
    }
    fx.app.rebuild();
    fx.select_shared_file();
    fx.choose_file_action_for_beta(1, "Follow this file's moves");
    press(&mut fx.app, KeyCode::Enter);
    assert_eq!(fx.app.ui.mode, Mode::Moves);
    let moves = fx.app.ui.moves.as_ref().unwrap();
    assert_eq!(moves.chain.end(), &FileTarget::project(1, PATH));
    press(&mut fx.app, KeyCode::Enter);
    assert_eq!(fx.app.ui.moves.as_ref().unwrap().chain.end(), &FileTarget::project(1, "moved-in-beta.rs"));
    press(&mut fx.app, KeyCode::Esc);
    assert_eq!(fx.app.ui.mode, Mode::Normal);
    assert_eq!(fx.app.target, 0);
    assert_eq!(fx.app.ui.command_history, ["followmoves"]);
    assert!(fx.app.launch.is_none());
    fx.no_requests();
}

#[cfg(unix)]
#[test]
fn git_actions_live_edit_refuses_missing_and_symlink_paths_in_chosen_checkout() {
    let mut fx = Checkouts::new();
    fx.select_shared_file();
    let root = fx.checkout(1).0;
    let path = root.join(PATH);
    // Keep alpha's valid copy and beta's listed leaf; neither permits an implicit fallback to alpha.
    fs::remove_file(&path).unwrap();
    fx.choose_file_action_for_beta(2, "Open live file in editor");
    press(&mut fx.app, KeyCode::Enter);
    let missing = format!("no live file at {PATH} (checkout {})", root.display());
    assert_eq!(fx.app.ui.flash.as_deref(), Some(missing.as_str()));
    assert!(fx.app.launch.is_none());

    std::os::unix::fs::symlink(fx.checkout(0).0.join(PATH), &path).unwrap();
    fx.choose_file_action_for_beta(2, "Open live file in editor");
    press(&mut fx.app, KeyCode::Enter);
    let symlink = format!("live path is a symlink, not opened: {PATH}");
    assert_eq!(fx.app.ui.flash.as_deref(), Some(symlink.as_str()));
    assert!(fx.app.launch.is_none());
    assert_eq!(fx.app.ui.mode, Mode::Normal);
    assert_eq!(fx.app.target, 0);
    assert_eq!(fx.app.ui.command_history, ["edit-live"]);
    fx.no_requests();
}

#[test]
fn git_actions_context_toggle_does_not_open_live_editor() {
    let mut fx = Checkouts::new();
    fx.select_shared_file();
    fx.app.ui.sidebar = ui::Sidebar::Off;
    for (label, requested) in [("Show context panel", true), ("Hide context panel", false)] {
        press(&mut fx.app, KeyCode::Char(';'));
        press(&mut fx.app, KeyCode::End);
        assert!(screen_at(&fx.app, 80).contains(&format!("▸ {label}")));
        press(&mut fx.app, KeyCode::Enter);
        assert_eq!(fx.app.ui.sidebar.context_requested(), requested);
        assert_eq!(fx.app.ui.mode, Mode::Normal);
        assert!(fx.app.launch.is_none());
    }
    assert_eq!(fx.app.ui.command_history, ["context"]);
    fx.no_requests();
}
