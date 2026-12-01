// REQ: API-005, OBS-040 — the pure parts of the Service health page and of the chart it shares with the Dashboard, without a
// browser: how a chart's series are binned (`rebucket`: a number as before, a bucket with no data kept as no data).
// Like 5-markers.spec.ts, it needs no server.
import { expect, test } from '@playwright/test';
import { rebucket, type RawSeries } from '../../src/lib/dash/smooth';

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
