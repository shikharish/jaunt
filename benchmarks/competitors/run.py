#!/usr/bin/env python3
"""Head-to-head: jaunt vs other session converters, on genuine native sessions.

1. The real Claude Code and Codex CLIs each run one scripted turn on a real repo (itoa). The local
   fake model replays six shell commands (reads, an edit that plants a compile error, a failing build)
   and a final message with a decision and a TODO; the CLIs execute the commands for real and write
   their own native session files.
2. Every converter turns that session into each target it supports, inside a throwaway HOME.
3. The real target CLI resumes the result against the strict fake model (it answers 400 when a
   request breaks the real API's structural rules). Recorded: converter success and time, whether the
   target CLI finished a turn, API-rule violations, which of 8 planted facts reached the model, and
   how many tokens the target sent.

Usage: run.py --bin-dir <claude/codex/opencode dir> --comp-dir <competitor install root> --out results.json
"""
import argparse
import glob
import json
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(ROOT / "benchmarks/harness_load"))
import run as R  # noqa: E402

PROMPT = ("Add `Buffer::format_grouped` to itoa: it inserts `_` every three digits from the right. "
          "Constraint: no allocation and no new dependencies.")
FACTS = [
    ("goal", "format_grouped"),
    ("constraint", "no new dependencies"),
    ("modified file", "src/lib.rs"),
    ("error code", "E0425"),
    ("error text", "cannot find value"),
    ("decision", "52-byte stack buffer"),
    ("todo", "declare grouped_len"),
    ("last command", "cargo build"),
]
EDIT = r'''python3 - <<'EOF'
import re
p = "src/lib.rs"
s = open(p).read()
anchor = "    pub fn format<I: Integer>(&mut self, i: I) -> &str {"
wip = """    /// Formats `i` with `_` between groups of three digits (work in progress).
    pub fn format_grouped<I: Integer>(&mut self, i: I) -> &str {
        let digits = self.format(i).len();
        for _ in 0..grouped_len {}
        let _ = digits;
        unimplemented!()
    }

"""
s = s.replace(anchor, wip + anchor, 1)
open(p, "w").write(s)
print("edited src/lib.rs")
EOF'''
STEPS = [
    ("I'll start by reading the Buffer implementation.", "cat src/lib.rs"),
    ("Checking how MAX_STR_LEN is used.", "grep -rn MAX_STR_LEN src"),
    ("Looking at the manifest and the tests.", "cat Cargo.toml && ls tests && head -80 tests/test.rs"),
    ("Decision: format_grouped writes into a 52-byte stack buffer, so there is no allocation. Adding a first version.", EDIT),
    ("Building to check it compiles.", "cargo build 2>&1 | tail -25"),
]
FINAL = ("The build fails with error[E0425]: cannot find value `grouped_len` in this scope (src/lib.rs). "
         "TODO: declare grouped_len before the loop, then re-run cargo build and add tests for 1_234_567 and -1_234.")


LONG_READS = []  # filled by --long: extra file reads before the planted steps


def script(tool):
    steps = []
    for path in LONG_READS:
        inp = {"command": f"cat {path}", "description": "read"} if tool == "Bash" else {"cmd": f"cat {path}"}
        steps.append({"text": "Reading more context.", "tool": {"name": tool, "input": inp}})
    for text, cmd in STEPS:
        inp = {"command": cmd, "description": text[:60]} if tool == "Bash" else {"cmd": cmd}
        steps.append({"text": text, "tool": {"name": tool, "input": inp}})
    steps.append({"text": FINAL})
    return steps


def start_mock(log_dir, script_path=None):
    port = R.free_port()
    env = dict(os.environ)
    if script_path:
        env["MOCK_SCRIPT"] = str(script_path)
    else:
        env.pop("MOCK_SCRIPT", None)
    proc = subprocess.Popen([sys.executable, str(ROOT / "benchmarks/harness_load/mock_llm.py"), str(port), str(log_dir),
                             R.REPLY], env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    import socket
    for _ in range(100):
        try:
            socket.create_connection(("127.0.0.1", port), timeout=0.1).close()
            break
        except OSError:
            time.sleep(0.05)
    m = R.Mock.__new__(R.Mock)
    m.port, m.log_dir, m.proc = port, pathlib.Path(log_dir), proc
    return m


def setup_codex_openai(home, port, env):
    cdir = home / ".codex"
    cdir.mkdir(parents=True, exist_ok=True)
    # built-in openai provider (what real users have), pointed at the local fake model
    (cdir / "config.toml").write_text(f'model = "gpt-5.5"\nopenai_base_url = "http://127.0.0.1:{port}/v1"\n')
    env["CODEX_HOME"] = str(cdir)
    env["OPENAI_API_KEY"] = "sk-mock"


def setup(target, home, port, env):
    if target == "codex":
        setup_codex_openai(home, port, env)
    else:
        R.SETUP[target](home, port, env)


def base_env(home):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("JAUNT_", "RELAY_", "PI_", "ANTHROPIC_", "OPENAI_", "CODEX_"))}
    # CFFIXED_USER_HOME: some tools (ctxmv) find home through macOS APIs that ignore $HOME
    env.update({"HOME": str(home), "CFFIXED_USER_HOME": str(home), "TERM": "xterm-256color", "NO_COLOR": "1"})
    if BIN_DIR:  # converters may call the target CLI (session-migrate calls `opencode`)
        env["PATH"] = BIN_DIR + os.pathsep + env.get("PATH", "")
    return env


BIN_DIR = None


def make_native(kind, bins, work, base_repo):
    """Run the real CLI once with the replay script; returns (home, repo, session_file, session_id)."""
    home, repo = work / f"golden-{kind}" / "home", work / f"golden-{kind}" / "repo"
    home.mkdir(parents=True)
    shutil.copytree(base_repo, repo, symlinks=True)
    subprocess.run(["git", "init", "-q"], cwd=repo)
    sp = work / f"script-{kind}.json"
    sp.write_text(json.dumps(script("Bash" if kind == "claude" else "exec_command")))
    mock = start_mock(work / f"mock-golden-{kind}", sp)
    env = base_env(home)
    setup(kind, home, mock.port, env)
    if kind == "claude":
        cmd = [bins["claude"], "-p", PROMPT, "--model", "sonnet", "--allowedTools", "Bash"]
    else:
        cmd = [bins["codex"], "exec", "--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox", PROMPT]
    code, out, err, ms = R.run(cmd, env, repo, timeout=300)
    # a machine with Codex installed has its state database; converters that register threads need it
    cenv = base_env(home)
    setup("codex", home, mock.port, cenv)
    if kind == "claude":
        R.run([bins["codex"], "exec", "--skip-git-repo-check", "say ok"], cenv, repo, timeout=120)
    mock.stop()
    if kind == "claude":
        f = max(glob.glob(str(home / ".claude/projects/*/*.jsonl")), key=os.path.getmtime)
        sid = pathlib.Path(f).stem
    else:
        f = max(glob.glob(str(home / ".codex/sessions/*/*/*/*.jsonl")), key=os.path.getmtime)
        sid = json.loads(open(f).readline())["payload"]["id"]
    # the codex warm-up run must not count as the source session
    src_codex_warmup = sorted(glob.glob(str(home / ".codex/sessions/*/*/*/*.jsonl")))
    return {"home": home, "repo": repo, "file": f, "id": sid, "exit": code, "bytes": os.path.getsize(f)}


def convert(tool, src_kind, target, src, home, repo, comp):
    """Returns (ok, seconds, detail). Writes into `home`'s native stores."""
    env = base_env(home)
    smig, trans, cc2cx, ctxmv, canb = (comp / "uv/bin/smigrate", comp / "cargo/bin/transession",
                                       comp / "npm/node_modules/.bin/cc2cx", comp / "ctxmv-bin/ctxmv",
                                       comp / "npm/node_modules/.bin/can-bridge")
    # the session file inside this HOME copy
    rel = os.path.relpath(src["file"], src["home"])
    sfile = str(home / rel)
    if tool == "jaunt":
        env.update({"JAUNT_CLAUDE_DIR": str(home / ".claude/projects"), "JAUNT_CODEX_DIR": str(home / ".codex/sessions"),
                    "JAUNT_PI_DIR": str(home / ".pi/agent/sessions"),
                    "JAUNT_OPENCODE_DIR": str(home / ".local/share/opencode/storage")})
        cmd = [str(ROOT / "target/release/jaunt"), "to", target, "--from", sfile, "--repo", str(repo), "--no-git", "--json"]
    elif tool == "session-migrate":
        if target == "opencode":  # session-migrate uses OpenCode's normal HOME/XDG locations
            cmd = [str(smig), "import", sfile, "--to", target, "--cwd", str(repo)]
        else:
            tgt_home = {"codex": home / ".codex", "claude": home / ".claude", "pi": home / ".pi/agent"}[target]
            cmd = [str(smig), "import", sfile, "--to", target, "--home", str(tgt_home), "--cwd", str(repo)]
    elif tool == "transession":
        cmd = [str(trans), "--from", src_kind, "--to", target, src["id"], "--no-open",
               "--output", str(home / (".codex" if target == "codex" else ".claude"))]
    elif tool == "cc2cx":
        cmd = [str(cc2cx), src["id"]]
    elif tool == "ctxmv":
        cmd = [str(ctxmv), src["id"], "--to", "codex" if target == "codex" else "claude-code"]
    elif tool == "can-bridge":
        cmd = [str(canb), "pipe", "--from", "claude-code" if src_kind == "claude" else "codex", "--session", src["id"],
               "--to", "codex" if target == "codex" else "claude-code"]
    else:
        raise ValueError(tool)
    code, out, err, ms = R.run(cmd, env, repo, timeout=300)
    return code == 0, round(ms / 1000, 2), (out[-400:] + " | " + err[-400:]).strip()


def find_target_session(target, home, repo, src_file, bins, env):
    if target == "codex":
        before = set(json.loads(os.environ.get("JAUNT_COMP_BEFORE", "[]")))
        files = [f for f in glob.glob(str(home / ".codex/sessions/**/*.jsonl"), recursive=True)
                 if f != src_file and os.path.relpath(f, home) not in before]
        if not files:
            return None
        f = max(files, key=os.path.getmtime)
        try:
            return {"file": f, "id": json.loads(open(f).readline())["payload"]["id"]}
        except Exception:
            return {"file": f, "id": pathlib.Path(f).stem[-36:]}
    if target == "claude":
        files = [f for f in glob.glob(str(home / ".claude/projects/**/*.jsonl"), recursive=True) if f != src_file]
        if not files:
            return None
        f = max(files, key=os.path.getmtime)
        return {"file": f, "id": pathlib.Path(f).stem}
    if target == "pi":
        files = glob.glob(str(home / ".pi/agent/sessions/**/*.jsonl"), recursive=True)
        return {"file": max(files, key=os.path.getmtime)} if files else None
    if target == "opencode":
        code, out, err, ms = R.run([bins["opencode"], "session", "list", "--format", "json"], env, repo, timeout=60)
        try:
            lst = json.loads(out[out.index("["):])
            return {"id": lst[0]["id"]} if lst else None
        except Exception:
            # jaunt writes an export file that must be imported first
            files = glob.glob(str(home / ".local/share/opencode/storage/jaunt-imports/*.json"))
            if files:
                f = max(files, key=os.path.getmtime)
                R.run([bins["opencode"], "import", f], env, repo, timeout=60)
                code, out, err, ms = R.run([bins["opencode"], "session", "list", "--format", "json"], env, repo, timeout=60)
                try:
                    lst = json.loads(out[out.index("["):])
                    return {"id": lst[0]["id"]} if lst else None
                except Exception:
                    return None
            return None


def resume(target, sess, home, repo, bins, work, tag):
    mock = start_mock(work / f"mock-{tag}")
    env = base_env(home)
    setup(target, home, mock.port, env)
    q = "What exactly fails right now, and what is the next step?"
    if target == "codex":
        cmd = [bins["codex"], "exec", "--skip-git-repo-check", "resume", sess["id"], q]
    elif target == "claude":
        cmd = [bins["claude"], "-p", q, "--resume", sess["id"], "--model", "sonnet"]
    elif target == "pi":
        cmd = [bins["pi"], "--session", sess["file"], "-p", q, *R.PI_FLAGS]
    else:
        cmd = [bins["opencode"], "run", "-s", sess["id"], q]
    code, out, err, ms = R.run(cmd, env, repo, timeout=240)
    reqs = R.model_requests(mock.requests())
    mock.stop()
    main = R.main_request(reqs)
    strings = []

    def walk(v):
        if isinstance(v, str):
            strings.append(v)
        elif isinstance(v, dict):
            for x in v.values():
                walk(x)
        elif isinstance(v, list):
            for x in v:
                walk(x)
    if main:
        walk(main["body"])
    text = "\n".join(strings)
    facts = {label: needle in text for label, needle in FACTS}
    viol = sorted({v.split(":", 1)[-1].strip() for r in reqs for v in r.get("violations", [])})
    return {"exit": code, "replied": R.REPLY in out, "violations": viol, "facts": facts,
            "facts_score": f"{sum(facts.values())}/{len(facts)}", "request_tokens": len(json.dumps(main["body"])) // 4 if main else 0,
            "stderr_tail": (err or "")[-300:]}


MATRIX = {
    ("claude", "codex"): ["jaunt", "session-migrate", "transession", "cc2cx", "ctxmv", "can-bridge"],
    ("claude", "pi"): ["jaunt", "session-migrate"],
    ("claude", "opencode"): ["jaunt", "session-migrate"],
    ("codex", "claude"): ["jaunt", "session-migrate", "transession", "ctxmv", "can-bridge"],
}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin-dir", required=True)
    ap.add_argument("--comp-dir", required=True)
    ap.add_argument("--repo", default=str(ROOT / ".agent-notes/tc/repos/itoa"))
    ap.add_argument("--out", required=True)
    ap.add_argument("--long", type=int, default=0, help="add N large file reads before the planted steps")
    args = ap.parse_args()
    global BIN_DIR
    BIN_DIR = str(pathlib.Path(args.bin_dir).resolve())
    if args.long:
        big = sorted(glob.glob(str(ROOT / "src/**/*.rs"), recursive=True), key=os.path.getsize, reverse=True)
        big += sorted(glob.glob(str(ROOT / "tests/*.rs")), key=os.path.getsize, reverse=True)
        LONG_READS.extend((big * 10)[: args.long])
    bins = {t: R.which(t, args.bin_dir) for t in ("claude", "codex", "opencode", "pi")}
    comp = pathlib.Path(args.comp_dir).resolve()
    work = pathlib.Path(tempfile.mkdtemp(prefix="jaunt-comp-")).resolve()
    natives = {k: make_native(k, bins, work, pathlib.Path(args.repo)) for k in ("claude", "codex")}
    for k, v in natives.items():
        print(f"native {k}: exit {v['exit']}, {v['bytes']} bytes", flush=True)
    versions = {}
    for name, cmd in {"session-migrate": [comp / "uv/bin/smigrate", "--version"], "transession": [comp / "cargo/bin/transession", "--version"],
                      "ctxmv": [comp / "ctxmv-bin/ctxmv", "--version"]}.items():
        try:
            versions[name] = subprocess.run([str(c) for c in cmd], capture_output=True, text=True, timeout=30).stdout.strip()
        except Exception as e:
            versions[name] = str(e)
    for name in ("cc2cx", "can-bridge"):
        try:
            versions[name] = json.load(open(comp / f"npm/node_modules/{name}/package.json"))["version"]
        except Exception as e:
            versions[name] = str(e)
    versions["jaunt"] = "0.1.0 (this repo)"
    results = []
    for (src_kind, target), tools in MATRIX.items():
        src = natives[src_kind]
        for tool in tools:
            tag = f"{src_kind}-{target}-{tool}"
            home = work / tag / "home"
            shutil.copytree(src["home"], home, symlinks=True)
            os.environ["JAUNT_COMP_BEFORE"] = json.dumps([os.path.relpath(f, home) for f in glob.glob(str(home / ".codex/sessions/**/*.jsonl"), recursive=True)])
            rec = {"from": src_kind, "to": target, "tool": tool}
            try:
                ok, secs, detail = convert(tool, src_kind, target, src, home, src["repo"], comp)
                rec.update(convert_ok=ok, convert_secs=secs)
                if not ok:
                    rec["convert_detail"] = detail[-500:]
                env = base_env(home)
                sess = find_target_session(target, home, src["repo"], os.path.join(str(home), os.path.relpath(src["file"], src["home"])), bins, env) if ok else None
                if ok and not sess:
                    rec["note"] = "converter succeeded but no target session was found in the target store"
                if sess:
                    rec.update(resume(target, sess, home, src["repo"], bins, work, tag))
                rec["pass"] = bool(rec.get("replied")) and not rec.get("violations")
            except Exception as e:
                rec.update(pass_=False, error=str(e)[:300])
            results.append(rec)
            print(f"{tag:32s} convert={rec.get('convert_ok')} ({rec.get('convert_secs')}s) loaded={rec.get('replied')} "
                  f"viol={rec.get('violations')} facts={rec.get('facts_score')} tokens={rec.get('request_tokens')}", flush=True)
    out = {"generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "versions": versions,
           "harness_versions": {t: R.version_of(b) for t, b in bins.items() if b},
           "native_sessions": {k: {"bytes": v["bytes"], "exit": v["exit"]} for k, v in natives.items()},
           "facts": [f for f, _ in FACTS], "long_reads": len(LONG_READS), "results": results}
    pathlib.Path(args.out).write_text(json.dumps(out, indent=1) + "\n")
    print("kept", work)


if __name__ == "__main__":
    main()
