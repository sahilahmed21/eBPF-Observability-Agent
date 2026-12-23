#!/usr/bin/env bash
# Lost openat/execve events must show up as file_drops= and must not raise SAMPLE_N.
# Floods open() from many processes until the ring overflows. Needs root + BPF.
set -euo pipefail

BIN="${1:-${CARGO_TARGET_DIR:-/home/sahil/.cache/obsagent-target}/release/obsagent}"
DIR=$(mktemp -d /tmp/obs-file-drops.XXXXXX)
[ -x "$BIN" ] || { echo "FAIL: $BIN not built"; exit 1; }

OBSAGENT_HEADLESS=1 OBSAGENT_K8S=0 OBSAGENT_FILEOPS=1 RUST_LOG=info \
  "$BIN" >"$DIR/agent.log" 2>&1 &
agent_pid=$!
trap 'kill -INT "$agent_pid" 2>/dev/null || true; wait "$agent_pid" 2>/dev/null || true; rm -rf "$DIR"' EXIT
for _ in $(seq 1 60); do grep -q "obsagent ready" "$DIR/agent.log" && break; sleep 0.5; done
grep -q "obsagent ready" "$DIR/agent.log" || { echo "FAIL: agent never ready"; exit 1; }

state() {
  grep '^events_60s' "$DIR/agent.log" | tail -1 | grep -oE '\b(drops|file_drops)=[0-9]+' | tr '\n' ' '
  echo "sample_n_raised=$(grep -c 'SAMPLE_N .* -> .*drops_delta=[1-9]' "$DIR/agent.log" || true)"
}
field() { grep -oE "\\b$2=[0-9]+" <<<"$1" | cut -d= -f2 || true; }

# HTTP events share the ring, so host traffic can really be lost during a flood and then
# sampling may rise. Only a flood that lost file events and nothing else is a verdict.
sleep 5
for attempt in 1 2 3 4 5 6 7 8; do
  before=$(state)
  python3 -c '
import os, time
for _ in range(7): os.fork()
end = time.time() + 0.1
while time.time() < end:
    os.close(os.open("/dev/null", 0))'
  sleep 3
  after=$(state)
  echo "flood $attempt: $before -> $after"
  [ "$(field "$after" drops)" -eq "$(field "$before" drops)" ] || continue
  [ "$(field "$after" file_drops)" -gt "$(field "$before" file_drops)" ] || continue
  [ "$(field "$after" sample_n_raised)" -eq "$(field "$before" sample_n_raised)" ] \
    || { echo "FAIL: file-event loss changed HTTP sampling"; exit 1; }
  echo PASS
  exit 0
done
echo "FAIL: no flood lost only file events (they are counted in drops=, or HTTP events were lost each time)"
exit 1
