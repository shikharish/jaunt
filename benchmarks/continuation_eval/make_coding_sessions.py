#!/usr/bin/env python3
"""Create fresh, real coding-agent sessions for a held-out continuation eval.

A real Pi agent works on a real task in a real open-source repo (or a copy of relay). Afterwards the
session file is cut partway through, right after a tool result, to mimic an agent that was stopped
mid-task (rate limit, crash). The cut session is what the eval hands off. Nobody hand-writes the
transcript, so relay's extraction rules cannot be tuned to it.

Usage: make_coding_sessions.py --out DIR [--model anthropic/claude-sonnet-5-5] [--cut 0.6]
"""
import argparse
import concurrent.futures as cf
import json
import os
import pathlib
import shutil
import subprocess
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]

TASKS = [
    {"name": "gron-max-depth", "followups": ['Rename the flag to `--depth` but keep `--max-depth` working as a hidden alias, and make it also work together with `--stream`. Update the tests.', 'Add a short section to README.md documenting `--depth` with one example.', 'Add a benchmark `BenchmarkDepth` using a generated 10k-key JSON file in testdata/, and report ns/op with and without the flag.'], "repo": "https://github.com/tomnomnom/gron",
     "task": "Add a `--max-depth N` flag to gron that stops flattening below depth N (deeper values are printed "
             "as compact JSON). Add tests. Constraints: no new dependencies, keep the change under 80 lines, do not "
             "change default output. Run `go test ./...` and make it pass."},
    {"name": "xid-fromstring", "followups": ['Also add `MustFromString(s string) ID` that panics with a clear message on invalid input, and test the panic.', 'Add a fuzz test `FuzzFromString` that checks String() -> FromString round trips.', 'Run the fuzz test for 20 seconds (`go test -run=^$ -fuzz=FuzzFromString -fuzztime=20s`) and fix anything it finds.'], "repo": "https://github.com/rs/xid",
     "task": "Add `FromStringOrNil(s string) ID` that returns NilID for invalid input instead of an error, plus a "
             "table-driven test with at least 4 cases. Constraint: do not change any existing exported function. "
             "Run `go test ./...` and make it pass."},
    {"name": "tomli-dup-key", "followups": ['Give duplicate table headers (the same `[a]` defined twice) the same clearer message, with a test.', 'Add a CHANGELOG entry for both changes.', 'Run the full test suite and `uv run --with mypy mypy src`, and fix any type errors in code you touched.'], "repo": "https://github.com/hukkin/tomli",
     "task": "When a TOML document defines the same key twice, make the error message name the duplicated key and "
             "keep the line/column info. Add a unittest for it. Constraints: standard library only, do not change "
             "the public API. Run `python3 -m unittest discover tests` and make it pass."},
    {"name": "itsdangerous-timedelta", "followups": ['Also accept a timedelta for `max_age` in `TimedSerializer.loads`, with a test.', 'Update the docs in docs/ to mention that `max_age` accepts a timedelta.', 'Run `uv run --with mypy --with-editable . mypy src` and fix any type errors you introduced.'], "repo": "https://github.com/pallets/itsdangerous",
     "task": "Allow `TimestampSigner.unsign(..., max_age=...)` to accept a `datetime.timedelta` as well as seconds, "
             "with tests. Constraint: keep backwards compatibility and type hints. Run the tests with "
             "`uv run --with pytest --with freezegun --with-editable . pytest -q` and make them pass."},
    {"name": "relay-version-cmd", "followups": ['Make `relay version --json` also include the git commit hash when available, captured at build time with a build.rs and no new dependencies.', 'Add the version command to the README command reference.', 'Run `cargo clippy --all-targets` and fix warnings in the files you touched.'], "repo": str(ROOT),
     "task": "Add a `relay version` subcommand that prints the crate version and the supported harness names, with a "
             "`--json` option. Add an integration test in tests/. Constraint: do not change the output of any "
             "existing command. Run `cargo test` and make it pass."},
    {"name": "relay-clip-tests", "followups": ['Add a property-style test: for 500 random inputs, `clip_head_tail` output never exceeds max_chars + 64 bytes. No new dependencies; write a tiny xorshift RNG.', 'If the property fails, fix the function and explain the bug in a comment.', 'Run `cargo test --lib` and `cargo clippy --lib`, and fix anything they report in code you touched.'], "repo": str(ROOT),
     "task": "Add unit tests in src/compact.rs for `clip_head_tail` and `one_line_clip`: empty input, one very long "
             "line, multibyte UTF-8 text, and exact-limit input. If a test exposes a bug, fix the function. "
             "Constraint: no new dependencies. Run `cargo test --lib` and make it pass."},
]


def prepare_repo(t, work):
    dest = work / t["name"] / "repo"
    if dest.exists():
        return dest
    dest.parent.mkdir(parents=True, exist_ok=True)
    if t["repo"].startswith("http"):
        subprocess.run(["git", "clone", "-q", "--depth", "1", t["repo"], str(dest)], check=True)
    else:
        shutil.copytree(t["repo"], dest, ignore=shutil.ignore_patterns("target", ".agent-notes", ".relay"))
        subprocess.run(["git", "init", "-q"], cwd=dest)
        subprocess.run(["git", "add", "-A"], cwd=dest)
        subprocess.run(["git", "-c", "user.name=eval", "-c", "user.email=eval@example.com", "commit", "-qm", "base"],
                       cwd=dest)
    return dest


def run_agent(t, work, model, timeout):
    repo = prepare_repo(t, work)
    sdir = work / t["name"] / "sessions"
    sdir.mkdir(exist_ok=True)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("PI_SESSION", "PI_MODEL", "PI_PROVIDER"))}
    env["PWD"] = str(repo)
    if t["name"].startswith("relay"):
        env["CARGO_TARGET_DIR"] = str(work / t["name"] / "target")
    t0 = time.time()
    cmd = ["pi", "--session-dir", str(sdir), "-p", "--model", model, "--thinking", "low",
           "-ne", "-ns", "-nc", "-np", "--no-mcp", t["task"]]
    try:
        subprocess.run(cmd, cwd=repo, env=env, capture_output=True, text=True, timeout=timeout)
        status = "finished"
    except subprocess.TimeoutExpired:
        status = "timeout"
    files = sorted(sdir.glob("*.jsonl"))
    for fu in t.get("followups", []):
        if not files:
            break
        cmd = ["pi", "--session", str(files[-1]), "-p", "--model", model, "--thinking", "low",
               "-ne", "-ns", "-nc", "-np", "--no-mcp", fu]
        try:
            subprocess.run(cmd, cwd=repo, env=env, capture_output=True, text=True, timeout=timeout)
        except subprocess.TimeoutExpired:
            status = "timeout"
    return {"name": t["name"], "status": status, "secs": round(time.time() - t0), "session": str(files[-1]) if files else None}


def cut_session(src, dst, frac):
    """Keep the first `frac` of message entries, ending right after a tool result (mid-task)."""
    lines = open(src).read().splitlines()
    msg_idx = []
    for i, l in enumerate(lines):
        try:
            e = json.loads(l)
        except json.JSONDecodeError:
            continue
        if e.get("type") == "message":
            msg_idx.append((i, e["message"].get("role")))
    users = [k for k, (_, role) in enumerate(msg_idx) if role == "user"]
    last_user = users[-1] if users else 0
    target = last_user + max(1, int((len(msg_idx) - last_user) * frac))
    target = min(target, len(msg_idx) - 1)
    cut_at = None
    for i, role in msg_idx[target:]:
        if role == "toolResult":
            cut_at = i
            break
    if cut_at is None:
        cut_at = msg_idx[target][0] if msg_idx else len(lines) - 1
    pathlib.Path(dst).write_text("\n".join(lines[: cut_at + 1]) + "\n")
    return {"kept_messages": sum(1 for i, _ in msg_idx if i <= cut_at), "total_messages": len(msg_idx)}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True)
    ap.add_argument("--model", default="anthropic/claude-sonnet-5-5")
    ap.add_argument("--cut", type=float, default=0.6)
    ap.add_argument("--timeout", type=int, default=600)
    args = ap.parse_args()
    work = pathlib.Path(args.out).resolve()
    work.mkdir(parents=True, exist_ok=True)
    with cf.ThreadPoolExecutor(len(TASKS)) as ex:
        runs = list(ex.map(lambda t: run_agent(t, work, args.model, args.timeout), TASKS))
    sessions = []
    for r in runs:
        print(r, flush=True)
        if not r["session"]:
            continue
        cut = work / r["name"] / "interrupted.jsonl"
        info = cut_session(r["session"], cut, args.cut)
        print("   cut:", info)
        sessions.append({"h": "pi", "f": str(cut), "kind": "coding", "task": r["name"], **info})
    (work / "sessions.json").write_text(json.dumps(sessions, indent=1))


if __name__ == "__main__":
    main()
