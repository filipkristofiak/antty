# Re-record from the repository root with MesloLGS Nerd Font Mono installed:
#   rustup run stable cargo build --release --locked
#   rustup run stable cargo test --locked --test git_branches --no-run
#   vhs validate docs/demo/git-actions.tape
#   TMPDIR=/tmp vhs docs/demo/git-actions.tape
# Reject any render with a timed-out screen wait ("Pattern not found" in VHS output).
# Width 1400 gives a 150-column terminal; the Stats rail needs 140.
Output docs/demo/git-actions.gif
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
Type@1ms `unset TMUX; D=$(mktemp -d "${TMPDIR:-/tmp}/antty-actions-demo.XXXXXX") || exit 1; t() { tmux -S "$D/tmux.sock" -f /dev/null "$@"; }; trap 't kill-server 2>/dev/null || :; rm -rf "$D"' EXIT`
Enter
Type@1ms `test -x "$PWD/target/release/antty" && ANTTY_HANDOFF_DIR="$D" rustup run stable cargo test --locked --test git_branches handoff_fixture -- --ignored --exact || exit 1`
Enter
Type@1ms `caption='1/5  Select the session  ·  ; opens Git actions for it'; t new-session -d -s demo "$PWD/target/release/antty" --project "$D/repo" --omp-dir "$D/omp" --claude-dir "$D/claude" --codex-dir "$D/codex" --state-dir "$D/state" --no-watch \; set-option -g status-style 'fg=#cdd6f4,bg=#313244' \; set-option -g 'status-format[0]' "$caption" && t attach-session -t demo || exit 1`
Enter
Wait+Screen@20s /Extract auth/
Sleep 500ms
Show

# 1. Start from the session: the launcher offers actions for it, nothing to type.
Sleep 1.5s
Type "/Extract auth"
Sleep 800ms
Enter
Sleep 1.2s
Type ";"
Wait+Screen@20s /▸ Review branch changes…/
Sleep 2.6s

# 2. The session was recorded on two branches: newest evidence first.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '2/5  Recorded branches for this session, newest first  ·  no guessing from names'`
Enter
Sleep 300ms
Show
Enter
Wait+Screen@20s /Observed checkout \/ branch/
Wait+Screen@20s /▸ repo · feat\/auth/
Sleep 3s

# 3. The graph: ancestry from parent links, base with its reason, FROM/TO marks.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '3/5  Commit graph  ·  base and its reason  ·  FROM/TO pinned to commit IDs'`
Enter
Sleep 300ms
Show
Enter
Wait+Screen@20s /TO > B: extract auth package/
Wait+Screen@20s /FROM: common base @ [0-9a-f]{7}/
Wait+Screen@20s /TO: [^│\r\n]+ · r subject +│/
Wait+Screen@20s /suggested by name/
Sleep 3.4s
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '3/5  t pins TO · m restores the comparison question'`
Enter
Sleep 300ms
Show
Type "m"
Wait+Screen@20s /Since the branches diverged · applied/
Sleep 1.5s
Escape
Down
Type "t"
Wait+Screen@20s /TO: A: auth in src @ [0-9a-f]{7}/
Wait+Screen@20s /Custom endpoints · m resets to a question/
Sleep 2s
Type "m"
Wait+Screen@20s /Custom endpoints apply; choosing a question resets them/
Sleep 1.5s
Enter
Wait+Screen@20s /TO > B: extract auth package/
Sleep 1.5s
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '3/5  : shows the exact command, full IDs, bound to this checkout  ·  Esc returns'`
Enter
Sleep 300ms
Show
Type ":"
Wait+Screen@20s /\[repo\] :/
Sleep 3s
Escape
Sleep 700ms

# 4. Enter runs the displayed pair through the native Compare view.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '4/5  Enter compares FROM → TO  ·  same Compare view, labelled endpoints'`
Enter
Sleep 300ms
Show
Enter
Wait+Screen@20s /rename\? 100%/
Wait+Screen@20s /common base @ [0-9a-f]{7}/
Sleep 3.4s
Type "q"
Sleep 600ms

# 5. From one recorded event, open history at its exact time, then return.
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '5/5  On an event in Detail, ; offers history at that event'`
Enter
Sleep 300ms
Show
Type@250ms "kkkkk"
Sleep 500ms
Enter
Wait+Screen@20s /Detail/
Sleep 800ms
Type@300ms "gjj"
Wait+Screen@20s /10:26:59 → 10:27:00/
Sleep 1.8s
Type ";"
Wait+Screen@20s /▸ View recorded history…/
Sleep 1.6s
Enter
Wait+Screen@20s /▸ At selected event/
Sleep 2.4s
Enter
Wait+Screen@20s /observed feat\/auth · HEAD/
Wait+Screen@20s /Committed tree exact/
Sleep 3.2s
Hide
Ctrl+b
Type ":"
Type@1ms `set-option -g 'status-format[0]' '5/5  Return to live timeline from the same launcher'`
Enter
Sleep 300ms
Show
Type ";"
Wait+Screen@20s /Return to live timeline/
Sleep 800ms
Type "G"
Sleep 1.2s
Enter
Wait+Screen@20s /history off: live view restored/
Sleep 2.4s

Hide
Type ":q"
Enter
Sleep 500ms
Type@1ms "exit"
Enter
Sleep 300ms
