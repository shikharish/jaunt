mod common;

use common::generate_synthetic_session;
use jaunt::compact::{CompactOptions, compact_bundle, extract_state};
use jaunt::fork::{ForkOptions, apply_winner, cleanup_forks, compare_fork, create_fork};
use jaunt::ir::Harness;
use jaunt::parsers::{HarnessRoots, parse_session_bytes};
use std::fs;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git command failed to spawn");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn setup_dirty_git_repo() -> TempDir {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["config", "user.email", "dev@example.com"]);
    git(root, &["config", "user.name", "Jaunt Test"]);

    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("assets")).unwrap();
    fs::create_dir_all(root.join("tests")).unwrap();

    fs::write(
        root.join("src/router.rs"),
        "line1: base\nline2: old_mutex\nline3: end\n",
    )
    .unwrap();
    fs::write(
        root.join("src/server.rs"),
        "pub fn port() -> u16 { 8080 }\n",
    )
    .unwrap();
    fs::write(
        root.join("assets/logo.bin"),
        [0x89, 0x50, 0x4e, 0x47, 0x00, 0x01, 0x02],
    )
    .unwrap();
    fs::write(
        root.join("tests/check.sh"),
        "#!/bin/sh\ngrep -q 'FIXED_LOCKFREE' src/router.rs && test -f src/new_helper.rs\n",
    )
    .unwrap();

    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "initial commit"]);

    // Now create a realistic DIRTY checkpoint:
    // 1. Staged change to src/router.rs
    fs::write(
        root.join("src/router.rs"),
        "line1: staged_header\nline2: old_mutex\nline3: end\n",
    )
    .unwrap();
    git(root, &["add", "src/router.rs"]);

    // 2. Overlapping UNSTAGED change to the SAME file src/router.rs!
    fs::write(
        root.join("src/router.rs"),
        "line1: staged_header\nline2: wip_arcswap_buggy\nline3: end\n",
    )
    .unwrap();

    // 3. Binary file modification (unstaged, contains NUL bytes)
    fs::write(
        root.join("assets/logo.bin"),
        [0x89, 0x50, 0x4e, 0x47, 0x00, 0xFF, 0xFE, 0x42],
    )
    .unwrap();

    // 4. Nested untracked text file + untracked binary file
    fs::create_dir_all(root.join("docs/wip")).unwrap();
    fs::write(
        root.join("docs/wip/notes.txt"),
        "untracked architectural notes\n",
    )
    .unwrap();
    fs::write(
        root.join("assets/untracked.bin"),
        [0x00, 0xDE, 0xAD, 0xBE, 0xEF],
    )
    .unwrap();

    tmp
}

#[test]
fn dirty_worktree_fork_compare_apply_cleanup_end_to_end() {
    let repo = setup_dirty_git_repo();
    let root = repo.path();

    // Isolated harness output stores inside temp dir so we never touch user's real ~/.claude or ~/.codex
    let fake_home = TempDir::new().unwrap();
    let roots = HarnessRoots {
        claude_projects_dir: Some(fake_home.path().join("claude")),
        codex_sessions_dir: Some(fake_home.path().join("codex")),
        pi_sessions_dir: Some(fake_home.path().join("pi")),
        opencode_storage_dir: Some(fake_home.path().join("opencode")),
        agy_brain_dir: Some(fake_home.path().join("agy")),
    };

    let raw_bytes = generate_synthetic_session(Harness::ClaudeCode, root);
    let source_bundle = parse_session_bytes(Harness::ClaudeCode, &raw_bytes, None).unwrap();

    // Also verify git_diff attachment works cleanly with binary diffs!
    let c_opts = CompactOptions {
        attach_git_diff: true,
        budget_tokens: 5_000,
        ..Default::default()
    };
    let compacted = compact_bundle(&source_bundle, &c_opts);
    let snap = compacted
        .state
        .git_snapshot
        .as_ref()
        .expect("git snapshot missing");
    assert!(snap.is_dirty);
    assert!(snap.binary_files.iter().any(|b| b.contains("logo.bin")));
    assert!(snap.diff_hunks.contains("wip_arcswap_buggy"));

    // 1. Run `jaunt fork claude codex` carrying dirty staged + unstaged + binary + untracked files
    let fork_opts = ForkOptions {
        harness_a: Harness::ClaudeCode,
        harness_b: Harness::Codex,
        budget_tokens: 5_000,
        worktree_root: None,
    };
    let manifest = create_fork(root, Some(&source_bundle), &fork_opts, &roots).unwrap();
    assert!(manifest.dirty_checkpoint);
    assert!(manifest.carried_staged_bytes > 0);
    assert!(manifest.carried_unstaged_bytes > 0);
    assert_eq!(manifest.carried_untracked_files.len(), 2);

    // Primary repo git status must NOT show `.jaunt` as untracked
    let primary_status = git(root, &["status", "--porcelain"]);
    assert!(
        !primary_status.contains(".jaunt"),
        ".jaunt leaked into primary git status:\n{}",
        primary_status
    );

    // Verify BOTH worktrees carry the exact dirty staged+unstaged+binary+untracked checkpoint
    for slot in [&manifest.slot_a, &manifest.slot_b] {
        let wt = &slot.worktree_path;
        assert_eq!(
            fs::read_to_string(wt.join("src/router.rs")).unwrap(),
            "line1: staged_header\nline2: wip_arcswap_buggy\nline3: end\n"
        );
        // Check that index (staged) change was ALSO preserved in the worktree!
        let cached_diff = git(wt, &["diff", "--cached"]);
        assert!(
            cached_diff.contains("staged_header"),
            "staged edit not preserved in {}",
            slot.label
        );
        // Binary edit exact match
        assert_eq!(
            fs::read(wt.join("assets/logo.bin")).unwrap(),
            vec![0x89, 0x50, 0x4e, 0x47, 0x00, 0xFF, 0xFE, 0x42]
        );
        // Untracked files exact match
        assert_eq!(
            fs::read_to_string(wt.join("docs/wip/notes.txt")).unwrap(),
            "untracked architectural notes\n"
        );
        assert_eq!(
            fs::read(wt.join("assets/untracked.bin")).unwrap(),
            vec![0x00, 0xDE, 0xAD, 0xBE, 0xEF]
        );
        // Native session file and handoff prompt exist
        assert!(slot.emit.output_path.exists());
        assert!(slot.handoff_path.exists());
        assert!(wt.join(".jaunt-handoff.md").exists());
    }

    // 2. Simulate model race:
    // Slot A (Claude Code) fixes the bug cleanly + adds src/new_helper.rs -> passes tests
    fs::write(
        manifest.slot_a.worktree_path.join("src/router.rs"),
        "line1: staged_header\nline2: FIXED_LOCKFREE\nline3: end\n",
    )
    .unwrap();
    fs::write(
        manifest.slot_a.worktree_path.join("src/new_helper.rs"),
        "pub fn fast_lookup() -> bool { true }\n",
    )
    .unwrap();

    // Slot B (Codex) tries another edit that still fails check.sh
    fs::write(
        manifest.slot_b.worktree_path.join("src/router.rs"),
        "line1: staged_header\nline2: STILL_BROKEN\nline3: end\n",
    )
    .unwrap();

    // 3. Run `jaunt compare --test-cmd "sh tests/check.sh"`
    let cmp = compare_fork(root, Some(&manifest.fork_id), Some("sh tests/check.sh")).unwrap();
    assert!(cmp.slot_a.test_result.as_ref().unwrap().passed);
    assert!(!cmp.slot_b.test_result.as_ref().unwrap().passed);
    assert_eq!(cmp.recommended_winner.as_deref(), Some("claude_code"));
    assert!(
        cmp.slot_a
            .files_touched_since_checkpoint
            .contains(&"src/router.rs".to_string())
    );
    assert!(
        cmp.slot_a
            .files_touched_since_checkpoint
            .contains(&"src/new_helper.rs".to_string())
    );
    // Untouched dirty file `assets/logo.bin` should NOT be reported as touched since checkpoint!
    assert!(
        !cmp.slot_a
            .files_touched_since_checkpoint
            .contains(&"assets/logo.bin".to_string())
    );

    // 4. Apply winner back into primary working tree atomically!
    let applied = apply_winner(root, Some(&manifest.fork_id), "claude_code").unwrap();
    assert_eq!(applied.winner_label, "claude_code");
    assert!(applied.applied_diff_bytes > 0);

    // Primary repo now has the winning fix + new file + still has binary & untracked baseline intact!
    assert_eq!(
        fs::read_to_string(root.join("src/router.rs")).unwrap(),
        "line1: staged_header\nline2: FIXED_LOCKFREE\nline3: end\n"
    );
    assert!(root.join("src/new_helper.rs").exists());
    assert_eq!(
        fs::read(root.join("assets/logo.bin")).unwrap(),
        vec![0x89, 0x50, 0x4e, 0x47, 0x00, 0xFF, 0xFE, 0x42]
    );
    let check_status = Command::new("sh")
        .arg("tests/check.sh")
        .current_dir(root)
        .status()
        .unwrap();
    assert!(
        check_status.success(),
        "primary repo tests should pass after --apply!"
    );

    // 5. Clean up fork worktrees & branches
    let clean = cleanup_forks(root, Some(&manifest.fork_id), false).unwrap();
    assert_eq!(clean.removed_worktrees, 2);
    assert_eq!(clean.removed_branches, 2);
    assert!(!manifest.slot_a.worktree_path.exists());
    assert!(!manifest.slot_b.worktree_path.exists());
}

#[test]
fn cli_binary_smoke_tests_all_commands() {
    let bin = env!("CARGO_BIN_EXE_jaunt");
    let repo = setup_dirty_git_repo();
    let root = repo.path();
    let fake_home = TempDir::new().unwrap();

    // Put a synthetic Claude Code session into fake claude store
    let src_session = fake_home.path().join("session.jsonl");
    fs::write(
        &src_session,
        generate_synthetic_session(Harness::ClaudeCode, root),
    )
    .unwrap();

    let run_cli = |args: &[&str]| -> std::process::Output {
        Command::new(bin)
            .args(args)
            .current_dir(root)
            .env("JAUNT_CLAUDE_DIR", fake_home.path().join("claude"))
            .env("JAUNT_CODEX_DIR", fake_home.path().join("codex"))
            .env("JAUNT_PI_DIR", fake_home.path().join("pi"))
            .env("JAUNT_OPENCODE_DIR", fake_home.path().join("opencode"))
            .env("JAUNT_AGY_DIR", fake_home.path().join("agy"))
            .env("NO_COLOR", "1")
            .output()
            .expect("failed to execute jaunt binary")
    };

    // 1. jaunt doctor & alias `jaunt doctors`
    let doc = run_cli(&["doctors", "--json"]);
    assert!(
        doc.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&doc.stderr)
    );
    let doc_json: serde_json::Value = serde_json::from_slice(&doc.stdout).unwrap();
    assert_eq!(doc_json.as_array().unwrap().len(), 5);

    // 2. jaunt inspect & alias `jaunt stats`
    let insp = run_cli(&["stats", src_session.to_str().unwrap(), "--json"]);
    assert!(
        insp.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&insp.stderr)
    );
    let insp_json: serde_json::Value = serde_json::from_slice(&insp.stdout).unwrap();
    assert!(insp_json["stats"]["total"].as_u64().unwrap() > 5000);

    // 3. jaunt watch --once --json
    let w = run_cli(&["watch", src_session.to_str().unwrap(), "--once", "--json"]);
    assert!(
        w.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&w.stderr)
    );
    let w_json: serde_json::Value = serde_json::from_slice(&w.stdout).unwrap();
    assert_eq!(w_json["harness"], "claude_code");

    // 4. jaunt to codex --json
    let tp = run_cli(&[
        "to",
        "codex",
        "--from",
        src_session.to_str().unwrap(),
        "--budget",
        "4000",
        "--json",
    ]);
    assert!(
        tp.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&tp.stderr)
    );
    let tp_json: serde_json::Value = serde_json::from_slice(&tp.stdout).unwrap();
    assert_eq!(tp_json["target"], "codex");
    assert!(tp_json["compaction"]["reduction_pct"].as_f64().unwrap() >= 75.0);

    // 5. jaunt list --json should now discover the newly written Codex session automatically!
    let lst = run_cli(&["list", "--all", "--json"]);
    assert!(
        lst.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&lst.stderr)
    );
    let lst_json: serde_json::Value = serde_json::from_slice(&lst.stdout).unwrap();
    let sessions = lst_json.as_array().unwrap();
    assert!(!sessions.is_empty());

    // 5b. Passing a session ID prefix via `--from` resolves automatically, and `--out -` writes to stdout!
    let sid = sessions[0]["session_id"].as_str().unwrap();
    let sid_prefix = &sid[..8.min(sid.len())];
    let md_stdout = run_cli(&["to", "md", "--from", sid_prefix, "--out", "-"]);
    assert!(
        md_stdout.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&md_stdout.stderr)
    );
    let md_text = String::from_utf8_lossy(&md_stdout.stdout);
    assert!(md_text.starts_with("# [JAUNT HANDOFF]"));
    assert!(!md_text.contains("JAUNT HANDOFF  "));

    // 5c. Default `jaunt to md` inside a git repo keeps `.jaunt/` excluded from `git status`.
    let md_default = run_cli(&["to", "md", "--from", src_session.to_str().unwrap()]);
    assert!(
        md_default.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&md_default.stderr)
    );
    let st_after_md = git(root, &["status", "--porcelain"]);
    assert!(
        !st_after_md.contains(".jaunt"),
        ".jaunt leaked into git status after `jaunt to md`:\n{}",
        st_after_md
    );

    // 5d. `jaunt list` in an unrelated folder does not silently dump other repos' sessions.
    let other_dir = TempDir::new().unwrap();
    let empty_list = Command::new(bin)
        .args([
            "list",
            "--repo",
            other_dir.path().to_str().unwrap(),
            "--json",
        ])
        .current_dir(other_dir.path())
        .env("JAUNT_CLAUDE_DIR", fake_home.path().join("claude"))
        .env("JAUNT_CODEX_DIR", fake_home.path().join("codex"))
        .env("JAUNT_PI_DIR", fake_home.path().join("pi"))
        .env("JAUNT_OPENCODE_DIR", fake_home.path().join("opencode"))
        .env("JAUNT_AGY_DIR", fake_home.path().join("agy"))
        .output()
        .unwrap();
    assert!(empty_list.status.success());
    let empty_json: serde_json::Value = serde_json::from_slice(&empty_list.stdout).unwrap();
    assert!(empty_json.as_array().unwrap().is_empty());

    // 6. jaunt fork pi agy --json -> compare (--apply auto) -> cleanup via CLI
    let fk = run_cli(&[
        "fork",
        "pi",
        "agy",
        "--from",
        src_session.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        fk.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&fk.stderr)
    );
    let fk_json: serde_json::Value = serde_json::from_slice(&fk.stdout).unwrap();
    let fork_id = fk_json["fork_id"].as_str().unwrap();

    // Edit slot A so it passes check.sh, then test `--apply auto --cleanup`
    let wt_a = Path::new(fk_json["slot_a"]["worktree_path"].as_str().unwrap());
    fs::write(
        wt_a.join("src/router.rs"),
        "line1: staged_header\nline2: FIXED_LOCKFREE\nline3: end\n",
    )
    .unwrap();
    fs::write(
        wt_a.join("src/new_helper.rs"),
        "pub fn fast_lookup() -> bool { true }\n",
    )
    .unwrap();

    let cmp = run_cli(&[
        "compare",
        fork_id,
        "--test-cmd",
        "sh tests/check.sh",
        "--apply",
        "auto",
        "--cleanup",
        "--json",
    ]);
    assert!(
        cmp.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cmp.stderr)
    );
    let cmp_json: serde_json::Value = serde_json::from_slice(&cmp.stdout).unwrap();
    assert_eq!(cmp_json["applied"]["winner_label"], "pi");
    assert!(root.join("src/new_helper.rs").exists());

    let cln = run_cli(&["cleanup", "--all", "--json"]);
    assert!(
        cln.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&cln.stderr)
    );
    let cln_json: serde_json::Value = serde_json::from_slice(&cln.stdout).unwrap();
    assert_eq!(cln_json["removed_worktrees"], 0);

    // Also test state extraction sanity directly
    let parsed_codex = jaunt::parsers::parse_session_file(
        Path::new(tp_json["emit"]["output_path"].as_str().unwrap()),
        None,
    )
    .unwrap();
    let st = extract_state(&parsed_codex, false, 8192);
    assert!(st.git_snapshot.is_some());

    // 7. Missing binary graceful fallback with --launch (PATH stripped so binary is guaranteed absent)
    let fallback = Command::new(bin)
        .args([
            "to",
            "codex",
            "--from",
            src_session.to_str().unwrap(),
            "--launch",
            "--out",
            fake_home
                .path()
                .join("fallback-codex.jsonl")
                .to_str()
                .unwrap(),
        ])
        .current_dir(root)
        .env("PATH", "/nonexistent")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(
        fallback.status.success(),
        "missing harness with --launch should fall back gracefully: {}",
        String::from_utf8_lossy(&fallback.stderr)
    );
    assert!(fake_home.path().join("fallback-codex.jsonl").exists());
}

#[test]
fn same_harness_fork_and_head_drift_safety_guard() {
    let repo = setup_dirty_git_repo();
    let root = repo.path();
    let fake_home = TempDir::new().unwrap();
    let roots = HarnessRoots {
        codex_sessions_dir: Some(fake_home.path().join("codex")),
        ..Default::default()
    };

    // Fork two instances of the SAME harness (codex vs codex)
    let opts = ForkOptions {
        harness_a: Harness::Codex,
        harness_b: Harness::Codex,
        budget_tokens: 4_000,
        worktree_root: None,
    };
    let manifest = create_fork(root, None, &opts, &roots).unwrap();
    assert_eq!(manifest.slot_a.label, "codex-a");
    assert_eq!(manifest.slot_b.label, "codex-b");
    assert_ne!(manifest.slot_a.branch, manifest.slot_b.branch);

    // Move primary HEAD after fork -> apply_winner MUST refuse safely rather than clobbering commits!
    fs::write(root.join("extra_commit.txt"), "new commit on primary\n").unwrap();
    git(root, &["add", "extra_commit.txt"]);
    git(root, &["commit", "-q", "-m", "primary moved forward"]);

    let err = apply_winner(root, Some(&manifest.fork_id), "a").unwrap_err();
    assert!(
        err.to_string().contains("HEAD moved"),
        "expected HEAD drift safety error, got: {err}"
    );

    cleanup_forks(root, Some(&manifest.fork_id), false).unwrap();
}

#[test]
fn fork_apply_aliases_ambiguity_post_fork_drift_and_branch_commits() {
    let repo = setup_dirty_git_repo();
    let root = repo.path();
    let fake_home = TempDir::new().unwrap();
    let roots = HarnessRoots {
        claude_projects_dir: Some(fake_home.path().join("claude")),
        codex_sessions_dir: Some(fake_home.path().join("codex")),
        ..Default::default()
    };

    // 1. `jaunt fork claude codex` -> commit inside Claude slot -> compare sees commit -> `--apply claude` alias works!
    let manifest = create_fork(
        root,
        None,
        &ForkOptions {
            harness_a: Harness::ClaudeCode,
            harness_b: Harness::Codex,
            budget_tokens: 4_000,
            worktree_root: None,
        },
        &roots,
    )
    .unwrap();

    // Make a COMMIT on slot A's fork branch (previously missed by `git diff HEAD`)
    fs::write(
        manifest.slot_a.worktree_path.join("src/router.rs"),
        "line1: staged_header\nline2: FIXED_LOCKFREE\nline3: end\n",
    )
    .unwrap();
    fs::write(
        manifest.slot_a.worktree_path.join("src/new_helper.rs"),
        "pub fn committed_fix() -> bool { true }\n",
    )
    .unwrap();
    git(
        &manifest.slot_a.worktree_path,
        &["add", "src/router.rs", "src/new_helper.rs"],
    );
    git(
        &manifest.slot_a.worktree_path,
        &["commit", "-q", "-m", "agent committed fix"],
    );

    let cmp = compare_fork(root, Some(&manifest.fork_id), Some("sh tests/check.sh")).unwrap();
    assert!(cmp.slot_a.test_result.as_ref().unwrap().passed);
    assert!(
        cmp.slot_a.lines_added > 0,
        "compare must measure committed edits against base_head"
    );
    assert!(
        cmp.slot_a
            .files_touched_since_checkpoint
            .contains(&"src/new_helper.rs".to_string()),
        "committed file must appear in files_touched_since_checkpoint"
    );

    // 2. Post-fork working-tree edit on primary repo -> apply_winner MUST refuse safely!
    fs::write(
        root.join("src/server.rs"),
        "pub fn port() -> u16 { 9999 }\n",
    )
    .unwrap();
    let drift_err = apply_winner(root, Some(&manifest.fork_id), "claude").unwrap_err();
    assert!(
        drift_err.to_string().contains("changed since fork"),
        "expected post-fork working-tree drift error, got: {drift_err}"
    );
    // Restore primary file to fork-time state -> `--apply claude` CLI alias succeeds!
    fs::write(
        root.join("src/server.rs"),
        "pub fn port() -> u16 { 8080 }\n",
    )
    .unwrap();
    let applied = apply_winner(root, Some(&manifest.fork_id), "claude").unwrap();
    assert_eq!(applied.winner_label, "claude_code");
    assert!(
        fs::read_to_string(root.join("src/router.rs"))
            .unwrap()
            .contains("FIXED_LOCKFREE")
    );
    assert!(root.join("src/new_helper.rs").exists());
    cleanup_forks(root, Some(&manifest.fork_id), false).unwrap();

    // 3. Same-harness fork (`codex codex`) rejects ambiguous selector `"codex"`
    let same = create_fork(
        root,
        None,
        &ForkOptions {
            harness_a: Harness::Codex,
            harness_b: Harness::Codex,
            budget_tokens: 4_000,
            worktree_root: None,
        },
        &roots,
    )
    .unwrap();
    let ambig = apply_winner(root, Some(&same.fork_id), "codex").unwrap_err();
    assert!(
        ambig.to_string().contains("ambiguous"),
        "expected ambiguity error, got: {ambig}"
    );
    // Path traversal fork_id must also be rejected
    assert!(compare_fork(root, Some("../escape"), None).is_err());
    cleanup_forks(root, Some(&same.fork_id), false).unwrap();
}

#[test]
fn cli_flag_validation_and_bare_out_paths() {
    let bin = env!("CARGO_BIN_EXE_jaunt");
    let tmp = TempDir::new().unwrap();
    let src = tmp.path().join("src.jsonl");
    fs::write(
        &src,
        generate_synthetic_session(Harness::ClaudeCode, tmp.path()),
    )
    .unwrap();

    let run = |args: &[&str]| {
        Command::new(bin)
            .args(args)
            .current_dir(tmp.path())
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    };

    // Invalid flag combinations must fail cleanly with non-zero exit
    assert!(
        !run(&[
            "to",
            "codex",
            "--from",
            src.to_str().unwrap(),
            "--launch",
            "--json"
        ])
        .status
        .success()
    );
    assert!(
        !run(&[
            "to",
            "codex",
            "--from",
            src.to_str().unwrap(),
            "--launch",
            "--dry-run"
        ])
        .status
        .success()
    );
    assert!(
        !run(&[
            "to",
            "markdown",
            "--from",
            src.to_str().unwrap(),
            "--launch"
        ])
        .status
        .success()
    );
    assert!(!run(&["list", "--pick", "--json"]).status.success());

    // Bare relative --out filename (empty parent()) works for every target
    for (target, file) in [
        ("claude", "bare-cc.jsonl"),
        ("codex", "bare-cx.jsonl"),
        ("pi", "bare-pi.jsonl"),
        ("opencode", "bare-oc.json"),
        ("agy", "bare-agy.jsonl"),
        ("markdown", "bare.md"),
        ("json", "bare.json"),
    ] {
        let out = run(&["to", target, "--from", src.to_str().unwrap(), "--out", file]);
        assert!(
            out.status.success(),
            "bare --out failed for {target}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(tmp.path().join(file).exists(), "missing bare output {file}");
    }
}
