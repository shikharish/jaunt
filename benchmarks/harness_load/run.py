#!/usr/bin/env python3
"""Real-harness load test for jaunt.

For each target harness:
  1. jaunt compacts the scenario session and writes it into that harness's native store
     (inside a throwaway HOME, so nothing touches your real sessions).
  2. The REAL harness CLI resumes that session headlessly and asks one question,
     pointed at a local fake model server (mock_llm.py) instead of a real model.
  3. We check (a) the harness loaded the session and finished the turn, and
     (b) every critical fact reached the request the harness sent to the model.

Pi is additionally opened in its interactive TUI inside a pseudo-terminal to catch render crashes.

Usage: run.py [--jaunt PATH] [--bin-dir DIR] [--only claude,codex,...] [--out results.json]
"""
import argparse
import json
import os
import pathlib
import platform
import pty
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent.parent
sys.path.insert(0, str(HERE))
import scenario  # noqa: E402

REPLY = "JAUNT_MOCK_REPLY_OK"
QUESTION = "What exact compiler error are we fixing, in which file, and what is the next step?"
BUDGET = 8000


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def which(name, bin_dir):
    if bin_dir and (pathlib.Path(bin_dir) / name).exists():
        return str((pathlib.Path(bin_dir) / name).absolute())
    return shutil.which(name)


def version_of(binary):
    try:
        out = subprocess.run([binary, "--version"], capture_output=True, text=True, timeout=30)
        return (out.stdout or out.stderr).strip().splitlines()[0]
    except Exception as e:  # pragma: no cover
        return f"unknown ({e})"


class Mock:
    def __init__(self, log_dir):
        self.port = free_port()
        self.log_dir = pathlib.Path(log_dir)
        self.proc = subprocess.Popen([sys.executable, str(HERE / "mock_llm.py"), str(self.port), str(log_dir), REPLY],
                                     stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=0.1).close()
                return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError("mock server did not start")

    def requests(self):
        out = []
        for p in sorted(self.log_dir.glob("*.json")):
            out.append(json.loads(p.read_text()))
        return out

    def stop(self):
        self.proc.terminate()
        self.proc.wait(timeout=5)


def model_requests(reqs):
    return [r for r in reqs if r["kind"] in ("anthropic", "responses", "chat")]


def main_request(reqs):
    """The request that carries the resumed conversation is the largest one."""
    mr = model_requests(reqs)
    return max(mr, key=lambda r: len(json.dumps(r["body"]))) if mr else None


def check_facts(body_text):
    return {label: (needle in body_text) for label, needle in scenario.FACTS}


def run(cmd, env, cwd, timeout=120, stdin=subprocess.DEVNULL):
    """Run a command in its own process group so a timeout kills every child it spawned."""
    t0 = time.perf_counter()
    env = dict(env, PWD=str(cwd))  # some CLIs (OpenCode) trust $PWD over the real cwd
    p = subprocess.Popen(cmd, env=env, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, stdin=stdin,
                         text=True, start_new_session=True)
    try:
        so, se = p.communicate(timeout=timeout)
        return p.returncode, so, se, (time.perf_counter() - t0) * 1000
    except subprocess.TimeoutExpired:
        try:
            os.killpg(p.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        try:
            so, se = p.communicate(timeout=5)
        except subprocess.TimeoutExpired:
            so, se = "", ""
        return -999, so or "", f"TIMEOUT after {timeout}s\n{se or ''}", (time.perf_counter() - t0) * 1000


def jaunt_to(jaunt, target, session, repo, env):
    code, out, err, ms = run([jaunt, "to", target, "--from", str(session), "--repo", str(repo),
                              "--budget", str(BUDGET), "--json"], env, repo, timeout=60)
    if code != 0:
        raise RuntimeError(f"jaunt to {target} failed: {err}\n{out}")
    return json.loads(out)


def tui_smoke(cmd, env, cwd, seconds=6.0, cols=120, rows=40):
    """Open an interactive TUI on a pseudo-terminal, let it render, then kill its whole process group."""
    import fcntl
    import struct
    import termios
    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    p = subprocess.Popen(cmd, env=dict(env, PWD=str(cwd)), cwd=cwd, stdin=slave, stdout=slave, stderr=slave,
                         start_new_session=True, close_fds=True)
    os.close(slave)
    buf = b""
    deadline = time.time() + seconds
    while time.time() < deadline and p.poll() is None:
        r, _, _ = select.select([master], [], [], 0.2)
        if r:
            try:
                buf += os.read(master, 65536)
            except OSError:
                break
    exited = p.poll()
    if exited is None:
        try:
            os.killpg(p.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        try:
            p.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
    os.close(master)
    text = buf.decode("utf-8", "replace")
    crashed = any(m in text for m in ("uncaughtException", "TypeError:", "ReferenceError:", "panicked at"))
    return {"still_running_after_s": seconds if exited is None else None, "exit_code": exited,
            "crash_marker_found": crashed, "screen_bytes": len(buf)}


# ---------------------------------------------------------------- per-harness setup
def setup_claude(home, port, env):
    env["ANTHROPIC_BASE_URL"] = f"http://127.0.0.1:{port}"
    env["ANTHROPIC_API_KEY"] = "sk-ant-mock-jaunt-load-test"
    env["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"] = "1"
    env["DISABLE_AUTOUPDATER"] = "1"
    env["DISABLE_TELEMETRY"] = "1"
    env["JAUNT_CLAUDE_DIR"] = str(home / ".claude/projects")


def setup_codex(home, port, env):
    cdir = home / ".codex"
    cdir.mkdir(parents=True, exist_ok=True)
    (cdir / "config.toml").write_text(
        'model = "mock-model"\nmodel_provider = "mock"\n\n[model_providers.mock]\nname = "Mock"\n'
        f'base_url = "http://127.0.0.1:{port}/v1"\nwire_api = "responses"\nenv_key = "MOCK_API_KEY"\n')
    env["MOCK_API_KEY"] = "mock"
    env["CODEX_HOME"] = str(cdir)
    env["JAUNT_CODEX_DIR"] = str(cdir / "sessions")


def setup_opencode(home, port, env):
    cfg = home / ".config/opencode"
    cfg.mkdir(parents=True, exist_ok=True)
    (cfg / "opencode.json").write_text(json.dumps({
        "$schema": "https://opencode.ai/config.json",
        "provider": {"anthropic": {"options": {"baseURL": f"http://127.0.0.1:{port}/v1", "apiKey": "mock"}}},
        "model": "anthropic/claude-sonnet-5-5", "autoupdate": False, "share": "disabled"}))
    env["XDG_CONFIG_HOME"] = str(home / ".config")
    env["XDG_DATA_HOME"] = str(home / ".local/share")
    env["XDG_STATE_HOME"] = str(home / ".local/state")
    env["XDG_CACHE_HOME"] = str(home / ".cache")
    env["JAUNT_OPENCODE_DIR"] = str(home / ".local/share/opencode/storage")


def setup_pi(home, port, env):
    adir = home / ".pi/agent"
    adir.mkdir(parents=True, exist_ok=True)
    (adir / "models.json").write_text(json.dumps({"providers": {"mock": {
        "baseUrl": f"http://127.0.0.1:{port}", "api": "anthropic-messages", "apiKey": "mock",
        "models": [{"id": "mock-model", "name": "Mock", "reasoning": False, "input": ["text"],
                    "contextWindow": 200000, "maxTokens": 8192,
                    "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0}}]}}}))
    env["PI_CODING_AGENT_DIR"] = str(adir)
    env["JAUNT_PI_DIR"] = str(adir / "sessions")


PI_FLAGS = ["--provider", "mock", "--model", "mock-model", "--offline", "-ne", "-ns", "-nc", "-np", "--no-mcp", "-na"]


def launch_cmds(target, binary, emit, repo):
    sid = emit["session_id"]
    if target == "claude":
        return [[binary, "-p", QUESTION, "--resume", sid, "--model", "sonnet"]]
    if target == "codex":
        return [[binary, "exec", "resume", sid, QUESTION]]
    if target == "opencode":
        return [[binary, "import", emit["output_path"]],
                [binary, "run", "-s", sid, QUESTION]]
    if target == "pi":
        return [[binary, "--session", emit["output_path"], "-p", QUESTION, *PI_FLAGS]]
    raise ValueError(target)


SETUP = {"claude": setup_claude, "codex": setup_codex, "opencode": setup_opencode, "pi": setup_pi}


def test_target(target, binary, jaunt, root, session, repo):
    home = root / f"home-{target}"
    home.mkdir()
    mock = Mock(root / f"mock-{target}")
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JAUNT_", "RELAY_", "PI_", "ANTHROPIC_", "OPENAI_", "CODEX_"))}
    env.update({"HOME": str(home), "TERM": "xterm-256color", "NO_COLOR": "1"})
    for k in ("JAUNT_AGY_DIR",):
        env[k] = str(home / "agy-brain")
    res = {"target": target, "harness_binary": pathlib.Path(binary).name, "harness_version": version_of(binary)}
    try:
        SETUP[target](home, mock.port, env)
        out = jaunt_to(jaunt, target, session, repo, env)
        emit = out["emit"]
        res["jaunt_ms"] = out["elapsed_ms"]
        res["compaction"] = {k: out["compaction"][k] for k in ("original_tokens", "compacted_tokens", "reduction_pct")}
        res["written"] = emit["output_path"].replace(str(home), "$HOME")
        res["resume_command"] = emit["resume_command"].replace(str(home), "$HOME")
        steps = []
        for cmd in launch_cmds(target, binary, emit, repo):
            code, so, se, ms = run(cmd, env, repo)
            steps.append({"cmd": " ".join(pathlib.Path(c).name if i == 0 else c for i, c in enumerate(cmd))
                          .replace(str(home), "$HOME"),
                          "exit": code, "ms": round(ms), "stdout_tail": so[-600:], "stderr_tail": se[-1200:]})
            if code != 0:
                break
        res["steps"] = steps
        last = steps[-1]
        reqs = mock.requests()
        mr = main_request(reqs)
        res["model_requests"] = len(model_requests(reqs))
        res["loaded_and_replied"] = last["exit"] == 0 and REPLY in last["stdout_tail"]
        if mr:
            text = json.dumps(mr["body"], ensure_ascii=False)
            facts = check_facts(text)
            res["main_request_kind"] = mr["kind"]
            res["main_request_bytes"] = len(text)
            res["facts_reached_model"] = facts
            res["facts_score"] = f"{sum(facts.values())}/{len(facts)}"
        else:
            res["facts_score"] = f"0/{len(scenario.FACTS)}"
        if target == "pi":
            res["tui"] = tui_smoke([binary, "--session", emit["output_path"], *PI_FLAGS], env, repo)
        ok = res["loaded_and_replied"] and res["facts_score"].split("/")[0] == res["facts_score"].split("/")[1]
        if "tui" in res:
            ok = ok and not res["tui"]["crash_marker_found"]
        res["pass"] = bool(ok)
    except Exception as e:  # report, don't hide
        res["pass"] = False
        res["error"] = str(e)
    finally:
        mock.stop()
    return res


def agy_check(jaunt, root, session, repo):
    """Antigravity stores conversations as protobuf inside SQLite; jaunt cannot write those.
    We check the honest path instead: the emitted handoff file exists, carries every fact,
    and the printed resume command does not claim a native resume that would fail."""
    home = root / "home-agy"
    home.mkdir()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JAUNT_", "RELAY_"))}
    env["JAUNT_AGY_DIR"] = str(home / "brain")
    res = {"target": "agy", "mode": "handoff prompt (no native resume)"}
    try:
        out = jaunt_to(jaunt, "agy", session, repo, env)
        emit = out["emit"]
        res["resume_command"] = emit["resume_command"].replace(str(home), "$HOME")
        handoff = pathlib.Path(emit.get("handoff_path") or "")
        if not handoff.is_file():
            cands = list(pathlib.Path(emit["output_path"]).parent.rglob("*.md")) + \
                list(pathlib.Path(emit["output_path"]).parent.parent.rglob("*.md"))
            handoff = cands[0] if cands else handoff
        text = handoff.read_text() if handoff.is_file() else ""
        facts = check_facts(text)
        res["facts_in_handoff"] = facts
        res["facts_score"] = f"{sum(facts.values())}/{len(facts)}"
        res["claims_native_resume"] = "--resume" in emit["resume_command"] or "--conversation" in emit["resume_command"]
        res["pass"] = all(facts.values()) and not res["claims_native_resume"]
    except Exception as e:
        res["pass"] = False
        res["error"] = str(e)
    return res


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--jaunt", "--relay", dest="jaunt", default=str(ROOT / "target/release/jaunt"))
    ap.add_argument("--bin-dir", default=os.environ.get("JAUNT_HARNESS_BIN_DIR") or os.environ.get("RELAY_HARNESS_BIN_DIR"))
    ap.add_argument("--only", default="claude,codex,opencode,pi,agy")
    ap.add_argument("--out", default=None)
    ap.add_argument("--keep", action="store_true")
    args = ap.parse_args()

    root = pathlib.Path(tempfile.mkdtemp(prefix="jaunt-load-")).resolve()
    repo = root / "hyper-router"
    session = root / "claude-session.jsonl"
    scenario.make_repo(repo)
    scenario.make_claude_session(repo, session)

    results = []
    for target in args.only.split(","):
        if target == "agy":
            r = agy_check(args.jaunt, root, session, repo)
        else:
            binary = which({"claude": "claude", "codex": "codex", "opencode": "opencode", "pi": "pi"}[target],
                           args.bin_dir)
            if not binary:
                r = {"target": target, "pass": False, "error": "harness binary not found"}
            else:
                r = test_target(target, binary, args.jaunt, root, session, repo)
        results.append(r)
        status = "PASS" if r.get("pass") else "FAIL"
        print(f"[{status}] {target:9s} loaded={r.get('loaded_and_replied', '-')} facts={r.get('facts_score', '-')} "
              f"{r.get('harness_version', r.get('mode', ''))} {r.get('error', '')}", flush=True)

    summary = {
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "machine": f"{platform.system().lower()}-{platform.machine()}",
        "budget_tokens": BUDGET,
        "facts_checked": [label for label, _ in scenario.FACTS],
        "passed": sum(1 for r in results if r.get("pass")),
        "total": len(results),
        "results": results,
    }
    if args.out:
        pathlib.Path(args.out).write_text(json.dumps(summary, indent=2) + "\n")
    if not args.keep:
        shutil.rmtree(root, ignore_errors=True)
    else:
        print(f"kept {root}")
    sys.exit(0 if summary["passed"] == summary["total"] else 1)


if __name__ == "__main__":
    main()
