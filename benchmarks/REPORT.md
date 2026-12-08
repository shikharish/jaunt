# jaunt: test and benchmark report

Measured on 2026-12-08 on an Apple M5 Pro (macOS 26) against Claude Code 2.1.337, Codex 0.174.0,
OpenCode 1.19.6 and Pi 1.8.0. Every script is in `benchmarks/`, and every number below comes from
the JSON file named next to it.

> **Rename & hardening note:** The heavy multi-hour runs (task completion, mass load, competitors,
> 60k fuzz, 1 GB scale, `fork_real`, continuation Q&A) ran right before the project was renamed from
> `relay` to `jaunt`, so older JSON keys still say `relay`. After the rename and a post-critique
> hardening pass, `cargo test` (26/26), `cli_matrix.py` (37/37), `run_bench.sh`, `harness_load/run.py`
> (5/5), `harness_load/source_parse.py` (4/4), and a 5,000-case fuzz regression check (0 dangling
> calls, 0 over budget) were re-run directly on `jaunt` and all passed.

## Summary

| Question | Result |
|---|---|
| Does the next agent finish the job? | With jaunt's handoff, 20/20 half-done tasks finished; so did every other handoff that carries the conversation. "Last message only": 9/20 |
| Do real tools open jaunt's sessions? | 372/372 (93 real sessions × 4 tools), 0 API-rule violations |
| Can jaunt read real tools' sessions? | 4/4 tools |
| Against other converters? | Same facts carried; 6–9× fewer tokens on long sessions; fastest |
| Does it break on bad input? | 0 crashes in 60,000 mutated sessions; 0 over budget (for budgets ≥ 200 in that run; later fixed down to budget 0) |
| Does state survive many hops? | Through 6 hops: 380/381 goals, 882/930 edited files (48 lost at hop 0, 882/882 kept hops 1–6), 180/192 error lines |
| Big inputs? | 1 GB session in 1.5 s (2.5 GB peak memory); fork of a 16,683-file repo in 4.8 s |
| `fork` + `compare` with real agents | 8/8 races merged cleanly and passed hidden tests on primary; Round 2 both passed 4/4 (2 tighter-diff wins, 2 ties); Round 1 had a wrapper bug (see Section 6) |

Bugs found and fixed during this round are listed at the end, along with one retracted claim.

---

## 1. Does the next agent finish the job?

`benchmarks/task_completion/` → [`task_completion_results.json`](task_completion_results.json)

**Setup.** 10 three-part features in real open-source repos: rs/xid, google/uuid, go-humanize, tomli,
itsdangerous, packaging, simplejson, termcolor, itoa and bytesize.
- **Message 1** spells out all three parts. **Message 2** changes part 1. **Message 3** says only "now do part 3".
- **Agent A** (Pi + Claude Sonnet 5.5) works through the messages and is stopped partway through message 3.
- **Agent B** (same model, fresh) takes over the stopped repo with one kind of handoff.
- **Hidden tests** that no agent ever saw decide pass/fail for each part.
- An uninterrupted reference run passed all 3 parts in every task, so the tests are fair.
- **Two stop points:**
  - *hard*: stopped the moment message 3 arrived
  - *first call*: stopped after its first tool call on message 3
- Each takeover runs in its own copy of the repo. Paths in the history are rewritten to that copy,
  and the original folder is read-only, so no takeover can see or touch another's files.

| Handoff | Hard stop (10 tasks × 2) | First-call stop (10 × 2) | Of those, the 4 tasks where part 3 wasn't written yet |
|---|---:|---:|---:|
| **jaunt** (`jaunt to pi`, 4,000-token budget) | **20/20** | **20/20** | **8/8** |
| Full original session, resumed natively | 20/20 | 20/20 | 8/8 |
| All of the user's messages pasted in | 20/20 | 20/20 | 8/8 |
| Newest part of the transcript (4,000 tokens) | 20/20 | 20/20 | 8/8 |
| Claude Opus 5.5 writes a summary (4,000 tokens) | 20/20 | 20/20 | 8/8 |
| Last user message only | **9/20** | 16/20 | 4/8 |

With a tighter **1,500-token** budget (first-call stop, 10 tasks × 2), jaunt, the newest part and the
Opus summary all finished **20/20** again.

**Reading it.**
- Any handoff that carries the earlier conversation lets the next agent finish these tasks.
- Only "last message only" fails, because part 3's spec exists only in the first message.
- **jaunt matches the alternatives here; it doesn't beat them.** These sessions are small
  (3.5k–8.8k tokens) and fit easily in one model's context, so this benchmark can't show the benefit
  of a size limit. Section 3 shows that.
- **Cost and speed on these short runs:** at the first-call stop, jaunt averaged $0.059 / 26.3 s vs
  Opus summary ($0.045 / 21.1 s), full session ($0.047 / 22.8 s), and newest tail ($0.051 / 17.2 s),
  because the pre-hardening compactor measured fit before stripping system/thinking tokens and
  expanded short transcripts. Post-hardening `fits` checks post-strip tokens.

## 2. Do real tools open jaunt's sessions, and can jaunt read theirs?

`benchmarks/harness_load/` → [`harness_load_results.json`](harness_load_results.json),
[`mass_load_results.json`](mass_load_results.json), [`source_parse_results.json`](source_parse_results.json)

**Method.** Each real CLI resumes a jaunt-written session against a local fake model. The fake model
answers 400 when a request breaks a structural rule the real APIs enforce:
- every tool call has its result,
- no empty or whitespace-only text,
- no reasoning blocks without a signature,
- the first message comes from the user.

The rules were calibrated on the tools' own native sessions: 0 false flags across 9 native requests.
Session text never leaves the machine.

- **5-tool load test** (stalled refactor scenario): Claude Code, Codex, OpenCode and Pi each load the
  session, and 9/9 key facts reach the model. Antigravity gets a seeded new chat carrying 9/9 facts,
  because native resume isn't possible there.
- **Mass load:** 93 real sessions (31 Pi, 40 Antigravity, 12 fresh coding, 10 stopped mid-task) × 4
  tools = **372/372 pass**. That's 0 API-rule violations, and the latest user message reached the
  model every time.
  - Before this round's fixes: Claude Code would have rejected 20 of the 93 sessions (reasoning
    without signatures), and OpenCode failed 5 (4 from a model name it doesn't know, 1 empty message).
- **Read-back:** each real CLI ran one turn with a real shell command and saved its own session.
  jaunt recovered the prompt, the command, the output and the reply from all 4 (OpenCode through
  `opencode export`, found automatically).

## 3. Head-to-head with other converters

`benchmarks/competitors/` → [`competitors_results.json`](competitors_results.json),
[`competitors_long_results.json`](competitors_long_results.json)

**Method.** The real Claude Code and Codex CLIs each ran a scripted turn on the itoa repo and wrote
genuine native sessions.
- The script: reads, an edit that plants a compile error, a failing build, a decision and a TODO.
- Each converter turned the session into every format it supports. The real target CLI then resumed
  it under the strict rules.
- Scored: 8 planted facts and the tokens the target sent to the model.
- "Long" adds 40 large file reads, giving a 17 MB Claude Code / 2 MB Codex session.
- Versions: session-migrate 0.13.0, transession 0.2.0, ctxmv 0.7.1, cc2cx 0.1.0, can-bridge 0.2.3.
  txcript has no CLI; session-porter is no longer on npm.

| Long session | jaunt | session-migrate | transession | can-bridge | ctxmv | cc2cx |
|---|---|---|---|---|---|---|
| Claude → Codex: facts, tokens sent | **8/8, 25k** | 8/8, 166k | 8/8, 166k | 8/8, 159k | 7/8, 22k | 7/8, 6k |
| Codex → Claude | **8/8, 26k** | 8/8, 223k | 8/8, 225k | 8/8, 225k | 8/8, 13k | – |
| Claude → Pi | **8/8, 15k** | 8/8, 156k | – | – | – | – |
| Claude → OpenCode | **8/8, 21k** | fails: "unsupported OpenCode CLI version 1.19.6" | – | – | – | – |
| Conversion time | 0.01–0.03 s | 0.09–0.38 s | 0.17–0.2 s | 0.04–0.1 s | 0.1–0.22 s | 0.15 s |

- **On the short sessions** (300 KB / 110 KB), every tool loaded fine. Facts carried:
  - 8/8: jaunt, session-migrate, transession and can-bridge
  - 7/8: ctxmv (drops the user's constraint) and cc2cx (drops the decision)
- **The difference is size.** Full-copy converters send everything, 6–9× more tokens on long
  sessions. jaunt stays near its 12k session budget and carries 8/8 planted facts; the 25k–26k
  totals sent to the model include ~13–15k tokens of the target CLI's own system prompt and tool
  schemas. `ctxmv` sent fewer tokens on Codex → Claude (8/8 in 13k), while dropping one fact on
  Claude → Codex (7/8 in 22k).
- **Breadth:** session-migrate supports more tools overall (18 targets).

## 4. Robustness

`examples/fuzz.rs` → [`fuzz_results.json`](fuzz_results.json), [`corpus_matrix_results.json`](corpus_matrix_results.json);
`benchmarks/cli_matrix.py` → [`cli_matrix_results.json`](cli_matrix_results.json)

- **Fuzzing:** 60,000 mutated sessions, 360,000 parse attempts. Seeds are real and native files in all
  5 formats; 14 mutation kinds include truncation, byte flips, invalid UTF-8, line edits, JSON type
  changes, 2 MB lines and mixed formats.
  - Results: **0 crashes, 0 over budget (budgets ≥ 200 in this run), 0 write errors, 0 read-back
    errors** (251,482 read-backs). Output was deterministic in all 14,762 checks.
  - About 0.01% of compactions (31 cases) kept a non-last tool call without a result because
    `repair_tool_pairs` froze `last` before insertions; fixed in the post-critique hardening pass
    along with exact budget enforcement down to `--budget 0` (0 dangling calls and 0 over budget in
    a fresh 5,000-case fuzz check).
- **Corpus:** 390 real sessions, each converted to all 7 formats and read back, with 0 failures.
  A 6-hop chain (Claude → Codex → Pi → OpenCode → Antigravity → Claude) completed for all 390, within
  budget at every hop. After 6 hops:
  - 380/381 goals kept
  - 882/930 edited files kept (48 lost at hop 0, then 882/882 held steady across hops 1–6)
  - 180/192 error lines kept
- **CLI matrix:** 37/37 cases, covering every command plus `--out -` stdout, missing, empty, binary
  and unwritable files, a bad target, a budget of 0, a non-git folder and unicode paths. No panics.

## 5. Scale

[`scale_results.json`](scale_results.json), [`fork_scale_results.json`](fork_scale_results.json), [`results.json`](results.json)

| Session size | Time (`jaunt to codex`) | Peak memory | Output | Planted facts |
|---|---:|---:|---:|---:|
| 100 MB | 0.16 s | 262 MB | 11.0k tokens | 7/7 |
| 250 MB | 0.52 s | 642 MB | 11.0k tokens | 7/7 |
| 500 MB | 0.75 s | 1.27 GB | 11.0k tokens | 7/7 |
| 1 GB | 1.47 s | 2.53 GB | 11.0k tokens | 7/7 |

`jaunt fork` on golang/go (16,683 tracked files) with 200 modified files (100 staged), 50 untracked
files and a changed binary:
- jaunt: 4.8 s median, writing 2 worktrees plus 2 native sessions.
- By hand (`git stash` + 2 × `git worktree add` + apply): 6.1 s.
- Both worktrees matched the primary exactly (status, binary-safe diff, untracked files) in 3/3 runs.

## 6. `fork` + `compare` with real agents

`benchmarks/fork_real/` → [`fork_real_results.json`](fork_real_results.json), [`fork_real_results_run1.jsonl`](fork_real_results_run1.jsonl)

**Setup.** jaunt forked 4 stopped mid-task repos. Slot A: Sonnet resumed jaunt's native Pi session.
Slot B: Opus started from the markdown handoff. `jaunt compare` ran the hidden tests in both slots,
then `--apply` merged the winner. 2 rounds = 8 races.
- **Round 2** (`fork_real_results.json`): both slots passed hidden tests in all 4 tasks. `compare`
  picked the smaller diff twice (`pi` 73 vs 74 lines on `tomli`; `codex` 164 vs 166 lines on
  `termcolor`) and reported exact ties twice (`simplejson`, `itoa`).
- **Round 1** (`fork_real_results_run1.jsonl`): `pi` passed 4/4 and `codex` passed 2/4 (`termcolor`
  and `itoa` failed). An early wrapper-script bug in `run.py` didn't unwrap the nested `compare`
  JSON key, so `recommended` logged `null` on all 4 rows and the script fell back to `applied_on_tie`
  picking the passing `pi` slot. (Fixed in `run.py` before Round 2.)
- After `--apply`, the primary repo passed the hidden tests in 8/8 races.
- `--cleanup` left 0 worktrees and 0 `jaunt/*` branches.

## 7. Code health

- `cargo test`: 26/26 (unit + round-trip + fork/CLI e2e + post-critique regression tests).
- `cargo clippy --all-targets -- -D warnings`: 0 warnings.
- `cargo fmt --check`: clean.
- `cargo audit`: 0 vulnerabilities in 80 crates. One notice: `chrono` is flagged as unmaintained.
- Line coverage from the Rust tests: 74% (functions 74%), not counting the Python harnesses above.

## 8. Continuation Q&A: can a new model answer questions about the work?

See [`continuation_results.json`](continuation_results.json). Unseen sets: 6 coding sessions cut to
2,000 tokens and 13 real Antigravity sessions cut to 8,000 tokens; 3 repetitions each; Opus 5.5
wrote and blind-graded the questions, Sonnet 5.5 answered.

| Strategy | Coding (2k budget) | Coding median tok | Research (8k budget) | Research median tok | Median time |
|---|---:|---:|---:|---:|---:|
| **jaunt** | **81.0%** | 1,753 | **70.9%** | 7,409 | 6.6–8.0 ms |
| Newest tail (`tail`) | 81.0% | 2,000 | 69.0% | 7,996 | 0 ms |
| Opus 5.5 summary | 85.2% | 1,017 | 72.9% | 1,433 | 14.1–21.3 s |
| jaunt before | 60.6% | 1,583 | 61.3% | 1,090 | ~8 ms |

All three top strategies (jaunt, newest tail, Opus summary) sit within each other's 95% confidence
intervals. Opus summary uses far fewer tokens (1,017 / 1,433) at the cost of a 14–21 s model call;
jaunt runs locally in ~7–8 ms and works even after a tool hits its rate limit.

---

## Bugs found and fixed in this round

1. **Claude Code:** jaunt wrote reasoning blocks without signatures, which the real API rejects
   (20/93 real sessions). Codex reasoning items and OpenCode reasoning parts are also dropped now.
2. **OpenCode:** a model name from another tool (an Antigravity Gemini model) made OpenCode fail with
   "model not found". jaunt now uses OpenCode's configured model, otherwise a resolvable one.
3. **OpenCode:** an assistant message holding only reasoning became an empty message, rejected by the API.
4. **Multi-hop:** after an OpenCode hop, the edited-file list collapsed (834 → 259 after 6 hops). Now
   all are kept: sessions that fit the budget keep the previous header, and long shell commands keep
   their text.
5. **Re-read duplicates:** the same failure was counted twice after a hop (5 → 9). Fixed: a failure is
   identified by its command plus its first error line.
6. **Budget:** about 0.15% of fuzzed compactions went over budget, by up to 469 tokens. A final hard
   check now guarantees the budget (0 over in 60,000 cases).
7. **Damaged logs:** tool results without their call, and calls without results, were passed through.
   Now they're repaired before writing.
8. **Auto-discovery:** `jaunt to` in a folder with no sessions silently took the newest session from
   **another** project. It now refuses and points to `--from`, and `cwd_matches_repo` no longer leaks
   sessions saved in `$HOME` or parent directories into child repos.
9. **Post-critique hardening:** fail-closed SHA-256 verification and atomic install in `install.sh`;
   post-fork primary drift guard, `base_head` diffing for committed fork work, CLI alias support
   (`--apply claude`) and ambiguity guard, symlink checks, and pipe-deadlock fix in `src/fork.rs`;
   OpenCode storage path-traversal guard; API-validity fixes for Claude/Codex models, sanitized tool
   call IDs, JSON-object tool inputs, merged tool-result turns, Pi parallel tool calls and unsigned
   thinking removal, and short `agy -i` launch prompts; dynamic left-to-right `repair_tool_pairs`,
   O(N) `enforce_budget` down to `--budget 0`, post-strip `fits`, and broad test-suite error clearing.

## Retracted

An earlier mid-run note reported that the full native session scored 0% because "the agent mistook
its own plan for finished work". That was wrong. The resumed agents followed absolute paths in the
history into the original agent's folder, so their work never reached the copy the hidden tests
checked. With paths rewritten and originals read-only, the full session scores 20/20 (table above).

## Limits and what wasn't measured

- No real Anthropic or OpenAI API calls were made for Claude Code, Codex or OpenCode (no accounts on
  this machine). The fake model's rules were checked against those tools' own native requests.
- The task-completion tasks are small (10 tasks, sessions of 3.5k–8.8k tokens), and Claude Sonnet 5.5 is
  the only agent model. Larger tasks, where the full session wouldn't fit, weren't measured end to end.
- Antigravity can be read but not natively resumed.
- Peak memory is about 2.5× the session size.
- The competitor comparison uses one scripted scenario per direction (short and long).
