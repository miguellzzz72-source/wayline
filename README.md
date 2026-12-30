# Wayline

Wayline is a DNS resolver for Raspberry Pi, Linux hosts and Kubernetes. Its dependency graph links DNS failures to the devices, upstreams and configuration changes involved. DNS keeps answering when the management plane is unavailable.

[Run Wayline](docs/running.md) | [Investigate a failure](#how-an-investigation-works) | [Configuration schema](docs/config-schema.json) | [Releases](https://github.com/miguellzzz72-source/wayline/releases)

## Quick start

```bash
docker run -d --name wayline --restart unless-stopped \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  -p 53:53/udp -p 53:53/tcp -p 8053:8053 -p 9153:9153 \
  -v wayline-data:/var/lib/wayline \
  ghcr.io/miguellzzz72-source/wayline:latest
```

Open `http://localhost:8053`. On first start the UI asks for a one-time setup token:

```bash
docker exec wayline wayline auth setup-token
```

Mount a configuration at `/etc/wayline/wayline.toml` to set upstreams, encrypted listeners, lists, and the query log. The minimal config is in [`docs/running.md`](docs/running.md).

### Check configuration before rollout

With the Wayline binary installed, validate a file offline before deploying it.

```sh
wayline config check wayline.toml
```

The check reports the offending key path for each semantic error. For example, a cache minimum above its maximum points to `cache.min_ttl`. Unix socket addresses always use an absolute Unix path, including when checked from Windows.

## What it does

- [x] **DNS that explains itself.** Every query is attributed to a device, timed per stage, and explained: which list and line blocked it, or which upstream answered.
- [x] **Filtering by device.** Groups, schedules, CNAME inspection, safe search, and one-command imports from Pi-hole and Technitium.
- [x] **Encrypted DNS.** DoT, DoH, DoQ, and DNSSEC validation, for devices and upstreams.
- [x] **One cluster, one plane.** A Pi and Kubernetes pods share signed, versioned configuration; any node's UI manages the whole cluster.
- [x] **Observability like an APM.** A 30-day query log, latency percentiles per upstream and device, anomaly detection, and Prometheus metrics.
- [x] **Change markers with provenance.** Configuration, deploys, restarts, list refreshes, rollouts, and circuit breakers are recorded with their source and actor.
- [x] **Dependency intelligence.** A graph with confidence and validity, blast radius, and evidence-first investigations through `GET /api/v1/investigations`.
- [x] **Agent-ready.** A built-in MCP server, scoped tokens, and plan/apply with human approval.
- [ ] **Investigation UI.** The graph and the report as a first-class page. Next.
- [ ] **External change connectors.** GitHub Actions, Kubernetes workloads, and cloud DNS events. Next.

## Why Wayline?

Pi-hole made network-wide blocking approachable. Technitium made self-hosted DNS complete. Wayline is built for the person who runs a Raspberry Pi *and* Kubernetes and wants to know **why** something broke, not just how many queries were blocked.

Most observability tools tell you that something is wrong. Wayline tells you what changed, who was affected, and which evidence supports the hypothesis. The cause is not invented by a model: it is a deterministic result of events, topology, telemetry, and citations. A language model may phrase the report later; it cannot change the evidence.

## How an investigation works

1. **Observe.** Every DNS question becomes a `QueryEvent`: client, name, decision, upstream, latency, response code.
2. **Record the change.** Configuration, deploys, restarts, list updates, and rollouts become change markers with a source and an actor.
3. **Project the graph.** Nodes and edges carry `declared`, `observed`, or `inferred` provenance and a confidence from 0 to 100.
4. **Walk the blast radius.** From a failing dependency, Wayline finds everything that depends on it, directly and transitively.
5. **Correlate and cite.** Changes before the first failure are scored by time, graph relevance, and severity. A hypothesis without evidence is never emitted.
6. **Report.** What changed, when, affected dependencies, failing devices, supporting evidence, and suggested actions.

```bash
curl -s "http://localhost:8053/api/v1/investigations?from=-6h&subject=upstream:cloudflare" \
  -H "Authorization: Bearer $WAYLINE_TOKEN" | jq
```

```json
{
  "subject": "upstream:cloudflare",
  "hypotheses": [
    {
      "changeId": "annotation:1791072000000:config.applied",
      "changeAtMs": 1791072000000,
      "score": 100,
      "statement": "configuration 312 applied (gitops) (config.applied, at 1791072000000 ms) preceded the first failure by 42 ms.",
      "affected": ["upstream:cloudflare", "service:api", "device:dev-01"],
      "evidence": [
        {
          "id": "change:annotation:1791072000000:config.applied",
          "kind": "change",
          "atMs": 1791072000000,
          "summary": "configuration 312 applied (gitops)",
          "reference": "annotation:1791072000000:config.applied"
        },
        {
          "id": "signal:query:0",
          "kind": "signal",
          "atMs": 1791072042000,
          "summary": "api.example.com SERVFAIL (12 ms)",
          "reference": "query:0"
        }
      ]
    }
  ],
  "report": {
    "whatChanged": [
      {
        "id": "annotation:1791072000000:config.applied",
        "atMs": 1791072000000,
        "kind": "config.applied",
        "summary": "configuration 312 applied (gitops)"
      }
    ],
    "firstFailureMs": 1791072042000,
    "affected": [
      {
        "node": "service:api",
        "distance": 1,
        "path": ["upstream:cloudflare", "service:api"]
      }
    ],
    "failing": [
      {
        "node": "device:dev-01",
        "count": 1,
        "worst": "error",
        "firstMs": 1791072042000,
        "lastMs": 1791072042000,
        "summary": "api.example.com SERVFAIL (12 ms)"
      }
    ],
    "actions": ["Review change `annotation:1791072000000:config.applied`..."]
  }
}
```

The full contract is in [`spec/14-network-dependency-intelligence.md`](spec/14-network-dependency-intelligence.md). The design decision is [`ADR-270`](spec/11-decisions.md).

## Documentation

| | |
| --- | --- |
| **Running Wayline** | [`docs/running.md`](docs/running.md) |
| **Kubernetes and Helm** | [`docs/running/kubernetes.md`](docs/running/kubernetes.md) |
| **Web UI, API, and agents** | [`docs/running/web-ui-api-and-agents.md`](docs/running/web-ui-api-and-agents.md) |
| **Architecture and requirements** | [`spec/00-overview.md`](spec/00-overview.md) |
| **Network dependency intelligence** | [`spec/14-network-dependency-intelligence.md`](spec/14-network-dependency-intelligence.md) |
| **What is left for 1.0** | [`docs/v1-gate.md`](docs/v1-gate.md) |

## Community and support

- [GitHub Issues](https://github.com/miguellzzz72-source/wayline/issues) — bugs, feature requests, and design discussions.
- [Security policy](SECURITY.md) — how to report a vulnerability privately.
- [Contributing](CONTRIBUTING.md) — the spec-driven workflow, tests, and review rules.
- [Brand assets](docs/brand/README.md) — logo, banner, palette, and usage rules.

Watch the repository's releases to get notified of major updates.

## Status

Wayline is pre-1.0 (`0.12.0`). Configuration keys and APIs can still change between minor releases; every release note calls out a breaking change. The investigation API and the dependency graph are new and under active development. The DNS data plane is the stable part: it is covered by the performance gates in [`spec/00-overview.md`](spec/00-overview.md) and the benchmark harness in [`spec/09-testing-and-benchmarks.md`](spec/09-testing-and-benchmarks.md).

<!-- languages:begin -->
**Languages:** web UI in English, Français (93%), Русский (83%) and 简体中文 (84%) · installer in English and 简体中文 · [help translate](https://miguellzzz72-source.github.io/wayline/dev-languages.html)
<!-- languages:end -->

## License

Wayline is licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
