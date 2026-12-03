# Re-record from the Git-branches worktree root with MesloLGS Nerd Font Mono installed:
#   rustup run stable cargo build --release --locked
#   rustup run stable cargo test --locked --test git_branches --no-run
#   vhs validate docs/demo/file-review.tape
#   TMPDIR=/tmp vhs docs/demo/file-review.tape
# Reject any render with a timed-out screen wait ("Pattern not found" in VHS output).
# Width 1400 gives a 150-column terminal; the Stats rail needs 140.
Output docs/demo/file-review.gif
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

# The EXIT trap owns only this fresh fixture and its isolated tmux server.
Hide
# Catppuccin Mocha uses the same pink for red and bright red; use its Peach for bright red.
Type@1ms `printf '\033]4;9;#fab387\007'`
Enter
Type@1ms `unset TMUX; D=$(mktemp -d "${TMPDIR:-/tmp}/antty-file-demo.XXXXXX") || exit 1; t() { tmux -S "$D/tmux.sock" -f /dev/null "$@"; }; trap 't kill-server 2>/dev/null || :; rm -rf "$D"' EXIT`
Enter
Type@1ms `test -x "$PWD/target/release/antty" && ANTTY_HANDOFF_DIR="$D" rustup run stable cargo test --locked --test git_branches handoff_fixture -- --ignored --exact || exit 1`
Enter
Type@1ms `caption='1/5  /auth.rs selects the file  ·  d compares it, no revision to type'; t new-session -d -s demo "$PWD/target/release/antty" --project "$D/repo" --omp-dir "$D/omp" --claude-dir "$D/claude" --codex-dir "$D/codex" --state-dir "$D/state" --no-watch \; set-option -g status-style 'fg=#cdd6f4,bg=#313244' \; set-option -g 'status-format[0]' "$caption" && t attach-session -t demo || exit 1`
Enter
Wait+Screen@20s /Extract auth/
Sleep 500ms
Show

# 1. Start from the file. A merged row present in two worktrees asks which checkout;
#    presence on disk is listed before recorded activity.
Sleep 1.5s
Type "/auth.rs"
Sleep 900ms
Enter
Wait+Screen@20s /Compare file \(d\)/
Sleep 2.2s
Type "d"
Wait+Screen@20s /Choose a checkout for src\/auth\.rs/
Sleep 2.6s
Enter
Wait+Screen@20s /Commits affecting this path/
Wait+Screen@20s /checkout repo · HEAD main @ [0-9a-f]{7}/
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '1/5  The header names the checkout and its HEAD  ·  the strip is this file’s recorded activity, in branch colours'`
Enter
Sleep 300ms
Show
Sleep 3.2s

# 2. Recorded edits are evidence from the sessions: one row per tool call, watcher records apart.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '2/5  Recorded changes  ·  one row per tool call  ·  watcher records counted apart'`
Enter
Sleep 300ms
Show
Enter
Wait+Screen@20s /2 tool calls · 2 watcher changes/
Wait+Screen@20s /move \+ write/
Sleep 3.2s
Enter
Wait+Screen@20s /mv-auth \(2 records\)/
Sleep 2.8s
Type "q"
Sleep 500ms
Type@300ms "jj"
Sleep 700ms
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '2/5  The patch is the event’s own  ·  date, harness, session and tool call'`
Enter
Sleep 300ms
Show
Enter
Wait+Screen@20s /\+main-edited/
Wait+Screen@20s /omp session Extract auth/
Wait+Screen@20s /tool call w-main/
Sleep 3.4s

# 3. Switch answers without losing the patch: 2 is the disk against HEAD, 1 is the patch again.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '3/5  2 switches to disk vs HEAD  ·  the answer first, recorded edits beside it'`
Enter
Sleep 300ms
Show
Type "2"
Wait+Screen@20s /No difference from HEAD in the file read at/
Wait+Screen@20s /Recorded edits \(all sessions\): 2 tool calls · 2 watcher changes/
Wait+Screen@20s /\[2 Disk vs HEAD · same/
Sleep 3.4s
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '3/5  1 returns to the patch where it was left  ·  the line under the strip shows every answer'`
Enter
Sleep 300ms
Show
Type "1"
Wait+Screen@20s /\[1 Recorded › 10:14:00 write\]/
Wait+Screen@20s /\+main-edited/
Sleep 3.2s

# 4. Commits reachable from this checkout's HEAD that change this exact path, as a third answer.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '4/5  3 opens commits reachable from HEAD  ·  exact path  ·  branch tips are refs, not authors'`
Enter
Sleep 300ms
Show
Type "3"
Wait+Screen@20s /reachable from HEAD main/
Wait+Screen@20s /tips of local branches: side, main/
Sleep 3s
Enter
Wait+Screen@20s /before root commit/
Wait+Screen@20s /\+main-baseline/
Wait+Screen@20s /Subject: A: auth in src · committed 2026-01-01/
Sleep 3s
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '4/5  Each answer keeps its place  ·  disk read once, at the time shown'`
Enter
Sleep 300ms
Show
Type "1"
Wait+Screen@20s /3 Commits › root [0-9a-f]{7}/
Wait+Screen@20s /\+main-edited/
Sleep 3.2s
Type@350ms "qqqq"
Wait+Screen@20s /Compare file \(d\)/
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '5/5  q backs out one level  ·  the file, scope and timeline are unchanged'`
Enter
Sleep 300ms
Show
Sleep 2.5s

Hide
Type ":q"
Enter
Sleep 500ms
Type@1ms "exit"
Enter
Sleep 300ms
