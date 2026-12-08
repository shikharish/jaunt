use crate::ir::{
    Harness, JauntBundle, Role, ToolCall, ToolKind, ToolResult, Turn, TurnUsage,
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
pub fn parse(bytes: &[u8], source_path: Option<&Path>) -> Result<JauntBundle> {
    let val: Value = serde_json::from_slice(bytes).context("invalid OpenCode session JSON")?;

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

    let mut bundle = JauntBundle::new(Harness::OpenCode, session_id.clone(), cwd);
    if let Some(created) = info
        .get("time")
        .and_then(|t| t.get("created"))
        .and_then(|v| v.as_i64())
    {
        bundle.created_at =
            chrono::DateTime::from_timestamp_millis(created).map(|d| d.to_rfc3339());
    }
    if let Some(updated) = info
        .get("time")
        .and_then(|t| t.get("updated"))
        .and_then(|v| v.as_i64())
    {
        bundle.updated_at =
            chrono::DateTime::from_timestamp_millis(updated).map(|d| d.to_rfc3339());
    }
    if let Some(br) = info.get("gitBranch").and_then(|v| v.as_str())
        && !br.is_empty()
    {
        bundle.git_branch = Some(br.to_string());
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
        if !is_safe_path_component(&session_id) {
            bundle.parse_warnings += 1;
        } else if let Some(storage_root) = path
            .parent()
            .and_then(|p| p.parent())
            .and_then(|p| p.parent())
        {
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
                    let Ok(msg_info) = serde_json::from_slice::<Value>(&mb) else {
                        continue;
                    };
                    let msg_id = msg_info.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    let mut parts = Vec::new();
                    if is_safe_path_component(msg_id) {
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
                                if let Ok(pb) = fs::read(&pf)
                                    && let Ok(pv) = serde_json::from_slice::<Value>(&pb)
                                {
                                    parts.push(pv);
                                }
                            }
                        }
                    } else if !msg_id.is_empty() {
                        bundle.parse_warnings += 1;
                    }
                    let combined = json!({ "info": msg_info, "parts": parts });
                    ingest_opencode_message(&combined, &mut bundle);
                }
            }
        }
    }

    Ok(bundle)
}

fn ingest_opencode_message(entry: &Value, bundle: &mut JauntBundle) {
    let info = entry.get("info").unwrap_or(entry);
    let role_str = info
        .get("role")
        .and_then(|v| v.as_str())
        .unwrap_or("assistant");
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

    let usage = info
        .get("tokens")
        .and_then(|v| v.as_object())
        .map(|t| TurnUsage {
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

/// OpenCode identifier: `<prefix>_` + 12 hex chars of (ms * 0x1000 + counter) (bitwise-negated for
/// descending ids such as sessions) + 14 random base62 chars. Mirrors OpenCode's `Identifier.create`,
/// so message/part ids sort in creation order exactly like ids OpenCode makes itself.
fn opencode_id(prefix: &str, descending: bool, ts_ms: i64, counter: u64) -> String {
    let mut now: u64 = (ts_ms as u64).wrapping_mul(0x1000).wrapping_add(counter);
    if descending {
        now = !now;
    }
    let mut out = String::with_capacity(prefix.len() + 27);
    out.push_str(prefix);
    out.push('_');
    for i in 0..6 {
        let byte = (now >> (40 - 8 * i)) & 0xff;
        out.push_str(&format!("{:02x}", byte));
    }
    const B62: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let rnd = uuid::Uuid::new_v4();
    for b in rnd.as_bytes().iter().take(14) {
        out.push(B62[(*b as usize) % 62] as char);
    }
    out
}

/// OpenCode keys projects by the repo's root commit (sorted `git rev-list --max-parents=0 --all`,
/// overridable by a cached `.git/opencode` file); non-git directories use "global".
pub fn opencode_project_id(cwd: &Path) -> String {
    if cwd.as_os_str().is_empty() {
        return "global".to_string();
    }
    let git_dir = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| {
            let d = PathBuf::from(String::from_utf8_lossy(&o.stdout).trim());
            if d.is_absolute() { d } else { cwd.join(d) }
        });
    let Some(git_dir) = git_dir else {
        return "global".to_string();
    };
    if let Ok(cached) = fs::read_to_string(git_dir.join("opencode")) {
        let c = cached.trim();
        if !c.is_empty() {
            return c.to_string();
        }
    }
    let roots = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-list", "--max-parents=0", "--all"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut ids: Vec<&str> = roots
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    ids.sort_unstable();
    ids.first()
        .map(|s| s.to_string())
        .unwrap_or_else(|| "global".to_string())
}

/// The model the imported session continues with. OpenCode fails with "model not found" when a
/// session names a model its providers don't have (e.g. an Antigravity model), so: keep the model of
/// an OpenCode source session; otherwise use OpenCode's configured default (`model` in
/// opencode.json); otherwise map Claude/GPT model names to their provider; otherwise fall back.
fn opencode_model(bundle: &JauntBundle) -> (String, String) {
    let split = |m: &str| {
        m.split_once('/')
            .map(|(p, id)| (p.to_string(), id.to_string()))
    };
    if bundle.source_harness == Harness::OpenCode
        && let Some(pm) = bundle.model.as_deref().and_then(split)
    {
        return pm;
    }
    let config_dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| crate::parsers::home_dir().map(|h| h.join(".config")));
    if let Some(dir) = config_dir {
        for name in ["opencode.json", "opencode.jsonc", "config.json"] {
            let Ok(text) = fs::read_to_string(dir.join("opencode").join(name)) else {
                continue;
            };
            // tolerate // comments in .jsonc
            let cleaned: String = text
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect::<Vec<_>>()
                .join("\n");
            if let Ok(v) = serde_json::from_str::<Value>(&cleaned)
                && let Some(pm) = v.get("model").and_then(|m| m.as_str()).and_then(split)
            {
                return pm;
            }
        }
    }
    if let Some(m) = bundle.model.as_deref() {
        let id = m.rsplit('/').next().unwrap_or(m);
        if id.starts_with("claude") {
            return ("anthropic".to_string(), id.to_string());
        }
        if id.starts_with("gpt") || id.starts_with("o3") || id.starts_with("o4") {
            return ("openai".to_string(), id.to_string());
        }
    }
    ("anthropic".to_string(), "claude-sonnet-5-5".to_string())
}

/// Writes an `opencode export`-compatible JSON document (OpenCode 1.x stores sessions in SQLite,
/// so the supported way in is `opencode import <file>`; the resume command does exactly that).
pub fn write(
    bundle: &JauntBundle,
    _new_session_id: &str,
    out_override: Option<&Path>,
    roots: &HarnessRoots,
) -> Result<EmitResult> {
    let now_ms = Utc::now().timestamp_millis();
    // Give every message/part its own millisecond, ending at `now`, so ids sort in turn order.
    let n_slots = bundle.turns.len() as i64 * 2 + 4;
    let base_ms = now_ms - n_slots;
    let mut tick: i64 = 0;
    let mut next_ts = || {
        tick += 1;
        base_ms + tick
    };

    let ses_id = opencode_id("ses", true, base_ms, 1);
    let out_path = match out_override {
        Some(p) => p.to_path_buf(),
        None => {
            let base = roots
                .opencode_storage_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from(".jaunt/sessions/opencode"));
            base.join("jaunt-imports").join(format!("{}.json", ses_id))
        }
    };
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory '{}'", parent.display()))?;
    }

    let cwd_str = bundle.cwd.to_string_lossy().into_owned();
    let (provider_id, model_id) = opencode_model(bundle);

    let mut results_by_call: std::collections::HashMap<&str, &ToolResult> =
        std::collections::HashMap::new();
    for turn in &bundle.turns {
        for tr in &turn.tool_results {
            if !tr.tool_call_id.is_empty() {
                results_by_call.insert(tr.tool_call_id.as_str(), tr);
            }
        }
    }
    let mut consumed: std::collections::HashSet<String> = std::collections::HashSet::new();

    let tool_state = |input: &Value, tr: Option<&ToolResult>, ts: i64| -> Value {
        match tr {
            Some(tr) if tr.is_error => json!({
                "status": "error",
                "input": input,
                "error": tr.content,
                "time": { "start": ts, "end": ts },
            }),
            Some(tr) => {
                let mut meta = json!({ "output": tr.content, "truncated": false });
                if let Some(code) = tr.exit_code {
                    meta["exit"] = json!(code);
                }
                json!({
                    "status": "completed",
                    "input": input,
                    "output": tr.content,
                    "title": tr.tool_name,
                    "metadata": meta,
                    "time": { "start": ts, "end": ts },
                })
            }
            None => json!({
                "status": "completed",
                "input": input,
                "output": "",
                "title": "",
                "metadata": {},
                "time": { "start": ts, "end": ts },
            }),
        }
    };

    let mut messages: Vec<Value> = Vec::new();
    let mut last_user_id: Option<String> = None;
    let mut counter: u64 = 0;
    for turn in &bundle.turns {
        // OpenCode has only `user` and `assistant` messages; tool results live inside the
        // assistant's `tool` part, and jaunt's system handoff becomes a user message.
        let is_user = matches!(turn.role, Role::User | Role::System);
        let ts = next_ts();
        counter += 1;
        let msg_id = opencode_id("msg", false, ts, counter);
        let mut parts: Vec<Value> = Vec::new();
        let mut part_n: u64 = 0;
        let mut part = |mut v: Value| {
            part_n += 1;
            v["id"] = json!(opencode_id("prt", false, ts, part_n));
            v["sessionID"] = json!(ses_id);
            v["messageID"] = json!(msg_id);
            parts.push(v);
        };

        // No reasoning parts: OpenCode drops unsigned reasoning when it sends history to Anthropic,
        // which can leave an empty assistant message that the API rejects.
        if !turn.text.trim().is_empty() {
            part(json!({ "type": "text", "text": turn.text, "time": { "start": ts, "end": ts } }));
        }
        for tc in &turn.tool_calls {
            let tr = results_by_call.get(tc.id.as_str()).copied();
            if tr.is_some() {
                consumed.insert(tc.id.clone());
            }
            part(json!({
                "type": "tool",
                "callID": tc.id,
                "tool": tc.name,
                "state": tool_state(&tc.arguments, tr, ts),
            }));
        }
        let orphan_results: Vec<&ToolResult> = turn
            .tool_results
            .iter()
            .filter(|tr| tr.tool_call_id.is_empty() || !consumed.contains(&tr.tool_call_id))
            .collect();
        if is_user {
            // A user turn cannot carry tool parts in OpenCode; keep orphan outputs as text.
            for tr in orphan_results {
                part(json!({
                    "type": "text",
                    "text": format!("[{} output]\n{}", tr.tool_name, tr.content),
                    "time": { "start": ts, "end": ts },
                }));
            }
        } else {
            for (oi, tr) in orphan_results.into_iter().enumerate() {
                let call_id = if tr.tool_call_id.is_empty() {
                    format!("jaunt_orphan_{}_{}", counter, oi)
                } else {
                    tr.tool_call_id.clone()
                };
                part(json!({
                    "type": "tool",
                    "callID": call_id,
                    "tool": tr.tool_name,
                    "state": tool_state(&json!({}), Some(tr), ts),
                }));
            }
        }
        if parts.is_empty() {
            continue;
        }

        let info = if is_user {
            last_user_id = Some(msg_id.clone());
            json!({
                "id": msg_id,
                "sessionID": ses_id,
                "role": "user",
                "time": { "created": ts },
                "agent": "build",
                "model": { "providerID": provider_id, "modelID": model_id },
            })
        } else {
            let parent =
                match &last_user_id {
                    Some(id) => id.clone(),
                    None => {
                        // OpenCode requires every assistant message to answer a user message.
                        let uid = opencode_id("msg", false, base_ms, 0);
                        messages.insert(0, json!({
                        "info": {
                            "id": uid, "sessionID": ses_id, "role": "user",
                            "time": { "created": base_ms }, "agent": "build",
                            "model": { "providerID": provider_id, "modelID": model_id },
                        },
                        "parts": [{
                            "id": opencode_id("prt", false, base_ms, 0), "sessionID": ses_id,
                            "messageID": uid, "type": "text",
                            "text": "[jaunt] Continue the session below.",
                        }],
                    }));
                        last_user_id = Some(uid.clone());
                        uid
                    }
                };
            json!({
                "id": msg_id,
                "sessionID": ses_id,
                "role": "assistant",
                "parentID": parent,
                "mode": "build",
                "agent": "build",
                "path": { "cwd": cwd_str, "root": cwd_str },
                "cost": 0,
                "tokens": { "total": 0, "input": 0, "output": 0, "reasoning": 0,
                            "cache": { "read": 0, "write": 0 } },
                "modelID": model_id,
                "providerID": provider_id,
                "time": { "created": ts, "completed": ts },
                "finish": if turn.tool_calls.is_empty() { "stop" } else { "tool-calls" },
            })
        };
        messages.push(json!({ "info": info, "parts": parts }));
    }

    let short = &ses_id[ses_id.len() - 8..];
    let doc = json!({
        "info": {
            "id": ses_id,
            "slug": format!("jaunt-{}", short.to_ascii_lowercase()),
            "projectID": opencode_project_id(&bundle.cwd),
            "directory": cwd_str,
            "path": "",
            "title": if bundle.state.current_goal.is_empty() {
                "Jaunt handoff".to_string()
            } else {
                crate::ir::preview_label(&bundle.state.current_goal, 72)
            },
            "agent": "build",
            "model": { "id": model_id, "providerID": provider_id },
            "version": "jaunt",
            "cost": 0,
            "tokens": { "input": 0, "output": 0, "reasoning": 0, "cache": { "read": 0, "write": 0 } },
            "time": { "created": base_ms, "updated": now_ms },
        },
        "messages": messages,
    });

    let serialized = serde_json::to_vec_pretty(&doc)?;
    fs::write(&out_path, &serialized)
        .with_context(|| format!("failed to write '{}'", out_path.display()))?;

    let bin = opencode_bin();
    let out_str = out_path.to_string_lossy().into_owned();
    Ok(EmitResult {
        target: Harness::OpenCode.slug().to_string(),
        session_id: ses_id.clone(),
        output_path: out_path,
        bytes_written: serialized.len(),
        resume_command: format!(
            "opencode import '{}' && opencode -s {}",
            out_str.replace('\'', "'\\''"),
            ses_id
        ),
        launch_binary: Some(bin.clone()),
        launch_args: vec!["-s".to_string(), ses_id],
        binary_installed: is_binary_installed(&bin),
    })
}

pub(crate) fn opencode_bin() -> String {
    std::env::var("JAUNT_OPENCODE_BIN").unwrap_or_else(|_| "opencode".to_string())
}

/// OpenCode 1.x stores sessions in SQLite (`opencode.db`). Its own `export` command is the stable
/// way to read one, so jaunt asks it instead of depending on the database schema.
pub fn export_via_cli(session_id: &str) -> Result<Vec<u8>> {
    if session_id.is_empty() || session_id.starts_with('-') {
        anyhow::bail!("invalid OpenCode session ID '{}'", session_id);
    }
    let out = std::process::Command::new(opencode_bin())
        .args(["export", "--", session_id])
        .output()
        .with_context(|| "failed to run `opencode export` (is OpenCode installed?)")?;
    if !out.status.success() {
        anyhow::bail!(
            "`opencode export {}` failed: {}",
            session_id,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let start = out.stdout.iter().position(|&b| b == b'{').unwrap_or(0);
    Ok(out.stdout[start..].to_vec())
}

/// List OpenCode 1.x sessions through `opencode session list --format json` when OpenCode's
/// SQLite store exists. Sessions are addressed as `opencode://<id>`.
pub fn discover_via_cli(roots: &HarnessRoots, repo_cwd: &Path, out: &mut Vec<DiscoveredSession>) {
    let data_dir = roots
        .opencode_storage_dir
        .as_ref()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(|d| PathBuf::from(d).join("opencode")));
    let Some(data_dir) = data_dir else { return };
    if !data_dir.join("opencode.db").is_file() || !is_binary_installed(&opencode_bin()) {
        return;
    }
    let Ok(res) = std::process::Command::new(opencode_bin())
        .args(["session", "list", "--format", "json"])
        .current_dir(repo_cwd)
        .output()
    else {
        return;
    };
    if !res.status.success() {
        return;
    }
    let start = res.stdout.iter().position(|&b| b == b'[').unwrap_or(0);
    let Ok(list) = serde_json::from_slice::<Vec<Value>>(&res.stdout[start..]) else {
        return;
    };
    for s in list {
        let Some(id) = s.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let cwd = s
            .get("directory")
            .and_then(|v| v.as_str())
            .map(PathBuf::from);
        let updated = s.get("updated").and_then(|v| v.as_u64()).unwrap_or(0) / 1000;
        out.push(DiscoveredSession {
            harness: Harness::OpenCode,
            session_id: id.to_string(),
            path: PathBuf::from(format!("opencode://{}", id)),
            matches_repo: cwd_matches_repo(cwd.as_deref(), repo_cwd),
            cwd,
            size_bytes: 0,
            modified_epoch_secs: updated,
        });
    }
}

pub fn discover(root: &Path, repo_cwd: &Path, out: &mut Vec<DiscoveredSession>) {
    let mut files = Vec::new();
    let seen_ids: std::collections::HashSet<String> = out
        .iter()
        .filter(|s| s.harness == Harness::OpenCode)
        .map(|s| s.session_id.clone())
        .collect();
    walk_files(
        root,
        4,
        &|p| {
            if !p.extension().is_some_and(|e| e == "json") {
                return false;
            }
            let rel = p.strip_prefix(root).unwrap_or(p);
            !rel.components().any(|c| {
                matches!(
                    c.as_os_str().to_str(),
                    Some("part" | "message" | "jaunt-imports" | "relay-imports")
                )
            })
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
        if seen_ids.contains(id) {
            continue;
        }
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

fn is_safe_path_component(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.contains('/')
        && !s.contains('\\')
        && !s.contains('\0')
        && !Path::new(s).is_absolute()
}
