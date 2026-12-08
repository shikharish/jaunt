use crate::ir::{
    Harness, JauntBundle, Role, ToolCall, ToolKind, ToolResult, Turn, estimate_json_tokens,
};
use crate::parsers::{
    DiscoveredSession, EmitResult, HarnessRoots, cwd_matches_repo, file_mtime_epoch,
    is_binary_installed, parse_jsonl_records, read_head_bytes, walk_files,
};
use anyhow::{Context, Result};
use chrono::Utc;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

enum CodexRecord {
    Meta {
        session_id: Option<String>,
        cwd: Option<String>,
        git_branch: Option<String>,
        timestamp: Option<String>,
    },
    TurnContext {
        cwd: Option<String>,
        model: Option<String>,
        timestamp: Option<String>,
    },
    TurnItem {
        timestamp: Option<String>,
        role: Role,
        text: String,
        thinking: Option<String>,
        tool_calls: Vec<ToolCall>,
        tool_results: Vec<ToolResult>,
    },
    Ignore,
}

fn parse_line(line: &[u8]) -> Option<CodexRecord> {
    let val: Value = serde_json::from_slice(line).ok()?;
    let obj = val.as_object()?;
    let timestamp = obj
        .get("timestamp")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let rec_type = obj
        .get("type")
        .or_else(|| obj.get("record_type"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let payload = obj.get("payload").and_then(|v| v.as_object());

    match rec_type {
        "session_meta" => {
            let p = payload.unwrap_or(obj);
            let session_id = p.get("id").and_then(|v| v.as_str()).map(str::to_string);
            let cwd = p.get("cwd").and_then(|v| v.as_str()).map(str::to_string);
            let git_branch = p
                .get("git")
                .and_then(|g| g.get("branch"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            Some(CodexRecord::Meta {
                session_id,
                cwd,
                git_branch,
                timestamp,
            })
        }
        "turn_context" => {
            let p = payload.unwrap_or(obj);
            let cwd = p.get("cwd").and_then(|v| v.as_str()).map(str::to_string);
            let model = p.get("model").and_then(|v| v.as_str()).map(str::to_string);
            Some(CodexRecord::TurnContext {
                cwd,
                model,
                timestamp,
            })
        }
        "response_item" => {
            let p = payload?;
            let ptype = p.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match ptype {
                "message" => {
                    let role = match p.get("role").and_then(|v| v.as_str()).unwrap_or("") {
                        "user" => Role::User,
                        "assistant" => Role::Assistant,
                        "system" | "developer" => Role::System,
                        _ => Role::Assistant,
                    };
                    let text = extract_codex_text(p.get("content"));
                    if text.is_empty() {
                        return Some(CodexRecord::Ignore);
                    }
                    Some(CodexRecord::TurnItem {
                        timestamp,
                        role,
                        text,
                        thinking: None,
                        tool_calls: Vec::new(),
                        tool_results: Vec::new(),
                    })
                }
                "reasoning" => {
                    let summary = extract_codex_text(p.get("summary"));
                    let content = extract_codex_text(p.get("content"));
                    let merged = if !summary.is_empty() {
                        summary
                    } else {
                        content
                    };
                    if merged.is_empty() {
                        return Some(CodexRecord::Ignore);
                    }
                    Some(CodexRecord::TurnItem {
                        timestamp,
                        role: Role::Assistant,
                        text: String::new(),
                        thinking: Some(merged),
                        tool_calls: Vec::new(),
                        tool_results: Vec::new(),
                    })
                }
                "function_call" | "custom_tool_call" => {
                    let id = p
                        .get("call_id")
                        .or_else(|| p.get("id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let name = p
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("shell")
                        .to_string();
                    let raw_arg = p.get("arguments").or_else(|| p.get("input"));
                    let arguments = match raw_arg {
                        Some(Value::String(s)) => serde_json::from_str::<Value>(s)
                            .unwrap_or_else(|_| json!({ "input": s })),
                        Some(v) => v.clone(),
                        None => Value::Null,
                    };
                    let raw_tokens = estimate_json_tokens(&arguments) + 4;
                    let kind = ToolKind::classify(&name);
                    Some(CodexRecord::TurnItem {
                        timestamp,
                        role: Role::Assistant,
                        text: String::new(),
                        thinking: None,
                        tool_calls: vec![ToolCall {
                            id,
                            name,
                            kind,
                            arguments,
                            raw_tokens,
                        }],
                        tool_results: Vec::new(),
                    })
                }
                "function_call_output" | "custom_tool_call_output" => {
                    let tool_call_id = p
                        .get("call_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let output = match p.get("output") {
                        Some(Value::String(s)) => s.clone(),
                        Some(v) => v.to_string(),
                        None => String::new(),
                    };
                    let exit_code = p
                        .get("exit_code")
                        .and_then(|v| v.as_i64())
                        .map(|n| n as i32)
                        .or_else(|| parse_codex_exit_code(&output));
                    let is_error = p.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false)
                        || exit_code.is_some_and(|c| c != 0);
                    Some(CodexRecord::TurnItem {
                        timestamp,
                        role: Role::Tool,
                        text: String::new(),
                        thinking: None,
                        tool_calls: Vec::new(),
                        tool_results: vec![ToolResult {
                            tool_call_id,
                            tool_name: String::new(),
                            kind: ToolKind::Other,
                            content: output,
                            is_error,
                            exit_code,
                            duration_ms: None,
                            folded: false,
                            original_tokens: 0,
                        }],
                    })
                }
                _ => Some(CodexRecord::Ignore),
            }
        }
        "event_msg" => {
            let Some(p) = payload else {
                return Some(CodexRecord::Ignore);
            };
            let etype = p.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match etype {
                "user_message" => {
                    let text = p
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if text.is_empty() {
                        return Some(CodexRecord::Ignore);
                    }
                    Some(CodexRecord::TurnItem {
                        timestamp,
                        role: Role::User,
                        text,
                        thinking: None,
                        tool_calls: Vec::new(),
                        tool_results: Vec::new(),
                    })
                }
                "agent_message" => {
                    let text = p
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if text.is_empty() {
                        return Some(CodexRecord::Ignore);
                    }
                    Some(CodexRecord::TurnItem {
                        timestamp,
                        role: Role::Assistant,
                        text,
                        thinking: None,
                        tool_calls: Vec::new(),
                        tool_results: Vec::new(),
                    })
                }
                _ => Some(CodexRecord::Ignore),
            }
        }
        _ => Some(CodexRecord::Ignore),
    }
}

fn extract_codex_text(val: Option<&Value>) -> String {
    match val {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => {
            let mut out = String::new();
            for item in items {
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
        _ => String::new(),
    }
}

fn parse_codex_exit_code(output: &str) -> Option<i32> {
    // Codex sometimes wraps tool output in JSON: {"output": "...", "metadata": {"exit_code": 1}}
    if output.starts_with('{')
        && let Ok(v) = serde_json::from_str::<Value>(output)
        && let Some(code) = v
            .get("metadata")
            .and_then(|m| m.get("exit_code"))
            .and_then(|c| c.as_i64())
    {
        return Some(code as i32);
    }
    crate::compact::detect_exit_code(output)
}

pub fn parse(bytes: &[u8], source_path: Option<&Path>) -> Result<JauntBundle> {
    let (records, warnings) = parse_jsonl_records(bytes, parse_line);

    let default_id = source_path
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let mut bundle = JauntBundle::new(Harness::Codex, default_id, PathBuf::new());
    bundle.parse_warnings = warnings;

    let mut call_meta: HashMap<String, (String, ToolKind)> = HashMap::new();

    for rec in records.into_iter().flatten() {
        match rec {
            CodexRecord::Meta {
                session_id,
                cwd,
                git_branch,
                timestamp,
            } => {
                if let Some(id) = session_id
                    && !id.is_empty()
                {
                    bundle.session_id = id;
                }
                if let Some(c) = cwd
                    && !c.is_empty()
                {
                    bundle.cwd = PathBuf::from(c);
                }
                if let Some(b) = git_branch {
                    bundle.git_branch = Some(b);
                }
                if let Some(ts) = timestamp
                    && bundle.created_at.is_none()
                {
                    bundle.created_at = Some(ts);
                }
            }
            CodexRecord::TurnContext {
                cwd,
                model,
                timestamp,
            } => {
                if let Some(c) = cwd
                    && bundle.cwd.as_os_str().is_empty()
                    && !c.is_empty()
                {
                    bundle.cwd = PathBuf::from(c);
                }
                if let Some(m) = model {
                    bundle.model = Some(m);
                }
                if let Some(ts) = timestamp {
                    bundle.updated_at = Some(ts);
                }
            }
            CodexRecord::TurnItem {
                timestamp,
                role,
                text,
                thinking,
                tool_calls,
                mut tool_results,
            } => {
                if let Some(ref ts) = timestamp {
                    if bundle.created_at.is_none() {
                        bundle.created_at = Some(ts.clone());
                    }
                    bundle.updated_at = Some(ts.clone());
                }
                for tc in &tool_calls {
                    call_meta.insert(tc.id.clone(), (tc.name.clone(), tc.kind));
                }
                for tr in &mut tool_results {
                    if let Some((name, kind)) = call_meta.get(&tr.tool_call_id) {
                        tr.tool_name = name.clone();
                        tr.kind = *kind;
                    } else if tr.tool_name.is_empty() {
                        tr.tool_name = "shell".to_string();
                        tr.kind = ToolKind::Shell;
                    }
                }
                // Unwrap JSON-encoded Codex shell outputs cleanly while preserving exit_code
                for tr in &mut tool_results {
                    if tr.content.starts_with('{')
                        && let Ok(v) = serde_json::from_str::<Value>(&tr.content)
                        && let Some(inner) = v.get("output").and_then(|s| s.as_str())
                    {
                        tr.content = inner.to_string();
                    }
                }
                // Deduplicate event_msg duplicates that mirror response_item messages
                if let Some(last) = bundle.turns.last()
                    && last.role == role
                    && !text.is_empty()
                    && last.text == text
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
                    usage: None,
                });
            }
            CodexRecord::Ignore => {}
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
                .codex_sessions_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from(".jaunt/sessions/codex"));
            base.join(now.format("%Y/%m/%d").to_string()).join(format!(
                "rollout-{}-{}.jsonl",
                now.format("%Y-%m-%dT%H-%M-%S"),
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
    let cwd_str = bundle.cwd.to_string_lossy().into_owned();

    let mut write_obj = |val: &Value| -> Result<()> {
        let line = serde_json::to_string(val)?;
        w.write_all(line.as_bytes())?;
        w.write_all(b"\n")?;
        bytes_written += line.len() + 1;
        Ok(())
    };

    // 1. session_meta
    write_obj(&json!({
        "timestamp": now_iso,
        "type": "session_meta",
        "payload": {
            "id": new_session_id,
            "timestamp": now_iso,
            "cwd": cwd_str,
            "originator": "jaunt",
            "cli_version": "0.1.0",
            "git": {
                "branch": bundle.git_branch.clone().unwrap_or_default()
            }
        }
    }))?;

    // 2. turn_context (only preserve model if same harness or OpenAI model family)
    let codex_model = bundle
        .model
        .as_deref()
        .and_then(|m| {
            let bare = m.rsplit('/').next().unwrap_or(m);
            if bundle.source_harness == Harness::Codex
                || bare.starts_with("gpt-")
                || bare.starts_with("o3")
                || bare.starts_with("o4")
                || bare.contains("codex")
            {
                Some(bare.to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "gpt-5-codex".to_string());
    write_obj(&json!({
        "timestamp": now_iso,
        "type": "turn_context",
        "payload": {
            "cwd": cwd_str,
            "model": codex_model,
            "approval_policy": "on-request",
            "sandbox_policy": { "mode": "workspace-write" }
        }
    }))?;

    // 3. response_items
    for turn in &bundle.turns {
        let ts = turn.timestamp.clone().unwrap_or_else(|| now_iso.clone());

        // No reasoning items: real reasoning items carry encrypted content issued by the provider,
        // which jaunt cannot produce. Reasoning from the old session is left out.
        if !turn.text.trim().is_empty() {
            let (role_str, text_type) = match turn.role {
                Role::User => ("user", "input_text"),
                Role::Assistant => ("assistant", "output_text"),
                Role::System => ("developer", "input_text"),
                Role::Tool => ("user", "input_text"),
            };
            write_obj(&json!({
                "timestamp": ts,
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": role_str,
                    "content": [{ "type": text_type, "text": turn.text }]
                }
            }))?;
        }

        for tc in &turn.tool_calls {
            write_obj(&json!({
                "timestamp": ts,
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": tc.name,
                    "arguments": serde_json::to_string(&tc.arguments)?,
                    "call_id": tc.id
                }
            }))?;
        }

        for tr in &turn.tool_results {
            if tr.tool_call_id.is_empty() {
                if !tr.content.trim().is_empty() {
                    write_obj(&json!({
                        "timestamp": ts,
                        "type": "response_item",
                        "payload": {
                            "type": "message",
                            "role": "user",
                            "content": [{ "type": "input_text", "text": format!("[{} output]\n{}", tr.tool_name, tr.content.trim()) }]
                        }
                    }))?;
                }
                continue;
            }
            let mut payload = json!({
                "type": "function_call_output",
                "call_id": tr.tool_call_id,
                "output": tr.content,
                "is_error": tr.is_error,
            });
            if let Some(code) = tr.exit_code {
                payload["exit_code"] = json!(code);
            }
            write_obj(&json!({
                "timestamp": ts,
                "type": "response_item",
                "payload": payload
            }))?;
        }
    }

    w.flush()?;

    let bin = Harness::Codex.binary_name();
    let (resume_command, launch_binary, launch_args) = if out_override.is_some() {
        (
            format!(
                "# written to {} (omit --out to write into Codex's store for `codex resume`)",
                crate::parsers::shell_quote(&out_path.to_string_lossy())
            ),
            None,
            Vec::new(),
        )
    } else {
        (
            format!("codex resume {}", new_session_id),
            Some(bin.to_string()),
            vec!["resume".to_string(), new_session_id.to_string()],
        )
    };
    Ok(EmitResult {
        target: Harness::Codex.slug().to_string(),
        session_id: new_session_id.to_string(),
        output_path: out_path,
        bytes_written,
        resume_command,
        launch_binary,
        launch_args,
        binary_installed: is_binary_installed(bin),
    })
}

pub fn discover(root: &Path, repo_cwd: &Path, out: &mut Vec<DiscoveredSession>) {
    let mut files = Vec::new();
    walk_files(
        root,
        4,
        &|p| p.extension().is_some_and(|e| e == "jsonl"),
        &mut files,
    );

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

        for line in head.split(|&b| b == b'\n').take(5) {
            if let Ok(v) = serde_json::from_slice::<Value>(line)
                && let Some(p) = v.get("payload")
            {
                if let Some(id) = p.get("id").and_then(|s| s.as_str()) {
                    session_id = id.to_string();
                }
                if let Some(c) = p.get("cwd").and_then(|s| s.as_str()) {
                    cwd = Some(PathBuf::from(c));
                    break;
                }
            }
        }

        let matches_repo = cwd_matches_repo(cwd.as_deref(), repo_cwd);
        out.push(DiscoveredSession {
            harness: Harness::Codex,
            session_id,
            path,
            cwd,
            size_bytes,
            modified_epoch_secs,
            matches_repo,
        });
    }
}
