#!/usr/bin/env bash
# REQ: NFR-001 — bench entry point used by `make bench-smoke` / `make bench-full`.
# Usage: bench/run.sh <smoke|full|transports|dnssec> [bench.py run options...]
# Builds the bench-fast profile (thin LTO; the fat-LTO release build is too slow for a
# per-task gate) unless WAYLINE_BIN or --target points elsewhere.
set -euo pipefail
cd "$(dirname "$0")/.."

mode="${1:?usage: bench/run.sh <smoke|full|transports|dnssec> [options]}"
shift

# REQ: NFR-001, DNS-011 — `dnssec`: the timing bench of DNSSEC validated misses (bench/README.md),
# the ignored test `dns_011_offline_validated_miss_timing` of the offline DNSSEC harness
# (crates/wayline-upstream/tests/dnssec_offline.rs), built with the bench-fast profile unless
# DNSSEC_BENCH_BIN names a test binary built before. `--build-only` builds it and prints its path,
# to keep a copy of each variant for runs in rotation. Its settings are DNSSEC_BENCH_HOPS_MS,
# DNSSEC_BENCH_HOP_ZONES (delays by zone), DNSSEC_BENCH_DROP_PCT and DNSSEC_BENCH_SEED (loss),
# DNSSEC_BENCH_RECURSOR_MODEL, DNSSEC_BENCH_SAMPLES and DNSSEC_BENCH_ONLY. With DNSSEC_BENCH_BURST set
# it runs the burst row (`dns_011_offline_validated_burst_timing`: that many names asked at once)
# in place of the shapes.
if [[ "$mode" == dnssec ]]; then
    bin="${DNSSEC_BENCH_BIN:-}"
    if [[ -z "$bin" ]]; then
        bin=$(cargo test --profile bench-fast -p wayline-upstream --test dnssec_offline --no-run \
                --message-format=json-render-diagnostics \
            | python3 -c 'import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m.get("executable"):
        print(m["executable"])' | tail -n 1)
        [[ -n "$bin" ]] || { echo "bench: no test binary for dnssec_offline" >&2; exit 1; }
    fi
    # A binary without the timing test (built before it, or another test binary) would run no test
    # and pass: refuse it.
    listed=$("$bin" --list --ignored 2>/dev/null || true)
    for t in dns_011_offline_validated_miss_timing dns_011_offline_validated_burst_timing; do
        if ! grep -q "^$t: " <<<"$listed"; then
            echo "bench: $bin has no timing rows: it doesn't list $t" \
                "(build one with bench/run.sh dnssec --build-only)" >&2
            exit 1
        fi
    done
    if [[ " $* " == *" --build-only "* ]]; then
        echo "$bin"
        exit 0
    fi
    echo "dnssec bench: $bin" >&2
    test=dns_011_offline_validated_miss_timing
    [[ -z "${DNSSEC_BENCH_BURST:-}" ]] || test=dns_011_offline_validated_burst_timing
    exec "$bin" "$test" --exact --ignored --nocapture --test-threads 1
fi

args=("$@")
if [[ -n "${WAYLINE_BIN:-}" ]]; then
    args+=(--bin "$WAYLINE_BIN")
elif [[ " $* " != *" --target "* ]]; then
    cargo build --profile bench-fast -p wayline
fi

exec python3 bench/bench.py run "$mode" "${args[@]}"
