# Overhead ladder, attempt 1 (2026-12-10): INVALID, kept as a diagnostic

Script: `scripts/overhead-ladder.sh 3 30 A B C D` at `b89d98e`, binary sha256 `b1cb86074fa6d11d`, kernel 6.18.58 (WSL2), k3s node.
Only two runs completed. **Neither is a valid measurement and neither number may be quoted.**

| Run | Agent CPU, % of one core | HTTP rate achieved (target 500) | gRPC rate (target 200) | Why invalid |
|---|---|---|---|---|
| A-rep1 | 33.9 | 267.5 | n/a | load target missed |
| B-rep1 | 47.5 | 203.1 | 199.7 | load target missed; the agent then ignored SIGINT for ~1 h and blocked the script |

What this attempt found:

1. **The HTTP load generator under-delivered** (267 and 203 rps of 500, 100% success). The November parser could not read vegeta's rate (it printed `http_rps=throughput]`), so November never checked achieved HTTP rate either. Its table reports success ratio only.
2. **The agent did not exit on SIGINT** in B-rep1; its log kept growing for about an hour until the task was killed. The script now sends SIGKILL after 15 s and records `STOP_TIMEOUT`.
3. **`bpf_agent_pct=0.0` is a script bug, not a measurement**: this bpftool build (v7.7.0) has no `pids` support, so attribution by pid matched nothing. The script now attributes by the program ids that appear when the agent loads. `bpf_all_pct` (20.6, 30.6) is the sum over every BPF program on the node.
4. Not a cause here, but recorded: from 15:53 UTC, five `chronos-sim` processes from another project ran in the same WSL VM at ~80% of a core each. Both runs above finished at 15:16, before that.

`summary.txt` is the output of `python3 scripts/overhead-ladder-summary.py results/phase-1/overhead/attempt1-invalid`.
