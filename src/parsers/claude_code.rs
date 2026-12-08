use crate::ir::{
    Harness, RelayBundle, Role, ToolCall, ToolKind, ToolResult, Turn, TurnUsage,
    estimate_json_tokens,
};
use crate::parsers::{
    DiscoveredSession, EmitResult, HarnessRoots, cwd_matches_repo, encode_claude_project_dir,
    file_mtime_epoch, is_binary_installed, parse_jsonl_records, read_head_bytes, walk_files,
};
use anyhow::{Context, Result};
use chrono::Utc;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

struct ParsedLine {
    entry_type: String,
    session_id: Option<String>,
    cwd: Option<String>,
    git_branch: Option<String>,
    timestamp: Option<String>,
    model: Option<String>,
    role: Option<Role>,
    text: String,
    thinking: Option<String>,
    tool_calls: Vec<ToolCall>,
    tool_results: Vec<ToolResult>,
    usage: Option<TurnUsage>,
}

fn parse_line(line: &[u8]) -> Option<ParsedLine> {
    let val: Value = serde_json::from_slice(line).ok()?;
    let obj = val.as_object()?;
    let entry_type = obj
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let session_id = obj
        .get("sessionId")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let cwd = obj.get("cwd").and_then(|v| v.as_str()).map(str::to_string);
    let git_branch = obj
        .get("gitBranch")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let timestamp = obj
        .get("timestamp")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let mut model = None;
    let mut text_parts: Vec<String> = Vec::new();
    let mut thinking_parts: Vec<String> = Vec::new();
    let mut tool_calls: Vec<ToolCall> = Vec::new();
    let mut tool_results: Vec<ToolResult> = Vec::new();
    let mut usage = None;

    let role = match entry_type.as_str() {
        "user" => Some(Role::User),
        "assistant" => Some(Role::Assistant),
        "system" => Some(Role::System),
        "summary" => {
            if let Some(s) = obj.get("summary").and_then(|v| v.as_str()) {
                text_parts.push(s.to_string());
            }
            Some(Role::System)
        }
        _ => None,
    };

    if let Some(msg) = obj.get("message").and_then(|v| v.as_object()) {
        if let Some(m) = msg.get("model").and_then(|v| v.as_str()) {
            model = Some(m.to_string());
        }
        if let Some(u) = msg.get("usage").and_then(|v| v.as_object()) {
            usage = Some(TurnUsage {
                input_tokens: u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
                output_tokens: u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
                cache_read_tokens: u
                    .get("cache_read_input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                cache_write_tokens: u
                    .get("cache_creation_input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
            });
        }

        if let Some(content) = msg.get("content") {
            match content {
                Value::String(s) => {
                    if !s.is_empty() {
                        text_parts.push(s.clone());
                    }
                }
                Value::Array(items) => {
                    for item in items {
                        let Some(io) = item.as_object() else {
                            continue;
                        };
                        match io.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                            "text" => {
                                if let Some(t) = io.get("text").and_then(|v| v.as_str()) {
                                    text_parts.push(t.to_string());
                                }
                            }
                            "thinking" => {
                                if let Some(th) = io.get("thinking").and_then(|v| v.as_str()) {
                                    thinking_parts.push(th.to_string());
                                }
                            }
                            "tool_use" => {
                                let id = io
                                    .get("id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let name = io
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("tool")
                                    .to_string();
                                let input = io.get("input").cloned().unwrap_or(Value::Null);
                                let raw_tokens = estimate_json_tokens(&input) + 4;
                                let kind = ToolKind::classify(&name);
                                tool_calls.push(ToolCall {
                                    id,
                                    name,
                                    kind,
                                    arguments: input,
                                    raw_tokens,
                                });
                            }
                            "tool_result" => {
                                let tool_call_id = io
                                    .get("tool_use_id")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let is_error = io
                                    .get("is_error")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                let body = extract_claude_tool_content(io.get("content"));
                                tool_results.push(ToolResult {
                                    tool_call_id,
                                    tool_name: String::new(),
                                    kind: ToolKind::Other,
                                    content: body,
                                    is_error,
                                    exit_code: None,
                                    duration_ms: None,
                                    folded: false,
                                    original_tokens: 0,
                                });
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
    } else if entry_type == "system"
        && let Some(c) = obj.get("content").and_then(|v| v.as_str())
    {
        text_parts.push(c.to_string());
    }

    let thinking = if thinking_parts.is_empty() {
        None
    } else {
        Some(thinking_parts.join("\n"))
    };

    Some(ParsedLine {
        entry_type,
        session_id,
        cwd,
        git_branch,
        timestamp,
        model,
        role,
        text: text_parts.join("\n"),
        thinking,
        tool_calls,
        tool_results,
        usage,
    })
}

fn extract_claude_tool_content(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(arr)) => {
            let mut out = String::new();
            for item in arr {
                if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(t);
                } else if let Some(s) = item.as_str() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(s);
                }
            }
            out
        }
        Some(other) if !other.is_null() => other.to_string(),
        _ => String::new(),
    }
}

pub fn parse(bytes: &[u8], source_path: Option<&Path>) -> Result<RelayBundle> {
    let (records, warnings) = parse_jsonl_records(bytes, parse_line);

    let default_id = source_path
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let mut bundle = RelayBundle::new(Harness::ClaudeCode, default_id, PathBuf::new());
    bundle.parse_warnings = warnings;

    let mut call_meta: HashMap<String, (String, ToolKind)> = HashMap::new();

    for rec in records.into_iter().flatten() {
        if let Some(sid) = rec.session_id
            && !sid.is_empty()
        {
            bundle.session_id = sid;
        }
        if let Some(cwd) = rec.cwd
            && bundle.cwd.as_os_str().is_empty()
            && !cwd.is_empty()
        {
            bundle.cwd = PathBuf::from(cwd);
        }
        if let Some(br) = rec.git_branch
            && !br.is_empty()
        {
            bundle.git_branch = Some(br);
        }
        if let Some(m) = rec.model {
            bundle.model = Some(m);
        }
        if let Some(ref ts) = rec.timestamp {
            if bundle.created_at.is_none() {
                bundle.created_at = Some(ts.clone());
            }
            bundle.updated_at = Some(ts.clone());
        }

        let Some(mut role) = rec.role else {
            let _ = rec.entry_type;
            continue;
        };

        for tc in &rec.tool_calls {
            call_meta.insert(tc.id.clone(), (tc.name.clone(), tc.kind));
        }

        let mut tool_results = rec.tool_results;
        for tr in &mut tool_results {
            if let Some((name, kind)) = call_meta.get(&tr.tool_call_id) {
                tr.tool_name = name.clone();
                tr.kind = *kind;
            } else if tr.tool_name.is_empty() {
                tr.tool_name = "tool".to_string();
            }
        }

        // In Claude Code, tool_result blocks live inside `type: "user"` lines.
        // Normalize pure tool-result envelopes to `Role::Tool`.
        if role == Role::User && rec.text.trim().is_empty() && !tool_results.is_empty() {
            role = Role::Tool;
        }

        if rec.text.is_empty()
            && rec.thinking.is_none()
            && rec.tool_calls.is_empty()
            && tool_results.is_empty()
        {
            continue;
        }

        let index = bundle.turns.len();
        bundle.turns.push(Turn {
            index,
            role,
            timestamp: rec.timestamp,
            text: rec.text,
            thinking: rec.thinking,
            tool_calls: rec.tool_calls,
            tool_results,
            usage: rec.usage,
        });
    }

    Ok(bundle)
}

pub fn write(
    bundle: &RelayBundle,
    new_session_id: &str,
    out_override: Option<&Path>,
    roots: &HarnessRoots,
) -> Result<EmitResult> {
    let out_path = match out_override {
        Some(p) => p.to_path_buf(),
        None => {
            let base = roots
                .claude_projects_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from(".relay/sessions/claude"));
            let proj_slug = if bundle.cwd.as_os_str().is_empty() {
                "relay-session".to_string()
            } else {
                encode_claude_project_dir(&bundle.cwd)
            };
            base.join(proj_slug)
                .join(format!("{}.jsonl", new_session_id))
        }
    };

    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory '{}'", parent.display()))?;
    }

    let file = fs::File::create(&out_path)
        .with_context(|| format!("failed to create '{}'", out_path.display()))?;
    let mut w = BufWriter::new(file);
    let mut bytes_written = 0usize;
    let cwd_str = bundle.cwd.to_string_lossy().into_owned();
    let branch_str = bundle.git_branch.clone().unwrap_or_default();
    let now = Utc::now().to_rfc3339();
    let mut prev_uuid: Option<String> = None;

    for turn in &bundle.turns {
        let uuid = uuid::Uuid::new_v4().to_string();
        let ts = turn.timestamp.clone().unwrap_or_else(|| now.clone());

        let record = match turn.role {
            Role::System => json!({
                "type": "system",
                "subtype": "relay_context",
                "uuid": uuid,
                "parentUuid": prev_uuid,
                "sessionId": new_session_id,
                "timestamp": ts,
                "cwd": cwd_str,
                "gitBranch": branch_str,
                "isSidechain": false,
                "version": "2.1.0",
                "content": turn.text,
            }),
            Role::User => {
                let mut blocks: Vec<Value> = Vec::new();
                if !turn.text.trim().is_empty() {
                    blocks.push(json!({ "type": "text", "text": turn.text }));
                }
                for tr in &turn.tool_results {
                    blocks.push(json!({
                        "type": "tool_result",
                        "tool_use_id": tr.tool_call_id,
                        "content": tr.content,
                        "is_error": tr.is_error,
                    }));
                }
                json!({
                    "type": "user",
                    "uuid": uuid,
                    "parentUuid": prev_uuid,
                    "sessionId": new_session_id,
                    "timestamp": ts,
                    "cwd": cwd_str,
                    "gitBranch": branch_str,
                    "isSidechain": false,
                    "version": "2.1.0",
                    "message": {
                        "role": "user",
                        "content": blocks,
                    }
                })
            }
            Role::Tool => {
                let blocks: Vec<Value> = turn
                    .tool_results
                    .iter()
                    .map(|tr| {
                        json!({
                            "type": "tool_result",
                            "tool_use_id": tr.tool_call_id,
                            "content": tr.content,
                            "is_error": tr.is_error,
                        })
                    })
                    .collect();
                json!({
                    "type": "user",
                    "uuid": uuid,
                    "parentUuid": prev_uuid,
                    "sessionId": new_session_id,
                    "timestamp": ts,
                    "cwd": cwd_str,
                    "gitBranch": branch_str,
                    "isSidechain": false,
                    "version": "2.1.0",
                    "message": {
                        "role": "user",
                        "content": blocks,
                    }
                })
            }
            Role::Assistant => {
                let mut blocks: Vec<Value> = Vec::new();
                // No `thinking` blocks: the Anthropic API rejects thinking without the signature it issued,
                // and relay cannot produce one. Reasoning from the old session is left out.
                if !turn.text.trim().is_empty() {
                    blocks.push(json!({ "type": "text", "text": turn.text }));
                }
                for tc in &turn.tool_calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": tc.id,
                        "name": tc.name,
                        "input": tc.arguments,
                    }));
                }
                json!({
                    "type": "assistant",
                    "uuid": uuid,
                    "parentUuid": prev_uuid,
                    "sessionId": new_session_id,
                    "timestamp": ts,
                    "cwd": cwd_str,
                    "gitBranch": branch_str,
                    "isSidechain": false,
                    "version": "2.1.0",
                    "message": {
                        "role": "assistant",
                        "model": bundle.model.clone().unwrap_or_else(|| "claude-sonnet-4-6".to_string()),
                        "content": blocks,
                    }
                })
            }
        };

        // A message with no content blocks is rejected by the API; leave it out entirely.
        if record
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_array())
            .is_some_and(|c| c.is_empty())
        {
            continue;
        }
        let line = serde_json::to_string(&record)?;
        w.write_all(line.as_bytes())?;
        w.write_all(b"\n")?;
        bytes_written += line.len() + 1;
        prev_uuid = Some(uuid);
    }

    w.flush()?;

    let bin = Harness::ClaudeCode.binary_name();
    Ok(EmitResult {
        target: Harness::ClaudeCode.slug().to_string(),
        session_id: new_session_id.to_string(),
        output_path: out_path,
        bytes_written,
        resume_command: format!("claude --resume {}", new_session_id),
        launch_binary: Some(bin.to_string()),
        launch_args: vec!["--resume".to_string(), new_session_id.to_string()],
        binary_installed: is_binary_installed(bin),
    })
}

pub fn discover(root: &Path, repo_cwd: &Path, out: &mut Vec<DiscoveredSession>) {
    let mut files = Vec::new();
    walk_files(
        root,
        3,
        &|p| p.extension().is_some_and(|e| e == "jsonl"),
        &mut files,
    );
    let expected_slug = encode_claude_project_dir(repo_cwd);

    for path in files {
        let (size_bytes, modified_epoch_secs) = file_mtime_epoch(&path);
        if size_bytes == 0 {
            continue;
        }
        let head = read_head_bytes(&path, 4096);
        let mut cwd: Option<PathBuf> = None;
        let mut session_id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();

        for line in head.split(|&b| b == b'\n').take(6) {
            if let Ok(v) = serde_json::from_slice::<Value>(line) {
                if let Some(c) = v.get("cwd").and_then(|s| s.as_str()) {
                    cwd = Some(PathBuf::from(c));
                }
                if let Some(id) = v.get("sessionId").and_then(|s| s.as_str()) {
                    session_id = id.to_string();
                }
                if cwd.is_some() {
                    break;
                }
            }
        }

        let dir_match = path
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n.to_string_lossy() == expected_slug);

        let matches_repo = dir_match || cwd_matches_repo(cwd.as_deref(), repo_cwd);
        out.push(DiscoveredSession {
            harness: Harness::ClaudeCode,
            session_id,
            path,
            cwd,
            size_bytes,
            modified_epoch_secs,
            matches_repo,
        });
    }
}
