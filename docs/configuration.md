# Configuration

Wayline reads one TOML file, `wayline.toml`, plus optional overrides. Every key is optional: anything you leave out uses a built-in default. A fully commented example lives in [`examples/wayline.toml`](examples/wayline.toml).

## Validate before you deploy
```sh
wayline config check wayline.toml               # "config OK" or a list of errors
wayline config check wayline.toml node.toml     # later files override earlier ones
wayline config check wayline.toml --print       # show the effective config (defaults + files + env)
wayline config check wayline.toml --no-env      # ignore WAYLINE_* variables
```
Every problem is reported with the exact key path, and all problems are reported at once:
```
error: cache.bogus: unknown field `bogus`, expected one of `max_bytes`, `max_entries`, ...
error: upstream[1].url: unsupported scheme `ftp://` (expected one of: udp, tcp, tls, https, ...)
error: upstream_group[0].members[1]: unknown upstream `ghost`
```
Unknown keys are always errors, so typos never get silently ignored. Values containing control characters (newlines, tabs, ...) are rejected.

## Editor completion
```sh
wayline config schema > wayline.schema.json
```
Point your editor's TOML language server at the schema (e.g. with Taplo/Even Better TOML: `#:schema ./wayline.schema.json` as the first line of the file).

## Precedence
From lowest to highest:
1. Built-in defaults
2. Config files, in the order given (tables merge key by key; **arrays such as `[[listen]]` replace** the earlier value entirely)
3. Environment variables `WAYLINE_<SECTION>_<KEY>`
4. Command-line flags

## Environment variables
Any scalar key can be set from the environment. Upper-case the path and join it with `_`:

| Variable | Sets |
|---|---|
| `WAYLINE_ROLE=resolver` | `node.role` (keys in `[node]` may skip the `NODE_` part) |
| `WAYLINE_CLUSTER_SITE=home-pi` | `cluster.site` |
| `WAYLINE_CACHE_MAX_TTL=3600` | `cache.max_ttl` |
| `WAYLINE_CACHE_MAX_BYTES=64MiB` | `cache.max_bytes` |
| `WAYLINE_TELEMETRY_MODE=ship` | `telemetry.mode` |
| `WAYLINE_TELEMETRY_QLOG_RETENTION_DAYS=7` | `telemetry.qlog.retention_days` |

- Values are converted to the key's type. Booleans accept `true/false/1/0/yes/no/on/off`. Lists accept a TOML array (`["a","b"]`) or comma-separated text (`a,b`).
- Arrays of tables (`[[listen]]`, `[[upstream]]`, ...) can't be set from the environment. Use a file.
- An empty `WAYLINE_CLUSTER_SITE` (or one of spaces) counts as unset: the node keeps `[cluster] site` from its files, warns at start, and reports the health reason `site_empty` and `wayline_cluster_site_empty 1`. A Kubernetes `valueFrom` on a label the node doesn't have gives such a value.
- An invalid value is an error that names the variable: `cache.max_ttl (from WAYLINE_CACHE_MAX_TTL): expected an integer, got "soon"`.
- Unknown `WAYLINE_*` variables are logged as warnings and ignored. This is deliberate: Kubernetes injects `WAYLINE_PORT`, `WAYLINE_SERVICE_HOST`, and similar variables for any Service named `wayline`.
- `WAYLINE_CONFIG`, `WAYLINE_NODE_CONFIG`, `WAYLINE_LOG`, and `WAYLINE_LOG_FORMAT` are reserved for the binary itself, as are `WAYLINE_BOOTSTRAP_ADMIN_USER`, `WAYLINE_BOOTSTRAP_ADMIN_PASSWORD`, and `WAYLINE_BOOTSTRAP_ADMIN_PASSWORD_HASH` (the first admin from a secret; see `docs/running/users-and-sign-in.md`).

## Sizes
Byte sizes accept an integer number of bytes or a string with a unit: `"32MiB"`, `"2 GiB"`, `"500MB"`. Binary units (KiB, MiB, GiB, TiB) are powers of 1024; decimal units (KB, MB, GB, TB) are powers of 1000.

## Sections
| Section | Purpose | Reference |
|---|---|---|
| `[node]` | role (`all`/`resolver`/`controller`), name, worker threads, data directory, `drain_delay_secs`, `maintenance_default_secs` (how long maintenance lasts when a request doesn't say; maintenance itself is node state, started from the Cluster page, `wayline ctl maintenance`, or the API), `post_quantum_key_exchange` (default `true`; `false` takes the hybrid post-quantum key-exchange group out of every TLS and QUIC handshake of this node, see [Running](running.md#encrypted-dns-for-your-devices-dot-doh-and-doq); node-local, a change takes a restart) | `spec/02`, OPS-010, DNS-002, UPS-001 |
| `[cluster]` | cluster name, site label, primary eligibility | `spec/12` |
| `[cluster.rollout]` | staged rollouts: `canaries` (node IDs, `site:<name>`, or `ephemeral`; empty, the default, means changes reach every node at once), `bake_secs` (at least 5; 300), `servfail_pct` (5), `require_traffic`, `max_bake_secs` (3,600), `fail_on_disconnect` (true), `history` (versions kept for pinning; 20); shared across a cluster; also in Settings → Cluster | CLU-013, `docs/running.md` |
| `[[listen]]` | `udp`, `tcp`, `dot`, `doh`, `doh3` (DoH over HTTP/3), and `doq` listeners; optional `interface` (Linux `SO_BINDTODEVICE`, e.g. `"eth0"` or `"tailscale0"`, also editable per node in **Settings → System → Network interfaces**); `tls` cert/key for the encrypted ones (reloaded on change), DoH `path`, `proxy_protocol` (v2) on TCP-based listeners; behind a reverse proxy, `trusted_proxies` and `x_forwarded_for` on `doh` listeners, and `plain_http` on loopback or a `unix:` socket (`unix_mode`, default `0660`) for a proxy on the same host (written only when set, never shared). Default: UDP + TCP on port 53, IPv4 and IPv6 | `spec/03` §1, DNS-001/002/003/020, ADR-194, ADR-236, `docs/running.md` |
| `[[upstream]]` | upstream resolvers; the URL scheme picks the protocol | `spec/04` |
| `[[upstream_group]]` | named sets of upstreams with a strategy (`failover`, `round_robin`, `weighted`, `fastest`, `parallel`). Queries that match no route use the group named `default` | `spec/04` §4 |
| `[[route]]` | conditional forwarding by domain suffix, client group, or query type | `spec/04` §1 |
| `[[record]]` | local records (A, AAAA, CNAME, PTR, TXT, MX, SRV; `*.` wildcards) | `docs/running.md` |
| `[local]` | hosts files to import, automatic PTRs, default TTL for local records | `docs/running.md` |
| `[[list]]` | filter lists: a `url`, a local `path`, or inline `rules`; `kind` (`block`/`allow`), `match` (`subtree`/`exact`), `mode` (`enforce`/`shadow`: counted, never blocks), per-list refresh, size limit, and `stale_after_days` | `docs/running.md` |
| `[[group]]` | client groups: which lists apply, priority, answer filtering, DNS64, `filter_aaaa` (no IPv6 addresses), `device_classes` (kinds of device suggested for the group), `networks`, and `nodes` (`site:<name>`: the sites the group applies at; with no `networks`, the default group of those sites; two sites that reuse one network each get a group for it) | `docs/running.md`, FLT-005, FLT-016, OBS-025 |
| `[[client]]` | known devices: name, how to recognize them (IP, CIDR, MAC, `id:`), groups, `kind` (what it is, over any guess) | `docs/running.md`, OBS-025 |
| `[clients]` | neighbor table on/off and refresh interval; which forwarders' EDNS MAC (`trust_edns_mac_from`) and EDNS Client Subnet (`trust_edns_ecs_from`) to trust; `infrastructure` networks for the masked-client-IP check; `dhcp_push_sources`, the DHCP servers on other hosts whose pushed MAC addresses may identify devices | FLT-006, OPS-003, API-010 |
| `[filter]` | list refresh interval, download concurrency, timeout, retries, size limit; compile threads and memory; `stale_after_days` (when an unchanged URL list counts as stale) | `spec/05` §3.4, OBS-023 |
| `[access]` | networks allowed to query (everyone else is refused) | `spec/08` §6 |
| `[ratelimit]` | per-client query budget, action, exemptions, IPv4/IPv6 grouping | DNS-014 |
| `[exclusions]` | names and devices kept out of the query log, analytics, and exports (still answered and counted in metrics), with an on/off toggle; also in Settings → Query handling | OBS-022 |
| `[identify]` | device identification: `enabled`, `max_clients` (devices one node identifies, 1 to 65,536), `signatures_file` (more signatures in the catalog's shape); shared across a cluster | OBS-025, `docs/running.md` |
| `[kubernetes]` | Kubernetes workloads as devices: `enabled`, `namespaces` (empty: all) and `exclude_namespaces`, `default_group`, `label` (`wayline.io/group`), and `[[kubernetes.map]]` rules (`namespace` glob, optional `kind` and `name`, `group`); shared across a cluster. Only a node in a pod with a service-account token watches; with the Helm chart, set it through the chart's `kubernetes.*` values | FLT-017, `docs/running/kubernetes.md` |
| `[drill]` | Scheduled failover drills: `schedule` (`off` or `monthly`), `nodes` (which nodes drill themselves), `group` or `clients` (neither: everyone), `for_secs` (15–300, default 30), `hour` (default 3) and `tz`, `mode` (`drop` or `refused`); shared across a cluster. The report goes out as the `drill_report` alert | CLU-014, `docs/running.md` |
| `[simulate]` | change simulation over the query log: `enabled`, `plans_by_default` (agents' plans simulate even when they don't ask), `max_secs` (1 to 300), `max_rows` (at least 1,000), `default_window` (at most `7d`); shared across a cluster; also in Settings → Query handling | OBS-024, `docs/running.md` |
| `[dns]` | the advertised EDNS UDP size; `nsid` (answer RFC 5001 NSID with this node's name) | DNS-005, DNS-021 |
| `[special]` | localhost, Firefox canary, CHAOS, private reverse lookups | ADR-014 |
| `[cache]` | memory budget, TTL clamps, serve-stale (`stale_answer_client_timeout_ms = 0` answers an expired name at once and refreshes it in the background: status `refreshed`), prefetch; per node | `spec/03` §4, `docs/running.md` |
| `[telemetry]` | telemetry mode, query-log retention and privacy, Prometheus endpoint (`[telemetry.metrics]`, with `exemplars` for OpenMetrics), OTLP export of metrics and traces (`[telemetry.otlp]`: `traces_sample_every`, `traces_slow_ms`), device anomaly detection (`[telemetry.anomaly]`) | `spec/06`, OBS-013, OBS-017 |
| `[upstream_check]` | second opinions: one forwarded question in `sample_every` asked again of another upstream and compared (off by default) | `spec/04` §9, OBS-019 |
| `[probe]` | synthetic probes of every listener and extra targets: interval, timeout, certificate warning days | `spec/06` §9, OBS-020 |
| `[slo]` | service-level objectives: availability and latency targets, the latency threshold, the error budget's window | `spec/06` §8.2, OBS-016 |
| `[api]` | REST API listener (also serves `/metrics` and health probes) | `spec/07`, ADR-028 |
| `[auth]` | session lifetimes, HTTP Basic over plain HTTP, roles that must use two-factor sign-in; `[auth.oidc]` sign-in providers (Keycloak, Authentik, ...) with group-to-role rules and break-glass | `docs/running/users-and-sign-in.md`, ADR-029 |
