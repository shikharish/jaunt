# jaunt

Move a coding-agent session from one tool to another.

`jaunt` reads a session saved by Claude Code, Codex, Pi, OpenCode, or Antigravity, trims it to a
token budget with fixed rules, and writes a session the next tool can open. No model calls. Nothing
leaves your machine.

Use it when one tool hits a usage limit mid-task, or when you want to race two tools on the same
uncommitted changes.

## Install

No Rust toolchain needed (macOS Apple Silicon/Intel and Linux x86_64/ARM64):

```bash
curl -fsSL https://raw.githubusercontent.com/shikharish/jaunt/main/install.sh | sh
```

Add `--with-skill` to also install the agent skill (`~/.agents/skills/jaunt/SKILL.md`):

```bash
curl -fsSL https://raw.githubusercontent.com/shikharish/jaunt/main/install.sh | sh -s -- --with-skill
```

Or paste this into Claude Code, Codex, Pi, OpenCode, or Antigravity:

```text
Install jaunt with `curl -fsSL https://raw.githubusercontent.com/shikharish/jaunt/main/install.sh | sh -s -- --with-skill`, then run `jaunt doctor` and show me recent sessions for this repo.
```

With Rust 1.85+: `cargo install --git https://github.com/shikharish/jaunt`

## Usage

Run inside your project folder:

```bash
jaunt doctor                            # check installed tools and session folders
jaunt to codex                          # move this repo's newest session to Codex
jaunt to claude --budget 8000 --launch  # trim to ~8k tokens and open Claude Code
jaunt to markdown -o - | pbcopy         # copy a plain markdown handoff to the clipboard
```

Race two tools on the same uncommitted edits (copies staged, unstaged, binary, and untracked files
into two git worktrees, no `git stash` needed):

```bash
jaunt fork codex pi
jaunt compare --test-cmd "cargo test" --apply auto --cleanup
```

Other helpful commands:
- `jaunt list` — list sessions for this repo (`--all` for all repos). Pass any path or session ID prefix to `--from`.
- `jaunt inspect` — see where a session's tokens went before moving it.
- `jaunt watch` — alert when an active session grows past `--warn-tokens`.
- `./demo/run_demo.sh` — run a self-contained demo in a temporary folder (never touches real sessions).

## Supported tools

| Tool | Read | Write | Resume command |
|---|---|---|---|
| Claude Code | yes | yes | `claude --resume <id>` |
| Codex | yes | yes | `codex resume <id>` |
| OpenCode | yes (`opencode export`) | yes (`opencode import`) | `opencode import <file> && opencode -s <id>` |
| Pi | yes | yes | `pi --session <file>` |
| Antigravity (`agy`) | yes | handoff file only | `agy -i "$(cat jaunt-handoff.md)"` |

Antigravity stores chats in a private SQLite/protobuf database, so `jaunt` starts a new `agy` chat
seeded with the handoff file instead of resuming natively.

## How it works

- **Header:** keeps your goal, edited files, unresolved failing commands, user decisions/constraints,
  open TODOs, files read, where the session stopped, and the live `git diff`.
- **Recent turns:** fills the rest of `--budget` (default 12,000 tokens) newest-first, keeping every
  tool call paired with its result and folding older outputs to one line.
- **Short sessions:** sessions that already fit the budget pass through unchanged with a slim header.

## Benchmarks

Tested against real Claude Code, Codex, OpenCode, and Pi CLIs (full numbers and scripts in
[`benchmarks/REPORT.md`](benchmarks/REPORT.md)):

- **Real-tool loading:** 372/372 real sessions loaded across 4 tools with 0 API-rule violations.
- **vs. other converters:** carries the same 8/8 planted facts on long sessions using 6–9× fewer
  tokens, in 0.01–0.03 s.
- **Task completion:** 20/20 half-done tasks finished after handoff (ties full session and Opus
  summary on 10k–30k token tasks; "last message only" scored 9/20).
- **Robustness & speed:** 0 crashes and 0 budget overruns across 60,000 fuzzed inputs; 1 GB session
  in 1.5 s; `jaunt fork` on `golang/go` (16,683 files) in 4.8 s.

## Limits

- **No native resume for Antigravity**, as noted above.
- **No model inference:** only keeps facts present in the log and working tree.
- **Live git diff:** captures the repo as it is right now; pass `--no-git` for old sessions.
- **OpenCode requires the `opencode` CLI** on `PATH` for import/export.
- **Local API-rule server:** Claude Code, Codex, and OpenCode were tested against a strict local
  mock enforcing real API rules, not live paid Anthropic/OpenAI servers.

## Privacy & safety

`jaunt` makes no network calls and never sends session text anywhere. Default files under `.jaunt/`
are added to `.git/info/exclude` automatically so `git status` stays clean. `jaunt compare --apply`
refuses to run if your branch `HEAD` moved and restores your working tree on error.

Custom session folder overrides: `JAUNT_CLAUDE_DIR`, `JAUNT_CODEX_DIR`, `JAUNT_PI_DIR`,
`JAUNT_OPENCODE_DIR`, `JAUNT_AGY_DIR`, `JAUNT_OPENCODE_BIN`.

## License

[MIT](LICENSE)
