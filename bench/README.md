# bench/ — performance harness (NFR-001, `spec/09` §2)

```sh
make bench-smoke                 # cache-hot + miss-heavy, one run each (~40 s)
make bench-full                  # every available corpus, 3 runs, 25/50/75% load points
make bench-transports            # cache-hot over UDP, TCP, DoT, and DoH (T9.13)
make bench-dnssec                # DNSSEC validated misses, 0/5/20 ms per upstream question
bench/run.sh smoke --baseline bench/results/<main>.json   # fail on > 5% regression
python3 bench/bench.py compare base.json new.json         # compare two result files
bench/run.sh smoke --target 192.0.2.53:53                 # bench any running DNS server
```

Requires `dnsperf` (DNS-OARC, `apt install dnsperf`) and Python 3.10+ (standard library only). The DoH runs need `h2load` (`apt install nghttp2-client`, or `H2LOAD=/path/to/h2load`) and `openssl` for the throwaway certificate; without h2load they're skipped.

## What a run does
1. Generates the corpora with `corpus.py` from fixed seeds into `bench/corpora/` (git-ignored;
   the same seed always yields the same file, and its SHA-256 is recorded in the results).
2. Starts `stub_upstream.py` on `127.0.0.1:5301`: a fake authoritative server that answers
   A/AAAA with deterministic addresses from the RFC 2544/5180 benchmarking ranges (TTL 3600)
   and everything else with NODATA + SOA. `--upstream-delay-ms 20` stands in for netem.
3. Starts `wayline run` (the `bench-fast` profile, thin LTO) on `127.0.0.1:5300` with 4
   workers and waits for `/readyz`.
4. For each corpus: a warmup run, a saturating dnsperf run (throughput), then fixed-rate runs at
   a share of that maximum (latency; `00 §5` gates p99 at 50% load). Saturated latency is
   mostly queueing inside dnsperf and the socket buffers, so don't read it as server latency.
5. Writes `bench/results/<UTC timestamp>-<mode>.json` and fails on > 1% loss or, with
   `--baseline`, on a qps drop or p99@50% rise beyond `--tolerance` (default 5%).

## Corpora
| Corpus | Status | Shape |
|---|---|---|
| `cache-hot` | ready | 10k names, Zipf s=1.0, 62% A / 30% AAAA / 8% HTTPS |
| `miss-heavy` | ready | unique names, each sent once at a fixed 2000 qps (upstream path latency) |
| `blocked` | needs lists | names sampled from `bench/lists/*.txt` (plain or hosts format) |
| `realistic-home` | needs lists | home mix: Zipf cache-hot names, blocked names, and unique misses |

`bench/lists/` holds the fixed blocklist snapshot (HaGeZi Pro + OISD big + StevenBlack). It's a
downloaded artifact, not in git.

## Swap under load (T2.7)
`bench.py swap` checks that a filter recompile doesn't disturb queries. It starts the server with the lists in `bench/lists/*.txt` plus a small `swap.txt`, then runs the `realistic-home` corpus at a fixed rate (`--rate`, default 20k qps) in pairs of windows: a quiet one, and one where a recompile is triggered `--at` seconds in. The order alternates each round to cancel drift. `--trigger list` (default) rewrites `swap.txt` and sends `SIGUSR1`; `--trigger reload` adds an inline list and sends `SIGHUP`. It fails if the median p99 over rounds rises more than `--max-regression` (10%), or on any lost query, SERVFAIL, or server exit. The server log is saved as `swap-server.log` in `--out`. `--compile-threads` overrides `[filter] compile_threads`.

```sh
python3 bench/bench.py swap --rounds 10 --rate 20000
```
Run it on a machine with spare cores (the homelab, not the Pi). Quiet-window p99 varies a lot between rounds on a shared host, so use at least 8 rounds.

## Transports (T9.13)
`bench/run.sh transports` runs the cache-hot corpus over each transport against one node that also listens for DoT (5853) and DoH (5443) with a throwaway self-signed certificate. Results are labeled `cache-hot`, `cache-hot/tcp`, `cache-hot/dot`, `cache-hot/doh`; `--transport` picks some (`--transport dot --transport doh`), and works with any mode.

- UDP, TCP, and DoT come from dnsperf (`-m tcp|dot`). Its second histogram for stream transports (connection setup) is left out of the percentiles.
- DoH comes from h2load, with the corpus as RFC 8484 GET URLs (`?dns=`, ID 0), `outstanding / clients` streams per connection, and percentiles from its per-request log. dnsperf's own DoH client managed only a few dozen queries a second here (about 40 ms each even one at a time, while curl got 175 µs from the same listener), so it measured the client, not the server. h2load reports HTTP statuses, not DNS rcodes.
- A run on one machine (WSL, 8 threads, loopback, 2026-10-06): UDP 199k qps, TCP 229k, DoT 92k, DoH 148k, all without loss; p99 at 50% load 0.9, 2.7, 3.0, and 2.6 ms. The load generators share the CPU with the server, so compare transports within a run, not with other machines. A home network's few hundred queries a second are far below any of these.

## DNSSEC validated misses (NFR-001, DNS-011)
`bench-smoke` runs with validation off and its stub upstream signs nothing, so it never reaches the validator. Two checks cover validated cache misses instead. Both use the offline DNSSEC harness (`crates/wayline-upstream/tests/dnssec_offline.rs`): a fake upstream that serves a signed test root with signed and unsigned zones below it, whose key is the trust anchor. They call `Validator::resolve` directly, so the listener, the answer cache and the client's wait aren't part of them.

**The question budget** (`dns_011_offline_question_budget_*`) is a golden table of the upstream questions `Validator::resolve` asks per shape (after an insecure verdict without an answer, the pipeline's own unvalidated fetch is not counted): secure answers (cold, warm, a signed NXDOMAIN, one proven from cached NSEC records), insecure answers under a signed top-level domain, NXDOMAIN in unsigned zones 2, 5 and 10 labels deep, ADR-188's CNAME chains (link by link, and in chain order), and bogus answers. Each shape runs on a fresh validator after its warm-up questions, which aren't counted. It runs with the workspace tests, so CI checks it on every change, and it has no timing in it. A change that asks more or fewer questions fails it: the test prints the new table (`--nocapture`), and the change updates the numbers and says why.

**The timing bench** (`bench/run.sh dnssec`, or `make bench-dnssec`) runs the same shapes with each upstream answer held back by 0, 5 and 20 ms in turn. A relay in front of the fake upstream delays every answer on its own, like a network round trip, so lookups sent at once are answered at once. Only the shape's own question is timed and delayed: its warm-up runs without delay. The fake upstream and the relay run on a thread of their own. The bench prints a header with the binary's path and build (optimized, or with debug assertions), then p50, p90 and p99 per shape and delay, with the questions counted. A row looks like this (times left out):

```
secure-cold              hop  5 ms:   50 samples      6 questions      6 packets  peak 1  depth 6  failed 0 of 51  prefetch 0/0/0/0  p50 … µs  p90 … µs  p99 … µs
```

`questions` are the validator's own count (`wayline_dnssec_questions_total`); `packets` are what the relay in front of the fake upstream got, which is more when the group asks a question again (a hedged or retried attempt); `peak` is the most questions in flight at the relay at once; `depth` is the longest chain of dependent questions (a question's depth is 1 plus the largest depth among the answers already sent back when it arrived: exact when each question waits for the one before and the answers take long against the validator's own work, so read it from a run with a hop of about 15 ms; at 0 ms the validator's own work decides); `failed` counts the samples that didn't end with the verdict the budget says; `prefetch` is the validator's plan of the last sample, `asked/used/skipped/late` summed over its types (ADR-230; `0/0/0/0` with `DNSSEC_BENCH_PREFETCH=0`): `asked` minus `used` is what the plan asked that the validation didn't need.

It is the ignored test `dns_011_offline_validated_miss_timing`, built with the `bench-fast` profile. It never fails on time. It fails, after printing every row, when a shape ends with another verdict or another question count than the budget's: such a row is marked `(budget N)` or with the verdicts that differed, since a count that changes with a delay is a finding. It also fails when no shape matches `DNSSEC_BENCH_ONLY`, and `bench/run.sh` refuses a binary that doesn't hold the test. Settings, all optional:

| Variable | Default | |
|---|---|---|
| `DNSSEC_BENCH_HOPS_MS` | `0,5,20` | the delays per upstream question, in turn |
| `DNSSEC_BENCH_SAMPLES` | `50` | timed questions per shape and delay, each on a fresh validator, after one untimed one |
| `DNSSEC_BENCH_HOP_ZONES` | | delays by zone in place of `DNSSEC_BENCH_HOPS_MS`, as `v.t=300,t=12,.=12`: a question takes the entry of the longest zone its name lies in, a DS question the entry of its parent's zone, a name in no listed zone no delay; one run |
| `DNSSEC_BENCH_DROP_PCT` | `0` | drop this share of the answers, seeded by `DNSSEC_BENCH_SEED` (`1`): whether an answer is dropped depends on the seed, the number of the sample, the question and how many times it was asked, not on the order the answers come in. Every sample of a run has drops of its own, and the same seed drops the same answers in every binary (a comparison of two binaries is paired). A run with loss prints `failed n of m` and checks neither verdicts nor question counts |
| `DNSSEC_BENCH_RECURSOR_MODEL` | `0` | `1` prints `model`: the packets a recursive upstream would send, 1 for each question and, for an NS question, 1 plus the labels of its name below its zone's apex, at most 10 |
| `DNSSEC_BENCH_BURST` | | for the burst row (below): how many names are asked at once (the row runs instead of the shapes; `100` when the test is run by name) |
| `DNSSEC_BENCH_PREFETCH` | `1` | `0` times the validator with its prefetch off (ADR-230): the control of a run |
| `DNSSEC_BENCH_ONLY` | | only the shapes whose label contains this text: a substring match (`secure-cold` also matches `insecure-cold`), one text per run |
| `DNSSEC_BENCH_BIN` | | an absolute path to a test binary built before (below), instead of building one |

With the defaults a run takes about 7 minutes on the build machine, three quarters of it at 20 ms.

**The burst row** (`DNSSEC_BENCH_BURST=500 bench/run.sh dnssec`, the ignored test `dns_011_offline_validated_burst_timing`) asks that many distinct names, `nNNN.nx.v.t. A`, at once of one cold validator whose `t.` keys are cached, at each delay. It prints the wall time, the p50 and p99 of one validation, the validator's questions, the packets and the most in flight at the relay, and the process's resident memory before and after. It checks only that every name ends insecure.

To compare commits, build each variant once and run the binaries in rotation, with a second copy of the baseline as the control (see `site/dev-budgets.html`). The baseline is the commit that brought this harness (a change under test then has the same harness): the test binary of an older commit carries the older harness, without some of the settings and columns above, and `bench/run.sh` refuses it.

```sh
git checkout <harness commit> && cp "$(bench/run.sh dnssec --build-only)" /tmp/dnssec-A
git checkout <change> && cp "$(bench/run.sh dnssec --build-only)" /tmp/dnssec-B
cp /tmp/dnssec-A /tmp/dnssec-C                       # the control: the same binary as A
for round in 1 2 3 4 5; do for v in A B C; do
  DNSSEC_BENCH_BIN=/tmp/dnssec-$v bench/run.sh dnssec > /tmp/dnssec-$v-$round.txt
done; done
```

The prefetch (ADR-230) has a control of its own: the same binary of the change with `DNSSEC_BENCH_PREFETCH=0`, in the rotation beside B (`for v in A B Boff C`, with `bin=/tmp/dnssec-B pf=0` for `Boff` and `DNSSEC_BENCH_PREFETCH=$pf` in the command), so that what the switch makes of a row is told apart from what the rest of the change does.

With loss, one run is one pattern of drops per sample: for a distribution, run one sample per seed and put the seeds together afterwards (a dropped answer costs a query budget, so allow the time):

```sh
for seed in $(seq 1 200); do for row in secure-cold nx-u-depth-5 nx-v.t-depth-10 cname-secure cname-three; do
  DNSSEC_BENCH_DROP_PCT=5 DNSSEC_BENCH_SEED=$seed DNSSEC_BENCH_SAMPLES=1 DNSSEC_BENCH_HOPS_MS=20     DNSSEC_BENCH_ONLY=$row DNSSEC_BENCH_BIN=/tmp/dnssec-$v bench/run.sh dnssec
done; done
```

Read it with care:
- The delays come from Tokio timers, which round up to the next millisecond, so a 5 ms hop takes a little over 5 ms. With a delay, a shape's time is mostly its questions times the delay. The question count is in the budget test already; the timing adds what the validator itself costs on top of it.
- At 0 ms the time is CPU and loopback: the place to see a change to the validator's own work.
- Of 50 samples, p99 is the largest and p90 the 45th. One untimed sample per shape and delay runs first and is discarded, so that a one-time cost in the process (lazy setup, cold caches) isn't the largest sample. For a steadier tail, take more samples of fewer shapes and delays (`DNSSEC_BENCH_ONLY`, `DNSSEC_BENCH_HOPS_MS`).
- The question budget test pins the counts; the bench checks its own count of every sample against the budget at each delay.
- These numbers compare commits on one machine. On a shared host, judge only by the spread of the control. They aren't numbers to quote.

## The v1.0 gate (T10.1)
`bench/gate.py` measures the `spec/00` §5 gates one machine can: idle RSS, cache-hit throughput and p99 at 50 %, telemetry loss at 75 %, blocked-answer p99 and RSS with 1,000,000 blocked names and 100,000 cache entries, cold start with the snapshot on disk, 2,000,000-name compile and recompile, and the published image's size. The server runs on `--server-cpus` (default 0-3) and dnsperf on `--client-cpus` (4-7) so they don't share a core. It writes `bench/results/<UTC>-gate.json` and prints a Markdown table; `docs/v1-gate.md` keeps the latest results with the gates measured elsewhere.

```sh
python3 bench/gate.py --duration 20
```
Same-host tail latency isn't trustworthy (the client's scheduling shows up in its p99); the latency gates need the load generator on separate hardware.

## Where memory goes (T10.2)
`bench/memprobe.py` starts the server like `gate.py` and prints RSS split by mapping (heap, the binary's own pages, mapped files, stacks) next to the server's counters (cache bytes and entries, lookup index bytes), idle and with `--names` blocked names and `--fill` cache entries. `--extra` appends config (`'[telemetry.qlog]\nenabled = false'`) to see what a feature costs; `--bin` measures another build, such as a release binary. `cargo test --release -p wayline-cache --test footprint -- --nocapture` reports the cache's own heap per entry.

`bench/heapprof.py` finds which code holds the heap: build with the development-only `dhat-heap` feature (and symbols), and it sends `--fill` unique names, stops the server cleanly, and prints the allocation sites holding the most at the heap's peak, by their first Wayline frames.

```sh
CARGO_PROFILE_BENCH_FAST_STRIP=false CARGO_PROFILE_BENCH_FAST_DEBUG=1 CARGO_TARGET_DIR=target/heapprof \
  cargo build --profile bench-fast -p wayline --features dhat-heap
python3 bench/heapprof.py --bin "$PWD/target/heapprof/bench-fast/wayline" --fill 100000
```

## Sustained load with telemetry (T3.1)
`bench.py sustain` runs one corpus at a fixed rate (`--rate`, default 100k qps) for `--duration` seconds (default 60). It passes only if `wayline_telemetry_dropped_total` doesn't move, no query is lost, and the event count covers every answered query. It prints a JSON summary (qps, latency, queries, events, drops, RSS) on stdout.

```sh
python3 bench/bench.py sustain --rate 100000 --duration 60
```
The load generator needs spare cores beyond the server's workers; run it on the homelab, not the Pi.

## Results JSON (schema 1)
Top level: `mode`, `started`, `git` (rev, dirty), `host` (cpu, cores, arch, kernel), `tools`,
`params`, `server` (version, workers, `ready_ms`, `idle_rss_kib`, `peak_rss_kib`), `runs[]`, and
`summary` (per-corpus medians). Each run has `qps`, `sent/completed/lost`, `loss_pct`, `rcodes`,
`latency_us` (avg/min/max/stddev/p50/p90/p99/p999, from dnsperf's latency histogram, upper bucket
edge), server `rss_kib`/`peak_rss_kib`/`cpu_pct`, and `at_load.{25,50,75}`.

## Reading the numbers
Running dnsperf on the same machine as the server shares CPUs and caches. Those numbers are fine
for comparing commits on one machine. Release gates (`00 §5`) need the load generator on separate
hardware, as in the `09` hardware matrix. Only numbers from this harness may be quoted in the
README or the site (`09` §3).

Not yet: `resperf` ramp for max qps at < 1% loss, cgroup `memory.peak`, `flamethrower` for DoT/DoH,
the `compare/` stack (Pi-hole, Technitium), and the Pi 4 runner.
