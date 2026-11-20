# 11 — Architecture Decision Records

Format: Context → Decision → Consequences. New ADRs append here (`ADR-0NN`). The owner accepted every ADR proposed through ADR-096 on 2026-10-07; new ones start as Proposed. An agent must not contradict an accepted ADR without adding a superseding ADR and flagging it to the owner.

## ADR-001 — Language: Rust (Accepted)
**Context:** Performance and footprint are paramount: a small, steady memory footprint on a Raspberry Pi and microsecond cache hits. That rules out garbage-collection pauses and runtime memory overhead, and we want memory safety at the same time.
**Decision:** Rust (stable, 2024 edition), tokio, rustls (ring or aws-lc-rs backend), quinn.
**Consequences:** No GC, static musl binaries, memory safety, and a mature DNS crate ecosystem (hickory). Compile times are slower and the contributor pool is smaller. `unsafe` is confined to `wayline-net`.

## ADR-002 — Custom hot-path wire handling; hickory for the long tail (Accepted)
**Context:** Full decode/encode per query costs allocations and µs. Cache hits only need the header, question, and TTL offsets.
**Decision:** `wayline-proto` handles the hot path zero-copy. `hickory-proto` is used for DNSSEC, zone files, and complex record handling.
**Consequences:** Two code paths, so cross-checking them against each other is part of fuzzing (differential fuzz: both parsers must agree on header, question, and EDNS).

## ADR-003 — FST + regex DFA snapshots, compiled off-path (Accepted)
**Context:** Pi-hole keeps lists in SQLite with a verdict cache, and Technitium keeps them as in-memory zones; both suit their designs. Wayline's goals (multi-million-name lists on a Pi, lookup cost independent of list size, no pause during updates) call for a compiled index.
**Decision:** Immutable, mmappable FST snapshots (reversed-label keys) + a multi-pattern lazy DFA, built in the background and swapped atomically.
**Consequences:** ~10× less memory per domain, O(|qname|) lookups, and instant reloads. Snapshots are immutable, so every edit triggers a recompile. To keep manual rule edits instant, a small **overlay** (a HashMap of manual rules) is consulted before the FST and folded into the next compile.
**Amendment (2026-10-07, review 02-07; owner's answer: remove):** the overlay was never used. Quick rules (ADR-067, `wayline-policy::quick`) are what make manual rule edits instant: they decide before the lists, and the matcher no longer has an overlay (no code constructed one outside tests). Rule edits that belong in a list are list edits, which recompile in the background. The paragraph above is kept as the record of what was first decided.

## ADR-004 — Container-first distribution, Kubernetes-first operations (Accepted)
**Context:** The owner prioritizes Kubernetes and also runs a Raspberry Pi. Native packaging and installers per distro are costly to build and keep working.
**Decision:** Tier-1 artifacts are the multi-arch OCI image + Helm chart, and the same image runs on the Pi with host networking. The static binary + systemd unit is Tier 2.
**Consequences:** One artifact to test. The Pi needs Docker/Podman (~50 MB extra), which is acceptable on Pi 3+. A Pi Zero can use the native binary.
**Amended:** by ADR-176 (2026-11-18): on a Raspberry Pi or Linux machine the docs recommend the native install; what is built, tested and released, and the tiers, are unchanged.

## ADR-005 — Clustering: fenced primary/replica with optional witness, not Raft-by-default (Accepted)
**Context:** The reference topology has exactly two nodes (Pi + k8s). Raft needs 3 voters to tolerate one failure. DNS must never depend on consensus.
**Decision:** A replicated, signed change log from a single primary. Epoch-based fencing. Promotion is manual (2 nodes), witness-assisted, or quorum (≥ 3). Data-plane independence (CLU-004).
**Consequences:**
- Config writes pause during a primary outage in manual mode (DNS is unaffected).
- Orphaned writes are possible and surfaced, never silently merged.
- Much simpler than embedding openraft, and correct for 2 nodes.
- Revisit (ADR-0NN) if multi-writer is ever needed.

## ADR-006 — Telemetry: custom columnar segments + SQLite rollups (Accepted)
**Context:** Pi-hole keeps long-term history in SQLite, and Technitium hands per-query logs to database apps. Wayline wants 30-day searches in seconds on a Pi with no external database, and DuckDB/ClickHouse are too large for a Pi.
**Decision:** Hourly columnar segments with dictionary encoding, a block index + bloom filters, and zstd, plus SQLite rollups. Parquet export for external analysis.
**Consequences:** We own a storage format (versioned, fuzzed, with a migration tool). Search is fast via dictionary-first predicate evaluation. External SQL access goes through export or the API, not live SQL.

## ADR-007 — Plugins out-of-process (socket/exec) first, WASM later (Accepted)
**Context:** The owner needs custom upstreams. A plugin loaded into the resolver's process would share its memory and its fate: a crash or a leak there takes DNS down.
**Decision:** DNS-wire-over-socket plugins for upstreams in v1, with WASM (wasmtime, feature-gated) in v2.
**Consequences:** Plugin crashes can't take down DNS, there is a small IPC latency cost (~20–50 µs), and plugins can be written in any language.

## ADR-008 — Auth: local users + OIDC; no LDAP (Accepted)
**Context:** The owner requires basic auth and OIDC, and explicitly skips LDAP.
**Decision:** Local Argon2id users (session login + opt-in HTTP Basic for API/scrapers + tokens + TOTP) and OIDC (PKCE) with claim → role mapping, both P0.
**Consequences:** Smaller attack surface. LDAP users bridge through an OIDC IdP.

## ADR-010 — Agents as first-class clients via built-in MCP (Accepted)
**Context:** The owner expects agents to manage the platform and run analytics.
**Decision:**
- MCP tools are thin wrappers over the REST service layer, so the tool and API schemas come from one source.
- Agents get dedicated, scoped, read-only-by-default tokens.
- Writes use plan/apply with optional human approval.
- Every node exposes `/mcp`, so agents get the single management plane too.

**Consequences:** No separate logic to keep in sync. Agent writes are always previewable and attributable. The plan store adds a small table replicated with config.

## ADR-009 — UI: Svelte + uPlot embedded (Accepted)
**Decision:** A small SPA compiled to static assets and embedded via `rust-embed`. No Node runtime in the product.
**Consequences:** One binary. The UI build is part of CI (Node only at build time).

## ADR-011 — Project name and identifiers: Wayline (Accepted)
**Context:** "Vigil" was a working name and collides with an existing Rust project (a status-page monitor). The owner chose **Wayline** on 2026-10-02. A wayline shows what the wind is doing; DNS shows what the network is doing, which matches the observability-first mission.
**Decision:** The brand is `Wayline`. Machine identifiers use the short form `wayline`:
- binary/CLI `wayline`, crate prefix `wayline-*`, env vars `WAYLINE_*`
- paths `/var/lib/wayline` and `/etc/wayline`, config file `wayline.toml`
- Helm chart and image `wayline`, metrics prefix `wayline_`, backup archives `.ttbk`

Workspace crates set `publish = false`, so the short prefix can't collide on crates.io.
**Consequences:** Short, typeable identifiers. If crates are ever published or the registry name is taken, switch the published names to `wayline-*` without renaming internal crates. *Owner to confirm:* short `wayline` form vs. `wayline` everywhere.

## ADR-012 — Project site: hand-written static HTML + inline SVG on GitHub Pages (Accepted)
**Context:** The owner wants a GitHub Pages site for two audiences (non-technical and deeply technical), visual-first, including a standards page with diagrams per RFC (DOC-001..006). The project values a lightweight footprint and minimal tooling.
**Decision:**
- A `site/` directory of plain HTML pages, one shared CSS file, and inline SVG diagrams (hand-authored, or exported from Mermaid/Excalidraw sources committed beside them). No site generator and no Node build.
- A tiny optional JS file only for the theme toggle and tabs; every page works without it.
- The Standards page table is generated from `site/data/standards.json` at deploy time by a small script in the Pages workflow, which also fails if a ticked roadmap task cites an RFC missing from the file.
- Deployed by a GitHub Actions Pages workflow on push to `main`.

**Consequences:** Zero build dependencies and fast pages. The shared header/footer is duplicated across pages (acceptable at ~10 pages; revisit with a minimal generator past ~20). Pages must be enabled once in the repo settings (source: GitHub Actions).


**Addendum (2026-10-05, T6.10, Proposed):**
- **Navigation:** the header keeps five main pages. The reference pages (Configuration, Glossary, Standards, For nerds) go in one "Reference" menu. GitHub and the theme are icon buttons. Below 860 px the nav folds into a ☰ menu. The menu is built on `<details>`, so it works without JS; `site.js` only closes the ☰ menu on narrow screens and the Reference menu on Escape or an outside click. This replaces the wrapping row of nine links.
- **For nerds page (`nerds.html`):** generated from `site/data/architecture.json`. The build checks it against the repo and fails on any disagreement, and CI runs that check (`site/build.py --check`). The checks:
  - every crate under `crates/` is described, and nothing else is;
  - the listed public types exist in their crate;
  - ADR and requirement IDs exist in `spec/11`, `spec/01` and `spec/13`;
  - `code` paths exist;
  - stack entries name real dependencies.
- **Read from the repo, not the JSON:**
  - dependency arrows ("uses" and "used by") from the crates' `Cargo.toml` files;
  - line counts;
  - the budgets, from `spec/00` §5.
- **Interaction:** the map's crates are plain links to their descriptions further down. `assets/nerds.js` adds the side panel and edge highlighting.
- **Pages deploys:** they now also run on `crates/**`, `spec/**` and `Cargo.toml` changes, so the line counts and arrows stay current.
- **Contrast:** small accent-coloured text (section eyebrows) uses `--accent-text` (5.2:1) in the light theme.
## ADR-013 — Hedged upstream attempts and a faster breaker trip (Accepted)
**Context:** `spec/04` §4–5 retries the next upstream only after an attempt fails or times out (up to 400 ms), and opens a breaker only after ≥ 10 samples with > 50% errors. With one dead upstream that makes the first ~10 queries, and every exploration or half-open probe, wait a full timeout. That breaks T1.5's chaos criterion (p99 within 1.5× of healthy).
**Decision:**
- **Hedging:** if an attempt hasn't answered within its upstream's hedge delay (≈ 3 × EWMA + 10 ms, bounded to [20 ms, attempt timeout]; 100 ms before there is data), the next member starts in parallel. The first good answer wins.
- **Must-hedge cases:** exploration picks (`fastest` ε), half-open probes, members whose last attempt failed, and last-resort unhealthy members all start immediately alongside the next member, so they never add client latency.
- **Losers finish in the background** (detached, not aborted), so their real outcome (often a timeout) reaches the health tracker.
- **Breaker:** 3 consecutive failures also open it (in addition to the window rule).

**Consequences:** Measured in-process (debug build), one blackholed upstream out of two: 0 failures and p99 1.04–1.15× of baseline for failover, round_robin, fastest, and parallel. The cost is a few extra upstream queries while a member is degraded, and detached attempts holding a socket for up to one attempt timeout.

## ADR-014 — Access, rate-limit, and special-name defaults (Accepted)
**Context:** DNS-014, DNS-019, `spec/03` §3 step 4, and `spec/08` §6 name these behaviors but leave several defaults open.
**Decision:**
- **Access:** queries from outside `[access] allowed_networks` get REFUSED + EDE 18. The default list is RFC 1918, 100.64/10 (CGNAT, Tailscale), 169.254/16, 127/8, fc00::/7, fe80::/10, and ::1. Pod/service CIDR auto-detection waits for the Helm work (T4.1). Allowing `0.0.0.0/0` triggers a startup warning.
- **Rate limit:** token bucket of 1000 queries per 60 s per client (Pi-hole parity), with REFUSED + EDE 18 by default (or drop). IPv4 clients are counted per /32, IPv6 per /64 (a device's rotating privacy addresses share a bucket). Loopback is exempt.
- **Special names:**
  - `localhost`/`*.localhost` → 127.0.0.1 / ::1, authoritative (RFC 6761 §6.3).
  - `*.invalid` → NXDOMAIN (RFC 6761 §6.4).
  - `use-application-dns.net` → NXDOMAIN (Firefox DoH canary).
  - All CHAOS-class queries → REFUSED.
  - Reverse lookups for private ranges → NXDOMAIN unless a local record or an explicit `[[route]]` covers them (RFC 6303; Pi-hole `bogus-priv`).
  - `.local` is **not** intercepted, because many AD domains use it; mDNS names never reach unicast DNS anyway.

**Consequences:** Safe by default on a home network. Users exposing Wayline beyond RFC 1918 must widen `allowed_networks` deliberately. Each special-name rule can be turned off under `[special]`.

## ADR-015 — Image build, allocator tuning, and port 53 for non-root host networking (Accepted)
**Context:** OPS-001 and `spec/08` §2 require a static musl image that runs as 65532. T0.4 turned up three things the spec leaves open:
1. Compiling arm64/armv7 under QEMU with fat LTO takes hours on CI runners.
2. musl's allocator roughly halved cache-hit throughput in the bench harness (≈100–125k vs ≈190–210k qps for glibc). With mimalloc, transparent huge pages (THP; `madvise` mode on WSL and many distros) raised idle RSS from ≈6 MiB to ≈22 MiB, over the 20 MiB gate.
3. Docker doesn't give added capabilities to a non-root user (no ambient capabilities). The `spec/08` §3 Pi compose example (`network_mode: host` + `user: 65532` + `cap_add: [NET_BIND_SERVICE]`) therefore gets `EACCES` binding :53. With bridge networking, Docker sets `net.ipv4.ip_unprivileged_port_start=0` inside the container, so :53 works there with every capability dropped. Kubernetes pods get the same with containerd ≥ 2.0, or with the safe sysctl `net.ipv4.ip_unprivileged_port_start` in the pod securityContext.

**Decision:**
- The build stage runs on `$BUILDPLATFORM` and cross-compiles with `cargo zigbuild` (pinned zig 0.15.2 and cargo-zigbuild 0.23.4, checksums verified). Only the smoke test runs under QEMU.
- `mimalloc` is the global allocator (as `02` §3 already says), built with `no_thp`.
- The image keeps `USER 65532:65532`, with no file capabilities: file caps break exec when the capability is dropped and are ignored under `no_new_privs` (`allowPrivilegeEscalation: false`). For host networking on a Pi, the docs recommend the host sysctl `net.ipv4.ip_unprivileged_port_start=53` (one line in `/etc/sysctl.d/`), which keeps the container non-root. The fallback is `user: "0:0"` with `cap_drop: [ALL]` + `cap_add: [NET_BIND_SERVICE]`. The Helm chart (T4.1) sets the pod sysctl.

**Consequences:** CI image builds take minutes, not hours. musl matches glibc throughput, and idle RSS stays ≈6 MiB. The `spec/08` §3 compose example must change before the compose bundle ships (T4.3); the owner chooses between the sysctl and the root-with-one-capability fallback as the documented default.

## ADR-016 — List fetcher behavior and configuration (Accepted)
**Context:** FLT-004 and `spec/05` §3.4 step 1 define the fetcher's duties (conditional GETs, size caps, retries, stored sources) but not its configuration, scheduling, name resolution, or edge cases. T2.1 needed answers.

**Decision:**
- **Config:** `[[list]]` entries with a stable `name` (`[a-z0-9_-]{1,64}`, used in file names, metrics, and the API) and exactly one source: `url` (https; http allowed with a warning), `path`, or inline `rules`. Plus `kind` (`block`/`allow`), `match` (`subtree`/`exact`, FLT-002), `enabled`, and per-list `refresh_secs`/`max_bytes`. `[filter]` holds the defaults: refresh 24 h (minimum 15 min), concurrency 4, 120 s per attempt, 3 retries, 64 MiB. At most 1024 lists (the `05` §3.1 bitset width).
- **Location:** the fetcher lives in `wayline-filter::fetch` and runs only on `all`/`controller` nodes, starting after the DNS listeners are bound. HTTP/1.1 over rustls with the built-in Mozilla roots, one connection per download, `Accept-Encoding: identity` so the size cap is exact.
- **Retries:** network errors, timeouts, 5xx, 408, and 429 are retried with 2 s × 4ⁿ backoff (±25% jitter, capped at 60 s); other 4xx, oversize bodies, and bad redirects are not. Between refreshes, a failing list is retried after 5 min, doubling to 1 h (never later than its normal refresh).
- **Sanity:** an empty body or an HTML page (`<!doctype html`/`<html` at the start) counts as a failure, so captive portals and error pages served with 200 never replace a good list. Identical content (same BLAKE3) is "unchanged" even without validators.
- **Storage:** `lists/<name>.src.zst` (zstd level 3) plus `<name>.meta.json`, each written to a temp file and renamed into place. Inline rules are stored too, so the compiler and explain treat every source the same. Lists removed from the config are deleted; disabled lists keep their files.
- **Name resolution:** the system resolvers minus our own listeners (as UPS-009), falling back to the OS resolver, which may be Wayline itself. A download is an HTTP client, not a forwarder, so this can't loop.
- **Change signal:** a `watch` counter bumps only when stored content changes or a list is removed. The compiler (T2.3) subscribes to it.

**Consequences:** One small request per list per day once lists are cached. A broken upstream list or a captive portal never empties a blocklist. Gzip transfer and per-list custom headers/auth are left for later (P1) if users need them.

**Amended 2026-11-19 (inline lists that are refused; amendment Proposed):** the ladder above is for downloads. An inline list whose rules fail the sanity or usable-list check gives the same answer every time (its rules only change with the config), so trying again can't help (and the fetch loop re-asks `due` straight after a round, so a list that is always due is a loop: a synced metadata write and a log line per pass, about 50 a second in a debug build on a VM). It is tried when added or edited, when switched off and on (the node has to see it off, so reload between the two; a long round can hide a quick off and on), on `SIGUSR1` (there is no "Refresh now" button or endpoint), and after a restart (`[filter]` changes such as `max_invalid_percent` apply on restart and decide what is usable), and not otherwise; `consecutive_failures` and the error still report it. The refusal is remembered in memory only, per name and rules hash, so nothing about it is persisted. The same holds for an inline list that loaded earlier rules and was then edited to refused ones: the earlier copy keeps serving, and off and on or a restart tries the new rules once more. A failure the rules didn't cause (storing the list: a full or read-only disk) is not held until a change: it is retried on the ladder above (5 min, doubling to 1 h), so the list loads once the disk works again.

## ADR-017 — List parsing rules and synthetic golden fixtures (Accepted)
**Context:** FLT-001 and `spec/05` §2 list the syntaxes, but not how to tell them apart line by line or what to do with near-misses. `spec/09` §1 asks for golden tests on vendored copies of StevenBlack, HaGeZi Pro, OISD small, an AdGuard DNS filter, and Pi-hole regex samples. Several of those are GPL-licensed data (HaGeZi, AdGuard), which shouldn't be committed into an Apache-2.0/MIT repository.

**Decision:**
- **Per-line detection,** in order: blank/comment → cosmetic/HTML (`##`, `#@#`, `#?#`, `#$#`, `#%#`, `$$`, unsupported) → hosts (first token is an IP, zone IDs allowed) → AdBlock (`@@`, `|`, `||`, `/regex/`, or `name^[$mods]`) → Pi-hole regex (any regex metacharacter, `;querytype=`, `;invert`) → `*.name`/`.name` → plain name. Inline ` # comments` are stripped outside AdBlock lines.
- **Semantics for open cases:** `name^` without `||` = `||name^` (subtree). Leading `.name` = subdomains only, like `*.name` (the narrower reading of AdBlock's suffix match). In an allow-kind list, every non-exception rule allows. Explicit AdBlock anchors (`||`, `|`) beat the list's `match` mode.
- **Unsupported, not invalid** (counted, skipped): cosmetic rules, URL paths and `/regex/` containing `/`, wildcards inside names, IP rules (`||192.0.2.1^`, which belong to the response IP filter, FLT-015), unknown modifiers, and Pi-hole `;reply=`. A rule with any unsupported modifier is skipped entirely, never applied without it.
- **Invalid:** malformed names (empty or long labels, characters outside `[a-z0-9_-]` after IDNA), unknown query types, empty `$client`, negated `$denyallow`, `$denyallow` on allow rules, regexes that `regex-syntax` rejects (including backreferences and lookaround), and regexes over 1024 characters. Hyphens at label edges are accepted (DNS allows them).
- **Fixtures:** the committed golden fixtures are synthetic files that reproduce each format's real shape (headers, boilerplate, modifiers, malformed lines). The real lists are exercised by an ignored, network-dependent test (`tests/lists_online.rs`) that requires < 0.1% invalid lines; it currently reports 0 invalid lines on StevenBlack, HaGeZi Pro (adblock, wildcard, domains), OISD (small, big) and the AdGuard DNS filter.

**Consequences:** Real lists parse without spurious errors, and browser-only rules never widen DNS blocking. The golden tests stay license-clean. Real-list drift is caught by the online test rather than by snapshot diffs.

## ADR-018 — Filter snapshot layout and compile scheduling (Accepted)
**Context:** `spec/05` §3 describes FSTs with list bitsets, and `spec/02` §5 names per-group blobs (`filter-<group>.fst`, `regex-<set>.dfa`, `rules.idx`). T2.3 needed a concrete on-disk layout, a way to handle `*.name` scope and the four precedence tiers, a rule for when to compile, and an answer for mmap, which needs `unsafe` that only `wayline-net` may contain.

**Decision:**
- **Layout** (`snapshots/<version>/`): `subtree-<n>.fst`, `exact-<n>.fst`, `subdomains-<n>.fst` (reversed-label keys → list-set index), with one shard per compile thread recorded as `fst_shards` in the manifest. A key's shard is FNV-1a of its first two reversed labels (`com.example.`), so every suffix of a query name with two or more labels is in one shard, and a lookup reads at most two shards per scope; `listsets.bin`, interned entries of four list bitsets each (important-allow, important-block, allow, block), so one lookup yields every tier's lists and a group check is a bitset AND (§3.1); `modrules.fst` + `modrules.json` (§3.3); `regex.json` (patterns + metadata); `manifest.json` with list IDs, list options, source hashes, and the BLAKE3 + size of every blob. Group selection happens at query time through the bitsets, so there are no per-group blobs: one snapshot serves every group.
- **Regex:** patterns are stored, not serialized DFAs, and compile-checked at compile time with the same engine settings the matcher uses (case-insensitive, linear time). Resolvers build the regex set when loading; whether that fits the 500 ms cold-start budget gets measured in T2.4/T5.3.
- **Loading:** `Snapshot::open` reads blobs into memory and verifies each against the manifest. An mmap loader (a small safe wrapper in `wayline-net`) can replace it in T2.4 if RSS with large lists needs it.
- **When to compile:** at startup, when stored list content changes, and on reload when the enabled lists or their `kind`/`match` change, debounced by 2 s. It's skipped when the newest manifest already matches the inputs, and when no list has been downloaded yet. A failed compile keeps the previous snapshot. The 3 newest snapshots are kept.
- **CPU and memory:** compile threads run at nice 10 (set through `wayline_net::lower_thread_priority`), on a dedicated thread rather than tokio's blocking pool. With more than one thread, large lists are cut into line-aligned chunks for parallel parsing, and each worker builds one FST shard. `[filter] compile_threads` defaults to `0` = half the cores, between 1 and 4 (2 on a Pi 4). **This changes `spec/05` §3.4's "default 1 on Pi"**, because one Pi core can't meet the `00` §5 gate. `compile_memory` (128 MiB) bounds the sort before spilling.

**Consequences:** One snapshot format for every group and node, and only content-changed blobs ship in cluster sync. Measured on the owner's **Raspberry Pi 4** (4 GB, Cortex-A72 1.5 GHz; production Technitium running alongside, compile at nice 10), names from HaGeZi TIF: 2M names in 11.6 s on 1 thread, **6.4 s on 2** (gate ≤ 8 s met), and 4.7 s on 3, at 8.2–9.1 B/name; 1.5M names in 8.6 / 6.2 / 3.7 s. Peak RSS while compiling was 136–204 MiB. Sharding costs about 0.5 B/name per extra thread (still ≤ 10 B/name at 4 threads), and one thread writes one FST per scope, so it loses nothing. Whether compiling on 2 threads at nice 10 disturbs query latency on a Pi is T2.7's acceptance test.

## ADR-019 — Deterministic device anomaly detection (Accepted)
**Context:** The owner wants Wayline to notice when a device behaves differently: abnormal traffic, many queries to one domain, or IoT/appliance phone-homes, in a safe and deterministic way. OBS-009 already lists per-client rate anomalies, first-seen domains, NXDOMAIN storms, DGA scoring, and beaconing (P2), but has no per-domain volume, no drift baseline, and no rules on determinism, explainability, or acting on findings.

**Decision:** Add OBS-013 (P1) and `06` §7.1. Detection uses fixed-math streaming statistics (EWMA, MAD, Space-Saving top-K, cuckoo filters, inter-arrival histograms), timed by event timestamps so replays are reproducible. Every finding carries its evidence. A device must pass a learning period before it can alert. State is bounded and lives in the aggregator, off the query path. Findings only inform: alerts, UI, and MCP. Any response, such as quarantining a device, is a separate explicit, audited action. Beaconing moves from P2 to P1, because periodic phone-home is the motivating IoT case. Scheduled as T3.11, after the aggregator (T3.1).

**Alternatives considered:** ML models (isolation forests, autoencoders) can catch subtler patterns but aren't deterministic across versions, are hard to explain, and need training data a home network doesn't have. Rejected for v1; the evidence-carrying finding format leaves room for an optional, clearly labeled model-based detector later. Automatic blocking on anomalies was rejected: false positives would break devices silently, against the "DNS never surprises you" principle.

**Consequences:** Owners get actionable, explainable alerts ("plug contacted 37 new domains; usual 0–1") with no black box, at bounded cost. Detection quality depends on baselines, so the first week after install (or after a device appears) is quiet by design.

## ADR-020 — Query-time hash index over the snapshot FSTs (Accepted)
**Context:** T2.4 requires a filter lookup p99 ≤ 1 µs (no regex) on x86. Walking the snapshot FSTs byte by byte measured p50 0.65 µs and p99 1.65–1.8 µs on a native x86 machine (Ryzen 5 5500U) with 2.6M names. The walk is a chain of dependent compressed-node decodes, about 30 ns per byte, so tuning can't fix it. ADR-003 picked FSTs for size and O(|qname|) lookups; it didn't fix the query-time structure.

**Decision:** Keep FSTs as the snapshot and sync format (compact, content-addressed, ~9 B/name). Each resolver builds an in-memory index from them on load: one table per scope, in 64-byte buckets of 8 entries, each entry `48-bit fingerprint | 16-bit list-set ID`, with a seeded xxh3 hash (random seed per load) and a 75% load factor. A lookup is one probe per (scope, reversed suffix), almost always one cache line each, and the probes are independent memory reads. A false match needs a fingerprint collision inside one bucket: ~6e-14 per probe, about once per few thousand years of a busy resolver, and the seed changes on every load. Snapshots with more than 65,536 distinct list combinations use the FST walk. A new snapshot is served with the walk the moment it's loaded, and the indexed matcher is swapped in when ready (built at nice 10), so the index never delays a cold start or a list update.

**Consequences:** Measured with 2.6M real names and no regex: p50 0.32 µs and **p99 0.93–0.94 µs** on the Ryzen (0.61–0.64 µs on the i5 laptop), versus 1.65 µs for the walk. The cost is ~10 B/name of RAM on top of the FSTs (26.9 MiB for 2.6M names), built in ~0.9 s. At the `00` §5 RSS gate (1M names) that's ~10 MiB, within budget. Zero allocations per lookup in both modes (tested). The regex path adds ~0.2 µs with AdGuard's 29 regexes.

## ADR-021 — Groups, clients, and identification (Accepted)
**Context:** FLT-005/006 and `spec/03` §3 step 2 define groups and the identification chain, but not the configuration, the trust model for client-supplied identity, or how group lists meet the compiled snapshot.

**Decision:**
- **Config:** `[[group]] { name, lists?, priority }`, where omitted `lists` means every enabled list. A `default` group always exists; declaring one restricts what unknown devices get. `[[client]] { name, match = [IP | CIDR | MAC | "id:<client-id>"], groups = ["default"] }`, validated for unknown groups and lists and for a key that identifies two clients. `[clients] { neighbor_table = true, neighbor_refresh_secs = 60, trust_edns_mac_from = [] }`.
- **Chain:** client ID → EDNS MAC (only from `trust_edns_mac_from`: the option is client-supplied, so trusting it by default would let any device claim another's identity) → MAC from the kernel neighbor table (rtnetlink dump, IPv4 + IPv6, in `wayline-net`, refreshed only while some client is matched by MAC) → exact IP (IPv4-mapped IPv6 canonicalized) → most specific CIDR → `default`. Lookups are hash maps and a short sorted prefix list; a prefix trie can replace the list if CIDR counts grow.
- **Groups:** a device in several groups gets the union of their lists; other settings come from the highest-priority group. Per-client list masks are precomputed whenever the snapshot or the client config changes. The filter state records the client table it was built for, so a query racing a reload never pairs one table's identity with another's masks.
- **Routing:** client group names feed `[[route]] match_group`. Resolution now looks up the upstream group by the cache view chosen at selection time, rather than re-selecting without groups.
- **Deferred:** hostname-based matching (DHCP leases / rDNS, FLT-006), client IDs until the DoH/DoT listeners (T4.5), and per-group block mode, pause, and schedules (T2.6, FLT-009/010).

**Consequences:** Pi-hole-style per-device filtering, with MAC identification that survives DHCP and IPv6 privacy addresses on host-networked installs. Identification costs a few hash lookups per query and allocates nothing.

## ADR-022 — Block answers, CNAME inspection, and pause semantics (Accepted)
**Context:** FLT-007/008/009 list the block modes, CNAME deep inspection, and pause, but not the default mode, the TTL, how CNAME inspection meets the policy-neutral cache (`spec/03` §4), or what pausing means for a device in several groups.

**Decision:**
- **Block answers per group** (`block_mode`, `block_ips`, `block_ttl`, `ede`, `ede_text`), taken from the client's highest-priority group. Default `null_ip` (A → 0.0.0.0, AAAA → ::, other types → NODATA), matching Pi-hole and Technitium (the owner's current setup); TTL 60 s; EDE 15 with the list name. NXDOMAIN and NODATA answers carry an SOA with the block TTL; block answers are authoritative except REFUSED. This changes T2.4's interim NXDOMAIN default.
- **CNAME inspection** runs wherever an answer leaves the server: cache hits, fresh upstream answers, and stale answers. The cache stays policy-neutral and the check is per client. It walks the answer section's CNAME records without allocating; the first blocked target replaces the whole answer with the client's block answer, with EDE text `CNAME target blocked by list …`.
- **Pause:** global and per group, until a deadline, keyed by group name so it survives reloads. A client is paused when its highest-priority group is (consistent with block settings coming from that group). The fast path costs one atomic load when nothing is paused. The control surface is the API (T3.4).

**Consequences:** Block behavior matches the owner's current resolvers by default and is tunable per group. CNAME cloaking (trackers behind first-party CNAMEs) is caught, for cached answers too, at the cost of a records walk on answers that have CNAMEs.

## ADR-023 — Background work under load: priorities, thread counts, and deferred frees (Accepted)
**Context:** T2.7 requires a recompile during the `realistic-home` run to raise p99 by at most 10%, with zero errors. ADR-018 ran compiles at nice 10 on half the cores (1–4) and left this measurement to T2.7. On the homelab (Ryzen 5 5500U, 6 cores / 12 threads, 2.7M names, 20k qps, `bench.py swap`), the first measurement showed large p99 spikes, and a long run crashed the server.

**Decision:**
- **Priority:** background threads (compile, index build, snapshot load, retire) use `SCHED_IDLE` on Linux instead of nice 10, through `wayline_net::background_thread()`. Nice 10 still received a share of CPU while workers were runnable.
- **Thread count:** `[filter] compile_threads = 0` (auto) now means half the cores (1–4) only while nothing is filtering yet. Once a snapshot has been published, a recompile (list refresh, reload) uses **one** thread. An explicit number applies to every compile. Even at idle priority, parallel compile threads compete with query workers for SMT siblings, memory bandwidth, and cache. On the homelab, 4 threads compiled in 2.1 s and raised p99 by 143%. One thread took 5.9 s and raised it by 7.5%, and the confirmation run with defaults measured −17.7% (within run-to-run noise). A refresh's result isn't waited for, so a slower compile costs nothing visible. ADR-018's first-compile timing, and with it T2.3's Pi gate, is unchanged.
- **Deferred frees:** swapped-out filter and routing state is dropped on a short-lived background thread after 2 s, so freeing tens of MB never lands on a worker mid-query.
- **No blocking work on runtime workers:** hashing, checking, and compressing a downloaded list runs on `spawn_blocking`. A reload with unchanged upstream config reuses the running router (health state, pooled connections, bootstrap cache).
- **`SIGUSR1`** refreshes every list now (FLT-004), and the bench uses it to trigger a list-driven recompile.

**Found while measuring:** prefetch (DNS-008) called `tokio::spawn` from the cache-hit path on UDP worker threads, which have no runtime context. The resulting panic killed the server once a hot entry reached the prefetch threshold. Prefetch now spawns on a runtime handle captured when the pipeline is built (regression test `dns_008_prefetch_from_a_non_runtime_thread`).

**Consequences:** A list refresh on a Pi 4 takes about 11.6 s for 2M names (1 thread) instead of 6.4 s, while the first compile keeps 2 threads. Users who prefer faster refreshes over latency can set `compile_threads`. The p99 measurement is noisy on a shared host: quiet-window p99 alone varied from 65 to 847 µs between rounds, so `bench.py swap` gates on the median over rounds with alternating order.

## ADR-024 — Explain: rule identity, line lookup, and surfaces (Accepted)
**Context:** FLT-013 says every decision records "list ID + rule ID" and that the API can explain "why was X blocked for client Y". `spec/05` §5 lists what explain returns: the client resolution, groups, schedule state, every matching rule across tiers with list name, line number and text, the winner, and the would-be upstream group. The snapshot (ADR-018) stores plain domain rules only as names in FSTs, with no line numbers. The API comes in M3 (T3.4).

**Decision:**
- **Rule identity.** A plain domain rule is identified by (list, listed name, scope, tier); modifier and regex rules by their index in the snapshot, which carries their line. That's what `Attribution` records on the query path (T2.4), and what the query log will store (T3.1). Line numbers aren't added to the snapshot: about 3–4 more bytes per name (+40%) for something only explain needs.
- **Line lookup on demand.** Explain re-parses the stored source of each list that matched (only those lists) and reports every line that produces the matched rule, so a name listed twice shows both lines. If the stored source's hash differs from the snapshot's (downloaded again since compiling), the lines refer to the newer copy and a note says so. A missing source gives the rule without lines, plus a note.
- **Every match, not just the winner.** `Matcher::matches` reports matches from every list, each marked whether the client's groups use it, in the exact precedence order `decide` uses. The first enabled match is, by test, `decide`'s answer for every mask. The query path's `decide` is the same code made generic over a result sink; an A/B of `matcher_bench` showed no change (p50 445 → 453 ns, p99 1085 → 1005 ns, medians of 4 alternating rounds).
- **Whole-pipeline answer.** Explain walks the pipeline's own stages on a real parsed query: allowed networks, ANY, special names, local records, identification, filter, pause, routing including RFC 6303 private PTRs. Its outcome is tested to agree with what the pipeline answers. Rate limiting depends on the moment, not the name, so it's left out. Schedules (FLT-010) are P1 and are added when they exist.
- **Surfaces.** `Pipeline::explain` returns a serializable `Explanation`, the response body for `GET /api/v1/explain` (T3.4) and the `explain_decision` MCP tool. Until then, `wayline explain` runs it offline from the config and data directory (newest snapshot, stored sources, kernel neighbor table), as text or `--json`.

**Consequences:** No snapshot growth and no query-path cost. Explaining a name that matches big lists costs a parse of those lists. Measured on the WSL laptop with 2.7M names: 0.15 s for a name in two lists totalling 6.5 MB, and 0.02 s for an unmatched name (peak RSS 54 MiB). A Pi 4 is several times slower. That's fine for an interactive "Why?" but not for bulk use. If the UI needs bulk explain (for example, annotating every row in a log view), the query log's stored attribution covers it without line text.

## ADR-025 — Compile memory peaks vs small memory limits (Accepted)
**Context:** `00` §1 targets a 128 MiB Kubernetes pod limit and small Pis (Pi Zero 2 W: 512 MiB). Steady-state RSS is well within budget: 25–35 MiB with the `09` §2 bench lists (430k names) and about 70 MiB with 2.7M names, roughly 20 B per name plus a ~17 MiB base. But compiling a snapshot is transient and much larger: peak RSS 106–109 MiB with the bench lists and **297 MiB with 2.7M names** (homelab and WSL measurements, 2026-10-03). `[filter] compile_memory` (128 MiB) bounds only the external sort; parsing, FST building, index building, and the old and new matchers coexisting (ADR-020, ADR-023) add to it. In a pod with a 128 MiB limit, a large list set gets the process OOM-killed mid-compile, taking DNS down with it, which violates "DNS never depends on anything else".

**Decision (proposed, for the owner):**
1. **Derive the compile budget from the memory limit.** When `compile_memory` is unset, read the cgroup v2 `memory.max` (or v1 `memory.limit_in_bytes`) and set the sort budget to about 25% of it, minus current RSS, with a floor of 16 MiB. Smaller budgets spill more and run slower, but stay inside the limit.
2. **Refuse rather than die.** Before compiling, estimate the peak from the number of input names (measured: about 115 B per name at 2.7M names and about 250 B at 430k, where the fixed base dominates). If it exceeds the remaining headroom under the limit, keep the current snapshot, log an error, and expose `wayline_filter_compile_skipped{reason="memory"}`, instead of risking an OOM kill.
3. **In a cluster, resolvers don't compile.** CLU-00x already ships snapshots from the controller; resolver pods only load them (steady state). So the 128 MiB target applies to resolver pods, and the controller (or a standalone node) needs the compile headroom. This goes into the Helm chart defaults (T4.4) and `docs/` sizing guidance.

**Alternatives considered:** Lowering the default `compile_memory` alone doesn't bound the other phases. mmap-loading snapshots (ADR-018) cuts steady RSS, not the compile peak. Compiling in a child process would isolate an OOM from DNS, but needs a second process in a `FROM scratch` image and complicates the single-binary model; keep it in reserve if (1)–(2) aren't enough.

**Consequences:** Until this is implemented (proposed for M4, with the Helm chart), standalone deployments need a memory limit of at least ~3× the steady-state RSS for their list set, or 256 MiB for list sets over ~1M names. `docs/` will say so with the measured numbers.

## ADR-026 — Event capture: byte rings, sizes, and precision (Accepted)
**Context:** `spec/06` §1–2 describes a fixed-size, ~128-byte `QueryEvent` with a 64-byte inline qname, per-worker rings of 65,536 slots (~8 MiB each), and HDR histograms with 3 significant digits. T3.1's AC is "drop counter 0 at 100k qps sustained on x86 with default ring sizes". The footprint priority and the M2 RSS budget (64 MiB with telemetry on) push back on several of those sizes.

**Decision:**
- **Variable-length records in a byte ring** (`rtrb::RingBuffer<u8>`, one per producing thread): a 61-byte header plus the full wire-format qname, lowercased, so ~85 bytes per typical query. A 64-byte inline name would truncate exactly the long names that DGA and anomaly detection (OBS-009/013) care about. A record is written with `push_entire_slice`: all of it or nothing, wait-free. A full ring drops the event and counts it per ring (`wayline_telemetry_dropped_total{ring}`); counters and the Prometheus histograms never drop.
- **Ring size:** `[telemetry] ring_slots` stays the knob, in events of ~128 bytes. The default drops from 65,536 to **4,096 (512 KiB per producing thread)**. With one aggregator pass every 25 ms, a fully loaded worker (~42k events/s, ~3.5 MB/s) fills it in ~170 ms, about 7× the drain period. With UDP workers plus Tokio workers each owning a ring, the spec default would have cost 8 MiB × threads (over 100 MiB on a 12-thread host).
- **Rings per producing thread, not per listener worker:** deferred answers complete on Tokio threads, so each thread that emits gets its ring on first use (one allocation and one short lock per thread lifetime), then never allocates (tested).
- **HDR precision: 2 significant digits** (1%) instead of 3. Each 1 µs–60 s histogram with `u32` counts is ~10 KiB instead of ~70 KiB. With per-client (256 + other), per-qtype, per-path, per-stage, and per-upstream histograms for the current and previous hour, that's at most ~7 MiB instead of ~45 MiB. Histograms allocate on first use.
- **Deferred to T3.2:** qname/client interning (only the segment store needs it; top-K holds names directly), and SQLite persistence of rollups (`06` §3). Until then, the minute and second windows (48 h and 15 min) and the hourly top-K and histograms (current and previous hour) are in memory only. Persistence lands with the store, its retention, and its write budget.
- **Upstream attribution:** `QueryEvent.upstream` stays 0 for now. Singleflight shares one answer between coalesced clients, so per-upstream analytics come from `UpstreamEvent`s (one per exchange, prefetches included), keyed by the upstream's stable config-order ID.

**Measured (homelab, Ryzen 5 5500U, 4 UDP workers, dnsperf on the same host, 2026-10-03):**
- **AC met:** 99,991 qps of `cache-hot` sustained for 60 s: 5,999,502 queries, 5,999,502 events, **0 dropped**, 0% loss, RSS 41 MiB.
- Hot-path cost, A/B against the previous commit, 10 rounds in alternating order: p50 at 50% load 34 → 34 µs; p99 at 50% load 751 → 751 µs (medians); saturated `cache-hot` qps 169k → 163k (median, −3.7%, with overlapping run ranges of 149–183k vs 148–183k). An earlier 6-round A/B gave −2.4%. So the event path probably costs 2–4% of saturated cache-hit throughput, within this host's run-to-run spread, and nothing measurable at realistic load.
- Locally, 4 producers at 25k events/s each with the default ring and drain period: 0 drops (optimized build).

**Consequences:** Full names in every event. About 2–8 MiB of rings depending on thread count, and bounded aggregate memory (windows ~1 MiB, top-K ~1 MiB, histograms ≤ ~7 MiB). If a host's aggregator can't keep up (a slow Pi under a flood), events drop and are counted, and DNS is unaffected.

**Amended 2026-10-08 (review 04-01, 04-07; amendment Proposed):** the epoch (`Hub::ts_us` = epoch + monotonic elapsed) follows steps of the system clock: the aggregator thread re-anchors it when the wall clock and the epoch-derived time differ by a second or more (one clock read per drain; the query path reads one relaxed atomic). A Pi without an RTC is stepped by NTP after Wayline starts, which left every later event, query-log row, and rollup minute on the old offset until a restart. Steps are exported (`wayline_clock_steps_total`, `wayline_clock_last_step_seconds`). `QueryEvent.upstream` now records the upstream that answered (the owner's choice, review 04-07): the ID travels with the answer through singleflight, so coalesced clients all name the winner, and cached, local, and blocked answers stay 0. Per-upstream analytics still come from `UpstreamEvent`s, which count every exchange, prefetches included.

## ADR-027 — Query-log segment format and search (Accepted)
**Context:** `spec/06` §4 defines the query log: hourly columnar segments, blocks of up to 8192 rows, per-column encodings with zstd, a block index with a 1 KiB bloom over name and client IDs, a segment dictionary, dictionary-first search, and a small search pool with "1 thread on Pi by default". T3.2's AC: a search over a 50M-row synthetic dataset in ≤ 2 s on a Pi 4, with the format fuzzed. Measuring against that AC changed several details.

**Decision:**
- **Files:** `qlog/YYYY/MM/DD/HH-<node>-<part>.seg`. A new part starts after a restart, after a dropped block (a later block must never reference dictionary entries only the dropped block introduced), or when the segment dictionary reaches 65,536 names or clients. The cap bounds the writer's memory under floods of unique names.
- **Self-describing blocks:** each block carries the dictionary entries it introduces, so a segment still being written, or cut short by a crash, is readable by walking block headers. The footer (block index, name filter, trailer) is only a faster path, written when a part is finished.
- **Encoding:** every column is a varint (or byte) stream compressed with zstd level 3; the spec's per-column delta/RLE/frame-of-reference encodings are left to zstd. Measured at 13.9–14.4 B/row (spec: 10–20). Rows are sorted by time within a block.
- **Per-section length and checksum table in the block header**, so a search reads and verifies only the sections it needs: one positional read for one column, one read for several. Checksums are xxh3-64, which only detects corruption (nothing here is content-addressed). BLAKE3 over every section was a measurable share of a 30-day search on a Pi.
- **Blooms keyed by content hashes, not dictionary IDs**, so blocks are ruled out before any dictionary is read. The spec's 1 KiB block bloom stays for clients and unfinished segments, but it can't rule out names: blocks hold thousands of distinct names, about 60% false positives. So each finished segment also gets a **name filter** in its footer (~10 bits and 7 probes per name, ~0.8% false positives). An exact-name search over 30 days skips about 99% of segments after one small read.
- **Dictionary handling:** dictionaries are decompressed in bulk into one buffer and indexed in place (no allocation per name), read only when a name or client predicate needs them. Output rows resolve their few names sparsely, from just the dictionary blocks holding those IDs. Predicates run column at a time into a selection vector; the time column is skipped when a block lies inside the range.
- **Search threads:** up to 4 (default `min(cores, 4)`), each at the lowest CPU priority via a thread-start hook (`SCHED_IDLE` in the server and CLI), so a search only uses CPU that DNS doesn't. This changes `06` §4's "1 thread on Pi by default": on one Pi core, substring and latency searches over 50M rows take ~5 s. A persistent pool claims segments newest first; results merge in order; the pool stops as soon as the page is full.
- **Write path:** the builder runs on the aggregator thread (interning, privacy, rows; no I/O). A writer thread encodes, compresses, appends, writes footers, and runs retention every 10 minutes, fed by a bounded queue of 8 blocks. A full queue drops the block and counts it (`wayline_qlog_rows_dropped_total`). DNS never waits on the disk.
- **Privacy levels** apply at write time: 1 stores names as a one-label hash, so identical names still group together; 2 also zeroes clients; 3 writes nothing. Per-group levels (`06` §4) wait for group-level config.
- **Not yet:** `node` is 0 until cluster membership (T5.x); rows from several nodes in one hour aren't merged by time. SQLite rollup persistence (ADR-026) moves to T3.3 with the Prometheus/rollup work, which uses it, so `rusqlite` arrives with its first consumer.

**Measured:**
- Synthetic 50M rows over 720 hours: 40 Zipf clients, 20k Zipf domains plus 15% one-off tracking names (pessimistic: real homes have far fewer), 15.1M dictionary entries, 686 MiB.
- **Pi 4** (Technitium in production on the same Pi, search at nice 10, 4 threads, page cache warm), second round:

| Query | Time |
|---|---|
| exact rare name | 0.21 s |
| rare substring | 1.78 s |
| client + blocked, 1000 rows | 0.43 s |
| type filter with no matches (full column scan) | 0.75 s |
| latency ≥ 1 s (1000 rows across 590 segments) | 1.92 s |
| newest rows, last 2 hours | 0.03 s |

  **AC met with 4 idle-priority threads, with thin margins on the two heaviest queries.** On 1 thread the same two take ~5 s.
- x86 (laptop, 4 threads): every query ≤ 0.9 s.
- Fuzzing: `qlog_segment` (raw, checksum-repaired, and structure-aware modes), ~670k runs across three sessions, clean.

**Consequences:** Interactive search stays within 2 s on a Pi for a month of a busy home's queries, without stealing CPU from DNS. Heavier work (a multi-month substring scan, or a much higher share of unique names) degrades linearly. If that matters, the next step is a cross-segment name index (one dictionary per day or week), not more threads.

## ADR-028 — API listener, crate boundary, and the read-only first slice (Accepted)
**Context:** `spec/07` defines the API conventions and resource map but no listener: `06` §5 says only that `/metrics` is "also on the API port". T3.4 (API-001, API-002) is the skeleton, and the owner asked for a UI next for testing, which needs an API. API-003 (auth) is T3.5.

**Decision:**
- **Listener:** a new `[api]` section (`enabled = true`, `listen = "0.0.0.0:8053"`) on its own TCP listener, also serving `/metrics` and `/livez`, `/healthz`, `/readyz` (`06` §5). Port 8053 avoids 53/80/443, Pi-hole's 80, and Technitium's 5380/53443 (the owner runs Technitium on the same Pi). The metrics listener (9153) stays for scrapers.
- **Crate boundary:** `wayline-api` owns routes, request/response types, problem+json, time parsing, and the OpenAPI document. It reaches the server only through a `Backend` trait implemented by the binary (`api_backend.rs`) over the state that already exists for `/metrics`, the pipeline, the aggregates, the query log, and list status. So the API never depends on pipeline internals, and the trait is the seam a cluster proxy (federated scope) plugs into later.
- **OpenAPI:** `utoipa` 6 generates OpenAPI 3.1 from the handlers. Doc comments become summaries and descriptions, and a test fails if any operation lacks either (AGT-001). `docs/api/openapi.json` is committed, and a test fails when it drifts (`07` §1); regenerate with `UPDATE_OPENAPI=1`.
- **Conventions:** camelCase JSON with units in field names; `{"items": [...]}` for collections; cursor pagination on the query log (other collections are small and unpaged for now); `from`/`to` as RFC 3339 or relative offsets; errors as RFC 9457 problem+json with a stable `code` enum and a `hint`; `scope` accepted on analytics calls, where `cluster` and `node:local` mean this node and anything else is a 400 `unsupported_scope` until clustering.
- **Read-only until auth:** T3.4 ships GET endpoints only (system info, stats summary/timeseries/top/latency, query log, explain, lists, groups, clients, upstreams). Mutations, with dry-run and idempotency keys (AGT-002/003), come with T3.5 so nothing can be changed without authentication. Until then the listener answers only `[access] allowed_networks`, like `/metrics`.
- **Roadmap order:** at the owner's request (2026-10-04: "we will want a UI to help with testing"), T3.5 and T3.9 come next. T3.3 (Prometheus set, Grafana, SQLite rollups) moves after T3.9; none of the UI depends on it, since the dashboard reads the in-memory windows.

**Consequences:** The UI and agents have a documented, typed surface now. Every later endpoint follows the same pattern (types and doc comments in `wayline-api`, data from `Backend`).

## ADR-029 — Local sign-in details (Accepted)
**Context:** `spec/08` §6 and API-003 define local users (Argon2id), session cookies with CSRF, opt-in HTTP Basic, scoped API tokens, TOTP, lockout, RBAC, and a first-run setup token. Several details are left open.

**Decision:**
- **Storage:** users, recovery codes, sessions, and tokens in SQLite `<data_dir>/state.db` (rusqlite, bundled). Session IDs, token secrets, and recovery codes are stored only as BLAKE3 hashes (they are 256-bit random, so a slow hash adds nothing); passwords as Argon2id PHC strings with the `08` §6 parameters. If `state.db` can't be opened, the API stays off and DNS keeps answering (rule 5).
- **Cookie `Secure` flag:** set only when the request arrived over HTTPS (`X-Forwarded-Proto: https`), because the API has no TLS listener yet and browsers drop `Secure` cookies over plain HTTP, which would make sign-in impossible on a LAN. `HttpOnly; SameSite=Strict` always. Revisit when the API gets TLS (`08` §6 asks for `Secure` unconditionally).
- **CSRF:** a per-session random token returned at sign-in and by `GET /auth/status`, required as `X-CSRF-Token` on every non-GET request authenticated by the cookie. Tokens and Basic don't need it (they are not sent automatically by browsers).
- **Tokens:** `tt_<16-char id>_<43-char secret>`. Scope caps the owner's role (`read` → viewer, `write` → operator, `admin` → admin). The optional group scope from `08` §6 is deferred to the `family` role (P1).
- **Basic:** per-user opt-in; refused over plain HTTP unless `[auth] allow_insecure_basic`; verified results cached 60 s keyed by a salted BLAKE3 hash of the credentials, invalidated on any change to the user. Users with TOTP can't use Basic (it would bypass the second factor).
- **Password policy:** 10–256 characters, no composition rules (NIST SP 800-63B).
- **Lockout:** per username and per client address, 5 free failures, then 30 s × 2^n up to 15 minutes; in memory (a restart clears it). Unknown usernames take the same time as wrong passwords (a dummy Argon2 verify).
- **Sessions:** 7 days absolute, 1 day idle (configurable in `[auth]`); `last_seen` is written at most once a minute; a password change ends the user's other sessions; disabling or deleting a user ends all of theirs; hourly purge.
- **TOTP:** RFC 6238, SHA-1, 6 digits, 30 s, ±1 step; each step is accepted once (replay protection); ten recovery codes, single-use. `[auth] totp_required_roles` refuses password-only sign-in for those roles until TOTP is enrolled (403).
- **First admin:** the setup token is kept in `<data_dir>/setup-token` (mode 0600) and logged, so it survives restarts and `wayline auth setup-token` can print it; it is deleted once an admin exists. Deployments can instead set `WAYLINE_BOOTSTRAP_ADMIN_USER` with `..._PASSWORD` or `..._PASSWORD_HASH` (Argon2id PHC only; `wayline auth hash-password` makes one), applied only while no user exists.
- **What is open:** `/api/v1/auth/{status,setup,login}`, `/api/v1/openapi.json`, and the probes. Everything else, including `/metrics` on the API port, needs a sign-in. The dedicated metrics listener (`:9153`) stays unauthenticated and limited to `allowed_networks`, so existing scrapers keep working. The API listener also stays limited to `allowed_networks` (defense in depth).
- **AGT-002/003:** the auth endpoints don't take dry-run or idempotency keys: sign-in, sign-out, and token creation aren't meaningful to preview, and replaying a token creation must not mint a second secret silently. Configuration mutations will take both when they land.

**Consequences:** The API is safe to expose on the LAN, and the UI (T3.9) can build sign-in and first-run screens on `/auth/status`. TLS on the API listener and OIDC (API-004) are later tasks; until TLS, HTTP Basic needs a TLS-terminating proxy.

**Amended 2026-10-08 (review 06-01, 06-08; amendment Proposed):** at most four password checks (Argon2id, 19 MiB each) run at once; beyond that sign-in and uncached HTTP Basic answer 503 with `Retry-After: 1`, not counted as a failure, so a burst of sign-ins can't run the node out of memory (`02 §8`). HTTP Basic failures now count against the address as well as the username, and a success clears both, as the sign-in form does.

## ADR-030 — Web UI MVP: serving, security, and scope (Accepted)
**Context:** T3.9 (API-005) asks for a UI MVP: login, dashboard, query log + explain, groups, lists, upstreams, local DNS, and settings, ≤ 400 KiB gzipped, with a Playwright suite. ADR-009 fixes the stack (Svelte + uPlot, embedded). The API has no configuration mutations yet, no live tail (T3.7), and no OIDC (T3.6).

**Decision:**
- **Serving:** `wayline-api` embeds `ui/dist` with `rust-embed` (`allow_missing`, so Rust builds and tests work without Node; such a binary serves a one-paragraph page saying the UI isn't built). The API router's fallback serves the UI for everything outside `/api/`. Static files need no sign-in (they hold no data); every data call does.
- **Routing:** hash routes (`#/queries?client=...`), so the server only serves `/`, `/assets/*`, and `/favicon.svg`, and filters are bookmarkable without server-side SPA fallbacks.
- **Security:** CSP `default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'`, plus `X-Frame-Options: DENY`, `nosniff`, and `Referrer-Policy: no-referrer` (`08` §6). The UI never uses inline scripts, `style` attributes, or `{@html}`; dynamic styles go through Svelte's `style:` directive (CSSOM, allowed by CSP). The Playwright suite fails on any console error, so CSP violations fail CI. HSTS waits for TLS on the API listener.
- **Size and caching:** `npm run build` writes a `.gz` beside each text asset (served on `Accept-Encoding: gzip`; amended by ADR-168: only the `.gz` is kept, and the server inflates it for a client that doesn't accept gzip) and fails over 400 KiB gzipped. Hashed `assets/*` are `immutable`; `index.html` is `no-cache`. The MVP is ~60 KiB gzipped.
- **Types:** `src/lib/api-types.ts` is generated from `docs/api/openapi.json` (openapi-typescript) and committed; CI fails if it is stale, so the UI breaks at type-check time, not at runtime, when the API changes.
- **Build:** Node is build-time only: a `node:24` stage on the build platform builds `dist/` once for all image architectures. CI's `ui` job runs svelte-check, the budget, and Playwright (headless Chromium) against a real binary with an inline blocklist and a local record (no internet needed).
- **MVP scope versus `07` §3:** shipped: first-run setup and sign-in (with TOTP and recovery codes), dashboard (KPIs, stacked queries by status, upstream exchanges, where time goes, top domains/blocked/clients, upstream share and health; every chart has a table view), query log (filter chips, URL filters, cursor paging, per-row timing bar, "Why?" drawer), explain page, clients (seen and configured), groups, lists, upstreams (breaker, latency), settings (password, TOTP, tokens, users, system), light/dark themes, 360 px layout. Deferred: OIDC sign-in (T3.6); editing groups, lists, upstreams, and local records, and the allow/block quick actions (need the configuration API with AGT-002/003); live tail via SSE (T3.7; the log polls with "Auto-refresh" meanwhile); a virtualized table (100-row pages for now); the schedules editor, presets gallery, client merge and profile pages, analytics, cluster page and scope selector (M5), and the audit log (T3.8). The TOTP enrollment shows an `otpauth://` link and the key rather than a QR code, to avoid a QR dependency. The latency tile shows the upstream p90 because the API exposes p50/p90/p99, not p95.

**Consequences:** The resolver ships its own UI in one binary with no runtime dependencies. Each new API feature can add its page incrementally; the suite and the type drift check keep the UI and API in step.

## ADR-031 — Prometheus metric set and SQLite rollups (Accepted)
**Context:** T3.3 completes the `06` §5 metric set (OBS-005, OBS-011), ships a Grafana dashboard, and persists rollups (`06` §3, moved here by ADR-027). Rule 4 forbids new hot-path work without a benchmark.

**Decision:**
- **Where series come from:** the per-thread counters (T1.9) stay as they are. Series that need per-event detail (`wayline_stage_duration_seconds`, `wayline_upstream_duration_seconds{upstream,protocol}`, `wayline_blocked_total{group,list}`, opt-in `wayline_client_queries_total{client}`) are built by the aggregator thread from query/upstream events into cumulative classic histograms (the same 50 µs–5 s buckets) and counters. Nothing new runs on the query path; the cost is that these series miss events dropped by a full ring, which `wayline_telemetry_dropped_total` already reports. The only hot-path change is one increment for `wayline_cache_prefetch_total`, under a lock already held. bench-smoke after the change: 191,533 qps cache-hot, 0% loss.
- **Bounded cardinality:** blocks are keyed by (group, list) with at most 4,096 pairs; per-client series are off by default and capped at `per_client_cap` (default changed 256 → 100 to match `06` §5), the rest summed as `client="other"`; upstream series follow the configured upstreams.
- **Label deviations from `06` §5:** no `node` label on every series: Prometheus already adds `instance`, and `node` is on `wayline_build_info` for joins; cluster-wide views will add it when nodes federate (M5). `qtype` stays in its own family (`wayline_queries_by_qtype_total`) instead of a third label on `wayline_queries_total`, keeping that family at 22 series instead of 286. `wayline_upstream_requests_total` gains `outcome` (`success`, `failure`) from the router's health counters (every attempt, including health probes) and replaces `wayline_upstream_failures_total`. `wayline_ratelimited_total` mirrors `queries_total{status="rate_limited"}`. The DNSSEC, cluster, and qlog-write-time series wait for their features.
- **Grafana:** `deploy/grafana/wayline-dashboard.json` is generated by `deploy/grafana/build.py` (CI checks it is current) and uses only exported metrics, with datasource/job/instance variables.
- **Rollups:** `<data_dir>/rollups.db` (separate from `state.db` so analytics writes never contend with sign-in): `rollup_minute` (7 days), `rollup_hour` (400 days), `rollup_day` (forever), `hour_top` (top 100 per kind per hour), `hour_latency` (percentile summaries per hour; HDR histograms are not stored, since percentiles of merged hours aren't needed yet and summaries are tiny). Counts are a versioned little-endian blob with column counts in the header, so later builds read old rows. A background task flushes completed minutes once a minute, re-writing the last 3 minutes for late events but never minutes from before the process started (so a restart can't overwrite saved data with a partial view); hour and day rows are recomputed from the rows below on every write (idempotent). Retention runs hourly. All SQLite work is on a blocking thread; open or write failures are logged and the API falls back to memory (rule 5).
- **API:** `step` gains `hour` and `day` (rollups); `step=minute` merges stored minutes with memory (memory wins); `stats/summary` sums hours for ranges beyond 48 hours. The dashboard UI adds 7- and 30-day ranges.

**Consequences:** Charts and summaries reach back 400 days and survive restarts with ~1 KiB per stored minute at most. Querying a past hour's top-K through the API is not exposed yet (stored for the analytics pages).

**Amended 2026-10-08 (review 04-04, 04-11; amendment Proposed):** the hourly top lists in `rollups.db` follow the query log's privacy level: names hashed exactly as the query log stores them at level 1 and above, no list of clients at level 2 and above (they were kept in plain text for 400 days at every level). A restart in the minute after an hour closes no longer loses that hour's lists: once the startup replay is over, the writer stores them if nothing is stored for the hour.

## ADR-032 — Live tail over Server-Sent Events (Accepted)
**Context:** OBS-008 / `06` §6: `GET /api/v1/queries/stream` (SSE) "or `/ws`", server-side filters (client, group, status set, qname glob, upstream, min latency, node), and a per-subscriber rate cap (default 500 events/s) with inline drop counts. Rule 4 forbids hot-path cost; rule 5 says telemetry can't affect DNS.

**Decision:**
- **SSE only, no WebSocket:** one-way delivery is all a tail needs; SSE works through proxies, reconnects by itself in browsers (`EventSource`), and authenticates with the session cookie (GET, so no CSRF header). A WebSocket can be added later if a use appears.
- **Source:** the aggregator thread's sink (beside the query-log writer) copies query events into a `tokio::sync::broadcast` channel (4,096 deep) only while a subscriber exists; otherwise the cost is one atomic load per event. The query path is unchanged. The query-log privacy level applies (1: names hashed, 2: clients hidden too, 3: no tail).
- **Per subscriber:** a task filters raw events (no allocation: names are compared via a reused buffer), applies a token bucket (`rate`, default 500/s, 1–2000), formats matches as the same `QueryRow` as `GET /queries`, and every second reports skipped matches as `event: dropped` `{dropped, reason: "rate"|"lag"}` (lag: it fell behind the broadcast channel or its own 256-item queue). Filters: `name` + `match` (substring, exact, suffix, glob; regex is rejected to keep per-event cost bounded), `client`, `group` (primary group), `status`, `qtype`, `upstream`, `minLatencyMs`. `node` waits for clustering. At most 16 concurrent streams per node (503 beyond). A comment every 15 s keeps idle connections open.
- **Measured** (bench-smoke on the dev box, two subscribers attached for the whole run: one unfiltered at the 500/s cap, one with a name filter matching nothing; two rounds in opposite order): cache-hot 196k and 169k qps with subscribers vs 143k and 166k without, 0% loss in all runs; p99 at 50% load 3.4/3.5 ms vs 2.6/4.0 ms (within this machine's noise); p50 at 50% load 655/367 µs vs 167/215 µs, a small but consistent median cost under heavy load from formatting on the aggregator and subscriber tasks sharing CPU with the load generator. Acceptable for an operator watching a live view; zero when nobody watches.
- **UI:** the query log's "Auto-refresh" polling becomes **Live** (EventSource with the page's filters; rows flushed every 250 ms; newest 500 kept; skipped count shown). Rcode and time filters don't apply to a live view and the page says so.

**Consequences:** "Watch it happen" works in the UI, from `curl -N`, and for agents. Subscriber tasks share the async runtime with upstream I/O, which is why the cap, the subscriber limit, and allocation-free filtering matter; if a home ever needs more, move subscribers to a dedicated thread.

## ADR-033 — Audit log: what, where, and how it is chained (Accepted)
**Context:** API-006 asks for an audit log of every config change (who, when, diff), replicated cluster-wide; `08` §6 makes it append-only and hash-chained; AGT-005 asks for agent attribution and a reason. Today the only mutations are sign-in administration and config reloads (config editing through the API comes later).

**Decision:**
- **Storage:** an `audit` table in `state.db` (migration 2): `seq`, `ts`, `actor`, `actor_kind` (`session`, `token`, `basic`, `system`), `remote`, `action`, `target`, `detail` (JSON), `reason`, `prev_hash`, `hash`. `hash = BLAKE3("wayline-audit-v1" ‖ prev_hash ‖ seq ‖ ts ‖ each field with a presence byte and length)`, genesis `prev_hash` = 32 zero bytes. SQLite triggers abort UPDATE and DELETE. Verification recomputes every hash and link and also checks that `seq` has no gaps; truncation at the end is caught by comparing the head hash with a copy kept elsewhere (documented).
- **What is recorded now:** `user.create|update|delete`, `user.password`, `user.totp.enable|disable`, `token.create|revoke`, `auth.login` (successful sign-ins), `auth.lockout` (the first lock of a username or address, not every failed attempt, so a password-guessing run can't flood the log), first-admin creation by setup token or bootstrap environment, and `config.reload` (the dotted paths of changed settings, never values: configs may hold secrets). Updates record `{field: {from, to}}`; passwords and secrets appear only as `"changed"`.
- **Attribution:** sessions and Basic record the username; API tokens record `token:<name> (owner: <user>)` (AGT-005); an optional `X-Wayline-Reason` header (trimmed to 500 characters) is stored as the reason (required for agents once plan/apply exists).
- **Failure handling:** the change happens first and the entry is appended after; if the append fails, the error is logged rather than undoing the change (the audit store is the same SQLite file, so this is rare). Moving to "write the entry in the same transaction" comes with the config-edit API, where it matters most.
- **Access:** admins only (`GET /api/v1/audit` with cursor paging and action-prefix/actor filters; `GET /api/v1/audit/verify`), the UI's Settings → Audit log, and `wayline audit list|verify` offline. No retention: entries are small and the log is append-only by design.
- **Deferred:** cluster replication (M5, with the config change log), MCP client name/version in entries (with the MCP server), signed head checkpoints.

**Consequences:** Sign-in administration and reloads are accountable now, and every future mutation endpoint gets auditing by calling `Auth::record` with a diff.

## ADR-034 — OIDC sign-in: library, flow, and account rules (Accepted)
**Context:** API-004 / `08` §6: Authorization Code + PKCE, discovery, multiple providers, claim → role mapping, JIT provisioning, optional verified email, back-channel and RP-initiated logout, ID-token validation with JWKS rotation, local sessions after sign-in, a canonical `public_url`, and `disable_local_login` with a break-glass admin from `allowed_admin_networks`. AC: integration tests against Keycloak and Authentik.

**Decision:**
- **Library:** `openidconnect` 4 (the `02` §7 crate) without its bundled HTTP client. The binary supplies requests through the list fetcher's existing hyper + rustls client (system resolver, Mozilla roots, no redirects followed, 1 MiB, 15 s), so no second HTTP/TLS stack. Cost: ~0.6 MB gzip on the binary (RSA/EC/Ed25519 verification crates). `cargo deny` flags RUSTSEC-2023-0071 (`rsa`, Marvin timing attack): it concerns RSA *private-key* operations; Wayline only verifies ID-token signatures with providers' public keys and holds no RSA private key, so the advisory is ignored in `deny.toml` with that justification, to be revisited when a fixed `rsa` ships.
- **Flow:** `GET /api/v1/auth/oidc/{id}/start` (302 to the provider with PKCE S256, state, nonce) and `GET .../callback`. Flow state lives in memory for 10 minutes (max 1,000), keyed by `state` and bound to the starting browser by an HttpOnly `SameSite=Lax` cookie (Strict cookies aren't sent on the provider's redirect back), so a callback can't be replayed or completed in another browser. `returnTo` must be a UI hash route (no open redirect). Failures redirect to `/#/?loginError=...`.
- **Validation:** `openidconnect` checks signature (provider JWKS), issuer, audience, expiry, and nonce; allowed algorithms are the asymmetric ones (RS/PS 256–512, ES256/384, EdDSA), never HMAC. Discovery (with keys) is cached for an hour and refreshed once when a signature doesn't verify (key rotation). Custom claims (groups, nested `realm_access.roles`) are read from the verified token's payload; claim paths are dotted.
- **Accounts:** users are keyed by (provider, `sub`) (`state.db` migration 3) and created on first sign-in with an unusable password; the username comes from `preferred_username` (or `username_claim`, then `email`, then `sub`). A provider account is never attached to an existing local account by name (that would let a provider-side rename take over an account); a clash yields `name@provider`. The role is the highest any group maps to (`default_role` otherwise; none: refused), re-evaluated at every sign-in and audited when it changes. TOTP is the provider's job for these accounts. Disabled accounts stay disabled.
- **Sign-out:** RP-initiated with `client_id` and `post_logout_redirect_uri = <public_url>/` (from discovery's `end_session_endpoint`). No `id_token_hint`, to avoid storing ID tokens; Keycloak therefore asks for confirmation, and Authentik's default invalidation flow shows its own page. **Back-channel logout is deferred** (needs provider session IDs and a token endpoint for logout tokens; sessions are short and local).
- **Break-glass:** `disable_local_login` refuses password sign-in and HTTP Basic except for admins from `allowed_admin_networks` (default: private networks and loopback); `/auth/status` tells the UI whether to show the password form for this client.
- **Tests:** an in-process fake provider (discovery, JWKS, token endpoint, RS256 tokens) covers the flow in unit tests; `ui/tests/oidc/compose.yml` runs Keycloak 26.4 and Authentik 2025.10.1 with fixtures, and the `oidc` CI job runs the Playwright spec against both (admin, viewer, refused user, sign-out).
- **Proxies:** `[api] trusted_proxies` (default none): for requests from those addresses, the client is the rightmost `X-Forwarded-For` entry that isn't a trusted proxy (entries further left are client-controlled). Without it, everything behind an ingress shares the ingress address: one client's failed sign-ins would lock out everyone, and audit entries and break-glass checks would see the proxy. `X-Forwarded-Proto: https` keeps setting the cookie's `Secure` flag (ADR-029).
- **Resilience:** a provider that can't be set up (missing secret file) is logged and skipped; the API keeps working, and so does password sign-in, except that `disable_local_login` still applies: only admins from `allowed_admin_networks` can use a password (corrected 2026-11-18, issue #63; this line used to say password sign-in keeps working, which is false under the flag).
- **Deferred:** back-channel logout, multiple redirect URIs per node (cluster nodes share `public_url` for now), OAuth for agents (AGT, P1).

**Consequences:** Homes and labs with an identity provider sign in with it; local passwords become optional. Each provider must be registered with the exact redirect URI.

**Amended 2026-11-18 (issue #63; amendment Proposed):** the default `allowed_admin_networks` (private networks and loopback) stays. A loopback-only default would end break-glass for every existing user of the flag on upgrade, discovered only when the provider is down, and it would not help behind a proxy on the same host. What changes is how plainly the state is told. (1) With the flag on, start-up warns when the list includes whole networks, that is a range of more than one address that is not this machine (the form is still open to everyone on them; it says whether the list is the default), informs when it names only this machine and single hosts (`/32`, `/128`; ADR-175), and warns for `[]`. It is logged from `auth_setup::open` whether or not a provider could be set up (it used to be skipped exactly then); a Helm resolver pod, where nobody signs in, gets information only. (2) `wayline config check` warns for an empty list. (3) The proxy rule is stated plainly: loopback is trusted for `X-Forwarded-Proto` only, never for `X-Forwarded-For`, so a proxy on the same host needs `trusted_proxies = ["127.0.0.1/32"]` for the client address (otherwise a loopback-only list is open to everyone the proxy serves), and `trusted_proxies` lists only the proxies (a LAN there lets any machine forge a loopback address); behind source NAT address checks can't be trusted, and `[]` is the setting. (4) The Resilience bullet above is corrected: a provider that fails to set up leaves the gate in force. (5) Turning the flag on does not end existing sessions or API tokens (by design), and lockout counters are per node and in memory. The `/auth/status` field, the sign-in label, and the Settings note are ADR-175 (Proposed). Open for the owner: a pre-1.0 deprecation of the default, and treating loopback as a trusted `X-Forwarded-For` source for a proxy on the same host.

## ADR-035 — Helm chart: allInOne first, client-IP proof in CI (Accepted)
**Context:** T4.1 / OPS-002/003 asks for `allInOne`, `scaled`, and `daemonSet` shapes, Services with `externalTrafficPolicy: Local`, PDB, HPA, probes, NetworkPolicy, ServiceMonitor, cert-manager, `existingSecret` everywhere; AC: `ct install` on kind and k3d arm64, DNS via the LB, and client IPs preserved in the query log in an e2e test. Clustering (M5) doesn't exist yet.

**Decision:**
- **Shapes:** only `allInOne` (one StatefulSet with a volume) until M5. `scaled` and `daemonSet` need a controller to distribute filter snapshots and share users/sessions; without it every replica would compile its own lists and keep its own sign-in state, so sign-in would break across replicas. `values.schema.json` refuses the other modes with that reason. HPA and PDB belong to `scaled` and come with it (a PDB on one replica only blocks node drains).
- **Ports:** in the pod's own network the container listens on 5353 and the Service maps 53 → 5353 (no capability needed). `hostNetwork: true` binds 53 on the node, which needs root: the container then runs as UID 0 with every capability dropped except `NET_BIND_SERVICE`, read-only root, no privilege escalation (Kubernetes doesn't grant ambient capabilities to non-root users).
- **Services:** one DNS Service with UDP and TCP 53 (mixed protocols, k8s ≥ 1.26), `externalTrafficPolicy: Local` by default, LB annotations passed through; `NOTES.txt` warns on `Cluster`. A separate API Service (ClusterIP by default; LoadBalancer or Ingress optional) and a ClusterIP metrics Service for the ServiceMonitor.
- **Probes:** startup and readiness on `/readyz` (listeners bound), liveness on `/livez`. No `preStop` sleep: the image has no shell, and the binary already drains on SIGTERM (readiness off first, OPS-007).
- **Secrets:** bootstrap admin from an existing Secret (env vars), any Secret mounted read-only under `/etc/wayline-secrets/<name>` (optional mounts let the pod start without them).
- **Monitoring:** ServiceMonitor, a PrometheusRule with five default alerts, and the Grafana dashboard ConfigMap (the same JSON as `deploy/grafana/`, kept identical by `build.py --check`).
- **cert-manager:** only through the Ingress (annotations); a DoT/DoH `Certificate` comes with those listeners (T4.5).
- **Proof:** `deploy/helm/e2e.sh` creates a kind or k3d cluster with MetalLB, installs the chart, queries through the LoadBalancer from the host (UDP and TCP), and asserts the query log recorded the host's own address on the cluster network, not a node or pod address. CI runs it on kind (amd64) and k3d (arm64), then `ct install` with `ci/*-values.yaml`. The script uses a private kubeconfig (it never changes the caller's current context) and gives k3d its own pod/service ranges so it also runs on a host that is itself a k3s node. Also verified on the owner's homelab (k3s + Cilium LB IPAM): real LAN clients appear with their own addresses.

**Consequences:** One-replica deployments are production-ready on any LoadBalancer implementation; HA within Kubernetes waits for clustering.

## ADR-036 — Guided UI: task-first names, help panels with diagrams, Simple/Advanced (Accepted)
**Context:** The owner (2026-10-04): Pi-hole is easy for non-experts; Technitium is powerful but assumes DNS expertise (zones, SOA, zone types). Wayline should offer the depth without demanding the expertise, and visual cues should help novices see what an option does. Recorded as API-011.

**Decision:**
- **Names by outcome, jargon as subtitle.** UI features are named for what they achieve; the DNS term appears underneath and in help: "Names on my network" (*local zone / records*), "Send a domain to another server" (*conditional forwarding*), "Block / allow lists" (*filter lists*), "Where answers come from" (*upstreams*). No separate "zones" concept in the UI: local names are grouped by domain, and SOA/NS are generated. Real zone features (import, secondary/transfer, serving a domain to other servers) live under Advanced on the same page.
- **One glossary, many readers.** `docs/help/topics.json` holds each topic: `id`, `title` (outcome), `term` (technical name), `summary` (one sentence), `when` (when you'd want it), `example` (home-network example), `caution` (what goes wrong if misused), `diagram` (kind, optional), `docs` (anchor). The UI imports it, the site renders it as a glossary page, and CI checks every help id used in the UI exists (and every topic is used or marked general). API descriptions stay in code (AGT-001) but use the same terms.
- **Help panels.** A "?" beside any setting opens a right-side panel with the topic in that fixed order (summary, diagram, when, example, caution, term, docs link). Keyboard and screen-reader accessible; no modal blocking the form.
- **Diagrams.** A `FlowDiagram` Svelte component draws inline SVG (no library, CSP-safe, a few KiB): a device, Wayline, and the possible destinations of a query (cache, local name, blocked, another server, upstream), with the path for this option highlighted and the user's own values filled in (`*.sororlab.dev → 192.168.5.122`). The same component illustrates help topics, previews changes before they're saved, and shows the Explain result ("this query went here, because of this rule"). Status colors and labels match the rest of the UI; every diagram has a text equivalent.
- **Simple / Advanced.** Each editing page has a Simple view (common fields, safe defaults) and an Advanced view (everything); the choice is remembered per user. Advanced never hides information that changes behavior: if an advanced field differs from its default, Simple shows a "customized in Advanced" note.
- **Previews and tests.** Every change shows a plain-language sentence plus diagram before saving (built on the API's dry-run, AGT-002), and each rule offers "Test a name" (explain).
- **Experts keep everything.** Config files, API, and CLI expose the full model; the UI never becomes the only way to do something.

**Consequences:** More UI content to write and keep current (one glossary file, checked in CI). The editing pages (T3.12 and later) are designed around this from the start; the read-only pages get help panels and diagrams in T3.11.

## ADR-037 — Masked-client-IP detector: what counts as infrastructure (Accepted)
**Context:** OPS-003 / `spec/08` §3.2: "the resolver detects when > 90% of queries come from ≤ 3 IPs inside the pod/node CIDRs and raises a UI banner". A pod doesn't know the pod or node CIDRs, and on a homelab the node network *is* the LAN, so "inside the node CIDR" would also match real devices.

**Decision:**
- **Window:** the aggregator keeps per-client counts for fixed 10-minute windows (≤ 256 clients each, off the query path). The detector reads the last complete window (or the current one before the first completes). At least 100 queries are needed to judge.
- **Infrastructure** = loopback; this host's default gateways from `/proc/net/route` and `/proc/net/ipv6_route` (inside a container that's the Docker bridge or the pod's gateway, where SNAT'd traffic appears; on a host network it's the LAN router, which matters when the router forwards everyone's DNS); node addresses in `WAYLINE_NODE_IPS` (the chart sets it from `status.hostIP`); and `[clients] infrastructure` networks for anything else (pod networks, other nodes).
- **Rule:** masked when the ≤ 3 heaviest clients that are infrastructure sent > 90% of the window's queries. A household whose traffic is dominated by a few real devices is never flagged, because they aren't infrastructure (conservative: a missed warning costs less than a false one).
- **Surfaces:** `clientIpsMasked` in `GET /api/v1/system/info` (share, sources, queries, window start), a UI banner linking to the docs (refreshed every minute), the gauge `wayline_client_ips_masked` with a chart alert after 30 minutes, and one log line per change. Evaluated only on API calls and scrapes.

**Consequences:** Multi-node clusters with `externalTrafficPolicy: Cluster` SNAT to *other* nodes' addresses, which are only recognized when listed in `[clients] infrastructure` (the chart's install notes already warn on `Cluster`).

## ADR-038 — Native installs: release assets, signing, install.sh, self-update, Compose defaults (Accepted)
**Context:** OPS-004 / `spec/08` §4 asks for a static binary with systemd unit and install script that "downloads + verifies (cosign/minisign)", `wayline self-update`, and the Compose bundle of §3.4. No release pipeline existed, and the §3.4 Compose example (`user: 65532` + `cap_add`) can't bind port 53: Docker doesn't give a non-root user ambient capabilities.

**Decision:**
- **Assets:** the image workflow's cached cross-build also exports the static musl binaries (`--target bin`) as `wayline-{x86_64,aarch64,armv7}-linux` plus `SHA256SUMS`. Every push to main replaces the `edge` prerelease; a `v*` tag creates a release and pushes image tags `X.Y.Z`, `X.Y`, `X`, `latest`.
- **Signing: minisign**, not cosign. Ed25519 over `SHA256SUMS`, verifiable offline with a 56-character public key (`deploy/release/wayline-release.pub`, also built into the binary), by `install.sh` (the `minisign` package, installed if missing) and by `self-update` (the `minisign-verify` crate: MIT, no dependencies). Cosign's keyless flow would need Sigstore's trust root and network access in both. The secret key is the repository secret `MINISIGN_SECRET_KEY`; without it releases aren't published (the job warns) rather than published unsigned.
- **install.sh:** POSIX `sh`, root, systemd required. Refuses on any signature or checksum mismatch and test-runs the binary before installing it; creates the `wayline` system user; never overwrites `/etc/wayline/wayline.toml` (the starter config is `deploy/compose/wayline.toml`, shared with Compose); swaps the binary atomically; asks (or `--disable-resolved-stub`) before turning off systemd-resolved's stub; waits for `/readyz`. Stable is the default channel; until a release is tagged it says to use `--edge`.
- **Unit:** a static `wayline` user (not `DynamicUser`, so the CLI can run as the same user against the same files), `StateDirectory=wayline`, `ProtectSystem=strict`, only `CAP_NET_BIND_SERVICE` (ambient and bounding), `@system-service` minus `@privileged`, netlink allowed (neighbor table), `MemoryMax=256M`.
- **self-update:** verifies the signature, compares this binary's SHA-256 with the release's (so "up to date" needs no version parsing and works for `edge`), downloads, checks the hash, runs `--version`, keeps `wayline.old`, renames atomically; `--restart` restarts the unit. Refused in containers. No key or URL override in production (the tests call the library with a fixture key).
- **Compose:** host network, read-only root, `cap_drop: [ALL]`, `cap_add: [NET_BIND_SERVICE]`, **as root** by default with `./data` bind-mounted (Docker creates it root-owned; a root process without `CAP_DAC_OVERRIDE` can't write the image's 65532-owned directory, which the e2e caught). Running unprivileged is documented: host sysctl `net.ipv4.ip_unprivileged_port_start=53` + `chown 65532 data`.
- **Health:** `wayline health [--url]` (an HTTP GET to `/readyz`) is the container healthcheck, since the image has no shell.
- **Tests:** CI job `native` runs the Compose bundle (host network, healthcheck, hardening) and `install.sh` against a locally served release signed with a throwaway key: DNS on 53 over UDP and TCP, runs as `wayline`, upgrade keeps the config, a swapped binary and a modified `SHA256SUMS` are both refused.

**Consequences:** The owner must add `MINISIGN_SECRET_KEY` once before the first binaries are published. The cluster-version check of `self-update` (spec §4) waits for clustering (T5.11).

## ADR-039 — DoT and DoH listeners, client IDs from certificates, PROXY v2 rules (Accepted)
**Context:** T4.5 (DNS-002/003) and T4.4 (DNS-020). The spec names SNI and DoH-path client IDs (`<clientid>.dns.example.com`) but not how the server knows which part of the name is the ID, how certificates are reloaded, or how PROXY headers are trusted.

**Decision:**
- **One connection path.** DoT is the TCP listener with a TLS acceptor (ALPN `dot`) in front; the TCP code now serves any stream, so pipelining, out-of-order answers, idle and in-flight limits are identical. DoH is hyper (HTTP/2 by ALPN `h2`, else HTTP/1.1; both already in the tree via axum) over the same TLS setup, calling the same `QueryHandler`. No new crates: rustls, tokio-rustls, hyper, hyper-util, rustls-webpki were already dependencies.
- **Client IDs come from the certificate.** If the leaf certificate has a wildcard name `*.X` and the SNI is `<label>.X`, the label is the client ID. No `server_name` setting to keep in sync with the certificate. The DoH path `/dns-query/<id>` wins over SNI. IDs are one DNS label, lowercased, carried inline in `RequestMeta` (a 64-byte `Copy` value, no allocation).
- **Certificate reload:** each TLS listener polls its two files' (mtime, length) every 10 s and swaps the `CertifiedKey` behind a `ResolvesServerCert`; new handshakes use it, open connections keep theirs; a failed read keeps the old one. Polling (not inotify) works with Kubernetes Secret symlink swaps and needs no new dependency.
- **DoH responses:** `Cache-Control: max-age` = min(answer/authority TTL, negative TTL), `max-age=0` without records. Requests the resolver never sees: wrong path or invalid client ID → 404, wrong media type → 415, other methods → 405 with `Allow`, bad base64url or shorter than a DNS header → 400, body over 64 KiB → 413. A handler `Drop` (e.g. rate limit) → 503.
- **PROXY protocol v2 only, and mandatory when enabled.** A listener with `proxy_protocol = true` reads a v2 header before TLS on every connection and closes connections without one (accepting both would let clients pick their address). v1 text headers are refused. `LOCAL` keeps the socket address. TLVs are skipped. There is no source allowlist: exposure must be limited by the network (documented).
- **Telemetry:** `Proto` gains `dot` and `doh` (metrics labels, query log, aggregates). Rollup rows carry a transport-column count (format version 2); version-1 rows still decode.
- **Helm:** `encrypted.dot` / `encrypted.doh` add ports to the same DNS LoadBalancer (so `externalTrafficPolicy: Local` keeps client IPs), with a certificate from an existing Secret or a cert-manager `Certificate`; pods listen on 8853/8443 unless on the host network.

**Consequences:** Clients must trust the certificate (a public CA, or a private one distributed to devices). DoQ and DoH3 remain skipped until their listeners (M7). *(Update: both shipped in M7, T7.7 and T7.8.)*

## ADR-040 — Config made through the API before clustering: managed entries in state.db (Accepted)
**Context:** API-002 (everything configurable through the API) and API-010 (name a device from the UI) need API writes now. Today the configuration is files only (on Kubernetes, the chart's values), and `spec/12` describes the end state: a change log held by the cluster primary, with GitOps mode refusing writes. Rewriting config files from the server would fight GitOps and lose comments.

**Decision:**
- **Managed entries, merged by name.** Entries written through the API are stored in `state.db` (`managed(kind, name, body JSON, updated, updated_by)`), starting with `client`. At every load (startup, `SIGHUP`, an API write) the effective config is the files plus the managed entries whose names the files don't use. The files are authoritative: file entries are read-only through the API (409), and the API can't create a name the files use.
- **Never breaks DNS.** If the merged config doesn't validate (a group a managed device names was removed from the file), the files alone are used and the reason is logged until it's fixed (rule 5). API writes are validated against the full resulting config before they're stored (422 with the field).
- **Write semantics that map onto the future change log:** one `config_version` counter in `state.db`, bumped by every write and returned as the `ETag` of `GET /clients` and in each response; `If-Match` refuses stale writes (412 `version_conflict`); `?dryRun=true` validates and reports (before/after, warnings, and an impact estimate: recent queries from the matched addresses, from the aggregator's current and previous hour) without storing; `Idempotency-Key` stores the first successful response for 24 h per user and replays it (a different request with the same key is 409). Writes need operator (or a `write` token) and are audited (`client.put`, `client.delete`) with their author.
- **Applying:** the API stores the entry, then asks the main loop to reload (the same path as `SIGHUP`, minus its own audit entry), and answers after the swap.
- **Names are resolved at read time** from the address (the query log stores addresses, not names; the old lookup by the client's index at query time mislabelled history after any client list change), so naming relabels history and live views at once.

**Consequences:** With clustering (M5), the managed table becomes change-log entries on the primary and replicates (CLU-003); GitOps mode will refuse these writes (`409 gitops_managed`). Other kinds (groups, records, routes; T3.12) reuse the same table and endpoints.

## ADR-041 — Importing zones: per-name local records, not a whole-zone authority (Accepted)
**Context:** The owner is moving the internal `sororlab.dev` zone from Technitium (split-horizon: the same domain is public in Route 53). T6.4 (Technitium importer) covers zones as "local names and routes". Technitium is authoritative for the whole zone (unknown names get NXDOMAIN); Wayline local records are per name (unknown names go upstream).

**Decision:** `wayline import zone FILE` converts RFC 1035 zone files (Technitium export, BIND, PowerDNS) into `[[record]]` TOML for the supported types (A, AAAA, CNAME, PTR, TXT, MX, SRV), skips SOA/NS at the apex, and lists everything else in a header report; the output is validated as config before it's written. Imported names behave as per-name local records, so unimported names under the zone fall through to the upstreams (the owner chose this: public-only hosts keep working from inside). A "this server owns the whole zone" mode (NXDOMAIN for unknown names) belongs to T3.12's zone-lite view.

**Consequences:** The rest of T6.4 (forwarders and conditional forwarders → upstreams and routes, block/allow lists, and a Technitium API source) remains open. Moving a zone: import, add the records while keeping the route to the old server (local records win over routes, so anything missed still resolves there), compare answers name by name, then remove the route.

## ADR-042 — Names on my network and forwarded domains through the API (Accepted)
**Context:** T3.12 (API-011, DNS-010, UPS-007) needs local names and conditional forwarding editable from the UI and the API, following ADR-040's managed entries.

**Decision:**
- **Two more managed kinds:** `record` (an owner name and the set of its records; a write replaces the set) and `forward` (a domain and its servers). A forward expands at merge time into upstreams `forward:<domain>#n` (a bare address means `udp://`), a `failover` upstream group `forward:<domain>`, and a route for the domain with a DNSSEC negative trust anchor (internal domains are usually unsigned). The names are reserved for this purpose.
- **Files win:** a name with any file `[[record]]`, or a domain any file route matches exactly, is read-only (409). Validation runs the whole merge (files + every API entry + this change) through config validation and the local-record value parser, so a bad value is a 422 with the field, before anything is stored.
- **Zone-lite, not zones:** the UI groups names by their parent domain and never asks for SOA or NS. Per-name answers fall through to upstreams for unknown names (ADR-041); a whole-zone authority mode stays deferred.
- **Endpoints:** `GET /records`, `PUT`/`DELETE /records/{name}`, `GET /forwards`, `PUT`/`DELETE /forwards/{domain}`, with the device endpoints' dry-run, `If-Match`, idempotency, operator role, and audit (`record.put`, `forward.delete`, ...). The write path is shared code.
- **Applying** reuses the reload path; a forward change rebuilds the upstream router (health state of unchanged upstreams is rebuilt too, as on any upstream change).

**Consequences:** The UI covers the common cases without the config file. Hosts files stay file-only. The MCP tools for these writes come with T6.6 / M7.

## ADR-043 — Anomaly engine v1: concrete detectors, thresholds, and persistence (Accepted)
**Context:** T3.13 implements OBS-013 under ADR-019 and `spec/06` §7.1, which fix the principles (deterministic, explainable, learn first, bounded, alert-only) but not the statistics, thresholds, or how state survives restarts.

**Decision:**
- **Statistics:** exponentially weighted mean and mean absolute deviation (MAD-style) per baseline, `f32`, plain IEEE arithmetic only (no `exp`/`ln`), FNV-1a hashing, ordered maps, event-time windows (an hour closes when an event from a later hour arrives). Findings are byte-identical across runs and architectures (a golden file checked on x86-64 and arm64 in CI).
- **Detectors and bars** (sensitivity `normal` = 6 × spread; `low` 8, `high` 4): rate spike per hour of day (≥ 300/h, ≥ 2× usual, > usual + k·spread; spread ≥ max(10, 25% of usual)); domain volume per tracked (device, eTLD+1) pair (≥ 200/h, ≥ 3× usual, pair tracked ≥ 24 h; spread ≥ max(5, 25%)); drift (≥ 20 new registrable domains a day, > usual + k·spread; day one isn't part of the baseline); beacon (≥ 10 gaps of 30 s–1 h with σ ≤ max(5% of the period, 2 s) for 4 consecutive hours, only when the pair wasn't periodic during learning, which keeps TTL-driven refreshes quiet). A rate spike that domain findings explain (≥ 50% of the excess) is reported only as those. Alerted windows don't update their baseline.
- **eTLD+1** is approximated without the Public Suffix List: the last two labels, or three under common second-level suffixes (`co.uk`, `com.au`, ...); reverse names are skipped.
- **Bounds:** 16 tracked pairs, 128 learned fingerprints, 24 hourly baselines per device (≤ 4 KiB, tested); 1024 devices by default, least recently seen evicted (counted).
- **Persistence:** the whole engine as JSON in `<data_dir>/anomaly.json`, written hourly and on shutdown (temp file + rename); `float_roundtrip` keeps reloads bit-exact. Unreadable state just restarts learning.
- **Surfaces:** `GET /api/v1/analytics/anomalies?since=`, the Anomalies page, `wayline_anomalies_total{kind}` with a chart alert (`WaylineDeviceAnomaly`, info), and later the `find_anomalies` MCP tool (T6.6). Off at privacy level 3.

**Deferred:** the TTL-violation flag (events don't carry answer TTLs yet), per-group sensitivity, mute/acknowledge, and the alert-rule engine's own destinations (OBS-010).

## ADR-044 — Cluster channel v1: identity files, reusable join tokens, and peer trust (Accepted)
**Context:** T5.1 implements CLU-001 under `spec/12` §3, which fixes the shape (Ed25519 CA, join token with CA fingerprint + URLs + secret, 90-day node certificates, mTLS over HTTP/2 with protobuf, persistent streams, replicas dial out) but not the token format, how peers name each other in TLS, where identity lives, or whether a token is single-use.

**Decision:**
- **Token:** `tt_join_` + base64url(JSON `{v, cluster_id, cluster_name, ca_fp, urls, secret, exp}`) (the spec's `vgl_join_` predates the rename). Tokens are **reusable until they expire**, because `spec/12` §3 has every Kubernetes pod join with one long-lived token from a Secret. The primary stores only SHA-256 hashes of token secrets (`tokens.json`) and compares them in constant time.
- **Join:** the joining node pins the CA by fingerprint against the chain the server sends (CA included), so the secret is never sent to a server outside the cluster. The primary picks the certificate's names itself, ignoring names in the CSR.
- **Peer names:** every node certificate carries `cluster.wayline.invalid` and `<node-id>.node.wayline.invalid` (plus its advertise hosts). Peers verify against the cluster CA and the shared name, so trust doesn't depend on the address a peer was dialed at (LAN IP, ingress, NAT). The peer's node ID comes from its certificate, and its Hello must match it. Node ID = the first 16 hex digits of SHA-256(public key).
- **Identity on disk:** `<data_dir>/cluster/{cluster.json, ca.crt, node.crt, node.key, ca.key (primary only), tokens.json}`, keys mode 0600, atomic writes. `wayline cluster init|join` write it, and the server reads it at startup (a restart joins the channel).
- **Wire:** 4-byte big-endian length + prost `Frame{Hello|Heartbeat}`, 1 MiB frame limit, `POST /cluster/v1/stream` with a streaming body in both directions, heartbeats every 5 s, peer down after 15 s, reconnect with full-jitter backoff (1 s doubling to 30 s). `POST /cluster/v1/join` is the only route served without a client certificate.
- **Port:** `[cluster] listen`, default `0.0.0.0:8443` per `spec/12`. That is the same port our docs use for DoH, so `wayline config check` warns about the clash rather than changing either default.
- **Dependencies:** `prost` is new (pure Rust; frames only, no codegen step); `rcgen` moves from dev-only to runtime for issuing certificates.

**Deferred:** certificate renewal at 2/3 of life and CA rotation (with T5.4 promotion, since only the CA holder can issue), eligible-to-eligible streams, and ephemeral Kubernetes members joining from a Secret at startup (T5.10). The cluster health page and per-peer lag (T5.9); heartbeats carry `qps`, which is still 0.

## ADR-045 — Sign-in across cluster nodes: replicated identities, per-node sessions and OIDC callbacks (Accepted)
**Context:** `spec/12` §6 says users, RBAC, and OIDC config are part of the replicated config, so sign-in works on every node even with the primary down. It doesn't say where sessions live, how one OIDC client serves several nodes reached at different URLs, or what happens to users that already exist on a node that joins (the owner's homelab node has its own users, and the Pi got its own admin before clustering).

**Decision:**
- **Replicated from the primary (with T5.2, writes forwarded by T5.7):** local users (Argon2id hashes, roles, TOTP secrets), API-token hashes and scopes, OIDC provider settings and group-to-role rules, and the session-revocation list. So a break-glass local admin works on every node, even when the identity provider is down.
- **Per node, never replicated (CLU-006 node-local keys):**
  - `auth.oidc.public_url`, because each node is reached at its own URL, and each one is registered as a redirect URI on the same OIDC client (`<public_url>/api/v1/auth/oidc/{id}/callback`);
  - the OIDC client secret file, because secrets stay in each node's own Secret or file and never cross the cluster channel.
- **Sessions are per node.** Signing in to a second node with SSO is a silent redirect (the provider already has a session). There is no shared session-signing key to protect or rotate. Sign-out and revocation replicate, so revoking a user ends their sessions everywhere within one sync.
  - If the owner later puts one hostname in front of several nodes without sticky sessions, cluster-signed session tokens (signed with the cluster key) are the follow-up; that's not needed for the hybrid Pi + k8s setup.
- **Join merges identities once:** on its first sync, a joining node offers its local users and tokens to the primary.
  - A user that doesn't exist on the primary is added.
  - A name that exists on both keeps the primary's record, and the joiner's copy is listed under Conflicts. Nothing is silently dropped.
  - After that, the primary is the only source.

**Consequences:** the owner registers one extra redirect URI in Authentik per node (for the Pi, e.g. `https://wayline-pi.sororlab.dev`, or its LAN address). The Pi's OIDC needs its own copy of the client secret.

**Implementation (T9.1, 2026-10-06):**
- Users, recovery codes, and tokens travel as one JSON blob (`identities.json`) named by the signed manifest. Replicas take it in one transaction, keyed by user name; rows carry an `origin`: `cluster` or `local`.
- Changed from the decision above, to keep the change small: replicas **refuse** identity changes (409, naming the primary's site) instead of forwarding them.
- Changed from the decision above: users only on a replica **stay local** instead of being offered to the primary once. They keep working on that node; to share one, make it on the primary.
- A name on both nodes takes the primary's record (logged), as decided.
- The OIDC provider settings already replicate with the shared configuration. The session-revocation list isn't needed: deleting or disabling a user on the primary removes or blocks them everywhere on the next sync, and with them their sessions.

## ADR-046 — Version management: one build identity, a signed release index, and update status everywhere (Accepted)
**Context:** owner request 2026-10-04: the user should always know which version they run, which versions exist, and whether they're on the latest, the same way on every architecture and install type. Today an edge binary reports only `wayline 0.1.0` (the Pi shows exactly that), so two different builds look identical, and nothing tells the user an update exists.

**Decision:**
- **One build identity, stamped by CI into every artifact from the same commit** (the amd64, arm64 and armv7 binaries and the multi-arch image):
  - **version:** the tag's semver for releases; `<next>-edge.<run>` for main builds, e.g. `0.1.0-edge.47`;
  - **commit:** short SHA;
  - **build date**, and **channel** (`stable` or `edge`);
  - **target:** e.g. `aarch64-unknown-linux-musl`;
  - **install type:** `native`, `container` or `helm`, from an environment variable the systemd unit, Dockerfile and chart set.
  `wayline --version` prints all of it on one line. A local dev build says `dev` and its commit, so it's never mistaken for a release.
- **Where it shows:**
  - the UI footer and an About/Updates panel under Settings;
  - `GET /api/v1/system/info` (`build {...}`);
  - the metric `wayline_build_info{version,commit,channel,target} 1`;
  - each node's Hello on the cluster channel, so the Cluster page lists every node's version and flags mixed versions (CLU-010: N/N-1 only, replicas upgrade first);
  - an MCP tool later.
- **Which versions exist:** every release publishes a signed `releases.json` next to `SHA256SUMS`, signed with the same minisign key. It lists the channel, version, date, commit, notes URL, assets per architecture with hashes, and the oldest version it can upgrade from. The `edge` index lists the latest main build. Clients trust only a verified index, never the GitHub API's unsigned listing.
- **Latest or not:** a node fetches its channel's index once a day (`[updates] check = true` by default; off for air-gapped or privacy-strict sites; through the normal HTTP client, never blocking DNS) and compares semver within its channel; edge compares by run number.
  - **Status:** `up to date`, `update available <version> (<date>)`, `newer than the index` (a dev build), or `unknown` (check off or failing; the last success time is shown).
  - The status is in the UI, in system info, and in `wayline_update_available 0|1`, with an optional info-level alert.
- **How to update, per install type:** the panel shows the right step. Native: `sudo wayline self-update --restart`. Compose: `docker compose pull && docker compose up -d`. Helm: the chart version and `helm upgrade`, or bumping it in GitOps values. A cluster gets the replicas-first order.
  - The UI never self-updates a node: replacing the binary needs root, and container installs are the orchestrator's job.
- **Architecture independence:** one index serves all architectures; a node picks its asset by target. Versions and commits are identical across architectures because CI builds them all from one commit in one workflow (already true of `image.yml`). The image tag and the binary version always match.

**Consequences:** small CI changes (stamp the version; generate and sign `releases.json`), a `[updates]` config section, and the API/UI/metric fields. `wayline self-update` switches from reading `SHA256SUMS` to reading the index (same signature check).

**Addendum (2026-10-05, T6.9 implemented):**
- **Stamping:** `crates/wayline/build.rs` reads `WAYLINE_BUILD_{VERSION,COMMIT,DATE,CHANNEL}`. CI computes them once per run and passes the same `--build-arg`s to every buildx call, so all three architectures (and the image) carry one identity, which `image.yml` checks in each binary. Edge is `<Cargo version>-edge.<run number>`, a tag is its semver, and a PR build is `-pr.<run>` on channel `dev`.
- **Install type:** the image sets `WAYLINE_INSTALL=container`, the chart `helm`, and the systemd unit `native`. Without it, the binary guesses from `/.dockerenv` or the Kubernetes environment.
- **Release index:** `deploy/release/index.py` writes `releases.json` (channel, version, commit, date, notes, and per-target asset names and hashes from `SHA256SUMS`). It's signed and verified in the release job next to `SHA256SUMS`.
- **Update check:** nodes fetch `releases/download/edge/releases.json` (edge) or `releases/latest/download/releases.json` (stable), plus `.minisig`, and verify with the built-in key. Edge builds compare by run number, and a release sorts after its edge builds. The first check is 60 s after start, then daily, retrying hourly after a failure.
- **Not yet:** `self-update` still reads `SHA256SUMS` (it works and is verified the same way). Moving it onto the index is a follow-up, as is an MCP tool for update status.


## ADR-047 — Config replication v1: whole-version manifests, shared vs node-local sections (Accepted)
**Context:** T5.2 implements CLU-003 under `spec/02` §5 and `spec/12` §4. Those describe a change log of semantic ops (JSON-Patch) that replicas replay, with a full snapshot as fallback. They don't say which settings are node-local before T5.5, how UI/API-made entries (ADR-040) replicate, or what a replica does with its own lists and config file.

**Decision:**
- **Whole versions, not ops (for now).** Each change produces a new manifest `(epoch, seq)` naming the complete shared configuration as one blob (canonical JSON, a few KB) and the filter snapshot's blobs. A replica converges to the newest manifest from any state, including after a long partition, with no log to replay or compact. BLAKE3 content addressing keeps transfers incremental: a config change ships one small blob, and a list change ships only the FST shards that changed.
  - **Measured:** p95 190 ms over a simulated 50 ms RTT (the AC is 5 s). On two local processes, a primary edit was answered by the replica 0.39 s later.
  - The per-change log (author, op, timestamp) with orphan detection is still needed for fencing and conflicts (T5.4); it will ride alongside, recording what each version changed.
- **Shared vs node-local:** node-local = `config_version`, `node`, `cluster`, `listen`, `api`, `auth`, `telemetry`, `cache` (a superset of CLU-006's list: sign-in stays local until ADR-045 replicates identities). Everything else is the primary's *effective* configuration: files plus UI/API entries (ADR-040), so devices named on the primary reach every node.
  - A setting the replica doesn't recognize (a newer primary) fails validation, and the replica keeps its last version rather than dropping it silently.
  - T5.5 adds the explicit `node.toml` allow-list and the startup error for overriding shared keys.
- **Signing:** manifests are signed with the cluster CA's Ed25519 key and verified against the CA certificate every node already has. `spec/12` mentions a separate signing key rotated with the CA; this reuses the CA key until CA rotation (T5.4) needs the split.
- **Replica behavior once synced:**
  - its effective configuration = its own node-local sections + the primary's shared ones;
  - its own list fetcher stops, and it installs the primary's snapshot as `snapshots/<version>`;
  - it refuses API config writes with 409 `conflict` naming the primary, until T5.7 forwards them;
  - it records the applied manifest in `cluster/applied.json` and serves it at cold start without contacting the primary (CLU-004).
  - Until its first sync, a new replica runs on its own configuration (DNS keeps filtering while it joins).
- **Primary:** checks twice a second for a changed shared configuration (by hash) or a new snapshot, and republishes with `seq + 1`, persisted in `cluster/published.json`. Peers get the current manifest when their stream connects, and every new one at once. Replicas report their applied `seq` in a heartbeat sent immediately after applying, so lag is visible without waiting for the 5 s tick.

**Consequences:** with the Pi as primary, the homelab node's GitOps values for shared sections stop applying once it syncs. The Pi's config file (or UI) becomes the place to change shared settings, until write forwarding (T5.7) and a GitOps primary option are settled with the owner.

## ADR-048 — Config authority: the cluster, not whichever node is primary, decides where configuration comes from (Accepted)
**Context:** owner question 2026-10-04: in a mixed cluster (a Kubernetes node managed by GitOps plus a Pi edited by hand), nothing stops the wrong node from becoming primary, by `cluster init` on it, a promotion during an outage (T5.4), or a quorum election. That node would then replicate its own file over the GitOps one: every node follows a config nobody committed, and the next GitOps sync fights it. Recency or availability must not decide what the source of truth is; the operator does, once.

**Decision:**
- **The cluster records its config authority** in its signed cluster state, set at `cluster init`. It is either:
  - `gitops`, which names the source (e.g. `homelab-charts:charts/argocd-apps/values.yaml#wayline`); or
  - `api`: the primary's file plus UI/API edits, as today.

  The authority can only be changed by an explicit, audited `wayline cluster set-authority` run on the current primary, which bumps the epoch.
- **Each node declares how its own configuration is managed** with `[cluster] config_source = "gitops" | "file"` (the Helm chart sets `gitops`), and reports it in its Hello. The Cluster page shows it next to every node.
- **Only matching nodes may be primary.**
  - Under `gitops` authority, only `gitops` nodes are eligible to publish configuration: `cluster init` on a non-GitOps node refuses `--config-authority gitops`, and elections and promotions skip ineligible nodes.
  - Under `api`, any eligible node may be primary.
- **Emergency primaries never change configuration.** If every authority-matching node is down, an operator may still promote another node (`wayline cluster promote --emergency`). It keeps nodes coordinated (leases, certificates, alerts) but publishes nothing new.
  - Every node keeps serving the last authoritative version, the API stays read-only, and the UI says so ("GitOps primary unreachable since …").
  - When an authority-matching node returns it takes over again automatically; the emergency primary had no writes, so nothing is orphaned.
- **Manifests carry their provenance:** the authority, the source, and, for GitOps, the revision (commit) the primary loaded. A replica rejects a manifest whose authority differs from the cluster's. The UI shows "configuration from homelab-charts @ <commit>" on every node.
- **GitOps write rules** (OPS-005) apply cluster-wide: under `gitops` authority, API config writes on any node return `409 gitops_managed`. Operational actions (pause blocking, flush cache, list refresh) still work. Node-local settings stay in each node's own file in both modes.
- **Mixed architectures are supported.** Every replicated blob is architecture-independent: the FSTs, list sets written as explicit little-endian, and JSON. The cluster's anomaly golden-file check already runs on amd64 and arm64. A cross-architecture snapshot test (compile on amd64, load and match on arm64 and armv7) joins CI with T5.11.

**Consequences:**
- A misconfigured or recovering node can't silently take over the configuration.
- The price is that with a GitOps authority, configuration is frozen (never lost or wrong) while no GitOps node is up. That is the right trade for a homelab where the k8s node is the one being changed.
- Implemented with T5.4 (elections and promotion) and T5.7 (writes); until then the owner's cluster uses the convention of the homelab node as primary, set up by hand.

**Amended 2026-10-08 (review 05-04; amendment Proposed):** the takeover promised above now works by hand: `promote` is allowed over a running primary only when it is the emergency primary of the version this node applied and this node would publish; its newer epoch fences the emergency primary, which had no writes. The Cluster page offers it on a Git-managed replica. The automatic takeover is still open (an owner question).

## ADR-049 — Git as the cluster's config source: the primary fetches, the cluster distributes (Accepted)
**Context:** owner idea 2026-10-04, building on ADR-048: let nodes that aren't in Kubernetes (the Pi) also take their configuration from the Git repository, an "external control plane" every node sources from. Two shapes were weighed:
1. **Every node pulls Git.** Rejected as the default:
   - nodes poll on their own schedules, so they run different commits for a while and "which config is live?" has no single answer;
   - every node needs repository credentials, outbound internet, and a Git client;
   - a GitHub outage or rate limit hits each node separately;
   - the DNS server has to resolve the forge's name to fetch its own config.
2. **Git is the authority; the cluster distributes.** Chosen.

**Decision:**
- **A `git` config source.** On the primary, `[cluster.config] source = "git"` with `repo` (HTTPS), `ref` (branch or tag), `path` (a Wayline TOML file holding the *shared* sections), an optional `credentials_file` (read-only deploy key or token, never in the repo), and `poll` (default 60 s; a push webhook endpoint can trigger a fetch early).
- **The primary fetches; the cluster distributes.**
  - The primary fetches the file at the ref's current commit, over HTTPS through the bootstrap resolvers (as list downloads do, UPS-009).
  - It validates the file merged with each node's local sections and publishes the result as the usual signed manifest (ADR-047), recording provenance: repo, path, commit SHA, commit author, and commit time.
  - Replicas follow over the cluster channel unchanged, so every node converges to the same commit, lag is visible, and nodes keep the last good version when GitHub or the link is down (CLU-004).
- **Any Git-capable node can be primary.** Under ADR-048, a `gitops` authority now names the repository rather than a kind of node. Any eligible node that has the source configured and can reach it may publish: the Pi becomes a valid primary for a GitOps cluster, which removes most of ADR-048's frozen-config case. A node configured without the source stays ineligible.
- **Guardrails:**
  - **Pinned source:** `repo`, `ref` and `path` are pinned in the signed cluster state; changing them is a `cluster set-authority` operation.
  - **Optional commit signatures:** `require_signed = true` with an allowed-signers file (SSH or GPG keys) accepts only commits signed by those keys. Without it, anyone who can push to the repository controls DNS on every node, which is already true for Argo-managed nodes; this makes it explicit and enforceable. The UI and docs recommend it.
  - **Validate before publish:** a commit that fails validation is never published; the cluster stays on the last good commit and raises an alert naming the commit and the error.
  - **History only moves forward:** a force-pushed or rewound ref is refused unless `allow_rewind = true` (rollbacks are new commits).
  - **Bounded fetch:** size limit, timeout, TLS with system roots, no submodules, no LFS.
  - **No secrets in the repository:** config refers to secret files (as `client_secret_file` already does).
  - **Audit:** every published commit is in the audit log with its SHA and author.
- **Direct-pull fallback (off by default):** `[cluster.config] direct_fallback = true` lets a replica cut off from every primary for longer than `fallback_after` (default 1 h) fetch the same pinned source itself, with the same signature and validation rules. It applies the result locally only, and drops it when the cluster channel returns.
- **Repository layout:** the shared configuration lives in a plain file (e.g. `wayline/shared.toml`) instead of TOML embedded in Argo values. The k8s chart reads the same file (an Argo multi-source app, or the chart's `configFiles`), so one artifact feeds both the primary's Git source and Kubernetes. Each node's own settings stay in its local config or Helm values.
- **Writes:** under a Git source the API is read-only for shared configuration (`409 gitops_managed`, OPS-005). The UI offers "propose this change" as a patch or a link to the file on GitHub, never a direct commit (writing to the repository is out of scope for v1).

**Consequences:**
- Config changes for the whole cluster are Git commits, reviewed and versioned like the rest of the homelab.
- The cluster runs one fetcher, and every node shows which commit it serves.
- New: a small Git-over-HTTPS fetch (no Git binary), signature verification (SSH signatures via the existing crypto, GPG optional), and a webhook endpoint.
- Builds on T5.2 (replication) and T5.4 (authority and elections); it is T5.12.

**Implementation notes (T5.12, 2026-10-05):**
- **Configuration:** the settings are `[cluster.git]` (`repo`, `ref`, `path`, `credentials_file`, `poll_secs`, `require_signed`, `allowed_signers_file`, `allow_rewind`, `max_bytes`, `webhook_secret_file`), node-local, rather than `[cluster.config] source = "git"`.
- **Authority:**
  - A Git source makes the published authority `gitops`, so the existing `409 gitops_managed` and promotion rules apply.
  - A node with `[cluster.git]` counts as Git-managed (`config_source` reported as `gitops`).
- **Pinning:**
  - The manifest carries `source` (repo, ref, path, commit, author, time, subject, signer), and replicas store the pin.
  - A promoted node whose `[cluster.git]` differs refuses to fetch and says so; changing the source means changing it on the primary.
- **Transport:**
  - `wayline-git` speaks protocol v2 over smart HTTP: `ls-refs`, a commits-only fetch for the history check, a blob-less fetch for the tree, then the one blob. It handles packfiles with deltas, with `miniz_oxide` the only new dependency.
  - Plain `http://` is accepted only on loopback, for tests.
  - Verified against github.com and against real `git upload-pack` in tests.
- **First start:** before the first good commit, a Git primary publishes nothing, so a fresh primary never pushes an empty configuration. It serves the last version it applied.
- **Alerts:** `WaylineGitCommitRefused` and `WaylineGitSourceFailing`. Metrics: `wayline_cluster_git_*` and `wayline_cluster_config_commit`.
- **Deferred:**
  - the direct-pull fallback;
  - GPG signatures (SSH signatures only);
  - the UI's "propose this change";
  - the Helm chart reading the same `shared.toml` (use an Argo multi-source app meanwhile).

## ADR-050 — Network groups: groups match subnets, and groups are an analytics dimension (Accepted)
**Context:** owner request 2026-10-05: categorize devices by VLAN (Management 192.168.1.0/24, IOT .2, AUX .3, LAB .5, SONOS .6, Surveillance .7, Trust .10) and see, per category, what traffic each kind of device makes.
- **Today:** a subnet can only be matched by a `[[client]]` entry (`match = ["192.168.2.0/24"]`). That entry also *names* every device in it, so the query log would show "IOT" instead of each device.
- **Groups:** they carry filtering (their lists, block mode), but they're not a first-class dimension in analytics. Per-group data exists internally (time series and blocked counters) without a UI or API around it.

**Decision:**
- **`[[group]] networks`:** a group lists the IPs and CIDRs whose devices belong to it, e.g. `networks = ["192.168.2.0/24"]`. A device gets the group of the most specific matching network.
  - An explicit `[[client]]` entry with `groups` still wins.
  - A `[[client]]` entry *without* `groups` keeps its network's group: naming a device no longer moves it to `default`.
  - Networks must not overlap at the same prefix length (validation error naming both groups).
  - Groups without `lists` keep using every list, so grouping for visibility never changes filtering unless the owner says so.
- **Groups as a dimension everywhere:**
  - the dashboard gets a "Traffic by group" chart and a group filter for every widget (top domains, top blocked, top clients, latency);
  - the query log gets a group filter and a colored group chip per row;
  - the Groups page shows each group's networks, active devices, queries, block rate, and top domains and blocked names;
  - anomaly findings name the group;
  - the API gets `group=` on stats, top, and query endpoints;
  - each group has a color, used consistently in charts and chips;
  - metrics: `wayline_group_queries_total{group,status}` (bounded: groups are capped at 64), next to the existing `wayline_blocked_total{group,list}`.
- **Replication:** groups and networks are shared configuration (ADR-047), so every cluster node attributes devices the same way.
- **Later:** importing VLANs from a router (UniFi networks, OPNsense interfaces) into groups, with the router integrations (M8). The owner's UniFi connector makes this a natural follow-up.

**Consequences:** "which kinds of devices talk to what" becomes one click (e.g. IOT: 38% of queries, 21% blocked, top: amazon devices and Roku telemetry). Per-device names keep working inside each group. The owner's setup needs seven `[[group]]` entries in homelab-charts and nothing else.

## ADR-051 — Manual failover v1: roles and epochs, key sharing with eligible nodes, fencing, orphaned versions (Accepted)
**Context:** T5.4 implements CLU-005 under `spec/12` §5 and ADR-048. The owner's topology is two eligible nodes and no witness, so the `manual` mode comes first: T5.4 is split into **T5.4a** (manual promotion, fencing, conflicts, config authority) and **T5.4b** (witness and quorum election with leases, plus the `wayline-sim` partition checker). T5.1–T5.2 tied "primary" to "holds the CA key", which makes promotion impossible.

**Decision:**
- **Role is explicit:**
  - `cluster.json` gains `role` (`primary` or `replica`) and the `epoch` the role belongs to.
  - A node publishes only while it's `primary` in the highest epoch it has seen.
  - Every Hello, heartbeat and manifest carries the sender's epoch.
- **Signed member registry:** each manifest carries the node registry (ID, site, eligible, advertise URLs), signed with everything else. The primary records nodes as they join (`nodes.json`). Every node then knows every eligible node and its URLs, so replicas can find a new primary without a new token.
- **Eligible nodes hold the signing key** (`spec/12` §4).
  - The primary sends the CA key over the mTLS stream to peers that the registry marks eligible and that are connected with a certificate for that node ID.
  - It's stored owner-only like the primary's.
  - Non-eligible nodes (Kubernetes resolver pods, CLU-009) never receive it.
  - A promoted node can then sign manifests and issue certificates. Compromising an eligible node compromises the cluster, which is the same trust the spec gives eligible nodes. Rotation comes with the CA rotation in T5.4b.
- **Who dials whom:**
  - Replicas dial the current primary: the highest-epoch node known as primary first, then the other eligible URLs.
  - Eligible nodes also keep a stream to every other eligible node, so a returning old primary learns about a newer epoch right away.
- **Manual promotion:**
  - **How:** `wayline cluster promote` on an eligible node, or the Cluster page's "Promote this node" (admin; T5.7 adds TOTP confirmation).
  - **What it does:** sets `epoch = max seen + 1` and `role = primary`, then starts publishing at once without a restart. The first manifest of the new epoch records its **base**: the `(epoch, seq)` it had applied.
  - **Refused when:**
    - the node isn't eligible;
    - it lacks the key;
    - it's not authority-matching under ADR-048: a `gitops` cluster needs `config_source = "gitops"` on the node, unless `--emergency`.
  - **Emergency primaries** coordinate but publish no new configuration: every node keeps the last authoritative version.
- **Fencing:** a node that sees a higher epoch (in a Hello, heartbeat or manifest) stops publishing and becomes a replica of that epoch's primary at once. Snapshots and manifests from a lower epoch than a replica's applied one are rejected.
- **Orphaned versions** (`spec/12` §5 rule 3):
  - When a fenced old primary had published versions in its epoch after the new primary's base, it keeps the last one under `cluster/conflicts/` (manifest, config blob, and the changed paths compared with the new primary's version).
  - It shows them on the Cluster page under **Conflicts**, and in `GET /api/v1/cluster`. They are never applied silently.
  - Re-applying a conflict on the current primary arrives with write forwarding (T5.7); until then the page shows what changed, and the owner re-makes the change on the primary.
- **Config authority (ADR-048):**
  - `cluster init --config-authority gitops|api` is recorded in the signed registry (default `api`).
  - `[cluster] config_source = "gitops" | "file"` is node-local (the Helm chart sets `gitops`), reported in Hello, and shown per node on the Cluster page.
  - Under `gitops` authority, API config writes return `409 gitops_managed` on every node.

**Consequences:**
- With the owner's homelab node as the GitOps primary, the Pi becomes an *emergency* primary candidate: if k8s is down for long, promoting the Pi keeps the cluster coordinated while configuration stays frozen. ADR-049 (Git source) later makes the Pi a full candidate.
- Existing clusters migrate in place: the CA holder becomes `role = primary` at epoch 1, and eligible replicas receive the key on their next connection.

**Amended 2026-10-08 (review 05-01, 05-02; amendment Proposed):** standing is the primary's decision, not the member's. A join with the bootstrap secret (ADR-058) is always an ephemeral member, never eligible or a witness, so the key share never reaches a resolver pod; a Hello can't raise a known member's eligibility (a member the registry doesn't know is still taken at its word once). Fencing by epoch (Hello, heartbeat, and the election's view of the highest epoch) counts only voters in the signed registry, so a member that can't vote can't make the primary step down with an unsigned frame. A stricter follow-up would fence only on a verified, signed manifest.

## ADR-052 — Node-local overrides: node-only records, and warn (not refuse) on shared settings in a replica's file (Accepted)
**Context:** T5.5 (CLU-006). `spec/12` §4 says a node's own overrides allow listen addresses, cache size, query-log retention, worker count, site, and local-only records, and that overriding anything else is "rejected at startup with a clear error". ADR-047 already makes the node-local sections (`node`, `cluster`, `listen`, `api`, `auth`, `telemetry`, `cache`) stay with each node, and replaces everything else with the primary's.

**Decision:**
- **Node-only records:** `[[record]] node_only = true` keeps a record on the node whose file has it. A primary leaves it out of the shared configuration, and a replica keeps its own node-only records next to the cluster's.
- **Shared settings in a replica's file are ignored and reported, not refused.**
  - At every load the replica logs a warning naming the sections.
  - The Cluster page gains a failing `node_settings` check with the fix (remove them, or mark node-only records).
  - The spec's "reject at startup" would make a node's upgrade, or a cluster join, refuse to start over settings that have no effect. DNS would stop over a cosmetic problem, against rule 5 and CLU-004. The owner's Pi is exactly this case: its file predates joining.
- No separate `node.toml` file is needed: a node's own config file plays that role, and the node-local sections are already defined by ADR-047.

**Consequences:** the owner's Pi shows a failing `node_settings` check until its file is trimmed to node-local settings. Promoting to the spec's strict refusal stays possible later, as an opt-in `[cluster] strict_overrides = true`.

## ADR-053 — Federated reads v1: what's exact, what's approximate, and which scopes exist (Accepted)
**Context:** T5.6 (CLU-002, OBS-012). `spec/12` §6 says analytics reads fan out to the peers in `scope` and merge, with HDR histograms merged exactly, query logs k-way merged with per-node cursors, a 2 s per-peer timeout, and `missing_nodes`. It names the scopes `node:<id>`, `site:<name>` and `cluster`.

**Decision:**
- **Transport:** reads are RPCs over the existing cluster streams (frame types `RpcRequest`/`RpcResponse`, kind `api.read`, JSON body). No new port, connection, or certificate. Peers are asked concurrently with a 2 s deadline. A peer without a stream is reported missing at once.
- **Merges:**
  - counters sum per bucket, across every breakdown;
  - top lists add counts and error bounds per key (the true count stays within `[count − errorBound, count]`);
  - query-log pages interleave newest first, with a cursor (`fed:` + base64url JSON) that holds each node's "before" time, or nothing once that node has run out.
- **Latency is approximate in v1.** Each node sends its percentiles, and they are weighted by query count; the maximum is exact. Shipping histograms for an exact merge needs a serialized HDR format on the wire. It's deferred until a dashboard needs exact cluster-wide tails.
- **Scopes:** `cluster` (the default) and `node:local`. `node:<id>` and `site:<name>` still answer `400 unsupported_scope`. The live tail, configuration reads, and Explain stay local.
- **Edge cases (accepted):**
  - Rows that share the exact microsecond with a page's last row from the same node may be skipped on the next page.
  - A node that joins while someone is paging appears only from the next fresh search.
  - `missingNodes` reports the latest federated read on the node; concurrent reads may each see the other's list.
- **Failure:** a peer error, timeout, or undecodable answer drops that node from the result and names it in `missingNodes`. If this node's own query log is off, but peers answered, their rows are returned and this node is listed as missing. DNS answering is never involved (CLU-004).

**Consequences:** any node's UI is a full management view for reads. Exact cluster-wide latency, named-node/site scopes and a federated live tail are follow-ups.

## ADR-054 — Write forwarding v1: the entry node vouches for the user over mTLS (Accepted)
**Context:** T5.7 (CLU-002). `spec/12` §6 says a write on any node is forwarded to the primary with the user's identity, "signed by the receiving node", so the audit log shows both the user and the entry node. Users aren't replicated yet (ADR-045 is still to come), so a user exists only on the node they signed in to.

**Decision:**
- **What's forwarded:** the configuration writes the API offers (devices, local names, forwarded domains), including dry runs. They go to the primary as the RPC `api.write` over the existing cluster stream, with a 10 s deadline.
- **Who vouches:**
  - The entry node authenticates and authorizes the user with its own users and roles, exactly as for a local write.
  - The primary trusts the entry node's claim because the stream is mutually authenticated with the cluster CA: the peer ID comes from the certificate, never from the request.
  - No extra signature is added: the mTLS channel already proves which node sent it, and a member node is trusted to replicate configuration anyway.
- **What's recorded:**
  - The primary stores the entry as made by `<user> via <site>` and audits it with actor kind `cluster` and `remote = node <id>`.
  - The entry node audits it under the user's name, with the primary's answer.
- **Versions:** a replica reports the primary's configuration version (ETag; 1 s deadline, falling back to its own), so `If-Match` works through any node. The primary's answer, including its error code (409, 404, 400), is returned unchanged.
- **Unreachable primary:** the write is refused with 503 and a hint. It is never queued: a queued write could apply long after the user saw it fail.
- **Not forwarded:** under a GitOps authority, writes are refused on every node (409 `gitops_managed`, ADR-048). Promotion and the node's own users, tokens and sessions stay local until ADR-045 replicates identities.

**Consequences:** the owner can manage the cluster from the Pi's UI as well as the homelab node's, as long as both are on the API authority. Today's cluster is GitOps-managed, so there it stays read-only, by design.

**Amended 2026-10-08 (review 05-03; amendment Proposed):** "a member node is trusted to replicate configuration anyway" no longer covers every member since ADR-058. Forwarded writes and the reads that change the answering node (pause, resume, cache flush) are refused from members the registry marks ephemeral: they serve no UI, so no user's change arrives through them.

## ADR-055 — Query-log ship mode v1: closed segment files, delivered once, searched where they land (Accepted)
**Context:** T5.8 (CLU-007). `spec/12` §7 describes `ship` mode: raw events are streamed to a target in batches of columnar blocks, spilled to a 64 MiB buffer when the target is unreachable, and replayed; rollups are shipped as per-minute aggregates; `both` mode does both; receivers keep per-source-node segments.

**Decision:**
- **Unit of shipping: whole closed segment parts, not blocks.**
  - In ship mode the writer closes a part at least every `[telemetry.ship] interval_secs` (default 300 s).
  - The shipper sends each closed part (every part except the newest) to the target in 512 KiB chunks over the cluster channel (RPC `qlog.put`).
  - The receiver checks the whole file's BLAKE3, then files it unchanged under `qlog-nodes/<sender-id>/`. Nothing is re-encoded, and the sender's footer and bloom filters stay valid.
  - Only after the receiver confirms does the sender delete its copy. A lost confirmation means the file is sent again and overwritten, never duplicated.
- **Buffer:** the local log is the store-and-forward buffer, bounded by `buffer_bytes` (default 64 MiB) via the existing retention, which drops the oldest file first. No separate in-memory spill: a RAM disk under `data_dir` gives the memory variant without new code.
- **Exactly one copy:** a row is either in the sender's buffer or on the receiver. The receiver's search includes shipped logs, labelled by node, and federated reads reach the sender's unshipped rows, so a cluster-wide search sees each row once.
- **Target:** `[telemetry.ship] to` (a node ID or site), defaulting to the primary. A primary in ship mode with no other target keeps its log (logged once).
- **Deferred:**
  - **Rollup shipping.** Per-minute counts stay on each node: they're small, the dashboard already federates them, and shipping them only matters for ephemeral pods (T5.10). *Done in T9.3:* ship-mode nodes send their last 30 minutes of minutes every `interval_secs` (≤ 60 s); the target keeps them per node for 7 days (`shipped_minute`), and the cluster view adds only those of nodes that didn't answer live, so nothing counts twice.
  - **`both` mode.** It would need dedup between a live sender and its shipped copy. Not needed for the hybrid Pi + k8s setup.
- **Safety:**
  - Receivers accept only from cluster members (mTLS), only hex node IDs become paths, and segments over 256 MiB are refused.
  - Shipping is a background task, and receiving runs on blocking threads, so DNS is never involved (CLU-004).
  - The peer RPC handler is now installed whether or not the node runs the API, so a node without an API can still receive logs and answer federated reads.

**Consequences:** the owner's Pi can set `mode = "ship"` to move its query log to the homelab node's volume. Rows then appear with up to `interval_secs` of delay in the homelab node's own search; cluster-wide search shows them at once.

## ADR-056 — Automatic failover v1: one vote per epoch, voter-granted leases, pre-vote, a vote-only witness (Accepted)
**Context:** T5.4b (CLU-005). `spec/12` §5 has `witness` and `quorum` modes: a candidate needs a majority of eligible nodes plus witness for `epoch + 1`, and promotes only after the old primary's lease (15 s, renewed every 5 s) has expired; "a primary accepts writes only while it holds a valid lease". The AC is a simulator: 10k randomized partition schedules, never two writers in one epoch, orphaned writes always surfaced.

**Decision:**
- **One protocol for both modes** (`wayline_cluster::election`, pure, no I/O):
  - Voters are the eligible nodes plus witnesses, from the signed registry.
  - A voter grants each epoch once (persisted, fsync, before answering). It refuses a newer epoch while the lease it granted to another node runs (15 s on its own clock), and refuses candidates whose applied version is behind its own.
  - The primary renews with every voter every 5 s. It treats its lease as ending 15 s − 2 s after it *sent* the round a majority granted, so it stops publishing before any voter of that majority can elect someone else, for clock rates within ±1 %.
  - **Pre-vote:** a node first asks whether it *would* win. A node cut off from the cluster never inflates epochs, and never deposes a healthy primary when the partition heals.
  - `witness` and `quorum` are the same thing with different voters, so the mode is just `manual` or `auto`.
- **Mode:**
  - `wayline cluster set-failover auto|manual` on the primary. It's carried in the signed manifest, like the authority.
  - `auto` runs elections only with three or more voters, this node one of them; otherwise it behaves as `manual`, and the Cluster page's `failover` check says why.
  - Manual `promote` is refused while elections run, because it would bypass the votes.
- **Witness:**
  - `wayline cluster join <token> --witness --advertise <url>`, then `wayline cluster witness`.
  - It runs only the cluster channel and the vote handler: no DNS, lists, API or pipeline. It learns the registry and mode from verified manifests.
  - It never becomes primary and never receives the CA key.
- **Transport:**
  - Votes are the `elect.ask` RPC on cluster streams. The candidate is bound to the stream's certificate: a node can only ask for itself.
  - Voters keep a full mesh in `auto` mode: of each pair, the lower node ID dials.
- **Gating:**
  - `Cluster::may_publish()` is false for a primary without a valid lease. The publish loop waits, and API writes get 503 with a hint.
  - A primary starting in `auto` mode begins with publishing paused until its first renewal.
  - A restarted primary resumes its epoch if its own ballot is for itself; otherwise it takes part in a normal election.
  - Only nodes holding the CA key stand as candidates.
- **Under a `gitops` authority,** an elected node that isn't Git-managed becomes an emergency primary (ADR-048).

**Verification:**
- `tests/sim.rs` covers 2 + witness, 3, and 4 + witness voter sets under random asymmetric partitions, 0–15 % loss, heavy-tailed delays to 3 s, crashes with persisted ballots and histories, and ±1 % clock drift.
- It checks:
  - one primary per epoch;
  - never two writable primaries at the same real instant;
  - every write kept, or reported as orphaned;
  - a primary within 60 s of healing.
- Results at 10,000 schedules (release, in CI): 43,744 elections, 1.49 M writes, 176,933 orphaned and reported, worst recovery 24.75 s.
- It's mutation-checked: removing the lease check, or timing the lease from the reply instead of the request, is caught.
- `deploy/cluster/failover-e2e.sh` (real processes, CI): kill the primary, and the replica is elected in about 14 s with 100 % of DNS queries answered; the old primary returns and follows.

**Deferred:** CA rotation, the other part of T5.4b's title, is now T5.4c. Clocks are assumed not to jump by more than the margin; NTP slews rather than steps in normal operation.

**Amended 2026-10-08 (review 05-05; amendment Proposed):** the clock assumption above didn't hold for the hosts this runs on. A Raspberry Pi has no RTC: it starts on the time it shut down with, and NTP *steps* it, by minutes or hours, once DNS works. With leases as wall-clock times, a forward step made every lease a voter had granted look expired at once. So:
- Leases are timed on the **election clock** (`wayline_cluster::clock`): `CLOCK_BOOTTIME` on Linux (read through `rustix`, no `unsafe`), which never steps and counts time spent suspended; `Instant` elsewhere. Nothing on the wire changes: `Ask` and `Reply` carry no times.
- A ballot records which process's clock its lease is on (`clock`). A ballot from another process (a restart) or from an older build (wall clock, `clock = 0`) is taken as granting a full lease from now (`Ballot::adopt`), and stored that way at once so later reads don't extend it again. That is never shorter than promised, and costs at most 15 s of extra waiting after a voter restarts.
- The simulator restarts nodes on a new, unrelated clock (anywhere from far behind to far ahead) and adopts their ballots the same way. Mutation-checked: forgetting the lease on adoption is caught ("two writers") within 2,000 schedules.

**Consequences:** the owner's Pi + homelab cluster stays `manual` until a witness exists. A witness on any third device (for example the NAS) makes failover automatic, with the Pi as an emergency primary while the configuration authority is GitOps.

## ADR-057 — Node certificate renewal over the cluster channel, same key (Accepted)
**Context:** T5.4c (CLU-001). Node certificates last 90 days (ADR-044), and nothing renewed them, so a cluster would lose its links about 90 days after its nodes joined. The owner's cluster joined on 2026-10-04. `spec/12` §3 says certificates renew automatically; the CA rotation half of T5.4c is rarer, because the CA lasts 10 years.

**Decision:**
- **When:** each node checks every 6 hours (first one minute after start) and renews when fewer than 30 days remain, so two thirds of the lifetime has been used. It retries every 10 minutes on failure.
- **Same key:** the node sends a CSR for its existing key, so its node ID (derived from the key) never changes.
- **Who signs:**
  - A node holding the cluster key (the primary, eligible nodes) signs its own.
  - Others ask the primary with the `cert.renew` RPC on their stream.
  - The primary signs only when the CSR's key belongs to the peer the stream's certificate names. It takes the certificate's names (advertise hosts) from the signed registry, never from the request.
- **Checks before use:** the new certificate must name this node and verify against the cluster CA (Ed25519). It's written atomically.
- **Switch-over:** a certificate generation counter makes the dialer and the listener rebuild their TLS settings for the next connection. Open streams keep their session, since certificates are checked at handshake only.
- **CA rotation** (new CA, cross-signing, key re-share) stays in T5.4c, still open.

**Consequences:** clusters keep their links indefinitely while a CA holder is reachable at least once every 30 days. A witness or replica cut off from every CA holder for 90 days loses its certificate and must rejoin with a token.

## ADR-058 — Kubernetes resolver pods: a shared bootstrap secret with proof of possession, ephemeral members, sync-gated readiness (Accepted)
**Context:** T5.10 (CLU-009). `spec/12` §2 says resolver pods join with a long-lived token from a Secret, get a fresh identity per start, expire after `ephemeral_ttl` (10 min) without heartbeats, and display under their site. A join token pins the CA fingerprint, which only exists after the controller creates the cluster. So a chart can't put a token in a Secret without the controller writing to the Kubernetes API, which needs RBAC and a client library.

**Decision:**
- **Bootstrap secret instead of a pre-made token:**
  - The chart generates a random secret in a Secret (kept with `lookup` and `resource-policy: keep`, or the user's own via `existingSecret`), mounted in every pod.
  - The controller accepts it like a join token that never expires: `[cluster] bootstrap_secret_file`, re-read at every join, so rotations apply without a restart.
- **Proof of possession instead of trust on first use:**
  - A pod with `join_url` first calls `POST /cluster/v1/ca` with a fresh nonce.
  - It trusts the returned CA only if the server answers HMAC-SHA256(secret, nonce : CA fingerprint), proving it holds the same secret.
  - It then pins that CA and joins exactly as with a token.
  - A man in the middle without the secret can't pass this.
- **First start creates or joins:**
  - `[cluster.init]` (advertise URLs, authority) creates the cluster on the controller's first start, the same as `wayline cluster init`.
  - `join_url` joins on a pod's first start, retrying for 2 minutes. An ephemeral pod that can't join exits, so Kubernetes retries it (CrashLoopBackOff while the controller starts).
- **Ephemeral members:**
  - `[cluster] ephemeral = true` joins as ephemeral: never eligible, never a voter, no CA key.
  - The registry records `ephemeral`. The primary drops ephemeral members not connected and not heard from for `ephemeral_ttl_secs`, checked every minute. A pod that never connected is measured from when it joined, or from the controller's start.
  - The Cluster page groups them by site with counts (up, ready, q/s, behind).
- **Readiness:** an ephemeral node is ready only once it has applied the cluster's configuration. A new pod never serves an unfiltered answer, and the Service routes to it only after sync.
- **Helm `mode: scaled`:**
  - The allInOne StatefulSet becomes the controller and keeps its labels, so switching modes needs no reinstall.
  - Adds a resolver Deployment (`emptyDir` data, ship-mode query log, `maxUnavailable: 0`), a `-cluster` Service for the cluster port, the join Secret, and a NetworkPolicy rule for the cluster port.
  - The DNS Service selects every pod; the API and metrics Services select the controller.
  - `hostNetwork` with `scaled` is refused, since pods would compete for port 53; that's `daemonSet`, later.
- **Found on the way:** a replica's follower ignored a manifest that arrived before it subscribed, and waited for the primary's next change. It now processes the current one at start.

**Consequences:**
- `deploy/helm/scaled-e2e.sh` (CI, this build's binary on kind) proves the controller and two pods join and sync, a pod answers DNS, an outside node joins through the cluster port, and a deleted pod is replaced and expires.
- A pod restart is a new member, by design. A registry of long-gone pods is cleaned within `ttl + 1 min`.

**Amended 2026-10-08 (review 05-01, 05-06; amendment Proposed):** what makes a pod untrusted is now enforced by the primary: a join with the bootstrap secret is ephemeral whatever it asks for. The primary's `POST /cluster/v1/ca` proof answers anyone, so a weak secret could be brute-forced offline from collected proofs: a secret shorter than 32 bytes is warned about at startup (not refused, so existing deployments keep joining), and the docs ask for 32 random bytes or more. The chart generates 48 characters.

## ADR-059 — Version compatibility v1: a protocol window, a schema stamp, and refusal over guessing (Accepted)
**Context:** T5.11 (CLU-010). `spec/12` §9 says RPC carries a protocol version and manifests a schema version; nodes accept N and N−1; the primary refuses to emit features the oldest connected node doesn't support, and warns. Until now, peers needed the exact same protocol, and manifests carried no schema. The shared configuration is parsed strictly (`deny_unknown_fields`), so an older replica would reject a newer primary's new settings.

**Decision:**
- **Protocol window:** a stream is accepted when the peers' protocols differ by at most one. Frames are protobuf, and fields are only ever added, so unknown fields are ignored. `PROTOCOL` is raised only when a message changes meaning.
- **Schema stamp:** manifests carry `schema`, the configuration schema the primary writes (now 1; 0 means from before stamping). It's raised when the shared configuration gains settings an older build would reject.
- **No down-converting:** the primary does not try to strip settings an older replica wouldn't know. It publishes what it has.
  - A replica that can't read it keeps serving its last version, so DNS is unaffected.
  - The replica records a sync error naming both schemas and saying to upgrade.
  - Per-field feature gating is deferred: the documented upgrade order (replicas first) makes it rarely matter, and guessing which settings are safe to drop could silently change filtering.
- **Visibility:** each node's protocol is on the Cluster page, and a `versions` check fails while versions or protocols are mixed, with the upgrade order as the fix. Build versions become fully distinguishable with T6.9's stamped build identity; today edge builds all say 0.1.0.

**Verification:** `deploy/cluster/upgrade-e2e.sh` (CI) runs the published `edge` binary as N−1 against this build:
- both nodes on N−1;
- the replica on N following the N−1 primary;
- the primary on N;
- the replica back on N−1 following the N primary.

An edit reaches the replica at every stage, and a client with both servers configured gets an answer to every query.

**Addendum (2026-10-05):** the shared configuration leaves out top-level sections that are at their defaults, and a replica reads a missing section as the default. Without this, adding any new section (DNSSEC, ADR-060) broke N−1 replicas even when no one used it: CI's upgrade test caught it. A new setting now reaches an older replica only once someone actually sets it. That is the case the "no down-converting" rule is for.

## ADR-060 — DNSSEC validation v1: hickory's validator over our upstream groups, off by default (Accepted)
**Context:** T6.1 (DNS-011). `spec/03` §5 asks for:
- modes `off`, `validate` (the default once stable) and `validate_permissive`;
- DO=1 upstream, validation from the root trust anchor, and CD=1 clients getting unvalidated data;
- AD only when validated and the client asked;
- bogus answers as SERVFAIL with EDE 6;
- negative trust anchors;
- `hickory-proto`'s verification primitives behind a `Validator`.

In hickory 0.26 the chain-of-trust logic (`DnssecDnsHandle`, with NSEC/NSEC3 denial proofs, wildcard checks, NSEC3 iteration limits and a validation cache) lives in `hickory-net`. The primitives in `hickory-proto` alone would mean writing that ourselves.

**Decision:**
- **Use `hickory-net`'s `DnssecDnsHandle`** (`dnssec-ring`, `tokio`; it adds no TLS or HTTP stacks). It wraps a `DnsHandle` we implement over one of our upstream groups.
  - The question, and every DNSKEY and DS lookup the proof needs, go to the same upstreams with DO=1 and CD=1 (we check, so the upstream mustn't drop what it thinks is bogus).
  - There's one handle per group, so its validation cache lasts across queries.
  - It's wrapped as `wayline_upstream::dnssec::Validator`.
- **Verdict:** the weakest proof among the answer records, or among the authority records for NXDOMAIN and NODATA. Errors from the validator other than upstream failures count as bogus.
- **Serving:**
  - Secure gets AD for clients that asked; insecure and indeterminate get no AD.
  - Bogus becomes SERVFAIL with EDE 6, never a stale answer, and is never cached; in permissive mode it's served and counted.
  - RRSIG, NSEC and NSEC3 records are stripped for clients without DO.
  - Validation runs on cache misses only, and validated answers are cached with their AD bit. The cache key already separates DO and CD.
- **Negative trust anchors:** `[dnssec] negative_trust_anchors` plus every route with `dnssec_nta`.
- **Mode names and default:** `off`, `validate`, `permissive` (spec's `validate_permissive`). The default stays `off` until it has run on the owner's nodes for a while; then a follow-up makes `validate` the default.
- **Timing:** a cold chain (root, TLD and zone keys) takes several sequential lookups. Validation gets three times the query budget, so a slow first lookup still lands in the cache even if that client gave up.
- **Found on the way (all queries):** a truncated UDP answer's TCP retry shared the adaptive per-attempt timeout calibrated on small answers (about 3× average round trip), so large answers (DNSKEY sets with signatures, long TXT) timed out. The TCP retry now gets the configured timeout of its own.

**Verification:** unit tests for verdicts, NTA coverage and stripping. `deploy/dnssec-e2e.sh` (CI, real DNS tree, forwarding to 1.1.1.1 and 9.9.9.10) checks:
- ietf.org and cloudflare.com are secure with AD;
- google.com is insecure without AD;
- dnssec-failed.org is SERVFAIL with EDE 6, and answered with CD;
- signed NXDOMAIN and NODATA validate;
- verdicts are counted.

**Deferred:**
- RFC 5011 trust-anchor updates (the built-in root keys cover KSK-2017 and KSK-2024);
- aggressive NSEC caching (RFC 8198, with recursion);
- per-reason EDE codes (7, 9, 10, 12) instead of 6;
- the `dnssec` field in query events and the Settings UI.

## ADR-061 — Pi-hole import v1: a reviewed starting configuration, faithful group semantics (Accepted)
**Context:** T6.3 (API-007; `spec/08` §8) asks for an importer of Pi-hole v5 and v6 Teleporter archives covering adlists, domain lists, groups, clients, local DNS/CNAME records, upstreams, and conditional forwarding, with a report of every unmapped setting. The spec doesn't say whether the result is applied or reviewed, how Pi-hole's per-entry group assignments map onto our per-group list sets, or what happens to Pi-hole behaviors we don't have.

**Decision:**
- **Output, not apply:** `wayline import pihole PATH` writes TOML for review (like `import zone`, ADR-041), validated to load before it's written. Applying through the API (and the UI's import page) waits for T6.7's restore path.
- **Inputs:** v6 zip (`pihole.toml` and a `gravity.db` of the group tables), v5 tar.gz (JSON per table plus `setupVars.conf`, `pihole-FTL.conf`, `custom.list`, `dnsmasq.d`), a directory, or a bare `gravity.db`. Readers are ours: zip and tar.gz in about 200 lines on `miniz_oxide`, with CRC checks and size limits. SQLite goes through `rusqlite`, already in the tree. Archived databases are read from a private temporary copy.
- **Groups stay exact:** each group gets exactly the lists Pi-hole gave it, so `default` doesn't fall back to "every list". Domain entries become inline lists, one per (type, set of groups). Disabled groups get no lists. Clients in no group go to a `pihole-no-group` group with no lists, as Pi-hole blocks nothing for them.
- **Matching:**
  - exact entries use `match = "exact"`;
  - a regex our parser would read as a plain name is wrapped as `/regex/`;
  - entries our engine can't run are reported, not dropped silently.
- **Upstreams:** they go in the `default` upstream group with strategy `fastest`, matching Pi-hole's preference for the fastest server.
- **Conditional forwarding:** each rev server becomes its own upstream group and route. The route covers the domain and the network's reverse zones: non-octet prefixes are expanded, so a /23 is two /24 zones, never widened. It gets a negative trust anchor.
- **Devices:** DHCP reservations become named devices (MAC and IP join a matching client, or a new one named by the host name). The DHCP server is not imported.
- **Report:**
  - v6: every setting Pi-hole marks `### CHANGED` that isn't mapped;
  - v5: every unmapped key in `setupVars.conf` and `pihole-FTL.conf`, except the old install's own plumbing (interface, addresses, web server);
  - names only, never values, since they include password hashes.
- **Not imported:** clients matched by host name or interface (we match by address); the `IP` blocking modes; query history; passwords and tokens.

**Verification:**
- Unit tests on hand-written inputs in both formats.
- `deploy/pihole-import-e2e.sh` (CI) configures the official `pihole/pihole` images (v6 2026.09.0 = FTL v6.7.1, v5 2024.07.0) through their own tools, exports Teleporter archives, imports them, and serves the result: local names, a CNAME's TTL, exact and regex denies (`;querytype`), the blocking mode, and group scoping.
- Pi-hole-generated files aren't committed (their comments are Pi-hole's text, NFR-006).

**Consequences:**
- Merging into an existing configuration is manual (both define `default`).
- The importer's e2e showed that the first blocking snapshot waited for every list's first fetch, including retries, so an unreachable adlist delayed all blocking at first start. Fixed: the fetcher signals the compiler at most 10 s (`settle`) after the first update in a round, so lists that arrive together still compile once.

## ADR-062 — Technitium import v1: read the API, not the backup (Accepted)
**Context:** T6.4 (API-007, P1). `spec/08` §8 says "backup zip → blocked/allowed zones, block-list URLs, forwarders + protocols, Advanced Blocking app config → groups". Technitium's backup holds `dns.config`, zone files, and the allowed/blocked lists in its own versioned binary serialization. That format is undocumented and changes between releases. Its HTTP API returns the same data as documented JSON.

**Decision:**
- **Source:** `wayline import technitium URL` reads a running server through the API with an API token, which comes from `TECHNITIUM_TOKEN` or `--token-file`, never argv.
- **Calls, all read-only:**
  - `settings/get`;
  - `zones/list`, then `zones/records/get` per zone;
  - `allowed/export`, `blocked/export`;
  - `apps/list`, and `apps/config/get` for Advanced Blocking;
  - `dhcp/scopes/list` and `dhcp/scopes/get` (optional).
- **Output:** reviewed TOML like ADR-061, validated before it's written.
- **Mapping:**
  - **Forwarders** go in the `default` group: concurrent forwarding becomes `parallel` with the same fan-out, but only with two or more usable forwarders. `name (ip:port)` pins the address, with the name as TLS name.
  - **Forwarder zones:** forwarders by priority, a route, and an NTA unless every forwarder of the zone validated.
  - **Primary zones:** records of the types we serve, with their TTLs.
  - **Blocked and allowed zones** become subtree inline lists.
  - **Advanced Blocking groups** become groups. The catch-all network's group becomes `default`, and other networks become `networks` (ADR-050). URL lists are shared across groups by URL. Regexes are wrapped as `/re/`. Server-wide lists are added to every group, since Technitium applies both. Disabled groups get no lists. The bypass list becomes a group with no lists.
  - **Blocking answer:** NXDOMAIN, or custom addresses, become the group's `block_mode`.
  - **Rate limit:** the per-/32 limit (queries per minute) becomes `[ratelimit]`.
  - **Other settings:** `dnssecValidation` and `saveCache` carry over. DHCP reservations become named devices.
- **Not imported (reported):** secondary and stub zones; QUIC forwarders; forwarders with no address; listener- and host-based group selection; per-list answers; the DHCP server; encrypted listeners; recursion ACLs, TSIG, zone transfers, the proxy, and other apps. Listeners, logging, users, and tokens are not imported either.

**Verification:**
- Unit tests on hand-written API responses.
- `deploy/technitium-import-e2e.sh` (CI) runs against `technitium/dns-server:15.6.0`. It configures everything above through Technitium's API, installs Advanced Blocking from Technitium's store, and creates an API token. It then imports, serves the result, and checks the answers.

**Consequences:**
- Importing needs the old server running, which matches the migration path (import, compare, switch).
- A backup-zip reader can follow if the format gets documented.
- The e2e found a real-data bug: concurrent forwarding with a single usable forwarder produced an invalid `parallel` group. Fixed and tested.

## ADR-063 — Backups v1: a checked archive of config and local data, without the cluster key (Accepted)
**Context:** T6.7 (API-007, P0) asks for Teleporter parity: one archive with config and local data, optionally with query history. `spec/08` §8 sketches `wayline ctl backup create [--include-qlog]` writing a `.ttbk` (tar.zst + manifest + signature) restored onto a new primary. `ctl` (the API-wrapping CLI, API-008) doesn't exist yet. The spec doesn't say what the signature is signed with or whether cluster identity is included.

**Decision:**
- **Commands:** `wayline backup create | show | restore`, local commands that work on the data directory.
  - `create` is safe while the server runs: SQLite databases are copied consistently with `VACUUM INTO`, and query-log segments only grow, so the size seen at open is copied.
- **Contents:**
  - config files under `config/`;
  - `state.db` (users, tokens, UI-made entries, audit), with sessions and idempotency keys removed;
  - `rollups.db` and `anomaly.json`;
  - the query log (`qlog/`, `qlog-nodes/`) only with `--include-qlog`;
  - lists, snapshots, the cache, and `setup-token` are left out, since they're rebuilt or transient.
- **Format:** a tar stream compressed with zstd (frame checksum on), with `manifest.json` last. It holds the format version, source node and paths, and each entry's size and BLAKE3 hash. The file is written owner-only and renamed into place when complete.
- **No signature in v1:** a signature by the source node's key proves nothing to the fresh node it's restored onto, which doesn't know that key. Integrity comes from the manifest hashes and zstd's checksum. Confidentiality is the file's permissions, as with Pi-hole's Teleporter. Encryption with a passphrase is the natural next step.
- **No cluster identity by default:** `cluster/`, with the CA key, isn't included. A portable file with the CA key could impersonate the cluster. A restored member starts standalone, and the manifest records that it was a member so restore can say what to do.
- **Restore:**
  - streams into a staging directory under the data directory;
  - checks every entry against the manifest, and anything unexpected, a path outside `config/` or `data/`, or `..`, fails before any file is moved;
  - refuses to replace existing files without `--force`;
  - chowns restored files to the data directory's owner.

**Verification:**
- Unit tests: contents, permissions, round trip, session stripping, `--force`, corruption, path containment, and the query log.
- `deploy/backup-e2e.sh` (CI) backs up a running node with an admin and an API-made name, restores it onto a second node, and checks the following on that node:
  - the name answers;
  - the admin signs in, and the old session doesn't carry over;
  - the audit log is present;
  - damaged archives are refused.

**Consequences:**
- **Download:** `GET /api/v1/backup` (admin, audited `backup.create`, without the query log) and a Settings → System button. Restore through the API is deferred: restoring under a running server is risky.
- `--include-cluster-key` (for disaster recovery of a lone primary) and passphrase encryption are follow-ups.

## ADR-064 — Agent principals v1: scoped tokens, deny by default, a reason for every change (Accepted)
**Context:** T6.5 (AGT-001..005, AGT-009). `spec/13` §2 asks for:
- agent tokens with an owner, scopes, an optional group restriction, rate limits, and expiry;
- attribution `agent:<token> (owner: <user>)` with the client and a required reason;
- dry runs with impact estimates on every mutation;
- guardrails and a cluster-wide kill switch;
- an OpenAPI document written for agents and linted.

Tokens so far had a role-like `scope` (read/write/admin), and the audit log already recorded `token:<name> (owner: <user>)` (ADR-038).

**Decision:**
- **Agent tokens:** `POST /tokens` with `kind: "agent"`.
  - The scopes are AGT-004's list: `analytics:read`, `querylog:read`, `config:read`, `config:write:{clients,records,forwards}` (`*` for all), `ops:pause`, `ops:cache`, `cluster:admin`.
  - The default is `analytics:read` + `config:read`: read-only, without the query log.
  - Optional `group` and `ratePerMinute`.
  - Each scope needs a role from the creator (`config:write:*` and `ops:*` need operator, `cluster:admin` needs admin). A token's effective role is the lower of its owner's and its scopes'.
  - Stored in three new `tokens` columns (migration 5). User tokens are unchanged.
- **Deny by default:** one table maps method and path to a scope. Anything not in it is refused for agents: users, tokens, passwords, backups, the audit log, and routes added later until they're mapped. The role checks still apply on top.
- **Group restriction:** honored where a group view exists.
  - The query log and top lists: the middleware replaces the `group` parameter.
  - Devices: listed for the group only; writes only into, and only on devices already in, the group.
  - Everything else is refused for restricted tokens rather than shown unfiltered.
- **Every change needs a reason:** agents' non-GET requests without `X-Wayline-Reason` get 400.
- **Attribution:** the actor is `agent:<token> (owner: <user>) via <X-Wayline-Client>`, with kind `agent`.
- **Rate limits:** a per-token token bucket in memory, refilled per minute, default 120 (`[agents] rate_per_minute`). Over the limit: 429 with `Retry-After`. Per node, so a cluster allows N× in total; documented.
- **Kill switch:** `[agents] enabled`, a shared section, so it replicates to every node (and, since ADR-059's addendum, doesn't trouble N−1 replicas while unset). It's applied on start and every reload.
- **Impact estimates:** device, name, and forward changes return `recentQueries` and `impact`, a sentence with the numbers. They're counted from the in-memory top lists for the current and previous hour (a lower bound, cheap, no log scan). Promotion gets `?dryRun=true`, returning a `PromotePlan` (epoch, emergency, impact) from the same checks without acting.
- **Lint:** `.spectral.yaml` (spectral:oas plus operation summary, description, tags, operationId, success response, and parameter descriptions) runs in CI. Every response now has a description.

**Verification:**
- Unit tests:
  - the scope map denies by default;
  - scope parsing and the roles scopes imply;
  - the kill switch, rate limit, required reason, and group refusal;
  - the forced group parameter.
- API tests: agent tokens over HTTP (scopes, refusals, reason, attribution, kill switch); group-restricted tokens; the promote dry run.
- `deploy/agent-e2e.sh` (CI) on a running node:
  - a dry run of every mutation reports an impact and changes nothing;
  - a real change is attributed with its reason;
  - a reload with `enabled = false` stops the agent and not the admin.

**Consequences:**
- MCP (T6.6) builds on these principals.
- `ops:pause` and `ops:cache` exist ahead of their endpoints.
- Per-group analytics views beyond top lists would let restricted agents see more.
- OAuth for agents (AGT-008) stays P1.

**Amended 2026-10-08 (review 06-02, 06-09; amendment Proposed):** an agent's pre-save list check returns how many lines couldn't be used and why, not their text (the node would otherwise read any URL it can reach for the agent). Viewers list only their own plans; operators and admins see all.

## ADR-065 — MCP server v1: read-only tools over the REST routes, one implementation for two transports (Accepted)
**Context:** T6.6 (AGT-006, AGT-008 bearer part, AGT-009; ADR-010). `spec/13` §3.1 lists the read-only tools, and §4 suggests a `wayline-mcp` crate with schemas generated from the Rust types (`schemars`) and a catalog snapshot test. The AC asks for:
- an MCP conformance test;
- scope and privacy authorization tests;
- a scripted agent completing the "why is the TV slow" story.

**Decision:**
- **Where:** a module of `wayline-api` (`mcp.rs`), mounted at `/mcp` on every node's API listener behind the same authentication. A separate crate would add nothing at this size. `POST /mcp` takes JSON-RPC 2.0 (single or batch) and answers JSON (Streamable HTTP without SSE; `GET /mcp` is 405). Protocol `2025-06-18`, also answering `2025-03-26` and `2024-11-05`. Methods: `initialize`, `ping`, `tools/list`, `tools/call`. Notifications get 202.
- **Tools call REST in-process:** each tool builds one or more `GET /api/v1/...` requests and sends them through the REST router with the caller's own `Authorization`/cookie. Scopes, group restriction, rate limits (one per inner call), privacy levels, and the kill switch apply exactly as for REST, with no second authorization model. The REST problem+json becomes the tool's error text.
- **Catalog (read-only):** `get_overview`, `top_items`, `search_queries`, `explain_decision`, `get_client_profile` (the device, then its queries by IP), `latency_breakdown`, `upstream_health`, `list_effectiveness`, `find_anomalies`, `cluster_status`, `get_config` (one section).
  - Each description starts "Read-only.", and each tool carries `readOnlyHint`.
  - `test_resolution` is deferred: it needs resolution without cache or log, which the pipeline doesn't offer yet.
- **Schemas:** hand-written JSON Schemas, frozen in the committed `docs/api/mcp-tools.json` and diffed by a test (`UPDATE_MCP=1` to regenerate). Generating them from the REST parameter types would tie tool arguments to query-string shapes; the snapshot still prevents drift.
- **Guardrails:** results are capped at 32 KiB (with a note) and 200 rows. Each `initialize` starts a session (`Mcp-Session-Id`), and the client name/version from it is passed on as `X-Wayline-Client`, so agent actions are attributed to the MCP client (AGT-005).
- **stdio:** `wayline mcp --stdio` relays newline-delimited JSON-RPC between stdin/stdout and a node's `/mcp` with a token, so there's one implementation of the tools. The node address comes from `--url` or the config files; nothing but protocol goes to stdout.
- **Agents and `/mcp`:** `POST /mcp` needs no scope of its own and no reason header (the tools are read-only; the inner calls are checked). Group-restricted tokens may use it, since their inner calls are narrowed.

**Verification:**
- Unit tests: the catalog snapshot; side-effect statements and caps; arguments become queries.
- An API test: initialize with a session, list, call, scope error inside a tool, unknown method, no credentials.
- `deploy/mcp-e2e.sh` (CI) runs the official `@modelcontextprotocol/sdk` client against a live node. Over Streamable HTTP, the listed tools must match the committed catalog. The test then plays the "why is the TV slow?" story (device profile with recent queries, upstream health, explain on a blocked name), repeats it over `wayline mcp --stdio`, and checks that a token without `querylog:read` gets an error from `search_queries`.

**Consequences:**
- Write tools with plan/apply and approvals (§3.2) are P1.
- OAuth for MCP clients (AGT-008) is P1.
- MCP resources and prompts are later.
- An SSE stream (`GET /mcp`) would be needed only for server-initiated messages.

**Amended 2026-10-08 (review 06-04, 06-07; amendment Proposed):** the REST calls behind a tool carry the `/mcp` request's client address (`OnBehalfOf`, an extension only in-process requests can carry), so changes made through MCP are audited from the agent's address, not `0.0.0.0`. They don't take from the agent's rate-limit bucket again: the rate counts tool calls, and each message of a JSON-RPC batch, which holds at most 16 messages. A resource cut at 32 KiB says so.

## ADR-066 — CA rotation: two trusted CAs, three member-gated phases (Accepted)
**Context:** T5.4c (CLU-001, CLU-005). `spec/12` and the roadmap ask for:
- CA rotation: a new key, a cross-signed transition, node certificate renewal over the channel, and the old CA retired;
- re-sharing the key with eligible nodes.

ADR-057 already renews node certificates (same key) over the channel. A CA rotation changes the trust anchor every TLS handshake and every manifest signature depends on.

**Decision:**
- **Two trusted CAs instead of cross-signing:** during a rotation `ca.crt` is a bundle of both CAs. TLS trusts every certificate in it, so certificates from either CA verify. Manifest signatures and issued certificates are checked against any CA in the bundle. The bundle's first CA is the one that signs, and `ca.key` is always its key. Cross-signing adds nothing in a cluster whose members all receive the bundle.
- **Distribution:**
  - The primary's signed manifest carries `ca_bundle`. A node adopts a new bundle only if it keeps at least one CA the node already trusts, so trust moves step by step and a stolen CA alone can't replace it.
  - Witnesses follow manifests for this alone.
  - Eligible nodes get the next CA's key with the existing key share, now re-sent whenever it changes. A key that arrives before its CA is trusted is held (`ca-pending.key`) until a verified bundle includes it.
- **Phases, driven by the primary, each gated on every non-ephemeral registry member** (heartbeats now carry `trust_fp`, the CAs a node trusts, and `issuer_fp`, the CA of its certificate):
  1. `trust`: the bundle is old + new; the old CA signs.
  2. `switch`: once all trust both, the new key becomes `ca.key` (the old is kept as `ca-old.key`) and the bundle becomes new + old. Nodes see that their certificate isn't from the signing CA and renew within a minute (self-issued with the new key, or over `cert.renew`). A node whose `ca.key` doesn't match the signing CA asks the primary rather than sign with the old key.
  3. `finish`: once every certificate is from the new CA, the bundle is the new CA alone, and the old key and the rotation state are deleted.
- **Operator interface:** `wayline cluster rotate-ca` starts a rotation on the primary while it runs, and the running primary carries it out (it re-reads its identity every cycle). `--status` and a `ca_rotation` Cluster check show the phase and pending members. Each new CA's name carries a label, so the two trusted CAs never share a subject.
- **Fixed on the way:**
  - Configuration fetches used the TLS settings from start-up, so they'd fail after a rotation. They'd also present an old certificate after a renewal. They now read the current identity.
  - Witnesses never renewed their certificates (ADR-057 gap); they do now.
  - Cluster files were made owner-only only after being written, and two streams could collide on one temporary name. Each write now uses its own temporary name, and secrets are created owner-only.

**Verification:**
- Unit tests:
  - bundles: verify, issuer, order-independent fingerprint;
  - start: refuses a second rotation;
  - adoption: refuses unrelated trust, promotes a held key, switches, then retires.
- `deploy/cluster/rotate-e2e.sh` (CI) with a primary, an eligible replica, and a witness under DNS load:
  - all three phases complete, and every node ends trusting only the new CA, with a certificate from it;
  - the replica holds the new key, and no old, next, or pending key is left;
  - every query was answered during the rotation;
  - a configuration change replicates afterwards (signed with the new key), and a restarted replica reconnects and syncs.

**Consequences:**
- A member offline for the whole rotation must rejoin.
- Join tokens pin the CA fingerprint, so tokens from before a rotation stop working.
- A forced rotation (with members down) is a possible follow-up.

**Corrected 2026-10-08 (review 05-10):** "a stolen CA alone can't replace it" overstates the rule. The rule stops a CA the node doesn't trust from replacing trust; it doesn't contain a stolen *current* CA key, whose holder can rotate trust to a CA of their own in three manifests, exactly as the legitimate primary does. That is inherent (the key signs everything): a suspected compromise of the cluster key means re-creating the cluster, as `docs/running.md` now says.

## ADR-067 — Quick rules: their own layer, the most specific scope wins, expiry on the server (Accepted)
**Context:** T6.12 (owner request 2026-10-05) wants everyday per-person rules:
- unblock a game's server for one phone for two hours;
- block a site for the kids' devices until tomorrow.

The engine can already express device-scoped rules (`$client` in the manual-rules overlay, ADR-003), but the overlay uses the lists' four tiers (important allow > important block > allow > block). Those can't say "this device's rule beats its group's rule beats the lists": a group-wide allow would override a parent's block for one child. Nothing expires on its own.

**Decision:**
- **A quick rule:**
  - allow or block a domain and its subdomains;
  - for listed devices (by name, IP, or MAC, as `[[client]]` keys), listed groups, or everyone;
  - an optional expiry (an absolute time; the UI offers durations);
  - a note, who made it (user or agent), and when.
- **Storage:** in `state.db` as a managed entry of kind `rule` (ADR-040). In a cluster, rules travel with the shared configuration the primary publishes (ADR-047), and a replica's UI forwards the write to the primary (ADR-054). Rules are capped at 1,000 per cluster.
- **Matching:** quick rules are their own layer, checked before the lists:
  1. Among rules matching the query name (any suffix of it) whose scope includes the client, a device rule beats a group rule, which beats an everyone rule.
  2. Within one scope, the longer (more specific) domain wins, then allow beats block.
  3. A match decides allow or block outright. Otherwise the lists decide as before.

  CNAME inspection (FLT-007) uses the same decision, so a block also catches a CNAME to the blocked name.
- **Hot path:** the rules sit in a read-mostly table behind `ArcSwap`, keyed by the hash of each rule's reversed domain. A lookup probes the query's suffixes, at most one probe per label, with no allocation. With no rules it costs one branch.
- **Expiry:** each node ignores a rule from the moment its expiry passes, by its own clock (T6.11 shows clock offsets). A sweep every 5 s on the primary deletes expired rules and audit-logs each expiry. A replica never needs the sweep to stop applying a rule.
- **Explanations:** an answer decided by a quick rule is attributed to it ("allowed by a quick rule for Mom's phone, expires 21:30"). The query log records it, and "Why?" and explain show it above the list matches.
- **Agents:** the scope `config:write:rules`, with the usual reason header, dry run, and impact estimate (recent queries the rule would change).

**Consequences:**
- A new rule takes effect on the next query, with no list recompile.
- Cost: about 52 ns per query with 1,000 rules, about 4 ns with none (xxh3 suffix keys, measured 2026-10-05).
- Rules are deliberately simpler than list syntax: no regex, no query types. Anything fancier belongs in a list.
- Device scoping is only as good as recognising the device; the docs say so.
- Expiry depends on node clocks being roughly right. A node whose clock is off keeps or drops a rule early or late by that offset, and the Cluster page flags offsets of 2 s or more.
- **Mixed versions (CLU-010):** the config schema rejects unknown keys, and an empty `rule` list is left out of the shared configuration. So an N−1 replica follows the cluster as long as nobody has made a quick rule. Once one exists, the replica refuses that version and keeps serving its last good one until it's upgraded. Quick rules therefore wait for a cluster-wide upgrade, as any new shared section does.

## ADR-068 — One process per data directory: an exclusive lock held for the process's life (Accepted)
**Context:** T6.14 (owner request 2026-10-05). Scaling a single-volume Deployment (or starting a second `wayline run` with the same configuration) makes two processes share one data directory: the node identity and cluster certificates, `state.db`, the query-log segments, and the cache dump. Nothing stopped it, and the damage is silent: two nodes with one identity, interleaved query-log writes, and SQLite contention.

**Decision:**
- `wayline run` takes an exclusive advisory lock (`flock`, through `std::fs::File::try_lock`) on `<data_dir>/wayline.lock` before anything else touches the directory, and holds it until the process exits.
- If another process holds it, the new one retries for 10 s (a previous process may still be shutting down), then exits non-zero with an error. The error names the directory and the holder (pid, host or pod name, and start time, which the holder writes into the file), and points to `mode: scaled`.
- If the lock file can't be opened at all (a read-only or unusual file system), the node logs a warning and starts anyway: the lock protects against a mistake and must never stop DNS (CLU-004).
- `wayline backup restore` takes the same lock without waiting, so it refuses to restore under a running server.
- Read-only commands (`qlog search`, `explain`, `backup create`) don't take it.

**Consequences:**
- The operating system releases the lock when the process exits, even after a crash or `SIGKILL`, so there is no stale-lock cleanup.
- A rolling update of a single-volume Deployment would wait for the old pod forever. The chart uses a StatefulSet and the homelab Deployment uses `Recreate`, and the docs tell people with their own manifests to do the same.
- On network file systems `flock` may be emulated or local-only. That is acceptable for a guard against mistakes.

## ADR-069 — Editing upstreams, lists, and groups from the UI: overrides in state.db, the files untouched (Accepted)
**Context:** T7.5 (owner report 2026-10-06). On a node installed with `install.sh`, the upstreams and lists come in the starter `/etc/wayline/wayline.toml`. ADR-040 makes anything the files define read-only through the API ("files win"), so none of them could be changed in the UI. Rewriting the file isn't an option either: Docker and Kubernetes mount it read-only, and on Git-managed nodes the next deploy would replace it.

**Decision:**
- Upstreams, upstream groups, lists, and client groups made or changed through the API are managed entries in `state.db` (like ADR-040's), by name. An entry can:
  - add a new name;
  - **override** a file entry of the same name (the whole entry is replaced);
  - **hide** a file entry (a tombstone: the name is left out).
- The files are never rewritten. The UI marks each entry as *file*, *UI*, or *UI override of the file*, and "Revert to the file" deletes the override or tombstone.
- Every change is validated on the merged configuration before it's stored (a group can't lose its last upstream; a list can't be removed while a group uses it; the default upstream group must keep a member), with dry run, `If-Match`, idempotency, and audit as for the other managed kinds.
- In a cluster, the merged configuration is what the primary publishes (ADR-047), so changes reach every node.
- On a node whose configuration comes from Git (`config_source = "gitops"`), each change response carries the TOML to add to the repository or the Helm values to make it permanent ("Keep it in Git"), because an override lives only in that node's `state.db`.
- Devices, local names, forwarded domains, and quick rules keep ADR-040's rule (files win), since the starter config doesn't define them.

**Consequences:**
- A standalone node can be run entirely from the UI after `install.sh`.
- Two sources of truth for the same name are possible; the UI and the `GET` endpoints show which one is in effect (`source`: `file`, `api`, or `override`).
- A file change to an overridden entry has no effect until the override is reverted; the UI says so on the entry.
**Amended by ADR-180:** a list's local file (`path`) made through the API is set or changed only by an administrator, and plugin upstreams aren't made through the API.

## ADR-070 — Agents' plans: a dry run kept in memory on the node that made it, applied with If-Match (Accepted)
**Context:** T7.1 (AGT-007). A `plan_*` MCP tool must show what a change would do and let the agent apply it later, only if nothing changed meanwhile and, with `[agents] require_approval`, only after an operator approves. The spec doesn't say where plans live, how long they last beyond "10 minutes", or how a cluster shares them.

**Decision:**
- A plan is the REST write (method, path, body) plus its dry-run answer, the config version it saw, the reason, and who asked (the caller's token or session). Plan tools call the REST dry run in-process with the agent's own credentials, so scopes, group restrictions, rate limits, and the kill switch apply unchanged.
- `apply_plan` replays the same write with `If-Match: <version>` and the plan ID as the `Idempotency-Key`. A 412 marks the plan `stale`. Only the caller that made a plan can apply or discard it.
- Plans live in the memory of the node that made them, at most 500, open for 10 minutes and listed for a day. They aren't stored or replicated: a restart drops them, and the agent plans again.
- With `[agents] require_approval = true` a new plan is `pending` until a person with the operator role approves or rejects it (`POST /api/v1/plans/{id}/approve|reject`, the "Agent changes" page). Agent tokens can never approve or reject. Both decisions are audited.
- Approval is checked when the plan is made: turning the setting on doesn't hold plans already made, and turning it off doesn't release pending ones.
- Immediate operations (`flush_cache`, `pause_blocking`, `resume_blocking`) have no plan, as `spec/13` §3.2 says; they're audited like any agent write.
- `plan_set_schedule` waits for schedules (FLT-010). Alert destinations for pending plans wait for OBS-010.

**Consequences:**
- Nothing new is persisted, and a plan can't outlive the configuration it was checked against.
- In a cluster, an operator approves on the node the agent used. Agents should use the node whose UI people use (normally the primary). If agents and people use different nodes, plans would need to move to the replicated `state.db`.

## ADR-181 — Routers from the UI: API-managed `[[router]]` entries, pasted secrets saved as private files (Proposed)
**Context:** T8.2, ADR-080 (community request 2026-11-17). Routers can only be set in `wayline.toml`, with each credential in a file the operator creates, and a change needs a restart. Users who run Wayline from the UI (Docker on a NAS) want to add their UniFi console or OPNsense box there and paste the API key, as they do in the router's own UI. Revised after review (PR #66): the first version let an API writer name any file as a credential (and the poll would send its content to the router's address), reused a saved key when the address changed, replaced the key in use before the change was known to apply, and could delete files it hadn't written.
**Decision (proposed):**
- **Managed like the other named kinds (ADR-069).** `PUT`/`DELETE /api/v1/routers/{name}` with the `[[router]]` fields; an API entry overrides or hides the files' entry of that name; dry run, `If-Match`, idempotency, audit, Keep it in Git, forwarding from replicas; listed by `GET /api/v1/config/entries?kind=router`.
- **Admins only.** A router holds credentials and says where they're sent, so the routes need the admin role; agents need `config:write:routers`, which only an admin's token can hold and which `config:write:*` doesn't include. No MCP plan tool: an agent shouldn't be handed a credential to paste.
- **Secrets become new files.** The body may carry `api_key`, `api_secret`, or `password`. Before anything is planned, each pasted value is replaced in the body by a new file's path: `<data_dir>/secrets/router-<name>.<field>.<random>`, or a new file the body names under `secrets/`. The file is created only after the change is checked (never on a dry run), exclusively (nothing is overwritten), 0600 in a 0700 directory, and removed again if the change then conflicts (`If-Match`) or doesn't apply. So `state.db`, the configuration, the API's answers, the audit log, the replicated configuration, and Keep it in Git only ever hold the path; the idempotency record keeps each secret as its BLAKE3 hash.
- **Credential files only from `secrets/`.** Any `api_key_file`, `api_secret_file`, or `password_file` set through the API must resolve (a relative path is under the data directory; `..` is refused) to a file under `<data_dir>/secrets/`. A file elsewhere (`/run/secrets/…`, a mounted secret) is set in `wayline.toml`, as before.
- **A new endpoint needs the key again.** A credential the body leaves out keeps the current router's file, so changing the interval doesn't drop the key. But when the type, address, site, or TLS settings change, reusing the current file is refused ("enter it again"): a key isn't sent to an endpoint it wasn't entered for.
- **Only what the API wrote is removed.** `secrets/.written` lists the files the API created. After a change or a delete applies, the router's previous files are removed if they're on that list and no router in effect names them.
- **No restart.** The router task reads the routers in effect (files plus API entries) and compares them every 5 seconds: a router added, changed, or removed is read within 5 seconds. Its device names are dropped when it's removed or points at another device (type, address, site); other changes keep them until the next answer replaces them.
**Consequences:**
- Routers can be set up from Clients → Discovered → Routers, UniFi and OPNsense, without touching the host.
- Secrets live on the node that took the write. In a cluster that is the primary (writes go there), which is also where the controller reads the routers on Kubernetes; after a failover the new primary has the router but not its key file, so it logs the failure once (as with a missing `tls_ca`, ADR-120) and the key has to be entered again there; the device names still reach every node through the cluster's shared names (ADR-125). A replicated, encrypted secret store would remove that step and is left for later. A backup of the data directory includes the secrets directory.
- The task wakes every 5 seconds to compare a short list: no cost worth measuring, and nothing on the DNS path.

## ADR-173 — A replica forgets a peer it keeps no link to once that peer is silent (Proposed)
**Context:** A node's member list (`wayline_cluster_peers`, `wayline_cluster_peer_up`, the chart's `WaylineClusterPeerDown`) is every peer it has ever had a stream with since it started; a stream that ends only marks the peer disconnected. On the primary that is right: every node is meant to dial it. On a replica it isn't. A replica's own stream goes to the primary, and to another eligible node only as a fallback while the primary doesn't answer (ADR-051, GitHub issue #4), until it moves back (issue #43). The streams under automatic failover (ADR-056) are the only other standing links. Seen on a home cluster (2026-11-18, 0.8.0-edge.393): two native replicas linked to each other for about a minute while the controller restarted for an upgrade, moved back to it, and then each listed the other as down until its next restart, so the alert fired on both replicas for days (across several builds, each restart opening a new fallback window) while the controller saw both up.
**Decision:**
- A node forgets a member that is not connected, has no stream open to it, and hasn't been heard from within the up window (three heartbeats, 15 s), unless it keeps that peer: the primary keeps every peer; a replica keeps the primary and, while automatic failover is active, every voter in the registry.
- "The primary" is a member whose last Hello said it was primary, or the node the last version this replica applied names (`applied.json`). A Hello is sent once, when a stream opens, so a node promoted on a stream that was already open still says "replica" there; the version it publishes next names it, and the replica applies that one. (Taking the highest epoch instead was rejected: every voter absorbs the newest epoch, so several members tie on it.)
- The sweep runs on every node with the voter mesh's 3-second loop (`mesh`), in any failover mode. A peer forgotten this way comes back with its next Hello, like any new stream, and is logged at `info`.
- The sweep fails closed. Who the voters are comes from the registry file, and a read that fails leaves a registry with this node alone, which reads as "automatic failover isn't active". With automatic failover set and no other node in the registry, the sweep does nothing for that tick. (Skipping it whenever fewer than three voters are found was rejected: a replica that isn't a voter, or a cluster set to automatic with two voters, would then keep every passing stream for good.)
- A stream its dialer ends from outside (the `switch` a replica uses to leave a peer for the primary) now marks the peer disconnected and logs `disconnected`, like a stream that closes. It used to cancel that clean-up, so the replica that moved back kept the peer as connected (and, once silent, down) for good, and this sweep would never have dropped it. When two replicas had a stream each way, as in the incident, the stream the other side ended already cleared the flag, so this matters for a stream in one direction only.
- Nothing else changes: the registry, the primary's member list, and the events log are untouched.
- Requirements: CLU-001 (the member list), CLU-005 (voters), CLU-008 (an alert fires when a node disappears).
**Consequences:**
- After a passing replica-to-replica stream, each replica reports the other as down for at most about 18 seconds, below the alert's `for: 1m`. A replica that is really down is still reported by the primary, which is where the alert fires for it. That depends on the primary being among the Prometheus scrape targets.
- A replica's own member list (its metrics and the peers in `/api/v1/system/info`) no longer shows another replica it had a passing stream with. Nor do the lists of nodes that didn't answer in a federated read, a simulation or a support package built on a replica (`missingNodes`, "not connected"): they are built from the member list, so a forgotten replica is not named in them, where before it was listed as not connected. The primary's lists are unchanged.
- The sweep changes the member list and the Prometheus alert, not the in-app view. The Cluster page, `/api/v1/health` and the in-app `NodeDown` alert also list the registry's nodes that have no entry in the member list, as down with no link (the `last seen` counted from when the node joined, and only once this node has been up for 90 seconds). On a replica, a forgotten replica becomes exactly that row. It is the row a replica that never had a stream to a sibling already shows, so the sweep doesn't add a false alarm there; it also doesn't remove the one that was there. Whether those views should apply the same "expected links" rule is left to the owner.
- Forgetting a replica lifts the exclusion of its URL from `primary_urls()` (the list of where the primary may be, which leaves out the URLs of nodes known to be replicas) until its next Hello. A node whose joining URL belongs to an old primary that is a replica now, and was forgotten, may try that URL once more: one needless move, healed by the next Hello.
- A primary that was rebuilt under a new node ID stays in a replica's list as down until that replica restarts: its last Hello said it was the primary, and the sweep keeps the primary. That was so before the sweep too (a replica then forgot no peer at all), and the user guide says so (`docs/running.md`, "Removing a node").

## ADR-174 — Federated reads never wait on a runtime worker: a sync-to-async bridge has an OS-level deadline (Proposed)
**Context:** GitHub issue #7: nodes whose DNS, API, metrics and cluster ports stop answering while systemd says the service is active. The reporter, nbacheller, traced a mechanism in the code and proposed a fix, and this decision builds on that work. Async API handlers called blocking `Backend` methods straight on a runtime worker, and on a replica a federated read (the configuration version for an `ETag`, the config entries, the devices with their identities, and the reads behind the stats) waited for the cluster channel with a scoped thread that ran `Handle::block_on` and was joined: no bound. That wait needs the runtime as well: the stream's writer and reader tasks run on a worker, and the RPC's own timer is advanced only by one. With every worker (as many as CPUs: two on the reporter's container) parked in such a wait, nothing can send the RPC, read its answer or fire its timeout, so nothing ends the wait. The API, the metrics port, the cluster stream, the accept loops, TCP, DoT, DoH and DoQ, and every cache miss (all on that runtime) stop, and the process doesn't act on SIGTERM; UDP answers from the cache go on. With `TOKIO_WORKER_THREADS=1` a single request to `GET /api/v1/config/entries` on a replica shows it. The pattern is as old as the federated reads (v0.1.0). It is not proven that this caused the reporter's incident (DNS stopped some seconds before the node left the cluster), so the issue stays open; the watchdog's dump (ADR-163) is how a hang we have not found is read.
**Decision:**
- The handlers whose backend calls can federate run them in `blocking()` (the blocking pool), as about forty others already did: the device list and the `ETag` reads of `/clients`, `/records`, `/forwards` and `/rules`, `/config/entries`, and, in the write path every configuration change takes, the group check for a restricted agent token and the version read for the `ETag`. Headers, status codes and JSON are unchanged. A test keeps it true for the next handler: `clu_004_every_federating_backend_call_sits_behind_blocking` reads the production code of `wayline-api` and `wayline`, derives which `Backend` methods can federate from the bridge's callers (not from a list), and fails for a call of one that is not inside `blocking(..)` or `spawn_blocking(..)`, apart from calls that are another type's method of the same name or already run inside one, each named in the test by file, function and method, with its reason and its exact count (an entry whose count is wrong fails, so a call added later to a listed function is found).
- The bridge changes. `Federated::call_one`, `gather` and the cluster support package start their RPCs as tasks on the runtime and wait for them with `recv_timeout` on a `std` channel, for the RPC's own timeout plus 250 ms, instead of a scoped thread running `Handle::block_on`. What has not come in by then is "didn't answer in time": listed in `missingNodes`, or (for the configuration version and entries) answered from this node. A runtime that can't run the tasks costs a read its deadline, never the node its life, from whatever context it is called: a blocking-pool thread, a worker, a current-thread runtime. A task whose caller has gone is not sent. No `block_in_place`.
- **Bounds.** Three, for the three things a read can use up. At most 32 federated reads wait at once (a count, no new dependency): each holds a blocking-pool thread for up to its deadline, so a slow or dead primary can't be used to use up the pool. The calls of all reads together are a budget of 32,768, counted from when a call starts until its read is done with its answer: a read takes a share of it for each of its calls, all of them or none, and the share travels with the call's answer and goes back when the read returns from its wait (or is dropped), or when the call's task is dropped. So the budget bounds the tasks that are running and the answers that wait for their read, together. One read has at most 4,096 calls. A read that is over a limit, or that the budget has no room for, is told "wasn't asked" without being sent: nothing is queued, and it takes no place and no share (a place and the shares are taken in one atomic step, so a refused read never holds either, not even for a moment). A place is given back when the read's last task ends, so tasks queued on a stuck runtime keep theirs, and each keeps its share. **And bytes.** A count does not bound memory: an answer is as big as its peer makes it, up to the cluster channel's 1 MiB frame, so 32,768 held answers could be 32 GiB. So each answer is weighed as it comes in, on the task that got it and before it is kept: its length is added to what its read holds and to what all reads hold, and if either would pass its cap (20 MiB a read, 40 MiB in all: `READ_BYTES`, `HELD_BYTES`), the answer is dropped there and its call is "wasn't kept", which `gather` treats as a node that didn't answer (`missingNodes`, the same label and path as a timeout): no answer is cut short, the rest of the read is kept, and the read is counted (reason `bytes`). The bytes are part of the call's share and go back with it (when the read returns from its wait or is dropped, or the task is dropped), and an answer that comes in after its read stopped waiting is not kept (once the read has given up it is not weighed at all; one that comes in between the end of the wait and that moment is weighed and given back at once). The read's own total is taken first and given back if everyone's has no room, so for an instant it can turn away another answer of the same read, never one of another read. Measured (a scratch program on the build VM that builds each read's largest legitimate answers as the code does and counts the heap; time buckets like a home network's, 1.5 KB each as JSON, or a busy one's, 4.5 KB): one call's answer is a window of 240 buckets, 360 KB (home) to 1.07 MB (busy, which is over the 1,047,552 bytes an answer may be: such a node's minute windows already fail with "answer too large"); a top list of 100 is 8 to 30 KB, a page of 1,000 query-log rows 355 KB, the settings entries tens of KB, a support part at most the frame. On a cluster of 5 nodes (4 peers asked), one read's answers are: for the dashboard's ranges 0.36 MiB (1 hour of minutes) to 16.9 MiB (48 hours of minutes; 50 MiB with busy buckets), for the API's longest ranges (7 days of minutes, 400 days of hours) 59 to 62 MiB (about 180 MiB with busy buckets, if they fitted the frame), and for a read of one call a peer at most 4 MiB. Parsed, answers take 3.3 to 4.5 times their bytes, and the whole read (parse, merge, response) peaks at 4.1 to 5.7 times them: 95 MiB for the dashboard's 48-hour read of 5 home nodes, 333 MiB for the API's 7-day one. On two real processes (a replica with one runtime worker, and a primary built to pad each of its time-bucket answers to about 900 KB), a 7-day read took the replica, which had no data of its own, from 42 MB resident to a high-water mark of 251 MiB with a first cap of 32 MiB (33 MB of answers kept), at the Pi's limit, and to 185 MiB with 20 MiB (20.7 MB kept): 6.6 to 7.3 times the answers above the node's own use. Eight times the largest legitimate read would be 500 MiB a read, more than the Pi's whole unit (`MemoryMax=256M`), so the caps are chosen from memory: with 20 MiB, a read of the peers' answers took that replica to 185 MiB, 72 % of the Pi's unit (the Helm controller has 512 MiB), and the cap is 1.2 times one of the dashboard's 48-hour reads on 5 home nodes (1.6 times on 4) and 5 times the largest read of one call a peer (4 MiB, a full frame from each of 4 peers; a page of 1,000 query-log rows from 4 peers is 1.4 MiB); 40 MiB for all held answers is two reads at their cap. The API's longest ranges come back partial on 5 nodes and on 3 (29.5 to 31 MiB of answers); before, such a read could not have finished on a Pi (333 MiB measured, for 5 nodes). What a caller does after the wait (parsing the answers, merging them, the response) is not covered: when `wait` returns, the bytes go back while their parsed form is being built, so how many reads merge at once is bounded only by the blocking pool's 512 threads (there is no limit on concurrent HTTP requests), as before this change; each merging read is bounded by its 20 MiB of answers (about 145 MiB above the node's own use), so two reads at their cap merging at the same moment would not fit a Pi. **The caps bound the peers' answers only.** This node's own part of a read is not counted (`Federated::timeseries` adds `self.local.timeseries(..)` and the minutes shipped to it after the wait), so one read on a node with its own week of minutes and big buckets can pass a 256 MiB Pi too. That case is not measured (the 185 MiB above is a node with no data of its own); its arithmetic: the own part costs its windows × the bytes a window × the parse factor (3.3 to 4.5) × the merge factor (about 1.25), so a 7-day read of minutes on a node with home-sized buckets (43 windows of about 368 KB) adds about 15 MiB × 4.5 × 1.25 ≈ 85 MiB of heap to the peers' share (20 MiB × 4.5 × 1.25 ≈ 112 MiB), with the node's own 40 MiB or so on top: at or over a Pi's 256 MiB with the allocator's slack. The dashboard's 48-hour reads are 13 windows a node, under a third of that. Counting this node's own part against the read, refusing minute steps over 48 hours on a cluster, or accepting it as documented here is the owner's to choose. Covering the merge needs `wait` to return the answers with a guard the caller drops after merging (the final review's design note): `gather` could carry that guard through its own loop without touching its callers, but the merge is in the callers (the `Backend` methods that parse and merge, about 30), so the guard would be gone before the merge it is meant to cover, and holding it through the merge means changing each of them; not done. A merge that folds each window into the result as it comes (the parsed parts are 4.2 times the merged result for the 7-day read, so that read would peak near its answers plus its result, about 122 MiB, an estimate from the measured parts) or a cap on concurrent federated reads is a later design. 32,768 is 32 reads of 1,024 calls, the most that the first form of this bound (a flat 1,024 calls a read, with 32 reads) allowed to be running or waiting at once, so the number of calls and answers held is the one that was already accepted; the ceiling of 4,096 only lets one read use what many small ones could, and at most 8 reads of that size fit at once. Measured on the build VM, with both ends of the stream in one process and a peer that never answers: 32,768 calls outstanding (8 reads of 4,096) took 139 MiB of resident memory, about 4.4 KiB a call, of which one call's future is 1,632 bytes; no answer was in it, only calls out, and the asking node's own share is less than that, since the peer's handler tasks and buffers are in the number. That is what the flat cap allowed too, though nobody had measured it, and whether 32,768 is still the right budget is the owner's to say (it is one constant, `CALL_BUDGET`). Why 4,096: the longest range any step documents is 87 windows a node today (below), so a read for it from N peers is 87 N calls; the flat cap of 1,024 refused it whole from 12 peers (13 nodes), 7 days of minutes (43 windows) from 24 peers and 400 days of hours (41) from 25. In `mode: scaled` the controller asks each resolver pod as it asks any node, so each pod counts as one of those peers (the chart's default is 2 pods and nothing scales them on its own, so only a deliberately large deployment reached the flat cap). At 4,096 a read for a range goes whole for floor(4,096 / windows) peers: 47 for all of history by the day, 95 for 7 days of minutes and 99 for 400 days of hours. The day range gains one window every 240 days (88 from March 2027), and the number is floor(4,096 / windows), so the 47 falls to 46 then and after that by one every one or two windows (45 at 90 windows, mid-2028; 44 at 92); the others do not move.
- A request for a range of time is one call to each peer for each window of 240 buckets of its step. `timeseries_chunks` counts the windows before it builds one, and a range of more than 256 windows a peer is asked of no peer: they are listed in `missingNodes` and the answer is this node's own (and the minutes shipped to it), as for any read the bridge doesn't send. The longest range any step documents is 87 windows (`step=day`, since 1970; 7 days of minutes is 43, 400 days of hours 41, 15 minutes of seconds 4), so 256 is nearly three times that, and 4,096 calls a read lets floor(4,096 / windows) peers ask for a range whole: 47 for all of history by the day (one window more every 240 days, so 46 from March 2027), 95 for 7 days of minutes and 99 for 400 days of hours. This fan-out is not from this change: the windows were added on 2026-11-16 (in no tagged release when this was written), so that a busy peer's day of minutes fits the 1 MiB frame (CLU-002), and the final review of this change found that a request for a very long range at a fine step (a viewer's `step=second` from the epoch, or to a year far ahead) made one call a peer for each of millions of windows, from a list as long as the range, before any cap saw it. A node that is not in a cluster is not affected: its own data is read with a range query that costs what is stored, not the span. (A clustered node with no reachable peer built the whole list of windows too, before asking anyone; it no longer builds any.)
- A refused read is counted, in the counter `wayline_federated_refused_total{reason}` (`waits`: too many reads waiting; `spent`: the budget of calls spent; `ceiling`: too much asked at once; `bytes`: sent, but an answer was dropped for its bytes; a closed set, never a node or anything a user sent; every reason has a sample from the start), and said in the log, at `warn`, the first time and then at most once a minute with how many were refused since the last line, for each reason. A read that loses answers to the caps on bytes is counted once, on the thread that waited for it, and only for an answer that read saw. Before it was a line at `debug` and healthy peers in `missingNodes`.
- The rule, in `spec/02` §8: code on a runtime worker never waits for work only the runtime can do, and a synchronous bridge to async code has a deadline of the operating system's (a `std` timeout), not the runtime's.
**Alternatives rejected:**
- `tokio::task::block_in_place` in the bridge (the reporter's proposal for it). It panics when the thread is not a worker of a multi-thread runtime (a `Handle::block_on` on another thread, a current-thread runtime, a `LocalSet`), and the release profile aborts on a panic, so a missed case would take DNS down with it. It also hands the worker's core to a new blocking-pool thread for each call, so the runtime's own liveness would depend on the pool (512 threads by default), and a pool used up wedges the runtime again.
- A flat cap on the calls of one read (the first form of the bound: 1,024). It refused ranges the API documents, whole, once peers x windows passed it (12 peers at `step=day` over all of history), and a ceiling high enough for a large cluster would, with 32 reads, have raised the calls and answers a viewer can hold four-fold. A budget for all reads, counted until a read is done with its answers, with a ceiling per read, keeps that count and answers the large cluster. (A first version of the budget gave a call's share back when its task ended; answers that waited for their read then did not count, and 32 waiting reads could hold four times the flat cap's. The final review found it.)
- Clipping a read that doesn't fit (a prefix of its windows, or fewer nodes) instead of refusing it whole. The answer would look complete and be a part; a refused read lists its nodes in `missingNodes`, which the page shows as partial results. (The caps on bytes drop whole answers, never part of one, and list their nodes the same way.)
- Caps on bytes eight times the largest legitimate read (about 500 MiB a read for the API's longest ranges on 5 nodes): more than the Pi's whole unit, so they would bound nothing there. Weighing an answer only when `wait` takes it from the channel: the answers would already be held in the channel, unweighed, until the waiting thread got to them.
- A floor under the worker count (`worker_threads(max(4, cpus))`) or a cap on the blocking pool: lowers the odds, fixes nothing, and costs threads on a small node.
- A runtime of its own for DNS (deferred answers, TCP, DoT, DoH, DoQ): the real gap in CLU-004 (an API or cluster mistake must not starve DNS), but it costs threads, which the footprint priority weighs, and it is a design of its own. Left to the owner.
**Not done (the conservative choice):** the `Backend` trait stays synchronous. Making its federated reads `async` retires the bridge and is the right long-term shape, but touches about 45 methods, the API backend, the fakes and the MCP tools: a later ADR. The watchdog (ADR-163) stays the backstop for a hang this does not cover; it restarts a stuck node after `stall_secs`, at most `max_restarts_per_hour` times, and does not see a partial stall (some workers parked, the others running).
**Known leftover:** the rule above is not literally true of one wait. `alerts.rs` evaluates the drill-report alert with `Handle::block_on(b.drills(20, 0))` on a blocking-pool thread (inside `spawn_blocking`), a wait with no deadline of the operating system's. It is not a worker, so it can't wedge the runtime, but on a stuck runtime the alert loop stops until the runtime comes back. Moving it onto the bridge, or making `drills` a bridge read, is a follow-up.
**Consequences:**
- With a healthy runtime and a caller on a blocking-pool thread (every caller today) nothing changes: the same RPCs, the same answers in the same order, the same headers and JSON. On a stuck runtime a federated read costs its deadline (2 s; 1 s for the version) instead of for ever, and a handler that is missed in future costs a worker for that long, not the node.
- A read made on a worker thread of a multi-thread runtime costs its deadline even when the runtime is healthy: tokio puts a task a worker spawns in that worker's own LIFO slot, which no other worker steals, and that worker is parked in `recv_timeout`, so the read's last (or only) task never runs, and the read falls back to this node's value (a `gather` of several peers loses the last). No caller does that: every federated call is under `blocking()` or `spawn_blocking`. It is a warning for the next handler, not a behavior to rely on.
- A read can now say "didn't answer in time" for a peer that would have answered in the last 250 ms of its deadline, or when the runtime is so busy that it can't start the call within the grace: bounded, rare, and visible in `missingNodes`. A read that asks for more than the bounds above is "wasn't asked" for all its peers: no range any step documents is near them for a cluster of up to 46 peers (the day range is 87 windows a peer today, and gains one every 240 days); a range of time over 256 windows a peer (more than 17 hours of seconds, 42 days of minutes, 7 years of hours, or a `to` far in the future) now gets this node's own data with the peers in `missingNodes`, where before the peers were asked a window at a time (and, for a range of years, the requests could use up the node's memory). Whether such a request should be refused with a 400 instead is left to the owner. A read whose peers' answers pass 20 MiB comes back partial, its nodes in `missingNodes` and the windows that did fit merged; the remedy is the same: a narrower `scope`, a coarser `step` or a shorter range. That is the API's longest ranges on 3 home-sized nodes or more. The dashboard at 48 hours makes two minute reads on each refresh (the summary and the chart; the previous period's summary is by the hour), each up to 2,881 buckets from every other node, so a refresh stays whole while those buckets average under about 3.6 KB as JSON on 3 nodes, 2.4 KB on 4 or 1.8 KB on 5 (20 MiB over 2,881 buckets a peer; counted as 13 full windows it is 2.2 KB on 4), and comes back partial above that; a live 4-node cluster measured 0.5 to 0.9 KB a bucket on average (1.3 KB at most), 1.8 MiB for one read, about ten times under. With windows near the frame's 1 MiB, 48 hours is partial from 3 nodes and 24 hours from 4. Two viewers refreshing at the same moment share the 40 MiB, so one of them can see a partial refresh, which the next poll, 15 s later, heals.
- A saturated cap is shared by every federated read of the process: the alert task's, the support package's, the cache warm-up's, a replica's reads of the configuration version and the settings, and an administrator's cluster-wide pause, resume and flush among them. A viewer who keeps 32 slow reads waiting, or eight reads of 4,096 calls on peers that answer slowly (a call counts until its read is done with its answer, so a read held up by one silent peer holds all of its calls for up to 2.25 s), makes the others "wasn't asked" for as long as the primary or a peer is slow; two reads holding 20 MiB of answers each while one silent peer holds them up make the others' answers "wasn't kept" in the same way, for the same 2.25 s. The administrator's changes then report the peers as not answering ("didn't answer (an older version can't pause)", "not reachable: flush it when it's back"), which is not what happened. The warning above says so. A lane of its own for the alert task and for the administrator's changes is left to the owner.
- **Known limit: a change can land after the caller was told it didn't answer.** The reads that change a node (`BlockingPause`, `BlockingResume` and `CacheFlush`, sent through `call_one` and `blocking_fan`) are tasks like the others. A task that has started goes on to the peer after the caller has given up, and the caller gives up at the call's timeout plus 250 ms counted from when the read was made, not from when its task first ran. On a runtime that is backed up, a pause or a flush can therefore reach the peer and be applied while the caller reports "didn't answer in time" for that node. Before, the caller waited for the real answer. The operations are safe to repeat (a pause is set to end a fixed time from now, so a repeat moves the end by the seconds that passed; a resume ends every pause; a flush empties the cache), so the cost is a second request, not a wrong state. A task that has not started when the caller gives up is not sent.
- **Known limit: `missingNodes` is shared by the requests of a node.** A node has one `Federated` and its list of nodes that didn't answer is a field of it, overwritten by every federated read, so a response can carry the list of another request that ran at the same time (older than this decision). The list is read right after the read, to put in the response's `missingNodes`, by `health` (which folds it into its reasons), and by `heatmap_network` and `slo_parts` to decide whether to ask older nodes again, which costs at most one more read; no write or access decision reads it. Three paths still write it in a second step after the read's own write, the shape the refused range lost: `heatmap_network` and `slo_parts` (after the retry for older nodes) and `queries` (when this node's own log is unavailable); none changes a decision. A range that is refused (more windows than the cap) used to write it in two steps, the nodes that are not connected and then the peers it did not ask, and now writes it in one, so it adds no interleaving of its own. Making the list belong to the request changes the `Backend` trait (the list is read through `missing_nodes()` after the call): left to the owner.
- The people who read the cluster's pages on a replica with few CPUs are served from the blocking pool: one pool thread per read, up to 32 at once.
**Verification:** `clu_004_direct_handlers_never_park_a_runtime_worker` (a runtime of one worker, every direct route, a configuration write, and a group-restricted agent); on two real nodes with one worker, `clu_002_a_wedged_runtime_costs_a_federated_read_its_deadline`, `clu_002_a_wedged_runtime_costs_a_gathered_read_its_deadline` and `clu_004_a_read_on_the_only_worker_gives_up_and_frees_it`; the bridge's tests (the order of answers, a call that never finishes, a wedged runtime and the late call not sent, the cap, a current-thread runtime); and a two-node run on the build VM with `TOKIO_WORKER_THREADS=1` (again for the bytes, with a primary built to pad its time-bucket answers: the 7-day read answers with the primary in `missingNodes`, the `bytes` count goes up, the other reads and DNS go on). The bounds: `clu_002_timeseries_windows_stop_at_the_cap` and `clu_002_the_documented_ranges_are_chunked_in_full` (the windows), `clu_004_a_read_over_the_ceiling_is_not_sent`, `clu_004_a_read_at_the_ceiling_is_sent_in_full`, `clu_002_the_documented_ranges_are_sent_in_full_to_forty_peers`, `clu_004_a_big_read_is_sent_when_the_budget_is_free_and_refused_when_it_is_not`, `clu_004_two_reads_over_the_budget_the_second_is_refused_and_takes_nothing`, `clu_004_a_finished_call_keeps_its_share_until_the_read_is_done_with_its_answer`, `clu_004_answers_held_while_waiting_never_pass_the_budget`, `clu_004_shares_come_back_when_the_caller_drops_a_read_with_answers_waiting`, `clu_004_shares_come_back_when_a_read_times_out_with_some_answers_in`, `clu_004_answers_waiting_when_the_runtime_is_dropped_keep_their_shares_until_the_read_is_done`, `clu_004_shares_stay_with_queued_tasks_after_the_caller_gives_up`, `clu_004_shares_come_back_when_the_runtime_drops_the_tasks`, `clu_004_the_worst_case_never_holds_more_than_the_budget` and `clu_004_reads_started_from_many_threads_never_pass_the_budget` (the bridge; the tests of each path a share takes also check its bytes); the bytes: `clu_004_an_answer_over_the_read_cap_is_dropped_and_the_rest_are_kept`, `clu_004_two_reads_over_the_held_cap_the_second_loses_only_the_excess`, `clu_004_an_answer_turned_away_by_the_held_cap_takes_nothing_from_its_read`, `clu_004_reads_from_many_threads_never_pass_the_caps_on_bytes` (`clu_004_the_caps_on_bytes_are_the_documented_ones` only pins the constants and the arithmetic above), and on two real nodes `clu_004_a_peer_whose_answer_is_over_the_cap_on_bytes_is_listed_as_missing`; the metric: `clu_004_refused_reads_are_a_metric_with_a_closed_set_of_reasons`; and on two real nodes `clu_004_a_timeseries_over_the_window_cap_asks_no_peer`, `clu_002_the_documented_ranges_are_asked_of_a_peer_in_full` and `clu_004_a_gathered_read_over_the_ceiling_asks_no_peer`, and the step for long ranges in `deploy/cluster/e2e.sh`; one critical section for a refused range's `missingNodes`: `clu_004_a_refused_range_lists_the_peers_in_one_step`; the guard: `clu_004_every_federating_backend_call_sits_behind_blocking`, with the scanner's own tests (`clu_004_the_scan_flags_a_call_outside_blocking`, `clu_004_the_scan_ignores_what_is_not_a_call`, `clu_004_the_scan_allow_list_is_exact`, `clu_004_an_allow_entry_hides_only_the_call_it_was_written_for`, `clu_004_the_scan_reads_rust_tokens`, `clu_004_the_scan_finds_the_test_code_of_a_file` and `clu_004_the_federating_methods_are_derived_from_the_bridge`); the log: `clu_004_refused_reads_are_logged_once_a_minute_with_their_count`, `clu_004_refusals_are_counted_exactly_under_concurrency` and `clu_004_a_refused_read_is_counted_for_the_log`.

## ADR-175 — The break-glass policy is visible: a public yes or no, the networks for admins, a label and a Settings note; the default stays through 0.x (Proposed)
**Context:** GitHub issue #63 ("`disable_local_login` does nothing"). With the flag on and `allowed_admin_networks` left at its default (private networks and loopback, ADR-034), a client on a home, Docker, or Kubernetes network still sees the password form and can sign in, so the page looks the same as with the flag off. The cause is the Accepted default, not a defect; the owner decided on 2026-11-18 to keep the default and make the policy visible. The first pass (the ADR-034 amendment) made start-up loud and the docs plain; nothing in the UI or the API said what the form is, or for which networks. The reporter (rowdynl) and nbacheller, who traced both causes and proposed a start-up warning and a Settings note, asked for exactly that.
**Decision:**
- **A public yes or no.** `GET /api/v1/auth/status` gains `passwordLoginRestricted`: `[auth.oidc] disable_local_login` is on. It is global, the same for every client; `localLogin` keeps its meaning (the form is offered to this client). It carries no network. An older server doesn't send it, and the UI reads a missing field as `false`.
- **The networks for admins, on an existing admin-only answer.** `GET /api/v1/users` (admin role; an agent token is refused by AGT-004's table; a token below the admin scope is capped to its role) returns `{ items, passwordLogin }` instead of `{ items }`, with `passwordLogin = { restricted, networks[], coversWholeNetworks, includesLoopback, loopbackIsTrustedProxy }`. No new route: the users answer is where an admin looks at who can sign in how, it is already behind `require_admin`, and an additive field breaks no client. `/system/info` was the other candidate and is not admin-only (viewers and display sessions read it). Because it sits on a route agents cannot call, it is not an MCP tool; the public boolean is readable by agents (it is in `GET /auth/status`).
- **One rule, and what it counts as wide.** A list is *wide* when it has a network that is neither this machine (`127.0.0.0/8` or a part of it, `::1`) nor a single host (`/32`, `/128`): `coversWholeNetworks`. The final review (2026-11-18) found that the first rule, "anything beyond loopback", warned about `allowed_admin_networks = ["192.168.1.10/32"]`, which is what the guide recommends, and so taught people to ignore the warning that matters (the default list). A wide list, and `[]`, are a warning at start-up and a note on the card; a list of this machine and single hosts is information ("restricted to loopback" for nothing but this machine, "restricted to N hosts" otherwise) and has no note; a `/31` is two hosts but a range, so it is wide. `coversWholeNetworks`, `includesLoopback` and the start-up line's wording all come from `wayline_api::auth::{covers_whole_networks, includes_loopback}`, so the log and the page cannot disagree; a test compares them over thirteen lists (the default, loopback, a host, hosts v4 and v6, loopback with a host, a `/31`, a host with a `/24`, everything, a `/7` around loopback, `::1/64`, a v4-mapped loopback, and `[]`) and three proxy lists. `networks` is the configured list as `address/prefix`, in order, while the flag is on; with the flag off the block says `restricted: false` and nothing else is meaningful (the unused list is not reported).
- **The sign-in page.** With the flag on and the form offered: the separator reads "or, as an admin on a trusted network, with a password" (when there are provider buttons), and a muted line under the form says "Password sign-in is limited to admins on trusted networks. Use it when your sign-in provider is down." A client outside the list sees what it saw before ("Password sign-in is turned off on this server."). No "break-glass" in the UI.
- **Settings, Users (admin only).** A "Password sign-in" card, only while the flag is on: the networks, an "Includes whole networks" note ("not just the machines you name") when the list is wide, a plain "nobody can sign in with a password" when the list is empty, a `trusted_proxies` reminder for a list that names this machine (`includesLoopback`) while `127.0.0.1` is inside no `trusted_proxies` network (`loopbackIsTrustedProxy` false: the same `in_network` test `remote()` applies to a proxy's peer address, so an ingress network does not count; a hint, since this node cannot tell whether a proxy exists, and a proxy that connects over `::1` is not looked for), and where to change it (`allowed_admin_networks` under `[auth.oidc]`, restart) with a link to the guide.
- **The default stays through 0.x.** ADR-034's default is unchanged. Before v1.0 the owner may decide to tighten it; if so, one release warns first ("`allowed_admin_networks` is not set; the default becomes loopback-only in a later release") and the change is a superseding ADR with a release-note line.
**Alternatives rejected:** a loopback-only default now (it silently ends password sign-in for every existing user of the flag on upgrade, discovered only when the provider is down; it does not help behind a proxy on the same host, where every browser is loopback; and in Docker and Kubernetes the server rarely sees `127.0.0.1` from outside the container); the networks in the public status (it tells any visitor where an admin password is accepted); a new `GET /auth/policy` route (an extra operation to keep agent-ready, for data that fits an existing admin answer); the detail on `/system/info` (readable by viewers and wall displays).
**Consequences:**
- OpenAPI and the UI types change additively (`AuthStatus.passwordLoginRestricted`, `UserList`, `PasswordLogin`); `GET /users` clients that read `.items` are unaffected.
- Mixed versions: a new UI on an older server shows nothing new (missing fields read as "not restricted" and "no block"); an older UI on a new server ignores the fields.
- A Helm resolver pod, where nobody signs in, carries the same fields; nothing there reads them.
- Credit: nbacheller and rowdynl (issue #63).
**Verification:** `api_004_status_says_when_password_sign_in_is_restricted`, `api_004_the_policy_detail_is_admin_only`, `api_004_the_policy_reports_single_hosts_and_the_loopback_proxy`, `api_004_a_list_of_single_hosts_is_information`, `api_004_the_loopback_hint_follows_the_trusted_proxy_list`, `api_004_the_start_up_line_and_the_policy_agree`, the committed OpenAPI test, and the Playwright tests `api_004 the sign-in page says when password sign-in is restricted` and `api_004 settings shows where password sign-in is allowed`.
**Amended 2026-11-19 (hand-off 20; amendment Proposed):** the log hints at the mistake the Settings card can only guess at. When the TCP peer of a request is loopback, the request carries `X-Forwarded-For` or `Forwarded`, and the peer is not inside `[api] trusted_proxies`, `remote()` returns the peer exactly as before (which address is believed, `trusted_proxies` handling, the break-glass default, sessions and tokens are untouched) and logs one INFO line, at most once in ten minutes per process (one `AtomicU64` with the last time, like the federated reads' refusal line; no new dependency): requests from that address carry a forwarded-address header but `[api] trusted_proxies` doesn't list that proxy, so client addresses are taken as the proxy's; list it to restrict by client. The final review (F1) found that a proxy that sends only the standard `Forwarded` header would be given that advice wrongly: `remote()` reads a listed proxy's client only from `X-Forwarded-For` and never parses `Forwarded`, so listing such a proxy would stop the line and leave every client looking like the proxy. A request with `Forwarded` and no `X-Forwarded-For` therefore gets a different line from the same limiter: this node reads client addresses only from `X-Forwarded-For`, so they are taken as the proxy's whatever `trusted_proxies` says; make the proxy send `X-Forwarded-For`, then list it. (Teaching `remote()` to read `Forwarded` would change which address is believed, which this amendment does not.) The line names the peer (the connection's own address) and never the header or any address in it: the header is whatever the sender wrote, and copying it would let a client write the log. Only loopback peers get it: a LAN host that sends the header itself is not a proxy, and a line for it would be noise about a spoof attempt. Verification: the `api_004_*hint*` tests (one line for a burst and one more after ten minutes, with a clock the test moves; none for a listed proxy, a non-loopback peer, or a request with no forwarded-address header; never the header's value; `remote()`'s answer the same in every case).

## ADR-176 — The Get started page, README and running guide lead with the native install for a Raspberry Pi or Linux; the Docker Compose bundle stays supported and is the Docker path (Accepted)
**Context:** user feedback, and the owner's direction of 2026-11-18: the Get started page's Raspberry Pi tab led with the Docker Compose bundle, so someone who only wants Wayline on a Pi or a Linux machine had to install Docker first. The other path was already there and tested: `deploy/systemd/install.sh` downloads one static binary, checks its signature and checksum, installs a sandboxed systemd unit and a starter config, and has a guided setup (OPS-001, DOC-001, T7.6) and an uninstall (OPS-004, T9.21); `deploy/systemd/e2e.sh` runs it end to end in CI. OPS-004 (`spec/01`) named the two paths the other way round: "the same image via Docker/Podman Compose (primary path); a static binary + systemd unit + install script (secondary path)". The docs and the page were reordered; the requirement text was not, and nothing recorded the switch.
**Decision:**
- **What leads.** The Get started page (its first and default tab; `#pi` and `#native` open it), the README quick start, and `docs/running.md` "Raspberry Pi and Linux" lead with the native install. The Docker Compose bundle follows as the Docker path, for anyone who already runs Docker (on the page, under Docker; `#compose` and `#docker` open it).
- **What stays.** The Compose bundle (`deploy/compose/`), its image, `deploy/compose/e2e.sh`, and support for it. CI keeps testing both paths (the `native` job runs the Compose bundle and `install.sh` with the systemd unit). Nothing about the binary, the config or the defaults changes: the installer still installs the latest release unless `--edge` is given, and Compose still pulls `:latest` unless `WAYLINE_TAG` says otherwise.
- **The requirement.** OPS-004 now reads: "Raspberry Pi / Linux: a static binary + systemd unit + install script (primary path); the same image via Docker/Podman Compose, and on Kubernetes (OPS-002), are supported alternatives." That is the old text with the two paths' labels exchanged and Kubernetes named as an alternative; nothing it required is dropped (the Compose bundle stays in CI), and `docs/v1-requirements.md` is regenerated from it.
- **Relation to ADR-004.** ADR-004 (Accepted) puts the OCI image and the Helm chart in Tier 1, the static binary + systemd unit in Tier 2 (also `spec/08` §1), and says the Pi runs the image. This ADR changes which path is recommended on a Pi or Linux machine, not what is built, tested or released first: both paths are tested in CI. The owner approved it as an amendment, not a re-tiering, and the pointer is the whole amendment: ADR-004 and `spec/08` §1 each carry one "Amended by ADR-176" line, and their text and the tiers are unchanged.
**Alternatives rejected:** keeping Compose first and adding native as a second tab (what the feedback was about); calling Compose "advanced" or dropping it (many people run Docker or Podman already, and the bundle is the tested Docker path); changing the requirement without a record of why.
**Consequences:**
- More first installs run `install.sh`, which on Ubuntu changes the machine's resolver. The installer's wait for port 53 to be free before it starts the service, and the systemd e2e step's record of who holds port 53 when it fails, were added after a CI run in which the service could not bind port 53 and the log did not say who held it; more first installs make them matter more.
- Documentation and page order, the wording of OPS-004, and one "Amended by" line each in ADR-004 and `spec/08` §1: no code, schema, API or image changes, and nobody on Compose has to move.
- The owner approved this on 2026-11-18, with the decision "Go with native first" for the Get started page and the guides; the OPS-004 wording above follows from it.
**Verification:** `python3 site/build.py --check` (the page, the guides and every link in them), `python3 spec/trace.py --check` (the OPS-004 row of `docs/v1-requirements.md`), and the CI `native` job, which runs both paths: the Compose bundle (`deploy/compose/e2e.sh`) and the installer with the unit (`deploy/systemd/e2e.sh`), with `deploy/systemd/guided-e2e.sh` and `deploy/systemd/portwait-test.sh` for the installer's answers, its wait for port 53 and its single start.

## ADR-177 — Trust follows manifests in order: a node takes CAs only from a manifest no older than the one it last took them from (Proposed)
**Context:** ADR-066 moves the trusted CAs in steps carried by the primary's signed manifests, and every step is a new `(epoch, seq)` (the bundle is part of the manifest's metadata, so a step always publishes a new version). A node took the bundle of any manifest that verified against the CAs it trusts now and kept one of them, and it did so before it compared the manifest's version with what it had applied: a node that can't apply a version must still follow the CA steps, or the rotation never completes. But manifest frames are accepted from every authenticated peer, the newest frame from any stream replaces the last, and a node that was the primary keeps sending its last manifest on every stream after it steps down. So an older manifest that still verified could move trust backwards. After the retire, the switch's manifest (`[new, old]`, signed by the new CA) made a node trust the retired CA again until the primary's next change; in the trust phase, the manifest from before the rotation (`[old]`) made it drop the CA being added, and the key it held for that CA (`ca-next.key`) was deleted with it. A failover during a rotation and the old primary's return did it with no attacker at all. Found by reading the code in the 2026-11-18 review of the CA rotation race (no incident).
**Decision:**
- A node takes the CA bundle of a manifest only when (1) the manifest's epoch isn't older than the epoch the node knows, and (2) its version, epoch first and then seq, isn't older than the version of the manifest it last took its CAs from. The same version is taken again: a manifest sent again finishes a step a crash cut short, and a primary that published a version, crashed before it recorded it, and published that version again is followed.
- The version is kept beside `ca.crt`, in `ca.version` (`{"cluster_id", "epoch", "seq"}`). The trust change writes it itself, after `ca.crt`, under the lock the CA key files already share (the key share and the trust change). It is written for every manifest whose CAs are taken, also when the bundle doesn't change, so a node with no mark (upgraded from a build without one) or with one a crash left behind (after `ca.crt`, before the mark) has the current version once its next manifest arrives. No file means no mark, and the first manifest is taken as before: existing nodes upgrade with no migration, and an older build ignores the file. A file that can't be read or parsed counts as no mark too: the rule fails open on purpose, so a damaged file never stops trust from moving (availability over strictness), and the next manifest taken writes a good one.
- The mark belongs to its cluster. A mark with another cluster's ID is no mark, and `cluster init` and `cluster join` remove one left in the directory, so a node that left a cluster and joined another (with an older build in between, which doesn't know the file, or not) is never held back by the first cluster's versions. A backup (ADR-063) holds no `cluster/` directory, so a restore brings no mark.
- A manifest refused this way isn't applied either (it is older than one the node has taken already). That holds for a replica's follower and for a witness's trust follower (`follow_trust`). It is one line at `debug` each time, since a replay can repeat it. Trust is still taken before configuration is fetched or applied.
- No wire, manifest, key-share or election change.
**Not done (left to the owner):**
- A node that stops being the primary still sends its last manifest. Every receiver that hears its Hello learns the newer epoch first (a former primary is a voter, and the Hello comes before the manifest on the stream), so it now refuses that manifest for trust as it already did for configuration. Clearing the head on step-down is likely safe but wasn't proven against the whole set of cluster end-to-end scripts.
- Taking a manifest only from the node its signed `primary` names: no node relays another's manifest (a node sends only the head it published itself), so it would break no catch-up, but it wouldn't stop a former primary from sending its own last manifest either, only a member replaying one it received.
- The registry and failover mode a witness keeps from the manifests are not ordered by this: an older manifest still replaces them.
- Telling apart two manifests of one version (follow-up, designed, not built): `ca.version` would also hold a digest of the bundle taken, and at an equal version a node would take only that same bundle. Crash repair still works (the manifest sent again carries the same bundle); a primary that publishes a version again with other content after a crash is followed one version later, and a rotation makes a new version at every step.
**Consequences:**
- A manifest of an older version can no longer re-trust a retired CA, undo a rotation step, or delete the key of the CA being added.
- Two different manifests of the same version can't be told apart: the equal version is taken, so either one moves trust. That happens only if the primary publishes a version and then crashes, or fails to save `published.json` (a failed save is only a warning), before it records it, and publishes that seq again with other content, a rotation step having run in between. Someone who holds both signed manifests can then move every node between the two bundles until the next version. It needs a crash or a failed save during a rotation, and both signed manifests. The digest above would close it.
- A primary whose versions go backwards (same epoch) can't move trust until its seq passes the mark of the others, as it already can't move their configuration, and a rotation waits; DNS is unaffected. Triggers: its data directory put back from an older copy, or its `cluster/published.json` lost or unreadable (for example a full disk and a restart), after which its seq starts again low (from what it last applied as a replica, if anything). Recoveries: (a) promote another node, since a new epoch beats any seq; (b) where no other node can be promoted, stop each of the other nodes, delete its `cluster/ca.version` and start it again. That is safe: with no mark, the next manifest is taken. Configuration still needs the promotion, or the primary's seq to pass what each node applied.
- One small file per node, written once for each manifest taken. Manifests come with configuration changes.
- Mixed versions: an older build ignores the file and doesn't move it, so after a downgrade and an upgrade the mark is behind the node's trust (never ahead, unless the cluster's versions went backwards meanwhile): it holds nothing newer back, and moves on with the next manifest.
**Verification:** in `crates/wayline-cluster/src/net_trust_tests.rs`, `clu_001_trust_is_not_taken_from_an_older_manifest`, `clu_001_follow_ignores_the_cas_of_an_older_manifest` (and doesn't apply it), `clu_001_follow_trust_ignores_the_cas_of_an_older_manifest`, `clu_001_the_same_version_again_is_taken_and_mends_a_crash`, `clu_001_a_trust_mark_from_another_cluster_is_ignored`, `clu_005_a_new_epoch_moves_trust_though_its_seq_is_lower` and `clu_001_a_node_without_a_trust_mark_starts_one_with_its_next_manifest`; `clu_001_a_new_identity_starts_without_a_trust_mark` in `node.rs`. `deploy/cluster/rotate-e2e.sh` shows the rotation still completes (the happy path only).

## ADR-178 — A node that grants a pre-vote to a node that sorts before it gives that node the round, so two candidates rarely split the vote, and with three voters don't, short of a lost or badly delayed message, a restart, or a disagreement over the epoch (Proposed)
**Context:** `deploy/cluster/gitops-failover-e2e.sh` kills the primary of three eligible nodes (three voters), so two replicas can lead. Of the 79 CI jobs that reached that step, 65 had a new primary at the next epoch after 15 to 16 s, 12 needed a second round (30 to 35 s), and 2 needed a third (49 to 50 s), which failed the script's 45 s limit. The VM study had 2 of 48 runs at two rounds. `spec/12` §10 promises a new primary within 30 s. There was jitter (the caller draws `jitter` in 0 to 7.5 s on every step and passes it to `tick`), but:
- **It never applied to the first attempt.** While the primary lives, a replica's retry time is long past, so the replica sends its pre-vote on the first tick of its election loop (every 250 ms) after it is free to stand. Both replicas are freed at the same moment. The lease ends when the same renewal is 15 s old on both, and under the GitOps authority the hold-back ends when the dead primary's last heartbeats, on two streams opened 10 to 20 ms apart, are 15 s old.
- **The scripts start the replicas back to back, so their loops tick almost in step.** In the 48 kept runs of the VM study, the two replicas' tick phases were 0 to 34 ms apart, median 8 ms (read from the times both logged `automatic failover on`, which the loop logs on a tick). Independent phases would spread over 0 to 125 ms. The only two runs there that needed a second round had the two smallest gaps, 0.4 and 0.8 ms. In one of CI's three-round failures, both replicas logged that line in the same microsecond.
- **Pre-votes less than about one message delay apart cross.** Each node grants the other's (a pre-vote binds nothing), both ask for real votes, each votes for itself, and neither has a majority. Each one's own vote is a 15 s lease on its ballot, so the other's next request is refused until that lease ends (the fencing rule): a split costs a full lease.
- **The retries run on the same tick grids.** The jitter is rounded up to the next tick, so two retries in one tick can split again.

**Measured:** `crates/wayline-cluster/tests/rounds.rs` runs the real `Elector` on every node, driven as `failover::run` drives it. Each node's loop steps on its own 250 ms grid and on every reply, with the hold-back from heartbeats, the jitter drawn on every step, an fsync (0.5 to 5 ms) before a changed ballot leaves, and an explicit one-way delay (50 µs plus an exponential). The primary is killed 0.1 to 0.6 s after the replicas get the cluster key, as in the scripts. The replicas' phases are within 30 ms of each other (as measured); the mean delay is the model's one free parameter.
- Before this decision, at a mean of 6 ms, 18.3 % of 200,000 GitOps failovers (three voters) needed a second round (CI: 17.7 %), at 0.5 to 1 ms 3 to 6 % (the VM: 4 %).
- Every first pre-vote went out on the step that found its node free to stand.
- A split happened only when the two candidates' first pre-votes were less than 30 ms apart (three voters): 34 % of the runs under 1 ms apart split, 15 % of those 10 to 30 ms apart, and none of the 1,316 runs further apart.
- The model's third round (0.15 % at the calibrated point, up to 0.8 % with fully aligned ticks) is below CI's 2 of 79 (2.5 %, a 95 % interval of 0.3 % to 8.8 %), so the CI count is either an unlucky draw from the aligned case or the sign of something the model leaves out (epochs in heartbeats, the server's own processing time, runner-wide stalls).

**Decision:**
- A node that **grants a pre-vote** to a candidate whose node ID **sorts before its own**, for the epoch it would stand for itself or a newer one, gives that candidate the round:
  - a pre-candidate stands down (it becomes a follower) and may stand again `ROUND_MS` (2 s) later. It does not wait for the retry time it set when its attempt started (`LEASE_MS / 3` plus the jitter, 5 to 12.5 s after that start);
  - a follower doesn't stand for `ROUND_MS` from then on, or until a later retry time it already had (`next_try_ms` is pushed, never pulled forward).
- So giving a node the round costs the giver that round and no more.
- A node that grants a pre-vote to a node that sorts after it, that refuses one, or that grants a real vote isn't affected. Neither is a candidate (it has voted for itself) or a primary.
- Nothing else changes: the reply is the ballot's as before, and a pre-vote still changes no ballot. One vote per epoch, the refusal of candidates behind, the lease and its margin, majority, pre-vote, epochs, the wire, and the registry are unchanged. The first attempt is still made at once, and the jitter and the back-offs after a round that times out are as before.
- REQ: CLU-005, in `Elector::on_ask` / `give_way`.

**Why it is safe (any number of voters):** safety never depended on when a node stands.
- Two primaries in one epoch are prevented by `Ballot::decide`, the leases and `MARGIN_MS`, which this doesn't touch.
- The change moves only when a node next stands, and drops a pre-vote that hasn't become a vote.
- The giver's retry can now come earlier than its own retry time (in the unit test, 3.01 s instead of 13.499 s). It is still at least `ROUND_MS` after its attempt began, which the code before this decision already allowed after a round that timed out with no jitter.

**What it guarantees: no split when neither candidate can win without the other**, short of a lost or badly delayed message, a restart, or a disagreement over the epoch (listed below). That covers three voters (the two candidates and the dead primary, as in the e2e), and four voters with one dead (each candidate needs every other live node). A split needs both candidates to vote for themselves, so here each must have the other's pre-vote grant before the other's real request arrives. Take the one that sorts after (B):
- If B grants A's pre-vote as a pre-candidate, it stands down.
- If B grants it as a follower, it doesn't start for 2 s.
- In both cases, by the time B stands again, A's pre-vote round is over: A has voted for itself (and refuses B), or has given up.
- If B is already a candidate, it refuses A, and A can't vote for itself without B's grant.

So with three voters, or four with one dead, a second round needs one of:
- a message delayed past a round (2 s), or lost;
- a restart;
- or the two candidates asking for different epochs (a node doesn't give way to a request for an older epoch than the one it would stand for).

**What it only reduces: more voters.** When a candidate can reach a majority without the other, a split stays possible. With three eligible nodes and two witnesses (five voters, majority three), and the primary gone:
1. The higher candidate collects the witnesses' pre-votes and votes for itself before the lower one's request reaches it.
2. It then refuses that request, so it never gives way.
3. The lower one collects the same witnesses' pre-votes (they bind nothing) and votes for itself too.
4. The witnesses' real votes go one each way, two votes each, and a lease passes before the next round.

What decides it is how the majority is made up, not how many candidates there are: four voters with one dead and three candidates don't split (with the same exceptions as three voters), while five voters with two candidates can. The same holds for five eligible nodes with some in maintenance or holding back under GitOps.

**Measured after it**, on the same seeds (200,000 each; mean / p99 / worst seconds to a primary after the kill):

| Scenario (voters) | Before: 2 rounds / 3+ | Before: mean / p99 / worst | After: 2 rounds / 3+ | After: mean / p99 / worst |
|---|---|---|---|---|
| GitOps, the scripts' timing (3) | 18.3 % / 0.148 % | 16.2 / 34.5 / 103.0 | 0 / 0 | 13.0 / 15.2 / 15.3 |
| Three eligible, the scripts' timing (3) | 18.5 % / 0.153 % | 15.3 / 33.8 / 69.2 | 0 / 0 | 12.1 / 15.2 / 15.3 |
| GitOps, independent phases (3) | 3.05 % / 0.026 % | 13.5 / 31.5 / 66.3 | 0 / 0 | 13.0 / 15.2 / 15.3 |
| Three eligible + two witnesses, the scripts' timing (5) | 12.4 % / 0.071 % | 15.0 / 33.7 / 67.1 | 2.3 % / 0.001 % | 13.2 / 30.5 / 45.5 |
| Three eligible + two witnesses, independent phases (5) | 1.91 % / 0.014 % | 13.1 / 30.2 / 53.2 | 0.38 % / 0 | 12.9 / 15.2 / 37.9 |
| Five eligible, the scripts' timing (5) | 24.2 % / 2.06 % | 17.2 / 45.2 / 117.2 | 4.0 % / 0.069 % | 13.5 / 30.1 / 56.4 |
| Five eligible, independent phases (5) | 3.8 % / 0.10 % | 13.4 / 29.9 / 116.4 | 0.74 % / 0.003 % | 12.9 / 15.2 / 45.7 |

Notes on the table:
- With three voters, 0 of 200,000 runs needed a second round (a 95 % upper bound of 1.5 × 10⁻⁵).
- A single candidate (two eligible nodes and a witness, three voters, `failover-e2e.sh`) always took one round, before and after.
- The partition simulator (`tests/sim.rs`, 3 to 5 voters) still passes. It prints how many schedules took 10 s or more to recover after healing, but doesn't assert it.
  - At CI's 10,000 schedules that count went from 3 (a pre-candidate keeping its own retry time) to 8 (the round-only wait). That isn't significant: one generator drives each schedule's delays, drops, jitter and chaos, so any change re-randomises every schedule (two-sided p ≈ 0.23).
  - At 100,000 schedules on the same seeds (`f2el_r4`): main had 249 (worst 32.6 s), the earlier form 47 (worst 16.45 s), and the round-only wait 52 (worst 16.45 s). Giving way cut that tail about five-fold, and the two forms of it don't differ.
- There is one real mechanism left, at any voter count: a pre-vote grant delayed by more than `ROUND_MS` plus the giver's tick lag can still let two candidates cross and split. The simulator exercises it (it delays 5 % of its messages by up to 3 s); `rounds.rs` can't (its delays average 6 ms). Each occurrence costs one lease. In production it needs an RPC stall of about 2 s (TCP retransmits, an overloaded Pi). It is not a safety issue.

**What it costs: a lower node that can't win.** A node that keeps granting pre-votes to lower nodes that can't win is held back after each one: for a round (2 s, plus the next tick of its loop) as a follower or as a pre-candidate that stands down. `rounds.rs` builds the case, with only one node, H, able to win once the primary is gone (200,000 seeds each; mean / p99 / worst seconds after the kill, before → after):

| Scenario | the scripts' timing | independent phases |
|---|---|---|
| `Cut4`: four voters, L and X sort before H, the L-X link cut | 12.5 / 15.3 / 24.5 → 14.5 / 19.3 / 27.1 | 12.5 / 15.3 / 24.6 → 14.0 / 17.5 / 26.1 |
| `Star5`: five voters, three lower leaves that reach only H | 12.9 / 15.2 / 24.4 → 14.9 / 20.1 / 34.6 | 12.9 / 15.2 / 24.4 → 14.6 / 19.3 / 34.6 |

- H is elected in every run, so the election is delayed, never stopped. The lower nodes' asks follow their own jitter, redrawn on every step, so each further delay is a fresh draw.
- With the scripts' near-lockstep ticks, all of them are freed together, so H's first attempts are often spoiled; each spoil costs H a round.
- The test's bound is `LEASE_MS` plus twenty spoiled attempts of a round and a tick each (60 s).
- `Star5`'s worst case, 34.6 s, is above `spec/12` §10's 30 s (see "Spec and tests").
- **In an earlier form of this decision**, a pre-candidate that gave way kept its own retry time (5 to 12.5 s after its attempt started). That took 17.4 / 32.6 / 62.0 and 14.6 / 26.6 / 57.0 (`Cut4`), and 17.4 / 33.8 / 64.3 and 15.0 / 26.8 / 50.3 (`Star5`) on the same seeds. Every split rate in the table above is the same either way.

**Spec and tests:** with three voters the worst case in the model is one round, 15.3 s after the kill (mean 13.03 s), so `spec/12` §10's 30 s holds and stays as written. In the partial-partition cases above (`Star5`: lower nodes that can't win), the model's worst case is 34.6 s against 24.4 s on main, which exceeds that 30 s; the promise was written for a plain kill, and the spec isn't changed. `gitops-failover-e2e.sh` (three voters) keeps its 45 s limit, and its comment now says why: one round that splits for a reason the model doesn't have still passes.

**Consequences:**
- In a tie, the node with the lower node ID becomes primary (`docs/running.md`, the Cluster guide). The ID is the first 16 hex digits of the SHA-256 of the node's key, so the tie always goes to the same node, and that can't be configured.
- If that lowest-ID node is systematically slow (for example a Pi whose SD-card fsync takes more than 2 s), it takes every tie and can time out its own real round, which then costs a lease. The hazard existed before; now it falls on the same node every time.
- A node that keeps granting pre-votes to lower nodes that can't win (they reach it but not a majority) is held back after each one, as measured above. Its attempts are delayed, never stopped (any number of voters). An eligible node could ask over and over on purpose to hold higher nodes back, but it holds the cluster key and could already stand and win (ADR-154's trust note), so this widens nothing.
- With more than three voters a split is still possible, now and then (see the table): left to the owner. A wait that grows after a split round would make the third round rarer still.

**Alternatives rejected:**
- A random wait before the first attempt (Raft's randomized timeout). With loops that tick in step, two waits land in the same 250 ms tick with a chance of about 250 ms over the range, so a range short enough not to slow every failover (adding about a third of it on average) doesn't separate them.
- A finer tick, or a wake-up at the retry time: more wake-ups, and still a slower first attempt.
- Fixed delays by rank: a node waits whenever a lower one is dead, and the `Elector` doesn't know which voters are eligible.
- Widening the e2e limit, which would only hide the split.

**Verification:**
- `clu_005_crossed_pre_votes_elect_the_lower_node_in_one_round`, `clu_005_a_follower_gives_a_lower_node_whose_pre_vote_it_grants_a_round` and `clu_005_giving_way_costs_the_giver_one_round` (unit tests).
  - The first one's lease check fails when the follower's lease check is taken out of `tick`.
  - The third one fails when a pre-candidate keeps its own retry time.
- `clu_005_a_failover_with_two_candidates_takes_one_round` (three voters), `clu_005_four_candidates_split_the_vote_far_less_often` (five voters) and `clu_005_two_candidates_with_two_witnesses_split_less_often` (five voters): they fail before this decision and pass after.
- `clu_005_a_failover_with_one_candidate_takes_one_round`.
- `clu_005_a_lower_node_that_cannot_win_only_delays_the_election` (`Cut4`, `Star5`).
- `clu_005_failover_timing_never_elects_two_primaries`: adversarial delays up to 3 s, up to 5 % lost, all seven topologies.
- `tests/sim.rs`.
- `gitops-failover-e2e.sh` on real processes, against the base binary: on the build VM, 2 CPUs per cluster, two clusters at once with the binaries alternating, 21 runs each. The new binary needed one round in 21 of 21 (14 to 16 s). The base binary needed one round in 20 and two in 1 (36 s). All 42 passed.
- `failover-e2e.sh` and `deploy/cluster/e2e.sh` pass on the new binary.
- Twenty runs can't show a rate of 10⁻⁴; the simulation is the proof.

## ADR-179 — A credential file on an alert destination made through the API is set by an administrator, in a folder meant for secrets (Proposed)
**Context:** an alert destination can name `token_file` (ntfy, Gotify) or `password_file` (email). The node reads the file when it sends and passes what it holds on: as a Bearer token or in Gotify's URL to the destination's address, or in the login to the mail server. Destinations made through the API and the UI (T9.6, an override kind of ADR-069) needed the operator role (agents: `config:write:alerts`), and nothing said which file one could name. So the choice of a file, and of where its content goes, was open to a role that isn't trusted with the node's secrets: backups, users and the cluster's keys are an administrator's. Found in a code review on 2026-11-19.
**Decision:**
- **Who.** Only an administrator adds or changes an alert destination made through the API that names a credential file, before or after the change: an admin's own sign-in (a session or HTTP Basic) or an admin-scoped API token. An agent token never counts as one, whoever owns it and whatever else it may do (an admin's token that also holds `cluster:admin` included): a credential file is the kind of secret a backup holds, and agents can't download backups either. A token for MCP from the sign-in provider (ADR-071) is an agent token too.
- Anyone else gets 403 `forbidden` naming the field, with the hint "Setting or changing a credential file needs an administrator", and a dry run is refused the same way. They keep every destination without a credential file, may delete any destination (that only takes something away), and may send a test to any (it goes where an administrator chose).
- The check runs where the write is planned, on the node that applies it, against the destination in effect (the files' or the API's), before anything else in the body is checked. A write forwarded from a replica carries whether the entry node found the caller to be an administrator (`by_admin`). The primary trusts the entry node for that as it already does for who the caller is (ADR-054: members authenticate each other with mTLS, and an ephemeral member can't forward writes), so the flag gives a member nothing it couldn't do before. A write from a node that doesn't send the flag is not an administrator's.
- Every route that writes an alert destination goes through this: `PUT`/`DELETE /api/v1/alerts/destinations/{name}`, their dry runs, and a replica's forwarded write. There is no other: no bulk or import route, and no MCP or plan tool writes one (an MCP tool calls the REST routes with the credentials its request came with).
- REQ: OBS-010, API-002, in `credential_guard` (`api_backend.rs`), `ManagedWrite::by_admin` and the forwarded `Write::Managed`.
- **Where.** The file is an absolute path, written without `.`, `..` or empty parts, under one of three folders: `/run/secrets/` (Docker and Compose secrets, the documented and UI-suggested place), `/etc/wayline-secrets/` (the Helm chart's `secretMounts`), or `<data_dir>/secrets/` (for a native install, or anything else). These are where a file is put to be a secret for a service; the data directory itself (the state database, the cluster's keys, the setup token) and the rest of the filesystem are not. The rule bounds where a file may be, not which secret it is: `/etc/wayline-secrets/` also holds the chart's other mounts (an OIDC client secret, for one), and on a Compose host `/run/secrets/` can hold other services' secrets. `/run/secrets/kubernetes.io/` is excluded: Kubernetes puts the pod's service-account token there. The path is compared by components (`/run/secrets-x` is not under `/run/secrets`), as written and then with its links followed as far as it exists against the folders with theirs followed: a Kubernetes Secret mount's own links (`key -> ..data/key`) stay inside and pass, a link that leads out of the folder is refused (also when its target isn't there yet), and a file that doesn't exist yet passes on its path alone, so an administrator can create it afterwards. In `secret_path.rs`; one rule for both places below.
- **At write time,** every API write of an alert destination that names a credential file, an administrator's included, is refused otherwise with 422 `invalid_config` naming the field and the folders. The message is the same whatever is at the path (nothing read from a file, and no difference between a file that is there and one that isn't), and an operator gets the 403 first.
- **At use time,** every destination in effect that names a credential file is held to the rule unless it is equal to one that this node's own sources define: its config files and, on a node that takes the cluster's configuration from Git, the commit in use (`<data_dir>/cluster/git-shared.toml`). The merged configuration doesn't keep where an entry came from, so the node asks the other way round: what its administrators wrote stays as written, and everything else is checked. That covers a destination made through the API on this node (stored by an older version, or restored from a backup), an API override of a file's destination (not equal to the file's), a destination this node took from another (a replica's Send test, and a primary promoted after a failover, whose configuration is its files plus the cluster's last manifest), and a primary pinned to a version, whose destinations come from an earlier version of its own configuration. A destination held this way is not used: its file isn't read, alerts aren't sent to it, its test send answers why, and the node logs one warning naming it each time the configuration changes (not at every check), with the reason shown as its last delivery on the Alerts page. The check fails closed: if it can't run, no destination with a credential file is sent until it does (one warning); a part of the path that can't be looked at is refused; and if the config files couldn't be read at start-up (the running configuration then stands in for them, API entries and all), nothing counts as the node's own until a reload reads them (one warning). The files are stored before the configuration made from them on every reload, so a check that reads the new configuration also reads its files. Nothing is read from `state.db` for it.
- **The cost:** on a node that follows another, a destination from the primary's config files whose file is outside the folders, and which this node's own files don't define the same way, isn't sent from here: a replica's Send test refuses it, and after a failover the new primary doesn't send to it, until its file moves into a folder or that node's own files define it the same way. While the cluster is pinned, an administrator who edits a config-file destination whose file is outside the folders stops it being sent until the pin ends (the pinned version still has the old definition). With the Helm chart every pod mounts the same ConfigMap (`statefulset.yaml` and `resolvers.yaml` both mount it at `/etc/wayline`), so such a destination is equal there and unaffected.
**Not covered:** destinations in this node's config files, the Helm values or the Git commit in use (whoever writes those controls the node), which keep any path; an administrator (trusted with the node's secrets already); a user of the host who can write or link files into one of the folders (they control what the folder holds); a destination stored before the upgrade, by a role below admin through an older version, that names another secret *inside* one of the folders (it passes the rule: see Upgrading); on a node whose own resolver is Wayline, anyone who may add local names or forwards can change where an `http://` destination's host resolves, so a token sent over `http://` can reach that address (`https://`, `smtps://` and STARTTLS are protected by certificate checks; prefer `https://` for a destination with a credential file; whether to refuse `http://` there is left to the owner).
**Consequences:**
- An admin's agent token (or a token for MCP from the sign-in provider) can no longer add or change a destination with a credential file; the admin's own sign-in or an admin-scoped API token can.
- An administrator can no longer name a credential file outside the three folders through the API or the UI, including when overriding a destination of the config files whose file is elsewhere (change it in the files, or move the file into a folder).
- **Upgrading:** a destination made through the API whose file is outside the folders stops sending after the upgrade, on every node that runs this version; the node logs which one and the Alerts page shows why, until an administrator saves it again with a file inside a folder. Destinations in the config files are unaffected. After upgrading, review the destinations made through the API that have a credential file (the Alerts page, or `GET /api/v1/config/entries?kind=alert_destination`), and look in the audit log for `alert_destination.put` by actors that weren't administrators.
- Mixed versions: an older primary applies a forwarded write without these checks (the node that applies the write decides, so the rules hold once the primary runs this version); a primary that runs it refuses an administrator's credential-file change that an older replica forwards, until that replica is upgraded or the change is made on the primary.
**Verification:** `obs_010_only_an_admin_sets_a_credential_file` and `obs_010_only_an_admin_changes_a_destination_with_a_credential_file` (the real routes, sign-in and backend: operators, an operator's and an admin's agent tokens, dry runs, an address, account or file change, deletes); `obs_010_a_write_says_whether_an_administrator_made_it` (which callers are an administrator); `obs_010_a_forwarded_write_says_whether_an_admin_made_it` (the flag on the wire, and a write from an older node) and `obs_010_a_forwarded_write_from_a_non_admin_is_refused` (the primary's `forward::apply`, dry run or not, nothing stored); `obs_010_an_operator_cannot_override_a_file_destination_with_a_credential_file`; `obs_010_credential_files_must_be_in_a_place_for_secrets` (a table of refused and accepted paths through the route) and `obs_010_a_link_that_leaves_a_secrets_folder_is_refused` (a Secret mount's links, links out to a file, through a folder, dangling); `obs_010_a_stored_destination_outside_the_secrets_folders_is_not_used` (a stored entry isn't read or sent to, says why; the files' destination with the same file still sends), `obs_010_a_replica_does_not_send_an_unchecked_destination` (a replica's Send test: an older primary's API entry and a primary's file entry this node lacks are held; one this node's files define the same way sends), `obs_010_a_promoted_primary_does_not_send_an_unchecked_destination` (through the alert task), `obs_010_an_api_override_of_a_file_destination_is_held`, `obs_010_a_git_commits_destination_counts_as_the_nodes_own`, `obs_010_without_its_files_a_node_holds_every_credential_file` (the start-up fallback, through `server::files_at_start`), and `obs_010_refused_are_destinations_not_the_nodes_own_outside_the_secrets_folders` (the dispatcher's list, logged once per configuration, failing closed when the check can't run); `obs_010_refusals_and_the_audit_log_hold_no_file_content`; and the helper's `obs_010_a_credential_file_is_under_a_secrets_folder_by_its_components`, `obs_010_links_are_followed_before_the_folder_is_compared`, `obs_010_a_path_that_cannot_be_looked_at_is_refused` (a real folder of mode 000; it says it skipped when run as root) and `obs_010_a_part_that_answers_permission_denied_is_refused` (the same rule through a seam, whoever runs it).

## ADR-180 — Plugin upstreams are defined in the config file, and a local file named through the API is an administrator's choice (Proposed)
**Context:** an upstream whose URL is `exec://<program>` makes the node start that program (with `args`) as the service user and supervise it; `unix://<socket>` makes it connect to a local socket and exchange DNS messages there (UPS-011, ADR-075). Plugins were documented as a config-file feature, but the API's upstream entries (ADR-069), a forwarded domain's servers (ADR-040) and the pre-save check (T9.12) took them from any caller with the operator role (agents: `config:write:upstreams`, `config:write:forwards`), so the choice of a program to run was open to a role that isn't trusted with the node itself. In the same way a list's `path` (ADR-069) made the node read a file the operator chose on every refresh, and a simulation's candidate (ADR-115, open to viewers) could name list, zone, hosts and TLS files for the node to read; a parse error quotes part of the offending line, an I/O error tells whether the file is there, and those messages reached callers below admin. Found in a code review on 2026-11-19, while checking the fields of ADR-179.
**Decision:**
- **The rule.** A setting a caller supplies through the API that makes the server start a program or connect to a local socket is a configuration-file matter: whoever writes the config files, the Helm values or the Git source controls the node already.
- **Writes.** Every API write refuses an upstream whose `url` scheme is `exec` or `unix` (in any letter case), or that has `args`, and a forwarded domain with such a server: 422 `invalid_config` naming the field, with the hint "Plugin upstreams (`exec://`, `unix://`) are defined in the config file." This holds for every caller, an administrator's session and admin token included: a program start isn't something a browser session, an API token or an agent should be able to cause, and the feature is a config-file one. A dry run is refused the same way. The check runs where the write is planned (`plan_override`, `forward_of`), on the node that applies it, so a write a replica forwards is checked by the primary whatever the replica runs. Overriding a config-file plugin upstream through the API is refused as well: the files are where it's changed.
- **Checks.** `POST /api/v1/checks/upstream` (**Test it**) refuses such a draft the same way, before anything is built: no program is started, not even for the few seconds of a check, and no socket is reached.
- **Stored entries.** An upstream made through the API that names a program or a socket and is already in `state.db` (stored by an older version, restored from a backup, or written by hand) is left out when the API's entries are merged over the files (`managed::merge`), so nothing is started for it. A forwarded domain made through the API keeps its other servers and loses those; the servers it keeps keep their upstream names (`forward:<domain>#<n>` is numbered by a server's place among the domain's servers), and the names the left-out servers had count as left-out upstreams; with none left it is left out, and its names go where they would without it (the `default` group, or a route that matches them). Nothing is deleted. What named a left-out upstream is adjusted so the merged configuration stays valid and every other entry made through the API stays in effect (the merge validates whenever it did with the plugin entries in it; the only references to an upstream or an upstream group are a group's members, a client group's `upstreams` and a route's group, and the routes made through the API are the forwards' own):
  - an upstream group made through the API loses it as a member, unless the files define an upstream of that name, which is then the one in effect (a left-out override never hides the files' entry);
  - such a group left with no member is left out too (an override of the files' group gives the files' back); a `parallel` one left with fewer members than it races races them all, or with one member uses `failover` (the closest to what it did);
  - a client group made through the API that sent its queries to a group left out uses the files' choice when it overrides a files' group, otherwise the default; its other settings stay.
  - The node logs one warning for each of these, naming it, when it starts, not at every rebuild. Removing a left-out entry (`DELETE /api/v1/upstreams/{name}`, `/api/v1/forwards/{domain}`) works as for any entry and takes it out of the upstream groups that still name it.
  - A new write that names what is left out (an upstream group's member, a client group's `upstreams`) is refused with 422 `invalid_config` naming it and the plugin hint, rather than stored and adjusted (`api_backend::left_out_guard`, from `managed::left_out_names`).
- **Every route that can reach such a URL:** `PUT`/`DELETE /api/v1/upstreams/{name}` and `/api/v1/forwards/{domain}` with their dry runs, `POST /api/v1/checks/upstream`, a replica's forwarded write, and MCP and agent plans (their tools call those routes with the agent's own credentials). No other kind becomes an upstream URL: upstream groups, client groups and Kubernetes map rules name groups, a stub zone's servers are IP addresses, quick rules and records hold none, there is no bulk or import route, and `POST /api/v1/cluster/promote` republishes the last version applied. `POST /api/v1/simulate` and a dry run's simulation build the candidate's upstreams on a thread without an async runtime, where a plugin upstream starts no program and opens no connection, as configuration checks have always built them.
- REQ: UPS-011, API-002, in `managed::plugin_field`, `managed::without_plugins`, `api_backend::plugin_refused` and `checks::upstream`.
- **A list's local file.** A list made through the API that reads a local file (`path`) is pointed at a file only by an administrator: an admin's own sign-in (a session or HTTP Basic) or an admin-scoped API token, never an agent token (as in ADR-179). A write by anyone else whose `path` differs from the file the list in effect reads (or that gives one to a list that read none) is refused with 403 `forbidden` naming the field, hint "Setting or changing a list's local file needs an administrator", dry runs alike, before anything else in the body is checked. Everyone with the operator role keeps URL lists, inline rules, a file list's other settings while it reads the same file, and deleting any list. The check runs where the write is planned (`local_file_guard` in `plan_override`), so forwarded writes are checked by the primary with the caller's `by_admin`.
- **No folder rule at use time.** The documented place for such a file is anywhere an administrator keeps it (`/etc/wayline/allow.txt` in the docs, a Pi-hole import's `file://` lists), so no allowed folder fits, and the merged configuration keeps no record of who made an entry: a list stored before the upgrade keeps reading its file. What reading it went wrong with is what a caller below admin no longer sees (next).
- **Errors below admin.** `GET /api/v1/lists` shows a failing list read from a local file with a generic reason to a caller below admin, and the whole message to an administrator (the node's log has it, as before); URL and inline lists are unchanged. The health reason (`GET /api/v1/system/health`) and the `list_failing` alert, which everyone who sees health or gets alerts reads, name such a list without its error (`health::list_failing_summary`). The pre-save upstream check, when a TLS file the draft names (`tls_ca`, `tls_client_cert`, `tls_client_key`) can't be used, and an email destination's test send, when its `tls_ca` can't be used, give a caller below admin a reason that doesn't say what the file holds or why it couldn't be read (the same for a missing file and a malformed one), and an administrator the message; the node logs it. These fields keep the operator role and get no folder rule: their content isn't sent anywhere.
- **Simulations below admin.** A simulation run by someone who isn't an administrator can name only the local files (a list's `path`, a zone's `file`, `[local] hosts_files`, an upstream's TLS files) and plugin upstreams that the configuration in effect names in the same field (`simulate::new_local_name`). Anything else is refused before it's read: `POST /api/v1/simulate` answers 422 naming the field, and a dry run's simulation answers `available: false` with `reason: local_file` while the dry run itself answers as before. A candidate that names only the configuration's own files, as a Git commit usually does, runs as before; so does an administrator's. Peers keep the rule they had (`sim.run` refuses a list file the peer doesn't read) and get only candidates the entry node let through.
- **Fetching and compiling for a simulation follow this node's rules,** for every caller, per list and in total:
  - Per list: the candidate's `[filter]` link-local switch, byte cap, timeout, `compile_memory` and `max_regexes` are replaced by this node's (a candidate's take effect only after a restart, since `[filter]` needs one), and a list's own `max_bytes` is held to what this node allows for that list now (`simulate::with_this_nodes_downloads`, on the entry node and on each peer). A list file is read only up to its cap, as the node's own refresh reads it. An administrator's simulation of a commit that changes them shows the lists as this node would fetch them until it restarts.
  - In total: one simulation reads at most 4 changed lists by URL (or from this node's stored copy) or from a file, and their caps add up to no more than 4 times this node's `max_list_bytes` (`simulate::over_fetch_limit`). 4 is the default `fetch_concurrency`: a simulation holds no more list text at once than this node's own refresh does with the default settings (each changed list's text is kept until the side snapshot is compiled), and a change made in the UI touches one list, or a few, at a time. Beyond that, `POST /api/v1/simulate` answers 422 naming the limit and a dry run's simulation answers `available: false` with `reason: download_limit`, before anything is fetched; a peer applies the same check with its own configuration.
  - One at a time: the node's one simulation at a time now covers fetching the changed lists (the slot is taken before the first download and kept until the replay ends), so concurrent simulations no longer download in parallel; the others get 409 `simulation_busy` (`reason: busy` for `simulate=auto`), as before.
- The backend learns whether the caller is an administrator from the API layer (`by_admin` on writes, as in ADR-179, and now on `check_upstream`, `alert_test` and `simulate`).
- REQ: FLT-004, OBS-024, OBS-010, API-002.
**Not covered:** the config files, the Helm values and Git (unchanged: a plugin upstream defined there starts its program as before, and a list there reads any file); a user of the host who edits `state.db` (such an entry is left out at the merge, as above); a list stored through the API before the upgrade (it keeps its file; only what its errors show changes); what else `GET /api/v1/lists` says of a file list (size, line and rule counts) and an email destination's `tls_ca` error as its last delivery on the Alerts page (follow-ups); whether a TLS file an operator names in a check or on an email destination is a valid certificate file (one bit: it then builds and the probe's or the server's answer comes back, never what the file holds); entries a replica receives in the cluster's shared configuration. The manifest doesn't say which entries the primary made through the API, so a replica, or a replica promoted after a failover (which builds on the last manifest), can't leave out one that an older primary accepted through the API and published. Upgrade the primary first. On a primary promoted from a replica, such an entry is part of the configuration it was promoted with (`applied.json`), not of its own files or `state.db`, where writes are planned: `DELETE` answers 404 there. An upstream is replaced instead with a plain one of the same name (`PUT /api/v1/upstreams/{name}`), which overrides it in what the node runs and publishes; for a forwarded domain from that base, the same works on its upstreams (`forward:<domain>#<n>`, as `GET /api/v1/upstreams` lists them), since a forward made there doesn't override the base's route.
**Consequences:**
- An administrator can no longer add, change or test a plugin upstream (or a forwarded domain to one) in the UI or the API, or override a config-file plugin upstream there; they define it in the config file.
- **Upgrading:** an upstream made through the API with `exec://` or `unix://` isn't used after the upgrade: its program isn't started, the node logs a warning naming it, the Upstreams page no longer shows it in use (an override's name shows the config files' entry), and the entry stays in `state.db` until it is removed. A forwarded domain keeps its other servers (with none, its names go to the `default` group). The upstream groups and client groups that named such an upstream are adjusted as above and each is named in a warning; everything else made through the API stays in effect. The fix is to define the plugin in the config file.
- Mixed versions: a replica forwards writes to the primary, which decides; an older primary still accepts such a write and publishes it, and replicas can't tell (above). Upgrade the primary first. The same holds for a list's `path`, and an older entry node can still send a viewer's candidate to a peer that runs this version.
- An administrator's agent token, or an administrator working through MCP, can no longer point a list at a local file; an admin's own sign-in or admin API token can. An operator can no longer add a list that reads a local file or point one at another file, and is told a generic reason when a file list or a TLS file fails. A simulation below admin that names a new local file is refused (or, in a dry run, not run).
- A simulation (anyone's, an administrator's included) that changes more than 4 lists read by URL or from a file, or lists whose caps add up to more than 4 times the byte cap, is refused (or, in a dry run, not run); a simulation that fetches lists makes the next one wait for it (409) where both used to download at once.
**Verification:** `ups_011_plugin_upstreams_cant_be_set_through_the_api` (every kind of caller, an admin's session and token included, dry runs; other upstreams still save), `ups_011_a_forward_to_a_plugin_is_refused`, `ups_011_a_check_never_starts_a_plugin` (no start is attempted; the same capture sees the supervisor try a config file's program), `ups_011_stored_plugin_entries_are_left_out_of_the_merge` (an added entry, an override of the files' entry, a forward, the group that named one, one warning each, nothing logged again on a rebuild, a normal override and forward still apply, a config file's plugin is untouched), `ups_011_a_stored_plugin_upstream_can_still_be_removed` and `ups_011_plugin_upstreams_are_known_by_their_scheme`; `flt_004_only_an_admin_names_a_list_file` (operators and agent tokens, dry runs, an admin's session and token, URL and inline lists, the same file kept, another file, deletes), `flt_004_a_local_list_error_is_generic_below_admin`, `api_002_a_tls_file_error_in_a_check_is_generic_below_admin`, `obs_010_a_tls_file_error_in_a_test_send_is_generic_below_admin` (a file that is there and one that isn't answer alike), `obs_024_a_simulation_below_admin_names_no_new_local_file` (zone, hosts, list and TLS files and plugins; the configuration's own files; an administrator's candidate) and `obs_024_a_dry_run_simulation_below_admin_reads_no_new_local_file`; for the adjustments after the upgrade, `ups_011_a_group_emptied_by_a_left_out_plugin_keeps_the_other_api_entries`, `ups_011_a_parallel_group_keeps_working_without_a_left_out_member`, `ups_011_a_client_group_naming_a_left_out_group_keeps_working`, `ups_011_a_forward_keeps_its_servers_that_arent_plugins` and `ups_011_a_forwards_servers_keep_their_names_when_a_plugin_is_left_out` (an API device, list and quick rule stay in effect in each), and `ups_011_a_write_naming_a_left_out_entry_is_refused`; `obs_024_a_simulation_keeps_this_nodes_download_rules` (a link-local address, this node's byte cap, a list's own cap; a viewer and an admin), `obs_024_a_simulation_fetches_within_this_nodes_budget` (too many lists by URL or from a file, too many bytes, refused before a request reaches a loopback server; within the limit as before; the compile limits), `obs_024_a_dry_run_simulation_past_the_fetch_limit_isnt_run` and `obs_024_one_simulation_at_a_time_includes_its_downloads`, and `api_002_a_valid_tls_file_in_a_check_shows_only_that_it_builds` (the one bit left, and no byte of the file); `flt_004_a_failing_local_list_is_named_without_its_error` (the health reason; the alert summary is the same function) and `flt_004_a_list_file_named_like_a_url_is_still_a_local_file` (a file list is told by its `path`, not by how its source reads). No test starts a program: every plugin path names a file that doesn't exist.

## ADR-172 — A cluster support package: each node redacts its own part under one key, with labels every node agrees on (Accepted)
**Context:** GitHub issue #55 (the later phase of #50, ADR-156): in a cluster the problem is often on another node, and a package of the node that answered covers only that one. ADR-156 settled the direction (each node redacts before its data leaves it, the asking node's key travels over the mutually authenticated stream) and left three points: how the key reaches the others, what an older peer does, and the size cap across nodes. One more came up in building it: ADR-156 numbers a name by when it is first met (`device-3`), so two nodes would give one device two labels, and the issue asks that a device have one name on every node.
**Decision:**
- `POST /api/v1/system/support-package` takes `cluster: true`; `wayline support-package --cluster`; a checkbox on the System page. It is the node that was asked that puts the package together. Admin only, no agent scope, no MCP tool, like the single-node package.
- That node makes a random 256-bit key for the package and sends it in a new read (`SupportCollect`) over the cluster stream to every reachable member. The key is held in memory for the call and never stored or logged. A member that is ephemeral (a resolver pod) may be asked but may not ask: the key lets its holder undo the address permutation, so only a member the cluster trusts with more than reads may hold one.
- Each node makes its normal package (collectors, redaction, classification, the same limits) under that key, but with **keyed labels**: a name's label is `device-` and eight hex digits of a keyed hash of the name (a few more if two names land on one label), not a number by first encounter. The same name is the same label on every node, in any order, and under another key it is another label. Addresses and MAC addresses were already a keyed permutation. A single-node package keeps its numbers.
- A node sends back its **part**: its files as text, its manifest, and the counts, gzip-compressed JSON. The cluster channel carries about a mebibyte per answer, so the node cuts its largest files until the compressed part fits 1,000,000 bytes (the manifest says what was cut), and the asking node reads it with a limit on the unpacked size.
- The asking node puts the parts side by side (`nodes/<node>/...` with each node's own `MANIFEST.json`) under a summary `MANIFEST.json` (`kind: cluster`) and a README. The size cap is the single-node 20 MiB divided into equal shares, one per reachable member; a part over its share, or a file whose path is not allowed, is left out and said so. A node that doesn't answer (45 s), is older than this feature (it doesn't know the read, so it answers an error), is busy making another package, or has no open stream is listed with a **fixed reason**: nothing a peer says is copied into the package. Real node names appear only at the `none` level; otherwise the asking node names a missing node with the same keyed labels.
- No pseudonym map: the names are replaced on the nodes they belong to, and a map would have to carry them over the network, so `keepMap` with `cluster` is refused (400) and `--keep-map` with `--cluster` is an error.
**Alternatives rejected:** numbering by first encounter and renaming at the asking node (the asking node would hold every node's names, which is what the design avoids); sending each node's data to the asking node to redact (the unredacted data would cross the network); a map the asking node assembles (same); a separate large-transfer channel for parts (the cap and the compression keep a part under a mebibyte, and a node that can't fit is listed, not hidden).
**Consequences:**
- A cluster package is made with one request, and a device reads the same in every node's files. The labels are hashes, so they say less about order than `device-3`; the manifest and README explain them.
- Two different names that hash to one label get different labels on the node that sees both, but another node that sees only one of them may give it the shorter label: a rare ambiguity, harmless to reading.
- An older node is listed as missing until it is upgraded; a rolling upgrade gives a partial package for a while, and says which nodes.
- Each part is redacted the same way a single-node package is (best effort for free text), and the README says so.
**Verification:** pure tests in `wayline-support` (labels the same in any order and under one key, different under another; a part survives the wire and a damaged or oversized one is refused; a part is cut to fit; the package lists present, missing, and over-share nodes; paths that escape a node's folder are refused; two nodes with one name get two folders), the request checks, and the existing single-node package tests unchanged.
## ADR-171 — The query log can be searched for what does not match: a "not" per filter, and a read an older peer doesn't know (Accepted)
**Context:** GitHub issue #58: a user asked for "does not contain" in the query log search. The name filter matches in five ways (contains, exactly, with subdomains, wildcard, regex) and the other filters (client, status, type, response code) are "is one of"; nothing says "everything except", and a regex can't (the engine runs in linear time and has no lookaround). The analysis queries already have `!=` and "not in".
**Decision:**
- Five filters can be turned around: name (each of its five matches), client, status, type, and response code. They are typed booleans (`nameNot`, `clientNot`, `statusNot`, `qtypeNot`, `rcodeNot`) on `GET /api/v1/queries`, the first four on `GET /api/v1/queries/stream`; `--not-name`, `--not-client`, `--not-status`, `--not-qtype` on `wayline qlog search`; the Query log page's Match menu ("does not contain", "is not", "is not, or under", "does not match wildcard", "does not match regex"), a "not" box beside Client, Type, and Rcode, and a "not" chip before the statuses. Group, upstream, and slowness are not turned around. The Live view honours them (not regex, which it never had).
- A flag without its filter is a 400 that names it (as `match` without `name` is), not ignored. The page drops such a flag from an old address instead of sending it. A negated `rcode` keeps the queries that got no response code.
- The store's `Filter` carries a `Not` (five flags). The name and client predicates are resolved against each segment's dictionary into a yes/no per name, so a negated one only flips that set: no extra work per row. What a negation gives up is skipping by bloom filter (a bloom says "maybe present", never "absent from every row"): a negated name or client reads every block the time range and the other filters leave, as "contains", wildcard, and regex already do. A block is skipped for a negated status or response code only when every value in it is excluded (the header masks). Limits, threads, and the idle priority are the existing ones; the docs say to give a time range on a long log.
- In a cluster, peers decode `QueryParams` and `TailParams` leniently, so an older peer would ignore the new flags and answer rows that were not negated into a negated search. A negated search is sent as a new read (`QueriesNegated`, `TailOpenNegated`) that an older peer doesn't know, so it is listed among the nodes not reached (as other newer reads are) and never answers wrongly.
- The address keeps the existing keys and adds the flags (`match=exact&nameNot=true`): an old link keeps meaning what it did, and an older page opening a new link shows the un-negated search.
**Not done:** negating group, upstream, or slowness; combining filters with OR; lookaround in regex.
**Consequences:**
- A negated name search costs about what a "contains" search does; a negated exact name no longer gets the one-block shortcut.
- The OpenAPI document, the UI types, and the MCP tool schema (`search_queries`) gain five optional booleans.
- During a rolling upgrade, a negated search of the whole cluster reaches only the upgraded nodes.

## ADR-170 — Crates off the DNS path are built for size (Accepted)
**Context:** After ADR-168 and ADR-169 the images were 13.39, 12.66, and 13.10 MiB of the 15 MiB gate. The 2026-11-17 review found that building the crates that are not on the DNS path with `opt-level = "s"` instead of 3 makes the binary smaller, and asked for a benchmark first, because performance ranks above footprint. The owner chose to take it if it was safe ("Yes", 2026-11-17) and to measure SQLite's C code at `-Os` separately.
**Measured (the build VM; release profile with fat LTO; binaries built from 938c9a9, stripped and gzipped as a stand-in for the layer):**
- **The off-path list** (26 package specs in the measurement, `rusqlite` among them): 13,116 to 12,746 KiB, -0.36 MiB. Of the 1,737 functions in the DNS-path crates (`wayline-proto`, `-net`, `-cache`, `-filter`, `-policy`, `-telemetry`, `-upstream`), 1,724 are identical in size and 13 differ: startup and configuration code (the preset deserializers, a once-cell initializer, a telemetry drain), none per query. Rotated `bench-smoke` with an identical-binary control, five rounds, cache-hot median: baseline 526k queries/s, control 500k (-5.0%), this list 510k (-3.2%), inside the control's spread. Miss-heavy: flat.
- **The same list plus `wayline-config`:** -1.0 MiB in all, but `ClientTable::identify` (per query) grew from 3,428 to 4,039 bytes, the query handler changed, and cache-hot throughput was 474k (-9.9%, median p50 95 µs against 55). Not taken.
- **SQLite's C code (`libsqlite3-sys`) at `-Os`:** a further -0.31 MiB, but on the rollup store's own tables and queries (`hour_top` and `rollup_minute`, in memory, a copy of the binary as control within 0.5%) the dashboard's week-wide top list was 10.5% slower, minute-blob range reads 11%, hourly point reads 22%, and bulk insert 38%. Not taken.
- **The `rusqlite` wrapper at `"s"`:** top list -0.8%, blobs -0.8%, bulk insert +0.5%, point reads +4.6% (the control's spread was about 4%). The saving is small and it is on that same query path. Not taken.
**Decision:** the 25 package specs in `[profile.release.package.*]` of the root `Cargo.toml` (the HTTP API and its OIDC, OpenAPI, and certificate parts, cluster replication, the git source, the support package, and the config-file parsers) are built with `opt-level = "s"`. `wayline-config`, `rusqlite`, `libsqlite3-sys`, and every crate that runs per query stay at the release profile's 3. `crates/wayline-config/tests/profile.rs` fails if a hot-path crate is added to the list, if an entry is not exactly `opt-level = "s"`, or if an entry no longer matches `Cargo.lock` (a `name@version` entry that a dependency update outdates is only a cargo warning, and the saving would be gone without anyone noticing).
**Consequences:**
- About 0.35 MiB less on every architecture (the size gate in CI prints the real numbers).
- The API, OIDC, and replication code is somewhat slower per call. It runs per request and per replication message, not per DNS query, and the dashboard's own queries run in SQLite, which is unchanged.
- A new crate on the DNS path is not on the list by default; one that is added to the list has to pass the test, which names the crates known to be hot.

## ADR-169 — A compact zoneinfo and SQLite without its unused modules (Accepted)
**Context:** ADR-168 left two low-risk cuts undecided. The owner chose both on 2026-11-17 ("do items 3 and 4 too") after T23.1 took the images to 13.83, 13.08, and 13.54 MiB. The review had measured them on amd64: a slim zoneinfo -0.25 MiB, SQLite without full-text search and the R-tree index -0.20 MiB. Neither is on the DNS path.
**Decision:**
- The image's zoneinfo is built by `zic -b fat` from the package's own `tzdata.zi` (Dockerfile) instead of copied from `/usr/share/zoneinfo`. Debian's package ships the database three times (the main directory, `posix/`, and `right/`, which carries leap seconds); the build writes it once, with each name a hard link to one file, and copies it with `cp -a` so the layer stores each file once. Measured with tar and gzip on the build VM (tzdata 2025b): 347 KB for the distribution's directory, 151 KB built this way. The build fails if a zone name the distribution's directory has is missing from it (the host's own `localtime` and `posixrules` links and the two extra trees aside). jiff is the only reader (schedule time zones, FLT-010). `crates/wayline-config/tests/zoneinfo.rs` builds a directory the same way from the host's `tzdata.zi` and checks that jiff reads every file, that every name is present, and that the offset, abbreviation, and daylight-saving flag agree with the host's directory for every zone (weekly) and for twelve zones with every kind of rule (every six hours), from 2020 to 2075.
- **`zic -b slim` was built, tested, and is not used.** It is 87 KB, 0.06 MiB smaller still, but jiff 0.2.37 refuses one of its 598 files: `America/Ojinaga` from tzdata 2025b ("expected last transition in TZif file to have DST offset matching the offset derived from the POSIX time zone transition rule"), so a schedule in that zone would be rejected as an unknown time zone. The first version of this change was slim; the test found it. The fat files, which are what distributions ship, are all accepted. If a later jiff accepts the slim file, the 0.06 MiB can be taken, and the test is the check.
- SQLite is built without FTS3, FTS5, the R-tree index, and the dbstat table, by `LIBSQLITE3_FLAGS` (`-U` flags, which the bundled SQLite's build script applies after its own `-D` defaults). The flags are in the repository's `.cargo/config.toml`, not in the Dockerfile, so `cargo test` runs against the SQLite the image ships and anyone building from source gets the same one. `crates/wayline-store/tests/sqlite_build.rs` asserts the four modules are gone and that foreign keys on by default, the JSON functions, STAT4, column metadata, and thread safety stay. No code here uses a virtual table, `MATCH`, or dbstat. A real image build confirmed it: none of the four option strings is in the shipped binary, and STAT4, column metadata, and the foreign-key default are.
**Not done:** a slim zoneinfo (above); dropping the other optional parts of the bundled build (load-extension support, soundex, API armor): they cost little and are harder to be sure of.
**Consequences:**
- About 0.4 MiB less on amd64. A real image build with the slim variant printed 13.32 MiB against 13.83; the fat variant adds about 0.06 MiB. The size gate in CI prints the real numbers.
- A zone that only a `posix/` or `right/` path named (nothing here uses one) is no longer in the image. A time zone added to the database later is picked up by rebuilding the image, as before.
- A SQLite file that defines a full-text or R-tree table still opens (SQLite looks a module up when the table is used); using such a table fails with "no such module".
- `spec/08` §2 says the image carries a compact zoneinfo.

## ADR-168 — A leaner image: the OpenAPI document compiled in, a gzip-only embedded UI, no CA bundle (Accepted)
**Context:** The image gate is 15 MiB compressed per architecture (NFR-001). At 13bb27d the images were 14.84, 14.16, and 14.82 MiB (amd64, arm64, armv7), so one more feature of the size of the domain icons (+0.11 MiB) would have failed the gate on amd64 and armv7. A measured review (2026-11-17: the compressed layer sizes the gate sums, three release builds on the build VM, the BuildKit CI uses) found where the bytes are. The binary is about 97% of the image. Of it, utoipa's OpenAPI document builder was about 0.6 MiB, and the 677 KB document was rebuilt at every request. The embedded UI cost about twice its gzip size, because the build kept a raw copy beside each `.gz` and the layer's compression can only shrink the raw one. And a CA bundle (0.12 MiB) that no code reads.
**Decision (the owner chose these, 2026-11-17):**
- `GET /api/v1/openapi.json` serves `docs/api/openapi.json`, compiled in with `include_str!`, not a document built from `ApiDoc` while running. `api_001_committed_openapi_matches_the_code` still builds it from the code (a test-only function) and keeps the file equal to it; `UPDATE_OPENAPI=1` regenerates the file.
- `npm run build` replaces each text file in `ui/dist` with its `.gz` when that is smaller (`ui/scripts/postbuild.mjs`). The server sends the stored file unchanged to a client that accepts gzip, and inflates it for any other (curl without `--compressed`, a probe) with `miniz_oxide`, which is already in the tree. A file with no `.gz` is served as stored, and a damaged `.gz` is refused (500), never served half-read. This amends ADR-030's size-and-caching bullet ("so no compression crate on the server"): the server now has an inflater, and no new crate.
- The image has no CA bundle (`/etc/ssl/certs/ca-certificates.crt`). Every TLS client (upstream DoT and DoH, list fetches, event sinks, SMTP) verifies against the Mozilla roots compiled in with `webpki-roots`; none reads the system store, and `rustls-native-certs` is not in the lockfile. A private CA is set with `tls_ca` as before, which doesn't depend on the bundle's path.
**Not done (reviewed):** zstd layers (about 2.1 MiB smaller, but Docker before 23.0 and containerd before 1.5 can't pull them, and Debian 12's `docker.io` is 20.10); removing `.eh_frame` (the watchdog's stack capture unwinds with it, ADR-163); the linker's identical-code-folding (the cross compiler rejects it); zopfli re-compression of the layer (pipeline and provenance cost); a smaller zoneinfo and SQLite without its unused full-text and R-tree modules (ADR-169); building crates off the DNS path for size (decided after a benchmark).
**Consequences:**
- The three changes took the images from 14.84, 14.16, and 14.82 MiB to 13.83, 13.08, and 13.54 (amd64, arm64, armv7; read from the size gate of the CI image job on 3027e71; measured per item on the build VM for amd64: OpenAPI -0.60, UI -0.29, CA bundle -0.12), and every future UI file costs about half what it did.
- Serving the OpenAPI document is faster: no 677 KB document is built per request. The served document can't differ from the committed one, and the drift test is what keeps the committed one equal to the code.
- A client that doesn't accept gzip costs one inflate of at most about 700 KB per request (rare: browsers always accept gzip).
- `spec/08` §2 no longer lists a CA bundle in the image.

## ADR-167 — Domain icons: a brand tile or a monogram, drawn locally and never fetched (Accepted)
**Context:** A user asked for icons left of domain names, from `https://icons.duckduckgo.com/ip3/<domain>.ico`. The owner declined any dependency on a third-party icon service (2026-11-16). Measured that day: the endpoint is unofficial (no published terms, uptime, or rate limit), serves ICO only, and answers a 404 with a grey placeholder for a subdomain or a name with no site (`api.github.com`, `time.nist.gov`); and every icon request tells the service which names are in the query log, which shows work names, internal names, and trackers. The UI's content security policy allows images only from `'self'` and `data:`, and at privacy level 1 and up names are hashed (ADR-102), so there would be nothing to look up. Fetching from the sites themselves, from the server, would connect a resolver host to names any client chooses, many of them blocked or malicious (an SSRF and egress risk; review 06-02 fixed one of this kind). A lab on a synthetic demo network, in light and dark and at 390 px, showed the design below on the real lists.
**Decision (the owner chose it on that lab, with rounded shapes, 2026-11-16):**
- The UI draws a mark left of a domain name in the dashboard's Top domains and Top blocked lists and in the query log's name column. All of it is drawn in the browser from data already in the UI: no request is made for an icon, the content security policy is unchanged, nothing about queries leaves the page, and the DNS path and the API are untouched.
- A name that belongs to a brand in the map gets the brand's tile: its colour and glyph from Simple Icons (CC0-1.0, pinned at 16.38.0; the marks are their owners' trademarks and only identify the name). The map is curated, from a list in `ui/scripts/brand-icons.mjs`: 107 of the 133 brands listed have a glyph, mapped from 228 domains and hosts (CDN names too: `nflxso.net` is Netflix). The longest matching suffix of a name, on whole labels, wins, so `notnetflix.com` is not Netflix. The script writes the committed data files (`brands.ts`, `map.data.ts`): a build never needs the network or the package.
- Every other name gets a monogram: the first letter of its owner's label, in a tint of a hue taken from a hash of the registrable domain (one lightness and one chroma for every hue, so none outweighs another; both themes). A name of the network itself (`.arpa`, `.lan`, `.local`, `.home`, `.internal`, `.svc`, one label) gets a quiet house. A name the privacy level hid (`h` and 16 hex digits) gets nothing, and must not pass for a name of the network.
- A blocked name wears the same mark with most of its colour drained. A near-black mark flips to a light tile in the dark theme.
- The glyphs are a separate lazy chunk (about 120 KB raw, 51 KiB gzipped), fetched when the first brand tile is needed. Monogram only and Off never fetch it.
- The choice is Settings → Account → Domain icons: a style (Brand and monogram, the default; Monogram only; Off) and a size (Default, 20 px; Small, 16 px). It is kept per user in the browser (`wayline.icons.<user>`), like the detail level: no server state, no API, no configuration, nothing in the cluster.
**Consequences:**
- The open set has dropped several large companies' marks (Microsoft, Amazon and AWS, LinkedIn, Slack, Disney+, Hulu, OpenAI, Xbox, Minecraft, Nintendo, Adobe, the BBC, Bing; 25 of the 133 listed brands), so their names wear a monogram. 20 of the 27 service presets get a brand tile. A name outside the map is a monogram, never a guess.
- The map is data we maintain: a brand is added to the list and the data regenerated. `docs/third-party-notices.md` carries the Simple Icons notice and the trademark disclaimer.
- Cost: about 6 KiB gzipped in the main chunk and the 51 KiB lazy chunk (the UI is 295.6 KiB of its 400 KiB budget); no server work.
- Other pages (Clients, a device, Analyze, Explain, Flow, the Traffic map, the Wall) don't carry the mark yet.

**Amended 2026-11-17 (the owner: "go on adding the bootstrap icons pack as well as long as it doesn't create too much overhead"):** a second pack, for the marks the first one dropped.
- [Bootstrap Icons](https://icons.getbootstrap.com) 1.13.2 (MIT) is the second choice: when Simple Icons has none of a brand's candidate slugs, the generator takes the Bootstrap glyph named with a `bi:` prefix in the list. Eleven of the 25 missing brands have one: Microsoft (also used for Office, Azure, and Edge names, which have no mark of their own), Teams, Windows, Xbox, Bing, Skype, LinkedIn, Amazon, Slack, OpenAI, Nintendo. Disney+, Hulu, Minecraft, Adobe, the BBC, Walmart, and AWS are in neither pack and stay monograms. A glyph with no colour gets a brand colour chosen by hand in the generator (`BOOTSTRAP`), and its path sits on a 16 grid, so the data carries the grid size when it isn't 24 and the component reads it.
- Overhead: none at run time, and the chunk is smaller. The generator now minifies path data with svgo to two decimals (a third of the bytes, under 1% difference at 16 and 20 px), which more than pays for the eleven added glyphs: the glyph data is 86.9 KiB raw and 35.4 KiB gzipped (it was about 118 and 51 for 107 glyphs). svgo, and both packs, are used only when the generator runs (`npm i --no-save`, pinned in the script, checked by it); nothing is added to `package.json`, to the build, or to the image.
- `docs/third-party-notices.md` carries the Bootstrap Icons licence; the developer page `site/dev-icons.html` has the recipe for adding a brand or a pack.

## ADR-166 — UniFi: name offline clients from the console's client history and configured clients (Accepted)
**Context:** T8.2, ADR-080 ("not done: UniFi's offline known clients"). `stat/sta` lists only connected clients, so a device that has since left (a phone off Wi-Fi, a laptop asleep) loses its name: its queries in the log and the top lists show a bare address, though UniFi still has its alias.
**Decision (proposed):**
- After `stat/sta`, each UniFi poll also reads the v2 client history (`/v2/api/site/{site}/clients/history?withinHours=<offline_days × 24>`, Network 7+, the clients the console remembers within the window, with their `last_ip`; it answers to an API key) and the configured clients (`/api/s/{site}/rest/user`: aliases and fixed addresses), with the same API key or login cookie.
- Both are best effort: a console that can't answer either (an older Network application has no v2 API) still gives its connected clients, and the failure is logged at debug only, so the router isn't marked as failing.
- A known client is used only if it has a name (an unnamed one adds nothing a bare address doesn't). Merged by MAC: a connected client keeps its address and takes a known name only when it has none. An offline client gets its last address, else its fixed one (only while `use_fixedip` is on: UniFi keeps `fixed_ip` after a reservation is turned off), and only if no connected client holds it; between offline clients claiming one address, the most recently seen wins.
- **Bounded (added in review; the first version asked for every remembered client, with no limit).** (1) `[[router]] offline_days` (default 30, 0 for connected clients only, at most 365): the window goes to the console as `withinHours`, and every row with a `last_seen` older than it is dropped (a row with no date can't be judged and stays). (2) At most 1,024 offline clients per poll, most recently seen first (`OFFLINE_MAX`): they ride in every node's answer to `devices.names` (about 130 bytes each, against the cluster channel's 1 MiB frame) and sit in memory on every node. (3) An offline client is marked (`Lease.offline`) and is **not "seen"**: it names an address in the query log, but device identification (ADR-117) doesn't count it. Counted there, a remembered device would never age out, and with `identify.max_clients` (1,024) the places taken by devices that aren't there could push out ones that are.
- The default is not written to the replicated configuration and the mark is not written for a connected client, so a node on a build before this one (the `[[router]]` section refuses unknown fields) still reads the shared configuration and the `devices.names` answers. Roll every node before setting `offline_days` in the shared configuration.
**Consequences:**
- Offline devices keep their UniFi names in the UI and the query log. Two more read-only requests per poll (every `interval_secs`, 300 by default), for the last 30 days only: a site with thousands of remembered clients no longer makes an answer that grows with its whole history. This turns on for every existing UniFi integration at the default; `offline_days = 0` restores the old behaviour.
- A stale last address can name a device UniFi doesn't see now (a guest that left, its address since leased to something unnamed Wayline can't tell apart). Names configured in Wayline and its own DHCP leases still win.

## ADR-165 — The last healthy member may use the rest of the budget (Accepted)
**Context:** GitHub issue #35 (0.7.0-edge). `spec/04` §4 caps each attempt at min(`timeout_ms` (400 ms by default), 3 × EWMA + 50 ms, 1 s). A forwarder's EWMA reflects its cached answers: about 6.5 ms for NextDNS over DoH on a home network, so the cap is about 70 ms. A name the forwarder has to resolve itself takes much longer: a carrier's Wi-Fi Calling gateway with TTL 0 took 900–1,200 ms at Cloudflare, Quad9 and NextDNS alike. In a group of one, that single attempt timed out at ~70 ms, `Group::resolve` had nothing left to try, and the client got SERVFAIL ("no upstream answered") after ~100 ms with 1.9 s of the budget unused. On two nodes in a day: 346 SERVFAILs (0.3 % of answers, enough to fire the availability SLO's ticket alert), 735 upstream timeouts, 2 upstream SERVFAILs; every lookup of the Wi-Fi Calling name failed. Larger groups do the same when every member is cut off. `timeout_ms` can't help: it only lowers the cap, and its 400 ms default is below these answers too.
**Decision:**
- The adaptive bound and `timeout_ms` are there to give up on one member and move to the next; hedging (ADR-013) already starts the next member before that. So the attempt on the **last member in the attempt order whose breaker is closed** may use the query's whole budget (`Upstream::timeout_for(true)`), bounded by what's left of it, as recursive upstreams already may (ADR-074). Earlier members keep their timeouts, and hedge delays are unchanged.
- Members whose breaker is open or half-open (last resorts and probes) never get it. An upstream that is really down costs up to the budget per query until three timeouts in a row open its breaker, and then fails as fast as before.
- No retry of a member that timed out: the one attempt waits longer, so the upstream isn't asked twice and no timeout is recorded against an upstream that was only slow.
**Consequences:** a slow name is answered in the time it takes, up to the budget, for single-upstream setups too. A blackholed sole upstream makes clients wait up to 2 s for SERVFAIL, not 70–400 ms, until its breaker opens (three queries). Serve-stale (1.8 s) is unchanged. The patient attempt is at most the 2 s budget, under the 3 s after which a silent pooled connection is closed (ADR-148). Tested by `ups_006_single_member_waits_for_a_slow_answer` and `ups_006_last_healthy_member_waits_for_a_slow_answer`.

## ADR-164 — Debug files for every build: link once with line tables, publish the split-off symbols beside the stripped binary (Accepted)
**Context:** GitHub issue #7. The release binary is stripped (`strip = true`), so a stack taken from a hung node (a `gdb` or `eu-stack` capture, or the watchdog's dump, ADR-163) is a list of addresses nobody can read. The owner promised the reporter "debug symbols with 0.7.0" (2026-11-14). Two things limit the options: the image must stay under 15 MiB compressed per architecture (NFR-001), and the binaries are built reproducibly with `cargo auditable` (NFR-005), whose dependency data (`.dep-v0`) must survive.
**Decision (proposed):**
- **One link, then a split.** The Dockerfile's build stage links with `strip = none` and `debug = "line-tables-only"` (the profile's environment overrides, in that build only), then uses `llvm-objcopy` from the pinned toolchain's `llvm-tools` component: `wayline.debug` gets the symbol table and the line tables (`--only-keep-debug`); the shipped binary is the same link output with the symbol table and debug sections removed, `.dep-v0` kept, and a `.gnu_debuglink` to the debug file's name and CRC. A second build with symbols would have a different layout, so its addresses wouldn't match the shipped binary; `-C split-debuginfo` keeps no symbol table and isn't supported for fat-LTO static musl builds through zig.
- **No build ID.** The zig linker writes none, so the pairing is the release it came from (same version, same architecture) and the debuglink's CRC, which `gdb` checks.
- **Published as** `wayline-<arch>-linux.debug.zst` (zstd level 10) for the three architectures, in every release and every edge build, under the signed `SHA256SUMS` like the binaries and their SBOMs (`verify.sh` checks that the lines exist). `releases.json` doesn't list them: a node never fetches one, and `self-update` takes only its own binary by name.
- **What it costs, measured on the build VM (2026-11-16, the real Docker build for amd64):**
  - The shipped binary is 34,754,048 bytes against 34,748,816 (5,232 more, 0.015%): `.text` is 4,864 bytes larger and everything after it shifts, because turning debug info on changes the linked layout a little (it also adds a one-byte `.debug_gdb_scripts` reference). It is **not byte-identical code**, so it was benchmarked rather than assumed: `bench-smoke` alternating baseline and split binary, ten runs each: cache-hot throughput median 530,993 against 526,753 qps (ranges 482k to 586k and 449k to 557k), cache-hot p50 45.5 against 33.0 µs, miss-heavy p50 217 against 223 µs. No difference beyond the run-to-run spread.
  - The debug file is 141 MB raw, 25.5 MB at zstd 10 (21.4 MB at 19). Three of them add about 75 MB to each edge publish.
  - The stripped binary no longer carries the `.comment` section (the compiler's identification string).
- **Reproducibility.** The nightly two-clean-builds check still compares the binary byte for byte; it reports as a warning if the two debug files differ.
- **Reading a stack:** `zstd -d wayline-<arch>-linux.debug.zst -o wayline.debug`, then `addr2line -e wayline.debug -f -C -i <address>` (docs/running.md). With line tables, an inlined call shows the line of its own source.
**Alternatives rejected:** shipping the unstripped binary (141 MB more in every image); full debug info (several times larger, and the line tables answer what a stack needs); a debuginfod server (a service to run); symbols only, no line tables (byte-identical code, and function names alone lose where inside a large function the thread waits).
**Consequences:** the Docker build adds a few seconds; the image workflow uploads 75 MB more; the release page gets three more files; a stack from any build can be read after the fact if its release's debug file is kept (edge builds are replaced on every push, so a dump from an edge build is read with that build's file while it is still published).
**Accepted 2026-11-16:** the owner answered "Push and accept" after seeing the numbers above, including that the code is not byte-identical and that the images were already within 0.34 MiB of the 15 MiB gate (this adds about 0.04 MiB).
**Verification (planned):** the A/B above; the split binary keeps `.dep-v0` and gains the debuglink; `addr2line` on the debug file resolves a frame the watchdog's e2e produces (ADR-163's `deploy/watchdog/e2e.sh` on a debug build); the edge image run publishes the three files and the size gate and SBOM checks still pass.

## ADR-163 — A watchdog restarts a node that stops answering and leaves evidence of why: a thread outside the runtime, two checks, a bounded dump (Accepted)
**Context:** GitHub issue #7. A 2-CPU node (an LXC container with a two-worker runtime) stopped answering DNS, the API, metrics and the cluster port while its service stayed `active`, and stayed that way until someone restarted it, about twelve minutes in the report. The cluster saw its link drop a minute after DNS stopped, as if the runtime's threads stuck one by one. There was no stack to read: the release binary is stripped (ADR-164 gives it a debug file), and nothing on the node looks while it hangs. systemd's `Restart=on-failure` only acts when the process exits, and `/livez` is served by the runtime that is stuck. The owner promised the reporter (2026-11-14) "a watchdog so a wedged node restarts itself and leaves a dump", and held 0.7.0 until it exists (2026-11-16).
**Decision (proposed):**
- **Where it runs.** One OS thread, `wayline-watchdog`, started once the listeners are bound, outside the Tokio runtime and apart from the UDP workers: a check that runs on what is stuck can't see it. It wakes every 5 s. It adds nothing to the query path: no new code in the pipeline, no allocation, locking, or I/O there (`02` §3).
- **Two checks.** (1) *The runtime runs a task:* the thread spawns a trivial task on the runtime's handle and waits up to 2 s for it. (2) *The listener answers:* a plain UDP socket sends the node's own first UDP listener (UDP never has a PROXY header) a query for `probe.wayline.invalid` (the name of OBS-020's probes, which special-name handling answers NXDOMAIN without an upstream, and which the telemetry thread keeps out of the query log and analytics; a wildcard bind is asked on loopback); any well-formed reply with the same ID passes. With no UDP listener, only the first check runs.
- **Wedged.** A check that has not passed for `stall_secs` (default 60, 20 to 600), counted from its last pass, or from the thread's start before its first one. A node that is still starting answers (the listeners are bound before the thread starts, and the lists compile in the background), so a long start doesn't count. One pass resets that check, and a stall that has been dumped is not dumped again until a check has passed.
- **What happens.** The thread writes the dump, logs at ERROR, flushes the log files, then, with `action = "restart"` (the default), exits the process with status 70 for the supervisor to restart (systemd `Restart=on-failure`, Compose `restart: unless-stopped`, a Kubernetes container). With `action = "dump"` it writes the dump and leaves the node running. Restarts are limited to `max_restarts_per_hour` (default 6), kept as timestamps in `<data_dir>/watchdog/restarts`; past the limit it writes the dump and does not exit, so a false positive can't become an endless loop. A node started by hand (`wayline run` in a terminal) just exits.
- **The dump.** `<data_dir>/watchdog/hang-<UTC time>.txt` (directory 0750, files 0640, the newest 5 kept): why (which check, for how long, when each last passed), the build (version, commit, target, build ID), uptime, the thread table from `/proc/self/task` (id, name, state, what it waits on, CPU time), memory and load, the query counters, the last 200 lines of the support log (ADR-156), the executable's mapping (to turn addresses into offsets), and each thread's stack (below). It holds no client data and no configuration. The support package includes the newest one.
- **Stacks.** Each thread reports its own stack: the watchdog sends every thread of the process a signal (`tgkill`), and the handler stores up to 64 return addresses in a fixed table without allocating or taking a lock. The dump lists the raw addresses; `addr2line -e wayline.debug <address>` resolves them with the debug file of ADR-164. The wait is bounded (5 s); a thread that doesn't answer is listed as not answering, which says it is stuck in the kernel. The only `unsafe` is in `wayline-net`, with `// SAFETY:` comments (NFR-003). The binaries need unwind tables for this (`-C force-unwind-tables`, size only, no runtime cost).
- **Settings.** A node-local `[watchdog]` section, restart-only like `[support]`: `enabled` (true), `stall_secs` (60), `action` (`restart` or `dump`), `max_restarts_per_hour` (6). Metrics: `wayline_watchdog_enabled`, `wayline_watchdog_check_age_seconds{check}` (seconds since each check last passed), and `wayline_watchdog_last_action_timestamp_seconds` (the last dump or restart, from the files, 0 for none). The log says at start-up when the previous run ended by the watchdog.
- **Not covered.** A node that serves some clients and not others; a hang that spares both the runtime and the UDP listener (the checks ask whether it answers, not whether it answers well); a stall under 60 s.
**Alternatives rejected:** systemd's `WatchdogSec` with `sd_notify` (only systemd; the checks would still be ours); `/livez` as the check (the stuck runtime serves it; a Kubernetes liveness probe already restarts a pod, but a systemd or Compose install has nothing); a task on the runtime as the checker (it can't see its own stall); `abort()` for a core dump (needs core limits and `systemd-coredump`, so most installs would leave nothing); running `gdb` or `eu-stack` from the node (the unit's seccomp filter forbids `ptrace`, and the image has no tools); frame pointers everywhere for cheap unwinding (a cost on the query path); a self-update of the policy from the cluster (this is a node's own safety net).
**Consequences:** one idle thread waking every 5 s; one probe query per 5 s counted in `wayline_queries_total` like OBS-020's; four more settings and three metrics; a real wedge costs a restart (a few seconds) instead of an outage until someone notices; the dump needs the build's debug file to read. A false positive restarts a healthy node once per hour at most six times: the checks only fail when nothing answered for a minute.
**Accepted 2026-11-16:** the owner answered "Push and accept" to the account of what was built, measured and left untested (stack capture on arm64 and armv7 is unproven: the ARM builds link, and the capture is bounded).
**Verification (planned):** the check loop with a stubbed clock and probes (a stall is counted from readiness, a pass resets it, the restart limit); a runtime whose workers are all blocked is seen as stalled and a healthy one is not; the UDP probe against a real listener, a silent socket and one that answers with the wrong ID; the dump's content and its permissions, keeping five; the stack capture in a test that blocks a thread and finds its own function's address; a real-binary run on the build VM, built with a `wedge-test` Cargo feature (never in a release build) that blocks every runtime worker some seconds after start: the watchdog writes the dump and the process exits with status 70 within `stall_secs` and one check, as a supervising shell loop sees, and the dump's stacks name the blocked function.
**Amended 2026-11-19 (hand-off 20; amendment Proposed):** the restart limit is no longer silent. No threshold, exit code or limit changed: when a stall begins and `max_restarts_per_hour` restarts are already counted for the hour, the node is still left running, and the watchdog now says so. (1) The dump it writes starts `Wayline watchdog dump: restart cap reached; not restarting`, and its action line gives the numbers. (2) The watchdog's thread logs one ERROR line with the same words. (3) While the stall lasts it logs that line again once an hour, with how long the node has been silent, and writes no new dump: the rotation keeps five, and a repeat would push out the dumps that show how the stall began. (4) When both checks pass again it logs one line saying the node answers again, how long after the stall was reported and how long it had been silent when it was reported (a report comes `stall_secs` into the outage, so "after" alone understated it; final review F2). (5) `wayline_watchdog_restart_cap_reached_total` counts these stalls, one per stall (a repeat is not another). All of it is an atomic and a `tracing` call on the watchdog's own thread, so it needs nothing from the runtime and works with the runtime stuck. But a stuck runtime also can't answer a scrape, so the counter helps after a recovery and while only the UDP listener is stuck. It is an in-process count that starts again at 0 when the node restarts, so the post-mortem evidence is the log and the dump, not the counter (final review F3); the docs say so and do not offer it as an alert for a runtime wedge. The decision is still made once per stall (above): an hour into a long stall the limit's window has passed, and the watchdog does not restart then. Whether it should is open for the owner (the conservative choice is the existing behaviour). Verification: the `ops_012_*cap*` tests (the dump's first line; one line, then one an hour, with a clock the test moves; a stall that ends by itself says so once; the counter; the line comes from `run` on a plain thread with no runtime) and a real process on a `wedge-test` build with `max_restarts_per_hour = 0`.

## ADR-162 — Editing a quick rule: replace it in place under its ID; the rule keeps its maker and its start (Accepted)
**Context:** GitHub issue #57 (a user's request). The Quick rules page lists each rule with **Remove** only, and the form only creates, under a new ID. Changing a rule's domain, scope, end or note meant removing it and making another, which leaves a gap with no rule in effect and loses who made it and when. `PUT /api/v1/rules/{id}` already creates or replaces, but it stamped the writer and the time on every write.
**Decision (proposed):**
- **No new operation.** Edit is `PUT /api/v1/rules/{id}` with the rule's own ID (dry run, `If-Match`, `Idempotency-Key`, audited as `rule.put` with the rule before and after, so the editor is the audit entry's actor). Rules from the config files stay read-only (409).
- **What a replace keeps.** The new rule keeps `createdBy` and `created` of the one it replaces, so the Quick rules page's *Made* column says who started the rule and the audit log says who changed it. A stored rule that has none (older data) takes the writer and now, as a new rule does. A client that re-puts a rule to refresh its start no longer does: it removes the rule and makes another.
- **The page.** **Edit** on a rule made through the UI or API opens the form below the row, filled in from a copy taken when Edit was pressed (the list reloads every 10 s and must not reset the form). The preview is a dry run under the same ID, so it simulates the replacement and not an addition. The durations gain **Keep the current end (…)**, first and selected when the rule has a live end time (sent as `expires`, so an edit that changes the note doesn't extend the rule), and **Until I remove it** is selected when it has none; any other duration counts from now. The confirmation is a notice on the page, not in the row, which the reload redraws (ADR-161's lesson).
- **No Edit** for a rule from a config file, an expired one (the sweep removes it within seconds), or one made through the API for several devices or groups, or devices and groups together (the form holds one scope, so saving would drop the rest silently). The row says to use the API.
**Alternatives rejected:** remove then make a new rule from the page (a gap with no rule, and the maker and the start are lost); refreshing `created` on an edit (it would hide who started the rule); `updated` and `updatedBy` fields (a new key in the shared configuration, which an older replica refuses, CLU-010, and the audit log already has the editor); a separate `PATCH` (replace is the contract today); a multi-select scope in the form (a larger change, left open).
**Consequences:** no configuration schema change and no mixed-version issue; one behaviour change for API clients, that a replace no longer refreshes `created`; the page has two forms when one is being edited, so the form's test IDs differ (`quick-rule-form` for a new rule, `quick-rule-edit-form` for an edit).
**Accepted 2026-11-16:** the owner answered "push it, accept ADR-162" after seeing the behaviour change (a replace no longer refreshes `created`) and the cases without an Edit.
**Verification:** a unit test that an edit keeps the maker and the start and that older data takes the writer; the e2e test `flt_005 edit a quick rule in place` (the form from the rule, the end kept, the old domain no longer allowed, one rule, the maker and start unchanged, the notice, Cancel).

## ADR-161 — Muting anomaly findings: a shared entry per standing rule, matched when the finding is created, recorded but not counted (Accepted)
**Context:** GitHub issue #38. Two LG TVs look up the PTR of every address in their /24 once an hour: about 225 NXDOMAIN answers in a minute, 87% of the device's queries, so each node they ask raises an `nxdomain_storm` finding every hour, `WaylineDeviceAnomaly` fires all day, and the Anomalies page is all TV. Acknowledging (OBS-014) clears one finding; the next hour brings another. What exists doesn't help: `ignore_domains` doesn't apply to `nxdomain_storm` and can't name a reverse zone; raising `nxdomain_per_minute` weakens the check for every device and is per node; `[exclusions]` for the reverse zone takes those lookups out of the query log and analytics for every device, so a device sweeping the same network would go unseen, which is the case the storm check exists for; an Alertmanager silence can't target a device (the metric carries only `kind`). Two facts about the code decide the shape: the `[telemetry]` section is node-local (`shared.rs`), and the TVs ask both nodes, so the contributor's `[[telemetry.anomaly.mute]]` would have to be written on every node; and the engine runs on the telemetry thread, which knows addresses, not device names or groups.
**Decision (proposed):**
- **The entry.** A top-level, shared `[[anomaly_mute]]`, managed like groups and schedules: `name` (unique, the key), `devices` (device names, addresses or networks) and `groups` (at least one of the two), `kinds` (at least one of the finding kinds; there is no "all": a blanket mute is `ignore`-ing the engine, and an explicit list keeps a new kind visible), `expires` (optional, RFC 3339; the same words as a quick rule's `devices`, `groups`, `expires`, `note`), `note` (up to 200 characters). Who made it and when is in the audit log, not in the entry. Files, the API, the UI, MCP and Git all write the same entry; in a Git-managed cluster the API, UI and MCP refuse with 409 `gitops_managed` and show the TOML to commit, as for other configuration. It travels with the cluster's shared settings (CLU-003), so a mute set on the primary reaches every node, including ones that were down.
- **Matching.** Device names and groups are resolved when the configuration applies, from the `[[client]]` entries (their addresses and networks) and the group's networks and the clients that name it, into a sorted list of address networks. The engine receives one compiled table (networks, a bit per kind, an optional end time) swapped in atomically, like exclusions, and looks a finding's device up once, when the finding is created: a lookup per finding, never per query. A name that matches nothing, an unknown kind, or an empty list is a 422 (the dry run says which). A MAC address is refused with a hint: the address changes with the lease, and the neighbour table isn't on the telemetry thread.
- **What muted means.** The finding is recorded as before, with `muted: true` and `mutedBy: <mute name>`, so it is listed (with **Show muted**) and available to the API and MCP. It is not counted in `wayline_anomalies_total{kind}`, the sidebar badge, the `anomaly` alert rule, or the health level, and it is counted in a new `wayline_anomalies_muted_total{kind}`. The decision is made at creation against the finding's window start: an `expires` in the past mutes nothing new, a finding created while the mute held stays muted after it ends, and replaying the same queries with the same mutes gives the same findings.
- **Surfaces.** `PUT` and `DELETE /api/v1/anomaly-mutes/{name}` (dry run, `If-Match`, `Idempotency-Key`, audited as `config.anomaly_mute`); the mutes are listed by `GET /api/v1/config/entries?kind=anomaly_mute`, as schedules and alerts are; `GET /api/v1/analytics/anomalies` gains `muted` and `mutedBy` on each finding and `muted=true` to include them (hidden by default, like acknowledged ones); MCP `list_anomaly_mutes`, `plan_set_anomaly_mute`, `plan_remove_anomaly_mute` (named like `plan_remove_local_name`), and `find_anomalies` takes `muted`. **Agent scope:** a mute can hide a compromised device, so it has its own write scope, `config:write:anomalies` (included in `config:write:*`), rather than riding on `ops:anomalies` (acknowledging, which changes no configuration) or `config:write:groups`. The Anomalies page gets **Mute for this device…** on a finding (the device and kind pre-filled; for 1 day, 1 week, 30 days or until removed, 1 week by default; a note; the preview, a dry run, before saving), a **Show muted** switch, and a list of mutes with **Remove**.
**Alternatives rejected:** `[[telemetry.anomaly.mute]]` (node-local: the TVs ask both nodes); a per-device `ignore_kinds` on `[[client]]` (no expiry, no note, and a device with no `[[client]]` entry can't have one); acknowledging on a schedule (a finding every hour is the problem); a mute that hides the finding entirely (nothing lost is a rule here: muted findings stay listed and counted apart); matching by MAC now (see above); muting a domain rather than a kind (a different decision, left open).
**Consequences:** one more shared section (older replicas skip it, CLU-010, and so don't mute until updated: they would still raise the finding, which is the safe direction); a lookup per finding on the telemetry thread; the muted counter's label set is the finding kinds, as `wayline_anomalies_total`'s.
**Implementation notes (2026-11-15):** the owner approved the shape ("shared top-level is right, go build it"). Two things were added that the proposal didn't say, for the owner to confirm: the `config:write:anomalies` agent scope above, and `chatty_loop` is a mutable kind like the others (it is informational and never counted, but a muted one is marked and listed the same). A device name must be a `[[client]]` with an IP or network in its `match`; a device known only by the router's DHCP or mDNS name is muted by its address. **Accepted 2026-11-16:** the owner answered "Go on all 5" to the list that named these two additions as the open confirmation, so the scope and the mutable `chatty_loop` stand as built.
**Verification (planned):** the engine with a mute table (muted and unmuted devices, expiry, kinds, counters, replay); the config checks (unknown kind, empty lists, names that match nothing, MAC refusal); the API and MCP (dry run, `If-Match`, 409 under Git, audit); the UI flow end to end; the cluster path (a mute set on the primary reaches a replica).

## ADR-160 — Top lists and active clients follow the dashboard's time range, by whole hours (Accepted)
**Context:** OBS-004 (community request 2026-11-15). The dashboard's range picker (15 min to 30 days) changes the charts and totals, but Top domains, Top blocked, Top clients, and the Active clients tile always showed the current clock hour, so they emptied every time the hour turned and never matched the range above them. Each closed hour's top lists are already stored in `hour_top` for 400 days.
**Decision:**
- `GET /stats/top` takes `from` (and `to`), parsed like the summary's. The window is every hour it overlaps, counted whole: the stored hours from `hour_top` (`top_range`) plus the current hour (and the previous one until it's stored) from memory, summed per key, counts and error bounds alike, reading twice the limit (at least 20) from each source, as the SLO attribution lists do (ADR-127). Hour granularity is said in the UI ("since 14:00") rather than hidden.
- `from` doesn't combine with `hour`, `client` (per-device domains live in memory only), or `group` (groups' lists aren't stored): 400 with a hint. The dashboard sends `from` unless a group is picked, and then says "this hour".
- `Summary.activeClients` is the length of the same list over the summary's range (limit 1000), so the tile and its change follow the range. Stored hours hold their busiest 100 clients, so past the last two hours it undercounts on networks with more than 100 devices an hour (documented).
- Federated: a `TopRange` read; each node sums its own hours and the lists merge by key (OBS-012). A peer one version behind doesn't know the read and is listed in `missingNodes`.
- MCP `top_items` takes `from` and `to`.
**Consequences:** One SQL aggregate over at most 720 hours × 100 rows per list and dashboard poll (three lists, plus two for the summary and its comparison). The meaning of `activeClients` changes from "this hour" to "the range's hours"; a client that wants this hour asks with `from=-1s`. Names that never reached an hour's top 100 don't add up across hours.

## ADR-159 — Top clients split by status: a payload on the Space-Saving entry (Accepted)
**Context:** OBS-004 (community request 2026-11-15). The dashboard's Top clients bar shows how many queries a device made, not what happened to them: a TV in second place could be mostly blocked telemetry or mostly cache hits, and finding out means a query-log search per device. The status chart already colours blocked, cached, and forwarded queries for the whole network.
**Decision:**
- `SpaceSaving<K, T = ()>` carries a payload per entry. `offer_with` updates it; an entry that replaces the minimum starts a fresh `T::default()`, so the payload covers the `count - error` occurrences since the key entered the list. Every other list keeps `T = ()` (zero-sized, no change in memory or work).
- The hour's client list and each group's client list carry `ClientStatus { blocked, cached, forwarded }` (three `u64`; 24 KB per hour for 1,000 clients). Cached takes in `stale` and `refreshed`, as the dashboard's status chart does. Other statuses aren't counted: they're the rest of `count`.
- `TopItem.byStatus` (`kind=clients`, with or without `group`); absent for other kinds. Federated reads add the splits per key; a peer one version behind sends none, and its queries stay in `count` only.
- Each closed hour's split is stored in `hour_top` as three more kinds, `clients_blocked`, `clients_cached`, and `clients_forwarded`, keyed like `clients` (its 100 kept clients; zero counts skipped; none at privacy level 2 and above, like `clients`), so a read over stored hours can add them per client. Today's top-list reads use the current or previous hour from memory; the stored rows are for range reads.
- The dashboard draws a top client's bar as segments in the status colours (`--s-blocked`, `--s-cached`, `--s-forwarded`, `--s-other` for the rest), with a legend and the numbers on hover.
**Consequences:** Up to 300 more `hour_top` rows an hour, usually far fewer (most clients have no blocked queries). One more field update on the aggregator thread per query (no hot-path change: workers only emit events). The hours rebuilt from the query log at start (privacy level 0) get the split too, since the replay goes through the same path. Grey can include the Space-Saving error bound, which on networks under 1,000 devices is zero.

## ADR-158 — The Clients page's list is the last hour, not the clock hour (Accepted)
**Context:** The Clients page's first tab, **Seen this hour**, read `/stats/top?kind=clients`, whose Space-Saving list starts again on the clock hour. A minute past the hour it held a minute of clients, and the label didn't say so: the owner found "seen this hour" meaningless and asked for "last hour" (2026-11-15). "Last hour" over the clock-hour list would have been wrong in the same way.
**Decision:**
- The aggregator keeps per client its queries in 5-minute slots over the last 13 (`wayline-telemetry::last_hour`): the slot in progress and the 12 before it, so the window always holds the full last hour (60–65 minutes) and a device seen 59 minutes ago is never left out. Updated on the telemetry thread with the other analytics (one hash update per query), never on the query path. At most 4,096 clients; a client leaves once its newest slot leaves the window, checked once per slot, and the table shrinks when a burst of clients has aged out.
- A live query a whole window older than the newest means the clock was set back: what was counted is dated in the future, so it is dropped and counting starts again (otherwise every new query would be ignored until the clock caught up). Not saved: after a restart the query-log replay that rebuilds the hourly lists (T6.16) refills it, through a path that never moves the window back.
- `GET /api/v1/stats/top?kind=clients&hour=rolling` reads it (a new `TopHour` for `/stats/top`; `/stats/latency` keeps `Hour`). Counts are exact (`errorBound` 0). `hour=rolling` with another kind is a 400. With `group`, the clients whose settings come from that group (their first group), so a group-restricted agent (AGT-004 adds its group) reads its own devices. MCP `top_items` takes `hour: rolling`.
- In a cluster every node sends all its clients (not just its top `limit`), so the merged counts stay exact; the list is cut afterwards. A peer one version behind doesn't know the read and is listed in `missingNodes`, and the Clients page says which nodes are left out.
- The tab is **Last hour** (heading "Seen in the last hour"); its id stays `seen`, so `#/clients?tab=seen` links keep working. The Traffic map's hour picker says **previous hour** (not "last hour") for the previous clock hour, so "last hour" means one thing in the UI.
**Consequences:** at the 4,096-client cap about 0.65 MB (80 bytes per client in a table of 8,192 buckets), given back as they age out; a home network's 50 devices take a few KB. In a large cluster each page load moves every node's client list (up to 4,096 rows each). This is a clients-only window: a rolling hour for the other top lists would need a Space-Saving sketch per slot (13 times their memory), so they stay per clock hour, as do the dashboard's active clients and a group's device count, which say "this hour".

## ADR-157 — A calmer dashboard, with the previous one an address away (Accepted)
**Context:** owner request 2026-11-15 after a user called the dashboard graphs "a tad cluttered" and liked Technitium's smoothed graphs with the exact number on hover, and the wide tables at the bottom on a small screen. The shipped page was 2,577 px tall on a phone: six tiles with rings, sparklines and change pills, a legend that wrapped into a table, a donut, and three full-width lists. A read-only look at the live query logs (2026-11-16) showed why the lists widen: on the homelab primary 358 distinct names over 30 characters carry 45k of the 61k queries of a day (Kubernetes services, pods' search-list expansions of one real name, 64-hex labels), and none on the Pi. Ten local variants were built on the real data and compared at desktop and phone width; the owner chose "Calm".
**Decision (proposed):**
- **Layout.** The six tiles become a row of plain numbers (queries, blocked %, cache hits, upstream p90, active clients, each with its change against the previous period) and a line for NXDOMAIN and SERVFAIL; the chart is the one card; the three lists sit open on the page. Advanced adds, without adding cards: the service level (OBS-016) as a strip under the numbers; the chart's other views, Groups and Upstream, beside Totals and Status; where time goes (OBS-030) and the upstreams as plain sections; devices by type (OBS-025) as a line under the clients; the cache number split into fresh and refreshed (DNS-007).
- **The chart.** Smoothed for the eye, exact for the reader: the range is cut into at most one bucket per 6 px (120 at most), each bucket's counts are the exact sums for its interval, drawn through as a monotone curve (it never overshoots); the newest, still-filling bucket is left off so the line doesn't dip. The legend is a row of range totals; hovering shows the interval and each series' exact value (a compact tooltip on a short chart); charts can share a cursor. The Table view (`spec/07` §3) and the change markers (OBS-033) stay. The value axis uses compact numbers (10K).
- **The lists.** Every row is one line, and what doesn't fit is a tap away: the count opens the full name with a Copy button and, where the display differs from the name, one sentence saying how. The display reads the name (heuristics on the name alone): `service.namespace.svc.cluster.local` is the service with its namespace as a tag; a pod's search-list expansions of one real name (`<real>.<ns>.svc.cluster.local`, `<real>.svc.cluster.local`, `<real>.cluster.local`) are one row tagged `search suffix ×N` whose detail lists the variants and whose link searches the real name; hash and UUID labels are shortened; `in-addr.arpa` and `ip6.arpa` names show as the address; a pod's own name shows as its workload's. A name that is still too long gives up its subdomain first, a single long label keeps its end, and a tag gives way before the name. The lists ask the API for 25 and show 10 after merging.
- **Loading.** The same calls as before, except the Advanced-only measures (latency by path and stage, the service level) are fetched only in the Advanced view, independently of the rest and one fetch at a time: the service level took about 12 s on a slow node, and the page must not wait for it.
- **The previous dashboard** stays, unchanged, as `DashboardLegacy`: `#/?view=legacy` shows it and remembers the choice in this browser (`localStorage`, `dashboard.view`); `#/?view=new` goes back. The only link to it is a quiet "Switch to the new dashboard" on the old page itself. It is not documented for users yet and is meant to be removed once nobody asks for it (the owner decides when).
- No API change.
**Alternatives rejected:** the other nine variants (Sentence, Lens, Share, Multiples, Console, Sections, Rail, Hero, Glance: kept in the lab branch for reference); a visible toggle between two dashboards (it publicises the old one and doubles what we maintain); wrapping long names onto two lines or scrolling the lists sideways (rows of different heights; a scroll bar inside a card on a phone); showing the full name in a tooltip only (a phone has no hover); normalising cluster search suffixes in the server's top lists (they waste three of the top-100 slots per real name; a data-quality improvement for a later ADR); the per-device status bar of issue #30 (it waits for the reporter's backend change, and the row is designed to take a thin bar under the name).
**Consequences:** a UI-only change (bundle 229.8 KiB gzipped, budget 400); about 600 lines of the old page stay until it is removed; the name rules are heuristics, so a namespace named like a top-level domain (`io`, `dev`) reads as part of the name, and the full name is always one tap away; the README and site screenshots are regenerated; the e2e suite is updated to the new structure and gains a test for the old page's address.
**Verification:** the e2e suite (the dashboard, service level, cache tile, groups, device naming, change markers, internal names, and the legacy address); `npm run check` clean; the size budget; no sideways scroll at 360 px; the demo network and the live cluster's name shapes looked at.

## ADR-156 — Support package: redaction that fails closed, keyed pseudonyms that keep structure, and a small log of the process's own (Accepted)
**Context:** OPS-011 (owner request 2026-11-15, GitHub issue #50). A person who hits a problem hand-copies configuration, logs, and cluster state and hand-redacts each, so they send too little to help or too much to be comfortable. Owner decisions: the default level is `strict` and fuller logs and the query-log sample are opt-in; the query-log sample is offered; it is not an MCP tool for now. What the code shows: the process writes its log to stderr only (`WAYLINE_LOG`, default INFO) and keeps none; the systemd unit runs as `wayline` without the journal group, container logs are outside the container, and the Helm chart's root filesystem is read-only, so no platform lets it read its own log back, while `data_dir` is writable everywhere. Secrets sit in the configuration two ways: `*_file` paths (credentials, passwords, tokens, the bootstrap secret) and inline values (an OIDC `client_secret`, DoH extra headers). On the Pi the INFO log was 232 lines, about 21 KB, in 24 hours (restarts included).
**Decision:**
- **The package.** `wayline-support-<node>-<UTC time>.tar.gz` (GitHub takes it as an attachment), built in memory and capped at 20 MiB (the largest files are truncated first, and the manifest says so). It uses our own ustar writer, `miniz_oxide`'s deflate, and a small CRC-32: no new dependency. `MANIFEST.json` and `README.txt` (what it is, the level, how to read it) at the root; `node/`, `config/`, `cluster/`, `health/`, `metrics/`, `stats/`, `logs/`, and `queries/` (only when asked).
- **Collectors.** Each section is a collector with a 5 s deadline and a byte cap; a slow or failing one shows as `missing` in the manifest instead of failing the package; the whole run is capped at 30 s. They read the running state through the readers the API uses, from a low-priority thread, never from the query path. No collector can reach the user, token, session, TOTP, or key stores: they take typed views only.
- **Secrets are removed by classification and fail closed.** Every configuration field has a class (`plain`, `address`, `name`, `url`, `path`, `secret`) in one table keyed by schema path. The configuration section is built by walking the config's JSON Schema (`schemars`, already a dependency) with the value. A field with no class is treated as `secret`, dropped, and listed in the manifest as unclassified, and a test walks the generated schema and fails when any property has no class, so a new field can't ship unclassified. `secret` fields are removed at every level, `none` included; a `*_file` field keeps its path but never the file's content; request headers and any key that looks like a credential are dropped as a second net.
- **Free text** (log lines, error strings, the event timeline, the query sample) goes through a redactor in two passes. First the known values from the configuration and the cluster registry (every name, zone, client, group, host name, URL host, address, node and cluster name, e-mail address, and every secret held inline) are replaced exactly, longest match first, with `regex-automata` (already a dependency). Then hand-written scanners catch the shapes: IPv4 and IPv6, MAC, e-mail, URLs, host-name-like tokens, home paths, PEM blocks, and long hex or base64 runs (24 or more characters, mixed) become `<token>`. This is best effort, and the package says so.
- **Pseudonyms.** A random 256-bit key per package, kept in memory (written, with the map, only to the `--keep-map` file). Names become `device-N`, `group-N`, `node-N`, `pod-N`, `ns-N`, `host-N`, `zone-N.example`, `user-N@example.invalid`, numbered by first encounter in a fixed traversal order, so the same input is the same pseudonym within a package; public domain names keep their last label (`site-N.com`). Addresses: loopback, unspecified, link-local, multicast, and a short list of well-known public resolvers stay as they are; the rest are permuted prefix-preservingly with a keyed BLAKE3 function (Crypto-PAn style), so addresses that share a /24 (or /64) still share one, and a private address (RFC 1918, ULA, CGNAT) keeps the bits that make it private. A MAC keeps its OUI (the make, not a person) and has the rest permuted.
- **Levels.** `strict` (default): the pseudonyms above, no query names anywhere (counts only), no local zone contents, no free text, WARN and ERROR log lines only. `standard`: the same, plus INFO log lines, top lists with pseudonymized names, and the query sample (`--query-sample N`, up to 1,000 rows, never at `strict`). `none`: real values (secrets still removed). `--reveal NAME` keeps one name readable. The manifest records the level, and per file the collector, size, truncation, and the redactions per category (counts, never values).
- **The log.** A `tracing` layer (`SupportLog`, in the `wayline` crate) takes events at INFO and above whatever `WAYLINE_LOG` says into a ring of 2,000 lines and, through a bounded channel (1,024) to a writer thread, into two files under `<data_dir>/logs/` of at most 1 MiB each (rotated when full; directory 0750, files 0640). A full channel drops and counts (the manifest reports the count); a failing write turns the files off and logs it once; with a read-only data directory only the ring remains. The files are on by default (owner, 2026-11-15); `[support] persist_logs = false` keeps only the ring. The lines are not redacted on disk (they carry client addresses): the redactor runs when a package is made, and the documentation says where they are.
- **Surfaces.** `wayline support-package [--level strict|standard|none] [--reveal NAME]... [--query-sample N] [--keep-map FILE] [--list] [-o FILE]`. `POST /api/v1/system/support-package` (admin; the options as the body; `?dryRun=true` returns the manifest only; the answer is the archive as an attachment; audited as `support.package` with the level, never the content). On the System page a section with the three levels explained, a preview of the manifest, and the download. **The pseudonym map is a second, short-lived download** (owner, 2026-11-15): with `keepMap: true` the answer carries the package's ID, and `GET /api/v1/system/support-package/{id}/map` (admin) returns it as plain text, one `pseudonym<TAB>original` pair per line. The node holds the map in memory only, never writes it to disk, removes it after the first download or after 10 minutes, and keeps one map at a time (a new package replaces it); the page tells the person it holds the real names and isn't for attaching to the issue; the download is audited like the package. The CLI's `--keep-map FILE` writes it to a file the person chooses. No agent scope and no MCP tool.
- **Cluster (a later phase).** `--cluster` asks each node over the cluster channel (`support.collect`; the entry node sends its key over the mTLS stream and each node redacts before answering), so unredacted data never leaves the node it is on.
**Alternatives rejected:** pattern-only redaction (fails open: a secret in a shape nobody listed leaks); an unredacted dump to review by hand (what people do now); uploading to a server (no infrastructure, and the privacy question); `tar` and `flate2` crates (a dependency for about 100 lines); reading the journal or the container log (not readable); random address pseudonyms (they lose the subnet structure triage needs); encrypting to a maintainer key (key custody; possible later).
**Consequences:** a small amount of disk writing for the log files (about 21 KB a day on the Pi at INFO, measured 2026-11-15; none with `persist_logs = false`); a classification table to keep current, enforced by a test; `none` still holds real names, so the page says so; free-text redaction is a best effort, not a guarantee, and the person is told to look the package over; the log files hold client addresses unredacted, mode 0640, which the documentation states.
**Verification (planned):** a fixture with every kind of secret planted, scanned for in raw, decompressed, base64, and URL-encoded forms at each level; the classification-completeness test; a fuzz target for the redactor (never panics, planted values never survive); determinism (same key and input, same bytes); a prefix-preservation property test for addresses; the size cap and truncation; the manifest's counts against a recount; log layer tests (ring bound, rotation, lines surviving a restart, a full channel dropping instead of blocking); `make bench-smoke` unchanged, since nothing runs on the query path.
**Decided by the owner (2026-11-15):** the UI offers the name map as a short-lived second download; the log files default to on. **Accepted 2026-11-16:** the owner asked for issue #50 to be built ("address issue 38 and issue 50") after being told that would be read as accepting this ADR as written; the decisions above stand. Built in phases: the log layer first, then the archive, redaction and pseudonyms, then the collectors and the three surfaces; `--cluster` stays a later phase.

## ADR-155 — Removing a node: a registry change plus a removed list that travels with every version (Accepted)
**Context:** GitHub issue #5 (v0.6.0). `spec/07` lists `DELETE /cluster/nodes/{id}`, but it was never built, and the registry (the primary's `nodes.json`) only dropped ephemeral members. A Pi replica rejoined from scratch got a new node ID and left its old record behind as a down, eligible voter: the Cluster page listed it (even as primary, its last state from a period as emergency primary), `failover.voters` counted it (four voters, three reachable), and `WaylineClusterPeerDown` fired for it for good. Two facts make removal more than deleting a row. A node removed while it still runs reconnects with its certificate (valid for up to 90 days), and `record_member` re-adds an unknown member as an ephemeral one. And an eligible node holds a copy of the cluster key (ADR-051), which no registry change can recall.
**Decision:**
- **The operation:** `DELETE /api/v1/cluster/nodes/{id}` (admin; agents `cluster:admin`), `wayline ctl remove-node <id>` and a Remove action on the Cluster page. The ID is the Cluster page's node ID, not a site or pod name (a destructive operation by a name that can match several nodes is a hazard). It runs on the primary; a replica's request goes there over the cluster channel (`cluster.remove`) and is audited as `cluster.node.remove` with the user and the entry node. It is allowed under a GitOps authority: membership isn't configuration (as maintenance, ADR-118). `?dryRun=true` runs every check and says what would happen (AGT-002).
- **Refused:** the primary (409 `node_is_primary`: promote another node first), an ID nobody has (404 `node_unknown`), a node that is up unless `force` (409 `node_is_up`), and, under automatic failover, a primary without its lease (503, like any publish).
- **What it does:** the ID goes onto the removed list first, then the record leaves the registry, and the member and stream entries are dropped. A crash between the two leaves a refused node that is still listed, and removing it again finishes. Voters are the registry's eligible nodes and witnesses, so the removed node stops voting at once.
- **The removed list** (`removed.json`, at most 512 IDs, oldest dropped first: node certificates last 90 days) travels in the signed manifest as a new optional field, omitted when empty and ignored by N−1. Every node refuses a stream from a listed ID: at its Hello, and for a stream that was open before, at its next frame. Replicas adopt it with the registry (an empty list from an older primary leaves theirs alone), and a promoted node keeps the one it has. So removal holds for a node that is still running, on every upgraded node, for as long as its certificate would have lasted; it can't renew without a stream.
- **The cluster key is not recalled.** The answer says when the node was eligible (`heldClusterKey`, and a note) and points at `wayline cluster rotate-ca` (T5.4c) for a node that is lost or can't be trusted. Removal doesn't rotate the CA: that is a multi-step change on every node, and for the usual case (a record whose machine is gone) there is nothing to protect. Rotating on every removal of an eligible node was rejected as heavy and surprising; a certificate revocation list was rejected because the removed list is the same thing keyed by what the stream authenticates (the node ID).
- **Failover:** removing a voter can leave fewer than three, which turns automatic failover into manual (ADR-056). The answer and the dry run say so (`automaticFailoverAfter`, a note); it isn't refused.
- **Agents:** not an MCP tool, like `cluster_promote` (`spec/13`): it needs `cluster:admin` and human approval. The REST route with its dry run is the agent surface.
**Consequences:** a node that rejoins needs a fresh token and an empty cluster directory (a new ID), as before. A removed node that still runs keeps dialing and being refused; the primary's event list says so (`disconnected: this node was removed from the cluster`), and its own log says the stream closed. A node one version behind doesn't know the list and accepts the removed node until it is upgraded: upgrade replicas first, as always. IDs are random from the node's key and never reused, so nothing needs undoing. Not covered: a removed node that holds the cluster key can still mint certificates for itself until the CA is rotated, as the answer says.
**Accepted** by the owner on 2026-11-15, with the choices above: removal by ID only through `wayline ctl remove-node` (not `wayline cluster remove`), `force` for a node that is up, no CA rotation by removal, no MCP tool, and the Cluster view listing registry members that haven't connected since the node started.

## ADR-154 — A Git-managed node takes over from an emergency primary through the election (Accepted)
**Context:** GitHub issue #3 (v0.6.0; a Kubernetes controller that is Git-managed plus native replicas, automatic failover, `config_authority = gitops`). While the controller is down a replica is elected and becomes an *emergency primary* (ADR-056, ADR-048): it coordinates on the last version and publishes nothing new. When the controller came back nothing moved the role: the takeover loop (ADR-048, review 05 q2) required `promote_plan(..).is_ok()`, and `promote_plan` refuses under automatic failover on purpose (ADR-056: a manual promote would bypass the votes). So the documented "takes over by itself after a minute" never happened with `failover = auto`, and a GitOps cluster stayed on an emergency primary that can't publish until someone ran a command that was also refused. The owner first accepted letting the takeover bypass that refusal (2026-11-14), then changed course the same day: a bare bypass leaves a primary that can't publish, because under `auto` a primary writes only while its election lease holds (`Cluster::may_publish`, ADR-056) and `promote` creates no election phase; the voters would also keep the lease they granted to the emergency primary.
**Decision:** under automatic failover the takeover is a handover plus an election, so ADR-056's rules (one vote per epoch, voter-granted leases, pre-vote, fencing) decide who is primary, as for any other failover.
- **The ask.** A node that can stand (not the primary, eligible, not a witness, holding the cluster key) and is Git-managed (`config_source = "gitops"`) sends the emergency primary the new `elect.handover` RPC once it has seen that primary up for the same 60 s as before. The asker is the stream's certificate, as for votes.
- **The answer.** The emergency primary agrees only if automatic failover runs, the authority is `gitops`, it is an emergency primary, and the asker is in the signed registry as eligible and not a witness, is Git-managed (from its Hello, ADR-049), and is up. Otherwise it says why. Agreeing starts the ADR-118 handover without a maintenance window: it stops renewing its lease and keeps serving DNS, stays ready, and keeps its alerts; it follows the new primary after the step-down. The ADR-118 give-up applies: no new primary within 60 s and it renews again (`handover_failed`). The asker waits 120 s before asking again.
- **The hold-back.** Under the `gitops` authority a node that isn't Git-managed doesn't stand while an eligible, Git-managed node is up (`Elector::standing`, the ADR-118 switch; it still votes). So when the controller is back, the election goes to it, and when the controller is down for good the replicas stand as before and one becomes the emergency primary. The hold-back is bounded: with no primary up for 60 s it ends and the node stands (an emergency primary beats none, e.g. when the Git-managed node is up but can't win).
- **Manual failover, and fewer than three voters,** are unchanged: the takeover is `promote` (ADR-048), as is a person's promotion.
- **Wire and state.** One new RPC kind on the existing stream; no new frame fields, nothing persisted. A node one version behind answers an unknown kind with an error, so the asker logs it and tries again later; the cluster is no worse off than before.
- **Trust.** Only a cluster member over mTLS can ask, and the registry (signed by the CA) decides whether it counts. A node that is eligible already holds the cluster key, so the ask widens nothing; the worst a misbehaving eligible node can do is make an emergency primary stop renewing for up to 60 s, which is an election and a re-election, and DNS never waits for it.
**Verification:** a simulation test (`clu_005_a_git_node_is_elected_when_the_emergency_primary_hands_over`) with one emergency primary, one Git-managed node and one that holds back: the Git-managed node is elected within one lease window, never while the old primary can write, the other node votes and never asks, and the old primary steps down. The randomized partition simulator already moves nodes in and out of `standing` (ADR-118), which is the switch the hold-back uses. Unit tests cover when a node defers, how long, when the primary agrees, and when a node can stand to take over. Not tested: a live cluster of Git-managed and native nodes (the failover drill in `deploy/cluster/` doesn't set the GitOps authority).
**Consequences:** with `failover = auto` and the `gitops` authority, a returning Git-managed node becomes primary again by itself about a minute after it is seen, plus an election (15 to 25 s of no config writes, DNS unaffected). If it can't win (no cluster key yet), the emergency primary keeps the role and is asked again every two minutes. A node that isn't Git-managed waits up to a minute longer to stand when the primary is lost while a Git-managed node is up. An emergency primary can still keep a cluster coordinated through a long Git-managed outage (certificate renewal waits for a primary), which `manual` doesn't do; the docs say so and let the owner of the cluster choose.
**Amends:** ADR-048 (the takeover under `auto`) and ADR-056 ("under a `gitops` authority an elected node that isn't Git-managed becomes an emergency primary": now only while no eligible, Git-managed node is up, or after the 60 s bound).
**Accepted** by the owner on 2026-11-15.

## ADR-153 — Stub zones: a recursive upstream with per-zone hints, a health check its servers answer (Accepted)
**Context:** DNS-022 (community request 2026-11-14). Conditional forwarding (DNS-017) asks the configured servers with RD=1 and returns their reply as is. A zone's own authoritative-only servers (BIND with `recursion no`, NSD, Knot, PowerDNS, internal AD-integrated or departmental masters) answer only their zones: for a delegated sub-domain they return a referral, which reaches the client as an empty NOERROR, and they REFUSE the active health check's `. NS`, so the upstream is benched and `upstream_down` flaps while every real lookup works. BIND solves this with stub zones; Unbound with `stub-zone`. The iterative resolver (ADR-074) already follows referrals with bailiwick and glue rules but always starts at the root, and the spec's `health_check_name` (spec/04 §5) was never built.
**Decision:**
- A stub zone is a `recursive://` upstream with `[upstream.recursive] stub_zone` and `stub_servers` (IP addresses, port 53). It sits in a group and is reached through a `[[route]]` like any upstream, so groups, strategies, breakers, views, the cache, and the API's forward model need nothing new.
- The resolver's `start()` picks, in order: the deepest cached cut strictly below the stub zone (a delegation its servers gave), else the stub's servers, else the root. A cached cut at or above the stub zone is the outside (public) view and never wins: the configured servers are used whatever the public delegation says (split horizon). A DS for the stub apex still goes to the parent.
- The servers are used as listed (BIND `static-stub`, Unbound's default `stub-prime: no`): the zone's NS set isn't fetched from them. Conservative: a NS set listing public or unreachable addresses can't take over, and nothing is learned that the operator didn't write. Priming the NS set (BIND `type stub`) is deferred until asked for.
- Stub names never trigger root priming, so a network with no route to the root still answers them at once. Names an answer leads outside the zone (a CNAME target, an out-of-zone server name) are resolved from the root by the same resolver, as `recursive://` does; the root never sees the stub zone's own names.
- Health: `Upstream::health_check()` probes a stub upstream for liveness only: its servers are asked the zone's SOA directly and any reply except SERVFAIL counts as up, REFUSED included (servers that host only the zones below a stub apex, such as per-/24 reverse zones under a /16 stub, refuse the apex itself; a server that answers SERVFAIL for its own zone is failing, so it doesn't count). `Upstream::stub_liveness()` is the one rule: the draft-upstream check `POST /checks/upstream` applies it too. Other upstreams ask `Upstream::health_question()` (`. NS`). Client lookups keep their usual accounting: a failed iterative resolution is a failed exchange, so serve-stale still applies to it.
- Managed forwards (ADR-040) take `stub: true`: the entry becomes one upstream `forward:<domain>#stub` (url `recursive://`, the stub fields) in the group `forward:<domain>`, with the same route and NTA as a forward. Servers must be IP addresses (`udp://` + address is accepted); anything else is refused with a hint. `GET /forwards` reports `stub` and the addresses. MCP `plan_forward_domain` takes `stub`; the UI's "Send a domain to another server" has a checkbox, named by what it means ("these servers only know this domain").
**Consequences:** Authoritative-only servers become usable as targets and stop flapping, and delegated sub-domains resolve. Ports other than 53, TSIG, and NS priming aren't supported. A stub zone's out-of-zone CNAME targets are resolved from the root rather than through the default group, which bypasses an encrypted forwarder for those names (documented). Plain forwards still health-check with `. NS`; making their check ask the route's apex is a separate change. A node one version behind refuses a configuration with the new keys (`deny_unknown_fields`), as with any new key: in a cluster, upgrade replicas first.

## ADR-152 — Internal names: their own top list, not hidden (Proposed)
**Context:** OBS-037. Once the kubelet points every pod at Wayline (FLT-017), the dashboard's top lists fill with the cluster's own names: Services asked constantly, and a pod's `ndots: 5` search list turns one lookup of `api.github.com` into three NXDOMAINs under `cluster.local` first. Reverse lookups of private addresses are the same kind of noise on any network. The only way to hide names was `[exclusions]` (OBS-022), which also drops them from the query log and exports, and so from the workload view's point. The owner chose a separate list, with private reverse lookups included (2026-10-19).
**Decision:**
- An internal name is a reverse name in the RFC 6303 private and local ranges (the same as `[special] private_ptr_nxdomain`), a name at or under `cluster.local` when `[kubernetes] enabled`, or one under a suffix in `[telemetry] internal_names` (at most 100; node-local like the rest of `[telemetry]`, so a replica one version behind never sees it).
- The aggregator counts an internal name in the hour's `internal` Space-Saving list (and the group's) instead of `domains` and `nxdomain`. The blocked list, the bad-answer lists, a device's own top domains, the time series, the query log, the live view, exports, and `/metrics` are unchanged: this sorts, it hides nothing.
- The check runs on the aggregator thread before privacy hashes the name (`Aggregates::record_private`): a few suffix lookups, no allocation. Top lists rebuilt from a privacy-hashed query log after a restart can't tell and count those names as domains.
- `GET /api/v1/stats/top?kind=internal` (with `group`; not with `client`), MCP `top_items` `kind: internal`, `hour_top` kind `internal`. A peer one version behind refuses the kind and is listed in `missingNodes`.
- The dashboard's Top domains card switches between **Internet** (the default) and **Internal**; the switch asks for one list at a time.
**Consequences:** The domains and NXDOMAIN lists change meaning for existing installs (less noise); history from before keeps both kinds in `domains`. A cluster domain other than `cluster.local` needs `[telemetry] internal_names` on each node: the chart doesn't write it, so a new chart still works with the previous image.

## ADR-151 — Failover drills: a maintenance window with a drop, a federated coverage report (Proposed)
**Context:** CLU-014 (owner request 2026-10-18). Routers hand devices two DNS servers (the Pi and the homelab's .112), but a stub resolver uses its first server until it stops answering, so on a healthy network nothing shows whether the second one works for every device; a passive "single-homed" finding would be guesswork. Design: `docs/design/failover-drills.md`.
**Decision:**
- **A drill is a maintenance window with a drop** (reuses OPS-010/ADR-118: readiness off, alerts muted, out of elections and the health level, the window file, forwarding, handover on the primary). For its targets (addresses or names, a group, or everyone) the node discards UDP queries after client identification and before rate limiting, and closes TCP, DoT, DoH and DoQ connections without an answer: the nearest thing to a dead node. Each counts as a new query status `drilled`.
- **Query path:** one relaxed load of the drill's end time (0: none); only during a drill, one `ArcSwap` load of the target set and a lookup. Never dropped: `[clients] infrastructure`, loopback, the node's own and other cluster nodes' addresses, and excluded devices (OBS-022).
- **Bounds:** 15 to 300 s, default 60; the cap is not configurable (a long drill is an outage). Ends on expiry or `DELETE`. A restart **cancels** a drill (unlike maintenance, which resumes).
- **Preconditions** (409 `drill_refused` with the reason): another node ready and answering in the last 5 minutes; no maintenance on the node and no drill anywhere in the cluster in the last 10 minutes; no pinned or baking rollout (CLU-013); health not `severe`; targets that resolve to a device seen on the node in the last hour (unless everyone). Not a configuration change: allowed under GitOps authority, audited, `operator` role; agents need the scope `ops:drill` (not in the defaults) and a reason.
- **Coverage:** a per-client seen table on the telemetry thread (baseline, affinity; 4,096 cap, persisted); a per-client window map on every node while any node drills (learned from the heartbeat's new `drill_id`), frozen 60 s after the end; the drilled node merges the parts (federated read, retried 5 minutes) into a saved report (last 50 kept) with verdicts `followed` (answered elsewhere after the first drop, by 5 s after the end) / `stuck` (≥ 3 dropped, no such answer) / `quiet` / `elsewhere`, time to failover, and `returned` vs sticky after 15 minutes.
- **Interfaces:** `POST/DELETE/GET /api/v1/nodes/{id}/drill` (`dryRun`), `GET /api/v1/drills[/{id}]`, `GET /api/v1/clients/affinity`; MCP `plan_failover_drill`, `drill_report`; the Cluster page's **Drill…** and Drills list; metrics; annotations `drill.started`/`drill.ended`. Never a health reason.
**Consequences:**
- The first real drill should be on the owner's own laptop for 30 s, then a group, then everyone; never run against the live Pi without the owner's go.
- Scheduled drills and a REFUSED mode were open questions; the owner said yes to both (below), and both are built.
- Devices that never queried during the window are `quiet`: a drill can't tell an idle device from one without DNS.

**Amendments at implementation (T15.2, 2026-10-19):**
- **Closing connections:** a new `Response::Close` in `wayline-net`. TCP and DoT close the connection; UDP drops; DoH and DoQ answer nothing but keep the connection, because HTTP/2 and QUIC multiplex other queries on it.
- **"Loopback" is the node itself:** `127.0.0.1` and `::1` are never dropped, nor held by FLT-017's analytics hold. Other 127.0.0.0/8 addresses are ordinary clients: the cluster e2e's stub resolvers bind them. Masking's infrastructure list (which has all of 127/8) is used without its loopback entries.
- **Who's in the report:** the targets seen on the node in the hour before (the baseline's targets), any device the node dropped, and any device another node answered during the window. A non-target the drilled node answered as usual is left out. A target with 1 or 2 unanswered queries and nothing elsewhere is `quiet`: too little to tell.
- **The window starts at once:** the drilled node calls every peer (`drill` peer call, 1 s deadline) before it drops anything, and the heartbeat's `drill_id` is the fallback. A new heartbeat flag `drills` tells an older peer (missing) from one that recorded nothing.
- **Returned:** checked from the drilled node's seen table (to the second) 15 minutes after the end.
- **Seen table size:** each entry keeps 7 daily counts for the affinity view, about 70 bytes rather than the design's 40 (under 300 KB at the 4,096 cap).
- **Markers:** `drill.started` and `drill.ended` are new marker kinds; a drill's maintenance window leaves no `maintenance.*` markers of its own.
- **Test hooks:** `WAYLINE_DRILL_GAP_SECS`, `WAYLINE_DRILL_RETURN_SECS`, and `WAYLINE_DRILL_RETRY_SECS` shorten the 10-minute gap, the 15-minute check, and the 5-minute retry for the cluster e2e. `WAYLINE_DRILL_IGNORE_HEALTH` passes the health check (shown as ignored in the checks): the e2e's nodes have no working upstream, so their health is severe.
- **CLI:** `wayline ctl drill start|stop|report` over the API (the design's local `wayline drill` subcommands are the same calls; only `ctl` is built).

**Owner decisions (2026-10-19, the open questions):**
- **Scheduled drills: yes.** `[drill] schedule = "monthly"` with `nodes` (the nodes that drill themselves), the targets (`group` or `clients`, else everyone), `for_secs` (default 30), `hour` (default 3) and `tz`, and `mode`. The day is in the first week, picked from the node's label and the month (FNV-1a), so it moves from month to month; the node tries once a minute through the hour, skips the month if a precondition fails all hour, and never drills within 7 days of another drill. The report goes out through a new one-off alert kind `drill_report` (any drill, scheduled or not, reports ended in the last 2 hours) to whatever destinations the rule names, email included. Shared configuration, so `nodes` says where it runs.
- **REFUSED mode: yes.** `mode: "refused"` (API, form, MCP, `ctl --refused`, `[drill] mode`): the node answers REFUSED with extended error 14 (Not Ready, "failover drill") at once, still counted as `drilled`. Drop stays the default; the preview says the REFUSED drill is faster but less realistic.
- **The live Pi: yes**, laptop first for 30 s, then a group, then everyone.

**After the first live drills (2026-10-19, owner go):**
- **What ran:** the laptop was skipped: on Wi-Fi its only DNS server is the homelab's 192.168.5.112, so the Pi never sees it (only the agent's own test lookups). The IOT group for 30 s; then everyone except the homelab server 192.168.5.2, for 30 s. The homelab server was left out because its only DNS server is the Pi and k3s's CoreDNS forwards through it, so dropping it would cut external DNS for the host and its pods.
- **Two verdict rules were too loose, and are tightened** (owner yes): an answer elsewhere counts as following only by 5 s after the end (`FOLLOW_GRACE_MS`): after that the drilled node answers again, so it proves nothing (the IOT drill had a "48.6 s failover" in a 30 s drill). And a target with nothing dropped is `quiet`, not `followed`, even when it asked another node (the second drill dropped nothing at all, yet said 5 followed and 100 % coverage). A device that asked the other node both before and after its first drop still follows, with no time. The windows still record 60 s after the end.
- **A drill on a resolver pod (owner go):** the pod left the EndpointSlice about 14 s after the start (`balancerSwitchMs` 12,652; 3 of the first 13 probes on .112 timed out, none after). Two changes (owner yes): the chart's readiness probe is every 2 s with 2 failures (about 4 s, for maintenance and real failures too), and **the primary relays**: a node reaches only the peers it has a stream to (a resolver pod only the primary; the Pi no resolver pod), so the report had missed every node but the drilled one and the primary, on the Pi's drills too. A new peer call `relay` on the primary passes a window notice or a read (part, list, report, active, seen) on to its peers that the caller didn't reach, and answers with theirs; never a start or end, never a relay. A node that learns of a drill this way has no heartbeat from the drilled node, so its window runs to the drill's end (the cutoff comes from the drilled node's own end), and it holds the one-drill-at-a-time rule until then plus the gap. An older primary refuses the call: the report is as before.

## ADR-150 — Kubernetes workloads as devices: a read-only pod watcher on the controller, a synthetic analytics key, groups from labels (Proposed)
**Context:** FLT-017 (owner request 2026-10-18). On the homelab k3s node, pods are clients like any other, but a pod address names nothing and changes on every rollout, so a Deployment's three replicas look like three short-lived devices and per-device analytics (baselines, rhythm, timeline, new-device status) restart each time. Nothing in the code talks to the Kubernetes API today, and the chart mounts no service-account token (ADR-120 keeps secrets off resolver pods). Design: `docs/design/kubernetes-workloads.md`.
**Decision:**
- A **workload** is `(namespace, kind, name)`, kind `deploy`/`sts`/`ds`/`job`/`cronjob`/`pod` (`rs` when a ReplicaSet lacks `pod-template-hash`), derived from the pod's `ownerReferences` alone; a Job whose name ends in `-<digits>` is a CronJob run (suffix stripped). Text form `ns/kind/name`. Host-network pods are skipped.
- **Watcher:** only the process that has a service-account token (the controller in `scaled`/`daemonSet`, the pod in `allInOne`) lists and watches `pods` and `namespaces` with the existing rustls HTTP client and a minimal `serde` struct: no Kubernetes client crate. Token re-read every 5 minutes; `410 Gone` or any error re-lists after a jittered 1–60 s backoff; a full re-list every 10 minutes. A node without the in-cluster environment logs one `info` line and does nothing.
- **Table:** `Workloads` in `wayline-policy`, an `ArcSwap` rebuilt (debounced 500 ms) on change, capped at 20,000 pod addresses. Node-local operational state like the neighbor table: no configuration version, no snapshot replication. The controller pushes it to peers on change (peer call `workloads.table`, debounced 2 s) and peers pull every 60 s; older peers answer "unknown call" and are skipped.
- **Query path:** `ClientTable::identify` consults the table after client ID, EDNS MAC and neighbor MAC, before IP/CIDR and the network group, only when the table is non-empty; a hit is `IdSource::Workload`. A workload wins over a `[[client]]` keyed by a pod address (stale after a rollout).
- **Groups:** pod label `wayline.io/group` > namespace label > first `[[kubernetes.map]]` rule (namespace glob, optional kind) > `[kubernetes] default_group` > the network group or `default`. The table stores group **names**; indices are resolved against the current `ClientTable` whenever either changes, so a configuration reload can't leave a stale index. An unknown group from a label is logged once per value and treated as unset; an unknown group in `[[kubernetes.map]]` is a validation error.
- **Analytics key:** the aggregator substitutes a synthetic address for the pod address, for analytics only, where an event is drained: the RFC 6666 discard prefix `100::/64` followed by the first 8 bytes of BLAKE3(`ns/kind/name`). (The design note said 12 hash bytes after `100::`; that would leave the discard prefix, so the prefix keeps all 64 bits.) The query log keeps the real pod address.
- **Names at read time** (extends ADR-125): pod addresses carry up to 8 `(workload, from, to)` intervals over 30 days, persisted to `<data_dir>/workloads.json` hourly and at shutdown; the query log, timeline and live tail name a row by the workload that held its address at the row's time. A deleted pod's address stays mapped for 30 s (in-flight queries), then moves to history.
- **Chart:** `kubernetes.enabled` (default `false`) mounts the token on the controller/allInOne pod only, creates a ClusterRole with `get/list/watch` on `pods` and `namespaces` and nothing else, and writes `[[forward]]` entries (cluster domain and optional pod/service reverse zones, with a DNSSEC NTA) to `kubernetes.clusterDns`, which the schema requires when enabled. `service.dns.clusterIP` fixes the DNS Service address for the kubelet's cluster DNS.
**Consequences:**
- One `ArcSwap` load and hash lookup per query when the table is non-empty, none otherwise; one lookup per event on the telemetry thread.
- The API server being unreachable leaves the last good table in place; `kubernetes_stale` makes health **degraded** after 15 minutes, and `wayline_kubernetes_*` metrics count errors. Answering is never affected (CLU-004).
- Pods are only seen as themselves when they query Wayline directly (cluster DNS pointed at it, or per-workload `dnsConfig`); through CoreDNS forwarding they all appear as CoreDNS.
- A CronJob's runs are one device; the run name is evidence.
- Non-goals: answering `cluster.local`, namespace egress allowlists, more than one Kubernetes API per controller.

**Amendments at implementation (T15.1, 2026-10-19):**
- **Another controller owns the pod** (an operator's custom resource; the design named only the built-in kinds): that owner is the workload, kind = its kind in lower case, so its pods stay one device across restarts. A map rule can't name such a kind (the validated list is the built-in ones); a namespace rule or a label covers it.
- **A pod first seen terminating** (or finished) is never added: it has no queries of its own to attribute. One seen running and then deleted keeps its addresses for the 30 s grace period.
- **The chart's forwarding** is TOML the chart appends to the values file (`[[upstream]] kubernetes-dns`, `[[upstream_group]] kubernetes`, a `[[route]]` with a DNSSEC NTA), not a separate file: layered files replace arrays, so a `[[upstream]]` in `config` would otherwise drop it. Reverse zones are the pod and service CIDRs rounded down to whole octets (IPv4 only). Kubernetes options go through the chart's values, not a `[kubernetes]` table in `config`.
- **Per-workload counts** (queries and blocks over 24 hours, last seen) are kept per node on the telemetry thread, only for events whose client is a workload key (at most 20,000 workloads), and summed across nodes for `GET /api/v1/kubernetes/workloads` (`Read::WorkloadCounts`; a node that doesn't answer is in `missingNodes`).
- **Time-aware filters:** `client=<workload>` on the query log, the vqlog `client` condition, and the device timeline match a pod address only while that workload held it (from the history). The query log searches the addresses (at most 64, `clientTruncated`) and then drops rows outside the workload's stretches, so a page can hold fewer rows than `limit`.
- **API-made map rules come first**, before the files' rules (first match wins), so "Add to group…" on one workload wins over a namespace glob in the files; they replace or hide a file rule with the same key (`namespace/kind/name`, `*` for any).
- **Simulation** replays with an empty workload table: a pod address takes the group its row was logged with (what the simulator already does for devices recognized by MAC), so changing a map rule isn't simulated.
- **Extra metrics:** `wayline_kubernetes_watching` (1 on the node that watches, which the alert needs) and `wayline_kubernetes_addresses_dropped`.
- **Rebuild debounce 50 ms, not 500 ms:** a Job's pod asks DNS within about a second of getting its address; at 500 ms its first queries counted under the address (seen on a kind cluster: a CronJob at zero queries). A rebuild of hundreds of pods costs well under a millisecond on the watcher's thread. A pod's first queries can still beat the table; the query log names them by the workload anyway (the address's first stretch starts at the pod's creation).
- **The analytics wait up to 2 s for an unknown address:** even at 50 ms, a CronJob run's queries (about a second after its pod is created) beat the watch event that carries its address, so each run counted as a new device under its bare address and the workload showed zero queries. While Kubernetes is on (from the node's start, before the first table arrives), the aggregator holds a query from an address the table doesn't name for up to 2 s (at most 8,192 records, about 2.5 MB), then counts it keyed by the table it finds. A table change lets everything out at once, so each address's records stay in order. The query log, the live tail and the exports are never held; only the aggregates and the anomaly engine wait. The cost on a node that also serves a LAN: its devices' dashboard numbers lag by up to 2 s while Kubernetes is enabled.
- **A restart of Wayline keeps the workload analytics:** the startup replay of the query log (OBS-004) keys each row by the saved history (the workload that held the address at the row's time), so the restored hours list workloads, not pod addresses. Each workload's 24-hour counts are saved hourly and at shutdown in `workload-counts.json`, beside `workloads.json` but separate, because counts are per node and the table travels to peers. They are folded back in at start. A crash loses at most the last hour's counts.
- **A map rule applies at once:** a configuration reload wakes the watcher, which rebuilds the table if `[kubernetes]` or the group names changed. Before, it waited for its next one-second tick, and a query right after "Add to group…" could still get the old group (found by the Playwright test). Other nodes get the rebuilt table by push, within a few seconds; the preview says so.
- **Table memory:** the first build took 544 KB of heap for 1,000 pods (AC 8 asks under 300 KB), mostly per-address history vectors with spare capacity, a sparse hash map, and a copy of the workload name per interval. The history is now a sorted array of exact-size lists, searched by binary search because it's never read on the query path. Names are shared strings, one per workload. Measured: 288 KB (`flt_017_table_and_history_for_1000_pods_under_300_kb`).
- **Test hook:** `WAYLINE_KUBERNETES_FIXTURE=<file>` makes a node watch a JSON file of pods and namespaces instead of an API server (the cluster e2e, the UI tests, demos).

**After the first live rollout (2026-10-19):**
- **The chart's route to CoreDNS is node-only.** Upstreams, groups and routes are shared settings, so the primary in the homelab's k3s cluster replicated `kubernetes-dns` (`udp://10.43.0.10`) to the Pi. The Pi can't reach a ClusterIP: every `cluster.local` lookup there timed out to SERVFAIL, and its health went **severe** ("no upstream in group kubernetes is answering"). The design never considered a cluster with members outside Kubernetes, and the Helm e2e has none. `node_only = true` (CLU-006, until now on `[[record]]` only) now also works on `[[upstream]]`, `[[upstream_group]]` and `[[route]]`, and the chart sets it on all three. The primary leaves them out of the shared part; a replica keeps its own and, if a shared upstream or group has the same name (an older primary, mid-rollout), uses its own instead. Validation refuses anything shared that points at a node-only entry: a shared group listing a node-only upstream, or a shared route, a client group's `upstreams`, or `upstream_check.reference` naming a node-only group. The conservative choice: a narrower `[kubernetes]`-only switch would hide the same problem for anyone forwarding to a network only one node reaches. Test: `flt_017_kubernetes_route_stays_on_the_nodes_in_the_cluster`.
- **Reverse zones and a node whose DNS is Wayline:** CoreDNS's `kubernetes` plugin passes reverse names it doesn't know (`fallthrough in-addr.arpa`) to its `forward`, the node's DNS servers. Once those include Wayline, an unknown pod-range PTR would loop. The homelab leaves `podCidr`/`serviceCidr` empty; the values comment says when to.
- **Wayline's own pods ask CoreDNS.** With the kubelet's cluster DNS pointed at Wayline, the chart's own pods (`ClusterFirst`) would ask their own Service first, so a restart of all of them depends on CoreDNS second answering after a timeout. `kubernetes.ownPodsUseClusterDns` (on by default) gives them `dnsPolicy: None` with `clusterDns` as their only server and the usual search list; it only applies with `kubernetes.enabled`, where `clusterDns` is required.

## ADR-149 — HTTPS on the API listener: your certificate or a self-signed one, plain HTTP redirected (Proposed)
**Context:** API-003 wants TLS for anything carrying passwords; ADR-029 left TLS on the API listener for later (the session cookie's `Secure` flag and HTTP Basic depend on HTTPS, which until now only a TLS proxy in front could give). The live review of 2026-10-14 (item 8) found the Pi's UI on plain HTTP: sign-in form passwords cross the LAN in the clear. The owner chose a self-signed certificate made on first start for the Pi, and a redirect for plain HTTP on the same port (2026-10-18).
**Decision:**
- `[api] tls = { self_signed = true }` makes an ECDSA P-256 certificate (every browser accepts the algorithm) on first start, for `localhost`, `127.0.0.1`, `::1`, the host's name and `<name>.local`, the listen address, and the addresses the host reaches the network from; kept in `<data_dir>/api-tls/` (the key readable by the user only) and reused. It never expires (rcgen's defaults); deleting the directory makes a new one. `{ cert, key }` uses the operator's PEM files, re-read within 10 s like the DNS listeners' (`CertStore`).
- The listener tells TLS from plain HTTP by a connection's first byte (0x16, a TLS handshake record). Plain requests get `307` to the same URL over `https://` (temporary, so turning TLS off again leaves no cached redirect), except `/livez`, `/readyz`, and `/healthz`, which keep answering plain health checks (`wayline health`, the Compose healthcheck). HTTP/1.1 only, as before.
- Requests over the listener's TLS carry a marker extension (`TlsConnection`) that `is_https` honours from any peer, so the session cookie is `Secure` and HTTP Basic works, exactly as behind a trusted TLS proxy.
- HSTS (`max-age=31536000`) only with the operator's own certificate: with HSTS a browser offers no way past a certificate warning, and a self-signed certificate is one until it's trusted.
- If the certificate can't be made or loaded, the API stays off (logged) rather than serving plain HTTP; DNS keeps answering. Changing `[api] tls` needs a restart (the API listener starts once), and a reload says so.
- `wayline ctl` and `wayline mcp --stdio` use `https://` when the config has `[api] tls`, trust the node's own self-signed certificate, and take `--ca-file` for another node's.
- The listener checks (OBS-020) include the web UI (`proto = "api"`): a `GET /livez` over HTTPS, and its certificate's expiry, SHA-256 fingerprint, and names, with the same health reasons, alert rule, and metric as the DNS listeners' certificates. It never counts toward `not_serving` (that's about DNS). Every listener's certificate now shows its fingerprint and names too.
**Consequences:** sign-ins on a home network are encrypted with no setup beyond one line, at the cost of a browser warning (or importing the certificate once). The Helm chart is unchanged: in Kubernetes an ingress terminates TLS. The cookie's `Secure` flag stays conditional (ADR-029): plain HTTP without `[api] tls` still works.

## ADR-148 — Stream upstream connections: handshakes outlive their query, silent connections are closed, every connection is counted (Proposed)
**Context:** the live review of 2026-10-14 (item 5): about 2 % of DoT attempts to Quad9 failed (network errors, about twice the timeouts), hidden by retries, and forwarded answers took 51 ms at p90 with a 10 ms round trip. UPS-008 asks for pooling with an idle timeout, and `spec/04` §5 lists the pool size and TLS handshake count among the exported metrics, which didn't exist; nothing showed how often connections opened or why they ended. Two gaps were found in the pool: a new connection was opened inside the query's attempt timeout (about 3 × the EWMA + 50 ms, often under 100 ms), so a handshake slower than that was abandoned with the query and the next query started another; and a connection dropped silently along the way (no FIN, no reset) stayed the least-loaded one in the pool, so every query on it timed out until TCP gave up, possibly for minutes. The owner asked for the item to be fixed (2026-10-18).
**Decision:**
- A pool opens a connection in a task of its own: the query's timeout still applies to the query, but the handshake finishes and the connection joins the pool for the next one.
- A pooled connection with a query waiting 3 s or more, and nothing at all received in those 3 s, is closed (`unanswered`); queries still waiting on it get a closed channel and retry once on a new connection (the T10.9 retry). 3 s is longer than any attempt timeout (at most 1 s), so a single slow answer on a quiet connection isn't mistaken for a dead connection. Waiters that gave up are dropped 3 s after their query went out, so a connection can idle out again.
- New metrics per stream upstream (TCP, DoT, DoH, and UDP's TCP fallback): connections opened (`ok`/`failed`), the time spent opening them, TLS handshakes `full`/`resumed`, pooled connections closed by reason (`idle`, `server`, `write_failed`, `unanswered`, `unused`), retries on a fresh connection, and open pooled connections.
- Not done yet: RFC 7828 (edns-tcp-keepalive, to learn the server's idle timeout) and keeping a connection warm with periodic queries. The new metrics show whether servers close idle connections first (`reason="server"`) and how often a quiet upstream reconnects, which decides whether either is worth it.
**Consequences:** a silently dropped connection costs its queries at most about 3 s once, instead of a timeout per query until TCP gives up; a slow handshake is paid once, not once per query. Connection churn and session resumption can be read from metrics. Each connection with queries waiting wakes every 500 ms to check; an idle one doesn't.

## ADR-147 — A list that shrank a lot waits for the same content again (Proposed)
**Context:** FLT-004 keeps a list's last good copy when a download fails, and refuses bodies that can't be a list (empty, HTML, mostly invalid lines, over the size cap). A body that *is* a list but much shorter passed every check: in the live review of 2026-10-14, hagezi-tif went from 2.55M to 1.53M lines over ten days, unnoticed. A truncated mirror or a source caught mid-rewrite would have dropped blocking the same way. The owner chose to add a guard (2026-10-18).
**Decision:**
- `[filter] max_shrink_percent` (default 50, 0–100; 100 = off). A URL list's download that differs from the stored copy and has lost more than that share of its lines is *held*: not stored, not compiled; the stored copy, its validators, and its schedule stay (a held download isn't a failure, so there's no early retry); its hash is kept in the list's metadata and the reason is the list's error on the Lists page and in the log.
- The next download with the same hash is accepted (the next scheduled refresh, or a manual one: "Refresh now" is the way to accept a shrink at once). Different content is judged afresh against the stored copy.
- Not held: stored copies under 1,000 lines (their size swings with a few edits), `path` and inline lists (they shrink because someone edited them), and a changed source URL.
**Consequences:** a list that genuinely shrinks a lot takes one refresh interval longer to apply (the stored, larger copy keeps blocking meanwhile, the safe direction). A source that keeps serving different truncated bodies is never accepted while each one stays below the threshold, which is the point. Gradual shrinking (like tif's, a few percent a day) isn't caught; the Lists page's line counts remain the way to notice that.
The Helm chart's `WaylineListStale` alert (FLT-004, PR #70) means "the last success is over 48 hours ago **and** the latest refresh failed" (`wayline_list_last_success_timestamp_seconds` age and `wayline_list_fetch_consecutive_failures` > 0, joined on instance and list), not a literal "failing for 48 hours" (`06` §8's sentence is an example for the in-app rules). So a held list is not a failure for it (the in-app `list_failing` rule reports it, since it reads the list's error), and a refresh task that panics leaves the failure count at 0, so that stall isn't covered.
A list that has never succeeded exports a failure count but no last-success time, so that rule can't see it, and it is the commonest real failure (a mistyped URL on a new list, an empty data directory after a pod restart). The chart's second rule, `WaylineListNeverLoaded`, covers it: `wayline_list_fetch_consecutive_failures > 0` `unless on(instance, list)` `wayline_list_last_success_timestamp_seconds`, with `for: 1h`. The count is 0 until a first refresh (its download attempts included) has failed, and the fetcher then retries a failing URL or file list 5, 10, 20 and 40 minutes after its previous refresh started, then hourly (`next_attempt`: counted from `last_attempt`, which is set when a refresh starts). With fast failures the refreshes start about 0, 5, 15, 35 and 75 minutes after the first, so an hour is four failed refreshes in a row; refreshes that time out stretch the gaps. A node still on its first fetch never alerts, and neither does a network that is back in time for the refresh at about 35 minutes; one that returns later can start the alert at the hour, and it clears by itself at the next refresh (about 75 minutes). A list that succeeded once belongs to `WaylineListStale` only. An inline list that fails to load is reported by it too, since inline lists never export a last success; the retry times above are not promised for it.
A list the configuration disables (`enabled = false`) is left out of the `wayline_list_*` metrics, at export time (`render_lists`, on the running configuration's `enabled`): the fetcher keeps its state, so enabling it again needs no download and the values come back, but a list nobody is fetching no longer keeps either alert firing (it used to, until the node restarted). A list the configuration doesn't hold, such as a blocked service's, is still exported. The Grafana "Lists" table drops a disabled list's "hours since update" the same way. Still open (an owner decision): a `wayline_list_held` gauge, which would give a held list a chart rule.

## ADR-146 — Supply chain: auditable binaries, SBOMs from them, keyless image signatures, reproducible builds (Proposed)
**Context:** T10.10 (NFR-005: `cargo-deny`, `cargo-auditable`, a CycloneDX SBOM, cosign-signed images, reproducible builds). `cargo-deny` already ran in CI and the binaries were already minisign-signed (ADR-046); the rest was missing. Two clean builds of the same tree differed: C code linked into the binary (mimalloc) embeds `__TIME__`, and the build date stamped into `--version` was the time of the build.
**Decision:**
- Release binaries are built with `cargo auditable` (pinned, checksum-verified like the other build tools): a compressed dependency list in a `.dep-v0` section, which CI checks is present in every binary.
- The SBOM is read from the binary, not from `Cargo.lock`: `syft` (pinned) writes one CycloneDX JSON per binary (`wayline-<arch>-linux.cdx.json`), checked to list the crates it should, published with the release, and covered by the minisign-signed `SHA256SUMS`.
- Images are signed by digest with cosign, keyless (the image workflow's GitHub OIDC identity; Fulcio certificate, Rekor log), on every push to `edge` and every release tag; the workflow verifies the signature it made, and `deploy/release/verify.sh` checks it for stable releases. No signing key to keep.
- Builds are reproducible from the commit: the build date is the commit's time, and `SOURCE_DATE_EPOCH` (the commit's Unix time) is passed to the Docker build, so compilers take `__DATE__`/`__TIME__` from it and BuildKit stamps layers with it. A nightly job builds the amd64 release binary twice without cache and fails if they differ.
**Consequences:** `--version`'s "built" date is the commit's date. Reproducing a published binary needs the same build arguments the workflow passes (all derived from the commit and the run: version, commit, date, channel, `SOURCE_DATE_EPOCH`). The image job needs `id-token: write`. The nightly reproducibility check costs two uncached builds (about 20 minutes each on a runner).

## ADR-145 — A recompiled filter goes live before its FSTs are written (Proposed)
**Context:** T10.3 (FLT-003, `00` §5: a 2M-name recompile within 8 s on a Pi 4). On the Pi the one-thread recompile took 11.8 s, 8.1 s of it building the domain FSTs (the `fst` crate's builder, about 4 µs a name on one core); two threads cost more p99 during the compile, so the owner kept one thread (2026-10-17) and chose this change. The FSTs are the snapshot's on-disk form (cold start, replication, the walk fallback); queries are answered from the hash index (ADR-020), which `load` used to build from the FSTs after the compile.
**Decision (owner, 2026-10-17: "I'll follow your recommendation"):**
- The compile merges the sorted records twice. The first pass computes each name's list set as before and fills the lookup index directly; with the modifier and regex tables (written first) it makes a matcher over a *pending* snapshot (no FSTs), which the server serves at once. The second pass writes the FSTs and `listsets.bin` exactly as before, and the snapshot directory is finished as before.
- When the finished snapshot is loaded, it reuses the pending matcher's index (same version, same list-set table) instead of building another; the FST pages are released at once.
- The 8 s gate is measured to when the recompiled filter answers (`CompileTimings::ready`); the total compile is reported too.
- If the second pass fails (a full disk), the previous filter is put back, so a node never serves a filter it has no snapshot of.
- Not for: a pinned cluster (the pin is served), or a snapshot past the index's 65,536 list sets (it waits for the FSTs and uses the walk, as before). Replicas still get the finished snapshot, after the second pass, as before.
**Consequences:** a list change answers about 40 % sooner on the Pi; the compile does a second merge pass after that (more CPU in all, at `SCHED_IDLE`), and holds the index while writing the FSTs (the compile's peak grows by the index, about 11 bytes a name). The index is sized from the record count, not the distinct names (a few percent larger when lists overlap). While pending, `Snapshot::domain_hits` (a test and explain helper over the FSTs) returns nothing; explain itself goes through the index.

## ADR-144 — Memory: purge freed memory at once, release code pages after one-off work (Proposed)
**Context:** T10.2 (NFR-001, `00` §5: ≤ 20 MiB idle, ≤ 64 MiB with 1M names and 100k cache entries). With the shipped musl build the node measured 22.7 MiB idle and 71.4 MiB loaded. Two things held memory nothing used: mimalloc's 10 ms purge delay kept a compile's freed pages (a 170 MiB peak, about 5 MiB after), and about 15 MiB of the 25 MiB of code stayed resident after running once at start-up, plus the kernel's fault-around neighbours.
**Decision:**
- mimalloc's `purge_delay` is set to 0 at the start of `run`: freed pages go back to the OS right away. The query path doesn't allocate (NFR-002), so the extra `madvise` calls land on misses, compiles, and background work.
- 15 s after start-up, and after each filter index build, a background thread drops this process's mappings of the executable's read-only pages that hold no private (copy-on-write) copies (`MADV_DONTNEED`). The pages stay in the page cache; code that runs again maps them back with a minor fault. Writable mappings and any with anonymous pages are never touched.
- Both live in `wayline-net` (the only crate allowed `unsafe`), using the `libmimalloc-sys` already linked (no new crate).
**Consequences:** idle 13.7 MiB, loaded 60.0 MiB, compile peak 97.5 MiB (shipped build, `bench/memprobe.py`). The first query after a trim may take a few minor faults (microseconds each) for code that was dropped. RSS creeps back up by the code periodic work touches (about 1 MiB over 3 minutes in the probe). Off Linux both are no-ops.

## ADR-143 — Cluster members are trusted by the registry, never by their word (Proposed)
**Context:** T10.7 security review (`docs/security-review.md`, findings C1, C3–C6). A member the registry didn't list (a resolver pod that left or expired, then reconnected with its still-valid certificate) was taken at its word: its Hello's eligibility was recorded, so it could get the cluster key, and its epoch could fence the primary. Pods also received every user's password hash and TOTP secret, and could ask other nodes to run simulations.
**Decision:**
- A member the registry doesn't know comes back as a plain **ephemeral** member: not eligible, not a witness, no key share, no epoch announcements, and it expires again when it stops being heard from. A cluster from before registries (taken at its word before) has to re-join such nodes; every release since v0.1 records members at join.
- Vote requests are answered only for candidates the registry lists as eligible and not witnesses.
- RPC answers count only on the stream of the peer that was asked (C2); request IDs start at a random value.
- The users-and-tokens blob isn't served to ephemeral or unknown members, and pods (`[cluster] ephemeral`) don't fetch it and drop any copy an older version gave them. Pods serve no API (the chart's API Service selects only the controller), so nothing users do changes.
- Peers the registry doesn't list are treated as ephemeral for forwarded writes, maintenance, rollouts, and simulations; ephemeral members can't run simulations, and a peer's simulation can't name a list file this node doesn't read, turn on link-local downloads, or exceed this node's window and limits.
- The primary accepts at most 30 joins a minute (`429` past that). A sender may have 4 unfinished shipped segments; a segment for an hour outside retention (or more than a day ahead) is acknowledged and dropped (an error would stall the sender); only registry members can ship.
**Consequences:** before rolling this out, each live node's registry must list every node (a read-only check), or the change could demote one. A pod scale-out of more than 30 in a minute takes a little longer.

## ADR-142 — Account changes need a signed-in session (Proposed)
**Context:** T10.7 security review (finding A1). Any credential (an API token, an agent token, HTTP Basic) could change its account's password and two-factor sign-in, and create or revoke the account's tokens. A leaked token could then take the account over, or mint tokens that outlive its own revocation.
**Decision (owner, 2026-10-17: "Signed-in sessions only"):**
- `POST /auth/password`, `POST /auth/totp/{setup,enable,disable}`, `POST /tokens`, `DELETE /tokens/{id}`, and `POST /displays` answer `403` unless the request comes from a signed-in session (cookie and CSRF token). Revoking a display (`DELETE /displays/{id}`) stays open to admin tokens: it only takes access away.
- The current password in those requests is checked like a sign-in (A2): the bounded concurrent checks, failures counted, and the account locked after five.
- A password changed or an account disabled on the primary ends that user's sessions on replicas too, and drops cached Basic results (A3).
- A token made in two writes (an agent's or a display's) is deleted if the second write fails (A4).
**Consequences:** scripts that minted tokens with a token must sign in first (`POST /auth/login`, then the cookie and `X-CSRF-Token`); the shipped e2e scripts already did.

## ADR-141 — Wall layouts for the screen's size and shape (Proposed)
**Context:** T14.15 (OBS-035; owner request 2026-10-17: "various sized screens ... we will not be using the available real estate"). One panel at a time wasted ultrawide, portrait, and large screens.
**Decision:**
- Screen classes from the wall's size in CSS pixels (so a 4K TV at 2× scaling is 1920 × 1080): `compact` (shorter side < 600), `portrait` (height > 1.2 × width), `large` (≥ 2560 × 1300), `ultrawide` (width ≥ 2.1 × height), else `standard`; the previous class is kept while a 4 % change would still give it (no flipping at a boundary).
- Per class, candidate templates (fractions of the panel area, the hero first, most slots first); `chooseLayout` takes the first one where every slot gets a panel at least its minimum size (`PANEL_MIN`): the hero the first panel that fits (the small-first panels saved), small slots (< 30 % of the area) the `kpi` and `slo` panels first; leftovers rotate in a slot they fit (the hero first). Pure and deterministic; tested across sizes for fit, overlap, fill, and placement.
- Owner's choices (2026-10-17, "proceed with your recommendations"): a large screen shows everything at once (no rotation); a new `kpi` panel ("right now": queries per second, blocked share, from cache, the health word, from `/stats/summary` and `/system/health`); the tail as a strip except on a large screen, where it's a column.
- `?layout=auto|single|grid|<class>`; one animation loop for every panel (`FrameHub`), stopping in a hidden tab; panels size to their slot (the SLO rings, the flow's labels hidden under 600 px).
- Default: display sessions may also read `GET /api/v1/system/health` (the tile's health word; what the header icon shows a viewer).
**Consequences:** a large screen polls every panel's data at once (as the dashboard would); the class comes from the whole wall while slots come from the panel area, so a large screen's tail column doesn't change its class.

## ADR-140 — Wall displays: a display token exchanged for a wall-only session (Proposed)
**Context:** T14.13 (OBS-035; T14.9's design §8). A wall on an unattended screen needed a sign-in that lasts without leaving a person's account there. The owner chose a display token over longer viewer sessions or nothing (2026-10-17), and to keep the live tail on the wall.
**Decision:**
- A display token is a token row with the pseudo agent scope `display` (`DISPLAY_SCOPE`) and optional `display_networks` (CIDRs). Admins make, list, and revoke them (`POST|GET /api/v1/displays`, `DELETE /api/v1/displays/{id}`; Settings → Users → Wall displays); they replicate with the other tokens, so every node accepts one.
- Its link is `#/display?code=tt_<id>_<secret>`: the code stays in the fragment (never in server logs). `POST /api/v1/auth/display` exchanges it for a session cookie marked with the token (`sessions.display_token`), from an allowed address; failures count toward the address's sign-in lockout.
- A display session acts as `viewer` named `display:<name>`, with no idle limit, until the token's expiry (default 400 days) or revocation (the session ends with the token); its networks are checked on every request; it may only GET `/auth/me`, `/system/info`, `/stats/*`, `/queries/stream`, `/annotations`, and POST `/auth/logout` (`display_allows`). The code is never an API token. The UI shows only the wall to it. Making, opening, and revoking are audited (`display.create`, `display.open`, `display.revoke`).
- Defaults: the pseudo agent scope (an older node in a mixed cluster reads it as an agent scope allowing nothing, so a display token can't act as a read token there); sessions survive the owner's password change (they belong to the token; disabling the owner ends them); the token's owner is the admin who made it (deleting that user deletes it).
**Consequences:** the wall's reads include the live tail (device and name), as for a viewer; a leaked link opens only that from the allowed networks until revoked.

## ADR-139 — A device's last identity change is kept and drawn on its timeline (Proposed)
**Context:** T14.12 (OBS-034, OBS-025; T14.8's deferral). The timeline had no way to say "this is when it started looking like a Roku".
**Decision:** each identification pass compares a device's new identity with its last: a different signature (`productId`) or class is a change; a score or level wobble, a first guess, or an unavailable previous identity isn't. The last change's time and the previous product (else class) are kept per device in `devices.json` (`changed_s`, `previous`) and shown as `DeviceIdentity.changedAt` / `previous`; the device timeline adds an `identity` event when `changedAt` is in its window. Only the last change, not a history (defaults: one change per device keeps `devices.json` bounded; a history would be a new store).
**Consequences:** a device that flips between two guesses shows only the latest flip; in a cluster the merged (most confident) identity's change is the one drawn.

## ADR-138 — Chatty loops are an informational finding (Proposed)
**Context:** T14.11 (OBS-036; T14.5's design §8). The 2.5 s NTP loop that overspent nothing but puzzled the owner is too fast for the beacon detector (30 s to 1 h) by design. The owner chose an informational finding (2026-10-17) over counting it like other findings or adding none.
**Decision:**
- At each hour's close a tracked pair whose hour has ≥ 120 gaps with ≥ 80 % in one rhythm bin from 1 s to 25 s (bins 1–8) is a `chatty_loop` finding, on devices past learning, once per streak: an hour that isn't chatty resets it. The evidence: the hour's queries, the typical gap (the 16-gap mean, else the bin's middle), the bin's share, and the rhythm strip (kept like a beacon's).
- `Kind::informational()` and `AnomalyFinding.informational`: the sidebar badge and the `anomaly` alert rule skip it; a new alert `when = "chatty_loop"` takes only these. Health never counted anomalies.
- Defaults: bins 1–8 (bursts under 1 s are A+AAAA pairs, not loops; 25–38 s overlaps the beacon range); learned devices only, like every detector; no per-domain baseline (a loop is a loop whether it's usual or not).
**Consequences:** the golden fixture is unchanged (its devices have no such loop); `wayline_anomalies_total{kind="chatty_loop"}` counts them.

## ADR-137 — An expired SERVFAIL is never served stale (Proposed)
**Context:** M14 follow-up (owner request 2026-10-17; found in T14.1). SERVFAIL is cached for 5 s (RFC 9520, `spec/03` §4), but the serve-stale path treated an expired SERVFAIL like any expired answer: with `stale_max_age = 3600` and `stale_answer_client_timeout_ms = 0` (the owner's 2026-10-10 settings), an hourly reverse lookup that failed once got the same SERVFAIL back for up to an hour, counted as `refreshed`, even after the upstream would have answered. Serving a stale failure gives the client nothing RFC 8767 is for.
**Decision:** an expired SERVFAIL entry is a miss (removed, asked upstream again), and `get_stale` never returns one. Fresh SERVFAILs are still served for their 5 s. Every other answer keeps serve-stale as before.
**Consequences:** a failing name is asked upstream at most every 5 s per node instead of being answered stale for an hour; bad answers that were `refreshed` SERVFAILs move to `forwarded` (or go away). The availability SLO stops counting the same failure many times.

## ADR-135 — The wall display: a kiosk layout over the existing reads (Proposed)
**Context:** T14.9 (OBS-035; design `docs/design/wall-display.md`). The pack's views, composed for a wall monitor; the screenshot that makes people try the project.
**Decision:**
- `#/wall` renders without the sidebar and header (signed in like any page), one panel at a time from `?panels=` in its order, `?every=` seconds each, with the live tail (`/queries/stream`) as a ticker of the newest 50. No new endpoints, metrics, or storage.
- Motion: tile tweens (600 ms, by key), up to 60 particles on the flow, a sliding progress hairline; none of it with `prefers-reduced-motion` or `?motion=off`; the animation loop stops while the tab is hidden.
- Defaults taken at the start (owner: accept all defaults, 2026-10-16): wall-specific panels over the same layout modules (the map, flow, and heatmap are pages, not components) and the latency heatmap component with a `wall` prop; the map shows the busiest names only; a click anywhere exits; the SLO needle on a log scale to 14.4 (replaced 2026-10-17 by the burn rate in words, toned amber from 1× and red from 6×: the needle read as a minus sign beside the number); the helpers in `ui/src/lib/wall.ts` checked by the Playwright spec importing them (no unit runner); rotation checked with a real 5 s timer; the Pi CPU figure, the demo screenshot and GIF left to do; a **Wall** link on the dashboard in the Advanced view. A viewer role or kiosk session (design §8) is an auth change for its own ADR, proposed to the owner.
- Owner request 2026-10-17: the Wall entry is an icon button in the header, between pause and the theme (Advanced view), not a link on the dashboard.
**Consequences:** the wall polls what the pages poll (top lists every 5 s, flow 10 s, SLO and latency 30 s, heatmap 5 min) plus one tail stream, so a wall costs about as much as a dashboard left open.

## ADR-134 — The device timeline: bounded vqlog reads folded into lanes, cached (Proposed)
**Context:** T14.8 (OBS-034; design `docs/design/device-day-timeline.md`). The owner found the 2.5 s NTP loop of 192.168.2.14 by hand; nothing showed one device's day with what happened around it.
**Decision:**
- `GET /api/v1/clients/{id}/timeline` runs three vqlog reads for the device (queries by registrable domain and status, slow answers by domain, every query with p99, per bin of whole minutes) and folds them into lanes (the top 30 by queries, `other`), a latency lane, and events: first-seen domains (OBS-009), the device's anomaly findings, and blocked bursts (≥ 10 blocked in a bin), with the change markers (OBS-033). Cached 30 s per request.
- Defaults taken at the start (owner: accept all defaults, 2026-10-16): vqlog on the entry node (its log and the rows shipped to it), not a new `Read::ClientTimeline`; vqlog's bounds (2M rows, 100k groups, 25 s) in place of 500k rows and 5 s; the latency lane included; identity changes not yet events (they need `changedAt`); agents `querylog:read`; level 1 lanes without domain, level 2 `422 privacy_level`; `id` an address; the deep link `#/clients?device=…&view=timeline` with a device drawer (Rhythm, Timeline); a table of lanes × at most 24 columns; `coverageFrom` from `retention_days`; MCP `device_timeline` at 24 bins and 10 lanes.
**Consequences:** a request scans the device's rows three times (block-pruned by client), at most once per 30 s for the same view; the answer for a 7-day, 2,016-bin, 50-lane request is about 50 × 3 × 2,016 numbers.

## ADR-131 — The rhythm strip: a log-spaced gap histogram beside the beacon detector (Proposed)
**Context:** T14.5 (OBS-031; design `docs/design/beacon-rhythm-strip.md`). The beacon detector measured inter-arrival regularity but nobody could see it; a 2.5 s NTP loop (too fast to be a beacon) was invisible.
**Decision:**
- Each tracked (device, eTLD+1) pair counts this hour's gaps in milliseconds into 24 log-spaced bins (bin 0 under 1 s, then ratio ~1.5 to ≥ 7,290 s; saturating `u16`) and keeps a decayed copy folded at each hour's close (`floor(previous / 2) + hour`). The 16-gap buffer and the beacon rules are unchanged, so the golden fixture is byte-identical; the strip shows more than the detector judges.
- `GET /api/v1/clients/{id}/rhythm` (federated `Read::ClientRhythm`, bins summed by domain), the Clients page's Rhythm drawer, the strip on beacon findings (`AnomalyFinding.rhythm`), MCP `get_client_profile.rhythm`.
- Defaults taken at the start (owner: accept all defaults, 2026-10-16): no level-1 mode with `domain: null` (the engine is off from level 1), so the read answers `422 privacy_level` from level 1; the beacon's snapshot kept beside the findings (`Engine::beacon_rhythms`, bounded like the findings) instead of inside `Finding`; the API's `recent` is the stored copy plus this hour; `u16` bins (1.63 MiB at 1,024 devices × 16 pairs, under the design's 2 MiB line), so the per-device state bound becomes T3.13's 4 KiB plus 1,664 B (`RHYTHM_BYTES`); `period` in words from the 16-gap mean when it agrees with the dominant bin, shown at ≥ 50 %; the Clients page gains a Rhythm drawer (it had none); cells shaded by share of the row's busiest bin, ink `--hm-ink`; agents `analytics:read`. A "chatty periodic" finding (design §8) is left as a proposal.
**Consequences:** one `partition_point` over 23 bounds and one increment per query to a tracked pair, on the telemetry thread; `anomaly.json` grows by the same 1,664 B per device (older files load with empty bins).

## ADR-128 — Node comparison: robust statistics on the entry node, honest about small bases (Proposed)
**Context:** T14.2 (OBS-028; design `docs/design/node-comparison.md`). The owner's cluster has two nodes of very different size (a Pi and the Kubernetes pods): a SERVFAIL share alone blames the smaller one for the same failures on a tenth of the traffic.
**Decision:**
- `GET /api/v1/cluster/compare` reads every non-witness node's buckets at once through the existing scoped timeseries read and computes on the entry node: no new RPC, no new storage, and older peers answer too. p50/p99 come from the latency histograms (OBS-030); a node with under 100 answers isn't compared on latency.
- Three or more nodes: robust z against the *other* nodes' median and MAD (MAD floored at 0.0005 for ratios, 10 % of the median for latency), odd at |z| ≥ 3 when the node's own Wilson 95 % interval also leaves that median out. Two nodes: odd when the intervals don't overlap *and* the gap clears the same floored threshold, on the worse node only. A `note`, not odd, for about the same bad count (within 3, or a third) on under a third of the others' base.
- `oddSince` is the change point of the node's cumulative excess over the others' pooled per-bucket rate (the latest minimum of the running sum), kept only when the node is still odd from there.
- Defaults taken at the start (owner: accept all defaults, 2026-10-16): the leave-one-out median, the interval guard for three or more nodes, and the floor for two (without it the design's AC 2 first case would be odd, since its intervals don't overlap); the change point in place of "walk back until it stops being odd" (which lands on the window's start whenever the whole window is odd); `400` (not `heatmap_window`) for a window too long for its step; sparklines of at most 240 points; agents `analytics:read`, MCP `compare_nodes`; the Cluster page polls it every 60 s on every tab for the tab's "N odd". Not a health reason or alert rule (design §8) until the owner has watched it.
**Consequences:** one comparison costs one timeseries read per node (as many as the dashboard's node picker would); everything is rounded, so the same data gives byte-identical JSON. The verdicts are only as good as each node's buckets: a pod that restarted reads only its new minutes (its shipped minutes count for the whole cluster's view, not per node).

## ADR-132 — Query flow: four exact joint counters, no proportional splits (Proposed)
**Context:** T14.6 (OBS-032; design `docs/design/query-flow-sankey.md`). The buckets had marginals (by group, status, rcode) but no joints, so a flow diagram would have had to guess. The owner decided four stages (2026-10-16).
**Decision:**
- Each minute bucket counts `group_status` for every answer, and either `status_upstream` + `upstream_rcode` (an upstream on the event) or `status_rcode` (none): every link in the diagram is a counter incremented for exactly that pair.
- Defaults taken at the start (owner: accept all defaults, 2026-10-16): `status_rcode` counts only the answers that asked no upstream (the design's AC had it count every answer, which can't then be split exactly for a status that sometimes asks an upstream); minute buckets only, as T14.4; a federated read says `partial` (not which node) for buckets without joints; a device from vqlog over the last 24 hours, whose own row cap sets `truncated` (in place of the design's 200k); a backend privacy-level read refuses `client` at level 2; the layout's invariants are checked by Playwright on the drawn SVG (the UI has no unit-test runner); `group_status` is kept in the rollups (the dashboard's traffic-by-group chart could read it later: a follow-up, unchanged here). Agents read it with `analytics:read`, a device's flow included (counts by group, decision, upstream and code, no names: like the device heatmap).
**Consequences:** a sorted array of at most ~100 keys per minute bucket with answers, two or three binary-search increments per event; no names involved, so nothing for the privacy levels to hide except the device mode.

## ADR-130 — The latency heatmap: per-minute bucket counts and an exemplar ring (Proposed)
**Context:** T14.4 (OBS-030; design `docs/design/latency-heatmap.md`). Percentiles per hour hide a DoT cold-start tail or one slow PTR; the Prometheus histogram has the shape but the UI didn't draw it (owner, 2026-10-16).
**Decision:**
- The aggregator counts each answer into its `BUCKETS_US` bucket per path and per upstream, in minute buckets only (not the per-second ones), allocated with the minute's first answer; stored as section `L`; hours sum minutes.
- The exemplar sink keeps its last 512 choices in a ring (at most one per path and bucket a second, as for OpenMetrics).
- Defaults taken at the start (owner: accept all defaults, 2026-10-16): the real 16 bounds plus overflow (17 rows; the design's 14 was a miscount); the paths the histogram has (`synthesized` holds blocked answers); a federated read says `partial` (not which node) when some buckets lack the counts; the Upstreams page gets a card with an upstream picker (it has no drawer); no per-client heatmap (design §8: the device timeline T14.8 gets a latency lane); the aggregator's cost is measured with the counts switched off and on.
**Consequences:** about 300 B per minute bucket with answers (≈ 0.9 MB for 48 hours) plus 68 B per upstream used; one bucket index and an increment per event; exemplars are a live aid, older ones are gone.

## ADR-129 — The rhythm heatmap reads the buckets and the hourly top lists; nothing new stored (Proposed)
**Context:** T14.3 (OBS-029; design `docs/design/rhythm-heatmap.md`). The owner saw a 10 am–2 pm burst only with a script (2026-10-16). ADR-123 left a per-minute heatmap "possible later, behind a benchmark".
**Decision:**
- Three variants: the network (exact, from the time buckets), a device and a name (from each hour's top-100 list: exact while listed, `covered: false` where it wasn't). No new per-device or per-name storage.
- Defaults taken at the start of the task (owner: accept all defaults, 2026-10-16): a device or a name has hour slots only (its lists are hourly), and a finer grain is `422 heatmap_window`; 15-minute and minute slots reach back 7 days (the minute rollups' retention), not the design's 30 days for 15 minutes; a device is given by address; `measure=blocked` for the network and names only (a device's blocked queries aren't kept per hour); the current hour (and the previous one until stored) from memory; a name needs privacy level 0 and a device level 1 or lower (`422 privacy_level`); the dashboard thumbnail (design §8) is left out; the query log link opens from the cell's start (the log takes no end time).
- The browser lays the slots out in local time; the API answers UTC starts.
- The benchmark ADR-123 waited for: 7 days of minutes read and summed in under 150 ms on the build VM, and a minute-grain answer under 200 KB.
**Consequences:** devices and names outside the busiest 100 in an hour show as hatched, not zero; a new rollup kind would be needed for exact per-device grids.

## ADR-127 — Error-budget attribution: exact per-bucket maps, bad-only hourly top lists (Proposed)
**Context:** T14.1 (OBS-027; design `docs/design/error-budget-attribution.md`). The Service level card says how much budget is left, not who spent it; the owner needed a script to learn that one laptop's PTR name and the pre-10-13 AXFR SERVFAILs had (2026-10-16).
**Decision:**
- Exact where cardinality is bounded: bad answers per bucket by status, by upstream (owner 2026-10-16: exact, not a top list), and slow answers by response code; from the hour and day rollups for the whole window (400 days).
- Approximate where it isn't: bad-only Space-Saving top lists per hour (32 entries, 20 stored) of names and clients, with the error bound shown.
- Counted only on bad answers, on the telemetry thread; a bucket's maps are allocated with its first bad answer.
- Owner decisions at task start (2026-10-16): `slow_by_rcode` added (the latency objective's rcode split); a resolver pod that isn't live counts from the primary's shipped minutes for 7 days and is listed as partial; the current hour (and the previous until stored) comes from memory; statuses are stored by label.
- Rejected: the query log as the source (7 days on a Pi, the window is 30); per-name or per-client Prometheus series (cardinality).
**Consequences:** a few hundred bytes per bucket that saw a bad answer; client and name counts are upper bounds; older builds' hours have a timeline only.

## ADR-136 — The site's decisions are an index plus pages of 50 (Proposed)
**Context:** `decisions.html` rendered every ADR in full on one page and reached the 500 KiB page budget (DOC-005) with ADR-126; T14.7's ADR-133 took it to 502 KiB, and M14 adds eight more (owner chose to split it, 2026-10-16).
**Decision:**
- `decisions.html` is the index: one row per ADR (number, title, status, areas, its first sentence), still searchable and filterable, linking to the record.
- The records are on `decisions-1.html` (ADR-001 to 050), `decisions-2.html` (051 to 100), and so on (`ADRS_PER_PAGE` in `site/build.py`), with the same explorer within the page and links between the pages.
- Links to a record go to its page (`decisions-3.html#adr-133`). The index keeps each row's `id`, so an old `decisions.html#adr-NNN` lands on that row without JavaScript, and with it goes on to the record.
- Rejected: raising the budget for this one page (it would keep growing).
**Consequences:** the index is 80 KiB and each part about 200 KiB; search on the index covers titles and first sentences, full-text search works within a part page.

## ADR-133 — Change markers: a bounded per-node annotation file, federated, with notes (Proposed)
**Context:** T14.7 (OBS-033; design `docs/design/change-markers.md`). Lining a change up with a graph meant reading timestamps across logs (owner, 2026-10-16); every later M14 chart overlays these markers.
**Decision:**
- Each node appends one JSON line per event to `<data_dir>/annotations.jsonl` from the background task that knows about it, never the query path or the telemetry thread; no fsync; 20,000 lines and 90 days; a failed write is logged once an hour and changes nothing else.
- Owner decisions at task start (2026-10-16; details in the design, §9): `seq` is the cluster's sequence, else `state.db`'s version; only the primary or a standalone node knows a change's `source` and `actor` (a replica writes `gitops` or `cluster`); `config.applied` only when configuration sections changed; the UI merges one kind and `seq` across nodes; `lists.refreshed` only where lists compile; notes need the operator role (agents `ops:annotate`); reads page back with `before`.
- Notes: `POST /api/v1/annotations`, 1–200 characters, up to 7 days back, append-only (405), audited `annotation.note`, not configuration, not replicated.
- Prometheus: new `wayline_config_seq` and `wayline_annotations_total{kind}`; Grafana annotations from `changes()`.
- Rejected: the audit table as the source (primary-only, misses restarts and breakers); Grafana's annotation API (credentials).
**Consequences:** at most a few MB per node; a replica's marker doesn't say who (the primary's does); markers don't outlive an ephemeral data directory.

## ADR-126 — Zone transfers are refused, never forwarded (Proposed)
**Context:** AXFR and IXFR had no special handling, so they were forwarded like any query. An upstream resolver can't serve a zone transfer, so each one came back SERVFAIL, was cached, and counted against the availability objective (OBS-016). On the homelab (2026-10-12) the old Technitium's catalog-zone sync (`cluster-catalog.dnscluster`, AXFR every 5 minutes via the Pi) was 288 of 359 SERVFAILs in a day and overspent the 30-day error budget. Each attempt also sent a private zone name to the public upstream.
**Decision:**
- AXFR (252) and IXFR (251) get `REFUSED` with EDE 21 (Not Supported, "zone transfers aren't served") from the early checks, after the allowed-networks check and the ANY answer. Status `special`. Nothing is forwarded or cached.
- REFUSED, not NOTIMP: the opcode is implemented, and this server declines to serve the zone (RFC 5936 §2.2.1). REFUSED isn't SERVFAIL, so the availability objective doesn't count it.
- Explain says the same.
**Consequences:** stray zone-transfer attempts cost one integer comparison and a short answer, and stop spending the error budget. Wayline serves no zones today. If it ever serves its local records as a zone, transfers would need a decision of their own (TSIG, an allow-list).

## ADR-125 — Every node names a device the same way: device names are shared across the cluster (Proposed)
**Context:** each node names the clients in its own query-log rows, anomaly findings, and identities, from the client catalog (replicated), then its routers' DHCP clients (`[[router]]`), then mDNS. The last two are node-local. Usually only one node can read the router (the one with its API key mounted), and a pod can't hear the LAN's mDNS. On the homelab (owner report, 2026-10-12) the cluster query log named `192.168.5.2` "k8s" in the primary's rows and showed the bare address in the resolver pods' rows. The top lists hid the gap because their merge keeps any node's name.
**Decision:**
- Every node asks each reachable peer for the device names that peer learned itself (cluster call `devices.names`: its router and mDNS tables) once a minute. It keeps the merged answer as a fallback after its own sources. The order stays: a configured name, this node's router, this node's mDNS, the peers' routers, then the peers' mDNS. Among peers, the primary's answer wins, then node ID order.
- A node answers with only what it learned itself, never what it got from peers, so a name a router forgot doesn't keep circulating. When no peer answers, the last table stays. A peer on an older build answers "unknown call" and is skipped.
- As a backstop, the federated query log names any row a peer sent without a client name, using the node assembling the page. A row's own name always stays.
- Rejected: mounting the router credentials in every pod. Each node would poll the router, the secret would spread, and mDNS would still be missing.
**Consequences:** a resolver pod's rows, findings, and device identities use the same names as the primary within a minute of start (or of a router change). The table is a few hundred entries a minute over the existing mTLS channel. Nothing touches the DNS path (CLU-004). `GET /api/v1/dhcp/leases` still lists only the node's own sources.

## ADR-124 — SQLite never needs a temp file (Proposed)
**Context:** the image runs with a read-only root filesystem, no shell, and `/var/lib/wayline` as its only writable path (OPS-001, `08` §1). When a sort, a temporary table, or a `VACUUM` outgrows SQLite's memory budget, SQLite looks for a temp directory (`/var/tmp`, `/usr/tmp`, `/tmp`, then the working directory), finds none it can write, and fails the statement with "disk I/O error" (SQLITE_IOERR_GETTEMPPATH) without any file operation failing. On the homelab primary (2026-10-12) a cluster chart's shipped-minutes read did exactly that every 15 s once `shipped_minute` passed about 2 MB: `ORDER BY start` over a table keyed `(node, start)` was a full scan and a spilled sort, so cluster charts silently lost the minutes of nodes that weren't live.
**Decision:**
- Every connection to `state.db` and `rollups.db`, and the backup's copies, sets `PRAGMA temp_store = MEMORY`: temporary data stays in memory, whatever the filesystem allows.
- `shipped_minute` gets an index on `start`, so the range read follows the index in time order: no sort, and it reads only the requested range instead of all 7 days.
- Rejected: an `emptyDir` at `/tmp` in the chart. It would fix Kubernetes only (not Docker or Compose with a read-only root), and an unbounded disk-backed sort is worse than a bounded one in memory.
**Consequences:** a large sort or `VACUUM` uses memory instead of a temp file. These databases are small (state.db well under 1 MB, rollups.db a few MB), and the index removes the one sort that grew with the data. The index is created on start, in place, for existing databases.

## ADR-123 — The traffic map is a treemap of the existing top lists (Proposed)
**Context:** the owner asked for a page that shows, at a glance and live, what people on the network are reaching, with allowed and blocked names in different colours, on a branch that could be dropped if it cost performance (2026-10-11). A true heatmap (names × minutes) would need a count per name per minute, which nothing keeps today and which would add work to every query.
**Decision:**
- A **Traffic map** page (Monitor section) draws a squarified treemap of `GET /api/v1/stats/top` for `domains` and `blocked` (100 each, this hour or the last, every node). `domains` counts every query, so a name's answered queries are its `domains` count less its `blocked` count, and a remainder within the sketch's error bound is dropped. Tile area is queries; blue is allowed, red is blocked; the shade is the tile against the biggest of its colour (square root, so small tiles stay visible).
- **Grouping:** *Services* (default) folds names into the blocked-services catalog's services (`GET /api/v1/services`, longest matching suffix) and falls back to the base domain; *Sites* uses the base domain (the last two labels, three under a country code's `co`/`com`/`net`/`org`/... level, a stand-in for the public suffix list the UI doesn't ship); *Names* shows them as asked. The choice is remembered in the browser.
- **Live:** it refreshes every 5 s; counts growing since the previous refresh are the page's own differences (same hour only), and the five tiles growing fastest get a ring. Selecting a tile opens its names in the query log.
- Nothing new on the server: no new counters, no new endpoint, one optional `hour` on the UI's existing `top` call.
**Consequences:** the map covers the busiest 100 names and 100 blocked names only, with Space-Saving's approximate counts; a new hour starts every tile again, so it looks sparse just after the hour. Background lookups (phones, apps, monitors) can dominate it; exclusions (OBS-022) keep them out. A per-minute heatmap stays possible later, behind a benchmark.

## ADR-122 — The site's navigation by what the reader wants, and a Guides section (Proposed)
**Context:** the project site's header had grown to eight top-level links plus a Reference menu, one link per feature page, and it had no task guides. How to set things up (configuration styles, clustering, Kubernetes, and more) lived only in `docs/running.md`, a 2,700-line file on GitHub (owner, 2026-10-11).
**Decision:**
- The header is **Get started** plus three menus: **Features** (what it does: Overview, Tour, How it works, Groups and VLANs, Monitoring and alerts, AI agents, Performance), **Guides** (how to do something), and **Reference** (unchanged). The logo goes to the Overview. One menu is open at a time; Escape or a click elsewhere closes it. Below 760px everything folds into ☰. It's built on `<details>`, so it works without JavaScript.
- **Guides** start from a task, show each configuration style side by side where more than one works (web UI, config file, Git, API), and link into the configuration reference and `docs/running.md` for detail rather than copying it. The build's link check covers them.
- **Phase 1:** a guides page and three guides: *Choose how you manage settings* (the four styles, how the layers stack, shared vs per-node settings, and where each setting lives), *Build a cluster*, and *Run on Kubernetes*. **Phase 2** (2026-10-11): *Upgrades, backups, and moving in*; *Block, allow, and explain*; *Groups, devices, and VLANs*; *Encrypted DNS and upstreams*; *Change things safely*; *Monitoring and alerts*; and *Users and sign-in*. The Guides menu groups them under **Set up** and **Day to day**, and each guide links to the previous and next one. Feature pages link to their guide.
**Consequences:** guides are hand-written HTML and can drift from the code. Each one states only what the docs or the code say, and the docs stay the detailed source. Feature pages keep their URLs, so existing links still work.
**Amendment (owner, 2026-10-19):** a **Kubernetes** page, a hub that says what running on Kubernetes gives you (the chart, one IP, resolver pods, a Pi in the same cluster, workloads, drills, canaries, monitoring, agents) and links to the feature pages and the guide for each. The Overview gains a "Starts on a Pi. Grows into Kubernetes." fork to Get started and to it. It first sat beside Get started at the top of the header, but a platform name broke the pattern of one action and three menus by what the reader wants, so it moved into Features under an **On Kubernetes** heading ("Kubernetes overview", then "Kubernetes workloads"). Failover drills stays in the general list (it works on any cluster, the Pi included).

## ADR-121 — Long pages get tabs; a tab never hides trouble (Proposed)
**Context:** the Cluster page had grown to about ten panels, Settings → System to eight (node housekeeping mixed with how queries are handled), and Clients to three tables, one of them a router's whole client list (57 rows on the owner's network). The owner asked for tabs as a quality-of-life change (2026-10-11).
**Decision:**
- One component (`Tabs`, `TabPanel`) for every tabbed page. The tab is in the address (`?tab=`), so links, reloads, and Back keep it. WAI-ARIA tabs: `role=tablist/tab/tabpanel`, the open tab alone in the Tab order, arrow keys, Home, and End. On a phone, the tab bar scrolls sideways.
- **A tab never hides trouble.** A tab shows a count or a word, and in warning colours when something needs attention: failing checks and conflicts (Health), a version baking or a pin (Rollouts), failures in the last hour (Events). A pin stays loud on every tab (ADR-116): a note above the tabs links to the full banner. Health conditions link to the right tab (`cluster_pinned` and `rollout_stuck` go to `#/cluster?tab=rollouts`).
- **Pages:**
  - **Cluster:** the summary stays above the tabs. The tabs are **Nodes** (topology, the node table, Maintenance…), **Health** (checks, conflicts, machines), **Rollouts**, and **Events**.
  - **Settings:** a new **Query handling** tab (Cache, Rate limit, Kept out of the log, Change simulation), apart from **System** (information, listener checks, version and updates, backup).
  - **Clients:** **Seen this hour** · **Devices** · **Discovered**, each with its size.
- Only the open tab renders, so a closed tab loads and polls nothing new.
- Pages of two or three short panels (Dashboard, Alerts, Upstreams, Lists, Local DNS, Cache, Rules) stay as they are. Groups (groups, schedules) is the next candidate once these have been used for a while.
**Consequences:** UI paths in the docs change ("Settings → Query handling → Rate limit"). Earlier ADRs and design notes keep the paths of their time. No API or MCP change.

## ADR-120 — Router integrations verify self-signed consoles by the name in their certificate (Proposed)
**Context:** a UniFi console's own certificate is self-signed and names `unifi.local` (plus `localhost` and loopback), never the address it's reached at. The documented `tls_ca` setup therefore always failed ("certificate not valid for name 192.168.3.1", checked against the owner's console on 2026-10-11), leaving `tls_insecure_skip_verify` as the only working option. With verification off, anything on the network could pose as the console and receive the API key.
**Decision:**
- `[[router]] tls_server_name`: the name the certificate is checked against (and sent as SNI) instead of the URL's host. With the console's certificate as `tls_ca`, only that certificate is trusted, and it's verified.
- Validation: a host name; only for `https://` URLs; an error together with `tls_insecure_skip_verify` (it would do nothing). The `tls_insecure_skip_verify` warning points at the alternative.
- Implemented as `fetch::Client::with_server_name`, which applies to every request that client makes; each router gets its own client.
**Consequences:**
- When the console renews its certificate (the owner's expires 2027-04-13), the saved copy no longer matches. Polls fail and are logged once, and names stay as last read. DNS is never affected. Save the new certificate.
- `[[router]]` is shared configuration, so every node needs the key and certificate files at the same paths. Helm resolver pods don't mount `secretMounts`: each logs one warning, and the controller (which serves the UI) reads the router. *(Amended 2026-10-18, live review finding 1: on an ephemeral member, the resolver pod, that message and a failed OIDC setup are logged as info, not warning/error; the secrets still stay off resolver pods.)*

## ADR-119 — Expired answers given at once are `refreshed`, a cache answer; `stale` keeps meaning failure (Proposed)
**Context:** the 2026-10-10 live review found a steady-state cache hit rate of about 6%: most repeat questions arrive just after their answer expired (devices cache too). The owner chose Pi-hole's behavior, an expired answer given at once while it's refreshed (RFC 8767 with a zero client response timer, `[cache] stale_answer_client_timeout_ms = 0`), with Technitium's 10 s TTL floor. Those answers were `stale`, the status that also says "upstreams failed or were slow", and counted on the upstream latency path, so the change would hide upstream trouble and make upstream latency look faster than it is. The owner asked that general users see one cache number and advanced users the split.
**Decision:**
- A new query status `refreshed`, appended to the status list (stored values keep their meaning; older builds read it from the query log as `dropped` and ignore its rollup column): an expired entry answered without waiting while the spawned resolution refreshes it. Latency path `cache`. `stale` stays the fallback after a wait, or when overloaded.
- A zero wait doesn't wait at all (a zero-length timer would let an answer arriving within its tick win, which made the outcome depend on timing).
- *Amended 2026-10-11:* the 2026-10-11 live review measured the cache path, now mostly refreshed answers, at p50 78 µs and p99 ~450 µs on the homelab, and p99 658 µs on the Pi. Fresh hits had been 25 µs and 50–90 µs, and the budget is 250 µs added latency for a cache hit (`00`, release gates). Lab A/B on the build VM showed the cost was starting the refresh before the answer went out: it wakes an idle runtime worker. It appeared only at low load (20 q/s: p50 ~110 µs, p99 248 µs; 3,000 q/s: p99 63 µs). So:
  - With a zero wait, the expired entry is answered on the synchronous path, like a hit. It no longer goes through a task, a full-size buffer, a re-parse, and a second lookup per answer.
  - It's refreshed through the prefetch path (one shared upstream resolution per name). On a UDP worker thread, refreshes (and DNS-008 prefetches) are queued and started by `QueryHandler::sent` once the batch's answers are out.
  - Result on the VM at 20, 200, and 3,000 q/s: p50 25 µs and p99 50 µs, the same as a fresh hit.
  - If the refresh can't start (overloaded), the answer is still given, as `stale`.
  - DNS64 clients, and an entry evicted between the two lookups, keep the deferred path. TCP, DoT, DoH, and DoQ start the refresh at once: they run on the runtime, which is already awake.
- One number for everyone: the dashboard's cache tile, `GET /stats/summary` `cacheHitPercent`, the Cache page, and Grafana's "Answered from cache" all count fresh, refreshed, and stale answers. The split is in the Advanced view (`Summary.refreshed`; the status chart's `refreshed` series), in `CacheNodeStats`/`CachePoint` `answeredPercent` beside the fresh `hitPercent`, and in Grafana's "Answered from cache" panel (answered vs fresh only).
**Consequences:** the cache's own counters still call a refreshed answer a miss (and count it in `stale_served`); `answeredPercent` adds them back. With a zero wait, an expired answer is `refreshed` even when the background refresh then fails; upstream failures show in the upstream metrics and health. The homelab and the Pi run it since 2026-10-10 (homelab-charts 7340e1b and the Pi's own file: `[cache]` is per node).

## ADR-118 — Maintenance mode: not ready, still answering, out of alerts and elections (Proposed)
**Context:** the owner picked node maintenance mode (OPS-010, 2026-10-09). Swapping a Pi's SD card or draining a Kubernetes node today means killing the process: balancers notice late, `node_down` and `probe_failing` alerts fire for a planned event, and the health icon goes red. Design doc: `docs/design/maintenance-mode.md`.
**Decision:**
- Maintenance is **operational node state, not configuration**: `<data_dir>/maintenance.json { until_ms, reason, by }`, set through `POST /api/v1/nodes/{id}/maintenance` (operator; forwarded to the target node over the cluster channel as an RPC, like a tail session, not through the primary), `wayline ctl maintenance start|end`, the Cluster page, and the MCP tools `start_maintenance`/`end_maintenance` (`ops:maintenance`; agents at most 2 h). Audited `node.maintenance.start|end`. Allowed under a GitOps authority (ADR-103's rule: it changes no configuration).
- **What changes on the node:** `/readyz` answers 503 (the same `ready` flag shutdown clears; nothing else on the DNS side), heartbeats carry `maintenance_until` (a new optional field, ignored by N−1), the node declines to be a candidate (pre-vote) while in maintenance. **What doesn't:** every listener keeps answering; the cache, lists, replication, the query log, probes, and the API keep running.
- **A primary in maintenance hands over when it can** (owner 2026-10-09: "follow your lead"). With automatic failover and another eligible node or quorum reachable, starting maintenance on the primary performs a **handover** (`handover = true`, the default; the form shows it): the primary stops renewing its lease and declines candidacy, so a replica is elected within the normal lease window (writes unavailable for the usual 15–30 s, as in any failover), and the old primary follows as a replica for the rest of the window. With manual failover, or no other eligible node, maintenance is allowed and the primary keeps publishing; the UI and CLI say "promote another node first if you're taking it offline".
- **What changes elsewhere:** the primary's alert evaluation skips the node (`node_down`, `sync_lag`, `probe_failing`, `cert_expiring`, `disk_full`, `not_serving` for it), and firing alerts about it resolve with "(maintenance)"; the health level ignores the node's reasons and lists it under `maintenance`; the Cluster page's checks (load balance, serving) skip it. A once-only alert rule `maintenance` tells destinations when a node enters (and resolves when it leaves).
- **Bounded and persistent:** default 1 h, at most 24 h (validated); the file is read at start, so a node rebooted mid-window comes back **not ready** until the window ends or someone ends it. That is the point: the operator, not a reboot, says when it's back.
- **Readiness has one meaning per pod.** In Kubernetes the pod's readiness probe serves every Service that selects it, so a controller pod in maintenance also leaves the API Service; the UI stays reachable through any other node (CLU-002) or a port-forward. Documented; no second probe.
**Consequences:** clients that still ask a node in maintenance (a router's secondary DNS entry, hard-coded devices) get normal answers, so nothing breaks when the balancer is slow to notice. A node that's really failing while in maintenance stays quiet until the window ends: the window is short by default for that reason. A standalone node in maintenance has no cluster to tell; only readiness, the UI banner, and the alert rule apply.
**Amended 2026-10-09 (T13.4 implementation; amendment accepted by the owner 2026-10-09):** built as decided, with these changes, each the conservative reading:
- **The startup probe leaves maintenance out.** The chart's `startupProbe` also asked `/readyz`, so a pod restarted inside its window failed it and was killed after 120 s, over and over: the opposite of "comes back not ready". `/readyz?startup=1` answers ready once listeners are bound and the configuration is applied, maintenance or not; both chart probes use it (a template change, no new values). Older binaries ignore the parameter. The readiness probe keeps plain `/readyz`. Docker Compose's healthcheck shows the container unhealthy during maintenance (documented; Compose doesn't restart for it).
- **Readiness is composed** (`crate::readiness`: bound, synced, stopping, maintenance): *serving* (bound, synced, not stopping) is what heartbeats' `ready`, probes, and the health level's `not_serving` read, so a node in maintenance counts as serving everywhere (also on N−1 peers); *ready* adds maintenance and is what `/readyz` answers, with the reason as JSON.
- **Heartbeats** carry `maintenance_until_ms`, `maintenance_reason`, `maintenance_by`, and `maintenance_since_ms` (tags 20–23; the health list and the Cluster page show who). A member's window is kept while it's silent, so a node stopped during its window stays in maintenance until `until`.
- **The handover gives up after 60 s** (four lease windows) if no other node was elected: the primary renews again and the event log says `handover_failed`, so a handover that can't complete never leaves the cluster without a writable primary for the rest of the window. A handover starts only when another eligible node (in the registry, not a witness, not in maintenance) is connected and a majority of voters is reachable.
- **`handover` answers `declined`** when the request said `handover: false` (with the promote-first note), besides `started`, `not_needed`, and `unavailable`.
- **Problem codes:** `maintenance_too_long` and a new `maintenance_invalid` (no usable reason, or under a minute), both 422 as the task's AC asks; `node_unreachable` (503) also covers a node too old to know maintenance; `node_unknown` (404).
- **The RPC** (`maint.set` / `maint.clear`) carries the requested length, not an `until`: the target computes the window on its own clock. It also carries when it was sent; a target drops a request more than 30 s old, so a paused process that resumes never acts on a request the user saw fail.
- **SERVFAIL share:** the alert task reads the time buckets of the nodes not in maintenance (a scoped federated read), so `servfail_rate` leaves out exactly the maintenance node's share. SLOs are unchanged.
- **The health answer** also leaves nodes in maintenance out of `missingNodes` (a stopped node in its window is expected to be silent).
- **Chart alerts:** the node rules use `unless on(instance) (last_over_time(wayline_node_maintenance_until_seconds[1d]) > time())` instead of `wayline_node_maintenance == 1`, so a node that stops reporting during its window (powered off for the SD card) stays quiet until the window ends; the peer-down rule uses the new per-peer `wayline_cluster_peer_maintenance_until_seconds{node,site}`. `deploy/prometheus/` holds only the SLO rules, so nothing changed there.
- **Election:** `Elector::standing` (false in maintenance: no pre-vote, and a candidacy in progress stands down instead of winning) and `Elector::stepping_down` (a leader skips renewals). The simulator puts nodes in and out of maintenance at random (surviving restarts) and checks that a node in maintenance is never elected and that a primary handing over can't write past one lease; both checks were mutation-tested.

## ADR-117 — Device identification from shipped signatures: vendor, names, and the domains a device talks to (Proposed)
**Context:** the owner picked device identification (OBS-025, 2026-10-09): a new address on the network is a number, and naming it (API-010) means knowing what it is first. Everything needed is already observed: the MAC (neighbor table, EDNS MAC, router leases), announced names (mDNS, router DHCP), and the registrable domains the device queries (the anomaly engine's learned set and the per-client top domains). Design doc: `docs/design/device-identification.md`.
**Decision:**
- **Deterministic scoring over a shipped catalog, no model.** `presets/devices.toml` holds signatures (`id`, `name`, `class`, `vendors`, `domains` with weights, `hostname_patterns`); `presets/oui.bin` holds the IEEE MA-L/MA-M registry compacted (3- and 4.5-byte prefixes → vendor index), built by `presets/build-oui.py` from IEEE's public CSV, never from another project's `manuf` file. A device's score for a signature is `0.6 × (matched domain weight ÷ total) + 0.25 × vendor + 0.15 × hostname`; the best signature is reported as `likely` (≥ 0.6), `possibly` (≥ 0.35), else `unknown` with the vendor alone. Every result carries its evidence (which domains, the vendor string, the matched name). Same inputs, same answer, on every node and architecture (f32, fixed ordering), like ADR-019.
- **Off the query path, bounded.** A background task every 10 minutes scores the devices seen in the last day (`max_clients`, 1,024), using the aggregator's per-client top domains and, for devices it doesn't hold, one idle-priority query-log top-K per device. Results live in memory and `<data_dir>/devices.json`; nothing runs at privacy level 1 or above (names are hashed).
- **Suggests, never acts.** The class maps to a group only when a group declares `[[group]] device_classes = [...]`; the UI then offers "Add to IOT?" through the existing Add-to-group action and plans. `[[client]] kind = "camera"` (or `"unknown"`) is an explicit override that wins and replicates with the configuration. New-device alerts and anomaly findings quote the guess.
- **One shared section** `[identify] { enabled, max_clients, signatures_file }` (extra signatures in the same TOML shape; the shipped catalog can't be removed, only added to). The catalog updates with releases only: no network fetch of signatures.
- Federated reads merge per device by highest confidence; `GET /api/v1/clients` gains `identity`, `GET /api/v1/clients/{id}/identity` gives the evidence, MCP `identify_device`, `wayline_devices_by_class{class}`.
**Amended (T13.3, 2026-10-09; still Proposed):**
- **Vendor words match whole words**, not any substring: "Ring" must not match "Sage Electronic Engineering". Case-insensitive, word boundaries at non-alphanumerics.
- **A tie with another kind of device is `possibly`, never `likely`.** Apple's devices share their domains; without a name, an Apple MAC talking to `apple.com` would otherwise be "likely an Apple TV" only because `apple-appletv` sorts first. The runner-up is reported.
- **A private (locally administered) MAC has no vendor and no prefix shown** (phones' private Wi-Fi addresses).
- **Passes on demand:** besides every 10 minutes (the first a minute after start), a pass runs when the API asks for identities older than 15 seconds (never waiting for it; a pass costs milliseconds): the UI and tests don't wait 10 minutes for a new device. It runs on a dedicated background-priority thread, not the async runtime.
- **`GET /api/v1/clients/identities`** (every device seen, federated and merged) is added next to `GET /api/v1/clients/{id}/identity`: the "seen this hour" table and the Advanced dashboard's "Devices by type" need identities for unnamed devices, which `GET /api/v1/clients` (named devices) doesn't list. Agent scope `analytics:read`.
- **Devices seen:** the aggregator's per-client top domains (this hour and the last), its top clients, and the router and mDNS leases; at most 8 query-log reads per pass for devices without domains, each refreshed after 6 hours. Per device at most 20 domains of at most 40 bytes (≤ 1 KiB, tested).
- **`devices.json`** is written hourly and at shutdown (atomically), not on every pass, to spare SD cards.
- **The OUI table** is 643 KB raw, 383 KB gzipped (25,439 vendors, 6,628 MA-M and 40,316 MA-L prefixes; vendor names normalized and capped at 32 bytes), a little over the ~300 KiB estimate.
**Consequences:** about 300 KiB of compressed data in the binary (measured before merge against the 15 MiB image gate). Devices behind a NAT or a Kubernetes LB without client IPs score as one. Signatures are a maintenance commitment; the catalog is deliberately small (common home devices) and ships in v1 so the owner's own network can test it (owner 2026-10-09). No "not this" feedback beyond the override in v1.

## ADR-116 — Staged rollouts: targeted delivery of canary versions, a guard from heartbeats, and pins instead of rewinds (Proposed)
**Context:** the owner picked canary rollouts with an SLO guard and one-click rollback (CLU-013, 2026-10-09). Today the primary publishes every version to every node at once; a bad list or upstream change reaches the Pi and the pods together. Versions are signed and ordered by `(epoch, seq)`, orphan detection and fencing depend on that order, and N−1 replicas apply whatever newer manifest they see. Design doc: `docs/design/staged-rollouts.md`.
**Decision:**
- **Two heads, targeted delivery.** The primary keeps a `stable` head (what every node should run) and, during a rollout, a `canary` head. A canary manifest is sent only to canary peers, and a reconnecting peer is answered with the head for its set; the `rollout` field in the manifest is for display and for the replica to know what it runs. Older replicas therefore never see canary versions and need no code: **N−1 nodes are non-canary**. Who is a canary: `[cluster.rollout] canaries` (node IDs, `site:<name>`, or `ephemeral`). **Off until set** (owner 2026-10-09): the default is an empty list, so nothing changes for existing clusters; `[cluster.rollout]` is a shared one-of section managed like `[exclusions]` (ADR-111: `PUT /api/v1/cluster/rollout-settings`, Settings → Cluster → *Staged rollouts* with the canary picker listing the cluster's nodes and sites, Revert to the file, the TOML to commit under GitOps). A change to this section itself never goes through a rollout.
- **The primary applies at once, as today, and counts as a canary for the guard.** Decoupling what the primary serves from what it publishes would be a second architecture; in the reference topology the primary is the Kubernetes controller, and the Pi is a plain replica that waits. Recorded as the limitation it is.
- **The guard reads what heartbeats already carry** (serving stats every 5 s, probe status, readiness, apply errors) over `bake_secs` (300): fail at once on an apply error, a canary not ready, or a canary's listener probes failing; at the end, fail if the canaries' SERVFAIL share rose above `max(before + 2 points, servfail_pct)` with at least 50 answers, or an objective burns at the fast rate on a canary. Too little traffic passes (`require_traffic = false`): quiet networks shouldn't block changes. Pass promotes the stable head; `promote` and `abort` are always available to an operator.
- **A rollback is a pin, never a rewind.** `seq` stays monotonic (fencing and orphan detection rely on it). Pinning to version N makes the primary publish N's blobs (config + filter, already in the blob store) as the stable head, apply them to itself the way an emergency primary serves an inherited version, and refuse configuration writes with `409 cluster_pinned` and the JSON diff between N and the current source. The pin travels in the manifest, so a new primary after a failover stays pinned; Git polling continues and publishes nothing. **Unpin** resumes from the current source (a new rollout if guarded). Reverting the *source* to N (rewriting managed entries, or Git) is deferred: the operator sees the diff and fixes the configuration.
- **Kept versions:** the primary keeps the last `history` (20) manifests in `<cluster dir>/versions.json` and protects their blobs from pruning; `GET /api/v1/cluster/versions` lists them with provenance, stage, and outcome; any of them can be pinned.
- Alerts `rollout_failed` (once per version) and `cluster_pinned` (while pinned); health degraded `cluster_pinned`; events on the Cluster page timeline; MCP `rollout_status` (read), `plan_pin_version`/`plan_unpin` (`cluster:admin`, plan/apply), `cluster_promote`'s approval rule unchanged.
**Consequences:** during a bake the cluster deliberately runs two configurations; the Cluster page shows which nodes run which. An emergency primary never starts a rollout (it publishes nothing new). A canary set that's empty or all offline makes the rollout wait, not pass; `abort` or an empty `canaries` setting ends it. Simulating a 300 s bake in CI needs `bake_secs` to accept small values (tests use 5).
**Amended (T13.2, 2026-10-10; still Proposed):**
- **No SLO burn in the guard.** `slo::burning` works on the cluster's merged minute rollups, not per canary, so a burn can't be pinned on a version; the SERVFAIL share over the canaries already measures what the objectives do. Deferred.
- **SERVFAIL is judged during the bake, not only at its end:** as soon as the canaries and the primary have 50 answers since the version went out, a share over `max(before + 2 points, servfail_pct)` fails it, so a bad version is pinned seconds after it went out and the waiting nodes never get it (AC 2: in the e2e, 5 s into a 20 s bake). A pass still waits for the end of the bake.
- **Heartbeat fields after all** (the design said none were needed): `rollouts` (tag 24, this node takes part; an older node is never sent a canary version, even when named), `sync_error` (25) and `probe_failing` (26) (the primary had no per-peer apply error or probe state), and `canary_of` (27: while a node runs a canary version, the stable `seq` it would replace, so configuration lag, `sync_lag`, and the behind alerts count stable versions only and the nodes waiting out a bake aren't "behind"). All optional; older nodes send and ignore them.
- **Promotion publishes the canary's content as a new `seq`** without the `rollout` field, instead of re-sending the canary manifest: no node keeps a manifest marked canary after the bake, and the plain replicas never apply the canary's `seq` (AC 1).
- **Commands run on the primary's publish loop** (a queue the API feeds; a replica's request travels the cluster channel as the RPC `rollout.call` and is audited on both nodes). State lives in `<cluster dir>/rollout.json` (the bake, the pin), `versions.json`, and `pinned.json` (the pinned manifest the primary serves itself) rather than in `published.json`.
- **A restart of the primary during a bake starts the rollout over** (the version baking is marked superseded and the content goes to the canaries again). After the publisher starts it waits up to 60 s for a canary to connect before a change goes to every node, so a restart doesn't skip staging.
- **Canaries all offline: changes reach every node** after that minute (design §4; the Consequences above said "wait"), logged as "rollout skipped: no canary online" and shown on the Cluster page. Canaries set with none online for 10 minutes is the health condition `rollout_stuck` (degraded): changes are going out without a bake.
- **Users, tokens, the member list, and acknowledged anomalies wait for a bake to end** before they're published (a version for everyone would carry the canary's configuration).
- **The pinned filter** is installed as `snapshots/pinned-<version>` beside the compiled snapshots; while pinned, list refreshes still download and compile on the primary but no other snapshot is served or published (`filter_pin`). Unpinning serves the newest compiled snapshot again.
- **CLI under `wayline ctl`** (`rollout status|promote|abort`, `versions`, `pin`, `unpin`): the commands need the running node and an API token, as maintenance does; `wayline cluster` stays offline.
- **Agents pin only with approval:** `plan_pin_version` and `plan_unpin` refuse unless `[agents] require_approval = true`, as `spec/13` asks for promotion.
- **Problem bodies gain `diff`** (JSON Patch) for `cluster_pinned`; it crosses write forwarding.
- **Version provenance** is "this node's configuration" or "Git commit …", not the user or agent behind each change (the audit log has those). A node promoted to primary starts its own history (plus the version it was running), so versions only the old primary kept can't be pinned there. Deferred: per-change provenance in the history.
- **Found and fixed on the way:** a node outside Kubernetes couldn't apply the controller's configuration in the Helm scaled e2e. Blob fetches went to the primary's first advertised URL (the in-cluster Service name) instead of the URL the node's stream uses. They now prefer the stream's URL. This would also have hit a Raspberry Pi joining the homelab.
- Metrics also include `wayline_cluster_rollouts_total{outcome}`, which the chart's `WaylineRolloutFailed` uses; `WaylineClusterPinned` fires after an hour.

## ADR-115 — Change simulation: the serving snapshot plus a side snapshot, decided again over the query log, off the query path (Proposed)
**Context:** the owner picked change simulation (OBS-024, 2026-10-09). AGT-002 promises an *impact estimate* on every dry run; today a dry run reports the diff and validation only. Shadow lists (ADR-109) already re-decide live queries on the telemetry thread; the query log holds the recent past. Design doc: `docs/design/change-simulation.md`.
**Decision:**
- **One engine, three doors.** `simulate=<window>` on any existing dry run (`?dryRun=true&simulate=24h`) adds an `impact` object to that response, so plans (which are dry runs) and the UI's change preview get it with no new body shape; `POST /api/v1/simulate` takes a whole candidate shared configuration (for GitOps, `wayline config simulate`); MCP `simulate_change` wraps the first for the plan tools' change kinds. Dry runs without `simulate` are unchanged. **Plans simulate only on request** (owner 2026-10-09, to save compute): a `plan_*` tool simulates when the agent passes `simulate`, or when `[simulate] plans_by_default = true`; the UI's preview is a button, never automatic.
- **`[simulate]` is a shared one-of section** managed like `[exclusions]` (ADR-111): `enabled`, `plans_by_default`, `max_secs`, `max_rows`, `default_window`; Settings → System → *Change simulation*; `PUT /api/v1/simulate-settings`; GitOps says what to commit. Shared rather than node-local so the toggles are one place to look; the bounds suit a Pi and a pod alike.
- **Decisions, not resolution.** The simulation re-decides each logged query under the candidate state and compares the outcome with the one recorded: blocked ↔ allowed, local/rewrite/AAAA-filter changes, and the route (upstream group). Nothing is fetched from upstreams, no cache, no DNSSEC, no latency.
- **No full recompile.** Group, device, quick-rule, schedule, and block-mode changes reuse the serving snapshot with recomputed masks. A change that adds or edits lists compiles **only the changed lists** into a side snapshot (one idle-priority thread, the compiler's memory cap) and merges `Matcher::matches` from both snapshots by the existing precedence (exact > deepest suffix > regex > lowest list ID). `$badfilter` across the two snapshots isn't honored (reported as an approximation). This keeps a Pi with 2.7M names from a 300 MiB compile peak (ADR-025) for every preview.
- **Bounded.** One simulation at a time per node (`409 simulation_busy`), `max_secs` (20) and `max_rows` (2,000,000) with `partial: true` when hit, default window 24 h, maximum 7 days. Rows come from the query log's column reader newest first; the aggregation is counts and Space-Saving top-K per outcome, by device and by name. Privacy level 1 and above hashes names, so name-dependent simulations answer `unavailable` with that reason.
- **Where it runs:** on every node in scope that holds a log (local, or shipped logs it receives) as an RPC with its own deadline (`max_secs + 5`), merged at the entry node like other federated reads; resolver pods in ship mode are covered by the controller's copy of their rows.
- The result is deterministic for the same log and candidate (fixed ordering, no wall clock). Agents need `querylog:read` plus the write scope of the change, as for pre-save checks; simulations aren't audited (dry runs aren't).
**Consequences:** a preview can take seconds on a Pi; the UI asks for it on a button, plans compute it only when asked (or when the toggle says so) and continue without it when the node is busy or the window empty. The estimate is about the past: a new list's effect on names nobody has asked for yet is zero by construction, and the response says so.
**Amended (T13.1, 2026-10-09; still Proposed):**
- **Compared with the configuration in effect, decided again; not with the recorded status.** Comparing the candidate's decision with what the log recorded counts everything the change doesn't cause: blocking paused at the time, CNAME-target blocks (decided on the upstream's answer, which a replay doesn't have), lists that updated since, rate limits. Both sides now run the same steps over the same rows, so a change that affects nothing reports zeros (AC 1). Pauses aren't replayed on either side.
- **Refused rows are replayed** (the design skipped them): a query refused because no upstream group serves it went through quick rules and the filter first, so a block for it is a real difference; one refused by `allowed_networks` is refused again on both sides. Rate-limited, malformed, and dropped rows are still skipped (counted unchanged).
- **The field is `simulation`, not `impact`.** `ConfigChange.impact` and `ClientChange.impact` already exist (the dry run's one-sentence AGT-002 estimate); renaming them would break clients. The roadmap's "`impact`" means this object.
- **No `has_qlog` heartbeat bit.** The entry node sends `sim.run` to every reachable peer; a node without a log of its own (ship mode, query log off) answers an empty tally. One RPC more per peer, no wire change, and N−1 nodes simply answer an error and are listed in `missingNodes`. The request carries both configurations' shared parts, so each node applies its own node-local settings (privacy level, data directory) and refuses what its own privacy level forbids. Deadline `max_secs + 30` s (peers may download a changed list first), not `+ 5`.
- **`simulate=auto`** is what MCP plan tools send by default: it simulates only when `plans_by_default` is on, and is silently skipped for a token without `querylog:read`. `simulate=true` means `default_window`. `simulateUntil` moves the window's end back. Problem codes `simulation_busy` (409, `Retry-After: 5`) and `simulation_window` (422).
- **Privacy level 1, device-only changes:** a change to `[[client]]` alone is replayed by address and logged group: a device's queries are unchanged when its new groups decide alike (the same settings apart from name, networks, priority, color), else `undetermined` (a new counter), since hashed names can't be decided again.
- **Aggregation:** exact counts in bounded maps (50,000 names per kind, 4,096 devices, then `other`; note `names_capped`) instead of Space-Saving: simpler, exact under the bounds, and mergeable across nodes by addition.
- **Scopes:** a dry run with `simulate` from an agent needs `querylog:read`; a token restricted to one group can't simulate (it would read every device's queries). `POST /api/v1/simulate` needs `querylog:read` and `config:read`, and no `X-Wayline-Reason` (it changes nothing). An agent sees "a list couldn't be downloaded" without the reason (AGT-009, as for `check_list`). Settings: agent scope `config:write:simulate`.
**Amended (issue #69, 2026-11-18; still Proposed):**
- **The default window ends with the request's own second.** The window is `[from, to)`, so a default end at the start of that second left out every query logged in it; the end is now `now + 1` second, like every analytics endpoint's default `to`, and a query logged moments before the request is replayed. The window keeps its length (`from` moves with it). An explicit `until` is exact, except that `now` (or an empty one) is no `until` and takes the default: whole-second `now` would end at the start of the request's second again. This does not change "deterministic for the same log and candidate": ordering is still fixed, and a window with no `until` has always followed the clock.
**Amended by ADR-180:** a simulation run by someone below admin names no local file, program or socket that the configuration in effect doesn't already name.

## ADR-114 — AAAA filtering per group, after blocking, before rewrites and upstreams (Proposed)
**Context:** the owner picked per-group AAAA filtering (FLT-016, from Pi-hole's feature requests): devices on a network with broken IPv6 wait on AAAA answers before falling back to IPv4.
**Decision:** `[[group]] filter_aaaa` answers the group's AAAA questions NOERROR with no records (no SOA: clients just ask again, cheaply). Placed after local data, zones, quick rules, schedules, list rewrites, and the filter decision, so configured local IPv6 addresses still answer and blocked names still get their block answer; before rewrites, safe search, the cache, and upstreams, so nothing is fetched for it. Status `special`; explain reports it. Rejected with `dns64` (contradictory). HTTPS records are left alone: stripping `ipv6hint` would mean rewriting RDATA on the query path, and the request was for AAAA.
**Consequences:** the cost is one comparison for non-AAAA queries and a group lookup for AAAA. Browsers that use HTTPS-record IPv6 hints may still try IPv6; documented.

## ADR-113 — NSID from the node's name, only when asked, appended to our OPT (Proposed)
**Context:** the owner picked NSID (DNS-021, from Technitium #1932): behind one address (a load balancer, resolver pods, the homelab's .112), there's no way to tell which node answered.
**Decision:** `[dns] nsid` (default off: any allowed client sees the name) adds an NSID option with this node's name (`[node] name`, else the host name, a pod's name in Kubernetes) to answers whose query carried the NSID option. It's added in `finish`, which every answer path goes through, by appending to our OPT record when it's the message's last record and fits; otherwise the answer goes out unchanged. The name lives in the reloadable policy, so `[dns]` being shared turns it on cluster-wide while each node names itself. `id.server`/`hostname.bind` (RFC 4892) stay REFUSED for now.
**Consequences:** queries without NSID pay one option scan of their OPT (usually empty); bench-smoke unchanged.

## ADR-112 — Stale lists: content unchanged for 30 days, URL lists only (Proposed)
**Context:** the owner picked stale-list detection (OBS-023, from Technitium #2198 and Pi-hole's "adlists that haven't changed in a long time"): a list whose maintainer stopped still downloads with HTTP 200 and the same body, so nothing fails.
**Decision:** a URL list is stale when its `last_changed` (the body's BLAKE3 changed; identical downloads don't count) is at least `stale_after_days` ago: `[filter]` default 30 days (a conservative value: the popular lists update daily or weekly), per list too, 0 = never. Exposed as `ListInfo.staleDays`, health reason `list_stale` (degraded, like a failing list), alert rule `list_stale`, and a line on the Lists page. Files and inline rules are never stale (they change when you change them).
**Consequences:** a list that's fine but rarely updated needs `stale_after_days = 0`; documented.

## ADR-111 — Exclusions applied by the aggregator, a shared one-of section managed like the rate limit (Proposed)
**Context:** the owner picked "keep names and devices out of the log and stats" (OBS-022, Pi-hole's most-voted logging request) and asked for a toggle in the settings and in GitOps.
**Decision:**
- One shared section, `[exclusions] { enabled, names, clients }`, outside `[telemetry]` (which stays with each node) so a cluster excludes the same everywhere. `enabled` is the toggle that keeps the lists.
- Applied on the aggregator thread when events are drained: a match is dropped before the analytics and every sink (query log, tail, anomalies, event sinks, shadow lists, exemplars, traces), and counted (`wayline_queries_excluded_total`). The hot-path `Metrics` counters still count it, so Prometheus totals stay complete and DNS cost is zero. The startup replay skips them too.
- Managed like `[ratelimit]` (ADR-069's one-of kind, now shared code): `PUT/DELETE /api/v1/exclusions/default` checked and applied, Settings → System with Revert to the file, MCP `plan_set_exclusions`, scope `config:write:exclusions`; under a GitOps authority, refused with the TOML to commit.
**Consequences:** the dashboard's totals no longer match Prometheus when exclusions are on (documented). Excluded queries can't be searched later. Up to 1,000 names and 1,000 clients (validated) keep the per-event check cheap.

**Note (2026-10-09):** the owner also picked "alert when a new device joins"; that exists already (alert rule `new_device`, OBS-010/T9.5, cluster-wide), so nothing was built. It's off at privacy level 1 and above.

## ADR-110 — Exemplars and traces from query events; trace IDs the query log can find (Proposed)
**Context:** the owner asked (2026-10-08) for OpenMetrics exemplars on the latency histograms and sampled/slow queries as OTLP traces (OBS-017), without costing DNS performance. The latency histogram is counted on the query path in per-thread atomics; nothing there knows a query's identity, and adding it would cost every query.
**Decision:**
- Exemplars and traces are built on the telemetry thread from the query events it already drains (a `Sink`), never on the query path. An exemplar slot per (path, bucket) is replaced at most once a second, so the per-event cost is a bucket lookup and a comparison; the trace ID is hashed only when a slot is refreshed or a query is traced.
- **Trace ID = start time ‖ keyed hash of the query-log row**, not a random ID: `ts_us` (8 bytes) ‖ BLAKE3 keyed with the cluster's privacy key over `ts_us`, `client`, `qtype`, `name` as the query log returns them (after the privacy level). No storage change: the query log finds it by searching that microsecond and recomputing the ID per row, on any node (the key is the cluster's) and across a mixed-version cluster (the route checks after federation). A random ID would need a new query-log column; an unkeyed hash would let anyone with an ID confirm a guessed name. It's not random as W3C recommends; the time it reveals is already in the exemplar.
- OpenMetrics is served only when the scraper asks (`Accept`), by converting our 0.0.4 exposition (one writer, two formats). Prometheus asks for it by default, so it's verified against Prometheus 3.5 and the strict `prometheus_client` parser, with `[telemetry.metrics] exemplars = false` as the way back.
- Traces reuse the OTLP endpoint (JSON, like metrics and logs; no new dependency), off by default (`traces_sample_every`, `traces_slow_ms`). Spans come from the event's timings only: a server span and an upstream client span placed at the query's end (the event has the wait's length, not its start). Bounded queue (4,096), dropped and failed counted.
- Only `wayline_query_duration_seconds` gets exemplars: upstream exchanges have no query name (their histogram stays as is).
**Consequences:** an exemplar is a recent example per bucket, not the worst one. Trace IDs of queries before a privacy-key change (joining a cluster) no longer match their rows. Privacy level 3 still sends traces (hashed names, no clients), like event sinks.

## ADR-109 — Shadow lists decided again on the telemetry thread; over-blocking from retries and quick allows (Proposed)
**Context:** the owner asked (2026-10-08) for shadow mode for lists (count what a list would block for a week without enforcing it) and an over-blocking view (blocked names that are retried or allowed right after), within the no-performance-cost condition (OBS-018).
**Decision:**
- A shadow list is compiled into the same snapshot (no second compile, no extra memory beyond its names) and left out of every enforcing mask, so the query path is unchanged: it never consults shadow lists at all.
- The would-be decision is made **off the query path**: a telemetry-thread sink re-runs `Matcher::decide` for answered queries with the group's mask plus its shadow lists. This costs a filter lookup (about 0.3–1 µs) per answered query on the telemetry thread, and only while some list is in shadow mode. If the thread falls behind, events drop (counted) and DNS is unaffected. The group comes from the event (the primary group); a device whose own client entry names extra groups is judged by its primary group only.
- Over-blocking evidence uses only what the events already carry: retry bursts (10 blocked queries in 60 s from one device; ad libraries do this too, so it's ranked low) and `allowed_after_block` (the same device answered within 10 minutes of a block: a pause or a quick allow; ranked ×10). Thresholds are fixed for now (conservative, not in the request).
- Bounded state: recent blocks 8,192, suspects 512, devices 4,096 per shadow list and 64 per suspect, 256 tracked names per list. Since start, per node; reads merge every node's.
- Names follow the privacy level (hashed at 1+); devices aren't counted at 2+.
**Consequences:** counts reset on restart (Prometheus keeps `wayline_list_shadow_hits_total` history). Turning a list from shadow to enforce is an ordinary list change (API, UI, MCP plans).

## ADR-108 — Upstream truth checks: sampled second opinions compared by RCODE and addresses (Proposed)
**Context:** the owner asked (2026-10-08) for upstream truth checks: sampled comparison with a second upstream, and per-upstream DNSSEC-failure and EDE breakdowns (OBS-019), without costing DNS performance.
**Decision:**
- Second opinions are **off by default** (`sample_every = 0`): the second upstream sees the sampled names, a privacy choice the owner should make per network. A sample below 1 in 100 warns.
- They run after the client's answer, in their own task, at most 8 at once (more are skipped, never queued), from the asynchronous upstream path only. Sampling is one atomic counter.
- The comparison is deliberately coarse: response code plus the set of A/AAAA addresses. `filtered` (one side resolves, the other gives nothing or a sinkhole) is the signal that matters; `different_addresses` is expected from CDNs and shown as such, not as an alarm. TTLs, record order, and other types are ignored.
- The second opinion comes from the `reference` group when set (its strategy picks the member), else from another member of the answering group: comparing upstreams the user already trusts with the same question. A one-member group gets none unless a reference is set.
- EDE codes and DNSSEC verdicts are counted for every upstream answer (no sampling): a scan of the answer's records for the OPT, a lock only when an EDE is present, and an atomic increment per verdict. The (upstream, code) map is capped at 2,048 pairs.
- Counts are since start, per node; nothing alerts or changes health on its own (no thresholds the owner has agreed to yet).
**Consequences:** second opinions add upstream traffic (1/N) and a little upstream load. The second exchange is ordinary upstream traffic: it updates that upstream's health and appears in dnstap's forwarder messages.

## ADR-107 — Synthetic probes through the upstream client, kept out of the analytics (Proposed)
**Context:** the owner asked (2026-10-08) for synthetic probes of every listener and protocol, plus listener certificate expiry (OBS-020). `/readyz` only says the sockets are bound; nothing checked that a listener answers, and only the cluster certificate's expiry was exported.
**Decision:**
- Each node probes its own listeners (so in a cluster every node is checked, resolver pods included) with the upstream client it already has for every protocol: a probe is a real client of the listener. Wildcard binds are asked on loopback. TLS verification is off (the probe connects by IP); expiry comes from the certificate file instead.
- The question is `probe.wayline.invalid` A: RFC 6761 makes `.invalid` NXDOMAIN, which the special-name handling answers without an upstream, so a probe tests Wayline and not the internet. Any well-formed answer is a success (a REFUSED from tight `allowed_networks` still proves the listener answers).
- Probe queries pay the normal query path, so they're counted by the counters (a few per minute), but the telemetry thread drops their events before the analytics, the query log, and the exports (a byte comparison per event there; nothing on the query path). They skip dnstap's forwarder observer (`UpstreamOptions::observe`); dnstap's client-side tap still sees them.
- PROXY-protocol listeners are skipped (the client doesn't send the header) and say so.
- Health (conservative, not in the request): two failures in a row degrade, so one dropped UDP packet doesn't; a node whose every listener fails is `not_serving` (and softened like it in a cluster); a certificate within `cert_warn_days` (14) degrades, an expired one is severe.
- Extra targets (`[probe] targets`, by IP) cover the path devices use: a load balancer's address. Hostnames are refused (no resolver to trust for the probe's own name).
**Consequences:** a new upstream client per probe per round (connection setup included, which is part of what's tested). An extra target that isn't Wayline answers with whatever it answers, which still counts as answering.

## ADR-106 — Cache sizing from a sampled ghost list of evicted keys (Proposed)
**Context:** the owner asked (2026-10-08) for cache sizing advice from a ghost list (OBS-021), without costing DNS performance. The memory gate (T10.2) is failing, so the estimate itself must stay small; a full ghost list (one record per evicted key) would cost tens of bytes per cached answer.
**Decision:**
- Spatial sampling (SHARDS, Waldspurger et al., FAST '15): only keys whose fingerprint has bits 32–35 clear (1 in 16; the shard uses the high bits and the map the low ones, so the sample is spread over every shard). A sampled key's reuse distance is exact, so the counts scaled by 16 estimate the whole cache.
- Distance in evictions, compared with the shard's live entry count: S3-FIFO isn't LRU, so "N more entries would have held it" is an approximation, good enough to separate "1% more hits" from "nothing to gain"; the advice says "estimated".
- A key counts only if its answer would still have been fresh when it came back (expiry on the entry's own clock), so a bigger cache isn't credited with answers it would have had to fetch again.
- Recorded in `insert` (an upstream answer arrived) and eviction only: the lookup path, hit or miss, is unchanged. Memory: about 50 bytes per sampled ghost, at most 2 × live/16 + 16 per shard (~3 bytes per cached answer).
- Advice thresholds (conservative, not in the request): grow when a step adds ≥ 1 percentage point of hits (the smallest such step); shrink only with no evictions after 100,000 lookups and a peak under half the budget (to the peak plus half, at least 4 MiB); nothing before 10,000 lookups.
**Consequences:** counts restart with the process. The peak is the sum of shard peaks (an upper bound), which only makes "shrink" less likely. Each cluster node judges its own cache.

## ADR-105 — Service-level objectives from the time buckets, with multi-window burn rates (Proposed)
**Context:** the owner asked (2026-10-08) for SLOs with burn-rate alerts, an error-budget card in the UI, and the burn folded into the health level (OBS-016). The data was there (per-minute and per-hour counts by RCODE, latency histograms on `/metrics`), but nothing turned it into objectives, and the time buckets had no latency information.
**Decision:**
- Two objectives, configured in `[slo]` (on by default): availability, responses that aren't SERVFAIL (99.9%), and latency, timed queries answered within `latency_ms` (99% within 250 ms). The event sets match the Prometheus series exactly: availability over `wayline_responses_total` (every RCODE), latency over `wayline_query_duration_seconds_count` (every status but `dropped`), so the UI and Prometheus agree. DNSSEC failures and broken authoritative servers count as SERVFAIL: that's what devices saw.
- `latency_ms` must be a bucket bound of `wayline_query_duration_seconds` (1 … 5000 ms), so a recording rule can compute the same SLI from `le`. The aggregator counts answers slower than it per time bucket (`slow`); the rollups store it as a tagged section after the named groups, which older builds skip.
- The status is a pure function over the federated time buckets (minutes for 6 hours, hours for the window), in `wayline-api` (`slo::status`), shared by the route, the alert rule, and health. Nothing new runs on the query path.
- Warnings use the SRE workbook's multi-window, multi-burn-rate pairs, tuned for a 30-day window: fast 14.4× (1h and 5m), slow 6× (6h and 30m), ticket 1× (3d and 6h). Fast and slow degrade the health level (`slo_burn`) and fire `slo_burn` rules; ticket is shown only.
- Conservative choice (not in the request): a pair needs ≥ 50 answers in its short window and ≥ 10 bad answers in its long one, so one SERVFAIL among 20 answers at night on a home network doesn't page. The Prometheus alerts carry the same minimums.
- Prometheus gets `wayline_slo_objective_ratio{slo}` and `wayline_slo_latency_threshold_seconds`; the chart's `prometheusRule.slo` values render recording rules and alerts, and `deploy/prometheus/build.sh` renders the same group as a plain rules file. The chart's values must be kept equal to `[slo]` by hand (the chart can't read the nodes' configuration).
**Consequences:** the SLO read costs one federated round of time buckets (minutes for 6 hours, ~720 hour rows). Hours stored before this release have no slow count, so the latency objective reads them as all quick until they age out of the window. A target of 100% is refused (no budget).

## ADR-104 — One health level: healthy, degraded, severe (Proposed)
**Context:** the owner asked (2026-10-08) for a health icon next to the navigation's project links, with three states: healthy, degraded (e.g. a cluster node down, clients rate-limited), and severe (an upstream not answering, the system not working). The signals exist (circuit breakers, the cluster view, the query counters, list state, host samples), but nothing combined them, and some (upstream health, readiness) were only ever read on the node answering the API.

**Decision (owner's answers, 2026-10-08):**
- `GET /api/v1/system/health` (and the MCP tool `health`) returns `level` and `reasons` (`level`, stable `code`, `summary`, `node`, a UI `link`). In a cluster every node is asked for its own conditions (a federated read, like the dashboard); the answering node adds the cluster's (peers unreachable or behind). A peer that doesn't answer is listed in `missingNodes`.
- **Severe:** every upstream of a group not answering (open or half-open breaker); no node serving DNS; SERVFAIL for 25% or more of the last 5 minutes' queries (at least 50).
- **Degraded:** one upstream down while its group still answers (the owner's call: one upstream down is degraded); a node unreachable, not serving while others serve, or behind on configuration for a minute; a list failing to download; any query rate-limited in the last 5 minutes (a device asking faster than `[ratelimit]` allows); SERVFAIL 5% or more; a data disk over 90% full.
- Device anomalies don't count (the owner's call: otherwise findings would have to be acknowledged to get the icon green).
- No extra hysteresis: every condition already has a window (the breaker's, 5 minutes, the 15 s heartbeat), so a single failed lookup doesn't change the level.
- The UI polls every 30 s. The icon changes shape as well as color (circle ✓, triangle !, octagon ×), so it reads without color; on phones, where the sidebar is hidden, a dot on the menu button shows when the level isn't healthy.

**Consequences:** a health read costs one federated round (bounded by the 2 s deadline) and a few local reads; nothing touches the query path. Thresholds are fixed for now; making them configurable is a follow-up if the defaults don't fit.

## ADR-103 — Acknowledged anomalies travel with the configuration (Proposed)
**Context:** the owner asked (2026-10-08) for a way to acknowledge anomaly findings and have the whole cluster honor it. Findings were per node (each node learns from the queries it answers), the Anomalies page and badge showed only the node answering the API, and the anomaly alert rule, evaluated on the primary, saw only the primary's findings. Ephemeral resolver pods serve no UI, so their findings were never visible at all.

**Decision:**
- Findings are federated: `GET /analytics/anomalies` gathers every node's, merges the same finding seen by several nodes (one entry, `nodes` lists them), and the alert rule therefore sees them all.
- Each finding has a stable ID: its window start (8 hex digits) and an FNV-1a hash of kind, device, domain, and window length (8 hex digits). Every node computes the same ID, and the ID says how old the finding is, so acknowledgements can be pruned without looking findings up.
- Acknowledgements live in `state.db` (`anomaly_acks`: ID, who, when, note, window start). The primary records them; a replica forwards the write over the cluster channel (as configuration writes are, ADR-054) and records it locally at once so its own pages show it. The primary publishes the whole set as a blob in every manifest (`anomaly_acks`, ignored by older builds), next to users and tokens (ADR-045); replicas replace their copy with it, so a node that was down catches up when it reconnects. An emergency primary passes on the set it inherited.
- Acknowledging isn't a configuration change: it's allowed in a GitOps-managed cluster, like pausing blocking. It needs the operator role (agents: `ops:anomalies`, an immediate op without a plan) and is audited as `anomaly.ack` / `anomaly.unack`.
- Kept 60 days from the finding's window, at most 10,000, so the published document stays small.
- Acknowledged findings stay in the list (hidden unless "Show acknowledged") and keep their evidence; the badge counts only unacknowledged ones, and anomaly alerts skip them.

**Consequences:** an acknowledgement is a new configuration version (seq), like a user change: replicas apply it with a reload, and the Cluster page's timeline shows the version. Acknowledging while the primary is unreachable fails with 503 on a replica, like other writes.

## ADR-102 — Privacy levels cover everything kept or shown (Proposed)
**Context:** review 04-04 and 04-05. `spec/06` §4 defines privacy levels 0–3 ("Pi-hole parity"), and §7.1 says anomaly findings honour them. The levels were applied to the query log, the live tail, and event sinks, but not to `rollups.db`'s hourly top lists, the in-memory analytics the API serves (top lists, a device's page, first-seen domains, anomaly findings), or the anomaly engine. Level 1's hash is unsalted, so anyone holding a log can confirm a guessed name.

**Decision (the owner chose Pi-hole's reading, 2026-10-08):**
- The levels govern everything kept or shown. The aggregator thread applies them once, before the in-memory analytics see an event (`Hub::set_privacy`): names hashed exactly as the query log stores them at 1 and above, client addresses dropped at 2 and above. The query log, tail, and sinks keep applying the level themselves, so nothing is hashed twice; `rollups.db` takes its top lists from the analytics and drops the client list at 2 and above.
- The anomaly engine is off at 1 and above, as it was at 3: its findings name domains and devices, and the DGA score would read hashed names as random. New-device alerts come from it, so they stop too. The masked-client detector is off at 2 and above, where every query looks like one client.
- Counts, graphs, and latency percentiles work at every level.

- Level 1's hash is keyed (review 04-05, owner's choice of a per-cluster key): each node creates a random key in `<data_dir>/privacy.key`; a primary publishes its key in every manifest (`privacy_key`, ignored by older builds) and the other nodes, resolver pods included, adopt it, so names hash the same everywhere and shipped logs group with the primary's. An emergency primary passes on the key it inherited. Logs written before the change keep their unkeyed hashes.

## ADR-101 — A snapshot keeps at most `[filter] max_regexes` regex rules, 1,000 by default (Proposed)
**Context:** Code review of v0.2.0, finding 02-08 (owner's answer, 2026-10-07: a cap, with the overflow reported). Regex rules are tried on every query that no exact or suffix rule settles, and nothing bounded their number. Measured with `matcher_bench` on synthetic patterns sharing a prefix: 200 cost 0.4 µs per query at the median, 1,000 cost 1.1 µs, 1,500 cost 1.6 µs (41 MiB), and 2,000 grew past 5.9 GiB of memory within two minutes. The cause inside the regex engine's automaton wasn't pinned down.

**Decision:** The compiler keeps the first `max_regexes` rules, in list order then line order (default 1,000, `0` = no limit, at most 100,000), and reports the rest as rejected regexes: per list in the manifest (`regex_skipped`), on the Lists page and `GET /api/v1/lists`, as `wayline_list_regex_skipped{list}`, and in the log and `wayline lists compile`. The default sits below the measured cliff with room for lists whose patterns are heavier than the synthetic ones.

**Consequences:** A list shipping more regexes than the limit loses its tail silently to DNS but loudly to operators; raising the limit is the operator's call, with the measurements in `docs/running.md`. If the engine's behaviour is later understood or fixed, the default can rise. `bench-smoke` doesn't yet include the 1,000- and 2,000-pattern points the review asked for.

## ADR-100 — The advertised EDNS payload size is `[dns] edns_payload` (Proposed)
**Context:** Code review of v0.2.0, finding 01-12 (owner's answer, 2026-10-07: a configuration key). DNS-005 says "a configurable advertised UDP payload size (default 1232)", but the value was a constant in the pipeline's settings and no key reached it. The config has no section for answer behaviour, and the spec doesn't name one.

**Decision:** A new `[dns]` section with one key for now, `edns_payload` (default 1232, 512 to 4096: the UDP workers' send buffer is 4,096 bytes, `crates/wayline-net/src/sys.rs`). It needs a restart (listed with the other restart-only sections); other answer-shaping settings can join the section later.

**Consequences:** Operators on a jumbo-frame or fragmentation-safe network can raise the size; the default and the DNS Flag Day reasoning are unchanged. Upstream-facing payload sizes (`edns_payload` per upstream, `spec/04`) are separate and untouched.

## ADR-099 — Connection limits per listener, and per client address (Proposed)
**Context:** Code review of v0.2.0, pass 01 (owner's answer to question 2, 2026-10-07: a per-address cap of 32, configurable). Every stream listener capped connections globally at 1,024 and nothing per client, so one host could take every slot (TCP, DoT, DoH) until a restart; the QUIC listeners had no cap at all (01-02). The spec doesn't say how a client is told apart, or what a balancer does to the count.

**Decision:**
- `[[listen]] max_connections` (default 1,024) and `max_connections_per_address` (default **32**, `0` = no limit) on `tcp`, `dot`, `doh`, `doh3`, and `doq` listeners. Over a limit, a connection is refused or closed at once and counted (`wayline_{tcp,doh,doq}_rejected_total` for the overall limit, `…_rejected_per_address_total` for the per-address one).
- The address counted is the **client's**: after the PROXY protocol v2 header when `proxy_protocol` is on (a balancer's own address is never counted for everyone), and after the QUIC handshake for `doq` and `doh3` (before it, the source address can be spoofed, which would let an attacker spend a victim's budget). An IPv4 client is one address; an IPv6 client is its **/64**, because a host rotates through its prefix; IPv4-mapped IPv6 addresses count as IPv4.
- No address is exempt (loopback included): a limit of 32 is far above what a client needs, and operators who proxy many clients through one address set the limit higher or `0`.

**Consequences:**
- Behind a load balancer that hides client addresses (no PROXY protocol, source NAT, Kubernetes `externalTrafficPolicy: Cluster`), every client shares one count, so the default 32 can starve legitimate TCP/DoT/DoH clients. `docs/running.md` says so next to the key; the Helm chart's default exposure (`externalTrafficPolicy: Local`) keeps client addresses.
- Changing a limit restarts that listener (the existing replace-on-change rule); open connections finish first.
- The count is one short lock per accepted connection, off the UDP path.

## ADR-098 — DNSSEC: library limits are indeterminate; bogus names are logged while trying validation (Proposed)
**Context:** Running `[dnssec] mode = "permissive"` on the live cluster (2026-10-07) counted 14 bogus answers in five minutes. hickory 0.26's validator returns an error both for a broken proof and for its own limit ("exceeded max validation depth", logged at ERROR); Wayline treated every non-network error as bogus, so `validate` mode would have answered SERVFAIL for such names. Its log named none of them. On `prod.ftl.netflix.com` (unsigned zone, CNAMEs) hickory repeats NS and DS lookups for the same name until the limit. Raising the limit from 26 to 40 overflowed a runtime thread's stack in a debug build.

**Decision:**
- The depth limit stays at hickory's default (26). Hitting it is **indeterminate**: the answer is fetched again unvalidated and served without AD, in both modes. Other validation errors stay bogus.
- In permissive mode every bogus answer is logged at INFO with its name, type, and EDE code (`DNSSEC: bogus answer served (permissive mode)`), so a trial shows which names would fail.
- hickory's `hickory_net::dnssec` log target is off: Wayline counts and logs each verdict itself (that module warned on every unsigned NODATA).

- **Unsigned zones proven by Wayline (T10.9).** The trial also showed hickory judging names in unsigned zones bogus when reached through CNAMEs (`www.netflix.com`, `www.amazon.com`, `www.bbc.co.uk`: EDE 10), though it validated the parent's denial of their DS correctly. Before accepting a bogus verdict, an error, or a validation that timed out, Wayline proves the zone unsigned itself: walking down from the domain under the TLD, the first zone apex (it has its own SOA, from an ordinary query) whose DS the parent validly denies (secure NSEC, or NSEC3 opt-out, which validates as insecure) is unsigned. If every owner in the answer and the question is in such a zone, the answer is insecure. Proven zones are remembered for 15 minutes (at most 4,096), and questions under them aren't handed to hickory again (which also avoids its NS/DS loop).
- Only the DS denial is trusted: whether a name is an apex comes from an unvalidated query, but a signed zone's DS can't be validly denied, so a spoofed apex answer can't make a signed zone insecure. A name inside a signed zone that isn't a cut (`www.isc.org`) is skipped because it has no SOA of its own.
- **Correction (2026-10-07, review 03-01):** the paragraph above is wrong for every name in a signed zone except its apex. A validated denial of a DS proves only that the name has no DS, and every ordinary name in a signed zone has none; the SOA comes from an unvalidated query, so a forger supplies it. Together they let a spoofed answer under a signed zone pass as insecure (and be remembered for 15 minutes). The denial must also show that the name is a delegation: the NSEC owned by the name (or the NSEC3 whose owner is the name's hash) lists NS and lists neither SOA nor DS (RFC 4035 §5.2, RFC 5155 §8.9; the check hickory applies in its own insecure-delegation case). An NSEC3 opt-out denial is still read as unsigned, as hickory has already checked it. The SOA query stays as a cheap pre-filter, never as evidence. The text above is kept as the record of what was first decided.
- **Deadline and limits (2026-10-07, review 03-05, owner's answer: give up at twice the query budget and serve the conservative verdict).** A validation holds one of the pipeline's in-flight permits (`spec/02` §8.4), and the proof walk could run for far longer than the client's budget (up to 3 × budget for the lookup, then up to 12 more queries of one budget each). Now the whole validation, the lookup and any unsigned-zone proof, ends within **two query budgets**; the lookup may use three quarters of that, so a lookup that loops (the Netflix case) is cut off in time for the proof to rescue it, and each step of the proof gets only what the deadline leaves. At most **8 proofs run at once**; one that finds no slot is "not proven". A name whose zone could not be proven unsigned is not walked again for **one minute**. All three can only make the answer more conservative: not proven means the bogus verdict stands, or, if the lookup produced no answer, stale or SERVFAIL as for any upstream failure. The cold-chain allowance for the lookup drops from three budgets to one and a half.

**Consequences:**
- Switching to `validate` can't SERVFAIL a name only because hickory gave up or misjudged an unsigned CNAME chain. Checked live (Quad9, 2026-10-07): in `validate` mode the Netflix, Amazon, BBC, and Apple names resolve (insecure), `isc.org` and `example.com` validate with AD, and `dnssec-failed.org` is refused (SERVFAIL); repeat questions are answered from the cache.
- A bogus verdict costs a few DS and SOA queries the first time a zone is seen (cached after). The first question under a looping name can still take about 1.5 s.
- hickory reports a negative answer whose proof isn't secure as an error carrying the proof (`DnsError::Nsec`); for a DS, `Insecure` is an NSEC3 opt-out denial, read as unsigned like a secure one.
- **Open (cold starts):** right after a start, Quad9 was seen closing DoT connections with queries unanswered (logged as `upstream connection ended why="closed by the server"`); a validation that loses `. DNSKEY` that way caches failures and calls signed zones bogus for a while. The pool now retries such a query once on a fresh connection, which fixed most cases in testing but not every one. Until the cause is known, `permissive` stays the recommended mode.

## ADR-097 — Releases: one workflow, checked before and verified after; main moves on at once (Proposed)
**Context:** T9.26 (OPS-004, owner request 2026-10-07: cut v0.1.0, and make releases deterministic for future agents). Tag builds already published signed binaries, versioned images, and a chart (ADR-038, ADR-046), but cutting one was a manual tag push, nothing checked the version against `Cargo.toml` or the chart, nothing confirmed the result, and edge builds kept the released version's number.

**Decision:**
- A `release` workflow (manual, input `X.Y.Z`) runs `deploy/release/preflight.sh`: X.Y.Z with no suffix, equal to `Cargo.toml`'s and the chart's version, a new tag, a notes file `deploy/release/notes/vX.Y.Z.md`, and a passing CI run on `main`'s head. Only then does it tag `main`'s head.
- A tag pushed with the workflow's token starts no workflows, so the release workflow starts the image workflow on the tag itself (`workflow_dispatch`). The image workflow's publish jobs run for pushes and dispatches on `main` or `v*` tags.
- The tag's build ends with `verify` (`deploy/release/verify.sh`): signatures, the binary's version and channel, "latest release", the four image tags as one multi-arch image, and the chart's version and appVersion. The release is done when it passes.
- Right after tagging, `main` moves to the next version (default: next minor) with `deploy/release/bump.sh`, because semver sorts `X.Y.Z-edge.N` below `X.Y.Z`. The workflow then starts CI and edge for that commit.
- A published tag is never moved or reused; a broken release is followed by a patch release.
- Release notes are hand-written per version; GitHub's generated changelog is appended.

**Consequences:**
- Releases are one button with the same checks every time; `docs/releasing.md` is the procedure for maintainers and agents.
- The workflow pushes one commit to `main` per release. If branch protection is added later, the bump step needs an exception or becomes a pull request.

## ADR-096 — A client group's own upstream group (Accepted)
**Context:** T9.25 (UPS-007, owner request 2026-10-06). UPS-007 already routes by client group (`[[route]] match_group`), but that lives in routing, not on the group, and the UI had no way to set it. The spec doesn't say how it ranks against domain routes, which group wins for a device in several, or what removing an upstream group a group uses does.

**Decision:**
- `[[group]] upstreams = "<upstream group>"`, validated like a route's `upstream_group`. The router turns it into a route for the group's clients that matches any name, placed after the explicit `[[route]]` entries. Precedence: a domain route (deeper suffix), then an explicit route of equal depth (a `match_group` route, which comes first), then the group's `upstreams`, then `default`.
- A device in several groups: the derived routes are ordered by group priority (highest first), then configuration order, so its highest-priority group with `upstreams` decides.
- Removing an upstream group that a client group or a route still uses is refused with a hint, rather than clearing the choice. Clearing it would quietly send, say, the kids' questions to `default` instead of a family resolver. Reverting an API override of the files' entry is allowed (the group stays).

**Consequences:**
- No hot-path cost: routes are consulted only on a cache miss, and the cache is already keyed by upstream group, so groups never share answers from different resolvers.
- `[[route]] match_group` stays for narrower cases (one group's `TXT` questions, say).

## ADR-095 — `$dnsrewrite` in lists: AdGuard's precedence, a supported subset (Accepted)
**Context:** T2.3 kept `$dnsrewrite` rules in the snapshot but didn't apply them (T7.20 put rewrites in the configuration). AdGuard-format lists and personal rule sets use them for local names, safe-search CNAMEs, and blanking names out. Without them those lists lose part of their meaning.

**Decision:**
- **Values supported:**
  - an address, either family (A/AAAA);
  - a name (CNAME);
  - `NXDOMAIN`, `REFUSED`, or `SERVFAIL`;
  - the full form for `NOERROR` with A, AAAA, or CNAME, and any rcode with an empty answer.
  Other record types (MX, TXT, SRV, HTTPS, …) make the line unsupported (counted, skipped), so a list author's intent is never half-applied.
- **Precedence, as AdGuard does it:**
  - a matching rewrite wins over blocking;
  - an exception (`@@…$dnsrewrite`, with or without a value) turns rewrites off for the names it covers;
  - `$client`, `$dnstype`, and `$denyallow` narrow a rewrite like any rule;
  - schedules and quick rules still come first.
- **Combining:** an rcode wins, then the first CNAME, then every address of the asked family. When the name is rewritten only for the other family, the answer is an empty NOERROR.
- **On the query path:** a matcher flag skips everything when no list has rewrites. Otherwise the modifier index is walked once more for the name. The answer has TTL 60, is attributed to the list in the event, and a CNAME is resolved through the normal path (cache, upstreams, filtering of the target).

**Consequences:**
- AdGuard-style lists and personal rules work as their authors meant.
- Configuration rewrites (`[[group.rewrite]]`) stay the per-group tool. List rewrites follow the lists a group uses.

## ADR-094 — Local zones answer SOA and NS at their apex; no zone transfers (Accepted)
**Context:** T7.22's zones answered their records, but not `SOA` or `NS` at the apex. Their negative answers carried a placeholder SOA owned by the question name. Tools (`dig SOA`, monitoring checks, some resolvers' zone-cut detection) expect real ones.

**Decision:**
- **From the zone file:** if it has SOA and NS at its apex, they're served as written. Relative names are completed with the origin.
- **Otherwise, made up** as Unbound does for local zones:
  - NS `localhost.`;
  - SOA `localhost. hostmaster.<zone>`;
  - serial = load time;
  - refresh 3600, retry 600, expire 86400;
  - MINIMUM = `negative_ttl`.
- **Negative answers** (NXDOMAIN and NODATA) carry that SOA owned by the apex, with TTL `negative_ttl` (RFC 2308).
- **Not done:** zone transfers (AXFR/IXFR). They need TSIG and secondary servers, which home and lab installs rarely have. The zone file, or Git, is the source to copy instead.

**Consequences:**
- `dig SOA`/`NS` and negative caching downstream behave as with any authoritative server.
- The made-up `localhost.` name server can't be queried from outside, which is the point: these zones are served by the resolver itself.

## ADR-093 — DNS stamps: enforce their certificate hashes (Accepted)
**Context:** T7.24 parsed DoH/DoT/DoQ stamps but skipped their hashes. A stamp's hashes are SHA-256 digests of the `tbsCertificate` of certificates in the server's chain: the publisher's way of saying "only these CAs (or this certificate) may vouch for it". dnscrypt-proxy enforces them.

**Decision:**
- Hashes are parsed. Each must be 32 bytes, or the stamp is malformed.
- When a stamp has hashes, the normal verification runs first, then some certificate in the presented chain must match one. With `tls_insecure_skip_verify` the match is still required, as for SPKI pins.
- No opt-out switch. Someone who doesn't want the pinning uses the plain URL instead of the stamp, which is clearer than a flag that silently weakens what the stamp says.
- Failures name the cause.

**Consequences:**
- Stamps mean what they say.
- When a provider rotates its intermediate CA before republishing the stamp, that upstream fails until the stamp is updated. A group with another member fails over meanwhile.
- No built-in preset uses stamps.

## ADR-092 — Aggressive NSEC (RFC 8198): NSEC ranges per upstream group, NSEC3 later (Accepted)
**Context:** ADR-086 deferred RFC 8198. The owner asked for the deferred features that make Wayline a more complete DNS product. Unbound and BIND both do this by default, and on a home network the root zone's NSEC records cover the steady trickle of made-up TLDs (`.lan`, `.home`, `.localdomain`).

**Decision:**
- **What's kept:** after the validator proves a negative answer secure, its NSEC records are cached, keyed by owner in canonical order, per upstream group. Each is kept only if:
  - it's proven secure;
  - it's inside the zone of the SOA that came with it;
  - it's signed by that zone.
  The SOA and all RRSIGs are kept too.
- **How long:** the NSEC's TTL, capped by the SOA's negative TTL (RFC 8198 §5.4). At most 20,000 ranges and 2,000 zones per group; past that, the ones expiring first go.
- **Answering on a miss, before going upstream:**
  - **NXDOMAIN** when one range covers the name and one covers the wildcard at the closest encloser (RFC 4035 §5.4).
  - **NODATA** when an NSEC at the name lacks the type and CNAME, and isn't a delegation (unless the question is DS).
  - **Nothing** below a delegation's or a DNAME's owner. The child zone, or the alias, decides there.
- **The answer:** NXDOMAIN or NODATA with the SOA and NSEC records, plus their signatures for DO clients, and AD as for any secure answer. TTLs are counted down to the earliest expiry. It's counted as synthesized, not as a validation.
- **Switch:** `[dnssec] aggressive_nsec`, on by default, as in Unbound.
- **Deferred — NSEC3:** synthesis needs the zone's hash parameters and a hash per lookup, and opt-out spans prove nothing for unsigned delegations. Worth doing with measurements.

**Consequences:**
- Repeated junk lookups under NSEC-signed zones (the root above all) stop reaching upstreams, and are answered in microseconds instead of a round trip.
- Answers still carry their proof, so a validating client downstream can check them.
- A config reload starts the cache empty, like the validator's own cache.

## ADR-091 — No DHCP server: routers hand out addresses (Accepted)
**Context:** T7.19 added an optional DHCPv4 server (OPS-008, ADR-078). The owner (2026-10-06): most people let their router serve DHCP, and DHCP sits outside what a DNS product should own. Keeping it means a privileged port (67), a lease state machine, and a failover question in clusters, all for few users.

**Decision:**
- The server goes: the code, `[dhcp]`, its end-to-end test, and its documentation. OPS-008 is descoped, and ADR-078 is superseded.
- Device names keep coming from outside DHCP sources:
  - routers' DHCP clients (`[[router]]`: UniFi, OPNsense);
  - mDNS announcements;
  - the importers, which still turn Pi-hole's and Technitium's DHCP reservations into named devices.
- `GET /api/v1/dhcp/leases` stays: these are the router's DHCP leases. It drops `reserved` and `source = dhcp`.
- A configuration that still has `[dhcp]` fails to load with the usual unknown-field error rather than being ignored. Neither of the owner's nodes used it.

**Consequences:**
- About 1,100 lines and a privileged port are gone. The scope stays DNS.
- Anyone who wants Wayline to serve DHCP needs their router, or dnsmasq beside it.

## ADR-090 — DoH load from h2load; restart counts in the data directory (Accepted)
**Context:** T9.13 picks up the deferrals of T0.3 (DoT/DoH load, a realistic profile) and T6.14 (restart counts, Grafana panels).

**Decision:**
- **Transports bench:** dnsperf (`-m tcp|dot`) measures TCP and DoT.
  - DoH uses h2load, a bench-only tool that isn't shipped. dnsperf's DoH client ran at about 40 ms a query against a listener that answers curl in 175 µs, so it would have measured itself.
  - DoH requests are GETs built from the same corpus, so the names match the other transports.
  - The existing `realistic-home` corpus stays with the swap test. The new mode uses cache hits, because the Python stub upstream would saturate first and hide the transports' cost.
- **Restart counts:** `<data_dir>/runs.json` holds `starts`, `unclean`, and `running`. A start increments `starts`, and adds to `unclean` if `running` is still set, then sets `running`. A clean stop clears it, even when startup fails.
  - It's written only by the process holding the data-directory lock.
  - An unreadable file starts over, rather than failing startup.
  - These are counters, so `increase()` over a range works across restarts. The heartbeat-observed `restarts` column in the cluster view stays as it is (what peers saw).
- **Grafana:** new rows for transports (queries by protocol, TLS/DoH/DoQ/PROXY problems) and the process (uptime, restarts, unclean starts, OOM kills, CPU, temperature, data-disk free). Every expression is checked with `promtool check rules` in the Prometheus image.

**Consequences:**
- What DoT and DoH cost compared with UDP is measured, and repeatable on any machine with h2load.
- A crash loop shows up as a number on the dashboard instead of a short uptime.

## ADR-089 — vqlog `or` and rollup windows; pre-save checks (Accepted)
**Context:** T9.12 picks up ADR-082's "not done" (`or`, rollup-backed long windows) and the pre-save checks deferred from T7.5.

**Decision:**
- **`or`:** `and` binds tighter. A parenthesized group is one term of the `and` list, one level deep. A bare `or` makes the whole stage one group, and mixing it with parentheses is refused as ambiguous rather than guessed. The plan keeps the plain conditions (still pushed into the index search) and adds `any_of` groups checked per row. At most 32 alternatives in all; `in (…)` covers many values of one field.
- **Rollup windows:**
  - **When:** a query whose `from` is older than `retention_days`, or any query while the query log is off, is answered from the rollups when it fits them.
  - **What fits:** `count` only, no `or`, buckets of whole hours, and at most one of status, qtype (the named ones), rcode, proto, and group, used as the key, the filter, or both. The rollups keep each breakdown on its own, so two can't be combined.
  - **Levels:** day buckets use the day rollups; everything else uses the hour rollups.
  - **Labels:** `source` says which store answered. A query that doesn't fit runs over the log as before, with a `note` saying the log only covers `retention_days`.
  - **Not chosen:** answering partly from each store. Its numbers would mix two sources, with no line between them.
- **Pre-save checks:** `POST /api/v1/checks/upstream` and `/checks/list` take the same body as the PUT.
  - The upstream check builds the upstream through the normal router (a configuration holding only it) and asks for `. NS` within 5 s. The list check downloads with `[filter]`'s limits, or takes inline rules, and parses as the compiler does.
  - `path` lists aren't checked: reading server files on request would be a new capability.
  - Both need the operator role and the entry's write scope (they reach out from the node), and both are audited. The paths sit under `/checks/` so they can't collide with an upstream or list named `test`.

**Consequences:**
- An agent can ask "blocked per day for six months" and get exact counts.
- Questions that need names or clients stay limited to what the log keeps, and the answer says so.
- A typo in an upstream URL or a dead list URL shows up before it's saved.

## ADR-088 — DNS64 exclusions and reverse names; syslog over TLS; a webhook spill (Accepted)
**Context:** T9.10 and T9.11 pick up the deferrals of T7.21 (DNS64) and T7.13 (event sinks).

**Decision:**
- **DNS64 exclusion set (RFC 6147 §5.1.4):** `dns64_exclude` on the group takes networks of either family. An excluded AAAA counts as missing. With all of a name's AAAA records excluded, AAAA records are made up for it. With some left, the excluded ones are removed, along with signatures, since the set they signed changed; DNS64 already never applies to CD clients. An excluded A record is never made into AAAA. `::ffff:0:0/96` is always excluded, as the RFC recommends.
- **DNS64 reverse names (§5.3.1):** a PTR question for an address inside the client group's /96 gets a CNAME to the embedded IPv4 address's `in-addr.arpa` name, resolved like a safe-search target. A private IPv4 address keeps RFC 6303's local NXDOMAIN, so it never goes upstream. Of the RFC's two options, the CNAME was chosen over making up a PTR record: it needs no state and shows where the answer comes from.
- **Syslog over TLS (RFC 5425):** `tls://host:port`, with octet-counted frames as on TCP, rustls with the public roots plus `tls_ca`, and the certificate checked against the host in the address. No client certificates (none asked for yet).
- **Webhook spill:** off unless `spill_max_bytes` is set (at least 1 MiB).
  - Refused batches are appended as JSON lines to `<data_dir>/sinks/<name>.spill`, with the send offset in a `.pos` file, so a restart doesn't resend what was sent. The file is compacted when it needs room and removed when it's empty.
  - Replay runs up to 20 batches after a delivered batch or on a quiet tick, and stops at the first failure. Events that arrive meanwhile wait in the sink's normal buffer.

**Consequences:**
- IPv6-only networks get working reverse names and can route around unreachable IPv6 ranges.
- A SIEM can take events over TLS.
- A collector outage no longer loses events, up to the cap. The disk writes happen only during an outage, on the sink's own thread.

## ADR-087 — Upstream follow-ups: DoH GET, UDP over SOCKS5, DNSCrypt relays, per-client ECS (Accepted)
**Context:** T9.9 picks up the deferrals of T7.8 (DoH), T7.16 (proxies), T7.23 (ECS), and T7.24 (DNSCrypt).

**Decision:**
- **DoH GET:** `doh_method = "get"` puts the query in `?dns=` (base64url, no padding) with ID 0; POST stays the default (smaller requests, no URL length concerns).
- **UDP through SOCKS5:** a `udp://` upstream with a `socks5://` proxy uses UDP ASSOCIATE (RFC 1928 §7). Up to four associations are kept for reuse; one whose control connection or relay fails is dropped. The TCP retry for a truncated answer goes through the proxy too. HTTP proxies still refuse `udp://` in the configuration check.
- **Anonymized DNSCrypt:** `relay` (a relay stamp, type 0x81, or `ip:port`) on a DNSCrypt upstream prefixes every packet with the anonymized-DNSCrypt header (8 × 0xff, 0x0000, the server's address as IPv6, its port), the certificate query included, over UDP and TCP. One relay per upstream; choosing relays at random from a list is left to configuring several upstreams in a group.
- **Per-client ECS (`ecs = "client"`):** the client's source address cut to /24 or /56 (RFC 7871 §11.1). Gaps resolved conservatively:
  - nothing is sent for non-public sources (private, loopback, link-local, CGNAT, ULA);
  - ECS options sent by clients are still never forwarded or echoed, so a downstream forwarder never caches an answer as if it were scoped;
  - the cache key gains the packed subnet (8 bytes per key, 0 when unused), but only for groups that have a `"client"` member, which is a flag checked once per miss;
  - entries are keyed by the source prefix, not the upstream's SCOPE: never shared more widely than the subnet sent, at the cost of fewer hits;
  - scoped entries aren't written to the cache file, whose format has no subnet.

**Consequences:**
- DNSCrypt users get the anonymity dnscrypt-proxy's relays give, and SOCKS5 users keep UDP's latency.
- `ecs = "client"` multiplies cache entries by the number of client subnets; it's meant for resolvers with public clients, and does nothing on a home network.

## ADR-086 — Recursion and DNSSEC follow-ups: priming, hedging, EDE reasons, an anchors file; RFC 5011 and 8198 deferred (Accepted)
**Amended by:** ADR-092. RFC 8198 (aggressive NSEC) was implemented later; RFC 5011 stays deferred.
**Context:** T9.8 picks up the deferrals of T6.3 (DNSSEC) and T7.15 (recursion).

**Decision:**
- **Root priming (RFC 8109):** on first use, the hints are asked for `. NS`; the answer's glue (or, without it, lookups of the names) becomes the cached root zone cut, renewed when it expires (TTL capped at a day). A failed attempt waits a minute before the next.
- **Hedged queries:** a server that hasn't answered after 1.5 × its smoothed RTT (at least 150 ms; 400 ms when unknown) is joined by the next server; the first usable answer wins. It costs at most one extra query per slow step, inside the 96-query budget.
- **EDE reasons:** a bogus answer's RRSIGs give the code: none for the records that answer → 10, all expired → 7, all not yet valid → 8 (serial-number time comparison), else 6. The library's validator doesn't expose its reason, so this reads the signatures it returns.
- **Trust anchors:** both current root KSKs (20326, 38696) ship built in (a test pins them). `[dnssec] trust_anchors_file` replaces them with a file of DNSKEY records; a bad file keeps the built-in ones.
- **Deferred — RFC 5011** automated trust-anchor updates: they need a persistent state machine with a 30-day hold-down for a root KSK change that happens every several years, which builds already carry. The anchors file covers the gap.
- **Deferred — RFC 8198** aggressive NSEC caching: it needs a cache of validated NSEC/NSEC3 ranges next to the library's validator and answer synthesis on the query path; worth doing with measurements, not as a follow-up.

**Consequences:**
- Recursive lookups ride out a slow server and a moved root server.
- SERVFAILs say why a signature failed.
- Validation survives the root key rollover with no action.

## ADR-085 — Alert email: a small built-in SMTP submission client (Accepted)
**Context:** T9.4 (OBS-010 lists email as a destination; deferred in T7.12). The owner has no relay of their own.

**Decision:**
- A minimal client in the binary (`smtp.rs`, written from RFC 5321/3207/4954/5322) over the rustls stack already shipped, instead of a mail library: one message per connection, STARTTLS (`smtp://`, 587) or implicit TLS (`smtps://`, 465), AUTH PLAIN or LOGIN, the public roots plus `tls_ca`, base64 text bodies, RFC 2047 subjects.
- A password is only sent encrypted: STARTTLS can't fall back to plain, and `smtp+insecure://` (for local catchers) refuses a username in the configuration check.
- Validation: CI runs a scripted SMTP server (STARTTLS with a private CA, implicit TLS, a wrong password reported as 535); Mailpit was checked by hand as an independent implementation; real delivery is the owner's choice of provider (a Gmail app password needs no relay).
- Not done: HTML mail, DKIM (the provider signs), a queue (a failed alert is logged like any destination).

**Consequences:** email works with any provider that offers SMTP submission, for about 30 KiB of code and no new dependency.
**Amended by ADR-179:** on a destination made through the API, `password_file` (and ntfy's or Gotify's `token_file`) is set by an administrator, in a folder meant for secrets.

## ADR-084 — WASM upstream plugins: deferred, and wasmi rather than wasmtime if built (Accepted)
**Context:** M8 lists WASM upstream plugins; `04` §3 and ADR-007 name wasmtime behind a feature flag. T7.16 shipped the out-of-process plugins (`unix://` and `exec://`, DNS wire format), which already let any language implement an upstream.

**Measured (2026-10-06):** stripped, LTO, `panic = "abort"` release binaries of a program that compiles one module, against an empty program, on x86_64 Linux:

| Engine | Adds (raw) | Adds (gzip -9) |
|---|---|---|
| wasmtime 49 (Cranelift JIT, component model) | 9.4 MiB | 3.3 MiB |
| wasmi 2.0 (interpreter, pure Rust) | 1.7 MiB | 0.6 MiB |

The release binaries are 19–23 MiB raw today, and the image budget is 15 MiB compressed (OPS-001).

**Decision:**
- Don't build WASM plugins now. There's no user request; the process plugins cover the use case; and a sandboxed host networking API is a design of its own.
- If they're built, use **wasmi** behind an off-by-default `wasm` feature. It costs about a fifth of wasmtime's size, is pure Rust (no JIT, so it runs on armv7 and under seccomp profiles that forbid executable memory), and is fast enough for a per-query function that mostly waits on the network.
- Revisit on a concrete request, for example a resolver protocol that people want to ship as one file.

**Consequences:**
- M8 closes without code here.
- The plugin story stays the process boundary: crash isolation, and any language.

## ADR-083 — io_uring UDP: measured, not adopted (Accepted)
**Context:** M8 lists io_uring; `02` §3 calls it "a P2 experiment behind a feature flag". The UDP listener already batches with `recvmmsg`/`sendmmsg` on one `SO_REUSEPORT` socket per worker, so the syscall cost per query is already amortized.

**Measured (2026-10-06):** a standalone spike, not in the repo: one server thread doing the same per-datagram work both ways (64-slot `RecvMsg`/`SendMsg` io_uring ring vs 64-message `recvmmsg`/`sendmmsg`), loopback, WSL2 kernel 6.18, 8 cores, alternating 5-second rounds.
- With 4 client threads: 530.8k vs 526.3k answered per round (io_uring −0.9%).
- With 7 client threads (server about 90% CPU): 456.8k vs 471.6k (+3%).
- The spread between rounds was about ±15%, so neither difference is meaningful.

**Decision:** keep `recvmmsg`/`sendmmsg`; don't add an io_uring listener or feature. Reasons:
- No measured gain.
- More `unsafe` in the hot path (buffers that must outlive submissions).
- A second listener to test.
- io_uring is often unavailable where Wayline runs: Docker's default seccomp profile blocks it, and some distributions disable it (`kernel.io_uring_disabled`).

Revisit if a profile on real hardware shows syscalls dominating at the owner's target rates. Multishot receive with provided buffers would be the variant to try.

**Consequences:**
- One UDP code path.
- The M8 item is closed with data rather than code.

## ADR-082 — vqlog: a pipe language compiled to qlog searches, aggregated in memory (Accepted)
**Context:** T8.4, AGT-012: "a constrained, safe query DSL (`vqlog`) over the query log and rollups (filter, group by, top-K, percentiles, time bucket), with a cost estimate, exposed as one tool". The spec doesn't fix the syntax, the limits, or the scope.

**Decision:**
- Syntax: stages separated by `|` — `from`, `where` (conditions joined by `and`; `in (…)` lists instead of `or`), `bucket`, `by`, `stats`, `top`, `sort`, `limit`. A fixed grammar parsed into a plan in `wayline-api` (syntax errors are 400s with hints); no expressions, functions, or joins. The name kept from the spec (`vqlog`) although the product was renamed.
- Execution reads the query log only, not the rollups: rollups can't filter by name or client, and percentiles over them would be approximations of approximations. The conditions the qlog index can use are pushed into the search (time, one name, one client, group, statuses, qtypes, rcodes, one upstream, minimum latency); every condition is also checked on each row. Grouping is exact, in memory; percentiles are exact (nearest rank).
- Cost: a header-only estimate (segments, blocks, and rows that could match, using the same block skipping as search) before the scan, returned with every answer; `dryRun` returns only that. Above 100 million estimated rows the query is refused. The scan stops at 2 million matches, 100,000 groups, or 25 seconds and reports `truncated` with the reason; results then cover the newest queries.
- Access: `querylog:read` (it reads per-device, per-name rows); not group-aware, so group-restricted agents can't use it. Scope: this node's log plus the logs shipped to it (CLU-007), so the primary of a shipping cluster sees everything; `missingNodes` as elsewhere.
- Not done: `or` between fields, rollup-backed long windows, per-cluster fan-out with mergeable sketches, a UI editor.

**Consequences:**
- One MCP tool answers most analytics questions with exact numbers and a visible cost; the narrow tools stay for the common ones.
- Long windows on busy networks are slow (it scans), and the limits say so instead of degrading DNS (search threads run at background priority).

## ADR-081 — mDNS device naming: passive, A records of `<name>.local` (Accepted)
**Context:** T8.3 (M8 "mDNS client naming"; API-010 lists mDNS as a naming source). Many devices announce their host name over mDNS (RFC 6762) whether or not anyone asks.

**Decision:**
- `[clients] mdns` (off by default): join 224.0.0.251 on the mDNS port (5353, address and port reuse) and read A records owned by a two-label `<name>.local` in the answer and additional sections of responses others send. Never send queries or responses (no probing, no load on the network). IPv4 only, like the DHCP and router names.
- The latest name per address is kept in memory (4096 at most, the oldest tenth dropped when full) and published every 5 s; device names fall back to configured clients, DHCP leases, router leases, then mDNS.
- Service instance names (`Living Room._airplay._tcp.local`), link-local and unspecified addresses are ignored.
- Not done: asking (`QU` queries to fill the gaps), IPv6 (AAAA owners would need the neighbor table to match clients), persisting across restarts, showing the names in the leases API.

**Consequences:**
- Devices get readable names without a router integration or DHCP, on networks where Wayline can hear multicast.

## ADR-080 — Router integrations: read-only polling of UniFi and OPNsense (Accepted)
**Context:** T8.2 (M8 "router integrations"; API-010 lists DHCP leases as a naming source). Most homes run DHCP on the router, so Wayline's own DHCP (T7.19) doesn't see those leases.

**Decision:**
- `[[router]]` entries are polled read-only (`interval_secs`, 300; 15 s after a failure). UniFi: `stat/sta` (connected clients) with an API key (`X-API-KEY`), or a local user's login (UniFi OS `/api/auth/login` and `/proxy/network/...`, falling back to the classic `/api/login`); the UniFi alias wins over the host name. OPNsense: the lease search of Dnsmasq, then Kea, then ISC, with the API key and secret (basic auth).
- The result replaces that router's part of a lease view next to the DHCP server's; device names fall back to configured clients, then DHCP leases, then router leases. `GET /api/v1/dhcp/leases` lists both with a `source`.
- Self-signed consoles: `tls_ca` (the console's certificate), or `tls_insecure_skip_verify` with a configuration warning. Secrets come from files.
- Not done: OPNsense static mappings without a lease, pfSense, OpenWrt. (UniFi's offline known clients: ADR-166.)

**Consequences:**
- Device names appear on networks where the router runs DHCP, with no change on the router beyond a read-only account or key.

## ADR-079 — DNSCrypt with RustCrypto's crypto_box; stamps map to existing transports (Accepted)
**Context:** T7.24 (UPS-003; `04` §2). DNSCrypt v2 needs X25519 and libsodium's box constructions; `02` §7 lists no crate for them. Stamps may name DNSCrypt, DoH, DoT, or DoQ servers.

**Decision:**
- New dependency `crypto_box` 0.9 (RustCrypto; its SalsaBox and ChaChaBox are libsodium's `crypto_box` and `crypto_box_curve25519xchacha20poly1305`, on the `curve25519-dalek` already in the tree) and `ed25519-dalek` (already in the tree) for certificates. The IETF XChaCha20-Poly1305 AEAD is a different construction and wouldn't interoperate. The detached API is used and the tag written first (libsodium's `_easy` layout); verified live against five providers' servers.
- One X25519 key per upstream for its lifetime (like dnscrypt-proxy's default); a fresh random nonce per query; ISO 7816-4 padding to 64 bytes, at least 256 over UDP; TCP when the answer is truncated.
- Certificates: TXT records of the provider name fetched in clear, each checked with the stamp's Ed25519 key (`verify_strict`) and its validity dates; the newest construction, then the highest serial, wins; refreshed after an hour or at expiry.
- DoH/DoT/DoQ stamps become those transports (host name as the TLS name, an address in the stamp pinned); the stamp's certificate hashes aren't enforced yet.
- Not supported: anonymized DNSCrypt relays, DNSCrypt stamps' `props` flags (DNSSEC, no-log, no-filter are informational).

**Consequences:**
- Users of dnscrypt-proxy's server list can paste stamps directly.
- About 100 KiB more in the binary.

## ADR-078 — DHCPv4: authoritative, broadcast replies, leases name devices (Superseded)
**Superseded by:** ADR-091. The DHCP server was removed on 2026-10-06; this record stays for history.
**Context:** T7.19 (OPS-008; `08` §7). The spec lists the options, static leases, and a lease file, but not the server's stance toward clients asking for foreign addresses, how replies reach clients without an address, or how leases "feed client naming".

**Decision:**
- A module of the binary (`crates/wayline/src/dhcp.rs`), its own task and socket (socket2: `SO_BROADCAST`, `SO_REUSEADDR`, optional `SO_BINDTODEVICE`), never on the DNS path.
- Authoritative for its subnet (like `dhcp-authoritative` in dnsmasq): REQUEST for an address this client may not have (someone else's, outside the pool, another subnet) gets NAK; INIT-REBOOT for a free pool address is granted. Offers are held 60 s; DECLINEd addresses are skipped for 10 minutes; no ping-before-offer.
- Replies (RFC 2131 §4.1): to `giaddr:67` via a relay, to `ciaddr:68` when the client has an address, else broadcast to `255.255.255.255:68` (no raw-socket unicast to an unconfigured client: broadcast is allowed and needs no extra capability).
- Options 1, 3, 6 (default: the server's address), 15, 28, 42, 51, 54, 58, 59, 119 (RFC 3397, uncompressed; split per RFC 3396 when long).
- Leases persist to `<data_dir>/dhcp-leases.json` after every change; the live view (address → lease) is published on the pipeline, so device names fall back to the lease host name (a configured client name wins), and `GET /api/v1/dhcp/leases` reads it.
- In a cluster, one node runs it (documented); other nodes don't see its leases yet.

**Consequences:**
- A Pi can replace the router's DHCP; unnamed devices get readable names immediately.
- Without failover, a second DHCP node needs split pools (not supported in config yet).

## ADR-077 — dnstap: a sampled copy of the wire messages, off by default (Accepted)
**Context:** T7.18 (OBS-007; `06` §5). dnstap needs the query and response messages, which query events don't carry (`02` §3: no allocation on the hot path).

**Decision:**
- The tap is a `OnceLock` on the pipeline set at startup: with dnstap off, the query path pays one atomic load. With it on, one query in `sample_every` (a relaxed counter) is copied, both messages, into a bounded channel with `try_send`; full means dropped and counted. Measured with bench-smoke: no change with it off (within WSL run-to-run noise).
- The writer thread speaks bidirectional Frame Streams (READY, ACCEPT, START; STOP at the end) to a Unix socket or TCP reader, reconnects with backoff (1 s to 30 s), and writes `CLIENT_QUERY` and `CLIENT_RESPONSE` (address, family, transport including DoT/DoH/DoQ, times, messages; identity = node name, version = Wayline version). Protobuf is encoded by hand: the schema is small and fixed.
- Deferred: `FORWARDER_QUERY`/`FORWARDER_RESPONSE` (they'd need a tap in the upstream exchange), and the client's port (not on the event path).

**Consequences:**
- At `sample_every = 1` every query costs two small allocations and a channel send; the docs say to sample on busy resolvers.

## ADR-076 — OTLP over HTTP with JSON, metrics converted from our exposition (Accepted)
**Context:** T7.17 (OBS-006; `06` §5). The spec asks for "the same metric set via OTLP/HTTP" and optional QueryEvent logs, without an encoding or a mapping.

**Decision:**
- OTLP/HTTP with the JSON encoding (the protobuf JSON mapping: 64-bit integers as strings). No OpenTelemetry SDK and no generated protobuf types: the binary stays small, and every OTLP/HTTP receiver accepts JSON.
- Metrics are converted from our own Prometheus exposition every `interval_secs`: counters → cumulative monotonic sums (start time = process start), gauges → gauges, histograms → explicit-bucket histograms (per-bucket counts from the cumulative ones). Names and labels are kept as in `/metrics`, so dashboards and docs apply to both.
- Query events as logs are an event-sink format (`otlp_logs`, ADR-072): batching, buffering, and retries are the sink's. Body: a one-line summary; attributes use OpenTelemetry DNS-style keys where they exist (`dns.question.name`, `client.address`), `wayline.*` otherwise.
- No OTLP/gRPC.

**Consequences:**
- Collectors that convert back to Prometheus see `_total` already in counter names (most keep it as is).
- A counter reset (restart) shows as a new start time, as OTLP expects.

## ADR-075 — Proxies, socket plugins, pins, and client certificates (Accepted)
**Context:** T7.16 (UPS-010, UPS-011; `04` §2, §6). The spec names the features but not where a proxied hostname is resolved, how an `exec://` plugin learns its socket, how plugins restart, or how pins interact with `tls_insecure_skip_verify`.

**Decision:**
- Proxies (SOCKS5 with RFC 1929 credentials, HTTP CONNECT) carry `tcp://`, `tls://`, and `https://` upstreams; others are a configuration error. A hostname URL goes to the proxy by name (SOCKS5 ATYP 3, `CONNECT host:port`), so no bootstrap is needed and no lookup leaks (Tor). Proxy addresses are IP literals (or `localhost`). UDP through SOCKS5 (UDP ASSOCIATE) stays P2.
- Socket plugins speak RFC 7766 framing over a Unix socket, on the same pipelined connection pool as TCP upstreams. `exec://` plugins get `WAYLINE_PLUGIN_SOCKET` (`<data_dir>/plugins/<upstream>.sock`) and `WAYLINE_UPSTREAM` in their environment, `args` as arguments, stdin closed, stdout and stderr logged per line; they restart with backoff (1 s doubling to 60 s, reset after a minute up) and are killed when their upstream is dropped (each reload rebuilds upstreams, so a reload restarts plugins).
- Pins are base64 SHA-256 of the leaf's `SubjectPublicKeyInfo`, checked after the normal WebPKI verification; with `tls_insecure_skip_verify` only the pin is checked. `tls_ca` adds roots for one upstream; `tls_client_cert`/`tls_client_key` (PEM) enable mTLS. Files are read at load and reload.
- Deferred: DoH GET, the WASM upstream ABI (P2).

**Consequences:**
- Tor users point an encrypted upstream at the Tor SOCKS port with a hostname URL and nothing else.
- A plugin that needs state across reloads must keep it itself (it's restarted on configuration changes).
**Amended by ADR-180:** plugin upstreams (`exec://`, `unix://`) are defined in the config file; the API and the UI refuse them, and entries made through the API before are left out.

## ADR-074 — Our own iterative resolver, conservative defaults (Accepted)
**Context:** T7.15 (DNS-012, UPS-012; `03` §6). `02` §2 allows building on `hickory-recursor`. The spec fixes the limits (16 CNAME hops, 32 referrals) and asks for QNAME minimization, 0x20 (configurable), SRTT server selection, glue in bailiwick, and RFC 8198, but not the defaults, the timeouts, or how the resolver meets the per-query budget.

**Decision:**
- `wayline-recursor` is our own iterative resolver on `wayline-proto` (no new dependencies): exact control over minimization, bailiwick rules, and limits, and nothing added to the image beyond its code.
- It's a transport of `wayline-upstream` (`recursive://`), so groups, hedging, health, the answer cache, and DNSSEC validation (which then fetches DNSKEY and DS through it) work unchanged. Its attempt timeout is at least 3 s (not the 1 s cap of forwarders); the query's overall budget (2 s) still bounds a client's wait, and zone cuts learned meanwhile stay cached, so a retry continues from there.
- Defaults: QNAME minimization on, relaxed (RFC 9156 §2.3: the full name after NXDOMAIN or failure on a minimized query; at most 10 minimized steps); 0x20 off (a few authoritative servers don't echo case; when on, such servers are remembered and asked plainly); IPv6 off (many home networks lack an IPv6 route); root hints built in, no priming query.
- Bailiwick: answers only for names under the zone being asked; glue only for server names under the referring zone; upward or sideways referrals are lame. A server name inside its own zone without glue is skipped.
- Caches: zone cuts with addresses and server-name addresses (20,000 entries each, TTLs clamped to 30 s..1 day), server SRTT (EWMA). Final answers are cached by the answer cache only.
- Limits: 16 CNAME/DNAME hops, 32 referrals per lookup, 4 nested lookups for server names, 96 queries per client question, 4 servers tried per question, 1.2 s per server at most.
- RFC 8198 (aggressive NSEC) is deferred: it needs validated NSEC records kept below the validator.

**Consequences:**
- The common "Pi-hole + unbound" setup becomes one upstream; imports from Technitium without forwarders use it directly.
- A cold resolution in a zone with slow or broken servers can exceed the 2 s budget the first time (the client gets SERVFAIL or a stale answer; the next query succeeds from the learned cuts).

## ADR-073 — DGA scoring and NXDOMAIN storms: fixed formulas, shipped bigrams, absolute storm bar (Accepted)
**Context:** T7.14 (OBS-009; `06` §7). The spec names the signals (entropy, consonant runs, bigram log-likelihood) and the storm rule shape ("> X/min and > Y%") but not the weights, thresholds, the bigram source, or how findings are grouped.

**Decision:**
- The bigram table is 27 × 27 signed bytes (`presets/bigrams.bin`, `round(4 × log2 P(next | previous))` with start and end symbols) built from the public-domain dwyl/english-words list, embedded in the binary.
- The score of a registrable domain's own label (8 to 63 characters, not `xn--`) is `0.7 × max(bigram, mix) + 0.2 × consonants + 0.1 × entropy`, each clamped to 0..1: bigram = (mean bits per letter pair − 6) / 2; mix = (letter/digit switches − 2) / 4; consonants = (longest run − 5) / 3; entropy = (normalized entropy − 0.85) / 0.15. Calibrated on ~200 real service domains (none reach 0.2) and random-letter and hex labels (0.8 to 1.0). Logs come from tables, so the score is identical on every architecture.
- Only first-seen domains of devices past their learning period are scored for findings; a `dga` finding needs at least 2 at or above the sensitivity's threshold (0.75, 0.6, 0.5) in one hour, and is one finding per device-hour with samples.
- An NXDOMAIN storm is absolute (no baseline): at least `nxdomain_per_minute` (30) NXDOMAIN answers and `nxdomain_percent` (50 %) of the device's queries in a calendar minute; once per device per hour.
- The first-seen feed starts after a device's first day (its initial learning would flood it) and keeps the last 2000 entries, persisted with the engine.
- List overlap is counted at compile time (pairs of lists per shared name); `hits` are this node's counts since start, not 24 h / 7 d windows from the query log.

**Consequences:**
- Dictionary-word DGAs and short generated labels aren't caught; some vendor IDs may score high (the UI shows the score, not a verdict).
- A restart resets list hits; overlap is exact for the active snapshot.

## ADR-072 — Event sinks: one bounded buffer per sink, API-shaped JSON, no disk spill (Accepted)
**Amended by:** ADR-088. Syslog over TLS and a capped disk spill for webhook sinks were added later.
**Context:** T7.13 (OBS-010; `06` §5). The spec asks for JSON-lines, syslog, and webhook sinks "with retry and a disk spill cap", but not the event format, how a slow sink is kept off the query path, or how retries are bounded.

**Decision:**
- An event is the API's query row (`QueryRow`: the same fields and names as `GET /api/v1/queries`, names resolved when the event is written, the query log's privacy level applied), so a sink's output and the API's agree.
- The aggregator thread formats each event once and offers it to every sink with `try_send` on a bounded channel (`max_buffer`); each sink writes from its own thread. A full buffer drops the event, counted and logged once a minute. DNS and the query log never wait for a sink.
- The webhook posts batches (`batch` events or `flush_secs`), retries a failed batch twice (1 s, 2 s), then drops it. Events buffer in memory only; the "disk spill cap" isn't implemented: the query log already keeps every event on disk.
- Syslog is RFC 5424 over UDP or TCP (RFC 6587 octet counting); TLS isn't implemented yet. Severity is *notice* for blocks and *informational* otherwise.
- Sinks are started once at startup (like the query log's writer); a reload doesn't change them.

**Consequences:**
- A collector outage loses events beyond the buffer; the query log, which sinks don't replace, still has them.
- Syslog over TLS needs a forwarder (rsyslog, Vector) until it's added.

## ADR-071 — MCP over OAuth: JWT access tokens from the OIDC provider, for existing users only (Accepted)
**Context:** T7.4 (AGT-008, P1). MCP clients sign in with OAuth 2.1: the server publishes RFC 9728 metadata naming an authorization server, and accepts that server's access tokens. The spec says to use the configured OIDC provider but not how tokens become principals, or which tokens are accepted.

**Decision:**
- One provider is the authorization server for MCP (`[auth.oidc] mcp_provider`). Wayline is only a resource server: client registration, consent screens, and refresh are the provider's.
- Accepted tokens are JWTs signed with the provider's published keys (asymmetric algorithms only), with its issuer, the audience `mcp_audience` (default `<public_url>/mcp`), and a current expiry (60 s leeway). There's no introspection, so opaque tokens are refused.
- The token's `sub` must match a user who has signed in to the web UI with that provider (ADR-034). An unknown subject is refused rather than creating an account, because access tokens rarely carry the group claims that decide roles.
- The principal is an agent of that user: the Wayline scopes in `scope` or `scp` (or the read-only default when there are none), never above the user's stored role; audited as `agent:oauth:<azp> (owner: <user>)`. Rate limits, the kill switch, plans, and approvals apply as for agent tokens.
- An unauthenticated or refused `/mcp` request gets `WWW-Authenticate: Bearer resource_metadata="…"` (and `error="invalid_token"` when a token was sent).

**Consequences:**
- Assistants connect with SSO and the user's consent, and no long-lived token is stored in the assistant.
- Each request verifies a signature (keys cached with discovery, refreshed on rotation); no per-token cache is kept.
- Providers that only issue opaque access tokens need a token per agent instead, until introspection is added.
