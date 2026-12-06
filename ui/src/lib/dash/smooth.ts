// Dashboard lab — calming a time series for display: fewer, wider buckets (sums stay exact for
// the interval they cover), no half-filled bucket at the newest edge.
import { clock, monthDay } from '../format';
import { tr } from '../i18n';

const { t } = tr('smooth');

export interface RawSeries {
  /** What the series is (a status, a group's name): what the chart keys it by. REQ: API-012 — the
   * `label` is display text only. */
  key: string;
  label: string;
  /** REQ: OBS-040 — the label is a name a person gave (a node, an upstream): data, shown with `translate="no"`. */
  named?: boolean;
  /** A CSS variable name (`--s-blocked`) or a color. */
  color: string;
  /** One value per source bucket. REQ: OBS-040 — `null` is a bucket nobody has data for: it is never
   * drawn or listed as 0 (a bucket past the end of a short array is still counted as 0, as before). */
  values: (number | null)[];
  /** A ratio series: `values` are numerators and `den` the denominators; shown as a percentage. */
  den?: (number | null)[];
  /** REQ: OBS-041 (ADR-227) — parallel to `values`: true where the bucket is a lower bound ("N or more"). */
  orMore?: boolean[];
}

export interface Shown extends RawSeries {
  /** What the chart draws and the tooltip says, per bucket; `null`: no data for it. */
  shown: (number | null)[];
  /** REQ: OBS-041 — per shown bucket: true when any source bucket in it was a lower bound. */
  orMore?: boolean[];
  /** The whole range: a sum, or a percentage for a ratio (a bucket with no data is left out). */
  total: number;
}

export interface Binned {
  times: number[];
  /** Seconds each bucket covers. */
  span: number;
  series: Shown[];
}

/** The sum of the source buckets `i` to `i + f - 1` of `v`, or `null` when none of them has data. A bucket past
 * the end of the array counts as 0, as it always did for the plain arrays a chart is given. */
function groupSum(v: (number | null)[] | undefined, i: number, f: number): number | null {
  let sum = 0;
  let any = false;
  for (let j = i; j < i + f; j++) {
    const x = v?.[j];
    if (x === null) continue;
    sum += x ?? 0;
    any = true;
  }
  return any ? sum : null;
}

export function rebucket(times: number[], series: RawSeries[], maxPts: number): Binned {
  const step = times.length > 1 ? times[1] - times[0] : 60;
  // The newest source bucket is still filling: leave it out so the line doesn't dip at the edge.
  const end = times.length > 3 ? times.length - 1 : times.length;
  const f = Math.max(1, Math.ceil(end / Math.max(8, maxPts)));
  // Group from the newest end, so every shown bucket is full; the oldest leftovers are dropped.
  const first = end % f;
  const out: Binned = { times: [], span: f * step, series: [] };
  for (let i = first; i < end; i += f) out.times.push(times[i]);
  for (const s of series) {
    // REQ: OBS-040 — a bucket is no data (`null`) only when every source bucket in it is: a sum counts the others.
    const values: (number | null)[] = [];
    const den: (number | null)[] | undefined = s.den ? [] : undefined;
    const orMore: boolean[] | undefined = s.orMore ? [] : undefined;
    for (let i = first; i < end; i += f) {
      values.push(groupSum(s.values, i, f));
      den?.push(groupSum(s.den, i, f));
      if (orMore && s.orMore) {
        let any = false;
        for (let j = i; j < i + f; j++) if (s.orMore[j]) any = true;
        orMore.push(any);
      }
    }
    const share = (v: number | null, d: number | null | undefined) => (v == null || d == null ? null : d > 0 ? (v / d) * 100 : 0);
    const shown = den ? values.map((v, k) => share(v, den[k])) : values;
    // The range's total: the buckets that have data (for a share, both its parts), never a 0 made of nothing.
    let sum = 0;
    let dsum = 0;
    values.forEach((v, k) => {
      if (v == null || (den && den[k] == null)) return;
      sum += v;
      dsum += den?.[k] ?? 0;
    });
    out.series.push({ ...s, values, den, orMore, shown, total: den ? (dsum > 0 ? (sum / dsum) * 100 : 0) : sum });
  }
  return out;
}

/** "05:47:00 PM · 17 s": the start and how long the bucket is, for a tooltip with little room. */
export function bucketStart(start: number, span: number, multiDay: boolean): string {
  const time = clock(start, span < 60);
  const day = multiDay ? `${monthDay(start)}, ` : '';
  const len = span < 60 ? t('{n} s', { n: span }) : span < 3600 ? t('{n} min', { n: Math.round(span / 60) }) : t('{n} h', { n: Math.round(span / 3600) });
  return `${day}${time} · ${len}`;
}

/** "05:47 PM – 05:48 PM", with the date when the range spans days. */
export function bucketLabel(start: number, span: number, multiDay: boolean): string {
  const withSec = span < 60;
  const day = multiDay ? `${monthDay(start)}, ` : '';
  if (span >= 3600) return `${day}${clock(start, withSec)}`;
  return `${day}${clock(start, withSec)} – ${clock(start + span, withSec)}`;
}
