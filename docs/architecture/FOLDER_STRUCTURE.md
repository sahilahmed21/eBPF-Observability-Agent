# Folder structure (detailed)

This document explains **why** each directory exists and what belongs in it.

## Workspace crates

```
Cargo.toml          # [workspace] members: agent, ebpf, obs, obs-ebpf, common, testdata/*
rust-toolchain.toml # channel pins + components
```

### `common/`

Shared between eBPF (no_std) and userspace (std).

| Path | Purpose |
|------|---------|
| `src/lib.rs` | `obsagent`: event structs, `EventKind`, map keys and sizes |
| `src/record.rs` | `obs`: record layout |

**Rules:** only `#[repr(C)]` plain data; no heap; sizes must match on both sides; bump an explicit schema version when layouts change.

### `ebpf/`

Compiled to `bpfel-unknown-none` (or `bpfeb-*` on big-endian — we target little-endian first).

| Path | Purpose |
|------|---------|
| `src/main.rs` | All programs and maps |

**Rules:** no unbounded loops; use helpers for all pointer reads; keep stack tiny; put large buffers in per-CPU arrays / map values, not on the BPF stack.

### `agent/`

Userspace binary that loads BPF and serves CLI / export.

| Path | Purpose |
|------|---------|
| `src/main.rs` | Settings, load and attach, main loop |
| `src/decode.rs`, `src/ingest.rs`, `src/evlog.rs`, `src/replay.rs` | RingBuf records to events; record and replay them without root |
| `src/correlate.rs`, `src/reassemble.rs` | Per-connection state machine; 8 KiB buffer per fd |
| `src/http.rs`, `src/h2/`, `src/llm.rs` | HTTP/1.1, HTTP/2 with HPACK, streamed LLM calls |
| `src/dual_plane.rs` | TLS content joined with wire times |
| `src/agg.rs`, `src/http_agg.rs`, `src/metrics_registry.rs` | Latency histograms and counters |
| `src/identity.rs`, `src/cgroup_index.rs`, `src/k8s_index.rs`, `src/peer_cache.rs`, `src/service_map.rs` | Process to pod and service; edges |
| `src/filter.rs`, `src/sample.rs` | Which processes to watch; sampling under pressure |
| `src/policy.rs` | File and exec policy audit (detection only) |
| `src/profile.rs`, `src/stack_decode.rs`, `src/symbolize.rs` | CPU stacks on slow spans (off by default) |
| `src/export.rs`, `src/trace_export.rs` | OTLP metrics and traces |

### `obs/`, `obs-ebpf/`

Test receipts: a recorder that runs one command and lists the files its result depended on. Separate binary and
eBPF object, because it may not lose events. Also the auditor that tests receipts and a merge gate that uses them. See [merge-receipts.md](merge-receipts.md).

### `xtask/`

Stub, not part of the workspace. `agent/build.rs` and `obs/build.rs` compile the eBPF crates.

### `demos/`

Local targets for Milestone 1–4 validation. Not production code.

| Demo | Use |
|------|-----|
| `http-server/` | Injectable latency endpoints for correctness tests |
| `https-server/` | OpenSSL-backed TLS for Phase 3 |
| `microservices/` | Multi-process call graph for Phase 4 service map |

### `deploy/`

| Path | Purpose |
|------|---------|
| `Dockerfile` | Multi-stage: build BPF + musl agent → distroless/scratch |
| `k8s/daemonset.yaml` | hostPID, caps, BTF mounts |
| `k8s/rbac.yaml` | Least-privilege K8s API access for pod naming |
| `grafana/dashboards/` | JSON dashboard for portfolio screenshots |

### `docs/`

| Path | Purpose |
|------|---------|
| `architecture/` | Stable design docs (this folder) |
| `design-notes/` | Interview-depth writeups |
| `verifier-rejection-log.md` | Append-only scar log |
| `overhead.md` | Measured overhead |
| `handoff/artifacts/` | Dashboard images and gate outputs |

### `results/`

Raw outputs behind measured numbers, one folder per measurement round.

### `scripts/`

Developer UX: BTF check, loadgen, overhead sampling. Keep these runnable without the full agent early (Phase 0).

### `tests/`

| Path | Purpose |
|------|---------|
| `correctness/` | Assert latency within tolerance vs injectable server |
| `fixtures/` | Captured byte prefixes / pcap-like samples for parsers |

## What not to put where

- Do **not** put HTTP parsing in eBPF (keep BPF dumb and bounded; parse in userspace).
- Do **not** put Tokio/async in `common` or `ebpf`.
- Do **not** commit large Grafana screenshots into `ebpf/` — use `docs/` or portfolio assets outside the hot path.
- Do **not** vendor kernel headers by hand if CO-RE + BTF can express the fields you need.

## Growth path

```
Phase 0–5:  demo (HTTP/1.1, OpenSSL TLS-only, kind metrics)
Phase 6:    writev/sendmsg + reassemble + deny-list + SockMeta v6
Phase 7:    agent/h2 (frames, HPACK subset, gRPC :path)
Phase 8:    SockIoTimes + TlsHandshake; dual-plane join
Phase 9:    OTLP traces + Grafana
Phase 10:   k3s real-node identity + Service ClusterIP dest join
Phase 11:   SAMPLE_N + vision95-load perf stat
Phase 12:   STACKS RingBuf + blazesym join; claim lock
```
