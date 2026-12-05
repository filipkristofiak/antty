//! Display-only branch estimates from a checkout's HEAD reflog.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use crate::model::Ts;

#[derive(Debug)]
pub struct Estimate {
    pub branch: Arc<str>,
    pub start: Ts,
    pub end: Option<Ts>,
}

#[derive(Debug, Default)]
pub struct Reflog {
    estimates: Vec<Estimate>,
    /// When `load` began reading the log; operations ending after it are not estimated.
    loaded_at: Option<Ts>,
}

impl Reflog {
    pub fn parse(text: &str, other_ref: impl Fn(&str) -> bool) -> Self {
        enum State {
            Branch(Arc<str>),
            Detached,
            Unknown,
        }
        let classify = |name: &str| {
            if name.is_empty()
                || name == "HEAD"
                || (name.len() >= 4 && name.bytes().all(|b| b.is_ascii_hexdigit()))
                || name.contains(['~', '^', ':', '@', '{'])
                || other_ref(name)
            {
                State::Detached
            } else {
                State::Branch(Arc::from(name))
            }
        };
        let mut current = State::Unknown;
        let mut previous = None;
        let mut seg_start = None;
        let mut log = Self::default();
        for line in text.lines().filter(|line| !line.is_empty()) {
            let Some((meta, message)) = line.split_once('\t') else { return Self::default() };
            let Some(t) = meta
                .split_whitespace()
                .rev()
                .nth(1)
                .and_then(|secs| secs.parse::<i64>().ok())
                .and_then(|secs| Ts::from_timestamp(secs, 0))
            else {
                return Self::default();
            };
            if previous.is_some_and(|p| t < p) {
                return Self::default();
            }
            previous = Some(t);
            let mut close = |label| {
                let start = seg_start.replace(t).unwrap_or(t);
                if let Some(branch) = label
                    && start < t
                {
                    log.push(Estimate { branch, start, end: Some(t) });
                }
            };
            if let Some((from, to)) = message.strip_prefix("checkout: moving from ").and_then(|s| s.split_once(" to "))
            {
                let label = match (&current, classify(from)) {
                    (State::Unknown, State::Branch(a)) => Some(a),
                    (State::Branch(x), State::Branch(a)) if *x == a => Some(x.clone()),
                    _ => None,
                };
                close(label);
                current = classify(to);
            } else if message.split_once(" (start): checkout ").is_some_and(|(action, _)| !action.contains(": ")) {
                close(match current {
                    State::Branch(branch) => Some(branch),
                    _ => None,
                });
                current = State::Detached;
            } else if let Some((_, name)) = message.split_once(": returning to refs/heads/") {
                close(None);
                current = State::Branch(Arc::from(name));
            } else if let Some((from, to)) =
                message.strip_prefix("Branch: renamed refs/heads/").and_then(|s| s.split_once(" to refs/heads/"))
                && let State::Branch(branch) = &current
                && &**branch == from
            {
                close(Some(branch.clone()));
                current = State::Branch(Arc::from(to));
            } else {
                seg_start.get_or_insert(t);
            }
        }
        if let (State::Branch(branch), Some(start)) = (current, seg_start) {
            log.push(Estimate { branch, start, end: None });
        }
        log
    }

    fn push(&mut self, estimate: Estimate) {
        if let Some(last) = self.estimates.last_mut()
            && last.end == Some(estimate.start)
            && last.branch == estimate.branch
        {
            last.end = estimate.end;
        } else {
            self.estimates.push(estimate);
        }
    }

    pub fn load(root: &Path) -> Self {
        let Ok(Some(layout)) = crate::git::checkout_layout(root) else { return Self::default() };
        let loaded_at = chrono::Utc::now();
        let Ok(log) = fs::read(layout.git_dir.join("logs/HEAD")) else { return Self::default() };
        let packed = fs::read(layout.common_dir.join("packed-refs")).unwrap_or_default();
        let packed = String::from_utf8_lossy(&packed);
        let other: HashSet<_> = packed
            .lines()
            .filter(|line| !line.starts_with(['#', '^']))
            .filter_map(|line| {
                let name = line.split_whitespace().nth(1)?;
                name.strip_prefix("refs/tags/").or_else(|| name.strip_prefix("refs/remotes/"))
            })
            .collect();
        let tags = layout.common_dir.join("refs/tags");
        let remotes = layout.common_dir.join("refs/remotes");
        let parsed = Self::parse(&String::from_utf8_lossy(&log), |name| {
            other.contains(name) || tags.join(name).is_file() || remotes.join(name).is_file()
        });
        Self { loaded_at: Some(loaded_at), ..parsed }
    }

    /// Index of the one estimate that covers the whole operation [start, end]; open estimates end when the log was loaded.
    pub fn covering(&self, start: Ts, end: Ts) -> Option<usize> {
        let i = self.estimates.partition_point(|e| e.start < start).checked_sub(1)?;
        let e = &self.estimates[i];
        (start.signed_duration_since(e.start).num_seconds() >= 1 && e.end.or(self.loaded_at).is_none_or(|t| end < t))
            .then_some(i)
    }

    pub fn get(&self, i: usize) -> Option<&Estimate> {
        self.estimates.get(i)
    }

    pub fn is_empty(&self) -> bool {
        self.estimates.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: i64) -> Ts {
        Ts::from_timestamp(s, 0).unwrap()
    }

    fn parse(entries: &[(i64, &str)], other_ref: impl Fn(&str) -> bool) -> Reflog {
        let text: String = entries.iter().map(|(s, msg)| format!("old new A Name <a@b> {s} +0100\t{msg}\n")).collect();
        Reflog::parse(&text, other_ref)
    }

    fn segments(log: &Reflog) -> Vec<(&str, i64, Option<i64>)> {
        log.estimates.iter().map(|e| (&*e.branch, e.start.timestamp(), e.end.map(|t| t.timestamp()))).collect()
    }

    #[test]
    fn estimates_only_operations_strictly_inside_checkout_seconds() {
        let log = parse(
            &[
                (100, "commit (initial)"),
                (200, "checkout: moving from main to feat"),
                (250, "commit"),
                (300, "checkout: moving from feat to main"),
            ],
            |_| false,
        );
        assert_eq!(segments(&log), [("main", 100, Some(200)), ("feat", 200, Some(300)), ("main", 300, None)]);
        let branch = |start, end| log.covering(start, end).and_then(|i| log.get(i)).map(|e| &*e.branch);
        assert_eq!(branch(at(150), at(160)), Some("main"));
        assert_eq!(branch(at(150), at(200)), None);
        assert_eq!(branch(at(200), at(210)), None);
        assert_eq!(branch(Ts::from_timestamp(200, 999_999_999).unwrap(), at(210)), None);
        assert_eq!(branch(at(201), at(299)), Some("feat"));
    }

    #[test]
    fn open_estimates_stop_at_load_time() {
        let mut log = parse(&[(100, "checkout: moving from feat to main")], |_| false);
        log.loaded_at = Some(at(200));
        assert_eq!(log.covering(at(150), at(160)), Some(0));
        assert_eq!(log.covering(at(150), at(200)), None);
        assert_eq!(log.covering(at(250), at(251)), None);
        assert_eq!(segments(&log), [("main", 100, None)]);
    }

    #[test]
    fn tags_and_object_names_are_detached() {
        for message in ["checkout: moving from main to v1.0", "checkout: moving from main to abc1234"] {
            let log = parse(&[(100, "commit (initial)"), (200, message)], |name| name == "v1.0");
            assert_eq!(segments(&log), [("main", 100, Some(200))]);
            assert_eq!(log.covering(at(201), at(250)), None);
        }
    }

    #[test]
    fn mismatched_checkout_drops_the_preceding_segment() {
        let log = parse(
            &[
                (100, "commit (initial)"),
                (200, "checkout: moving from main to feat"),
                (300, "checkout: moving from other to main"),
            ],
            |_| false,
        );
        assert_eq!(segments(&log), [("main", 100, Some(200)), ("main", 300, None)]);
        assert_eq!(log.covering(at(201), at(299)), None);
    }

    #[test]
    fn rebase_detaches_and_rename_preserves_the_old_segment() {
        let log = parse(
            &[
                (300, "checkout: moving from main to feat"),
                (400, "rebase (start): checkout main"),
                (450, "rebase (finish): returning to refs/heads/feat"),
                (500, "Branch: renamed refs/heads/feat to refs/heads/feat2"),
                (550, "checkout: moving from feat2 to feat2"),
            ],
            |_| false,
        );
        assert_eq!(segments(&log), [("feat", 300, Some(400)), ("feat", 450, Some(500)), ("feat2", 500, None)]);
        assert_eq!(log.covering(at(401), at(449)), None);
        assert_eq!(log.covering(at(549), at(551)), Some(2));
    }

    #[test]
    fn pull_rebase_start_detaches_like_rebase() {
        for action in ["pull --rebase", "pull"] {
            let log = parse(
                &[
                    (100, "checkout: moving from feat to main"),
                    (300, &format!("{action} (start): checkout 0123abcd")),
                    (301, &format!("{action} (pick): x")),
                    (302, &format!("{action} (finish): returning to refs/heads/main")),
                ],
                |_| false,
            );
            assert_eq!(segments(&log), [("main", 100, Some(300)), ("main", 302, None)], "{action}");
        }

        let log =
            parse(&[(100, "checkout: moving from feat to main"), (200, "commit: fix (start): checkout docs")], |_| {
                false
            });
        assert_eq!(segments(&log), [("main", 100, None)]);
    }

    #[test]
    fn rejects_corruption_even_after_valid_entries() {
        for tail in [
            "no tab",
            "100\tmissing timezone",
            "old new nonsense +0000\tbad seconds",
            "9223372036854775807 +0000\tinvalid date",
            "199 +0000\tclock skew",
        ] {
            let text = format!("old new 200 +0000\tcheckout: moving from main to feat\n{tail}");
            assert!(Reflog::parse(&text, |_| false).is_empty());
        }
    }

    #[test]
    fn loads_only_each_worktrees_head_log() {
        struct Temp(std::path::PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let base = std::env::temp_dir().join(format!("antty-reflog-test-worktrees-{}", std::process::id()));
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let _temp = Temp(base.clone());
        let git = |s, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_COMMITTER_DATE", format!("@{s} +0000"))
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.hooksPath=/dev/null"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(100, &["init", "-b", "main"]);
        git(100, &["commit", "--allow-empty", "-m", "initial"]);
        git(200, &["switch", "-c", "feat"]);
        git(250, &["commit", "--allow-empty", "-m", "feature"]);
        git(300, &["switch", "main"]);
        git(400, &["worktree", "add", "../wt", "-b", "side"]);
        let nested = repo.join("nested");
        fs::create_dir(&nested).unwrap();
        assert_eq!(
            segments(&Reflog::load(&nested)),
            [("main", 100, Some(200)), ("feat", 200, Some(300)), ("main", 300, None)]
        );
        let log = Reflog::load(&nested);
        assert_eq!(log.covering(at(350), at(360)).and_then(|i| log.get(i)).map(|e| &*e.branch), Some("main"));
        let now = chrono::Utc::now();
        assert_eq!(log.covering(now + chrono::Duration::hours(1), now + chrono::Duration::hours(2)), None);
        let side = Reflog::load(&base.join("wt"));
        assert!(side.is_empty() || segments(&side) == [("side", 400, None)]);
    }
}
