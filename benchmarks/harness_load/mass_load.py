#!/usr/bin/env python3
"""Mass load test: many real sessions -> jaunt -> each real harness, under strict API rules.

For every (session, target) pair: jaunt converts the session (default budget) into the target's
native format inside a throwaway HOME; the real CLI resumes it and sends one request to the local
fake model, which checks the request against the structural rules the real APIs enforce (it answers
400 like the real API when a rule is broken). Session text never leaves the machine and only counts
are saved.

A pair passes when jaunt succeeds, the CLI exits 0 with the mock's reply, the request breaks no API
rule, and the session's latest user message reaches the model.

Usage: mass_load.py --sessions list.json --bin-dir DIR --out results.json [--jobs 8] [--budget 12000]
"""
import argparse
import collections
import concurrent.futures as cf
import json
import os
import pathlib
import shutil
import sys
import tempfile
import time

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent
sys.path.insert(0, str(HERE))
import run as R  # noqa: E402

TARGETS = ["claude", "codex", "opencode", "pi"]


def strings_of(v, out):
    """All string values in a JSON body, so escaped quotes in raw JSON don't hide a match."""
    if isinstance(v, str):
        out.append(v)
    elif isinstance(v, dict):
        for x in v.values():
            strings_of(x, out)
    elif isinstance(v, list):
        for x in v:
            strings_of(x, out)
    return out


def norm(s):
    return " ".join(s.split())


def one(sess, target, binary, budget, root):
    job = pathlib.Path(tempfile.mkdtemp(prefix=f"{target}-", dir=root))
    home, repo = job / "home", job / "repo"
    home.mkdir()
    repo.mkdir()
    R.subprocess.run(["git", "init", "-q"], cwd=repo)
    mock = R.Mock(job / "mock")
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JAUNT_", "RELAY_", "PI_", "ANTHROPIC_", "OPENAI_", "CODEX_"))}
    env.update({"HOME": str(home), "TERM": "xterm-256color", "NO_COLOR": "1", "JAUNT_AGY_DIR": str(home / "agy")})
    res = {"session": sess["id"], "kind": sess["kind"], "target": target}
    try:
        R.SETUP[target](home, mock.port, env)
        code, out, err, ms = R.run([str(ROOT / "target/release/jaunt"), "to", target, "--from", sess["path"], "--repo",
                                    str(repo), "--budget", str(budget), "--no-git", "--json"], env, repo, timeout=120)
        if code != 0:
            res.update(stage="jaunt", ok=False, error=err[-300:])
            return res
        j = json.loads(out)
        res["compacted_tokens"] = j["compaction"]["compacted_tokens"]
        emit = j["emit"]
        last = None
        for cmd in R.launch_cmds(target, binary, emit, repo):
            code, so, se, ms = R.run(cmd, env, repo, timeout=180)
            last = (code, so, se)
            if code != 0:
                break
        reqs = R.model_requests(mock.requests())
        viol = sorted({v.split(":", 1)[-1].strip() for r in reqs for v in r.get("violations", [])})
        main = R.main_request(reqs)
        body = json.dumps(main["body"], ensure_ascii=False) if main else ""
        text = norm(" ".join(strings_of(main["body"], []))) if main else ""
        needle = norm(sess.get("latest_user", ""))[:60]
        res.update(stage="harness", exit=last[0], replied=R.REPLY in (last[1] or ""), requests=len(reqs),
                   violations=viol, latest_user_reached=bool(needle) and needle in text,
                   request_tokens=len(body) // 4)
        res["ok"] = last[0] == 0 and res["replied"] and not viol and (res["latest_user_reached"] or not needle)
        if not res["ok"]:
            res["stderr_tail"] = (last[2] or "")[-300:]
    except Exception as e:
        res.update(ok=False, stage="exception", error=str(e)[:300])
    finally:
        mock.stop()
        shutil.rmtree(job, ignore_errors=True)
    return res


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--sessions", required=True)
    ap.add_argument("--bin-dir", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--jobs", type=int, default=8)
    ap.add_argument("--budget", type=int, default=12000)
    ap.add_argument("--targets", default=",".join(TARGETS))
    args = ap.parse_args()
    sessions = json.load(open(args.sessions))
    root = pathlib.Path(tempfile.mkdtemp(prefix="jaunt-mass-")).resolve()
    bins = {t: R.which(t, args.bin_dir) for t in TARGETS}
    jobs = [(s, t) for s in sessions for t in args.targets.split(",")]
    results = []
    t0 = time.time()
    with cf.ThreadPoolExecutor(args.jobs) as ex:
        futs = [ex.submit(one, s, t, bins[t], args.budget, root) for s, t in jobs]
        for f in cf.as_completed(futs):
            results.append(f.result())
            if len(results) % 40 == 0:
                print(f"{len(results)}/{len(jobs)} done, {sum(r['ok'] for r in results)} ok", flush=True)
    by_target = {}
    for t in args.targets.split(","):
        rs = [r for r in results if r["target"] == t]
        fails = [r for r in rs if not r["ok"]]
        by_target[t] = {
            "pairs": len(rs), "ok": len(rs) - len(fails),
            "violations": dict(collections.Counter(v for r in rs for v in r.get("violations", []))),
            "failure_stages": dict(collections.Counter(r.get("stage") for r in fails)),
            "latest_user_reached": sum(1 for r in rs if r.get("latest_user_reached")),
            "median_request_tokens": sorted(r.get("request_tokens", 0) for r in rs)[len(rs) // 2] if rs else 0,
        }
    summary = {"generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "budget_tokens": args.budget,
               "sessions": len(sessions), "by_kind": dict(collections.Counter(s["kind"] for s in sessions)),
               "harness_versions": {t: R.version_of(bins[t]) for t in TARGETS}, "seconds": round(time.time() - t0),
               "by_target": by_target,
               "failures": [{k: v for k, v in r.items() if k != "session"} | {"session": r["session"]}
                            for r in results if not r["ok"]][:60]}
    pathlib.Path(args.out).write_text(json.dumps(summary, indent=1) + "\n")
    shutil.rmtree(root, ignore_errors=True)
    print(json.dumps({t: {k: v for k, v in b.items() if k != "violations"} | {"violations": b["violations"]}
                      for t, b in by_target.items()}, indent=1))


if __name__ == "__main__":
    main()
