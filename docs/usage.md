# Usage

```
antty [OPTIONS]
```

## Flags

| Flag | Doc |
| --- | --- |
| `--project <PROJECT>` | Project root to show sessions for. Defaults to the current directory. |
| `--no-worktrees` | Show only `--project` itself, not the other Git worktrees of its repository. |
| `--separate-worktrees` | Start with a FILES group per Git worktree instead of the merged tree; toggle with `w`. |
| `--omp-dir <OMP_DIR>` | Root directory of omp's session jsonl files (default: `~/.omp/agent/sessions`). |
| `--claude-dir <CLAUDE_DIR>` | Claude Code projects directory holding its session jsonl files (default: `$CLAUDE_CONFIG_DIR/projects`, else `~/.claude/projects`). |
| `--codex-dir <CODEX_DIR>` | Codex sessions directory holding rollout jsonl files (default: `$CODEX_HOME/sessions`, else `~/.codex/sessions`). |
| `--state-dir <STATE_DIR>` | Directory used to persist recorded checkout evidence and watcher-observed changes (`contexts/`) and the binary session index (default: `$XDG_STATE_HOME/antty`, else `~/.local/state/antty`). |
| `--no-watch` | Disable the live filesystem watcher and checkout recording; FILES is listed once at startup. Previously recorded history is still shown, but no new interval is recorded. |
| `--no-mouse` | Disable mouse capture so the terminal handles wheel input and text selection. |
| `--no-collapse-gaps` | Keep the timeline linear instead of collapsing idle stretches into `~` breaks. |
| `--idle-gap <IDLE_GAP>` | Idle gap (seconds) used to merge raw activity intervals into spans. Default: 30. |

By default, a Git checkout includes its main and linked worktrees: sessions, file changes, and
history from each appear together. FILES merges them by repository-relative path, with `⎇`
and checkout labels on paths present in only some worktrees (not for content differences).
Press `w` to switch between the merged tree and separate checkout groups; use
`--separate-worktrees` to start in separate mode. Worktrees are discovered at startup; restart
antty after adding one. `--no-worktrees` restores the single-checkout view. Non-Git directories
retain the single-root view.

The first frame appears while sessions are indexed in the background; the status bar shows
`indexing N/M`, and keys remain available. The binary index under `<state-dir>/index/`
lets subsequent launches resume at complete-line log offsets. Changed settings, removed or
overlapping new worktrees, and deleted, truncated or rewritten log tails trigger a cold load.
While watching, antty records each checkout's observed Git state (branch/ref, HEAD, staged
entries) as intervals and captures file contents at startup and after each change or switch.
A diff uses an earlier version only from the same checkout and interval. Activity
recorded before observation began, across a branch switch, or with an incomplete timestamp
has an unknown or uncertain context, and Detail shows `Baseline unavailable in this context`
instead of comparing it with an unrelated branch's content.

## Screen layout

Left pane, top to bottom:

- `BRANCHES` — recorded work by observed local branch, plus one `? Unassigned` lane.
  `main`/`master` comes first, then other branches alphabetically, Unassigned last.
  `b` toggles the band; Enter on `+N more` opens lanes beyond the first six named lanes.
  The merged view groups by branch name; `w` qualifies names by checkout. Enter on a lane
  lists its recorded events. These are observations, not commits or merges.
- `PARTICIPANTS` — you, plus each session (and its subagents), most recently active first.
  Up to 12 sessions show as rows (fewer on short terminals to leave room for 10 FILES rows).
  Sessions active in the last 2 hours always show. Older ones fold into one `⋯ N older` row
  whose timeline bars count active folded sessions (`▄` 1, `▆` 2, `█` 3+).
  Press `p`, or Enter on the fold row, to show every session.
- `FILES` — the project's file tree, merged across worktrees by default, or grouped by checkout with `w`
- `MOUNTS` — external/remote paths touched outside the project, plus inferred ssh/scp/rsync/docker/kubectl targets
- `WEB` — search queries and fetched URLs
- `MCP` — tool calls grouped by server, then tool

Right pane: the Gantt timeline, aligned with the left-pane rows.
Branch and file rows: `█` write, `r` read, `░` switching, `▒` gap, `?` unassigned,
`≋` mixed, `⎇` work starts in another worktree. Participant rows use `█` for any activity
(only the chosen actions while `F` filters them; the status bar then keeps `filter:… (F)`).
In merged FILES, `work ⎇ repo,side` describes the checkouts with visible activity; the
separate `⎇ side` suffix describes presence on disk. The timeline's bottom border spells out
the selected file or lane at the cursor: branch (with switch bounds), time, action and author.
With lanes off, file bars use participant colours and still show `r` for reads.
`i` adds a stats panel on the far right (hidden below 110 columns).
Runs of six or more columns idle across all visible sessions collapse into three display columns (` ~ `) by default, with the marker centered between two blank columns. The header shows `~<duration>` when it fits; closely spaced breaks retain a bare `~` rather than a truncated duration. Press `c` to toggle collapsing without moving the time cursor.

Bottom: a status bar with key hints and current zoom/session/watch/gap-collapse state, plus the worktree view when multiple roots are shown.

The selected row is bold in the tree, Detail event list, and session picker.
Selecting a file or directory also bolds the visible participants that touched it
and their session rows, even when collapsed, with a soft background tint across the
tree row and Gantt lane. Selection and the time-cursor column take precedence over
the tint. Directories include descendant events; sessions excluded by the session
filter do not contribute. Selecting a participant does not highlight file rows.
With `NO_COLOR`, touched rows stay bold without the tint.

## Overlays

- **Detail** (`Enter`) — event/span list for the selected row
- **Diff** — full-screen scrollable diff or detail of the selected event (`Enter` again from Detail)
- **Picker** (`s`) — session list, sorted by start time
- **Actions** (`F`) — choose which action types to show
- **Stats** (`I`) — tool-call bars and totals for the selected row next to all visible activity
- **Help** (`?` from any view) — the key table below; closing it returns to the view it was opened from

Stats cover all time by default. Press `v` in the Stats popup to count only the time shown in
the Gantt timeline; the side panel uses the same setting. The panel and time-range setting
reset on launch.

The `disk` row in both binaries reports the apparent size of session logs and files under
their adjacent `<stem>/` artifact directories, in decimal units. Nested subagent logs count
once per session; per-project directories such as `memory/` are excluded. Range mode counts
the whole footprint of each overlapping session. In antty, file and other event rows and
`you` show `–` for the selection.

In Actions, `Space` toggles the highlighted checkbox, `a` checks every action, and `n` unchecks
every action. `Enter` applies; `q` or `Esc` cancels. The separate **scripts only** checkbox narrows
file-path actions to the listed extensions without hiding evals, web searches, fetches, or MCP
calls that you checked. To see only evals, press `F`, `n`, `Space` on the eval row, then `Enter`.

An active filter hides file and directory rows without matching events. The Gantt timeline,
Detail, `n`/`N` activity jumps, idle gaps, and `f` fit use only matching events. The status bar
lists the selection. To clear it, check all actions with `a`, turn off **scripts only** if checked,
and apply. The filter is not saved between launches.

Detail and full-screen Diff show the command/code behind watcher events attributed to
a tool-call window, and JSON arguments for MCP calls. The watcher state log retains
up to 4 KiB of command text (plus a truncation marker); live transcripts take precedence.

For project files, Detail and full-screen Diff also show the checkout, the observed ref and
full HEAD (or `Context: Unknown` / `Context uncertain`), the capture time for watcher
changes, and whether the author was established. A watcher change whose author is uncertain
(Git transition, possible duplicate) or unavailable is listed as `author uncertain` /
`author unavailable` in Detail, Diff and move history, never under a participant's name.
Full checkout paths and context and observation IDs follow the change. `D` and `e`'s line
jump refuse a change whose earlier version is unknown rather than showing the whole file as
added.

Inferred MOUNTS events are labelled `inferred` and show the shell command that named
the target. A host-only target has a `$` leaf. Remote effects are not observed:
these entries record intent, even if the command failed. Copy sources are reads and
destinations writes; ssh/docker/kubectl exec targets are read marks with unknown effects.
Quoted text and heredoc bodies are not treated as commands. Shell `-c` wrappers are
parsed only to a bounded depth; interactive stdin and subprocess/script indirection
are not traced.

## Keys

### Rows

| Key | Action |
| --- | --- |
| `[count]` | repeat: 5j 10l 2H 3n 2} 3Ctrl-e … |
| `j/k, ↓/↑` | row down/up |
| `gg/G` | first/last row; [count]: row N |
| `{/}` | prev/next section header |
| `Ctrl-d/Ctrl-u` | half page down/up; [count]: N rows |
| `Ctrl-f/Ctrl-b` | page down/up |
| `Ctrl-e/Ctrl-y` | scroll rows down/up by one |
| Wheel | scroll the viewport under the pointer by three rows per wheel event; keep selection |
| `zz/zt/zb` | selected row to middle/top/bottom |

Mouse capture is on by default. The tree and Gantt share a vertical viewport, so
scrolling either moves both. The selected row can go offscreen; a row-navigation
key brings its destination into view. The wheel also scrolls the Detail text,
full-screen diff, and Help when the pointer is over them.
In Picker, Actions, and the Stats popup, each wheel event acts like one
Up/Down keypress instead, moving the cursor or the underlying row selection.

For terminal text selection, use your terminal's bypass modifier (typically
Shift or Option while dragging), or start `antty --no-mouse`. With capture off,
wheel behavior depends on your terminal or multiplexer; arrows sent by the
terminal still move the selection.

### Timeline

| Key | Action |
| --- | --- |
| `h/l, ←/→` | time cursor ±1 column |
| `0/$` | time cursor to view start / now |
| `H/L` | pan by half the pane width |
| `+/-` | zoom in/out |
| `t` | cursor to now, pinned near the right edge |
| `f` | fit all activity, latest near the right edge |
| `c` | collapse idle stretches into ` ~ ` breaks on/off |
| `branch & file rows` | █ write · r read · ░ switching · ▒ gap · ? unassigned · ≋ mixed · ⎇ work starts in another worktree |
| `participant rows` | █ active, whatever the action; with F, only the chosen actions |
| `bottom line` | selected file or lane at the cursor: branch, switch bounds, time, action, author |

### Search

| Key | Action |
| --- | --- |
| `/` | search row names (smartcase); Enter jumps to the next match |
| `n/N` | next/prev search match; no search: next/prev activity on the row |

### Tree

| Key | Action |
| --- | --- |
| `Space/za` | toggle dir/session or branch overflow; on a file: collapse its dir |
| `zo/zc` | open/close dir/session or branch overflow; zc on a file or closed dir: its parent |
| `zO/zC` | open/close recursively |
| `zM/zR` | collapse/expand all dirs |
| `a` | auto-expand the focused session's files on/off |
| `T` | touched-only |
| `p` | fold older sessions into one row on/off; Enter on the fold row shows all |
| `b` | branch lanes on/off; Enter on `+N more` opens the rest |
| `w` | worktrees: merged/separate FILES view |

### Detail & diffs

| Key | Action |
| --- | --- |
| `Enter` | open Detail for the selected row |
| `Enter (Detail)` | full-screen diff of selected event |
| `Ctrl-d/Ctrl-u (Detail)` | scroll the event text half a pane |
| `e` | open file in `$EDITOR`, or the parent Neovim when `$NVIM` is set (file rows, Detail, Diff); read-only in history and linked activity, where `:edit-live` opens the live file |
| `D` | diff of selected event in delta (Detail, Diff); needs delta on PATH; offered only when the event has a known old side in its recorded context |

For checkout paths, both `e` and `:edit-live` refuse symlinks, including symlinked parent directories.

### Pickers & filters

| Key | Action |
| --- | --- |
| `s` | session picker |
| `F` | action filter: show only chosen actions; script-files toggle |

### Watch the Git features

This tour follows `auth.rs` through a checkout switch and a move using the Git-branches feature build, not the older tagged Quick start release.

![Animated antty walkthrough: search for auth.rs, inspect checkout evidence, compare branches and revisit recorded history](demo/git-branches.gif)

[Open the animation at full size](demo/git-branches.gif) · [VHS source](demo/git-branches.tape)

1. **Evidence.** Type `/auth.rs` **inside antty**: the first Enter finds the row; the second opens Detail. The tour shows an unknown checkout context, a confirmed `main` write, and a switch with no reliable baseline.
2. **Activity and tree.** Scope to `feat/auth` and pin `main`'s tree. `index.rs` is marked `activity only`: it had activity on the feature branch but is absent from `main`'s tree.
3. **Comparison and moves.** `rename? 100%` is Git's similarity guess, not proof of identity. The comparison links A/B activity, and move links show the recorded tool move separately from the Git candidate.
4. **History.** At 10:14 UTC, the committed tree is exact, the overlay is partial, and `e` shows the recorded `main-edited` content read-only. During the switch the tree is unavailable; `:history off` returns to the live timeline.

### Branches & tree source

| Key | Action |
| --- | --- |
| `:scope` | choose recorded activity: checkout, branch, interval, outside, unknown |
| `:scope all \| unknown \| outside` | all activity / unknown or uncertain context / the rest |
| `:scope ref <branch>` | activity recorded on that branch of the target checkout |
| `:checkout` | choose the target checkout for :scope ref and :tree |
| `:tree ref <revision>` | FILES shape from a committed tree; activity stays as scoped |
| `:tree work` | FILES shape from the working tree again |
| `e (pinned tree)` | read-only committed content; never opens an editor |
| `:edit-live` | open the live file of the selected row or viewer (no line jump) |
| `:context` | selection context panel on/off (110+ columns) |
| `Space/Enter (:scope)` | expand a checkout or branch / apply |

In Normal and Detail, `i` (Stats) and `:context` opt in independently. With both on, one
34-column sidebar stacks Context above Stats when at least 30 rows remain after the
status bar and optional two-row strip (31 or 33 terminal rows, respectively). Otherwise,
the last enabled panel fills the sidebar: `i` then `:context` shows Context; the reverse
shows Stats. Making the terminal taller restores both. Below 110 columns neither is
shown, but both requests are retained. In stacked Detail, Context follows the detail
item while Stats measures the selected tree row. Full-screen Diff, Compare (including
pair detail) and Content show only Context if requested, regardless of toggle order;
Moves has no sidebar. `I` opens the independent Stats popup.

Context in Detail and full-screen Diff leads with the recorded branch at the selected
event, when known. An uncertain event shows its recorded bounds without assigning
it to either branch. Detail names both branches when the evidence identifies a unique
switch, emphasizing the destination. History's context lane shows the same names on
its recorded switch interval, not as a file edit.

Activity scope and tree source are independent. `:scope` narrows which recorded activity the
tree, Gantt, Detail, search and stats show; it is the branch where activity was observed, not
commit reachability, so merging a branch never relabels its activity. `:tree ref` changes only
the FILES shape: paths with activity but absent from that tree are labelled `activity only`
(`act only` in a narrow tree pane), not removed. The picker marks the applied scope
(`· applied`, or `· current target` for `:checkout`) and opens on it. While either is narrowed,
two lines above the status bar show the target checkout,
scope and tree, how to reset (`:scope all`, `:tree work`), and how much activity is hidden:
known activity outside the scope (the selection itself under `:scope outside`), and activity
with an unknown or uncertain context. With several checkouts the tree names the checkout it
pins; in the separate view (`w`) the other checkout groups stay live and `e` opens their files
in the editor. The scoped Gantt is re-fitted when none of its activity is on screen.
Session-log sizes are omitted from stats while scoped. `w` still only switches merged/separate
worktrees.

### Compare & moves

| Key | Action |
| --- | --- |
| `:compare <A> <B>` | pinned drift in the target checkout; each side ref:<revision> or work (bounded capture) |
| `Enter (Compare)` | inspect both typed variants and the immutable patch; h/l side, Tab text/patch, D delta |
| `a (Compare)` | recorded activity on the selected paths: A, B or other (unmatched context) |
| `a → Detail` | linked activity is read-only: `e` refuses; `:edit-live` opens the live file |
| `:followmoves` | move links of the selected file: tool moves, paired renames, Git candidates |
| `Enter/Backspace (moves)` | follow the chosen link / undo the last edge; Tab history |

`:compare` resolves both refs once, before any disk read, and pins their commit IDs; `work`
is a bounded observed capture of the target checkout (tracked and non-ignored untracked
paths, symlinks never followed, at most 1 MiB per file and 64 MiB in total). The capture is
refused if HEAD, the index or the file manifest changed while it was read. Moving a ref or
editing the disk afterwards never changes an open comparison; run `:compare` again to refresh.
Rows keep both typed variants (`file → dir`, mode, content, only A/B); `rename?` is Git's
similarity guess between commits, or a unique exact-byte match for a capture, never identity.
This compares two endpoints; it does not detect merge conflicts. Recorded activity counts as A
or B only when it happened under a recorded context whose HEAD was that commit (or inside the
capture's own interval); everything else on those paths is `other`. Linked activity (`a`) is
titled with its relation and lists the pinned endpoints `[A]`/`[B]` it was matched against.
Move links are followed one chosen edge at a time; the breadcrumb names each edge's evidence
(`recorded move`, `paired rename` or a Git similarity candidate), histories are never merged,
and links outside the active scope are labelled rather than followed.

### History

| Key | Action |
| --- | --- |
| `:history` | the target checkout's recorded state at the cursor time; h/l move the instant |
| `:history at <RFC3339>` | the recorded state at an exact instant, e.g. 2026-01-01T10:14:00Z |
| `:history off` | back to the live view, previous tree source and idle breaks |
| `0/$`, `t` (history) | move the instant like the cursor; `$` and `t` go to now |
| `e (history)` | read-only recorded content at the instant (tree, Detail, Diff) |
| `Enter (context lane)` | recorded intervals, transitions and gaps of the checkout |

`:history` shows one checkout as recorded at the cursor time: the committed tree of the HEAD
that was observed then (never the latest commit dated before it, never today's disk), plus the
uncommitted changes recorded in that same interval up to the instant. The strip says
`Committed tree exact` or `unavailable` and `Uncommitted overlay partial` or `unknown`: watching
never proves the dirty state complete. The strip shows the instant's full local date, time, and
UTC offset. Without the committed tree (inside a checkout switch, an
unrecorded stretch, or a missing object) FILES says `evidenced paths only`. A watched change
counts from its notification, but its bytes only from the time they were read. Activity after
the instant is hidden, and other checkouts' files are not listed; `h`/`l` (and other cursor
motions) move the instant on a linear axis (`c` is off until `:history off`), while Detail
navigation never moves it. The checkout-context lane shows recorded coverage (`━`), checkout-state
transitions (`░`), gaps (`▒`), mixed coverage (`≋`), and blanks where nothing was recorded.
It shows bounds, not exact switch times. Enter on it opens on the interval containing the instant. Content is read-only,
even for `e` in Detail and Diff; `:edit-live` opens the historical checkout's live file explicitly.
A selection that disappears follows one unique recorded move in the scrub direction, else its
nearest surviving directory. `:checkout` switches the checkout without leaving history; `:tree`
leaves it.

### Stats

| Key | Action |
| --- | --- |
| `i` | stats panel on/off: tool calls and totals, selection vs all |
| `I` | stats popup; j/k move the selection underneath |
| `v (Stats)` | count only the Gantt's visible time range on/off |

### General

| Key | Action |
| --- | --- |
| `?` | help opens at the section for the current view; closing returns there. In help: j/k, Ctrl-d/Ctrl-u, g/G scroll |
| `:q⏎, ZZ/ZQ` | quit |
| `Ctrl-C` | hint: quit with :q⏎ |
| `Ctrl-z` | suspend to the shell; fg resumes |
| `:/ line` | Ctrl-U clear · Ctrl-W delete word · ↑/↓ history |
| `q/Esc` | close overlay; Esc also cancels a count/prefix and clears the search |

In Normal mode, letter keys act only when typed without Ctrl/Alt; unlisted Ctrl chords do nothing.

With an action filter (`F`) active, PARTICIPANTS keeps `you` and sessions with at least one matching action from the main agent, a subagent, or an advisor. Expanded sessions hide subagents and advisors with no matching actions.

`$EDITOR` is split on whitespace; antty adds `+<line>` when known and suspends the TUI until it exits. When `$NVIM` is non-empty, antty asks that Neovim instance to open the file instead. Unset `$EDITOR` without `$NVIM` shows an error. `NO_COLOR` (non-empty) disables foreground/background colours, retaining selection as reverse video.

`D` pipes the selected event's diff to `delta --paging always` and suspends antty until delta's pager exits. delta chooses its pager from `DELTA_PAGER`, then `PAGER`, then `less`. After the pager exits, press any key to return to antty; this keeps short diffs visible even when the pager quits automatically. delta is optional; if it is not on PATH, `D` shows an error. omp edit diffs are converted from their recorded numbered lines, including when full before/after file contents are unavailable. Events without a unified diff show an error.

## Differences from vim

- `-` zooms out (paired with `+`); it does not open the parent directory as in oil.nvim/vim-vinegar. On a file, `zc` closes and selects its parent dir.
- `H`/`L` pan the timeline by half the pane width; they do not jump to the top/bottom visible row. Use `zt`/`zb` to place the selected row instead.
- `c` toggles gap collapsing; it is not vim's change operator.

## Formi

`formi [--omp-dir <PATH>] [--claude-dir <PATH>] [--codex-dir <PATH>] [--no-mouse] [--list]`
shows all discovered projects. Harness-root flags and defaults match antty;
`--no-mouse` disables mouse capture as in antty; `--list` prints per-project,
per-cwd and total session counts instead of the TUI.

Projects start collapsed, newest activity first. `o` toggles an alphabetical
path tree; expansion keys are shared between both orders. `▓` bars are merged
project/directory activity; session colours identify the harness. Missing
projects are dimmed. `NO_COLOR` works as in antty.

An expanded project shows the five most recent sessions and any others active
in the last two hours. The `⋯ N older` row summarizes the rest; its bars count
active folded sessions (`▄` 1, `▆` 2, `█` 3+).
Recent order shows the twelve most recently active projects and any others
active in the last two hours, with older projects summarized in a
`⋯ N older projects` row. Tree order shows all projects.
Fold counts and their timeline strips use the same two-hour cutoff as the
displayed rows, refreshed when those rows are rebuilt.

| Key | Formi action |
| --- | --- |
| `[count]j/k`, `↓/↑`, `gg/G`, `Ctrl-d/u` | Navigate rows; counts select/repeat as in antty |
| Wheel | Scroll the rows (or Help) under the pointer by three rows per wheel event; keep the selection |
| `[count]h/l`, `←/→`, `H/L` | Move the time cursor / half-pane pan |
| `[count]+/-`, `=`, `t`, `f`, `c` | Zoom, now, fit, toggle collapsed gaps |
| `o` | Toggle recent/path-tree order |
| `p` | Toggle folding older sessions and projects |
| `i` | Toggle the stats panel (110+ columns wide): the selected session, project or directory vs all indexed sessions, with the selection's share of tool calls; fold rows show all |
| `I` | Dashboard: selection vs all (projects, sessions per harness, calls, files, agent time, prompts, disk, share, tool mix), projects ranked by calls with the selected one marked `▶`, and a fixed last-7-days ranking |
| `v`, `j/k`, wheel, `Enter`, `q/Esc/I` in the dashboard | Limit counts and stats (panel too) to the visible timeline range; move the selection underneath; open in antty; close |
| `F` | Action filter: list only sessions that used the checked actions (counts show sessions and events per action); their bars show only those events, and stats sum the listed sessions. `Space` toggles, `a` all, `n` none, `Enter` applies, `q/Esc` cancels; **scripts only** narrows file actions to script extensions. Check every action to clear it. Unindexed sessions are hidden while a filter is on |
| `?` | Open help; scroll with `j/k`, `Ctrl-d/u`, or `g/G`; close with `q`, `?`, or `Esc` |
| `Space/za` | Toggle node; on a session, close and select its project; on a fold row, reveal hidden rows |
| `zo/zc`, `zR/zM` | Open/close node; expand/collapse all |
| `Enter` | Open session cwd, or project's most recently active existing cwd, in antty; directory-only nodes toggle |
| `Enter`, `zo` on a fold row | Reveal hidden rows and select the first one |
| `/pattern⏎` | Find full project paths in either order and session titles; uppercase makes the search case-sensitive. Opens any folds hiding the match. |
| `[count]n/N`, `Esc` | Next/previous match (wraps); clear the active search |
| `:q⏎`, `:q!`, `:qa`, `:qa!`, `:quit`, `ZZ/ZQ` | Quit (colon commands require Enter) |
| `Ctrl-c`, `Ctrl-z` | Quit hint / suspend to shell |
| `Esc`, `Ctrl-c`, `Backspace` in `:` or `/` | Cancel the line / erase a character (cancel if already empty) |
| `Ctrl-U`, `Ctrl-W`, `↑/↓` in `:` or `/` | Clear the line, delete a word, or browse the separate histories |

Returning from antty restores formi's selection and view. A cwd missing at
discovery shows an error instead of launching. The companion antty binary is
resolved beside formi first, then on PATH, and receives the same three harness
roots formi used for discovery. `█` marks indexed activity and `▒` marks
not-yet-indexed session spans; live polling runs once a second and the cache
is stored at `<state-dir>/formi/activity.bin`.

Mouse capture and wheel scrolling work as in antty: the tree and timeline share
one viewport, the selected row can go offscreen, and a row-navigation key brings
its destination back into view.
