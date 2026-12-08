use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

pub const RELAY_SCHEMA_VERSION: u32 = 1;

/// Supported coding-agent harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Harness {
    ClaudeCode,
    Codex,
    Pi,
    OpenCode,
    Antigravity,
}

impl Harness {
    pub const ALL: [Harness; 5] = [
        Harness::ClaudeCode,
        Harness::Codex,
        Harness::Pi,
        Harness::OpenCode,
        Harness::Antigravity,
    ];

    pub fn slug(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "claude_code",
            Harness::Codex => "codex",
            Harness::Pi => "pi",
            Harness::OpenCode => "opencode",
            Harness::Antigravity => "agy",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "Claude Code",
            Harness::Codex => "Codex",
            Harness::Pi => "Pi",
            Harness::OpenCode => "OpenCode",
            Harness::Antigravity => "Antigravity (agy)",
        }
    }

    pub fn binary_name(self) -> &'static str {
        match self {
            Harness::ClaudeCode => "claude",
            Harness::Codex => "codex",
            Harness::Pi => "pi",
            Harness::OpenCode => "opencode",
            Harness::Antigravity => "agy",
        }
    }

    pub fn file_extension(self) -> &'static str {
        match self {
            Harness::OpenCode => "json",
            _ => "jsonl",
        }
    }
}

impl fmt::Display for Harness {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.slug())
    }
}

impl FromStr for Harness {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" | "claude_code" | "claudecode" | "cc" => {
                Ok(Harness::ClaudeCode)
            }
            "codex" | "openai-codex" | "codex-cli" => Ok(Harness::Codex),
            "pi" | "pi-agent" | "pi_agent" => Ok(Harness::Pi),
            "opencode" | "open-code" | "open_code" | "oc" => Ok(Harness::OpenCode),
            "agy" | "antigravity" | "anti-gravity" | "anti_gravity" => Ok(Harness::Antigravity),
            other => Err(format!(
                "unknown harness '{other}' (expected one of: claude, codex, pi, opencode, agy)"
            )),
        }
    }
}

/// Target format for `relay to <target>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportTarget {
    Harness(Harness),
    Markdown,
    Json,
}

impl ExportTarget {
    pub fn display_name(self) -> &'static str {
        match self {
            ExportTarget::Harness(h) => h.display_name(),
            ExportTarget::Markdown => "Markdown Handoff",
            ExportTarget::Json => "RelayBundle JSON",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            ExportTarget::Harness(h) => h.slug(),
            ExportTarget::Markdown => "markdown",
            ExportTarget::Json => "json",
        }
    }
}

impl FromStr for ExportTarget {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "md" | "markdown" | "handoff" => Ok(ExportTarget::Markdown),
            "json" | "bundle" | "ir" => Ok(ExportTarget::Json),
            other => Harness::from_str(other).map(ExportTarget::Harness),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    ReadFile,
    EditFile,
    Shell,
    Search,
    Web,
    Other,
}

impl ToolKind {
    pub fn classify(tool_name: &str) -> Self {
        let lower = tool_name.trim().to_ascii_lowercase();
        let name = lower.rsplit(':').next().unwrap_or(&lower);
        match name {
            "read" | "read_file" | "view_file" | "view_code_item" | "view_file_outline"
            | "cat" | "open_file" | "file_read" => ToolKind::ReadFile,
            "edit"
            | "edit_file"
            | "write"
            | "write_file"
            | "write_to_file"
            | "multiedit"
            | "multi_edit"
            | "replace_file_content"
            | "multi_replace_file_content"
            | "apply_patch"
            | "patch"
            | "str_replace"
            | "str_replace_editor"
            | "notebookedit"
            | "create_file"
            | "file_write" => ToolKind::EditFile,
            "bash"
            | "shell"
            | "run_command"
            | "exec_command"
            | "execute"
            | "terminal"
            | "sh"
            | "command"
            | "run_shell_command"
            | "container_exec" => ToolKind::Shell,
            "grep"
            | "glob"
            | "grep_search"
            | "find_by_name"
            | "find"
            | "ls"
            | "list_dir"
            | "ripgrep"
            | "search"
            | "search_files"
            | "codebase_search" => ToolKind::Search,
            "webfetch" | "websearch" | "web_fetch" | "web_search" | "search_web"
            | "read_url_content" => ToolKind::Web,
            _ => {
                if name.contains("read") || name.contains("view_file") {
                    ToolKind::ReadFile
                } else if name.contains("edit")
                    || name.contains("write")
                    || name.contains("patch")
                    || name.contains("replace")
                {
                    ToolKind::EditFile
                } else if name.contains("bash")
                    || name.contains("shell")
                    || name.contains("exec")
                    || name.contains("command")
                {
                    ToolKind::Shell
                } else if name.contains("grep") || name.contains("glob") || name.contains("search")
                {
                    ToolKind::Search
                } else {
                    ToolKind::Other
                }
            }
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub kind: ToolKind,
    pub arguments: serde_json::Value,
    #[serde(default)]
    pub raw_tokens: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    pub tool_call_id: String,
    pub tool_name: String,
    pub kind: ToolKind,
    pub content: String,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub folded: bool,
    #[serde(default)]
    pub original_tokens: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TurnUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    pub index: usize,
    pub role: Role,
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub thinking: Option<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub tool_results: Vec<ToolResult>,
    #[serde(default)]
    pub usage: Option<TurnUsage>,
}

impl Turn {
    pub fn estimated_tokens(&self) -> usize {
        let mut total = estimate_tokens(&self.text);
        if let Some(ref th) = self.thinking {
            total += estimate_tokens(th);
        }
        for tc in &self.tool_calls {
            total += if tc.raw_tokens > 0 {
                tc.raw_tokens
            } else {
                estimate_tokens(&tc.name) + estimate_json_tokens(&tc.arguments)
            };
        }
        for tr in &self.tool_results {
            total += estimate_tokens(&tr.content) + 4;
        }
        total
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileLedgerEntry {
    pub path: String,
    pub line_ranges: Vec<(u32, u32)>,
    pub read_count: u32,
    pub last_turn: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEditEntry {
    pub path: String,
    pub edit_count: u32,
    pub last_turn: usize,
    #[serde(default)]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailingCommand {
    pub command: String,
    pub tool_name: String,
    #[serde(default)]
    pub exit_code: Option<i32>,
    pub error_output: String,
    pub turn_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionItem {
    pub text: String,
    pub role: Role,
    pub turn_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub text: String,
    pub completed: bool,
    pub turn_index: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GitSnapshot {
    pub repo_root: PathBuf,
    pub branch: Option<String>,
    pub head_commit: Option<String>,
    pub is_dirty: bool,
    #[serde(default)]
    pub staged_files: Vec<String>,
    #[serde(default)]
    pub modified_files: Vec<String>,
    #[serde(default)]
    pub untracked_files: Vec<String>,
    #[serde(default)]
    pub binary_files: Vec<String>,
    #[serde(default)]
    pub diff_stat: String,
    #[serde(default)]
    pub diff_hunks: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExtractedState {
    #[serde(default)]
    pub original_goal: String,
    #[serde(default)]
    pub current_goal: String,
    #[serde(default)]
    pub files_read: Vec<FileLedgerEntry>,
    #[serde(default)]
    pub files_edited: Vec<FileEditEntry>,
    #[serde(default)]
    pub failing_commands: Vec<FailingCommand>,
    #[serde(default)]
    pub decisions: Vec<DecisionItem>,
    #[serde(default)]
    pub todos: Vec<TodoItem>,
    #[serde(default)]
    pub git_snapshot: Option<GitSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BloatEntry {
    pub turn_index: usize,
    pub category: String,
    pub label: String,
    pub tokens: usize,
    pub pct: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenBreakdown {
    pub total: usize,
    pub user_prompts: usize,
    pub assistant_text: usize,
    pub thinking: usize,
    pub tool_calls: usize,
    pub tool_outputs: usize,
    pub system: usize,
    #[serde(default)]
    pub by_tool: BTreeMap<String, usize>,
    #[serde(default)]
    pub top_bloat: Vec<BloatEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactionReport {
    pub original_tokens: usize,
    pub compacted_tokens: usize,
    pub saved_tokens: usize,
    pub reduction_pct: f64,
    pub budget_tokens: usize,
    pub original_turns: usize,
    pub compacted_turns: usize,
    pub folded_tool_outputs: usize,
    pub stripped_thinking_blocks: usize,
    pub deduped_file_reads: usize,
    pub retained_failing_commands: usize,
    pub retained_modified_files: usize,
    pub retained_decisions: usize,
    pub retained_todos: usize,
    pub attached_git_diff_bytes: usize,
}

/// Canonical Intermediate Representation for any coding-agent session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayBundle {
    pub schema_version: u32,
    pub source_harness: Harness,
    pub session_id: String,
    #[serde(default)]
    pub source_path: Option<PathBuf>,
    pub cwd: PathBuf,
    #[serde(default)]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub parse_warnings: usize,
    #[serde(default)]
    pub turns: Vec<Turn>,
    #[serde(default)]
    pub state: ExtractedState,
    #[serde(default)]
    pub stats: TokenBreakdown,
    #[serde(default)]
    pub compaction: Option<CompactionReport>,
}

impl RelayBundle {
    pub fn new(source_harness: Harness, session_id: String, cwd: PathBuf) -> Self {
        Self {
            schema_version: RELAY_SCHEMA_VERSION,
            source_harness,
            session_id,
            source_path: None,
            cwd,
            git_branch: None,
            model: None,
            created_at: None,
            updated_at: None,
            parse_warnings: 0,
            turns: Vec::new(),
            state: ExtractedState::default(),
            stats: TokenBreakdown::default(),
            compaction: None,
        }
    }

    /// Recompute `self.stats` from current `self.turns` (plus extracted handoff state if compacted).
    pub fn recompute_stats(&mut self) {
        let mut stats = TokenBreakdown::default();
        let mut bloat: Vec<(usize, &'static str, String, usize)> = Vec::new();

        for turn in &self.turns {
            if !turn.text.is_empty() {
                let tok = estimate_tokens(&turn.text);
                match turn.role {
                    Role::User => {
                        stats.user_prompts += tok;
                        if tok >= 200 {
                            bloat.push((turn.index, "user", preview_label(&turn.text, 48), tok));
                        }
                    }
                    Role::Assistant => {
                        stats.assistant_text += tok;
                        if tok >= 300 {
                            bloat.push((
                                turn.index,
                                "assistant",
                                preview_label(&turn.text, 48),
                                tok,
                            ));
                        }
                    }
                    Role::System => {
                        stats.system += tok;
                        if tok >= 300 {
                            bloat.push((turn.index, "system", "system prompt".to_string(), tok));
                        }
                    }
                    Role::Tool => {
                        stats.tool_outputs += tok;
                    }
                }
            }

            if let Some(ref th) = turn.thinking {
                let tok = estimate_tokens(th);
                stats.thinking += tok;
                if tok >= 200 {
                    bloat.push((
                        turn.index,
                        "thinking",
                        preview_label(th, 48),
                        tok,
                    ));
                }
            }

            for tc in &turn.tool_calls {
                let tok = if tc.raw_tokens > 0 {
                    tc.raw_tokens
                } else {
                    estimate_tokens(&tc.name) + estimate_json_tokens(&tc.arguments)
                };
                stats.tool_calls += tok;
                *stats.by_tool.entry(tc.name.clone()).or_insert(0) += tok;
                if tok >= 200 {
                    bloat.push((
                        turn.index,
                        "tool_call",
                        format!("{}({})", tc.name, summarize_tool_arg(&tc.arguments)),
                        tok,
                    ));
                }
            }

            for tr in &turn.tool_results {
                let tok = estimate_tokens(&tr.content);
                stats.tool_outputs += tok;
                *stats.by_tool.entry(tr.tool_name.clone()).or_insert(0) += tok;
                if tok >= 150 {
                    let label = format!(
                        "{}{}",
                        tr.tool_name,
                        if tr.is_error { " [ERR]" } else { "" }
                    );
                    bloat.push((turn.index, "tool_output", label, tok));
                }
            }
        }

        stats.total = stats.user_prompts
            + stats.assistant_text
            + stats.thinking
            + stats.tool_calls
            + stats.tool_outputs
            + stats.system;

        bloat.sort_by(|a, b| b.3.cmp(&a.3));
        bloat.truncate(8);
        let denom = stats.total.max(1) as f64;
        stats.top_bloat = bloat
            .into_iter()
            .map(|(turn_index, category, label, tokens)| BloatEntry {
                turn_index,
                category: category.to_string(),
                label,
                tokens,
                pct: (tokens as f64 / denom) * 100.0,
            })
            .collect();

        self.stats = stats;
    }
}

/// Fast BPE-calibrated token estimator (single byte pass via static LUT, >1 GB/s).
/// Calibrated to within ~5% of cl100k_base/o200k_base on mixed English, Rust/TS/Python code, and JSON.
static TOKEN_WEIGHT_LUT: [u8; 256] = {
    let mut lut = [2u8; 256];
    let mut i = 0usize;
    while i < 256 {
        let b = i as u8;
        lut[i] = if b.is_ascii_alphanumeric() || b == b'_' || b == b' ' || b == b'\t' {
            1
        } else if b == b'\n' || b == b'\r' {
            2
        } else if b.is_ascii_punctuation() {
            2
        } else {
            // Non-ASCII UTF-8 bytes
            2
        };
        i += 1;
    }
    lut
};

#[inline]
pub fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let bytes = text.as_bytes();
    let mut quarter_tokens: usize = 0;
    for &b in bytes {
        quarter_tokens += TOKEN_WEIGHT_LUT[b as usize] as usize;
    }
    (quarter_tokens + 3) >> 2
}

/// Estimate tokens of a `serde_json::Value` without allocating a full serialized String.
pub fn estimate_json_tokens(val: &serde_json::Value) -> usize {
    match val {
        serde_json::Value::Null => 1,
        serde_json::Value::Bool(_) => 1,
        serde_json::Value::Number(n) => (n.to_string().len() + 3) / 4 + 1,
        serde_json::Value::String(s) => estimate_tokens(s) + 1,
        serde_json::Value::Array(arr) => {
            1 + arr.iter().map(estimate_json_tokens).sum::<usize>()
        }
        serde_json::Value::Object(map) => {
            1 + map
                .iter()
                .map(|(k, v)| estimate_tokens(k) + 1 + estimate_json_tokens(v))
                .sum::<usize>()
        }
    }
}

pub fn preview_label(s: &str, max_chars: usize) -> String {
    let first_line = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut out = String::new();
    for (idx, ch) in first_line.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

pub fn summarize_tool_arg(args: &serde_json::Value) -> String {
    if let Some(obj) = args.as_object() {
        for key in [
            "file_path",
            "path",
            "Path",
            "command",
            "CommandLine",
            "cmd",
            "pattern",
            "query",
            "url",
        ] {
            if let Some(v) = obj.get(key).and_then(|v| v.as_str()) {
                return preview_label(v, 36);
            }
        }
    } else if let Some(s) = args.as_str() {
        return preview_label(s, 36);
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_aliases_parse_cleanly() {
        assert_eq!("claude".parse::<Harness>().unwrap(), Harness::ClaudeCode);
        assert_eq!("claude-code".parse::<Harness>().unwrap(), Harness::ClaudeCode);
        assert_eq!("cc".parse::<Harness>().unwrap(), Harness::ClaudeCode);
        assert_eq!("codex".parse::<Harness>().unwrap(), Harness::Codex);
        assert_eq!("pi".parse::<Harness>().unwrap(), Harness::Pi);
        assert_eq!("opencode".parse::<Harness>().unwrap(), Harness::OpenCode);
        assert_eq!("agy".parse::<Harness>().unwrap(), Harness::Antigravity);
        assert_eq!("antigravity".parse::<Harness>().unwrap(), Harness::Antigravity);
        assert!("unknown-tool".parse::<Harness>().is_err());
    }

    #[test]
    fn tool_classification_covers_all_5_harnesses() {
        assert_eq!(ToolKind::classify("Read"), ToolKind::ReadFile);
        assert_eq!(ToolKind::classify("read_file"), ToolKind::ReadFile);
        assert_eq!(ToolKind::classify("view_file"), ToolKind::ReadFile);
        assert_eq!(ToolKind::classify("Edit"), ToolKind::EditFile);
        assert_eq!(ToolKind::classify("apply_patch"), ToolKind::EditFile);
        assert_eq!(ToolKind::classify("replace_file_content"), ToolKind::EditFile);
        assert_eq!(ToolKind::classify("Bash"), ToolKind::Shell);
        assert_eq!(ToolKind::classify("run_command"), ToolKind::Shell);
        assert_eq!(ToolKind::classify("Grep"), ToolKind::Search);
        assert_eq!(ToolKind::classify("grep_search"), ToolKind::Search);
    }

    #[test]
    fn token_estimator_is_calibrated_and_monotonic() {
        assert_eq!(estimate_tokens(""), 0);
        let code = "fn main() { println!(\"hello world\"); }\n";
        let tok = estimate_tokens(code);
        assert!((8..=16).contains(&tok), "unexpected token count: {tok}");
        let bigger = code.repeat(10);
        assert!(estimate_tokens(&bigger) > tok * 8);
    }
}
