use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::model::{
    self, EventDetail, FileEvent, Model, ParticipantId, ParticipantKind, Pending, ProjectRoot, Prompt, Scope,
    TouchKind, TouchSource, Ts,
};
use crate::shell::{ShellCall, push_shell};

// ---------------------------------------------------------------------------
// path normalization
// ---------------------------------------------------------------------------

const SELECTOR_CHARS: &str = "0123456789,-+";

fn strip_one_selector(p: &str) -> &str {
    let Some(idx) = p.rfind(':') else { return p };
    let suffix = &p[idx + 1..];
    let is_keyword = matches!(suffix, "raw" | "img" | "conflicts");
    let is_range = !suffix.is_empty()
        && suffix.chars().all(|c| SELECTOR_CHARS.contains(c))
        && suffix.chars().next().map(|c| c.is_ascii_digit() || c == '-').unwrap_or(false);
    if is_keyword || is_range { &p[..idx] } else { p }
}

fn strip_selector(p: &str) -> &str {
    strip_one_selector(strip_one_selector(p))
}

fn lexical_clean(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out: Vec<Component> = Vec::new();
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                let can_pop = matches!(out.last(), Some(Component::Normal(_)));
                if can_pop {
                    out.pop();
                } else {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out.iter().collect()
}

/// Turn a raw tool-arg path string into an absolute, lexically-cleaned path: strip any
/// selector/query suffix, expand a leading `~`, and join a relative path against `file_cwd`.
/// None for a URL/tool-device target (anything containing `://`).
fn absolutize(raw: &str, file_cwd: &Path) -> Option<PathBuf> {
    if raw.contains("://") {
        return None;
    }
    let without_query = raw.split('?').next().unwrap_or(raw);
    let stripped = strip_selector(without_query);
    let expanded: PathBuf = if let Some(rest) = stripped.strip_prefix("~/") {
        let home = std::env::var("HOME").ok()?;
        Path::new(&home).join(rest)
    } else if stripped == "~" {
        PathBuf::from(std::env::var("HOME").ok()?)
    } else {
        PathBuf::from(stripped)
    };
    let joined = if expanded.is_absolute() { expanded } else { file_cwd.join(expanded) };
    Some(lexical_clean(&joined))
}

/// Resolve a tool-arg path string to a project-root-relative path, or None if it
/// falls outside every project root (or is a URL / tool device target).
pub fn normalize(raw: &str, file_cwd: &Path, roots: &[ProjectRoot]) -> Option<(usize, PathBuf)> {
    model::project_rel(roots, &absolutize(raw, file_cwd)?)
}

/// Absolute roots under which a file is considered "temporary": `/tmp`, `/private/tmp`, the
/// process's own temp dir, and (on macOS, where `TMPDIR` typically resolves under `/var/folders`
/// which is itself a symlink to `/private/var/folders`) that dir's `/private`-prefixed twin.
fn temp_roots() -> &'static [PathBuf] {
    static ROOTS: std::sync::LazyLock<Vec<PathBuf>> = std::sync::LazyLock::new(|| {
        let mut roots = vec![PathBuf::from("/tmp"), PathBuf::from("/private/tmp")];
        let env_tmp = lexical_clean(&std::env::temp_dir());
        if let Some(s) = env_tmp.to_str()
            && let Some(rest) = s.strip_prefix("/var/")
        {
            roots.push(PathBuf::from(format!("/private/var/{rest}")));
        }
        roots.push(env_tmp);
        roots
    });
    &ROOTS
}

/// Classify a tool path (argument or result path) for participant `who`: which section it
/// belongs to and the `FileEvent.rel` to store. None for other internal schemes (omp://,
/// xd://, agent://, artifact://, skill://, …), http(s) (handled by the `read` arm), and
/// unresolvable paths.
pub(crate) fn locate(model: &Model, who: ParticipantId, raw: &str, file_cwd: &Path) -> Option<(Scope, PathBuf)> {
    if let Some(rest) = raw.strip_prefix("ssh://") {
        let without_query = rest.split('?').next().unwrap_or(rest);
        let clean = strip_selector(without_query);
        let (host, path) = clean.split_once('/')?;
        if host.is_empty() || path.trim_matches('/').is_empty() {
            return None;
        }
        return Some((Scope::Remote, PathBuf::from(format!("ssh://{host}/{path}"))));
    }
    if let Some(rest) = raw.strip_prefix("local://") {
        let s = model.participants[who.0].session?;
        let without_query = rest.split('?').next().unwrap_or(rest);
        let name = strip_selector(without_query);
        if name.is_empty() {
            return None;
        }
        return Some((Scope::Session(s), model.sessions[s].file.with_extension("").join("local").join(name)));
    }
    if let Some((root, rel)) = normalize(raw, file_cwd, &model.roots) {
        return Some((Scope::Project(root), rel));
    }
    let abs = absolutize(raw, file_cwd)?;
    if let Some((s, _)) = model.session_dir_split(&abs) {
        return Some((Scope::Session(s), abs));
    }
    if let Some(s) = model.participants[who.0].session
        && temp_roots().iter().any(|t| abs.starts_with(t))
    {
        return Some((Scope::Session(s), abs));
    }
    Some((Scope::External, abs))
}

pub(crate) fn mcp_label(server: &str, tool: &str) -> String {
    format!("mcp:{server}/{tool}")
}

pub(crate) fn split_mcp_name(name: &str) -> (String, String) {
    let rest = name.strip_prefix("mcp__").unwrap_or(name);
    let (server, tool) = rest.split_once("__").unwrap_or(("mcp", rest));
    (server.to_string(), tool.to_string())
}

pub(crate) fn push_mcp_event(
    model: &mut Model,
    who: ParticipantId,
    id: &str,
    server: &str,
    tool: &str,
    start: Ts,
    end: Ts,
) {
    model.events.push(FileEvent {
        who,
        rel: PathBuf::from(format!("{server}/{tool}")),
        scope: Scope::Mcp,
        kind: TouchKind::Read,
        source: TouchSource::Tool("mcp".into()),
        start,
        end,
        tool_call_id: Some(id.into()),
        detail: EventDetail::None,
    });
}

// ---------------------------------------------------------------------------
// timestamps
// ---------------------------------------------------------------------------

pub(crate) fn parse_ts_iso(s: &str) -> Option<Ts> {
    chrono::DateTime::parse_from_rfc3339(s).ok().map(|dt| dt.with_timezone(&chrono::Utc))
}

pub(crate) fn parse_ts_ms(n: i64) -> Ts {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(n).unwrap_or_else(chrono::Utc::now)
}

// ---------------------------------------------------------------------------
// span bookkeeping
// ---------------------------------------------------------------------------

pub(crate) fn push_raw_interval(model: &mut Model, who: ParticipantId, start: Ts, end: Ts) {
    let (start, end) = if start <= end { (start, end) } else { (end, start) };
    model.raw_intervals.entry(who.0).or_default().push((start, end));
    model.dirty_spans.insert(who.0);
}

fn recompute_spans(model: &mut Model, who: ParticipantId, idle_gap: i64) {
    model.spans.retain(|s| s.who != who);
    let Some(intervals) = model.raw_intervals.get(&who.0) else {
        return;
    };
    let mut sorted = intervals.clone();
    sorted.sort_by_key(|(s, _)| *s);
    let mut merged: Vec<(Ts, Ts)> = Vec::new();
    let gap = chrono::Duration::seconds(idle_gap);
    for (s, e) in sorted {
        if let Some(last) = merged.last_mut()
            && s - last.1 <= gap
        {
            if e > last.1 {
                last.1 = e;
            }
            continue;
        }
        merged.push((s, e));
    }
    for (s, e) in merged {
        model.spans.push(crate::model::Span { who, start: s, end: e });
    }
}

/// Recompute spans for every participant marked dirty since the last flush, then clear the
/// dirty set. Call once per ingested batch (`Msg::Records`)
/// rather than once per interval: `recompute_spans` re-sorts and re-merges a participant's
/// entire history each time, so batching avoids quadratic work across a large historical file.
pub fn flush_dirty_spans(model: &mut Model, idle_gap: i64) {
    let dirty: Vec<usize> = model.dirty_spans.drain().collect();
    for idx in dirty {
        recompute_spans(model, ParticipantId(idx), idle_gap);
    }
}

// ---------------------------------------------------------------------------
// top-level dispatch
// ---------------------------------------------------------------------------

/// Ingest one parsed jsonl line for participant `who`. Tolerant of schema drift:
/// unrecognized types/shapes are no-ops rather than errors.
pub fn ingest(model: &mut Model, who: ParticipantId, v: &Value, idle_gap: i64) {
    let ty = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let is_exit = ty == "custom" && v.get("customType").and_then(|c| c.as_str()) == Some("session_exit");
    if let Some(session_idx) = model.participants[who.0].session {
        if let Some(ts) = v.get("timestamp").and_then(|x| x.as_str()).and_then(parse_ts_iso)
            && ts > model.sessions[session_idx].last_seen
        {
            model.sessions[session_idx].last_seen = ts;
        }
        // A session can be resumed after a clean exit (another `session_exit` follows later in
        // the same file); any non-exit activity after one means it's live again.
        if !is_exit {
            model.sessions[session_idx].end = None;
        }
    }
    match ty {
        "title" => ingest_title_slot(model, who, v),
        "session" => ingest_session_header(model, who, v),
        "title_change" => ingest_title_change(model, who, v),
        "custom" => ingest_custom(model, who, v),
        "message" => ingest_message(model, who, v, idle_gap),
        _ => {}
    }
}

/// Physical line 1 of every session file: a padded `{"type":"title",...}` slot that omp
/// rewrites in place. It carries the session's real title from the start, before any
/// `title_change` entry exists.
fn ingest_title_slot(model: &mut Model, who: ParticipantId, v: &Value) {
    if model.participants[who.0].kind != ParticipantKind::Main {
        return;
    }
    let Some(session_idx) = model.participants[who.0].session else {
        return;
    };
    if let Some(title) = v.get("title").and_then(|x| x.as_str())
        && !title.is_empty()
    {
        model.sessions[session_idx].title = title.to_string();
    }
}

fn ingest_session_header(model: &mut Model, who: ParticipantId, v: &Value) {
    if let Some(cwd) = v.get("cwd").and_then(|x| x.as_str()) {
        model.note_root_alias(Path::new(cwd));
    }
    // Subagent/advisor files carry their own `session` header too, sharing the parent's
    // session_idx; only the Main participant's header should set the shared id/cwd/start.
    if model.participants[who.0].kind != ParticipantKind::Main {
        return;
    }
    let Some(session_idx) = model.participants[who.0].session else {
        return;
    };
    if let Some(id) = v.get("id").and_then(|x| x.as_str()) {
        model.sessions[session_idx].id = id.to_string();
    }
    if let Some(cwd) = v.get("cwd").and_then(|x| x.as_str()) {
        model.sessions[session_idx].cwd = PathBuf::from(cwd);
    }
    if let Some(ts) = v.get("timestamp").and_then(|x| x.as_str()).and_then(parse_ts_iso) {
        model.sessions[session_idx].start = ts;
    }
}

fn ingest_title_change(model: &mut Model, who: ParticipantId, v: &Value) {
    if model.participants[who.0].kind != ParticipantKind::Main {
        return;
    }
    let Some(session_idx) = model.participants[who.0].session else {
        return;
    };
    if let Some(title) = v.get("title").and_then(|x| x.as_str())
        && !title.is_empty()
    {
        model.sessions[session_idx].title = title.to_string();
    }
}

fn omp_call_input(tool: &str, args: &Value) -> String {
    if args.is_null() {
        return String::new();
    }
    let field = match tool {
        "bash" => "command",
        "eval" => "code",
        "write" => "content",
        _ => return args.to_string(),
    };
    args.get(field).and_then(Value::as_str).map(str::to_owned).unwrap_or_else(|| args.to_string())
}

fn omp_window_label(tool: &str, args: &Value) -> Option<String> {
    match tool {
        "bash" | "eval" | "ast_edit" | "lsp" => Some(tool.to_string()),
        "write" => args
            .get("path")
            .and_then(Value::as_str)
            .and_then(|path| path.strip_prefix("xd://"))
            .map(|device| device.split(['?', '/']).next().unwrap_or(device).to_string()),
        name if name.starts_with("mcp__") => Some(name.to_string()),
        _ => None,
    }
}

/// Leaf name for an omp `eval` cell under its session's `eval/` dir: local start time,
/// the cell's `title` (else `i`), and an extension from `language`.
fn eval_cell_name(args: &Value, start: Ts) -> String {
    let ext = match args.get("language").and_then(Value::as_str) {
        Some("py") => "py",
        Some("js") => "js",
        _ => "txt",
    };
    let label = ["title", "i"]
        .into_iter()
        .filter_map(|key| args.get(key).and_then(Value::as_str))
        .map(str::trim)
        .find(|label| !label.is_empty())
        .unwrap_or("");
    session_cell_name(label, ext, start)
}

/// Leaf name for source captured from a tool call under its session directory.
pub(crate) fn session_cell_name(label: &str, ext: &str, start: Ts) -> String {
    let label: String = label
        .trim()
        .chars()
        .map(|c| match c {
            '/' | '\\' => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .take(60)
        .collect();
    let label = label.trim();
    let time = start.with_timezone(&chrono::Local).format("%H:%M:%S");
    if label.is_empty() { format!("{time}.{ext}") } else { format!("{time} {label}.{ext}") }
}

fn omp_tool_name(tool: &str) -> &str {
    if tool.starts_with("mcp__") { "mcp" } else { tool }
}

fn ingest_custom(model: &mut Model, who: ParticipantId, v: &Value) {
    match v.get("customType").and_then(|x| x.as_str()).unwrap_or("") {
        "tool_execution_start" => {
            let data = v.get("data").cloned().unwrap_or(Value::Null);
            let Some(tool_call_id) = data.get("toolCallId").and_then(|x| x.as_str()) else {
                return;
            };
            let tool = data.get("toolName").and_then(|x| x.as_str()).unwrap_or("").to_string();
            let started_at = data
                .get("startedAt")
                .and_then(|x| x.as_str())
                .and_then(parse_ts_iso)
                .or_else(|| v.get("timestamp").and_then(|x| x.as_str()).and_then(parse_ts_iso))
                .unwrap_or_else(chrono::Utc::now);
            model.record_tool_call(who, tool_call_id, omp_tool_name(&tool), started_at);
            let new_args = data.get("args").cloned().unwrap_or(Value::Null);
            let key = (who.0, tool_call_id.to_string());
            // Assistant arguments are authoritative; start records can contain only
            // partial arguments (or none at all).
            let args = match model.pending_tools.get(&key) {
                Some(existing) if !existing.args.is_null() => existing.args.clone(),
                _ => new_args,
            };
            if let Some(label) = omp_window_label(&tool, &args) {
                model.open_window(who, tool_call_id, label, started_at, omp_call_input(&tool, &args));
            }
            model.pending_tools.insert(key, Pending { tool, args, start: started_at });
        }
        "session_exit" => {
            let Some(session_idx) = model.participants[who.0].session else {
                return;
            };
            if let Some(recorded_at) =
                v.get("data").and_then(|d| d.get("recordedAt")).and_then(|x| x.as_str()).and_then(parse_ts_iso)
            {
                model.sessions[session_idx].end = Some(recorded_at);
            }
        }
        _ => {}
    }
}

fn ingest_message(model: &mut Model, who: ParticipantId, v: &Value, idle_gap: i64) {
    let Some(msg) = v.get("message") else { return };
    match msg.get("role").and_then(|x| x.as_str()).unwrap_or("") {
        "assistant" => ingest_assistant(model, who, v, msg, idle_gap),
        "toolResult" => ingest_tool_result(model, who, v, msg, idle_gap),
        "user" => ingest_user(model, who, msg),
        _ => {}
    }
}

fn ingest_assistant(model: &mut Model, who: ParticipantId, v: &Value, msg: &Value, _idle_gap: i64) {
    let start_ms = msg.get("timestamp").and_then(|x| x.as_i64());
    let end_ms = msg.get("completedAt").and_then(|x| x.as_i64());
    if let (Some(s), Some(e)) = (start_ms, end_ms) {
        push_raw_interval(model, who, parse_ts_ms(s), parse_ts_ms(e));
    }
    let entry_ts = v
        .get("timestamp")
        .and_then(|x| x.as_str())
        .and_then(parse_ts_iso)
        .or_else(|| start_ms.map(parse_ts_ms))
        .unwrap_or_else(chrono::Utc::now);
    let Some(content) = msg.get("content").and_then(|c| c.as_array()) else {
        return;
    };
    for block in content {
        if block.get("type").and_then(|t| t.as_str()) != Some("toolCall") {
            continue;
        }
        let Some(id) = block.get("id").and_then(|x| x.as_str()) else {
            continue;
        };
        let key = (who.0, id.to_string());
        if let Some(pending) = model.pending_tools.get_mut(&key) {
            if let Some(args) = block.get("arguments").filter(|args| !args.is_null()) {
                pending.args = args.clone();
            }
            if let Some(call) = model.calls.get_mut(&key) {
                call.input = omp_call_input(&pending.tool, &pending.args);
            }
            continue;
        }
        let tool = block.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
        model.record_tool_call(who, id, omp_tool_name(&tool), entry_ts);
        let args = block.get("arguments").cloned().unwrap_or(Value::Null);
        model.pending_tools.insert(key, Pending { tool, args, start: entry_ts });
    }
}

fn ingest_user(model: &mut Model, who: ParticipantId, msg: &Value) {
    if model.participants[who.0].kind != ParticipantKind::Main {
        return;
    }
    if msg.get("attribution").and_then(|x| x.as_str()) != Some("user") {
        return;
    }
    let Some(session_idx) = model.participants[who.0].session else {
        return;
    };
    let at = msg.get("timestamp").and_then(|x| x.as_i64()).map(parse_ts_ms).unwrap_or_else(chrono::Utc::now);
    model.prompts.push(Prompt { at, session: session_idx });
}

/// Paths a `read` result reports having actually read, in preference order:
/// `details.meta.source.value` when `details.meta.source.type == "path"`, else
/// `details.resolvedPath`, else every non-null string in `details.displayReadTargetLinks`
/// (multi-target reads). These are absolute, so they don't depend on the session header's
/// `cwd`, which omp rewrites for the whole file when a session is `/move`d. Empty when the
/// result carries none of them.
fn read_result_paths(details: &Value) -> Vec<String> {
    if let Some("path") =
        details.get("meta").and_then(|m| m.get("source")).and_then(|s| s.get("type")).and_then(|t| t.as_str())
        && let Some(value) =
            details.get("meta").and_then(|m| m.get("source")).and_then(|s| s.get("value")).and_then(|v| v.as_str())
    {
        return vec![value.to_string()];
    }
    if let Some(resolved) = details.get("resolvedPath").and_then(|x| x.as_str()) {
        return vec![resolved.to_string()];
    }
    if let Some(links) = details.get("displayReadTargetLinks").and_then(|x| x.as_array()) {
        let paths: Vec<String> = links.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect();
        if !paths.is_empty() {
            return paths;
        }
    }
    Vec::new()
}

fn ingest_tool_result(model: &mut Model, who: ParticipantId, v: &Value, msg: &Value, _idle_gap: i64) {
    let Some(tool_call_id) = msg.get("toolCallId").and_then(|x| x.as_str()).map(|s| s.to_string()) else {
        return;
    };
    let key = (who.0, tool_call_id.clone());
    let Some(pending) = model.pending_tools.remove(&key) else {
        return;
    };
    let end_ts = msg
        .get("timestamp")
        .and_then(|x| x.as_i64())
        .map(parse_ts_ms)
        .or_else(|| v.get("timestamp").and_then(|x| x.as_str()).and_then(parse_ts_iso))
        .unwrap_or_else(chrono::Utc::now);
    push_raw_interval(model, who, pending.start, end_ts);

    model.close_window(who, &tool_call_id, end_ts);
    if let Some(call) = model.calls.get_mut(&key) {
        call.input = omp_call_input(&pending.tool, &pending.args);
    }
    let details = msg.get("details").cloned().unwrap_or(Value::Null);
    if pending.tool == "write"
        && details.pointer("/xdev/tool").and_then(Value::as_str) == Some("resolve")
        && let Some(tool) = details.pointer("/xdev/inner/sourceToolName").and_then(Value::as_str)
    {
        let input = [
            details.pointer("/xdev/inner/label").and_then(Value::as_str),
            details.pointer("/xdev/args/reason").and_then(Value::as_str),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n");
        model.record_call(who, &tool_call_id, tool.to_string(), input);
    }
    if let Some(raw_tool) = pending.tool.strip_prefix("mcp__") {
        let server = details.get("serverName").and_then(Value::as_str).unwrap_or("mcp");
        let tool = details.get("mcpToolName").and_then(Value::as_str).unwrap_or(raw_tool);
        model.record_call(who, &tool_call_id, mcp_label(server, tool), pending.args.to_string());
    }
    let session_idx = model.participants[who.0].session;
    let file_cwd = session_idx.map(|i| model.sessions[i].cwd.clone()).unwrap_or_else(|| model.roots[0].path.clone());
    if pending.tool == "bash"
        && let Some(script) = pending.args.get("command").and_then(Value::as_str)
    {
        crate::remote::push_inferred(model, who, &tool_call_id, script, pending.start, end_ts);
        let cwd = pending.args.get("cwd").and_then(Value::as_str).map(|p| file_cwd.join(p));
        let assigns = details
            .pointer("/trace/history")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|entry| entry.get("kind").and_then(Value::as_str) == Some("CmdExpanded"))
            .flat_map(|entry| entry.get("assigns").and_then(Value::as_array).into_iter().flatten())
            .filter_map(|pair| {
                let [name, value] = pair.as_array()?.as_slice() else { return None };
                Some((name.as_str()?.to_owned(), value.as_str()?.to_owned()))
            })
            .collect::<Vec<_>>();
        push_shell(
            model,
            who,
            ShellCall {
                id: &tool_call_id,
                script,
                cwd: cwd.as_deref().unwrap_or(&file_cwd),
                label: pending.args.get("i").and_then(Value::as_str).unwrap_or_default(),
                assigns: &assigns,
                start: pending.start,
                end: end_ts,
            },
        );
    }
    if pending.tool == "eval"
        && let Some(s) = model.participants[who.0].session
        && let Some(code) = pending.args.get("code").and_then(Value::as_str)
    {
        let rel =
            model.sessions[s].file.with_extension("").join("eval").join(eval_cell_name(&pending.args, pending.start));
        model.events.push(FileEvent {
            who,
            rel,
            scope: Scope::Session(s),
            kind: TouchKind::Write,
            source: TouchSource::Tool("eval".to_string()),
            start: pending.start,
            end: end_ts,
            tool_call_id: Some(tool_call_id.clone()),
            detail: EventDetail::Written { content: code.to_owned() },
        });
    }

    if msg.get("isError").and_then(|x| x.as_bool()).unwrap_or(false) {
        return;
    }
    if let Some(raw_tool) = pending.tool.strip_prefix("mcp__") {
        let server = details.get("serverName").and_then(Value::as_str).unwrap_or("mcp");
        let tool = details.get("mcpToolName").and_then(Value::as_str).unwrap_or(raw_tool);
        push_mcp_event(model, who, &tool_call_id, server, tool, pending.start, end_ts);
        return;
    }

    match pending.tool.as_str() {
        "read" => {
            if details.get("isDirectory").and_then(|x| x.as_bool()).unwrap_or(false) {
                return;
            }
            let path_arg = pending.args.get("path").and_then(|x| x.as_str());
            if path_arg.is_some_and(|p| p.starts_with("http://") || p.starts_with("https://")) {
                let url = details.get("url").and_then(|x| x.as_str()).or(path_arg).unwrap_or_default();
                model.events.push(FileEvent {
                    who,
                    rel: PathBuf::from(url),
                    scope: Scope::WebFetch,
                    kind: TouchKind::Read,
                    source: TouchSource::Tool("read".to_string()),
                    start: pending.start,
                    end: end_ts,
                    tool_call_id: Some(tool_call_id.clone()),
                    detail: EventDetail::None,
                });
                return;
            }
            let mut paths = read_result_paths(&details);
            if paths.is_empty() {
                let Some(path_arg) = path_arg else {
                    return;
                };
                paths.push(path_arg.to_string());
            }
            for p in &paths {
                let Some((scope, rel)) = locate(model, who, p, &file_cwd) else {
                    continue;
                };
                model.events.push(FileEvent {
                    who,
                    rel,
                    scope,
                    kind: TouchKind::Read,
                    source: TouchSource::Tool("read".to_string()),
                    start: pending.start,
                    end: end_ts,
                    tool_call_id: Some(tool_call_id.clone()),
                    detail: EventDetail::None,
                });
            }
        }
        "write" => {
            let path_str = details
                .get("resolvedPath")
                .and_then(|x| x.as_str())
                .or_else(|| pending.args.get("path").and_then(|x| x.as_str()));
            let Some(path_str) = path_str else { return };
            let Some((scope, rel)) = locate(model, who, path_str, &file_cwd) else {
                return;
            };
            let content = pending.args.get("content").and_then(|x| x.as_str()).unwrap_or("").to_string();
            model.record_snapshot(scope, &rel, end_ts, content.clone());
            model.events.push(FileEvent {
                who,
                rel,
                scope,
                kind: TouchKind::Write,
                source: TouchSource::Tool("write".to_string()),
                start: pending.start,
                end: end_ts,
                tool_call_id: Some(tool_call_id),
                detail: EventDetail::Written { content },
            });
        }
        "web_search" => {
            let Some(query) = pending.args.get("query").and_then(|x| x.as_str()) else {
                return;
            };
            let query = query.replace(['\n', '\r'], " ");
            let sources: Vec<(String, String)> = details
                .get("response")
                .and_then(|r| r.get("sources"))
                .and_then(|s| s.as_array())
                .into_iter()
                .flatten()
                .filter_map(|s| {
                    let url = s.get("url").and_then(|u| u.as_str())?;
                    let title = s.get("title").and_then(|t| t.as_str()).unwrap_or("");
                    Some((title.to_string(), url.to_string()))
                })
                .collect();
            model.events.push(FileEvent {
                who,
                rel: PathBuf::from(query),
                scope: Scope::WebSearch,
                kind: TouchKind::Read,
                source: TouchSource::Tool("web_search".to_string()),
                start: pending.start,
                end: end_ts,
                tool_call_id: Some(tool_call_id),
                detail: EventDetail::Search { sources },
            });
        }
        "edit" => {
            ingest_edit_result(model, who, &pending, &tool_call_id, end_ts, &details, &file_cwd);
        }
        _ => {}
    }
}

struct EditBlock {
    path: String,
    body: String,
    mv: Option<String>,
    rem: bool,
}

/// A line `[PATH#XXXX]` (4 hex chars) opens a block; `MV <dest>` / `REM` within it are ops.
fn header_path(line: &str) -> Option<String> {
    let line = line.trim_end();
    if !line.starts_with('[') || !line.ends_with(']') {
        return None;
    }
    let inner = &line[1..line.len() - 1];
    let hash = inner.rfind('#')?;
    let tag = &inner[hash + 1..];
    if tag.len() == 4 && tag.chars().all(|c| c.is_ascii_hexdigit()) { Some(inner[..hash].to_string()) } else { None }
}

fn parse_edit_input_headers(input: &str) -> Vec<EditBlock> {
    let mut blocks = Vec::new();
    let mut current: Option<EditBlock> = None;
    for line in input.lines() {
        if let Some(path) = header_path(line) {
            if let Some(b) = current.take() {
                blocks.push(b);
            }
            current = Some(EditBlock { path, body: String::new(), mv: None, rem: false });
            continue;
        }
        if let Some(b) = current.as_mut() {
            if let Some(dest) = line.strip_prefix("MV ") {
                b.mv = Some(dest.trim().to_string());
            } else if line.trim() == "REM" {
                b.rem = true;
            } else {
                if !b.body.is_empty() {
                    b.body.push('\n');
                }
                b.body.push_str(line);
            }
        }
    }
    if let Some(b) = current.take() {
        blocks.push(b);
    }
    blocks
}

fn ingest_edit_result(
    model: &mut Model,
    who: ParticipantId,
    pending: &Pending,
    tool_call_id: &str,
    end: Ts,
    details: &Value,
    file_cwd: &Path,
) {
    let start = pending.start;
    if let Some(per_file) = details.get("perFileResults").and_then(|x| x.as_array()) {
        for entry in per_file {
            let Some(path_str) = entry.get("path").and_then(|x| x.as_str()) else {
                continue;
            };
            let Some((scope, rel)) = locate(model, who, path_str, file_cwd) else {
                continue;
            };
            if let (Some(old), Some(new)) =
                (entry.get("oldText").and_then(|x| x.as_str()), entry.get("newText").and_then(|x| x.as_str()))
            {
                model.record_snapshot(scope, &rel, start, old.to_string());
                model.record_snapshot(scope, &rel, end, new.to_string());
            }
            let diff = entry.get("diff").and_then(|x| x.as_str()).unwrap_or("").to_string();
            model.events.push(FileEvent {
                who,
                rel,
                scope,
                kind: TouchKind::Write,
                source: TouchSource::Tool("edit".to_string()),
                start,
                end,
                tool_call_id: Some(tool_call_id.to_string()),
                detail: EventDetail::Diff(diff),
            });
        }
        return;
    }
    if let Some(path_str) = details.get("path").and_then(|x| x.as_str()) {
        if let Some((scope, rel)) = locate(model, who, path_str, file_cwd) {
            if let (Some(old), Some(new)) =
                (details.get("oldText").and_then(|x| x.as_str()), details.get("newText").and_then(|x| x.as_str()))
            {
                model.record_snapshot(scope, &rel, start, old.to_string());
                model.record_snapshot(scope, &rel, end, new.to_string());
            }
            let diff = details.get("diff").and_then(|x| x.as_str()).unwrap_or("").to_string();
            model.events.push(FileEvent {
                who,
                rel,
                scope,
                kind: TouchKind::Write,
                source: TouchSource::Tool("edit".to_string()),
                start,
                end,
                tool_call_id: Some(tool_call_id.to_string()),
                detail: EventDetail::Diff(diff),
            });
        }
        return;
    }
    let Some(input) = pending.args.get("input").and_then(|x| x.as_str()) else {
        return;
    };
    for block in parse_edit_input_headers(input) {
        let Some((scope, rel)) = locate(model, who, &block.path, file_cwd) else {
            continue;
        };
        let detail = if block.rem { EventDetail::Removed } else { EventDetail::Diff(block.body.clone()) };
        model.events.push(FileEvent {
            who,
            rel: rel.clone(),
            scope,
            kind: TouchKind::Write,
            source: TouchSource::Tool("edit".to_string()),
            start,
            end,
            tool_call_id: Some(tool_call_id.to_string()),
            detail,
        });
        if let Some(dest) = &block.mv
            && let Some((_, to_rel)) = locate(model, who, dest, file_cwd)
        {
            model.events.push(FileEvent {
                who,
                rel,
                scope,
                kind: TouchKind::Write,
                source: TouchSource::Tool("edit".to_string()),
                start,
                end,
                tool_call_id: Some(tool_call_id.to_string()),
                detail: EventDetail::Moved { to: to_rel },
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ParticipantKind;
    use std::path::Path;

    fn root() -> PathBuf {
        PathBuf::from("/Users/x/projects/tools/hlit")
    }

    fn roots(r: &Path) -> Vec<ProjectRoot> {
        Model::new(vec![r.to_path_buf()]).roots
    }

    #[test]
    fn normalize_strips_line_selector() {
        let r = root();
        assert_eq!(
            normalize("renderer/effect.js:33-343", &r, &roots(&r)),
            Some((0, PathBuf::from("renderer/effect.js")))
        );
    }

    #[test]
    fn normalize_strips_chained_selector_and_raw() {
        let r = root();
        assert_eq!(normalize("a.md:5-16,960-973:raw", &r, &roots(&r)), Some((0, PathBuf::from("a.md"))));
    }

    #[test]
    fn normalize_rejects_urls() {
        let r = root();
        assert_eq!(normalize("local://x.md", &r, &roots(&r)), None);
    }

    #[test]
    fn normalize_rejects_outside_root() {
        let r = root();
        assert_eq!(normalize("/tmp/x", &r, &roots(&r)), None);
    }

    #[test]
    fn normalize_expands_tilde() {
        // normalize() is purely lexical; the directory need not exist on disk.
        let home = std::env::var("HOME").unwrap();
        let root = PathBuf::from(&home).join("projects/x");
        assert_eq!(normalize("~/projects/x/a.txt", &root, &roots(&root)), Some((0, PathBuf::from("a.txt"))));
    }

    #[test]
    fn normalize_cleans_dotdot() {
        let r = root();
        let cwd = r.join("renderer");
        assert_eq!(normalize("../scripts/check.mjs", &cwd, &roots(&r)), Some((0, PathBuf::from("scripts/check.mjs"))));
    }

    #[test]
    fn normalize_strips_query_suffix() {
        let r = root();
        let cwd = r.join("docs/demo");
        assert_eq!(
            normalize("hlit_demo.gif?q=Does this GIF show the current UI?", &cwd, &roots(&r)),
            Some((0, PathBuf::from("docs/demo/hlit_demo.gif")))
        );
    }

    #[test]
    fn normalize_resolves_via_root_alias() {
        // e.g. root canonicalized to /private/tmp/x, but the session's own (uncanonicalized)
        // cwd and every tool arg still say /tmp/x.
        let root = PathBuf::from("/private/tmp/x");
        let alias = PathBuf::from("/tmp/x");
        let mut roots = roots(&root);
        roots[0].aliases.push(alias.clone());
        assert_eq!(normalize("a.txt", &alias, &roots), Some((0, PathBuf::from("a.txt"))));
    }

    fn model_with_main(root: PathBuf) -> (Model, ParticipantId) {
        let mut model = Model::new(vec![root.clone()]);
        let file = root.join("session.jsonl");
        let who = model.get_or_create_participant(&file, ParticipantKind::Main, "main".into(), None, None);
        let idx = model.sessions.len();
        model.sessions.push(crate::model::Session {
            file,
            id: String::new(),
            title: "(untitled)".into(),
            cwd: root,
            start: chrono::Utc::now(),
            last_seen: chrono::DateTime::<chrono::Utc>::MIN_UTC,
            end: None,
            main: who,
        });
        model.participants[who.0].session = Some(idx);
        (model, who)
    }

    #[test]
    fn omp_tool_stats_count_assistant_and_start_records_once() {
        let (mut model, who) = model_with_main(root());
        let assistant = serde_json::json!({
            "type":"message","timestamp":"2026-01-01T00:00:00Z",
            "message":{"role":"assistant","content":[
                {"type":"toolCall","id":"t1","name":"bash"},
                {"type":"toolCall","id":"t2","name":"mcp__github__create_issue"}
            ]}
        });
        let start = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t1","toolName":"bash","startedAt":"2026-01-01T00:00:01Z"}
        });
        ingest(&mut model, who, &assistant, 30);
        ingest(&mut model, who, &start, 30);
        assert_eq!(model.tool_calls.len(), 2);
        let bash = &model.tool_calls[&(who.0, "t1".into())];
        assert_eq!(bash.tool, "bash");
        assert_eq!(bash.start, parse_ts_iso("2026-01-01T00:00:00Z").unwrap());
        assert_eq!(model.tool_calls[&(who.0, "t2".into())].tool, "mcp");
    }

    #[test]
    fn locate_distinguishes_session_worktree_from_absolute_other_worktree() {
        let a = PathBuf::from("/projects/repo");
        let b = PathBuf::from("/projects/repo-feature");
        let (mut model, who) = model_with_main(b.clone());
        model.roots = Model::new(vec![a.clone(), b.clone()]).roots;
        assert_eq!(
            locate(&model, who, "src/a.rs", &model.sessions[0].cwd),
            Some((Scope::Project(1), PathBuf::from("src/a.rs")))
        );
        assert_eq!(
            locate(&model, who, a.join("src/a.rs").to_str().unwrap(), &model.sessions[0].cwd),
            Some((Scope::Project(0), PathBuf::from("src/a.rs")))
        );
    }

    #[test]
    fn edit_details_path_produces_one_event() {
        let (mut model, who) = model_with_main(root());
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t1","toolName":"edit","startedAt":"2026-01-01T00:00:00.000Z","args":{"input":"[a.js#0000]\nPUT 1.=1:\n+x"}}
        });
        ingest(&mut model, who, &start_v, 30);
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"t1","toolName":"edit",
                "details":{"path":"/Users/x/projects/tools/hlit/a.js","diff":" 1|x\n","op":"update"},
                "isError":false,"timestamp":1735689600000i64
            }
        });
        ingest(&mut model, who, &result_v, 30);
        assert_eq!(model.events.len(), 1);
        assert_eq!(model.events[0].rel, Path::new("a.js"));
        assert!(matches!(model.events[0].detail, EventDetail::Diff(_)));
    }

    #[test]
    fn write_events_record_content_snapshots() {
        let (mut model, who) = model_with_main(root());
        let start1: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"w1","toolName":"write","startedAt":"2026-01-01T00:00:00.000Z","args":{"path":"a.js","content":"a\n"}}
        });
        ingest(&mut model, who, &start1, 30);
        let result1: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"w1","toolName":"write",
                "details":{},"isError":false,"timestamp":1767225601000i64
            }
        });
        ingest(&mut model, who, &result1, 30);

        let start2: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"w2","toolName":"write","startedAt":"2026-01-01T00:00:02.000Z","args":{"path":"a.js","content":"b\n"}}
        });
        ingest(&mut model, who, &start2, 30);
        let result2: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"w2","toolName":"write",
                "details":{},"isError":false,"timestamp":1767225603000i64
            }
        });
        ingest(&mut model, who, &result2, 30);

        assert_eq!(model.events.len(), 2);
        let rel = Path::new("a.js");
        let second_start = model.events[1].start;
        assert_eq!(model.snapshot_before(Scope::Project(0), rel, second_start), Some("a\n"));
        let d = crate::snapshot::unified("a\n", "b\n");
        assert!(d.contains("-a"));
        assert!(d.contains("+b"));
    }

    #[test]
    fn edit_old_new_text_records_both_snapshots() {
        let (mut model, who) = model_with_main(root());
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t5","toolName":"edit","startedAt":"2026-01-01T00:00:00.000Z","args":{"input":"[a.js#0000]\nPUT 1.=1:\n+x"}}
        });
        ingest(&mut model, who, &start_v, 30);
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"t5","toolName":"edit",
                "details":{
                    "path":"/Users/x/projects/tools/hlit/a.js",
                    "diff":" 1|x\n",
                    "oldText":"old\n",
                    "newText":"new\n"
                },
                "isError":false,"timestamp":1767225601000i64
            }
        });
        ingest(&mut model, who, &result_v, 30);
        assert_eq!(model.events.len(), 1);
        let rel = Path::new("a.js");
        let e = &model.events[0];
        let snaps = model.snapshots[0].get(rel).unwrap();
        assert_eq!(snaps.iter().find(|(t, _)| *t == e.start).map(|(_, c)| c.as_str()), Some("old\n"));
        assert_eq!(snaps.iter().find(|(t, _)| *t == e.end).map(|(_, c)| c.as_str()), Some("new\n"));
    }

    #[test]
    fn edit_per_file_results_produces_multiple_events() {
        let (mut model, who) = model_with_main(root());
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t2","toolName":"edit","startedAt":"2026-01-01T00:00:00.000Z","args":{"input":"…"}}
        });
        ingest(&mut model, who, &start_v, 30);
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"t2","toolName":"edit",
                "details":{"perFileResults":[
                    {"path":"/Users/x/projects/tools/hlit/a.js","diff":"+a"},
                    {"path":"/Users/x/projects/tools/hlit/b.js","diff":"+b"}
                ]},
                "isError":false,"timestamp":1735689600000i64
            }
        });
        ingest(&mut model, who, &result_v, 30);
        assert_eq!(model.events.len(), 2);
    }

    #[test]
    fn edit_input_header_fallback_with_mv() {
        let (mut model, who) = model_with_main(root());
        let input = "[old.js#ABCD]\nMV new.js\n";
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t3","toolName":"edit","startedAt":"2026-01-01T00:00:00.000Z","args":{"input": input}}
        });
        ingest(&mut model, who, &start_v, 30);
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"t3","toolName":"edit",
                "details":{},
                "isError":false,"timestamp":1735689600000i64
            }
        });
        ingest(&mut model, who, &result_v, 30);
        assert_eq!(model.events.len(), 2);
        assert_eq!(model.events[0].rel, Path::new("old.js"));
        assert!(matches!(model.events[1].detail, EventDetail::Moved { .. }));
    }

    #[test]
    fn error_edit_produces_no_event() {
        let (mut model, who) = model_with_main(root());
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t4","toolName":"edit","startedAt":"2026-01-01T00:00:00.000Z","args":{"input":"x"}}
        });
        ingest(&mut model, who, &start_v, 30);
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"t4","toolName":"edit",
                "details":{},
                "isError":true,"timestamp":1735689600000i64
            }
        });
        ingest(&mut model, who, &result_v, 30);
        assert_eq!(model.events.len(), 0);
    }

    #[test]
    fn agent_attribution_prompt_is_ignored() {
        let (mut model, who) = model_with_main(root());
        let v: Value = serde_json::json!({
            "type":"message",
            "message":{"role":"user","attribution":"agent","timestamp":1735689600000i64}
        });
        ingest(&mut model, who, &v, 30);
        assert_eq!(model.prompts.len(), 0);
    }

    #[test]
    fn user_attribution_prompt_is_recorded() {
        let (mut model, who) = model_with_main(root());
        let v: Value = serde_json::json!({
            "type":"message",
            "message":{"role":"user","attribution":"user","timestamp":1735689600000i64}
        });
        ingest(&mut model, who, &v, 30);
        assert_eq!(model.prompts.len(), 1);
    }

    #[test]
    fn title_slot_sets_initial_session_title() {
        let (mut model, who) = model_with_main(root());
        let v: Value = serde_json::json!({"type":"title","v":1,"title":"Set up repo, review files"});
        ingest(&mut model, who, &v, 30);
        assert_eq!(model.sessions[0].title, "Set up repo, review files");
    }

    #[test]
    fn subagent_session_header_does_not_overwrite_main_start_or_id() {
        let (mut model, main_who) = model_with_main(root());
        model.sessions[0].id = "main-id".to_string();
        let main_start = model.sessions[0].start;

        let sub_file = root().join("session/Sub.jsonl");
        let sub_who = model.get_or_create_participant(
            &sub_file,
            ParticipantKind::Subagent,
            "Sub".into(),
            Some(0),
            Some(main_who),
        );
        let header: Value = serde_json::json!({
            "type":"session","version":3,"id":"sub-id",
            "timestamp":"2099-01-01T00:00:00.000Z","cwd": root().to_string_lossy()
        });
        ingest(&mut model, sub_who, &header, 30);

        assert_eq!(model.sessions[0].id, "main-id");
        assert_eq!(model.sessions[0].start, main_start);
    }

    #[test]
    fn tool_execution_start_preserves_earlier_toolcall_args() {
        let (mut model, who) = model_with_main(root());
        let assistant: Value = serde_json::json!({
            "type":"message","timestamp":"2026-01-01T00:00:00.000Z",
            "message":{
                "role":"assistant","timestamp":1735689600000i64,
                "content":[{"type":"toolCall","id":"t1","name":"edit","arguments":{"input":"[a.js#0000]\nPUT 1.=1:\n+x"}}]
            }
        });
        ingest(&mut model, who, &assistant, 30);
        // tool_execution_start arrives with no `args` at all, as observed in real logs.
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t1","toolName":"edit","startedAt":"2026-01-01T00:00:00.500Z"}
        });
        ingest(&mut model, who, &start_v, 30);
        let pending = model.pending_tools.get(&(who.0, "t1".to_string())).expect("pending entry survives");
        assert_eq!(pending.args.get("input").and_then(|v| v.as_str()), Some("[a.js#0000]\nPUT 1.=1:\n+x"));
    }

    #[test]
    fn assistant_arguments_win_over_partial_start_in_either_order() {
        for assistant_first in [true, false] {
            for (tool, args, partial, expected) in [
                ("bash", serde_json::json!({"command":"ssh h ls\npwd"}), Value::Null, "ssh h ls\npwd"),
                (
                    "eval",
                    serde_json::json!({"code":"print('full')\nprint('input')"}),
                    serde_json::json!({"code":"partial"}),
                    "print('full')\nprint('input')",
                ),
                (
                    "write",
                    serde_json::json!({"path":"xd://ast_edit","content":"{\"full\":true}"}),
                    serde_json::json!({"path":"xd://ast_edit"}),
                    "{\"full\":true}",
                ),
            ] {
                let (mut model, who) = model_with_main(root());
                let assistant = serde_json::json!({
                    "type":"message","timestamp":"2026-01-01T00:00:01.000Z",
                    "message":{"role":"assistant","content":[
                        {"type":"toolCall","id":"t1","name":tool,"arguments":args}
                    ]}
                });
                let start = serde_json::json!({
                    "type":"custom","customType":"tool_execution_start",
                    "data":{"toolCallId":"t1","toolName":tool,
                        "startedAt":"2026-01-01T00:00:02.000Z","args":partial}
                });
                let records = if assistant_first { [&assistant, &start] } else { [&start, &assistant] };
                for record in records {
                    ingest(&mut model, who, record, 30);
                }
                let pending = &model.pending_tools[&(who.0, "t1".to_string())];
                assert_eq!(pending.args, args);
                assert_eq!(pending.tool, tool);
                assert_eq!(pending.start, parse_ts_iso("2026-01-01T00:00:02.000Z").unwrap());
                assert_eq!(omp_call_input(tool, &pending.args), expected);
                assert_eq!(model.tool_windows.len(), 1);
                let call = model.call(who, "t1").unwrap();
                assert_eq!(call.tool, if tool == "write" { "ast_edit" } else { tool });
                assert_eq!(call.input, expected);
                // Result-time refresh must happen even for failed calls.
                model.calls.get_mut(&(who.0, "t1".to_string())).unwrap().input.clear();
                let result = serde_json::json!({
                    "type":"message","timestamp":"2026-01-01T00:00:03.000Z",
                    "message":{"role":"toolResult","toolCallId":"t1","isError":true}
                });
                ingest(&mut model, who, &result, 30);
                assert_eq!(model.call(who, "t1").unwrap().input, expected);
                assert_eq!(model.tool_windows[0].end, parse_ts_iso("2026-01-01T00:00:03.000Z"));
                if tool == "bash" {
                    assert_eq!(model.events.len(), 1);
                    let event = &model.events[0];
                    assert_eq!(event.scope, Scope::Remote);
                    assert_eq!(event.rel, Path::new("ssh://h"));
                    assert_eq!(event.source, TouchSource::Inferred);
                    assert_eq!(event.tool_call_id.as_deref(), Some("t1"));
                    assert_eq!(event.start, parse_ts_iso("2026-01-01T00:00:02.000Z").unwrap());
                    assert_eq!(event.end, parse_ts_iso("2026-01-01T00:00:03.000Z").unwrap());
                } else if tool == "eval" {
                    assert_eq!(model.events.len(), 1);
                    assert_eq!(model.events[0].scope, Scope::Session(0));
                    match &model.events[0].detail {
                        EventDetail::Written { content } => assert_eq!(content, expected),
                        other => panic!("expected Written, got {other:?}"),
                    }
                } else {
                    assert!(model.events.is_empty());
                }
            }
        }
    }

    #[test]
    fn mutating_tool_window_labels_exclude_parent_tasks_and_plain_writes() {
        for tool in ["bash", "eval", "ast_edit", "lsp", "mcp__github_create_issue"] {
            assert_eq!(omp_window_label(tool, &Value::Null).as_deref(), Some(tool));
        }
        for path in ["xd://ast_edit", "xd://ast_edit?mode=x", "xd://ast_edit/subpath"] {
            assert_eq!(omp_window_label("write", &serde_json::json!({"path":path})).as_deref(), Some("ast_edit"));
        }
        assert_eq!(omp_window_label("task", &Value::Null), None);
        assert_eq!(omp_window_label("write", &serde_json::json!({"path":"a.txt"})), None);
        assert_eq!(split_mcp_name("mcp__github__create_issue"), ("github".into(), "create_issue".into()));
        assert_eq!(split_mcp_name("mcp__create_issue"), ("mcp".into(), "create_issue".into()));
    }

    #[test]
    fn resolve_results_relabel_provenance_even_on_errors() {
        for is_error in [false, true] {
            let (mut model, who) = model_with_main(root());
            let start = serde_json::json!({
                "type":"custom","customType":"tool_execution_start",
                "data":{"toolCallId":"r1","toolName":"write",
                    "startedAt":"2026-01-01T00:00:01.000Z",
                    "args":{"path":"xd://resolve","content":"original"}}
            });
            ingest(&mut model, who, &start, 30);
            assert_eq!(model.call(who, "r1").unwrap().tool, "resolve");
            let result = serde_json::json!({
                "type":"message","timestamp":"2026-01-01T00:00:02.000Z",
                "message":{"role":"toolResult","toolCallId":"r1","isError":is_error,
                    "details":{"xdev":{"tool":"resolve",
                        "inner":{"sourceToolName":"ast_edit","label":"change field"},
                        "args":{"reason":"approved"}}}}
            });
            ingest(&mut model, who, &result, 30);
            let call = model.call(who, "r1").unwrap();
            assert_eq!(call.tool, "ast_edit");
            assert_eq!(call.input, "change field\napproved");
            assert_eq!(model.tool_windows[0].end, parse_ts_iso("2026-01-01T00:00:02.000Z"));
            assert!(model.events.is_empty());
        }
    }

    #[test]
    fn mcp_results_preserve_provenance_and_emit_only_on_success() {
        for is_error in [false, true] {
            let (mut model, who) = model_with_main(root());
            let start = serde_json::json!({
                "type":"custom","customType":"tool_execution_start",
                "data":{"toolCallId":"m1","toolName":"mcp__github_create_issue",
                    "startedAt":"2026-01-01T00:00:01.000Z","args":{"title":"x"}}
            });
            ingest(&mut model, who, &start, 30);
            assert_eq!(model.call(who, "m1").unwrap().tool, "mcp__github_create_issue");
            let result = serde_json::json!({
                "type":"message","timestamp":"2026-01-01T00:00:02.000Z",
                "message":{"role":"toolResult","toolCallId":"m1","isError":is_error,
                    "details":{"serverName":"github","mcpToolName":"create_issue"}}
            });
            ingest(&mut model, who, &result, 30);
            let call = model.call(who, "m1").unwrap();
            assert_eq!(call.tool, "mcp:github/create_issue");
            assert_eq!(call.input, "{\"title\":\"x\"}");
            let window = &model.tool_windows[0];
            let end = parse_ts_iso("2026-01-01T00:00:02.000Z").unwrap();
            assert_eq!(window.end, Some(end));
            assert!(model.pending_tools.is_empty());
            if is_error {
                assert!(model.events.is_empty());
            } else {
                assert_eq!(model.events.len(), 1);
                let event = &model.events[0];
                assert_eq!(event.who, who);
                assert_eq!(event.scope, Scope::Mcp);
                assert_eq!(event.rel, PathBuf::from("github/create_issue"));
                assert_eq!(event.kind, TouchKind::Read);
                assert_eq!(event.source, TouchSource::Tool("mcp".into()));
                assert_eq!(event.tool_call_id.as_deref(), Some("m1"));
                assert_eq!((event.start, event.end), (window.start, end));
                assert!(matches!(event.detail, EventDetail::None));
            }
        }
    }

    #[test]
    fn mcp_results_fall_back_for_missing_server_and_tool_details() {
        let cases = [
            (Value::Null, "mcp/github_create_issue"),
            (serde_json::json!({"mcpToolName":"create_issue"}), "mcp/create_issue"),
            (serde_json::json!({"serverName":"github"}), "github/github_create_issue"),
        ];
        for (details, target) in cases {
            let (mut model, who) = model_with_main(root());
            let start = serde_json::json!({
                "type":"custom","customType":"tool_execution_start",
                "data":{"toolCallId":"m1","toolName":"mcp__github_create_issue",
                    "startedAt":"2026-01-01T00:00:01.000Z","args":{"title":"x"}}
            });
            ingest(&mut model, who, &start, 30);
            let result = serde_json::json!({
                "type":"message","timestamp":"2026-01-01T00:00:02.000Z",
                "message":{"role":"toolResult","toolCallId":"m1","details":details}
            });
            ingest(&mut model, who, &result, 30);
            assert_eq!(model.call(who, "m1").unwrap().tool, format!("mcp:{target}"));
            assert_eq!(model.call(who, "m1").unwrap().input, "{\"title\":\"x\"}");
            assert_eq!(model.events.len(), 1);
            assert_eq!(model.events[0].scope, Scope::Mcp);
            assert_eq!(model.events[0].rel, PathBuf::from(target));
            assert_eq!(model.events[0].tool_call_id.as_deref(), Some("m1"));
        }
    }

    #[test]
    fn omp_call_input_uses_text_or_compact_arguments() {
        assert_eq!(omp_call_input("bash", &Value::Null), "");
        assert_eq!(omp_call_input("bash", &serde_json::json!({"command":12})), "{\"command\":12}");
        assert_eq!(omp_call_input("other", &serde_json::json!({"x":1})), "{\"x\":1}");
    }

    #[test]
    fn session_resumes_after_exit_when_activity_continues() {
        let (mut model, who) = model_with_main(root());
        let exit_v: Value = serde_json::json!({
            "type":"custom","customType":"session_exit",
            "timestamp":"2026-01-01T00:00:00.000Z",
            "data":{"reason":"dispose","recordedAt":"2026-01-01T00:00:00.000Z"}
        });
        ingest(&mut model, who, &exit_v, 30);
        assert!(model.sessions[0].end.is_some());

        let resumed: Value = serde_json::json!({
            "type":"message","timestamp":"2026-01-01T00:19:00.000Z",
            "message":{"role":"user","attribution":"user","timestamp":1735690740000i64}
        });
        ingest(&mut model, who, &resumed, 30);
        assert!(model.sessions[0].end.is_none(), "activity after an exit means the session resumed");
    }
    #[test]
    fn spans_are_deferred_until_flush() {
        let (mut model, who) = model_with_main(root());
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"t1","toolName":"read",
                "details":{},"isError":false,"timestamp":1735689605000i64
            }
        });
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t1","toolName":"read","startedAt":"2026-01-01T00:00:00.000Z","args":{"path":"a.txt"}}
        });
        ingest(&mut model, who, &start_v, 30);
        ingest(&mut model, who, &result_v, 30);
        assert!(model.spans.is_empty(), "spans should not be recomputed until flush_dirty_spans runs");
        assert!(model.dirty_spans.contains(&who.0));

        flush_dirty_spans(&mut model, 30);
        assert_eq!(model.spans.len(), 1);
        assert!(model.dirty_spans.is_empty());
    }

    #[test]
    fn read_prefers_result_source_path_over_relative_argument() {
        let (mut model, who) = model_with_main(root());
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t1","toolName":"read","startedAt":"2026-01-01T00:00:00.000Z","args":{"path":"sub/a.js"}}
        });
        ingest(&mut model, who, &start_v, 30);
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"t1","toolName":"read",
                "details":{"meta":{"source":{"type":"path","value":"/Users/x/projects/tools/hlit/a.js"}}},
                "isError":false,"timestamp":1735689605000i64
            }
        });
        ingest(&mut model, who, &result_v, 30);
        assert_eq!(model.events.len(), 1);
        assert_eq!(model.events[0].rel, Path::new("a.js"));
    }

    #[test]
    fn multi_target_read_uses_display_read_target_links() {
        let (mut model, who) = model_with_main(root());
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t1","toolName":"read","startedAt":"2026-01-01T00:00:00.000Z","args":{"path":"a.js:295:raw,300-360,420-520"}}
        });
        ingest(&mut model, who, &start_v, 30);
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"t1","toolName":"read",
                "details":{
                    "displayReadTargets":["a.js:295:raw","300-360","420-520"],
                    "displayReadTargetLinks":["/Users/x/projects/tools/hlit/a.js",null,null]
                },
                "isError":false,"timestamp":1735689605000i64
            }
        });
        ingest(&mut model, who, &result_v, 30);
        assert_eq!(model.events.len(), 1);
        assert_eq!(model.events[0].rel, Path::new("a.js"));
    }

    #[test]
    fn read_without_result_paths_falls_back_to_argument() {
        let (mut model, who) = model_with_main(root());
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t1","toolName":"read","startedAt":"2026-01-01T00:00:00.000Z","args":{"path":"a.txt"}}
        });
        ingest(&mut model, who, &start_v, 30);
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"t1","toolName":"read",
                "details":{},"isError":false,"timestamp":1735689605000i64
            }
        });
        ingest(&mut model, who, &result_v, 30);
        assert_eq!(model.events.len(), 1);
        assert_eq!(model.events[0].rel, Path::new("a.txt"));
    }

    #[test]
    fn ssh_read_produces_remote_scope() {
        let (mut model, who) = model_with_main(root());
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t1","toolName":"read","startedAt":"2026-01-01T00:00:00.000Z","args":{"path":"ssh://h/etc/x.conf:5-9"}}
        });
        ingest(&mut model, who, &start_v, 30);
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"t1","toolName":"read",
                "details":{},"isError":false,"timestamp":1735689605000i64
            }
        });
        ingest(&mut model, who, &result_v, 30);
        assert_eq!(model.events.len(), 1);
        assert_eq!(model.events[0].scope, Scope::Remote);
        assert_eq!(model.events[0].rel, Path::new("ssh://h/etc/x.conf"));
    }

    #[test]
    fn write_under_sessions_root_matches_session_by_stem_regardless_of_project_dir() {
        let (mut model, who) = model_with_main(root());
        // model_with_main's session file stem is "session"; the resolved path here sits under a
        // *different* project dir ("-other-proj") than the session's current `cwd`, simulating a
        // session that has been `/move`d since this write happened.
        model.session_roots = vec![PathBuf::from("/sr")];
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"w1","toolName":"write","startedAt":"2026-01-01T00:00:00.000Z","args":{"path":"local://plan.md","content":"x"}}
        });
        ingest(&mut model, who, &start_v, 30);
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"w1","toolName":"write",
                "details":{"resolvedPath":"/sr/-other-proj/session/local/plan.md"},
                "isError":false,"timestamp":1735689605000i64
            }
        });
        ingest(&mut model, who, &result_v, 30);
        assert_eq!(model.events.len(), 1);
        assert_eq!(model.events[0].scope, Scope::Session(0));
        assert_eq!(model.events[0].rel, Path::new("/sr/-other-proj/session/local/plan.md"));
    }

    #[test]
    fn write_under_tmp_is_session_scope_write_elsewhere_absolute_is_external() {
        let (mut model, who) = model_with_main(root());
        let start1: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"w1","toolName":"write","startedAt":"2026-01-01T00:00:00.000Z","args":{"path":"/tmp/probe.py","content":"x"}}
        });
        ingest(&mut model, who, &start1, 30);
        let result1: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"w1","toolName":"write",
                "details":{},"isError":false,"timestamp":1735689605000i64
            }
        });
        ingest(&mut model, who, &result1, 30);

        let start2: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"w2","toolName":"write","startedAt":"2026-01-01T00:00:02.000Z","args":{"path":"/opt/elsewhere/a.txt","content":"x"}}
        });
        ingest(&mut model, who, &start2, 30);
        let result2: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"w2","toolName":"write",
                "details":{},"isError":false,"timestamp":1735689607000i64
            }
        });
        ingest(&mut model, who, &result2, 30);

        assert_eq!(model.events.len(), 2);
        assert_eq!(model.events[0].scope, Scope::Session(0));
        assert_eq!(model.events[0].rel, Path::new("/tmp/probe.py"));
        assert_eq!(model.events[1].scope, Scope::External);
        assert_eq!(model.events[1].rel, Path::new("/opt/elsewhere/a.txt"));
    }

    #[test]
    fn eval_cells_become_session_rows_including_failed_ones() {
        let (mut model, who) = model_with_main(root());
        let start = "2026-01-01T00:00:00.000Z";
        for (id, args, is_error) in [
            ("e1", serde_json::json!({"language":"py","code":"print(1)\n","title":"Tally a/b"}), false),
            ("e2", serde_json::json!({"language":"js","code":"1+1","i":"Probe"}), true),
            ("e3", serde_json::json!({"language":"py","title":"no code"}), false),
        ] {
            ingest(
                &mut model,
                who,
                &serde_json::json!({
                    "type":"custom","customType":"tool_execution_start",
                    "data":{"toolCallId":id,"toolName":"eval","startedAt":start,"args":args}
                }),
                30,
            );
            ingest(
                &mut model,
                who,
                &serde_json::json!({
                    "type":"message",
                    "message":{
                        "role":"toolResult","toolCallId":id,"toolName":"eval",
                        "details":{},"isError":is_error,"timestamp":1767225605000i64
                    }
                }),
                30,
            );
        }

        assert_eq!(model.events.len(), 2);
        for event in &model.events {
            assert_eq!(event.scope, Scope::Session(0));
            assert_eq!(event.source, TouchSource::Tool("eval".to_string()));
        }
        let time = parse_ts_iso(start).unwrap().with_timezone(&chrono::Local).format("%H:%M:%S");
        assert_eq!(model.events[0].rel, root().join("session/eval").join(format!("{time} Tally a-b.py")));
        match &model.events[0].detail {
            EventDetail::Written { content } => assert_eq!(content, "print(1)\n"),
            other => panic!("expected Written, got {other:?}"),
        }
        assert_eq!(model.events[1].rel, root().join("session/eval").join(format!("{time} Probe.js")));
    }

    #[test]
    fn bash_results_show_shell_writes_and_inline_scripts() {
        use serde_json::json;

        let root = std::env::temp_dir().join("antty-parse-test-project");
        let (mut model, who) = model_with_main(root.clone());
        let start = "2026-01-01T00:00:00Z";
        ingest(&mut model, who, &json!({"type":"session","id":"s1","cwd":root,"timestamp":start}), 30);
        ingest(
            &mut model,
            who,
            &json!({"type":"message","timestamp":start,"message":{"role":"assistant","content":[
                {"type":"toolCall","id":"b1","name":"bash","arguments":{
                    "command":"cat > $D/gen.py <<'EOF'\nprint(1)\nEOF\npython3 - <<'EOF'\nprint(2)\nEOF\nnode <<'EOF'\n2 + 2\nEOF\necho hi > notes.txt",
                    "i":"Gen files","cwd":"out"
                }}
            ]}}),
            30,
        );
        ingest(
            &mut model,
            who,
            &json!({"type":"message","message":{
                "role":"toolResult","toolCallId":"b1","isError":true,"timestamp":1767225605000i64,
                "details":{"trace":{"history":[
                    {"kind":"CmdExpanded","assigns":[["D","/tmp/antty-parse-test-shell"],["D",null],["D","/ignored","extra"]]},
                    {"kind":"Other","assigns":[["D","/ignored"]]}
                ]}}
            }}),
            30,
        );

        let [write, inline, second, relative] = model.events.as_slice() else {
            panic!("expected two writes and two scripts, got {:?}", model.events);
        };
        assert_eq!(write.source, TouchSource::Tool("shell".into()));
        assert_eq!(write.scope, Scope::Session(0));
        assert_eq!(write.rel, Path::new("/tmp/antty-parse-test-shell/gen.py"));
        assert!(matches!(&write.detail, EventDetail::Written { content } if content == "print(1)\n"));
        assert_eq!(inline.source, TouchSource::Tool("inline".into()));
        assert_eq!(inline.scope, Scope::Session(0));
        assert_eq!(inline.rel.parent().unwrap().file_name().unwrap(), "shell");
        assert!(inline.rel.file_name().unwrap().to_str().unwrap().ends_with(" Gen files.py"));
        assert!(matches!(&inline.detail, EventDetail::Written { content } if content == "print(2)\n"));
        assert!(second.rel.file_name().unwrap().to_str().unwrap().ends_with(" Gen files #2.js"));
        assert_eq!(relative.scope, Scope::Project(0));
        assert_eq!(relative.rel, Path::new("out/notes.txt"));
    }

    #[test]
    fn read_of_https_url_produces_web_fetch_scope() {
        let (mut model, who) = model_with_main(root());
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t1","toolName":"read","startedAt":"2026-01-01T00:00:00.000Z","args":{"path":"https://example.com/a?b=1"}}
        });
        ingest(&mut model, who, &start_v, 30);
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"t1","toolName":"read",
                "details":{"url":"https://example.com/a?b=1","meta":{"source":{"type":"url"}}},
                "isError":false,"timestamp":1735689605000i64
            }
        });
        ingest(&mut model, who, &result_v, 30);
        assert_eq!(model.events.len(), 1);
        assert_eq!(model.events[0].scope, Scope::WebFetch);
        assert_eq!(model.events[0].rel, Path::new("https://example.com/a?b=1"));
    }

    #[test]
    fn web_search_produces_web_search_scope_with_sources() {
        let (mut model, who) = model_with_main(root());
        let start_v: Value = serde_json::json!({
            "type":"custom","customType":"tool_execution_start",
            "data":{"toolCallId":"t1","toolName":"web_search","startedAt":"2026-01-01T00:00:00.000Z","args":{"query":"rust lazylock"}}
        });
        ingest(&mut model, who, &start_v, 30);
        let result_v: Value = serde_json::json!({
            "type":"message",
            "message":{
                "role":"toolResult","toolCallId":"t1","toolName":"web_search",
                "details":{"response":{"sources":[
                    {"title":"A","url":"http://a.example"},
                    {"title":"B","url":"http://b.example"}
                ]}},
                "isError":false,"timestamp":1735689605000i64
            }
        });
        ingest(&mut model, who, &result_v, 30);
        assert_eq!(model.events.len(), 1);
        assert_eq!(model.events[0].scope, Scope::WebSearch);
        assert_eq!(model.events[0].rel, Path::new("rust lazylock"));
        match &model.events[0].detail {
            EventDetail::Search { sources } => assert_eq!(sources.len(), 2),
            other => panic!("expected Search, got {other:?}"),
        }
    }
}
