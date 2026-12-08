use crate::compact::{CompactOptions, compact_bundle};
use crate::ir::Harness;
use crate::parsers::{file_mtime_epoch, parse_session_file};
use crate::ui;
use anyhow::Result;
use std::path::Path;
use std::thread;
use std::time::Duration;

pub struct WatchOptions {
    pub interval_ms: u64,
    pub warn_tokens: usize,
    pub budget_tokens: usize,
    pub iterations: Option<usize>,
    pub json_output: bool,
}

/// Live-watch an active session file, printing updated context bloat breakdowns whenever
/// the file grows or changes, and alerting when context bloat crosses `warn_tokens`.
pub fn watch_session(
    path: &Path,
    explicit_format: Option<Harness>,
    opts: &WatchOptions,
) -> Result<()> {
    let mut last_sig: Option<(u64, u64)> = None;
    let mut count = 0usize;

    loop {
        let sig = file_mtime_epoch(path);
        if last_sig != Some(sig) {
            last_sig = Some(sig);
            let bundle = parse_session_file(path, explicit_format)?;
            let c_opts = CompactOptions {
                budget_tokens: opts.budget_tokens,
                attach_git_diff: false,
                ..Default::default()
            };
            let preview = compact_bundle(&bundle, &c_opts);
            let savings = preview
                .compaction
                .as_ref()
                .map(|c| c.reduction_pct)
                .unwrap_or(0.0);

            if opts.json_output {
                let payload = serde_json::json!({
                    "path": path,
                    "harness": bundle.source_harness.slug(),
                    "turns": bundle.turns.len(),
                    "tokens": bundle.stats.total,
                    "tool_output_tokens": bundle.stats.tool_outputs,
                    "thinking_tokens": bundle.stats.thinking,
                    "projected_reduction_pct": (savings * 10.0).round() / 10.0,
                    "warning": bundle.stats.total >= opts.warn_tokens,
                });
                println!("{}", serde_json::to_string(&payload)?);
            } else {
                ui::print_watch_tick(&bundle, opts.warn_tokens, savings);
            }
        }

        count += 1;
        if let Some(max_iters) = opts.iterations
            && count >= max_iters
        {
            break;
        }
        thread::sleep(Duration::from_millis(opts.interval_ms.max(100)));
    }
    Ok(())
}
