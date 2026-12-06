// REQ: API-005, OBS-040 — the pure parts of the Service health page and of the chart it shares with the Dashboard, without a
// browser: how a chart's series are binned (`rebucket`: a number as before, a bucket with no data kept as no data), and the
// shapes the page draws from an overview. Like 5-markers.spec.ts, it needs no server.
import { expect, test } from '@playwright/test';
import { rebucket, type RawSeries } from '../../src/lib/dash/smooth';
import { RANGES, estimateParts, firstBucket, levelTone, nowAndPeak, nowAndPeakClients, normaliseEvents, padBool, padNull, parseRange, planSeries, readAnswer, scrub, shareSeries, stateTone, sumSeries, upstreamKey } from '../../src/lib/health/shape';
import { registerRoutes } from '../../src/lib/routes';
import { coded, event, node, overview, summary, upstream } from './health-fixtures';

/** `n` buckets of one minute from a fixed start. */
const minutes = (n: number) => Array.from({ length: n }, (_, i) => 1_790_000_040 + i * 60);
const series = (values: (number | null)[], extra: Partial<RawSeries> = {}): RawSeries => ({ key: 'a', label: 'A', color: '--s-forwarded', values, ...extra });

// ---- Numbers: the Dashboard's charts bin exactly as they did before the chart learned about missing data.

test('api_005 obs_040 rebucket of plain numbers: one bucket each, the newest (filling) one left out', () => {
  const t = minutes(10);
  const out = rebucket(t, [series([1, 2, 3, 4, 5, 6, 7, 8, 9, 10])], 100);
  expect(out.times).toEqual(t.slice(0, 9));
  expect(out.span).toBe(60);
  expect(out.series[0].shown).toEqual([1, 2, 3, 4, 5, 6, 7, 8, 9]);
  expect(out.series[0].values).toEqual([1, 2, 3, 4, 5, 6, 7, 8, 9]);
  expect(out.series[0].total).toBe(45);
});

test('api_005 obs_040 rebucket of plain numbers: wider buckets are sums, grouped from the newest end', () => {
  const t = minutes(30);
  const out = rebucket(t, [series(Array.from({ length: 30 }, () => 2))], 8);
  // 29 closed buckets in groups of 4: the oldest leftover (1) is dropped, seven groups remain.
  expect(out.span).toBe(240);
  expect(out.times).toEqual([1, 5, 9, 13, 17, 21, 25].map((i) => t[i]));
  expect(out.series[0].shown).toEqual([8, 8, 8, 8, 8, 8, 8]);
  expect(out.series[0].total).toBe(56);
});

test('api_005 obs_040 rebucket of plain numbers: a ratio is a share of its denominators, 0 where there are none', () => {
  const t = minutes(5);
  const out = rebucket(t, [series([1, 2, 0, 4, 99], { den: [10, 20, 0, 40, 999] })], 100);
  expect(out.series[0].shown).toEqual([10, 10, 0, 10]);
  expect(out.series[0].total).toBe(10);
});

test('api_005 obs_040 rebucket of plain numbers: an array shorter than the times counts the missing buckets as 0, as before', () => {
  const out = rebucket(minutes(6), [series([5, 5])], 100);
  expect(out.series[0].shown).toEqual([5, 5, 0, 0, 0]);
  expect(out.series[0].total).toBe(10);
});

// ---- Missing data: a bucket that is null is never turned into a 0.

test('api_005 obs_040 rebucket keeps a bucket with no data as no data and leaves it out of the total', () => {
  const out = rebucket(minutes(5), [series([1, null, 3, 4, 5])], 100);
  expect(out.series[0].shown).toEqual([1, null, 3, 4]);
  expect(out.series[0].total).toBe(8);
});

test('api_005 obs_040 rebucket: a wider bucket is no data only when every bucket in it has none, and a sum counts the others', () => {
  // 17 closed-and-filling buckets, 16 closed, in pairs: (null, 4) (null, null) (1, 2) then zeros.
  const values = [null, 4, null, null, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 9];
  const out = rebucket(minutes(17), [series(values)], 8);
  expect(out.span).toBe(120);
  expect(out.series[0].shown.slice(0, 3)).toEqual([4, null, 3]);
  expect(out.series[0].total).toBe(7);
});

test('api_005 obs_040 rebucket: a series with no data at all is no data in every bucket, with a total of 0', () => {
  const out = rebucket(minutes(6), [series([null, null, null, null, null, null])], 100);
  expect(out.series[0].shown).toEqual([null, null, null, null, null]);
  expect(out.series[0].total).toBe(0);
});

test('api_005 obs_040 rebucket: a share is no data where its numerators or its denominators are, and a zero where there were no answers', () => {
  const t = minutes(6);
  const out = rebucket(
    t,
    [series([1, null, 2, 3, 0, 7], { den: [10, 10, null, 30, 0, 70] })],
    100,
  );
  // bucket 0: 10%; 1: numerator unknown; 2: denominator unknown; 3: 10%; 4: no answers at all is 0 (a real zero).
  expect(out.series[0].shown).toEqual([10, null, null, 10, 0]);
  // Over the range: the buckets that have both a numerator and a denominator.
  expect(out.series[0].total).toBeCloseTo((1 + 3 + 0) / (10 + 30 + 0) * 100, 6);
});

test('api_005 obs_040 rebucket keeps each series apart and leaves the input alone', () => {
  const a = series([1, null, 3, 4, 5], { key: 'a' });
  const b = series([null, null, null, null, null], { key: 'b' });
  const snapshot = JSON.stringify([a, b]);
  const out = rebucket(minutes(5), [a, b], 100);
  expect(out.series.map((s) => s.key)).toEqual(['a', 'b']);
  expect(out.series[1].shown).toEqual([null, null, null, null]);
  expect(JSON.stringify([a, b])).toBe(snapshot);
});

// ---- The shapes the Service health page draws (lib/health/shape.ts)

test('obs_040 the range is one of four, and anything else is 6 h', () => {
  expect(RANGES).toEqual(['1h', '6h', '24h', '7d']);
  for (const r of RANGES) expect(parseRange(r)).toBe(r);
  for (const bad of [null, undefined, '', '2h', '6H', '6h ', '__proto__', 'constructor']) expect(parseRange(bad as string | null)).toBe('6h');
});

test('obs_040 an answer is a full overview, or a summary of its verdict; anything else is no answer', () => {
  const full = readAnswer(overview());
  expect(full?.kind).toBe('full');
  expect(readAnswer(summary())?.kind).toBe('summary');
  // `detail: 'full'` with the series, nodes or times missing is read as a summary.
  for (const cut of ['times', 'series', 'nodes'] as const) {
    const o = { ...overview() } as Record<string, unknown>;
    delete o[cut];
    expect(readAnswer(o)?.kind, `no ${cut}`).toBe('summary');
  }
  // A summary says so, even if it has the rest.
  expect(readAnswer({ ...overview(), detail: 'summary' })?.kind).toBe('summary');
  // No verdict or no signals: not an overview.
  const o = overview() as unknown as Record<string, unknown>;
  expect(readAnswer({ ...o, status: undefined })).toBeNull();
  expect(readAnswer({ ...o, signals: undefined })).toBeNull();
  for (const bad of [null, undefined, 3, 'x', [], {}]) expect(readAnswer(bad)).toBeNull();
  // Nodes that didn't answer may be absent in a build that sends none.
  const m = { ...overview() } as Record<string, unknown>;
  delete m.missingNodes;
  expect(readAnswer(m)?.common.missingNodes).toEqual([]);
});

test('obs_040 the changes of a full answer and of a summary come out in one shape, and only a link into the web UI is kept', () => {
  registerRoutes(['/', '/settings']);
  const at = 1_790_000_100;
  const full = normaliseEvents([
    event({ kind: 'config.applied', at, text: coded('config.applied', 'x', { seq: 4, source: 'ui' }), node: 'alpha', href: '#/settings?tab=system', level: 'info' }),
    event({ kind: 'note', at: at + 1, text: coded('note', 'a user note', { node: 'beta' }), node: null, href: 'https://example.invalid/', level: 'info' }),
    event({ kind: 'upstream.breaker', at: at + 2, text: coded('upstream.breaker', 'y', { upstream: 'quad-one', state: 'closed' }), node: 'beta', href: 'javascript:alert(1)', level: 'healthy' }),
  ]);
  expect(full).toEqual([
    { tMs: at * 1000, kind: 'config.applied', level: 'info', node: 'alpha', code: 'config.applied', params: { seq: 4, source: 'ui' }, text: 'x', href: '#/settings?tab=system' },
    { tMs: (at + 1) * 1000, kind: 'note', level: 'info', node: null, code: 'note', params: { node: 'beta' }, text: 'a user note', href: null },
    { tMs: (at + 2) * 1000, kind: 'upstream.breaker', level: 'healthy', node: 'beta', code: 'upstream.breaker', params: { upstream: 'quad-one', state: 'closed' }, text: 'y', href: null },
  ]);
  // A summary's event has the time in milliseconds, the kind, the level, the node and `text.text`: no code, parameters or link.
  const s = summary({ events: [event({ kind: 'node.restarted', at, text: coded('node.restarted', 'Restarted', { unclean: 1 }), node: 'beta', level: 'degraded' })] });
  expect(normaliseEvents(s.events)).toEqual([{ tMs: at * 1000, kind: 'node.restarted', level: 'degraded', node: 'beta', code: null, params: {}, text: 'Restarted', href: null }]);
  expect(normaliseEvents(undefined)).toEqual([]);
  expect(normaliseEvents([null, 3, 'x'])).toEqual([]);
});

test('obs_040 a series is padded with no data, cut where data begins, and summed without counting a gap as 0', () => {
  expect(padNull([1, null, 3], 5)).toEqual([1, null, 3, null, null]);
  expect(padNull(undefined, 2)).toEqual([null, null]);
  expect(padNull([1, 2, 3, 4], 2)).toEqual([1, 2]);
  const times = [1000, 1300, 1600, 1900, 2200];
  expect(firstBucket(times, 300, null)).toBe(0);
  expect(firstBucket(times, 300, undefined)).toBe(0);
  expect(firstBucket(times, 300, 1600)).toBe(2);
  // A start inside a bucket keeps that bucket; one past the end keeps nothing.
  expect(firstBucket(times, 300, 1650)).toBe(2);
  expect(firstBucket(times, 300, 9999)).toBe(5);
  expect(sumSeries([[1, null, null], [2, 5, null]], 3)).toEqual([3, 5, null]);
  expect(sumSeries([], 2)).toEqual([null, null]);
  expect(shareSeries([1, null, 2, 0], [10, 10, null, 0])).toEqual([10, null, null, 0]);
});

test('obs_040 what a screen reader hears of a chart: the newest closed bucket with data, and the highest with its time', () => {
  const times = [100, 200, 300, 400, 500];
  // The newest bucket (500) is still filling and is left out, as the chart leaves it out.
  expect(nowAndPeak([1, 9, 4, null, 99], times)).toEqual({ now: 4, peak: 9, at: 200 });
  expect(nowAndPeak([null, null, null, null, 7], times)).toBeNull();
  expect(nowAndPeak([], [])).toBeNull();
  // A chart of up to three buckets shows them all.
  expect(nowAndPeak([5, 2], [100, 200])).toEqual({ now: 2, peak: 5, at: 100 });
});

test('obs_040 a node and a level are drawn as the server says, and a word this build does not know is the neutral circle, never the octagon', () => {
  expect(['answering', 'reachable', 'not_answering', 'unreachable', 'no_contact', 'maintenance', 'left', 'something_new'].map(stateTone)).toEqual([
    'healthy',
    'healthy',
    'severe',
    'unknown',
    'degraded',
    'info',
    'unknown',
    'unknown',
  ]);
  expect(['healthy', 'degraded', 'severe', 'info', 'unknown', 'something_new', 'constructor'].map(levelTone)).toEqual(['healthy', 'degraded', 'severe', 'info', 'unknown', 'unknown', 'unknown']);
});

// ---- Folding: at most four coloured series, the rest in one grey one

const words = { other: 'Other', pods: (site: string) => `Pods (${site})` };
const row = (id: string, vals: (number | null)[], site?: string) => ({ id, label: id, values: vals, site, named: true });

test('obs_040 up to four rows are four coloured series, in row order', () => {
  const plan = planSeries([row('a', [1, 1]), row('b', [2, 2]), row('c', [3, null]), row('d', [4, 4])], 2, words);
  expect(plan.series.map((s) => [s.key, s.color])).toEqual([
    ['a', '--cat-1'],
    ['b', '--cat-2'],
    ['c', '--cat-3'],
    ['d', '--cat-4'],
  ]);
  expect(plan.colorOf).toEqual({ a: '--cat-1', b: '--cat-2', c: '--cat-3', d: '--cat-4' });
  // A name a person gave stays marked as data; a label the page makes (the grey series, a site's pods) does not.
  expect(plan.series.every((s) => s.named)).toBe(true);
  // A row with no data stays null; a short list is padded with null, never 0.
  expect(plan.series[2].values).toEqual([3, null]);
  expect(planSeries([row('a', [1])], 3, words).series[0].values).toEqual([1, null, null]);
});

test('obs_040 more than four rows: the first four are coloured and the rest are one grey series, summed without counting no data as 0', () => {
  const plan = planSeries(
    [row('a', [1, 1]), row('b', [1, 1]), row('c', [1, 1]), row('d', [1, 1]), row('e', [5, null]), row('f', [6, null]), row('g', [null, null])],
    2,
    words,
  );
  expect(plan.series.map((s) => [s.key, s.label, s.color])).toEqual([
    ['a', 'a', '--cat-1'],
    ['b', 'b', '--cat-2'],
    ['c', 'c', '--cat-3'],
    ['d', 'd', '--cat-4'],
    ['other', 'Other', '--s-other'],
  ]);
  expect(plan.series[4].values).toEqual([11, null]);
  expect(plan.colorOf.e).toBe('--s-other');
  expect(plan.colorOf.g).toBe('--s-other');
  // A single row left over keeps its own name, in grey.
  const one = planSeries([row('a', [1]), row('b', [1]), row('c', [1]), row('d', [1]), row('e', [1])], 1, words);
  expect(one.series[4]).toEqual({ key: 'e', label: 'e', color: '--s-other', values: [1], named: true });
  expect(plan.series[4].named).toBeUndefined();
});

test('obs_040 with more than four nodes the resolver pods of a site are summed first, where the first of them was', () => {
  const plan = planSeries(
    [row('p1', [1, 1]), row('a', [2, 2]), row('pod-1', [3, 3], 'k8s'), row('pod-2', [4, null], 'k8s'), row('pod-3', [5, 5], 'k8s'), row('lone', [9, 9], 'edge')],
    2,
    words,
  );
  expect(plan.series.map((s) => [s.key, s.label, s.color])).toEqual([
    ['p1', 'p1', '--cat-1'],
    ['a', 'a', '--cat-2'],
    ['pods:k8s', 'Pods (k8s)', '--cat-3'],
    ['lone', 'lone', '--cat-4'],
  ]);
  expect(plan.series[2].values).toEqual([12, 8]);
  expect(plan.series[2].named).toBeUndefined();
  expect(plan.colorOf['pod-2']).toBe('--cat-3');
  // Up to four rows, pods keep their own series.
  expect(planSeries([row('pod-1', [1], 'k8s'), row('pod-2', [1], 'k8s')], 1, words).series.map((s) => s.key)).toEqual(['pod-1', 'pod-2']);
});

test('obs_040 an upstream really named other is its own row beside the folded one', () => {
  expect(upstreamKey({ name: 'other' })).toBe('up:other');
  expect(upstreamKey({ name: 'other', folded: true })).toBe('folded');
  expect(upstreamKey({ name: 'quad-one', folded: false })).toBe('up:quad-one');
  expect(new Set([upstreamKey({ name: 'other' }), upstreamKey({ name: 'other', folded: true })]).size).toBe(2);
  // The fixtures are typed rows: a name and no more.
  expect(upstream({ name: 'other' }).name).toBe('other');
  expect(node({ id: 'n', name: 'x' }).qps).toHaveLength(72);
});

test('obs_040 the estimate keeps no more digits than a latency bucket edge has', () => {
  const parts = [0.05, 0.1, 0.25, 0.5, 1, 2.5, 5, 10, 25, 50, 100, 250, 500, 1000, 2500, 5000, 20000].map(estimateParts);
  expect(parts.map((p) => `${p.n} ${p.unit}`)).toEqual([
    '50 us',
    '100 us',
    '250 us',
    '500 us',
    '1 ms',
    '2.5 ms',
    '5 ms',
    '10 ms',
    '25 ms',
    '50 ms',
    '100 ms',
    '250 ms',
    '500 ms',
    '1 s',
    '2.5 s',
    '5 over',
    '5 over',
  ]);
});

test('obs_040 the strings of an answer lose the characters that reorder text, and nothing else', () => {
  const raw = { a: 'x\u202ey', n: ['p\u2066q\u2069', { z: 'k\u200fl\u200em\u061cn\u202a\u202b\u202c\u202d\u2067\u2068' }], num: 3, nul: null, yes: true, ok: 'café 你好 العربية' };
  const out = scrub(raw);
  expect(out).toEqual({ a: 'xy', n: ['pq', { z: 'klmn' }], num: 3, nul: null, yes: true, ok: raw.ok });
  // The input is left as it was.
  expect(raw.a).toBe('x\u202ey');
  // An answer read for the page is scrubbed in every place a name or a sentence can be: a row, a change, a reason's parameter.
  const o = overview({
    events: [event({ kind: 'a.kind', at: 1_790_000_100, text: coded('a.kind', 'v\u202ew', { upstream: 'q\u202ex' }), node: 'n\u2067m' })],
    headline: coded('upstream_down', 'h\u202ei', { upstream: 'u\u202ev', state: 'open' }),
  });
  (o.nodes ?? [])[0].name = 'a\u202eb';
  const a = readAnswer(o);
  expect(a?.kind).toBe('full');
  if (a?.kind === 'full') expect(a.o.nodes?.[0].name).toBe('ab');
  expect(a?.events[0]).toMatchObject({ text: 'vw', node: 'nm', params: { upstream: 'qx' } });
  expect(a?.common.status.headline.params).toMatchObject({ upstream: 'uv' });
  expect(a?.common.status.headline.text).toBe('hi');
});

test('obs_041 rebucket preserves and ORs per-bucket orMore flags, and nowAndPeakClients tracks lower-bound flags', () => {
  const t = minutes(6);
  const s = series([10, 20, 30, 40, 50, 60], { orMore: [false, true, false, false, true, false] });
  const one = rebucket(t, [s], 100);
  expect(one.series[0].orMore).toEqual([false, true, false, false, true]);
  const wide = rebucket(minutes(10), [series([1, 2, 3, 4, 5, 6, 7, 8, 9, 10], { orMore: [false, false, true, false, false, false, false, false, false, false] })], 4);
  expect(wide.series[0].orMore?.some(Boolean)).toBe(true);
  expect(padBool([true], 3)).toEqual([true, false, false]);
  expect(padBool(undefined, 2)).toEqual([false, false]);
  expect(nowAndPeakClients([10, 50, 50, 20, 99], [false, false, true, false, false], t.slice(0, 5))).toEqual({
    now: 20,
    nowOrMore: false,
    peak: 50,
    peakOrMore: true,
    at: t[2],
  });
});
