#![allow(dead_code)]

use jaunt::ir::Harness;
use serde_json::json;
use std::path::Path;

pub const GOAL_TEXT: &str = "Refactor the lock-free HTTP router in src/router.rs to eliminate Mutex contention and fix the E0382 lifetime compile error.";
pub const DECISION_1: &str =
    "Decision: use an ArcSwap immutable radix trie instead of RwLock on the hot request path.";
pub const DECISION_2: &str =
    "Never allocate String headers during route matching; always borrow &str slices.";
pub const TODO_OPEN_1: &str =
    "Add benchmark comparing radix lookup latency before and after ArcSwap";
pub const TODO_OPEN_2: &str = "Wire graceful drain timeout into src/server.rs shutdown path";
pub const TODO_DONE_1: &str = "Replace legacy regex path matcher with static segment scanner";
pub const FAIL_CMD: &str = "cargo test --workspace";
pub const FAIL_STDERR_MARKER: &str = "error[E0382]: borrow of moved value: `route_table`";
pub const FAIL_PANIC_MARKER: &str = "panicked at src/router.rs:148:9: route priority mismatch";

fn noisy_file_dump(file_label: &str, lines: usize) -> String {
    let mut s = String::with_capacity(lines * 72);
    for i in 1..=lines {
        s.push_str(&format!(
            "{:4}: pub fn helper_{}_{}(buf: &[u8], idx: usize) -> usize {{ buf.get(idx).copied().unwrap_or(0) as usize + {} }}\n",
            i, file_label, i, i
        ));
    }
    s
}

fn noisy_failing_cargo_output() -> String {
    let mut s = String::with_capacity(8192);
    for i in 1..=120 {
        s.push_str(&format!(
            "   Compiling dep_crate_{:03} v0.{}.0\n",
            i,
            i % 10
        ));
    }
    s.push_str("   Compiling hyper_router v0.4.0 (/workspace/demo-repo)\n");
    s.push_str(FAIL_STDERR_MARKER);
    s.push('\n');
    s.push_str("  --> src/router.rs:142:18\n");
    s.push_str("   |\n");
    s.push_str("139|     let table = route_table;\n");
    s.push_str("   |                 ----------- value moved here\n");
    s.push_str("142|     inspect(&route_table);\n");
    s.push_str("   |              ^^^^^^^^^^^^ value borrowed here after move\n");
    s.push_str("   |\n");
    s.push_str("help: consider cloning the Arc handle before moving into closure\n");
    s.push_str("thread 'router::tests::matches_wildcard' ");
    s.push_str(FAIL_PANIC_MARKER);
    s.push('\n');
    s.push_str("test result: FAILED. 41 passed; 1 failed; 0 ignored\n");
    s.push_str("Command exited with code 101\n");
    s
}

fn noisy_thinking(topic: &str) -> String {
    let mut s = format!("Let me think carefully about {}...\n", topic);
    for i in 0..45 {
        s.push_str(&format!(
            "Step {}: Checking alternative lock strategy #{}, verifying cache-line alignment and borrow lifetimes across async tasks.\n",
            i, i
        ));
    }
    s
}

/// Generate a rich, realistic, 100% synthetic session in the native on-disk format of any of the 5 harnesses.
pub fn generate_synthetic_session(harness: Harness, cwd: &Path) -> Vec<u8> {
    let cwd_str = cwd.to_string_lossy();
    let sys_prompt = noisy_file_dump("system_prompt_rules", 180);
    let read_router_1 = noisy_file_dump("router_part1", 220);
    let read_router_2 = noisy_file_dump("router_part2", 220);
    let read_cache = noisy_file_dump("cache_layer", 260);
    let passing_grep = noisy_file_dump("grep_matches", 160);
    let fail_output = noisy_failing_cargo_output();
    let think_1 = noisy_thinking("radix trie lock contention");
    let think_2 = noisy_thinking("E0382 borrow checker failure");

    let assistant_plan = format!(
        "I inspected the hot path and settled on the plan:\n\
         - {DECISION_1}\n\
         - {DECISION_2}\n\
         \n\
         Checklist:\n\
         - [x] {TODO_DONE_1}\n\
         - [ ] {TODO_OPEN_1}\n\
         - [ ] {TODO_OPEN_2}\n"
    );

    match harness {
        Harness::ClaudeCode => {
            let sid = "cc-synth-001";
            let lines = vec![
                json!({
                    "type": "system", "uuid": "u0", "parentUuid": null, "sessionId": sid,
                    "timestamp": "2026-12-08T01:00:00Z", "cwd": cwd_str, "gitBranch": "feat/lockfree-router",
                    "content": sys_prompt
                }),
                json!({
                    "type": "user", "uuid": "u1", "parentUuid": "u0", "sessionId": sid,
                    "timestamp": "2026-12-08T01:00:01Z", "cwd": cwd_str, "gitBranch": "feat/lockfree-router",
                    "message": { "role": "user", "content": GOAL_TEXT }
                }),
                json!({
                    "type": "assistant", "uuid": "u2", "parentUuid": "u1", "sessionId": sid,
                    "timestamp": "2026-12-08T01:00:05Z", "cwd": cwd_str,
                    "message": {
                        "role": "assistant", "model": "claude-opus-4-6",
                        "content": [
                            { "type": "thinking", "thinking": think_1 },
                            { "type": "text", "text": "Reading src/router.rs and src/cache.rs first." },
                            { "type": "tool_use", "id": "tc_r1", "name": "Read", "input": { "file_path": "src/router.rs", "offset": 1, "limit": 120 } },
                            { "type": "tool_use", "id": "tc_r2", "name": "Read", "input": { "file_path": "src/router.rs", "offset": 100, "limit": 140 } },
                            { "type": "tool_use", "id": "tc_r3", "name": "Read", "input": { "file_path": "src/cache.rs", "offset": 1, "limit": 200 } },
                            { "type": "tool_use", "id": "tc_g1", "name": "Grep", "input": { "pattern": "Mutex" } }
                        ]
                    }
                }),
                json!({
                    "type": "user", "uuid": "u3", "parentUuid": "u2", "sessionId": sid,
                    "timestamp": "2026-12-08T01:00:06Z", "cwd": cwd_str,
                    "message": {
                        "role": "user",
                        "content": [
                            { "type": "tool_result", "tool_use_id": "tc_r1", "content": read_router_1, "is_error": false },
                            { "type": "tool_result", "tool_use_id": "tc_r2", "content": read_router_2, "is_error": false },
                            { "type": "tool_result", "tool_use_id": "tc_r3", "content": read_cache, "is_error": false },
                            { "type": "tool_result", "tool_use_id": "tc_g1", "content": passing_grep, "is_error": false }
                        ]
                    }
                }),
                json!({
                    "type": "assistant", "uuid": "u4", "parentUuid": "u3", "sessionId": sid,
                    "timestamp": "2026-12-08T01:00:12Z", "cwd": cwd_str,
                    "message": {
                        "role": "assistant", "model": "claude-opus-4-6",
                        "content": [
                            { "type": "thinking", "thinking": think_2 },
                            { "type": "text", "text": assistant_plan },
                            { "type": "tool_use", "id": "tc_e1", "name": "Edit", "input": { "file_path": "src/router.rs", "old_string": "Mutex<Table>", "new_string": "ArcSwap<Table>" } },
                            { "type": "tool_use", "id": "tc_e2", "name": "Edit", "input": { "file_path": "src/server.rs", "old_string": "lock().unwrap()", "new_string": "load()" } },
                            { "type": "tool_use", "id": "tc_b1", "name": "Bash", "input": { "command": FAIL_CMD } }
                        ]
                    }
                }),
                json!({
                    "type": "user", "uuid": "u5", "parentUuid": "u4", "sessionId": sid,
                    "timestamp": "2026-12-08T01:00:20Z", "cwd": cwd_str,
                    "message": {
                        "role": "user",
                        "content": [
                            { "type": "tool_result", "tool_use_id": "tc_e1", "content": "Edited src/router.rs", "is_error": false },
                            { "type": "tool_result", "tool_use_id": "tc_e2", "content": "Edited src/server.rs", "is_error": false },
                            { "type": "tool_result", "tool_use_id": "tc_b1", "content": fail_output, "is_error": true }
                        ]
                    }
                }),
            ];
            lines
                .into_iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes()
        }

        Harness::Codex => {
            let sid = "codex-synth-001";
            let patch_str = "*** Begin Patch\n*** Update File: src/router.rs\n@@ -1 +1 @@\n-Mutex\n+ArcSwap\n*** Update File: src/server.rs\n@@ -1 +1 @@\n-lock\n+load\n*** End Patch";
            let lines = vec![
                json!({
                    "timestamp": "2026-12-08T01:00:00Z", "type": "session_meta",
                    "payload": { "id": sid, "cwd": cwd_str, "git": { "branch": "feat/lockfree-router" } }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:00Z", "type": "turn_context",
                    "payload": { "cwd": cwd_str, "model": "gpt-5-codex" }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:01Z", "type": "response_item",
                    "payload": { "type": "message", "role": "developer", "content": [{ "type": "input_text", "text": sys_prompt }] }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:02Z", "type": "response_item",
                    "payload": { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": GOAL_TEXT }] }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:03Z", "type": "response_item",
                    "payload": { "type": "reasoning", "summary": [{ "type": "summary_text", "text": think_1 }] }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:04Z", "type": "response_item",
                    "payload": { "type": "function_call", "name": "read_file", "call_id": "c_r1", "arguments": json!({"path": "src/router.rs", "start_line": 1, "end_line": 120}).to_string() }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:04Z", "type": "response_item",
                    "payload": { "type": "function_call_output", "call_id": "c_r1", "output": read_router_1 }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:05Z", "type": "response_item",
                    "payload": { "type": "function_call", "name": "read_file", "call_id": "c_r2", "arguments": json!({"path": "src/router.rs", "start_line": 100, "end_line": 240}).to_string() }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:05Z", "type": "response_item",
                    "payload": { "type": "function_call_output", "call_id": "c_r2", "output": read_router_2 }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:06Z", "type": "response_item",
                    "payload": { "type": "function_call", "name": "read_file", "call_id": "c_r3", "arguments": json!({"path": "src/cache.rs", "start_line": 1, "end_line": 200}).to_string() }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:06Z", "type": "response_item",
                    "payload": { "type": "function_call_output", "call_id": "c_r3", "output": read_cache }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:07Z", "type": "response_item",
                    "payload": { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": assistant_plan }] }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:08Z", "type": "response_item",
                    "payload": { "type": "custom_tool_call", "name": "apply_patch", "call_id": "c_p1", "input": patch_str }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:08Z", "type": "response_item",
                    "payload": { "type": "custom_tool_call_output", "call_id": "c_p1", "output": "Patch applied cleanly" }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:09Z", "type": "response_item",
                    "payload": { "type": "function_call", "name": "shell", "call_id": "c_sh1", "arguments": json!({"command": FAIL_CMD}).to_string() }
                }),
                json!({
                    "timestamp": "2026-12-08T01:00:10Z", "type": "response_item",
                    "payload": { "type": "function_call_output", "call_id": "c_sh1", "output": json!({"output": fail_output, "metadata": {"exit_code": 101}}).to_string() }
                }),
            ];
            lines
                .into_iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes()
        }

        Harness::Pi => {
            let sid = "pi-synth-001";
            let lines = vec![
                json!({ "type": "session", "version": 3, "id": sid, "timestamp": "2026-12-08T01:00:00Z", "cwd": cwd_str }),
                json!({ "type": "model_change", "id": "m0", "parentId": null, "timestamp": "2026-12-08T01:00:00Z", "provider": "anthropic", "modelId": "claude-opus-5-5" }),
                json!({ "type": "message", "id": "m1", "parentId": "m0", "timestamp": "2026-12-08T01:00:01Z", "message": { "role": "system", "content": sys_prompt, "timestamp": 1000 } }),
                json!({ "type": "message", "id": "m2", "parentId": "m1", "timestamp": "2026-12-08T01:00:02Z", "message": { "role": "user", "content": [{ "type": "text", "text": GOAL_TEXT }], "timestamp": 1001 } }),
                json!({
                    "type": "message", "id": "m3", "parentId": "m2", "timestamp": "2026-12-08T01:00:03Z",
                    "message": {
                        "role": "assistant", "model": "claude-opus-5-5", "timestamp": 1002,
                        "content": [
                            { "type": "thinking", "thinking": think_1 },
                            { "type": "toolCall", "id": "p_r1", "name": "read", "arguments": { "path": "src/router.rs", "offset": 1, "limit": 120 } },
                            { "type": "toolCall", "id": "p_r2", "name": "read", "arguments": { "path": "src/router.rs", "offset": 100, "limit": 140 } },
                            { "type": "toolCall", "id": "p_r3", "name": "read", "arguments": { "path": "src/cache.rs", "offset": 1, "limit": 200 } }
                        ]
                    }
                }),
                json!({ "type": "message", "id": "m4", "parentId": "m3", "timestamp": "2026-12-08T01:00:04Z", "message": { "role": "toolResult", "toolCallId": "p_r1", "toolName": "read", "content": [{ "type": "text", "text": read_router_1 }], "isError": false, "durationMs": 5, "timestamp": 1003 } }),
                json!({ "type": "message", "id": "m5", "parentId": "m4", "timestamp": "2026-12-08T01:00:04Z", "message": { "role": "toolResult", "toolCallId": "p_r2", "toolName": "read", "content": [{ "type": "text", "text": read_router_2 }], "isError": false, "durationMs": 6, "timestamp": 1004 } }),
                json!({ "type": "message", "id": "m6", "parentId": "m5", "timestamp": "2026-12-08T01:00:04Z", "message": { "role": "toolResult", "toolCallId": "p_r3", "toolName": "read", "content": [{ "type": "text", "text": read_cache }], "isError": false, "durationMs": 7, "timestamp": 1005 } }),
                json!({
                    "type": "message", "id": "m7", "parentId": "m6", "timestamp": "2026-12-08T01:00:08Z",
                    "message": {
                        "role": "assistant", "model": "claude-opus-5-5", "timestamp": 1006,
                        "content": [
                            { "type": "thinking", "thinking": think_2 },
                            { "type": "text", "text": assistant_plan },
                            { "type": "toolCall", "id": "p_e1", "name": "edit", "arguments": { "path": "src/router.rs" } },
                            { "type": "toolCall", "id": "p_e2", "name": "edit", "arguments": { "path": "src/server.rs" } },
                            { "type": "toolCall", "id": "p_b1", "name": "bash", "arguments": { "command": FAIL_CMD } }
                        ]
                    }
                }),
                json!({ "type": "message", "id": "m8", "parentId": "m7", "timestamp": "2026-12-08T01:00:12Z", "message": { "role": "toolResult", "toolCallId": "p_b1", "toolName": "bash", "content": [{ "type": "text", "text": fail_output }], "isError": true, "durationMs": 920, "timestamp": 1007 } }),
            ];
            lines
                .into_iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes()
        }

        Harness::OpenCode => {
            let doc = json!({
                "info": {
                    "id": "ses_synth001",
                    "projectID": "proj_demo",
                    "directory": cwd_str,
                    "gitBranch": "feat/lockfree-router",
                    "title": "Lock-free router refactor",
                    "time": { "created": 1765155600000i64, "updated": 1765155700000i64 }
                },
                "messages": [
                    {
                        "info": { "id": "msg_0", "sessionID": "ses_synth001", "role": "system", "time": { "created": 1765155600000i64 } },
                        "parts": [{ "id": "p0", "type": "text", "text": sys_prompt }]
                    },
                    {
                        "info": { "id": "msg_1", "sessionID": "ses_synth001", "role": "user", "time": { "created": 1765155601000i64 } },
                        "parts": [{ "id": "p1", "type": "text", "text": GOAL_TEXT }]
                    },
                    {
                        "info": { "id": "msg_2", "sessionID": "ses_synth001", "role": "assistant", "providerID": "anthropic", "modelID": "claude-sonnet-4-6", "time": { "created": 1765155605000i64 } },
                        "parts": [
                            { "id": "p2a", "type": "reasoning", "text": think_1 },
                            { "id": "p2b", "type": "tool", "callID": "oc_r1", "tool": "read", "state": { "status": "completed", "input": { "filePath": "src/router.rs", "offset": 1, "limit": 120 }, "output": read_router_1 } },
                            { "id": "p2c", "type": "tool", "callID": "oc_r2", "tool": "read", "state": { "status": "completed", "input": { "filePath": "src/router.rs", "offset": 100, "limit": 140 }, "output": read_router_2 } },
                            { "id": "p2d", "type": "tool", "callID": "oc_r3", "tool": "read", "state": { "status": "completed", "input": { "filePath": "src/cache.rs", "offset": 1, "limit": 200 }, "output": read_cache } }
                        ]
                    },
                    {
                        "info": { "id": "msg_3", "sessionID": "ses_synth001", "role": "assistant", "providerID": "anthropic", "modelID": "claude-sonnet-4-6", "time": { "created": 1765155615000i64 } },
                        "parts": [
                            { "id": "p3a", "type": "reasoning", "text": think_2 },
                            { "id": "p3b", "type": "text", "text": assistant_plan },
                            { "id": "p3c", "type": "tool", "callID": "oc_e1", "tool": "edit", "state": { "status": "completed", "input": { "filePath": "src/router.rs" }, "output": "ok" } },
                            { "id": "p3d", "type": "tool", "callID": "oc_e2", "tool": "edit", "state": { "status": "completed", "input": { "filePath": "src/server.rs" }, "output": "ok" } },
                            { "id": "p3e", "type": "tool", "callID": "oc_b1", "tool": "bash", "state": { "status": "error", "input": { "command": FAIL_CMD }, "output": fail_output, "error": fail_output, "metadata": { "exitCode": 101 } } }
                        ]
                    }
                ]
            });
            serde_json::to_vec(&doc).unwrap()
        }

        Harness::Antigravity => {
            let lines = vec![
                json!({ "step_index": 0, "source": "jaunt", "type": "JAUNT_META", "status": "DONE", "created_at": "2026-12-08T01:00:00Z", "conversation_id": "agy-synth-001", "cwd": cwd_str, "git_branch": "feat/lockfree-router", "model": "gemini-4-neon" }),
                json!({ "step_index": 1, "source": "system", "type": "SYSTEM_MESSAGE", "status": "DONE", "created_at": "2026-12-08T01:00:00Z", "content": sys_prompt }),
                json!({ "step_index": 2, "source": "user", "type": "USER_INPUT", "status": "DONE", "created_at": "2026-12-08T01:00:01Z", "content": GOAL_TEXT }),
                json!({
                    "step_index": 3, "source": "planner", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-12-08T01:00:03Z",
                    "model": "gemini-4-neon", "thinking": think_1,
                    "tool_calls": [
                        { "name": "read_file", "args": { "Path": "src/router.rs", "StartLine": 1, "EndLine": 120 } },
                        { "name": "read_file", "args": { "Path": "src/router.rs", "StartLine": 100, "EndLine": 240 } },
                        { "name": "read_file", "args": { "Path": "src/cache.rs", "StartLine": 1, "EndLine": 200 } }
                    ]
                }),
                json!({ "step_index": 4, "source": "tool", "type": "GENERIC", "status": "DONE", "created_at": "2026-12-08T01:00:04Z", "content": read_router_1 }),
                json!({ "step_index": 5, "source": "tool", "type": "GENERIC", "status": "DONE", "created_at": "2026-12-08T01:00:04Z", "content": read_router_2 }),
                json!({ "step_index": 6, "source": "tool", "type": "GENERIC", "status": "DONE", "created_at": "2026-12-08T01:00:04Z", "content": read_cache }),
                json!({
                    "step_index": 7, "source": "planner", "type": "PLANNER_RESPONSE", "status": "DONE", "created_at": "2026-12-08T01:00:08Z",
                    "model": "gemini-4-neon", "thinking": think_2, "content": assistant_plan,
                    "tool_calls": [
                        { "name": "edit_file", "args": { "Path": "src/router.rs" } },
                        { "name": "edit_file", "args": { "Path": "src/server.rs" } },
                        { "name": "run_command", "args": { "CommandLine": FAIL_CMD } }
                    ]
                }),
                json!({ "step_index": 8, "source": "tool", "type": "GENERIC", "status": "DONE", "created_at": "2026-12-08T01:00:09Z", "content": "Edited src/router.rs" }),
                json!({ "step_index": 9, "source": "tool", "type": "GENERIC", "status": "DONE", "created_at": "2026-12-08T01:00:09Z", "content": "Edited src/server.rs" }),
                json!({ "step_index": 10, "source": "tool", "type": "GENERIC", "status": "DONE", "created_at": "2026-12-08T01:00:12Z", "content": fail_output }),
            ];
            lines
                .into_iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join("\n")
                .into_bytes()
        }
    }
}

fn push_val(out: &mut Vec<u8>, v: serde_json::Value) {
    let s = v.to_string();
    out.extend_from_slice(s.as_bytes());
    out.push(b'\n');
}

/// Generate a large realistic multi-turn Claude Code JSONL transcript of approximately `target_bytes`.
pub fn generate_large_transcript(target_bytes: usize, cwd: &Path) -> Vec<u8> {
    let cwd_str = cwd.to_string_lossy();
    let sid = "cc-bench-large";
    let mut out = Vec::with_capacity(target_bytes + 65_536);

    let big_read = noisy_file_dump("module_body", 140);
    let big_grep = noisy_file_dump("search_hit", 90);
    let think_blob = noisy_thinking("cache invalidation invariants");

    push_val(
        &mut out,
        json!({
            "type": "user", "uuid": "u0", "parentUuid": null, "sessionId": sid,
            "timestamp": "2026-12-08T01:00:00Z", "cwd": cwd_str, "gitBranch": "perf/zero-copy",
            "message": { "role": "user", "content": GOAL_TEXT }
        }),
    );

    let mut turn_num = 1usize;
    while out.len() < target_bytes {
        let file_idx = turn_num % 12;
        let path = format!("src/mod_{:02}.rs", file_idx);
        let call_id = format!("tc_{}", turn_num);
        let offset = ((turn_num % 4) * 80) + 1;
        push_val(
            &mut out,
            json!({
                "type": "assistant", "uuid": format!("a{}", turn_num), "parentUuid": format!("u{}", turn_num - 1),
                "sessionId": sid, "timestamp": "2026-12-08T01:01:00Z", "cwd": cwd_str,
                "message": {
                    "role": "assistant", "model": "claude-opus-4-6",
                    "content": [
                        { "type": "thinking", "thinking": think_blob },
                        { "type": "text", "text": format!("Inspecting {} around line {} for lock contention.", path, offset) },
                        { "type": "tool_use", "id": call_id, "name": "Read", "input": { "file_path": path, "offset": offset, "limit": 120 } },
                        { "type": "tool_use", "id": format!("tg_{}", turn_num), "name": "Grep", "input": { "pattern": "RwLock" } }
                    ]
                }
            }),
        );
        push_val(
            &mut out,
            json!({
                "type": "user", "uuid": format!("u{}", turn_num), "parentUuid": format!("a{}", turn_num),
                "sessionId": sid, "timestamp": "2026-12-08T01:01:01Z", "cwd": cwd_str,
                "message": {
                    "role": "user",
                    "content": [
                        { "type": "tool_result", "tool_use_id": format!("tc_{}", turn_num), "content": big_read, "is_error": false },
                        { "type": "tool_result", "tool_use_id": format!("tg_{}", turn_num), "content": big_grep, "is_error": false }
                    ]
                }
            }),
        );
        turn_num += 1;
    }

    // Final critical turns: decisions, edits, TODOs, failing cargo test
    push_val(
        &mut out,
        json!({
            "type": "assistant", "uuid": "a_final", "parentUuid": format!("u{}", turn_num - 1),
            "sessionId": sid, "timestamp": "2026-12-08T01:15:00Z", "cwd": cwd_str,
            "message": {
                "role": "assistant", "model": "claude-opus-4-6",
                "content": [
                    { "type": "text", "text": format!("Plan:\n- {DECISION_1}\n- {DECISION_2}\n- [ ] {TODO_OPEN_1}\n- [ ] {TODO_OPEN_2}\n") },
                    { "type": "tool_use", "id": "tc_edit_1", "name": "Edit", "input": { "file_path": "src/router.rs" } },
                    { "type": "tool_use", "id": "tc_edit_2", "name": "Edit", "input": { "file_path": "src/server.rs" } },
                    { "type": "tool_use", "id": "tc_fail", "name": "Bash", "input": { "command": FAIL_CMD } }
                ]
            }
        }),
    );
    push_val(
        &mut out,
        json!({
            "type": "user", "uuid": "u_final", "parentUuid": "a_final",
            "sessionId": sid, "timestamp": "2026-12-08T01:15:05Z", "cwd": cwd_str,
            "message": {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "tc_edit_1", "content": "ok", "is_error": false },
                    { "type": "tool_result", "tool_use_id": "tc_edit_2", "content": "ok", "is_error": false },
                    { "type": "tool_result", "tool_use_id": "tc_fail", "content": noisy_failing_cargo_output(), "is_error": true }
                ]
            }
        }),
    );

    out
}
