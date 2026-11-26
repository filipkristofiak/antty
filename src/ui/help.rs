pub const SECTIONS: antty::tui::HelpSections = &[
    (
        "Rows",
        &[
            ("[count]", "repeat: 5j 10l 2H 3n 2} 3Ctrl-e …"),
            ("j/k, ↓/↑", "row down/up"),
            ("gg/G", "first/last row; [count]: row N"),
            ("{/}", "prev/next section header"),
            ("Ctrl-d/Ctrl-u", "half page down/up; [count]: N rows"),
            ("Ctrl-f/Ctrl-b", "page down/up"),
            ("Ctrl-e/Ctrl-y", "scroll rows down/up by one"),
            ("Wheel", "scroll hovered viewport by 3 rows; keep selection"),
            ("zz/zt/zb", "selected row to middle/top/bottom"),
        ],
    ),
    (
        "Timeline",
        &[
            ("h/l, ←/→", "time cursor ±1 column"),
            ("0/$", "time cursor to view start / now"),
            ("H/L", "pan by half the pane width"),
            ("+/-", "zoom in/out"),
            ("t", "cursor to now, pinned near the right edge"),
            ("f", "fit all activity, latest near the right edge"),
            ("c", "collapse idle stretches into ' ~ ' breaks on/off"),
        ],
    ),
    (
        "Search",
        &[
            ("/", "search row names (smartcase); Enter jumps to the next match"),
            ("n/N", "next/prev search match; no search: next/prev activity on the row"),
        ],
    ),
    (
        "Tree",
        &[
            ("Space/za", "toggle dir/session; on a file: collapse its dir"),
            ("zo/zc", "open/close; zc on a file or closed dir: its parent"),
            ("zO/zC", "open/close recursively"),
            ("zM/zR", "collapse/expand all dirs"),
            ("a", "auto-expand the focused session's files on/off"),
            ("T", "touched-only"),
            ("p", "fold older sessions into one row on/off; Enter on the fold row shows all"),
            ("w", "worktrees: merged/separate FILES view"),
        ],
    ),
    (
        "Detail & diffs",
        &[
            ("Enter", "open Detail for the selected row"),
            ("Enter (Detail)", "full-screen diff of selected event"),
            ("Ctrl-d/Ctrl-u (Detail)", "scroll the event text half a pane"),
            ("e", "open file in $EDITOR, or the parent Neovim when $NVIM is set (file rows, Detail, Diff); read-only in history and linked activity, where :edit-live opens the live file"),
            ("D", "diff of selected event in delta (Detail, Diff); needs delta on PATH; offered only when the event has a known old side in its recorded context"),
        ],
    ),
    (
        "Pickers & filters",
        &[("s", "session picker"), ("F", "action filter: show only chosen actions; script-files toggle")],
    ),
    (
        "Branches & tree source",
        &[
            (":scope", "choose recorded activity: checkout, branch, interval, outside, unknown"),
            (":scope all | unknown | outside", "all activity / unknown or uncertain context / the rest"),
            (":scope ref <branch>", "activity recorded on that branch of the target checkout"),
            (":checkout", "choose the target checkout for :scope ref and :tree"),
            (":tree ref <revision>", "FILES shape from a committed tree; activity stays as scoped"),
            (":tree work", "FILES shape from the working tree again"),
            ("e (pinned tree)", "read-only committed content; never opens an editor"),
            (":edit-live", "open the live file of the selected row or viewer (no line jump)"),
            (":context", "selection context panel on/off (110+ columns)"),
            ("Space/Enter (:scope)", "expand a checkout or branch / apply"),
        ],
    ),
    (
        "Compare & moves",
        &[
            (":compare <A> <B>", "pinned drift in the target checkout; each side ref:<revision> or work (bounded capture)"),
            ("Enter (Compare)", "inspect both typed variants and the immutable patch; h/l side, Tab text/patch, D delta"),
            ("a (Compare)", "recorded activity on the selected paths: A, B or other (unmatched context)"),
            ("a → Detail", "linked activity is read-only: e refuses; :edit-live opens the live file"),
            (":followmoves", "move links of the selected file: tool moves, paired renames, Git candidates"),
            ("Enter/Backspace (moves)", "follow the chosen link / undo the last edge; Tab history"),
        ],
    ),
    (
        "History",
        &[
            (":history", "the target checkout's recorded state at the cursor time; h/l move the instant"),
            (":history at <RFC3339>", "the recorded state at an exact instant, e.g. 2026-01-01T10:14:00Z"),
            (":history off", "back to the live view, previous tree source and idle breaks"),
            ("0/$, t (history)", "move the instant like the cursor; $ and t go to now"),
            ("e (history)", "read-only recorded content at the instant (tree, Detail, Diff)"),
            ("Enter (context lane)", "recorded intervals, transitions and gaps of the checkout"),
            ("context lane", "━ recorded interval (one colour each) · ░ checkout changing or coverage gap · blank: nothing recorded; bounds, not exact switch times"),
        ],
    ),
    (
        "Stats",
        &[
            ("i", "stats panel on/off: tool calls and totals, selection vs all"),
            ("I", "stats popup; j/k move the selection underneath"),
            ("v (Stats)", "count only the Gantt's visible time range on/off"),
        ],
    ),
    (
        "General",
        &[
            ("?", "help opens at the section for the current view; closing returns there. In help: j/k, Ctrl-d/Ctrl-u, g/G scroll"),
            (":q⏎, ZZ/ZQ", "quit"),
            ("Ctrl-C", "hint: quit with :q⏎"),
            ("Ctrl-z", "suspend to the shell; fg resumes"),
            (":/ line", "Ctrl-U clear · Ctrl-W delete word · ↑/↓ history"),
            ("q/Esc", "close overlay; Esc also cancels a count/prefix and clears the search"),
        ],
    ),
];
