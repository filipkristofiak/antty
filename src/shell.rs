//! Shell-command intent, not observed filesystem changes.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::context::ContentFacts;
use crate::model::{EventDetail, Model, Scope, TouchKind, TouchSource};
use crate::moves::FileTarget;
use crate::parse::{
    TranscriptOp, full_text, invocation_cwd, lexical_clean, locate, locate_literal, session_cell_name, write_detail,
};
use crate::script_runs::{RunOutcome, ScriptRun};

#[derive(Default)]
pub(crate) struct Command {
    pub(crate) words: Vec<String>,
    /// Parallel to `words`: true if a quote or backslash escape was used.
    pub(crate) quoted: Vec<bool>,
    /// Bodies in declaration order, with a newline after every line.
    pub(crate) heredocs: Vec<String>,
    // Backticks separate commands for remote inference, but a word interrupted
    // by one is not a complete path for local inference.
    cut_at_backtick: bool,
}

struct Delimiter {
    text: String,
    strip_tabs: bool,
}

#[derive(Default)]
struct Tokenizer {
    command: Command,
    delimiters: Vec<Delimiter>,
    word: String,
    started: bool,
    quoted: bool,
    delimiter: Option<bool>,
}

impl Tokenizer {
    fn finish_word(&mut self) {
        if !std::mem::take(&mut self.started) {
            return;
        }
        let text = std::mem::take(&mut self.word);
        let quoted = std::mem::take(&mut self.quoted);
        if let Some(strip_tabs) = self.delimiter.take() {
            self.delimiters.push(Delimiter { text, strip_tabs });
        } else {
            self.command.words.push(text);
            self.command.quoted.push(quoted);
        }
    }

    fn finish_command(&mut self, line: &mut Vec<(Command, Vec<Delimiter>)>) {
        self.finish_word();
        self.delimiter = None;
        if !self.command.words.is_empty() || !self.delimiters.is_empty() {
            line.push((std::mem::take(&mut self.command), std::mem::take(&mut self.delimiters)));
        }
    }
}

fn heredoc_body(chars: &mut impl Iterator<Item = char>, delimiter: Delimiter) -> String {
    let mut body = String::new();
    let mut line = String::new();
    loop {
        let mut ended = false;
        for ch in chars.by_ref() {
            if ch == '\n' {
                ended = true;
                break;
            }
            line.push(ch);
        }
        if line.trim() == delimiter.text || (!ended && line.is_empty()) {
            break;
        }
        body.push_str(if delimiter.strip_tabs { line.trim_start_matches('\t') } else { &line });
        body.push('\n');
        if !ended {
            break;
        }
        line.clear();
    }
    body
}

pub(crate) fn commands(script: &str) -> Vec<Command> {
    let mut chars = script.chars().peekable();
    let mut lexer = Tokenizer::default();
    let mut quote = None;
    let mut line = Vec::new();
    let mut result = Vec::new();
    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    lexer.word.push(ch);
                }
                continue;
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    match chars.peek().copied() {
                        Some('"' | '\\' | '$' | '`') => lexer.word.push(chars.next().unwrap()),
                        Some('\n') => {
                            chars.next();
                        }
                        _ => lexer.word.push(ch),
                    }
                } else {
                    lexer.word.push(ch);
                }
                continue;
            }
            _ => {}
        }
        match ch {
            '\'' | '"' => {
                lexer.started = true;
                lexer.quoted = true;
                quote = Some(ch);
            }
            '\\' => {
                if let Some(next) = chars.next()
                    && next != '\n'
                {
                    lexer.started = true;
                    lexer.quoted = true;
                    lexer.word.push(next);
                }
            }
            '<' if !lexer.started && lexer.delimiter.is_none() && chars.next_if_eq(&'<').is_some() => {
                if chars.next_if_eq(&'<').is_some() {
                    lexer.command.words.push("<<<".into());
                    lexer.command.quoted.push(false);
                } else {
                    lexer.delimiter = Some(chars.next_if_eq(&'-').is_some());
                }
            }
            '#' if !lexer.started => {
                while chars.peek().is_some_and(|c| *c != '\n') {
                    chars.next();
                }
            }
            '|' if !lexer.quoted && lexer.delimiter.is_none() && lexer.word.strip_suffix('>').is_some_and(is_fd) => {
                lexer.word.push(ch);
            }
            '\n' | ';' | '&' | '|' | '(' | ')' | '`' => {
                lexer.command.cut_at_backtick = ch == '`' && lexer.started && lexer.delimiter.is_none();
                lexer.finish_command(&mut line);
                if ch == '\n' {
                    result.extend(line.drain(..).map(|(mut command, delimiters)| {
                        command.heredocs = delimiters.into_iter().map(|d| heredoc_body(&mut chars, d)).collect();
                        command
                    }));
                }
            }
            c if c.is_whitespace() => lexer.finish_word(),
            _ => {
                lexer.started = true;
                lexer.word.push(ch);
            }
        }
    }
    lexer.finish_command(&mut line);
    result.extend(line.into_iter().map(|(mut command, delimiters)| {
        command.heredocs = vec![String::new(); delimiters.len()];
        command
    }));
    result
}

fn is_fd(word: &str) -> bool {
    word.bytes().all(|b| b.is_ascii_digit())
}

fn name_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn name_char(b: u8) -> bool {
    name_start(b) || b.is_ascii_digit()
}

fn is_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(name_start) && bytes.all(name_char)
}

pub(crate) fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| is_name(name))
}

pub(crate) fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

pub(crate) fn unwrap_prefixes(mut words: &[String]) -> &[String] {
    loop {
        let Some(first) = words.first() else { return words };
        if assignment(first) {
            words = &words[1..];
            continue;
        }
        match basename(first) {
            "nohup" | "time" | "command" | "exec" => words = &words[1..],
            "sudo" | "env" | "timeout" => {
                let wrapper = basename(first);
                words = &words[1..];
                while let Some(flag) = words.first().filter(|s| s.starts_with('-')) {
                    let takes_arg = wrapper == "sudo" && matches!(flag.as_str(), "-u" | "-g");
                    let end_options = flag == "--";
                    words = &words[1..];
                    if takes_arg && !words.is_empty() {
                        words = &words[1..];
                    }
                    if end_options {
                        break;
                    }
                }
                if wrapper == "env" {
                    while words.first().is_some_and(|s| assignment(s)) {
                        words = &words[1..];
                    }
                } else if wrapper == "timeout" && !words.is_empty() {
                    words = &words[1..];
                }
            }
            _ => return words,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Effect {
    Write { target: String, cwd: PathBuf, content: Option<String>, append: bool },
    Inline { ext: &'static str, body: String },
}

struct State {
    cwd: PathBuf,
    vars: HashMap<String, String>,
    found: Vec<Effect>,
}

impl State {
    fn expand(&self, word: &str) -> Option<String> {
        let mut tail = word;
        let mut expanded = String::with_capacity(word.len());
        while let Some((literal, rest)) = tail.split_once('$') {
            expanded.push_str(literal);
            let (name, rest) = if let Some(braced) = rest.strip_prefix('{') {
                braced.split_once('}')?
            } else {
                let len = rest.bytes().take_while(|&b| name_char(b)).count();
                rest.split_at(len)
            };
            if !is_name(name) {
                return None;
            }
            if let Some(value) = self.vars.get(name) {
                expanded.push_str(value);
            } else if name == "HOME" {
                if tail.len() == word.len() && literal.is_empty() {
                    expanded.push('~');
                } else {
                    expanded.push_str(&std::env::var("HOME").ok()?);
                }
            } else {
                return None;
            }
            tail = rest;
        }
        expanded.push_str(tail);
        (!expanded.contains(['`', '*', '?', '['])).then_some(expanded)
    }

    fn target(&self, word: &str) -> Option<String> {
        let target = self.expand(word)?;
        (!target.is_empty() && !target.starts_with("/dev/")).then_some(target)
    }

    fn write(&mut self, target: String, content: Option<String>, append: bool) {
        self.found.push(Effect::Write { target, cwd: self.cwd.clone(), content, append });
    }

    fn cd(&mut self, dir: &str) {
        let Some(dir) = self.expand(dir).filter(|dir| !dir.is_empty() && dir != "-") else { return };
        self.cwd = if let Some(rest) = dir.strip_prefix("~/").or_else(|| (dir == "~").then_some("")) {
            let Some(home) = std::env::var_os("HOME") else { return };
            Path::new(&home).join(rest)
        } else if Path::new(&dir).is_absolute() {
            dir.into()
        } else {
            self.cwd.join(dir)
        };
    }
}

pub(crate) fn effects(script: &str, cwd: &Path, assigns: &[(String, String)]) -> Vec<Effect> {
    let mut state = State { cwd: cwd.into(), vars: assigns.iter().cloned().collect(), found: Vec::new() };
    walk(script, &mut state, 0);
    state.found
}

struct Redirect {
    target: String,
    stdout: bool,
    append: bool,
}

// Parse only a standalone operator or an operator at the start of a word (after an optional fd).
fn output_redirect(word: &str) -> Option<(&str, &str, bool)> {
    let (fd, rest) = word.split_at(word.bytes().take_while(u8::is_ascii_digit).count());
    let rest = rest.strip_prefix('>')?;
    if let Some(target) = rest.strip_prefix('>') {
        Some((fd, target, true))
    } else {
        Some((fd, rest.strip_prefix('|').unwrap_or(rest), false))
    }
}

fn split_redirects(command: Command, state: &State) -> (Vec<String>, Vec<Redirect>, Option<String>) {
    let Command { words, quoted, mut heredocs, cut_at_backtick } = command;
    let last = words.len().saturating_sub(1);
    let mut words = words.into_iter().zip(quoted).enumerate();
    let mut args = Vec::new();
    let mut redirects = Vec::new();
    while let Some((i, (mut word, quoted))) = words.next() {
        if !quoted {
            if let Some((fd, target, append)) = output_redirect(&word) {
                let attached;
                let (i, target) = if target.is_empty() {
                    let Some((i, (next, _))) = words.next() else { continue };
                    attached = next;
                    (i, attached.as_str())
                } else {
                    (i, target)
                };
                if !(cut_at_backtick && i == last)
                    && !target.starts_with('&')
                    && let Some(target) = state.target(target)
                {
                    redirects.push(Redirect {
                        target,
                        stdout: fd.is_empty() || fd.trim_start_matches('0') == "1",
                        append,
                    });
                }
                continue;
            }
            if word.starts_with('<') {
                if matches!(word.as_str(), "<" | "<<<") {
                    words.next();
                }
                continue;
            }
        }
        if cut_at_backtick && i == last {
            word.push('`');
        }
        args.push(word);
    }
    (args, redirects, heredocs.pop())
}

fn positional(args: &[String]) -> Option<&str> {
    args.iter().map(String::as_str).find(|arg| *arg == "-" || !arg.starts_with('-'))
}

const SHELL_EVAL: &[&str] = &["-c", "-lc", "-ic"];

fn inline_ext(mut args: &[String]) -> Option<&'static str> {
    const UV_VALUE: &[&str] = &[
        "--with",
        "--with-requirements",
        "--python",
        "-p",
        "--project",
        "--directory",
        "--extra",
        "--group",
        "--package",
        "--env-file",
        "--index",
        "--index-url",
    ];
    if args.get(1).is_some_and(|arg| arg == "run") {
        match basename(&args[0]) {
            "uv" => {
                args = &args[2..];
                while let Some((flag, rest)) = args.split_first().filter(|(flag, _)| flag.starts_with('-')) {
                    args = rest;
                    if flag == "--" {
                        break;
                    }
                    if UV_VALUE.contains(&flag.as_str()) {
                        args = args.get(1..)?;
                    }
                }
            }
            "poetry" | "pipenv" => args = &args[2..],
            _ => {}
        }
    }
    let (program, args) = args.split_first()?;
    let (ext, eval): (_, &[&str]) = match basename(program) {
        name if name.starts_with("python") || name.starts_with("pypy") => ("py", &["-c", "-m"]),
        "node" | "bun" => ("js", &["-e", "-p", "--eval", "--print"]),
        "ruby" => ("rb", &["-e"]),
        "perl" => ("pl", &["-e", "-E"]),
        "bash" | "sh" | "zsh" => ("sh", SHELL_EVAL),
        "deno" if args.first().is_some_and(|arg| arg == "run") => {
            return (positional(&args[1..]) == Some("-")).then_some("ts");
        }
        _ => return None,
    };
    (matches!(positional(args), None | Some("-")) && !args.iter().any(|arg| eval.contains(&arg.as_str())))
        .then_some(ext)
}

fn walk(script: &str, state: &mut State, depth: usize) {
    for command in commands(script) {
        if !command.cut_at_backtick && command.words.iter().all(|word| assignment(word)) {
            for word in command.words {
                let (name, value) = word.split_once('=').unwrap();
                if !value.contains(['$', '`']) {
                    state.vars.insert(name.into(), value.into());
                }
            }
            continue;
        }
        let (args, redirects, mut body) = split_redirects(command, state);
        let args = unwrap_prefixes(&args);
        let program = args.first().map_or("", |s| basename(s));
        let operands = args.get(1..).unwrap_or_default();
        if body.is_some()
            && let Some(ext) = inline_ext(args)
        {
            state.found.push(Effect::Inline { ext, body: body.take().unwrap() });
        }
        if program == "tee" {
            let append = operands.iter().any(|arg| {
                arg == "--append" || arg.strip_prefix('-').is_some_and(|s| !s.starts_with('-') && s.contains('a'))
            });
            for arg in operands.iter().filter(|arg| !arg.starts_with('-')) {
                if let Some(target) = state.target(arg) {
                    state.write(target, body.clone(), append);
                }
            }
        }
        if program != "tee" && !(program == "cat" && operands.iter().all(|arg| arg.starts_with('-'))) {
            body = None;
        }
        let last_stdout = redirects.iter().rposition(|r| r.stdout);
        for (i, Redirect { target, stdout, append }) in redirects.into_iter().enumerate() {
            let content = if Some(i) == last_stdout {
                body.take()
            } else if stdout {
                body.clone()
            } else {
                None
            };
            state.write(target, content, append);
        }
        if program == "cd"
            && let [dir] = operands
        {
            state.cd(dir);
        }
        if depth < 2
            && matches!(program, "sh" | "bash" | "zsh")
            && let Some(index) = operands.iter().position(|arg| SHELL_EVAL.contains(&arg.as_str()))
            && let Some(script) = operands.get(index + 1)
        {
            walk(script, state, depth + 1);
        }
    }
}

/// Validate before word splitting: the effects lexer deliberately discards shell syntax.
fn simple_command(script: &str) -> bool {
    let mut chars = script.chars().peekable();
    let mut quote = None;
    let mut started = false;
    while let Some(c) = chars.next() {
        if matches!(c, '\n' | '\r' | '\0') {
            return false;
        }
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                }
            }
            Some('"') => match c {
                '"' => quote = None,
                '$' | '`' | '!' => return false,
                '\\' => match chars.peek() {
                    Some('"' | '\\' | '$' | '`') => {
                        chars.next();
                    }
                    None => return false,
                    _ => {}
                },
                _ => {}
            },
            _ => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    started = true;
                }
                '\\' => {
                    if chars.next().is_none_or(|next| matches!(next, '\n' | '\r' | '\0')) {
                        return false;
                    }
                    started = true;
                }
                ' ' | '\t' => started = false,
                ';' | '&' | '|' | '(' | ')' | '<' | '>' | '$' | '`' | '*' | '?' | '[' | ']' | '{' | '}' | '!' | '~'
                | '^' => return false,
                '#' | '=' if !started => return false,
                c if c.is_whitespace() => return false,
                _ => started = true,
            },
        }
    }
    quote.is_none()
}

fn python(program: &str) -> bool {
    matches!(program, "python" | "python3")
        || program.strip_prefix("python3.").is_some_and(|version| {
            version.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// The literal script operand of one interpreter or direct-execution command.
fn script_operand<T: AsRef<str>>(mut words: impl Iterator<Item = T>) -> Option<T> {
    let program = words.next()?;
    let name = program.as_ref();
    let base = basename(name);
    let deno = base == "deno";
    if !(deno || python(base) || matches!(base, "node" | "bash" | "sh" | "zsh" | "ruby" | "perl")) {
        let script = !name.contains("://")
            && name.contains('/')
            && Path::new(name).extension().and_then(|ext| ext.to_str()).is_some_and(|ext| {
                matches!(ext, "py" | "js" | "mjs" | "cjs" | "ts" | "sh" | "bash" | "zsh" | "rb" | "pl")
            });
        return script.then_some(program);
    }
    if deno && words.next()?.as_ref() != "run" {
        return None;
    }
    let first = words.next()?;
    let separated = !deno && first.as_ref() == "--";
    let operand = if separated { words.next()? } else { first };
    let path = operand.as_ref();
    (!path.is_empty() && path != "-" && (separated || !path.starts_with('-'))).then_some(operand)
}

fn text_operand(script: &str) -> Option<String> {
    if !simple_command(script) {
        return None;
    }
    let [command] = <[Command; 1]>::try_from(commands(script)).ok()?;
    if command.words.first().is_none_or(|word| assignment(word)) {
        return None;
    }
    script_operand(command.words.into_iter())
}

/// The script of `sh|bash|zsh -c|-lc <script>`; other argv stays literal.
pub(crate) fn shell_command_body(argv: &[Value]) -> Option<&str> {
    let [program, flag, script, ..] = argv else { return None };
    if matches!(basename(program.as_str()?), "sh" | "bash" | "zsh") && matches!(flag.as_str(), Some("-c" | "-lc")) {
        script.as_str()
    } else {
        None
    }
}

/// Render literal argv as shell text that keeps each argument's boundaries: plain words as-is,
/// others single-quoted, and control characters in `$'…'` so the display stays one line.
pub(crate) fn quote_argv<'a>(args: impl IntoIterator<Item = &'a str>) -> String {
    let mut out = String::new();
    for arg in args {
        if !out.is_empty() {
            out.push(' ');
        }
        if !arg.is_empty() && arg.bytes().all(|b| b.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&b)) {
            out.push_str(arg);
        } else if arg.chars().any(char::is_control) {
            out.push_str("$'");
            for c in arg.chars() {
                match c {
                    '\n' => out.push_str("\\n"),
                    '\t' => out.push_str("\\t"),
                    '\r' => out.push_str("\\r"),
                    '\\' => out.push_str("\\\\"),
                    '\'' => out.push_str("\\'"),
                    c if c.is_control() => out.push_str(&format!("\\x{:02x}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push('\'');
        } else {
            out.push('\'');
            out.push_str(&arg.replace('\'', "'\\''"));
            out.push('\'');
        }
    }
    out
}

fn argv_operand(argv: &[Value]) -> Option<Cow<'_, str>> {
    if argv.iter().any(|arg| arg.as_str().is_none_or(|arg| arg.contains('\0'))) {
        return None;
    }
    if let Some(script) = shell_command_body(argv) {
        return text_operand(script).map(Cow::Owned);
    }
    script_operand(argv.iter().filter_map(Value::as_str)).map(Cow::Borrowed)
}

pub(crate) fn result_outcome(is_error: Option<bool>) -> RunOutcome {
    match is_error {
        Some(true) => RunOutcome::Failed,
        Some(false) => RunOutcome::Completed,
        None => RunOutcome::Unknown,
    }
}

pub(crate) enum ShellCommand<'a> {
    Text(&'a str),
    /// Literal argv plus its existing display rendering, which is never used to find a path.
    Argv {
        argv: &'a [Value],
        display: String,
    },
}

pub(crate) struct ShellCall<'a> {
    pub(crate) operation: TranscriptOp<'a>,
    pub(crate) command: ShellCommand<'a>,
    /// The recorded invocation directory, without any project-root fallback.
    pub(crate) invocation_cwd: Option<&'a Path>,
    /// None when this result is not evidence of a script attempt.
    pub(crate) outcome: Option<RunOutcome>,
    /// Base for inferred shell writes, which keeps the established display fallback.
    pub(crate) cwd: &'a Path,
    pub(crate) label: &'a str,
    pub(crate) assigns: &'a [(String, String)],
}

pub(crate) fn push_shell(model: &mut Model, call: ShellCall<'_>) {
    let operation = call.operation;
    let who = operation.who;
    let mut located = false;
    if let (Some(id), Some(outcome)) = (operation.id, call.outcome.clone()) {
        let operand = match &call.command {
            ShellCommand::Text(script) => text_operand(script).map(Cow::Owned),
            ShellCommand::Argv { argv, .. } => argv_operand(argv),
        };
        let cwd = invocation_cwd(model, who, call.invocation_cwd);
        if let Some(path) = operand
            && let Some((scope, rel)) = locate_literal(model, who, &path, cwd)
        {
            let run = ScriptRun {
                target: FileTarget { scope, rel },
                cwd: cwd.map(lexical_clean),
                start: operation.start,
                end: operation.end,
                time_evidence: operation.time_evidence,
                outcome,
            };
            located = true;
            model.record_script_run(who, id, run);
        }
    }
    let script = match &call.command {
        ShellCommand::Text(script) => *script,
        ShellCommand::Argv { display, .. } => display.as_str(),
    };
    crate::remote::push_inferred(model, operation, script);
    push_effects(model, operation, script, &call);
    let Some(id) = operation.id else { return };
    match call.command {
        // Result-only omp traces have no start record that could have stored the command.
        ShellCommand::Text(script) if located && model.call(who, id).is_none() => {
            model.record_call(who, id, "bash".into(), script.to_owned());
        }
        ShellCommand::Text(_) => {}
        ShellCommand::Argv { display, .. } => model.record_call(who, id, "bash".into(), display),
    }
}

fn push_effects(model: &mut Model, operation: TranscriptOp<'_>, script: &str, call: &ShellCall<'_>) {
    let who = operation.who;
    let mut inline = 0;
    for effect in effects(script, call.cwd, call.assigns) {
        let (source, scope, rel, detail, content) = match effect {
            Effect::Write { target, cwd, content, append } => {
                let Some((scope @ (Scope::Project(_) | Scope::External | Scope::Session(_)), rel)) =
                    locate(model, who, &target, &cwd)
                else {
                    continue;
                };
                let (detail, facts) = match (content, append) {
                    (Some(content), false) => {
                        let after = full_text(Some(&content));
                        (write_detail(&after, None), Some(ContentFacts { before: None, after }))
                    }
                    (Some(content), true) => {
                        let mut diff = String::with_capacity(content.len());
                        for line in content.lines() {
                            if !diff.is_empty() {
                                diff.push('\n');
                            }
                            diff.push('+');
                            diff.push_str(line);
                        }
                        (EventDetail::Diff(diff), None)
                    }
                    (None, _) => (EventDetail::None, None),
                };
                ("shell", scope, rel, detail, facts)
            }
            Effect::Inline { ext, body } => {
                let Some(s) = model.participants[who.0].session else { continue };
                inline += 1;
                let numbered;
                let label = if inline == 1 {
                    call.label
                } else {
                    numbered = format!("{} #{inline}", call.label);
                    numbered.trim()
                };
                let rel = model.sessions[s].file.with_extension("").join("shell").join(session_cell_name(
                    label,
                    ext,
                    operation.start,
                ));
                let after = full_text(Some(&body));
                (
                    "inline",
                    Scope::Session(s),
                    rel,
                    write_detail(&after, None),
                    Some(ContentFacts { before: None, after }),
                )
            }
        };
        let mut event = operation.event(rel, scope, TouchKind::Write, TouchSource::Tool(source.into()), detail);
        event.content = content;
        model.push_event(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(script: &str) -> Vec<Effect> {
        effects(script, Path::new("/w"), &[])
    }

    fn write(target: &str, content: Option<&str>, append: bool) -> Effect {
        Effect::Write { target: target.into(), cwd: "/w".into(), content: content.map(str::to_owned), append }
    }

    fn inline(ext: &'static str, body: &str) -> Effect {
        Effect::Inline { ext, body: body.into() }
    }

    #[test]
    fn writes_heredoc_content_to_cat_and_tee_targets() {
        assert_eq!(run("cat > /tmp/a.py <<'EOF'\nprint(1)\nEOF"), [write("/tmp/a.py", Some("print(1)\n"), false)]);
        assert_eq!(run("cat <<EOF >> log.txt\nx\nEOF"), [write("log.txt", Some("x\n"), true)]);
        assert_eq!(
            run("tee -a /tmp/x /tmp/y <<EOF\nz\nEOF"),
            [write("/tmp/x", Some("z\n"), true), write("/tmp/y", Some("z\n"), true)]
        );
    }

    #[test]
    fn redirects_only_get_known_stdout_content() {
        assert_eq!(
            run("python3 run.py > out.txt 2> err.txt"),
            [write("out.txt", None, false), write("err.txt", None, false)]
        );
        assert_eq!(run("make 2>&1 | tee build.log"), [write("build.log", None, false)]);
        assert_eq!(
            run("cat 1>|out 2>>err <<EOF\nx\nEOF"),
            [write("out", Some("x\n"), false), write("err", None, true)]
        );
    }

    #[test]
    fn ignores_quoted_operators_and_skips_here_string_input() {
        assert_eq!(run("grep '>' file; echo \"a > b\"; echo \\> f"), []);
        assert_eq!(run("cat <<< hi > f\necho ok > g"), [write("f", None, false), write("g", None, false)]);
        assert_eq!(run("cat <<<hi > f"), [write("f", None, false)]);
    }

    #[test]
    fn expands_assignments_and_skips_dynamic_and_device_paths() {
        let script = "cat > $D/a <<E\nq\nE";
        assert_eq!(
            effects(script, Path::new("/w"), &[("D".into(), "/tmp/q".into())]),
            [write("/tmp/q/a", Some("q\n"), false)]
        );
        assert_eq!(run(script), []);
        assert_eq!(run("D=/srv/out\necho x > $D/r.txt"), [write("/srv/out/r.txt", None, false)]);
        assert_eq!(
            run("echo x > /dev/null; echo > a*; echo > $(date); echo > prefix`date`; echo > ${HOME}/f"),
            [write("~/f", None, false)]
        );
    }

    #[test]
    fn resolves_cd_and_nested_shells_in_order() {
        assert_eq!(
            run("cd /srv && echo x > y"),
            [Effect::Write { target: "y".into(), cwd: "/srv".into(), content: None, append: false }]
        );
        assert_eq!(run("bash -lc \"cat > /tmp/f <<'EOF'\nx\nEOF\""), [write("/tmp/f", Some("x\n"), false)]);
    }

    #[test]
    fn attaches_multiple_heredocs_to_the_declaring_commands() {
        assert_eq!(run("cat > f <<-EOF\n\tx\n\tEOF"), [write("f", Some("x\n"), false)]);
        assert_eq!(
            run("cat > f << A <<- B | node <<'C'\nignored\nA\n\tchosen\n\tB\npartial"),
            [write("f", Some("chosen\n"), false), inline("js", "partial\n")]
        );
        assert_eq!(run("cat > f <<EOF"), [write("f", Some(""), false)]);
    }

    #[test]
    fn recognizes_interpreters_that_read_stdin_as_code() {
        assert_eq!(run("python3 - <<'EOF'\nprint(1)\nEOF"), [inline("py", "print(1)\n")]);
        for (command, ext) in [
            ("uv run --with rich python -", "py"),
            ("node", "js"),
            ("poetry run ruby", "rb"),
            ("pipenv run perl -", "pl"),
            ("bash -s", "sh"),
            ("deno run -", "ts"),
        ] {
            assert_eq!(run(&format!("{command} <<EOF\nx\nEOF")), [inline(ext, "x\n")], "{command}");
        }
        for command in ["python3 script.py", "python3 -c 'x'", "node --eval x", "psql", "deno run script.ts"] {
            assert_eq!(run(&format!("{command} <<EOF\nx\nEOF")), [], "{command}");
        }
        assert_eq!(run("python3 - > out.txt <<EOF\nx\nEOF"), [inline("py", "x\n"), write("out.txt", None, false)]);
    }

    #[test]
    fn script_run_recognizes_one_literal_script_command() {
        for (command, path) in [
            ("python3 \"tools/build assets.py\"", "tools/build assets.py"),
            ("./helper.sh", "./helper.sh"),
            ("python3.12 run.py --flag value", "run.py"),
            ("/usr/bin/python3 /tmp/helper.py", "/tmp/helper.py"),
            ("node -- -dash.js", "-dash.js"),
            ("deno run main.ts", "main.ts"),
            ("bash scripts/x.sh a b", "scripts/x.sh"),
            ("perl 'a b.pl'", "a b.pl"),
            ("tools/a\\ b.rb", "tools/a b.rb"),
        ] {
            assert_eq!(text_operand(command).as_deref(), Some(path), "{command}");
        }
        for command in [
            "",
            "cat helper.py",
            "helper.py",
            "python -m tool",
            "python -c 'print(1)'",
            "python3 -u run.py",
            "python3 -",
            "python3 < run.py",
            "python3 - <<'EOF'\nprint(1)\nEOF",
            "python3 run.py\necho done",
            "python3 $D/run.py",
            "python3 \"$D/run.py\"",
            "python3 ~/run.py",
            "python3 *.py",
            "python3 `x`.py",
            "false && python3 run.py",
            "python3 run.py | tee out",
            "python3 run.py; echo",
            "python3 run.py > out",
            "python3 run.py &",
            "(python3 run.py)",
            "f() { python3 run.py; }",
            "python3 run.py # note",
            "python3 'run.py",
            "ssh host python3 run.py",
            "ssh host 'python3 run.py'",
            "X=1 python3 run.py",
            "env python3 run.py",
            "time python3 run.py",
            "echo python3 run.py",
            "python2 run.py",
            "deno run -- main.ts",
            "./notes.txt",
        ] {
            assert_eq!(text_operand(command), None, "{command}");
        }
    }

    #[test]
    fn script_run_keeps_codex_argv_boundaries() {
        use serde_json::json;
        let operand = |argv: Value| argv_operand(argv.as_array().unwrap()).map(Cow::into_owned);
        for (argv, path) in [
            (json!(["python3", "tools/build assets.py", "--out", "x y"]), "tools/build assets.py"),
            (json!(["/bin/zsh", "-lc", "python3 'a b.py'"]), "a b.py"),
            (json!(["./run;rm.sh"]), "./run;rm.sh"),
        ] {
            assert_eq!(operand(argv.clone()).as_deref(), Some(path), "{argv}");
        }
        for argv in [
            json!(["/bin/zsh", "-lc", "python3 a.py && rm x"]),
            json!(["python3", "-c", "print(1)"]),
            json!(["ssh", "h", "python3", "a.py"]),
            json!(["bash", "-lc"]),
            json!(["python3", 1]),
            json!([]),
        ] {
            assert_eq!(operand(argv.clone()), None, "{argv}");
        }
    }
}
