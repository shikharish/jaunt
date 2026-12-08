# jaunt

Move a coding-agent session between Claude Code, Codex, Pi, OpenCode, and Antigravity.

`jaunt` reads a saved session off disk, trims it to a token budget with fixed rules (no model calls,
nothing leaves your machine), and writes a session the next tool can open. Use it when one tool hits
a usage limit mid-task, or to race two tools on the same uncommitted changes.

## Install

macOS (Apple Silicon / Intel) and Linux (x86_64 / ARM64), no Rust needed:

```bash
curl -fsSL https://raw.githubusercontent.com/shikharish/jaunt/main/install.sh | sh
```

Or paste one prompt into any coding agent:

```text
Install jaunt with `curl -fsSL https://raw.githubusercontent.com/shikharish/jaunt/main/install.sh | sh -s -- --with-skill`, then run `jaunt doctor`.
```

With Rust 1.85+: `cargo install --git https://github.com/shikharish/jaunt`

## Usage

Run inside your repo:

```bash
jaunt doctor                            # check tools and session folders
jaunt to codex                          # move this repo's newest session to Codex
jaunt to claude --budget 8000 --launch  # trim to ~8k tokens and open Claude Code
jaunt to markdown -o - | pbcopy         # copy a markdown handoff to the clipboard
```

Race two tools on uncommitted edits (copies staged, unstaged, binary, and untracked files into two
git worktrees without `git stash`):

```bash
jaunt fork codex pi
jaunt compare --test-cmd "cargo test" --apply auto --cleanup
```

Also: `jaunt list` (`--all` for all repos; pass any path or ID prefix to `--from`), `jaunt inspect`,
`jaunt watch`, and `./demo/run_demo.sh` (throwaway demo).

## Supported tools

| Tool | Read | Write | Resume |
|---|---|---|---|
| Claude Code | yes | yes | `claude --resume <id>` |
| Codex | yes | yes | `codex resume <id>` |
| OpenCode | yes (`opencode export`) | yes (`opencode import`) | `opencode import <file> && opencode -s <id>` |
| Pi | yes | yes | `pi --session <file>` |
| Antigravity (`agy`) | yes | handoff file only | `agy -i "$(cat jaunt-handoff.md)"` |

## Benchmarks & limits

Full numbers and scripts: [`benchmarks/REPORT.md`](benchmarks/REPORT.md).

- **372/372** real sessions opened across 4 tools with 0 API-rule errors; **0 crashes** in 60,000 fuzzed inputs.
- **6–9× fewer tokens** than full-copy converters on long sessions (25k vs 159–225k), keeping 8/8 facts in 0.01–0.03 s.
- **Within noise of an Opus summary** (81% vs 85% coding Q&A, 20/20 on 10 small tasks) at ~10 ms and $0 — useful when a tool already hit its limit.
- **Limits:** no native resume for Antigravity (private SQLite DB); no LLM inference beyond the log and live `git diff` (use `--no-git` for old sessions); OpenCode needs the `opencode` CLI; tested against a strict local mock server, not paid APIs.

## License

[MIT](LICENSE)
