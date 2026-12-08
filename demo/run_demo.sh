#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
JAUNT_BIN="$ROOT_DIR/target/release/jaunt"

if [[ ! -x "$JAUNT_BIN" ]]; then
  if command -v jaunt >/dev/null 2>&1; then
    JAUNT_BIN="$(command -v jaunt)"
  else
    echo "[demo] Building optimized release binary..."
    (cd "$ROOT_DIR" && cargo build --release --bin jaunt --quiet)
  fi
fi

KEEP_TMP=0
if [[ "${1:-}" == "--keep" ]]; then
  KEEP_TMP=1
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/jaunt-demo.XXXXXX")"
REPO_DIR="$TMP_DIR/hyper-router"
STORES_DIR="$TMP_DIR/harness-stores"
mkdir -p "$REPO_DIR/src" "$REPO_DIR/tests" "$STORES_DIR"/{claude,codex,pi,opencode,agy}

cleanup() {
  if [[ "$KEEP_TMP" -eq 0 ]]; then
    rm -rf "$TMP_DIR"
  else
    echo ""
    echo "[demo] Kept sandbox directory at: $TMP_DIR"
  fi
}
trap cleanup EXIT

export JAUNT_CLAUDE_DIR="$STORES_DIR/claude"
export JAUNT_CODEX_DIR="$STORES_DIR/codex"
export JAUNT_PI_DIR="$STORES_DIR/pi"
export JAUNT_OPENCODE_DIR="$STORES_DIR/opencode"
export JAUNT_AGY_DIR="$STORES_DIR/agy"

banner() {
  printf "\n==============================================================================\n"
  printf "  %s\n" "$1"
  printf "==============================================================================\n\n"
}

# 1. Initialize realistic dirty git repository
(
  cd "$REPO_DIR"
  git init -q -b feat/lockfree-router
  git config user.email "dev@example.com"
  git config user.name "Jaunt Demo"

  cat > src/router.rs <<'RS'
use std::sync::Mutex;

pub struct Router {
    table: Mutex<Vec<String>>,
}

impl Router {
    pub fn lookup(&self, path: &str) -> bool {
        self.table.lock().unwrap().iter().any(|r| r == path)
    }
}
RS

  cat > src/server.rs <<'RS'
pub fn bind_addr() -> &'static str {
    "127.0.0.1:8080"
}
RS

  cat > tests/verify.sh <<'SH'
#!/usr/bin/env bash
set -euo pipefail
grep -q "ArcSwap" src/router.rs
grep -q "self.table.load_full()" src/router.rs
if grep -q "COMPILE_BUG_MOVED_VALUE" src/router.rs; then
  echo "FAIL: error[E0382] moved value bug still present in src/router.rs" >&2
  exit 1
fi
echo "PASS: lock-free ArcSwap router verified (0 Mutex locks on hot path)"
SH
  chmod +x tests/verify.sh

  git add .
  git commit -q -m "initial router with Mutex"

  # Create a realistic DIRTY mid-refactor checkpoint (staged + unstaged + untracked!)
  cat > src/router.rs <<'RS'
// WIP: migrating from Mutex to ArcSwap
pub struct Router {
    table: ArcSwap<Vec<String>>,
}
RS
  git add src/router.rs

  cat >> src/router.rs <<'RS'

impl Router {
    pub fn lookup(&self, path: &str) -> bool {
        let moved = self.table; // COMPILE_BUG_MOVED_VALUE: E0382
        moved.iter().any(|r| r == path)
    }
}
RS

  cat > src/migration_notes.txt <<'TXT'
Untracked scratchpad: remember to keep &str borrowing on hot lookup path.
TXT
)

# 2. Generate a realistic bloated Claude Code session (~180KB, ~50K tokens) right where
#    Claude Code hits "Usage limit reached" mid-refactor!
SESSION_FILE="$TMP_DIR/claude-rate-limited.jsonl"
python3 - "$REPO_DIR" "$SESSION_FILE" <<'PY'
import json, sys

repo = sys.argv[1]
out_path = sys.argv[2]
sid = "cc-demo-ratelimit-7f3a"

def file_dump(tag, n):
    return "".join(
        f"{i:4d}: pub fn {tag}_{i}(buf: &[u8]) -> usize {{ buf.len().wrapping_add({i}) }}\n"
        for i in range(1, n + 1)
    )

thinking = "\n".join(
    f"Thought {i}: evaluating ArcSwap vs RwLock cache-line contention under 64-core fanout..."
    for i in range(45)
)

fail_stderr = (
    "".join(f"   Compiling crate_{i:03d} v0.1.0\n" for i in range(95))
    + "error[E0382]: borrow of moved value: `self.table`\n"
    + "  --> src/router.rs:10:9\n"
    + "   |\n"
    + " 9 |         let moved = self.table; // COMPILE_BUG_MOVED_VALUE: E0382\n"
    + "   |                     ---------- value moved here\n"
    + "10 |         moved.iter().any(|r| r == path)\n"
    + "help: use `self.table.load_full()` instead of moving out of `&self`\n"
    + "test result: FAILED. 14 passed; 1 failed; 0 ignored\n"
    + "Command exited with code 101\n"
)

records = [
    {
        "type": "system", "uuid": "u0", "parentUuid": None, "sessionId": sid,
        "timestamp": "2026-12-08T04:10:00Z", "cwd": repo, "gitBranch": "feat/lockfree-router",
        "content": file_dump("system_policy", 160),
    },
    {
        "type": "user", "uuid": "u1", "parentUuid": "u0", "sessionId": sid,
        "timestamp": "2026-12-08T04:10:05Z", "cwd": repo, "gitBranch": "feat/lockfree-router",
        "message": {
            "role": "user",
            "content": "Refactor src/router.rs from Mutex to lock-free ArcSwap and fix the E0382 borrow error without allocating Strings on the hot path.",
        },
    },
]

# Add 6 heavy exploration turns (typical 40 minutes of context bloat!)
prev = "u1"
for i in range(1, 7):
    a_id, u_id = f"a{i}", f"u{i+1}"
    records.append({
        "type": "assistant", "uuid": a_id, "parentUuid": prev, "sessionId": sid,
        "timestamp": f"2026-12-08T04:1{i}:00Z", "cwd": repo,
        "message": {
            "role": "assistant", "model": "claude-opus-4-6",
            "content": [
                {"type": "thinking", "thinking": thinking},
                {"type": "text", "text": f"Reading src/router.rs and scanning call sites (pass {i})."},
                {"type": "tool_use", "id": f"r_{i}", "name": "Read", "input": {"file_path": "src/router.rs", "offset": (i - 1) * 40 + 1, "limit": 60}},
                {"type": "tool_use", "id": f"g_{i}", "name": "Grep", "input": {"pattern": "Mutex"}},
            ],
        },
    })
    records.append({
        "type": "user", "uuid": u_id, "parentUuid": a_id, "sessionId": sid,
        "timestamp": f"2026-12-08T04:1{i}:02Z", "cwd": repo,
        "message": {
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": f"r_{i}", "content": file_dump(f"router_slice_{i}", 180), "is_error": False},
                {"type": "tool_result", "tool_use_id": f"g_{i}", "content": file_dump(f"grep_hit_{i}", 110), "is_error": False},
            ],
        },
    })
    prev = u_id

# Final turn right before hitting Claude Code rate limit
records.append({
    "type": "assistant", "uuid": "a_final", "parentUuid": prev, "sessionId": sid,
    "timestamp": "2026-12-08T04:22:00Z", "cwd": repo,
    "message": {
        "role": "assistant", "model": "claude-opus-4-6",
        "content": [
            {"type": "thinking", "thinking": thinking},
            {
                "type": "text",
                "text": (
                    "Key engineering plan:\n"
                    "- Decision: use ArcSwap with `load_full()` for wait-free route lookups.\n"
                    "- Never allocate String headers on the hot lookup path; borrow `&str`.\n"
                    "- [ ] Fix E0382 in src/router.rs by calling `self.table.load_full()`\n"
                    "- [ ] Re-run `tests/verify.sh` and confirm zero Mutex locks remain\n"
                ),
            },
            {"type": "tool_use", "id": "e_1", "name": "Edit", "input": {"file_path": "src/router.rs"}},
            {"type": "tool_use", "id": "b_1", "name": "Bash", "input": {"command": "cargo test --workspace"}},
        ],
    },
})
records.append({
    "type": "user", "uuid": "u_final", "parentUuid": "a_final", "sessionId": sid,
    "timestamp": "2026-12-08T04:22:08Z", "cwd": repo,
    "message": {
        "role": "user",
        "content": [
            {"type": "tool_result", "tool_use_id": "e_1", "content": "Edited src/router.rs", "is_error": False},
            {"type": "tool_result", "tool_use_id": "b_1", "content": fail_stderr, "is_error": True},
        ],
    },
})

with open(out_path, "w") as f:
    for r in records:
        f.write(json.dumps(r) + "\n")
PY

banner "SCENARIO: Claude Code hit 'Usage limit reached' mid-refactor with dirty git edits!"
echo "  Repo:    $REPO_DIR (staged + unstaged + untracked edits)"
echo "  Session: $SESSION_FILE ($(wc -c < "$SESSION_FILE" | tr -d ' ') bytes)"

banner 'STEP 1: Inspect context window bloat (jaunt inspect)'
"$JAUNT_BIN" inspect "$SESSION_FILE" --repo "$REPO_DIR" --budget 8000

banner 'STEP 2: Move Claude Code -> Codex (jaunt to codex --budget 8000)'
"$JAUNT_BIN" to codex --from "$SESSION_FILE" --repo "$REPO_DIR" --budget 8000

banner 'STEP 3: Fork TWO dirty worktrees to race Codex vs Pi (jaunt fork codex pi)'
"$JAUNT_BIN" fork codex pi --from "$SESSION_FILE" --repo "$REPO_DIR" --budget 8000
FORK_ID="$(cat "$REPO_DIR/.jaunt/forks/latest")"
WT_CODEX="$REPO_DIR/.jaunt/worktrees/$FORK_ID/codex"
WT_PI="$REPO_DIR/.jaunt/worktrees/$FORK_ID/pi"

echo ""
echo "  Verified dirty untracked file carried into BOTH worktrees:"
echo "    Codex has src/migration_notes.txt: $(test -f "$WT_CODEX/src/migration_notes.txt" && echo YES || echo NO)"
echo "    Pi    has src/migration_notes.txt: $(test -f "$WT_PI/src/migration_notes.txt" && echo YES || echo NO)"

banner 'STEP 4: Preview compacted [JAUNT HANDOFF] written inside each worktree'
head -n 36 "$WT_CODEX/.jaunt-handoff.md"

banner 'STEP 5: Simulate parallel race (Codex fixes E0382 cleanly; Pi leaves a bug)'
cat > "$WT_CODEX/src/router.rs" <<'RS'
// Fixed lock-free ArcSwap lookup
pub struct Router {
    table: ArcSwap<Vec<String>>,
}

impl Router {
    pub fn lookup(&self, path: &str) -> bool {
        let guard = self.table.load_full();
        guard.iter().any(|r| r == path)
    }
}
RS

cat > "$WT_PI/src/router.rs" <<'RS'
// Alternate attempt (still triggers E0382 borrow after move)
pub struct Router {
    table: ArcSwap<Vec<String>>,
}

impl Router {
    pub fn lookup(&self, path: &str) -> bool {
        let moved = self.table; // COMPILE_BUG_MOVED_VALUE: E0382
        moved.iter().any(|r| r == path)
    }
}
RS

banner 'STEP 6: Side-by-side comparison + parallel tests (jaunt compare --test-cmd)'
"$JAUNT_BIN" compare "$FORK_ID" --repo "$REPO_DIR" --test-cmd "bash tests/verify.sh"

banner 'STEP 7: Apply winning solution back to primary repo & clean up (--apply auto --cleanup)'
"$JAUNT_BIN" compare "$FORK_ID" --repo "$REPO_DIR" --test-cmd "bash tests/verify.sh" --apply auto --cleanup

echo ""
echo "Verifying primary repository directly:"
(cd "$REPO_DIR" && bash tests/verify.sh)
echo ""
echo "Demo complete. Primary repo passes tests and temporary worktrees were removed."
