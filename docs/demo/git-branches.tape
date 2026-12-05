# Re-record from the Git-branches worktree root with MesloLGS Nerd Font Mono installed:
#   rustup run stable cargo build --release --locked
#   rustup run stable cargo test --locked --test git_branches --no-run
#   vhs validate docs/demo/git-branches.tape
#   TMPDIR=/tmp vhs docs/demo/git-branches.tape
# The short TMPDIR keeps checkout paths on one line in Detail.
# Reject any render with a timed-out screen wait ("Pattern not found" in VHS output).
# Width 1400 gives a 150-column terminal; the Stats rail needs 140.
Output docs/demo/git-branches.gif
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
Type@1ms `unset TMUX; D=$(mktemp -d "${TMPDIR:-/tmp}/antty-git-demo.XXXXXX") || exit 1; t() { tmux -S "$D/tmux.sock" -f /dev/null "$@"; }; trap 't kill-server 2>/dev/null || :; rm -rf "$D"' EXIT`
Enter
Type@1ms `test -x "$PWD/target/release/antty" && ANTTY_HANDOFF_DIR="$D" rustup run stable cargo test --locked --test git_branches handoff_fixture -- --ignored --exact || exit 1`
Enter
Type@1ms `caption='1/5  :context follows the selection  ·  /auth.rs finds the file  ·  Enter opens Detail'; t new-session -d -s demo "$PWD/target/release/antty" --project "$D/repo" --omp-dir "$D/omp" --claude-dir "$D/claude" --codex-dir "$D/codex" --state-dir "$D/state" --no-watch \; set-option -g status-style 'fg=#cdd6f4,bg=#313244' \; set-option -g 'status-format[0]' "$caption" && t attach-session -t demo || exit 1`
Enter
Wait+Screen@20s /Extract auth/
Sleep 500ms
Show

# 1. Evidence: search and Detail are two separate Enter presses.
Sleep 2s
Type ":context"
Enter
Wait+Screen@20s /Select a file for context/
Sleep 1s
Type "/auth.rs"
Sleep 900ms
Enter
Wait+Screen@20s /Recent observations/
Sleep 1.8s
Enter
Wait+Screen@20s /09:30:00  \? unknown  you  fs modified/
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '1/5  G goes to the oldest event · k moves newer · a switch can leave no reliable baseline'`
Enter
Sleep 300ms
Show
Type "G"
Wait+Screen@20s /Unknown checkout context/
Sleep 2.4s
Type "k"
Wait+Screen@20s /Branch at event: main/
Sleep 2.6s
Type "k"
Wait+Screen@20s /10:21:04 file contents read/
Wait+Screen@20s /No reliable baseline/
Sleep 2.8s
Type "q"

# 2. Each visible branch lane has its own colour; ? on a lane row opens the Git legend at its heading.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '2/5  Each branch lane keeps its own colour  ·  ? on a lane explains its cells'`
Enter
Sleep 300ms
Show
Type "gg"
Sleep 400ms
Type "j"
Sleep 2.2s
Type "j"
Sleep 900ms
Type "k"
Sleep 600ms
Type "?"
Wait+Screen@20s /\[2 Git\]/
Wait+Screen@20s /│Lanes & worktrees  /
Sleep 2.8s
Type "q"
Sleep 400ms

# 3. A path can have scoped activity without being in the pinned tree.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '3/5  Scope filters events · tree picks files · the last change is highlighted'`
Enter
Sleep 300ms
Show
Type ":scope ref feat/auth"
Sleep 600ms
Enter
Wait+Screen@20s /scope repo feat\/auth/
Sleep 1.8s
Type ":tree ref main"
Sleep 600ms
Enter
Wait+Screen@20s /tree repo main @ [0-9a-f]{7} \[pinned\]/
Wait+Screen@20s /:scope all · :tree work reset/
Sleep 1.8s
Type "/index.rs"
Sleep 650ms
Enter
Wait+Screen@20s /index\.rs · (activity|act) only/
Sleep 2.6s
Type ":scope all"
Sleep 450ms
Enter
Sleep 350ms
Type ":tree work"
Sleep 450ms
Enter
Wait+Screen@20s /tree: working/
Sleep 450ms

# 4. The fixture has five comparison rows; the rename candidate is fifth.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '4/5  Git similarity is a candidate  ·  Recorded activity is separate evidence'`
Enter
Sleep 300ms
Show
Type ":compare ref:main ref:feat/auth"
Sleep 650ms
Enter
Wait+Screen@20s /rename\? 100%/
Sleep 2s
Type@200ms "gjjjj"
Sleep 500ms
Enter
Wait+Screen@20s /Git similarity 100%/
Wait+Screen@20s /Recorded tool move/
Wait+Screen@20s /No text changes/
Sleep 2.5s
Type "a"
Wait+Screen@20s /\[A\] 10:13:59 write/
Sleep 2.5s
Type@275ms "qqq"
Sleep 400ms
Type "/auth.rs"
Sleep 650ms
Enter
Sleep 650ms
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '4/5  Move links: recorded tool move vs Git candidate  ·  Tab focuses history'`
Enter
Sleep 300ms
Show
Type ":followmoves"
Sleep 650ms
Enter
Wait+Screen@20s /Git similarity 100% candidate/
Sleep 2.4s
Tab
Wait+Screen@20s /scroll history · Tab links/
Sleep 2s
Type "q"

# 5. Read the recorded bytes, then visit an uncertain checkout interval.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '5/5  Look back at 10:14 UTC  ·  e reads recorded content, not the live file'`
Enter
Sleep 300ms
Show
Type ":history at 2026-01-01T10:14:00Z"
Sleep 650ms
Enter
Wait+Screen@20s /Committed tree exact \| Uncommitted overlay partial/
Sleep 2.5s
Type "/auth.rs"
Sleep 650ms
Enter
Sleep 650ms
Type "e"
Wait+Screen@20s /main-edited/
Wait+Screen@20s /Recorded bytes · available/
Sleep 2.5s
Type "q"
Sleep 350ms
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '5/5  During the switch the tree is unavailable  ·  ? opens the history legend'`
Enter
Sleep 300ms
Show
Type ":history at 2026-01-01T10:20:30Z"
Sleep 650ms
Enter
Wait+Screen@20s /Committed tree unavailable/
Wait+Screen@20s /context uncertain \(checkout changing\)/
Sleep 2.6s
Type "?"
Wait+Screen@20s /gap · ≋ mixed/
Sleep 2.5s
Type "q"
Sleep 350ms
Type ":history off"
Sleep 650ms
Enter
Wait+Screen@20s /history off: live view restored/
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '5/5  History off  ·  Back to the live timeline'`
Enter
Sleep 300ms
Show
Sleep 2.3s

Hide
Type ":q"
Enter
Sleep 500ms
Type@1ms "exit"
Enter
Sleep 300ms
