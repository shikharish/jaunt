#!/usr/bin/env python3
"""Source-direction check: can jaunt read sessions that the REAL harnesses wrote?

Each real CLI runs one turn against the local fake model (mock_llm.py), which answers with one
shell tool call (echo mock-tool-output) and then a final reply. The harness executes the tool and
saves its own native session file. jaunt then parses that file; we check it recovered the user
prompt, the tool call's command, the tool output, and the final assistant reply.

Usage: source_parse.py [--bin-dir DIR] [--out results.json]
"""
import argparse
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

PROMPT = "Please run the marker command. MOCK_TOOL_CALL"
CHECKS = {"user prompt": "Please run the marker command", "tool command": "echo mock-tool-output",
          "tool output": "mock-tool-output", "final reply": R.REPLY}


def find_session(home, target, repo, bin_path, env):
    if target == "claude":
        files = list((home / ".claude/projects").rglob("*.jsonl"))
    elif target == "codex":
        files = list((home / ".codex/sessions").rglob("*.jsonl"))
    elif target == "pi":
        files = list((home / ".pi/agent/sessions").rglob("*.jsonl"))
    elif target == "opencode":
        # OpenCode 1.x keeps sessions in SQLite; `opencode export` is its supported way out.
        code, out, err, _ = R.run([bin_path, "session", "list", "--format", "json"], env, repo, timeout=60)
        sid = json.loads(out)[0]["id"]
        code, out, err, _ = R.run([bin_path, "export", sid], env, repo, timeout=60)
        p = home / "opencode-export.json"
        p.write_text(out[out.index("{"):])
        files = [p]
    return max(files, key=lambda p: p.stat().st_mtime) if files else None


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin-dir", default=os.environ.get("JAUNT_HARNESS_BIN_DIR") or os.environ.get("RELAY_HARNESS_BIN_DIR"))
    ap.add_argument("--jaunt", "--relay", dest="jaunt", default=str(ROOT / "target/release/jaunt"))
    ap.add_argument("--out")
    args = ap.parse_args()
    root = pathlib.Path(tempfile.mkdtemp(prefix="jaunt-src-")).resolve()
    repo = root / "repo"
    R.scenario.make_repo(repo)
    results = []
    for target in ("claude", "codex", "opencode", "pi"):
        binary = R.which(target, args.bin_dir)
        home = root / f"home-{target}"
        home.mkdir()
        mock = R.Mock(root / f"mock-{target}")
        env = {k: v for k, v in os.environ.items() if not k.startswith(("JAUNT_", "RELAY_", "PI_", "ANTHROPIC_", "CODEX_"))}
        env.update({"HOME": str(home), "TERM": "xterm-256color", "NO_COLOR": "1"})
        R.SETUP[target](home, mock.port, env)
        res = {"target": target, "harness_version": R.version_of(binary)}
        try:
            if target == "claude":
                env["MOCK_TOOL_NAME"] = "Bash"
                cmd = [binary, "-p", PROMPT, "--model", "sonnet", "--allowedTools", "Bash"]
            elif target == "codex":
                env["MOCK_TOOL_NAME"] = "exec_command"
                env["MOCK_TOOL_ARGS"] = json.dumps({"cmd": "echo mock-tool-output"})
                cmd = [binary, "exec", "--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox", PROMPT]
            elif target == "opencode":
                env["MOCK_TOOL_NAME"] = "bash"
                cmd = [binary, "run", "--auto", PROMPT]
            else:
                env["MOCK_TOOL_NAME"] = "bash"
                cmd = [binary, "-p", PROMPT, *R.PI_FLAGS]
            # the mock reads MOCK_TOOL_NAME from its own env: restart it with the harness env
            mock.stop()
            mock = R.Mock.__new__(R.Mock)
            mock.port = R.free_port()
            mock.log_dir = root / f"mock-{target}"
            import subprocess
            mock.proc = subprocess.Popen([sys.executable, str(HERE / "mock_llm.py"), str(mock.port), str(mock.log_dir), R.REPLY],
                                         env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            time.sleep(0.6)
            R.SETUP[target](home, mock.port, env)
            code, out, err, ms = R.run(cmd, env, repo, timeout=120)
            res["harness_exit"] = code
            res["harness_reply_ok"] = R.REPLY in out
            sess = find_session(home, target, repo, binary, env)
            res["native_file"] = sess.name if sess else None
            code, out, err, _ = R.run([args.jaunt, "to", "json", "--from", str(sess), "--budget", "100000",
                                       "--no-git", "--out", str(root / f"{target}.bundle.json"), "--json"],
                                      env, repo, timeout=60)
            if code != 0:
                raise RuntimeError(f"jaunt failed: {err[-400:]}")
            bundle = (root / f"{target}.bundle.json").read_text()
            raw_bundle = json.loads(bundle)
            res["parsed_turns"] = len(raw_bundle.get("turns", []))
            outputs = " ".join(r.get("content", "") for t in raw_bundle.get("turns", []) for r in t.get("tool_results", []))
            res["checks"] = {k: (v in outputs if k == "tool output" else v in bundle) for k, v in CHECKS.items()}
            res["pass"] = res["harness_reply_ok"] and all(res["checks"].values())
            if not res["pass"]:
                res["stderr_tail"] = err[-300:]
        except Exception as e:
            res["pass"] = False
            res["error"] = str(e)[:400]
        finally:
            mock.stop()
        results.append(res)
        print(f"[{'PASS' if res['pass'] else 'FAIL'}] {target:9s} {res.get('checks', '')} {res.get('error', '')}", flush=True)
    if args.out:
        pathlib.Path(args.out).write_text(json.dumps({"generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                                                      "results": results}, indent=2) + "\n")
    if not os.environ.get("KEEP"):
        shutil.rmtree(root, ignore_errors=True)
    else:
        print("kept", root)


if __name__ == "__main__":
    main()
