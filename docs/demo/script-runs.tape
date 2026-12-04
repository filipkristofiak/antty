# Re-record from the repository root with MesloLGS Nerd Font Mono installed:
#   rustup run stable cargo build --release --locked
#   rustup run stable cargo test --locked --test script_runs --no-run
#   vhs validate docs/demo/script-runs.tape
#   TMPDIR=/tmp vhs docs/demo/script-runs.tape
# Reject any render with a timed-out screen wait ("Pattern not found" in VHS output).
# Width 1400 gives a 150-column terminal; the Stats rail needs 140.
Output docs/demo/script-runs.gif
Require tmux
Require rustup

Set Shell "bash"
Set FontFamily "MesloLGS Nerd Font Mono"
Set FontSize 14
Set Width 1400
Set Height 760
Set Padding 12
Set Theme "Catppuccin Mocha"
Set TypingSpeed 65ms
Set Framerate 12
Set PlaybackSpeed 1.2
Set CursorBlink false
Env TZ "UTC"
Env NO_COLOR ""

# The EXIT trap owns only this fresh fixture and its isolated tmux server. The directory is
# canonicalized because the watcher journal names the session log by its canonical path.
Hide
# Catppuccin Mocha uses the same pink for red and bright red; use its Peach for bright red.
Type@1ms `printf '\033]4;9;#fab387\007'`
Enter
Type@1ms `unset TMUX; D=$(mktemp -d "${TMPDIR:-/tmp}/antty-script-demo.XXXXXX") && D=$(cd "$D" && pwd -P) || exit 1; t() { tmux -S "$D/tmux.sock" -f /dev/null "$@"; }; trap 't kill-server 2>/dev/null || :; rm -rf "$D"' EXIT`
Enter
Type@1ms `test -x "$PWD/target/release/antty" && ANTTY_SCRIPT_RUN_DIR="$D" rustup run stable cargo test --locked --test script_runs script_run_demo_fixture -- --ignored --exact || exit 1`
Enter
Type@1ms `caption='1/6  /gen.py finds the script  ·  Enter: each run sits beside the writes, with its outcome'; t new-session -d -s demo "$PWD/target/release/antty" --project "$D/repo" --omp-dir "$D/omp" --claude-dir "$D/claude" --codex-dir "$D/codex" --state-dir "$D/state" --no-watch \; set-option -g status-style 'fg=#cdd6f4,bg=#313244' \; set-option -g 'status-format[0]' "$caption" && t attach-session -t demo || exit 1`
Enter
Wait+Screen@20s /Report generator/
Sleep 500ms
Show

# 1. Runs are listed on the script's row, between the writes that produced each version.
Sleep 1.5s
Type "/gen.py"
Sleep 900ms
Enter
Wait+Screen@20s /Compare file \(d\)/
Sleep 1.2s
Enter
Wait+Screen@20s /10:01:40  script run  completed/
Wait+Screen@20s /10:01:00  script run  failed/
Sleep 3s

# 2. The first run: the revision written before it started, and the change its call made.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '2/6  G k: the first run  ·  last recorded revision before it started  ·  outcome and changes attributed to the call'`
Enter
Sleep 300ms
Show
Sleep 1s
Type "G"
Sleep 700ms
Type "k"
Wait+Screen@20s /Last recorded revision: 2026-01-01 10:00:05–10:00:06/
Wait+Screen@20s /Changes attributed to this call:/
Wait+Screen@20s /out\/report\.txt/
Sleep 4s

# 3. The retry after an edit: its own revision and outcome; nothing borrowed from the first run.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '3/6  k k: the retry after an edit  ·  its own revision, a failed attempt, effects unknown  ·  nothing borrowed'`
Enter
Sleep 300ms
Show
Sleep 800ms
Type@400ms "kk"
Wait+Screen@20s /Outcome: tool reported failure/
Wait+Screen@20s /not defined yet/
Wait+Screen@20s /No captured effects; effects unknown/
Sleep 4s

# 4. A heredoc rewrite is parsed intent, not captured bytes: the revision stays unknown.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '4/6  k k: after a heredoc rewrite  ·  parsed intent, not captured bytes  ·  no older version substituted'`
Enter
Sleep 300ms
Show
Sleep 800ms
Type@400ms "kk"
Wait+Screen@20s /Revision unknown: an earlier shell command proposed a write/
Sleep 4s

# 5. From the caller: every run the session made, each with its outcome and script.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '5/6  The session row lists its runs  ·  outcome and script on each, newest first'`
Enter
Sleep 300ms
Show
Sleep 800ms
Type "q"
Sleep 600ms
Type "/Report gen"
Sleep 900ms
Enter
Sleep 700ms
Enter
Wait+Screen@20s /script run  failed  gen\.py/
Wait+Screen@20s /script run  completed  gen\.py/
Sleep 3.5s

# 6. The other direction: the change the first run made names that run.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '6/6  The changed file links back to the script call that made it'`
Enter
Sleep 300ms
Show
Sleep 800ms
Type "q"
Sleep 600ms
Type "/report.txt"
Sleep 900ms
Enter
# The search wraps past the bottom; its notice replaces the row hint until the next key.
Wait+Screen@20s /continuing at TOP|Compare file \(d\)/
Sleep 1s
Enter
Wait+Screen@20s /Attributed to script call: scripts\/gen\.py · agent · 2026-01-01 10:00:20/
Wait+Screen@20s /\+rows: 3/
Sleep 4.5s

Hide
Type "q"
Type ":q"
Enter
Sleep 500ms
Type@1ms "exit"
Enter
Sleep 300ms
