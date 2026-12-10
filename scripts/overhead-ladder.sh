#!/usr/bin/env bash
# Overhead ladder on the k3s node: agent (OBSAGENT_K8S=1) on the node, load from vegeta (HTTP/1.1)
# and ghz (gRPC) to the demo ClusterIPs. Recovered from the 2026-11-10 scratch script `cond-bench.sh`
# (never committed) with two parser bugs fixed and every raw output kept.
#
# Configs, conditions added one at a time:
#   A  HTTP 500 rps, vegeta workers=64
#   B  A + gRPC 200 rps (ghz, 50 conns)
#   C  B + OTLP export to the in-cluster collector
#   D  C + workers=32 (the August setting)
#
# Per run it records:
#   agent CPU      perf stat -p <agent> -e task-clock over the load window (CPU time / wall time)
#   BPF time       bpf_stats run_time_ns delta, for the programs the agent loaded (ids that appear
#                  when it starts) and for all programs on the node (November used the all-programs sum)
#   achieved load  vegeta success + rate, ghz Requests/sec
#   loss           the agent's last status line (drops=, sample_n=)
#
# Usage: sudo ./scripts/overhead-ladder.sh <reps> <dur_s> [configs...]   (default: 3 30 A B C D)
# Output: $OUT (default results/overhead/<utc-timestamp>/), one directory per run plus summary.txt.
set -u

ROOT="${OBSAGENT_ROOT:-$(cd "$(dirname "$0")/.." && pwd)}"
export KUBECONFIG="${KUBECONFIG:-/etc/rancher/k3s/k3s.yaml}"
BIN="${CARGO_TARGET_DIR:-/home/sahil/.cache/obsagent-target}/release/obsagent"
REPS=${1:-3}
DUR=${2:-30}
shift 2 2>/dev/null || true
CONFIGS=${*:-A B C D}
OUT="${OUT:-$ROOT/results/overhead/$(date -u +%Y%m%dT%H%M%SZ)}"
mkdir -p "$OUT"

for t in "$BIN" perf bpftool vegeta ghz kubectl python3; do
  command -v "$t" >/dev/null 2>&1 || [ -x "$t" ] || { echo "missing: $t" >&2; exit 2; }
done
sysctl -qw kernel.bpf_stats_enabled=1

HTTP=$(kubectl -n demo get svc api -o jsonpath='{.spec.clusterIP}'):8080
GRPC=$(kubectl -n demo get svc api-grpc -o jsonpath='{.spec.clusterIP}'):9000
COLL=$(kubectl -n observability get svc otel-collector -o jsonpath='{.spec.clusterIP}'):4318
# Refuse to measure against a cluster that is not serving: an empty ClusterIP means load goes
# nowhere and the run would still print numbers (this happened once while the API server restarted).
for ep in "$HTTP" "$GRPC" "$COLL"; do
  case $ep in :*) echo "empty ClusterIP ($ep); is the k3s API up?" >&2; exit 3 ;; esac
done
kubectl -n demo wait --for=condition=Ready pod -l app=api --timeout=120s >/dev/null || { echo "api pods not Ready" >&2; exit 3; }
curl -fsS -o /dev/null --max-time 5 "http://$HTTP/" || { echo "http://$HTTP/ not answering" >&2; exit 3; }

{
  echo "date_utc=$(date -u +%FT%TZ) head=$(git -c safe.directory="*" -C "$ROOT" rev-parse --short HEAD 2>/dev/null) kernel=$(uname -r)"
  echo "binary_sha256=$(sha256sum "$BIN" | cut -c1-16) perf=$(perf --version) nproc=$(nproc)"
  echo "reps=$REPS dur_s=$DUR configs=$CONFIGS http=$HTTP grpc=$GRPC collector=$COLL"
  echo "agent_daemonset_desired=$(kubectl -n observability get ds ebpf-obs-agent -o jsonpath='{.status.desiredNumberScheduled}' 2>/dev/null)"
  free -m | sed -n 2p
} >"$OUT/env.txt"

preflight() {
  # Nothing from an earlier run may still be alive.
  local n
  n=$(($(pgrep -x -c obsagent) + $(pgrep -x -c ghz) + $(pgrep -x -c vegeta)))
  if [ "$n" != 0 ]; then
    echo "preflight: killing $n leftover process(es)" >>"$OUT/preflight.txt"
    pkill -x obsagent; pkill -x ghz; pkill -x vegeta; sleep 3
  fi
}

# BPF program ids currently loaded, one per line.
prog_ids() { bpftool -j prog show 2>/dev/null | python3 -c 'import json,sys; [print(p["id"]) for p in json.load(sys.stdin)]'; }

# Prints "<agent_ns> <agent_cnt> <all_ns> <all_cnt>". Agent programs are the ids in $1 (a file),
# found by diffing ids before and after the agent loads: this bpftool build has no pids[] support.
bpf_snapshot() {
  bpftool -j prog show 2>/dev/null | python3 -c '
import json, sys
mine = {int(x) for x in open(sys.argv[1]).read().split()}
a_ns = a_c = t_ns = t_c = 0
for p in json.load(sys.stdin):
    ns, c = p.get("run_time_ns", 0), p.get("run_cnt", 0)
    t_ns += ns; t_c += c
    if p["id"] in mine:
        a_ns += ns; a_c += c
print(a_ns, a_c, t_ns, t_c)' "$1"
}

# SIGINT, then SIGKILL after 15 s. A run where the agent ignores SIGINT is recorded, not hidden:
# on 2026-12-10 one agent kept running for ~1 h after SIGINT and blocked the script.
stop_agent() {
  local pid=$1 d=$2
  kill -INT "$pid" 2>/dev/null
  for _ in $(seq 1 15); do kill -0 "$pid" 2>/dev/null || return 0; sleep 1; done
  echo "agent ignored SIGINT for 15 s; sent SIGKILL" >"$d/STOP_TIMEOUT"
  kill -KILL "$pid" 2>/dev/null; wait "$pid" 2>/dev/null
}

run_one() {
  local cfg=$1 rep=$2 W G O d AP PP VP GP=
  case $cfg in
    A) W=64; G=0;   O=0 ;;
    B) W=64; G=200; O=0 ;;
    C) W=64; G=200; O=1 ;;
    D) W=32; G=200; O=1 ;;
    *) echo "unknown config $cfg" >&2; return ;;
  esac
  d="$OUT/$cfg-rep$rep"; mkdir -p "$d"
  preflight
  prog_ids | sort >"$d/.ids-before"
  local envs="OBSAGENT_HEADLESS=1 OBSAGENT_K8S=1 RUST_LOG=info"
  [ "$O" = 1 ] && envs="$envs OTEL_EXPORTER_OTLP_ENDPOINT=http://$COLL"
  echo "$envs" >"$d/agent-env.txt"
  env $envs "$BIN" >"$d/agent.log" 2>&1 &
  AP=$!
  for _ in $(seq 1 90); do grep -q "obsagent ready" "$d/agent.log" && break; sleep 1; done
  grep -q "obsagent ready" "$d/agent.log" || { echo "agent never ready" >"$d/FAILED"; stop_agent $AP "$d"; return; }
  sleep 5
  prog_ids | sort | comm -13 "$d/.ids-before" - >"$d/agent-prog-ids.txt"
  rm -f "$d/.ids-before"
  read -r a0 ac0 t0 tc0 < <(bpf_snapshot "$d/agent-prog-ids.txt")
  perf stat -p $AP -e task-clock -x, -o "$d/perf.csv" sleep "$DUR" &
  PP=$!
  echo "GET http://$HTTP/" | vegeta attack -http2=false -rate=500/s -duration="${DUR}s" \
    -workers=$W -max-workers=256 >"$d/vegeta.bin" &
  VP=$!
  if [ "$G" -gt 0 ]; then
    ghz --insecure --call hello.HelloService/SayHello -d '{"greeting":"obs"}' \
      --connections=50 -c 50 --rps $G --duration="${DUR}s" "$GRPC" >"$d/ghz.txt" 2>&1 &
    GP=$!
  fi
  wait $VP; [ -n "$GP" ] && wait $GP; wait $PP
  read -r a1 ac1 t1 tc1 < <(bpf_snapshot "$d/agent-prog-ids.txt")
  vegeta report <"$d/vegeta.bin" >"$d/vegeta.txt"
  echo "agent_ns=$((a1 - a0)) agent_cnt=$((ac1 - ac0)) all_ns=$((t1 - t0)) all_cnt=$((tc1 - tc0)) dur_s=$DUR" >"$d/bpf.txt"
  stop_agent $AP "$d"
  # Keep only status lines from the agent log; it can be large.
  grep -E '^events_60s|obsagent ready|WARN|ERROR' "$d/agent.log" >"$d/agent-status.txt"
  rm -f "$d/agent.log" "$d/vegeta.bin"
  sleep 2
}

for rep in $(seq 1 "$REPS"); do
  for c in $CONFIGS; do
    run_one "$c" "$rep"
    python3 "$ROOT/scripts/overhead-ladder-summary.py" "$OUT" --one "$OUT/$c-rep$rep"
  done
done
python3 "$ROOT/scripts/overhead-ladder-summary.py" "$OUT" | tee "$OUT/summary.txt"
