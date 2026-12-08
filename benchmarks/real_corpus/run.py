#!/usr/bin/env python3
"""Run jaunt over every coding-agent session on this machine and report aggregate numbers only.

For each session file (Pi, Antigravity, Claude Code, Codex; OpenCode via `opencode://` ids) it runs
`jaunt to markdown --dry-run --json --no-git` and records: parse success, parse warnings, original
and compacted tokens, whether the result stayed within the budget, and wall time. No session
content is written anywhere; the output file holds counts and percentiles only.

Usage: run.py [--budget 12000] [--out benchmarks/real_corpus_summary.json]
"""
import argparse
import concurrent.futures as cf
import glob
import json
import os
import pathlib
import platform
import subprocess
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
JAUNT = str(ROOT / "target/release/jaunt")
H = os.path.expanduser("~")
SOURCES = {
    "pi": f"{H}/.pi/agent/sessions/*/*.jsonl",
    "agy": f"{H}/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl",
    "claude": f"{H}/.claude/projects/*/*.jsonl",
    "codex": f"{H}/.codex/sessions/*/*/*/*.jsonl",
}


def one(item, budget):
    harness, path = item
    t0 = time.perf_counter()
    p = subprocess.run([JAUNT, "to", "markdown", "--from", path, "--budget", str(budget), "--no-git",
                        "--dry-run", "--json"], capture_output=True, text=True, cwd="/tmp")
    ms = (time.perf_counter() - t0) * 1000
    if p.returncode != 0:
        return {"harness": harness, "ok": False}
    c = json.loads(p.stdout)["compaction"]
    return {"harness": harness, "ok": True, "orig": c["original_tokens"], "comp": c["compacted_tokens"],
            "within": c["compacted_tokens"] <= budget, "ms": ms}


def pct(vals, q):
    vals = sorted(vals)
    return round(vals[min(len(vals) - 1, int(q * len(vals)))], 1) if vals else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--budget", type=int, default=12000)
    ap.add_argument("--out", default=str(ROOT / "benchmarks/real_corpus_summary.json"))
    args = ap.parse_args()
    items = [(h, f) for h, g in SOURCES.items() for f in glob.glob(g)]
    with cf.ThreadPoolExecutor(8) as ex:
        rows = list(ex.map(lambda it: one(it, args.budget), items))
    ok = [r for r in rows if r["ok"]]
    buckets = [("<5k tokens", 0, 5000), ("5k-15k", 5000, 15000), ("15k-100k", 15000, 100000),
               ("100k+", 100000, 10 ** 12)]
    out = {
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "machine": f"{platform.system().lower()}-{platform.machine()}",
        "budget_tokens": args.budget,
        "sessions": len(rows),
        "by_harness": {h: sum(1 for r in rows if r["harness"] == h) for h in SOURCES},
        "parse_failures": sum(1 for r in rows if not r["ok"]),
        "within_budget": f"{sum(1 for r in ok if r['within'])}/{len(ok)}",
        "total_original_tokens": sum(r["orig"] for r in ok),
        "total_compacted_tokens": sum(r["comp"] for r in ok),
        "latency_ms_p50": pct([r["ms"] for r in ok], 0.5),
        "latency_ms_p95": pct([r["ms"] for r in ok], 0.95),
        "latency_ms_max": pct([r["ms"] for r in ok], 1.0),
        "buckets": [],
    }
    for name, lo, hi in buckets:
        b = [r for r in ok if lo <= r["orig"] < hi]
        if not b:
            continue
        red = [100 * (1 - r["comp"] / r["orig"]) if r["orig"] else 0 for r in b]
        out["buckets"].append({"bucket": name, "sessions": len(b),
                               "median_original_tokens": pct([r["orig"] for r in b], 0.5),
                               "median_compacted_tokens": pct([r["comp"] for r in b], 0.5),
                               "median_reduction_pct": pct(red, 0.5)})
    pathlib.Path(args.out).write_text(json.dumps(out, indent=2) + "\n")
    print(json.dumps(out, indent=1))


if __name__ == "__main__":
    main()
