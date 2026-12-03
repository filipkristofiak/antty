#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmdKind {
    Command,
    Search,
}

impl CmdKind {
    pub fn prompt(self) -> char {
        match self {
            Self::Command => ':',
            Self::Search => '/',
        }
    }
}

pub struct CmdLine {
    pub kind: CmdKind,
    pub text: String,
    browse: Option<usize>,
    prefix: String,
}

pub const HISTORY_MAX: usize = 100;

impl CmdLine {
    pub fn new(kind: CmdKind) -> Self {
        Self { kind, text: String::new(), browse: None, prefix: String::new() }
    }

    pub fn push(&mut self, c: char) {
        self.text.push(c);
        self.browse = None;
    }

    pub fn backspace(&mut self) -> bool {
        self.browse = None;
        self.text.pop().is_some()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.browse = None;
    }

    pub fn delete_word(&mut self) {
        self.browse = None;
        self.text.truncate(self.text.trim_end_matches(char::is_whitespace).len());
        let Some(last) = self.text.chars().last() else { return };
        let keyword = last.is_alphanumeric() || last == '_';
        while self
            .text
            .chars()
            .last()
            .is_some_and(|c| !c.is_whitespace() && (c.is_alphanumeric() || c == '_') == keyword)
        {
            self.text.pop();
        }
    }

    pub fn older(&mut self, history: &[String]) {
        if self.browse.is_none() {
            self.prefix = self.text.clone();
        }
        let end = self.browse.unwrap_or(history.len());
        if let Some(idx) = (0..end).rev().find(|&i| history[i].starts_with(&self.prefix)) {
            self.text.clone_from(&history[idx]);
            self.browse = Some(idx);
        }
    }

    pub fn newer(&mut self, history: &[String]) {
        let Some(from) = self.browse else { return };
        if let Some(idx) = (from + 1..history.len()).find(|&i| history[i].starts_with(&self.prefix)) {
            self.text.clone_from(&history[idx]);
            self.browse = Some(idx);
        } else {
            self.text.clone_from(&self.prefix);
            self.browse = None;
        }
    }
}

pub fn record(history: &mut Vec<String>, entry: &str) {
    history.retain(|old| old != entry);
    history.push(entry.to_string());
    if history.len() > HISTORY_MAX {
        history.remove(0);
    }
}

/// `:scope` arguments; the bare command opens the picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeArg {
    Picker,
    All,
    Unknown,
    Outside,
    /// A full ref (`refs/heads/x`); a bare branch name is taken as `refs/heads/<name>`.
    Ref(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Quit,
    Scope(ScopeArg),
    /// Choose the checkout that `:scope ref`, `:tree` and later operations target.
    Checkout,
    TreeWork,
    TreeRef(String),
    Compare([crate::compare::EndpointSpec; 2]),
    FollowMoves,
    ToggleContextPanel,
    /// `:history` at the cursor, `:history at <RFC3339>`, or `:history off`.
    History(HistoryArg),
    /// Open the selected path's live regular file in the editor, explicitly.
    EditLive,
}

pub const SCOPE_USAGE: &str = "usage: :scope [all | unknown | outside | ref <ref>]";
pub const TREE_USAGE: &str = "usage: :tree work | ref <revision>";
pub const HISTORY_USAGE: &str = "usage: :history [off | at <RFC3339>], e.g. :history at 2026-01-01T10:14:00Z";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryArg {
    Cursor,
    At(crate::model::Ts),
    Off,
}

impl Command {
    /// Arguments are whitespace-separated: Git ref names cannot contain spaces.
    pub fn parse(line: &str) -> Result<Command, String> {
        let words: Vec<&str> = line.split_whitespace().collect();
        match words.as_slice() {
            ["q" | "q!" | "qa" | "qa!" | "quit"] => Ok(Command::Quit),
            ["scope"] => Ok(Command::Scope(ScopeArg::Picker)),
            ["scope", "all"] => Ok(Command::Scope(ScopeArg::All)),
            ["scope", "unknown"] => Ok(Command::Scope(ScopeArg::Unknown)),
            ["scope", "outside"] => Ok(Command::Scope(ScopeArg::Outside)),
            ["scope", "ref", name] => {
                let full = if name.starts_with("refs/") { (*name).to_owned() } else { format!("refs/heads/{name}") };
                Ok(Command::Scope(ScopeArg::Ref(full)))
            }
            ["scope", ..] => Err(SCOPE_USAGE.into()),
            ["checkout"] => Ok(Command::Checkout),
            ["checkout", ..] => Err("usage: :checkout (then choose in the list)".into()),
            ["tree", "work"] => Ok(Command::TreeWork),
            ["tree", "ref", revision] => Ok(Command::TreeRef((*revision).to_owned())),
            ["tree", ..] => Err(TREE_USAGE.into()),
            ["compare", a, b] => {
                Ok(Command::Compare([crate::compare::EndpointSpec::parse(a)?, crate::compare::EndpointSpec::parse(b)?]))
            }
            ["compare", ..] => Err(crate::compare::COMPARE_USAGE.into()),
            ["followmoves"] => Ok(Command::FollowMoves),
            ["followmoves", ..] => Err("usage: :followmoves from a file row or Detail".into()),
            ["context"] => Ok(Command::ToggleContextPanel),
            ["context", ..] => Err("usage: :context".into()),
            ["history"] => Ok(Command::History(HistoryArg::Cursor)),
            ["history", "off"] => Ok(Command::History(HistoryArg::Off)),
            ["history", "at", at] => chrono::DateTime::parse_from_rfc3339(at)
                .map(|at| Command::History(HistoryArg::At(at.with_timezone(&chrono::Utc))))
                .map_err(|_| HISTORY_USAGE.into()),
            ["history", ..] => Err(HISTORY_USAGE.into()),
            ["edit-live"] => Ok(Command::EditLive),
            [other, ..] => Err(format!("not an editor command: {other}")),
            [] => Err(String::new()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctrl_w_deletes_one_word_and_trailing_space() {
        for (input, expected) in [("foo bar  ", "foo "), ("a.b", "a."), ("", "")] {
            let mut line = CmdLine::new(CmdKind::Command);
            line.text = input.into();
            line.delete_word();
            assert_eq!(line.text, expected);
        }
    }

    #[test]
    fn history_browses_matching_prefix_and_restores_input() {
        let history = ["q", "qa", "x"].map(String::from);
        let mut line = CmdLine::new(CmdKind::Command);
        line.push('q');
        for expected in ["qa", "q", "q"] {
            line.older(&history);
            assert_eq!(line.text, expected);
        }
        line.newer(&history);
        assert_eq!(line.text, "qa");
        line.newer(&history);
        assert_eq!(line.text, "q");
        line.newer(&history);
        assert_eq!(line.text, "q");
    }

    #[test]
    fn history_deduplicates_and_caps_at_recent_entries() {
        let mut history = Vec::new();
        for i in 0..HISTORY_MAX + 1 {
            record(&mut history, &i.to_string());
        }
        assert_eq!(history.len(), HISTORY_MAX);
        assert_eq!(history.first().unwrap(), "1");
        record(&mut history, "1");
        assert_eq!(history.len(), HISTORY_MAX);
        assert_eq!(history.last().unwrap(), "1");
        assert_eq!(history.iter().filter(|entry| *entry == "1").count(), 1);
    }

    #[test]
    fn commands_parse_with_usage_for_incomplete_arguments() {
        assert_eq!(Command::parse("qa!"), Ok(Command::Quit));
        assert_eq!(Command::parse(" scope "), Ok(Command::Scope(ScopeArg::Picker)));
        assert_eq!(
            Command::parse("scope ref feat/auth"),
            Ok(Command::Scope(ScopeArg::Ref("refs/heads/feat/auth".into())))
        );
        assert_eq!(Command::parse("scope ref refs/tags/v1"), Ok(Command::Scope(ScopeArg::Ref("refs/tags/v1".into()))));
        assert_eq!(Command::parse("scope ref"), Err(SCOPE_USAGE.into()));
        assert_eq!(Command::parse("tree ref main"), Ok(Command::TreeRef("main".into())));
        assert_eq!(Command::parse("tree"), Err(TREE_USAGE.into()));
        assert_eq!(Command::parse("tree ref"), Err(TREE_USAGE.into()));
        assert_eq!(Command::parse("frob"), Err("not an editor command: frob".into()));
    }
}
