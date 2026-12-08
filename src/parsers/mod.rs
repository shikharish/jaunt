pub mod agy;
pub mod claude_code;
pub mod codex;
pub mod export;
pub mod opencode;
pub mod pi;

use crate::ir::{ExportTarget, Harness, JauntBundle};
use anyhow::{Context, Result, bail};
use memchr::memchr_iter;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Result returned when compiling/emitting a `JauntBundle` into a target format.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmitResult {
    pub target: String,
    pub session_id: String,
    pub output_path: PathBuf,
    pub bytes_written: usize,
    pub resume_command: String,
    pub launch_binary: Option<String>,
    pub launch_args: Vec<String>,
    pub binary_installed: bool,
}

/// Discovered local session entry across any of the 5 harnesses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredSession {
    pub harness: Harness,
    pub session_id: String,
    pub path: PathBuf,
    pub cwd: Option<PathBuf>,
    pub size_bytes: u64,
    pub modified_epoch_secs: u64,
    pub matches_repo: bool,
}

/// Custom root directories for discovery or emission (great for isolated testing & env overrides).
#[derive(Debug, Clone, Default)]
pub struct HarnessRoots {
    pub claude_projects_dir: Option<PathBuf>,
    pub codex_sessions_dir: Option<PathBuf>,
    pub pi_sessions_dir: Option<PathBuf>,
    pub opencode_storage_dir: Option<PathBuf>,
    pub agy_brain_dir: Option<PathBuf>,
}

impl HarnessRoots {
    pub fn from_env_and_home() -> Self {
        let home = home_dir();
        Self {
            claude_projects_dir: env_path("JAUNT_CLAUDE_DIR")
                .or_else(|| home.as_ref().map(|h| h.join(".claude/projects"))),
            codex_sessions_dir: env_path("JAUNT_CODEX_DIR")
                .or_else(|| home.as_ref().map(|h| h.join(".codex/sessions"))),
            pi_sessions_dir: env_path("JAUNT_PI_DIR")
                .or_else(|| home.as_ref().map(|h| h.join(".pi/agent/sessions"))),
            opencode_storage_dir: env_path("JAUNT_OPENCODE_DIR").or_else(|| {
                home.as_ref()
                    .map(|h| h.join(".local/share/opencode/storage"))
            }),
            agy_brain_dir: env_path("JAUNT_AGY_DIR").or_else(|| {
                home.as_ref()
                    .map(|h| h.join(".gemini/antigravity-cli/brain"))
            }),
        }
    }

    pub fn dir_for(&self, harness: Harness) -> Option<&PathBuf> {
        match harness {
            Harness::ClaudeCode => self.claude_projects_dir.as_ref(),
            Harness::Codex => self.codex_sessions_dir.as_ref(),
            Harness::Pi => self.pi_sessions_dir.as_ref(),
            Harness::OpenCode => self.opencode_storage_dir.as_ref(),
            Harness::Antigravity => self.agy_brain_dir.as_ref(),
        }
    }
}

fn env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

/// Split raw JSONL bytes into trimmed non-empty line slices using SIMD-accelerated `memchr`.
pub fn split_jsonl_lines(bytes: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::with_capacity((bytes.len() / 512).max(16));
    let mut start = 0usize;
    for pos in memchr_iter(b'\n', bytes) {
        let slice = trim_ascii_ws(&bytes[start..pos]);
        if !slice.is_empty() {
            lines.push(slice);
        }
        start = pos + 1;
    }
    if start < bytes.len() {
        let slice = trim_ascii_ws(&bytes[start..]);
        if !slice.is_empty() {
            lines.push(slice);
        }
    }
    lines
}

#[inline]
fn trim_ascii_ws(mut s: &[u8]) -> &[u8] {
    while let Some(&first) = s.first() {
        if first.is_ascii_whitespace() {
            s = &s[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = s.last() {
        if last.is_ascii_whitespace() {
            s = &s[..s.len() - 1];
        } else {
            break;
        }
    }
    s
}

/// Parse JSONL lines using `rayon` in parallel when input is large (>= 192 KB & >= 16 lines),
/// or sequentially for small files to avoid thread-pool wake overhead.
pub fn parse_jsonl_records<T, F>(bytes: &[u8], parser: F) -> (Vec<Option<T>>, usize)
where
    T: Send,
    F: Fn(&[u8]) -> Option<T> + Sync,
{
    let lines = split_jsonl_lines(bytes);
    let parsed: Vec<Option<T>> = if bytes.len() >= 192 * 1024 && lines.len() >= 16 {
        lines.par_iter().map(|line| parser(line)).collect()
    } else {
        lines.iter().map(|line| parser(line)).collect()
    };
    let warnings = parsed.iter().filter(|item| item.is_none()).count();
    (parsed, warnings)
}

/// Auto-detect the harness format from path conventions and first JSON objects in the file.
pub fn detect_harness(path: &Path, bytes: &[u8]) -> Result<Harness> {
    let path_str = path.to_string_lossy();

    // Fast content-based detection (works even for temp/renamed files!)
    let trimmed = trim_ascii_ws(bytes);
    if trimmed.is_empty() {
        bail!("session file '{}' is empty", path.display());
    }

    // Try single-document JSON first (OpenCode or canonical JauntBundle JSON)
    if (path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        || !bytes.contains(&b'\n'))
        && let Ok(val) = serde_json::from_slice::<serde_json::Value>(trimmed)
    {
        if val.get("info").is_some()
            && (val.get("messages").is_some()
                || val.get("projectID").is_some()
                || val
                    .get("info")
                    .and_then(|i| i.get("sessionID").or_else(|| i.get("id")))
                    .is_some())
        {
            return Ok(Harness::OpenCode);
        }
        if val.get("projectID").is_some() && val.get("directory").is_some() {
            return Ok(Harness::OpenCode);
        }
        if val.get("schema_version").is_some()
            && val.get("source_harness").is_some()
            && let Some(h) = val.get("source_harness").and_then(|v| v.as_str())
            && let Ok(parsed) = h.parse::<Harness>()
        {
            return Ok(parsed);
        }
    }

    // Probe up to first 12 non-empty JSONL lines
    for line in split_jsonl_lines(bytes).into_iter().take(12) {
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(line) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            continue;
        };

        // Antigravity: `step_index` or `PLANNER_RESPONSE` / `USER_INPUT` / `SYSTEM_MESSAGE` / `GENERIC` / `JAUNT_META`
        if obj.contains_key("step_index") {
            return Ok(Harness::Antigravity);
        }
        if let Some(t) = obj.get("type").and_then(|v| v.as_str()) {
            match t {
                "USER_INPUT" | "PLANNER_RESPONSE" | "SYSTEM_MESSAGE" | "GENERIC" | "JAUNT_META"
                | "RELAY_META" => {
                    return Ok(Harness::Antigravity);
                }
                "session_meta" | "response_item" | "turn_context" | "event_msg" => {
                    return Ok(Harness::Codex);
                }
                "session" | "model_change" | "thinking_level_change" => {
                    return Ok(Harness::Pi);
                }
                "message"
                    if obj.contains_key("parentId")
                        || obj.get("message").and_then(|m| m.get("role")).is_some() =>
                {
                    return Ok(Harness::Pi);
                }
                "user" | "assistant" | "system" | "summary"
                    if obj.contains_key("sessionId")
                        || obj.contains_key("parentUuid")
                        || obj.contains_key("uuid")
                        || obj.get("message").is_some() =>
                {
                    return Ok(Harness::ClaudeCode);
                }
                _ => {}
            }
        }
        // Codex legacy / top-level payload
        if obj.contains_key("record_type")
            || (obj.contains_key("payload") && obj.contains_key("timestamp"))
        {
            return Ok(Harness::Codex);
        }
        // OpenCode JSON object
        if obj.contains_key("projectID")
            || (obj.contains_key("info") && obj.contains_key("messages"))
        {
            return Ok(Harness::OpenCode);
        }
    }

    // Fallback to path heuristics
    if path_str.contains(".claude") {
        return Ok(Harness::ClaudeCode);
    }
    if path_str.contains(".codex") || path_str.contains("rollout-") {
        return Ok(Harness::Codex);
    }
    if path_str.contains(".pi/") || path_str.contains("/pi/") {
        return Ok(Harness::Pi);
    }
    if path_str.contains("opencode") {
        return Ok(Harness::OpenCode);
    }
    if path_str.contains("antigravity") || path_str.contains("transcript") {
        return Ok(Harness::Antigravity);
    }

    bail!(
        "could not auto-detect session format for '{}'; pass --format <claude|codex|pi|opencode|agy>",
        path.display()
    )
}

/// Parse any session file (with optional explicit harness override) into canonical `JauntBundle`.
pub fn parse_session_file(path: &Path, explicit_format: Option<Harness>) -> Result<JauntBundle> {
    // `opencode://<session-id>`: OpenCode 1.x keeps sessions in SQLite; read them via `opencode export`.
    if let Some(id) = path.to_str().and_then(|p| p.strip_prefix("opencode://")) {
        let bytes = opencode::export_via_cli(id)?;
        let mut bundle = parse_session_bytes(Harness::OpenCode, &bytes, None)?;
        bundle.source_path = Some(path.to_path_buf());
        bundle.recompute_stats();
        return Ok(bundle);
    }
    let bytes = fs::read(path)
        .with_context(|| format!("failed to read session file '{}'", path.display()))?;

    // Handle canonical JauntBundle JSON seamlessly if passed back to `jaunt`
    if explicit_format.is_none()
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        && let Ok(mut bundle) = serde_json::from_slice::<JauntBundle>(&bytes)
        && bundle.schema_version >= 1
    {
        bundle.source_path = Some(path.to_path_buf());
        if bundle.stats.total == 0 && !bundle.turns.is_empty() {
            bundle.recompute_stats();
        }
        return Ok(bundle);
    }

    let harness = match explicit_format {
        Some(h) => h,
        None => detect_harness(path, &bytes)?,
    };

    let mut bundle = parse_session_bytes(harness, &bytes, Some(path))?;
    bundle.source_path = Some(path.to_path_buf());
    bundle.recompute_stats();
    Ok(bundle)
}

/// Parse raw bytes for a known harness format.
pub fn parse_session_bytes(
    harness: Harness,
    bytes: &[u8],
    source_path: Option<&Path>,
) -> Result<JauntBundle> {
    let mut bundle = match harness {
        Harness::ClaudeCode => claude_code::parse(bytes, source_path)?,
        Harness::Codex => codex::parse(bytes, source_path)?,
        Harness::Pi => pi::parse(bytes, source_path)?,
        Harness::OpenCode => opencode::parse(bytes, source_path)?,
        Harness::Antigravity => agy::parse(bytes, source_path)?,
    };
    if let Some(p) = source_path {
        bundle.source_path = Some(p.to_path_buf());
    }
    bundle.recompute_stats();
    Ok(bundle)
}

/// Emit a (typically compacted) `JauntBundle` to a target harness format, Markdown, or JSON.
pub fn emit_session(
    bundle: &JauntBundle,
    target: ExportTarget,
    out_override: Option<&Path>,
    roots: &HarnessRoots,
) -> Result<EmitResult> {
    let new_session_id = uuid::Uuid::new_v4().to_string();

    match target {
        ExportTarget::Harness(Harness::ClaudeCode) => {
            claude_code::write(bundle, &new_session_id, out_override, roots)
        }
        ExportTarget::Harness(Harness::Codex) => {
            codex::write(bundle, &new_session_id, out_override, roots)
        }
        ExportTarget::Harness(Harness::Pi) => {
            pi::write(bundle, &new_session_id, out_override, roots)
        }
        ExportTarget::Harness(Harness::OpenCode) => {
            opencode::write(bundle, &new_session_id, out_override, roots)
        }
        ExportTarget::Harness(Harness::Antigravity) => {
            agy::write(bundle, &new_session_id, out_override, roots)
        }
        ExportTarget::Markdown => export::write_markdown(bundle, &new_session_id, out_override),
        ExportTarget::Json => export::write_json(bundle, &new_session_id, out_override),
    }
}

/// Check if an executable exists on `$PATH` (or at an explicit path if `bin` contains `/`).
pub fn is_binary_installed(bin: &str) -> bool {
    if bin.is_empty() {
        return false;
    }
    let check_exec = |p: &Path| -> bool {
        let Ok(meta) = fs::metadata(p) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    };
    if bin.contains('/') || bin.contains('\\') {
        return check_exec(Path::new(bin));
    }
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| check_exec(&dir.join(bin)))
}

/// Shell-quote a string safely for POSIX shells (escapes single quotes, quotes empty/tilde/dash strings).
pub(crate) fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && !s.starts_with('~')
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_' | ':'))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Sanitize a tool call ID so strict providers (e.g. Anthropic `^[a-zA-Z0-9_-]+$`) accept it.
pub(crate) fn sanitize_tool_call_id(raw: &str, fallback_idx: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.is_empty() {
        format!("call_{}", fallback_idx)
    } else {
        cleaned
    }
}

/// Discover sessions across all 5 harnesses, sorted by `(matches_repo DESC, modified DESC)`.
pub fn discover_sessions(
    repo_cwd: &Path,
    harness_filter: Option<Harness>,
    roots: &HarnessRoots,
    limit: usize,
) -> Vec<DiscoveredSession> {
    let canonical_cwd = fs::canonicalize(repo_cwd).unwrap_or_else(|_| repo_cwd.to_path_buf());
    let mut found = Vec::new();

    let targets: Vec<Harness> = match harness_filter {
        Some(h) => vec![h],
        None => Harness::ALL.to_vec(),
    };

    for h in targets {
        if h == Harness::OpenCode {
            opencode::discover_via_cli(roots, &canonical_cwd, &mut found);
        }
        let Some(root) = roots.dir_for(h) else {
            continue;
        };
        if !root.exists() {
            continue;
        }
        match h {
            Harness::ClaudeCode => claude_code::discover(root, &canonical_cwd, &mut found),
            Harness::Codex => codex::discover(root, &canonical_cwd, &mut found),
            Harness::Pi => pi::discover(root, &canonical_cwd, &mut found),
            Harness::OpenCode => opencode::discover(root, &canonical_cwd, &mut found),
            Harness::Antigravity => agy::discover(root, &canonical_cwd, &mut found),
        }
    }

    found.sort_by(|a, b| {
        b.matches_repo
            .cmp(&a.matches_repo)
            .then_with(|| b.modified_epoch_secs.cmp(&a.modified_epoch_secs))
    });
    if limit > 0 && found.len() > limit {
        found.truncate(limit);
    }
    found
}

/// Helper: check if `session_cwd` refers to `repo_cwd` (exact match, nested inside `repo_cwd`,
/// or the git repository root containing `repo_cwd` — never arbitrary ancestor folders like `$HOME`).
pub fn cwd_matches_repo(session_cwd: Option<&Path>, repo_cwd: &Path) -> bool {
    let Some(sc) = session_cwd else {
        return false;
    };
    if sc.as_os_str().is_empty() {
        return false;
    }
    let sc_norm = fs::canonicalize(sc).unwrap_or_else(|_| sc.to_path_buf());
    let repo_norm = fs::canonicalize(repo_cwd).unwrap_or_else(|_| repo_cwd.to_path_buf());
    if sc_norm == repo_norm || sc_norm.starts_with(&repo_norm) {
        return true;
    }
    // If `repo_cwd` is a subdirectory inside a git repo, match sessions saved at that git repo root.
    if let Ok(git_root) = crate::fork::resolve_git_root(&repo_norm) {
        let root_norm = fs::canonicalize(&git_root).unwrap_or(git_root);
        if sc_norm == root_norm
            || (sc_norm.starts_with(&root_norm) && repo_norm.starts_with(&sc_norm))
        {
            return true;
        }
    }
    false
}

pub fn file_mtime_epoch(path: &Path) -> (u64, u64) {
    match fs::metadata(path) {
        Ok(m) => {
            let secs = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            (m.len(), secs)
        }
        Err(_) => (0, 0),
    }
}

/// Encode a path for Claude Code project directory naming (`/Users/a/b` -> `-Users-a-b`).
pub fn encode_claude_project_dir(cwd: &Path) -> String {
    let raw = cwd.to_string_lossy();
    let trimmed = if raw.len() > 1 {
        raw.trim_end_matches(['/', '\\'])
    } else {
        raw.as_ref()
    };
    trimmed
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == '.' {
                '-'
            } else {
                c
            }
        })
        .collect()
}

/// Encode a path for Pi session directory naming (`/Users/a/b` -> `--Users-a-b--`).
pub fn encode_pi_project_dir(cwd: &Path) -> String {
    let trimmed = cwd.to_string_lossy().trim_matches(['/', '\\']).to_string();
    let slug: String = trimmed
        .chars()
        .map(|c| if c == '/' || c == '\\' { '-' } else { c })
        .collect();
    format!("--{}--", slug)
}

/// Read first N bytes of a file for ultra-fast metadata sniffing during session discovery.
pub fn read_head_bytes(path: &Path, max_bytes: usize) -> Vec<u8> {
    use std::io::Read;
    let Ok(mut f) = fs::File::open(path) else {
        return Vec::new();
    };
    let mut buf = vec![0u8; max_bytes];
    let n = f.read(&mut buf).unwrap_or(0);
    buf.truncate(n);
    buf
}

/// Walk directory recursively up to `max_depth`, collecting files matching predicate.
pub fn walk_files(
    root: &Path,
    max_depth: usize,
    pred: &dyn Fn(&Path) -> bool,
    out: &mut Vec<PathBuf>,
) {
    walk_inner(root, 0, max_depth, pred, out);
}

fn walk_inner(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    pred: &dyn Fn(&Path) -> bool,
    out: &mut Vec<PathBuf>,
) {
    if depth > max_depth {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            walk_inner(&path, depth + 1, max_depth, pred, out);
        } else if ft.is_file() && pred(&path) {
            out.push(path);
        }
    }
}
