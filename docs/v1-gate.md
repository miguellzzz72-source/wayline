# The v1.0 release gate

Where Wayline stands against the v1.0 release gate (`spec/10` M6, `spec/00` §5). 0.1.0 is
the first stable release; 1.0 waits until every row below passes on the reference hardware.
This page records each target, the latest measurement, how it was taken, and the status.

**Last run:** 2026-10-07, `python3 bench/gate.py` at 60a2c30 (0.2.0 development), results in
`bench/results/20261007T140130Z-gate.json` (not committed; reproduce with the same command).

**Refreshed 2026-11-27:** only the container image row, from the `image` workflow's size gate
on `main` at 468846b. Every other row is still from the October 2026 runs (2026-10-03 to
2026-10-18) and hasn't been measured again since.

## How it was measured

- **Host:** the development laptop (AMD Ryzen 5 5500U, WSL2, 4 cores / 8 threads, 7.6 GiB).
  The server ran on CPUs 0–3 (two physical cores, `taskset`) with 4 workers; dnsperf ran on
  CPUs 4–7 (the other two). They don't share a core, but they do share caches, memory
  bandwidth, and WSL's scheduler.
- **These are dev-host numbers.** The gate needs the load generator on separate hardware and
  the 4-core reference machine (`spec/09` §2–3). Throughput here is conservative (two
  physical cores, not four). Tail latency is not trustworthy here: WSL's scheduling puts
  millisecond spikes into the client's measurements.
- **Lists:** the first 1,000,000 and 2,000,000 unique names of the fixed bench snapshot
  (`bench/lists/`: HaGeZi Pro and TIF, OISD big, AdGuard DNS, StevenBlack), as plain lists.

## Performance and footprint (`spec/00` §5)

| Target | Gate | Measured | Status |
|---|---|---|---|
| Cache-hit throughput, 4-core x86-64 | ≥ 150k qps at < 1 % loss | 170.6k qps, 0 % loss (median of 3; 2 physical cores) | ✅ pass (dev host) |
| Cache-hit throughput, Raspberry Pi 4 | ≥ 25k qps | not measured | ⏳ needs a Pi 4 that isn't serving the home network |
| Added latency, cache hit (p99 at 50 % load) | ≤ 250 µs | T10.5 (2026-10-18): load from the build VM against a temporary pod on the homelab node (4 CPUs, 1M names; `bench/remote.py`), 56.8k qps (half of the 113.7k it sustained), 0 lost: **99.999 % of queries answered within 250 µs by the server** (`wayline_query_duration_seconds`; p99 in the ≤ 50 µs bucket). End to end, through the network between the machines (0.7 ms RTT), dnsperf's p50 was 199 µs and p99 4.9 ms | ✅ pass |
| Added latency, blocked answer (p99 at 50 % load) | ≤ 250 µs | same setup, 52.4k qps (half of 104.8k), 0 lost: **99.999 % within 250 µs** (p99 ≤ 50 µs); end to end p50 187 µs, p99 455 µs | ✅ pass |
| Idle RSS, no lists | ≤ 20 MiB | 13.7 MiB 40 s after start, 16.1 MiB after 3 min (the shipped musl build, T10.2, `bench/memprobe.py`; 22.7 MiB before) | ✅ pass |
| RSS, 1M blocked names + 100k cache entries + telemetry | ≤ 64 MiB | 60.0 MiB 40 s after the fill, 60.9 MiB after 3 min; peak 97.5 MiB during the compile (the shipped musl build; 71.4 MiB and a 170 MiB peak before T10.2's last step, 130.4 MiB at its start) | ✅ pass |
| Compressed container image | ≤ 16 MiB per arch | amd64 15.39, arm64 14.63, arm/v7 15.00 MiB (2026-12-07: the `image` workflow's size gate on PR #188, the move to `aws-lc-rs`, ADR-247; `main` just before it: 14.72, 14.02 and 14.65). Earlier numbers, for history only: amd64 13.63, arm64 12.97, arm/v7 13.52 MiB (2026-11-27, `main` at 468846b: the `image` workflow's size gate, `deploy/image/size.py`; 11.1, 10.6 and 11.0 MiB at 0.1.0) | ✅ pass on the branch (measured again on `main` after the merge) |
| List recompile, 2M names, Pi 4 | ≤ 8 s, p99 regression ≤ 10 % during the compile | Pi 4 (2026-10-17, the gate's 2M names, `compile_bench`, bench build): **11.8 s on 1 thread** (the recompile default; 14.2 s before T10.3's parser fast path), 9.7 s on 2 threads; building the FST alone takes 8.1 s on one Pi core. p99 under a recompile on 4 cores (VM, `bench.py swap --server-cpus 0-3`): 44 → 49.5 µs on 1 thread, 40.5 → 54 µs on 2 . Since ADR-145 a recompile's rules answer before the FSTs are written: 1.98 s into a 4.55 s one-thread compile of 2.74M real names on the VM ; on the Pi 4 (2026-10-17, the gate's 2M names, one thread): **the new rules answer at 4.7 s** (4.77 and 4.71 s), the compile finishes at 12.8 s in the background | ✅ pass |
| Cold start to serving, snapshot on disk | ≤ 500 ms | 52 ms until a blocked name is answered blocked over DNS, 1M names (median of 5, the shipped build, `bench/coldstart.py`); the lookup index follows at about 0.5 s, blocking through the FST walk until then. A cluster replica in CI: ≤ 500 ms | ✅ pass |
| Query-log search, 30 days / 50M rows, Pi 4 | ≤ 2 s | every query in the suite under 2 s (T3.2, 2026-10-03) | ✅ pass (re-run before 1.0) |
| Config propagation, primary → all nodes incl. a cross-site Pi | ≤ 5 s p95 | under 5 s on loopback in CI (single samples). Live, homelab primary → Pi (read from both nodes' logs, nothing changed): 17 and 32 ms in steady state, 2.2 s for a version published while the primary restarted (3 versions so far; the primary's log covers only its current pod) | ⏳ p95 needs more versions: re-read in a few days |
| DNS availability with the primary down | 100 % | 100 % of a steady load while the primary is killed (CI, `deploy/cluster/e2e.sh`) | ✅ pass |
| Primary failover with a witness | writes back ≤ 30 s | elected within 30 s, 100 % DNS answered (CI, `deploy/cluster/failover-e2e.sh`) | ✅ pass |
| Telemetry loss under sustained load | 0 % for counters and histograms | 0 dropped; 2,475,363 events for 2,475,363 queries at 75 % of max | ✅ pass |

On the live Pi 4 (2.7M blocked names from the cluster's lists, a small cache), the process
used 82 MiB (97 MiB peak) on 2026-10-07 before the T10.2 work and 49.6 MiB (68 MiB peak) after
it (edge 185). The project's earlier "about 60 MB" figure was out of date; the published
figure is now about 50 MB.

## The rest of the gate

| Item | Status |
|---|---|
| All P0 requirements pass | ✅ checked (T10.6, `docs/v1-requirements.md`, kept current by CI): all 73 have tests or evidence, 66 with named tests; NFR-005's supply-chain items done in T10.10 (ADR-146) |
| Comparative benchmark report published | ✅ decided (owner, 2026-10-17): Wayline publishes its own numbers and the exact method (hardware, load, corpus) so anyone can reproduce or compare them; no side-by-side with other resolvers |
| Security review of sign-in, the cluster, and the parsers | ✅ done (T10.7, `docs/security-review.md`): 17 findings fixed with regression tests (2 high, in the cluster channel); accepted items and missing fuzz targets listed there |

## Next

Tracked as M10 in `spec/10-roadmap-and-tasks.md`. Left: Pi 4 throughput (needs a Pi that isn't
serving the home network) and the cross-site config propagation p95 (read from the live nodes'
logs once more versions have been published).
