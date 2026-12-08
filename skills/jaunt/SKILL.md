---
name: jaunt
description: Move a coding-agent session between Claude Code, Codex, Pi, OpenCode, and Antigravity, cut to a token budget with no model calls, or fork two git worktrees to compare two agents on the same uncommitted changes.
---

# jaunt

Use `jaunt` when you need to hand off an active coding-agent session to another tool, inspect why a session grew large, or test two approaches in parallel on uncommitted work.

## Common commands

Check what tools and session folders `jaunt` finds on this machine:

```bash
jaunt doctor
```

Move this repo's newest session to another tool:

```bash
jaunt to codex                      # writes a Codex session and prints the resume command
jaunt to claude --budget 8000       # cut to ~8,000 tokens
jaunt to pi --launch                # write the session and open Pi right away
jaunt to markdown -o -              # print a plain markdown handoff to stdout
```

List or pick a specific session:

```bash
jaunt list                          # sessions for the current repo
jaunt list --all                    # sessions across all repos
jaunt to codex --from <id-or-path>  # move a specific session by ID prefix or file path
```

Check where tokens went before moving:

```bash
jaunt inspect
jaunt to codex --dry-run
```

Race two tools on the same uncommitted changes (staged, unstaged, binary, and untracked files are copied into both worktrees without `git stash`):

```bash
jaunt fork codex pi
jaunt compare --test-cmd "cargo test"
jaunt compare --test-cmd "cargo test" --apply auto --cleanup
```

## Notes

- All compaction uses fixed rules locally (default 12,000-token budget). No model calls and no network traffic.
- Existing sessions are never modified; `jaunt` writes new files and excludes `.jaunt/` via `.git/info/exclude`.
- `jaunt fork` sets up two dirty worktrees and native sessions for you to open and run agents in; `jaunt compare --apply` checks that your primary working tree has not changed since the fork.
- Antigravity (`agy`) has no native resume; `jaunt to agy` writes a handoff file and prints a short `agy -i` command referencing it.
- Use `--no-git` when moving an old session whose working tree has changed since then.
