# Roadmap

antty borrows vim/Neovim muscle memory: a vim user's reflexes should either do
the expected thing or nothing — never something different. It should also fit
the tools those users already run: their agent harness, their editor, their
terminal theme and their package manager.

For keys: a key that does the *wrong* thing (false friend) is worse than a key
that does nothing (dead key), which is worse than a missing nicety.

## 1. More harnesses

omp, Claude Code and Codex CLI logs are read today. Readers for aider,
avante.nvim and codecompanion.nvim remain.

- [x] Read Claude Code session logs (`$CLAUDE_CONFIG_DIR/projects`, else
  `~/.claude/projects`) alongside omp's: sessions, subagents, titles, prompts,
  file reads/writes/edits, web fetch/search, bash windows.
- [x] `--sessions-dir` becomes `--omp-dir`; add `--claude-dir`.
- [x] Read Codex CLI rollouts (`$CODEX_HOME/sessions`, else `~/.codex/sessions`)
  alongside omp and Claude Code; add `--codex-dir`.
- [ ] aider, avante.nvim, codecompanion.nvim readers.

## 2. Packaging

- [ ] Publish to crates.io, after filling in `Cargo.toml`: `description`
  (required), `repository`, `readme`, `keywords`, `categories` and
  `rust-version = "1.88"`.
- [ ] Release binaries.
- [ ] Shell completions (`clap_complete`) and a man page.
- [ ] AUR package and Nix flake.

## 3. Git branches and file moves (major)

FILES combines current disk listings with every project path an event touched.
Worktrees are already discovered and shown as merged paths or separate checkout
groups, but a checkout's branch and tree shape can change during a session.
Current gaps:

- **Moves aren't linked.** Old and new paths hold separate histories.
- **No branch/state awareness.** Snapshots are isolated per checkout, but keyed
  by path and time within it. Switching branches can mix content baselines and
  make another branch's paths look deleted.
- **Merged paths lose structural differences.** Presence in several worktrees
  does not mean equal content or type: a file in one can be a directory in another.
- **No historical shape.** The tree includes today's disk shape rather than
  the shape an agent actually worked with.

Direction chosen: **context-safe snapshots → context-scoped tree → drift
comparison → historical tree**. These share one recorded checkout-state model,
not separate Git integrations. New views are opt-in and leave the default
presentation unchanged; snapshot and attribution correctness apply in every view.
3.1–3.4 are implemented.

### 3.1 Record context and protect snapshot boundaries

- [x] Record checkout-state intervals: checkout identity, observed branch/ref,
  HEAD commit, observation times and evidence/coverage. Events reference their
  context; a session can span several contexts. Branch names are labels, not
  identities: refs move, branches are renamed and detached HEAD exists.
- [x] Scope mutable snapshots by checkout, context interval, path and time;
  share immutable Git content by object ID. After a transition, re-establish
  the baseline or explicitly carry a known one, never reuse same-path content
  from an unrelated state.
- [x] Observe worktree-specific Git metadata and shared refs; reconcile HEAD,
  index and working-tree changes off-thread. Represent Git transitions
  separately from editing activity. Do not coalesce across context boundaries
  or blanket-drop nearby writes: concurrent edits and delayed watcher delivery
  require uncertain attribution to remain visible.
- [x] Keep older events in an unknown context unless historical evidence
  supports reconstruction. Never assign today's branch retroactively.
  Reflogs cannot recover unobserved dirty files or guarantee complete history.

### 3.2 Add an opt-in context-scoped tree

- [x] Select checkout/branch context independently of `w`, which keeps its
  merged/separate-worktree meaning. Distinguish tree source (working tree or
  pinned committed tree) from activity scope (where events were observed).
- [x] Apply activity scope consistently to the tree, Gantt, Detail and stats.
  Branch scope means recorded event context, not commit reachability: merging
  a branch must not relabel where its activity happened.
- [x] Keep excluded and unknown-context activity reachable, with a visible
  scope/reset control. A path absent from the selected context is not evidence
  of deletion.

Concept mockup (illustrative data; not implemented, controls not finalized):

![Context-scoped tree with branch activity and excluded contexts](img/git-context-tree.png)

[SVG source](img/git-context-tree.svg)

### 3.3 Explain drift with a pinned comparison and move links

- [x] Add a comparison overlay with two explicit endpoints: refs resolved to
  pinned commit IDs, or an explicitly captured working-tree snapshot. Inspect
  other branches without checking them out.
- [x] Show only-A/only-B paths, content changes, type changes and likely renames,
  with links to recorded participant activity. Preserve typed path variants
  instead of flattening file/directory differences into one node.
- [x] Link moves with provenance (`EventDetail::Moved`, watcher rename pairs,
  Git similarity detection). Keep original paths and offer follow-move history;
  do not force divergent renames, copies or splits into one global current path.
  Git rename detection is a heuristic, not permanent file identity.
- [x] Compare inspects two endpoints, not merge conflicts. [Git actions](usage.md#git-actions)
  can use their unique common base as FROM.

Concept mockup (illustrative data; not implemented, controls not finalized):

![Pinned branch comparison showing rename candidates and file-to-directory drift](img/git-drift-comparison.png)

[SVG source](img/git-drift-comparison.svg)

### 3.4 Project a coverage-aware tree at cursor time

- [x] Add an explicit historical mode using the checkout's recorded HEAD at T,
  not the latest commit dated before T. Reconstruct its committed tree plus
  observed uncommitted changes, and limit file activity to T.
- [x] Show coverage separately: committed tree exact when available;
  uncommitted overlay partial or unknown where observations are missing.
  Never silently substitute today's disk for missing historical content.
- [x] Keep historical content read-only; opening its live counterpart for
  editing is a separate action. Preserve selection through known move links
  and show checkout transitions on a context lane.
- [x] Leave ordinary `h/l` navigation stable: tree shape follows the cursor
  only inside historical mode, not whenever the normal timeline moves.

Concept mockup (illustrative data; not implemented, controls not finalized):

![Historical tree at the cursor with incomplete uncommitted coverage labelled](img/git-historical-tree.png)

[SVG source](img/git-historical-tree.svg)

Use Git tree queries without mutating the checkout; cache listings by tree
object ID and load blobs/rename comparisons on demand. No Git subprocesses in
rendering. Branch management is out of scope.

### 3.5 Follow-ups pending feedback

- [ ] `$`/`t` in history go to now (documented in help); change `$` to the last recorded instant only if users repeatedly lose the interval they were investigating.
- [ ] Narrow terminals: Compare pair headings, linked-activity paths, strip counts while a tree resolves, and the missing `:tree work` hint on an empty scope. Fix specific cases that block identifying a choice or resetting, without adding permanent rows.
- [x] A second `D` run could show the previous delta output above the new patch; the terminal is now cleared before a piped pager starts.
- [ ] Monochrome selection glyph, pinned evidence in full-screen Diff, Normal-mode hints under overlays: revisit when users report losing selection or provenance.

### 3.6 Selection context panel

The shipped panel is an opt-in hybrid (`:context`, 110+ columns). It follows the
selection without taking focus: paths for comparisons, timing and evidence for
events, and opening provenance for read-only content. In Normal and Detail it
shares one sidebar with Stats, stacking above it given enough height; otherwise
the last enabled panel is visible. Full-screen readers can show Context without Stats.

**Tree-only — considered, not implemented.** Good at locating a path across
endpoints, not at explaining *when* an event happened.

![Tree-only Context beside the auth comparison, showing paths under main and feat/auth](img/context-panel-tree-only.png)

[SVG source](img/context-panel-tree-only.svg)

**Checkout timeline only — considered, not implemented.** Good at explaining
timing and uncertainty, not at locating a moved file.

![Timeline-only Context beside Detail, showing the callback between the last main and first feat/auth observations, then the later file read](img/context-panel-timeline-only.png)

[SVG source](img/context-panel-timeline-only.svg)

### 3.7 Compare file — follow-ups pending use

`d` on a FILES leaf ships with three switchable answers (recorded changes, disk vs HEAD,
commits). These findings from the last critique wait for real use before anything changes:

- [ ] Narrow endpoint text (80×24): the second endpoint gets no rows, so `h/l` moves the marker
  but only A's text shows.
- [ ] Menu `Enter` re-opens an answer fresh while its number resumes it; decide one meaning, and
  give the Disk result an explicit re-read.
- [ ] Answer line wording: `changed` where the result says `content unknown`; a deep answer's
  `› root …` hides `reading…`/`failed`.
- [ ] 80 columns: keep a state per answer when labels shorten; rank `Tab` above scroll/wrap hints;
  keep endpoint SHAs and sides.
- [ ] Hierarchy: one verdict and one provenance line lead each reader; answer states on the menu
  rows instead of a second list; limits and log identity readable, not dim.
- [ ] A switched-away Recorded answer doesn't signal new records; reads are counted but can't be
  opened.
- [ ] A commit-page error hides already-loaded rows; a failed parent lookup is only a brief status
  message.

### 3.8 Estimate branches from the reflog

Activity from before antty recorded a checkout has no branch (`?`, unassigned lane). Git's
HEAD reflog (per worktree) records every switch and commit with a timestamp, so it can
estimate the branch at an older instant.

- [ ] Rebuild per-checkout HEAD intervals from `checkout: moving from X to Y` and commit
  entries; read-only, never across worktrees.
- [ ] Show the result as an estimate, distinct from observed evidence: `≈ main` in cells,
  Detail, Context and lanes, with a key or legend saying it comes from the reflog.
- [ ] Observed intervals always win; estimates fill only the time outside recorded coverage
  and never provide snapshot baselines or `:history` trees.
- [ ] Say where it cannot reach: reflog entries expire (90 days by default), fresh clones
  and other machines have none, uncommitted work and stashes leave no trace, and renamed or
  deleted branches keep their old names.

## 4. More mouse support (consideration)

- [ ] Consider horizontal timeline scrolling with a carefully chosen modifier,
  plus context-sensitive right-click/back-button actions for Enter, q, and
  Space toggles. Decide the exact gesture mappings only after checking for
  terminal conflicts; no new mouse bindings are committed yet.

## 5. How files were touched

Every event is tied to a harness read/write/edit or to a watcher change
inside a shell window. Most of the "how" lives in what the agent ran.

- [x] Command provenance: watcher writes attributed to a tool call show that
  call's command/code in Detail and full-screen Diff; the text is persisted
  (capped at 4 KiB) in the state log so it survives transcript loss.
- [x] Attribution windows for every file-mutating tool, not only bash/eval:
  omp `xd://` device writes (`ast_edit`/`resolve`/`lsp`) and MCP tools in all
  three harnesses. Watcher writes in those windows are labelled with the tool
  instead of falling back to "you".
- [x] `MCP` section: MCP tool calls grouped server → tool, with arguments in
  Detail.
- [x] Inferred remote targets in MOUNTS from ssh/scp/rsync/docker exec/kubectl
  exec shell commands, labelled "inferred".
- [x] omp `eval` cells as session rows (`eval/HH:MM:SS <title>.<py|js|txt>`),
  with their code in Detail, full-screen Diff and delta.
- [x] Shell writes: `>`/`>>`/`tee` targets of omp `bash`, Claude Code `Bash` and
  Codex shell commands, labelled "shell write". `cat`/`tee` heredoc bodies are
  kept as the written content, so rewrites of one path diff against each other;
  other redirects record only the target. `$VAR` targets resolve from plain
  assignments in the script and, for omp, the shell trace. Parsed from the
  command, not observed on disk.
- [x] Inline scripts as session rows (`shell/HH:MM:SS <label>.<ext>`): heredoc
  bodies fed to `python3 -`, `node`, `ruby`, `perl`, `deno run -`, `bash -s` and
  similar, named from the call's description, with the extension from the
  interpreter. `-c`/`-e` one-liners stay out: mostly pipe filters.
- [ ] Inferred web fetches: URLs from `curl`/`wget`/`gh api`/HTTP clients in
  shell commands, shown in WEB as inferred.
- [ ] Exploration marks: grep/glob/find/ls (and Codex `parsed_cmd`
  search/list_files) as a "scanned" mark on directory rows, not a section.
- [x] Script-run linking in Detail: explicit local attempts, last recorded
  revisions and changes attributed to the call.
- [ ] Watch temp roots too, so shell writes outside the project (`/tmp`,
  `$TMPDIR`) show under the session row.

Limits: remote side effects are never observed (only the command sent);
interactive stdin streams (Codex `write_stdin`, pty shells) and indirection
(`bash -c` beyond one level, Makefiles, subprocess calls) are parsed from
intent, not effect.

## 6. Big projects (consideration)

PARTICIPANTS folds older sessions into one row (see
[Condensing PARTICIPANTS](participants-defrag.md)). Possible next steps, kept in
that doc with mockups:

- [ ] Sessions tab in the side panel: browse sessions next to Stats, with the
  fold row as the fallback below 110 columns.
- [ ] One lens for the session picker, action filter and stats range, applied
  to the tree, Gantt and stats together.
- [ ] Show folded sessions that touched the selected file as rows.

## 7. formid: a background recorder (working name)

Branch attribution covers only time when antty is open with its watcher. A background
service would record checkout state for every project with agent sessions, so history is
already there when antty opens. It discovers projects the way formi does, hence the name.

- [ ] A headless binary that writes the same `<state-dir>/contexts/` journals antty reads;
  no UI, opt-in, started at login (launchd on macOS, a systemd user unit on Linux).
- [ ] Watch only projects with live sessions, with an idle grace period: stopping saves
  ongoing writes, but restarting a content recorder costs a fresh checkout baseline.
- [ ] One writer per checkout journal: antty defers to a running formid instead of
  recording the same checkout twice.
- [ ] Install/uninstall and status commands; formi and antty show when formid is not
  running, so missing coverage has a visible reason.

### Storage budget (antty and formid)

In one footprint sample, session indexes and the formi display cache together were
about one fifth the size of the source session logs. Including checkout history and
its replay cache brought total tracking state to about 1.5× the log size. This is
not a per-session multiplier: the watcher records changes the logs never saw.

Nearly half the journal bytes were baseline batches at startup or after a checkout
transition. Size a recorder by **ongoing bytes per watched checkout-hour plus bytes
per baseline**, not by multiplying a short run's average by daemon uptime. Compare
idle, editing and build workloads; measure bytes written, space retained and replay
time separately. Rewriting a cache costs I/O even when its size stays flat.

Options for the shared recorder and reader, not just the daemon:

- [ ] Offer recording levels. `--no-watch` already lets antty show sessions without
  recording new checkout history. Default formid to metadata (HEAD, paths and times);
  opt a project into file contents only when it needs historical uncommitted diffs.
- [ ] Store identical text once per checkout; let samples and before/after records
  reference it. Nearly 9 in 10 captured text bytes were repeats. Keep each observation
  and its time even when its contents match an earlier one.
- [ ] Test compression on journal segments. Sampled journal prefixes compressed to
  about one third of their size. Compressing closed segments saves space; avoiding
  duplicate writes in the first place also reduces write traffic.
- [ ] Checkpoint unchanged coverage periodically instead of recording every confirmation.
  After a crash, claim coverage only through the last durable checkpoint.
- [ ] Budget disposable replay caches separately: they added about 70% of the journal
  size but no new evidence. Evict caches before history; if a retention limit expires
  actual evidence, show the resulting coverage gap.

## 8. Repeated scripts across sessions (parked)

Goal: show when agents in different sessions recreate the same helper, as
evidence for turning it into a maintained tool. Script runs already link to
their last recorded revision (§5); this would group them across sessions.

A probe of 381 local omp sessions (2026-12-05; approximate, regex-based, not
antty's parser) found exact matching robust but nearly empty:

- Same checkout path: 18 scripts ran in 2+ sessions, all existing project
  scripts reused unchanged (at most one session wrote each). That says "already
  a tool", not "should become one".
- Temp scripts: 97 runs, none repeated by name or content in another session.
- Identical code: no script revisions or inline scripts; eval matches were
  one-liners such as `d = await commit.draft()`.
- Similar code (token-shingle overlap, 12+ lines, ≥ 50%): 5 cross-session pairs
  in about 1,300 bodies, one of them real: a tmux screen-probe helper written
  inline in three sessions (84%, 53%, 52%).

Reinvention rarely produces identical bytes, so exact grouping finds little and
only a similarity candidate surfaced the real case. Revisit with more data:

- [ ] Re-run the probe on more sessions and harnesses before building UI.
- [ ] If similarity is pursued, present it like Git's `rename? N%`: a labelled
  candidate with its percentage and a diff, never merging groups transitively.
  Count distinct sessions, not retries within one session.

## Done

- PARTICIPANTS fold: up to 12 recent sessions (live ones always) stay as
  rows; older ones fold into one `⋯ N older` row with a `▄▆█` activity strip.
  `p` toggles.
- Timeline gaps: runs of 6 or more columns idle across visible activity
  collapse into a three-column ` ~ ` break by default, with a duration label
  when it fits. `c` toggles collapsing; `--no-collapse-gaps` starts linear.
  Cursor movement, jumps, zoom, panning and time labels use the piecewise axis.
- Modifier guard: plain-letter bindings ignore Ctrl chords; `Ctrl-f`/`Ctrl-b`/
  `Ctrl-e`/`Ctrl-y` scroll; unbound Ctrl chords are no-ops.
- Consistent overlays: picker closes on `q`; `g`/`G` and `Ctrl-d`/`Ctrl-u` in
  the picker, `g`/`G` in Detail.
- Vim grammar: counts, `zo`/`zc`/`zO`/`zC`/`za`/`zM`/`zR`, `0`/`$`, `{`/`}`,
  `zz`/`zt`/`zb`, `gg`.
- Search: `/` over every tree row, revealing collapsed matches; `n`/`N` cycle.
- Feedback: pending prefix in the status bar, `Ctrl-C` hint, `:` line
  `Ctrl-U`/`Ctrl-W`/history.
- Mapping clashes (`-`, `H`/`L`) documented in `docs/usage.md`.
- 15-minute zoom tick digits.
- Linux runtime: watcher errors surfaced, only non-ignored dirs watched,
  `$XDG_STATE_HOME` honored, no idle redraws.
- Open in editor: `e` opens file, Detail and Diff event rows at the first
  changed line when known; uses the parent Neovim via `$NVIM` or suspends for
  `$EDITOR` and restores the TUI afterwards.
- Colours and themes: help, picker and status use the terminal's default
  background; highlights remain readable on light themes; the participant
  palette avoids white; `NO_COLOR` is honored.
- External diffs: `D` in Detail/Diff pipes the selected event's diff to
  `delta --paging always`; delta uses its configured pager.
- Keys: `ZZ`/`ZQ` quit; `Ctrl-z` suspends and `fg` restores the TUI; `?` opens help from any view and returns there.
- Formatting, lints and CI: `rustfmt.toml` sets the style; code is formatted,
  clippy warnings are fixed, and Linux/macOS CI runs fmt, clippy, build and tests.
- Key handling lives in `src/keys.rs`, with per-mode dispatch and the Normal-mode
  vim grammar (counts, prefixes and modifier guard) together.
