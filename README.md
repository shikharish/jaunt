# jaunt

`jaunt` moves a coding-agent session from one tool to another. It reads the session file that Claude
Code, Codex, Pi, OpenCode, or Antigravity saved on disk, trims it to a token budget with fixed rules
(no model calls, nothing leaves your machine), and writes a session the next tool can open.

Typical use: your agent hits a usage limit halfway through a task, and you continue in another tool
without explaining everything again.

## Quick start

### 1. Install

Requires Rust 1.85+ and `git`:

```bash
cargo install --git https://github.com/shikharish/jaunt
```

Or from a local clone:

```bash
cargo install --path .
```

### 2. Check your setup

```bash
jaunt doctor
```

This checks which tools are installed and where their local session folders live. No config file or
API key is needed.

### 3. Move a session (or race two tools)

Run inside your project folder:

```bash
jaunt to codex                          # newest session for this repo -> Codex; prints the resume command
jaunt to claude --budget 8000 --launch  # trim to ~8,000 tokens and open Claude Code directly
jaunt to markdown -o - | pbcopy         # copy a plain markdown handoff to your clipboard
jaunt fork codex pi                     # two git worktrees with your uncommitted changes + one session each
jaunt compare --test-cmd "cargo test" --apply auto --cleanup   # run tests in both, merge winner, clean up
```

Try a self-contained demo in a throwaway repo (never touches your real sessions):

```bash
./demo/run_demo.sh
```

---

## Supported tools (tested against the real CLIs)

| Tool (version tested) | jaunt writes a session the tool opens | jaunt reads the tool's sessions | How you continue |
|---|---|---|---|
| Claude Code 2.1.337 | yes, 9/9 facts reached the model | yes | `claude --resume <id>` |
| Codex 0.174.0 | yes, 9/9 | yes | `codex resume <id>` |
| OpenCode 1.19.6 | yes, 9/9, through `opencode import` | yes, through `opencode export` (automatic) | `opencode import <file> && opencode -s <id>` |
| Pi 1.8.0 | yes, 9/9; interactive screen opens cleanly | yes | `pi --session <file>` |
| Antigravity (agy) | **no native resume** (see below); handoff carries 9/9 facts | yes (its transcript logs) | `agy -i "$(cat jaunt-handoff.md)"` |

How this is checked ([`benchmarks/harness_load/`](benchmarks/harness_load/)):

- **Writing:** jaunt converts a stalled Claude Code session (a half-done Rust refactor with a
  compile error and uncommitted changes) into each tool's format inside a throwaway home folder.
  The real CLI resumes it and asks one question against a local fake model server. The test passes
  when the CLI finishes the turn and all 9 needed facts (goal, changed file, error code and text,
  decision, constraint, open TODO, uncommitted diff, untracked file) appear in the request sent to
  the model ([`harness_load_results.json`](benchmarks/harness_load_results.json)).
- **Strict API rules:** the fake server returns 400, like the real APIs, when a request breaks their
  structural rules (every tool call has a result, no empty text, no unsigned reasoning blocks).
  Calibrated on the tools' own native sessions (0 false flags).
- **Many real sessions:** 93 real sessions × 4 tools = **372/372** load with 0 API-rule errors,
  and the latest user message reaches the model every time
  ([`mass_load_results.json`](benchmarks/mass_load_results.json)).
- **Reading:** each real CLI runs one turn with a shell command against the fake server and saves
  its own session; jaunt recovers the prompt, command, output, and reply from all 4
  ([`source_parse_results.json`](benchmarks/source_parse_results.json)).

Antigravity stores conversations as protobuf rows inside SQLite (`conversations/<id>.db`), and
`agy --resume` only accepts IDs from there. jaunt does not write that database, so for Antigravity
it starts a new chat seeded with the handoff file.

---

## Commands

```bash
jaunt doctor [--json]                                       # check tools, session folders, and git
jaunt list [--harness <tool>] [--all] [--json]              # list sessions for this repo (or --all)
jaunt inspect [session] [--budget 12000] [--json]           # show where a session's tokens go
jaunt to <claude|codex|pi|opencode|agy|markdown|json> \
         [--from <path|id|opencode://id>] [--budget 12000] \
         [--out <path|->] [--no-git] [--launch] [--dry-run] [--json]
jaunt fork <toolA> <toolB> [--from <path|id>] [--budget 12000] [--json]
jaunt compare [fork-id] [--test-cmd "cargo test"] [--apply <a|b|label|auto>] [--pick] [--cleanup] [--json]
jaunt cleanup [fork-id | --all] [--json]
jaunt watch [session] [--warn-tokens 80000] [--once] [--json]
```

Tips:
- `--from` accepts a file path, an `opencode://<id>`, or a session ID (or unique prefix) from `jaunt list`.
- `--out -` writes `markdown` or `json` directly to stdout so you can pipe it (`jaunt to md -o - | pbcopy`).
- `--launch` opens the target tool right after writing the session (for OpenCode, it imports first and then opens the session).
- Session folders can be overridden with `JAUNT_CLAUDE_DIR`, `JAUNT_CODEX_DIR`, `JAUNT_PI_DIR`,
  `JAUNT_OPENCODE_DIR`, `JAUNT_AGY_DIR`, and `JAUNT_OPENCODE_BIN`.

An agent skill is also included at [`skills/jaunt/SKILL.md`](skills/jaunt/SKILL.md).

---

## Benchmarks

Full methodology and numbers: [`benchmarks/REPORT.md`](benchmarks/REPORT.md).

### Does the next agent finish the job?

A real agent (Pi + Claude Sonnet 5.5) works on a three-part feature in 10 real open-source repos
(xid, uuid, go-humanize, tomli, itsdangerous, packaging, simplejson, termcolor, itoa, bytesize),
and is stopped when message 3 ("now do part 3") arrives. A fresh agent takes over with one kind of
handoff and is graded by hidden tests (2 takeovers per repo; [`task_completion/`](benchmarks/task_completion/)).

| Handoff | All 3 parts pass |
|---|---:|
| **jaunt** (`jaunt to pi`, 4,000 tokens) | **20/20** |
| Full original session, resumed natively | 20/20 |
| All user messages pasted in | 20/20 |
| Newest part of the transcript (4,000 tokens) | 20/20 |
| Claude Opus 5.5 summary (4,000 tokens) | 20/20 |
| Last user message only | 9/20 |

- Any handoff carrying earlier messages finishes these tasks; only "last message only" fails.
- **jaunt matches the alternatives here; it does not beat them.** These sessions are small
  (10k–30k tokens). At a 1,500-token budget jaunt still finished 20/20.

### Against other converters

Real Claude Code and Codex CLIs wrote genuine long sessions (17 MB / 2 MB). Each converter's output
was resumed by the real target CLI and scored on 8 planted facts and tokens sent to the model
([`competitors/`](benchmarks/competitors/)):

| Long session | jaunt | session-migrate 0.13 | transession 0.2 | can-bridge 0.2 | ctxmv 0.7 | cc2cx 0.1 |
|---|---|---|---|---|---|---|
| Claude → Codex | **8/8, 25k tokens** | 8/8, 166k | 8/8, 166k | 8/8, 159k | 7/8, 22k | 7/8, 6k |
| Codex → Claude | **8/8, 26k** | 8/8, 223k | 8/8, 225k | 8/8, 225k | 8/8, 13k | – |
| Claude → OpenCode 1.19 | **8/8, 21k** | fails on OpenCode 1.19 | – | – | – | – |

- Full-copy converters carry the same facts but send 6–9× more tokens. `ctxmv` and `cc2cx` trim
  too, but each drops one planted fact.
- jaunt is the fastest (0.01–0.03 s). `session-migrate` supports more tools overall (18).

### Robustness and speed

- **Fuzzing:** 60,000 mutated sessions (truncated, corrupt, wrong JSON types, mixed formats) gave
  0 crashes, 0 outputs over budget, and 251,482/251,482 clean read-backs.
- **Multi-hop:** 390 real sessions passed a 6-hop chain (Claude → Codex → Pi → OpenCode →
  Antigravity → Claude), keeping 380/381 goals and all 882 edited files found at hop 0.
- **Speed (Apple M5 Pro):** 10 MB in ~21 ms, 100 MB in 0.16 s (262 MB RAM), 1 GB in 1.47 s
  (2.5 GB RAM). `jaunt fork` takes ~66 ms on a small repo and 4.8 s on `golang/go` (16,683 files,
  251 changed entries), vs 6.1 s by hand.
- **`fork` + `compare` with real agents:** 8/8 races merged cleanly and picked the passing slot
  both times one failed.
- **Continuation Q&A eval** ([`continuation_results.json`](benchmarks/continuation_results.json)):
  81% coding / 71% research vs 85% / 73% for an Opus summary (both within noise, at ~10 ms and $0).

---

## How jaunt cuts a session

jaunt writes a short header, then fills the rest of the budget with the session itself, newest
first:

- **Header:** current goal, changed files (including files written by shell commands), failing
  commands with error lines (dropped once the same command later passes), user decisions and
  constraints, open TODOs, files read (merged line ranges), where the session stopped, and the live
  `git diff`.
- **Recent turns:** every tool call stays paired with its result. The 6 newest tool outputs keep
  their head and tail; older ones fold to one line. Leftover budget unfolds older turns newest
  first.
- **Sessions that already fit** the budget pass through unchanged with a slim header.

## Known limits

- **Antigravity has no native resume**, as noted above.
- **jaunt does not infer.** It keeps facts from the log and live diff; passing remarks survive only
  if their turn fits in the budget.
- **The `git diff` is the working tree now**, not when the session ran. Pass `--no-git` for old
  sessions.
- **Reading OpenCode needs the `opencode` CLI**, because OpenCode 1.x stores sessions in SQLite and
  jaunt reads them via `opencode export`.
- **Tool formats change.** Versions tested are listed above; rerun the harness tests after upgrades.
- **Memory:** jaunt loads the input session into memory (~2.5× file size peak).
- **Not tested against live paid APIs:** Claude Code, Codex, and OpenCode were checked against a
  local fake server enforcing the real APIs' structural rules, not live Anthropic or OpenAI servers.

## Privacy

jaunt makes no network requests and calls no models. Writing default files under `.jaunt/` or
running `jaunt fork` adds `.jaunt/` to `.git/info/exclude`, so `git status` stays clean. If a
second worktree fails to create, the first is rolled back. `jaunt compare --apply` refuses to run
if your branch `HEAD` moved, and restores your tree on apply error.

## Reproduce

```bash
cargo test                                         # unit, round-trip, and fork/compare tests
./benchmarks/run_bench.sh                          # speed
python3 benchmarks/cli_matrix.py                   # CLI + bad-input matrix
python3 benchmarks/harness_load/run.py --bin-dir <dir with claude, codex, opencode>
python3 benchmarks/harness_load/source_parse.py --bin-dir <same dir>
python3 benchmarks/real_corpus/run.py              # local sessions, counts only
```

## License

[MIT](LICENSE)
