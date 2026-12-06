#!/usr/bin/env python3
"""Generates wayline-dashboard.json (REQ: OBS-005, OBS-011, `spec/06` §5).

    python3 deploy/grafana/build.py           # writes deploy/grafana/wayline-dashboard.json
    python3 deploy/grafana/build.py --check   # fails if the committed file is stale

Every query uses only metrics Wayline exports (`spec/06` §5 lists the main ones,
`docs/running/monitoring.md` and `docs/running.md` the rest). Variables: datasource, job, instance.
"""
import json
import pathlib
import sys

OUT = pathlib.Path(__file__).with_name("wayline-dashboard.json")
# The Helm chart ships the same file (grafanaDashboard.enabled).
CHART_COPY = pathlib.Path(__file__).parents[1] / "helm/wayline/files/wayline-dashboard.json"
SEL = 'job=~"$job", instance=~"$instance"'
DS = {"type": "prometheus", "uid": "${datasource}"}

panels = []
_id = 0
_y = 0


def nid():
    global _id
    _id += 1
    return _id


def row(title):
    global _y
    panels.append({"type": "row", "title": title, "id": nid(), "collapsed": False,
                   "gridPos": {"h": 1, "w": 24, "x": 0, "y": _y}, "panels": []})
    _y += 1


def place(w, h, x):
    return {"h": h, "w": w, "x": x, "y": _y}


def target(expr, legend="", instant=False):
    t = {"datasource": DS, "expr": expr, "legendFormat": legend, "refId": chr(65 + len(_targets))}
    if instant:
        t["instant"] = True
        t["range"] = False
    _targets.append(t)
    return t


_targets = []


def targets(*pairs, instant=False):
    global _targets
    _targets = []
    return [target(e, l, instant) for e, l in pairs]


def stat(title, x, w, expr, unit, desc, thresholds=None, decimals=None):
    p = {
        "type": "stat", "title": title, "id": nid(), "datasource": DS, "description": desc,
        "gridPos": place(w, 4, x),
        "targets": targets((expr, ""), instant=True),
        "options": {"reduceOptions": {"calcs": ["lastNotNull"], "fields": "", "values": False},
                    "colorMode": "value", "graphMode": "none", "textMode": "auto"},
        "fieldConfig": {"defaults": {"unit": unit, "color": {"mode": "thresholds"},
                                     "thresholds": {"mode": "absolute", "steps": thresholds or [
                                         {"color": "green", "value": None}]}},
                        "overrides": []},
    }
    if decimals is not None:
        p["fieldConfig"]["defaults"]["decimals"] = decimals
    panels.append(p)


def ts(title, x, w, h, exprs, unit, desc, stack=False, fill=10, overrides=None):
    panels.append({
        "type": "timeseries", "title": title, "id": nid(), "datasource": DS, "description": desc,
        "gridPos": place(w, h, x),
        "targets": targets(*exprs),
        "options": {"legend": {"displayMode": "table", "placement": "right", "calcs": ["mean", "max", "lastNotNull"]},
                    "tooltip": {"mode": "multi", "sort": "desc"}},
        "fieldConfig": {"defaults": {"unit": unit, "custom": {
            "fillOpacity": fill, "lineWidth": 1, "showPoints": "never",
            "stacking": {"mode": "normal" if stack else "none", "group": "A"}}},
            "overrides": overrides or []},
    })


def status_colors():
    colors = {"blocked": "red", "cached": "green", "forwarded": "blue", "local": "purple",
              "stale": "orange", "servfail": "dark-red", "refused": "dark-orange",
              # DNS-007: answered from the cache at once while refreshed in the background.
              "refreshed": "light-green"}
    return [{"matcher": {"id": "byName", "options": k},
             "properties": [{"id": "color", "value": {"mode": "fixed", "fixedColor": v}}]}
            for k, v in colors.items()]


def advance(h):
    global _y
    _y += h


def q(quantile, metric, by):
    return (f'histogram_quantile({quantile}, sum by (le, {by}) '
            f'(rate({metric}_bucket{{{SEL}}}[$__rate_interval])))')


# ---- Overview
row("Overview")
stat("Queries / s", 0, 4, f'sum(rate(wayline_queries_total{{{SEL}}}[5m]))', "reqps",
     "All DNS queries, every transport and outcome.", decimals=1)
stat("Blocked", 4, 4,
     f'sum(rate(wayline_queries_total{{{SEL}, status="blocked"}}[5m])) / '
     f'sum(rate(wayline_queries_total{{{SEL}}}[5m]))', "percentunit",
     "Share of queries blocked by filter lists.", decimals=1)
# REQ: DNS-007 — the same number as the web UI's cache tile: fresh hits plus expired answers
# given from the cache (refreshed in the background, or stale), over all cache lookups. A stale
# answer is a miss to the cache's own counters.
def answered(w):
    return (f'(sum(rate(wayline_cache_hits_total{{{SEL}}}[{w}])) + sum(rate(wayline_cache_stale_served_total{{{SEL}}}[{w}]))) / '
            f'(sum(rate(wayline_cache_hits_total{{{SEL}}}[{w}])) + sum(rate(wayline_cache_misses_total{{{SEL}}}[{w}])))')


def fresh(w):
    return (f'sum(rate(wayline_cache_hits_total{{{SEL}}}[{w}])) / '
            f'(sum(rate(wayline_cache_hits_total{{{SEL}}}[{w}])) + sum(rate(wayline_cache_misses_total{{{SEL}}}[{w}])))')


stat("Answered from cache", 8, 4, answered("5m"),
     "percentunit", "Cache lookups answered from the cache: fresh hits, plus expired answers given at once while "
     "they were refreshed in the background ([cache] stale_answer_client_timeout_ms = 0) or kept answering "
     "while upstreams failed. The web UI's cache tile shows the same number.", decimals=1)
stat("Upstream p95", 12, 4,
     q(0.95, "wayline_upstream_duration_seconds", "job").replace("$__rate_interval", "5m"), "s",
     "95th percentile upstream exchange time, all upstreams.",
     thresholds=[{"color": "green", "value": None}, {"color": "orange", "value": 0.1},
                 {"color": "red", "value": 0.5}])
stat("Upstreams down", 16, 4,
     f'count(wayline_upstream_breaker_state{{{SEL}}} == 2) or vector(0)', "none",
     "Upstreams whose circuit breaker is open (benched after failures).",
     thresholds=[{"color": "green", "value": None}, {"color": "red", "value": 1}])
stat("Memory", 20, 4, f'max(wayline_resident_memory_bytes{{{SEL}}})', "bytes",
     "Resident set size of the Wayline process.")
advance(4)

ts("Queries by status", 0, 12, 8,
   [(f'sum by (status) (rate(wayline_queries_total{{{SEL}}}[$__rate_interval])) > 0', "{{status}}")],
   "reqps", "Queries per second by how they were answered.", stack=True, fill=40,
   overrides=status_colors())
ts("Responses by RCODE", 12, 12, 8,
   [(f'sum by (rcode) (rate(wayline_responses_total{{{SEL}}}[$__rate_interval])) > 0', "{{rcode}}")],
   "reqps", "Responses per second by response code.", stack=True, fill=30)
advance(8)

# REQ: OBS-029 (T14.3) — when queries happen, 15-minute slots (the web UI's Heatmap page has
# devices and names too).
panels.append({
    "type": "heatmap", "title": "Queries over time (15-minute slots)", "id": nid(), "datasource": DS,
    "description": "Queries per 15 minutes as a heatmap over time: bursts and quiet nights stand out. The web UI's Heatmap page lays them out by day and time of day, and for one device or name.",
    "gridPos": place(24, 6, 0),
    "interval": "15m",
    "targets": targets((f'sum(increase(wayline_queries_total{{{SEL}}}[15m]))', "queries")),
    "options": {"calculate": False, "yAxis": {"axisPlacement": "hidden"}, "color": {"scheme": "Blues", "mode": "scheme"},
                "cellGap": 1, "legend": {"show": True}, "tooltip": {"mode": "single"}},
    "fieldConfig": {"defaults": {}, "overrides": []},
})
advance(6)

# REQ: OBS-030 (T14.4) — answer time per histogram bucket over time, with exemplars (Prometheus
# keeps them only with --enable-feature=exemplar-storage).
panels.append({
    "type": "heatmap", "title": "Answer time (histogram buckets)", "id": nid(), "datasource": DS,
    "description": "Answers per wayline_query_duration_seconds bucket over time: a tail shows as a band, a slow upstream as a stripe. With exemplar storage on in Prometheus, dots link to the query (its trace ID opens it in the web UI's query log).",
    "gridPos": place(24, 7, 0),
    "targets": [{"datasource": DS, "expr": f'sum by (le) (increase(wayline_query_duration_seconds_bucket{{{SEL}}}[$__rate_interval]))',
                 "legendFormat": "{{le}}", "format": "heatmap", "refId": "A", "exemplar": True}],
    "options": {"calculate": False, "yAxis": {"unit": "s"}, "color": {"scheme": "Blues", "mode": "scheme"},
                "cellGap": 1, "exemplars": {"color": "orange"}, "legend": {"show": True}, "tooltip": {"mode": "single"}},
    "fieldConfig": {"defaults": {}, "overrides": []},
})
advance(7)

# ---- Service level (REQ: OBS-016, ADR-105): the same objectives as the web UI's card, over
# the dashboard's time range. $slo_le is the configured threshold, read from /metrics.
row("Service level")
SERVFAIL_RATIO = (f'(sum(increase(wayline_responses_total{{{SEL}, rcode="SERVFAIL"}}[$__range])) / '
                  f'sum(increase(wayline_responses_total{{{SEL}}}[$__range])))')
SLOW_RATIO = (f'(1 - sum(increase(wayline_query_duration_seconds_bucket{{{SEL}, le="$slo_le"}}[$__range])) / '
              f'sum(increase(wayline_query_duration_seconds_count{{{SEL}}}[$__range])))')
ALLOWED = 'scalar(1 - max(wayline_slo_objective_ratio{{{sel}, slo="{slo}"}}))'
BUDGET_STEPS = [{"color": "red", "value": None}, {"color": "orange", "value": 0.25},
                {"color": "green", "value": 0.5}]
stat("Availability", 0, 6, f'1 - {SERVFAIL_RATIO}', "percentunit",
     "Answers that weren't SERVFAIL over the time range (objective: wayline_slo_objective_ratio{slo=\"availability\"}).",
     decimals=3)
stat("Within the latency threshold", 6, 6, f'1 - {SLOW_RATIO}', "percentunit",
     "Answers sent within [slo] latency_ms over the time range.", decimals=3)
stat("Availability budget left", 12, 6,
     f'1 - {SERVFAIL_RATIO} / {ALLOWED.format(sel=SEL, slo="availability")}', "percentunit",
     "The error budget left if the time range were the objective's window (set it to the window, 30 days by default, to match the web UI).",
     thresholds=BUDGET_STEPS, decimals=0)
stat("Latency budget left", 18, 6,
     f'1 - {SLOW_RATIO} / {ALLOWED.format(sel=SEL, slo="latency")}', "percentunit",
     "The latency objective's error budget left over the time range.",
     thresholds=BUDGET_STEPS, decimals=0)
advance(4)
ts("Burn rate over the last hour", 0, 24, 7,
   [(f'(sum(rate(wayline_responses_total{{{SEL}, rcode="SERVFAIL"}}[1h])) / sum(rate(wayline_responses_total{{{SEL}}}[1h]))) / '
     f'{ALLOWED.format(sel=SEL, slo="availability")}', "availability"),
    (f'(1 - sum(rate(wayline_query_duration_seconds_bucket{{{SEL}, le="$slo_le"}}[1h])) / sum(rate(wayline_query_duration_seconds_count{{{SEL}}}[1h]))) / '
     f'{ALLOWED.format(sel=SEL, slo="latency")}', "latency")],
   "none", "How fast each error budget is being spent: 1 spends exactly the budget over the window; 14.4 (fast) and 6 (slow) alert.",
   fill=0,
   overrides=[])
panels[-1]["fieldConfig"]["defaults"]["custom"]["thresholdsStyle"] = {"mode": "line"}
panels[-1]["fieldConfig"]["defaults"]["thresholds"] = {"mode": "absolute", "steps": [
    {"color": "green", "value": None}, {"color": "orange", "value": 6}, {"color": "red", "value": 14.4}]}
advance(7)
# REQ: OBS-027 (T14.1) — where the bad answers were, from what Prometheus has (no per-name or
# per-client series: the web UI's Analyze → Error budget has those).
stat("SERVFAIL answers (range)", 0, 8,
     f'sum(increase(wayline_responses_total{{{SEL}, rcode="SERVFAIL"}}[$__range]))', "short",
     "The availability objective's bad answers over the time range. Who and what they were: Analyze → Error budget in the web UI.",
     decimals=0)
panels.append({
    "type": "bargauge", "title": "SERVFAIL answers by node (range)", "id": nid(), "datasource": DS,
    "description": "Which node gave the availability objective's bad answers over the time range.",
    "gridPos": place(16, 4, 8),
    "targets": targets((f'sum by (instance) (increase(wayline_responses_total{{{SEL}, rcode="SERVFAIL"}}[$__range]))', "{{instance}}"), instant=True),
    "options": {"orientation": "horizontal", "displayMode": "basic", "showUnfilled": True,
                "reduceOptions": {"calcs": ["lastNotNull"], "fields": "", "values": False}},
    "fieldConfig": {"defaults": {"unit": "short", "decimals": 0, "color": {"mode": "fixed", "fixedColor": "red"}}, "overrides": []},
})
advance(4)

# ---- Latency
row("Latency")
ts("Answer time by path (p50 / p95 / p99)", 0, 12, 8,
   [(q(0.5, "wayline_query_duration_seconds", "path"), "p50 {{path}}"),
    (q(0.95, "wayline_query_duration_seconds", "path"), "p95 {{path}}"),
    (q(0.99, "wayline_query_duration_seconds", "path"), "p99 {{path}}")],
   "s", "Receive-to-answer time per answer path (cache, upstream, local, synthesized). The dots are "
   "exemplars: a recent query in each latency bucket; its trace_id opens it in the query log "
   "(#/queries?trace=...). Needs Prometheus with --enable-feature=exemplar-storage.", fill=0)
# REQ: OBS-017 (T11.6) — exemplars on the answer-time panel.
for _t in panels[-1]["targets"]:
    _t["exemplar"] = True
ts("Where time goes", 12, 12, 8,
   [(q(0.5, "wayline_stage_duration_seconds", "stage"), "p50 {{stage}}"),
    (q(0.95, "wayline_stage_duration_seconds", "stage"), "p95 {{stage}}"),
    (q(0.5, "wayline_query_duration_seconds", "path"), "p50 total {{path}}")],
   "s", "Stage times (waiting for upstreams, and within it the DNSSEC validation's own time after "
   "a miss's answer arrived) against total answer times.", fill=0)
advance(8)

# ---- Upstreams (OBS-011)
row("Upstreams")
ts("Upstream latency (p50 / p95 / p99)", 0, 12, 8,
   [(q(0.5, "wayline_upstream_duration_seconds", "upstream"), "p50 {{upstream}}"),
    (q(0.95, "wayline_upstream_duration_seconds", "upstream"), "p95 {{upstream}}"),
    (q(0.99, "wayline_upstream_duration_seconds", "upstream"), "p99 {{upstream}}")],
   "s", "Per-upstream exchange time, including prefetches (OBS-011).", fill=0)
ts("Upstream share of traffic", 12, 6, 8,
   [(f'sum by (upstream) (rate(wayline_upstream_requests_total{{{SEL}}}[$__rate_interval]))', "{{upstream}}")],
   "reqps", "Attempts per second per upstream.", stack=True, fill=40)
ts("Upstream failure rate", 18, 6, 8,
   [(f'sum by (upstream) (rate(wayline_upstream_requests_total{{{SEL}, outcome="failure"}}[$__rate_interval])) / '
     f'sum by (upstream) (rate(wayline_upstream_requests_total{{{SEL}}}[$__rate_interval]))', "{{upstream}}")],
   "percentunit", "Timeouts, errors, SERVFAIL/REFUSED as a share of attempts.", fill=0)
advance(8)
panels.append({
    "type": "state-timeline", "title": "Circuit breakers", "id": nid(), "datasource": DS,
    "description": "0 closed (healthy), 1 half-open (probing), 2 open (benched).",
    "gridPos": place(24, 5, 0),
    "targets": targets((f'max by (upstream) (wayline_upstream_breaker_state{{{SEL}}})', "{{upstream}}")),
    "options": {"showValue": "never", "mergeValues": True, "rowHeight": 0.8},
    "fieldConfig": {"defaults": {"mappings": [{"type": "value", "options": {
        "0": {"text": "closed", "color": "green"}, "1": {"text": "half-open", "color": "orange"},
        "2": {"text": "open", "color": "red"}}}], "color": {"mode": "thresholds"},
        "thresholds": {"mode": "absolute", "steps": [{"color": "green", "value": None}]}}, "overrides": []},
})
advance(5)
# REQ: OBS-001, DNS-011 (ADR-216) — the DNSSEC validator's own questions by type, and how long each
# type waits on its upstream group.
ts("DNSSEC validator questions by type", 0, 8, 7,
   [(f'sum by (type) (rate(wayline_dnssec_questions_total{{{SEL}}}[$__rate_interval])) > 0', "{{type}}")],
   "reqps", "Questions the DNSSEC validator sent to its upstream groups per second, by type: question (the "
   "query's own), ns, ds, dnskey and soa (lookups the proof of an answer needs, and link-by-link "
   "questions of those types), other (any other type: link-by-link validation's CNAME and end "
   "questions). Empty while [dnssec] mode = off.", stack=True, fill=40)
ts("DNSSEC validator question wait by type", 8, 8, 7,
   [(f'sum by (type) (rate(wayline_dnssec_question_seconds_total{{{SEL}}}[$__rate_interval])) / '
     f'sum by (type) (rate(wayline_dnssec_questions_total{{{SEL}}}[$__rate_interval]))', "{{type}}")],
   "s", "The average time a DNSSEC validator question of each type waited on its upstream group.", fill=0)
# REQ: DNS-011, NFR-001 (ADR-217) — the validator's question cache.
ts("DNSSEC validator question cache", 16, 8, 7,
   [(f'sum(rate(wayline_dnssec_question_cache_total{{{SEL}, result="hit"}}[$__rate_interval]))', "answered from the cache"),
    (f'sum(rate(wayline_dnssec_question_cache_total{{{SEL}, result="miss"}}[$__rate_interval]))', "asked upstream")],
   "reqps", "The validator's own NS, DS, DNSKEY and SOA questions per second: answered from its question "
   "cache (a kept answer, or the same question in flight) or asked of the upstream group.", fill=10)
advance(7)
# REQ: DNS-011, NFR-001, OBS-001 (ADR-230) — the questions the validator asks ahead of its library.
ts("DNSSEC validator prefetch", 0, 8, 7,
   [(f'sum by (result) (rate(wayline_dnssec_prefetch_total{{{SEL}}}[$__rate_interval])) > 0', "{{result}}")],
   "reqps", "Questions the DNSSEC validator asked ahead of its validation library per second, by what became "
   "of them: asked (sent upstream), used (taken by the validation that planned them), skipped (planned, not "
   "asked), late (answered after their validation ended). Asked minus used is the waste. Questions, not "
   "packets: a question to a recursive upstream is several.", fill=10)
ts("DNSSEC validator prefetch in flight", 8, 8, 7,
   [(f'sum(wayline_dnssec_prefetch_in_flight{{{SEL}}})', "in flight")],
   "short", "Questions of the validators' prefetch plans in flight now, against the pool of 32 a node holds.",
   fill=10)
advance(7)

# ---- Filtering
row("Filtering")
ts("Blocked by list", 0, 12, 8,
   [(f'topk(10, sum by (list) (rate(wayline_blocked_total{{{SEL}}}[$__rate_interval])))', "{{list}}")],
   "reqps", "Blocks per second by the deciding list (top 10).", stack=True, fill=40)
ts("Blocked by group", 12, 6, 8,
   [(f'sum by (group) (rate(wayline_blocked_total{{{SEL}}}[$__rate_interval]))', "{{group}}")],
   "reqps", "Blocks per second by the client's group.", stack=True, fill=40)
panels.append({
    "type": "table", "title": "Lists", "id": nid(), "datasource": DS,
    "description": "Entries each list contributes, and hours since it was last confirmed current.",
    "gridPos": place(6, 8, 18),
    "targets": [
        {"datasource": DS, "expr": f'max by (list) (wayline_list_entries{{{SEL}}})', "format": "table",
         "instant": True, "range": False, "refId": "A"},
        {"datasource": DS, "expr": f'(time() - max by (list) (wayline_list_last_success_timestamp_seconds{{{SEL}}})) / 3600',
         "format": "table", "instant": True, "range": False, "refId": "B"},
    ],
    "transformations": [{"id": "merge", "options": {}},
                        {"id": "organize", "options": {"excludeByName": {"Time": True},
                                                       "renameByName": {"Value #A": "entries", "Value #B": "hours since update"}}}],
    "fieldConfig": {"defaults": {"decimals": 0}, "overrides": []},
})
advance(8)

# ---- Cache
row("Cache")
ts("Answered from cache", 0, 8, 7,
   [(answered("$__rate_interval"), "answered from cache"),
    (fresh("$__rate_interval"), "fresh hits only")],
   "percentunit", "The gap between the lines is answers given from an expired entry while it was refreshed "
   "in the background (or while upstreams failed): with [cache] stale_answer_client_timeout_ms = 0 it shows "
   "how much the cache gains from answering at once.", fill=10)
ts("Cache activity", 8, 8, 7,
   [(f'sum(rate(wayline_cache_hits_total{{{SEL}}}[$__rate_interval]))', "hits"),
    (f'sum(rate(wayline_cache_misses_total{{{SEL}}}[$__rate_interval]))', "misses"),
    (f'sum(rate(wayline_cache_stale_served_total{{{SEL}}}[$__rate_interval]))', "stale served"),
    (f'sum(rate(wayline_cache_prefetch_total{{{SEL}}}[$__rate_interval]))', "prefetches"),
    (f'sum(rate(wayline_cache_evictions_total{{{SEL}}}[$__rate_interval]))', "evictions")],
   "reqps", "Cache lookups and maintenance per second.", fill=0)
ts("Cache size", 16, 8, 7,
   [(f'sum(wayline_cache_bytes{{{SEL}}})', "bytes")],
   "bytes", "Approximate cache memory.", fill=20,
   overrides=[])
advance(7)

# ---- Clients (opt-in)
row("Clients")
ts("Top clients", 0, 24, 8,
   [(f'topk(10, sum by (client) (rate(wayline_client_queries_total{{{SEL}, client!="other"}}[$__rate_interval])))', "{{client}}")],
   "reqps", "Queries per second for the busiest clients. Needs [telemetry.metrics] per_client = true.",
   stack=False, fill=0)
advance(8)

# ---- T9.13: transports and encrypted DNS
row("Transports")
ts("Queries by transport", 0, 12, 7,
   [(f'sum by (proto) (rate(wayline_queries_total{{{SEL}}}[$__rate_interval]))', "{{proto}}")],
   "reqps", "Queries per second over UDP, TCP, DoT, DoH, and DoQ.", stack=True)
ts("Encrypted DNS problems", 12, 12, 7,
   [(f'sum(rate(wayline_tls_handshake_failures_total{{{SEL}}}[$__rate_interval]))', "TLS handshakes failed"),
    (f'sum(rate(wayline_doh_bad_requests_total{{{SEL}}}[$__rate_interval]))', "DoH bad requests"),
    (f'sum(rate(wayline_doq_protocol_errors_total{{{SEL}}}[$__rate_interval]))', "DoQ protocol errors"),
    (f'sum(rate(wayline_proxy_protocol_rejected_total{{{SEL}}}[$__rate_interval]))', "PROXY headers refused"),
    (f'sum(rate(wayline_tcp_rejected_total{{{SEL}}}[$__rate_interval]))', "TCP connections refused")],
   "ops", "Clients that couldn't talk to the encrypted listeners: an expired or wrong certificate, a broken client, or a load balancer without PROXY protocol.", fill=0)
advance(7)
# REQ: DNS-020, DNS-003 (ADR-039, ADR-194) — listeners behind balancers and proxies: PROXY headers
# that named no client (answered as the socket's peer), and what `doh` listeners behind listed
# proxies refused.
ts("PROXY headers without a client address", 0, 12, 7,
   [(f'sum by (kind) (rate(wayline_proxy_protocol_no_address_total{{{SEL}}}[$__rate_interval]))', "{{kind}}")],
   "ops", "Connections to listeners with proxy_protocol = true whose PROXY v2 header named no client address, by kind: local (the balancer's own health checks), unspec, unix. They keep the socket's address, so the settings for the balancer's address apply to them.", fill=0)
ts("DoH refusals behind proxies", 12, 12, 7,
   [(f'sum by (reason) (rate(wayline_doh_forwarded_refused_total{{{SEL}}}[$__rate_interval]))', "{{reason}}")],
   "ops", "Refusals by doh listeners with trusted_proxies or x_forwarded_for: unlisted_peer (a connection from an address trusted_proxies doesn't list, closed at accept) and no_client_address (a PROXY header or an X-Forwarded-For that names no usable client). The log line names the reason and, for a missing client address, its kind, at most once a minute per listener and reason.", fill=0)
advance(7)

# ---- REQ: OBS-028 (T14.2) — the nodes side by side (the web UI's Cluster → Compare adds the
# odd-one-out findings and their small-denominator notes).
row("Nodes")
ts("SERVFAIL share by node", 0, 12, 7,
   [(f'sum by (instance) (rate(wayline_responses_total{{{SEL}, rcode="SERVFAIL"}}[$__rate_interval])) / '
     f'sum by (instance) (rate(wayline_responses_total{{{SEL}}}[$__rate_interval]))', "{{instance}}")],
   "percentunit", "Each node's SERVFAIL share. A node with little traffic swings more: check its answered count in the table before blaming it.", fill=0)
ts("Slow share by node", 12, 12, 7,
   [(f'1 - sum by (instance) (rate(wayline_query_duration_seconds_bucket{{{SEL}, le="$slo_le"}}[$__rate_interval])) / '
     f'sum by (instance) (rate(wayline_query_duration_seconds_count{{{SEL}}}[$__rate_interval]))', "{{instance}}")],
   "percentunit", "Each node's share of answers slower than the latency objective's threshold.", fill=0)
advance(7)
panels.append({
    "type": "table", "title": "Nodes over the range", "id": nid(), "datasource": DS,
    "description": "Answers, SERVFAIL share, and slow share per node over the time range. The answered count is highlighted when a node has under a third of the busiest one's: its shares rest on a small base.",
    "gridPos": place(24, 6, 0),
    "targets": targets(
        (f'sum by (instance) (increase(wayline_responses_total{{{SEL}}}[$__range]))', ""),
        (f'sum by (instance) (increase(wayline_responses_total{{{SEL}, rcode="SERVFAIL"}}[$__range])) / '
         f'sum by (instance) (increase(wayline_responses_total{{{SEL}}}[$__range]))', ""),
        (f'1 - sum by (instance) (increase(wayline_query_duration_seconds_bucket{{{SEL}, le="$slo_le"}}[$__range])) / '
         f'sum by (instance) (increase(wayline_query_duration_seconds_count{{{SEL}}}[$__range]))', ""),
        instant=True),
    "transformations": [
        {"id": "merge", "options": {}},
        {"id": "organize", "options": {"excludeByName": {"Time": True},
                                       "renameByName": {"instance": "Node", "Value #A": "Answered",
                                                        "Value #B": "SERVFAIL", "Value #C": "Slow"}}},
    ],
    "fieldConfig": {"defaults": {}, "overrides": [
        {"matcher": {"id": "byName", "options": "Answered"}, "properties": [
            {"id": "unit", "value": "short"}, {"id": "decimals", "value": 0},
            {"id": "custom.cellOptions", "value": {"type": "color-text"}},
            {"id": "thresholds", "value": {"mode": "percentage", "steps": [
                {"color": "orange", "value": None}, {"color": "text", "value": 33}]}}]},
        {"matcher": {"id": "byName", "options": "SERVFAIL"}, "properties": [
            {"id": "unit", "value": "percentunit"}, {"id": "decimals", "value": 3}]},
        {"matcher": {"id": "byName", "options": "Slow"}, "properties": [
            {"id": "unit", "value": "percentunit"}, {"id": "decimals", "value": 3}]},
    ]},
})
for _t in panels[-1]["targets"]:
    _t["format"] = "table"
advance(6)

# ---- Health of Wayline itself
row("Wayline")
# REQ: OBS-002 (T9.13) — restarts, counted in the data directory, so they survive restarts.
stat("Uptime", 0, 6, f'min(wayline_uptime_seconds{{{SEL}}})', "s",
     "Since the most recent start of any selected node.")
stat("Restarts", 6, 6, f'sum(increase(wayline_process_starts_total{{{SEL}}}[$__range]))', "none",
     "Starts in the selected time range, every node (a new pod with an empty data directory counts from 1).",
     thresholds=[{"color": "green", "value": None}, {"color": "orange", "value": 1}], decimals=0)
stat("After a crash or a kill", 12, 6,
     f'sum(increase(wayline_process_unclean_starts_total{{{SEL}}}[$__range]))', "none",
     "Starts after a run that didn't stop cleanly: a crash, an OOM kill, a power cut.",
     thresholds=[{"color": "green", "value": None}, {"color": "red", "value": 1}], decimals=0)
stat("OOM kills", 18, 6, f'sum(increase(wayline_cgroup_oom_kills_total{{{SEL}}}[$__range]))', "none",
     "Times the container's memory limit killed a process (cgroup v2).",
     thresholds=[{"color": "green", "value": None}, {"color": "red", "value": 1}], decimals=0)
advance(4)
ts("Telemetry and query log", 0, 12, 7,
   [(f'sum(rate(wayline_telemetry_dropped_total{{{SEL}}}[$__rate_interval]))', "events dropped"),
    (f'sum(rate(wayline_qlog_rows_written_total{{{SEL}}}[$__rate_interval]))', "log rows written"),
    (f'sum(rate(wayline_qlog_rows_dropped_total{{{SEL}}}[$__rate_interval]))', "log rows dropped"),
    (f'sum(rate(wayline_ratelimited_total{{{SEL}}}[$__rate_interval]))', "rate limited")],
   "ops", "Dropped events/rows mean the analytics fell behind; answers never wait for them.", fill=0)
ts("Memory", 12, 12, 7,
   [(f'max(wayline_resident_memory_bytes{{{SEL}}})', "RSS"),
    (f'max(wayline_host_memory_bytes{{{SEL}, kind="available"}})', "host available")],
   "bytes", "Resident memory of the process, and what the machine has left.", fill=20)
advance(7)
ts("Machine", 0, 12, 7,
   [(f'max by (instance) (wayline_host_cpu_busy_ratio{{{SEL}}})', "CPU busy {{instance}}")],
   "percentunit", "How busy each node's machine is (all cores).", fill=0)
ts("Temperature and disk", 12, 12, 7,
   [(f'max by (instance) (wayline_host_temperature_celsius{{{SEL}}})', "°C {{instance}}"),
    (f'min by (instance) (wayline_data_filesystem_bytes{{{SEL}, kind="free"}} / wayline_data_filesystem_bytes{{{SEL}, kind="total"}} * 100)', "data disk free % {{instance}}")],
   "none", "CPU temperature (a Pi throttles near 80 °C) and free space where the data directory is.", fill=0)
advance(7)
# REQ: OPS-010 (T13.4) — when each node was in maintenance (not ready on purpose, still answering).
panels.append({
    "type": "state-timeline", "title": "Maintenance", "id": nid(), "datasource": DS,
    "description": "When each node was in maintenance: it reported not ready (balancers sent it no new queries), kept answering, and its alerts were paused.",
    "gridPos": place(24, 4, 0),
    "targets": targets((f'max by (instance) (wayline_node_maintenance{{{SEL}}})', "{{instance}}")),
    "options": {"showValue": "never", "mergeValues": True, "rowHeight": 0.8},
    "fieldConfig": {"defaults": {"mappings": [{"type": "value", "options": {
        "0": {"text": "in service", "color": "green"}, "1": {"text": "maintenance", "color": "orange"}}}],
        "color": {"mode": "thresholds"},
        "thresholds": {"mode": "absolute", "steps": [{"color": "green", "value": None}]}}, "overrides": []},
})
advance(4)

dashboard = {
    "__inputs": [],
    "title": "Wayline",
    "uid": "wayline",
    "description": "Wayline resolver: traffic, latency, upstream health, filtering, cache. Generated by deploy/grafana/build.py.",
    "tags": ["dns", "wayline"],
    "timezone": "browser",
    "schemaVersion": 39,
    "version": 1,
    "editable": True,
    "graphTooltip": 1,
    "refresh": "30s",
    "time": {"from": "now-6h", "to": "now"},
    "templating": {"list": [
        {"name": "datasource", "label": "Data source", "type": "datasource", "query": "prometheus",
         "current": {}, "hide": 0},
        {"name": "job", "label": "Job", "type": "query", "datasource": DS,
         "query": {"query": "label_values(wayline_build_info, job)", "refId": "job"},
         "definition": "label_values(wayline_build_info, job)", "refresh": 2, "includeAll": True,
         "multi": True, "allValue": ".*", "current": {"text": "All", "value": "$__all"}},
        {"name": "instance", "label": "Instance", "type": "query", "datasource": DS,
         "query": {"query": 'label_values(wayline_build_info{job=~"$job"}, instance)', "refId": "instance"},
         "definition": 'label_values(wayline_build_info{job=~"$job"}, instance)', "refresh": 2,
         "includeAll": True, "multi": True, "allValue": ".*", "current": {"text": "All", "value": "$__all"}},
        # REQ: OBS-016 — the latency objective's threshold as a histogram `le` label.
        {"name": "slo_le", "label": "Latency objective", "type": "query", "datasource": DS, "hide": 2,
         "query": {"query": 'query_result(max(wayline_slo_latency_threshold_seconds{job=~"$job"}))',
                   "refId": "slo_le"},
         "definition": 'query_result(max(wayline_slo_latency_threshold_seconds{job=~"$job"}))',
         "regex": "/ ([0-9.e+-]+) [0-9]+$/", "refresh": 2, "current": {"text": "0.25", "value": "0.25"}},
    ]},
    # REQ: OBS-033 (T14.7) — change markers from Prometheus: no Grafana credentials, no second
    # data path. `changes()` over the configuration sequence, the filter snapshot, and the start
    # counter marks a new configuration, a list refresh, and a restart.
    "annotations": {"list": [
        {"name": name, "datasource": DS, "enable": True, "iconColor": color,
         "expr": f'changes({metric}{{{SEL}}}[5m]) > 0', "step": "60s",
         "titleFormat": title, "textFormat": text, "useValueForTime": False}
        for name, metric, color, title, text in [
            ("Configuration", "wayline_config_seq", "blue", "configuration",
             "a new configuration version on {{instance}}"),
            ("Lists", "wayline_filter_snapshot_version", "purple", "lists",
             "a new filter snapshot on {{instance}}"),
            ("Restarts", "wayline_process_starts_total", "orange", "restart",
             "{{instance}} restarted"),
        ]
    ]},
    "panels": panels,
}

text = json.dumps(dashboard, indent=2) + "\n"
if "--check" in sys.argv:
    for out in (OUT, CHART_COPY):
        if not out.exists() or out.read_text() != text:
            sys.exit(f"{out} is stale: run python3 deploy/grafana/build.py")
    print(f"{OUT.name} OK ({len(panels)} panels, chart copy too)")
else:
    for out in (OUT, CHART_COPY):
        out.parent.mkdir(parents=True, exist_ok=True)
        out.write_text(text)
    print(f"wrote {OUT} and the chart copy ({len(panels)} panels)")
