# 14 — Network Dependency Intelligence

## 1. Purpose

Wayline already answers every DNS question and records why it answered. This specification adds
the layer that turns those observations and the changes around them into **verifiable operational
answers**:

- What is affected if this dependency fails?
- Which devices and services started failing after this change?
- Which configuration change most likely caused this incident, and what evidence supports it?

The answer is deterministic. A language model may phrase a report, but it never invents a cause,
an edge, or an evidence item.

## 2. Scope and boundaries

**In scope (v0.13):**

- A dependency graph whose nodes and edges carry provenance, confidence, and a validity window.
- Blast radius over that graph, with deterministic ordering.
- Correlation of change markers and observed failures into ranked hypotheses.
- A report with the six sections in `docs/NETWORK_DEPENDENCY_INTELLIGENCE.md`.
- One read-only API operation, `GET /api/v1/investigations`.

**Out of scope (deferred):**

- Writing to external providers (Route 53, Cloudflare, Kubernetes) from Wayline.
- A graph database. The graph is built per request from bounded observations.
- Machine-learned causality. Scores are explicit rules, not a model.
- Public sharing of an investigation.

## 3. Requirements

| ID | Priority | Requirement |
|---|---|---|
| NDI-001 | P0 | **Graph model.** Nodes have a stable `NodeId`, a `NodeKind`, and a label. Kinds: `device`, `domain`, `service`, `workload`, `upstream`, `provider`. |
| NDI-002 | P0 | **Edge provenance.** Every edge records `declared`, `observed`, or `inferred`, plus a confidence from 0 to 100. Declared edges outrank observed edges, which outrank inferred edges; a tie is broken by confidence. |
| NDI-003 | P0 | **Validity.** Every edge has `valid_from_ms` and an optional `valid_to_ms`. `snapshot_at(t)` returns only edges valid at `t`. |
| NDI-004 | P0 | **Blast radius.** Given a failing node, return every node that depends on it, directly or transitively, ordered by distance and then by `NodeId`. The traversal is bounded and deterministic. |
| NDI-005 | P0 | **Correlation.** Given change events and failure signals in a window, rank hypotheses by a deterministic score built from temporal proximity, graph relevance, and signal severity. |
| NDI-006 | P0 | **Evidence.** Every hypothesis carries at least one evidence item with a stable ID and a human-readable excerpt. A hypothesis without evidence is never emitted. |
| NDI-007 | P0 | **Report.** An investigation report contains: what changed, when, affected dependencies, failing devices, supporting evidence, and suggested actions. |
| NDI-008 | P0 | **Limits.** The graph and the investigation enforce explicit maxima (nodes, edges, events, signals) and report truncation instead of growing without bound. |
| NDI-009 | P0 | **Stable output.** Ordering never depends on hash iteration. Serialization is stable for the same input. |
| NDI-010 | P0 | **Off the hot path.** Nothing in this feature runs on the DNS query path. The API builds the graph per request from bounded reads. |

## 4. Data model

```text
Node   { id, kind, label }
Edge   { from, to, kind, provenance, confidence, valid_from_ms, valid_to_ms? }
Change { id, at_ms, kind, summary, actor?, source?, subjects[] }
Signal { id, at_ms, node, kind, severity, summary }
```

Direction is **dependent → dependency**. `device:dev-01 → domain:api.example.com` means the
device depends on the name. Therefore the blast radius of a failing dependency walks **incoming**
edges: everything that can reach the failed node.

`Confidence` is an integer from 0 to 100. It is not a probability; it is an explicit, reviewable
strength. `Provenance` defines the floor and ceiling:

| Provenance | Meaning | Typical confidence |
|---|---|---|
| `declared` | A manifest, Terraform plan, zone file, or operator statement says so. | 90–100 |
| `observed` | A DNS query, trace, or health check saw it. | 60–95 |
| `inferred` | A naming or timing heuristic suggests it. | 10–59 |

## 5. Correlation rules (v1)

The score is an integer from 0 to 100:

- Base: 40.
- Temporal: +30 when the change is at most 5 minutes before the first signal; +15 when at most
  30 minutes; otherwise +0. A change after the first signal scores 0.
- Graph: +20 when a change subject is in the blast radius of the failing node; +10 when the
  change has no subject and the failing node is in the graph.
- Severity: +10 when at least one signal is `critical` or `error` on an affected node.

Ties are ordered by change time (newest first), then by change ID. The report keeps at most the
top 5 hypotheses. If no hypothesis has evidence, the report says so explicitly.

## 6. API

`GET /api/v1/investigations?from=-6h&to=now&subject=device:dev-01&limit=1000&scope=cluster`

- `from`, `to`: RFC 3339 or relative, as everywhere else.
- `subject`: a `NodeId` (`kind:name`) or a client address/name. When omitted, the busiest failing
  node in the window is used.
- `limit`: maximum observations read from the query log (1–5000, default 1000).
- Response: `Investigation` with `subject`, `window`, `hypotheses`, `report`, `truncated`, and
  `missingNodes`.

The operation is read-only and needs `viewer`. It is agent-ready and may be exposed as the MCP
tool `diagnose_incident` after the REST shape is stable.

## 7. Invariants

1. A hypothesis never appears without evidence.
2. An inferred edge never appears without the `inferred` label.
3. Blast radius never crosses an expired edge.
4. The same input produces the same JSON, byte for byte, after serialization.
5. The feature never blocks, allocates on, or locks the DNS query path.

## 8. Testing

- Unit tests for deduplication, confidence precedence, validity windows, and limits.
- Scenario tests for blast radius (direct, transitive, unrelated, expired).
- Scenario tests for correlation (close change wins, unrelated change loses, no evidence means no
  hypothesis).
- API test for the handler with a fake backend.
- `cargo fmt --check`, `cargo clippy`, and the focused crate tests must pass before merge.

## 9. Traceability

Implementation sites carry `// REQ: NDI-00N` comments. Test names start with `ndi_00n_`. The
roadmap entry is `M48`.
