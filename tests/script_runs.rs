//! Deterministic fixture for the script-run demo (`docs/demo/script-runs.tape`).

use std::path::Path;
use std::process::Command;

use antty::context::{
    AttributionEvidence, CheckoutContext, CheckoutId, CheckoutTransition, ContentFacts, ContentState, ContextId,
    EventContext, HeadState, ObservationBatch, ObservationEvidence, Oid, TransitionReason,
};
use antty::context_log::{Journal, WatchAuthor, WatchRecord};
use antty::model::{FsChange, Ts};

const OBSERVER: uuid::Uuid = uuid::Uuid::from_u128(0x5c41_0000_0000_4000_8000_0000_0000_00de);

fn utc(hms: &str) -> Ts {
    chrono::DateTime::parse_from_rfc3339(&format!("2026-01-01T{hms}Z")).unwrap().into()
}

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
        .env("GIT_AUTHOR_DATE", "2026-01-01T09:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T09:00:00Z")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// Write the demo fixture into `ANTTY_SCRIPT_RUN_DIR` (an existing, empty directory).
#[test]
#[ignore = "demo fixture generator; requires ANTTY_SCRIPT_RUN_DIR"]
fn script_run_demo_fixture() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("ANTTY_SCRIPT_RUN_DIR").expect("set ANTTY_SCRIPT_RUN_DIR to an empty directory"),
    );
    let dir = dir.canonicalize().expect("ANTTY_SCRIPT_RUN_DIR must exist");
    assert!(std::fs::read_dir(&dir).unwrap().next().is_none(), "refusing to write into a nonempty directory");
    write_demo_fixture(&dir);
}

/// The tape's waits depend on these links; check them on every test run, not only when recording.
#[test]
fn script_run_demo_fixture_links_what_the_tape_shows() {
    use antty::script_runs::{Revision, RevisionUnknown, RunOutcome, ScriptRunIndex};
    use antty::sessions::{Harness, apply_records};

    let base = std::env::temp_dir().join(format!("antty-script_runs-test-demo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();
    let dir = base.canonicalize().unwrap();
    let log = write_demo_fixture(&dir);
    let repo = dir.join("repo");

    // The order antty uses: checkout journal, transcript, then the journal's watcher records.
    let mut model = antty::model::Model::new(vec![repo.clone()]);
    let replay = antty::context_log::load(&dir.join("state"), std::slice::from_ref(&repo));
    assert!(replay.notices.is_empty(), "{:?}", replay.notices);
    for batch in &replay.batches {
        model.install_observation(batch);
    }
    let records: Vec<serde_json::Value> =
        std::fs::read_to_string(&log).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    apply_records(&mut model, Harness::Omp, &dir.join("omp/project"), &log, &records, 30);
    for record in replay.records {
        antty::attrib::apply_record(&mut model, record);
    }

    let index = ScriptRunIndex::build(&model);
    let who = model.file_participant[&log];
    let revision = |id| match index.revision_for(who, id) {
        Revision::Event(i) => Ok(model.events[i].tool_call_id.as_deref()),
        Revision::Unknown(reason) => Err(reason),
    };
    let effects = |id| index.effects(who, id).iter().map(|&i| model.events[i].rel.clone()).collect::<Vec<_>>();
    let outcome = |id: &str| model.script_runs[&(who.0, id.to_owned())].outcome;
    assert_eq!((revision("r1"), outcome("r1")), (Ok(Some("w1")), RunOutcome::Completed));
    assert_eq!(effects("r1"), [std::path::PathBuf::from("out/report.txt")]);
    assert_eq!((revision("r2"), outcome("r2")), (Ok(Some("w2")), RunOutcome::Failed));
    assert!(effects("r2").is_empty());
    assert_eq!(revision("r3"), Err(RevisionUnknown::ProposedWrite));
    std::fs::remove_dir_all(base).unwrap();
}

/// One omp session that writes, runs, rewrites and reruns `scripts/gen.py`, then replaces it with
/// a heredoc and runs it a third time; one watcher change attributed to the first run. Recorded
/// history uses the production journal writer. `dir` must be canonical: the watcher record names
/// the session log by the path antty discovers. Returns that log.
fn write_demo_fixture(dir: &Path) -> std::path::PathBuf {
    let (repo, state, project) = (dir.join("repo"), dir.join("state"), dir.join("omp/project"));
    for sub in [&repo, &state, &project, &dir.join("claude"), &dir.join("codex")] {
        std::fs::create_dir_all(sub).unwrap();
    }
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("README.md"), "report generator\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "init"]);
    let head = Oid::parse(git(&repo, &["rev-parse", "HEAD"]).trim()).unwrap();
    // Today's disk holds the last (heredoc) version; antty never reads it as an older revision.
    std::fs::create_dir_all(repo.join("scripts")).unwrap();
    std::fs::create_dir_all(repo.join("out")).unwrap();
    std::fs::write(repo.join("scripts/gen.py"), "print('v3')\n").unwrap();
    std::fs::write(repo.join("out/report.txt"), "rows: 3\n").unwrap();

    // One omp session: the title slot, then the header, then start/result pairs.
    let log = project.join("session.jsonl");
    let mut lines = vec![
        serde_json::json!({"type": "title_change", "title": "Report generator"}),
        serde_json::json!({"type": "session", "version": 3, "id": "demo", "timestamp": utc("09:59:00").to_rfc3339(),
            "cwd": repo.to_string_lossy()}),
    ];
    let mut call = |id: &str, tool: &str, args: serde_json::Value, start: &str, end: &str, error: bool| {
        lines.push(serde_json::json!({"type": "custom", "customType": "tool_execution_start",
            "data": {"toolCallId": id, "toolName": tool, "startedAt": utc(start).to_rfc3339(), "args": args}}));
        lines.push(serde_json::json!({"type": "message", "message": {"role": "toolResult", "toolCallId": id,
            "toolName": tool, "details": {}, "isError": error, "timestamp": utc(end).timestamp_millis()}}));
    };
    let script = repo.join("scripts/gen.py").to_string_lossy().into_owned();
    let v1 = "rows = 3\nopen('out/report.txt', 'w').write(f'rows: {rows}\\n')\n";
    let v2 = "rows = load()  # not defined yet\nopen('out/report.txt', 'w').write(f'rows: {rows}\\n')\n";
    let run = serde_json::json!({"command": "python3 scripts/gen.py", "i": "Generate report"});
    call("w1", "write", serde_json::json!({"path": script, "content": v1}), "10:00:05", "10:00:06", false);
    call("r1", "bash", run.clone(), "10:00:20", "10:00:22", false);
    call("w2", "write", serde_json::json!({"path": script, "content": v2}), "10:00:40", "10:00:41", false);
    call("r2", "bash", run.clone(), "10:01:00", "10:01:02", true);
    call(
        "s3",
        "bash",
        serde_json::json!({"command": "cat > scripts/gen.py <<'EOF'\nprint('v3')\nEOF", "i": "Replace generator"}),
        "10:01:20",
        "10:01:21",
        false,
    );
    call("r3", "bash", run, "10:01:40", "10:01:42", false);
    std::fs::write(&log, lines.iter().map(|l| format!("{l}\n")).collect::<String>()).unwrap();

    // The checkout was observed on main for the whole session.
    let repo_id = CheckoutId(repo.clone());
    let main = ContextId { observer: OBSERVER, sequence: 1 };
    let mut journal = Journal::open(&state, &repo_id, OBSERVER, utc("09:59:00")).unwrap();
    let mut batch = ObservationBatch::new(repo_id.clone(), 1);
    batch.contexts.push(CheckoutContext {
        id: main,
        checkout: repo_id.clone(),
        head: HeadState::Symbolic { full_ref: "refs/heads/main".into(), commit: Some(head) },
        first_observed: utc("09:59:00"),
        last_observed: utc("10:05:00"),
    });
    batch.transitions.push(CheckoutTransition {
        checkout: repo_id.clone(),
        from: None,
        to: Some(main),
        earliest: utc("09:59:00"),
        latest: utc("09:59:00"),
        reason: TransitionReason::RecordingStarted,
    });
    batch.watermark = Some(utc("10:05:00"));
    journal.batch(&batch).unwrap();
    // The first run's only captured effect, matched to its tool-call window.
    journal
        .watch(&WatchRecord {
            checkout: repo_id,
            rel: "out/report.txt".into(),
            at: utc("10:00:21"),
            change: FsChange::Created,
            context: EventContext::Observed(main),
            content: Some(ContentFacts {
                before: Some(ContentState::Absent),
                after: ContentState::Text("rows: 3\n".into()),
            }),
            evidence: ObservationEvidence {
                observer: OBSERVER,
                seq: 1,
                received_at: utc("10:00:21"),
                captured_at: Some(utc("10:00:21")),
                attribution: AttributionEvidence::WindowMatched,
            },
            rename: None,
            author: Some(WatchAuthor {
                file: log.clone(),
                call_id: "r1".into(),
                tool: "bash".into(),
                input: Some("python3 scripts/gen.py".into()),
            }),
            diff: None,
        })
        .unwrap();
    journal.end(utc("10:05:00")).unwrap();
    log
}
