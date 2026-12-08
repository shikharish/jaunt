use crate::ir::{
    Harness, JauntBundle, Role, ToolCall, ToolKind, ToolResult, Turn, TurnUsage,
    estimate_json_tokens,
};
use crate::parsers::{
    DiscoveredSession, EmitResult, HarnessRoots, cwd_matches_repo, encode_pi_project_dir,
    file_mtime_epoch, is_binary_installed, parse_jsonl_records, read_head_bytes, walk_files,
};
use anyhow::{Context, Result};
use chrono::Utc;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

enum PiRecord {
    Session {
        id: Option<String>,
        cwd: Option<String>,
        timestamp: Option<String>,
    },
    ModelChange {
        model: Option<String>,
        timestamp: Option<String>,
    },
    Message {
        timestamp: Option<String>,
        role: Role,
        model: Option<String>,
        text: String,
        thinking: Option<String>,
        tool_calls: Vec<ToolCall>,
        tool_results: Vec<ToolResult>,
        usage: Option<TurnUsage>,
    },
    Ignore,
}

fn parse_line(line: &[u8]) -> Option<PiRecord> {
    let val: Value = serde_json::from_slice(line).ok()?;
    let obj = val.as_object()?;
    let entry_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let timestamp = obj
        .get("timestamp")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    match entry_type {
        "session" => Some(PiRecord::Session {
            id: obj.get("id").and_then(|v| v.as_str()).map(str::to_string),
            cwd: obj.get("cwd").and_then(|v| v.as_str()).map(str::to_string),
            timestamp,
        }),
        "model_change" => {
            let provider = obj.get("provider").and_then(|v| v.as_str());
            let model_id = obj.get("modelId").and_then(|v| v.as_str());
            let model = match (provider, model_id) {
                (Some(p), Some(m)) => Some(format!("{}/{}", p, m)),
                (None, Some(m)) => Some(m.to_string()),
                _ => None,
            };
            Some(PiRecord::ModelChange { model, timestamp })
        }
        "message" => {
            let msg = obj.get("message")?.as_object()?;
            let role_str = msg.get("role").and_then(|v| v.as_str()).unwrap_or("");
            let role = match role_str {
                "system" => Role::System,
                "user" => Role::User,
                "assistant" => Role::Assistant,
                "toolResult" | "tool" => Role::Tool,
                _ => Role::Assistant,
            };

            let model = msg
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let usage = msg
                .get("usage")
                .and_then(|v| v.as_object())
                .map(|u| TurnUsage {
                    input_tokens: u.get("input").and_then(|v| v.as_u64()).unwrap_or(0),
                    output_tokens: u.get("output").and_then(|v| v.as_u64()).unwrap_or(0),
                    cache_read_tokens: u.get("cacheRead").and_then(|v| v.as_u64()).unwrap_or(0),
                    cache_write_tokens: u.get("cacheWrite").and_then(|v| v.as_u64()).unwrap_or(0),
                });

            if role == Role::Tool {
                let tool_call_id = msg
                    .get("toolCallId")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let tool_name = msg
                    .get("toolName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool")
                    .to_string();
                let is_error = msg
                    .get("isError")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let duration_ms = msg.get("durationMs").and_then(|v| v.as_u64());
                let body = extract_pi_text(msg.get("content"));
                let kind = ToolKind::classify(&tool_name);
                return Some(PiRecord::Message {
                    timestamp,
                    role,
                    model,
                    text: String::new(),
                    thinking: None,
                    tool_calls: Vec::new(),
                    tool_results: vec![ToolResult {
                        tool_call_id,
                        tool_name,
                        kind,
                        content: body,
                        is_error,
                        exit_code: None,
                        duration_ms,
                        folded: false,
                        original_tokens: 0,
                    }],
                    usage,
                });
            }

            let mut text_parts: Vec<String> = Vec::new();
            let mut thinking_parts: Vec<String> = Vec::new();
            let mut tool_calls: Vec<ToolCall> = Vec::new();

            match msg.get("content") {
                Some(Value::String(s)) => {
                    if !s.is_empty() {
                        text_parts.push(s.clone());
                    } else if role == Role::System {
                        // Real Pi v3 sessions often store system prompt text inside `sections`
                        // (`preamble`, `tools`, `rules`, `docs`, `project_context`, `skills`).
                        if let Some(secs) = msg.get("sections").and_then(|v| v.as_object()) {
                            for sec_val in secs.values() {
                                if let Some(st) = sec_val.as_str()
                                    && !st.is_empty()
                                {
                                    text_parts.push(st.to_string());
                                }
                            }
                        }
                    }
                }
                Some(Value::Array(items)) => {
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
                            "toolCall" => {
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
                                let arguments = io.get("arguments").cloned().unwrap_or(Value::Null);
                                let raw_tokens = estimate_json_tokens(&arguments) + 4;
                                let kind = ToolKind::classify(&name);
                                tool_calls.push(ToolCall {
                                    id,
                                    name,
                                    kind,
                                    arguments,
                                    raw_tokens,
                                });
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }

            let thinking = if thinking_parts.is_empty() {
                None
            } else {
                Some(thinking_parts.join("\n"))
            };

            Some(PiRecord::Message {
                timestamp,
                role,
                model,
                text: text_parts.join("\n"),
                thinking,
                tool_calls,
                tool_results: Vec::new(),
                usage,
            })
        }
        _ => Some(PiRecord::Ignore),
    }
}

fn extract_pi_text(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => {
            let mut out = String::new();
            for item in items {
                if item.get("type").and_then(|v| v.as_str()) == Some("text") {
                    if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                        if !out.is_empty() {
                            out.push('\n');
                        }
                        out.push_str(t);
                    }
                } else if item.get("type").and_then(|v| v.as_str()) == Some("image") {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str("[image attachment]");
                }
            }
            out
        }
        _ => String::new(),
    }
}

pub fn parse(bytes: &[u8], source_path: Option<&Path>) -> Result<JauntBundle> {
    let (records, warnings) = parse_jsonl_records(bytes, parse_line);

    let default_id = source_path
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let mut bundle = JauntBundle::new(Harness::Pi, default_id, PathBuf::new());
    bundle.parse_warnings = warnings;

    for rec in records.into_iter().flatten() {
        match rec {
            PiRecord::Session { id, cwd, timestamp } => {
                if let Some(i) = id
                    && !i.is_empty()
                {
                    bundle.session_id = i;
                }
                if let Some(c) = cwd
                    && !c.is_empty()
                {
                    bundle.cwd = PathBuf::from(c);
                }
                if let Some(ts) = timestamp {
                    bundle.created_at = Some(ts);
                }
            }
            PiRecord::ModelChange { model, timestamp } => {
                if let Some(m) = model {
                    bundle.model = Some(m);
                }
                if let Some(ts) = timestamp {
                    bundle.updated_at = Some(ts);
                }
            }
            PiRecord::Message {
                timestamp,
                role,
                model,
                text,
                thinking,
                tool_calls,
                tool_results,
                usage,
            } => {
                if let Some(m) = model {
                    bundle.model = Some(m);
                }
                if let Some(ref ts) = timestamp {
                    if bundle.created_at.is_none() {
                        bundle.created_at = Some(ts.clone());
                    }
                    bundle.updated_at = Some(ts.clone());
                }
                if text.is_empty()
                    && thinking.is_none()
                    && tool_calls.is_empty()
                    && tool_results.is_empty()
                {
                    continue;
                }
                let index = bundle.turns.len();
                bundle.turns.push(Turn {
                    index,
                    role,
                    timestamp,
                    text,
                    thinking,
                    tool_calls,
                    tool_results,
                    usage,
                });
            }
            PiRecord::Ignore => {}
        }
    }

    Ok(bundle)
}

pub fn write(
    bundle: &JauntBundle,
    new_session_id: &str,
    out_override: Option<&Path>,
    roots: &HarnessRoots,
) -> Result<EmitResult> {
    let now = Utc::now();
    let out_path = match out_override {
        Some(p) => p.to_path_buf(),
        None => {
            let base = roots
                .pi_sessions_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from(".jaunt/sessions/pi"));
            let proj_slug = if bundle.cwd.as_os_str().is_empty() {
                "--jaunt--".to_string()
            } else {
                encode_pi_project_dir(&bundle.cwd)
            };
            base.join(proj_slug).join(format!(
                "{}_{}.jsonl",
                now.format("%Y-%m-%dT%H-%M-%S-%3fZ"),
                new_session_id
            ))
        }
    };

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory '{}'", parent.display()))?;
    }

    let file = fs::File::create(&out_path)
        .with_context(|| format!("failed to create '{}'", out_path.display()))?;
    let mut w = BufWriter::new(file);
    let mut bytes_written = 0usize;
    let now_iso = now.to_rfc3339();
    let now_ms = now.timestamp_millis();
    let cwd_str = bundle.cwd.to_string_lossy().into_owned();

    let mut write_obj = |val: &Value| -> Result<()> {
        let line = serde_json::to_string(val)?;
        w.write_all(line.as_bytes())?;
        w.write_all(b"\n")?;
        bytes_written += line.len() + 1;
        Ok(())
    };

    // 1. session header (exact Pi v3 format)
    write_obj(&json!({
        "type": "session",
        "version": 3,
        "id": new_session_id,
        "timestamp": now_iso,
        "cwd": cwd_str
    }))?;

    let mut parent_id: Option<String> = None;

    // 2. Preserve model_change header only for same-harness Pi sessions so cross-harness
    //    teleports (e.g. agy/codex -> pi) cleanly inherit Pi's configured default model.
    if bundle.source_harness == Harness::Pi
        && let Some(ref model) = bundle.model
    {
        let (provider, model_id) = match model.split_once('/') {
            Some((p, m)) => (p, m),
            None => ("anthropic", model.as_str()),
        };
        let id = short_id();
        write_obj(&json!({
            "type": "model_change",
            "id": id,
            "parentId": parent_id,
            "timestamp": now_iso,
            "provider": provider,
            "modelId": model_id
        }))?;
        parent_id = Some(id);
    }

    // 3. messages (ensuring strict Pi 1.8+ usage/cost schema and valid toolCall -> toolResult pairing
    //    so Anthropic/OpenAI APIs accept the resumed transcript with zero HTTP 400 errors!)
    let mut prev_emitted_call_ids: std::collections::HashSet<String> =
        std::collections::HashSet::new();

    for (turn_idx, turn) in bundle.turns.iter().enumerate() {
        let ts = turn.timestamp.clone().unwrap_or_else(|| now_iso.clone());

        if turn.role == Role::Tool || (!turn.tool_results.is_empty() && turn.text.is_empty()) {
            let mut orphan_summaries = Vec::new();
            for tr in &turn.tool_results {
                if !tr.tool_call_id.is_empty() && prev_emitted_call_ids.remove(&tr.tool_call_id) {
                    let id = short_id();
                    write_obj(&json!({
                        "type": "message",
                        "id": id,
                        "parentId": parent_id,
                        "timestamp": ts,
                        "message": {
                            "role": "toolResult",
                            "toolCallId": tr.tool_call_id,
                            "toolName": tr.tool_name,
                            "content": [{ "type": "text", "text": tr.content }],
                            "isError": tr.is_error,
                            "durationMs": tr.duration_ms.unwrap_or(0),
                            "timestamp": now_ms
                        }
                    }))?;
                    parent_id = Some(id);
                } else if !tr.content.trim().is_empty() {
                    orphan_summaries.push(format!(
                        "[{} result]: {}",
                        tr.tool_name,
                        tr.content.trim()
                    ));
                }
            }
            if !orphan_summaries.is_empty() {
                let id = short_id();
                write_obj(&json!({
                    "type": "message",
                    "id": id,
                    "parentId": parent_id,
                    "timestamp": ts,
                    "message": {
                        "role": "user",
                        "content": [{ "type": "text", "text": orphan_summaries.join("\n") }],
                        "timestamp": now_ms
                    }
                }))?;
                parent_id = Some(id);
            }
            continue;
        }

        // Handle mixed `Role::User` turns that carry both tool_results and text (e.g. Claude Code).
        if turn.role == Role::User && !turn.tool_results.is_empty() {
            for tr in &turn.tool_results {
                if !tr.tool_call_id.is_empty() && prev_emitted_call_ids.remove(&tr.tool_call_id) {
                    let id = short_id();
                    write_obj(&json!({
                        "type": "message",
                        "id": id,
                        "parentId": parent_id,
                        "timestamp": ts,
                        "message": {
                            "role": "toolResult",
                            "toolCallId": tr.tool_call_id,
                            "toolName": tr.tool_name,
                            "content": [{ "type": "text", "text": tr.content }],
                            "isError": tr.is_error,
                            "durationMs": tr.duration_ms.unwrap_or(0),
                            "timestamp": now_ms
                        }
                    }))?;
                    parent_id = Some(id);
                }
            }
        }

        // Collect tool_result IDs across ALL consecutive following tool-result turns (supports parallel tool calls).
        let mut next_result_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for nt in bundle.turns.iter().skip(turn_idx + 1) {
            if nt.role == Role::Tool || !nt.tool_results.is_empty() {
                for r in &nt.tool_results {
                    if !r.tool_call_id.is_empty() {
                        next_result_ids.insert(r.tool_call_id.as_str());
                    }
                }
                if nt.role == Role::User && !nt.text.is_empty() {
                    break;
                }
            } else {
                break;
            }
        }

        prev_emitted_call_ids.clear();

        let id = short_id();
        let msg_val = match turn.role {
            Role::System => json!({
                "role": "system",
                "content": turn.text,
                "timestamp": now_ms
            }),
            Role::User => json!({
                "role": "user",
                "content": [{ "type": "text", "text": turn.text }],
                "timestamp": now_ms
            }),
            Role::Assistant => {
                let mut content = Vec::new();
                // Omit unsigned `thinking` blocks so Anthropic/Pi APIs never reject missing signatures.
                let mut text_body = turn.text.clone();
                let mut emitted_calls = 0usize;
                for tc in &turn.tool_calls {
                    if !tc.id.is_empty() && next_result_ids.contains(tc.id.as_str()) {
                        prev_emitted_call_ids.insert(tc.id.clone());
                        emitted_calls += 1;
                        content.push(json!({
                            "type": "toolCall",
                            "id": tc.id,
                            "name": tc.name,
                            "arguments": tc.arguments
                        }));
                    } else {
                        if !text_body.is_empty() {
                            text_body.push('\n');
                        }
                        text_body.push_str(&format!(
                            "[called {}({})]",
                            tc.name,
                            crate::ir::summarize_tool_arg(&tc.arguments)
                        ));
                    }
                }
                if !text_body.is_empty() {
                    content.insert(0, json!({ "type": "text", "text": text_body }));
                }
                if content.is_empty() {
                    continue;
                }
                let u = turn.usage.as_ref();
                let inp = u.map(|x| x.input_tokens).unwrap_or(0);
                let outp = u.map(|x| x.output_tokens).unwrap_or(0);
                let cr = u.map(|x| x.cache_read_tokens).unwrap_or(0);
                let cw = u.map(|x| x.cache_write_tokens).unwrap_or(0);
                json!({
                    "role": "assistant",
                    "content": content,
                    "api": "anthropic-messages",
                    "provider": "anthropic",
                    "model": if bundle.source_harness == Harness::Pi {
                        bundle.model.clone().unwrap_or_else(|| "claude-opus-5-5".to_string())
                    } else {
                        "claude-opus-5-5".to_string()
                    },
                    "usage": {
                        "input": inp,
                        "output": outp,
                        "cacheRead": cr,
                        "cacheWrite": cw,
                        "totalTokens": inp + outp + cr + cw,
                        "cost": {
                            "input": 0.0,
                            "output": 0.0,
                            "cacheRead": 0.0,
                            "cacheWrite": 0.0,
                            "total": 0.0
                        }
                    },
                    "stopReason": if emitted_calls > 0 { "toolUse" } else { "stop" },
                    "timestamp": now_ms
                })
            }
            Role::Tool => unreachable!(),
        };

        write_obj(&json!({
            "type": "message",
            "id": id,
            "parentId": parent_id,
            "timestamp": ts,
            "message": msg_val
        }))?;
        parent_id = Some(id);
    }

    w.flush()?;

    let bin = Harness::Pi.binary_name();
    let out_str = out_path.to_string_lossy().into_owned();
    Ok(EmitResult {
        target: Harness::Pi.slug().to_string(),
        session_id: new_session_id.to_string(),
        output_path: out_path,
        bytes_written,
        resume_command: format!("pi --session {}", shell_escape_simple(&out_str)),
        launch_binary: Some(bin.to_string()),
        launch_args: vec!["--session".to_string(), out_str],
        binary_installed: is_binary_installed(bin),
    })
}

fn short_id() -> String {
    uuid::Uuid::new_v4().to_string()[..8].to_string()
}

fn shell_escape_simple(s: &str) -> String {
    if s.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_' | ':' | '~'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

pub fn discover(root: &Path, repo_cwd: &Path, out: &mut Vec<DiscoveredSession>) {
    let mut files = Vec::new();
    walk_files(
        root,
        3,
        &|p| p.extension().is_some_and(|e| e == "jsonl"),
        &mut files,
    );
    let expected_slug = encode_pi_project_dir(repo_cwd);

    for path in files {
        let (size_bytes, modified_epoch_secs) = file_mtime_epoch(&path);
        if size_bytes == 0 {
            continue;
        }
        let head = read_head_bytes(&path, 65_536);
        let mut cwd: Option<PathBuf> = None;
        let mut session_id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();

        if let Some(first_line) = head.split(|&b| b == b'\n').next()
            && let Ok(v) = serde_json::from_slice::<Value>(first_line)
        {
            if let Some(id) = v.get("id").and_then(|s| s.as_str()) {
                session_id = id.to_string();
            }
            if let Some(c) = v.get("cwd").and_then(|s| s.as_str()) {
                cwd = Some(PathBuf::from(c));
            }
        }

        let dir_match = path
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n.to_string_lossy() == expected_slug);

        let matches_repo = dir_match || cwd_matches_repo(cwd.as_deref(), repo_cwd);
        out.push(DiscoveredSession {
            harness: Harness::Pi,
            session_id,
            path,
            cwd,
            size_bytes,
            modified_epoch_secs,
            matches_repo,
        });
    }
}
