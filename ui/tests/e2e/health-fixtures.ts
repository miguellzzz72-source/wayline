// REQ: OBS-040, OBS-045 — the answers the Service health page's tests mock: a builder typed as `HealthOverview`, so a change to
// the contract (a field renamed, one that became required) breaks `npm run check` and not only a test. The names are invented
// (nodes `alpha`, `beta`, `gamma`; upstreams `quad-one`, `fast-two`), and the server's own texts are never the English of one of
// the page's messages (a page that shows a text as given shows it as data, and the pseudo-locale test knows it is data).
import type { S } from '../../src/lib/api';

export type Overview = S['HealthOverview'];
export type Node = S['NodeRow'];
export type Upstream = S['UpstreamRow'];
export type Coded = S['Coded'];

/** A bucket every `step` seconds, ending at the minute: the answer's own clock (the page reads these, not the browser's). */
export const STEP: Record<string, number> = { '1h': 60, '6h': 300, '24h': 300, '7d': 3600 };
const SPAN: Record<string, number> = { '1h': 3600, '6h': 21_600, '24h': 86_400, '7d': 604_800 };

export const coded = (code: string, text: string, params: Record<string, number | string> = {}): Coded => ({ code, text, params });

export interface Options {
  range?: '1h' | '6h' | '24h' | '7d';
  /** The newest bucket's start, Unix seconds (default: the current bucket). */
  now?: number;
  level?: 'healthy' | 'degraded' | 'severe';
  headline?: Coded;
  detail?: Coded[];
  earlier?: S['OverviewIncident'];
  maintenance?: S['NodeMaintenance'][];
  reasons?: S['HealthReason'][];
  nodes?: Node[];
  upstreams?: Upstream[];
  events?: S['OverviewEvent'][];
  checks?: S['OverviewCheck'][];
  missing?: S['MissingNode'][];
  signals?: Partial<S['OverviewSignals']>;
  /** Replace a series (each of its buckets a number or null). */
  series?: Partial<S['OverviewSeries']>;
  collectingSince?: number | null;
  /** Buckets to leave null at the start of every series (a young install). */
  nullLeading?: number;
  /** Every `answers` bucket null (a history that can't be read). */
  noAnswers?: boolean;
  generated?: number;
}

/** A node row: answering, a replica, with data. */
export function node(o: Partial<Node> & { id: string; name: string }, n = 72, base = 11): Node {
  return {
    configLag: 0,
    contact: 'heard',
    history: 'ok',
    role: 'replica',
    site: 'lab',
    state: 'answering',
    thisNode: false,
    version: '0.9.0',
    versionDiffers: false,
    observer: 'alpha',
    seenAgoSeconds: 0,
    qpsNow: base,
    lagSeconds: 0,
    qps: Array.from({ length: n }, (_, i) => base + (i % 5)),
    runs: [],
    ...o,
  };
}

export function upstream(o: Partial<Upstream> & { name: string }, n = 72, base = 6): Upstream {
  return {
    answers: Array.from({ length: n }, (_, i) => base * 300 + (i % 4) * 10),
    answersTotal: base * 300 * n,
    breaker: 'closed',
    configured: true,
    groups: ['default'],
    p95Ms: 25,
    sharePct: 40,
    successPct: 99.9,
    transport: 'dot',
    ...o,
  };
}

export function overview(o: Options = {}): Overview {
  const range = o.range ?? '6h';
  const step = STEP[range];
  const n = SPAN[range] / step;
  const nowS = o.now ?? Math.floor(Date.now() / 1000 / step) * step;
  const from = nowS - (n - 1) * step;
  const times = Array.from({ length: n }, (_, i) => from + i * step);
  const lead = o.nullLeading ?? 0;
  const gap = (v: (i: number) => number): (number | null)[] => Array.from({ length: n }, (_, i) => (i < lead ? null : v(i)));
  const nodes = o.nodes ?? [node({ id: 'n-a', name: 'alpha', role: 'primary', thisNode: true, observer: 'alpha' }, n, 11), node({ id: 'n-b', name: 'beta', observer: 'alpha' }, n, 7)];
  const answers = o.noAnswers ? Array.from({ length: n }, () => null) : gap((i) => 5400 + (i % 6) * 30);
  const level = o.level ?? 'healthy';
  const reasons = o.reasons ?? [];
  const status: S['OverviewStatus'] = {
    headline: o.headline ?? coded('all_healthy', 'the page never shows this english'),
    level,
    reasons,
    detail: o.detail ?? [],
    earlier: o.earlier ?? null,
    maintenance: o.maintenance ?? [],
  };
  const signals: S['OverviewSignals'] = {
    resolution: { burning: false, level: 'healthy', minQueries: 50, queries: 5400, windowSeconds: 300, servfailPct: 0.1, stalePct: 0, successPct: 99.9, targetPct: 99.5 },
    latency: { burning: false, level: 'healthy', windowSeconds: 300, p50Ms: 0.25, p95Ms: 25, slowPct: 0.4, targetMs: 250, targetPct: 99 },
    nodes: { answering: nodes.filter((x) => x.state === 'answering').length, level: 'healthy', maintenance: 0, noContact: 0, notAnswering: 0, total: nodes.filter((x) => x.role !== 'witness').length, unreachable: 0 },
    upstreams: { benched: 0, healthy: 2, level: 'healthy', total: 2 },
    clients: {
      available: false,
      masked: false,
      saturated: false,
      active: null,
      peak: null,
      note: coded('clients_not_recorded', 'the page never shows this english either'),
    },
    ...o.signals,
  };
  return {
    detail: 'full',
    range,
    generatedAt: new Date((o.generated ?? nowS + 3) * 1000).toISOString(),
    generatedUnixSeconds: o.generated ?? nowS + 3,
    fromUnixSeconds: from,
    toUnixSeconds: nowS + step,
    stepSeconds: step,
    times,
    collectingSinceUnixSeconds: o.collectingSince ?? (lead > 0 ? times[lead] : null),
    status,
    signals,
    missingNodes: o.missing ?? [],
    nodes,
    nodesOmitted: 0,
    upstreams: o.upstreams ?? [upstream({ name: 'quad-one' }, n, 6), upstream({ name: 'fast-two', transport: 'doh', sharePct: 30 }, n, 4)],
    events: o.events ?? [],
    checks: o.checks ?? [],
    series: {
      answers,
      clients: gap(() => 0).map(() => null),
      p50Ms: o.noAnswers ? answers : gap(() => 0.25),
      p95Ms: o.noAnswers ? answers : gap((i) => (i % 9 === 0 ? 50 : 25)),
      p99Ms: o.noAnswers ? answers : gap(() => 100),
      servfail: o.noAnswers ? answers : gap((i) => (i % 17 === 0 ? 4 : 1)),
      servfailCauses: [
        { cause: 'upstream', counts: o.noAnswers ? answers : gap((i) => (i % 17 === 0 ? 3 : 1)) },
        { cause: 'resolver', counts: o.noAnswers ? answers : gap((i) => (i % 17 === 0 ? 1 : 0)) },
        { cause: 'other', counts: o.noAnswers ? answers : gap(() => 0) },
      ],
      stale: o.noAnswers ? answers : gap((i) => (i % 29 === 0 ? 2 : 0)),
      ...o.series,
    },
  };
}

/** A change in the range. */
export function event(o: { kind: string; at: number; text: Coded; level?: string; node?: string | null; href?: string | null }): S['OverviewEvent'] {
  return {
    kind: o.kind,
    level: o.level ?? 'info',
    node: o.node === undefined ? 'alpha' : o.node,
    href: o.href ?? null,
    t: new Date(o.at * 1000).toISOString(),
    tUnixMs: o.at * 1000,
    text: o.text,
  };
}

/** A problem the server sends for a refusal (`application/problem+json`). */
export const problem = (status: number, detail: string): S['Problem'] => ({ type: 'about:blank', title: 'Unavailable', status, code: 'unavailable', detail, hint: 'Try again in a moment' });

const reason = (code: string, params: Record<string, number | string>, level = 'degraded', node?: string): S['HealthReason'] => ({ code, level, summary: `server words for ${code}`, params, ...(node ? { node } : {}) });

/**
 * Every reason of the running guide, three to an answer (the headline and its two detail lines): the pseudo-locale test shows each
 * sentence of the page this way. A reason names a node where the page adds "(on {node})".
 */
export function reasonAnswers(): Overview[] {
  const sets: [string, Record<string, number | string>][][] = [
    [['servfail_rate', { pct: 12.5, total: 840 }], ['rate_limited', { total: 1200 }], ['disk_full', { pct: 93.4 }]],
    [['upstream_group_down', { group: 'default', upstreams: 'quad-one, fast-two' }], ['upstream_down', { upstream: 'quad-one', state: 'open', node: 'beta' }], ['upstream_down', { upstream: 'fast-two', state: 'half_open' }]],
    [['not_serving', { cause: 'not_bound', node: 'beta' }], ['not_serving', { cause: 'probes_fail', listeners: 3 }], ['probe_failing', { kind: 'listener', target: '192.0.2.1:53', failures: 4 }]],
    [['probe_failing', { kind: 'web_ui', target: '192.0.2.1:8053', failures: 3 }], ['probe_failing', { kind: 'target', target: 'gateway.example', failures: 5 }], ['cert_expiring', { kind: 'listener', target: '192.0.2.1:853', days: 12 }]],
    [['cert_expired', { kind: 'web_ui', target: '192.0.2.1:8053', days: 3 }], ['list_failing', { list: 'ads-one' }], ['list_stale', { list: 'ads-one', days: 9 }]],
    [['kubernetes_stale', { seconds: 600 }], ['node_down', { node: 'beta', seconds: 125 }], ['sync_lag', { node: 'beta', versions: 3, seconds: 3700 }]],
    [['rollout_stuck', { seconds: 90_061 }], ['cluster_pinned', { version: '7', since: '2026-11-30T10:00:00Z', by: 'alice', reason: 'testing' }], ['slo_burn', { objective: 'availability', alert: 'fast' }]],
    [['slo_burn', { objective: 'availability', alert: 'slow' }], ['slo_burn', { objective: 'latency', alert: 'fast' }], ['slo_burn', { objective: 'latency', alert: 'slow' }]],
    [['history_unavailable', { op: 'open', failures: 1 }], ['history_unavailable', { op: 'write', failures: 3 }], ['history_unavailable', { op: 'read', failures: 1 }]],
  ];
  return sets.map((s) => {
    const rs = s.map(([code, params]) => reason(code, params, 'degraded', typeof params.node === 'string' ? params.node : undefined));
    return overview({
      level: 'degraded',
      reasons: rs,
      headline: coded(s[0][0], 'server words for the headline', s[0][1]),
      detail: s.slice(1).map(([code, params]) => coded(code, `server words for ${code}`, params)),
    });
  });
}

/**
 * An answer that shows every state and sentence the page has: a degraded verdict with an earlier problem and a node in
 * maintenance, seven nodes in every state (one an older version, with no part), an upstream benched, one no longer configured,
 * one without per-bucket answers and the folded one, a change of every kind, every check, and the clients' note at privacy 2.
 */
export function rich(): Overview {
  const n = 72;
  const base = overview({ level: 'degraded' });
  const at = base.times?.[n - 10] ?? 0;
  const nodes: Node[] = [
    node({ id: 'n-a', name: 'alpha', role: 'primary', thisNode: true, observer: 'alpha' }, n, 11),
    node({ id: 'n-b', name: 'beta', state: 'unreachable', contact: 'silent', observer: null, seenAgoSeconds: 1200, qpsNow: null, qps: [], lagSeconds: null }, n, 7),
    node({ id: 'n-c', name: 'gamma', state: 'not_answering', ready: false, probeFailing: true, observer: 'alpha', restartsUnclean1h: 2, syncError: coded('sync_failing', 'configuration not applied: the server words', { error: 'x' }), lagSeconds: 125 }, n, 5),
    node({ id: 'n-d', name: 'delta', state: 'no_contact', contact: 'partial', observer: 'epsilon', seenAgoSeconds: 40, lagSeconds: 3 }, n, 4),
    node({ id: 'n-e', name: 'epsilon', state: 'maintenance', role: 'witness', history: 'none', qps: [], qpsNow: null }, n, 0),
    node({ id: 'n-f', name: 'zeta', state: 'left', role: 'resolver', site: 'cluster', version: '0.9.1', versionDiffers: true }, n, 3),
    node({ id: 'n-g', name: 'eta', history: 'older_version', historyNote: coded('history_older_version', 'the server words'), qps: [], qpsNow: null, version: '0.8.0', versionDiffers: true, observer: 'alpha', seenAgoSeconds: 90 }, n, 0),
    node({ id: 'n-h', name: 'theta', history: 'missing', historyNote: coded('history_missing', 'the server words', { reason: 'timeout' }), qps: [], qpsNow: null }, n, 0),
    node({ id: 'n-i', name: 'iota', history: 'unavailable', historyNote: coded('history_unavailable', 'the server words', { op: 'read', failures: 1 }) }, n, 2),
  ];
  const upstreams: Upstream[] = [
    upstream({ name: 'quad-one', breaker: 'open', benchedOn: ['beta'], successPct: 93.2, p95Ms: 1000 }, n, 6),
    upstream({ name: 'fast-two', transport: 'doh', sharePct: 30, p95Ms: 5000 }, n, 4),
    upstream({ name: 'old-three', transport: 'dnscrypt', configured: false, breaker: 'unknown', sharePct: 1, successPct: 100 }, n, 1),
    upstream({ name: 'other', transport: 'udp', sharePct: 2 }, n, 1),
    upstream({ name: 'rare-four', transport: 'tcp', sharePct: 0.4, answers: undefined }, n, 0),
    upstream({ name: 'other', folded: true, transport: 'other', sharePct: 1, answers: undefined }, n, 0),
  ];
  const ev = (kind: string, i: number, params: Record<string, number | string>, level = 'info', href: string | null = null) => event({ kind, at: at + i * 60, text: coded(kind, `server words for ${kind}`, params), level, node: i % 3 === 0 ? 'beta' : 'alpha', href });
  const events = [
    ev('config.applied', 1, { seq: 42, source: 'ui' }, 'info', '#/settings?tab=system'),
    ev('build.started', 2, { version: '0.9.1' }),
    ev('node.restarted', 3, { unclean: 1 }, 'degraded'),
    ev('node.restarted', 4, {}),
    ev('lists.refreshed', 5, { rulesDelta: 1250 }, 'info', '#/lists'),
    ev('rollout.stage', 6, { version: '1.2', stage: 'promoted' }),
    ev('upstream.breaker', 7, { upstream: 'quad-one', state: 'open' }, 'degraded', '#/upstreams'),
    ev('upstream.breaker', 8, { upstream: 'quad-one', state: 'half_open' }, 'degraded'),
    ev('upstream.breaker', 9, { upstream: 'quad-one', state: 'closed' }, 'healthy'),
    ev('note', 10, { node: 'beta' }),
    ev('maintenance.entered', 11, { node: 'beta' }),
    ev('a.kind.from.a.newer.server', 12, { node: 'beta' }),
  ];
  const check = (key: string, code: string, params: Record<string, number | string>, level: string, href: string): S['OverviewCheck'] => ({ key, level, href, value: coded(code, `server words for ${code}`, params) });
  const checks = [
    check('certificates', 'certificates_days_left', { days: 30, clusterDays: 200 }, 'healthy', '#/settings?tab=system'),
    check('blocklists', 'lists_failing', { failing: 2, stale: 1 }, 'degraded', '#/lists'),
    check('storage', 'storage', { diskUsedPct: 61.5, openErrors: 0, writeErrors: 2, readErrors: 1 }, 'degraded', '#/settings?tab=system'),
    check('listeners', 'listeners', { failing: 1, probes: 4 }, 'degraded', '#/settings?tab=system'),
    check('telemetry', 'telemetry_dropped', { dropped: 12 }, 'info', '#/settings?tab=system'),
    check('alerts', 'alerts', { firing: 0, failing: 1, destinations: 3 }, 'info', '#/alerts'),
    check('config', 'config_behind', { nodes: 2 }, 'degraded', '#/cluster'),
    check('clocks', 'clock_offset', { offsetMs: 35, node: 'beta' }, 'info', '#/cluster'),
    check('kubernetes', 'kubernetes_stale', {}, 'degraded', '#/clients?tab=workloads'),
    check('a-new-check', 'a_new_code', {}, 'info', '#/'),
  ];
  return overview({
    level: 'degraded',
    reasons: [reason('history_unavailable', { op: 'read', failures: 1 }, 'degraded', 'iota')],
    headline: coded('upstream_down', 'server words for the headline', { upstream: 'quad-one', state: 'open', node: 'beta' }),
    detail: [coded('servfail_rate', 'server words', { pct: 6.2, total: 500 }), coded('a_new_code', 'newer words from a newer server')],
    earlier: { level: 'degraded', fromUnixSeconds: at - 3600, toUnixSeconds: at - 2700, text: coded('earlier_servfail_rate', 'server words', { pct: 7.5, from: at - 3600, to: at - 2700 }) },
    maintenance: [{ by: 'alice', node: 'epsilon', reason: 'SD card swap', secondsLeft: 3000, since: new Date((at - 600) * 1000).toISOString(), until: new Date((at + 3000) * 1000).toISOString() }],
    nodes,
    upstreams,
    events,
    checks,
    missing: [
      { node: 'eta', reason: 'older_version' },
      { node: 'theta', reason: 'timeout' },
    ],
    signals: {
      resolution: { burning: false, level: 'degraded', minQueries: 50, queries: 30, windowSeconds: 300, servfailPct: 6.2, stalePct: 0, successPct: 93.8, targetPct: 99.5 },
      latency: { burning: false, level: 'healthy', windowSeconds: 300, p50Ms: 0.25, p95Ms: 1000 },
      nodes: { answering: 4, level: 'degraded', maintenance: 1, noContact: 1, notAnswering: 1, total: 8, unreachable: 1 },
      upstreams: { benched: 1, healthy: 3, level: 'degraded', total: 4 },
      clients: { available: false, masked: true, saturated: false, active: null, peak: null, note: coded('clients_privacy', 'server words', { privacyLevel: 2 }) },
    },
  });
}

/** The answer of `detail=summary`, as the server types it (`HealthSummary`): no series, rows, or checks. */
export function summary(o: Options = {}): S['HealthSummary'] {
  const f = overview(o);
  return {
    detail: 'summary',
    range: f.range,
    generatedAt: f.generatedAt,
    generatedUnixSeconds: f.generatedUnixSeconds,
    fromUnixSeconds: f.fromUnixSeconds,
    toUnixSeconds: f.toUnixSeconds,
    stepSeconds: f.stepSeconds,
    status: { headline: f.status.headline, level: f.status.level, reasons: f.status.reasons },
    signals: f.signals,
    missingNodes: f.missingNodes,
    events: f.events.map((e) => ({ kind: e.kind, level: e.level, node: e.node ?? '', tUnixMs: e.tUnixMs, text: { text: e.text.text } })),
  };
}
