"""Parse the raw per-run files written by scripts/overhead-ladder.sh.

agent CPU % of one core = task-clock CPU time / load window * 100.
`perf stat -x,` writes task-clock as "<value>,<unit>,task-clock,..."; the unit is read from the
file, never assumed (the 2026-11-10 scratch script assumed it and printed 0.0 once).
"""

import glob
import os
import re
import statistics
import sys

UNIT_TO_S = {"msec": 1e-3, "ms": 1e-3, "usec": 1e-6, "ns": 1e-9, "nsec": 1e-9, "sec": 1.0, "s": 1.0}


def parse_run(d):
    r = {"run": os.path.basename(d)}
    if os.path.exists(os.path.join(d, "FAILED")):
        r["failed"] = open(os.path.join(d, "FAILED")).read().strip()
        return r
    bpf = dict(re.findall(r"(\w+)=(\d+)", open(os.path.join(d, "bpf.txt")).read()))
    dur = float(bpf["dur_s"])
    for line in open(os.path.join(d, "perf.csv")):
        f = line.strip().split(",")
        if len(f) > 2 and f[2].startswith("task-clock"):
            r["agent_cpu_pct"] = float(f[0]) * UNIT_TO_S[f[1]] / dur * 100
    r["bpf_agent_pct"] = int(bpf["agent_ns"]) / 1e9 / dur * 100
    r["bpf_all_pct"] = int(bpf["all_ns"]) / 1e9 / dur * 100
    r["bpf_agent_calls_s"] = int(bpf["agent_cnt"]) / dur
    v = open(os.path.join(d, "vegeta.txt")).read()
    m = re.search(r"Requests\s+\[total, rate, throughput\]\s+(\d+), ([\d.]+), ([\d.]+)", v)
    r["http_rate"] = float(m.group(2)) if m else None
    m = re.search(r"Success\s+\[ratio\]\s+([\d.]+)%", v)
    r["http_success_pct"] = float(m.group(1)) if m else None
    g = os.path.join(d, "ghz.txt")
    if os.path.exists(g):
        m = re.search(r"Requests/sec:\s+([\d.]+)", open(g).read())
        r["grpc_rate"] = float(m.group(1)) if m else None
    if os.path.exists(os.path.join(d, "STOP_TIMEOUT")):
        r["stop_timeout"] = 1
    # A run counts only if the load generators delivered the protocol: >= 95% of 500 rps HTTP and,
    # when gRPC ran, >= 95% of 200 rps. Otherwise the CPU number describes a different load.
    ok = r["http_rate"] is not None and r["http_rate"] >= 475 and (r.get("http_success_pct") or 0) >= 99
    if "grpc_rate" in r:
        ok = ok and r["grpc_rate"] is not None and r["grpc_rate"] >= 190
    r["load_ok"] = int(ok)
    st = [l for l in open(os.path.join(d, "agent-status.txt")) if l.startswith("events_60s")]
    if st:
        for k in ("drops", "sample_n", "otlp_ok", "otlp_drop"):
            m = re.search(rf"\b{k}=(\d+)", st[-1])
            if m:
                r[k] = int(m.group(1))
    return r


def fmt(r):
    if "failed" in r:
        return f"{r['run']}: FAILED ({r['failed']})"
    keys = ["agent_cpu_pct", "bpf_agent_pct", "bpf_all_pct", "bpf_agent_calls_s", "http_rate",
            "http_success_pct", "grpc_rate", "drops", "sample_n", "otlp_ok", "otlp_drop", "load_ok", "stop_timeout"]
    parts = []
    for k in keys:
        if k in r and r[k] is not None:
            parts.append(f"{k}={r[k]:.1f}" if isinstance(r[k], float) else f"{k}={r[k]}")
    return f"{r['run']}: " + " ".join(parts)


out = sys.argv[1]
if len(sys.argv) > 3 and sys.argv[2] == "--one":
    print(fmt(parse_run(sys.argv[3])))
    sys.exit(0)

runs = [parse_run(d) for d in sorted(glob.glob(os.path.join(out, "*-rep*")))]
for r in runs:
    print(fmt(r))
print()
bad = [r["run"] for r in runs if "failed" in r or not r.get("load_ok")]
print(f"excluded (failed or load target missed): {bad or 'none'}")
by_cfg = {}
for r in runs:
    if "agent_cpu_pct" in r and r.get("load_ok"):
        by_cfg.setdefault(r["run"].split("-")[0], []).append(r)
for cfg, rs in sorted(by_cfg.items()):
    a = [x["agent_cpu_pct"] for x in rs]
    b = [x["bpf_agent_pct"] for x in rs]
    print(f"{cfg}: n={len(rs)} agent_cpu% median={statistics.median(a):.1f} range={min(a):.1f}-{max(a):.1f}; "
          f"agent-owned BPF% median={statistics.median(b):.1f} range={min(b):.1f}-{max(b):.1f}; "
          f"runs with drops>0: {sum(1 for x in rs if x.get('drops', 0) > 0)}")
