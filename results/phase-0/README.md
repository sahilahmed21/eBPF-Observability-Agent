# Phase 0 audit: raw outputs

Recorded 2026-12-10 on HEAD `ab64d7b`. Host: WSL2 Ubuntu, kernel `6.18.58.1-microsoft-standard-WSL2`, 16 vCPU, 7 GiB RAM, rustc 1.99.1.
The release binary used (`~/.cache/obsagent-target/release/obsagent`) was built 2026-11-10 and was not rebuilt.

| File | Command (from repo root, inside WSL) | Result |
|---|---|---|
| `test-common.txt` | `bash scripts/wsl-run.sh test-common` | 22 passed, 0 failed |
| `test-agent.txt` | `bash scripts/wsl-run.sh test-agent` | 191 passed, 0 failed (README says 188) |
| `fmt.txt` | `cargo fmt --all -- --check` | exit 1, 113 diff hunks in 30 files |
| `clippy.txt` | `cargo clippy -p obsagent -p obsagent-common --features obsagent-common/user` | exit 0, 115 warning lines (one function takes 21 args, `agent/src/main.rs:842`) |
| `replay-cli.txt` | `obsagent replay tests/fixtures/slow-50ms.evlog` x3, then once with the summary shown | 3 identical md5s; `GET /slow 200 count=15 p50_ns=50506763`. No root needed. |
| `correctness-llm.txt` | `sudo bash scripts/correctness-llm.sh` (N=30, TOL_PCT=5), CRLF stripped first | 30/30 observed, worst error TTFB 0.49%, total 0.20%, tokens exact, PASS |
| `llm-truth.jsonl` | client-side ground truth written by `testdata/llm-probe.py` during that run | 30 rows |
| `llm-agent-tail.txt` | last two agent status lines from that run | `drops=0 sample_n=1 tls_unmapped=0` |

Note: the README quotes TTFB 0.14% / total 0.05% for the same gate. This run gave 0.49% / 0.20%. Both pass the 5% tolerance; the README figure is one run and is not the typical worst case.
