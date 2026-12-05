# AGENTS.md

antty is a Rust 2024 ratatui/crossterm TUI: a Gantt timeline of coding-agent
sessions and the files they touched.

## Commands

```
rustup run stable cargo build
rustup run stable cargo test
rustup run stable cargo run
```

Plain `cargo` works wherever it's already on `PATH`.

## Module map

- `src/lib.rs` — library root; declares the modules shared with other binaries.
- `src/editor.rs` — `e` key: on-disk path and first changed line of an event, and the `$EDITOR`/`nvim` invocation that opens it.
- `src/tui.rs` — terminal pieces shared by antty and formi: highlight colours, timeline ruler, help overlay, stats panel rendering, mouse capture, handing the terminal to a child process.
- `src/main.rs` — event loop, `App` state and actions, startup wiring.
- `src/keys.rs` — per-mode key dispatch and Normal-mode vim grammar.
- `src/commands.rs` — `:` command actions: activity scope, target checkout, tree source, read-only content, `:edit-live`.
- `src/drift.rs` — `:compare`/`:followmoves` actions and keys: comparison requests, pair inspection, linked activity, move chains.
- `src/file_review.rs` — `d` on a FILES leaf: checkout choice, recorded-change patches, HEAD → work and commit-history requests, reply routing and keys.
- `src/git_actions.rs` — `;` Git actions launcher: selection evidence snapshot, menu, draft page stack and keys.
- `src/git_actions/revisions.rs` — revision catalogue and commit-range requests, ref chooser, graph pins and endpoint keys.
- `src/git_actions/lanes.rs` — commit-graph lanes from actual parent links across pages, with merge connectors and cuts.
- `src/git_actions/presets.rs` — pins, base suggestion, comparison questions and the exact `:compare` text.
- `src/git_actions/presentation.rs` — draft headings, rows and footers, branch names in lane colours.
- `src/git_actions/apply.rs` — submitting drafts through native commands bound to a checkout; `:` edit binding; history, scope and file actions.
- `src/historical.rs` — `:history` actions: enter/exit with saved source, instant follows the cursor, recorded-HEAD tree requests, selection relocation.
- `src/cli.rs` — `RawArgs`/`Args`: flag parsing and resolution.
- `src/filter.rs` — `Action` categories and `ActionFilter` matching for file events.
- `src/dirs.rs` — default harness session roots, state dir and `~` expansion.
- `src/cmdline.rs` — `:`/`/` line editing and in-memory history.
- `src/delta.rs` — unified patch for an event and the optional `delta` invocation.
- `src/model.rs` — core data model: participants, sessions, file events, spans; context resolution and context-scoped content baselines.
- `src/context.rs` — checkout evidence types: checkout/context IDs, HEAD state, content facts, coverage gaps, transitions, path samples, observation batches.
- `src/context_log.rs` — per-run checkout journals under `<state-dir>/contexts/`: writer, crash-tolerant reader, watch-record replay.
- `src/branches.rs` — recorded checkout attribution: `BoundsEvidence` classification, `BranchIndex` (recorded evidence and reflog estimates per event), branch lanes and `Unassigned` reasons.
- `src/reflog.rs` — display-only branch estimates parsed from a checkout's HEAD reflog; open estimates end at load time.
- `src/git.rs` — background checkout observer (read-only Git probes, watching, reconciliation, journal writes) and the immutable query worker (trees, blobs).
- `src/git/compare_queries.rs` — comparison queries: ref pinning, bounded working-tree capture, rename candidates, blob facts, pair content.
- `src/git/file_queries.rs` — single-path queries: bounded capture of one path vs HEAD, commit vs actual parent, exact-path history pages, raw commit parents.
- `src/git/action_queries.rs` — Git actions queries: ref catalogue (HEAD, branches, tags, remote defaults) and pinned commit-range pages.
- `src/compare.rs` — comparison endpoints, typed `PathRelation`s, endpoint-matched recorded activity.
- `src/moves.rs` — `FileTarget`, move links from tool moves/paired renames/Git candidates, explicit move chains.
- `src/history.rs` — `HistoricalProjection`: a checkout's recorded HEAD tree plus same-interval dirty facts at an instant; coverage labels.
- `src/sessions.rs` — shared harness discovery indexes, parallel initial parsing and live tailing with progress.
- `src/footprint.rs` — apparent size of session logs and their artifact directories, without double-counting nested logs.
- `src/parse.rs` — ingests omp jsonl lines into model events; path normalization and scoping.
- `src/claude.rs` — Claude Code reader: project-dir discovery (first-`cwd` matching), transcript scan, participants, ingest.
- `src/codex.rs` — Codex CLI reader: rollout discovery (header-`cwd` matching), title index, participants, ingest.
- `src/remote.rs` — shell-command parsing for inferred ssh/scp/rsync/docker/kubectl targets.
- `src/shell.rs` — shell-command tokenizing (shared with `remote.rs`) and local files/inline scripts a command writes.
- `src/watch.rs` — raw watcher notification types and `.gitignore` filtering (including nested ones).
- `src/worktree.rs` — Git layout (per-worktree and common dir) and worktree discovery.
- `src/attrib.rs` — groups checked watcher observations into changes, attributes them to tool-call windows; replays legacy JSONL logs.
- `src/snapshot.rs` — bounded, verified file captures and unified diffs.
- `src/disk.rs` — background checkout listings and merged disk snapshot cache.
- `src/index.rs` — binary session index, log-tail validation and worktree-root remapping.
- `src/timeline.rs` — zoom levels, time↔column mapping, idle-gap span merging.
- `src/tree.rs` — builds the `PARTICIPANTS`/`FILES`/`MOUNTS`/`WEB`/`MCP` row forests.
- `src/search.rs` — smartcase full-tree search and wrapped match stepping.
- `src/projection.rs` — `ActivityProjection`: scoped event/span/prompt/call membership shared by every view; `ActivityScope`, `TreeSource`.
- `src/stats.rs` — stats subjects for tree rows; `Tally` sums tool-call, file and time totals across models, counting each file once per owning project, with visibility and time-range filters.
- `src/ui/mod.rs` — `Mode`, layout math, top-level `draw`.
- `src/ui/tree_pane.rs` — left pane: sections, participants, file tree rows.
- `src/ui/gantt_pane.rs` — right pane: the Gantt timeline.
- `src/ui/status.rs` — bottom status bar and command line.
- `src/ui/detail.rs` — Detail overlay: event/span list and diff text.
- `src/ui/context_panel.rs` — `:context` side panel: live checkout state, event bounds evidence and reflog estimate rows, historical-instant coverage.
- `src/ui/diff_view.rs` — full-screen diff overlay.
- `src/ui/picker.rs` — session picker overlay.
- `src/ui/context.rs` — `:scope`/`:checkout` picker: checkouts → refs → recorded intervals with counts.
- `src/ui/content.rs` — read-only viewer for pinned committed content.
- `src/ui/compare.rs` — comparison list, read-only pair inspection and linked-activity state.
- `src/ui/file_review.rs` — Compare file state (page stack, recorded observation keys) and drawing.
- `src/ui/git_actions.rs` — Git actions overlay bounds and drawing.
- `src/ui/moves.rs` — move-link chain view with scoped history.
- `src/ui/history.rs` — history state, strip text, checkout-context lane and coverage items.
- `src/ui/actions.rs` — action filter overlay (`F`).
- `src/ui/stats.rs` — selection-vs-all comparison for the stats side panel and popup; drawing comes from `antty::tui`.
- `src/ui/help.rs` — help overlay and `KEYS` table.
- `src/bin/formi/main.rs` — formi entry point: flags, `--list`, event loop with input draining and live updates.
- `src/bin/formi/discover.rs` — formi's project and session discovery: cwd grouping into projects, session file groups, header/tail metadata.
- `src/bin/formi/activity.rs` — background indexer: per-session ingest, display-cache reuse and the once-a-second live poll.
- `src/bin/formi/activity/tests.rs` — split-ingest, cache-invalidation and live-poll tests for the indexer.
- `src/bin/formi/cache.rs` — on-disk display cache (`<state-dir>/formi/activity.bin`): format, load, save, validation.
- `src/bin/formi/app.rs` — formi `App` state: project forest, folds, search, wheel, stats, dashboard and action filter.
- `src/bin/formi/ui.rs` — formi drawing: project tree, timeline, stats panel, dashboard, action overlay, status bar, `HELP` table.

## Conventions

- Harness-agnostic naming: "omp"/"Claude Code"/"Codex CLI" appear only when
  describing that harness's on-disk format (`parse.rs`, `claude.rs`, `codex.rs`,
  `sessions.rs`, `dirs.rs`, the `--omp-dir`/`--claude-dir`/`--codex-dir` flags and defaults).
- Any change that affects the built binary (`src/`, `Cargo.toml`
  dependency/feature/profile changes, `build.rs`) bumps the `version` in
  `Cargo.toml`, then runs `cargo build` (or `cargo update -p antty`) in the
  same commit to refresh `Cargo.lock`. Follow semver; while antty is pre-1.0
  (`0.x.y`), a minor bump (`0.x` → `0.(x+1)`) is the breaking-change signal
  (CLI flags, on-disk state format, output format) and a patch bump
  (`0.x.y` → `0.x.(y+1)`) covers fixes and backward-compatible changes.
  Doc-only, `AGENTS.md`-only, or CI-only changes are exempt.
- Branching (soft policy): don't start new work directly on `main`; create
  a `<type>/<topic>` branch (`feat/`, `fix/`, `chore/`, `docs/`) unless the
  user explicitly asks to work on `main`.
- Test temp dirs go under `std::env::temp_dir()` with the prefix
  `antty-<module>-test-`.
- Keep `docs/usage.md` in sync when changing `help.rs`'s `KEYS` or `cli.rs`'s
  flags.
- One colour per branch everywhere: a branch name drawn anywhere in antty
  (lanes, strips, Detail, pickers, file review, Git actions) uses its lane
  colour via `ui::gantt_pane::branch_color`/`ref_color`; never pick a branch
  colour locally. The `ui::PALETTE` hues belong to branches and participants,
  so don't reuse one as a UI accent: mark the cursor/active item with the
  selection style (`SELECTED_BG`/`HIGHLIGHT_FG`), the last-applied restriction
  with `APPLIED_BG`, and keys with bold/underline.
- Smoke-test TUI changes with a tmux capture:
  ```
  tmux new-session -d -s antty-smoke -x 200 -y 50 "target/debug/antty --no-watch --state-dir /tmp/antty-smoke-state"
  sleep 2; tmux capture-pane -p -t antty-smoke; tmux kill-session -t antty-smoke; rm -rf /tmp/antty-smoke-state
  ```

See `docs/` for installation, usage, and how-it-works details.
