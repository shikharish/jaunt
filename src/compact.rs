use crate::git_state::capture_git_snapshot;
use crate::ir::{
    CompactionReport, DecisionItem, ExtractedState, FailingCommand, FileEditEntry, FileLedgerEntry,
    JauntBundle, Role, TodoItem, ToolCall, ToolKind, ToolResult, Turn, estimate_json_tokens,
    estimate_tokens, preview_label,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone)]
pub struct CompactOptions {
    /// Strict target token ceiling for the compacted session.
    pub budget_tokens: usize,
    /// Whether to inspect `bundle.cwd` and attach live dirty git diff hunks.
    pub attach_git_diff: bool,
    /// Minimum number of recent turns to keep in the active tail window (subject to budget).
    pub preserve_recent_turns: usize,
    /// Whether to fold large non-error tool outputs into 1-line references.
    pub fold_tool_outputs: bool,
    /// Whether to strip verbose thinking/reasoning blocks from historical turns.
    pub strip_thinking: bool,
    /// Whether to drop the source harness's bulky system prompt.
    pub drop_system_prompts: bool,
    /// Max bytes for attached git diff hunks (automatically scaled by budget too).
    pub max_git_diff_bytes: usize,
}

impl Default for CompactOptions {
    fn default() -> Self {
        Self {
            budget_tokens: 12_000,
            attach_git_diff: true,
            preserve_recent_turns: 8,
            fold_tool_outputs: true,
            strip_thinking: true,
            drop_system_prompts: true,
            max_git_diff_bytes: 16_384,
        }
    }
}

type ReadLedgerAcc = (Vec<(u32, u32)>, u32, usize);

/// Extract structured critical state from a raw `JauntBundle` without mutating turns.
/// This powers both `jaunt inspect` and Phase 1 of deterministic compaction.
pub fn extract_state(
    bundle: &JauntBundle,
    attach_git_diff: bool,
    max_git_diff_bytes: usize,
) -> ExtractedState {
    let mut state = ExtractedState::default();

    // If this bundle was itself parsed from a previous Jaunt handoff, seed state from it first
    // so multi-hop moves (e.g. Claude -> Codex -> Pi) never lose prior critical state.
    seed_state_from_existing_handoffs(&bundle.turns, &mut state);
    // Turns that jaunt copied in alongside the newest earlier handoff are OLDER than that handoff's
    // state (the header was written after them). Only turns after them may resolve a failure the
    // header recorded. The header says how many such turns follow it.
    let newer_than_header_from: usize = handoff_history_end(&bundle.turns);
    let seeded_failure_keys: HashSet<String> = state
        .failing_commands
        .iter()
        .map(|f| command_key(&f.command))
        .collect();

    // Map tool_call_id -> (tool_name, ToolKind, command/path hint)
    let mut call_index: HashMap<String, (String, ToolKind, String)> = HashMap::new();

    // Deduplicated ledgers
    let mut read_map: BTreeMap<String, ReadLedgerAcc> = BTreeMap::new();
    for entry in state.files_read.drain(..) {
        read_map.insert(
            entry.path,
            (entry.line_ranges, entry.read_count, entry.last_turn),
        );
    }

    let mut edit_map: BTreeMap<String, (u32, usize, Option<String>)> = BTreeMap::new();
    for entry in state.files_edited.drain(..) {
        edit_map.insert(
            entry.path,
            (entry.edit_count, entry.last_turn, entry.summary),
        );
    }

    let mut seen_decisions: HashSet<String> = state
        .decisions
        .iter()
        .map(|d| normalize_dedup_key(&d.text))
        .collect();
    let mut todo_map: BTreeMap<String, TodoItem> = BTreeMap::new();
    for t in state.todos.drain(..) {
        todo_map.insert(normalize_dedup_key(&t.text), t);
    }

    let mut seen_failures: HashSet<String> = state
        .failing_commands
        .iter()
        .map(|f| failure_key(&f.command, &f.error_output))
        .collect();

    for (position, turn) in bundle.turns.iter().enumerate() {
        // 1. User goals
        if turn.role == Role::User
            && !turn.text.trim().is_empty()
            && !is_jaunt_handoff_text(&turn.text)
        {
            let trimmed = turn.text.trim();
            if state.original_goal.is_empty() && trimmed.len() >= 8 {
                state.original_goal = clip_goal(trimmed, 1200);
            }
            if is_substantive_goal(trimmed) || state.current_goal.is_empty() {
                state.current_goal = clip_goal(trimmed, 2000);
            }
        }

        // 2. Decisions & TODOs from user and assistant text (skip raw system prompts and handoff blocks)
        if matches!(turn.role, Role::User | Role::Assistant)
            && !turn.text.is_empty()
            && !is_jaunt_handoff_text(&turn.text)
        {
            extract_decisions_from_text(
                &turn.text,
                turn.role,
                turn.index,
                &mut seen_decisions,
                &mut state.decisions,
            );
            extract_todos_from_text(&turn.text, turn.index, &mut todo_map);
        }

        // 3. Tool calls: record reads, edits, shell commands
        for tc in &turn.tool_calls {
            let hint = extract_call_hint(tc);
            if !tc.id.is_empty() {
                call_index.insert(tc.id.clone(), (tc.name.clone(), tc.kind, hint.clone()));
            }

            match tc.kind {
                ToolKind::ReadFile => {
                    if let Some((path, range)) = extract_read_target(tc) {
                        let entry = read_map
                            .entry(path)
                            .or_insert_with(|| (Vec::new(), 0, turn.index));
                        if let Some(r) = range {
                            entry.0.push(r);
                        }
                        entry.1 += 1;
                        entry.2 = turn.index;
                    }
                }
                ToolKind::EditFile => {
                    for (path, summary) in extract_edit_targets(tc) {
                        let entry = edit_map
                            .entry(path)
                            .or_insert_with(|| (0, turn.index, None));
                        entry.0 += 1;
                        entry.1 = turn.index;
                        if summary.is_some() {
                            entry.2 = summary;
                        }
                    }
                }
                ToolKind::Shell => {
                    // Files written by the shell (`cat > f <<EOF`, `tee`, `sed -i`, python open(..,'w'))
                    for path in extract_shell_write_targets(&hint) {
                        let entry = edit_map
                            .entry(path)
                            .or_insert_with(|| (0, turn.index, None));
                        entry.0 += 1;
                        entry.1 = turn.index;
                        if entry.2.is_none() {
                            entry.2 = Some("written by shell command".to_string());
                        }
                    }
                    // Catch read/edit hints inside shell commands (e.g., `sed -n '1,80p' src/foo.rs`)
                    if let Some((path, range)) = extract_shell_read_hint(&hint) {
                        let entry = read_map
                            .entry(path)
                            .or_insert_with(|| (Vec::new(), 0, turn.index));
                        if let Some(r) = range {
                            entry.0.push(r);
                        }
                        entry.1 += 1;
                        entry.2 = turn.index;
                    }
                }
                _ => {}
            }
        }

        // 4. Tool results: detect failing commands & exact stderr/compiler error blocks
        for tr in &turn.tool_results {
            let (call_name, call_kind, cmd_hint) = call_index
                .get(&tr.tool_call_id)
                .cloned()
                .unwrap_or_else(|| (tr.tool_name.clone(), tr.kind, String::new()));

            let detected_exit = tr.exit_code.or_else(|| detect_exit_code(&tr.content));
            let failed = tr.is_error
                || detected_exit.is_some_and(|c| c != 0)
                || (call_kind == ToolKind::Shell && has_hard_error_signature(&tr.content));

            // A later successful run of the same command (or a broad passing run of the same
            // test/build suite) resolves its earlier failures so stale errors don't crowd the
            // handoff and mislead the next agent.
            if !failed && call_kind == ToolKind::Shell && !cmd_hint.is_empty() {
                let may_resolve_seeded = position >= newer_than_header_from;
                let mut resolved_keys: HashSet<String> = HashSet::new();
                state.failing_commands.retain(|f| {
                    let k = command_key(&f.command);
                    let matches = command_resolves(&cmd_hint, &f.command);
                    let keep =
                        !matches || (seeded_failure_keys.contains(&k) && !may_resolve_seeded);
                    if !keep {
                        resolved_keys.insert(failure_key(&f.command, &f.error_output));
                    }
                    keep
                });
                if !resolved_keys.is_empty() {
                    seen_failures.retain(|k| !resolved_keys.contains(k));
                }
            }

            if failed {
                let error_excerpt = extract_error_block(&tr.content, 2400);
                if !error_excerpt.trim().is_empty() {
                    let command = if !cmd_hint.is_empty() {
                        cmd_hint
                    } else {
                        extract_command_from_output(&tr.content)
                            .unwrap_or_else(|| call_name.clone())
                    };
                    let dedup_key = failure_key(&command, &error_excerpt);
                    if seen_failures.insert(dedup_key) {
                        state.failing_commands.push(FailingCommand {
                            command,
                            tool_name: call_name,
                            exit_code: detected_exit,
                            error_output: error_excerpt,
                            turn_index: turn.index,
                        });
                    }
                }
            }
        }
    }

    // Finalize deduplicated file-read ledger with merged line ranges
    state.files_read = read_map
        .into_iter()
        .map(|(path, (mut ranges, read_count, last_turn))| {
            ranges = merge_line_ranges(ranges);
            FileLedgerEntry {
                path,
                line_ranges: ranges,
                read_count,
                last_turn,
            }
        })
        .collect();

    // Finalize modified files ledger
    state.files_edited = edit_map
        .into_iter()
        .map(|(path, (edit_count, last_turn, summary))| FileEditEntry {
            path,
            edit_count,
            last_turn,
            summary,
        })
        .collect();

    // Finalize TODOs (preserve chronological order, open first when rendering)
    let mut todos: Vec<TodoItem> = todo_map.into_values().collect();
    todos.sort_by_key(|t| (t.completed, t.turn_index));
    state.todos = todos;

    // Keep decisions bounded to highest-signal entries (latest 20)
    if state.decisions.len() > 20 {
        let keep_from = state.decisions.len() - 20;
        state.decisions = state.decisions.split_off(keep_from);
    }

    // Keep failing commands focused on the most recent 10 unique failures (preserving every distinct error)
    if state.failing_commands.len() > 10 {
        let keep_from = state.failing_commands.len() - 10;
        state.failing_commands = state.failing_commands.split_off(keep_from);
    }

    // Attach live git diff snapshot if requested and cwd is a git repo
    if attach_git_diff
        && !bundle.cwd.as_os_str().is_empty()
        && let Ok(Some(snap)) = capture_git_snapshot(&bundle.cwd, max_git_diff_bytes)
    {
        // Ensure dirty tracked files also appear in files_edited ledger
        let mut known_edits: HashSet<String> = state
            .files_edited
            .iter()
            .map(|e| normalize_path_key(&e.path, &snap.repo_root))
            .collect();
        let last_turn = bundle.turns.len().saturating_sub(1);
        for f in snap.modified_files.iter().chain(snap.staged_files.iter()) {
            let norm = normalize_path_key(f, &snap.repo_root);
            if known_edits.insert(norm) {
                state.files_edited.push(FileEditEntry {
                    path: f.clone(),
                    edit_count: 1,
                    last_turn,
                    summary: Some("dirty working tree".to_string()),
                });
            }
        }
        state.git_snapshot = Some(snap);
    }

    if state.current_goal.is_empty() {
        state.current_goal = state.original_goal.clone();
    }

    state
}

/// Perform deterministic, zero-LLM, token-budgeted compaction on a `JauntBundle`.
/// Zero-copy over discarded/folded tool outputs so 50MB transcripts compact in milliseconds!
pub fn compact_bundle(raw: &JauntBundle, opts: &CompactOptions) -> JauntBundle {
    let original_tokens = if raw.stats.total > 0 || raw.turns.is_empty() {
        raw.stats.total
    } else {
        raw.turns.iter().map(Turn::estimated_tokens).sum()
    };
    let original_turns = raw.turns.len();
    // In fit mode only the newest earlier handoff is kept (it already carries the older ones' state).
    let last_handoff_idx = raw
        .turns
        .iter()
        .rposition(|t| is_jaunt_handoff_text(&t.text));
    // Measure tokens after dropping bulky system prompts and hidden thinking so sessions whose
    // real conversation already fits the budget pass through cleanly without needless folding.
    let post_strip_tokens: usize = raw
        .turns
        .iter()
        .enumerate()
        .map(|(idx, t)| {
            if opts.drop_system_prompts && t.role == Role::System {
                return 0;
            }
            if is_jaunt_handoff_text(&t.text) && Some(idx) != last_handoff_idx {
                return 0;
            }
            let mut tok = t.estimated_tokens();
            if opts.strip_thinking
                && let Some(ref th) = t.thinking
                && !th.is_empty()
            {
                let keep_tail_th = idx + 2 >= original_turns && estimate_tokens(th) <= 120;
                if !keep_tail_th {
                    tok = tok.saturating_sub(estimate_tokens(th));
                }
            }
            tok
        })
        .sum();
    // A session whose post-strip turns already fit the budget is passed through: nothing is folded
    // or shortened and the header is slim, because a full summary would only repeat the transcript.
    let fits = post_strip_tokens + 400 <= opts.budget_tokens;

    // Scale git diff byte cap to never exceed ~35% of the requested token budget
    let budget_diff_bytes = (opts.budget_tokens.saturating_mul(4) * 35 / 100).max(1024);
    let max_diff_bytes = opts.max_git_diff_bytes.min(budget_diff_bytes);

    // Phase 1: Losslessly extract critical state before folding/pruning
    let mut state = extract_state(raw, opts.attach_git_diff, max_diff_bytes);

    let deduped_file_reads: usize = state
        .files_read
        .iter()
        .map(|e| e.read_count.saturating_sub(1) as usize)
        .sum();

    // Phase 2: Build compacted turns WITHOUT cloning bulky discarded tool outputs or thinking blocks!
    let mut folded_tool_outputs = 0usize;
    let mut stripped_thinking_blocks = 0usize;

    let mut processed_turns: Vec<Turn> = Vec::with_capacity(raw.turns.len());
    let total_turns = raw.turns.len();
    // The newest tool outputs describe the live state (last command run, last check); keep their
    // head and tail instead of folding them to one line. Older outputs are folded.
    const RECENT_UNFOLDED_RESULTS: usize = 6;
    const RECENT_RESULT_MAX_CHARS: usize = 1600;
    let total_results: usize = raw.turns.iter().map(|t| t.tool_results.len()).sum();
    let mut result_seq = 0usize;

    for (idx, turn) in raw.turns.iter().enumerate() {
        if opts.drop_system_prompts && turn.role == Role::System {
            continue;
        }
        // Skip previous jaunt handoff envelopes because we emit a fresh consolidated one, except when
        // the whole session fits: then the slim header has no state sections and the old header is
        // the only carrier of earlier state (multi-hop), so it stays.
        if is_jaunt_handoff_text(&turn.text) && (!fits || Some(idx) != last_handoff_idx) {
            continue;
        }

        let is_tail = idx + opts.preserve_recent_turns >= total_turns;

        // Strip bulky thinking blocks without cloning them
        let thinking = match &turn.thinking {
            Some(th) if !th.is_empty() => {
                if opts.strip_thinking {
                    if is_tail && idx + 2 >= total_turns && estimate_tokens(th) <= 120 {
                        Some(th.clone())
                    } else {
                        stripped_thinking_blocks += 1;
                        None
                    }
                } else {
                    Some(th.clone())
                }
            }
            _ => None,
        };

        // Compact overly bulky EditFile / Write tool-call arguments without stringifying small args.
        // Keep the final 2 turns' tool calls unfolded (within a safe ceiling) so final edits or
        // completion tool payloads are never truncated away.
        let is_final_pair = idx + 2 >= total_turns;
        let final_arg_cap = (opts.budget_tokens / 3).max(600);
        let mut tool_calls = Vec::with_capacity(turn.tool_calls.len());
        for tc in &turn.tool_calls {
            let arg_toks = if tc.raw_tokens > 0 {
                tc.raw_tokens
            } else {
                estimate_json_tokens(&tc.arguments)
            };
            let keep_final_unfolded = is_final_pair && arg_toks <= final_arg_cap;
            if arg_toks > 180 && !fits && !keep_final_unfolded {
                tool_calls.push(ToolCall {
                    id: tc.id.clone(),
                    name: tc.name.clone(),
                    kind: tc.kind,
                    arguments: compact_tool_call_args(tc),
                    raw_tokens: 0,
                });
            } else {
                tool_calls.push(tc.clone());
            }
        }

        // Smart tool-output folding WITHOUT cloning raw 25KB passing tool output buffers!
        let mut tool_results = Vec::with_capacity(turn.tool_results.len());
        for tr in &turn.tool_results {
            result_seq += 1;
            let recent_result = result_seq + RECENT_UNFOLDED_RESULTS > total_results;
            if opts.fold_tool_outputs && !fits {
                let raw_tok = if tr.original_tokens > 0 {
                    tr.original_tokens
                } else {
                    estimate_tokens(&tr.content)
                };

                let failed = tr.is_error
                    || tr.exit_code.is_some_and(|c| c != 0)
                    || (tr.kind == ToolKind::Shell && has_hard_error_signature(&tr.content));

                let (content, folded) = if failed {
                    if raw_tok > 350 {
                        let extracted = extract_error_block(&tr.content, 2000);
                        if estimate_tokens(&extracted) < raw_tok {
                            folded_tool_outputs += 1;
                            (extracted, true)
                        } else {
                            (tr.content.clone(), false)
                        }
                    } else {
                        (tr.content.clone(), false)
                    }
                } else if recent_result && tr.kind != ToolKind::ReadFile {
                    // File reads stay folded: the File Ledger records them and the file is on disk.
                    if tr.content.len() > RECENT_RESULT_MAX_CHARS {
                        folded_tool_outputs += 1;
                        (clip_head_tail(&tr.content, RECENT_RESULT_MAX_CHARS), true)
                    } else {
                        (tr.content.clone(), false)
                    }
                } else if raw_tok > 70 {
                    folded_tool_outputs += 1;
                    (fold_passing_tool_output(tr, raw_tok), true)
                } else {
                    (tr.content.clone(), false)
                };

                tool_results.push(ToolResult {
                    tool_call_id: tr.tool_call_id.clone(),
                    tool_name: tr.tool_name.clone(),
                    kind: tr.kind,
                    content,
                    is_error: tr.is_error,
                    exit_code: tr.exit_code,
                    duration_ms: tr.duration_ms,
                    folded,
                    original_tokens: raw_tok,
                });
            } else {
                tool_results.push(tr.clone());
            }
        }

        // Trim verbose intermediate assistant walls of text on older turns
        let text = if !fits
            && !is_tail
            && turn.role == Role::Assistant
            && estimate_tokens(&turn.text) > 220
        {
            summarize_older_assistant_text(&turn.text, 600)
        } else {
            turn.text.clone()
        };

        processed_turns.push(Turn {
            index: turn.index,
            role: turn.role,
            timestamp: turn.timestamp.clone(),
            text,
            thinking,
            tool_calls,
            tool_results,
            usage: turn.usage.clone(),
        });
    }

    // Phase 3: Strict token-budget allocation with Tier-1 critical state protection
    // Measure Tier-1 handoff briefing cost first, progressively bounding secondary lists
    // (long historical read ledgers, huge diffs, oldest errors) so `--budget` is NEVER breached!
    let mut handoff_md = if fits {
        render_slim_header(raw, &state)
    } else {
        render_handoff_markdown(raw, &state)
    };
    let mut handoff_tokens = estimate_tokens(&handoff_md);

    let handoff_ceiling = (opts.budget_tokens * 75 / 100)
        .max(500)
        .min(opts.budget_tokens);
    if handoff_tokens > handoff_ceiling {
        // Step 3a: Keep the most recently read files if a huge session read 100+ files
        if state.files_read.len() > 24 {
            state
                .files_read
                .sort_by_key(|a| std::cmp::Reverse(a.last_turn));
            state.files_read.truncate(24);
            state.files_read.sort_by(|a, b| a.path.cmp(&b.path));
        }
        // Step 3b: Cap git diff hunks cleanly
        if let Some(ref mut snap) = state.git_snapshot {
            let max_diff_chars = (handoff_ceiling / 2).saturating_mul(3).max(400);
            snap.diff_hunks =
                crate::git_state::truncate_diff_cleanly(&snap.diff_hunks, max_diff_chars);
        }
        handoff_md = if fits {
            render_slim_header(raw, &state)
        } else {
            render_handoff_markdown(raw, &state)
        };
        handoff_tokens = estimate_tokens(&handoff_md);
    }

    // Step 3c: If an extreme multi-hour session (e.g. 1,400 turns, 60 modified files, 10 huge errors)
    // still exceeds budget, progressively trim oldest errors/edits/decisions while preserving the LATEST!
    if handoff_tokens > opts.budget_tokens {
        if fits {
            if let Some(ref mut snap) = state.git_snapshot {
                let max_diff_chars = (opts.budget_tokens / 3).saturating_mul(3).max(200);
                snap.diff_hunks =
                    crate::git_state::truncate_diff_cleanly(&snap.diff_hunks, max_diff_chars);
            }
            handoff_md = render_slim_header(raw, &state);
            handoff_tokens = estimate_tokens(&handoff_md);
        } else {
            if state.failing_commands.len() > 4 {
                let keep_from = state.failing_commands.len() - 4;
                state.failing_commands = state.failing_commands.split_off(keep_from);
            }
            for fc in &mut state.failing_commands {
                if fc.error_output.len() > 1200 {
                    fc.error_output = extract_error_block(&fc.error_output, 1200);
                }
            }
            if state.files_edited.len() > 30 {
                state
                    .files_edited
                    .sort_by_key(|a| std::cmp::Reverse(a.last_turn));
                state.files_edited.truncate(30);
                state.files_edited.sort_by(|a, b| a.path.cmp(&b.path));
            }
            if state.decisions.len() > 12 {
                let keep_from = state.decisions.len() - 12;
                state.decisions = state.decisions.split_off(keep_from);
            }
            handoff_md = render_handoff_markdown(raw, &state);
            handoff_tokens = estimate_tokens(&handoff_md);
        }
    }

    // Step 3d: Final strict ceiling guarantee — never exceed `opts.budget_tokens`
    if handoff_tokens > opts.budget_tokens && opts.budget_tokens >= 200 {
        let max_bytes = opts.budget_tokens.saturating_mul(3);
        handoff_md = safe_truncate_utf8(&handoff_md, max_bytes);
        handoff_md.push_str("\n... [handoff capped to strict --budget ceiling]\n");
        handoff_tokens = estimate_tokens(&handoff_md);
    }

    // Select turns fitting inside remaining budget:
    // Priority:
    // 1. Recent active tail turns (newest -> oldest) that contain user prompts, assistant replies, or failing tool results
    // 2. Any earlier failing tool turn not already in tail
    // 3. Earlier user turns if room remains
    let remaining_budget = opts.budget_tokens.saturating_sub(handoff_tokens + 16);
    let mut selected_turns = select_turns_within_budget(
        &processed_turns,
        remaining_budget,
        opts.preserve_recent_turns,
    );
    expand_with_spare_budget(&mut selected_turns, raw, remaining_budget);

    repair_tool_pairs(&mut selected_turns);
    // Record how many earlier turns follow the header, so a later hop knows they predate it.
    handoff_md.push_str(&format!("\n{}{} -->\n", KEPT_MARKER, selected_turns.len()));

    // Re-index selected turns cleanly (turn 0 is the structured handoff turn, followed by kept turns)
    let mut final_turns = Vec::with_capacity(selected_turns.len() + 1);
    final_turns.push(Turn {
        index: 0,
        role: Role::User,
        timestamp: raw.updated_at.clone().or_else(|| raw.created_at.clone()),
        text: handoff_md,
        thinking: None,
        tool_calls: Vec::new(),
        tool_results: Vec::new(),
        usage: None,
    });
    for (i, mut t) in selected_turns.into_iter().enumerate() {
        t.index = i + 1;
        final_turns.push(t);
    }

    let attached_git_diff_bytes = state
        .git_snapshot
        .as_ref()
        .map(|s| s.diff_hunks.len())
        .unwrap_or(0);

    let mut out = JauntBundle {
        schema_version: raw.schema_version,
        source_harness: raw.source_harness,
        session_id: raw.session_id.clone(),
        source_path: raw.source_path.clone(),
        cwd: raw.cwd.clone(),
        git_branch: state
            .git_snapshot
            .as_ref()
            .and_then(|g| g.branch.clone())
            .or_else(|| raw.git_branch.clone()),
        model: raw.model.clone(),
        created_at: raw.created_at.clone(),
        updated_at: raw.updated_at.clone(),
        parse_warnings: raw.parse_warnings,
        turns: final_turns,
        state,
        stats: Default::default(),
        compaction: None,
    };

    out.recompute_stats();
    enforce_budget(&mut out, opts.budget_tokens);
    let compacted_tokens = out.stats.total;
    let saved_tokens = original_tokens.saturating_sub(compacted_tokens);
    let reduction_pct = if original_tokens > 0 {
        (saved_tokens as f64 / original_tokens as f64) * 100.0
    } else {
        0.0
    };

    out.compaction = Some(CompactionReport {
        original_tokens,
        compacted_tokens,
        saved_tokens,
        reduction_pct,
        budget_tokens: opts.budget_tokens,
        original_turns,
        compacted_turns: out.turns.len(),
        folded_tool_outputs,
        stripped_thinking_blocks,
        deduped_file_reads,
        retained_failing_commands: out.state.failing_commands.len(),
        retained_modified_files: out.state.files_edited.len(),
        retained_decisions: out.state.decisions.len(),
        retained_todos: out.state.todos.iter().filter(|t| !t.completed).count(),
        attached_git_diff_bytes,
    });

    out
}

/// Facts about the very end of the session, so the next agent knows exactly where work stopped:
/// the latest user message, the last tool call and how it ended, and the agent's last words.
fn render_where_it_stopped(bundle: &JauntBundle, md: &mut String) {
    let turns: Vec<&Turn> = bundle
        .turns
        .iter()
        .filter(|t| !is_jaunt_handoff_text(&t.text))
        .collect();
    if turns.is_empty() {
        return;
    }
    let last_user = turns
        .iter()
        .rev()
        .find(|t| t.role == Role::User && !t.text.trim().is_empty());
    let last_call = turns
        .iter()
        .rev()
        .find_map(|t| t.tool_calls.last().map(|c| (t.index, c)));
    let last_assistant = turns
        .iter()
        .rev()
        .find(|t| t.role == Role::Assistant && !t.text.trim().is_empty());
    if last_user.is_none() && last_call.is_none() && last_assistant.is_none() {
        return;
    }
    md.push_str("\n## Where It Stopped\n");
    if let Some(u) = last_user {
        md.push_str(&format!(
            "- **Latest user message (turn {}):** {}\n",
            u.index,
            one_line_clip(&u.text, 700)
        ));
    }
    if let Some((idx, call)) = last_call {
        let hint = extract_call_hint(call);
        let shown = if hint.is_empty() {
            one_line_clip(&call.arguments.to_string(), 240)
        } else {
            one_line_clip(&hint, 240)
        };
        let result = turns
            .iter()
            .filter(|t| t.index >= idx)
            .flat_map(|t| t.tool_results.iter())
            .find(|r| r.tool_call_id == call.id);
        let outcome = match result {
            Some(r) => {
                let detected_exit = r.exit_code.or_else(|| detect_exit_code(&r.content));
                let failed = r.is_error
                    || detected_exit.is_some_and(|c| c != 0)
                    || (call.kind == ToolKind::Shell && has_hard_error_signature(&r.content));
                let last_line = r
                    .content
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(|l| one_line_clip(l, 160))
                    .unwrap_or_default();
                format!(
                    "{} — last output line: `{}`",
                    if failed { "FAILED" } else { "finished" },
                    last_line.replace('`', "'")
                )
            }
            None => "no result recorded (the session ended while it was running)".to_string(),
        };
        md.push_str(&format!(
            "- **Last tool call (turn {}):** `{}` `{}` → {}\n",
            idx,
            call.name,
            shown.replace('`', "'"),
            outcome
        ));
    }
    if let Some(a) = last_assistant {
        md.push_str(&format!(
            "- **Agent's last message (turn {}):** {}\n",
            a.index,
            one_line_clip(&a.text, 500)
        ));
    }
    let ended_on_completion = last_call.is_some_and(|(_, c)| is_completion_tool(&c.name));
    let ends_on_tool = turns
        .last()
        .is_some_and(|t| !t.tool_results.is_empty() || !t.tool_calls.is_empty());
    if ends_on_tool && !ended_on_completion {
        md.push_str("- The session ended in the middle of the agent's work on the latest user message: check the last tool result, then continue that request.\n");
    }
}

fn is_completion_tool(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    let short = lower.rsplit(':').next().unwrap_or(&lower);
    matches!(
        short,
        "finish"
            | "complete"
            | "done"
            | "submit"
            | "attempt_completion"
            | "task_complete"
            | "final_answer"
    )
}

/// Render the canonical structured `[JAUNT HANDOFF]` Markdown briefing.
/// Used both as the first context turn in native target sessions and for `jaunt to markdown`.
pub fn render_handoff_markdown(bundle: &JauntBundle, state: &ExtractedState) -> String {
    let mut md = String::with_capacity(4096);
    md.push_str("# [JAUNT HANDOFF] Session Checkpoint\n\n");
    md.push_str(&format!(
        "- **Source Harness:** {} (`{}`)\n",
        bundle.source_harness.display_name(),
        bundle.source_harness.slug()
    ));
    md.push_str(&format!("- **Session ID:** `{}`\n", bundle.session_id));
    md.push_str(&format!("- **Workspace:** `{}`\n", bundle.cwd.display()));
    if let Some(ref b) = bundle
        .git_branch
        .as_ref()
        .or_else(|| state.git_snapshot.as_ref().and_then(|g| g.branch.as_ref()))
    {
        md.push_str(&format!("- **Git Branch:** `{}`\n", b));
    }
    if let Some(ref m) = bundle.model {
        md.push_str(&format!("- **Previous Model:** `{}`\n", m));
    }

    md.push_str("\n## Current Goal\n");
    if !state.current_goal.is_empty() {
        md.push_str(&state.current_goal);
        md.push('\n');
        if !state.original_goal.is_empty() && state.original_goal != state.current_goal {
            md.push_str(&format!("\n*Original request:* {}\n", state.original_goal));
        }
    } else {
        md.push_str("(Continue from the latest active turn below.)\n");
    }

    if !state.files_edited.is_empty() {
        md.push_str("\n## Modified Files\n");
        for f in &state.files_edited {
            if let Some(ref sum) = f.summary {
                md.push_str(&format!(
                    "- `{}` ({} edits — {})\n",
                    f.path, f.edit_count, sum
                ));
            } else {
                md.push_str(&format!("- `{}` ({} edits)\n", f.path, f.edit_count));
            }
        }
    }

    if !state.failing_commands.is_empty() {
        md.push_str("\n## Failing Commands & Errors\n");
        for fc in &state.failing_commands {
            let code_str = fc
                .exit_code
                .map(|c| format!(" (exit {})", c))
                .unwrap_or_default();
            md.push_str(&format!(
                "### `{}`{}\n```text\n{}\n```\n",
                one_line_clip(&fc.command, 160),
                code_str,
                fc.error_output.trim_end()
            ));
        }
    }

    if !state.decisions.is_empty() {
        md.push_str("\n## Verified Decisions & Constraints\n");
        for d in &state.decisions {
            md.push_str(&format!("- {}\n", d.text));
        }
    }

    let open_todos: Vec<&TodoItem> = state.todos.iter().filter(|t| !t.completed).collect();
    if !open_todos.is_empty() {
        md.push_str("\n## Open TODOs\n");
        for t in open_todos {
            md.push_str(&format!("- [ ] {}\n", t.text));
        }
    }

    if !state.files_read.is_empty() {
        md.push_str("\n## Files Read Ledger (Deduplicated)\n");
        for f in &state.files_read {
            if f.line_ranges.is_empty() {
                md.push_str(&format!("- `{}` (read {}x)\n", f.path, f.read_count));
            } else {
                let ranges = f
                    .line_ranges
                    .iter()
                    .map(|(a, b)| format!("L{}-L{}", a, b))
                    .collect::<Vec<_>>()
                    .join(", ");
                md.push_str(&format!(
                    "- `{}` [{}] (read {}x)\n",
                    f.path, ranges, f.read_count
                ));
            }
        }
    }

    render_where_it_stopped(bundle, &mut md);
    render_git_section(state, &mut md);
    md
}

/// Header used when the whole session fits the budget: who/where, plus the live dirty diff.
pub fn render_slim_header(bundle: &JauntBundle, state: &ExtractedState) -> String {
    let mut md = String::with_capacity(1024);
    md.push_str("# [JAUNT HANDOFF] Session Checkpoint\n\n");
    md.push_str(&format!(
        "- **Source Harness:** {} (`{}`)\n- **Session ID:** `{}`\n- **Workspace:** `{}`\n",
        bundle.source_harness.display_name(),
        bundle.source_harness.slug(),
        bundle.session_id,
        bundle.cwd.display()
    ));
    if let Some(b) = bundle
        .git_branch
        .as_ref()
        .or_else(|| state.git_snapshot.as_ref().and_then(|g| g.branch.as_ref()))
    {
        md.push_str(&format!("- **Git Branch:** `{}`\n", b));
    }
    if let Some(ref m) = bundle.model {
        md.push_str(&format!("- **Previous Model:** `{}`\n", m));
    }
    md.push_str("\nThe whole session fits the token budget, so it follows unchanged (only hidden reasoning was removed). Continue from its last turn.\n");
    render_git_section(state, &mut md);
    md
}

fn render_git_section(state: &ExtractedState, md: &mut String) {
    if let Some(ref snap) = state.git_snapshot
        && snap.is_dirty
    {
        md.push_str("\n## Dirty Working Tree (git diff)\n");
        if !snap.untracked_files.is_empty() {
            md.push_str(&format!(
                "Untracked files: {}\n",
                snap.untracked_files
                    .iter()
                    .map(|f| format!("`{f}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !snap.binary_files.is_empty() {
            md.push_str(&format!(
                "Binary modified files: {}\n",
                snap.binary_files
                    .iter()
                    .map(|f| format!("`{f}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !snap.diff_stat.is_empty() {
            md.push_str(&format!("```text\n{}\n```\n", snap.diff_stat));
        }
        if !snap.diff_hunks.is_empty() {
            md.push_str(&format!("```diff\n{}\n```\n", snap.diff_hunks.trim_end()));
        }
    }
}

// ---------------------------------------------------------------------------
// Internal helpers (zero-regex, fast byte/line scanning)
// ---------------------------------------------------------------------------

/// Spend budget left after turn selection on detail that folding removed, newest first:
/// folded (passing) tool outputs come back as head+tail clips, and shortened older assistant
/// text comes back in full. Each item is capped so one huge output cannot take everything.
fn expand_with_spare_budget(selected: &mut [Turn], raw: &JauntBundle, budget: usize) {
    const MAX_EXPAND_CHARS: usize = 4000;
    let mut used: usize = selected.iter().map(|t| t.estimated_tokens()).sum();
    if used + 50 >= budget {
        return;
    }
    let raw_by_index: HashMap<usize, &Turn> = raw.turns.iter().map(|t| (t.index, t)).collect();
    for t in selected.iter_mut().rev() {
        if used + 50 >= budget {
            break;
        }
        let Some(rt) = raw_by_index.get(&t.index) else {
            continue;
        };
        if t.role == Role::Assistant && rt.text.len() > t.text.len() {
            let spare_chars = (budget - used).saturating_mul(3);
            let full = if rt.text.len() > MAX_EXPAND_CHARS.max(t.text.len()) {
                clip_head_tail(&rt.text, MAX_EXPAND_CHARS)
            } else {
                rt.text.clone()
            };
            let delta = estimate_tokens(&full).saturating_sub(estimate_tokens(&t.text));
            if full.len() <= t.text.len() + spare_chars && used + delta <= budget {
                t.text = full;
                used += delta;
            }
        }
        for (ci, tc) in t.tool_calls.iter_mut().enumerate() {
            let orig = if !tc.id.is_empty() {
                rt.tool_calls.iter().find(|o| o.id == tc.id)
            } else {
                rt.tool_calls.get(ci).filter(|o| o.name == tc.name)
            };
            let Some(orig) = orig else {
                continue;
            };
            let cur_tok = estimate_json_tokens(&tc.arguments);
            let orig_tok = if orig.raw_tokens > 0 {
                orig.raw_tokens
            } else {
                estimate_json_tokens(&orig.arguments)
            };
            if orig_tok > cur_tok && orig_tok <= 1200 {
                let delta = orig_tok - cur_tok;
                if used + delta <= budget {
                    tc.arguments = orig.arguments.clone();
                    tc.raw_tokens = orig_tok;
                    used += delta;
                }
            }
        }
        for tr in t.tool_results.iter_mut() {
            if !tr.folded
                || tr.kind == ToolKind::ReadFile
                || tr.is_error
                || tr.exit_code.is_some_and(|c| c != 0)
            {
                continue;
            }
            let Some(orig) = rt
                .tool_results
                .iter()
                .find(|o| o.tool_call_id == tr.tool_call_id && o.tool_name == tr.tool_name)
            else {
                continue;
            };
            if has_hard_error_signature(&orig.content) {
                continue;
            }
            let spare_chars = budget.saturating_sub(used).saturating_mul(3);
            let cap = MAX_EXPAND_CHARS.min(spare_chars + tr.content.len());
            if cap <= tr.content.len() + 80 {
                continue;
            }
            let expanded = clip_head_tail(&orig.content, cap);
            let delta = estimate_tokens(&expanded).saturating_sub(estimate_tokens(&tr.content));
            if used + delta <= budget {
                tr.folded = expanded.len() < orig.content.len();
                tr.content = expanded;
                used += delta;
            }
        }
    }
}

/// Native session formats are replayed to model APIs that reject a tool result without its call and
/// (except at the very end) a call without its result. Damaged or truncated logs can contain both,
/// so: results whose call is missing are dropped, and calls whose result is missing get a short
/// placeholder result (unless they are in the final turn, where the session simply stopped).
fn repair_tool_pairs(turns: &mut Vec<Turn>) {
    // Walk left-to-right so a tool_result is only valid if its tool_call appeared at or before
    // this turn (real APIs reject a tool_result before its tool_use, and front-to-back budget
    // trimming relies on results never preceding their call).
    let mut seen_calls: HashSet<String> = HashSet::new();
    let mut answered: HashSet<String> = HashSet::new();
    for t in turns.iter_mut() {
        for c in &t.tool_calls {
            if !c.id.is_empty() {
                seen_calls.insert(c.id.clone());
            }
        }
        let mut kept_results = Vec::with_capacity(t.tool_results.len());
        for r in t.tool_results.drain(..) {
            if r.tool_call_id.is_empty() {
                if !r.content.trim().is_empty() {
                    if !t.text.is_empty() {
                        t.text.push('\n');
                    }
                    t.text
                        .push_str(&format!("[tool output ({})]: {}", r.tool_name, r.content));
                }
            } else if seen_calls.contains(&r.tool_call_id) {
                answered.insert(r.tool_call_id.clone());
                kept_results.push(r);
            }
        }
        t.tool_results = kept_results;
        if t.role == Role::Tool && t.tool_results.is_empty() && !t.text.trim().is_empty() {
            t.role = Role::User;
        }
    }
    let mut i = 0;
    while i + 1 < turns.len() {
        let missing: Vec<(String, String, ToolKind)> = turns[i]
            .tool_calls
            .iter()
            .filter(|c| !c.id.is_empty() && !answered.contains(&c.id))
            .map(|c| (c.id.clone(), c.name.clone(), c.kind))
            .collect();
        if !missing.is_empty() {
            let results: Vec<ToolResult> = missing
                .into_iter()
                .map(|(id, name, kind)| {
                    answered.insert(id.clone());
                    ToolResult {
                        tool_call_id: id,
                        tool_name: name,
                        kind,
                        content: "[no result recorded in the original session]".to_string(),
                        is_error: false,
                        exit_code: None,
                        duration_ms: None,
                        folded: true,
                        original_tokens: 0,
                    }
                })
                .collect();
            let idx = turns[i].index;
            turns.insert(
                i + 1,
                Turn {
                    index: idx,
                    role: Role::Tool,
                    timestamp: turns[i].timestamp.clone(),
                    text: String::new(),
                    thinking: None,
                    tool_calls: Vec::new(),
                    tool_results: results,
                    usage: None,
                },
            );
            i += 1;
        }
        i += 1;
    }
    // drop turns that became empty
    turns.retain(|t| {
        !(t.text.trim().is_empty()
            && t.thinking.is_none()
            && t.tool_calls.is_empty()
            && t.tool_results.is_empty())
    });
}

/// Exact per-turn token contribution matching `JauntBundle::recompute_stats()`.
fn turn_stats_tokens(t: &Turn) -> usize {
    let mut total = estimate_tokens(&t.text);
    if let Some(ref th) = t.thinking {
        total += estimate_tokens(th);
    }
    for tc in &t.tool_calls {
        total += if tc.raw_tokens > 0 {
            tc.raw_tokens
        } else {
            estimate_tokens(&tc.name) + estimate_json_tokens(&tc.arguments)
        };
    }
    for tr in &t.tool_results {
        total += estimate_tokens(&tr.content);
    }
    total
}

/// Last line of defence for `--budget`: single-pass O(N) drop of oldest kept turns (each tool call
/// together with its results), then exact binary-searched header trim if still over budget.
/// Guarantees `out.stats.total <= budget` for every budget (including 0) and keeps the header's
/// kept-turns marker accurate before any final header trim.
fn enforce_budget(out: &mut JauntBundle, budget: usize) {
    if out.stats.total <= budget {
        return;
    }

    let n = out.turns.len();
    let mut running = out.stats.total;
    let mut dropped_turn = vec![false; n];
    let mut dropped_result: Vec<Vec<bool>> = out
        .turns
        .iter()
        .map(|t| vec![false; t.tool_results.len()])
        .collect();

    // Map tool_call_id -> [(turn_idx, result_idx)] and count surviving calls per ID so dropping a
    // call only drops its results once no later surviving turn still references the same call ID.
    let mut call_counts: HashMap<String, usize> = HashMap::new();
    let mut result_owners: HashMap<String, Vec<(usize, usize)>> = HashMap::new();
    for (ti, t) in out.turns.iter().enumerate().skip(1) {
        for tc in &t.tool_calls {
            if !tc.id.is_empty() {
                *call_counts.entry(tc.id.clone()).or_insert(0) += 1;
            }
        }
        for (ri, r) in t.tool_results.iter().enumerate() {
            if !r.tool_call_id.is_empty() {
                result_owners
                    .entry(r.tool_call_id.clone())
                    .or_default()
                    .push((ti, ri));
            }
        }
    }

    for idx in 1..n {
        if running <= budget {
            break;
        }
        if dropped_turn[idx] {
            continue;
        }
        dropped_turn[idx] = true;
        // Subtract this turn's remaining (not-yet-dropped) tokens.
        let t = &out.turns[idx];
        let mut t_tok = estimate_tokens(&t.text);
        if let Some(ref th) = t.thinking {
            t_tok += estimate_tokens(th);
        }
        for tc in &t.tool_calls {
            t_tok += if tc.raw_tokens > 0 {
                tc.raw_tokens
            } else {
                estimate_tokens(&tc.name) + estimate_json_tokens(&tc.arguments)
            };
        }
        for (ri, tr) in t.tool_results.iter().enumerate() {
            if !dropped_result[idx][ri] {
                dropped_result[idx][ri] = true;
                t_tok += estimate_tokens(&tr.content);
            }
        }
        running = running.saturating_sub(t_tok);

        for tc in &t.tool_calls {
            if tc.id.is_empty() {
                continue;
            }
            let remaining = call_counts
                .get_mut(&tc.id)
                .map(|c| {
                    *c = c.saturating_sub(1);
                    *c
                })
                .unwrap_or(0);
            if remaining == 0
                && let Some(owners) = result_owners.get(&tc.id)
            {
                for &(ti, ri) in owners {
                    if !dropped_turn[ti] && !dropped_result[ti][ri] {
                        dropped_result[ti][ri] = true;
                        let r_tok = estimate_tokens(&out.turns[ti].tool_results[ri].content);
                        running = running.saturating_sub(r_tok);
                    }
                }
            }
        }
    }

    // Rebuild surviving turns in one linear pass, skipping turns whose tool results were all dropped.
    let mut rebuilt = Vec::with_capacity(n);
    for (i, mut t) in out.turns.drain(..).enumerate() {
        if i == 0 {
            rebuilt.push(t);
            continue;
        }
        if dropped_turn[i] {
            continue;
        }
        if dropped_result[i].iter().any(|&d| d) {
            let flags = &dropped_result[i];
            let mut kept_res = Vec::with_capacity(t.tool_results.len());
            for (ri, r) in t.tool_results.into_iter().enumerate() {
                if !flags[ri] {
                    kept_res.push(r);
                }
            }
            t.tool_results = kept_res;
        }
        if t.text.trim().is_empty()
            && t.thinking.is_none()
            && t.tool_calls.is_empty()
            && t.tool_results.is_empty()
        {
            continue;
        }
        rebuilt.push(t);
    }
    out.turns = rebuilt;

    // Update KEPT_MARKER on the header BEFORE trimming the header so updating it never exceeds budget.
    let kept = out.turns.len().saturating_sub(1);
    if let Some(h) = out.turns.first_mut()
        && let Some(i) = h.text.rfind(KEPT_MARKER)
    {
        h.text.truncate(i);
        h.text.push_str(&format!("{}{} -->\n", KEPT_MARKER, kept));
    }

    // If only the header remains and it still exceeds budget, binary-search an exact byte cap.
    if out.turns.len() == 1
        && let Some(h) = out.turns.first_mut()
        && turn_stats_tokens(h) > budget
    {
        if budget == 0 {
            h.text.clear();
        } else {
            let body = match h.text.rfind(KEPT_MARKER) {
                Some(i) => h.text[..i].trim_end(),
                None => h.text.as_str(),
            };
            let suffix = format!(
                "\n... [handoff capped to strict --budget ceiling]\n{}{} -->\n",
                KEPT_MARKER, kept
            );
            let use_suffix = estimate_tokens(&suffix) < budget;
            let suffix_str = if use_suffix { suffix.as_str() } else { "" };

            let mut lo = 0usize;
            let mut hi = body.len();
            let mut best = 0usize;
            while lo <= hi {
                let mid = lo + (hi - lo) / 2;
                let mut cand = safe_truncate_utf8(body, mid);
                cand.push_str(suffix_str);
                if estimate_tokens(&cand) <= budget {
                    best = mid;
                    lo = mid + 1;
                } else if mid == 0 {
                    break;
                } else {
                    hi = mid - 1;
                }
            }
            let mut capped = safe_truncate_utf8(body, best);
            capped.push_str(suffix_str);
            h.text = capped;
        }
    }

    for (i, t) in out.turns.iter_mut().enumerate() {
        t.index = i;
    }
    out.recompute_stats();
}

fn select_turns_within_budget(
    turns: &[Turn],
    remaining_budget: usize,
    preserve_recent_turns: usize,
) -> Vec<Turn> {
    if turns.is_empty() || remaining_budget < 40 {
        return Vec::new();
    }

    // Group an assistant turn that makes tool calls with the turns that carry its results, so a
    // call is never kept without its result (or the reverse) -- native APIs reject such orphans.
    let is_results_only = |t: &Turn| {
        t.text.trim().is_empty()
            && t.tool_calls.is_empty()
            && !t.tool_results.is_empty()
            && matches!(t.role, Role::Tool | Role::User)
    };
    let mut units: Vec<(usize, usize)> = Vec::new(); // [start, end)
    let mut i = 0;
    while i < turns.len() {
        let start = i;
        i += 1;
        if !turns[start].tool_calls.is_empty() {
            while i < turns.len() && is_results_only(&turns[i]) {
                i += 1;
            }
        }
        units.push((start, i));
    }
    let unit_tokens: Vec<usize> = units
        .iter()
        .map(|&(s, e)| turns[s..e].iter().map(|t| t.estimated_tokens()).sum())
        .collect();

    let mut chosen: Vec<bool> = vec![false; units.len()];
    let mut used = 0usize;
    let last_unit = units.len() - 1;

    // Pass 1: the recent tail window, newest first, so the latest state always wins.
    let tail_turn_start = turns.len().saturating_sub(preserve_recent_turns);
    for u in (0..units.len()).rev() {
        if units[u].1 <= tail_turn_start {
            break;
        }
        let tok = unit_tokens[u];
        if used + tok <= remaining_budget {
            chosen[u] = true;
            used += tok;
        } else if u == last_unit && remaining_budget.saturating_sub(used) >= 64 {
            // Keep the oversized latest unit; it is trimmed to the budget below.
            chosen[u] = true;
            used = remaining_budget;
            break;
        }
    }

    // Pass 2: earlier units with failing tool results.
    for u in (0..units.len()).rev() {
        if chosen[u] {
            continue;
        }
        let (s, e) = units[u];
        let has_failure = turns[s..e].iter().any(|t| {
            t.tool_results
                .iter()
                .any(|r| r.is_error || r.exit_code.is_some_and(|c| c != 0))
        });
        if has_failure && used + unit_tokens[u] <= remaining_budget {
            chosen[u] = true;
            used += unit_tokens[u];
        }
    }

    // Pass 3: fill the rest of the budget with the newest remaining units of any kind.
    for u in (0..units.len()).rev() {
        if !chosen[u] && used + unit_tokens[u] <= remaining_budget {
            chosen[u] = true;
            used += unit_tokens[u];
        }
    }

    let mut out = Vec::new();
    let mut running = 0usize;
    for (u, take) in chosen.into_iter().enumerate() {
        if !take {
            continue;
        }
        let (s, e) = units[u];
        for t in &turns[s..e] {
            let mut t = t.clone();
            let tok = t.estimated_tokens();
            if running + tok > remaining_budget && remaining_budget > running + 32 {
                let allowed_chars = (remaining_budget - running).saturating_mul(3);
                if t.text.len() > allowed_chars {
                    t.text = safe_truncate_utf8(&t.text, allowed_chars);
                    t.text.push_str("\n...[trimmed to budget]");
                }
                let per_result = allowed_chars / t.tool_results.len().max(1);
                for r in &mut t.tool_results {
                    if r.content.len() > per_result {
                        r.content = clip_head_tail(&r.content, per_result.max(200));
                        r.folded = true;
                    }
                }
            }
            running += t.estimated_tokens();
            out.push(t);
        }
    }
    out
}

const KEPT_MARKER: &str = "<!-- jaunt-kept-turns: ";
const LEGACY_KEPT_MARKER: &str = "<!-- relay-kept-turns: ";

/// Index of the first turn that is newer than the newest jaunt handoff in `turns` (0 if none).
fn handoff_history_end(turns: &[Turn]) -> usize {
    let Some(pos) = turns.iter().rposition(|t| is_jaunt_handoff_text(&t.text)) else {
        return 0;
    };
    let text = &turns[pos].text;
    let kept = [KEPT_MARKER, LEGACY_KEPT_MARKER]
        .iter()
        .find_map(|marker| {
            text.rfind(marker).and_then(|i| {
                text[i + marker.len()..]
                    .split_whitespace()
                    .next()
                    .and_then(|n| n.parse::<usize>().ok())
            })
        })
        .unwrap_or(0);
    pos + 1 + kept
}

pub fn is_jaunt_handoff_text(s: &str) -> bool {
    let trimmed = s.trim_start();
    trimmed.starts_with("# [JAUNT HANDOFF]") || trimmed.starts_with("# [RELAY HANDOFF]")
}

/// Parse an embedded `# [JAUNT HANDOFF]` block back into `ExtractedState` so multi-hop
/// round-trips across all 5 harnesses retain 100% of critical state losslessly.
fn seed_state_from_existing_handoffs(turns: &[Turn], state: &mut ExtractedState) {
    for turn in turns {
        if !is_jaunt_handoff_text(&turn.text) {
            continue;
        }
        let mut section = "";
        let mut in_code_block = false;
        let mut code_lang = "";
        let mut current_fail_cmd: Option<(String, Option<i32>)> = None;
        let mut code_buf = String::new();
        let mut goal_lines: Vec<String> = Vec::new();
        let mut diff_stat_buf = String::new();
        let mut diff_hunks_buf = String::new();

        for line in turn.text.lines() {
            if let Some(rest) = line.strip_prefix("```") {
                if !in_code_block {
                    in_code_block = true;
                    code_lang = rest.trim();
                    code_buf.clear();
                } else {
                    in_code_block = false;
                    if section == "Failing Commands & Errors" {
                        if let Some((cmd, exit_code)) = current_fail_cmd.take() {
                            state.failing_commands.push(FailingCommand {
                                command: cmd,
                                tool_name: "shell".to_string(),
                                exit_code,
                                error_output: code_buf.trim_end().to_string(),
                                turn_index: turn.index,
                            });
                        }
                    } else if section == "Dirty Working Tree (git diff)" {
                        if code_lang == "diff" {
                            diff_hunks_buf = code_buf.trim_end().to_string();
                        } else {
                            diff_stat_buf = code_buf.trim_end().to_string();
                        }
                    }
                    code_buf.clear();
                }
                continue;
            }

            if in_code_block {
                code_buf.push_str(line);
                code_buf.push('\n');
                continue;
            }

            if let Some(h) = line.strip_prefix("## ") {
                section = h.trim();
                continue;
            }

            match section {
                "Current Goal" => {
                    if let Some(orig) = line.strip_prefix("*Original request:* ") {
                        if state.original_goal.is_empty() {
                            state.original_goal = orig.trim().to_string();
                        }
                    } else if !line.trim().is_empty() && !line.starts_with("(Continue from") {
                        goal_lines.push(line.trim().to_string());
                    }
                }
                "Modified Files" => {
                    if let Some(path) = extract_backticked_prefix(line) {
                        state.files_edited.push(FileEditEntry {
                            path,
                            edit_count: 1,
                            last_turn: turn.index,
                            summary: None,
                        });
                    }
                }
                "Failing Commands & Errors" => {
                    if let Some(rest) = line.strip_prefix("### ") {
                        let cmd = extract_backticked_prefix(rest)
                            .unwrap_or_else(|| rest.trim().to_string());
                        let exit_code = rest
                            .split("(exit ")
                            .nth(1)
                            .and_then(|s| s.split(')').next())
                            .and_then(|n| n.trim().parse::<i32>().ok());
                        current_fail_cmd = Some((cmd, exit_code));
                    }
                }
                "Verified Decisions & Constraints" => {
                    if let Some(item) = line.strip_prefix("- ") {
                        let text = item.trim();
                        if !text.is_empty() {
                            state.decisions.push(DecisionItem {
                                text: text.to_string(),
                                role: Role::Assistant,
                                turn_index: turn.index,
                            });
                        }
                    }
                }
                "Open TODOs" => {
                    if let Some(item) = line.strip_prefix("- [ ] ") {
                        state.todos.push(TodoItem {
                            text: item.trim().to_string(),
                            completed: false,
                            turn_index: turn.index,
                        });
                    }
                }
                "Files Read Ledger (Deduplicated)" => {
                    if let Some(path) = extract_backticked_prefix(line) {
                        let ranges = parse_ledger_ranges(line);
                        state.files_read.push(FileLedgerEntry {
                            path,
                            line_ranges: ranges,
                            read_count: 1,
                            last_turn: turn.index,
                        });
                    }
                }
                _ => {}
            }
        }

        if !goal_lines.is_empty() && state.current_goal.is_empty() {
            state.current_goal = goal_lines.join(" ");
            if state.original_goal.is_empty() {
                state.original_goal = state.current_goal.clone();
            }
        }
        if !diff_hunks_buf.is_empty() && state.git_snapshot.is_none() {
            state.git_snapshot = Some(crate::ir::GitSnapshot {
                repo_root: Default::default(),
                branch: None,
                head_commit: None,
                is_dirty: true,
                staged_files: Vec::new(),
                modified_files: Vec::new(),
                untracked_files: Vec::new(),
                binary_files: Vec::new(),
                diff_stat: diff_stat_buf,
                diff_hunks: diff_hunks_buf,
            });
        }
    }
}

fn extract_backticked_prefix(line: &str) -> Option<String> {
    let start = line.find('`')? + 1;
    let end = line[start..].find('`')? + start;
    let s = line[start..end].trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

fn parse_ledger_ranges(line: &str) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    let Some(start) = line.find('[') else {
        return out;
    };
    let Some(end_rel) = line[start + 1..].find(']') else {
        return out;
    };
    let inside = &line[start + 1..start + 1 + end_rel];
    for part in inside.split(',') {
        let p = part.trim();
        if let Some((a, b)) = p.split_once('-') {
            let a = a.trim().trim_start_matches('L').parse::<u32>().ok();
            let b = b.trim().trim_start_matches('L').parse::<u32>().ok();
            if let (Some(a), Some(b)) = (a, b) {
                out.push((a, b));
            }
        }
    }
    out
}

fn looks_like_file_path(t: &str) -> bool {
    !t.is_empty()
        && t.len() < 240
        && !t.starts_with('-')
        && !t.starts_with('&')
        && !t.starts_with('$')
        && !t.contains("$(")
        && !t.contains('*')
        && t != "/dev/null"
        && !t.starts_with("/dev/")
        && !t.starts_with("/tmp/")
        && (t.contains('.') || t.contains('/'))
        && t.chars()
            .all(|c| c.is_alphanumeric() || "._-/~+@".contains(c))
}

fn unquote(t: &str) -> &str {
    t.trim_matches(|c| c == '\'' || c == '"' || c == ';' || c == ')' || c == '(')
}

/// Paths a shell command writes to: `>`/`>>` redirects, `tee`, `sed -i`, and inside heredoc
/// bodies Python `open('p', 'w')`, `Path('p').write_text(...)`, or `name = 'p'` + `open(name, 'w')`.
/// Heredoc bodies are not scanned for redirects, so `a > b` inside a script is not a false hit.
pub fn extract_shell_write_targets(cmd: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push = |p: &str, out: &mut Vec<String>| {
        let p = unquote(p);
        if looks_like_file_path(p) && !out.iter().any(|x| x == p) {
            out.push(p.to_string());
        }
    };
    let mut heredoc_end: Option<String> = None;
    let mut body = String::new();
    for line in cmd.lines() {
        if let Some(ref end) = heredoc_end {
            if line.trim() == end {
                heredoc_end = None;
            } else {
                body.push_str(line);
                body.push('\n');
            }
            continue;
        }
        // shell line: tokens, ignoring quoted strings crudely by splitting on whitespace
        let toks: Vec<&str> = line.split_whitespace().collect();
        for (i, tok) in toks.iter().enumerate() {
            // heredoc start
            if let Some(pos) = tok.find("<<") {
                let rest = &tok[pos + 2..];
                let delim = if rest.is_empty() {
                    toks.get(i + 1).copied().unwrap_or("")
                } else {
                    rest
                };
                let delim = unquote(delim.trim_start_matches('-'));
                if !delim.is_empty() {
                    heredoc_end = Some(delim.to_string());
                }
            }
            // redirects: `> f`, `>> f`, `>f`; skip fd redirects like 2>&1, 2>/dev/null
            if let Some(pos) = tok.find('>') {
                let before = &tok[..pos];
                if before.ends_with(|c: char| c.is_ascii_digit())
                    || before.ends_with('&')
                    || before.contains("<")
                {
                    continue;
                }
                let after = tok[pos..].trim_start_matches('>');
                let target = if after.is_empty() {
                    toks.get(i + 1).copied().unwrap_or("")
                } else {
                    after
                };
                if !target.starts_with('&') {
                    push(target, &mut out);
                }
            }
            if *tok == "tee" {
                let mut j = i + 1;
                while j < toks.len() && toks[j].starts_with('-') {
                    j += 1;
                }
                if let Some(t) = toks.get(j) {
                    push(t, &mut out);
                }
            }
            if *tok == "sed" && toks.get(i + 1).is_some_and(|f| f.starts_with("-i")) {
                // last token of this sed invocation (up to a pipe/;/&&)
                let mut j = i + 2;
                let mut last = "";
                while j < toks.len() && !["|", "&&", ";", "||"].contains(&toks[j]) {
                    last = toks[j];
                    j += 1;
                }
                push(last, &mut out);
            }
        }
    }
    // python-ish writes inside heredoc bodies (and inline `python -c`)
    let scan = if body.is_empty() {
        cmd.to_string()
    } else {
        body
    };
    let lits = |s: &str| -> Option<String> {
        let s = s.trim_start();
        let q = s.chars().next()?;
        if q != '\'' && q != '"' {
            return None;
        }
        let rest = &s[1..];
        rest.find(q).map(|end| rest[..end].to_string())
    };
    let mut vars: Vec<(String, String)> = Vec::new();
    for line in scan.lines() {
        let l = line.trim();
        if let Some((name, val)) = l.split_once('=') {
            let name = name.trim();
            if !name.is_empty()
                && name.chars().all(|c| c.is_alphanumeric() || c == '_')
                && !val.starts_with('=')
                && let Some(v) = lits(val)
                && looks_like_file_path(&v)
            {
                vars.push((name.to_string(), v));
            }
        }
    }
    let mut rest = scan.as_str();
    while let Some(pos) = rest.find("open(") {
        let args = &rest[pos + 5..];
        let close = args.find(')').unwrap_or(args.len());
        let inner = &args[..close];
        let mut parts = inner.splitn(2, ',');
        let first = parts.next().unwrap_or("").trim();
        let mode = parts.next().unwrap_or("");
        if mode.contains("'w")
            || mode.contains("\"w")
            || mode.contains("'a")
            || mode.contains("\"a")
        {
            if let Some(v) = lits(first) {
                push(&v, &mut out);
            } else if let Some((_, v)) = vars.iter().find(|(n, _)| n == first) {
                push(&v.clone(), &mut out);
            }
        }
        rest = &args[close.min(args.len())..];
    }
    let mut rest = scan.as_str();
    while let Some(pos) = rest.find(".write_text(") {
        let before = &rest[..pos];
        if let Some(open) = before.rfind("Path(") {
            let arg = &before[open + 5..];
            let arg = arg.trim_end_matches(')');
            if let Some(v) = lits(arg) {
                push(&v, &mut out);
            } else if let Some((_, v)) = vars.iter().find(|(n, _)| n == arg.trim()) {
                push(&v.clone(), &mut out);
            }
        } else {
            let var = before
                .rsplit(|c: char| !(c.is_alphanumeric() || c == '_'))
                .next()
                .unwrap_or("");
            if let Some((_, v)) = vars.iter().find(|(n, _)| n == var) {
                push(&v.clone(), &mut out);
            }
        }
        rest = &rest[pos + 12..];
    }
    out
}

/// Commands are compared on their first 100 characters with whitespace collapsed, because a
/// handoff header shows long commands clipped to one line; the re-read copy must match the original.
fn command_key(cmd: &str) -> String {
    one_line_clip(cmd, 100).trim_end_matches('…').to_string()
}

/// Normalize a shell command by taking its final chained segment, stripping leading env vars
/// (`FOO=bar`) and trailing output redirects/pipes (`2>&1`, `| tail`, `| head`), and lowercasing.
fn normalize_shell_cmd(cmd: &str) -> String {
    let flat = cmd.split_whitespace().collect::<Vec<_>>().join(" ");
    let seg = flat
        .rsplit("&&")
        .next()
        .unwrap_or(&flat)
        .rsplit(';')
        .next()
        .unwrap_or(&flat)
        .trim();
    let before_pipe = seg.split(" | ").next().unwrap_or(seg).trim();
    let mut tokens: Vec<&str> = Vec::new();
    let mut past_env = false;
    for tok in before_pipe.split_whitespace() {
        if !past_env {
            let is_env = tok.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            });
            if is_env || tok == "env" {
                continue;
            }
            past_env = true;
        }
        if tok == "2>&1"
            || tok.starts_with("2>")
            || tok.starts_with("1>")
            || tok == ">"
            || tok == ">>"
        {
            break;
        }
        tokens.push(tok);
    }
    tokens.join(" ").to_ascii_lowercase()
}

/// Classify common test/build runner commands as `(family, is_broad_suite)`.
/// A broad passing run (e.g. `cargo test`, `pytest -q`, `go test ./...`) resolves earlier
/// filtered failures from the same runner family without clearing unrelated failing suites.
fn test_or_build_runner(norm_cmd: &str) -> Option<(&'static str, bool)> {
    let toks: Vec<&str> = norm_cmd.split_whitespace().collect();
    if toks.is_empty() {
        return None;
    }
    match toks[0] {
        "cargo" => {
            let sub = toks.get(1).copied()?;
            let rest = &toks[2..];
            let has_filter = rest.iter().any(|t| {
                !t.starts_with('-')
                    || matches!(
                        *t,
                        "--test" | "--bin" | "--example" | "--bench" | "-p" | "--package" | "--"
                    )
            });
            match sub {
                "test" => Some(("cargo-test", !has_filter)),
                "check" | "build" => Some(("cargo-build", !has_filter)),
                "clippy" => Some(("cargo-clippy", !has_filter)),
                _ => None,
            }
        }
        "pytest" | "py.test" => {
            let rest = &toks[1..];
            let has_filter = rest
                .iter()
                .any(|t| !t.starts_with('-') || *t == "-k" || *t == "-m");
            Some(("pytest", !has_filter))
        }
        "python" | "python3" => {
            if toks.get(1) == Some(&"-m") && toks.get(2) == Some(&"pytest") {
                let rest = &toks[3..];
                let has_filter = rest
                    .iter()
                    .any(|t| !t.starts_with('-') || *t == "-k" || *t == "-m");
                Some(("pytest", !has_filter))
            } else {
                None
            }
        }
        "uv" => {
            if toks.get(1) == Some(&"run") && toks.get(2) == Some(&"pytest") {
                let rest = &toks[3..];
                let has_filter = rest
                    .iter()
                    .any(|t| !t.starts_with('-') || *t == "-k" || *t == "-m");
                Some(("pytest", !has_filter))
            } else {
                None
            }
        }
        "go" => {
            let sub = toks.get(1).copied()?;
            let rest = &toks[2..];
            let broad = (rest.is_empty() || rest.contains(&"./...")) && !rest.contains(&"-run");
            match sub {
                "test" => Some(("go-test", broad)),
                "build" | "vet" => Some(("go-build", broad)),
                _ => None,
            }
        }
        "npm" | "pnpm" | "yarn" | "bun" => {
            let (kind, rest) = match (toks.get(1).copied(), toks.get(2).copied()) {
                (Some("test"), _) => ("js-test", &toks[2..]),
                (Some("run"), Some("test")) => ("js-test", &toks[3..]),
                (Some("build"), _) => ("js-build", &toks[2..]),
                (Some("run"), Some("build")) => ("js-build", &toks[3..]),
                _ => return None,
            };
            let has_filter = rest.iter().any(|t| !t.starts_with('-') || *t == "--");
            Some((kind, !has_filter))
        }
        "vitest" | "jest" => {
            let rest = &toks[1..];
            let has_filter = rest.iter().any(|t| !t.starts_with('-') && *t != "run");
            Some(("js-test", !has_filter))
        }
        "tsc" => {
            let rest = &toks[1..];
            let has_filter = rest.iter().any(|t| !t.starts_with('-'));
            Some(("js-build", !has_filter))
        }
        "npx" => match toks.get(1).copied() {
            Some("vitest" | "jest") => {
                let rest = &toks[2..];
                let has_filter = rest.iter().any(|t| !t.starts_with('-') && *t != "run");
                Some(("js-test", !has_filter))
            }
            Some("tsc") => {
                let rest = &toks[2..];
                let has_filter = rest.iter().any(|t| !t.starts_with('-'));
                Some(("js-build", !has_filter))
            }
            _ => None,
        },
        _ => None,
    }
}

fn command_resolves(passing: &str, failing: &str) -> bool {
    if command_key(passing) == command_key(failing) {
        return true;
    }
    let norm_p = normalize_shell_cmd(passing);
    let norm_f = normalize_shell_cmd(failing);
    if !norm_p.is_empty() && norm_p == norm_f {
        return true;
    }
    if let (Some((fam_p, broad_p)), Some((fam_f, _))) =
        (test_or_build_runner(&norm_p), test_or_build_runner(&norm_f))
        && broad_p
        && (fam_p == fam_f || (fam_p == "cargo-test" && fam_f == "cargo-build"))
    {
        return true;
    }
    false
}

/// One failure = command + its first meaningful error line. Clipping and re-reading a header can
/// change the rest of the output, but not its first error line, so re-read copies still match.
fn failure_key(cmd: &str, err: &str) -> String {
    let first = err
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with("..."))
        .unwrap_or("");
    format!(
        "{}::{}",
        command_key(cmd),
        one_line_clip(first, 60).trim_end_matches('…')
    )
}

/// One-line, length-capped label for a (possibly multi-line) command or argument.
pub fn one_line_clip(s: &str, max_chars: usize) -> String {
    let flat = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        flat
    } else {
        let cut: String = flat.chars().take(max_chars).collect();
        format!("{}…", cut)
    }
}

/// Keep the first and last lines of a long output, dropping the middle.
fn clip_head_tail(s: &str, max_chars: usize) -> String {
    if s.len() <= max_chars {
        return s.to_string();
    }
    let lines: Vec<&str> = s.lines().collect();
    let half = max_chars / 2;
    let mut head = String::new();
    let mut hi = 0;
    while hi < lines.len() && head.len() + lines[hi].len() < half {
        head.push_str(lines[hi]);
        head.push('\n');
        hi += 1;
    }
    let mut tail: Vec<&str> = Vec::new();
    let mut tail_len = 0;
    let mut ti = lines.len();
    while ti > hi && tail_len + lines[ti - 1].len() < half {
        ti -= 1;
        tail_len += lines[ti].len() + 1;
        tail.push(lines[ti]);
    }
    tail.reverse();
    if hi == 0 && tail.is_empty() {
        // a single giant line: cut by characters
        return format!("{}\n... [output clipped]", safe_truncate_utf8(s, max_chars));
    }
    format!(
        "{}... [{} lines omitted]\n{}",
        head,
        ti.saturating_sub(hi),
        tail.join("\n")
    )
}

pub fn extract_call_hint(tc: &ToolCall) -> String {
    if let Some(obj) = tc.arguments.as_object() {
        for key in [
            "command",
            "CommandLine",
            "cmd",
            "script",
            "file_path",
            "filePath",
            "path",
            "Path",
            "target_file",
            "TargetFile",
        ] {
            if let Some(s) = obj.get(key).and_then(|v| v.as_str()) {
                return s.trim().to_string();
            }
        }
    } else if let Some(s) = tc.arguments.as_str() {
        return s.trim().to_string();
    }
    String::new()
}

fn extract_read_target(tc: &ToolCall) -> Option<(String, Option<(u32, u32)>)> {
    let obj = tc.arguments.as_object()?;
    let path = [
        "file_path",
        "filePath",
        "path",
        "Path",
        "AbsolutePath",
        "target_file",
    ]
    .iter()
    .find_map(|k| obj.get(*k).and_then(|v| v.as_str()))?
    .trim()
    .to_string();
    if path.is_empty() {
        return None;
    }

    let start = ["StartLine", "start_line", "offset", "line_start"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(|v| v.as_u64()))
        .map(|v| v as u32);
    let end = ["EndLine", "end_line", "line_end"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(|v| v.as_u64()))
        .map(|v| v as u32);
    let limit = ["limit", "num_lines", "lines"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(|v| v.as_u64()))
        .map(|v| v as u32);

    let range = match (start, end, limit) {
        (Some(s), Some(e), _) if e >= s => Some((s.max(1), e)),
        (Some(s), None, Some(l)) if l > 0 => Some((s.max(1), s.max(1).saturating_add(l - 1))),
        (None, None, Some(l)) if l > 0 => Some((1, l)),
        (Some(s), None, None) => Some((s.max(1), s.max(1))),
        _ => None,
    };

    Some((path, range))
}

fn extract_edit_targets(tc: &ToolCall) -> Vec<(String, Option<String>)> {
    let mut results = Vec::new();
    if let Some(obj) = tc.arguments.as_object() {
        if let Some(path) = [
            "file_path",
            "filePath",
            "path",
            "Path",
            "TargetFile",
            "target_file",
            "filename",
        ]
        .iter()
        .find_map(|k| obj.get(*k).and_then(|v| v.as_str()))
        {
            let summary = obj
                .get("Description")
                .or_else(|| obj.get("description"))
                .and_then(|v| v.as_str())
                .map(|s| preview_label(s, 64));
            results.push((path.trim().to_string(), summary));
        }

        // Parse Codex / OpenCode `apply_patch` payloads
        for key in ["patch", "input", "diff", "content"] {
            if let Some(patch_str) = obj.get(key).and_then(|v| v.as_str()) {
                extract_patch_paths(patch_str, &mut results);
            }
        }
    } else if let Some(raw) = tc.arguments.as_str() {
        extract_patch_paths(raw, &mut results);
    }
    results
}

fn extract_patch_paths(patch: &str, out: &mut Vec<(String, Option<String>)>) {
    for line in patch.lines() {
        for prefix in [
            "*** Update File: ",
            "*** Add File: ",
            "*** Delete File: ",
            "+++ b/",
        ] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let p = rest.trim();
                if !p.is_empty() && p != "/dev/null" {
                    let op = if prefix.contains("Add") {
                        Some("created via patch".to_string())
                    } else if prefix.contains("Delete") {
                        Some("deleted via patch".to_string())
                    } else {
                        Some("patched".to_string())
                    };
                    out.push((p.to_string(), op));
                }
            }
        }
    }
}

fn extract_shell_read_hint(cmd: &str) -> Option<(String, Option<(u32, u32)>)> {
    let trimmed = cmd.trim();
    if let Some(rest) = trimmed.strip_prefix("sed -n ") {
        // e.g., sed -n '10,80p' src/main.rs
        let mut parts = rest.split_whitespace();
        let range_token = parts.next()?.trim_matches(&['\'', '"'][..]);
        let path = parts.next()?;
        if !path.starts_with('-') && (path.contains('/') || path.contains('.')) {
            let clean = range_token.trim_end_matches('p');
            let range = clean
                .split_once(',')
                .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)));
            return Some((path.to_string(), range));
        }
    }
    None
}

pub fn merge_line_ranges(mut ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    if ranges.len() <= 1 {
        return ranges;
    }
    ranges.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut()
            && start <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(end);
            continue;
        }
        merged.push((start, end));
    }
    merged
}

pub fn detect_exit_code(output: &str) -> Option<i32> {
    // Scan first 6 and last 8 lines where harnesses put exit codes
    let lines: Vec<&str> = output.lines().collect();
    let check_indices = (0..lines.len().min(6)).chain(lines.len().saturating_sub(8)..lines.len());
    for i in check_indices {
        let line = lines[i].trim();
        for prefix in [
            "Command exited with code ",
            "Exit code: ",
            "exit code: ",
            "exit status: ",
            "Exit status: ",
            "Process exited with code ",
        ] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let num_str: String = rest
                    .chars()
                    .take_while(|c| c.is_ascii_digit() || *c == '-')
                    .collect();
                if let Ok(code) = num_str.parse::<i32>() {
                    return Some(code);
                }
            }
        }
    }
    None
}

pub fn has_hard_error_signature(text: &str) -> bool {
    // Fast substring probes without regex overhead
    const SIGNATURES: &[&str] = &[
        "error[E",
        "error: could not compile",
        "test result: FAILED",
        "panicked at ",
        "Traceback (most recent call last):",
        "AssertionError",
        "SyntaxError:",
        "TypeError:",
        "ReferenceError:",
        "error TS",
        "FATAL:",
        "fatal: ",
        "npm ERR!",
        "FAIL\t",
        "--- FAIL:",
        "FAILED (",
        "Segmentation fault",
    ];
    SIGNATURES.iter().any(|sig| text.contains(sig))
}

fn is_error_interesting_line(line: &str) -> bool {
    let l = line.trim();
    if l.is_empty() {
        return false;
    }
    let lower = l.to_ascii_lowercase();
    l.starts_with("error")
        || l.starts_with("Error")
        || l.starts_with("ERROR")
        || l.starts_with("fatal:")
        || l.starts_with("FAILED")
        || l.starts_with("--- FAIL")
        || l.starts_with("FAIL ")
        || l.starts_with("FAIL\t")
        || l.starts_with("note:")
        || l.starts_with("help:")
        || l.starts_with("  --> ")
        || l.starts_with("--> ")
        || l.starts_with("thread '")
        || l.starts_with("Traceback ")
        || l.starts_with("  File \"")
        || l.starts_with("Caused by:")
        || l.starts_with("expected ")
        || l.starts_with("left:")
        || l.starts_with("right:")
        || lower.contains("error[e")
        || lower.contains("panicked at")
        || lower.contains("test result: failed")
        || lower.contains("assertion failed")
        || lower.contains("assertionerror")
        || lower.contains("typeerror:")
        || lower.contains("syntaxerror:")
        || lower.contains("error ts")
        || lower.contains("cannot find")
        || lower.contains("undefined reference")
        || lower.contains("exit code")
        || lower.contains("exited with code")
}

fn is_build_progress_noise(line: &str) -> bool {
    let t = line.trim_start();
    const PREFIXES: &[&str] = &[
        "Compiling ",
        "Checking ",
        "Downloading ",
        "Downloaded ",
        "Updating ",
        "Fresh ",
        "Locking ",
        "Blocking waiting for file lock",
        "Packaging ",
        "Documenting ",
    ];
    PREFIXES.iter().any(|p| t.starts_with(p))
}

/// Extract exact compiler errors, panic traces, and failing assertions with surrounding context lines,
/// dropping repetitive build progress (`Compiling ...`, passing test lines) cleanly.
pub fn extract_error_block(output: &str, max_bytes: usize) -> String {
    // Strip pure build-progress lines (`Compiling ...`, `Checking ...`) even on short outputs so
    // noise never crowds the error block when a compiler error follows 30 lines of crate progress.
    let raw_lines: Vec<&str> = output.lines().collect();
    let filtered: Vec<&str> = raw_lines
        .iter()
        .copied()
        .filter(|l| !is_build_progress_noise(l))
        .collect();
    let lines: Vec<&str> = if filtered.iter().any(|l| !l.trim().is_empty()) {
        filtered
    } else {
        raw_lines
    };

    let joined_len: usize = lines.iter().map(|l| l.len() + 1).sum();
    if joined_len <= max_bytes {
        return lines.join("\n").trim().to_string();
    }

    let mut keep = vec![false; lines.len()];
    let mut any_match = false;

    for (i, line) in lines.iter().enumerate() {
        if is_error_interesting_line(line) {
            any_match = true;
            let from = i.saturating_sub(1);
            let to = (i + 5).min(lines.len());
            for flag in &mut keep[from..to] {
                *flag = true;
            }
        }
    }

    let mut out = String::with_capacity(max_bytes.min(output.len()));
    if any_match {
        let mut prev_kept = true;
        for (i, line) in lines.iter().enumerate() {
            if keep[i] {
                if !prev_kept && !out.is_empty() {
                    out.push_str("...\n");
                }
                if out.len() + line.len() + 1 > max_bytes {
                    if out.is_empty() {
                        let cap = max_bytes.saturating_sub(36);
                        out.push_str(&safe_truncate_utf8(line, cap));
                        out.push('\n');
                    }
                    out.push_str("... [error output capped to budget]\n");
                    break;
                }
                out.push_str(line);
                out.push('\n');
                prev_kept = true;
            } else {
                prev_kept = false;
            }
        }
    } else {
        // Fallback: preserve tail of stderr/output where errors appear
        let tail_start = lines.len().saturating_sub(30);
        for line in &lines[tail_start..] {
            if out.len() + line.len() + 1 > max_bytes {
                if out.is_empty() {
                    out.push_str(&safe_truncate_utf8(line, max_bytes));
                    out.push('\n');
                }
                break;
            }
            out.push_str(line);
            out.push('\n');
        }
    }

    out.trim().to_string()
}

fn extract_command_from_output(output: &str) -> Option<String> {
    for line in output.lines().take(3) {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("$ ") {
            return Some(rest.trim().to_string());
        }
    }
    None
}

fn fold_passing_tool_output(tr: &ToolResult, orig_tokens: usize) -> String {
    let lines = tr.content.lines().count();
    let first_non_empty = tr
        .content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| preview_label(l, 72))
        .unwrap_or_default();

    match tr.kind {
        ToolKind::ReadFile => format!(
            "[folded {} output: {} lines, {} tok -> recorded in File Ledger]",
            tr.tool_name, lines, orig_tokens
        ),
        ToolKind::Search => format!(
            "[folded {} search: {} lines, {} tok | top: {}]",
            tr.tool_name, lines, orig_tokens, first_non_empty
        ),
        ToolKind::Shell => {
            let last_non_empty = tr
                .content
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .map(|l| preview_label(l, 80))
                .unwrap_or(first_non_empty);
            format!(
                "[folded {} output: {} lines, {} tok, ok | tail: {}]",
                tr.tool_name, lines, orig_tokens, last_non_empty
            )
        }
        _ => format!(
            "[folded {} output: {} lines, {} tok | {}]",
            tr.tool_name, lines, orig_tokens, first_non_empty
        ),
    }
}

fn compact_tool_call_args(tc: &ToolCall) -> serde_json::Value {
    let Some(obj) = tc.arguments.as_object() else {
        return serde_json::json!({ "_folded": preview_label(&tc.arguments.to_string(), 80) });
    };
    let mut compact = serde_json::Map::new();
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            if s.len() > 240 {
                compact.insert(
                    k.clone(),
                    serde_json::Value::String(format!(
                        "[folded {} bytes: {}]",
                        s.len(),
                        preview_label(s, 60)
                    )),
                );
            } else {
                compact.insert(k.clone(), v.clone());
            }
        } else {
            let serialized = v.to_string();
            if serialized.len() > 240 {
                compact.insert(
                    k.clone(),
                    serde_json::Value::String(format!("[folded JSON {} bytes]", serialized.len())),
                );
            } else {
                compact.insert(k.clone(), v.clone());
            }
        }
    }
    serde_json::Value::Object(compact)
}

fn summarize_older_assistant_text(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    // Keep first paragraph + any decision/bullet/error lines up to max_bytes
    let mut out = String::with_capacity(max_bytes + 48);
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if out.len() + l.len() < max_bytes {
            out.push_str(l);
            out.push('\n');
        } else {
            if out.is_empty() {
                out.push_str(&safe_truncate_utf8(l, max_bytes.saturating_sub(30)));
                out.push('\n');
            }
            out.push_str("...[older response compacted]");
            break;
        }
    }
    out
}

fn contains_marker_at_word_boundary(haystack: &str, marker: &str) -> bool {
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(marker) {
        let pos = start + rel;
        if pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric() {
            return true;
        }
        start = pos + 1;
    }
    false
}

fn extract_decisions_from_text(
    text: &str,
    role: Role,
    turn_index: usize,
    seen: &mut HashSet<String>,
    out: &mut Vec<DecisionItem>,
) {
    const MARKERS: &[&str] = &[
        "decision:",
        "decided to ",
        "we decided ",
        "architecture:",
        "constraint:",
        "invariant:",
        "requirement:",
        "must not ",
        "do not ",
        "don't ",
        "never ",
        "switching to ",
        "switch to ",
        "let's use ",
        "we will use ",
        "settled on ",
        "always use ",
        "keep using ",
        "instead of ",
    ];

    for raw_line in text.lines() {
        let line = raw_line
            .trim()
            .trim_start_matches(&['-', '*', '•', '>'][..])
            .trim();
        if line.len() < 16 || line.len() > 280 {
            continue;
        }
        // Skip code blocks / stack lines / markdown headers
        if line.starts_with("```")
            || line.starts_with('#')
            || line.starts_with("fn ")
            || line.starts_with("let ")
            || line.starts_with("import ")
        {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if MARKERS
            .iter()
            .any(|m| contains_marker_at_word_boundary(&lower, m))
        {
            let key = normalize_dedup_key(line);
            if seen.insert(key) {
                out.push(DecisionItem {
                    text: line.to_string(),
                    role,
                    turn_index,
                });
            }
        }
    }
}

fn extract_todos_from_text(
    text: &str,
    turn_index: usize,
    todo_map: &mut BTreeMap<String, TodoItem>,
) {
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if let Some(rest) = line
            .strip_prefix("- [ ] ")
            .or_else(|| line.strip_prefix("* [ ] "))
        {
            let clean = rest.trim();
            if clean.len() >= 4 && clean.len() <= 220 {
                let key = normalize_dedup_key(clean);
                todo_map.entry(key).or_insert(TodoItem {
                    text: clean.to_string(),
                    completed: false,
                    turn_index,
                });
            }
        } else if let Some(rest) = line
            .strip_prefix("- [x] ")
            .or_else(|| line.strip_prefix("- [X] "))
            .or_else(|| line.strip_prefix("* [x] "))
            .or_else(|| line.strip_prefix("* [X] "))
        {
            let clean = rest.trim();
            if clean.len() >= 4 && clean.len() <= 220 {
                let key = normalize_dedup_key(clean);
                todo_map.insert(
                    key,
                    TodoItem {
                        text: clean.to_string(),
                        completed: true,
                        turn_index,
                    },
                );
            }
        } else if let Some(rest) = line
            .strip_prefix("TODO:")
            .or_else(|| line.strip_prefix("TODO "))
            .or_else(|| line.strip_prefix("FIXME:"))
            .or_else(|| line.strip_prefix("NEXT:"))
        {
            let clean = rest.trim();
            if clean.len() >= 6 && clean.len() <= 220 {
                let key = normalize_dedup_key(clean);
                todo_map.entry(key).or_insert(TodoItem {
                    text: clean.to_string(),
                    completed: false,
                    turn_index,
                });
            }
        }
    }
}

fn is_substantive_goal(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.len() < 16 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "ok" | "okay" | "continue" | "go ahead" | "yes" | "looks good" | "do it" | "proceed"
    ) {
        return false;
    }
    let has_concrete_ref = trimmed.contains('/')
        || trimmed.contains('_')
        || trimmed.contains('`')
        || trimmed.contains("::");
    !(trimmed.len() < 32
        && !has_concrete_ref
        && (lower.starts_with("now ")
            || lower.starts_with("next ")
            || lower.starts_with("great")
            || lower.starts_with("thanks")
            || lower.starts_with("awesome")
            || lower.starts_with("nice")
            || lower.starts_with("cool")
            || lower.starts_with("ok ")
            || lower.starts_with("okay ")
            || lower.starts_with("go ahead")
            || lower.starts_with("continue")))
}

fn clip_goal(s: &str, max_bytes: usize) -> String {
    let compact: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.len() <= max_bytes {
        compact
    } else {
        let mut cut = safe_truncate_utf8(&compact, max_bytes);
        cut.push('…');
        cut
    }
}

fn normalize_dedup_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_path_key(path: &str, repo_root: &Path) -> String {
    let p = Path::new(path);
    if let Ok(rel) = p.strip_prefix(repo_root) {
        rel.to_string_lossy().into_owned()
    } else {
        path.trim_start_matches("./").to_string()
    }
}

pub fn safe_truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_write_targets_detected_without_heredoc_false_hits() {
        let cmd = "cat > build.rs <<'E'\nfn main() { if a > b {} }\nE\necho hi >> notes/log.txt 2>&1; ls 2>/dev/null | tee out/list.txt";
        let t = extract_shell_write_targets(cmd);
        assert_eq!(t, vec!["build.rs", "notes/log.txt", "out/list.txt"]);
        let py = "python3 - <<'E'\np='src/cli.rs'\ns=open(p).read()\nopen(p,'w').write(s)\nPath('README.md').write_text('x')\nE";
        let t = extract_shell_write_targets(py);
        assert!(
            t.contains(&"src/cli.rs".to_string()) && t.contains(&"README.md".to_string()),
            "{:?}",
            t
        );
        assert!(
            extract_shell_write_targets("sed -i '' 's/a/b/' src/lib.rs && cargo test")
                .contains(&"src/lib.rs".to_string())
        );
        assert!(extract_shell_write_targets("cargo test 2>&1 | head; echo $((3 > 2))").is_empty());
    }

    #[test]
    fn safe_truncate_never_splits_multibyte_utf8() {
        let s = "hello 🚀 日本語 world";
        for cap in 0..=s.len() {
            let cut = safe_truncate_utf8(s, cap);
            assert!(cut.len() <= cap);
            assert!(s.starts_with(&cut));
        }
    }

    #[test]
    fn error_block_extractor_preserves_multilanguage_errors() {
        let mut py = String::new();
        for i in 0..100 {
            py.push_str(&format!("collecting test_{i}.py ... ok\n"));
        }
        py.push_str("Traceback (most recent call last):\n");
        py.push_str("  File \"app/engine.py\", line 88, in dispatch\n");
        py.push_str("    assert result == expected\n");
        py.push_str("AssertionError: expected 42, got 41\n");
        let extracted = extract_error_block(&py, 600);
        assert!(extracted.contains("Traceback"));
        assert!(extracted.contains("AssertionError: expected 42, got 41"));
        assert!(!extracted.contains("collecting test_0.py"));

        let mut ts = String::new();
        for i in 0..120 {
            ts.push_str(&format!("info: compiled module_{i}.ts\n"));
        }
        ts.push_str("src/api/client.ts(52,14): error TS2345: Argument of type 'string' is not assignable to parameter of type 'number'.\n");
        let ts_out = extract_error_block(&ts, 600);
        assert!(ts_out.contains("error TS2345"));
    }

    #[test]
    fn exit_code_detector_parses_all_harness_formats() {
        assert_eq!(
            detect_exit_code("Command exited with code 101\n"),
            Some(101)
        );
        assert_eq!(detect_exit_code("output...\nExit code: 2\n"), Some(2));
        assert_eq!(detect_exit_code("Process exited with code 137"), Some(137));
        assert_eq!(detect_exit_code("all tests passed\n"), None);
    }
}
