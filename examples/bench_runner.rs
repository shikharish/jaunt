use jaunt::compact::{CompactOptions, compact_bundle, extract_state};
use jaunt::fork::{ForkOptions, cleanup_forks, create_fork};
use jaunt::ir::{ExportTarget, Harness};
use jaunt::parsers::{HarnessRoots, emit_session, parse_session_bytes, parse_session_file};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

const GOAL_TEXT: &str = "Refactor the lock-free HTTP router in src/router.rs to eliminate Mutex contention and fix the E0382 lifetime compile error.";
const DECISION_1: &str =
    "Decision: use an ArcSwap immutable radix trie instead of RwLock on the hot request path.";
const DECISION_2: &str =
    "Never allocate String headers during route matching; always borrow &str slices.";
const TODO_1: &str = "Add benchmark comparing radix lookup latency before and after ArcSwap";
const FAIL_CMD: &str = "cargo test --workspace";
const FAIL_STDERR: &str = "error[E0382]: borrow of moved value: `route_table`";
const FAIL_PANIC: &str = "panicked at src/router.rs:148:9: route priority mismatch";

fn noisy_dump(label: &str, lines: usize) -> String {
    let mut s = String::with_capacity(lines * 74);
    for i in 1..=lines {
        s.push_str(&format!(
            "{:4}: pub fn helper_{}_{}(buf: &[u8], idx: usize) -> usize {{ buf.get(idx).copied().unwrap_or(0) as usize + {} }}\n",
            i, label, i, i
        ));
    }
    s
}

fn failing_cargo_stderr() -> String {
    let mut s = String::with_capacity(6144);
    for i in 1..=110 {
        s.push_str(&format!(
            "   Compiling dep_crate_{:03} v0.{}.0\n",
            i,
            i % 10
        ));
    }
    s.push_str(FAIL_STDERR);
    s.push('\n');
    s.push_str("  --> src/router.rs:142:18\n");
    s.push_str("help: consider cloning the Arc handle before moving into closure\n");
    s.push_str("thread 'router::tests::matches_wildcard' ");
    s.push_str(FAIL_PANIC);
    s.push('\n');
    s.push_str("test result: FAILED. 41 passed; 1 failed; 0 ignored\n");
    s.push_str("Command exited with code 101\n");
    s
}

fn noisy_thinking() -> String {
    let mut s = String::with_capacity(3200);
    for i in 0..38 {
        s.push_str(&format!(
            "Step {}: Checking alternative lock strategy #{}, verifying cache-line alignment and borrow lifetimes across async tasks.\n",
            i, i
        ));
    }
    s
}

fn push_json(out: &mut Vec<u8>, v: serde_json::Value) {
    let s = v.to_string();
    out.extend_from_slice(s.as_bytes());
    out.push(b'\n');
}

fn generate_transcript(target_bytes: usize, cwd: &Path) -> Vec<u8> {
    let cwd_str = cwd.to_string_lossy();
    let sid = format!("bench-{}", target_bytes);
    let mut out = Vec::with_capacity(target_bytes + 65_536);

    let big_read = noisy_dump("module_body", 140);
    let big_grep = noisy_dump("search_hit", 90);
    let think_blob = noisy_thinking();

    push_json(
        &mut out,
        json!({
            "type": "user", "uuid": "u0", "parentUuid": null, "sessionId": sid,
            "timestamp": "2026-12-08T01:00:00Z", "cwd": cwd_str, "gitBranch": "perf/lockfree",
            "message": { "role": "user", "content": GOAL_TEXT }
        }),
    );

    let mut turn_num = 1usize;
    while out.len() < target_bytes {
        let file_idx = turn_num % 16;
        let path = format!("src/mod_{:02}.rs", file_idx);
        let offset = ((turn_num % 4) * 80) + 1;
        push_json(
            &mut out,
            json!({
                "type": "assistant", "uuid": format!("a{}", turn_num), "parentUuid": format!("u{}", turn_num - 1),
                "sessionId": sid, "timestamp": "2026-12-08T01:01:00Z", "cwd": cwd_str,
                "message": {
                    "role": "assistant", "model": "claude-opus-4-6",
                    "content": [
                        { "type": "thinking", "thinking": think_blob },
                        { "type": "text", "text": format!("Inspecting {} around line {} for lock contention.", path, offset) },
                        { "type": "tool_use", "id": format!("tc_{}", turn_num), "name": "Read", "input": { "file_path": path, "offset": offset, "limit": 120 } },
                        { "type": "tool_use", "id": format!("tg_{}", turn_num), "name": "Grep", "input": { "pattern": "RwLock" } }
                    ]
                }
            }),
        );
        push_json(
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

    push_json(
        &mut out,
        json!({
            "type": "assistant", "uuid": "a_final", "parentUuid": format!("u{}", turn_num - 1),
            "sessionId": sid, "timestamp": "2026-12-08T01:15:00Z", "cwd": cwd_str,
            "message": {
                "role": "assistant", "model": "claude-opus-4-6",
                "content": [
                    { "type": "text", "text": format!("Plan:\n- {DECISION_1}\n- {DECISION_2}\n- [ ] {TODO_1}\n") },
                    { "type": "tool_use", "id": "tc_edit_1", "name": "Edit", "input": { "file_path": "src/router.rs" } },
                    { "type": "tool_use", "id": "tc_edit_2", "name": "Edit", "input": { "file_path": "src/server.rs" } },
                    { "type": "tool_use", "id": "tc_fail", "name": "Bash", "input": { "command": FAIL_CMD } }
                ]
            }
        }),
    );
    push_json(
        &mut out,
        json!({
            "type": "user", "uuid": "u_final", "parentUuid": "a_final",
            "sessionId": sid, "timestamp": "2026-12-08T01:15:05Z", "cwd": cwd_str,
            "message": {
                "role": "user",
                "content": [
                    { "type": "tool_result", "tool_use_id": "tc_edit_1", "content": "ok", "is_error": false },
                    { "type": "tool_result", "tool_use_id": "tc_edit_2", "content": "ok", "is_error": false },
                    { "type": "tool_result", "tool_use_id": "tc_fail", "content": failing_cargo_stderr(), "is_error": true }
                ]
            }
        }),
    );

    out
}

fn median(mut vals: Vec<f64>) -> f64 {
    vals.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        (vals[mid - 1] + vals[mid]) / 2.0
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn setup_bench_git_repo(root: &Path) {
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("assets")).unwrap();
    let run = |args: &[&str]| {
        let s = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(s.status.success(), "git {:?} failed", args);
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "bench@example.com"]);
    run(&["config", "user.name", "Jaunt Bench"]);
    for i in 0..20 {
        fs::write(
            root.join(format!("src/mod_{:02}.rs", i)),
            format!("pub fn f_{i}(x: u64) -> u64 {{ x + {i} }}\n").repeat(30),
        )
        .unwrap();
    }
    fs::write(
        root.join("src/router.rs"),
        "pub struct Router { lock: Mutex<()> }\n",
    )
    .unwrap();
    fs::write(root.join("src/server.rs"), "pub fn serve() {}\n").unwrap();
    fs::write(root.join("assets/icon.bin"), [0u8, 1, 2, 3, 255, 254]).unwrap();
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "init"]);

    // Make repo realistically dirty (staged + unstaged + binary + untracked)
    fs::write(
        root.join("src/router.rs"),
        "pub struct Router { table: ArcSwap<RouteTable> }\n// dirty staged\n",
    )
    .unwrap();
    run(&["add", "src/router.rs"]);
    fs::write(
        root.join("src/router.rs"),
        "pub struct Router { table: ArcSwap<RouteTable> }\n// dirty staged + unstaged wip\n",
    )
    .unwrap();
    fs::write(root.join("assets/icon.bin"), [0u8, 1, 2, 3, 99, 88, 77]).unwrap();
    fs::write(
        root.join("src/wip_notes.txt"),
        "untracked benchmark scratch\n",
    )
    .unwrap();
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let out_json_path = args
        .get(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("benchmarks/results.json"));
    let jaunt_bin = args
        .get(2)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/release/jaunt"));

    let work_dir = std::env::temp_dir().join(format!("jaunt-bench-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    let repo_dir = work_dir.join("repo");
    fs::create_dir_all(&repo_dir).unwrap();
    setup_bench_git_repo(&repo_dir);

    let fake_roots = HarnessRoots {
        claude_projects_dir: Some(work_dir.join("stores/claude")),
        codex_sessions_dir: Some(work_dir.join("stores/codex")),
        pi_sessions_dir: Some(work_dir.join("stores/pi")),
        opencode_storage_dir: Some(work_dir.join("stores/opencode")),
        agy_brain_dir: Some(work_dir.join("stores/agy")),
    };

    // 1. Transcript latency + compaction + retention benchmarks (120KB mid-session, 1MB, 10MB, 50MB)
    let sizes: &[(&str, usize, usize, usize)] = &[
        ("120KB_midbug", 120 * 1024, 5, 6_000),
        ("1MB", 1024 * 1024, 5, 12_000),
        ("10MB", 10 * 1024 * 1024, 5, 12_000),
        ("50MB", 50 * 1024 * 1024, 3, 12_000),
    ];

    let mut transcript_results = Vec::new();
    println!("=== Jaunt Performance & Information-Retention Benchmarks ===");
    println!(
        "{:<14} {:>8} {:>9} {:>9} {:>9} {:>9} {:>10} {:>9} {:>9}",
        "WORKLOAD", "SIZE", "PARSE", "COMPACT", "EMIT", "PIPELINE", "CLI E2E", "SAVED", "RETAINED"
    );
    println!("{}", "-".repeat(94));

    for &(label, bytes_target, runs, budget) in sizes {
        let data = generate_transcript(bytes_target, &repo_dir);
        let input_path = work_dir.join(format!("input_{}.jsonl", label));
        let out_path = work_dir.join(format!("output_{}.jsonl", label));
        fs::write(&input_path, &data).unwrap();

        let mut parse_ms_runs = Vec::with_capacity(runs);
        let mut compact_ms_runs = Vec::with_capacity(runs);
        let mut emit_ms_runs = Vec::with_capacity(runs);
        let mut total_ms_runs = Vec::with_capacity(runs);
        let mut cli_ms_runs = Vec::with_capacity(runs);

        let mut orig_tokens = 0usize;
        let mut comp_tokens = 0usize;
        let mut reduction_pct = 0.0f64;
        let total_checks = 6usize;

        // Warmup 1 pass
        {
            let p = parse_session_bytes(Harness::ClaudeCode, &data, Some(&input_path)).unwrap();
            let opts = CompactOptions {
                budget_tokens: budget,
                attach_git_diff: true,
                ..Default::default()
            };
            let c = compact_bundle(&p, &opts);
            let _ = emit_session(
                &c,
                ExportTarget::Harness(Harness::Codex),
                Some(&out_path),
                &fake_roots,
            )
            .unwrap();
        }

        for _ in 0..runs {
            let t0 = Instant::now();
            let parsed =
                parse_session_bytes(Harness::ClaudeCode, &data, Some(&input_path)).unwrap();
            let t1 = Instant::now();
            let opts = CompactOptions {
                budget_tokens: budget,
                attach_git_diff: true,
                ..Default::default()
            };
            let compacted = compact_bundle(&parsed, &opts);
            let t2 = Instant::now();
            let _emit = emit_session(
                &compacted,
                ExportTarget::Harness(Harness::Codex),
                Some(&out_path),
                &fake_roots,
            )
            .unwrap();
            let t3 = Instant::now();

            parse_ms_runs.push((t1 - t0).as_secs_f64() * 1000.0);
            compact_ms_runs.push((t2 - t1).as_secs_f64() * 1000.0);
            emit_ms_runs.push((t3 - t2).as_secs_f64() * 1000.0);
            total_ms_runs.push((t3 - t0).as_secs_f64() * 1000.0);

            if let Some(ref rep) = compacted.compaction {
                orig_tokens = rep.original_tokens;
                comp_tokens = rep.compacted_tokens;
                reduction_pct = rep.reduction_pct;
            }

            // Real CLI end-to-end timing (process spawn + disk read + parse + compact + git diff + emit)
            if jaunt_bin.exists() {
                let c0 = Instant::now();
                let status = Command::new(&jaunt_bin)
                    .args([
                        "to",
                        "codex",
                        "--from",
                        input_path.to_str().unwrap(),
                        "--budget",
                        &budget.to_string(),
                        "--out",
                        out_path.to_str().unwrap(),
                        "--repo",
                        repo_dir.to_str().unwrap(),
                        "--json",
                    ])
                    .output()
                    .unwrap();
                assert!(
                    status.status.success(),
                    "CLI bench run failed: {}",
                    String::from_utf8_lossy(&status.stderr)
                );
                cli_ms_runs.push(c0.elapsed().as_secs_f64() * 1000.0);
            }
        }

        // Automated Information-Retention Verification on re-parsed emitted Codex session!
        let reparsed = parse_session_file(&out_path, None).unwrap();
        let st = extract_state(&reparsed, false, 16_384);
        let c_goal =
            st.current_goal.contains("src/router.rs") || st.original_goal.contains("src/router.rs");
        let c_mod_files = st
            .files_edited
            .iter()
            .any(|f| f.path.contains("src/router.rs"))
            && st
                .files_edited
                .iter()
                .any(|f| f.path.contains("src/server.rs"));
        let c_stderr = st
            .failing_commands
            .iter()
            .any(|f| f.error_output.contains(FAIL_STDERR) && f.error_output.contains(FAIL_PANIC));
        let c_decisions = st.decisions.iter().any(|d| d.text.contains("ArcSwap"))
            && st
                .decisions
                .iter()
                .any(|d| d.text.contains("Never allocate String headers"));
        let c_todos = st
            .todos
            .iter()
            .any(|t| !t.completed && t.text.contains("ArcSwap"));
        let c_git_diff = st
            .git_snapshot
            .as_ref()
            .is_some_and(|g| g.diff_hunks.contains("dirty staged + unstaged wip"));

        let retained_checks = [
            c_goal,
            c_mod_files,
            c_stderr,
            c_decisions,
            c_todos,
            c_git_diff,
        ]
        .into_iter()
        .filter(|&b| b)
        .count();
        let retention_ok = retained_checks == total_checks;

        let med_parse = round2(median(parse_ms_runs));
        let med_compact = round2(median(compact_ms_runs));
        let med_emit = round2(median(emit_ms_runs));
        let med_total = round2(median(total_ms_runs));
        let med_cli = if cli_ms_runs.is_empty() {
            0.0
        } else {
            round2(median(cli_ms_runs))
        };
        let throughput_mb_s =
            round2((data.len() as f64 / (1024.0 * 1024.0)) / (med_total / 1000.0));

        println!(
            "{:<14} {:>6.1}MB {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>7.2}ms {:>8.2}ms {:>8.1}% {:>6}/{}",
            label,
            data.len() as f64 / (1024.0 * 1024.0),
            med_parse,
            med_compact,
            med_emit,
            med_total,
            med_cli,
            reduction_pct,
            retained_checks,
            total_checks
        );

        transcript_results.push(json!({
            "workload": label,
            "input_bytes": data.len(),
            "runs": runs,
            "budget_tokens": budget,
            "original_tokens": orig_tokens,
            "compacted_tokens": comp_tokens,
            "reduction_pct": round2(reduction_pct),
            "parse_ms_median": med_parse,
            "compact_ms_median": med_compact,
            "emit_ms_median": med_emit,
            "pipeline_ms_median": med_total,
            "cli_e2e_ms_median": med_cli,
            "throughput_mb_per_sec": throughput_mb_s,
            "critical_state_retention": {
                "passed": retention_ok,
                "score": format!("{}/{}", retained_checks, total_checks),
                "goal": c_goal,
                "modified_files": c_mod_files,
                "failing_stderr": c_stderr,
                "decisions": c_decisions,
                "open_todos": c_todos,
                "dirty_git_diff": c_git_diff,
            }
        }));
    }

    // 2. `jaunt fork` dirty-worktree creation benchmark (5 runs, median & max)
    let fork_src_bytes = generate_transcript(250 * 1024, &repo_dir);
    let fork_src_bundle = parse_session_bytes(Harness::ClaudeCode, &fork_src_bytes, None).unwrap();
    let mut fork_ms_runs = Vec::with_capacity(5);

    for _ in 0..5 {
        let f_opts = ForkOptions {
            harness_a: Harness::ClaudeCode,
            harness_b: Harness::Codex,
            budget_tokens: 12_000,
            worktree_root: None,
        };
        let t0 = Instant::now();
        let manifest =
            create_fork(&repo_dir, Some(&fork_src_bundle), &f_opts, &fake_roots).unwrap();
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        fork_ms_runs.push(elapsed);
        cleanup_forks(&repo_dir, Some(&manifest.fork_id), false).unwrap();
    }

    let fork_med = round2(median(fork_ms_runs.clone()));
    let fork_min = round2(fork_ms_runs.iter().copied().fold(f64::INFINITY, f64::min));
    let fork_max = round2(fork_ms_runs.iter().copied().fold(0.0, f64::max));

    println!();
    println!(
        "DIRTY-WORKTREE `jaunt fork` (2 worktrees + staged/unstaged/binary/untracked + 2 native sessions):"
    );
    println!(
        "  median: {:.2}ms  |  min: {:.2}ms  |  max: {:.2}ms  (target: <250ms)",
        fork_med, fork_min, fork_max
    );

    let results = json!({
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "machine": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        "targets": {
            "10mb_pipeline_ms_max": 150.0,
            "bloat_reduction_pct_min": 75.0,
            "critical_state_retention_pct": 100.0,
            "fork_dirty_worktree_ms_max": 250.0,
        },
        "transcript_benchmarks": transcript_results,
        "fork_benchmark": {
            "runs": 5,
            "dirty_worktree_median_ms": fork_med,
            "dirty_worktree_min_ms": fork_min,
            "dirty_worktree_max_ms": fork_max,
            "target_met": fork_med < 250.0
        }
    });

    if let Some(parent) = out_json_path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(
        &out_json_path,
        serde_json::to_string_pretty(&results).unwrap(),
    )
    .unwrap();
    let _ = fs::remove_dir_all(&work_dir);

    println!(
        "\nSaved verified benchmark results to {}",
        out_json_path.display()
    );

    // Hard target assertions
    let ten_mb = &results["transcript_benchmarks"][2];
    assert!(
        ten_mb["pipeline_ms_median"].as_f64().unwrap() < 150.0,
        "10MB pipeline exceeded 150ms target!"
    );
    assert!(
        ten_mb["cli_e2e_ms_median"].as_f64().unwrap() < 150.0,
        "10MB CLI E2E exceeded 150ms target!"
    );
    for item in results["transcript_benchmarks"].as_array().unwrap() {
        assert!(
            item["reduction_pct"].as_f64().unwrap() >= 75.0,
            "reduction_pct < 75% on {}",
            item["workload"]
        );
        assert!(
            item["critical_state_retention"]["passed"]
                .as_bool()
                .unwrap(),
            "critical state retention < 100% on {}",
            item["workload"]
        );
    }
    assert!(
        fork_med < 250.0,
        "jaunt fork median {:.2}ms exceeded 250ms target!",
        fork_med
    );
}
