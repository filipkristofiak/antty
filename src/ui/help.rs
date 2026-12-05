#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelpTab {
    Keys,
    Git,
    GitActions,
}

impl HelpTab {
    pub fn sections(self) -> antty::tui::HelpSections {
        match self {
            Self::Keys => KEYS,
            Self::Git => GIT,
            Self::GitActions => GIT_ACTIONS,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Keys => "Help · [1 Keys]  2 Git · Tab switches",
            Self::Git => "Help · 1 Keys  [2 Git] · Tab switches",
            Self::GitActions => "Help · Git actions · 1 Keys  2 Git",
        }
    }
}

static KEYS: antty::tui::HelpSections = &[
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
            ("c", "collapse idle stretches into ~ breaks on/off"),
            ("~", "collapsed idle break; h/l move across its three display columns"),
            ("file rows", "r read (filled cell, r cut out) · █ write"),
            ("Git symbols", "Press 2 in Help for the branch and worktree legend."),
            (
                "participant rows",
                "█ active, whatever the action; with F, only the chosen actions. Folded sessions: ▄/▆/█ for 1/2/3+ active sessions",
            ),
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
            ("zo/zc", "open/close dir/session; zc on a file or closed dir: its parent"),
            ("zO/zC", "open/close recursively"),
            ("zM/zR", "collapse/expand all dirs"),
            ("a", "auto-expand the focused session's files on/off"),
            ("T", "touched-only"),
            ("p", "fold older sessions into one row on/off; Enter on the fold row shows all"),
        ],
    ),
    (
        "Detail & diffs",
        &[
            ("Enter", "open Detail for the selected row"),
            (";", "open Git actions for the selected row or event (Normal, Detail, Diff)"),
            (
                "d",
                "compare the selected FILES file: its recorded changes, HEAD → work now, or the commits that change it",
            ),
            ("Enter (Detail)", "full-screen diff of selected event"),
            ("Ctrl-d/Ctrl-u (Detail)", "scroll the event text half a pane"),
            (
                "e",
                "open a live file in $EDITOR or the parent Neovim ($NVIM) from a file row, Detail or Diff; jump to a known changed line. Checkout paths with symlinks are refused",
            ),
            (
                "D",
                "diff of selected event in delta (Detail, Diff); needs delta on PATH and a known old side in the recorded context",
            ),
        ],
    ),
    (
        "Pickers & filters",
        &[("s", "session picker"), ("F", "action filter: show only chosen actions; script-files toggle")],
    ),
    (
        "Stats",
        &[
            ("i", "Stats panel hide/show (on by default; 140+ columns)"),
            (
                "I",
                "stats popup at any width; j/k move along Events by session and the KPIs follow the highlighted row; Enter selects that row in the tree, or unfolds ⋯ N older",
            ),
            ("v (Stats)", "visible time range (default) / all time"),
            (
                "Events by session",
                "one bar per timeline row; +N more (rail), ⋯ N older and sessions show the average per active session, then the total in parentheses",
            ),
        ],
    ),
    (
        "General",
        &[
            ("?", "open Keys at the top or contextual Help; Git actions opens its own Help tab"),
            ("Tab/Shift-Tab, 1/2", "switch between Keys and Git, or select either directly"),
            ("j/k, Ctrl-d/u, g/G", "scroll Help by line, half page, or to the top/bottom; wheel also scrolls"),
            ("q/?/Esc (Help)", "close Help and return to the view it was opened from"),
            (":q⏎, ZZ/ZQ", "quit"),
            ("Ctrl-C", "hint: quit with :q⏎"),
            ("Ctrl-z", "suspend to the shell; fg resumes"),
            (":/ line", "Ctrl-U clear · Ctrl-W delete word · ↑/↓ history"),
            ("q/Esc", "close overlay; Esc also cancels a count/prefix and clears the search"),
        ],
    ),
];

static GIT: antty::tui::HelpSections = &[
    (
        "Branch & file cells",
        &[
            (
                "underline",
                "Linked-worktree activity on a merged file row; the cell keeps r, █ or ≈. Not a branch switch.",
            ),
            ("r", "Read on the recorded branch: a filled cell with r cut out."),
            ("█", "Write on the recorded branch; a write takes precedence over a read in the same cell."),
            (
                "░",
                "Activity during a recorded branch switch. The bottom line shows the switch bounds, not an exact switch time.",
            ),
            ("▒", "Activity during a gap in checkout recording."),
            (
                "≈",
                "Read or write on a branch estimated from the checkout's HEAD reflog, from before antty recorded it. Recorded marks win in a shared cell.",
            ),
            (
                "?",
                "No local branch can be assigned: unknown or uncertain evidence, detached HEAD, another ref, or non-Git.",
            ),
            (
                "≋",
                "Mixed activity in one time column: different branches, checkouts or assignment states. Zoom in to inspect.",
            ),
        ],
    ),
    (
        "Lanes & worktrees",
        &[
            ("; Git actions", "review a branch, browse revisions, or act on recorded activity without typing commands"),
            (
                "━ <branch>",
                "Activity attributed to the named local branch, not commits or coverage. Enter lists its events, including any estimates.",
            ),
            (
                "≈ <branch>",
                "A lane with only reflog-estimated activity. :scope, baselines and Git actions use recorded activity only.",
            ),
            ("? Unassigned", "Activity without a named local branch."),
            ("b", "toggle branch lanes; with lanes off, file bars use participant colours and still show r for reads"),
            (
                "w",
                "switch merged/separate FILES views: merged lanes group by branch name; separate lanes qualify by checkout",
            ),
            ("Enter/Space/za", "on +N more, reveal overflow lanes; Space/za on BRANCHES toggles overflow"),
            ("zo/zc", "open/close overflow on BRANCHES; zo on +N more opens it"),
            ("on disk:", "checkouts that contain the file"),
            ("work:", "checkouts with visible activity"),
            (
                "bottom line",
                "main ⎇ linked: side means branch main, linked checkout side. A single event also shows time, action and author.",
            ),
        ],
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
            (":context", "Context panel on/off (off by default; 140+ columns)"),
            ("Space/Enter (:scope)", "expand a checkout or branch / apply"),
        ],
    ),
    (
        "Compare & moves",
        &[
            (
                "d (file row)",
                "compare one file without typing revisions: recorded changes, uncommitted HEAD → work now, commits from this checkout's HEAD (or pinned/recorded HEAD)",
            ),
            (
                "Enter/q (Compare file)",
                "inspect the selected list item / back one level; recorded patch: w wrap, D delta; Git result: also Tab patch/text, h/l side",
            ),
            (
                "1/2/3 (Compare file)",
                "switch answers: recorded changes, disk vs HEAD, commits; each keeps its place, and Git or the disk is read only when an answer first opens",
            ),
            (
                "strip (Compare file)",
                "the file's recorded activity in that checkout, in branch lane colours: ▲ selected · █ edit · ○ author unknown · ░ checkout switching · r read, counted only · + several records; dim on Git pages, gone there below 113 columns; Frozen while a patch is open, new records counted first in its legend",
            ),
            (
                ":compare <A> <B>",
                "pinned drift in the target checkout; each side ref:<revision> or work (bounded capture)",
            ),
            (
                "Enter (Compare)",
                "inspect both typed variants and the immutable patch; h/l side, Tab text/patch, w wrap, D delta",
            ),
            ("a (Compare)", "recorded activity on the selected paths: A, B or other (unmatched context)"),
            ("e (Compare/pair)", "comparison is read-only; Enter on a comparison row inspects the pair"),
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
            ("D (history)", "delta refuses events whose content was captured after the selected instant"),
            ("Enter (context lane)", "recorded intervals, transitions and gaps of the checkout"),
            (
                "context lane",
                "━ recorded · ░ checkout-state transition · ▒ gap · ≋ mixed · blank: nothing recorded; bounds, not exact switch times",
            ),
        ],
    ),
];

static GIT_ACTIONS: antty::tui::HelpSections = &[
    (
        "Git actions",
        &[
            (";", "open from Normal, Detail, or Diff; actions use the selected row or event"),
            ("j/k, ↓/↑, Wheel", "move the highlight in the action menu, graph, or chooser, not the timeline"),
            ("Enter", "open a choice or run/apply the displayed action; on More commits, load another page"),
            ("q/Esc", "back one page, or cancel from the action menu without applying changes"),
            ("?", "open this Help tab; close Help to resume the same draft"),
        ],
    ),
    (
        "Review branch changes",
        &[
            ("r / b", "choose the subject / base from known revisions; / filters the revision list"),
            ("m", "choose since branches diverged, compare both tips now, or compare uncommitted changes"),
            (
                "Since branches diverged",
                "FROM is the sole common base and TO is the subject; use explicit endpoints if there is no unique base",
            ),
            (
                "Uncommitted changes",
                "FROM is the selected checkout's pinned HEAD; work is captured only when you run Compare",
            ),
            (
                "f / t",
                "mark the highlighted revision FROM / TO; use Other revision to choose outside the displayed range",
            ),
            ("Enter compare", "compare the marked endpoints, not the highlighted commit"),
            (":", "edit the displayed command with full revision IDs; Esc cancels the prompt, not the draft"),
        ],
    ),
    (
        "Files & recorded activity",
        &[
            ("Browse files at a revision", "pick a commit to use for FILES; activity scope does not change"),
            ("Filter recorded activity", "apply a recorded scope, not a filter by commit ancestry"),
            (
                "Choose target checkout",
                "apply a new target for checkout-sensitive commands; this does not switch branches",
            ),
            (
                "View recorded history",
                "apply recorded history at the cursor, a selected timed event, or another recorded event",
            ),
            ("Compare this file", "same as d on a reviewable FILES row"),
            ("Open live file in editor", "opens the current working file, not its recorded contents"),
        ],
    ),
];
