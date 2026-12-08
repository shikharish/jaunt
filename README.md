# `relay`

**Lossless local session teleportation and parallel model racing across Claude Code, Codex, Pi, OpenCode, and Antigravity (`agy`).**

Single-binary Rust CLI · **Zero cloud calls** · **Zero LLM compaction** · **13.1 ms on 10 MB transcripts** · **69 ms dirty-worktree parallel forks**

---

## The Problem

You are 40 minutes deep into a gnarly refactor. Your agent has read 18 files, tried two dead ends, left dirty uncommitted edits in your working tree, and hit a compiler error. Then:

```text
Usage limit reached. Your limit will reset in 4 hours.
```

Or your model starts looping on the same bug and you want a second frontier model to take over — or race two models side-by-side on the exact same dirty checkpoint.

Existing transcript converters (`session-migrate`, `ctxmv`) just translate bloated raw JSONL into bloated raw JSONL — dumping 80,000 tokens of stale file reads and old reasoning straight into your new session.

**`relay` fixes both problems in one single binary:**

1. **Deterministic, zero-LLM compaction** — Parses native on-disk logs into a canonical Intermediate Representation (`RelayBundle`), stripping **75–99%+** of noisy tool-output and reasoning bloat in **milliseconds** while **losslessly preserving 100% of critical state**:
   - Exact files read (deduplicated with merged line ranges) & modified files
   - Failing commands + exact `stderr`, compiler diagnostics, and stack traces
   - Live dirty `git diff` hunks (staged, unstaged, untracked, and binary-aware)
   - Verified architectural decisions, constraints, and open TODOs
   - Strict `--budget <tokens>` ceiling — zero API calls, 100% deterministic
2. **One-command native teleportation (`relay to <target>`)** — Auto-discovers your active repo session, compiles compacted state directly into the target harness's native on-disk format, and prints the exact 1-command resume.
3. **Dirty-worktree parallel model racing (`relay fork` + `relay compare`)** — Atomically creates two isolated `git worktree`s carrying your exact dirty staged, unstaged, binary, and untracked edits into both slots, compiles native sessions for two harnesses, runs your test suite in parallel across both worktrees, and cleanly applies the winning solution back to your primary tree.
4. **Context bloat X-ray (`relay inspect` / `relay watch`)** — Shows exactly where your context window is being burned before you switch or compact.

---

## Why `relay` vs Raw Converters

| Capability | `relay` | Raw format converters |
|---|---|---|
| Native 5-harness support (Claude Code, Codex, Pi, OpenCode, Antigravity) | **Yes (parse + emit + auto-detect)** | Partial (2–3 harnesses) |
| Deterministic zero-LLM bloat compaction (`--budget`) | **Yes (75–99% stripped, 0 API calls)** | No (copies raw 100K+ token bloat) |
| Guaranteed critical-state retention (errors, modified files, decisions, TODOs) | **Yes (100% verified)** | Lost in truncation |
| Live dirty `git diff` hunks attached automatically | **Yes (binary-safe)** | No |
| Dirty-worktree `relay fork` (carries staged + unstaged + untracked + binary) | **Yes (68.8 ms median)** | No |
| Parallel test scoring + atomic winner merge (`relay compare --apply`) | **Yes** | No |
| Live context bloat profiler (`relay inspect` / `relay watch`) | **Yes** | No |
| Speed on 10 MB transcript | **13.1 ms pipeline / 20.0 ms CLI** | Seconds (Python/Node) |

---

## See It in Action

```text
$ relay inspect --budget 8000

RELAY INSPECT  Claude Code  (cc-demo-ratelimit-7f3a)  16 turns
  model   claude-opus-4-6

  CONTEXT BREAKDOWN  (56,265 est. tokens total)
  tool outputs   █████████████████████████░░░░░░░    44,406 tok  ( 78.9%)
  thinking       ████░░░░░░░░░░░░░░░░░░░░░░░░░░░░     7,385 tok  ( 13.1%)
  assistant      ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░       175 tok  (  0.3%)
  tool calls     ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░       239 tok  (  0.4%)
  system         ██░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░     4,026 tok  (  7.2%)
  user prompts   ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░        34 tok  (  0.1%)

  CRITICAL STATE DETECTED (100% preserved on teleport)
  files read: 1 (deduped)  |  modified: 1  |  failing cmds: 1  |  decisions: 2  |  open TODOs: 2

  PROJECTED TELEPORT (@ --budget 8,000): 56,265 -> 1,387 tokens (-97.5% bloat stripped)
```

```text
$ relay to codex --budget 8000

RELAY TELEPORT  Claude Code -> codex  (8ms)
  compaction  56,265 -> 1,387 tokens (-97.5% bloat | budget 8,000)
  retained    1 failing err | 1 modified file | 2 decisions | 2 open TODOs | 532 git diff bytes
  stripped    13 folded tool outputs | 7 thinking blocks | 5 dup file reads
  session     9c0531af-2888-40bf-a3bf-ed4afe019629
  written     ~/.codex/sessions/2026/12/07/rollout-...-9c0531af-....jsonl (9.5 KB)

  RESUME: codex resume 9c0531af-2888-40bf-a3bf-ed4afe019629
```

```text
$ relay fork codex pi --budget 8000

RELAY FORK READY  id=20261207-235133-3e9b1e  (69ms)
  state   carried dirty checkpoint (423 staged B, 371 unstaged B, 1 untracked file) into BOTH worktrees

  SLOT A  Codex (relay/20261207-235133-3e9b1e/codex)
    worktree  .relay/worktrees/20261207-235133-3e9b1e/codex
    launch    cd '.relay/worktrees/.../codex' && codex resume cddd8b47-...
  SLOT B  Pi (relay/20261207-235133-3e9b1e/pi)
    worktree  .relay/worktrees/20261207-235133-3e9b1e/pi
    launch    cd '.relay/worktrees/.../pi' && pi --session ~/.pi/agent/sessions/...

$ relay compare --test-cmd "cargo test"

RELAY COMPARE  fork=20261207-235133-3e9b1e

  METRIC                  [A] codex                     [B] pi
  ----------------------------------------------------------------------------------
  Harness                 Codex                         Pi
  Files touched (new)     1 file(s)                     1 file(s)
  Diff vs HEAD            +5 / -4 (2 files)             +5 / -4 (2 files)
  Test suite              PASS (11ms)                   FAIL exit 1 (10ms)

  RECOMMENDED WINNER: codex — codex passed tests (11ms) while pi failed (exit 1)
  APPLY: relay compare 20261207-235133-3e9b1e --apply codex --cleanup
```

Run the self-contained interactive demo right now (creates a temporary sandbox repo and cleans up after itself):

```bash
./demo/run_demo.sh
```

---

## Install & Build

Requires Rust 1.85+ and `git`:

```bash
git clone https://github.com/your-org/relay.git
cd relay
cargo build --release
# Binary is at ./target/release/relay
```

Install onto your `$PATH`:

```bash
cargo install --path .
```

---

## Supported Harnesses & Native Formats

| Harness | CLI Flag | Native On-Disk Store | 1-Command Resume |
|---|---|---|---|
| **Claude Code** | `claude` | `~/.claude/projects/<encoded-cwd>/<uuid>.jsonl` | `claude --resume <id>` |
| **Codex** | `codex` | `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` | `codex resume <id>` |
| **Pi** | `pi` | `~/.pi/agent/sessions/--<cwd>--/*.jsonl` | `pi --session <path>` |
| **OpenCode** | `opencode` | `~/.local/share/opencode/storage/` (single-file JSON & storage tree) | `opencode import <path> && opencode -s <id>` |
| **Antigravity** | `agy` | `~/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript.jsonl` | `agy --resume <id>` |
| **Markdown / JSON** | `markdown`, `json` | `.relay/handoff-*.md` / `.relay/bundle-*.json` | Portable handoff / canonical IR |

Override any store directory via environment variables: `RELAY_CLAUDE_DIR`, `RELAY_CODEX_DIR`, `RELAY_PI_DIR`, `RELAY_OPENCODE_DIR`, `RELAY_AGY_DIR`.

---

## Command Reference

```bash
# 1. Inspect where your context bloat is coming from (alias: `relay stats`)
relay inspect [session-file] [--budget 12000] [--json]

# 2. Teleport active repo session (or --from <file>) into any target harness
relay to <claude|codex|pi|opencode|agy|markdown|json> \
  [--from <path>] [--budget 12000] [--out <path>] [--no-git] [--launch] [--dry-run] [--json]

# 3. Fork TWO parallel dirty git worktrees carrying staged + unstaged + binary + untracked edits
relay fork <harnessA> <harnessB> [--from <path>] [--budget 12000] [--json]

# 4. Score both worktrees side-by-side (parallel test runner) & atomically apply the winner
relay compare [fork-id] [--test-cmd "cargo test"] [--apply <a|b|label>] [--pick] [--cleanup] [--json]

# 5. Clean up fork worktrees & temporary `relay/*` branches
relay cleanup [fork-id | --all] [--json]

# 6. Live-watch an active session for context bloat spikes
relay watch [session-file] [--warn-tokens 80000] [--interval-ms 1000] [--once] [--json]

# 7. Discover sessions across all 5 harnesses & check local setup (alias: `relay doctors`)
relay list [--harness <name>] [--all] [--json]
relay doctor [--json]
```

---

## Benchmarks

Measured on Apple Silicon (`macos-aarch64`) using `./benchmarks/run_bench.sh` against synthetic realistic multi-turn JSONL transcripts on a dirty git repository (staged + unstaged + binary + untracked files). Full verified results are checked into [`benchmarks/results.json`](benchmarks/results.json) (baseline pre-optimization numbers in [`benchmarks/baseline.json`](benchmarks/baseline.json)).

### Parse + Compact + Git Diff + Emit Throughput & Information Retention

| Workload | Input Size | Parse | Compact + Git | Emit | **Total Pipeline** | **CLI End-to-End** | Throughput | Bloat Stripped | Critical State Retained |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `120KB_midbug` | 0.1 MB | 0.12 ms | 5.99 ms | 0.16 ms | **6.27 ms** | **9.67 ms** | 21.3 MB/s | **96.9%** (`39.6k → 1.2k` tok) | **6 / 6 (100%)** |
| `1MB` | 1.0 MB | 0.61 ms | 5.40 ms | 0.19 ms | **6.22 ms** | **9.32 ms** | 165.7 MB/s | **99.1%** (`307.8k → 2.8k` tok) | **6 / 6 (100%)** |
| `10MB` | 10.0 MB | 3.05 ms | 9.51 ms | 0.55 ms | **13.07 ms** | **20.04 ms** | **767.6 MB/s** | **99.6%** (`3.0M → 11.9k` tok) | **6 / 6 (100%)** |
| `50MB` | 50.0 MB | 13.15 ms | 23.38 ms | 0.58 ms | **37.05 ms** | **61.80 ms** | **1,350.0 MB/s** | **99.9%** (`15.0M → 11.9k` tok) | **6 / 6 (100%)** |

> **Target check:** 10 MB pipeline is **13.07 ms** (**11.5× faster** than the `<150 ms` target; even full cold CLI end-to-end is **20.04 ms**). Automated information-retention checks verify **6/6 (100%)** retention on re-parsed emitted target files: user goal, modified file paths, exact failing compiler `stderr` + panic traces, explicit architectural decisions, open TODOs, and live dirty `git diff` hunks.

### Dirty-Worktree `relay fork` Latency

Creates 2 isolated `git worktree`s, carries staged + unstaged + binary patches and untracked files into both, and compiles 2 native harness sessions:

| Metric | Baseline | **Optimized** | Target |
|---|---:|---:|---:|
| Median (5 runs) | 127.16 ms | **68.76 ms** | `<250 ms` (**3.6× faster**) |
| Min / Max | 125.37 / 129.93 ms | **64.43 / 69.46 ms** | — |

### Head-to-Head Compaction Evaluation (`raw copy` vs `tail trim` vs `relay`)

Evaluated across 6 multi-turn coding sessions (Rust, Python, TypeScript, Go with crashed trailing JSONL, Postgres SQL, and a 120-turn marathon session) plus a tiny chat-only edge case (`./benchmarks/run_eval.sh` → [`benchmarks/eval_results.json`](benchmarks/eval_results.json)):

| Strategy | Within `--budget` | Explicit State Recall | Dirty `git diff` Retained | Avg Cut (6 coding tasks) |
|---|---:|---:|---:|---:|
| Raw transcript copy | 0 / 6 | 36 / 42 (85.7%) | 0 / 6 | 0.0% |
| Naive tail trim (keep newest turns) | 6 / 6 | 6 / 42 (14.3%) | 0 / 6 | 95.8% |
| **`relay` deterministic compaction** | **6 / 6** | **42 / 42 (100.0%)** | **6 / 6** | **97.9% (6.4 ms avg)** |

### Real On-Disk Session Corpus (327 Anonymized Real Sessions)

Measured over 327 real local coding-agent logs (21 Pi + 306 Antigravity, **7,482,490 input tokens total**, `--budget 12000`, zero parse errors or warnings, **327/327** within budget; [`benchmarks/real_corpus_summary.json`](benchmarks/real_corpus_summary.json)):

| Real Session Size Bucket | Sessions | Median Input → Compacted | Median Reduction | Min / Max Cut | p95 Latency |
|---|---:|---:|---:|---:|---:|
| `<5k tok` (small / chat) | 106 | 2,808 → 1,390 tok | 43.5% | 0.0% / 95.2% | <1 ms |
| `5k–15k tok` (short) | 119 | 5,748 → 2,553 tok | 62.9% | 23.2% / 91.1% | <1 ms |
| `15k–100k tok` (mid-task) | 93 | 25,495 → 1,493 tok | **93.4%** | 76.3% / 98.7% | 2 ms |
| `100k+ tok` (marathon) | 9 | 287,593 → 11,904 tok | **96.2%** | 89.5% / 98.5% | 8 ms |

**Honest limits:**
- **Tiny chat-only threads** with zero tool bloat grow slightly from the structured handoff header (measured `147 → 379 tok`, `+232 tok` overhead) — compact only when tool output or thinking bloats the window.
- **Marathon sessions with 100+ files read** cap the deduplicated read ledger to the 24 most recently read files so `--budget` is never exceeded.
- **Rule-based extraction** guarantees explicit constraints, modified files, failing `stderr`, TODOs, and dirty `git diff`, whereas unmarked conversational pronouns (`"go with option B"`) are only kept while turn budget remains.

### Reproduce Benchmarks & Tests

```bash
# Run full unit + 25-matrix round-trip + dirty-worktree E2E + 50MB torture test suite
cargo test

# Re-run throughput + dirty-worktree fork benchmarks (benchmarks/results.json)
./benchmarks/run_bench.sh

# Re-run head-to-head raw vs tail-trim vs relay evaluation (benchmarks/eval_results.json)
./benchmarks/run_eval.sh
```

---

## Architecture

```text
  Claude Code (.jsonl) ──┐
  Codex       (.jsonl) ──┤   SIMD memchr line split + Rayon parallel parse
  Pi          (.jsonl) ──┼──► Canonical RelayBundle IR (src/ir.rs)
  OpenCode    (.json)  ──┤          │
  Antigravity (.jsonl) ──┘          ▼
                          Deterministic Zero-LLM Compactor (src/compact.rs)
                          • Deduplicated file-read ledger (merged line ranges)
                          • Exact failing stderr / compiler error block extractor
                          • Decisions & open TODO extractor
                          • Zero-clone tool-output folding & thinking stripping
                          • Parallel live dirty git diff capture (src/git_state.rs)
                          • Strict --budget <tokens> Tier-1 protected allocation
                                    │
                  ┌─────────────────┴─────────────────┐
                  ▼                                   ▼
     Native Target Writers (src/parsers/)     Dirty-Worktree Engine (src/fork.rs)
     • claude_code, codex, pi, opencode, agy  • Atomic staged/unstaged/binary/untracked carry
     • Markdown handoff & RelayBundle JSON    • Parallel `relay compare --test-cmd`
     • 1-command native resume output         • Atomic `--apply` with HEAD-drift rollback guard
```

---

## Privacy & Safety Guarantees

- **100% local & offline:** `relay` never makes network requests, never calls an LLM API, and never sends code or transcripts anywhere.
- **Clean git repos:** `.relay/` and `.relay-handoff.md` are added automatically to `.git/info/exclude`, so `relay fork` never pollutes `git status`.
- **Atomic safety:** If creating the second worktree fails, the first is rolled back. If your primary repo `HEAD` moves before `relay compare --apply`, `relay` refuses safely instead of clobbering commits — and backs up primary patches before applying so any patch error restores your working tree cleanly.
- **Crash-resilient parsing:** Truncated or corrupt trailing JSONL lines (e.g., from a SIGKILL mid-turn) are skipped gracefully with a warning count instead of failing the teleport.

---

## License

MIT
