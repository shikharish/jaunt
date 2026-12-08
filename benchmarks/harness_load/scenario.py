"""Builds the demo scenario used by the real-harness load test.

A dirty Rust repo (staged + unstaged + untracked edits) plus a bloated Claude Code session that
stops mid-refactor with a failing compiler error. FACTS lists the strings a next agent needs; the
load test checks every one of them reaches the model request the real harness builds.
"""
import json
import pathlib
import subprocess

# (label, exact string that must reach the model)
FACTS = [
    ("user goal", "Mutex to lock-free ArcSwap"),
    ("modified file", "src/router.rs"),
    ("failing error code", "E0382"),
    ("failing error text", "borrow of moved value"),
    ("decision", "load_full()"),
    ("constraint", "Never allocate String headers"),
    ("open TODO", "tests/verify.sh"),
    ("dirty diff hunk", "COMPILE_BUG_MOVED_VALUE"),
    ("untracked file", "migration_notes.txt"),
]


def _git(repo, *args):
    subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True)


def make_repo(repo: pathlib.Path):
    (repo / "src").mkdir(parents=True)
    (repo / "tests").mkdir()
    _git(repo, "init", "-q", "-b", "feat/lockfree-router")
    _git(repo, "config", "user.email", "dev@example.com")
    _git(repo, "config", "user.name", "Jaunt Load Test")
    (repo / "src/router.rs").write_text(
        "use std::sync::Mutex;\n\npub struct Router {\n    table: Mutex<Vec<String>>,\n}\n\n"
        "impl Router {\n    pub fn lookup(&self, path: &str) -> bool {\n"
        "        self.table.lock().unwrap().iter().any(|r| r == path)\n    }\n}\n")
    (repo / "src/server.rs").write_text('pub fn bind_addr() -> &\'static str {\n    "127.0.0.1:8080"\n}\n')
    (repo / "tests/verify.sh").write_text(
        "#!/usr/bin/env bash\nset -euo pipefail\ngrep -q ArcSwap src/router.rs\n"
        "! grep -q COMPILE_BUG_MOVED_VALUE src/router.rs\necho PASS\n")
    _git(repo, "add", ".")
    _git(repo, "commit", "-q", "-m", "initial router with Mutex")
    # staged
    (repo / "src/router.rs").write_text(
        "// WIP: migrating from Mutex to ArcSwap\npub struct Router {\n    table: ArcSwap<Vec<String>>,\n}\n")
    _git(repo, "add", "src/router.rs")
    # unstaged on top
    with open(repo / "src/router.rs", "a") as f:
        f.write("\nimpl Router {\n    pub fn lookup(&self, path: &str) -> bool {\n"
                "        let moved = self.table; // COMPILE_BUG_MOVED_VALUE: E0382\n"
                "        moved.iter().any(|r| r == path)\n    }\n}\n")
    # untracked
    (repo / "src/migration_notes.txt").write_text("Untracked scratchpad: keep &str borrowing on the hot lookup path.\n")


def make_claude_session(repo: pathlib.Path, out_path: pathlib.Path, sid="cc-load-test-7f3a"):
    repo = str(repo)

    def dump(tag, n):
        return "".join(f"{i:4d}: pub fn {tag}_{i}(buf: &[u8]) -> usize {{ buf.len().wrapping_add({i}) }}\n"
                       for i in range(1, n + 1))

    thinking = "\n".join(f"Thought {i}: evaluating ArcSwap vs RwLock cache-line contention under fanout..."
                         for i in range(45))
    fail = ("".join(f"   Compiling crate_{i:03d} v0.1.0\n" for i in range(95))
            + "error[E0382]: borrow of moved value: `self.table`\n  --> src/router.rs:10:9\n"
            + " 9 |         let moved = self.table; // COMPILE_BUG_MOVED_VALUE: E0382\n"
            + "help: use `self.table.load_full()` instead of moving out of `&self`\n"
            + "test result: FAILED. 14 passed; 1 failed; 0 ignored\n")
    common = {"sessionId": sid, "cwd": repo, "gitBranch": "feat/lockfree-router"}
    recs = [
        dict(common, type="system", uuid="u0", parentUuid=None, timestamp="2026-12-08T04:10:00Z",
             content=dump("system_policy", 160)),
        dict(common, type="user", uuid="u1", parentUuid="u0", timestamp="2026-12-08T04:10:05Z",
             message={"role": "user", "content": "Refactor src/router.rs from Mutex to lock-free ArcSwap and fix "
                                                 "the E0382 borrow error without allocating Strings on the hot path."}),
    ]
    prev = "u1"
    for i in range(1, 7):
        recs.append(dict(common, type="assistant", uuid=f"a{i}", parentUuid=prev, timestamp=f"2026-12-08T04:1{i}:00Z",
                         message={"role": "assistant", "model": "claude-opus-4-6", "content": [
                             {"type": "thinking", "thinking": thinking},
                             {"type": "text", "text": f"Reading src/router.rs and scanning call sites (pass {i})."},
                             {"type": "tool_use", "id": f"r_{i}", "name": "Read",
                              "input": {"file_path": "src/router.rs", "offset": (i - 1) * 40 + 1, "limit": 60}},
                             {"type": "tool_use", "id": f"g_{i}", "name": "Grep", "input": {"pattern": "Mutex"}}]}))
        recs.append(dict(common, type="user", uuid=f"u{i + 1}", parentUuid=f"a{i}", timestamp=f"2026-12-08T04:1{i}:02Z",
                         message={"role": "user", "content": [
                             {"type": "tool_result", "tool_use_id": f"r_{i}", "content": dump(f"router_slice_{i}", 180)},
                             {"type": "tool_result", "tool_use_id": f"g_{i}", "content": dump(f"grep_hit_{i}", 110)}]}))
        prev = f"u{i + 1}"
    recs.append(dict(common, type="assistant", uuid="a_final", parentUuid=prev, timestamp="2026-12-08T04:22:00Z",
                     message={"role": "assistant", "model": "claude-opus-4-6", "content": [
                         {"type": "thinking", "thinking": thinking},
                         {"type": "text", "text": "Key engineering plan:\n"
                                                  "- Decision: use ArcSwap with `load_full()` for wait-free route lookups.\n"
                                                  "- Never allocate String headers on the hot lookup path; borrow `&str`.\n"
                                                  "- [ ] Fix E0382 in src/router.rs by calling `self.table.load_full()`\n"
                                                  "- [ ] Re-run `tests/verify.sh` and confirm zero Mutex locks remain\n"},
                         {"type": "tool_use", "id": "e_1", "name": "Edit", "input": {"file_path": "src/router.rs"}},
                         {"type": "tool_use", "id": "b_1", "name": "Bash", "input": {"command": "cargo test --workspace"}}]}))
    recs.append(dict(common, type="user", uuid="u_final", parentUuid="a_final", timestamp="2026-12-08T04:22:08Z",
                     message={"role": "user", "content": [
                         {"type": "tool_result", "tool_use_id": "e_1", "content": "Edited src/router.rs"},
                         {"type": "tool_result", "tool_use_id": "b_1", "content": fail, "is_error": True}]}))
    with open(out_path, "w") as f:
        for r in recs:
            f.write(json.dumps(r) + "\n")
    return sid
