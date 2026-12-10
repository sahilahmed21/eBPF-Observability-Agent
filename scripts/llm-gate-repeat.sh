#!/usr/bin/env bash
# Run the LLM observer-accuracy gate (scripts/correctness-llm.sh) K times and keep every raw output.
# The protocol is fixed before running: K runs of N calls; the result is pass^K (every run must
# pass its own tolerance), plus the per-run worst errors and the pooled per-call error distribution.
# Usage: sudo ./scripts/llm-gate-repeat.sh [K] [OUT_DIR]    (root + BPF; WSL2 ok)
set -uo pipefail

ROOT="${OBSAGENT_ROOT:-$(cd "$(dirname "$0")/.." && pwd)}"
[ -f "$ROOT/scripts/correctness-llm.sh" ] || { echo "no gate under ROOT=$ROOT; set OBSAGENT_ROOT" >&2; exit 2; }
K="${1:-10}"
OUT="${2:-$ROOT/results/phase-1/llm}"
mkdir -p "$OUT"
GATE=/tmp/obsagent-llm-gate.sh
tr -d '\r' <"$ROOT/scripts/correctness-llm.sh" >"$GATE"

{
  echo "date_utc=$(date -u +%FT%TZ) head=$(git -c safe.directory="*" -C "$ROOT" rev-parse --short HEAD 2>/dev/null) kernel=$(uname -r)"
  echo "binary_sha256=$(sha256sum "${CARGO_TARGET_DIR:-/home/sahil/.cache/obsagent-target}/release/obsagent" | cut -c1-16)"
  echo "K=$K N=${N:-30} TOL_PCT=${TOL_PCT:-5} MIN_MS=${MIN_MS:-3}"
} >"$OUT/env.txt"

for i in $(seq 1 "$K"); do
  d="$OUT/run-$(printf %02d "$i")"
  mkdir -p "$d"
  OBSAGENT_ROOT="$ROOT" bash "$GATE" >"$d/gate.txt" 2>&1
  echo "exit=$?" >>"$d/gate.txt"
  cp /tmp/obs-llm-truth.jsonl "$d/truth.jsonl"
  # Keep the per-call lines and the status lines; the full agent log is mostly noise.
  grep -E 'llm_call|^events_60s|obsagent ready' /tmp/obs-llm-agent.log >"$d/agent.txt" || true
  echo "run $i: $(grep -E 'worst|PASS|FAIL' "$d/gate.txt" | tr '\n' ' ')"
done

python3 "$ROOT/scripts/llm-gate-summary.py" "$OUT" | tee "$OUT/summary.txt"
