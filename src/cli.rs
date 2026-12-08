use crate::compact::{CompactOptions, compact_bundle, extract_state};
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

#[derive(Debug, Parser)]
#[command(
    name = "relay",
    version,
    about = "Move a coding-agent session between Claude Code, Codex, Pi, OpenCode and Antigravity, cut down to a token budget, and race two agents on the same uncommitted work.",
    long_about = None
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Cut the current (or given) session down to a token budget and write it in another tool's format.
    To {
        /// Target format: claude, codex, pi, opencode, agy, markdown, json
        target: ExportTarget,

        /// Explicit source session file (auto-discovers most recent repo session if omitted)
        #[arg(long, short = 'f')]
        from: Option<PathBuf>,

        /// Explicit source harness override (auto-detected if omitted)
        #[arg(long)]
        format: Option<Harness>,

        /// Strict deterministic token budget for compacted context
        #[arg(long, short = 'b', default_value_t = 12_000)]
        budget: usize,

        /// Explicit output file path (defaults to the target harness's native session store)
        #[arg(long, short = 'o')]
        out: Option<PathBuf>,

        /// Repository working directory for auto-discovery & git diff capture
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Skip attaching live dirty `git diff` hunks
        #[arg(long)]
        no_git: bool,

        /// Preview compaction stats without writing target session file
        #[arg(long)]
        dry_run: bool,

        /// Launch the target tool right after writing the session (skipped if it is not installed)
        #[arg(long)]
        launch: bool,

        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },

    /// Create two parallel git worktrees carrying dirty edits and prep two harnesses to race.
    Fork {
        /// First harness (claude, codex, pi, opencode, agy)
        harness_a: Harness,

        /// Second harness (claude, codex, pi, opencode, agy)
        harness_b: Harness,

        /// Optional source session file to compact & carry into both worktrees
        #[arg(long, short = 'f')]
        from: Option<PathBuf>,

        /// Explicit source harness override
        #[arg(long)]
        format: Option<Harness>,

        /// Token budget for compacted handoff
        #[arg(long, short = 'b', default_value_t = 12_000)]
        budget: usize,

        /// Override directory where parallel git worktrees are created
        #[arg(long)]
        worktree_dir: Option<PathBuf>,

        /// Repository root directory (defaults to current working directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Attempt to launch installed harness CLIs (prints commands if missing)
        #[arg(long)]
        launch: bool,

        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },

    /// Compare two forked worktrees side-by-side, optionally run tests in parallel, and apply the winner.
    Compare {
        /// Fork ID to compare (defaults to latest fork)
        fork_id: Option<String>,

        /// Repository directory (defaults to current working directory)
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Command to run in parallel inside both worktrees (e.g. "cargo test")
        #[arg(long)]
        test_cmd: Option<String>,

        /// Apply the winning candidate back to primary working tree (`a`, `b`, or slot label)
        #[arg(long)]
        apply: Option<String>,

        /// Interactively prompt to pick and apply the winning candidate
        #[arg(long)]
        pick: bool,

        /// Automatically clean up fork worktrees after `--apply` succeeds
        #[arg(long)]
        cleanup: bool,

        /// Emit machine-readable JSON output
        #[arg(long)]
        json: bool,
    },

    /// Clean up fork worktrees, temporary branches, and manifests.
    Cleanup {
        /// Specific fork ID to remove (defaults to latest)
        fork_id: Option<String>,

        /// Remove ALL relay forks in this repository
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
        /// Session file path (auto-discovers active repo session if omitted)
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

    /// Live-watch an active session file and alert when context bloat spikes.
    Watch {
        /// Session file path (auto-discovers active repo session if omitted)
        path: Option<PathBuf>,

        /// Explicit source harness override
        #[arg(long)]
        format: Option<Harness>,

        /// Poll interval in milliseconds
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,

        /// Token threshold that triggers high-bloat alert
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

    /// Discover local sessions across Claude Code, Codex, Pi, OpenCode, and Antigravity.
    List {
        /// Filter to a single harness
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

    /// Check installed harnesses, session directories, and git worktree readiness.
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
            let start = Instant::now();
            let explicit_repo = repo.is_some();
            let repo_dir = resolve_repo_dir(repo)?;
            let source_path = resolve_session_path(from, &repo_dir, &roots)?;
            let mut raw = parse_session_file(&source_path, format)?;
            if explicit_repo || raw.cwd.as_os_str().is_empty() {
                raw.cwd = repo_dir.clone();
            }

            let mut c_opts = CompactOptions::default();
            c_opts.budget_tokens = budget;
            c_opts.attach_git_diff = !no_git;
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
                ui::print_teleport_result(&compacted, &emit, elapsed_ms);
            }

            if launch && let Some(ref bin) = emit.launch_binary {
                if emit.binary_installed {
                    let status = Command::new(bin)
                        .args(&emit.launch_args)
                        .current_dir(&compacted.cwd)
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
            launch,
            json,
        } => {
            let repo_dir = resolve_repo_dir(repo)?;
            let source_bundle = match from {
                Some(path) => Some(parse_session_file(&path, format)?),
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
                launch,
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
            let repo_dir = resolve_repo_dir(repo)?;
            let report = compare_fork(&repo_dir, fork_id.as_deref(), test_cmd.as_deref())?;

            let mut chosen = apply;
            if !json {
                ui::print_compare_report(&report);
            }

            if chosen.is_none() && pick {
                print!(
                    "\nPick winner to apply to primary tree [a ({}) / b ({}) / n]: ",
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
            bundle.state = extract_state(&bundle, !no_git, 16_384);

            let mut c_opts = CompactOptions::default();
            c_opts.budget_tokens = budget;
            c_opts.attach_git_diff = !no_git;
            let compacted = compact_bundle(&bundle, &c_opts);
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
            let mut sessions =
                discover_sessions(&repo_dir, harness, &roots, if all { limit } else { 200 });
            if !all {
                let matching: Vec<_> = sessions
                    .iter()
                    .filter(|s| s.matches_repo)
                    .cloned()
                    .collect();
                if !matching.is_empty() {
                    sessions = matching;
                }
                sessions.truncate(limit);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&sessions)?);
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
                        serde_json::json!({
                            "harness": h.slug(),
                            "display_name": h.display_name(),
                            "binary": h.binary_name(),
                            "installed": is_binary_installed(h.binary_name()),
                            "store_dir": dir,
                            "store_exists": dir.is_some_and(|d| d.exists()),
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
        Some(p) => Ok(p),
        None => std::env::current_dir().context("could not read current working directory"),
    }
}

fn resolve_session_path(
    explicit: Option<PathBuf>,
    repo_dir: &Path,
    roots: &HarnessRoots,
) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if !p.exists() && !p.to_string_lossy().starts_with("opencode://") {
            bail!("session file '{}' does not exist", p.display());
        }
        return Ok(p);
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
             pass `--from {}` to use it, or run `relay list --all`",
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
        "no coding-agent session found for '{}'; pass `--from <session-file>` or run `relay list --all`",
        repo_dir.display()
    )
}
