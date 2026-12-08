#!/usr/bin/env python3
"""Summarize continuation-eval result files with bootstrap 95% intervals.

Sessions are resampled (not questions), because questions from one session are not independent.
Also reports the paired difference relay - X per strategy, with its interval.

Usage: summarize.py results1.json [results2.json ...] [--label name ...] [--out combined.json]
"""
import argparse
import json
import random


def session_means(res, strategy):
    return [r[f"{strategy}_score"] for r in res["per_session"]]


def boot(vals, n=5000, seed=1):
    rng = random.Random(seed)
    k = len(vals)
    means = sorted(sum(rng.choice(vals) for _ in range(k)) / k for _ in range(n))
    return round(100 * means[int(0.025 * n)], 1), round(100 * means[int(0.975 * n)], 1)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("files", nargs="+")
    ap.add_argument("--label", action="append")
    ap.add_argument("--out")
    args = ap.parse_args()
    labels = args.label or args.files
    combined = {}
    for f, label in zip(args.files, labels):
        res = json.load(open(f))
        strategies = res.get("strategies", ["relay", "tail", "summary"])
        block = {"sessions": len(res["per_session"]), "budget_tokens": res["budget_tokens"],
                 "repetitions": res.get("repetitions", 1), "answerer": res["answerer"],
                 "question_writer_and_judge": res["question_writer_and_judge"], "strategies": {}}
        relay = session_means(res, "relay")
        for s in strategies:
            vals = session_means(res, s)
            entry = {"score_pct": round(100 * sum(vals) / len(vals), 1), "ci95": boot(vals),
                     "median_tokens": res["overall"].get(f"{s}_median_tokens")}
            if s != "relay":
                diffs = [a - b for a, b in zip(relay, vals)]
                entry["relay_minus_this_pct"] = round(100 * sum(diffs) / len(diffs), 1)
                entry["relay_minus_this_ci95"] = boot(diffs)
            block["strategies"][s] = entry
        block["relay_median_ms"] = res["overall"].get("relay_median_ms")
        block["summary_median_secs"] = res["overall"].get("summary_median_secs")
        combined[label] = block
        print(f"\n{label}: {block['sessions']} sessions, budget {block['budget_tokens']}, reps {block['repetitions']}")
        for s, e in block["strategies"].items():
            extra = ""
            if "relay_minus_this_pct" in e:
                extra = f"   relay - {s}: {e['relay_minus_this_pct']:+.1f} {e['relay_minus_this_ci95']}"
            print(f"  {s:10s} {e['score_pct']:5.1f}%  95% {e['ci95']}  tokens {e['median_tokens']}{extra}")
    if args.out:
        json.dump(combined, open(args.out, "w"), indent=2)


if __name__ == "__main__":
    main()
