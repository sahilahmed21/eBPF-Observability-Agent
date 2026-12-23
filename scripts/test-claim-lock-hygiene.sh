#!/usr/bin/env bash
# Claim-lock / M10 gate hygiene (review fixes). Exit 0 only when invariants hold.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
README="$ROOT/README.md"
RESUME="$ROOT/docs/interview/RESUME_AND_STORY.md"
E2E="$ROOT/scripts/e2e-k3s.sh"
fail=0

fail_msg() {
  echo "FAIL: $1" >&2
  fail=1
}

# --- Public claims must not affirm unproven VISION-95 outcomes ---
affirmative_claim() {
  local f="$1"
  # Affirmative "we achieved X" — not "do not claim X".
  if grep -qiE '(achieves|with|at)\s+(under|&lt;|<)\s*2%\s*CPU' "$f" 2>/dev/null; then
    return 0
  fi
  if grep -qE 'under 2% CPU overhead' "$f"; then
    return 0
  fi
  if grep -qiE 'live service map purely from kernel' "$f"; then
    return 0
  fi
  return 1
}

if affirmative_claim "$README"; then
  fail_msg "README still ships affirmative unproven VISION-95 claim"
fi
if [[ -f "$RESUME" ]] && affirmative_claim "$RESUME"; then
  fail_msg "RESUME_AND_STORY still ships affirmative unproven VISION-95 claim"
fi

# The named-edge claim needs a non-skipped e2e artifact.
if [[ ! -f "$ROOT/docs/handoff/artifacts/e2e-k3s.pass" ]]; then
  fail_msg "docs/handoff/artifacts/e2e-k3s.pass is missing (no ALLOW_SKIP soft-pass)"
fi

# e2e-k3s: no hardcoded WSL path as default ROOT (caller/wsl-run may set OBSAGENT_ROOT).
if grep -qE 'OBSAGENT_ROOT:-/mnt/c/' "$E2E"; then
  fail_msg "e2e-k3s.sh hardcodes /mnt/c default ROOT"
fi
# wsl-run copies e2e to /tmp — must export OBSAGENT_ROOT so ROOT is not /.
if grep -q 'k3s-e2e)' "$ROOT/scripts/wsl-run.sh"; then
  if ! grep -A6 'k3s-e2e)' "$ROOT/scripts/wsl-run.sh" | grep -q 'OBSAGENT_ROOT='; then
    fail_msg "wsl-run.sh k3s-e2e does not set OBSAGENT_ROOT (ROOT=/ when script is in /tmp)"
  fi
fi

# Soft skip must require ALLOW_SKIP=1.
if grep -A5 '^skip()' "$E2E" | grep -q 'exit 0'; then
  if ! grep -A5 '^skip()' "$E2E" | grep -q 'ALLOW_SKIP'; then
    fail_msg "e2e-k3s skip() exits 0 without ALLOW_SKIP gate"
  fi
fi

# Privileged patch must restore; restore must not be best-effort-only.
if grep -q 'privileged","value":true' "$E2E"; then
  if ! grep -q 'PRIV_PATCHED' "$E2E"; then
    fail_msg "e2e-k3s privileged patch has no PRIV_PATCHED restore"
  fi
  # Restore path must surface failure (RESTORE_FAILED or exit 1), not only || true.
  if ! grep -q 'RESTORE_FAILED' "$E2E"; then
    fail_msg "e2e-k3s privileged restore has no RESTORE_FAILED fail-closed path"
  fi
fi

# Agent image must fail closed (no WARN-and-continue on missing/failed import).
if grep -q 'WARN: docker image ebpf-obs-agent:latest missing' "$E2E"; then
  fail_msg "e2e-k3s soft-continues when agent image missing (must fail closed)"
fi
if grep -q 'WARN: k3s ctr import failed' "$E2E"; then
  fail_msg "e2e-k3s soft-continues when k3s ctr import fails (must fail closed)"
fi
if ! grep -q 'import_agent_image' "$E2E"; then
  fail_msg "e2e-k3s missing import_agent_image preflight"
fi

if [[ "$fail" -ne 0 ]]; then
  exit 1
fi
echo "PASS: claim-lock hygiene"
