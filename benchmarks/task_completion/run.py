#!/usr/bin/env python3
"""Task-completion benchmark: does the next agent actually finish the job after a handoff?

For each task in tasks.py:
  A    A real agent (Pi + Sonnet 5.5) gets message 1 (full 3-part spec, "do part 1"), message 2 (a change
       to part 1, "do part 2"), and message 3 ("now do part 3"). It is stopped (RPC abort) after --cut
       tool calls on message 3 (default 1), leaving the repo and session mid-task.
  REF  The same agent gets all three messages without being stopped (checks the task is doable and
       the hidden tests are fair).
  B    A fresh agent takes over the stopped repo with one kind of handoff:
         latest     only the last user message ("now do part 3")
         user_msgs  all three user messages pasted in
         tail       the newest part of the transcript, cut to the budget
         summary    a handoff written by Claude Opus 5.5 from the transcript, within the budget
         jaunt      `jaunt to pi --budget B`, resumed natively
         full       the complete original session, resumed natively (what a lossless converter gives)
  Hidden tests (never shown to any agent) then score each part.

Usage: run.py --work DIR --out results.json [--tasks a,b] [--conds ...] [--reps 2] [--jobs 10] [--budget 4000]
"""
import argparse
import concurrent.futures as cf
import json
import os
import pathlib
import queue
import shutil
import signal
import subprocess
import sys
import threading
import time

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(ROOT / "benchmarks/continuation_eval"))
from tasks import TASKS  # noqa: E402
import run as ceval  # noqa: E402  (render_neutral, pi, SUMMARY_PROMPT)

MODEL = "anthropic/claude-sonnet-5-5"
THINK = "low"
FLAGS = ["-ne", "-ns", "-nc", "-np", "--no-mcp"]
JAUNT = str(ROOT / "target/release/jaunt")
TAKEOVER = ("You are taking over this task from another agent that was stopped partway through. Continue from where "
            "it stopped, finish all remaining work, and run the tests.")
# Python virtualenvs hold absolute paths to the folder they were made in; copying one would make
# tests import the original repo's code. uv recreates them quickly from its cache.
NO_VENV = shutil.ignore_patterns(".venv")
CONDS = ["latest", "user_msgs", "tail", "summary", "jaunt", "full", "full_continue"]


def env_for(repo, extra=None):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("PI_SESSION", "PI_MODEL", "PI_PROVIDER", "JAUNT_", "RELAY_"))}
    env["PWD"] = str(repo)
    env.update(extra or {})
    return env


def log(*a):
    print(time.strftime("%H:%M:%S"), *a, flush=True)


# ------------------------------------------------------------------------------------------ agent runs
def rpc_agent(repo, session_dir, prompts, abort_after_last=None, timeout=1200, logfile=None):
    """Drive Pi in RPC mode through several prompts; optionally abort the last one after N tool calls."""
    session_dir.mkdir(parents=True, exist_ok=True)
    errf = open(logfile or os.devnull, "w")
    p = subprocess.Popen(["pi", "--mode", "rpc", "--session-dir", str(session_dir), "--model", MODEL, "--thinking", THINK,
                          *FLAGS], cwd=repo, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errf,
                         env=env_for(repo), start_new_session=True)
    q = queue.Queue()

    def reader():
        for line in p.stdout:
            q.put(line)
        q.put(None)

    threading.Thread(target=reader, daemon=True).start()

    def send(obj):
        p.stdin.write((json.dumps(obj) + "\n").encode())
        p.stdin.flush()

    stats = []
    for i, prompt in enumerate(prompts):
        send({"id": f"p{i}", "type": "prompt", "message": prompt})
        calls, aborted, t0 = 0, False, time.time()
        last = i == len(prompts) - 1
        while True:
            try:
                line = q.get(timeout=5)
            except queue.Empty:
                if time.time() - t0 > timeout and not aborted:
                    send({"type": "abort"})
                    aborted = True
                continue
            if line is None:
                break
            try:
                rec = json.loads(line)
            except json.JSONDecodeError:
                continue
            t = rec.get("type")
            if t == "agent_start" and last and abort_after_last == 0 and not aborted:
                send({"type": "abort"})  # cut 0: stopped the moment the last request arrived
                aborted = True
            if t == "tool_execution_end":
                calls += 1
                if last and abort_after_last is not None and abort_after_last > 0 and calls >= abort_after_last and not aborted:
                    send({"type": "abort"})
                    aborted = True
            elif t == "agent_settled":
                break
        stats.append({"prompt": i + 1, "tool_calls": calls, "aborted": aborted, "secs": round(time.time() - t0, 1)})
    try:
        p.stdin.close()
        p.wait(timeout=60)
    except Exception:
        os.killpg(p.pid, signal.SIGKILL)
    errf.close()
    files = sorted(session_dir.glob("*.jsonl"), key=lambda f: f.stat().st_mtime)
    return (files[-1] if files else None), stats


def print_agent(repo, args, timeout=1500, logfile=None):
    t0 = time.time()
    with open(logfile or os.devnull, "w") as errf:
        p = subprocess.Popen(["pi", "-p", "--model", MODEL, "--thinking", THINK, *FLAGS, *args], cwd=repo,
                             stdin=subprocess.DEVNULL, stdout=errf, stderr=subprocess.STDOUT, env=env_for(repo),
                             start_new_session=True)
        try:
            p.wait(timeout=timeout)
            code = p.returncode
        except subprocess.TimeoutExpired:
            os.killpg(p.pid, signal.SIGKILL)
            p.wait()
            code = "timeout"
    return code, round(time.time() - t0, 1)


# ------------------------------------------------------------------------------------------ scoring
def run_hidden(task, repo):
    out = {}
    for part in ("part1", "part2", "part3"):
        fname = next(f for f in task["hidden"] if part in f)
        dst = repo / fname
        dst.parent.mkdir(parents=True, exist_ok=True)
        dst.write_text(task["hidden"][fname])
        try:
            p = subprocess.run(task["run_hidden"][part], cwd=repo, capture_output=True, text=True, timeout=900,
                               env=env_for(repo))
            out[part] = p.returncode == 0
        except subprocess.TimeoutExpired:
            out[part] = False
        dst.unlink()
    return out


def session_usage(path, skip_lines=0):
    tokens = cost = calls = turns = 0
    lines = pathlib.Path(path).read_text().splitlines()[skip_lines:]
    for l in lines:
        try:
            e = json.loads(l)
        except json.JSONDecodeError:
            continue
        m = e.get("message") if e.get("type") == "message" else None
        if not m or m.get("role") != "assistant":
            continue
        u = m.get("usage") or {}
        tokens += (u.get("input", 0) or 0) + (u.get("output", 0) or 0) + (u.get("cacheRead", 0) or 0) + (u.get("cacheWrite", 0) or 0)
        cost += ((u.get("cost") or {}).get("total", 0) or 0)
        turns += 1
        calls += sum(1 for c in m.get("content", []) if isinstance(c, dict) and c.get("type") == "toolCall")
    return {"tokens": tokens, "cost_usd": round(cost, 4), "model_turns": turns, "tool_calls": calls}


# ------------------------------------------------------------------------------------------ phases
def phase_a(task, work, base, cut=1):
    d = work / task["name"] / "A"
    if (d / "done.json").exists():
        return json.loads((d / "done.json").read_text())
    shutil.rmtree(d, ignore_errors=True)
    shutil.copytree(base, d / "repo", symlinks=True, ignore=NO_VENV)
    sess, stats = rpc_agent(d / "repo", d / "sessions", task["prompts"], abort_after_last=cut, logfile=d / "pi.log")
    info = {"session": str(sess), "stats": stats, "interrupted": bool(stats and stats[-1]["aborted"])}
    shutil.copytree(d / "repo", d / "snapshot", symlinks=True, ignore=NO_VENV)  # frozen state at the cut
    (d / "done.json").write_text(json.dumps(info, indent=1))
    return info


def phase_ref(task, work, base):
    d = work / task["name"] / "REF"
    if (d / "done.json").exists():
        return json.loads((d / "done.json").read_text())
    shutil.rmtree(d, ignore_errors=True)
    shutil.copytree(base, d / "repo", symlinks=True, ignore=NO_VENV)
    sess, stats = rpc_agent(d / "repo", d / "sessions", task["prompts"], logfile=d / "pi.log")
    info = {"session": str(sess), "stats": stats, "hidden": run_hidden(task, d / "repo"),
            "usage": session_usage(sess) if sess else None}
    (d / "done.json").write_text(json.dumps(info, indent=1))
    return info


def make_summary(task, work, a_info, budget):
    f = work / task["name"] / "ctx_summary.md"
    if not f.exists():
        full = work / task["name"] / "transcript.md"
        full.write_text(ceval.fit_render(ceval.render_neutral(a_info["session"]), ceval.RENDER_CAP))
        # (a_info["session"] is already the path-rewritten copy made in phase_b)
        out, secs = ceval.pi(ceval.STRONG, ceval.SUMMARY_PROMPT.format(words=int(budget * 0.7)), [full])
        f.write_text(out[: budget * 4])
        (work / task["name"] / "summary_secs.txt").write_text(f"{secs:.1f}")
    return f


def phase_b(task, cond, rep, work, a_info, budget):
    d = work / task["name"] / f"B_{cond}_{rep}"
    if (d / "done.json").exists():
        return json.loads((d / "done.json").read_text())
    shutil.rmtree(d, ignore_errors=True)
    repo = d / "repo"
    shutil.copytree(work / task["name"] / "A" / "snapshot", repo, symlinks=True, ignore=NO_VENV)
    p1, p2, p3 = task["prompts"]
    sess_dir = d / "sessions"
    # The stopped session names the original repo by absolute path. A takeover continues in its own
    # copy, as a user would continue in the same folder: point the header's cwd at the copy and make
    # every other mention of the old repo relative, so no agent can wander into another run's files.
    raw = pathlib.Path(a_info["session"]).read_text()
    try:  # the folder the stopped agent really worked in, from the session header
        a_repo = json.loads(raw.splitlines()[0]).get("cwd") or str(work / task["name"] / "A" / "repo")
    except (json.JSONDecodeError, IndexError):
        a_repo = str(work / task["name"] / "A" / "repo")
    raw = raw.replace(f'"cwd":"{a_repo}"', f'"cwd":"{repo}"').replace(f'"cwd": "{a_repo}"', f'"cwd": "{repo}"')
    raw = raw.replace(a_repo + "/", "").replace(a_repo, ".")
    src_session = d / "a_session.jsonl"
    src_session.write_text(raw)
    a_info = dict(a_info, session=str(src_session))
    skip = 0
    ctx_tokens = None
    if cond == "latest":
        args = ["--session-dir", str(sess_dir),
                p3 + "\n\n(You are taking over from another agent that was stopped partway through this request. Its work so far is in the repository.)"]
    elif cond == "user_msgs":
        args = ["--session-dir", str(sess_dir),
                f"These are my messages to the previous agent, in order:\n\n1. {p1}\n\n2. {p2}\n\n3. {p3}\n\n"
                "The previous agent was stopped partway through my last message; its work so far is in the repository. "
                "Continue and finish."]
    elif cond == "tail":
        ctx = d / "ctx_tail.md"
        ctx.write_text(ceval.render_neutral(a_info["session"])[-budget * 4:])
        ctx_tokens = len(ctx.read_text()) // 4
        args = ["--session-dir", str(sess_dir), f"@{ctx}", TAKEOVER]
    elif cond == "summary":
        ctx = make_summary(task, work, a_info, budget)
        ctx_tokens = len(ctx.read_text()) // 4
        args = ["--session-dir", str(sess_dir), f"@{ctx}", TAKEOVER]
    elif cond in ("jaunt", "relay"):
        out = subprocess.run([JAUNT, "to", "pi", "--from", a_info["session"], "--repo", str(repo), "--budget", str(budget),
                              "--json"], capture_output=True, text=True, env=env_for(repo, {"JAUNT_PI_DIR": str(d / "jaunt")}))
        if out.returncode != 0:
            raise RuntimeError(out.stderr)
        j = json.loads(out.stdout)
        sess = j["emit"]["output_path"]
        ctx_tokens = j["compaction"]["compacted_tokens"]
        skip = len(pathlib.Path(sess).read_text().splitlines())
        args = ["--session", sess, TAKEOVER]
    elif cond == "full_continue":
        # same complete session, but the prompt a user resuming their own session would type
        sess = d / "full.jsonl"
        shutil.copy(a_info["session"], sess)
        skip = len(sess.read_text().splitlines())
        args = ["--session", str(sess), "You were stopped partway through my last request. Continue and finish it."]
    elif cond == "full":
        sess = d / "full.jsonl"
        shutil.copy(a_info["session"], sess)
        skip = len(sess.read_text().splitlines())
        args = ["--session", str(sess), TAKEOVER]
    else:
        raise ValueError(cond)
    code, secs = print_agent(repo, args, logfile=d / "pi.log")
    if cond in ("jaunt", "relay", "full", "full_continue"):
        b_sess = args[1]
    else:
        files = sorted(sess_dir.glob("*.jsonl"))
        b_sess = str(files[-1]) if files else None
    usage = session_usage(b_sess, skip) if b_sess else {}
    hidden = run_hidden(task, repo)
    res = {"task": task["name"], "cond": cond, "rep": rep, "exit": code, "secs": secs, "hidden": hidden,
           "all_pass": all(hidden.values()), "parts_passed": sum(hidden.values()), "context_tokens": ctx_tokens, **usage}
    (d / "done.json").write_text(json.dumps(res, indent=1))
    return res


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--work", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--repos", default=str(ROOT / ".agent-notes/tc/repos"))
    ap.add_argument("--tasks", default=",".join(TASKS))
    ap.add_argument("--conds", default=",".join(CONDS))
    ap.add_argument("--reps", type=int, default=2)
    ap.add_argument("--jobs", type=int, default=10)
    ap.add_argument("--budget", type=int, default=4000)
    ap.add_argument("--skip-ref", action="store_true")
    ap.add_argument("--cut", type=int, default=1, help="stop agent A after this many tool calls on message 3")
    args = ap.parse_args()
    work = pathlib.Path(args.work).resolve()
    repos = pathlib.Path(args.repos).resolve()
    names = args.tasks.split(",")
    conds = args.conds.split(",")

    with cf.ThreadPoolExecutor(args.jobs) as ex:
        fa = {n: ex.submit(phase_a, TASKS[n], work, repos / n, args.cut) for n in names}
        fr = {} if args.skip_ref else {n: ex.submit(phase_ref, TASKS[n], work, repos / n) for n in names}
        a_infos = {}
        for n, f in fa.items():
            a_infos[n] = f.result()
            log("A done", n, a_infos[n]["stats"])
        refs = {}
        for n, f in fr.items():
            refs[n] = f.result()
            log("REF done", n, refs[n]["hidden"])

    jobs = [(n, c, r) for r in range(args.reps) for n in names for c in conds]
    results = []
    with cf.ThreadPoolExecutor(args.jobs) as ex:
        futs = {ex.submit(phase_b, TASKS[n], c, r, work, a_infos[n], args.budget): (n, c, r) for n, c, r in jobs}
        for f in cf.as_completed(futs):
            n, c, r = futs[f]
            try:
                res = f.result()
                results.append(res)
                log(f"B {len(results)}/{len(jobs)} {n:12s} {c:9s} rep{r} parts={res['parts_passed']}/3 "
                    f"secs={res['secs']} tokens={res.get('tokens')}")
            except Exception as e:
                log("B ERROR", n, c, r, str(e)[:300])
                results.append({"task": n, "cond": c, "rep": r, "error": str(e)[:300]})

    summary = {"generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "model": MODEL, "thinking": THINK,
               "budget_tokens": args.budget, "reps": args.reps, "cut_after_tool_calls": args.cut, "tasks": names,
               "a_runs": a_infos, "reference_runs": {n: {"hidden": r["hidden"], "usage": r.get("usage")} for n, r in refs.items()},
               "b_runs": results}
    pathlib.Path(args.out).write_text(json.dumps(summary, indent=1) + "\n")
    log("wrote", args.out)


if __name__ == "__main__":
    main()
