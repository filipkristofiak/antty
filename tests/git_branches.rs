//! End-to-end checkout observation, journal replay and projection tests against real Git.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use antty::attrib::Attributor;
use antty::context::{
    AttributionEvidence, CheckoutContext, CheckoutId, CheckoutTransition, ContentFacts, ContentState, ContextId,
    EventContext, HeadState, ObservationBatch, ObservationEvidence, Oid, PathKind, PathPresence, PathSample, SampleId,
    TransitionReason,
};
use antty::context_log::{self, Journal, WatchRecord};
use antty::git::{self, Observer, ObserverCommand};
use antty::model::{FsChange, Model, Ts};
use antty::sessions::Msg;

const MILESTONE: Duration = Duration::from_secs(30);

/// A unique test directory, removed on drop (including after a failed assertion).
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("antty-git-branches-test-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run Git with a fixed identity and no user, system, hook or signing configuration.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "antty test")
        .env("GIT_AUTHOR_EMAIL", "antty@example.invalid")
        .env("GIT_COMMITTER_NAME", "antty test")
        .env("GIT_COMMITTER_EMAIL", "antty@example.invalid")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

fn repo_with_branches(base: &Path) -> PathBuf {
    let repo = base.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("a.txt"), "main\n").unwrap();
    git(&repo, &["add", "a.txt"]);
    git(&repo, &["commit", "-qm", "A"]);
    git(&repo, &["switch", "-qc", "feature"]);
    std::fs::write(repo.join("a.txt"), "feature\n").unwrap();
    git(&repo, &["commit", "-qam", "B"]);
    git(&repo, &["switch", "-q", "main"]);
    repo
}

/// Drives a real observer and keeps every batch it publishes.
struct Probe {
    observer: Observer,
    rx: Receiver<Msg>,
    batches: Vec<ObservationBatch>,
    notices: Vec<String>,
    stopped: bool,
}

impl Probe {
    fn spawn(roots: &[PathBuf], state: &Path) -> Self {
        let (tx, rx) = mpsc::sync_channel(256);
        let roots = roots.iter().map(|root| (root.clone(), Vec::new())).collect();
        let observer = git::spawn_observer(roots, state.to_path_buf(), tx);
        Self { observer, rx, batches: Vec::new(), notices: Vec::new(), stopped: false }
    }

    fn pump(&mut self, wait: Duration) {
        match self.rx.recv_timeout(wait) {
            Ok(Msg::Observation(batch)) => self.batches.push(batch),
            Ok(Msg::Notice(notice)) => self.notices.push(notice),
            Ok(Msg::ObserverStopped) => self.stopped = true,
            Ok(_) | Err(_) => {}
        }
    }

    /// Wait for an observed milestone; failing to see it is a test failure, not a pass.
    fn until(&mut self, what: &str, done: impl Fn(&[ObservationBatch]) -> bool) {
        let deadline = Instant::now() + MILESTONE;
        while !done(&self.batches) {
            assert!(
                Instant::now() < deadline,
                "milestone not observed within 30s: {what}; notices: {:?}",
                self.notices
            );
            self.pump(Duration::from_millis(50));
        }
    }

    fn finish(mut self) -> Result<(), String> {
        self.observer.commands.send(ObserverCommand::FlushAndStop).unwrap();
        let deadline = Instant::now() + MILESTONE;
        loop {
            if let Ok(result) = self.observer.flushed.try_recv() {
                return result;
            }
            assert!(Instant::now() < deadline, "observer did not acknowledge flush");
            self.pump(Duration::from_millis(20));
        }
    }
}

fn context_for(batches: &[ObservationBatch], root: &Path, matches: impl Fn(&HeadState) -> bool) -> Vec<ContextId> {
    let mut ids = Vec::new();
    for c in batches.iter().flat_map(|b| &b.contexts) {
        if c.checkout.0 == root && matches(&c.head) && !ids.contains(&c.id) {
            ids.push(c.id);
        }
    }
    ids
}

fn on_branch(name: &'static str) -> impl Fn(&HeadState) -> bool {
    move |head| matches!(head, HeadState::Symbolic { full_ref, commit: Some(_) } if full_ref == &format!("refs/heads/{name}"))
}

fn contexts_in_order(batches: &[ObservationBatch], root: &Path) -> Vec<(ContextId, HeadState)> {
    let mut seen: Vec<(ContextId, HeadState)> = Vec::new();
    for c in batches.iter().flat_map(|b| &b.contexts) {
        if c.checkout.0 == root && !seen.iter().any(|(id, _)| *id == c.id) {
            seen.push((c.id, c.head.clone()));
        }
    }
    seen
}

#[test]
fn phase1_switch_and_return_records_three_intervals_and_replays_them() {
    let tmp = TempDir::new("switch");
    let repo = repo_with_branches(&tmp.0);
    let side = tmp.0.join("side");
    git(&repo, &["worktree", "add", "-q", "-b", "side", side.to_str().unwrap()]);
    let side = side.canonicalize().unwrap();
    let state = tmp.0.join("state");
    let mut probe = Probe::spawn(&[repo.clone(), side.clone()], &state);

    probe.until("initial main context", |b| !context_for(b, &repo, on_branch("main")).is_empty());
    probe.until("initial side context", |b| !context_for(b, &side, on_branch("side")).is_empty());
    git(&repo, &["switch", "-q", "feature"]);
    probe.until("feature context", |b| !context_for(b, &repo, on_branch("feature")).is_empty());
    git(&repo, &["switch", "-q", "main"]);
    probe.until("second main context", |b| context_for(b, &repo, on_branch("main")).len() == 2);

    let order = contexts_in_order(&probe.batches, &repo);
    let refs: Vec<_> = order
        .iter()
        .map(|(_, head)| match head {
            HeadState::Symbolic { full_ref, .. } => full_ref.as_str(),
            _ => "?",
        })
        .collect();
    assert_eq!(refs, ["refs/heads/main", "refs/heads/feature", "refs/heads/main"], "A→B→A is three intervals");
    assert_ne!(order[0].0, order[2].0, "returning to main does not resume the first interval");

    // Switching `repo` is invisible to the linked checkout.
    assert_eq!(contexts_in_order(&probe.batches, &side).len(), 1);
    assert!(
        probe
            .batches
            .iter()
            .flat_map(|b| &b.transitions)
            .all(|t| t.checkout.0 != side || t.reason == TransitionReason::RecordingStarted),
        "side checkout has no transition from repo's switches"
    );

    probe.finish().unwrap();
    let replay = context_log::load(&state, &[repo.clone(), side.clone()]);
    assert!(replay.notices.is_empty(), "clean journal replays without notices: {:?}", replay.notices);
    let replayed = contexts_in_order(&replay.batches, &repo);
    assert_eq!(
        replayed.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        order.iter().map(|(id, _)| *id).collect::<Vec<_>>()
    );
}

#[test]
fn phase1_stat_only_refresh_and_packed_refs_keep_the_interval() {
    let tmp = TempDir::new("stat");
    let repo = repo_with_branches(&tmp.0);
    let mut probe = Probe::spawn(std::slice::from_ref(&repo), &tmp.0.join("state"));
    probe.until("initial main context", |b| !context_for(b, &repo, on_branch("main")).is_empty());

    let file = std::fs::File::options().write(true).open(repo.join("a.txt")).unwrap();
    file.set_modified(std::time::SystemTime::now() + Duration::from_secs(5)).unwrap();
    git(&repo, &["update-index", "--refresh"]);
    git(&repo, &["pack-refs", "--all"]);
    let after = chrono::Utc::now();
    probe.until("a watermark after the refresh", |b| b.iter().any(|b| b.watermark.is_some_and(|w| w > after)));

    let transitions: Vec<_> = probe.batches.iter().flat_map(|b| &b.transitions).map(|t| t.reason).collect();
    let gaps: Vec<_> = probe.batches.iter().flat_map(|b| &b.gaps).map(|g| g.reason.clone()).collect();
    assert_eq!(
        contexts_in_order(&probe.batches, &repo).len(),
        1,
        "stat refresh and packing are not transitions; transitions {transitions:?}, gaps {gaps:?}"
    );
    assert!(probe.batches.iter().flat_map(|b| &b.transitions).all(|t| t.reason == TransitionReason::RecordingStarted));
    probe.finish().unwrap();
}

#[test]
fn phase1_brief_git_locks_are_waited_out_and_held_ones_fail() {
    use git::FilePairSource::HeadWork;
    let tmp = TempDir::new("locks");
    let (tx, rx) = mpsc::sync_channel(8);
    let worker = git::spawn_queries(tx);
    let repo = repo_with_branches(&tmp.0);
    let lock = repo.join(".git/packed-refs.lock");

    std::fs::write(&lock, "").unwrap();
    let release = {
        let lock = lock.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            std::fs::remove_file(lock).unwrap();
        })
    };
    let pair = file_pair(&worker, &rx, &repo, "a.txt", HeadWork, 1);
    release.join().unwrap();
    assert!(pair.is_ok(), "a lock released within the wait is routine Git work: {:?}", pair.err());

    std::fs::write(&lock, "").unwrap();
    let err = file_pair(&worker, &rx, &repo, "a.txt", HeadWork, 2).unwrap_err();
    assert!(err.contains("Git lock present"), "a lock held past the wait still fails: {err}");
}

#[test]
fn phase1_unborn_rename_and_detached_heads_are_distinct_evidence() {
    let tmp = TempDir::new("heads");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    let mut probe = Probe::spawn(std::slice::from_ref(&repo), &tmp.0.join("state"));
    let unborn =
        |h: &HeadState| matches!(h, HeadState::Symbolic { full_ref, commit: None } if full_ref == "refs/heads/main");
    probe.until("verified unborn main", |b| !context_for(b, &repo, unborn).is_empty());

    git(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
    probe.until("born main", |b| !context_for(b, &repo, on_branch("main")).is_empty());
    git(&repo, &["branch", "-m", "main", "trunk"]);
    probe.until("renamed branch", |b| !context_for(b, &repo, on_branch("trunk")).is_empty());
    git(&repo, &["switch", "-q", "--detach"]);
    probe.until("detached HEAD", |b| !context_for(b, &repo, |h| matches!(h, HeadState::Detached(_))).is_empty());

    // A renamed branch is a new observed label, never an alias of the old one.
    assert_eq!(contexts_in_order(&probe.batches, &repo).len(), 4);
    probe.finish().unwrap();
}

#[test]
fn phase1_quit_before_classification_persists_the_change_once() {
    let tmp = TempDir::new("quit");
    let repo = repo_with_branches(&tmp.0);
    let state = tmp.0.join("state");
    let mut probe = Probe::spawn(std::slice::from_ref(&repo), &state);
    probe.until("initial main context", |b| !context_for(b, &repo, on_branch("main")).is_empty());

    std::fs::write(repo.join("note.txt"), "hello\n").unwrap();
    let is_note = |b: &ObservationBatch| b.observed.iter().any(|o| o.raw.path.ends_with("note.txt"));
    probe.until("checked note.txt notification", |b| b.iter().any(is_note));

    // Same order as the application: evidence first, then the attributor, and an
    // orderly quit long before the classification delay elapses.
    let mut model = Model::new(vec![repo.clone()]);
    let mut attributor = Attributor::new();
    let mut receipts = Vec::new();
    let mut apply = |model: &mut Model, attributor: &mut Attributor, batches: Vec<ObservationBatch>| {
        for batch in batches {
            model.install_observation(&batch);
            for observed in batch.observed {
                if observed.raw.path.ends_with("note.txt") {
                    receipts.push(format!(
                        "{:?} seq={} gen={} ctx={:?} before={:?} after={:?} at={}",
                        observed.raw.kind,
                        observed.evidence.seq,
                        observed.raw.generation,
                        observed.context,
                        observed.before.map(|s| s.seq),
                        observed.after.map(|s| s.seq),
                        observed.raw.at.format("%H:%M:%S%.6f"),
                    ));
                }
                attributor.push(observed);
            }
        }
    };
    apply(&mut model, &mut attributor, std::mem::take(&mut probe.batches));
    probe.observer.commands.send(ObserverCommand::StopIntake).unwrap();
    let deadline = Instant::now() + MILESTONE;
    while !probe.stopped {
        assert!(Instant::now() < deadline, "observer did not stop intake");
        probe.pump(Duration::from_millis(20));
    }
    apply(&mut model, &mut attributor, std::mem::take(&mut probe.batches));
    let records = attributor.finish(&mut model);
    for record in records {
        probe.observer.commands.send(ObserverCommand::PersistWatch(Box::new(record))).unwrap();
    }
    for (checkout, evidence) in attributor.take_discarded() {
        probe.observer.commands.send(ObserverCommand::DiscardWatch { checkout, evidence }).unwrap();
    }
    probe.finish().unwrap();

    let live: Vec<_> = model.events.iter().filter(|e| e.rel == Path::new("note.txt")).collect();
    assert_eq!(
        live.len(),
        1,
        "one visible change before quitting; receipts {receipts:#?}; events {:#?}",
        live.iter().map(|e| (&e.detail, &e.observation)).collect::<Vec<_>>()
    );
    let replay = context_log::load(&state, std::slice::from_ref(&repo));
    let notes: Vec<_> = replay.records.iter().filter(|r| r.rel == Path::new("note.txt")).collect();
    assert_eq!(notes.len(), 1, "replayed exactly once: {notes:?}");
    assert_eq!(notes[0].evidence.seq, live[0].observation.as_ref().unwrap().seq);
    assert!(matches!(notes[0].context, EventContext::Observed(_)), "a stable capture belongs to its interval");
}

#[test]
fn phase1_truncated_journal_tail_keeps_complete_evidence() {
    let tmp = TempDir::new("truncated");
    let repo = repo_with_branches(&tmp.0);
    let state = tmp.0.join("state");
    let mut probe = Probe::spawn(std::slice::from_ref(&repo), &state);
    probe.until("initial main context", |b| !context_for(b, &repo, on_branch("main")).is_empty());
    let live = contexts_in_order(&probe.batches, &repo);
    probe.finish().unwrap();

    let dir = state.join("contexts");
    let journal = walk_files(&dir).into_iter().find(|p| p.extension().is_some_and(|e| e == "jsonl")).unwrap();
    let mut bytes = std::fs::read(&journal).unwrap();
    bytes.extend_from_slice(br#"{"kind":"gap","seq":99"#);
    std::fs::write(&journal, bytes).unwrap();

    let replay = context_log::load(&state, std::slice::from_ref(&repo));
    assert!(!replay.notices.is_empty(), "a truncated tail is reported");
    assert_eq!(contexts_in_order(&replay.batches, &repo)[0].0, live[0].0, "complete records survive");
}

#[test]
fn phase1_replay_cache_reuses_unchanged_runs() {
    let tmp = TempDir::new("replay-cache");
    let repo = repo_with_branches(&tmp.0);
    let state = tmp.0.join("state");
    let roots = std::slice::from_ref(&repo);
    let mut probe = Probe::spawn(roots, &state);
    probe.until("initial main context", |b| !context_for(b, &repo, on_branch("main")).is_empty());
    std::fs::write(repo.join("note.txt"), "hello\n").unwrap();
    probe.until("note.txt observation", |batches| {
        batches.iter().flat_map(|batch| &batch.observed).any(|o| o.raw.path.ends_with("note.txt"))
    });
    probe.finish().unwrap();

    let journal =
        walk_files(&state.join("contexts")).into_iter().find(|p| p.extension().is_some_and(|e| e == "jsonl")).unwrap();
    let stem = journal.parent().unwrap().file_name().unwrap().to_str().unwrap();
    let cache = state.join("index").join(format!("journal-{stem}.bin"));
    let original = std::fs::read(&journal).unwrap();
    let modified = std::fs::metadata(&journal).unwrap().modified().unwrap();
    let replay = context_log::load(&state, roots);
    assert!(cache.is_file());
    assert!(replay.notices.is_empty(), "{:?}", replay.notices);
    assert!(replay.records.iter().any(|r| r.rel == Path::new("note.txt")));
    let expected = format!("{:?}", (&replay.batches, &replay.records));
    std::fs::write(&journal, vec![b'!'; original.len()]).unwrap();
    std::fs::File::options().write(true).open(&journal).unwrap().set_modified(modified).unwrap();
    let replay = context_log::load(&state, roots);
    assert_eq!(format!("{:?}", (&replay.batches, &replay.records)), expected);
    assert!(replay.notices.is_empty(), "{:?}", replay.notices);

    let mut truncated = original;
    truncated.extend_from_slice(br#"{"kind":"gap","seq":99"#);
    std::fs::write(&journal, truncated).unwrap();
    let replay = context_log::load(&state, roots);
    assert!(
        replay.notices.iter().any(|notice| {
            notice.starts_with("checkout evidence for repo: truncated final checkout journal line; reliable until ")
        }),
        "{:?}",
        replay.notices
    );
    // Both a warm hit and a rebuild from authoritative JSONL preserve the damage notice.
    assert_eq!(context_log::load(&state, roots).notices, replay.notices);
    std::fs::write(cache, b"not a replay cache").unwrap();
    assert_eq!(context_log::load(&state, roots).notices, replay.notices);
}

fn walk_files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() { out.extend(walk_files(&path)) } else { out.push(path) }
    }
    out
}

// ---------------------------------------------------------------------------
// Manual handoff fixture
// ---------------------------------------------------------------------------

fn utc(hms: &str) -> Ts {
    chrono::DateTime::parse_from_rfc3339(&format!("2026-01-01T{hms}Z")).unwrap().to_utc()
}

fn ms(hms: &str) -> i64 {
    utc(hms).timestamp_millis()
}

fn git_dated(dir: &Path, date: &str, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "core.hooksPath=/dev/null", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "antty fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "antty fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .env("GIT_AUTHOR_DATE", date)
        .env("GIT_COMMITTER_DATE", date)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

fn oid(dir: &Path, rev: &str) -> Oid {
    Oid::parse(git(dir, &["rev-parse", "--verify", rev]).trim()).unwrap()
}

fn sample(id: u64, checkout: &CheckoutId, rel: &str, at: Ts, context: ContextId, text: &str) -> PathSample {
    PathSample {
        id: SampleId { observer: FIXTURE_OBSERVER, seq: id },
        checkout: checkout.clone(),
        rel: rel.into(),
        at,
        context: EventContext::Observed(context),
        presence: PathPresence::Present { kind: PathKind::Regular, mode: 0o100644 },
        content: ContentState::Text(text.into()),
    }
}

fn evidence(seq: u64, received: Ts, captured: Option<Ts>, attribution: AttributionEvidence) -> ObservationEvidence {
    ObservationEvidence { observer: FIXTURE_OBSERVER, seq, received_at: received, captured_at: captured, attribution }
}

const FIXTURE_OBSERVER: uuid::Uuid = uuid::Uuid::from_u128(0xa177_0000_0000_4000_8000_0000_0000_0001);

/// Write a deterministic user-testing fixture into `ANTTY_HANDOFF_DIR` (an existing, empty directory).
/// Recorded history uses the production journal writer; nothing here is test-only application state.
#[test]
#[ignore = "manual handoff fixture generator; requires ANTTY_HANDOFF_DIR"]
fn handoff_fixture() {
    let dir =
        PathBuf::from(std::env::var_os("ANTTY_HANDOFF_DIR").expect("set ANTTY_HANDOFF_DIR to an empty directory"));
    let dir = dir.canonicalize().expect("ANTTY_HANDOFF_DIR must exist");
    assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "refusing to write into a nonempty directory");
    write_handoff_fixture(&dir);
    println!("{}", dir.join("fixture.json").display());
}

/// The fixture described in the plan, returning its manifest.
fn write_handoff_fixture(dir: &Path) -> serde_json::Value {
    let dir = dir.to_path_buf();
    let repo = dir.join("repo");
    let state = dir.join("state");
    for sub in ["repo", "claude", "codex", "omp/project", "state"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }

    // Commit A on main, B on feat/auth; the rename keeps identical bytes.
    let write = |rel: &str, text: &str| {
        let path = repo.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    };
    git(&repo, &["init", "-q"]);
    write("src/auth.rs", "main-baseline\n");
    write("config", "mode = main\n");
    write("Cargo.toml", "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n");
    git(&repo, &["add", "-A"]);
    git_dated(&repo, "2026-01-01T09:00:00Z", &["commit", "-qm", "A: auth in src"]);
    git(&repo, &["switch", "-qc", "feat/auth"]);
    std::fs::create_dir_all(repo.join("packages/auth")).unwrap();
    git(&repo, &["mv", "src/auth.rs", "packages/auth/index.rs"]);
    write("packages/auth/token.rs", "pub struct Token;\n");
    git(&repo, &["rm", "-q", "config"]);
    write("config/settings.toml", "mode = \"feature\"\n");
    write("Cargo.toml", "[package]\nname = \"fixture\"\nversion = \"0.2.0\"\n");
    git(&repo, &["add", "-A"]);
    git_dated(&repo, "2026-01-01T09:30:00Z", &["commit", "-qm", "B: extract auth package"]);
    git(&repo, &["switch", "-q", "main"]);
    let side = dir.join("side");
    git(&repo, &["worktree", "add", "-q", "-b", "side", side.to_str().unwrap()]);
    std::fs::write(side.join("side.md"), "side-baseline\n").unwrap();
    std::fs::write(repo.join("capture-note.txt"), "captured-v1\n").unwrap();
    let (a, b) = (oid(&repo, "main"), oid(&repo, "feat/auth"));

    // Recorded checkout history: main 10:00–10:20, uncertain 10:20–10:21, feat/auth 10:21–10:40, then a gap.
    let repo_id = CheckoutId(repo.clone());
    let side_id = CheckoutId(side.clone());
    let ctx = |sequence| ContextId { observer: FIXTURE_OBSERVER, sequence };
    let (main, side_ctx, feature) = (ctx(1), ctx(2), ctx(3));
    let symbolic = |name: &str, commit: &Oid| HeadState::Symbolic {
        full_ref: format!("refs/heads/{name}"),
        commit: Some(commit.clone()),
    };
    let context = |id, checkout: &CheckoutId, head, first, last| CheckoutContext {
        id,
        checkout: checkout.clone(),
        head,
        first_observed: utc(first),
        last_observed: utc(last),
    };
    let transition = |checkout: &CheckoutId, from, to, earliest, latest, reason| CheckoutTransition {
        checkout: checkout.clone(),
        from,
        to: Some(to),
        earliest: utc(earliest),
        latest: utc(latest),
        reason,
    };

    let mut journal = Journal::open(&state, &repo_id, FIXTURE_OBSERVER, utc("10:00:00")).unwrap();
    let mut first = ObservationBatch::new(repo_id.clone(), 1);
    first.contexts.push(context(main, &repo_id, symbolic("main", &a), "10:00:00", "10:20:00"));
    first.transitions.push(transition(
        &repo_id,
        None,
        main,
        "10:00:00",
        "10:00:00",
        TransitionReason::RecordingStarted,
    ));
    first.samples.push(sample(10, &repo_id, "src/auth.rs", utc("10:00:00"), main, "main-baseline\n"));
    first.watermark = Some(utc("10:20:00"));
    journal.batch(&first).unwrap();
    let mut second = ObservationBatch::new(repo_id.clone(), 2);
    second.contexts.push(context(feature, &repo_id, symbolic("feat/auth", &b), "10:21:00", "10:40:00"));
    second.transitions.push(transition(
        &repo_id,
        Some(main),
        feature,
        "10:20:00",
        "10:21:00",
        TransitionReason::HeadChanged,
    ));
    second.samples.push(sample(11, &repo_id, "packages/auth/index.rs", utc("10:21:00"), feature, "feature-baseline\n"));
    second.watermark = Some(utc("10:40:00"));
    journal.batch(&second).unwrap();

    let watch = |rel: &str, at: Ts, change, context, content, evidence| WatchRecord {
        checkout: repo_id.clone(),
        rel: PathBuf::from(rel),
        at,
        change,
        context,
        content,
        evidence,
        rename: None,
        author: None,
        diff: None,
    };
    // Watcher change straddling the switch: retained, but neither context nor author is established.
    journal
        .watch(&watch(
            "src/auth.rs",
            utc("10:20:30"),
            FsChange::Modified,
            EventContext::Uncertain,
            Some(ContentFacts { before: None, after: ContentState::Text("transition-bytes\n".into()) }),
            evidence(20, utc("10:20:30"), Some(utc("10:21:04")), AttributionEvidence::TransitionUncertain),
        ))
        .unwrap();
    // Dirty-only scratch file on feat/auth, created then removed.
    journal
        .watch(&watch(
            "notes/scratch.md",
            utc("10:30:00"),
            FsChange::Created,
            EventContext::Observed(feature),
            Some(ContentFacts { before: Some(ContentState::Absent), after: ContentState::Text("draft\n".into()) }),
            evidence(21, utc("10:30:00"), Some(utc("10:30:01")), AttributionEvidence::Unattributed),
        ))
        .unwrap();
    journal
        .watch(&watch(
            "notes/scratch.md",
            utc("10:35:00"),
            FsChange::Removed,
            EventContext::Observed(feature),
            Some(ContentFacts { before: Some(ContentState::Text("draft\n".into())), after: ContentState::Absent }),
            evidence(22, utc("10:35:00"), Some(utc("10:35:01")), AttributionEvidence::Unattributed),
        ))
        .unwrap();
    journal.end(utc("10:40:00")).unwrap();

    let mut side_journal = Journal::open(&state, &side_id, FIXTURE_OBSERVER, utc("10:00:00")).unwrap();
    let mut side_batch = ObservationBatch::new(side_id.clone(), 1);
    side_batch.contexts.push(context(side_ctx, &side_id, symbolic("side", &a), "10:00:00", "10:40:00"));
    side_batch.transitions.push(transition(
        &side_id,
        None,
        side_ctx,
        "10:00:00",
        "10:00:00",
        TransitionReason::RecordingStarted,
    ));
    side_batch.samples.push(sample(12, &side_id, "side.md", utc("10:00:00"), side_ctx, "side-baseline\n"));
    side_batch.watermark = Some(utc("10:40:00"));
    side_journal.batch(&side_batch).unwrap();
    side_journal.end(utc("10:40:00")).unwrap();

    // A pre-observation watcher row in the legacy per-checkout log format: Unknown context.
    let legacy = state.join(format!("{}.jsonl", repo.to_string_lossy().replace('/', "_")));
    let row = serde_json::json!({
        "t": utc("09:30:00").to_rfc3339(), "path": "src/auth.rs", "change": "modified", "who": "you",
        "diff": "@@ -1 +1 @@\n-legacy-old\n+legacy-new\n",
    });
    std::fs::write(legacy, format!("{row}\n")).unwrap();

    // One omp session in `repo`, using the two-line header and start/result records.
    let mut lines = vec![
        serde_json::json!({"type": "title_change", "title": "Extract auth"}),
        serde_json::json!({"type": "session", "version": 3, "id": "fixture", "timestamp": "2026-01-01T09:55:00Z",
            "cwd": repo.to_string_lossy()}),
    ];
    let mut call = |id: &str, tool: &str, args: serde_json::Value, start: &str, end: &str| {
        lines.push(serde_json::json!({"type": "custom", "customType": "tool_execution_start",
            "data": {"toolCallId": id, "toolName": tool, "startedAt": utc(start).to_rfc3339(), "args": args}}));
        lines.push(serde_json::json!({"type": "message", "message": {"role": "toolResult", "toolCallId": id,
            "toolName": tool, "details": {}, "isError": false, "timestamp": ms(end)}}));
    };
    let abs = |root: &Path, rel: &str| root.join(rel).to_string_lossy().into_owned();
    call(
        "w-main",
        "write",
        serde_json::json!({"path": abs(&repo, "src/auth.rs"), "content": "main-edited\n"}),
        "10:13:59",
        "10:14:00",
    );
    call(
        "w-side",
        "write",
        serde_json::json!({"path": abs(&side, "side.md"), "content": "side-edited\n"}),
        "10:15:00",
        "10:15:01",
    );
    call(
        "mv-auth",
        "edit",
        serde_json::json!({"input": format!("[{}#0000]\nMV {}\n", abs(&repo, "src/auth.rs"), abs(&repo, "packages/auth/index.rs"))}),
        "10:26:00",
        "10:26:01",
    );
    call(
        "w-feature",
        "write",
        serde_json::json!({"path": abs(&repo, "packages/auth/index.rs"), "content": "feature-edited\n"}),
        "10:26:59",
        "10:27:00",
    );
    let session = lines.iter().map(|l| format!("{l}\n")).collect::<String>();
    std::fs::write(dir.join("omp/project/session.jsonl"), session).unwrap();

    // Expected totals are authored from the schedule above, never computed by the code under test.
    let manifest = serde_json::json!({
        "dir": dir, "repo": repo, "side": side, "state": state,
        "oids": {"A main": a.as_str(), "B feat/auth": b.as_str()},
        "observer": FIXTURE_OBSERVER.to_string(),
        "contexts": {
            "repo main 10:00-10:20": main.sequence, "side 10:00-10:40": side_ctx.sequence,
            "repo feat/auth 10:21-10:40": feature.sequence,
        },
        "uncertain_transition": ["10:20:00", "10:21:00"],
        "events": [
            {"path": "src/auth.rs", "at": "09:30:00", "source": "legacy watcher", "context": "unknown", "diff": "-legacy-old +legacy-new"},
            {"path": "src/auth.rs", "at": "10:13:59-10:14:00", "source": "omp write w-main", "context": "repo main", "diff": "-main-baseline +main-edited"},
            {"path": "side.md", "at": "10:15:00-10:15:01", "source": "omp write w-side", "context": "side", "diff": "-side-baseline +side-edited"},
            {"path": "src/auth.rs", "at": "10:20:30 (captured 10:21:04)", "source": "watcher", "context": "uncertain", "diff": "baseline unavailable in this context"},
            {"path": "src/auth.rs -> packages/auth/index.rs", "at": "10:26:00-10:26:01", "source": "omp edit mv-auth", "context": "repo feat/auth"},
            {"path": "packages/auth/index.rs", "at": "10:26:59-10:27:00", "source": "omp write w-feature", "context": "repo feat/auth", "diff": "-feature-baseline +feature-edited"},
            {"path": "notes/scratch.md", "at": "10:30:00 created, 10:35:00 removed", "source": "watcher", "context": "repo feat/auth"},
        ],
        "expected_file_events": {"repo main": 1, "side": 1, "repo feat/auth": 5, "uncertain": 1, "unknown": 1},
        "expected_calls_by_execution_context": {"repo main": 2, "repo feat/auth": 2},
        "untracked": {"capture-note.txt": "captured-v1\n"},
        "launch": format!(
            "env TZ=UTC target/debug/antty --project '{}' --omp-dir '{}' --claude-dir '{}' --codex-dir '{}' --state-dir '{}' --no-watch",
            repo.display(), dir.join("omp").display(), dir.join("claude").display(), dir.join("codex").display(), state.display()
        ),
        "phase1_checks": [
            "/auth.rs, Enter to find the row, then Enter to open Detail: the 10:14 write shows -main-baseline +main-edited, observed ref refs/heads/main",
            "/index.rs, Enter to find the row, then Enter to open Detail: the 10:27 write shows -feature-baseline +feature-edited",
            "src/auth.rs 10:20:30 fs modified: Context uncertain: checkout state changed or was unobserved during this operation; Baseline unavailable in this context; D refuses",
            "src/auth.rs 09:30 fs event: Context unknown: no recorded context for this operation; legacy diff shown",
        ],
        "phase2_checks": [
            ":scope ref feat/auth then :tree ref main: strip shows scope repo feat/auth and tree repo main @ <A> [pinned]",
            "packages/auth/index.rs shows · activity only (absent from main), never removed",
            "i: stats count only feat/auth activity; w toggles grouping without changing counts",
            ":scope outside / :scope unknown reach the excluded and uncertain activity",
            "e on src/auth.rs (pinned) opens READ ONLY content; e again stays read-only",
            ":scope all and :tree work remove the strip and restore the default view",
        ],
        "phase3_checks": [
            ":compare ref:main ref:feat/auth: src/auth.rs → packages/auth/index.rs, rename? 100%",
            "Select config and Enter: A regular file, B directory with config/settings.toml",
            "a shows path and context-matched recorded activity; other events are labelled separately",
            "q to Gantt, select auth.rs and :followmoves: observed tool move and separate Git candidate",
            ":compare ref:main work, inspect capture-note.txt, write captured-v2 on disk: still captured-v1 until reissued",
        ],
        "phase4_checks": [
            ":history at 2026-01-01T10:14:00Z: repo @ 2026-01-01 10:14:00 +00:00 · read-only · observed main · HEAD <A>; Committed tree exact | Uncommitted overlay partial",
            "e on src/auth.rs: READ ONLY main-edited; feat files absent",
            "l scrubs the instant; :history at 2026-01-01T10:20:30Z: context uncertain, committed tree unavailable, only src/auth.rs",
            ":history at 2026-01-01T10:30:00Z: packages/auth/index.rs feature-edited, notes/scratch.md present",
            ":history off restores the live view and idle breaks",
        ],
    });
    std::fs::write(dir.join("fixture.json"), serde_json::to_string_pretty(&manifest).unwrap()).unwrap();
    manifest
}

// ---------------------------------------------------------------------------
// Phase 3.2: scoped activity and pinned tree sources
// ---------------------------------------------------------------------------

/// Load the fixture the way antty starts: journal facts, transcripts, then watcher history.
fn load_fixture(dir: &Path) -> (Model, Vec<PathBuf>) {
    let repo = dir.join("repo");
    let roots = antty::worktree::discover(&repo);
    let mut model = Model::new(roots.clone());
    let replay = context_log::load(&dir.join("state"), &roots);
    assert!(replay.notices.is_empty(), "{:?}", replay.notices);
    for batch in &replay.batches {
        model.install_observation(batch);
    }
    let session = dir.join("omp/project/session.jsonl");
    let records: Vec<serde_json::Value> =
        std::fs::read_to_string(&session).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    antty::sessions::apply_records(
        &mut model,
        antty::sessions::Harness::Omp,
        &dir.join("omp/project"),
        &session,
        &records,
        30,
    );
    antty::sessions::flush_dirty_spans(&mut model, 30);
    assert!(antty::attrib::replay(&mut model, &dir.join("state")).is_none());
    for record in replay.records {
        antty::attrib::apply_record(&mut model, record);
    }
    (model, roots)
}

#[test]
fn phase2_fixture_scopes_match_the_authored_schedule() {
    use antty::projection::{ActivityProjection, ActivityScope};
    let tmp = TempDir::new("scopes");
    let manifest = write_handoff_fixture(&tmp.0);
    let (model, roots) = load_fixture(&tmp.0);
    let expected = |key: &str| manifest["expected_file_events"][key].as_u64().unwrap() as usize;
    let expected_calls = |key: &str| manifest["expected_calls_by_execution_context"][key].as_u64().unwrap() as usize;
    let repo = CheckoutId(roots[0].clone());
    let side = CheckoutId(roots.iter().find(|r| r.ends_with("side")).unwrap().clone());
    let on = |full_ref: &str| ActivityScope::ObservedRef { checkout: repo.clone(), full_ref: full_ref.into() };
    let build = |scope: &ActivityScope| ActivityProjection::build(&model, scope, None, None, 30);
    let events = |p: &ActivityProjection| p.visible_events(&model).count();
    let calls = |p: &ActivityProjection| model.tool_calls.keys().filter(|key| p.call(key)).count();

    let main = build(&on("refs/heads/main"));
    let feature = build(&on("refs/heads/feat/auth"));
    assert_eq!(events(&main), expected("repo main"));
    assert_eq!(events(&feature), expected("repo feat/auth"));
    assert_eq!(events(&build(&ActivityScope::Checkout(side))), expected("side"));
    assert_eq!((main.uncertain, main.unknown), (expected("uncertain"), expected("unknown")));
    assert_eq!(events(&build(&ActivityScope::Unknown)), expected("uncertain") + expected("unknown"));
    assert_eq!(calls(&main), expected_calls("repo main"), "the side write executed from the repo session");
    assert_eq!(calls(&feature), expected_calls("repo feat/auth"));
    // Merging feat/auth into main must not relabel where its activity happened.
    git(&roots[0], &["merge", "-q", "--no-edit", "feat/auth"]);
    assert_eq!(events(&build(&on("refs/heads/main"))), expected("repo main"));
    assert_eq!(events(&build(&ActivityScope::All)), model.events.len());
}

fn git_reply(rx: &Receiver<Msg>, id: u64) -> Result<antty::git::GitAnswer, String> {
    let deadline = Instant::now() + MILESTONE;
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(wait).expect("Git query reply") {
            Msg::GitResult { request_id, result } if request_id == id => return result,
            _ => {}
        }
    }
}

fn repo_state(repo: &Path) -> (String, String, Vec<u8>, usize) {
    (
        git(repo, &["rev-parse", "HEAD"]),
        git(repo, &["for-each-ref"]),
        std::fs::read(repo.join(".git/index")).unwrap(),
        walk_files(&repo.join(".git/objects")).len(),
    )
}

#[test]
fn phase2_pinned_tree_queries_are_typed_bounded_and_read_only() {
    use antty::context::{ContentState, ContentUnavailable, PathKind};
    use antty::git::{ContentRef, GitAnswer, GitRequest};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("pinned");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("config"), "a\n").unwrap();
    std::fs::write(repo.join("tool.sh"), "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(repo.join("tool.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink("config", repo.join("link")).unwrap();
    std::fs::write(repo.join("new\nline.txt"), "x").unwrap();
    std::fs::write(repo.join("bin.dat"), [0u8, 1, 2, 0]).unwrap();
    std::fs::write(repo.join("big.txt"), "z".repeat((1 << 20) + 1)).unwrap();
    git(&repo, &["add", "-A"]);
    // Some filesystems (APFS) reject non-UTF-8 names, but Git trees can hold them: stage one
    // directly so the query, not the working tree, is what must preserve the raw bytes.
    std::fs::write(tmp.0.join("y"), "y").unwrap();
    let blob = git(&repo, &["hash-object", "-w", tmp.0.join("y").to_str().unwrap()]);
    let mut cacheinfo = std::ffi::OsString::from(format!("100644,{},", blob.trim()));
    cacheinfo.push(std::ffi::OsStr::from_bytes(b"f\xff.t"));
    let staged = Command::new("git")
        .current_dir(&repo)
        .args(["update-index", "--add", "--cacheinfo"])
        .arg(cacheinfo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap();
    assert!(staged.success());
    git_dated(&repo, "2026-01-01T09:00:00Z", &["commit", "-qm", "A"]);
    let a = oid(&repo, "HEAD");
    git(&repo, &["switch", "-qc", "feature"]);
    git(&repo, &["rm", "-q", "config"]);
    std::fs::create_dir_all(repo.join("config")).unwrap();
    std::fs::write(repo.join("config/x.toml"), "").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["update-index", "--add", "--cacheinfo", &format!("160000,{},vendor/sub", a.as_str())]);
    git_dated(&repo, "2026-01-01T09:30:00Z", &["commit", "-qm", "B"]);
    git(&repo, &["switch", "-q", "main"]);
    let before = repo_state(&repo);

    let (tx, rx) = mpsc::sync_channel(16);
    let queries = git::spawn_queries(tx);
    let checkout = CheckoutId(repo.clone());
    let resolve = |id, revision: &str| {
        queries
            .send(GitRequest::ResolveTree { request_id: id, checkout: checkout.clone(), revision: revision.into() })
            .unwrap();
        git_reply(&rx, id)
    };
    let Ok(GitAnswer::Tree { entries: main, commit, .. }) = resolve(1, "main") else { panic!("main resolves") };
    assert_eq!(commit, a);
    let Ok(GitAnswer::Tree { entries: feature, .. }) = resolve(2, "feature") else { panic!("feature resolves") };
    let kind = |entries: &[antty::git::TreeEntry], rel: &[u8]| {
        entries.iter().find(|e| e.rel.as_os_str().as_bytes() == rel).map(|e| (e.kind, e.mode))
    };
    assert_eq!(kind(&main, b"config"), Some((PathKind::Regular, 0o100644)));
    assert_eq!(kind(&feature, b"config"), Some((PathKind::Directory, 0o040000)), "a file becomes a directory");
    assert_eq!(kind(&feature, b"config/x.toml").map(|k| k.0), Some(PathKind::Regular));
    assert_eq!(kind(&main, b"tool.sh"), Some((PathKind::Regular, 0o100755)), "executable is a mode, not a kind");
    assert_eq!(kind(&main, b"link").map(|k| k.0), Some(PathKind::Symlink));
    assert_eq!(kind(&feature, b"vendor/sub").map(|k| k.0), Some(PathKind::Gitlink));
    assert!(kind(&main, b"new\nline.txt").is_some() && kind(&main, b"f\xff.t").is_some(), "raw names survive");
    let err = resolve(3, "does-not-exist").err().unwrap();
    assert_eq!(err, "unknown revision: does-not-exist");
    assert!(resolve(4, "--output=/tmp/x").is_err(), "options are never taken from a revision");

    let blob = |rel: &[u8]| main.iter().find(|e| e.rel.as_os_str().as_bytes() == rel).unwrap().content.clone();
    let load = |id, content: ContentRef| {
        queries.send(GitRequest::LoadContent { request_id: id, content }).unwrap();
        match git_reply(&rx, id) {
            Ok(GitAnswer::Content(state)) => (*state).clone(),
            other => panic!("content reply: {}", other.err().unwrap_or_default()),
        }
    };
    assert_eq!(load(5, blob(b"config")), ContentState::Text("a\n".into()));
    assert_eq!(load(6, blob(b"link")), ContentState::Text("config".into()), "a symlink's target, not followed");
    assert_eq!(load(7, blob(b"bin.dat")), ContentState::Unavailable(ContentUnavailable::Binary));
    assert_eq!(load(8, blob(b"big.txt")), ContentState::Unavailable(ContentUnavailable::TooLarge));
    assert_eq!(repo_state(&repo), before, "queries leave HEAD, refs, index and objects untouched");
}

fn query(
    queries: &std::sync::mpsc::Sender<git::GitRequest>,
    rx: &Receiver<Msg>,
    request: git::GitRequest,
    id: u64,
) -> Result<git::GitAnswer, String> {
    queries.send(request).unwrap();
    git_reply(rx, id)
}

#[test]
fn phase3_pins_commit_drift_and_recorded_activity_without_writing() {
    use antty::compare::{self, ActivityClass, ComparisonEndpoint, DriftKind, EndpointSpec};
    use antty::git::{ContentRef, GitAnswer, GitRequest};
    use antty::moves::MoveProvenance;
    let tmp = TempDir::new("drift");
    write_handoff_fixture(&tmp.0);
    let (model, roots) = load_fixture(&tmp.0);
    let repo = &roots[0];
    let base = oid(repo, "main");
    let feature = oid(repo, "feat/auth");
    let checkout = CheckoutId(repo.clone());
    let (tx, rx) = mpsc::sync_channel(8);
    let worker = git::spawn_queries(tx);
    let compare = |id| {
        query(
            &worker,
            &rx,
            GitRequest::Compare {
                request_id: id,
                checkout: checkout.clone(),
                endpoints: [EndpointSpec::Ref("main".into()), EndpointSpec::Ref("feat/auth".into())],
                nested: Vec::new(),
                watch: None,
            },
            id,
        )
    };
    let before = repo_state(repo);
    let working = std::fs::read(repo.join("src/auth.rs")).unwrap();
    let GitAnswer::Comparison(result) = compare(1).unwrap() else { panic!("comparison expected") };
    let find = |rel: &str| result.relations.iter().position(|row| row.path() == Path::new(rel)).unwrap();
    let renamed = &result.relations[find("src/auth.rs")];
    assert_eq!(renamed.b.as_ref().unwrap().rel, Path::new("packages/auth/index.rs"));
    assert_eq!(renamed.changes, [DriftKind::RenameCandidate { similarity: 100 }]);
    assert_eq!(result.relations[find("config")].changes, [DriftKind::Type]);
    assert_eq!(result.relations[find("config/settings.toml")].changes, [DriftKind::OnlyB]);
    assert_eq!(result.relations[find("Cargo.toml")].changes, [DriftKind::Content]);
    assert!(matches!(&result.git_moves(0, utc("11:00:00"))[0].provenance,
        MoveProvenance::Git { a, b, similarity: 100 } if *a == base && *b == feature));
    let projection = antty::projection::ActivityProjection::unrestricted(&model);
    let events = compare::relation_events(&model, &projection, 0, renamed);
    let classes: Vec<_> =
        events.iter().map(|&i| compare::classify(&model, &result, renamed, &model.events[i])).collect();
    let count = |class| classes.iter().filter(|c| **c == class).count();
    // Authored from the schedule: A = the 10:14 main write; B = the 10:26 edit and move plus the
    // 10:27 feature write; other = the legacy 09:30 row and the uncertain 10:20:30 watcher row.
    assert_eq!((count(ActivityClass::A), count(ActivityClass::B), count(ActivityClass::Other)), (1, 3, 2));
    let sub = repo.join("src");
    let GitAnswer::Tree { entries, .. } = query(
        &worker,
        &rx,
        GitRequest::ResolveTree { request_id: 2, checkout: CheckoutId(sub), revision: "main".into() },
        2,
    )
    .unwrap() else {
        panic!("subdirectory tree expected")
    };
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].rel, Path::new("auth.rs"), "tree cache key includes the root's repository prefix");
    let GitAnswer::Comparison(hit) = compare(3).unwrap() else { panic!("comparison expected") };
    assert!(std::sync::Arc::ptr_eq(&result, &hit));
    assert_eq!(repo_state(repo), before);
    assert_eq!(std::fs::read(repo.join("src/auth.rs")).unwrap(), working);
    git(repo, &["update-ref", "refs/heads/feat/auth", base.as_str()]);
    let GitAnswer::Comparison(refreshed) = compare(4).unwrap() else { panic!("comparison expected") };
    assert!(refreshed.relations.is_empty());
    assert!(matches!(&result.b, ComparisonEndpoint::Commit { commit, .. } if *commit == feature));
    let GitAnswer::Pair(pair) = query(
        &worker,
        &rx,
        GitRequest::InspectPair { request_id: 5, comparison: result.clone(), row: find("config") },
        5,
    )
    .unwrap() else {
        panic!("pair expected")
    };
    assert_eq!(*pair.sides[0], ContentState::Text("mode = main\n".into()));
    assert!(matches!(
        result.entries(1).iter().find(|e| e.rel == Path::new("config/settings.toml")).unwrap().content,
        ContentRef::GitBlob { .. }
    ));
}

#[test]
fn phase3_capture_uses_disk_and_retains_immutable_bytes_under_no_watch() {
    use antty::compare::{ComparisonEndpoint, DriftKind, EndpointSpec};
    use antty::context::ContentUnavailable;
    use antty::git::{ContentRef, GitAnswer, GitRequest};
    let tmp = TempDir::new("capture");
    write_handoff_fixture(&tmp.0);
    let repo = tmp.0.join("repo");
    let checkout = CheckoutId(repo.clone());
    std::fs::create_dir(repo.join("nested")).unwrap();
    std::fs::write(repo.join("nested/excluded"), "nested checkout").unwrap();
    std::fs::write(repo.join(".git/info/exclude"), "ignored/\nCargo.toml\n").unwrap();
    std::fs::create_dir(repo.join("ignored")).unwrap();
    std::fs::write(repo.join("ignored/excluded"), "ignored").unwrap();
    std::fs::remove_file(repo.join("config")).unwrap();
    std::fs::write(repo.join("Cargo.toml"), "changed").unwrap();
    std::os::unix::fs::symlink("outside\n", repo.join("link")).unwrap();
    std::fs::write(repo.join("binary"), [0, b'x', 1]).unwrap();
    std::fs::File::create(repo.join("large")).unwrap().set_len((1 << 20) + 1).unwrap();
    let before = repo_state(&repo);
    let (tx, rx) = mpsc::sync_channel(8);
    let worker = git::spawn_queries(tx);
    let compare = |id, a| {
        query(
            &worker,
            &rx,
            GitRequest::Compare {
                request_id: id,
                checkout: checkout.clone(),
                endpoints: [EndpointSpec::Ref(a), EndpointSpec::Work],
                nested: vec![repo.join("nested")],
                watch: None,
            },
            id,
        )
    };
    let GitAnswer::Comparison(result) = compare(1, "main".into()).unwrap() else { panic!("comparison expected") };
    assert!(matches!(result.b, ComparisonEndpoint::Capture { context: EventContext::Unknown, .. }));
    let find = |rel: &str| result.relations.iter().position(|row| row.path() == Path::new(rel)).unwrap();
    assert_eq!(
        result.relations[find("config")].changes,
        [DriftKind::OnlyA],
        "tracked deletion is not restored from the index"
    );
    assert_eq!(
        result.relations[find("Cargo.toml")].changes,
        [DriftKind::Content],
        "tracked paths obey disk, not ignore rules"
    );
    let capture = result.captures[1].as_ref().unwrap();
    assert!(!capture.entries.iter().any(|e| e.rel.starts_with("nested") || e.rel.starts_with("ignored")));
    assert!(matches!(
        result.relations[find("large")].b.as_ref().unwrap().content,
        ContentRef::Unavailable(ContentUnavailable::TooLarge)
    ));
    assert_eq!(capture.omitted, 1);
    let inspect = |id, rel| {
        let GitAnswer::Pair(result) = query(
            &worker,
            &rx,
            GitRequest::InspectPair { request_id: id, comparison: result.clone(), row: find(rel) },
            id,
        )
        .unwrap() else {
            panic!("pair expected")
        };
        result
    };
    let _ = inspect(2, "capture-note.txt");
    let binary = inspect(3, "binary");
    assert_eq!(*binary.sides[1], ContentState::Unavailable(ContentUnavailable::Binary));
    let symlink = inspect(4, "link");
    assert_eq!(
        *symlink.sides[1],
        ContentState::Text("outside\\n".into()),
        "symlink targets are escaped, never followed"
    );
    assert_eq!(repo_state(&repo), before);
    assert_eq!(std::fs::read_to_string(repo.join("capture-note.txt")).unwrap(), "captured-v1\n");
    std::fs::write(repo.join("capture-note.txt"), "captured-v2\n").unwrap();
    let old = inspect(5, "capture-note.txt");
    assert_eq!(*old.sides[1], ContentState::Text("captured-v1\n".into()));
    assert!(old.patch.unwrap().contains("+captured-v1"));
    let GitAnswer::Comparison(fresh) = compare(6, "main".into()).unwrap() else { panic!("comparison expected") };
    assert_eq!(&*fresh.captures[1].as_ref().unwrap().bytes[Path::new("capture-note.txt")], b"captured-v2\n");
    assert!(compare(7, "not-a-revision".into()).err().unwrap().contains("unknown revision"));
}

#[test]
fn phase3_capture_stops_after_the_aggregate_cap_in_raw_path_order() {
    use antty::context::ContentUnavailable;
    use antty::git::{ContentRef, GitAnswer, GitRequest};
    let tmp = TempDir::new("cap");
    for i in (0..65).rev() {
        std::fs::File::create(tmp.0.join(format!("{i:02}.bin"))).unwrap().set_len(1 << 20).unwrap();
    }
    let (tx, rx) = mpsc::sync_channel(8);
    let worker = git::spawn_queries(tx);
    let GitAnswer::Capture(capture) = query(
        &worker,
        &rx,
        GitRequest::CaptureWorktree {
            request_id: 1,
            checkout: CheckoutId(tmp.0.clone()),
            nested: Vec::new(),
            watch: None,
        },
        1,
    )
    .unwrap() else {
        panic!("capture expected")
    };
    assert_eq!(capture.bytes.values().map(|bytes| bytes.len()).sum::<usize>(), 64 << 20);
    assert_eq!(capture.omitted, 1);
    assert_eq!(capture.entries.last().unwrap().rel, Path::new("64.bin"));
    assert_eq!(capture.entries.last().unwrap().content, ContentRef::Unavailable(ContentUnavailable::NotCaptured));
}

#[test]
fn phase3_never_fetches_a_missing_promisor_blob_or_uses_replacements() {
    use antty::compare::{DriftKind, EndpointSpec};
    use antty::context::ContentUnavailable;
    use antty::git::{GitAnswer, GitRequest};
    let tmp = TempDir::new("offline");
    let repo = repo_with_branches(&tmp.0);
    let commit = oid(&repo, "main");
    let feature = oid(&repo, "feature");
    git(&repo, &["replace", commit.as_str(), feature.as_str()]);
    let (tx, rx) = mpsc::sync_channel(8);
    let worker = git::spawn_queries(tx);
    let checkout = CheckoutId(repo.clone());
    let revision = |id, name: &str| {
        query(
            &worker,
            &rx,
            GitRequest::ResolveTree { request_id: id, checkout: checkout.clone(), revision: name.into() },
            id,
        )
    };
    let GitAnswer::Tree { tree, entries, .. } = revision(1, "main").unwrap() else { panic!("tree expected") };
    let expected = git(&repo, &["--no-replace-objects", "rev-parse", "main^{tree}"]);
    assert_eq!(tree.as_str(), expected.trim());
    let GitAnswer::Tree { tree: replaced, .. } = revision(2, "feature").unwrap() else { panic!("tree expected") };
    assert_ne!(tree, replaced);
    let file = entries.iter().find(|entry| entry.kind == PathKind::Regular).unwrap();
    let git::ContentRef::GitBlob { oid, .. } = &file.content else { panic!("blob expected") };
    let loose = &oid.as_str()[..2];
    std::fs::remove_file(repo.join(".git/objects").join(loose).join(&oid.as_str()[2..])).unwrap();
    let marker = tmp.0.join("remote-called");
    let helper = tmp.0.join("remote.sh");
    std::fs::write(&helper, format!("touch '{}'\nexit 1\n", marker.display())).unwrap();
    git(&repo, &["config", "protocol.ext.allow", "always"]);
    git(&repo, &["config", "remote.origin.url", &format!("ext::sh {}", helper.display())]);
    git(&repo, &["config", "remote.origin.promisor", "true"]);
    git(&repo, &["config", "extensions.partialClone", "origin"]);
    let before = repo_state(&repo);
    let GitAnswer::Comparison(result) = query(
        &worker,
        &rx,
        GitRequest::Compare {
            request_id: 3,
            checkout,
            endpoints: [EndpointSpec::Ref("main".into()), EndpointSpec::Work],
            nested: Vec::new(),
            watch: None,
        },
        3,
    )
    .unwrap() else {
        panic!("comparison expected")
    };
    let row = result.relations.iter().position(|row| row.path() == file.rel).unwrap();
    assert!(result.relations[row].changes.contains(&DriftKind::UnknownContent));
    let GitAnswer::Pair(pair) =
        query(&worker, &rx, GitRequest::InspectPair { request_id: 4, comparison: result, row }, 4).unwrap()
    else {
        panic!("pair expected")
    };
    assert_eq!(*pair.sides[0], ContentState::Unavailable(ContentUnavailable::Unreadable));
    assert!(pair.patch.is_none());
    assert!(!marker.exists(), "no subprocess attempted a promisor fetch");
    assert_eq!(repo_state(&repo), before);
}

#[test]
fn phase3_inherited_git_selectors_cannot_redirect_a_query() {
    use antty::git::{GitAnswer, GitRequest};
    if let Some(repo) = std::env::var_os("ANTTY_SELECTOR_TEST_REPO") {
        let (tx, rx) = mpsc::sync_channel(8);
        let worker = git::spawn_queries(tx);
        let reply = query(
            &worker,
            &rx,
            GitRequest::ResolveTree {
                request_id: 1,
                checkout: CheckoutId(PathBuf::from(&repo)),
                revision: "main".into(),
            },
            1,
        )
        .unwrap();
        let GitAnswer::Tree { entries, .. } = reply else { panic!("tree expected") };
        assert!(entries.iter().any(|e| e.rel == Path::new("a.txt")));
        assert!(!entries.iter().any(|e| e.rel == Path::new("wrong.txt")));
        // An inherited global pathspec mode would make `--literal-pathspecs` fail outright.
        let history = match query(
            &worker,
            &rx,
            GitRequest::FileHistory {
                request_id: 2,
                checkout: CheckoutId(PathBuf::from(&repo)),
                rel: "a.txt".into(),
                anchor: None,
                skip: 0,
            },
            2,
        ) {
            Ok(GitAnswer::FileHistory(page)) => page,
            other => panic!("file history expected: {:?}", other.err()),
        };
        assert_eq!(history.commits.len(), 1);
        return;
    }
    let tmp = TempDir::new("selector");
    let repo = repo_with_branches(&tmp.0);
    let wrong = tmp.0.join("wrong");
    std::fs::create_dir(&wrong).unwrap();
    git(&wrong, &["init", "-q"]);
    std::fs::write(wrong.join("wrong.txt"), "wrong\n").unwrap();
    git(&wrong, &["add", "."]);
    git(&wrong, &["commit", "-qm", "wrong"]);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "phase3_inherited_git_selectors_cannot_redirect_a_query", "--nocapture"])
        .env("ANTTY_SELECTOR_TEST_REPO", &repo)
        .env("GIT_DIR", wrong.join(".git"))
        .env("GIT_WORK_TREE", &wrong)
        .env("GIT_INDEX_FILE", wrong.join(".git/index"))
        .env("GIT_OBJECT_DIRECTORY", wrong.join(".git/objects"))
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "not-a-config-key")
        .env("GIT_CONFIG_VALUE_0", "must be ignored")
        .env("GIT_GLOB_PATHSPECS", "1")
        .env("GIT_ICASE_PATHSPECS", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
}

#[test]
fn phase3_cross_root_tool_link_matches_cold_load_after_cache_root_reorder() {
    use antty::moves::{MoveProvenance, recorded_links};
    let tmp = TempDir::new("move-index");
    write_handoff_fixture(&tmp.0);
    let session = tmp.0.join("omp/project/session.jsonl");
    let old = tmp.0.join("repo/packages/auth/index.rs");
    let new = tmp.0.join("side/packages/auth/index.rs");
    let records = std::fs::read_to_string(&session).unwrap();
    let (old, new) = (old.to_str().unwrap(), new.to_str().unwrap());
    std::fs::write(session, records.replace(&format!("MV {old}"), &format!("MV {new}"))).unwrap();
    let (cold, roots) = load_fixture(&tmp.0);
    let link = |model: &Model| {
        recorded_links(model)
            .into_iter()
            .find(|l| matches!(&l.provenance, MoveProvenance::Tool { call_id, .. } if call_id == "mv-auth"))
            .unwrap()
    };
    let absolute = |model: &Model, link: antty::moves::MoveLink| {
        let absolute = |target: antty::moves::FileTarget| {
            let antty::model::Scope::Project(i) = target.scope else { panic!("move must stay checkout-relative") };
            model.roots[i].path.join(target.rel)
        };
        (absolute(link.from), absolute(link.to))
    };
    let expected = (tmp.0.join("repo/src/auth.rs"), PathBuf::from(new));
    assert_eq!(absolute(&cold, link(&cold)), expected);
    let mut spec = antty::index::Spec { path: tmp.0.join("cache"), harness_roots: vec![], idle_gap: 30, roots };
    let bytes = antty::index::encode(&spec, &cold, &[]).unwrap();
    antty::index::write(&spec.path, &bytes).unwrap();
    spec.roots.reverse();
    let (cached, _) = antty::index::load(&spec).unwrap().unwrap();
    assert_eq!(absolute(&cached, link(&cached)), expected);
}

// ---------------------------------------------------------------------------
// Phase 3.4: the recorded state at an instant
// ---------------------------------------------------------------------------

fn history_tree(
    worker: &std::sync::mpsc::Sender<git::GitRequest>,
    rx: &Receiver<Msg>,
    repo: &Path,
    commit: Oid,
    id: u64,
) -> Result<std::sync::Arc<Vec<git::TreeEntry>>, String> {
    match query(
        worker,
        rx,
        git::GitRequest::LoadHistoricalTree { request_id: id, checkout: CheckoutId(repo.to_path_buf()), commit },
        id,
    )? {
        git::GitAnswer::Tree { entries, .. } => Ok(entries),
        _ => Err("tree expected".into()),
    }
}

#[test]
fn phase4_fixture_projects_the_recorded_head_and_overlay_at_each_instant() {
    use antty::git::ContentRef;
    use antty::history::{self, BaseCoverage, BaseNeed, OverlayCoverage};
    let tmp = TempDir::new("history");
    write_handoff_fixture(&tmp.0);
    let (mut model, roots) = load_fixture(&tmp.0);
    let repo = roots[0].clone();
    let checkout = CheckoutId(repo.clone());
    let (a, b) = (oid(&repo, "main"), oid(&repo, "feat/auth"));
    // Today's refs move; recorded HEADs, not names or commit dates, decide each instant.
    git(&repo, &["update-ref", "refs/heads/main", b.as_str()]);
    let (tx, rx) = mpsc::sync_channel(8);
    let worker = git::spawn_queries(tx);
    let before = repo_state(&repo);
    let at = |hms: &str| utc(hms);
    let entry =
        |p: &history::HistoricalProjection, rel: &str| p.entries.iter().find(|e| e.rel == Path::new(rel)).cloned();

    assert_eq!(history::base_need(&model, &checkout, at("10:14:00")).1, BaseNeed::Commit(a.clone()));
    let main_tree = history_tree(&worker, &rx, &repo, a.clone(), 1).unwrap();
    let main = history::project(&model, &checkout, at("10:14:00"), Some(&main_tree));
    assert_eq!((main.committed, main.overlay), (BaseCoverage::Exact, OverlayCoverage::Partial));
    assert_eq!(entry(&main, "src/auth.rs").unwrap().content, ContentRef::RecordedText("main-edited\n".into()));
    assert!(entry(&main, "packages/auth/index.rs").is_none(), "nothing from the later feature interval");
    let before_edit = history::project(&model, &checkout, at("10:13:59"), Some(&main_tree));
    assert!(
        matches!(entry(&before_edit, "src/auth.rs").unwrap().content, ContentRef::Observed { .. }),
        "an unfinished write is not revealed; the baseline sample holds"
    );
    assert_eq!(
        history::recorded_content(&model, &entry(&before_edit, "src/auth.rs").unwrap()),
        Some(ContentState::Text("main-baseline\n".into()))
    );

    assert_eq!(history::base_need(&model, &checkout, at("10:30:00")).1, BaseNeed::Commit(b.clone()));
    let feature_tree = history_tree(&worker, &rx, &repo, b.clone(), 2).unwrap();
    let before_move = history::project(&model, &checkout, at("10:22:00"), Some(&feature_tree));
    assert!(
        matches!(entry(&before_move, "packages/auth/index.rs").unwrap().content, ContentRef::Observed { .. }),
        "the 10:21 baseline sample holds until the move"
    );
    let mid = history::project(&model, &checkout, at("10:26:30"), Some(&feature_tree));
    assert_eq!(
        entry(&mid, "packages/auth/index.rs").unwrap().content,
        ContentRef::Unavailable(antty::context::ContentUnavailable::NotCaptured),
        "moved bytes from an unread source are unknown, not the earlier sample"
    );
    assert!(entry(&mid, "src/auth.rs").is_none(), "the move's edit and move apply in order");
    let feature = history::project(&model, &checkout, at("10:30:00"), Some(&feature_tree));
    assert_eq!(
        entry(&feature, "packages/auth/index.rs").unwrap().content,
        ContentRef::RecordedText("feature-edited\n".into())
    );
    assert!(entry(&feature, "notes/scratch.md").is_some(), "dirty-only file present at 10:30");
    assert_eq!(entry(&feature, "config").unwrap().kind, PathKind::Directory, "committed typed shape kept");
    let later = history::project(&model, &checkout, at("10:36:00"), Some(&feature_tree));
    assert!(entry(&later, "notes/scratch.md").is_none(), "its recorded removal applies after 10:35");

    let transition = history::project(&model, &checkout, at("10:20:30"), None);
    assert_eq!(history::base_need(&model, &checkout, at("10:20:30")).1, BaseNeed::Unavailable);
    assert_eq!(transition.committed, BaseCoverage::Unavailable);
    assert_eq!(
        transition.entries.iter().map(|e| e.rel.to_str().unwrap()).collect::<Vec<_>>(),
        ["src/auth.rs"],
        "only paths evidenced inside the transition"
    );
    assert_eq!(
        entry(&transition, "src/auth.rs").unwrap().content,
        ContentRef::Unavailable(antty::context::ContentUnavailable::NotCaptured),
        "the watcher read its bytes at 10:21:04, after the instant"
    );
    let unobserved = history::project(&model, &checkout, at("10:45:00"), None);
    assert!(
        unobserved.entries.is_empty() && unobserved.overlay == OverlayCoverage::Unknown,
        "no fallback to today's disk"
    );
    let early = history::project(&model, &checkout, at("09:45:00"), None);
    assert!(early.entries.is_empty());

    // A later live write changes neither historical content nor historical activity.
    let mut late =
        model.events.iter().find(|e| e.rel == Path::new("src/auth.rs") && e.end == at("10:14:00")).unwrap().clone();
    (late.start, late.end, late.detail) =
        (at("10:50:00"), at("10:50:01"), antty::model::EventDetail::Written { content: "live\n".into() });
    late.content = None;
    model.push_event(late);
    let again = history::project(&model, &checkout, at("10:14:00"), Some(&main_tree));
    assert_eq!(again.entries, main.entries);
    let cut = antty::projection::ActivityProjection::build(
        &model,
        &antty::projection::ActivityScope::All,
        Some(&checkout),
        Some(at("10:14:00")),
        30,
    );
    assert!(cut.visible_events(&model).all(|(_, e)| e.end <= at("10:14:00")));

    let missing = Oid::parse(&"f".repeat(40)).unwrap();
    assert!(history_tree(&worker, &rx, &repo, missing, 3).unwrap_err().contains("not readable"));
    assert_eq!(repo_state(&repo), before, "historical queries never write");
}

#[test]
fn phase4_nonchronological_commit_dates_never_choose_the_tree() {
    use antty::history::{self, BaseNeed};
    let tmp = TempDir::new("dates");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("a.txt"), "first\n").unwrap();
    git(&repo, &["add", "."]);
    git_dated(&repo, "2030-01-01T00:00:00Z", &["commit", "-qm", "first, dated in the future"]);
    let first = oid(&repo, "HEAD");
    std::fs::write(repo.join("b.txt"), "second\n").unwrap();
    git(&repo, &["add", "."]);
    git_dated(&repo, "2000-01-01T00:00:00Z", &["commit", "-qm", "second, dated in the past"]);
    let second = oid(&repo, "HEAD");
    let checkout = CheckoutId(repo.clone());
    let mut model = Model::new(vec![repo.clone()]);
    let mut batch = ObservationBatch::new(checkout.clone(), 1);
    for (sequence, commit, first_at, last_at) in
        [(1, &first, "10:00:00", "10:10:00"), (2, &second, "10:20:00", "10:30:00")]
    {
        batch.contexts.push(CheckoutContext {
            id: ContextId { observer: FIXTURE_OBSERVER, sequence },
            checkout: checkout.clone(),
            head: HeadState::Symbolic { full_ref: "refs/heads/main".into(), commit: Some(commit.clone()) },
            first_observed: utc(first_at),
            last_observed: utc(last_at),
        });
    }
    model.install_observation(&batch);
    assert_eq!(history::base_need(&model, &checkout, utc("10:05:00")).1, BaseNeed::Commit(first));
    assert_eq!(history::base_need(&model, &checkout, utc("10:25:00")).1, BaseNeed::Commit(second));
    assert_eq!(history::base_need(&model, &checkout, utc("10:15:00")).1, BaseNeed::Unavailable, "between observations");
}

// ---------------------------------------------------------------------------
// Compare file: one path at HEAD vs work now, commit vs parent, exact-path history
// ---------------------------------------------------------------------------

fn file_pair(
    worker: &std::sync::mpsc::Sender<git::GitRequest>,
    rx: &Receiver<Msg>,
    root: &Path,
    rel: &str,
    source: git::FilePairSource,
    id: u64,
) -> Result<std::sync::Arc<git::FilePair>, String> {
    let request = git::GitRequest::InspectFile {
        request_id: id,
        checkout: CheckoutId(root.to_path_buf()),
        rel: rel.into(),
        source,
        nested: Vec::new(),
        watch: None,
    };
    match query(worker, rx, request, id)? {
        git::GitAnswer::FilePair(pair) => Ok(pair),
        _ => panic!("file pair expected"),
    }
}

fn file_history(
    worker: &std::sync::mpsc::Sender<git::GitRequest>,
    rx: &Receiver<Msg>,
    root: &Path,
    rel: &str,
    anchor: Option<Oid>,
    skip: usize,
    id: u64,
) -> std::sync::Arc<git::FileHistory> {
    let request = git::GitRequest::FileHistory {
        request_id: id,
        checkout: CheckoutId(root.to_path_buf()),
        rel: rel.into(),
        anchor,
        skip,
    };
    match query(worker, rx, request, id) {
        Ok(git::GitAnswer::FileHistory(page)) => page,
        other => panic!("history page expected: {:?}", other.err()),
    }
}

fn text(state: &ContentState) -> Option<&str> {
    match state {
        ContentState::Text(text) => Some(text),
        _ => None,
    }
}

#[test]
fn file_review_head_work_pairs_are_typed_bounded_and_read_only() {
    use antty::compare::{DriftKind, FileStatus};
    use antty::context::ContentUnavailable;
    use git::FilePairSource::HeadWork;
    use std::os::unix::fs::PermissionsExt;
    let tmp = TempDir::new("file-review-head");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(repo.join("real")).unwrap();
    git(&repo, &["init", "-q"]);
    for (rel, body) in [
        ("dirty.txt", "one\n"),
        ("same.txt", "same\n"),
        (".gitignore", "*.log\n"),
        ("tool.sh", "#!/bin/sh\n"),
        ("cfg", "file\n"),
        ("real/inner.txt", "inner\n"),
        ("big.txt", "small\n"),
        ("a*b?.txt", "glob-1\n"),
        ("axbz.txt", "sibling\n"),
        ("deleted.txt", "gone soon\n"),
    ] {
        std::fs::write(repo.join(rel), body).unwrap();
    }
    std::fs::write(repo.join("bin.dat"), [0u8, 1, 2]).unwrap();
    std::os::unix::fs::symlink("same.txt", repo.join("link")).unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "A"]);
    let head = oid(&repo, "HEAD");
    std::fs::write(repo.join("dirty.txt"), "two\n").unwrap();
    std::fs::write(repo.join("new.txt"), "untracked\n").unwrap();
    std::fs::write(repo.join("ignored.log"), "ignored\n").unwrap();
    std::fs::write(repo.join("bin.dat"), [0u8, 1, 3]).unwrap();
    std::fs::set_permissions(repo.join("tool.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::remove_file(repo.join("cfg")).unwrap();
    std::fs::create_dir(repo.join("cfg")).unwrap();
    std::fs::write(repo.join("cfg/x.toml"), "x\n").unwrap();
    std::fs::remove_file(repo.join("link")).unwrap();
    std::os::unix::fs::symlink("dirty.txt", repo.join("link")).unwrap();
    std::fs::rename(repo.join("real"), repo.join("real2")).unwrap();
    std::os::unix::fs::symlink("real2", repo.join("real")).unwrap();
    std::fs::write(repo.join("big.txt"), "z".repeat((1 << 20) + 1)).unwrap();
    std::fs::write(repo.join("unrelated.bin"), vec![7u8; 3 << 20]).unwrap();
    std::fs::write(repo.join("a*b?.txt"), "glob-2\n").unwrap();
    std::fs::remove_file(repo.join("deleted.txt")).unwrap();
    let before = repo_state(&repo);

    let (tx, rx) = mpsc::sync_channel(8);
    let worker = git::spawn_queries(tx);
    let mut id = 0;
    let mut pair = |rel: &str| {
        id += 1;
        file_pair(&worker, &rx, &repo, rel, HeadWork, id).unwrap()
    };
    let dirty = pair("dirty.txt");
    assert_eq!(dirty.status, FileStatus::Changed(vec![DriftKind::Content]));
    assert_eq!(
        dirty.endpoints[0],
        git::FileEndpoint::Head(HeadState::Symbolic { full_ref: "refs/heads/main".into(), commit: Some(head) })
    );
    assert!(dirty.content.patch.as_deref().is_some_and(|p| p.contains("-one\n+two\n")));
    assert_eq!(pair("same.txt").status, FileStatus::Identical);
    let new = pair("new.txt");
    assert_eq!((new.status.clone(), text(&new.content.sides[1])), (FileStatus::Added, Some("untracked\n")));
    let ignored = pair("ignored.log");
    assert_eq!(
        ignored.status,
        FileStatus::OutsideCapture("ignored or excluded"),
        "present but ignored is not a deletion"
    );
    assert_eq!(*ignored.content.sides[1], ContentState::Unavailable(ContentUnavailable::NotCaptured));
    let binary = pair("bin.dat");
    assert_eq!(binary.status, FileStatus::Changed(vec![DriftKind::Content]), "raw bytes decide, not a text hunk");
    assert_eq!(*binary.content.sides[1], ContentState::Unavailable(ContentUnavailable::Binary));
    let mode = pair("tool.sh");
    assert_eq!((mode.status.clone(), mode.content.patch.is_none()), (FileStatus::Changed(vec![DriftKind::Mode]), true));
    let replaced = pair("cfg");
    assert_eq!(replaced.status, FileStatus::Changed(vec![DriftKind::Type]));
    assert_eq!(replaced.entries[1].as_ref().map(|e| e.kind), Some(PathKind::Directory));
    let link = pair("link");
    assert_eq!(link.status, FileStatus::Changed(vec![DriftKind::Content]));
    assert_eq!(
        [text(&link.content.sides[0]), text(&link.content.sides[1])],
        [Some("same.txt"), Some("dirty.txt")],
        "targets, never followed"
    );
    assert_eq!(pair("real/inner.txt").status, FileStatus::Deleted, "no path through a symlinked ancestor");
    let big = pair("big.txt");
    assert_eq!(big.status, FileStatus::Changed(vec![DriftKind::UnknownContent]));
    assert_eq!(*big.content.sides[1], ContentState::Unavailable(ContentUnavailable::TooLarge));
    assert_eq!(pair("a*b?.txt").status, FileStatus::Changed(vec![DriftKind::Content]));
    assert_eq!(pair("axbz.txt").status, FileStatus::Identical, "a pathspec glob never reaches a sibling");
    assert_eq!(pair("absent.txt").status, FileStatus::AbsentBoth);
    assert_eq!(pair("deleted.txt").status, FileStatus::Deleted);

    std::fs::write(repo.join("dirty.txt"), "three\n").unwrap();
    assert!(
        dirty.content.patch.as_deref().is_some_and(|p| p.contains("+two\n") && !p.contains("three")),
        "the pair is immutable"
    );
    assert_eq!(repo_state(&repo), before, "queries leave HEAD, refs, index and objects untouched");
}

#[test]
fn file_review_unborn_detached_non_git_and_missing_objects() {
    use antty::compare::{DriftKind, FileStatus};
    use antty::context::ContentUnavailable;
    use git::FilePairSource::HeadWork;
    let tmp = TempDir::new("file-review-heads");
    let (tx, rx) = mpsc::sync_channel(8);
    let worker = git::spawn_queries(tx);

    let unborn = tmp.0.join("unborn");
    std::fs::create_dir_all(&unborn).unwrap();
    git(&unborn, &["init", "-q"]);
    std::fs::write(unborn.join("x.txt"), "first\n").unwrap();
    let pair = file_pair(&worker, &rx, &unborn, "x.txt", HeadWork, 1).unwrap();
    assert_eq!(
        pair.endpoints[0],
        git::FileEndpoint::Head(HeadState::Symbolic { full_ref: "refs/heads/main".into(), commit: None })
    );
    assert_eq!(pair.status, FileStatus::Added, "a verified unborn HEAD is an empty baseline");
    let history = file_history(&worker, &rx, &unborn, "x.txt", None, 0, 2);
    assert_eq!((history.anchor.clone(), history.commits.len()), (None, 0));

    let repo = repo_with_branches(&tmp.0);
    git(&repo, &["switch", "-q", "--detach", "feature"]);
    let pair = file_pair(&worker, &rx, &repo, "a.txt", HeadWork, 3).unwrap();
    assert_eq!(pair.endpoints[0], git::FileEndpoint::Head(HeadState::Detached(oid(&repo, "feature"))));
    assert_eq!(pair.status, FileStatus::Identical);

    let plain = tmp.0.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::write(plain.join("x.txt"), "x\n").unwrap();
    let err = file_pair(&worker, &rx, &plain, "x.txt", HeadWork, 4).unwrap_err();
    assert!(err.contains("Not a Git checkout"), "{err}");

    let blob = git(&repo, &["rev-parse", "HEAD:a.txt"]);
    let blob = blob.trim();
    std::fs::remove_file(repo.join(".git/objects").join(&blob[..2]).join(&blob[2..])).unwrap();
    // A fresh worker: blobs already read stay valid by object ID, so a cache may still hold them.
    let (tx, fresh) = mpsc::sync_channel(8);
    let worker = git::spawn_queries(tx);
    let pair = file_pair(&worker, &fresh, &repo, "a.txt", HeadWork, 5).unwrap();
    assert_eq!(pair.status, FileStatus::Changed(vec![DriftKind::UnknownContent]), "a missing object is never equal");
    assert_eq!(*pair.content.sides[0], ContentState::Unavailable(ContentUnavailable::Unreadable));
}

#[test]
fn file_review_history_is_exact_path_from_one_anchor_with_actual_parents() {
    use antty::compare::FileStatus;
    use git::FilePairSource::Commit;
    let tmp = TempDir::new("file-review-history");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(repo.join("d")).unwrap();
    std::fs::create_dir_all(repo.join("sub")).unwrap();
    git(&repo, &["init", "-q"]);
    let commit = |files: &[(&str, &str)], message: &str| {
        for (rel, body) in files {
            std::fs::write(repo.join(rel), body).unwrap();
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", message]);
        oid(&repo, "HEAD")
    };
    let root = commit(&[("f.txt", "1\n"), ("d/x", "x\n"), ("sub/s.txt", "s1\n")], "R");
    let second = commit(&[("f.txt", "2\n")], "2");
    commit(&[("other.txt", "o\n")], "3");
    git(&repo, &["switch", "-qc", "side"]);
    let sibling = commit(&[("f.txt", "side\n")], "S");
    git(&repo, &["switch", "-q", "main"]);
    let fourth = commit(&[("f.txt", "4\n")], "4");
    git(&repo, &["switch", "-qc", "m2"]);
    let m2 = commit(&[("f.txt", "m2\n")], "M2");
    git(&repo, &["switch", "-q", "main"]);
    let fifth = commit(&[("f.txt", "5\n"), ("sub/s.txt", "s2\n")], "5");
    git(&repo, &["merge", "-q", "-s", "ours", "--no-commit", "--no-ff", "m2"]);
    let merge = commit(&[("f.txt", "merged\n")], "M");
    let below = commit(&[("d/x", "y\n")], "6");
    std::fs::remove_dir_all(repo.join("d")).unwrap();
    let typed = commit(&[("d", "file-d\n")], "7");
    let glob = commit(&[("a*b.txt", "a\n"), ("axb.txt", "a\n")], "8");
    commit(&[("axb.txt", "b\n")], "9");
    let before = repo_state(&repo);

    let (tx, rx) = mpsc::sync_channel(8);
    let worker = git::spawn_queries(tx);
    let page = file_history(&worker, &rx, &repo, "f.txt", None, 0, 1);
    let oids: Vec<Oid> = page.commits.iter().map(|c| c.oid.clone()).collect();
    assert_eq!(page.anchor, Some(oid(&repo, "HEAD")));
    assert!(!page.has_more);
    assert_eq!(oids.first(), Some(&merge), "topological, newest first");
    assert_eq!(oids.last(), Some(&root));
    let mut found = oids.clone();
    found.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    let mut expected = vec![merge.clone(), fifth.clone(), m2.clone(), fourth, second.clone(), root.clone()];
    expected.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    assert_eq!(found, expected, "reachable from HEAD only: the unmerged sibling {sibling:?} is not listed");
    assert_eq!(page.commits[0].subject, "M");
    let root_time: i64 = git(&repo, &["show", "-s", "--format=%ct", root.as_str()]).trim().parse().unwrap();
    let committed = page.commits.iter().find(|c| c.oid == root).unwrap().committed;
    assert_eq!(committed.map(|t| t.timestamp()), Some(root_time), "each commit carries its committer date");
    let head = git::GitRequest::FileHead { request_id: 99, checkout: CheckoutId(repo.clone()) };
    match query(&worker, &rx, head, 99) {
        Ok(git::GitAnswer::Head(HeadState::Symbolic { commit, .. })) => assert_eq!(commit, Some(oid(&repo, "HEAD"))),
        other => panic!("the checkout's HEAD: {:?}", other.err()),
    }
    let tips = |oid: &Oid| page.commits.iter().find(|c| c.oid == *oid).unwrap().branches.clone();
    assert_eq!((tips(&m2), tips(&merge)), (vec!["m2".to_string()], Vec::new()), "local branch tips pointing there now");

    let parents = match query(
        &worker,
        &rx,
        git::GitRequest::FileParents { request_id: 2, checkout: CheckoutId(repo.clone()), commit: merge.clone() },
        2,
    ) {
        Ok(git::GitAnswer::FileParents(parents)) => parents,
        _ => panic!("parents expected"),
    };
    assert_eq!(parents, vec![fifth.clone(), m2.clone()], "header order");
    let first =
        file_pair(&worker, &rx, &repo, "f.txt", Commit { commit: merge.clone(), parent: Some(fifth) }, 3).unwrap();
    let other = file_pair(&worker, &rx, &repo, "f.txt", Commit { commit: merge.clone(), parent: Some(m2) }, 4).unwrap();
    assert_eq!([text(&first.content.sides[0]), text(&other.content.sides[0])], [Some("5\n"), Some("m2\n")]);
    assert_eq!(text(&first.content.sides[1]), Some("merged\n"));
    let added = file_pair(&worker, &rx, &repo, "f.txt", Commit { commit: root.clone(), parent: None }, 5).unwrap();
    assert_eq!((added.status.clone(), added.endpoints[0].clone()), (FileStatus::Added, git::FileEndpoint::BeforeRoot));
    assert!(added.content.patch.as_deref().is_some_and(|p| p.contains("+1\n")));
    assert!(
        file_pair(&worker, &rx, &repo, "f.txt", Commit { commit: second, parent: None }, 6).is_err(),
        "only a verified root has no parent"
    );
    let deleted =
        file_pair(&worker, &rx, &repo, "d/x", Commit { commit: typed.clone(), parent: Some(below.clone()) }, 7)
            .unwrap();
    assert_eq!(deleted.status, FileStatus::Deleted);

    let d = file_history(&worker, &rx, &repo, "d", None, 0, 8);
    assert_eq!(
        d.commits.iter().map(|c| c.oid.clone()).collect::<Vec<_>>(),
        vec![typed],
        "descendant-only commits are not file changes"
    );
    let star = file_history(&worker, &rx, &repo, "a*b.txt", None, 0, 9);
    assert_eq!(star.commits.iter().map(|c| c.oid.clone()).collect::<Vec<_>>(), vec![glob], "the path is literal");
    let sub = file_history(&worker, &rx, &repo.join("sub"), "s.txt", None, 0, 10);
    // The `-s ours` merge differs from its second parent at sub/s.txt, so full history keeps it.
    let subjects: Vec<&str> = sub.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, ["M", "5", "R"], "checkout-relative path in a subdirectory checkout");
    let same = file_pair(&worker, &rx, &repo.join("sub"), "s.txt", git::FilePairSource::HeadWork, 11).unwrap();
    assert_eq!(same.status, FileStatus::Identical);
    assert_eq!(repo_state(&repo), before, "history and pairs never write");
}

#[test]
fn file_review_history_pages_from_a_fixed_anchor_and_shallow_parents_are_unavailable() {
    let tmp = TempDir::new("file-review-pages");
    let repo = tmp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    for i in 0..55 {
        std::fs::write(repo.join("p.txt"), format!("{i}\n")).unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-qm", &format!("p{i}")]);
    }
    let (tx, rx) = mpsc::sync_channel(8);
    let worker = git::spawn_queries(tx);
    let first = file_history(&worker, &rx, &repo, "p.txt", None, 0, 1);
    assert_eq!((first.commits.len(), first.has_more), (50, true));
    std::fs::write(repo.join("p.txt"), "moved\n").unwrap();
    git(&repo, &["commit", "-qam", "after discovery"]);
    let second = file_history(&worker, &rx, &repo, "p.txt", first.anchor.clone(), first.next_skip, 2);
    assert_eq!((second.commits.len(), second.has_more), (5, false));
    let mut all: Vec<&str> = first.commits.iter().chain(&second.commits).map(|c| c.subject.as_str()).collect();
    assert!(!all.contains(&"after discovery"), "later pages keep the first anchor");
    all.sort_unstable();
    all.dedup();
    assert_eq!(all.len(), 55, "no duplicates, nothing skipped");

    let shallow = tmp.0.join("shallow");
    git(&tmp.0, &["clone", "-q", "--depth", "1", &format!("file://{}", repo.display()), shallow.to_str().unwrap()]);
    let head = oid(&shallow, "HEAD");
    let parents = match query(
        &worker,
        &rx,
        git::GitRequest::FileParents { request_id: 3, checkout: CheckoutId(shallow.clone()), commit: head.clone() },
        3,
    ) {
        Ok(git::GitAnswer::FileParents(parents)) => parents,
        _ => panic!("parents expected"),
    };
    assert_eq!(parents.len(), 1, "the header names a parent the clone does not have");
    let err = file_pair(
        &worker,
        &rx,
        &shallow,
        "p.txt",
        git::FilePairSource::Commit { commit: head, parent: Some(parents[0].clone()) },
        4,
    )
    .unwrap_err();
    assert!(err.contains("unavailable"), "a missing parent is not a root: {err}");
}

struct ActionQueries {
    worker: std::sync::mpsc::Sender<git::GitRequest>,
    rx: Receiver<Msg>,
}

impl ActionQueries {
    fn new() -> Self {
        let (tx, rx) = mpsc::sync_channel(8);
        Self { worker: git::spawn_queries(tx), rx }
    }

    fn refs(&self, root: &Path) -> Result<std::sync::Arc<git::ActionRefs>, String> {
        let request = git::GitRequest::ActionRefs { request_id: 1, checkout: CheckoutId(root.to_owned()) };
        match query(&self.worker, &self.rx, request, 1)? {
            git::GitAnswer::ActionRefs(found) => Ok(found),
            _ => panic!("ref catalogue expected"),
        }
    }

    fn range(
        &self,
        root: &Path,
        tip: &Oid,
        base: Option<&Oid>,
        skip: usize,
    ) -> Result<std::sync::Arc<git::ActionRangePage>, String> {
        let request = git::GitRequest::ActionRange {
            request_id: 1,
            checkout: CheckoutId(root.to_owned()),
            tip: tip.clone(),
            base: base.cloned(),
            skip,
        };
        match query(&self.worker, &self.rx, request, 1)? {
            git::GitAnswer::ActionRange(found) => Ok(found),
            _ => panic!("commit range expected"),
        }
    }
}

#[test]
fn git_actions_ranges_and_catalogue_read_only() {
    use antty::compare::{DriftKind, EndpointSpec};
    use git::ActionSide;
    let tmp = TempDir::new("actions-fork");
    let repo = repo_with_branches(&tmp.0);
    let common = oid(&repo, "main");
    let feature = oid(&repo, "feature");
    std::fs::write(repo.join("main.txt"), "main only\n").unwrap();
    git(&repo, &["add", "main.txt"]);
    git_dated(&repo, "2026-02-02T13:00:00-03:30", &["commit", "-qm", "main advances"]);
    let base = oid(&repo, "main");
    git(&repo, &["switch", "-qc", "merge-input", common.as_str()]);
    git_dated(&repo, "2026-02-20T13:00:00Z", &["commit", "--allow-empty", "-qm", "late date"]);
    let input = oid(&repo, "HEAD");
    git(&repo, &["switch", "-q", "feature"]);
    git_dated(&repo, "2026-01-03T13:00:00Z", &["merge", "--no-ff", "-qm", "early merge\u{1b}", "merge-input"]);
    let tip = oid(&repo, "HEAD");
    git(&repo, &["branch", "local-only"]);
    git(&repo, &["update-ref", "refs/remotes/origin/trunk", common.as_str()]);
    git(&repo, &["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/trunk"]);
    git(&repo, &["tag", "-am", "release", "release", tip.as_str()]);
    git(&repo, &["tag", "tree-only", "HEAD^{tree}"]);
    std::fs::write(repo.join("a.txt"), "dirty before graph\n").unwrap();
    let before = repo_state(&repo);
    let q = ActionQueries::new();
    let catalogue = q.refs(&repo).unwrap();
    assert_eq!(catalogue.remote_defaults, [("refs/remotes/origin/HEAD".into(), "refs/remotes/origin/trunk".into())]);
    let find = |name| catalogue.refs.iter().find(|r| r.full_ref == name).map(|r| &r.commit);
    assert_eq!(find("refs/heads/local-only"), Some(&tip));
    assert_eq!(find("refs/tags/release"), Some(&tip));
    assert_eq!(find("refs/tags/tree-only"), None);
    assert_eq!(find("refs/remotes/origin/HEAD"), None);

    let page = q.range(&repo, &tip, Some(&base), 0).unwrap();
    assert_eq!(page.common_bases, std::slice::from_ref(&common));
    let index = |oid: &Oid| page.commits.iter().position(|c| &c.oid == oid).unwrap();
    let merge = &page.commits[index(&tip)];
    assert_eq!(merge.parents, [feature.clone(), input.clone()]);
    assert!(index(&tip) < index(&input), "child precedes parent regardless of dates");
    assert_eq!(merge.side, ActionSide::Tip);
    assert!(!merge.subject.contains('\u{1b}'));
    let main = &page.commits[index(&base)];
    assert_eq!(main.side, ActionSide::Base);
    assert_eq!(main.parents, std::slice::from_ref(&common));
    assert_eq!(main.committed.unwrap().format("%:z").to_string(), "-03:30");
    assert!(page.summaries.iter().any(|c| c.oid == common && c.subject == "A"));
    assert!(page.summaries.iter().all(|c| c.side == ActionSide::Ancestry));
    let equal = q.range(&repo, &tip, Some(&tip), 0).unwrap();
    assert_eq!(equal.common_bases, std::slice::from_ref(&tip));
    assert!(equal.commits.is_empty());
    assert_eq!(equal.summaries.len(), 1);
    assert_eq!(repo_state(&repo), before);
    assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "dirty before graph\n");

    git(&repo, &["switch", "-q", "--detach"]);
    git(&repo, &["branch", "-D", "feature"]);
    assert_eq!(q.refs(&repo).unwrap().head, HeadState::Detached(tip.clone()));
    assert_eq!(q.range(&repo, &tip, None, 0).unwrap().commits[0].oid, tip);
    let compare = |a: &Oid, b| {
        let request = git::GitRequest::Compare {
            request_id: 1,
            checkout: CheckoutId(repo.clone()),
            endpoints: [EndpointSpec::Ref(a.as_str().into()), b],
            nested: Vec::new(),
            watch: None,
        };
        let git::GitAnswer::Comparison(result) = query(&q.worker, &q.rx, request, 1).unwrap() else {
            panic!("comparison expected");
        };
        result
    };
    let inspect = |comparison: std::sync::Arc<antty::compare::CompareResult>, path: &str| {
        let row = comparison.relations.iter().position(|r| r.path() == Path::new(path)).unwrap();
        let git::GitAnswer::Pair(pair) =
            query(&q.worker, &q.rx, git::GitRequest::InspectPair { request_id: 1, comparison, row }, 1).unwrap()
        else {
            panic!("pair expected");
        };
        pair
    };
    git(&repo, &["update-ref", "refs/heads/main", tip.as_str()]);
    let divergence = compare(&common, EndpointSpec::Ref(tip.as_str().into()));
    let tips = compare(&base, EndpointSpec::Ref(tip.as_str().into()));
    assert!(!divergence.relations.iter().any(|r| r.path() == Path::new("main.txt")));
    assert!(tips.relations.iter().any(|r| r.path() == Path::new("main.txt") && r.changes == [DriftKind::OnlyA]));
    assert!(inspect(tips, "main.txt").patch.unwrap().contains("-main only"));
    std::fs::write(repo.join("a.txt"), "dirty when run\n").unwrap();
    let work = compare(&tip, EndpointSpec::Work);
    let pair = inspect(work, "a.txt");
    assert_eq!(*pair.sides[1], ContentState::Text("dirty when run\n".into()));
}

#[test]
fn git_actions_range_pagination_and_shallow_boundaries() {
    let tmp = TempDir::new("actions-pages");
    let repo = repo_with_branches(&tmp.0);
    for i in 0..53 {
        git(&repo, &["commit", "--allow-empty", "-qm", &format!("old {i}")]);
    }
    let q = ActionQueries::new();
    let tip = oid(&repo, "HEAD");
    let first = q.range(&repo, &tip, None, 0).unwrap();
    assert_eq!((first.commits.len(), first.next_skip), (50, Some(50)));
    git(&repo, &["commit", "--allow-empty", "-qm", "not in pinned walk"]);
    let second = q.range(&repo, &tip, None, first.next_skip.unwrap()).unwrap();
    assert_eq!(second.next_skip, None);
    let commits: Vec<_> = first.commits.iter().chain(&second.commits).collect();
    assert_eq!(commits.len(), 54);
    assert_eq!(commits.first().unwrap().subject, "old 52");
    assert_eq!(commits.last().unwrap().subject, "A");
    assert!(commits.windows(2).all(|pair| pair[0].parents == [pair[1].oid.clone()]));
    assert!(commits.iter().all(|c| c.side == git::ActionSide::Ancestry));

    let shallow = tmp.0.join("shallow");
    git(&tmp.0, &["clone", "-q", "--depth", "1", &format!("file://{}", repo.display()), shallow.to_str().unwrap()]);
    let head = oid(&shallow, "HEAD");
    let page = q.range(&shallow, &head, None, 0).unwrap();
    assert_eq!(page.commits.len(), 1);
    assert!(page.commits[0].shallow);
    assert_eq!(page.commits[0].parents, std::slice::from_ref(&tip));
    assert!(q.range(&shallow, &tip, None, 0).is_err());
}

#[test]
fn git_actions_unborn_unrelated_and_criss_cross() {
    let tmp = TempDir::new("actions-bases");
    let repo = tmp.0.join("repo");
    std::fs::create_dir(&repo).unwrap();
    let q = ActionQueries::new();
    assert!(q.refs(&repo).unwrap_err().contains("Not a Git checkout"));
    git(&repo, &["init", "-q"]);
    assert_eq!(q.refs(&repo).unwrap().head, HeadState::Symbolic { full_ref: "refs/heads/main".into(), commit: None });
    git(&repo, &["commit", "--allow-empty", "-qm", "common"]);
    let common = oid(&repo, "HEAD");
    let tree = oid(&repo, "HEAD^{tree}");
    let make = |name: &str, parents: &[&Oid]| {
        let mut args = vec!["commit-tree", tree.as_str(), "-m", name];
        for parent in parents {
            args.extend(["-p", parent.as_str()]);
        }
        Oid::parse(git(&repo, &args).trim()).unwrap()
    };
    let unrelated = make("unrelated", &[]);
    let page = q.range(&repo, &common, Some(&unrelated), 0).unwrap();
    assert!(page.common_bases.is_empty());
    assert_eq!(page.commits.len(), 2);
    let left = make("left", &[&common]);
    let right = make("right", &[&common]);
    let a = make("left merge", &[&left, &right]);
    let b = make("right merge", &[&right, &left]);
    let page = q.range(&repo, &b, Some(&a), 0).unwrap();
    assert_eq!(page.common_bases.iter().collect::<std::collections::BTreeSet<_>>(), [&left, &right].into());
    assert_eq!(page.commits.len(), 2);
    assert_eq!(page.summaries.len(), 4);
    let rel = left.as_str();
    std::fs::remove_file(repo.join(".git/objects").join(&rel[..2]).join(&rel[2..])).unwrap();
    assert!(q.range(&repo, &left, None, 0).is_err());
}
