use crate::fork::{ApplyReport, CleanupReport, CompareReport, ForkManifest};
use crate::ir::{Harness, JauntBundle};
use crate::parsers::{DiscoveredSession, EmitResult, HarnessRoots, is_binary_installed};
use owo_colors::OwoColorize;
use std::io::IsTerminal;

fn use_color() -> bool {
    std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
}

fn plural<'a>(n: usize, singular: &'a str, plural_word: &'a str) -> &'a str {
    if n == 1 { singular } else { plural_word }
}

pub fn fmt_num(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

pub fn fmt_bytes(b: u64) -> String {
    if b >= 1024 * 1024 {
        format!("{:.1} MB", b as f64 / (1024.0 * 1024.0))
    } else if b >= 1024 {
        format!("{:.1} KB", b as f64 / 1024.0)
    } else {
        format!("{} B", b)
    }
}

pub fn print_inspect(
    bundle: &JauntBundle,
    projected_compacted_tokens: Option<(usize, f64, usize)>,
) {
    let color = use_color();
    let total = bundle.stats.total.max(1);

    if color {
        println!(
            "{}  {}  {}  {}",
            "JAUNT INSPECT".bold().cyan(),
            bundle.source_harness.display_name().bold(),
            format!("({})", bundle.session_id).dimmed(),
            format!("{} turns", bundle.turns.len()).yellow()
        );
    } else {
        println!(
            "JAUNT INSPECT  {}  ({})  {} turns",
            bundle.source_harness.display_name(),
            bundle.session_id,
            bundle.turns.len()
        );
    }

    if let Some(ref p) = bundle.source_path {
        println!("  source  {}", p.display());
    }
    if !bundle.cwd.as_os_str().is_empty() {
        println!("  repo    {}", bundle.cwd.display());
    }
    if let Some(ref m) = bundle.model {
        println!("  model   {}", m);
    }
    if bundle.parse_warnings > 0 {
        println!(
            "  notes   skipped {} malformed/truncated trailing JSONL line(s)",
            bundle.parse_warnings
        );
    }

    println!();
    println!(
        "  CONTEXT BREAKDOWN  ({} est. tokens total)",
        fmt_num(bundle.stats.total)
    );

    // Stacked visual bar (48 chars wide)
    let rows = [
        ("tool outputs", bundle.stats.tool_outputs, "red"),
        ("thinking", bundle.stats.thinking, "magenta"),
        ("assistant", bundle.stats.assistant_text, "blue"),
        ("tool calls", bundle.stats.tool_calls, "yellow"),
        ("system", bundle.stats.system, "dim"),
        ("user prompts", bundle.stats.user_prompts, "green"),
    ];

    for (label, tok, tone) in rows {
        let pct = (tok as f64 / total as f64) * 100.0;
        let bar_len = ((pct / 100.0) * 32.0).round() as usize;
        let filled = "█".repeat(bar_len);
        let empty = "░".repeat(32usize.saturating_sub(bar_len));
        if color {
            let styled_bar = match tone {
                "red" => format!("{}{}", filled.red(), empty.dimmed()),
                "magenta" => format!("{}{}", filled.magenta(), empty.dimmed()),
                "blue" => format!("{}{}", filled.blue(), empty.dimmed()),
                "yellow" => format!("{}{}", filled.yellow(), empty.dimmed()),
                "green" => format!("{}{}", filled.green(), empty.dimmed()),
                _ => format!("{}{}", filled.white(), empty.dimmed()),
            };
            println!(
                "  {:<14} {}  {:>8} tok  ({:>5.1}%)",
                label,
                styled_bar,
                fmt_num(tok),
                pct
            );
        } else {
            println!(
                "  {:<14} {}{}  {:>8} tok  ({:>5.1}%)",
                label,
                filled,
                empty,
                fmt_num(tok),
                pct
            );
        }
    }

    if !bundle.stats.top_bloat.is_empty() {
        println!();
        println!("  TOP BLOAT OFFENDERS");
        for entry in bundle.stats.top_bloat.iter().take(5) {
            println!(
                "  #{:<4} {:<11} {:>8} tok ({:>4.1}%)  {}",
                entry.turn_index,
                entry.category,
                fmt_num(entry.tokens),
                entry.pct,
                entry.label
            );
        }
    }

    println!();
    println!("  KEY STATE FOUND (written into the handoff header)");
    println!(
        "  files read: {} (deduped)  |  modified: {}  |  failing cmds: {}  |  decisions: {}  |  open TODOs: {}",
        bundle.state.files_read.len(),
        bundle.state.files_edited.len(),
        bundle.state.failing_commands.len(),
        bundle.state.decisions.len(),
        bundle.state.todos.iter().filter(|t| !t.completed).count()
    );
    if !bundle.state.current_goal.is_empty() {
        println!(
            "  goal: {}",
            crate::ir::preview_label(&bundle.state.current_goal, 96)
        );
    }

    if let Some((compacted_tok, red_pct, budget)) = projected_compacted_tokens {
        println!();
        let line = format!(
            "  PROJECTED HANDOFF (@ --budget {}): {} -> {} tokens (-{:.1}% bloat stripped)",
            fmt_num(budget),
            fmt_num(bundle.stats.total),
            fmt_num(compacted_tok),
            red_pct
        );
        if color {
            println!("{}", line.green().bold());
        } else {
            println!("{}", line);
        }
    }
}

pub fn print_handoff_result(bundle: &JauntBundle, emit: &EmitResult, elapsed_ms: u128) {
    let color = use_color();
    if color {
        println!(
            "{}  {} -> {}  ({}ms)",
            "JAUNT HANDOFF".bold().green(),
            bundle.source_harness.display_name().bold(),
            emit.target.bold().cyan(),
            elapsed_ms
        );
    } else {
        println!(
            "JAUNT HANDOFF  {} -> {}  ({}ms)",
            bundle.source_harness.display_name(),
            emit.target,
            elapsed_ms
        );
    }

    if let Some(ref c) = bundle.compaction {
        let ratio = format!(
            "{} -> {} tokens (-{:.1}% bloat | budget {})",
            fmt_num(c.original_tokens),
            fmt_num(c.compacted_tokens),
            c.reduction_pct,
            fmt_num(c.budget_tokens)
        );
        if color {
            println!("  compaction  {}", ratio.green().bold());
        } else {
            println!("  compaction  {}", ratio);
        }
        println!(
            "  retained    {} {} | {} {} | {} {} | {} {} | {} git diff bytes",
            c.retained_failing_commands,
            plural(c.retained_failing_commands, "failing err", "failing errs"),
            c.retained_modified_files,
            plural(c.retained_modified_files, "modified file", "modified files"),
            c.retained_decisions,
            plural(c.retained_decisions, "decision", "decisions"),
            c.retained_todos,
            plural(c.retained_todos, "open TODO", "open TODOs"),
            c.attached_git_diff_bytes
        );
        println!(
            "  stripped    {} {} | {} {} | {} {}",
            c.folded_tool_outputs,
            plural(
                c.folded_tool_outputs,
                "folded tool output",
                "folded tool outputs"
            ),
            c.stripped_thinking_blocks,
            plural(
                c.stripped_thinking_blocks,
                "thinking block",
                "thinking blocks"
            ),
            c.deduped_file_reads,
            plural(c.deduped_file_reads, "dup file read", "dup file reads")
        );
    }

    println!("  session     {}", emit.session_id);
    println!(
        "  written     {} ({})",
        emit.output_path.display(),
        fmt_bytes(emit.bytes_written as u64)
    );
    if !emit.binary_installed
        && let Some(ref bin) = emit.launch_binary
    {
        println!(
            "  note        '{}' CLI not found on $PATH (native session file still written & ready)",
            bin
        );
    }
    println!();
    if color {
        println!(
            "  {} {}",
            "RESUME:".bold().cyan(),
            emit.resume_command.bold()
        );
    } else {
        println!("  RESUME: {}", emit.resume_command);
    }
}

pub fn print_fork_manifest(m: &ForkManifest) {
    let color = use_color();
    if color {
        println!(
            "{}  id={}  ({}ms)",
            "JAUNT FORK READY".bold().green(),
            m.fork_id.cyan(),
            m.elapsed_ms
        );
    } else {
        println!("JAUNT FORK READY  id={}  ({}ms)", m.fork_id, m.elapsed_ms);
    }

    let dirty_summary = if m.dirty_checkpoint {
        format!(
            "carried dirty checkpoint ({} staged B, {} unstaged B, {} {}) into BOTH worktrees",
            m.carried_staged_bytes,
            m.carried_unstaged_bytes,
            m.carried_untracked_files.len(),
            plural(
                m.carried_untracked_files.len(),
                "untracked file",
                "untracked files"
            )
        )
    } else {
        format!(
            "clean checkout from HEAD {}",
            &m.base_head[..12.min(m.base_head.len())]
        )
    };
    println!("  state   {}", dirty_summary);
    println!();

    for (tag, slot) in [("SLOT A", &m.slot_a), ("SLOT B", &m.slot_b)] {
        if color {
            println!(
                "  {}  {} ({})",
                tag.bold().cyan(),
                slot.harness.display_name().bold(),
                slot.branch.yellow()
            );
        } else {
            println!(
                "  {}  {} ({})",
                tag,
                slot.harness.display_name(),
                slot.branch
            );
        }
        println!("    worktree  {}", slot.worktree_path.display());
        println!("    session   {}", slot.emit.output_path.display());
        println!(
            "    launch    cd {} && {}",
            crate::parsers::shell_quote(&slot.worktree_path.to_string_lossy()),
            slot.emit.resume_command
        );
    }

    println!();
    println!(
        "  NEXT: run `jaunt compare {} --test-cmd \"<your tests>\"` to score & apply the winner",
        m.fork_id
    );
}

pub fn print_compare_report(r: &CompareReport) {
    let color = use_color();
    if color {
        println!(
            "{}  fork={}",
            "JAUNT COMPARE".bold().cyan(),
            r.fork_id.yellow()
        );
    } else {
        println!("JAUNT COMPARE  fork={}", r.fork_id);
    }
    println!();

    println!(
        "  {:<22}  {:<28}  {:<28}",
        "METRIC",
        format!("[A] {}", r.slot_a.label),
        format!("[B] {}", r.slot_b.label)
    );
    println!("  {}", "-".repeat(82));
    println!(
        "  {:<22}  {:<28}  {:<28}",
        "Harness",
        r.slot_a.harness.display_name(),
        r.slot_b.harness.display_name()
    );
    println!(
        "  {:<22}  {:<28}  {:<28}",
        "Files touched (new)",
        format!("{} file(s)", r.slot_a.files_touched_since_checkpoint.len()),
        format!("{} file(s)", r.slot_b.files_touched_since_checkpoint.len())
    );
    println!(
        "  {:<22}  {:<28}  {:<28}",
        "Diff vs HEAD",
        format!(
            "+{} / -{} ({} files)",
            r.slot_a.lines_added, r.slot_a.lines_deleted, r.slot_a.total_files_changed_vs_head
        ),
        format!(
            "+{} / -{} ({} files)",
            r.slot_b.lines_added, r.slot_b.lines_deleted, r.slot_b.total_files_changed_vs_head
        )
    );

    if r.slot_a.test_result.is_some() || r.slot_b.test_result.is_some() {
        let fmt_test = |t: &Option<crate::fork::TestRunSummary>| match t {
            Some(tr) if tr.passed => format!("PASS ({}ms)", tr.duration_ms),
            Some(tr) => format!("FAIL exit {} ({}ms)", tr.exit_code, tr.duration_ms),
            None => "n/a".to_string(),
        };
        println!(
            "  {:<22}  {:<28}  {:<28}",
            "Test suite",
            fmt_test(&r.slot_a.test_result),
            fmt_test(&r.slot_b.test_result)
        );
    }

    for (tag, slot) in [("A", &r.slot_a), ("B", &r.slot_b)] {
        if !slot.files_touched_since_checkpoint.is_empty() {
            println!();
            println!(
                "  [{}] {} — files changed since checkpoint:",
                tag, slot.label
            );
            for f in &slot.file_stats {
                if f.changed_since_checkpoint {
                    let stat = if f.is_binary {
                        "[binary]".to_string()
                    } else {
                        format!("+{} -{}", f.added, f.deleted)
                    };
                    println!("    {:<44} {}", f.path, stat);
                }
            }
        }
    }

    for (tag, slot) in [("A", &r.slot_a), ("B", &r.slot_b)] {
        if let Some(ref tr) = slot.test_result
            && !tr.passed
            && !tr.output_tail.trim().is_empty()
        {
            println!();
            println!(
                "  [{}] {} — failing test output (exit {}):",
                tag, slot.label, tr.exit_code
            );
            for line in tr.output_tail.lines() {
                println!("    {}", line);
            }
        }
    }

    println!();
    if let Some(ref w) = r.recommended_winner {
        let line = format!("  RECOMMENDED WINNER: {} — {}", w, r.reason);
        if color {
            println!("{}", line.green().bold());
        } else {
            println!("{}", line);
        }
        println!("  APPLY: jaunt compare {} --apply {}", r.fork_id, w);
    } else {
        println!("  SUMMARY: {}", r.reason);
    }
}

pub fn print_apply_report(a: &ApplyReport) {
    let color = use_color();
    let msg = format!(
        "APPLIED WINNER [{}] ({}) from fork {}",
        a.winner_label,
        a.winner_harness.display_name(),
        a.fork_id
    );
    if color {
        println!("{}", msg.green().bold());
    } else {
        println!("{}", msg);
    }
    println!(
        "  diff applied: {}  |  untracked copied: {}  |  untracked removed: {}",
        fmt_bytes(a.applied_diff_bytes as u64),
        a.copied_untracked,
        a.removed_untracked
    );
}

pub fn print_cleanup_report(c: &CleanupReport) {
    println!(
        "Cleaned {} fork(s): removed {} worktree(s) and {} branch(es).",
        c.removed_forks.len(),
        c.removed_worktrees,
        c.removed_branches
    );
}

pub fn print_session_list(sessions: &[DiscoveredSession]) {
    if sessions.is_empty() {
        println!(
            "No local coding-agent sessions discovered. Pass --from <path> to use a specific session file."
        );
        return;
    }
    println!(
        "  {:<5} {:<12} {:<10} {:<18} PATH",
        "REPO", "HARNESS", "SIZE", "SESSION ID"
    );
    println!("  {}", "-".repeat(86));
    for s in sessions {
        let mark = if s.matches_repo { "*" } else { " " };
        let short_id: String = s.session_id.chars().take(16).collect();
        println!(
            "  {:<5} {:<12} {:<10} {:<18} {}",
            mark,
            s.harness.slug(),
            fmt_bytes(s.size_bytes),
            short_id,
            s.path.display()
        );
    }
}

pub fn print_doctor(roots: &HarnessRoots) {
    let color = use_color();
    if color {
        println!("{}", "JAUNT DOCTOR".bold().cyan());
    } else {
        println!("JAUNT DOCTOR");
    }

    let git_ver = std::process::Command::new("git")
        .arg("--version")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "missing".to_string());
    println!("  git         {}", git_ver);
    println!();
    println!(
        "  {:<18} {:<11} {:<10} SESSION DIRECTORY",
        "TOOL", "CLI", "STORE"
    );
    println!("  {}", "-".repeat(80));
    for h in Harness::ALL {
        let cli_ok = is_binary_installed(h.binary_name());
        let dir = roots.dir_for(h);
        let dir_ok = dir.is_some_and(|d| {
            d.exists()
                || (h == Harness::OpenCode
                    && d.parent().is_some_and(|p| p.join("opencode.db").is_file()))
        });
        let dir_str = dir
            .map(|d| d.display().to_string())
            .unwrap_or_else(|| "(unset)".to_string());
        println!(
            "  {:<18} {:<11} {:<10} {}",
            h.display_name(),
            if cli_ok { "installed" } else { "missing" },
            if dir_ok { "found" } else { "empty" },
            dir_str
        );
    }
    println!();
    println!(
        "  Next: run `jaunt list` in a repo, or `jaunt to <claude|codex|pi|opencode|agy>` to move its newest session."
    );
}

pub fn print_watch_tick(bundle: &JauntBundle, warn_tokens: usize, projected_reduction_pct: f64) {
    let total = bundle.stats.total.max(1);
    let tool_pct = (bundle.stats.tool_outputs as f64 / total as f64) * 100.0;
    let status = if bundle.stats.total >= warn_tokens {
        "HIGH BLOAT — RUN `jaunt to <target>`!"
    } else {
        "healthy"
    };
    println!(
        "[{}] {} | {} turns | {} tok (tool outputs {:.0}%) | est. -{:.0}% after jaunt | {}",
        chrono::Local::now().format("%H:%M:%S"),
        bundle.source_harness.slug(),
        bundle.turns.len(),
        fmt_num(bundle.stats.total),
        tool_pct,
        projected_reduction_pct,
        status
    );
}
