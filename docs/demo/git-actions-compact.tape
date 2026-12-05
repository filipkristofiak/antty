# Re-record from the repository root with MesloLGS Nerd Font Mono installed:
#   rustup run stable cargo build --release --locked
#   rustup run stable cargo test --locked --test git_branches --no-run
#   vhs validate docs/demo/git-actions-compact.tape
#   TMPDIR=/tmp vhs docs/demo/git-actions-compact.tape
# Reject any render with a timed-out screen wait ("Pattern not found" in VHS output).
Output docs/demo/git-actions-compact.gif
Require tmux
Require rustup

Set Shell "bash"
Set FontFamily "MesloLGS Nerd Font Mono"
Set FontSize 14
Set Width 600
Set Height 430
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
Type@1ms `unset TMUX; D=$(mktemp -d "${TMPDIR:-/tmp}/antty-actions-compact-demo.XXXXXX") || exit 1; t() { tmux -S "$D/tmux.sock" -f /dev/null "$@"; }; trap 't kill-server 2>/dev/null || :; rm -rf "$D"' EXIT`
Enter
Type@1ms `test -x "$PWD/target/release/antty" && ANTTY_HANDOFF_DIR="$D" rustup run stable cargo test --locked --test git_branches handoff_fixture -- --ignored --exact || exit 1`
Enter
Type@1ms `git -C "$D/repo" branch review/customer-authentication/rollout-validation/regional-deployment-east refs/heads/feat/auth && git -C "$D/repo" branch review/customer-authentication/rollout-validation/regional-deployment-west refs/heads/feat/auth || exit 1`
Enter
Type@1ms `caption='60 columns  ·  b opens the base picker'; t new-session -d -s demo "$PWD/target/release/antty" --project "$D/repo" --omp-dir "$D/omp" --claude-dir "$D/claude" --codex-dir "$D/codex" --state-dir "$D/state" --no-watch \; set-option -g status-style 'fg=#cdd6f4,bg=#313244' \; set-option -g 'status-format[0]' "$caption" \; set-option -w -t demo: window-size manual \; resize-window -t demo: -x 60 -y 20 && test "$(t display-message -p -t demo '#{pane_width}')" = 60 && t attach-session -t demo || exit 1`
Enter
Wait+Screen@20s /Extract auth/
Type "/Extract auth"
Enter
Sleep 500ms
Type ";"
Wait+Screen@20s /▸ Review branch changes…/
Enter
Wait+Screen@20s /Observed checkout \/ branch/
Wait+Screen@20s /▸ repo · feat\/auth/
Enter
Wait+Screen@20s /m mode · : edit · Esc back/
Show
Sleep 1.4s

Type "b"
Wait+Screen@20s /Choose base revision/
Sleep 700ms
Type "/review/customer"
Wait+Screen@20s /Enter finish · Esc stop/
# Enter finishes editing the filter; it does not apply the highlighted revision.
Enter
Wait+Screen@20s /\/ filter · Esc back/
Wait+Screen@20s /[0-9a-f]{7} +review\/customer[^ ]*…[^ ]*east/
Wait+Screen@20s /[0-9a-f]{7} +review\/customer[^ ]*…[^ ]*west/
Wait+Screen@20s /east @ [0-9a-f]{7}/
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' 'Same commit, two branch names'`
Enter
Sleep 300ms
Show
Sleep 2.4s

Down
Wait+Screen@20s /west @ [0-9a-f]{7}/
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' 'Check the highlighted ref before applying'`
Enter
Sleep 300ms
Show
Sleep 2.4s

Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' 'Esc returns without changing the base'`
Enter
Sleep 300ms
Show
Escape
Wait+Screen@20s /m mode · : edit · Esc back/
Sleep 1.3s

Hide
Escape
Escape
Escape
Type ":q"
Enter
Sleep 500ms
Type@1ms "exit"
Enter
Sleep 300ms
