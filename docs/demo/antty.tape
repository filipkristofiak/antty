# antty README demo. Re-record from the repo root (needs the MesloLGS Nerd Font Mono font):
#   cargo build --release --locked && DEMO_EXCLUDE='<regex>' vhs docs/demo/antty.tape
# Replays exactly the six published 2026-11-22 omp session groups; DEMO_EXCLUDE is an optional veto.
# Width 1400 gives a 150-column terminal; the Stats rail needs 140.
Output docs/demo/antty.gif

Set Shell "bash"
Set FontFamily "MesloLGS Nerd Font Mono"
Set FontSize 14
Set Width 1400
Set Height 760
Set Padding 12
Set Theme "Catppuccin Mocha"
Set TypingSpeed 90ms
Set Framerate 24
Set PlaybackSpeed 1.2
Set CursorBlink false
Env TZ "Europe/Prague"
Env NO_COLOR ""

Hide
Type@1ms `D=$(mktemp -d /tmp/antty-demo.XXXXXX) || exit 1; trap 'rm -rf "$D"' EXIT; mkdir -p "$D/claude" "$D/codex" "$D/state" || exit 1`
Enter
Type@1ms `src="$HOME/.omp/agent/sessions/-projects-tools-antty"; for suffix in 21-23-40-398Z_01a20524-b0ee-76af-bef6-278c0841dab4 21-24-47-131Z_01a20525-b59b-7272-a00f-8c659c0d6ffc 22-46-18-821Z_01a20570-59c5-710a-b9fa-7e26d7324aea 22-47-08-172Z_01a20571-1a8c-7085-b3ba-71b4d570a7db 22-56-25-590Z_01a20579-9bf6-73c9-bf3c-7d132e02c459 23-12-34-032Z_01a20588-62f0-704f-ba67-3b90b7c93226; do stem="2026-11-22T$suffix"; test -f "$src/$stem.jsonl" && DEMO_EXCLUDE="${DEMO_EXCLUDE:-}" docs/demo/copy-sessions.sh "$D/omp/p" "$src" "$stem" && test -f "$D/omp/p/$stem.jsonl" || { printf 'Required demo session missing or excluded: %s\n' "$stem" >&2; exit 1; }; done; set -- "$D"/omp/p/*.jsonl; test "$#" -eq 6 || exit 1; clear`
Enter
# Use a tracked-only checkout for the replay so Detail and FILES don't expose the operator's worktree.
# Rebase the archived main and retired queen paths only in the temporary transcript copies.
Type@1ms `git clone --quiet --shared --single-branch "$PWD" "$D/antty" && DEMO_PROJECT="$(cd "$D/antty" && pwd -P)" && export DEMO_PROJECT && find "$D/omp/p" -name '*.jsonl' -type f -exec perl -pi -e 's{\Q$ENV{HOME}/projects/tools/antty\E(?:-queen)?(?=[/"])}{$ENV{DEMO_PROJECT}}g' {} + || exit 1`
Enter
Type@1ms `./target/release/antty --project "$DEMO_PROJECT" --omp-dir "$D/omp" --claude-dir "$D/claude" --codex-dir "$D/codex" --state-dir "$D/state" --no-watch`
Enter
Wait+Screen@20s /Gantt Chart Timeline/
Sleep 1.5s
Show

# 1. One evening of overlapping sessions
Type "f"
Sleep 2s
Type "j"
Sleep 300ms
Type "j"
Sleep 300ms
Type "j"
Sleep 300ms
Sleep 500ms

# 2. Expand a session into its subagent lanes
Type "/Formi bundle"
Sleep 400ms
Enter
Sleep 700ms
Escape
Sleep 300ms
Space
Sleep 1.8s

# 3. Stats follows the selection; I ranks sessions, j moves the highlight, Enter jumps to that row
Sleep 1.5s
Type "j"
Sleep 900ms
Type "j"
Sleep 1.2s
Type "I"
Wait+Screen@10s /j\/k move · Enter go/
Sleep 1.8s
Type "j"
Sleep 700ms
Type "j"
Sleep 700ms
Type "j"
Sleep 1.4s
Enter
Wait+Screen@10s /i hide/
Sleep 1.5s

# 4. Context follows a file into Detail and full-screen Diff
Type "/app.rs"
Sleep 400ms
Enter
Sleep 600ms
Escape
Sleep 1.2s
Type "i"
Type ":context"
Enter
Wait+Screen@20s /Recent observations/
Sleep 2s
Enter
Sleep 2.2s
Enter
Sleep 3.2s
Type "q"
Sleep 400ms
Type "q"
Sleep 600ms
Type ":context"
Enter
Sleep 400ms

# 5. Action filter: only eval activity
Type "F"
Sleep 1s
Type "n"
Sleep 500ms
Space
Sleep 1.2s
Enter
Sleep 3s
Type "F"
Sleep 2.2s
Type "a"
Sleep 400ms
Enter
Sleep 800ms

# 6. Vim-style key help
Type "?"
Sleep 2.8s
Type "q"
Sleep 600ms

Hide
Type ":q"
Enter
Sleep 500ms
Type@1ms "exit"
Enter
Sleep 300ms
