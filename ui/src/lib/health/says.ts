// REQ: OBS-040, OBS-045, API-012 (ADR-225, ADR-189) — the Service health page's sentences. The server sends a code with its
// parameters (`Coded`, a health reason, an event, a check) and its English; the page writes the sentence from the code and the
// parameters, in the reader's language. A code this table doesn't know (a newer server), or a sentence whose parameters aren't
// all there (a node on an older version sends a reason without `params`), is shown as the server's English, marked
// `lang="en"` by the caller: never an error, never a blank. Names (nodes, upstreams, lists) are data: they go into a sentence
// as text. Percentile estimates ("≈ 2.5 ms") and the reason words of a missing node are here too.
import { tr, tk, own, type Msg } from '../i18n';
import { duration, num } from '../format';
import { estimateParts, when, type Param } from './shape';

const { t, tn, m } = tr('says');

/** The parameters of a sentence: numbers and texts, any of them missing. */
export type P = Readonly<Record<string, Param | undefined>>;

/** A sentence from the server: a code, its parameters, and the same sentence in English. */
export interface Coded {
  code: string | null;
  params?: P;
  text: string;
}

/** What the page shows: the text, and whether it is the server's English (the element then carries `lang="en"`). */
export interface Said {
  text: string;
  en: boolean;
}

const has = (p: P, ...keys: string[]): boolean => keys.every((k) => p[k] !== undefined && p[k] !== null && p[k] !== '');
const n = (v: Param | undefined): string => num(Number(v));
const s = (v: Param | undefined): string => String(v);
const age = (v: Param | undefined): string => duration(Number(v));
const at = (v: Param | undefined): string => when(Number(v));
const count = (v: Param | undefined): number => {
  const c = Number(v);
  return Number.isFinite(c) ? c : 0;
};

type Table = Record<string, (p: P) => string | undefined>;

// ---- Health reasons (the table in the running guide, "Reasons and their parameters")

const REASONS: Table = {
  servfail_rate: (p) => (has(p, 'pct', 'total') ? t('{pct}% of the last {total} queries got SERVFAIL', { pct: n(p.pct), total: n(p.total) }) : undefined),
  rate_limited: (p) =>
    has(p, 'total')
      ? tn('{total} query was rate-limited in the last 5 minutes', '{total} queries were rate-limited in the last 5 minutes', count(p.total), { total: n(p.total) })
      : undefined,
  disk_full: (p) => (has(p, 'pct') ? t('The data disk is {pct}% full', { pct: n(p.pct) }) : undefined),
  upstream_group_down: (p) => (has(p, 'group', 'upstreams') ? t('No upstream of group {group} answers ({upstreams})', { group: s(p.group), upstreams: s(p.upstreams) }) : undefined),
  // REQ: UPS-013, OBS-015, OBS-040 (ADR-264) — every regular member of a group is benched and a backup answers: the group serves, from its backup.
  group_on_backup: (p) =>
    has(p, 'group', 'backups', 'upstreams')
      ? t('Group {group} is running on its backup ({backups}): every regular member is benched ({upstreams})', { group: s(p.group), backups: s(p.backups), upstreams: s(p.upstreams) })
      : undefined,
  upstream_down: (p) => {
    if (!has(p, 'upstream', 'state')) return undefined;
    if (p.state === 'open') return t('Upstream {upstream} is benched: its circuit breaker is open', { upstream: s(p.upstream) });
    if (p.state === 'half_open') return t('Upstream {upstream} is being probed after failures', { upstream: s(p.upstream) });
    return undefined;
  },
  not_serving: (p) => {
    if (p.cause === 'not_bound') return t("Its listeners aren't bound, or it is shutting down");
    if (p.cause === 'probes_fail' && has(p, 'listeners'))
      return tn('{listeners} listener fails its own check', 'All {listeners} listeners fail their own check', count(p.listeners), { listeners: n(p.listeners) });
    return undefined;
  },
  probe_failing: (p) => {
    if (!has(p, 'kind', 'target', 'failures')) return undefined;
    const x = { target: s(p.target), failures: n(p.failures) };
    if (p.kind === 'listener') return t('The check of listener {target} failed {failures} times in a row', x);
    if (p.kind === 'web_ui') return t('The check of the web UI at {target} failed {failures} times in a row', x);
    if (p.kind === 'target') return t('The probe of {target} failed {failures} times in a row', x);
    return undefined;
  },
  cert_expiring: (p) =>
    has(p, 'target', 'days')
      ? tn('The certificate for {target} expires in {days} day', 'The certificate for {target} expires in {days} days', count(p.days), { target: s(p.target), days: n(p.days) })
      : undefined,
  cert_expired: (p) =>
    has(p, 'target', 'days')
      ? tn('The certificate for {target} expired {days} day ago', 'The certificate for {target} expired {days} days ago', count(p.days), { target: s(p.target), days: n(p.days) })
      : undefined,
  list_failing: (p) => (has(p, 'list') ? t('List {list} fails to download', { list: s(p.list) }) : undefined),
  list_stale: (p) =>
    has(p, 'list', 'days')
      ? tn("List {list} hasn't changed in {days} day", "List {list} hasn't changed in {days} days", count(p.days), { list: s(p.list), days: n(p.days) })
      : undefined,
  kubernetes_stale: (p) => (has(p, 'seconds') ? t("The Kubernetes workload table hasn't updated for {age}", { age: age(p.seconds) }) : undefined),
  // REQ: FLT-017, OBS-040 (ADR-249) — a resolver pod that turned ready without the cluster's workload table.
  kubernetes_table_missing: (p) => (has(p, 'seconds') ? t('No Kubernetes workload table has come from the cluster for {age}', { age: age(p.seconds) }) : undefined),
  node_down: (p) => (has(p, 'node', 'seconds') ? t("{node} hasn't been heard from for {age}", { node: s(p.node), age: age(p.seconds) }) : undefined),
  sync_lag: (p) =>
    has(p, 'node', 'versions', 'seconds')
      ? tn('{node} is {versions} configuration version behind, for {age}', '{node} is {versions} configuration versions behind, for {age}', count(p.versions), {
          node: s(p.node),
          versions: n(p.versions),
          age: age(p.seconds),
        })
      : undefined,
  rollout_stuck: (p) => (has(p, 'seconds') ? t('No canary node has been online for {age}', { age: age(p.seconds) }) : undefined),
  cluster_pinned: (p) =>
    has(p, 'version', 'by', 'reason') ? t('The cluster is pinned to version {version} (by {by}: {reason})', { version: s(p.version), by: s(p.by), reason: s(p.reason) }) : undefined,
  slo_burn: (p) => {
    if (p.objective === 'availability' && p.alert === 'fast') return t('The availability objective is using its error budget fast');
    if (p.objective === 'availability' && p.alert === 'slow') return t('The availability objective is using its error budget slowly');
    if (p.objective === 'latency' && p.alert === 'fast') return t('The latency objective is using its error budget fast');
    if (p.objective === 'latency' && p.alert === 'slow') return t('The latency objective is using its error budget slowly');
    return undefined;
  },
  history_unavailable: (p) => {
    if (p.op === 'open') return t("The history store couldn't be opened");
    if (p.op === 'write' && has(p, 'failures')) return t('The history store failed {failures} writes in a row', { failures: n(p.failures) });
    if (p.op === 'read') return t("The history store couldn't be read");
    return undefined;
  },
  // REQ: FLT-005, OBS-040 (ADR-220, ADR-225) — a node whose groups follow the site it announced, not the one `[cluster] site` says now.
  site_differs: (p) =>
    has(p, 'announced', 'configured')
      ? t('Its groups follow site {announced}, the one it announced when it joined; [cluster] site now says {configured}', { announced: s(p.announced), configured: s(p.configured) })
      : undefined,
  // REQ: CLU-009, OBS-040 (ADR-233, ADR-234) — WAYLINE_CLUSTER_SITE is empty, or unset where required.
  site_empty: (p) => {
    if (!has(p, 'site')) return undefined;
    if (p.required === 'true') return t('It has no site of its own and one is required: not ready');
    return t('Its site variable is empty: it uses site {site} and that site\'s groups', { site: s(p.site) });
  },
};

/** The sentence of one health reason from its parameters, or `undefined` (a code or a parameter it doesn't have). */
export function sayReason(code: string, p: P): string | undefined {
  return own(REASONS, code)?.(p);
}

/** Reasons whose sentence names its node itself: they don't take the "(on {node})" suffix. */
const NAMES_ITS_NODE = new Set(['node_down', 'sync_lag']);

// ---- The verdict's other sentences

const STATUS: Table = {
  all_healthy: () => t('Every node answers and every upstream is healthy'),
  healthy_partial: (p) => (has(p, 'missing') ? t("No problem found on the nodes that answered ({missing} didn't)", { missing: n(p.missing) }) : undefined),
  earlier_servfail_rate: (p) =>
    has(p, 'pct', 'from', 'to') ? t('SERVFAIL and stale answers reached {pct}% of queries from {from} to {to}', { pct: n(p.pct), from: at(p.from), to: at(p.to) }) : undefined,
  earlier_upstream_benched: (p) =>
    has(p, 'upstream', 'node', 'from', 'to')
      ? t('Upstream {upstream} was benched on {node} from {from} to {to}', { upstream: s(p.upstream), node: s(p.node), from: at(p.from), to: at(p.to) })
      : undefined,
};

// ---- Words for a source of a configuration change, a rollout stage, a missing node's reason

const SOURCE: Record<string, Msg> = {
  ui: m('web UI'),
  api: m('API'),
  agent: m('agent'),
  gitops: m('Git'),
  file: m('file'),
  cluster: m('cluster'),
};
const STAGE: Record<string, Msg> = {
  canary: m('canary'),
  promoted: m('promoted'),
  aborted: m('aborted'),
  failed: m('failed'),
  pinned: m('pinned'),
  unpinned: m('unpinned'),
};
const MISSING: Record<string, Msg> = {
  not_connected: m('not connected'),
  timeout: m('no answer within 2 s'),
  refused: m('too many reads waiting'),
  too_large: m('answer too large'),
  older_version: m('older version'),
  error: m('error'),
};
/** A word of a table above, as the server sent it when the table has no word for it. */
const word = (table: Record<string, Msg>, key: string): string => {
  const w = own(table, key);
  return w ? tk(w) : key;
};

/** Why a node's part of the read is missing (a word the server uses; another is shown as given). */
export const missingWord = (reason: string): string => word(MISSING, reason);

// ---- Changes (the code is the marker's kind)

const EVENTS: Table = {
  'config.applied': (p) => {
    if (!has(p, 'seq')) return undefined;
    return has(p, 'source') ? t('Configuration {seq} applied ({source})', { seq: s(p.seq), source: word(SOURCE, s(p.source)) }) : t('Configuration {seq} applied', { seq: s(p.seq) });
  },
  'build.started': (p) => (has(p, 'version') ? t('Build {version} started', { version: s(p.version) }) : undefined),
  'node.restarted': (p) => (Number(p.unclean) === 1 ? t('Restarted after an unclean stop') : t('Restarted')),
  'lists.refreshed': (p) => (has(p, 'rulesDelta') ? t('Blocklists refreshed ({rulesDelta} blocked names)', { rulesDelta: n(p.rulesDelta) }) : undefined),
  'rollout.stage': (p) => (has(p, 'version', 'stage') ? t('Rollout of {version}: {stage}', { version: s(p.version), stage: word(STAGE, s(p.stage)) }) : undefined),
  'upstream.breaker': (p) => {
    if (!has(p, 'upstream', 'state')) return undefined;
    if (p.state === 'open') return t('Upstream {upstream} is benched', { upstream: s(p.upstream) });
    if (p.state === 'half_open') return t('Upstream {upstream} is being probed', { upstream: s(p.upstream) });
    if (p.state === 'closed') return t('Upstream {upstream} is answering again', { upstream: s(p.upstream) });
    return undefined;
  },
};

// ---- Supporting checks (the code is the check's own; `kubernetes_stale` here is the check, not the reason)

const CHECKS: Table = {
  certificates_days_left: (p) => {
    if (!has(p, 'days')) return undefined;
    const base = tn('The certificate closest to expiry has {days} day left', 'The certificate closest to expiry has {days} days left', count(p.days), { days: n(p.days) });
    return has(p, 'clusterDays') ? t('{what} (cluster: {clusterDays})', { what: base, clusterDays: n(p.clusterDays) }) : base;
  },
  certificates_none: () => t('No certificate to watch'),
  lists_current: () => t('Every list updates'),
  lists_failing: (p) =>
    has(p, 'failing', 'stale')
      ? tn('{failing} list fails to update, {stale} stopped changing', '{failing} lists fail to update, {stale} stopped changing', count(p.failing), { failing: n(p.failing), stale: n(p.stale) })
      : undefined,
  storage: (p) => {
    if (!has(p, 'openErrors', 'writeErrors', 'readErrors')) return undefined;
    const x = { openErrors: n(p.openErrors), writeErrors: n(p.writeErrors), readErrors: n(p.readErrors) };
    return has(p, 'diskUsedPct')
      ? t('Fullest data disk: {diskUsedPct}%; history store errors since start: {openErrors} open, {writeErrors} write, {readErrors} read', { diskUsedPct: n(p.diskUsedPct), ...x })
      : t('History store errors since start: {openErrors} open, {writeErrors} write, {readErrors} read', x);
  },
  listeners: (p) => (has(p, 'failing', 'probes') ? t('{failing} of {probes} listener checks failing', { failing: n(p.failing), probes: n(p.probes) }) : undefined),
  telemetry_dropped: (p) =>
    has(p, 'dropped')
      ? tn('{dropped} query event dropped by the analytics since start', '{dropped} query events dropped by the analytics since start', count(p.dropped), { dropped: n(p.dropped) })
      : undefined,
  alerts: (p) =>
    has(p, 'firing', 'failing', 'destinations')
      ? t('{firing} firing; {failing} of {destinations} destinations failed their last delivery', { firing: n(p.firing), failing: n(p.failing), destinations: n(p.destinations) })
      : undefined,
  config_pinned: () => t('The cluster is pinned: configuration changes wait'),
  config_rollout_stuck: () => t('No canary is online: changes reach every node without a staged rollout'),
  config_behind: (p) =>
    has(p, 'nodes') ? tn("{nodes} node behind the primary's configuration", "{nodes} nodes behind the primary's configuration", count(p.nodes), { nodes: n(p.nodes) }) : undefined,
  config_git_refused: () => t('The newest Git commit was refused'),
  config_git_failing: () => t("The Git source can't be read"),
  config_ok: () => t("Every node takes the primary's configuration"),
  clock_offset: (p) => (has(p, 'offsetMs', 'node') ? t('Largest clock offset: {offsetMs} ms ({node})', { offsetMs: n(p.offsetMs), node: s(p.node) }) : undefined),
  kubernetes_stale: () => t('The Kubernetes workload table is stale'),
  kubernetes_table_missing: () => t('A resolver pod has no Kubernetes workload table from the cluster'),
};

// ---- Notes (the clients signal's, a node's history)

const NOTES: Table = {
  // REQ: OBS-041 (ADR-227) — distinct-clients notes (privacy, not recorded / no key, partial, masked, at least).
  clients_privacy: (p) => (has(p, 'privacyLevel') ? t("Distinct clients aren't kept at query-log privacy level {privacyLevel}", { privacyLevel: n(p.privacyLevel) }) : undefined),
  clients_not_recorded: (p) =>
    p.reason === 'no_key'
      ? t("Distinct clients aren't recorded: no privacy key is available")
      : !has(p, 'reason')
        ? t("Distinct clients over time aren't recorded yet")
        : undefined,
  clients_partial: (p) =>
    has(p, 'nodes', 'of')
      ? t('Counts cover {nodes} of {of} nodes; slots with traffic on other nodes are lower bounds', { nodes: n(p.nodes), of: n(p.of) })
      : undefined,
  clients_masked: () => t('Counts are source addresses, not devices; recent traffic looks masked'),
  clients_at_least: () => t('Some counts are lower bounds (at least this many distinct clients)'),
  history_older_version: () => t('Older version: no history'),
  history_missing: (p) => (has(p, 'reason') ? t('History missing ({reason})', { reason: missingWord(s(p.reason)) }) : t('History missing')),
};

export type Place = 'status' | 'event' | 'check' | 'note';

const TABLES: Record<Place, Table> = { status: STATUS, event: EVENTS, check: CHECKS, note: NOTES };

/**
 * The sentence for a coded text in its place. A reason (`status`: the headline, the detail lines, a reason) with a `node`
 * parameter gets "(on {node})" after it, except the two that name their node themselves. Unknown code or missing parameters:
 * the server's English as given.
 */
export function say(c: Coded, place: Place): Said {
  const p = c.params ?? {};
  const code = c.code;
  // A summary's change has no code: its English sentence is all there is.
  if (code === null) return { text: c.text, en: true };
  let text = own(TABLES[place], code)?.(p);
  if (text === undefined && place === 'status') {
    text = sayReason(code, p);
    if (text !== undefined && has(p, 'node') && !NAMES_ITS_NODE.has(code)) text = t('{what} (on {node})', { what: text, node: s(p.node) });
  }
  if (text === undefined && place === 'note') {
    // A node's history that is unavailable says it with the health reason of its store.
    text = sayReason(code, p);
  }
  return text === undefined ? { text: c.text, en: true } : { text, en: false };
}

/** A health reason (`HealthReason`: its node is a field of its own) as a coded sentence. */
export function reasonAsCoded(r: { code: string; summary: string; node?: string | null; params?: P }): Coded {
  const params: Record<string, Param> = {};
  for (const [k, v] of Object.entries(r.params ?? {})) if (v !== undefined) params[k] = v;
  if (r.node) params.node = r.node;
  return { code: r.code, text: r.summary, params };
}

// ---- Check names

const CHECK_WORDS: Record<string, Msg> = {
  certificates: m('Certificates'),
  blocklists: m('Blocklists'),
  storage: m('Storage'),
  listeners: m('Listeners'),
  telemetry: m('Telemetry'),
  alerts: m('Alerts'),
  config: m('Configuration'),
  clocks: m('Clocks'),
  kubernetes: m('Kubernetes'),
};
export const checkWord = (key: string): string => word(CHECK_WORDS, key);

// ---- A node's state and role (what was measured; `unreachable` is never "down")

const STATE_WORDS: Record<string, Msg> = {
  answering: m('Answering'),
  reachable: m('Reachable'),
  not_answering: m('Not answering'),
  unreachable: m('Not heard from by any node'),
  no_contact: m('Link problem'),
  maintenance: m('In maintenance'),
  left: m('Left'),
};
/** A node's state in words; a state this build doesn't know is shown as the server sent it. */
export const stateWord = (state: string): string => word(STATE_WORDS, state);

const ROLE_WORDS: Record<string, Msg> = {
  primary: m('primary'),
  replica: m('replica'),
  resolver: m('resolver pod'),
  witness: m('witness'),
  standalone: m('standalone'),
};
export const roleWord = (role: string): string => word(ROLE_WORDS, role);

/** What a state says about DNS, where that needs saying: a node nobody hears says nothing about whether it answers. */
export const stateHint = (state: string): string | undefined => (state === 'unreachable' ? t('Nothing says whether it answers DNS') : undefined);

// ---- Percentile estimates

/**
 * "≈ 250 µs", "≈ 2.5 ms", "≈ 25 ms", "≈ 2.5 s", and "5 s or more": a latency percentile is the upper edge of its bucket, so
 * it is an estimate, shown with no more digits than an edge has. `null`: "–".
 */
export function estimate(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms)) return '–';
  const e = estimateParts(ms);
  if (e.unit === 'over') return t('5 s or more');
  if (e.unit === 's') return t('≈ {n} s', { n: num(e.n) });
  if (e.unit === 'ms') return t('≈ {n} ms', { n: num(e.n) });
  return t('≈ {n} µs', { n: num(e.n) });
}

// ---- Distinct clients (REQ: OBS-041, ADR-227)

/**
 * REQ: OBS-041 (ADR-227) — a distinct-clients count in words: exact up to a dozen (where the
 * sketch is exact or within 1), "about N" past a dozen (standard error at most 3.25 %), and
 * "N or more" whenever the count is a lower bound (capped, partial, lossy, missing node or
 * older peer, thinned sets, mixed keys, or multi-node 7 d). `null`: "–".
 */
export function clientCount(value: number | null | undefined, orMore = false): string {
  if (value == null || !Number.isFinite(value)) return '–';
  if (orMore) return t('{n} or more', { n: num(value) });
  if (value > 12) return t('about {n}', { n: num(value) });
  return num(value);
}

/** Structural slice of `ClientsSignal` needed to format the "Active clients" tile. */
export interface ClientsSignalLike {
  available: boolean;
  active?: number | null;
  peak?: number | null;
  saturated?: boolean;
  masked?: boolean;
  windowSeconds?: number;
  orMore?: boolean;
  note?: Coded | null;
}

/**
 * REQ: OBS-041 (ADR-227) — resolves whether `active` and `peak` are individually lower bounds.
 * On a full 5-minute series (`windowSeconds < 3600`) with `clientsOrMore`, checks the newest
 * closed slot for `active` and any slot matching `peak` for `peak`, so an earlier capped slot
 * never marks an exact recent `active` count as "or more". Otherwise (7 d or summary), falls back
 * to `c.orMore`.
 */
export function clientsLowerBounds(
  c: ClientsSignalLike,
  series?: { clients?: readonly (number | null)[]; clientsOrMore?: readonly boolean[] } | null,
): { activeOrMore: boolean; peakOrMore: boolean } {
  const fallback = !!c.orMore;
  const vals = series?.clients;
  const flags = series?.clientsOrMore;
  if (!vals || !flags || flags.length === 0) {
    return { activeOrMore: fallback, peakOrMore: fallback };
  }
  let peakOrMore = false;
  if (c.peak != null) {
    let foundPeak = false;
    for (let i = 0; i < vals.length; i++) {
      if (vals[i] === c.peak) {
        foundPeak = true;
        if (flags[i]) peakOrMore = true;
      }
    }
    if (!foundPeak) peakOrMore = fallback;
  }
  let activeOrMore = fallback;
  if (c.active != null && (c.windowSeconds ?? 300) < 3600) {
    for (let i = vals.length - 1; i >= 0; i--) {
      if (vals[i] != null) {
        if (vals[i] === c.active) activeOrMore = !!flags[i];
        break;
      }
    }
  }
  return { activeOrMore, peakOrMore };
}

/** REQ: OBS-041 (ADR-227) — chooses the "Active clients" tile's headline value and sub-lines. */
export function clientsTile(
  c: ClientsSignalLike,
  series?: { clients?: readonly (number | null)[]; clientsOrMore?: readonly boolean[] } | null,
): { value: string; subs: Said[] } {
  if (!c.available) {
    return { value: '–', subs: c.note ? [say(c.note, 'note')] : [] };
  }
  const { activeOrMore, peakOrMore } = clientsLowerBounds(c, series);
  const subs: Said[] = [];
  if (c.active == null) {
    subs.push({
      text: c.peak == null ? t('none in last 15 min') : t('none in last 15 min · peak {peak}', { peak: clientCount(c.peak, peakOrMore) }),
      en: false,
    });
  } else {
    subs.push({
      text: c.peak == null ? t('now') : t('now · peak {peak}', { peak: clientCount(c.peak, peakOrMore) }),
      en: false,
    });
  }
  if (c.masked) subs.push({ text: t('addresses, not devices'), en: false });
  else if (c.note) subs.push(say(c.note, 'note'));
  return { value: clientCount(c.active, activeOrMore), subs };
}
