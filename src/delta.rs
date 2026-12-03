use antty::model::{EventDetail, FileEvent, Model};
use antty::snapshot;

/// Convert omp's numbered edit lines into unified hunks. Context numbers refer to old
/// lines, additions to new lines; blank lines or skipped line numbers separate hunks.
fn numbered_hunks(diff: &str) -> Option<String> {
    struct Hunk {
        old_start: i64,
        new_start: i64,
        old_next: i64,
        new_next: i64,
        old_count: usize,
        new_count: usize,
        changed: bool,
        body: String,
    }

    fn finish(hunk: Hunk, out: &mut String) -> i64 {
        if hunk.changed {
            let old_start = if hunk.old_count == 0 { hunk.old_start - 1 } else { hunk.old_start };
            let new_start = if hunk.new_count == 0 { hunk.new_start - 1 } else { hunk.new_start };
            out.push_str(&format!(
                "@@ -{old_start},{} +{new_start},{} @@\n{}",
                hunk.old_count, hunk.new_count, hunk.body
            ));
        }
        hunk.new_next - hunk.old_next
    }

    let mut out = String::new();
    let mut current: Option<Hunk> = None;
    let mut offset = 0i64;
    for line in diff.lines() {
        if line.is_empty() {
            if let Some(hunk) = current.take() {
                offset = finish(hunk, &mut out);
            }
            continue;
        }
        let mark = line.chars().next()?;
        if !matches!(mark, '+' | '-' | ' ') {
            return None;
        }
        let rest = &line[mark.len_utf8()..];
        let (number, text) = rest.trim_start().split_once('|')?;
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let number: i64 = number.parse().ok()?;
        if number < 1 {
            return None;
        }
        let contiguous =
            current.as_ref().is_some_and(|hunk| number == if mark == '+' { hunk.new_next } else { hunk.old_next });
        if current.is_some() && !contiguous {
            offset = finish(current.take().unwrap(), &mut out);
        }
        let hunk = current.get_or_insert_with(|| {
            let (old, new) = if mark == '+' { (number - offset, number) } else { (number, number + offset) };
            Hunk {
                old_start: old,
                new_start: new,
                old_next: old,
                new_next: new,
                old_count: 0,
                new_count: 0,
                changed: false,
                body: String::new(),
            }
        });
        if hunk.old_next < 1 || hunk.new_next < 1 {
            return None;
        }
        hunk.body.push(mark);
        hunk.body.push_str(text);
        hunk.body.push('\n');
        if mark != '+' {
            hunk.old_count += 1;
            hunk.old_next += 1;
        }
        if mark != '-' {
            hunk.new_count += 1;
            hunk.new_next += 1;
        }
        hunk.changed |= mark != ' ';
    }
    if let Some(hunk) = current {
        finish(hunk, &mut out);
    }
    Some(out)
}

/// Whether `event_patch` can produce a patch, without diffing recorded texts.
pub fn patch_available(model: &Model, e: &FileEvent) -> bool {
    match &e.detail {
        EventDetail::Fs { diff: Some(d), .. } => !d.is_empty(),
        EventDetail::Removed if e.content.is_none() => false,
        EventDetail::Written { .. } | EventDetail::Fs { diff: None, .. } | EventDetail::Removed => {
            matches!((model.event_before(e).and_then(|s| s.patch_text()), e.after_text()),
                (Some(old), Some(new)) if old != new)
        }
        EventDetail::Diff(d) if has_unified_hunk(d) => true,
        EventDetail::Diff(d) => numbered_hunks(d).is_some_and(|h| !h.is_empty()),
        _ => false,
    }
}

fn has_unified_hunk(diff: &str) -> bool {
    diff.lines().any(|line| line.starts_with("@@"))
}

/// Unified diff with `---`/`+++` headers for `e`, for delta's stdin.
pub fn event_patch(model: &Model, e: &FileEvent) -> Result<String, &'static str> {
    let hunks = match &e.detail {
        EventDetail::Fs { diff: Some(d), .. } => d.clone(),
        EventDetail::Written { .. } | EventDetail::Fs { diff: None, .. } | EventDetail::Removed => {
            if matches!(e.detail, EventDetail::Removed) && e.content.is_none() {
                return Err("no diff for this event");
            }
            let prev =
                model.event_before(e).and_then(|s| s.patch_text()).ok_or("baseline unavailable in this context")?;
            let after = e.after_text().ok_or("result content unavailable in this context")?;
            snapshot::unified(prev, after)
        }
        EventDetail::Diff(d) if has_unified_hunk(d) => d.clone(),
        EventDetail::Diff(d) => numbered_hunks(d).ok_or("no unified diff for this event")?,
        EventDetail::Moved { .. } | EventDetail::Search { .. } | EventDetail::None => {
            return Err("no diff for this event");
        }
    };
    if hunks.is_empty() {
        return Err("no changes to show");
    }
    let label = match e.scope {
        antty::model::Scope::Project(i) => model.project_display(i, &e.rel),
        _ => e.rel.to_string_lossy().into_owned(),
    };
    Ok(format!("--- {label}\n+++ {label}\n{hunks}"))
}

/// `delta` paging `patch`; under `no_color` every style is plain and the `+`/`-` markers stay, so
/// the diff still reads without colour.
pub fn invocation(patch: String, no_color: bool) -> antty::tui::Invocation {
    let mut args: Vec<std::ffi::OsString> = vec!["--paging".into(), "always".into()];
    if no_color {
        args.extend(
            [
                "--syntax-theme",
                "none",
                "--keep-plus-minus-markers",
                "--file-decoration-style",
                "none",
                "--hunk-header-decoration-style",
                "none",
            ]
            .map(Into::into),
        );
        for style in [
            "--minus-style",
            "--plus-style",
            "--minus-emph-style",
            "--plus-emph-style",
            "--minus-non-emph-style",
            "--plus-non-emph-style",
            "--zero-style",
            "--file-style",
            "--hunk-header-style",
        ] {
            args.extend([style.into(), "normal".into()]);
        }
    }
    antty::tui::Invocation { program: "delta".into(), args, suspend: true, stdin: Some(patch) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use antty::model::{FsChange, ParticipantId, Scope, TouchKind, TouchSource};
    use std::path::PathBuf;

    fn event(detail: EventDetail) -> FileEvent {
        let start = chrono::Utc::now();
        FileEvent {
            who: ParticipantId(0),
            rel: PathBuf::from("a.rs"),
            scope: Scope::Project(0),
            kind: TouchKind::Write,
            source: TouchSource::Tool("edit".into()),
            start,
            end: start + chrono::Duration::seconds(1),
            tool_call_id: None,
            detail,
            context: Default::default(),
            time_evidence: antty::context::TimeEvidence::Recorded,
            content: None,
            observation: None,
            rename: None,
            unavailable_author: None,
        }
    }

    #[test]
    fn claude_hunks_keep_their_original_content() {
        let model = Model::new(vec![PathBuf::from("/tmp/x")]);
        let e = event(EventDetail::Diff("@@ -1,1 +1,1 @@\n-old\n+new\n".into()));
        assert_eq!(event_patch(&model, &e), Ok("--- a.rs\n+++ a.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n".into()));
    }

    #[test]
    fn numbered_edit_renders_without_snapshots() {
        let model = Model::new(vec![PathBuf::from("/tmp/x")]);
        let e = event(EventDetail::Diff("-1|old\n+1|new\n".into()));
        assert_eq!(event_patch(&model, &e), Ok("--- a.rs\n+++ a.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n".into()));
    }

    #[test]
    fn numbered_edit_matches_live_omp_insertion() {
        let model = Model::new(vec![PathBuf::from("/tmp/x")]);
        let e = event(EventDetail::Diff(
            " 3|mod cli;\n 4|mod cmdline;\n+5|mod delta;\n 5|mod editor;\n 6|mod model;".into(),
        ));
        assert_eq!(
            event_patch(&model, &e),
            Ok(concat!(
                "--- a.rs\n+++ a.rs\n@@ -3,4 +3,5 @@\n",
                " mod cli;\n mod cmdline;\n+mod delta;\n mod editor;\n mod model;\n"
            )
            .into())
        );
    }

    #[test]
    fn numbered_edit_keeps_disjoint_hunks_and_adjusts_new_line_numbers() {
        let model = Model::new(vec![PathBuf::from("/tmp/x")]);
        let e = event(EventDetail::Diff(
            " 261|old context\n\n 274|before\n 275|near\n+276|first\n+277|second\n 276|after\n\n 299|far\n-300|old\n+302|replacement\n".into()
        ));
        assert_eq!(
            event_patch(&model, &e),
            Ok(concat!(
                "--- a.rs\n+++ a.rs\n",
                "@@ -274,3 +274,5 @@\n before\n near\n+first\n+second\n after\n",
                "@@ -299,2 +301,2 @@\n far\n-old\n+replacement\n"
            )
            .into())
        );
    }

    #[test]
    fn malformed_numbered_edit_has_no_unified_diff() {
        let model = Model::new(vec![PathBuf::from("/tmp/x")]);
        assert_eq!(
            event_patch(&model, &event(EventDetail::Diff("not a numbered diff".into()))),
            Err("no unified diff for this event")
        );
        assert_eq!(
            event_patch(&model, &event(EventDetail::Diff("… truncated\n".into()))),
            Err("no unified diff for this event")
        );
    }

    #[test]
    fn baseline_requires_evidence_for_the_old_side() {
        use antty::context::{ContentFacts, ContentState};
        let model = Model::new(vec![PathBuf::from("/tmp/x")]);
        let mut e = event(EventDetail::Written { content: "x\n".into() });
        assert_eq!(event_patch(&model, &e), Err("baseline unavailable in this context"));
        assert_eq!(crate::editor::event_line(&model, &e), None);
        e.content = Some(ContentFacts { before: Some(ContentState::Absent), after: ContentState::Text("x\n".into()) });
        assert!(event_patch(&model, &e).unwrap().contains("+x"));
        assert_eq!(crate::editor::event_line(&model, &e), Some(1));
    }

    #[test]
    fn fs_diff_is_used_and_events_without_diffs_are_rejected() {
        let model = Model::new(vec![PathBuf::from("/tmp/x")]);
        let e = event(EventDetail::Fs { change: FsChange::Modified, diff: Some("@@ -1 +1 @@\n-a\n+b\n".into()) });
        assert_eq!(event_patch(&model, &e), Ok("--- a.rs\n+++ a.rs\n@@ -1 +1 @@\n-a\n+b\n".into()));
        assert_eq!(event_patch(&model, &event(EventDetail::Removed)), Err("no diff for this event"));
        assert_eq!(
            event_patch(&model, &event(EventDetail::Fs { change: FsChange::Modified, diff: None })),
            Err("baseline unavailable in this context")
        );
        assert_eq!(event_patch(&model, &event(EventDetail::Diff(String::new()))), Err("no changes to show"));
        assert_eq!(
            event_patch(&model, &event(EventDetail::Fs { change: FsChange::Modified, diff: Some(String::new()) })),
            Err("no changes to show")
        );
    }

    #[test]
    fn patch_available_matches_event_patch() {
        use antty::context::{ContentFacts, ContentState};
        let model = Model::new(vec![PathBuf::from("/tmp/x")]);
        let mut cases = vec![
            event(EventDetail::None),
            event(EventDetail::Removed),
            event(EventDetail::Diff("@@ -1,1 +1,1 @@\n-old\n+new\n".into())),
            event(EventDetail::Diff("-1|old\n+1|new\n".into())),
            event(EventDetail::Diff(" 3|mod cli;\n 4|mod cmdline;\n+5|mod delta;\n 5|mod editor;\n 6|mod model;".into())),
            event(EventDetail::Diff(" 261|old context\n\n 274|before\n 275|near\n+276|first\n+277|second\n 276|after\n\n 299|far\n-300|old\n+302|replacement\n".into())),
            event(EventDetail::Diff("not a numbered diff".into())),
            event(EventDetail::Diff("… truncated\n".into())),
            event(EventDetail::Diff(String::new())),
            event(EventDetail::Fs { change: FsChange::Modified, diff: Some("@@ -1 +1 @@\n-a\n+b\n".into()) }),
            event(EventDetail::Fs { change: FsChange::Modified, diff: Some(String::new()) }),
            event(EventDetail::Fs { change: FsChange::Modified, diff: None }),
            event(EventDetail::Written { content: "x\n".into() }),
        ];
        for (detail, before, after) in [
            (EventDetail::Written { content: "x\n".into() }, ContentState::Absent, ContentState::Text("x\n".into())),
            (
                EventDetail::Fs { change: FsChange::Modified, diff: None },
                ContentState::Text("x\n".into()),
                ContentState::Text("x\n".into()),
            ),
            (EventDetail::Removed, ContentState::Text("x\n".into()), ContentState::Absent),
        ] {
            let mut e = event(detail);
            e.content = Some(ContentFacts { before: Some(before), after });
            cases.push(e);
        }
        for e in cases {
            assert_eq!(patch_available(&model, &e), event_patch(&model, &e).is_ok(), "{e:?}");
        }
    }
}
