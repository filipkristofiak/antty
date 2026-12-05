# How it works

## Session discovery

Each harness (`sessions::Harness`: omp, Claude Code, Codex CLI) has its own
root (`--omp-dir`, `--claude-dir`, `--codex-dir`). A shared `RootIndex` maps
canonical launch cwd to session files in one pass per harness root on every
one-second tick, rather than scanning again for every worktree. omp matches each
top-level session's header cwd; Claude Code matches each transcript's first cwd
within its first 50 lines. Both group every matching file across directories,
without reimplementing directory-name encodings. Sessions without a readable cwd
are skipped and retried next tick, never assigned to a fallback project.
Subagent logs follow their top-level session: omp scans `<stem>/` recursively;
Claude Code scans `<sessionId>/subagents/*.jsonl`. Orphan subdirectories are ignored.
Codex groups dated rollout files by first-line `session_meta.cwd`; subagents are
linked by `parent_thread_id`, with titles from the adjacent `session_index.jsonl`.

`spawn_tailer` discovers and parses sources on background workers, sending parsed
records in batches of at most 2048. It reports initial indexing progress and then
polls for new files and appended bytes every second. Incomplete final lines are
buffered until their newline arrives. `index.rs` saves log-derived model state and
complete-line offsets under `<state-dir>/index/`. On restart it validates the saved
log tails and resumes from those offsets while still discovering new files and
directories; incompatible settings or rewritten tails cause a cold load.
Recorded checkout evidence is loaded first, then session records; watcher history is
replayed once after initial records are applied, followed by observations queued meanwhile.

## Parsing tool calls into file events

`parse.rs` (omp), `claude.rs` (Claude Code), and `codex.rs` (Codex CLI) ingest
one jsonl line at a time, tolerant of schema drift — unrecognized types/shapes
are no-ops. They resolve touched paths into project-relative or
external/session/web/MCP scopes, turn tool results into `FileEvent`s and content
snapshots, and accumulate per-participant activity intervals merged into spans.
Claude Code logs no per-message completion time, so the gap between an
assistant record and the previous user/assistant record counts as activity.
Codex uses turn start/end and intervening rollout records for activity;
`history_mode: "paginated"` rollouts use `item_completed` for prompts, file
changes, command reads and web events; older `"legacy"` rollouts use separate
events. A declared mode selects one format when both appear; older rollouts
without a mode accept either record shape. Shell, file-mutating device and MCP calls
delimit windows used for watcher attribution. MCP calls appear under server → tool
in their own section; successful calls are read marks because their effects are unknown.

omp `eval` cells with string code appear beneath their session row as
`eval/HH:MM:SS <title>.<py|js|txt>`, using local start time and falling back to
the call's `i` label when the title is blank. Labels replace path separators and
control characters and are limited to 60 characters; unknown languages use `.txt`.
Failed cells are included, and subagent cells belong to their parent session.
Cells sharing the same second, label and extension share a row with separate events.
Their code is retained as written content without a disk file or content snapshot:
Detail, full-screen Diff and `D`/delta show the full cell as additions, while `e`
reports `not a local file`. Existing sessions gain these rows when a version change
invalidates the binary index and triggers a cold parse.

## Checkout observation

`git.rs` runs one background observer for all checkouts. It watches each checkout's
files (honouring every nested `.gitignore` via `watch.rs`'s `GitignoreSet`) and, separately,
its Git metadata: the worktree's own `HEAD` and index, and the shared `packed-refs`,
`reftable` and active ref. A notification only invalidates state; a reconciliation pass
(also run once a second) reads `HEAD`, the ref's commit and `ls-files --stage -z` entries
before and after capturing the affected paths. Stat-only index rewrites and ref packing
are not transitions; a changed HEAD/ref or staged entries starts a new interval, and a
`HEAD` write between two equal samples, a lock, a watcher failure or an unstable read
opens a coverage gap followed by a fresh interval. Intervals never resume across a gap
or a restart, so leaving and returning to a branch yields separate intervals.

Git runs read-only with argument vectors, `GIT_NO_LAZY_FETCH=1` (Git before 2.45
ignores it, so partial clones may still fetch missing objects there),
`--no-replace-objects --no-optional-locks`, `core.fsmonitor=false`, no terminal prompt
and inherited repository/config environment variables cleared. Captures open regular
files only, read at most 1 MiB, verify metadata before and after, and record binary,
oversized, symlink, unreadable and changed-during-capture states explicitly instead of
as empty text.

`context_log.rs` appends each run's intervals, gaps, transitions, samples and
observations to `<state-dir>/contexts/<checkout>/<observer-uuid>.jsonl` (one writer per
file; paths stored as raw bytes). On quit, intake stops, pending changes are classified
immediately, and the journal is flushed before exit; a flush failure is printed after the
terminal is restored. A truncated or damaged tail is reported and only complete records
bound coverage.

Startup reuses parsed runs from `<state-dir>/index/journal-<checkout>.bin` when the journal
name, size, and modification time match. Changed or new runs are read from JSONL, and
cross-run coverage and attribution are resolved again on every load. The cache is disposable;
delete it at any time to re-read the authoritative journals.

`disk.rs` walks checkouts in parallel, excluding nested checkout roots, and caches
their listings plus a merged FILES trie. Creations, removals, renames and branch switches
request coalesced relists; `--no-watch` lists once and records nothing.

## Attribution of watcher changes

`model.rs` resolves each transcript operation's context from its recorded start and end:
inside one interval it is observed; crossing a transition or gap it is uncertain; with a
fallback timestamp or outside recorded coverage it is unknown. Baselines come from the
latest earlier version in the same interval only, and newly arriving coverage re-resolves
exactly the operations it covers.

`attrib.rs`'s `Attributor` waits briefly to collect related notifications, then
groups those answered by one capture into a single change. A change inside a tool-call
window (with slack) in the same checkout and interval is attributed to that call;
otherwise to "you" with `Author not established`. A notification is dropped as a tool's
own write only when its captured before/after versions match a single tool edit with
recorded times; equal final bytes alone are not enough, and an ambiguous one stays visible
as a possible duplicate. Changes around a branch switch are kept as `Git transition / edit
uncertain`. Legacy `<state-dir>/<checkout>.jsonl` logs are still read, with an unknown
context and their stored diff; a missing original session shows the change under "you" as
`Original author unavailable`.

Call labels and command/code text are retained in the model and shown in Detail and
full-screen Diff. The journal stores a UTF-8-safe 4 KiB input prefix plus a truncation
marker; replay keeps complete transcript inputs when available.

## Inferred remote targets

`remote.rs` parses shell intent for ssh/scp/rsync/docker exec/kubectl exec and
bounded shell `-c` wrappers. Inferred targets appear in MOUNTS with an `inferred`
event label and the originating command; host-only targets use a `$` leaf.
Copy sources/destinations retain read/write direction. Remote side effects are not
observed, and failed commands still record targets. Comments, quoted prose and heredoc
bodies are skipped; interactive stdin, Makefiles and subprocess indirection are not traced.

## Activity scope and tree source

`projection.rs` builds one `ActivityProjection` per data, filter or scope change: which events,
spans, prompts and tool calls belong to the selected scope (all activity, a checkout, an observed
ref, one recorded interval, the unknown/uncertain remainder, or everything outside a scope).
Membership uses each item's own recorded context; raw activity intervals are split at recorded
boundaries before idle-gap merging, so a span never crosses an interval, and fallback-timed
activity stays unknown. The tree, Gantt, Detail, search, jumps, fit and stats all consume the
same projection; session and action filters still apply on top.

FILES rows are typed paths (`NodeKey`: owner, raw path, kind), so a file and a directory at the
same path are separate rows and selections survive rebuilds without parsing display text. The
shape comes from the working-tree listings or from a pinned committed tree resolved by a
separate Git query worker (`ls-tree -r -t -z`, raw path bytes, typed modes); activity is drawn on
top and never changes the source. The builder never reads disk: only a recorded removal marks a
path removed, and a path absent from a pinned tree is `activity only`.

## Drift comparison and move links

`compare.rs` relates two endpoints path by path as typed variants (`PathRelation`). The query
worker resolves both refs first, then lists pinned trees (`ls-tree`), takes Git rename
candidates from `diff-tree --find-renames=50%`, and for a `work` side reads a bounded capture
through the same no-follow reads as the observer, bracketed by HEAD/index/manifest probes.
Commit-side blobs are compared with captured bytes through one `cat-file --batch` pipe, only
when sizes could match. Results are cached by pinned commit pair (16 entries) and held by the
UI as immutable `Arc`s, so content inspection never rereads the live disk.

`moves.rs` derives links from `EventDetail::Moved` (whose `FileTarget` keeps the destination's
own checkout) and from paired watcher renames; Git rename candidates of the open comparison are
added as transient links. `:followmoves` follows one chosen edge at a time with cycle detection.

## Historical projection

`history.rs` projects one checkout at an instant T without running Git: `base_need` reads the
recorded context at T and its HEAD; the app asks the query worker for that commit's tree by OID
(never by name), and `project` replays the recorded samples and transcript/watcher effects of
the same interval through T (upserts, removals, moves, file↔directory replacements). Equal-time
facts on one path apply in order when one tool call produced them, and are otherwise unavailable
unless they agree. In a transition or gap only facts inside it apply; nothing crosses from an
earlier context. A watcher change applies at its notification, but bytes captured after T are
`not captured` at T (projection, Detail, Diff and delta alike). Activity is cut with the shared
`ActivityProjection` (checkout and cutoff), and FILES lists only that checkout's shape.

## Timeline bucketing and `--idle-gap` span merging

`timeline.rs` defines the zoom ladder (`ZOOM_LEVELS`, 10s to 1 day per column)
and a `View` that maps time to screen columns and back (`fit`, `bucket`,
`col_for`). Separately, `parse.rs`'s `recompute_spans` merges a participant's
raw activity intervals into visible spans whenever the gap between two
intervals exceeds `--idle-gap` seconds; smaller gaps are absorbed into a single
span.
