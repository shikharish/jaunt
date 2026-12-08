# relay

relay moves a coding-agent session from one tool to another. It reads the session file that
Claude Code, Codex, Pi, OpenCode or Antigravity saved on disk, cuts it down to a token budget with
fixed rules (no model calls, nothing leaves your machine), and writes it in the format the next
tool opens.

Typical use: your agent hits a usage limit halfway through a task, and you continue in another
tool without explaining everything again.

```bash
relay to codex                 # newest session for this repo -> a Codex session; prints the resume command
relay to pi --budget 8000      # same, into Pi, at most ~8,000 tokens
relay fork codex pi            # two git worktrees with your uncommitted changes, one session in each
relay compare --test-cmd "cargo test"   # run the tests in both worktrees, then --apply the winner
```

---

## What works today, checked against the real tools

| Tool (version tested) | relay writes a session the tool opens | relay reads the tool's own sessions | How you continue |
|---|---|---|---|
| Claude Code 2.1.337 | yes, 9/9 facts reached the model | yes | `claude --resume <id>` |
| Codex 0.174.0 | yes, 9/9 | yes | `codex resume <id>` |
| OpenCode 1.19.6 | yes, 9/9, through `opencode import` | yes, through `opencode export`; found automatically | `opencode import <file> && opencode -s <id>` |
| Pi 1.8.0 | yes, 9/9; the interactive screen opens without crashing | yes | `pi --session <file>` |
| Antigravity (agy) | **no native resume** (see below); a handoff file carries 9/9 facts | yes (its transcript logs) | `agy -i "$(cat relay-handoff.md)"` |

How this is checked ([`benchmarks/harness_load/`](benchmarks/harness_load/)):

- **Writing:** relay converts a stalled Claude Code session (a half-done Rust refactor with a
  compile error and uncommitted changes) into each tool's format, inside a throwaway home folder.
  The real CLI then resumes it and asks one question, pointed at a local fake model server instead
  of a real model. The test passes when the CLI finishes the turn **and** all 9 facts a next agent
  needs (goal, changed file, error code and text, decision, constraint, open TODO, uncommitted diff,
  untracked file) are in the request the CLI sends to the model. Results:
  [`harness_load_results.json`](benchmarks/harness_load_results.json).
- **Strict API rules:** the fake model answers 400, like the real APIs, when a request breaks their
  structural rules (every tool call has its result, no empty text, no reasoning without a signature).
  The rules were checked against the tools' own native sessions (0 false flags).
- **Many real sessions:** 93 real sessions × 4 tools = **372/372** load with 0 API-rule violations,
  and the latest user message reaches the model every time
  ([`mass_load_results.json`](benchmarks/mass_load_results.json)).
- **Reading:** each real CLI does one turn with one shell command against the fake model and saves
  its own session; relay must recover the prompt, the command, the command's output and the reply.
  Results: [`source_parse_results.json`](benchmarks/source_parse_results.json).

Antigravity keeps conversations as protobuf rows inside SQLite (`conversations/<id>.db`), and
`agy --resume` only accepts ids from there. relay does not write that format, so for Antigravity it
starts a new conversation with the handoff as the first message.

---

## Does the next agent finish the job?

Full details of every test below: [`benchmarks/REPORT.md`](benchmarks/REPORT.md).

**Setup.** A real agent (Pi + Claude Sonnet 5.5) works on a three-part feature in a real repo.
- **Message 1** gives the full spec. **Message 2** changes part 1. **Message 3** just says "now do part 3".
- The agent is stopped the moment message 3 arrives.
- A fresh agent takes over the half-done repo with one kind of handoff.
- **Hidden tests** that no agent saw decide pass/fail.
- 10 repos (xid, uuid, go-humanize, tomli, itsdangerous, packaging, simplejson, termcolor, itoa,
  bytesize), 2 takeovers each ([`task_completion/`](benchmarks/task_completion/)).

| Handoff | All 3 parts pass |
|---|---:|
| **relay** (`relay to pi`, 4,000 tokens) | **20/20** |
| Full original session, resumed natively | 20/20 |
| All of the user's messages pasted in | 20/20 |
| Newest part of the transcript (4,000 tokens) | 20/20 |
| Claude Opus 5.5 writes a summary (4,000 tokens) | 20/20 |
| Last user message only | 9/20 |

- Any handoff that carries the earlier conversation is enough for these tasks. Only "last message
  only" fails.
- **relay matches the alternatives here; it doesn't beat them.** These sessions are small
  (10k–30k tokens).
- At a 1,500-token budget relay still finished 20/20.

## Against other converters

The real Claude Code and Codex CLIs wrote genuine long sessions (17 MB / 2 MB). Each converter's
output was resumed by the real target CLI, then scored on 8 planted facts and on how many tokens the
target sent to the model ([`competitors/`](benchmarks/competitors/)):

| Long session | relay | session-migrate 0.13 | transession 0.2 | can-bridge 0.2 | ctxmv 0.7 | cc2cx 0.1 |
|---|---|---|---|---|---|---|
| Claude → Codex | **8/8, 25k tokens** | 8/8, 166k | 8/8, 166k | 8/8, 159k | 7/8, 22k | 7/8, 6k |
| Codex → Claude | **8/8, 26k** | 8/8, 223k | 8/8, 225k | 8/8, 225k | 8/8, 13k | – |
| Claude → OpenCode 1.19 | **8/8, 21k** | refuses this OpenCode version | – | – | – | – |

- **Facts:** the full-copy converters carry the same facts but send 6–9× more tokens. ctxmv and cc2cx
  trim too, but each drops one fact (the user's constraint; the decision).
- **Speed:** relay converts fastest (0.01–0.03 s).
- **Breadth:** session-migrate supports the most tools (18).

## Robustness

- **Fuzzing:** 60,000 mutated sessions (truncated, corrupted, wrong JSON types, mixed formats) gave
  0 crashes and 0 outputs over budget. All 251,482 outputs read back without error.
- **Real sessions:** 390 real sessions convert to all 7 formats and back. Through a 6-hop chain
  (Claude → Codex → Pi → OpenCode → Antigravity → Claude), 380/381 goals and all 882 edited files
  found at hop 0 survive.
- **CLI:** 36/36 command and bad-input cases, with no panics.
- **`fork` + `compare` with real agents:** 8/8 races merged cleanly. compare picked the passing copy
  both times one failed.

## Can the next model answer questions about the work?

Shrinking a session is easy; the question is whether the next agent can still pick up the work.
The continuation eval ([`benchmarks/continuation_eval/`](benchmarks/continuation_eval/)) measures that:

1. Claude Opus 5.5 reads the full session and writes 6 questions a new agent must be able to
   answer (the task, a constraint still in force, a changed file, status and errors, the next step,
   one costly-to-find detail), each with a short answer key.
2. The session is cut to the same budget four ways: **relay**; **newest part** (the last N tokens
   of the transcript); **Opus summary** (Opus writes its own handoff); and **relay before** (the
   version before this round of fixes).
3. Claude Sonnet 5.5 answers the questions from each version separately, saying "unknown" when the
   text doesn't say.
4. Opus grades every answer against the key (1, 0.5 or 0) without knowing which version produced it.
   Answering and grading run 3 times.

Sessions, none of which were used while tuning relay:

- **Coding:** 6 fresh sessions. A Pi agent (Sonnet 5.5) worked on real tasks in pkg/errors,
  google/uuid, simplejson, packaging, termcolor and itoa, with three follow-up requests each, and
  was stopped partway through the last one. These sessions are 3k–13k tokens, so they are cut to
  2,000.
- **Research:** 13 real Antigravity sessions from this machine (15k–75k tokens), cut to 8,000.

| | Coding (6 sessions, 2k budget) | Research (13 sessions, 8k budget) | Cost per handoff |
|---|---:|---:|---|
| **relay** | **81%** | **71%** | ~10 ms, no model call |
| Opus summary | 85% | 73% | 13–21 s of Opus |
| Newest part | 81% | 69% | none |
| relay before this round | 61% | 61% | ~10 ms |

What the numbers say:

- relay is **within noise of an Opus-written summary**: −4 points on coding and −2 on research,
  and both 95% intervals include zero.
- relay is **clearly better than its previous version**: +20 points (interval +13 to +30) on coding
  and +10 points (+2 to +17) on research.
- On these sets relay **ties** simply keeping the newest part of the transcript. On the 6 coding
  sessions used for tuning it was ahead (+18 points, +12 to +26), but tuning data doesn't count.
- These are small samples (6 and 13 sessions). One model family writes the questions and grades the
  answers, which may favor the Opus summary. Full numbers with intervals:
  [`continuation_results.json`](benchmarks/continuation_results.json).

---

## Speed

From [`benchmarks/run_bench.sh`](benchmarks/run_bench.sh) on an Apple M5 Pro ([`results.json`](benchmarks/results.json),
[`scale_results.json`](benchmarks/scale_results.json)):

| Session size | Whole CLI run | Peak memory |
|---|---:|---:|
| 10 MB | 21 ms | – |
| 50 MB | 63 ms | – |
| 100 MB | 0.16 s | 262 MB |
| 1 GB | 1.47 s | 2.5 GB |

At every size the output stays around 11,000 tokens with all planted facts.

`relay fork`, which makes two worktrees carrying staged, unstaged, binary and untracked changes plus
two sessions:
- small repo: 66 ms
- golang/go (16,683 files, 251 changed entries): 4.8 s, against 6.1 s doing it by hand with
  `git stash` + `git worktree` ([`fork_scale_results.json`](benchmarks/fork_scale_results.json))

## Every session on one machine

[`benchmarks/real_corpus/run.py`](benchmarks/real_corpus/run.py) runs relay on every session file
found locally and saves counts only ([`real_corpus_summary.json`](benchmarks/real_corpus_summary.json)).
On this machine: 407 sessions (42 Pi, 365 Antigravity), **0 parse failures**, **407/407 within a
12,000-token budget**, median 8 ms, p95 14 ms.

| Session size | Sessions | Median size → after relay |
|---|---:|---|
| under 5k tokens | 152 | 1,526 → 1,457 (fits, passed through; hidden reasoning removed) |
| 5k–15k | 137 | 6,208 → 5,075 |
| 15k–100k | 94 | 26,092 → 11,853 |
| over 100k | 24 | 185,732 → 11,819 |

---

## How relay cuts a session

relay writes a short header, then fills the rest of the budget with the session itself, newest
first:

- **Header:** goal (latest user request), changed files (including files written by shell commands),
  failing commands with their error lines (dropped once the same command later succeeds), user
  decisions and constraints, open TODOs, files read (merged line ranges), where the session stopped
  (latest request, last command and its outcome, the agent's last words), and the live `git diff`.
- **Recent turns:** each tool call is kept together with its result. The 6 newest tool outputs keep
  their first and last lines; older ones fold to one line. Any leftover budget unfolds older outputs
  and text, newest first.
- **Sessions that already fit** the budget pass through unchanged with a slim header.

## Known limits

- **Antigravity has no native resume**, as described above.
- **relay doesn't infer.** A model summary can say "next, run the tests"; relay can only show the
  last request, the last command and its outcome. Details mentioned in passing survive only if they
  are in the turns that fit.
- **The git diff is the working tree now**, not as it was when the session ran. Use `--no-git` for
  old sessions.
- **Reading OpenCode needs the `opencode` CLI**, because its sessions live in SQLite and relay goes
  through `opencode export`.
- **Formats change.** The versions tested are in the table above; rerun the harness tests after
  upgrading a tool.
- **Memory:** relay reads the whole session into memory; peak use is about 2.5× the file size.
- **Not tested against the paid APIs:** Claude Code, Codex and OpenCode were run against a local
  fake model with the real APIs' structural rules, not against Anthropic's or OpenAI's servers.

---

## Install

Requires Rust 1.85+ and `git`:

```bash
cargo install --path .
```

## Commands

```bash
relay inspect [session] [--budget 12000] [--json]          # where the tokens in a session go
relay to <claude|codex|pi|opencode|agy|markdown|json> [--from <path|opencode://id>] \
         [--budget 12000] [--out <path>] [--no-git] [--launch] [--dry-run] [--json]
relay fork <toolA> <toolB> [--from <path>] [--budget 12000] [--json]
relay compare [fork-id] [--test-cmd "cargo test"] [--apply <a|b|label>] [--cleanup] [--json]
relay cleanup [fork-id | --all] [--json]
relay watch [session] [--warn-tokens 80000] [--once] [--json]
relay list [--harness <name>] [--all] [--json]
relay doctor [--json]
```

Session stores can be overridden with `RELAY_CLAUDE_DIR`, `RELAY_CODEX_DIR`, `RELAY_PI_DIR`,
`RELAY_OPENCODE_DIR`, `RELAY_AGY_DIR` (and `RELAY_OPENCODE_BIN` for the OpenCode CLI).

## Reproduce

```bash
cargo test                                         # unit + round-trip + fork/compare tests
./benchmarks/run_bench.sh                          # speed
python3 benchmarks/harness_load/run.py --bin-dir <dir with claude, codex, opencode>   # real tools open relay's files
python3 benchmarks/harness_load/source_parse.py --bin-dir <same dir>                  # relay reads real tools' files
python3 benchmarks/continuation_eval/make_coding_sessions.py --out <dir>             # fresh coding sessions (uses pi)
python3 benchmarks/continuation_eval/run.py --sessions <list.json> --work <dir> --out <results.json>
python3 benchmarks/continuation_eval/summarize.py <results.json>
python3 benchmarks/real_corpus/run.py                                                # every local session, counts only
python3 benchmarks/harness_load/mass_load.py --sessions <list.json> --bin-dir <dir> --out <out.json>
python3 benchmarks/task_completion/run.py --work <dir> --out <out.json> --cut 0      # needs pi + Anthropic access
python3 benchmarks/competitors/run.py --bin-dir <dir> --comp-dir <installs> --long 40 --out <out.json>
python3 benchmarks/fork_real/run.py --work <dir> --out <out.json>
python3 benchmarks/cli_matrix.py
cargo run --release --example fuzz -- fuzz <seed_dir> 10000 1 <out.json>          # and: fuzz corpus <list.txt> <out.json>
```

The harness tests need Claude Code, Codex and OpenCode installed somewhere (for example
`npm install --prefix <dir> @anthropic-ai/claude-code @openai/codex opencode-ai`), plus `pi` and
`agy` on `PATH`. They use a fake model server, so they need no API keys.

## Privacy

relay makes no network requests and calls no model. `relay fork` adds `.relay/` to
`.git/info/exclude`, so it doesn't show up in `git status`. If the second worktree can't be
created, the first is removed. `relay compare --apply` refuses to run if your branch moved, and
backs up your changes before applying.

The continuation eval is different: it sends session text to a model through Pi. Run it only on
sessions you're allowed to share with that provider.

## License

MIT
