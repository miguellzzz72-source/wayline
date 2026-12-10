// REQ: OBS-040, OBS-045, API-012 (ADR-225, ADR-189) — the Service health page's sentences, without a browser: every code the
// server names (a health reason, a headline, an earlier problem, a change, a check, a note) in English from its parameters; a code
// or a parameter that isn't there is the server's own English; the percentile estimates at every edge of the latency buckets; the
// guard that holds the table to the running guide (a code of its "Reasons and their parameters" table with no sentence, or a
// sentence that reads a parameter the row doesn't have, fails); and no `{@html` in the page or its files.
import { expect, test } from '@playwright/test';
import { readFileSync, readdirSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { checkWord, clientCount, clientsLowerBounds, clientsTile, estimate, missingWord, reasonAsCoded, roleWord, say, sayReason, stateHint, stateWord, type Coded, type Place } from '../../src/lib/health/says';
import { when } from '../../src/lib/health/shape';

const UI = resolve(import.meta.dirname, '../..');
const c = (code: string, params: Record<string, number | string> = {}, text = 'the server text'): Coded => ({ code, params, text });
const en = (code: string, params: Record<string, number | string>, place: Place = 'status') => say(c(code, params), place);

// ---- Health reasons: the table of the running guide, one expected sentence each

const REASONS: [string, Record<string, number | string>, string][] = [
  ['servfail_rate', { pct: 12.5, total: 840 }, '12.5% of the last 840 queries got SERVFAIL'],
  ['rate_limited', { total: 1 }, '1 query was rate-limited in the last 5 minutes'],
  ['rate_limited', { total: 1200 }, '1,200 queries were rate-limited in the last 5 minutes'],
  ['disk_full', { pct: 93.4 }, 'The data disk is 93.4% full'],
  ['upstream_group_down', { group: 'default', upstreams: 'quad-one, fast-two' }, 'No upstream of group default answers (quad-one, fast-two)'],
  ['group_on_backup', { group: 'default', backups: 'dot-one', upstreams: 'quad-one, fast-two' }, 'Group default is running on its backup (dot-one): every regular member is benched (quad-one, fast-two)'],
  ['upstream_down', { upstream: 'quad-one', state: 'open' }, 'Upstream quad-one is benched: its circuit breaker is open'],
  ['upstream_down', { upstream: 'quad-one', state: 'half_open' }, 'Upstream quad-one is being probed after failures'],
  ['not_serving', { cause: 'not_bound' }, "Its listeners aren't bound, or it is shutting down"],
  ['not_serving', { cause: 'probes_fail', listeners: 3 }, 'All 3 listeners fail their own check'],
  ['not_serving', { cause: 'probes_fail', listeners: 1 }, '1 listener fails its own check'],
  ['probe_failing', { kind: 'listener', target: '192.0.2.1:53', failures: 4 }, 'The check of listener 192.0.2.1:53 failed 4 times in a row'],
  ['probe_failing', { kind: 'web_ui', target: '192.0.2.1:8053', failures: 3 }, 'The check of the web UI at 192.0.2.1:8053 failed 3 times in a row'],
  ['probe_failing', { kind: 'target', target: 'gateway.example', failures: 5 }, 'The probe of gateway.example failed 5 times in a row'],
  ['cert_expiring', { kind: 'listener', target: '192.0.2.1:853', days: 12 }, 'The certificate for 192.0.2.1:853 expires in 12 days'],
  ['cert_expiring', { kind: 'listener', target: '192.0.2.1:853', days: 1 }, 'The certificate for 192.0.2.1:853 expires in 1 day'],
  ['cert_expired', { kind: 'web_ui', target: '192.0.2.1:8053', days: 3 }, 'The certificate for 192.0.2.1:8053 expired 3 days ago'],
  ['list_failing', { list: 'ads-one' }, 'List ads-one fails to download'],
  ['list_stale', { list: 'ads-one', days: 9 }, "List ads-one hasn't changed in 9 days"],
  ['kubernetes_stale', { seconds: 600 }, "The Kubernetes workload table hasn't updated for 10m"],
  ['kubernetes_table_missing', { seconds: 125 }, 'No Kubernetes workload table has come from the cluster for 2m'],
  ['node_down', { node: 'beta', seconds: 125 }, "beta hasn't been heard from for 2m"],
  ['sync_lag', { node: 'beta', versions: 3, seconds: 3700 }, 'beta is 3 configuration versions behind, for 1h 1m'],
  ['sync_lag', { node: 'beta', versions: 1, seconds: 60 }, 'beta is 1 configuration version behind, for 1m'],
  ['rollout_stuck', { seconds: 90_061 }, 'No canary node has been online for 1d 1h'],
  ['cluster_pinned', { version: '7', since: '2026-11-30T10:00:00Z', by: 'alice', reason: 'testing' }, 'The cluster is pinned to version 7 (by alice: testing)'],
  ['slo_burn', { objective: 'availability', alert: 'fast' }, 'The availability objective is using its error budget fast'],
  ['slo_burn', { objective: 'availability', alert: 'slow' }, 'The availability objective is using its error budget slowly'],
  ['slo_burn', { objective: 'latency', alert: 'fast' }, 'The latency objective is using its error budget fast'],
  ['slo_burn', { objective: 'latency', alert: 'slow' }, 'The latency objective is using its error budget slowly'],
  ['history_unavailable', { op: 'open', failures: 1 }, "The history store couldn't be opened"],
  ['history_unavailable', { op: 'write', failures: 3 }, 'The history store failed 3 writes in a row'],
  ['history_unavailable', { op: 'read', failures: 1 }, "The history store couldn't be read"],
  ['site_empty', { site: 'k8s', required: 'false' }, "Its site variable is empty: it uses site k8s and that site's groups"],
  ['site_empty', { site: 'k8s', required: 'true' }, 'It has no site of its own and one is required: not ready'],
];

test('obs_040 api_012 every health reason of the running guide has its sentence, in English from its parameters', () => {
  for (const [code, params, expected] of REASONS) {
    const said = en(code, params);
    expect(said, code).toEqual({ text: expected, en: false });
    expect(sayReason(code, params), code).toBe(expected);
  }
});

test('obs_040 api_012 a reason that names a node says on which node, except the two that name it themselves', () => {
  expect(en('upstream_down', { upstream: 'quad-one', state: 'open', node: 'beta' }).text).toBe('Upstream quad-one is benched: its circuit breaker is open (on beta)');
  expect(en('not_serving', { cause: 'not_bound', node: 'beta' }).text).toBe("Its listeners aren't bound, or it is shutting down (on beta)");
  expect(en('node_down', { node: 'beta', seconds: 125 }).text).toBe("beta hasn't been heard from for 2m");
  expect(en('sync_lag', { node: 'beta', versions: 3, seconds: 3700 }).text).toBe('beta is 3 configuration versions behind, for 1h 1m');
  // A health reason carries its node as a field of its own; the page puts it among the parameters.
  expect(say(reasonAsCoded({ code: 'disk_full', summary: 'the server text', node: 'beta', params: { pct: 90 } }), 'status').text).toBe('The data disk is 90% full (on beta)');
});

// ---- Headline and earlier problem

test('obs_040 api_012 the headline and the earlier problem are written from their codes', () => {
  expect(en('all_healthy', {})).toEqual({ text: 'Every node answers and every upstream is healthy', en: false });
  expect(en('healthy_partial', { missing: 2 }).text).toBe("No problem found on the nodes that answered (2 didn't)");
  const from = 1_790_000_000;
  const to = from + 900;
  expect(en('earlier_servfail_rate', { pct: 7.5, from, to }).text).toBe(`SERVFAIL and stale answers reached 7.5% of queries from ${when(from)} to ${when(to)}`);
  expect(en('earlier_upstream_benched', { upstream: 'quad-one', node: 'beta', from, to }).text).toBe(`Upstream quad-one was benched on beta from ${when(from)} to ${when(to)}`);
});

// ---- Changes: the code is the marker's kind

test('obs_040 api_012 the changes with parameters are written from them, and every other kind shows the server English as given', () => {
  const ev = (code: string, params: Record<string, number | string> = {}) => en(code, params, 'event');
  expect(ev('config.applied', { seq: 42, source: 'ui' }).text).toBe('Configuration 42 applied (web UI)');
  expect(ev('config.applied', { seq: 42, source: 'gitops' }).text).toBe('Configuration 42 applied (Git)');
  expect(ev('config.applied', { seq: 42, source: 'somewhere-new' }).text).toBe('Configuration 42 applied (somewhere-new)');
  expect(ev('config.applied', { seq: 42 }).text).toBe('Configuration 42 applied');
  expect(ev('build.started', { version: '0.9.1' }).text).toBe('Build 0.9.1 started');
  expect(ev('node.restarted', {}).text).toBe('Restarted');
  expect(ev('node.restarted', { unclean: 1 }).text).toBe('Restarted after an unclean stop');
  expect(ev('lists.refreshed', { rulesDelta: 1250 }).text).toBe('Blocklists refreshed (1,250 blocked names)');
  expect(ev('rollout.stage', { version: '1.2', stage: 'promoted' }).text).toBe('Rollout of 1.2: promoted');
  expect(ev('rollout.stage', { version: '1.2', stage: 'unpinned' }).text).toBe('Rollout of 1.2: unpinned');
  expect(ev('upstream.breaker', { upstream: 'quad-one', state: 'open' }).text).toBe('Upstream quad-one is benched');
  expect(ev('upstream.breaker', { upstream: 'quad-one', state: 'half_open' }).text).toBe('Upstream quad-one is being probed');
  expect(ev('upstream.breaker', { upstream: 'quad-one', state: 'closed' }).text).toBe('Upstream quad-one is answering again');
  // A note is the user's own words; the others carry no parameters beyond the node.
  for (const kind of ['note', 'maintenance.entered', 'blocking.paused', 'cache.flushed', 'drill.started', 'a.kind.from.a.newer.server']) {
    expect(say(c(kind, { node: 'beta' }, 'the words as the server wrote them'), 'event'), kind).toEqual({ text: 'the words as the server wrote them', en: true });
  }
});

// ---- Checks

test('obs_040 api_012 every supporting check is written from its code', () => {
  const ck = (code: string, params: Record<string, number | string> = {}) => en(code, params, 'check').text;
  expect(ck('certificates_days_left', { days: 30 })).toBe('The certificate closest to expiry has 30 days left');
  expect(ck('certificates_days_left', { days: 1 })).toBe('The certificate closest to expiry has 1 day left');
  expect(ck('certificates_days_left', { days: 30, clusterDays: 200 })).toBe('The certificate closest to expiry has 30 days left (cluster: 200)');
  expect(ck('certificates_none')).toBe('No certificate to watch');
  expect(ck('lists_current')).toBe('Every list updates');
  expect(ck('lists_failing', { failing: 2, stale: 1 })).toBe('2 lists fail to update, 1 stopped changing');
  expect(ck('storage', { diskUsedPct: 61.5, openErrors: 0, writeErrors: 2, readErrors: 1 })).toBe('Fullest data disk: 61.5%; history store errors since start: 0 open, 2 write, 1 read');
  expect(ck('storage', { openErrors: 0, writeErrors: 0, readErrors: 0 })).toBe('History store errors since start: 0 open, 0 write, 0 read');
  expect(ck('listeners', { failing: 1, probes: 4 })).toBe('1 of 4 listener checks failing');
  expect(ck('telemetry_dropped', { dropped: 0 })).toBe('0 query events dropped by the analytics since start');
  expect(ck('telemetry_dropped', { dropped: 1 })).toBe('1 query event dropped by the analytics since start');
  expect(ck('alerts', { firing: 0, failing: 1, destinations: 3 })).toBe('0 firing; 1 of 3 destinations failed their last delivery');
  expect(ck('config_pinned')).toBe('The cluster is pinned: configuration changes wait');
  expect(ck('config_rollout_stuck')).toBe('No canary is online: changes reach every node without a staged rollout');
  expect(ck('config_behind', { nodes: 2 })).toBe("2 nodes behind the primary's configuration");
  expect(ck('config_git_refused')).toBe('The newest Git commit was refused');
  expect(ck('config_git_failing')).toBe("The Git source can't be read");
  expect(ck('config_ok')).toBe("Every node takes the primary's configuration");
  expect(ck('clock_offset', { offsetMs: 35, node: 'beta' })).toBe('Largest clock offset: 35 ms (beta)');
  // The code of a check and the code of a reason can be the same word: each place has its own sentence.
  expect(ck('kubernetes_stale')).toBe('The Kubernetes workload table is stale');
  expect(en('kubernetes_stale', { seconds: 600 }).text).toBe("The Kubernetes workload table hasn't updated for 10m");
  expect(ck('kubernetes_table_missing')).toBe('A resolver pod has no Kubernetes workload table from the cluster');
  expect(['certificates', 'blocklists', 'storage', 'listeners', 'telemetry', 'alerts', 'config', 'clocks', 'kubernetes', 'a-new-check'].map(checkWord)).toEqual([
    'Certificates',
    'Blocklists',
    'Storage',
    'Listeners',
    'Telemetry',
    'Alerts',
    'Configuration',
    'Clocks',
    'Kubernetes',
    'a-new-check',
  ]);
});

// ---- Notes, states, roles, missing nodes

test('obs_040 api_012 the notes, the node states and roles, and the reasons a node is missing are in words', () => {
  const note = (code: string, params: Record<string, number | string> = {}) => en(code, params, 'note').text;
  expect(note('clients_privacy', { privacyLevel: 2 })).toBe("Distinct clients aren't kept at query-log privacy level 2");
  expect(note('clients_not_recorded')).toBe("Distinct clients over time aren't recorded yet");
  expect(note('clients_not_recorded', { reason: 'no_key' })).toBe("Distinct clients aren't recorded: no privacy key is available");
  expect(note('clients_partial', { nodes: 1, of: 2 })).toBe('Counts cover 1 of 2 nodes; slots with traffic on other nodes are lower bounds');
  expect(note('clients_masked')).toBe('Counts are source addresses, not devices; recent traffic looks masked');
  expect(note('clients_at_least')).toBe('Some counts are lower bounds (at least this many distinct clients)');
  expect(note('history_older_version')).toBe('Older version: no history');
  expect(note('history_missing', { reason: 'timeout' })).toBe('History missing (no answer within 2 s)');
  expect(note('history_unavailable', { op: 'read', failures: 1 })).toBe("The history store couldn't be read");
  // A note this build doesn't know, and one without its parameters: the server's English.
  expect(say(c('a_new_note', {}, 'as the server says it'), 'note')).toEqual({ text: 'as the server says it', en: true });
  expect(say(c('clients_privacy', {}, 'as the server says it'), 'note')).toEqual({ text: 'as the server says it', en: true });
  expect(say(c('clients_not_recorded', { reason: 'future_reason' }, 'as the server says it'), 'note')).toEqual({ text: 'as the server says it', en: true });
  expect(say(c('clients_partial', { nodes: 1 }, 'as the server says it'), 'note')).toEqual({ text: 'as the server says it', en: true });
});

test('obs_041 api_012 distinct-clients counts are exact up to a dozen, about N past a dozen, and N or more when lower bounds', () => {
  expect(clientCount(null)).toBe('–');
  expect(clientCount(undefined, true)).toBe('–');
  expect(clientCount(0)).toBe('0');
  expect(clientCount(1)).toBe('1');
  expect(clientCount(12)).toBe('12');
  expect(clientCount(13)).toBe('about 13');
  expect(clientCount(50)).toBe('about 50');
  expect(clientCount(3000)).toBe('about 3,000');
  expect(clientCount(1, true)).toBe('1 or more');
  expect(clientCount(37, true)).toBe('37 or more');
  expect(clientCount(4096, true)).toBe('4,096 or more');
});

test('obs_041 api_012 clientsTile separates an earlier capped peak from an exact recent active count, and handles stale, partial, masked, 7d, privacy, and no_key states', () => {
  // Exact small counts.
  expect(clientsTile({ available: true, active: 8, peak: 12, orMore: false, windowSeconds: 300 })).toEqual({
    value: '8',
    subs: [{ text: 'now · peak 12', en: false }],
  });
  // Estimate past a dozen.
  expect(clientsTile({ available: true, active: 50, peak: 120, orMore: false, windowSeconds: 300 })).toEqual({
    value: 'about 50',
    subs: [{ text: 'now · peak about 120', en: false }],
  });
  // Earlier slot hit 4,096 cap (saturated=true, orMore=true), but newest closed slot (37) is exact.
  const seriesCap = { clients: [4096, 37, null], clientsOrMore: [true, false, false] };
  expect(clientsLowerBounds({ available: true, active: 37, peak: 4096, saturated: true, orMore: true, windowSeconds: 300 }, seriesCap)).toEqual({
    activeOrMore: false,
    peakOrMore: true,
  });
  expect(clientsTile({ available: true, active: 37, peak: 4096, saturated: true, orMore: true, windowSeconds: 300 }, seriesCap)).toEqual({
    value: 'about 37',
    subs: [{ text: 'now · peak 4,096 or more', en: false }],
  });
  // Restart or offline replica: newest slot itself is a lower bound, with clients_partial note.
  const seriesPartial = { clients: [25, 37, null], clientsOrMore: [false, true, false] };
  expect(
    clientsTile(
      {
        available: true,
        active: 37,
        peak: 37,
        orMore: true,
        windowSeconds: 300,
        note: c('clients_partial', { nodes: 1, of: 2 }),
      },
      seriesPartial,
    ),
  ).toEqual({
    value: '37 or more',
    subs: [
      { text: 'now · peak 37 or more', en: false },
      { text: 'Counts cover 1 of 2 nodes; slots with traffic on other nodes are lower bounds', en: false },
    ],
  });
  // Stale last slot (> 15 min old): active is null, peak stays.
  expect(clientsTile({ available: true, active: null, peak: 42, orMore: false, windowSeconds: 300 })).toEqual({
    value: '–',
    subs: [{ text: 'none in last 15 min · peak about 42', en: false }],
  });
  // Masked traffic keeps the count and says addresses, not devices.
  expect(clientsTile({ available: true, active: 3, peak: 3, masked: true, orMore: false, note: c('clients_masked') })).toEqual({
    value: '3',
    subs: [
      { text: 'now · peak 3', en: false },
      { text: 'addresses, not devices', en: false },
    ],
  });
  // 7d multi-node: falls back to signal orMore with clients_at_least.
  expect(clientsTile({ available: true, active: 50, peak: 120, orMore: true, windowSeconds: 3600, note: c('clients_at_least') })).toEqual({
    value: '50 or more',
    subs: [
      { text: 'now · peak 120 or more', en: false },
      { text: 'Some counts are lower bounds (at least this many distinct clients)', en: false },
    ],
  });
  // Unavailable: privacy level 2 and no privacy key.
  expect(clientsTile({ available: false, note: c('clients_privacy', { privacyLevel: 2 }) })).toEqual({
    value: '–',
    subs: [{ text: "Distinct clients aren't kept at query-log privacy level 2", en: false }],
  });
  expect(clientsTile({ available: false, note: c('clients_not_recorded', { reason: 'no_key' }) })).toEqual({
    value: '–',
    subs: [{ text: "Distinct clients aren't recorded: no privacy key is available", en: false }],
  });
});

test('obs_040 api_012 the notes, node states and roles helper words are covered', () => {
  expect(['answering', 'reachable', 'not_answering', 'unreachable', 'no_contact', 'maintenance', 'left', 'a_new_state'].map(stateWord)).toEqual([
    'Answering',
    'Reachable',
    'Not answering',
    'Not heard from by any node',
    'Link problem',
    'In maintenance',
    'Left',
    'a_new_state',
  ]);
  expect(stateHint('unreachable')).toBe('Nothing says whether it answers DNS');
  expect(stateHint('answering')).toBeUndefined();
  expect(['primary', 'replica', 'resolver', 'witness', 'standalone', 'a_new_role'].map(roleWord)).toEqual(['primary', 'replica', 'resolver pod', 'witness', 'standalone', 'a_new_role']);
  expect(['not_connected', 'timeout', 'refused', 'too_large', 'older_version', 'error', 'a_new_reason'].map(missingWord)).toEqual([
    'not connected',
    'no answer within 2 s',
    'too many reads waiting',
    'answer too large',
    'older version',
    'error',
    'a_new_reason',
  ]);
});

test('obs_040 api_012 a code the page does not know, and a sentence without its parameters, are the server English as given', () => {
  for (const place of ['status', 'event', 'check', 'note'] as Place[]) {
    expect(say(c('a_code_from_a_newer_server', { x: 1 }, 'the newer server says this'), place), place).toEqual({ text: 'the newer server says this', en: true });
  }
  // A node on an older version sends a reason without `params`.
  expect(say({ code: 'servfail_rate', text: 'from an older node' }, 'status')).toEqual({ text: 'from an older node', en: true });
  expect(say(c('upstream_down', { upstream: 'quad-one' }, 'no state'), 'status')).toEqual({ text: 'no state', en: true });
  expect(say(c('upstream_down', { upstream: 'quad-one', state: 'a_new_state' }, 'a state it does not know'), 'status')).toEqual({ text: 'a state it does not know', en: true });
  // A summary's event has a text and no code.
  expect(say({ code: null, text: 'a summary sentence' }, 'event')).toEqual({ text: 'a summary sentence', en: true });
  // Names that are also properties of an object are not codes.
  for (const code of ['constructor', '__proto__', 'toString', 'hasOwnProperty']) expect(say(c(code, {}, 'plain'), 'status').en, code).toBe(true);
});

// ---- Estimates: the upper edge of a latency bucket

test('obs_040 api_012 a percentile is an estimate, with no more digits than a bucket edge has', () => {
  const edges: [number, string][] = [
    [0.05, '≈ 50 µs'],
    [0.1, '≈ 100 µs'],
    [0.25, '≈ 250 µs'],
    [0.5, '≈ 500 µs'],
    [1, '≈ 1 ms'],
    [2.5, '≈ 2.5 ms'],
    [5, '≈ 5 ms'],
    [10, '≈ 10 ms'],
    [25, '≈ 25 ms'],
    [50, '≈ 50 ms'],
    [100, '≈ 100 ms'],
    [250, '≈ 250 ms'],
    [500, '≈ 500 ms'],
    [1000, '≈ 1 s'],
    [2500, '≈ 2.5 s'],
    [5000, '5 s or more'],
  ];
  for (const [ms, text] of edges) expect(estimate(ms), String(ms)).toBe(text);
  // 5000 and over is "5 s or more", with no ≈; nothing here has a longer tail than one decimal; no data is a dash.
  expect(estimate(60_000)).toBe('5 s or more');
  expect(estimate(3.14159)).toBe('≈ 3.1 ms');
  expect(estimate(0.0504)).toBe('≈ 50 µs');
  expect(estimate(null)).toBe('–');
  expect(estimate(undefined)).toBe('–');
});

// ---- The guard: the sentences against the running guide

/** The rows of the table "Reasons and their parameters": code -> the parameters its row names. */
function guideRows(): Map<string, string[]> {
  const doc = readFileSync(resolve(UI, '../docs/running/web-ui-api-and-agents.md'), 'utf8');
  const start = doc.indexOf('**Reasons and their parameters.**');
  expect(start, 'the section is in the running guide').toBeGreaterThan(0);
  const rows = new Map<string, string[]>();
  for (const line of doc.slice(start).split('\n')) {
    // The section ends at the next heading (other tables follow, with codes of their own).
    if (/^#{1,6} /.test(line)) break;
    const m = /^\|\s*`([a-z_]+)`\s*\|[^|]*\|(.*)\|\s*$/.exec(line);
    if (!m) continue;
    // The names are the backticked words outside parentheses: what is inside them explains a name or lists its values.
    let flat = m[2];
    while (/\([^()]*\)/.test(flat)) flat = flat.replace(/\([^()]*\)/g, '');
    rows.set(m[1], [...flat.matchAll(/`([A-Za-z]+)`/g)].map((x) => x[1]));
  }
  return rows;
}

/** A parameter object that says which names a sentence read, and gives each a value of any sort (the words of the table's cells). */
function probe(names: string[], values: Record<string, string | number>) {
  const read = new Set<string>();
  const p = new Proxy({} as Record<string, string | number>, {
    get: (_t, k) => {
      if (typeof k !== 'string') return undefined;
      read.add(k);
      return names.includes(k) || k === 'node' ? (values[k] ?? 7) : undefined;
    },
  });
  return { p, read };
}

const VARIANTS: Record<string, string | number>[] = [
  {},
  { state: 'open' },
  { state: 'half_open' },
  { cause: 'not_bound' },
  { cause: 'probes_fail' },
  { kind: 'listener' },
  { kind: 'web_ui' },
  { kind: 'target' },
  { objective: 'availability', alert: 'fast' },
  { objective: 'availability', alert: 'slow' },
  { objective: 'latency', alert: 'fast' },
  { objective: 'latency', alert: 'slow' },
  { op: 'open' },
  { op: 'write' },
  { op: 'read' },
];

test('obs_040 api_012 the running guide and the page agree on every health reason: each code has a sentence and reads only the parameters of its row', () => {
  const rows = guideRows();
  expect(rows.size, 'the guide lists the reasons').toBeGreaterThanOrEqual(18);
  for (const [code, names] of rows) {
    let sentence = false;
    for (const v of VARIANTS) {
      const { p, read } = probe(names, v);
      if (sayReason(code, p)) sentence = true;
      // `node` is in every headline and detail sentence beside the row's own parameters.
      const extra = [...read].filter((k) => !names.includes(k) && k !== 'node');
      expect(extra, `${code}: reads a parameter its row of the guide does not have`).toEqual([]);
    }
    expect(sentence, `${code}: the page has a sentence for the code`).toBe(true);
  }
});

test('obs_040 the table of the running guide is read as it is written (a changed table cannot make the guard vacuous)', () => {
  const rows = guideRows();
  expect(rows.get('servfail_rate')).toEqual(['pct', 'total']);
  expect(rows.get('not_serving')).toEqual(['cause', 'listeners']);
  expect(rows.get('slo_burn')).toEqual(['objective', 'alert']);
  expect(rows.get('history_unavailable')).toEqual(['op', 'failures']);
  expect(rows.get('cluster_pinned')).toEqual(['version', 'since', 'by', 'reason']);
});

// ---- No markup from the server

function files(dir: string): string[] {
  return readdirSync(dir, { withFileTypes: true }).flatMap((e) => (e.isDirectory() ? files(join(dir, e.name)) : [join(dir, e.name)]));
}

/** The page, its files, and the chart that draws the names. */
const SHOWN = [join(UI, 'src/pages/ServiceHealth.svelte'), join(UI, 'src/lib/dash/SmoothChart.svelte'), join(UI, 'src/lib/dash/smooth.ts'), ...files(join(UI, 'src/lib/health'))];

/** What writes markup, runs text, sets a style, or builds an address from data. */
const SINKS: [string, RegExp][] = [
  ['{@html', /\{@html/],
  ['innerHTML, outerHTML, insertAdjacentHTML, createContextualFragment or srcdoc', /\binnerHTML\b|\bouterHTML\b|\binsertAdjacentHTML\b|\bcreateContextualFragment\b|\bsrcdoc\b/],
  ['document.write', /document\.write\b/],
  ['eval or new Function', /\beval\s*\(|new Function\b/],
  ['a style attribute or setAttribute("style")', /\sstyle=|setAttribute\(\s*['"]style/],
  ['an href or src given by an expression (the page passes links through appLink, as {href})', /\b(?:href|src)=\{/],
  ['an address built from a template literal', /[`'"]#\/\$\{/],
];

test('obs_040 api_012 the page, its files and the chart write no markup, run no text and build no address from data', () => {
  expect(SHOWN.length).toBeGreaterThanOrEqual(10);
  for (const f of SHOWN) {
    const text = readFileSync(f, 'utf8');
    for (const [what, re] of SINKS) expect(re.test(text), `${f} has ${what}`).toBe(false);
  }
});

test('obs_040 api_012 the chart follows a marker link only through the one rule for links', () => {
  const chart = readFileSync(join(UI, 'src/lib/dash/SmoothChart.svelte'), 'utf8');
  expect(chart).toContain('appLink(');
  for (const m of chart.matchAll(/location\.(?:hash|href)\s*=|window\.open\(/g)) {
    // Every place the chart moves the address is in the function that asked appLink first.
    const before = chart.slice(Math.max(0, (m.index ?? 0) - 200), m.index);
    expect(before, 'a marker link is checked before it is followed').toContain('appLink(');
  }
});
