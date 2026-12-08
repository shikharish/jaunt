use crate::compact::{CompactOptions, compact_bundle};
use crate::fork::{ForkOptions, apply_winner, cleanup_forks, compare_fork, create_fork};
use crate::ir::{ExportTarget, Harness};
use crate::parsers::{
    HarnessRoots, discover_sessions, emit_session, is_binary_installed, parse_session_file,
};
use crate::ui;
use crate::watch::{WatchOptions, watch_session};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

const EXAMPLES: &str = "\
Examples:
  jaunt doctor                             Check which tools and session folders are found
  jaunt to codex                           Move this repo's newest session to Codex
  jaunt to claude --budget 8000 --launch   Trim to 8k tokens and open Claude Code directly
  jaunt to markdown -o - | pbcopy          Copy a plain markdown handoff to the clipboard
  jaunt fork codex pi                      Create two dirty git worktrees to race two tools
  jaunt compare --test-cmd \"cargo test\" --apply auto --cleanup";

#[derive(Debug, Parser)]
#[command(
    name = "jaunt",
    version,
    about = "Move a coding-agent session between Claude Code, Codex, Pi, OpenCode and Antigravity, cut to a token budget without model calls.",
    long_about = None,
    after_help = EXAMPLES
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Move the current (or given) session to another tool's format, cut to a token budget.
    To {
        /// Target format: claude, codex, pi, opencode, agy, markdown, json
        target: ExportTarget,

        /// Source session file path, session ID (or prefix from `jaunt list`), or `opencode://<id>`
        #[arg(long, short = 'f')]
        from: Option<PathBuf>,

        /// Explicit source harness override (auto-detected if omitted)
        #[arg(long)]
        format: Option<Harness>,

        /// Token budget for the handoff
        #[arg(long, short = 'b', default_value_t = 12_000)]
        budget: usize,

        /// Output file path (use `-` for stdout with `markdown` or `json`)
        #[arg(long, short = 'o')]
        out: Option<PathBuf>,

        /// Repository directory for session discovery and git diff
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Skip attaching the current working tree `git diff`
        #[arg(long)]
        no_git: bool,

        /// Preview token counts without writing a session file
        #[arg(long)]
        dry_run: bool,

        /// Launch the target tool right after writing the session (skipped if not installed)
        #[arg(long)]
        launch: bool,

        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },

    /// Create two git worktrees with your uncommitted changes and a ready session in each.
    Fork {
        /// First tool (claude, codex, pi, opencode, agy)
        harness_a: Harness,

        /// Second tool (claude, codex, pi, opencode, agy)
        harness_b: Harness,

        /// Source session file path or session ID (auto-discovers newest repo session if omitted)
        #[arg(long, short = 'f')]
        from: Option<PathBuf>,

        /// Explicit source harness override
        #[arg(long)]
        format: Option<Harness>,

        /// Token budget for the handoff in each worktree
        #[arg(long, short = 'b', default_value_t = 12_000)]
        budget: usize,

        /// Override directory where parallel git worktrees are created
        #[arg(long)]
        worktree_dir: Option<PathBuf>,

        /// Repository root directory (defaults to current working directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },

    /// Compare two forked worktrees side-by-side, run tests in parallel, and apply the winner.
    Compare {
        /// Fork ID to compare (defaults to latest fork)
        fork_id: Option<String>,

        /// Repository directory (defaults to current working directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Command to run in parallel inside both worktrees (e.g. "cargo test")
        #[arg(long)]
        test_cmd: Option<String>,

        /// Apply a candidate back to the main repo (`a`, `b`, slot label, or `auto` for the recommended winner)
        #[arg(long)]
        apply: Option<String>,

        /// Interactively prompt to pick and apply the winner
        #[arg(long)]
        pick: bool,

        /// Clean up fork worktrees and branches after `--apply` succeeds
        #[arg(long)]
        cleanup: bool,

        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },

    /// Remove fork worktrees, temporary branches, and manifests.
    Cleanup {
        /// Specific fork ID to remove (defaults to latest)
        fork_id: Option<String>,

        /// Remove all jaunt forks in this repository
        #[arg(long)]
        all: bool,

        /// Repository directory (defaults to current working directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },

    /// Show where a session's tokens go.
    #[command(alias = "stats")]
    Inspect {
        /// Session file path or session ID (auto-discovers newest repo session if omitted)
        path: Option<PathBuf>,

        /// Explicit source harness override
        #[arg(long)]
        format: Option<Harness>,

        /// Token budget to project savings against
        #[arg(long, short = 'b', default_value_t = 12_000)]
        budget: usize,

        /// Skip live git diff inspection
        #[arg(long)]
        no_git: bool,

        /// Repository directory for auto-discovery
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },

    /// Watch an active session file and warn when its token count spikes.
    Watch {
        /// Session file path or session ID (auto-discovers newest repo session if omitted)
        path: Option<PathBuf>,

        /// Explicit source harness override
        #[arg(long)]
        format: Option<Harness>,

        /// Poll interval in milliseconds
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,

        /// Token threshold that triggers a high-bloat alert
        #[arg(long, default_value_t = 80_000)]
        warn_tokens: usize,

        /// Token budget used for the projected size
        #[arg(long, short = 'b', default_value_t = 12_000)]
        budget: usize,

        /// Print one snapshot and exit
        #[arg(long)]
        once: bool,

        /// Maximum poll iterations before exiting
        #[arg(long)]
        iterations: Option<usize>,

        /// Repository directory for auto-discovery
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Emit newline-delimited JSON ticks
        #[arg(long)]
        json: bool,
    },

    /// List local sessions across Claude Code, Codex, Pi, OpenCode, and Antigravity.
    List {
        /// Filter to a single tool
        #[arg(long)]
        harness: Option<Harness>,

        /// Show sessions from all repos (not only matching current repo)
        #[arg(long)]
        all: bool,

        /// Maximum sessions to show
        #[arg(long, default_value_t = 20)]
        limit: usize,

        /// Repository directory to match against
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },

    /// Check installed tools, session folders, and git readiness.
    #[command(alias = "doctors")]
    Doctor {
        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },
}

pub fn run(cli: Cli) -> Result<()> {
    let roots = HarnessRoots::from_env_and_home();

    match cli.command {
        Commands::To {
            target,
            from,
            format,
            budget,
            out,
            repo,
            no_git,
            dry_run,
            launch,
            json,
        } => {
            let to_stdout = out.as_deref() == Some(Path::new("-"));
            if to_stdout && !matches!(target, ExportTarget::Markdown | ExportTarget::Json) {
                bail!(
                    "`--out -` (stdout) is only supported for 'markdown' and 'json' targets, not '{}'",
                    target.slug()
                );
            }
            if to_stdout && json {
                bail!("cannot combine `--out -` with `--json` (both write to stdout)");
            }
            if launch && json {
                bail!(
                    "cannot combine `--launch` with `--json` (interactive tool would corrupt JSON output)"
                );
            }
            if launch && dry_run {
                bail!("cannot combine `--launch` with `--dry-run`");
            }
            if launch && matches!(target, ExportTarget::Markdown | ExportTarget::Json) {
                bail!(
                    "`--launch` is only supported for tool targets (claude, codex, pi, opencode, agy), not '{}'",
                    target.slug()
                );
            }

            let start = Instant::now();
            let explicit_repo = repo.is_some();
            let repo_dir = resolve_repo_dir(repo)?;
            let source_path = resolve_session_path(from, &repo_dir, &roots)?;
            let mut raw = parse_session_file(&source_path, format)?;
            if explicit_repo || raw.cwd.as_os_str().is_empty() {
                raw.cwd = repo_dir.clone();
            }

            let c_opts = CompactOptions {
                budget_tokens: budget,
                attach_git_diff: !no_git,
                ..Default::default()
            };
            let compacted = compact_bundle(&raw, &c_opts);

            if dry_run {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "dry_run": true,
                            "target": target.slug(),
                            "compaction": compacted.compaction,
                            "elapsed_ms": start.elapsed().as_millis(),
                        }))?
                    );
                } else {
                    let c = compacted.compaction.as_ref().unwrap();
                    println!(
                        "DRY RUN  {} -> {} ({}ms)",
                        raw.source_harness.display_name(),
                        target.display_name(),
                        start.elapsed().as_millis()
                    );
                    println!(
                        "  {} -> {} tokens (-{:.1}% | budget {})",
                        ui::fmt_num(c.original_tokens),
                        ui::fmt_num(c.compacted_tokens),
                        c.reduction_pct,
                        ui::fmt_num(c.budget_tokens)
                    );
                }
                return Ok(());
            }

            let emit = emit_session(&compacted, target, out.as_deref(), &roots)?;
            let elapsed_ms = start.elapsed().as_millis();

            if !to_stdout {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "source_harness": raw.source_harness.slug(),
                            "target": emit.target,
                            "elapsed_ms": elapsed_ms,
                            "compaction": compacted.compaction,
                            "emit": emit,
                        }))?
                    );
                } else {
                    ui::print_handoff_result(&compacted, &emit, elapsed_ms);
                }
            }

            if launch {
                if let Some(ref bin) = emit.launch_binary {
                    let launch_cwd = if compacted.cwd.is_dir() {
                        &compacted.cwd
                    } else {
                        &repo_dir
                    };
                    if emit.binary_installed {
                        if target == ExportTarget::Harness(Harness::OpenCode) {
                            let import_status = Command::new(bin)
                                .arg("import")
                                .arg(&emit.output_path)
                                .current_dir(launch_cwd)
                                .status()
                                .with_context(|| format!("failed to run '{} import'", bin))?;
                            if !import_status.success() {
                                bail!(
                                    "'{} import' exited with status {:?}",
                                    bin,
                                    import_status.code()
                                );
                            }
                        }
                        let status = Command::new(bin)
                            .args(&emit.launch_args)
                            .current_dir(launch_cwd)
                            .status()
                            .with_context(|| format!("failed to launch '{}'", bin))?;
                        if !status.success() {
                            bail!("'{}' exited with status {:?}", bin, status.code());
                        }
                    } else if !json {
                        eprintln!(
                            "note: '{}' is not installed on $PATH; skipping --launch. Run `{}` once installed.",
                            bin, emit.resume_command
                        );
                    }
                } else if !json {
                    eprintln!(
                        "note: skipping --launch because `--out` wrote outside {}'s default session store.",
                        target.display_name()
                    );
                }
            }
            Ok(())
        }

        Commands::Fork {
            harness_a,
            harness_b,
            from,
            format,
            budget,
            worktree_dir,
            repo,
            json,
        } => {
            let repo_dir = resolve_repo_dir(repo)?;
            let source_bundle = match from {
                Some(path) => {
                    let resolved = resolve_session_path(Some(path), &repo_dir, &roots)?;
                    Some(parse_session_file(&resolved, format)?)
                }
                None => {
                    let discovered = discover_sessions(&repo_dir, None, &roots, 1);
                    if let Some(first) = discovered.into_iter().find(|s| s.matches_repo) {
                        parse_session_file(&first.path, Some(first.harness)).ok()
                    } else {
                        None
                    }
                }
            };

            let opts = ForkOptions {
                harness_a,
                harness_b,
                budget_tokens: budget,
                worktree_root: worktree_dir,
            };

            let manifest = create_fork(&repo_dir, source_bundle.as_ref(), &opts, &roots)?;

            if json {
                println!("{}", serde_json::to_string_pretty(&manifest)?);
            } else {
                ui::print_fork_manifest(&manifest);
            }
            Ok(())
        }

        Commands::Compare {
            fork_id,
            repo,
            test_cmd,
            apply,
            pick,
            cleanup,
            json,
        } => {
            if pick && json {
                bail!(
                    "cannot combine `--pick` with `--json` (interactive prompt would corrupt JSON output)"
                );
            }
            let repo_dir = resolve_repo_dir(repo)?;
            let report = compare_fork(&repo_dir, fork_id.as_deref(), test_cmd.as_deref())?;

            if !json {
                ui::print_compare_report(&report);
            }

            let mut chosen = match apply {
                Some(ref sel)
                    if sel.eq_ignore_ascii_case("auto") || sel.eq_ignore_ascii_case("winner") =>
                {
                    match report.recommended_winner.clone() {
                        Some(w) => Some(w),
                        None => bail!(
                            "cannot auto-apply: no clear winner ({}). Pass `--apply a` or `--apply b` to choose manually.",
                            report.reason
                        ),
                    }
                }
                other => other,
            };

            if chosen.is_none() && pick {
                print!(
                    "\nPick winner to apply to main repo [a ({}) / b ({}) / n]: ",
                    report.slot_a.label, report.slot_b.label
                );
                io::stdout().flush()?;
                let mut input = String::new();
                io::stdin().read_line(&mut input)?;
                let trimmed = input.trim();
                if !trimmed.is_empty()
                    && !trimmed.eq_ignore_ascii_case("n")
                    && !trimmed.eq_ignore_ascii_case("none")
                {
                    chosen = Some(trimmed.to_string());
                }
            }

            let mut cleaned = None;
            let applied = if let Some(ref sel) = chosen {
                let res = apply_winner(&repo_dir, Some(&report.fork_id), sel)?;
                if !json {
                    println!();
                    ui::print_apply_report(&res);
                }
                if cleanup {
                    let clean = cleanup_forks(&repo_dir, Some(&report.fork_id), false)?;
                    if !json {
                        ui::print_cleanup_report(&clean);
                    }
                    cleaned = Some(clean);
                }
                Some(res)
            } else {
                None
            };

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "compare": report,
                        "applied": applied,
                        "cleanup": cleaned,
                    }))?
                );
            }
            Ok(())
        }

        Commands::Cleanup {
            fork_id,
            all,
            repo,
            json,
        } => {
            let repo_dir = resolve_repo_dir(repo)?;
            let report = cleanup_forks(&repo_dir, fork_id.as_deref(), all)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                ui::print_cleanup_report(&report);
            }
            Ok(())
        }

        Commands::Inspect {
            path,
            format,
            budget,
            no_git,
            repo,
            json,
        } => {
            let explicit_repo = repo.is_some();
            let repo_dir = resolve_repo_dir(repo)?;
            let source_path = resolve_session_path(path, &repo_dir, &roots)?;
            let mut bundle = parse_session_file(&source_path, format)?;
            if explicit_repo || bundle.cwd.as_os_str().is_empty() {
                bundle.cwd = repo_dir.clone();
            }
            let c_opts = CompactOptions {
                budget_tokens: budget,
                attach_git_diff: !no_git,
                ..Default::default()
            };
            let compacted = compact_bundle(&bundle, &c_opts);
            bundle.state = compacted.state.clone();
            let projected = compacted
                .compaction
                .as_ref()
                .map(|c| (c.compacted_tokens, c.reduction_pct, c.budget_tokens));

            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "harness": bundle.source_harness.slug(),
                        "session_id": bundle.session_id,
                        "turns": bundle.turns.len(),
                        "parse_warnings": bundle.parse_warnings,
                        "stats": bundle.stats,
                        "state": bundle.state,
                        "projected_compaction": compacted.compaction,
                    }))?
                );
            } else {
                ui::print_inspect(&bundle, projected);
            }
            Ok(())
        }

        Commands::Watch {
            path,
            format,
            interval_ms,
            warn_tokens,
            budget,
            once,
            iterations,
            repo,
            json,
        } => {
            let repo_dir = resolve_repo_dir(repo)?;
            let source_path = resolve_session_path(path, &repo_dir, &roots)?;
            let iters = if once { Some(1) } else { iterations };
            let opts = WatchOptions {
                interval_ms,
                warn_tokens,
                budget_tokens: budget,
                iterations: iters,
                json_output: json,
            };
            watch_session(&source_path, format, &opts)
        }

        Commands::List {
            harness,
            all,
            limit,
            repo,
            json,
        } => {
            let repo_dir = resolve_repo_dir(repo)?;
            let discovered =
                discover_sessions(&repo_dir, harness, &roots, if all { limit } else { 0 });
            let (sessions, other_count) = if all {
                (discovered, 0usize)
            } else {
                let total = discovered.len();
                let mut matching: Vec<_> =
                    discovered.into_iter().filter(|s| s.matches_repo).collect();
                let others = total.saturating_sub(matching.len());
                matching.truncate(limit);
                (matching, others)
            };

            if json {
                println!("{}", serde_json::to_string_pretty(&sessions)?);
            } else if sessions.is_empty() && !all && other_count > 0 {
                println!(
                    "No sessions found for '{}'. {} session(s) found in other folders — run `jaunt list --all` to see them.",
                    repo_dir.display(),
                    other_count
                );
            } else {
                ui::print_session_list(&sessions);
            }
            Ok(())
        }

        Commands::Doctor { json } => {
            if json {
                let harnesses: Vec<_> = Harness::ALL
                    .iter()
                    .map(|&h| {
                        let dir = roots.dir_for(h);
                        let store_exists = dir.is_some_and(|d| {
                            d.exists()
                                || (h == Harness::OpenCode
                                    && d.parent().is_some_and(|p| p.join("opencode.db").is_file()))
                        });
                        serde_json::json!({
                            "harness": h.slug(),
                            "display_name": h.display_name(),
                            "binary": h.binary_name(),
                            "installed": is_binary_installed(h.binary_name()),
                            "store_dir": dir,
                            "store_exists": store_exists,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string_pretty(&harnesses)?);
            } else {
                ui::print_doctor(&roots);
            }
            Ok(())
        }
    }
}

fn resolve_repo_dir(override_dir: Option<PathBuf>) -> Result<PathBuf> {
    match override_dir {
        Some(p) => Ok(std::fs::canonicalize(&p).unwrap_or_else(|_| {
            if p.is_absolute() {
                p
            } else {
                std::env::current_dir().map(|c| c.join(&p)).unwrap_or(p)
            }
        })),
        None => std::env::current_dir().context("could not read current working directory"),
    }
}

fn resolve_session_path(
    explicit: Option<PathBuf>,
    repo_dir: &Path,
    roots: &HarnessRoots,
) -> Result<PathBuf> {
    if let Some(p) = explicit {
        let s = p.to_string_lossy();
        if p.is_file() || s.starts_with("opencode://") {
            return Ok(p);
        }
        if p.is_dir() {
            bail!("session path '{}' is a directory, not a file", p.display());
        }
        // If it looks like a session ID (no path separators, at least 4 chars), look it up across
        // all discovered sessions so users can pass IDs copied from `jaunt list`.
        let id_query = s.trim_end_matches('…');
        if !id_query.contains('/') && !id_query.contains('\\') && id_query.len() >= 4 {
            let all = discover_sessions(repo_dir, None, roots, 0);
            if let Some(exact) = all.iter().find(|d| d.session_id == id_query) {
                return Ok(exact.path.clone());
            }
            let prefix_matches: Vec<_> = all
                .iter()
                .filter(|d| d.session_id.starts_with(id_query))
                .collect();
            if prefix_matches.len() == 1 {
                return Ok(prefix_matches[0].path.clone());
            }
            if prefix_matches.len() > 1 {
                let ids: Vec<&str> = prefix_matches
                    .iter()
                    .take(5)
                    .map(|d| d.session_id.as_str())
                    .collect();
                bail!(
                    "session ID prefix '{}' matches multiple sessions ({}); pass a longer prefix or the full path",
                    id_query,
                    ids.join(", ")
                );
            }
        }
        bail!("session file '{}' does not exist", p.display());
    }
    let sessions = discover_sessions(repo_dir, None, roots, 10);
    // Only a session that belongs to this repo is picked automatically: silently taking another
    // project's newest session would hand that project's conversation to an agent working here.
    if let Some(best) = sessions.iter().find(|s| s.matches_repo) {
        return Ok(best.path.clone());
    }
    if let Some(other) = sessions.first() {
        bail!(
            "no coding-agent session found for '{}'. The newest session on this machine belongs to '{}' ({}); \
             pass `--from {}` to use it, or run `jaunt list --all`",
            repo_dir.display(),
            other
                .cwd
                .as_ref()
                .map(|c| c.display().to_string())
                .unwrap_or_else(|| "an unknown folder".into()),
            other.harness.display_name(),
            other.path.display()
        )
    }
    bail!(
        "no coding-agent session found for '{}'; pass `--from <session-file>` or run `jaunt list --all`",
        repo_dir.display()
    )
}
