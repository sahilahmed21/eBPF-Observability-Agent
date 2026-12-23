# eBPF Observability Agent

**Zero-instrumentation** HTTP/gRPC observability for Linux nodes — reconstruct latency and a live service map from kernel syscalls and OpenSSL uprobes, with **no application SDK**.

Built in **Rust + [Aya](https://aya-rs.dev/)** (eBPF). Deploys as a Kubernetes **DaemonSet**. Exports **OpenTelemetry** (OTLP) metrics and sampled traces.

---

## Results at a glance

Validated on **WSL2 + k3s** (August 2026 gates; which kernel each result was measured on is listed under Limitations):

| Capability | Result |
|---|---|
| HTTP / HTTPS latency | Injectable `/slow` **50 ms** → observed p50 ≈ **50.7 ms** |
| gRPC / HTTP/2 | Cleartext gRPC + OpenSSL HTTP/2 gates **PASS** |
| Dual-plane TLS | Content latency + wire timing join; handshake via `SSL_do_handshake` |
| Service map | Named edge **`demo/frontend` → `demo/api`** on a real node |
| OTLP + Grafana | Metrics + sampled traces scraped end-to-end |
| Overhead (pin load) | HTTP **500/s** + gRPC **~200/s** on WSL2 + k3s → agent **~11–23%** of one core plus **~8–17%** in-kernel BPF time (2026-11 re-measurement on kernel 6.6; August's own protocol, 60 s × 3, gave a mean 17.6%; the August ~87% was **retracted**, see `docs/overhead.md`). **Not yet reproduced at HEAD:** the script is now committed (`scripts/overhead-ladder.sh`), but its first rerun on 6.18 missed the load target and is labelled invalid (`results/phase-1/overhead/`) |
| Overload | RingBuf drops visible; sticky sampling engages (`sample_n=2`); RSS stable |
| CPU profiles | Optional join of stacks onto slow spans (`OBSAGENT_PROFILE=1`) |

> Overhead is **measured**, not aspirational. This project does **not** claim “under 2% CPU.”

**August 2026 definition of done (historical):** [docs/GOALS-AND-SUCCESS.md](docs/GOALS-AND-SUCCESS.md). Its overhead figure is retracted; current evidence is in `results/`.

![Grafana dashboard](docs/handoff/artifacts/grafana-vision95.png)

---

## What it does

APM SDKs require changing every service. This agent attaches to the **kernel** and **libssl** instead:

1. **Capture** — syscall tracepoints (`connect`/`accept`, `read`/`write`/`writev`/…) and OpenSSL uprobes (`SSL_read`/`SSL_write`, handshake).
2. **Transport** — compact events on a **RingBuf**; under pressure, **drop + counter** (never block the kernel).
3. **Reconstruct** — pair requests/responses with a `(process, fd)` state machine (HTTP/2 adds `stream_id`); parse in userspace.
4. **Export** — per-route latency histograms, service-map edges, OTLP metrics/traces; optional CPU stacks on slow requests.

```
  Apps (no SDK)                    Linux kernel (eBPF)                 Agent (userspace)
 ┌──────────────┐                 ┌──────────────────┐               ┌────────────────────┐
 │ HTTP / gRPC  │──syscalls──────►│ Tracepoints      │──RingBuf─────►│ Correlate + parse  │
 │ OpenSSL TLS  │──uprobes───────►│ + OpenSSL hooks  │               │ Service map        │
 └──────────────┘                 │ DROPS / SAMPLE_N │               │ OTLP → collector   │
                                  └──────────────────┘               └────────────────────┘
```

**Scope (honest):** OpenSSL 1.1/3.x plaintext path; not rustls/Go `crypto/tls`. Single-node DaemonSet model; not multi-cluster APM. Privileged host agent — treat as a trust boundary.

## Agent observability additions (2026-11)

Write-up with the numbers and the failures: [`docs/blog-observing-agents-with-ebpf.md`](docs/blog-observing-agents-with-ebpf.md).

Measured on WSL2, loopback, no k3s; kernel 6.6 (November 2026) unless a row says 6.18 (December 2026). Reproduce with the scripts named below.

| Capability | How it is verified | Result |
|---|---|---|
| Replayable pipeline | `obsagent replay <file>` over a real capture, `tests/fixtures/slow-50ms.evlog` (no root) | 15 exchanges, p50 50.5 ms; live agent on the same run: 15, 50.5 ms; 20 replays identical |
| Record with redaction | `OBSAGENT_RECORD=<path>` (mode 0600) | `authorization`, `cookie`, `x-api-key` header values overwritten before write; HTTP/2 header blocks are **not** redacted |
| Loss behaviour | unit test over replay: drop 0/10/50% of records | exchanges recovered = exchanges whose request and response records both survive |
| Streamed LLM calls (SSE, HTTP/1.1) | `scripts/llm-gate-repeat.sh` (runs `scripts/correctness-llm.sh` 10 × 30 calls vs client-side timing), kernel 6.18 | **all 30 calls captured and within the 5% tolerance in 4 of 10 runs.** Five runs missed 13-17 calls each with ring-buffer drops (84-287); one run had a TTFB error of 5.9%. In the 5 runs with every call captured: per-call TTFB error p50 0.35%, max 5.9%; total p50 0.13%, max 1.1%; token counts exact (`results/phase-1/llm/summary.txt`). An earlier single run reported 0.14% / 0.05%; exported as OTLP `chat` client spans with `gen_ai.usage.*_tokens` (unit-tested, not yet checked against a live collector) |
| Policy audit (detection only) | `scripts/correctness-policy.sh`, `OBSAGENT_FILEOPS=1 OBSAGENT_POLICY=<rules>` | 5/5 canary violations detected, 0 unexpected, 5 benign scenarios |
| Unit tests | `./scripts/wsl-run.sh test-common` and `test-agent`, kernel 6.18 | 22 + 192 pass |

Scope notes: LLM capture works on HTTP/1.1 chunked SSE over cleartext sockets and over OpenSSL for clients whose SSL object is bound to a socket; it did **not** capture an asyncio (`httpx`) TLS client, whose memory BIO has no socket fd. On one host the upstream server's own view of the same call also appears as a second, shorter span. A cross-check against the Atlas gateway's records (30 of 30 calls joined, tokens exact where present) is in [`docs/atlas-crosscheck.md`](docs/atlas-crosscheck.md). The capture sees only the first 256 B of each read, so a cut-off usage object gives `None`, never `0`. The policy audit has 5 labeled scenarios, deny-prefix/deny-basename rules only, and no process-tree scoping; the `openat`/`execve` probes fire for every captured process and cost about 1.8 µs per `open` plus agent CPU (a 1.2 M-open loop ran about 44% longer than with the agent without them), so scope them with `OBSAGENT_COMM_ALLOW`; details in `docs/overhead.md`.

## Test receipts and a merge gate: `obs`

A second program in this repo. `obs` runs a test, records every repo file its result depended on, and writes a receipt.
While those files are unchanged, the result still holds and the test need not run again. A merge gate uses receipts to
skip tests; any lost event makes a receipt void, never wrong. Details and all measurements:
[`docs/architecture/merge-receipts.md`](docs/architecture/merge-receipts.md).

| Question | Measured (2026-12-23, WSL2 kernel 6.18) |
|---|---|
| Do receipts miss inputs? | 3,262 audits on 6 repos (Python, Node.js, Rust), 0 misses; planted misses noticed 321 of 321 times |
| What does reuse save? | 40 real commits each: **72.3% fewer** test-file runs on OpenTelemetry Python, **26.5%** on Click |
| Did the gate skip a test that then failed? | **Yes: 4 of 125 failures** in full runs of OpenTelemetry, 0 on Click. All 4 are one test with a 2-second limit that also fails at random under load. The goal was 0, so it was **not met** |
| Does the gate survive crashes? | Killed at every step and at random moments, 51 of 51 cases pass |

It needs root, `bwrap` and cgroup v2, and has run on one kernel only. Whoever can write to the gate's clone or read its
secret can merge anything, so do not use it in production without a security review.

---

## Limitations

- **Overhead is environment-dependent and not yet characterised on a production-like node.** On a WSL2 k3s node at 500 HTTP + 200 gRPC rps the agent used ~11–23% of one core (1–2 runs per config, drops in some) and in-kernel BPF time added ~8–17% on the applications' CPUs. An August figure of ~87% could not be reproduced and is retracted. The November ladder was run from an uncommitted script whose parser could not read the achieved HTTP rate; that script is now committed with fixes, and its first rerun (kernel 6.18) delivered only 203-267 of the 500 HTTP rps, so it produced no valid number yet. Details and what was not tested: [`docs/overhead.md`](docs/overhead.md).
- **Latency ends at response headers**, so a streamed response is measured to its headers, not its last byte.
- **Capture is a 256 B prefix** of the first iovec per syscall; no `io_uring` or `sendfile` probes.
- **OpenSSL only.** No Go `crypto/tls` or rustls. OpenTelemetry's eBPF Instrumentation (OBI) covers more TLS stacks and protocols; this project is a learning-grade agent, not a replacement for it.
- **No trace propagation.** Each exchange is a root span; the service map shows edges but spans are not parent/child linked.
- **Events are lost under ring-buffer drops, and so are LLM calls.** In one `scripts/correctness-llm.sh` run with OTLP on, on a busy k3s node, the agent saw 13 of 30 streamed calls. Its own counters showed why: `drops=3765` from start-up, `SAMPLE_N 1 -> 2 (drops_delta=3765)`, `sample_n=2`; a call whose request or response events are dropped or sampled out is never reconstructed. Three later runs on the same host saw 30 of 30 (their drop counters were not recorded). In 10 repeated runs on kernel 6.18 (December), 5 lost 13-17 of 30 calls, each with non-zero `drops`; the 5 with `drops=0` lost none (`results/phase-1/llm/`). The agent reports the loss (`drops=`, `sample_n=` in its status line) but does not recover the missing calls; treat per-call counts as a lower bound whenever `drops` is non-zero.
- **Tested on WSL2 kernels only.** 6.6.114 (November 2026): overhead ladder, FILEOPS cost, policy audit, Atlas cross-check. 6.18.58 (December 2026, binary rebuilt at HEAD): unit tests, replay, LLM gate. The August gates (gRPC, HTTP/2, dual-plane TLS, OTLP/Grafana, profiles) have not been rerun on 6.18. No bare-metal or cloud kernel. Unit tests run in CI; the correctness gates need root and a BPF-capable host.

---

## Quick demo (Kubernetes)

**Needs:** Linux node with BTF (`ls /sys/kernel/btf/vmlinux`), Docker, `kubectl`, a cluster (kind / k3s / similar), and privileges for BPF.

```bash
# 1. Build the agent image
docker build -f deploy/Dockerfile -t ebpf-obs-agent:latest .

# 2. Load into the cluster (example: kind)
kind load docker-image ebpf-obs-agent:latest
# k3s: import with your usual ctr/nerdctl path

# 3. Deploy RBAC, collector, agent, demo apps
kubectl apply -f deploy/k8s/rbac.yaml
kubectl apply -f deploy/k8s/otel-collector.yaml
kubectl apply -f deploy/k8s/configmap.yaml
kubectl apply -f deploy/k8s/daemonset.yaml
kubectl apply -f demos/microservices/k8s.yaml

# 4. Watch the agent (headless metrics)
kubectl -n observability logs -f ds/ebpf-obs-agent

# 5. Scrape OTLP metrics via the collector Prometheus exporter
kubectl -n observability port-forward svc/otel-collector 8889:8889
# open http://127.0.0.1:8889/metrics  — look for http_* / obsagent_* series
```

You should see HTTP routes, latency percentiles, and edges such as **frontend → api** once traffic flows in the demo namespace.

**Capabilities (DaemonSet):** `CAP_BPF`, `CAP_PERFMON`, `CAP_SYS_PTRACE`, `CAP_SYS_RESOURCE`, `hostPID: true`, plus BTF / `/host/proc` / cgroup mounts. See `deploy/k8s/daemonset.yaml`.

---

## Local run (Linux / WSL2)

Build and run on a Linux host with BTF (WSL2 Ubuntu is the supported Windows path):

```bash
# Toolchain (once)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
rustup install stable && rustup install nightly --component rust-src
cargo install bpf-linker
sudo apt install -y build-essential clang llvm pkg-config

# From the repo (WSL helper strips CRLF and sets CARGO_TARGET_DIR)
./scripts/wsl-run.sh build
sudo ./scripts/wsl-run.sh smoke9          # OTLP path smoke (needs collector or skip)
# Correctness examples (root + BPF):
sudo ./scripts/wsl-run.sh correctness6    # writev + split-header latency
sudo ./scripts/wsl-run.sh correctness7-grpc
```

Headless agent against local traffic (after `./scripts/wsl-run.sh build`):

```bash
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/obsagent-target}"
sudo OBSAGENT_HEADLESS=1 RUST_LOG=info \
  "$CARGO_TARGET_DIR/release/obsagent"
# Optional: OBSAGENT_OTLP=1 OTEL_EXPORTER_OTLP_ENDPOINT=http://127.0.0.1:4318
# Optional: OBSAGENT_PROFILE=1   # CPU stacks on slow spans
```

---

## Stack

| Layer | Choice |
|---|---|
| eBPF | Aya (Rust, CO-RE / BTF) |
| Kernel | Linux **5.15+** with `/sys/kernel/btf/vmlinux` |
| Userspace | Rust, Tokio |
| Export | OTLP/HTTP → OpenTelemetry Collector → Prometheus / Grafana |
| Deploy | Kubernetes DaemonSet |

---

## Repository layout

```
agent/          # obsagent: userspace binary (drain, correlate, OTLP)
ebpf/           # its eBPF programs + maps
obs/            # obs: test receipts, auditor and merge gate
obs-ebpf/       # its eBPF programs
common/         # Shared #[repr(C)] event ABI
testdata/       # Deterministic HTTP / gRPC / writev probes
deploy/         # Dockerfile + DaemonSet / RBAC / collector
demos/          # Microservices manifest for the named-edge demo
scripts/        # Smoke, correctness, overhead, e2e helpers
results/        # Raw outputs behind the measured numbers
docs/           # Architecture notes, overhead table, security
```

---

## Security

The agent can observe **TLS plaintext** at the OpenSSL boundary and requires elevated capabilities. Deploy node-scoped with least privilege, redact sensitive headers before export, and treat the process as a high-value trust boundary. See [`docs/security.md`](docs/security.md).

---

## License

MIT OR Apache-2.0 (see workspace `Cargo.toml`).
