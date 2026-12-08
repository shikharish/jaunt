#!/usr/bin/env python3
"""CLI matrix: every jaunt command and the common bad inputs, in a throwaway HOME and git repo.

Each case states the expected outcome (success or a clean error). A Rust panic (exit code 101) is
always a failure. JSON output is parsed whenever --json is used.

Usage: cli_matrix.py [--jaunt PATH] [--out results.json]
"""
import argparse
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time

ROOT = pathlib.Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "benchmarks/harness_load"))
import scenario  # noqa: E402


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--jaunt", "--relay", dest="jaunt", default=str(ROOT / "target/release/jaunt"))
    ap.add_argument("--out")
    args = ap.parse_args()
    R = args.jaunt
    T = pathlib.Path(tempfile.mkdtemp(prefix="jaunt-cli-")).resolve()
    repo = T / "my repo ünïcode"
    scenario.make_repo(repo)
    sess = T / "session.jsonl"
    scenario.make_claude_session(repo, sess)
    empty = T / "empty.jsonl"
    empty.write_text("")
    binf = T / "random.bin"
    binf.write_bytes(os.urandom(4096))
    plain = T / "plain-dir"
    plain.mkdir()
    ro = T / "readonly"
    ro.mkdir()
    ro.chmod(0o500)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JAUNT_", "RELAY_"))}
    env.update({"HOME": str(T / "home"), "JAUNT_CLAUDE_DIR": str(T / "home/.claude/projects"),
                "JAUNT_CODEX_DIR": str(T / "home/.codex/sessions"), "JAUNT_PI_DIR": str(T / "home/.pi/agent/sessions"),
                "JAUNT_OPENCODE_DIR": str(T / "home/.local/share/opencode/storage"),
                "JAUNT_AGY_DIR": str(T / "home/.gemini/antigravity-cli/brain")})
    (T / "home").mkdir()
    S, RP = str(sess), str(repo)
    cases = [
        # (name, args, expect: "ok"|"err", checks)
        ("version", ["--version"], "ok", []),
        ("help", ["--help"], "ok", []),
        ("to codex json", ["to", "codex", "--from", S, "--repo", RP, "--json"], "ok", ["json", "out_exists"]),
        ("to claude", ["to", "claude", "--from", S, "--repo", RP], "ok", []),
        ("to pi", ["to", "pi", "--from", S, "--repo", RP, "--json"], "ok", ["json", "out_exists"]),
        ("to opencode", ["to", "opencode", "--from", S, "--repo", RP, "--json"], "ok", ["json", "out_exists"]),
        ("to agy", ["to", "agy", "--from", S, "--repo", RP, "--json"], "ok", ["json", "agy_seed"]),
        ("to markdown", ["to", "markdown", "--from", S, "--repo", RP, "--out", str(T / "h.md")], "ok", ["file:h.md"]),
        ("to markdown stdout", ["to", "markdown", "--from", S, "--repo", RP, "--out", "-"], "ok", []),
        ("to json", ["to", "json", "--from", S, "--repo", RP, "--out", str(T / "b.json")], "ok", ["file:b.json"]),
        ("bundle json back to pi", ["to", "pi", "--from", str(T / "b.json"), "--json"], "ok", ["json"]),
        ("dry run writes nothing", ["to", "codex", "--from", S, "--dry-run", "--json", "--out", str(T / "dry.jsonl")], "ok", ["json", "nofile:dry.jsonl"]),
        ("no git", ["to", "codex", "--from", S, "--no-git", "--json"], "ok", ["json"]),
        ("huge budget", ["to", "codex", "--from", S, "--budget", "10000000", "--json"], "ok", ["json"]),
        ("tiny budget", ["to", "codex", "--from", S, "--budget", "50", "--json"], "any", []),
        ("budget 0", ["to", "codex", "--from", S, "--budget", "0"], "any", []),
        ("missing file", ["to", "codex", "--from", str(T / "nope.jsonl")], "err", ["msg:does not exist"]),
        ("empty file", ["to", "codex", "--from", str(empty)], "err", []),
        ("random bytes", ["to", "codex", "--from", str(binf)], "err", []),
        ("bad target", ["to", "notatool", "--from", S], "err", []),
        ("out dir created", ["to", "pi", "--from", S, "--out", str(T / "new/dir/x.jsonl")], "ok", ["file:new/dir/x.jsonl"]),
        ("unwritable out", ["to", "pi", "--from", S, "--out", str(ro / "x.jsonl")], "err", []),
        ("inspect", ["inspect", S], "ok", []),
        ("inspect json", ["inspect", S, "--json", "--budget", "8000"], "ok", ["json"]),
        ("stats alias", ["stats", S], "ok", []),
        ("watch once", ["watch", S, "--once", "--json"], "ok", ["json"]),
        ("list all json", ["list", "--all", "--json"], "ok", ["json"]),
        ("list repo", ["list", "--repo", RP], "ok", []),
        ("doctor json", ["doctor", "--json"], "ok", ["json"]),
        ("auto-discover session for repo", ["to", "codex", "--repo", RP, "--json"], "ok", ["json"]),
        ("no session for empty dir", ["to", "codex", "--repo", str(plain)], "err", []),
        ("fork", ["fork", "codex", "pi", "--from", S, "--repo", RP, "--json"], "ok", ["json"]),
        ("compare", ["compare", "--repo", RP, "--test-cmd", "bash tests/verify.sh", "--json"], "ok", ["json"]),
        ("compare apply + cleanup", ["compare", "--repo", RP, "--apply", "codex", "--cleanup", "--json"], "ok", ["json"]),
        ("cleanup all (nothing left)", ["cleanup", "--all", "--repo", RP, "--json"], "ok", ["json"]),
        ("fork outside git", ["fork", "codex", "pi", "--from", S, "--repo", str(plain)], "err", []),
        ("compare with no fork", ["compare", "--repo", str(plain)], "err", []),
    ]
    results = []
    for name, a, expect, checks in cases:
        t0 = time.perf_counter()
        p = subprocess.run([R, *a], capture_output=True, text=True, env=env, cwd=T, timeout=300)
        ms = round((time.perf_counter() - t0) * 1000)
        ok = p.returncode != 101 and "panicked" not in p.stderr
        if expect == "ok":
            ok = ok and p.returncode == 0
        elif expect == "err":
            ok = ok and p.returncode != 0 and bool(p.stderr.strip())
        notes = []
        for c in checks:
            if c == "json":
                try:
                    j = json.loads(p.stdout)
                except Exception:
                    ok, j = False, None
                    notes.append("stdout is not JSON")
            elif c == "out_exists":
                try:
                    if not pathlib.Path(json.loads(p.stdout)["emit"]["output_path"]).exists():
                        ok = False
                        notes.append("output file missing")
                except Exception:
                    ok = False
            elif c == "agy_seed":
                try:
                    if "agy -i" not in json.loads(p.stdout)["emit"]["resume_command"]:
                        ok = False
                        notes.append("agy resume command is not a seeded new chat")
                except Exception:
                    ok = False
            elif c.startswith("file:"):
                if not (T / c[5:]).exists():
                    ok = False
                    notes.append("expected file missing")
            elif c.startswith("nofile:"):
                if (T / c[7:]).exists():
                    ok = False
                    notes.append("dry run wrote a file")
            elif c.startswith("msg:"):
                if c[4:] not in p.stderr:
                    ok = False
                    notes.append(f"stderr lacks '{c[4:]}'")
        results.append({"case": name, "exit": p.returncode, "ok": ok, "ms": ms, "notes": notes,
                        "stderr": p.stderr.strip()[-200:] if not ok else ""})
        print(f"[{'PASS' if ok else 'FAIL'}] {name:34s} exit={p.returncode:<4} {ms:>6} ms {' '.join(notes)}", flush=True)
    ro.chmod(0o700)
    shutil.rmtree(T, ignore_errors=True)
    summary = {"generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "passed": sum(r["ok"] for r in results),
               "total": len(results), "results": results}
    if args.out:
        pathlib.Path(args.out).write_text(json.dumps(summary, indent=1) + "\n")
    print(f"{summary['passed']}/{summary['total']} passed")


if __name__ == "__main__":
    main()
