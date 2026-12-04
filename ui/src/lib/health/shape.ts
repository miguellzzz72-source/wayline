// REQ: OBS-040, OBS-045 (ADR-225) — what the Service health page draws, worked out from one overview answer: which of the two
// shapes it is (the full overview or a summary), its events in one shape, the series a chart gets (trimmed to where data begins,
// a bucket with no data kept as `null`), the rows folded into at most four coloured series, and the sentence a screen reader
// hears for a chart. Pure: no text of its own (the page and `says.ts` say the words), no `Intl`, no state. The page adds no
// health model of its own: every level, tone and verdict comes from a field the server sent.
import type { S } from '../api';
import { clock, monthDay } from '../format';
import { appLink } from '../routes';

export const RANGES = ['1h', '6h', '24h', '7d'] as const;
export type Range = (typeof RANGES)[number];

/** The range a hash holds: anything but the four is `6h`. */
export const parseRange = (v: string | null | undefined): Range => RANGES.find((r) => r === v) ?? '6h';

export type Overview = S['HealthOverview'];
export type Param = number | string;

/** A change in the range, the same whichever shape it came in (a summary's has no code, parameters or link). */
export interface Ev {
  tMs: number;
  kind: string;
  level: string;
  node: string | null;
  /** The code and parameters of a full answer's sentence; none in a summary's. */
  code: string | null;
  params: Readonly<Record<string, Param>>;
  /** The server's English sentence. */
  text: string;
  /** A link into this web UI (`#/…`), never anything else. */
  href: string | null;
}

/** The fields a summary and the full overview share; the rest of an overview is read only when `kind` is `full`. */
type Shared = 'range' | 'generatedUnixSeconds' | 'fromUnixSeconds' | 'toUnixSeconds' | 'stepSeconds' | 'status' | 'signals' | 'missingNodes';
export type Common = Pick<S['HealthOverview'], Shared | 'collectingSinceUnixSeconds'>;

// Both shapes carry the shared fields with the same types: a change to either in the contract stops the build here.
type Same<A, B> = [A] extends [B] ? ([B] extends [A] ? true : never) : never;
export const SHARED_FIELDS_AGREE: Same<Pick<S['HealthSummary'], Shared>, Pick<S['HealthOverview'], Shared>> = true;

/** What the page holds for a range. */
export type Answer =
  | { kind: 'full'; o: Overview; common: Common; events: Ev[] }
  | { kind: 'summary'; common: Common; events: Ev[] };

const isObj = (v: unknown): v is Record<string, unknown> => v !== null && typeof v === 'object' && !Array.isArray(v);
const num = (v: unknown, or = 0): number => (typeof v === 'number' && Number.isFinite(v) ? v : or);

function paramsOf(v: unknown): Record<string, Param> {
  const out: Record<string, Param> = {};
  if (!isObj(v)) return out;
  for (const [k, x] of Object.entries(v)) if (typeof x === 'number' || typeof x === 'string') out[k] = x;
  return out;
}

/** Events from either shape: a full answer's (`t`, `tUnixMs`, `text` with a code) or a summary's (`tUnixMs`, `text.text`). */
export function normaliseEvents(raw: unknown): Ev[] {
  if (!Array.isArray(raw)) return [];
  const out: Ev[] = [];
  for (const e of raw) {
    if (!isObj(e)) continue;
    const text = isObj(e.text) ? e.text : {};
    const href = appLink(typeof e.href === 'string' ? e.href : null);
    out.push({
      tMs: num(e.tUnixMs),
      kind: typeof e.kind === 'string' ? e.kind : '',
      level: typeof e.level === 'string' ? e.level : 'info',
      node: typeof e.node === 'string' && e.node !== '' ? e.node : null,
      code: typeof text.code === 'string' ? text.code : null,
      params: paramsOf(text.params),
      text: typeof text.text === 'string' ? text.text : '',
      href,
    });
  }
  return out;
}

/** The characters that reorder text: the marks, the embeddings and overrides, and the isolates. */
const BIDI = /[\u200e\u200f\u061c\u202a-\u202e\u2066-\u2069]/g;

/** A copy of an answer with the characters that reorder text taken out of every string: a name shown on this page reads in order. */
export function scrub<T>(v: T): T {
  if (typeof v === 'string') return v.replace(BIDI, '') as T;
  if (Array.isArray(v)) return v.map(scrub) as T;
  if (isObj(v)) return Object.fromEntries(Object.entries(v).map(([k, x]) => [k, scrub(x)])) as T;
  return v;
}

/**
 * The answer as the page reads it, or `null` when it is not an overview at all (no verdict or no signals). A full overview
 * has `detail: 'full'` with its times, series and node rows; one that lacks them, or says it is a summary, is read as a summary:
 * the verdict, the signals, the partial notice and the changes, and nothing else.
 */
export function readAnswer(given: unknown): Answer | null {
  const raw = scrub(given);
  if (!isObj(raw) || !isObj(raw.status) || !isObj(raw.signals)) return null;
  const common = raw as unknown as Common;
  if (!isObj(raw.status.headline) || !Array.isArray(raw.missingNodes ?? [])) return null;
  const events = normaliseEvents(raw.events);
  const full = raw.detail === 'full' && Array.isArray(raw.times) && isObj(raw.series) && Array.isArray(raw.nodes);
  if (!full) return { kind: 'summary', common: { ...common, missingNodes: common.missingNodes ?? [] }, events };
  return { kind: 'full', o: raw as unknown as Overview, common: { ...common, missingNodes: common.missingNodes ?? [] }, events };
}

// ---- Time

/** "3:40 PM" today, "Nov 24 3:40 PM" on another day: the page's own times (a range of 7 days spans several). */
export function when(unix: number): string {
  const same = new Date(unix * 1000).toDateString() === new Date().toDateString();
  return same ? clock(unix) : `${monthDay(unix)} ${clock(unix)}`;
}

// ---- Series

/** `values` with `null` where it has nothing: padded or cut to `n` buckets (a node whose part didn't arrive has an empty list). */
export function padNull(values: readonly (number | null)[] | undefined, n: number): (number | null)[] {
  return Array.from({ length: n }, (_, i) => values?.[i] ?? null);
}

/** REQ: OBS-041 — `values` padded or cut to `n` booleans, defaulting to `false`. */
export function padBool(values: readonly boolean[] | undefined, n: number): boolean[] {
  return Array.from({ length: n }, (_, i) => !!values?.[i]);
}

/** The first bucket to draw: leading buckets before `collectingSince` have no data on any node and are never drawn. */
export function firstBucket(times: readonly number[], step: number, collectingSince: number | null | undefined): number {
  if (collectingSince == null) return 0;
  const i = times.findIndex((t) => t + step > collectingSince);
  return i < 0 ? times.length : i;
}

/** The sum of the series' buckets: `null` where every one of them is `null` (a sum counts the others). */
export function sumSeries(list: readonly (readonly (number | null)[])[], n: number): (number | null)[] {
  return Array.from({ length: n }, (_, i) => {
    let sum = 0;
    let any = false;
    for (const s of list) {
      const v = s[i];
      if (v == null) continue;
      sum += v;
      any = true;
    }
    return any ? sum : null;
  });
}

/** Whether a series has a bucket with data. */
export const hasData = (v: readonly (number | null)[] | undefined): boolean => !!v && v.some((x) => x != null);

/** Whether any of the buckets has a value above zero (a cause that never happened is not drawn). */
export const hasSome = (v: readonly (number | null)[] | undefined): boolean => !!v && v.some((x) => x != null && x > 0);

/** `values[i] / den[i] * 100`, `null` where either is, 0 where there were no answers. */
export function shareSeries(values: readonly (number | null)[], den: readonly (number | null)[]): (number | null)[] {
  return values.map((v, i) => (v == null || den[i] == null ? null : (den[i] as number) > 0 ? (v / (den[i] as number)) * 100 : 0));
}

/**
 * What a chart says to a screen reader: the newest closed bucket that has data, and the highest with its time. The newest
 * bucket is still filling and the chart leaves it out (as `rebucket` does).
 */
export function nowAndPeak(values: readonly (number | null)[], times: readonly number[]): { now: number; peak: number; at: number } | null {
  const end = values.length > 3 ? values.length - 1 : values.length;
  let now: number | null = null;
  let peak: { v: number; i: number } | null = null;
  for (let i = 0; i < end; i++) {
    const v = values[i];
    if (v == null) continue;
    now = v;
    if (peak === null || v > peak.v) peak = { v, i };
  }
  return now === null || peak === null ? null : { now, peak: peak.v, at: times[peak.i] };
}

/**
 * REQ: OBS-041 — like `nowAndPeak`, carrying whether the newest closed bucket and the peak
 * bucket are lower bounds (`clientsOrMore`), for the Active clients chart's screen-reader summary.
 */
export function nowAndPeakClients(
  values: readonly (number | null)[],
  orMore: readonly boolean[],
  times: readonly number[],
): { now: number; nowOrMore: boolean; peak: number; peakOrMore: boolean; at: number } | null {
  const end = values.length > 3 ? values.length - 1 : values.length;
  let now: { v: number; orMore: boolean } | null = null;
  let peak: { v: number; i: number; orMore: boolean } | null = null;
  for (let i = 0; i < end; i++) {
    const v = values[i];
    if (v == null) continue;
    const om = !!orMore[i];
    now = { v, orMore: om };
    if (peak === null || v > peak.v || (v === peak.v && om)) peak = { v, i, orMore: om };
  }
  return now === null || peak === null
    ? null
    : { now: now.v, nowOrMore: now.orMore, peak: peak.v, peakOrMore: peak.orMore, at: times[peak.i] };
}

// ---- Rows folded into at most four coloured series

export interface Entry {
  id: string;
  label: string;
  values: (number | null)[];
  /** The site of a resolver pod: with more than four rows the pods of a site are summed into one entry. */
  site?: string;
  /** The label is a name given by a person (a node, an upstream): data, never translated. */
  named?: boolean;
}

export interface Plan {
  series: { key: string; label: string; color: string; values: (number | null)[]; named?: boolean }[];
  /** The colour of the series each row's numbers are in: the row's identity dot. */
  colorOf: Record<string, string>;
}

/** The identity colours, in row order; a fifth row and the rest are summed into one grey series. */
export const IDENTITY = ['--cat-1', '--cat-2', '--cat-3', '--cat-4'] as const;
export const OTHER_COLOR = '--s-other';

/**
 * REQ: OBS-040 — at most four coloured series (`--cat-1` to `--cat-4`, in row order): the rest are summed into one grey
 * series. With more than four rows, the resolver pods of one site (two or more) are first summed into one entry, placed
 * where the first of them was. The words ("Other nodes", "Resolver pods (site)") are the caller's.
 */
export function planSeries(
  entries: readonly Entry[],
  n: number,
  words: { other: string; pods: (site: string) => string },
): Plan {
  type Item = { key: string; label: string; values: (number | null)[]; ids: string[]; named?: boolean };
  let items: Item[] = entries.map((e) => ({ key: e.id, label: e.label, values: padNull(e.values, n), ids: [e.id], named: e.named }));
  if (entries.length > IDENTITY.length) {
    const sites = new Map<string, Entry[]>();
    for (const e of entries) if (e.site !== undefined) sites.set(e.site, [...(sites.get(e.site) ?? []), e]);
    const done = new Set<string>();
    items = [];
    for (const e of entries) {
      const pods = e.site === undefined ? [] : (sites.get(e.site) ?? []);
      if (pods.length < 2) {
        items.push({ key: e.id, label: e.label, values: padNull(e.values, n), ids: [e.id], named: e.named });
      } else if (!done.has(e.site as string)) {
        done.add(e.site as string);
        items.push({ key: `pods:${e.site}`, label: words.pods(e.site as string), values: sumSeries(pods.map((p) => padNull(p.values, n)), n), ids: pods.map((p) => p.id) });
      }
    }
  }
  const plan: Plan = { series: [], colorOf: {} };
  items.slice(0, IDENTITY.length).forEach((it, i) => {
    plan.series.push({ key: it.key, label: it.label, color: IDENTITY[i], values: it.values, named: it.named });
    for (const id of it.ids) plan.colorOf[id] = IDENTITY[i];
  });
  const rest = items.slice(IDENTITY.length);
  if (rest.length > 0) {
    // One left over keeps its own name, in grey.
    const one = rest.length === 1;
    plan.series.push({ key: one ? rest[0].key : 'other', label: one ? rest[0].label : words.other, color: OTHER_COLOR, values: sumSeries(rest.map((r) => r.values), n), named: one ? rest[0].named : undefined });
    for (const it of rest) for (const id of it.ids) plan.colorOf[id] = OTHER_COLOR;
  }
  return plan;
}

/** The glyph tone of a node's state, as the page draws it: a check, an octagon, a triangle, a neutral circle. `unreachable`
 * is never the octagon: nothing says whether the node answers DNS. A state this build doesn't know is the neutral circle. */
export type Tone = 'healthy' | 'degraded' | 'severe' | 'info' | 'unknown';
const STATE_TONE: Record<string, Tone> = {
  answering: 'healthy',
  reachable: 'healthy',
  not_answering: 'severe',
  unreachable: 'unknown',
  no_contact: 'degraded',
  maintenance: 'info',
  left: 'unknown',
};
export const stateTone = (state: string): Tone => (Object.hasOwn(STATE_TONE, state) ? STATE_TONE[state] : 'unknown');

/** The tone of a level the server sent (`healthy`, `degraded`, `severe`, `info`); any other word is the neutral circle. */
export const levelTone = (level: string): Tone => (level === 'healthy' || level === 'degraded' || level === 'severe' || level === 'info' ? level : 'unknown');

/** How an upstream's transport is named: protocol names as they are written (shown as data, never translated); another word as given. */
export const TRANSPORT: Record<string, string> = {
  udp: 'UDP',
  tcp: 'TCP',
  dot: 'DoT',
  doh: 'DoH',
  doh3: 'DoH3',
  doq: 'DoQ',
  dnscrypt: 'DNSCrypt',
  recursive: 'recursive',
  unix: 'unix',
  exec: 'exec',
};

/** The key of an upstream row: the folded row is not a name, so an upstream really named `other` keeps its own. */
export const upstreamKey = (u: { name: string; folded?: boolean }): string => (u.folded ? 'folded' : `up:${u.name}`);

// ---- Latency estimates (ADR-225 decision 7)

/**
 * A latency percentile is the upper edge of its bucket (0.05 ms … 500 ms, 1 s, 2.5 s, 5 s), so it is shown as an estimate,
 * with no more digits than an edge has: whole, or one decimal. 5000 ms and over is "5 s or more".
 */
export function estimateParts(ms: number): { unit: 'us' | 'ms' | 's' | 'over'; n: number } {
  const one = (x: number) => Math.round(x * 10) / 10;
  if (ms >= 5000) return { unit: 'over', n: 5 };
  if (ms >= 1000) return { unit: 's', n: one(ms / 1000) };
  if (ms >= 10) return { unit: 'ms', n: Math.round(ms) };
  if (ms >= 1) return { unit: 'ms', n: one(ms) };
  return { unit: 'us', n: Math.round(ms * 1000) };
}
