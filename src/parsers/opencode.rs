use crate::ir::{
    Harness, RelayBundle, Role, ToolCall, ToolKind, ToolResult, Turn, TurnUsage,
    estimate_json_tokens,
};
use crate::parsers::{
    DiscoveredSession, EmitResult, HarnessRoots, cwd_matches_repo, file_mtime_epoch,
    is_binary_installed, walk_files,
};
use anyhow::{Context, Result};
use chrono::Utc;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Parse either:
/// 1. Single-file OpenCode session export JSON (`{ "info": {...}, "messages": [...] }`), OR
/// 2. OpenCode storage session JSON (`storage/session/<proj>/<ses_id>.json`) automatically joining
///    sibling `storage/message/<ses_id>/*.json` and `storage/part/<msg_id>/*.json` if present.
pub fn parse(bytes: &[u8], source_path: Option<&Path>) -> Result<RelayBundle> {
    let val: Value =
        serde_json::from_slice(bytes).context("invalid OpenCode session JSON")?;

    let default_id = source_path
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let info = val.get("info").unwrap_or(&val);
    let session_id = info
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or(&default_id)
        .to_string();
    let cwd = info
        .get("directory")
        .or_else(|| info.get("cwd"))
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .unwrap_or_default();

    let mut bundle = RelayBundle::new(Harness::OpenCode, session_id.clone(), cwd);
    if let Some(created) = info
        .get("time")
        .and_then(|t| t.get("created"))
        .and_then(|v| v.as_i64())
    {
        bundle.created_at = chrono::DateTime::from_timestamp_millis(created).map(|d| d.to_rfc3339());
    }
    if let Some(updated) = info
        .get("time")
        .and_then(|t| t.get("updated"))
        .and_then(|v| v.as_i64())
    {
        bundle.updated_at = chrono::DateTime::from_timestamp_millis(updated).map(|d| d.to_rfc3339());
    }
    if let Some(br) = info.get("gitBranch").and_then(|v| v.as_str()) {
        if !br.is_empty() {
            bundle.git_branch = Some(br.to_string());
        }
    }

    if let Some(messages) = val.get("messages").and_then(|v| v.as_array()) {
        for msg_entry in messages {
            ingest_opencode_message(msg_entry, &mut bundle);
        }
    } else if let Some(path) = source_path {
        // Check OpenCode on-disk storage tree layout:
        // <storage>/session/<project>/<session_id>.json
        // <storage>/message/<session_id>/<msg_id>.json
        // <storage>/part/<msg_id>/<part_id>.json
        if let Some(storage_root) = path.parent().and_then(|p| p.parent()).and_then(|p| p.parent()) {
            let msg_dir = storage_root.join("message").join(&session_id);
            let part_root = storage_root.join("part");
            if msg_dir.is_dir() {
                let mut msg_files: Vec<PathBuf> = fs::read_dir(&msg_dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|e| e == "json"))
                    .collect();
                msg_files.sort();
                for mf in msg_files {
                    let Ok(mb) = fs::read(&mf) else { continue };
                    let Ok(msg_info) = serde_json::from_slice::<Value>(&mb) else { continue };
                    let msg_id = msg_info
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let mut parts = Vec::new();
                    let pdir = part_root.join(msg_id);
                    if pdir.is_dir() {
                        let mut pfiles: Vec<PathBuf> = fs::read_dir(&pdir)
                            .into_iter()
                            .flatten()
                            .flatten()
                            .map(|e| e.path())
                            .filter(|p| p.extension().is_some_and(|e| e == "json"))
                            .collect();
                        pfiles.sort();
                        for pf in pfiles {
                            if let Ok(pb) = fs::read(&pf) {
                                if let Ok(pv) = serde_json::from_slice::<Value>(&pb) {
                                    parts.push(pv);
                                }
                            }
                        }
                    }
                    let combined = json!({ "info": msg_info, "parts": parts });
                    ingest_opencode_message(&combined, &mut bundle);
                }
            }
        }
    }

    Ok(bundle)
}

fn ingest_opencode_message(entry: &Value, bundle: &mut RelayBundle) {
    let info = entry.get("info").unwrap_or(entry);
    let role_str = info.get("role").and_then(|v| v.as_str()).unwrap_or("assistant");
    let role = match role_str {
        "user" => Role::User,
        "system" => Role::System,
        "tool" => Role::Tool,
        _ => Role::Assistant,
    };

    if let Some(model_id) = info.get("modelID").and_then(|v| v.as_str()) {
        if let Some(prov) = info.get("providerID").and_then(|v| v.as_str()) {
            bundle.model = Some(format!("{}/{}", prov, model_id));
        } else {
            bundle.model = Some(model_id.to_string());
        }
    }

    let timestamp = info
        .get("time")
        .and_then(|t| t.get("created"))
        .and_then(|v| v.as_i64())
        .and_then(chrono::DateTime::from_timestamp_millis)
        .map(|d| d.to_rfc3339());

    let usage = info.get("tokens").and_then(|v| v.as_object()).map(|t| TurnUsage {
        input_tokens: t.get("input").and_then(|v| v.as_u64()).unwrap_or(0),
        output_tokens: t.get("output").and_then(|v| v.as_u64()).unwrap_or(0),
        cache_read_tokens: t
            .get("cache")
            .and_then(|c| c.get("read"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
        cache_write_tokens: t
            .get("cache")
            .and_then(|c| c.get("write"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0),
    });

    let mut text_parts = Vec::new();
    let mut thinking_parts = Vec::new();
    let mut tool_calls = Vec::new();
    let mut tool_results = Vec::new();

    if let Some(parts) = entry.get("parts").and_then(|v| v.as_array()) {
        for part in parts {
            let ptype = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match ptype {
                "text" => {
                    if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                        text_parts.push(t.to_string());
                    }
                }
                "reasoning" | "thinking" => {
                    if let Some(t) = part
                        .get("text")
                        .or_else(|| part.get("thinking"))
                        .and_then(|v| v.as_str())
                    {
                        thinking_parts.push(t.to_string());
                    }
                }
                "tool" => {
                    let call_id = part
                        .get("callID")
                        .or_else(|| part.get("id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let name = part
                        .get("tool")
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool")
                        .to_string();
                    let kind = ToolKind::classify(&name);
                    let state = part.get("state");
                    let input = state
                        .and_then(|s| s.get("input"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let raw_tokens = estimate_json_tokens(&input) + 4;
                    tool_calls.push(ToolCall {
                        id: call_id.clone(),
                        name: name.clone(),
                        kind,
                        arguments: input,
                        raw_tokens,
                    });

                    if let Some(st) = state {
                        let status = st.get("status").and_then(|v| v.as_str()).unwrap_or("");
                        let is_error = status == "error" || st.get("error").is_some();
                        let exit_code = st
                            .get("metadata")
                            .and_then(|m| m.get("exitCode").or_else(|| m.get("exit_code")))
                            .and_then(|v| v.as_i64())
                            .map(|c| c as i32);
                        let output = st
                            .get("output")
                            .and_then(|v| v.as_str())
                            .or_else(|| st.get("error").and_then(|v| v.as_str()))
                            .unwrap_or("")
                            .to_string();
                        if !output.is_empty() || is_error {
                            tool_results.push(ToolResult {
                                tool_call_id: call_id,
                                tool_name: name,
                                kind,
                                content: output,
                                is_error,
                                exit_code,
                                duration_ms: None,
                                folded: false,
                                original_tokens: 0,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let thinking = if thinking_parts.is_empty() {
        None
    } else {
        Some(thinking_parts.join("\n"))
    };

    if text_parts.is_empty()
        && thinking.is_none()
        && tool_calls.is_empty()
        && tool_results.is_empty()
    {
        return;
    }

    // If this message contains both tool_calls and tool_results (OpenCode combines them on assistant parts),
    // split tool_results into a clean subsequent Role::Tool turn so IR invariants match all other harnesses.
    let index = bundle.turns.len();
    if role == Role::Assistant && !tool_results.is_empty() && !tool_calls.is_empty() {
        bundle.turns.push(Turn {
            index,
            role,
            timestamp: timestamp.clone(),
            text: text_parts.join("\n"),
            thinking,
            tool_calls,
            tool_results: Vec::new(),
            usage,
        });
        let next_idx = bundle.turns.len();
        bundle.turns.push(Turn {
            index: next_idx,
            role: Role::Tool,
            timestamp,
            text: String::new(),
            thinking: None,
            tool_calls: Vec::new(),
            tool_results,
            usage: None,
        });
    } else {
        bundle.turns.push(Turn {
            index,
            role,
            timestamp,
            text: text_parts.join("\n"),
            thinking,
            tool_calls,
            tool_results,
            usage,
        });
    }
}

pub fn write(
    bundle: &RelayBundle,
    new_session_id: &str,
    out_override: Option<&Path>,
    roots: &HarnessRoots,
) -> Result<EmitResult> {
    let ses_id = format!("ses_{}", &new_session_id.replace('-', "")[..16]);
    let out_path = match out_override {
        Some(p) => p.to_path_buf(),
        None => {
            let base = roots
                .opencode_storage_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from(".relay/sessions/opencode"));
            base.join("relay-imports").join(format!("{}.json", ses_id))
        }
    };

    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory '{}'", parent.display()))?;
    }

    let now_ms = Utc::now().timestamp_millis();
    let cwd_str = bundle.cwd.to_string_lossy().into_owned();
    let (provider_id, model_id) = match bundle.model.as_deref() {
        Some(m) => match m.split_once('/') {
            Some((p, id)) => (p.to_string(), id.to_string()),
            None => ("anthropic".to_string(), m.to_string()),
        },
        None => ("anthropic".to_string(), "claude-sonnet-4-6".to_string()),
    };

    // Map tool_call_id -> ToolResult so OpenCode's combined `tool` part includes both input & output
    let mut results_by_call: std::collections::HashMap<&str, &ToolResult> =
        std::collections::HashMap::new();
    for turn in &bundle.turns {
        for tr in &turn.tool_results {
            if !tr.tool_call_id.is_empty() {
                results_by_call.insert(tr.tool_call_id.as_str(), tr);
            }
        }
    }
    let mut consumed_results: std::collections::HashSet<String> = std::collections::HashSet::new();

    let mut messages = Vec::new();
    for (idx, turn) in bundle.turns.iter().enumerate() {
        let msg_id = format!("msg_{:04}", idx);
        let role_str = match turn.role {
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::System => "system",
            Role::Tool => "assistant",
        };

        let mut parts = Vec::new();
        if let Some(ref th) = turn.thinking {
            parts.push(json!({
                "id": format!("prt_{}_th", idx),
                "type": "reasoning",
                "text": th
            }));
        }
        if !turn.text.is_empty() {
            parts.push(json!({
                "id": format!("prt_{}_tx", idx),
                "type": "text",
                "text": turn.text
            }));
        }
        for (ti, tc) in turn.tool_calls.iter().enumerate() {
            let mut state_obj = json!({
                "status": "completed",
                "input": tc.arguments
            });
            if let Some(tr) = results_by_call.get(tc.id.as_str()) {
                consumed_results.insert(tc.id.clone());
                state_obj["status"] = json!(if tr.is_error { "error" } else { "completed" });
                state_obj["output"] = json!(tr.content);
                if tr.is_error {
                    state_obj["error"] = json!(tr.content);
                }
                if let Some(code) = tr.exit_code {
                    state_obj["metadata"] = json!({ "exitCode": code });
                }
            }
            parts.push(json!({
                "id": format!("prt_{}_tc_{}", idx, ti),
                "type": "tool",
                "callID": tc.id,
                "tool": tc.name,
                "state": state_obj
            }));
        }

        // Emit any unattached tool results (e.g. from orphan tool turns)
        for (ri, tr) in turn.tool_results.iter().enumerate() {
            if !tr.tool_call_id.is_empty() && consumed_results.contains(&tr.tool_call_id) {
                continue;
            }
            let mut state_obj = json!({
                "status": if tr.is_error { "error" } else { "completed" },
                "input": {},
                "output": tr.content
            });
            if tr.is_error {
                state_obj["error"] = json!(tr.content);
            }
            if let Some(code) = tr.exit_code {
                state_obj["metadata"] = json!({ "exitCode": code });
            }
            parts.push(json!({
                "id": format!("prt_{}_tr_{}", idx, ri),
                "type": "tool",
                "callID": tr.tool_call_id,
                "tool": tr.tool_name,
                "state": state_obj
            }));
        }

        if parts.is_empty() {
            continue;
        }

        messages.push(json!({
            "info": {
                "id": msg_id,
                "sessionID": ses_id,
                "role": role_str,
                "providerID": provider_id,
                "modelID": model_id,
                "time": { "created": now_ms + (idx as i64 * 10) }
            },
            "parts": parts
        }));
    }

    let doc = json!({
        "info": {
            "id": ses_id,
            "projectID": "relay",
            "directory": cwd_str,
            "gitBranch": bundle.git_branch.clone().unwrap_or_default(),
            "title": if bundle.state.current_goal.is_empty() {
                "Relay Teleported Session".to_string()
            } else {
                crate::ir::preview_label(&bundle.state.current_goal, 72)
            },
            "time": {
                "created": now_ms,
                "updated": now_ms
            }
        },
        "messages": messages
    });

    let serialized = serde_json::to_vec_pretty(&doc)?;
    fs::write(&out_path, &serialized)
        .with_context(|| format!("failed to write '{}'", out_path.display()))?;

    let bin = Harness::OpenCode.binary_name();
    let out_str = out_path.to_string_lossy().into_owned();
    Ok(EmitResult {
        target: Harness::OpenCode.slug().to_string(),
        session_id: ses_id.clone(),
        output_path: out_path,
        bytes_written: serialized.len(),
        resume_command: format!("opencode import '{}' && opencode -s {}", out_str, ses_id),
        launch_binary: Some(bin.to_string()),
        launch_args: vec!["import".to_string(), out_str],
        binary_installed: is_binary_installed(bin),
    })
}

pub fn discover(root: &Path, repo_cwd: &Path, out: &mut Vec<DiscoveredSession>) {
    let mut files = Vec::new();
    walk_files(
        root,
        4,
        &|p| {
            p.extension().is_some_and(|e| e == "json")
                && !p.to_string_lossy().contains("/part/")
                && !p.to_string_lossy().contains("/message/")
        },
        &mut files,
    );

    for path in files {
        let (size_bytes, modified_epoch_secs) = file_mtime_epoch(&path);
        if size_bytes == 0 || size_bytes > 50 * 1024 * 1024 {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else { continue };
        let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        let info = val.get("info").unwrap_or(&val);
        let Some(id) = info.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let cwd = info
            .get("directory")
            .or_else(|| info.get("cwd"))
            .and_then(|v| v.as_str())
            .map(PathBuf::from);
        let matches_repo = cwd_matches_repo(cwd.as_deref(), repo_cwd);
        out.push(DiscoveredSession {
            harness: Harness::OpenCode,
            session_id: id.to_string(),
            path,
            cwd,
            size_bytes,
            modified_epoch_secs,
            matches_repo,
        });
    }
}
