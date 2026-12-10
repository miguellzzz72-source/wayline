# 04 — Upstreams

## 1. Model
```toml
[[upstream]]
name = "cf-dot"
url  = "tls://1.1.1.1:853"            # scheme picks the protocol
tls_server_name = "cloudflare-dns.com"
weight = 1

[[upstream]]
name = "quad9-doh"
url  = "https://dns.quad9.net/dns-query"
bootstrap = ["9.9.9.9", "149.112.112.112"]   # UPS-009
http_version = "auto"                         # 2 | 3 | auto (try h3 via Alt-Svc, fall back to h2)

[[upstream]]
name = "home-ad"
url  = "udp://192.168.1.10:53"

[[upstream]]
name = "root"
url  = "recursive://"                         # UPS-012

[[upstream_group]]
name = "default"
members = ["cf-dot", "quad9-doh"]
strategy = "fastest"                          # failover | round_robin | weighted | fastest | parallel
parallel_fanout = 2                           # only for strategy=parallel
backup = ["isp-dns"]                          # UPS-013: asked only while no member's breaker is closed

[[route]]                                     # UPS-007 / DNS-017
match_suffix = ["corp.example.com", "168.192.in-addr.arpa"]
upstream_group = "ad-only"
dnssec_nta = true                             # local zones are usually unsigned

[[upstream]]                                  # DNS-022: a stub zone (BIND static-stub)
name = "lab-stub"
url  = "recursive://"
[upstream.recursive]
stub_zone = "lab.example"                     # starts at these servers, follows their delegations
stub_servers = ["10.0.0.53", "10.0.0.54"]
```

## 2. URL schemes (UPS-001..003, UPS-010, UPS-011)
| Scheme | Protocol | Notes |
|---|---|---|
| `udp://host[:53]` | UDP, TCP fallback on TC | Random source port and ID; 0x20 optional |
| `tcp://host[:53]` | TCP, pipelined | Connection pool |
| `tls://host[:853]` | DoT | Pooled, pipelined; session resumption; optional SPKI pin |
| `https://host/path` | DoH (h2; h3 with `http_version`) | POST by default; GET for cacheability via an option; custom headers |
| `h3://host/path` | DoH over HTTP/3 only | |
| `quic://host[:853]` | DoQ | 0-RTT disabled by default (replay risk) |
| `sdns://...` | DNSCrypt v2 / DoH stamp | Stamp parsing covers DNSCrypt, DoH, and DoT stamps (P1) |
| `recursive://` | Built-in recursor | |
| `unix:///run/x.sock`, `exec://...` | Custom plugin upstream | §6 |
| any + `proxy = "socks5://127.0.0.1:9050"` | Via proxy | TCP-based protocols only; UDP via SOCKS5 UDP ASSOCIATE (P2) |

Common options per upstream: `timeout_ms`, `tls_server_name`, `tls_ca`, `tls_client_cert`/`tls_client_key` (mTLS), `tls_insecure_skip_verify` (with a loud warning), `spki_pins`, `headers` (DoH), `ecs = "strip"|"pass"|"<cidr>"`, `edns_payload`, `pool_size`, `idle_timeout`, `weight`, `labels`, `loop_tag` (§7).

## 3. Preset catalog (UPS-004)
- Ship `presets/upstreams.toml` as data. It must include **all Pi-hole UI presets**: Google, OpenDNS, Level3, Comodo, Quad9 (filtered, unfiltered, filtered+ECS), Cloudflare (incl. DNSSEC), each with v4 and v6 addresses. It must also include the major encrypted resolvers Technitium users commonly pick: Cloudflare (+family/security), Google, Quad9, AdGuard (default/family/unfiltered), NextDNS (templated with profile ID), Mullvad, and ControlD (templated), with DoT, DoH, and DoQ URLs where offered.
- In the UI, a preset is one click and expands into explicit upstream entries (so config stays explicit).

## 4. Strategies (UPS-005)
| Strategy | Behavior |
|---|---|
| `failover` | Ordered; use the first healthy upstream; on error/timeout within a query, try the next one. A member that has not answered within its hedge delay (about 3 × its usual response time + 10 ms, at least 20 ms, at most its attempt timeout; 100 ms until it has been measured) is hedged, as with every strategy: the next member is asked as well and the first good answer wins (ADR-013). |
| `round_robin` | Rotate over healthy members. |
| `weighted` | Smooth weighted round robin. |
| `fastest` | Pick the lowest EWMA latency (α=0.2) among healthy members; with probability ε=5%, probe another member to keep stats fresh. |
| `parallel` | Send to the best `parallel_fanout` members at once; the first valid (NOERROR/NXDOMAIN, passes DNSSEC if enabled) response wins; cancel the others. This is Technitium's "concurrency". |

Retry budget: total query budget 2 s; per-attempt timeout = min(upstream.timeout_ms, adaptive 3 × EWMA + 50 ms, 1000 ms), except the attempt on the last member with a closed breaker, and with `parallel` on each member with a closed breaker among the first `parallel_fanout` (they start together, so none has another to hand over to), which may use the rest of the budget (ADR-165); a probe or last resort (breaker open or half-open) never does. A `recursive://` member's attempt is not cut at the adaptive timeout either: it may use `max(timeout_ms, 3 s)`, bounded by what is left of the query's budget (DNS-012). Any answer other than NOERROR or NXDOMAIN (SERVFAIL, REFUSED, FORMERR, ...) from an upstream counts as a failure and starts the next attempt at once; it is kept as the fallback answer if no member does better. This retry is not configurable, and neither is hedging: no setting turns either off.

### Backup upstreams (UPS-013, ADR-264)
`backup` on a group lists upstreams that are in a query's attempt order only while **no regular member of the group has a closed circuit breaker** (a half-open breaker counts as benched). No backup gets a name while a regular member's breaker is closed (decided when the query starts: the attempt order is built once, so a hedge or a probe up to the query's budget later can still reach a backup after a member's breaker has closed meanwhile): not as a hedge behind a slow member, not as the next attempt after a SERVFAIL or a timeout, not for a second opinion (OBS-019), not for the DNSSEC retry at another member (ADR-201), and a `parallel` group never races one. While a member is closed, the backups are not even asked for admission, so no query moves a benched backup's breaker (its own active check still takes the half-open probe and can close it, as for any upstream).

When every member is benched the attempt order is the backups in their listed order, after any member that is half-open and takes its probe; the strategy applies to the members only. When every member and every backup is benched they are all asked at once, as for a group without backups (§5), so a benched backup is still asked then. The DNSSEC retry's left-out member counts by its own breaker. A backup is checked like any upstream (§5), so its checks send `. NS` (or a stub zone's SOA) and no client name. Rules: a backup is an upstream that exists, listed once, not a member of the same group, not `node_only` in a shared group, and not `ecs = "client"`; one upstream may be a backup of several groups and a member of others. Observability: `wayline_upstream_group_on_backup{group}`, `wayline_upstream_group_backup_answers_total{group}` and the health reason `group_on_backup` (degraded; severe only when the backups are benched too). What benches a member is §5's, whatever the group has: three timeouts or transport failures in a row (counted as ADR-232 counts them), or the rate rule over the rolling window; an error-code answer (ADR-266) and a recursive member's lookup that fails after a reply (ADR-265) count only toward the rate, so a member that answers with error codes keeps its breaker closed, and the backups out, until more than half of its last 50 attempts (at least 10 recorded) are errors.

## 5. Health and circuit breaking (UPS-006)
- **Passive:** a rolling window of the last 50 outcomes. If the error rate exceeds 50% with ≥ 10 samples, the breaker goes **open** for 10 s (exponential backoff up to 5 min), then **half-open** (1 probe: an active check's, see below). Three failures in a row open it too. What counts as a failure in a row is evidence that the upstream is down, not the number of attempts that ended (ADR-232): a timeout during which the upstream answered something else (NOERROR, NXDOMAIN, or an error code of its own such as SERVFAIL, REFUSED or FORMERR; a check's too) is explained by the name asked and doesn't count, and failures whose attempts ran at the same time count once. Both still go into the window as errors, so the rate rule is unchanged, and an upstream that times out on up to half of what it is asked and answers the rest is not benched. Each opening from closed is counted by cause (`wayline_upstream_breaker_opens_total{cause}`: `consecutive` or `rate`) and logged once, with the upstream and the backoff.
- **An error code from the upstream is an answer, not an outage, and so is a recursive upstream's lookup that fails after something replied:** a forwarder's SERVFAIL or REFUSED, and since ADR-266 its FORMERR, NOTIMP and any other code that is not NOERROR or NXDOMAIN (`Outcome::OtherRcode`, `other_rcode`), and a `recursive://` upstream's lookup that fails after at least one server replied during it (the servers for a name replied without one of them answering usefully: an error code, a referral that points back up, an empty answer that isn't authoritative; the servers of the name's zone don't reply after the root and its parent did (a lookup that began at a cached zone cut, which reserves up to 250 ms at the end of its time for it, asks the cut's parent once for the zone when nothing has replied by the end of the lookup); a delegation has no server address; a loop or an over-long chain; the lookup's own time, the attempt's, ran out after a reply; ADR-265), are errors in the window and trigger the next attempt (§4), but they don't count toward the three in a row (an answer ends the streak), and their latency is the measured one, not the attempt's timeout. A recursive upstream counts as down only when nothing replied at all during the lookup. A client retrying one broken domain can't bench a healthy upstream, forwarder or recursive, but an upstream that SERVFAILs, REFUSEs or FORMERRs more than half of everything still opens (review 03-04, ADR-266). A recursive upstream in whose lookup nothing replied (timeouts, no route to the root and none to anything below it, a parent that is silent too or too slow to answer in the time left, or in the reserved tenth of the lookup's time, at most 250 ms, when its time ran out first) still counts a failure toward the three, as a forwarder's timeout does.
- **Active:** every 30 s, query `. NS` for upstreams not used in the last 30 s (a check's own outcome counts as use, so an idle upstream is asked about once a minute); a stub-zone upstream (DNS-022) instead asks its servers the zone's SOA and counts a reply as up unless it is SERVFAIL (REFUSED counts: authoritative servers refuse `. NS`, and some host only zones below the stub apex; SERVFAIL means the server is failing for its own zone). (A configurable `health_check_name` is not implemented.) The draft-upstream check (`POST /checks/upstream`) asks the same question and applies the same rule. Once an open breaker's backoff has run out, the next active check is its half-open probe, so an upstream no query reaches is closed again when it answers (ADR-198). The check loop looks at upstreams whose breaker isn't closed every 250 ms, used or not (ADR-232): the check is then the probe, its outcome alone settles the breaker, and no query is admitted to that upstream as the probe for 3 s after the backoff ran out (it is still tried as a last resort). With no loop looking after an upstream, its first query is the probe, as before; so it is for an upstream whose last check was answered with a refusal (REFUSED, FORMERR or SERVFAIL: it is up and fails the question), until a check gets no answer or it closes.
- If all members are unhealthy, still ask them all at once, the least-recently-failed first (never return SERVFAIL without at least one attempt), then serve stale. With backups (UPS-013) the backups come first, in order; when they are benched too, all are asked at once.
- Exported per upstream: state, EWMA, p50/p95/p99 (HDR), request/err/timeout counters, pool size, TLS handshake count, and h2/h3 stream counts.

## 6. Custom upstream plugins (UPS-011)
Three levels, from simplest to most powerful:
1. **Parameterized endpoints** (§2 options): covers custom DoH paths, headers (e.g., an auth token), mTLS, SNI override, and pinning.
2. **Socket plugin (P1):** `unix:///path.sock` or `exec://...`. Wayline speaks **plain DNS wire format over a stream** (2-byte length prefix, RFC 7766 framing) on a Unix socket. With `exec://`, Wayline spawns and supervises the plugin process (restart with backoff, stdout/stderr to logs). Any language can implement an upstream (e.g., Tailscale MagicDNS bridge, Consul, a custom DoH-with-OAuth provider) without linking into Wayline. Plugins can't crash the resolver.
3. **WASM upstream (P2):** a component-model WASM module (`wasmtime`, feature-gated) implementing `resolve(query: list<u8>) -> result<list<u8>, error>` with host-provided, capability-scoped networking. Opt-in feature so the default binary stays small.

The `Upstream` trait in code:
```rust
#[async_trait]
pub trait Upstream: Send + Sync {
    fn id(&self) -> UpstreamId;
    fn protocol(&self) -> Protocol;
    async fn exchange(&self, query: &[u8], budget: Duration) -> Result<Bytes, UpstreamError>;
    fn health(&self) -> HealthSnapshot;
}
```

## 7. Bootstrap and loops (UPS-009)
- Hostname upstreams resolve through `bootstrap` IPs (per upstream or global; default: the system resolver from `/etc/resolv.conf`, **excluding** our own listen addresses). Results are cached and re-resolved at TTL.
- Loop detection: tag outbound queries with an EDNS option (local-use code 65429) carrying the node ID. Drop and alert on receipt of our own tag.
- Per upstream, `loop_tag = false` (default `true`) leaves the option out of every query forwarded to that upstream and to its own `bootstrap` servers, for resolvers that drop queries carrying an option they don't know; the shared system bootstrap keeps it, and self-probes still never carry it (OBS-020). It hides a loop through that upstream rather than fixing it. So it is refused toward this node as far as the configuration tells: a loopback or unspecified address, `localhost` or a name under it, or a `[[listen]]` address on any port, in the URL or `bootstrap`. It is also refused on `recursive://`, which never sends the option. It is not checked against a DNS stamp's address, this node's `[api]`, `[metrics]` or `[cluster]` addresses, or in the draft check (`POST /checks/upstream`). A node that can't read a shared version carrying the key refuses it and stops converging, so every node is upgraded before the key is set (`docs/running.md`, "Setting `loop_tag` in a cluster"; ADR-192).

## 9. Answer quality and second opinions (OBS-019, ADR-108)
- **Always:** after an upstream answers (the asynchronous path only), its first OPT EDE code is counted per (upstream, code) (at most 2,048 pairs) and, when validating, the DNSSEC verdict per upstream (atomic counters, 256 upstream IDs).
- **Second opinions** (`[upstream_check] sample_every`, 0 = off by default): one forwarded answer in N (an atomic counter) spawns a task that asks the `reference` group (or another member of the answering group; none for single-member groups) the same `Question`, at most 8 at once (more are skipped). Answers are reduced to (RCODE, A/AAAA set) and compared: `filtered` when exactly one side has real addresses (none, or only unspecified/loopback, is a sinkhole); else `different_rcode`; else `different_addresses` when both have addresses and none in common; else `same`; `unanswered` when the second upstream fails. Disagreements keep both answers (names per the privacy level), newest first, at most `keep`.
- `GET /api/v1/analytics/upstream-checks` (federated, `Read::UpstreamChecks`), MCP `upstream_checks`, the Upstreams page's Answer quality card, `wayline_upstream_dnssec_total`, `wayline_upstream_ede_total`, `wayline_upstream_check_total`.
