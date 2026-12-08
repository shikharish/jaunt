use crate::compact::render_handoff_markdown;
use crate::ir::RelayBundle;
use crate::parsers::EmitResult;
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// The complete text handoff: the header relay computed during compaction (full or slim) followed
/// by the kept turns, with each tool call's command and each tool result.
pub fn render_full_markdown(bundle: &RelayBundle) -> String {
    let mut md = bundle
        .turns
        .first()
        .filter(|t| crate::compact::is_relay_handoff_text(&t.text))
        .map(|t| t.text.clone())
        .unwrap_or_else(|| render_handoff_markdown(bundle, &bundle.state));
    let tail: Vec<_> = bundle
        .turns
        .iter()
        .filter(|t| !crate::compact::is_relay_handoff_text(&t.text))
        .collect();
    if !tail.is_empty() {
        md.push_str("\n## Recent Active Turns\n");
        for turn in tail {
            let role = format!("{:?}", turn.role);
            let has_body = !turn.text.trim().is_empty() || !turn.tool_calls.is_empty();
            if has_body {
                md.push_str(&format!("\n### [Turn {} — {}]\n", turn.index, role));
            }
            if !turn.text.trim().is_empty() {
                md.push_str(&format!("{}\n", turn.text.trim()));
            }
            for tc in &turn.tool_calls {
                let hint = crate::compact::extract_call_hint(tc);
                let shown = if hint.is_empty() {
                    crate::compact::one_line_clip(&tc.arguments.to_string(), 300)
                } else {
                    crate::compact::one_line_clip(&hint, 400)
                };
                md.push_str(&format!(
                    "\n→ `{}`: `{}`\n",
                    tc.name,
                    shown.replace('`', "'")
                ));
            }
            for tr in &turn.tool_results {
                let status = if tr.is_error { "ERROR" } else { "ok" };
                md.push_str(&format!(
                    "\n**Tool `{}` ({})**:\n```text\n{}\n```\n",
                    tr.tool_name,
                    status,
                    tr.content.trim()
                ));
            }
        }
    }
    md
}

pub fn write_markdown(
    bundle: &RelayBundle,
    new_session_id: &str,
    out_override: Option<&Path>,
) -> Result<EmitResult> {
    let out_path = match out_override {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(format!(".relay/handoff-{}.md", &new_session_id[..8])),
    };

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory '{}'", parent.display()))?;
    }

    let md = render_full_markdown(bundle);

    fs::write(&out_path, md.as_bytes())
        .with_context(|| format!("failed to write '{}'", out_path.display()))?;

    let out_str = out_path.to_string_lossy().into_owned();
    Ok(EmitResult {
        target: "markdown".to_string(),
        session_id: new_session_id.to_string(),
        output_path: out_path,
        bytes_written: md.len(),
        resume_command: format!("cat '{}'  # paste into any coding agent", out_str),
        launch_binary: None,
        launch_args: Vec::new(),
        binary_installed: true,
    })
}

pub fn write_json(
    bundle: &RelayBundle,
    new_session_id: &str,
    out_override: Option<&Path>,
) -> Result<EmitResult> {
    let out_path = match out_override {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from(format!(".relay/bundle-{}.json", &new_session_id[..8])),
    };

    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory '{}'", parent.display()))?;
    }

    let bytes = serde_json::to_vec_pretty(bundle)?;
    fs::write(&out_path, &bytes)
        .with_context(|| format!("failed to write '{}'", out_path.display()))?;

    let out_str = out_path.to_string_lossy().into_owned();
    Ok(EmitResult {
        target: "json".to_string(),
        session_id: new_session_id.to_string(),
        output_path: out_path,
        bytes_written: bytes.len(),
        resume_command: format!("relay to <target> --from '{}'", out_str),
        launch_binary: None,
        launch_args: Vec::new(),
        binary_installed: true,
    })
}
