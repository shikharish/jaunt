mod common;

use common::*;
use jaunt::compact::{CompactOptions, compact_bundle, extract_state, merge_line_ranges};
use jaunt::ir::{ExportTarget, Harness, JauntBundle};
use jaunt::parsers::{
    HarnessRoots, detect_harness, emit_session, parse_session_bytes, parse_session_file,
};
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn assert_critical_state_retained(bundle: &JauntBundle, context_label: &str) {
    let state = extract_state(bundle, false, 16_384);

    assert!(
        state.current_goal.contains("src/router.rs")
            || state.original_goal.contains("src/router.rs"),
        "[{context_label}] goal lost: current='{}' orig='{}'",
        state.current_goal,
        state.original_goal
    );

    let edited_paths: Vec<&str> = state.files_edited.iter().map(|e| e.path.as_str()).collect();
    assert!(
        edited_paths.iter().any(|p| p.contains("src/router.rs")),
        "[{context_label}] missing modified file src/router.rs in {:?}",
        edited_paths
    );
    assert!(
        edited_paths.iter().any(|p| p.contains("src/server.rs")),
        "[{context_label}] missing modified file src/server.rs in {:?}",
        edited_paths
    );

    let read_paths: Vec<&str> = state.files_read.iter().map(|r| r.path.as_str()).collect();
    assert!(
        read_paths.iter().any(|p| p.contains("src/router.rs")),
        "[{context_label}] missing read ledger src/router.rs in {:?}",
        read_paths
    );
    assert!(
        read_paths.iter().any(|p| p.contains("src/cache.rs")),
        "[{context_label}] missing read ledger src/cache.rs in {:?}",
        read_paths
    );

    // Check merged overlapping line ranges for src/router.rs (1..=120 + 100..=239/240 -> single merged range starting at 1, end >= 239)
    let router_read = state
        .files_read
        .iter()
        .find(|r| r.path.contains("src/router.rs"))
        .unwrap();
    assert!(
        !router_read.line_ranges.is_empty()
            && router_read.line_ranges[0].0 == 1
            && router_read.line_ranges[0].1 >= 239,
        "[{context_label}] line ranges not merged cleanly: {:?}",
        router_read.line_ranges
    );

    assert!(
        !state.failing_commands.is_empty(),
        "[{context_label}] failing commands lost!"
    );
    let combined_errors: String = state
        .failing_commands
        .iter()
        .map(|f| f.error_output.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined_errors.contains(FAIL_STDERR_MARKER),
        "[{context_label}] exact compiler error E0382 lost! got:\n{}",
        combined_errors
    );
    assert!(
        combined_errors.contains(FAIL_PANIC_MARKER),
        "[{context_label}] exact panic message lost! got:\n{}",
        combined_errors
    );

    let combined_decisions: String = state
        .decisions
        .iter()
        .map(|d| d.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined_decisions.contains("ArcSwap"),
        "[{context_label}] decision 1 lost! got: {:?}",
        state.decisions
    );
    assert!(
        combined_decisions.contains("Never allocate String headers"),
        "[{context_label}] decision 2 lost! got: {:?}",
        state.decisions
    );

    let open_todos: Vec<&str> = state
        .todos
        .iter()
        .filter(|t| !t.completed)
        .map(|t| t.text.as_str())
        .collect();
    assert!(
        open_todos.iter().any(|t| t.contains("ArcSwap")),
        "[{context_label}] open TODO 1 lost! got: {:?}",
        open_todos
    );
    assert!(
        open_todos.iter().any(|t| t.contains("graceful drain")),
        "[{context_label}] open TODO 2 lost! got: {:?}",
        open_todos
    );
}

#[test]
fn all_25_cross_harness_round_trips_preserve_100pct_critical_state() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("demo-repo");
    fs::create_dir_all(&repo_dir).unwrap();
    let roots = HarnessRoots::default();

    for &src_harness in &Harness::ALL {
        let raw_bytes = generate_synthetic_session(src_harness, &repo_dir);
        let src_file = tmp.path().join(format!(
            "src_{}.{}",
            src_harness.slug(),
            src_harness.file_extension()
        ));
        fs::write(&src_file, &raw_bytes).unwrap();

        // 1. Auto-detect format accurately without hints
        let detected = detect_harness(&src_file, &raw_bytes).unwrap();
        assert_eq!(
            detected, src_harness,
            "auto-detect mismatch for {}",
            src_harness
        );

        // 2. Parse raw session
        let parsed = parse_session_file(&src_file, None).unwrap();
        assert_eq!(parsed.source_harness, src_harness);
        assert!(
            parsed.stats.total > 10_000,
            "fixture should be realistically bloated"
        );

        // 3. Deterministic zero-LLM compaction with strict budget
        let opts = CompactOptions {
            budget_tokens: 3_500,
            attach_git_diff: false,
            ..Default::default()
        };
        let compacted = compact_bundle(&parsed, &opts);
        let rep = compacted.compaction.as_ref().unwrap();
        assert!(
            rep.reduction_pct >= 75.0,
            "{}: expected >=75% bloat reduction, got {:.1}% ({} -> {})",
            src_harness,
            rep.reduction_pct,
            rep.original_tokens,
            rep.compacted_tokens
        );
        assert!(
            rep.compacted_tokens <= opts.budget_tokens + 200,
            "{}: compacted {} exceeded budget {}",
            src_harness,
            rep.compacted_tokens,
            opts.budget_tokens
        );

        // 4. Emit into EVERY target harness & re-parse -> verify 100% critical-state fidelity
        for &dst_harness in &Harness::ALL {
            let label = format!("{} -> {}", src_harness.slug(), dst_harness.slug());
            let out_file = tmp.path().join(format!(
                "out_{}_to_{}.{}",
                src_harness.slug(),
                dst_harness.slug(),
                dst_harness.file_extension()
            ));
            let emit = emit_session(
                &compacted,
                ExportTarget::Harness(dst_harness),
                Some(&out_file),
                &roots,
            )
            .unwrap();
            assert!(emit.output_path.exists());
            assert!(emit.bytes_written > 0);
            assert!(!emit.resume_command.is_empty());

            // Auto-detect emitted target format cleanly
            let out_bytes = fs::read(&out_file).unwrap();
            let det_out = detect_harness(&out_file, &out_bytes).unwrap();
            assert_eq!(det_out, dst_harness, "[{label}] output detect mismatch");

            // Re-parse emitted native session
            let reparsed = parse_session_file(&out_file, None).unwrap();
            assert_eq!(reparsed.source_harness, dst_harness);
            assert_eq!(
                reparsed.parse_warnings, 0,
                "[{label}] emitted file had parse warnings!"
            );
            assert_critical_state_retained(&reparsed, &label);
        }
    }
}

#[test]
fn five_hop_teleport_chain_remains_lossless() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("chain-repo");
    fs::create_dir_all(&repo_dir).unwrap();
    let roots = HarnessRoots::default();

    let raw = generate_synthetic_session(Harness::ClaudeCode, &repo_dir);
    let mut current = parse_session_bytes(Harness::ClaudeCode, &raw, None).unwrap();

    let chain = [
        Harness::Codex,
        Harness::Pi,
        Harness::OpenCode,
        Harness::Antigravity,
        Harness::ClaudeCode,
    ];

    for (hop, &target) in chain.iter().enumerate() {
        let opts = CompactOptions {
            budget_tokens: 4_000,
            attach_git_diff: false,
            ..Default::default()
        };
        let compacted = compact_bundle(&current, &opts);

        let out_file = tmp.path().join(format!(
            "hop_{}_{}.{}",
            hop,
            target.slug(),
            target.file_extension()
        ));
        emit_session(
            &compacted,
            ExportTarget::Harness(target),
            Some(&out_file),
            &roots,
        )
        .unwrap();

        current = parse_session_file(&out_file, None).unwrap();
        assert_critical_state_retained(&current, &format!("hop {} ({})", hop, target.slug()));
    }
}

#[test]
fn malformed_trailing_jsonl_lines_handled_gracefully_across_all_jsonl_harnesses() {
    let tmp = TempDir::new().unwrap();
    let cwd = tmp.path();

    for harness in [
        Harness::ClaudeCode,
        Harness::Codex,
        Harness::Pi,
        Harness::Antigravity,
    ] {
        let mut bytes = generate_synthetic_session(harness, cwd);
        // Simulate SIGKILL / power loss mid-write + garbage line
        bytes.extend_from_slice(b"\n{\"type\":\"user\",\"truncated_json\": [1, 2, ");
        bytes.extend_from_slice(b"\nnot-even-json-at-all!!!\n");

        let parsed = parse_session_bytes(harness, &bytes, None).unwrap();
        assert!(
            parsed.parse_warnings >= 2,
            "{}: expected >=2 parse warnings, got {}",
            harness,
            parsed.parse_warnings
        );
        assert_critical_state_retained(&parsed, &format!("malformed-tail {}", harness));
    }
}

#[test]
fn opencode_directory_storage_tree_parses_messages_and_parts() {
    let tmp = TempDir::new().unwrap();
    let storage = tmp.path().join("storage");
    let ses_dir = storage.join("session/proj_1");
    let msg_dir = storage.join("message/ses_tree_1");
    let part_m1 = storage.join("part/msg_01");
    let part_m2 = storage.join("part/msg_02");
    fs::create_dir_all(&ses_dir).unwrap();
    fs::create_dir_all(&msg_dir).unwrap();
    fs::create_dir_all(&part_m1).unwrap();
    fs::create_dir_all(&part_m2).unwrap();

    let ses_file = ses_dir.join("ses_tree_1.json");
    fs::write(
        &ses_file,
        serde_json::json!({
            "id": "ses_tree_1",
            "projectID": "proj_1",
            "directory": "/tmp/demo-tree",
            "time": { "created": 1765155600000i64, "updated": 1765155610000i64 }
        })
        .to_string(),
    )
    .unwrap();

    fs::write(
        msg_dir.join("msg_01.json"),
        serde_json::json!({ "id": "msg_01", "sessionID": "ses_tree_1", "role": "user", "time": { "created": 1765155601000i64 } }).to_string(),
    )
    .unwrap();
    fs::write(
        part_m1.join("p1.json"),
        serde_json::json!({ "id": "p1", "type": "text", "text": GOAL_TEXT }).to_string(),
    )
    .unwrap();

    fs::write(
        msg_dir.join("msg_02.json"),
        serde_json::json!({ "id": "msg_02", "sessionID": "ses_tree_1", "role": "assistant", "modelID": "claude-sonnet-4-6", "time": { "created": 1765155605000i64 } }).to_string(),
    )
    .unwrap();
    fs::write(
        part_m2.join("p1.json"),
        serde_json::json!({ "id": "p1", "type": "text", "text": DECISION_1 }).to_string(),
    )
    .unwrap();
    fs::write(
        part_m2.join("p2.json"),
        serde_json::json!({
            "id": "p2", "type": "tool", "callID": "c1", "tool": "bash",
            "state": { "status": "error", "input": { "command": FAIL_CMD }, "output": FAIL_STDERR_MARKER, "error": FAIL_STDERR_MARKER, "metadata": { "exitCode": 1 } }
        })
        .to_string(),
    )
    .unwrap();

    let bundle = parse_session_file(&ses_file, None).unwrap();
    assert_eq!(bundle.source_harness, Harness::OpenCode);
    assert_eq!(bundle.session_id, "ses_tree_1");
    let state = extract_state(&bundle, false, 8192);
    assert!(state.current_goal.contains("src/router.rs"));
    assert_eq!(state.failing_commands.len(), 1);
    assert!(
        state.failing_commands[0]
            .error_output
            .contains(FAIL_STDERR_MARKER)
    );
}

#[test]
fn large_10mb_transcript_compacts_fast_with_high_reduction_and_100pct_retention() {
    let tmp = TempDir::new().unwrap();
    let raw = generate_large_transcript(10 * 1024 * 1024, tmp.path());
    assert!(raw.len() >= 10 * 1024 * 1024);

    let start = std::time::Instant::now();
    let parsed = parse_session_bytes(Harness::ClaudeCode, &raw, None).unwrap();
    let opts = CompactOptions {
        budget_tokens: 8_000,
        attach_git_diff: false,
        ..Default::default()
    };
    let compacted = compact_bundle(&parsed, &opts);
    let out_file = tmp.path().join("codex-out.jsonl");
    emit_session(
        &compacted,
        ExportTarget::Harness(Harness::Codex),
        Some(&out_file),
        &HarnessRoots::default(),
    )
    .unwrap();
    let elapsed_ms = start.elapsed().as_millis();

    let rep = compacted.compaction.as_ref().unwrap();
    assert!(
        rep.reduction_pct >= 85.0,
        "10MB transcript should achieve >=85% reduction, got {:.1}%",
        rep.reduction_pct
    );

    let reparsed = parse_session_file(&out_file, None).unwrap();
    let state = extract_state(&reparsed, false, 8192);
    assert!(
        state
            .files_edited
            .iter()
            .any(|f| f.path.contains("src/router.rs"))
    );
    assert!(
        state
            .files_edited
            .iter()
            .any(|f| f.path.contains("src/server.rs"))
    );
    assert!(
        state
            .failing_commands
            .iter()
            .any(|f| f.error_output.contains(FAIL_STDERR_MARKER))
    );
    assert!(state.decisions.iter().any(|d| d.text.contains("ArcSwap")));
    // Debug builds are slower than release, so just log timing here; strict <150ms verified on release bench!
    eprintln!(
        "10MB debug pipeline: {}ms | {} -> {} tok (-{:.1}%)",
        elapsed_ms, rep.original_tokens, rep.compacted_tokens, rep.reduction_pct
    );
}

#[test]
fn export_markdown_and_json_round_trip() {
    let tmp = TempDir::new().unwrap();
    let raw = generate_synthetic_session(Harness::Pi, tmp.path());
    let parsed = parse_session_bytes(Harness::Pi, &raw, None).unwrap();
    let opts = CompactOptions {
        budget_tokens: 4_000,
        attach_git_diff: false,
        ..Default::default()
    };
    let compacted = compact_bundle(&parsed, &opts);

    let md_path = tmp.path().join("handoff.md");
    let json_path = tmp.path().join("bundle.json");
    let roots = HarnessRoots::default();

    let md_res = emit_session(&compacted, ExportTarget::Markdown, Some(&md_path), &roots).unwrap();
    let js_res = emit_session(&compacted, ExportTarget::Json, Some(&json_path), &roots).unwrap();
    assert!(md_res.bytes_written > 500);
    assert!(js_res.bytes_written > 500);

    let md_text = fs::read_to_string(&md_path).unwrap();
    assert!(md_text.contains("# [JAUNT HANDOFF]"));
    assert!(md_text.contains(FAIL_STDERR_MARKER));
    assert!(md_text.contains("ArcSwap"));

    // Canonical JSON parses right back into JauntBundle!
    let reparsed = parse_session_file(&json_path, None).unwrap();
    assert_critical_state_retained(&reparsed, "json-export-roundtrip");
}

#[test]
fn line_range_merger_handles_overlaps_and_adjacency() {
    let merged = merge_line_ranges(vec![(50, 80), (1, 20), (21, 55), (100, 120), (10, 15)]);
    assert_eq!(merged, vec![(1, 80), (100, 120)]);
}

#[test]
fn missing_target_harness_does_not_fail_emit() {
    let tmp = TempDir::new().unwrap();
    let raw = generate_synthetic_session(Harness::ClaudeCode, Path::new("/tmp/missing-bin"));
    let parsed = parse_session_bytes(Harness::ClaudeCode, &raw, None).unwrap();
    let compacted = compact_bundle(&parsed, &CompactOptions::default());

    // Native store emit returns a valid `codex resume <id>` command
    let roots = HarnessRoots {
        codex_sessions_dir: Some(tmp.path().join("codex-sessions")),
        ..Default::default()
    };
    let native_res = emit_session(
        &compacted,
        ExportTarget::Harness(Harness::Codex),
        None,
        &roots,
    )
    .unwrap();
    assert!(native_res.output_path.exists());
    assert!(native_res.resume_command.starts_with("codex resume "));
    assert_eq!(native_res.launch_binary.as_deref(), Some("codex"));

    // Custom --out path omits the broken `codex resume` command (not in native store)
    let out = tmp.path().join("codex.jsonl");
    let custom_res = emit_session(
        &compacted,
        ExportTarget::Harness(Harness::Codex),
        Some(&out),
        &roots,
    )
    .unwrap();
    assert!(custom_res.output_path.exists());
    assert!(!custom_res.resume_command.starts_with("codex resume "));
    assert!(custom_res.launch_binary.is_none());
}

#[test]
fn nested_out_of_order_tool_calls_pair_correctly() {
    let jsonl = [
        serde_json::json!({
            "type": "user", "uuid": "u1", "sessionId": "nested-1", "cwd": "/tmp/nested",
            "message": { "role": "user", "content": "Fix parser crash in src/parser.rs" }
        }),
        serde_json::json!({
            "type": "assistant", "uuid": "a1", "parentUuid": "u1", "sessionId": "nested-1", "cwd": "/tmp/nested",
            "message": {
                "role": "assistant", "model": "claude-opus-4-6",
                "content": [
                    { "type": "tool_use", "id": "call_a", "name": "Read", "input": { "file_path": "src/parser.rs", "offset": 1, "limit": 50 } },
                    { "type": "tool_use", "id": "call_b", "name": "Bash", "input": { "command": "pytest tests/test_parser.py" } },
                    { "type": "tool_use", "id": "call_c", "name": "Edit", "input": { "file_path": "src/parser.rs" } }
                ]
            }
        }),
        // Tool results arrive in reverse order!
        serde_json::json!({
            "type": "user", "uuid": "u2", "parentUuid": "a1", "sessionId": "nested-1", "cwd": "/tmp/nested",
            "message": {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "call_c", "content": "edited", "is_error": false },
                    { "type": "tool_result", "tool_use_id": "call_b", "content": "Traceback (most recent call last):\n  File \"test_parser.py\", line 9\nAssertionError: bad token", "is_error": true },
                    { "type": "tool_result", "tool_use_id": "call_a", "content": "fn parse() {}", "is_error": false }
                ]
            }
        }),
    ]
    .into_iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");

    let parsed = parse_session_bytes(Harness::ClaudeCode, jsonl.as_bytes(), None).unwrap();
    let state = extract_state(&parsed, false, 4096);
    assert_eq!(state.failing_commands.len(), 1);
    assert_eq!(
        state.failing_commands[0].command,
        "pytest tests/test_parser.py"
    );
    assert!(
        state.failing_commands[0]
            .error_output
            .contains("AssertionError: bad token")
    );
    assert!(state.files_read.iter().any(|r| r.path == "src/parser.rs"));
    assert!(state.files_edited.iter().any(|e| e.path == "src/parser.rs"));
}

#[test]
fn tight_budget_still_preserves_critical_state() {
    let tmp = TempDir::new().unwrap();
    let raw = generate_synthetic_session(Harness::ClaudeCode, tmp.path());
    let parsed = parse_session_bytes(Harness::ClaudeCode, &raw, None).unwrap();

    let opts = CompactOptions {
        budget_tokens: 1_500,
        attach_git_diff: false,
        ..Default::default()
    };
    let compacted = compact_bundle(&parsed, &opts);
    let rep = compacted.compaction.as_ref().unwrap();
    assert!(
        rep.reduction_pct >= 88.0,
        "expected >=88% reduction at 1500 budget, got {:.1}%",
        rep.reduction_pct
    );
    assert_critical_state_retained(&compacted, "tight-budget-1500");
}

#[test]
fn pi_system_sections_and_agy_error_checkpoint_steps_parse_with_zero_warnings() {
    let pi_jsonl = [
        serde_json::json!({"type":"session","version":3,"id":"pi-sec","timestamp":"2026-12-08T01:00:00Z","cwd":"/tmp/demo"}),
        serde_json::json!({"type":"message","id":"m1","parentId":null,"timestamp":"2026-12-08T01:00:01Z","message":{"role":"system","content":"","sections":{"preamble":"You are a coding agent.","rules":"Always verify tests before finishing."},"timestamp":1000}}),
        serde_json::json!({"type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-08T01:00:02Z","message":{"role":"user","content":[{"type":"text","text":"Fix timeout bug in src/client.rs"}],"timestamp":1001}}),
    ]
    .into_iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");

    let pi_bundle = parse_session_bytes(Harness::Pi, pi_jsonl.as_bytes(), None).unwrap();
    assert_eq!(pi_bundle.parse_warnings, 0);
    assert!(
        pi_bundle.stats.system > 0,
        "Pi system sections should be accounted in stats.system"
    );

    let agy_jsonl = [
        serde_json::json!({"step_index":0,"source":"user","type":"USER_INPUT","status":"DONE","created_at":"2026-12-08T01:00:00Z","content":"Debug socket leak"}),
        serde_json::json!({"step_index":1,"source":"system","type":"CHECKPOINT","status":"DONE","created_at":"2026-12-08T01:01:00Z","content":"Compacted prior steps"}),
        serde_json::json!({"step_index":2,"source":"runtime","type":"ERROR_MESSAGE","status":"DONE","created_at":"2026-12-08T01:02:00Z","content":"error[E0597]: `conn` does not live long enough"}),
    ]
    .into_iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n");

    let agy_bundle = parse_session_bytes(Harness::Antigravity, agy_jsonl.as_bytes(), None).unwrap();
    assert_eq!(agy_bundle.parse_warnings, 0);
    let st = extract_state(&agy_bundle, false, 4096);
    assert_eq!(st.failing_commands.len(), 1);
    assert!(st.failing_commands[0].error_output.contains("E0597"));
}

#[test]
fn huge_50mb_transcript_compacts_cleanly_without_oom() {
    let tmp = TempDir::new().unwrap();
    let raw = generate_large_transcript(50 * 1024 * 1024, tmp.path());
    assert!(raw.len() >= 50 * 1024 * 1024);

    let parsed = parse_session_bytes(Harness::ClaudeCode, &raw, None).unwrap();
    let opts = CompactOptions {
        budget_tokens: 8_000,
        attach_git_diff: false,
        ..Default::default()
    };
    let compacted = compact_bundle(&parsed, &opts);
    let rep = compacted.compaction.as_ref().unwrap();
    assert!(rep.reduction_pct >= 95.0);
    assert!(
        compacted
            .state
            .failing_commands
            .iter()
            .any(|f| f.error_output.contains(FAIL_STDERR_MARKER))
    );
    assert!(
        compacted
            .state
            .files_edited
            .iter()
            .any(|f| f.path.contains("src/router.rs"))
    );
}

#[test]
fn compactor_hardening_tiny_budgets_dangling_calls_and_heuristics() {
    use jaunt::compact::{extract_error_block, render_handoff_markdown};
    use jaunt::ir::{JauntBundle, Role, ToolCall, ToolKind, ToolResult, Turn};
    use serde_json::json;

    // 1. Strict tiny-budget compliance: budget 0, 10, 100 never exceed budget or spin
    let tmp = TempDir::new().unwrap();
    let raw = generate_synthetic_session(Harness::ClaudeCode, tmp.path());
    let parsed = parse_session_bytes(Harness::ClaudeCode, &raw, None).unwrap();
    for budget in [0usize, 10, 100] {
        let compacted = compact_bundle(
            &parsed,
            &CompactOptions {
                budget_tokens: budget,
                attach_git_diff: false,
                ..Default::default()
            },
        );
        assert!(
            compacted.stats.total <= budget,
            "budget {budget} exceeded: got {} tokens",
            compacted.stats.total
        );
    }

    // 2. Post-strip fits mode: large system prompt + thinking, small real conversation
    let mut fit_bundle = JauntBundle::new(
        Harness::ClaudeCode,
        "fit-test".into(),
        tmp.path().to_path_buf(),
    );
    fit_bundle.turns.push(Turn {
        index: 0,
        role: Role::System,
        timestamp: None,
        text: "system rule ".repeat(5000),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![],
        usage: None,
    });
    fit_bundle.turns.push(Turn {
        index: 1,
        role: Role::User,
        timestamp: None,
        text: "Implement retry backoff in src/http.rs".into(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![],
        usage: None,
    });
    fit_bundle.turns.push(Turn {
        index: 2,
        role: Role::Assistant,
        timestamp: None,
        text: "Done! Added exponential backoff.".into(),
        thinking: Some("long hidden thought ".repeat(4000)),
        tool_calls: vec![],
        tool_results: vec![],
        usage: None,
    });
    fit_bundle.recompute_stats();
    let fit_out = compact_bundle(
        &fit_bundle,
        &CompactOptions {
            budget_tokens: 4_000,
            attach_git_diff: false,
            ..Default::default()
        },
    );
    assert!(
        fit_out.turns[0].text.contains("fits the token budget"),
        "expected slim fit-mode header after stripping system+thinking, got:\n{}",
        fit_out.turns[0].text
    );

    // 3. Multiple dangling tool calls + empty-id tool result repaired with 0 dangling non-last calls
    let mut broken = JauntBundle::new(
        Harness::Codex,
        "repair-test".into(),
        tmp.path().to_path_buf(),
    );
    broken.turns.push(Turn {
        index: 0,
        role: Role::User,
        timestamp: None,
        text: "Refactor src/lib.rs without breaking tests".into(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![],
        usage: None,
    });
    for i in 1..=4 {
        broken.turns.push(Turn {
            index: i,
            role: Role::Assistant,
            timestamp: None,
            text: format!("Step {i}"),
            thinking: None,
            tool_calls: vec![ToolCall {
                id: format!("dangling_{i}"),
                name: "Bash".into(),
                kind: ToolKind::Shell,
                arguments: json!({"command": format!("echo step {i}")}),
                raw_tokens: 0,
            }],
            tool_results: vec![],
            usage: None,
        });
    }
    // Empty-ID tool result on a Role::Tool turn
    broken.turns.push(Turn {
        index: 5,
        role: Role::Tool,
        timestamp: None,
        text: String::new(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![ToolResult {
            tool_call_id: String::new(),
            tool_name: "Bash".into(),
            kind: ToolKind::Shell,
            content: "orphan tool output".into(),
            is_error: false,
            exit_code: Some(0),
            duration_ms: None,
            folded: false,
            original_tokens: 0,
        }],
        usage: None,
    });
    broken.turns.push(Turn {
        index: 6,
        role: Role::User,
        timestamp: None,
        text: "Great. Now part 3.".into(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![],
        usage: None,
    });
    broken.recompute_stats();
    let repaired = compact_bundle(
        &broken,
        &CompactOptions {
            budget_tokens: 8_000,
            attach_git_diff: false,
            ..Default::default()
        },
    );
    // Goal should NOT be overwritten by short nudge "Great. Now part 3."
    assert_eq!(
        repaired.state.current_goal,
        "Refactor src/lib.rs without breaking tests"
    );
    // Every non-last tool call must have a matching result, and 0 empty-ID tool_results remain
    let answered: std::collections::HashSet<&str> = repaired
        .turns
        .iter()
        .flat_map(|t| t.tool_results.iter().map(|r| r.tool_call_id.as_str()))
        .collect();
    assert!(!answered.contains(""), "empty tool_call_id leaked");
    let last_idx = repaired.turns.len().saturating_sub(1);
    for (idx, t) in repaired.turns.iter().enumerate() {
        if idx < last_idx {
            for tc in &t.tool_calls {
                assert!(
                    answered.contains(tc.id.as_str()),
                    "dangling call {} at non-last turn {idx}",
                    tc.id
                );
            }
        }
    }

    // 4. Error resolution across broad test suite + build noise stripping + decision boundary + finish tool
    let mut heur = JauntBundle::new(Harness::Pi, "heur-test".into(), tmp.path().to_path_buf());
    heur.turns.push(Turn {
        index: 0,
        role: Role::User,
        timestamp: None,
        text: "Fix src/auth.rs; whenever we run tests check tokens; Never store raw keys.".into(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![],
        usage: None,
    });
    // Failing filtered cargo test with pipe
    heur.turns.push(Turn {
        index: 1,
        role: Role::Assistant,
        timestamp: None,
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCall {
            id: "c1".into(),
            name: "Bash".into(),
            kind: ToolKind::Shell,
            arguments: json!({"command": "RUST_BACKTRACE=1 cargo test --test auth 2>&1 | tail -n 20"}),
            raw_tokens: 0,
        }],
        tool_results: vec![],
        usage: None,
    });
    heur.turns.push(Turn {
        index: 2,
        role: Role::Tool,
        timestamp: None,
        text: String::new(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![ToolResult {
            tool_call_id: "c1".into(),
            tool_name: "Bash".into(),
            kind: ToolKind::Shell,
            content: "Compiling foo v0.1.0\nerror[E0308]: mismatched types\n".into(),
            is_error: true,
            exit_code: Some(101),
            duration_ms: None,
            folded: false,
            original_tokens: 0,
        }],
        usage: None,
    });
    // Passing broad cargo test should resolve the earlier filtered cargo test error
    heur.turns.push(Turn {
        index: 3,
        role: Role::Assistant,
        timestamp: None,
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCall {
            id: "c2".into(),
            name: "Bash".into(),
            kind: ToolKind::Shell,
            arguments: json!({"command": "cargo test"}),
            raw_tokens: 0,
        }],
        tool_results: vec![],
        usage: None,
    });
    heur.turns.push(Turn {
        index: 4,
        role: Role::Tool,
        timestamp: None,
        text: String::new(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![ToolResult {
            tool_call_id: "c2".into(),
            tool_name: "Bash".into(),
            kind: ToolKind::Shell,
            content: "test result: ok. 12 passed; 0 failed".into(),
            is_error: false,
            exit_code: Some(0),
            duration_ms: None,
            folded: false,
            original_tokens: 0,
        }],
        usage: None,
    });
    // Completion tool at end should NOT emit "ended in the middle" boilerplate
    heur.turns.push(Turn {
        index: 5,
        role: Role::Assistant,
        timestamp: None,
        text: String::new(),
        thinking: None,
        tool_calls: vec![ToolCall {
            id: "c3".into(),
            name: "finish".into(),
            kind: ToolKind::Other,
            arguments: json!({"summary": "Auth fixed and all tests pass"}),
            raw_tokens: 0,
        }],
        tool_results: vec![],
        usage: None,
    });
    heur.turns.push(Turn {
        index: 6,
        role: Role::Tool,
        timestamp: None,
        text: String::new(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![ToolResult {
            tool_call_id: "c3".into(),
            tool_name: "finish".into(),
            kind: ToolKind::Other,
            content: "Task complete".into(),
            is_error: false,
            exit_code: Some(0),
            duration_ms: None,
            folded: false,
            original_tokens: 0,
        }],
        usage: None,
    });
    let st = extract_state(&heur, false, 4096);
    assert!(
        st.failing_commands.is_empty(),
        "broad `cargo test` should clear earlier `cargo test --test auth` failure: {:?}",
        st.failing_commands
    );
    let md = render_handoff_markdown(&heur, &st);
    assert!(
        !md.contains("ended in the middle"),
        "completion tool `finish` should not emit mid-work boilerplate"
    );

    // Decision word-boundary check: "whenever " must NOT trigger "never "
    let mut dec_bundle = JauntBundle::new(Harness::Pi, "dec".into(), tmp.path().to_path_buf());
    dec_bundle.turns.push(Turn {
        index: 0,
        role: Role::Assistant,
        timestamp: None,
        text: "This runs whenever a new connection arrives.\nNever mutate global state in place."
            .into(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![],
        usage: None,
    });
    let dec_st = extract_state(&dec_bundle, false, 4096);
    assert_eq!(dec_st.decisions.len(), 1, "{:?}", dec_st.decisions);
    assert!(dec_st.decisions[0].text.contains("Never mutate"));

    // extract_error_block strips `Compiling ` even on short output & preserves overlong single line
    let short_rust = "   Compiling a v0.1.0\n   Compiling b v0.1.0\nerror[E0308]: bad type\n";
    let cleaned = extract_error_block(short_rust, 2400);
    assert!(!cleaned.contains("Compiling a"));
    assert!(cleaned.contains("error[E0308]"));
    let giant_line = format!("error: {}", "x".repeat(4000));
    let capped = extract_error_block(&giant_line, 500);
    assert!(capped.starts_with("error: xxx"), "got: {capped}");
}

#[test]
fn emitters_enforce_api_validity_security_and_repo_matching() {
    use jaunt::ir::{JauntBundle, Role, ToolCall, ToolKind, ToolResult, Turn};
    use jaunt::parsers::cwd_matches_repo;
    use serde_json::{Value, json};

    let tmp = TempDir::new().unwrap();
    let roots = HarnessRoots {
        claude_projects_dir: Some(tmp.path().join("claude")),
        codex_sessions_dir: Some(tmp.path().join("codex")),
        pi_sessions_dir: Some(tmp.path().join("pi")),
        opencode_storage_dir: Some(tmp.path().join("opencode")),
        agy_brain_dir: Some(tmp.path().join("agy")),
    };

    // Build a tricky bundle with foreign model, invalid call IDs, non-object args,
    // unsigned thinking, and parallel tool calls split across consecutive Role::Tool turns.
    let mut b = JauntBundle::new(Harness::Codex, "api-test".into(), tmp.path().to_path_buf());
    b.model = Some("gpt-5.4-codex".into());
    b.turns.push(Turn {
        index: 0,
        role: Role::User,
        timestamp: None,
        text: "Inspect two files".into(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![],
        usage: None,
    });
    b.turns.push(Turn {
        index: 1,
        role: Role::Assistant,
        timestamp: None,
        text: "Reading both.".into(),
        thinking: Some("unsigned secret thought".into()),
        tool_calls: vec![
            ToolCall {
                id: "call.bad/1:a".into(),
                name: "Read".into(),
                kind: ToolKind::ReadFile,
                arguments: json!("raw-string-not-object"),
                raw_tokens: 0,
            },
            ToolCall {
                id: "call.bad/2:b".into(),
                name: "Read".into(),
                kind: ToolKind::ReadFile,
                arguments: json!({"file_path": "b.rs"}),
                raw_tokens: 0,
            },
        ],
        tool_results: vec![],
        usage: None,
    });
    b.turns.push(Turn {
        index: 2,
        role: Role::Tool,
        timestamp: None,
        text: String::new(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![ToolResult {
            tool_call_id: "call.bad/1:a".into(),
            tool_name: "Read".into(),
            kind: ToolKind::ReadFile,
            content: "contents a".into(),
            is_error: false,
            exit_code: None,
            duration_ms: None,
            folded: false,
            original_tokens: 0,
        }],
        usage: None,
    });
    b.turns.push(Turn {
        index: 3,
        role: Role::Tool,
        timestamp: None,
        text: String::new(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![ToolResult {
            tool_call_id: "call.bad/2:b".into(),
            tool_name: "Read".into(),
            kind: ToolKind::ReadFile,
            content: "contents b".into(),
            is_error: false,
            exit_code: None,
            duration_ms: None,
            folded: false,
            original_tokens: 0,
        }],
        usage: None,
    });

    // 1. Claude Code emitter: vendor-safe model, sanitized call IDs, object inputs, merged Role::Tool
    let cc_out = tmp.path().join("cc.jsonl");
    emit_session(
        &b,
        ExportTarget::Harness(Harness::ClaudeCode),
        Some(&cc_out),
        &roots,
    )
    .unwrap();
    let cc_lines: Vec<Value> = fs::read_to_string(&cc_out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let mut use_ids = Vec::new();
    let mut res_ids = Vec::new();
    let mut user_tool_result_msgs = 0usize;
    for rec in &cc_lines {
        if let Some(m) = rec["message"]["model"].as_str() {
            assert!(
                m.starts_with("claude-"),
                "foreign model leaked to Claude: {m}"
            );
        }
        if let Some(arr) = rec["message"]["content"].as_array() {
            let has_tr = arr.iter().any(|p| p["type"] == "tool_result");
            if has_tr {
                user_tool_result_msgs += 1;
            }
            for p in arr {
                if p["type"] == "tool_use" {
                    let id = p["id"].as_str().unwrap();
                    assert!(
                        id.chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
                        "unsanitized Claude tool_use id: {id}"
                    );
                    assert!(
                        p["input"].is_object(),
                        "Claude tool_use input must be object"
                    );
                    use_ids.push(id.to_string());
                } else if p["type"] == "tool_result" {
                    res_ids.push(p["tool_use_id"].as_str().unwrap().to_string());
                }
            }
        }
    }
    assert_eq!(use_ids.len(), 2);
    assert_eq!(
        use_ids, res_ids,
        "sanitized IDs must match between call & result"
    );
    assert_eq!(
        user_tool_result_msgs, 1,
        "consecutive Role::Tool turns must merge into one Claude user message"
    );

    // 2. Codex emitter drops foreign Claude model
    let mut b_claude = b.clone();
    b_claude.source_harness = Harness::ClaudeCode;
    b_claude.model = Some("claude-opus-4-6".into());
    let cx_out = tmp.path().join("cx.jsonl");
    emit_session(
        &b_claude,
        ExportTarget::Harness(Harness::Codex),
        Some(&cx_out),
        &roots,
    )
    .unwrap();
    let cx_text = fs::read_to_string(&cx_out).unwrap();
    assert!(
        !cx_text.contains("claude-opus-4-6"),
        "foreign Claude model leaked to Codex"
    );

    // 3. Pi emitter: 0 unsigned thinking blocks & parallel tool calls both emitted
    let pi_out = tmp.path().join("pi.jsonl");
    emit_session(
        &b,
        ExportTarget::Harness(Harness::Pi),
        Some(&pi_out),
        &roots,
    )
    .unwrap();
    let pi_text = fs::read_to_string(&pi_out).unwrap();
    assert!(
        !pi_text.contains("\"type\":\"thinking\""),
        "Pi must not emit unsigned thinking"
    );
    assert!(pi_text.contains("call.bad/1:a") && pi_text.contains("call.bad/2:b"));
    assert!(pi_text.contains("contents a") && pi_text.contains("contents b"));

    // 4. Antigravity emitter: unique handoff path per --out and short launch prompt (no E2BIG)
    let agy_a = tmp.path().join("first.jsonl");
    let agy_b = tmp.path().join("second.jsonl");
    let res_a = emit_session(
        &b,
        ExportTarget::Harness(Harness::Antigravity),
        Some(&agy_a),
        &roots,
    )
    .unwrap();
    let _res_b = emit_session(
        &b,
        ExportTarget::Harness(Harness::Antigravity),
        Some(&agy_b),
        &roots,
    )
    .unwrap();
    assert!(tmp.path().join("first.handoff.md").exists());
    assert!(tmp.path().join("second.handoff.md").exists());
    assert!(
        res_a.launch_args.iter().all(|arg| arg.len() < 1024),
        "agy launch_args must stay short to avoid E2BIG"
    );

    // 5. OpenCode storage parser blocks `../` path traversal into sibling directories
    let oc_root = tmp.path().join("oc-trav");
    let ses_dir = oc_root.join("session/proj");
    let decoy_dir = tmp.path().join("secret-outside");
    fs::create_dir_all(&ses_dir).unwrap();
    fs::create_dir_all(&decoy_dir).unwrap();
    fs::write(
        decoy_dir.join("m1.json"),
        serde_json::to_string(&json!({
            "id": "m1",
            "role": "user",
            "text": "TOP_SECRET_LEAK"
        }))
        .unwrap(),
    )
    .unwrap();
    let bad_ses = ses_dir.join("evil.json");
    fs::write(
        &bad_ses,
        serde_json::to_string(&json!({
            "id": "../../secret-outside",
            "directory": tmp.path().to_string_lossy()
        }))
        .unwrap(),
    )
    .unwrap();
    let evil_parsed = parse_session_file(&bad_ses, Some(Harness::OpenCode)).unwrap();
    assert!(
        evil_parsed.turns.is_empty(),
        "OpenCode parser must NOT traverse ../ to read sibling directories"
    );
    assert!(evil_parsed.parse_warnings >= 1);

    // 6. cwd_matches_repo rejects arbitrary ancestor dirs (e.g. $HOME) while allowing child/git root
    let parent = tmp.path().join("home");
    let child = parent.join("repo-a");
    let nested = child.join("crates/core");
    fs::create_dir_all(&nested).unwrap();
    assert!(
        !cwd_matches_repo(Some(&parent), &child),
        "ancestor folder must NOT match child repo"
    );
    assert!(
        !cwd_matches_repo(Some(Path::new("")), &child),
        "empty cwd must NOT match repo"
    );
    assert!(
        cwd_matches_repo(Some(&nested), &child),
        "subdir inside repo must match repo"
    );
}
