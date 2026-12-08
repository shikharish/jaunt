use crate::compact::{CompactOptions, compact_bundle, render_handoff_markdown};
use crate::git_state::{git_bytes, git_stdout};
use crate::ir::{ExportTarget, Harness, JauntBundle};
use crate::parsers::{EmitResult, HarnessRoots, emit_session};
use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

#[derive(Debug, Clone)]
pub struct ForkOptions {
    pub harness_a: Harness,
    pub harness_b: Harness,
    pub budget_tokens: usize,
    pub worktree_root: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkSlot {
    pub label: String,
    pub harness: Harness,
    pub branch: String,
    pub worktree_path: PathBuf,
    pub emit: EmitResult,
    pub handoff_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkManifest {
    pub fork_id: String,
    pub created_at: String,
    pub repo_root: PathBuf,
    pub base_head: String,
    pub base_branch: Option<String>,
    pub dirty_checkpoint: bool,
    pub carried_staged_bytes: usize,
    pub carried_unstaged_bytes: usize,
    pub carried_untracked_files: Vec<String>,
    /// File path -> FNV-1a 64-bit hash at fork checkpoint (for exact incremental diff tracking).
    pub baseline_hashes: BTreeMap<String, u64>,
    pub elapsed_ms: u128,
    pub slot_a: ForkSlot,
    pub slot_b: ForkSlot,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TestRunSummary {
    pub command: String,
    pub passed: bool,
    pub exit_code: i32,
    pub duration_ms: u128,
    pub output_tail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileDiffStat {
    pub path: String,
    pub added: usize,
    pub deleted: usize,
    pub is_binary: bool,
    pub changed_since_checkpoint: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlotComparison {
    pub label: String,
    pub harness: Harness,
    pub branch: String,
    pub worktree_path: PathBuf,
    pub files_touched_since_checkpoint: Vec<String>,
    pub total_files_changed_vs_head: usize,
    pub lines_added: usize,
    pub lines_deleted: usize,
    pub file_stats: Vec<FileDiffStat>,
    pub test_result: Option<TestRunSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompareReport {
    pub fork_id: String,
    pub repo_root: PathBuf,
    pub slot_a: SlotComparison,
    pub slot_b: SlotComparison,
    pub recommended_winner: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyReport {
    pub fork_id: String,
    pub winner_label: String,
    pub winner_harness: Harness,
    pub applied_diff_bytes: usize,
    pub copied_untracked: usize,
    pub removed_untracked: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanupReport {
    pub removed_forks: Vec<String>,
    pub removed_worktrees: usize,
    pub removed_branches: usize,
}

/// Atomically create two parallel git worktrees carrying all dirty staged, unstaged, binary,
/// and untracked edits from the current repo, and compile compacted native sessions for both harnesses.
pub fn create_fork(
    repo_dir: &Path,
    source_bundle: Option<&JauntBundle>,
    opts: &ForkOptions,
    roots: &HarnessRoots,
) -> Result<ForkManifest> {
    let start = Instant::now();
    let repo_root = resolve_git_root(repo_dir)?;
    ensure_jaunt_git_exclude(&repo_root)?;

    // Capture HEAD, branch, staged patch, unstaged patch, and untracked files in parallel!
    let (base_head_res, base_branch, staged_patch, unstaged_patch, untracked_raw) =
        std::thread::scope(|s| {
            let h_head = s.spawn(|| git_stdout(&repo_root, &["rev-parse", "HEAD"]));
            let h_branch = s.spawn(|| {
                git_stdout(&repo_root, &["rev-parse", "--abbrev-ref", "HEAD"])
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            });
            let h_staged = s.spawn(|| {
                git_bytes(&repo_root, &["diff", "--cached", "--binary"]).unwrap_or_default()
            });
            let h_unstaged =
                s.spawn(|| git_bytes(&repo_root, &["diff", "--binary"]).unwrap_or_default());
            let h_untracked = s.spawn(|| {
                git_bytes(
                    &repo_root,
                    &["ls-files", "--others", "--exclude-standard", "-z"],
                )
                .unwrap_or_default()
            });
            (
                h_head.join().unwrap(),
                h_branch.join().unwrap(),
                h_staged.join().unwrap(),
                h_unstaged.join().unwrap(),
                h_untracked.join().unwrap(),
            )
        });

    let base_head = base_head_res
        .context("repository must have at least one commit before running `jaunt fork`")?
        .trim()
        .to_string();

    let untracked_files: Vec<String> = untracked_raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .filter(|p| !is_jaunt_internal_path(p))
        .collect();

    let dirty_checkpoint =
        !staged_patch.is_empty() || !unstaged_patch.is_empty() || !untracked_files.is_empty();

    let fork_id = format!(
        "{}-{}",
        Utc::now().format("%Y%m%d-%H%M%S"),
        &uuid::Uuid::new_v4().to_string()[..6]
    );

    let fork_meta_dir = repo_root.join(".jaunt/forks").join(&fork_id);
    fs::create_dir_all(&fork_meta_dir)?;

    // Save raw baseline patches for safety / inspection
    if !staged_patch.is_empty() {
        fs::write(fork_meta_dir.join("baseline-staged.patch"), &staged_patch)?;
    }
    if !unstaged_patch.is_empty() {
        fs::write(
            fork_meta_dir.join("baseline-unstaged.patch"),
            &unstaged_patch,
        )?;
    }

    let wt_base = opts
        .worktree_root
        .clone()
        .unwrap_or_else(|| repo_root.join(".jaunt/worktrees").join(&fork_id));
    fs::create_dir_all(&wt_base)?;

    // Unique labels even when racing two instances of the same harness (e.g., `jaunt fork codex codex`)
    let (label_a, label_b) = if opts.harness_a == opts.harness_b {
        (
            format!("{}-a", opts.harness_a.slug()),
            format!("{}-b", opts.harness_b.slug()),
        )
    } else {
        (
            opts.harness_a.slug().to_string(),
            opts.harness_b.slug().to_string(),
        )
    };

    let branch_a = format!("jaunt/{}/{}", fork_id, label_a);
    let branch_b = format!("jaunt/{}/{}", fork_id, label_b);
    let wt_a = wt_base.join(&label_a);
    let wt_b = wt_base.join(&label_b);

    // Create both git worktrees cleanly (sequential `worktree add` to avoid git index lock races,
    // then apply dirty staged+unstaged patches & untracked copies into BOTH worktrees in parallel!)
    add_git_worktree(&repo_root, &wt_a, &branch_a, &base_head)?;
    if let Err(err) = add_git_worktree(&repo_root, &wt_b, &branch_b, &base_head) {
        let _ = remove_worktree_and_branch(&repo_root, &wt_a, &branch_a);
        return Err(err).context("failed creating second worktree (rolled back first worktree)");
    }

    let (res_a, res_b) = std::thread::scope(|s| {
        let ha = s.spawn(|| {
            apply_dirty_state_to_worktree(
                &repo_root,
                &wt_a,
                &staged_patch,
                &unstaged_patch,
                &untracked_files,
            )
        });
        let hb = s.spawn(|| {
            apply_dirty_state_to_worktree(
                &repo_root,
                &wt_b,
                &staged_patch,
                &unstaged_patch,
                &untracked_files,
            )
        });
        (ha.join().unwrap(), hb.join().unwrap())
    });
    if let Err(err) = res_a.and(res_b) {
        let _ = remove_worktree_and_branch(&repo_root, &wt_a, &branch_a);
        let _ = remove_worktree_and_branch(&repo_root, &wt_b, &branch_b);
        return Err(err).context("failed carrying dirty working tree into worktrees (rolled back)");
    }

    // Snapshot baseline file hashes from worktree A (identical to worktree B at t=0)
    let baseline_hashes = snapshot_dirty_file_hashes(&wt_a)?;

    // Build compacted bundle (or minimal git-state bundle if no prior session existed)
    let base_bundle = match source_bundle {
        Some(raw) => {
            let c_opts = CompactOptions {
                budget_tokens: opts.budget_tokens,
                attach_git_diff: true,
                ..Default::default()
            };
            let mut b = raw.clone();
            if b.cwd.as_os_str().is_empty() {
                b.cwd = repo_root.clone();
            }
            compact_bundle(&b, &c_opts)
        }
        None => {
            let mut synth = JauntBundle::new(
                opts.harness_a,
                format!("fork-{}", fork_id),
                repo_root.clone(),
            );
            synth.git_branch = base_branch.clone();
            let c_opts = CompactOptions {
                budget_tokens: opts.budget_tokens,
                attach_git_diff: true,
                ..Default::default()
            };
            compact_bundle(&synth, &c_opts)
        }
    };

    // Emit native sessions + handoff prompts for both slots with each slot's exact worktree cwd
    let slot_a = emit_slot_session(
        &base_bundle,
        &label_a,
        opts.harness_a,
        &branch_a,
        &wt_a,
        &fork_meta_dir,
        roots,
    )?;
    let slot_b = emit_slot_session(
        &base_bundle,
        &label_b,
        opts.harness_b,
        &branch_b,
        &wt_b,
        &fork_meta_dir,
        roots,
    )?;

    let manifest = ForkManifest {
        fork_id: fork_id.clone(),
        created_at: Utc::now().to_rfc3339(),
        repo_root: repo_root.clone(),
        base_head,
        base_branch,
        dirty_checkpoint,
        carried_staged_bytes: staged_patch.len(),
        carried_unstaged_bytes: unstaged_patch.len(),
        carried_untracked_files: untracked_files,
        baseline_hashes,
        elapsed_ms: start.elapsed().as_millis(),
        slot_a,
        slot_b,
    };

    let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
    fs::write(fork_meta_dir.join("manifest.json"), &manifest_bytes)?;
    fs::write(repo_root.join(".jaunt/forks/latest"), fork_id.as_bytes())?;

    Ok(manifest)
}

fn emit_slot_session(
    base_bundle: &JauntBundle,
    label: &str,
    harness: Harness,
    branch: &str,
    worktree_path: &Path,
    fork_meta_dir: &Path,
    roots: &HarnessRoots,
) -> Result<ForkSlot> {
    let mut slot_bundle = base_bundle.clone();
    slot_bundle.cwd = worktree_path.to_path_buf();
    slot_bundle.git_branch = Some(branch.to_string());

    let handoff_path = fork_meta_dir.join(format!("handoff-{}.md", label));
    let handoff_md = render_handoff_markdown(&slot_bundle, &slot_bundle.state);
    fs::write(&handoff_path, &handoff_md)?;

    // Also place `.jaunt-handoff.md` right inside the worktree (ignored via .git/info/exclude)
    let _ = fs::write(worktree_path.join(".jaunt-handoff.md"), &handoff_md);

    // Emit native session file into harness store (or fork meta dir if harness root not set)
    let emit = emit_session(&slot_bundle, ExportTarget::Harness(harness), None, roots)?;

    Ok(ForkSlot {
        label: label.to_string(),
        harness,
        branch: branch.to_string(),
        worktree_path: worktree_path.to_path_buf(),
        emit,
        handoff_path,
    })
}

fn add_git_worktree(repo_root: &Path, wt_path: &Path, branch: &str, base_head: &str) -> Result<()> {
    let wt_str = wt_path.to_string_lossy();
    let out = Command::new("git")
        .args(["worktree", "add", "-q", "-b", branch, &wt_str, base_head])
        .current_dir(repo_root)
        .output()
        .context("failed to invoke `git worktree add`")?;
    if !out.status.success() {
        bail!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn apply_dirty_state_to_worktree(
    repo_root: &Path,
    wt_path: &Path,
    staged_patch: &[u8],
    unstaged_patch: &[u8],
    untracked_files: &[String],
) -> Result<()> {
    // 1. Apply staged patch to BOTH index and working tree
    if !staged_patch.is_empty() {
        git_apply_stdin(
            wt_path,
            &["apply", "--binary", "--index", "--whitespace=nowarn"],
            staged_patch,
        )
        .context("failed to apply staged dirty edits into worktree")?;
    }

    // 2. Apply unstaged patch to working tree
    if !unstaged_patch.is_empty() {
        git_apply_stdin(
            wt_path,
            &["apply", "--binary", "--whitespace=nowarn"],
            unstaged_patch,
        )
        .context("failed to apply unstaged dirty edits into worktree")?;
    }

    // 3. Copy all untracked non-ignored files byte-for-byte
    for rel in untracked_files {
        let src = repo_root.join(rel);
        if !src.is_file() {
            continue;
        }
        let dst = wt_path.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&src, &dst)
            .with_context(|| format!("failed to copy untracked file '{}' into worktree", rel))?;
    }

    Ok(())
}

fn git_apply_stdin(cwd: &Path, args: &[&str], patch: &[u8]) -> Result<()> {
    let mut child = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("failed to spawn git {:?}", args))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(patch)?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        bail!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Load a fork manifest by ID or `"latest"`.
pub fn load_manifest(repo_dir: &Path, fork_id: Option<&str>) -> Result<ForkManifest> {
    let repo_root = resolve_git_root(repo_dir)?;
    let forks_dir = repo_root.join(".jaunt/forks");
    let resolved_id = match fork_id {
        Some(id) if !id.is_empty() && id != "latest" => id.to_string(),
        _ => {
            let latest_path = forks_dir.join("latest");
            if latest_path.exists() {
                fs::read_to_string(&latest_path)?.trim().to_string()
            } else {
                // Find most recent directory in .jaunt/forks
                let mut dirs: Vec<String> = fs::read_dir(&forks_dir)
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect();
                dirs.sort();
                dirs.pop()
                    .context("no active jaunt forks found in this repository; run `jaunt fork <harnessA> <harnessB>` first")?
            }
        }
    };

    let manifest_path = forks_dir.join(&resolved_id).join("manifest.json");
    let bytes = fs::read(&manifest_path)
        .with_context(|| format!("could not find fork manifest '{}'", manifest_path.display()))?;
    let manifest: ForkManifest = serde_json::from_slice(&bytes)?;
    Ok(manifest)
}

/// Compare both fork worktrees side-by-side (files touched, diff stats, and optional parallel test runs).
pub fn compare_fork(
    repo_dir: &Path,
    fork_id: Option<&str>,
    test_cmd: Option<&str>,
) -> Result<CompareReport> {
    let manifest = load_manifest(repo_dir, fork_id)?;

    let (slot_a, slot_b) = std::thread::scope(|s| {
        let h_a = s.spawn(|| inspect_slot(&manifest.slot_a, &manifest.baseline_hashes, test_cmd));
        let h_b = s.spawn(|| inspect_slot(&manifest.slot_b, &manifest.baseline_hashes, test_cmd));
        let a = h_a
            .join()
            .map_err(|_| anyhow::anyhow!("slot A inspection thread panicked"))?;
        let b = h_b
            .join()
            .map_err(|_| anyhow::anyhow!("slot B inspection thread panicked"))?;
        Ok::<_, anyhow::Error>((a?, b?))
    })?;

    let (recommended_winner, reason) = pick_recommendation(&slot_a, &slot_b);

    Ok(CompareReport {
        fork_id: manifest.fork_id,
        repo_root: manifest.repo_root,
        slot_a,
        slot_b,
        recommended_winner,
        reason,
    })
}

fn inspect_slot(
    slot: &ForkSlot,
    baseline_hashes: &BTreeMap<String, u64>,
    test_cmd: Option<&str>,
) -> Result<SlotComparison> {
    if !slot.worktree_path.exists() {
        bail!(
            "worktree for slot '{}' is missing at '{}'",
            slot.label,
            slot.worktree_path.display()
        );
    }

    let current_hashes = snapshot_dirty_file_hashes(&slot.worktree_path)?;
    let mut touched_since_checkpoint = BTreeSet::new();
    for (p, h) in &current_hashes {
        if baseline_hashes.get(p) != Some(h) {
            touched_since_checkpoint.insert(p.clone());
        }
    }
    for p in baseline_hashes.keys() {
        if !current_hashes.contains_key(p) {
            touched_since_checkpoint.insert(p.clone());
        }
    }

    // Tracked diff stats vs HEAD
    let numstat =
        git_stdout(&slot.worktree_path, &["diff", "HEAD", "--numstat"]).unwrap_or_default();
    let mut file_stats = Vec::new();
    let mut lines_added = 0usize;
    let mut lines_deleted = 0usize;
    let mut seen_paths = BTreeSet::new();

    for line in numstat.lines() {
        let parts: Vec<&str> = line.splitn(3, '\t').collect();
        if parts.len() != 3 {
            continue;
        }
        let path = parts[2].trim().to_string();
        if is_jaunt_internal_path(&path) {
            continue;
        }
        seen_paths.insert(path.clone());
        let is_binary = parts[0] == "-" && parts[1] == "-";
        let added = parts[0].parse::<usize>().unwrap_or(0);
        let deleted = parts[1].parse::<usize>().unwrap_or(0);
        lines_added += added;
        lines_deleted += deleted;
        file_stats.push(FileDiffStat {
            changed_since_checkpoint: touched_since_checkpoint.contains(&path),
            path,
            added,
            deleted,
            is_binary,
        });
    }

    // Also include untracked files created in this worktree
    let untracked_raw = git_bytes(
        &slot.worktree_path,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )
    .unwrap_or_default();
    for entry in untracked_raw.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let path = String::from_utf8_lossy(entry).into_owned();
        if is_jaunt_internal_path(&path) || seen_paths.contains(&path) {
            continue;
        }
        let full = slot.worktree_path.join(&path);
        let (added, is_binary) = match fs::read(&full) {
            Ok(bytes) => {
                if bytes.contains(&0) {
                    (0, true)
                } else {
                    (bytes.iter().filter(|&&b| b == b'\n').count().max(1), false)
                }
            }
            Err(_) => (0, false),
        };
        lines_added += added;
        file_stats.push(FileDiffStat {
            changed_since_checkpoint: touched_since_checkpoint.contains(&path),
            path,
            added,
            deleted: 0,
            is_binary,
        });
    }

    let test_result = if let Some(cmd) = test_cmd {
        Some(run_test_command(&slot.worktree_path, &slot.label, cmd)?)
    } else {
        None
    };

    Ok(SlotComparison {
        label: slot.label.clone(),
        harness: slot.harness,
        branch: slot.branch.clone(),
        worktree_path: slot.worktree_path.clone(),
        files_touched_since_checkpoint: touched_since_checkpoint.into_iter().collect(),
        total_files_changed_vs_head: file_stats.len(),
        lines_added,
        lines_deleted,
        file_stats,
        test_result,
    })
}

fn run_test_command(cwd: &Path, slot_label: &str, cmd: &str) -> Result<TestRunSummary> {
    let start = Instant::now();
    let mut command = Command::new("sh");
    command.args(["-c", cmd]).current_dir(cwd);
    command.env("JAUNT_WORKTREE_SLOT", slot_label);
    // Prevent parallel Cargo test runs across forked worktrees from colliding on a shared CARGO_TARGET_DIR!
    if let Some(shared_target) = std::env::var_os("CARGO_TARGET_DIR") {
        let isolated = PathBuf::from(shared_target).join(format!("jaunt-slot-{}", slot_label));
        command.env("CARGO_TARGET_DIR", isolated);
    }
    let out = command.output().with_context(|| {
        format!(
            "failed to run test command '{}' in '{}'",
            cmd,
            cwd.display()
        )
    })?;
    let duration_ms = start.elapsed().as_millis();
    let exit_code = out.status.code().unwrap_or(-1);
    let passed = out.status.success();

    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stderr.is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(&stderr);
    }
    let lines: Vec<&str> = combined.lines().collect();
    let tail_start = lines.len().saturating_sub(12);
    let output_tail = lines[tail_start..].join("\n");

    Ok(TestRunSummary {
        command: cmd.to_string(),
        passed,
        exit_code,
        duration_ms,
        output_tail,
    })
}

fn pick_recommendation(a: &SlotComparison, b: &SlotComparison) -> (Option<String>, String) {
    match (&a.test_result, &b.test_result) {
        (Some(ta), Some(tb)) => {
            if ta.passed && !tb.passed {
                return (
                    Some(a.label.clone()),
                    format!(
                        "{} passed tests ({}ms) while {} failed (exit {})",
                        a.label, ta.duration_ms, b.label, tb.exit_code
                    ),
                );
            }
            if tb.passed && !ta.passed {
                return (
                    Some(b.label.clone()),
                    format!(
                        "{} passed tests ({}ms) while {} failed (exit {})",
                        b.label, tb.duration_ms, a.label, ta.exit_code
                    ),
                );
            }
            if ta.passed && tb.passed {
                let churn_a = a.lines_added + a.lines_deleted;
                let churn_b = b.lines_added + b.lines_deleted;
                if churn_a < churn_b {
                    return (
                        Some(a.label.clone()),
                        format!(
                            "both passed tests; {} has a tighter diff ({} vs {} lines)",
                            a.label, churn_a, churn_b
                        ),
                    );
                } else if churn_b < churn_a {
                    return (
                        Some(b.label.clone()),
                        format!(
                            "both passed tests; {} has a tighter diff ({} vs {} lines)",
                            b.label, churn_b, churn_a
                        ),
                    );
                }
                return (
                    None,
                    "tie: both passed tests with equal diff size".to_string(),
                );
            }
            (
                None,
                "both candidates failed tests; inspect stderr before applying".to_string(),
            )
        }
        _ => {
            let ca = a.files_touched_since_checkpoint.len();
            let cb = b.files_touched_since_checkpoint.len();
            if ca > 0 && cb == 0 {
                (
                    Some(a.label.clone()),
                    format!("only {} has edits since checkpoint ({} files)", a.label, ca),
                )
            } else if cb > 0 && ca == 0 {
                (
                    Some(b.label.clone()),
                    format!("only {} has edits since checkpoint ({} files)", b.label, cb),
                )
            } else {
                (
                    None,
                    "run `jaunt compare --test-cmd \"<cmd>\"` to score automatically, or `--apply <a|b|auto>` to merge".to_string(),
                )
            }
        }
    }
}

/// Atomically apply the winning fork worktree's changes back into the primary working tree!
pub fn apply_winner(
    repo_dir: &Path,
    fork_id: Option<&str>,
    winner_selector: &str,
) -> Result<ApplyReport> {
    let manifest = load_manifest(repo_dir, fork_id)?;
    let sel = winner_selector.trim().to_ascii_lowercase();

    let winner = if sel == "a"
        || sel == "1"
        || sel == manifest.slot_a.label.to_ascii_lowercase()
        || sel == manifest.slot_a.harness.slug()
    {
        &manifest.slot_a
    } else if sel == "b"
        || sel == "2"
        || sel == manifest.slot_b.label.to_ascii_lowercase()
        || sel == manifest.slot_b.harness.slug()
    {
        &manifest.slot_b
    } else {
        bail!(
            "unknown winner '{}' (expected 'a', 'b', '{}', or '{}')",
            winner_selector,
            manifest.slot_a.label,
            manifest.slot_b.label
        );
    };

    if !winner.worktree_path.exists() {
        bail!(
            "winner worktree '{}' no longer exists",
            winner.worktree_path.display()
        );
    }

    let repo_root = &manifest.repo_root;

    // Verify primary HEAD still matches fork base_head (if user committed elsewhere, fail safely instead of clobbering!)
    let current_head = git_stdout(repo_root, &["rev-parse", "HEAD"])?
        .trim()
        .to_string();
    if current_head != manifest.base_head {
        bail!(
            "primary repo HEAD moved from {} to {} since fork was created; apply manually from branch '{}'",
            &manifest.base_head[..12.min(manifest.base_head.len())],
            &current_head[..12.min(current_head.len())],
            winner.branch
        );
    }

    // 1. Capture winner's full tracked diff against base_head (includes any commits made on winner's branch too!)
    let winner_diff = git_bytes(
        &winner.worktree_path,
        &["diff", &manifest.base_head, "--binary"],
    )?;
    // 2. Capture winner's untracked non-ignored files
    let winner_untracked_raw = git_bytes(
        &winner.worktree_path,
        &["ls-files", "--others", "--exclude-standard", "-z"],
    )
    .unwrap_or_default();
    let winner_untracked: BTreeSet<String> = winner_untracked_raw
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .filter(|p| !is_jaunt_internal_path(p))
        .collect();

    // 3. Backup primary tracked diff before resetting so we can roll back on any apply error
    let backup_staged = git_bytes(repo_root, &["diff", "--cached", "--binary"]).unwrap_or_default();
    let backup_unstaged = git_bytes(repo_root, &["diff", "--binary"]).unwrap_or_default();

    // 4. Reset primary tracked files to base_head, then apply winner_diff atomically
    let _ = git_stdout(repo_root, &["reset", "--mixed", "-q", "HEAD"]);
    let _ = git_stdout(repo_root, &["checkout", "--", "."]);

    if !winner_diff.is_empty()
        && let Err(err) = git_apply_stdin(
            repo_root,
            &["apply", "--binary", "--whitespace=nowarn"],
            &winner_diff,
        )
    {
        // Roll back primary working tree to pre-apply state
        let _ = git_stdout(repo_root, &["checkout", "--", "."]);
        if !backup_staged.is_empty() {
            let _ = git_apply_stdin(
                repo_root,
                &["apply", "--binary", "--index", "--whitespace=nowarn"],
                &backup_staged,
            );
        }
        if !backup_unstaged.is_empty() {
            let _ = git_apply_stdin(
                repo_root,
                &["apply", "--binary", "--whitespace=nowarn"],
                &backup_unstaged,
            );
        }
        return Err(err).context("failed to apply winner patch (primary working tree restored)");
    }

    // 5. Sync untracked files: copy winner's untracked files, remove baseline untracked files deleted by winner
    let mut copied_untracked = 0usize;
    for rel in &winner_untracked {
        let src = winner.worktree_path.join(rel);
        if !src.is_file() {
            continue;
        }
        let dst = repo_root.join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&src, &dst)?;
        copied_untracked += 1;
    }

    let mut removed_untracked = 0usize;
    for old_untracked in &manifest.carried_untracked_files {
        if !winner_untracked.contains(old_untracked) {
            let p = repo_root.join(old_untracked);
            // Only remove if not now tracked by git in primary
            let is_tracked = Command::new("git")
                .args(["ls-files", "--error-unmatch", old_untracked])
                .current_dir(repo_root)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !is_tracked && p.is_file() {
                let _ = fs::remove_file(&p);
                removed_untracked += 1;
            }
        }
    }

    Ok(ApplyReport {
        fork_id: manifest.fork_id,
        winner_label: winner.label.clone(),
        winner_harness: winner.harness,
        applied_diff_bytes: winner_diff.len(),
        copied_untracked,
        removed_untracked,
    })
}

/// Remove one fork (or all forks when `all == true`) along with git worktrees and temporary branches.
pub fn cleanup_forks(repo_dir: &Path, fork_id: Option<&str>, all: bool) -> Result<CleanupReport> {
    let repo_root = resolve_git_root(repo_dir)?;
    let forks_dir = repo_root.join(".jaunt/forks");
    if !forks_dir.exists() {
        return Ok(CleanupReport {
            removed_forks: Vec::new(),
            removed_worktrees: 0,
            removed_branches: 0,
        });
    }

    let target_ids: Vec<String> = if all {
        fs::read_dir(&forks_dir)?
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect()
    } else {
        let m = load_manifest(&repo_root, fork_id)?;
        vec![m.fork_id]
    };

    let mut removed_forks = Vec::new();
    let mut removed_worktrees = 0usize;
    let mut removed_branches = 0usize;

    for id in target_ids {
        let meta_dir = forks_dir.join(&id);
        let manifest_path = meta_dir.join("manifest.json");
        if let Ok(bytes) = fs::read(&manifest_path)
            && let Ok(m) = serde_json::from_slice::<ForkManifest>(&bytes)
        {
            for slot in [&m.slot_a, &m.slot_b] {
                let (wt_rm, br_rm) =
                    remove_worktree_and_branch(&repo_root, &slot.worktree_path, &slot.branch);
                if wt_rm {
                    removed_worktrees += 1;
                }
                if br_rm {
                    removed_branches += 1;
                }
            }
        }
        let wt_group = repo_root.join(".jaunt/worktrees").join(&id);
        if wt_group.exists() {
            let _ = fs::remove_dir_all(&wt_group);
        }
        if meta_dir.exists() {
            let _ = fs::remove_dir_all(&meta_dir);
        }
        removed_forks.push(id);
    }

    let _ = git_stdout(&repo_root, &["worktree", "prune"]);

    // Update/clear latest pointer
    let latest_path = forks_dir.join("latest");
    if latest_path.exists()
        && let Ok(cur) = fs::read_to_string(&latest_path)
        && removed_forks.iter().any(|r| r == cur.trim())
    {
        let _ = fs::remove_file(&latest_path);
    }

    Ok(CleanupReport {
        removed_forks,
        removed_worktrees,
        removed_branches,
    })
}

fn remove_worktree_and_branch(repo_root: &Path, wt_path: &Path, branch: &str) -> (bool, bool) {
    let mut wt_removed = false;
    if wt_path.exists() {
        let wt_str = wt_path.to_string_lossy();
        let ok = Command::new("git")
            .args(["worktree", "remove", "--force", &wt_str])
            .current_dir(repo_root)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok || fs::remove_dir_all(wt_path).is_ok() {
            wt_removed = true;
        }
    }
    let br_removed = Command::new("git")
        .args(["branch", "-D", branch])
        .current_dir(repo_root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    (wt_removed, br_removed)
}

pub fn resolve_git_root(dir: &Path) -> Result<PathBuf> {
    let out = git_stdout(dir, &["rev-parse", "--show-toplevel"])
        .context("not inside a git repository (required for `jaunt fork` / `jaunt compare`)")?;
    Ok(PathBuf::from(out.trim()))
}

pub(crate) fn try_exclude_jaunt_in_repo(dir: &Path) {
    if let Ok(repo_root) = resolve_git_root(dir) {
        let _ = ensure_jaunt_git_exclude(&repo_root);
    }
}

fn ensure_jaunt_git_exclude(repo_root: &Path) -> Result<()> {
    let common_dir_str = git_stdout(repo_root, &["rev-parse", "--git-common-dir"])?;
    let common_dir = PathBuf::from(common_dir_str.trim());
    let abs_common = if common_dir.is_absolute() {
        common_dir
    } else {
        repo_root.join(common_dir)
    };
    let info_dir = abs_common.join("info");
    fs::create_dir_all(&info_dir)?;
    let exclude_path = info_dir.join("exclude");
    let existing = fs::read_to_string(&exclude_path).unwrap_or_default();
    let mut to_append = String::new();
    for pattern in [".jaunt/", ".jaunt-handoff.md"] {
        if !existing.lines().any(|l| l.trim() == pattern) {
            to_append.push_str(pattern);
            to_append.push('\n');
        }
    }
    if !to_append.is_empty() {
        let mut f = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&exclude_path)?;
        if !existing.is_empty() && !existing.ends_with('\n') {
            f.write_all(b"\n")?;
        }
        f.write_all(to_append.as_bytes())?;
    }
    Ok(())
}

fn is_jaunt_internal_path(p: &str) -> bool {
    p == ".jaunt"
        || p.starts_with(".jaunt/")
        || p == ".jaunt-handoff.md"
        || p.ends_with("/.jaunt-handoff.md")
        || p == ".relay"
        || p.starts_with(".relay/")
        || p == ".relay-handoff.md"
        || p.ends_with("/.relay-handoff.md")
}

/// Snapshot FNV-1a hashes of every dirty (modified/staged/untracked) file in a worktree.
fn snapshot_dirty_file_hashes(wt: &Path) -> Result<BTreeMap<String, u64>> {
    let status = git_stdout(wt, &["status", "--porcelain=v1", "-uall"]).unwrap_or_default();
    let mut hashes = BTreeMap::new();
    for line in status.lines() {
        if line.len() < 4 {
            continue;
        }
        let rel = line[3..].trim();
        // Handle rename syntax `old -> new`
        let rel = rel.rsplit(" -> ").next().unwrap_or(rel);
        if is_jaunt_internal_path(rel) {
            continue;
        }
        let full = wt.join(rel);
        let h = if full.is_file() {
            match fs::read(&full) {
                Ok(bytes) => fnv1a_64(&bytes),
                Err(_) => 0,
            }
        } else {
            0 // deleted
        };
        hashes.insert(rel.to_string(), h);
    }
    Ok(hashes)
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}
