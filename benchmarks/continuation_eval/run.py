#!/usr/bin/env python3
"""Continuation eval: can a fresh model pick up the work from a compacted handoff?

For each real session:
  1. QUESTIONS  - a strong model reads a neutral full rendering of the session (not jaunt's view) and
                  writes 6 questions a new agent must answer to continue, with short answer keys.
  2. CONTEXTS   - the session is cut down to the same token budget three ways:
                    jaunt   : `jaunt to markdown --budget B --no-git` (deterministic, no model calls)
                    tail    : the newest part of the neutral rendering that fits the budget
                    summary : a strong model writes its own handoff from the full rendering (fits the budget)
  3. ANSWERS    - a fresh model sees ONLY one context and answers the questions ("unknown" if absent).
  4. GRADING    - a judge sees question, key, and the three answers under shuffled labels and scores
                  each 1 / 0.5 / 0. It never learns which strategy wrote which answer.

Session text and per-question artifacts stay in WORK_DIR (outside git); only aggregate numbers are
written to the results file.

Usage: run.py --sessions list.json --work DIR --out results.json [--budget 8000] [--jobs 8]
"""
import argparse
import concurrent.futures as cf
import hashlib
import json
import os
import pathlib
import random
import re
import subprocess
import sys
import time

ROOT = pathlib.Path(__file__).resolve().parents[2]
JAUNT = pathlib.Path(os.environ.get("JAUNT_BIN") or os.environ.get("RELAY_BIN", ROOT / "target/release/jaunt"))
JAUNT_OLD = os.environ.get("JAUNT_OLD_BIN") or os.environ.get("RELAY_OLD_BIN")  # optional: also score an older build
STRATEGIES = ["jaunt"] + (["jaunt_old"] if JAUNT_OLD else []) + ["tail", "summary"]
REPS = int(os.environ.get("EVAL_REPS", "1"))
STRONG = "anthropic/claude-opus-5-5"
ANSWERER = "anthropic/claude-sonnet-5-5"
PI_BASE = ["pi", "--no-session", "-p", "-nt", "-ne", "-ns", "-nc", "-np", "--no-mcp"]
CHARS_PER_TOKEN = 4  # used for every strategy alike when sizing to the budget
RENDER_CAP = 600_000  # chars of neutral rendering given to question writer / summarizer


def clean_env():
    return {k: v for k, v in os.environ.items() if not k.startswith(("PI_SESSION", "PI_MODEL", "PI_PROVIDER"))}


def pi(model, prompt, files=(), thinking="low", timeout=900):
    cmd = PI_BASE + ["--model", model, "--thinking", thinking] + [f"@{f}" for f in files] + [prompt]
    t0 = time.time()
    for attempt in range(3):
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, env=clean_env(), cwd="/tmp")
        if p.returncode == 0 and p.stdout.strip():
            return p.stdout.strip(), time.time() - t0
        time.sleep(5 * (attempt + 1))
    raise RuntimeError(f"pi failed: {p.stderr[-500:]}")


def parse_json_block(text):
    m = re.search(r"```(?:json)?\s*(.*?)```", text, re.S)
    raw = m.group(1) if m else text
    start = min([i for i in (raw.find("["), raw.find("{")) if i >= 0], default=0)
    return json.loads(raw[start:])


# ----------------------------------------------------------------- neutral rendering
def _blocks_text(content, out, cap_tool=1500):
    if isinstance(content, str):
        out.append(content)
        return
    for b in content or []:
        if not isinstance(b, dict):
            continue
        t = b.get("type")
        if t == "text":
            out.append(b.get("text", ""))
        elif t in ("toolCall", "tool_use"):
            args = json.dumps(b.get("arguments", b.get("input", {})), ensure_ascii=False)
            out.append(f"[tool call {b.get('name')}] {args[:500]}")
        elif t == "tool_result":
            c = b.get("content")
            c = c if isinstance(c, str) else json.dumps(c, ensure_ascii=False)
            out.append(f"[tool result] {c[:cap_tool]}")


def render_neutral(path):
    """Plain transcript, independent of relay: every user/assistant message in order, tool calls with
    arguments (cut to 500 chars) and tool outputs (cut to 1,500 chars). Thinking is left out."""
    lines = []
    for raw in open(path, errors="replace"):
        try:
            e = json.loads(raw)
        except json.JSONDecodeError:
            continue
        # Antigravity transcript
        if "step_index" in e:
            t, c = e.get("type"), e.get("content") or ""
            if t == "USER_INPUT":
                lines.append(f"## USER\n{c}")
            elif t == "PLANNER_RESPONSE":
                parts = [c] if c else []
                for tc in e.get("tool_calls") or []:
                    parts.append(f"[tool call {tc.get('name')}] {json.dumps(tc.get('args', tc.get('arguments', {})), ensure_ascii=False)[:500]}")
                lines.append("## ASSISTANT\n" + "\n".join(parts))
            elif t in ("GENERIC", "ERROR_MESSAGE", "CHECKPOINT") and c:
                lines.append(f"## TOOL OUTPUT\n{c[:1500]}")
            continue
        # Pi session
        if e.get("type") == "message" and isinstance(e.get("message"), dict):
            m = e["message"]
            role = m.get("role")
            out = []
            _blocks_text(m.get("content"), out)
            if role == "toolResult":
                lines.append(f"## TOOL OUTPUT ({m.get('toolName', '')})\n" + "\n".join(out)[:1500])
            elif role in ("user", "assistant") and out:
                lines.append(f"## {role.upper()}\n" + "\n".join(out))
    return "\n\n".join(lines)


def fit_render(text, cap):
    """Keep the head (task setup) and as much of the end as fits when the transcript is too long."""
    if len(text) <= cap:
        return text
    head = text[: cap // 5]
    tail = text[-(cap - len(head) - 200):]
    return head + "\n\n[... middle of transcript omitted for length ...]\n\n" + tail


# ----------------------------------------------------------------- prompts
Q_PROMPT = """The attached file is the full transcript of an AI coding-agent session that was interrupted at the end.
A brand-new agent with no memory must take over and continue the work.

Write exactly 6 questions that the new agent MUST be able to answer to continue correctly, covering:
1. the current task / the user's latest request,
2. a constraint, preference or decision from the user that is still in force,
3. a concrete file, path or artifact that was created or changed,
4. the current status: what is done, and what failed or is blocking (exact error if any),
5. the immediate next step,
6. one specific detail (command, value, name, number) that would be costly to rediscover.
Prefer facts from the later part of the session when they supersede earlier ones.
Each answer key must be short (under 25 words) and specific, taken only from the transcript.

Reply with only JSON: [{"q": "...", "key": "..."}, ...]"""

SUMMARY_PROMPT = """The attached file is the full transcript of an AI coding-agent session that was interrupted.
Write a handoff document so a brand-new agent can continue the work without the transcript.
Include the current task, user constraints and decisions, files changed, current status and errors,
and next steps. Hard limit: {words} words. Output only the handoff."""

A_PROMPT = """You are taking over an AI coding-agent session. The attached handoff context is everything you know.
Answer each question in the attached questions file briefly, using only that context.
If the context does not contain the answer, reply exactly "unknown" for that question. Do not guess.
Reply with only JSON: [{{"i": 1, "answer": "..."}}, ...] for questions 1..{n}."""

J_PROMPT = """Grade answers against answer keys. The attached file has, for each question, the key and three
candidate answers labeled X, Y, Z (in random order per question).
Score each candidate: 1 = contains the key's essential facts, 0.5 = partly right or vague, 0 = wrong, missing or "unknown".
Judge only agreement with the key. Reply with only JSON: [{"i": 1, "X": 0, "Y": 0, "Z": 0}, ...]"""


# ----------------------------------------------------------------- pipeline
def prepare(sess, work, budget):
    sid = hashlib.sha1(sess["f"].encode()).hexdigest()[:10]
    d = work / sid
    d.mkdir(parents=True, exist_ok=True)
    full = d / "full.md"
    if not full.exists():
        full.write_text(fit_render(render_neutral(sess["f"]), RENDER_CAP))
    cap = budget * CHARS_PER_TOKEN
    # jaunt
    jaunt_md = d / "ctx_jaunt.md"
    t0 = time.perf_counter()
    subprocess.run([str(JAUNT), "to", "markdown", "--from", sess["f"], "--budget", str(budget), "--no-git",
                    "--out", str(jaunt_md)], check=True, capture_output=True, cwd="/tmp")
    jaunt_ms = (time.perf_counter() - t0) * 1000
    if JAUNT_OLD and not (d / "ctx_jaunt_old.md").exists():
        subprocess.run([JAUNT_OLD, "to", "markdown", "--from", sess["f"], "--budget", str(budget), "--no-git",
                        "--out", str(d / "ctx_jaunt_old.md")], check=True, capture_output=True, cwd="/tmp")
    # tail (newest part of the neutral rendering)
    full_uncapped = render_neutral(sess["f"])
    (d / "ctx_tail.md").write_text(full_uncapped[-cap:])
    return sid, d, jaunt_ms


def run_session(sess, work, budget):
    sid, d, jaunt_ms = prepare(sess, work, budget)
    res = {"id": sid, "harness": sess["h"], "kind": sess.get("kind", ""), "orig_tokens": sess.get("tok")}
    qf = d / "questions.json"
    if not qf.exists():
        out, _ = pi(STRONG, Q_PROMPT, [d / "full.md"])
        qs = parse_json_block(out)[:6]
        qf.write_text(json.dumps(qs, indent=1))
    qs = json.loads(qf.read_text())
    sf = d / "ctx_summary.md"
    if not sf.exists():
        words = int(budget * 0.7)  # ~0.75 words per token, keep a margin
        out, secs = pi(STRONG, SUMMARY_PROMPT.format(words=words), [d / "full.md"])
        sf.write_text(out)
        (d / "summary_secs.txt").write_text(f"{secs:.1f}")
    res["summary_secs"] = float((d / "summary_secs.txt").read_text())
    res["jaunt_ms"] = round(jaunt_ms, 1)
    # cap every context to the same budget (only matters if the summarizer overshoots)
    cap = budget * CHARS_PER_TOKEN
    for s in STRATEGIES:
        p = d / f"ctx_{s}.md"
        txt = p.read_text()
        res[f"{s}_tokens"] = len(txt) // CHARS_PER_TOKEN
        if len(txt) > cap:
            p.write_text(txt[:cap])
            res[f"{s}_truncated_to_budget"] = True
    qtext = d / "questions_only.json"
    qtext.write_text(json.dumps([{"i": i + 1, "q": q["q"]} for i, q in enumerate(qs)], indent=1))
    all_scores = {st: [] for st in STRATEGIES}
    for rep in range(REPS):
        sfx = "" if rep == 0 else f"_r{rep}"
        answers = {}
        for st in STRATEGIES:
            af = d / f"answers_{st}{sfx}.json"
            if not af.exists():
                out, _ = pi(ANSWERER, A_PROMPT.format(n=len(qs)), [d / f"ctx_{st}.md", qtext], thinking="off")
                af.write_text(json.dumps(parse_json_block(out), indent=1))
            answers[st] = {a["i"]: a.get("answer", "") for a in json.loads(af.read_text())}
        jf = d / f"grades{sfx}.json"
        if not jf.exists():
            rng = random.Random(sid + sfx)
            labels_all = "WXYZ"[: len(STRATEGIES)]
            packet, mapping = [], []
            for i, q in enumerate(qs, 1):
                order = list(STRATEGIES)
                rng.shuffle(order)
                labels = dict(zip(labels_all, order))
                mapping.append(labels)
                packet.append({"i": i, "question": q["q"], "key": q["key"],
                               **{lab: answers[st].get(i, "unknown") for lab, st in labels.items()}})
            jp = d / f"judge_packet{sfx}.json"
            jp.write_text(json.dumps(packet, indent=1))
            out, _ = pi(STRONG, J_PROMPT.replace("three", str(len(STRATEGIES))).replace("X, Y, Z", ", ".join(labels_all)).replace('"X": 0, "Y": 0, "Z": 0', ", ".join(f'"{l}": 0' for l in labels_all)), [jp])
            grades = parse_json_block(out)
            scores = {st: [] for st in STRATEGIES}
            for g in grades:
                for lab, st in mapping[g["i"] - 1].items():
                    scores[st].append(float(g.get(lab, 0)))
            jf.write_text(json.dumps(scores, indent=1))
        rep_scores = json.loads(jf.read_text())
        for st in STRATEGIES:
            all_scores[st].extend(rep_scores.get(st, []))
    for st, v in all_scores.items():
        res[f"{st}_score"] = round(sum(v) / len(v), 3) if v else 0.0
        res[f"{st}_per_q"] = v
    return res


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--sessions", required=True)
    ap.add_argument("--work", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--budget", type=int, default=8000)
    ap.add_argument("--jobs", type=int, default=8)
    args = ap.parse_args()
    sessions = json.load(open(args.sessions))
    work = pathlib.Path(args.work).resolve()
    work.mkdir(parents=True, exist_ok=True)
    results, errors = [], []
    with cf.ThreadPoolExecutor(args.jobs) as ex:
        futs = {ex.submit(run_session, s, work, args.budget): s for s in sessions}
        for f in cf.as_completed(futs):
            try:
                r = f.result()
                results.append(r)
                print(f"[{len(results)}/{len(sessions)}] {r['id']} {r['kind']:8s} " +
                      " ".join(f"{st}={r[st + '_score']:.2f}" for st in STRATEGIES), flush=True)
            except Exception as e:
                errors.append({"session": futs[f]["f"][-60:], "error": str(e)[:300]})
                print("ERROR", e, flush=True)

    def agg(rows):
        out = {"sessions": len(rows)}
        for s in STRATEGIES:
            vals = [x for r in rows for x in r[f"{s}_per_q"]]
            out[f"{s}_score_pct"] = round(100 * sum(vals) / len(vals), 1) if vals else None
            toks = sorted(r[f"{s}_tokens"] for r in rows)
            out[f"{s}_median_tokens"] = toks[len(toks) // 2] if toks else None
        out["jaunt_median_ms"] = sorted(r["jaunt_ms"] for r in rows)[len(rows) // 2] if rows else None
        out["summary_median_secs"] = sorted(r["summary_secs"] for r in rows)[len(rows) // 2] if rows else None
        return out

    kinds = sorted({r["kind"] for r in results})
    summary = {
        "generated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "budget_tokens": args.budget,
        "question_writer_and_judge": STRONG,
        "answerer": ANSWERER,
        "summarizer": STRONG,
        "strategies": STRATEGIES,
        "repetitions": REPS,
        "overall": agg(results),
        "by_kind": {k: agg([r for r in results if r["kind"] == k]) for k in kinds},
        "errors": errors,
        "per_session": [{k: v for k, v in r.items() if not k.endswith("_per_q")} for r in results],
    }
    pathlib.Path(args.out).write_text(json.dumps(summary, indent=2) + "\n")
    print(json.dumps({"overall": summary["overall"], "by_kind": summary["by_kind"]}, indent=1))


if __name__ == "__main__":
    main()
