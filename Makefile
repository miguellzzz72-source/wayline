.PHONY: check fmt clippy test deny build bench-smoke bench-full bench-transports bench-dnssec image image-all bench-proto udp-scaling fuzz

check: fmt clippy test deny

fmt:
	cargo fmt --all --check

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

test:
	cargo test --workspace

deny:
	cargo deny check

build:
	cargo build --release -p wayline

# REQ: NFR-001 — quick benchmark gate run before finishing hot-path tasks (AGENTS.md rule 4).
bench-smoke:
	./bench/run.sh smoke

# Nightly / release set: every corpus with inputs present, 3 runs, 25-50-75% load points.
bench-full:
	./bench/run.sh full

# T9.13 — cache hits over UDP, TCP, DoT, and DoH (DoH needs h2load).
bench-transports:
	./bench/run.sh transports

# REQ: NFR-001, DNS-011 — DNSSEC validated misses over the offline signed test root, with a delay
# per upstream question (bench/README.md).
bench-dnssec:
	./bench/run.sh dnssec

# REQ: OPS-001 — host-arch image, then the hardened smoke test (read-only, caps dropped, non-root).
image:
	docker buildx build --load -t wayline:dev .
	deploy/image/smoke.sh wayline:dev

# All three platforms into an OCI tarball, then the 18 MiB-per-arch size gate.
image-all:
	docker buildx build --platform linux/amd64,linux/arm64,linux/arm/v7 --output type=oci,dest=target/wayline-oci.tar .
	python3 deploy/image/size.py --oci target/wayline-oci.tar

# Wire-layer micro-benchmarks (criterion).
bench-proto:
	cargo bench -p wayline-proto --bench hot_path

# T1.2 AC: UDP worker scaling (≥ 3.2× at 4 workers vs 1). Args: per-query work µs, seconds.
udp-scaling:
	cargo run --release -p wayline-net --example udp_scaling -- 20 3

# REQ: NFR-004 — fuzz every target for FUZZ_SECS seconds (needs nightly + cargo-fuzz).
FUZZ_SECS ?= 600
fuzz:
	cd fuzz && for t in parse_query parse_response differential parse_list; do \
		cargo +nightly fuzz run $$t -- -max_total_time=$(FUZZ_SECS) -max_len=1500 || exit 1; \
	done
