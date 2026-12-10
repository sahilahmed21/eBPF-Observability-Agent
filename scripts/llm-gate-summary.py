"""Summarise results/<...>/llm/run-*/ written by scripts/llm-gate-repeat.sh.

Pairs agent llm_call lines with client truth in order (the same pairing the gate uses) and reports:
pass^K, per-run worst relative error, pooled per-call error percentiles, misses, token mismatches.
"""

import glob
import json
import os
import re
import statistics
import sys


def pct(xs, p):
    xs = sorted(xs)
    if not xs:
        return float("nan")
    i = min(len(xs) - 1, max(0, round(p / 100 * (len(xs) - 1))))
    return xs[i]


out = sys.argv[1]
runs = sorted(glob.glob(os.path.join(out, "run-*")))
passed, worst_ttfb, worst_total = 0, [], []
err = {"ttfb": [], "total": []}
abs_ms = {"ttfb": [], "total": []}
signed = {"ttfb": [], "total": []}
missed = tok_bad = calls = complete_runs = 0
drops = []
for d in runs:
    gate = open(os.path.join(d, "gate.txt")).read()
    if "PASS:" in gate:
        passed += 1
    m = re.search(r"worst relative error: ttfb=([\d.]+)% total=([\d.]+)%", gate)
    if m:
        worst_ttfb.append(float(m.group(1)))
        worst_total.append(float(m.group(2)))
    truth = [json.loads(l) for l in open(os.path.join(d, "truth.jsonl")) if l.strip()]
    lines = open(os.path.join(d, "agent.txt")).read().splitlines()
    obs = [dict(re.findall(r"(\w+)=(\S+)", l)) for l in lines if "llm_call" in l and "path=/v1/messages" in l]
    st = [l for l in lines if l.startswith("events_60s")]
    if st:
        m2 = re.search(r"drops=(\d+)", st[-1])
        drops.append(int(m2.group(1)) if m2 else -1)
    calls += len(truth)
    missed += max(0, len(truth) - len(obs))
    # Pairing is by order, so it is only valid when every call was observed. A run with misses
    # contributes its miss count, not its errors (zip would pair call i with the wrong truth row).
    if len(obs) != len(truth):
        continue
    complete_runs += 1
    for t, o in zip(truth, obs):
        for k in ("ttfb", "total"):
            tv, ov = t[f"{k}_ms"], float(o[f"{k}_ms"])
            err[k].append(abs(ov - tv) / tv * 100)
            abs_ms[k].append(abs(ov - tv))
            signed[k].append(ov - tv)
        if o.get("in_tokens") != f"Some({t['in']})" or o.get("out_tokens") != f"Some({t['out']})":
            tok_bad += 1

K = len(runs)
print(f"runs={K} pass^K={passed}/{K} calls={calls} missed={missed} drops_per_run={drops}")
print(f"error stats below use only the {complete_runs} runs with every call observed; token_mismatches={tok_bad}")
if worst_ttfb:
    print(f"per-run worst TTFB error %: median={statistics.median(worst_ttfb):.2f} max={max(worst_ttfb):.2f} all={worst_ttfb}")
    print(f"per-run worst total error %: median={statistics.median(worst_total):.2f} max={max(worst_total):.2f} all={worst_total}")
for k in ("ttfb", "total"):
    print(
        f"pooled per-call {k} error % (n={len(err[k])}): p50={pct(err[k],50):.3f} p90={pct(err[k],90):.3f} "
        f"p99={pct(err[k],99):.3f} max={max(err[k]) if err[k] else float('nan'):.3f}; "
        f"abs ms p50={pct(abs_ms[k],50):.3f} max={max(abs_ms[k]) if abs_ms[k] else float('nan'):.3f}; "
        f"signed mean ms (observer minus client)={statistics.mean(signed[k]) if signed[k] else float('nan'):+.3f}"
    )
