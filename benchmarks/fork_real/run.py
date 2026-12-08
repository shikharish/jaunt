#!/usr/bin/env python3
"""jaunt fork + compare with real agents.

For each task, start from the stopped mid-task repo of the task-completion benchmark (dirty work in
progress + the stopped agent's Pi session):
  1. `jaunt fork pi codex` makes two worktrees carrying the uncommitted work, plus native sessions.
  2. Slot A: Pi + Claude Sonnet 5.5 resumes the native Pi session jaunt wrote.
     Slot B: Pi + Claude Opus 5.5 starts from the slot's markdown handoff (a second model racing).
  3. `jaunt compare --test-cmd <hidden tests>` scores both slots and recommends a winner.
  4. `jaunt compare --apply <winner> --cleanup` merges the winner back; the hidden tests are run again
     on the primary repo, and leftover worktrees/branches are checked.

Usage: run.py --work DIR --out results.json [--tasks a,b,c]
"""
import argparse
import concurrent.futures as cf
import json
import os
import pathlib
import shutil
import subprocess
import sys
import time

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(ROOT / "benchmarks/task_completion"))
from tasks import TASKS  # noqa: E402

JAUNT = str(ROOT / "target/release/jaunt")
TC = ROOT / ".agent-notes/tc/main"
FLAGS = ["-ne", "-ns", "-nc", "-np", "--no-mcp"]
TAKEOVER = ("You are taking over this task from another agent that was stopped partway through. Continue from where "
            "it stopped, finish all remaining work, and run the tests.")


def env_for(cwd, extra=None):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("PI_SESSION", "PI_MODEL", "PI_PROVIDER", "JAUNT_", "RELAY_"))}
    env["PWD"] = str(cwd)
    env.update(extra or {})
    return env


def hidden_script(task, path):
    lines = ["#!/usr/bin/env bash", "fail=0"]
    for part in ("part1", "part2", "part3"):
        fname = next(f for f in task["hidden"] if part in f)
        content = task["hidden"][fname].replace("'", "'\"'\"'")
        cmd = " ".join(json.dumps(c) for c in task["run_hidden"][part])
        lines += [f"mkdir -p \"$(dirname '{fname}')\"", f"printf '%s' '{content}' > '{fname}'",
                  f"{cmd} > /dev/null 2>&1 || {{ echo 'hidden {part}: FAIL'; fail=1; }}", f"rm -f '{fname}'"]
    lines.append('[ "$fail" = 0 ] && echo "hidden tests: all 3 parts pass"')
    lines.append("exit $fail")
    path.write_text("\n".join(lines) + "\n")
    path.chmod(0o755)


def run_task(name, work):
    task = TASKS[name]
    d = work / name
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir(parents=True)
    primary = d / "primary"
    shutil.copytree(TC / name / "A" / "snapshot", primary, symlinks=True, ignore=shutil.ignore_patterns(".venv"))
    a_session = next((TC / name / "A" / "sessions").glob("*.jsonl"))
    hs = d / "hidden.sh"
    hidden_script(task, hs)
    renv = {"JAUNT_PI_DIR": str(d / "stores/pi"), "JAUNT_CODEX_DIR": str(d / "stores/codex")}
    res = {"task": name}
    t0 = time.perf_counter()
    p = subprocess.run([JAUNT, "fork", "pi", "codex", "--from", str(a_session), "--repo", str(primary), "--json"],
                       capture_output=True, text=True, env=env_for(primary, renv))
    res["fork_seconds"] = round(time.perf_counter() - t0, 2)
    if p.returncode:
        res["error"] = "fork: " + p.stderr[-300:]
        return res
    m = json.loads(p.stdout)
    fid = m["fork_id"]
    a, b = m["slot_a"], m["slot_b"]
    res["dirty_carried_bytes"] = m["carried_staged_bytes"] + m["carried_unstaged_bytes"]

    def slot_a():
        wt = a["worktree_path"]
        return subprocess.run(["pi", "-p", "--model", "anthropic/claude-sonnet-5-5", "--thinking", "low", *FLAGS,
                               "--session", a["emit"]["output_path"], TAKEOVER], cwd=wt, env=env_for(wt),
                              capture_output=True, text=True, timeout=1800).returncode

    def slot_b():
        wt = b["worktree_path"]
        return subprocess.run(["pi", "-p", "--model", "anthropic/claude-opus-5-5", "--thinking", "low", *FLAGS,
                               "--no-session", f"@{b['handoff_path']}", TAKEOVER], cwd=wt, env=env_for(wt),
                              capture_output=True, text=True, timeout=1800).returncode

    t0 = time.perf_counter()
    with cf.ThreadPoolExecutor(2) as ex:
        fa, fb = ex.submit(slot_a), ex.submit(slot_b)
        res["slot_exit"] = {"pi (sonnet, native session)": fa.result(), "codex slot (opus, handoff)": fb.result()}
    res["race_seconds"] = round(time.perf_counter() - t0, 1)
    p = subprocess.run([JAUNT, "compare", fid, "--repo", str(primary), "--test-cmd", f"bash {hs}", "--json"],
                       capture_output=True, text=True, env=env_for(primary, renv))
    if p.returncode:
        res["error"] = "compare: " + p.stderr[-300:]
        return res
    cmp = json.loads(p.stdout)
    res["compare"] = cmp
    # truth: run the hidden tests ourselves in each worktree
    truth = {}
    for slot in (a, b):
        q = subprocess.run(["bash", str(hs)], cwd=slot["worktree_path"], capture_output=True, text=True,
                           env=env_for(slot["worktree_path"]))
        truth[slot["label"]] = q.returncode == 0
    res["hidden_pass_by_slot"] = truth
    verdict = cmp.get("compare", cmp)
    winner = verdict.get("recommended_winner")
    if isinstance(winner, dict):
        winner = winner.get("label")
    res["compare_reason"] = verdict.get("reason")
    res["recommended"] = winner
    res["recommended_is_a_passing_slot"] = bool(winner) and truth.get(winner, False)
    res["tie"] = winner is None
    if winner is None and any(truth.values()):
        winner = next(l for l, ok in truth.items() if ok)  # tie: apply a passing slot to exercise --apply
        res["applied_on_tie"] = winner
    if winner:
        p = subprocess.run([JAUNT, "compare", fid, "--repo", str(primary), "--apply", winner, "--cleanup", "--json"],
                           capture_output=True, text=True, env=env_for(primary, renv))
        res["apply_exit"] = p.returncode
        if p.returncode:
            res["apply_error"] = p.stderr[-300:]
        q = subprocess.run(["bash", str(hs)], cwd=primary, capture_output=True, text=True, env=env_for(primary))
        res["primary_hidden_pass_after_apply"] = q.returncode == 0
        wl = subprocess.run(["git", "worktree", "list"], cwd=primary, capture_output=True, text=True).stdout
        br = subprocess.run(["git", "branch", "--list", "jaunt/*"], cwd=primary, capture_output=True, text=True).stdout
        res["leftover_worktrees"] = len(wl.strip().splitlines()) - 1
        res["leftover_jaunt_branches"] = len([l for l in br.splitlines() if l.strip()])
    return res


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--work", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--tasks", default="termcolor,simplejson,tomli,xid,itoa,humanize")
    args = ap.parse_args()
    work = pathlib.Path(args.work).resolve()
    names = args.tasks.split(",")
    with cf.ThreadPoolExecutor(len(names)) as ex:
        results = list(ex.map(lambda n: run_task(n, work), names))
    for r in results:
        print(json.dumps({k: v for k, v in r.items() if k != "compare"}), flush=True)
    pathlib.Path(args.out).write_text(json.dumps({"generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                                                  "results": results}, indent=1) + "\n")


if __name__ == "__main__":
    main()
