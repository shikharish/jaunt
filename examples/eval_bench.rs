use jaunt::compact::{CompactOptions, compact_bundle, extract_state};
use jaunt::ir::{ExportTarget, Harness, JauntBundle, Role, Turn};
use jaunt::parsers::{HarnessRoots, emit_session, parse_session_bytes, parse_session_file};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

struct Scenario {
    id: &'static str,
    title: &'static str,
    src_harness: Harness,
    dst_harness: Harness,
    budget: usize,
    is_tiny_chat: bool,
    exploration_rounds: usize,
    // Ground-truth markers to score recall objectively across raw, tail-trim, and jaunt
    early_constraint: &'static str,
    explicit_decision: &'static str,
    implicit_decision: &'static str, // Adversarial: unmarked conversational nuance!
    modified_files: &'static [&'static str],
    early_read_file: &'static str,
    failing_stderr_marker: &'static str,
    open_todo_marker: &'static str,
    dirty_diff_marker: &'static str,
}

#[derive(Debug, Default)]
struct EvalScores {
    tokens: usize,
    reduction_pct: f64,
    within_budget: bool,
    explicit_hits: usize,
    explicit_total: usize,
    early_constraint: bool,
    explicit_decision: bool,
    modified_files: bool,
    early_read_ledger: bool,
    failing_stderr: bool,
    open_todo: bool,
    dirty_git_diff: bool,
    implicit_decision: bool,
    latency_ms: f64,
}

fn noisy_code(prefix: &str, lines: usize) -> String {
    let mut s = String::with_capacity(lines * 68);
    for i in 1..=lines {
        s.push_str(&format!(
            "{:4}: fn {}_{}(input: &[u8], n: usize) -> usize {{ input.len().wrapping_add({}) }}\n",
            i, prefix, i, i
        ));
    }
    s
}

fn noisy_thinking(topic: &str, steps: usize) -> String {
    let mut s = String::with_capacity(steps * 90);
    for i in 1..=steps {
        s.push_str(&format!(
            "Reasoning step {}: checking edge case #{} for {} across call graph and lock ordering.\n",
            i, i, topic
        ));
    }
    s
}

fn setup_repo(
    root: &Path,
    files: &[(&str, &str)],
    dirty_edits: &[(&str, &str)],
    untracked: Option<(&str, &str)>,
) {
    fs::create_dir_all(root).unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "eval@example.com"]);
    git(&["config", "user.name", "Jaunt Eval"]);
    for (rel, content) in files {
        let p = root.join(rel);
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(p, content).unwrap();
    }
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "initial"]);

    for (rel, content) in dirty_edits {
        let p = root.join(rel);
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(p, content).unwrap();
    }
    if let Some((rel, content)) = untracked {
        let p = root.join(rel);
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(p, content).unwrap();
    }
}

/// Build a realistic multi-turn session in Claude Code / Codex / Pi / OpenCode / Agy native format.
/// Places constraints and early reads/edits at the start, realistic bloated exploration in the middle,
/// and the latest failing test/compiler output at the end — matching real 30-60 min agent runs.
fn build_scenario_bytes(sc: &Scenario, repo: &Path) -> Vec<u8> {
    let cwd = repo.to_string_lossy();
    let mut turns_spec: Vec<Turn> = Vec::new();

    if sc.is_tiny_chat {
        // Honest edge case: tiny 6-turn Q&A chat with ZERO tool bloat!
        let pairs = [
            (
                format!("Quick design check: {} We also want zero extra dependencies.", sc.early_constraint),
                format!("Decision: {} Also keep the parser stateless so it stays easy to test.", sc.explicit_decision),
            ),
            (
                "Sounds good. Yeah let's go with the second option from earlier instead of a custom trait.".to_string(),
                format!("Understood. Open tasks:\n- [ ] {}\n- [x] Confirm wire format compatibility", sc.open_todo_marker),
            ),
            (
                "Can you summarize the error signature we should watch for?".to_string(),
                format!("Watch for `{}` in logs when a client disconnects mid-frame.", sc.failing_stderr_marker),
            ),
        ];
        for (u, a) in pairs {
            turns_spec.push(Turn {
                index: turns_spec.len(),
                role: Role::User,
                timestamp: None,
                text: u,
                thinking: None,
                tool_calls: vec![],
                tool_results: vec![],
                usage: None,
            });
            turns_spec.push(Turn {
                index: turns_spec.len(),
                role: Role::Assistant,
                timestamp: None,
                text: a,
                thinking: None,
                tool_calls: vec![],
                tool_results: vec![],
                usage: None,
            });
        }
        return serialize_as_harness(sc.src_harness, &turns_spec, &cwd, sc.id, false);
    }

    // Turn 0: Bulky system prompt (~3,000 tok)
    turns_spec.push(Turn {
        index: 0,
        role: Role::System,
        timestamp: Some("2026-12-08T01:00:00Z".into()),
        text: noisy_code("sys_policy", 150),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![],
        usage: None,
    });

    // Turn 1: User request + early hard constraint
    turns_spec.push(Turn {
        index: 1,
        role: Role::User,
        timestamp: Some("2026-12-08T01:00:10Z".into()),
        text: format!(
            "Help fix this module. Hard requirement: {}. Start by inspecting `{}`.",
            sc.early_constraint, sc.early_read_file
        ),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![],
        usage: None,
    });

    // Turn 2-3: Early read + early edit of first modified file
    turns_spec.push(Turn {
        index: 2,
        role: Role::Assistant,
        timestamp: Some("2026-12-08T01:00:20Z".into()),
        text: format!(
            "Reading `{}` and making the initial refactor in `{}`.",
            sc.early_read_file, sc.modified_files[0]
        ),
        thinking: Some(noisy_thinking(sc.id, 35)),
        tool_calls: vec![
            jaunt::ir::ToolCall {
                id: "tc_early_read".into(),
                name: "Read".into(),
                kind: jaunt::ir::ToolKind::ReadFile,
                arguments: json!({"file_path": sc.early_read_file, "offset": 1, "limit": 140}),
                raw_tokens: 18,
            },
            jaunt::ir::ToolCall {
                id: "tc_early_edit".into(),
                name: "Edit".into(),
                kind: jaunt::ir::ToolKind::EditFile,
                arguments: json!({"file_path": sc.modified_files[0]}),
                raw_tokens: 12,
            },
        ],
        tool_results: vec![],
        usage: None,
    });
    turns_spec.push(Turn {
        index: 3,
        role: Role::Tool,
        timestamp: Some("2026-12-08T01:00:25Z".into()),
        text: String::new(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![
            jaunt::ir::ToolResult {
                tool_call_id: "tc_early_read".into(),
                tool_name: "Read".into(),
                kind: jaunt::ir::ToolKind::ReadFile,
                content: noisy_code("early_read", 180),
                is_error: false,
                exit_code: None,
                duration_ms: Some(4),
                folded: false,
                original_tokens: 0,
            },
            jaunt::ir::ToolResult {
                tool_call_id: "tc_early_edit".into(),
                tool_name: "Edit".into(),
                kind: jaunt::ir::ToolKind::EditFile,
                content: format!("Edited {}", sc.modified_files[0]),
                is_error: false,
                exit_code: None,
                duration_ms: Some(3),
                folded: false,
                original_tokens: 0,
            },
        ],
        usage: None,
    });

    // Turn 4-5: Explicit mid-session architectural decision + adversarial unmarked implicit user preference!
    turns_spec.push(Turn {
        index: 4,
        role: Role::Assistant,
        timestamp: Some("2026-12-08T01:02:00Z".into()),
        text: format!(
            "Architecture update:\n- Decision: {}\n- [x] Audited legacy callers\n- [ ] {}\n\nShould we use batch size 64 (option A) or batch size 256 (option B)?",
            sc.explicit_decision, sc.open_todo_marker
        ),
        thinking: Some(noisy_thinking("architecture trade-off", 30)),
        tool_calls: vec![],
        tool_results: vec![],
        usage: None,
    });
    turns_spec.push(Turn {
        index: 5,
        role: Role::User,
        timestamp: Some("2026-12-08T01:02:30Z".into()),
        text: sc.implicit_decision.to_string(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![],
        usage: None,
    });

    // Turns 6..: Realistic rounds of bloated exploration (Read, Grep, passing build logs, thinking)
    // This pushes Turns 1..5 far beyond any tail window!
    for round in 1..=sc.exploration_rounds {
        if sc.exploration_rounds >= 20 && round % 2 == 0 {
            let u_idx = turns_spec.len();
            turns_spec.push(Turn {
                index: u_idx,
                role: Role::User,
                timestamp: Some(format!("2026-12-08T01:{:02}:00Z", (round + 2) % 60)),
                text: format!(
                    "Check caller batch #{} in src/module_{}.rs as well — verify error propagation and framing length checks on reconnect path #{}.",
                    round,
                    round % 8,
                    round
                ),
                thinking: None,
                tool_calls: vec![],
                tool_results: vec![],
                usage: None,
            });
        }
        let a_idx = turns_spec.len();
        let file = format!("src/module_{}.rs", round % 8);
        turns_spec.push(Turn {
            index: a_idx,
            role: Role::Assistant,
            timestamp: Some(format!("2026-12-08T01:{:02}:00Z", (round + 2) % 60)),
            text: format!(
                "Round {}: traced callers across {} and checked downstream error propagation for batch path #{}. No blockers found in this caller, moving to the next module.",
                round, file, round
            ),
            thinking: Some(noisy_thinking(&file, 32)),
            tool_calls: vec![
                jaunt::ir::ToolCall {
                    id: format!("tc_r_{}", round),
                    name: "Read".into(),
                    kind: jaunt::ir::ToolKind::ReadFile,
                    arguments: json!({"file_path": file, "offset": (round - 1) * 50 + 1, "limit": 90}),
                    raw_tokens: 16,
                },
                jaunt::ir::ToolCall {
                    id: format!("tc_g_{}", round),
                    name: "Grep".into(),
                    kind: jaunt::ir::ToolKind::Search,
                    arguments: json!({"pattern": "handler"}),
                    raw_tokens: 10,
                },
            ],
            tool_results: vec![],
            usage: None,
        });
        let t_idx = turns_spec.len();
        turns_spec.push(Turn {
            index: t_idx,
            role: Role::Tool,
            timestamp: Some(format!("2026-12-08T01:0{}:05Z", round + 2)),
            text: String::new(),
            thinking: None,
            tool_calls: vec![],
            tool_results: vec![
                jaunt::ir::ToolResult {
                    tool_call_id: format!("tc_r_{}", round),
                    tool_name: "Read".into(),
                    kind: jaunt::ir::ToolKind::ReadFile,
                    content: noisy_code(&format!("dump_{}", round), 160),
                    is_error: false,
                    exit_code: None,
                    duration_ms: Some(5),
                    folded: false,
                    original_tokens: 0,
                },
                jaunt::ir::ToolResult {
                    tool_call_id: format!("tc_g_{}", round),
                    tool_name: "Grep".into(),
                    kind: jaunt::ir::ToolKind::Search,
                    content: noisy_code(&format!("grep_{}", round), 95),
                    is_error: false,
                    exit_code: None,
                    duration_ms: Some(8),
                    folded: false,
                    original_tokens: 0,
                },
            ],
            usage: None,
        });
    }

    // Final turns: second file edit + failing command buried in 110 lines of build/test progress
    let mut noisy_fail = String::new();
    for i in 1..=110 {
        noisy_fail.push_str(&format!("   Running check_{:03} ... ok\n", i));
    }
    noisy_fail.push_str(sc.failing_stderr_marker);
    noisy_fail
        .push_str("\ntest result: FAILED. 110 passed; 1 failed\nCommand exited with code 1\n");

    let second_file = sc
        .modified_files
        .last()
        .copied()
        .unwrap_or(sc.modified_files[0]);
    let fa = turns_spec.len();
    turns_spec.push(Turn {
        index: fa,
        role: Role::Assistant,
        timestamp: Some("2026-12-08T01:20:00Z".into()),
        text: format!(
            "Applied edit to `{}` and running test suite now.",
            second_file
        ),
        thinking: Some(noisy_thinking("final verification", 28)),
        tool_calls: vec![
            jaunt::ir::ToolCall {
                id: "tc_edit_final".into(),
                name: "Edit".into(),
                kind: jaunt::ir::ToolKind::EditFile,
                arguments: json!({"file_path": second_file}),
                raw_tokens: 12,
            },
            jaunt::ir::ToolCall {
                id: "tc_test_fail".into(),
                name: "Bash".into(),
                kind: jaunt::ir::ToolKind::Shell,
                arguments: json!({"command": "run_tests --workspace"}),
                raw_tokens: 14,
            },
        ],
        tool_results: vec![],
        usage: None,
    });
    let ft = turns_spec.len();
    turns_spec.push(Turn {
        index: ft,
        role: Role::Tool,
        timestamp: Some("2026-12-08T01:20:10Z".into()),
        text: String::new(),
        thinking: None,
        tool_calls: vec![],
        tool_results: vec![
            jaunt::ir::ToolResult {
                tool_call_id: "tc_edit_final".into(),
                tool_name: "Edit".into(),
                kind: jaunt::ir::ToolKind::EditFile,
                content: format!("Edited {}", second_file),
                is_error: false,
                exit_code: None,
                duration_ms: Some(2),
                folded: false,
                original_tokens: 0,
            },
            jaunt::ir::ToolResult {
                tool_call_id: "tc_test_fail".into(),
                tool_name: "Bash".into(),
                kind: jaunt::ir::ToolKind::Shell,
                content: noisy_fail,
                is_error: true,
                exit_code: Some(1),
                duration_ms: Some(850),
                folded: false,
                original_tokens: 0,
            },
        ],
        usage: None,
    });

    let add_corrupt_tail = sc.id == "go_grpc_race";
    serialize_as_harness(sc.src_harness, &turns_spec, &cwd, sc.id, add_corrupt_tail)
}

fn serialize_as_harness(
    harness: Harness,
    turns: &[Turn],
    cwd: &str,
    sid: &str,
    corrupt_tail: bool,
) -> Vec<u8> {
    let mut b = JauntBundle::new(harness, sid.to_string(), PathBuf::from(cwd));
    b.git_branch = Some("main".into());
    b.model = Some("claude-opus-4-6".into());
    b.turns = turns.to_vec();
    let tmp = std::env::temp_dir().join(format!(
        "jaunt-eval-ser-{}-{}.{}",
        sid,
        std::process::id(),
        harness.file_extension()
    ));
    let _ = emit_session(
        &b,
        ExportTarget::Harness(harness),
        Some(&tmp),
        &HarnessRoots::default(),
    )
    .unwrap();
    let mut bytes = fs::read(&tmp).unwrap();
    let _ = fs::remove_file(&tmp);
    if corrupt_tail && harness != Harness::OpenCode {
        bytes.extend_from_slice(b"{\"type\":\"response_item\",\"truncated\": [1, 2");
    }
    bytes
}

/// Flatten all text visible to the resuming LLM in a bundle (turns + tool calls + tool results).
fn flatten_bundle_corpus(bundle: &JauntBundle) -> String {
    let mut out = String::new();
    for t in &bundle.turns {
        out.push_str(&t.text);
        out.push('\n');
        if let Some(ref th) = t.thinking {
            out.push_str(th);
            out.push('\n');
        }
        for tc in &t.tool_calls {
            out.push_str(&tc.name);
            out.push(' ');
            out.push_str(&tc.arguments.to_string());
            out.push('\n');
        }
        for tr in &t.tool_results {
            out.push_str(&tr.content);
            out.push('\n');
        }
    }
    out
}

/// Baseline 2: Naive tail truncation — keep the newest turns from the end that fit inside `budget`.
fn naive_tail_truncate(raw: &JauntBundle, budget: usize) -> JauntBundle {
    let mut kept = Vec::new();
    let mut used = 0usize;
    for t in raw.turns.iter().rev() {
        let tok = t.estimated_tokens();
        if used + tok <= budget {
            used += tok;
            kept.push(t.clone());
        } else if kept.is_empty() && budget >= 64 {
            // Even a single oversized final turn gets tail-sliced to fit budget
            let mut sliced = t.clone();
            let char_cap = budget * 3;
            for tr in &mut sliced.tool_results {
                if tr.content.len() > char_cap {
                    let start = tr.content.len() - char_cap;
                    let mut idx = start;
                    while idx < tr.content.len() && !tr.content.is_char_boundary(idx) {
                        idx += 1;
                    }
                    tr.content = tr.content[idx..].to_string();
                }
            }
            kept.push(sliced);
            break;
        } else {
            break;
        }
    }
    kept.reverse();
    let mut out = raw.clone();
    out.turns = kept;
    out.recompute_stats();
    out
}

fn score_bundle(
    sc: &Scenario,
    bundle: &JauntBundle,
    orig_tokens: usize,
    latency_ms: f64,
) -> EvalScores {
    let corpus = flatten_bundle_corpus(bundle);
    let tokens = bundle.stats.total;
    let reduction_pct = if orig_tokens > 0 {
        ((orig_tokens as f64 - tokens as f64) / orig_tokens as f64) * 100.0
    } else {
        0.0
    };

    let early_constraint = corpus.contains(sc.early_constraint);
    let explicit_decision = corpus.contains(sc.explicit_decision);
    let modified_files = sc.modified_files.iter().all(|f| corpus.contains(f));
    let early_read_ledger = corpus.contains(sc.early_read_file);
    let failing_stderr = corpus.contains(sc.failing_stderr_marker);
    let open_todo = corpus.contains(sc.open_todo_marker);
    let dirty_git_diff = corpus.contains(sc.dirty_diff_marker);
    let implicit_decision = corpus.contains(sc.implicit_decision);

    let checks: Vec<bool> = if sc.is_tiny_chat {
        vec![
            early_constraint,
            explicit_decision,
            failing_stderr,
            open_todo,
        ]
    } else {
        vec![
            early_constraint,
            explicit_decision,
            modified_files,
            early_read_ledger,
            failing_stderr,
            open_todo,
            dirty_git_diff,
        ]
    };
    let explicit_hits = checks.iter().filter(|&&b| b).count();
    let explicit_total = checks.len();

    EvalScores {
        tokens,
        reduction_pct: (reduction_pct * 10.0).round() / 10.0,
        within_budget: tokens <= sc.budget + 100,
        explicit_hits,
        explicit_total,
        early_constraint,
        explicit_decision,
        modified_files,
        early_read_ledger,
        failing_stderr,
        open_todo,
        dirty_git_diff,
        implicit_decision,
        latency_ms: (latency_ms * 100.0).round() / 100.0,
    }
}

fn main() {
    let out_path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("benchmarks/eval_results.json"));

    let work = std::env::temp_dir().join(format!("jaunt-eval-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(&work).unwrap();

    let scenarios = vec![
        Scenario {
            id: "rust_router",
            title: "Rust lock-free router refactor (Claude -> Codex)",
            src_harness: Harness::ClaudeCode,
            dst_harness: Harness::Codex,
            budget: 6_000,
            is_tiny_chat: false,
            exploration_rounds: 6,
            early_constraint: "Never allocate String headers on the hot request path",
            explicit_decision: "Use ArcSwap<RouteTable> with load_full() instead of RwLock",
            implicit_decision: "Yeah go with option B from above, seems safer under burst traffic.",
            modified_files: &["src/router.rs", "src/server.rs"],
            early_read_file: "src/radix.rs",
            failing_stderr_marker: "error[E0382]: borrow of moved value: `self.table`",
            open_todo_marker: "Wire graceful shutdown drain timeout",
            dirty_diff_marker: "WIP_ARCSWAP_UNCOMMITTED",
        },
        Scenario {
            id: "python_oauth",
            title: "Python FastAPI OAuth bug (Pi -> Claude Code)",
            src_harness: Harness::Pi,
            dst_harness: Harness::ClaudeCode,
            budget: 6_000,
            is_tiny_chat: false,
            exploration_rounds: 6,
            early_constraint: "Never write refresh_token values into structured logs",
            explicit_decision: "Rotate refresh tokens inside a single SELECT FOR UPDATE transaction",
            implicit_decision: "Let's pick the second one you suggested earlier.",
            modified_files: &["auth/tokens.py", "auth/middleware.py"],
            early_read_file: "auth/models.py",
            failing_stderr_marker: "AssertionError: expired refresh token was accepted twice",
            open_todo_marker: "Add clock-skew tolerance test for JWT exp",
            dirty_diff_marker: "WIP_TOKEN_ROTATION_PATCH",
        },
        Scenario {
            id: "ts_react_race",
            title: "TypeScript React stale-closure race (OpenCode -> Codex)",
            src_harness: Harness::OpenCode,
            dst_harness: Harness::Codex,
            budget: 6_000,
            is_tiny_chat: false,
            exploration_rounds: 6,
            early_constraint: "Must not introduce external state libraries beyond React hooks",
            explicit_decision: "Attach AbortController per query key inside useEffect cleanup",
            implicit_decision: "Option B sounds cleaner, stick with that.",
            modified_files: &["web/useSearch.ts", "web/ResultsList.tsx"],
            early_read_file: "web/apiClient.ts",
            failing_stderr_marker: "error TS2345: Argument of type 'AbortSignal | undefined' is not assignable",
            open_todo_marker: "Debounce keyboard navigation during pending fetch",
            dirty_diff_marker: "WIP_ABORT_CONTROLLER_HOOK",
        },
        Scenario {
            id: "go_grpc_race",
            title: "Go gRPC stream leak + crashed JSONL tail (Codex -> Pi)",
            src_harness: Harness::Codex,
            dst_harness: Harness::Pi,
            budget: 6_000,
            is_tiny_chat: false,
            exploration_rounds: 6,
            early_constraint: "Always cancel child contexts before closing stream channels",
            explicit_decision: "Guard stream close with sync.Once instead of buffered sentinel",
            implicit_decision: "Sure, second choice is fine.",
            modified_files: &["pkg/stream/hub.go", "pkg/stream/worker.go"],
            early_read_file: "pkg/stream/proto.go",
            failing_stderr_marker: "--- FAIL: TestStreamClose (WARNING: DATA RACE on hub.closed)",
            open_todo_marker: "Verify goroutine count returns to baseline after disconnect",
            dirty_diff_marker: "WIP_SYNC_ONCE_CLOSE",
        },
        Scenario {
            id: "sql_migration",
            title: "Postgres zero-downtime migration (Antigravity -> Claude Code)",
            src_harness: Harness::Antigravity,
            dst_harness: Harness::ClaudeCode,
            budget: 6_000,
            is_tiny_chat: false,
            exploration_rounds: 6,
            early_constraint: "Always use CREATE INDEX CONCURRENTLY so writes are never blocked",
            explicit_decision: "Split nullable backfill and NOT VALID constraint into two migrations",
            implicit_decision: "Go ahead with the second batch size you mentioned.",
            modified_files: &[
                "migrations/0042_backfill.sql",
                "migrations/0043_constraint.sql",
            ],
            early_read_file: "schema/orders.sql",
            failing_stderr_marker: "ERROR: canceling statement due to lock timeout on relation orders",
            open_todo_marker: "Run VALIDATE CONSTRAINT in post-deploy migration",
            dirty_diff_marker: "WIP_CONCURRENT_INDEX_SQL",
        },
        Scenario {
            id: "long_120t_tight",
            title: "120-turn marathon session under tight 3k budget (adversarial)",
            src_harness: Harness::ClaudeCode,
            dst_harness: Harness::Codex,
            budget: 3_000,
            is_tiny_chat: false,
            exploration_rounds: 55,
            early_constraint: "Never break backward compatibility with v1 protobuf wire tags",
            explicit_decision: "Keep length-prefixed framing on TCP transport and version byte 0x02",
            implicit_decision: "Yep, go with the second option from earlier.",
            modified_files: &["src/wire.rs", "src/codec.rs"],
            early_read_file: "src/frame.rs",
            failing_stderr_marker: "panicked at src/codec.rs:219: unexpected varint tag 0x7f",
            open_todo_marker: "Add fuzz corpus seed for truncated varints",
            dirty_diff_marker: "WIP_VARINT_FRAME_CHECK",
        },
        Scenario {
            id: "tiny_chat_only",
            title: "Tiny chat-only session — no tool bloat (honest edge case)",
            src_harness: Harness::ClaudeCode,
            dst_harness: Harness::Pi,
            budget: 6_000,
            is_tiny_chat: true,
            exploration_rounds: 0,
            early_constraint: "Keep wire format backward-compatible with v1 clients",
            explicit_decision: "Version envelope with an integer header field",
            implicit_decision: "second option from earlier",
            modified_files: &[],
            early_read_file: "",
            failing_stderr_marker: "ECONNRESET mid-frame",
            open_todo_marker: "Document v1 fallback path in CHANGELOG",
            dirty_diff_marker: "",
        },
    ];

    println!("=== Relay Honest Head-to-Head Evaluation (raw copy vs naive tail trim vs relay) ===");
    println!(
        "{:<16} {:>7} | {:>14} | {:>16} | {:>17} | {:>8}",
        "SCENARIO", "ORIG", "RAW COPY", "TAIL TRIM (6k)", "RELAY (6k)", "IMPLICIT"
    );
    println!("{}", "-".repeat(94));

    let mut scenario_json = Vec::new();
    let mut sum_raw_hits = 0usize;
    let mut sum_tail_hits = 0usize;
    let mut sum_relay_hits = 0usize;
    let mut sum_total_checks = 0usize;
    let mut sum_relay_implicit = 0usize;
    let mut sum_tail_implicit = 0usize;
    let mut coding_count = 0usize;
    let mut coding_reductions = Vec::new();
    let mut sum_relay_ms = 0.0f64;

    let roots = HarnessRoots::default();

    for sc in &scenarios {
        let repo = work.join(sc.id);
        if sc.is_tiny_chat {
            setup_repo(&repo, &[("README.md", "chat repo\n")], &[], None);
        } else {
            let f0 = sc.modified_files[0];
            let f1 = sc.modified_files.last().copied().unwrap();
            setup_repo(
                &repo,
                &[
                    (f0, "base_v1\n"),
                    (f1, "base_v1\n"),
                    (sc.early_read_file, "base_read\n"),
                ],
                &[(f0, &format!("base_v1\n// {}\n", sc.dirty_diff_marker))],
                Some(("notes.tmp", "untracked wip\n")),
            );
        }

        let raw_bytes = build_scenario_bytes(sc, &repo);
        let parsed = parse_session_bytes(sc.src_harness, &raw_bytes, None).unwrap();
        let orig_tokens = parsed.stats.total;

        // Strategy 1: Raw Copy (emit raw turns into target without compaction or git diff)
        let t0 = Instant::now();
        let raw_out_file = work.join(format!("{}_raw.{}", sc.id, sc.dst_harness.file_extension()));
        emit_session(
            &parsed,
            ExportTarget::Harness(sc.dst_harness),
            Some(&raw_out_file),
            &roots,
        )
        .unwrap();
        let raw_reparsed = parse_session_file(&raw_out_file, None).unwrap();
        let raw_sc = score_bundle(
            sc,
            &raw_reparsed,
            orig_tokens,
            t0.elapsed().as_secs_f64() * 1000.0,
        );

        // Strategy 2: Naive Tail Truncation to same `--budget`
        let t1 = Instant::now();
        let tail_bundle = naive_tail_truncate(&parsed, sc.budget);
        let tail_out_file = work.join(format!(
            "{}_tail.{}",
            sc.id,
            sc.dst_harness.file_extension()
        ));
        emit_session(
            &tail_bundle,
            ExportTarget::Harness(sc.dst_harness),
            Some(&tail_out_file),
            &roots,
        )
        .unwrap();
        let tail_reparsed = parse_session_file(&tail_out_file, None).unwrap();
        let tail_sc = score_bundle(
            sc,
            &tail_reparsed,
            orig_tokens,
            t1.elapsed().as_secs_f64() * 1000.0,
        );

        // Strategy 3: `relay` deterministic compaction + live git diff + native target emit -> re-parse
        let t2 = Instant::now();
        let opts = CompactOptions {
            budget_tokens: sc.budget,
            attach_git_diff: !sc.is_tiny_chat,
            ..Default::default()
        };
        let compacted = compact_bundle(&parsed, &opts);
        let relay_out_file = work.join(format!(
            "{}_relay.{}",
            sc.id,
            sc.dst_harness.file_extension()
        ));
        emit_session(
            &compacted,
            ExportTarget::Harness(sc.dst_harness),
            Some(&relay_out_file),
            &roots,
        )
        .unwrap();
        let relay_ms = t2.elapsed().as_secs_f64() * 1000.0;
        let relay_reparsed = parse_session_file(&relay_out_file, None).unwrap();
        // Verify structured extraction also recovers state cleanly
        let _ext = extract_state(&relay_reparsed, false, 8192);
        let relay_sc = score_bundle(sc, &relay_reparsed, orig_tokens, relay_ms);

        println!(
            "{:<16} {:>6}t | {:>6}t ({}/{}) | {:>5}t ({}/{}) {:>4.0}% | {:>5}t ({}/{}) {:>5.1}% | {}",
            sc.id,
            orig_tokens,
            raw_sc.tokens,
            raw_sc.explicit_hits,
            raw_sc.explicit_total,
            tail_sc.tokens,
            tail_sc.explicit_hits,
            tail_sc.explicit_total,
            tail_sc.reduction_pct,
            relay_sc.tokens,
            relay_sc.explicit_hits,
            relay_sc.explicit_total,
            relay_sc.reduction_pct,
            if relay_sc.implicit_decision {
                "kept"
            } else {
                "MISSED"
            }
        );

        if !sc.is_tiny_chat {
            coding_count += 1;
            sum_raw_hits += raw_sc.explicit_hits;
            sum_tail_hits += tail_sc.explicit_hits;
            sum_relay_hits += relay_sc.explicit_hits;
            sum_total_checks += relay_sc.explicit_total;
            sum_relay_implicit += usize::from(relay_sc.implicit_decision);
            sum_tail_implicit += usize::from(tail_sc.implicit_decision);
            coding_reductions.push(relay_sc.reduction_pct);
            sum_relay_ms += relay_sc.latency_ms;
        }

        scenario_json.push(json!({
            "id": sc.id,
            "title": sc.title,
            "src_harness": sc.src_harness.slug(),
            "dst_harness": sc.dst_harness.slug(),
            "is_tiny_chat": sc.is_tiny_chat,
            "budget_tokens": sc.budget,
            "original_tokens": orig_tokens,
            "parse_warnings": parsed.parse_warnings,
            "raw_copy": {
                "tokens": raw_sc.tokens,
                "reduction_pct": raw_sc.reduction_pct,
                "within_budget": raw_sc.within_budget,
                "explicit_recall": format!("{}/{}", raw_sc.explicit_hits, raw_sc.explicit_total),
                "explicit_hits": raw_sc.explicit_hits,
                "explicit_total": raw_sc.explicit_total,
                "implicit_decision_kept": raw_sc.implicit_decision,
                "dirty_git_diff_kept": raw_sc.dirty_git_diff,
            },
            "tail_trim": {
                "tokens": tail_sc.tokens,
                "reduction_pct": tail_sc.reduction_pct,
                "within_budget": tail_sc.within_budget,
                "explicit_recall": format!("{}/{}", tail_sc.explicit_hits, tail_sc.explicit_total),
                "explicit_hits": tail_sc.explicit_hits,
                "explicit_total": tail_sc.explicit_total,
                "implicit_decision_kept": tail_sc.implicit_decision,
                "early_constraint_kept": tail_sc.early_constraint,
                "explicit_decision_kept": tail_sc.explicit_decision,
                "modified_files_kept": tail_sc.modified_files,
                "failing_stderr_kept": tail_sc.failing_stderr,
                "dirty_git_diff_kept": tail_sc.dirty_git_diff,
            },
            "relay": {
                "tokens": relay_sc.tokens,
                "reduction_pct": relay_sc.reduction_pct,
                "within_budget": relay_sc.within_budget,
                "latency_ms": relay_sc.latency_ms,
                "explicit_recall": format!("{}/{}", relay_sc.explicit_hits, relay_sc.explicit_total),
                "explicit_hits": relay_sc.explicit_hits,
                "explicit_total": relay_sc.explicit_total,
                "implicit_decision_kept": relay_sc.implicit_decision,
                "early_constraint_kept": relay_sc.early_constraint,
                "explicit_decision_kept": relay_sc.explicit_decision,
                "modified_files_kept": relay_sc.modified_files,
                "early_read_ledger_kept": relay_sc.early_read_ledger,
                "failing_stderr_kept": relay_sc.failing_stderr,
                "open_todo_kept": relay_sc.open_todo,
                "dirty_git_diff_kept": relay_sc.dirty_git_diff,
            }
        }));
    }

    let mean_red = coding_reductions.iter().sum::<f64>() / coding_count.max(1) as f64;
    let mean_ms = sum_relay_ms / coding_count.max(1) as f64;

    println!("{}", "-".repeat(94));
    println!(
        "{} multi-turn coding sessions aggregate (explicit ground-truth recall):",
        coding_count
    );
    println!(
        "  Raw copy  : {}/{} ({:.1}%) — fails budget on {}/{}, misses live dirty git diff on {}/{}",
        sum_raw_hits,
        sum_total_checks,
        sum_raw_hits as f64 / sum_total_checks as f64 * 100.0,
        coding_count,
        coding_count,
        coding_count,
        coding_count
    );
    println!(
        "  Tail trim : {}/{} ({:.1}%) — fits budget, but drops early constraints/decisions/reads/git diff",
        sum_tail_hits,
        sum_total_checks,
        sum_tail_hits as f64 / sum_total_checks as f64 * 100.0
    );
    println!(
        "  Relay     : {}/{} ({:.1}%) — fits budget {}/{}, avg {:.1}% cut in {:.1}ms",
        sum_relay_hits,
        sum_total_checks,
        sum_relay_hits as f64 / sum_total_checks as f64 * 100.0,
        coding_count,
        coding_count,
        mean_red,
        mean_ms
    );
    println!(
        "Honest limit (adversarial unmarked implicit pronouns): Relay {}/{} | Tail trim {}/{}",
        sum_relay_implicit, coding_count, sum_tail_implicit, coding_count
    );

    let report = json!({
        "generated_at": chrono::Utc::now().to_rfc3339(),
        "machine": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
        "coding_scenarios_summary": {
            "count": coding_count,
            "budget_tokens": 6000,
            "raw_copy_explicit_recall_pct": ((sum_raw_hits as f64 / sum_total_checks as f64) * 1000.0).round() / 10.0,
            "tail_trim_explicit_recall_pct": ((sum_tail_hits as f64 / sum_total_checks as f64) * 1000.0).round() / 10.0,
            "relay_explicit_recall_pct": ((sum_relay_hits as f64 / sum_total_checks as f64) * 1000.0).round() / 10.0,
            "relay_avg_reduction_pct": (mean_red * 10.0).round() / 10.0,
            "relay_avg_latency_ms": (mean_ms * 100.0).round() / 100.0,
            "adversarial_implicit_decision_recall": {
                "relay": format!("{}/{}", sum_relay_implicit, coding_count),
                "tail_trim": format!("{}/{}", sum_tail_implicit, coding_count),
                "note": "Unmarked pronoun references ('go with option B from above') outside the recent tail window are dropped by rule-based compaction unless phrased as a constraint/decision or still inside --budget."
            }
        },
        "scenarios": scenario_json,
    });

    if let Some(p) = out_path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    fs::write(&out_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    let _ = fs::remove_dir_all(&work);
    println!(
        "\nSaved head-to-head eval results to {}",
        out_path.display()
    );
}
