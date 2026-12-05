//! Read-only revision discovery for contextual Git actions. History walks never resolve ref names.
use super::*;
use chrono::{DateTime, FixedOffset};

const PAGE: usize = 50;
const LOG_FORMAT: &str = "--format=%m%x00%H%x00%P%x00%ct%x00%cI%x00%s";

#[derive(Debug)]
pub struct ActionRefs {
    pub head: HeadState,
    pub refs: Vec<ActionRef>,
    /// A locally known remote's symbolic HEAD and its full target ref.
    pub remote_defaults: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct ActionRef {
    pub full_ref: String,
    pub display: String,
    pub commit: Oid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionSide {
    Base,
    Tip,
    Ancestry,
}

#[derive(Debug, Clone)]
pub struct ActionCommit {
    pub oid: Oid,
    pub parents: Vec<Oid>,
    pub subject: String,
    pub committed: Option<DateTime<FixedOffset>>,
    pub side: ActionSide,
    pub shallow: bool,
}

#[derive(Debug)]
pub struct ActionRangePage {
    pub tip: Oid,
    pub base: Option<Oid>,
    pub commits: Vec<ActionCommit>,
    /// Endpoints and common bases, in that order, deduplicated; only on the first page.
    pub summaries: Vec<ActionCommit>,
    pub common_bases: Vec<Oid>,
    pub next_skip: Option<usize>,
}

/// Git subjects and ref displays are labels, never terminal markup or additional rows.
pub fn action_label(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{2028}' | '\u{2029}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect()
}

pub(super) fn refs(root: &Path) -> Result<ActionRefs, String> {
    let layout = checkout_layout(root)?.ok_or("Not a Git checkout")?;
    let head = read_head(root, &layout)?;
    let raw = require_git(
        root,
        &[
            "for-each-ref",
            "--sort=refname",
            "--format=%(refname)%00%(symref)%00%(objecttype)%00%(objectname)%00%(*objecttype)%00%(*objectname)",
            "refs/heads/",
            "refs/remotes/",
            "refs/tags/",
        ],
    )?;
    let mut refs = Vec::new();
    let mut remote_defaults = Vec::new();
    for row in raw.split(|&b| b == b'\n').filter(|r| !r.is_empty()) {
        let fields: Vec<_> = row.split(|&b| b == 0).collect();
        let [name, sym, kind, oid, peeled_kind, peeled] = fields.as_slice() else {
            return Err("Malformed Git ref record".into());
        };
        // Non-UTF-8 names can still be displayed and pinned by object ID. Do not equate lossy
        // names with recorded symbolic refs (which must be valid UTF-8).
        let name = match std::str::from_utf8(name) {
            Ok(name) => std::borrow::Cow::Borrowed(name),
            Err(_) => std::borrow::Cow::Owned(format!("{} [non-UTF-8\\ref]", String::from_utf8_lossy(name))),
        };
        if !sym.is_empty() && name.starts_with("refs/remotes/") && fields[0].ends_with(b"/HEAD") {
            if let (Ok(name), Ok(target)) = (std::str::from_utf8(fields[0]), std::str::from_utf8(sym)) {
                remote_defaults.push((name.to_owned(), target.to_owned()));
            }
            continue;
        }
        let commit = match (*kind, *peeled_kind) {
            (b"commit", _) => parse_oid(oid)?,
            (b"tag", b"commit") => parse_oid(peeled)?,
            (b"tag", b"tag") => match resolve_commit(root, parse_oid(oid)?.as_str()) {
                Ok(commit) => commit,
                Err(_) => continue,
            },
            _ => continue,
        };
        let display = ["refs/heads/", "refs/remotes/", "refs/tags/"]
            .iter()
            .find_map(|prefix| name.strip_prefix(prefix))
            .unwrap_or(&name);
        refs.push(ActionRef { display: action_label(display), full_ref: name.into_owned(), commit });
    }
    Ok(ActionRefs { head, refs, remote_defaults })
}

fn parse_oid(raw: &[u8]) -> Result<Oid, String> {
    std::str::from_utf8(raw).ok().and_then(Oid::parse).ok_or_else(|| "Malformed Git object ID".into())
}

fn parse_log(root: &Path, raw: &[u8], shallow: &HashSet<Oid>, symmetric: bool) -> Result<Vec<ActionCommit>, String> {
    let Some(raw) = raw.strip_suffix(&[0]) else {
        return if raw.is_empty() { Ok(Vec::new()) } else { Err("Unterminated Git commit record".into()) };
    };
    let mut fields = raw.split(|&b| b == 0);
    let mut commits = Vec::new();
    while let Some(mark) = fields.next() {
        let (Some(oid), Some(parents), Some(epoch), Some(date), Some(subject)) =
            (fields.next(), fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err("Malformed Git commit record".into());
        };
        let oid = parse_oid(oid)?;
        // Git emits `>` for ordinary log records too; it is a side only in a symmetric walk.
        let side = match (symmetric, mark) {
            (true, b"<") => ActionSide::Base,
            (true, b">") => ActionSide::Tip,
            _ => ActionSide::Ancestry,
        };
        let shallow = shallow.contains(&oid);
        let parents = if shallow {
            // Git's revision walker omits these parents. Read the actual header, but never
            // draw a lane across the shallow cut, even if a parent is present via another tip.
            file_queries::commit_parents(root, &oid)?
        } else {
            parents.split(|&b| b == b' ').filter(|p| !p.is_empty()).map(parse_oid).collect::<Result<_, _>>()?
        };
        let committed = std::str::from_utf8(epoch)
            .ok()
            .and_then(|t| t.parse().ok())
            .and_then(|secs| Ts::from_timestamp(secs, 0))
            .zip(std::str::from_utf8(date).ok().and_then(|t| DateTime::parse_from_rfc3339(t).ok()))
            .map(|(instant, date)| instant.with_timezone(date.offset()));
        commits.push(ActionCommit {
            oid,
            parents,
            subject: action_label(&String::from_utf8_lossy(subject)),
            committed,
            side,
            shallow,
        });
    }
    Ok(commits)
}

pub(super) fn range(root: &Path, tip: Oid, base: Option<Oid>, skip: usize) -> Result<ActionRangePage, String> {
    let layout = checkout_layout(root)?.ok_or("Not a Git checkout")?;
    let shallow = match fs::read(layout.common_dir.join("shallow")) {
        Ok(raw) => raw.split(|&b| b == b'\n').filter(|r| !r.is_empty()).map(parse_oid).collect::<Result<_, _>>()?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
        Err(err) => return Err(format!("Cannot read Git shallow boundaries: {err}")),
    };
    let mut common_bases = Vec::new();
    let mut summaries = Vec::new();
    let log = [
        "log",
        "--topo-order",
        "--no-color",
        "--no-show-signature",
        "--no-notes",
        "--no-decorate",
        "--no-follow",
        "-z",
        LOG_FORMAT,
    ];
    if skip == 0 {
        if let Some(base) = &base {
            let out = read_git(root, &["merge-base", "--all", base.as_str(), tip.as_str()])?;
            if out.status.success() {
                common_bases = out
                    .stdout
                    .split(|&b| b == b'\n')
                    .filter(|r| !r.is_empty())
                    .map(parse_oid)
                    .collect::<Result<_, _>>()?;
            } else if out.status.code() != Some(1) || !out.stdout.is_empty() || !out.stderr.is_empty() {
                return Err(git_error("merge-base", &out));
            }
        }
        let mut unique = HashSet::new();
        let mut args = log.to_vec();
        args.extend(["--no-walk=unsorted", "--end-of-options"]);
        args.extend(
            std::iter::once(&tip).chain(&base).chain(&common_bases).filter(|oid| unique.insert(*oid)).map(Oid::as_str),
        );
        args.push("--");
        summaries = parse_log(root, &require_git(root, &args)?, &shallow, false)?;
        if summaries.len() != unique.len() || summaries.iter().any(|c| !unique.contains(&c.oid)) {
            return Err("Pinned revision is not a readable commit".into());
        }
    }
    let revision = base.as_ref().map(|base| format!("{}...{}", base.as_str(), tip.as_str()));
    let mut args = log.to_vec();
    if base.is_some() {
        args.push("--left-right");
    }
    let skip_arg = format!("--skip={skip}");
    let count = format!("--max-count={}", PAGE + 1);
    args.extend([&skip_arg, &count, "--end-of-options", revision.as_deref().unwrap_or(tip.as_str()), "--"]);
    let mut commits = parse_log(root, &require_git(root, &args)?, &shallow, base.is_some())?;
    let next_skip = (commits.len() > PAGE).then(|| skip + PAGE);
    commits.truncate(PAGE);
    Ok(ActionRangePage { tip, base, commits, summaries, common_bases, next_skip })
}
