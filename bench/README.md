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

## Many source addresses (OBS-041)
dnsperf sends every query from one address (127.0.0.1), so anything the server keeps per client sees one client. `multisource.py` sends the same corpus from many sources at once: each source is a socket bound to its own address in 127.0.0.0/8 (Linux accepts any of them on the loopback interface; no setup, no root), and queries go round-robin over the sources at a fixed total rate.

```sh
python3 bench/multisource.py --target 127.0.0.1:5300 --sources 4096 --rate 100000 --duration 660 --workers 8
python3 bench/bench.py sources --sources 8 --rate 1000 --duration 5      # a functional check against the stack
```
It reads the corpora's own format (`--corpus cache-hot`, or `--queries FILE` with `name TYPE` lines), counts replies per source, and prints one JSON line: queries sent, replies, how many sources sent and how many got a reply, the loss, the achieved rate, and `lag_max_ms`, how far behind its schedule a worker fell (a worker that cannot keep up reports it; add `--workers`). The work is split over `--workers` processes, each with its share of the sources and the rate.

`--strict` makes the exit status say whether the run was a measurement: every source sent and got a reply, nothing errored, the rate reached `--min-rate-pct` (default 99) of `--rate`, no worker fell more than `--max-lag-ms` (50) behind its schedule, and no more than `--max-loss-pct` (0.1) of the queries went unanswered. A worker that dies (out of file descriptors, an address it cannot bind) stops the run within a second or two and the message names it. `miss-heavy` is refused: its names are meant to be sent once and the sender repeats the first 200,000 lines, so most of them would be cache hits; use `cache-hot`, or `--queries FILE`. Each source takes a file descriptor of its own: 8,192 sources over 8 senders is 1,024 each, so raise `ulimit -n` if the hard limit is lower.

`bench.py sources` starts the stub upstream and a server like the other modes, runs the sender, stops the server cleanly, and then reads the server's own query log (`wayline qlog search`): it passes when the log holds exactly as many distinct clients as there are sources and every source got a reply. It is a check that the sources reach the server, at a low rate; it is not a measurement.

A run that is meant to exercise something that happens once in 5 minutes needs more than `make bench-smoke`'s 40 seconds from one address: use at least two of those intervals (11 minutes or more) and as many sources as the table you are testing holds (4,096 for the per-client table of the analytics), against a binary built before the change, one built after it, and a second copy of the first as the control. `bench.py multi` does that run and measures the server:

### The multi-source run with the server measured (OBS-041)
```sh
python3 bench/bench.py multi --bin ~/bench/tt-B --label B --round 1 --privacy-level 0 \
    --sources 4096 --senders 8 --rate 100000 --duration 660 --keep-data ~/bench/data/B-L0-1 --out ~/bench/res
python3 bench/bench.py multi-report ~/bench/res          # the runs of a comparison (labels A, B, C; levels 0 and 2) against the rules
```
`multi` starts the stub upstream and the server (`--bin`, or `$WAYLINE_BIN`; `--server-cpus` and `--sender-cpus` pin them), warms the cache with the same load for `--warmup` seconds, and sends from `--sources` addresses at `--rate` for `--duration` seconds (defaults: 8,192 sources, 100,000 qps, 660 s, so that at least two 5-minute slots close; with more than 4,096 sources the per-client table refuses clients, and the stored sets say so). It reads the server's counters before and after (`wayline_queries_total`, `wayline_telemetry_events_total`, `wayline_telemetry_dropped_total`, `wayline_rollup_errors_total`), the server's CPU as a share of one core, and its peak RSS, keeps the server running `--settle` seconds (65) so the writer's next minute flush stores the last slot that closed, stops it cleanly, and reads the distinct-clients sets it stored in `rollups.db` through the store's own readers (the `client_sets` example of `wayline-store`, built with `cargo` unless `--sets-reader` or `$WAYLINE_SETS_READER` names one): how many slots closed, the sizes of the sets, their estimates, how many say `partial`, `capped` or `lossy`, and whether any hour or day row holds a count. `--keep-data DIR` keeps the run's directory (data, config, server log) in `DIR`; the check reads a copy, and once it has read it the query log (`data/qlog`) is removed from the kept directory, which is a few MiB (`rollups.db` and its files, the other state files, the config and the log) and is printed. The query log is on by default and capped at 2 GiB a data directory, and a run of 660 s at 100,000 qps fills it: each run needs up to 2 GiB of free disk while it runs (the temporary directory of a run without `--keep-data` is removed whole when it ends), and the 21 kept runs of a comparison about 100 MiB in all.

`--privacy-level` sets `[telemetry.qlog] privacy_level` (0 and 2 are the two that matter: at 2 and above no set is built and no row may hold a count of clients); `--ring-slots 1024` shrinks the event rings to their least size (about 40 ms of cover each), to see whether drops start sooner. Each run writes `<out>/<UTC>-multi-<label>-L<level>.json` (sender result, server numbers, the stored sets, the failures) and prints it, and exits 0 only if it passed:

- the sender: `--min-rate-pct` (99), `--max-lag-ms` (50), `--max-loss-pct` (0.01 here), every source sent and got a reply, no errors; a sender that dies fails the run with its message;
- the server: no drops, `events` at least `queries`, no rise in `wayline_rollup_errors_total`, still running, peak RSS under 256 MiB;
- the sets, at level 0 and 1 (`--expect-sets auto|none|N`): one stored set for every slot that had queries and closed (the slot's end, the 10 s grace and a flush of up to a minute) before the end of the run; none unreadable; the largest estimate within 10 % of `--expect-clients` (the sketch's standard error is 2.9 % at 4,096 clients and every run draws a new key, so 6 % would fail one correct run in twenty; auto: the sources, at most 4,096), and the largest stored set the dense 773 bytes when that is 1,000 clients or more; with more sources than the table holds, a set that says `capped`. At level 2 and above: no set and no hour or day row with a count. A binary without the table (the base commit) has nothing to check and is not failed for it.

One server runs at a time (fixed ports 5300, 5301, 9153). `multi-report DIR` groups the runs by level and label and applies the comparison's rules: A, B and C are the binaries they are meant to be (the `bin_sha256` of A and C is one file and B's another, B has a `client_sets` table and at least `--min-sets` (2) stored sets in each run at level 0, A and C have no table), with `--rounds` (3) runs of each label at each level, so that a B that is really A, a C that is not a copy of A and a single round fail instead of passing silently; every run passed; B's CPU within the spread of A and its copy C, plus 1 %; B's median final RSS (`server.rss_kib`) within the noise plus 512 KiB at level 0 and plus 256 KiB at level 2, where the noise is the larger of the gap between the medians of A and C and the range of all the A and C runs (the footprint of one binary flips between two allocator modes from run to run, so two medians of a few runs can agree by luck while single runs differ by tens of MiB), with median peak RSS printed as REPORT-only numbers next to it (a flat peak limit passes or fails by chance). When that noise is larger than the 512 KiB budget and B does not exceed the noise plus budget, `multi-report` prints `NEEDS-JUDGEMENT` ("not resolvable at this noise: needs the quiet measurement") instead of `PASS` or `FAIL`; a regression is only called when A and C agree closely enough to see it. The runs above the cap (`--sources 8192`) are judged by the same rule: run them in 2 or 3 rounds and give `--rounds 2` or `--rounds 3`; one run of each label is only noise. Runs too short to close two slots (a functional check) need `--min-sets 0`.

The close time is not measured by `multi`: it is the ignored test `obs_041_bench_drain_and_close_time_for_4096_clients` (`cargo test --release -p wayline-telemetry obs_041_bench -- --ignored --nocapture --test-threads 1`, on x86 and on the Pi). It prints the close alone and the closing tick, which is the drain of 2,500 records that the server does every tick, plus the close. Judge the close first (it is what the feature adds, at most 10 ms): the tick figure on a Pi can pass 10 ms because of the drain while the close alone is far under it.

### Tests of the sender and of `multi`
```sh
python3 bench/test_multisource.py -v    # the sender: --strict, a dead worker, the refused corpus (Linux, about half a minute)
python3 bench/test_multi.py -v          # how a run is judged, how the sets are read back, the report
```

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

## Comparing a change with its base
A single run on a shared or virtual machine swings by 10-20% (cache-hot qps), so one before/after
pair proves nothing. A comparison counts when it follows this method (`AGENTS.md` rule 4):

1. **Three binaries, all built with the `bench-fast` profile.** A is the base (`main`), B is the
   change, and C is a byte-for-byte copy of A. C is the control: |A - C| is the noise, and a
   difference between B and A that fits inside it is not a finding.
2. **Rotate and repeat.** Run the variants in rotated order over at least three rounds (A B C,
   B C A, C A B), on the same machine with nothing else running on it or on its host, and report
   medians and the A-C spread. `bench-smoke` can't see an effect under about 15%; for anything
   smaller use a criterion micro-benchmark or a longer paired run.
3. **Choose the load from the control, not from habit.** Before an evidence run, run A, B and C at
   several rates (for example 40, 60, 80 and 100 thousand qps) and take the highest rate at which
   the control drops nothing. A rule such as "no telemetry drops" can't hold above the base's own
   limit, and ingestion from thousands of distinct source addresses (`multi`) saturates well below
   what one source (`sustain`) reaches.
4. **Name the rule and its number before the run.** Print PASS, FAIL or NEEDS-JUDGEMENT with the
   numbers beside it. An ambiguous rule never passes silently, and what could not be run is said.
5. **No load on a live resolver without the operator's say-so.** When it is agreed, keep the run
   short and niced (`nice -n 19`, `timeout`), and build the test binary elsewhere: the Dockerfile
   pins the cross toolchain (`cargo zigbuild --release --tests -p <crate> --target
   aarch64-unknown-linux-musl` makes a static test binary for a Pi).

## Before you push: the gate
Run it on a quiet build machine, one heavy job at a time, and read the whole output (a gate script
exits non-zero on any failure; it does not just print it).

- `cargo fmt --all --check` and `cargo check --workspace --locked`.
- Regenerate the generated files (`docs/config-schema.json`, `docs/api/openapi.json`,
  `docs/api/mcp-tools.json`, `ui/src/lib/api-types.ts`, and `docs/v1-requirements.md` with
  `python3 spec/trace.py`) and require no diff.
- `cargo test --workspace` with **no `--skip`**. A test that fails under load is a finding: rerun
  it alone five times and say so; don't skip it.
- **Every extra step in `.github/workflows/ci.yml`**, not only the workspace tests: for example the
  second DNSSEC offline pass with `WAYLINE_TEST_DNSSEC_PREFETCH=0`, the fuzz crate check with
  `--locked`, the `deploy/` end-to-end scripts, the UI checks and the whole Playwright suite.
- `cargo deny check` right before the push. It fails on a yanked crate or a new advisory, which
  can appear without any change of ours.
- `cargo clippy --workspace --all-targets -- -D warnings`, last.

## Soak (OBS-040, OBS-045)
`bench/soak/` exercises a node like an open Service health page over a 7-day soak (ADR-225) while
recording resident memory and `rollups.db` growth. Everything in `bench/soak/` is Python 3.10+
standard library only and strictly read-only (HTTP `GET` requests and local file/proc reads; it
creates, modifies, and deletes nothing on the node).

### Starting each piece
- **Poller** (`GET /api/v1/health/overview?range=6h` every 30 s, backing off to 60 s after three
  consecutive failures, one request in flight at a time, 30 s timeout; `GET /api/v1/system/health`
  on the same 30 s cadence; and a `6h`, `24h`, `7d` sweep every 10 minutes):
  ```sh
  python3 bench/soak/poller.py --base-url https://<node>:8443 --token-file /path/to/token --out soak-poller.csv
  ```
  Add `--insecure` for a self-signed TLS certificate. The bearer token is read only from
  `--token-file` (one line, never passed on the command line and never written to logs or CSVs);
  both `poller.py` and `sampler.py` print one non-fatal warning on stderr at start if the token
  file is accessible by group or others (`chmod 600` clears it).
  Each row records `utc_time,range,http_status,response_bytes,total_ms,error`. Failed requests are
  logged and the loop continues without exiting.

- **Sampler** (every 5 minutes, appending `utc_time,mode,pid,rss_bytes,hwm_bytes,rollups_db_bytes,rollups_wal_bytes,rollups_note,error`):
  - Local mode, run on the node as an ordinary user (reads `VmRSS` and `VmHWM` of `wayline` from
    `/proc/<pid>/status` and stats `rollups.db` and `rollups.db-wal` if readable):
    ```sh
    python3 bench/soak/sampler.py --local --rollups-db /var/lib/wayline/rollups.db --out soak-sampler.csv
    ```
    The native systemd unit uses `StateDirectoryMode=0750` (`wayline:wayline`). If the user
    running `sampler.py` cannot read `rollups.db`, the sampler leaves the size blank and says so
    plainly in `rollups_note` and on stderr.
  - Metrics mode, scraping `/metrics` over HTTP (add `--token-file` and `--insecure` if scraping
    `/metrics` on the authenticated API port instead of the metrics listener on port 9153):
    ```sh
    python3 bench/soak/sampler.py --metrics-url http://<node>:9153/metrics --out soak-sampler.csv
    ```
    Wayline exports current resident memory as `wayline_resident_memory_bytes`. It does not
    currently export a Prometheus metric for process high-water mark (`VmHWM`) or for `rollups.db`
    size (`wayline_data_bytes` covers only `kind="qlog"` and `kind="snapshots"`), so those columns
    remain blank with a note in `--metrics-url` mode. Use `--local` on the node to capture `VmHWM`
    and `rollups.db` size.

- **Summarizer**:
  ```sh
  python3 bench/soak/summarize.py --poller soak-poller.csv --sampler soak-sampler.csv
  ```

- **Tests** (standard-library mock HTTP server and fake `/proc` directory; no live node):
  ```sh
  python3 bench/test_soak.py -v
  ```

### Stopping and resuming
Stop `poller.py` or `sampler.py` with `Ctrl-C` (`SIGINT`) or `SIGTERM`. Both flush after every row
and exit cleanly. To resume after a stop or reboot, run the same command with the same `--out`
file: existing non-empty CSVs are appended to without duplicating the header, and `summarize.py`
reports the longest gap between consecutive timestamps so any pause stays visible.

### Reading the summary
`summarize.py` prints one table where every data row ends with `PASS`, `FAIL`, or `NEEDS-JUDGEMENT`
beside its numbers, and exits `1` if any row is `FAIL` (`0` otherwise). A rule that cannot be
evaluated states why and never passes silently:

- **RSS high-water**: checked against the unit's 256 MiB `MemoryMax`. `FAIL` if peak memory exceeds
  256 MiB; `PASS` only with kernel `VmHWM` over at least `--min-days` (default 7 days);
  `NEEDS-JUDGEMENT` if only sampled `VmRSS` is present (`--metrics-url` mode) or the span is under
  7 days.
- **`rollups.db` growth / week**: net growth of `rollups.db` plus `rollups.db-wal` extrapolated to
  7 days, checked against 4 MiB/week. `FAIL` if growth exceeds 4 MiB (or 4 MiB/week over 7+ days);
  `NEEDS-JUDGEMENT` if `rollups.db` was unreadable or unavailable, had fewer than 2 samples, or
  spanned less than 7 days.
- **Overview `6h`, `24h`, `7d` and sidebar `system/health`**: `p50`, `p95`, and `max` response time
  (ms) and response size (bytes) of successful (`200`) responses. Always `NEEDS-JUDGEMENT` because
  ADR-225 records these measurements without a fixed numeric gate (and also when a range has no
  successful samples).
- **Poller errors / Sampler errors**: total failed rows (non-200 HTTP status, network/timeout
  error, sampler error, or malformed CSV row) with grouped causes; `FAIL` on any error.
- **Poller longest gap / Sampler longest gap**: longest interval between consecutive timestamps
  (`PASS` at `<= 120 s` for poller and `<= 600 s` for sampler over 7+ days; `NEEDS-JUDGEMENT` above
  those bounds or when the span is under 7 days).
