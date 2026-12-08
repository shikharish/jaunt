use crate::ir::{
    Harness, JauntBundle, Role, ToolCall, ToolKind, ToolResult, Turn, TurnUsage,
    estimate_json_tokens,
};
use crate::parsers::{
    DiscoveredSession, EmitResult, HarnessRoots, cwd_matches_repo, file_mtime_epoch,
    is_binary_installed, parse_jsonl_records, read_head_bytes, walk_files,
};
use anyhow::{Context, Result};
use chrono::Utc;
use serde_json::{Value, json};
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

enum AgyRecord {
    Meta {
        session_id: Option<String>,
        cwd: Option<String>,
        git_branch: Option<String>,
        model: Option<String>,
        timestamp: Option<String>,
    },
    Step {
        timestamp: Option<String>,
        role: Role,
        model: Option<String>,
        text: String,
        thinking: Option<String>,
        tool_calls: Vec<ToolCall>,
        tool_results: Vec<ToolResult>,
        usage: Option<TurnUsage>,
        inferred_cwd: Option<String>,
    },
    Ignore,
}

fn parse_line(line: &[u8]) -> Option<AgyRecord> {
    let val: Value = serde_json::from_slice(line).ok()?;
    let obj = val.as_object()?;
    let step_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let timestamp = obj
        .get("created_at")
        .or_else(|| obj.get("timestamp"))
        .and_then(|v| v.as_str())
        .map(str::to_string);

    match step_type {
        "JAUNT_META" | "RELAY_META" => Some(AgyRecord::Meta {
            session_id: obj
                .get("conversation_id")
                .or_else(|| obj.get("session_id"))
                .and_then(|v| v.as_str())
                .map(str::to_string),
            cwd: obj.get("cwd").and_then(|v| v.as_str()).map(str::to_string),
            git_branch: obj
                .get("git_branch")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            model: obj
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::to_string),
            timestamp,
        }),
        "USER_INPUT" => {
            let content = obj
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(AgyRecord::Step {
                timestamp,
                role: Role::User,
                model: None,
                text: content,
                thinking: None,
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
                usage: None,
                inferred_cwd: None,
            })
        }
        "SYSTEM_MESSAGE" | "CHECKPOINT" => {
            let content = obj
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(AgyRecord::Step {
                timestamp,
                role: Role::System,
                model: None,
                text: content,
                thinking: None,
                tool_calls: Vec::new(),
                tool_results: Vec::new(),
                usage: None,
                inferred_cwd: None,
            })
        }
        "ERROR_MESSAGE" => {
            let content = obj
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(AgyRecord::Step {
                timestamp,
                role: Role::Tool,
                model: None,
                text: String::new(),
                thinking: None,
                tool_calls: Vec::new(),
                tool_results: vec![ToolResult {
                    tool_call_id: String::new(),
                    tool_name: "runtime_error".to_string(),
                    kind: ToolKind::Other,
                    content,
                    is_error: true,
                    exit_code: Some(1),
                    duration_ms: None,
                    folded: false,
                    original_tokens: 0,
                }],
                usage: None,
                inferred_cwd: None,
            })
        }
        "PLANNER_RESPONSE" => {
            let model = obj
                .get("model")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let content = obj
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let thinking = obj
                .get("thinking")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let usage = Some(TurnUsage {
                input_tokens: obj
                    .get("input_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                output_tokens: obj
                    .get("output_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                cache_read_tokens: obj
                    .get("cache_read_tokens")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
                cache_write_tokens: 0,
            });

            let mut tool_calls = Vec::new();
            let mut inferred_cwd = None;
            let step_idx = obj.get("step_index").and_then(|v| v.as_u64()).unwrap_or(0);
            if let Some(calls) = obj.get("tool_calls").and_then(|v| v.as_array()) {
                for (ci, c) in calls.iter().enumerate() {
                    let name = c
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("tool")
                        .to_string();
                    let args = c.get("args").cloned().unwrap_or(Value::Null);
                    if inferred_cwd.is_none() {
                        if let Some(cwd_val) = args
                            .get("Cwd")
                            .and_then(|v| v.as_str())
                            .map(|s| s.trim().trim_matches('"').trim_matches('\''))
                            .filter(|s| !s.is_empty())
                        {
                            inferred_cwd = Some(cwd_val.to_string());
                        } else {
                            inferred_cwd = args
                                .get("Path")
                                .and_then(|v| v.as_str())
                                .map(|s| s.trim().trim_matches('"').trim_matches('\''))
                                .filter(|s| !s.is_empty())
                                .and_then(|p| Path::new(p).parent())
                                .map(|p| {
                                    if p.file_name().is_some_and(|n| n == ".agent-notes") {
                                        p.parent().unwrap_or(p)
                                    } else {
                                        p
                                    }
                                })
                                .map(|p| p.to_string_lossy().into_owned());
                        }
                    }
                    let id = c
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("agy_{}_{}", step_idx, ci));
                    let raw_tokens = estimate_json_tokens(&args) + 4;
                    let kind = ToolKind::classify(&name);
                    tool_calls.push(ToolCall {
                        id,
                        name,
                        kind,
                        arguments: args,
                        raw_tokens,
                    });
                }
            }

            Some(AgyRecord::Step {
                timestamp,
                role: Role::Assistant,
                model,
                text: content,
                thinking,
                tool_calls,
                tool_results: Vec::new(),
                usage,
                inferred_cwd,
            })
        }
        "GENERIC" => {
            let content = obj
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let tool_name = obj
                .get("tool_name")
                .and_then(|v| v.as_str())
                .unwrap_or("tool_output")
                .to_string();
            let tool_call_id = obj
                .get("tool_call_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let exit_code = obj
                .get("exit_code")
                .and_then(|v| v.as_i64())
                .map(|c| c as i32)
                .or_else(|| crate::compact::detect_exit_code(&content));
            let is_error = obj
                .get("is_error")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || exit_code.is_some_and(|c| c != 0);
            let kind = if tool_name != "tool_output" {
                ToolKind::classify(&tool_name)
            } else if content.contains("Command exited with code") {
                ToolKind::Shell
            } else {
                ToolKind::Other
            };
            Some(AgyRecord::Step {
                timestamp,
                role: Role::Tool,
                model: None,
                text: String::new(),
                thinking: None,
                tool_calls: Vec::new(),
                tool_results: vec![ToolResult {
                    tool_call_id,
                    tool_name,
                    kind,
                    content,
                    is_error,
                    exit_code,
                    duration_ms: None,
                    folded: false,
                    original_tokens: 0,
                }],
                usage: None,
                inferred_cwd: None,
            })
        }
        _ => Some(AgyRecord::Ignore),
    }
}

pub fn parse(bytes: &[u8], source_path: Option<&Path>) -> Result<JauntBundle> {
    let (records, warnings) = parse_jsonl_records(bytes, parse_line);

    // Derive conversation UUID from `.../brain/<conv-id>/.system_generated/logs/transcript.jsonl`
    let default_id = source_path
        .and_then(|p| {
            let comps: Vec<String> = p
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect();
            comps
                .iter()
                .position(|c| c == "brain")
                .and_then(|idx| comps.get(idx + 1).cloned())
                .or_else(|| p.file_stem().map(|s| s.to_string_lossy().into_owned()))
        })
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());

    let mut bundle = JauntBundle::new(Harness::Antigravity, default_id, PathBuf::new());
    bundle.parse_warnings = warnings;

    // Track pending tool calls so sequential GENERIC steps inherit exact tool_name/call_id
    let mut pending_calls: std::collections::VecDeque<(String, String, ToolKind)> =
        std::collections::VecDeque::new();

    for rec in records.into_iter().flatten() {
        match rec {
            AgyRecord::Meta {
                session_id,
                cwd,
                git_branch,
                model,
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
                if let Some(m) = model {
                    bundle.model = Some(m);
                }
                if let Some(ts) = timestamp
                    && bundle.created_at.is_none()
                {
                    bundle.created_at = Some(ts);
                }
            }
            AgyRecord::Step {
                timestamp,
                role,
                model,
                text,
                thinking,
                tool_calls,
                mut tool_results,
                usage,
                inferred_cwd,
            } => {
                if let Some(m) = model {
                    bundle.model = Some(m);
                }
                if bundle.cwd.as_os_str().is_empty()
                    && let Some(c) = inferred_cwd
                {
                    bundle.cwd = PathBuf::from(c);
                }
                if let Some(ref ts) = timestamp {
                    if bundle.created_at.is_none() {
                        bundle.created_at = Some(ts.clone());
                    }
                    bundle.updated_at = Some(ts.clone());
                }
                for tc in &tool_calls {
                    pending_calls.push_back((tc.id.clone(), tc.name.clone(), tc.kind));
                }
                for tr in &mut tool_results {
                    if tr.tool_call_id.is_empty()
                        && tr.tool_name != "runtime_error"
                        && let Some((cid, cname, ckind)) = pending_calls.pop_front()
                    {
                        tr.tool_call_id = cid;
                        if tr.tool_name == "tool_output" {
                            tr.tool_name = cname;
                            tr.kind = ckind;
                        }
                    }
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
            AgyRecord::Ignore => {}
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
    let out_path = match out_override {
        Some(p) => p.to_path_buf(),
        None => {
            let base = roots
                .agy_brain_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from(".jaunt/sessions/agy"));
            base.join(new_session_id)
                .join(".system_generated/logs/transcript.jsonl")
        }
    };

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory '{}'", parent.display()))?;
    }

    // Also emit a clean companion handoff markdown file next to transcript so `agy -i` can bootstrap immediately
    let handoff_name = if out_override.is_some() {
        let stem = out_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "jaunt".to_string());
        format!("{}.handoff.md", stem)
    } else {
        "jaunt-handoff.md".to_string()
    };
    let handoff_path = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(handoff_name);
    let handoff_text = crate::parsers::export::render_full_markdown(bundle);
    fs::write(&handoff_path, &handoff_text)
        .with_context(|| format!("failed to write '{}'", handoff_path.display()))?;

    let file = fs::File::create(&out_path)
        .with_context(|| format!("failed to create '{}'", out_path.display()))?;
    let mut w = BufWriter::new(file);
    let mut bytes_written = 0usize;
    let now_iso = Utc::now().to_rfc3339();
    let mut step_index = 0usize;

    let mut write_obj = |val: &Value| -> Result<()> {
        let line = serde_json::to_string(val)?;
        w.write_all(line.as_bytes())?;
        w.write_all(b"\n")?;
        bytes_written += line.len() + 1;
        Ok(())
    };

    // Header metadata line preserving cwd, branch, model, conversation_id cleanly
    write_obj(&json!({
        "step_index": step_index,
        "source": "jaunt",
        "type": "JAUNT_META",
        "status": "DONE",
        "created_at": now_iso,
        "conversation_id": new_session_id,
        "cwd": bundle.cwd.to_string_lossy(),
        "git_branch": bundle.git_branch.clone().unwrap_or_default(),
        "model": bundle.model.clone().unwrap_or_else(|| "gemini-4-neon".to_string())
    }))?;
    step_index += 1;

    for turn in &bundle.turns {
        let ts = turn.timestamp.clone().unwrap_or_else(|| now_iso.clone());
        match turn.role {
            Role::System => {
                write_obj(&json!({
                    "step_index": step_index,
                    "source": "system",
                    "type": "SYSTEM_MESSAGE",
                    "status": "DONE",
                    "created_at": ts,
                    "content": turn.text
                }))?;
                step_index += 1;
            }
            Role::User => {
                write_obj(&json!({
                    "step_index": step_index,
                    "source": "user",
                    "type": "USER_INPUT",
                    "status": "DONE",
                    "created_at": ts,
                    "content": turn.text
                }))?;
                step_index += 1;
            }
            Role::Assistant => {
                let mut rec = json!({
                    "step_index": step_index,
                    "source": "planner",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": ts,
                    "model": bundle.model.clone().unwrap_or_else(|| "gemini-4-neon".to_string()),
                    "content": turn.text
                });
                if let Some(ref th) = turn.thinking {
                    rec["thinking"] = json!(th);
                }
                if !turn.tool_calls.is_empty() {
                    let calls: Vec<Value> = turn
                        .tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.id,
                                "name": tc.name,
                                "args": tc.arguments
                            })
                        })
                        .collect();
                    rec["tool_calls"] = Value::Array(calls);
                }
                write_obj(&rec)?;
                step_index += 1;
            }
            Role::Tool => {
                for tr in &turn.tool_results {
                    let mut rec = json!({
                        "step_index": step_index,
                        "source": "tool",
                        "type": "GENERIC",
                        "status": "DONE",
                        "created_at": ts,
                        "tool_name": tr.tool_name,
                        "tool_call_id": tr.tool_call_id,
                        "is_error": tr.is_error,
                        "content": tr.content
                    });
                    if let Some(code) = tr.exit_code {
                        rec["exit_code"] = json!(code);
                    }
                    write_obj(&rec)?;
                    step_index += 1;
                }
            }
        }
    }

    w.flush()?;

    let bin = Harness::Antigravity.binary_name();
    let handoff_str = handoff_path.to_string_lossy().into_owned();
    Ok(EmitResult {
        target: Harness::Antigravity.slug().to_string(),
        session_id: new_session_id.to_string(),
        output_path: out_path,
        bytes_written,
        // Antigravity keeps conversations as protobuf rows in SQLite (`conversations/<id>.db`) and
        // `agy --resume` only accepts ids from there, so jaunt cannot create a resumable native
        // conversation. The honest path: start a new agy conversation seeded with the handoff.
        // Pass a short prompt pointing at the handoff file so `--launch` never hits Linux's 128 KB argv limit.
        resume_command: format!(
            "agy -i \"$(cat {})\"",
            crate::parsers::shell_quote(&handoff_str)
        ),
        launch_binary: Some(bin.to_string()),
        launch_args: vec![
            "-i".to_string(),
            format!(
                "Read '{}' and continue the task from where it stopped.",
                handoff_str
            ),
        ],
        binary_installed: is_binary_installed(bin),
    })
}

pub fn discover(root: &Path, repo_cwd: &Path, out: &mut Vec<DiscoveredSession>) {
    let mut files = Vec::new();
    walk_files(
        root,
        4,
        &|p| {
            p.file_name()
                .is_some_and(|n| n == "transcript.jsonl" || n == "transcript_full.jsonl")
        },
        &mut files,
    );

    // Deduplicate when both transcript.jsonl and transcript_full.jsonl exist in the same brain dir
    let mut seen_conv: std::collections::HashSet<String> = std::collections::HashSet::new();
    files.sort();

    for path in files {
        let (size_bytes, modified_epoch_secs) = file_mtime_epoch(&path);
        if size_bytes == 0 {
            continue;
        }
        let conv_id = path
            .strip_prefix(root)
            .ok()
            .and_then(|rel| rel.components().next())
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .filter(|s| !s.is_empty() && s != "transcript.jsonl" && s != "transcript_full.jsonl")
            .unwrap_or_else(|| {
                let comps: Vec<String> = path
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect();
                comps
                    .iter()
                    .rposition(|c| c == "brain")
                    .and_then(|idx| comps.get(idx + 1).cloned())
                    .unwrap_or_else(|| {
                        path.file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    })
            });
        if !seen_conv.insert(conv_id.clone()) {
            continue;
        }

        let head = read_head_bytes(&path, 16_384);
        let head_str = String::from_utf8_lossy(&head);
        let mut cwd: Option<PathBuf> = None;

        for line in head_str.lines().take(8) {
            if let Ok(v) = serde_json::from_str::<Value>(line)
                && let Some(c) = v.get("cwd").and_then(|s| s.as_str())
                && !c.is_empty()
            {
                cwd = Some(PathBuf::from(c));
                break;
            }
        }
        let repo_str = repo_cwd.to_string_lossy();
        let boundary_match = if !repo_str.is_empty() {
            head_str.match_indices(repo_str.as_ref()).any(|(pos, _)| {
                let after = head_str[pos + repo_str.len()..].chars().next();
                matches!(
                    after,
                    None | Some('/' | '"' | '\'' | '\\' | ' ' | '\n' | '\r' | '\t')
                )
            })
        } else {
            false
        };
        let matches_repo = cwd_matches_repo(cwd.as_deref(), repo_cwd) || boundary_match;

        out.push(DiscoveredSession {
            harness: Harness::Antigravity,
            session_id: conv_id,
            path,
            cwd,
            size_bytes,
            modified_epoch_secs,
            matches_repo,
        });
    }
}
