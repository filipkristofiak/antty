//! Codex CLI's on-disk session format: `<sessions root>/YYYY/MM/DD/rollout-<ts>-<thread id>.jsonl`,
//! first line `session_meta`; titles in `<sessions root>/../session_index.jsonl`.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::SystemTime;

use serde_json::Value;

use crate::context::{ContentFacts, ContentState, TimeEvidence};
use crate::model::{
    EventDetail, Model, ParticipantId, ParticipantKind, Prompt, Scope, Session, Tokens, TouchKind, TouchSource, Ts,
    Usage,
};
use crate::parse::{
    TranscriptOp, entry_time, full_text, interval_evidence, locate, locating_cwd, mcp_label, parse_ts_ms,
    push_mcp_event, push_raw_interval, recorded_cwd, timestamp, u64_at, write_detail,
};
use crate::script_runs::RunOutcome;
use crate::sessions::scan_jsonl_files;
use crate::shell::{ShellCall, ShellCommand, push_shell, shell_command_body};

const UNTITLED: &str = "(untitled)";
#[derive(Clone, Copy, PartialEq, Eq)]
enum HistoryMode {
    Legacy,
    Paginated,
}

#[derive(Clone)]
struct RolloutMeta {
    id: String,
    /// Launch cwd, canonicalized when it still exists (raw otherwise).
    cwd: PathBuf,
    parent: Option<String>,
    label: Option<String>,
    history_mode: Option<HistoryMode>,
}

static METAS: LazyLock<Mutex<HashMap<PathBuf, Option<RolloutMeta>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

type TitleIndex = (PathBuf, u64, SystemTime, HashMap<String, String>);
static INDEX: LazyLock<Mutex<Option<TitleIndex>>> = LazyLock::new(|| Mutex::new(None));

fn rollout_meta(path: &Path) -> Option<RolloutMeta> {
    let mut cache = METAS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(meta) = cache.get(path) {
        return meta.clone();
    }
    let file = File::open(path).ok()?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line).ok()?;
    if !line.ends_with('\n') {
        return None;
    }
    let meta = serde_json::from_str::<Value>(&line).ok().and_then(|v| {
        if v.get("type")?.as_str()? != "session_meta" {
            return None;
        }
        let p = v.get("payload")?;
        let id = p.get("id")?.as_str()?.to_owned();
        let cwd = PathBuf::from(p.get("cwd")?.as_str()?);
        let spawn = p.get("source").and_then(|s| s.get("subagent")).and_then(|s| s.get("thread_spawn"));
        let parent = p
            .get("parent_thread_id")
            .and_then(Value::as_str)
            .or_else(|| spawn.and_then(|s| s.get("parent_thread_id")).and_then(Value::as_str))
            .map(str::to_owned);
        let label = spawn
            .and_then(|s| s.get("agent_nickname"))
            .and_then(Value::as_str)
            .or_else(|| spawn.and_then(|s| s.get("agent_role")).and_then(Value::as_str))
            .map(str::to_owned);
        let history_mode = match p.get("history_mode").and_then(Value::as_str) {
            Some("legacy") => Some(HistoryMode::Legacy),
            Some("paginated") => Some(HistoryMode::Paginated),
            _ => None,
        };
        Some(RolloutMeta { id, cwd: cwd.canonicalize().unwrap_or(cwd), parent, label, history_mode })
    });
    cache.insert(path.to_path_buf(), meta.clone());
    meta
}

/// Cached metadata is immutable after the first complete header. Clone only its cwd
/// when indexing historical rollouts, not its other paths and labels.
fn rollout_cwd(path: &Path) -> Option<PathBuf> {
    if let Some(meta) = METAS.lock().unwrap_or_else(PoisonError::into_inner).get(path) {
        return meta.as_ref().map(|m| m.cwd.clone());
    }
    rollout_meta(path).map(|m| m.cwd)
}

/// Codex has no project directories: group rollouts by exact launch cwd and sort so
/// parents precede their spawned subagents.
pub fn rollouts_by_cwd(root: &Path) -> HashMap<PathBuf, Vec<PathBuf>> {
    let mut rollouts: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for path in scan_jsonl_files(root) {
        if !path.file_name().is_some_and(|name| name.to_string_lossy().starts_with("rollout-")) {
            continue;
        }
        if let Some(cwd) = rollout_cwd(&path) {
            rollouts.entry(cwd).or_default().push(path);
        }
    }
    for files in rollouts.values_mut() {
        files.sort();
    }
    rollouts
}

fn thread_name(project_dir: &Path, id: &str) -> Option<String> {
    let path = project_dir.parent()?.join("session_index.jsonl");
    let stat = fs::metadata(&path).ok()?;
    let (len, modified) = (stat.len(), stat.modified().ok()?);
    let mut cache = INDEX.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((cached_path, cached_len, cached_modified, names)) = cache.as_ref()
        && *cached_path == path
        && *cached_len == len
        && *cached_modified == modified
    {
        return names.get(id).cloned();
    }
    let file = File::open(&path).ok()?;
    let mut names = HashMap::new();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if let Ok(v) = serde_json::from_str::<Value>(&line)
            && let (Some(id), Some(name)) =
                (v.get("id").and_then(Value::as_str), v.get("thread_name").and_then(Value::as_str))
            && !name.is_empty()
        {
            names.insert(id.to_owned(), name.to_owned());
        }
    }
    let title = names.get(id).cloned();
    *cache = Some((path, len, modified, names));
    title
}

/// Register a rollout as a main session or a subagent of an already registered project rollout.
pub fn ensure_participant(model: &mut Model, file: &Path, project_dir: &Path) -> ParticipantId {
    if let Some(&id) = model.file_participant.get(file) {
        return id;
    }
    let meta = rollout_meta(file);
    if let Some(pid) = meta.as_ref().and_then(|m| m.parent.as_ref())
        && let Some(&parent) = model.file_participant.iter().find_map(|(path, who)| {
            (path.starts_with(project_dir)
                && path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| stem.strip_suffix(pid).is_some_and(|prefix| prefix.ends_with('-'))))
            .then_some(who)
        })
    {
        let session = model.participants[parent.0].session;
        return model.get_or_create_participant(
            file,
            ParticipantKind::Subagent,
            meta.as_ref().and_then(|m| m.label.as_deref()).unwrap_or("subagent").to_owned(),
            session,
            Some(parent),
        );
    }
    let session_id =
        meta.map(|m| m.id).unwrap_or_else(|| file.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_owned());
    let title = thread_name(project_dir, &session_id).unwrap_or_else(|| UNTITLED.to_owned());
    let id = model.get_or_create_participant(file, ParticipantKind::Main, "agent".to_owned(), None, None);
    let idx = model.sessions.len();
    model.sessions.push(Session {
        file: file.to_path_buf(),
        id: session_id,
        title,
        cwd: PathBuf::new(),
        start: chrono::Utc::now(),
        end: None,
        last_seen: chrono::DateTime::<chrono::Utc>::MIN_UTC,
        main: id,
    });
    model.participants[id.0].session = Some(idx);
    id
}

const SHELL_TOOLS: &[&str] = &["exec", "exec_command", "write_stdin", "shell", "shell_command"];

fn codex_tool_name<'a>(pty: &str, payload: &'a Value) -> Option<&'a str> {
    Some(match pty {
        "function_call" | "custom_tool_call" => {
            let name = payload.get("name").and_then(Value::as_str).filter(|name| !name.is_empty())?;
            match name {
                _ if SHELL_TOOLS.contains(&name) => "bash",
                "apply_patch" => "edit",
                "update_plan" => "todo",
                "view_image" => "read",
                _ if name.contains("__") => "mcp",
                _ => name,
            }
        }
        "local_shell_call" => "bash",
        "web_search_call" => "web_search",
        _ => return None,
    })
}

/// A declared history mode takes precedence when a rollout contains both record shapes.
/// Older headers without one still accept either shape.
fn history_mode(model: &Model, who: ParticipantId) -> Option<HistoryMode> {
    let file = model.participants[who.0].file.as_ref()?;
    METAS.lock().unwrap_or_else(PoisonError::into_inner).get(file)?.as_ref()?.history_mode
}

fn uses_history(model: &Model, who: ParticipantId, mode: HistoryMode) -> bool {
    history_mode(model, who).is_none_or(|recorded| recorded == mode)
}

/// Ingest one Codex rollout record from `who`'s file. Unknown record types are no-ops.
pub fn ingest(model: &mut Model, who: ParticipantId, v: &Value, project_dir: &Path) {
    let recorded = entry_time(v);
    let prev = model.last_entry_ts.get(&who.0).copied();
    let time = timestamp(recorded, || prev.map_or_else(chrono::Utc::now, |(at, _)| at));
    let (ts, time_evidence) = time;
    let session_idx = model.participants[who.0].session;
    if let (Some(s), Some(ts)) = (session_idx, recorded) {
        let session = &mut model.sessions[s];
        session.last_seen = session.last_seen.max(ts);
        session.start = session.start.min(ts);
    }
    let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
    let payload = &v["payload"];
    let pty = payload.get("type").and_then(Value::as_str).unwrap_or("");
    let started = ty == "event_msg" && matches!(pty, "task_started" | "turn_started");
    let ended = ty == "event_msg" && matches!(pty, "task_complete" | "turn_complete" | "turn_aborted");
    if started {
        model.last_entry_ts.insert(who.0, time);
    } else if let Some(prev) = prev {
        if prev.0 < ts {
            push_raw_interval(model, who, prev.0, ts, interval_evidence(prev, time));
        }
        model.last_entry_ts.insert(who.0, time);
    }
    if ended {
        model.last_entry_ts.remove(&who.0);
        let mut closed = false;
        for window in model.tool_windows.iter_mut().filter(|w| w.who == who && w.end.is_none()) {
            window.end = Some(ts);
            // This is a turn boundary, not an observed completion of the call.
            window.time_evidence = TimeEvidence::Fallback;
            closed = true;
        }
        if closed {
            model.revision += 1;
        }
        if model.participants[who.0].kind == ParticipantKind::Main
            && let Some(s) = session_idx
            && let Some(title) = thread_name(project_dir, &model.sessions[s].id)
        {
            model.sessions[s].title = title;
        }
    }
    match (ty, pty) {
        ("session_meta", _) if model.participants[who.0].kind == ParticipantKind::Main => {
            if let Some(s) = session_idx
                && model.sessions[s].cwd.as_os_str().is_empty()
                && let Some(cwd) = payload.get("cwd").and_then(Value::as_str)
            {
                model.sessions[s].cwd = PathBuf::from(cwd);
                model.note_root_alias(Path::new(cwd));
            }
        }
        ("turn_context", _) => {
            let state = model.codex_usage.entry(who.0).or_default();
            if let Some(name) = payload.get("model").and_then(Value::as_str) {
                state.model = Some(name.to_owned());
            }
            if let Some(cwd) = recorded_cwd(&[payload]) {
                state.cwd = Some(cwd);
            }
        }
        ("event_msg", "token_count") => ingest_token_count(model, who, payload, time),
        ("event_msg", "item_completed") if uses_history(model, who, HistoryMode::Paginated) => {
            ingest_item(model, who, v, payload, time);
        }
        ("event_msg", "user_message") if uses_history(model, who, HistoryMode::Legacy) => {
            if let Some(text) = payload.get("message").and_then(Value::as_str) {
                push_prompt(model, who, text, time);
            }
        }
        ("event_msg", "patch_apply_end")
            if uses_history(model, who, HistoryMode::Legacy)
                && payload.get("success").and_then(Value::as_bool) != Some(false)
                && !matches!(payload.get("status").and_then(Value::as_str), Some("failed" | "declined")) =>
        {
            let operation = legacy_operation(model, who, payload, time);
            let cwd = recorded_cwd(&[payload, v]).or_else(|| call_cwd(model, operation).map(Path::to_path_buf));
            file_changes(model, operation, &payload["changes"], cwd.as_deref());
        }
        ("event_msg", "web_search_end") if uses_history(model, who, HistoryMode::Legacy) => {
            web_search(model, legacy_operation(model, who, payload, time), payload);
        }
        ("event_msg", "mcp_tool_call_begin") if uses_history(model, who, HistoryMode::Legacy) => {
            if let Some(id) = payload.get("call_id").and_then(Value::as_str) {
                let invocation = &payload["invocation"];
                let server = invocation.get("server").and_then(Value::as_str).unwrap_or("");
                let tool = invocation.get("tool").and_then(Value::as_str).unwrap_or("");
                let args = &invocation["arguments"];
                let input = if args.is_null() { String::new() } else { args.to_string() };
                let cwd = recorded_cwd(&[args, invocation, payload, v]);
                model.open_window(who, id, mcp_label(server, tool), ts, input, time_evidence, cwd);
            }
        }
        ("event_msg", "mcp_tool_call_end") if uses_history(model, who, HistoryMode::Legacy) => {
            if let Some(id) = payload.get("call_id").and_then(Value::as_str) {
                let operation = legacy_operation(model, who, payload, time);
                model.close_window(who, id, ts, operation.time_evidence);
                let result = &payload["result"];
                if result.get("Err").is_some()
                    || result.get("Ok").and_then(|ok| ok.get("isError")).and_then(Value::as_bool) == Some(true)
                {
                    return;
                }
                let invocation = &payload["invocation"];
                let server = invocation.get("server").and_then(Value::as_str).unwrap_or("");
                let tool = invocation.get("tool").and_then(Value::as_str).unwrap_or("");
                push_mcp_event(model, operation, server, tool);
            }
        }
        ("event_msg", "exec_command_end") if uses_history(model, who, HistoryMode::Legacy) => {
            if payload.get("call_id").and_then(Value::as_str).is_some() {
                let argv = payload.get("command").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
                let operation = legacy_operation(model, who, payload, time);
                let invocation =
                    recorded_cwd(&[payload, v]).or_else(|| call_cwd(model, operation).map(Path::to_path_buf));
                let cwd = locating_cwd(model, who, invocation.as_deref()).to_path_buf();
                let outcome = command_outcome(payload);
                push_shell(
                    model,
                    ShellCall {
                        operation,
                        command: ShellCommand::Argv { argv, display: argv_script(argv) },
                        invocation_cwd: invocation.as_deref(),
                        outcome,
                        cwd: &cwd,
                        label: "",
                        assigns: &[],
                    },
                );
            }
        }
        ("response_item", _) => ingest_response(model, who, v, payload, pty, time),
        _ => {}
    }
}

fn codex_tokens(u: &Value) -> Option<Tokens> {
    if !u.is_object() {
        return None;
    }
    let cache_read = u64_at(u, "cached_input_tokens");
    let cache_write = u64_at(u, "cache_write_input_tokens");
    Some(Tokens {
        input: u64_at(u, "input_tokens").saturating_sub(cache_read).saturating_sub(cache_write),
        output: u64_at(u, "output_tokens"),
        cache_read,
        cache_write,
    })
}

fn ingest_token_count(model: &mut Model, who: ParticipantId, payload: &Value, (at, time_evidence): (Ts, TimeEvidence)) {
    let info = &payload["info"];
    if !info.is_object() {
        return;
    }
    let total = codex_tokens(&info["total_token_usage"]);
    let last = codex_tokens(&info["last_token_usage"]);
    let state = model.codex_usage.entry(who.0).or_default();
    let tokens = match (state.last_total, total) {
        (Some(prev), Some(next)) if prev == next => return,
        (Some(prev), Some(next))
            if next.input >= prev.input
                && next.output >= prev.output
                && next.cache_read >= prev.cache_read
                && next.cache_write >= prev.cache_write =>
        {
            Tokens {
                input: next.input - prev.input,
                output: next.output - prev.output,
                cache_read: next.cache_read - prev.cache_read,
                cache_write: next.cache_write - prev.cache_write,
            }
        }
        _ => {
            let Some(tokens) = last.or(total) else { return };
            tokens
        }
    };
    if total.is_some() {
        state.last_total = total;
    }
    let usage = Usage {
        at,
        time_evidence,
        model: state.model.clone(),
        tokens,
        cache_write_1h: 0,
        reported_usd: None,
        cwd: state.cwd.clone(),
    };
    model.record_usage(who, format!("tc:{}", at.timestamp_millis()), usage);
}

fn ingest_response(
    model: &mut Model,
    who: ParticipantId,
    entry: &Value,
    payload: &Value,
    pty: &str,
    (ts, time_evidence): (Ts, TimeEvidence),
) {
    let Some(id) = payload.get("call_id").or_else(|| payload.get("id")).and_then(Value::as_str) else {
        return;
    };
    if matches!(pty, "custom_tool_call_output" | "function_call_output") {
        model.close_window(who, id, ts, time_evidence);
        return;
    }
    // History-mode completion records may describe this invocation with a different ID;
    // only response items count as tool calls in the existing stats.
    let Some(tool) = codex_tool_name(pty, payload) else { return };
    let raw_args = &payload["arguments"];
    let decoded = raw_args.as_str().and_then(|raw| serde_json::from_str::<Value>(raw).ok());
    let args = decoded.as_ref().unwrap_or(raw_args);
    let cwd = recorded_cwd(&[args, &payload["action"], payload, entry]);
    model.record_tool_call(who, id, tool, ts, time_evidence, cwd.clone());
    if tool == "bash" {
        let input = match pty {
            "custom_tool_call" => payload["input"].as_str().unwrap_or_default().to_owned(),
            "function_call" => {
                if let Some(command) = args.get("command").and_then(Value::as_array) {
                    crate::shell::quote_argv(command.iter().filter_map(Value::as_str))
                } else {
                    args["cmd"]
                        .as_str()
                        .or_else(|| args["command"].as_str())
                        .or_else(|| args.as_str())
                        .unwrap_or_default()
                        .to_owned()
                }
            }
            "local_shell_call" => payload["action"]["command"]
                .as_array()
                .map(|command| crate::shell::quote_argv(command.iter().filter_map(Value::as_str)))
                .unwrap_or_default(),
            _ => String::new(),
        };
        model.open_window(who, id, "bash".into(), ts, input, time_evidence, cwd);
    }
}

/// Display text for a command array: the script of a `sh -c` wrapper, otherwise the argv quoted so
/// argument boundaries survive. Never used to identify a script path.
fn argv_script(argv: &[Value]) -> String {
    shell_command_body(argv)
        .map_or_else(|| crate::shell::quote_argv(argv.iter().filter_map(Value::as_str)), str::to_owned)
}

/// Attempt status of an agent command completion. Interactive stdin, user shell commands and
/// declined approvals are not evidence that the agent's command started.
fn command_outcome(record: &Value) -> Option<RunOutcome> {
    let source = record.get("source").and_then(Value::as_str);
    let status = record.get("status").and_then(Value::as_str);
    if matches!(source, Some("user_shell" | "unified_exec_interaction"))
        || record.get("interaction_input").is_some_and(|input| !input.is_null())
        || status == Some("declined")
    {
        return None;
    }
    let exit = record.get("exit_code").or_else(|| record.get("exitCode")).and_then(Value::as_i64);
    Some(if status == Some("failed") || exit.is_some_and(|code| code != 0) {
        RunOutcome::Failed
    } else if status == Some("completed") || exit == Some(0) {
        RunOutcome::Completed
    } else {
        RunOutcome::Unknown
    })
}

fn push_prompt(model: &mut Model, who: ParticipantId, text: &str, (ts, time_evidence): (Ts, TimeEvidence)) {
    if model.participants[who.0].kind == ParticipantKind::Main
        && !text.trim().is_empty()
        && let Some(session) = model.participants[who.0].session
    {
        model.prompts.push(Prompt { at: ts, session, time_evidence });
    }
}

fn call_start(model: &Model, who: ParticipantId, id: Option<&str>) -> Option<(Ts, TimeEvidence)> {
    let id = id?;
    let window = model.tool_windows.iter().rev().find(|w| w.who == who && w.tool_call_id == id);
    if let Some(window) = window.filter(|w| w.time_evidence == TimeEvidence::Recorded) {
        return Some((window.start, window.time_evidence));
    }
    let call = model.tool_calls.get(&(who.0, id.to_owned()));
    call.map(|c| (c.start, c.time_evidence)).or_else(|| window.map(|w| (w.start, w.time_evidence)))
}

fn call_cwd<'a>(model: &'a Model, operation: TranscriptOp<'_>) -> Option<&'a Path> {
    let id = operation.id?;
    model.tool_calls.get(&(operation.who.0, id.to_owned())).and_then(|call| call.cwd.as_deref()).or_else(|| {
        model
            .tool_windows
            .iter()
            .rev()
            .find(|w| w.who == operation.who && w.tool_call_id == id)
            .and_then(|w| w.cwd.as_deref())
    })
}

fn legacy_operation<'a>(
    model: &Model,
    who: ParticipantId,
    payload: &'a Value,
    end: (Ts, TimeEvidence),
) -> TranscriptOp<'a> {
    let id = payload.get("call_id").and_then(Value::as_str);
    let start = call_start(model, who, id).unwrap_or((end.0, TimeEvidence::Fallback));
    TranscriptOp { who, id, start: start.0, end: end.0, time_evidence: interval_evidence(start, end) }
}

fn ingest_item(model: &mut Model, who: ParticipantId, entry: &Value, payload: &Value, time: (Ts, TimeEvidence)) {
    let item = &payload["item"];
    let id = item.get("id").and_then(Value::as_str);
    let millis = |field| payload.get(field).and_then(Value::as_i64).and_then(parse_ts_ms);
    let end = millis("completed_at_ms").map_or(time, |at| (at, TimeEvidence::Recorded));
    let start = millis("started_at_ms")
        .map(|at| (at, TimeEvidence::Recorded))
        .or_else(|| call_start(model, who, id))
        .unwrap_or((end.0, TimeEvidence::Fallback));
    let operation = TranscriptOp { who, id, start: start.0, end: end.0, time_evidence: interval_evidence(start, end) };
    let cwd = recorded_cwd(&[&item["arguments"], item, payload, entry])
        .or_else(|| call_cwd(model, operation).map(Path::to_path_buf));
    match item.get("type").and_then(Value::as_str).unwrap_or("") {
        "UserMessage" => {
            let text = item
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            push_prompt(model, who, &text, time);
        }
        "CommandExecution" if item.get("source").and_then(Value::as_str) != Some("user_shell") => {
            let status = item.get("status").and_then(Value::as_str);
            if !matches!(status, Some("completed" | "failed")) {
                return;
            }
            let invocation = cwd;
            let cwd = locating_cwd(model, who, invocation.as_deref()).to_path_buf();
            if id.is_some() {
                let argv = item.get("command").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
                push_shell(
                    model,
                    ShellCall {
                        operation,
                        command: ShellCommand::Argv { argv, display: argv_script(argv) },
                        invocation_cwd: invocation.as_deref(),
                        outcome: command_outcome(item),
                        cwd: &cwd,
                        label: "",
                        assigns: &[],
                    },
                );
            }
            if status != Some("completed") {
                return;
            }
            for cmd in item.get("parsed_cmd").and_then(Value::as_array).into_iter().flatten() {
                if cmd.get("type").and_then(Value::as_str) != Some("read") {
                    continue;
                }
                if let Some(path) = cmd.get("path").and_then(Value::as_str)
                    && let Some((scope, rel)) = locate(model, who, path, &cwd)
                {
                    model.push_event(operation.event(
                        rel,
                        scope,
                        TouchKind::Read,
                        TouchSource::Tool("read".into()),
                        EventDetail::None,
                    ));
                }
            }
        }
        "FileChange" if !matches!(item.get("status").and_then(Value::as_str), Some("failed" | "declined")) => {
            file_changes(model, operation, &item["changes"], cwd.as_deref());
        }
        "McpToolCall" if matches!(item.get("status").and_then(Value::as_str), Some("completed" | "failed")) => {
            if let Some(id) = id {
                let server = item.get("server").and_then(Value::as_str).unwrap_or("");
                let tool = item.get("tool").and_then(Value::as_str).unwrap_or("");
                model.open_window(
                    who,
                    id,
                    mcp_label(server, tool),
                    start.0,
                    item["arguments"].to_string(),
                    start.1,
                    cwd,
                );
                model.close_window(who, id, end.0, operation.time_evidence);
                if item.get("status").and_then(Value::as_str) == Some("completed") {
                    push_mcp_event(model, operation, server, tool);
                }
            }
        }
        "WebSearch" => web_search(model, operation, item),
        _ => {}
    }
}

fn file_changes(model: &mut Model, operation: TranscriptOp<'_>, changes: &Value, cwd: Option<&Path>) {
    let Some(changes) = changes.as_object() else { return };
    let cwd = locating_cwd(model, operation.who, cwd).to_path_buf();
    for (path, change) in changes {
        let Some((scope, rel)) = locate(model, operation.who, path, &cwd) else { continue };
        let kind = change.get("type").and_then(Value::as_str).unwrap_or("");
        let to = change.get("move_path").and_then(Value::as_str).filter(|_| kind == "update");
        let (tool, detail, content) = match kind {
            "add" => {
                let after = full_text(change.get("content").and_then(Value::as_str));
                let detail = write_detail(&after, None);
                ("write", detail, Some(ContentFacts { before: Some(ContentState::Absent), after }))
            }
            "delete" => {
                let before = change.get("content").and_then(Value::as_str).map(|text| full_text(Some(text)));
                ("edit", EventDetail::Removed, Some(ContentFacts { before, after: ContentState::Absent }))
            }
            "update" => {
                let after = if to.is_some() { ContentState::Absent } else { full_text(None) };
                let diff = change.get("unified_diff").and_then(Value::as_str).map(str::to_owned);
                ("edit", write_detail(&after, diff), Some(ContentFacts { before: None, after }))
            }
            _ => continue,
        };
        let mut event = operation.event(rel, scope, TouchKind::Write, TouchSource::Tool(tool.into()), detail);
        event.content = content;
        let moved = to.and_then(|to| locate(model, operation.who, to, &cwd)).map(|(to_scope, to)| {
            let to = crate::moves::FileTarget { scope: to_scope, rel: to };
            operation.event(
                event.rel.clone(),
                scope,
                TouchKind::Write,
                TouchSource::Tool("edit".into()),
                EventDetail::Moved { to },
            )
        });
        model.push_event(event);
        if let Some(moved) = moved {
            model.push_event(moved);
        }
    }
}

fn web_search(model: &mut Model, operation: TranscriptOp<'_>, obj: &Value) {
    let action = &obj["action"];
    if matches!(action.get("type").and_then(Value::as_str), Some("open_page" | "find_in_page"))
        && let Some(url) = action.get("url").and_then(Value::as_str).filter(|url| !url.is_empty())
    {
        model.push_event(operation.event(
            PathBuf::from(url),
            Scope::WebFetch,
            TouchKind::Read,
            TouchSource::Tool("read".into()),
            EventDetail::None,
        ));
    }
    let query = obj
        .get("query")
        .and_then(Value::as_str)
        .filter(|q| !q.is_empty())
        .or_else(|| action.get("query").and_then(Value::as_str).filter(|q| !q.is_empty()))
        .or_else(|| {
            action
                .get("queries")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .filter(|q| !q.is_empty())
        });
    if let Some(query) = query {
        model.push_event(operation.event(
            PathBuf::from(query.replace(['\n', '\r'], " ")),
            Scope::WebSearch,
            TouchKind::Read,
            TouchSource::Tool("web_search".into()),
            EventDetail::Search { sources: Vec::new() },
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::{flush_dirty_spans, parse_ts_iso};
    use serde_json::json;
    use std::io::Write;

    fn t(sec: u32) -> Ts {
        parse_ts_iso(&format!("2026-01-01T00:00:{sec:02}Z")).unwrap()
    }

    fn record(sec: u32, ty: &str, payload: Value) -> Value {
        json!({"timestamp": format!("2026-01-01T00:00:{sec:02}Z"), "type":ty, "payload":payload})
    }

    fn usage_records() -> [Value; 6] {
        let count = |input, cached, output| {
            json!({
                "input_tokens":input,"cached_input_tokens":cached,"output_tokens":output,"reasoning_output_tokens":3
            })
        };
        let token_count = |sec, total, last| {
            record(
                sec,
                "event_msg",
                json!({
                    "type":"token_count","info":{"total_token_usage":total,"last_token_usage":last}
                }),
            )
        };
        [
            record(0, "turn_context", json!({"model":"gpt-6.2-sol","cwd":"/checkout"})),
            token_count(1, count(1000, 800, 50), count(1000, 800, 50)),
            token_count(2, count(1000, 800, 50), count(1000, 800, 50)),
            record(3, "event_msg", json!({"type":"token_count","info":null})),
            token_count(4, count(1600, 1200, 90), count(600, 400, 40)),
            token_count(5, count(100, 0, 5), count(100, 0, 5)),
        ]
    }

    fn usage_model() -> (Model, ParticipantId) {
        let dir = Path::new("/nonexistent/codex/sessions");
        let mut model = Model::new(vec![PathBuf::from("/checkout")]);
        let who = ensure_participant(&mut model, &dir.join("rollout-usage.jsonl"), dir);
        (model, who)
    }

    #[test]
    fn codex_token_count_records_deltas_once() {
        let (mut model, who) = usage_model();
        let records = usage_records();
        for v in &records[..5] {
            ingest(&mut model, who, v, Path::new("/checkout"));
        }
        let usage = |model: &Model, sec| {
            let u = &model.usage[&(who.0, format!("tc:{}", t(sec).timestamp_millis()))];
            assert_eq!(u.model.as_deref(), Some("gpt-6.2-sol"));
            assert_eq!(u.cwd.as_deref(), Some(Path::new("/checkout")));
            u.tokens
        };
        assert_eq!(model.usage.len(), 2);
        assert_eq!(usage(&model, 1), Tokens { input: 200, output: 50, cache_read: 800, cache_write: 0 });
        assert_eq!(usage(&model, 4), Tokens { input: 200, output: 40, cache_read: 400, cache_write: 0 });

        ingest(&mut model, who, &records[5], Path::new("/checkout"));
        assert_eq!(model.usage.len(), 3);
        assert_eq!(usage(&model, 5), Tokens { input: 100, output: 5, ..Tokens::default() });
    }

    #[test]
    fn codex_usage_survives_split_ingest_and_reset() {
        let (mut model, who) = usage_model();
        let (mut single_pass, _) = usage_model();
        let records = usage_records();
        let ingest_batch = |model: &mut Model, batch: &[Value]| {
            for v in batch {
                ingest(model, who, v, Path::new("/checkout"));
            }
        };
        let same_usage = |model: &Model, expected: &Model| {
            assert_eq!(model.usage.len(), expected.usage.len());
            for (key, want) in &expected.usage {
                let got = &model.usage[key];
                assert_eq!(
                    (got.at, got.time_evidence, &got.model, got.tokens, &got.cwd),
                    (want.at, want.time_evidence, &want.model, want.tokens, &want.cwd)
                );
            }
        };
        ingest_batch(&mut single_pass, &records);
        ingest_batch(&mut model, &records[..2]);
        let bytes = rmp_serde::to_vec(&model).unwrap();
        let mut model: Model = rmp_serde::from_slice(&bytes).unwrap();
        ingest_batch(&mut model, &records[2..]);
        same_usage(&model, &single_pass);

        // Clear after the first snapshot: a stale matching total would skip it on reread.
        let (mut fresh, _) = usage_model();
        ingest_batch(&mut fresh, &records[..2]);
        fresh.clear_participant_data(who);
        assert!(fresh.usage.is_empty());
        ingest_batch(&mut fresh, &records);
        same_usage(&fresh, &single_pass);
        model.clear_participant_data(who);
        ingest_batch(&mut model, &records);
        same_usage(&model, &single_pass);
    }

    #[test]
    fn codex_tool_stats_count_response_items_not_history_events() {
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let dir = Path::new("/nonexistent/codex/sessions");
        let who = ensure_participant(&mut model, &dir.join("rollout-stats.jsonl"), dir);
        for v in [
            record(1, "response_item", json!({"type":"function_call","name":"exec_command","call_id":"c1"})),
            record(2, "response_item", json!({"type":"custom_tool_call","name":"apply_patch","call_id":"c2"})),
            record(3, "response_item", json!({"type":"web_search_call","id":"w1"})),
            record(4, "response_item", json!({"type":"web_search_call"})),
            record(5, "event_msg", json!({"type":"exec_command_end","call_id":"c1"})),
            record(
                6,
                "event_msg",
                json!({"type":"item_completed","item":{"type":"CommandExecution","id":"item1","status":"completed"}}),
            ),
        ] {
            ingest(&mut model, who, &v, dir);
        }
        assert_eq!(model.tool_calls.len(), 3);
        for (id, tool, start) in [("c1", "bash", t(1)), ("c2", "edit", t(2)), ("w1", "web_search", t(3))] {
            let call = &model.tool_calls[&(who.0, id.into())];
            assert_eq!(call.tool, tool);
            assert_eq!(call.start, start);
        }
    }

    #[test]
    fn argv_scripts_unwrap_shells_and_quote_other_commands() {
        for (argv, expected) in [
            (json!(["/bin/zsh", "-lc", "ssh h ls"]), "ssh h ls"),
            (json!(["bash", "-c", "ssh h uptime", "extra"]), "ssh h uptime"),
            (json!(["sh", "-lc", "ssh h pwd"]), "ssh h pwd"),
            (json!(["ssh", "h", "ls"]), "ssh h ls"),
            (json!(["fish", "-c", "ssh h ls"]), "fish -c 'ssh h ls'"),
            (
                json!(["python3", "scripts/build assets.py", "it's", "a\nb"]),
                r"python3 'scripts/build assets.py' 'it'\''s' $'a\nb'",
            ),
            (json!([]), ""),
        ] {
            assert_eq!(argv_script(argv.as_array().unwrap()), expected);
        }
    }

    #[test]
    fn paginated_commands_infer_terminal_agent_scripts_and_read_only_on_success() {
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let dir = Path::new("/nonexistent/codex/sessions");
        let who = ensure_participant(&mut model, &dir.join("rollout-remote-items.jsonl"), dir);
        for (id, status, source) in [
            ("success", "completed", "unified_exec_startup"),
            ("failure", "failed", "unified_exec_startup"),
            ("running", "inProgress", "unified_exec_startup"),
            ("user", "completed", "user_shell"),
            ("user-failed", "failed", "user_shell"),
        ] {
            ingest(
                &mut model,
                who,
                &record(
                    9,
                    "event_msg",
                    json!({
                        "type":"item_completed","started_at_ms":t(3).timestamp_millis(),
                        "completed_at_ms":t(7).timestamp_millis(),
                        "item":{"type":"CommandExecution","id":id,"status":status,"source":source,
                            "command":["/bin/zsh","-lc","ssh h ls"],"cwd":"/Users/x/proj",
                            "parsed_cmd":[{"type":"read","path":"a.rs"}]}
                    }),
                ),
                dir,
            );
        }
        assert_eq!(model.events.len(), 3);
        for id in ["success", "failure"] {
            let event = model
                .events
                .iter()
                .find(|event| event.scope == Scope::Remote && event.tool_call_id.as_deref() == Some(id))
                .unwrap();
            assert_eq!(event.rel, Path::new("ssh://h"));
            assert_eq!(event.source, TouchSource::Inferred);
            assert_eq!(event.kind, TouchKind::Read);
            assert_eq!((event.start, event.end), (t(3), t(7)));
            assert_eq!(model.call(who, id).unwrap().tool, "bash");
            assert_eq!(model.call(who, id).unwrap().input, "ssh h ls");
        }
        let read = model.events.iter().find(|event| matches!(event.source, TouchSource::Tool(_))).unwrap();
        assert_eq!(read.tool_call_id.as_deref(), Some("success"));
        assert_eq!(read.rel, Path::new("a.rs"));
        for id in ["running", "user", "user-failed"] {
            assert!(model.call(who, id).is_none());
        }
    }

    #[test]
    fn paginated_shell_writes_use_the_command_cwd_and_keep_heredoc_content() {
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let dir = Path::new("/nonexistent/codex/sessions");
        let who = ensure_participant(&mut model, &dir.join("rollout-shell.jsonl"), dir);
        for (id, status, target) in [("success", "completed", "out.txt"), ("failure", "failed", "partial.txt")] {
            ingest(
                &mut model,
                who,
                &record(
                    9,
                    "event_msg",
                    json!({"type":"item_completed","item":{
                        "type":"CommandExecution","id":id,"status":status,"cwd":"/Users/x/proj",
                        "command":["/bin/zsh","-lc",format!("cat > {target} <<'EOF'\nx\nEOF")]
                    }}),
                ),
                dir,
            );
        }
        assert_eq!(model.events.len(), 2);
        for (event, target) in model.events.iter().zip(["out.txt", "partial.txt"]) {
            assert_eq!(event.source, TouchSource::Tool("shell".into()));
            assert_eq!(event.scope, Scope::Project(0));
            assert_eq!(event.rel, Path::new(target));
            assert!(matches!(&event.detail, EventDetail::Written { content } if &**content == "x\n"));
        }
    }

    #[test]
    fn command_history_modes_select_producers_and_legacy_errors_overwrite_wrappers() {
        let base = std::env::temp_dir().join(format!("antty-codex-test-remote-history-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        for mode in ["legacy", "paginated"] {
            let file = base.join(format!("rollout-{mode}.jsonl"));
            fs::write(
                &file,
                record(0, "session_meta", json!({"id":mode,"cwd":base,"history_mode":mode})).to_string() + "\n",
            )
            .unwrap();
            let mut model = Model::new(vec![base.clone()]);
            let who = ensure_participant(&mut model, &file, &base);
            ingest(
                &mut model,
                who,
                &record(
                    3,
                    "response_item",
                    json!({
                        "type":"custom_tool_call","name":"exec","call_id":"legacy","input":"tools.exec_command({cmd: 'ssh h ls'})"
                    }),
                ),
                &base,
            );
            ingest(
                &mut model,
                who,
                &record(
                    7,
                    "event_msg",
                    json!({
                        "type":"exec_command_end","call_id":"legacy","command":["/bin/bash","-lc","ssh h ls"],
                        "exit_code":1,"status":"failed"
                    }),
                ),
                &base,
            );
            ingest(
                &mut model,
                who,
                &record(
                    9,
                    "event_msg",
                    json!({
                        "type":"item_completed","item":{"type":"CommandExecution","id":"paginated",
                            "status":"failed","source":"unified_exec_startup","command":["ssh","h","ls"]}
                    }),
                ),
                &base,
            );
            assert_eq!(model.events.len(), 1);
            let event = &model.events[0];
            assert_eq!(event.tool_call_id.as_deref(), Some(mode));
            assert_eq!(event.rel, Path::new("ssh://h"));
            assert_eq!(event.source, TouchSource::Inferred);
            assert_eq!(model.call(who, mode).unwrap().input, "ssh h ls");
            if mode == "legacy" {
                assert_eq!((event.start, event.end), (t(3), t(7)));
                assert!(model.call(who, "paginated").is_none());
                ingest(
                    &mut model,
                    who,
                    &record(
                        11,
                        "event_msg",
                        json!({
                            "type":"exec_command_end","call_id":"no-window",
                            "command":["/bin/zsh","-lc","ssh other ls; echo hi > legacy.txt"],"exit_code":1
                        }),
                    ),
                    &base,
                );
                assert_eq!((model.events[1].start, model.events[1].end), (t(11), t(11)));
                assert_eq!(model.call(who, "no-window").unwrap().input, "ssh other ls; echo hi > legacy.txt");
                let write = &model.events[2];
                assert_eq!(write.source, TouchSource::Tool("shell".into()));
                assert_eq!(write.scope, Scope::Project(0));
                assert_eq!(write.rel, Path::new("legacy.txt"));
                assert_eq!((write.start, write.end), (t(11), t(11)));
            } else {
                assert_eq!(model.call(who, "legacy").unwrap().input, "tools.exec_command({cmd: 'ssh h ls'})");
            }
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn ingest_builds_prompts_events_windows_and_spans() {
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let dir = Path::new("/nonexistent/codex/sessions");
        let who = ensure_participant(&mut model, &dir.join("rollout-p1.jsonl"), dir);
        let mut ingest_at = |sec, ty, payload| ingest(&mut model, who, &record(sec, ty, payload), dir);
        ingest_at(0, "session_meta", json!({"cwd":"/Users/x/proj"}));
        ingest_at(0, "event_msg", json!({"type":"task_started"}));
        ingest_at(
            1,
            "event_msg",
            json!({"type":"item_completed", "item":{"type":"UserMessage",
            "content":[{"type":"text","text":"make files"}]}}),
        );
        ingest_at(2, "response_item", json!({"type":"custom_tool_call","name":"exec","call_id":"c1"}));
        ingest_at(
            3,
            "event_msg",
            json!({"type":"item_completed", "item":{"type":"CommandExecution",
            "id":"read1","status":"completed","source":"unified_exec_startup",
            "cwd":"file:///Users/x/proj/sub%20dir",
            "parsed_cmd":[{"type":"read","cmd":"cat a.rs","name":"a.rs","path":"a.rs"}]}}),
        );
        ingest_at(4, "response_item", json!({"type":"custom_tool_call_output","call_id":"c1"}));
        ingest_at(
            5,
            "event_msg",
            json!({"type":"item_completed", "item":{"type":"FileChange","id":"edit1",
            "status":"completed","changes":{
                "new.rs":{"type":"add","content":"hi\n"},
                "/Users/x/proj/b.rs":{"type":"update","unified_diff":"@@ -1 +1 @@","move_path":"/Users/x/proj/c.rs"},
                "gone.rs":{"type":"delete","content":"old\n"}
            }}}),
        );
        ingest_at(
            6,
            "event_msg",
            json!({"type":"item_completed", "item":{"type":"FileChange",
            "status":"failed","changes":{"failed.rs":{"type":"add","content":"no"}}}}),
        );
        ingest_at(
            7,
            "event_msg",
            json!({"type":"item_completed", "item":{"type":"WebSearch",
            "query":"rust tui","action":{"type":"search"}}}),
        );
        ingest_at(
            8,
            "event_msg",
            json!({"type":"item_completed", "item":{"type":"WebSearch",
            "action":{"type":"open_page","url":"https://example.com"}}}),
        );
        ingest_at(
            9,
            "event_msg",
            json!({"type":"patch_apply_end", "success":true, "call_id":"legacy",
            "changes":{"legacy.rs":{"type":"add","content":"legacy"}}}),
        );
        ingest_at(20, "event_msg", json!({"type":"task_complete"}));
        assert_eq!(model.prompts.len(), 1);
        assert_eq!(model.prompts[0].at, t(1));
        assert_eq!(model.sessions[0].cwd, Path::new("/Users/x/proj"));
        assert_eq!(model.events.len(), 8);
        let read = &model.events[0];
        assert_eq!(read.rel, Path::new("sub dir/a.rs"));
        assert_eq!(read.scope, Scope::Project(0));
        assert_eq!(read.source, TouchSource::Tool("read".into()));
        assert_eq!(read.kind, TouchKind::Read);
        let events = |rel: &str| model.events.iter().filter(|e| e.rel == Path::new(rel)).collect::<Vec<_>>();
        let b = events("b.rs");
        assert_eq!(b.len(), 2);
        assert!(matches!(&b[0].detail, EventDetail::Diff(diff) if diff == "@@ -1 +1 @@"));
        assert!(
            matches!(&b[1].detail, EventDetail::Moved { to } if *to == crate::moves::FileTarget::project(0, "c.rs"))
        );
        assert!(matches!(&events("new.rs")[0].detail, EventDetail::Written { content } if &**content == "hi\n"));
        assert!(matches!(&events("gone.rs")[0].detail, EventDetail::Removed));
        assert!(matches!(&events("legacy.rs")[0].detail, EventDetail::Written { content } if &**content == "legacy"));
        assert_eq!(events("rust tui")[0].scope, Scope::WebSearch);
        assert!(matches!(&events("rust tui")[0].detail, EventDetail::Search { sources } if sources.is_empty()));
        assert_eq!(events("https://example.com")[0].scope, Scope::WebFetch);
        assert_eq!(events("new.rs")[0].content.as_ref().and_then(|c| c.before.clone()), Some(ContentState::Absent));
        assert_eq!(model.tool_windows.len(), 1);
        assert_eq!(model.call(who, "c1").unwrap().tool, "bash");
        assert_eq!(model.tool_windows[0].start, t(2));
        assert_eq!(model.tool_windows[0].end, Some(t(4)));
        flush_dirty_spans(&mut model, 30);
        assert_eq!(model.spans.iter().map(|s| (s.start, s.end)).collect::<Vec<_>>(), vec![(t(0), t(20))]);
    }

    #[test]
    fn shell_call_inputs_are_captured_by_payload_type() {
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let dir = Path::new("/nonexistent/codex/sessions");
        let who = ensure_participant(&mut model, &dir.join("rollout-inputs.jsonl"), dir);
        let cases = [
            (
                json!({"type":"custom_tool_call","name":"exec","call_id":"custom",
                "input":"const r = await tools.exec_command({cmd: 'ls'});"}),
                "const r = await tools.exec_command({cmd: 'ls'});",
            ),
            (
                json!({"type":"function_call","name":"exec_command","call_id":"cmd",
                "arguments":"{\"cmd\":\"ls\\npwd\",\"command\":\"ignored\"}"}),
                "ls\npwd",
            ),
            (
                json!({"type":"function_call","name":"shell","call_id":"argv",
                "arguments":"{\"command\":[\"sh\",\"-c\",\"pwd\"]}"}),
                "sh -c pwd",
            ),
            (
                json!({"type":"function_call","name":"shell_command","call_id":"string",
                "arguments":"{\"command\":\"pwd\"}"}),
                "pwd",
            ),
            (
                json!({"type":"function_call","name":"exec_command","call_id":"raw",
                "arguments":"not JSON"}),
                "not JSON",
            ),
            (
                json!({"type":"local_shell_call","call_id":"local",
                "action":{"command":["/bin/sh","-c","ls"]}}),
                "/bin/sh -c ls",
            ),
            (json!({"type":"local_shell_call","call_id":"missing"}), ""),
        ];
        for (payload, expected) in cases {
            let id = payload["call_id"].as_str().unwrap().to_string();
            ingest(&mut model, who, &record(1, "response_item", payload), dir);
            let call = model.call(who, &id).unwrap();
            assert_eq!(call.tool, "bash");
            assert_eq!(call.input, expected);
        }
    }

    #[test]
    fn legacy_mcp_begin_captures_arguments_and_respects_history_mode() {
        let base = std::env::temp_dir().join(format!("antty-codex-test-mcp-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        for mode in ["legacy", "paginated"] {
            let file = base.join(format!("rollout-{mode}.jsonl"));
            fs::write(
                &file,
                record(0, "session_meta", json!({"id":mode,"cwd":base,"history_mode":mode})).to_string() + "\n",
            )
            .unwrap();
            let mut model = Model::new(vec![base.clone()]);
            let who = ensure_participant(&mut model, &file, &base);
            for (id, args) in [("m1", json!({"title":"x"})), ("m2", Value::Null)] {
                let v = record(
                    3,
                    "event_msg",
                    json!({"type":"mcp_tool_call_begin","call_id":id,
                    "invocation":{"server":"github","tool":"create_issue","arguments":args}}),
                );
                ingest(&mut model, who, &v, &base);
                ingest(&mut model, who, &v, &base);
                if mode == "legacy" {
                    let call = model.call(who, id).unwrap();
                    assert_eq!(call.tool, "mcp:github/create_issue");
                    assert_eq!(call.input, if args.is_null() { String::new() } else { args.to_string() });
                } else {
                    assert!(model.call(who, id).is_none());
                }
            }
            assert_eq!(model.tool_windows.len(), if mode == "legacy" { 2 } else { 0 });
            assert!(model.tool_windows.iter().all(|w| w.start == t(3) && w.end.is_none()));
            assert!(model.events.is_empty());
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn legacy_mcp_results_emit_success_and_close_error_windows() {
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let dir = Path::new("/nonexistent/codex/sessions");
        let who = ensure_participant(&mut model, &dir.join("rollout-mcp-results.jsonl"), dir);
        for (id, result) in [
            ("success", json!({"Ok":{"content":[]}})),
            ("transport-error", json!({"Err":"x"})),
            ("tool-error", json!({"Ok":{"content":[],"isError":true}})),
        ] {
            let invocation = json!({"server":"github","tool":"create_issue","arguments":{"title":"x"}});
            ingest(
                &mut model,
                who,
                &record(
                    3,
                    "event_msg",
                    json!({
                        "type":"mcp_tool_call_begin","call_id":id,"invocation":invocation
                    }),
                ),
                dir,
            );
            ingest(
                &mut model,
                who,
                &record(
                    7,
                    "event_msg",
                    json!({
                        "type":"mcp_tool_call_end","call_id":id,"invocation":invocation,"result":result
                    }),
                ),
                dir,
            );
        }
        assert_eq!(model.events.len(), 1);
        let event = &model.events[0];
        assert_eq!(event.who, who);
        assert_eq!(event.scope, Scope::Mcp);
        assert_eq!(event.rel, Path::new("github/create_issue"));
        assert_eq!(event.kind, TouchKind::Read);
        assert_eq!(event.source, TouchSource::Tool("mcp".into()));
        assert_eq!(event.tool_call_id.as_deref(), Some("success"));
        assert_eq!((event.start, event.end), (t(3), t(7)));
        assert!(matches!(event.detail, EventDetail::None));
        assert_eq!(model.tool_windows.len(), 3);
        assert!(model.tool_windows.iter().all(|w| w.start == t(3) && w.end == Some(t(7))));
        assert_eq!(model.call(who, "success").unwrap().input, json!({"title":"x"}).to_string());

        ingest(
            &mut model,
            who,
            &record(
                9,
                "event_msg",
                json!({
                    "type":"mcp_tool_call_end","call_id":"no-begin",
                    "invocation":{"server":"github","tool":"list_issues"},"result":{"Ok":{"content":[]}}
                }),
            ),
            dir,
        );
        assert_eq!(model.events.len(), 2);
        assert_eq!((model.events[1].start, model.events[1].end), (t(9), t(9)));
        assert_eq!(model.events[1].rel, Path::new("github/list_issues"));
    }

    #[test]
    fn paginated_mcp_items_capture_terminal_windows_and_skip_in_progress() {
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let dir = Path::new("/nonexistent/codex/sessions");
        let who = ensure_participant(&mut model, &dir.join("rollout-mcp-items.jsonl"), dir);
        for (id, status, args) in [
            ("success", "completed", json!({"title":"x"})),
            ("failure", "failed", Value::Null),
            ("running", "inProgress", json!({"title":"pending"})),
        ] {
            ingest(
                &mut model,
                who,
                &record(
                    9,
                    "event_msg",
                    json!({
                        "type":"item_completed","started_at_ms":t(3).timestamp_millis(),
                        "completed_at_ms":t(7).timestamp_millis(),
                        "item":{"type":"McpToolCall","id":id,"server":"github","tool":"create_issue",
                            "arguments":args,"status":status}
                    }),
                ),
                dir,
            );
            if status != "inProgress" {
                let call = model.call(who, id).unwrap();
                assert_eq!(call.tool, "mcp:github/create_issue");
                assert_eq!(call.input, args.to_string());
            }
        }
        assert_eq!(model.events.len(), 1);
        let event = &model.events[0];
        assert_eq!(event.who, who);
        assert_eq!(event.scope, Scope::Mcp);
        assert_eq!(event.rel, Path::new("github/create_issue"));
        assert_eq!(event.kind, TouchKind::Read);
        assert_eq!(event.source, TouchSource::Tool("mcp".into()));
        assert_eq!(event.tool_call_id.as_deref(), Some("success"));
        assert_eq!((event.start, event.end), (t(3), t(7)));
        assert!(matches!(event.detail, EventDetail::None));
        assert_eq!(model.tool_windows.len(), 2);
        assert!(model.tool_windows.iter().all(|w| w.start == t(3) && w.end == Some(t(7))));
        assert!(model.call(who, "running").is_none());
    }

    #[test]
    fn declared_history_mode_avoids_duplicate_mcp_calls() {
        let base = std::env::temp_dir().join(format!("antty-codex-test-mcp-history-{}", std::process::id()));
        fs::create_dir_all(&base).unwrap();
        for mode in ["legacy", "paginated"] {
            let file = base.join(format!("rollout-{mode}.jsonl"));
            fs::write(
                &file,
                record(0, "session_meta", json!({"id":mode,"cwd":base,"history_mode":mode})).to_string() + "\n",
            )
            .unwrap();
            let mut model = Model::new(vec![base.clone()]);
            let who = ensure_participant(&mut model, &file, &base);
            for (sec, payload) in [
                (
                    3,
                    json!({"type":"mcp_tool_call_begin","call_id":"legacy",
                    "invocation":{"server":"github","tool":"create_issue","arguments":{"title":"legacy"}}}),
                ),
                (
                    7,
                    json!({"type":"mcp_tool_call_end","call_id":"legacy",
                    "invocation":{"server":"github","tool":"create_issue"},"result":{"Ok":{"content":[]}}}),
                ),
                (
                    9,
                    json!({"type":"item_completed","started_at_ms":t(4).timestamp_millis(),
                    "completed_at_ms":t(8).timestamp_millis(),
                    "item":{"type":"McpToolCall","id":"paginated","server":"github","tool":"create_issue",
                        "arguments":{"title":"paginated"},"status":"completed"}}),
                ),
            ] {
                ingest(&mut model, who, &record(sec, "event_msg", payload), &base);
            }
            assert_eq!(model.events.len(), 1);
            assert_eq!(model.events[0].tool_call_id.as_deref(), Some(mode));
            assert_eq!(model.events[0].scope, Scope::Mcp);
            assert_eq!(model.tool_windows.len(), 1);
            let window = &model.tool_windows[0];
            let expected = if mode == "legacy" { (t(3), Some(t(7))) } else { (t(4), Some(t(8))) };
            assert_eq!((window.start, window.end), expected);
            assert_eq!(model.call(who, mode).unwrap().input, json!({"title":mode}).to_string());
            let ignored = if mode == "legacy" { "paginated" } else { "legacy" };
            assert!(model.call(who, ignored).is_none());
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn turn_end_closes_open_windows_and_restart_does_not_bridge() {
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let dir = Path::new("/nonexistent/codex/sessions");
        let who = ensure_participant(&mut model, &dir.join("rollout-p2.jsonl"), dir);
        for (sec, ty, payload) in [
            (0, "event_msg", json!({"type":"task_started"})),
            (1, "response_item", json!({"type":"function_call","name":"exec_command","call_id":"c2"})),
            (5, "event_msg", json!({"type":"turn_aborted"})),
            (10, "event_msg", json!({"type":"task_started"})),
            (12, "event_msg", json!({"type":"token_count"})),
            (50, "event_msg", json!({"type":"task_started"})),
            (55, "event_msg", json!({"type":"task_complete"})),
        ] {
            ingest(&mut model, who, &record(sec, ty, payload), dir);
        }
        assert_eq!(model.tool_windows[0].end, Some(t(5)));
        flush_dirty_spans(&mut model, 1);
        assert_eq!(
            model.spans.iter().map(|s| (s.start, s.end)).collect::<Vec<_>>(),
            vec![(t(0), t(5)), (t(10), t(12)), (t(50), t(55))]
        );
    }

    #[test]
    fn declared_history_mode_avoids_duplicate_prompts_and_file_changes() {
        let base = std::env::temp_dir().join(format!("antty-codex-test-history-{}", std::process::id()));
        let dir = base.join("codex/sessions/2026/01/01");
        let project = base.join("project");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&project).unwrap();
        let project = project.canonicalize().unwrap();
        for (mode, id) in [("paginated", "p1"), ("legacy", "l1")] {
            let records = [
                record(0, "session_meta", json!({"id":id,"cwd":project,"history_mode":mode})),
                record(
                    1,
                    "event_msg",
                    json!({"type":"item_completed",
                    "item":{"type":"UserMessage","content":[{"type":"text","text":"create x"}]}}),
                ),
                record(1, "event_msg", json!({"type":"user_message","message":"create x"})),
                record(
                    2,
                    "event_msg",
                    json!({"type":"item_completed",
                    "item":{"type":"FileChange","id":"c1","status":"completed",
                        "changes":{"x.txt":{"type":"add","content":"X"}}}}),
                ),
                record(
                    2,
                    "event_msg",
                    json!({"type":"patch_apply_end","call_id":"c1","success":true,
                    "changes":{"x.txt":{"type":"add","content":"X"}}}),
                ),
            ];
            let file = dir.join(format!("rollout-2026-01-01T00-00-00-{id}.jsonl"));
            fs::write(file, records.iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        }
        let mut model = Model::new(vec![project.clone()]);
        crate::sessions::load_blocking(
            &mut model,
            crate::sessions::Harness::Codex,
            &base.join("codex/sessions"),
            &project,
            30,
        );
        assert_eq!(model.sessions.len(), 2);
        assert_eq!(model.prompts.len(), 2);
        assert_eq!(model.events.len(), 2);
        assert!(model.events.iter().all(|e| e.rel == Path::new("x.txt")));
        for session in &model.sessions {
            let who = session.main;
            assert_eq!(
                model.prompts.iter().filter(|p| p.session == model.participants[who.0].session.unwrap()).count(),
                1
            );
            assert_eq!(model.events.iter().filter(|e| e.who == who).count(), 1);
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn discovery_scan_subagents_and_titles() {
        let base = std::env::temp_dir().join(format!("antty-codex-test-discovery-{}", std::process::id()));
        let dir = base.join("codex/sessions/2026/01/01");
        let project = base.join("project");
        fs::create_dir_all(&dir).unwrap();
        fs::create_dir_all(&project).unwrap();
        let project = project.canonicalize().unwrap();
        let sessions = base.join("codex/sessions");
        let file = |stamp: &str, id: &str| dir.join(format!("rollout-2026-01-01T{stamp}-{id}.jsonl"));
        let main = file("00-00-00", "p1");
        let child = file("00-01-00", "k1");
        let decoy = file("00-02-00", "d1");
        let partial = file("00-03-00", "z9");
        let meta = |id: &str, cwd: &Path, source: Value| {
            record(0, "session_meta", json!({"id":id,"cwd":cwd,"source":source})).to_string()
        };
        fs::write(&main, format!("{}\n", meta("p1", &project, json!("cli")))).unwrap();
        fs::write(
            &child,
            format!(
                "{}\n",
                meta(
                    "k1",
                    &project,
                    json!({"subagent":{"thread_spawn":{
            "parent_thread_id":"p1","agent_nickname":"worker","agent_role":"explorer"}}})
                )
            ),
        )
        .unwrap();
        fs::write(&decoy, format!("{}\n", meta("d1", Path::new("/elsewhere"), json!("cli")))).unwrap();
        fs::write(dir.join("notes.jsonl"), format!("{}\n", meta("n1", &project, json!("cli")))).unwrap();
        fs::write(&partial, meta("z9", &project, json!("cli"))).unwrap();
        let index = base.join("codex/session_index.jsonl");
        fs::write(&index, "{\"id\":\"p1\",\"thread_name\":\"First\"}\n{\"id\":\"p1\",\"thread_name\":\"Renamed\"}\n")
            .unwrap();
        assert_eq!(rollouts_by_cwd(&sessions)[&project], vec![main.clone(), child.clone()]);
        File::options().append(true).open(&partial).unwrap().write_all(b"\n").unwrap();
        assert_eq!(rollouts_by_cwd(&sessions)[&project], vec![main.clone(), child.clone(), partial]);
        let mut model = Model::new(vec![project]);
        let p = ensure_participant(&mut model, &main, &sessions);
        let k = ensure_participant(&mut model, &child, &sessions);
        assert_eq!(model.participants[k.0].kind, ParticipantKind::Subagent);
        assert_eq!(model.participants[k.0].label, "worker");
        assert_eq!(model.participants[k.0].parent, Some(p));
        assert_eq!(model.participants[k.0].session, model.participants[p.0].session);
        assert_eq!(model.sessions[0].title, "Renamed");
        File::options()
            .append(true)
            .open(&index)
            .unwrap()
            .write_all(b"{\"id\":\"p1\",\"thread_name\":\"Final\"}\n")
            .unwrap();
        ingest(&mut model, p, &record(20, "event_msg", json!({"type":"task_complete"})), &sessions);
        assert_eq!(model.sessions[0].title, "Final");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn script_run_paginated_completions_select_agent_attempts_by_source_status_and_cwd() {
        use crate::script_runs::RunOutcome;

        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let dir = Path::new("/nonexistent/codex/sessions");
        let who = ensure_participant(&mut model, &dir.join("rollout-script-runs.jsonl"), dir);
        let item = |id: &str, fields: Value| {
            let mut item = json!({"type":"CommandExecution","id":id,"source":"unified_exec_startup"});
            for (key, value) in fields.as_object().unwrap() {
                item[key.as_str()] = value.clone();
            }
            record(
                9,
                "event_msg",
                json!({"type":"item_completed","started_at_ms":t(3).timestamp_millis(),
                    "completed_at_ms":t(7).timestamp_millis(),"item":item}),
            )
        };
        let cwd = "/Users/x/proj";
        for v in [
            item(
                "ok",
                json!({"status":"completed","exit_code":0,"cwd":cwd,"command":["python3","tools/build assets.py"]}),
            ),
            item("failed", json!({"status":"failed","cwd":cwd,"command":["/bin/zsh","-lc","./helper.sh --fast"]})),
            item("exit", json!({"status":"completed","exit_code":2,"cwd":cwd,"command":["node","x.js"]})),
            item(
                "stdin",
                json!({"status":"completed","source":"unified_exec_interaction","interaction_input":"y\n",
                    "cwd":cwd,"command":["python3","a.py"]}),
            ),
            item("user", json!({"status":"completed","source":"user_shell","cwd":cwd,"command":["python3","a.py"]})),
            item("eval", json!({"status":"completed","cwd":cwd,"command":["python3","-c","print(1)"]})),
            item("running", json!({"status":"inProgress","cwd":cwd,"command":["python3","a.py"]})),
            // No recorded or session cwd: a relative operand never falls back to the first root.
            item("no-cwd", json!({"status":"completed","command":["python3","a.py"]})),
            item("absolute", json!({"status":"completed","command":["python3","/tmp/antty-script-run.py"]})),
        ] {
            ingest(&mut model, who, &v, dir);
        }
        assert_eq!(model.script_runs.len(), 4);
        let run = |id: &str| &model.script_runs[&(who.0, id.to_owned())];
        let ok = run("ok");
        assert_eq!(ok.target.scope, Scope::Project(0));
        assert_eq!(ok.target.rel, Path::new("tools/build assets.py"));
        assert_eq!((ok.start, ok.end, ok.time_evidence), (t(3), t(7), TimeEvidence::Recorded));
        assert_eq!(ok.outcome, RunOutcome::Completed);
        assert_eq!(ok.cwd.as_deref(), Some(Path::new(cwd)));
        assert_eq!(run("failed").target.rel, Path::new("helper.sh"));
        assert_eq!(run("failed").outcome, RunOutcome::Failed);
        assert_eq!(run("exit").outcome, RunOutcome::Failed);
        let absolute = run("absolute");
        assert_eq!(absolute.target.scope, Scope::Session(0));
        assert_eq!(absolute.target.rel, Path::new("/tmp/antty-script-run.py"));
        assert_eq!(absolute.cwd, None);
        assert_eq!(
            model.call(who, "ok").unwrap().input,
            "python3 'tools/build assets.py'",
            "argument boundaries survive"
        );
    }

    #[test]
    fn script_run_legacy_completions_use_call_cwd_skip_stdin_and_never_alias_ids() {
        use crate::script_runs::RunOutcome;

        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let dir = Path::new("/nonexistent/codex/sessions");
        let who = ensure_participant(&mut model, &dir.join("rollout-script-runs-legacy.jsonl"), dir);
        let end = |sec, id: &str, fields: Value| {
            let mut payload = json!({"type":"exec_command_end","call_id":id});
            for (key, value) in fields.as_object().unwrap() {
                payload[key.as_str()] = value.clone();
            }
            record(sec, "event_msg", payload)
        };
        for v in [
            record(
                1,
                "response_item",
                json!({"type":"function_call","name":"exec_command","call_id":"c1",
                    "arguments":"{\"cmd\":\"python3 run.py\",\"workdir\":\"/Users/x/proj/sub\"}"}),
            ),
            record(
                2,
                "response_item",
                json!({"type":"function_call","name":"write_stdin","call_id":"s1",
                    "arguments":"{\"session_id\":1,\"chars\":\"y\\n\"}"}),
            ),
            end(4, "c1", json!({"command":["/bin/bash","-lc","python3 run.py"],"exit_code":1,"status":"failed"})),
            end(
                5,
                "s1",
                json!({"command":["/bin/bash","-lc","python3 run.py"],"source":"unified_exec_interaction",
                    "interaction_input":"y\n","exit_code":0,"status":"completed","cwd":"/Users/x/proj"}),
            ),
            end(6, "u1", json!({"command":["python3","/tmp/antty-legacy.py"]})),
            end(8, "d1", json!({"command":["python3","/tmp/a.py"],"exit_code":0})),
            end(8, "d1", json!({"command":["python3","/tmp/a.py"],"exit_code":0})),
            end(9, "d2", json!({"command":["python3","/tmp/a.py"],"exit_code":0})),
            end(9, "d2", json!({"command":["python3","/tmp/b.py"],"exit_code":0})),
        ] {
            ingest(&mut model, who, &v, dir);
        }
        let run = |id: &str| model.script_runs.get(&(who.0, id.to_owned()));
        let c1 = run("c1").unwrap();
        assert_eq!((&c1.target.scope, c1.target.rel.as_path()), (&Scope::Project(0), Path::new("sub/run.py")));
        assert_eq!(c1.cwd.as_deref(), Some(Path::new("/Users/x/proj/sub")));
        assert_eq!((c1.start, c1.end, c1.outcome), (t(1), t(4), RunOutcome::Failed));
        assert!(run("s1").is_none());
        assert_eq!(run("u1").unwrap().outcome, RunOutcome::Unknown);
        assert_eq!(run("u1").unwrap().target.scope, Scope::Session(0));
        assert_eq!(run("d1").unwrap().outcome, RunOutcome::Completed);
        // Conflicting targets for one completion ID link neither.
        assert!(run("d2").is_none());
        assert_eq!(model.script_runs.len(), 3);
    }
}
