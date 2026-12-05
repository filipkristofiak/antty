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
history from each appear together. FILES merges them by repository-relative path, with
`on disk:` listing the checkouts that contain a path when it is present in only some
checkouts (not for content differences).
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
Branch and file cells use the [Git help legend](#branch--file-cells). Participant rows use
`█` for any activity (only the chosen actions while `F` filters them; the status bar then
keeps `filter:… (F)`). See [Lanes & worktrees](#lanes--worktrees) for checkout labels and
the readout on the bottom border.
The Stats rail starts on the far right at 140+ columns; its border shows `i hide` in Normal.
Below 140 columns it stays requested but hidden, so widening the terminal reveals it.
The rail keeps the selected-row vs all KPIs and tool mix, then shows `Events by session` for
all visible timeline events: a header such as `206 events · 10.7/active session`, and one bar
per PARTICIPANTS row in timeline order and colour (`you`, each shown session, `⋯ N older` for
folded sessions, then `no session` when needed). Rows with no events in range get no bar;
sessions that don't fit the rail merge into one `+N more` bar; the `I` popup scrolls instead.
Two session titles that would cut to the same label keep
their ends instead (`Sessi…bars`, `Sessi… avg`). Grouped bars (`⋯ N older`, `+N more`) show the
average per active session in the group, with the group's total in parentheses, so one group
doesn't dwarf the sessions beside it. The last row, `sessions`, shown when more than one session
is active, shows the same for all sessions;
its total excludes `you` and `no session` events, which the header count includes. An empty
visible range reads `No events in view` and points to `v` in the `I` popup for all time.

The `tokens` row includes uncached input, cache reads and writes, and output. `I` breaks these
out and separates recorded cost from estimates. Cost uses prices recorded in the session log
when available, falling back to built-in model rates. `~` marks a total that includes an
estimate or leaves some responses unpriced; `–` means there is no priced usage. Selecting a
file or `you` does not attribute model usage to it. Action filters do not split model responses.

Runs of six or more columns idle across all visible sessions collapse into three display columns (` ~ `) by default, with the marker centered between two blank columns. The header shows `~<duration>` when it fits; closely spaced breaks retain a bare `~` rather than a truncated duration. Press `c` to toggle collapsing without moving the time cursor.

Bottom: a status bar with key hints and current zoom/session/watch/gap-collapse state, plus the worktree view when multiple roots are shown. While a scope, pinned tree, history or action filter restricts the view, the status bar sits on a dark band.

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
- **Git actions** (`;`) — choose [Git and recorded activity actions](#git-actions) for the selected row or event
- **Picker** (`s`) — session list, sorted by start time
- **Actions** (`F`) — choose which action types to show
- **Stats** (`I`) — selected row vs all visible activity, plus the full events-by-session ranking
- **Help** (`?`) — opens [Keys](#keys) at the top in ordinary Normal mode, or goes to the
  relevant Keys, [Git](#git) or [Git actions](#git-actions) section from a contextual view.
  `Tab` or `Shift-Tab` switches between Keys and Git; `1` selects Keys and `2` selects Git.
  Switching tabs starts at the top of that page.
  `q`, `?`, or `Esc` closes Help and returns to the view it was opened from.

Stats start in visible-range mode; the rail and popup titles end in `· range` or `· all time`. Press `v` in the Stats popup to switch both the KPIs and
the session breakdown between the Gantt's visible time and all time; the side panel uses the
same setting. Filters, scope, checkout and historical cutoff apply in both modes. `i` and `v`
reset to the defaults on launch.

The `disk` row in both binaries reports the apparent size of session logs and files under
their adjacent `<stem>/` artifact directories, in decimal units. Nested subagent logs count
once per session; per-project directories such as `memory/` are excluded. Range mode counts
the whole footprint of each overlapping session. In antty, file and other event rows and
`you` show `–` for the selection.

In Actions, `Space` toggles the highlighted checkbox, `a` checks every action and clears **script filenames only**, and `n` unchecks
every action. `Enter` applies; `q` or `Esc` cancels. The separate **script filenames only** checkbox narrows
file-path actions to the listed extensions without hiding evals, web searches, fetches, or MCP
calls that you checked. To see only evals, press `F`, `n`, `Space` on the eval row, then `Enter`.

An active filter hides file and directory rows without matching events. The Gantt timeline,
Detail, `n`/`N` activity jumps, idle gaps, and `f` fit use only matching events. The status bar
lists the selection. To clear it, press `a`,
and apply. The filter is not saved between launches.

Detail and full-screen Diff show the command/code behind watcher events attributed to
a tool-call window, and JSON arguments for MCP calls. The watcher state log retains
up to 4 KiB of command text (plus a truncation marker); live transcripts take precedence.

On a caller's participant row or a script file, Detail lists explicit, local script attempts
with a recorded call result; each `script run` names its outcome, and on a caller's row also the script's filename. Select
one and press `Enter` for full text. It leads with the last recorded revision when the evidence
identifies one, the outcome the tool reported, and any captured changes attributed to that call.
The recorded file text is not verified as the bytes the interpreter loaded, and missing effects
do not mean nothing changed. Any action filter hides script runs; Detail's title says so. In
history, a run appears once its call finished.

![Animated antty walkthrough: search for scripts/gen.py and open Detail, where each script run shows its outcome beside the writes; select the first run to see its last recorded revision, completed outcome and the out/report.txt change attributed to the call; select the retry to see its own revision and a failed attempt with unknown effects; select the run after a heredoc rewrite to see the revision stay unknown; open the session row to see every run with its outcome and script; then open out/report.txt and see it link back to the script call](demo/script-runs.gif)

[Open the animation at full size](demo/script-runs.gif) · [VHS source](demo/script-runs.tape)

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
In Git actions, the wheel moves the highlight without scrolling the timeline.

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
| `c` | collapse idle stretches into `~` breaks on/off |
| `~` | collapsed idle break; `h`/`l` move across its three display columns |
| file rows | `r` read (filled cell, `r` cut out) · `█` write |
| Git symbols | Press `2` in Help for the branch and worktree legend. |
| participant rows | `█` active, whatever the action; with `F`, only the chosen actions. Folded sessions: `▄`/`▆`/`█` for 1/2/3+ active sessions |

### Search

| Key | Action |
| --- | --- |
| `/` | search row names (smartcase); Enter jumps to the next match |
| `n/N` | next/prev search match; no search: next/prev activity on the row |

### Tree

| Key | Action |
| --- | --- |
| `Space/za` | toggle dir/session; on a file: collapse its dir |
| `zo/zc` | open/close dir/session; `zc` on a file or closed dir: its parent |
| `zO/zC` | open/close recursively |
| `zM/zR` | collapse/expand all dirs |
| `a` | auto-expand the focused session's files on/off |
| `T` | touched-only |
| `p` | fold older sessions into one row on/off; Enter on the fold row shows all |

### Detail & diffs

| Key | Action |
| --- | --- |
| `Enter` | open Detail for the selected row |
| `d` | compare the selected FILES file: its recorded changes, HEAD → work now, or the commits that change it |
| `;` | open Git actions for the selected row or event (Normal, Detail, Diff) |
| `Enter (Detail)` | full-screen diff of selected event |
| `Ctrl-d/Ctrl-u (Detail)` | scroll the event text half a pane |
| `e` | open a live file in `$EDITOR` or the parent Neovim (`$NVIM`) from a file row, Detail or Diff; jump to a known changed line |
| `D` | diff of selected event in delta (Detail, Diff); needs delta on PATH; offered only when the event has a known old side in its recorded context |

For checkout paths, both `e` and `:edit-live` refuse symlinks, including symlinked parent directories.

### Pickers & filters

| Key | Action |
| --- | --- |
| `s` | session picker |
| `F` | action filter: show only chosen actions; script-files toggle |

### Stats

| Key | Action |
| --- | --- |
| `i` | Stats panel hide/show (on by default; 140+ columns) |
| `I` | stats popup at any width; j/k move along Events by session and the KPIs follow the highlighted row; Enter selects that row in the tree, or unfolds ⋯ N older |
| `v (Stats)` | visible time range (default) / all time |
| `Events by session` | one bar per timeline row; `+N more` (rail), `⋯ N older` and `sessions` show the average per active session, then the total in parentheses |

### General

| Key | Action |
| --- | --- |
| `?` | open Keys or contextual Help; Git actions opens its own tab |
| `Tab/Shift-Tab`, `1`/`2` | switch between Keys and Git or select either directly |
| `j/k`, `Ctrl-d/u`, `g/G` | scroll Help by line, half page, or to the top/bottom; wheel also scrolls |
| `q/?/Esc` (Help) | close Help and return to the view it was opened from |
| `:q⏎, ZZ/ZQ` | quit |
| `Ctrl-C` | hint: quit with :q⏎ |
| `Ctrl-z` | suspend to the shell; fg resumes |
| `:/ line` | Ctrl-U clear · Ctrl-W delete word · ↑/↓ history |
| `q/Esc` | close overlay; Esc also cancels a count/prefix and clears the search |

In Normal mode, letter keys act only when typed without Ctrl/Alt; unlisted Ctrl chords do nothing.

With an action filter (`F`) active, PARTICIPANTS keeps `you` and sessions with at least one matching action from the main agent, a subagent, or an advisor. Expanded sessions hide subagents and advisors with no matching actions.

`$EDITOR` is split on whitespace; antty adds `+<line>` when known and suspends the TUI until it exits. When `$NVIM` is non-empty, antty asks that Neovim instance to open the file instead. Unset `$EDITOR` without `$NVIM` shows an error. `NO_COLOR` (non-empty) disables foreground/background colours, retaining selection as reverse video.

`D` pipes the selected event's diff to `delta --paging always` and suspends antty until delta's pager exits. delta chooses its pager from `DELTA_PAGER`, then `PAGER`, then `less`. After the pager exits, press any key to return to antty; this keeps short diffs visible even when the pager quits automatically. delta is optional; if it is not on PATH, `D` shows an error. omp edit diffs are converted from their recorded numbered lines, including when full before/after file contents are unavailable. Events without a unified diff show an error.

## Git

### Git actions

Press `;` on a session, branch or file row, or while viewing an event in Detail or Diff.
Choose an action with `j`/`k` or the arrow keys. `q` or `Esc` goes back one page;
backing out of the menu cancels without applying anything. Press `?` for the
Git actions Help tab, then close Help to return to the same draft.

- **Review branch changes…** uses the recorded checkout and branch when the selection
  identifies them, or lets you choose. Recorded HEAD and the branch tip now are
  different choices. Use `r` for the subject, `b` for the base, and `/` to filter
  the revision chooser. The graph shows commit ancestry, not which session wrote a commit.
- `m` switches between changes since a unique common base, tip-to-tip changes,
  and uncommitted changes. Uncommitted changes use the chosen checkout's HEAD and
  capture the working tree only when you run Compare. If there's no unique common
  base, compare the tips or pick endpoints explicitly. Use `f` and `t` to mark the
  highlighted commit **FROM** or **TO**. Select **More commits…** to load another page,
  or use **Other revision…** to choose an endpoint outside the range.
- `Enter` compares the displayed endpoints, not the highlighted commit, unless
  the highlight is a chooser or **More commits…** row. On a complete comparison
  or tree draft, `:` opens the command with full commit IDs. `Esc` cancels editing
  and returns to the draft. Existing typed commands still work.
- **Browse files at a revision…** pins the shape of FILES to a commit without changing
  the activity scope. **Return to working tree** removes the pin.
- **Filter recorded activity…** and **Choose target checkout…** use the recorded scope
  and target pickers. These take effect on Apply. Choosing a checkout for a comparison
  or revision browse does not change the target or switch branches.
- **View recorded history…** opens the recorded timeline at the cursor time or a
  recorded event's time, when available. Choose **Return to live timeline** to leave history.
- On eligible file selections, the launcher also offers file comparison (`d` on a
  reviewable FILES row), move history, and opening the live file in your editor.

![Animated antty walkthrough: select the Extract auth session and press ; for Git actions, choose Review branch changes, pick the newest recorded branch feat/auth, read the commit graph with its suggested base and FROM/TO marks, open the comparison questions with m, show the full command bound to the checkout with :, press Enter for the native comparison with rename? 100%, then from a recorded write in Detail press ; to open history at that event and return to the live timeline](demo/git-actions.gif)

[Open the animation at full size](demo/git-actions.gif) · [VHS source](demo/git-actions.tape)

### Branch & file cells

| Glyph | Meaning |
| --- | --- |
| underline | Linked-worktree activity on a merged file row; the cell keeps `r` or `█`. Not a branch switch. |
| `r` | Read on the recorded branch: a filled cell with `r` cut out. |
| `█` | Write on the recorded branch; a write takes precedence over a read in the same cell. |
| `░` | Activity during a recorded branch switch. The bottom line shows the switch bounds, not an exact switch time. |
| `▒` | Activity during a gap in checkout recording. |
| `?` | No local branch can be assigned: unknown or uncertain evidence, detached HEAD, another ref, or non-Git. |
| `≋` | Mixed activity in one time column: different branches, checkouts or assignment states. Zoom in to inspect. |

### Lanes & worktrees

| Key or label | Meaning |
| --- | --- |
| `━ <branch>` | Activity attributed to the named local branch, not commits or coverage. Enter lists its recorded events. |
| `? Unassigned` | Activity without a named local branch. |
| `b` | toggle branch lanes; with lanes off, file bars use participant colours and still show `r` for reads |
| `w` | switch merged/separate FILES views: merged lanes group by branch name; separate lanes qualify by checkout |
| `Enter/Space/za` | on `+N more`, reveal overflow lanes; `Space/za` on BRANCHES toggles overflow |
| `zo/zc` | open/close overflow on BRANCHES; `zo` on `+N more` opens it |
| `on disk:` | checkouts that contain the file |
| `work:` | checkouts with visible activity |
| bottom line | `main ⎇ linked: side` means branch `main`, linked checkout `side`. A single event also shows time, action and author. |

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
| `:context` | Context panel on/off (off by default; 140+ columns) |
| `Space/Enter (:scope)` | expand a checkout or branch / apply |

In Normal and Detail, Stats starts requested and `:context` opts in. With both on, one
right sidebar stacks Context above Stats when at least 30 rows remain after the
status bar and optional two-row strip (31 or 33 terminal rows, respectively). Otherwise,
the last enabled panel fills the sidebar: `i` then `:context` shows Context; the reverse
shows Stats. Making the terminal taller restores both. Below 140 columns neither is
shown, but both requests are retained. In stacked Detail, Context follows the detail
item while Stats measures the selected tree row. Full-screen Diff, Compare (including
pair detail) and Content show only Context if requested, regardless of toggle order;
Moves has no sidebar. `I` opens the independent Stats popup at any width.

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
two lines above the status bar show the target checkout and each active restriction (scope,
pinned tree, history, action filter) as a segment; the one you applied most recently is
highlighted in the selection colour (bold under `NO_COLOR`). The second line shows how to reset (`:scope all`, `:tree work`), and how much activity is hidden:
known activity outside the scope (the selection itself under `:scope outside`), and activity
with an unknown or uncertain context. With several checkouts the tree names the checkout it
pins; in the separate view (`w`) the other checkout groups stay live and `e` opens their files
in the editor. The scoped Gantt is re-fitted when none of its activity is on screen.
Session-log sizes are omitted from stats while scoped. `w` still only switches merged/separate
worktrees.

### Compare & moves

| Key | Action |
| --- | --- |
| `d (file row)` | compare one file without typing revisions: recorded changes, uncommitted HEAD → work now, commits from this checkout's HEAD (or pinned/recorded HEAD) |
| `Enter/q (Compare file)` | inspect the selected list item / back one level; recorded patch: w wrap, D delta; Git result: also Tab patch/text, h/l side |
| `1/2/3 (Compare file)` | switch answers: recorded changes, disk vs HEAD, commits; each keeps its place, and Git or the disk is read only when an answer first opens |
| `strip (Compare file)` | the file's recorded activity in that checkout, in branch lane colours: ▲ selected · █ edit · ○ author unknown · ░ checkout switching · r read, counted only · + several records; dim on Git pages, gone there below 113 columns; Frozen while a patch is open, new records counted first in its legend |
| `:compare <A> <B>` | pinned drift in the target checkout; each side ref:<revision> or work (bounded capture) |
| `Enter (Compare)` | inspect both typed variants and the immutable patch; h/l side, Tab text/patch, w wrap, D delta |
| `a (Compare)` | recorded activity on the selected paths: A, B or other (unmatched context) |
| `e (Compare/pair)` | comparison is read-only; Enter on a comparison row inspects the pair |
| `a → Detail` | linked activity is read-only: `e` refuses; `:edit-live` opens the live file |
| `:followmoves` | move links of the selected file: tool moves, paired renames, Git candidates |
| `Enter/Backspace (moves)` | follow the chosen link / undo the last edge; Tab history |

`d` on a file under FILES opens **Compare file** for that one path; a merged row present in
several checkouts first asks which checkout, without changing the target checkout, scope,
tree source or timeline. *Recorded changes* lists the visible recorded edits on the path in
that checkout, newest first; Enter shows the event's own recorded patch (never HEAD or live
bytes), and an unattributed watcher change names no author. *Uncommitted changes* compares
HEAD with a bounded capture of just this path now (unavailable in `:history`); a path that is
ignored or excluded is reported as outside the capture, not as deleted. *Commits affecting
this path* lists Git history of the exact path (no rename following) reachable from this
checkout's HEAD — the pinned commit with `:tree ref`, the recorded HEAD in `:history` — 50 at a
time; branch names are local branch tips pointing at a commit now. Enter on a commit opens its
change: against its parent (a merge asks which parent) or, for a root commit, against absence. A
commit touching the path is not evidence that an agent authored it. Each choice says which
question it answers: what the sessions or the watcher recorded, whether the file on disk differs
from HEAD now, and what changed this exact path in history from HEAD. Recorded evidence is
always what the current view admits, and the review names it (`In view: all sessions`, or the
session, `:scope` and kept actions such as `actions write,fs (F)`), so a record missing here is
not a record that never happened. Reads are counted and marked `r` on the strip but are not
listed: they show activity, not a change.

The three choices are numbered answers, and `1`, `2` and `3` switch between them from any page:
each keeps its place — an open patch at its scroll, a chosen commit's change — so a recorded
write can be checked against the disk or a commit and then picked up again. A line under the
strip names every answer and where it stands:
`[1 Recorded › 10:14:00 write]  2 Disk vs HEAD · same 11:59  3 Commits · not read`; the
bracketed one is on screen, and narrow terminals shorten it to `Rec`, `Disk` and `Git`. Git and
the disk are read only when an answer first opens; switching back shows that read, with its
time, and never reads again. `q` backs out within the answer on screen; from its first page it
returns to the menu and closes that answer, so its number or Enter opens it afresh. A Git reply
for an answer not on screen still lands in it.

The top of every Compare file page says where you are. The breadcrumb
(`FILES › repo › Recorded changes › 10:14:00 write`) shows the path through the pages, and the
footer names where `q` returns. Once a checkout is chosen, the next line names it and its HEAD
(`checkout repo · HEAD main @ fd8da43 · read when opened`), the pinned tree, or the `:history`
instant and the HEAD recorded there; it carries no clock of its own, and says `moved since
opened` when a later Git read finds HEAD elsewhere. Below that, the file's recorded activity in
that checkout sits on its own time scale, each event at its completion in its branch's lane
colour: `█` edit, `○` author not established, `░` recorded while the checkout was switching,
`r` read (counted only), `+` several records in one cell, and `▲` the recorded change you have
selected or opened. (`?` stays the timeline's mark for an unassigned branch.) The strip gives the
date and UTC offset (in its legend when wide, after the plot when narrow); the legend names the
selected change (`▲ 10:14:00 write`) and explains only the glyphs the strip shows; the plot never
changes width. On Git pages the strip is dimmed without a legend, and below 113 columns it
gives its row to the answer. While a recorded patch is open its strip is labelled `Frozen` and
stays exactly as it opened, marker and lane colours included, even if records disappear; any
record that appears since is counted first in its legend (`2 new records since opened`) rather
than drawn. If a refresh removes the selected change, the list highlights nothing, says so above
the list, and offers `j/k select` until you pick one again.

Recorded changes lists one row per tool call — a move and its companion write are one row,
`move + write` — and one per watcher record; the heading counts them apart (`2 tool calls · 2
watcher changes · 0 reads`), and the strip's legend dates them (each row carries its month and
day when they span several days). Rows name the harness and session (`agent (omp · Extract
auth)`), the tool call (`call mv-auth`) and the branch the change was observed on, in its lane
colour. Enter on a call that left one record opens it; on one that left several, it lists them
(breadcrumb `mv-auth (2 records)`) and Enter opens each record — its patch, or why it has none.
A watcher record matched to an author only because it fell inside one tool-call window says
`matched by tool-call window`. A recorded patch leads with what happened (`Recorded move →
packages/auth/index.rs`), then when and by whom (`2026-01-01 10:13:59–10:14:00 UTC+00:00 · by
agent · omp session Extract auth · observed on branch main`, or `attributed to agent by its
tool-call window`), and adds, dimmed, the tool call and log file or the watcher observation it
came from. Commit rows carry the commit date and UTC offset and, on a second line, `tips of
local branches: side, main`; a commit's result repeats `Subject: …` and its date, and names the
history it was found in when that is not the HEAD on the checkout line.

Git results lead with the answer: `No difference from HEAD in the file read at 11:15:31`,
`Content changed in commit 1a2b3c4`, `Added in root commit fd8da43`. *HEAD → captured work*
compares HEAD with one dated read of the file (`work captured … · not live`), not the history
between; when the view has recorded edits on the path, a separate line lists them with the view
they come from (`Recorded edits (all sessions): 2 tool calls · 2 watcher changes · latest
10:26:01 on branch feat/auth`) so the two answers sit side by side. A file present on disk but
excluded from the capture is `not captured`, never `absent`, and only HEAD's text is shown.
Identical sides show their text once. Result endpoints show kind and mode only when they
changed, and a failed comparison retries with Enter. A line too long for the reader ends in a
dim `›`; `w` wraps long lines instead. When the footer is too narrow for every key, it keeps `q`
and `?` and drops the least needed keys first. With `NO_COLOR` set, `D` runs `delta` without
colour, keeping the `+`/`-` markers.

![Animated antty walkthrough: select auth.rs, press d, choose the checkout, read the checkout and HEAD header and the file's activity strip, open a dated recorded edit with its session and tool call, press 2 to compare HEAD with one read of the file and 1 to return to the same patch, press 3 to inspect the root commit in HEAD's history, then 1 again](demo/file-review.gif)

[Open the animation at full size](demo/file-review.gif) · [VHS source](demo/file-review.tape)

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
| `D (history)` | delta refuses events whose content was captured after the selected instant |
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

### Watch the Git features

This tour follows `auth.rs` through a checkout switch and a move using the Git-branches feature build, not the older tagged Quick start release.

![Animated antty walkthrough: search for auth.rs, inspect checkout evidence, read branch lane colours and their Help, compare branches and revisit recorded history](demo/git-branches.gif)

[Open the animation at full size](demo/git-branches.gif) · [VHS source](demo/git-branches.tape)

1. **Evidence.** Type `/auth.rs` **inside antty**: the first Enter finds the row; the second opens Detail. The tour shows an unknown checkout context, a confirmed `main` write, and a switch with no reliable baseline.
2. **Lane colours.** Each branch lane has its own colour. Press `?` on a lane row to open the Git Help tab at **Lanes & worktrees**.
3. **Activity and tree.** Scope to `feat/auth` and pin `main`'s tree. `index.rs` is marked `activity only`: it had activity on the feature branch but is absent from `main`'s tree.
4. **Comparison and moves.** `rename? 100%` is Git's similarity guess, not proof of identity. The comparison links A/B activity, and move links show the recorded tool move separately from the Git candidate.
5. **History.** At 10:14 UTC, the committed tree is exact, the overlay is partial, and `e` shows the recorded `main-edited` content read-only. During the switch the tree is unavailable; `:history off` returns to the live timeline.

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
| `i` | Hide/show the stats panel (shown at 140+ columns): the selected session, project or directory vs all indexed sessions, with the selection's share of tool calls; fold rows show all |
| `I` | Dashboard at any width: selection vs all (projects, sessions per harness, calls, files, agent time, prompts, disk, tokens, cost, share, tool mix), projects ranked by calls with the selected one marked `▶`, and a fixed last-7-days ranking |
| `v`, `j/k`, wheel, `Enter`, `q/Esc/I` in the dashboard | Switch counts and stats (panel too) between all time (default) and the visible timeline range; move the selection underneath; open in antty; close |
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
