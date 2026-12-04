//! Claude Code's on-disk session format: `<projects root>/<project dir>/<sessionId>.jsonl`,
//! with subagents under `<sessionId>/subagents/agent-<id>.jsonl` (+ `agent-<id>.meta.json`).

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

use serde_json::Value;

use crate::context::{ContentFacts, ContentState, TimeEvidence};
use crate::model::{
    EventDetail, Model, ParticipantId, ParticipantKind, Pending, Prompt, Scope, Session, Tokens, TouchKind,
    TouchSource, Ts, Usage,
};
use crate::parse::{
    TranscriptOp, entry_time, full_text, interval_evidence, locate, locating_cwd, mcp_label, push_mcp_event,
    push_raw_interval, recorded_cwd, remember_entry, split_mcp_name, timestamp, u64_at, write_detail,
};
use crate::sessions::{SessionFile, is_dotfile, is_jsonl};
use crate::shell::{ShellCall, ShellCommand, push_shell, result_outcome};

/// The launch `cwd` appears within the first few lines; bound the scan so a file without one
/// never gets read in full.
const FIRST_CWD_SCAN_LINES: usize = 50;

const UNTITLED: &str = "(untitled)";

static FIRST_CWDS: LazyLock<Mutex<HashMap<PathBuf, PathBuf>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// The first `cwd` field in `path`, i.e. the directory Claude Code was launched in (later lines
/// drift when the agent `cd`s).
fn read_first_cwd(path: &Path) -> Option<PathBuf> {
    let mut cache = FIRST_CWDS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(cwd) = cache.get(path) {
        return Some(cwd.clone());
    }
    let f = fs::File::open(path).ok()?;
    let cwd = BufReader::new(f).lines().take(FIRST_CWD_SCAN_LINES).map_while(Result::ok).find_map(|line| {
        let v: Value = serde_json::from_str(&line).ok()?;
        v.get("cwd").and_then(|c| c.as_str()).map(PathBuf::from)
    })?;
    let cwd = cwd.canonicalize().unwrap_or(cwd);
    cache.insert(path.to_owned(), cwd.clone());
    Some(cwd)
}

/// Top-level non-dotfile `*.jsonl` files directly inside `dir`.
fn top_level_jsonl(dir: &Path) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else { return Vec::new() };
    rd.flatten().map(|e| e.path()).filter(|p| p.is_file() && is_jsonl(p) && !is_dotfile(p)).collect()
}

/// Map canonical launch cwd to every top-level session whose first cwd names it.
/// Claude Code's directory-name encoding is never recomputed.
pub fn sessions_by_cwd(root: &Path) -> HashMap<PathBuf, Vec<SessionFile>> {
    let mut sessions: HashMap<PathBuf, Vec<SessionFile>> = HashMap::new();
    let Ok(rd) = fs::read_dir(root) else { return sessions };
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let mut files = top_level_jsonl(&dir);
        files.sort();
        for path in files {
            let Some(cwd) = read_first_cwd(&path) else { continue };
            sessions.entry(cwd).or_default().push(SessionFile { project_dir: dir.clone(), path });
        }
    }
    sessions
}

/// `<sessionId>/subagents/*.jsonl` for a top-level `<sessionId>.jsonl`;
/// `tool-results/`, `memory/` etc. are not transcripts.
pub fn subagent_files(session: &Path) -> Vec<PathBuf> {
    top_level_jsonl(&session.with_extension("").join("subagents"))
}

/// Subagent label from its sibling `agent-<id>.meta.json`: `description`, else `agentType`,
/// else the file stem.
fn subagent_label(file: &Path) -> String {
    let meta: Option<Value> =
        fs::read_to_string(file.with_extension("meta.json")).ok().and_then(|s| serde_json::from_str(&s).ok());
    let field = |k: &str| {
        meta.as_ref().and_then(|m| m.get(k)).and_then(|x| x.as_str()).filter(|s| !s.is_empty()).map(str::to_string)
    };
    field("description")
        .or_else(|| field("agentType"))
        .unwrap_or_else(|| file.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string())
}

/// Ensure `file`'s participant (and, for a subagent, its session's main) is registered in
/// `model`. Idempotent.
pub fn ensure_participant(model: &mut Model, file: &Path, project_dir: &Path) -> ParticipantId {
    if let Some(&id) = model.file_participant.get(file) {
        return id;
    }
    let parent = file.parent();
    let session_dir = parent.filter(|p| p.file_name().is_some_and(|n| n == "subagents")).and_then(Path::parent);
    if let Some(session_dir) = session_dir
        && session_dir.parent() == Some(project_dir)
        && let Some(session_id) = session_dir.file_name().and_then(|n| n.to_str())
    {
        let main_file = project_dir.join(format!("{session_id}.jsonl"));
        let main = ensure_participant(model, &main_file, project_dir);
        let session = model.participants[main.0].session;
        return model.get_or_create_participant(
            file,
            ParticipantKind::Subagent,
            subagent_label(file),
            session,
            Some(main),
        );
    }
    let id = model.get_or_create_participant(file, ParticipantKind::Main, "agent".to_string(), None, None);
    let idx = model.sessions.len();
    model.sessions.push(Session {
        file: file.to_path_buf(),
        id: file.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string(),
        title: UNTITLED.to_string(),
        cwd: PathBuf::new(),
        start: chrono::Utc::now(),
        end: None,
        last_seen: chrono::DateTime::<chrono::Utc>::MIN_UTC,
        main: id,
    });
    model.participants[id.0].session = Some(idx);
    id
}

/// Ingest one Claude Code jsonl record from `who`'s file. Unknown record types are no-ops.
pub fn ingest(model: &mut Model, who: ParticipantId, v: &Value) {
    let ts = entry_time(v);
    let is_main = model.participants[who.0].kind == ParticipantKind::Main;
    let session_idx = model.participants[who.0].session;
    if let Some(s) = session_idx {
        let session = &mut model.sessions[s];
        if let Some(ts) = ts {
            session.last_seen = session.last_seen.max(ts);
            session.start = session.start.min(ts);
        }
        if is_main
            && session.cwd.as_os_str().is_empty()
            && let Some(cwd) = v.get("cwd").and_then(|x| x.as_str())
        {
            session.cwd = PathBuf::from(cwd);
            model.note_root_alias(Path::new(cwd));
        }
    }
    let title = |k: &str| v.get(k).and_then(|x| x.as_str()).filter(|s| !s.is_empty());
    match (v.get("type").and_then(|t| t.as_str()).unwrap_or(""), session_idx) {
        ("custom-title", Some(s)) if is_main => {
            if let Some(t) = title("customTitle") {
                model.sessions[s].title = t.to_string();
            }
        }
        ("ai-title", Some(s)) if is_main => {
            // A user's custom title wins regardless of order: the AI title only fills a blank.
            if let Some(t) = title("aiTitle")
                && model.sessions[s].title == UNTITLED
            {
                model.sessions[s].title = t.to_string();
            }
        }
        ("assistant" | "user", _) => {
            let time = timestamp(ts, || model.last_entry_ts.get(&who.0).map_or_else(chrono::Utc::now, |(at, _)| *at));
            if v["type"] == "assistant" {
                ingest_assistant(model, who, v, time);
            } else {
                ingest_user(model, who, v, time);
            }
        }
        _ => {}
    }
}

fn content_blocks(v: &Value) -> Option<&Vec<Value>> {
    v.get("message").and_then(|m| m.get("content")).and_then(|c| c.as_array())
}

fn claude_tool_name(tool: &str) -> std::borrow::Cow<'_, str> {
    let name = match tool {
        "Read" => "read",
        "Write" => "write",
        "Edit" | "MultiEdit" | "NotebookEdit" => "edit",
        "Bash" => "bash",
        "Grep" => "grep",
        "Glob" => "glob",
        "WebSearch" => "web_search",
        "WebFetch" => "web_fetch",
        "Task" | "Agent" => "task",
        "TodoWrite" => "todo",
        _ if tool.starts_with("mcp__") => "mcp",
        _ => return tool.to_lowercase().into(),
    };
    name.into()
}

/// Assistant records carry no completion time, so the time since the previous user/assistant
/// entry counts as generation activity.
fn ingest_assistant(model: &mut Model, who: ParticipantId, v: &Value, time: (Ts, TimeEvidence)) {
    let (ts, time_evidence) = time;
    if let Some(prev) = model.last_entry_ts.get(&who.0).copied()
        && prev.0 < ts
    {
        push_raw_interval(model, who, prev.0, ts, interval_evidence(prev, time));
    }
    remember_entry(model, who, time);
    let msg = &v["message"];
    let u = &msg["usage"];
    if u.is_object() && msg["model"] != "<synthetic>" {
        let key = msg["id"]
            .as_str()
            .or_else(|| v["requestId"].as_str())
            .or_else(|| v["uuid"].as_str())
            .map_or_else(|| format!("at:{}", ts.timestamp_millis()), str::to_owned);
        model.record_usage(
            who,
            key,
            Usage {
                at: ts,
                time_evidence,
                model: msg["model"].as_str().map(str::to_owned),
                tokens: Tokens {
                    input: u64_at(u, "input_tokens"),
                    output: u64_at(u, "output_tokens"),
                    cache_read: u64_at(u, "cache_read_input_tokens"),
                    cache_write: u64_at(u, "cache_creation_input_tokens"),
                },
                cache_write_1h: u64_at(&u["cache_creation"], "ephemeral_1h_input_tokens"),
                reported_usd: v.get("costUSD").and_then(Value::as_f64),
                cwd: recorded_cwd(&[v]),
            },
        );
    }
    let Some(blocks) = content_blocks(v) else { return };
    for block in blocks {
        if block.get("type").and_then(|t| t.as_str()) != Some("tool_use") {
            continue;
        }
        let Some(id) = block.get("id").and_then(|x| x.as_str()) else { continue };
        let key = (who.0, id.to_string());
        if model.pending_tools.contains_key(&key) {
            continue;
        }
        let tool = block.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let cwd = recorded_cwd(&[&block["input"], block, v]);
        model.record_tool_call(who, id, &claude_tool_name(&tool), ts, time_evidence, cwd.clone());
        let args = block.get("input").cloned().unwrap_or(Value::Null);
        if tool == "Bash" {
            let input = args.get("command").and_then(Value::as_str).unwrap_or("").to_string();
            model.open_window(who, id, "bash".into(), ts, input, time_evidence, cwd.clone());
        } else if tool.starts_with("mcp__") {
            let (server, name) = split_mcp_name(&tool);
            model.open_window(who, id, mcp_label(&server, &name), ts, args.to_string(), time_evidence, cwd.clone());
        }
        model.pending_tools.insert(key, Pending { tool, args, start: ts, time_evidence, cwd });
    }
}

fn ingest_user(model: &mut Model, who: ParticipantId, v: &Value, time: (Ts, TimeEvidence)) {
    remember_entry(model, who, time);

    let content = v.get("message").and_then(|m| m.get("content"));
    if let Some(blocks) = content.and_then(|c| c.as_array()) {
        let results: Vec<&Value> =
            blocks.iter().filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result")).collect();
        if !results.is_empty() {
            // `toolUseResult` is record-level, so it only belongs to a lone result block.
            let tur = if results.len() == 1 { v.get("toolUseResult") } else { None };
            for block in results {
                ingest_tool_result(model, who, block, tur, time);
            }
            return;
        }
    }

    if model.participants[who.0].kind != ParticipantKind::Main {
        return;
    }
    let Some(session) = model.participants[who.0].session else { return };
    if v.get("isMeta").and_then(|x| x.as_bool()) == Some(true) {
        return;
    }
    if v.get("origin").and_then(|o| o.get("kind")).and_then(|k| k.as_str()).is_some_and(|k| k != "human") {
        return;
    }
    let text = match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => return,
    };
    let text = text.trim();
    // Slash-command, bash-mode and notification wrappers (`<command-name>`, `<bash-input>`, …).
    if text.is_empty() || text.starts_with('<') {
        return;
    }
    model.prompts.push(Prompt { at: time.0, session, time_evidence: time.1 });
}

/// Hunks of a `structuredPatch` rendered as unified-diff text; empty if absent.
fn patch_text(sp: Option<&Value>) -> String {
    let mut out = String::new();
    for hunk in sp.and_then(|x| x.as_array()).into_iter().flatten() {
        let n = |k: &str| hunk.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
        out.push_str(&format!("@@ -{},{} +{},{} @@\n", n("oldStart"), n("oldLines"), n("newStart"), n("newLines")));
        for line in hunk.get("lines").and_then(|x| x.as_array()).into_iter().flatten() {
            if let Some(l) = line.as_str() {
                out.push_str(l);
                out.push('\n');
            }
        }
    }
    out
}

/// Derive full text only from the original file and a complete, applicable edit recipe.
fn apply_edits(original: &str, input: &Value, multi: bool) -> Option<String> {
    let edits = if multi { input.get("edits")?.as_array()?.as_slice() } else { std::slice::from_ref(input) };
    if edits.is_empty() {
        return None;
    }
    let mut text = original.to_owned();
    for edit in edits {
        let old = edit.get("old_string")?.as_str()?;
        let new = edit.get("new_string")?.as_str()?;
        if old.is_empty() {
            if !text.is_empty() {
                return None;
            }
            text.push_str(new);
        } else if !text.contains(old) {
            return None;
        } else if edit.get("replace_all").and_then(Value::as_bool) == Some(true) {
            text = text.replace(old, new);
        } else {
            text = text.replacen(old, new, 1);
        }
    }
    Some(text)
}

fn ingest_tool_result(
    model: &mut Model,
    who: ParticipantId,
    block: &Value,
    tur: Option<&Value>,
    (end, end_evidence): (Ts, TimeEvidence),
) {
    let Some(id) = block.get("tool_use_id").and_then(Value::as_str) else { return };
    let Some(pending) = model.pending_tools.remove(&(who.0, id.to_string())) else { return };
    let end = if end_evidence == TimeEvidence::Fallback { pending.start } else { end };
    let start = if pending.time_evidence == TimeEvidence::Fallback { end } else { pending.start };
    let time_evidence = interval_evidence((start, pending.time_evidence), (end, end_evidence));
    let operation = TranscriptOp { who, id: Some(id), start, end, time_evidence };
    push_raw_interval(model, who, start, end, time_evidence);
    model.close_window(who, id, end, time_evidence);
    let file_cwd = locating_cwd(model, who, pending.cwd.as_deref()).to_path_buf();
    let is_error = block.get("is_error").and_then(Value::as_bool);
    if pending.tool == "Bash"
        && let Some(script) = pending.args.get("command").and_then(Value::as_str)
    {
        push_shell(
            model,
            ShellCall {
                operation,
                command: ShellCommand::Text(script),
                invocation_cwd: pending.cwd.as_deref(),
                outcome: Some(result_outcome(is_error)),
                cwd: &file_cwd,
                label: pending.args.get("description").and_then(Value::as_str).unwrap_or_default(),
                assigns: &[],
            },
        );
    }
    if is_error == Some(true) {
        return;
    }
    if pending.tool.starts_with("mcp__") {
        let (server, tool) = split_mcp_name(&pending.tool);
        push_mcp_event(model, operation, &server, &tool);
        return;
    }

    let input = &pending.args;
    let in_str = |k: &str| input.get(k).and_then(|x| x.as_str());
    let tur_str = |k: &str| tur.and_then(|t| t.get(k)).and_then(|x| x.as_str());
    let event = |rel, scope, kind, tool: &str, detail| {
        operation.event(rel, scope, kind, TouchSource::Tool(tool.to_owned()), detail)
    };
    let original = tur_str("originalFile");
    let before = || {
        original
            .map(|text| full_text(Some(text)))
            .or_else(|| (tur_str("type") == Some("create")).then_some(ContentState::Absent))
    };
    let write = |rel, scope, tool, after| {
        let diff = patch_text(tur.and_then(|t| t.get("structuredPatch")));
        let detail = write_detail(&after, Some(diff));
        let mut event = event(rel, scope, TouchKind::Write, tool, detail);
        event.content = Some(ContentFacts { before: before(), after });
        event
    };

    match pending.tool.as_str() {
        "Read" => {
            let Some(path) = in_str("file_path") else { return };
            let Some((scope, rel)) = locate(model, who, path, &file_cwd) else { return };
            model.push_event(event(rel, scope, TouchKind::Read, "read", EventDetail::None));
        }
        "Write" => {
            let Some(path) = tur_str("filePath").or_else(|| in_str("file_path")) else { return };
            let Some((scope, rel)) = locate(model, who, path, &file_cwd) else { return };
            let after = full_text(tur_str("content").or_else(|| in_str("content")));
            model.push_event(write(rel, scope, "write", after));
        }
        "Edit" | "MultiEdit" => {
            let Some(path) = tur_str("filePath").or_else(|| in_str("file_path")) else { return };
            let Some((scope, rel)) = locate(model, who, path, &file_cwd) else { return };
            let after = if let Some(new) = tur_str("newText") {
                full_text(Some(new))
            } else {
                let base = original.or_else(|| (tur_str("type") == Some("create")).then_some(""));
                base.and_then(|text| apply_edits(text, input, pending.tool == "MultiEdit"))
                    .map_or_else(|| full_text(None), |text| ContentState::Text(text.into()))
            };
            model.push_event(write(rel, scope, "edit", after));
        }
        "NotebookEdit" => {
            let Some(path) = in_str("notebook_path") else { return };
            let Some((scope, rel)) = locate(model, who, path, &file_cwd) else { return };
            model.push_event(write(rel, scope, "edit", full_text(None)));
        }
        "WebFetch" => {
            let Some(url) = in_str("url") else { return };
            model.push_event(event(PathBuf::from(url), Scope::WebFetch, TouchKind::Read, "read", EventDetail::None));
        }
        "WebSearch" => {
            let Some(query) = in_str("query") else { return };
            let query = query.replace(['\n', '\r'], " ");
            let sources: Vec<(String, String)> = tur
                .and_then(|t| t.get("results"))
                .and_then(|r| r.as_array())
                .into_iter()
                .flatten()
                .filter_map(|r| r.get("content").and_then(|c| c.as_array()))
                .flatten()
                .filter_map(|s| {
                    let url = s.get("url").and_then(|u| u.as_str())?;
                    let title = s.get("title").and_then(|t| t.as_str()).unwrap_or("");
                    Some((title.to_string(), url.to_string()))
                })
                .collect();
            model.push_event(event(
                PathBuf::from(query),
                Scope::WebSearch,
                TouchKind::Read,
                "web_search",
                EventDetail::Search { sources },
            ));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::parse_ts_iso;
    use serde_json::json;

    fn t(s: &str) -> Ts {
        parse_ts_iso(&format!("2026-01-01T00:00:{s}Z")).unwrap()
    }

    #[test]
    fn claude_usage_keeps_the_final_streaming_chunk() {
        let dir = Path::new("/cc/-proj");
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let who = ensure_participant(&mut model, &dir.join("usage.jsonl"), dir);
        for (sec, output) in [9, 9, 159].into_iter().enumerate() {
            let mut chunk = json!({
                "type":"assistant","timestamp":format!("2026-01-01T00:00:{sec:02}Z"),"requestId":"req_1",
                "message":{"id":"msg_A","model":"claude-sonnet-5",
                    "usage":{"input_tokens":10,"output_tokens":output,"cache_read_input_tokens":100}}
            });
            if sec == 2 {
                chunk["costUSD"] = json!(0.5);
            }
            ingest(&mut model, who, &chunk);
        }
        ingest(
            &mut model,
            who,
            &json!({
                "type":"assistant","timestamp":"2026-01-01T00:00:03Z","requestId":"req_1",
                "message":{"id":"msg_error","model":"<synthetic>","usage":{"input_tokens":0,"output_tokens":0}}
            }),
        );
        assert_eq!(model.usage.len(), 1);
        let u = &model.usage[&(who.0, "msg_A".into())];
        assert_eq!(u.tokens, Tokens { input: 10, output: 159, cache_read: 100, cache_write: 0 });
        assert_eq!(u.reported_usd, Some(0.5));
        assert_eq!(u.at, t("00"));
    }

    #[test]
    fn claude_tool_stats_normalize_and_dedup_tool_uses() {
        let dir = Path::new("/cc/-proj");
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let who = ensure_participant(&mut model, &dir.join("stats.jsonl"), dir);
        let assistant = json!({
            "type":"assistant","timestamp":"2026-01-01T00:00:05Z",
            "message":{"content":[
                {"type":"tool_use","id":"g1","name":"Grep"},
                {"type":"tool_use","id":"m1","name":"mcp__srv__x"}
            ]}
        });
        ingest(&mut model, who, &assistant);
        ingest(&mut model, who, &assistant);
        assert_eq!(model.tool_calls.len(), 2);
        assert_eq!(model.tool_calls[&(who.0, "g1".into())].tool, "grep");
        assert_eq!(model.tool_calls[&(who.0, "m1".into())].tool, "mcp");
    }

    #[test]
    fn ingest_builds_title_prompts_events_windows_and_spans() {
        let root = PathBuf::from("/Users/x/proj");
        let root_dir = PathBuf::from("/cc");
        let mut model = Model::new(vec![root.clone()]);
        let who = ensure_participant(&mut model, &root_dir.join("-proj/s1.jsonl"), &root_dir.join("-proj"));
        let a_rs = root.join("a.rs").to_string_lossy().into_owned();
        let missing = root.join("missing.rs").to_string_lossy().into_owned();
        let ts = |s: &str| format!("2026-01-01T00:00:{s}Z");
        let tool_use = |at: &str, id: &str, name: &str, input: Value| {
            json!({"type":"assistant","timestamp":ts(at),"message":{"role":"assistant",
                "content":[{"type":"tool_use","id":id,"name":name,"input":input}]}})
        };
        let tool_result = |at: &str, id: &str, is_error: bool, tur: Value| {
            json!({"type":"user","timestamp":ts(at),"message":{"role":"user",
                "content":[{"type":"tool_result","tool_use_id":id,"is_error":is_error,"content":"x"}]},
                "toolUseResult":tur})
        };
        let lines = [
            json!({"type":"user","timestamp":ts("00.000"),"cwd":root,"origin":{"kind":"human"},
                "message":{"role":"user","content":"fix it"}}),
            json!({"type":"user","timestamp":ts("00.500"),"isMeta":true,
                "message":{"role":"user","content":"<local-command-caveat>x</local-command-caveat>"}}),
            json!({"type":"ai-title","aiTitle":"AI"}),
            tool_use(
                "05.000",
                "e1",
                "Edit",
                json!({"file_path":a_rs,"old_string":"old","new_string":"new","replace_all":false}),
            ),
            tool_result(
                "06.000",
                "e1",
                false,
                json!({"filePath":a_rs,"originalFile":"old\n",
                "structuredPatch":[{"oldStart":1,"oldLines":1,"newStart":1,"newLines":1,"lines":["-old","+new"]}]}),
            ),
            tool_use("07.000", "b1", "Bash", json!({"command":"ls"})),
            tool_result("09.000", "b1", false, json!({"stdout":""})),
            tool_use("10.000", "r1", "Read", json!({"file_path":missing})),
            tool_result("11.000", "r1", true, json!("Error: no such file")),
            json!({"type":"custom-title","customTitle":"mine"}),
            json!({"type":"ai-title","aiTitle":"AI 2"}),
        ];
        for v in &lines {
            ingest(&mut model, who, v);
        }
        crate::parse::flush_dirty_spans(&mut model, 30);

        let s = &model.sessions[0];
        assert_eq!(s.title, "mine");
        assert_eq!(s.start, t("00.000"));
        assert_eq!(s.cwd, root);
        assert_eq!(model.prompts.len(), 1);
        assert_eq!(model.prompts[0].at, t("00.000"));

        assert_eq!(model.events.len(), 1);
        let e = &model.events[0];
        assert_eq!(e.rel, PathBuf::from("a.rs"));
        assert_eq!(e.scope, Scope::Project(0));
        assert_eq!(e.source, TouchSource::Tool("edit".into()));
        match &e.detail {
            EventDetail::Diff(d) => assert_eq!(d, "@@ -1,1 +1,1 @@\n-old\n+new\n"),
            other => panic!("expected a diff, got {other:?}"),
        }
        assert_eq!(
            e.content,
            Some(ContentFacts {
                before: Some(ContentState::Text("old\n".into())),
                after: ContentState::Text("new\n".into())
            })
        );

        assert_eq!(model.tool_windows.len(), 1);
        let w = &model.tool_windows[0];
        assert_eq!((w.start, w.end), (t("07.000"), Some(t("09.000"))));
        assert_eq!(model.call(who, "b1").unwrap().tool, "bash");
        assert_eq!(model.call(who, "b1").unwrap().input, "ls");

        let spans: Vec<(Ts, Ts)> = model.spans.iter().map(|s| (s.start, s.end)).collect();
        assert_eq!(spans, vec![(t("00.500"), t("11.000"))]);
    }

    #[test]
    fn mcp_tool_use_opens_labelled_window_with_arguments() {
        let root_dir = PathBuf::from("/cc");
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let who = ensure_participant(&mut model, &root_dir.join("-proj/mcp.jsonl"), &root_dir.join("-proj"));
        for (id, name, expected, input) in [
            ("m1", "mcp__github__create_issue", "mcp:github/create_issue", json!({"title":"x"})),
            ("m2", "mcp__unknown", "mcp:mcp/unknown", Value::Null),
        ] {
            let v = json!({"type":"assistant","timestamp":"2026-01-01T00:00:05Z",
            "message":{"role":"assistant","content":[
                {"type":"tool_use","id":id,"name":name,"input":input}
            ]}});
            ingest(&mut model, who, &v);
            ingest(&mut model, who, &v);
            let call = model.call(who, id).unwrap();
            assert_eq!(call.tool, expected);
            assert_eq!(call.input, input.to_string());
        }
        assert_eq!(model.tool_windows.len(), 2);
        assert!(model.tool_windows.iter().all(|w| w.start == t("05") && w.end.is_none()));
        assert!(model.events.is_empty());
    }

    #[test]
    fn mcp_results_emit_successful_calls_and_close_error_windows() {
        let root_dir = PathBuf::from("/cc");
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let who = ensure_participant(&mut model, &root_dir.join("-proj/mcp-results.jsonl"), &root_dir.join("-proj"));
        for (id, name, is_error) in [
            ("success", "mcp__github__create_issue", false),
            ("fallback", "mcp__unknown", false),
            ("error", "mcp__github__create_issue", true),
        ] {
            ingest(
                &mut model,
                who,
                &json!({"type":"assistant","timestamp":"2026-01-01T00:00:05Z",
                "message":{"role":"assistant","content":[
                    {"type":"tool_use","id":id,"name":name,"input":{"title":"x"}}
                ]}}),
            );
            ingest(
                &mut model,
                who,
                &json!({"type":"user","timestamp":"2026-01-01T00:00:09Z",
                "message":{"role":"user","content":[
                    {"type":"tool_result","tool_use_id":id,"is_error":is_error,"content":"x"}
                ]}}),
            );
        }
        assert_eq!(model.events.len(), 2);
        for (event, id, rel) in
            [(&model.events[0], "success", "github/create_issue"), (&model.events[1], "fallback", "mcp/unknown")]
        {
            assert_eq!(event.who, who);
            assert_eq!(event.scope, Scope::Mcp);
            assert_eq!(event.rel, Path::new(rel));
            assert_eq!(event.kind, TouchKind::Read);
            assert_eq!(event.source, TouchSource::Tool("mcp".into()));
            assert_eq!(event.tool_call_id.as_deref(), Some(id));
            assert_eq!((event.start, event.end), (t("05"), t("09")));
            assert!(matches!(event.detail, EventDetail::None));
        }
        let call = model.call(who, "success").unwrap();
        assert_eq!(call.tool, "mcp:github/create_issue");
        assert_eq!(call.input, json!({"title":"x"}).to_string());
        assert_eq!(model.tool_windows.len(), 3);
        assert!(model.tool_windows.iter().all(|w| w.start == t("05") && w.end == Some(t("09"))));
        assert!(model.pending_tools.is_empty());
    }

    #[test]
    fn failed_bash_results_still_infer_remote_targets_with_command() {
        let root_dir = PathBuf::from("/cc");
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let who = ensure_participant(&mut model, &root_dir.join("-proj/bash-remote.jsonl"), &root_dir.join("-proj"));
        let script = "ssh host -- uptime";
        ingest(
            &mut model,
            who,
            &json!({"type":"assistant","timestamp":"2026-01-01T00:00:05Z",
            "message":{"role":"assistant","content":[
                {"type":"tool_use","id":"b1","name":"Bash","input":{"command":script}}
            ]}}),
        );
        ingest(
            &mut model,
            who,
            &json!({"type":"user","timestamp":"2026-01-01T00:00:09Z",
            "message":{"role":"user","content":[
                {"type":"tool_result","tool_use_id":"b1","is_error":true,"content":"failed"}
            ]}}),
        );
        assert_eq!(model.events.len(), 1);
        let event = &model.events[0];
        assert_eq!(event.scope, Scope::Remote);
        assert_eq!(event.rel, Path::new("ssh://host"));
        assert_eq!(event.source, TouchSource::Inferred);
        assert_eq!(event.kind, TouchKind::Read);
        assert_eq!(event.tool_call_id.as_deref(), Some("b1"));
        assert_eq!((event.start, event.end), (t("05"), t("09")));
        assert!(matches!(event.detail, EventDetail::None));
        assert_eq!(model.call(who, "b1").unwrap().input, script);
        assert_eq!(model.tool_windows[0].end, Some(t("09")));
    }

    #[test]
    fn bash_results_show_shell_writes_and_inline_scripts() {
        let dir = Path::new("/cc/-proj");
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let who = ensure_participant(&mut model, &dir.join("session.jsonl"), dir);
        ingest(
            &mut model,
            who,
            &json!({"type":"assistant","timestamp":"2026-01-01T00:00:05Z","cwd":"/Users/x/proj",
                "message":{"role":"assistant","content":[{"type":"tool_use","id":"b1","name":"Bash","input":{
                    "command":"python3 - <<'EOF'\nx\nEOF\necho hi > notes.txt","description":"Probe"
                }}]}
            }),
        );
        ingest(
            &mut model,
            who,
            &json!({"type":"user","timestamp":"2026-01-01T00:00:09Z","message":{"role":"user","content":[
                {"type":"tool_result","tool_use_id":"b1","content":"ok"}
            ]}}),
        );

        let [inline, write] = model.events.as_slice() else { panic!("expected one inline script and one shell write") };
        assert_eq!(inline.source, TouchSource::Tool("inline".into()));
        assert!(inline.rel.file_name().unwrap().to_str().unwrap().ends_with(" Probe.py"));
        assert!(matches!(&inline.detail, EventDetail::Written { content } if &**content == "x\n"));
        assert_eq!(write.source, TouchSource::Tool("shell".into()));
        assert_eq!(write.scope, Scope::Project(0));
        assert_eq!(write.rel, Path::new("notes.txt"));
        assert!(matches!(write.detail, EventDetail::None));
    }

    #[test]
    fn discovery_scan_and_subagent_labels() {
        let base = std::env::temp_dir().join(format!("antty-claude-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let project = base.join("proj");
        fs::create_dir_all(&project).unwrap();
        let project = project.canonicalize().unwrap();
        let root = base.join("cc");
        let dir_a = root.join("-a");
        let subagents = dir_a.join("s1/subagents");
        fs::create_dir_all(&subagents).unwrap();
        fs::create_dir_all(dir_a.join("s1/tool-results")).unwrap();
        fs::create_dir_all(root.join("-decoy")).unwrap();

        let user = |cwd: &Path| {
            json!({"type":"user","timestamp":"2026-01-01T00:00:00.000Z","cwd":cwd,
            "message":{"role":"user","content":"hi"}})
        };
        fs::write(dir_a.join("s1.jsonl"), format!("{}\n{}\n", json!({"type":"mode"}), user(&project))).unwrap();
        fs::write(root.join("-decoy/s2.jsonl"), format!("{}\n", user(Path::new("/elsewhere")))).unwrap();
        let agent = subagents.join("agent-x.jsonl");
        fs::write(&agent, format!("{}\n", user(&project))).unwrap();
        fs::write(
            subagents.join("agent-x.meta.json"),
            json!({"agentType":"Explore","description":"Find the bug"}).to_string(),
        )
        .unwrap();
        fs::write(dir_a.join("s1/tool-results/y.jsonl"), "{}\n").unwrap();

        let mut scanned: Vec<_> =
            crate::sessions::Harness::Claude.index_root(&root).files(&project).into_iter().map(|f| f.path).collect();
        scanned.sort();
        let mut expected = vec![dir_a.join("s1.jsonl"), agent.clone()];
        expected.sort();
        assert_eq!(scanned, expected);

        let mut model = Model::new(vec![project.clone()]);
        let sub = ensure_participant(&mut model, &agent, &dir_a);
        let main = model.file_participant[&dir_a.join("s1.jsonl")];
        assert_eq!(model.participants[main.0].kind, ParticipantKind::Main);
        let p = &model.participants[sub.0];
        assert_eq!(p.kind, ParticipantKind::Subagent);
        assert_eq!(p.label, "Find the bug");
        assert_eq!(p.parent, Some(main));
        assert_eq!(p.session, model.participants[main.0].session);
        assert!(p.session.is_some());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn mixed_cwd_project_dir_splits_sessions_by_cwd() {
        let base = std::env::temp_dir().join(format!("antty-claude-test-mixed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("a")).unwrap();
        fs::create_dir_all(base.join("b")).unwrap();
        let a = base.join("a").canonicalize().unwrap();
        let b = base.join("b").canonicalize().unwrap();
        let root = base.join("cc");
        let dir = root.join("-x");
        fs::create_dir_all(dir.join("s1/subagents")).unwrap();
        let user = |cwd: &Path| {
            json!({"type":"user","timestamp":"2026-01-01T00:00:00.000Z","cwd":cwd,
            "message":{"role":"user","content":"hi"}})
        };
        let s1 = dir.join("s1.jsonl");
        let agent = dir.join("s1/subagents/agent-1.jsonl");
        let s2 = dir.join("s2.jsonl");
        let s3 = dir.join("s3.jsonl");
        fs::write(&s1, format!("{}\n", user(&a))).unwrap();
        fs::write(&agent, format!("{}\n", user(&a))).unwrap();
        fs::write(&s2, format!("{}\n", user(&b))).unwrap();
        fs::write(&s3, "{\"type\":\"mode\"}\n").unwrap();

        let index = crate::sessions::Harness::Claude.index_root(&root);
        let files_a = index.files(&a);
        let files_b = index.files(&b);
        assert!(files_a.iter().chain(&files_b).all(|file| file.project_dir == dir));
        let mut paths_a: Vec<_> = files_a.into_iter().map(|file| file.path).collect();
        paths_a.sort();
        let mut expected = vec![s1.clone(), agent.clone()];
        expected.sort();
        assert_eq!(paths_a, expected);
        assert_eq!(files_b.into_iter().map(|file| file.path).collect::<Vec<_>>(), vec![s2.clone()]);

        let mut model = Model::new(vec![a.clone()]);
        crate::sessions::load_blocking(&mut model, crate::sessions::Harness::Claude, &root, &a, 30);
        assert_eq!(model.sessions.len(), 1);
        assert!(model.file_participant.contains_key(&s1));
        assert!(model.file_participant.contains_key(&agent));
        assert!(!model.file_participant.contains_key(&s2));
        assert!(!model.file_participant.contains_key(&s3));
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn script_run_claude_results_use_the_recorded_cwd_and_is_error() {
        use crate::script_runs::RunOutcome;

        let dir = Path::new("/cc/-proj");
        let mut model = Model::new(vec![PathBuf::from("/Users/x/proj")]);
        let who = ensure_participant(&mut model, &dir.join("runs.jsonl"), dir);
        for (sec, id, command, is_error) in [
            (1, "f", "python3 ../tools/a.py", Some(true)),
            (3, "u", "node build.mjs", None),
            (5, "m", "python -m tools.a", Some(false)),
        ] {
            ingest(
                &mut model,
                who,
                &json!({
                    "type":"assistant","timestamp":format!("2026-01-01T00:00:0{sec}Z"),"cwd":"/Users/x/proj/sub",
                    "message":{"content":[{"type":"tool_use","id":id,"name":"Bash","input":{"command":command}}]}
                }),
            );
            let mut block = json!({"type":"tool_result","tool_use_id":id});
            if let Some(is_error) = is_error {
                block["is_error"] = json!(is_error);
            }
            ingest(
                &mut model,
                who,
                &json!({"type":"user","timestamp":format!("2026-01-01T00:00:0{}Z", sec + 1),
                    "message":{"content":[block]}}),
            );
        }
        assert_eq!(model.script_runs.len(), 2);
        let failed = &model.script_runs[&(who.0, "f".into())];
        assert_eq!(failed.target.scope, Scope::Project(0));
        assert_eq!(failed.target.rel, Path::new("tools/a.py"));
        assert_eq!(failed.cwd.as_deref(), Some(Path::new("/Users/x/proj/sub")));
        assert_eq!(failed.outcome, RunOutcome::Failed);
        assert_eq!((failed.start, failed.end), (t("01"), t("02")));
        let unknown = &model.script_runs[&(who.0, "u".into())];
        assert_eq!(unknown.target.rel, Path::new("sub/build.mjs"));
        assert_eq!(unknown.outcome, RunOutcome::Unknown);
    }
}
